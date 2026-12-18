/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Schema
import tools.fidl.fidlgen_curry.schema.Decoders
import tools.fidl.fidlgen_curry.schema.IrConformance
import tools.fidl.fidlgen_curry.schema.IrConformanceHelpers

/-!
# Runtime Unit & Fail-Closed Emitter Tests for `tools/fidl/fidlgen_curry/schema`

Exercises:
1. Single-pass `Ir.parse` -> `lowerIrToSchema` -> `emitSchemaModuleChecked` /
   `emitSpecDecodersModuleChecked` / `emitIrConformanceModule` with `@discoverable`
   extraction and explicit override precedence.
2. Recursive `FidlTypeEnv` deduplication and fail-closed rejection on unresolved `.ref`.
3. `box<Struct>` (`Option T` + `Detail.decBox?`), RFC-0120 `decodePersisted<T>`, and
   heterogeneous optional handle `WithHandles` decoder emission.
4. Fail-closed error checks on count mismatches, unsupported primitives, invalid enum
   literals, unknown declarations, and cyclic value-compound dependencies.
-/

namespace FidlgenCurry.SchemaTest

open FidlgenCurry.Arch
open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.EmitSchema
open FidlgenCurry.EmitSpecDecoders
open FidlgenCurry.EmitIrConformance
open Sdk.Vx.Tcb.Fidl.Schema

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def assertTrue (label : String) (cond : Bool) : IO Unit := do
  if !cond then
    throw (IO.userError s!"FAIL [{label}]")

private def assertErrContains {α : Type} (label : String) (res : Except String α)
    (expected : String) : IO Unit := do
  match res with
  | .ok _ => throw (IO.userError s!"FAIL [{label}]: expected error containing '{expected}', got ok")
  | .error msg =>
    if !containsSubstr msg expected then
      throw (IO.userError s!"FAIL [{label}]: expected '{expected}' in '{msg}'")

private def placeholderShape : IrTypeShapeV2 := {
  inlineSize := 8, alignment := 8, depth := 0, maxHandles := 0,
  maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false
}

private def placeholderFieldShape : IrFieldShapeV2 := { offset := 0, padding := 0 }

