/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
End-to-end soundness and IR-correspondence theorems for
`FidlgenCurry.Lower.lowerIrToSchema` against `Sdk.Vx.Tcb.Fidl.Schema`, composing
`LayoutCheck.lean` and `Sha256.lean`, plus concrete kernel-checked
translation-validation theorems over canonical Fuchsia protocol IRs
(`echo.fidl.json`, `fuchsia_examples.fidl.json`, and `fuchsia_io.fidl.json`)
(`role = "proof"`, untrusted verification tooling).

* Zero `sorry`, zero `bv_decide`, zero `native_decide`, zero `partial`.
* What each pass and theorem establishes:
  - `validateIrLayouts`: recomputes FIDL v2 inline sizes, natural alignments,
    struct field offsets and padding intervals, nesting depth, handle bounds,
    out-of-line bounds, padding/flexible-envelope flags, table/union ordinal
    monotonicity, positive array counts, unboxed inline cycle freedom, and
    declaration-name uniqueness from first principles (including out-of-line
    recursive types), rejecting any mismatching `fidlc` hint.
  - `validateIrOrdinals` / `validateIrOrdinalsWith`: verifies per-protocol
    64-bit ordinal uniqueness, non-zero and `< 2^63` (epitaph-disjoint) bounds,
    and exact RFC-0029 SHA-256 selector agreement (`lowerIrToSchema_ordinals_sound`
    / `lowerIrToSchema_ordinals_sound_with`).
  - `FidlLibraryWf` (`lowerIrToSchema_end_to_end_sound`): proves `ProtocolDescWf`
    (unique `findMethod` dispatch, valid v2 transactional headers, direction/payload
    consistency, and `FidlTypeWf` payloads) on every lowered protocol and
    `FidlTypeWf` (alignments in `{1, 2, 4, 8}`, positive alignment-divisible inline
    sizes, naturally aligned non-overlapping `StructFieldsWf`, strictly increasing
    non-zero table/union ordinals, integer-width strict enum/bits bounds, and
    alignment-divisible recursive `.ref` targets) on every lowered named type.
  - `IrTypeMatchesFidlType` / `IrLibraryMatchesSchema`
    (`lowerType_matches_ir`, `lowerIrToSchema_matches_ir`): proves exact structural
    fidelity between the input `IrLibrary` and the lowered `(protos, types)` --
    exact primitive subtypes (`primOfSubtype?`), string/vector `maxCount` and
    `nullable`, array `count`, handle/endpoint `(objType, rights, nullable)`,
    struct/table/union `inlineSize`, `isResource`, `strict`/`flexible`, `nullable`,
    field/variant names, offsets, and ordinals, enum members / bits masks, and
    recursive `.ref` targets.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.verify.Sha256
import tools.fidl.fidlgen_curry.verify.LayoutCheck
import tools.fidl.fidlgen_curry.verify.RealIrData
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.Verify.LowerSoundness

open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.Verify.Sha256
open FidlgenCurry.Verify.LayoutCheck
open FidlgenCurry.Verify.RealIrData
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Schema Member, Method, Protocol & Library Well-Formedness Predicates -/

/-- Well-formedness of an individual struct field (`FidlField`) inside a struct of size
    `inlineSize`. -/
def StructFieldWf (inlineSize : Nat) (f : FidlField) : Prop :=
  isValidAlignment (schemaAlignment f.ty) ∧
  0 < f.ty.inlineSize ∧
  schemaAlignment f.ty ∣ f.offset ∧
  f.offset + f.ty.inlineSize ≤ inlineSize ∧
  FidlTypeWf f.ty

/-- Well-formedness of an individual table member (`FidlTableField`). -/
def TableMemberWf (f : FidlTableField) : Prop :=
  0 < f.ordinal ∧
  isValidAlignment (schemaAlignment f.ty) ∧
  0 < f.ty.inlineSize ∧
  FidlTypeWf f.ty

/-- Well-formedness of an individual union member (`FidlUnionVariant`). -/
def UnionMemberWf (v : FidlUnionVariant) : Prop :=
  v.ordinal ≠ 0#64 ∧
  0 < v.ordinal.toNat ∧
  isValidAlignment (schemaAlignment v.ty) ∧
  0 < v.ty.inlineSize ∧
  FidlTypeWf v.ty

/-- Well-formedness and transactional header consistency of a lowered method descriptor
    (`FidlMethod`) with `Sdk.Vx.Tcb.Fidl.Schema`. -/
def MethodDescWf (fm : FidlMethod) : Prop :=
  fm.ordinal ≠ 0#64 ∧
  fm.ordinal.toNat < 2 ^ 63 ∧
  fm.ordinal ≠ 0xffffffffffffffff#64 ∧
  (fm.hasRequest = true ∨ fm.hasResponse = true) ∧
  (fm.hasRequest = false → fm.requestType = none) ∧
  (fm.hasResponse = false → fm.responseType = none) ∧
  (∀ txid, validateHeaderV2 {
      txid := txid
      dynamicFlags := if fm.strict then dynamicFlagsStrict else dynamicFlagsFlexible
      ordinal := fm.ordinal } = .ok ()) ∧
  (∀ ty, fm.requestType = some ty → FidlTypeWf ty) ∧
  (∀ ty, fm.responseType = some ty → FidlTypeWf ty)

/-- `FidlMethodKind` guarantees direction non-emptiness and payload-direction consistency
    by construction. -/
theorem fidlMethod_kind_wf (fm : FidlMethod) :
    (fm.hasRequest = true ∨ fm.hasResponse = true) ∧
    (fm.hasRequest = false → fm.requestType = none) ∧
    (fm.hasResponse = false → fm.responseType = none) := by
  unfold FidlMethod.hasRequest FidlMethod.hasResponse FidlMethod.requestType FidlMethod.responseType
  cases fm.kind <;> simp [FidlMethodKind.hasRequest, FidlMethodKind.hasResponse,
    FidlMethodKind.requestType, FidlMethodKind.responseType]

/-- Well-formedness of a lowered protocol descriptor (`FidlProtocol`):
    unique method ordinals, unique `FidlProtocol.findMethod` dispatch, and `MethodDescWf`
    for every method. -/
def ProtocolDescWf (fp : FidlProtocol) : Prop :=
  (fp.methods.map (·.ordinal)).Nodup ∧
  ∀ fm ∈ fp.methods, MethodDescWf fm ∧ fp.findMethod fm.ordinal = some fm

/-- Library-level structural and wire-layout well-formedness of lowered protocols and
    named composite types `(protos, types)`. -/
structure FidlLibraryWf (protos : List FidlProtocol)
    (types : List (String × FidlType)) : Prop where
  protocolsWf : ∀ fp ∈ protos, ProtocolDescWf fp
  namedTypesWf : ∀ nt ∈ types,
    FidlTypeWf nt.2 ∧
    isValidAlignment (schemaAlignment nt.2) ∧
    0 < nt.2.inlineSize ∧
    schemaAlignment nt.2 ∣ nt.2.inlineSize

/-! ### Extraction Lemmas for Struct/Table/Union Members -/

theorem structFieldsWf_mem_fieldWf {sz : Nat} :
    ∀ {pos : Nat} {fs : List FidlField},
      StructFieldsWf sz pos fs →
      (∀ f ∈ fs, FidlTypeWf f.ty) →
      ∀ f ∈ fs, StructFieldWf sz f
  | _, [], _, _, _, hmem => by cases hmem
  | _, f :: fs, ⟨_, _, hdvd, _, hpos, hbound, hrest⟩, hwf, x, hmem => by
    cases hmem with
    | head =>
      have hty := hwf f List.mem_cons_self
      have hsa := fidlTypeWf_size_align hty
      exact ⟨hsa.1, hpos, hdvd, hbound, hty⟩
    | tail _ htail =>
      exact structFieldsWf_mem_fieldWf hrest
        (fun g hg => hwf g (List.mem_cons_of_mem _ hg)) x htail

theorem tableWf_members {fs : List FidlTableField} {res : Bool} (h : FidlTypeWf (.table fs res)) :
    StrictOrdinalsFrom 0 (fs.map (·.ordinal)) ∧
    (fs.map (·.ordinal)).Nodup ∧
    ∀ f ∈ fs, TableMemberWf f := by
  cases h with
  | table _ hords hwf =>
    refine ⟨hords, strictOrdinalsFrom_nodup hords, ?_⟩
    intro f hf
    have hty := hwf f hf
    have hsa := fidlTypeWf_size_align hty
    have hpos : 0 < f.ordinal :=
      strictOrdinalsFrom_pos hords f.ordinal (List.mem_map.mpr ⟨f, hf, rfl⟩)
    exact ⟨hpos, hsa.1, hsa.2.1, hty⟩

private theorem nodup_of_map {α β : Type} (f : α → β) :
    ∀ {xs : List α}, (xs.map f).Nodup → xs.Nodup
  | [], _ => List.nodup_nil
  | x :: xs, h => by
    simp only [List.map_cons, List.nodup_cons] at h
    refine List.nodup_cons.mpr ⟨?_, nodup_of_map f h.2⟩
    intro hmem
    exact h.1 (List.mem_map.mpr ⟨x, hmem, rfl⟩)

theorem unionWf_members {vs : List FidlUnionVariant} {flex null res : Bool}
    (h : FidlTypeWf (.union vs flex null res)) :
    StrictOrdinalsFrom 0 (vs.map (·.ordinal.toNat)) ∧
    (vs.map (·.ordinal)).Nodup ∧
    ∀ v ∈ vs, UnionMemberWf v := by
  cases h with
  | union _ _ _ hords hwf =>
    have hndNat : (vs.map (·.ordinal.toNat)).Nodup := strictOrdinalsFrom_nodup hords
    have hnd : (vs.map (·.ordinal)).Nodup := by
      have hcomp : (vs.map (·.ordinal)).map BitVec.toNat = vs.map (·.ordinal.toNat) := by
        simp [List.map_map, Function.comp_def]
      exact nodup_of_map BitVec.toNat (hcomp ▸ hndNat)
    refine ⟨hords, hnd, ?_⟩
    intro v hv
    have hty := hwf v hv
    have hsa := fidlTypeWf_size_align hty
    have hpos : 0 < v.ordinal.toNat :=
      strictOrdinalsFrom_pos hords v.ordinal.toNat (List.mem_map.mpr ⟨v, hv, rfl⟩)
    have hne0 : v.ordinal ≠ 0#64 := by
      intro h0
      rw [h0] at hpos
      exact absurd hpos (by decide)
    exact ⟨hne0, hpos, hsa.1, hsa.2.1, hty⟩

theorem structWf_members {sz : Nat} {fs : List FidlField} {res : Bool}
    (h : FidlTypeWf (.struct sz fs res)) :
    0 < sz ∧
    isValidAlignment (schemaFieldsAlignment fs) ∧
    schemaFieldsAlignment fs ∣ sz ∧
    StructFieldsWf sz 0 fs ∧
    SchemaStructLayoutOk sz 0 fs ∧
    (∀ f ∈ fs, StructFieldWf sz f) := by
  cases h with
  | struct _ hpos hal hdvd _ hwf hswf =>
    exact ⟨hpos, hal, hdvd, hswf, structFieldsWf_implies_schemaLayoutOk hswf,
           structFieldsWf_mem_fieldWf hswf hwf⟩

/-! ### Helper: `FidlProtocol.findMethod` Uniqueness & `mapE` Pointwise Relation -/

