-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.facets.async_client.Plan

/-!
# Architecture-Neutral Rust AST Facet: Non-Blocking `AsyncProxy` (`AsyncClient`)

Structured AST-based Rust code generator for non-blocking `#![no_std]`, `#![forbid(unsafe_code)]`
FIDL v2 async client proxies (`<Proto>AsyncProxy`), built over shared `SdkPaths`, `Builders`,
and `IrAnalysis`.
-/

open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Lower (validateLayoutHints lowerIrToSchema)
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis
open Sdk.Vx.Tcb.Fidl.Schema

namespace FidlgenCurry.Codegen.Rust.Facets.AsyncClient

/-! ### Concise Local AST Combinators -/

private def pWireValidateResp : RustPath := RustPath.qual ["wire"] "validate_response"
private def futTy : RustTy := RustTy.named (RustPath.plain "AsyncResponseFuture")

private def param (name : String) (ty : RustTy) : RustParam := { name := name, ty := ty }

private def mkFn (name : String) (params : List RustParam) (retTy : RustTy) (body : RustBlock)
    (vis : RustVis := .pub) (attrs : List RustAttr := []) (doc : List String := [])
    (selfParam : RustSelfParam := .none) (generics : List RustGenericParam := [])
    (isConst : Bool := false) : RustFn :=
  { doc := doc, attrs := attrs, vis := vis, isConst := isConst, name := name,
    generics := generics, selfParam := selfParam, params := params, retTy := some retTy, body := body }

private def subsliceStmt (dstVar : String) (srcExpr endExpr : RustExpr) (errSt : String)
    (mutSlice : Bool := false) : RustStmt :=
  letVar dstVar
    (okOrStatus (.method srcExpr (if mutSlice then "get_mut" else "get")
      [.range none (some endExpr) false]) errSt)

private def handleArrStmt (varName constName : String) (elemTy : RustTy) (n : Nat) : RustStmt :=
  letVar varName (.arrayRepeat (.var constName) (intLit n)) true (some (.array elemTy (toString n)))

/-! ### Rust Type Builders -/

def AsyncTy.paramRustTy : AsyncTy → RustTy
  | .prim p => primToRustTy p
  | .enumTy _ rs _ _ | .bitsTy _ rs _ _ _ => RustTy.named (RustPath.plain rs)
  | .handle hk nullable _ _ => hk.rustTy nullable
  | .string _ n => wrapOptTy n (RustTy.strRef none)
  | .bytes _ n => wrapOptTy n (RustTy.byteSlice none false)
  | .boolVec _ n => wrapOptTy n (.ref none false (.slice RustTy.bool))
  | .scalarVec elem _ n => wrapOptTy n (.ref none false (.slice (primToRustTy elem)))
  | .stringVec _ elemNull _ n => wrapOptTy n (.ref none false (.slice (wrapOptTy elemNull (RustTy.strRef none))))
  | .structVec _ rs _ borrows _ n =>
    wrapOptTy n (.ref none false (.slice (RustTy.named (RustPath.plain rs) (if borrows then [.lifetime "_"] else []))))
  | .tableTy _ rs borrows hasH _ _ =>
    let base := RustTy.named (RustPath.plain rs) (if borrows then [.lifetime "_"] else [])
    if hasH then base else .ref none false base
  | .unionTy _ rs borrows _ _ _ =>
    RustTy.named (RustPath.plain rs) (if borrows then [.lifetime "_"] else [])
  | .raw => RustTy.byteSlice none false

def AsyncTy.respRustTy (fieldName : String) : AsyncTy → RustTy
  | .prim .int32 => if fieldName == "status" then unitResultTy else RustTy.i32
  | .prim p => primToRustTy p
  | .enumTy _ rs _ _ | .bitsTy _ rs _ _ _ => RustTy.named (RustPath.plain rs)
  | .handle hk nullable _ _ => hk.rustTy nullable
  | .string _ n => wrapOptTy n (RustTy.strRef (some "a"))
  | .bytes _ n => wrapOptTy n (RustTy.byteSlice (some "a") false)
  | .boolVec _ n => wrapOptTy n (RustTy.named (vecViewsPath "BoolVec") [.lifetime "a"])
  | .stringVec _ elemNull _ n =>
    wrapOptTy n (RustTy.named (vecViewsPath (if elemNull then "OptStringVec" else "StringVec")) [.lifetime "a"])
  | .tableTy _ rs borrows _ _ _ | .unionTy _ rs borrows _ _ _ =>
    RustTy.named (RustPath.plain rs) (if borrows then [.lifetime "a"] else [])
  | .scalarVec _ _ _ | .structVec .. | .raw =>
    RustTy.named (RustPath.plain "EncodedResponse") [.lifetime "a"]

def AsyncTy.errRustTy : AsyncTy → RustTy
  | .prim .int32 => statusTy
  | other => other.respRustTy ""

private def fieldsTupleRustTy : List AsyncField → RustTy
  | [] => .unit
  | [f] => f.ty.respRustTy f.fidlName
  | fs => .tuple (fs.map (fun f => f.ty.respRustTy f.fidlName))

def AsyncRespPlan.okRustTy : AsyncRespPlan → RustTy
  | .empty => .unit
  | .fields fs _ _ _ | .flexibleOk fs _ _ _ _ => fieldsTupleRustTy fs
  | .resultUnion aliasName okFs _ _ errTy _ _ _ _ _ =>
    let borrows := okFs.any (·.ty.borrows) || errTy.borrows
    RustTy.named (RustPath.plain aliasName) (if borrows then [.lifetime "a"] else [])
  | .resultUnionRawOk errTy .. =>
    RustTy.result (RustTy.named (RustPath.plain "EncodedResponse") [.lifetime "a"]) errTy.errRustTy
  | .raw _ => RustTy.named (RustPath.plain "EncodedResponse") [.lifetime "a"]

/-! ### Safe `vx_fidl_codec` Statement Builders (`EncodeCursor` & `DecodeCursor`) -/

private def handleFromNullableExpr (hk : RustHandleKind) (raw : RustExpr) : RustExpr :=
  match hk with
  | .generic => .try_ (callPath (zxPath "Handle" ["try_from"]) [raw])
  | _ => hk.fromNullableTypedExpr raw

private def writePrimStmt (p : FidlPrimType) (offExpr valExpr : RustExpr) : RustStmt :=
  let call (m : String) (e : RustExpr) := retErrIfNot (.method (.var "cur") m [offExpr, e]) "BUFFER_TOO_SMALL"
  match p with
  | .bool => call "write_bool" valExpr
  | .uint8 => call "write_u8" valExpr | .int8 => call "write_u8" (.cast valExpr RustTy.u8)
  | .uint16 => call "write_u16" valExpr | .int16 => call "write_u16" (.cast valExpr RustTy.u16)
  | .uint32 => call "write_u32" valExpr | .int32 => call "write_u32" (.cast valExpr RustTy.u32)
  | .uint64 => call "write_u64" valExpr | .int64 => call "write_u64" (.cast valExpr RustTy.u64)
  | .float32 => call "write_u32" (.method valExpr "to_bits")
  | .float64 => call "write_u64" (.method valExpr "to_bits")

/-- Emit safe `EncodeCursor` statements encoding `f` at offset `16 + f.offset`. -/
private def emitEncodeFieldStmts (f : AsyncField) : List RustStmt :=
  let off := intLit (16 + f.offset)
  let val := RustExpr.var f.ident
  let optCurTry (nullable : Bool) (patVar meth : String) (mkArgs : RustExpr → List RustExpr) : List RustStmt :=
    wrapNullableStmts nullable patVar val (fun v => [tryStmt (.method (.var "cur") meth (mkArgs v))])
  match f.ty with
  | .prim p => [writePrimStmt p off val]
  | .enumTy _ _ p _ => [writePrimStmt p off (.method val "into_raw")]
  | .bitsTy _ _ p strict mask =>
    strictBitsCheckStmts strict p mask (.field val "0") ++ [writePrimStmt p off (.field val "0")]
  | .handle .generic true _ _ => [tryStmt (.method (.var "cur") "write_handle" [off, val])]
  | .handle hk nullable _ _ =>
    optCurTry nullable "h" "write_handle" (fun v => [off, hk.toNullableExpr v])
  | .string maxLen nullable =>
    optCurTry nullable "sv" "write_str" (fun v => [off, v, maxMsgBoundExpr maxLen])
  | .bytes maxLen nullable =>
    optCurTry nullable "bv" "write_u8_vec" (fun v => [off, v, maxMsgBoundExpr maxLen])
  | .boolVec maxLen nullable =>
    optCurTry nullable "vv" "write_bool_vec" (fun v => [off, v, maxMsgBoundExpr maxLen])
  | .scalarVec _ maxLen nullable =>
    optCurTry nullable "vv" "write_vec" (fun v => [off, v, maxMsgBoundExpr maxLen])
  | .stringVec elemMax elemNull maxLen nullable =>
    let meth := if elemNull then "write_opt_str_vec" else "write_str_vec"
    optCurTry nullable "vv" meth (fun v => [off, v, maxMsgBoundExpr elemMax, maxMsgBoundExpr maxLen])
  | .structVec .. | .tableTy .. | .unionTy .. | .raw => []

/-- Emit safe free-function `vx_fidl_codec::enc::*` statements encoding a leaf value. -/
private def emitRawEncLeafStmts (bufVar handlesExpr : RustExpr) (ty : AsyncTy)
    (offExpr valExpr : RustExpr) : List RustStmt :=
  let oolRef := RustExpr.unary .refMut (.var "ool")
  let optEncTry (nullable : Bool) (patVar fnName : String) (mkArgs : RustExpr → List RustExpr) : List RustStmt :=
    wrapNullableStmts nullable patVar valExpr (fun v => [tryStmt (callPath (codecEncPath fnName) (mkArgs v))])
  match ty with
  | .prim p => [retErrIfNot (callPath (codecEncPath (primEncFnName p)) [bufVar, offExpr, valExpr]) "BUFFER_TOO_SMALL"]
  | .enumTy _ _ p _ =>
    [retErrIfNot (callPath (codecEncPath (primEncFnName p)) [bufVar, offExpr, .method valExpr "into_raw"]) "BUFFER_TOO_SMALL"]
  | .bitsTy _ _ p strict mask =>
    strictBitsCheckStmts strict p mask (.field valExpr "0") ++
    [retErrIfNot (callPath (codecEncPath (primEncFnName p)) [bufVar, offExpr, .field valExpr "0"]) "BUFFER_TOO_SMALL"]
  | .handle .generic true objType rights =>
    [tryStmt (callPath (codecEncPath "write_handle_disposition")
      [bufVar, offExpr, handlesExpr, .unary .refMut (.var "hcount"), valExpr,
       zxObjTypeExpr objType, zxRightsExpr rights])]
  | .handle hk nullable objType rights =>
    optEncTry nullable "h" "write_handle_disposition"
      (fun v => [bufVar, offExpr, handlesExpr, .unary .refMut (.var "hcount"), hk.toNullableExpr v,
                 zxObjTypeExpr objType, zxRightsExpr rights])
  | .string maxLen nullable =>
    optEncTry nullable "sv" "write_str" (fun v => [bufVar, offExpr, oolRef, v, maxMsgBoundExpr maxLen])
  | .bytes maxLen nullable =>
    optEncTry nullable "bv" "write_u8_vec" (fun v => [bufVar, offExpr, oolRef, v, maxMsgBoundExpr maxLen])
  | .boolVec maxLen nullable =>
    optEncTry nullable "vv" "write_bool_vec" (fun v => [bufVar, offExpr, oolRef, v, maxMsgBoundExpr maxLen])
  | .scalarVec _ maxLen nullable =>
    optEncTry nullable "vv" "write_vec" (fun v => [bufVar, offExpr, oolRef, v, maxMsgBoundExpr maxLen])
  | .stringVec elemMax elemNull maxLen nullable =>
    let fnName := if elemNull then "write_opt_str_vec" else "write_str_vec"
    optEncTry nullable "vv" fnName (fun v => [bufVar, offExpr, oolRef, v, maxMsgBoundExpr elemMax, maxMsgBoundExpr maxLen])
  | .structVec .. | .tableTy .. | .unionTy .. | .raw => []

