-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-
`fidlgen_curry`: build-time FIDL code & proof generator for Curry.

Standalone schema / IR-conformance / decoder invocation:
```
fidlgen_curry --ir <in.fidl.json> [--dep-ir <dep.fidl.json> ...]
              [--protocols <p1,p2,...>] --namespace <LeanNS>
              [--crate-name <crate>] [--fidl-crate-name <fidl_crate>]
              [--schema-module <Lean.Module.Of.Schema>]
              [--out-schema|--emit-schema <Schema.lean>]
              [--emit-ir-conformance <IrConformance.lean>]
              [--decoders-namespace <Lean.Decoders.NS> --emit-spec-decoders <Decoders.lean>]
```

Single-invocation directory mode (single IR parse & lowering pass + `manifest.json`):
```
fidlgen_curry --ir <in.fidl.json> [--dep-ir <dep.fidl.json> ...]
              [--protocols <p1,p2,...>] [--namespace <LeanNS>]
              --out-dir <dir>
              --emit <comma-list: schema,ir-conformance,coding-table-rs,coding-table-lean,unified-rs>
              [--facets <comma-list: types,coding_table,server,async_client,sync_client,persist>]
              [--arch arm64|x86_64|riscv64]
              [--crate-name <crate>] [--fidl-crate-name <fidl_crate>]
              [--schema-module <Lean.Module.Of.Schema>]
              [--table-namespace <Lean.Table.NS>] [--coding-table-sym <SYM>]
```

Pipeline (all pure except file I/O):
1. `FidlgenCurry.Ir.parseLibrary`: `*.fidl.json` → `IrLibrary` (plus optional `--protocols` filter).
2. `FidlgenCurry.Lower.validateLayoutHints` & `FidlgenCurry.Verify.LayoutCheck.validateIrLayouts`
   (plus `extractJsonSelectors` & `validateIrOrdinalsWith` when protocols are present):
   first-principles FIDL v2 layout and RFC-0029 SHA-256 ordinal validation.
3. `FidlgenCurry.Lower.lowerIrToSchema`: `IrLibrary` → trusted `FidlProtocol`s / `FidlType`s.
4. Emit any requested standalone schema/IR-conformance/decoder outputs and/or single-invocation
   `--out-dir` bundle + `manifest.json`.
-/
import Lean.Data.Json
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Schema
import tools.fidl.fidlgen_curry.schema.Decoders
import tools.fidl.fidlgen_curry.schema.IrConformance
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitLeanTable
import tools.fidl.fidlgen_curry.codegen.lean.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.crate.Crate
import tools.fidl.fidlgen_curry.verify.LayoutCheck

open FidlgenCurry
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.CodingTable
open FidlgenCurry.Codegen.Rust.Crate (CrateFacet CrateConfig closeFacets validCrateFacetDisplay validateFacetSet emitUnifiedCrate)

/-- Parsed command-line options. -/
structure Options where
  ir : Option String := none
  depIrs : List String := []
  protocols : List String := []
  extraTypes : List String := []
  ns : Option String := none
  crate : Option String := none
  fidlCrate : Option String := none
  schemaModule : Option String := none
  outSchema : Option String := none
  outIrConformance : Option String := none
  decodersNs : Option String := none
  outSpecDecoders : Option String := none
  -- Single-invocation `--out-dir` mode options.
  outDir : Option String := none
  emit : List String := []
  facets : List String := []
  facetsSpecified : Bool := false
  arch : String := "arm64"
  tableNs : Option String := none
  codingTableSym : Option String := none

/-- Split a comma-separated list of tokens, trimming whitespace and dropping empties. -/
private def splitCsv (raw : String) : List String :=
  (raw.splitOn ",").filterMap fun tok =>
    let t := tok.trimAscii.toString
    if t.isEmpty then none else some t

/-- Split a comma-separated list of tokens, trimming whitespace and rejecting empty tokens. -/
private def splitCsvStrict (flagName : String) (raw : String) : Except String (List String) :=
  (raw.splitOn ",").mapM fun tok =>
    let t := tok.trimAscii.toString
    if t.isEmpty then .error s!"{flagName} must not contain empty or whitespace-only entries"
    else .ok t