theorem findMethod_eq_some_of_nodup :
    ∀ {ms : List FidlMethod}, (ms.map (·.ordinal)).Nodup →
      ∀ {fm : FidlMethod}, fm ∈ ms →
        ms.find? (fun m => m.ordinal == fm.ordinal) = some fm
  | [], _, _, hm => by cases hm
  | m :: ms, hnd, fm, hm => by
    simp only [List.map_cons, List.nodup_cons] at hnd
    cases hm with
    | head => simp [List.find?]
    | tail _ htail =>
      have hne : (m.ordinal == fm.ordinal) = false := by
        cases h : (m.ordinal == fm.ordinal) with
        | false => rfl
        | true =>
          exfalso
          have heq : m.ordinal = fm.ordinal := beq_iff_eq.mp h
          apply hnd.1
          rw [heq]
          exact List.mem_map.mpr ⟨fm, htail, rfl⟩
      simp only [List.find?, hne]
      exact findMethod_eq_some_of_nodup hnd.2 htail

theorem mapE_mem_right {α β : Type} {f : α → Except String β} {xs : List α} {ys : List β}
    (h : mapE f xs = .ok ys) :
    ∀ y ∈ ys, ∃ x ∈ xs, f x = .ok y := by
  induction xs generalizing ys with
  | nil => cases h; intro _ hy; cases hy
  | cons x xs ih =>
    unfold mapE at h
    cases hx : f x with
    | error _ => simp [hx] at h
    | ok y0 =>
      cases hxs : mapE f xs with
      | error _ => simp [hx, hxs] at h
      | ok ys' =>
        simp only [hx, hxs, Except.ok.injEq] at h
        subst h
        intro y hy
        cases hy with
        | head => exact ⟨x, List.mem_cons_self, hx⟩
        | tail _ htail =>
          obtain ⟨a, ha, hfa⟩ := ih hxs y htail
          exact ⟨a, List.mem_cons_of_mem _ ha, hfa⟩

theorem mapE_map_eq {α β γ : Type} {f : α → Except String β} {g : α → γ} {k : β → γ}
    (hfg : ∀ a b, f a = .ok b → k b = g a) :
    ∀ {xs : List α} {ys : List β}, mapE f xs = .ok ys → ys.map k = xs.map g
  | [], _, h => by cases h; rfl
  | x :: xs, ys, h => by
    unfold mapE at h
    cases hx : f x with
    | error _ => simp [hx] at h
    | ok y0 =>
      cases hxs : mapE f xs with
      | error _ => simp [hx, hxs] at h
      | ok ys' =>
        simp only [hx, hxs, Except.ok.injEq] at h
        subst h
        simp only [List.map_cons, hfg x y0 hx, mapE_map_eq hfg hxs]

/-! ### Determinism & Ordinal Soundness of `lowerIrToSchema` -/

/-- `lowerIrToSchema` is deterministic: any two successful runs on the same IR agree. -/
theorem lowerIrToSchema_deterministic {lib : IrLibrary}
    {r₁ r₂ : List FidlProtocol × List (String × FidlType)}
    (h₁ : lowerIrToSchema lib = .ok r₁) (h₂ : lowerIrToSchema lib = .ok r₂) : r₁ = r₂ := by
  rw [h₁] at h₂
  cases h₂
  rfl

/-- Helper: extract method properties from `lowerMethod`. -/
theorem lowerMethod_props {lib : IrLibrary} {m : IrMethod} {fm : FidlMethod}
    (h : lowerMethod lib m = .ok fm) :
    fm.name = m.name ∧
    fm.strict = m.strict ∧
    fm.hasRequest = m.hasRequest ∧
    fm.hasResponse = m.hasResponse ∧
    fm.ordinal = BitVec.ofNat 64 m.ordinal ∧
    fm.ordinal.toNat = m.ordinal ∧
    fm.ordinal ≠ 0#64 ∧
    (fm.hasRequest = true ∨ fm.hasResponse = true) := by
  unfold lowerMethod at h
  split at h
  · cases h
  · rename_i hord
    simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq, not_or, Nat.not_le] at hord
    have htoNat : (BitVec.ofNat 64 m.ordinal).toNat = m.ordinal := by
      rw [BitVec.toNat_ofNat]; exact Nat.mod_eq_of_lt hord.2
    have hnz : BitVec.ofNat 64 m.ordinal ≠ 0#64 := by
      intro h0
      have := congrArg BitVec.toNat h0
      rw [htoNat] at this
      exact hord.1 this
    cases hreq : m.hasRequest <;> cases hresp : m.hasResponse <;>
      simp only [hreq, hresp] at h
    · cases h
    · cases hrp : m.requestPayload with
      | some _ => simp only [hrp] at h; cases h
      | none =>
        simp only [hrp] at h
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp only [hr] at h; cases h
        | ok resp =>
          simp only [hr, Except.ok.injEq] at h
          subst h
          exact ⟨rfl, rfl, rfl, rfl, rfl, htoNat, hnz, Or.inr rfl⟩
    · cases hsp : m.responsePayload with
      | some _ => simp only [hsp] at h; cases h
      | none =>
        simp only [hsp] at h
        cases hq : lowerPayload lib m.requestPayload with
        | error _ => simp only [hq] at h; cases h
        | ok req =>
          simp only [hq, Except.ok.injEq] at h
          subst h
          exact ⟨rfl, rfl, rfl, rfl, rfl, htoNat, hnz, Or.inl rfl⟩
    · cases hq : lowerPayload lib m.requestPayload with
      | error _ => simp only [hq] at h; cases h
      | ok req =>
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp only [hq, hr] at h; cases h
        | ok resp =>
          simp only [hq, hr, Except.ok.injEq] at h
          subst h
          exact ⟨rfl, rfl, rfl, rfl, rfl, htoNat, hnz, Or.inl rfl⟩

/-- Ordinal soundness of `lowerIrToSchema` with explicit `@selector` map:
    every lowered protocol has pairwise-distinct 64-bit ordinals, unique `findMethod`
    dispatch, non-zero & `< 2^63` (never epitaph `0xffffffffffffffff`) ordinals, and
    exact RFC-0029 SHA-256 ordinal agreement. -/
