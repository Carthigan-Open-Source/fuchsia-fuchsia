/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.facets.server.Plan

/-!
# Architecture-Neutral Rust Server Bindings Facet (`FidlgenCurry.Codegen.Rust.Facets.Server`)

Structured AST-based emitter for `#![no_std]`, `#![forbid(unsafe_code)]` Rust FIDL v2 server
bindings (`FidlProtocol`, responders, request enums, `decode_<proto>_request`, event senders).
-/

open Sdk.Vx.Tcb.Fidl.Schema
open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis

namespace FidlgenCurry.Codegen.Rust.Facets.Server

/-! ## 1. AST Builders: Request Decoding (`vx_fidl_codec::view`) -/

private def emitPrimReadExpr (useCursor : Bool) (pk : FidlPrimType) (offExpr : RustExpr) : RustExpr :=
  if useCursor then
    match pk with
    | .bool | .uint8 | .uint16 | .uint32 | .uint64 =>
      .try_ (.method (.var "__curry_cur") (primViewFnName pk) [offExpr])
    | .int8 => .cast (.try_ (.method (.var "__curry_cur") "u8_at" [offExpr])) RustTy.i8
    | .int16 => .cast (.try_ (.method (.var "__curry_cur") "u16_at" [offExpr])) RustTy.i16
    | .int32 => .cast (.try_ (.method (.var "__curry_cur") "u32_at" [offExpr])) RustTy.i32
    | .int64 => .cast (.try_ (.method (.var "__curry_cur") "u64_at" [offExpr])) RustTy.i64
    | .float32 | .float64 =>
      .try_ (callPath (codecViewPath (primViewFnName pk)) [.method (.var "__curry_cur") "msg", offExpr])
  else
    .try_ (callPath (codecViewPath (primViewFnName pk)) [.var "msg", offExpr])

private def emitCursorOolStep (stepStmts : List RustStmt) : List RustStmt :=
  [ letVar "__curry_ool" (.method (.var "__curry_cur") "ool") true,
    .let_ (.tuple [.ident "__curry_msg" false, .ident "__curry_handles" false]) none
      (.method (.var "__curry_cur") "into_parts") ] ++
  stepStmts ++
  [ .assign .assign (.var "__curry_cur")
      (.try_ (callPath (codecViewPath "DecodeCursor" ["new"])
        [.var "__curry_msg", .var "__curry_handles", .var "__curry_ool"])) ]

private def emitDecodeStmts (useCursor : Bool) : Nat → ServerType → RustExpr → String → List RustStmt
  | 0, _, offExpr, varName =>
    let msgExpr := if useCursor then .method (.var "__curry_cur") "msg" else .var "msg"
    [ letVar varName (callPath (codecViewPath "EncodedView" ["new"]) [msgExpr, emptyRefSlice, offExpr]) ]
  | fuel + 1, ty, offExpr, varName =>
    match ty with
    | .prim pk => [ letVar varName (emitPrimReadExpr useCursor pk offExpr) ]
    | .enumTy rs pk strict =>
      let raw := emitPrimReadExpr useCursor pk offExpr
      let rhs := if strict then .try_ (callPath (RustPath.plainAssoc rs ["from_raw"]) [raw])
                 else callPath (RustPath.plainAssoc rs ["from_raw_allow_unknown"]) [raw]
      [ letVar varName rhs ]
    | .bitsTy rs pk _ _ =>
      [ letVar varName (callPath (RustPath.plainAssoc rs ["from_bits_retain"])
          [emitPrimReadExpr useCursor pk offExpr]) ]
    | .handle .generic false objType rights =>
      let take := .try_ (.method (.var "__curry_cur") "take_handle_present_checked"
        [zxObjTypeExpr objType, zxRightsExpr rights])
      [ letVar varName (.try_ (.method (callPath (zxPath "Handle" ["try_from"]) [take]) "ok")) ]
    | .handle .generic true objType rights =>
      let take := .try_ (.method (.var "__curry_cur") "take_handle_checked"
        [offExpr, zxObjTypeExpr objType, zxRightsExpr rights])
      [ letVar varName (.method take "unwrap_or" [callPath (zxPath "NullableHandle" ["invalid"])]) ]
    | .handle hk false objType rights =>
      let take := .try_ (.method (.var "__curry_cur") "take_handle_present_checked"
        [zxObjTypeExpr objType, zxRightsExpr rights])
      [ letVar varName (hk.fromNullableTypedExpr take) false (some (hk.rustTy false)) ]
    | .handle hk true objType rights =>
      let take := .try_ (.method (.var "__curry_cur") "take_handle_checked"
        [offExpr, zxObjTypeExpr objType, zxRightsExpr rights])
      [ letVar varName (matchSomeExpr take "__curry_h" (hk.fromNullableTypedExpr (.var "__curry_h")))
          false (some (hk.rustTy true)) ]
    | .string maxLen nullable =>
      let fn := if nullable then "take_str" else "take_str_present"
      [ letVar varName (.try_ (.method (.var "__curry_cur") fn [offExpr, maxBoundExpr maxLen])) ]
    | .bytes maxLen nullable =>
      let fn := if nullable then "take_bytes" else "take_bytes_present"
      [ letVar varName (.try_ (.method (.var "__curry_cur") fn [offExpr, maxBoundExpr maxLen])) ]
    | .boolVec maxLen false =>
      let raw := .try_ (.method (.var "__curry_cur") "take_bytes_present" [offExpr, maxBoundExpr maxLen])
      [ letVar varName (callPath (vecViewsPath "BoolVec" ["from_wire"]) [raw]) ]
    | .boolVec maxLen true =>
      let raw := .try_ (.method (.var "__curry_cur") "take_bytes" [offExpr, maxBoundExpr maxLen])
      [ letVar varName (matchSomeExpr raw "__curry_b"
          (callPath (vecViewsPath "BoolVec" ["from_wire"]) [.var "__curry_b"])) ]
    | .scalarVec _ elemSz maxLen nullable _ =>
      let mkScalar (v : RustExpr) := .try_ (callPath (vecViewsPath "ScalarVec" ["from_vec_view"]) [v])
      let args := [.var "__curry_msg", offExpr, .unary .refMut (.var "__curry_ool"),
                   intLit elemSz, maxBoundExpr maxLen]
      let outTy := ty.fieldTy (some "a")
      emitCursorOolStep (if nullable then
        [ letVar "__curry_opt" (.try_ (callPath (codecViewPath "opt_vec_view") args)),
          letVar varName (matchSomeExpr (.var "__curry_opt") "__curry_view" (mkScalar (.var "__curry_view")))
            false (some outTy) ]
      else
        [ letVar "__curry_view" (.try_ (callPath (codecViewPath "vec_view") args)),
          letVar varName (mkScalar (.var "__curry_view")) false (some outTy) ])
    | .stringVec elemMax elemNull maxLen nullable =>
      let vn := if elemNull then "OptStringVec" else "StringVec"
      let shStmt := letVar "__curry_sh"
        (.try_ (.method (.var "__curry_hdrs_start") "checked_add"
          [.try_ (.method (.var "__curry_vi") "checked_mul" [intLit 16])]))
      let takeStmt := .let_ .wild none (.try_ (callPath (codecViewPath "take_str_present")
        [.var "__curry_msg", .var "__curry_sh", .unary .refMut (.var "__curry_ool"), maxBoundExpr elemMax]))
      let elemStep : List RustStmt :=
        if elemNull then
          [ifStmt (.try_ (callPath (codecViewPath "vec_presence_at")
            [.var "__curry_msg", .var "__curry_sh"])) [takeStmt]]
        else [takeStmt]
      let walkBody : List RustStmt :=
        [shStmt] ++ elemStep ++ [.assign .addAssign (.var "__curry_vi") (intLit 1)]
      let decodePresent : List RustStmt :=
        [ letVar "__curry_hdrs_start" (.var "__curry_ool"),
          letVar "__curry_view" (.try_ (callPath (codecViewPath "vec_view")
            [.var "__curry_msg", offExpr, .unary .refMut (.var "__curry_ool"),
             intLit 16, maxBoundExpr maxLen])),
          letVar "__curry_cnt" (.method (.var "__curry_view") "len"),
          letVar "__curry_sub_ool" (.var "__curry_ool"),
          letVar "__curry_vi" (intLit 0) true (some RustTy.usize),
          .while_ (.binary .lt (.var "__curry_vi") (.var "__curry_cnt")) (.mk walkBody none) ]
      let ctor := callPath (vecViewsPath vn ["from_wire"])
        [.var "__curry_msg", .var "__curry_hdrs_start", .var "__curry_sub_ool", .var "__curry_cnt"]
      let step := if nullable then
          [ letVar varName
              (.if_ (.unary .not (.try_ (callPath (codecViewPath "vec_presence_at")
                  [.var "__curry_msg", offExpr])))
                (.mk [] (some RustExpr.none_))
                (some (.block (.mk decodePresent (some (RustExpr.some_ ctor)))))) ]
        else decodePresent ++ [letVar varName ctor]
      emitCursorOolStep step
    | .handleVec hk elemNull objType rights maxLen nullable arrLen? =>
      let vname := match arrLen? with | some n => hk.arrayVecTypeName elemNull n | none => hk.vecTypeName elemNull
      let callDec := .try_ (callPath (RustPath.plainAssoc vname ["decode_at"])
        [.unary .refMut (.var "__curry_cur"), offExpr, maxBoundExpr maxLen,
         zxObjTypeExpr objType, zxRightsExpr rights])
      if nullable then
        [ letVar varName
            (.if_ (.unary .not (.try_ (callPath (codecViewPath "vec_presence_at")
                [.method (.var "__curry_cur") "msg", offExpr])))
              (.mk [] (some RustExpr.none_))
              (some (.block (.mk [] (some (RustExpr.some_ callDec)))))) ]
      else
        [ letVar varName callDec ]
    | .compoundVec rs _ _ elemNull maxLen nullable _ _ _ =>
      let vname := compoundVecTypeName rs elemNull
      let callDec := .try_ (callPath (RustPath.plainAssoc vname ["decode_at"])
        [.unary .refMut (.var "__curry_cur"), offExpr, maxBoundExpr maxLen])
      if nullable then
        [ letVar varName
            (.if_ (.unary .not (.try_ (callPath (codecViewPath "vec_presence_at")
                [.method (.var "__curry_cur") "msg", offExpr])))
              (.mk [] (some RustExpr.none_))
              (some (.block (.mk [] (some (RustExpr.some_ callDec)))))) ]
      else
        [ letVar varName callDec ]
    | .byteArray n borrowed =>
      let msgExpr := if useCursor then .method (.var "__curry_cur") "msg" else .var "msg"
      let sliceExpr := .try_ (callPath (codecViewPath "bytes_at") [msgExpr, offExpr, intLit n])
      let tTy := if borrowed then .ref (some "a") false (.array RustTy.u8 (toString n))
                 else .array RustTy.u8 (toString n)
      [ letVar varName (.try_ (.method (.method sliceExpr "try_into") "ok")) false (some tTy) ]
    | .array elem elemInlSz count =>
      let idxs := List.range count
      idxs.flatMap (fun i =>
        emitDecodeStmts useCursor fuel elem (offAddExpr offExpr (i * elemInlSz)) s!"{varName}_e{i}") ++
      [ letVar varName (.array (idxs.map (fun i => RustExpr.var s!"{varName}_e{i}"))) ]
    | .structTy rs _ _ _ _ _ _ _ =>
      [ letVar varName (.try_ (callPath (RustPath.plainAssoc rs ["decode_at"])
          [.unary .refMut (.var "__curry_cur"), offExpr])) ]
    | .tableTy rs _ _ =>
      [ letVar varName (.pathOf (RustPath.plainAssoc rs ["EMPTY"])) true,
        tryStmt (callPath (RustPath.plainAssoc rs ["decode_into"])
          [.unary .refMut (.var "__curry_cur"), offExpr, .unary .refMut (.var varName)]) ]
    | .boxTy rs inlSz _ _ _ _ _ =>
      let alSz := al8 inlSz
      let step :=
        [ letVar "__curry_box_off" (.var "__curry_ool"),
          letVar "__curry_next_ool" (.try_ (.method (.var "__curry_box_off") "checked_add" [intLit alSz])),
          retNoneIf (.binary .gt (.var "__curry_next_ool") (.method (.var "__curry_msg") "len")),
          .assign .assign (.var "__curry_ool") (.var "__curry_next_ool") ]
      [ letVar varName
          (.if_ (.binary .eq (.try_ (.method (.var "__curry_cur") "u64_at" [offExpr])) (intLit 0))
            (.mk [] (some RustExpr.none_))
            (some (.block (.mk (emitCursorOolStep step)
              (some (RustExpr.some_ (.try_ (callPath (RustPath.plainAssoc rs ["decode_at"])
                [.unary .refMut (.var "__curry_cur"), .var "__curry_box_off"])))))))) ]
    | .unionTy rs _ nullable _ _ =>
      let dec := .try_ (callPath (RustPath.plainAssoc rs ["decode_at"])
        [.unary .refMut (.var "__curry_cur"), offExpr])
      [ letVar varName (if nullable then
          .if_ (.binary .eq (.try_ (.method (.var "__curry_cur") "u64_at" [offExpr])) (intLit 0))
            (.mk [] (some RustExpr.none_)) (some (.block (.mk [] (some (RustExpr.some_ dec)))))
        else dec) ]
    | .raw _ _ true =>
      [ .comment "opaque handle-bearing field rejected: handles cannot be attenuated without typed decoding",
        retNone ]
    | .raw _ _ false =>
      let msgExpr := if useCursor then .method (.var "__curry_cur") "msg" else .var "msg"
      [ letVar varName (callPath (codecViewPath "EncodedView" ["new"]) [msgExpr, emptyRefSlice, offExpr]) ]

