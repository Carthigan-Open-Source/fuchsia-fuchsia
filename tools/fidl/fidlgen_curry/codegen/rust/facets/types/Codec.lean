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
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Classify

/-!
# Structured Rust AST Facet: Wire Codecs (`Codec`)

Architecture-neutral, 100% `#![no_std]` `#![forbid(unsafe_code)]` AST emitters for
inherent `encode_at` / `decode_at` (and read-only `skip_at` when needed) on user-defined
FIDL `struct`, `table`, and `union` types in `wireView` mode, matching the exact method
contracts called by sibling `Server`, `AsyncClient`, and `SyncClient` facets.
-/

open FidlgenCurry.Ir
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis
open Sdk.Vx.Tcb.Fidl.Schema

namespace FidlgenCurry.Codegen.Rust.Facets.Types

/-! ## 1. Shared Codec Helper Combinators -/

def codecFnAttrs : List RustAttr :=
  [RustAttr.allow ["dead_code", "unused_variables", "unused_mut"], RustAttr.inlineNever]

def mkCodecFn (vis : RustVis) (name : String) (params : List RustParam) (retTy : RustTy)
    (body : RustBlock) (selfParam : RustSelfParam := .none)
    (attrs : List RustAttr := codecFnAttrs) : RustImplItem :=
  .fn_ { attrs := attrs, vis := vis, name := name, selfParam := selfParam,
         params := params, retTy := some retTy, body := body }

def codecEncodeParams (hasHandles : Bool) : List RustParam :=
  [ { name := "buf", ty := mutByteSliceTy },
    { name := "off", ty := RustTy.usize },
    { name := "ool", ty := .ref none true RustTy.usize } ] ++
  (if hasHandles then
    [ { name := "handles", ty := mutHandleSliceTy },
      { name := "hcount", ty := .ref none true RustTy.usize } ]
   else [])

private def emitPrimReadExpr (curVar subtype : String) (offExpr : RustExpr) : RustExpr :=
  let p := primOfSubtype subtype
  let fnName := primViewFnName p
  if primHasCursorMethod p then .try_ (.method (.var curVar) fnName [offExpr])
  else .try_ (callPath (codecViewPath fnName) [.method (.var curVar) "msg", offExpr])

/-- Safely run `stepStmts` with `(cur.msg(), mut cur.ool())` on `cur : &mut DecodeCursor<'_>`,
    taking the remaining handle slice in place via `take_handle_slice` and repacking `*cur`
    afterwards (zero `unsafe`, zero placeholder `DecodeCursor` / `core::mem::replace` stack temporaries). -/
def emitCurOolStep (curVar : String) (stepStmts : List RustStmt) : List RustStmt :=
  [ letVar "__ct_ool" (.method (.var curVar) "ool") true,
    letVar "__ct_msg" (.method (.var curVar) "msg") ] ++
  stepStmts ++
  [ letVar "__ct_rem" (.method (.var curVar) "handles_remaining"),
    letVar "__ct_handles" (.try_ (.method (.var curVar) "take_handle_slice" [.var "__ct_rem"])),
    .assign .assign (.unary .deref (.var curVar))
      (.try_ (callPath (codecViewPath "DecodeCursor" ["new"])
        [.var "__ct_msg", .var "__ct_handles", .var "__ct_ool"])) ]

/-- Advance `__ct_ool` by `alSz` bytes inside `emitCurOolStep`, binding `offVar`. -/
def emitBoxClaimStep (offVar : String) (alSz : Nat) : List RustStmt :=
  [ letVar offVar (.var "__ct_ool"),
    letVar "__ct_nool" (.try_ (.method (.var offVar) "checked_add" [intLit alSz])),
    retNoneIf (.binary .gt (.var "__ct_nool") (.method (.var "__ct_msg") "len")),
    .assign .assign (.var "__ct_ool") (.var "__ct_nool") ]

/-- Allocate and zero an `alSz`-byte boxed struct OOL body and write `FIDL_ALLOC_PRESENT`. -/
def emitBoxEncodeStmts (alSz : Nat) (offExpr : RustExpr) (valVar : String)
    (hArgs : List RustExpr) : List RustStmt :=
  [ letVar "__ct_boff" (.unary .deref (.var "ool")),
    retErrIf (.binary .or (.binary .gt (.var "__ct_boff") (.method (.var "buf") "len"))
      (.binary .gt (intLit alSz) (.binary .sub (.method (.var "buf") "len") (.var "__ct_boff"))))
      "BUFFER_TOO_SMALL",
    retErrIfNot (callPath (codecEncPath "zero_range") [.var "buf", .var "__ct_boff", intLit alSz])
      "BUFFER_TOO_SMALL",
    retErrIfNot (callPath (codecEncPath "write_u64")
      [.var "buf", offExpr, .pathOf (wirePath "FIDL_ALLOC_PRESENT")]) "BUFFER_TOO_SMALL",
    .assign .assign (.unary .deref (.var "ool")) (.binary .add (.var "__ct_boff") (intLit alSz)),
    tryStmt (.method (.var valVar) "encode_at" ([.var "buf", .var "__ct_boff", .var "ool"] ++ hArgs)) ]

/-- Check whether an `IrType` can be wire-encoded in `wireView` mode (false for opaque
    `EncodedView` fallbacks such as cyclic types, `> 16` non-u8 arrays, or unloaded decls). -/
def isEncodableFieldType (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) : Nat → IrType → Bool
  | 0, _ => false
  | fuel + 1, t =>
    let fi := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel t
    if fi.rustTy == encodedViewTy then false
    else match t with
    | .array (.primitive "uint8" _) _ _ => true
    | .array elem n _ => n <= 16 && isEncodableFieldType lib cyclicDecls wrappers summaries cfg fuel elem
    | _ => true

/-! ## 2. Safe Field Decoding (`DecodeCursor`) -/

/-- Check whether an `IrType` falls back to an opaque `EncodedView<'a>` that carries handles.
    Decoding such fields without typed per-handle attenuation would bypass RFC-0028 rights checks,
    so decoders fail closed (`None`) instead of returning an unattenuated `EncodedView`. -/
