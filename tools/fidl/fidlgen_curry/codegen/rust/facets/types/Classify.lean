-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis

/-!
# Structured Rust AST Facet: FIDL Types Classification (`FidlgenCurry.Codegen.Rust.Facets.Types`)

Configuration, reachability, `FieldTypeInfo` / `DeclSummary` memoized classification, and
per-declaration `<Handle>Vec<'a>` / `<Compound>Vec<'a>` specification collection for the
architecture-neutral FIDL Types facet.

Shared FIDL IR analysis (`lookupFullDecl`, `payloadWrapperNames`, `isSizeCyclic`, `irTypeHasOol`,
`RustHandleKind`, `FidlPrimType` helpers), external SDK paths, and compact AST builders live in
`FidlgenCurry.Codegen.Rust.{IrAnalysis, SdkPaths, Builders}`.
-/

open FidlgenCurry.Ir
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis
open Sdk.Vx.Tcb.Fidl.Schema

namespace FidlgenCurry.Codegen.Rust.Facets.Types

export FidlgenCurry.Codegen.Rust.IrAnalysis (
  al8 primToRustTy primRsName subtypeToRustTy? primOfSubtype unsignedCastTy?
  primViewFnName primEncFnName wireScalarWriteFn primHasCursorMethod
  dedupBy lookupFullDecl allStructs allTables allUnions payloadWrapperNames
  isSizeCyclic computeCyclicDecls isEmittableStruct isEmittableTable isEmittableUnion
  irTypeHasOol compoundVecTypeName
)

abbrev typeFuel : Nat := irAnalysisFuel
abbrev HandleKind := RustHandleKind
abbrev HandleKind.toRustTy := RustHandleKind.rustTy
abbrev classifyHandleKind := RustHandleKind.classify
abbrev endpointHandleKind := RustHandleKind.classifyEndpoint
abbrev handleVecTypeName := RustHandleKind.vecTypeName

/-! ## 1. Configuration & Constant Literal Parsing -/

/-- Layout strategy for emitted Rust user types (`struct`, `table`, `union`). -/
inductive TypeLayoutMode where
  /-- Zero-copy borrowed wire views (`BoolVec<'a>`, `ScalarVec<'a, T>`, `StringVec<'a>`,
      `OptStringVec<'a>`, `EncodedView<'a>`, `<Handle>Vec<'a>`, `<Compound>Vec<'a>`). -/
  | wireView
  /-- Rust slice-backed representation (`&'a [T]`, `&'a [&'a str]`) for RFC-0120 persistence. -/
  | sliceOwned
  deriving BEq, DecidableEq, Repr, Inhabited

/-- How `impl vx_fidl::endpoints::ProtocolMarker` is emitted for each `<Proto>Marker`. -/
inductive MarkerProxyMode where
  /-- Bind `type SynchronousProxy = vx_fidl_async_client::NoSyncProxy;`. -/
  | noSyncProxy
  /-- Bind `type SynchronousProxy = <Proto>SynchronousProxy;`. -/
  | generatedSyncProxy
  /-- Emit `<Proto>Marker` without `impl ProtocolMarker` / `impl DiscoverableProtocolMarker`. -/
  | omitImpl
  deriving BEq, DecidableEq, Repr, Inhabited

/-- Configuration governing structured Rust type generation for one FIDL library. -/
structure TypesConfig where
  layoutMode : TypeLayoutMode := .wireView
  reprCForPod : Bool := false
  hasClientMarkers : Bool := true
  includeUnknownVariants : Bool := true
  emitWireScalarImpls : Bool := false
  emitProtocolOrdinals : Bool := true
  emitProtocolMarkers : Bool := true
  markerProxyMode : MarkerProxyMode := .noSyncProxy
  discoverables : List (String × String) := []
  filterReachable : Bool := false
  standaloneModule : Bool := true
  lineWidth : Nat := 100
  deriving BEq, Repr