/-! ## 2. AST Builders: Responder & Event Encoding (`vx_fidl_codec::enc`) -/

private def emitEncodeValStmts (inHandles : Bool) :
    Nat → ServerType → RustExpr → RustExpr → List RustStmt
  | 0, _, _, _ => [retErr "NOT_SUPPORTED"]
  | fuel + 1, ty, offExpr, valExpr =>
    let oolEnc (fn : String) (v : RustExpr) (extra : List RustExpr) : List RustStmt :=
      [ tryStmt (callPath (codecEncPath fn) ([.var "scratch", offExpr, .var "__curry_ool", v] ++ extra)) ]
    match ty with
    | .prim pk =>
      [ retErrIfNot (callPath (codecEncPath (primEncFnName pk)) [.var "scratch", offExpr, valExpr]) "BUFFER_TOO_SMALL" ]
    | .enumTy _ pk _ =>
      [ retErrIfNot (callPath (codecEncPath (primEncFnName pk))
          [.var "scratch", offExpr, .method valExpr "into_raw"]) "BUFFER_TOO_SMALL" ]
    | .bitsTy _ pk strict mask =>
      strictBitsCheckStmts strict pk mask (.method valExpr "bits") ++
      [ retErrIfNot (callPath (codecEncPath (primEncFnName pk))
          [.var "scratch", offExpr, .method valExpr "bits"]) "BUFFER_TOO_SMALL" ]
    | .handle .generic true objType rights =>
      [ tryStmt (callPath (codecEncPath "write_handle_disposition")
          [.var "scratch", offExpr, .var "__curry_handles", .var "__curry_hcount", valExpr,
           zxObjTypeExpr objType, zxRightsExpr rights]) ]
    | .handle hk nullable objType rights =>
      wrapNullableStmts nullable "__curry_h" valExpr (fun v =>
        [ tryStmt (callPath (codecEncPath "write_handle_disposition")
            [.var "scratch", offExpr, .var "__curry_handles", .var "__curry_hcount", hk.toNullableExpr v,
             zxObjTypeExpr objType, zxRightsExpr rights]) ])
    | .string maxLen nullable =>
      wrapNullableStmts nullable "__curry_sv" valExpr (fun v => oolEnc "write_str" v [maxBoundExpr maxLen])
    | .bytes maxLen nullable =>
      wrapNullableStmts nullable "__curry_bv" valExpr (fun v => oolEnc "write_u8_vec" v [maxBoundExpr maxLen])
    | .boolVec maxLen nullable =>
      wrapNullableStmts nullable "__curry_vv" valExpr (fun v => oolEnc "write_bool_vec" v [maxBoundExpr maxLen])
    | .scalarVec _ _ maxLen nullable strictBits? =>
      wrapNullableStmts nullable "__curry_vv" valExpr (fun v =>
        (match strictBits? with
         | some (pk, mask) => strictBitsVecCheckStmts true pk mask "__curry_bi" "__curry_bv" v
         | none => []) ++
        oolEnc "write_vec" v [maxBoundExpr maxLen])
    | .stringVec elemMax elemNull maxLen nullable =>
      let fn := if elemNull then "write_opt_str_vec" else "write_str_vec"
      wrapNullableStmts nullable "__curry_vv" valExpr (fun v =>
        oolEnc fn v [maxBoundExpr elemMax, maxBoundExpr maxLen])
    | .handleVec hk elemNull objType rights maxLen nullable arrLen? =>
      let vname := match arrLen? with | some n => hk.arrayVecTypeName elemNull n | none => hk.vecTypeName elemNull
      let args := [.var "scratch", offExpr, .var "__curry_ool",
                   .var "__curry_handles", .var "__curry_hcount",
                   maxBoundExpr maxLen, zxObjTypeExpr objType, zxRightsExpr rights]
      wrapNullableStmts nullable "__curry_hv" valExpr (fun v =>
        [ tryStmt (.method (callPath (RustPath.plainAssoc vname ["from_slice"]) [v]) "encode_at" args) ])
    | .compoundVec rs _ hasH elemNull maxLen nullable _ _ _ =>
      let vname := compoundVecTypeName rs elemNull
      let args := [.var "scratch", offExpr, .var "__curry_ool"] ++
        (if hasH then [.var "__curry_handles", .var "__curry_hcount"] else []) ++
        [maxBoundExpr maxLen]
      wrapNullableStmts nullable "__curry_cv" valExpr (fun v =>
        [ tryStmt (.method (callPath (RustPath.plainAssoc vname ["from_slice"]) [v]) "encode_at" args) ])
    | .byteArray n _ =>
      [ letVar "__curry_dst" (okOrStatus (.method (.var "scratch") "get_mut"
          [.range (some offExpr) (some (offAddExpr offExpr n)) false]) "BUFFER_TOO_SMALL"),
        exprStmt (.method (.var "__curry_dst") "copy_from_slice"
          [.unary .ref (.index valExpr (.range none none false))]) ]
    | .array elem elemInlSz count =>
      let idxs := List.range count
      if elem.hasHandles then
        let iterVar := s!"__curry_iter_{fuel}"
        letVar iterVar (.method valExpr "into_iter") true ::
        idxs.flatMap (fun i =>
          let elemVar := s!"__curry_ae_{fuel}_{i}"
          let isMutTbl := match elem with | .tableTy _ _ true => true | _ => false
          letVar elemVar (okOrStatus (.method (.var iterVar) "next") "INVALID_ARGS") isMutTbl ::
          emitEncodeValStmts inHandles fuel elem (offAddExpr offExpr (i * elemInlSz)) (.var elemVar))
      else
        idxs.flatMap (fun i =>
          let elemVal := match elem with
            | .structTy _ _ _ _ false _ _ _ | .tableTy _ _ false | .unionTy _ _ false _ false =>
              .unary .ref (.index valExpr (intLit i))
            | _ => .index valExpr (intLit i)
          emitEncodeValStmts inHandles fuel elem (offAddExpr offExpr (i * elemInlSz)) elemVal)
    | .structTy _ _ _ _ hasH _ _ _ | .tableTy _ _ hasH =>
      let args := [.var "scratch", offExpr, .var "__curry_ool"] ++
        (if hasH then [.var "__curry_handles", .var "__curry_hcount"] else [])
      [ tryStmt (.method valExpr "encode_at" args) ]
    | .boxTy _ inlSz _ hasH _ _ _ =>
      let alSz := al8 inlSz
      let args := [.var "scratch", .var "__curry_box_off", .var "__curry_ool"] ++
        (if hasH then [.var "__curry_handles", .var "__curry_hcount"] else [])
      [ ifLetSomeStmt "__curry_inner" valExpr
          [ letVar "__curry_box_off" (.unary .deref (.var "__curry_ool")),
            retErrIf (.binary .or (.binary .gt (.var "__curry_box_off") (.var "__curry_cap"))
              (.binary .gt (intLit alSz) (.binary .sub (.var "__curry_cap") (.var "__curry_box_off"))))
              "BUFFER_TOO_SMALL",
            retErrIfNot (callPath (codecEncPath "zero_range")
              [.var "scratch", .var "__curry_box_off", intLit alSz]) "BUFFER_TOO_SMALL",
            retErrIfNot (callPath (codecEncPath "write_u64")
              [.var "scratch", offExpr, .pathOf (wirePath "FIDL_ALLOC_PRESENT")]) "BUFFER_TOO_SMALL",
            .assign .assign (.unary .deref (.var "__curry_ool"))
              (.binary .add (.var "__curry_box_off") (intLit alSz)),
            tryStmt (.method (.var "__curry_inner") "encode_at" args) ] ]
    | .unionTy _ _ nullable _ hasH =>
      let args := [.var "scratch", offExpr, .var "__curry_ool"] ++
        (if hasH then [.var "__curry_handles", .var "__curry_hcount"] else [])
      wrapNullableStmts nullable "__curry_inner" valExpr (fun v => [ tryStmt (.method v "encode_at" args) ])
    | .raw _ _ _ => [retErr "NOT_SUPPORTED"]

