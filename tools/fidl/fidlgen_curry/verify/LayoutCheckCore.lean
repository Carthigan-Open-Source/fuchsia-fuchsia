/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Part 1/2 of `LayoutCheck` (re-exported by the `LayoutCheck.lean` barrel):

Alignment primitives, schema well-formedness predicates, first-principles FIDL v2
layout recomputation, translation-validation checkers, RFC-0029 ordinal validation, and
struct layout invariant proofs.
-/
import Lean.Data.Json
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.verify.Sha256
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.Verify.LayoutCheck

open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.Verify.Sha256
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Alignment & Arithmetic Primitives -/

/-- Valid FIDL v2 natural alignments (`1`, `2`, `4`, or `8` bytes). -/
def isValidAlignment (a : Nat) : Prop :=
  a = 1 ∨ a = 2 ∨ a = 4 ∨ a = 8

/-- Saturating 32-bit unsigned addition (`FIDL_MAX_SIZE = 0xffffffff`). -/
def satAdd32 (a b : Nat) : Nat :=
  min 0xffffffff (a + b)

/-- Saturating 32-bit unsigned multiplication (`FIDL_MAX_SIZE = 0xffffffff`). -/
def satMul32 (a b : Nat) : Nat :=
  min 0xffffffff (a * b)

theorem isValidAlignment_pos {a : Nat} (h : isValidAlignment a) : 0 < a := by
  rcases h with rfl | rfl | rfl | rfl <;> omega

theorem isValidAlignment_le_8 {a : Nat} (h : isValidAlignment a) : a ≤ 8 := by
  rcases h with rfl | rfl | rfl | rfl <;> omega

theorem isValidAlignment_max {a b : Nat} (ha : isValidAlignment a) (hb : isValidAlignment b) :
    isValidAlignment (max a b) := by
  rcases ha with rfl | rfl | rfl | rfl <;> rcases hb with rfl | rfl | rfl | rfl <;>
    simp [isValidAlignment]

theorem alignUp_ge (n a : Nat) : n ≤ alignUp n a := by
  unfold alignUp
  split
  · exact Nat.le_refl n
  · rename_i ha
    have hdm := Nat.div_add_mod (n + a - 1) a
    have hlt := Nat.mod_lt (n + a - 1) (by omega : 0 < a)
    rw [Nat.mul_comm] at hdm
    generalize (n + a - 1) / a * a = q at *
    generalize (n + a - 1) % a = r at *
    omega

theorem alignUp_dvd (n a : Nat) (ha : 0 < a) : a ∣ alignUp n a := by
  unfold alignUp
  split
  · have : a = 1 := by omega
    subst this
    exact Nat.one_dvd n
  · exact Nat.dvd_mul_left a _

theorem alignUp_sub_lt (n a : Nat) (ha : 0 < a) : alignUp n a - n < a := by
  unfold alignUp
  split
  · omega
  · rename_i hgt
    have hdm := Nat.div_add_mod (n + a - 1) a
    have hlt := Nat.mod_lt (n + a - 1) ha
    rw [Nat.mul_comm] at hdm
    generalize (n + a - 1) / a * a = q at *
    generalize (n + a - 1) % a = r at *
    omega

theorem alignUp_zero (a : Nat) : alignUp 0 a = 0 := by
  unfold alignUp
  split
  · rfl
  · rename_i hgt
    have hdiv : (a - 1) / a = 0 := Nat.div_eq_of_lt (by omega)
    simp [hdiv]

theorem alignUp_pos_of_pos {n a : Nat} (hn : 0 < n) : 0 < alignUp n a := by
  have := alignUp_ge n a
  omega

theorem listMax_ge {xs : List Nat} {acc : Nat} : acc ≤ xs.foldl max acc := by
  induction xs generalizing acc with
  | nil => exact Nat.le_refl acc
  | cons x xs ih =>
    simp only [List.foldl_cons]
    exact Nat.le_trans (Nat.le_max_left acc x) ih

theorem listMax_mem_le {xs : List Nat} {acc x : Nat} (hx : x ∈ xs) :
    x ≤ xs.foldl max acc := by
  induction xs generalizing acc with
  | nil => cases hx
  | cons y ys ih =>
    simp only [List.foldl_cons]
    cases hx with
    | head => exact Nat.le_trans (Nat.le_max_right acc x) listMax_ge
    | tail _ hmem => exact ih hmem

theorem listMax_valid {xs : List Nat} {acc : Nat} (hacc : isValidAlignment acc)
    (hxs : ∀ x ∈ xs, isValidAlignment x) :
    isValidAlignment (xs.foldl max acc) := by
  induction xs generalizing acc with
  | nil => exact hacc
  | cons x xs ih =>
    simp only [List.foldl_cons]
    exact ih (isValidAlignment_max hacc (hxs x List.mem_cons_self))
      (fun y hy => hxs y (List.mem_cons_of_mem _ hy))

theorem foldl_max_one_eq_foldr_max_one (xs : List Nat) :
    xs.foldl max 1 = xs.foldr max 1 := by
  have hge : ∀ ys : List Nat, 1 ≤ ys.foldr max 1 := by
    intro ys
    induction ys with
    | nil => exact Nat.le_refl 1
    | cons y ys ih =>
      simp only [List.foldr_cons]
      exact Nat.le_trans ih (Nat.le_max_right y _)
  suffices ∀ acc, 1 ≤ acc → xs.foldl max acc = max acc (xs.foldr max 1) by
    rw [this 1 (Nat.le_refl 1), Nat.max_eq_right (hge xs)]
  induction xs with
  | nil =>
    intro acc hacc
    simp only [List.foldl_nil, List.foldr_nil]
    exact (Nat.max_eq_left hacc).symm
  | cons x xs ih =>
    intro acc hacc
    simp only [List.foldl_cons, List.foldr_cons]
    rw [ih (max acc x) (Nat.le_trans hacc (Nat.le_max_left acc x))]
    exact Nat.max_assoc acc x (xs.foldr max 1)

/-! ### Schema Alignment & Well-Formedness Predicates -/

mutual
  /-- Natural FIDL v2 alignment of a lowered `FidlType` descriptor (identical to trusted
      `Sdk.Vx.Tcb.Fidl.Schema.FidlType.alignment`, proved in `schemaAlignment_eq_tcb`). -/
  def schemaAlignment : FidlType → Nat
    | .prim p => p.alignment
    | .string _ _ => 8
    | .vector _ _ _ => 8
    | .array elem _ => schemaAlignment elem
    | .struct _ fields _ => schemaFieldsAlignment fields
    | .table _ _ => 8
    | .union _ _ _ _ => 8
    | .handle _ => 4
    | .strictEnum p _ => p.alignment
    | .strictBits p _ => p.alignment
    | .box _ => 8
    | .ref _ _ align => align
  termination_by t => sizeOf t
  decreasing_by
    all_goals (simp_wf; try omega)

  /-- Maximum natural alignment of a list of struct fields (minimum 1 for empty structs). -/
  def schemaFieldsAlignment : List FidlField → Nat
    | [] => 1
    | f :: fs => max (schemaAlignment f.ty) (schemaFieldsAlignment fs)
  termination_by fs => sizeOf fs
  decreasing_by
    · cases f; simp_wf; omega
    · simp_wf; omega
end

@[simp] theorem schemaAlignment_prim (p : FidlPrimType) :
    schemaAlignment (.prim p) = p.alignment := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_string (m : Option Nat) (n : Bool) :
    schemaAlignment (.string m n) = 8 := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_vector (e : FidlType) (m : Option Nat) (n : Bool) :
    schemaAlignment (.vector e m n) = 8 := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_array (e : FidlType) (c : Nat) :
    schemaAlignment (.array e c) = schemaAlignment e := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_struct (sz : Nat) (fs : List FidlField) (res : Bool) :
    schemaAlignment (.struct sz fs res) = schemaFieldsAlignment fs := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_table (fs : List FidlTableField) (res : Bool) :
    schemaAlignment (.table fs res) = 8 := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_union (vs : List FidlUnionVariant) (f n res : Bool) :
    schemaAlignment (.union vs f n res) = 8 := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_handle (s : FidlHandleSpec) :
    schemaAlignment (.handle s) = 4 := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_strictEnum (p : FidlPrimType) (ms : List Nat) :
    schemaAlignment (.strictEnum p ms) = p.alignment := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_strictBits (p : FidlPrimType) (mask : Nat) :
    schemaAlignment (.strictBits p mask) = p.alignment := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_box (inner : FidlType) :
    schemaAlignment (.box inner) = 8 := by rw [schemaAlignment]

@[simp] theorem schemaAlignment_ref (name : String) (sz align : Nat) :
    schemaAlignment (.ref name sz align) = align := by rw [schemaAlignment]

@[simp] theorem schemaFieldsAlignment_nil :
    schemaFieldsAlignment [] = 1 := by rw [schemaFieldsAlignment]

@[simp] theorem schemaFieldsAlignment_cons (f : FidlField) (fs : List FidlField) :
    schemaFieldsAlignment (f :: fs) = max (schemaAlignment f.ty) (schemaFieldsAlignment fs) := by
  rw [schemaFieldsAlignment]

mutual
  /-- `schemaAlignment` agrees identically with trusted `Sdk.Vx.Tcb.Fidl.Schema.FidlType.alignment`
      on every `FidlType` (including recursive `.ref` nodes). -/
  theorem schemaAlignment_eq_tcb : ∀ (t : FidlType), schemaAlignment t = t.alignment
    | .prim _ => by simp [FidlType.alignment]
    | .string _ _ => by simp [FidlType.alignment]
    | .vector _ _ _ => by simp [FidlType.alignment]
    | .array elem _ => by
      simp only [schemaAlignment_array, FidlType.alignment]
      exact schemaAlignment_eq_tcb elem
    | .struct _ fields _ => by
      simp only [schemaAlignment_struct, FidlType.alignment]
      have h := schemaFieldsAlignment_eq_goFields 1 (Nat.le_refl 1) fields
      have hge : 1 ≤ schemaFieldsAlignment fields := by
        cases fields with
        | nil => simp
        | cons f fs =>
          simp only [schemaFieldsAlignment_cons]
          have : 1 ≤ schemaFieldsAlignment fs := by
            clear h
            induction fs with
            | nil => simp
            | cons g gs ih => simp only [schemaFieldsAlignment_cons]; omega
          omega
      omega
    | .table _ _ => by simp [FidlType.alignment]
    | .union _ _ _ _ => by simp [FidlType.alignment]
    | .handle _ => by simp [FidlType.alignment]
    | .strictEnum _ _ => by simp [FidlType.alignment]
    | .strictBits _ _ => by simp [FidlType.alignment]
    | .box _ => by simp [FidlType.alignment]
    | .ref _ _ _ => by simp [FidlType.alignment]
  termination_by t => sizeOf t
  decreasing_by
    all_goals (simp_wf; try omega)

  theorem schemaFieldsAlignment_eq_goFields (acc : Nat) (hacc : 1 ≤ acc) :
      ∀ (fs : List FidlField),
        FidlType.alignment.goFields acc fs = max acc (schemaFieldsAlignment fs)
    | [] => by
      simp only [FidlType.alignment.goFields, schemaFieldsAlignment_nil]
      omega
    | ⟨_, ty, _⟩ :: fs => by
      simp only [FidlType.alignment.goFields, schemaFieldsAlignment_cons]
      have hmax : 1 ≤ max acc ty.alignment := Nat.le_trans hacc (Nat.le_max_left _ _)
      rw [schemaFieldsAlignment_eq_goFields (max acc ty.alignment) hmax fs,
          ← schemaAlignment_eq_tcb ty, Nat.max_assoc]
  termination_by fs => sizeOf fs
  decreasing_by
    all_goals (simp_wf; try omega)