theorem lowerIrToSchema_ordinals_sound_with {selectors : SelectorMap} {lib : IrLibrary}
    {protos : List FidlProtocol} {types : List (String × FidlType)}
    (ho : validateIrOrdinalsWith selectors lib = .ok ())
    (hl : lowerIrToSchema lib = .ok (protos, types)) :
    ∀ fp ∈ protos,
      (fp.methods.map (·.ordinal)).Nodup ∧
      ∀ fm ∈ fp.methods,
        fp.findMethod fm.ordinal = some fm ∧
        fm.ordinal ≠ 0#64 ∧
        fm.ordinal.toNat < 2 ^ 63 ∧
        fm.ordinal ≠ 0xffffffffffffffff#64 ∧
        fm.ordinal.toNat = (expectedMethodOrdinal selectors lib.name fp.name fm.name).toNat := by
  unfold lowerIrToSchema at hl
  cases hp : mapE (lowerProtocol lib) lib.protocols with
  | error _ => simp [hp] at hl
  | ok ps =>
    simp only [hp] at hl
    cases ht : lowerNamedTypes lib with
    | error _ => simp [ht] at hl
    | ok ts =>
      simp only [ht, Except.ok.injEq, Prod.mk.injEq] at hl
      rcases hl with ⟨rfl, rfl⟩
      intro fp hfp
      obtain ⟨p, hpin, hpl⟩ := mapE_mem_right hp fp hfp
      obtain ⟨hpNodup, hpMeths⟩ := validateIrOrdinalsWith_sound ho p hpin
      unfold lowerProtocol at hpl
      split at hpl
      · cases hpl
      · split at hpl
        · cases hpl
        · split at hpl
          · cases hpl
          · cases hop : lowerOpenness p.openness with
            | error _ => simp [hop] at hpl
            | ok _ =>
              simp only [hop] at hpl
              cases hmm : mapE (lowerMethod lib) p.methods with
              | error _ => simp [hmm] at hpl
              | ok ms =>
                simp only [hmm, Except.ok.injEq] at hpl
                subst hpl
                have hordMap : ms.map (fun fm => fm.ordinal.toNat) = p.methods.map (·.ordinal) :=
                  mapE_map_eq (fun m fm hlm => (lowerMethod_props hlm).2.2.2.2.2.1) hmm
                have hbvNodup : (ms.map (·.ordinal)).Nodup := by
                  have hcomp : (ms.map (·.ordinal)).map BitVec.toNat = p.methods.map (·.ordinal) := by
                    simpa [List.map_map, Function.comp_def] using hordMap
                  exact nodup_of_map BitVec.toNat (hcomp ▸ hpNodup)
                refine ⟨hbvNodup, ?_⟩
                intro fm hfm
                obtain ⟨m, hmin, hml⟩ := mapE_mem_right hmm fm hfm
                obtain ⟨hname, _, _, _, _, htoNat, hnz, _⟩ := lowerMethod_props hml
                obtain ⟨_, hlt63, hsha⟩ := hpMeths m hmin
                have hlt : fm.ordinal.toNat < 2 ^ 63 := htoNat ▸ hlt63
                have hneEpitaph : fm.ordinal ≠ 0xffffffffffffffff#64 := by
                  intro hEq
                  have := congrArg BitVec.toNat hEq
                  have hepi : (0xffffffffffffffff#64).toNat = 2 ^ 64 - 1 := by decide
                  rw [hepi] at this
                  omega
                refine ⟨findMethod_eq_some_of_nodup hbvNodup hfm, hnz, hlt, hneEpitaph, ?_⟩
                rw [htoNat, hname]
                exact hsha

/-- Default RFC-0029 SHA-256 ordinal agreement (`validateIrOrdinals` with no overrides):
    every lowered method ordinal equals `fidlMethodOrdinal` of the protocol's
    `(library, shortName)` and the method's name. -/
theorem lowerIrToSchema_ordinals_sound {lib : IrLibrary}
    {protos : List FidlProtocol} {types : List (String × FidlType)}
    (ho : validateIrOrdinals lib = .ok ())
    (hl : lowerIrToSchema lib = .ok (protos, types)) :
    ∀ fp ∈ protos,
      (fp.methods.map (·.ordinal)).Nodup ∧
      ∀ fm ∈ fp.methods,
        let (pLib, pShort) := splitQualified lib.name fp.name
        fp.findMethod fm.ordinal = some fm ∧
        fm.ordinal ≠ 0#64 ∧
        fm.ordinal.toNat < 2 ^ 63 ∧
        fm.ordinal.toNat = (fidlMethodOrdinal pLib pShort fm.name).toNat := by
  intro fp hfp
  obtain ⟨hnd, hms⟩ := lowerIrToSchema_ordinals_sound_with ho hl fp hfp
  refine ⟨hnd, ?_⟩
  intro fm hfm
  obtain ⟨hfind, hnz, hlt, _, hsha⟩ := hms fm hfm
  refine ⟨hfind, hnz, hlt, ?_⟩
  unfold expectedMethodOrdinal resolveMethodSelector findSelectorOverride at hsha
  unfold fidlMethodOrdinal
  exact hsha

/-! ### Structural IR-to-Schema Correspondence (`IrTypeMatchesFidlType`) -/

/-- Independent base-10 value of a non-empty ASCII digit list (spec-only, separate from `Lower`). -/
def decimalCharsVal : List Char → Option Nat
  | [] => none
  | c :: cs => go 0 (c :: cs)
where
  go (acc : Nat) : List Char → Option Nat
    | [] => some acc
    | d :: ds =>
      if '0'.toNat ≤ d.toNat && d.toNat ≤ '9'.toNat then
        go (acc * 10 + (d.toNat - '0'.toNat)) ds
      else
        none

/-- Independent signed integer meaning of a `fidlc` enum literal string `s` as `z : Int`. -/
def IrIntLiteralDenotes (s : String) (z : Int) : Prop :=
  match s.toList with
  | '-' :: rest => ∃ mag : Nat, 1 ≤ mag ∧ decimalCharsVal rest = some mag ∧ z = -(mag : Int)
  | cs => ∃ n : Nat, decimalCharsVal cs = some n ∧ z = (n : Int)

/-- Independent two's-complement wire encoding of an integer `z : Int` at FIDL integer
    primitive `p` (`uint8..uint64` or `int8..int64`) into raw unsigned `Nat` via Lean's
    `BitVec.ofInt` at width `8 * p.inlineSize` (independent of `Lower.parseEnumRaw`). -/
def EnumRawMatchesPrimInt (p : FidlPrimType) (z : Int) (raw : Nat) : Prop :=
  let bits := 8 * p.inlineSize
  (isUnsignedIntPrim p = true ∧ 0 ≤ z ∧ z < (2 ^ bits : Nat) ∧
    raw = (BitVec.ofInt bits z).toNat) ∨
  (isSignedIntPrim p = true ∧
    -((2 ^ (bits - 1) : Nat) : Int) ≤ z ∧ z < (2 ^ (bits - 1) : Nat) ∧
    raw = (BitVec.ofInt bits z).toNat)

private theorem parseDecimalCharsAux_eq_go :
    ∀ (acc : Nat) (cs : List Char), parseDecimalCharsAux acc cs = decimalCharsVal.go acc cs
  | _, [] => rfl
  | acc, c :: cs => by
    unfold parseDecimalCharsAux decimalCharsVal.go
    split
    · exact parseDecimalCharsAux_eq_go _ cs
    · rfl

private theorem parseDecimalNat?_eq_decimalCharsVal (s : String) :
    parseDecimalNat? s = decimalCharsVal s.toList := by
  unfold parseDecimalNat? decimalCharsVal
  cases s.toList with
  | nil => rfl
  | cons c cs => exact parseDecimalCharsAux_eq_go 0 (c :: cs)

private theorem bitVec_ofInt_nat_toNat (w n : Nat) (h : n < 2 ^ w) :
    (BitVec.ofInt w (n : Int)).toNat = n := by
  rw [BitVec.toNat_ofInt]
  have hMod : ((n : Int) % (2 ^ w : Nat)) = (n : Int) :=
    Int.emod_eq_of_lt (Int.natCast_nonneg n) (Int.ofNat_lt.mpr h)
  rw [hMod]
  rfl

private theorem bitVec_ofInt_neg_toNat (w mag : Nat) (hw : 1 ≤ w)
    (h1 : 1 ≤ mag) (h2 : mag ≤ 2 ^ (w - 1)) :
    (BitVec.ofInt w (-(mag : Int))).toNat = 2 ^ w - mag := by
  have hpow : 2 ^ w = 2 * 2 ^ (w - 1) := by
    cases w with
    | zero => omega
    | succ k => simp [Nat.pow_succ]; omega
  have hlt : mag < 2 ^ w := by omega
  have hSubLt : 2 ^ w - mag < 2 ^ w := by omega
  have hEqInt : -(mag : Int) = ((2 ^ w - mag : Nat) : Int) + (-1 : Int) * ((2 ^ w : Nat) : Int) := by
    omega
  rw [BitVec.toNat_ofInt, hEqInt, Int.add_mul_emod_self_right,
      Int.emod_eq_of_lt (Int.natCast_nonneg _) (Int.ofNat_lt.mpr hSubLt)]
  rfl

private theorem parseEnumRaw_sound {p : FidlPrimType} {s : String} {raw : Nat}
    (h : parseEnumRaw p s = .ok raw) :
    ∃ z : Int, IrIntLiteralDenotes s z ∧ EnumRawMatchesPrimInt p z raw := by
  unfold parseEnumRaw at h
  dsimp only at h
  cases hu : isUnsignedIntPrim p with
  | true =>
    simp only [hu, ↓reduceIte] at h
    cases hneg : isNegDecimal s with
    | true => simp [hneg] at h
    | false =>
      simp only [hneg, Bool.false_eq_true, ↓reduceIte] at h
      cases hdec : parseDecimalNat? s with
      | none => simp [hdec] at h
      | some n =>
        simp only [hdec] at h
        split at h
        · rename_i hlt
          injection h with hEq; subst hEq
          have hDen : IrIntLiteralDenotes s (n : Int) := by
            unfold IrIntLiteralDenotes
            rw [parseDecimalNat?_eq_decimalCharsVal] at hdec
            unfold isNegDecimal at hneg
            cases hl : s.toList with
            | nil => rw [hl] at hdec; cases hdec
            | cons c cs =>
              rw [hl] at hneg hdec
              by_cases hc : c = '-'
              · subst hc; cases hneg
              · split
                · rename_i rest heq; cases heq; exact absurd rfl hc
                · exact ⟨n, hdec, rfl⟩
          exact ⟨(n : Int), hDen, Or.inl ⟨hu, Int.natCast_nonneg n, Int.ofNat_lt.mpr hlt,
            (bitVec_ofInt_nat_toNat (8 * p.inlineSize) n hlt).symm⟩⟩
        · cases h
  | false =>
    simp only [hu, Bool.false_eq_true, ↓reduceIte] at h
    cases hs : isSignedIntPrim p with
    | false => simp [hs] at h
    | true =>
      simp only [hs, ↓reduceIte] at h
      have hBitsGe : 1 ≤ 8 * p.inlineSize := by
        cases p <;> simp [isSignedIntPrim] at hs <;> simp [FidlPrimType.inlineSize]
      have hPowHalf : 2 ^ (8 * p.inlineSize - 1) ≤ 2 ^ (8 * p.inlineSize) :=
        Nat.pow_le_pow_right (by omega) (by omega)
      cases hneg : isNegDecimal s with
      | true =>
        simp only [hneg, ↓reduceIte] at h
        cases hmag : parseNegMagnitude? s with
        | none => simp [hmag] at h
        | some mag =>
          simp only [hmag] at h
          split at h
          · rename_i hRng
            simp only [Bool.and_eq_true, decide_eq_true_eq] at hRng
            injection h with hEq; subst hEq
            have hDen : IrIntLiteralDenotes s (-(mag : Int)) := by
              unfold IrIntLiteralDenotes
              unfold parseNegMagnitude? at hmag
              cases hl : s.toList with
              | nil => rw [hl] at hmag; cases hmag
              | cons c cs =>
                rw [hl] at hmag
                by_cases hc : c = '-'
                · subst hc
                  cases cs with
                  | nil => cases hmag
                  | cons d ds =>
                    simp only [parseDecimalCharsAux_eq_go] at hmag
                    exact ⟨mag, hRng.1, hmag, rfl⟩
                · split at hmag
                  · rename_i rest heq; cases heq; exact absurd rfl hc
                  · cases hmag
            exact ⟨-(mag : Int), hDen, Or.inr ⟨hs, by omega, by omega,
              (bitVec_ofInt_neg_toNat (8 * p.inlineSize) mag hBitsGe hRng.1 hRng.2).symm⟩⟩
          · cases h
      | false =>
        simp only [hneg, Bool.false_eq_true, ↓reduceIte] at h
        cases hdec : parseDecimalNat? s with
        | none => simp [hdec] at h
        | some n =>
          simp only [hdec] at h
          split at h
          · rename_i hlt
            injection h with hEq; subst hEq
            have hDen : IrIntLiteralDenotes s (n : Int) := by
              unfold IrIntLiteralDenotes
              rw [parseDecimalNat?_eq_decimalCharsVal] at hdec
              unfold isNegDecimal at hneg
              cases hl : s.toList with
              | nil => rw [hl] at hdec; cases hdec
              | cons c cs =>
                rw [hl] at hneg hdec
                by_cases hc : c = '-'
                · subst hc; cases hneg
                · split
                  · rename_i rest heq; cases heq; exact absurd rfl hc
                  · exact ⟨n, hdec, rfl⟩
            exact ⟨(n : Int), hDen, Or.inr ⟨hs, by omega, Int.ofNat_lt.mpr hlt,
              (bitVec_ofInt_nat_toNat (8 * p.inlineSize) n (Nat.lt_of_lt_of_le hlt hPowHalf)).symm⟩⟩
          · cases h

private theorem mem_insertSortedNat (x y : Nat) :
    ∀ (ys : List Nat), y ∈ insertSortedNat x ys ↔ y = x ∨ y ∈ ys
  | [] => by simp [insertSortedNat]
  | z :: zs => by
    unfold insertSortedNat
    split
    · simp [List.mem_cons]
    · split
      · rename_i hEq
        have hxz : x = z := beq_iff_eq.mp hEq
        subst hxz
        simp [List.mem_cons]
      · simp only [List.mem_cons, mem_insertSortedNat x y zs]
        exact ⟨fun h => by rcases h with h | h | h <;> simp [h],
               fun h => by rcases h with h | h | h <;> simp [h]⟩

private theorem insertSortedNat_pairwise (x : Nat) :
    ∀ {ys : List Nat}, ys.Pairwise (· < ·) → (insertSortedNat x ys).Pairwise (· < ·)
  | [], _ => List.pairwise_singleton _ _
  | z :: zs, hp => by
    unfold insertSortedNat
    obtain ⟨hzLt, hzsP⟩ := List.pairwise_cons.mp hp
    split
    · rename_i hlt
      refine List.pairwise_cons.mpr ⟨?_, hp⟩
      intro b hb
      simp only [List.mem_cons] at hb
      rcases hb with rfl | hbIn
      · exact hlt
      · exact Nat.lt_trans hlt (hzLt b hbIn)
    · rename_i hNotLt
      split
      · exact hp
      · rename_i hNe
        have hzx : z < x := by
          have hne' : x ≠ z := fun hEq => hNe (beq_iff_eq.mpr hEq)
          omega
        refine List.pairwise_cons.mpr ⟨?_, insertSortedNat_pairwise x hzsP⟩
        intro b hb
        rw [mem_insertSortedNat] at hb
        rcases hb with rfl | hbIn
        · exact hzx
        · exact hzLt b hbIn

private theorem mem_sortDedupNat (y : Nat) :
    ∀ (xs : List Nat), y ∈ sortDedupNat xs ↔ y ∈ xs
  | [] => by simp [sortDedupNat]
  | x :: xs => by
    change y ∈ insertSortedNat x (sortDedupNat xs) ↔ y ∈ x :: xs
    rw [mem_insertSortedNat, mem_sortDedupNat y xs, List.mem_cons]

private theorem sortDedupNat_nodup (xs : List Nat) : (sortDedupNat xs).Nodup := by
  have hP : (sortDedupNat xs).Pairwise (· < ·) := by
    induction xs with
    | nil => exact List.Pairwise.nil
    | cons x xs ih =>
      simp only [sortDedupNat, List.foldr_cons]
      exact insertSortedNat_pairwise x ih
  exact hP.imp (fun h => Nat.ne_of_lt h)

private theorem enumMemberRawVals_sound {p : FidlPrimType} {members : List IrEnumMember}
    {ms : List Nat} (h : enumMemberRawVals p members = .ok ms) :
    (isUnsignedIntPrim p = true ∨ isSignedIntPrim p = true) ∧
    (∀ m ∈ members, ∃ z raw, IrIntLiteralDenotes m.value z ∧
      EnumRawMatchesPrimInt p z raw ∧ raw ∈ ms) ∧
    (∀ raw ∈ ms, ∃ m ∈ members, ∃ z, IrIntLiteralDenotes m.value z ∧
      EnumRawMatchesPrimInt p z raw) ∧
    ms.Nodup := by
  unfold enumMemberRawVals at h
  split at h
  · cases h
  · rename_i hInt
    simp only [Bool.and_eq_true, Bool.not_eq_true'] at hInt
    have hpInt : isUnsignedIntPrim p = true ∨ isSignedIntPrim p = true := by
      cases hu : isUnsignedIntPrim p <;> cases hs : isSignedIntPrim p <;> simp_all
    split at h
    · cases h
    · cases hm : mapE (fun m => parseEnumRaw p m.value) members with
      | error _ => simp [hm] at h
      | ok raws =>
        simp only [hm, Except.ok.injEq] at h
        subst h
        refine ⟨hpInt, ?_, ?_, sortDedupNat_nodup raws⟩
        · intro m hmem
          obtain ⟨raw, hrawIn, hparse⟩ := mapE_mem hm m hmem
          obtain ⟨z, hDen, hEnc⟩ := parseEnumRaw_sound hparse
          exact ⟨z, raw, hDen, hEnc, (mem_sortDedupNat raw raws).mpr hrawIn⟩
        · intro raw hrawIn
          have hrawIn' : raw ∈ raws := (mem_sortDedupNat raw raws).mp hrawIn
          obtain ⟨m, hmIn, hparse⟩ := mapE_mem_right hm raw hrawIn'
          obtain ⟨z, hDen, hEnc⟩ := parseEnumRaw_sound hparse
          exact ⟨m, hmIn, z, hDen, hEnc⟩

/-- Declarative mapping from `fidlc` primitive `subtype` strings to `FidlPrimType`. -/
def primOfSubtype? : String → Option FidlPrimType
  | "bool" => some .bool
  | "int8" => some .int8
  | "uint8" => some .uint8
  | "int16" => some .int16
  | "uint16" => some .uint16
  | "int32" => some .int32
  | "uint32" => some .uint32
  | "int64" => some .int64
  | "uint64" => some .uint64
  | "float32" => some .float32
  | "float64" => some .float64
  | _ => none

theorem primOfSubtype?_of_lowerPrim {sub : String} {p : FidlPrimType}
    (h : lowerPrim sub = .ok p) : primOfSubtype? sub = some p := by
  unfold lowerPrim at h
  split at h <;> (try cases h) <;> rfl

mutual
  /-- Exact structural correspondence between a `fidlc` `IrType` and its lowered
      `Sdk.Vx.Tcb.Fidl.Schema.FidlType` under `lib` and active cycle-detection stack `vis`:
      preserves exact primitive subtypes, string/vector `maxCount` and `nullable`, array
      `count`, handle/endpoint `(objType, rights, nullable)`, struct/table/union `inlineSize`,
      `isResource`, `strict`/`flexible`, `nullable`, field/variant names, offsets, and
      ordinals, strict enum members / bits masks, and recursive `.ref` targets. -/
  inductive IrTypeMatchesFidlType (lib : IrLibrary) :
      List String → IrType → FidlType → Prop where
    | primitive {vis : List String} {sub : String} {sh : IrTypeShapeV2} {p : FidlPrimType} :
        primOfSubtype? sub = some p →
        IrTypeMatchesFidlType lib vis (.primitive sub sh) (.prim p)
    | string {vis : List String} (maxCount : Option Nat) (nullable : Bool) (sh : IrTypeShapeV2) :
        IrTypeMatchesFidlType lib vis (.string maxCount nullable sh) (.string maxCount nullable)
    | vector {vis : List String} {irElem : IrType} {elem : FidlType}
        (maxCount : Option Nat) (nullable : Bool) (sh : IrTypeShapeV2) :
        IrTypeMatchesFidlType lib vis irElem elem →
        IrTypeMatchesFidlType lib vis (.vector irElem maxCount nullable sh)
          (.vector elem maxCount nullable)
    | array {vis : List String} {irElem : IrType} {elem : FidlType}
        {count : Nat} (sh : IrTypeShapeV2) :
        0 < count →
        IrTypeMatchesFidlType lib vis irElem elem →
        IrTypeMatchesFidlType lib vis (.array irElem count sh) (.array elem count)
    | handle {vis : List String} (sub : String) {objType rights : Nat} (nullable : Bool)
        (sh : IrTypeShapeV2) :
        objType < 2 ^ 32 →
        rights < 2 ^ 32 →
        IrTypeMatchesFidlType lib vis (.handle sub objType rights nullable sh)
          (.handle { objType := BitVec.ofNat 32 objType
                     rights := BitVec.ofNat 32 rights
                     nullable := nullable })
    | endpoint {vis : List String} {role proto : String} (nullable : Bool) (sh : IrTypeShapeV2) :
        (role = "client" ∨ role = "server") →
        lib.endpointTransport proto = "Channel" →
        IrTypeMatchesFidlType lib vis (.endpoint role proto nullable sh)
          (.handle { objType := ZX_OBJ_TYPE_CHANNEL
                     rights := ZX_DEFAULT_CHANNEL_RIGHTS
                     nullable := nullable })
    | frameworkError {vis : List String} (sh : IrTypeShapeV2) :
        IrTypeMatchesFidlType lib vis (.internal "framework_error" sh)
          (.strictEnum .int32 [frameworkErrUnknownMethod.toNat])
    | structRef {vis : List String} {name : String} (nullable : Bool) (sh : IrTypeShapeV2)
        {s : IrStruct} :
        lib.lookup name = some (.struct s) →
        name ∈ vis →
        IrTypeMatchesFidlType lib vis (.identifier name nullable sh)
          (if nullable then .box (.ref name s.shape.inlineSize 8)
           else .ref name s.shape.inlineSize 8)
    | structVal {vis : List String} {name : String} (nullable : Bool) (sh : IrTypeShapeV2)
        {s : IrStruct} {fields : List FidlField} :
        lib.lookup name = some (.struct s) →
        name ∉ vis →
        IrStructMembersMatch lib (name :: vis) s.members fields →
        IrTypeMatchesFidlType lib vis (.identifier name nullable sh)
          (if nullable then .box (.struct s.shape.inlineSize fields s.resource)
           else .struct s.shape.inlineSize fields s.resource)
    | tableRef {vis : List String} {name : String} (sh : IrTypeShapeV2) {tb : IrTable} :
        lib.lookup name = some (.table tb) →
        name ∈ vis →
        IrTypeMatchesFidlType lib vis (.identifier name false sh) (.ref name 16 8)
    | tableVal {vis : List String} {name : String} (sh : IrTypeShapeV2)
        {tb : IrTable} {fields : List FidlTableField} :
        lib.lookup name = some (.table tb) →
        name ∉ vis →
        IrTableMembersMatch lib (name :: vis) tb.members fields →
        IrTypeMatchesFidlType lib vis (.identifier name false sh) (.table fields tb.resource)
    | unionRef {vis : List String} {name : String} (nullable : Bool) (sh : IrTypeShapeV2)
        {u : IrUnion} :
        lib.lookup name = some (.union u) →
        name ∈ vis →
        IrTypeMatchesFidlType lib vis (.identifier name nullable sh)
          (.ref (if nullable then name ++ ":optional" else name) 16 8)
    | unionVal {vis : List String} {name : String} (nullable : Bool) (sh : IrTypeShapeV2)
        {u : IrUnion} {variants : List FidlUnionVariant} :
        lib.lookup name = some (.union u) →
        name ∉ vis →
        IrUnionMembersMatch lib (name :: vis) u.members variants →
        IrTypeMatchesFidlType lib vis (.identifier name nullable sh)
          (.union variants (!u.strict) nullable u.resource)
    | enumVal {vis : List String} {name : String} (sh : IrTypeShapeV2)
        {en : IrEnum} {p : FidlPrimType} {ms : List Nat} :
        lib.lookup name = some (.enum en) →
        primOfSubtype? en.subtype = some p →
        (isUnsignedIntPrim p = true ∨ isSignedIntPrim p = true) →
        (∀ m ∈ en.members, ∃ z raw, IrIntLiteralDenotes m.value z ∧
          EnumRawMatchesPrimInt p z raw ∧ raw ∈ ms) →
        (∀ raw ∈ ms, ∃ m ∈ en.members, ∃ z, IrIntLiteralDenotes m.value z ∧
          EnumRawMatchesPrimInt p z raw) →
        ms.Nodup →
        IrTypeMatchesFidlType lib vis (.identifier name false sh)
          (if en.strict then .strictEnum p ms else .prim p)
    | bitsVal {vis : List String} {name : String} (sh : IrTypeShapeV2)
        {b : IrBits} {p : FidlPrimType} :
        lib.lookup name = some (.bits b) →
        primOfSubtype? b.subtype = some p →
        isUnsignedIntPrim p = true →
        b.mask < 2 ^ (8 * p.inlineSize) →
        IrTypeMatchesFidlType lib vis (.identifier name false sh)
          (if b.strict then .strictBits p b.mask else .prim p)
    | protocolVal {vis : List String} {name : String} (nullable : Bool) (sh : IrTypeShapeV2)
        {p : IrProtocol} :
        lib.lookup name = some (.protocol p) →
        IrTypeMatchesFidlType lib vis (.identifier name nullable sh)
          (.handle { objType := ZX_OBJ_TYPE_CHANNEL
                     rights := ZX_DEFAULT_CHANNEL_RIGHTS
                     nullable := nullable })

  /-- Pointwise correspondence between `IrStructMember`s and lowered `FidlField`s. -/
  inductive IrStructMembersMatch (lib : IrLibrary) :
      List String → List IrStructMember → List FidlField → Prop where
    | nil {vis : List String} : IrStructMembersMatch lib vis [] []
    | cons {vis : List String} {m : IrStructMember} {ms : List IrStructMember}
        {ty : FidlType} {fs : List FidlField} :
        IrTypeMatchesFidlType lib vis m.type ty →
        IrStructMembersMatch lib vis ms fs →
        IrStructMembersMatch lib vis (m :: ms)
          ({ name := m.name, ty := ty, offset := m.fieldShape.offset } :: fs)

  /-- Pointwise correspondence between `IrTableMember`s and lowered `FidlTableField`s. -/
  inductive IrTableMembersMatch (lib : IrLibrary) :
      List String → List IrTableMember → List FidlTableField → Prop where
    | nil {vis : List String} : IrTableMembersMatch lib vis [] []
    | cons {vis : List String} {m : IrTableMember} {ms : List IrTableMember}
        {ty : FidlType} {fs : List FidlTableField} :
        IrTypeMatchesFidlType lib vis m.type ty →
        IrTableMembersMatch lib vis ms fs →
        IrTableMembersMatch lib vis (m :: ms)
          ({ ordinal := m.ordinal, name := m.name, ty := ty } :: fs)

  /-- Pointwise correspondence between `IrUnionMember`s and lowered `FidlUnionVariant`s. -/
  inductive IrUnionMembersMatch (lib : IrLibrary) :
      List String → List IrUnionMember → List FidlUnionVariant → Prop where
    | nil {vis : List String} : IrUnionMembersMatch lib vis [] []
    | cons {vis : List String} {m : IrUnionMember} {ms : List IrUnionMember}
        {ty : FidlType} {vs : List FidlUnionVariant} :
        0 < m.ordinal →
        m.ordinal < 2 ^ 64 →
        IrTypeMatchesFidlType lib vis m.type ty →
        IrUnionMembersMatch lib vis ms vs →
        IrUnionMembersMatch lib vis (m :: ms)
          ({ ordinal := BitVec.ofNat 64 m.ordinal, name := m.name, ty := ty } :: vs)
end

/-- Optional method payload correspondence (`none` <-> `none`, `some irTy` <-> `some ty`). -/
inductive IrPayloadMatches (lib : IrLibrary) :
    Option IrType → Option FidlType → Prop where
  | none : IrPayloadMatches lib none none
  | some {irTy : IrType} {ty : FidlType} :
      IrTypeMatchesFidlType lib [] irTy ty →
      IrPayloadMatches lib (some irTy) (some ty)

/-- Exact correspondence between an `IrMethod` and its lowered `FidlMethod`. -/
def IrMethodMatchesFidlMethod (lib : IrLibrary) (m : IrMethod) (fm : FidlMethod) : Prop :=
  fm.name = m.name ∧
  0 < m.ordinal ∧
  m.ordinal < 2 ^ 64 ∧
  fm.ordinal = BitVec.ofNat 64 m.ordinal ∧
  fm.strict = m.strict ∧
  fm.hasRequest = m.hasRequest ∧
  fm.hasResponse = m.hasResponse ∧
  IrPayloadMatches lib m.requestPayload fm.requestType ∧
  IrPayloadMatches lib m.responsePayload fm.responseType

/-- Exact correspondence between an `IrProtocol` and its lowered `FidlProtocol`. -/
def IrProtocolMatchesFidlProtocol (lib : IrLibrary) (p : IrProtocol) (fp : FidlProtocol) : Prop :=
  fp.name = p.name ∧
  p.protocolTransport = "Channel" ∧
  lowerOpenness p.openness = .ok fp.openness ∧
  fp.methods.length = p.methods.length ∧
  ∀ pair ∈ p.methods.zip fp.methods, IrMethodMatchesFidlMethod lib pair.1 pair.2

/-- Exact library-wide correspondence between `lib : IrLibrary` and `(protos, types)`
    returned by `lowerIrToSchema lib`. -/
structure IrLibraryMatchesSchema (lib : IrLibrary)
    (protos : List FidlProtocol) (types : List (String × FidlType)) : Prop where
  protocolsLength : protos.length = lib.protocols.length
  protocolsMatch :
    ∀ pair ∈ lib.protocols.zip protos, IrProtocolMatchesFidlProtocol lib pair.1 pair.2
  namedTypeNames :
    types.map (·.1) =
      lib.structs.map (·.name) ++ lib.tables.map (·.name) ++ lib.unions.map (·.name)
  namedTypesMatch :
    ∀ nt ∈ types, IrTypeMatchesFidlType lib [] (.identifier nt.1 false default) nt.2

private theorem lowerStructMembers_matches
    (lib : IrLibrary) (fuel : Nat) (vis inlineStructs : List String) (sName : String)
    (ihStep : ∀ irTy ty,
      lowerTypeAux lib vis inlineStructs fuel irTy = .ok ty →
      IrTypeMatchesFidlType lib vis irTy ty) :
    ∀ (ms : List IrStructMember) (fs : List FidlField),
      mapE (fun m =>
        match lowerTypeAux lib vis inlineStructs fuel m.type with
        | .ok ty => .ok { name := m.name, ty := ty, offset := m.fieldShape.offset : FidlField }
        | .error e => .error s!"{sName}.{m.name}: {e}") ms = .ok fs →
      IrStructMembersMatch lib vis ms fs
  | [], fs, h => by cases h; exact .nil
  | m :: ms, fs, h => by
    unfold mapE at h
    cases hl : lowerTypeAux lib vis inlineStructs fuel m.type with
    | error _ => simp [hl] at h
    | ok ty =>
      simp only [hl] at h
      cases hrest : mapE (fun m =>
          match lowerTypeAux lib vis inlineStructs fuel m.type with
          | .ok ty => .ok { name := m.name, ty := ty, offset := m.fieldShape.offset : FidlField }
          | .error e => .error s!"{sName}.{m.name}: {e}") ms with
      | error _ => simp [hrest] at h
      | ok fs' =>
        simp only [hrest, Except.ok.injEq] at h
        subst h
        exact .cons (ihStep m.type ty hl)
          (lowerStructMembers_matches lib fuel vis inlineStructs sName ihStep ms fs' hrest)

private theorem lowerTableMembers_matches
    (lib : IrLibrary) (fuel : Nat) (vis inlineStructs : List String) (tName : String)
    (ihStep : ∀ irTy ty,
      lowerTypeAux lib vis inlineStructs fuel irTy = .ok ty →
      IrTypeMatchesFidlType lib vis irTy ty) :
    ∀ (ms : List IrTableMember) (fs : List FidlTableField),
      mapE (fun m =>
        match lowerTypeAux lib vis inlineStructs fuel m.type with
        | .ok ty => .ok { ordinal := m.ordinal, name := m.name, ty := ty : FidlTableField }
        | .error e => .error s!"{tName}.{m.name}: {e}") ms = .ok fs →
      IrTableMembersMatch lib vis ms fs
  | [], fs, h => by cases h; exact .nil
  | m :: ms, fs, h => by
    unfold mapE at h
    cases hl : lowerTypeAux lib vis inlineStructs fuel m.type with
    | error _ => simp [hl] at h
    | ok ty =>
      simp only [hl] at h
      cases hrest : mapE (fun m =>
          match lowerTypeAux lib vis inlineStructs fuel m.type with
          | .ok ty => .ok { ordinal := m.ordinal, name := m.name, ty := ty : FidlTableField }
          | .error e => .error s!"{tName}.{m.name}: {e}") ms with
      | error _ => simp [hrest] at h
      | ok fs' =>
        simp only [hrest, Except.ok.injEq] at h
        subst h
        exact .cons (ihStep m.type ty hl)
          (lowerTableMembers_matches lib fuel vis inlineStructs tName ihStep ms fs' hrest)

private theorem lowerUnionMembers_matches
    (lib : IrLibrary) (fuel : Nat) (vis inlineStructs : List String) (uName : String)
    (ihStep : ∀ irTy ty,
      lowerTypeAux lib vis inlineStructs fuel irTy = .ok ty →
      IrTypeMatchesFidlType lib vis irTy ty) :
    ∀ (ms : List IrUnionMember) (vs : List FidlUnionVariant),
      mapE (fun m =>
        if m.ordinal == 0 || m.ordinal ≥ 2 ^ 64 then
          .error s!"{uName}.{m.name}: union ordinal {m.ordinal} is not a non-zero 64-bit value"
        else
          match lowerTypeAux lib vis inlineStructs fuel m.type with
          | .ok ty =>
            .ok { ordinal := BitVec.ofNat 64 m.ordinal, name := m.name, ty := ty : FidlUnionVariant }
          | .error e => .error s!"{uName}.{m.name}: {e}") ms = .ok vs →
      IrUnionMembersMatch lib vis ms vs
  | [], vs, h => by cases h; exact .nil
  | m :: ms, vs, h => by
    unfold mapE at h
    cases hord : (m.ordinal == 0 || decide (m.ordinal ≥ 2 ^ 64))
    · simp only [hord, Bool.false_eq_true, ↓reduceIte] at h
      simp only [Bool.or_eq_false_iff, beq_eq_false_iff_ne, decide_eq_false_iff_not,
        Nat.not_le] at hord
      cases hl : lowerTypeAux lib vis inlineStructs fuel m.type with
      | error _ => rw [hl] at h; cases h
      | ok ty =>
        rw [hl] at h
        cases hrest : mapE (fun m =>
            if m.ordinal == 0 || m.ordinal ≥ 2 ^ 64 then
              .error s!"{uName}.{m.name}: union ordinal {m.ordinal} is not a non-zero 64-bit value"
            else
              match lowerTypeAux lib vis inlineStructs fuel m.type with
              | .ok ty =>
                .ok { ordinal := BitVec.ofNat 64 m.ordinal, name := m.name, ty := ty : FidlUnionVariant }
              | .error e => .error s!"{uName}.{m.name}: {e}") ms with
        | error _ => rw [hrest] at h; cases h
        | ok vs' =>
          rw [hrest] at h
          injection h with hvEq
          subst hvEq
          exact .cons (by omega) hord.2 (ihStep m.type ty hl)
            (lowerUnionMembers_matches lib fuel vis inlineStructs uName ihStep ms vs' hrest)
    · rw [hord] at h
      cases h

/-- Every `FidlType` produced by `lowerTypeAux` satisfies exact structural correspondence
    `IrTypeMatchesFidlType` with the input `IrType`. -/
theorem lowerTypeAux_matches_ir (lib : IrLibrary) :
    ∀ (fuel : Nat) (vis inlineStructs : List String) (irTy : IrType) (ty : FidlType),
      lowerTypeAux lib vis inlineStructs fuel irTy = .ok ty →
      IrTypeMatchesFidlType lib vis irTy ty
  | 0, _, _, _, _, h => by simp [lowerTypeAux] at h
  | fuel + 1, vis, inlineStructs, irTy, ty, h => by
    cases irTy with
    | primitive sub _ =>
      simp only [lowerTypeAux] at h
      cases hlp : lowerPrim sub with
      | error _ => simp [hlp] at h
      | ok p =>
        simp only [hlp, Except.ok.injEq] at h
        subst h
        exact .primitive (primOfSubtype?_of_lowerPrim hlp)
    | string maxCount nullable sh =>
      simp only [lowerTypeAux, Except.ok.injEq] at h
      subst h
      exact .string maxCount nullable sh
    | vector elem maxCount nullable sh =>
      simp only [lowerTypeAux] at h
      cases he : lowerTypeAux lib vis [] fuel elem with
      | error _ => simp [he] at h
      | ok ety =>
        simp only [he, Except.ok.injEq] at h
        subst h
        exact .vector maxCount nullable sh (lowerTypeAux_matches_ir lib fuel vis [] elem ety he)
    | array elem count sh =>
      simp only [lowerTypeAux] at h
      split at h
      · cases h
      · rename_i hcnt
        have hpos : 0 < count := by simp only [beq_iff_eq] at hcnt; omega
        cases he : lowerTypeAux lib vis inlineStructs fuel elem with
        | error _ => simp [he] at h
        | ok ety =>
          simp only [he, Except.ok.injEq] at h
          subst h
          exact .array sh hpos (lowerTypeAux_matches_ir lib fuel vis inlineStructs elem ety he)
    | handle sub objType rights nullable sh =>
      simp only [lowerTypeAux] at h
      split at h
      · cases h
      · rename_i hrange
        simp only [Bool.or_eq_true, decide_eq_true_eq, not_or, Nat.not_le] at hrange
        injection h with hty
        subst hty
        exact .handle sub nullable sh hrange.1 hrange.2
    | endpoint role proto nullable sh =>
      simp only [lowerTypeAux] at h
      split at h
      · cases h
      · rename_i hrole
        split at h
        · cases h
        · rename_i htr
          simp only [Bool.and_eq_true, bne_iff_ne, ne_eq, Decidable.not_not] at hrole htr
          have hroleOr : role = "client" ∨ role = "server" := by
            by_cases hc : role = "client"
            · exact Or.inl hc
            · exact Or.inr (Decidable.byContradiction fun hs => hrole ⟨hc, hs⟩)
          injection h with hty
          subst hty
          exact .endpoint nullable sh hroleOr htr
    | internal sub sh =>
      simp only [lowerTypeAux] at h
      split at h
      · rename_i hfe
        simp only [beq_iff_eq] at hfe
        subst hfe
        injection h with hty
        subst hty
        exact .frameworkError sh
      · cases h
    | identifier name nullable sh =>
      simp only [lowerTypeAux] at h
      cases hlk : lib.lookup name with
      | none => simp [hlk] at h
      | some decl =>
        simp only [hlk] at h
        cases decl with
        | struct s =>
          simp only at h
          cases hvis : vis.contains name with
          | true =>
            simp only [hvis, ↓reduceIte] at h
            split at h
            · cases h
            · injection h with hty
              subst hty
              exact .structRef nullable sh hlk (List.contains_iff_mem.mp hvis)
          | false =>
            simp only [hvis, Bool.false_eq_true, ↓reduceIte] at h
            have hnotMem : name ∉ vis := by
              intro hm; rw [List.contains_iff_mem.mpr hm] at hvis; cases hvis
            split at h
            · cases h
            · split at h
              · rename_i fs hfs
                cases h
                have hmems := lowerStructMembers_matches lib fuel (name :: vis)
                  (if nullable then [name] else name :: inlineStructs) name
                  (fun irTy' ty' hl' =>
                    lowerTypeAux_matches_ir lib fuel (name :: vis)
                      (if nullable then [name] else name :: inlineStructs) irTy' ty' hl')
                  s.members fs hfs
                exact .structVal nullable sh hlk hnotMem hmems
              · cases h
        | table tb =>
          simp only at h
          cases nullable with
          | true => cases h
          | false =>
            simp only [Bool.false_eq_true, ↓reduceIte] at h
            cases hvis : vis.contains name with
            | true =>
              simp only [hvis, ↓reduceIte] at h
              injection h with hty
              subst hty
              exact .tableRef sh hlk (List.contains_iff_mem.mp hvis)
            | false =>
              simp only [hvis, Bool.false_eq_true, ↓reduceIte] at h
              have hnotMem : name ∉ vis := by
                intro hm; rw [List.contains_iff_mem.mpr hm] at hvis; cases hvis
              split at h
              · cases h
              · split at h
                · rename_i fs hfs
                  cases h
                  have hmems := lowerTableMembers_matches lib fuel (name :: vis) [] name
                    (fun irTy' ty' hl' =>
                      lowerTypeAux_matches_ir lib fuel (name :: vis) [] irTy' ty' hl')
                    tb.members fs hfs
                  exact .tableVal sh hlk hnotMem hmems
                · cases h
        | union u =>
          simp only at h
          cases hvis : vis.contains name with
          | true =>
            simp only [hvis, ↓reduceIte] at h
            injection h with hty
            subst hty
            exact .unionRef nullable sh hlk (List.contains_iff_mem.mp hvis)
          | false =>
            simp only [hvis, Bool.false_eq_true, ↓reduceIte] at h
            have hnotMem : name ∉ vis := by
              intro hm; rw [List.contains_iff_mem.mpr hm] at hvis; cases hvis
            split at h
            · cases h
            · split at h
              · rename_i vs hvs
                cases h
                have hmems := lowerUnionMembers_matches lib fuel (name :: vis) [] name
                  (fun irTy' ty' hl' =>
                    lowerTypeAux_matches_ir lib fuel (name :: vis) [] irTy' ty' hl')
                  u.members vs hvs
                exact .unionVal nullable sh hlk hnotMem hmems
              · cases h
        | enum en =>
          simp only at h
          cases nullable with
          | true => cases h
          | false =>
            simp only [Bool.false_eq_true, ↓reduceIte] at h
            cases hlp : lowerPrim en.subtype with
            | error _ => simp [hlp] at h
            | ok p =>
              simp only [hlp] at h
              cases hem : enumMemberRawVals p en.members with
              | error _ => simp [hem] at h
              | ok ms =>
                simp only [hem, Except.ok.injEq] at h
                subst h
                obtain ⟨hpInt, hTo, hFrom, hNd⟩ := enumMemberRawVals_sound hem
                exact .enumVal sh hlk (primOfSubtype?_of_lowerPrim hlp) hpInt hTo hFrom hNd
        | bits b =>
          simp only at h
          cases nullable with
          | true => cases h
          | false =>
            simp only [Bool.false_eq_true, ↓reduceIte] at h
            cases hlp : lowerPrim b.subtype with
            | error _ => simp [hlp] at h
            | ok p =>
              simp only [hlp] at h
              cases hvb : validateBitsMembers p b.mask b.members with
              | error _ => simp [hvb] at h
              | ok _ =>
                simp only [hvb, Except.ok.injEq] at h
                subst h
                obtain ⟨hu, hmask⟩ := validateBitsMembers_valid hvb
                exact .bitsVal sh hlk (primOfSubtype?_of_lowerPrim hlp) hu hmask
        | protocol p =>
          cases hp1 : (p.protocolTransport != "Channel") with
          | true =>
            simp only [hp1, ↓reduceIte] at h
            cases h
          | false =>
            simp only [hp1, Bool.false_eq_true, ↓reduceIte] at h
            cases hp2 : (lib.endpointTransport name != "Channel") with
            | true =>
              simp only [hp2, ↓reduceIte] at h
              cases h
            | false =>
              simp only [hp2, Bool.false_eq_true, ↓reduceIte] at h
              injection h with hty
              subst hty
              exact .protocolVal nullable sh hlk

/-- Every `FidlType` produced by `lowerType` satisfies exact structural correspondence
    `IrTypeMatchesFidlType lib []` with the input `IrType`. -/
theorem lowerType_matches_ir {lib : IrLibrary} {fuel : Nat} {irTy : IrType} {ty : FidlType}
    (h : lowerType lib fuel irTy = .ok ty) :
    IrTypeMatchesFidlType lib [] irTy ty :=
  lowerTypeAux_matches_ir lib fuel [] [] irTy ty h

/-- Inversion on `IrTypeMatchesFidlType` for primitives: `.primitive sub sh` matches
    only `.prim p` where `primOfSubtype? sub = some p`. -/
theorem irTypeMatches_primitive_inv {lib : IrLibrary} {vis : List String}
    {sub : String} {sh : IrTypeShapeV2} {ty : FidlType}
    (hm : IrTypeMatchesFidlType lib vis (.primitive sub sh) ty) :
    ∃ p, primOfSubtype? sub = some p ∧ ty = .prim p := by
  generalize hIr : IrType.primitive sub sh = irT at hm
  cases hm with
  | primitive hp =>
    injection hIr with hSub _
    subst hSub
    exact ⟨_, hp, rfl⟩
  | string _ _ _ => cases hIr
  | vector _ _ _ _ => cases hIr
  | array _ _ _ => cases hIr
  | handle _ _ _ _ _ => cases hIr
  | endpoint _ _ _ _ => cases hIr
  | frameworkError _ => cases hIr
  | structRef _ _ _ _ => cases hIr
  | structVal _ _ _ _ _ => cases hIr
  | tableRef _ _ _ => cases hIr
  | tableVal _ _ _ _ => cases hIr
  | unionRef _ _ _ _ => cases hIr
  | unionVal _ _ _ _ _ => cases hIr
  | enumVal _ _ _ _ _ _ _ => cases hIr
  | bitsVal _ _ _ _ _ => cases hIr
  | protocolVal _ _ _ => cases hIr

/-- Inversion on `IrTypeMatchesFidlType` for strings: `.string maxCount nullable sh`
    matches only `.string maxCount nullable` (preserving exact length bound and nullability). -/
theorem irTypeMatches_string_inv {lib : IrLibrary} {vis : List String}
    {maxCount : Option Nat} {nullable : Bool} {sh : IrTypeShapeV2} {ty : FidlType}
    (hm : IrTypeMatchesFidlType lib vis (.string maxCount nullable sh) ty) :
    ty = .string maxCount nullable := by
  generalize hIr : IrType.string maxCount nullable sh = irT at hm
  cases hm with
  | primitive _ => cases hIr
  | string _ _ _ =>
    injection hIr with hMax hNull _
    subst hMax; subst hNull
    rfl
  | vector _ _ _ _ => cases hIr
  | array _ _ _ => cases hIr
  | handle _ _ _ _ _ => cases hIr
  | endpoint _ _ _ _ => cases hIr
  | frameworkError _ => cases hIr
  | structRef _ _ _ _ => cases hIr
  | structVal _ _ _ _ _ => cases hIr
  | tableRef _ _ _ => cases hIr
  | tableVal _ _ _ _ => cases hIr
  | unionRef _ _ _ _ => cases hIr
  | unionVal _ _ _ _ _ => cases hIr
  | enumVal _ _ _ _ _ _ _ => cases hIr
  | bitsVal _ _ _ _ _ => cases hIr
  | protocolVal _ _ _ => cases hIr

/-- Inversion on `IrTypeMatchesFidlType` for top-level non-nullable struct identifiers:
    preserves exact `s.resource` (`isResource`), `s.shape.inlineSize`, and field correspondence. -/
theorem irTypeMatches_struct_inv {lib : IrLibrary} {name : String} {sh : IrTypeShapeV2}
    {s : IrStruct} {sz : Nat} {fs : List FidlField} {res : Bool}
    (hlk : lib.lookup name = some (.struct s))
    (hm : IrTypeMatchesFidlType lib [] (.identifier name false sh) (.struct sz fs res)) :
    res = s.resource ∧ sz = s.shape.inlineSize ∧ IrStructMembersMatch lib [name] s.members fs := by
  generalize hIr : IrType.identifier name false sh = irT at hm
  generalize hTy : FidlType.struct sz fs res = fTy at hm
  cases hm with
  | primitive _ => cases hIr
  | string _ _ _ => cases hIr
  | vector _ _ _ _ => cases hIr
  | array _ _ _ => cases hIr
  | handle _ _ _ _ _ => cases hIr
  | endpoint _ _ _ _ => cases hIr
  | frameworkError _ => cases hIr
  | structRef _ _ _ hmem => cases hmem
  | structVal _ _ hlk' _ hmems =>
    injection hIr with hName hNull _
    subst hName; subst hNull
    simp only [Bool.false_eq_true, ↓reduceIte] at hTy
    rw [hlk] at hlk'
    injection hlk' with hdEq
    injection hdEq with hsEq
    subst hsEq
    injection hTy with hsz hfs hres
    subst hsz; subst hfs; subst hres
    exact ⟨rfl, rfl, hmems⟩
  | tableRef _ _ hmem => cases hmem
  | tableVal _ _ _ _ => cases hTy
  | unionRef _ _ _ hmem => cases hmem
  | unionVal _ _ _ _ _ => cases hTy
  | enumVal _ _ _ _ _ _ _ => split at hTy <;> cases hTy
  | bitsVal _ _ _ _ _ => split at hTy <;> cases hTy
  | protocolVal _ _ _ => cases hTy

private theorem lowerPayload_matches_ir {lib : IrLibrary} {pay : Option IrType}
    {res : Option FidlType} (h : lowerPayload lib pay = .ok res) :
    IrPayloadMatches lib pay res := by
  cases pay with
  | none =>
    cases h
    exact .none
  | some irTy =>
    simp only [lowerPayload] at h
    cases hl : lowerType lib lowerFuel irTy with
    | error _ => simp [hl] at h
    | ok ty =>
      simp only [hl, Except.ok.injEq] at h
      subst h
      exact .some (lowerType_matches_ir hl)

private theorem mapE_zip_forall {α β : Type} {f : α → Except String β}
    {P : α → β → Prop} (hf : ∀ a b, f a = .ok b → P a b) :
    ∀ {xs : List α} {ys : List β},
      mapE f xs = .ok ys →
      ys.length = xs.length ∧ ∀ pair ∈ xs.zip ys, P pair.1 pair.2
  | [], _, h => by
    cases h
    exact ⟨rfl, fun _ hp => nomatch hp⟩
  | x :: xs, _, h => by
    unfold mapE at h
    cases hx : f x with
    | error _ => simp [hx] at h
    | ok y =>
      cases hxs : mapE f xs with
      | error _ => simp [hx, hxs] at h
      | ok ys' =>
        simp only [hx, hxs, Except.ok.injEq] at h
        subst h
        obtain ⟨hlen, hrest⟩ := mapE_zip_forall hf hxs
        refine ⟨by simp [hlen], ?_⟩
        intro pair hp
        simp only [List.zip_cons_cons, List.mem_cons] at hp
        rcases hp with rfl | htail
        · exact hf x y hx
        · exact hrest pair htail

/-- Top-level `lowerType` on a named declaration never emits a bare `.ref` root
    (guaranteeing concrete 1-hop targets in `FidlTypeEnv`). -/
theorem lowerType_ident_not_ref {lib : IrLibrary} {name : String} {nullable : Bool}
    {sh : IrTypeShapeV2} {ty : FidlType}
    (h : lowerType lib lowerFuel (.identifier name nullable sh) = .ok ty) :
    ∀ rName rSz rAlign, ty ≠ .ref rName rSz rAlign := by
  change lowerTypeAux lib [] [] (63 + 1) (.identifier name nullable sh) = .ok ty at h
  rw [lowerTypeAux] at h
  cases hlk : lib.lookup name with
  | none => simp [hlk] at h
  | some decl =>
    rw [hlk] at h
    cases decl with
    | struct _ =>
      simp only [List.contains_nil, Bool.false_eq_true, ↓reduceIte] at h
      split at h
      · cases h
      · split at h
        · injection h with hty; subst hty
          cases nullable <;> intro _ _ _ hc <;> cases hc
        · cases h
    | table _ =>
      cases nullable with
      | true => cases h
      | false =>
        simp only [List.contains_nil, Bool.false_eq_true, ↓reduceIte] at h
        split at h
        · cases h
        · split at h
          · injection h with hty; subst hty; intro _ _ _ hc; cases hc
          · cases h
    | union _ =>
      simp only [List.contains_nil, Bool.false_eq_true, ↓reduceIte] at h
      split at h
      · cases h
      · split at h
        · injection h with hty; subst hty; intro _ _ _ hc; cases hc
        · cases h
    | enum en =>
      cases nullable with
      | true => cases h
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at h
        cases hlp : lowerPrim en.subtype with
        | error _ => simp [hlp] at h
        | ok p =>
          simp only [hlp] at h
          cases hem : enumMemberRawVals p en.members with
          | error _ => simp [hem] at h
          | ok _ =>
            simp only [hem, Except.ok.injEq] at h
            subst h
            cases en.strict <;> intro _ _ _ hc <;> cases hc
    | bits b =>
      cases nullable with
      | true => cases h
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at h
        cases hlp : lowerPrim b.subtype with
        | error _ => simp [hlp] at h
        | ok p =>
          simp only [hlp] at h
          cases hvb : validateBitsMembers p b.mask b.members with
          | error _ => simp [hvb] at h
          | ok _ =>
            simp only [hvb, Except.ok.injEq] at h
            subst h
            cases b.strict <;> intro _ _ _ hc <;> cases hc
    | protocol p =>
      cases hp1 : (p.protocolTransport != "Channel") with
      | true =>
        simp only [hp1, ↓reduceIte] at h
        cases h
      | false =>
        simp only [hp1, Bool.false_eq_true, ↓reduceIte] at h
        cases hp2 : (lib.endpointTransport name != "Channel") with
        | true =>
          simp only [hp2, ↓reduceIte] at h
          cases h
        | false =>
          simp only [hp2, Bool.false_eq_true, ↓reduceIte] at h
          injection h with hty; subst hty; intro _ _ _ hc; cases hc

/-- Every `FidlMethod` produced by `lowerMethod` matches its `IrMethod` descriptor. -/
theorem lowerMethod_matches_ir {lib : IrLibrary} {m : IrMethod} {fm : FidlMethod}
    (h : lowerMethod lib m = .ok fm) :
    IrMethodMatchesFidlMethod lib m fm := by
  obtain ⟨hname, hstrict, hhasReq, hhasResp, hord, _, _, _⟩ := lowerMethod_props h
  unfold lowerMethod at h
  split at h
  · cases h
  · rename_i hordBnd
    simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq, not_or, Nat.not_le] at hordBnd
    have hpos : 0 < m.ordinal := by omega
    refine ⟨hname, hpos, hordBnd.2, hord, hstrict, hhasReq, hhasResp, ?_⟩
    cases hreq : m.hasRequest <;> cases hresp : m.hasResponse <;>
      simp only [hreq, hresp] at h
    · cases h
    · cases hrp : m.requestPayload with
      | some _ => simp only [hrp] at h; cases h
      | none =>
        simp only [hrp] at h
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp only [hr] at h; cases h
        | ok resp =>
          simp only [hr, Except.ok.injEq] at h
          subst h
          exact ⟨.none, lowerPayload_matches_ir hr⟩
    · cases hsp : m.responsePayload with
      | some _ => simp only [hsp] at h; cases h
      | none =>
        simp only [hsp] at h
        cases hq : lowerPayload lib m.requestPayload with
        | error _ => simp only [hq] at h; cases h
        | ok req =>
          simp only [hq, Except.ok.injEq] at h
          subst h
          exact ⟨lowerPayload_matches_ir hq, .none⟩
    · cases hq : lowerPayload lib m.requestPayload with
      | error _ => simp only [hq] at h; cases h
      | ok req =>
        cases hr : lowerPayload lib m.responsePayload with
        | error _ => simp only [hq, hr] at h; cases h
        | ok resp =>
          simp only [hq, hr, Except.ok.injEq] at h
          subst h
          exact ⟨lowerPayload_matches_ir hq, lowerPayload_matches_ir hr⟩

/-- Every `FidlProtocol` produced by `lowerProtocol` matches its `IrProtocol` declaration. -/
theorem lowerProtocol_matches_ir {lib : IrLibrary} {p : IrProtocol} {fp : FidlProtocol}
    (h : lowerProtocol lib p = .ok fp) :
    IrProtocolMatchesFidlProtocol lib p fp := by
  unfold lowerProtocol at h
  split at h
  · cases h
  · rename_i htr
    simp only [bne_iff_ne, ne_eq, Decidable.not_not] at htr
    split at h
    · cases h
    · split at h
      · cases h
      · cases hop : lowerOpenness p.openness with
        | error _ => simp [hop] at h
        | ok opn =>
          simp only [hop] at h
          cases hmm : mapE (lowerMethod lib) p.methods with
          | error _ => simp [hmm] at h
          | ok ms =>
            simp only [hmm, Except.ok.injEq] at h
            subst h
            obtain ⟨hlen, hzip⟩ := mapE_zip_forall (fun _ _ => lowerMethod_matches_ir) hmm
            exact ⟨rfl, htr, hop, hlen, hzip⟩

/-- Library-level IR correspondence: whenever `lowerIrToSchema lib = .ok (protos, types)`,
    every protocol, method, payload, and named struct/table/union in `(protos, types)`
    faithfully preserves the structure, bounds, ordinals, offsets, names, and flags of `lib`. -/
theorem lowerIrToSchema_matches_ir {lib : IrLibrary}
    {protos : List FidlProtocol} {types : List (String × FidlType)}
    (hl : lowerIrToSchema lib = .ok (protos, types)) :
    IrLibraryMatchesSchema lib protos types := by
  unfold lowerIrToSchema at hl
  cases hp : mapE (lowerProtocol lib) lib.protocols with
  | error _ => simp [hp] at hl
  | ok ps =>
    simp only [hp] at hl
    cases ht : lowerNamedTypes lib with
    | error _ => simp [ht] at hl
    | ok ts =>
      simp only [ht, Except.ok.injEq, Prod.mk.injEq] at hl
      rcases hl with ⟨rfl, rfl⟩
      obtain ⟨hplen, hpzip⟩ := mapE_zip_forall (fun _ _ => lowerProtocol_matches_ir) hp
      unfold lowerNamedTypes at ht
      have hnames : ts.map (·.1) =
          lib.structs.map (·.name) ++ lib.tables.map (·.name) ++ lib.unions.map (·.name) := by
        simpa using mapE_map_eq (g := id) (k := Prod.fst) (by
          intro n nt hn
          cases hlt : lowerType lib lowerFuel (.identifier n false default) with
          | error _ => simp [hlt] at hn
          | ok _ =>
            simp only [hlt, Except.ok.injEq] at hn
            subst hn
            rfl) ht
      refine ⟨hplen, hpzip, hnames, ?_⟩
      intro nt hnt
      obtain ⟨n, _, hn⟩ := mapE_mem_right ht nt hnt
      cases hlt : lowerType lib lowerFuel (.identifier n false default) with
      | error _ => simp [hlt] at hn
      | ok ty =>
        simp only [hlt, Except.ok.injEq] at hn
        subst hn
        exact lowerType_matches_ir hlt

/-! ### Layout & Schema Well-Formedness of `lowerIrToSchema` -/

/-- Whenever `validateIrLayouts lib = .ok ()` and `lowerIrToSchema lib = .ok (protos, types)`,
    every lowered named type `(name, ty) ∈ types` and every lowered method payload satisfies
    deep `FidlTypeWf`, valid alignment, positive alignment-divisible inline size, and
    struct/table/union member invariants. -/
theorem lowerIrToSchema_layouts_sound {lib : IrLibrary}
    {protos : List FidlProtocol} {types : List (String × FidlType)}
    (hv : validateIrLayouts lib = .ok ())
    (hl : lowerIrToSchema lib = .ok (protos, types)) :
    (∀ nt ∈ types,
      FidlTypeWf nt.2 ∧
      isValidAlignment (schemaAlignment nt.2) ∧
      0 < nt.2.inlineSize ∧
      schemaAlignment nt.2 ∣ nt.2.inlineSize ∧
      (∀ sz fs res, nt.2 = .struct sz fs res →
        StructFieldsWf sz 0 fs ∧ SchemaStructLayoutOk sz 0 fs ∧ ∀ f ∈ fs, StructFieldWf sz f) ∧
      (∀ fs res, nt.2 = .table fs res →
        StrictOrdinalsFrom 0 (fs.map (·.ordinal)) ∧ ∀ f ∈ fs, TableMemberWf f) ∧
      (∀ vs flex null res, nt.2 = .union vs flex null res →
        StrictOrdinalsFrom 0 (vs.map (·.ordinal.toNat)) ∧ ∀ v ∈ vs, UnionMemberWf v)) ∧
    (∀ fp ∈ protos, ∀ fm ∈ fp.methods,
      (∀ ty, fm.requestType = some ty → FidlTypeWf ty) ∧
      (∀ ty, fm.responseType = some ty → FidlTypeWf ty)) := by
  unfold lowerIrToSchema at hl
  cases hp : mapE (lowerProtocol lib) lib.protocols with
  | error _ => simp [hp] at hl
  | ok ps =>
    simp only [hp] at hl
    cases ht : lowerNamedTypes lib with
    | error _ => simp [ht] at hl
    | ok ts =>
      simp only [ht, Except.ok.injEq, Prod.mk.injEq] at hl
      rcases hl with ⟨rfl, rfl⟩
      constructor
      · intro nt hnt
        unfold lowerNamedTypes at ht
        obtain ⟨name, hnameMem, hlowName⟩ := mapE_mem_right ht nt hnt
        cases hlt : lowerType lib lowerFuel (.identifier name false default) with
        | error _ => simp [hlt] at hlowName
        | ok ty =>
          simp only [hlt, Except.ok.injEq] at hlowName
          subst hlowName
          have hwf : FidlTypeWf ty := by
            simp only [List.mem_append, List.mem_map] at hnameMem
            rcases hnameMem with (⟨s, hs, rfl⟩ | ⟨tb, htb, rfl⟩) | ⟨u, hu, rfl⟩
            · obtain ⟨_, _, _, _, _, _, _, hwf, _, _⟩ := validateIrLayouts_struct_sound hv hs hlt
              exact hwf
            · obtain ⟨_, _, _, _, _, _, _, _, _, _, hwf⟩ := validateIrLayouts_table_sound hv htb hlt
              exact hwf
            · obtain ⟨_, _, _, _, _, _, _, _, _, _, hwf⟩ := validateIrLayouts_union_sound hv hu hlt
              exact hwf
          have hsa := fidlTypeWf_size_align hwf
          refine ⟨hwf, hsa.1, hsa.2.1, hsa.2.2, ?_, ?_, ?_⟩
          · intro sz fs res heq
            subst heq
            obtain ⟨_, _, _, hswf, hlay, hfs⟩ := structWf_members hwf
            exact ⟨hswf, hlay, hfs⟩
          · intro fs res heq
            subst heq
            obtain ⟨hords, _, hfs⟩ := tableWf_members hwf
            exact ⟨hords, hfs⟩
          · intro vs flex null res heq
            subst heq
            obtain ⟨hords, _, hvs⟩ := unionWf_members hwf
            exact ⟨hords, hvs⟩
      · intro fp hfp fm hfm
        obtain ⟨p, hpin, hpl⟩ := mapE_mem_right hp fp hfp
        unfold lowerProtocol at hpl
        split at hpl
        · cases hpl
        · split at hpl
          · cases hpl
          · split at hpl
            · cases hpl
            · cases hop : lowerOpenness p.openness with
              | error _ => simp [hop] at hpl
              | ok _ =>
                simp only [hop] at hpl
                cases hmm : mapE (lowerMethod lib) p.methods with
                | error _ => simp [hmm] at hpl
                | ok ms =>
                  simp only [hmm, Except.ok.injEq] at hpl
                  subst hpl
                  obtain ⟨m, hmin, hml⟩ := mapE_mem_right hmm fm hfm
                  obtain ⟨hreq, hresp⟩ := validateIrLayouts_method_sound hv hpin hmin hml
                  constructor
                  · intro ty hty
                    obtain ⟨_, _, _, _, _, _, hwf⟩ := hreq ty hty
                    exact hwf
                  · intro ty hty
                    obtain ⟨_, _, _, _, _, _, hwf⟩ := hresp ty hty
                    exact hwf

/-- Helper: every non-zero method ordinal yields a `validateHeaderV2`-valid header. -/
theorem validateHeaderV2_of_ordinal_ne_zero (txid : BitVec 32) (strict : Bool)
    {ord : BitVec 64} (hnz : ord ≠ 0#64) :
    validateHeaderV2 {
      txid := txid
      dynamicFlags := if strict then dynamicFlagsStrict else dynamicFlagsFlexible
      ordinal := ord } = .ok () := by
  unfold validateHeaderV2
  have h3 : (ord == 0#64) = false := by
    cases h : (ord == 0#64) with
    | false => rfl
    | true => exact absurd (beq_iff_eq.mp h) hnz
  simp [magicNumberInitial, atRestFlags0UseV2, h3]

/-- Master end-to-end soundness theorem composing `validateIrLayouts`,
    `validateIrOrdinalsWith`, and `lowerIrToSchema` against `Sdk.Vx.Tcb.Fidl.Schema`:
    establishes `FidlLibraryWf`, `IrLibraryMatchesSchema`, and exact RFC-0029 SHA-256
    method ordinal agreement. -/
theorem lowerIrToSchema_end_to_end_sound {selectors : SelectorMap} {lib : IrLibrary}
    {protos : List FidlProtocol} {types : List (String × FidlType)}
    (hv : validateIrLayouts lib = .ok ())
    (ho : validateIrOrdinalsWith selectors lib = .ok ())
    (hl : lowerIrToSchema lib = .ok (protos, types)) :
    FidlLibraryWf protos types ∧
    IrLibraryMatchesSchema lib protos types ∧
    ∀ fp ∈ protos, ∀ fm ∈ fp.methods,
      fm.ordinal.toNat = (expectedMethodOrdinal selectors lib.name fp.name fm.name).toNat := by
  have hord := lowerIrToSchema_ordinals_sound_with ho hl
  obtain ⟨htypes, hpay⟩ := lowerIrToSchema_layouts_sound hv hl
  refine ⟨⟨?_, ?_⟩, lowerIrToSchema_matches_ir hl, ?_⟩
  · intro fp hfp
    obtain ⟨hnd, hfmOrd⟩ := hord fp hfp
    refine ⟨hnd, ?_⟩
    intro fm hfm
    obtain ⟨hfind, hnz, hlt, hneEpi, _⟩ := hfmOrd fm hfm
    obtain ⟨hreq, hresp⟩ := hpay fp hfp fm hfm
    obtain ⟨hdir, hnoReq, hnoResp⟩ := fidlMethod_kind_wf fm
    exact ⟨⟨hnz, hlt, hneEpi, hdir, hnoReq, hnoResp,
            fun txid => validateHeaderV2_of_ordinal_ne_zero txid fm.strict hnz,
            hreq, hresp⟩, hfind⟩
  · intro nt hnt
    obtain ⟨hwf, hal, hpos, hdvd, _, _, _⟩ := htypes nt hnt
    exact ⟨hwf, hal, hpos, hdvd⟩
  · intro fp hfp fm hfm
    exact ((hord fp hfp).2 fm hfm).2.2.2.2

/-- Master end-to-end soundness theorem for libraries using default RFC-0029 ordinals
    (`validateIrOrdinals` with no `@selector` overrides). -/
theorem lowerIrToSchema_end_to_end_sound_default {lib : IrLibrary}
    {protos : List FidlProtocol} {types : List (String × FidlType)}
    (hv : validateIrLayouts lib = .ok ())
    (ho : validateIrOrdinals lib = .ok ())
    (hl : lowerIrToSchema lib = .ok (protos, types)) :
    FidlLibraryWf protos types ∧
    IrLibraryMatchesSchema lib protos types ∧
    ∀ fp ∈ protos, ∀ fm ∈ fp.methods,
      let (pLib, pShort) := splitQualified lib.name fp.name
      fm.ordinal.toNat = (fidlMethodOrdinal pLib pShort fm.name).toNat := by
  obtain ⟨hlwf, hmatch, hsha⟩ := lowerIrToSchema_end_to_end_sound hv ho hl
  refine ⟨hlwf, hmatch, ?_⟩
  intro fp hfp fm hfm
  have h := hsha fp hfp fm hfm
  unfold expectedMethodOrdinal resolveMethodSelector findSelectorOverride at h
  unfold fidlMethodOrdinal
  exact h

/-! ### Concrete End-to-End Proofs on the 3 Real Fuchsia Protocol IRs -/

private local instance : DecidableEq (Except String Unit)
  | .ok (), .ok () => isTrue rfl
  | .error a, .error b =>
    if h : a = b then isTrue (by subst h; rfl)
    else isFalse (by intro h'; cases h'; exact h rfl)
  | .ok (), .error _ => isFalse (by intro h; cases h)
  | .error _, .ok () => isFalse (by intro h; cases h)

/-- `fidl.examples.routing.echo` (`echo.fidl.json`) passes first-principles layout
    validation, RFC-0029 SHA-256 ordinal validation, and schema lowering in Lean's kernel. -/
theorem echo_ir_validated :
    validateIrLayouts echoIr = .ok () ∧
    validateIrOrdinals echoIr = .ok () ∧
    (lowerIrToSchema echoIr).isOk = true := by
  decide +kernel

/-- `fuchsia.examples` (`fuchsia_examples.fidl.json`, covering structs, tables, unions,
    twoway, oneway, and event methods) passes layout validation, RFC-0029 SHA-256 ordinal
    validation, and schema lowering in Lean's kernel. -/
theorem fuchsia_examples_ir_validated :
    validateIrLayouts fuchsiaExamplesIr = .ok () ∧
    validateIrOrdinals fuchsiaExamplesIr = .ok () ∧
    (lowerIrToSchema fuchsiaExamplesIr).isOk = true := by
  decide +kernel

/-- `fuchsia.io` (`fuchsia_io.fidl.json`, covering bits, nested tables, channel handles,
    trailing struct padding, and `@selector("fuchsia.io/Directory.Open3")`) passes layout
    validation, RFC-0029 SHA-256 ordinal validation, and schema lowering in Lean's kernel. -/
theorem fuchsia_io_ir_validated :
    validateIrLayouts fuchsiaIoIr = .ok () ∧
    validateIrOrdinalsWith fuchsiaIoSelectors fuchsiaIoIr = .ok () ∧
    (lowerIrToSchema fuchsiaIoIr).isOk = true := by
  decide +kernel

/-- Helper turning `(lowerIrToSchema lib).isOk = true` into an existential lowered schema. -/
private theorem exists_of_isOk {α : Type} {e : Except String α} (h : e.isOk = true) :
    ∃ a, e = .ok a := by
  cases e with
  | error _ => simp [Except.isOk, Except.toBool] at h
  | ok a => exact ⟨a, rfl⟩

/-- Concrete end-to-end soundness of `fidl.examples.routing.echo` (`echo.fidl.json`):
    its lowered schema exists and satisfies `FidlLibraryWf`, `IrLibraryMatchesSchema`,
    and default RFC-0029 `fidlMethodOrdinal` agreement. -/
theorem echo_end_to_end_sound :
    ∃ protos types,
      lowerIrToSchema echoIr = .ok (protos, types) ∧
      FidlLibraryWf protos types ∧
      IrLibraryMatchesSchema echoIr protos types ∧
      ∀ fp ∈ protos, ∀ fm ∈ fp.methods,
        let (pLib, pShort) := splitQualified echoIr.name fp.name
        fm.ordinal.toNat = (fidlMethodOrdinal pLib pShort fm.name).toNat := by
  obtain ⟨hv, ho, hok⟩ := echo_ir_validated
  obtain ⟨⟨protos, types⟩, hl⟩ := exists_of_isOk hok
  obtain ⟨hlwf, hmatch, hsha⟩ := lowerIrToSchema_end_to_end_sound_default hv ho hl
  exact ⟨protos, types, hl, hlwf, hmatch, hsha⟩

/-- Concrete end-to-end soundness of `fuchsia.examples` (`fuchsia_examples.fidl.json`). -/
theorem fuchsia_examples_end_to_end_sound :
    ∃ protos types,
      lowerIrToSchema fuchsiaExamplesIr = .ok (protos, types) ∧
      FidlLibraryWf protos types ∧
      IrLibraryMatchesSchema fuchsiaExamplesIr protos types ∧
      ∀ fp ∈ protos, ∀ fm ∈ fp.methods,
        let (pLib, pShort) := splitQualified fuchsiaExamplesIr.name fp.name
        fm.ordinal.toNat = (fidlMethodOrdinal pLib pShort fm.name).toNat := by
  obtain ⟨hv, ho, hok⟩ := fuchsia_examples_ir_validated
  obtain ⟨⟨protos, types⟩, hl⟩ := exists_of_isOk hok
  obtain ⟨hlwf, hmatch, hsha⟩ := lowerIrToSchema_end_to_end_sound_default hv ho hl
  exact ⟨protos, types, hl, hlwf, hmatch, hsha⟩

/-- Concrete end-to-end soundness of `fuchsia.io` (`fuchsia_io.fidl.json`). -/
theorem fuchsia_io_end_to_end_sound :
    ∃ protos types,
      lowerIrToSchema fuchsiaIoIr = .ok (protos, types) ∧
      FidlLibraryWf protos types ∧
      IrLibraryMatchesSchema fuchsiaIoIr protos types ∧
      ∀ fp ∈ protos, ∀ fm ∈ fp.methods,
        fm.ordinal.toNat =
          (expectedMethodOrdinal fuchsiaIoSelectors fuchsiaIoIr.name fp.name fm.name).toNat := by
  obtain ⟨hv, ho, hok⟩ := fuchsia_io_ir_validated
  obtain ⟨⟨protos, types⟩, hl⟩ := exists_of_isOk hok
  obtain ⟨hlwf, hmatch, hsha⟩ := lowerIrToSchema_end_to_end_sound hv ho hl
  exact ⟨protos, types, hl, hlwf, hmatch, hsha⟩

end FidlgenCurry.Verify.LowerSoundness