/-- Emit safe free-function `vx_fidl_codec::enc::*` statements encoding `f` at offset `16 + f.offset`. -/
private def emitRawEncFieldStmts (lib : IrLibrary) (bufVar handlesExpr : RustExpr)
    (f : AsyncField) : List RustStmt :=
  let off := intLit (16 + f.offset)
  let val := RustExpr.var f.ident
  let oolRef := RustExpr.unary .refMut (.var "ool")
  match f.ty with
  | .structVec declName _ elemSz _ maxLen nullable =>
    match lib.lookup declName with
    | some (.struct s) =>
      let memStmts := s.members.flatMap (fun m =>
        emitRawEncLeafStmts bufVar handlesExpr (classifyAsyncType lib codecFuel m.type)
          (offPlusExpr (.var "eoff") m.fieldShape.offset) (.field (.var "elem") (fieldIdent m.name)))
      wrapNullableStmts nullable "vv" val (fun v =>
        [ letVar "elems_start" (.try_ (callPath (codecEncPath "alloc_vec_ool")
            [bufVar, off, oolRef, .method v "len", intLit elemSz, maxMsgBoundExpr maxLen])),
          retErrIfNot (callPath (codecEncPath "zero_range")
            [bufVar, .var "elems_start", .binary .mul (.method v "len") (intLit elemSz)]) "BUFFER_TOO_SMALL",
          letVar "vi" (intLit 0) true (some RustTy.usize),
          .while_ (.binary .lt (.var "vi") (.method v "len"))
            (.mk ([ letVar "elem" (okOrStatus (.method v "get" [.var "vi"]) "INVALID_ARGS"),
                    letVar "eoff" (.binary .add (.var "elems_start") (.binary .mul (.var "vi") (intLit elemSz))) ] ++
                  memStmts ++ [.assign .addAssign (.var "vi") (intLit 1)]) none) ])
    | _ => []
  | .tableTy _ _ _ hasH _ _ | .unionTy _ _ _ hasH _ _ =>
    let args := if hasH then [bufVar, off, oolRef, handlesExpr, .unary .refMut (.var "hcount")]
                else [bufVar, off, oolRef]
    [tryStmt (.method val "encode_at" args)]
  | other => emitRawEncLeafStmts bufVar handlesExpr other off val

/-- Emit safe `DecodeCursor` statements decoding one typed value into `varName`. -/
private def emitDecodeValStmts (varName fidlName : String) (ty : AsyncTy) (offExpr : RustExpr) :
    List RustStmt :=
  let bind (rhs : RustExpr) : List RustStmt := [letVar varName rhs]
  match ty with
  | .prim .int32 =>
    let rd := readPrimResultFromCursor "cur" .int32 offExpr
    if fidlName == "status" then bind (callPath (zxPath "Status" ["ok"]) [rd])
    else bind rd
  | .prim p => bind (readPrimResultFromCursor "cur" p offExpr)
  | .enumTy _ rs p strict =>
    let conv := if strict then "from_raw" else "from_raw_allow_unknown"
    let call := callPath (RustPath.plainAssoc rs [conv]) [readPrimResultFromCursor "cur" p offExpr]
    bind (if strict then okOrStatus call "INVALID_ARGS" else call)
  | .bitsTy _ rs p _ _ =>
    bind (callPath (RustPath.plainAssoc rs ["from_bits_retain"]) [readPrimResultFromCursor "cur" p offExpr])
  | .handle hk false objType rights =>
    let rawH := okOrStatus (okOrStatus (.method (.var "cur") "take_handle_checked"
      [offExpr, zxObjTypeExpr objType, zxRightsExpr rights]) "INVALID_ARGS") "INVALID_ARGS"
    bind (handleFromNullableExpr hk rawH)
  | .handle .generic true objType rights =>
    bind (mapOptExpr (okOrStatus (.method (.var "cur") "take_handle_checked"
      [offExpr, zxObjTypeExpr objType, zxRightsExpr rights]) "INVALID_ARGS") "h"
      (.var "h") (callPath (zxPath "NullableHandle" ["invalid"])))
  | .handle hk true objType rights =>
    bind (matchSomeExpr (okOrStatus (.method (.var "cur") "take_handle_checked"
      [offExpr, zxObjTypeExpr objType, zxRightsExpr rights]) "INVALID_ARGS") "h"
      (handleFromNullableExpr hk (.var "h")))
  | .string maxLen nullable =>
    let m := if nullable then "take_str" else "take_str_present"
    bind (okOrStatus (.method (.var "cur") m [offExpr, maxMsgBoundExpr maxLen]) "INVALID_ARGS")
  | .bytes maxLen nullable =>
    let m := if nullable then "take_bytes" else "take_bytes_present"
    bind (okOrStatus (.method (.var "cur") m [offExpr, maxMsgBoundExpr maxLen]) "INVALID_ARGS")
  | .boolVec maxLen false =>
    let raw := okOrStatus (.method (.var "cur") "take_bytes_present" [offExpr, maxMsgBoundExpr maxLen]) "INVALID_ARGS"
    bind (callPath (vecViewsPath "BoolVec" ["from_wire"]) [raw])
  | .boolVec maxLen true =>
    let rawOpt := okOrStatus (.method (.var "cur") "take_bytes" [offExpr, maxMsgBoundExpr maxLen]) "INVALID_ARGS"
    bind (matchSomeExpr rawOpt "b" (callPath (vecViewsPath "BoolVec" ["from_wire"]) [.var "b"]))
  | .stringVec _ elemNull maxLen nullable =>
    let vn := if elemNull then "OptStringVec" else "StringVec"
    let oolVar := s!"{varName}_ool"
    let hdrsVar := s!"{varName}_hdrs"
    let viewArgs := [.method (.var "cur") "msg", offExpr, .unary .refMut (.var oolVar), intLit 16, maxMsgBoundExpr maxLen]
    let mkView (cnt : RustExpr) :=
      callPath (vecViewsPath vn ["from_wire"]) [.method (.var "cur") "msg", .var hdrsVar, .var oolVar, cnt]
    let setup := [letVar oolVar (.method (.var "cur") "ool") true, letVar hdrsVar (.var oolVar)]
    if nullable then
      setup ++
      [ letVar s!"{varName}_opt" (okOrStatus (callPath (codecViewPath "opt_vec_view") viewArgs) "INVALID_ARGS"),
        letVar varName (matchSomeExpr (.var s!"{varName}_opt") "sv" (mkView (.method (.var "sv") "len"))) ]
    else
      setup ++
      [ letVar s!"{varName}_view" (okOrStatus (callPath (codecViewPath "vec_view") viewArgs) "INVALID_ARGS"),
        letVar varName (mkView (.method (.var s!"{varName}_view") "len")) ]
  | .tableTy _ rs _ _ _ _ =>
    [ letVar varName (.pathOf (RustPath.plainAssoc rs ["EMPTY"])) true,
      exprStmt (okOrStatus (callPath (RustPath.plainAssoc rs ["decode_into"])
        [.unary .refMut (.var "cur"), offExpr, .unary .refMut (.var varName)]) "INVALID_ARGS") ]
  | .unionTy _ rs _ _ _ _ =>
    [ letVar varName (okOrStatus (callPath (RustPath.plainAssoc rs ["decode_at"])
        [.unary .refMut (.var "cur"), offExpr]) "INVALID_ARGS") ]
  | .scalarVec _ _ _ | .structVec .. | .raw =>
    bind (.structLit (RustPath.plain "EncodedResponse") [("bytes", some (.method (.var "cur") "msg"))] none)

private def tupleVarsExpr : List AsyncField → RustExpr
  | [] => RustExpr.unit
  | [f] => .var s!"v_{f.ident}"
  | fs => .tuple (fs.map (fun f => .var s!"v_{f.ident}"))

private def fieldMutatesDecodeCursor (ty : AsyncTy) : Bool :=
  match ty with
  | .string _ _ | .bytes _ _ | .boolVec _ _ | .handle .. | .tableTy .. | .unionTy .. => true
  | _ => false

private def emitResultErrStmts (msgExpr handlesExpr : RustExpr)
    (errTy : AsyncTy) (errInline : Bool) (errInlineSz : Nat)
    (guardHandles : Bool := false) : List RustStmt :=
  let errOol := if errInline then 32 else 32 + al8 errInlineSz
  let errBase := if errInline then 24 else 32
  match errTy with
  | .prim .int32 =>
    let readRaw :=
      if guardHandles then okOrCloseHandles (callPath (codecViewPath "u32_at") [msgExpr, intLit errBase]) handlesExpr
      else okOrStatus (callPath (codecViewPath "u32_at") [msgExpr, intLit errBase]) "INVALID_ARGS"
    [ letVar "err_raw" (.cast readRaw RustTy.i32) ] ++
    (if guardHandles then [exprStmt (callPath (fidlServerPath "close_handle_infos") [handlesExpr])] else []) ++
    [ letVar "err_val" (callPath (zxPath "Status" ["err_from_raw"]) [.var "err_raw"]) ]
  | _ =>
    let mkCurExpr :=
      if guardHandles then
        .try_ (callPath (RustPath.plainAssoc "AsyncRespCursorGuard" ["new"]) [msgExpr, handlesExpr, intLit errOol])
      else
        okOrStatus (callPath (codecViewPath "DecodeCursor" ["new"]) [msgExpr, handlesExpr, intLit errOol]) "INVALID_ARGS"
    [ letVar "cur" mkCurExpr (fieldMutatesDecodeCursor errTy) ] ++
    emitDecodeValStmts "err_val" "" errTy (intLit errBase)

