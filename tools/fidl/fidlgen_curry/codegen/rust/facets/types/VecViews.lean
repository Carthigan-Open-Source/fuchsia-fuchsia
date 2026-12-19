-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Classify
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Codec

/-!
# Structured Rust AST Facet: Per-Declaration Vector Views (`VecViews`)

Architecture-neutral, 100% `#![no_std]` `#![forbid(unsafe_code)]` AST emitters for:
* Per-declaration handle vector view wrappers (`<Handle>Vec<'a>` / `Opt<Handle>Vec<'a>`),
* Per-declaration compound vector view wrappers (`<Compound>Vec<'a>` / `Opt<Compound>Vec<'a>`).
-/

open FidlgenCurry.Ir
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis

namespace FidlgenCurry.Codegen.Rust.Facets.Types

/-! ## 1. Shared Vector-View Shell & `Iterator` Helpers -/

private def mkVecViewStruct (vname kindLabel : String) (attrs : List RustAttr := []) : RustItem :=
  .struct_ {
    doc := [s!"Zero-copy validated cursor over a FIDL {kindLabel} vector (`{vname}`)."]
    attrs := attrs
    vis := .pub
    name := vname
    generics := [.lifetime "a"]
    kind := .named [
      { vis := .priv, name := "inner", ty := RustTy.named (RustPath.plain s!"{vname}Inner") [.lifetime "a"] },
      { vis := .priv, name := "index", ty := RustTy.usize }
    ]
  }

private def emitFromSliceAndLenMethods (vname iname : String) (sliceTy : RustTy)
    (isConstFromSlice : Bool) : List RustImplItem :=
  [ .fn_ {
      doc := [s!"Wrap a caller-supplied slice as a `{vname}`."]
      attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
      vis := .pub
      isConst := isConstFromSlice
      name := "from_slice"
      params := [{ name := "s", ty := sliceTy }]
      retTy := some RustTy.selfTy
      body := .mk [] (some (.structLit (RustPath.plain "Self")
        [("inner", some (callPath (RustPath.plainAssoc iname ["Slice"]) [.var "s"])),
         ("index", some (intLit 0))] none))
    } ]

private def emitLenAndIsEmptyMethods (iname : String) : List RustImplItem :=
  [ .fn_ {
      doc := ["Total number of elements in the vector."]
      attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
      vis := .pub
      isConst := true
      name := "len"
      selfParam := .ref none
      retTy := some RustTy.usize
      body := .mk [] (some (.match_ (.unary .ref (.field (.var "self") "inner")) [
        .mk (.structPat (RustPath.plainAssoc iname ["Wire"]) [("count", none)] true) none (.unary .deref (.var "count")),
        .mk (.tupleStruct (RustPath.plainAssoc iname ["Slice"]) [.ident "s" false]) none (.method (.var "s") "len")
      ]))
    },
    .fn_ {
      doc := ["Returns `true` if the vector has no elements."]
      attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
      vis := .pub
      isConst := true
      name := "is_empty"
      selfParam := .ref none
      retTy := some RustTy.bool
      body := .mk [] (some (.binary .eq (.method (.var "self") "len") (intLit 0)))
    } ]

private def emitIterImpl (vname : String) (elemTy : RustTy) : RustItem :=
  .impl_ {
    generics := [.lifetime "a"]
    traitPath := some (iterTraitPath, [])
    selfTy := RustTy.named (RustPath.plain vname) [.lifetime "a"]
    items := [
      .type_ { vis := .priv, name := "Item", ty := elemTy },
      .fn_ {
        attrs := [RustAttr.inlineAlways]
        vis := .priv
        name := "next"
        selfParam := .refMut none
        retTy := some (RustTy.option (.path (RustPath.plainAssoc "Self" ["Item"]) []))
        body := .mk [] (some (callPath (RustPath.plainAssoc vname ["next"]) [.var "self"]))
      }
    ]
  }

/-! ## 2. Handle Vector Views (`<Handle>Vec<'a>` / `Opt<Handle>Vec<'a>`) -/

