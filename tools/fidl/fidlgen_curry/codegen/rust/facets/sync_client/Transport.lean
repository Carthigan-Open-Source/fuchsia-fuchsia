/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis

/-!
# Synchronous Client Transport Helpers (`SyncClient.Transport`)

Configuration and `#![forbid(unsafe_code)]` synchronous transport helpers (`send_oneway`,
`validate_reply`, `validate_reply_handles`, `call_two_way`, `call_two_way_handles`,
`call_two_way_resp_handles`, `call_two_way_raw_handles`, `pack_reply_handle_infos`,
`tag_handle_present`, `tag_handle_at`) built over shared `SdkPaths`, `Builders`, and `IrAnalysis`.

### Reply Handle Validation Limitation (`zx_channel_call` vs `zx_channel_call_etc`)

`vx_zx::Channel` currently wraps `zx_channel_call` rather than `zx_channel_call_etc`, so
synchronous two-way replies return raw `NullableHandle` values without kernel-reported
`ObjectType` or actual `Rights`. `pack_reply_handle_infos` packs each reply handle with
`ObjectType::NONE` and `Rights::from_bits_retain(0x7fff_ffff)`, and `tag_handle_present`
stamps the schema's expected `ObjectType` before `validate_reply_handles` and
`DecodeCursor::take_handle_checked` run. As a result:

* **Reply handle `ObjectType` is not checked** on synchronous two-way replies (the
  expected `ObjectType` is stamped before validation) until `vx_zx` wraps
  `zx_channel_call_etc`.
* **Reply handle rights enforcement** relies on `zx_handle_replace` rejecting handles that
  lack required rights (because `Rights(0x7fff_ffff)` passes the client-side pre-check and
  always invokes `zx_handle_replace` whenever `expected_rights != Rights::SAME_RIGHTS`).
* By contrast, `AsyncProxy` and `Server` use `zx_channel_read_etc` and verify both
  kernel-reported `ObjectType` and `Rights`.
-/

open Sdk.Vx.Tcb.Fidl.Schema
open FidlgenCurry.Ir
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis

namespace FidlgenCurry.Codegen.Rust.Facets.SyncClient

export FidlgenCurry.Codegen.Rust.IrAnalysis (maxMsgBytesOfShape primOfSubtype?)
export FidlgenCurry.Codegen.Rust.Builders (
  exprHasUnsafe exprsHasUnsafe optExprHasUnsafe fieldInitsHasUnsafe armsHasUnsafe
  stmtHasUnsafe stmtsHasUnsafe blockHasUnsafe fnHasUnsafe implItemHasUnsafe
  itemHasUnsafe itemsHasUnsafe moduleHasUnsafe
  exprUsesVar stmtUsesVar stmtsUsesVar blockUsesVar
)

abbrev alignUp8 : Nat → Nat := al8

/-! ### Configuration & Constants -/