private def emitDecodeRespBlock (plan : AsyncRespPlan) (msgExpr handlesExpr : RustExpr)
    (wrapSome : Bool := false) (guardHandles : Bool := false) : RustBlock :=
  let gh := guardHandles && plan.maxHandles > 0
  let cleanup? : Option RustExpr := if gh then some handlesExpr else none
  let wrapOk (e : RustExpr) : RustExpr := RustExpr.ok (if wrapSome then RustExpr.some_ e else e)
  let mkCur (oolStart : Nat) (isMut : Bool) : RustStmt :=
    let initE :=
      if gh then
        .try_ (callPath (RustPath.plainAssoc "AsyncRespCursorGuard" ["new"]) [msgExpr, handlesExpr, intLit oolStart])
      else
        okOrStatus (callPath (codecViewPath "DecodeCursor" ["new"]) [msgExpr, handlesExpr, intLit oolStart]) "INVALID_ARGS"
    letVar "cur" initE isMut
  let tagStmt :=
    let readTag :=
      if gh then okOrCloseHandles (callPath (codecViewPath "union_tag") [msgExpr, intLit 16]) handlesExpr
      else okOrStatus (callPath (codecViewPath "union_tag") [msgExpr, intLit 16]) "INVALID_ARGS"
    letVar "tag" readTag
  let decodeOkArmStmts (okFs : List AsyncField) (okInline : Bool) (okStructInline : Nat) : List RustStmt :=
    if okFs.isEmpty then
      if gh then [exprStmt (callPath (fidlServerPath "close_handle_infos") [handlesExpr])] else []
    else
      let okOol := if okInline then 32 else 32 + al8 okStructInline
      let okBase := if okInline then 24 else 32
      let okMut := okFs.any (fun f => fieldMutatesDecodeCursor f.ty)
      mkCur okOol okMut :: okFs.flatMap (fun f => emitDecodeValStmts s!"v_{f.ident}" f.fidlName f.ty (intLit (okBase + f.offset)))
  let wildErrExpr : RustExpr :=
    if gh then .block (closeHandlesBlock handlesExpr (statusExpr "INVALID_ARGS"))
    else statusErr "INVALID_ARGS"
  match plan with
  | .empty => .mk [] (some (wrapOk RustExpr.unit))
  | .raw maxRH =>
    if maxRH > 0 then
      .mk
        [ .comment "opaque handle-bearing response rejected: handles cannot be attenuated without typed decoding",
          exprStmt (callPath (fidlServerPath "close_handle_infos") [handlesExpr]) ]
        (some (statusErr "NOT_SUPPORTED"))
    else
      .mk [] (some (wrapOk (.structLit (RustPath.plain "EncodedResponse") [("bytes", some msgExpr)] none)))
  | .fields fs inlSz _ _ =>
    let curMut := fs.any (fun f => fieldMutatesDecodeCursor f.ty)
    let fStmts := fs.flatMap (fun f => emitDecodeValStmts s!"v_{f.ident}" f.fidlName f.ty (intLit (16 + f.offset)))
    .mk (mkCur (16 + al8 inlSz) curMut :: fStmts) (some (wrapOk (tupleVarsExpr fs)))
  | .flexibleOk okFs okInline okStructInline _ _ =>
    let okStmts := decodeOkArmStmts okFs okInline okStructInline
    let arms : List RustMatchArm :=
      [ .mk (.lit (.int 1 none)) none (.block (.mk okStmts (some (wrapOk (tupleVarsExpr okFs))))),
        mkFrameworkErrArm msgExpr cleanup?,
        .mk .wild none wildErrExpr ]
    .mk [tagStmt] (some (.match_ (.field (.var "tag") "ordinal") arms))
  | .resultUnion _ okFs okInline okStructInline errTy errInline errInlineSz hasFw _ _ =>
    let okStmts := decodeOkArmStmts okFs okInline okStructInline
    let errStmts := emitResultErrStmts msgExpr handlesExpr errTy errInline errInlineSz gh
    let arms : List RustMatchArm :=
      [ .mk (.lit (.int 1 none)) none (.block (.mk okStmts (some (wrapOk (RustExpr.ok (tupleVarsExpr okFs)))))),
        .mk (.lit (.int 2 none)) none (.block (.mk errStmts (some (wrapOk (RustExpr.err (.var "err_val")))))) ] ++
      (if hasFw then [mkFrameworkErrArm msgExpr cleanup?] else []) ++
      [.mk .wild none wildErrExpr]
    .mk [tagStmt] (some (.match_ (.field (.var "tag") "ordinal") arms))
  | .resultUnionRawOk errTy errInline errInlineSz hasFw _ maxRH =>
    let okArmExpr : RustExpr :=
      if maxRH > 0 then
        .block (.mk
          [ .comment "opaque handle-bearing response rejected: handles cannot be attenuated without typed decoding",
            exprStmt (callPath (fidlServerPath "close_handle_infos") [handlesExpr]) ]
          (some (statusErr "NOT_SUPPORTED")))
      else
        wrapOk (RustExpr.ok (.structLit (RustPath.plain "EncodedResponse") [("bytes", some msgExpr)] none))
    let errStmts := emitResultErrStmts msgExpr handlesExpr errTy errInline errInlineSz gh
    let arms : List RustMatchArm :=
      [ .mk (.lit (.int 1 none)) none okArmExpr,
        .mk (.lit (.int 2 none)) none (.block (.mk errStmts (some (wrapOk (RustExpr.err (.var "err_val")))))) ] ++
      (if hasFw then [mkFrameworkErrArm msgExpr cleanup?] else []) ++
      [.mk .wild none wildErrExpr]
    .mk [tagStmt] (some (.match_ (.field (.var "tag") "ordinal") arms))

/-! ### Shared Support Types & Safe Transport Helpers -/

private def asyncResponseFutureItems : List RustItem :=
  [ .struct_ {
      doc := ["Typed handle representing an in-flight non-blocking two-way FIDL request.",
              "Produced by `start_*` and consumed by `poll_*` on `<Proto>AsyncProxy`."]
      attrs := [RustAttr.curryOpaque, RustAttr.repr ["transparent"], RustAttr.derive ["Copy", "Clone", "PartialEq", "Eq"]]
      vis := .pub, name := "AsyncResponseFuture"
      kind := .named [{ vis := .priv, name := "pending", ty := pendingCallTy }]
    },
    .impl_ {
      selfTy := futTy
      items := [
        .fn_ (mkFn "new" [param "pending" pendingCallTy] RustTy.selfTy
          (.mk [] (some (.structLit (RustPath.plain "Self") [("pending", none)] none)))
          .pub [RustAttr.curryVerified] ["Wrap a [`PendingCall`] returned by [`AsyncClient::send_pending`]."] .none [] true),
        .fn_ (mkFn "pending" [] pendingCallTy (.mk [] (some (.field (.var "self") "pending")))
          .pub [RustAttr.curryVerified] ["Return the underlying [`PendingCall`] descriptor."] (.value false) [] true),
        .fn_ (mkFn "txid" [] RustTy.u32 (.mk [] (some (.method (.field (.field (.var "self") "pending") "txid") "get")))
          .pub [RustAttr.curryVerified] ["Return the non-zero userspace `txid` of this transaction."] (.value false) [] true),
        .fn_ (mkFn "ordinal" [] RustTy.u64 (.mk [] (some (.field (.field (.var "self") "pending") "ordinal")))
          .pub [RustAttr.curryVerified] ["Return the FIDL method ordinal of this transaction."] (.value false) [] true),
        .fn_ (mkFn "arm_wait"
          [param "client" (.ref none false asyncClientTy), param "port" (.ref none false (RustTy.named (zxPath "Port"))), param "key" RustTy.u64]
          unitResultTy
          (.mk [] (some (.method (.var "client") "arm_reply_wait" [.var "port", .var "key"])))
          .pub [RustAttr.curryVerified] ["Arm a one-shot async wait on `port` for this transaction's channel."] (.ref none))
      ]
    } ]

private def privateConstItems (hasReqH hasStackRespH : Bool) : List RustItem :=
  (if hasReqH then [.const_ {
      vis := .priv, name := "EMPTY_HANDLE_DISP", ty := handleDispTy "static",
      value := callPath (zxPath "HandleDisposition" ["move_handle"])
        [callPath (zxPath "NullableHandle" ["invalid"]),
         .pathOf (zxPath "ObjectType" ["NONE"]),
         .pathOf (zxPath "Rights" ["SAME_RIGHTS"])] }] else []) ++
  (if hasStackRespH then [.const_ {
      vis := .priv, name := "EMPTY_HANDLE_INFO", ty := handleInfoTy,
      value := callPath (zxPath "HandleInfo" ["invalid"]) }] else [])

private def validateMsgFn (fnName docStr : String) (expectZeroTxid : Bool) : RustItem :=
  let txidBad := if expectZeroTxid then .binary .ne (.var "msg_txid") (intLit 0) else .binary .eq (.var "msg_txid") (intLit 0)
  .fn_ (mkFn fnName
    [param "buf" (RustTy.byteSlice none false), param "expected_ordinal" RustTy.u64, param "handles" (.ref none false (.slice handleInfoTy))]
    unitResultTy
    (.mk
      [ alignCheckStmt (.var "buf"),
        retErrIf (.binary .lt (.method (.var "buf") "len") (.pathOf (wirePath "FIDL_HEADER_SIZE"))) "INVALID_ARGS",
        letVar "msg_txid" (okOrStatus (callPath (codecViewPath "u32_at") [.var "buf", intLit 0]) "INVALID_ARGS"),
        letVar "msg_ord" (okOrStatus (callPath (codecViewPath "u64_at") [.var "buf", intLit 8]) "INVALID_ARGS"),
        retErrIf (.binary .or txidBad (.binary .ne (.var "msg_ord") (.var "expected_ordinal"))) "INVALID_ARGS" ]
      (some (.match_ (callPath pWireValidateResp [.var "buf", .var "handles"])
        [ .mk (.tupleStruct (RustPath.plain "Some") [.wild]) none (RustExpr.ok RustExpr.unit),
          .mk (.path (RustPath.plain "None")) none (statusErr "INVALID_ARGS") ])))
    .priv [RustAttr.curryVerified] [docStr])

private def sendOnewayHelperFn : RustItem :=
  let limitBad := .binary .or (.binary .gt (.method (.var "buf") "len") maxMsgBytesExpr)
    (.binary .gt (.method (.var "handles") "len") maxMsgHandlesExpr)
  .fn_ (mkFn "send_oneway"
    [param "chan" (.ref none false channelTy), param "ordinal" RustTy.u64, param "flexible" RustTy.bool,
     param "buf" mutByteSliceTy, param "handles" (mutHandleSliceTy "_")]
    unitResultTy
    (.mk
      [ alignCheckStmt (.var "buf"),
        retErrIf (.binary .lt (.method (.var "buf") "len") (.pathOf (wirePath "FIDL_HEADER_SIZE"))) "BUFFER_TOO_SMALL",
        retErrIf limitBad "OUT_OF_RANGE",
        tryStmt (callPath (codecEncPath "write_header") [.var "buf", intLit 0, .var "ordinal", .var "flexible"]) ]
      (some (.method (.var "chan") "write_etc" [.var "buf", .var "handles"])))
    .priv [RustAttr.curryVerified] ["Write a one-way FIDL v2 header (`txid = 0`) into `buf` and send via `Channel::write_etc`."])

private def closeHandlesAndErr (handlesExpr st : RustExpr) : RustBlock :=
  .mk [exprStmt (callPath (fidlServerPath "close_handle_infos") [handlesExpr]),
       exprStmt (.return_ (some (RustExpr.err st)))] none

