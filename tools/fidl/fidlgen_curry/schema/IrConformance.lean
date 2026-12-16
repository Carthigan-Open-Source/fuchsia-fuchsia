/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Emitter for build-time kernel-checked FIDL IR-conformance proof modules
(`role = "proof"` tooling).

For a generated declarative schema module `NS` (emitted by `EmitSchema`), the
emitted companion module `NS.IrConformance` embeds the parsed
`Sdk.Vx.Tcb.Fidl.Ir.IrLibraryDecl` (whose byte-for-byte agreement with the raw
vendored `*.fidl.json` + `--dep-ir` inputs is independently checked by
`verify_ir_literal.py` using Python's stdlib `json` parser) and proves with pure
term-mode kernel definitional equality (`rfl`, zero tactics, pure kernel axioms)
that EVERY generated `FidlProtocol`, `FidlType`, and recursive `FidlTypeEnv`
in `NS` matches `irLibrary` under `Sdk.Vx.Tcb.Fidl.Ir`:

* `proto_<P>_matches_ir : FidlProtocolMatchesIr irLibrary irProto_<P> <NS>.<P>`
* `type_<T>_matches_ir : FidlNamedTypeMatchesIr irLibrary "<qual>" <NS>.<T>`
* `library_matches_ir : FidlLibraryMatchesIr irLibrary <NS>.protocols <NS>.types <typeEnv>`
* `ir_conformance_ok` : fixed-name conjunction audited by `lean_proof_axiom_test`.

Fail-closed: returns `Except String String` with zero silent defaults on unknown
primitive subtypes, invalid enum/bits literals, or unsupported openness values.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Common
import tools.fidl.fidlgen_curry.schema.Schema
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Ir

namespace FidlgenCurry.EmitIrConformance

open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.EmitCommon
open FidlgenCurry.EmitSchema
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Fail-Closed Rendering of `FidlgenCurry.Ir` into `Sdk.Vx.Tcb.Fidl.Ir` Literals -/

private def irPrimLit (subtype : String) : Except String String := do
  let p ← FidlgenCurry.Lower.lowerPrim subtype
  pure (primLit p)

private def irOpennessLit (s : String) : Except String String :=
  (FidlgenCurry.Lower.lowerOpenness s).map opennessLit

private def irTypeLit (lib : IrLibrary) : Nat → FidlgenCurry.Ir.IrType → Except String String
  | 0, _ => .error "IR type nesting exceeded emitFuel"
  | fuel + 1, t =>
    match t with
    | .primitive s _ => do
      let p ← irPrimLit s
      pure s!"(.prim {p})"
    | .string maxLen nullable _ =>
      pure s!"(.string {leanOptNat maxLen} {leanBool nullable})"
    | .vector elem maxLen nullable _ => do
      let e ← irTypeLit lib fuel elem
      pure s!"(.vector {e} {leanOptNat maxLen} {leanBool nullable})"
    | .array elem count _ => do
      let e ← irTypeLit lib fuel elem
      pure s!"(.array {e} {count})"
    | .identifier name nullable _ =>
      pure s!"(.identifier {leanStr name} {leanBool nullable})"
    | .handle _ objType rights nullable _ =>
      pure s!"(.handle \{ objType := {objType}#32, rights := {leanBv 32 rights}, nullable := {leanBool nullable} })"
    | .endpoint role proto nullable _ =>
      let tr := lib.endpointTransport proto
      if tr == "Channel" then
        pure s!"(.endpoint {leanStr role} {leanStr proto} {leanBool nullable})"
      else
        pure s!"(.endpoint {leanStr role} {leanStr proto} {leanBool nullable} {leanStr tr})"
    | .internal s _ =>
      pure s!"(.internal {leanStr s})"

private def optIrTypeLit (lib : IrLibrary) : Option FidlgenCurry.Ir.IrType → Except String String
  | none => .ok "none"
  | some t => do
    let s ← irTypeLit lib emitFuel t
    pure s!"(some {s})"

private def irStructLit (lib : IrLibrary) (s : IrStruct) : Except String String := do
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let ty ← irTypeLit lib emitFuel m.type
    pure s!"\{ name := {leanStr m.name}, ty := {ty}, offset := {m.fieldShape.offset} }") s.members
  pure s!"\{ name := {leanStr s.name}, size := {s.shape.inlineSize}, members := {listLit (some 2) ms}, isResource := {leanBool s.resource} }"

