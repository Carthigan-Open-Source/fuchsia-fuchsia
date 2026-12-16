/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Untrusted emitter for build-time typed Lean 4 protocol ADTs and strict FIDL v2
decoders (`role = "proof"` tooling; the emitted module is pure definitions only
and compiled as `role = "spec"`).

Given a compiled fidlc `*.fidl.json` IR and its lowered `FidlProtocol` / `FidlType`
schema (`EmitSchema`), this emitter generates a standalone, human-readable,
definitions-only Lean 4 module (zero theorems, zero tactics, zero proof-library
imports, `-DwarningAsError=true`) importing only trusted modules
(`Sdk.Vx.Tcb.Fidl.Wire`, `Sdk.Vx.Tcb.Fidl.Schema`,
`Sdk.Vx.Tcb.Fidl.Persist`, and the sibling generated `Schema.lean`):

* **Discoverable protocol wire-name constants** (read directly from
  `IrProtocol.discoverableName`, with optional `discoverables` override support):
  `def <proto>ProtocolName : List Byte := stringToWireBytes "<library>.<Proto>"`
* **Typed enums & bits**:
  - Strict enums: `inductive <Enum>` with `toPrim`, `ofPrim?`, `ofFidlValue?`
    (rejecting unknown discriminants).
  - Flexible enums: `inductive <Enum>` with known variants + `| unknown (raw : BitVec W)`,
    `toPrim`, `ofPrim`, `ofPrim?`, `ofFidlValue?`.
  - Strict & flexible bits: `structure <Bits>` with `mask`, member constants,
    `toPrim`, `ofPrim?` (plus `ofPrim` when flexible), `ofFidlValue?`.
* **Typed structs, tables, and unions** (topologically ordered, failing closed on
  cycles, with `deriving DecidableEq, Repr` and total `ofFidlValue? : FidlValue -> Option T`
  extractors). Result unions (`isResult = true`) unwrap private success structs into
  `| ok ... | err ... | frameworkErr (code : BitVec 32)`.
* **RFC-0120 persistence decoders** (`decodePersisted<Type>`) for every emitted
  handle-free non-result struct, table, and union value type.
* **Per-method request/response/event structures & decoders** and
  **protocol-level request/reply sum types & dispatchers**.

Fail-closed (`emitSpecDecodersModuleChecked : ... -> Except String String`): rejects
exhausted fuel, unknown primitive/internal subtypes, invalid enum/bits literals,
unknown or cross-library compound declarations, cyclic compound dependencies, and
IR/lowered count mismatches. Every traversal is structurally recursive on explicit
fuel or lists.

