/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Executable pure-kernel proof test suite (`lean_proof_test` + audited by
`verify_axiom_test`) exercising:
1. Positive first-principles layout recomputation & validation on synthetic
   edge-case IRs (empty structs, inter-field + trailing padding, fixed arrays,
   bounded handle vectors, strict/flexible unions, enums, bits, endpoints).
2. Negative fail-closed tests verifying that tampering with ANY layout hint or
   ordinal is rejected by `validateIrLayouts` / `validateIrOrdinals`:
   - tampered method ordinal (single-bit flip)
   - zero method ordinal
   - bit-63 set method ordinal (`validOrdinal + 2^63`)
   - missing `@selector` override on `fuchsia.io/Directory.Open`
   - duplicate method ordinals within a protocol
   - bad struct field offset (misaligned / shifted / overlapping)
   - bad inter-field padding & bad trailing struct padding
   - bad type alignment (`type_shape_v2.alignment`)
   - bad inline size (`type_shape_v2.inline_size`)
   - bad nesting depth (`type_shape_v2.depth`)
   - bad `has_padding` and `has_flexible_envelope` flags
   - bad `max_handles` bound (`type_shape_v2.max_handles`)
   - bad `max_out_of_line` bound (`type_shape_v2.max_out_of_line`, including 32-bit saturating `align8` on bounded strings)
   - non-increasing / zero table ordinals
   - duplicate / zero union ordinals
   - zero-length array (`array<uint32, 0>`)
   - duplicate declaration names across a library
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.verify.Sha256
import tools.fidl.fidlgen_curry.verify.LayoutCheck
import tools.fidl.fidlgen_curry.verify.RealIrData
import tools.fidl.fidlgen_curry.verify.LowerSoundness
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.Verify.Tests

open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.Verify.Sha256
open FidlgenCurry.Verify.LayoutCheck
open FidlgenCurry.Verify.RealIrData
open FidlgenCurry.Verify.LowerSoundness
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Synthetic Edge-Case Fixtures -/

private def primShape (n : Nat) : IrTypeShapeV2 :=
  { inlineSize := n, alignment := n, depth := 0, maxHandles := 0,
    maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }

private def handleShape : IrTypeShapeV2 :=
  { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 1,
    maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }

/-- Synthetic struct `{ a : uint8, b : uint32, c : uint8 }`:
    - `a`: offset 0, size 1, inter-field padding 3
    - `b`: offset 4, size 4, inter-field padding 0
    - `c`: offset 8, size 1, trailing padding 3
    - total: `inline_size = 12`, `alignment = 4`, `has_padding = true`. -/
def paddedStructIr : IrLibrary := {
  name := "test.padded"
  protocols := []
  structs := [
    { name := "test.padded/Padded"
      members := [
        { name := "a", type := .primitive "uint8" (primShape 1),
          fieldShape := { offset := 0, padding := 3 } },
        { name := "b", type := .primitive "uint32" (primShape 4),
          fieldShape := { offset := 4, padding := 0 } },
        { name := "c", type := .primitive "uint8" (primShape 1),
          fieldShape := { offset := 8, padding := 3 } }
      ]
      resource := false
      isAnonymous := false
      shape := { inlineSize := 12, alignment := 4, depth := 0, maxHandles := 0,
                 maxOutOfLine := 0, hasPadding := true, hasFlexibleEnvelope := false } },
    { name := "test.padded/Empty"
      members := []
      resource := false
      isAnonymous := false
      shape := { inlineSize := 1, alignment := 1, depth := 0, maxHandles := 0,
                 maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false } },
    { name := "test.padded/Rich"
      members := [
        { name := "arr",
          type := .array (.primitive "uint16" (primShape 2)) 3
            { inlineSize := 6, alignment := 2, depth := 0, maxHandles := 0,
              maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false },
          fieldShape := { offset := 0, padding := 2 } },
        { name := "vec_h",
          type := .vector (.handle "channel" 4 0x80000000 false handleShape) (some 4) false
            { inlineSize := 16, alignment := 8, depth := 1, maxHandles := 4,
              maxOutOfLine := 16, hasPadding := true, hasFlexibleEnvelope := false },
          fieldShape := { offset := 8, padding := 0 } }
      ]
      resource := true
      isAnonymous := false
      shape := { inlineSize := 24, alignment := 8, depth := 1, maxHandles := 4,
                 maxOutOfLine := 16, hasPadding := true, hasFlexibleEnvelope := false } }
  ]
  tables := []
  unions := []
  enums := [{ name := "test.padded/Color", subtype := "uint32", strict := true }]
  bits := [{ name := "test.padded/Perms", subtype := "uint16", strict := false, mask := 7 }]
}