private def emitHandleVecWireNext (spec : HandleVecSpec) : List RustStmt :=
  match spec.arrayLen? with
  | none =>
    let takeSlot :=
      [ letVar "slot" (.try_ (.method (.var "handles") "get_mut" [.unary .deref (.var "hidx")])),
        .assign .addAssign (.field (.var "self") "index") (intLit 1),
        .assign .addAssign (.unary .deref (.var "hidx")) (intLit 1),
        letVar "raw" (.method (.var "slot") "take_handle") ]
    let optTagPrefix (absentVal : RustExpr) : List RustStmt :=
      [ retNoneIf (.binary .ge (.field (.var "self") "index") (.unary .deref (.var "count"))),
        letVar "tag" (.try_ (callPath (codecViewPath "u32_at")
          [.var "hdrs", .try_ (.method (.field (.var "self") "index") "checked_mul" [intLit 4])])),
        ifStmt (.binary .eq (.var "tag") (intLit 0))
          [ .assign .addAssign (.field (.var "self") "index") (intLit 1),
            exprStmt (.return_ (some (RustExpr.some_ absentVal))) ] ]
    match spec.hk, spec.elemNullable with
    | .generic, false =>
      [ .let_ .wild none (.var "hdrs"),
        retNoneIf (.binary .ge (.field (.var "self") "index") (.unary .deref (.var "count"))) ] ++
      takeSlot ++
      [ exprStmt (.return_ (some (.method (callPath (zxPath "Handle" ["try_from"]) [.var "raw"]) "ok"))) ]
    | .generic, true =>
      optTagPrefix (callPath (zxPath "NullableHandle" ["invalid"])) ++
      takeSlot ++
      [ exprStmt (.return_ (some (RustExpr.some_ (.var "raw")))) ]
    | _, false =>
      [ .let_ .wild none (.var "hdrs"),
        retNoneIf (.binary .ge (.field (.var "self") "index") (.unary .deref (.var "count"))) ] ++
      takeSlot ++
      [ exprStmt (.return_ (some (RustExpr.some_ (spec.hk.fromNullableTypedExpr (.var "raw"))))) ]
    | _, true =>
      optTagPrefix RustExpr.none_ ++
      takeSlot ++
      [ exprStmt (.return_ (some (RustExpr.some_ (RustExpr.some_ (spec.hk.fromNullableTypedExpr (.var "raw")))))) ]
  | some n =>
    let takeOne (j : Nat) : List RustStmt :=
      let vName := s!"e_{j}"
      let takePresentExpr (rawE : RustExpr) : RustExpr :=
        match spec.hk, spec.elemNullable with
        | .generic, false => .try_ (.method (callPath (zxPath "Handle" ["try_from"]) [rawE]) "ok")
        | .generic, true => rawE
        | _, false => spec.hk.fromNullableTypedExpr rawE
        | _, true => RustExpr.some_ (spec.hk.fromNullableTypedExpr rawE)
      let takeSlotStmts (rawVar : String) : List RustStmt :=
        [ letVar s!"slot_{j}" (.try_ (.method (.var "handles") "get_mut" [.unary .deref (.var "hidx")])),
          .assign .addAssign (.unary .deref (.var "hidx")) (intLit 1),
          letVar rawVar (.method (.var s!"slot_{j}") "take_handle") ]
      if !spec.elemNullable then
        takeSlotStmts s!"raw_{j}" ++
        [ letVar vName (takePresentExpr (.var s!"raw_{j}")) ]
      else
        let absentVal : RustExpr :=
          match spec.hk with
          | .generic => callPath (zxPath "NullableHandle" ["invalid"])
          | _ => RustExpr.none_
        let slotOff := .try_ (.method (.try_ (.method (.var "base_slot") "checked_add" [intLit j]))
          "checked_mul" [intLit 4])
        [ letVar s!"tag_{j}" (.try_ (callPath (codecViewPath "u32_at") [.var "hdrs", slotOff])),
          letVar vName
            (.if_ (.binary .eq (.var s!"tag_{j}") (intLit 0))
              (.mk [] (some absentVal))
              (some (.block (.mk (takeSlotStmts s!"raw_{j}") (some (takePresentExpr (.var s!"raw_{j}"))))))) ]
    let prelude : List RustStmt :=
      (if !spec.elemNullable then [.let_ .wild none (.var "hdrs")] else []) ++
      [ retNoneIf (.binary .ge (.field (.var "self") "index") (.unary .deref (.var "count"))) ] ++
      (if spec.elemNullable then
        [ letVar "base_slot" (.try_ (.method (.field (.var "self") "index") "checked_mul" [intLit n])) ]
       else [])
    let idxs := List.range n
    prelude ++
    idxs.flatMap takeOne ++
    [ .assign .addAssign (.field (.var "self") "index") (intLit 1),
      exprStmt (.return_ (some (RustExpr.some_ (.array (idxs.map (fun j => RustExpr.var s!"e_{j}")))))) ]

private def emitHandleVecCountStmts (elemNullable : Bool) (arrayLen? : Option Nat := none) : List RustStmt :=
  let (slotsDecl, slotsVar) : List RustStmt × String :=
    match arrayLen? with
    | some n => ([letVar "__ct_slots" (.try_ (.method (.var "__ct_cnt") "checked_mul" [intLit n]))], "__ct_slots")
    | none => ([], "__ct_cnt")
  slotsDecl ++
  if elemNullable then
    [ letVar "__ct_nh" (intLit 0) true (some RustTy.usize),
      letVar "__ct_i" (intLit 0) true (some RustTy.usize),
      .while_ (.binary .lt (.var "__ct_i") (.var slotsVar)) (.mk [
        letVar "__ct_tg" (.try_ (callPath (codecViewPath "u32_at")
          [.var "__ct_hdrs", .binary .mul (.var "__ct_i") (intLit 4)])),
        .expr (.if_ (.binary .eq (.var "__ct_tg") (.pathOf (wirePath "FIDL_HANDLE_PRESENT")))
          (.mk [.assign .addAssign (.var "__ct_nh") (intLit 1)] none)
          (some (.if_ (.binary .ne (.var "__ct_tg") (.pathOf (wirePath "FIDL_HANDLE_ABSENT")))
            (.mk [retNone] none) none))) false,
        .assign .addAssign (.var "__ct_i") (intLit 1)
      ] none) ]
  else
    [ letVar "__ct_i" (intLit 0) true (some RustTy.usize),
      .while_ (.binary .lt (.var "__ct_i") (.var slotsVar)) (.mk [
        retNoneIf (.binary .ne (.try_ (callPath (codecViewPath "u32_at")
          [.var "__ct_hdrs", .binary .mul (.var "__ct_i") (intLit 4)]))
          (.pathOf (wirePath "FIDL_HANDLE_PRESENT"))),
        .assign .addAssign (.var "__ct_i") (intLit 1)
      ] none),
      letVar "__ct_nh" (.var slotsVar) ]