def runTests : IO Unit := do
  -- 1. Single-pass `Ir.parse` -> `lowerIrToSchema` -> `emitSpecDecodersModuleChecked` with `discoverables = []`.
  let discIrJson :=
    "{\"name\":\"fuchsia.demo\",\"protocol_declarations\":[" ++
      "{\"name\":\"fuchsia.demo/Hidden\",\"openness\":\"closed\",\"methods\":[]}," ++
      "{\"name\":\"fuchsia.demo/HTTPServer\",\"openness\":\"closed\",\"maybe_attributes\":[{\"name\":\"discoverable\",\"arguments\":[]}],\"methods\":[]}," ++
      "{\"name\":\"fuchsia.demo/CustomNamed\",\"openness\":\"open\",\"maybe_attributes\":[{\"name\":\"discoverable\",\"arguments\":[{\"name\":\"name\",\"value\":{\"value\":\"custom.Service\"}}]}],\"methods\":[]}" ++
    "]}"
  let lib ← match Ir.parse discIrJson with
    | .ok l => pure l
    | .error e => throw (IO.userError s!"unexpected Ir.parse error: {e}")
  let (protos, types) ← match lowerIrToSchema lib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected lowerIrToSchema error: {e}")

  match emitSchemaModuleChecked "FidlGen.Demo" lib protos types with
  | .error e => throw (IO.userError s!"unexpected emitSchemaModuleChecked error: {e}")
  | .ok schemaCode =>
    assertTrue "schema.has_http_server" (containsSubstr schemaCode "def HTTPServer : FidlProtocol")
    assertTrue "schema.explicit_closed_openness" (containsSubstr schemaCode "  openness := .closed")
    assertTrue "schema.explicit_open_openness" (containsSubstr schemaCode "  openness := .open")
    assertTrue "schema.role_spec_banner" (containsSubstr schemaCode "role = \"spec\"")
    assertTrue "schema.no_role_trusted" (!containsSubstr schemaCode "role = \"trusted\"")

  -- Recursive schema (`typeEnv` non-empty) preserves full module header, type defs, `typeEnv`, and footer.
  let recLib : IrLibrary := {
    name := "fuchsia.rec", protocols := [], tables := [], unions := [], enums := [], bits := [],
    structs := [{
      name := "fuchsia.rec/Node"
      members := [{ name := "next", type := .identifier "fuchsia.rec/Node" true placeholderShape, fieldShape := placeholderFieldShape }]
      resource := false, isAnonymous := false, shape := placeholderShape
    }]
  }
  let (recProtos, recTypes) ← match lowerIrToSchema recLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected recLib lower error: {e}")
  match emitSchemaModuleChecked "FidlGen.Rec" recLib recProtos recTypes with
  | .error e => throw (IO.userError s!"unexpected recLib schema error: {e}")
  | .ok recCode =>
    assertTrue "rec.has_ns" (containsSubstr recCode "namespace FidlGen.Rec")
    assertTrue "rec.has_typedef" (containsSubstr recCode "def Node : FidlType :=")
    assertTrue "rec.has_typeEnv" (containsSubstr recCode "def typeEnv : FidlTypeEnv :=")
    assertTrue "rec.has_end" (containsSubstr recCode "end FidlGen.Rec")

  -- Non-empty struct + table in `emitSpecDecodersModuleChecked` emit full `structure`, `ofFidlValue?`, and `decodePersisted`.
  let valLib : IrLibrary := {
    name := "fuchsia.val", protocols := [], unions := [], enums := [], bits := [],
    structs := [{
      name := "fuchsia.val/IOBuffer"
      members := [{ name := "len", type := .primitive "uint32" placeholderShape, fieldShape := placeholderFieldShape }]
      resource := false, isAnonymous := false, shape := placeholderShape
    }],
    tables := [{
      name := "fuchsia.val/HTTPConfig"
      members := [{ ordinal := 1, name := "max_bytes", type := .primitive "uint64" placeholderShape }]
      strict := false, resource := false, shape := placeholderShape
    }]
  }
  match emitSpecDecodersModuleChecked "FidlGen.Val" "FidlGen.Val.Decoders" "val.Schema" [] valLib [] with
  | .error e => throw (IO.userError s!"unexpected valLib decoders error: {e}")
  | .ok valDec =>
    assertTrue "val.struct_decl" (containsSubstr valDec "structure IOBuffer where")
    assertTrue "val.struct_ofVal" (containsSubstr valDec "def IOBuffer.ofFidlValue?")
    assertTrue "val.struct_persist" (containsSubstr valDec "def decodePersistedIOBuffer")
    assertTrue "val.table_decl" (containsSubstr valDec "structure HTTPConfig where")
    assertTrue "val.table_ofVal" (containsSubstr valDec "def HTTPConfig.ofFidlValue?")
    assertTrue "val.table_persist" (containsSubstr valDec "def decodePersistedHTTPConfig")

  match emitSpecDecodersModuleChecked "FidlGen.Demo" "FidlGen.Demo.Decoders" "demo.Schema" [] lib protos with
  | .error e => throw (IO.userError s!"unexpected emitSpecDecodersModuleChecked error: {e}")
  | .ok decCode =>
    assertTrue "decoders.role_spec_banner" (containsSubstr decCode "role = \"spec\"")
    assertTrue "decoders.no_role_trusted" (!containsSubstr decCode "role = \"trusted\"")
    assertTrue "decoders.no_hidden_name" (!containsSubstr decCode "hiddenProtocolName")
    assertTrue "decoders.acronym_http_name"
      (containsSubstr decCode "def httpServerProtocolName : List Byte :=\n  stringToWireBytes \"fuchsia.demo.HTTPServer\"")
    assertTrue "decoders.custom_name"
      (containsSubstr decCode "def customNamedProtocolName : List Byte :=\n  stringToWireBytes \"custom.Service\"")

  -- Explicit `discoverables` override still takes precedence when provided.
  match emitSpecDecodersModuleChecked "FidlGen.Demo" "FidlGen.Demo.Decoders" "demo.Schema"
      [("fuchsia.demo/HTTPServer", "override.Http")] lib protos with
  | .error e => throw (IO.userError s!"unexpected override error: {e}")
  | .ok overrideCode =>
    assertTrue "decoders.override_name"
      (containsSubstr overrideCode "stringToWireBytes \"override.Http\"")

  -- 2. Fail-closed `emitSchemaModuleChecked` checks.
  assertErrContains "schema.proto_count_mismatch"
    (emitSchemaModuleChecked "FidlGen.Demo" lib [] types)
    "protocol count"
  assertErrContains "schema.unresolved_ref"
    (emitSchemaModuleChecked "FidlGen.Demo" { lib with protocols := [] } []
      [("fuchsia.demo/Ghost", .ref "fuchsia.demo/Missing" 8 8)])
    "unresolved recursive FidlType.ref"
  assertErrContains "ir_conformance.proto_count_mismatch"
    (emitIrConformanceModule "FidlGen.Demo" "demo.Schema" lib [] types)
    "protocol count"

  -- 3. Fail-closed `emitSpecDecodersModuleChecked` checks.
  assertErrContains "decoders.proto_count_mismatch"
    (emitSpecDecodersModuleChecked "NS" "NS.D" "m" [] lib [])
    "protocol count"

  let badPrimLib : IrLibrary := {
    name := "t", protocols := [], tables := [], unions := [], bits := [],
    enums := [],
    structs := [{
      name := "t/S"
      members := [{ name := "x", type := .primitive "uint128" placeholderShape, fieldShape := placeholderFieldShape }]
      resource := false, isAnonymous := false, shape := placeholderShape
    }]
  }
  assertErrContains "decoders.unsupported_prim"
    (emitSpecDecodersModuleChecked "NS" "NS.D" "m" [] badPrimLib [])
    "unsupported primitive subtype 'uint128'"

  let badEnumLib : IrLibrary := {
    name := "t", protocols := [], structs := [], tables := [], unions := [], bits := [],
    enums := [{ name := "t/E", subtype := "uint32", strict := true,
                members := [{ name := "A", value := "not_an_int" }] }]
  }
  assertErrContains "decoders.invalid_enum_int"
    (emitSpecDecodersModuleChecked "NS" "NS.D" "m" [] badEnumLib [])
    "invalid integer literal 'not_an_int'"

  let unknownDeclLib : IrLibrary := {
    name := "t", protocols := [], tables := [], unions := [], enums := [], bits := [],
    structs := [{
      name := "t/S"
      members := [{ name := "x", type := .identifier "t/Ghost" false placeholderShape, fieldShape := placeholderFieldShape }]
      resource := false, isAnonymous := false, shape := placeholderShape
    }]
  }
  assertErrContains "decoders.unknown_decl"
    (emitSpecDecodersModuleChecked "NS" "NS.D" "m" [] unknownDeclLib [])
    "unknown declaration 't/Ghost'"

  let cyclicCompoundLib : IrLibrary := {
    name := "t", protocols := [], tables := [], unions := [], enums := [], bits := [],
    structs := [
      { name := "t/A",
        members := [{ name := "b", type := .identifier "t/B" false placeholderShape, fieldShape := placeholderFieldShape }],
        resource := false, isAnonymous := false, shape := placeholderShape },
      { name := "t/B",
        members := [{ name := "a", type := .identifier "t/A" false placeholderShape, fieldShape := placeholderFieldShape }],
        resource := false, isAnonymous := false, shape := placeholderShape }
    ]
  }
  assertErrContains "decoders.cyclic_compounds"
    (emitSpecDecodersModuleChecked "NS" "NS.D" "m" [] cyclicCompoundLib [])
    "cyclic compound declaration dependency"

  -- 4. `box<Struct>` emits `Option T` + `(Detail.decBox? T.ofFidlValue?)`, and heterogeneous
  --    optional handles `{ zx.Handle:VMO? a; zx.Handle:EVENT? b; }` emit `WithHandles` overloads
  --    without replicating only the first handle's `FidlHandleSpec`.
  let boxAndHetLib : IrLibrary := {
    name := "t", tables := [], unions := [], enums := [], bits := [],
    structs := [
      { name := "t/Point"
        members := [{ name := "x", type := .primitive "uint32" placeholderShape, fieldShape := placeholderFieldShape }]
        resource := false, isAnonymous := false, shape := placeholderShape },
      { name := "t/BoxHolder"
        members := [{ name := "pt", type := .identifier "t/Point" true placeholderShape, fieldShape := placeholderFieldShape }]
        resource := false, isAnonymous := false, shape := placeholderShape },
      { name := "t/HetReq"
        members := [
          { name := "a", type := .handle "vmo" 3 0x80000000 true placeholderShape, fieldShape := placeholderFieldShape },
          { name := "b", type := .handle "event" 5 0x80000000 true { placeholderShape with inlineSize := 4, alignment := 4 },
            fieldShape := { offset := 4, padding := 0 } }
        ]
        resource := true, isAnonymous := true, shape := placeholderShape }
    ],
    protocols := [{
      name := "t/Svc"
      openness := "closed"
      methods := [{
        name := "SendHet"
        ordinal := 0x123456789abcdef0
        strict := true
        hasRequest := true
        requestPayload := some (.identifier "t/HetReq" false placeholderShape)
        hasResponse := false
        responsePayload := none
      }]
    }]
  }
  let (hetProtos, _) ← match lowerIrToSchema boxAndHetLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected boxAndHetLib lower error: {e}")
  match emitSpecDecodersModuleChecked "NS" "NS.D" "m" [] boxAndHetLib hetProtos with
  | .error e => throw (IO.userError s!"unexpected boxAndHetLib decoders error: {e}")
  | .ok hetCode =>
    assertTrue "box.option_field" (containsSubstr hetCode "pt : Option Point")
    assertTrue "box.decBox_extractor" (containsSubstr hetCode "(Detail.decBox? Point.ofFidlValue?)")
    assertTrue "het.with_handles_fn" (containsSubstr hetCode "def decodeSvcSendHetRequestWithHandles (bytes : List Byte) (handles : List FidlHandle)")
    assertTrue "het.proto_with_handles_fn" (containsSubstr hetCode "def decodeSvcRequestWithHandles (bytes : List Byte) (handles : List FidlHandle)")
    assertTrue "het.no_replicate_vmo" (!containsSubstr hetCode "List.replicate numHandles")

  -- 5. `collectTypeEnvChecked` deduplicates duplicate `.ref` occurrences (500 duplicates burn 0 extra fuel)
  --    and fails closed on unresolved `.ref`s.
  let dupRefs : List (String × FidlType) :=
    ("fuchsia.rec/Node", .struct 8 [{ name := "next", ty := .box (.ref "fuchsia.rec/Node" 8 8), offset := 0 }] false) ::
    (List.replicate 500 ("fuchsia.rec/Holder", .box (.ref "fuchsia.rec/Node" 8 8)))
  match collectTypeEnvChecked recLib [] dupRefs with
  | .error e => throw (IO.userError s!"unexpected collectTypeEnvChecked dupRefs error: {e}")
  | .ok env =>
    assertTrue "collectTypeEnv.dedup_len_1" (env.length == 1)
  assertErrContains "collectTypeEnv.fail_closed_missing"
    (collectTypeEnvChecked recLib [] [("fuchsia.rec/Bad", .ref "fuchsia.rec/NoSuch" 8 8)])
    "unresolved recursive FidlType.ref"

  -- 6. `TcbPaths.zirconTypesModule` points to `sdk.vx.tcb.zircon.types.Bytes` on `main`.
  assertTrue "target.zirconTypesModule"
    (TcbPaths.zirconTypesModule == "sdk.vx.tcb.zircon.types.Bytes")

  -- 7. Mixed-transport `.fidl.json`: succeeds when `--protocols` selects the `"Channel"` protocol,
  --    and fails closed in `Lower` on non-`"Channel"` protocols or reachable non-`"Channel"` endpoints.
  let shape4Json := "{\"inline_size\":4,\"alignment\":4,\"depth\":0,\"max_handles\":0,\"max_out_of_line\":0}"
  let epShapeJson := "{\"inline_size\":4,\"alignment\":4,\"depth\":0,\"max_handles\":1,\"max_out_of_line\":0}"
  let mixedJson :=
    "{\"name\":\"t\"," ++
    "\"struct_declarations\":[" ++
      "{\"name\":\"t/ChanMsg\",\"members\":[{\"name\":\"x\",\"type\":{\"kind_v2\":\"primitive\",\"subtype\":\"uint32\",\"type_shape_v2\":" ++ shape4Json ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":false,\"type_shape_v2\":" ++ shape4Json ++ "}," ++
      "{\"name\":\"t/DrvHolder\",\"members\":[{\"name\":\"ep\",\"type\":{\"kind_v2\":\"endpoint\",\"role\":\"client\",\"protocol\":\"ext/DrvProto\",\"protocol_transport\":\"Driver\",\"type_shape_v2\":" ++ epShapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":true,\"type_shape_v2\":" ++ epShapeJson ++ "}" ++
    "]," ++
    "\"protocol_declarations\":[" ++
      "{\"name\":\"t/ChanOnly\",\"openness\":\"closed\",\"methods\":[{\"name\":\"Ping\",\"ordinal\":101,\"strict\":true,\"has_request\":true,\"maybe_request_payload\":{\"kind_v2\":\"identifier\",\"identifier\":\"t/ChanMsg\",\"type_shape_v2\":" ++ shape4Json ++ "},\"has_response\":false}]}," ++
      "{\"name\":\"t/DrvOnly\",\"openness\":\"closed\",\"maybe_attributes\":[{\"name\":\"transport\",\"arguments\":[{\"name\":\"value\",\"value\":{\"value\":\"Driver\"}}]}],\"methods\":[]}," ++
      "{\"name\":\"t/ChanReachingDrvEp\",\"openness\":\"closed\",\"methods\":[{\"name\":\"SendEp\",\"ordinal\":102,\"strict\":true,\"has_request\":true,\"maybe_request_payload\":{\"kind_v2\":\"identifier\",\"identifier\":\"t/DrvHolder\",\"type_shape_v2\":" ++ epShapeJson ++ "},\"has_response\":false}]}" ++
    "]}"
  let mixedLib ← match Ir.parse mixedJson with
    | .ok l => pure l
    | .error e => throw (IO.userError s!"unexpected mixedJson parse error: {e}")
  assertErrContains "mixed.unfiltered.validate_fails"
    (validateLayoutHints mixedLib) "unsupported protocol transport 'Driver'"
  assertErrContains "mixed.unfiltered.lower_fails"
    (lowerIrToSchema mixedLib) "unsupported protocol transport 'Driver'"
  let drvEpFiltered ← match Ir.filterLibraryByProtocols mixedLib ["t/ChanReachingDrvEp"] with
    | .ok l => pure l
    | .error e => throw (IO.userError s!"unexpected filter error: {e}")
  assertErrContains "mixed.drv_ep.validate_fails"
    (validateLayoutHints drvEpFiltered) "unsupported protocol transport 'Driver'"
  assertErrContains "mixed.drv_ep.lower_fails"
    (lowerIrToSchema drvEpFiltered) "unsupported protocol transport 'Driver'"
  let chanFiltered ← match Ir.filterLibraryByProtocols mixedLib ["t/ChanOnly"] with
    | .ok l => pure l
    | .error e => throw (IO.userError s!"unexpected chanOnly filter error: {e}")
  match validateLayoutHints chanFiltered with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"unexpected chanFiltered validateLayoutHints error: {e}")
  let (chanProtos, chanTypes) ← match lowerIrToSchema chanFiltered with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected chanFiltered lowerIrToSchema error: {e}")
  assertTrue "mixed.chan_only.proto_count" (chanProtos.length == 1)
  assertTrue "mixed.chan_only.schema_ok"
    ((emitSchemaModuleChecked "NS.Chan" chanFiltered chanProtos chanTypes).isOk)
  assertTrue "mixed.chan_only.ir_conf_ok"
    ((emitIrConformanceModule "NS.Chan" "chan.Schema" chanFiltered chanProtos chanTypes).isOk)
  assertTrue "mixed.chan_only.decoders_ok"
    ((emitSpecDecodersModuleChecked "NS.Chan" "NS.Chan.D" "chan.Schema" [] chanFiltered chanProtos).isOk)

  -- 8. `Sdk.Vx.Tcb.Fidl.Ir` invariants, `maxTypeEnvFuel` (`128`) cap, and `collectExternalDeps` fuel exhaustion.
  let dupStructLib : IrLibrary := {
    name := "t", protocols := [], tables := [], unions := [], enums := [], bits := [],
    structs := [{
      name := "t/DupS",
      members := [
        { name := "x", type := .primitive "uint32" { placeholderShape with inlineSize := 4, alignment := 4 },
          fieldShape := { offset := 0, padding := 0 } },
        { name := "x", type := .primitive "uint32" { placeholderShape with inlineSize := 4, alignment := 4 },
          fieldShape := { offset := 4, padding := 0 } }
      ],
      resource := false, isAnonymous := false, shape := { placeholderShape with inlineSize := 8, alignment := 4 }
    }]
  }
  assertErrContains "lower.dup_struct_members"
    (lowerIrToSchema dupStructLib) "duplicate struct member names"
  assertErrContains "validate.dup_struct_members"
    (validateLayoutHints dupStructLib) "duplicate struct member names"

  let dupMethodLib : IrLibrary := {
    name := "t", structs := [], tables := [], unions := [], enums := [], bits := [],
    protocols := [{
      name := "t/P", openness := "closed",
      methods := [
        { name := "M", ordinal := 1, strict := true, hasRequest := true, requestPayload := none,
          hasResponse := false, responsePayload := none },
        { name := "M", ordinal := 2, strict := true, hasRequest := true, requestPayload := none,
          hasResponse := false, responsePayload := none }
      ]
    }]
  }
  assertErrContains "lower.dup_method_names"
    (lowerIrToSchema dupMethodLib) "duplicate method names"

  let absentDirPayloadLib : IrLibrary := {
    name := "t", structs := [], tables := [], unions := [], enums := [], bits := [],
    protocols := [{
      name := "t/P", openness := "closed",
      methods := [{
        name := "OneWayWithRespPayload", ordinal := 1, strict := true,
        hasRequest := true, requestPayload := none,
        hasResponse := false, responsePayload := some (.primitive "uint32" placeholderShape)
      }]
    }]
  }
  assertErrContains "lower.absent_dir_payload"
    (lowerIrToSchema absentDirPayloadLib) "response payload present when has_response is false"

  -- 129 distinct recursive `.ref` entries exceed `maxTypeEnvFuel` (`128 = 2 * lowerFuel`).
  let manyRecNames := (List.range 129).map (fun i => s!"t/Node{i}")
  let manyRecStructs : List IrStruct := manyRecNames.map fun nm => {
    name := nm
    members := [{ name := "next", type := .identifier nm true placeholderShape, fieldShape := placeholderFieldShape }]
    resource := false, isAnonymous := false, shape := placeholderShape
  }
  let manyRecLib : IrLibrary := {
    name := "t", protocols := [], tables := [], unions := [], enums := [], bits := [],
    structs := manyRecStructs
  }
  let (_, manyRecTypes) ← match lowerIrToSchema manyRecLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected manyRecLib lower error: {e}")
  assertErrContains "collectTypeEnv.exceeds_128_cap"
    (collectTypeEnvChecked manyRecLib [] manyRecTypes)
    "exceeded fuel"

  -- `IrConformance.collectExternalDeps` fails closed when `fuel = 0`.
  let depLib : IrDepLibrary := {
    name := "dep", protocols := [], tables := [], unions := [], enums := [], bits := [],
    structs := [{
      name := "dep/Ext",
      members := [{ name := "v", type := .primitive "uint32" placeholderShape, fieldShape := placeholderFieldShape }],
      resource := false, isAnonymous := false, shape := placeholderShape
    }]
  }
  let hostWithDep : IrLibrary := {
    name := "host", protocols := [], tables := [], unions := [], enums := [], bits := [],
    deps := [depLib],
    structs := [{
      name := "host/Local",
      members := [{ name := "ext", type := .identifier "dep/Ext" false placeholderShape, fieldShape := placeholderFieldShape }],
      resource := false, isAnonymous := false, shape := placeholderShape
    }]
  }
  assertErrContains "ir_conformance.ext_deps_fuel0"
    (collectExternalDeps hostWithDep 0) "exceeded fuel"

  -- 9. `Schema.lean` definition name disambiguation (`protocols`, `types`, `libraryName`,
  --    `typeEnv`, `FidlType`, `FidlProtocol`) and cross-emitter agreement.
  let collideSchemaLib : IrLibrary := {
    name := "t", tables := [], unions := [], enums := [], bits := [],
    structs := [
      { name := "t/protocols", members := [], resource := false, isAnonymous := false, shape := placeholderShape },
      { name := "t/types", members := [], resource := false, isAnonymous := false, shape := placeholderShape },
      { name := "t/libraryName", members := [], resource := false, isAnonymous := false, shape := placeholderShape },
      { name := "t/typeEnv", members := [], resource := false, isAnonymous := false, shape := placeholderShape },
      { name := "t/FidlType", members := [], resource := false, isAnonymous := false, shape := placeholderShape }
    ],
    protocols := [{
      name := "t/FidlProtocol", openness := "closed",
      methods := [{
        name := "Call", ordinal := 77, strict := true,
        hasRequest := true, requestPayload := some (.identifier "t/protocols" false placeholderShape),
        hasResponse := false, responsePayload := none
      }]
    }]
  }
  let (colProtos, colTypes) ← match lowerIrToSchema collideSchemaLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected collideSchemaLib lower error: {e}")
  match emitSchemaModuleChecked "NS.Col" collideSchemaLib colProtos colTypes with
  | .error e => throw (IO.userError s!"unexpected collideSchemaLib schema error: {e}")
  | .ok colSchema =>
    assertTrue "schema.disamb.protocols_decl" (containsSubstr colSchema "def protocols_decl : FidlType :=")
    assertTrue "schema.disamb.types_decl" (containsSubstr colSchema "def types_decl : FidlType :=")
    assertTrue "schema.disamb.libraryName_decl" (containsSubstr colSchema "def libraryName_decl : FidlType :=")
    assertTrue "schema.disamb.typeEnv_decl" (containsSubstr colSchema "def typeEnv_decl : FidlType :=")
    assertTrue "schema.disamb.FidlType_decl" (containsSubstr colSchema "def FidlType_decl : FidlType :=")
    assertTrue "schema.disamb.FidlProtocol_decl" (containsSubstr colSchema "def FidlProtocol_decl : FidlProtocol :=")
    assertTrue "schema.method_kind_oneWay" (containsSubstr colSchema "  kind := .oneWay (some protocols_decl)")
  match emitIrConformanceModule "NS.Col" "col.Schema" collideSchemaLib colProtos colTypes with
  | .error e => throw (IO.userError s!"unexpected collideSchemaLib ir_conformance error: {e}")
  | .ok colConf =>
    assertTrue "ir_conf.disamb.protocols_decl" (containsSubstr colConf "NS.Col.protocols_decl")
    assertTrue "ir_conf.disamb.FidlProtocol_decl" (containsSubstr colConf "NS.Col.FidlProtocol_decl")
    assertTrue "ir_conf.fuel_free_lib_matches"
      (containsSubstr colConf "FidlLibraryMatchesIr irLibrary NS.Col.protocols NS.Col.types []")
    assertTrue "ir_conf.no_defaultIrFuel" (!containsSubstr colConf "defaultIrFuel")

  -- Intra-library collision (`t/protocols` + `t/protocols_decl`) fails closed in `emitSchemaModuleChecked`.
  let doubleCollideLib : IrLibrary := {
    collideSchemaLib with
    structs := collideSchemaLib.structs ++ [
      { name := "t/protocols_decl", members := [], resource := false, isAnonymous := false, shape := placeholderShape }
    ]
  }
  let (dblProtos, dblTypes) ← match lowerIrToSchema doubleCollideLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected doubleCollideLib lower error: {e}")
  assertErrContains "schema.double_collision_fails"
    (emitSchemaModuleChecked "NS.Col" doubleCollideLib dblProtos dblTypes)
    "colliding Lean definition names"

  -- 10. CL 6 `Decoders.lean` checks:
  --     (a) float32/float64 extractors (`Detail.decFloat32?` / `Detail.decFloat64?`),
  --     (b) self-contained handle literals (no `zircon.types` import or `Sdk.Vx.Tcb.Zircon.Types`),
  --     (c) flexible resource table & union handle allowance (`List.replicate numHandles`),
  --     (d) cross-library compound fail-closed rejection,
  --     (e) `{schemaNs}.typeEnv` threading, and
  --     (f) collision guards (`SvcPingRequestPayload`, `txid_` / `txid_1`, `unknownVariant_`,
  --         `raw_` / `mask_` / `toPrim_` / `ofPrim_` / `mk_`).
  let cl6Lib : IrLibrary := {
    name := "t",
    enums := [{
      name := "t/FlexEnum", subtype := "uint32", strict := false,
      members := [
        { name := "UNKNOWN", value := "1" },
        { name := "UNKNOWN_VARIANT", value := "2" },
        { name := "TO_PRIM", value := "3" },
        { name := "OF_PRIM", value := "4" }
      ]
    }],
    bits := [{
      name := "t/CollideBits", subtype := "uint32", strict := false, mask := 31,
      members := [
        { name := "RAW", value := "1" },
        { name := "MASK", value := "2" },
        { name := "TO_PRIM", value := "4" },
        { name := "OF_PRIM", value := "8" },
        { name := "MK", value := "16" }
      ]
    }],
    structs := [
      { name := "t/FloatsAndHandle",
        members := [
          { name := "f32", type := .primitive "float32" placeholderShape, fieldShape := placeholderFieldShape },
          { name := "f64", type := .primitive "float64" placeholderShape, fieldShape := { offset := 8, padding := 0 } },
          { name := "ch", type := .endpoint "client" "t/Svc" false placeholderShape, fieldShape := { offset := 16, padding := 0 } }
        ],
        resource := true, isAnonymous := false, shape := { placeholderShape with maxHandles := 1 } },
      { name := "t/TxidReq",
        members := [
          { name := "txid", type := .primitive "uint32" placeholderShape, fieldShape := placeholderFieldShape },
          { name := "txid_", type := .primitive "uint32" placeholderShape, fieldShape := { offset := 4, padding := 0 } }
        ],
        resource := false, isAnonymous := true, shape := placeholderShape }
    ],
    tables := [{
      name := "t/ResTable",
      members := [{ ordinal := 1, name := "v", type := .primitive "uint32" placeholderShape }],
      strict := false, resource := true, shape := placeholderShape
    }],
    unions := [
      { name := "t/FlexResUnion",
        members := [
          { ordinal := 1, name := "unknown", type := .primitive "uint32" placeholderShape },
          { ordinal := 2, name := "unknown_variant", type := .primitive "bool" placeholderShape }
        ],
        strict := false, resource := true, isResult := false, shape := placeholderShape },
      -- Anonymous method-payload union whose short name collides with `SvcPingRequest`!
      { name := "t/SvcPingRequest",
        members := [{ ordinal := 1, name := "x", type := .primitive "uint32" placeholderShape }],
        strict := false, resource := false, isResult := false, shape := placeholderShape }
    ],
    protocols := [{
      name := "t/Svc", openness := "open",
      methods := [
        { name := "Ping", ordinal := 11, strict := false,
          hasRequest := true, requestPayload := some (.identifier "t/SvcPingRequest" false placeholderShape),
          hasResponse := false, responsePayload := none },
        { name := "SendFloats", ordinal := 12, strict := true,
          hasRequest := true, requestPayload := some (.identifier "t/FloatsAndHandle" false placeholderShape),
          hasResponse := false, responsePayload := none },
        { name := "SendTxids", ordinal := 13, strict := true,
          hasRequest := true, requestPayload := some (.identifier "t/TxidReq" false placeholderShape),
          hasResponse := false, responsePayload := none },
        { name := "SendResTable", ordinal := 14, strict := false,
          hasRequest := true, requestPayload := some (.identifier "t/ResTable" false placeholderShape),
          hasResponse := false, responsePayload := none },
        { name := "SendFlexResUnion", ordinal := 15, strict := false,
          hasRequest := true, requestPayload := some (.identifier "t/FlexResUnion" false placeholderShape),
          hasResponse := false, responsePayload := none }
      ]
    }]
  }
  let (cl6Protos, _) ← match lowerIrToSchema cl6Lib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"unexpected cl6Lib lower error: {e}")
  match emitSpecDecodersModuleChecked "NS.Cl6" "NS.Cl6.Decoders" "cl6.Schema" [] cl6Lib cl6Protos with
  | .error e => throw (IO.userError s!"unexpected cl6Lib decoders error: {e}")
  | .ok cl6Dec =>
    -- (a) Float32 & Float64 extractors
    assertTrue "cl6.has_decFloat32_def"
      (containsSubstr cl6Dec "def decFloat32? : FidlValue → Option (BitVec 32)\n  | .float32 v => some v")
    assertTrue "cl6.has_decFloat64_def"
      (containsSubstr cl6Dec "def decFloat64? : FidlValue → Option (BitVec 64)\n  | .float64 v => some v")
    assertTrue "cl6.uses_decFloat32" (containsSubstr cl6Dec "match Detail.decFloat32? v0 with")
    assertTrue "cl6.uses_decFloat64" (containsSubstr cl6Dec "match Detail.decFloat64? v1 with")
    -- (b) Self-contained handle literals (no `zircon.types` import)
    assertTrue "cl6.no_zircon_types_import" (!containsSubstr cl6Dec "zircon.types")
    assertTrue "cl6.no_zircon_types_ns" (!containsSubstr cl6Dec "Sdk.Vx.Tcb.Zircon.Types")
    assertTrue "cl6.numeric_channel_handle"
      (containsSubstr cl6Dec "{ handle := 0#32, objType := 4#32, rights := 0xf00e#32 }")
    -- (c) Flexible resource table & union allow unknown-envelope handles
    assertTrue "cl6.res_table_replicate_handles"
      (containsSubstr cl6Dec
        "def decodeSvcSendResTableRequest (bytes : List Byte) (numHandles : Nat) :\n    Except EvalError SvcSendResTableRequest :=\n  match decodeTransactionalMsg [] NS.Cl6.Svc_SendResTable .request bytes\n      (List.replicate numHandles { handle := 0#32, objType := 0#32, rights := 0x80000000#32 })")
    assertTrue "cl6.flex_res_union_replicate_handles"
      (containsSubstr cl6Dec
        "def decodeSvcSendFlexResUnionRequest (bytes : List Byte) (numHandles : Nat) :\n    Except EvalError SvcSendFlexResUnionRequest :=\n  match decodeTransactionalMsg [] NS.Cl6.Svc_SendFlexResUnion .request bytes\n      (List.replicate numHandles { handle := 0#32, objType := 0#32, rights := 0x80000000#32 })")
    -- (f) Collision guards & unified `.null` / `BitVec 64` union extractors
    assertTrue "cl6.anon_union_renamed_payload"
      (containsSubstr cl6Dec "inductive SvcPingRequestPayload where")
    assertTrue "cl6.method_uses_renamed_union"
      (containsSubstr cl6Dec "structure SvcPingRequest where\n  txid : BitVec 32\n  payload : SvcPingRequestPayload")
    assertTrue "cl6.txid_fields_disambiguated"
      (containsSubstr cl6Dec "structure SvcSendTxidsRequest where\n  txid : BitVec 32\n  txid_ : BitVec 32\n  txid_1 : BitVec 32")
    assertTrue "cl6.enum_unknownVariant_"
      (containsSubstr cl6Dec "| unknownVariant_ (raw : BitVec 32)")
    assertTrue "cl6.enum_toPrim_ofPrim_"
      (containsSubstr cl6Dec "| toPrim_\n  | ofPrim_")
    assertTrue "cl6.union_unknownVariant_"
      (containsSubstr cl6Dec "| unknownVariant_ (ordinal : BitVec 64)")
    assertTrue "cl6.union_bv64_arm"
      (containsSubstr cl6Dec "| .union 1#64 __fidl_v =>")
    assertTrue "cl6.null_and_box_extractors"
      (containsSubstr cl6Dec "| .null => some none" &&
       containsSubstr cl6Dec "| .box v => (f v).map some")
    assertTrue "cl6.bits_reserved_disambiguated"
      (containsSubstr cl6Dec "def CollideBits.raw_ :" &&
       containsSubstr cl6Dec "def CollideBits.mask_ :" &&
       containsSubstr cl6Dec "def CollideBits.toPrim_ :" &&
       containsSubstr cl6Dec "def CollideBits.ofPrim_ :" &&
       containsSubstr cl6Dec "def CollideBits.mk_ :")

  -- Cross-library compound type in `Decoders.lean` fails closed instead of emitting an unbound type.
  assertErrContains "cl6.cross_lib_struct_fails"
    (emitSpecDecodersModuleChecked "NS.Host" "NS.Host.D" "host.Schema" [] hostWithDep [])
    "cross-library declaration 'dep/Ext'"

  -- Threading `{schemaNs}.typeEnv` when recursive `.ref`s are present in `protos`.
  let depWithRec : IrDepLibrary := {
    name := "dep", protocols := [], tables := [], unions := [], enums := [], bits := [],
    structs := [{
      name := "dep/RecNode",
      members := [{ name := "next", type := .identifier "dep/RecNode" true placeholderShape, fieldShape := placeholderFieldShape }],
      resource := false, isAnonymous := false, shape := placeholderShape
    }]
  }
  let recEnvHostLib : IrLibrary := {
    name := "t", tables := [], unions := [], enums := [], bits := [],
    deps := [depWithRec],
    structs := [{
      name := "t/PlainVal",
      members := [{ name := "v", type := .primitive "uint32" placeholderShape, fieldShape := placeholderFieldShape }],
      resource := false, isAnonymous := false, shape := placeholderShape
    }],
    protocols := [{
      name := "t/RecSvc", openness := "closed",
      methods := [{
        name := "Touch", ordinal := 55, strict := true,
        hasRequest := true, requestPayload := some (.primitive "uint32" placeholderShape),
        hasResponse := false, responsePayload := none
      }]
    }]
  }
  let recSyntheticProtos : List FidlProtocol := [{
    name := "t/RecSvc",
    methods := [{
      name := "Touch", ordinal := 55#64, strict := true,
      kind := .oneWay (some (.box (.ref "dep/RecNode" 8 8)))
    }],
    openness := .closed
  }]
  match emitSpecDecodersModuleChecked "NS.Rec" "NS.Rec.D" "rec.Schema" [] recEnvHostLib recSyntheticProtos with
  | .error e => throw (IO.userError s!"unexpected recEnvHostLib decoders error: {e}")
  | .ok recDec =>
    assertTrue "cl6.threads_typeEnv_persist"
      (containsSubstr recDec "decodePersisted NS.Rec.typeEnv NS.Rec.PlainVal bytes")
    assertTrue "cl6.threads_typeEnv_tx"
      (containsSubstr recDec "decodeTransactionalMsg NS.Rec.typeEnv NS.Rec.RecSvc_Touch .request bytes handles")

