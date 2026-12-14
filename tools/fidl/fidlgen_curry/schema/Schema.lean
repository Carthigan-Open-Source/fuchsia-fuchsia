/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Emitter for declarative Lean schema modules (untrusted tooling, `role = "proof"`).

The generated module contains **definitions only** (zero theorems, zero
tactics): one `FidlType` per named struct/table/union, one `FidlMethod` per
protocol method, one `FidlProtocol` per protocol, and the `protocols` / `types`
summary lists. It imports only `//sdk/vx/tcb/fidl:schema` and compiles as a
`role = "spec"` module, while all generic wire semantics (`decodeValue`,
`decodeTransactionalMsg`, transactional framing) come from the trusted TCB
decoder in `Sdk.Vx.Tcb.Fidl.Schema` (and the reference spec encoder in
`Sdk.Vx.Specs.Fidl.Encoder`).
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Common
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.EmitSchema

open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.Lower (mapE collectTypeRefNames collectTypeEnvChecked stringsDistinct)
open FidlgenCurry.EmitCommon
open Sdk.Vx.Tcb.Fidl.Schema

/-- Strip surrounding Lean guillemets (`«foo»` -> `foo`) to obtain the underlying `Lean.Name` string. -/
def stripGuillemets (s : String) : String :=
  match s.toList with
  | '«' :: rest =>
    match rest.reverse with
    | '»' :: mid => String.ofList mid.reverse
    | _ => s
  | _ => s

/-- Top-level identifiers reserved inside a generated `Schema.lean` namespace (fixed summary
    definitions, core Lean types/constants referenced unqualified, and symbols opened from
    `Sdk.Vx.Tcb.Fidl.Schema`). In Lean 4, `«protocols»` and `protocols` denote the exact same
    `Lean.Name`, so colliding declaration names must be renamed rather than only guillemet-escaped. -/
def schemaReservedNames : List String :=
  [ "libraryName", "protocols", "types", "typeEnv",
    "String", "List", "Prod", "Option", "some", "none",
    "Nat", "Bool", "true", "false", "BitVec", "UInt32", "Unit", "Byte",
    "ZxHandle", "ZxObjType", "ZxRights", "ZxHandleInfo",
    "ZX_OBJ_TYPE_NONE", "ZX_OBJ_TYPE_CHANNEL",
    "ZX_RIGHT_NONE", "ZX_RIGHT_SAME_RIGHTS", "ZX_DEFAULT_CHANNEL_RIGHTS", "hasRights",
    "SchemaError", "FuelError", "EvalError", "liftSchemaExcept", "refUnfoldFuel",
    "FidlPrimType", "FidlHandleSpec", "FidlType", "FidlField",
    "FidlTableField", "FidlUnionVariant", "FidlTypeEnv", "FidlOpenness",
    "FidlMethodKind", "FidlMethod", "FidlProtocol", "FidlHandle", "FidlUnknownEnvelope",
    "FidlValue", "FidlTableEntryValue", "InlineDecoder", "MsgDirection",
    "TransactionalMsg",
    "handleAbsent", "handlePresent",
    "envelopeFlagOutOfLine", "envelopeFlagInline", "maxEnvelopeBytes",
    "maxEnvelopeHandles", "maxOolDepth", "frameworkErrUnknownMethod",
    "exceedsMaxLen", "lookupTypeEnv",
    "checkHandleSpec", "updateHandleRights",
    "strictEnumOk", "strictBitsOk", "findUnionVariant",
    "closeUnknownEnvelopeHandles", "decodeUnknownEnvelope",
    "decodeSeqElems", "decodeEnvelopeWith", "decodePrim", "decodeTableSlotsWith",
    "decodeInlineStep", "decodeRefAtDepth",
    "boundedDecodeInlineAtDepth", "boundedDecodeInline", "boundedDecodeValue",
    "decodeInline", "decodeValue",
    "containsHandleStep", "containsHandleRef",
    "decodeValueWithResource",
    "boundedDecodeTransactionalMsg", "decodeTransactionalMsg" ]