private def irTableLit (lib : IrLibrary) (t : IrTable) : Except String String := do
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let ty ← irTypeLit lib emitFuel m.type
    pure s!"\{ ordinal := {m.ordinal}, name := {leanStr m.name}, ty := {ty} }") t.members
  pure s!"\{ name := {leanStr t.name}, members := {listLit (some 2) ms}, isResource := {leanBool t.resource} }"

private def irUnionLit (lib : IrLibrary) (u : IrUnion) : Except String String := do
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let ty ← irTypeLit lib emitFuel m.type
    pure s!"\{ ordinal := {m.ordinal}#64, name := {leanStr m.name}, ty := {ty} }") u.members
  pure s!"\{ name := {leanStr u.name}, members := {listLit (some 2) ms}, strict := {leanBool u.strict}, isResource := {leanBool u.resource} }"

private def irEnumLit (e : IrEnum) : Except String String := do
  let p ← FidlgenCurry.Lower.lowerPrim e.subtype
  let _ ← FidlgenCurry.Lower.enumMemberRawVals p e.members
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let raw ← FidlgenCurry.Lower.parseEnumRaw p m.value
    pure s!"({leanStr m.name}, {raw})") e.members
  pure s!"\{ name := {leanStr e.name}, subtype := {primLit p}, strict := {leanBool e.strict}, members := [{String.intercalate ", " ms}] }"

private def irBitsLit (b : IrBits) : Except String String := do
  let p ← FidlgenCurry.Lower.lowerPrim b.subtype
  let _ ← FidlgenCurry.Lower.validateBitsMembers p b.mask b.members
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let raw ← FidlgenCurry.Lower.parseBitsRaw p m.value
    pure s!"({leanStr m.name}, {raw})") b.members
  pure s!"\{ name := {leanStr b.name}, subtype := {primLit p}, strict := {leanBool b.strict}, mask := {hex b.mask}, members := [{String.intercalate ", " ms}] }"

private def irMethodLit (lib : IrLibrary) (m : IrMethod) : Except String String := do
  let req ← optIrTypeLit lib m.requestPayload
  let resp ← optIrTypeLit lib m.responsePayload
  pure (
    s!"\{\n" ++
    s!"    name := {leanStr m.name}\n" ++
    s!"    ordinal := {leanBv 64 m.ordinal}\n" ++
    s!"    strict := {leanBool m.strict}\n" ++
    s!"    hasRequest := {leanBool m.hasRequest}\n" ++
    s!"    hasResponse := {leanBool m.hasResponse}\n" ++
    s!"    requestPayload := {req}\n" ++
    s!"    responsePayload := {resp}\n" ++
    "  }"
  )

private def irProtoLit (lib : IrLibrary) (p : IrProtocol) : Except String String := do
  let openLit ← irOpennessLit p.openness
  let ms ← FidlgenCurry.Lower.mapE (irMethodLit lib) p.methods
  let trLine :=
    if p.protocolTransport == "Channel" then ""
    else s!"  protocolTransport := {leanStr p.protocolTransport}\n"
  pure (
    s!"\{\n" ++
    s!"  name := {leanStr p.name}\n" ++
    s!"  openness := {openLit}\n" ++
    trLine ++
    s!"  methods := {listLit (some 1) ms}\n" ++
    "}"
  )

/-! ### Transitive External Dependency Collection -/

private def typeIdentRefs : Nat → FidlgenCurry.Ir.IrType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .identifier name _ _ => [name]
    | .vector elem _ _ _ => typeIdentRefs fuel elem
    | .array elem _ _ => typeIdentRefs fuel elem
    | _ => []