/-- Adversarial library with enum/bits/union/struct members named `v`, `V`, `ord`, `raw`, `v0`
    plus a single-handle `.exact [h]` response method to test binder hygiene and `WithHandles`. -/
def binderShadowAndHandleLib : IrLibrary :=
  let u32Sh : IrTypeShapeV2 := { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 0, maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
  let u32Ty : IrType := .primitive "uint32" u32Sh
  let chSh : IrTypeShapeV2 := { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 1, maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
  let chTy : IrType := .handle "channel" 4 0x0000_000f false chSh
  let unionSh : IrTypeShapeV2 := { inlineSize := 16, alignment := 8, depth := 1, maxHandles := 0, maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := true }
  let respStructSh : IrTypeShapeV2 := { inlineSize := 4, alignment := 4, depth := 0, maxHandles := 1, maxOutOfLine := 0, hasPadding := false, hasFlexibleEnvelope := false }
  { name := "test.bindershadow"
    enums := [
      { name := "test.bindershadow/StrictV", subtype := "uint32", strict := true,
        members := [{ name := "V", value := "1" }, { name := "ORD", value := "2" }] },
      { name := "test.bindershadow/FlexV", subtype := "uint32", strict := false,
        members := [{ name := "V", value := "1" }, { name := "RAW", value := "2" }] }
    ]
    bits := [
      { name := "test.bindershadow/BitsV", subtype := "uint32", strict := true, mask := 3,
        members := [{ name := "V", value := "1" }, { name := "X", value := "2" }] }
    ]
    structs := [
      { name := "test.bindershadow/StructV",
        members := [{ name := "v0", type := u32Ty, fieldShape := { offset := 0, padding := 0 } }],
        resource := false, isAnonymous := false, shape := u32Sh },
      { name := "test.bindershadow/GetChildResp",
        members := [{ name := "ch", type := chTy, fieldShape := { offset := 0, padding := 0 } }],
        resource := true, isAnonymous := true, shape := respStructSh }
    ]
    tables := []
    unions := [
      { name := "test.bindershadow/FlexUnionV",
        members := [
          { ordinal := 1, name := "v", type := u32Ty },
          { ordinal := 2, name := "ord", type := u32Ty }
        ],
        strict := false, resource := false, isResult := false, shape := unionSh }
    ]
    protocols := [
      { name := "test.bindershadow/ChildSvc", openness := "closed",
        methods := [{
          name := "GetChild", ordinal := 0x1234567890abcdef, strict := true,
          hasRequest := true, requestPayload := none,
          hasResponse := true, responsePayload := some (.identifier "test.bindershadow/GetChildResp" false respStructSh)
        }] }
    ] }

private def emitGoldenDecodersPair (outDir stem nsPrefix schemaModPrefix : String)
    (lib : IrLibrary) : IO Unit := do
  let (protos, types) ← match lowerIrToSchema lib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"FAIL [emit {stem}]: lowerIrToSchema failed: {e}")
  let schemaNs := s!"{nsPrefix}.{stem}"
  let decodersNs := s!"{nsPrefix}.{stem}.Decoders"
  let schemaMod := s!"{schemaModPrefix}.{stem}Schema"
  let schemaCode ← match emitSchemaModuleChecked schemaNs lib protos types with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [emit {stem}]: emitSchemaModuleChecked failed: {e}")
  let decodersCode ← match emitSpecDecodersModuleChecked schemaNs decodersNs schemaMod [] lib protos with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [emit {stem}]: emitSpecDecodersModuleChecked failed: {e}")
  IO.FS.writeFile (System.FilePath.mk outDir / s!"{stem}Schema.lean") schemaCode
  IO.FS.writeFile (System.FilePath.mk outDir / s!"{stem}Decoders.lean") decodersCode

private def checkBinderShadowAndExactWithHandles : IO Unit := do
  let (protos, _) ← match lowerIrToSchema binderShadowAndHandleLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"binderShadow lower failed: {e}")
  let dec ← match emitSpecDecodersModuleChecked "NS.BS" "NS.BS.D" "bs.Schema" [] binderShadowAndHandleLib protos with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"binderShadow decoders failed: {e}")
  assertTrue "bs.union_v_binder" (containsSubstr dec "| .union 1#64 __fidl_v =>")
  assertTrue "bs.union_ord_binder" (containsSubstr dec "| .unionUnknown __fidl_ord _ =>")
  assertTrue "bs.enum_v_binder" (containsSubstr dec "| .uint32 __fidl_v => StrictV.ofPrim? __fidl_v")
  assertTrue "bs.exact_handle_emits_with_handles"
    (containsSubstr dec "def decodeChildSvcGetChildResponseWithHandles (bytes : List Byte) (handles : List FidlHandle)" &&
     containsSubstr dec "def decodeChildSvcReplyWithHandles (bytes : List Byte) (handles : List FidlHandle)")
  assertTrue "bs.count_only_doc"
    (containsSubstr dec "Count-only FIDL v2 decoder for `test.bindershadow/ChildSvc.GetChild` response")