private def getSliceOrCloseHandles (dst src endE : String) (handlesExpr : RustExpr)
    (isMut : Bool := false) : List RustStmt :=
  let getMethod := if isMut then "get_mut" else "get"
  let lenCall := RustExpr.method (.var "len") endE
  [ .expr (.if_ (.binary .gt lenCall (.method (.var src) "len"))
      (closeHandlesAndErr handlesExpr (statusExpr "INVALID_ARGS")) none) false,
    letVar dst (okOrStatus (.method (.var src) getMethod [.range none (some lenCall) false]) "INVALID_ARGS") ]

private def callTwoWayAsyncHelperFn : RustItem :=
  let hExpr := RustExpr.var "resp_handles"
  .fn_ (mkFn "call_two_way_async"
    [param "client" (.ref none true asyncClientTy), param "ordinal" RustTy.u64, param "flexible" RustTy.bool,
     param "deadline" zxTimeTy,
     param "req" mutByteSliceTy, param "req_handles" (mutHandleSliceTy "_"),
     param "resp" mutByteSliceTy, param "resp_handles" (.ref none true (.slice handleInfoTy)),
     param "out_len" (.ref none true replyLenTy)]
    unitResultTy
    (.mk
      ([ letVar "len" (.try_ (.method (.var "client") "call_may_discard"
           [.var "ordinal", .var "flexible", .var "deadline",
            .var "req", .var "req_handles", .var "resp", hExpr])) ] ++
       getSliceOrCloseHandles "reply" "resp" "byte_len" hExpr ++
       getSliceOrCloseHandles "hslice" "resp_handles" "handle_len" hExpr ++
       [ blockStmt (.ifLet (.tupleStruct (RustPath.plain "Err") [.ident "err" false])
           (.call (.var "validate_reply") [.var "reply", .var "ordinal", .var "hslice"])
           (closeHandlesAndErr hExpr (.var "err")) none),
         .assign .assign (.unary .deref (.var "out_len")) (.var "len") ])
      (some (RustExpr.ok RustExpr.unit)))
    .priv [RustAttr.curryVerified]
    ["Execute a non-blocking two-way FIDL call via `AsyncClient`, validate the reply, and write `out_len`."])

/-- Shared support items (types + compact verified transport helpers) emitted for capabilities
    present across `lib.protocols`. -/
def emitSharedSupportItems (lib : IrLibrary) (emitEncodedResp : Bool := true) : List RustItem :=
  let ms := lib.protocols.flatMap (·.methods)
  let hasOneWay := ms.any (fun m => m.hasRequest && !m.hasResponse)
  let hasTwoWay := ms.any (fun m => m.hasRequest && m.hasResponse)
  let hasEvents := ms.any (fun m => !m.hasRequest && m.hasResponse)
  let reqTypedHasStackH (m : IrMethod) : Bool :=
    m.hasRequest && match planAsyncRequest lib m with | .typed _ h _ _ _ => h > 0 && !needsReqHandlesBuf h | _ => false
  let hasReqH := ms.any reqTypedHasStackH
  let hasStackRespH := lib.protocols.any (fun p => p.methods.any (fun m =>
    m.hasRequest && m.hasResponse &&
      let rp := planAsyncResponse lib p m
      rp.maxHandles > 0 && !rp.needsRespHandles))
  let hasTwoWayRespH := lib.protocols.any (fun p => p.methods.any (fun m =>
    m.hasRequest && m.hasResponse &&
      let rp := planAsyncResponse lib p m
      match rp with
      | .empty | .raw _ => false
      | _ => rp.maxHandles > 0))
  let needsEncodedResp := emitEncodedResp && lib.protocols.any (fun p => p.methods.any (fun m =>
    m.hasResponse &&
      (match planAsyncResponse lib p m with | .raw _ | .resultUnionRawOk .. => true | _ => false) ||
      (match planSplitAsyncResponse lib p m with | .raw _ | .resultUnionRawOk .. => true | _ => false)))
  (if needsEncodedResp then [mkEncodedResponseItem] else []) ++
  (if hasTwoWay then asyncResponseFutureItems else []) ++
  (if hasTwoWayRespH then mkRespCursorGuardItems "AsyncRespCursorGuard" else []) ++
  privateConstItems hasReqH hasStackRespH ++
  (if hasOneWay then [sendOnewayHelperFn] else []) ++
  (if hasTwoWay then
    [validateMsgFn "validate_reply" "Validate a received two-way FIDL reply (`txid != 0`, ordinal, wire payload)." false,
     callTwoWayAsyncHelperFn] else []) ++
  (if hasEvents then
    [validateMsgFn "validate_event" "Validate a received server-to-client FIDL event (`txid == 0`, ordinal, wire payload)." true] else [])

/-! ### Per-Method AST Builders on `impl <Proto>AsyncProxy` -/

private def ordPath (p : IrProtocol) (m : IrMethod) : RustPath :=
  RustPath.qual ["wire"] (ordinalConstName p.name m.name)

private def reqParamsOf (fields : List AsyncField) : List RustParam :=
  fields.map (fun f => param f.ident f.ty.paramRustTy)

private def reqParamsMutOf (fields : List AsyncField) : List RustParam :=
  fields.map (fun f =>
    let isMut := match f.ty with | .tableTy _ _ _ true _ _ => true | _ => false
    { name := f.ident, mutable := isMut, ty := f.ty.paramRustTy })

private def reqCoreParamsOf (fields : List AsyncField) : List RustParam :=
  fields.map (fun f =>
    match f.ty with
    | .tableTy _ _ _ true _ _ => { name := f.ident, ty := .ref none true f.ty.paramRustTy }
    | _ => { name := f.ident, ty := f.ty.paramRustTy })

private def reqCoreArgsOf (fields : List AsyncField) : List RustExpr :=
  fields.map (fun f =>
    match f.ty with
    | .tableTy _ _ _ true _ _ => .unary .refMut (.var f.ident)
    | _ => .var f.ident)

private def emitEncodeRequestBody (lib : IrLibrary) (p : IrProtocol) (m : IrMethod) (inlSz : Nat)
    (fields : List AsyncField) (txidExpr bufVar handlesExpr : RustExpr)
    (bindHandles : Bool := false) : List RustStmt :=
  let inlineEnd := 16 + al8 inlSz
  if fields.any (·.ty.needsRawEnc) then
    let usesOol := fields.any (·.ty.hasOol)
    let usesH := bindHandles || fields.any (·.ty.usesRawHandles)
    let hInit := if usesH then [letVar "hcount" (intLit 0) true (some RustTy.usize)] else []
    let hBind := if bindHandles then [letVar "nhandles" (.var "hcount")] else []
    [ alignCheckStmt bufVar,
      retErrIf (.binary .gt (intLit inlineEnd) (.method bufVar "len")) "BUFFER_TOO_SMALL",
      retErrIfNot (callPath (codecEncPath "zero_range") [bufVar, intLit 0, intLit inlineEnd]) "BUFFER_TOO_SMALL",
      letVar "ool" (intLit inlineEnd) usesOol (some RustTy.usize) ] ++
    hInit ++
    fields.flatMap (emitRawEncFieldStmts lib bufVar handlesExpr) ++
    [ tryStmt (callPath (codecEncPath "write_header") [bufVar, txidExpr, .pathOf (ordPath p m), .lit (.bool (!m.strict))]),
      letVar "nbytes" (.var "ool") ] ++
    hBind ++
    [ retErrIf (.binary .gt (.var "nbytes") maxMsgBytesExpr) "OUT_OF_RANGE" ]
  else
    let hPat : RustPat := if bindHandles then .ident "nhandles" false else .wild
    [ alignCheckStmt bufVar,
      letVar "cur" (okOrStatus (callPath (codecEncPath "EncodeCursor" ["new"]) [bufVar, handlesExpr, intLit inlineEnd]) "BUFFER_TOO_SMALL") true ] ++
    fields.flatMap emitEncodeFieldStmts ++
    [ tryStmt (.method (.var "cur") "write_header" [txidExpr, .pathOf (ordPath p m), .lit (.bool (!m.strict))]),
      .let_ (.tuple [.ident "nbytes" false, hPat]) none (.method (.var "cur") "finish"),
      retErrIf (.binary .gt (.var "nbytes") maxMsgBytesExpr) "OUT_OF_RANGE" ]

private def emitStackBufWrapper (fnName docStr : String) (selfParam : RustSelfParam)
    (generics : List RustGenericParam) (params : List RustParam) (retTy : RustTy)
    (bufSz : Nat) (inlineAttr : RustAttr) (mkCall : RustExpr → RustExpr) : RustImplItem :=
  .fn_ (mkFn fnName params retTy
    (.mk [alignedBufDecl "req_storage" bufSz] (some (mkCall (.method (.var "req_storage") "as_zeroed_mut"))))
    .pub [inlineAttr] [docStr] selfParam generics)