/-- Render an arbitrary FIDL name component into a non-colliding `Schema.lean` definition identifier. -/
def schemaDefIdent (s : String) : String :=
  let base := leanIdent s
  let raw := stripGuillemets base
  if schemaReservedNames.contains raw then leanIdent (raw ++ "_decl")
  else base

/-- Lean definition name of a named type. -/
def typeDefName (qualified : String) : String := schemaDefIdent (short qualified)

/-- Lean definition name of a protocol. -/
def protoDefName (qualified : String) : String := schemaDefIdent (short qualified)

/-- Lean definition name of a protocol method. -/
def methodDefName (protoQualified : String) (method : String) : String :=
  schemaDefIdent (short protoQualified ++ "_" ++ method)

/-- Fail-closed rendering of a method payload, referencing the named type definition when
    the IR payload is a non-nullable identifier of a generated named type. -/
def payloadLitChecked (types : List (String × FidlType)) (ir : Option IrType)
    (lowered : Option FidlType) : Except String String :=
  match ir, lowered with
  | some (.identifier n false _), some t =>
    if types.any (·.1 == n) then .ok s!"(some {typeDefName n})"
    else do
      let tl ← typeLitChecked emitFuel (some 2) t
      return s!"(some {tl})"
  | _, some t => do
    let tl ← typeLitChecked emitFuel (some 2) t
    return s!"(some {tl})"
  | _, none => .ok "none"

/-- Human-readable method kind. -/
def methodKindDoc (m : FidlMethod) : String :=
  let strictness := if m.strict then "strict" else "flexible"
  let kind :=
    if m.hasRequest && m.hasResponse then "two-way"
    else if m.hasRequest then "one-way"
    else "event"
  s!"{strictness} {kind}"

/-- Fail-closed rendering of one `FidlMethod` definition. -/
def methodDefChecked (types : List (String × FidlType)) (protoName : String) (irm : IrMethod)
    (m : FidlMethod) : Except String String := do
  let kindLit ← match m.kind with
    | .oneWay req => do
      let reqLit ← payloadLitChecked types irm.requestPayload req
      pure s!".oneWay {reqLit}"
    | .twoWay req resp => do
      let reqLit ← payloadLitChecked types irm.requestPayload req
      let respLit ← payloadLitChecked types irm.responsePayload resp
      pure s!".twoWay {reqLit} {respLit}"
    | .event resp => do
      let respLit ← payloadLitChecked types irm.responsePayload resp
      pure s!".event {respLit}"
  return (
    s!"/-- `{protoName}.{m.name}` ({methodKindDoc m}, ordinal `{hex m.ordinal.toNat}`). -/\n" ++
    s!"def {methodDefName protoName m.name} : FidlMethod := \{\n" ++
    s!"  name := {leanStr m.name}\n" ++
    s!"  ordinal := {leanBv 64 m.ordinal.toNat}\n" ++
    s!"  strict := {leanBool m.strict}\n" ++
    s!"  kind := {kindLit}\n" ++
    "}\n"
  )

/-- Fail-closed rendering of one protocol (its methods followed by `FidlProtocol`). -/
def protocolDefsChecked (types : List (String × FidlType)) (irp : IrProtocol) (p : FidlProtocol) :
    Except String String := do
  if irp.methods.length != p.methods.length then
    throw s!"protocol '{p.name}': IR method count {irp.methods.length} != lowered {p.methods.length}"
  let methods ← mapE (fun (irm, m) => methodDefChecked types p.name irm m) (irp.methods.zip p.methods)
  let methodNames := p.methods.map (fun m => methodDefName p.name m.name)
  return (
    String.intercalate "\n" methods ++ "\n" ++
    s!"/-- Protocol `{p.name}`. -/\n" ++
    s!"def {protoDefName p.name} : FidlProtocol := \{\n" ++
    s!"  name := {leanStr p.name}\n" ++
    s!"  methods := [{String.intercalate ", " methodNames}]\n" ++
    s!"  openness := {opennessLit p.openness}\n" ++
    "}\n"
  )