/-- Configuration controlling standalone vs. unified-crate emission of `SyncClient`. -/
structure SyncClientConfig where
  validatorCrate : String
  discoverables : List (String × String) := []
  standalonePub : Bool := false
  combinedBindings : Bool := false
  emitMarkers : Bool := true
  emitProtocolNameConsts : Bool := true
  includeUnknownUnionArm : Bool := false
  emitEncodedResponse : Bool := true
  emitOrdinalReexports : Bool := true
  /-- Helper function name emitted for synchronous one-way sends (override when coexisting with
      `AsyncClient` in a unified crate to avoid colliding with `AsyncClient`'s `send_oneway`). -/
  sendOnewayFnName : String := "send_oneway"
  /-- Helper function name emitted for synchronous plain-reply validation (override when coexisting
      with `AsyncClient` in a unified crate to avoid colliding with `AsyncClient`'s `validate_reply`). -/
  validateReplyFnName : String := "validate_reply"
  deriving BEq, Repr, Inhabited

def maxStackReqBytes : Nat := 128
def maxStackRespBytes : Nat := 128
def maxStackRespHandles : Nat := 8
def syncFuel : Nat := 16
abbrev codecFuel : Nat := irAnalysisFuel

def syncReservedParams : List String :=
  [ "req_buf", "resp_buf", "resp_handles", "scratch", "handles", "txid",
    "ool", "hcount", "req_slice", "req_storage" ]

def syncProxyReservedMethods : List String :=
  [ "new", "into_channel", "channel" ]

def clientParamIdent (name : String) : String :=
  escapeIdent name syncReservedParams "arg"

def clientMethodIdent (name : String) : String :=
  escapeIdent name syncProxyReservedMethods "call"

def selfChanRef : RustExpr :=
  .unary .ref (.field (.var "self") "channel")

def invalidHandlesDecl (n : String) (k : Nat) : RustStmt :=
  letVar n (.array (List.replicate k (callPath (zxPath "NullableHandle" ["invalid"]))))
    true (some (.array nullableHandleTy (toString k)))

def invalidHandleDispsDecl (n : String) (k : Nat) : RustStmt :=
  letVar n
    (.arrayRepeat
      (RustExpr.constExpr (callPath (zxPath "HandleDisposition" ["move_handle"])
        [callPath (zxPath "NullableHandle" ["invalid"]),
         .pathOf (zxPath "ObjectType" ["NONE"]),
         .pathOf (zxPath "Rights" ["SAME_RIGHTS"])]))
      (intLit k))
    true (some (.array (handleDispTy "static") (toString k)))

def invalidHandleInfosDecl (n : String) (k : Nat) : RustStmt :=
  letVar n (.array (List.replicate k (callPath (zxPath "HandleInfo" ["invalid"]))))
    true (some (.array handleInfoTy (toString k)))

def slicePrefix (v lenVar : String) (mut_ : Bool) (errS : String := "INVALID_ARGS") : RustExpr :=
  okOrStatus (.method (.var v) (if mut_ then "get_mut" else "get") [.range none (some (.var lenVar)) false]) errS

/-! ### On-Demand Safe Transport Helper Items (Zero `unsafe`) -/

structure TransportNeeds where
  hasOneWay : Bool := false
  hasPlainRespTwoWay : Bool := false
  needsPlainTwoWay : Bool := false
  needsHandleTwoWay : Bool := false
  hasRespHandles : Bool := false
  hasRespHandlesPlainReq : Bool := false
  hasRespHandlesWithReq : Bool := false
  deriving BEq, Repr, Inhabited

def computeTransportNeeds (lib : IrLibrary) : TransportNeeds :=
  let hasReqH (m : IrMethod) := match m.requestPayload with | some ty => ty.shape.maxHandles > 0 | none => false
  let hasRespH (m : IrMethod) := match m.responsePayload with | some ty => ty.shape.maxHandles > 0 | none => false
  let anyM (pred : IrMethod → Bool) := lib.protocols.any (fun p => p.methods.any pred)
  { hasOneWay := anyM (fun m => m.hasRequest && !m.hasResponse)
    hasPlainRespTwoWay := anyM (fun m => m.hasRequest && m.hasResponse && !hasRespH m)
    needsPlainTwoWay := anyM (fun m => m.hasRequest && m.hasResponse && !hasReqH m && !hasRespH m)
    needsHandleTwoWay := anyM (fun m => m.hasRequest && m.hasResponse && hasReqH m && !hasRespH m)
    hasRespHandles := anyM (fun m => m.hasRequest && m.hasResponse && hasRespH m)
    hasRespHandlesPlainReq := anyM (fun m => m.hasRequest && m.hasResponse && !hasReqH m && hasRespH m)
    hasRespHandlesWithReq := anyM (fun m => m.hasRequest && m.hasResponse && hasReqH m && hasRespH m) }

/-- Shared safe AST builder for `call_two_way`, `call_two_way_handles`,
    `call_two_way_resp_handles`, and `call_two_way_raw_handles` over `Channel::call`. -/
def mkTwoWayCallFn (vis : RustVis) (attrs : List RustAttr) (withReqH withRespH : Bool)
    (validateReplyFn : String := "validate_reply") : RustItem :=
  let fnName :=
    if withRespH then (if withReqH then "call_two_way_raw_handles" else "call_two_way_resp_handles")
    else (if withReqH then "call_two_way_handles" else "call_two_way")
  let reqHName := if withRespH then "req_handles" else "handles"
  let reqHParam := if withReqH then [{ name := reqHName, ty := .ref none true (.slice nullableHandleTy) }] else []
  let rdHParam := if withRespH then [{ name := "rd_handles", ty := .ref none true (.slice nullableHandleTy) }] else []
  let reqHArg := if withReqH then .var reqHName else emptyMutSlice
  let maxChecks :=
    let base := .binary .or (.binary .gt (.method (.var "req") "len") maxMsgBytesExpr)
                            (.binary .gt (.method (.var "resp") "len") maxMsgBytesExpr)
    let base := if withReqH then .binary .or base (.binary .gt (.method (.var reqHName) "len") maxMsgHandlesExpr) else base
    if withRespH then .binary .or base (.binary .gt (.method (.var "rd_handles") "len") maxMsgHandlesExpr) else base
  let commonChecks : List RustStmt :=
    [ retErrIf (.binary .or (alignBadExpr (.var "req")) (alignBadExpr (.var "resp"))) "INVALID_ARGS",
      retErrIf (.binary .or (.binary .lt (.method (.var "req") "len") (.pathOf (wirePath "FIDL_HEADER_SIZE")))
                            (.binary .lt (.method (.var "resp") "len") (.pathOf (wirePath "FIDL_HEADER_SIZE")))) "BUFFER_TOO_SMALL",
      retErrIf maxChecks "OUT_OF_RANGE",
      retErrIfNot (callPath (wirePath "write_header") [.var "req", intLit 0, .var "ordinal", .var "flexible"]) "BUFFER_TOO_SMALL" ]
  let (retTy, tailStmts, tailExpr) :=
    if withRespH then
      ( RustTy.result (.tuple [RustTy.usize, RustTy.usize]) statusTy,
        [ .let_ (.tuple [.ident "nbytes" false, .ident "nhandles" false]) none
            (.try_ (.method (.var "chan") "call"
              [.pathOf (typesPath "ZX_TIME_INFINITE"), .var "req", reqHArg, .var "resp", .var "rd_handles"])),
          retErrIf (.binary .or (.binary .gt (.var "nbytes") (.method (.var "resp") "len"))
                                (.binary .gt (.var "nhandles") (.method (.var "rd_handles") "len"))) "INVALID_ARGS" ],
        RustExpr.ok (.tuple [.var "nbytes", .var "nhandles"]) )
    else
      ( RustTy.result RustTy.usize statusTy,
        [ .let_ (.tuple [.ident "nbytes" false, .ident "actual_handles" false]) none
            (.try_ (.method (.var "chan") "call"
              [.pathOf (typesPath "ZX_TIME_INFINITE"), .var "req", reqHArg, .var "resp", emptyMutSlice])),
          retErrIf (.binary .ne (.var "actual_handles") (intLit 0)) "INVALID_ARGS",
          letVar "reply" (slicePrefix "resp" "nbytes" false),
          tryStmt (callLocal validateReplyFn [.var "reply", .var "ordinal"]) ],
        RustExpr.ok (.var "nbytes") )
  .fn_
    { doc := ["Execute a synchronous two-way FIDL call on `chan` via `Channel::call`."]
      attrs := attrs ++ [RustAttr.curryVerified]
      vis := vis
      name := fnName
      params :=
        [ { name := "chan", ty := .ref none false channelTy },
          { name := "ordinal", ty := RustTy.u64 },
          { name := "flexible", ty := RustTy.bool },
          { name := "req", ty := mutByteSliceTy } ] ++
        reqHParam ++
        [{ name := "resp", ty := mutByteSliceTy }] ++
        rdHParam
      retTy := some retTy
      body := .mk (commonChecks ++ tailStmts) (some tailExpr) }

/-- Safe AST builder for `validate_reply` and `validate_reply_handles`. -/
def mkValidateReplyFn (vcrate : String) (vis : RustVis) (attrs : List RustAttr) (withH : Bool)
    (fnName : String := "validate_reply") : RustItem :=
  let valSym := RustPath.qual [vcrate] "validate_response"
  let handlesArg : RustExpr := if withH then .var "handle_infos" else emptyRefSlice
  .fn_
    { doc := ["Validate a received two-way FIDL reply against non-zero `txid`, `expected_ordinal`, and the verified coding-table validator."]
      attrs := attrs ++ [RustAttr.curryVerified]
      vis := vis
      name := if withH then "validate_reply_handles" else fnName
      params :=
        [ { name := "buf", ty := RustTy.byteSlice none false },
          { name := "expected_ordinal", ty := RustTy.u64 } ] ++
        (if withH then [{ name := "handle_infos", ty := .ref none false (.slice handleInfoTy) }] else [])
      retTy := some unitResultTy
      body := .mk
        [ retErrIf (.binary .or (alignBadExpr (.var "buf"))
            (.binary .lt (.method (.var "buf") "len") (.pathOf (wirePath "FIDL_HEADER_SIZE")))) "INVALID_ARGS",
          letVar "reply_txid" (okOrStatus (callPath (codecViewPath "u32_at") [.var "buf", intLit 0])),
          letVar "reply_ord" (okOrStatus (callPath (codecViewPath "u64_at") [.var "buf", intLit 8])),
          retErrIf (.binary .or (.binary .eq (.var "reply_txid") (intLit 0))
            (.binary .ne (.var "reply_ord") (.var "expected_ordinal"))) "INVALID_ARGS" ]
        (some (.match_ (callPath valSym [.var "buf", handlesArg])
          [ .mk (.tupleStruct (RustPath.plain "Some") [.wild]) none (RustExpr.ok RustExpr.unit),
            .mk (.path (RustPath.plain "None")) none (statusErr "INVALID_ARGS") ])) }

def mkSendOnewayFn (vis : RustVis) (attrs : List RustAttr)
    (fnName : String := "send_oneway") : RustItem :=
  .fn_
    { doc := ["Send a pre-encoded FIDL v2 one-way message (`txid = 0`) on `chan` via `Channel::write_etc`."]
      attrs := attrs ++ [RustAttr.curryVerified]
      vis := vis
      name := fnName
      params :=
        [ { name := "chan", ty := .ref none false channelTy },
          { name := "ordinal", ty := RustTy.u64 },
          { name := "flexible", ty := RustTy.bool },
          { name := "buf", ty := mutByteSliceTy },
          { name := "handles", ty := mutHandleSliceTy "_" } ]
      retTy := some unitResultTy
      body := .mk
        [ alignCheckStmt (.var "buf"),
          retErrIf (.binary .lt (.method (.var "buf") "len") (.pathOf (wirePath "FIDL_HEADER_SIZE"))) "BUFFER_TOO_SMALL",
          retErrIf (.binary .or (.binary .gt (.method (.var "buf") "len") maxMsgBytesExpr)
            (.binary .gt (.method (.var "handles") "len") maxMsgHandlesExpr)) "OUT_OF_RANGE",
          retErrIfNot (callPath (wirePath "write_header") [.var "buf", intLit 0, .var "ordinal", .var "flexible"]) "BUFFER_TOO_SMALL" ]
        (some (.method (.var "chan") "write_etc" [.var "buf", .var "handles"])) }

def mkRespHandleSupportFns : List RustItem :=
  mkRespCursorGuardItems "SyncRespCursorGuard" ++
  [ .fn_
      { attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways], vis := .priv, name := "tag_handle_present"
        params := [{ name := "handles", ty := .ref none true (.slice handleInfoTy) }, { name := "hidx", ty := .ref none true RustTy.usize }, { name := "obj_type", ty := RustTy.u32 }]
        body := .mk
          [ letVar "idx" (.unary .deref (.var "hidx")),
            ifLetSomeStmt "slot" (.method (.var "handles") "get_mut" [.var "idx"])
              [ .assign .assign (.unary .deref (.var "hidx")) (.binary .add (.var "idx") (intLit 1)),
                exprStmt (.method (.var "slot") "set_object_type" [callPath (zxPath "ObjectType" ["from_raw"]) [.var "obj_type"]]) ] ] none },
    .fn_
      { attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways], vis := .priv, name := "tag_handle_at"
        params := [{ name := "reply", ty := RustTy.byteSlice none false }, { name := "off", ty := RustTy.usize },
                   { name := "handles", ty := .ref none true (.slice handleInfoTy) }, { name := "hidx", ty := .ref none true RustTy.usize }, { name := "obj_type", ty := RustTy.u32 }]
        body := .mk
          [ ifStmt (.binary .eq (callPath (codecViewPath "u32_at") [.var "reply", .var "off"]) (RustExpr.some_ (.pathOf (wirePath "FIDL_HANDLE_PRESENT"))))
              [exprStmt (callLocal "tag_handle_present" [.var "handles", .var "hidx", .var "obj_type"])] ] none },
    .fn_
      { attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways], vis := .priv, name := "tag_unknown_envelope"
        params := [{ name := "reply", ty := RustTy.byteSlice none false }, { name := "env_off", ty := RustTy.usize },
                   { name := "hlen", ty := RustTy.usize }, { name := "ool", ty := .ref none true RustTy.usize },
                   { name := "hidx", ty := .ref none true RustTy.usize }]
        body := .mk
          [ ifLetSomeStmt "env_raw" (callPath (codecViewPath "u64_at") [.var "reply", .var "env_off"])
              [ letVar "num_bytes" (.cast (.binary .bitAnd (.var "env_raw") (intLit 0xffff_ffff (some "u64"))) RustTy.usize),
                letVar "num_handles" (.cast (.binary .bitAnd (.binary .shr (.var "env_raw") (intLit 32)) (intLit 0xffff (some "u64"))) RustTy.usize),
                letVar "flags" (.cast (.binary .shr (.var "env_raw") (intLit 48)) RustTy.u16),
                ifStmt (.binary .eq (.binary .bitAnd (.var "flags") (intLit 1 (some "u16"))) (intLit 0 (some "u16")))
                  [ ifStmt (.binary .and (.binary .le (.unary .deref (.var "ool")) (.method (.var "reply") "len"))
                      (.binary .le (.var "num_bytes") (intLit 0x7fff_fff8)))
                      [ letVar "aligned" (.binary .bitAnd (.binary .add (.var "num_bytes") (intLit 7)) (.unary .not (intLit 7 (some "usize")))),
                        ifStmt (.binary .le (.var "aligned") (.binary .sub (.method (.var "reply") "len") (.unary .deref (.var "ool"))))
                          [ .assign .addAssign (.unary .deref (.var "ool")) (.var "aligned") ] ] ],
                ifStmt (.binary .and (.binary .le (.unary .deref (.var "hidx")) (.var "hlen"))
                  (.binary .le (.var "num_handles") (.binary .sub (.var "hlen") (.unary .deref (.var "hidx")))))
                  [ .assign .addAssign (.unary .deref (.var "hidx")) (.var "num_handles") ] ] ] none },
    .fn_
      { doc :=
          [ "Pack raw reply handles from `Channel::call` into `HandleInfo` slots.",
            "",
            "Because `vx_zx::Channel` currently exposes `zx_channel_call` rather than",
            "`zx_channel_call_etc`, kernel-reported `ObjectType` and `Rights` are not available",
            "on synchronous replies: slots start with `ObjectType::NONE` and full rights bits",
            "(`0x7fff_ffff`), schema-order tagging supplies the expected `ObjectType` before",
            "`validate_reply_handles`, and rights enforcement relies on `zx_handle_replace`.",
            "Reply handle `ObjectType` is therefore not checked on sync replies until",
            "`vx_zx` wraps `zx_channel_call_etc`." ]
        attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineNever], vis := .priv, name := "pack_reply_handle_infos"
        params := [{ name := "rd_handles", ty := .ref none true (.slice nullableHandleTy) }, { name := "nhandles", ty := RustTy.usize }, { name := "hinfos", ty := .ref none true (.slice handleInfoTy) }]
        retTy := some unitResultTy
        body := .mk
          [ retErrIf (.binary .or (.binary .gt (.var "nhandles") (.method (.var "rd_handles") "len")) (.binary .gt (.var "nhandles") (.method (.var "hinfos") "len"))) "INVALID_ARGS",
            letVar "i" (intLit 0) true (some RustTy.usize),
            .while_ (.binary .lt (.var "i") (.var "nhandles"))
              (.mk [ blockStmt (.ifLet (.tuple [.tupleStruct (RustPath.plain "Some") [.ident "src" false], .tupleStruct (RustPath.plain "Some") [.ident "dst" false]])
                       (.tuple [.method (.var "rd_handles") "get_mut" [.var "i"], .method (.var "hinfos") "get_mut" [.var "i"]])
                       (.mk [.assign .assign (.unary .deref (.var "dst"))
                         (callPath (zxPath "HandleInfo" ["new"])
                           [.method (.var "src") "take", .pathOf (zxPath "ObjectType" ["NONE"]),
                            callPath (zxPath "Rights" ["from_bits_retain"]) [intLit 0x7fff_ffff (some "u32")]])] none) none),
                     .assign .addAssign (.var "i") (intLit 1) ] none) ]
          (some (RustExpr.ok RustExpr.unit)) } ]