/-- Parse `--flag value` pairs (plus `--arch=`, `--emit=`, `--facets=`, `--out-dir=`,
    `--protocols=`, and `--extra-types=` forms). -/
def parseArgs : List String → Options → Except String Options
  | [], o => .ok o
  | "--ir" :: v :: rest, o => parseArgs rest { o with ir := some v }
  | "--dep-ir" :: v :: rest, o => parseArgs rest { o with depIrs := o.depIrs ++ [v] }
  | "--protocols" :: v :: rest, o => parseArgs rest { o with protocols := o.protocols ++ splitCsv v }
  | "--extra-types" :: v :: rest, o => do
    let toks ← splitCsvStrict "--extra-types" v
    parseArgs rest { o with extraTypes := o.extraTypes ++ toks }
  | "--namespace" :: v :: rest, o => parseArgs rest { o with ns := some v }
  | "--crate-name" :: v :: rest, o => parseArgs rest { o with crate := some v }
  | "--fidl-crate-name" :: v :: rest, o => parseArgs rest { o with fidlCrate := some v }
  | "--schema-module" :: v :: rest, o => parseArgs rest { o with schemaModule := some v }
  | "--out-schema" :: v :: rest, o => parseArgs rest { o with outSchema := some v }
  | "--emit-schema" :: v :: rest, o => parseArgs rest { o with outSchema := some v }
  | "--emit-ir-conformance" :: v :: rest, o => parseArgs rest { o with outIrConformance := some v }
  | "--decoders-namespace" :: v :: rest, o => parseArgs rest { o with decodersNs := some v }
  | "--emit-spec-decoders" :: v :: rest, o => parseArgs rest { o with outSpecDecoders := some v }
  | "--out-dir" :: v :: rest, o => parseArgs rest { o with outDir := some v }
  | "--emit" :: v :: rest, o => parseArgs rest { o with emit := o.emit ++ splitCsv v }
  | "--facets" :: v :: rest, o =>
    parseArgs rest { o with facets := o.facets ++ splitCsv v, facetsSpecified := true }
  | "--arch" :: v :: rest, o => parseArgs rest { o with arch := v }
  | "--table-namespace" :: v :: rest, o => parseArgs rest { o with tableNs := some v }
  | "--coding-table-sym" :: v :: rest, o => parseArgs rest { o with codingTableSym := some v }
  | a :: rest, o =>
    if let some v := a.dropPrefix? "--arch=" then
      parseArgs rest { o with arch := v.toString }
    else if let some v := a.dropPrefix? "--emit=" then
      parseArgs rest { o with emit := o.emit ++ splitCsv v.toString }
    else if let some v := a.dropPrefix? "--facets=" then
      parseArgs rest { o with facets := o.facets ++ splitCsv v.toString, facetsSpecified := true }
    else if let some v := a.dropPrefix? "--out-dir=" then
      parseArgs rest { o with outDir := some v.toString }
    else if let some v := a.dropPrefix? "--protocols=" then
      parseArgs rest { o with protocols := o.protocols ++ splitCsv v.toString }
    else if let some v := a.dropPrefix? "--extra-types=" then
      match splitCsvStrict "--extra-types" v.toString with
      | .ok toks => parseArgs rest { o with extraTypes := o.extraTypes ++ toks }
      | .error e => .error e
    else
      .error s!"unrecognized argument '{a}'"

/-- Usage string. -/
def usage : String :=
  "usage: fidlgen_curry --ir <in.fidl.json> [--dep-ir <dep.fidl.json> ...] [--protocols <p1,p2,...>] [--extra-types <t1,t2,...>]\n" ++
  "                     [--namespace <LeanNS>] [--crate-name <crate>] [--fidl-crate-name <fidl_crate>]\n" ++
  "                     [--schema-module <Lean.Module>] [--out-schema|--emit-schema <Schema.lean>]\n" ++
  "                     [--emit-ir-conformance <IrConformance.lean>]\n" ++
  "                     [--decoders-namespace <Lean.Decoders.NS>] [--emit-spec-decoders <Decoders.lean>]\n" ++
  "                     [--out-dir <dir> --emit <schema,ir-conformance,coding-table-rs,coding-table-lean,unified-rs>\n" ++
  "                      [--facets <types,coding_table,server,async_client,sync_client,persist>]\n" ++
  "                      [--arch arm64|x86_64|riscv64] [--table-namespace <NS>] [--coding-table-sym <SYM>]]"