/-- Strict decimal (possibly signed) integer literal parser returning `none` on malformed text. -/
def parseIntLit? (s : String) : Option RustLit :=
  if s.startsWith "-" then
    match (s.drop 1).toString.toNat? with
    | some n => some (.signedInt (-(Int.ofNat n)) none)
    | none => none
  else
    match s.toNat? with
    | some n => some (.int n none)
    | none => none

/-- Parse a decimal (possibly signed) FIDL literal string into a structured `RustLit`. -/
def parseIntLit (s : String) : RustLit :=
  (parseIntLit? s).getD (.raw s)

/-- Strict boolean literal parser accepting only `"true"` and `"false"`. -/
def parseBoolLit? : String → Option Bool
  | "true" => some true
  | "false" => some false
  | _ => none

private def isValidFloatMantissa (s : String) : Bool :=
  match s.splitOn "." with
  | [digits] => !digits.isEmpty && digits.all Char.isDigit
  | [intPart, fracPart] =>
    (!intPart.isEmpty || !fracPart.isEmpty) &&
    intPart.all Char.isDigit && fracPart.all Char.isDigit
  | _ => false

private def isValidFloatExponent (s : String) : Bool :=
  let digits :=
    if s.startsWith "+" || s.startsWith "-" then (s.drop 1).toString else s
  !digits.isEmpty && digits.all Char.isDigit

private def normalizeFloatMantissa (m : String) : String :=
  if m.startsWith "." then "0" ++ m
  else if m.endsWith "." then m ++ "0"
  else m

/-- Strict floating-point constant parser mapping IEEE 754 specials (`"inf"`, `"-inf"`,
    `"nan"`) to `<f32|f64>::{INFINITY, NEG_INFINITY, NAN}` and validating numeric literals. -/
def parseFloatExpr? (rsFloatTy val : String) : Option RustExpr :=
  let lower := val.toLower
  if lower == "inf" || lower == "+inf" || lower == "infinity" || lower == "+infinity" then
    some (.pathOf (RustPath.plainAssoc rsFloatTy ["INFINITY"]))
  else if lower == "-inf" || lower == "-infinity" then
    some (.pathOf (RustPath.plainAssoc rsFloatTy ["NEG_INFINITY"]))
  else if lower == "nan" || lower == "+nan" || lower == "-nan" then
    some (.pathOf (RustPath.plainAssoc rsFloatTy ["NAN"]))
  else
    let (neg, unsigned) :=
      if val.startsWith "-" then (true, (val.drop 1).toString)
      else if val.startsWith "+" then (false, (val.drop 1).toString)
      else (false, val)
    match (unsigned.replace "E" "e").splitOn "e" with
    | [m] =>
      if !isValidFloatMantissa m then none
      else
        let normM := normalizeFloatMantissa m
        let body := if normM.contains '.' then normM else normM ++ ".0"
        some (.lit (.raw (if neg then "-" ++ body else body)))
    | [m, exp] =>
      if !isValidFloatMantissa m || !isValidFloatExponent exp then none
      else
        let body := normalizeFloatMantissa m ++ "e" ++ exp
        some (.lit (.raw (if neg then "-" ++ body else body)))
    | _ => none

/-- Format a FIDL primitive constant value as a structured, validated `RustExpr`. -/
def formatConstExpr? (subtype val : String) : Option RustExpr :=
  if subtype == "bool" then
    (parseBoolLit? val).map (fun b => .lit (.bool b))
  else if subtype == "float32" then
    parseFloatExpr? "f32" val
  else if subtype == "float64" then
    parseFloatExpr? "f64" val
  else
    (parseIntLit? val).map RustExpr.lit

/-! ## 2. Reachability & `ScalarVec` Element Discovery -/

private def protocolSeedRefs (lib : IrLibrary) : List String :=
  lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
    (m.requestPayload.map irTypeRefs |>.getD []) ++
    (m.responsePayload.map irTypeRefs |>.getD [])))

/-- Collect all declaration names transitively reachable from protocol method payloads. -/
def reachableProtocolDecls (lib : IrLibrary) : List String :=
  reachableDeclsFrom lib (protocolSeedRefs lib)