private def emitResultUnionArmStmts (inHandles : Bool) (ord inlineSz : Nat)
    (armHasH : Bool) (encodeBody : RustExpr → List RustStmt) : List RustStmt :=
  let trackH := inHandles && armHasH
  let hBefore := if trackH then [letVar "__curry_h_before" (.unary .deref (.var "__curry_hcount"))] else []
  let envH : RustExpr :=
    if trackH then
      .cast (.binary .sub (.unary .deref (.var "__curry_hcount")) (.var "__curry_h_before")) RustTy.u16
    else intLit 0
  if inlineSz <= 4 then
    hBefore ++ encodeBody (intLit 24) ++
    [ letVar "__curry_inline_val" (okOrStatus (callPath (codecViewPath "u32_at") [.var "scratch", intLit 24]) "BUFFER_TOO_SMALL"),
      retErrIfNot (callPath (codecEncPath "write_union_inline")
        [.var "scratch", intLit 16, intLit ord, .var "__curry_inline_val", envH]) "BUFFER_TOO_SMALL" ]
  else
    let alSz := al8 inlineSz
    [ letVar "__curry_ool_before" (.unary .deref (.var "__curry_ool")) ] ++ hBefore ++
    [ retErrIf (.binary .or (.binary .gt (.var "__curry_ool_before") (.var "__curry_cap"))
        (.binary .gt (intLit alSz) (.binary .sub (.var "__curry_cap") (.var "__curry_ool_before"))))
        "BUFFER_TOO_SMALL",
      letVar "__curry_body_off" (.var "__curry_ool_before"),
      retErrIfNot (callPath (codecEncPath "zero_range")
        [.var "scratch", .var "__curry_body_off", intLit alSz]) "BUFFER_TOO_SMALL",
      .assign .assign (.unary .deref (.var "__curry_ool"))
        (.binary .add (.var "__curry_body_off") (intLit alSz)) ] ++
    encodeBody (.var "__curry_body_off") ++
    [ letVar "__curry_env_bytes"
        (.cast (.binary .sub (.unary .deref (.var "__curry_ool")) (.var "__curry_ool_before")) RustTy.u32),
      retErrIfNot (callPath (codecEncPath "write_union_ool")
        [.var "scratch", intLit 16, intLit ord, .var "__curry_env_bytes", envH]) "BUFFER_TOO_SMALL" ]

private def resultOkRustTy (lt : Option String) : List SendFieldPlan → RustTy
  | [] => .unit
  | [f] => f.ty.paramTy lt
  | fs => .tuple (fs.map (fun f => f.ty.paramTy lt))

private def resultAliasBorrows (okFs : List SendFieldPlan) (errCt : ServerType) : Bool :=
  okFs.any (·.ty.paramBorrows) || errCt.paramBorrows

private def buildSendIntoBody (minLen maxH : Nat) (needsHandleArgs : Bool)
    (encodeStmts : List RustStmt) (sendCall : RustExpr → RustExpr → RustExpr) : RustBlock :=
  let prelude : List RustStmt :=
    [ alignCheckStmt (.var "scratch"),
      retErrIf (.binary .lt (.method (.var "scratch") "len") (intLit minLen)) "BUFFER_TOO_SMALL",
      letVar "__curry_cap" (.if_ (.binary .gt (.method (.var "scratch") "len") maxMsgBytesExpr)
        (.mk [] (some maxMsgBytesExpr)) (some (.block (.mk [] (some (.method (.var "scratch") "len")))))),
      retErrIfNot (callPath (codecEncPath "zero_range") [.var "scratch", intLit 0, intLit minLen]) "BUFFER_TOO_SMALL",
      letVar "__curry_ool_val" (intLit minLen) true (some RustTy.usize),
      letVar "__curry_ool" (.unary .refMut (.var "__curry_ool_val")) false (some (.ref none true RustTy.usize)) ]
  let hSetup : List RustStmt :=
    if maxH > 0 then
      [ letVar "__curry_hbuf"
          (.arrayRepeat (RustExpr.constExpr (callPath (zxPath "HandleDisposition" ["move_handle"])
            [callPath (zxPath "NullableHandle" ["invalid"]),
             .pathOf (zxPath "ObjectType" ["NONE"]),
             .pathOf (zxPath "Rights" ["SAME_RIGHTS"])])) (intLit maxH))
          true (some (.array (handleDispTy "static") (toString maxH))),
        letVar "__curry_handles" (.unary .refMut (.var "__curry_hbuf")) false (some (mutHandleSliceTy "static")),
        letVar "__curry_hcount_val" (intLit 0) true (some RustTy.usize),
        letVar "__curry_hcount" (.unary .refMut (.var "__curry_hcount_val")) false (some (.ref none true RustTy.usize)) ]
    else if needsHandleArgs then
      [ letVar "__curry_handles" emptyMutSlice false (some (mutHandleSliceTy "static")),
        letVar "__curry_hcount_val" (intLit 0) true (some RustTy.usize),
        letVar "__curry_hcount" (.unary .refMut (.var "__curry_hcount_val")) false (some (.ref none true RustTy.usize)) ]
    else []
  let epilogue : List RustStmt :=
    [ .let_ .wild none (.var "__curry_ool"),
      letVar "__curry_msg" (okOrStatus (.method (.var "scratch") "get_mut"
        [.range none (some (.var "__curry_ool_val")) false]) "BUFFER_TOO_SMALL") ]
  let (hSlice, tail) :=
    if maxH > 0 then
      ([ letVar "__curry_hs" (okOrStatus (.method (.var "__curry_hbuf") "get_mut"
          [.range none (some (.var "__curry_hcount_val")) false]) "OUT_OF_RANGE") ],
       sendCall (.var "__curry_msg") (.var "__curry_hs"))
    else ([], sendCall (.var "__curry_msg") emptyMutSlice)
  .mk (prelude ++ hSetup ++ encodeStmts ++ epilogue ++ hSlice) (some tail)

private def buildDirectSendFn (abi : TargetAbi) (fnName doc : String)
    (generics : List RustGenericParam) (params : List RustParam) (callArgs : List RustExpr)
    (plan : SendPlan) (minBufBytes maxW : Nat) : RustImplItem :=
  if plan.fitsStack abi then
    let bufBytes := Nat.max minBufBytes (al8 maxW)
    .fn_ {
      doc := [s!"{doc}: encode typed payload using a {bufBytes}-byte stack buffer and send."]
      attrs := [RustAttr.curryVerified], vis := .pub, name := fnName, generics := generics,
      selfParam := .ref none, params := params, retTy := some unitResultTy,
      body := .mk (alignedBufStmts "__curry_buf" "__curry_slice" bufBytes)
        (some (.method (.var "self") s!"{fnName}_into" (callArgs ++ [.var "__curry_slice"]))) }
  else
    .fn_ {
      doc := [s!"{doc}: encode typed payload into 8-byte-aligned `scratch` and send."]
      attrs := [RustAttr.inlineAlways], vis := .pub, name := fnName, generics := generics,
      selfParam := .ref none,
      params := params ++ [{ name := "scratch", ty := mutByteSliceTy }], retTy := some unitResultTy,
      body := .mk [] (some (.method (.var "self") s!"{fnName}_into" (callArgs ++ [.var "scratch"]))) }

private def buildPayloadSendPair (abi : TargetAbi) (fnName doc : String)
    (minLen maxH maxW : Nat) (needsHandleArgs : Bool) (generics : List RustGenericParam)
    (params intoParams : List RustParam) (callArgs : List RustExpr) (encStmts : List RustStmt)
    (plan : SendPlan) (sendCall : RustExpr → RustExpr → RustExpr) : List RustImplItem :=
  [ .fn_ {
      doc := [s!"{doc}: encode typed payload into 8-byte-aligned `scratch` and send."]
      attrs := [RustAttr.allow ["unused_variables"], RustAttr.curryVerified], vis := .pub,
      name := s!"{fnName}_into", generics := generics, selfParam := .ref none,
      params := intoParams ++ [{ name := "scratch", ty := mutByteSliceTy }], retTy := some unitResultTy,
      body := buildSendIntoBody minLen maxH needsHandleArgs encStmts sendCall },
    buildDirectSendFn abi fnName doc generics params callArgs plan minLen maxW ]

private def sendParamLt (ty : ServerType) : Option String :=
  if ty.needsSharedParamLifetime then some "b" else none

private def serverTypeNeedsMutParam : ServerType → Bool
  | .tableTy _ _ true => true
  | _ => false