private def emitHandleVecCodecMethods (spec : HandleVecSpec) : List RustImplItem :=
  let slotSz : Nat := 4 * (spec.arrayLen?.getD 1)
  let decViewStep :=
    [ letVar "__ct_v" (.try_ (callPath (codecViewPath "vec_view")
        [.var "__ct_msg", .var "off", .unary .refMut (.var "__ct_ool"), intLit slotSz, .var "max_len"])),
      letVar "__ct_hdrs" (.method (.var "__ct_v") "as_bytes"),
      letVar "__ct_cnt" (.method (.var "__ct_v") "len") ]
  let encBodyStmts : List RustStmt :=
    match spec.arrayLen? with
    | none =>
      letVar "h" (okOrStatus (.method (.var "self") "next") "INVALID_ARGS") ::
      emitHandleEncodeExprStmts spec.hk
        (.var "expected_type") (.var "expected_rights") spec.elemNullable
        (.binary .add (.var "start") (.binary .mul (.var "i") (intLit 4))) (.var "h")
    | some n =>
      let elemOff (j : Nat) : RustExpr :=
        .binary .add (.binary .add (.var "start") (.binary .mul (.var "i") (intLit slotSz))) (intLit (j * 4))
      letVar "arr" (okOrStatus (.method (.var "self") "next") "INVALID_ARGS") ::
      letVar "it" (.method (.var "arr") "into_iter") true ::
      (List.range n).flatMap (fun j =>
        let hv := s!"h_{j}"
        letVar hv (okOrStatus (.method (.var "it") "next") "INVALID_ARGS") ::
        emitHandleEncodeExprStmts spec.hk
          (.var "expected_type") (.var "expected_rights") spec.elemNullable
          (elemOff j) (.var hv))
  let curParam : RustParam := { name := "cur", ty := .ref none true (decodeCursorTy (some "a")) }
  let typeRightsParams : List RustParam :=
    [ { name := "expected_type", ty := objectTypeTy },
      { name := "expected_rights", ty := rightsTy } ]
  let finishWire := RustExpr.some_ (callPath (RustPath.plainAssoc "Self" ["from_wire"])
    [.var "__ct_hdrs", .var "__ct_hs", .var "__ct_cnt"])
  [ mkCodecFn .pubCrate "decode_at"
      ([curParam, { name := "off", ty := RustTy.usize }, { name := "max_len", ty := RustTy.usize }] ++ typeRightsParams)
      (RustTy.option RustTy.selfTy)
      (.mk (emitCurOolStep "cur" decViewStep ++ emitHandleVecCountStmts spec.elemNullable spec.arrayLen? ++ [
        letVar "__ct_hs" (.try_ (.method (.var "cur") "take_handle_slice" [.var "__ct_nh"])),
        retNoneIfNot (callPath (codecViewPath "validate_handle_slice_checked")
          [.var "__ct_hs", .var "expected_type", .var "expected_rights"])
      ]) (some finishWire)),
    mkCodecFn .pubCrate "decode_env_at"
      ([curParam, { name := "off", ty := RustTy.usize }, { name := "env_off", ty := RustTy.usize },
        { name := "max_len", ty := RustTy.usize }] ++ typeRightsParams)
      (RustTy.option RustTy.selfTy)
      (.mk (emitCurOolStep "cur" decViewStep ++
        [ retNoneIfNot (.method (.var "cur") "verify_env_ool_exact" [.var "off", .var "env_off"]) ] ++
        emitHandleVecCountStmts spec.elemNullable spec.arrayLen? ++ [
        letVar "__ct_hs" (.try_ (.method (.var "cur") "take_env_handles" [.var "env_off"])),
        retNoneIf (.binary .ne (.method (.var "__ct_hs") "len") (.var "__ct_nh")),
        retNoneIfNot (callPath (codecViewPath "validate_handle_slice_checked")
          [.var "__ct_hs", .var "expected_type", .var "expected_rights"])
      ]) (some finishWire)),
    mkCodecFn .pubCrate "encode_at"
      (codecEncodeParams true ++ [{ name := "max_len", ty := RustTy.usize }] ++ typeRightsParams)
      unitResultTy
      (.mk [
        letVar "len" (.method (.var "self") "len"),
        letVar "start" (.try_ (callPath (codecEncPath "alloc_vec_ool")
          [.var "buf", .var "off", .var "ool", .var "len", intLit slotSz, .var "max_len"])),
        letVar "body_bytes" (okOrStatus (.method (.var "len") "checked_mul" [intLit slotSz]) "OUT_OF_RANGE"),
        retErrIfNot (callPath (codecEncPath "zero_range") [.var "buf", .var "start", .var "body_bytes"])
          "BUFFER_TOO_SMALL",
        letVar "i" (intLit 0) true (some RustTy.usize),
        .while_ (.binary .lt (.var "i") (.var "len")) (.mk (
          encBodyStmts ++ [.assign .addAssign (.var "i") (intLit 1)]) none)
      ] (some (RustExpr.ok RustExpr.unit)))
      (.value true)
      [RustAttr.allow ["dead_code", "unused_variables"], RustAttr.inlineNever] ]

