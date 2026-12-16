-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Print

/-!
# Table-Driven Rust Coding-Table Emitter (`EmitRustTable`)

Emits clean, `#![no_std]`, `#![forbid(unsafe_code)]`, architecture-neutral Rust source
from a `CompiledCodingTable` using `FidlgenCurry.Codegen.Rust.{Ast, Names, Print}`:

* `pub static CODING_TABLE: [u32; N] = ...;` (backed by a private `const CODING_TABLE_WORDS`
  and local-linkage `static CODING_TABLE_DATA` when method validators are present so PIC
  validators load it via direct `ADRP+ADD` with zero `R_AARCH64_ADR_GOT_PAGE` relocation) --
  exact relocation-free `.rodata` word stream matching `CodingTable.encodeBlob` and
  `vx_fidl_walk::format`.
* Per-method constants:
  - `pub const <PROTO>_<METHOD>_ORDINAL: u64`
  - `pub const <PROTO>_<METHOD>_REQ_ROOT: Option<u32>` (for request-bearing methods)
  - `pub const <PROTO>_<METHOD>_RESP_ROOT: Option<u32>` (for response or event methods)
* Per-method `#[curry::verified]` wrappers calling `vx_fidl_walk::validate_transactional`:
  - `pub fn validate_<proto>_<method>_request(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32>`
  - `pub fn validate_<proto>_<method>_response(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32>`
* Library-wide `#[curry::verified]` ordinal dispatchers `validate_request` and `validate_response`
  (deduplicated by ordinal, zero duplicate match arms).
-/

namespace FidlgenCurry.Codegen.CodingTable

open Sdk.Vx.Specs.Fidl
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Print

/-! ### Configuration & Canonical Naming Helpers -/

/-- Emission options for `EmitRustTable`. -/
structure EmitRustTableConfig where
  /-- Emit `#![no_std]` and `#![forbid(unsafe_code)]` crate-root attributes. -/
  standaloneModule : Bool := true
  /-- Emit library-wide `validate_request` / `validate_response` ordinal dispatchers. -/
  emitLibraryDispatchers : Bool := true
  /-- Target pretty-printer line width in columns. -/
  lineWidth : Nat := 100
  deriving BEq, Repr

private def screamingPrefix (proto method : String) : String :=
  let p := toScreamingSnakeCase (shortName proto)
  let m := toScreamingSnakeCase method
  if p.isEmpty then m else s!"{p}_{m}"

private def snakePrefix (proto method : String) : String :=
  let p := toSnakeCase (shortName proto)
  let m := toSnakeCase method
  if p.isEmpty then m else s!"{p}_{m}"

/-- Canonical method ordinal constant name `<PROTO>_<METHOD>_ORDINAL`. -/
def methodOrdinalConstName (proto method : String) : String :=
  s!"{screamingPrefix proto method}_ORDINAL"

/-- Canonical request payload root-offset constant name `<PROTO>_<METHOD>_REQ_ROOT`. -/
def reqRootConstName (proto method : String) : String :=
  s!"{screamingPrefix proto method}_REQ_ROOT"

/-- Canonical response/event payload root-offset constant name `<PROTO>_<METHOD>_RESP_ROOT`. -/
def respRootConstName (proto method : String) : String :=
  s!"{screamingPrefix proto method}_RESP_ROOT"

/-- Canonical per-method request validator wrapper name `validate_<proto>_<method>_request`. -/
def validateMethodReqFnName (proto method : String) : String :=
  s!"validate_{snakePrefix proto method}_request"

/-- Canonical per-method response/event validator wrapper name `validate_<proto>_<method>_response`. -/
def validateMethodRespFnName (proto method : String) : String :=
  s!"validate_{snakePrefix proto method}_response"

/-- Canonical coding-table root word-offset constant name `<TYPE>_CODING_ROOT_IDX`
    for a persistable named type declaration. -/
def typeRootConstName (declName : String) : String :=
  s!"{toScreamingSnakeCase (shortName declName)}_CODING_ROOT_IDX"

/-! ### Hex & Literal Formatting Helpers -/