private def resolveRunfile (path : String) : IO System.FilePath := do
  let p := System.FilePath.mk path
  if ← p.pathExists then
    return p
  if let some rf ← IO.getEnv "RUNFILES_DIR" then
    let cand := System.FilePath.mk rf / "_main" / path
    if ← cand.pathExists then
      return cand
  return p

private def parseGoldenFile (label path : String) : IO IrLibrary := do
  let resolved ← resolveRunfile path
  let text ← IO.FS.readFile resolved
  match Ir.parse text with
  | .ok lib => pure lib
  | .error e => throw (IO.userError s!"FAIL [{label}]: Ir.parse failed on '{path}': {e}")

private def checkGoldenLib (label : String) (lib : IrLibrary)
    (expectDecoders : Bool := false) (expectCyclicDecoders : Bool := false) : IO Unit := do
  match validateLayoutHints lib with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"FAIL [{label}]: validateLayoutHints failed: {e}")
  let (protos, types) ← match lowerIrToSchema lib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"FAIL [{label}]: lowerIrToSchema failed: {e}")
  match collectTypeEnvChecked lib protos types with
  | .ok _ => pure ()
  | .error e => throw (IO.userError s!"FAIL [{label}]: collectTypeEnvChecked failed: {e}")
  assertTrue s!"{label}.nonempty" (!protos.isEmpty || !types.isEmpty)
  if expectDecoders then
    match emitSpecDecodersModuleChecked "Test.S" "Test.D" "test.Schema" [] lib protos with
    | .ok code => assertTrue s!"{label}.decoders_nonempty" (!code.isEmpty)
    | .error e => throw (IO.userError s!"FAIL [{label}]: emitSpecDecodersModuleChecked failed: {e}")
  if expectCyclicDecoders then
    assertErrContains s!"{label}.cyclic_decoders_rejected"
      (emitSpecDecodersModuleChecked "Test.S" "Test.D" "test.Schema" [] lib protos)
      "cyclic compound declaration dependency"