/-- Typed artifact facets supported in single-invocation `--out-dir --emit ...` mode.
    Accepts both canonical kebab-case (`coding-table-rs`, ...) and
    snake_case (`coding_table_rs`, ...) CLI tokens. -/
private inductive EmitFacet where
  | schema
  | irConformance
  | codingTableRs
  | codingTableLean
  | unifiedRs
  deriving BEq, DecidableEq, Repr

private def EmitFacet.parse? : String → Option EmitFacet
  | "schema" => some .schema
  | "ir-conformance" | "ir_conformance" => some .irConformance
  | "coding-table-rs" | "coding_table_rs" => some .codingTableRs
  | "coding-table-lean" | "coding_table_lean" => some .codingTableLean
  | "unified-rs" | "unified_rs" => some .unifiedRs
  | _ => none

/-- Canonical snake_case facet identifier written to `manifest.json` (`schema_version = 1`). -/
private def EmitFacet.canonicalName : EmitFacet → String
  | .schema => "schema"
  | .irConformance => "ir_conformance"
  | .codingTableRs => "coding_table_rs"
  | .codingTableLean => "coding_table_lean"
  | .unifiedRs => "unified_rs"

private def validEmitDisplay : List String :=
  ["schema", "ir-conformance", "coding-table-rs", "coding-table-lean", "unified-rs"]

/-- Deduplicate parsed facets while preserving first-occurrence order. -/
private def dedupFacets : List EmitFacet → List EmitFacet → List EmitFacet
  | _, [] => []
  | seen, x :: xs =>
    if seen.contains x then dedupFacets seen xs
    else x :: dedupFacets (x :: seen) xs

/-- Metadata recorded for one artifact written in `--out-dir` mode. -/
private structure ManifestArtifact where
  kind : String
  file : String
  bytes : Nat
  namespaceName : Option String := none
  facets : Option (List String) := none
  symbols : List String := []

/-- Collect the primary exported Lean declarations emitted by `EmitSchema`. -/
private def schemaLeanSymbols (ns : String) (protos : List Sdk.Vx.Tcb.Fidl.Schema.FidlProtocol) :
    List String :=
  let protoSyms := protos.map fun p => s!"{ns}.{EmitSchema.protoDefName p.name}"
  let methodSyms := protos.flatMap fun p =>
    p.methods.map fun m => s!"{ns}.{EmitSchema.methodDefName p.name m.name}"
  protoSyms ++ methodSyms

/-- Require an option. -/
def need (name : String) : Option String → Except String String
  | some v => .ok v
  | none => .error s!"missing required option {name}\n{usage}"

