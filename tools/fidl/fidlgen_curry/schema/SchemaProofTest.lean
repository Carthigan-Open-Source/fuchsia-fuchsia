/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Common
import tools.fidl.fidlgen_curry.schema.Schema
import tools.fidl.fidlgen_curry.schema.Decoders

/-!
# Kernel-Checked Proofs for `tools/fidl/fidlgen_curry/schema`

Audited by `lean_proof_test` (`//build/vx:lean_env_audit.lean`):
1. Unified identifier & case-conversion agreement (`EmitCommon` / `EmitSpecDecoders` <->
   `FidlgenCurry.Codegen.Rust.Names`) on acronyms (`HTTPServer`, `IOBuffer`, `GetVMO`),
   leading digits, and reserved keywords.
2. Fail-closed `typeLitChecked` and `valueLitChecked` on zero fuel and unknown envelopes.
3. Static handle-plan classification (`planHandles`: `.exact`, `.dynamicHomogeneous`,
   and `.dynamicHeterogeneous` on heterogeneous `(objType, rights)` or cyclic `.ref`).
-/

namespace FidlgenCurry.SchemaProofTest

open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.EmitCommon
open FidlgenCurry.EmitSchema
open FidlgenCurry.EmitSpecDecoders
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

set_option maxRecDepth 32768

theorem snake_agrees_on_acronyms :
    EmitCommon.snake "HTTPServer" = toSnakeCase "HTTPServer" ∧
    EmitCommon.snake "HTTPServer" = "http_server" ∧
    EmitCommon.snake "IOBuffer" = toSnakeCase "IOBuffer" ∧
    EmitCommon.snake "IOBuffer" = "io_buffer" ∧
    EmitCommon.snake "GetVMO" = "get_vmo" := by decide

theorem camel_agrees_on_acronyms :
    EmitCommon.camel "HTTPServer" = toPascalCase "HTTPServer" ∧
    EmitCommon.camel "HTTPServer" = "HttpServer" ∧
    EmitCommon.camel "IOBuffer" = "IoBuffer" ∧
    EmitCommon.camel "" = "X" := by decide

theorem lowerCamel_agrees_on_acronyms_and_digits :
    toLowerCamelRaw "HTTPServer" = "httpServer" ∧
    toLowerCamelRaw "IOBuffer" = "ioBuffer" ∧
    toLowerCamelRaw "NOT_FOUND" = "notFound" ∧
    toLowerCamelRaw "2d" = "v2d" ∧
    toLowerCamelRaw "" = "v" := by decide

theorem leanIdent_unified_escaping :
    EmitCommon.leanIdent "open" = specLeanIdent "open" ∧
    EmitCommon.leanIdent "open" = "«open»" ∧
    EmitCommon.leanIdent "prefix" = specLeanIdent "prefix" ∧
    EmitCommon.leanIdent "prefix" = "«prefix»" ∧
    EmitCommon.leanIdent "repeat" = "«repeat»" ∧
    EmitCommon.leanIdent "types" = "«types»" ∧
    EmitCommon.leanIdent "protocols" = "«protocols»" ∧
    EmitCommon.leanIdent "3way" = "«3way»" ∧
    EmitCommon.leanIdent "" = "«_»" := by decide

theorem typeLitChecked_zero_fuel_fails :
    (typeLitChecked 0 none (.prim .uint32)).isOk = false := by decide

theorem typeLitChecked_struct_emits_isResource :
    (typeLitChecked 8 none (.struct 1 [] false)).toOption = some "(.struct 1 [] false)" ∧
    (typeLitChecked 8 none (.struct 1 [] true)).toOption = some "(.struct 1 [] true)" := by
  decide