private def emitTypedSendItems (abi : TargetAbi) (fnName doc : String)
    (sendCall : RustExpr → RustExpr → RustExpr) (plan : SendPlan) : List RustImplItem :=
  match plan with
  | .empty inlineSz =>
    [ .fn_ {
        doc := [s!"{doc} (empty payload)."], attrs := [RustAttr.curryVerified], vis := .pub,
        name := fnName, selfParam := .ref none, retTy := some unitResultTy,
        body := .mk (alignedBufStmts "__curry_buf" "__curry_slice" (16 + al8 inlineSz))
          (some (sendCall (.var "__curry_slice") emptyMutSlice)) } ]
  | .structPayload inlineSz maxH maxW fields =>
    let needsH := maxH > 0 || fields.any (·.ty.hasHandles)
    let generics := if fields.any (·.ty.needsSharedParamLifetime) then [.lifetime "b"] else []
    let params := fields.map (fun f => { name := f.paramName, ty := f.ty.paramTy (sendParamLt f.ty) : RustParam })
    let intoParams := fields.map (fun f => { name := f.paramName, mutable := serverTypeNeedsMutParam f.ty, ty := f.ty.paramTy (sendParamLt f.ty) : RustParam })
    let args := fields.map (fun f => RustExpr.var f.paramName)
    let enc := fields.flatMap (fun f =>
      emitEncodeValStmts needsH codecFuel f.ty (intLit (16 + f.offset)) (.var f.paramName))
    buildPayloadSendPair abi fnName doc (16 + al8 inlineSz) maxH maxW needsH generics params intoParams args enc plan sendCall
  | .valuePayload inlineSz maxH maxW paramName ty =>
    let needsH := maxH > 0 || ty.hasHandles
    let generics := if ty.needsSharedParamLifetime then [.lifetime "b"] else []
    let enc := emitEncodeValStmts needsH codecFuel ty (intLit 16) (.var paramName)
    buildPayloadSendPair abi fnName doc (16 + al8 inlineSz) maxH maxW needsH generics
      [{ name := paramName, ty := ty.paramTy (sendParamLt ty) }]
      [{ name := paramName, mutable := serverTypeNeedsMutParam ty, ty := ty.paramTy (sendParamLt ty) }]
      [.var paramName] enc plan sendCall
  | .resultUnion _ maxH maxW okFs okIsSingle okInlSz okHasH errCt =>
    let okNeedsLt := okFs.any (·.ty.needsSharedParamLifetime)
    let errNeedsLt := errCt.needsSharedParamLifetime
    let generics := if okNeedsLt || errNeedsLt then [.lifetime "b"] else []
    let okGenerics := if okNeedsLt then [.lifetime "b"] else []
    let errGenerics := if errNeedsLt then [.lifetime "b"] else []
    let okArmTy (f : SendFieldPlan) := f.ty.paramTy (sendParamLt f.ty)
    let okTy : RustTy := match okFs with
      | [] => .unit
      | [f] => okArmTy f
      | fs => .tuple (fs.map okArmTy)
    let errTy := errCt.resultArmTy true (sendParamLt errCt)
    let needsH := maxH > 0 || okHasH || errCt.hasHandles
    let okArm : RustMatchArm :=
      match okFs with
      | [] =>
        .mk (.tupleStruct (RustPath.plain "Ok") [.tuple []]) none
          (.block (.mk [retErrIfNot (callPath (codecEncPath "write_union_inline")
            [.var "scratch", intLit 16, intLit 1, intLit 0, intLit 0]) "BUFFER_TOO_SMALL"] none))
      | [f] =>
        let inlSz := if okIsSingle then f.ty.inlineSize else okInlSz
        .mk (.tupleStruct (RustPath.plain "Ok") [.ident "__curry_v" (serverTypeNeedsMutParam f.ty)]) none
          (.block (.mk (emitResultUnionArmStmts needsH 1 inlSz okHasH (fun base =>
            emitEncodeValStmts needsH codecFuel f.ty (offAddExpr base f.offset) (.var "__curry_v"))) none))
      | fs =>
        let patVars := (fs.zipIdx).map (fun (f, i) => RustPat.ident s!"__curry_ok_{i}" (serverTypeNeedsMutParam f.ty))
        .mk (.tupleStruct (RustPath.plain "Ok") [.tuple patVars]) none
          (.block (.mk (emitResultUnionArmStmts needsH 1 okInlSz okHasH (fun base =>
            (fs.zipIdx).flatMap (fun (f, idx) =>
              emitEncodeValStmts needsH codecFuel f.ty (offAddExpr base f.offset)
                (.var s!"__curry_ok_{idx}")))) none))
    let errVal := match errCt with | .prim .int32 => .method (.var "__curry_e") "into_raw" | _ => .var "__curry_e"
    let errArm : RustMatchArm :=
      .mk (.tupleStruct (RustPath.plain "Err") [.ident "__curry_e" (serverTypeNeedsMutParam errCt)]) none
        (.block (.mk (emitResultUnionArmStmts needsH 2 errCt.inlineSize errCt.hasHandles (fun base =>
          emitEncodeValStmts needsH codecFuel errCt base errVal)) none))
    let params : List RustParam := [{ name := "result", ty := RustTy.result okTy errTy }]
    let intoItem : RustImplItem := .fn_ {
      doc := [s!"{doc} with a typed result union (`Ok` or `Err`), encoding into `scratch`."]
      attrs := [RustAttr.allow ["unused_variables"], RustAttr.curryVerified], vis := .pub,
      name := s!"{fnName}_into", generics := generics, selfParam := .ref none,
      params := params ++ [{ name := "scratch", ty := mutByteSliceTy }], retTy := some unitResultTy,
      body := buildSendIntoBody 32 maxH needsH [blockStmt (.match_ (.var "result") [okArm, errArm])] sendCall }
    let directItem := buildDirectSendFn abi fnName doc generics params [.var "result"] plan 32 maxW
    let fits := plan.fitsStack abi
    let wrapResultFwd (name docLine : String) (gs : List RustGenericParam)
        (ps : List RustParam) (arg : RustExpr) : RustImplItem := .fn_ {
      doc := [docLine], attrs := [RustAttr.inlineAlways], vis := .pub, name := name, generics := gs,
      selfParam := .ref none,
      params := if fits then ps else ps ++ [{ name := "scratch", ty := mutByteSliceTy }],
      retTy := some unitResultTy,
      body := .mk [] (some (if fits then .method (.var "self") fnName [arg]
                            else .method (.var "self") s!"{fnName}_into" [arg, .var "scratch"])) }
    let (okPs, okExpr, okDoc) : List RustParam × RustExpr × String :=
      match okFs with
      | [] => ([], RustExpr.ok RustExpr.unit, s!"{doc} with `Ok(())`.")
      | [f] => ([{ name := f.paramName, ty := okArmTy f }],
                RustExpr.ok (.var f.paramName), s!"{doc} with `Ok({f.paramName})`.")
      | fs => (fs.map (fun f => { name := f.paramName, ty := okArmTy f }),
               RustExpr.ok (.tuple (fs.map (fun f => .var f.paramName))), s!"{doc} with `Ok(...)`.")
    [ intoItem, directItem,
      wrapResultFwd s!"{fnName}_ok" okDoc okGenerics okPs okExpr,
      wrapResultFwd s!"{fnName}_err" s!"{doc} with `Err(err)`." errGenerics [{ name := "err", ty := errTy }]
        (RustExpr.err (.var "err")) ]
  | .flexOkUnion maxH maxW okFs okIsSingle okInlSz okHasH =>
    let needsH := maxH > 0 || okHasH || okFs.any (·.ty.hasHandles)
    let generics := if okFs.any (·.ty.needsSharedParamLifetime) then [.lifetime "b"] else []
    let params := okFs.map (fun f => { name := f.paramName, ty := f.ty.paramTy (sendParamLt f.ty) : RustParam })
    let intoParams := okFs.map (fun f => { name := f.paramName, mutable := serverTypeNeedsMutParam f.ty, ty := f.ty.paramTy (sendParamLt f.ty) : RustParam })
    let args := okFs.map (fun f => RustExpr.var f.paramName)
    let enc : List RustStmt :=
      match okFs with
      | [] =>
        [ retErrIfNot (callPath (codecEncPath "write_union_inline")
            [.var "scratch", intLit 16, intLit 1, intLit 0, intLit 0]) "BUFFER_TOO_SMALL" ]
      | [f] =>
        let inlSz := if okIsSingle then f.ty.inlineSize else okInlSz
        emitResultUnionArmStmts needsH 1 inlSz okHasH (fun base =>
          emitEncodeValStmts needsH codecFuel f.ty (offAddExpr base f.offset) (.var f.paramName))
      | fs =>
        emitResultUnionArmStmts needsH 1 okInlSz okHasH (fun base =>
          fs.flatMap (fun f =>
            emitEncodeValStmts needsH codecFuel f.ty (offAddExpr base f.offset) (.var f.paramName)))
    buildPayloadSendPair abi fnName doc 32 maxH maxW needsH generics params intoParams args enc plan sendCall
  | .raw _ => []

/-! ## 3. Per-Protocol Server Items (Marker, Responder, Request, Decoder, EventSender) -/

private def responderStructName (proto method : String) : String :=
  typeIdent proto ++ variantIdent method ++ "Responder"

private def eventSenderStructName (proto : String) : String :=
  typeIdent proto ++ "EventSender"

private def protocolEvents (p : IrProtocol) : List IrMethod :=
  p.methods.filter (fun m => !m.hasRequest && m.hasResponse)

private def mkSendEncodedPair (stem docBytes docHandles : String) (maxH : Nat)
    (sendCall : RustExpr → RustExpr → RustExpr) : List RustImplItem :=
  let bytesFn : RustImplItem := .fn_ {
    doc := [docBytes], attrs := [RustAttr.curryVerified], vis := .pub,
    name := s!"{stem}_encoded", selfParam := .ref none,
    params := [{ name := "msg", ty := mutByteSliceTy }], retTy := some unitResultTy,
    body := .mk [] (some (sendCall (.var "msg") emptyMutSlice)) }
  if maxH == 0 then [bytesFn]
  else
    [ bytesFn,
      .fn_ {
        doc := [docHandles], attrs := [RustAttr.curryVerified], vis := .pub,
        name := s!"{stem}_encoded_handles", selfParam := .ref none,
        params := [{ name := "msg", ty := mutByteSliceTy }, { name := "handles", ty := mutHandleSliceTy "_" }],
        retTy := some unitResultTy,
        body := .mk [] (some (sendCall (.var "msg") (.var "handles"))) } ]