private def dedupStrs : List String → List String → List String
  | [], _ => []
  | x :: xs, seen =>
    if seen.contains x then dedupStrs xs seen
    else x :: dedupStrs xs (x :: seen)

structure ExternalDeps where
  depStructs : List IrStruct := []
  depTables : List IrTable := []
  depUnions : List IrUnion := []
  depEnums : List IrEnum := []
  depBits : List IrBits := []
  externalProtocols : List String := []

/-- Collect transitively reachable external dependency declarations for `lib`,
    failing closed with `Except.error` if the dependency closure exhausts `fuel`. -/
def collectExternalDeps (lib : IrLibrary) (fuel : Nat := emitFuel) :
    Except String ExternalDeps := do
  let seedTypes : List FidlgenCurry.Ir.IrType :=
    lib.structs.flatMap (fun s => s.members.map (·.type)) ++
    lib.tables.flatMap (fun t => t.members.map (·.type)) ++
    lib.unions.flatMap (fun u => u.members.map (·.type)) ++
    lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
      m.requestPayload.toList ++ m.responsePayload.toList))
  let seeds := dedupStrs (seedTypes.flatMap (typeIdentRefs emitFuel)) []
  let stepOnce (names : List String) : List String :=
    names.flatMap fun n =>
      match lib.lookup n with
      | some (.struct s) => s.members.flatMap (fun m => typeIdentRefs emitFuel m.type)
      | some (.table t) => t.members.flatMap (fun m => typeIdentRefs emitFuel m.type)
      | some (.union u) => u.members.flatMap (fun m => typeIdentRefs emitFuel m.type)
      | _ => []
  let rec closure : Nat → List String → Except String (List String)
    | 0, _ => .error s!"library '{lib.name}': external dependency closure exceeded fuel"
    | rem + 1, acc =>
      let fresh := (stepOnce acc).filter (fun n => !acc.contains n)
      if fresh.isEmpty then .ok acc
      else closure rem (acc ++ dedupStrs fresh [])
  let reachable ←
    if seeds.isEmpty then .ok []
    else closure fuel seeds
  return reachable.foldl (fun acc n =>
    match lib.lookupLocal n with
    | some _ => acc
    | none =>
      match lib.lookup n with
      | some (.struct s) => { acc with depStructs := acc.depStructs ++ [s] }
      | some (.table t) => { acc with depTables := acc.depTables ++ [t] }
      | some (.union u) => { acc with depUnions := acc.depUnions ++ [u] }
      | some (.enum e) => { acc with depEnums := acc.depEnums ++ [e] }
      | some (.bits b) => { acc with depBits := acc.depBits ++ [b] }
      | some (.protocol _) => { acc with externalProtocols := acc.externalProtocols ++ [n] }
      | none => acc) {}

/-! ### Module Emission -/

private def irProtoDefName (qualified : String) : String :=
  leanIdent ("irProto_" ++ short qualified)

private def protoThmName (qualified : String) : String :=
  leanIdent ("proto_" ++ short qualified ++ "_matches_ir")

private def typeThmName (qualified : String) : String :=
  leanIdent ("type_" ++ short qualified ++ "_matches_ir")

/-- Split a list into contiguous chunks of at most `n` elements (`n ≥ 1`). -/
private def chunksOf (n : Nat) (xs : List α) : List (List α) :=
  let k := Nat.max 1 n
  let rec go : Nat → List α → List (List α)
    | 0, _ => []
    | _, [] => []
    | fuel + 1, ys => ys.take k :: go fuel (ys.drop k)
  go xs.length xs

/-- Exported Lean symbol names declared in the emitted `IrConformance.lean` module. -/
def exportedSymbols (ns : String) (protos : List FidlProtocol)
    (types : List (String × FidlType)) : List String :=
  let irNs := ns ++ ".IrConformance"
  [s!"{irNs}.irLibrary", s!"{irNs}.library_matches_ir", s!"{irNs}.ir_conformance_ok"] ++
  protos.map (fun p => s!"{irNs}.{protoThmName p.name}") ++
  types.map (fun (n, _) => s!"{irNs}.{typeThmName n}")