/-- Collect all declaration names transitively reachable from protocols AND all local
    emittable structs/tables/unions (so cross-library dep types referenced by local data
    declarations are also emitted when `filterReachable = false`). -/
def reachableLocalAndProtocolDecls (lib : IrLibrary) (cyclicDecls wrappers : List String) :
    List String :=
  let localStructSeeds := (lib.structs.filter (isEmittableStruct cyclicDecls wrappers)).flatMap
    (fun s => s.members.flatMap (fun m => irTypeRefs m.type))
  let localTableSeeds := (lib.tables.filter (isEmittableTable cyclicDecls)).flatMap
    (fun tb => tb.members.flatMap (fun m => irTypeRefs m.type))
  let localUnionSeeds := (lib.unions.filter (isEmittableUnion cyclicDecls)).flatMap
    (fun u => u.members.flatMap (fun m => irTypeRefs m.type))
  reachableDeclsFrom lib (protocolSeedRefs lib ++ localStructSeeds ++ localTableSeeds ++ localUnionSeeds)

/-- Collect enum/bits declaration names referenced as `ScalarVec<'a, T>` elements in `t`. -/
private def collectScalarVecRefsInType (lib : IrLibrary) : Nat → IrType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .vector (.identifier n false _) _ _ _ =>
      match lookupFullDecl lib n with
      | some (.enum en) => if en.members.isEmpty then [] else [n]
      | some (.bits _) => [n]
      | _ => []
    | .vector e _ _ _ | .array e _ _ => collectScalarVecRefsInType lib fuel e
    | _ => []

/-- Collect all enum/bits declaration names used as `ScalarVec<'a, T>` elements across `lib`. -/
def collectScalarVecDecls (lib : IrLibrary) : List String :=
  let fromStructs := (allStructs lib).flatMap (fun s =>
    s.members.flatMap (fun m => collectScalarVecRefsInType lib typeFuel m.type))
  let fromTables := (allTables lib).flatMap (fun tb =>
    tb.members.flatMap (fun m => collectScalarVecRefsInType lib typeFuel m.type))
  let fromUnions := (allUnions lib).flatMap (fun u =>
    u.members.flatMap (fun m => collectScalarVecRefsInType lib typeFuel m.type))
  let fromProtos := lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
    (m.requestPayload.map (collectScalarVecRefsInType lib typeFuel) |>.getD []) ++
    (m.responsePayload.map (collectScalarVecRefsInType lib typeFuel) |>.getD [])))
  dedupStrings (fromStructs ++ fromTables ++ fromUnions ++ fromProtos)

/-! ## 3. Structured Field Type Classification & Memoized `DeclSummary` -/

/-- Structured Rust type classification for a struct/table/union member. -/
structure FieldTypeInfo where
  rustTy : RustTy
  borrows : Bool
  hasHandles : Bool
  supportsEq : Bool
  isPod : Bool
  deriving BEq, Repr

/-- Precomputed per-declaration trait/borrowing summary preventing exponential recomputation on
    DAG-shaped FIDL type graphs. -/
structure DeclSummary where
  borrows : Bool
  hasHandles : Bool
  supportsEq : Bool
  isPod : Bool
  deriving BEq, Repr

private def encodedViewInfo (hasHandles : Bool) : FieldTypeInfo :=
  { rustTy := encodedViewTy
    borrows := true
    hasHandles := hasHandles
    supportsEq := false
    isPod := false }

private def summarizeMembers (isResource : Bool) (maxHandles : Nat) (allowPod : Bool)
    (ms : List FieldTypeInfo) : DeclSummary :=
  let borrows := ms.any (·.borrows)
  let hasH := isResource || maxHandles > 0 || ms.any (·.hasHandles)
  let eq := !hasH && ms.all (·.supportsEq)
  let pod := allowPod && !hasH && !borrows && !ms.isEmpty && ms.all (·.isPod)
  { borrows := borrows, hasHandles := hasH, supportsEq := eq, isPod := pod }

/-- Classify any `IrType` into its structured `FieldTypeInfo` (with import-aware `RustTy`),
    consulting precomputed `cyclicDecls` and `declSummaries` memo table. -/