private def isOpaqueHandleBearingField (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (t : IrType) : Bool :=
  let fi := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel t
  fi.rustTy == encodedViewTy && (fi.hasHandles || t.shape.maxHandles > 0 || irTypeHasHandles lib typeFuel t)

private def opaqueHandleRejectComment : String :=
  "opaque handle-bearing field rejected: handles cannot be attenuated without typed decoding"

private def emitOpaqueEncodedView (curVar : String) (offExpr : RustExpr) (hasHandles : Bool)
    (envOff? : Option RustExpr) (varName : String) : List RustStmt :=
  if hasHandles then
    [ .comment opaqueHandleRejectComment, retNone ]
  else
    let mkView :=
      letVar varName (callPath (codecViewPath "EncodedView" ["new"])
        [.method (.var curVar) "msg", emptyRefSlice, offExpr])
    match envOff? with
    | some eOff =>
      [ retNoneIfNot (.method (.var curVar) "advance_env_ool" [offExpr, eOff]),
        mkView ]
    | none => [mkView]

private def emitHandleDecodeStmts (curVar : String) (hk : RustHandleKind) (objType rights : Nat)
    (nullable : Bool) (offExpr : RustExpr) (varName : String) : List RustStmt :=
  let takeArgs : List RustExpr := [offExpr, zxObjTypeExpr objType, zxRightsExpr rights]
  match hk, nullable with
  | .generic, false =>
    [ letVar "__ct_rh" (.try_ (.try_ (.method (.var curVar) "take_handle_checked" takeArgs))),
      letVar varName (.try_ (.method (callPath (zxPath "Handle" ["try_from"]) [.var "__ct_rh"]) "ok")) ]
  | .generic, true =>
    [ letVar "__ct_oh" (.try_ (.method (.var curVar) "take_handle_checked" takeArgs)),
      letVar varName (.method (.var "__ct_oh") "unwrap_or"
        [callPath (zxPath "NullableHandle" ["invalid"])]) ]
  | _, false =>
    [ letVar "__ct_rh" (.try_ (.try_ (.method (.var curVar) "take_handle_checked" takeArgs))),
      letVar varName (hk.fromNullableTypedExpr (.var "__ct_rh")) false (some (hk.rustTy false)) ]
  | _, true =>
    [ letVar "__ct_oh" (.try_ (.method (.var curVar) "take_handle_checked" takeArgs)),
      letVar varName (matchSomeExpr (.var "__ct_oh") "__ct_h" (hk.fromNullableTypedExpr (.var "__ct_h")))
        false (some (hk.rustTy true)) ]

private def emitScalarVecDecodeStmts (curVar : String) (elemTy : RustTy) (elemSz : Nat)
    (maxLen : Option Nat) (nullable : Bool) (offExpr : RustExpr) (varName : String) : List RustStmt :=
  let outTy := wrapOptTy nullable (RustTy.named (vecViewsPath "ScalarVec") [.lifetime "a", .ty elemTy])
  let args := [.var "__ct_msg", offExpr, .unary .refMut (.var "__ct_ool"), intLit elemSz, maxBoundExpr maxLen]
  let mkSv (v : RustExpr) := .try_ (callPath (vecViewsPath "ScalarVec" ["from_vec_view"]) [v])
  let step := if nullable then
      [ letVar "__ct_ov" (.try_ (callPath (codecViewPath "opt_vec_view") args)),
        letVar "__ct_sv" (matchSomeExpr (.var "__ct_ov") "__ct_v" (mkSv (.var "__ct_v"))) false (some outTy) ]
    else
      [ letVar "__ct_v" (.try_ (callPath (codecViewPath "vec_view") args)),
        letVar "__ct_sv" (mkSv (.var "__ct_v")) false (some outTy) ]
  emitCurOolStep curVar step ++ [letVar varName (.var "__ct_sv")]

private def emitStringVecDecodeStmts (curVar : String) (elemMax : Option Nat) (elemNullable : Bool)
    (maxLen : Option Nat) (nullable : Bool) (offExpr : RustExpr) (varName : String) : List RustStmt :=
  let vn := if elemNullable then "OptStringVec" else "StringVec"
  let shStmt := letVar "__ct_sh"
    (.try_ (.method (.var "__ct_hdrs") "checked_add"
      [.try_ (.method (.var "__ct_vi") "checked_mul" [intLit 16])]))
  let takeStmt := .let_ .wild none (.try_ (callPath (codecViewPath "take_str_present")
    [.var "__ct_msg", .var "__ct_sh", .unary .refMut (.var "__ct_ool"), maxBoundExpr elemMax]))
  let elemStep : List RustStmt :=
    if elemNullable then
      [ifStmt (.try_ (callPath (codecViewPath "vec_presence_at") [.var "__ct_msg", .var "__ct_sh"])) [takeStmt]]
    else [takeStmt]
  let walkBody : List RustStmt := [shStmt] ++ elemStep ++ [.assign .addAssign (.var "__ct_vi") (intLit 1)]
  let decodePresent : List RustStmt :=
    [ letVar "__ct_hdrs" (.var "__ct_ool"),
      letVar "__ct_v" (.try_ (callPath (codecViewPath "vec_view")
        [.var "__ct_msg", offExpr, .unary .refMut (.var "__ct_ool"), intLit 16, maxBoundExpr maxLen])),
      letVar "__ct_cnt" (.method (.var "__ct_v") "len"),
      letVar "__ct_sub" (.var "__ct_ool"),
      letVar "__ct_vi" (intLit 0) true (some RustTy.usize),
      .while_ (.binary .lt (.var "__ct_vi") (.var "__ct_cnt")) (.mk walkBody none) ]
  let ctor := callPath (vecViewsPath vn ["from_wire"])
    [.var "__ct_msg", .var "__ct_hdrs", .var "__ct_sub", .var "__ct_cnt"]
  let step := if nullable then
      [ letVar "__ct_sv"
          (.if_ (.unary .not (.try_ (callPath (codecViewPath "vec_presence_at") [.var "__ct_msg", offExpr])))
            (.mk [] (some RustExpr.none_))
            (some (.block (.mk decodePresent (some (RustExpr.some_ ctor)))))) ]
    else decodePresent ++ [letVar "__ct_sv" ctor]
  emitCurOolStep curVar step ++ [letVar varName (.var "__ct_sv")]

private def emitVecWrapperCallDecode (curVar vname : String) (maxLen : Option Nat) (nullable : Bool)
    (offExpr : RustExpr) (envOff? : Option RustExpr) (varName : String)
    (extraArgs : List RustExpr := []) : List RustStmt :=
  match envOff?, nullable with
  | some eOff, false =>
    [ letVar varName (.try_ (callPath (RustPath.plainAssoc vname ["decode_env_at"])
        ([.var curVar, offExpr, eOff, maxBoundExpr maxLen] ++ extraArgs))) ]
  | _, true =>
    [ letVar varName
        (.if_ (.unary .not (.try_ (callPath (codecViewPath "vec_presence_at")
            [.method (.var curVar) "msg", offExpr])))
          (.mk [] (some RustExpr.none_))
          (some (.block (.mk [] (some (RustExpr.some_ (.try_ (callPath (RustPath.plainAssoc vname ["decode_at"])
            ([.var curVar, offExpr, maxBoundExpr maxLen] ++ extraArgs))))))))) ]
  | _, false =>
    [ letVar varName (.try_ (callPath (RustPath.plainAssoc vname ["decode_at"])
        ([.var curVar, offExpr, maxBoundExpr maxLen] ++ extraArgs))) ]

/-- Emit safe `DecodeCursor` statements decoding one field of `IrType` at `offExpr` into `varName`. -/
def emitDecodeFieldStmts (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (curVar : String)
    (envOff? : Option RustExpr) : Nat → IrType → RustExpr → String → List RustStmt
  | 0, t, offExpr, varName =>
    emitOpaqueEncodedView curVar offExpr (t.shape.maxHandles > 0) envOff? varName
  | fuel + 1, t, offExpr, varName =>
    match t with
    | .primitive s _ => [letVar varName (emitPrimReadExpr curVar s offExpr)]
    | .internal s _ =>
      if s == "framework_error" then [letVar varName (emitPrimReadExpr curVar "int32" offExpr)]
      else emitOpaqueEncodedView curVar offExpr false envOff? varName
    | .string maxLen nullable _ =>
      let fn := if nullable then "take_str" else "take_str_present"
      [letVar varName (.try_ (.method (.var curVar) fn [offExpr, maxBoundExpr maxLen]))]
    | .handle sub obj rights nullable _ =>
      emitHandleDecodeStmts curVar (RustHandleKind.classify sub obj) obj rights nullable offExpr varName
    | .endpoint role proto nullable _ =>
      emitHandleDecodeStmts curVar (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers role proto)
        zxEndpointObjType zxEndpointRights nullable offExpr varName
    | .array elem n sh =>
      match elem with
      | .primitive "uint8" _ =>
        let arrTy := RustTy.array RustTy.u8 (toString n)
        let outTy := if n > 32 then .ref (some "a") false arrTy else arrTy
        let sl := .try_ (callPath (codecViewPath "bytes_at") [.method (.var curVar) "msg", offExpr, intLit n])
        [letVar varName (.try_ (.method (.method sl "try_into") "ok")) false (some outTy)]
      | _ =>
        if n <= 16 then
          let ei := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel elem
          if ei.rustTy == encodedViewTy then
            emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
          else
            let idxs := List.range n
            let esz := elem.shape.inlineSize
            idxs.flatMap (fun i =>
              emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg curVar none fuel elem
                (offAddOpt offExpr (i * esz)) s!"{varName}_e{i}") ++
            [letVar varName (.array (idxs.map (fun i => RustExpr.var s!"{varName}_e{i}")))]
        else emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
    | .vector elem maxLen nullable sh =>
      match elem with
      | .primitive "uint8" _ =>
        let fn := if nullable then "take_bytes" else "take_bytes_present"
        [letVar varName (.try_ (.method (.var curVar) fn [offExpr, maxBoundExpr maxLen]))]
      | .primitive "bool" _ =>
        if nullable then
          [letVar "__ct_ob" (.try_ (.method (.var curVar) "take_bytes" [offExpr, maxBoundExpr maxLen])),
           letVar varName (matchSomeExpr (.var "__ct_ob") "__ct_b"
             (callPath (vecViewsPath "BoolVec" ["from_wire"]) [.var "__ct_b"]))]
        else
          [letVar varName (callPath (vecViewsPath "BoolVec" ["from_wire"])
             [.try_ (.method (.var curVar) "take_bytes_present" [offExpr, maxBoundExpr maxLen])])]
      | .primitive s _ =>
        let p := primOfSubtype s
        emitScalarVecDecodeStmts curVar (primToRustTy p) p.inlineSize maxLen nullable offExpr varName
      | .string em en _ => emitStringVecDecodeStmts curVar em en maxLen nullable offExpr varName
      | .handle sub obj rights en _ =>
        let vn := (RustHandleKind.classify sub obj).vecTypeName en
        emitVecWrapperCallDecode curVar vn maxLen nullable offExpr envOff? varName
          [zxObjTypeExpr obj, zxRightsExpr rights]
      | .endpoint role proto en _ =>
        let vn := (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers role proto).vecTypeName en
        emitVecWrapperCallDecode curVar vn maxLen nullable offExpr envOff? varName
          [zxObjTypeExpr zxEndpointObjType, zxRightsExpr zxEndpointRights]
      | .array inner count _ =>
        match classifyHandleArrayElem? lib cfg.hasClientMarkers (.array inner count elem.shape) with
        | some (hk, en, obj, rights, n) =>
          emitVecWrapperCallDecode curVar (hk.arrayVecTypeName en n) maxLen nullable offExpr envOff? varName
            [zxObjTypeExpr obj, zxRightsExpr rights]
        | none => emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
      | .identifier n en _ =>
        match lookupFullDecl lib n with
        | some (.enum e) =>
          if en || e.members.isEmpty then emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
          else emitScalarVecDecodeStmts curVar (RustTy.named (RustPath.plain (typeIdent n)))
            (primOfSubtype e.subtype).inlineSize maxLen nullable offExpr varName
        | some (.bits b) =>
          if en then emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
          else emitScalarVecDecodeStmts curVar (RustTy.named (RustPath.plain (typeIdent n)))
            (primOfSubtype b.subtype).inlineSize maxLen nullable offExpr varName
        | some (.protocol _) =>
          let vn := (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers "client" n).vecTypeName en
          emitVecWrapperCallDecode curVar vn maxLen nullable offExpr envOff? varName
            [zxObjTypeExpr zxEndpointObjType, zxRightsExpr zxEndpointRights]
        | some (.struct s) =>
          if isEmittableStruct cyclicDecls wrappers s then
            emitVecWrapperCallDecode curVar (compoundVecTypeName (typeIdent n) en) maxLen nullable offExpr envOff? varName
          else emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
        | some (.table tb) =>
          if !en && isEmittableTable cyclicDecls tb then
            emitVecWrapperCallDecode curVar (compoundVecTypeName (typeIdent n) false) maxLen nullable offExpr envOff? varName
          else emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
        | some (.union u) =>
          if isEmittableUnion cyclicDecls u then
            emitVecWrapperCallDecode curVar (compoundVecTypeName (typeIdent n) en) maxLen nullable offExpr envOff? varName
          else emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
        | none => emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
      | _ => emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
    | .identifier n nullable sh =>
      match lookupFullDecl lib n with
      | some (.enum en) =>
        if nullable || en.members.isEmpty then emitOpaqueEncodedView curVar offExpr false envOff? varName
        else
          let raw := emitPrimReadExpr curVar en.subtype offExpr
          let rs := typeIdent n
          let rhs := if en.strict then .try_ (callPath (RustPath.plainAssoc rs ["from_raw"]) [raw])
                     else callPath (RustPath.plainAssoc rs ["from_raw_allow_unknown"]) [raw]
          [letVar varName rhs]
      | some (.bits b) =>
        if nullable then emitOpaqueEncodedView curVar offExpr false envOff? varName
        else [letVar varName (callPath (RustPath.plainAssoc (typeIdent n) ["from_bits_retain"])
                [emitPrimReadExpr curVar b.subtype offExpr])]
      | some (.protocol _) =>
        emitHandleDecodeStmts curVar (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers "client" n)
          zxEndpointObjType zxEndpointRights nullable offExpr varName
      | some (.struct s) =>
        if !isEmittableStruct cyclicDecls wrappers s then
          emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
        else if !nullable then
          [letVar varName (.try_ (callPath (RustPath.plainAssoc (typeIdent n) ["decode_at"]) [.var curVar, offExpr]))]
        else
          [ letVar "__ct_pres" (.try_ (.method (.var curVar) "u64_at" [offExpr])),
            letVar varName
              (.if_ (.binary .eq (.var "__ct_pres") (intLit 0))
                (.mk [] (some RustExpr.none_))
                (some (.if_ (.binary .eq (.var "__ct_pres") (.pathOf (wirePath "FIDL_ALLOC_PRESENT")))
                  (.mk (emitCurOolStep curVar (emitBoxClaimStep "__ct_boff" (al8 s.shape.inlineSize)))
                    (some (RustExpr.some_ (.try_ (callPath (RustPath.plainAssoc (typeIdent n) ["decode_at"])
                      [.var curVar, .var "__ct_boff"])))))
                  (some (.block (.mk [retNone] none)))))) ]
      | some (.table tb) =>
        if !nullable && isEmittableTable cyclicDecls tb then
          [letVar varName (.try_ (callPath (RustPath.plainAssoc (typeIdent n) ["decode_at"]) [.var curVar, offExpr]))]
        else emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
      | some (.union u) =>
        if !isEmittableUnion cyclicDecls u then
          emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName
        else if !nullable then
          [letVar varName (.try_ (callPath (RustPath.plainAssoc (typeIdent n) ["decode_at"]) [.var curVar, offExpr]))]
        else
          [ letVar "__ct_utag" (.try_ (.method (.var curVar) "union_tag" [offExpr])),
            letVar varName
              (.if_ (.method (.var "__ct_utag") "is_absent")
                (.mk [] (some RustExpr.none_))
                (some (.block (.mk [] (some (RustExpr.some_
                  (.try_ (callPath (RustPath.plainAssoc (typeIdent n) ["decode_at"]) [.var curVar, offExpr])))))))) ]
      | none => emitOpaqueEncodedView curVar offExpr (sh.maxHandles > 0) envOff? varName

/-! ## 3. Safe Field Encoding (`vx_fidl_codec::enc`) -/

def emitHandleEncodeExprStmts (hk : RustHandleKind) (objExpr rightsExpr : RustExpr) (nullable : Bool)
    (offExpr valExpr : RustExpr) : List RustStmt :=
  match hk, nullable with
  | .generic, true =>
    [tryStmt (callPath (codecEncPath "write_handle_disposition")
      [.var "buf", offExpr, .var "handles", .var "hcount", valExpr, objExpr, rightsExpr])]
  | _, _ =>
    wrapNullableStmts nullable "__ct_hv" valExpr (fun v =>
      [tryStmt (callPath (codecEncPath "write_handle_disposition")
        [.var "buf", offExpr, .var "handles", .var "hcount", hk.toNullableExpr v, objExpr, rightsExpr])])

def emitHandleEncodeStmts (hk : RustHandleKind) (objType rights : Nat) (nullable : Bool)
    (offExpr valExpr : RustExpr) : List RustStmt :=
  emitHandleEncodeExprStmts hk (zxObjTypeExpr objType) (zxRightsExpr rights) nullable offExpr valExpr

private def declHasHandles (summaries : List (String × DeclSummary)) (n : String)
    (fallback : Bool) : Bool :=
  match summaries.find? (·.1 == n) with
  | some (_, ds) => ds.hasHandles
  | none => fallback

private def emitEncodeVectorFieldStmts (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (elem : IrType) (maxLen : Option Nat)
    (nullable : Bool) (offExpr valExpr : RustExpr) : List RustStmt :=
  let hArgs (hasH : Bool) := if hasH then [.var "handles", .var "hcount"] else []
  let encVec (extraArgs : List RustExpr) :=
    wrapNullableStmts nullable "__ct_vv" valExpr (fun v =>
      [tryStmt (.method v "encode_at" ([.var "buf", offExpr, .var "ool"] ++ extraArgs))])
  let encHandleVec (obj rights : Nat) :=
    encVec [.var "handles", .var "hcount", maxBoundExpr maxLen, zxObjTypeExpr obj, zxRightsExpr rights]
  match elem with
  | .primitive "uint8" _ =>
    wrapNullableStmts nullable "__ct_bv" valExpr (fun v =>
      [tryStmt (callPath (codecEncPath "write_u8_vec") [.var "buf", offExpr, .var "ool", v, maxBoundExpr maxLen])])
  | .primitive _ _ => encVec [maxBoundExpr maxLen]
  | .string em _ _ => encVec [maxBoundExpr em, maxBoundExpr maxLen]
  | .handle _ obj rights _ _ => encHandleVec obj rights
  | .endpoint _ _ _ _ => encHandleVec zxEndpointObjType zxEndpointRights
  | .array inner count _ =>
    match classifyHandleArrayElem? lib false (.array inner count elem.shape) with
    | some (_, _, obj, rights, _) => encHandleVec obj rights
    | none => [retErr "NOT_SUPPORTED"]
  | .identifier n en _ =>
    match lookupFullDecl lib n with
    | some (.enum e) =>
      if en || e.members.isEmpty then [retErr "NOT_SUPPORTED"]
      else encVec [maxBoundExpr maxLen]
    | some (.bits b) =>
      if en then [retErr "NOT_SUPPORTED"]
      else
        let p := primOfSubtype b.subtype
        wrapNullableStmts nullable "__ct_vv" valExpr (fun v =>
          strictBitsVecCheckStmts b.strict p b.mask "__ct_bi" "__ct_bv" v ++
          [tryStmt (.method v "encode_at" [.var "buf", offExpr, .var "ool", maxBoundExpr maxLen])])
    | some (.protocol _) => encHandleVec zxEndpointObjType zxEndpointRights
    | some (.struct s) =>
      if isEmittableStruct cyclicDecls wrappers s then
        encVec (hArgs (declHasHandles summaries n (s.resource || s.shape.maxHandles > 0)) ++ [maxBoundExpr maxLen])
      else [retErr "NOT_SUPPORTED"]
    | some (.table tb) =>
      if !en && isEmittableTable cyclicDecls tb then
        encVec (hArgs (declHasHandles summaries n (tb.resource || tb.shape.maxHandles > 0)) ++ [maxBoundExpr maxLen])
      else [retErr "NOT_SUPPORTED"]
    | some (.union u) =>
      if isEmittableUnion cyclicDecls u then
        encVec (hArgs (declHasHandles summaries n (u.resource || u.shape.maxHandles > 0)) ++ [maxBoundExpr maxLen])
      else [retErr "NOT_SUPPORTED"]
    | none => [retErr "NOT_SUPPORTED"]
  | _ => [retErr "NOT_SUPPORTED"]

private def emitEncodeIdentFieldStmts (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (n : String) (nullable : Bool)
    (offExpr valExpr : RustExpr) : List RustStmt :=
  let hArgs (hasH : Bool) := if hasH then [.var "handles", .var "hcount"] else []
  match lookupFullDecl lib n with
  | some (.enum en) =>
    if nullable || en.members.isEmpty then [retErr "NOT_SUPPORTED"]
    else [retErrIfNot (callPath (codecEncPath (primEncFnName (primOfSubtype en.subtype)))
            [.var "buf", offExpr, .method valExpr "into_raw"]) "BUFFER_TOO_SMALL"]
  | some (.bits b) =>
    if nullable then [retErr "NOT_SUPPORTED"]
    else
      let p := primOfSubtype b.subtype
      strictBitsCheckStmts b.strict p b.mask (.method valExpr "bits") ++
      [retErrIfNot (callPath (codecEncPath (primEncFnName p))
        [.var "buf", offExpr, .method valExpr "bits"]) "BUFFER_TOO_SMALL"]
  | some (.protocol _) =>
    emitHandleEncodeStmts (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers "client" n)
      zxEndpointObjType zxEndpointRights nullable offExpr valExpr
  | some (.struct s) =>
    if !isEmittableStruct cyclicDecls wrappers s then [retErr "NOT_SUPPORTED"]
    else
      let hasH := declHasHandles summaries n (s.resource || s.shape.maxHandles > 0)
      if !nullable then
        [tryStmt (.method valExpr "encode_at" ([.var "buf", offExpr, .var "ool"] ++ hArgs hasH))]
      else
        [ifLetSomeStmt "__ct_box" valExpr
          (emitBoxEncodeStmts (al8 s.shape.inlineSize) offExpr "__ct_box" (hArgs hasH))]
  | some (.table tb) =>
    if !nullable && isEmittableTable cyclicDecls tb then
      let hasH := declHasHandles summaries n (tb.resource || tb.shape.maxHandles > 0)
      [tryStmt (.method valExpr "encode_at" ([.var "buf", offExpr, .var "ool"] ++ hArgs hasH))]
    else [retErr "NOT_SUPPORTED"]
  | some (.union u) =>
    if !isEmittableUnion cyclicDecls u then [retErr "NOT_SUPPORTED"]
    else
      let hasH := declHasHandles summaries n (u.resource || u.shape.maxHandles > 0)
      wrapNullableStmts nullable "__ct_uv" valExpr (fun v =>
        [tryStmt (.method v "encode_at" ([.var "buf", offExpr, .var "ool"] ++ hArgs hasH))])
  | none => [retErr "NOT_SUPPORTED"]

/-- Emit safe wire-encoding statements for one field value `valExpr` of `IrType` at `offExpr`. -/
def emitEncodeFieldStmts (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) :
    Nat → IrType → RustExpr → RustExpr → List RustStmt
  | 0, _, _, _ => [retErr "NOT_SUPPORTED"]
  | fuel + 1, t, offExpr, valExpr =>
    match t with
    | .primitive s _ =>
      [retErrIfNot (callPath (codecEncPath (primEncFnName (primOfSubtype s))) [.var "buf", offExpr, valExpr]) "BUFFER_TOO_SMALL"]
    | .internal s _ =>
      if s == "framework_error" then
        [retErrIfNot (callPath (codecEncPath "write_i32") [.var "buf", offExpr, valExpr]) "BUFFER_TOO_SMALL"]
      else [retErr "NOT_SUPPORTED"]
    | .string maxLen nullable _ =>
      wrapNullableStmts nullable "__ct_sv" valExpr (fun v =>
        [tryStmt (callPath (codecEncPath "write_str") [.var "buf", offExpr, .var "ool", v, maxBoundExpr maxLen])])
    | .handle sub obj rights nullable _ =>
      emitHandleEncodeStmts (RustHandleKind.classify sub obj) obj rights nullable offExpr valExpr
    | .endpoint role proto nullable _ =>
      emitHandleEncodeStmts (RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers role proto)
        zxEndpointObjType zxEndpointRights nullable offExpr valExpr
    | .array elem n _ =>
      match elem with
      | .primitive "uint8" _ =>
        [ letVar "__ct_dst" (okOrStatus (.method (.var "buf") "get_mut"
            [.range (some offExpr) (some (offAddRes offExpr n)) false]) "BUFFER_TOO_SMALL"),
          exprStmt (.method (.var "__ct_dst") "copy_from_slice"
            [.unary .ref (.index valExpr (.range none none false))]) ]
      | _ =>
        if n <= 16 then
          let ei := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel elem
          if ei.rustTy == encodedViewTy then [retErr "NOT_SUPPORTED"]
          else
            let idxs := List.range n
            let esz := elem.shape.inlineSize
            if ei.hasHandles then
              letVar s!"__ct_arr_{fuel}" valExpr ::
              letVar s!"__ct_iter_{fuel}" (.method (.var s!"__ct_arr_{fuel}") "into_iter") true ::
              idxs.flatMap (fun i =>
                let vName := s!"__ct_ae_{fuel}_{i}"
                letVar vName (okOrStatus (.method (.var s!"__ct_iter_{fuel}") "next") "INVALID_ARGS") true ::
                emitEncodeFieldStmts lib cyclicDecls wrappers summaries cfg fuel elem
                  (offAddRes offExpr (i * esz)) (.var vName))
            else
              let loopVar := s!"__ct_ai_{fuel}"
              let elemVar := s!"__ct_ae_{fuel}"
              let eOff := okOrStatus (.method offExpr "checked_add"
                [.binary .mul (.var loopVar) (intLit esz)]) "BUFFER_TOO_SMALL"
              [ letVar loopVar (intLit 0) true (some RustTy.usize),
                .while_ (.binary .lt (.var loopVar) (intLit n))
                  (.mk ([ letVar elemVar (.unary .deref (okOrStatus (.method valExpr "get" [.var loopVar]) "INVALID_ARGS")) ] ++
                        emitEncodeFieldStmts lib cyclicDecls wrappers summaries cfg fuel elem eOff (.var elemVar) ++
                        [.assign .addAssign (.var loopVar) (intLit 1)]) none) ]
        else [retErr "NOT_SUPPORTED"]
    | .vector elem maxLen nullable _ =>
      emitEncodeVectorFieldStmts lib cyclicDecls wrappers summaries elem maxLen nullable offExpr valExpr
    | .identifier n nullable _ =>
      emitEncodeIdentFieldStmts lib cyclicDecls wrappers summaries cfg n nullable offExpr valExpr

/-! ## 4. Read-Only `skip_at` for Handle-Bearing `CompoundVec` Elements -/

private def emitSkipFieldStmts (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (cfg : TypesConfig) : Nat → IrType → RustExpr → List RustStmt
  | 0, _, _ => [retNone]
  | fuel + 1, t, offExpr =>
    match t with
    | .primitive _ _ | .internal _ _ => []
    | .handle _ _ _ nullable _ | .endpoint _ _ nullable _ =>
      if nullable then
        [ letVar "__sk_ht" (.try_ (callPath (codecViewPath "u32_at") [.var "msg", offExpr])),
          .expr (.if_ (.binary .eq (.var "__sk_ht") (.pathOf (wirePath "FIDL_HANDLE_PRESENT")))
            (.mk [.assign .addAssign (.unary .deref (.var "hcount")) (intLit 1)] none)
            (some (.if_ (.binary .ne (.var "__sk_ht") (.pathOf (wirePath "FIDL_HANDLE_ABSENT")))
              (.mk [retNone] none) none))) false ]
      else
        [ retNoneIf (.binary .ne (.try_ (callPath (codecViewPath "u32_at") [.var "msg", offExpr]))
            (.pathOf (wirePath "FIDL_HANDLE_PRESENT"))),
          .assign .addAssign (.unary .deref (.var "hcount")) (intLit 1) ]
    | .string maxLen nullable _ =>
      let take := .let_ .wild none (.try_ (callPath (codecViewPath "vec_bytes_present")
        [.var "msg", offExpr, .var "ool", intLit 1, maxBoundExpr maxLen]))
      if nullable then
        [ifStmt (.try_ (callPath (codecViewPath "vec_presence_at") [.var "msg", offExpr])) [take]]
      else [take]
    | .array elem n _ =>
      match elem with
      | .primitive "uint8" _ => []
      | _ =>
        if n <= 16 then
          let esz := elem.shape.inlineSize
          (List.range n).flatMap (fun i =>
            emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel elem (offAddOpt offExpr (i * esz)))
        else [retNone]
    | .vector elem maxLen nullable _ =>
      let bodyFor (slotSz : Nat) (innerLoop : List RustStmt) : List RustStmt :=
        let core :=
          [ letVar "__sk_vs" (.unary .deref (.var "ool")),
            letVar "__sk_vv" (.try_ (callPath (codecViewPath "vec_view")
              [.var "msg", offExpr, .var "ool", intLit slotSz, maxBoundExpr maxLen])),
            letVar "__sk_vc" (.method (.var "__sk_vv") "len") ] ++ innerLoop
        if nullable then
          [ifStmt (.try_ (callPath (codecViewPath "vec_presence_at") [.var "msg", offExpr])) core]
        else core
      let loopOver (slotSz : Nat) (perElem : RustExpr → List RustStmt) : List RustStmt :=
        let eo := .try_ (.method (.var "__sk_vs") "checked_add"
          [.try_ (.method (.var "__sk_vi") "checked_mul" [intLit slotSz])])
        [ letVar "__sk_vi" (intLit 0) true (some RustTy.usize),
          .while_ (.binary .lt (.var "__sk_vi") (.var "__sk_vc"))
            (.mk (perElem eo ++ [.assign .addAssign (.var "__sk_vi") (intLit 1)]) none) ]
      match elem with
      | .primitive "uint8" _ | .primitive "bool" _ => bodyFor 1 []
      | .primitive s _ => bodyFor (primOfSubtype s).inlineSize []
      | .string em en _ =>
        bodyFor 16 (loopOver 16 (fun eo => emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.string em en elem.shape) eo))
      | .handle _ _ _ en _ | .endpoint _ _ en _ =>
        bodyFor 4 (loopOver 4 (fun eo => emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.handle "" 0 0 en elem.shape) eo))
      | .array inner count _ =>
        match classifyHandleArrayElem? lib false (.array inner count elem.shape) with
        | some (_, _, _, _, n) =>
          bodyFor (4 * n) (loopOver (4 * n) (fun eo =>
            emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.array inner count elem.shape) eo))
        | none => [retNone]
      | .identifier n en _ =>
        match lookupFullDecl lib n with
        | some (.enum e) => bodyFor (primOfSubtype e.subtype).inlineSize []
        | some (.bits b) => bodyFor (primOfSubtype b.subtype).inlineSize []
        | some (.protocol _) =>
          bodyFor 4 (loopOver 4 (fun eo => emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.handle "" 0 0 en elem.shape) eo))
        | some (.struct s) =>
          let slotSz := if en then 8 else s.shape.inlineSize
          bodyFor slotSz (loopOver slotSz (fun eo => emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.identifier n en elem.shape) eo))
        | some (.table _) =>
          bodyFor 16 (loopOver 16 (fun eo => emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.identifier n false elem.shape) eo))
        | some (.union _) =>
          bodyFor 16 (loopOver 16 (fun eo => emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.identifier n en elem.shape) eo))
        | none => [retNone]
      | _ => [retNone]
    | .identifier n nullable _ =>
      match lookupFullDecl lib n with
      | some (.enum _) | some (.bits _) => []
      | some (.protocol _) =>
        emitSkipFieldStmts lib cyclicDecls wrappers cfg fuel (.handle "channel" 4 0 nullable t.shape) offExpr
      | some (.struct s) =>
        if !isEmittableStruct cyclicDecls wrappers s then [retNone]
        else if !nullable then
          [tryStmt (callPath (RustPath.plainAssoc (typeIdent n) ["skip_at"])
            [.var "msg", offExpr, .var "ool", .var "hcount"])]
        else
          let alSz := al8 s.shape.inlineSize
          [ letVar "__sk_bp" (.try_ (callPath (codecViewPath "u64_at") [.var "msg", offExpr])),
            .expr (.if_ (.binary .eq (.var "__sk_bp") (.pathOf (wirePath "FIDL_ALLOC_PRESENT")))
              (.mk [ letVar "__sk_bo" (.unary .deref (.var "ool")),
                     letVar "__sk_bn" (.try_ (.method (.var "__sk_bo") "checked_add" [intLit alSz])),
                     retNoneIf (.binary .gt (.var "__sk_bn") (.method (.var "msg") "len")),
                     .assign .assign (.unary .deref (.var "ool")) (.var "__sk_bn"),
                     tryStmt (callPath (RustPath.plainAssoc (typeIdent n) ["skip_at"])
                       [.var "msg", .var "__sk_bo", .var "ool", .var "hcount"]) ] none)
              (some (.if_ (.binary .ne (.var "__sk_bp") (intLit 0)) (.mk [retNone] none) none))) false ]
      | some (.table tb) =>
        if !nullable && isEmittableTable cyclicDecls tb then
          [tryStmt (callPath (RustPath.plainAssoc (typeIdent n) ["skip_at"])
            [.var "msg", offExpr, .var "ool", .var "hcount"])]
        else [retNone]
      | some (.union u) =>
        if isEmittableUnion cyclicDecls u then
          [tryStmt (callPath (RustPath.plainAssoc (typeIdent n) ["skip_at"])
            [.var "msg", offExpr, .var "ool", .var "hcount"])]
        else [retNone]
      | none => [retNone]