/-- Emit `<Handle>VecInner<'a>`, `pub struct <Handle>Vec<'a>`, its inherent accessors &
    `decode_at` / `decode_env_at` / `encode_at`, and `core::iter::Iterator`. -/
def emitHandleVecItems (spec : HandleVecSpec) : List RustItem :=
  let vname := spec.typeName
  let iname := s!"{vname}Inner"
  let elemTy :=
    match spec.arrayLen? with
    | some n => .array (spec.hk.rustTy spec.elemNullable) (toString n)
    | none => spec.hk.rustTy spec.elemNullable
  let selfTy := RustTy.named (RustPath.plain vname) [.lifetime "a"]
  let sliceTy := .ref (some "a") true (.slice (RustTy.option elemTy))
  [ .enum_ {
      vis := .priv
      name := iname
      generics := [.lifetime "a"]
      variants := [
        { name := "Wire"
          kind := .named [
            { vis := .priv, name := "hdrs", ty := RustTy.byteSlice (some "a") false },
            { vis := .priv, name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) },
            { vis := .priv, name := "count", ty := RustTy.usize },
            { vis := .priv, name := "hidx", ty := RustTy.usize }
          ] },
        { name := "Slice", kind := .tuple [sliceTy] }
      ]
    },
    mkVecViewStruct vname "handle",
    .impl_ {
      generics := [.lifetime "a"]
      selfTy := selfTy
      items :=
        emitFromSliceAndLenMethods vname iname sliceTy false ++
        [ .fn_ {
            attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
            vis := .pubCrate
            name := "from_wire"
            params := [
              { name := "hdrs", ty := RustTy.byteSlice (some "a") false },
              { name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) },
              { name := "count", ty := RustTy.usize }
            ]
            retTy := some RustTy.selfTy
            body := .mk [] (some (.structLit (RustPath.plain "Self")
              [("inner", some (.structLit (RustPath.plainAssoc iname ["Wire"])
                [("hdrs", some (.var "hdrs")), ("handles", some (.var "handles")),
                 ("count", some (.var "count")), ("hidx", some (intLit 0))] none)),
               ("index", some (intLit 0))] none))
          } ] ++
        emitLenAndIsEmptyMethods iname ++
        [ .fn_ {
            doc := ["Yield the next handle element and advance the cursor."]
            attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
            vis := .pub
            name := "next"
            selfParam := .refMut none
            retTy := some (RustTy.option elemTy)
            body := .mk [] (some (.match_ (.unary .refMut (.field (.var "self") "inner")) [
              .mk (.structPat (RustPath.plainAssoc iname ["Wire"])
                  [("hdrs", none), ("handles", none), ("count", none), ("hidx", none)] false)
                none (.block (.mk (emitHandleVecWireNext spec) none)),
              .mk (.tupleStruct (RustPath.plainAssoc iname ["Slice"]) [.ident "s" false])
                none (.block (.mk [
                  letVar "slot" (.try_ (.method (.var "s") "get_mut" [.field (.var "self") "index"])),
                  .assign .addAssign (.field (.var "self") "index") (intLit 1)
                ] (some (.method (.var "slot") "take"))))
            ]))
          } ] ++
        emitHandleVecCodecMethods spec
    },
    emitIterImpl vname elemTy ]

/-! ## 3. Compound Vector Views (`<Compound>Vec<'a>` / `Opt<Compound>Vec<'a>`) -/

/-- Decode one compound element using `curRefVar : &mut DecodeCursor<'a>` at `offVar`. -/
private def emitCompoundVecElemDecode (spec : CompoundVecSpec) (curRefVar offVar outVar : String) :
    List RustStmt :=
  match spec.kind with
  | .boxKind =>
    [ letVar "__ct_pres" (.try_ (.method (.var curRefVar) "u64_at" [.var offVar])),
      letVar outVar
        (.if_ (.binary .eq (.var "__ct_pres") (intLit 0))
          (.mk [] (some RustExpr.none_))
          (some (.if_ (.binary .eq (.var "__ct_pres") (.pathOf (wirePath "FIDL_ALLOC_PRESENT")))
            (.mk (emitCurOolStep curRefVar (emitBoxClaimStep "__ct_boff" (al8 spec.elemInlineSz)))
              (some (RustExpr.some_ (.try_ (callPath (RustPath.plainAssoc spec.rsName ["decode_at"])
                [.var curRefVar, .var "__ct_boff"])))))
            (some (.block (.mk [retNone] none)))))) ]
  | .unionKind =>
    if spec.elemNullable then
      [ letVar "__ct_utag" (.try_ (.method (.var curRefVar) "union_tag" [.var offVar])),
        letVar outVar
          (.if_ (.method (.var "__ct_utag") "is_absent")
            (.mk [] (some RustExpr.none_))
            (some (.block (.mk [] (some (RustExpr.some_
              (.try_ (callPath (RustPath.plainAssoc spec.rsName ["decode_at"])
                [.var curRefVar, .var offVar])))))))) ]
    else
      [ letVar outVar (.try_ (callPath (RustPath.plainAssoc spec.rsName ["decode_at"])
          [.var curRefVar, .var offVar])) ]
  | .structKind | .tableKind =>
    [ letVar outVar (.try_ (callPath (RustPath.plainAssoc spec.rsName ["decode_at"])
        [.var curRefVar, .var offVar])) ]