private def emitSplitRequestFns (target : TargetAbi) (lib : IrLibrary) (p : IrProtocol) (m : IrMethod)
    (reqPlan : AsyncReqPlan) : List RustImplItem :=
  let fnStem := escapeIdent m.name
  let twoWay := m.hasResponse
  let dirDoc := if twoWay then "two-way" else "one-way"
  let encName := s!"encode_{fnStem}_request_into"
  let encCoreName := s!"encode_{fnStem}_request_core"
  let sendName := s!"send_{fnStem}"
  let txidParams := if twoWay then [param "txid" RustTy.u32] else []
  let txidArgs := if twoWay then [RustExpr.var "txid"] else []
  let txidExpr := if twoWay then RustExpr.var "txid" else intLit 0
  let txidCheck := if twoWay then [retErrIf (.binary .eq (.var "txid") (intLit 0)) "INVALID_ARGS"] else []
  match reqPlan with
  | .empty =>
    let encFn := .fn_ (mkFn encName (txidParams ++ [param "req_buf" mutByteSliceTy])
      (RustTy.result RustTy.usize statusTy)
      (.mk (txidCheck ++ emitEncodeRequestBody lib p m 0 [] txidExpr (.var "req_buf") emptyMutSlice) (some (RustExpr.ok (.var "nbytes"))))
      .pub [RustAttr.inlineNever] [s!"Encode {dirDoc} `{shortName p.name}.{m.name}` request into `req_buf`."])
    let sendFn := .fn_ (mkFn sendName (param "ch" (.ref none false channelTy) :: txidParams)
      unitResultTy
      (.mk (alignedBufStmts "req_storage" "req_slice" 16 ++
        [ letVar "nbytes" (.try_ (callPath (RustPath.plainAssoc "Self" [encName]) (txidArgs ++ [.var "req_slice"]))),
          subsliceStmt "msg" (.var "req_slice") (.var "nbytes") "BUFFER_TOO_SMALL" ])
        (some (.method (.var "ch") "write" [.var "msg", emptyMutSlice])))
      .pub [RustAttr.inlineNever] [s!"Send {dirDoc} `{shortName p.name}.{m.name}` on borrowed `ch`."])
    [encFn, sendFn]
  | .typed inlSz maxH maxW hasOol fields =>
    let pSig := reqParamsOf fields
    let pSigMut := reqParamsMutOf fields
    let pVars := fields.map (fun f => RustExpr.var f.ident)
    let hSliceParam := param "handles" (mutHandleSliceTy "static")
    let encFns : List RustImplItem :=
      if maxH == 0 then
        [.fn_ (mkFn encName (txidParams ++ pSigMut ++ [param "req_buf" mutByteSliceTy])
          (RustTy.result RustTy.usize statusTy)
          (.mk (txidCheck ++ emitEncodeRequestBody lib p m inlSz fields txidExpr (.var "req_buf") emptyMutSlice) (some (RustExpr.ok (.var "nbytes"))))
          .pub [RustAttr.inlineNever] [s!"Encode {dirDoc} `{shortName p.name}.{m.name}` request into `req_buf`."])]
      else if encodeHandlesUsesSret target then
        [ .fn_ (mkFn encCoreName
            (txidParams ++ reqCoreParamsOf fields ++ [param "req_buf" mutByteSliceTy, hSliceParam,
              param "out_bytes" (.ref none true RustTy.usize), param "out_handles" (.ref none true RustTy.usize)])
            unitResultTy
            (.mk (txidCheck ++ emitEncodeRequestBody lib p m inlSz fields txidExpr (.var "req_buf") (.var "handles") true ++
              [.assign .assign (.unary .deref (.var "out_bytes")) (.var "nbytes"),
               .assign .assign (.unary .deref (.var "out_handles")) (.var "nhandles")]) (some (RustExpr.ok RustExpr.unit)))
            .priv [RustAttr.inlineNever]),
          .fn_ (mkFn encName (txidParams ++ pSigMut ++ [param "req_buf" mutByteSliceTy, hSliceParam])
            (RustTy.result (.tuple [RustTy.usize, RustTy.usize]) statusTy)
            (.mk [letVar "nbytes" (intLit 0) true (some RustTy.usize),
                  letVar "nhandles" (intLit 0) true (some RustTy.usize),
                  tryStmt (callPath (RustPath.plainAssoc "Self" [encCoreName])
                    (txidArgs ++ reqCoreArgsOf fields ++ [.var "req_buf", .var "handles", .unary .refMut (.var "nbytes"), .unary .refMut (.var "nhandles")]))]
              (some (RustExpr.ok (.tuple [.var "nbytes", .var "nhandles"]))))
            .pub [RustAttr.inlineAlways] [s!"Encode {dirDoc} `{shortName p.name}.{m.name}` request and handles into `req_buf`."]) ]
      else
        [.fn_ (mkFn encName (txidParams ++ pSigMut ++ [param "req_buf" mutByteSliceTy, hSliceParam])
          (RustTy.result (.tuple [RustTy.usize, RustTy.usize]) statusTy)
          (.mk (txidCheck ++ emitEncodeRequestBody lib p m inlSz fields txidExpr (.var "req_buf") (.var "handles") true)
            (some (RustExpr.ok (.tuple [.var "nbytes", .var "nhandles"]))))
          .pub [RustAttr.inlineNever] [s!"Encode {dirDoc} `{shortName p.name}.{m.name}` request and handles into `req_buf`."])]
    let callerH := needsReqHandlesBuf maxH
    let reqHParams := if callerH then [param "req_handles" (mutHandleSliceTy "static")] else []
    let reqHArgs := if callerH then [RustExpr.var "req_handles"] else []
    let sendCore (bufE : RustExpr) : RustBlock :=
      if maxH == 0 then
        .mk [letVar "nbytes" (.try_ (callPath (RustPath.plainAssoc "Self" [encName]) (txidArgs ++ pVars ++ [bufE]))),
             subsliceStmt "msg" bufE (.var "nbytes") "BUFFER_TOO_SMALL"]
          (some (.method (.var "ch") "write" [.var "msg", emptyMutSlice]))
      else
        let hSetup := if !callerH then [handleArrStmt "req_handles" "EMPTY_HANDLE_DISP" (handleDispTy "static") maxH] else []
        let hMut := if callerH then .var "req_handles" else .unary .refMut (.var "req_handles")
        .mk (txidCheck ++ hSetup ++
             emitEncodeRequestBody lib p m inlSz fields txidExpr bufE hMut true ++
             [subsliceStmt "msg" bufE (.var "nbytes") "BUFFER_TOO_SMALL",
              subsliceStmt "hslice" (.var "req_handles") (.var "nhandles") "OUT_OF_RANGE" true])
          (some (.method (.var "ch") "write_etc" [.var "msg", .var "hslice"]))
    let fitsStack := fitsStackReq target maxW
    let chParam := param "ch" (.ref none false channelTy)
    let sendPSig := if maxH > 0 then pSigMut else pSig
    let sendFns :=
      if !hasOol && fitsStack then
        match sendCore (.var "req_slice") with
        | .mk ss t => [.fn_ (mkFn sendName (chParam :: txidParams ++ sendPSig ++ reqHParams) unitResultTy
            (.mk (alignedBufStmts "req_storage" "req_slice" (16 + al8 inlSz) ++ ss) t)
            .pub [RustAttr.inlineNever] [s!"Send {dirDoc} `{shortName p.name}.{m.name}` on borrowed `ch`."])]
      else
        let intoName := if fitsStack then s!"{sendName}_into" else sendName
        let intoFn := .fn_ (mkFn intoName (chParam :: txidParams ++ sendPSig ++ [param "req_buf" mutByteSliceTy] ++ reqHParams)
          unitResultTy (sendCore (.var "req_buf"))
          .pub [RustAttr.inlineNever] [s!"Encode and send {dirDoc} `{shortName p.name}.{m.name}` on borrowed `ch`."])
        if fitsStack then
          [intoFn, emitStackBufWrapper sendName s!"Send {dirDoc} `{shortName p.name}.{m.name}` using a stack buffer."
            .none [] (chParam :: txidParams ++ pSig ++ reqHParams) unitResultTy (al8 maxW) RustAttr.inlineNever
            (fun bufE => callPath (RustPath.plainAssoc "Self" [intoName]) ([.var "ch"] ++ txidArgs ++ pVars ++ [bufE] ++ reqHArgs))]
        else [intoFn]
    encFns ++ sendFns
  | .raw maxH =>
    let hParams := if maxH > 0 then [param "handles" (mutHandleSliceTy "_")] else []
    let hE := if maxH > 0 then .var "handles" else emptyMutSlice
    let body := if twoWay then
      .mk (txidCheck ++ [tryStmt (callPath (codecEncPath "write_header") [.var "req_buf", .var "txid", .pathOf (ordPath p m), .lit (.bool (!m.strict))])])
        (some (.method (.var "ch") "write_etc" [.var "req_buf", hE]))
      else .mk [] (some (.call (.var "send_oneway") [.var "ch", .pathOf (ordPath p m), .lit (.bool (!m.strict)), .var "req_buf", hE]))
    [.fn_ (mkFn s!"{sendName}_encoded" (param "ch" (.ref none false channelTy) :: txidParams ++ [param "req_buf" mutByteSliceTy] ++ hParams)
      unitResultTy body .pub [RustAttr.inlineNever] [s!"Send a pre-encoded {dirDoc} `{shortName p.name}.{m.name}` request on borrowed `ch`."])]

private def opaqueHandleRespDocNote (respPlan : AsyncRespPlan) : List String :=
  match respPlan with
  | .raw maxRH =>
    if maxRH > 0 then
      ["Note: opaque handle-bearing response; always closes received handles and returns `Err(Status::NOT_SUPPORTED)`."]
    else []
  | .resultUnionRawOk _ _ _ _ _ maxRH =>
    if maxRH > 0 then
      ["Note: `Ok` arm carries an opaque handle-bearing payload and always closes received handles and returns `Err(Status::NOT_SUPPORTED)`."]
    else []
  | _ => []

private def emitSplitDecoderFn (target : TargetAbi) (p : IrProtocol) (m : IrMethod)
    (respPlan : AsyncRespPlan) (isEvent : Bool) : RustImplItem :=
  let fnStem := escapeIdent m.name
  let fnName := if isEvent then s!"decode_{fnStem}_event" else s!"decode_{fnStem}_response"
  let hasH := respPlan.maxHandles > 0
  let borrows := respPlan.borrows
  let lt := if borrows then some "a" else none
  let hParams := if hasH then [param "handles" (.ref lt true (.slice handleInfoTy))] else []
  let valFn := if isEvent then "validate_event" else "validate_reply"
  let body := match emitDecodeRespBlock respPlan (.var "msg") (if hasH then .var "handles" else emptyMutSlice) false with
    | .mk ss t => .mk (tryStmt (.call (.var valFn) [.var "msg", .pathOf (ordPath p m), if hasH then .var "handles" else emptyRefSlice]) :: ss) t
  let inlineAttr := if respUsesSret target respPlan then RustAttr.inlineAlways else RustAttr.inlineNever
  let docs :=
    [s!"Validate and decode `{shortName p.name}.{m.name}` {if isEvent then "server-to-client event" else "two-way response"}."] ++
    opaqueHandleRespDocNote respPlan
  .fn_ (mkFn fnName (param "msg" (RustTy.byteSlice lt false) :: hParams)
    (RustTy.result respPlan.okRustTy statusTy) body .pub [inlineAttr] docs
    .none (if borrows then [.lifetime "a"] else []))