end

/-- `FidlPrimType.inlineSize` is always in `{1, 2, 4, 8}`. -/
theorem prim_alignment_valid (p : FidlPrimType) : isValidAlignment p.alignment := by
  cases p <;> simp [FidlPrimType.alignment, FidlPrimType.inlineSize, isValidAlignment]

/-- `FidlPrimType.inlineSize` is always positive and equal to its alignment. -/
theorem prim_size_eq_align (p : FidlPrimType) : p.inlineSize = p.alignment ∧ 0 < p.inlineSize := by
  cases p <;> simp [FidlPrimType.alignment, FidlPrimType.inlineSize]

/-- Strictly increasing positive ordinal chain (`prev < o₁ < o₂ < ...`). -/
def StrictOrdinalsFrom (prev : Nat) : List Nat → Prop
  | [] => True
  | o :: os => prev < o ∧ StrictOrdinalsFrom o os

/-- Decidable check for strictly increasing positive ordinals (`1 ≤ o₁ < o₂ < ...`). -/
def checkStrictOrdinals (prev : Nat) : List Nat → Bool
  | [] => true
  | o :: os => (prev < o) && checkStrictOrdinals o os

theorem checkStrictOrdinals_sound :
    ∀ {prev : Nat} {os : List Nat},
      checkStrictOrdinals prev os = true → StrictOrdinalsFrom prev os
  | _, [], _ => trivial
  | prev, o :: os, h => by
    simp only [checkStrictOrdinals, Bool.and_eq_true, decide_eq_true_eq] at h
    exact ⟨h.1, checkStrictOrdinals_sound h.2⟩

theorem strictOrdinalsFrom_pos :
    ∀ {prev : Nat} {os : List Nat},
      StrictOrdinalsFrom prev os → ∀ o ∈ os, prev < o
  | _, [], _, _, hmem => by cases hmem
  | prev, x :: xs, ⟨hpx, hrest⟩, o, hmem => by
    cases hmem with
    | head => exact hpx
    | tail _ htail =>
      have := strictOrdinalsFrom_pos hrest o htail
      omega

theorem strictOrdinalsFrom_nodup :
    ∀ {prev : Nat} {os : List Nat},
      StrictOrdinalsFrom prev os → os.Nodup
  | _, [], _ => List.nodup_nil
  | prev, x :: xs, ⟨_, hrest⟩ => by
    refine List.nodup_cons.mpr ⟨?_, strictOrdinalsFrom_nodup hrest⟩
    intro hmem
    have := strictOrdinalsFrom_pos hrest x hmem
    omega

/-- `Schema.lean`-compatible struct field layout invariant starting at byte offset `pos`:
    every field is naturally aligned, placed at `alignUp pos (schemaAlignment f.ty)`,
    lies strictly within `inlineSize`, and consecutive fields are strictly non-overlapping. -/
def StructFieldsWf (inlineSize pos : Nat) : List FidlField → Prop
  | [] => pos ≤ inlineSize
  | f :: fs =>
    pos ≤ f.offset ∧
    f.offset = alignUp pos (schemaAlignment f.ty) ∧
    schemaAlignment f.ty ∣ f.offset ∧
    f.offset - pos < schemaAlignment f.ty ∧
    0 < f.ty.inlineSize ∧
    f.offset + f.ty.inlineSize ≤ inlineSize ∧
    StructFieldsWf inlineSize (f.offset + f.ty.inlineSize) fs

/-- `Schema.lean`'s exact non-overlapping struct-layout condition used by
    `encodeStructFields` and `decodeStructFields` (guaranteeing `.invalidStructLayout`
    is never returned). -/
def SchemaStructLayoutOk (inlineSize pos : Nat) : List FidlField → Prop
  | [] => pos ≤ inlineSize
  | f :: fs =>
    pos ≤ f.offset ∧
    f.offset + f.ty.inlineSize ≤ inlineSize ∧
    SchemaStructLayoutOk inlineSize (f.offset + f.ty.inlineSize) fs

theorem structFieldsWf_implies_schemaLayoutOk {sz pos : Nat} :
    ∀ {fs : List FidlField}, StructFieldsWf sz pos fs → SchemaStructLayoutOk sz pos fs
  | [], h => h
  | _ :: _, ⟨h1, _, _, _, _, h6, hrest⟩ => ⟨h1, h6, structFieldsWf_implies_schemaLayoutOk hrest⟩