/-- Render a deterministic, hermetic `manifest.json` describing all `--out-dir` outputs. -/
private def renderManifestJson (lib : Ir.IrLibrary) (protos : List Sdk.Vx.Tcb.Fidl.Schema.FidlProtocol)
    (ns : Option String) (crate : Option String) (fidlCrate : Option String) (archName : String)
    (codingTableWords : Option Nat) (codingTableSymbol : Option String)
    (artifacts : List ManifestArtifact) : String :=
  let artifactObjs : List Lean.Json := artifacts.map fun a =>
    let nsFields := match a.namespaceName with
      | some v => [("namespace", Lean.Json.str v)]
      | none => []
    let facetFields := match a.facets with
      | some fs => [("facets", Lean.Json.arr (fs.map Lean.Json.str).toArray)]
      | none => []
    Lean.Json.mkObj (
      [ ("kind", Lean.Json.str a.kind),
        ("file", Lean.Json.str a.file),
        ("bytes", Lean.Json.num a.bytes) ] ++
      nsFields ++
      facetFields ++
      [ ("symbols", Lean.Json.arr (a.symbols.map Lean.Json.str).toArray) ]
    )
  let baseFields : List (String × Lean.Json) := [
    ("schema_version", Lean.Json.num 1),
    ("library", Lean.Json.str lib.name),
    ("arch", Lean.Json.str archName)
  ]
  let nsField := match ns with
    | some v => [("namespace", Lean.Json.str v)]
    | none => []
  let crateField := match crate with
    | some v => [("crate_name", Lean.Json.str v)]
    | none => []
  let fidlCrateField := match fidlCrate with
    | some v => [("fidl_crate_name", Lean.Json.str v)]
    | none => []
  let tableField := match codingTableWords with
    | some n => [("coding_table_words", Lean.Json.num n)]
    | none => []
  let tableSymField := match codingTableSymbol with
    | some s => [("coding_table_symbol", Lean.Json.str s)]
    | none => []
  let tailFields : List (String × Lean.Json) := [
    ("protocols", Lean.Json.arr (protos.map (fun p => Lean.Json.str p.name)).toArray),
    ("emit", Lean.Json.arr (artifacts.map (fun a => Lean.Json.str a.kind)).toArray),
    ("artifacts", Lean.Json.arr artifactObjs.toArray)
  ]
  Lean.Json.pretty (Lean.Json.mkObj (
    baseFields ++ nsField ++ crateField ++ fidlCrateField ++ tableField ++ tableSymField ++ tailFields
  )) ++ "\n"

/-- Normalize an `Option String` so empty strings are treated as `none`. -/
private def nonEmptyOpt? : Option String → Option String
  | some s => if s.isEmpty then none else some s
  | none => none

/-- Fail-closed coding-table compilation using a pre-validated `FidlTypeEnv`. -/
private def compileCodingTableIO (irPath : String) (lib : Ir.IrLibrary)
    (protos : List Sdk.Vx.Tcb.Fidl.Schema.FidlProtocol)
    (types : List (String × Sdk.Vx.Tcb.Fidl.Schema.FidlType))
    (typeEnv : Sdk.Vx.Tcb.Fidl.Schema.FidlTypeEnv) : IO CompiledCodingTable := do
  match compileLibrarySchema {
    name := lib.name
    protocols := protos
    types := types
    typeEnv := typeEnv
  } with
  | .ok c => pure c
  | .error e => throw (IO.userError s!"{irPath}: coding table compilation failed: {e}")

/-- Execute single-invocation `--out-dir --emit ... --arch ...` mode over the already-parsed
    and lowered `(lib, protos, types, typeEnv)`. -/