def checkRealGoldens (echoPath examplesPath ioPath unknownPath conformancePath : String) :
    IO Unit := do
  checkBinderShadowAndExactWithHandles
  let echoLib ← parseGoldenFile "echo" echoPath
  checkGoldenLib "echo" echoLib (expectDecoders := true)
  let examplesLib ← parseGoldenFile "fuchsia.examples" examplesPath
  checkGoldenLib "fuchsia.examples" examplesLib (expectDecoders := true)
  let unkLib ← parseGoldenFile "fuchsia.unknown" unknownPath
  checkGoldenLib "fuchsia.unknown" unkLib (expectDecoders := true)
  let ioRaw ← parseGoldenFile "fuchsia.io" ioPath
  let ioLib := { ioRaw with deps := [unkLib.toDep] }
  checkGoldenLib "fuchsia.io" ioLib
  let conformanceLib ← parseGoldenFile "conformance_fidl" conformancePath
  checkGoldenLib "conformance_fidl" conformanceLib (expectCyclicDecoders := true)
  -- Verify fast proof path activation, small-library preservation, and unsorted fallback.
  let (echoProtos, echoTypes) ← match lowerIrToSchema echoLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"FAIL [fast echo]: {e}")
  let echoDefault ← match emitIrConformanceModule "Test.Echo" "test.EchoSchema" echoLib echoProtos echoTypes with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [fast echo default]: {e}")
  assertTrue "fast.echo.default_is_rfl" (!containsSubstr echoDefault fastProofHelpersDelimiter)
  let echoFast ← match emitIrConformanceModuleWithThreshold 0 "Test.Echo" "test.EchoSchema" echoLib echoProtos echoTypes with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [fast echo thr0]: {e}")
  assertTrue "fast.echo.thr0_uses_helpers" (containsSubstr echoFast fastProofHelpersDelimiter)
  assertTrue "fast.echo.thr0_has_lib_thm" (containsSubstr echoFast "theorem library_matches_ir :")
  assertTrue "fast.echo.thr0_has_ok" (containsSubstr echoFast "theorem ir_conformance_ok :")
  let (exProtos, exTypes) ← match lowerIrToSchema examplesLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"FAIL [fast examples]: {e}")
  let exFast ← match emitIrConformanceModuleWithThreshold 0 "Test.Ex" "test.ExSchema" examplesLib exProtos exTypes with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [fast examples thr0]: {e}")
  assertTrue "fast.examples.thr0_uses_helpers" (containsSubstr exFast fastProofHelpersDelimiter)
  assertTrue "fast.examples.has_multiple_structs" (examplesLib.structs.length ≥ 2)
  let unsortedEx := { examplesLib with structs := examplesLib.structs.reverse }
  let (uProtos, uTypes) ← match lowerIrToSchema unsortedEx with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"FAIL [fast unsorted]: {e}")
  let unsortedCode ← match emitIrConformanceModuleWithThreshold 0 "Test.Unsorted" "test.UnsortedSchema" unsortedEx uProtos uTypes with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [fast unsorted emit]: {e}")
  assertTrue "fast.unsorted.falls_back_to_rfl" (!containsSubstr unsortedCode fastProofHelpersDelimiter)
  assertTrue "fast.unsorted.has_lib_thm" (containsSubstr unsortedCode "theorem library_matches_ir :")
  let (confProtos, confTypes) ← match lowerIrToSchema conformanceLib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"FAIL [fast conf]: {e}")
  let confFast ← match emitIrConformanceModule "Test.Conf" "test.ConfSchema" conformanceLib confProtos confTypes with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [fast conf emit]: {e}")
  assertTrue "fast.conf.uses_helpers" (containsSubstr confFast fastProofHelpersDelimiter)
  assertTrue "fast.conf.has_type_env_aux" (containsSubstr confFast "private theorem _irc_te_aux_0")
  IO.println "OK: SchemaTest validated and lowered all 5 real in-tree fidlc JSON goldens"