/-- Emit the complete kernel-checked IR-conformance proof module for `lib` (fail-closed). -/
def emitIrConformanceModule (ns : String) (schemaModule : String) (lib : IrLibrary)
    (protos : List FidlProtocol) (types : List (String × FidlType)) : Except String String := do
  if lib.protocols.length != protos.length then
    throw s!"library '{lib.name}': IR protocol count {lib.protocols.length} != lowered {protos.length}"
  let ext ← collectExternalDeps lib
  let irProtoDefs ← FidlgenCurry.Lower.mapE (fun p => do
    let body ← irProtoLit lib p
    pure (
      s!"/-- Parsed FIDL JSON IR declaration for protocol `{p.name}`. -/\n" ++
      s!"def {irProtoDefName p.name} : IrProtocolDecl :=\n  {body}\n"
    )) lib.protocols
  let structsLits ← FidlgenCurry.Lower.mapE (irStructLit lib) lib.structs
  let tablesLits ← FidlgenCurry.Lower.mapE (irTableLit lib) lib.tables
  let unionsLits ← FidlgenCurry.Lower.mapE (irUnionLit lib) lib.unions
  let enumsLits ← FidlgenCurry.Lower.mapE irEnumLit lib.enums
  let bitsLits ← FidlgenCurry.Lower.mapE irBitsLit lib.bits
  let depStructsLits ← FidlgenCurry.Lower.mapE (irStructLit lib) ext.depStructs
  let depTablesLits ← FidlgenCurry.Lower.mapE (irTableLit lib) ext.depTables
  let depUnionsLits ← FidlgenCurry.Lower.mapE (irUnionLit lib) ext.depUnions
  let depEnumsLits ← FidlgenCurry.Lower.mapE irEnumLit ext.depEnums
  let depBitsLits ← FidlgenCurry.Lower.mapE irBitsLit ext.depBits
  let optField (label : String) (items : List String) : List String :=
    if items.isEmpty then []
    else [s!"  {label} := {listLit (some 1) items}"]
  let libFields : List String :=
    [s!"  name := {leanStr lib.name}"] ++
    optField "protocols" (lib.protocols.map (fun p => irProtoDefName p.name)) ++
    optField "structs" structsLits ++
    optField "tables" tablesLits ++
    optField "unions" unionsLits ++
    optField "enums" enumsLits ++
    optField "bits" bitsLits ++
    optField "depStructs" depStructsLits ++
    optField "depTables" depTablesLits ++
    optField "depUnions" depUnionsLits ++
    optField "depEnums" depEnumsLits ++
    optField "depBits" depBitsLits ++
    optField "externalProtocols" (ext.externalProtocols.map leanStr)
  let irLibDef :=
    s!"/-- Parsed FIDL JSON IR library declaration for `{lib.name}`. -/\n" ++
    "def irLibrary : IrLibraryDecl := {\n" ++
    String.intercalate "\n" libFields ++ "\n" ++
    "}\n"
  let typeEntries : List (String × String × String) :=
    types.map fun (n, _) =>
      let thm := typeThmName n
      let stmt := s!"FidlNamedTypeMatchesIr irLibrary {leanStr n} {ns}.{typeDefName n}"
      (thm, s!"/-- Generated `FidlType` `{ns}.{typeDefName n}` matches `.fidl.json` IR `{n}`. -/\ntheorem {thm} :\n    {stmt} :=\n  rfl\n", stmt)
  let protoEntries : List (String × String × String) :=
    protos.map fun p =>
      let thm := protoThmName p.name
      let stmt := s!"FidlProtocolMatchesIr irLibrary {irProtoDefName p.name} {ns}.{protoDefName p.name}"
      (thm, s!"/-- Generated `FidlProtocol` `{ns}.{protoDefName p.name}` matches `.fidl.json` IR `{p.name}`. -/\ntheorem {thm} :\n    {stmt} :=\n  rfl\n", stmt)
  let env ← FidlgenCurry.Lower.collectTypeEnvChecked lib protos types
  let envArg := if env.isEmpty then "[]" else s!"{ns}.typeEnv"
  let libStmt := s!"FidlLibraryMatchesIr irLibrary {ns}.protocols {ns}.types {envArg}"
  let libThm :=
    s!"/-- All generated protocols, named types, and recursive `typeEnv` of `{lib.name}` match `irLibrary`. -/\n" ++
    s!"theorem library_matches_ir :\n    {libStmt} :=\n  ⟨rfl, rfl, rfl⟩\n"
  let allEntries := [("library_matches_ir", libThm, libStmt)] ++ protoEntries ++ typeEntries
  let conjBlock : String :=
    if allEntries.length ≤ 48 then
      let stmt := String.intercalate " ∧\n    " (allEntries.map (·.2.2) ++ ["True"])
      let prf := "⟨" ++ String.intercalate ",\n   " (allEntries.map (·.1) ++ ["trivial"]) ++ "⟩"
      "/-- Conjunction of every IR-conformance theorem in this module (audited by `lean_proof_axiom_test`). -/\n" ++
      s!"theorem ir_conformance_ok :\n    {stmt} :=\n  {prf}\n"
    else
      let chunks := (chunksOf 24 allEntries).zipIdx
      let chunkDecls := chunks.map fun (ch, i) =>
        let propBody := String.intercalate " ∧\n    " (ch.map (·.2.2) ++ ["True"])
        let proofBody := "⟨" ++ String.intercalate ",\n   " (ch.map (·.1) ++ ["trivial"]) ++ "⟩"
        s!"private def ir_conformance_chunk_{i} : Prop :=\n    {propBody}\n\n" ++
        s!"private theorem ir_conformance_chunk_{i}_ok : ir_conformance_chunk_{i} :=\n  {proofBody}\n"
      let topStmt := String.intercalate " ∧\n    "
        (chunks.map (fun (_, i) => s!"ir_conformance_chunk_{i}") ++ ["True"])
      let topProof := "⟨" ++ String.intercalate ",\n   "
        (chunks.map (fun (_, i) => s!"ir_conformance_chunk_{i}_ok") ++ ["trivial"]) ++ "⟩"
      String.intercalate "\n" chunkDecls ++ "\n" ++
      "/-- Conjunction of every IR-conformance theorem in this module (chunked for parallel elaboration). -/\n" ++
      s!"theorem ir_conformance_ok :\n    {topStmt} :=\n  {topProof}\n"
  pure (
    "/-\n" ++
    s!"Build-time kernel-checked FIDL JSON IR conformance proofs for `{lib.name}`.\n\n" ++
    "GENERATED by `//tools/fidl/fidlgen_curry` at Bazel build time. DO NOT EDIT.\n" ++
    "Pure term-mode kernel definitional equality (`rfl`) only -- zero tactics, pure kernel axioms.\n" ++
    "Independent raw-JSON parity of `irLibrary` against `*.fidl.json` is verified by `verify_ir_literal.py`.\n" ++
    "-/\n" ++
    s!"import {TcbPaths.fidlSchemaModule}\n" ++
    s!"import {TcbPaths.fidlIrModule}\n" ++
    s!"import {schemaModule}\n\n" ++
    s!"namespace {ns}.IrConformance\n\n" ++
    (if env.isEmpty then "" else "set_option maxRecDepth 2048\n\n") ++
    s!"open {TcbPaths.fidlSchemaNs}\n" ++
    s!"open {TcbPaths.fidlIrNs}\n\n" ++
    (if irProtoDefs.isEmpty then "" else String.intercalate "\n" irProtoDefs ++ "\n") ++
    irLibDef ++ "\n" ++
    String.intercalate "\n" (allEntries.map (·.2.1)) ++ "\n" ++
    conjBlock ++ "\n" ++
    s!"end {ns}.IrConformance\n"
  )

end FidlgenCurry.EmitIrConformance
