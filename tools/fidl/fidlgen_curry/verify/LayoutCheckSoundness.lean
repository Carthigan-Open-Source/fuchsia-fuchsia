/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Part 2/2 of `LayoutCheck` (re-exported by the `LayoutCheck.lean` barrel):

Soundness of `recomputeTypeShape` / `checkIrType`, `lowerType` agreement with
`Schema.lean`, and library-level soundness of `validateIrLayouts` / `validateIrOrdinals`.
-/
import Lean.Data.Json
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.verify.Sha256
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.verify.LayoutCheckCore

namespace FidlgenCurry.Verify.LayoutCheck

open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.Verify.Sha256
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Soundness of `recomputeTypeShape` & `checkIrType` -/

theorem irTypeShapeV2_eq_of_beq {a b : IrTypeShapeV2} (h : (a == b) = true) : a = b := by
  cases a; cases b
  change instBEqIrTypeShapeV2.beq _ _ = true at h
  simp only [instBEqIrTypeShapeV2.beq, Bool.and_eq_true, beq_iff_eq] at h
  rcases h with ⟨h1, h2, h3, h4, h5, h6, h7⟩
  subst h1; subst h2; subst h3; subst h4; subst h5; subst h6; subst h7
  rfl

theorem irTypeShapeV2_eq_of_bne_false {a b : IrTypeShapeV2} (h : ¬ (a != b) = true) : a = b := by
  have hbeq : (a == b) = true := by
    simp only [bne, Bool.not_eq_true', Bool.not_eq_false] at h
    exact h
  exact irTypeShapeV2_eq_of_beq hbeq

theorem primLayoutSize_valid {s : String} {n : Nat} (h : primLayoutSize s = some n) :
    isValidAlignment n ∧ 0 < n ∧ n ∣ n := by
  unfold primLayoutSize at h
  split at h <;> (try cases h) <;>
    exact ⟨by simp [isValidAlignment], by decide, Nat.dvd_refl _⟩

theorem primLayoutSize_of_lowerPrim {s : String} {p : FidlPrimType} (h : lowerPrim s = .ok p) :
    primLayoutSize s = some p.inlineSize := by
  unfold lowerPrim at h
  split at h <;> (try cases h) <;> rfl

@[simp] private theorem boxShapeOfStruct_inlineSize (s : ComputedShape) :
    (boxShapeOfStruct s).inlineSize = 8 := by
  unfold boxShapeOfStruct; simp

@[simp] private theorem boxShapeOfStruct_alignment (s : ComputedShape) :
    (boxShapeOfStruct s).alignment = 8 := by
  unfold boxShapeOfStruct; simp

@[simp] private theorem computeTableShape_inlineSize (r : Bool) (ms : List (Nat × ComputedShape)) :
    (computeTableShape r ms).inlineSize = 16 := by
  unfold computeTableShape; simp

@[simp] private theorem computeTableShape_alignment (r : Bool) (ms : List (Nat × ComputedShape)) :
    (computeTableShape r ms).alignment = 8 := by
  unfold computeTableShape; simp

@[simp] private theorem computeUnionShape_inlineSize (s r : Bool) (ms : List ComputedShape) :
    (computeUnionShape s r ms).inlineSize = 16 := by
  unfold computeUnionShape; simp

@[simp] private theorem computeUnionShape_alignment (s r : Bool) (ms : List ComputedShape) :
    (computeUnionShape s r ms).alignment = 8 := by
  unfold computeUnionShape; simp

/-- Every inline `(inlineSize, alignment)` pair returned by `recomputeInlineLayout` has
    valid alignment in `{1, 2, 4, 8}`, positive `inlineSize`, and `alignment ∣ inlineSize`. -/
theorem recomputeInlineLayout_valid (lib : IrLibrary) :
    ∀ (fuel : Nat) (inlineStructs : List String) (t : IrType) (sz al : Nat),
      recomputeInlineLayout lib inlineStructs fuel t = .ok (sz, al) →
      isValidAlignment al ∧ 0 < sz ∧ al ∣ sz
  | 0, _, _, _, _, h => by simp [recomputeInlineLayout] at h
  | fuel + 1, inlineStructs, t, sz, al, h => by
    cases t with
    | primitive s _ =>
      simp only [recomputeInlineLayout] at h
      cases hp : primLayoutSize s with
      | none => simp [hp] at h
      | some n =>
        simp only [hp, Except.ok.injEq, Prod.mk.injEq] at h
        rcases h with ⟨rfl, rfl⟩
        exact primLayoutSize_valid hp
    | string _ _ _ =>
      simp only [recomputeInlineLayout, Except.ok.injEq, Prod.mk.injEq] at h
      rcases h with ⟨rfl, rfl⟩
      exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
    | vector _ _ _ _ =>
      simp only [recomputeInlineLayout, Except.ok.injEq, Prod.mk.injEq] at h
      rcases h with ⟨rfl, rfl⟩
      exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
    | array elem count _ =>
      simp only [recomputeInlineLayout] at h
      split at h
      · cases h
      · rename_i hcnt
        cases he : recomputeInlineLayout lib inlineStructs fuel elem with
        | error _ => simp [he] at h
        | ok p =>
          rcases p with ⟨esz, eal⟩
          simp only [he, Except.ok.injEq, Prod.mk.injEq] at h
          rcases h with ⟨rfl, rfl⟩
          have ih := recomputeInlineLayout_valid lib fuel inlineStructs elem esz eal he
          have hpos : 0 < count := by simp only [beq_iff_eq] at hcnt; omega
          exact ⟨ih.1, Nat.mul_pos hpos ih.2.1, Nat.dvd_mul_left_of_dvd ih.2.2 _⟩
    | handle _ _ _ _ _ =>
      simp only [recomputeInlineLayout] at h
      split at h
      · cases h
      · simp only [Except.ok.injEq, Prod.mk.injEq] at h
        rcases h with ⟨rfl, rfl⟩
        exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
    | endpoint _ _ _ _ =>
      simp only [recomputeInlineLayout, Except.ok.injEq, Prod.mk.injEq] at h
      rcases h with ⟨rfl, rfl⟩
      exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
    | internal _ _ =>
      simp only [recomputeInlineLayout] at h
      split at h
      · simp only [Except.ok.injEq, Prod.mk.injEq] at h
        rcases h with ⟨rfl, rfl⟩
        exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
      · cases h
    | identifier name _ _ =>
      simp only [recomputeInlineLayout] at h
      cases hlk : lib.lookup name with
      | none => simp [hlk] at h
      | some decl =>
        simp only [hlk] at h
        cases decl with
        | struct s =>
          simp only at h
          split at h
          · simp only [Except.ok.injEq, Prod.mk.injEq] at h
            rcases h with ⟨rfl, rfl⟩
            exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
          · split at h
            · cases h
            · cases hms : mapE
                (fun m => recomputeInlineLayout lib (name :: inlineStructs) fuel m.type)
                s.members with
              | error _ => simp [hms] at h
              | ok pairs =>
                simp only [hms] at h
                have hpValid : ∀ p ∈ pairs, 0 < p.1 ∧ isValidAlignment p.2 := by
                  have haux : ∀ {xs : List IrStructMember} {ys : List (Nat × Nat)},
                      mapE (fun m => recomputeInlineLayout lib (name :: inlineStructs) fuel m.type) xs = .ok ys →
                      ∀ y ∈ ys, 0 < y.1 ∧ isValidAlignment y.2 := by
                    intro xs
                    induction xs with
                    | nil => intro ys hm y hy; cases hm; cases hy
                    | cons x xs ih =>
                      intro ys hm y hy
                      unfold mapE at hm
                      cases hx : recomputeInlineLayout lib (name :: inlineStructs) fuel x.type with
                      | error _ => simp [hx] at hm
                      | ok p0 =>
                        cases hrest : mapE
                            (fun m => recomputeInlineLayout lib (name :: inlineStructs) fuel m.type) xs with
                        | error _ => simp [hx, hrest] at hm
                        | ok ys' =>
                          simp only [hx, hrest, Except.ok.injEq] at hm
                          subst hm
                          cases hy with
                          | head =>
                            have hv := recomputeInlineLayout_valid lib fuel (name :: inlineStructs) x.type y.1 y.2 hx
                            exact ⟨hv.2.1, hv.1⟩
                          | tail _ ht => exact ih hrest y ht
                  exact haux hms
                cases pairs with
                | nil =>
                  injection h with hEq
                  injection hEq with hsz hal
                  subst hsz; subst hal
                  exact ⟨Or.inl rfl, Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
                | cons p0 ps =>
                  rcases p0 with ⟨sz0, al0⟩
                  have hal : isValidAlignment ((((sz0, al0) :: ps).map (·.2)).foldl max 1) := by
                    apply listMax_valid (Or.inl rfl)
                    intro a ha
                    obtain ⟨p, hp, rfl⟩ := List.mem_map.mp ha
                    exact (hpValid p hp).2
                  have hp0 := hpValid (sz0, al0) List.mem_cons_self
                  have hrawPos : 0 < (placeFields 0 ((sz0, al0) :: ps)).2 :=
                    placeFields_pos_of_cons 0 sz0 al0 ps hp0.1
                  cases hpf : placeFields 0 ((sz0, al0) :: ps) with
                  | mk _ rawEnd =>
                    rw [hpf] at h hrawPos
                    injection h with hEq
                    injection hEq with hsz hal'
                    subst hsz; subst hal'
                    exact ⟨hal, alignUp_pos_of_pos hrawPos,
                           alignUp_dvd _ _ (isValidAlignment_pos hal)⟩
        | table _ =>
          simp only at h
          split at h
          · cases h
          · simp only [Except.ok.injEq, Prod.mk.injEq] at h
            rcases h with ⟨rfl, rfl⟩
            exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
        | union _ =>
          simp only [Except.ok.injEq, Prod.mk.injEq] at h
          rcases h with ⟨rfl, rfl⟩
          exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
        | enum en =>
          simp only at h
          split at h
          · cases h
          · cases hp : primLayoutSize en.subtype with
            | none => simp [hp] at h
            | some n =>
              simp only [hp, Except.ok.injEq, Prod.mk.injEq] at h
              rcases h with ⟨rfl, rfl⟩
              exact primLayoutSize_valid hp
        | bits b =>
          simp only at h
          split at h
          · cases h
          · cases hp : primLayoutSize b.subtype with
            | none => simp [hp] at h
            | some n =>
              simp only [hp, Except.ok.injEq, Prod.mk.injEq] at h
              rcases h with ⟨rfl, rfl⟩
              exact primLayoutSize_valid hp
        | protocol _ =>
          simp only [Except.ok.injEq, Prod.mk.injEq] at h
          rcases h with ⟨rfl, rfl⟩
          exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩

/-- Every shape returned by `recomputeTypeShapeAux` has valid alignment in `{1, 2, 4, 8}`,
    positive `inlineSize`, and `alignment ∣ inlineSize`. -/
theorem recomputeTypeShapeAux_valid (lib : IrLibrary) :
    ∀ (fuel : Nat) (compiling inlineStructs : List String) (t : IrType) (cs : ComputedShape),
      recomputeTypeShapeAux lib compiling inlineStructs fuel t = .ok cs →
      isValidAlignment cs.alignment ∧ 0 < cs.inlineSize ∧ cs.alignment ∣ cs.inlineSize
  | 0, _, _, _, _, h => by simp [recomputeTypeShapeAux] at h
  | fuel + 1, compiling, inlineStructs, t, cs, h => by
    cases t with
    | primitive s _ =>
      simp only [recomputeTypeShapeAux] at h
      cases hp : primLayoutSize s with
      | none => simp [hp] at h
      | some n =>
        simp only [hp, Except.ok.injEq] at h
        subst h
        exact primLayoutSize_valid hp
    | string _ _ _ =>
      simp only [recomputeTypeShapeAux, Except.ok.injEq] at h
      subst h
      exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
    | vector elem _ _ _ =>
      simp only [recomputeTypeShapeAux] at h
      cases he : recomputeTypeShapeAux lib compiling [] fuel elem with
      | error _ => simp [he] at h
      | ok _ =>
        simp only [he, Except.ok.injEq] at h
        subst h
        simp only [finalizeCompiledShape_alignment, finalizeCompiledShape_inlineSize]
        exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
    | array elem count _ =>
      simp only [recomputeTypeShapeAux] at h
      split at h
      · cases h
      · rename_i hcnt
        cases he : recomputeTypeShapeAux lib compiling inlineStructs fuel elem with
        | error _ => simp [he] at h
        | ok el =>
          simp only [he, Except.ok.injEq] at h
          subst h
          simp only [finalizeCompiledShape_alignment, finalizeCompiledShape_inlineSize]
          have ih := recomputeTypeShapeAux_valid lib fuel compiling inlineStructs elem el he
          have hpos : 0 < count := by simp only [beq_iff_eq] at hcnt; omega
          exact ⟨ih.1, Nat.mul_pos hpos ih.2.1, Nat.dvd_mul_left_of_dvd ih.2.2 _⟩
    | handle _ _ _ _ _ =>
      simp only [recomputeTypeShapeAux] at h
      split at h
      · cases h
      · cases h
        exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
    | endpoint _ _ _ _ =>
      simp only [recomputeTypeShapeAux, Except.ok.injEq] at h
      subst h
      exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
    | internal _ _ =>
      simp only [recomputeTypeShapeAux] at h
      split at h
      · cases h; exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
      · cases h
    | identifier name nullable _ =>
      simp only [recomputeTypeShapeAux] at h
      cases hlk : lib.lookup name with
      | none => simp [hlk] at h
      | some decl =>
        simp only [hlk] at h
        cases decl with
        | struct s =>
          simp only at h
          split at h
          · cases h
          · split at h
            · split at h
              · cases h
                exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
              · cases hinl : recomputeInlineLayout lib inlineStructs lowerFuel (.identifier name false default) with
                | error _ => simp [hinl] at h
                | ok p =>
                  rcases p with ⟨sz, al⟩
                  simp only [hinl, Except.ok.injEq] at h
                  subst h
                  exact recomputeInlineLayout_valid lib lowerFuel inlineStructs _ sz al hinl
            · cases hms : mapE
                (fun m => recomputeTypeShapeAux lib (name :: compiling)
                  (if nullable then [name] else name :: inlineStructs) fuel m.type)
                s.members with
              | error _ => simp [hms] at h
              | ok ms =>
                simp only [hms] at h
                have hvalid : ∀ m ∈ ms, 0 < m.inlineSize ∧ isValidAlignment m.alignment := by
                  have haux : ∀ {xs : List IrStructMember} {ys : List ComputedShape},
                      mapE (fun m => recomputeTypeShapeAux lib (name :: compiling)
                        (if nullable then [name] else name :: inlineStructs) fuel m.type) xs = .ok ys →
                      ∀ y ∈ ys, 0 < y.inlineSize ∧ isValidAlignment y.alignment := by
                    intro xs
                    induction xs with
                    | nil => intro ys hm y hy; cases hm; cases hy
                    | cons x xs ih =>
                      intro ys hm y hy
                      unfold mapE at hm
                      cases hx : recomputeTypeShapeAux lib (name :: compiling)
                          (if nullable then [name] else name :: inlineStructs) fuel x.type with
                      | error _ => simp [hx] at hm
                      | ok c0 =>
                        cases hrest : mapE (fun m => recomputeTypeShapeAux lib (name :: compiling)
                            (if nullable then [name] else name :: inlineStructs) fuel m.type) xs with
                        | error _ => simp [hx, hrest] at hm
                        | ok ys' =>
                          simp only [hx, hrest, Except.ok.injEq] at hm
                          subst hm
                          cases hy with
                          | head =>
                            have hv := recomputeTypeShapeAux_valid lib fuel (name :: compiling)
                              (if nullable then [name] else name :: inlineStructs) x.type y hx
                            exact ⟨hv.2.1, hv.1⟩
                          | tail _ ht => exact ih hrest y ht
                  exact haux hms
                split at h
                · cases h
                  simp only [boxShapeOfStruct_alignment, boxShapeOfStruct_inlineSize]
                  exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩
                · cases h
                  simp only [finalizeCompiledShape_alignment, finalizeCompiledShape_inlineSize]
                  have hsl := computeStructLayout_valid hvalid
                  exact ⟨hsl.1, hsl.2.1, hsl.2.2.1⟩
        | table _ =>
          simp only at h
          split at h
          · cases h
          · split at h
            · cases h
            · split at h
              · cases h
                exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
              · split at h
                · cases h
                · cases h
                  simp only [computeTableShape_alignment, computeTableShape_inlineSize]
                  exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
        | union _ =>
          simp only at h
          split at h
          · cases h
          · split at h
            · cases h
              exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
            · split at h
              · cases h
              · injection h with hEq
                subst hEq
                simp only [computeUnionShape_alignment, computeUnionShape_inlineSize]
                exact ⟨Or.inr (Or.inr (Or.inr rfl)), Nat.zero_lt_succ _, ⟨2, rfl⟩⟩
        | enum en =>
          simp only at h
          split at h
          · cases h
          · cases hp : primLayoutSize en.subtype with
            | none => simp [hp] at h
            | some n =>
              simp only [hp, Except.ok.injEq] at h
              subst h
              exact primLayoutSize_valid hp
        | bits b =>
          simp only at h
          split at h
          · cases h
          · cases hp : primLayoutSize b.subtype with
            | none => simp [hp] at h
            | some n =>
              simp only [hp, Except.ok.injEq] at h
              subst h
              exact primLayoutSize_valid hp
        | protocol _ =>
          simp only [Except.ok.injEq] at h
          subst h
          exact ⟨Or.inr (Or.inr (Or.inl rfl)), Nat.zero_lt_succ _, ⟨1, rfl⟩⟩

/-- Every shape returned by `recomputeTypeShape` has valid alignment in `{1, 2, 4, 8}`,
    positive `inlineSize`, and `alignment ∣ inlineSize`. -/
theorem recomputeTypeShape_valid (lib : IrLibrary)
    (fuel : Nat) (t : IrType) (cs : ComputedShape)
    (h : recomputeTypeShape lib fuel t = .ok cs) :
    isValidAlignment cs.alignment ∧ 0 < cs.inlineSize ∧ cs.alignment ∣ cs.inlineSize :=
  recomputeTypeShapeAux_valid lib fuel [] [] t cs h

private theorem verifyShape_eq {sh : IrTypeShapeV2} {cs res : ComputedShape} {ctx : String}
    (h : (if sh != cs.toIrTypeShapeV2 then
            Except.error s!"{ctx}: type_shape_v2 mismatch (got {repr sh}, recomputed {repr cs.toIrTypeShapeV2})"
          else Except.ok cs) = .ok res) :
    res = cs ∧ sh = cs.toIrTypeShapeV2 := by
  split at h
  · cases h
  · rename_i hne
    cases h
    exact ⟨rfl, irTypeShapeV2_eq_of_bne_false hne⟩

private theorem finishCheckIrShape_inv {lib : IrLibrary} {ctx : String} {t : IrType}
    {nested : Except String Unit} {cs : ComputedShape}
    (h : finishCheckIrShape lib ctx t nested = .ok cs) :
    nested = .ok () ∧ recomputeTypeShape lib lowerFuel t = .ok cs ∧ t.shape = cs.toIrTypeShapeV2 := by
  unfold finishCheckIrShape at h
  cases nested with
  | error _ => cases h
  | ok u =>
    cases u
    cases hr : recomputeTypeShape lib lowerFuel t with
    | error _ => simp [hr] at h
    | ok cs' =>
      simp only [hr] at h
      obtain ⟨rfl, hsh⟩ := verifyShape_eq h
      exact ⟨rfl, rfl, hsh⟩

/-- Whenever `checkIrTypeAux` succeeds, root `recomputeTypeShape lib lowerFuel` produces
    the exact same `ComputedShape`, and `t.shape` equals that first-principles shape on
    all 7 fields. -/
theorem checkIrTypeAux_eq_recompute (lib : IrLibrary)
    {visited : List String} {fuel : Nat} {ctx : String} {t : IrType} {cs : ComputedShape}
    (h : checkIrTypeAux lib visited fuel ctx t = .ok cs) :
    recomputeTypeShape lib lowerFuel t = .ok cs ∧ t.shape = cs.toIrTypeShapeV2 := by
  cases fuel with
  | zero => simp [checkIrTypeAux] at h
  | succ fuel' =>
    rw [checkIrTypeAux.eq_def] at h
    exact (finishCheckIrShape_inv h).2

/-- Whenever `checkIrType` succeeds, root `recomputeTypeShape lib lowerFuel` produces the
    exact same `ComputedShape`, and `t.shape` equals that first-principles shape on all 7 fields. -/
theorem checkIrType_eq_recompute (lib : IrLibrary)
    (fuel : Nat) (ctx : String) (t : IrType) (cs : ComputedShape)
    (h : checkIrType lib fuel ctx t = .ok cs) :
    recomputeTypeShape lib lowerFuel t = .ok cs ∧ t.shape = cs.toIrTypeShapeV2 :=
  checkIrTypeAux_eq_recompute lib h

/-! ### Enum & Bits Raw-Literal Bounds & Core Soundness (`checkIrType` + `lowerType`) -/

private theorem half_le_modulus_of_signed {p : FidlPrimType} (hs : isSignedIntPrim p = true) :
    2 ^ (8 * p.inlineSize - 1) ≤ 2 ^ (8 * p.inlineSize) ∧ 0 < 2 ^ (8 * p.inlineSize) := by
  cases p <;> simp [isSignedIntPrim, FidlPrimType.inlineSize] at hs ⊢

/-- Every value parsed by `Lower.parseEnumRaw` lies strictly below `2^(8 * p.inlineSize)`. -/
theorem parseEnumRaw_lt {p : FidlPrimType} {s : String} {v : Nat}
    (h : parseEnumRaw p s = .ok v) :
    v < 2 ^ (8 * p.inlineSize) := by
  unfold parseEnumRaw at h
  dsimp only at h
  cases hu : isUnsignedIntPrim p with
  | true =>
    simp only [hu, ↓reduceIte] at h
    split at h
    · cases h
    · split at h
      · split at h
        · rename_i hlt
          cases h
          exact hlt
        · cases h
      · cases h
  | false =>
    simp only [hu, Bool.false_eq_true, ↓reduceIte] at h
    cases hs : isSignedIntPrim p with
    | false =>
      simp only [hs, Bool.false_eq_true, ↓reduceIte] at h
      cases h
    | true =>
      have ⟨hhalf, _⟩ := half_le_modulus_of_signed hs
      simp only [hs, ↓reduceIte] at h
      split at h
      · split at h
        · split at h
          · rename_i hcond
            simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
            injection h with hv
            omega
          · cases h
        · cases h
      · split at h
        · split at h
          · rename_i hlt
            injection h with hv
            omega
          · cases h
        · cases h

private theorem insertSortedNat_mem (x y : Nat) (xs : List Nat)
    (h : y ∈ insertSortedNat x xs) : y = x ∨ y ∈ xs := by
  induction xs with
  | nil =>
    simp only [insertSortedNat, List.mem_singleton] at h
    exact Or.inl h
  | cons z zs ih =>
    unfold insertSortedNat at h
    split at h
    · simp only [List.mem_cons] at h
      rcases h with rfl | hmem
      · exact Or.inl rfl
      · exact Or.inr (List.mem_cons.mpr hmem)
    · split at h
      · exact Or.inr h
      · simp only [List.mem_cons] at h
        rcases h with rfl | hmem
        · exact Or.inr List.mem_cons_self
        · rcases ih hmem with rfl | hzs
          · exact Or.inl rfl
          · exact Or.inr (List.mem_cons_of_mem _ hzs)

private theorem sortDedupNat_mem {xs : List Nat} {y : Nat}
    (h : y ∈ sortDedupNat xs) : y ∈ xs := by
  unfold sortDedupNat at h
  induction xs with
  | nil => simp at h
  | cons x xs ih =>
    simp only [List.foldr_cons] at h
    rcases insertSortedNat_mem x y _ h with rfl | hrest
    · exact List.mem_cons_self
    · exact List.mem_cons_of_mem _ (ih hrest)

/-- `Lower.enumMemberRawVals` guarantees an integer scalar subtype and in-range member bit patterns. -/
theorem enumMemberRawVals_valid {p : FidlPrimType} {members : List IrEnumMember} {ms : List Nat}
    (h : enumMemberRawVals p members = .ok ms) :
    isIntPrim p = true ∧ ∀ m ∈ ms, m < 2 ^ (8 * p.inlineSize) := by
  unfold enumMemberRawVals at h
  cases hint : (isUnsignedIntPrim p || isSignedIntPrim p) with
  | false =>
    have hcond : (!isUnsignedIntPrim p && !isSignedIntPrim p) = true := by
      cases hu : isUnsignedIntPrim p <;> cases hs : isSignedIntPrim p <;> simp_all
    simp [hcond] at h
  | true =>
    have hcond : (!isUnsignedIntPrim p && !isSignedIntPrim p) = false := by
      cases hu : isUnsignedIntPrim p <;> cases hs : isSignedIntPrim p <;> simp_all
    simp only [hcond, Bool.false_eq_true, ↓reduceIte] at h
    split at h
    · cases h
    · cases hmap : mapE (fun m => parseEnumRaw p m.value) members with
      | error _ => simp [hmap] at h
      | ok rawMs =>
        simp only [hmap, Except.ok.injEq] at h
        subst h
        refine ⟨hint, ?_⟩
        intro y hy
        have hyRaw : y ∈ rawMs := sortDedupNat_mem hy
        have hmemRaw : ∀ {ems : List IrEnumMember} {rys : List Nat},
            mapE (fun m => parseEnumRaw p m.value) ems = .ok rys →
            ∀ r ∈ rys, r < 2 ^ (8 * p.inlineSize) := by
          intro ems
          induction ems with
          | nil => intro rys hm r hr; cases hm; cases hr
          | cons em ems ih =>
            intro rys hm r hr
            unfold mapE at hm
            cases h1 : parseEnumRaw p em.value with
            | error _ => simp [h1] at hm
            | ok v0 =>
              cases h2 : mapE (fun m => parseEnumRaw p m.value) ems with
              | error _ => simp [h1, h2] at hm
              | ok vs0 =>
                simp only [h1, h2, Except.ok.injEq] at hm
                subst hm
                cases hr with
                | head => exact parseEnumRaw_lt h1
                | tail _ ht => exact ih h2 r ht
        exact hmemRaw hmap y hyRaw

/-- `Lower.validateBitsMembers` guarantees an unsigned integer subtype and in-range bitmask. -/
theorem validateBitsMembers_valid {p : FidlPrimType} {mask : Nat}
    {members : List IrBitsMember} {vs : List Nat}
    (h : validateBitsMembers p mask members = .ok vs) :
    isUnsignedIntPrim p = true ∧ mask < 2 ^ (8 * p.inlineSize) := by
  unfold validateBitsMembers at h
  dsimp only at h
  cases hu : isUnsignedIntPrim p with
  | false => simp [hu] at h
  | true =>
    simp only [hu, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
    split at h
    · cases h
    · rename_i hmask
      exact ⟨rfl, by omega⟩

/-- Active declaration back-edge invariant: every composite declaration `v` in `visiting`
    that lies across an out-of-line indirection boundary has 8-byte alignment (and positive
    8-byte-aligned inline size if a struct). -/
private def DeclOolRefOk (lib : IrLibrary) (v : String) : Prop :=
  match lib.lookup v with
  | some (.struct s) =>
    s.shape.alignment = 8 ∧ 0 < s.shape.inlineSize ∧ 8 ∣ s.shape.inlineSize
  | some (.table _) => True
  | some (.union _) => True
  | _ => False

/-- Inductive invariant on `(visiting, inlineStructs)` at current alignment `curAlign`:
    1. Every declaration `v ∈ visiting` not in `inlineStructs` has already crossed an
       8-byte-aligned out-of-line boundary and satisfies `DeclOolRefOk lib v`.
    2. Whenever `curAlign = 8`, every `v ∈ visiting` (including active inline struct
       ancestors) satisfies `DeclOolRefOk lib v`. -/
private def VisitingOolInv (lib : IrLibrary) (curAlign : Nat)
    (visiting inlineStructs : List String) : Prop :=
  (∀ v ∈ visiting, v ∉ inlineStructs → DeclOolRefOk lib v) ∧
  (curAlign = 8 → ∀ v ∈ visiting, DeclOolRefOk lib v)

/-- Helper: when `mapE` checks and lowers struct members in lockstep, the lowered fields
    agree pointwise on `(offset, inlineSize, schemaAlignment)`, all lowered field types
    satisfy `FidlTypeWf`, and `schemaFieldsAlignment` equals `foldl max 1`. -/
private theorem lowerStructMembers_sound
    (lib : IrLibrary) (fuel : Nat) (visiting inlineStructs : List String) (sName : String)
    (ihStep : ∀ ctx t cs ty,
      checkIrTypeAux lib visiting fuel ctx t = .ok cs →
      VisitingOolInv lib cs.alignment visiting inlineStructs →
      lowerTypeAux lib visiting inlineStructs fuel t = .ok ty →
      ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty) :
    ∀ (ms : List IrStructMember) (cs : List ComputedShape) (fs : List FidlField),
      (∀ c ∈ cs, VisitingOolInv lib c.alignment visiting inlineStructs) →
      mapE (fun m => checkIrTypeAux lib visiting fuel s!"{sName}.{m.name}" m.type) ms = .ok cs →
      mapE (fun m =>
        match lowerTypeAux lib visiting inlineStructs fuel m.type with
        | .ok ty => .ok { name := m.name, ty := ty, offset := m.fieldShape.offset : FidlField }
        | .error e => .error s!"{sName}.{m.name}: {e}") ms = .ok fs →
      fs.map (fun f => (f.offset, f.ty.inlineSize, schemaAlignment f.ty)) =
        (ms.zip cs).map (fun p => (p.1.fieldShape.offset, p.2.inlineSize, p.2.alignment)) ∧
      schemaFieldsAlignment fs = (cs.map (·.alignment)).foldl max 1 ∧
      (∀ f ∈ fs, FidlTypeWf f.ty) ∧
      (∀ c ∈ cs, 0 < c.inlineSize ∧ isValidAlignment c.alignment) ∧
      ms.length = cs.length := by
  intro ms
  induction ms with
  | nil =>
    intro cs fs _ hcs hfs
    cases hcs; cases hfs
    exact ⟨rfl, by simp, fun _ h => absurd h List.not_mem_nil, fun _ h => absurd h List.not_mem_nil, rfl⟩
  | cons m ms ih =>
    intro cs fs hinv hcs hfs
    unfold mapE at hcs hfs
    cases hc : checkIrTypeAux lib visiting fuel s!"{sName}.{m.name}" m.type with
    | error e => simp [hc] at hcs
    | ok c =>
      simp only [hc] at hcs
      cases hcs' : mapE (fun m => checkIrTypeAux lib visiting fuel s!"{sName}.{m.name}" m.type) ms with
      | error e => simp [hcs'] at hcs
      | ok cs' =>
        simp only [hcs', Except.ok.injEq] at hcs
        subst hcs
        cases hl : lowerTypeAux lib visiting inlineStructs fuel m.type with
        | error e => simp [hl] at hfs
        | ok ty =>
          simp only [hl] at hfs
          cases hfs' : mapE (fun m => match lowerTypeAux lib visiting inlineStructs fuel m.type with
              | .ok ty => .ok { name := m.name, ty := ty, offset := m.fieldShape.offset : FidlField }
              | .error e => .error s!"{sName}.{m.name}: {e}") ms with
          | error e => simp [hfs'] at hfs
          | ok fs' =>
            simp only [hfs', Except.ok.injEq] at hfs
            subst hfs
            have hstep := ihStep _ m.type c ty hc (hinv c List.mem_cons_self) hl
            have hvalid := fidlTypeWf_size_align hstep.2.2
            obtain ⟨hmap, halign, hwf, hcval, hlen⟩ :=
              ih cs' fs' (fun x hx => hinv x (List.mem_cons_of_mem _ hx)) hcs' hfs'
            refine ⟨?_, ?_, ?_, ?_, ?_⟩
            · simp only [List.zip_cons_cons, List.map_cons, List.cons.injEq, Prod.mk.injEq, hmap, and_true]
              exact ⟨trivial, hstep.1, hstep.2.1⟩
            · simp only [schemaFieldsAlignment_cons, halign, hstep.2.1]
              rw [foldl_max_one_eq_foldr_max_one, foldl_max_one_eq_foldr_max_one]
              rfl
            · intro f hf
              cases hf with
              | head => exact hstep.2.2
              | tail _ ht => exact hwf f ht
            · intro x hx
              cases hx with
              | head => rw [← hstep.1, ← hstep.2.1]; exact ⟨hvalid.2.1, hvalid.1⟩
              | tail _ ht => exact hcval x ht
            · simp [hlen]

/-- Helper for table members: preserves ordinals and `FidlTypeWf` on every field. -/
private theorem lowerTableMembers_sound
    (lib : IrLibrary) (fuel : Nat) (visiting inlineStructs : List String) (tName : String)
    (ihStep : ∀ ctx t cs ty,
      checkIrTypeAux lib visiting fuel ctx t = .ok cs →
      lowerTypeAux lib visiting inlineStructs fuel t = .ok ty →
      ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty) :
    ∀ (ms : List IrTableMember) (cs : List (Nat × ComputedShape)) (fs : List FidlTableField),
      mapE (fun m => match checkIrTypeAux lib visiting fuel s!"{tName}.{m.name}" m.type with
        | .ok cs => .ok (m.ordinal, cs)
        | .error e => .error e) ms = .ok cs →
      mapE (fun m => match lowerTypeAux lib visiting inlineStructs fuel m.type with
        | .ok ty => .ok { ordinal := m.ordinal, name := m.name, ty := ty : FidlTableField }
        | .error e => .error s!"{tName}.{m.name}: {e}") ms = .ok fs →
      fs.map (·.ordinal) = ms.map (·.ordinal) ∧ ∀ f ∈ fs, FidlTypeWf f.ty := by
  intro ms
  induction ms with
  | nil =>
    intro cs fs hcs hfs; cases hcs; cases hfs
    exact ⟨rfl, fun _ h => nomatch h⟩
  | cons m ms ih =>
    intro cs fs hcs hfs
    unfold mapE at hcs hfs
    cases hc : checkIrTypeAux lib visiting fuel s!"{tName}.{m.name}" m.type with
    | error e => simp [hc] at hcs
    | ok c =>
      simp only [hc] at hcs
      cases hcs' : mapE (fun m => match checkIrTypeAux lib visiting fuel s!"{tName}.{m.name}" m.type with
          | .ok cs => .ok (m.ordinal, cs)
          | .error e => .error e) ms with
      | error e => simp [hcs'] at hcs
      | ok cs' =>
        simp only [hcs', Except.ok.injEq] at hcs
        subst hcs
        cases hl : lowerTypeAux lib visiting inlineStructs fuel m.type with
        | error e => simp [hl] at hfs
        | ok ty =>
          simp only [hl] at hfs
          cases hfs' : mapE (fun m => match lowerTypeAux lib visiting inlineStructs fuel m.type with
              | .ok ty => .ok { ordinal := m.ordinal, name := m.name, ty := ty : FidlTableField }
              | .error e => .error s!"{tName}.{m.name}: {e}") ms with
          | error e => simp [hfs'] at hfs
          | ok fs' =>
            simp only [hfs', Except.ok.injEq] at hfs
            subst hfs
            have hstep := ihStep _ m.type c ty hc hl
            obtain ⟨hords, hwf⟩ := ih cs' fs' hcs' hfs'
            refine ⟨by simp [hords], ?_⟩
            intro f hf
            cases hf with
            | head => exact hstep.2.2
            | tail _ ht => exact hwf f ht

/-- Helper for union variants: preserves ordinals and `FidlTypeWf` on every variant. -/
private theorem lowerUnionMembers_sound
    (lib : IrLibrary) (fuel : Nat) (visiting inlineStructs : List String) (uName : String)
    (ihStep : ∀ ctx t cs ty,
      checkIrTypeAux lib visiting fuel ctx t = .ok cs →
      lowerTypeAux lib visiting inlineStructs fuel t = .ok ty →
      ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty) :
    ∀ (ms : List IrUnionMember) (cs : List ComputedShape) (vs : List FidlUnionVariant),
      mapE (fun m => checkIrTypeAux lib visiting fuel s!"{uName}.{m.name}" m.type) ms = .ok cs →
      mapE (fun m =>
        if m.ordinal == 0 || m.ordinal ≥ 2 ^ 64 then
          .error s!"{uName}.{m.name}: union ordinal {m.ordinal} is not a non-zero 64-bit value"
        else
          match lowerTypeAux lib visiting inlineStructs fuel m.type with
          | .ok ty =>
            .ok { ordinal := BitVec.ofNat 64 m.ordinal, name := m.name, ty := ty : FidlUnionVariant }
          | .error e => .error s!"{uName}.{m.name}: {e}") ms = .ok vs →
      vs.map (·.ordinal.toNat) = ms.map (·.ordinal) ∧ ∀ v ∈ vs, FidlTypeWf v.ty := by
  intro ms
  induction ms with
  | nil =>
    intro cs vs hcs hvs; cases hcs; cases hvs
    exact ⟨rfl, fun _ h => nomatch h⟩
  | cons m ms ih =>
    intro cs vs hcs hvs
    unfold mapE at hcs hvs
    cases hc : checkIrTypeAux lib visiting fuel s!"{uName}.{m.name}" m.type with
    | error e => simp [hc] at hcs
    | ok c =>
      simp only [hc] at hcs
      cases hcs' : mapE (fun m => checkIrTypeAux lib visiting fuel s!"{uName}.{m.name}" m.type) ms with
      | error e => simp [hcs'] at hcs
      | ok cs' =>
        simp only [hcs', Except.ok.injEq] at hcs
        subst hcs
        cases hord : (m.ordinal == 0 || decide (m.ordinal ≥ 2 ^ 64))
        · rw [hord] at hvs
          simp only [Bool.false_eq_true, ↓reduceIte] at hvs
          have hordLt : m.ordinal < 2 ^ 64 := by
            simp only [Bool.or_eq_false_iff, beq_eq_false_iff_ne, decide_eq_false_iff_not,
              Nat.not_le] at hord
            exact hord.2
          have htoNat : (BitVec.ofNat 64 m.ordinal).toNat = m.ordinal := by
            rw [BitVec.toNat_ofNat]; exact Nat.mod_eq_of_lt hordLt
          cases hl : lowerTypeAux lib visiting inlineStructs fuel m.type with
          | error e => rw [hl] at hvs; cases hvs
          | ok ty =>
            rw [hl] at hvs
            dsimp only at hvs
            cases hvs' : mapE (fun m =>
                if m.ordinal == 0 || m.ordinal ≥ 2 ^ 64 then
                  .error s!"{uName}.{m.name}: union ordinal {m.ordinal} is not a non-zero 64-bit value"
                else
                  match lowerTypeAux lib visiting inlineStructs fuel m.type with
                  | .ok ty =>
                    .ok { ordinal := BitVec.ofNat 64 m.ordinal, name := m.name, ty := ty : FidlUnionVariant }
                  | .error e => .error s!"{uName}.{m.name}: {e}") ms with
            | error e => rw [hvs'] at hvs; cases hvs
            | ok vs' =>
              rw [hvs'] at hvs
              injection hvs with hvsEq
              subst hvsEq
              have hstep := ihStep _ m.type c ty hc hl
              obtain ⟨hords, hwf⟩ := ih cs' vs' hcs' hvs'
              refine ⟨by simp [htoNat, hords], ?_⟩
              intro v hv
              cases hv with
              | head => exact hstep.2.2
              | tail _ ht => exact hwf v ht
        · rw [hord] at hvs
          cases hvs

/-- Lockstep inductive soundness of `checkIrTypeAux` and `lowerTypeAux` across both
    acyclic types and out-of-line recursive `.ref` cycles. -/
private theorem checkIrTypeAux_lowerTypeAux_sound (lib : IrLibrary) :
    ∀ (fuel : Nat) (visiting inlineStructs : List String) (ctx : String) (t : IrType)
      (cs : ComputedShape) (ty : FidlType),
      checkIrTypeAux lib visiting fuel ctx t = .ok cs →
      VisitingOolInv lib cs.alignment visiting inlineStructs →
      lowerTypeAux lib visiting inlineStructs fuel t = .ok ty →
      ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty
  | 0, _, _, _, _, _, _, hchk, _, _ => by
    simp [checkIrTypeAux] at hchk
  | fuel + 1, visiting, inlineStructs, ctx, t, cs, ty, hchk, hinv, hlow => by
    have ⟨hrec, hsh⟩ := checkIrTypeAux_eq_recompute lib hchk
    change recomputeTypeShapeAux lib [] [] (63 + 1) t = .ok cs at hrec
    cases t with
    | primitive s _ =>
      simp only [lowerTypeAux] at hlow
      cases hlp : lowerPrim s with
      | error _ => simp [hlp] at hlow
      | ok p =>
        simp only [hlp, Except.ok.injEq] at hlow
        subst hlow
        rw [recomputeTypeShapeAux] at hrec
        simp only [primLayoutSize_of_lowerPrim hlp, Except.ok.injEq] at hrec
        subst hrec
        exact ⟨rfl, by simp [(prim_size_eq_align p).1], FidlTypeWf.prim p⟩
    | string maxLen nullable _ =>
      simp only [lowerTypeAux, Except.ok.injEq] at hlow
      subst hlow
      rw [recomputeTypeShapeAux.eq_def] at hrec
      dsimp only at hrec
      injection hrec with hcs
      subst hcs
      exact ⟨rfl, by simp, FidlTypeWf.string maxLen nullable⟩
    | vector elem maxLen nullable _ =>
      rw [checkIrTypeAux] at hchk
      have ⟨hnest, _, _⟩ := finishCheckIrShape_inv hchk
      cases he : checkIrTypeAux lib visiting fuel s!"{ctx}[]" elem with
      | error _ => simp [he] at hnest
      | ok el =>
        simp only [lowerTypeAux] at hlow
        cases hle : lowerTypeAux lib visiting [] fuel elem with
        | error _ => simp [hle] at hlow
        | ok ety =>
          simp only [hle, Except.ok.injEq] at hlow
          subst hlow
          have hcs8 : cs.inlineSize = 16 ∧ cs.alignment = 8 := by
            rw [recomputeTypeShapeAux.eq_def] at hrec
            dsimp only at hrec
            split at hrec
            · cases hrec
            · injection hrec with hcsEq
              subst hcsEq
              exact ⟨by simp, by simp⟩
          have hallVis : ∀ v ∈ visiting, DeclOolRefOk lib v := hinv.2 hcs8.2
          have hinvE : VisitingOolInv lib el.alignment visiting [] :=
            ⟨fun v hv _ => hallVis v hv, fun _ v hv => hallVis v hv⟩
          have ih := checkIrTypeAux_lowerTypeAux_sound lib fuel visiting []
            s!"{ctx}[]" elem el ety he hinvE hle
          exact ⟨hcs8.1.symm, by simp [hcs8.2], FidlTypeWf.vector maxLen nullable ih.2.2⟩
    | array elem count sh =>
      rw [checkIrTypeAux] at hchk
      dsimp only [IrType.shape] at hsh
      have ⟨hnest, _, _⟩ := finishCheckIrShape_inv hchk
      simp only [lowerTypeAux] at hlow
      cases hcnt : (count == 0) with
      | true =>
        simp only [hcnt, ↓reduceIte] at hnest
        cases hnest
      | false =>
        simp only [hcnt, Bool.false_eq_true, ↓reduceIte] at hnest hlow
        have hpos : 0 < count := by simp only [beq_eq_false_iff_ne] at hcnt; omega
        cases he : checkIrTypeAux lib visiting fuel s!"{ctx}[]" elem with
        | error _ => simp [he] at hnest
        | ok el =>
          simp only [he] at hnest
          split at hnest
          · cases hnest
          · rename_i harrEq
            simp only [Bool.or_eq_true, bne_iff_ne, ne_eq, not_or,
              Decidable.not_not] at harrEq
            cases hle : lowerTypeAux lib visiting inlineStructs fuel elem with
            | error _ => simp [hle] at hlow
            | ok ety =>
              simp only [hle, Except.ok.injEq] at hlow
              subst hlow
              have hcsSz : cs.inlineSize = count * el.inlineSize := by
                have : sh.inlineSize = cs.inlineSize := by rw [hsh]; rfl
                have : sh.inlineSize = count * el.inlineSize := harrEq.1
                omega
              have hcsAl : cs.alignment = el.alignment := by
                have : sh.alignment = cs.alignment := by rw [hsh]; rfl
                have : sh.alignment = el.alignment := harrEq.2
                omega
              have hinvE : VisitingOolInv lib el.alignment visiting inlineStructs := by
                rwa [← hcsAl]
              have ih := checkIrTypeAux_lowerTypeAux_sound lib fuel visiting inlineStructs
                s!"{ctx}[]" elem el ety he hinvE hle
              exact ⟨by simp [FidlType.inlineSize, ih.1, hcsSz],
                     by simp [ih.2.1, hcsAl],
                     FidlTypeWf.array hpos ih.2.2⟩
    | handle _ objType rights _ _ =>
      simp only [lowerTypeAux] at hlow
      cases hrange : (decide (objType ≥ 2 ^ 32) || decide (rights ≥ 2 ^ 32)) with
      | true =>
        simp only [hrange, ↓reduceIte] at hlow
        cases hlow
      | false =>
        simp only [hrange, Bool.false_eq_true, ↓reduceIte, Except.ok.injEq] at hlow
        subst hlow
        rw [recomputeTypeShapeAux] at hrec
        simp only [hrange, Bool.false_eq_true, ↓reduceIte, Except.ok.injEq] at hrec
        subst hrec
        exact ⟨rfl, by simp, FidlTypeWf.handle _⟩
    | endpoint _ _ _ _ =>
      simp only [lowerTypeAux] at hlow
      split at hlow
      · cases hlow
      · split at hlow
        · cases hlow
        · cases hlow
          rw [recomputeTypeShapeAux] at hrec
          injection hrec with hcs
          subst hcs
          exact ⟨rfl, by simp, FidlTypeWf.handle _⟩
    | internal s _ =>
      simp only [lowerTypeAux] at hlow
      cases hfe : (s == "framework_error") with
      | false =>
        simp only [hfe, Bool.false_eq_true, ↓reduceIte] at hlow
        cases hlow
      | true =>
        simp only [hfe, ↓reduceIte, Except.ok.injEq] at hlow
        subst hlow
        rw [recomputeTypeShapeAux] at hrec
        simp only [hfe, ↓reduceIte, Except.ok.injEq] at hrec
        subst hrec
        have hint : isIntPrim .int32 = true := rfl
        have hmems : ∀ m ∈ [frameworkErrUnknownMethod.toNat],
            m < 2 ^ (8 * FidlPrimType.int32.inlineSize) := by
          intro m hm
          rw [List.mem_singleton.mp hm]
          decide
        exact ⟨rfl, by simp [FidlPrimType.alignment, FidlPrimType.inlineSize],
          FidlTypeWf.strictEnum .int32 [frameworkErrUnknownMethod.toNat] hint hmems⟩
    | identifier name nullable sh =>
      rw [checkIrTypeAux] at hchk
      dsimp only [IrType.shape] at hsh
      have ⟨hnest, _, _⟩ := finishCheckIrShape_inv hchk
      · simp only [lowerTypeAux] at hlow
        cases hlk : lib.lookup name with
        | none => simp [hlk] at hnest
        | some decl =>
          simp only [hlk] at hnest hlow
          cases decl with
          | struct s =>
            simp only at hnest hlow
            cases hvis : visiting.contains name with
            | true =>
              simp only [hvis, ↓reduceIte] at hnest hlow
              have hmemVis : name ∈ visiting := List.contains_iff_mem.mp hvis
              cases nullable with
              | true =>
                simp only [Bool.not_true, Bool.false_and, Bool.false_eq_true, ↓reduceIte,
                  Except.ok.injEq] at hlow
                subst hlow
                have hcs8 : cs.inlineSize = 8 ∧ cs.alignment = 8 := by
                  rw [recomputeTypeShapeAux, hlk] at hrec
                  simp only [Bool.not_true, Bool.false_and, Bool.false_eq_true,
                    List.contains_nil, ↓reduceIte] at hrec
                  split at hrec
                  · cases hrec
                  · injection hrec with hcs
                    subst hcs
                    exact ⟨by simp, by simp⟩
                have hdecl := hinv.2 hcs8.2 name hmemVis
                unfold DeclOolRefOk at hdecl
                rw [hlk] at hdecl
                exact ⟨hcs8.1.symm, by simp [hcs8.2],
                       FidlTypeWf.box (FidlTypeWf.ref name hdecl.2.1 (Or.inr (Or.inr (Or.inr rfl))) hdecl.2.2)⟩
              | false =>
                cases hinl : inlineStructs.contains name with
                | true =>
                  simp only [Bool.not_false, Bool.true_and, hinl, ↓reduceIte] at hlow
                  cases hlow
                | false =>
                  simp only [Bool.not_false, Bool.true_and, hinl, Bool.false_eq_true,
                    ↓reduceIte, Except.ok.injEq] at hlow
                  subst hlow
                  have hnotInl : name ∉ inlineStructs := by
                    intro hm; rw [List.contains_iff_mem.mpr hm] at hinl; cases hinl
                  have hdecl := hinv.1 name hmemVis hnotInl
                  unfold DeclOolRefOk at hdecl
                  rw [hlk] at hdecl
                  cases hrS : recomputeTypeShape lib lowerFuel (.identifier name false s.shape) with
                  | error _ => simp [hrS] at hnest
                  | ok csS =>
                    simp only [hrS] at hnest
                    split at hnest
                    · cases hnest
                    · rename_i hsEq
                      have hsSh : s.shape = csS.toIrTypeShapeV2 :=
                        irTypeShapeV2_eq_of_bne_false hsEq
                      have hcsEq : csS = cs := by
                        change recomputeTypeShapeAux lib [] [] (63 + 1)
                          (.identifier name false s.shape) = .ok csS at hrS
                        have hsame : recomputeTypeShapeAux lib [] [] (63 + 1)
                            (.identifier name false s.shape) =
                          recomputeTypeShapeAux lib [] [] (63 + 1)
                            (.identifier name false sh) := rfl
                        rw [hsame, hrec] at hrS
                        injection hrS with hEq
                        exact hEq.symm
                      subst hcsEq
                      have hszEq : s.shape.inlineSize = csS.inlineSize := by rw [hsSh]; rfl
                      have halEq : s.shape.alignment = csS.alignment := by rw [hsSh]; rfl
                      exact ⟨hszEq, by simp [← halEq, hdecl.1],
                             FidlTypeWf.ref name hdecl.2.1 (Or.inr (Or.inr (Or.inr rfl))) hdecl.2.2⟩
            | false =>
              simp only [hvis, Bool.false_eq_true, ↓reduceIte] at hnest hlow
              split at hlow
              · cases hlow
              · cases hms : mapE (fun m => checkIrTypeAux lib (name :: visiting) fuel
                    s!"{name}.{m.name}" m.type) s.members with
                | error _ => simp [hms] at hnest
                | ok ms =>
                  simp only [hms] at hnest
                  split at hnest
                  · cases hnest
                  · rename_i hfm
                    split at hnest
                    · cases hnest
                    · rename_i hss
                      split at hnest
                      · cases hnest
                      · rename_i hrefSh
                        have hssEq : s.shape =
                            (finalizeCompiledShape (computeStructLayout ms).shape).toIrTypeShapeV2 :=
                          irTypeShapeV2_eq_of_bne_false hss
                        simp only [Bool.not_eq_true', Bool.not_eq_false, fieldShapesMatch,
                          beq_iff_eq] at hfm
                        have hmsValid : ∀ c ∈ ms, 0 < c.inlineSize ∧ isValidAlignment c.alignment := by
                          have haux : ∀ {xs : List IrStructMember} {ys : List ComputedShape},
                              mapE (fun m => checkIrTypeAux lib (name :: visiting) fuel
                                s!"{name}.{m.name}" m.type) xs = .ok ys →
                              ∀ y ∈ ys, 0 < y.inlineSize ∧ isValidAlignment y.alignment := by
                            intro xs
                            induction xs with
                            | nil => intro ys hm y hy; cases hm; cases hy
                            | cons x xs ih =>
                              intro ys hm y hy
                              unfold mapE at hm
                              cases hx : checkIrTypeAux lib (name :: visiting) fuel
                                  s!"{name}.{x.name}" x.type with
                              | error _ => simp [hx] at hm
                              | ok c0 =>
                                cases hrest : mapE (fun m => checkIrTypeAux lib (name :: visiting)
                                    fuel s!"{name}.{m.name}" m.type) xs with
                                | error _ => simp [hx, hrest] at hm
                                | ok ys' =>
                                  simp only [hx, hrest, Except.ok.injEq] at hm
                                  subst hm
                                  cases hy with
                                  | head =>
                                    have ⟨hr0, _⟩ := checkIrTypeAux_eq_recompute lib hx
                                    have hv0 := recomputeTypeShape_valid lib lowerFuel x.type y hr0
                                    exact ⟨hv0.2.1, hv0.1⟩
                                  | tail _ ht => exact ih hrest y ht
                          exact haux hms
                        have hsl := computeStructLayout_valid hmsValid
                        have hszEq : s.shape.inlineSize = (computeStructLayout ms).shape.inlineSize := by
                          rw [hssEq]; simp [ComputedShape.toIrTypeShapeV2]
                        have halEqS : s.shape.alignment = (computeStructLayout ms).shape.alignment := by
                          rw [hssEq]; simp [ComputedShape.toIrTypeShapeV2]
                        have hinvMems : ∀ c ∈ ms,
                            VisitingOolInv lib c.alignment (name :: visiting)
                              (if nullable then [name] else name :: inlineStructs) := by
                          intro c hc
                          have hcLe : c.alignment ≤ (computeStructLayout ms).shape.alignment :=
                            listMax_mem_le (List.mem_map.mpr ⟨c, hc, rfl⟩)
                          have hslLe8 : (computeStructLayout ms).shape.alignment ≤ 8 :=
                            isValidAlignment_le_8 hsl.1
                          cases nullable with
                          | true =>
                            have hcsAl8 : cs.alignment = 8 := by
                              rw [recomputeTypeShapeAux, hlk] at hrec
                              simp only [Bool.not_true, Bool.false_and, Bool.false_eq_true,
                                List.contains_nil, ↓reduceIte] at hrec
                              split at hrec
                              · cases hrec
                              · injection hrec with hcs
                                subst hcs
                                simp
                            have hallVis := hinv.2 hcsAl8
                            refine ⟨?_, ?_⟩
                            · intro v hv hnot
                              cases hv with
                              | head => exact absurd List.mem_cons_self hnot
                              | tail _ htv => exact hallVis v htv
                            · intro hc8 v hv
                              cases hv with
                              | head =>
                                have hs8 : s.shape.alignment = 8 := by omega
                                have hdvd8 : 8 ∣ s.shape.inlineSize := by
                                  rw [hszEq]; have := hsl.2.2.1; rwa [← halEqS, hs8] at this
                                unfold DeclOolRefOk; rw [hlk]
                                exact ⟨hs8, hszEq ▸ hsl.2.1, hdvd8⟩
                              | tail _ htv => exact hallVis v htv
                          | false =>
                            simp only [Bool.not_false, Bool.true_and] at hrefSh
                            have hrefEq : s.shape = sh := irTypeShapeV2_eq_of_bne_false hrefSh
                            have hcsAlEq : s.shape.alignment = cs.alignment := by
                              rw [hrefEq, hsh]; rfl
                            refine ⟨?_, ?_⟩
                            · intro v hv hnot
                              cases hv with
                              | head => exact absurd List.mem_cons_self hnot
                              | tail _ htv =>
                                exact hinv.1 v htv (fun hm => hnot (List.mem_cons_of_mem _ hm))
                            · intro hc8 v hv
                              have hs8 : s.shape.alignment = 8 := by omega
                              have hcs8 : cs.alignment = 8 := by omega
                              cases hv with
                              | head =>
                                have hdvd8 : 8 ∣ s.shape.inlineSize := by
                                  rw [hszEq]; have := hsl.2.2.1; rwa [← halEqS, hs8] at this
                                unfold DeclOolRefOk; rw [hlk]
                                exact ⟨hs8, hszEq ▸ hsl.2.1, hdvd8⟩
                              | tail _ htv => exact hinv.2 hcs8 v htv
                        split at hlow
                        · rename_i fs hfs
                          cases hlow
                          obtain ⟨hmap, halign, hwfF, hvalidC, hlen⟩ :=
                            lowerStructMembers_sound lib fuel (name :: visiting)
                              (if nullable then [name] else name :: inlineStructs) name
                              (fun ctx' t' cs' ty' hchk' hinv' hlow' =>
                                checkIrTypeAux_lowerTypeAux_sound lib fuel (name :: visiting)
                                  (if nullable then [name] else name :: inlineStructs)
                                  ctx' t' cs' ty' hchk' hinv' hlow')
                              s.members ms fs hinvMems hms hfs
                          have hoffs : s.members.map (fun m => m.fieldShape.offset) =
                              (placeFields 0 (ms.map fun m => (m.inlineSize, m.alignment))).1.map (·.1) := by
                            have h1 := congrArg (List.map Prod.fst) hfm
                            simp only [List.map_map, Function.comp_def] at h1
                            rw [h1]
                            exact attachPadding_offsets _ _
                          have hend : (placeFields 0 (ms.map fun m => (m.inlineSize, m.alignment))).2 ≤
                              (computeStructLayout ms).shape.inlineSize := by
                            cases ms with
                            | nil => simp [computeStructLayout, placeFields]
                            | cons _ _ =>
                              simp only [computeStructLayout, List.isEmpty_cons, Bool.false_eq_true,
                                ↓reduceIte]
                              exact alignUp_ge _ _
                          have hswf : StructFieldsWf s.shape.inlineSize 0 fs := by
                            rw [hszEq]
                            exact placeFields_structFieldsWf _ 0 s.members ms fs hvalidC hend hoffs hmap hlen
                          have hempty : fs = [] → s.shape.inlineSize = 1 := by
                            intro hfnil
                            subst hfnil
                            have hmsnil : ms = [] := by
                              have := mapE_length_eq hfs
                              cases ms with
                              | nil => rfl
                              | cons _ _ => simp at this hlen; omega
                            rw [hszEq]
                            exact (hsl.2.2.2.2.1 hmsnil).1
                          have hstructWf : FidlTypeWf (.struct s.shape.inlineSize fs s.resource) :=
                            FidlTypeWf.struct s.resource (hszEq ▸ hsl.2.1)
                              (halign ▸ hsl.1) (hszEq ▸ halign ▸ hsl.2.2.1) hempty hwfF hswf
                          cases nullable with
                          | true =>
                            have hcs8 : cs.inlineSize = 8 ∧ cs.alignment = 8 := by
                              rw [recomputeTypeShapeAux, hlk] at hrec
                              simp only [Bool.not_true, Bool.false_and, Bool.false_eq_true,
                                List.contains_nil, ↓reduceIte] at hrec
                              split at hrec
                              · cases hrec
                              · injection hrec with hcs
                                subst hcs
                                exact ⟨by simp, by simp⟩
                            simp only [↓reduceIte]
                            exact ⟨hcs8.1.symm, by simp [hcs8.2], FidlTypeWf.box hstructWf⟩
                          | false =>
                            simp only [Bool.not_false, Bool.true_and] at hrefSh
                            have hrefEq : s.shape = sh := irTypeShapeV2_eq_of_bne_false hrefSh
                            have hcsSz : s.shape.inlineSize = cs.inlineSize := by
                              rw [hrefEq, hsh]; rfl
                            have hcsAl : s.shape.alignment = cs.alignment := by
                              rw [hrefEq, hsh]; rfl
                            simp only [Bool.false_eq_true, ↓reduceIte]
                            refine ⟨hcsSz, ?_, hstructWf⟩
                            rw [schemaAlignment_struct, halign]
                            change (computeStructLayout ms).shape.alignment = cs.alignment
                            rw [← halEqS, hcsAl]
                        · cases hlow
          | table tb =>
            simp only at hnest hlow
            cases nullable with
            | true => cases hlow
            | false =>
              simp only [Bool.false_eq_true, ↓reduceIte] at hnest hlow
              have hcs8 : cs.inlineSize = 16 ∧ cs.alignment = 8 := by
                rw [recomputeTypeShapeAux, hlk] at hrec
                simp only [Bool.false_eq_true, List.contains_nil, ↓reduceIte] at hrec
                split at hrec
                · cases hrec
                · split at hrec
                  · cases hrec
                  · injection hrec with hcsEq
                    subst hcsEq
                    exact ⟨by simp, by simp⟩
              cases hvis : visiting.contains name with
              | true =>
                simp only [hvis, ↓reduceIte, Except.ok.injEq] at hlow
                subst hlow
                exact ⟨hcs8.1.symm, by simp [hcs8.2],
                       FidlTypeWf.ref name (by decide) (Or.inr (Or.inr (Or.inr rfl))) ⟨2, rfl⟩⟩
              | false =>
                simp only [hvis, Bool.false_eq_true, ↓reduceIte] at hnest hlow
                split at hnest
                · cases hnest
                · rename_i hords
                  simp only [Bool.not_eq_true', Bool.not_eq_false] at hords
                  split at hnest
                  · cases hnest
                  · rename_i ms hms
                    split at hlow
                    · cases hlow
                    · split at hlow
                      · rename_i fs hfs
                        cases hlow
                        have hallVis := hinv.2 hcs8.2
                        have hdeclT : DeclOolRefOk lib name := by
                          unfold DeclOolRefOk; rw [hlk]; trivial
                        have hinvT : ∀ al, VisitingOolInv lib al (name :: visiting) [] := by
                          intro _
                          refine ⟨?_, ?_⟩
                          · intro v hv _
                            cases hv with
                            | head => exact hdeclT
                            | tail _ htv => exact hallVis v htv
                          · intro _ v hv
                            cases hv with
                            | head => exact hdeclT
                            | tail _ htv => exact hallVis v htv
                        obtain ⟨hordEq, hwfF⟩ :=
                          lowerTableMembers_sound lib fuel (name :: visiting) [] name
                            (fun ctx' t' cs' ty' hchk' hlow' =>
                              checkIrTypeAux_lowerTypeAux_sound lib fuel (name :: visiting) []
                                ctx' t' cs' ty' hchk' (hinvT cs'.alignment) hlow')
                            tb.members ms fs hms hfs
                        refine ⟨hcs8.1.symm, by simp [hcs8.2], FidlTypeWf.table tb.resource ?_ hwfF⟩
                        rw [hordEq]
                        exact checkStrictOrdinals_sound hords
                      · cases hlow
          | union u =>
            simp only at hnest hlow
            have hcs8 : cs.inlineSize = 16 ∧ cs.alignment = 8 := by
              rw [recomputeTypeShapeAux, hlk] at hrec
              simp only [List.contains_nil, Bool.false_eq_true, ↓reduceIte] at hrec
              split at hrec
              · cases hrec
              · split at hrec
                · cases hrec
                · injection hrec with hcsEq
                  subst hcsEq
                  exact ⟨by simp, by simp⟩
            cases hvis : visiting.contains name with
            | true =>
              simp only [hvis, ↓reduceIte, Except.ok.injEq] at hlow
              subst hlow
              exact ⟨hcs8.1.symm, by simp [hcs8.2],
                     FidlTypeWf.ref _ (by decide) (Or.inr (Or.inr (Or.inr rfl))) ⟨2, rfl⟩⟩
            | false =>
              simp only [hvis, Bool.false_eq_true, ↓reduceIte] at hnest hlow
              split at hnest
              · cases hnest
              · rename_i hords
                simp only [Bool.or_eq_true, not_or] at hords
                have hords1 : checkStrictOrdinals 0 (u.members.map (·.ordinal)) = true := by
                  have h := hords.1
                  simp only [Bool.not_eq_true', Bool.not_eq_false] at h
                  exact h
                cases hms : mapE (fun m => checkIrTypeAux lib (name :: visiting) fuel
                    s!"{name}.{m.name}" m.type) u.members with
                | error _ => simp [hms] at hnest
                | ok ms =>
                  split at hlow
                  · cases hlow
                  · split at hlow
                    · rename_i vs hvs
                      cases hlow
                      have hallVis := hinv.2 hcs8.2
                      have hdeclU : DeclOolRefOk lib name := by
                        unfold DeclOolRefOk; rw [hlk]; trivial
                      have hinvU : ∀ al, VisitingOolInv lib al (name :: visiting) [] := by
                        intro _
                        refine ⟨?_, ?_⟩
                        · intro v hv _
                          cases hv with
                          | head => exact hdeclU
                          | tail _ htv => exact hallVis v htv
                        · intro _ v hv
                          cases hv with
                          | head => exact hdeclU
                          | tail _ htv => exact hallVis v htv
                      obtain ⟨hordEq, hwfV⟩ :=
                        lowerUnionMembers_sound lib fuel (name :: visiting) [] name
                          (fun ctx' t' cs' ty' hchk' hlow' =>
                            checkIrTypeAux_lowerTypeAux_sound lib fuel (name :: visiting) []
                              ctx' t' cs' ty' hchk' (hinvU cs'.alignment) hlow')
                          u.members ms vs hms hvs
                      refine ⟨hcs8.1.symm, by simp [hcs8.2],
                              FidlTypeWf.union (!u.strict) nullable u.resource ?_ hwfV⟩
                      rw [hordEq]
                      exact checkStrictOrdinals_sound hords1
                    · cases hlow
          | enum en =>
            simp only at hlow
            cases nullable with
            | true => cases hlow
            | false =>
              simp only [Bool.false_eq_true, ↓reduceIte] at hlow
              cases hlp : lowerPrim en.subtype with
              | error _ => simp [hlp] at hlow
              | ok p =>
                simp only [hlp] at hlow
                cases hem : enumMemberRawVals p en.members with
                | error _ => simp [hem] at hlow
                | ok ms =>
                  simp only [hem, Except.ok.injEq] at hlow
                  subst hlow
                  rw [recomputeTypeShapeAux, hlk] at hrec
                  simp only [Bool.false_eq_true, ↓reduceIte] at hrec
                  rw [primLayoutSize_of_lowerPrim hlp] at hrec
                  injection hrec with hcs
                  subst hcs
                  obtain ⟨hint, hmems⟩ := enumMemberRawVals_valid hem
                  split
                  · exact ⟨rfl, by simp [(prim_size_eq_align p).1],
                           FidlTypeWf.strictEnum p ms hint hmems⟩
                  · exact ⟨rfl, by simp [(prim_size_eq_align p).1], FidlTypeWf.prim p⟩
          | bits b =>
            simp only at hlow
            cases nullable with
            | true => cases hlow
            | false =>
              simp only [Bool.false_eq_true, ↓reduceIte] at hlow
              cases hlp : lowerPrim b.subtype with
              | error _ => simp [hlp] at hlow
              | ok p =>
                simp only [hlp] at hlow
                cases hvb : validateBitsMembers p b.mask b.members with
                | error _ => simp [hvb] at hlow
                | ok _ =>
                  simp only [hvb, Except.ok.injEq] at hlow
                  subst hlow
                  rw [recomputeTypeShapeAux, hlk] at hrec
                  simp only [Bool.false_eq_true, ↓reduceIte] at hrec
                  rw [primLayoutSize_of_lowerPrim hlp] at hrec
                  injection hrec with hcs
                  subst hcs
                  obtain ⟨hu, hmask⟩ := validateBitsMembers_valid hvb
                  split
                  · exact ⟨rfl, by simp [(prim_size_eq_align p).1],
                           FidlTypeWf.strictBits p b.mask hu hmask⟩
                  · exact ⟨rfl, by simp [(prim_size_eq_align p).1], FidlTypeWf.prim p⟩
          | protocol p =>
            cases hp1 : (p.protocolTransport != "Channel") with
            | true =>
              simp only [hp1, ↓reduceIte] at hlow
              cases hlow
            | false =>
              simp only [hp1, Bool.false_eq_true, ↓reduceIte] at hlow
              cases hp2 : (lib.endpointTransport name != "Channel") with
              | true =>
                simp only [hp2, ↓reduceIte] at hlow
                cases hlow
              | false =>
                simp only [hp2, Bool.false_eq_true, ↓reduceIte, Except.ok.injEq] at hlow
                subst hlow
                rw [recomputeTypeShapeAux, hlk] at hrec
                injection hrec with hcs
                subst hcs
                exact ⟨rfl, by simp, FidlTypeWf.handle _⟩

/-- Main type-level soundness theorem: whenever `checkIrType` accepts an IR type with
    recomputed shape `cs` and `lowerType` lowers it to `ty : FidlType`, the lowered type's
    `FidlType.inlineSize` and `schemaAlignment` equal `cs.inlineSize` and `cs.alignment`,
    and `ty` satisfies deep FIDL v2 structural well-formedness `FidlTypeWf`. -/
theorem checkIrType_lowerType_sound (lib : IrLibrary)
    (fuel : Nat) (ctx : String) (t : IrType) (cs : ComputedShape) (ty : FidlType)
    (hchk : checkIrType lib fuel ctx t = .ok cs)
    (hlow : lowerType lib fuel t = .ok ty) :
    ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty :=
  checkIrTypeAux_lowerTypeAux_sound lib fuel [] [] ctx t cs ty hchk
    (And.intro (fun _ hv _ => by cases hv) (fun _ _ hv => by cases hv)) hlow

/-! ### Library-Level Soundness of `validateIrLayouts` & `validateIrOrdinals` -/

/-- Helper extracting the `mapE` check result and distinct-name invariant from `validateIrLayouts`. -/
theorem validateIrLayouts_parts {lib : IrLibrary} (h : validateIrLayouts lib = .ok ()) :
    (allDeclNames lib).Nodup ∧
    (∀ s ∈ lib.structs, ∃ cs, checkIrType lib lowerFuel s.name (.identifier s.name false s.shape) = .ok cs) ∧
    (∀ t ∈ lib.tables, ∃ cs, checkIrType lib lowerFuel t.name (.identifier t.name false t.shape) = .ok cs) ∧
    (∀ u ∈ lib.unions, ∃ cs, checkIrType lib lowerFuel u.name (.identifier u.name false u.shape) = .ok cs) ∧
    (∀ p ∈ lib.protocols, ∀ m ∈ p.methods,
      (∀ rt, m.requestPayload = some rt →
        ∃ cs, checkIrType lib lowerFuel s!"{p.name}.{m.name} request" rt = .ok cs) ∧
      (∀ rt, m.responsePayload = some rt →
        ∃ cs, checkIrType lib lowerFuel s!"{p.name}.{m.name} response" rt = .ok cs)) := by
  unfold validateIrLayouts at h
  split at h
  · cases h
  · rename_i hnd
    simp only [Bool.not_eq_true', Bool.not_eq_false] at hnd
    dsimp only at h
    split at h
    · cases h
    · rename_i res hm
      have hmem := mapE_mem hm
      refine ⟨namesDistinct_nodup hnd, ?_, ?_, ?_, ?_⟩
      · intro s hs
        obtain ⟨cs, _, hcs⟩ := hmem (s.name, IrType.identifier s.name false s.shape) (by
          simp only [List.mem_append, List.mem_map]
          exact Or.inl (Or.inl (Or.inl ⟨s, hs, rfl⟩)))
        exact ⟨cs, hcs⟩
      · intro t ht
        obtain ⟨cs, _, hcs⟩ := hmem (t.name, IrType.identifier t.name false t.shape) (by
          simp only [List.mem_append, List.mem_map]
          exact Or.inl (Or.inl (Or.inr ⟨t, ht, rfl⟩)))
        exact ⟨cs, hcs⟩
      · intro u hu
        obtain ⟨cs, _, hcs⟩ := hmem (u.name, IrType.identifier u.name false u.shape) (by
          simp only [List.mem_append, List.mem_map]
          exact Or.inl (Or.inr ⟨u, hu, rfl⟩))
        exact ⟨cs, hcs⟩
      · intro p hp m hm'
        constructor
        · intro rt hrt
          obtain ⟨cs, _, hcs⟩ := hmem (s!"{p.name}.{m.name} request", rt) (by
            apply List.mem_append.mpr; right
            apply List.mem_flatMap.mpr; refine ⟨p, hp, ?_⟩
            apply List.mem_flatMap.mpr; refine ⟨m, hm', ?_⟩
            apply List.mem_append.mpr; left
            simp [hrt])
          exact ⟨cs, hcs⟩
        · intro rt hrt
          obtain ⟨cs, _, hcs⟩ := hmem (s!"{p.name}.{m.name} response", rt) (by
            apply List.mem_append.mpr; right
            apply List.mem_flatMap.mpr; refine ⟨p, hp, ?_⟩
            apply List.mem_flatMap.mpr; refine ⟨m, hm', ?_⟩
            apply List.mem_append.mpr; right
            simp [hrt])
          exact ⟨cs, hcs⟩

/-- Soundness of `validateIrLayouts` for every struct declaration lowered by `lowerType`:
    its lowered `FidlType` is a `.struct` matching first-principles inline size, alignment,
    naturally-aligned non-overlapping offsets, `field_shape_v2` padding, and `FidlTypeWf`. -/
theorem validateIrLayouts_struct_sound {lib : IrLibrary}
    (hv : validateIrLayouts lib = .ok ()) {s : IrStruct} (hs : s ∈ lib.structs)
    {ty : FidlType} (hl : lowerType lib lowerFuel (.identifier s.name false default) = .ok ty) :
    ∃ cs fs,
      recomputeTypeShape lib lowerFuel (.identifier s.name false default) = .ok cs ∧
      ty = .struct s.shape.inlineSize fs s.resource ∧
      ty.inlineSize = cs.inlineSize ∧
      schemaAlignment ty = cs.alignment ∧
      s.shape = cs.toIrTypeShapeV2 ∧
      FidlTypeWf ty ∧
      StructFieldsWf s.shape.inlineSize 0 fs ∧
      SchemaStructLayoutOk s.shape.inlineSize 0 fs := by
  obtain ⟨hnd, hstructs, _, _, _⟩ := validateIrLayouts_parts hv
  obtain ⟨cs, hchk⟩ := hstructs s hs
  have hlowEq : lowerType lib lowerFuel (.identifier s.name false s.shape) = .ok ty := hl
  have hsound := checkIrType_lowerType_sound lib lowerFuel s.name _ cs ty hchk hlowEq
  have ⟨hrec, hsh⟩ := checkIrType_eq_recompute lib lowerFuel s.name _ cs hchk
  have hrecDef : recomputeTypeShape lib lowerFuel (.identifier s.name false default) = .ok cs := hrec
  have hlk := lookup_struct_of_distinct hnd hs
  -- Unpack `ty = .struct s.shape.inlineSize fs s.resource` from `hl`.
  have htyShape : ∃ fs, ty = .struct s.shape.inlineSize fs s.resource := by
    change lowerType lib (63 + 1) (.identifier s.name false default) = .ok ty at hl
    rw [lowerType, lowerTypeAux] at hl
    simp only [hlk, List.contains_nil, Bool.false_eq_true, ↓reduceIte] at hl
    split at hl
    · cases hl
    · split at hl
      · rename_i fs _
        cases hl; exact ⟨fs, rfl⟩
      · cases hl
  obtain ⟨fs, hty⟩ := htyShape
  have hswf : StructFieldsWf s.shape.inlineSize 0 fs := by
    rw [hty] at hsound
    cases hsound.2.2 with
    | struct _ _ _ _ _ _ hswf => exact hswf
  exact ⟨cs, fs, hrecDef, hty, hsound.1, hsound.2.1, hsh, hsound.2.2, hswf,
         structFieldsWf_implies_schemaLayoutOk hswf⟩

/-- Soundness of `validateIrLayouts` for every table declaration lowered by `lowerType`. -/
theorem validateIrLayouts_table_sound {lib : IrLibrary}
    (hv : validateIrLayouts lib = .ok ()) {tb : IrTable} (htb : tb ∈ lib.tables)
    {ty : FidlType} (hl : lowerType lib lowerFuel (.identifier tb.name false default) = .ok ty) :
    ∃ cs fs,
      recomputeTypeShape lib lowerFuel (.identifier tb.name false default) = .ok cs ∧
      ty = .table fs tb.resource ∧
      ty.inlineSize = 16 ∧
      schemaAlignment ty = 8 ∧
      cs.inlineSize = 16 ∧
      cs.alignment = 8 ∧
      tb.shape = cs.toIrTypeShapeV2 ∧
      StrictOrdinalsFrom 0 (fs.map (·.ordinal)) ∧
      FidlTypeWf ty := by
  obtain ⟨hnd, _, htables, _, _⟩ := validateIrLayouts_parts hv
  obtain ⟨cs, hchk⟩ := htables tb htb
  have hsound := checkIrType_lowerType_sound lib lowerFuel tb.name _ cs ty hchk hl
  have ⟨hrec, hsh⟩ := checkIrType_eq_recompute lib lowerFuel tb.name _ cs hchk
  have hlk := lookup_table_of_distinct hnd htb
  have htyShape : ∃ fs, ty = .table fs tb.resource := by
    change lowerType lib (63 + 1) (.identifier tb.name false default) = .ok ty at hl
    rw [lowerType, lowerTypeAux] at hl
    simp only [hlk, List.contains_nil, Bool.false_eq_true, ↓reduceIte] at hl
    split at hl
    · cases hl
    · split at hl
      · rename_i fs _
        cases hl; exact ⟨fs, rfl⟩
      · cases hl
  obtain ⟨fs, hty⟩ := htyShape
  have hords : StrictOrdinalsFrom 0 (fs.map (·.ordinal)) := by
    rw [hty] at hsound
    cases hsound.2.2 with
    | table _ ho _ => exact ho
  have hsz : ty.inlineSize = 16 := by rw [hty]; rfl
  have hal : schemaAlignment ty = 8 := by rw [hty]; simp
  exact ⟨cs, fs, hrec, hty, hsz, hal, hsound.1.symm.trans hsz, hsound.2.1.symm.trans hal,
         hsh, hords, hsound.2.2⟩

/-- Soundness of `validateIrLayouts` for every union declaration lowered by `lowerType`. -/
theorem validateIrLayouts_union_sound {lib : IrLibrary}
    (hv : validateIrLayouts lib = .ok ()) {u : IrUnion} (hu : u ∈ lib.unions)
    {ty : FidlType} (hl : lowerType lib lowerFuel (.identifier u.name false default) = .ok ty) :
    ∃ cs vs,
      recomputeTypeShape lib lowerFuel (.identifier u.name false default) = .ok cs ∧
      ty = .union vs (!u.strict) false u.resource ∧
      ty.inlineSize = 16 ∧
      schemaAlignment ty = 8 ∧
      cs.inlineSize = 16 ∧
      cs.alignment = 8 ∧
      u.shape = cs.toIrTypeShapeV2 ∧
      StrictOrdinalsFrom 0 (vs.map (·.ordinal.toNat)) ∧
      FidlTypeWf ty := by
  obtain ⟨hnd, _, _, hunions, _⟩ := validateIrLayouts_parts hv
  obtain ⟨cs, hchk⟩ := hunions u hu
  have hsound := checkIrType_lowerType_sound lib lowerFuel u.name _ cs ty hchk hl
  have ⟨hrec, hsh⟩ := checkIrType_eq_recompute lib lowerFuel u.name _ cs hchk
  have hlk := lookup_union_of_distinct hnd hu
  have htyShape : ∃ vs, ty = .union vs (!u.strict) false u.resource := by
    change lowerType lib (63 + 1) (.identifier u.name false default) = .ok ty at hl
    rw [lowerType, lowerTypeAux] at hl
    simp only [hlk, List.contains_nil, Bool.false_eq_true, ↓reduceIte] at hl
    split at hl
    · cases hl
    · split at hl
      · rename_i vs _
        cases hl; exact ⟨vs, rfl⟩
      · cases hl
  obtain ⟨vs, hty⟩ := htyShape
  have hords : StrictOrdinalsFrom 0 (vs.map (·.ordinal.toNat)) := by
    rw [hty] at hsound
    cases hsound.2.2 with
    | union _ _ _ ho _ => exact ho
  have hsz : ty.inlineSize = 16 := by rw [hty]; rfl
  have hal : schemaAlignment ty = 8 := by rw [hty]; simp
  exact ⟨cs, vs, hrec, hty, hsz, hal, hsound.1.symm.trans hsz, hsound.2.1.symm.trans hal,
         hsh, hords, hsound.2.2⟩

private theorem lowerPayload_check_sound {lib : IrLibrary} {ctx : String} {pay : Option IrType}
    {res : Option FidlType} {ty : FidlType}
    (hchk : ∀ rt, pay = some rt → ∃ cs, checkIrType lib lowerFuel ctx rt = .ok cs)
    (hlp : lowerPayload lib pay = .ok res)
    (hres : res = some ty) :
    ∃ rt cs, pay = some rt ∧
      recomputeTypeShape lib lowerFuel rt = .ok cs ∧
      ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty := by
  subst hres
  cases hmp : pay with
  | none => simp [lowerPayload, hmp] at hlp
  | some rt =>
    simp only [lowerPayload, hmp] at hlp
    cases hlt : lowerType lib lowerFuel rt with
    | error _ => simp [hlt] at hlp
    | ok ty' =>
      simp only [hlt, Except.ok.injEq, Option.some.injEq] at hlp
      subst hlp
      obtain ⟨cs, hc⟩ := hchk rt hmp
      have hs := checkIrType_lowerType_sound lib lowerFuel ctx rt cs ty' hc hlt
      have ⟨hrec, _⟩ := checkIrType_eq_recompute lib lowerFuel ctx rt cs hc
      exact ⟨rt, cs, rfl, hrec, hs.1, hs.2.1, hs.2.2⟩

/-- Soundness of `validateIrLayouts` for every lowered protocol method payload. -/
theorem validateIrLayouts_method_sound {lib : IrLibrary}
    (hv : validateIrLayouts lib = .ok ()) {p : IrProtocol} (hp : p ∈ lib.protocols)
    {m : IrMethod} (hm : m ∈ p.methods) {fm : FidlMethod} (hl : lowerMethod lib m = .ok fm) :
    (∀ ty, fm.requestType = some ty →
      ∃ rt cs, m.requestPayload = some rt ∧
        recomputeTypeShape lib lowerFuel rt = .ok cs ∧
        ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty) ∧
    (∀ ty, fm.responseType = some ty →
      ∃ rt cs, m.responsePayload = some rt ∧
        recomputeTypeShape lib lowerFuel rt = .ok cs ∧
        ty.inlineSize = cs.inlineSize ∧ schemaAlignment ty = cs.alignment ∧ FidlTypeWf ty) := by
  obtain ⟨_, _, _, _, hmethods⟩ := validateIrLayouts_parts hv
  obtain ⟨hreqChk, hrespChk⟩ := hmethods p hp m hm
  unfold lowerMethod at hl
  split at hl
  · cases hl
  · cases hreqF : m.hasRequest <;> cases hrespF : m.hasResponse <;>
      simp only [hreqF, hrespF] at hl
    · cases hl
    · cases hrp : m.requestPayload with
      | some _ => simp only [hrp] at hl; cases hl
      | none =>
        simp only [hrp] at hl
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp only [hr] at hl; cases hl
        | ok resp =>
          simp only [hr, Except.ok.injEq] at hl
          subst hl
          refine ⟨fun ty hty => by simp [FidlMethod.requestType, FidlMethodKind.requestType] at hty,
                  fun ty hty => lowerPayload_check_sound hrespChk hr ?_⟩
          simpa [FidlMethod.responseType, FidlMethodKind.responseType] using hty
    · cases hsp : m.responsePayload with
      | some _ => simp only [hsp] at hl; cases hl
      | none =>
        simp only [hsp] at hl
        cases hq : lowerPayload lib m.requestPayload with
        | error _ => simp only [hq] at hl; cases hl
        | ok req =>
          simp only [hq, Except.ok.injEq] at hl
          subst hl
          refine ⟨fun ty hty => lowerPayload_check_sound hreqChk hq ?_,
                  fun ty hty => by simp [FidlMethod.responseType, FidlMethodKind.responseType] at hty⟩
          simpa [FidlMethod.requestType, FidlMethodKind.requestType] using hty
    · cases hq : lowerPayload lib m.requestPayload with
      | error _ => simp only [hq] at hl; cases hl
      | ok req =>
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp only [hq, hr] at hl; cases hl
        | ok resp =>
          simp only [hq, hr, Except.ok.injEq] at hl
          subst hl
          refine ⟨fun ty hty => lowerPayload_check_sound hreqChk hq ?_,
                  fun ty hty => lowerPayload_check_sound hrespChk hr ?_⟩
          · simpa [FidlMethod.requestType, FidlMethodKind.requestType] using hty
          · simpa [FidlMethod.responseType, FidlMethodKind.responseType] using hty

/-- Soundness of `ordinalsDistinct` (duplicated locally so `LayoutCheck` stays self-contained). -/
theorem ordinalsDistinct_nodup_local :
    ∀ {os : List Nat}, ordinalsDistinct os = true → os.Nodup
  | [], _ => List.nodup_nil
  | o :: os, h => by
    simp only [ordinalsDistinct, Bool.and_eq_true, Bool.not_eq_true'] at h
    refine List.nodup_cons.mpr ⟨?_, ordinalsDistinct_nodup_local h.2⟩
    intro hmem
    have : os.contains o = true := List.contains_iff_mem.mpr hmem
    rw [this] at h
    cases h.1

/-- Soundness of `validateIrOrdinalsWith`: every protocol has pairwise-distinct method
    ordinals, and every method's ordinal is non-zero, strictly below `2^63`, and equal to
    its RFC-0029 SHA-256 ordinal. -/
theorem validateIrOrdinalsWith_sound {selectors : SelectorMap} {lib : IrLibrary}
    (h : validateIrOrdinalsWith selectors lib = .ok ()) :
    ∀ p ∈ lib.protocols,
      (p.methods.map (·.ordinal)).Nodup ∧
      ∀ m ∈ p.methods,
        m.ordinal ≠ 0 ∧
        m.ordinal < 2 ^ 63 ∧
        m.ordinal = (expectedMethodOrdinal selectors lib.name p.name m.name).toNat := by
  unfold validateIrOrdinalsWith at h
  cases hm : mapE (checkProtocolOrdinals selectors lib.name) lib.protocols with
  | error e => simp [hm] at h
  | ok _ =>
    intro p hp
    obtain ⟨_, _, hpc⟩ := mapE_mem hm p hp
    unfold checkProtocolOrdinals at hpc
    split at hpc
    · cases hpc
    · rename_i hdist
      simp only [Bool.not_eq_true', Bool.not_eq_false] at hdist
      cases hmm : mapE (checkMethodOrdinal selectors lib.name p.name) p.methods with
      | error e => simp [hmm] at hpc
      | ok _ =>
        refine ⟨ordinalsDistinct_nodup_local hdist, ?_⟩
        intro m hmp
        obtain ⟨_, _, hmc⟩ := mapE_mem hmm m hmp
        unfold checkMethodOrdinal at hmc
        dsimp only at hmc
        split at hmc
        · cases hmc
        · rename_i hnz
          split at hmc
          · cases hmc
          · rename_i heq
            simp only [beq_iff_eq] at hnz
            simp only [bne_iff_ne, ne_eq, Decidable.not_not] at heq
            have hlt : (expectedMethodOrdinal selectors lib.name p.name m.name).toNat < 2 ^ 63 :=
              fidlSelectorOrdinal_lt_2_63 _
            exact ⟨hnz, heq ▸ hlt, heq⟩

/-- Default `validateIrOrdinals` (no `@selector` overrides) implies every method ordinal
    equals `fidlMethodOrdinal` applied to the protocol's `(library, shortName)` and method name. -/
theorem validateIrOrdinals_sound {lib : IrLibrary} (h : validateIrOrdinals lib = .ok ()) :
    ∀ p ∈ lib.protocols,
      (p.methods.map (·.ordinal)).Nodup ∧
      ∀ m ∈ p.methods,
        let (pLib, pShort) := splitQualified lib.name p.name
        m.ordinal ≠ 0 ∧
        m.ordinal < 2 ^ 63 ∧
        m.ordinal = (fidlMethodOrdinal pLib pShort m.name).toNat := by
  intro p hp
  obtain ⟨hnd, hm⟩ := validateIrOrdinalsWith_sound h p hp
  refine ⟨hnd, ?_⟩
  intro m hmp
  obtain ⟨hnz, hlt, heq⟩ := hm m hmp
  refine ⟨hnz, hlt, ?_⟩
  unfold expectedMethodOrdinal resolveMethodSelector findSelectorOverride at heq
  unfold fidlMethodOrdinal
  exact heq

end FidlgenCurry.Verify.LayoutCheck