private def emitCompoundVecElemEncode (spec : CompoundVecSpec) (valVar offExpr : RustExpr) :
    List RustStmt :=
  let hArgs := if spec.elemHasHandles then [.var "handles", .var "hcount"] else []
  match spec.kind with
  | .boxKind =>
    [ ifLetSomeStmt "__ct_box" valVar
        (emitBoxEncodeStmts (al8 spec.elemInlineSz) offExpr "__ct_box" hArgs) ]
  | .unionKind =>
    wrapNullableStmts spec.elemNullable "__ct_uv" valVar (fun v =>
      [tryStmt (.method v "encode_at" ([.var "buf", offExpr, .var "ool"] ++ hArgs))])
  | .structKind | .tableKind =>
    [ tryStmt (.method valVar "encode_at" ([.var "buf", offExpr, .var "ool"] ++ hArgs)) ]

private def emitCompoundVecWireNext (spec : CompoundVecSpec) : List RustStmt :=
  let slotSz := spec.slotSize
  let initCur : List RustStmt :=
    if spec.elemHasHandles then
      [ letVar "rem_h" (callPath memTakePath [.var "handles"]),
        letVar "sub_cur" (.try_ (callPath (codecViewPath "DecodeCursor" ["new"])
          [.var "msg", .var "rem_h", .unary .deref (.var "cur_ool")])) true ]
    else
      [ letVar "sub_cur" (.try_ (callPath (codecViewPath "DecodeCursor" ["new_decoded_value"])
          [.var "msg", .unary .deref (.var "cur_ool")])) true ]
  let saveCur : List RustStmt :=
    [ .assign .assign (.unary .deref (.var "cur_ool")) (.method (.var "sub_cur") "ool") ] ++
    (if spec.elemHasHandles then
      [ .let_ (.tuple [.wild, .ident "rest_h" false]) none (.method (.var "sub_cur") "into_parts"),
        .assign .assign (.unary .deref (.var "handles")) (.var "rest_h") ]
     else [])
  [ retNoneIf (.binary .ge (.field (.var "self") "index") (.unary .deref (.var "count"))),
    letVar "elem_off" (.try_ (.method (.var "elems_off") "checked_add"
      [.try_ (.method (.field (.var "self") "index") "checked_mul" [intLit slotSz])])) ] ++
  initCur ++
  [ letVar "__sc_ref" (.unary .refMut (.var "sub_cur")) ] ++
  emitCompoundVecElemDecode spec "__sc_ref" "elem_off" "val" ++
  saveCur ++
  [ .assign .addAssign (.field (.var "self") "index") (intLit 1),
    exprStmt (.return_ (some (RustExpr.some_ (.var "val")))) ]

private def emitCompoundVecGetMethod (spec : CompoundVecSpec) (iname : String) (elemTy : RustTy) :
    List RustImplItem :=
  if spec.elemHasHandles then []
  else
    let slotSz := spec.slotSize
    let wireGet : RustBlock :=
      if !spec.elemHasOol then
        .mk ([
          retNoneIf (.binary .ge (.var "i") (.var "count")),
          letVar "elem_off" (.try_ (.method (.var "elems_off") "checked_add"
            [.try_ (.method (.var "i") "checked_mul" [intLit slotSz])])),
          letVar "sub_cur" (.try_ (callPath (codecViewPath "DecodeCursor" ["new_decoded_value"])
            [.var "msg", .var "start_ool"])) true,
          letVar "__sc_ref" (.unary .refMut (.var "sub_cur"))
        ] ++ emitCompoundVecElemDecode spec "__sc_ref" "elem_off" "val")
        (some (RustExpr.some_ (.var "val")))
      else
        .mk [
          retNoneIf (.binary .ge (.var "i") (.var "count")),
          letVar "cur" (callPath (RustPath.plainAssoc "Self" ["from_wire"])
            [.var "msg", .var "elems_off", .var "start_ool", .var "count"]) true,
          letVar "k" (intLit 0) true (some RustTy.usize),
          .while_ (.binary .lt (.var "k") (.var "i")) (.mk [
            .let_ .wild none (.try_ (.method (.var "cur") "next")),
            .assign .addAssign (.var "k") (intLit 1)
          ] none)
        ] (some (.method (.var "cur") "next"))
    [ .fn_ {
        doc := ["Read element `i`, returning `None` if `i >= self.len()`."]
        attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
        vis := .pub
        name := "get"
        selfParam := .ref none
        params := [{ name := "i", ty := RustTy.usize }]
        retTy := some (RustTy.option elemTy)
        body := .mk [] (some (.match_ (.field (.var "self") "inner") [
          .mk (.structPat (RustPath.plainAssoc iname ["Wire"])
              [("msg", none), ("elems_off", none), ("start_ool", none), ("count", none)] true)
            none (.block wireGet),
          .mk (.tupleStruct (RustPath.plainAssoc iname ["Slice"]) [.ident "s" false])
            none (.method (.method (.var "s") "get" [.var "i"]) "copied")
        ]))
      } ]