/-- Pad a lowercase hexadecimal string with leading `'0'` digits up to `width` characters. -/
private def padHexDigits (width : Nat) (n : Nat) : String :=
  let digits := Nat.toDigits 16 n
  let pad := if digits.length < width then List.replicate (width - digits.length) '0' else []
  "0x" ++ String.ofList (pad ++ digits)

/-- Render a 32-bit coding-table word as a fixed 8-digit lowercase hex literal (`0x00010001`). -/
def codingWordExpr (w : CodingWord) : RustExpr :=
  .lit (.raw (padHexDigits 8 w.toNat))

/-- Render every word of a `CodingBlob` as its fixed 8-digit lowercase hex `RustExpr`. -/
def codingBlobExprs (blob : CodingBlob) : List RustExpr :=
  blob.map codingWordExpr

/-- Render a 64-bit FIDL ordinal as a fixed 16-digit lowercase hex literal. -/
private def ordinalExpr (ord : BitVec 64) : RustExpr :=
  .lit (.raw (padHexDigits 16 ord.toNat))

/-- Render an optional coding-table root word offset as `Some(N)` or `None`. -/
private def optRootExpr : Option CodingWord → RustExpr
  | none => RustExpr.none_
  | some w => RustExpr.some_ (.lit (.int w.toNat none))

/-! ### AST Builders -/

private def validateTransactionalPath : RustPath :=
  RustPath.ext ["vx_fidl_walk"] "validate_transactional"

private def handleInfoPath : RustPath :=
  RustPath.ext ["vx_zx"] "HandleInfo"

private def handleSliceTy : RustTy :=
  .ref none false (.slice (RustTy.named handleInfoPath))

/-- Canonical `.rodata` static symbol name emitted for the coding table. -/
def codingTableStaticName : String := "CODING_TABLE"

/-- Internal compile-time word array shared by `CODING_TABLE_DATA` and `CODING_TABLE`. -/
def codingTableWordsConstName : String := "CODING_TABLE_WORDS"

/-- Internal local-linkage `.rodata` static backing store addressed via direct `ADRP+ADD`
    in PIC objects (avoiding `R_AARCH64_ADR_GOT_PAGE` GOT indirection on `pub static`). -/
def codingTableLocalStaticName : String := "CODING_TABLE_DATA"

private def codingTableWordsConstItem (compiled : CompiledCodingTable) : RustItem :=
  .const_ {
    doc := [
      s!"Compact relocation-free FIDL v2 coding table words for `{compiled.libraryName}` ({compiled.blob.length} words)."
    ]
    vis := .priv
    name := codingTableWordsConstName
    ty := .array RustTy.u32 (toString compiled.blob.length)
    value := .array (compiled.blob.map codingWordExpr)
  }

private def codingTableLocalStaticItem (compiled : CompiledCodingTable)
    (allowDeadCode : Bool := false) : RustItem :=
  .static_ {
    doc := [
      "Local-linkage `.rodata` copy of `CODING_TABLE` so PIC validators address it via",
      "direct `ADRP+ADD` rather than a GOT indirection (`R_AARCH64_ADR_GOT_PAGE`)."
    ]
    attrs := if allowDeadCode then [RustAttr.allow ["dead_code"]] else []
    vis := .priv
    name := codingTableLocalStaticName
    ty := .array RustTy.u32 (toString compiled.blob.length)
    value := .var codingTableWordsConstName
  }

private def codingTableStaticItem (compiled : CompiledCodingTable) (useSharedConst : Bool) : RustItem :=
  .static_ {
    doc := [
      s!"Compact relocation-free FIDL v2 coding table for `{compiled.libraryName}` ({compiled.blob.length} words).",
      "Matches `Sdk.Vx.Specs.Fidl.CodingTable.encodeBlob` 1-to-1."
    ]
    vis := .pub
    name := codingTableStaticName
    ty := .array RustTy.u32 (toString compiled.blob.length)
    value :=
      if useSharedConst then .var codingTableWordsConstName
      else .array (compiled.blob.map codingWordExpr)
  }