private def runOutDirMode (opts : Options) (targetAbi : TargetAbi)
    (irPath : String) (outDir : String)
    (lib : Ir.IrLibrary) (protos : List Sdk.Vx.Tcb.Fidl.Schema.FidlProtocol)
    (types : List (String × Sdk.Vx.Tcb.Fidl.Schema.FidlType))
    (typeEnv : Sdk.Vx.Tcb.Fidl.Schema.FidlTypeEnv)
    (get : String → Option String → IO String) : IO Unit := do
  if opts.emit.isEmpty then
    throw (IO.userError s!"--out-dir requires a non-empty --emit list ({String.intercalate "," validEmitDisplay})\n{usage}")
  let mut parsedFacets : List EmitFacet := []
  for rawTok in opts.emit do
    match EmitFacet.parse? rawTok with
    | none =>
      throw (IO.userError s!"unknown --emit kind '{rawTok}' (expected one of: {String.intercalate ", " validEmitDisplay})")
    | some facet =>
      parsedFacets := parsedFacets ++ [facet]
  let facets := dedupFacets [] parsedFacets
  if opts.facetsSpecified && !facets.contains .unifiedRs then
    throw (IO.userError s!"--facets requires --emit unified-rs\n{usage}")
  let closedCrateFacetsOpt : Option (List CrateFacet) ←
    if facets.contains .unifiedRs then
      let requested : List CrateFacet ←
        if !opts.facetsSpecified then
          pure ({ target := targetAbi } : CrateConfig).facets
        else if opts.facets.isEmpty then
          throw (IO.userError s!"--facets requires a non-empty comma-separated list ({String.intercalate ", " validCrateFacetDisplay})\n{usage}")
        else do
          let mut acc : List CrateFacet := []
          for rawTok in opts.facets do
            match CrateFacet.parse? rawTok with
            | some cf => acc := acc ++ [cf]
            | none =>
              throw (IO.userError s!"unknown --facets entry '{rawTok}' (expected one of: {String.intercalate ", " validCrateFacetDisplay})")
          pure acc
      let closed := closeFacets requested
      match validateFacetSet closed with
      | .ok () => pure (some closed)
      | .error e => throw (IO.userError e)
    else
      pure none
  let unifiedUsesCodingTable :=
    match closedCrateFacetsOpt with
    | some cfs => cfs.contains .codingTable
    | none => false
  if facets.contains .codingTableRs || unifiedUsesCodingTable then
    if let some sym := opts.codingTableSym then
      if sym != codingTableStaticName then
        throw (IO.userError s!"--coding-table-sym '{sym}' conflicts with emitted Rust static '{codingTableStaticName}'")
  let outPath := System.FilePath.mk outDir
  IO.FS.createDirAll outPath
  let needsCodingTable :=
    facets.contains .codingTableRs || facets.contains .codingTableLean || unifiedUsesCodingTable
  let compiledOpt : Option CompiledCodingTable ←
    if needsCodingTable then
      some <$> compileCodingTableIO irPath lib protos types typeEnv
    else
      pure none
  let unifiedCfgOpt : Option CrateConfig :=
    closedCrateFacetsOpt.map fun closed => {
      target := targetAbi
      facets := closed
      crateName := opts.fidlCrate
      discoverables := lib.discoverables
    }
  let mut written : List ManifestArtifact := []
  let writeArtifact (facet : EmitFacet) (fileName content : String)
      (nsOpt : Option String) (syms : List String)
      (facetsOpt : Option (List String) := none) : IO ManifestArtifact := do
    IO.FS.writeFile (outPath / fileName) content
    pure ({
      kind := facet.canonicalName
      file := fileName
      bytes := content.utf8ByteSize
      namespaceName := nsOpt
      facets := facetsOpt
      symbols := syms
    } : ManifestArtifact)
  for facet in facets do
    match facet with
    | .schema =>
      let ns ← get "--namespace" opts.ns
      match EmitSchema.emitSchemaModuleChecked ns lib protos types with
      | .ok content =>
        written := written ++ [← writeArtifact facet "Schema.lean" content (some ns) (schemaLeanSymbols ns protos)]
      | .error e =>
        throw (IO.userError s!"{irPath}: schema emission failed: {e}")
    | .irConformance =>
      let ns ← get "--namespace" opts.ns
      let schemaModule ← get "--schema-module" opts.schemaModule
      match EmitIrConformance.emitIrConformanceModule ns schemaModule lib protos types with
      | .ok content =>
        written := written ++ [← writeArtifact facet "IrConformance.lean" content (some (ns ++ ".IrConformance"))
          (EmitIrConformance.exportedSymbols ns protos types)]
      | .error e =>
        throw (IO.userError s!"{irPath}: IR conformance emission failed: {e}")
    | .codingTableRs =>
      match compiledOpt with
      | some compiled =>
        let rustCfg : EmitRustTableConfig := {}
        let content := renderRustCodingTable compiled rustCfg
        written := written ++ [← writeArtifact facet "coding_table.rs" content none (rustCodingTableExportedSymbols compiled rustCfg)]
      | none => throw (IO.userError "internal error: missing compiled coding table")
    | .codingTableLean =>
      let ns ← get "--namespace" opts.ns
      match compiledOpt with
      | some compiled =>
        let tableNs := (nonEmptyOpt? opts.tableNs).getD (ns ++ ".Table")
        let tableCfg : EmitLeanTableConfig :=
          match nonEmptyOpt? opts.schemaModule with
          | some sm =>
            let rawMethodsExpr := s!"_root_.{ns}.protocols.flatMap (·.methods)"
            let methodsExpr :=
              if compiled.protocolMethods.length == compiled.libraryMethods.length then
                rawMethodsExpr
              else
                s!"dedupFidlMethodsByOrdinal ({rawMethodsExpr})"
            { namespaceName := tableNs
              schemaImport := some sm
              expectedMethodsExpr := some methodsExpr
              expectedTypesExpr := some s!"_root_.{ns}.types" }
          | none => { namespaceName := tableNs }
        let file := emitLeanCodingTableFile compiled tableCfg
        let content := renderLeanTableFile file tableCfg.lineWidth
        written := written ++ [← writeArtifact facet "CodingTable.lean" content (some tableNs) file.exportedSymbols]
      | none => throw (IO.userError "internal error: missing compiled coding table")
    | .unifiedRs =>
      match unifiedCfgOpt, closedCrateFacetsOpt with
      | some cfg, some closedFacets =>
        match emitUnifiedCrate cfg lib compiledOpt with
        | .ok modAst =>
          let content := FidlgenCurry.Codegen.Rust.Print.renderModule modAst cfg.lineWidth
          let syms := modAst.exportedSymbols
          let facetLabels := closedFacets.map CrateFacet.label
          written := written ++ [← writeArtifact facet "fidl.rs" content none syms (some facetLabels)]
        | .error e => throw (IO.userError s!"{irPath}: unified Rust crate emission failed: {e}")
      | _, _ => throw (IO.userError "internal error: missing CrateConfig")
  let manifestFidlCrate : Option String :=
    match unifiedCfgOpt with
    | some cfg => some (cfg.resolvedCrateName lib)
    | none =>
      match opts.fidlCrate with
      | some fc => some fc
      | none =>
        if opts.crate.isSome then
          some (({ target := targetAbi, crateName := opts.fidlCrate } : CrateConfig).resolvedCrateName lib)
        else
          none
  let manifestCodingTableSym : Option String :=
    match opts.codingTableSym with
    | some sym => some sym
    | none =>
      if facets.contains .codingTableRs || unifiedUsesCodingTable then some codingTableStaticName
      else none
  let manifest := renderManifestJson lib protos opts.ns opts.crate manifestFidlCrate targetAbi.name
    (compiledOpt.map (·.blob.length)) manifestCodingTableSym written
  IO.FS.writeFile (outPath / "manifest.json") manifest