/-- Every field in a well-formed struct has a strictly greater offset than all earlier fields. -/
theorem structFieldsWf_strictly_increasing {sz pos : Nat} :
    ∀ {fs : List FidlField}, StructFieldsWf sz pos fs →
      ∀ {f : FidlField} {fs' : List FidlField}, fs = f :: fs' →
        ∀ g ∈ fs', f.offset < g.offset
  | [], _, _, _, h => by cases h
  | f :: fs, ⟨_, _, _, _, hpos, _, hrest⟩, f', fs', heq => by
    cases heq
    intro g hg
    have hge : ∀ {p : Nat} {ls : List FidlField}, StructFieldsWf sz p ls → ∀ x ∈ ls, p ≤ x.offset := by
      intro p ls hwf x hx
      induction ls generalizing p with
      | nil => cases hx
      | cons y ys ih =>
        obtain ⟨hpy, _, _, _, hypos, _, hys⟩ := hwf
        cases hx with
        | head => exact hpy
        | tail _ htail =>
          have := ih hys htail
          omega
    have := hge hrest g hg
    omega

/-- Whether `p` is an integer scalar `FidlPrimType` (`int8..int64` or `uint8..uint64`). -/
def isIntPrim (p : FidlPrimType) : Bool :=
  isUnsignedIntPrim p || isSignedIntPrim p

/-- Deep structural well-formedness of a lowered `FidlType` against FIDL v2 wire rules
    and `Sdk.Vx.Tcb.Fidl.Schema` (including recursive `.ref` nodes and strict enum/bits
    integer-width bounds). -/
inductive FidlTypeWf : FidlType → Prop where
  | prim (p : FidlPrimType) : FidlTypeWf (.prim p)
  | string (maxLen : Option Nat) (nullable : Bool) : FidlTypeWf (.string maxLen nullable)
  | vector {elem : FidlType} (maxLen : Option Nat) (nullable : Bool) :
      FidlTypeWf elem → FidlTypeWf (.vector elem maxLen nullable)
  | array {elem : FidlType} {count : Nat} :
      0 < count → FidlTypeWf elem → FidlTypeWf (.array elem count)
  | struct {sz : Nat} {fields : List FidlField} (isResource : Bool) :
      0 < sz →
      isValidAlignment (schemaFieldsAlignment fields) →
      schemaFieldsAlignment fields ∣ sz →
      (fields = [] → sz = 1) →
      (∀ f ∈ fields, FidlTypeWf f.ty) →
      StructFieldsWf sz 0 fields →
      FidlTypeWf (.struct sz fields isResource)
  | table {fields : List FidlTableField} (isResource : Bool) :
      StrictOrdinalsFrom 0 (fields.map (·.ordinal)) →
      (∀ f ∈ fields, FidlTypeWf f.ty) →
      FidlTypeWf (.table fields isResource)
  | union {variants : List FidlUnionVariant} (flexible nullable isResource : Bool) :
      StrictOrdinalsFrom 0 (variants.map (·.ordinal.toNat)) →
      (∀ v ∈ variants, FidlTypeWf v.ty) →
      FidlTypeWf (.union variants flexible nullable isResource)
  | handle (spec : FidlHandleSpec) : FidlTypeWf (.handle spec)
  | strictEnum (p : FidlPrimType) (members : List Nat) :
      isIntPrim p = true →
      (∀ m ∈ members, m < 2 ^ (8 * p.inlineSize)) →
      FidlTypeWf (.strictEnum p members)
  | strictBits (p : FidlPrimType) (mask : Nat) :
      isUnsignedIntPrim p = true →
      mask < 2 ^ (8 * p.inlineSize) →
      FidlTypeWf (.strictBits p mask)
  | box {inner : FidlType} : FidlTypeWf inner → FidlTypeWf (.box inner)
  | ref (name : String) {sz align : Nat} :
      0 < sz →
      isValidAlignment align →
      align ∣ sz →
      FidlTypeWf (.ref name sz align)

mutual
  /-- Every recursive `.ref name sz align` node inside `ty` resolves in `env : FidlTypeEnv`
      to a concrete (non-`.ref`) descriptor `targetTy` with `targetTy.inlineSize = sz`
      and `schemaAlignment targetTy = align`. -/
  def FidlTypeRefsWf (env : FidlTypeEnv) : FidlType → Prop
    | .prim _ | .string _ _ | .handle _ | .strictEnum _ _ | .strictBits _ _ => True
    | .vector elem _ _ | .array elem _ | .box elem => FidlTypeRefsWf env elem
    | .struct _ fields _ => FidlFieldsRefsWf env fields
    | .table fields _ => FidlTableFieldsRefsWf env fields
    | .union variants _ _ _ => FidlUnionVariantsRefsWf env variants
    | .ref name sz align =>
      ∃ targetTy,
        lookupTypeEnv env name = some targetTy ∧
        targetTy.inlineSize = sz ∧
        schemaAlignment targetTy = align ∧
        (∀ rName rSz rAlign, targetTy ≠ .ref rName rSz rAlign)
  termination_by t => sizeOf t
  decreasing_by
    all_goals (simp_wf; try omega)

  /-- Conjunction of `FidlTypeRefsWf` across struct fields. -/
  def FidlFieldsRefsWf (env : FidlTypeEnv) : List FidlField → Prop
    | [] => True
    | f :: fs => FidlTypeRefsWf env f.ty ∧ FidlFieldsRefsWf env fs
  termination_by fs => sizeOf fs
  decreasing_by
    · cases f; simp_wf; omega
    · simp_wf; omega

  /-- Conjunction of `FidlTypeRefsWf` across table fields. -/
  def FidlTableFieldsRefsWf (env : FidlTypeEnv) : List FidlTableField → Prop
    | [] => True
    | f :: fs => FidlTypeRefsWf env f.ty ∧ FidlTableFieldsRefsWf env fs
  termination_by fs => sizeOf fs
  decreasing_by
    · cases f; simp_wf; omega
    · simp_wf; omega

  /-- Conjunction of `FidlTypeRefsWf` across union variants. -/
  def FidlUnionVariantsRefsWf (env : FidlTypeEnv) : List FidlUnionVariant → Prop
    | [] => True
    | v :: vs => FidlTypeRefsWf env v.ty ∧ FidlUnionVariantsRefsWf env vs
  termination_by vs => sizeOf vs
  decreasing_by
    · cases v; simp_wf; omega
    · simp_wf; omega
end

/-- Every named type, protocol method payload, and `typeEnv` entry in a lowered library
    satisfies `FidlTypeRefsWf env`. -/
def FidlLibraryRefsWf (env : FidlTypeEnv) (protos : List FidlProtocol)
    (types : List (String × FidlType)) : Prop :=
  (∀ nt ∈ types, FidlTypeRefsWf env nt.2) ∧
  (∀ fp ∈ protos, ∀ fm ∈ fp.methods,
    (∀ req, fm.requestType = some req → FidlTypeRefsWf env req) ∧
    (∀ resp, fm.responseType = some resp → FidlTypeRefsWf env resp)) ∧
  (∀ e ∈ env, FidlTypeRefsWf env e.2)

mutual
  /-- Executable boolean checker reflecting `FidlTypeRefsWf`. -/
  def fidlTypeRefsWfBool (env : FidlTypeEnv) : FidlType → Bool
    | .prim _ | .string _ _ | .handle _ | .strictEnum _ _ | .strictBits _ _ => true
    | .vector elem _ _ | .array elem _ | .box elem => fidlTypeRefsWfBool env elem
    | .struct _ fields _ => fidlFieldsRefsWfBool env fields
    | .table fields _ => fidlTableFieldsRefsWfBool env fields
    | .union variants _ _ _ => fidlUnionVariantsRefsWfBool env variants
    | .ref name sz align =>
      match lookupTypeEnv env name with
      | some targetTy =>
        (targetTy.inlineSize == sz) &&
        (schemaAlignment targetTy == align) &&
        (match targetTy with | .ref _ _ _ => false | _ => true)
      | none => false
  termination_by t => sizeOf t
  decreasing_by
    all_goals (simp_wf; try omega)

  def fidlFieldsRefsWfBool (env : FidlTypeEnv) : List FidlField → Bool
    | [] => true
    | f :: fs => fidlTypeRefsWfBool env f.ty && fidlFieldsRefsWfBool env fs
  termination_by fs => sizeOf fs
  decreasing_by
    · cases f; simp_wf; omega
    · simp_wf; omega

  def fidlTableFieldsRefsWfBool (env : FidlTypeEnv) : List FidlTableField → Bool
    | [] => true
    | f :: fs => fidlTypeRefsWfBool env f.ty && fidlTableFieldsRefsWfBool env fs
  termination_by fs => sizeOf fs
  decreasing_by
    · cases f; simp_wf; omega
    · simp_wf; omega

  def fidlUnionVariantsRefsWfBool (env : FidlTypeEnv) : List FidlUnionVariant → Bool
    | [] => true
    | v :: vs => fidlTypeRefsWfBool env v.ty && fidlUnionVariantsRefsWfBool env vs
  termination_by vs => sizeOf vs
  decreasing_by
    · cases v; simp_wf; omega
    · simp_wf; omega
end

/-- Executable boolean checker reflecting `FidlLibraryRefsWf`. -/
def fidlLibraryRefsWfBool (env : FidlTypeEnv) (protos : List FidlProtocol)
    (types : List (String × FidlType)) : Bool :=
  types.all (fun nt => fidlTypeRefsWfBool env nt.2) &&
  protos.all (fun fp => fp.methods.all (fun fm =>
    (match fm.requestType with | none => true | some req => fidlTypeRefsWfBool env req) &&
    (match fm.responseType with | none => true | some resp => fidlTypeRefsWfBool env resp))) &&
  env.all (fun e => fidlTypeRefsWfBool env e.2)

mutual
  theorem fidlTypeRefsWf_of_bool {env : FidlTypeEnv} :
      ∀ {ty : FidlType}, fidlTypeRefsWfBool env ty = true → FidlTypeRefsWf env ty
    | .prim _, _ | .string _ _, _ | .handle _, _ | .strictEnum _ _, _ | .strictBits _ _, _ => by
      simp [FidlTypeRefsWf]
    | .vector elem _ _, h => by
      simp only [fidlTypeRefsWfBool, FidlTypeRefsWf] at h ⊢
      exact fidlTypeRefsWf_of_bool (ty := elem) h
    | .array elem _, h => by
      simp only [fidlTypeRefsWfBool, FidlTypeRefsWf] at h ⊢
      exact fidlTypeRefsWf_of_bool (ty := elem) h
    | .box elem, h => by
      simp only [fidlTypeRefsWfBool, FidlTypeRefsWf] at h ⊢
      exact fidlTypeRefsWf_of_bool (ty := elem) h
    | .struct _ fields _, h => by
      simp only [fidlTypeRefsWfBool, FidlTypeRefsWf] at h ⊢
      exact fidlFieldsRefsWf_of_bool (fs := fields) h
    | .table fields _, h => by
      simp only [fidlTypeRefsWfBool, FidlTypeRefsWf] at h ⊢
      exact fidlTableFieldsRefsWf_of_bool (fs := fields) h
    | .union variants _ _ _, h => by
      simp only [fidlTypeRefsWfBool, FidlTypeRefsWf] at h ⊢
      exact fidlUnionVariantsRefsWf_of_bool (vs := variants) h
    | .ref name sz align, h => by
      simp only [fidlTypeRefsWfBool, FidlTypeRefsWf] at h ⊢
      cases hl : lookupTypeEnv env name with
      | none => simp [hl] at h
      | some targetTy =>
        simp only [hl, Bool.and_eq_true, beq_iff_eq] at h
        refine ⟨targetTy, rfl, h.1.1, h.1.2, ?_⟩
        intro rName rSz rAlign heq
        subst heq
        simp at h
  termination_by ty => sizeOf ty
  decreasing_by
    all_goals (simp_wf; try omega)

  theorem fidlFieldsRefsWf_of_bool {env : FidlTypeEnv} :
      ∀ {fs : List FidlField}, fidlFieldsRefsWfBool env fs = true → FidlFieldsRefsWf env fs
    | [], _ => by simp [FidlFieldsRefsWf]
    | f :: rest, h => by
      simp only [fidlFieldsRefsWfBool, FidlFieldsRefsWf, Bool.and_eq_true] at h ⊢
      exact ⟨fidlTypeRefsWf_of_bool h.1, fidlFieldsRefsWf_of_bool h.2⟩
  termination_by fs => sizeOf fs
  decreasing_by
    · cases f; simp_wf; omega
    · simp_wf; omega

  theorem fidlTableFieldsRefsWf_of_bool {env : FidlTypeEnv} :
      ∀ {fs : List FidlTableField},
        fidlTableFieldsRefsWfBool env fs = true → FidlTableFieldsRefsWf env fs
    | [], _ => by simp [FidlTableFieldsRefsWf]
    | f :: rest, h => by
      simp only [fidlTableFieldsRefsWfBool, FidlTableFieldsRefsWf, Bool.and_eq_true] at h ⊢
      exact ⟨fidlTypeRefsWf_of_bool h.1, fidlTableFieldsRefsWf_of_bool h.2⟩
  termination_by fs => sizeOf fs
  decreasing_by
    · cases f; simp_wf; omega
    · simp_wf; omega

  theorem fidlUnionVariantsRefsWf_of_bool {env : FidlTypeEnv} :
      ∀ {vs : List FidlUnionVariant},
        fidlUnionVariantsRefsWfBool env vs = true → FidlUnionVariantsRefsWf env vs
    | [], _ => by simp [FidlUnionVariantsRefsWf]
    | v :: rest, h => by
      simp only [fidlUnionVariantsRefsWfBool, FidlUnionVariantsRefsWf, Bool.and_eq_true] at h ⊢
      exact ⟨fidlTypeRefsWf_of_bool h.1, fidlUnionVariantsRefsWf_of_bool h.2⟩
  termination_by vs => sizeOf vs
  decreasing_by
    · cases v; simp_wf; omega
    · simp_wf; omega
end

/-- Reflect `fidlLibraryRefsWfBool` into propositional `FidlLibraryRefsWf`. -/
theorem fidlLibraryRefsWf_of_bool {env : FidlTypeEnv} {protos : List FidlProtocol}
    {types : List (String × FidlType)}
    (h : fidlLibraryRefsWfBool env protos types = true) :
    FidlLibraryRefsWf env protos types := by
  simp only [fidlLibraryRefsWfBool, Bool.and_eq_true, List.all_eq_true] at h
  refine ⟨fun nt hnt => fidlTypeRefsWf_of_bool (h.1.1 nt hnt), ?_,
    fun e he => fidlTypeRefsWf_of_bool (h.2 e he)⟩
  intro fp hfp fm hfm
  have hm := h.1.2 fp hfp fm hfm
  refine ⟨fun req hreq => ?_, fun resp hresp => ?_⟩
  · have h1 := hm.1; rw [hreq] at h1; exact fidlTypeRefsWf_of_bool h1
  · have h2 := hm.2; rw [hresp] at h2; exact fidlTypeRefsWf_of_bool h2

/-- Every well-formed `FidlType` has valid alignment in `{1, 2, 4, 8}`, positive
    `inlineSize`, and `schemaAlignment ty ∣ ty.inlineSize`. -/
theorem fidlTypeWf_size_align {ty : FidlType} (h : FidlTypeWf ty) :
    isValidAlignment (schemaAlignment ty) ∧ 0 < ty.inlineSize ∧
    schemaAlignment ty ∣ ty.inlineSize := by
  induction h with
  | prim p =>
    have h1 := prim_alignment_valid p
    have h2 := prim_size_eq_align p
    simp only [schemaAlignment_prim, FidlType.inlineSize]
    exact ⟨h1, h2.2, by rw [h2.1]; exact Nat.dvd_refl _⟩
  | string _ _ =>
    simp only [schemaAlignment_string, FidlType.inlineSize]
    exact ⟨Or.inr (Or.inr (Or.inr rfl)), by omega, ⟨2, rfl⟩⟩
  | vector _ _ _ _ =>
    simp only [schemaAlignment_vector, FidlType.inlineSize]
    exact ⟨Or.inr (Or.inr (Or.inr rfl)), by omega, ⟨2, rfl⟩⟩
  | array hcnt _ ih =>
    simp only [schemaAlignment_array, FidlType.inlineSize]
    exact ⟨ih.1, Nat.mul_pos hcnt ih.2.1, Nat.dvd_mul_left_of_dvd ih.2.2 _⟩
  | struct _ hpos hal hdvd _ _ _ =>
    simp only [schemaAlignment_struct, FidlType.inlineSize]
    exact ⟨hal, hpos, hdvd⟩
  | table _ _ _ _ =>
    simp only [schemaAlignment_table, FidlType.inlineSize]
    exact ⟨Or.inr (Or.inr (Or.inr rfl)), by omega, ⟨2, rfl⟩⟩
  | union _ _ _ _ _ _ =>
    simp only [schemaAlignment_union, FidlType.inlineSize]
    exact ⟨Or.inr (Or.inr (Or.inr rfl)), by omega, ⟨2, rfl⟩⟩
  | handle _ =>
    simp only [schemaAlignment_handle, FidlType.inlineSize]
    exact ⟨Or.inr (Or.inr (Or.inl rfl)), by omega, ⟨1, rfl⟩⟩
  | strictEnum p _ _ _ =>
    have h1 := prim_alignment_valid p
    have h2 := prim_size_eq_align p
    simp only [schemaAlignment_strictEnum, FidlType.inlineSize]
    exact ⟨h1, h2.2, by rw [h2.1]; exact Nat.dvd_refl _⟩
  | strictBits p _ _ _ =>
    have h1 := prim_alignment_valid p
    have h2 := prim_size_eq_align p
    simp only [schemaAlignment_strictBits, FidlType.inlineSize]
    exact ⟨h1, h2.2, by rw [h2.1]; exact Nat.dvd_refl _⟩
  | box _ _ =>
    simp only [schemaAlignment_box, FidlType.inlineSize]
    exact ⟨Or.inr (Or.inr (Or.inr rfl)), by omega, ⟨1, rfl⟩⟩
  | ref _ hpos hal hdvd =>
    simp only [schemaAlignment_ref, FidlType.inlineSize]
    exact ⟨hal, hpos, hdvd⟩

/-! ### First-Principles FIDL v2 Layout Recomputation -/

/-- Recomputed layout of a single struct member (offset, inline size, alignment, and
    trailing gap padding up to the next member or struct end). -/
structure FieldLayout where
  offset : Nat
  size : Nat
  alignment : Nat
  padding : Nat
  deriving DecidableEq, Repr, Inhabited

/-- Recomputed FIDL v2 wire shape of a type (derived strictly from FIDL v2 wire rules
    without reading `fidlc`'s precomputed `type_shape_v2` / `field_shape_v2`). -/
structure ComputedShape where
  inlineSize : Nat
  alignment : Nat
  depth : Nat
  maxHandles : Nat
  maxOutOfLine : Nat
  hasPadding : Bool
  hasFlexibleEnvelope : Bool
  deriving DecidableEq, Repr, Inhabited

/-- Convert a recomputed shape to `IrTypeShapeV2` for equality checking against `fidlc`. -/
def ComputedShape.toIrTypeShapeV2 (cs : ComputedShape) : IrTypeShapeV2 := {
  inlineSize := cs.inlineSize
  alignment := cs.alignment
  depth := cs.depth
  maxHandles := cs.maxHandles
  maxOutOfLine := cs.maxOutOfLine
  hasPadding := cs.hasPadding
  hasFlexibleEnvelope := cs.hasFlexibleEnvelope
}

/-- Recomputed layout of a struct declaration, including per-field offsets, inter-field
    padding, and trailing struct padding. -/
structure ComputedStructLayout where
  shape : ComputedShape
  fields : List FieldLayout
  trailingPadding : Nat
  deriving DecidableEq, Repr, Inhabited

/-- First-principles inline byte size (= natural alignment) of a FIDL primitive subtype. -/
def primLayoutSize : String → Option Nat
  | "bool" | "int8" | "uint8" => some 1
  | "int16" | "uint16" => some 2
  | "int32" | "uint32" | "float32" => some 4
  | "int64" | "uint64" | "float64" => some 8
  | _ => none

/-- Place struct fields sequentially starting at byte offset `cursor`, aligning each field
    to its natural alignment; returns `(placed (offset, size, alignment) list, rawEnd)`. -/
def placeFields (cursor : Nat) : List (Nat × Nat) → List (Nat × Nat × Nat) × Nat
  | [] => ([], cursor)
  | (sz, al) :: rest =>
    let off := alignUp cursor al
    let (restPlaced, finalEnd) := placeFields (off + sz) rest
    ((off, sz, al) :: restPlaced, finalEnd)

/-- Compute each field's trailing padding (inter-field gap to next field, or trailing
    struct padding up to `structSize` for the final field). -/
def attachPadding (structSize : Nat) : List (Nat × Nat × Nat) → List FieldLayout
  | [] => []
  | [(off, sz, al)] =>
    [{ offset := off, size := sz, alignment := al, padding := structSize - (off + sz) }]
  | (off, sz, al) :: (off2, sz2, al2) :: rest =>
    { offset := off, size := sz, alignment := al, padding := off2 - (off + sz) } ::
      attachPadding structSize ((off2, sz2, al2) :: rest)

/-- Recompute the complete FIDL v2 struct layout from its members' recomputed shapes
    without consulting `fidlc`'s `type_shape_v2` or `field_shape_v2`. -/
def computeStructLayout (members : List ComputedShape) : ComputedStructLayout :=
  let align := (members.map (·.alignment)).foldl max 1
  let pairs := members.map (fun m => (m.inlineSize, m.alignment))
  let (placed, rawEnd) := placeFields 0 pairs
  let size := if members.isEmpty then 1 else alignUp rawEnd align
  let trailing := if members.isEmpty then 1 else size - rawEnd
  let fields := attachPadding size placed
  let depth := members.foldl (fun acc m => max acc m.depth) 0
  let maxHandles := members.foldl (fun acc m => satAdd32 acc m.maxHandles) 0
  let maxOutOfLine := members.foldl (fun acc m => satAdd32 acc m.maxOutOfLine) 0
  let hasFieldPad := fields.any (fun fl => fl.padding != 0)
  let hasMemberPad := members.any (fun m => m.hasPadding)
  let hasFlex := members.any (fun m => m.hasFlexibleEnvelope)
  { shape := {
      inlineSize := size
      alignment := align
      depth := depth
      maxHandles := maxHandles
      maxOutOfLine := maxOutOfLine
      hasPadding := hasFieldPad || hasMemberPad
      hasFlexibleEnvelope := hasFlex
    }
    fields := fields
    trailingPadding := trailing }

/-- Apply `fidlc`'s post-compile unbounded-cycle handle saturation rule
    (`tools/fidl/fidlc/src/type_shape_step.cc:323`: when `depth == 0xffffffff` and
    `maxHandles != 0`, `maxHandles` saturates to `0xffffffff`). -/
def finalizeCompiledShape (cs : ComputedShape) : ComputedShape :=
  if cs.depth == 0xffffffff && cs.maxHandles != 0 then
    { cs with maxHandles := 0xffffffff }
  else
    cs

@[simp] theorem finalizeCompiledShape_inlineSize (cs : ComputedShape) :
    (finalizeCompiledShape cs).inlineSize = cs.inlineSize := by
  unfold finalizeCompiledShape; split <;> rfl

@[simp] theorem finalizeCompiledShape_alignment (cs : ComputedShape) :
    (finalizeCompiledShape cs).alignment = cs.alignment := by
  unfold finalizeCompiledShape; split <;> rfl

/-- Out-of-line byte contribution of a FIDL v2 8-byte envelope holding shape `m`:
    `0` when inline (`inlineSize ≤ 4`), else `align8 inlineSize + maxOutOfLine`. -/
def envelopeOutOfLine (m : ComputedShape) : Nat :=
  if m.inlineSize ≤ 4 then 0
  else satAdd32 (align8 m.inlineSize) m.maxOutOfLine

/-- Nesting-depth contribution of a FIDL v2 8-byte envelope holding shape `m`:
    `satAdd32 m.depth 1` (matching `fidlc`, where every union/table envelope adds 1 to
    nesting depth and saturates at `0xffffffff`). -/
def envelopeDepth (m : ComputedShape) : Nat :=
  satAdd32 m.depth 1

/-- Whether a FIDL v2 8-byte envelope holding shape `m` contains padding bytes:
    inline envelopes pad `4 - inlineSize` bytes when `inlineSize < 4`; out-of-line
    envelopes pad to 8-byte alignment when `inlineSize % 8 != 0`. -/
def envelopeHasPadding (m : ComputedShape) : Bool :=
  if m.inlineSize ≤ 4 then m.hasPadding || (m.inlineSize < 4)
  else m.hasPadding || (m.inlineSize % 8 != 0)

/-- Recompute the FIDL v2 wire shape of a boxed struct (`box<S>`) from `S`'s shape. -/
def boxShapeOfStruct (sShape : ComputedShape) : ComputedShape :=
  finalizeCompiledShape {
    inlineSize := 8
    alignment := 8
    depth := satAdd32 sShape.depth 1
    maxHandles := sShape.maxHandles
    maxOutOfLine := satAdd32 (align8 sShape.inlineSize) sShape.maxOutOfLine
    hasPadding := sShape.hasPadding || (sShape.inlineSize % 8 != 0)
    hasFlexibleEnvelope := sShape.hasFlexibleEnvelope
  }

/-- Recompute the FIDL v2 wire shape of a table from its non-reserved members'
    `(ordinal, ComputedShape)` pairs (matching `fidlc`'s member-derived `max_handles`). -/
def computeTableShape (_resource : Bool) (members : List (Nat × ComputedShape)) : ComputedShape :=
  let maxOrd := members.foldl (fun acc p => max acc p.1) 0
  let maxDepth := members.foldl (fun acc p => max acc (envelopeDepth p.2)) 0
  let maxHandles := members.foldl (fun acc p => satAdd32 acc p.2.maxHandles) 0
  let maxOutOfLine :=
    members.foldl (fun acc p => satAdd32 acc (envelopeOutOfLine p.2)) (satMul32 maxOrd 8)
  let hasPad := members.any (fun p => envelopeHasPadding p.2)
  finalizeCompiledShape {
    inlineSize := 16
    alignment := 8
    depth := satAdd32 maxDepth 1
    maxHandles := maxHandles
    maxOutOfLine := maxOutOfLine
    hasPadding := hasPad
    hasFlexibleEnvelope := true
  }

/-- Recompute the FIDL v2 wire shape of a union from its non-reserved members' shapes
    (matching `fidlc`'s member-derived `max_handles`). -/
def computeUnionShape (strict _resource : Bool) (members : List ComputedShape) : ComputedShape :=
  let maxDepth := members.foldl (fun acc m => max acc (envelopeDepth m)) 0
  let maxHandles := members.foldl (fun acc m => max acc m.maxHandles) 0
  let maxOutOfLine := members.foldl (fun acc m => max acc (envelopeOutOfLine m)) 0
  let hasPad := members.any envelopeHasPadding
  let hasFlex := (!strict) || members.any (fun m => m.hasFlexibleEnvelope)
  finalizeCompiledShape {
    inlineSize := 16
    alignment := 8
    depth := maxDepth
    maxHandles := maxHandles
    maxOutOfLine := maxOutOfLine
    hasPadding := hasPad
    hasFlexibleEnvelope := hasFlex
  }

/-- First-principles FIDL v2 inline `(inlineSize, alignment)` of an `IrType`, stopping at
    every out-of-line indirection boundary (`string`, `vector`, `box`, `table`, `union`)
    without reading any `fidlc` `type_shape_v2` hint, and rejecting unboxed inline cycles. -/
def recomputeInlineLayout (lib : IrLibrary) (inlineStructs : List String) :
    Nat → IrType → Except String (Nat × Nat)
  | 0, _ => .error "type nesting too deep"
  | fuel + 1, t =>
    match t with
    | .primitive s _ =>
      match primLayoutSize s with
      | some n => .ok (n, n)
      | none => .error s!"unsupported primitive '{s}'"
    | .string _ _ _ | .vector _ _ _ _ => .ok (16, 8)
    | .array elem count _ =>
      if count == 0 then
        .error "array count must be positive"
      else
        match recomputeInlineLayout lib inlineStructs fuel elem with
        | .error e => .error e
        | .ok (esz, eal) => .ok (count * esz, eal)
    | .handle _ objType rights _ _ =>
      if objType ≥ 2 ^ 32 || rights ≥ 2 ^ 32 then
        .error s!"handle (obj_type={objType}, rights={rights}) exceeds 32-bit unsigned range"
      else
        .ok (4, 4)
    | .endpoint _ _ _ _ => .ok (4, 4)
    | .internal s _ =>
      if s == "framework_error" then .ok (4, 4)
      else .error s!"unsupported internal subtype '{s}'"
    | .identifier name nullable _ =>
      match lib.lookup name with
      | none => .error s!"unknown declaration '{name}'"
      | some (.struct s) =>
        if nullable then
          .ok (8, 8)
        else if inlineStructs.contains name then
          .error s!"unboxed inline recursive struct cycle involving '{name}'"
        else
          match mapE (fun m => recomputeInlineLayout lib (name :: inlineStructs) fuel m.type) s.members with
          | .error e => .error e
          | .ok pairs =>
            let align := (pairs.map (·.2)).foldl max 1
            let (_, rawEnd) := placeFields 0 pairs
            let size := if pairs.isEmpty then 1 else alignUp rawEnd align
            .ok (size, align)
      | some (.table _) =>
        if nullable then .error s!"tables cannot be optional ('{name}')"
        else .ok (16, 8)
      | some (.union _) => .ok (16, 8)
      | some (.enum en) =>
        if nullable then .error s!"enums cannot be optional ('{name}')"
        else
          match primLayoutSize en.subtype with
          | some n => .ok (n, n)
          | none => .error s!"unsupported enum subtype '{en.subtype}'"
      | some (.bits b) =>
        if nullable then .error s!"bits cannot be optional ('{name}')"
        else
          match primLayoutSize b.subtype with
          | some n => .ok (n, n)
          | none => .error s!"unsupported bits subtype '{b.subtype}'"
      | some (.protocol _) => .ok (4, 4)

/-- Recompute the FIDL v2 wire shape of an `IrType` from first principles without reading
    any `type_shape_v2` or `field_shape_v2` fields, tracking active `compiling` declarations
    to handle out-of-line recursive cycles (`depth = maxOutOfLine = 0xffffffff`, matching
    `fidlc`'s `TypeShapeStep`) and active `inlineStructs` to reject unboxed inline struct
    cycles. Structurally recursive on `fuel`. -/
def recomputeTypeShapeAux (lib : IrLibrary) (compiling inlineStructs : List String) :
    Nat → IrType → Except String ComputedShape
  | 0, _ => .error "type nesting too deep"
  | fuel + 1, t =>
    match t with
    | .primitive s _ =>
      match primLayoutSize s with
      | some n =>
        .ok { inlineSize := n, alignment := n, depth := 0, maxHandles := 0,
              maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
      | none => .error s!"unsupported primitive '{s}'"
    | .string maxLen _ _ =>
      let ool := match maxLen with | none => 0xffffffff | some n => min 0xffffffff (align8 n)
      .ok { inlineSize := 16, alignment := 8, depth := 1, maxHandles := 0,
            maxOutOfLine := ool, hasPadding := true, hasFlexibleEnvelope := false }
    | .vector elem maxLen _ _ =>
      match recomputeTypeShapeAux lib compiling [] fuel elem with
      | .error e => .error e
      | .ok el =>
        let mh :=
          if el.maxHandles == 0 then 0
          else match maxLen with
            | none => 0xffffffff
            | some n => satMul32 n el.maxHandles
        let ool :=
          match maxLen with
          | none => 0xffffffff
          | some n => satAdd32 (align8 (satMul32 n el.inlineSize)) (satMul32 n el.maxOutOfLine)
        .ok (finalizeCompiledShape
          { inlineSize := 16, alignment := 8, depth := satAdd32 el.depth 1,
            maxHandles := mh, maxOutOfLine := ool,
            hasPadding := el.hasPadding || (el.inlineSize % 8 != 0),
            hasFlexibleEnvelope := el.hasFlexibleEnvelope })
    | .array elem count _ =>
      if count == 0 then
        .error "array count must be positive"
      else
        match recomputeTypeShapeAux lib compiling inlineStructs fuel elem with
        | .error e => .error e
        | .ok el =>
          .ok (finalizeCompiledShape
            { inlineSize := count * el.inlineSize, alignment := el.alignment,
              depth := el.depth, maxHandles := satMul32 count el.maxHandles,
              maxOutOfLine := satMul32 count el.maxOutOfLine,
              hasPadding := el.hasPadding,
              hasFlexibleEnvelope := el.hasFlexibleEnvelope })
    | .handle _ objType rights _ _ =>
      if objType ≥ 2 ^ 32 || rights ≥ 2 ^ 32 then
        .error s!"handle (obj_type={objType}, rights={rights}) exceeds 32-bit unsigned range"
      else
        .ok { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 1,
              maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
    | .endpoint _ _ _ _ =>
      .ok { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 1,
            maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
    | .internal s _ =>
      if s == "framework_error" then
        .ok { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 0,
              maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
      else
        .error s!"unsupported internal subtype '{s}'"
    | .identifier name nullable _ =>
      match lib.lookup name with
      | none => .error s!"unknown declaration '{name}'"
      | some (.struct s) =>
        if !nullable && inlineStructs.contains name then
          .error s!"unboxed inline recursive struct cycle involving '{name}'"
        else if compiling.contains name then
          if nullable then
            .ok { inlineSize := 8, alignment := 8, depth := 0xffffffff, maxHandles := 0,
                  maxOutOfLine := 0xffffffff, hasPadding := false, hasFlexibleEnvelope := false }
          else
            match recomputeInlineLayout lib inlineStructs lowerFuel (.identifier name false default) with
            | .error e => .error e
            | .ok (sz, al) =>
              .ok { inlineSize := sz, alignment := al, depth := 0xffffffff, maxHandles := 0,
                    maxOutOfLine := 0xffffffff, hasPadding := false, hasFlexibleEnvelope := false }
        else
          let inlineStructs' := if nullable then [name] else name :: inlineStructs
          match mapE (fun m => recomputeTypeShapeAux lib (name :: compiling) inlineStructs' fuel m.type) s.members with
          | .error e => .error e
          | .ok ms =>
            let sShape := finalizeCompiledShape (computeStructLayout ms).shape
            if nullable then
              .ok (boxShapeOfStruct sShape)
            else
              .ok sShape
      | some (.table tb) =>
        if nullable then
          .error s!"tables cannot be optional ('{name}')"
        else if !checkStrictOrdinals 0 (tb.members.map (·.ordinal)) then
          .error s!"table '{name}' ordinals must be strictly increasing and positive"
        else if compiling.contains name then
          .ok { inlineSize := 16, alignment := 8, depth := 0xffffffff, maxHandles := 0,
                maxOutOfLine := 0xffffffff, hasPadding := false, hasFlexibleEnvelope := true }
        else
          match mapE (fun m =>
              match recomputeTypeShapeAux lib (name :: compiling) [] fuel m.type with
              | .ok cs => .ok (m.ordinal, cs)
              | .error e => .error e) tb.members with
          | .error e => .error e
          | .ok ms => .ok (computeTableShape tb.resource ms)
      | some (.union u) =>
        if !checkStrictOrdinals 0 (u.members.map (·.ordinal)) ||
            u.members.any (fun m => decide (m.ordinal ≥ 2 ^ 64)) then
          .error s!"union '{name}' ordinals must be strictly increasing positive 64-bit values"
        else if compiling.contains name then
          .ok { inlineSize := 16, alignment := 8, depth := 0xffffffff, maxHandles := 0,
                maxOutOfLine := 0xffffffff, hasPadding := false, hasFlexibleEnvelope := !u.strict }
        else
          match mapE (fun m => recomputeTypeShapeAux lib (name :: compiling) [] fuel m.type) u.members with
          | .error e => .error e
          | .ok ms => .ok (computeUnionShape u.strict u.resource ms)
      | some (.enum en) =>
        if nullable then .error s!"enums cannot be optional ('{name}')"
        else
          match primLayoutSize en.subtype with
          | some n =>
            .ok { inlineSize := n, alignment := n, depth := 0, maxHandles := 0,
                  maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
          | none => .error s!"unsupported enum subtype '{en.subtype}'"
      | some (.bits b) =>
        if nullable then .error s!"bits cannot be optional ('{name}')"
        else
          match primLayoutSize b.subtype with
          | some n =>
            .ok { inlineSize := n, alignment := n, depth := 0, maxHandles := 0,
                  maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
          | none => .error s!"unsupported bits subtype '{b.subtype}'"
      | some (.protocol _) =>
        .ok { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 1,
              maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }

/-- Recompute the root FIDL v2 wire shape of `t` from first principles (`compiling = []`,
    `inlineStructs = []`). -/
def recomputeTypeShape (lib : IrLibrary) (fuel : Nat) (t : IrType) : Except String ComputedShape :=
  recomputeTypeShapeAux lib [] [] fuel t

/-! ### Translation Validation Checkers (`validateIrLayouts` & `validateIrOrdinals`) -/

/-- Check whether every field's `field_shape_v2` agrees with the recomputed `FieldLayout`. -/
def fieldShapesMatch (members : List IrStructMember) (fields : List FieldLayout) : Bool :=
  members.map (fun m => (m.fieldShape.offset, m.fieldShape.padding)) ==
    fields.map (fun fl => (fl.offset, fl.padding))

/-- Finalize a nested `checkIrTypeAux` check by recomputing the root FIDL v2 shape of `t`
    from first principles and verifying `t.shape == cs.toIrTypeShapeV2`. -/
def finishCheckIrShape (lib : IrLibrary) (ctx : String) (t : IrType)
    (nested : Except String Unit) : Except String ComputedShape :=
  match nested with
  | .error e => .error e
  | .ok () =>
    match recomputeTypeShape lib lowerFuel t with
    | .error e => .error s!"{ctx}: {e}"
    | .ok cs =>
      if t.shape != cs.toIrTypeShapeV2 then
        .error s!"{ctx}: type_shape_v2 mismatch (got {repr t.shape}, recomputed {repr cs.toIrTypeShapeV2})"
      else
        .ok cs

/-- Translation-validate an `IrType` and all reachable nested declarations against
    first-principles FIDL v2 recomputed shapes (`type_shape_v2` and `field_shape_v2`),
    tracking `visited` composite declarations along the active path so out-of-line
    recursive cycles terminate cleanly while checking every node's `type_shape_v2`
    against root `recomputeTypeShape`. -/
def checkIrTypeAux (lib : IrLibrary) (visited : List String) :
    Nat → String → IrType → Except String ComputedShape
  | 0, ctx, _ => .error s!"{ctx}: type nesting too deep"
  | fuel + 1, ctx, t =>
    finishCheckIrShape lib ctx t <|
      match t with
      | .vector elem _ _ _ =>
        match checkIrTypeAux lib visited fuel s!"{ctx}[]" elem with
        | .ok _ => .ok ()
        | .error e => .error e
      | .array elem count _ =>
        if count == 0 then
          .error s!"{ctx}: array count must be positive"
        else
          match checkIrTypeAux lib visited fuel s!"{ctx}[]" elem with
          | .ok el =>
            if t.shape.inlineSize != count * el.inlineSize ||
                t.shape.alignment != el.alignment then
              .error s!"{ctx}: array inline layout mismatch"
            else
              .ok ()
          | .error e => .error e
      | .identifier name nullable _ =>
        match lib.lookup name with
        | none => .error s!"{ctx}: unknown declaration '{name}'"
        | some (.struct s) =>
          if visited.contains name then
            match recomputeTypeShape lib lowerFuel (.identifier name false s.shape) with
            | .error e => .error s!"{name}: {e}"
            | .ok csS =>
              if s.shape != csS.toIrTypeShapeV2 then
                .error s!"{name}: struct type_shape_v2 mismatch"
              else
                .ok ()
          else
            match mapE (fun m => checkIrTypeAux lib (name :: visited) fuel s!"{name}.{m.name}" m.type) s.members with
            | .error e => .error e
            | .ok ms =>
              let sl := computeStructLayout ms
              let csS := finalizeCompiledShape sl.shape
              if !fieldShapesMatch s.members sl.fields then
                .error s!"{name}: field_shape_v2 mismatch"
              else if s.shape != csS.toIrTypeShapeV2 then
                .error s!"{name}: struct type_shape_v2 mismatch"
              else if !nullable && s.shape != t.shape then
                .error s!"{name}: struct reference type_shape_v2 mismatch"
              else
                .ok ()
        | some (.table tb) =>
          if nullable then
            .error s!"{ctx}: tables cannot be optional ('{name}')"
          else if visited.contains name then
            .ok ()
          else if !checkStrictOrdinals 0 (tb.members.map (·.ordinal)) then
            .error s!"{name}: table ordinals must be strictly increasing and positive"
          else
            match mapE (fun m =>
                match checkIrTypeAux lib (name :: visited) fuel s!"{name}.{m.name}" m.type with
                | .ok cs => .ok (m.ordinal, cs)
                | .error e => .error e) tb.members with
            | .error e => .error e
            | .ok ms =>
              let csT := computeTableShape tb.resource ms
              if tb.shape != csT.toIrTypeShapeV2 then
                .error s!"{name}: table type_shape_v2 mismatch"
              else
                .ok ()
        | some (.union u) =>
          if visited.contains name then
            .ok ()
          else if !checkStrictOrdinals 0 (u.members.map (·.ordinal)) ||
              u.members.any (fun m => decide (m.ordinal ≥ 2 ^ 64)) then
            .error s!"{name}: union ordinals must be strictly increasing positive 64-bit values"
          else
            match mapE (fun m => checkIrTypeAux lib (name :: visited) fuel s!"{name}.{m.name}" m.type) u.members with
            | .error e => .error e
            | .ok ms =>
              let csU := computeUnionShape u.strict u.resource ms
              if u.shape != csU.toIrTypeShapeV2 then
                .error s!"{name}: union type_shape_v2 mismatch"
              else
                .ok ()
        | some (.enum en) =>
          if nullable then .error s!"{ctx}: enums cannot be optional ('{name}')"
          else
            match primLayoutSize en.subtype with
            | some _ => .ok ()
            | none => .error s!"{name}: unsupported enum subtype '{en.subtype}'"
        | some (.bits b) =>
          if nullable then .error s!"{ctx}: bits cannot be optional ('{name}')"
          else
            match primLayoutSize b.subtype with
            | some _ => .ok ()
            | none => .error s!"{name}: unsupported bits subtype '{b.subtype}'"
        | some (.protocol _) => .ok ()
      | _ => .ok ()

/-- Translation-validate an `IrType` starting from an empty `visited` declaration set. -/
def checkIrType (lib : IrLibrary) (fuel : Nat) (ctx : String) (t : IrType) :
    Except String ComputedShape :=
  checkIrTypeAux lib [] fuel ctx t

/-- Check that a list of strings contains no duplicates. -/
def namesDistinct : List String → Bool
  | [] => true
  | s :: ss => !ss.contains s && namesDistinct ss

/-- All declaration names in `lib` (across structs, tables, unions, enums, bits, protocols). -/
def allDeclNames (lib : IrLibrary) : List String :=
  lib.structs.map (·.name) ++
  lib.tables.map (·.name) ++
  lib.unions.map (·.name) ++
  lib.enums.map (·.name) ++
  lib.bits.map (·.name) ++
  lib.protocols.map (·.name)

/-- Validate every layout hint (`type_shape_v2` and `field_shape_v2`), table/union
    ordinal monotonicity, array positivity, out-of-line recursive shape saturation,
    unboxed inline cycle freedom, and declaration-name uniqueness in `lib` (and all
    transitively referenced dependency declarations) from first principles. -/
def validateIrLayouts (lib : IrLibrary) : Except String Unit :=
  if !namesDistinct (allDeclNames lib) then
    .error s!"library '{lib.name}': duplicate declaration names"
  else
    let structChecks := lib.structs.map (fun s => (s.name, IrType.identifier s.name false s.shape))
    let tableChecks := lib.tables.map (fun t => (t.name, IrType.identifier t.name false t.shape))
    let unionChecks := lib.unions.map (fun u => (u.name, IrType.identifier u.name false u.shape))
    let payloadChecks :=
      lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
        (m.requestPayload.toList.map (fun t => (s!"{p.name}.{m.name} request", t))) ++
        (m.responsePayload.toList.map (fun t => (s!"{p.name}.{m.name} response", t)))))
    match mapE (fun c => checkIrType lib lowerFuel c.1 c.2)
        (structChecks ++ tableChecks ++ unionChecks ++ payloadChecks) with
    | .error e => .error e
    | .ok _ =>
      match mapE (fun en =>
        match primLayoutSize en.subtype with
        | some _ => .ok ()
        | none => .error s!"enum '{en.name}': unsupported subtype '{en.subtype}'") lib.enums with
      | .error e => .error e
      | .ok _ =>
        match mapE (fun b =>
          match primLayoutSize b.subtype with
          | some _ => .ok ()
          | none => .error s!"bits '{b.name}': unsupported subtype '{b.subtype}'") lib.bits with
        | .error e => .error e
        | .ok _ => .ok ()

/-! ### RFC-0029 SHA-256 Ordinal Validation (`validateIrOrdinals`) -/

/-- Explicit `@selector` override map: `(qualifiedProtocolName, methodName, selectorValue)`. -/
abbrev SelectorMap := List (String × String × String)

/-- Pure kernel-fast split of a character list on the first `'/'`. -/
def splitOnSlashChars (acc : List Char) : List Char → Option (List Char × List Char)
  | [] => none
  | '/' :: rest => some (acc.reverse, rest)
  | c :: rest => splitOnSlashChars (c :: acc) rest

/-- Check whether a string contains `'/'` (pure kernel-fast helper). -/
def hasSlash (s : String) : Bool :=
  s.toList.any (· == '/')

/-- Split a qualified FIDL declaration name `"<lib>/<Decl>"` into `(lib, decl)`, falling
    back to `(fallbackLib, name)` if no `'/'` is present. -/
def splitQualified (fallbackLib name : String) : String × String :=
  match splitOnSlashChars [] name.toList with
  | some (l, d) => (String.ofList l, String.ofList d)
  | none => (fallbackLib, name)

/-- Look up an explicit `@selector` override for `(protoName, methodName)`. -/
def findSelectorOverride : SelectorMap → String → String → Option String
  | [], _, _ => none
  | (p, m, sel) :: rest, pn, mn =>
    if p == pn && m == mn then some sel else findSelectorOverride rest pn mn

/-- Resolve the RFC-0029 selector string for a protocol method, honouring `@selector`
    overrides (full `"lib/Proto.Method"` or short `"AltMethod"`) and defaulting to
    `"<library>/<protocol>.<method>"`. -/
def resolveMethodSelector (selectors : SelectorMap) (libName protoName methodName : String) :
    String :=
  let (pLib, pShort) := splitQualified libName protoName
  match findSelectorOverride selectors protoName methodName with
  | some sel =>
    if hasSlash sel then sel
    else s!"{pLib}/{pShort}.{sel}"
  | none =>
    s!"{pLib}/{pShort}.{methodName}"

/-- Expected RFC-0029 64-bit SHA-256 ordinal for a protocol method. -/
def expectedMethodOrdinal (selectors : SelectorMap) (libName protoName methodName : String) :
    UInt64 :=
  fidlSelectorOrdinal (resolveMethodSelector selectors libName protoName methodName)

/-- Check one method's ordinal against RFC-0029 SHA-256 and non-zero requirement. -/
def checkMethodOrdinal (selectors : SelectorMap) (libName protoName : String)
    (m : IrMethod) : Except String Unit :=
  let exp := expectedMethodOrdinal selectors libName protoName m.name
  if m.ordinal == 0 then
    .error s!"{protoName}.{m.name}: ordinal must be non-zero"
  else if m.ordinal != exp.toNat then
    .error s!"{protoName}.{m.name}: ordinal {m.ordinal} != RFC-0029 SHA-256 {exp.toNat}"
  else
    .ok ()

/-- Validate ordinal uniqueness and RFC-0029 SHA-256 agreement for one protocol. -/
def checkProtocolOrdinals (selectors : SelectorMap) (libName : String)
    (p : IrProtocol) : Except String Unit :=
  if !ordinalsDistinct (p.methods.map (·.ordinal)) then
    .error s!"protocol '{p.name}': duplicate method ordinals"
  else
    match mapE (checkMethodOrdinal selectors libName p.name) p.methods with
    | .error e => .error e
    | .ok _ => .ok ()

/-- Validate every protocol method ordinal in `lib` against RFC-0029 SHA-256 (with
    optional `@selector` overrides) and pairwise per-protocol uniqueness. -/
def validateIrOrdinalsWith (selectors : SelectorMap) (lib : IrLibrary) : Except String Unit :=
  match mapE (checkProtocolOrdinals selectors lib.name) lib.protocols with
  | .error e => .error e
  | .ok _ => .ok ()

/-- Validate every protocol method ordinal in `lib` against default RFC-0029 SHA-256
    (`<library>/<protocol>.<method>`) and pairwise per-protocol uniqueness. -/
def validateIrOrdinals (lib : IrLibrary) : Except String Unit :=
  validateIrOrdinalsWith [] lib

/-- Summary of one protocol declaration from raw `fidlc` JSON, used to resolve declaring-protocol
    provenance for composed protocol methods across `protocol_declarations` and `--dep-ir` JSONs. -/
private structure JsonProtoInfo where
  libName : String
  protoName : String
  composedProtos : List String
  /-- Non-composed (`is_composed = false`) methods declared directly on `protoName`,
      paired with any explicit `@selector(...)` attribute value. -/
  ownMethods : List (String × Option String)

private def dedupSelectorStringsAux (seen : List String) : List String → List String
  | [] => []
  | s :: ss =>
    if seen.contains s then dedupSelectorStringsAux seen ss
    else s :: dedupSelectorStringsAux (s :: seen) ss

private def extractMethodSelectorAttr (mj : Lean.Json) : Except String (Option String) := do
  let attrs ← arrD mj "maybe_attributes"
  let mut found : Option String := none
  for aj in attrs do
    if (← str aj "name") == "selector" then
      let args ← arrD aj "arguments"
      match args with
      | arg :: _ =>
        let valObj ← field arg "value"
        let sel ← str valObj "value"
        if found.isNone then
          found := some sel
      | [] => pure ()
  return found

private def parseJsonProtoInfos (dj : Lean.Json) : Except String (List JsonProtoInfo) := do
  let libName := (str dj "name").toOption.getD ""
  let protos ← arrD dj "protocol_declarations"
  let mut infos : List JsonProtoInfo := []
  for pj in protos do
    let pname ← str pj "name"
    let compArr ← arrD pj "composed_protocols"
    let mut composed : List String := []
    for cj in compArr do
      composed := composed ++ [← str cj "name"]
    let methods ← arrD pj "methods"
    let mut own : List (String × Option String) := []
    for mj in methods do
      let mname ← str mj "name"
      let isComp ← boolD mj "is_composed" false
      let selOpt ← extractMethodSelectorAttr mj
      if !isComp then
        own := own ++ [(mname, selOpt)]
    infos := infos ++ [{
      libName := libName
      protoName := pname
      composedProtos := dedupSelectorStringsAux [] composed
      ownMethods := own
    }]
  return infos

private def parseJsonProtoInfoList : List Lean.Json → Except String (List JsonProtoInfo)
  | [] => .ok []
  | dj :: rest => do
    let cur ← parseJsonProtoInfos dj
    let more ← parseJsonProtoInfoList rest
    return cur ++ more

private def canonicalProtoMethodSelector (info : JsonProtoInfo) (methodName : String)
    (selOpt : Option String) : String :=
  let (pLib, pShort) := splitQualified info.libName info.protoName
  match selOpt with
  | some sel => if hasSlash sel then sel else s!"{pLib}/{pShort}.{sel}"
  | none => s!"{pLib}/{pShort}.{methodName}"

private def findComposedOriginAux (allInfos : List JsonProtoInfo) (methodName : String) :
    Nat → List String → List String → Option String
  | 0, _, _ => none
  | _, [], _ => none
  | fuel + 1, q :: qs, visited =>
    if visited.contains q then
      findComposedOriginAux allInfos methodName fuel qs visited
    else
      let visited' := q :: visited
      match allInfos.find? (fun i => i.protoName == q) with
      | none => findComposedOriginAux allInfos methodName fuel qs visited'
      | some info =>
        match info.ownMethods.find? (fun (mn, _) => mn == methodName) with
        | some (_, ownSelOpt) =>
          some (canonicalProtoMethodSelector info methodName ownSelOpt)
        | none =>
          let nexts := info.composedProtos.filter (fun c => !visited'.contains c && !qs.contains c)
          findComposedOriginAux allInfos methodName fuel (qs ++ nexts) visited'

/-- Extract `@selector` attributes and composed-method declaring-protocol selectors from raw
    `fidlc` JSON (`*.fidl.json`, plus optional dependency IR JSON documents `depJsons`) so live
    JSON documents with `@selector(...)` or protocol composition (such as full `fuchsia.io`
    composing `fuchsia.unknown`) can be validated directly without hardcoding selector tables. -/
def extractJsonSelectors (j : Lean.Json) (depJsons : List Lean.Json := []) :
    Except String SelectorMap := do
  let mainInfos ← parseJsonProtoInfos j
  let depInfos ← parseJsonProtoInfoList depJsons
  let allInfos := mainInfos ++ depInfos
  let searchFuel :=
    allInfos.foldl (fun acc i => acc + i.composedProtos.length + 1) 1
  let protos ← arrD j "protocol_declarations"
  let mut out : SelectorMap := []
  for pj in protos do
    let pname ← str pj "name"
    let compArr ← arrD pj "composed_protocols"
    let mut directComp : List String := []
    for cj in compArr do
      directComp := directComp ++ [← str cj "name"]
    let initQueue := (dedupSelectorStringsAux [] directComp).filter (· != pname)
    let methods ← arrD pj "methods"
    for mj in methods do
      let mname ← str mj "name"
      let isComp ← boolD mj "is_composed" false
      let selOpt ← extractMethodSelectorAttr mj
      if !isComp then
        if let some sel := selOpt then
          out := out ++ [(pname, mname, sel)]
      else
        match findComposedOriginAux allInfos mname (searchFuel + initQueue.length)
            initQueue [pname] with
        | some fullSel =>
          out := out ++ [(pname, mname, fullSel)]
        | none =>
          match selOpt with
          | some sel =>
            if hasSlash sel then
              out := out ++ [(pname, mname, sel)]
            else
              throw s!"{pname}.{mname}: composed method declaring protocol not found"
          | none =>
            throw s!"{pname}.{mname}: composed method declaring protocol not found"
  return out

/-! ### Helper Lemmas on `mapE` & Distinct Names -/

/-- `mapE` succeeds iff `f` succeeds on every element (list membership projection). -/
theorem mapE_mem {α β : Type} {f : α → Except String β} {xs : List α} {ys : List β}
    (h : mapE f xs = .ok ys) :
    ∀ x ∈ xs, ∃ y ∈ ys, f x = .ok y := by
  induction xs generalizing ys with
  | nil => intro x hx; cases hx
  | cons x xs ih =>
    unfold mapE at h
    cases hx : f x with
    | error e => simp [hx] at h
    | ok y =>
      cases hxs : mapE f xs with
      | error e => simp [hx, hxs] at h
      | ok ys' =>
        simp only [hx, hxs, Except.ok.injEq] at h
        subst h
        intro a ha
        cases ha with
        | head => exact ⟨y, List.mem_cons_self, hx⟩
        | tail _ htail =>
          obtain ⟨b, hb, hfb⟩ := ih hxs a htail
          exact ⟨b, List.mem_cons_of_mem _ hb, hfb⟩

theorem mapE_length_eq {α β : Type} {f : α → Except String β} {xs : List α} {ys : List β}
    (h : mapE f xs = .ok ys) : ys.length = xs.length := by
  induction xs generalizing ys with
  | nil => cases h; rfl
  | cons x xs ih =>
    unfold mapE at h
    cases hx : f x with
    | error e => simp [hx] at h
    | ok y =>
      cases hxs : mapE f xs with
      | error e => simp [hx, hxs] at h
      | ok ys' =>
        simp only [hx, hxs, Except.ok.injEq] at h
        subst h
        simp [ih hxs]

theorem namesDistinct_nodup : ∀ {ss : List String}, namesDistinct ss = true → ss.Nodup
  | [], _ => List.nodup_nil
  | s :: ss, h => by
    simp only [namesDistinct, Bool.and_eq_true, Bool.not_eq_true'] at h
    refine List.nodup_cons.mpr ⟨?_, namesDistinct_nodup h.2⟩
    intro hmem
    have : ss.contains s = true := List.contains_iff_mem.mpr hmem
    rw [this] at h
    cases h.1

theorem find?_eq_some_of_nodup {α : Type} (key : α → String) :
    ∀ {xs : List α}, (xs.map key).Nodup → ∀ {x : α}, x ∈ xs →
      xs.find? (fun y => key y == key x) = some x
  | [], _, _, hmem => by cases hmem
  | y :: ys, hnd, x, hmem => by
    simp only [List.map_cons, List.nodup_cons] at hnd
    cases hmem with
    | head =>
      simp only [List.find?, beq_self_eq_true]
    | tail _ htail =>
      have hne : (key y == key x) = false := by
        cases h : (key y == key x) with
        | false => rfl
        | true =>
          exfalso
          have heq : key y = key x := beq_iff_eq.mp h
          apply hnd.1
          rw [heq]
          exact List.mem_map.mpr ⟨x, htail, rfl⟩
      simp only [List.find?, hne]
      exact find?_eq_some_of_nodup key hnd.2 htail

theorem find?_eq_none_of_not_mem {α : Type} (key : α → String) {xs : List α} {k : String}
    (h : k ∉ xs.map key) : xs.find? (fun y => key y == k) = none := by
  induction xs with
  | nil => rfl
  | cons y ys ih =>
    simp only [List.map_cons, List.mem_cons, not_or] at h
    have hne : (key y == k) = false := by
      cases heq : (key y == k) with
      | false => rfl
      | true => exact absurd (beq_iff_eq.mp heq).symm h.1
    simp only [List.find?, hne]
    exact ih h.2

theorem nodup_append_disjoint {α : Type} {xs ys : List α} (h : (xs ++ ys).Nodup) :
    xs.Nodup ∧ ys.Nodup ∧ ∀ x ∈ xs, x ∉ ys := by
  induction xs with
  | nil => exact ⟨List.nodup_nil, h, fun _ hx => nomatch hx⟩
  | cons x xs ih =>
    simp only [List.cons_append, List.nodup_cons, List.mem_append, not_or] at h
    obtain ⟨hxs, hys, hdisj⟩ := ih h.2
    refine ⟨List.nodup_cons.mpr ⟨h.1.1, hxs⟩, hys, ?_⟩
    intro a ha
    cases ha with
    | head => exact h.1.2
    | tail _ htail => exact hdisj a htail

theorem lookup_struct_of_distinct {lib : IrLibrary}
    (hnd : (allDeclNames lib).Nodup) {s : IrStruct} (hs : s ∈ lib.structs) :
    lib.lookup s.name = some (.struct s) := by
  unfold allDeclNames at hnd
  simp only [List.append_assoc] at hnd
  have hsnd := (nodup_append_disjoint hnd).1
  unfold IrLibrary.lookup IrLibrary.lookupLocal IrLibrary.toDep IrDepLibrary.lookup
  rw [find?_eq_some_of_nodup (·.name) hsnd hs]

theorem lookup_table_of_distinct {lib : IrLibrary}
    (hnd : (allDeclNames lib).Nodup) {t : IrTable} (ht : t ∈ lib.tables) :
    lib.lookup t.name = some (.table t) := by
  unfold allDeclNames at hnd
  simp only [List.append_assoc] at hnd
  obtain ⟨_, hrest, hdisjS⟩ := nodup_append_disjoint hnd
  obtain ⟨htnd, _, _⟩ := nodup_append_disjoint hrest
  have hnotS : t.name ∉ lib.structs.map (·.name) := by
    intro hmem
    exact hdisjS t.name hmem (List.mem_append.mpr (Or.inl (List.mem_map.mpr ⟨t, ht, rfl⟩)))
  unfold IrLibrary.lookup IrLibrary.lookupLocal IrLibrary.toDep IrDepLibrary.lookup
  rw [find?_eq_none_of_not_mem (fun x : IrStruct => x.name) hnotS,
      find?_eq_some_of_nodup (fun x : IrTable => x.name) htnd ht]

theorem lookup_union_of_distinct {lib : IrLibrary}
    (hnd : (allDeclNames lib).Nodup) {u : IrUnion} (hu : u ∈ lib.unions) :
    lib.lookup u.name = some (.union u) := by
  unfold allDeclNames at hnd
  simp only [List.append_assoc] at hnd
  obtain ⟨_, hrest1, hdisjS⟩ := nodup_append_disjoint hnd
  obtain ⟨_, hrest2, hdisjT⟩ := nodup_append_disjoint hrest1
  obtain ⟨hund, _, _⟩ := nodup_append_disjoint hrest2
  have huMem : u.name ∈ lib.unions.map (·.name) := List.mem_map.mpr ⟨u, hu, rfl⟩
  have hnotS : u.name ∉ lib.structs.map (·.name) := by
    intro hm
    exact hdisjS u.name hm (List.mem_append.mpr (Or.inr (List.mem_append.mpr (Or.inl huMem))))
  have hnotT : u.name ∉ lib.tables.map (·.name) := by
    intro hm
    exact hdisjT u.name hm (List.mem_append.mpr (Or.inl huMem))
  unfold IrLibrary.lookup IrLibrary.lookupLocal IrLibrary.toDep IrDepLibrary.lookup
  rw [find?_eq_none_of_not_mem (fun x : IrStruct => x.name) hnotS,
      find?_eq_none_of_not_mem (fun x : IrTable => x.name) hnotT,
      find?_eq_some_of_nodup (fun x : IrUnion => x.name) hund hu]

/-! ### Struct Layout Invariant Proofs -/

theorem placeFields_end_ge (cursor : Nat) (ps : List (Nat × Nat)) :
    cursor ≤ (placeFields cursor ps).2 := by
  induction ps generalizing cursor with
  | nil => exact Nat.le_refl cursor
  | cons p ps ih =>
    rcases p with ⟨sz, al⟩
    simp only [placeFields]
    have h1 := alignUp_ge cursor al
    have h2 := ih (alignUp cursor al + sz)
    omega

theorem placeFields_pos_of_cons (cursor sz al : Nat) (ps : List (Nat × Nat)) (hsz : 0 < sz) :
    0 < (placeFields cursor ((sz, al) :: ps)).2 := by
  simp only [placeFields]
  have h1 := alignUp_ge cursor al
  have h2 := placeFields_end_ge (alignUp cursor al + sz) ps
  omega

/-- Inductive invariant relating placed `(offset, size, alignment)` triples to
    `StructFieldsWf` for lowered `FidlField`s. -/
theorem placeFields_structFieldsWf (structSize : Nat) :
    ∀ (cursor : Nat) (ms : List IrStructMember) (cs : List ComputedShape) (fs : List FidlField),
      (∀ c ∈ cs, 0 < c.inlineSize ∧ isValidAlignment c.alignment) →
      (placeFields cursor (cs.map fun m => (m.inlineSize, m.alignment))).2 ≤ structSize →
      ms.map (fun m => m.fieldShape.offset) =
        (placeFields cursor (cs.map fun m => (m.inlineSize, m.alignment))).1.map (·.1) →
      fs.map (fun f => (f.offset, f.ty.inlineSize, schemaAlignment f.ty)) =
        (ms.zip cs).map (fun p => (p.1.fieldShape.offset, p.2.inlineSize, p.2.alignment)) →
      ms.length = cs.length →
      StructFieldsWf structSize cursor fs := by
  intro cursor ms
  induction ms generalizing cursor with
  | nil =>
    intro cs fs _ hend _ hfs hlen
    cases cs with
    | cons _ _ => simp at hlen
    | nil =>
      cases fs with
      | cons _ _ => simp at hfs
      | nil => exact hend
  | cons m ms ih =>
    intro cs fs hcs hend hoffs hfs hlen
    cases cs with
    | nil => simp at hlen
    | cons c cs =>
      cases fs with
      | nil => simp at hfs
      | cons f fs =>
        simp only [List.map_cons, placeFields, List.cons.injEq] at hoffs
        simp only [List.zip_cons_cons, List.map_cons, List.cons.injEq, Prod.mk.injEq] at hfs
        obtain ⟨⟨hfoff, hfsz, hfal⟩, hfsRest⟩ := hfs
        obtain ⟨hmoff, hoffsRest⟩ := hoffs
        have hc := hcs c List.mem_cons_self
        have hpos : 0 < c.alignment := isValidAlignment_pos hc.2
        have hcur_le : cursor ≤ alignUp cursor c.alignment := alignUp_ge cursor c.alignment
        have hsub_lt : alignUp cursor c.alignment - cursor < c.alignment :=
          alignUp_sub_lt cursor c.alignment hpos
        have hdvd : c.alignment ∣ alignUp cursor c.alignment := alignUp_dvd cursor c.alignment hpos
        simp only [List.map_cons, placeFields] at hend
        have hnext_end := placeFields_end_ge (alignUp cursor c.alignment + c.inlineSize)
          (cs.map fun m => (m.inlineSize, m.alignment))
        have hfield_end : alignUp cursor c.alignment + c.inlineSize ≤ structSize := by omega
        have hrest := ih (alignUp cursor c.alignment + c.inlineSize) cs fs
          (fun x hx => hcs x (List.mem_cons_of_mem _ hx)) hend hoffsRest hfsRest
          (by simp at hlen; omega)
        unfold StructFieldsWf
        rw [hfoff, hmoff, hfsz, hfal]
        exact ⟨hcur_le, rfl, hdvd, hsub_lt, hc.1, hfield_end, hrest⟩

theorem attachPadding_offsets (structSize : Nat) :
    ∀ (ps : List (Nat × Nat × Nat)),
      (attachPadding structSize ps).map (·.offset) = ps.map (·.1)
  | [] => rfl
  | [(_, _, _)] => rfl
  | (_, _, _) :: (off2, sz2, al2) :: rest => by
    simp only [attachPadding, List.map_cons, List.cons.injEq, true_and]
    exact attachPadding_offsets structSize ((off2, sz2, al2) :: rest)

/-- Every field in `attachPadding structSize placed` satisfies the exact byte-partition
    invariant: `offset + size + padding = nextOffset` (or `structSize` for the last field),
    provided consecutive placed fields are non-overlapping and end within `structSize`. -/
def PaddingPartitionOk (structSize : Nat) : List FieldLayout → Prop
  | [] => True
  | [fl] => fl.offset + fl.size + fl.padding = structSize
  | fl1 :: fl2 :: rest =>
    fl1.offset + fl1.size + fl1.padding = fl2.offset ∧
    PaddingPartitionOk structSize (fl2 :: rest)

theorem attachPadding_partitionOk (structSize : Nat) :
    ∀ (cursor : Nat) (ps : List (Nat × Nat)),
      (placeFields cursor ps).2 ≤ structSize →
      PaddingPartitionOk structSize (attachPadding structSize (placeFields cursor ps).1)
  | _, [], _ => trivial
  | cursor, [(sz, al)], hend => by
    simp only [placeFields, attachPadding, PaddingPartitionOk] at hend ⊢
    omega
  | cursor, (sz1, al1) :: (sz2, al2) :: rest, hend => by
    have hle12 : alignUp cursor al1 + sz1 ≤ alignUp (alignUp cursor al1 + sz1) al2 :=
      alignUp_ge _ _
    have hrec := attachPadding_partitionOk structSize (alignUp cursor al1 + sz1)
      ((sz2, al2) :: rest) (by simpa [placeFields] using hend)
    cases rest with
    | nil =>
      simp only [placeFields, attachPadding, PaddingPartitionOk] at hrec ⊢
      exact ⟨by omega, hrec⟩
    | cons p3 rest' =>
      rcases p3 with ⟨sz3, al3⟩
      simp only [placeFields, attachPadding, PaddingPartitionOk] at hrec ⊢
      exact ⟨by omega, hrec⟩

theorem computeStructLayout_valid {ms : List ComputedShape}
    (hms : ∀ m ∈ ms, 0 < m.inlineSize ∧ isValidAlignment m.alignment) :
    let sl := computeStructLayout ms
    isValidAlignment sl.shape.alignment ∧
    0 < sl.shape.inlineSize ∧
    sl.shape.alignment ∣ sl.shape.inlineSize ∧
    PaddingPartitionOk sl.shape.inlineSize sl.fields ∧
    (ms = [] → sl.shape.inlineSize = 1 ∧ sl.shape.alignment = 1 ∧ sl.trailingPadding = 1) ∧
    (ms ≠ [] → sl.trailingPadding < sl.shape.alignment) := by
  intro sl
  have hal : isValidAlignment sl.shape.alignment := by
    apply listMax_valid (Or.inl rfl)
    intro a ha
    obtain ⟨m, hm, rfl⟩ := List.mem_map.mp ha
    exact (hms m hm).2
  have halPos : 0 < sl.shape.alignment := isValidAlignment_pos hal
  cases ms with
  | nil =>
    refine ⟨hal, by decide, ⟨1, rfl⟩, trivial, fun _ => ⟨rfl, rfl, rfl⟩, fun h => absurd rfl h⟩
  | cons m ms =>
    have hm := hms m List.mem_cons_self
    have hrawPos : 0 < (placeFields 0 ((m :: ms).map fun x => (x.inlineSize, x.alignment))).2 :=
      placeFields_pos_of_cons 0 m.inlineSize m.alignment _ hm.1
    have hszPos : 0 < sl.shape.inlineSize := by
      simp only [sl, computeStructLayout, List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte]
      exact alignUp_pos_of_pos hrawPos
    have hdvd : sl.shape.alignment ∣ sl.shape.inlineSize := by
      simp only [sl, computeStructLayout, List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte]
      exact alignUp_dvd _ _ halPos
    have hge : (placeFields 0 ((m :: ms).map fun x => (x.inlineSize, x.alignment))).2 ≤
        sl.shape.inlineSize := by
      simp only [sl, computeStructLayout, List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte]
      exact alignUp_ge _ _
    have hpart : PaddingPartitionOk sl.shape.inlineSize sl.fields := by
      simp only [sl, computeStructLayout] at hge ⊢
      exact attachPadding_partitionOk _ 0 _ hge
    have htrail : sl.trailingPadding < sl.shape.alignment := by
      simp only [sl, computeStructLayout, List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte]
      exact alignUp_sub_lt _ _ halPos
    exact ⟨hal, hszPos, hdvd, hpart, fun h => absurd h (List.cons_ne_nil _ _), fun _ => htrail⟩

end FidlgenCurry.Verify.LayoutCheck