private def emitOneWayProxyMethod (target : TargetAbi) (lib : IrLibrary) (p : IrProtocol) (m : IrMethod)
    (reqPlan : AsyncReqPlan) : List RustImplItem :=
  let fnName := asyncMethodIdent m.name
  let flex := RustExpr.lit (.bool (!m.strict))
  let chRef := RustExpr.method (.field (.var "self") "client") "as_channel"
  match reqPlan with
  | .empty =>
    [.fn_ (mkFn fnName [] unitResultTy
      (.mk [alignedBufDecl "req_storage" 16]
        (some (.call (.var "send_oneway") [chRef, .pathOf (ordPath p m), flex, .method (.var "req_storage") "as_zeroed_mut", emptyMutSlice])))
      .pub [RustAttr.inlineNever] [s!"Send one-way `{shortName p.name}.{m.name}` (empty payload, non-blocking)."] (.ref none))]
  | .typed inlSz maxH maxW hasOol fields =>
    let pSig := reqParamsOf fields
    let pSigMut := reqParamsMutOf fields
    let pVars := fields.map (fun f => RustExpr.var f.ident)
    let fitsStack := fitsStackReq target maxW
    let callerH := needsReqHandlesBuf maxH
    let reqHParams := if callerH then [param "req_handles" (mutHandleSliceTy "static")] else []
    let reqHArgs := if callerH then [RustExpr.var "req_handles"] else []
    let encAndSend (bufE : RustExpr) : RustBlock :=
      let hSetup := if maxH > 0 && !callerH then [handleArrStmt "handles" "EMPTY_HANDLE_DISP" (handleDispTy "static") maxH] else []
      let hMut := if callerH then .var "req_handles" else if maxH > 0 then .unary .refMut (.var "handles") else emptyMutSlice
      let hSrc := if callerH then .var "req_handles" else .var "handles"
      let hSlice := if maxH > 0 then [subsliceStmt "hslice" hSrc (.var "nhandles") "OUT_OF_RANGE" true] else []
      .mk (hSetup ++ emitEncodeRequestBody lib p m inlSz fields (intLit 0) bufE hMut (maxH > 0) ++
           [subsliceStmt "req_slice" bufE (.var "nbytes") "BUFFER_TOO_SMALL" true] ++ hSlice)
        (some (.call (.var "send_oneway") [chRef, .pathOf (ordPath p m), flex, .var "req_slice", if maxH > 0 then .var "hslice" else emptyMutSlice]))
    if !hasOol && fitsStack then
      match encAndSend (.var "req_slice_buf") with
      | .mk ss t => [.fn_ (mkFn fnName (pSigMut ++ reqHParams) unitResultTy
          (.mk (alignedBufStmts "req_storage" "req_slice_buf" (16 + al8 inlSz) ++ ss) t)
          .pub [RustAttr.inlineNever] [s!"Send one-way `{shortName p.name}.{m.name}` (non-blocking)."] (.ref none))]
    else
      let intoName := if fitsStack then s!"{fnName}_into" else fnName
      let intoFn := .fn_ (mkFn intoName (pSigMut ++ [param "req_buf" mutByteSliceTy] ++ reqHParams)
        unitResultTy (encAndSend (.var "req_buf"))
        .pub [RustAttr.inlineNever] [s!"Encode and send one-way `{shortName p.name}.{m.name}` using `req_buf`."] (.ref none))
      if fitsStack then
        [intoFn, emitStackBufWrapper fnName s!"Send one-way `{shortName p.name}.{m.name}` using a stack buffer."
          (.ref none) [] (pSig ++ reqHParams) unitResultTy (al8 maxW) RustAttr.inlineNever
          (fun bufE => .method (.var "self") intoName (pVars ++ [bufE] ++ reqHArgs))]
      else [intoFn]
  | .raw maxH =>
    let hParams := if maxH > 0 then [param "handles" (mutHandleSliceTy "_")] else []
    [.fn_ (mkFn s!"{fnName}_encoded" (param "req_buf" mutByteSliceTy :: hParams)
      unitResultTy
      (.mk [] (some (.call (.var "send_oneway") [chRef, .pathOf (ordPath p m), flex, .var "req_buf", if maxH > 0 then .var "handles" else emptyMutSlice])))
      .pub [RustAttr.inlineNever] [s!"Send a pre-encoded one-way `{shortName p.name}.{m.name}` request."] (.ref none))]

private def buildTwoWayReqSetup (lib : IrLibrary) (p : IrProtocol) (m : IrMethod) (reqPlan : AsyncReqPlan)
    (bufExpr : RustExpr) : List RustStmt × RustExpr × RustExpr :=
  match reqPlan with
  | .empty => (alignedBufStmts "req_storage" "req_slice" 16, .var "req_slice", emptyMutSlice)
  | .typed inlSz maxH _ _ fields =>
    let callerH := needsReqHandlesBuf maxH
    let hDispSetup := if maxH > 0 && !callerH then [handleArrStmt "req_disp" "EMPTY_HANDLE_DISP" (handleDispTy "static") maxH] else []
    let hDispMut := if callerH then .var "req_handles" else if maxH > 0 then .unary .refMut (.var "req_disp") else emptyMutSlice
    let hDispSrc := if callerH then .var "req_handles" else .var "req_disp"
    let encStmts := emitEncodeRequestBody lib p m inlSz fields (intLit 0) bufExpr hDispMut (maxH > 0)
    let sliceStmt := subsliceStmt "req_slice" bufExpr (.var "nbytes") "BUFFER_TOO_SMALL" true
    let dispSlice := if maxH > 0 then [subsliceStmt "hslice" hDispSrc (.var "nhandles") "OUT_OF_RANGE" true] else []
    (hDispSetup ++ encStmts ++ [sliceStmt] ++ dispSlice, .var "req_slice", if maxH > 0 then .var "hslice" else emptyMutSlice)
  | .raw maxH => ([], bufExpr, if maxH > 0 then .var "handles" else emptyMutSlice)

private def buildRespStorage (target : TargetAbi) (respPlan : AsyncRespPlan) :
    List RustParam × List RustExpr × List RustStmt × RustExpr :=
  let borrows := respPlan.borrows
  let lt := if borrows then some "a" else none
  let needsBuf := respPlan.needsRespBuf target
  let needsH := respPlan.needsRespHandles
  let maxRH := respPlan.maxHandles
  let bufParams := if needsBuf then [param "resp_buf" (RustTy.byteSlice lt true)] else []
  let hParams := if needsH then [param "resp_handles" (.ref lt true (.slice handleInfoTy))] else []
  let fwdArgs := (if needsBuf then [RustExpr.var "resp_buf"] else []) ++
                 (if needsH then [RustExpr.var "resp_handles"] else [])
  let bufSetup := if needsBuf then [] else alignedBufStmts "resp_storage" "resp_buf" respPlan.stackRespBytes
  let hSetup :=
    if needsH then [retErrIf (.binary .lt (.method (.var "resp_handles") "len") (intLit maxRH)) "BUFFER_TOO_SMALL"]
    else if maxRH > 0 then [handleArrStmt "resp_handles" "EMPTY_HANDLE_INFO" handleInfoTy maxRH]
    else []
  let hMut :=
    if needsH then .var "resp_handles"
    else if maxRH > 0 then .unary .refMut (.var "resp_handles")
    else emptyMutSlice
  (bufParams ++ hParams, fwdArgs, bufSetup ++ hSetup, hMut)

private def decodeAfterLenStmts (respPlan : AsyncRespPlan) (lenVar : String) (wrapSome : Bool)
    (respHMut : RustExpr := emptyMutSlice) : List RustStmt × Option RustExpr :=
  match respPlan with
  | .empty =>
    let wrapOk (e : RustExpr) : RustExpr := RustExpr.ok (if wrapSome then RustExpr.some_ e else e)
    ([.let_ .wild none (okOrStatus (.method (.var "resp_buf") "get" [.range none (some (.method (.var lenVar) "byte_len")) false]) "INVALID_ARGS")],
     some (wrapOk RustExpr.unit))
  | .raw maxRH =>
    if maxRH > 0 then
      let hSliceStmts :=
        if lenVar == "len" then getSliceOrCloseHandles "rh_slice" "resp_handles" "handle_len" respHMut true
        else [subsliceStmt "rh_slice" (.var "resp_handles") (.method (.var lenVar) "handle_len") "INVALID_ARGS" true]
      match emitDecodeRespBlock respPlan (.var "resp_buf") (.var "rh_slice") wrapSome true with
      | .mk decStmts decTail => (hSliceStmts ++ decStmts, decTail)
    else
      let replyStmts := [subsliceStmt "reply" (.var "resp_buf") (.method (.var lenVar) "byte_len") "INVALID_ARGS"]
      match emitDecodeRespBlock respPlan (.var "reply") emptyMutSlice wrapSome false with
      | .mk decStmts decTail => (replyStmts ++ decStmts, decTail)
  | _ =>
    let maxRH := respPlan.maxHandles
    let replyStmts :=
      if maxRH > 0 && lenVar == "len" then getSliceOrCloseHandles "reply" "resp_buf" "byte_len" respHMut
      else [subsliceStmt "reply" (.var "resp_buf") (.method (.var lenVar) "byte_len") "INVALID_ARGS"]
    let hSliceStmts :=
      if maxRH > 0 then
        if lenVar == "len" then getSliceOrCloseHandles "rh_slice" "resp_handles" "handle_len" respHMut true
        else [subsliceStmt "rh_slice" (.var "resp_handles") (.method (.var lenVar) "handle_len") "INVALID_ARGS" true]
      else []
    match emitDecodeRespBlock respPlan (.var "reply") (if maxRH > 0 then .var "rh_slice" else emptyMutSlice) wrapSome (maxRH > 0) with
    | .mk decStmts decTail => (replyStmts ++ hSliceStmts ++ decStmts, decTail)

private def emitTwoWayCallPair (target : TargetAbi) (p : IrProtocol) (m : IrMethod)
    (respPlan : AsyncRespPlan) (pubName callName docLine : String) (reqParams reqParamsMut : List RustParam)
    (reqFwdArgs : List RustExpr) (reqSetupStmts : List RustStmt)
    (reqSliceExpr dispSliceExpr : RustExpr) : List RustImplItem :=
  let flex := RustExpr.lit (.bool (!m.strict))
  let sret := respUsesSret target respPlan
  let generics := if respPlan.borrows then [RustGenericParam.lifetime "a"] else []
  let retTy := RustTy.result respPlan.okRustTy statusTy
  let (respParams, respFwd, respSetup, respHMut) := buildRespStorage target respPlan
  let (decStmts, decTail) := decodeAfterLenStmts respPlan "len" false respHMut
  let callStmts : List RustStmt :=
    [ letVar "len" (.pathOf (asyncClientPath "ReplyLen" ["ZERO"])) true,
      tryStmt (.call (.var "call_two_way_async")
        [.unary .refMut (.unary .deref (.field (.var "self") "client")), .pathOf (ordPath p m), flex,
         .var "deadline", reqSliceExpr, dispSliceExpr, .var "resp_buf", respHMut, .unary .refMut (.var "len")]) ]
  let deadlineName := s!"{pubName}_with_deadline"
  let deadlineParam := param "deadline" zxTimeTy
  let callDocs := [docLine] ++ opaqueHandleRespDocNote respPlan
  let deadlineDocs := [s!"{docLine} Fails with `Status::TIMED_OUT` if the reply does not arrive before `deadline`."] ++ opaqueHandleRespDocNote respPlan
  let infWrapper :=
    .fn_ (mkFn pubName (reqParams ++ respParams) retTy
      (.mk [] (some (.method (.var "self") deadlineName
        (reqFwdArgs ++ respFwd ++ [.pathOf (typesPath "ZX_TIME_INFINITE")]))))
      .pub [RustAttr.inlineAlways] callDocs (.refMut none) generics)
  if !sret then
    [ infWrapper,
      .fn_ (mkFn deadlineName (reqParamsMut ++ respParams ++ [deadlineParam]) retTy
        (.mk (reqSetupStmts ++ respSetup ++ callStmts ++ decStmts) decTail)
        .pub [RustAttr.inlineNever] deadlineDocs (.refMut none) generics) ]
  else
    let callParams := reqParamsMut ++ respParams ++ [deadlineParam, param "out" (.ref none true retTy)]
    let sretDecAndAssign : List RustStmt :=
      match respPlan with
      | .fields [{ fidlName := _, ident := _, offset := fOff, ty := .tableTy _ rs _ _ _ _ }] inlSz _ maxRH =>
        let replyStmts :=
          if maxRH > 0 then getSliceOrCloseHandles "reply" "resp_buf" "byte_len" respHMut
          else [subsliceStmt "reply" (.var "resp_buf") (.method (.var "len") "byte_len") "INVALID_ARGS"]
        let hSliceStmts :=
          if maxRH > 0 then getSliceOrCloseHandles "rh_slice" "resp_handles" "handle_len" respHMut true else []
        let curInit :=
          if maxRH > 0 then
            .try_ (callPath (RustPath.plainAssoc "AsyncRespCursorGuard" ["new"])
              [.var "reply", .var "rh_slice", intLit (16 + al8 inlSz)])
          else
            okOrStatus (callPath (codecViewPath "DecodeCursor" ["new"])
              [.var "reply", emptyMutSlice, intLit (16 + al8 inlSz)]) "INVALID_ARGS"
        let curStmt := letVar "cur" curInit true
        replyStmts ++ hSliceStmts ++
        [ curStmt,
          .assign .assign (.unary .deref (.var "out")) (RustExpr.ok (.pathOf (RustPath.plainAssoc rs ["EMPTY"]))),
          .expr (.ifLet (.tupleStruct (RustPath.plain "Ok") [.ident "v_payload" false]) (.var "out")
            (.mk [exprStmt (okOrStatus (callPath (RustPath.plainAssoc rs ["decode_into"])
              [.unary .refMut (.var "cur"), intLit (16 + fOff), .var "v_payload"]) "INVALID_ARGS")] none) none) false ]
      | _ =>
        decStmts ++ (match decTail with
          | some t => [.assign .assign (.unary .deref (.var "out")) t]
          | none => [])
    [ .fn_ (mkFn callName callParams unitResultTy
        (.mk (reqSetupStmts ++ respSetup ++ callStmts ++ sretDecAndAssign)
          (some (RustExpr.ok RustExpr.unit)))
        .priv [RustAttr.inlineNever] [] (.refMut none) generics),
      infWrapper,
      .fn_ (mkFn deadlineName (reqParams ++ respParams ++ [deadlineParam]) retTy
        (.mk [ letVar "out" (statusErr "INTERNAL") true (some retTy),
               tryStmt (.method (.var "self") callName (reqFwdArgs ++ respFwd ++ [.var "deadline", .unary .refMut (.var "out")])) ]
          (some (.var "out")))
        .pub [RustAttr.inlineAlways] deadlineDocs (.refMut none) generics) ]