private def emitCompoundVecDecAtBody (spec : CompoundVecSpec) (decViewStep : List RustStmt) :
    RustBlock :=
  let slotSz := spec.slotSize
  let finishNoH := RustExpr.some_ (callPath (RustPath.plainAssoc "Self" ["from_wire"])
    [.method (.var "cur") "msg", .var "__ct_eoff", .var "__ct_sub", .var "__ct_cnt"])
  if !spec.elemHasHandles && !spec.elemHasOol then
    .mk (emitCurOolStep "cur" decViewStep) (some finishNoH)
  else if !spec.elemHasHandles then
    let skipLoop :=
      [ letVar "__sk_i" (intLit 0) true (some RustTy.usize),
        .while_ (.binary .lt (.var "__sk_i") (.var "__ct_cnt")) (.mk ([
          letVar "__sk_eo" (.try_ (.method (.var "__ct_eoff") "checked_add"
            [.try_ (.method (.var "__sk_i") "checked_mul" [intLit slotSz])]))
        ] ++ emitCompoundVecElemDecode spec "cur" "__sk_eo" "__sk_v" ++ [
          .let_ .wild none (.var "__sk_v"),
          .assign .addAssign (.var "__sk_i") (intLit 1)
        ]) none) ]
    .mk (emitCurOolStep "cur" decViewStep ++ skipLoop) (some finishNoH)
  else
    let skipElem : List RustStmt :=
      match spec.kind with
      | .boxKind =>
        let alSz := al8 spec.elemInlineSz
        [ letVar "__sk_bp" (.try_ (callPath (codecViewPath "u64_at") [.var "__ct_msg", .var "__sk_eo"])),
          .expr (.if_ (.binary .eq (.var "__sk_bp") (.pathOf (wirePath "FIDL_ALLOC_PRESENT")))
            (.mk [ letVar "__sk_bo" (.var "__ct_ool"),
                   letVar "__sk_bn" (.try_ (.method (.var "__sk_bo") "checked_add" [intLit alSz])),
                   retNoneIf (.binary .gt (.var "__sk_bn") (.method (.var "__ct_msg") "len")),
                   .assign .assign (.var "__ct_ool") (.var "__sk_bn"),
                   tryStmt (callPath (RustPath.plainAssoc spec.rsName ["skip_at"])
                     [.var "__ct_msg", .var "__sk_bo", .unary .refMut (.var "__ct_ool"), .unary .refMut (.var "__ct_nh")]) ] none)
            (some (.if_ (.binary .ne (.var "__sk_bp") (intLit 0)) (.mk [retNone] none) none))) false ]
      | _ =>
        [ tryStmt (callPath (RustPath.plainAssoc spec.rsName ["skip_at"])
            [.var "__ct_msg", .var "__sk_eo", .unary .refMut (.var "__ct_ool"), .unary .refMut (.var "__ct_nh")]) ]
    let skipLoop :=
      [ letVar "__ct_nh" (intLit 0) true (some RustTy.usize),
        letVar "__sk_i" (intLit 0) true (some RustTy.usize),
        .while_ (.binary .lt (.var "__sk_i") (.var "__ct_cnt")) (.mk ([
          letVar "__sk_eo" (.try_ (.method (.var "__ct_eoff") "checked_add"
            [.try_ (.method (.var "__sk_i") "checked_mul" [intLit slotSz])]))
        ] ++ skipElem ++ [.assign .addAssign (.var "__sk_i") (intLit 1)]) none) ]
    .mk (emitCurOolStep "cur" (decViewStep ++ skipLoop) ++ [
        letVar "__ct_hs" (.try_ (.method (.var "cur") "take_handle_slice" [.var "__ct_nh"]))
      ]) (some (RustExpr.some_ (callPath (RustPath.plainAssoc "Self" ["from_wire"])
        [.method (.var "cur") "msg", .var "__ct_eoff", .var "__ct_sub", .var "__ct_hs", .var "__ct_cnt"])))