/-- Build the `validate_<proto>_<method>_{request,response}` wrapper calling
    `vx_fidl_walk::validate_transactional`. -/
private def methodValidatorFn (fnName docLine rootConstName ordConstName : String)
    (twoWay flexible : Bool) : RustItem :=
  .fn_ {
    doc := [docLine]
    attrs := [RustAttr.curryVerified]
    vis := .pub
    name := fnName
    params := [
      { name := "bytes", ty := RustTy.byteSlice },
      { name := "handles", ty := handleSliceTy }
    ]
    retTy := some (RustTy.option RustTy.u32)
    body := .mk [] (some (
      .call (.pathOf validateTransactionalPath) [
        .unary .ref (.var codingTableLocalStaticName),
        .var rootConstName,
        .lit (.bool twoWay),
        .lit (.bool flexible),
        .var ordConstName,
        .var "bytes",
        .var "handles"
      ]
    ))
  }

/-- Emit the ordinal constant, root-offset constant(s), and per-method validator wrapper(s)
    for one `CompiledMethod`. -/
private def emitMethodItems (cm : CompiledMethod) : List RustItem :=
  let protoShort := shortName cm.protocolName
  let mName := cm.method.name
  let qualLabel := if protoShort.isEmpty then mName else s!"{protoShort}.{mName}"
  let ordConst := methodOrdinalConstName cm.protocolName mName
  let twoWay := cm.method.hasRequest && cm.method.hasResponse
  let flexible := !cm.method.strict
  let ordItem : RustItem := .const_ {
    doc := [s!"FIDL method ordinal for `{qualLabel}`."]
    vis := .pub
    name := ordConst
    ty := RustTy.u64
    value := ordinalExpr cm.method.ordinal
  }
  let reqItems : List RustItem :=
    if cm.method.hasRequest then
      let reqRoot := reqRootConstName cm.protocolName mName
      let reqFn := validateMethodReqFnName cm.protocolName mName
      [ .const_ {
          doc := [s!"Coding-table root word offset for `{qualLabel}` request payload."]
          vis := .pub
          name := reqRoot
          ty := RustTy.option RustTy.u32
          value := optRootExpr cm.requestRootIdx
        },
        methodValidatorFn reqFn
          s!"Validate a transactional `{qualLabel}` request message."
          reqRoot ordConst twoWay flexible ]
    else []
  let respItems : List RustItem :=
    if cm.method.hasResponse then
      let respRoot := respRootConstName cm.protocolName mName
      let respFn := validateMethodRespFnName cm.protocolName mName
      let kindWord := if cm.method.hasRequest then "response" else "event"
      [ .const_ {
          doc := [s!"Coding-table root word offset for `{qualLabel}` {kindWord} payload."]
          vis := .pub
          name := respRoot
          ty := RustTy.option RustTy.u32
          value := optRootExpr cm.responseRootIdx
        },
        methodValidatorFn respFn
          s!"Validate a transactional `{qualLabel}` {kindWord} message."
          respRoot ordConst twoWay flexible ]
    else []
  [ordItem] ++ reqItems ++ respItems