### Current Limitations
* **Acyclic compound declarations only:** Recursive libraries (such as
  `test.anonymous`'s `Expression` or recursive conformance unions/tables) fail
  closed in `topoSortCompoundsChecked` (`"cyclic compound declaration dependency"`),
  so `emit_decoders = True` is limited to acyclic libraries.
* **Typed projection layer not yet verified against `Schema.lean`:** Wire-format
  validity comes strictly from `Sdk.Vx.Tcb.Fidl.Schema` and
  `Sdk.Vx.Tcb.Fidl.Persist`, whereas the generated ADT projections
  (`ofFidlValue?`, enum/bits/field/ordinal/direction mappings) are not yet
  formally checked against `Schema.lean`.
* **Handle erasure in typed ADTs:** `Detail.decHandle?` currently maps handles to
  `Unit` (adequate for count-only decoders, which synthesize placeholder handles;
  specs that need handle identity should use `Schema.lean` directly until typed
  ADTs carry `FidlHandle` values).
-/
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Common
import tools.fidl.fidlgen_curry.schema.Schema
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.EmitSpecDecoders

open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.Lower (mapE)
open FidlgenCurry.EmitCommon
open FidlgenCurry.EmitSchema (typeDefName methodDefName stripGuillemets)
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Canonical Lean Identifier & Naming Helpers (`EmitCommon` / `Names`) -/

/-- Canonical Lean 4 reserved words & command/tactic keywords requiring guillemet escaping. -/
abbrev specLeanKeywords : List String := EmitCommon.leanKeywords

/-- Sanitize an arbitrary identifier into a valid Lean 4 identifier (reusing `EmitCommon.leanIdent`). -/
abbrev specLeanIdent : String → String := EmitCommon.leanIdent

/-- Convert `snake_case`, `UPPER_SNAKE_CASE`, acronyms, or `UpperCamelCase` into idiomatic
    `lowerCamelCase` (unsanitized, falling back to `"v"` and prefixing `"v"` on leading digits). -/
def toLowerCamelRaw (s : String) : String :=
  FidlgenCurry.Codegen.Rust.Names.toLowerCamelCase s "v" "v"

/-- Sanitized `lowerCamelCase` Lean identifier for fields, variants, and constructors. -/
def lowerCamelIdent (s : String) : String :=
  leanIdent (toLowerCamelRaw s)

/-- Disambiguate a candidate Lean identifier `cand` against `takenRaw` (raw `Lean.Name`
    strings with guillemets stripped), returning `(chosenIdent, updatedTakenRaw)`. -/
def freshIdent (takenRaw : List String) (cand : String) : String × List String :=
  let raw0 := stripGuillemets cand
  if !takenRaw.contains raw0 then
    (cand, raw0 :: takenRaw)
  else
    let c0 := leanIdent (raw0 ++ "_")
    let r0 := stripGuillemets c0
    if !takenRaw.contains r0 then
      (c0, r0 :: takenRaw)
    else
      let rec go (idx : Nat) : Nat → String × List String
        | 0 => (c0, r0 :: takenRaw)
        | fuel + 1 =>
          let ci := leanIdent (raw0 ++ s!"_{idx}")
          let ri := stripGuillemets ci
          if !takenRaw.contains ri then
            (ci, ri :: takenRaw)
          else
            go (idx + 1) fuel
      go 1 (takenRaw.length + 2)

/-- Choose a non-colliding fallback constructor name for unknown flexible enum/union values. -/
def chooseUnknownCtor (takenRaw : List String) : String :=
  if !takenRaw.contains "unknown" then "unknown"
  else if !takenRaw.contains "unknownVariant" then "unknownVariant"
  else (freshIdent takenRaw "unknownVariant").1

/-- Sanitized `lowerCamelCase` Lean identifier for a single struct field inside a transactional
    request/response/event struct (avoiding clash with `txid` and `mk`). -/
def methodFieldIdent (s : String) : String :=
  (freshIdent ["txid", "mk"] (lowerCamelIdent s)).1

/-- Base sanitized Lean type name for a named FIDL declaration (`fuchsia.paver/Configuration` -> `Configuration`). -/
def declTypeName (qualified : String) : String :=
  leanIdent (short qualified)

/-- Indent every line by `n` two-space levels. -/
def ind (n : Nat) : String := String.ofList (List.replicate (2 * n) ' ')

/-! ### Primitive & Self-Contained Handle ABI Mappings (Fail-Closed) -/

/-- Bit width, `FidlValue` constructor name, and `Detail.dec*` extractor for a FIDL
    primitive subtype (fail-closed on unsupported subtypes). -/
def primInfoChecked : String → Except String (Nat × String × String)
  | "bool" => .ok (1, "bool", "Detail.decBool?")
  | "int8" => .ok (8, "int8", "Detail.decInt8?")
  | "uint8" => .ok (8, "uint8", "Detail.decUint8?")
  | "int16" => .ok (16, "int16", "Detail.decInt16?")
  | "uint16" => .ok (16, "uint16", "Detail.decUint16?")
  | "int32" => .ok (32, "int32", "Detail.decInt32?")
  | "uint32" => .ok (32, "uint32", "Detail.decUint32?")
  | "int64" => .ok (64, "int64", "Detail.decInt64?")
  | "uint64" => .ok (64, "uint64", "Detail.decUint64?")
  | "float32" => .ok (32, "float32", "Detail.decFloat32?")
  | "float64" => .ok (64, "float64", "Detail.decFloat64?")
  | s => .error s!"unsupported primitive subtype '{s}'"

/-- Lean type string of a FIDL primitive subtype (fail-closed on unsupported subtypes). -/
def primLeanTypeChecked : String → Except String String
  | "bool" => .ok "Bool"
  | "int8" | "uint8" => .ok "BitVec 8"
  | "int16" | "uint16" => .ok "BitVec 16"
  | "int32" | "uint32" | "float32" => .ok "BitVec 32"
  | "int64" | "uint64" | "float64" => .ok "BitVec 64"
  | s => .error s!"unsupported primitive subtype '{s}'"

/-- Parse a decimal integer string (possibly negative when `isSigned = true`) into its exact
    in-range `w`-bit two's-complement unsigned `Nat` (`< 2^w`), failing closed on non-numeric
    strings or out-of-range values without modulo wrapping. -/
def parseBvNatChecked (isSigned : Bool) (w : Nat) (s : String) : Except String Nat :=
  let modulus := 2 ^ w
  if isSigned then
    let half := 2 ^ (w - 1)
    if s.startsWith "-" then
      match (s.drop 1).toString.toNat? with
      | some mag =>
        if 1 ≤ mag && mag ≤ half then .ok (modulus - mag)
        else .error s!"signed integer literal '{s}' out of {w}-bit range"
      | none => .error s!"invalid integer literal '{s}'"
    else
      match s.toNat? with
      | some n =>
        if n < half then .ok n
        else .error s!"signed integer literal '{s}' out of {w}-bit range"
      | none => .error s!"invalid integer literal '{s}'"
  else
    if s.startsWith "-" then
      .error s!"negative integer literal '{s}' out of {w}-bit unsigned range"
    else
      match s.toNat? with
      | some n =>
        if n < modulus then .ok n
        else .error s!"unsigned integer literal '{s}' out of {w}-bit range"
      | none => .error s!"invalid integer literal '{s}'"

/-- Render a self-contained canonical `FidlHandle` literal (`BitVec 32` numeric fields)
    satisfying `spec` (`objType` and `rights`) without external Zircon constants. -/
def canonicalHandleExpr (spec : FidlHandleSpec) : String :=
  s!"\{ handle := 0#32, objType := {spec.objType.toNat}#32, rights := {leanBv 32 spec.rights.toNat} }"

/-! ### Declaration Classification, Collision Guards & Dependency Analysis -/

/-- Collect all identifier declaration names referenced inside an `IrType`. -/
def collectTypeRefs : Nat → IrType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .identifier n _ _ => [n]
    | .vector e _ _ _ => collectTypeRefs fuel e
    | .array e _ _ => collectTypeRefs fuel e
    | _ => []

/-- Deduplicate a list of strings, preserving first occurrence order. -/
def dedupStrs : List String → List String → List String
  | [], _ => []
  | s :: rest, seen =>
    if seen.contains s then dedupStrs rest seen
    else s :: dedupStrs rest (s :: seen)

/-- Extract the library prefix of a qualified FIDL identifier (`"a.b/Name"` -> `"a.b"`). -/
def declLibPrefix (qualified : String) : String :=
  match qualified.splitOn "/" with
  | libPfx :: _ :: _ => libPfx
  | _ => ""

/-- Look up `name` in `lib`, failing closed if `name` is unknown OR if `name` resolves to an
    external cross-library non-protocol declaration (for which no Lean ADT is emitted in this
    standalone `Decoders` module). External protocol endpoints remain valid (`Unit` / `Option Unit`). -/
def lookupDecoderDeclChecked (lib : IrLibrary) (name : String) : Except String IrDecl :=
  match lib.lookup name with
  | none => .error s!"unknown declaration '{name}'"
  | some (.protocol p) => .ok (.protocol p)
  | some decl =>
    let pfx := declLibPrefix name
    if (!pfx.isEmpty && pfx != lib.name) || (lib.lookupLocal name).isNone then
      .error s!"cross-library declaration '{name}' is not emitted in standalone Decoders module for '{lib.name}'"
    else
      .ok decl

/-- Precomputed wrapper classification and top-level type-name disambiguation for an `IrLibrary`. -/
structure DeclAnalysis where
  /-- Structs used ONLY as top-level method request/response payloads (inlined into
      `<Proto><Method>{Request,Response,Event}`). -/
  privateMethodStructs : List String
  /-- Anonymous tables used ONLY as a matching top-level method request/response payload
      (inlined into that method direction structure alongside `txid`). -/
  privateMethodTables : List String
  /-- Structs used ONLY as ordinal-1 success payloads of `isResult = true` unions
      (inlined into `| ok ...`). -/
  privateResultOkStructs : List String
  /-- Disambiguated Lean type names `(qualifiedName, leanIdent)` for declarations whose default
      `declTypeName` would collide with a generated protocol/method type or reserved name. -/
  renamedDecls : List (String × String) := []
  /-- Reserved raw top-level names in `<decodersNs>` (types, protocol decoders, and module defs). -/
  takenTopRaw : List String := []

/-- Resolved Lean type name for a local FIDL declaration under `analysis`. -/
def DeclAnalysis.typeNameOf (analysis : DeclAnalysis) (qualified : String) : String :=
  match analysis.renamedDecls.find? (·.1 == qualified) with
  | some (_, tn) => tn
  | none => declTypeName qualified

/-- Analyze struct/table/union usage across `lib` so private protocol/result wrappers are
    inlined cleanly and any emitted declaration (such as an anonymous method-payload union
    `SvcFooRequest`) whose name would collide with `<Proto><Method>{Request,Response,Event}`
    or `<Proto>{Request,Reply}` is deterministically renamed (`*Payload`). -/
def analyzeDecls (lib : IrLibrary) (discoverables : List (String × String) := []) : DeclAnalysis :=
  let isStructName (n : String) : Bool :=
    match lib.lookupLocal n with
    | some (.struct _) => true
    | _ => false
  let isTableName (n : String) : Bool :=
    match lib.lookupLocal n with
    | some (.table _) => true
    | _ => false
  let methodTop :=
    dedupStrs (lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
      let req := match m.requestPayload with
        | some (.identifier n false _) => if isStructName n then [n] else []
        | _ => []
      let resp := match m.responsePayload with
        | some (.identifier n false _) => if isStructName n then [n] else []
        | _ => []
      req ++ resp))) []
  let methodTopTables :=
    dedupStrs (lib.protocols.flatMap (fun p =>
      let protoShort := short p.name
      p.methods.flatMap (fun m =>
        let reqStruct := leanIdent (protoShort ++ m.name ++ "Request")
        let respSuffix := if m.hasRequest then "Response" else "Event"
        let respStruct := leanIdent (protoShort ++ m.name ++ respSuffix)
        let req := match m.requestPayload with
          | some (.identifier n false _) =>
            if isTableName n && declTypeName n == reqStruct then [n] else []
          | _ => []
        let resp := match m.responsePayload with
          | some (.identifier n false _) =>
            if isTableName n && declTypeName n == respStruct then [n] else []
          | _ => []
        req ++ resp))) []
  -- Tables used as a top-level payload of a DIFFERENT method direction cannot be private to one struct.
  let nonMatchingMethodTables :=
    dedupStrs (lib.protocols.flatMap (fun p =>
      let protoShort := short p.name
      p.methods.flatMap (fun m =>
        let reqStruct := leanIdent (protoShort ++ m.name ++ "Request")
        let respSuffix := if m.hasRequest then "Response" else "Event"
        let respStruct := leanIdent (protoShort ++ m.name ++ respSuffix)
        let req := match m.requestPayload with
          | some (.identifier n false _) =>
            if isTableName n && declTypeName n != reqStruct then [n] else []
          | _ => []
        let resp := match m.responsePayload with
          | some (.identifier n false _) =>
            if isTableName n && declTypeName n != respStruct then [n] else []
          | _ => []
        req ++ resp))) []
  let nonTopMethodRefs :=
    dedupStrs (lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
      let nonTop (pay : Option IrType) : List String :=
        match pay with
        | none => []
        | some (.identifier _ false _) => []
        | some ty => collectTypeRefs emitFuel ty
      nonTop m.requestPayload ++ nonTop m.responsePayload))) []
  let resultOk :=
    dedupStrs (lib.unions.flatMap (fun u =>
      if !u.isResult then []
      else u.members.flatMap (fun m =>
        if m.ordinal == 1 then
          match m.type with
          | .identifier n false _ => if isStructName n then [n] else []
          | _ => []
        else []))) []
  let nested :=
    dedupStrs (
      nonTopMethodRefs ++
      lib.structs.flatMap (fun s => s.members.flatMap (fun m => collectTypeRefs emitFuel m.type)) ++
      lib.tables.flatMap (fun t => t.members.flatMap (fun m => collectTypeRefs emitFuel m.type)) ++
      lib.unions.flatMap (fun u => u.members.flatMap (fun m =>
        if u.isResult && m.ordinal == 1 then
          match m.type with
          | .identifier n false _ => if isStructName n then [] else collectTypeRefs emitFuel m.type
          | _ => collectTypeRefs emitFuel m.type
        else collectTypeRefs emitFuel m.type))) []
  let privMethod := methodTop.filter (fun n => !nested.contains n && !resultOk.contains n)
  let privMethodTables := methodTopTables.filter (fun n =>
    !nested.contains n && !resultOk.contains n && !nonMatchingMethodTables.contains n)
  let privOk := resultOk.filter (fun n => !nested.contains n && !methodTop.contains n)
  let baseReservedRaw : List String :=
    [ "Detail", "Byte", "stringToWireBytes", "msgOrdinal?",
      "FidlHandle", "FidlValue", "SchemaError", "FuelError", "EvalError",
      "FidlTypeEnv", "liftSchemaExcept",
      "decodeTransactionalMsg", "decodePersisted",
      "BitVec", "Bool", "Nat", "Option", "List", "Unit", "Except",
      "some", "none", "true", "false" ]
  let protoReservedRaw : List String :=
    lib.protocols.flatMap fun p =>
      let protoShort := short p.name
      let wireConst :=
        match discoverables.find? (·.1 == p.name) with
        | some (_, _) => [stripGuillemets (leanIdent (toLowerCamelRaw protoShort ++ "ProtocolName"))]
        | none =>
          match p.discoverableName with
          | some _ => [stripGuillemets (leanIdent (toLowerCamelRaw protoShort ++ "ProtocolName"))]
          | none => []
      let mSyms := p.methods.flatMap fun m =>
        let reqSyms :=
          if m.hasRequest then
            [ stripGuillemets (leanIdent (protoShort ++ m.name ++ "Request")),
              stripGuillemets (leanIdent ("decode" ++ protoShort ++ m.name ++ "Request")),
              stripGuillemets (leanIdent ("decode" ++ protoShort ++ m.name ++ "RequestWithHandles")) ]
          else []
        let respSuffix := if m.hasRequest then "Response" else "Event"
        let respSyms :=
          if m.hasResponse then
            [ stripGuillemets (leanIdent (protoShort ++ m.name ++ respSuffix)),
              stripGuillemets (leanIdent ("decode" ++ protoShort ++ m.name ++ respSuffix)),
              stripGuillemets (leanIdent ("decode" ++ protoShort ++ m.name ++ respSuffix ++ "WithHandles")) ]
          else []
        reqSyms ++ respSyms
      let reqSumSyms :=
        if p.methods.any (·.hasRequest) then
          [ stripGuillemets (leanIdent (protoShort ++ "Request")),
            stripGuillemets (leanIdent ("decode" ++ protoShort ++ "Request")),
            stripGuillemets (leanIdent ("decode" ++ protoShort ++ "RequestWithHandles")) ]
        else []
      let respSumSyms :=
        if p.methods.any (·.hasResponse) then
          [ stripGuillemets (leanIdent (protoShort ++ "Reply")),
            stripGuillemets (leanIdent ("decode" ++ protoShort ++ "Reply")),
            stripGuillemets (leanIdent ("decode" ++ protoShort ++ "ReplyWithHandles")) ]
        else []
      wireConst ++ mSyms ++ reqSumSyms ++ respSumSyms
  let emittedDeclNames : List String :=
    lib.enums.map (·.name) ++
    lib.bits.map (·.name) ++
    (lib.structs.filter (fun s => !privMethod.contains s.name && !privOk.contains s.name)).map (·.name) ++
    (lib.tables.filter (fun tb => !privMethodTables.contains tb.name)).map (·.name) ++
    lib.unions.map (·.name)
  let initTaken := dedupStrs (baseReservedRaw ++ protoReservedRaw) []
  let (renamedRev, finalTaken) := emittedDeclNames.foldl
    (fun (acc : List (String × String) × List String) qn =>
      let (ren, taken) := acc
      let base := declTypeName qn
      let raw := stripGuillemets base
      if !taken.contains raw then
        (ren, raw :: taken)
      else
        let payloadCand := leanIdent (raw ++ "Payload")
        let (chosen, taken') := freshIdent taken payloadCand
        ((qn, chosen) :: ren, taken'))
    ([], initTaken)
  { privateMethodStructs := privMethod
    privateMethodTables := privMethodTables
    privateResultOkStructs := privOk
    renamedDecls := renamedRev.reverse
    takenTopRaw := finalTaken }

/-- Named compound declaration (struct, table, or union) scheduled for emission. -/
inductive CompoundDecl where
  | struct (s : IrStruct)
  | table (t : IrTable)
  | union (u : IrUnion)

def CompoundDecl.name : CompoundDecl → String
  | .struct s => s.name
  | .table t => t.name
  | .union u => u.name

/-- Direct compound-declaration dependencies of a `CompoundDecl`. -/
def compoundDeps (lib : IrLibrary) (analysis : DeclAnalysis) (d : CompoundDecl) : List String :=
  match d with
  | .struct s => s.members.flatMap (fun m => collectTypeRefs emitFuel m.type)
  | .table t => t.members.flatMap (fun m => collectTypeRefs emitFuel m.type)
  | .union u =>
    u.members.flatMap (fun m =>
      if u.isResult && m.ordinal == 1 then
        match m.type with
        | .identifier okName false _ =>
          if analysis.privateResultOkStructs.contains okName then
            match lib.lookup okName with
            | some (.struct okS) =>
              okS.members.flatMap (fun f => collectTypeRefs emitFuel f.type)
            | _ => collectTypeRefs emitFuel m.type
          else collectTypeRefs emitFuel m.type
        | _ => collectTypeRefs emitFuel m.type
      else
        collectTypeRefs emitFuel m.type)

/-- Total, fuel-bounded, fail-closed topological sort of compound declarations so every
    referenced struct/table/union is declared in Lean before any declaration that uses it.
    Recursive libraries (with cyclic compound dependencies) fail closed and are not
    currently supported by `emit_decoders = True`. -/
def topoSortCompoundsChecked (lib : IrLibrary) (analysis : DeclAnalysis)
    (decls : List CompoundDecl) : Except String (List CompoundDecl) :=
  let allNames := decls.map (·.name)
  let rec go : Nat → List CompoundDecl → List String → Except String (List CompoundDecl)
    | 0, rem, _ =>
      if rem.isEmpty then .ok []
      else .error s!"cyclic compound declaration dependency among: {String.intercalate ", " (rem.map (·.name))}"
    | fuel + 1, rem, emitted =>
      if rem.isEmpty then .ok []
      else
        let isReady (d : CompoundDecl) : Bool :=
          (compoundDeps lib analysis d).all (fun dep =>
            !allNames.contains dep || emitted.contains dep)
        let ready := rem.filter isReady
        let rest := rem.filter (fun d => !isReady d)
        if ready.isEmpty then
          .error s!"cyclic compound declaration dependency among: {String.intercalate ", " (rem.map (·.name))}"
        else do
          let tail ← go fuel rest (emitted ++ ready.map (·.name))
          return ready ++ tail
  go (decls.length + 1) decls []

/-! ### Lean Type & `FidlValue` Extractor Generation (Fail-Closed) -/

/-- Fail-closed rendering of the Lean 4 type for an `IrType` (`paren = true` wraps compound
    types so they can appear as function/constructor arguments). -/
def irLeanTypeChecked (lib : IrLibrary) (analysis : DeclAnalysis := { privateMethodStructs := [], privateMethodTables := [], privateResultOkStructs := [] }) :
    Nat → Bool → IrType → Except String String
  | 0, _, _ => .error "IR type nesting exceeded emitFuel"
  | fuel + 1, paren, t =>
    let wrap (s : String) : String := if paren then s!"({s})" else s
    match t with
    | .primitive s _ => do
      let ty ← primLeanTypeChecked s
      return if ty == "Bool" then ty else wrap ty
    | .internal s _ =>
      if s == "framework_error" then .ok (wrap "BitVec 32")
      else .error s!"unsupported internal subtype '{s}'"
    | .string _ false _ => .ok (wrap "List Byte")
    | .string _ true _ => .ok (wrap "Option (List Byte)")
    | .handle _ _ _ false _ => .ok "Unit"
    | .handle _ _ _ true _ => .ok (wrap "Option Unit")
    | .endpoint _ _ false _ => .ok "Unit"
    | .endpoint _ _ true _ => .ok (wrap "Option Unit")
    | .vector elem _ false _ =>
      match elem with
      | .primitive "uint8" _ => .ok (wrap "List Byte")
      | _ => do
        let ety ← irLeanTypeChecked lib analysis fuel true elem
        return wrap s!"List {ety}"
    | .vector elem _ true _ =>
      match elem with
      | .primitive "uint8" _ => .ok (wrap "Option (List Byte)")
      | _ => do
        let ety ← irLeanTypeChecked lib analysis fuel true elem
        return wrap s!"Option (List {ety})"
    | .array elem _ _ =>
      match elem with
      | .primitive "uint8" _ => .ok (wrap "List Byte")
      | _ => do
        let ety ← irLeanTypeChecked lib analysis fuel true elem
        return wrap s!"List {ety}"
    | .identifier name nullable _ => do
      let decl ← lookupDecoderDeclChecked lib name
      if analysis.privateMethodStructs.contains name ||
         analysis.privateMethodTables.contains name ||
         analysis.privateResultOkStructs.contains name then
        .error s!"inlined declaration '{name}' cannot be referenced as a standalone type"
      else
        match decl with
        | .protocol _ => .ok (if nullable then wrap "Option Unit" else "Unit")
        | .struct _ | .union _ =>
          let tn := analysis.typeNameOf name
          .ok (if nullable then wrap s!"Option {tn}" else tn)
        | .table _ =>
          if nullable then .error s!"tables cannot be optional ('{name}')"
          else .ok (analysis.typeNameOf name)
        | .enum _ =>
          if nullable then .error s!"enums cannot be optional ('{name}')"
          else .ok (analysis.typeNameOf name)
        | .bits _ =>
          if nullable then .error s!"bits cannot be optional ('{name}')"
          else .ok (analysis.typeNameOf name)

/-- Fail-closed rendering of a Lean expression of type `FidlValue -> Option <LeanType>`
    extracting `t`. -/
def irExtractorFnChecked (lib : IrLibrary) (analysis : DeclAnalysis := { privateMethodStructs := [], privateMethodTables := [], privateResultOkStructs := [] }) :
    Nat → IrType → Except String String
  | 0, _ => .error "IR type nesting exceeded emitFuel"
  | fuel + 1, t =>
    match t with
    | .primitive s _ => do
      let (_, _, decFn) ← primInfoChecked s
      return decFn
    | .internal s _ =>
      if s == "framework_error" then .ok "Detail.decInt32?"
      else .error s!"unsupported internal subtype '{s}'"
    | .string _ false _ => .ok "Detail.decString?"
    | .string _ true _ => .ok "Detail.decOptString?"
    | .handle _ _ _ false _ => .ok "Detail.decHandle?"
    | .handle _ _ _ true _ => .ok "Detail.decOptHandle?"
    | .endpoint _ _ false _ => .ok "Detail.decHandle?"
    | .endpoint _ _ true _ => .ok "Detail.decOptHandle?"
    | .vector elem _ false _ => do
      let efn ← irExtractorFnChecked lib analysis fuel elem
      return s!"(Detail.decVector? {efn})"
    | .vector elem _ true _ => do
      let efn ← irExtractorFnChecked lib analysis fuel elem
      return s!"(Detail.decOptVector? {efn})"
    | .array elem count _ => do
      let efn ← irExtractorFnChecked lib analysis fuel elem
      return s!"(Detail.decArray? {count} {efn})"
    | .identifier name nullable _ => do
      let decl ← lookupDecoderDeclChecked lib name
      if analysis.privateMethodStructs.contains name ||
         analysis.privateMethodTables.contains name ||
         analysis.privateResultOkStructs.contains name then
        .error s!"inlined declaration '{name}' cannot be referenced as a standalone extractor"
      else
        match decl with
        | .protocol _ =>
          .ok (if nullable then "Detail.decOptHandle?" else "Detail.decHandle?")
        | .struct _ =>
          let tn := analysis.typeNameOf name
          .ok (if nullable then s!"(Detail.decBox? {tn}.ofFidlValue?)"
            else s!"{tn}.ofFidlValue?")
        | .union _ =>
          let tn := analysis.typeNameOf name
          .ok (if nullable then s!"(Detail.decOptUnion? {tn}.ofFidlValue?)"
            else s!"{tn}.ofFidlValue?")
        | .table _ =>
          if nullable then .error s!"tables cannot be optional ('{name}')"
          else .ok s!"{analysis.typeNameOf name}.ofFidlValue?"
        | .enum _ =>
          if nullable then .error s!"enums cannot be optional ('{name}')"
          else .ok s!"{analysis.typeNameOf name}.ofFidlValue?"
        | .bits _ =>
          if nullable then .error s!"bits cannot be optional ('{name}')"
          else .ok s!"{analysis.typeNameOf name}.ofFidlValue?"

/-- Fail-closed rendering of nested `match` expressions extracting a list of
    `(varName, fieldType, binderName)` bindings and evaluating `body` once all succeed. -/
def renderSeqExtractChecked (lib : IrLibrary) (analysis : DeclAnalysis) (baseInd : Nat)
    (items : List (String × IrType × String)) (body : String) : Except String String :=
  let rec go (level : Nat) : List (String × IrType × String) → Except String String
    | [] => .ok s!"{ind level}{body}"
    | (valVar, ty, bindVar) :: rest => do
      let fn ← irExtractorFnChecked lib analysis emitFuel ty
      let tail ← go (level + 1) rest
      return (
        s!"{ind level}match {fn} {valVar} with\n" ++
        s!"{ind level}| none => none\n" ++
        s!"{ind level}| some {bindVar} =>\n" ++
        tail
      )
  go baseInd items

/-! ### Static Handle Analysis for Method Directions -/

/-- Whether a lowered `FidlType` can carry handles (either via `.handle` leaves, `.ref`, or
    unknown envelopes inside flexible resource tables and unions). -/
def typeHasHandles : Nat → FidlType → Bool
  | 0, _ => true
  | fuel + 1, t =>
    match t with
    | .handle _ => true
    | .prim _ | .strictEnum _ _ | .strictBits _ _ => false
    | .string _ _ => false
    | .vector e _ _ => typeHasHandles fuel e
    | .array e _ => typeHasHandles fuel e
    | .struct _ fs _ => fs.any (fun f => typeHasHandles fuel f.ty)
    | .table fs isRes => isRes || fs.any (fun f => typeHasHandles fuel f.ty)
    | .union vs flex _ isRes => (flex && isRes) || vs.any (fun v => typeHasHandles fuel v.ty)
    | .box inner => typeHasHandles fuel inner
    | .ref _ _ _ => true

/-- Sequence `Option (List FidlHandleSpec)` across struct fields using `go` on each field type. -/
def fixedHandleSpecsFields (go : FidlType → Option (List FidlHandleSpec)) :
    List FidlField → Option (List FidlHandleSpec)
  | [] => some []
  | f :: rest =>
    match go f.ty, fixedHandleSpecsFields go rest with
    | some hs, some hs' => some (hs ++ hs')
    | _, _ => none

/-- If every valid message of type `t` carries an exact, statically known ordered list
    of non-nullable handle specs, return `some specs`; otherwise `none` (dynamic handles).
    Returns `none` for flexible (`!strict`) tables and unions and resource tables/unions
    where unknown envelopes or variants prevent a statically fixed handle count. -/
def fixedHandleSpecs : Nat → FidlType → Option (List FidlHandleSpec)
  | 0, _ => none
  | fuel + 1, t =>
    match t with
    | .prim _ | .strictEnum _ _ | .strictBits _ _ => some []
    | .string _ _ => some []
    | .handle spec => if spec.nullable then none else some [spec]
    | .vector e _ _ => if !typeHasHandles fuel e then some [] else none
    | .array e count =>
      match fixedHandleSpecs fuel e with
      | some hs => some (List.flatten (List.replicate count hs))
      | none => none
    | .struct _ fs _ => fixedHandleSpecsFields (fixedHandleSpecs fuel) fs
    | .table _ _ => none
    | .union vs flex _ isRes =>
      if !flex && !isRes && vs.all (fun v => !typeHasHandles fuel v.ty) then some [] else none
    | .box inner =>
      if !typeHasHandles fuel inner then some [] else none
    | .ref _ _ _ => none

/-- Collect all reachable `FidlHandleSpec`s in a `FidlType` (fallback for dynamic handles). -/
def allHandleSpecs : Nat → FidlType → List FidlHandleSpec
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .handle spec => [spec]
    | .prim _ | .strictEnum _ _ | .strictBits _ _ => []
    | .string _ _ => []
    | .vector e _ _ => allHandleSpecs fuel e
    | .array e _ => allHandleSpecs fuel e
    | .struct _ fs _ => fs.flatMap (fun f => allHandleSpecs fuel f.ty)
    | .table fs _ => fs.flatMap (fun f => allHandleSpecs fuel f.ty)
    | .union vs _ _ _ => vs.flatMap (fun v => allHandleSpecs fuel v.ty)
    | .box inner => allHandleSpecs fuel inner
    | .ref _ _ _ => []

/-- Handle plan for one method direction. -/
inductive HandlePlan where
  /-- Exact statically fixed sequence of `k = expected.length` handles. -/
  | exact (expected : List FidlHandleSpec)
  /-- Dynamic handle count where every reachable handle leaf shares `(rep.objType, rep.rights)`. -/
  | dynamicHomogeneous (rep : FidlHandleSpec)
  /-- Dynamic handle count with heterogeneous `(objType, rights)` specs (or cyclic `.ref` handles):
      requires caller-supplied `handles : List FidlHandle` when `handles != []`. -/
  | dynamicHeterogeneous
  deriving DecidableEq, Repr

/-- Compute the `HandlePlan` for an optional lowered method payload, requiring homogeneous
    `(objType, rights)` across all reachable handle specs before synthesizing a single
    representative `FidlHandleSpec`. -/
def planHandles : Option FidlType → HandlePlan
  | none => .exact []
  | some ty =>
    match fixedHandleSpecs emitFuel ty with
    | some hs => .exact hs
    | none =>
      if !(FidlgenCurry.Lower.collectTypeRefNames ty).isEmpty then
        .dynamicHeterogeneous
      else
        match allHandleSpecs emitFuel ty with
        | [] => .dynamicHomogeneous { objType := ZX_OBJ_TYPE_NONE, rights := ZX_RIGHT_SAME_RIGHTS, nullable := true }
        | h :: rest =>
          if rest.all (fun s => s.objType == h.objType && s.rights == h.rights) then
            .dynamicHomogeneous h
          else
            .dynamicHeterogeneous

/-! ### Enum & Bits Emission (Fail-Closed) -/

/-- Disambiguate a list of `(rawName, payload)` pairs sequentially using `freshIdent` starting
    from `reservedRaw`. -/
private def disambiguateSeq {α : Type} (reservedRaw : List String)
    (items : List (String × α)) : List (String × α) × List String :=
  let (revOut, finalTaken) := items.foldl
    (fun (acc : List (String × α) × List String) (cand, payload) =>
      let (chosen, taken') := freshIdent acc.2 cand
      ((chosen, payload) :: acc.1, taken'))
    ([], reservedRaw)
  (revOut.reverse, finalTaken)

/-- Emit a strict or flexible FIDL enum (`inductive`, `toPrim`, `ofPrim` / `ofPrim?`, `ofFidlValue?`). -/
def emitEnumChecked (analysis : DeclAnalysis) (en : IrEnum) : Except String String := do
  if en.subtype == "bool" || en.subtype == "float32" || en.subtype == "float64" then
    throw s!"enum '{en.name}': unsupported non-integer enum subtype '{en.subtype}'"
  let T := analysis.typeNameOf en.name
  let (w, valCtor, _) ← primInfoChecked en.subtype
  let isSigned := en.subtype.startsWith "int"
  let bvTy := s!"BitVec {w}"
  let rawVariants ← mapE (fun m => do
    let raw ← parseBvNatChecked isSigned w m.value
    return (lowerCamelIdent m.name, leanBv w raw)) en.members
  let enumReserved :=
    [ "toPrim", "ofPrim", "ofPrim?", "ofFidlValue?",
      "rec", "recOn", "casesOn", "noConfusion", "noConfusionType", "ctorIdx" ]
  let (variants, takenRaw) := disambiguateSeq enumReserved rawVariants
  let unkCtor := chooseUnknownCtor takenRaw
  let ctorLines :=
    variants.map (fun (cn, _) => s!"  | {cn}") ++
    (if en.strict then [] else [s!"  | {unkCtor} (raw : {bvTy})"])
  let decl :=
    s!"/-- `{en.name}` ({if en.strict then "strict" else "flexible"} `{en.subtype}` enum). -/\n" ++
    s!"inductive {T} where\n" ++
    String.intercalate "\n" ctorLines ++ "\n" ++
    "  deriving DecidableEq, Repr\n\n"
  let toPrim :=
    if en.strict && variants.isEmpty then
      s!"/-- Wire `{en.subtype}` discriminant of `{T}`. -/\n" ++
      s!"def {T}.toPrim (x : {T}) : {bvTy} := nomatch x\n\n"
    else
      let arms :=
        variants.map (fun (cn, lit) => s!"  | .{cn} => {lit}") ++
        (if en.strict then [] else [s!"  | .{unkCtor} __fidl_raw => __fidl_raw"])
      s!"/-- Wire `{en.subtype}` discriminant of `{T}`. -/\n" ++
      s!"def {T}.toPrim : {T} → {bvTy}\n" ++
      String.intercalate "\n" arms ++ "\n\n"
  let ofPrimSection :=
    if en.strict then
      if variants.isEmpty then
        s!"/-- Strict decoding of a `{en.subtype}` discriminant into `{T}`. -/\n" ++
        s!"def {T}.ofPrim? (_ : {bvTy}) : Option {T} := none\n\n"
      else
        let rec buildIfStrict : List (String × String) → String
          | [] => "none"
          | (cn, lit) :: rest =>
            s!"if __fidl_v == {lit} then some .{cn}\n  else {buildIfStrict rest}"
        s!"/-- Strict decoding of a `{en.subtype}` discriminant into `{T}` (rejects unknown values). -/\n" ++
        s!"def {T}.ofPrim? (__fidl_v : {bvTy}) : Option {T} :=\n" ++
        s!"  {buildIfStrict variants}\n\n"
    else
      let rec buildIfFlex : List (String × String) → String
        | [] => s!".{unkCtor} __fidl_v"
        | (cn, lit) :: rest =>
          s!"if __fidl_v == {lit} then .{cn}\n  else {buildIfFlex rest}"
      s!"/-- Total decoding of a `{en.subtype}` discriminant into flexible `{T}`. -/\n" ++
      s!"def {T}.ofPrim (__fidl_v : {bvTy}) : {T} :=\n" ++
      s!"  {buildIfFlex variants}\n\n" ++
      s!"/-- Option-returning view of `{T}.ofPrim` (always `some` for flexible enums). -/\n" ++
      s!"def {T}.ofPrim? (__fidl_v : {bvTy}) : Option {T} := some ({T}.ofPrim __fidl_v)\n\n"
  let ofFidlValue :=
    s!"/-- Extract `{T}` from a decoded `FidlValue`. -/\n" ++
    s!"def {T}.ofFidlValue? : FidlValue → Option {T}\n" ++
    s!"  | .{valCtor} __fidl_v => {T}.ofPrim? __fidl_v\n" ++
    "  | _ => none\n"
  return decl ++ toPrim ++ ofPrimSection ++ ofFidlValue

/-- Emit a strict or flexible FIDL bits type (`structure`, `mask`, constants, `toPrim`, `ofPrim?`, `ofFidlValue?`). -/
def emitBitsChecked (analysis : DeclAnalysis) (b : IrBits) : Except String String := do
  if b.subtype != "uint8" && b.subtype != "uint16" && b.subtype != "uint32" && b.subtype != "uint64" then
    throw s!"bits '{b.name}': unsupported non-unsigned bits subtype '{b.subtype}'"
  let T := analysis.typeNameOf b.name
  let (w, valCtor, _) ← primInfoChecked b.subtype
  if b.mask ≥ 2 ^ w then
    throw s!"bits '{b.name}': mask {b.mask} out of {w}-bit unsigned range"
  let bvTy := s!"BitVec {w}"
  let maskLit := leanBv w b.mask
  let decl :=
    s!"/-- `{b.name}` ({if b.strict then "strict" else "flexible"} `{b.subtype}` bits). -/\n" ++
    s!"structure {T} where\n" ++
    s!"  raw : {bvTy}\n" ++
    "  deriving DecidableEq, Repr\n\n" ++
    s!"/-- Valid-bits mask of `{T}`. -/\n" ++
    s!"def {T}.mask : {bvTy} := {maskLit}\n\n"
  let rawMembers ← mapE (fun m => do
    let raw ← parseBvNatChecked false w m.value
    if (raw &&& b.mask) != raw then
      throw s!"bits '{b.name}': member '{m.name}' value {raw} is not a subset of mask {b.mask}"
    return (lowerCamelIdent m.name, (m.name, leanBv w raw))) b.members
  let bitsReserved :=
    [ "mk", "raw", "mask", "toPrim", "ofPrim", "ofPrim?", "ofFidlValue?",
      "rec", "recOn", "casesOn", "noConfusion", "noConfusionType" ]
  let (members, _) := disambiguateSeq bitsReserved rawMembers
  let memberDefs := members.map fun (mn, (origName, lit)) =>
    s!"/-- `{b.name}.{origName}`. -/\ndef {T}.{mn} : {T} := \{ raw := {lit} }\n"
  let membersBlock :=
    if memberDefs.isEmpty then "" else String.intercalate "\n" memberDefs ++ "\n"
  let convs :=
    s!"/-- Underlying `{b.subtype}` bitmask of `{T}`. -/\n" ++
    s!"def {T}.toPrim (__fidl_x : {T}) : {bvTy} := __fidl_x.raw\n\n" ++
    (if b.strict then
      s!"/-- Strict decoding of a `{b.subtype}` bitmask into `{T}` (rejects unknown bits). -/\n" ++
      s!"def {T}.ofPrim? (__fidl_v : {bvTy}) : Option {T} :=\n" ++
      s!"  if (__fidl_v &&& {T}.mask) == __fidl_v then some \{ raw := __fidl_v } else none\n\n"
    else
      s!"/-- Total decoding of a `{b.subtype}` bitmask into flexible `{T}`. -/\n" ++
      s!"def {T}.ofPrim (__fidl_v : {bvTy}) : {T} := \{ raw := __fidl_v }\n\n" ++
      s!"/-- Option-returning view of `{T}.ofPrim` (always `some` for flexible bits). -/\n" ++
      s!"def {T}.ofPrim? (__fidl_v : {bvTy}) : Option {T} := some \{ raw := __fidl_v }\n\n") ++
    s!"/-- Extract `{T}` from a decoded `FidlValue`. -/\n" ++
    s!"def {T}.ofFidlValue? : FidlValue → Option {T}\n" ++
    s!"  | .{valCtor} __fidl_v => {T}.ofPrim? __fidl_v\n" ++
    "  | _ => none\n"
  return decl ++ membersBlock ++ convs

/-! ### Struct, Table & Union Emission (Fail-Closed) -/

/-- Emit RFC-0120 persistence wrapper `decodePersisted<T>` for a non-resource value type. -/
def emitPersistedWrapper (analysis : DeclAnalysis) (schemaNs envArg : String)
    (qualifiedName : String) : String :=
  let T := analysis.typeNameOf qualifiedName
  let schemaRef := s!"{schemaNs}.{typeDefName qualifiedName}"
  let baseFn := leanIdent ("decodePersisted" ++ stripGuillemets T)
  let fnName := (freshIdent analysis.takenTopRaw baseFn).1
  s!"\n/-- Strict RFC-0120 persisted decoder for `{qualifiedName}` (8-byte `WireMetadata` header\n" ++
  s!"    + FIDL v2 payload, zero handles). -/\n" ++
  s!"def {fnName} (bytes : List Byte) : Except EvalError {T} :=\n" ++
  s!"  match decodePersisted {envArg} {schemaRef} bytes with\n" ++
  "  | .error e => .error e\n" ++
  "  | .ok v =>\n" ++
  s!"    match {T}.ofFidlValue? v with\n" ++
  "    | some x => .ok x\n" ++
  "    | none => liftSchemaExcept (.error .typeMismatch)\n"

/-- Emit a standalone FIDL struct `structure` + `ofFidlValue?` (+ optional `decodePersisted`). -/
def emitStructChecked (lib : IrLibrary) (analysis : DeclAnalysis)
    (schemaNs envArg : String) (s : IrStruct) : Except String String := do
  let T := analysis.typeNameOf s.name
  let rawFields ← mapE (fun m => do
    let fty ← irLeanTypeChecked lib analysis emitFuel false m.type
    return (lowerCamelIdent m.name, (fty, m.type))) s.members
  let structReserved :=
    ["mk", "ofFidlValue?", "rec", "recOn", "casesOn", "noConfusion", "noConfusionType"]
  let (fields, _) := disambiguateSeq structReserved rawFields
  let fieldLines := fields.map (fun (fn, (fty, _)) => s!"  {fn} : {fty}")
  let decl :=
    s!"/-- `{s.name}` struct. -/\n" ++
    s!"structure {T} where\n" ++
    (if fieldLines.isEmpty then "" else String.intercalate "\n" fieldLines ++ "\n") ++
    "  deriving DecidableEq, Repr\n\n"
  let ofVal ←
    if fields.isEmpty then
      .ok (
        s!"/-- Extract `{T}` from a decoded `FidlValue`. -/\n" ++
        s!"def {T}.ofFidlValue? : FidlValue → Option {T}\n" ++
        "  | .struct [] => some {}\n" ++
        "  | _ => none\n"
      )
    else do
      let indexed := fields.zipIdx
      let patVars := indexed.map (fun (_, i) => s!"__fidl_v{i}")
      let seqItems := indexed.map (fun ((_, (_, ty)), i) => (s!"__fidl_v{i}", ty, s!"__fidl_f{i}"))
      let recAssigns := indexed.map (fun ((fn, _), i) => s!"{fn} := __fidl_f{i}")
      let body := "some { " ++ String.intercalate ", " recAssigns ++ " }"
      let seqCode ← renderSeqExtractChecked lib analysis 2 seqItems body
      pure (
        s!"/-- Extract `{T}` from a decoded `FidlValue`. -/\n" ++
        s!"def {T}.ofFidlValue? : FidlValue → Option {T}\n" ++
        s!"  | .struct [{String.intercalate ", " patVars}] =>\n" ++
        seqCode ++ "\n" ++
        "  | _ => none\n"
      )
  let persist :=
    if !s.resource && s.shape.maxHandles == 0 then
      emitPersistedWrapper analysis schemaNs envArg s.name
    else ""
  return decl ++ ofVal ++ persist

/-- Emit a FIDL table `structure` (optional fields defaulting to `none`) + `ofFidlValue?`
    (+ optional `decodePersisted`). -/
def emitTableChecked (lib : IrLibrary) (analysis : DeclAnalysis)
    (schemaNs envArg : String) (tb : IrTable) : Except String String := do
  let T := analysis.typeNameOf tb.name
  let rawFields ← mapE (fun m => do
    let fty ← irLeanTypeChecked lib analysis emitFuel true m.type
    return (lowerCamelIdent m.name, (m.ordinal, fty, m.type))) tb.members
  let tableReserved :=
    ["mk", "ofFidlValue?", "rec", "recOn", "casesOn", "noConfusion", "noConfusionType"]
  let (disambFields, _) := disambiguateSeq tableReserved rawFields
  let fields := disambFields.map fun (fn, (ord, fty, ty)) => (ord, fn, fty, ty)
  let fieldLines := fields.map (fun (_, fn, fty, _) => s!"  {fn} : Option {fty} := none")
  let decl :=
    s!"/-- `{tb.name}` table. -/\n" ++
    s!"structure {T} where\n" ++
    (if fieldLines.isEmpty then "" else String.intercalate "\n" fieldLines ++ "\n") ++
    "  deriving DecidableEq, Repr\n\n"
  let ofVal ←
    if fields.isEmpty then
      .ok (
        s!"/-- Extract `{T}` from a decoded `FidlValue` (accepts unknown table envelopes). -/\n" ++
        s!"def {T}.ofFidlValue? : FidlValue → Option {T}\n" ++
        "  | .table __fidl_entries =>\n" ++
        "    Detail.foldOpt (fun __fidl_acc __fidl_entry =>\n" ++
        "      match __fidl_entry with\n" ++
        "      | (_, .unknown _) => some __fidl_acc\n" ++
        "      | (_, .known _) => none) {} __fidl_entries\n" ++
        "  | _ => none\n"
      )
    else do
      let knownArms ← mapE (fun (ord, fn, _, ty) => do
        let ext ← irExtractorFnChecked lib analysis emitFuel ty
        return s!"      | ({ord}, .known __fidl_v) => ({ext} __fidl_v).map (fun __fidl_x => \{ __fidl_acc with {fn} := some __fidl_x })") fields
      let knownCond := String.intercalate " || " (fields.map (fun (ord, _, _, _) => s!"__fidl_ord == {ord}"))
      pure (
        s!"/-- Extract `{T}` from a decoded `FidlValue` (validates known fields, skips unknown envelopes). -/\n" ++
        s!"def {T}.ofFidlValue? : FidlValue → Option {T}\n" ++
        "  | .table __fidl_entries =>\n" ++
        "    Detail.foldOpt (fun __fidl_acc __fidl_entry =>\n" ++
        "      match __fidl_entry with\n" ++
        String.intercalate "\n" knownArms ++ "\n" ++
        s!"      | (__fidl_ord, .unknown _) => if {knownCond} then none else some __fidl_acc\n" ++
        "      | (_, .known _) => none) {} __fidl_entries\n" ++
        "  | _ => none\n"
      )
  let persist :=
    if !tb.resource && tb.shape.maxHandles == 0 then
      emitPersistedWrapper analysis schemaNs envArg tb.name
    else ""
  return decl ++ ofVal ++ persist

/-- Emit a strict or flexible FIDL union (`inductive` + `ofFidlValue?` + optional `decodePersisted`).
    For `isResult = true` unions, ordinal 1 unwraps private success structs into `| ok ...`,
    ordinal 2 emits `| err ...`, and `framework_error` emits `| frameworkErr (code : BitVec 32)`. -/
def emitUnionChecked (lib : IrLibrary) (analysis : DeclAnalysis)
    (schemaNs envArg : String) (u : IrUnion) : Except String String := do
  let T := analysis.typeNameOf u.name
  let hasResultOk := u.isResult && u.members.any (·.ordinal == 1)
  let hasFrameworkErr := u.isResult && u.members.any (fun m =>
    m.ordinal != 1 && (m.type matches .internal "framework_error" _))
  let initTaken :=
    [ "ofFidlValue?", "rec", "recOn", "casesOn", "noConfusion", "noConfusionType", "ctorIdx" ] ++
    (if hasResultOk then ["ok"] else []) ++
    (if hasFrameworkErr then ["frameworkErr"] else [])
  let rec goMembers (takenRaw : List String) :
      List IrUnionMember → Except String (List (String × String) × List String)
    | [] => .ok ([], takenRaw)
    | m :: rest => do
      if u.isResult && m.ordinal == 1 then
        let pair : String × String ←
          match m.type with
          | .identifier okName false _ =>
            if analysis.privateResultOkStructs.contains okName then
              match lib.lookupLocal okName with
              | some (.struct okS) =>
                if okS.members.isEmpty then
                  pure ("  | ok", "  | .union 1#64 (.struct []) => some .ok")
                else do
                  let rawFs ← mapE (fun f => do
                    let fty ← irLeanTypeChecked lib analysis emitFuel false f.type
                    return (lowerCamelIdent f.name, (fty, f.type))) okS.members
                  let (fs, _) := disambiguateSeq [] rawFs
                  let binders := String.join (fs.map (fun (fn, (fty, _)) => s!" ({fn} : {fty})"))
                  let indexed := fs.zipIdx
                  let patVars := indexed.map (fun (_, i) => s!"__fidl_v{i}")
                  let seqItems := indexed.map (fun ((_, (_, ty)), i) => (s!"__fidl_v{i}", ty, s!"__fidl_f{i}"))
                  let args := String.join (indexed.map (fun (_, i) => s!" __fidl_f{i}"))
                  let seqCode ← renderSeqExtractChecked lib analysis 2 seqItems s!"some (.ok{args})"
                  let arm :=
                    s!"  | .union 1#64 (.struct [{String.intercalate ", " patVars}]) =>\n" ++
                    seqCode
                  pure (s!"  | ok{binders}", arm)
              | _ => do
                let fty ← irLeanTypeChecked lib analysis emitFuel false m.type
                let ext ← irExtractorFnChecked lib analysis emitFuel m.type
                pure (s!"  | ok (val : {fty})", s!"  | .union 1#64 __fidl_v => ({ext} __fidl_v).map .ok")
            else do
              let fty ← irLeanTypeChecked lib analysis emitFuel false m.type
              let ext ← irExtractorFnChecked lib analysis emitFuel m.type
              pure (s!"  | ok (val : {fty})", s!"  | .union 1#64 __fidl_v => ({ext} __fidl_v).map .ok")
          | _ => do
            let fty ← irLeanTypeChecked lib analysis emitFuel false m.type
            let ext ← irExtractorFnChecked lib analysis emitFuel m.type
            pure (s!"  | ok (val : {fty})", s!"  | .union 1#64 __fidl_v => ({ext} __fidl_v).map .ok")
        let (tailPairs, finalTaken) ← goMembers takenRaw rest
        return (pair :: tailPairs, finalTaken)
      else if u.isResult && m.type matches .internal "framework_error" _ then
        let pair := ("  | frameworkErr (code : BitVec 32)",
                     s!"  | .union {m.ordinal}#64 __fidl_v => (Detail.decInt32? __fidl_v).map .frameworkErr")
        let (tailPairs, finalTaken) ← goMembers takenRaw rest
        return (pair :: tailPairs, finalTaken)
      else
        let (cn, takenRaw') := freshIdent takenRaw (lowerCamelIdent m.name)
        let fty ← irLeanTypeChecked lib analysis emitFuel false m.type
        let ext ← irExtractorFnChecked lib analysis emitFuel m.type
        let pair := (s!"  | {cn} (val : {fty})",
                     s!"  | .union {m.ordinal}#64 __fidl_v => ({ext} __fidl_v).map .{cn}")
        let (tailPairs, finalTaken) ← goMembers takenRaw' rest
        return (pair :: tailPairs, finalTaken)
  let (memberPairs, takenRaw) ← goMembers initTaken u.members
  let unkCtor := chooseUnknownCtor takenRaw
  let ctorLines :=
    memberPairs.map (·.1) ++
    (if u.strict then [] else [s!"  | {unkCtor} (ordinal : BitVec 64)"])
  let matchArms :=
    memberPairs.map (·.2) ++
    (if u.strict then [] else [s!"  | .unionUnknown __fidl_ord _ => some (.{unkCtor} __fidl_ord)"]) ++
    ["  | _ => none"]
  let decl :=
    s!"/-- `{u.name}` ({if u.strict then "strict" else "flexible"}{if u.isResult then " result" else ""} union). -/\n" ++
    s!"inductive {T} where\n" ++
    String.intercalate "\n" ctorLines ++ "\n" ++
    "  deriving DecidableEq, Repr\n\n"
  let ofVal :=
    s!"/-- Extract `{T}` from a decoded `FidlValue`. -/\n" ++
    s!"def {T}.ofFidlValue? : FidlValue → Option {T}\n" ++
    String.intercalate "\n" matchArms ++ "\n"
  let persist :=
    if !u.resource && !u.isResult && u.shape.maxHandles == 0 then
      emitPersistedWrapper analysis schemaNs envArg u.name
    else ""
  return decl ++ ofVal ++ persist

/-! ### Per-Method & Protocol-Wide Decoders (Fail-Closed) -/

/-- Emit one method direction (`Request`, `Response`, or `Event`) structure and strict decoder
    (plus a `WithHandles` `List FidlHandle`-accepting decoder whenever `planHandles` is
    `.dynamicHeterogeneous` or `emitWithHandles = true`). -/
def emitMethodDirChecked (lib : IrLibrary) (analysis : DeclAnalysis)
    (schemaNs envArg : String) (p : IrProtocol) (irm : IrMethod) (fm : FidlMethod)
    (isReq : Bool) (emitWithHandles : Bool := false) :
    Except String (String × String × String) := do
  let protoShort := short p.name
  let suffix :=
    if isReq then "Request"
    else if irm.hasRequest then "Response"
    else "Event"
  let dirLit := if isReq then ".request" else ".response"
  let dirDoc := if isReq then "request" else if irm.hasRequest then "response" else "event"
  let structName := leanIdent (protoShort ++ irm.name ++ suffix)
  let decName := leanIdent ("decode" ++ protoShort ++ irm.name ++ suffix)
  let decWithHandlesName := leanIdent ("decode" ++ protoShort ++ irm.name ++ suffix ++ "WithHandles")
  let methodRef := s!"{schemaNs}.{methodDefName p.name irm.name}"
  let irPayload := if isReq then irm.requestPayload else irm.responsePayload
  let loweredPayload := if isReq then fm.requestType else fm.responseType
  let plan := planHandles loweredPayload
  let methodFieldReserved :=
    ["txid", "mk", "rec", "recOn", "casesOn", "noConfusion", "noConfusionType"]
  let (extraFieldLines, payloadExtractor) : List String × String ←
    match irPayload with
    | none =>
      .ok ([],
           "      match msg.payload with\n" ++
           "      | none => .ok { txid := msg.txid }\n" ++
           "      | some _ => liftSchemaExcept (.error .typeMismatch)")
    | some (.identifier n false _) => do
      let decl ← lookupDecoderDeclChecked lib n
      match decl with
      | .struct s =>
        if analysis.privateMethodStructs.contains n then do
          let rawFs ← mapE (fun f => do
            let fty ← irLeanTypeChecked lib analysis emitFuel false f.type
            return (lowerCamelIdent f.name, (fty, f.type))) s.members
          let (fs, _) := disambiguateSeq methodFieldReserved rawFs
          let lines := fs.map (fun (fn, (fty, _)) => s!"  {fn} : {fty}")
          if fs.isEmpty then
            pure (lines,
                  "      match msg.payload with\n" ++
                  "      | some (.struct []) => .ok { txid := msg.txid }\n" ++
                  "      | _ => liftSchemaExcept (.error .typeMismatch)")
          else
            let indexed := fs.zipIdx
            let patVars := indexed.map (fun (_, i) => s!"v{i}")
            let seqItems := indexed.map (fun ((_, (_, ty)), i) => (s!"v{i}", ty, s!"f{i}"))
            let recAssigns := "txid := msg.txid" :: indexed.map (fun ((fn, _), i) => s!"{fn} := f{i}")
            let okBody := "some { " ++ String.intercalate ", " recAssigns ++ " }"
            let seqCode ← renderSeqExtractChecked lib analysis 5 seqItems okBody
            let ext :=
              "      match msg.payload with\n" ++
              s!"      | some (.struct [{String.intercalate ", " patVars}]) =>\n" ++
              "        match (\n" ++
              seqCode ++ "\n" ++
              "        ) with\n" ++
              "        | some r => .ok r\n" ++
              "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
              "      | _ => liftSchemaExcept (.error .typeMismatch)"
            pure (lines, ext)
        else
          let tn := analysis.typeNameOf n
          .ok ([s!"  payload : {tn}"],
               "      match msg.payload with\n" ++
               "      | some v =>\n" ++
               s!"        match {tn}.ofFidlValue? v with\n" ++
               "        | some x => .ok { txid := msg.txid, payload := x }\n" ++
               "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
               "      | none => liftSchemaExcept (.error .typeMismatch)")
      | .union u =>
        let tn := analysis.typeNameOf n
        let fieldName := if u.isResult then "result" else "payload"
        .ok ([s!"  {fieldName} : {tn}"],
             "      match msg.payload with\n" ++
             "      | some v =>\n" ++
             s!"        match {tn}.ofFidlValue? v with\n" ++
             s!"        | some x => .ok \{ txid := msg.txid, {fieldName} := x }\n" ++
             "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
             "      | none => liftSchemaExcept (.error .typeMismatch)")
      | .table tb =>
        if analysis.privateMethodTables.contains n then do
          let rawFs ← mapE (fun m => do
            let fty ← irLeanTypeChecked lib analysis emitFuel true m.type
            return (lowerCamelIdent m.name, (m.ordinal, fty, m.type))) tb.members
          let (disambFs, _) := disambiguateSeq methodFieldReserved rawFs
          let fs := disambFs.map fun (fn, (ord, fty, ty)) => (ord, fn, fty, ty)
          let lines := fs.map (fun (_, fn, fty, _) => s!"  {fn} : Option {fty} := none")
          if fs.isEmpty then
            pure (lines,
                  "      match msg.payload with\n" ++
                  "      | some (.table entries) =>\n" ++
                  "        match Detail.foldOpt (fun acc entry =>\n" ++
                  "          match entry with\n" ++
                  "          | (_, .unknown _) => some acc\n" ++
                  s!"          | (_, .known _) => none) (\{ txid := msg.txid : {structName} }) entries with\n" ++
                  "        | some r => .ok r\n" ++
                  "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
                  "      | _ => liftSchemaExcept (.error .typeMismatch)")
          else
            let knownArms ← mapE (fun (ord, fn, _, ty) => do
              let extFn ← irExtractorFnChecked lib analysis emitFuel ty
              return s!"          | ({ord}, .known v) => ({extFn} v).map (fun x => \{ acc with {fn} := some x })") fs
            let knownCond := String.intercalate " || " (fs.map (fun (ord, _, _, _) => s!"ord == {ord}"))
            let ext :=
              "      match msg.payload with\n" ++
              "      | some (.table entries) =>\n" ++
              "        match Detail.foldOpt (fun acc entry =>\n" ++
              "          match entry with\n" ++
              String.intercalate "\n" knownArms ++ "\n" ++
              s!"          | (ord, .unknown _) => if {knownCond} then none else some acc\n" ++
              s!"          | (_, .known _) => none) (\{ txid := msg.txid : {structName} }) entries with\n" ++
              "        | some r => .ok r\n" ++
              "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
              "      | _ => liftSchemaExcept (.error .typeMismatch)"
            pure (lines, ext)
        else
          let tn := analysis.typeNameOf n
          .ok ([s!"  payload : {tn}"],
               "      match msg.payload with\n" ++
               "      | some v =>\n" ++
               s!"        match {tn}.ofFidlValue? v with\n" ++
               "        | some x => .ok { txid := msg.txid, payload := x }\n" ++
               "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
               "      | none => liftSchemaExcept (.error .typeMismatch)")
      | _ => do
        let fty ← irLeanTypeChecked lib analysis emitFuel false (.identifier n false default)
        let extFn ← irExtractorFnChecked lib analysis emitFuel (.identifier n false default)
        pure ([s!"  payload : {fty}"],
              "      match msg.payload with\n" ++
              "      | some v =>\n" ++
              s!"        match {extFn} v with\n" ++
              "        | some x => .ok { txid := msg.txid, payload := x }\n" ++
              "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
              "      | none => liftSchemaExcept (.error .typeMismatch)")
    | some otherTy => do
      let fty ← irLeanTypeChecked lib analysis emitFuel false otherTy
      let extFn ← irExtractorFnChecked lib analysis emitFuel otherTy
      pure ([s!"  payload : {fty}"],
            "      match msg.payload with\n" ++
            "      | some v =>\n" ++
            s!"        match {extFn} v with\n" ++
            "        | some x => .ok { txid := msg.txid, payload := x }\n" ++
            "        | none => liftSchemaExcept (.error .typeMismatch)\n" ++
            "      | none => liftSchemaExcept (.error .typeMismatch)")
  let structDecl :=
    s!"/-- Decoded `{p.name}.{irm.name}` {dirDoc}. -/\n" ++
    s!"structure {structName} where\n" ++
    "  txid : BitVec 32\n" ++
    (if extraFieldLines.isEmpty then "" else String.intercalate "\n" extraFieldLines ++ "\n") ++
    "  deriving DecidableEq, Repr\n\n"
  let mkWithHandlesDecl (exactLen? : Option Nat) : String :=
    let okBody :=
      match exactLen? with
      | some k =>
        s!"    if handles.length != {k} then\n" ++
        "      liftSchemaExcept (.error (.wire .unexpectedHandles))\n" ++
        "    else\n" ++
        payloadExtractor
      | none =>
        payloadExtractor
    s!"/-- Strict FIDL v2 decoder for `{p.name}.{irm.name}` {dirDoc} validating live `FidlHandle` descriptors. -/\n" ++
    s!"def {decWithHandlesName} (bytes : List Byte) (handles : List FidlHandle) :\n" ++
    s!"    Except EvalError {structName} :=\n" ++
    s!"  match decodeTransactionalMsg {envArg} {methodRef} {dirLit} bytes handles with\n" ++
    "  | .error e => .error e\n" ++
    "  | .ok msg =>\n" ++
    okBody ++ "\n"
  let decDecl :=
    match plan with
    | .dynamicHeterogeneous =>
      mkWithHandlesDecl none ++ "\n" ++
      s!"/-- Count-only FIDL v2 decoder for `{p.name}.{irm.name}` {dirDoc} (succeeds for 0 handles;\n" ++
      s!"    fails closed when `numHandles != 0` because handle types are heterogeneous -- use `{decWithHandlesName}`). -/\n" ++
      s!"def {decName} (bytes : List Byte) (numHandles : Nat) :\n" ++
      s!"    Except EvalError {structName} :=\n" ++
      "  if numHandles != 0 then\n" ++
      "    liftSchemaExcept (.error .handleTypeMismatch)\n" ++
      "  else\n" ++
      s!"    {decWithHandlesName} bytes []\n"
    | .exact hs =>
      let handlesExpr :=
        if hs.isEmpty then "Detail.mkHandles [] numHandles"
        else s!"Detail.mkHandles [{String.intercalate ", " (hs.map canonicalHandleExpr)}] numHandles"
      let countDoc :=
        if hs.isEmpty then
          s!"/-- Strict FIDL v2 decoder for `{p.name}.{irm.name}` {dirDoc} (0 handles). -/\n"
        else
          s!"/-- Count-only FIDL v2 decoder for `{p.name}.{irm.name}` {dirDoc} (validates wire bytes and\n" ++
          s!"    handle count using canonical schema handle descriptors; does not check live handle types\n" ++
          s!"    or rights -- use `{decWithHandlesName}` for live `FidlHandle` validation). -/\n"
      let countDecl :=
        countDoc ++
        s!"def {decName} (bytes : List Byte) (numHandles : Nat) :\n" ++
        s!"    Except EvalError {structName} :=\n" ++
        s!"  match decodeTransactionalMsg {envArg} {methodRef} {dirLit} bytes\n" ++
        s!"      ({handlesExpr}) with\n" ++
        "  | .error e => .error e\n" ++
        "  | .ok msg =>\n" ++
        s!"    if numHandles != {hs.length} then\n" ++
        "      liftSchemaExcept (.error (.wire .unexpectedHandles))\n" ++
        "    else\n" ++
        payloadExtractor ++ "\n"
      if emitWithHandles || !hs.isEmpty then countDecl ++ "\n" ++ mkWithHandlesDecl (some hs.length)
      else countDecl
    | .dynamicHomogeneous rep =>
      let handlesExpr := s!"List.replicate numHandles {canonicalHandleExpr rep}"
      let countDecl :=
        s!"/-- Count-only FIDL v2 decoder for `{p.name}.{irm.name}` {dirDoc} (validates wire bytes and\n" ++
        s!"    handle count using canonical schema handle descriptors; does not check live handle types\n" ++
        s!"    or rights -- use `{decWithHandlesName}` for live `FidlHandle` validation). -/\n" ++
        s!"def {decName} (bytes : List Byte) (numHandles : Nat) :\n" ++
        s!"    Except EvalError {structName} :=\n" ++
        s!"  match decodeTransactionalMsg {envArg} {methodRef} {dirLit} bytes\n" ++
        s!"      ({handlesExpr}) with\n" ++
        "  | .error e => .error e\n" ++
        "  | .ok msg =>\n" ++
        payloadExtractor ++ "\n"
      countDecl ++ "\n" ++ mkWithHandlesDecl none
  return (structName, decName, structDecl ++ decDecl)

/-- Emit protocol-wide request/reply sum types and ordinal-dispatching decoders for `irp`.
    Reads `irp.discoverableName` directly when `discoverables` has no override entry. -/
def emitProtocolChecked (lib : IrLibrary) (analysis : DeclAnalysis)
    (schemaNs envArg : String) (discoverables : List (String × String))
    (irp : IrProtocol) (fp : FidlProtocol) : Except String String := do
  if irp.methods.length != fp.methods.length then
    throw s!"protocol '{irp.name}': IR method count {irp.methods.length} != lowered {fp.methods.length}"
  let protoShort := short irp.name
  let wireName? : Option String :=
    match discoverables.find? (·.1 == irp.name) with
    | some (_, w) => some w
    | none => irp.discoverableName
  let protoHeader :=
    s!"/-! ## Protocol `{irp.name}` -/\n\n" ++
    match wireName? with
    | some wireName =>
      let constName := leanIdent (toLowerCamelRaw protoShort ++ "ProtocolName")
      s!"/-- UTF-8 wire bytes of `\"{wireName}\"` (`@discoverable` protocol `{irp.name}`). -/\n" ++
      s!"def {constName} : List Byte :=\n" ++
      s!"  stringToWireBytes {leanStr wireName}\n\n"
    | none => ""
  let methodPairs := irp.methods.zip fp.methods
  let reqMethods := methodPairs.filter (fun (irm, _) => irm.hasRequest)
  let respMethods := methodPairs.filter (fun (irm, _) => irm.hasResponse)
  let dirHasHandles (ty? : Option FidlType) : Bool :=
    match planHandles ty? with
    | .exact [] => false
    | _ => true
  let reqHasHandles := reqMethods.any (fun (_, fm) => dirHasHandles fm.requestType)
  let respHasHandles := respMethods.any (fun (_, fm) => dirHasHandles fm.responseType)
  let perMethodNested ← mapE (fun (irm, fm) => do
    let reqBlk ←
      if irm.hasRequest then do
        let (_, _, blk) ← emitMethodDirChecked lib analysis schemaNs envArg irp irm fm true reqHasHandles
        pure [blk]
      else pure []
    let respBlk ←
      if irm.hasResponse then do
        let (_, _, blk) ← emitMethodDirChecked lib analysis schemaNs envArg irp irm fm false respHasHandles
        pure [blk]
      else pure []
    return reqBlk ++ respBlk) methodPairs
  let perMethodBlocks := perMethodNested.flatten
  let sumCtorReserved :=
    ["rec", "recOn", "casesOn", "noConfusion", "noConfusionType", "ctorIdx"]
  -- Protocol-level Request sum type & dispatcher.
  let reqSumBlock :=
    if reqMethods.isEmpty then ""
    else
      let sumTy := leanIdent (protoShort ++ "Request")
      let sumDec := leanIdent ("decode" ++ protoShort ++ "Request")
      let sumDecWithHandles := leanIdent ("decode" ++ protoShort ++ "RequestWithHandles")
      let (reqDisamb, _) := disambiguateSeq sumCtorReserved
        (reqMethods.map fun (irm, fm) => (lowerCamelIdent irm.name, (irm, fm)))
      let ctors := reqDisamb.map (fun (cn, (irm, _)) =>
        let st := leanIdent (protoShort ++ irm.name ++ "Request")
        s!"  | {cn} (req : {st})")
      let rec dispatchReq (withHandles : Bool) : List (String × (IrMethod × FidlMethod)) → String
        | [] => "      liftSchemaExcept (.error (.wire .invalidOrdinal))"
        | (cn, (irm, _)) :: rest =>
          let decSuf := if withHandles then "RequestWithHandles" else "Request"
          let decArg := if withHandles then "handles" else "numHandles"
          let dec := leanIdent ("decode" ++ protoShort ++ irm.name ++ decSuf)
          let mRef := s!"{schemaNs}.{methodDefName irp.name irm.name}"
          s!"    if ord == {mRef}.ordinal then\n" ++
          s!"      ({dec} bytes {decArg}).map {sumTy}.{cn}\n" ++
          "    else\n" ++
          dispatchReq withHandles rest
      let withHandlesBlk :=
        if !reqHasHandles then ""
        else
          s!"\n/-- Strict FIDL v2 request dispatcher for `{irp.name}` validating live `FidlHandle` descriptors. -/\n" ++
          s!"def {sumDecWithHandles} (bytes : List Byte) (handles : List FidlHandle) :\n" ++
          s!"    Except EvalError {sumTy} :=\n" ++
          "  match msgOrdinal? bytes with\n" ++
          "  | none => liftSchemaExcept (.error (.wire .tooFewBytes))\n" ++
          "  | some ord =>\n" ++
          dispatchReq true reqDisamb ++ "\n"
      let reqDoc :=
        if reqHasHandles then
          s!"/-- Count-only FIDL v2 request dispatcher for `{irp.name}` (does not check live handle types\n" ++
          s!"    or rights -- use `{sumDecWithHandles}` for live `FidlHandle` validation). -/\n"
        else
          s!"/-- Strict FIDL v2 request dispatcher for `{irp.name}` (dispatches by `msgOrdinal?`). -/\n"
      s!"\n/-- Any incoming request on `{irp.name}`. -/\n" ++
      s!"inductive {sumTy} where\n" ++
      String.intercalate "\n" ctors ++ "\n" ++
      "  deriving DecidableEq, Repr\n\n" ++
      reqDoc ++
      s!"def {sumDec} (bytes : List Byte) (numHandles : Nat) :\n" ++
      s!"    Except EvalError {sumTy} :=\n" ++
      "  match msgOrdinal? bytes with\n" ++
      "  | none => liftSchemaExcept (.error (.wire .tooFewBytes))\n" ++
      "  | some ord =>\n" ++
      dispatchReq false reqDisamb ++ "\n" ++
      withHandlesBlk
  -- Protocol-level Reply (responses + events) sum type & dispatcher.
  let respSumBlock :=
    if respMethods.isEmpty then ""
    else
      let sumTy := leanIdent (protoShort ++ "Reply")
      let sumDec := leanIdent ("decode" ++ protoShort ++ "Reply")
      let sumDecWithHandles := leanIdent ("decode" ++ protoShort ++ "ReplyWithHandles")
      let (respDisamb, _) := disambiguateSeq sumCtorReserved
        (respMethods.map fun (irm, fm) => (lowerCamelIdent irm.name, (irm, fm)))
      let ctors := respDisamb.map (fun (cn, (irm, _)) =>
        let suf := if irm.hasRequest then "Response" else "Event"
        let st := leanIdent (protoShort ++ irm.name ++ suf)
        s!"  | {cn} (reply : {st})")
      let rec dispatchReply (withHandles : Bool) : List (String × (IrMethod × FidlMethod)) → String
        | [] => "      liftSchemaExcept (.error (.wire .invalidOrdinal))"
        | (cn, (irm, _)) :: rest =>
          let baseSuf := if irm.hasRequest then "Response" else "Event"
          let suf := if withHandles then baseSuf ++ "WithHandles" else baseSuf
          let decArg := if withHandles then "handles" else "numHandles"
          let dec := leanIdent ("decode" ++ protoShort ++ irm.name ++ suf)
          let mRef := s!"{schemaNs}.{methodDefName irp.name irm.name}"
          s!"    if ord == {mRef}.ordinal then\n" ++
          s!"      ({dec} bytes {decArg}).map {sumTy}.{cn}\n" ++
          "    else\n" ++
          dispatchReply withHandles rest
      let withHandlesBlk :=
        if !respHasHandles then ""
        else
          s!"\n/-- Strict FIDL v2 reply/event dispatcher for `{irp.name}` validating live `FidlHandle` descriptors. -/\n" ++
          s!"def {sumDecWithHandles} (bytes : List Byte) (handles : List FidlHandle) :\n" ++
          s!"    Except EvalError {sumTy} :=\n" ++
          "  match msgOrdinal? bytes with\n" ++
          "  | none => liftSchemaExcept (.error (.wire .tooFewBytes))\n" ++
          "  | some ord =>\n" ++
          dispatchReply true respDisamb ++ "\n"
      let respDoc :=
        if respHasHandles then
          s!"/-- Count-only FIDL v2 reply/event dispatcher for `{irp.name}` (does not check live handle\n" ++
          s!"    types or rights -- use `{sumDecWithHandles}` for live `FidlHandle` validation). -/\n"
        else
          s!"/-- Strict FIDL v2 reply/event dispatcher for `{irp.name}` (dispatches by `msgOrdinal?`). -/\n"
      s!"\n/-- Any outgoing response or event on `{irp.name}`. -/\n" ++
      s!"inductive {sumTy} where\n" ++
      String.intercalate "\n" ctors ++ "\n" ++
      "  deriving DecidableEq, Repr\n\n" ++
      respDoc ++
      s!"def {sumDec} (bytes : List Byte) (numHandles : Nat) :\n" ++
      s!"    Except EvalError {sumTy} :=\n" ++
      "  match msgOrdinal? bytes with\n" ++
      "  | none => liftSchemaExcept (.error (.wire .tooFewBytes))\n" ++
      "  | some ord =>\n" ++
      dispatchReply false respDisamb ++ "\n" ++
      withHandlesBlk
  return protoHeader ++ String.intercalate "\n" perMethodBlocks ++ reqSumBlock ++ respSumBlock

/-! ### Top-Level Module Emitter (Fail-Closed) -/

/-- Standard total extraction helpers placed inside `<decodersNs>.Detail` so they are
    unfoldable by external proofs without polluting `<decodersNs>`. -/
def detailHelpers : String :=
  "namespace Detail\n\n" ++
  "def mapOpt {α β : Type} (f : α → Option β) : List α → Option (List β)\n" ++
  "  | [] => some []\n" ++
  "  | x :: xs =>\n" ++
  "    match f x with\n" ++
  "    | none => none\n" ++
  "    | some y =>\n" ++
  "      match mapOpt f xs with\n" ++
  "      | none => none\n" ++
  "      | some ys => some (y :: ys)\n\n" ++
  "def foldOpt {α β : Type} (f : β → α → Option β) : β → List α → Option β\n" ++
  "  | acc, [] => some acc\n" ++
  "  | acc, x :: xs =>\n" ++
  "    match f acc x with\n" ++
  "    | none => none\n" ++
  "    | some acc' => foldOpt f acc' xs\n\n" ++
  "def mkHandles (expected : List FidlHandle) (numHandles : Nat) : List FidlHandle :=\n" ++
  "  if numHandles ≤ expected.length then\n" ++
  "    expected.take numHandles\n" ++
  "  else\n" ++
  "    expected ++ List.replicate (numHandles - expected.length)\n" ++
  "      { handle := 0#32, objType := 0#32, rights := 0x80000000#32 }\n\n" ++
  "def decBool? : FidlValue → Option Bool\n" ++
  "  | .bool b => some b\n" ++
  "  | _ => none\n\n" ++
  "def decInt8? : FidlValue → Option (BitVec 8)\n" ++
  "  | .int8 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decUint8? : FidlValue → Option (BitVec 8)\n" ++
  "  | .uint8 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decInt16? : FidlValue → Option (BitVec 16)\n" ++
  "  | .int16 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decUint16? : FidlValue → Option (BitVec 16)\n" ++
  "  | .uint16 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decInt32? : FidlValue → Option (BitVec 32)\n" ++
  "  | .int32 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decUint32? : FidlValue → Option (BitVec 32)\n" ++
  "  | .uint32 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decInt64? : FidlValue → Option (BitVec 64)\n" ++
  "  | .int64 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decUint64? : FidlValue → Option (BitVec 64)\n" ++
  "  | .uint64 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decFloat32? : FidlValue → Option (BitVec 32)\n" ++
  "  | .float32 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decFloat64? : FidlValue → Option (BitVec 64)\n" ++
  "  | .float64 v => some v\n" ++
  "  | _ => none\n\n" ++
  "def decString? : FidlValue → Option (List Byte)\n" ++
  "  | .string s => some s\n" ++
  "  | _ => none\n\n" ++
  "def decOptString? : FidlValue → Option (Option (List Byte))\n" ++
  "  | .null => some none\n" ++
  "  | .string s => some (some s)\n" ++
  "  | _ => none\n\n" ++
  "def decHandle? : FidlValue → Option Unit\n" ++
  "  | .handle _ => some ()\n" ++
  "  | _ => none\n\n" ++
  "def decOptHandle? : FidlValue → Option (Option Unit)\n" ++
  "  | .null => some none\n" ++
  "  | .handle _ => some (some ())\n" ++
  "  | _ => none\n\n" ++
  "def decVector? {α : Type} (f : FidlValue → Option α) : FidlValue → Option (List α)\n" ++
  "  | .vector xs => mapOpt f xs\n" ++
  "  | _ => none\n\n" ++
  "def decOptVector? {α : Type} (f : FidlValue → Option α) : FidlValue → Option (Option (List α))\n" ++
  "  | .null => some none\n" ++
  "  | .vector xs => (mapOpt f xs).map some\n" ++
  "  | _ => none\n\n" ++
  "def decArray? {α : Type} (n : Nat) (f : FidlValue → Option α) : FidlValue → Option (List α)\n" ++
  "  | .array xs => if xs.length == n then mapOpt f xs else none\n" ++
  "  | _ => none\n\n" ++
  "def decOptUnion? {α : Type} (f : FidlValue → Option α) : FidlValue → Option (Option α)\n" ++
  "  | .null => some none\n" ++
  "  | v => (f v).map some\n\n" ++
  "def decBox? {α : Type} (f : FidlValue → Option α) : FidlValue → Option (Option α)\n" ++
  "  | .null => some none\n" ++
  "  | .box v => (f v).map some\n" ++
  "  | _ => none\n\n" ++
  "end Detail\n"

/-- Fail-closed emitter for the complete definitions-only typed protocol ADT & decoder module.
    When `discoverables` has no override entry for a protocol, `IrProtocol.discoverableName`
    parsed directly by `Ir.parse` is used. -/
def emitSpecDecodersModuleChecked (schemaNs decodersNs schemaModule : String)
    (discoverables : List (String × String))
    (lib : IrLibrary) (protos : List FidlProtocol) : Except String String := do
  if lib.protocols.length != protos.length then
    throw s!"library '{lib.name}': IR protocol count {lib.protocols.length} != lowered {protos.length}"
  for e in lib.enums do
    let _ ← lookupDecoderDeclChecked lib e.name
  for b in lib.bits do
    let _ ← lookupDecoderDeclChecked lib b.name
  let analysis := analyzeDecls lib discoverables
  let header :=
    "/-\n" ++
    s!"Typed FIDL v2 protocol ADTs, strict transactional decoders, and RFC-0120\n" ++
    s!"persistence decoders for library `{lib.name}`.\n\n" ++
    "GENERATED by `//tools/fidl/fidlgen_curry` at Bazel build time. DO NOT EDIT.\n" ++
    "Definitions only (`role = \"spec\"`: zero theorems, zero tactics, zero proof-library\n" ++
    s!"imports); wire-format validity comes from `{TcbPaths.fidlSchemaNs}` and\n" ++
    s!"`{TcbPaths.fidlPersistNs}`, while the generated typed ADT projections\n" ++
    "(`ofFidlValue?`, enum/bits/field/ordinal/direction mappings) are not yet\n" ++
    "formally verified against `Schema.lean`.\n" ++
    "-/\n" ++
    s!"import {TcbPaths.fidlWireModule}\n" ++
    s!"import {TcbPaths.fidlSchemaModule}\n" ++
    s!"import {TcbPaths.fidlPersistModule}\n" ++
    s!"import {schemaModule}\n\n" ++
    s!"namespace {decodersNs}\n\n" ++
    s!"open {TcbPaths.fidlWireNs} (Byte stringToWireBytes msgOrdinal?)\n" ++
    s!"open {TcbPaths.fidlSchemaNs} (FidlHandle FidlValue EvalError liftSchemaExcept decodeTransactionalMsg)\n" ++
    s!"open {TcbPaths.fidlPersistNs} (decodePersisted)\n\n"
  let enumBlocks ← mapE (emitEnumChecked analysis) lib.enums
  let bitsBlocks ← mapE (emitBitsChecked analysis) lib.bits
  let emittedStructs := lib.structs.filter (fun s =>
    !analysis.privateMethodStructs.contains s.name &&
    !analysis.privateResultOkStructs.contains s.name)
  let emittedTables := lib.tables.filter (fun tb =>
    !analysis.privateMethodTables.contains tb.name)
  let compounds : List CompoundDecl :=
    emittedStructs.map .struct ++
    emittedTables.map .table ++
    lib.unions.map .union
  let sortedCompounds ← topoSortCompoundsChecked lib analysis compounds
  let loweredTypes ← FidlgenCurry.Lower.lowerNamedTypes lib
  let typeEnv ← FidlgenCurry.Lower.collectTypeEnvChecked lib protos loweredTypes
  let envArg := if typeEnv.isEmpty then "[]" else s!"{schemaNs}.typeEnv"
  let compoundBlocks ← mapE (fun d =>
    match d with
    | .struct s => emitStructChecked lib analysis schemaNs envArg s
    | .table tb => emitTableChecked lib analysis schemaNs envArg tb
    | .union u => emitUnionChecked lib analysis schemaNs envArg u) sortedCompounds
  let protoBlocks ← mapE (fun (irp, fp) =>
    emitProtocolChecked lib analysis schemaNs envArg discoverables irp fp) (lib.protocols.zip protos)
  let sections :=
    [detailHelpers] ++
    enumBlocks ++
    bitsBlocks ++
    compoundBlocks ++
    protoBlocks
  return (
    header ++
    String.intercalate "\n" sections ++ "\n" ++
    s!"end {decodersNs}\n"
  )

end FidlgenCurry.EmitSpecDecoders