private def emitCompoundVecCodecMethods (spec : CompoundVecSpec) (iname : String) :
    List RustImplItem :=
  let slotSz := spec.slotSize
  let decViewStep :=
    [ letVar "__ct_eoff" (.var "__ct_ool"),
      letVar "__ct_v" (.try_ (callPath (codecViewPath "vec_view")
        [.var "__ct_msg", .var "off", .unary .refMut (.var "__ct_ool"), intLit slotSz, .var "max_len"])),
      letVar "__ct_cnt" (.method (.var "__ct_v") "len"),
      letVar "__ct_sub" (.var "__ct_ool") ]
  let decEnvBody : RustBlock :=
    .mk (emitCurOolStep "cur" decViewStep ++ [
      retNoneIfNot (.method (.var "cur") "advance_env_ool" [.var "off", .var "env_off"])
    ] ++ (if spec.elemHasHandles then
      [letVar "__ct_hs" (.try_ (.method (.var "cur") "take_env_handles" [.var "env_off"]))]
    else if spec.elemHasOol then
      [retNoneIfNot (.method (.var "cur") "close_env_handles" [.var "env_off"])]
    else
      [retNoneIf (.binary .ne (.field (.try_ (.method (.var "cur") "table_envelope" [.var "env_off"])) "num_handles")
        (intLit 0))]))
    (some (RustExpr.some_ (callPath (RustPath.plainAssoc "Self" ["from_wire"])
      ([.method (.var "cur") "msg", .var "__ct_eoff", .var "__ct_sub"] ++
       (if spec.elemHasHandles then [.var "__ct_hs"] else []) ++ [.var "__ct_cnt"]))))
  let checkedStrideExpr (baseVar : String) : RustExpr :=
    okOrStatus (.method (.var baseVar) "checked_add"
      [okOrStatus (.method (.var "i") "checked_mul" [intLit slotSz]) "OUT_OF_RANGE"]) "OUT_OF_RANGE"
  let eOffExpr := checkedStrideExpr "start"
  let directNoHandleEncode : Bool :=
    !spec.elemHasHandles &&
    (match spec.kind with
     | .structKind | .tableKind => true
     | .unionKind => !spec.elemNullable
     | .boxKind => false)
  let encLoopStmts : List RustStmt :=
    if directNoHandleEncode then
      let wireArmBody : List RustStmt :=
        [ letVar "sub_cur" (okOrStatus
            (callPath (codecViewPath "DecodeCursor" ["new_decoded_value"])
              [.var "msg", .unary .deref (.var "start_ool")]) "INVALID_ARGS") true,
          letVar "i" (intLit 0) true (some RustTy.usize),
          .while_ (.binary .lt (.var "i") (.var "len")) (.mk ([
            letVar "src_off" (checkedStrideExpr "elems_off"),
            letVar "eoff" eOffExpr,
            .expr (.ifLet (.tupleStruct (RustPath.plain "Some") [.ident "elem" false])
              (callPath (RustPath.plainAssoc spec.rsName ["decode_at"])
                [.unary .refMut (.var "sub_cur"), .var "src_off"])
              (.mk (emitCompoundVecElemEncode spec (.var "elem") (.var "eoff")) none)
              (some (.block (.mk [retErr "INVALID_ARGS"] none)))) false,
            .assign .addAssign (.var "i") (intLit 1)
          ]) none) ]
      let sliceArmBody : List RustStmt :=
        [ letVar "i" (intLit 0) true (some RustTy.usize),
          .while_ (.binary .lt (.var "i") (.var "len")) (.mk ([
            letVar "elem" (okOrStatus (.method (.var "s") "get" [.var "i"]) "INVALID_ARGS"),
            letVar "eoff" eOffExpr
          ] ++ emitCompoundVecElemEncode spec (.var "elem") (.var "eoff") ++ [
            .assign .addAssign (.var "i") (intLit 1)
          ]) none) ]
      [ blockStmt (.match_ (.unary .ref (.field (.var "self") "inner")) [
          .mk (.structPat (RustPath.plainAssoc iname ["Wire"])
              [("msg", none), ("elems_off", none), ("start_ool", none)] true)
            none (.block (.mk wireArmBody none)),
          .mk (.tupleStruct (RustPath.plainAssoc iname ["Slice"]) [.ident "s" false])
            none (.block (.mk sliceArmBody none))
        ]) ]
    else
      let encIterSetup : List RustStmt :=
        if spec.elemHasHandles then []
        else [letVar "cur" (.match_ (.field (.var "self") "inner") [
          .mk (.structPat (RustPath.plainAssoc iname ["Wire"])
              [("msg", none), ("elems_off", none), ("start_ool", none), ("count", none)] true)
            none (callPath (RustPath.plainAssoc "Self" ["from_wire"])
              [.var "msg", .var "elems_off", .var "start_ool", .var "count"]),
          .mk (.tupleStruct (RustPath.plainAssoc iname ["Slice"]) [.ident "s" false])
            none (callPath (RustPath.plainAssoc "Self" ["from_slice"]) [.var "s"])
        ]) true]
      let iterVar := if spec.elemHasHandles then "self" else "cur"
      encIterSetup ++ [
        letVar "i" (intLit 0) true (some RustTy.usize),
        .while_ (.binary .lt (.var "i") (.var "len")) (.mk ([
          letVar "elem" (okOrStatus (.method (.var iterVar) "next") "INVALID_ARGS") spec.elemHasHandles,
          letVar "eoff" eOffExpr
        ] ++ emitCompoundVecElemEncode spec (.var "elem") (.var "eoff") ++ [
          .assign .addAssign (.var "i") (intLit 1)
        ]) none)
      ]
  let curParam : RustParam := { name := "cur", ty := .ref none true (decodeCursorTy (some "a")) }
  [ mkCodecFn .pubCrate "decode_at"
      [curParam, { name := "off", ty := RustTy.usize }, { name := "max_len", ty := RustTy.usize }]
      (RustTy.option RustTy.selfTy)
      (emitCompoundVecDecAtBody spec decViewStep),
    mkCodecFn .pubCrate "decode_env_at"
      [curParam, { name := "off", ty := RustTy.usize }, { name := "env_off", ty := RustTy.usize },
       { name := "max_len", ty := RustTy.usize }]
      (RustTy.option RustTy.selfTy)
      decEnvBody,
    mkCodecFn .pubCrate "encode_at"
      (codecEncodeParams spec.elemHasHandles ++ [{ name := "max_len", ty := RustTy.usize }])
      unitResultTy
      (.mk ([
        letVar "len" (.method (.var "self") "len"),
        letVar "start" (.try_ (callPath (codecEncPath "alloc_vec_ool")
          [.var "buf", .var "off", .var "ool", .var "len", intLit slotSz, .var "max_len"])),
        letVar "body_bytes" (okOrStatus (.method (.var "len") "checked_mul" [intLit slotSz]) "OUT_OF_RANGE"),
        retErrIfNot (callPath (codecEncPath "zero_range") [.var "buf", .var "start", .var "body_bytes"])
          "BUFFER_TOO_SMALL"
      ] ++ encLoopStmts) (some (RustExpr.ok RustExpr.unit)))
      (if spec.elemHasHandles then .value true else .ref none) ]