private def mkSkipFn (bodyStmts : List RustStmt) : RustImplItem :=
  mkCodecFn .pubCrate "skip_at"
    [ { name := "msg", ty := RustTy.byteSlice none false },
      { name := "off", ty := RustTy.usize },
      { name := "ool", ty := .ref none true RustTy.usize },
      { name := "hcount", ty := .ref none true RustTy.usize } ]
    (RustTy.option .unit)
    (.mk bodyStmts (some (RustExpr.some_ RustExpr.unit)))

/-! ## 5. Envelope Helpers & Compound `encode_at` / `decode_at` Emitters -/

private def emitOolEnvelopeBodyStmts (alSz : Nat) (hBefore : List RustStmt)
    (fieldEncStmts : List RustStmt) : List RustStmt :=
  [ letVar "__ct_ob" (.unary .deref (.var "ool")) ] ++ hBefore ++
  [ retErrIf (.binary .or (.binary .gt (.var "__ct_ob") (.method (.var "buf") "len"))
      (.binary .gt (intLit alSz) (.binary .sub (.method (.var "buf") "len") (.var "__ct_ob"))))
      "BUFFER_TOO_SMALL",
    letVar "__ct_boff" (.var "__ct_ob"),
    retErrIfNot (callPath (codecEncPath "zero_range") [.var "buf", .var "__ct_boff", intLit alSz])
      "BUFFER_TOO_SMALL",
    .assign .assign (.unary .deref (.var "ool")) (.binary .add (.var "__ct_boff") (intLit alSz)) ] ++
  fieldEncStmts ++
  [ letVar "__ct_eb" (.cast (.binary .sub (.unary .deref (.var "ool")) (.var "__ct_ob")) RustTy.u32) ]