/-! ### Positive Edge-Case Theorems (Pure Kernel `decide +kernel`) -/

/-- Synthetic structs with inter-field padding, trailing padding, empty struct,
    fixed arrays, and bounded handle vectors pass `validateIrLayouts` and `lowerIrToSchema`. -/
theorem test_padded_and_empty_structs_pass :
    (validateIrLayouts paddedStructIr).isOk = true ∧
    (lowerIrToSchema paddedStructIr).isOk = true := by
  decide +kernel

/-- First-principles `computeStructLayout` produces exact offsets `(0, 4, 8)` and
    inter-field / trailing paddings `(3, 0, 3)` for `{ uint8, uint32, uint8 }`. -/
theorem test_computeStructLayout_padded_exact :
    let u8 : ComputedShape :=
      { inlineSize := 1, alignment := 1, depth := 0, maxHandles := 0,
        maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
    let u32 : ComputedShape :=
      { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 0,
        maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
    let sl := computeStructLayout [u8, u32, u8]
    sl.shape.inlineSize = 12 ∧
    sl.shape.alignment = 4 ∧
    sl.trailingPadding = 3 ∧
    sl.fields.map (fun f => (f.offset, f.padding)) = [(0, 3), (4, 0), (8, 3)] := by
  decide

/-- First-principles `computeStructLayout` for an empty struct gives size 1, alignment 1. -/
theorem test_computeStructLayout_empty_exact :
    let sl := computeStructLayout []
    sl.shape.inlineSize = 1 ∧ sl.shape.alignment = 1 ∧ sl.trailingPadding = 1 ∧ sl.fields = [] := by
  decide

/-- Bounded `.string (some 0xfffffffc)` clamps `maxOutOfLine` at 32-bit `0xffffffff`
    (matching `fidlc` saturation), rejecting unclamped `0x100000000`. -/
theorem test_saturating_bounded_string_max_ool :
    let goodShape : IrTypeShapeV2 :=
      { inlineSize := 16, alignment := 8, depth := 1, maxHandles := 0,
        maxOutOfLine := 0xffffffff, hasPadding := true, hasFlexibleEnvelope := false }
    let badShape : IrTypeShapeV2 := { goodShape with maxOutOfLine := 0x100000000 }
    let mkLib (sh : IrTypeShapeV2) : IrLibrary := {
      name := "test.satstr", protocols := [], tables := [], unions := [], enums := [], bits := [],
      structs := [{
        name := "test.satstr/S"
        members := [{ name := "s", type := .string (some 0xfffffffc) false sh,
                      fieldShape := { offset := 0, padding := 0 } }]
        resource := false, isAnonymous := false, shape := sh }] }
    (validateIrLayouts (mkLib goodShape)).isOk = true ∧
    (validateLayoutHints (mkLib goodShape)).isOk = true ∧
    (validateIrLayouts (mkLib badShape)).isOk = false ∧
    (validateLayoutHints (mkLib badShape)).isOk = false := by
  decide +kernel

/-! ### Negative Fail-Closed Tests: Ordinals -/

/-- Helper: tamper with the ordinal of every method in the first protocol of `lib`. -/
private def mapFirstProtoMethods (lib : IrLibrary) (f : IrMethod → IrMethod) : IrLibrary :=
  match lib.protocols with
  | [] => lib
  | p :: ps => { lib with protocols := { p with methods := p.methods.map f } :: ps }

/-- Fail-closed: flipping bit 0 of `Echo.EchoString`'s ordinal is rejected by `validateIrOrdinals`. -/
theorem neg_tampered_ordinal_rejected :
    let bad := mapFirstProtoMethods echoIr (fun m => { m with ordinal := m.ordinal + 1 })
    (validateIrOrdinals bad).isOk = false := by
  decide +kernel

/-- Fail-closed: setting a method ordinal to `0` is rejected by both `validateIrOrdinals`
    and `lowerIrToSchema`. -/
theorem neg_zero_ordinal_rejected :
    let bad := mapFirstProtoMethods echoIr (fun m => { m with ordinal := 0 })
    (validateIrOrdinals bad).isOk = false ∧ (lowerIrToSchema bad).isOk = false := by
  decide +kernel

/-- Fail-closed: setting RFC-0029 reserved bit 63 (`+ 2^63`) on a valid ordinal is rejected. -/
theorem neg_bit63_set_ordinal_rejected :
    let bad := mapFirstProtoMethods echoIr (fun m => { m with ordinal := m.ordinal + 2 ^ 63 })
    (validateIrOrdinals bad).isOk = false := by
  decide +kernel

/-- Fail-closed: validating `fuchsia_io.fidl.json` WITHOUT its `@selector("fuchsia.io/Directory.Open3")`
    override rejects `Directory.Open` (because `SHA-256("fuchsia.io/Directory.Open")` differs). -/
theorem neg_missing_selector_override_rejected :
    (validateIrOrdinals fuchsiaIoIr).isOk = false := by
  decide +kernel

/-- Fail-closed: duplicate method ordinals in a protocol are rejected. -/
theorem neg_duplicate_method_ordinals_rejected :
    let bad :=
      match echoIr.protocols with
      | p :: ps =>
        { echoIr with protocols := { p with methods := p.methods ++ p.methods } :: ps }
      | [] => echoIr
    (validateIrOrdinals bad).isOk = false := by
  decide +kernel

/-! ### Negative Fail-Closed Tests: Struct Offsets, Padding, Alignment & Inline Size -/

/-- Helper: transform the first struct of `lib`. -/
private def mapFirstStruct (lib : IrLibrary) (f : IrStruct → IrStruct) : IrLibrary :=
  match lib.structs with
  | [] => lib
  | s :: ss => { lib with structs := f s :: ss }

/-- Fail-closed: shifting `DirectoryOpenRequest.flags` offset from `16` to `20` is rejected. -/
theorem neg_bad_struct_offset_rejected :
    let bad := mapFirstStruct fuchsiaIoIr fun s =>
      { s with members := s.members.map fun m =>
          if m.name == "flags" then { m with fieldShape := { m.fieldShape with offset := 20 } }
          else m }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: overlapping struct field offsets (`offset := 0` on second field) are rejected. -/
theorem neg_overlapping_struct_offset_rejected :
    let bad := mapFirstStruct paddedStructIr fun s =>
      { s with members := s.members.map fun m =>
          if m.name == "b" then { m with fieldShape := { m.fieldShape with offset := 0 } }
          else m }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: wrong inter-field padding (`padding := 0` instead of `3`) is rejected. -/
theorem neg_bad_inter_field_padding_rejected :
    let bad := mapFirstStruct paddedStructIr fun s =>
      { s with members := s.members.map fun m =>
          if m.name == "a" then { m with fieldShape := { m.fieldShape with padding := 0 } }
          else m }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: wrong trailing struct padding (`DirectoryOpenRequest.object.padding := 0`
    instead of `4`) is rejected. -/
theorem neg_bad_trailing_padding_rejected :
    let bad := mapFirstStruct fuchsiaIoIr fun s =>
      { s with members := s.members.map fun m =>
          if m.name == "object" then { m with fieldShape := { m.fieldShape with padding := 0 } }
          else m }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: tampered `type_shape_v2.alignment` (`4` instead of `8`) is rejected. -/
theorem neg_bad_alignment_rejected :
    let bad := mapFirstStruct echoIr fun s =>
      { s with shape := { s.shape with alignment := 4 } }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: tampered `type_shape_v2.inline_size` (`44` instead of `48`) is rejected. -/
theorem neg_bad_inline_size_rejected :
    let bad := mapFirstStruct fuchsiaIoIr fun s =>
      { s with shape := { s.shape with inlineSize := 44 } }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: tampered `type_shape_v2.max_handles` (`0` instead of `1` on
    `DirectoryOpenRequest`) is rejected. -/
theorem neg_bad_max_handles_rejected :
    let bad := mapFirstStruct fuchsiaIoIr fun s =>
      { s with shape := { s.shape with maxHandles := 0 } }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: tampered `type_shape_v2.max_out_of_line` (`32` instead of `64`) is rejected. -/
theorem neg_bad_max_out_of_line_rejected :
    let bad := mapFirstStruct echoIr fun s =>
      { s with shape := { s.shape with maxOutOfLine := 32 } }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: tampered `type_shape_v2.depth` (`1` instead of `0` on `Padded`) is rejected. -/
theorem neg_bad_depth_rejected :
    let bad := mapFirstStruct paddedStructIr fun s =>
      { s with shape := { s.shape with depth := 1 } }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: tampered `type_shape_v2.has_padding` (`false` instead of `true` on `Padded`)
    is rejected. -/
theorem neg_bad_has_padding_rejected :
    let bad := mapFirstStruct paddedStructIr fun s =>
      { s with shape := { s.shape with hasPadding := false } }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: tampered `type_shape_v2.has_flexible_envelope` (`true` instead of `false`
    on `Padded`) is rejected. -/
theorem neg_bad_has_flexible_envelope_rejected :
    let bad := mapFirstStruct paddedStructIr fun s =>
      { s with shape := { s.shape with hasFlexibleEnvelope := true } }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: non-increasing table ordinals (`[3, 2, 1]`) are rejected. -/
theorem neg_bad_table_ordinals_rejected :
    let bad :=
      match fuchsiaExamplesIr.tables with
      | tb :: tbs =>
        { fuchsiaExamplesIr with tables := { tb with members := tb.members.reverse } :: tbs }
      | [] => fuchsiaExamplesIr
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: zero table ordinal (`0`) is rejected by both `validateIrLayouts` and
    `validateLayoutHints`. -/
theorem neg_zero_table_ordinal_rejected :
    let bad :=
      match fuchsiaExamplesIr.tables with
      | tb :: tbs =>
        match tb.members with
        | m :: ms =>
          { fuchsiaExamplesIr with
            tables := { tb with members := { m with ordinal := 0 } :: ms } :: tbs }
        | [] => fuchsiaExamplesIr
      | [] => fuchsiaExamplesIr
    (validateIrLayouts bad).isOk = false ∧
    (validateLayoutHints bad).isOk = false := by
  decide +kernel

/-- Fail-closed: zero union ordinal is rejected. -/
theorem neg_zero_union_ordinal_rejected :
    let bad :=
      match fuchsiaExamplesIr.unions with
      | u :: us =>
        let ms := u.members.map fun m => if m.ordinal == 1 then { m with ordinal := 0 } else m
        { fuchsiaExamplesIr with unions := { u with members := ms } :: us }
      | [] => fuchsiaExamplesIr
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Fail-closed: union ordinal exceeding 64-bit unsigned range (`>= 2^64`) is rejected. -/
theorem neg_overflow_union_ordinal_rejected :
    let bad :=
      match fuchsiaExamplesIr.unions with
      | u :: us =>
        let ms := u.members.map fun m => { m with ordinal := m.ordinal + 2 ^ 64 }
        { fuchsiaExamplesIr with unions := { u with members := ms } :: us }
      | [] => fuchsiaExamplesIr
    (validateIrLayouts bad).isOk = false ∧
    (validateLayoutHints bad).isOk = false ∧
    (lowerIrToSchema bad).isOk = false := by
  decide +kernel

/-- Fail-closed: duplicate union ordinal is rejected by both `validateIrLayouts` and
    `validateLayoutHints`. -/
theorem neg_duplicate_union_ordinal_rejected :
    let bad :=
      match fuchsiaExamplesIr.unions with
      | u :: us =>
        match u.members with
        | m :: ms =>
          let dup := { m with name := m.name ++ "_dup" }
          { fuchsiaExamplesIr with unions := { u with members := m :: dup :: ms } :: us }
        | [] => fuchsiaExamplesIr
      | [] => fuchsiaExamplesIr
    (validateIrLayouts bad).isOk = false ∧
    (validateLayoutHints bad).isOk = false := by
  decide +kernel

/-- Fail-closed: zero-length array (`array<uint16, 0>`) is rejected by `validateIrLayouts`,
    `validateLayoutHints`, and `lowerIrToSchema`. -/
theorem neg_zero_array_count_rejected :
    let bad : IrLibrary := {
      name := "test.zeroarr"
      protocols := []
      structs := [{
        name := "test.zeroarr/S"
        members := [{
          name := "z"
          type := .array (.primitive "uint16" (primShape 2)) 0
            { inlineSize := 0, alignment := 2, depth := 0, maxHandles := 0,
              maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
          fieldShape := { offset := 0, padding := 0 }
        }]
        resource := false
        isAnonymous := false
        shape := { inlineSize := 0, alignment := 2, depth := 0, maxHandles := 0,
                   maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
      }]
      tables := [], unions := [], enums := [], bits := []
    }
    (validateIrLayouts bad).isOk = false ∧
    (validateLayoutHints bad).isOk = false ∧
    (lowerIrToSchema bad).isOk = false := by
  decide +kernel

/-- Fail-closed: duplicate declaration names across a library are rejected. -/
theorem neg_duplicate_decl_names_rejected :
    let bad := { echoIr with structs := echoIr.structs ++ echoIr.structs }
    (validateIrLayouts bad).isOk = false := by
  decide +kernel

/-- Real `fidlc` `conformance.fidl.json` resource tables (`EmptyResourceTable` with `maxHandles = 0`,
    `ArrayOfVectorOfEventInTableWithDefaultRights` with `maxHandles = 1`, etc.) and flexible
    resource unions (`EmptyFlexibleResourceUnion` with `maxHandles = 0`, `SampleResourceUnion`, etc.)
    pass `validateIrLayouts`, `validateLayoutHints`, and `lowerIrToSchema` in Lean's pure kernel. -/
theorem test_conformance_resource_tables_and_unions_pass :
    (validateIrLayouts conformanceResourcesIr).isOk = true ∧
    (validateLayoutHints conformanceResourcesIr).isOk = true ∧
    (lowerIrToSchema conformanceResourcesIr).isOk = true := by
  decide +kernel

/-- Real `fidlc` `conformance.fidl.json` recursive declarations (`RecursiveOptionalStruct`,
    `RecursiveVectorStruct`, `RecursiveUnion`, `RecursiveUnionStruct`, `RecursiveTable`,
    `RecursiveTableHolder`, `RecursiveTableOptionalHolder`, etc.) pass `validateIrLayouts`,
    `validateLayoutHints`, `lowerIrToSchema`, `collectTypeEnvChecked`, and `FidlLibraryRefsWf`
    (checking every `.ref`'s stored `inlineSize` and `alignment` against its concrete target
    in `typeEnv`) in Lean's pure kernel. -/
theorem test_conformance_recursive_types_pass :
    (validateIrLayouts conformanceRecursiveIr).isOk = true ∧
    (validateLayoutHints conformanceRecursiveIr).isOk = true ∧
    (match lowerIrToSchema conformanceRecursiveIr with
     | .ok (protos, types) =>
       match collectTypeEnvChecked conformanceRecursiveIr protos types with
       | .ok env => fidlLibraryRefsWfBool env protos types
       | .error _ => false
     | .error _ => false) = true := by
  decide +kernel

/-- Concrete `FidlLibraryRefsWf` theorem for `conformanceRecursiveIr`: every `.ref` emitted
    across the real recursive conformance declarations resolves in `collectTypeEnvChecked`
    to a non-`.ref` target with matching `inlineSize` and `schemaAlignment`. -/
theorem test_conformance_recursive_refs_wf :
    ∃ protos types env,
      lowerIrToSchema conformanceRecursiveIr = .ok (protos, types) ∧
      collectTypeEnvChecked conformanceRecursiveIr protos types = .ok env ∧
      FidlLibraryRefsWf env protos types := by
  have h := test_conformance_recursive_types_pass.2.2
  cases hl : lowerIrToSchema conformanceRecursiveIr with
  | error _ => rw [hl] at h; cases h
  | ok pt =>
    rcases pt with ⟨protos, types⟩
    rw [hl] at h
    dsimp only at h
    cases he : collectTypeEnvChecked conformanceRecursiveIr protos types with
    | error _ => rw [he] at h; cases h
    | ok env =>
      rw [he] at h
      exact ⟨protos, types, env, rfl, he, fidlLibraryRefsWf_of_bool h⟩

/-- Fail-closed: a `.ref` carrying a wrong alignment (`4` instead of `8`) is rejected by
    `fidlTypeRefsWfBool` against a recursive `typeEnv`. -/
theorem test_ref_wrong_alignment_rejected :
    let env : FidlTypeEnv :=
      [("test.rec/Node", .struct 16 [
        { name := "next", ty := .box (.ref "test.rec/Node" 16 8), offset := 0 },
        { name := "v", ty := .prim .uint8, offset := 8 }
      ] false)]
    fidlTypeRefsWfBool env (.ref "test.rec/Node" 16 8) = true ∧
    fidlTypeRefsWfBool env (.ref "test.rec/Node" 16 4) = false ∧
    fidlTypeRefsWfBool env (.ref "test.rec/Node" 8 8) = false := by
  decide +kernel

/-- Out-of-line recursive struct `struct Node { next box<Node>; v uint8; }` (`inline_size = 16`,
    `alignment = 8`, 7 bytes trailing padding after `v`, unbounded `depth = max_out_of_line = 0xffffffff`). -/
def recNodeIr : IrLibrary :=
  let boxNodeSh : IrTypeShapeV2 :=
    { inlineSize := 8, alignment := 8, depth := 0xffffffff, maxHandles := 0,
      maxOutOfLine := 0xffffffff, hasPadding := true, hasFlexibleEnvelope := false }
  let nodeSh : IrTypeShapeV2 :=
    { inlineSize := 16, alignment := 8, depth := 0xffffffff, maxHandles := 0,
      maxOutOfLine := 0xffffffff, hasPadding := true, hasFlexibleEnvelope := false }
  { name := "test.rec"
    protocols := []
    tables := []
    unions := []
    enums := []
    bits := []
    structs := [{
      name := "test.rec/Node"
      members := [
        { name := "next", type := .identifier "test.rec/Node" true boxNodeSh,
          fieldShape := { offset := 0, padding := 0 } },
        { name := "v", type := .primitive "uint8" (primShape 1),
          fieldShape := { offset := 8, padding := 7 } }
      ]
      resource := false
      isAnonymous := false
      shape := nodeSh
    }] }

private local instance : DecidableEq (Except String Unit)
  | .ok (), .ok () => isTrue rfl
  | .error a, .error b =>
    if h : a = b then isTrue (by subst h; rfl)
    else isFalse (by intro h'; cases h'; exact h rfl)
  | .ok (), .error _ => isFalse (by intro h; cases h)
  | .error _, .ok () => isFalse (by intro h; cases h)

/-- `struct Node { next box<Node>; v uint8; }` passes `validateIrLayouts`, `validateIrOrdinals`,
    `lowerIrToSchema`, and `collectTypeEnvChecked` in Lean's pure kernel, while tampering with
    `inlineSize`, trailing `padding`, or `hasPadding` on the recursive struct is rejected. -/
theorem test_recursive_node_with_u8_validates :
    validateIrLayouts recNodeIr = .ok () ∧
    validateIrOrdinals recNodeIr = .ok () ∧
    (lowerIrToSchema recNodeIr).isOk = true ∧
    (match lowerIrToSchema recNodeIr with
     | .ok (protos, types) => (collectTypeEnvChecked recNodeIr protos types).isOk
     | .error _ => false) = true ∧
    (validateIrLayouts (mapFirstStruct recNodeIr fun s =>
      { s with shape := { s.shape with inlineSize := 12 } })).isOk = false ∧
    (validateIrLayouts (mapFirstStruct recNodeIr fun s =>
      { s with shape := { s.shape with hasPadding := false } })).isOk = false ∧
    (validateIrLayouts (mapFirstStruct recNodeIr fun s =>
      { s with members := s.members.map fun m =>
          if m.name == "v" then { m with fieldShape := { m.fieldShape with padding := 0 } }
          else m })).isOk = false := by
  decide +kernel

/-- Concrete end-to-end soundness of `struct Node { next box<Node>; v uint8; }`:
    `lowerIrToSchema recNodeIr` satisfies both `FidlLibraryWf` and `IrLibraryMatchesSchema`. -/
theorem test_recursive_node_end_to_end_sound :
    ∃ protos types,
      lowerIrToSchema recNodeIr = .ok (protos, types) ∧
      FidlLibraryWf protos types ∧
      IrLibraryMatchesSchema recNodeIr protos types := by
  have hval := test_recursive_node_with_u8_validates
  have hv : validateIrLayouts recNodeIr = .ok () := hval.1
  have ho : validateIrOrdinals recNodeIr = .ok () := hval.2.1
  have hok : (lowerIrToSchema recNodeIr).isOk = true := hval.2.2.1
  cases hl : lowerIrToSchema recNodeIr with
  | error _ => rw [hl] at hok; cases hok
  | ok pair =>
    rcases pair with ⟨protos, types⟩
    obtain ⟨hlwf, hmatch, _⟩ := lowerIrToSchema_end_to_end_sound_default hv ho hl
    exact ⟨protos, types, rfl, hlwf, hmatch⟩

/-- Fail-closed: unboxed inline recursive struct cycles (`struct Bad { Bad self; }` and mutual
    `struct A { B b; }; struct B { A a; }`) are rejected by `validateIrLayouts`,
    `validateLayoutHints`, and `lowerIrToSchema`, while OOL-indirected `box` cycles
    (`struct Node { box<Node> next; }` and `struct A { box<B> b; }; struct B { A a; }`)
    succeed across all three passes. -/
theorem neg_inline_struct_cycles_rejected :
    let selfSh : IrTypeShapeV2 :=
      { inlineSize := 8, alignment := 8, depth := 0xffffffff, maxHandles := 0,
        maxOutOfLine := 0xffffffff, hasPadding := false, hasFlexibleEnvelope := false }
    let badSelf : IrLibrary := {
      name := "test.cyc", protocols := [], tables := [], unions := [], enums := [], bits := [],
      structs := [{
        name := "test.cyc/Bad"
        members := [{ name := "self", type := .identifier "test.cyc/Bad" false selfSh,
                      fieldShape := { offset := 0, padding := 0 } }]
        resource := false, isAnonymous := false, shape := selfSh }] }
    let badMutual : IrLibrary := {
      name := "test.cyc", protocols := [], tables := [], unions := [], enums := [], bits := [],
      structs := [
        { name := "test.cyc/A"
          members := [{ name := "b", type := .identifier "test.cyc/B" false selfSh,
                        fieldShape := { offset := 0, padding := 0 } }]
          resource := false, isAnonymous := false, shape := selfSh },
        { name := "test.cyc/B"
          members := [{ name := "a", type := .identifier "test.cyc/A" false selfSh,
                        fieldShape := { offset := 0, padding := 0 } }]
          resource := false, isAnonymous := false, shape := selfSh } ] }
    let goodBox : IrLibrary := {
      name := "test.cyc", protocols := [], tables := [], unions := [], enums := [], bits := [],
      structs := [{
        name := "test.cyc/Node"
        members := [{ name := "next", type := .identifier "test.cyc/Node" true selfSh,
                      fieldShape := { offset := 0, padding := 0 } }]
        resource := false, isAnonymous := false, shape := selfSh }] }
    let goodMutualBox : IrLibrary := {
      name := "test.cyc", protocols := [], tables := [], unions := [], enums := [], bits := [],
      structs := [
        { name := "test.cyc/A"
          members := [{ name := "b", type := .identifier "test.cyc/B" true selfSh,
                        fieldShape := { offset := 0, padding := 0 } }]
          resource := false, isAnonymous := false, shape := selfSh },
        { name := "test.cyc/B"
          members := [{ name := "a", type := .identifier "test.cyc/A" false selfSh,
                        fieldShape := { offset := 0, padding := 0 } }]
          resource := false, isAnonymous := false, shape := selfSh } ] }
    (validateIrLayouts badSelf).isOk = false ∧
    (validateLayoutHints badSelf).isOk = false ∧
    (lowerIrToSchema badSelf).isOk = false ∧
    (validateIrLayouts badMutual).isOk = false ∧
    (validateLayoutHints badMutual).isOk = false ∧
    (lowerIrToSchema badMutual).isOk = false ∧
    (validateIrLayouts goodBox).isOk = true ∧
    (validateLayoutHints goodBox).isOk = true ∧
    (lowerIrToSchema goodBox).isOk = true ∧
    (validateIrLayouts goodMutualBox).isOk = true ∧
    (validateLayoutHints goodMutualBox).isOk = true ∧
    (lowerIrToSchema goodMutualBox).isOk = true := by
  decide +kernel

/-- Non-vacuity of `IrTypeMatchesFidlType`: lowering `"bool"` as `.uint8`, dropping string
    bounds, or dropping `isResource = true` on a resource struct violates `IrTypeMatchesFidlType`. -/
theorem irTypeMatchesFidlType_non_vacuous (lib : IrLibrary) (sh : IrTypeShapeV2) :
    ¬ IrTypeMatchesFidlType lib [] (.primitive "bool" sh) (.prim .uint8) ∧
    ¬ IrTypeMatchesFidlType lib [] (.string (some 32) false sh) (.string none false) ∧
    ¬ IrTypeMatchesFidlType paddedStructIr []
        (.identifier "test.padded/Rich" false sh)
        (.struct 24 [] false) := by
  refine ⟨?_, ?_, ?_⟩
  · intro h
    obtain ⟨p, hp, hEq⟩ := irTypeMatches_primitive_inv h
    injection hp with hpEq
    subst hpEq
    cases hEq
  · intro h
    have hEq := irTypeMatches_string_inv h
    cases hEq
  · intro h
    have ⟨hres, _, _⟩ := irTypeMatches_struct_inv (s := {
      name := "test.padded/Rich"
      members := [
        { name := "arr",
          type := .array (.primitive "uint16" (primShape 2)) 3
            { inlineSize := 6, alignment := 2, depth := 0, maxHandles := 0,
              maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false },
          fieldShape := { offset := 0, padding := 2 } },
        { name := "vec_h",
          type := .vector (.handle "channel" 4 0x80000000 false handleShape) (some 4) false
            { inlineSize := 16, alignment := 8, depth := 1, maxHandles := 4,
              maxOutOfLine := 16, hasPadding := true, hasFlexibleEnvelope := false },
          fieldShape := { offset := 8, padding := 0 } }
      ]
      resource := true
      isAnonymous := false
      shape := { inlineSize := 24, alignment := 8, depth := 1, maxHandles := 4,
                 maxOutOfLine := 16, hasPadding := true, hasFlexibleEnvelope := false } }) rfl h
    cases hres

/-- Fail-closed: unknown protocol `openness` and `objType ≥ 2^32` / `rights ≥ 2^32` handles are rejected. -/
theorem neg_bad_openness_and_handle_overflow_rejected :
    let badOpen : IrLibrary := {
      name := "test.open", structs := [], tables := [], unions := [], enums := [], bits := [],
      protocols := [{ name := "test.open/P", openness := "bogus", methods := [] }] }
    let badObj : IrLibrary := {
      name := "test.h", protocols := [], tables := [], unions := [], enums := [], bits := [],
      structs := [{
        name := "test.h/S"
        members := [{ name := "h", type := .handle "vmo" (2 ^ 32) 0x80000000 false handleShape,
                      fieldShape := { offset := 0, padding := 0 } }]
        resource := true, isAnonymous := false, shape := handleShape }] }
    let badRights : IrLibrary := {
      name := "test.h", protocols := [], tables := [], unions := [], enums := [], bits := [],
      structs := [{
        name := "test.h/S"
        members := [{ name := "h", type := .handle "vmo" 3 (2 ^ 32) false handleShape,
                      fieldShape := { offset := 0, padding := 0 } }]
        resource := true, isAnonymous := false, shape := handleShape }] }
    (lowerIrToSchema badOpen).isOk = false ∧
    (validateIrLayouts badObj).isOk = false ∧
    (validateLayoutHints badObj).isOk = false ∧
    (lowerIrToSchema badObj).isOk = false ∧
    (validateIrLayouts badRights).isOk = false ∧
    (validateLayoutHints badRights).isOk = false ∧
    (lowerIrToSchema badRights).isOk = false := by
  decide +kernel

end FidlgenCurry.Verify.Tests
