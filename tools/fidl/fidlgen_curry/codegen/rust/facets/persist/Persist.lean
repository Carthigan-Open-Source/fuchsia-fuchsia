-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths

/-!
# Structured Rust AST Facet: RFC-0120 Persistence (`Persist`)

Architecture-neutral, structured-AST emitter for zero-heap, zero-`unsafe` `#![no_std]`
RFC-0120 FIDL v2 persisted value types (`FidlgenCurry.Codegen.Rust.Facets.Persist`),
unified directly onto the canonical `Types` and `CodingTable` facets and shared
`IrAnalysis` / `SdkPaths` / `Builders` helpers:

1. **Single-Owner Type Reuse (`Types`):**
   `Types` is the sole canonical owner of all `const`, `enum`, `bits`, `struct`, `table`,
   and `union` type declarations across unified `fidl_<lib>` crates (`wireView` layout when
   protocol facets are enabled; `sliceOwned` layout for data-only persistence crates).
2. **Table-Driven Validation (`CodingTable` + `vx_fidl_walk::validate`):**
   When `<Type>` has a compiled `<TYPE>_CODING_ROOT_IDX` in `CODING_TABLE_DATA`,
   `<Type>::validate_persisted(buf)` delegates directly to
   `vx_fidl_persist::validate_persist_header(buf)` and
   `vx_fidl_walk::validate(&CODING_TABLE_DATA, <TYPE>_CODING_ROOT_IDX, payload, &[])`
   with zero GOT relocations, zero panicking slice indexing, and zero bespoke validation loops.
3. **Single-Crate Protocol + `persist` Composition (`wireViewMode`):**
   - In `wireViewMode = true` (coexisting with `server` / `async_client` / `sync_client`),
     reuses `Types`'s `encode_at` and `decode_at(cur: &mut DecodeCursor<'a>, off)` directly
     for types with a compiled coding-table root (`cfg.codingTableRoots.contains declName`),
     emitting `<Name>View` type aliases, `persist_into`, `validate_persisted`,
     `decode_persisted`, `unpersist`, and free functions `persist_<snake>`,
     `unpersist_<snake>`, `decode_persisted_<snake>`, and `validate_persisted_<snake>`.
   - In `wireViewMode = false` (data-only `sliceOwned` persistence crates), emits zero-copy
     `<Name>View` types (distinct when containing non-`u8` vectors) and jump-table-free
     slice-backed `encode_at` / `decode_at` impls.
-/

namespace FidlgenCurry.Codegen.Rust.Facets.Persist

open Sdk.Vx.Tcb.Fidl.Schema (FidlPrimType)
open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Codegen.CodingTable (typeRootConstName codingTableLocalStaticName)
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.IrAnalysis hiding isEmittableStruct isEmittableTable isEmittableUnion
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.SdkPaths

/-! ## 1. Configuration, Constants & Facet-Local AST Helpers -/

/-- Size in bytes of the RFC-0120 `WireMetadata` header (`fidl_wire_format_metadata_t`). -/
def persistHeaderSize : Nat := 8

/-- Configuration governing structured RFC-0120 persistence codegen for a FIDL library. -/
structure PersistConfig where
  /-- Crate name prefix for `#[curry::verified]` header helper wrappers (e.g. `"decl_persist"`). -/
  crateName : String := ""
  /-- Qualified declaration names (`"lib/Type"`) that have a compiled `<TYPE>_CODING_ROOT_IDX`
      in `CODING_TABLE_DATA`, enabling `vx_fidl_walk::validate` in `validate_persisted`. -/
  codingTableRoots : List String := []
  /-- When `true`, `Types` emitted declarations in `wireView` layout along with `encode_at` and
      `decode_at(&mut DecodeCursor, off)`, so `Persist` layers RFC-0120 methods directly over
      `Types` for declarations in `codingTableRoots` without re-emitting `encode_at`/`decode_at`. -/
  wireViewMode : Bool := false
  /-- Emit crate-root `#![no_std]` / `#![forbid(unsafe_code)]` attributes and `pub use` re-exports. -/
  standaloneModule : Bool := true
  /-- Emit `PERSIST_MAGIC_HEADER_V2` constant and `#[curry::verified]` header wrappers. -/
  emitHeaderWrappers : Bool := true
  /-- Maximum union arms emitted in a single direct `match`/`if` before chunking into
      `#[inline(never)]` helpers to prevent `.rodata` jump tables. -/
  maxDirectUnionArms : Nat := 3
  /-- Target Wadler-Lindig pretty-printer line width in columns. -/
  lineWidth : Nat := 100
  deriving BEq, Repr

private def walkValidatePath : RustPath :=
  RustPath.ext ["vx_fidl_walk"] "validate"

private def callAssoc (ty fnName : String) (args : List RustExpr) : RustExpr :=
  callPath (RustPath.plainAssoc ty [fnName]) args

private def retStmt (e : RustExpr) : RustStmt :=
  .expr (.return_ (some e)) true

private def tryOpt (inResult : Bool) (e : RustExpr) : RustExpr :=
  if inResult then .try_ (.method e "ok_or" [RustExpr.unit]) else .try_ e

private def failRet (inResult : Bool) : RustStmt :=
  retStmt (if inResult then RustExpr.err RustExpr.unit else RustExpr.none_)

private def guardFail (inResult : Bool) (cond : RustExpr) : RustStmt :=
  ifStmt cond [failRet inResult]

private def encodeAtParams : List RustParam :=
  [ { name := "buf", ty := mutByteSliceTy },
    { name := "off", ty := RustTy.usize },
    { name := "ool", ty := .ref none true RustTy.usize } ]

private def decodeAtParams (bytesTy : RustTy) : List RustParam :=
  [ { name := "bytes", ty := bytesTy },
    { name := "off", ty := RustTy.usize },
    { name := "ool", ty := .ref none true RustTy.usize } ]

/-- Convert a `<= 4`-byte primitive expression to its zero-extended little-endian `u32` payload. -/
private def primToInlineU32 (p : FidlPrimType) (val : RustExpr) : RustExpr :=
  match p with
  | .bool => .if_ val (.mk [] (some (intLit 1 (some "u32"))))
      (some (.block (.mk [] (some (intLit 0 (some "u32"))))))
  | .uint8 | .uint16 => .cast val RustTy.u32
  | .int8 => .cast (.cast val RustTy.u8) RustTy.u32
  | .int16 => .cast (.cast val RustTy.u16) RustTy.u32
  | .uint32 => val
  | .int32 => .cast val RustTy.u32
  | .float32 => .method val "to_bits"
  | _ => intLit 0 (some "u32")

/-! ## 2. Persistable Value Type Classification -/

/-- Classified handle-free persistable FIDL value type (used by `sliceOwned` codecs & views). -/
inductive PersistType where
  | prim (p : FidlPrimType)
  | enumTy (declName rsName : String) (p : FidlPrimType) (strict : Bool)
  | bitsTy (declName rsName : String) (p : FidlPrimType) (strict : Bool) (mask : Nat)
  | string (maxLen : Option Nat) (nullable : Bool)
  | primVec (p : FidlPrimType) (maxLen : Option Nat) (nullable : Bool)
  | stringVec (elemMax : Option Nat) (elemNullable : Bool) (maxLen : Option Nat) (nullable : Bool)
  | structTy (declName rsName : String) (inlineSize : Nat) (borrows nullable : Bool)
  | tableTy (declName rsName : String) (borrows : Bool)
  | unionTy (declName rsName : String) (borrows nullable : Bool)
  | unsupported
  deriving BEq, Repr

private def chunksOf {α : Type} (n : Nat) : List α → List (List α)
  | [] => []
  | xs =>
    if n == 0 then [xs]
    else
      let rec go : Nat → List α → List (List α)
        | 0, rest => if rest.isEmpty then [] else [rest]
        | fuel + 1, rest => if rest.isEmpty then [] else rest.take n :: go fuel (rest.drop n)
      go xs.length xs

/-- Check whether an `IrType` is a persistable (handle-free, non-cyclic) value type in either
    `sliceOwned` (`wireView = false`) or `wireView` (`wireView = true`) layout mode. -/
def isPersistableTypeWith (wireView : Bool) (lib : IrLibrary)
    (cyclicDecls wrappers : List String) : Nat → IrType → Bool
  | 0, _ => false
  | fuel + 1, t =>
    match t with
    | .primitive s _ => (primOfSubtype? s).isSome
    | .string _ _ _ => true
    | .array (.primitive "uint8" _) _ _ => wireView
    | .array elem n _ =>
      wireView && n <= 16 && isPersistableTypeWith true lib cyclicDecls wrappers fuel elem
    | .vector elem _ _ _ =>
      if wireView then
        match elem with
        | .primitive _ _ | .string _ _ _ | .identifier _ _ _ =>
          isPersistableTypeWith true lib cyclicDecls wrappers fuel elem
        | _ => false
      else
        match elem with
        | .primitive s _ => (primOfSubtype? s).isSome
        | .string _ _ _ => true
        | _ => false
    | .identifier n nullable _ =>
      if cyclicDecls.contains n then false
      else
        let scalarDecl? := if wireView then lookupFullDecl lib n else lib.lookup n
        match scalarDecl? with
        | some (.enum en) => !nullable && !en.members.isEmpty && (primOfSubtype? en.subtype).isSome
        | some (.bits b) => !nullable && (primOfSubtype? b.subtype).isSome
        | _ =>
          let decl? := if wireView then lookupFullDecl lib n else lib.lookupLocal n
          match decl? with
          | some (.struct s) =>
            !s.resource && IrAnalysis.isEmittableStruct cyclicDecls wrappers s &&
            !isSizeCyclic lib s.name && s.shape.maxHandles == 0 &&
            s.members.all (fun m => isPersistableTypeWith wireView lib cyclicDecls wrappers fuel m.type)
          | some (.table tb) =>
            !nullable && !tb.resource && IrAnalysis.isEmittableTable cyclicDecls tb &&
            !isSizeCyclic lib tb.name && tb.shape.maxHandles == 0 &&
            tb.members.all (fun m => isPersistableTypeWith wireView lib cyclicDecls wrappers fuel m.type)
          | some (.union u) =>
            !u.resource && IrAnalysis.isEmittableUnion cyclicDecls u &&
            !isSizeCyclic lib u.name && u.shape.maxHandles == 0 &&
            u.members.all (fun m => isPersistableTypeWith wireView lib cyclicDecls wrappers fuel m.type)
          | _ => false
    | _ => false