private def emitEncodeEnvelope (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (parentHasH : Bool)
    (t : IrType) (envOff valExpr : RustExpr) : List RustStmt :=
  let sz := t.shape.inlineSize
  let fi := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel t
  let trackH := parentHasH && fi.hasHandles
  let hBefore := if trackH then [letVar "__ct_hb" (.unary .deref (.var "hcount"))] else []
  let envH : RustExpr :=
    if trackH then .cast (.binary .sub (.unary .deref (.var "hcount")) (.var "__ct_hb")) RustTy.u16
    else intLit 0 (some "u16")
  if !isEncodableFieldType lib cyclicDecls wrappers summaries cfg typeFuel t then
    [retErr "NOT_SUPPORTED"]
  else if sz <= 4 then
    hBefore ++
    emitEncodeFieldStmts lib cyclicDecls wrappers summaries cfg typeFuel t envOff valExpr ++
    [ letVar "__ct_iv" (okOrStatus (callPath (codecViewPath "u32_at") [.var "buf", envOff]) "BUFFER_TOO_SMALL"),
      retErrIfNot (callPath (codecEncPath "write_envelope_inline")
        [.var "buf", envOff, .var "__ct_iv", envH]) "BUFFER_TOO_SMALL" ]
  else
    emitOolEnvelopeBodyStmts (al8 sz) hBefore
      (emitEncodeFieldStmts lib cyclicDecls wrappers summaries cfg typeFuel t (.var "__ct_boff") valExpr) ++
    [ retErrIfNot (callPath (codecEncPath "write_envelope_ool")
        [.var "buf", envOff, .var "__ct_eb", envH]) "BUFFER_TOO_SMALL" ]

private def mkClaimOolEnvFn (curTy : RustTy) : RustImplItem :=
  let advStep :=
    [ letVar "__ct_voff" (.var "__ct_ool"),
      retNoneIf (.binary .or
        (.binary .gt (.var "__ct_voff") (.method (.var "__ct_msg") "len"))
        (.binary .gt (.var "__ct_al") (.binary .sub (.method (.var "__ct_msg") "len") (.var "__ct_voff")))),
      .assign .assign (.var "__ct_ool") (.binary .add (.var "__ct_voff") (.var "__ct_al")) ]
  let bodyStmts : List RustStmt :=
    [ retNoneIfNot (.method (.var "__ct_env") "is_out_of_line"),
      retNoneIf (.binary .lt (.cast (.field (.var "__ct_env") "bytes_or_inline") RustTy.usize) (.var "__ct_al")) ] ++
    emitCurOolStep "cur" advStep
  mkCodecFn .priv "decode_arm_ool"
    [ { name := "cur", ty := curTy },
      { name := "__ct_env", ty := RustTy.named (codecViewPath "TableEnvelope") },
      { name := "__ct_al", ty := RustTy.usize } ]
    (RustTy.option RustTy.usize)
    (.mk bodyStmts (some (RustExpr.some_ (.var "__ct_voff"))))

private def emitClaimEnvOolStmts (curVar envVar : String) (alSz : Nat)
    (useClaimHelper : Bool) : List RustStmt :=
  if useClaimHelper then
    [ letVar "__ct_voff" (.try_ (callPath (RustPath.plainAssoc "Self" ["decode_arm_ool"])
        [.var curVar, .var envVar, intLit alSz])) ]
  else
    [ retNoneIfNot (.method (.var envVar) "is_out_of_line"),
      retNoneIf (.binary .lt (.cast (.field (.var envVar) "bytes_or_inline") RustTy.usize) (intLit alSz)) ] ++
    emitCurOolStep curVar (emitBoxClaimStep "__ct_voff" alSz)

private def isOolScalar8Prim : IrType → Bool
  | .primitive "int64" _ | .primitive "uint64" _ | .primitive "float64" _ => true
  | _ => false

private def emitDecodeEnvelope (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (curVar : String)
    (t : IrType) (envVar envOffVar outVar : String) (useClaimHelper : Bool := false) : List RustStmt :=
  let sz := t.shape.inlineSize
  let fi := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel t
  if sz <= 4 then
    [ retNoneIfNot (.method (.var envVar) "is_inline") ] ++
    (if !fi.hasHandles then [retNoneIf (.binary .ne (.field (.var envVar) "num_handles") (intLit 0))] else []) ++
    emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg curVar none typeFuel t (.var envOffVar) outVar
  else if isOolScalar8Prim t then
    [ retNoneIfNot (.method (.var envVar) "is_out_of_line"),
      retNoneIf (.binary .ne (.cast (.field (.var envVar) "bytes_or_inline") RustTy.usize) (intLit 8)),
      retNoneIf (.binary .ne (.field (.var envVar) "num_handles") (intLit 0)),
      letVar "__ct_voff" (.method (.var curVar) "ool"),
      retNoneIfNot (.method (.var curVar) "advance_env_ool" [.var "__ct_voff", .var envOffVar]) ] ++
    emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg curVar (some (.var envOffVar)) typeFuel t
      (.var "__ct_voff") outVar
  else
    emitClaimEnvOolStmts curVar envVar (al8 sz) useClaimHelper ++
    emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg curVar (some (.var envOffVar)) typeFuel t
      (.var "__ct_voff") outVar ++
    [ retNoneIfNot (.method (.var curVar) "verify_env_ool_exact" [.var "__ct_voff", .var envOffVar]) ]

private def typeContainsTable (lib : IrLibrary) (cyclicDecls wrappers : List String) :
    Nat → IrType → Bool
  | 0, _ => false
  | fuel + 1, .identifier n false _ =>
    match lookupFullDecl lib n with
    | some (.table tb) => isEmittableTable cyclicDecls tb
    | some (.struct s) =>
      isEmittableStruct cyclicDecls wrappers s &&
      s.members.any (fun m => typeContainsTable lib cyclicDecls wrappers fuel m.type)
    | _ => false
  | _, _ => false

private def structEmptyFieldExpr? (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) :
    Nat → IrType → Option RustExpr
  | 0, _ => none
  | fuel + 1, t =>
    let fi := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel t
    if fi.rustTy == encodedViewTy then none
    else match t with
    | .primitive s _ =>
      match primOfSubtype? s with
      | some .bool => some (.lit (.bool false))
      | some .float32 | some .float64 => some (.lit (.raw "0.0"))
      | some _ => some (intLit 0)
      | none => none
    | .string _ true _ | .vector _ _ true _ => some RustExpr.none_
    | .identifier n nullable _ =>
      if nullable then
        match lookupFullDecl lib n with
        | some (.struct s) => if isEmittableStruct cyclicDecls wrappers s then some RustExpr.none_ else none
        | some (.union u) => if isEmittableUnion cyclicDecls u then some RustExpr.none_ else none
        | some (.protocol _) => some RustExpr.none_
        | _ => none
      else
        match lookupFullDecl lib n with
        | some (.table tb) =>
          if isEmittableTable cyclicDecls tb then
            some (.pathOf (RustPath.plainAssoc (typeIdent n) ["EMPTY"]))
          else none
        | some (.bits _) =>
          some (callPath (RustPath.plainAssoc (typeIdent n) ["from_bits_retain"]) [intLit 0])
        | some (.struct s) =>
          if !s.members.isEmpty && isEmittableStruct cyclicDecls wrappers s &&
             s.members.any (fun m => typeContainsTable lib cyclicDecls wrappers fuel m.type) &&
             s.members.all (fun m => (structEmptyFieldExpr? lib cyclicDecls wrappers summaries cfg fuel m.type).isSome) then
            some (.pathOf (RustPath.plainAssoc (typeIdent n) ["EMPTY"]))
          else none
        | _ => none
    | _ => none

private def structSupportsDecodeInto (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (s : IrStruct) : Bool :=
  !s.members.isEmpty && isEmittableStruct cyclicDecls wrappers s &&
  s.members.any (fun m => typeContainsTable lib cyclicDecls wrappers typeFuel m.type) &&
  s.members.all (fun m => (structEmptyFieldExpr? lib cyclicDecls wrappers summaries cfg typeFuel m.type).isSome)

private def nestedDecodeIntoType? (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) :
    IrType → Option String
  | .identifier n false _ =>
    match lookupFullDecl lib n with
    | some (.table tb) => if isEmittableTable cyclicDecls tb then some (typeIdent n) else none
    | some (.struct s) =>
      if structSupportsDecodeInto lib cyclicDecls wrappers summaries cfg s then some (typeIdent n) else none
    | _ => none
  | _ => none

/-- Emit inherent `encode_at` + `decode_at` (+ in-place `EMPTY`/`decode_into` for table-bearing
    structs, + optional `skip_at`) impl items for a user `struct`. -/
def emitStructCodecItems (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (needSkip : Bool)
    (s : IrStruct) : List RustItem :=
  let rsName := typeIdent s.name
  let fields := s.members.map (fun m =>
    (m, fieldIdent m.name, classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel m.type))
  let borrows := fields.any (fun (_, _, fi) => fi.borrows)
  let hasHandles := s.resource || s.shape.maxHandles > 0 || fields.any (fun (_, _, fi) => fi.hasHandles)
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  let selfTy := RustTy.named (RustPath.plain rsName) (if borrows then [.lifetime "a"] else [])
  let allEnc := fields.all (fun (m, _, _) => isEncodableFieldType lib cyclicDecls wrappers summaries cfg typeFuel m.type)
  let encBody : RustBlock :=
    if s.members.isEmpty then
      .mk [retErrIfNot (callPath (codecEncPath "write_u8") [.var "buf", .var "off", intLit 0]) "BUFFER_TOO_SMALL"]
        (some (RustExpr.ok RustExpr.unit))
    else if !allEnc then
      .mk [] (some (statusErr "NOT_SUPPORTED"))
    else
      .mk (fields.flatMap (fun (m, fn, _) =>
        emitEncodeFieldStmts lib cyclicDecls wrappers summaries cfg typeFuel m.type
          (offAddRes (.var "off") m.fieldShape.offset) (.field (.var "self") fn)))
        (some (RustExpr.ok RustExpr.unit))
  let curTy := .ref none true (decodeCursorTy (if borrows then some "a" else none))
  let hasDecodeInto := structSupportsDecodeInto lib cyclicDecls wrappers summaries cfg s
  let decItems : List RustImplItem :=
    if hasDecodeInto then
      let emptyInits := fields.map (fun (m, fn, _) =>
        (fn, structEmptyFieldExpr? lib cyclicDecls wrappers summaries cfg typeFuel m.type))
      let indexed := fields.zipIdx
      let intoStmts := indexed.flatMap (fun ((m, fn, _), idx) =>
        let fOff := offAddOpt (.var "off") m.fieldShape.offset
        let fLhs := RustExpr.field (.var "__ct_out") fn
        match nestedDecodeIntoType? lib cyclicDecls wrappers summaries cfg m.type with
        | some innerRs =>
          [tryStmt (callPath (RustPath.plainAssoc innerRs ["decode_into"])
            [.var "cur", fOff, .unary .refMut fLhs])]
        | none =>
          emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg "cur" none typeFuel m.type
            fOff s!"__ct_f_{idx}" ++
          [.assign .assign fLhs (.var s!"__ct_f_{idx}")])
      let decAtBody : RustBlock := .mk
        [ letVar "__ct_out" (RustExpr.some_ (.pathOf (RustPath.plainAssoc "Self" ["EMPTY"])))
            true (some (RustTy.option RustTy.selfTy)),
          ifLetSomeStmt "__ct_ref" (.unary .refMut (.var "__ct_out"))
            [ ifStmt (.method (callPath (RustPath.plainAssoc "Self" ["decode_into"])
                [.var "cur", .var "off", .var "__ct_ref"]) "is_none")
                [.assign .assign (.var "__ct_out") RustExpr.none_] ] ]
        (some (.var "__ct_out"))
      [ .const_ {
          attrs := [RustAttr.allow ["dead_code"]], vis := .pubCrate, name := "EMPTY",
          ty := RustTy.selfTy, value := .structLit (RustPath.plain "Self") emptyInits none
        },
        mkCodecFn .pubCrate "decode_into"
          [ { name := "cur", ty := curTy },
            { name := "off", ty := RustTy.usize },
            { name := "__ct_out", ty := .ref none true RustTy.selfTy } ]
          (RustTy.option .unit)
          (.mk intoStmts (some (RustExpr.some_ RustExpr.unit)))
          .none
          [RustAttr.allow ["dead_code", "unused_variables", "unused_mut"], RustAttr.inlineAlways],
        mkCodecFn .pubCrate "decode_at" [{ name := "cur", ty := curTy }, { name := "off", ty := RustTy.usize }]
          (RustTy.option RustTy.selfTy) decAtBody ]
    else
      let decBody : RustBlock :=
        if s.members.isEmpty then
          .mk [retNoneIf (.binary .ne (.try_ (.method (.var "cur") "u8_at" [.var "off"])) (intLit 0))]
            (some (RustExpr.some_ (.pathOf (RustPath.plain "Self"))))
        else if fields.any (fun (m, _, _) => isOpaqueHandleBearingField lib cyclicDecls wrappers summaries cfg m.type) then
          .mk [.comment opaqueHandleRejectComment] (some RustExpr.none_)
        else
          let indexed := fields.zipIdx
          let stmts := indexed.flatMap (fun ((m, _, _), idx) =>
            emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg "cur" none typeFuel m.type
              (offAddOpt (.var "off") m.fieldShape.offset) s!"__ct_f_{idx}")
          let inits := indexed.map (fun ((_, fn, _), idx) => (fn, some (RustExpr.var s!"__ct_f_{idx}")))
          .mk stmts (some (RustExpr.some_ (.structLit (RustPath.plain "Self") inits none)))
      [ mkCodecFn .pubCrate "decode_at" [{ name := "cur", ty := curTy }, { name := "off", ty := RustTy.usize }]
          (RustTy.option RustTy.selfTy) decBody ]
  let skipItems : List RustImplItem :=
    if !needSkip then []
    else [mkSkipFn (fields.flatMap (fun (m, _, _) =>
      emitSkipFieldStmts lib cyclicDecls wrappers cfg typeFuel m.type
        (offAddOpt (.var "off") m.fieldShape.offset)))]
  [ .impl_ {
      generics := generics
      selfTy := selfTy
      items := [
        mkCodecFn .pubCrate "encode_at" (codecEncodeParams hasHandles) unitResultTy encBody
          (if hasHandles then .value true else .ref none)
      ] ++ decItems ++ skipItems
    } ]

/-- Direct `Option<T>`-returning helper call for out-of-line table fields (`<T>::decode_at` or
    `<Vec>::decode_env_at`) so `Table::decode_into` writes directly into `__ct_out.<field>`. -/
private def directTableOolCall? (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (cfg : TypesConfig) (curVar : String) (offExpr envOffExpr : RustExpr) :
    IrType → Option RustExpr
  | .identifier n false _ =>
    match lookupFullDecl lib n with
    | some (.struct s) =>
      if isEmittableStruct cyclicDecls wrappers s then
        some (callPath (RustPath.plainAssoc (typeIdent n) ["decode_at"]) [.var curVar, offExpr])
      else none
    | some (.union u) =>
      if isEmittableUnion cyclicDecls u then
        some (callPath (RustPath.plainAssoc (typeIdent n) ["decode_at"]) [.var curVar, offExpr])
      else none
    | _ => none
  | .vector elem maxLen false _ =>
    let mkVecCall (vname : String) (extraArgs : List RustExpr := []) : Option RustExpr :=
      some (callPath (RustPath.plainAssoc vname ["decode_env_at"])
        ([.var curVar, offExpr, envOffExpr, maxBoundExpr maxLen] ++ extraArgs))
    match elem with
    | .handle sub obj rights en _ =>
      mkVecCall ((RustHandleKind.classify sub obj).vecTypeName en) [zxObjTypeExpr obj, zxRightsExpr rights]
    | .endpoint role proto en _ =>
      mkVecCall ((RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers role proto).vecTypeName en)
        [zxObjTypeExpr zxEndpointObjType, zxRightsExpr zxEndpointRights]
    | .array inner count _ =>
      match classifyHandleArrayElem? lib cfg.hasClientMarkers (.array inner count elem.shape) with
      | some (hk, en, obj, rights, n) =>
        mkVecCall (hk.arrayVecTypeName en n) [zxObjTypeExpr obj, zxRightsExpr rights]
      | none => none
    | .identifier n en _ =>
      match lookupFullDecl lib n with
      | some (.protocol _) =>
        mkVecCall ((RustHandleKind.classifyEndpoint lib cfg.hasClientMarkers "client" n).vecTypeName en)
          [zxObjTypeExpr zxEndpointObjType, zxRightsExpr zxEndpointRights]
      | some (.struct s) =>
        if isEmittableStruct cyclicDecls wrappers s then mkVecCall (compoundVecTypeName (typeIdent n) en)
        else none
      | some (.table tb) =>
        if !en && isEmittableTable cyclicDecls tb then mkVecCall (compoundVecTypeName (typeIdent n) false)
        else none
      | some (.union u) =>
        if isEmittableUnion cyclicDecls u then mkVecCall (compoundVecTypeName (typeIdent n) en)
        else none
      | _ => none
    | _ => none
  | _ => none

private def emitDecodeTableFieldArm (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (curVar : String)
    (t : IrType) (fn envVar envOffVar : String) (useClaimHelper : Bool := false) : List RustStmt :=
  if isOpaqueHandleBearingField lib cyclicDecls wrappers summaries cfg t then
    [.comment opaqueHandleRejectComment, retNone]
  else
  let sz := t.shape.inlineSize
  let fi := classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel t
  let fieldLhs : RustExpr := .field (.var "__ct_out") fn
  if sz <= 4 then
    [ retNoneIfNot (.method (.var envVar) "is_inline") ] ++
    (if !fi.hasHandles then [retNoneIf (.binary .ne (.field (.var envVar) "num_handles") (intLit 0))] else []) ++
    emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg curVar none typeFuel t (.var envOffVar) "__ct_fv" ++
    [ .assign .assign fieldLhs (RustExpr.some_ (.var "__ct_fv")) ]
  else
    let decodeIntoField : List RustStmt :=
      match nestedDecodeIntoType? lib cyclicDecls wrappers summaries cfg t with
      | some tbRs =>
        [ .assign .assign fieldLhs (RustExpr.some_ (.pathOf (RustPath.plainAssoc tbRs ["EMPTY"]))),
          ifLetSomeStmt "__ct_inner" (.unary .refMut fieldLhs)
            [ tryStmt (callPath (RustPath.plainAssoc tbRs ["decode_into"])
                [.var curVar, .var "__ct_voff", .var "__ct_inner"]) ] ]
      | none =>
        match directTableOolCall? lib cyclicDecls wrappers cfg curVar (.var "__ct_voff") (.var envOffVar) t with
        | some callExpr =>
          [ .assign .assign fieldLhs callExpr,
            retNoneIf (.method fieldLhs "is_none") ]
        | none =>
          emitDecodeFieldStmts lib cyclicDecls wrappers summaries cfg curVar (some (.var envOffVar))
            typeFuel t (.var "__ct_voff") "__ct_fv" ++
          [ .assign .assign fieldLhs (RustExpr.some_ (.var "__ct_fv")) ]
    emitClaimEnvOolStmts curVar envVar (al8 sz) useClaimHelper ++
    decodeIntoField ++
    [ retNoneIfNot (.method (.var curVar) "verify_env_ool_exact" [.var "__ct_voff", .var envOffVar]) ]

private def isHeavyEnvelopeMember (lib : IrLibrary) (cyclicDecls : List String) (t : IrType) : Bool :=
  t.shape.inlineSize > 4 ||
  match t with
  | .identifier n false _ =>
    match lookupFullDecl lib n with
    | some (.table tb) => isEmittableTable cyclicDecls tb
    | _ => false
  | .vector (.primitive _ _) _ _ _ => false
  | .vector _ _ _ _ => true
  | _ => false

private def envelopeDecodeChunks {α : Type} (items : List α) (isHeavy : α → Bool) : List (List α) :=
  let (acc, cur) := items.foldl (fun (acc, cur) x =>
    if isHeavy x then
      let acc1 := if cur.isEmpty then acc else acc ++ [cur]
      (acc1 ++ [[x]], [])
    else if cur.length ≥ 2 then
      (acc ++ [cur], [x])
    else
      (acc, cur ++ [x])) ([], [])
  if cur.isEmpty then acc else acc ++ [cur]

private def emitTableDecodeMethods (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (borrows : Bool)
    (fields : List (IrTableMember × String × FieldTypeInfo)) : List RustImplItem :=
  let skipUnknownBlk : RustBlock := .mk [retNoneIfNot (.method (.var "cur") "skip_unknown_env" [.var "__ct_eoff"])] none
  let curTy := .ref none true (decodeCursorTy (if borrows then some "a" else none))
  let decIntoParams : List RustParam :=
    [ { name := "cur", ty := curTy },
      { name := "off", ty := RustTy.usize },
      { name := "__ct_out", ty := .ref none true RustTy.selfTy } ]
  let decAtParams : List RustParam :=
    [ { name := "cur", ty := curTy }, { name := "off", ty := RustTy.usize } ]
  let hdrStep :=
    [ letVar "__ct_envs" (.var "__ct_ool"),
      letVar "__ct_eb" (.try_ (callPath (codecViewPath "vec_bytes_present")
        [.var "__ct_msg", .var "off", .unary .refMut (.var "__ct_ool"),
         .pathOf (wirePath "FIDL_ENVELOPE_SIZE"), maxBoundExpr none])),
      letVar "__ct_max" (.binary .div (.method (.var "__ct_eb") "len")
        (.pathOf (wirePath "FIDL_ENVELOPE_SIZE"))) ]
  let heavyCount := (fields.filter (fun (m, _, _) => isHeavyEnvelopeMember lib cyclicDecls m.type)).length
  let hasNestedInto := fields.any (fun (m, _, _) => (nestedDecodeIntoType? lib cyclicDecls wrappers summaries cfg m.type).isSome)
  if fields.length ≤ 2 && heavyCount < 2 && !hasNestedInto then
    let dispatchExpr : RustExpr := fields.foldr (fun (m, fn, _) elseBr =>
      let armBody := emitDecodeTableFieldArm lib cyclicDecls wrappers summaries cfg "cur"
        m.type fn "__ct_env" "__ct_eoff"
      .if_ (.binary .eq (.var "__ct_ord") (intLit m.ordinal)) (.mk armBody none) (some elseBr))
      (.block skipUnknownBlk)
    let loopBody : RustBlock := .mk [
        letVar "__ct_env" (.try_ (.method (.var "cur") "table_envelope" [.var "__ct_eoff"])),
        ifStmt (.unary .not (.method (.var "__ct_env") "is_zero")) [blockStmt dispatchExpr],
        .assign .assign (.var "__ct_eoff")
          (.try_ (.method (.var "__ct_eoff") "checked_add" [.pathOf (wirePath "FIDL_ENVELOPE_SIZE")])),
        .assign .addAssign (.var "__ct_ord") (intLit 1)
      ] none
    let mkLoop : List RustStmt :=
      [ letVar "__ct_eoff" (.var "__ct_envs") true (some RustTy.usize),
        letVar "__ct_ord" (intLit 1) true (some RustTy.usize),
        .while_ (.binary .le (.var "__ct_ord") (.var "__ct_max")) loopBody ]
    let decAtBody : RustBlock := .mk
      [ letVar "__ct_out" (RustExpr.some_ (.pathOf (RustPath.plainAssoc "Self" ["EMPTY"])))
          true (some (RustTy.option RustTy.selfTy)),
        ifLetSomeStmt "__ct_ref" (.unary .refMut (.var "__ct_out"))
          [ ifStmt (.method (callPath (RustPath.plainAssoc "Self" ["decode_into"])
              [.var "cur", .var "off", .var "__ct_ref"]) "is_none")
              [.assign .assign (.var "__ct_out") RustExpr.none_] ] ]
      (some (.var "__ct_out"))
    [ mkCodecFn .pubCrate "decode_into" decIntoParams (RustTy.option .unit)
        (.mk (emitCurOolStep "cur" hdrStep ++ mkLoop) (some (RustExpr.some_ RustExpr.unit))),
      mkCodecFn .pubCrate "decode_at" decAtParams (RustTy.option RustTy.selfTy) decAtBody ]
  else
    let hasOol := fields.any (fun (m, _, _) => m.type.shape.inlineSize > 4)
    let claimHelper : List RustImplItem := if hasOol then [mkClaimOolEnvFn curTy] else []
    let chunks := envelopeDecodeChunks fields (fun (m, _, _) => isHeavyEnvelopeMember lib cyclicDecls m.type)
    let chunkFns : List RustImplItem := (chunks.zipIdx).map (fun (ch, idx) =>
      let dispatchExpr : RustExpr := ch.foldr (fun (m, fn, _) elseBr =>
        if isOpaqueHandleBearingField lib cyclicDecls wrappers summaries cfg m.type then
          .if_ (.binary .eq (.var "__ct_ord") (intLit m.ordinal))
            (.mk [.comment opaqueHandleRejectComment] (some RustExpr.none_))
            (some elseBr)
        else
          let armBody := emitDecodeTableFieldArm lib cyclicDecls wrappers summaries cfg "cur"
            m.type fn "__ct_env" "__ct_eoff" (useClaimHelper := true)
          .if_ (.binary .eq (.var "__ct_ord") (intLit m.ordinal))
            (.mk armBody (some (RustExpr.some_ (.lit (.bool true)))))
            (some elseBr))
        (.block (.mk [] (some (RustExpr.some_ (.lit (.bool false))))))
      mkCodecFn .priv s!"decode_chunk_{idx}"
        [ { name := "cur", ty := curTy },
          { name := "__ct_ord", ty := RustTy.usize },
          { name := "__ct_eoff", ty := RustTy.usize },
          { name := "__ct_env", ty := RustTy.named (codecViewPath "TableEnvelope") },
          { name := "__ct_out", ty := .ref none true RustTy.selfTy } ]
        (RustTy.option RustTy.bool)
        (.mk [] (some dispatchExpr)))
    let hdrFn : RustImplItem :=
      mkCodecFn .priv "decode_arm_hdr"
        [ { name := "cur", ty := curTy },
          { name := "off", ty := RustTy.usize },
          { name := "__ct_out_max", ty := .ref none true RustTy.usize } ]
        (RustTy.option RustTy.usize)
        (.mk (emitCurOolStep "cur" hdrStep ++
              [.assign .assign (.unary .deref (.var "__ct_out_max")) (.var "__ct_max")])
          (some (RustExpr.some_ (.var "__ct_envs"))))
    let notMatchedCond := andChain ((List.range chunks.length).map (fun idx =>
      .unary .not (.try_ (callPath (RustPath.plainAssoc "Self" [s!"decode_chunk_{idx}"])
        [.var "cur", .var "__ct_ord", .var "__ct_eoff", .var "__ct_env", .var "__ct_out"]))))
    let entryFn : RustImplItem :=
      mkCodecFn .priv "decode_arm_entry"
        [ { name := "cur", ty := curTy },
          { name := "__ct_ord", ty := RustTy.usize },
          { name := "__ct_eoff", ty := RustTy.usize },
          { name := "__ct_out", ty := .ref none true RustTy.selfTy } ]
        (RustTy.option .unit)
        (.mk [
          letVar "__ct_env" (.try_ (.method (.var "cur") "table_envelope" [.var "__ct_eoff"])),
          ifStmt (.unary .not (.method (.var "__ct_env") "is_zero"))
            [.expr (.if_ notMatchedCond skipUnknownBlk none) false]
        ] (some (RustExpr.some_ RustExpr.unit)))
    let loopBody : RustBlock := .mk [
        tryStmt (callPath (RustPath.plainAssoc "Self" ["decode_arm_entry"])
          [.var "cur", .var "__ct_ord", .var "__ct_eoff", .var "__ct_out"]),
        .assign .assign (.var "__ct_eoff")
          (.try_ (.method (.var "__ct_eoff") "checked_add" [.pathOf (wirePath "FIDL_ENVELOPE_SIZE")])),
        .assign .addAssign (.var "__ct_ord") (intLit 1)
      ] none
    let decIntoBody : RustBlock := .mk [
        letVar "__ct_max" (intLit 0) true (some RustTy.usize),
        letVar "__ct_eoff"
          (.try_ (callPath (RustPath.plainAssoc "Self" ["decode_arm_hdr"])
            [.var "cur", .var "off", .unary .refMut (.var "__ct_max")])) true (some RustTy.usize),
        letVar "__ct_ord" (intLit 1) true (some RustTy.usize),
        .while_ (.binary .le (.var "__ct_ord") (.var "__ct_max")) loopBody
      ] (some (RustExpr.some_ RustExpr.unit))
    let decAtBody : RustBlock := .mk
      [ letVar "__ct_out" (RustExpr.some_ (.pathOf (RustPath.plainAssoc "Self" ["EMPTY"])))
          true (some (RustTy.option RustTy.selfTy)),
        ifLetSomeStmt "__ct_ref" (.unary .refMut (.var "__ct_out"))
          [ ifStmt (.method (callPath (RustPath.plainAssoc "Self" ["decode_into"])
              [.var "cur", .var "off", .var "__ct_ref"]) "is_none")
              [.assign .assign (.var "__ct_out") RustExpr.none_] ] ]
      (some (.var "__ct_out"))
    claimHelper ++ chunkFns ++ [
      hdrFn,
      entryFn,
      mkCodecFn .pubCrate "decode_into" decIntoParams (RustTy.option .unit) decIntoBody,
      mkCodecFn .pubCrate "decode_at" decAtParams (RustTy.option RustTy.selfTy) decAtBody
    ]

private def tableFieldBorrowsByRef (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (t : IrType) : Bool :=
  match t with
  | .vector (.primitive "uint8" _) _ _ _ => false
  | .vector _ _ false _ => true
  | .identifier n false _ =>
    match lookupFullDecl lib n with
    | some (.struct s) => isEmittableStruct cyclicDecls wrappers s
    | some (.table tb) => isEmittableTable cyclicDecls tb
    | some (.union u) => isEmittableUnion cyclicDecls u
    | _ => false
  | _ => false

/-- Emit `encode_at` + `decode_at` (+ `decode_into`, chunked `decode_chunk_*`, optional `skip_at`)
    impl methods for a user `table`. -/
def emitTableCodecMethods (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (needSkip : Bool)
    (tb : IrTable) : List RustImplItem :=
  let members := tb.members.mergeSort (fun a b => a.ordinal < b.ordinal)
  let fields := members.map (fun m =>
    (m, fieldIdent m.name, classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel m.type))
  let borrows := fields.any (fun (_, _, fi) => fi.borrows)
  let hasHandles := tb.resource || tb.shape.maxHandles > 0 || fields.any (fun (_, _, fi) => fi.hasHandles)
  let maxOrdStmts : List RustStmt :=
    letVar "__ct_max" (intLit 0) true (some RustTy.usize) ::
    fields.map (fun (m, fn, _) =>
      ifStmt (.method (.field (.var "self") fn) "is_some")
        [.assign .assign (.var "__ct_max") (intLit m.ordinal)])
  let fieldEncStmts : List RustStmt := fields.map (fun (m, fn, fi) =>
    let scr :=
      if fi.hasHandles then .method (.field (.var "self") fn) "take"
      else if tableFieldBorrowsByRef lib cyclicDecls wrappers m.type then
        .method (.field (.var "self") fn) "as_ref"
      else .field (.var "self") fn
    ifLetSomeStmt "__ct_fv" scr
      (emitEncodeEnvelope lib cyclicDecls wrappers summaries cfg hasHandles m.type
        (offAddRes (.var "__ct_envs") ((m.ordinal - 1) * 8)) (.var "__ct_fv"))
      fi.hasHandles)
  let encBody : RustBlock := .mk (maxOrdStmts ++ [
      retErrIfNot (callPath (codecEncPath "write_vec_header")
        [.var "buf", .var "off", .var "__ct_max", .lit (.bool true)]) "BUFFER_TOO_SMALL",
      ifStmt (.binary .eq (.var "__ct_max") (intLit 0))
        [exprStmt (.return_ (some (RustExpr.ok RustExpr.unit)))],
      letVar "__ct_envs" (.unary .deref (.var "ool")),
      letVar "__ct_ebytes" (okOrStatus (.method (.var "__ct_max") "checked_mul"
        [.pathOf (wirePath "FIDL_ENVELOPE_SIZE")]) "OUT_OF_RANGE"),
      retErrIf (.binary .or (.binary .gt (.var "__ct_envs") (.method (.var "buf") "len"))
        (.binary .gt (.var "__ct_ebytes") (.binary .sub (.method (.var "buf") "len") (.var "__ct_envs"))))
        "BUFFER_TOO_SMALL",
      retErrIfNot (callPath (codecEncPath "zero_range") [.var "buf", .var "__ct_envs", .var "__ct_ebytes"])
        "BUFFER_TOO_SMALL",
      .assign .assign (.unary .deref (.var "ool")) (.binary .add (.var "__ct_envs") (.var "__ct_ebytes"))
    ] ++ fieldEncStmts) (some (RustExpr.ok RustExpr.unit))
  let skipItems : List RustImplItem :=
    if !needSkip then []
    else [mkSkipFn [
      letVar "__sk_envs" (.unary .deref (.var "ool")),
      letVar "__sk_hdr" (.try_ (callPath (codecViewPath "vec_view")
        [.var "msg", .var "off", .var "ool", .pathOf (wirePath "FIDL_ENVELOPE_SIZE"), maxBoundExpr none])),
      letVar "__sk_max" (.method (.var "__sk_hdr") "len"),
      letVar "__sk_i" (intLit 0) true (some RustTy.usize),
      .while_ (.binary .lt (.var "__sk_i") (.var "__sk_max")) (.mk [
        letVar "__sk_eo" (.try_ (.method (.var "__sk_envs") "checked_add"
          [.try_ (.method (.var "__sk_i") "checked_mul" [.pathOf (wirePath "FIDL_ENVELOPE_SIZE")])])),
        letVar "__sk_ev" (.try_ (callPath (codecViewPath "table_envelope") [.var "msg", .var "__sk_eo"])),
        ifStmt (.unary .not (.method (.var "__sk_ev") "is_zero")) [
          .assign .addAssign (.unary .deref (.var "hcount")) (.cast (.field (.var "__sk_ev") "num_handles") RustTy.usize),
          ifStmt (.method (.var "__sk_ev") "is_out_of_line") [
            letVar "__sk_no" (.try_ (.method (.unary .deref (.var "ool")) "checked_add"
              [.cast (.field (.var "__sk_ev") "bytes_or_inline") RustTy.usize])),
            retNoneIf (.binary .gt (.var "__sk_no") (.method (.var "msg") "len")),
            .assign .assign (.unary .deref (.var "ool")) (.var "__sk_no")
          ]
        ],
        .assign .addAssign (.var "__sk_i") (intLit 1)
      ] none)
    ]]
  [ mkCodecFn .pubCrate "encode_at" (codecEncodeParams hasHandles) unitResultTy encBody
      (if hasHandles then .refMut none else .ref none) ] ++
  emitTableDecodeMethods lib cyclicDecls wrappers summaries cfg borrows fields ++
  skipItems

private def emitUnionDecodeMethods (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (borrows withUnknown : Bool)
    (unknownName : String) (variants : List (IrUnionMember × String × FieldTypeInfo)) :
    List RustImplItem :=
  let curTy := .ref none true (decodeCursorTy (if borrows then some "a" else none))
  let decAtParams : List RustParam :=
    [ { name := "cur", ty := curTy }, { name := "off", ty := RustTy.usize } ]
  let tagPrelude : List RustStmt :=
    [ letVar "__ct_tag" (.try_ (.method (.var "cur") "union_tag" [.var "off"])),
      retNoneIf (.method (.var "__ct_tag") "is_absent"),
      letVar "__ct_eoff" (offAddOpt (.var "off") 8),
      letVar "__ct_env" (.field (.var "__ct_tag") "envelope") ]
  if variants.length ≤ 2 then
    let unknownDecBlk : RustBlock :=
      if withUnknown then
        .mk [retNoneIfNot (.method (.var "cur") "skip_unknown_env" [.var "__ct_eoff"])]
          (some (RustExpr.some_ (.structLit (RustPath.plainAssoc "Self" [unknownName])
            [("ordinal", some (.field (.var "__ct_tag") "ordinal"))] none)))
      else .mk [] (some RustExpr.none_)
    let decChain : RustExpr := variants.foldr (fun (m, vn, _) elseBr =>
      if isOpaqueHandleBearingField lib cyclicDecls wrappers summaries cfg m.type then
        .if_ (.binary .eq (.field (.var "__ct_tag") "ordinal") (intLit m.ordinal (some "u64")))
          (.mk [.comment opaqueHandleRejectComment] (some RustExpr.none_))
          (some elseBr)
      else
        let armStmts := emitDecodeEnvelope lib cyclicDecls wrappers summaries cfg "cur" m.type
          "__ct_env" "__ct_eoff" "__ct_uv"
        .if_ (.binary .eq (.field (.var "__ct_tag") "ordinal") (intLit m.ordinal (some "u64")))
          (.mk armStmts (some (RustExpr.some_ (callPath (RustPath.plainAssoc "Self" [vn]) [.var "__ct_uv"]))))
          (some elseBr)) (.block unknownDecBlk)
    [ mkCodecFn .pubCrate "decode_at" decAtParams (RustTy.option RustTy.selfTy)
        (.mk tagPrelude (some decChain)) ]
  else
    let hasOol := variants.any (fun (m, _, _) => m.type.shape.inlineSize > 4)
    let claimHelper : List RustImplItem := if hasOol then [mkClaimOolEnvFn curTy] else []
    let initHelpers : List RustImplItem := variants.filterMap (fun (m, vn, _) =>
      if m.type.shape.inlineSize <= 4 then none
      else match nestedDecodeIntoType? lib cyclicDecls wrappers summaries cfg m.type with
      | none => none
      | some innerRs =>
        some (mkCodecFn .priv s!"init_arm_{m.ordinal}"
          [{ name := "__ct_out", ty := .ref none true (RustTy.option RustTy.selfTy) }]
          .unit
          (.mk [.assign .assign (.unary .deref (.var "__ct_out"))
            (RustExpr.some_ (callPath (RustPath.plainAssoc "Self" [vn])
              [.pathOf (RustPath.plainAssoc innerRs ["EMPTY"])]))] none)))
    let chunks := envelopeDecodeChunks variants (fun (m, _, _) => isHeavyEnvelopeMember lib cyclicDecls m.type)
    let chunkFns : List RustImplItem := (chunks.zipIdx).map (fun (ch, idx) =>
      let dispatchExpr : RustExpr := ch.foldr (fun (m, vn, _) elseBr =>
        if isOpaqueHandleBearingField lib cyclicDecls wrappers summaries cfg m.type then
          .if_ (.binary .eq (.var "__ct_ord") (intLit m.ordinal (some "u64")))
            (.mk [.comment opaqueHandleRejectComment] (some RustExpr.none_))
            (some elseBr)
        else
          let armStmts : List RustStmt :=
            match (if m.type.shape.inlineSize > 4 then nestedDecodeIntoType? lib cyclicDecls wrappers summaries cfg m.type else none) with
            | some innerRs =>
              emitClaimEnvOolStmts "cur" "__ct_env" (al8 m.type.shape.inlineSize) true ++
              [ exprStmt (callPath (RustPath.plainAssoc "Self" [s!"init_arm_{m.ordinal}"]) [.var "__ct_out"]),
                .expr (.ifLet (.tupleStruct (RustPath.plain "Some")
                    [.tupleStruct (RustPath.plainAssoc "Self" [vn]) [.ident "__ct_inner" false]])
                  (.var "__ct_out")
                  (.mk [tryStmt (callPath (RustPath.plainAssoc innerRs ["decode_into"])
                    [.var "cur", .var "__ct_voff", .var "__ct_inner"])] none) none) false,
                retNoneIfNot (.method (.var "cur") "verify_env_ool_exact" [.var "__ct_voff", .var "__ct_eoff"]) ]
            | none =>
              emitDecodeEnvelope lib cyclicDecls wrappers summaries cfg "cur" m.type
                "__ct_env" "__ct_eoff" "__ct_uv" (useClaimHelper := true) ++
              [ .assign .assign (.unary .deref (.var "__ct_out"))
                  (RustExpr.some_ (callPath (RustPath.plainAssoc "Self" [vn]) [.var "__ct_uv"])) ]
          .if_ (.binary .eq (.var "__ct_ord") (intLit m.ordinal (some "u64")))
            (.mk armStmts (some (RustExpr.some_ (.lit (.bool true)))))
            (some elseBr))
        (.block (.mk [] (some (RustExpr.some_ (.lit (.bool false))))))
      mkCodecFn .priv s!"decode_chunk_{idx}"
        [ { name := "cur", ty := curTy },
          { name := "__ct_ord", ty := RustTy.u64 },
          { name := "__ct_eoff", ty := RustTy.usize },
          { name := "__ct_env", ty := RustTy.named (codecViewPath "TableEnvelope") },
          { name := "__ct_out", ty := .ref none true (RustTy.option RustTy.selfTy) } ]
        (RustTy.option RustTy.bool)
        (.mk [] (some dispatchExpr)))
    let notMatchedCond := andChain ((List.range chunks.length).map (fun idx =>
      .unary .not (.try_ (callPath (RustPath.plainAssoc "Self" [s!"decode_chunk_{idx}"])
        [.var "cur", .field (.var "__ct_tag") "ordinal", .var "__ct_eoff", .var "__ct_env",
         .var "__ct_out"]))))
    let onUnknown : List RustStmt :=
      if withUnknown then
        [ ifStmt notMatchedCond [
            retNoneIfNot (.method (.var "cur") "skip_unknown_env" [.var "__ct_eoff"]),
            .assign .assign (.unary .deref (.var "__ct_out"))
              (RustExpr.some_ (.structLit (RustPath.plainAssoc "Self" [unknownName])
                [("ordinal", some (.field (.var "__ct_tag") "ordinal"))] none))
          ] ]
      else
        [ retNoneIf notMatchedCond ]
    let decIntoFn : RustImplItem :=
      mkCodecFn .priv "decode_into"
        [ { name := "cur", ty := curTy },
          { name := "off", ty := RustTy.usize },
          { name := "__ct_out", ty := .ref none true (RustTy.option RustTy.selfTy) } ]
        (RustTy.option .unit)
        (.mk (tagPrelude ++ onUnknown) (some (RustExpr.some_ RustExpr.unit)))
    let decBody : RustBlock := .mk
      [ letVar "__ct_out" RustExpr.none_ true (some (RustTy.option RustTy.selfTy)),
        ifStmt (.method (callPath (RustPath.plainAssoc "Self" ["decode_into"])
            [.var "cur", .var "off", .unary .refMut (.var "__ct_out")]) "is_none")
          [.assign .assign (.var "__ct_out") RustExpr.none_] ]
      (some (.var "__ct_out"))
    claimHelper ++ initHelpers ++ chunkFns ++ [
      decIntoFn,
      mkCodecFn .pubCrate "decode_at" decAtParams (RustTy.option RustTy.selfTy) decBody
    ]

/-- Emit inherent `encode_at` + `decode_at` (+ chunked `decode_chunk_*`, optional `skip_at`)
    impl items for a user `union`. -/
def emitUnionCodecItems (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (summaries : List (String × DeclSummary)) (cfg : TypesConfig) (needSkip : Bool)
    (u : IrUnion) : List RustItem :=
  let rsName := typeIdent u.name
  let members := u.members.mergeSort (fun a b => a.ordinal < b.ordinal)
  let variants := members.map (fun m =>
    (m, variantIdent m.name, classifyFieldTypeWith lib cyclicDecls wrappers summaries cfg typeFuel m.type))
  let borrows := variants.any (fun (_, _, fi) => fi.borrows)
  let hasHandles := u.resource || u.shape.maxHandles > 0 || variants.any (fun (_, _, fi) => fi.hasHandles)
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  let selfTy := RustTy.named (RustPath.plain rsName) (if borrows then [.lifetime "a"] else [])
  let withUnknown := (cfg.includeUnknownVariants || u.members.isEmpty) && !u.strict
  let unknownName := if variants.any (fun (_, vn, _) => vn == "Unknown") then "UnknownOrdinal" else "Unknown"
  let encArms : List RustMatchArm :=
    variants.map (fun (m, vn, fi) =>
      let sz := m.type.shape.inlineSize
      let trackH := hasHandles && fi.hasHandles
      let hBefore := if trackH then [letVar "__ct_hb" (.unary .deref (.var "hcount"))] else []
      let envH : RustExpr :=
        if trackH then .cast (.binary .sub (.unary .deref (.var "hcount")) (.var "__ct_hb")) RustTy.u16
        else intLit 0 (some "u16")
      let armStmts : List RustStmt :=
        if !isEncodableFieldType lib cyclicDecls wrappers summaries cfg typeFuel m.type then
          [retErr "NOT_SUPPORTED"]
        else if sz <= 4 then
          let envOff := offAddRes (.var "off") 8
          [retErrIfNot (callPath (codecEncPath "write_u32") [.var "buf", envOff, intLit 0]) "BUFFER_TOO_SMALL"] ++
          hBefore ++
          emitEncodeFieldStmts lib cyclicDecls wrappers summaries cfg typeFuel m.type envOff (.var "__ct_uv") ++
          [ letVar "__ct_iv" (okOrStatus (callPath (codecViewPath "u32_at") [.var "buf", envOff]) "BUFFER_TOO_SMALL"),
            retErrIfNot (callPath (codecEncPath "write_union_inline")
              [.var "buf", .var "off", intLit m.ordinal (some "u64"), .var "__ct_iv", envH]) "BUFFER_TOO_SMALL" ]
        else
          emitOolEnvelopeBodyStmts (al8 sz) hBefore
            (emitEncodeFieldStmts lib cyclicDecls wrappers summaries cfg typeFuel m.type (.var "__ct_boff") (.var "__ct_uv")) ++
          [ retErrIfNot (callPath (codecEncPath "write_union_ool")
              [.var "buf", .var "off", intLit m.ordinal (some "u64"), .var "__ct_eb", envH]) "BUFFER_TOO_SMALL" ]
      .mk (.tupleStruct (RustPath.plainAssoc "Self" [vn]) [.ident "__ct_uv" hasHandles])
        none (.block (.mk armStmts (some (RustExpr.ok RustExpr.unit))))) ++
    (if withUnknown then
      [.mk (.structPat (RustPath.plainAssoc "Self" [unknownName]) [] true)
        none (statusErr "NOT_SUPPORTED")]
     else [])
  let encScr := if hasHandles then .var "self" else .unary .deref (.var "self")
  let skipItems : List RustImplItem :=
    if !needSkip then []
    else [mkSkipFn [
      letVar "__sk_tag" (.try_ (callPath (codecViewPath "union_tag") [.var "msg", .var "off"])),
      ifStmt (.unary .not (.method (.var "__sk_tag") "is_absent")) [
        letVar "__sk_ev" (.field (.var "__sk_tag") "envelope"),
        .assign .addAssign (.unary .deref (.var "hcount")) (.cast (.field (.var "__sk_ev") "num_handles") RustTy.usize),
        ifStmt (.method (.var "__sk_ev") "is_out_of_line") [
          letVar "__sk_no" (.try_ (.method (.unary .deref (.var "ool")) "checked_add"
            [.cast (.field (.var "__sk_ev") "bytes_or_inline") RustTy.usize])),
          retNoneIf (.binary .gt (.var "__sk_no") (.method (.var "msg") "len")),
          .assign .assign (.unary .deref (.var "ool")) (.var "__sk_no")
        ]
      ]
    ]]
  [ .impl_ {
      generics := generics
      selfTy := selfTy
      items := [
        mkCodecFn .pubCrate "encode_at" (codecEncodeParams hasHandles) unitResultTy
          (.mk [] (some (.match_ encScr encArms)))
          (if hasHandles then .value true else .ref none)
      ] ++
      emitUnionDecodeMethods lib cyclicDecls wrappers summaries cfg borrows withUnknown unknownName variants ++
      skipItems
    } ]

end FidlgenCurry.Codegen.Rust.Facets.Types