/-- Write `content` to `path`, creating parent directories when needed. -/
private def writeFileEnsuringParent (path content : String) : IO Unit := do
  if let some parent := (System.FilePath.mk path).parent then
    if !parent.toString.isEmpty then
      IO.FS.createDirAll parent
  IO.FS.writeFile path content

/-- Run the generator; returns a process exit code. -/
def run (args : List String) : IO UInt32 := do
  let opts ← match parseArgs args {} with
    | .ok o => pure o
    | .error e => throw (IO.userError s!"{e}\n{usage}")
  let targetAbi ← match TargetAbi.ofName? opts.arch with
    | some abi => pure abi
    | none =>
      throw (IO.userError s!"unsupported --arch '{opts.arch}' (expected arm64, x86_64, or riscv64)")
  let get (n : String) (v : Option String) : IO String :=
    match need n v with
    | .ok s => pure s
    | .error e => throw (IO.userError e)
  if opts.outDir.isNone && !opts.emit.isEmpty then
    throw (IO.userError s!"--emit requires --out-dir <dir>\n{usage}")
  if opts.outDir.isNone && opts.facetsSpecified then
    throw (IO.userError s!"--facets requires --out-dir <dir> with --emit unified-rs\n{usage}")
  let irPath ← get "--ir" opts.ir
  let text ← IO.FS.readFile irPath
  let mainJson ← match Lean.Json.parse text with
    | .ok j => pure j
    | .error e => throw (IO.userError s!"{irPath}: IR parse error: invalid JSON: {e}")
  let parsedLib0 ← match Ir.parseLibrary mainJson with
    | .ok l => pure l
    | .error e => throw (IO.userError s!"{irPath}: IR parse error: {e}")
  let mut loadedDeps : List Ir.IrDepLibrary := []
  let mut depJsons : List Lean.Json := []
  for dp in opts.depIrs do
    let dtext ← IO.FS.readFile dp
    let dj ← match Lean.Json.parse dtext with
      | .ok j => pure j
      | .error e => throw (IO.userError s!"{dp}: dependency IR parse error: invalid JSON: {e}")
    match Ir.parseLibrary dj with
    | .ok dl =>
      loadedDeps := loadedDeps ++ [dl.toDep]
      depJsons := depJsons ++ [dj]
    | .error e => throw (IO.userError s!"{dp}: dependency IR parse error: {e}")
  let parsedLib := { parsedLib0 with deps := loadedDeps }
  let lib ←
    if opts.protocols.isEmpty && opts.extraTypes.isEmpty then
      pure parsedLib
    else if opts.protocols.isEmpty then
      throw (IO.userError s!"{irPath}: protocol filter error: --extra-types requires non-empty --protocols")
    else
      match Ir.filterLibraryByProtocols parsedLib opts.protocols opts.extraTypes with
      | .ok l => pure l
      | .error e => throw (IO.userError s!"{irPath}: protocol filter error: {e}")
  match Lower.validateLayoutHints lib with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"{irPath}: layout translation validation failed: {e}")
  match FidlgenCurry.Verify.LayoutCheck.validateIrLayouts lib with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"{irPath}: first-principles layout validation failed: {e}")
  if !lib.protocols.isEmpty then
    let sels ← match FidlgenCurry.Verify.LayoutCheck.extractJsonSelectors mainJson depJsons with
      | .ok s => pure s
      | .error e => throw (IO.userError s!"{irPath}: selector extraction failed: {e}")
    match FidlgenCurry.Verify.LayoutCheck.validateIrOrdinalsWith sels lib with
    | .ok () => pure ()
    | .error e => throw (IO.userError s!"{irPath}: method ordinal validation failed: {e}")
  let (protos, types) ← match Lower.lowerIrToSchema lib with
    | .ok r => pure r
    | .error e => throw (IO.userError s!"{irPath}: lowering failed: {e}")
  let typeEnv ← match Lower.collectTypeEnvChecked lib protos types with
    | .ok env => pure env
    | .error e => throw (IO.userError s!"{irPath}: type environment resolution failed: {e}")
  if !FidlgenCurry.Verify.LayoutCheck.fidlLibraryRefsWfBool typeEnv protos types then
    throw (IO.userError s!"{irPath}: lowered .ref inlineSize/alignment check failed (`fidlLibraryRefsWfBool`)")
  if let some outDir := opts.outDir then
    runOutDirMode opts targetAbi irPath outDir lib protos types typeEnv get
  if let some p := opts.outSchema then
    let ns ← get "--namespace" opts.ns
    match EmitSchema.emitSchemaModuleChecked ns lib protos types with
    | .ok content => writeFileEnsuringParent p content
    | .error e => throw (IO.userError s!"{irPath}: schema emission failed: {e}")
  if let some p := opts.outIrConformance then
    let ns ← get "--namespace" opts.ns
    let schemaModule ← get "--schema-module" opts.schemaModule
    match EmitIrConformance.emitIrConformanceModule ns schemaModule lib protos types with
    | .ok content => writeFileEnsuringParent p content
    | .error e => throw (IO.userError s!"{irPath}: IR conformance emission failed: {e}")
  if let some p := opts.outSpecDecoders then
    let ns ← get "--namespace" opts.ns
    let schemaModule ← get "--schema-module" opts.schemaModule
    let decodersNs := (nonEmptyOpt? opts.decodersNs).getD (ns ++ ".Decoders")
    match EmitSpecDecoders.emitSpecDecodersModuleChecked ns decodersNs schemaModule lib.discoverables lib protos with
    | .ok content => writeFileEnsuringParent p content
    | .error e => throw (IO.userError s!"{irPath}: spec decoders emission failed: {e}")
  return 0

def main (args : List String) : IO UInt32 := do
  try
    run args
  catch e =>
    IO.eprintln s!"fidlgen_curry: {e}"
    return 1