def isPersistableType (lib : IrLibrary) (wrappers : List String) : Nat → IrType → Bool :=
  isPersistableTypeWith false lib [] wrappers

def isEmittableStructWith (wireView : Bool) (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (s : IrStruct) : Bool :=
  !s.resource && IrAnalysis.isEmittableStruct cyclicDecls wrappers s &&
  !isSizeCyclic lib s.name && s.shape.maxHandles == 0 &&
  s.members.all (fun m => isPersistableTypeWith wireView lib cyclicDecls wrappers irAnalysisFuel m.type)

def isEmittableTableWith (wireView : Bool) (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (tb : IrTable) : Bool :=
  !tb.resource && IrAnalysis.isEmittableTable cyclicDecls tb &&
  !isSizeCyclic lib tb.name && tb.shape.maxHandles == 0 &&
  tb.members.all (fun m => isPersistableTypeWith wireView lib cyclicDecls wrappers irAnalysisFuel m.type)

def isEmittableUnionWith (wireView : Bool) (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (u : IrUnion) : Bool :=
  !u.resource && IrAnalysis.isEmittableUnion cyclicDecls u &&
  !isSizeCyclic lib u.name && u.shape.maxHandles == 0 &&
  u.members.all (fun m => isPersistableTypeWith wireView lib cyclicDecls wrappers irAnalysisFuel m.type)

def isEmittableStruct (lib : IrLibrary) (wrappers : List String) (s : IrStruct) : Bool :=
  isEmittableStructWith false lib [] wrappers s

def isEmittableTable (lib : IrLibrary) (wrappers : List String) (tb : IrTable) : Bool :=
  isEmittableTableWith false lib [] wrappers tb

def isEmittableUnion (lib : IrLibrary) (wrappers : List String) (u : IrUnion) : Bool :=
  isEmittableUnionWith false lib [] wrappers u

def irTypeNeedsDistinctView (lib : IrLibrary) : Nat → IrType → Bool
  | 0, _ => false
  | fuel + 1, t =>
    match t with
    | .vector (.primitive "uint8" _) _ _ _ => false
    | .vector _ _ _ _ => true
    | .identifier n _ _ =>
      match lib.lookupLocal n with
      | some (.struct s) => s.members.any (fun m => irTypeNeedsDistinctView lib fuel m.type)
      | some (.table tb) => tb.members.any (fun m => irTypeNeedsDistinctView lib fuel m.type)
      | some (.union u) => u.members.any (fun m => irTypeNeedsDistinctView lib fuel m.type)
      | _ => false
    | _ => false

def structBorrows (lib : IrLibrary) (s : IrStruct) : Bool :=
  let cyclic := computeCyclicDecls lib
  let wrappers := payloadWrapperNames lib
  s.members.any (fun m => irTypeBorrowsWith lib cyclic wrappers irAnalysisFuel m.type)

def tableBorrows (lib : IrLibrary) (tb : IrTable) : Bool :=
  let cyclic := computeCyclicDecls lib
  let wrappers := payloadWrapperNames lib
  tb.members.any (fun m => irTypeBorrowsWith lib cyclic wrappers irAnalysisFuel m.type)

def unionBorrows (lib : IrLibrary) (u : IrUnion) : Bool :=
  let cyclic := computeCyclicDecls lib
  let wrappers := payloadWrapperNames lib
  u.members.any (fun m => irTypeBorrowsWith lib cyclic wrappers irAnalysisFuel m.type)

def structNeedsDistinctView (lib : IrLibrary) (s : IrStruct) : Bool :=
  s.members.any (fun m => irTypeNeedsDistinctView lib irAnalysisFuel m.type)

def tableNeedsDistinctView (lib : IrLibrary) (tb : IrTable) : Bool :=
  tb.members.any (fun m => irTypeNeedsDistinctView lib irAnalysisFuel m.type)

def unionNeedsDistinctView (lib : IrLibrary) (u : IrUnion) : Bool :=
  u.members.any (fun m => irTypeNeedsDistinctView lib irAnalysisFuel m.type)

/-- Classify an `IrType` into a structured `PersistType` for `sliceOwned` codecs & views. -/
def classifyType (lib : IrLibrary) (wrappers : List String) (t : IrType) : PersistType :=
  match t with
  | .primitive s _ => (primOfSubtype? s).map .prim |>.getD .unsupported
  | .string m nullable _ => .string m nullable
  | .vector elem m nullable _ =>
    match elem with
    | .primitive s _ => (primOfSubtype? s).map (fun p => .primVec p m nullable) |>.getD .unsupported
    | .string em en _ => .stringVec em en m nullable
    | _ => .unsupported
  | .identifier n nullable _ =>
    match lib.lookup n with
    | some (.enum en) =>
      if !nullable && !en.members.isEmpty then
        match primOfSubtype? en.subtype with
        | some p => .enumTy n (typeIdent n) p en.strict
        | none => .unsupported
      else .unsupported
    | some (.bits b) =>
      if !nullable then
        match primOfSubtype? b.subtype with
        | some p => .bitsTy n (typeIdent n) p b.strict b.mask
        | none => .unsupported
      else .unsupported
    | _ =>
      match lib.lookupLocal n with
      | some (.struct s) =>
        if isEmittableStruct lib wrappers s then
          .structTy n (typeIdent n) s.shape.inlineSize (structBorrows lib s) nullable
        else .unsupported
      | some (.table tb) =>
        if !nullable && isEmittableTable lib wrappers tb then
          .tableTy n (typeIdent n) (tableBorrows lib tb)
        else .unsupported
      | some (.union u) =>
        if isEmittableUnion lib wrappers u then
          .unionTy n (typeIdent n) (unionBorrows lib u) nullable
        else .unsupported
      | _ => .unsupported
  | _ => .unsupported

private def namedLt (name : String) (borrows : Bool) : RustTy :=
  RustTy.named (RustPath.plain name) (if borrows then [.lifetime "a"] else [])

def PersistType.viewTy : PersistType → RustTy
  | .prim p => primToRustTy p
  | .enumTy _ rs _ _ | .bitsTy _ rs _ _ _ => RustTy.named (RustPath.plain rs)
  | .string _ nullable => wrapOptTy nullable (RustTy.strRef (some "a"))
  | .primVec .uint8 _ nullable => wrapOptTy nullable (RustTy.byteSlice (some "a"))
  | .primVec .bool _ nullable => wrapOptTy nullable (RustTy.named (vecViewsPath "BoolVec") [.lifetime "a"])
  | .primVec p _ nullable => wrapOptTy nullable (RustTy.named (vecViewsPath "ScalarVec") [.lifetime "a", .ty (primToRustTy p)])
  | .stringVec _ true _ nullable => wrapOptTy nullable (RustTy.named (vecViewsPath "OptStringVec") [.lifetime "a"])
  | .stringVec _ false _ nullable => wrapOptTy nullable (RustTy.named (vecViewsPath "StringVec") [.lifetime "a"])
  | .structTy _ rs _ borrows nullable | .unionTy _ rs borrows nullable =>
    wrapOptTy nullable (namedLt (rs ++ "View") borrows)
  | .tableTy _ rs borrows => namedLt (rs ++ "View") borrows
  | .unsupported => RustTy.byteSlice (some "a")

private structure DecodeHelperNeed where
  usesBoolVec : Bool := false
  usesStrVec : Bool := false
  usesOptStrVec : Bool := false

private def DecodeHelperNeed.merge (a b : DecodeHelperNeed) : DecodeHelperNeed :=
  { usesBoolVec := a.usesBoolVec || b.usesBoolVec
    usesStrVec := a.usesStrVec || b.usesStrVec
    usesOptStrVec := a.usesOptStrVec || b.usesOptStrVec }

private def scanDecodeHelperNeed (lib : IrLibrary) (wrappers : List String) :
    Nat → IrType → DecodeHelperNeed
  | 0, _ => {}
  | fuel + 1, t =>
    match classifyType lib wrappers t with
    | .primVec .bool _ _ => { usesBoolVec := true }
    | .stringVec _ false _ _ => { usesStrVec := true }
    | .stringVec _ true _ _ => { usesOptStrVec := true }
    | .structTy n _ _ _ _ =>
      match lib.lookupLocal n with
      | some (.struct s) => s.members.foldl (fun a m => a.merge (scanDecodeHelperNeed lib wrappers fuel m.type)) {}
      | _ => {}
    | .tableTy n _ _ =>
      match lib.lookupLocal n with
      | some (.table tb) => tb.members.foldl (fun a m => a.merge (scanDecodeHelperNeed lib wrappers fuel m.type)) {}
      | _ => {}
    | .unionTy n _ _ _ =>
      match lib.lookupLocal n with
      | some (.union u) => u.members.foldl (fun a m => a.merge (scanDecodeHelperNeed lib wrappers fuel m.type)) {}
      | _ => {}
    | _ => {}

/-! ## 3. `sliceOwned` Value & Envelope Encode / Decode AST Builders -/

private def guardZeroPad (inResult : Bool) (bytesExpr offExpr : RustExpr) (padLen : Nat) : List RustStmt :=
  if padLen == 0 then []
  else
    let sliceExpr := tryOpt inResult (callPath (codecViewPath "bytes_at") [bytesExpr, offExpr, intLit padLen])
    [guardFail inResult (.unary .not (callPath (wirePath "all_zero") [sliceExpr]))]

private def derefIf (byRef : Bool) (e : RustExpr) : RustExpr := if byRef then .unary .deref e else e
private def refIf (byRef : Bool) (e : RustExpr) : RustExpr := if byRef then e else .unary .ref e

def emitEncodeVal (ty : PersistType) (bufExpr offExpr oolExpr valExpr : RustExpr)
    (byRef : Bool) : List RustStmt :=
  let vVal := derefIf byRef valExpr
  let vRef := refIf byRef valExpr
  match ty with
  | .prim p => [retErrIfNot (callPath (codecEncPath (primEncFnName p)) [bufExpr, offExpr, vVal]) "BUFFER_TOO_SMALL"]
  | .enumTy _ _ p _ =>
    [retErrIfNot (callPath (codecEncPath (primEncFnName p)) [bufExpr, offExpr, .method vVal "into_raw"]) "BUFFER_TOO_SMALL"]
  | .bitsTy _ _ p strict mask =>
    strictBitsCheckStmts strict p mask (.method vVal "bits") ++
    [retErrIfNot (callPath (codecEncPath (primEncFnName p)) [bufExpr, offExpr, .method vVal "bits"]) "BUFFER_TOO_SMALL"]
  | .string maxLen nullable =>
    wrapNullableStmts nullable "sv" vVal (fun s =>
      [tryStmt (callPath (codecEncPath "write_str") [bufExpr, offExpr, oolExpr, s, maxBoundExpr maxLen])])
  | .primVec p maxLen nullable =>
    let vecFn := match p with
      | .bool => codecEncPath "write_bool_vec" | .uint8 => codecEncPath "write_u8_vec"
      | .uint16 => codecEncPath "write_u16_vec" | .uint32 => codecEncPath "write_u32_vec"
      | .uint64 => codecEncPath "write_u64_vec" | _ => codecEncPath "write_vec"
    wrapNullableStmts nullable "vv" vVal (fun s =>
      [tryStmt (callPath vecFn [bufExpr, offExpr, oolExpr, s, maxBoundExpr maxLen])])
  | .stringVec elemMax elemNullable maxLen nullable =>
    let fnPath := codecEncPath (if elemNullable then "write_opt_str_vec" else "write_str_vec")
    wrapNullableStmts nullable "vv" vVal (fun s =>
      [tryStmt (callPath fnPath [bufExpr, offExpr, oolExpr, s, maxBoundExpr elemMax, maxBoundExpr maxLen])])
  | .structTy _ _ _ _ false | .tableTy _ _ _ | .unionTy _ _ _ false =>
    [tryStmt (.method vRef "encode_at" [bufExpr, offExpr, oolExpr])]
  | .structTy _ _ inlineSz _ true =>
    let alSz := al8 inlineSz
    [ifLetSomeStmt "sv" vRef [
      retErrIfNot (callPath (codecEncPath "write_u64") [bufExpr, offExpr, .pathOf (wirePath "FIDL_ALLOC_PRESENT")]) "BUFFER_TOO_SMALL",
      letVar "box_start" (.unary .deref oolExpr),
      retErrIfNot (callPath (codecEncPath "zero_range") [bufExpr, .var "box_start", intLit alSz]) "BUFFER_TOO_SMALL",
      .assign .assign (.unary .deref oolExpr) (.binary .add (.var "box_start") (intLit alSz)),
      tryStmt (.method (.var "sv") "encode_at" [bufExpr, .var "box_start", oolExpr]) ]]
  | .unionTy _ _ _ true =>
    let absentBr := .block (.mk [retErrIfNot (callPath (codecEncPath "write_union_absent") [bufExpr, offExpr]) "BUFFER_TOO_SMALL"] none)
    [.expr (.ifLet (.tupleStruct (RustPath.plain "Some") [.ident "uv" false]) vRef
      (.mk [tryStmt (.method (.var "uv") "encode_at" [bufExpr, offExpr, oolExpr])] none) (some absentBr)) false]
  | .unsupported => [retErr "NOT_SUPPORTED"]

private def inlineEnvelopeU32? (ty : PersistType) (valExpr : RustExpr) (byRef : Bool) : Option RustExpr :=
  let vVal := derefIf byRef valExpr
  match ty with
  | .prim p => if p.inlineSize ≤ 4 then some (primToInlineU32 p vVal) else none
  | .enumTy _ _ p _ => if p.inlineSize ≤ 4 then some (primToInlineU32 p (.method vVal "into_raw")) else none
  | .bitsTy _ _ p _ _ => if p.inlineSize ≤ 4 then some (primToInlineU32 p (.method vVal "bits")) else none
  | _ => none

private def emitEncodeEnvelope (ty : PersistType) (inlineSz : Nat)
    (bufExpr hdrOffExpr oolExpr valExpr : RustExpr) (byRef : Bool)
    (unionOrdinal : Option Nat) : List RustStmt :=
  let zeroH := intLit 0 (some "u16")
  if inlineSz ≤ 4 then
    let writeHdr (valU32 : RustExpr) : RustStmt :=
      match unionOrdinal with
      | some ord =>
        retErrIfNot (callPath (codecEncPath "write_union_inline")
          [bufExpr, hdrOffExpr, intLit ord (some "u64"), valU32, zeroH]) "BUFFER_TOO_SMALL"
      | none =>
        retErrIfNot (callPath (codecEncPath "write_envelope_inline")
          [bufExpr, hdrOffExpr, valU32, zeroH]) "BUFFER_TOO_SMALL"
    match inlineEnvelopeU32? ty valExpr byRef with
    | some u32Expr =>
      let bitsCheck :=
        match ty with
        | .bitsTy _ _ p strict mask =>
          strictBitsCheckStmts strict p mask (.method (derefIf byRef valExpr) "bits")
        | _ => []
      bitsCheck ++ [writeHdr u32Expr]
    | none =>
      let valOff := match unionOrdinal with | some _ => offAddExpr hdrOffExpr 8 | none => hdrOffExpr
      writeHdr (intLit 0 (some "u32")) :: emitEncodeVal ty bufExpr valOff oolExpr valExpr byRef
  else
    let inlPad := al8 inlineSz
    let envBytesU32 := .cast (.var "env_bytes") RustTy.u32
    let writeOolHdr : RustStmt :=
      match unionOrdinal with
      | some ord =>
        retErrIfNot (callPath (codecEncPath "write_union_ool")
          [bufExpr, hdrOffExpr, intLit ord (some "u64"), envBytesU32, zeroH]) "BUFFER_TOO_SMALL"
      | none =>
        retErrIfNot (callPath (codecEncPath "write_envelope_ool")
          [bufExpr, hdrOffExpr, envBytesU32, zeroH]) "BUFFER_TOO_SMALL"
    [ letVar "env_start" (.unary .deref oolExpr),
      retErrIfNot (callPath (codecEncPath "zero_range") [bufExpr, .var "env_start", intLit inlPad]) "BUFFER_TOO_SMALL",
      .assign .assign (.unary .deref oolExpr) (.binary .add (.var "env_start") (intLit inlPad)) ] ++
    emitEncodeVal ty bufExpr (.var "env_start") oolExpr valExpr byRef ++
    [ letVar "env_bytes" (.binary .sub (.unary .deref oolExpr) (.var "env_start")),
      retErrIf (.binary .gt (.var "env_bytes") (maxBoundExpr none)) "OUT_OF_RANGE",
      writeOolHdr ]

def emitDecodeVal (ty : PersistType) (bytesExpr offExpr oolExpr : RustExpr)
    (outVar : String) (inResult : Bool := false) : List RustStmt :=
  let try_ := tryOpt inResult
  let bind (tyAnn : Option RustTy) (e : RustExpr) : List RustStmt := [letVar outVar e false tyAnn]
  let optGuard (nullable : Bool) (presentExpr : RustExpr) : RustExpr :=
    if !nullable then presentExpr
    else
      let pres := try_ (callPath (codecViewPath "vec_presence_at") [bytesExpr, offExpr])
      .if_ pres (.mk [] (some (RustExpr.some_ presentExpr))) (some (.block (.mk [] (some RustExpr.none_))))
  match ty with
  | .prim p => bind none (try_ (callPath (codecViewPath (primViewFnName p)) [bytesExpr, offExpr]))
  | .enumTy _ rs p true =>
    bind none (try_ (callAssoc rs "from_raw" [try_ (callPath (codecViewPath (primViewFnName p)) [bytesExpr, offExpr])]))
  | .enumTy _ rs p false =>
    bind none (callAssoc rs "from_raw_allow_unknown" [try_ (callPath (codecViewPath (primViewFnName p)) [bytesExpr, offExpr])])
  | .bitsTy _ rs p strict mask =>
    let rawVar := s!"raw_{outVar}"
    let strictCheck :=
      if !strict then []
      else [guardFail inResult (.binary .ne (.binary .bitAnd (.var rawVar) (.unary .not (.cast (intLit mask (some "u64")) (primToRustTy p)))) (intLit 0))]
    letVar rawVar (try_ (callPath (codecViewPath (primViewFnName p)) [bytesExpr, offExpr])) :: strictCheck ++
    bind none (callAssoc rs "from_bits_retain" [.var rawVar])
  | .string maxLen nullable =>
    bind none (optGuard nullable (try_ (callPath (codecViewPath "take_str_present") [bytesExpr, offExpr, oolExpr, maxBoundExpr maxLen])))
  | .primVec .uint8 maxLen nullable =>
    bind none (optGuard nullable (try_ (callPath (codecViewPath "vec_bytes_present") [bytesExpr, offExpr, oolExpr, intLit 1, maxBoundExpr maxLen])))
  | .primVec .bool maxLen nullable =>
    bind none (optGuard nullable (try_ (.call (.var "decode_bool_vec") [bytesExpr, offExpr, oolExpr, maxBoundExpr maxLen])))
  | .primVec p maxLen false =>
    let vv := try_ (callPath (codecViewPath "vec_view") [bytesExpr, offExpr, oolExpr, intLit p.inlineSize, maxBoundExpr maxLen])
    bind (some ty.viewTy) (try_ (callPath (vecViewsPath "ScalarVec" ["from_vec_view"]) [vv]))
  | .primVec p maxLen true =>
    let optVv := try_ (callPath (codecViewPath "opt_vec_view") [bytesExpr, offExpr, oolExpr, intLit p.inlineSize, maxBoundExpr maxLen])
    bind (some ty.viewTy) (.match_ optVv [
      .mk (.tupleStruct (RustPath.plain "Some") [.ident "vv" false]) none
        (RustExpr.some_ (try_ (callPath (vecViewsPath "ScalarVec" ["from_vec_view"]) [.var "vv"]))),
      .mk (.path (RustPath.plain "None")) none RustExpr.none_ ])
  | .stringVec elemMax elemNullable maxLen nullable =>
    let fnName := if elemNullable then "decode_opt_str_vec" else "decode_str_vec"
    bind none (optGuard nullable (try_ (.call (.var fnName) [bytesExpr, offExpr, oolExpr, maxBoundExpr elemMax, maxBoundExpr maxLen])))
  | .structTy _ rs _ _ false | .tableTy _ rs _ | .unionTy _ rs _ false =>
    bind none (try_ (callAssoc (rs ++ "View") "decode_at" [bytesExpr, offExpr, oolExpr]))
  | .structTy _ rs inlineSz _ true =>
    let alSz := al8 inlineSz
    let presVar := s!"pres_{outVar}"
    let presentStmts := [
      letVar "box_start" (.unary .deref oolExpr),
      guardFail inResult (.binary .or (.binary .gt (.var "box_start") (.method bytesExpr "len"))
        (.binary .gt (intLit alSz) (.binary .sub (.method bytesExpr "len") (.var "box_start"))))
    ] ++ guardZeroPad inResult bytesExpr (offAddExpr (.var "box_start") inlineSz) (alSz - inlineSz) ++ [
      .assign .assign (.unary .deref oolExpr) (.binary .add (.var "box_start") (intLit alSz)) ]
    let decExpr := RustExpr.some_ (try_ (callAssoc (rs ++ "View") "decode_at" [bytesExpr, .var "box_start", oolExpr]))
    let elseBr := .if_ (.binary .eq (.var presVar) (.pathOf (wirePath "FIDL_ALLOC_PRESENT")))
      (.mk presentStmts (some decExpr)) (some (.block (.mk [failRet inResult] none)))
    [ letVar presVar (try_ (callPath (codecViewPath "u64_at") [bytesExpr, offExpr])),
      letVar outVar (.if_ (.binary .eq (.var presVar) (.pathOf (wirePath "FIDL_ALLOC_ABSENT")))
        (.mk [] (some RustExpr.none_)) (some elseBr)) ]
  | .unionTy _ rs _ true =>
    let tagVar := s!"tag_{outVar}"
    let decExpr := RustExpr.some_ (try_ (callAssoc (rs ++ "View") "decode_at" [bytesExpr, offExpr, oolExpr]))
    [ letVar tagVar (try_ (callPath (codecViewPath "union_tag") [bytesExpr, offExpr])),
      letVar outVar (.if_ (.method (.var tagVar) "is_absent") (.mk [] (some RustExpr.none_)) (some (.block (.mk [] (some decExpr))))) ]
  | .unsupported => [failRet inResult]

private def emitDecodeEnvelope (ty : PersistType) (inlineSz : Nat)
    (bytesExpr envExpr valOffExpr oolExpr : RustExpr) (outVar : String)
    (inResult : Bool) : List RustStmt :=
  if inlineSz ≤ 4 then
    guardFail inResult (.binary .or (.unary .not (.method envExpr "is_inline")) (.binary .ne (.field envExpr "num_handles") (intLit 0))) ::
    guardZeroPad inResult bytesExpr (offAddExpr valOffExpr inlineSz) (4 - inlineSz) ++
    emitDecodeVal ty bytesExpr valOffExpr oolExpr outVar inResult
  else
    let inlPad := al8 inlineSz
    [ guardFail inResult (.binary .or (.unary .not (.method envExpr "is_out_of_line")) (.binary .ne (.field envExpr "num_handles") (intLit 0))),
      letVar "env_bytes" (.cast (.field envExpr "bytes_or_inline") RustTy.usize),
      letVar "env_start" (.unary .deref oolExpr),
      guardFail inResult (.binary .or
        (.binary .or (.binary .gt (.var "env_start") (.method bytesExpr "len"))
          (.binary .gt (.var "env_bytes") (.binary .sub (.method bytesExpr "len") (.var "env_start"))))
        (.binary .lt (.var "env_bytes") (intLit inlPad))) ] ++
    guardZeroPad inResult bytesExpr (offAddExpr (.var "env_start") inlineSz) (inlPad - inlineSz) ++
    [ .assign .assign (.unary .deref oolExpr) (.binary .add (.var "env_start") (intLit inlPad)) ] ++
    emitDecodeVal ty bytesExpr (.var "env_start") oolExpr outVar inResult ++
    [ guardFail inResult (.binary .ne (.unary .deref oolExpr) (.binary .add (.var "env_start") (.var "env_bytes"))) ]

/-! ## 4. Shared Persistence Method & Free-Function Builders -/

private def tailPadCheckStmts (bufVar : String) (inlineSz : Nat) (onFail : RustStmt) : List RustStmt :=
  let asz := al8 inlineSz
  if inlineSz < asz then
    let padSlice := callPath (codecViewPath "bytes_at")
      [.var bufVar, intLit (persistHeaderSize + inlineSz), intLit (asz - inlineSz)]
    [.expr (.ifLet (.tupleStruct (RustPath.plain "Some") [.ident "pad" false]) padSlice
      (.mk [ifStmt (.unary .not (callPath (wirePath "all_zero") [.var "pad"])) [onFail]] none)
      (some (.block (.mk [onFail] none)))) false]
  else []

def emitPersistIntoMethod (declName : String) (inlineSz : Nat) : RustImplItem :=
  let asz := al8 inlineSz
  let minBytes := .binary .add (.pathOf (persistPath "FIDL_PERSIST_HEADER_SIZE")) (intLit asz)
  .fn_ {
    doc := [s!"Encode `self` as an RFC-0120 FIDL v2 persisted `{declName}` payload into 8-byte-aligned `buf`."]
    attrs := [RustAttr.inlineNever], vis := .pub, name := "persist_into", selfParam := .ref none
    params := [{ name := "buf", ty := mutByteSliceTy }]
    retTy := some (RustTy.result RustTy.usize statusTy)
    body := .mk [
      retErrIf (.binary .lt (.method (.var "buf") "len") minBytes) "BUFFER_TOO_SMALL",
      tryStmt (callPath (persistPath "write_persist_header") [.var "buf"]),
      retErrIfNot (callPath (codecEncPath "zero_range") [.var "buf", .pathOf (persistPath "FIDL_PERSIST_HEADER_SIZE"), intLit asz]) "BUFFER_TOO_SMALL",
      letVar "ool" minBytes true (some RustTy.usize),
      tryStmt (.method (.var "self") "encode_at" [.var "buf", .pathOf (persistPath "FIDL_PERSIST_HEADER_SIZE"), .unary .refMut (.var "ool")])
    ] (some (RustExpr.ok (.var "ool"))) }

/-- Emit `<Name>::validate_persisted(buf: &[u8]) -> bool`:
    - When `hasCodingRoot = true` (`CODING_TABLE_DATA` + `<TYPE>_CODING_ROOT_IDX` present),
      delegates directly to `vx_fidl_persist::validate_persist_header(buf)` and
      `vx_fidl_walk::validate(&CODING_TABLE_DATA, <TYPE>_CODING_ROOT_IDX, payload, &[])`
      using panic-free `buf.get(FIDL_PERSIST_HEADER_SIZE..)`.
    - When `hasCodingRoot = false` (standalone mode without a compiled coding-table root),
      delegates to `<viewName>::decode_persisted(buf).is_ok()` (never emitting a `false` stub). -/
def emitValidatePersistedMethod (declName viewName : String) (hasCodingRoot : Bool) : RustImplItem :=
  let body : RustBlock :=
    if hasCodingRoot then
      let rootConst := typeRootConstName declName
      .mk [
        ifStmt (.unary .not (callPath (persistPath "validate_persist_header") [.var "buf"]))
          [retStmt (.lit (.bool false))]
      ] (some (.match_
          (.method (.var "buf") "get" [.range (some (.pathOf (persistPath "FIDL_PERSIST_HEADER_SIZE"))) none false]) [
            .mk (.tupleStruct (RustPath.plain "Some") [.ident "payload" false]) none
              (callPath walkValidatePath [
                .unary .ref (.var codingTableLocalStaticName),
                .var rootConst,
                .var "payload",
                emptyRefSlice ]),
            .mk (.path (RustPath.plain "None")) none (.lit (.bool false)) ]))
    else
      .mk [] (some (.method (callAssoc viewName "decode_persisted" [.var "buf"]) "is_ok"))
  .fn_ {
    doc := [s!"Validate an RFC-0120 FIDL v2 persisted `{declName}` byte slice."]
    attrs := [RustAttr.inlineNever], vis := .pub, name := "validate_persisted"
    params := [{ name := "buf", ty := RustTy.byteSlice }], retTy := some RustTy.bool
    body := body }

private def emitPersistPreChecks (targetTy : String) (hasCodingRoot : Bool) (inlineSz : Nat) :
    RustExpr × List RustStmt :=
  let asz := al8 inlineSz
  let minBytes := .binary .add (.pathOf (persistPath "FIDL_PERSIST_HEADER_SIZE")) (intLit asz)
  let retInv := retErr "INVALID_ARGS"
  let stmts : List RustStmt :=
    if hasCodingRoot then
      [ifStmt (.unary .not (callAssoc targetTy "validate_persisted" [.var "bytes"])) [retInv]]
    else
      ifStmt (.binary .or (.binary .lt (.method (.var "bytes") "len") minBytes)
        (.unary .not (callPath (persistPath "validate_persist_header") [.var "bytes"]))) [retInv] ::
      tailPadCheckStmts "bytes" inlineSz retInv
  (minBytes, stmts)

private def emitSliceDecodePersistedMethod (declName rsName : String) (borrows hasCodingRoot : Bool)
    (inlineSz : Nat) : RustImplItem :=
  let bytesTy := RustTy.byteSlice (if borrows then some "a" else none)
  let (minBytes, preChecks) := emitPersistPreChecks rsName hasCodingRoot inlineSz
  .fn_ {
    doc := [s!"Validate and decode an RFC-0120 FIDL v2 persisted `{declName}` byte slice."]
    attrs := [RustAttr.inlineNever], vis := .pub, name := "decode_persisted"
    params := [{ name := "bytes", ty := bytesTy }], retTy := some (RustTy.result RustTy.selfTy statusTy)
    body := .mk (preChecks ++ [letVar "ool" minBytes true (some RustTy.usize)])
      (some (.match_ (callAssoc "Self" "decode_at" [.var "bytes", .pathOf (persistPath "FIDL_PERSIST_HEADER_SIZE"), .unary .refMut (.var "ool")]) [
        .mk (.tupleStruct (RustPath.plain "Some") [.ident "v" false])
          (some (.binary .eq (.var "ool") (.method (.var "bytes") "len"))) (RustExpr.ok (.var "v")),
        .mk .wild none (statusErr "INVALID_ARGS") ])) }

private def emitWireViewDecodePersistedMethod (declName : String) (borrows hasCodingRoot : Bool)
    (inlineSz : Nat) : RustImplItem :=
  let bytesTy := RustTy.byteSlice (if borrows then some "a" else none)
  let (minBytes, preChecks) := emitPersistPreChecks "Self" hasCodingRoot inlineSz
  .fn_ {
    doc := [s!"Validate and decode an RFC-0120 FIDL v2 persisted `{declName}` byte slice."]
    attrs := [RustAttr.inlineNever], vis := .pub, name := "decode_persisted"
    params := [{ name := "bytes", ty := bytesTy }], retTy := some (RustTy.result RustTy.selfTy statusTy)
    body := .mk (preChecks ++ [
      letVar "cur"
        (okOrStatus (callPath (codecViewPath "DecodeCursor" ["new"])
          [.var "bytes", emptyMutSlice, minBytes])) true,
      letVar "v"
        (okOrStatus (callAssoc "Self" "decode_at"
          [.unary .refMut (.var "cur"), .pathOf (persistPath "FIDL_PERSIST_HEADER_SIZE")])),
      retErrIf (.binary .ne (.method (.var "cur") "ool") (.method (.var "bytes") "len"))
        "INVALID_ARGS"
    ]) (some (RustExpr.ok (.var "v"))) }

private def emitDelegateDecodeFn (doc name targetTy : String) (borrows : Bool) (retTy : RustTy) : RustImplItem :=
  .fn_ {
    doc := [doc], attrs := [RustAttr.inlineAlways], vis := .pub, name := name
    params := [{ name := "bytes", ty := RustTy.byteSlice (if borrows then some "a" else none) }]
    retTy := some (RustTy.result retTy statusTy)
    body := .mk [] (some (callAssoc targetTy "decode_persisted" [.var "bytes"])) }

private def emitFreePersistFns (declName rsName : String) (borrows : Bool) : List RustItem :=
  let snk := toSnakeCase (shortName declName)
  let viewName := rsName ++ "View"
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  let bytesTy := RustTy.byteSlice (if borrows then some "a" else none)
  let valRefTy := .ref none false (RustTy.named (RustPath.plain rsName) (if borrows then [.lifetime "_"] else []))
  let viewRetTy := RustTy.result (namedLt viewName borrows) statusTy
  [ .fn_ {
      doc := [s!"Encode `{declName}` into an RFC-0120 FIDL v2 persisted byte slice."]
      attrs := [RustAttr.inlineAlways], vis := .pub, name := s!"persist_{snk}"
      params := [{ name := "val", ty := valRefTy }, { name := "buf", ty := mutByteSliceTy }]
      retTy := some (RustTy.result RustTy.usize statusTy)
      body := .mk [] (some (.method (.var "val") "persist_into" [.var "buf"])) },
    .fn_ {
      doc := [s!"Validate and unpersist an RFC-0120 FIDL v2 `{declName}` byte slice."]
      attrs := [RustAttr.inlineAlways], vis := .pub, name := s!"unpersist_{snk}", generics := generics
      params := [{ name := "bytes", ty := bytesTy }], retTy := some viewRetTy
      body := .mk [] (some (callAssoc viewName "decode_persisted" [.var "bytes"])) },
    .fn_ {
      doc := [s!"Validate and decode an RFC-0120 FIDL v2 persisted `{declName}` byte slice."]
      attrs := [RustAttr.inlineAlways], vis := .pub, name := s!"decode_persisted_{snk}", generics := generics
      params := [{ name := "bytes", ty := bytesTy }], retTy := some viewRetTy
      body := .mk [] (some (callAssoc viewName "decode_persisted" [.var "bytes"])) },
    .fn_ {
      doc := [s!"Validate an RFC-0120 FIDL v2 persisted `{declName}` byte slice."]
      attrs := [RustAttr.inlineAlways], vis := .pub, name := s!"validate_persisted_{snk}"
      params := [{ name := "buf", ty := RustTy.byteSlice }], retTy := some RustTy.bool
      body := .mk [] (some (callAssoc rsName "validate_persisted" [.var "buf"])) } ]

private def mkViewAlias (declName rsName : String) (borrows : Bool) : RustItem :=
  .typeAlias {
    doc := [s!"Decoded zero-copy view of persisted `{declName}`."]
    vis := .pub, name := rsName ++ "View"
    generics := if borrows then [.lifetime "a"] else [], ty := namedLt rsName borrows }

private def emitWireViewPersistDeclItems (declName rsName : String) (borrows hasCodingRoot : Bool)
    (inlineSz : Nat) : List RustItem :=
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  [ mkViewAlias declName rsName borrows,
    .impl_ {
      generics := generics
      selfTy := namedLt rsName borrows
      items := [
        emitPersistIntoMethod declName inlineSz,
        emitValidatePersistedMethod declName (rsName ++ "View") hasCodingRoot,
        emitWireViewDecodePersistedMethod declName borrows hasCodingRoot inlineSz,
        emitDelegateDecodeFn s!"Validate and unpersist an RFC-0120 FIDL v2 `{declName}` byte slice."
          "unpersist" "Self" borrows RustTy.selfTy
      ]
    } ] ++
  emitFreePersistFns declName rsName borrows

private def emitPersistImplBlocks (declName rsName : String)
    (borrows distinctView hasCodingRoot : Bool)
    (inlineSz : Nat) (encodeItems decodeItems : List RustImplItem) : List RustItem :=
  let viewName := rsName ++ "View"
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  let viewSelfTy := namedLt viewName borrows
  let decMethods := decodeItems ++ [
    emitSliceDecodePersistedMethod declName rsName borrows hasCodingRoot inlineSz,
    emitDelegateDecodeFn s!"Validate and unpersist an RFC-0120 FIDL v2 `{declName}` byte slice."
      "unpersist" "Self" borrows RustTy.selfTy ]
  let mainDec :=
    if !distinctView then decMethods
    else [
      emitDelegateDecodeFn s!"Validate and decode an RFC-0120 FIDL v2 persisted `{declName}` byte slice."
        "decode_persisted" viewName borrows viewSelfTy,
      emitDelegateDecodeFn s!"Validate and unpersist an RFC-0120 FIDL v2 `{declName}` byte slice."
        "unpersist" viewName borrows viewSelfTy ]
  let mainImpl : RustItem := .impl_ {
    generics := generics, selfTy := namedLt rsName borrows
    items := encodeItems ++ [
      emitPersistIntoMethod declName inlineSz,
      emitValidatePersistedMethod declName viewName hasCodingRoot ] ++ mainDec }
  if !distinctView then [mainImpl]
  else [mainImpl, .impl_ { generics := generics, selfTy := viewSelfTy, items := decMethods }]

/-! ## 5. Struct, Table & Union Persistence Emitters -/

def emitPersistStructItems (lib : IrLibrary) (wrappers : List String) (cfg : PersistConfig)
    (s : IrStruct) : List RustItem :=
  let rsName := typeIdent s.name
  let borrows := structBorrows lib s
  let hasRoot := cfg.codingTableRoots.contains s.name
  if cfg.wireViewMode then
    if isEmittableStructWith true lib (computeCyclicDecls lib) wrappers s then
      emitWireViewPersistDeclItems s.name rsName borrows hasRoot s.shape.inlineSize
    else []
  else
    let distinctView := structNeedsDistinctView lib s
    let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
    let bytesTy := RustTy.byteSlice (if borrows then some "a" else none)
    let viewDef :=
      if !distinctView then mkViewAlias s.name rsName borrows
      else .struct_ {
        doc := [s!"Decoded zero-copy view of persisted `{s.name}`."], attrs := [RustAttr.derive ["Copy", "Clone"]], vis := .pub
        name := rsName ++ "View", generics := generics
        kind := .named (s.members.map (fun m => { vis := .pub, name := fieldIdent m.name, ty := (classifyType lib wrappers m.type).viewTy })) }
    let encodeFn : RustImplItem := .fn_ {
      attrs := [RustAttr.allow ["unused_mut", "unused_variables"], RustAttr.inlineNever]
      vis := .pubCrate, name := "encode_at", selfParam := .ref none, params := encodeAtParams
      retTy := some unitResultTy
      body := .mk (s.members.flatMap (fun m =>
        emitEncodeVal (classifyType lib wrappers m.type) (.var "buf") (offAddExpr (.var "off") m.fieldShape.offset) (.var "ool")
          (.field (.var "self") (fieldIdent m.name)) false))
        (some (RustExpr.ok RustExpr.unit)) }
    let decStmts :=
      if s.members.isEmpty then guardZeroPad false (.var "bytes") (.var "off") 1
      else s.members.flatMap (fun m =>
        let varName := s!"f_{toSnakeCase m.name}"
        emitDecodeVal (classifyType lib wrappers m.type) (.var "bytes") (offAddExpr (.var "off") m.fieldShape.offset) (.var "ool") varName false ++
        guardZeroPad false (.var "bytes") (offAddExpr (.var "off") (m.fieldShape.offset + m.type.shape.inlineSize)) m.fieldShape.padding)
    let decTail :=
      if s.members.isEmpty then RustExpr.some_ (.pathOf (RustPath.plain "Self"))
      else RustExpr.some_ (.structLit (RustPath.plain "Self")
        (s.members.map (fun m => (fieldIdent m.name, some (.var s!"f_{toSnakeCase m.name}")))) none)
    let decodeFn : RustImplItem := .fn_ {
      attrs := [RustAttr.allow ["unused_variables"], RustAttr.inlineNever]
      vis := .pubCrate, name := "decode_at", params := decodeAtParams bytesTy
      retTy := some (RustTy.option RustTy.selfTy), body := .mk decStmts (some decTail) }
    viewDef ::
    emitPersistImplBlocks s.name rsName borrows distinctView hasRoot s.shape.inlineSize [encodeFn] [decodeFn] ++
    emitFreePersistFns s.name rsName borrows

private def sortTableMembers (ms : List IrTableMember) : List IrTableMember :=
  ms.mergeSort (fun a b => a.ordinal ≤ b.ordinal)

def emitPersistTableItems (lib : IrLibrary) (wrappers : List String) (cfg : PersistConfig)
    (tb : IrTable) : List RustItem :=
  let rsName := typeIdent tb.name
  let borrows := tableBorrows lib tb
  let hasRoot := cfg.codingTableRoots.contains tb.name
  if cfg.wireViewMode then
    if isEmittableTableWith true lib (computeCyclicDecls lib) wrappers tb then
      emitWireViewPersistDeclItems tb.name rsName borrows hasRoot 16
    else []
  else
    let distinctView := tableNeedsDistinctView lib tb
    let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
    let bytesTy := RustTy.byteSlice (if borrows then some "a" else none)
    let members := sortTableMembers tb.members
    let viewDef :=
      if !distinctView then mkViewAlias tb.name rsName borrows
      else .struct_ {
        doc := [s!"Decoded zero-copy view of persisted `{tb.name}`."], attrs := [RustAttr.derive ["Copy", "Clone", "Default"]], vis := .pub
        name := rsName ++ "View", generics := generics
        kind := .named (members.map (fun m => { vis := .pub, name := fieldIdent m.name, ty := RustTy.option (classifyType lib wrappers m.type).viewTy })) }
    let maxOrdStmts : List RustStmt :=
      letVar "max_ord" (intLit 0) true (some RustTy.usize) ::
      members.map (fun m => ifStmt (.method (.field (.var "self") (fieldIdent m.name)) "is_some")
        [.assign .assign (.var "max_ord") (intLit m.ordinal)])
    let fieldEncStmts : List RustStmt := members.map (fun m =>
      ifLetSomeStmt "v" (.unary .ref (.field (.var "self") (fieldIdent m.name)))
        (emitEncodeEnvelope (classifyType lib wrappers m.type) m.type.shape.inlineSize
          (.var "buf") (offAddExpr (.var "envs_start") ((m.ordinal - 1) * 8)) (.var "ool") (.var "v") true none))
    let encodeFn : RustImplItem := .fn_ {
      attrs := [RustAttr.allow ["unused_mut", "unused_variables"], RustAttr.inlineNever]
      vis := .pubCrate, name := "encode_at", selfParam := .ref none, params := encodeAtParams
      retTy := some unitResultTy
      body := .mk (maxOrdStmts ++ [
        retErrIfNot (callPath (codecEncPath "write_vec_header") [.var "buf", .var "off", .var "max_ord", .lit (.bool true)]) "BUFFER_TOO_SMALL",
        ifStmt (.binary .eq (.var "max_ord") (intLit 0)) [retStmt (RustExpr.ok RustExpr.unit)],
        letVar "envs_start" (.unary .deref (.var "ool")),
        letVar "envs_bytes" (.binary .mul (.var "max_ord") (.pathOf (wirePath "FIDL_ENVELOPE_SIZE"))),
        retErrIfNot (callPath (codecEncPath "zero_range") [.var "buf", .var "envs_start", .var "envs_bytes"]) "BUFFER_TOO_SMALL",
        .assign .assign (.unary .deref (.var "ool")) (.binary .add (.var "envs_start") (.var "envs_bytes"))
      ] ++ fieldEncStmts) (some (RustExpr.ok RustExpr.unit)) }
    let skipUnknown : RustBlock := .mk [
      .expr (.if_ (.method (.var "env") "is_out_of_line")
        (.mk [
          letVar "env_bytes" (.cast (.field (.var "env") "bytes_or_inline") RustTy.usize),
          guardFail false (.binary .or
            (.binary .lt (.var "env_bytes") (intLit 8))
            (.binary .ne (.binary .rem (.var "env_bytes") (intLit 8)) (intLit 0))),
          letVar "next_ool" (.try_ (.method (.unary .deref (.var "ool")) "checked_add" [.var "env_bytes"])),
          guardFail false (.binary .gt (.var "next_ool") (.method (.var "bytes") "len")),
          .assign .assign (.unary .deref (.var "ool")) (.var "next_ool")
        ] none)
        (some (.if_ (.unary .not (.method (.var "env") "is_inline"))
          (.mk [failRet false] none) none))) false ] none
    let dispatchExpr : RustExpr := members.foldr (fun m elseBr =>
      let decBody := emitDecodeEnvelope (classifyType lib wrappers m.type) m.type.shape.inlineSize
        (.var "bytes") (.var "env") (.var "env_off") (.var "ool") "v" false ++
        [.assign .assign (.var s!"f_{toSnakeCase m.name}") (RustExpr.some_ (.var "v"))]
      .if_ (.binary .eq (.var "ord") (intLit m.ordinal)) (.mk decBody none) (some elseBr)) (.block skipUnknown)
    let initVars : List RustStmt := members.map (fun m =>
      letVar s!"f_{toSnakeCase m.name}" RustExpr.none_ true (some (RustTy.option (classifyType lib wrappers m.type).viewTy)))
    let loopBody : RustBlock := .mk [
      letVar "env_off"
        (.binary .add (.var "envs_start") (.binary .mul (.binary .sub (.var "ord") (intLit 1)) (.pathOf (wirePath "FIDL_ENVELOPE_SIZE")))),
      letVar "env" (.try_ (callPath (codecViewPath "table_envelope") [.var "bytes", .var "env_off"])),
      guardFail false (.binary .ne (.field (.var "env") "num_handles") (intLit 0)),
      ifStmt (.unary .not (.method (.var "env") "is_zero")) [.expr dispatchExpr false],
      .assign .addAssign (.var "ord") (intLit 1) ] none
    let decodeFn : RustImplItem := .fn_ {
      attrs := [RustAttr.allow ["unused_variables"], RustAttr.inlineNever]
      vis := .pubCrate, name := "decode_at", params := decodeAtParams bytesTy, retTy := some (RustTy.option RustTy.selfTy)
      body := .mk ([
        letVar "envs_start" (.unary .deref (.var "ool")),
        letVar "hdr" (.try_ (callPath (codecViewPath "vec_view")
          [.var "bytes", .var "off", .var "ool", .pathOf (wirePath "FIDL_ENVELOPE_SIZE"), maxBoundExpr none])),
        letVar "max_ord" (.method (.var "hdr") "len")
      ] ++ initVars ++ [
        letVar "ord" (intLit 1) true (some RustTy.usize),
        .while_ (.binary .le (.var "ord") (.var "max_ord")) loopBody
      ]) (some (RustExpr.some_ (.structLit (RustPath.plain "Self")
        (members.map (fun m => (fieldIdent m.name, some (.var s!"f_{toSnakeCase m.name}")))) none))) }
    viewDef ::
    emitPersistImplBlocks tb.name rsName borrows distinctView hasRoot 16 [encodeFn] [decodeFn] ++
    emitFreePersistFns tb.name rsName borrows

/-- Partition large union members into jump-table-free chunks (`<= maxDirect` scalar arms,
    `<= 2` vector arms, isolating `vector<string>` into its own 1-arm chunk). -/
def persistUnionChunks (maxDirect : Nat) (members : List IrUnionMember) : List (List IrUnionMember) :=
  let isVec : IrUnionMember → Bool := fun m => match m.type with | .vector _ _ _ _ => true | _ => false
  let isStrVec : IrUnionMember → Bool := fun m => match m.type with | .vector (.string _ _ _) _ _ _ => true | _ => false
  if members.length ≤ maxDirect then []
  else if !members.any isVec then chunksOf (max 1 maxDirect) members
  else
    let (acc, cur) := members.foldl (fun (acc, cur) m =>
      if isStrVec m then ((if cur.isEmpty then acc else acc ++ [cur]) ++ [[m]], [])
      else if cur.length ≥ 2 then (acc ++ [cur], [m])
      else (acc, cur ++ [m])) ([], [])
    if cur.isEmpty then acc else acc ++ [cur]

def emitPersistUnionItems (lib : IrLibrary) (wrappers : List String) (cfg : PersistConfig)
    (u : IrUnion) : List RustItem :=
  let rsName := typeIdent u.name
  let borrows := unionBorrows lib u
  let hasRoot := cfg.codingTableRoots.contains u.name
  if cfg.wireViewMode then
    if isEmittableUnionWith true lib (computeCyclicDecls lib) wrappers u then
      emitWireViewPersistDeclItems u.name rsName borrows hasRoot u.shape.inlineSize
    else []
  else
    let distinctView := unionNeedsDistinctView lib u
    let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
    let bytesTy := RustTy.byteSlice (if borrows then some "a" else none)
    let unknownName :=
      if u.members.any (fun m => variantIdent m.name == "Unknown") then "UnknownOrdinal" else "Unknown"
    let unknownVariants : List RustVariant :=
      if !u.strict then
        [{ doc := ["Unknown flexible union ordinal (skipped during decoding)."]
           name := unknownName
           kind := .named [{ vis := .priv, name := "ordinal", ty := RustTy.u64 }] }]
      else []
    let viewDef :=
      if !distinctView then mkViewAlias u.name rsName borrows
      else .enum_ {
        doc := [s!"Decoded zero-copy view of persisted `{u.name}`."], attrs := [RustAttr.derive ["Copy", "Clone"]], vis := .pub
        name := rsName ++ "View", generics := generics
        variants := u.members.map (fun m => { name := variantIdent m.name, kind := .tuple [(classifyType lib wrappers m.type).viewTy] }) ++ unknownVariants }
    let chunks := persistUnionChunks cfg.maxDirectUnionArms u.members
    let mkEncArm (retOk : RustExpr) (m : IrUnionMember) : RustMatchArm :=
      let stmts := emitEncodeEnvelope (classifyType lib wrappers m.type) m.type.shape.inlineSize
        (.var "buf") (.var "off") (.var "ool") (.var "v") true (some m.ordinal)
      .mk (.tupleStruct (RustPath.plainAssoc "Self" [variantIdent m.name]) [.ident "v" false]) none (.block (.mk stmts (some retOk)))
    let unknownEncArms : List RustMatchArm :=
      if !u.strict then
        [.mk (.structPat (RustPath.plainAssoc "Self" [unknownName]) [] true)
          none (statusErr "NOT_SUPPORTED")]
      else []
    let encodeItems : List RustImplItem :=
      if chunks.isEmpty then
        [ .fn_ { attrs := [RustAttr.allow ["unused_variables"], RustAttr.inlineNever], vis := .pubCrate
                 name := "encode_at", selfParam := .ref none, params := encodeAtParams
                 retTy := some unitResultTy
                 body := .mk [] (some (.match_ (.var "self")
                   (u.members.map (mkEncArm (RustExpr.ok RustExpr.unit)) ++ unknownEncArms))) } ]
      else
        (chunks.zip (List.range chunks.length)).map (fun (ms, idx) =>
          .fn_ { attrs := [RustAttr.allow ["unused_variables"], RustAttr.inlineNever], vis := .priv
                 name := s!"encode_chunk_{idx}", selfParam := .ref none, params := encodeAtParams
                 retTy := some (RustTy.result RustTy.bool statusTy)
                 body := .mk [] (some (.match_ (.var "self")
                   (ms.map (mkEncArm (RustExpr.ok (.lit (.bool true)))) ++ [.mk .wild none (RustExpr.ok (.lit (.bool false)))]))) }) ++
        [ .fn_ { attrs := [RustAttr.inlineNever], vis := .pubCrate, name := "encode_at", selfParam := .ref none
                 params := encodeAtParams, retTy := some unitResultTy
                 body := .mk ((List.range chunks.length).map (fun idx =>
                   ifStmt (.try_ (.method (.var "self") s!"encode_chunk_{idx}" [.var "buf", .var "off", .var "ool"]))
                     [retStmt (RustExpr.ok RustExpr.unit)]))
                   (some (statusErr (if !u.strict then "NOT_SUPPORTED" else "INVALID_ARGS"))) } ]
    let tagPrelude : List RustStmt :=
      [ letVar "tag" (.try_ (callPath (codecViewPath "union_tag") [.var "bytes", .var "off"])),
        guardFail false (.binary .or (.method (.var "tag") "is_absent")
          (.binary .eq (.field (.var "tag") "ordinal") (intLit 0 (some "u64")))) ]
    let skipUnknownStmts : List RustStmt :=
      if u.strict then []
      else
        [ letVar "env" (.field (.var "tag") "envelope"),
          guardFail false (.binary .or (.method (.var "env") "is_zero")
            (.binary .ne (.field (.var "env") "num_handles") (intLit 0))),
          .expr (.if_ (.method (.var "env") "is_out_of_line")
            (.mk [
              letVar "env_bytes" (.cast (.field (.var "env") "bytes_or_inline") RustTy.usize),
              guardFail false (.binary .ne (.binary .rem (.var "env_bytes") (intLit 8)) (intLit 0)),
              letVar "next_ool" (.try_ (.method (.unary .deref (.var "ool")) "checked_add" [.var "env_bytes"])),
              guardFail false (.binary .gt (.var "next_ool") (.method (.var "bytes") "len")),
              .assign .assign (.unary .deref (.var "ool")) (.var "next_ool")
            ] none)
            (some (.if_ (.unary .not (.method (.var "env") "is_inline"))
              (.mk [failRet false] none) none))) false ]
    let unknownDecodeTail : RustExpr :=
      if u.strict then RustExpr.none_
      else RustExpr.some_ (.structLit (RustPath.plainAssoc "Self" [unknownName])
        [("ordinal", some (.field (.var "tag") "ordinal"))] none)
    let decodeItems : List RustImplItem :=
      if chunks.isEmpty then
        let arms := u.members.map (fun m =>
          ifStmt (.binary .eq (.field (.var "tag") "ordinal") (intLit m.ordinal (some "u64")))
            (emitDecodeEnvelope (classifyType lib wrappers m.type) m.type.shape.inlineSize
              (.var "bytes") (.field (.var "tag") "envelope") (offAddExpr (.var "off") 8) (.var "ool") "v" false ++
             [retStmt (RustExpr.some_ (callAssoc "Self" (variantIdent m.name) [.var "v"]))]))
        [ .fn_ { attrs := [RustAttr.allow ["unused_variables"], RustAttr.inlineNever], vis := .pubCrate
                 name := "decode_at", params := decodeAtParams bytesTy, retTy := some (RustTy.option RustTy.selfTy)
                 body := .mk (tagPrelude ++ arms ++ skipUnknownStmts) (some unknownDecodeTail) } ]
      else
        let chunkParams : List RustParam :=
          [ { name := "bytes", ty := bytesTy }, { name := "tag", ty := RustTy.named (codecViewPath "UnionTag") },
            { name := "off", ty := RustTy.usize }, { name := "ool", ty := .ref none true RustTy.usize },
            { name := "out", ty := .ref none true (RustTy.option RustTy.selfTy) } ]
        (chunks.zip (List.range chunks.length)).map (fun (ms, idx) =>
          let arms := ms.map (fun m =>
            ifStmt (.binary .eq (.field (.var "tag") "ordinal") (intLit m.ordinal (some "u64")))
              (emitDecodeEnvelope (classifyType lib wrappers m.type) m.type.shape.inlineSize
                (.var "bytes") (.field (.var "tag") "envelope") (offAddExpr (.var "off") 8) (.var "ool") "v" true ++
               [ .assign .assign (.unary .deref (.var "out")) (RustExpr.some_ (callAssoc "Self" (variantIdent m.name) [.var "v"])),
                 retStmt (RustExpr.ok (.lit (.bool true))) ]))
          .fn_ { attrs := [RustAttr.allow ["unused_variables"], RustAttr.inlineNever], vis := .priv
                 name := s!"decode_chunk_{idx}", params := chunkParams, retTy := some (RustTy.result RustTy.bool .unit)
                 body := .mk arms (some (RustExpr.ok (.lit (.bool false)))) }) ++
        [ .fn_ { attrs := [RustAttr.inlineNever], vis := .pubCrate, name := "decode_at"
                 params := decodeAtParams bytesTy, retTy := some (RustTy.option RustTy.selfTy)
                 body := .mk (tagPrelude ++ [
                   letVar "out" RustExpr.none_ true (some (RustTy.option RustTy.selfTy))
                 ] ++ (List.range chunks.length).map (fun idx =>
                   ifStmt (.try_ (.method (callAssoc "Self" s!"decode_chunk_{idx}"
                     [.var "bytes", .var "tag", .var "off", .var "ool", .unary .refMut (.var "out")]) "ok"))
                     [retStmt (.var "out")]) ++ skipUnknownStmts) (some unknownDecodeTail) } ]
    viewDef ::
    emitPersistImplBlocks u.name rsName borrows distinctView hasRoot u.shape.inlineSize encodeItems decodeItems ++
    emitFreePersistFns u.name rsName borrows

/-! ## 6. Header Wrappers & Optional `sliceOwned` Vector Decode Glue -/

def emitHeaderWrapperItems (crateName : String) : List RustItem :=
  let writeFn := if crateName.isEmpty then "write_persist_header_v2" else cratePrefixSym crateName "write_persist_header"
  let valFn := if crateName.isEmpty then "validate_persist_header_v2" else cratePrefixSym crateName "validate_persist_header"
  [ .const_ { doc := ["Canonical 64-bit little-endian RFC-0120 FIDL v2 magic header word (`0x0000_0000_0002_0100`)."]
              vis := .pub, name := "PERSIST_MAGIC_HEADER_V2", ty := RustTy.u64
              value := .pathOf (persistPath "FIDL_PERSIST_HEADER_V2") },
    .fn_ { doc := ["Write the canonical 8-byte RFC-0120 FIDL v2 persistence header into 8-byte-aligned `buf`."]
           attrs := [RustAttr.curryVerified], vis := .pub, name := writeFn
           params := [{ name := "buf", ty := mutByteSliceTy }]
           retTy := some (RustTy.result RustTy.usize statusTy)
           body := .mk [] (some (callPath (persistPath "write_persist_header") [.var "buf"])) },
    .fn_ { doc := ["Validate the 8-byte RFC-0120 FIDL v2 persistence header at 8-byte-aligned `buf`."]
           attrs := [RustAttr.curryVerified], vis := .pub, name := valFn
           params := [{ name := "buf", ty := RustTy.byteSlice }]
           retTy := some RustTy.bool
           body := .mk [] (some (callPath (persistPath "validate_persist_header") [.var "buf"])) } ]

def emitBoolVecDecodeHelper : RustItem :=
  .fn_ {
    doc := ["Validate canonical `0`/`1` elements of a persisted `vector<bool>` and return a `BoolVec`."]
    attrs := [RustAttr.inlineNever], vis := .priv, name := "decode_bool_vec", generics := [.lifetime "a"]
    params := decodeAtParams (RustTy.byteSlice (some "a")) ++ [{ name := "max_len", ty := RustTy.usize }]
    retTy := some (RustTy.option (RustTy.named (vecViewsPath "BoolVec") [.lifetime "a"]))
    body := .mk [
      letVar "raw" (.try_ (callPath (codecViewPath "vec_bytes_present")
        [.var "bytes", .var "off", .var "ool", intLit 1, .var "max_len"])),
      letVar "i" (intLit 0) true (some RustTy.usize),
      .while_ (.binary .lt (.var "i") (.method (.var "raw") "len")) (.mk [
        tryStmt (callPath (codecViewPath "bool_at") [.var "raw", .var "i"]),
        .assign .addAssign (.var "i") (intLit 1) ] none)
    ] (some (RustExpr.some_ (callPath (vecViewsPath "BoolVec" ["from_wire"]) [.var "raw"]))) }

def emitStrVecDecodeHelper (optional : Bool) : RustItem :=
  let retView := if optional then "OptStringVec" else "StringVec"
  let hdrOff := .binary .add (.var "hdrs_start") (.binary .mul (.var "i") (.pathOf (wirePath "FIDL_VECTOR_HEADER_SIZE")))
  let takeStr := tryStmt (callPath (codecViewPath "take_str_present") [.var "bytes", hdrOff, .var "ool", .var "elem_max"])
  let elemStep := if optional then [ifStmt (.try_ (callPath (codecViewPath "vec_presence_at") [.var "bytes", hdrOff])) [takeStr]] else [takeStr]
  .fn_ {
    doc := [s!"Validate and construct a `{retView}` view over a persisted string vector."]
    attrs := [RustAttr.inlineNever], vis := .priv, name := if optional then "decode_opt_str_vec" else "decode_str_vec"
    generics := [.lifetime "a"]
    params := decodeAtParams (RustTy.byteSlice (some "a")) ++
      [{ name := "elem_max", ty := RustTy.usize }, { name := "max_len", ty := RustTy.usize }]
    retTy := some (RustTy.option (RustTy.named (vecViewsPath retView) [.lifetime "a"]))
    body := .mk [
      letVar "hdrs_start" (.unary .deref (.var "ool")),
      letVar "hdrs" (.try_ (callPath (codecViewPath "vec_view")
        [.var "bytes", .var "off", .var "ool", .pathOf (wirePath "FIDL_VECTOR_HEADER_SIZE"), .var "max_len"])),
      letVar "elem_ool_start" (.unary .deref (.var "ool")),
      letVar "count" (.method (.var "hdrs") "len"),
      letVar "i" (intLit 0) true (some RustTy.usize),
      .while_ (.binary .lt (.var "i") (.var "count")) (.mk (elemStep ++ [.assign .addAssign (.var "i") (intLit 1)]) none)
    ] (some (RustExpr.some_ (callPath (vecViewsPath retView ["from_wire"])
      [.var "bytes", .var "hdrs_start", .var "elem_ool_start", .var "count"]))) }

/-! ## 7. Public Facet Entry Points -/

/-- Emit all structured `RustItem`s for the RFC-0120 persistence facet of `lib`.
    In `wireViewMode`, only declarations with a compiled coding-table root
    (`cfg.codingTableRoots.contains declName`) emit persistence items, ensuring `persist_into`,
    `validate_persisted`, and `decode_persisted` never diverge on types skipped by
    coding-table limits. -/
def emitPersistItems (lib : IrLibrary) (cfg : PersistConfig := {}) : List RustItem :=
  let wrappers := payloadWrapperNames lib
  let cyclicDecls := if cfg.wireViewMode then computeCyclicDecls lib else []
  let rootOk (n : String) : Bool :=
    !cfg.wireViewMode || cfg.codingTableRoots.contains n
  let structs := dedupBy (fun s => typeIdent s.name)
    (lib.structs.filter (fun s => isEmittableStructWith cfg.wireViewMode lib cyclicDecls wrappers s && rootOk s.name))
  let tables := dedupBy (fun tb => typeIdent tb.name)
    (lib.tables.filter (fun tb => isEmittableTableWith cfg.wireViewMode lib cyclicDecls wrappers tb && rootOk tb.name))
  let unions := dedupBy (fun u => typeIdent u.name)
    (lib.unions.filter (fun u => isEmittableUnionWith cfg.wireViewMode lib cyclicDecls wrappers u && rootOk u.name))
  let helperNeed : DecodeHelperNeed :=
    if cfg.wireViewMode then {}
    else
      let sNeed := structs.foldl (fun acc s => s.members.foldl (fun a m => a.merge (scanDecodeHelperNeed lib wrappers irAnalysisFuel m.type)) acc) {}
      let tNeed := tables.foldl (fun acc tb => tb.members.foldl (fun a m => a.merge (scanDecodeHelperNeed lib wrappers irAnalysisFuel m.type)) acc) sNeed
      unions.foldl (fun acc u => u.members.foldl (fun a m => a.merge (scanDecodeHelperNeed lib wrappers irAnalysisFuel m.type)) acc) tNeed
  (if cfg.emitHeaderWrappers then emitHeaderWrapperItems cfg.crateName else []) ++
  (if helperNeed.usesBoolVec then [emitBoolVecDecodeHelper] else []) ++
  (if helperNeed.usesStrVec then [emitStrVecDecodeHelper false] else []) ++
  (if helperNeed.usesOptStrVec then [emitStrVecDecodeHelper true] else []) ++
  structs.flatMap (emitPersistStructItems lib wrappers cfg) ++
  tables.flatMap (emitPersistTableItems lib wrappers cfg) ++
  unions.flatMap (emitPersistUnionItems lib wrappers cfg)

/-- Build a `RustModule` for the RFC-0120 persistence facet of `lib`. -/
def emitPersistModule (lib : IrLibrary) (cfg : PersistConfig := {}) : RustModule :=
  let explicitUses : List RustUse :=
    if !cfg.standaloneModule then []
    else
      [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
        { vis := .pub, modulePath := ["vx_fidl_persist"]
          items := [{ name := "FIDL_PERSIST_HEADER_SIZE" }, { name := "FIDL_PERSIST_HEADER_V2" }] },
        { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] } ]
  { doc :=
      if cfg.standaloneModule then
        [ s!"`#![no_std]` RFC-0120 FIDL v2 persistence facet for library `{lib.name}`.", "",
          "GENERATED by `//tools/fidl/fidlgen_curry` (Rust AST Persist facet). DO NOT EDIT." ]
      else
        [ s!"RFC-0120 FIDL v2 persistence facet for library `{lib.name}`.",
          "GENERATED by `//tools/fidl/fidlgen_curry` (Rust AST Persist facet). DO NOT EDIT." ]
    innerAttrs := standaloneInnerAttrs cfg.standaloneModule
    explicitUses := explicitUses
    items := emitPersistItems lib cfg }

/-- Render the RFC-0120 persistence facet of `lib` into idiomatic Rust source. -/
def renderPersistCrate (lib : IrLibrary) (cfg : PersistConfig := {}) : String :=
  renderModule (emitPersistModule lib cfg) cfg.lineWidth

/-! ## 8. Pure-Kernel Emitter Properties -/

def isPersistMagicHeaderConst : RustItem → Bool
  | .const_ c =>
    c.vis == .pub && c.name == "PERSIST_MAGIC_HEADER_V2" &&
    (match c.ty with | .prim "u64" => true | _ => false) &&
    (match c.value with
     | .path p [] => p == persistPath "FIDL_PERSIST_HEADER_V2"
     | _ => false)
  | _ => false

theorem emitPersistModule_standalone_attrs (lib : IrLibrary) (cfg : PersistConfig) :
    (emitPersistModule lib { cfg with standaloneModule := true }).innerAttrs =
      [RustAttr.noStd, RustAttr.innerAttr "forbid(unsafe_code)",
       RustAttr.allowInner ["unused_crate_dependencies"]] := rfl

theorem emitPersistModule_embedded_no_inner_attrs (lib : IrLibrary) (cfg : PersistConfig) :
    (emitPersistModule lib { cfg with standaloneModule := false }).innerAttrs = [] := rfl

theorem persistUnionChunks_small (maxDirect : Nat) (ms : List IrUnionMember)
    (h : ms.length ≤ maxDirect) :
    persistUnionChunks maxDirect ms = [] := by
  unfold persistUnionChunks; simp [h]

theorem isEmittableStruct_rejects_resource (lib : IrLibrary) (wrappers : List String)
    (s : IrStruct) (h : s.resource = true) :
    isEmittableStruct lib wrappers s = false := by
  simp [isEmittableStruct, isEmittableStructWith, h]

theorem isEmittableTable_rejects_resource (lib : IrLibrary) (wrappers : List String)
    (tb : IrTable) (h : tb.resource = true) :
    isEmittableTable lib wrappers tb = false := by
  simp [isEmittableTable, isEmittableTableWith, h]

theorem isEmittableUnion_rejects_resource (lib : IrLibrary) (wrappers : List String)
    (u : IrUnion) (h : u.resource = true) :
    isEmittableUnion lib wrappers u = false := by
  simp [isEmittableUnion, isEmittableUnionWith, h]

theorem isEmittableUnion_rejects_result (lib : IrLibrary) (wrappers : List String)
    (u : IrUnion) (h : u.isResult = true) :
    isEmittableUnion lib wrappers u = false := by
  simp [isEmittableUnion, isEmittableUnionWith, IrAnalysis.isEmittableUnion, h]

theorem classifyType_unknown_enum_subtype_unsupported (lib : IrLibrary) (wrappers : List String)
    (n : String) (sh : IrTypeShapeV2) (en : IrEnum)
    (hlookup : lib.lookup n = some (.enum en))
    (hsub : primOfSubtype? en.subtype = none) :
    classifyType lib wrappers (.identifier n false sh) = .unsupported := by
  simp [classifyType, hlookup, hsub]

theorem classifyType_unknown_bits_subtype_unsupported (lib : IrLibrary) (wrappers : List String)
    (n : String) (sh : IrTypeShapeV2) (b : IrBits)
    (hlookup : lib.lookup n = some (.bits b))
    (hsub : primOfSubtype? b.subtype = none) :
    classifyType lib wrappers (.identifier n false sh) = .unsupported := by
  simp [classifyType, hlookup, hsub]

theorem emitHeaderWrapperItems_emits_magic_const (crateName : String) :
    (emitHeaderWrapperItems crateName).any isPersistMagicHeaderConst = true := by
  simp [emitHeaderWrapperItems, isPersistMagicHeaderConst, persistPath, RustExpr.pathOf, RustTy.u64]
  decide

theorem emitPersistItems_has_magic_const_when_enabled (lib : IrLibrary) (cfg : PersistConfig)
    (h : cfg.emitHeaderWrappers = true) :
    (emitPersistItems lib cfg).any isPersistMagicHeaderConst = true := by
  unfold emitPersistItems
  simp [h, List.any_append, emitHeaderWrapperItems_emits_magic_const]

private theorem filter_const_false {α : Type} (xs : List α) :
    xs.filter (fun _ => false) = [] := by
  induction xs with
  | nil => rfl
  | cons _ _ ih => exact ih

theorem emitPersistItems_wireViewMode_empty_roots (lib : IrLibrary) (cfg : PersistConfig)
    (hwv : cfg.wireViewMode = true) (hroots : cfg.codingTableRoots = [])
    (hhdr : cfg.emitHeaderWrappers = false) :
    emitPersistItems lib cfg = [] := by
  unfold emitPersistItems
  simp only [hwv, hroots, hhdr, Bool.not_true, List.contains_nil, Bool.false_or, Bool.and_false,
    filter_const_false]
  rfl

theorem emitHeaderWrapperItems_no_unsafe (crateName : String) :
    itemsHasUnsafe (emitHeaderWrapperItems crateName) = false := by
  simp [emitHeaderWrapperItems, itemsHasUnsafe, itemHasUnsafe, fnHasUnsafe, blockHasUnsafe,
        stmtsHasUnsafe, optExprHasUnsafe, exprHasUnsafe, exprsHasUnsafe, callPath, RustExpr.pathOf]

theorem emitBoolVecDecodeHelper_no_unsafe :
    itemHasUnsafe emitBoolVecDecodeHelper = false := by
  decide

theorem emitStrVecDecodeHelper_no_unsafe (opt : Bool) :
    itemHasUnsafe (emitStrVecDecodeHelper opt) = false := by
  cases opt <;> decide

theorem emitValidatePersistedMethod_no_unsafe (declName viewName : String) (hasRoot : Bool) :
    implItemHasUnsafe (emitValidatePersistedMethod declName viewName hasRoot) = false := by
  cases hasRoot <;>
    simp [emitValidatePersistedMethod, implItemHasUnsafe, fnHasUnsafe, blockHasUnsafe,
          stmtsHasUnsafe, stmtHasUnsafe, optExprHasUnsafe, exprHasUnsafe, exprsHasUnsafe,
          armsHasUnsafe, ifStmt, retStmt, callPath, callAssoc, emptyRefSlice,
          RustExpr.pathOf, RustExpr.method]

end FidlgenCurry.Codegen.Rust.Facets.Persist