/-- Emit a library-wide ordinal-dispatching validator (`validate_request` or `validate_response`). -/
private def libraryDispatcherFn (libName fnName dirLabel : String)
    (methods : List CompiledMethod) (wrapperName : String → String → String) : RustItem :=
  if methods.isEmpty then
    .fn_ {
      doc := [s!"Validate any FIDL v2 {dirLabel} message for `{libName}` (none defined)."]
      attrs := [RustAttr.curryVerified]
      vis := .pub
      name := fnName
      params := [
        { name := "_bytes", ty := RustTy.byteSlice },
        { name := "_handles", ty := handleSliceTy }
      ]
      retTy := some (RustTy.option RustTy.u32)
      body := .mk [] (some RustExpr.none_)
    }
  else
    let arms : List RustMatchArm :=
      methods.map (fun cm =>
        let ordConst := methodOrdinalConstName cm.protocolName cm.method.name
        let targetFn := wrapperName cm.protocolName cm.method.name
        .mk (.path (RustPath.plain ordConst)) none
          (.call (.var targetFn) [.var "bytes", .var "handles"])) ++
      [.mk .wild none RustExpr.none_]
    let bodyStmts : List RustStmt := [
      .let_ (.ident "ord_slice" false) none
        (.try_ (.method (.var "bytes") "get"
          [.range (some (.lit (.int 8 none))) (some (.lit (.int 16 none))) false])),
      .let_ (.ident "ord_chunk" false) none
        (.try_ (.methodCall (.var "ord_slice") "first_chunk" [.constExpr "8"] []))
    ]
    let matchExpr : RustExpr :=
      .match_
        (.call (.pathOf (RustPath.plainAssoc "u64" ["from_le_bytes"]))
          [.unary .deref (.var "ord_chunk")])
        arms
    .fn_ {
      doc := [s!"Validate any FIDL v2 {dirLabel} message for `{libName}` by header ordinal."]
      attrs := [RustAttr.curryVerified]
      vis := .pub
      name := fnName
      params := [
        { name := "bytes", ty := RustTy.byteSlice },
        { name := "handles", ty := handleSliceTy }
      ]
      retTy := some (RustTy.option RustTy.u32)
      body := .mk bodyStmts (some matchExpr)
    }

/-! ### Public Rust Emitter Entry Points -/

private def dedupCompiledTypesByConstAux (seen : List String) :
    List CompiledType → List CompiledType
  | [] => []
  | ct :: rest =>
    let cname := typeRootConstName ct.typeName
    if seen.contains cname then dedupCompiledTypesByConstAux seen rest
    else ct :: dedupCompiledTypesByConstAux (cname :: seen) rest

def dedupCompiledTypesByConst (cts : List CompiledType) : List CompiledType :=
  dedupCompiledTypesByConstAux [] cts

/-- Build the `pub const <TYPE>_CODING_ROOT_IDX: u32 = <word_offset>;` item for one compiled type. -/
def typeRootConstItem (ct : CompiledType) : RustItem :=
  .const_ {
    doc := [s!"Coding-table root word offset for `{shortName ct.typeName}`."]
    vis := .pub
    name := typeRootConstName ct.typeName
    ty := RustTy.u32
    value := .lit (.int ct.rootIdx.toNat none)
  }

/-- Emit `pub const <TYPE>_CODING_ROOT_IDX: u32 = <word_offset>;` for each compiled
    persistable named type. -/
private def emitTypeRootConstItems (cts : List CompiledType) : List RustItem :=
  (dedupCompiledTypesByConst cts).map typeRootConstItem

/-- Build the `List RustItem` comprising `CODING_TABLE`, per-type root constants, per-method
    root/ordinal constants and `validate_transactional` wrappers, and optional library-wide
    `validate_request` / `validate_response` dispatchers. -/
def emitRustCodingTableItems (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {}) : List RustItem :=
  let hasMethodValidators :=
    compiled.protocolMethods.any (fun cm => cm.method.hasRequest || cm.method.hasResponse)
  let hasTypeRoots := !compiled.compiledTypes.isEmpty
  let tableItems : List RustItem :=
    if hasMethodValidators then
      [ codingTableWordsConstItem compiled,
        codingTableLocalStaticItem compiled false,
        codingTableStaticItem compiled true ]
    else if hasTypeRoots then
      [ codingTableWordsConstItem compiled,
        codingTableLocalStaticItem compiled true,
        codingTableStaticItem compiled true ]
    else
      [ codingTableStaticItem compiled false ]
  let perType := emitTypeRootConstItems compiled.compiledTypes
  let perMethod := compiled.protocolMethods.flatMap emitMethodItems
  let dispatchers : List RustItem :=
    if cfg.emitLibraryDispatchers then
      let reqMethods := compiled.libraryMethods.filter (·.method.hasRequest)
      let respMethods := compiled.libraryMethods.filter (·.method.hasResponse)
      [ libraryDispatcherFn compiled.libraryName "validate_request" "request"
          reqMethods validateMethodReqFnName,
        libraryDispatcherFn compiled.libraryName "validate_response" "response/event"
          respMethods validateMethodRespFnName ]
    else []
  tableItems ++ perType ++ perMethod ++ dispatchers