private def emitResponderItems (cfg : ServerConfig) (lib : IrLibrary) (wrappers : List String)
    (p : IrProtocol) (m : IrMethod) : List RustItem :=
  let rn := responderStructName p.name m.name
  let hasEvents := !(protocolEvents p).isEmpty
  let evName := eventSenderStructName p.name
  let ordName := ordinalConstName p.name m.name
  let flex := !m.strict
  let plan := planSendPayload lib wrappers cfg.useTypedEndpoints p.name m.name m.responsePayload
  let maxH := match m.responsePayload with | some ty => Nat.min 64 ty.shape.maxHandles | none => 0
  let skipAlias := cfg.skipResultAliases.any (fun (pn, mn) => pn == p.name && mn == m.name)
  let resultAlias : List RustItem :=
    if skipAlias then []
    else match plan with
    | .resultUnion aliasName _ _ okFs _ _ _ errCt =>
      let b := resultAliasBorrows okFs errCt
      let lt := if b then some "a" else none
      [ .typeAlias {
          doc := [s!"Application result type for `{p.name}.{m.name}`."], vis := .pub,
          name := aliasName, generics := if b then [.lifetime "a"] else [],
          ty := RustTy.result (resultOkRustTy lt okFs) (errCt.resultArmTy true lt) } ]
    | _ => []
  let sendCall (s hs : RustExpr) := .method (.field (.var "self") "inner") "send" [.lit (.bool flex), s, hs]
  let encoded := mkSendEncodedPair "send"
    "Write the reply header into pre-encoded `msg` (0 handles) and send it."
    "Write the reply header into pre-encoded `msg` and send it along with `handles`." maxH sendCall
  let typed := emitTypedSendItems cfg.targetAbi "send" s!"Reply to `{shortName p.name}.{m.name}`" sendCall plan
  let controlHandleItem : List RustImplItem :=
    if !hasEvents then []
    else
      [ .fn_ {
          doc := [s!"Obtain an `{evName}` borrowing this responder's channel for sending events."],
          attrs := [RustAttr.inlineAlways], vis := .pub, name := "control_handle", selfParam := .ref none,
          retTy := some (RustTy.named (RustPath.plain evName) [.lifetime "_"]),
          body := .mk [] (some (callPath (RustPath.plainAssoc evName ["new"])
            [.method (.field (.var "self") "inner") "channel"])) } ]
  let baseItems : List RustImplItem :=
    [ .fn_ {
        doc := ["Bind a responder to `chan` and the request's non-zero `txid`."],
        attrs := [RustAttr.inlineAlways], vis := .pub, isConst := true, name := "new",
        params := [{ name := "chan", ty := handleRefTy (some "a") }, { name := "txid", ty := RustTy.u32 }],
        retTy := some RustTy.selfTy,
        body := .mk [] (some (.structLit (RustPath.plain "Self")
          [("inner", some (callPath (fidlPath "Responder" ["new"])
            [.var "chan", .var "txid", .pathOf (RustPath.plain ordName)]))] none)) },
      .fn_ {
        doc := ["The transaction ID being answered."], attrs := [RustAttr.inlineAlways],
        vis := .pub, isConst := true, name := "txid", selfParam := .ref none, retTy := some RustTy.u32,
        body := .mk [] (some (.field (.field (.var "self") "inner") "txid")) },
      .fn_ {
        doc := ["Borrow the channel the reply is sent on."], attrs := [RustAttr.inlineAlways],
        vis := .pub, name := "channel", selfParam := .ref none, retTy := some (handleRefTy (some "_")),
        body := .mk [] (some (.method (.field (.var "self") "inner") "channel")) },
      .fn_ {
        doc := ["Borrow the underlying `vx_fidl::Responder`."], attrs := [RustAttr.inlineAlways],
        vis := .pub, isConst := true, name := "raw", selfParam := .ref none,
        retTy := some (.ref none false (RustTy.named (fidlPath "Responder") [.lifetime "a"])),
        body := .mk [] (some (.unary .ref (.field (.var "self") "inner"))) } ] ++
    controlHandleItem
  resultAlias ++
  [ .struct_ {
      doc := [s!"Responder bound to one two-way `{p.name}.{m.name}` transaction."],
      attrs := [RustAttr.repr ["transparent"]],
      vis := .pub, name := rn, generics := [.lifetime "a"],
      kind := .named [{ vis := .priv, name := "inner", ty := RustTy.named (fidlPath "Responder") [.lifetime "a"] }] },
    .impl_ {
      generics := [.lifetime "a"], selfTy := RustTy.named (RustPath.plain rn) [.lifetime "a"],
      items := baseItems ++ encoded ++ typed } ]

private def emitEventSenderItems (cfg : ServerConfig) (lib : IrLibrary) (wrappers : List String)
    (p : IrProtocol) : List RustItem :=
  let events := protocolEvents p
  if events.isEmpty then []
  else
    let evName := eventSenderStructName p.name
    let eventMethods : List RustImplItem := events.flatMap (fun (m : IrMethod) =>
      let ordName := ordinalConstName p.name m.name
      let flex := !m.strict
      let stem := "send_" ++ toSnakeCase m.name
      let plan := planSendPayload lib wrappers cfg.useTypedEndpoints p.name m.name m.responsePayload
      let maxH := match m.responsePayload with | some ty => Nat.min 64 ty.shape.maxHandles | none => 0
      let sendCall (s hs : RustExpr) :=
        .method (.field (.var "self") "inner") "send" [.pathOf (RustPath.plain ordName), .lit (.bool flex), s, hs]
      mkSendEncodedPair stem
        s!"Write the `{m.name}` event header (`txid = 0`) into pre-encoded `msg` (0 handles) and send it."
        s!"Write the `{m.name}` event header (`txid = 0`) into pre-encoded `msg` and send with `handles`."
        maxH sendCall ++
      emitTypedSendItems cfg.targetAbi stem s!"Send event `{shortName p.name}.{m.name}`" sendCall plan)
    let baseItems : List RustImplItem :=
      [ .fn_ {
          doc := ["Bind an event sender to the borrowed server end `chan`."],
          attrs := [RustAttr.inlineAlways], vis := .pub, isConst := true, name := "new",
          params := [{ name := "chan", ty := handleRefTy (some "a") }], retTy := some RustTy.selfTy,
          body := .mk [] (some (.structLit (RustPath.plain "Self")
            [("inner", some (callPath (fidlPath "EventSender" ["new"]) [.var "chan"]))] none)) },
        .fn_ {
          doc := ["Borrow the underlying server channel handle."], attrs := [RustAttr.inlineAlways],
          vis := .pub, name := "channel", selfParam := .ref none, retTy := some (handleRefTy (some "_")),
          body := .mk [] (some (.method (.field (.var "self") "inner") "channel")) } ]
    [ .struct_ {
        doc := [s!"Event sender for protocol `{p.name}` (events carry `txid = 0`)."],
        attrs := [RustAttr.repr ["transparent"]],
        vis := .pub, name := evName, generics := [.lifetime "a"],
        kind := .named [{ vis := .priv, name := "inner", ty := RustTy.named (fidlPath "EventSender") [.lifetime "a"] }] },
      .impl_ {
        generics := [.lifetime "a"], selfTy := RustTy.named (RustPath.plain evName) [.lifetime "a"],
        items := baseItems ++ eventMethods } ]

private def emitFidlProtocolImpl (p : IrProtocol) (reqBorrows : Bool) : RustItem :=
  let pn := typeIdent p.name
  let ps := toSnakeCase (shortName p.name)
  let enumName := s!"{pn}Request"
  let hasEvents := !(protocolEvents p).isEmpty
  let evName := eventSenderStructName p.name
  let controlTy : RustTy :=
    if hasEvents then RustTy.named (RustPath.plain evName) [.lifetime "a"] else .unit
  let controlBody : RustBlock :=
    if hasEvents then .mk [] (some (callPath (RustPath.plainAssoc evName ["new"]) [.var "chan"]))
    else .mk [.let_ .wild none (.var "chan")] none
  let (maxMsgBytes, maxHandles) := protocolBufBounds p
  let reqTy := RustTy.named (RustPath.plain enumName) (if reqBorrows then [.lifetime "a"] else [])
  let opennessTag : Option (String × Nat) :=
    match p.openness with
    | "ajar" => some ("Ajar", 1)
    | "open" => some ("Open", 2)
    | _ => none
  let reqOrdNames := dedupStrings ((p.methods.filter (·.hasRequest)).map (fun m => ordinalConstName p.name m.name))
  let opennessItems : List RustImplItem :=
    match opennessTag with
    | some (v, tag) =>
      let tblElems : List RustExpr :=
        intLit tag :: intLit reqOrdNames.length :: reqOrdNames.map (fun n => .pathOf (RustPath.plain n))
      [ .const_ { vis := .priv, name := "OPENNESS", ty := RustTy.named (fidlPath "ProtocolOpenness"),
                  value := .pathOf (fidlPath "ProtocolOpenness" [v]) },
        .const_ { vis := .priv, name := "OPENNESS_TABLE",
                  ty := .ref (some "static") false (.slice RustTy.u64),
                  value := .unary .ref (.array tblElems) } ]
    | none => []
  .impl_ {
    traitPath := some (fidlPath "FidlProtocol", [])
    selfTy := RustTy.named (RustPath.plain s!"{pn}Marker")
    items :=
      [ .const_ { vis := .priv, name := "PROTOCOL_NAME", ty := RustTy.strRef (some "static"),
                  value := .pathOf (RustPath.plain s!"{ps.toUpper}_PROTOCOL_NAME") } ] ++
      opennessItems ++
      [ .const_ { vis := .priv, name := "MAX_MSG_BYTES", ty := RustTy.usize, value := intLit maxMsgBytes },
        .const_ { vis := .priv, name := "MAX_HANDLES", ty := RustTy.usize, value := intLit maxHandles },
        .type_ { vis := .priv, name := "MsgBuf", ty := .array RustTy.u64 (toString (maxMsgBytes / 8)) },
        .type_ { vis := .priv, name := "HandleBuf", ty := .array handleInfoTy (toString maxHandles) },
        .type_ { vis := .priv, name := "Request", generics := [.lifetime "a"], ty := reqTy },
        .type_ { vis := .priv, name := "ControlHandle", generics := [.lifetime "a"], ty := controlTy },
        .fn_ { attrs := [RustAttr.inlineAlways], vis := .priv, name := "init_handle_buf",
               retTy := some (.assoc RustTy.selfTy none "HandleBuf"),
               body := .mk [] (some (.arrayRepeat
                 (RustExpr.constExpr (callPath (zxPath "HandleInfo" ["invalid"])))
                 (intLit maxHandles))) },
        .fn_ { attrs := [RustAttr.inlineAlways], vis := .priv, name := "handle_buf_slice",
               params := [{ name := "buf", ty := .ref none true (.assoc RustTy.selfTy none "HandleBuf") }],
               retTy := some (.ref none true (.slice handleInfoTy)), body := .mk [] (some (.var "buf")) },
        .fn_ { attrs := [RustAttr.inlineAlways], vis := .priv, name := "decode", generics := [.lifetime "a"],
               params := [{ name := "chan", ty := handleRefTy (some "a") },
                          { name := "msg", ty := RustTy.byteSlice (some "a") false },
                          { name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) }],
               retTy := some (RustTy.option (.assoc RustTy.selfTy none "Request<'a>")),
               body := .mk [] (some (.call (.var s!"decode_{ps}_request")
                 [.var "chan", .var "msg", .var "handles"])) },
        .fn_ { attrs := [RustAttr.inlineAlways], vis := .priv, name := "control_handle",
               generics := [.lifetime "a"], params := [{ name := "chan", ty := handleRefTy (some "a") }],
               retTy := some (.assoc RustTy.selfTy none "ControlHandle<'a>"),
               body := controlBody } ] }