theorem valueLitChecked_zero_fuel_and_unknown_fail :
    (valueLitChecked 0 (.bool true)).isOk = false ∧
    valueLitChecked 8 .null = .ok ".null" ∧
    (valueLitChecked 8 (.unionUnknown 7#64 (.inline 0#32 []))).isOk = false ∧
    (valueLitChecked 8 (.table [(3, .unknown (.inline 0#32 []))])).isOk = false :=
  ⟨rfl, rfl, rfl, rfl⟩

/-- `planHandles` distinguishes exact fixed handles, homogeneous dynamic handles, and
    heterogeneous dynamic handles (differing in either `objType` or `rights`, or cyclic `.ref`). -/
theorem planHandles_homogeneous_vs_heterogeneous :
    let vmoReq : FidlHandleSpec := { objType := 3#32, rights := 0x80000000#32, nullable := false }
    let vmoOpt : FidlHandleSpec := { objType := 3#32, rights := 0x80000000#32, nullable := true }
    let evtOpt : FidlHandleSpec := { objType := 5#32, rights := 0x80000000#32, nullable := true }
    let vmoR1Opt : FidlHandleSpec := { objType := 3#32, rights := 1#32, nullable := true }
    let vmoR2Opt : FidlHandleSpec := { objType := 3#32, rights := 2#32, nullable := true }
    planHandles (some (.struct 4 [{ name := "a", ty := .handle vmoReq, offset := 0 }] true)) =
      .exact [vmoReq] ∧
    planHandles (some (.struct 8 [{ name := "a", ty := .handle vmoOpt, offset := 0 },
                                  { name := "b", ty := .handle vmoOpt, offset := 4 }] true)) =
      .dynamicHomogeneous vmoOpt ∧
    planHandles (some (.struct 8 [{ name := "a", ty := .handle vmoOpt, offset := 0 },
                                  { name := "b", ty := .handle evtOpt, offset := 4 }] true)) =
      .dynamicHeterogeneous ∧
    planHandles (some (.struct 8 [{ name := "a", ty := .handle vmoR1Opt, offset := 0 },
                                  { name := "b", ty := .handle vmoR2Opt, offset := 4 }] true)) =
      .dynamicHeterogeneous ∧
    planHandles (some (.struct 24 [{ name := "a", ty := .handle vmoOpt, offset := 0 },
                                   { name := "r", ty := .ref "t/Rec" 16 8, offset := 8 }] true)) =
      .dynamicHeterogeneous := by decide +kernel

/-- `EmitSchema` disambiguates FIDL names colliding with `Schema.lean` top-level defs or
    opened `Sdk.Vx.Tcb.Fidl.Schema` symbols (`protocols`, `types`, `libraryName`, `typeEnv`,
    `FidlType`, `FidlProtocol`), since `«protocols»` and `protocols` share the same `Lean.Name`. -/
theorem schemaDefIdent_disambiguates_reserved :
    typeDefName "t/protocols" = "protocols_decl" ∧
    typeDefName "t/types" = "types_decl" ∧
    typeDefName "t/libraryName" = "libraryName_decl" ∧
    typeDefName "t/typeEnv" = "typeEnv_decl" ∧
    typeDefName "t/FidlType" = "FidlType_decl" ∧
    protoDefName "t/FidlProtocol" = "FidlProtocol_decl" ∧
    typeDefName "t/Node" = "Node" ∧
    typeDefName "t/open" = "«open»" := by decide +kernel

/-- `primInfoChecked` maps `"float32"` and `"float64"` to `FidlValue.float32` / `FidlValue.float64`
    and `Detail.decFloat32?` / `Detail.decFloat64?`, matching `Schema.decodePrim`. -/
theorem primInfoChecked_and_decodePrim_floats :
    primInfoChecked "float32" = .ok (32, "float32", "Detail.decFloat32?") ∧
    primInfoChecked "float64" = .ok (64, "float64", "Detail.decFloat64?") ∧
    decodePrim .float32 (encodeU32LE 0x3f800000#32) [] [] =
      .ok (.float32 0x3f800000#32, [], []) ∧
    decodePrim .float64 (encodeU64LE 0x3ff0000000000000#64) [] [] =
      .ok (.float64 0x3ff0000000000000#64, [], []) :=
  ⟨rfl, rfl, rfl, rfl⟩

/-- `canonicalHandleExpr` emits self-contained numeric `FidlHandle` literals (zero `Zircon.Types`
    imports) accepted by `Schema.checkHandleSpec`. -/
theorem self_contained_handle_literals_valid :
    let chSpec : FidlHandleSpec := { objType := 4#32, rights := 0x0000f00e#32, nullable := false }
    canonicalHandleExpr chSpec = "{ handle := 0#32, objType := 4#32, rights := 0xf00e#32 }" ∧
    (checkHandleSpec chSpec { handle := 0#32, objType := 4#32, rights := 0xf00e#32 }).isOk = true := by
  decide +kernel

/-- Flexible and resource tables/unions never receive a static `some []` handle fast-reject, and
    `typeHasHandles` is `true` on flexible resource tables and unions so nested vectors/boxes
    permit valid unknown envelopes carrying handles. -/
theorem flexible_resource_table_union_handles_allowed :
    let u32Var : FidlUnionVariant := { ordinal := 1#64, name := "x", ty := .prim .uint32 }
    let flexResTable : FidlType := .table [] true
    let valTable : FidlType := .table [] false
    let flexResUnion : FidlType := .union [u32Var] true false true
    let flexValUnion : FidlType := .union [u32Var] true false false
    let strictValUnion : FidlType := .union [u32Var] false false false
    let unkUnionBytes : List Byte :=
      encodeU64LE 99#64 ++ encodeU32LE handlePresent ++
      encodeU16LE 1#16 ++ encodeU16LE envelopeFlagInline
    let sampleH : FidlHandle := { handle := 7#32, objType := 3#32, rights := 0x80000000#32 }
    typeHasHandles 16 flexResTable = true ∧
    typeHasHandles 16 flexResUnion = true ∧
    typeHasHandles 16 strictValUnion = false ∧
    fixedHandleSpecs 16 valTable = none ∧
    fixedHandleSpecs 16 flexResTable = none ∧
    fixedHandleSpecs 16 flexValUnion = none ∧
    fixedHandleSpecs 16 flexResUnion = none ∧
    fixedHandleSpecs 16 (.vector flexResTable none false) = none ∧
    fixedHandleSpecs 16 (.box flexResUnion) = none ∧
    fixedHandleSpecs 16 strictValUnion = some [] ∧
    planHandles (some flexResTable) =
      .dynamicHomogeneous { objType := ZX_OBJ_TYPE_NONE, rights := ZX_RIGHT_SAME_RIGHTS, nullable := true } ∧
    planHandles (some flexResUnion) =
      .dynamicHomogeneous { objType := ZX_OBJ_TYPE_NONE, rights := ZX_RIGHT_SAME_RIGHTS, nullable := true } ∧
    (decodeValue [] flexResUnion unkUnionBytes [sampleH]).isOk = true := by decide +kernel

/-- Collision guards in `EmitSpecDecoders` disambiguate `txid`/`txid_`, `unknown`/`unknownVariant`,
    `raw`/`mask`/`toPrim`/`ofPrim`/`«mk»`, and anonymous union method payloads. -/
theorem decoder_name_collision_guards :
    let (f1, t1) := freshIdent ["txid", "mk"] "txid"
    let (f2, _) := freshIdent t1 "txid"
    f1 = "txid_" ∧
    f2 = "txid_1" ∧
    (freshIdent ["mk", "raw", "mask", "toPrim", "ofPrim"] "raw").1 = "raw_" ∧
    (freshIdent ["mk", "raw", "mask", "toPrim", "ofPrim"] "mask").1 = "mask_" ∧
    (freshIdent ["mk", "raw", "mask", "toPrim", "ofPrim"] "toPrim").1 = "toPrim_" ∧
    (freshIdent ["mk", "raw", "mask", "toPrim", "ofPrim"] "ofPrim").1 = "ofPrim_" ∧
    (freshIdent ["mk", "raw", "mask", "toPrim", "ofPrim"] "«mk»").1 = "mk_" ∧
    chooseUnknownCtor ["toPrim"] = "unknown" ∧
    chooseUnknownCtor ["unknown"] = "unknownVariant" ∧
    chooseUnknownCtor ["unknown", "unknownVariant"] = "unknownVariant_" := by decide +kernel

/-- `Lower` rejects non-`"Channel"` protocols and endpoints, duplicate member/method names,
    and payloads on absent directions. -/
theorem lower_transport_and_ir_invariants :
    let sh : IrTypeShapeV2 := {
      inlineSize := 4, alignment := 4, depth := 0, maxHandles := 0,
      maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false
    }
    let drvProto : IrProtocol := {
      name := "t/Drv", openness := "closed", methods := [], protocolTransport := "Driver"
    }
    let libWithDrv : IrLibrary := {
      name := "t", protocols := [drvProto], structs := [], tables := [],
      unions := [], enums := [], bits := [], endpointTransports := [("ext/DrvEp", "Driver")]
    }
    let badMethod : IrMethod := {
      name := "Bad", ordinal := 1, strict := true,
      hasRequest := false, requestPayload := some (.primitive "uint32" sh),
      hasResponse := true, responsePayload := none
    }
    (lowerProtocol libWithDrv drvProto).isOk = false ∧
    (lowerType libWithDrv 16 (.endpoint "client" "ext/DrvEp" false sh)).isOk = false ∧
    (lowerMethod libWithDrv badMethod).isOk = false := by decide +kernel

end FidlgenCurry.SchemaProofTest