/-- Emit only the safe transport helper `RustItem`s actually needed by `lib`. -/
def emitTransportHelperItems (cfg : SyncClientConfig) (lib : IrLibrary) : List RustItem :=
  let n := computeTransportNeeds lib
  let vis : RustVis := if cfg.standalonePub then .pub else .priv
  let docA := if cfg.standalonePub then [RustAttr.outer "doc(hidden)"] else []
  -- Keep `#[doc(hidden)] pub fn` on `send_oneway` and `validate_reply_handles`: external crates
  -- (`dyn_loader`, `vx_manager`) and their `vxcall` proofs link against these helpers directly.
  let pubHiddenDoc := [RustAttr.outer "doc(hidden)"]
  let respHandleFns := if !n.hasRespHandles then [] else
    mkRespHandleSupportFns ++
    [mkValidateReplyFn cfg.validatorCrate .pub pubHiddenDoc true] ++
    (if n.hasRespHandlesPlainReq then [mkTwoWayCallFn vis docA false true cfg.validateReplyFnName] else []) ++
    (if n.hasRespHandlesWithReq then [mkTwoWayCallFn vis docA true true cfg.validateReplyFnName] else [])
  (if n.hasOneWay then [mkSendOnewayFn .pub pubHiddenDoc cfg.sendOnewayFnName] else []) ++
  (if n.hasPlainRespTwoWay then [mkValidateReplyFn cfg.validatorCrate vis docA false cfg.validateReplyFnName] else []) ++
  (if n.needsPlainTwoWay then [mkTwoWayCallFn vis docA false false cfg.validateReplyFnName] else []) ++
  (if n.needsHandleTwoWay then [mkTwoWayCallFn vis docA true false cfg.validateReplyFnName] else []) ++
  respHandleFns