def emitGoldenDecodersFixtures (echoPath examplesPath unknownPath outDir : String) : IO Unit := do
  IO.FS.createDirAll (System.FilePath.mk outDir)
  let nsPfx := "FidlGen.SchemaGoldenTest"
  let modPfx := "tools.fidl.fidlgen_curry.schema.golden_decoders"
  emitGoldenDecodersPair outDir "Echo" nsPfx modPfx (← parseGoldenFile "echo" echoPath)
  emitGoldenDecodersPair outDir "Examples" nsPfx modPfx (← parseGoldenFile "fuchsia.examples" examplesPath)
  emitGoldenDecodersPair outDir "Unknown" nsPfx modPfx (← parseGoldenFile "fuchsia.unknown" unknownPath)
  emitGoldenDecodersPair outDir "BinderShadow" nsPfx modPfx binderShadowAndHandleLib

def emitFastIrConformanceFixture (irPath ns schemaMod outPath : String) : IO Unit := do
  let lib ← parseGoldenFile "fast-ir" irPath
  let (protos, types) ← match lowerIrToSchema lib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"FAIL [emit fast-ir]: lowerIrToSchema failed: {e}")
  let code ← match emitIrConformanceModuleWithThreshold 0 ns schemaMod lib protos types with
    | .ok c => pure c
    | .error e => throw (IO.userError s!"FAIL [emit fast-ir]: emit failed: {e}")
  assertTrue "emit_fast_ir.uses_helpers" (containsSubstr code fastProofHelpersDelimiter)
  if let some parent := (System.FilePath.mk outPath).parent then
    IO.FS.createDirAll parent
  IO.FS.writeFile (System.FilePath.mk outPath) code

end FidlgenCurry.SchemaTest

def main (args : List String) : IO Unit := do
  match args with
  | ["--emit-golden-decoders", echoPath, examplesPath, unknownPath, outDir] =>
    FidlgenCurry.SchemaTest.emitGoldenDecodersFixtures echoPath examplesPath unknownPath outDir
  | ["--emit-fast-ir-conformance", irPath, ns, schemaMod, outPath] =>
    FidlgenCurry.SchemaTest.emitFastIrConformanceFixture irPath ns schemaMod outPath
  | [echoPath, examplesPath, ioPath, unknownPath, conformancePath] =>
    FidlgenCurry.SchemaTest.runTests
    FidlgenCurry.SchemaTest.checkRealGoldens
      echoPath examplesPath ioPath unknownPath conformancePath
    IO.println "OK: SchemaTest passed all unified-naming, @discoverable, and fail-closed emitter assertions"
  | _ =>
    throw (IO.userError s!"SchemaTest: expected 5 fidlc JSON golden paths (or --emit-golden-decoders <echo> <examples> <unknown> <out_dir>), got {args.length}")