/-- Build a complete `RustModule` for `compiled`, ready for `Print.renderModule`. -/
def emitRustCodingTableModule (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {}) : RustModule :=
  { doc := [
      s!"Compact table-driven FIDL v2 validator for `{compiled.libraryName}`.",
      "",
      "GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT."
    ]
    innerAttrs :=
      if cfg.standaloneModule then
        [RustAttr.noStd, RustAttr.innerAttr "forbid(unsafe_code)"]
      else []
    items := emitRustCodingTableItems compiled cfg }

/-- Render a `CompiledCodingTable` into idiomatic `#![no_std]` Rust source. -/
def renderRustCodingTable (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {}) : String :=
  renderModule (emitRustCodingTableModule compiled cfg) cfg.lineWidth

/-- Collect the exact public Rust symbols emitted by `emitRustCodingTableItems`. -/
def rustCodingTableExportedSymbols (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {}) : List String :=
  (emitRustCodingTableItems compiled cfg).filterMap fun
    | .static_ s => if s.vis == .pub then some s.name else none
    | .const_ c => if c.vis == .pub then some c.name else none
    | .fn_ f => if f.vis == .pub then some f.name else none
    | _ => none

/-! ### Pure-Kernel Emitter Properties -/

theorem emitRustCodingTableModule_standalone_attrs (compiled : CompiledCodingTable) :
    (emitRustCodingTableModule compiled { standaloneModule := true }).innerAttrs =
      [RustAttr.noStd, RustAttr.innerAttr "forbid(unsafe_code)"] := rfl

theorem emitRustCodingTableModule_embedded_no_inner_attrs (compiled : CompiledCodingTable) :
    (emitRustCodingTableModule compiled { standaloneModule := false }).innerAttrs = [] := rfl

theorem optRootExpr_none : optRootExpr none = RustExpr.none_ := rfl

theorem optRootExpr_some (w : CodingWord) :
    optRootExpr (some w) = RustExpr.some_ (.lit (.int w.toNat none)) := rfl

private def findStaticByName? (symName : String) (requirePub : Bool) :
    List RustItem → Option (RustTy × RustExpr)
  | [] => none
  | .static_ s :: rest =>
    let visOk := match requirePub, s.vis with
      | false, _ => true
      | true, .pub => true
      | true, _ => false
    if visOk && s.name == symName then some (s.ty, s.value)
    else findStaticByName? symName requirePub rest
  | _ :: rest => findStaticByName? symName requirePub rest

private def findU32ArrayConst? (targetName expectedLen : String) :
    List RustItem → Option (List RustExpr)
  | [] => none
  | .const_ c :: rest =>
    if c.name == targetName then
      match c.ty, c.value with
      | .array (.prim "u32") cLenStr, .array elems =>
        if cLenStr == expectedLen then some elems
        else findU32ArrayConst? targetName expectedLen rest
      | _, _ => findU32ArrayConst? targetName expectedLen rest
    else findU32ArrayConst? targetName expectedLen rest
  | _ :: rest => findU32ArrayConst? targetName expectedLen rest

/-- Extract `(declaredLenStr, elementExprs)` for a `[u32; N]` static item named `symName`
    from `items`, following `const CODING_TABLE_WORDS` when it aliases a shared compile-time
    word array. -/
def extractRustStaticArray? (symName : String) (requirePub : Bool) (items : List RustItem) :
    Option (String × List RustExpr) :=
  match findStaticByName? symName requirePub items with
  | some (.array (.prim "u32") lenStr, .array elems) => some (lenStr, elems)
  | some (.array (.prim "u32") lenStr, .var refName) =>
    match findU32ArrayConst? refName lenStr items with
    | some elems => some (lenStr, elems)
    | none => none
  | _ => none