private def buildDecodeMethodStmts (mp : ReqMethodPlan) (mkTail : List RustStmt) : List RustStmt :=
  let rawHandleFs := mp.fields.filter (·.ty.isRawWithHandles)
  if !rawHandleFs.isEmpty then
    [ .comment "opaque handle-bearing field rejected: handles cannot be attenuated without typed decoding",
      retNone ]
  else
    let orderedFs := mp.fields
    let useCursor := orderedFs.any (·.ty.needsCursor)
    let curSetup :=
      if useCursor then
        [ letVar "__curry_cur" (.try_ (callPath (codecViewPath "DecodeCursor" ["new"])
            [.var "msg", .var "handles", intLit (16 + al8 mp.inlineSize)])) true ]
      else []
    let decodeStmts := orderedFs.flatMap (fun f =>
      emitDecodeStmts useCursor codecFuel f.ty (intLit f.offset) f.varName)
    curSetup ++ decodeStmts ++ mkTail

private def buildDecodeArmStmt (p : IrProtocol) (enumName : String) (useOutParam : Bool)
    (mp : ReqMethodPlan) : RustStmt :=
  let m := mp.method
  let ordName := ordinalConstName p.name m.name
  let fieldInits : List (String × Option RustExpr) :=
    [("txid", none)] ++
    mp.fields.map (fun f => (f.fieldName, some (.var f.varName))) ++
    (if m.hasResponse then
      [("responder", some (callPath (RustPath.plainAssoc (responderStructName p.name m.name) ["new"])
        [.var "chan", .var "txid"]))]
     else [])
  let valExpr := RustExpr.some_
    (.structLit (RustPath.plainAssoc enumName [variantIdent m.name]) fieldInits none)
  let retStmts : List RustStmt :=
    if useOutParam then
      [ .assign .assign (.unary .deref (.var "__curry_out")) valExpr,
        exprStmt (.return_ (some (RustExpr.some_ RustExpr.unit))) ]
    else
      [ exprStmt (.return_ (some valExpr)) ]
  ifStmt (.binary .eq (.var "__curry_ord") (.pathOf (RustPath.plain ordName)))
    (buildDecodeMethodStmts mp retStmts)

private def emitDecodeMethodFn (cfg : ServerConfig) (p : IrProtocol) (ps : String)
    (mp : ReqMethodPlan) : RustItem :=
  let m := mp.method
  let ms := toSnakeCase m.name
  let pfx := if ps.isEmpty then ms else s!"{ps}_{ms}"
  let valName := s!"validate_{pfx}_request"
  let valPath : RustPath :=
    if cfg.validatorCrate.isEmpty then RustPath.plain valName
    else RustPath.qual ["wire"] valName
  let twoWay := m.hasResponse
  let mBorrows := twoWay || mp.fields.any (·.ty.borrows)
  let ltOpt := if mBorrows then some "a" else none
  let fieldTys := mp.fields.map (fun f => f.ty.fieldTy ltOpt)
  let fieldExprs := mp.fields.map (fun f => RustExpr.var f.varName)
  let (outTy, outExpr) : RustTy × RustExpr :=
    if twoWay then
      let respTy := RustTy.named (RustPath.plain (responderStructName p.name m.name)) [.lifetime "a"]
      let respExpr := callPath (RustPath.plainAssoc (responderStructName p.name m.name) ["new"])
        [.var "chan", .var "txid"]
      (.tuple ([RustTy.u32] ++ fieldTys ++ [respTy]),
       .tuple ([.var "txid"] ++ fieldExprs ++ [respExpr]))
    else
      match fieldTys, fieldExprs with
      | [], [] => (.unit, .unit)
      | [t], [e] => (t, e)
      | ts, es => (.tuple ts, .tuple es)
  let params : List RustParam :=
    (if twoWay then [{ name := "chan", ty := handleRefTy (some "a") }] else []) ++
    [{ name := "msg", ty := RustTy.byteSlice ltOpt false },
     { name := "handles", ty := .ref ltOpt true (.slice handleInfoTy) }]
  let validateStmt := letVar "txid" (.try_ (callPath valPath [.var "msg", .var "handles"]))
  let bodyStmts := buildDecodeMethodStmts mp [exprStmt (.return_ (some (RustExpr.some_ outExpr)))]
  .fn_ {
    doc := [ s!"Validate `msg` / `handles` with [`{valName}`] and decode a single `{p.name}.{m.name}` request",
             s!"without materializing the full `{typeIdent p.name}Request` enum." ],
    attrs := [RustAttr.allow ["unused_mut", "unused_variables"], RustAttr.curryVerified],
    vis := .pub, name := s!"decode_{pfx}_request",
    generics := if mBorrows then [.lifetime "a"] else [],
    params := params,
    retTy := some (RustTy.option outTy),
    body := .mk (validateStmt :: bodyStmts) none }

/-- Partition `xs` into contiguous sub-lists of at most `n` elements (`n ≥ 1`). -/
private def splitIntoChunks {α : Type} (n : Nat) : List α → List (List α)
  | [] => []
  | xs =>
    let rec go : Nat → List α → List (List α)
      | 0, _ => []
      | _ + 1, [] => []
      | fuel + 1, ys =>
        let k := Nat.max 1 n
        ys.take k :: go fuel (ys.drop k)
    go (xs.length + 1) xs

private def emitChunkIdxHelpers (p : IrProtocol) (ps : String)
    (reqChunks : List (List ReqMethodPlan)) : List RustItem :=
  let ordPairs : List (String × Nat) :=
    (reqChunks.zipIdx).flatMap (fun (ch, idx) =>
      ch.map (fun mp => (ordinalConstName p.name mp.method.name, idx)))
  let mkOrdCheckStmts (pairs : List (String × Nat)) : List RustStmt :=
    pairs.map (fun (ordName, idx) =>
      ifStmt (.binary .eq (.var "__curry_ord") (.pathOf (RustPath.plain ordName)))
        [exprStmt (.return_ (some (RustExpr.some_ (intLit idx))))])
  let mkIdxFn (fnName docLine : String) (bodyStmts : List RustStmt) : RustItem :=
    .fn_ {
      doc := [docLine], attrs := [RustAttr.inlineNever], vis := .priv, name := fnName,
      params := [{ name := "__curry_ord", ty := RustTy.u64 }],
      retTy := some (RustTy.option RustTy.u32),
      body := .mk bodyStmts (some RustExpr.none_) }
  if ordPairs.length ≤ 8 then
    [ mkIdxFn s!"decode_{ps}_request_chunk_idx"
        s!"Map a validated request ordinal to its decoder chunk index for `{p.name}`."
        (mkOrdCheckStmts ordPairs) ]
  else
    let groups := (splitIntoChunks 8 ordPairs).zipIdx
    let subFns := groups.map (fun (grp, gIdx) =>
      mkIdxFn s!"decode_{ps}_request_chunk_idx_{gIdx}"
        s!"Map a validated request ordinal (group {gIdx}) to its decoder chunk index for `{p.name}`."
        (mkOrdCheckStmts grp))
    let dispatchStmts := groups.map (fun (_, gIdx) =>
      ifLetSomeStmt "__curry_ci" (.call (.var s!"decode_{ps}_request_chunk_idx_{gIdx}") [.var "__curry_ord"])
        [exprStmt (.return_ (some (RustExpr.some_ (.var "__curry_ci"))))])
    subFns ++
    [ mkIdxFn s!"decode_{ps}_request_chunk_idx"
        s!"Map a validated request ordinal to its decoder chunk index for `{p.name}`."
        dispatchStmts ]

private def buildIdxIfElseChain (ciVar : String) (mkCall : Nat → RustStmt) :
    List Nat → Option RustExpr
  | [] => none
  | [idx] =>
    some (.if_ (.binary .eq (.var ciVar) (intLit idx)) (.mk [mkCall idx] none) none)
  | idx :: rest =>
    some (.if_ (.binary .eq (.var ciVar) (intLit idx)) (.mk [mkCall idx] none)
      (buildIdxIfElseChain ciVar mkCall rest))