/-- Emit `<Compound>VecInner<'a>`, `pub struct <Compound>Vec<'a>`, its inherent accessors,
    and `core::iter::Iterator`. -/
def emitCompoundVecItems (spec : CompoundVecSpec) : List RustItem :=
  let vname := spec.typeName
  let iname := s!"{vname}Inner"
  let elemCore := RustTy.named (RustPath.plain spec.rsName) (if spec.elemBorrows then [.lifetime "a"] else [])
  let elemTy := wrapOptTy spec.elemNullable elemCore
  let selfTy := RustTy.named (RustPath.plain vname) [.lifetime "a"]
  let copyAttrs := if spec.elemHasHandles then [] else [RustAttr.derive ["Copy", "Clone"]]
  let sliceTy := if spec.elemHasHandles then .ref (some "a") true (.slice (RustTy.option elemTy))
                 else .ref (some "a") false (.slice elemTy)
  let wireFields : List RustField :=
    [ { vis := .priv, name := "msg", ty := RustTy.byteSlice (some "a") false },
      { vis := .priv, name := "elems_off", ty := RustTy.usize } ] ++
    (if spec.elemHasHandles then [] else [{ vis := .priv, name := "start_ool", ty := RustTy.usize }]) ++
    [ { vis := .priv, name := "cur_ool", ty := RustTy.usize } ] ++
    (if spec.elemHasHandles then
      [{ vis := .priv, name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) }]
     else []) ++
    [ { vis := .priv, name := "count", ty := RustTy.usize } ]
  let wirePatFields : List (String × Option RustPat) :=
    [("msg", none), ("elems_off", none), ("cur_ool", none)] ++
    (if spec.elemHasHandles then [("handles", none)] else []) ++
    [("count", none)]
  [ .enum_ {
      attrs := copyAttrs
      vis := .priv
      name := iname
      generics := [.lifetime "a"]
      variants := [
        { name := "Wire", kind := .named wireFields },
        { name := "Slice", kind := .tuple [sliceTy] }
      ]
    },
    mkVecViewStruct vname "compound" copyAttrs,
    .impl_ {
      generics := [.lifetime "a"]
      selfTy := selfTy
      items :=
        emitFromSliceAndLenMethods vname iname sliceTy (!spec.elemHasHandles) ++
        [ .fn_ {
            attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
            vis := .pubCrate
            isConst := !spec.elemHasHandles
            name := "from_wire"
            params :=
              [ { name := "msg", ty := RustTy.byteSlice (some "a") false },
                { name := "elems_off", ty := RustTy.usize },
                { name := "ool", ty := RustTy.usize } ] ++
              (if spec.elemHasHandles then
                [{ name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) }]
               else []) ++
              [ { name := "count", ty := RustTy.usize } ]
            retTy := some RustTy.selfTy
            body := .mk [] (some (.structLit (RustPath.plain "Self")
              [("inner", some (.structLit (RustPath.plainAssoc iname ["Wire"])
                ([("msg", some (.var "msg")), ("elems_off", some (.var "elems_off"))] ++
                 (if spec.elemHasHandles then [] else [("start_ool", some (.var "ool"))]) ++
                 [("cur_ool", some (.var "ool"))] ++
                 (if spec.elemHasHandles then [("handles", some (.var "handles"))] else []) ++
                 [("count", some (.var "count"))]) none)),
               ("index", some (intLit 0))] none))
          } ] ++
        emitLenAndIsEmptyMethods iname ++
        emitCompoundVecGetMethod spec iname elemTy ++
        [ .fn_ {
            doc := ["Yield the next decoded element and advance the cursor."]
            attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineNever]
            vis := .pub
            name := "next"
            selfParam := .refMut none
            retTy := some (RustTy.option elemTy)
            body := .mk [] (some (.match_ (.unary .refMut (.field (.var "self") "inner")) [
              .mk (.structPat (RustPath.plainAssoc iname ["Wire"]) wirePatFields true)
                none (.block (.mk (emitCompoundVecWireNext spec) none)),
              .mk (.tupleStruct (RustPath.plainAssoc iname ["Slice"]) [.ident "s" false])
                none (.block (if spec.elemHasHandles then
                  .mk [ letVar "slot" (.try_ (.method (.var "s") "get_mut" [.field (.var "self") "index"])),
                        .assign .addAssign (.field (.var "self") "index") (intLit 1) ]
                    (some (.method (.var "slot") "take"))
                else
                  .mk [ letVar "v" (.unary .deref (.try_ (.method (.var "s") "get" [.field (.var "self") "index"]))),
                        .assign .addAssign (.field (.var "self") "index") (intLit 1) ]
                    (some (RustExpr.some_ (.var "v")))))
            ]))
          } ] ++
        emitCompoundVecCodecMethods spec iname
    },
    emitIterImpl vname elemTy ]

end FidlgenCurry.Codegen.Rust.Facets.Types