/-- Extract `(declaredLenStr, elementExprs)` for `pub static CODING_TABLE: [u32; N]` from
    `items`, following `const CODING_TABLE_WORDS` when `CODING_TABLE` aliases a shared
    compile-time word array. -/
def extractRustCodingTableArray? (items : List RustItem) :
    Option (String × List RustExpr) :=
  extractRustStaticArray? codingTableStaticName true items

/-- Extract `(declaredLenStr, elementExprs)` for local-linkage `static CODING_TABLE_DATA: [u32; N]`
    (the symbol passed to `vx_fidl_walk::validate_transactional`). -/
def extractRustCodingTableDataArray? (items : List RustItem) :
    Option (String × List RustExpr) :=
  extractRustStaticArray? codingTableLocalStaticName false items

theorem codingBlobExprs_length (blob : CodingBlob) :
    (codingBlobExprs blob).length = blob.length := by
  simp [codingBlobExprs]

/-- For every `CompiledCodingTable`, the `[u32; N]` initializer emitted for `CODING_TABLE`
    (whether inline or shared via `CODING_TABLE_WORDS`) has exact declared length
    `compiled.blob.length` and exact element list `compiled.blob.map codingWordExpr`. -/
theorem emitRustCodingTableItems_array_eq (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {}) :
    extractRustCodingTableArray? (emitRustCodingTableItems compiled cfg) =
      some (toString compiled.blob.length, codingBlobExprs compiled.blob) := by
  unfold emitRustCodingTableItems codingBlobExprs extractRustCodingTableArray?
  by_cases hmv :
      compiled.protocolMethods.any (fun cm => cm.method.hasRequest || cm.method.hasResponse) = true
  · simp [hmv, extractRustStaticArray?, findStaticByName?, findU32ArrayConst?,
      codingTableWordsConstItem, codingTableLocalStaticItem, codingTableStaticItem,
      codingTableStaticName, codingTableWordsConstName, codingTableLocalStaticName,
      RustTy.u32]
  · by_cases htr : compiled.compiledTypes.isEmpty = true
    · simp [hmv, htr, extractRustStaticArray?, findStaticByName?,
        codingTableStaticItem, codingTableStaticName, RustTy.u32]
    · simp [hmv, htr, extractRustStaticArray?, findStaticByName?, findU32ArrayConst?,
        codingTableWordsConstItem, codingTableLocalStaticItem, codingTableStaticItem,
        codingTableStaticName, codingTableWordsConstName, codingTableLocalStaticName,
        RustTy.u32]

/-- Whenever `CODING_TABLE_DATA` is emitted (any method validator or persistable type root),
    it resolves to the exact same `[u32; N]` length and element list `codingBlobExprs compiled.blob`. -/
theorem emitRustCodingTableItems_data_array_eq (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {})
    (hEmit : compiled.protocolMethods.any (fun cm => cm.method.hasRequest || cm.method.hasResponse) = true ∨
             compiled.compiledTypes.isEmpty = false) :
    extractRustCodingTableDataArray? (emitRustCodingTableItems compiled cfg) =
      some (toString compiled.blob.length, codingBlobExprs compiled.blob) := by
  unfold emitRustCodingTableItems codingBlobExprs extractRustCodingTableDataArray?
  by_cases hmv :
      compiled.protocolMethods.any (fun cm => cm.method.hasRequest || cm.method.hasResponse) = true
  · simp [hmv, extractRustStaticArray?, findStaticByName?, findU32ArrayConst?,
      codingTableWordsConstItem, codingTableLocalStaticItem, codingTableStaticItem,
      codingTableStaticName, codingTableWordsConstName, codingTableLocalStaticName,
      RustTy.u32]
  · have htr : compiled.compiledTypes.isEmpty = false := by
      rcases hEmit with h | h
      · exact absurd h hmv
      · exact h
    simp [hmv, htr, extractRustStaticArray?, findStaticByName?, findU32ArrayConst?,
      codingTableWordsConstItem, codingTableLocalStaticItem, codingTableStaticItem,
      codingTableStaticName, codingTableWordsConstName, codingTableLocalStaticName,
      RustTy.u32]