private def buildRangeExpr (mkBranch : String → RustBlock) :
    List (Nat × String) → Option RustExpr
  | [] => none
  | [(_, fnName)] => some (.block (mkBranch fnName))
  | (hi, fnName) :: rest =>
    some (.if_ (.binary .le (.var "__curry_ci") (intLit hi))
      (mkBranch fnName) (buildRangeExpr mkBranch rest))

private def emitChunkDispatchHelpers (p : IrProtocol) (ps : String) (reqTy : RustTy)
    (useOutParam : Bool) (numChunks : Nat) : List RustItem :=
  let baseParams : List RustParam :=
    [{ name := "chan", ty := handleRefTy (some "a") },
     { name := "txid", ty := RustTy.u32 },
     { name := "__curry_ord", ty := RustTy.u64 },
     { name := "msg", ty := RustTy.byteSlice (some "a") false },
     { name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) }]
  let dispBaseParams : List RustParam :=
    if useOutParam then
      baseParams ++ [{ name := "__curry_out", ty := .ref none true (RustTy.option reqTy) }]
    else baseParams
  let subParams : List RustParam := { name := "__curry_ci", ty := RustTy.u32 } :: dispBaseParams
  let topParams : List RustParam := if useOutParam then dispBaseParams else subParams
  let baseArgs : List RustExpr :=
    [.var "chan", .var "txid", .var "__curry_ord", .var "msg", .var "handles"]
  let callArgs : List RustExpr :=
    if useOutParam then baseArgs ++ [.var "__curry_out"] else baseArgs
  let mkChunkCall (idx : Nat) : RustStmt :=
    let call := RustExpr.call (.var s!"decode_{ps}_request_chunk_{idx}") callArgs
    if useOutParam then .let_ .wild none call else exprStmt (.return_ (some call))
  let mkRangeBranch (fnName : String) : RustBlock :=
    let call := RustExpr.call (.var fnName) (.var "__curry_ci" :: callArgs)
    if useOutParam then .mk [.let_ .wild none call] none
    else .mk [] (some call)
  let mkDispFn (fnName docLine : String) (params : List RustParam)
      (stmts : List RustStmt) (tail : Option RustExpr) : RustItem :=
    .fn_ {
      doc := [docLine],
      attrs := [RustAttr.allow ["unused_mut", "unused_variables"], RustAttr.inlineNever],
      vis := .priv, name := fnName, generics := [.lifetime "a"],
      params := params,
      retTy := some (if useOutParam then RustTy.option .unit else RustTy.option reqTy),
      body := .mk stmts tail }
  let defaultTail : RustExpr := if useOutParam then RustExpr.some_ RustExpr.unit else RustExpr.none_
  let ciStmts : List RustStmt :=
    if useOutParam then
      [letVar "__curry_ci" (.try_ (.call (.var s!"decode_{ps}_request_chunk_idx") [.var "__curry_ord"]))]
    else []
  if numChunks ≤ 3 then
    let chain := match buildIdxIfElseChain "__curry_ci" mkChunkCall (List.range numChunks) with
      | some e => [blockStmt e]
      | none => []
    [ mkDispFn s!"decode_{ps}_request_dispatch"
        s!"Dispatch a validated request to its budget-bounded decoder chunk for `{p.name}`."
        topParams (ciStmts ++ chain) (some defaultTail) ]
  else
    let groups0 := (splitIntoChunks 3 (List.range numChunks)).zipIdx
    let leafFns := groups0.map (fun (idxs, gIdx) =>
      let chain := match buildIdxIfElseChain "__curry_ci" mkChunkCall idxs with
        | some e => [blockStmt e]
        | none => []
      mkDispFn s!"decode_{ps}_request_dispatch_{gIdx}"
        s!"Dispatch request chunk group {gIdx} for `{p.name}`."
        subParams chain (some defaultTail))
    let nodes0 : List (Nat × String) := groups0.map (fun (idxs, gIdx) =>
      (idxs.foldl Nat.max 0, s!"decode_{ps}_request_dispatch_{gIdx}"))
    let rec buildTree : Nat → Nat → List (Nat × String) → List RustItem →
        (List (Nat × String) × List RustItem)
      | 0, _, nodes, acc => (nodes, acc)
      | fuel + 1, level, nodes, acc =>
        if nodes.length ≤ 3 then (nodes, acc)
        else
          let grouped := (splitIntoChunks 3 nodes).zipIdx
          let (nextNodes, newFns) := grouped.foldl (fun (ns, fs) (grp, gIdx) =>
            match grp with
            | [] => (ns, fs)
            | [single] => (ns ++ [single], fs)
            | _ =>
              let hi := grp.foldl (fun m (h, _) => Nat.max m h) 0
              let fnName := s!"decode_{ps}_request_dispatch_l{level}_{gIdx}"
              let docLine := s!"Dispatch request chunk subtree (level {level}, group {gIdx}) for `{p.name}`."
              let fnItem :=
                match buildRangeExpr mkRangeBranch grp with
                | some e =>
                  if useOutParam then mkDispFn fnName docLine subParams [blockStmt e] (some defaultTail)
                  else mkDispFn fnName docLine subParams [] (some e)
                | none => mkDispFn fnName docLine subParams [] (some defaultTail)
              (ns ++ [(hi, fnName)], fs ++ [fnItem])) ([], [])
          buildTree fuel (level + 1) nextNodes (acc ++ newFns)
    let (topNodes, midFns) := buildTree (nodes0.length + 1) 1 nodes0 []
    let topDoc := s!"Dispatch a validated request to its budget-bounded decoder chunk for `{p.name}`."
    let topFn :=
      match buildRangeExpr mkRangeBranch topNodes with
      | some e =>
        if useOutParam then mkDispFn s!"decode_{ps}_request_dispatch" topDoc topParams (ciStmts ++ [blockStmt e]) (some defaultTail)
        else mkDispFn s!"decode_{ps}_request_dispatch" topDoc topParams ciStmts (some e)
      | none => mkDispFn s!"decode_{ps}_request_dispatch" topDoc topParams ciStmts (some defaultTail)
    leafFns ++ midFns ++ [topFn]

private def emitDecodeRequestItems (cfg : ServerConfig) (p : IrProtocol)
    (plans : List ReqMethodPlan) (reqBorrows : Bool) : List RustItem :=
  let pn := typeIdent p.name
  let ps := toSnakeCase (shortName p.name)
  let enumName := s!"{pn}Request"
  let reqTy := RustTy.named (RustPath.plain enumName) (if reqBorrows then [.lifetime "a"] else [])
  let validatePath : RustPath :=
    if cfg.validatorCrate.isEmpty then RustPath.plain "validate_request"
    else RustPath.qual ["wire"] "validate_request"
  let hasCompoundFrame := plans.any (fun mp => mp.fields.any (·.ty.hasCompoundDecodeFrame))
  let reqHasHandles := plans.any (fun mp => mp.fields.any (·.ty.hasHandles))
  let reqChunks :=
    let base := planRequestChunks cfg.targetAbi plans
    if base.isEmpty && hasCompoundFrame && !plans.isEmpty then [plans] else base
  let useOutParam := !reqHasHandles && !hasCompoundFrame && reqChunks.length ≥ 2
  let useOutlinedDispatch := reqChunks.length ≥ 3
  let baseParams : List RustParam :=
    [{ name := "chan", ty := handleRefTy (some "a") },
     { name := "txid", ty := RustTy.u32 },
     { name := "__curry_ord", ty := RustTy.u64 },
     { name := "msg", ty := RustTy.byteSlice (some "a") false },
     { name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) }]
  let chunkParams :=
    if useOutParam then baseParams ++ [{ name := "__curry_out", ty := .ref none true (RustTy.option reqTy) }]
    else baseParams
  let chunkFns : List RustItem :=
    (reqChunks.zipIdx).map (fun (ch, idx) =>
      .fn_ {
        doc := [s!"Budget-bounded request-decoder chunk {idx} for `{p.name}`."]
        attrs := [RustAttr.allow ["unused_mut", "unused_variables"], RustAttr.inlineNever],
        vis := .priv, name := s!"decode_{ps}_request_chunk_{idx}", generics := [.lifetime "a"],
        params := chunkParams,
        retTy := some (if useOutParam then RustTy.option .unit else RustTy.option reqTy),
        body := .mk (ch.map (buildDecodeArmStmt p enumName useOutParam)) (some RustExpr.none_) })
  let chunkIdxFns : List RustItem :=
    if reqChunks.length ≥ 2 then emitChunkIdxHelpers p ps reqChunks else []
  let dispatchFns : List RustItem :=
    if useOutlinedDispatch then emitChunkDispatchHelpers p ps reqTy useOutParam reqChunks.length else []
  let ordStmt := letVar "__curry_ord" (.try_ (.call (.var "decode_msg_ordinal") [.var "msg"]))
  let ciStmt := letVar "__curry_ci" (.try_ (.call (.var s!"decode_{ps}_request_chunk_idx") [.var "__curry_ord"]))
  let outStmt := letVar "__curry_out" RustExpr.none_ true (some (RustTy.option reqTy))
  let (dispatchStmts, mainTail) : List RustStmt × RustExpr :=
    if plans.isEmpty then ([.let_ .wild none (.var "chan")], RustExpr.none_)
    else if reqChunks.isEmpty then (ordStmt :: plans.map (buildDecodeArmStmt p enumName false), RustExpr.none_)
    else if useOutlinedDispatch && useOutParam then
      let dispCall := .let_ .wild none (.call (.var s!"decode_{ps}_request_dispatch")
        [.var "chan", .var "txid", .var "__curry_ord", .var "msg", .var "handles",
         .unary .refMut (.var "__curry_out")])
      ([ordStmt, outStmt, dispCall], .var "__curry_out")
    else if useOutlinedDispatch then
      let tailCall := RustExpr.call (.var s!"decode_{ps}_request_dispatch")
        [.var "__curry_ci", .var "chan", .var "txid", .var "__curry_ord", .var "msg", .var "handles"]
      ([ordStmt, ciStmt], tailCall)
    else if useOutParam then
      let mkCall (idx : Nat) : RustStmt :=
        .let_ .wild none (.call (.var s!"decode_{ps}_request_chunk_{idx}")
          [.var "chan", .var "txid", .var "__curry_ord", .var "msg", .var "handles",
           .unary .refMut (.var "__curry_out")])
      let chainStmt : List RustStmt :=
        match buildIdxIfElseChain "__curry_ci" mkCall (List.range reqChunks.length) with
        | some e => [blockStmt e]
        | none => []
      ([ordStmt, ciStmt, outStmt] ++ chainStmt, .var "__curry_out")
    else if reqChunks.length ≥ 2 then
      let callStmts := (List.range reqChunks.length).map (fun idx =>
        ifStmt (.binary .eq (.var "__curry_ci") (intLit idx))
          [exprStmt (.return_ (some (.call (.var s!"decode_{ps}_request_chunk_{idx}")
            [.var "chan", .var "txid", .var "__curry_ord", .var "msg", .var "handles"])))])
      (ordStmt :: ciStmt :: callStmts, RustExpr.none_)
    else
      let singleStmts := ordStmt :: (reqChunks.zipIdx).map (fun (ch, idx) =>
        let cond := orChain (ch.map (fun mp =>
          .binary .eq (.var "__curry_ord")
            (.pathOf (RustPath.plain (ordinalConstName p.name mp.method.name)))))
        ifStmt cond
          [exprStmt (.return_ (some (.call (.var s!"decode_{ps}_request_chunk_{idx}")
            [.var "chan", .var "txid", .var "__curry_ord", .var "msg", .var "handles"])))])
      (singleStmts, RustExpr.none_)
  let mainFn : RustItem := .fn_ {
    doc := [ s!"Validate `msg` / `handles` with the verified wire validator and decode a typed `{enumName}`.",
             "Takes RAII ownership of transferred handles on `Some(...)`; returns `None` on rejection." ],
    attrs := [RustAttr.allow ["unused_mut", "unused_variables"], RustAttr.curryVerified],
    vis := .pub, name := s!"decode_{ps}_request", generics := [.lifetime "a"],
    params := [{ name := "chan", ty := handleRefTy (some "a") },
               { name := "msg", ty := RustTy.byteSlice (some "a") false },
               { name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) }],
    retTy := some (RustTy.option reqTy),
    body := .mk (letVar "txid" (.try_ (callPath validatePath [.var "msg", .var "handles"])) :: dispatchStmts)
      (some mainTail) }
  chunkIdxFns ++ chunkFns ++ dispatchFns ++ [mainFn] ++ plans.map (emitDecodeMethodFn cfg p ps)