/-! ### Pure-Kernel Transport & Safety Invariant Theorems -/

theorem alignUp8_ge (n : Nat) : n ≤ alignUp8 n := by
  simp [alignUp8, al8, FidlgenCurry.Lower.alignUp]
  omega

theorem alignUp8_mod_eight (n : Nat) : alignUp8 n % 8 = 0 := by
  simp [alignUp8, al8, FidlgenCurry.Lower.alignUp]

theorem primOfSubtype?_unknown_none : primOfSubtype? "unknown_prim" = none := by
  decide

private theorem itemsHasUnsafe_append (xs ys : List RustItem) :
    itemsHasUnsafe (xs ++ ys) = (itemsHasUnsafe xs || itemsHasUnsafe ys) := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp [itemsHasUnsafe, ih, Bool.or_assoc]

theorem mkSendOnewayFn_no_unsafe (vis : RustVis) (attrs : List RustAttr) (fnName : String) :
    itemHasUnsafe (mkSendOnewayFn vis attrs fnName) = false := by
  rfl

theorem mkTwoWayCallFn_no_unsafe (vis : RustVis) (attrs : List RustAttr) (withReqH withRespH : Bool)
    (validateReplyFn : String) :
    itemHasUnsafe (mkTwoWayCallFn vis attrs withReqH withRespH validateReplyFn) = false := by
  cases withReqH <;> cases withRespH <;> rfl