def classifyFieldTypeWith (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (declSummaries : List (String × DeclSummary)) (cfg : TypesConfig) :
    Nat → IrType → FieldTypeInfo
  | 0, t => encodedViewInfo (t.shape.maxHandles > 0)
  | fuel + 1, t =>
    match t with
    | .primitive s _ =>
      let isFloat := s == "float32" || s == "float64"
      { rustTy := primToRustTy (primOfSubtype s)
        borrows := false, hasHandles := false, supportsEq := !isFloat, isPod := true }
    | .internal s _ =>
      if s == "framework_error" then
        { rustTy := RustTy.i32, borrows := false, hasHandles := false, supportsEq := true, isPod := true }
      else encodedViewInfo false
    | .string _ nullable _ =>
      { rustTy := wrapOptTy nullable (RustTy.strRef (some "a"))
        borrows := true, hasHandles := false, supportsEq := true, isPod := false }
    | .handle subtype objType _ nullable _ =>
      { rustTy := (RustHandleKind.classify subtype objType).rustTy nullable
        borrows := false, hasHandles := true, supportsEq := false, isPod := false }
    | .endpoint role protoName nullable _ =>
      { rustTy := (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers role protoName).rustTy nullable
        borrows := false, hasHandles := true, supportsEq := false, isPod := false }
    | .array elem n sh =>
      match elem with
      | .primitive "uint8" _ =>
        let arrTy := RustTy.array RustTy.u8 (toString n)
        if n > 32 then
          { rustTy := .ref (some "a") false arrTy
            borrows := true, hasHandles := false, supportsEq := true, isPod := false }
        else
          { rustTy := arrTy
            borrows := false, hasHandles := false, supportsEq := true, isPod := true }
      | _ =>
        if n <= 16 then
          let ei := classifyFieldTypeWith lib cyclicDecls wrappers declSummaries cfg fuel elem
          if ei.rustTy == encodedViewTy then encodedViewInfo (sh.maxHandles > 0)
          else
            { rustTy := .array ei.rustTy (toString n)
              borrows := ei.borrows, hasHandles := ei.hasHandles,
              supportsEq := ei.supportsEq, isPod := ei.isPod }
        else encodedViewInfo (sh.maxHandles > 0)
    | .vector elem _ nullable sh =>
      let sliceRef (inner : RustTy) : RustTy :=
        wrapOptTy nullable (.ref (some "a") false (.slice inner))
      let mkScalarVec (elemTy : RustTy) (sliceEq : Bool) : FieldTypeInfo :=
        match cfg.layoutMode with
        | .sliceOwned =>
          { rustTy := sliceRef elemTy, borrows := true, hasHandles := false, supportsEq := sliceEq, isPod := false }
        | .wireView =>
          { rustTy := wrapOptTy nullable (RustTy.named (vecViewsPath "ScalarVec") [.lifetime "a", .ty elemTy])
            borrows := true, hasHandles := false, supportsEq := false, isPod := false }
      let mkHandleVec (hk : RustHandleKind) (elemNullable : Bool) : FieldTypeInfo :=
        match cfg.layoutMode with
        | .sliceOwned =>
          { rustTy := sliceRef (hk.rustTy elemNullable)
            borrows := true, hasHandles := true, supportsEq := false, isPod := false }
        | .wireView =>
          { rustTy := wrapOptTy nullable (RustTy.named (RustPath.plain (hk.vecTypeName elemNullable)) [.lifetime "a"])
            borrows := true, hasHandles := true, supportsEq := false, isPod := false }
      let mkHandleArrayVec (hk : RustHandleKind) (elemNullable : Bool) (count : Nat) : FieldTypeInfo :=
        match cfg.layoutMode with
        | .sliceOwned =>
          { rustTy := sliceRef (.array (hk.rustTy elemNullable) (toString count))
            borrows := true, hasHandles := true, supportsEq := false, isPod := false }
        | .wireView =>
          { rustTy := wrapOptTy nullable (RustTy.named (RustPath.plain (hk.arrayVecTypeName elemNullable count)) [.lifetime "a"])
            borrows := true, hasHandles := true, supportsEq := false, isPod := false }
      let mkCompoundVec (n : String) (elemNullable hasH : Bool) : FieldTypeInfo :=
        match cfg.layoutMode with
        | .sliceOwned =>
          let ei := classifyFieldTypeWith lib cyclicDecls wrappers declSummaries cfg fuel elem
          if ei.rustTy == encodedViewTy then encodedViewInfo (sh.maxHandles > 0)
          else { rustTy := sliceRef ei.rustTy, borrows := true, hasHandles := ei.hasHandles,
                 supportsEq := ei.supportsEq, isPod := false }
        | .wireView =>
          let vTy := RustTy.named (RustPath.plain (compoundVecTypeName (typeIdent n) elemNullable)) [.lifetime "a"]
          { rustTy := wrapOptTy nullable vTy, borrows := true, hasHandles := hasH, supportsEq := false, isPod := false }
      match elem with
      | .primitive "uint8" _ =>
        { rustTy := sliceRef RustTy.u8, borrows := true, hasHandles := false, supportsEq := true, isPod := false }
      | .primitive "bool" _ =>
        match cfg.layoutMode with
        | .sliceOwned =>
          { rustTy := sliceRef RustTy.bool, borrows := true, hasHandles := false, supportsEq := true, isPod := false }
        | .wireView =>
          { rustTy := wrapOptTy nullable (RustTy.named (vecViewsPath "BoolVec") [.lifetime "a"])
            borrows := true, hasHandles := false, supportsEq := false, isPod := false }
      | .primitive s _ =>
        let elemTy := (subtypeToRustTy? s).getD (primToRustTy (primOfSubtype s))
        mkScalarVec elemTy (!(s == "float32" || s == "float64"))
      | .string _ elemNullable _ =>
        match cfg.layoutMode with
        | .sliceOwned =>
          { rustTy := sliceRef (wrapOptTy elemNullable (RustTy.strRef (some "a")))
            borrows := true, hasHandles := false, supportsEq := true, isPod := false }
        | .wireView =>
          let viewName := if elemNullable then "OptStringVec" else "StringVec"
          { rustTy := wrapOptTy nullable (RustTy.named (vecViewsPath viewName) [.lifetime "a"])
            borrows := true, hasHandles := false, supportsEq := false, isPod := false }
      | .handle subtype objType _ elemNullable _ =>
        mkHandleVec (RustHandleKind.classify subtype objType) elemNullable
      | .endpoint role protoName elemNullable _ =>
        mkHandleVec (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers role protoName) elemNullable
      | .array inner count _ =>
        match classifyHandleArrayElem? lib cfg.hasClientMarkers (.array inner count elem.shape) with
        | some (hk, elemNullable, _, _, n) => mkHandleArrayVec hk elemNullable n
        | none => encodedViewInfo (sh.maxHandles > 0)
      | .identifier n elemNullable _ =>
        match lookupFullDecl lib n with
        | some (.enum en) =>
          if elemNullable || en.members.isEmpty then encodedViewInfo (sh.maxHandles > 0)
          else mkScalarVec (RustTy.named (RustPath.plain (typeIdent n))) true
        | some (.bits _) =>
          if elemNullable then encodedViewInfo (sh.maxHandles > 0)
          else mkScalarVec (RustTy.named (RustPath.plain (typeIdent n))) true
        | some (.protocol _) =>
          mkHandleVec (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers "client" n) elemNullable
        | some (.struct s) =>
          if isEmittableStruct cyclicDecls wrappers s then
            mkCompoundVec n elemNullable (s.resource || s.shape.maxHandles > 0)
          else encodedViewInfo (sh.maxHandles > 0)
        | some (.table tb) =>
          if !elemNullable && isEmittableTable cyclicDecls tb then
            mkCompoundVec n false (tb.resource || tb.shape.maxHandles > 0)
          else encodedViewInfo (sh.maxHandles > 0)
        | some (.union u) =>
          if isEmittableUnion cyclicDecls u then
            mkCompoundVec n elemNullable (u.resource || u.shape.maxHandles > 0)
          else encodedViewInfo (sh.maxHandles > 0)
        | none => encodedViewInfo (sh.maxHandles > 0)
      | _ => encodedViewInfo (sh.maxHandles > 0)
    | .identifier n nullable sh =>
      let mkCompoundInfo (isRes : Bool) (declMaxH : Nat) (allowPod : Bool)
          (memberTypes : List IrType) : FieldTypeInfo :=
        let sum : DeclSummary :=
          match declSummaries.find? (·.1 == n) with
          | some (_, ds) => ds
          | none =>
            summarizeMembers isRes declMaxH allowPod
              (memberTypes.map (classifyFieldTypeWith lib cyclicDecls wrappers declSummaries cfg fuel))
        let baseTy := RustTy.named (RustPath.plain (typeIdent n)) (if sum.borrows then [.lifetime "a"] else [])
        { rustTy := wrapOptTy nullable baseTy
          borrows := sum.borrows, hasHandles := sum.hasHandles,
          supportsEq := sum.supportsEq, isPod := !nullable && sum.isPod }
      match lookupFullDecl lib n with
      | some (.enum en) =>
        if nullable || en.members.isEmpty then encodedViewInfo false
        else
          { rustTy := RustTy.named (RustPath.plain (typeIdent n))
            borrows := false, hasHandles := false, supportsEq := true, isPod := true }
      | some (.bits _) =>
        if nullable then encodedViewInfo false
        else
          { rustTy := RustTy.named (RustPath.plain (typeIdent n))
            borrows := false, hasHandles := false, supportsEq := true, isPod := true }
      | some (.protocol _) =>
        { rustTy := (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers "client" n).rustTy nullable
          borrows := false, hasHandles := true, supportsEq := false, isPod := false }
      | some (.struct s) =>
        if isEmittableStruct cyclicDecls wrappers s then
          mkCompoundInfo s.resource s.shape.maxHandles true (s.members.map (·.type))
        else encodedViewInfo (sh.maxHandles > 0)
      | some (.table tb) =>
        if !nullable && isEmittableTable cyclicDecls tb then
          mkCompoundInfo tb.resource tb.shape.maxHandles false (tb.members.map (·.type))
        else encodedViewInfo (sh.maxHandles > 0)
      | some (.union u) =>
        if isEmittableUnion cyclicDecls u then
          mkCompoundInfo u.resource u.shape.maxHandles false (u.members.map (·.type))
        else encodedViewInfo (sh.maxHandles > 0)
      | none => encodedViewInfo (sh.maxHandles > 0)

/-- Precompute memoized `DeclSummary` entries for every emittable struct, table, and union in
    `lib` via fuel-bounded iterative bottom-up sweeps (linear in DAG size). -/
def computeDeclSummaries (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (cfg : TypesConfig) : List (String × DeclSummary) :=
  let structs : List IrStruct := (allStructs lib).filter (isEmittableStruct cyclicDecls wrappers)
  let tables : List IrTable := (allTables lib).filter (isEmittableTable cyclicDecls)
  let unions : List IrUnion := (allUnions lib).filter (isEmittableUnion cyclicDecls)
  let stepOnce (acc : List (String × DeclSummary)) : List (String × DeclSummary) :=
    let cls := classifyFieldTypeWith lib cyclicDecls wrappers acc cfg typeFuel
    structs.map (fun s =>
      (s.name, summarizeMembers s.resource s.shape.maxHandles true (s.members.map (fun m => cls m.type)))) ++
    tables.map (fun tb =>
      (tb.name, summarizeMembers tb.resource tb.shape.maxHandles false (tb.members.map (fun m => cls m.type)))) ++
    unions.map (fun u =>
      (u.name, summarizeMembers u.resource u.shape.maxHandles false (u.members.map (fun m => cls m.type))))
  let rec go : Nat → List (String × DeclSummary) → List (String × DeclSummary)
    | 0, acc => acc
    | fuel + 1, acc =>
      let next := stepOnce acc
      if next == acc then acc else go fuel next
  let init : List (String × DeclSummary) :=
    structs.map (fun s => (s.name, { borrows := false, hasHandles := s.resource || s.shape.maxHandles > 0, supportsEq := true, isPod := !s.members.isEmpty })) ++
    tables.map (fun tb => (tb.name, { borrows := false, hasHandles := tb.resource || tb.shape.maxHandles > 0, supportsEq := true, isPod := false })) ++
    unions.map (fun u => (u.name, { borrows := false, hasHandles := u.resource || u.shape.maxHandles > 0, supportsEq := true, isPod := false }))
  go typeFuel init

/-- Classify an `IrType` into its `FieldTypeInfo` directly from `lib` and `cfg`. -/
def classifyFieldType (lib : IrLibrary) (wrappers : List String) (cfg : TypesConfig) :
    Nat → IrType → FieldTypeInfo :=
  let cyclicDecls := computeCyclicDecls lib
  let summaries := computeDeclSummaries lib cyclicDecls wrappers cfg
  classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg

/-! ## 4. Per-Declaration Vector-View Specification Collection -/

/-- Element category for a generated `<Compound>Vec<'a>` / `Opt<Compound>Vec<'a>` wrapper. -/
inductive CompoundKind where
  | structKind
  | boxKind
  | tableKind
  | unionKind
  deriving BEq, DecidableEq, Repr

/-- Specification of one generated `<Handle>Vec<'a>` / `Opt<Handle>Vec<'a>` (or
    `<Handle>Array<N>Vec<'a>` when `arrayLen? = some N`) wrapper struct. -/
structure HandleVecSpec where
  hk : HandleKind
  elemNullable : Bool
  arrayLen? : Option Nat := none
  deriving BEq, Repr

def HandleVecSpec.typeName (spec : HandleVecSpec) : String :=
  match spec.arrayLen? with
  | some n => spec.hk.arrayVecTypeName spec.elemNullable n
  | none => spec.hk.vecTypeName spec.elemNullable

/-- Specification of one generated `<Compound>Vec<'a>` / `Opt<Compound>Vec<'a>` wrapper struct. -/
structure CompoundVecSpec where
  declName : String
  rsName : String
  kind : CompoundKind
  elemInlineSz : Nat
  elemBorrows : Bool
  elemHasHandles : Bool
  elemHasOol : Bool
  elemNullable : Bool
  deriving BEq, Repr

def CompoundVecSpec.typeName (spec : CompoundVecSpec) : String :=
  compoundVecTypeName spec.rsName spec.elemNullable

def CompoundVecSpec.slotSize (spec : CompoundVecSpec) : Nat :=
  if spec.kind == .boxKind then 8 else spec.elemInlineSz

private def collectVecSpecsInType (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) :
    Nat → IrType → List HandleVecSpec × List CompoundVecSpec
  | 0, _ => ([], [])
  | fuel + 1, t =>
    match t with
    | .array elem _ _ => collectVecSpecsInType lib cyclicDecls wrappers summaries cfg fuel elem
    | .vector elem _ _ _ =>
      let (subH, subC) := collectVecSpecsInType lib cyclicDecls wrappers summaries cfg fuel elem
      let mkCompSpec (n : String) (kind : CompoundKind) (inlSz : Nat)
          (isRes : Bool) (maxH : Nat) (hasOol elemNullable : Bool) : CompoundVecSpec :=
        let ds := (summaries.find? (·.1 == n)).map Prod.snd |>.getD
          { borrows := false, hasHandles := isRes || maxH > 0, supportsEq := false, isPod := false }
        { declName := n, rsName := typeIdent n, kind := kind, elemInlineSz := inlSz,
          elemBorrows := ds.borrows, elemHasHandles := ds.hasHandles,
          elemHasOol := hasOol, elemNullable := elemNullable }
      match elem with
      | .handle subtype objType _ elemNullable _ =>
        ({ hk := RustHandleKind.classify subtype objType, elemNullable := elemNullable } :: subH, subC)
      | .endpoint role protoName elemNullable _ =>
        ({ hk := RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers role protoName, elemNullable := elemNullable } :: subH, subC)
      | .array inner count _ =>
        match classifyHandleArrayElem? lib cfg.hasClientMarkers (.array inner count elem.shape) with
        | some (hk, elemNullable, _, _, n) =>
          ({ hk := hk, elemNullable := elemNullable, arrayLen? := some n } :: subH, subC)
        | none => (subH, subC)
      | .identifier n elemNullable _ =>
        match lookupFullDecl lib n with
        | some (.protocol _) =>
          ({ hk := RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers "client" n, elemNullable := elemNullable } :: subH, subC)
        | some (.struct s) =>
          if isEmittableStruct cyclicDecls wrappers s then
            let hasOol := elemNullable || s.shape.maxOutOfLine > 0 ||
              s.members.any (fun m => irTypeHasOol lib typeFuel m.type)
            let spec := mkCompSpec n (if elemNullable then .boxKind else .structKind)
              s.shape.inlineSize s.resource s.shape.maxHandles hasOol elemNullable
            (subH, spec :: subC)
          else (subH, subC)
        | some (.table tb) =>
          if !elemNullable && isEmittableTable cyclicDecls tb then
            (subH, mkCompSpec n .tableKind 16 tb.resource tb.shape.maxHandles true false :: subC)
          else (subH, subC)
        | some (.union u) =>
          if isEmittableUnion cyclicDecls u then
            (subH, mkCompSpec n .unionKind 16 u.resource u.shape.maxHandles true elemNullable :: subC)
          else (subH, subC)
        | _ => (subH, subC)
      | _ => (subH, subC)
    | _ => ([], [])

/-- Collect all deduplicated `<Handle>Vec<'a>` and `<Compound>Vec<'a>` wrapper specs referenced
    in `structs`, `tables`, `unions`, and protocol method request/response payloads. -/
def collectVecViewSpecs (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig)
    (structs : List IrStruct) (tables : List IrTable) (unions : List IrUnion) :
    List HandleVecSpec × List CompoundVecSpec :=
  let protoPayloadTypes (ty : IrType) : List IrType :=
    match ty with
    | .identifier n false _ =>
      match lookupFullDecl lib n with
      | some (.struct s) => s.members.map (·.type)
      | some (.union u) =>
        if u.isResult then
          match u.members.find? (·.ordinal == 1) with
          | some okMem =>
            match okMem.type with
            | .identifier okN false _ =>
              match lookupFullDecl lib okN with
              | some (.struct okS) => okS.members.map (·.type)
              | _ => [okMem.type]
            | other => [other]
          | none => []
        else [ty]
      | _ => [ty]
    | other => [other]
  let declTypes : List IrType :=
    structs.flatMap (fun s => s.members.map (·.type)) ++
    tables.flatMap (fun tb => tb.members.map (·.type)) ++
    unions.flatMap (fun u => u.members.map (·.type))
  let protoTypes : List IrType :=
    lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
      (m.requestPayload.map protoPayloadTypes |>.getD []) ++
      (m.responsePayload.map protoPayloadTypes |>.getD [])))
  let declPairs := declTypes.map (collectVecSpecsInType lib cyclicDecls wrappers summaries cfg typeFuel)
  let protoPairs := protoTypes.map (collectVecSpecsInType lib cyclicDecls wrappers summaries cfg typeFuel)
  let hSpecs := dedupBy HandleVecSpec.typeName (declPairs.flatMap Prod.fst ++ protoPairs.flatMap Prod.fst)
  let cSpecs := dedupBy CompoundVecSpec.typeName (declPairs.flatMap Prod.snd ++ protoPairs.flatMap Prod.snd)
  (hSpecs, cSpecs)

/-- Collect all compound declaration names that require a read-only `skip_at` helper
    (every handle-bearing `CompoundVec` element type and its transitively referenced compounds). -/
def collectSkipTargetDecls (lib : IrLibrary) (cSpecs : List CompoundVecSpec) : List String :=
  reachableDeclsFrom lib ((cSpecs.filter (·.elemHasHandles)).map (·.declName))

end FidlgenCurry.Codegen.Rust.Facets.Types