/-- Emit all structured Rust AST server items for one protocol `p`. -/
def emitProtocolServerItems (cfg : ServerConfig) (lib : IrLibrary) (p : IrProtocol) : List RustItem :=
  let wrappers := payloadWrapperNames lib
  let pn := typeIdent p.name
  let ps := toSnakeCase (shortName p.name)
  let enumName := s!"{pn}Request"
  let reqs := p.methods.filter (·.hasRequest)
  let twoWays := reqs.filter (·.hasResponse)
  let plans := reqs.map (planRequestMethod lib wrappers cfg.useTypedEndpoints)
  let reqBorrows := plans.any (fun mp => mp.method.hasResponse || mp.fields.any (·.ty.borrows))
  let sharedHeader : List RustItem :=
    if !cfg.emitSharedMarker then []
    else
      let wireName := ((discoverableWireName? cfg.discoverables p.name).orElse
        (fun _ => p.discoverableName)).getD (p.name.replace "/" ".")
      [ mkProtocolNameConst s!"{ps.toUpper}_PROTOCOL_NAME" p.name wireName (some "static"),
        mkProtocolMarkerStruct s!"{pn}Marker"
          s!"Zero-sized protocol marker implementing [`FidlProtocol`] for `{p.name}`." ]
  let uniqueRespAlias : List RustItem :=
    match twoWays with
    | [m] => [ .typeAlias {
        doc := [s!"The unique two-way responder of protocol `{p.name}`."], vis := .pub,
        name := s!"{pn}Responder", generics := [.lifetime "a"],
        ty := RustTy.named (RustPath.plain (responderStructName p.name m.name)) [.lifetime "a"] } ]
    | _ => []
  let reqVariants : List RustVariant := plans.map (fun mp =>
    let m := mp.method
    let twoWay := m.hasResponse
    let fieldDecls : List RustField :=
      { doc := [s!"Transaction ID ({if twoWay then "non-zero" else "always `0`"})."],
        vis := .priv, name := "txid", ty := RustTy.u32 } ::
      mp.fields.map (fun f =>
        { doc := [s!"`{f.fidlName}`."], vis := .priv, name := f.fieldName, ty := f.ty.fieldTy (some "a") }) ++
      (if twoWay then
        [{ doc := ["Typed responder for this transaction."], vis := .priv, name := "responder",
           ty := RustTy.named (RustPath.plain (responderStructName p.name m.name)) [.lifetime "a"] }]
       else [])
    { doc := [s!"`{m.name}` ({if twoWay then "two-way" else "one-way"}, ordinal `{hexLit m.ordinal}`)."],
      name := variantIdent m.name, kind := .named fieldDecls })
  let reqEnum : RustItem := .enum_ {
    doc := [s!"A validated, decoded request of protocol `{p.name}` borrowing its message."],
    vis := .pub, name := enumName, generics := if reqBorrows then [.lifetime "a"] else [],
    variants := reqVariants }
  let ltOpt := if reqBorrows then some "a" else none
  let reqImpl : RustItem := .impl_ {
    generics := if reqBorrows then [.lifetime "a"] else [],
    selfTy := RustTy.named (RustPath.plain enumName) (if reqBorrows then [.lifetime "a"] else []),
    items :=
      [ .fn_ {
          doc := [s!"See [`decode_{ps}_request`]."], attrs := [RustAttr.inlineAlways],
          vis := .pub, name := "decode",
          params :=
            [{ name := "chan", ty := handleRefTy (some (if reqBorrows then "a" else "_")) },
             { name := "msg", ty := RustTy.byteSlice ltOpt false },
             { name := "handles", ty := .ref ltOpt true (.slice handleInfoTy) }],
          retTy := some (RustTy.option RustTy.selfTy),
          body := .mk [] (some (.call (.var s!"decode_{ps}_request")
            [.var "chan", .var "msg", .var "handles"])) } ] }
  sharedHeader ++ [emitFidlProtocolImpl p reqBorrows] ++
  twoWays.flatMap (emitResponderItems cfg lib wrappers p) ++ uniqueRespAlias ++
  [reqEnum, reqImpl] ++ emitDecodeRequestItems cfg p plans reqBorrows ++
  emitEventSenderItems cfg lib wrappers p

/-! ## 4. Public Facet Entry Points & Emitter Invariants -/

/-- Emit all structured Rust AST server items for every protocol in `lib`. -/
def emitServerItems (cfg : ServerConfig) (lib : IrLibrary) : List RustItem :=
  let hasAnyRequest := lib.protocols.any (fun p => p.methods.any (·.hasRequest))
  let ordHelper : List RustItem :=
    if hasAnyRequest then
      [ .fn_ {
          doc := ["Read the 64-bit FIDL transactional method ordinal at byte offset 8 of `msg`."],
          attrs := [RustAttr.inlineNever],
          vis := .priv, name := "decode_msg_ordinal",
          params := [{ name := "msg", ty := RustTy.byteSlice none false }],
          retTy := some (RustTy.option RustTy.u64),
          body := .mk [] (some (callPath (codecViewPath "u64_at") [.var "msg", intLit 8])) } ]
    else []
  let protoItems := lib.protocols.flatMap (emitProtocolServerItems cfg lib)
  let singleAlias : List RustItem :=
    match lib.protocols with
    | [p] =>
      let ps := toSnakeCase (shortName p.name)
      [ .use_ {
          doc := ["Decoder of the library's only protocol."], vis := .pub, modulePath := ["self"],
          items := [{ name := s!"decode_{ps}_request", alias := some "decode_request" }] } ]
    | _ => []
  ordHelper ++ protoItems ++ singleAlias

/-- Build a complete `RustModule` for the server facet of `lib`. -/
def emitServerModule (cfg : ServerConfig) (lib : IrLibrary) : RustModule :=
  let ordNames := dedupStrings (lib.protocols.flatMap (fun p =>
    p.methods.map (fun m => ordinalConstName p.name m.name)))
  let explicitUses : List RustUse :=
    if cfg.validatorCrate.isEmpty then []
    else
      [ { doc := ["The verified validator crate these bindings sit on."], vis := .pub,
          modulePath := [], items := [{ name := cfg.validatorCrate, alias := some "wire" }] } ] ++
      (if ordNames.isEmpty then []
       else [ { doc := ["Method ordinals re-exported from the verified validator crate."],
                vis := .pub, modulePath := [cfg.validatorCrate],
                items := ordNames.map (fun n => { name := n }) } ])
  { doc :=
      [ s!"Thin typed `#![no_std]` FIDL v2 server bindings for library `{lib.name}`.",
        "",
        "GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT." ],
    innerAttrs := standaloneInnerAttrs cfg.standaloneModule,
    explicitUses := explicitUses,
    items := emitServerItems cfg lib }

/-- Render the complete Rust server bindings module for `lib` via `Imports` + `Print`. -/
def renderServerModule (cfg : ServerConfig) (lib : IrLibrary) : String :=
  renderModule (emitServerModule cfg lib) cfg.lineWidth

theorem emitServerModule_standalone_forbids_unsafe (cfg : ServerConfig) (lib : IrLibrary)
    (h : cfg.standaloneModule = true) :
    (emitServerModule cfg lib).innerAttrs =
      [ RustAttr.noStd, RustAttr.innerAttr "forbid(unsafe_code)",
        RustAttr.allowInner ["unused_crate_dependencies"] ] := by
  simp [emitServerModule, standaloneInnerAttrs, h]

theorem emitServerModule_embedded_no_inner_attrs (cfg : ServerConfig) (lib : IrLibrary)
    (h : cfg.standaloneModule = false) :
    (emitServerModule cfg lib).innerAttrs = [] := by
  simp [emitServerModule, standaloneInnerAttrs, h]

end FidlgenCurry.Codegen.Rust.Facets.Server