theorem mkValidateReplyFn_no_unsafe (vcrate : String) (vis : RustVis) (attrs : List RustAttr)
    (withH : Bool) (fnName : String) :
    itemHasUnsafe (mkValidateReplyFn vcrate vis attrs withH fnName) = false := by
  cases withH <;> rfl

theorem mkRespHandleSupportFns_no_unsafe :
    itemsHasUnsafe mkRespHandleSupportFns = false := by
  rfl

private theorem itemsHasUnsafe_ite_singleton (b : Bool) (x : RustItem)
    (hx : itemHasUnsafe x = false) :
    itemsHasUnsafe (if b then [x] else []) = false := by
  cases b <;> simp [itemsHasUnsafe, hx]

theorem emitTransportHelperItems_no_unsafe (cfg : SyncClientConfig) (lib : IrLibrary) :
    itemsHasUnsafe (emitTransportHelperItems cfg lib) = false := by
  unfold emitTransportHelperItems
  dsimp only
  simp only [itemsHasUnsafe_append,
    itemsHasUnsafe_ite_singleton _ _ (mkSendOnewayFn_no_unsafe _ _ _),
    itemsHasUnsafe_ite_singleton _ _ (mkValidateReplyFn_no_unsafe _ _ _ _ _),
    itemsHasUnsafe_ite_singleton _ _ (mkTwoWayCallFn_no_unsafe _ _ _ _ _),
    Bool.false_or]
  cases (computeTransportNeeds lib).hasRespHandles with
  | false => rfl
  | true =>
    simp [itemsHasUnsafe_append, mkRespHandleSupportFns_no_unsafe,
      itemsHasUnsafe, mkValidateReplyFn_no_unsafe,
      itemsHasUnsafe_ite_singleton _ _ (mkTwoWayCallFn_no_unsafe _ _ _ _ _)]

end FidlgenCurry.Codegen.Rust.Facets.SyncClient