/-- Every compiled protocol method emits its exact `*_ORDINAL` constant, optional `*_REQ_ROOT` /
    `*_RESP_ROOT` constants matching `cm.requestRootIdx` / `cm.responseRootIdx`, and
    `validate_<proto>_<method>_{request,response}` wrappers referencing `&CODING_TABLE_DATA`. -/
theorem emitRustCodingTableItems_method_items_mem (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {}) {cm : CompiledMethod}
    (hcm : cm ∈ compiled.protocolMethods) :
    ∀ item ∈ emitMethodItems cm, item ∈ emitRustCodingTableItems compiled cfg := by
  intro item hItem
  unfold emitRustCodingTableItems
  simp only [List.mem_append, List.mem_flatMap]
  exact Or.inl (Or.inr ⟨cm, hcm, hItem⟩)

/-- Every deduplicated compiled persistable type emits its exact
    `pub const <TYPE>_CODING_ROOT_IDX: u32 = <rootIdx>;` item in `emitRustCodingTableItems`. -/
theorem emitRustCodingTableItems_type_root_items_mem (compiled : CompiledCodingTable)
    (cfg : EmitRustTableConfig := {}) {ct : CompiledType}
    (hct : ct ∈ dedupCompiledTypesByConst compiled.compiledTypes) :
    typeRootConstItem ct ∈ emitRustCodingTableItems compiled cfg := by
  unfold emitRustCodingTableItems emitTypeRootConstItems
  simp only [List.mem_append, List.mem_map]
  exact Or.inl (Or.inl (Or.inr ⟨ct, hct, rfl⟩))

/-- End-to-end equivalence with `CodingTable.encodeBlob`: for any `CompiledCodingTable`
    produced by `compileLibrarySchema`, both `CODING_TABLE` and (whenever emitted)
    `CODING_TABLE_DATA` have exact element list `compiled.table.encodeBlob.map codingWordExpr`
    and exact length `compiled.table.encodeBlob.length`, every deduplicated compiled type's
    `<TYPE>_CODING_ROOT_IDX` constant is emitted, and every compiled protocol method's
    ordinal/root constants and validator wrappers are present in `emitRustCodingTableItems`. -/
theorem compileLibrarySchema_rust_coding_table_eq_encodeBlob {schema : LibrarySchema}
    {compiled : CompiledCodingTable} (h : compileLibrarySchema schema = .ok compiled)
    (cfg : EmitRustTableConfig := {}) :
    extractRustCodingTableArray? (emitRustCodingTableItems compiled cfg) =
      some (toString compiled.table.encodeBlob.length,
        codingBlobExprs compiled.table.encodeBlob) ∧
    ((compiled.protocolMethods.any (fun cm => cm.method.hasRequest || cm.method.hasResponse) = true ∨
      compiled.compiledTypes.isEmpty = false) →
      extractRustCodingTableDataArray? (emitRustCodingTableItems compiled cfg) =
        some (toString compiled.table.encodeBlob.length,
          codingBlobExprs compiled.table.encodeBlob)) ∧
    (∀ ct ∈ dedupCompiledTypesByConst compiled.compiledTypes,
      typeRootConstItem ct ∈ emitRustCodingTableItems compiled cfg) ∧
    (∀ cm ∈ compiled.protocolMethods,
      ∀ item ∈ emitMethodItems cm, item ∈ emitRustCodingTableItems compiled cfg) ∧
    (codingBlobExprs compiled.table.encodeBlob).length = compiled.table.encodeBlob.length := by
  rw [emitRustCodingTableItems_array_eq compiled cfg, compileLibrarySchema_blob_eq h]
  refine ⟨rfl, ?_, fun _ hct => emitRustCodingTableItems_type_root_items_mem compiled cfg hct,
    fun _ hcm => emitRustCodingTableItems_method_items_mem compiled cfg hcm,
    codingBlobExprs_length _⟩
  intro hEmit
  rw [emitRustCodingTableItems_data_array_eq compiled cfg hEmit, compileLibrarySchema_blob_eq h]

end FidlgenCurry.Codegen.CodingTable