/-- Fail-closed emitter for the complete declarative Lean schema module. -/
def emitSchemaModuleChecked (ns : String) (lib : IrLibrary) (protos : List FidlProtocol)
    (types : List (String × FidlType)) : Except String String := do
  if lib.protocols.length != protos.length then
    throw s!"library '{lib.name}': IR protocol count {lib.protocols.length} != lowered {protos.length}"
  let header :=
    "/-\n" ++
    s!"Declarative FIDL v2 schema for library `{lib.name}`.\n\n" ++
    "GENERATED by `//tools/fidl/fidlgen_curry` at Bazel build time. DO NOT EDIT.\n" ++
    "Definitions only (`role = \"spec\"`: zero theorems, zero tactics); semantics are given by the\n" ++
    s!"trusted generic interpreter in `{TcbPaths.fidlSchemaNs}`.\n" ++
    "-/\n" ++
    s!"import {TcbPaths.fidlSchemaModule}\n\n" ++
    s!"namespace {ns}\n\n" ++
    s!"open {TcbPaths.fidlSchemaNs}\n\n" ++
    s!"/-- FIDL library name. -/\ndef libraryName : String := {leanStr lib.name}\n\n"
  let typeDefs ← mapE (fun (n, t) => do
    let tl ← typeLitChecked emitFuel (some 1) t
    return s!"/-- `{n}`. -/\ndef {typeDefName n} : FidlType :=\n  {tl}\n") types
  let protoDefs ← mapE (fun (irp, p) => protocolDefsChecked types irp p) (lib.protocols.zip protos)
  let env ← collectTypeEnvChecked lib protos types
  let allRefs :=
    types.flatMap (fun (_, t) => collectTypeRefNames t) ++
    protos.flatMap (fun p => p.methods.flatMap (fun m =>
      (m.requestType.toList ++ m.responseType.toList).flatMap collectTypeRefNames))
  for rname in allRefs do
    if !env.any (·.1 == rname) then
      throw s!"library '{lib.name}': unresolved recursive FidlType.ref '{rname}'"
  let fixedDefNames : List String :=
    ["libraryName", "protocols", "types"] ++ (if env.isEmpty then [] else ["typeEnv"])
  let declDefNames : List String :=
    types.map (fun (n, _) => stripGuillemets (typeDefName n)) ++
    protos.flatMap (fun p =>
      stripGuillemets (protoDefName p.name) ::
      p.methods.map (fun m => stripGuillemets (methodDefName p.name m.name)))
  if !stringsDistinct (fixedDefNames ++ declDefNames) then
    throw s!"library '{lib.name}': colliding Lean definition names in generated Schema module"
  let envDef ←
    if env.isEmpty then .ok ""
    else do
      let entries ← mapE (fun (n, t) =>
        if types.any (fun (tn, _) => tn == n) then
          .ok s!"({leanStr n}, {typeDefName n})"
        else do
          let tl ← typeLitChecked emitFuel (some 2) t
          pure s!"({leanStr n}, {tl})") env
      pure ("\n/-- Type environment resolving recursive `FidlType.ref` descriptors in this library. -/\n" ++
        "def typeEnv : FidlTypeEnv := " ++ listLit (some 0) entries ++ "\n")
  let summary :=
    "/-- All protocols of this library. -/\n" ++
    s!"def protocols : List FidlProtocol := [{String.intercalate ", " (protos.map (fun p => protoDefName p.name))}]\n\n" ++
    "/-- All named struct, table, and union types of this library. -/\n" ++
    "def types : List (String × FidlType) := [" ++
    String.intercalate ", " (types.map (fun (n, _) => s!"({leanStr n}, {typeDefName n})")) ++ "]\n" ++
    envDef
  return (
    header ++
    String.intercalate "\n" typeDefs ++ "\n" ++
    String.intercalate "\n" protoDefs ++ "\n" ++
    summary ++ "\n" ++
    s!"end {ns}\n"
  )

end FidlgenCurry.EmitSchema