private def emitTwoWayStartFn (p : IrProtocol) (m : IrMethod) (startName : String)
    (reqParams : List RustParam) (reqSetupStmts : List RustStmt)
    (reqSliceExpr dispSliceExpr : RustExpr) : RustImplItem :=
  .fn_ (mkFn startName reqParams (RustTy.result futTy statusTy)
    (.mk (reqSetupStmts ++
      [letVar "pending" (.try_ (.method (.field (.var "self") "client") "send_pending"
        [.pathOf (ordPath p m), .lit (.bool (!m.strict)), reqSliceExpr, dispSliceExpr]))])
      (some (RustExpr.ok (callPath (RustPath.plainAssoc "AsyncResponseFuture" ["new"]) [.var "pending"]))))
    .pub [RustAttr.inlineNever]
    [s!"Start a non-blocking two-way `{shortName p.name}.{m.name}` request and return an [`AsyncResponseFuture`]."]
    (.refMut none))

private def emitTwoWayPollFn (target : TargetAbi) (p : IrProtocol) (m : IrMethod)
    (respPlan : AsyncRespPlan) : RustImplItem :=
  let fnName := escapeIdent m.name
  let maxRH := respPlan.maxHandles
  let (respParams, _, respSetup, respHMut) := buildRespStorage target respPlan
  let (decStmts, decTail) := decodeAfterLenStmts respPlan "len" true respHMut
  let validateStmts : List RustStmt :=
    if maxRH == 0 then
      [ subsliceStmt "reply_raw" (.var "resp_buf") (.method (.var "len") "byte_len") "INVALID_ARGS",
        tryStmt (.call (.var "validate_reply") [.var "reply_raw", .pathOf (ordPath p m), emptyRefSlice]) ]
    else
      getSliceOrCloseHandles "reply_raw" "resp_buf" "byte_len" respHMut ++
      getSliceOrCloseHandles "hcheck" "resp_handles" "handle_len" respHMut ++
      [ blockStmt (.ifLet (.tupleStruct (RustPath.plain "Err") [.ident "err" false])
          (.call (.var "validate_reply") [.var "reply_raw", .pathOf (ordPath p m), .var "hcheck"])
          (closeHandlesAndErr respHMut (.var "err")) none) ]
  let readyBody : RustBlock := .mk (validateStmts ++ decStmts) decTail
  .fn_ (mkFn s!"poll_{fnName}" (param "fut" futTy :: respParams)
    (RustTy.result (RustTy.option respPlan.okRustTy) statusTy)
    (.mk (respSetup ++
      [letVar "polled" (.try_ (.method (.field (.var "self") "client") "poll_pending"
        [.method (.var "fut") "pending", .var "resp_buf", respHMut]))])
      (some (.match_ (.var "polled")
        [ .mk (.path (asyncClientPath "PollReply" ["Pending"])) none (RustExpr.ok RustExpr.none_),
          .mk (.tupleStruct (asyncClientPath "PollReply" ["Ready"]) [.ident "len" false]) none (.block readyBody) ])))
    .pub [if pollRespUsesSret target respPlan then RustAttr.inlineAlways else RustAttr.inlineNever]
    ([s!"Non-blockingly poll an in-flight `{shortName p.name}.{m.name}` [`AsyncResponseFuture`]."] ++
      opaqueHandleRespDocNote respPlan)
    (.ref none) (if respPlan.borrows then [.lifetime "a"] else []))

private def emitTwoWayProxyMethods (target : TargetAbi) (lib : IrLibrary) (p : IrProtocol) (m : IrMethod)
    (reqPlan : AsyncReqPlan) (respPlan : AsyncRespPlan) : List RustImplItem :=
  let fnName := asyncMethodIdent m.name
  let fnStem := escapeIdent m.name
  let sret := respUsesSret target respPlan
  let generics := if respPlan.borrows then [RustGenericParam.lifetime "a"] else []
  let retTy := RustTy.result respPlan.okRustTy statusTy
  let (respParams, respFwd, _, _) := buildRespStorage target respPlan
  let callAndStart := match reqPlan with
    | .empty =>
      let (setup, rS, dS) := buildTwoWayReqSetup lib p m .empty (.var "req_slice")
      emitTwoWayCallPair target p m respPlan fnName s!"{fnName}_call"
        s!"Call two-way `{shortName p.name}.{m.name}` non-blockingly (empty request)." [] [] [] setup rS dS ++
      [emitTwoWayStartFn p m s!"start_{fnStem}" [] setup rS dS]
    | .typed inlSz maxH maxW hasOol fields =>
      let callerH := needsReqHandlesBuf maxH
      let reqHParams := if callerH then [param "req_handles" (mutHandleSliceTy "static")] else []
      let reqHArgs := if callerH then [RustExpr.var "req_handles"] else []
      let pSig := reqParamsOf fields ++ reqHParams
      let pSigMut := reqParamsMutOf fields ++ reqHParams
      let pVars := fields.map (fun f => RustExpr.var f.ident) ++ reqHArgs
      let fitsStack := fitsStackReq target maxW
      if !hasOol && fitsStack then
        let bufStmts := alignedBufStmts "req_storage" "req_slice_buf" (16 + al8 inlSz)
        let (setup, rS, dS) := buildTwoWayReqSetup lib p m reqPlan (.var "req_slice_buf")
        emitTwoWayCallPair target p m respPlan fnName s!"{fnName}_call"
          s!"Call two-way `{shortName p.name}.{m.name}` non-blockingly." pSig pSigMut pVars (bufStmts ++ setup) rS dS ++
        [emitTwoWayStartFn p m s!"start_{fnStem}" pSigMut (bufStmts ++ setup) rS dS]
      else
        let intoName := if fitsStack then s!"{fnName}_into" else fnName
        let startIntoName := if fitsStack then s!"start_{fnStem}_into" else s!"start_{fnStem}"
        let intoParams := reqParamsOf fields ++ [param "req_buf" mutByteSliceTy] ++ reqHParams
        let intoParamsMut := reqParamsMutOf fields ++ [param "req_buf" mutByteSliceTy] ++ reqHParams
        let intoFwd := fields.map (fun f => RustExpr.var f.ident) ++ [.var "req_buf"] ++ reqHArgs
        let (setup, rS, dS) := buildTwoWayReqSetup lib p m reqPlan (.var "req_buf")
        let intoFns := emitTwoWayCallPair target p m respPlan intoName s!"{intoName}_call"
          s!"Call two-way `{shortName p.name}.{m.name}` non-blockingly using `req_buf`." intoParams intoParamsMut intoFwd setup rS dS
        let startInto := emitTwoWayStartFn p m startIntoName intoParamsMut setup rS dS
        if fitsStack then
          intoFns ++
          [ .fn_ (mkFn fnName (pSig ++ respParams) retTy
              (.mk [] (some (.method (.var "self") s!"{fnName}_with_deadline"
                (pVars ++ respFwd ++ [.pathOf (typesPath "ZX_TIME_INFINITE")]))))
              .pub [RustAttr.inlineAlways]
              [s!"Call two-way `{shortName p.name}.{m.name}` using a stack request buffer."]
              (.refMut none) generics),
            emitStackBufWrapper s!"{fnName}_with_deadline" s!"Call two-way `{shortName p.name}.{m.name}` using a stack request buffer and `deadline`."
              (.refMut none) generics (pSig ++ respParams ++ [param "deadline" zxTimeTy]) retTy (al8 maxW)
              (if sret then RustAttr.inlineAlways else RustAttr.inlineNever)
              (fun bufE => .method (.var "self") s!"{intoName}_with_deadline" (fields.map (fun f => RustExpr.var f.ident) ++ [bufE] ++ reqHArgs ++ respFwd ++ [.var "deadline"])),
            startInto,
            emitStackBufWrapper s!"start_{fnStem}" s!"Start non-blocking `{shortName p.name}.{m.name}` using a stack buffer."
              (.refMut none) [] pSig (RustTy.result futTy statusTy) (al8 maxW) RustAttr.inlineNever
              (fun bufE => .method (.var "self") startIntoName (fields.map (fun f => RustExpr.var f.ident) ++ [bufE] ++ reqHArgs)) ]
        else intoFns ++ [startInto]
    | .raw maxH =>
      let hParams := if maxH > 0 then [param "handles" (mutHandleSliceTy "_")] else []
      let rawParams := param "req_buf" mutByteSliceTy :: hParams
      let rawFwd := RustExpr.var "req_buf" :: (if maxH > 0 then [.var "handles"] else [])
      let (setup, rS, dS) := buildTwoWayReqSetup lib p m reqPlan (.var "req_buf")
      emitTwoWayCallPair target p m respPlan s!"{fnName}_encoded" s!"{fnName}_encoded_call"
        s!"Call two-way `{shortName p.name}.{m.name}` with a pre-encoded request." rawParams rawParams rawFwd setup rS dS ++
      [emitTwoWayStartFn p m s!"start_{fnStem}_encoded" rawParams setup rS dS]
  callAndStart ++ [emitTwoWayPollFn target p m respPlan]

/-- Emit proxy-instance call methods (`&self` / `&mut self`) for one method `m`. -/
def emitProxyMethodFns (target : TargetAbi) (lib : IrLibrary) (p : IrProtocol) (m : IrMethod) :
    List RustImplItem :=
  if m.hasRequest && !m.hasResponse then emitOneWayProxyMethod target lib p m (planAsyncRequest lib m)
  else if m.hasRequest && m.hasResponse then emitTwoWayProxyMethods target lib p m (planAsyncRequest lib m) (planAsyncResponse lib p m)
  else []

/-! ### Per-Protocol Assembly (`Marker`, `Result` Aliases, `<Proto>AsyncProxy`) -/

private def emitProtocolMarkerItems (cfg : AsyncClientConfig) (p : IrProtocol) : List RustItem :=
  if !cfg.emitMarkers then []
  else
    let markerName := s!"{typeIdent p.name}Marker"
    let wireName? := (discoverableWireName? cfg.discoverables p.name).orElse (fun _ => p.discoverableName)
    let debugName := wireName?.getD (p.name.replace "/" ".")
    let base : List RustItem := [
      mkProtocolMarkerStruct markerName s!"Protocol marker for `{p.name}` (async-only; no blocking `SynchronousProxy`).",
      mkProtocolMarkerImpl markerName (RustTy.named (asyncClientPath "NoSyncProxy")) debugName
    ]
    match wireName? with
    | none => base
    | some wireName =>
      let constName := s!"{toScreamingSnakeCase (shortName p.name)}_PROTOCOL_NAME"
      base ++ [
        mkProtocolNameConst constName p.name wireName,
        mkDiscoverableMarkerImpl markerName constName
      ]

/-- Method names in `p` for which `AsyncClient` emits a typed `pub type <Proto><Method>Result` alias. -/
def resultAliasMethodNames (lib : IrLibrary) (p : IrProtocol) : List String :=
  p.methods.filterMap (fun m =>
    if !m.hasResponse then none
    else match planAsyncResponse lib p m with
      | .resultUnion .. => some m.name
      | _ => none)

private def emitProtocolResultAliases (lib : IrLibrary) (p : IrProtocol) : List RustItem :=
  p.methods.filterMap (fun m =>
    if !m.hasResponse then none
    else match planAsyncResponse lib p m with
      | .resultUnion aliasName okFs _ _ errTy _ _ _ _ _ =>
        let borrows := okFs.any (·.ty.borrows) || errTy.borrows
        some (.typeAlias {
          doc := [s!"Error-syntax result type for `{shortName p.name}.{m.name}`."]
          vis := .pub, name := aliasName, generics := if borrows then [.lifetime "a"] else [],
          ty := RustTy.result (fieldsTupleRustTy okFs) errTy.errRustTy
        })
      | _ => none)

private def proxyCoreAccessors : List RustImplItem :=
  let clientF := RustExpr.field (.var "self") "client"
  let wrapClient (e : RustExpr) :=
    RustExpr.structLit (RustPath.plain "Self")
      [("client", some (callPath manuallyDropNewPath [e]))] none
  [ .fn_ (mkFn "new" [param "channel" channelTy] RustTy.selfTy
      (.mk [] (some (wrapClient (callPath (asyncClientPath "AsyncClient" ["new"]) [.var "channel"]))))
      .pub [RustAttr.curryVerified] ["Wrap an open Zircon [`Channel`] in a fresh non-blocking [`AsyncClient`]."] .none [] true),
    .fn_ (mkFn "from_async_client" [param "client" asyncClientTy] RustTy.selfTy
      (.mk [] (some (wrapClient (.var "client"))))
      .pub [RustAttr.curryVerified] ["Wrap an existing [`AsyncClient`] (preserving its monotonic `txid` counter)."] .none [] true),
    .fn_ (mkFn "into_async_client" [] asyncClientTy
      (.mk
        [ letVar "client" (callPath memTakePath [.unary .refMut (.unary .deref clientF)]),
          exprStmt (callPath memForgetPath [.var "self"]) ]
        (some (.var "client")))
      .pub [RustAttr.curryVerified] ["Consume the proxy and return its underlying [`AsyncClient`]."] (.value true)),
    .fn_ (mkFn "async_client" [] (.ref none false asyncClientTy) (.mk [] (some (.unary .ref (.unary .deref clientF))))
      .pub [RustAttr.curryVerified] ["Borrow the underlying [`AsyncClient`]."] (.ref none)),
    .fn_ (mkFn "async_client_mut" [] (.ref none true asyncClientTy) (.mk [] (some (.unary .refMut (.unary .deref clientF))))
      .pub [RustAttr.curryVerified] ["Mutably borrow the underlying [`AsyncClient`]."] (.refMut none)),
    .fn_ (mkFn "into_channel" [] channelTy (.mk [] (some (.method (.method (.var "self") "into_async_client") "into_channel")))
      .pub [RustAttr.curryVerified] ["Consume the proxy and return its underlying [`Channel`]."] (.value false)),
    .fn_ (mkFn "channel" [] (.ref none false channelTy) (.mk [] (some (.method clientF "as_channel")))
      .pub [RustAttr.curryVerified] ["Return a reference to the underlying [`Channel`]."] (.ref none)) ]

/-- Emit all Rust AST items for a single protocol `p` under `cfg`. -/
def emitProtocolAsyncItems (cfg : AsyncClientConfig) (lib : IrLibrary) (p : IrProtocol) :
    List RustItem :=
  let pn := typeIdent p.name
  let proxyName := s!"{pn}AsyncProxy"
  let proxyTy := RustTy.named (RustPath.plain proxyName)
  let markerTy := RustTy.named (RustPath.plain s!"{pn}Marker")
  let methodItems : List RustImplItem := p.methods.flatMap (fun m =>
    let proxyMethods := emitProxyMethodFns cfg.target lib p m
    let splitMethods :=
      if !cfg.emitSplitChannelFns then []
      else
        (if m.hasRequest then emitSplitRequestFns cfg.target lib p m (planAsyncRequest lib m) else []) ++
        (if m.hasResponse then [emitSplitDecoderFn cfg.target p m (planSplitAsyncResponse lib p m) (!m.hasRequest)] else [])
    proxyMethods ++ splitMethods)
  let proxyStruct : RustItem := .struct_ {
    doc := [s!"Non-blocking `#![no_std]` FIDL async client proxy for protocol `{p.name}`.",
            "Delegates channel I/O to `vx_fidl_async_client::AsyncClient` and wire codecs to `vx_fidl_codec`."]
    attrs := [RustAttr.outer "curry::opaque(align = 4)", RustAttr.repr ["transparent"]]
    vis := .pub, name := proxyName
    kind := .named [{ attrs := [RustAttr.owned], vis := .priv, name := "client", ty := asyncClientTy }]
  }
  let defaultImpl : RustItem := .impl_ {
    traitPath := some (RustPath.plain "Default", []), selfTy := proxyTy
    items := [
      .fn_ (mkFn "default" [] RustTy.selfTy
        (.mk [] (some (callPath (RustPath.plainAssoc "Self" ["from_async_client"])
          [callPath (asyncClientPath "AsyncClient" ["empty"])])))
        .priv [RustAttr.inlineAlways])
    ]
  }
  let asyncProxyImpl : RustItem := .impl_ {
    traitPath := some (asyncClientPath "AsyncProxy", []), selfTy := proxyTy
    items := [
      .fn_ (mkFn "from_channel" [param "channel" channelTy] RustTy.selfTy
        (.mk [] (some (callPath (RustPath.plainAssoc "Self" ["new"]) [.var "channel"])))
        .priv [RustAttr.inlineAlways]),
      .fn_ (mkFn "into_channel" [] channelTy (.mk [] (some (callPath (RustPath.plainAssoc "Self" ["into_channel"]) [.var "self"]))) .priv [RustAttr.inlineAlways] [] (.value false)),
      .fn_ (mkFn "as_channel" [] (.ref none false channelTy) (.mk [] (some (.method (.var "self") "channel"))) .priv [RustAttr.inlineAlways] [] (.ref none))
    ]
  }
  let asyncMarkerImpls : List RustItem :=
    if cfg.emitMarkers || !cfg.standaloneModule then
      [ .impl_ {
          traitPath := some (asyncClientPath "AsyncProtocolMarker", []), selfTy := markerTy
          items := [.type_ { vis := .priv, name := "AsyncProxy", ty := proxyTy }]
        } ]
    else []
  emitProtocolMarkerItems cfg p ++
  emitProtocolResultAliases lib p ++
  [proxyStruct, defaultImpl, asyncProxyImpl] ++
  asyncMarkerImpls ++
  [.impl_ { selfTy := proxyTy, items := proxyCoreAccessors ++ methodItems }]

/-! ### Top-Level Facet Entry Points -/

def emitAsyncClientItems (cfg : AsyncClientConfig) (lib : IrLibrary) : List RustItem :=
  (if cfg.emitSharedHelpers then emitSharedSupportItems lib cfg.emitEncodedResponse else []) ++
  lib.protocols.flatMap (emitProtocolAsyncItems cfg lib)

def emitAsyncClientModule (cfg : AsyncClientConfig) (lib : IrLibrary) : RustModule :=
  let explicitUses : List RustUse :=
    if cfg.standaloneModule then
      [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
        { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] },
        { doc := ["The verified coding-table validator crate these async client proxies sit on."]
          vis := .pub, modulePath := [], items := [{ name := cfg.validatorCrate, alias := some "wire" }] } ]
    else []
  { doc :=
      if cfg.standaloneModule then
        [ s!"Non-blocking `#![no_std]` FIDL v2 async client proxies for library `{lib.name}`.",
          "",
          s!"GENERATED by `//tools/fidl/fidlgen_curry` (target ABI `{cfg.target.name}`). DO NOT EDIT." ]
      else []
    innerAttrs := standaloneInnerAttrs cfg.standaloneModule
    explicitUses := explicitUses
    items := emitAsyncClientItems cfg lib }

def renderAsyncClientModule (cfg : AsyncClientConfig) (lib : IrLibrary) : String :=
  renderModule (emitAsyncClientModule cfg lib) cfg.lineWidth

def emitValidatedAsyncClientModule (cfg : AsyncClientConfig) (lib : IrLibrary) :
    Except String RustModule := do
  validateLayoutHints lib
  let _ ← lowerIrToSchema lib
  return emitAsyncClientModule cfg lib

def renderValidatedAsyncClientModule (cfg : AsyncClientConfig) (lib : IrLibrary) :
    Except String String :=
  (emitValidatedAsyncClientModule cfg lib).map (fun m => renderModule m cfg.lineWidth)

/-! ### Structural Safety & Soundness Invariants -/

def itemsHaveUnsafe (items : List RustItem) (_ : Nat := 32) : Bool :=
  itemsHasUnsafe items

theorem emitProxyMethodFns_event_empty (target : TargetAbi) (lib : IrLibrary)
    (p : IrProtocol) (m : IrMethod) (h : m.hasRequest = false) :
    emitProxyMethodFns target lib p m = [] := by
  simp [emitProxyMethodFns, h]

theorem sharedSupportHelpers_no_unsafe :
    itemsHaveUnsafe
      ([mkEncodedResponseItem, sendOnewayHelperFn, callTwoWayAsyncHelperFn,
        validateMsgFn "validate_reply" "" false, validateMsgFn "validate_event" "" true] ++
       asyncResponseFutureItems) = false := by
  decide

theorem defaultConfig_emitMarkers_false (target : TargetAbi) :
    ({ target := target : AsyncClientConfig }).emitMarkers = false :=
  rfl

end FidlgenCurry.Codegen.Rust.Facets.AsyncClient
