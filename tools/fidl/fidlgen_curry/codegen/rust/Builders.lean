-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths

/-!
# Shared Compact Rust AST Expression, Statement, Item & Audit Builders (`Builders`)

Architecture-neutral `RustExpr`, `RustStmt`, `RustItem`, and structural AST inspection
helpers shared across `Types`, `Server`, `AsyncClient`, and `SyncClient`.
-/

namespace FidlgenCurry.Codegen.Rust.Builders

open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths

/-! ### Compact Expression & Statement Builders -/

def wrapOptTy (nullable : Bool) (t : RustTy) : RustTy :=
  if nullable then RustTy.option t else t

def intLit (n : Nat) (sfx : Option String := none) : RustExpr :=
  .lit (.int n sfx)

def callPath (p : RustPath) (args : List RustExpr := []) : RustExpr :=
  .call (.pathOf p) args

def callLocal (fnName : String) (args : List RustExpr := []) : RustExpr :=
  callPath (RustPath.plain fnName) args

def emptyRefSlice : RustExpr :=
  .unary .ref (.array [])

def emptyMutSlice : RustExpr :=
  .unary .refMut (.array [])

def tryStmt (e : RustExpr) : RustStmt :=
  .expr (.try_ e) true

def exprStmt (e : RustExpr) : RustStmt :=
  .expr e true

def blockStmt (e : RustExpr) : RustStmt :=
  .expr e false

def letVar (name : String) (rhs : RustExpr) (mutable : Bool := false)
    (ty : Option RustTy := none) : RustStmt :=
  .let_ (.ident name mutable) ty rhs

def statusExpr (variant : String) : RustExpr :=
  .pathOf (zxPath "Status" [variant])

def statusErr (variant : String) : RustExpr :=
  RustExpr.err (statusExpr variant)

def okOrStatus (e : RustExpr) (variant : String := "INVALID_ARGS") : RustExpr :=
  .try_ (.method e "ok_or" [statusExpr variant])

def retErr (variant : String) : RustStmt :=
  .expr (.return_ (some (statusErr variant))) true

def retNone : RustStmt :=
  .expr (.return_ (some RustExpr.none_)) true

def ifStmt (cond : RustExpr) (thenStmts : List RustStmt) : RustStmt :=
  .expr (.if_ cond (.mk thenStmts none) none) false

def retErrIf (cond : RustExpr) (variant : String) : RustStmt :=
  ifStmt cond [retErr variant]

def retErrIfNot (cond : RustExpr) (variant : String) : RustStmt :=
  retErrIf (.unary .not cond) variant

def retNoneIf (cond : RustExpr) : RustStmt :=
  ifStmt cond [retNone]

def retNoneIfNot (cond : RustExpr) : RustStmt :=
  retNoneIf (.unary .not cond)

def ifLetSomeStmt (varName : String) (scr : RustExpr) (body : List RustStmt)
    (mutable : Bool := false) : RustStmt :=
  .expr (.ifLet (.tupleStruct (RustPath.plain "Some") [.ident varName mutable])
    scr (.mk body none) none) false

def wrapNullableStmts (nullable : Bool) (varName : String) (valExpr : RustExpr)
    (mkInner : RustExpr → List RustStmt) : List RustStmt :=
  if nullable then [ifLetSomeStmt varName valExpr (mkInner (.var varName))] else mkInner valExpr

def mapOptExpr (scr : RustExpr) (varName : String) (someBody noneBody : RustExpr) : RustExpr :=
  .match_ scr
    [ .mk (.tupleStruct (RustPath.plain "Some") [.ident varName false]) none someBody,
      .mk (.path (RustPath.plain "None")) none noneBody ]

def matchSomeExpr (scr : RustExpr) (varName : String) (onSome : RustExpr) : RustExpr :=
  mapOptExpr scr varName (RustExpr.some_ onSome) RustExpr.none_

def andChain : List RustExpr → RustExpr
  | [] => .lit (.bool true)
  | [e] => e
  | e :: rest => rest.foldl (fun acc x => .binary .and acc x) e

def orChain : List RustExpr → RustExpr
  | [] => .lit (.bool false)
  | [e] => e
  | e :: rest => rest.foldl (fun acc x => .binary .or acc x) e

/-! ### Wire Bounds, Offsets, Alignment & `AlignedBuf` Helpers -/

/-- Element/byte bound expression defaulting to `u32::MAX as usize` (zero `vx_types` import). -/
def maxBoundExpr : Option Nat → RustExpr
  | some m => intLit m
  | none => .cast (.pathOf (RustPath.plainAssoc "u32" ["MAX"])) RustTy.usize

def maxMsgBytesExpr : RustExpr :=
  .cast (.pathOf (typesPath "ZX_CHANNEL_MAX_MSG_BYTES")) RustTy.usize

def maxMsgHandlesExpr : RustExpr :=
  .cast (.pathOf (typesPath "ZX_CHANNEL_MAX_MSG_HANDLES")) RustTy.usize

/-- Element/byte bound expression defaulting to `ZX_CHANNEL_MAX_MSG_BYTES as usize`. -/
def maxMsgBoundExpr : Option Nat → RustExpr
  | some m => intLit m
  | none => maxMsgBytesExpr

/-- Add `delta` to `base`, folding integer literal bases (`intLit n + delta = intLit (n + delta)`). -/
def offAddExpr (base : RustExpr) (delta : Nat) : RustExpr :=
  if delta == 0 then base
  else match base with
  | .lit (.int n none) => intLit (n + delta)
  | _ => .binary .add base (intLit delta)

/-- Add `delta` without folding literal bases (`base + delta` when `delta > 0`). -/
def offPlusExpr (base : RustExpr) (delta : Nat) : RustExpr :=
  if delta == 0 then base else .binary .add base (intLit delta)

/-- Checked `Option<usize>` offset addition `base.checked_add(delta)?`. -/
def offAddOpt (base : RustExpr) (delta : Nat) : RustExpr :=
  if delta == 0 then base else .try_ (.method base "checked_add" [intLit delta])

/-- Checked `Result<usize, Status>` offset addition `base.checked_add(delta).ok_or(Status::BUFFER_TOO_SMALL)?`. -/
def offAddRes (base : RustExpr) (delta : Nat) : RustExpr :=
  if delta == 0 then base
  else okOrStatus (.method base "checked_add" [intLit delta]) "BUFFER_TOO_SMALL"

/-- Boolean condition testing whether `bufExpr.as_ptr()` is NOT 8-byte aligned. -/
def alignBadExpr (bufExpr : RustExpr) : RustExpr :=
  .binary .ne (.binary .bitAnd (.cast (.method bufExpr "as_ptr") RustTy.usize) (intLit 7)) (intLit 0)

/-- Return `Err(Status::INVALID_ARGS)` if `bufExpr` is not 8-byte aligned. -/
def alignCheckStmt (bufExpr : RustExpr) : RustStmt :=
  retErrIf (alignBadExpr bufExpr) "INVALID_ARGS"

/-- Declare `let mut <storageVar>: AlignedBuf<sz> = AlignedBuf::uninit();`. -/
def alignedBufDecl (storageVar : String) (sz : Nat) : RustStmt :=
  letVar storageVar (callPath (fidlPath "AlignedBuf" ["uninit"])) true (some (alignedBufTy sz))

/-- Declare a stack `AlignedBuf<sz>` and zero-initialize `let <sliceVar> = <storageVar>.as_zeroed_mut();`. -/
def alignedBufStmts (storageVar sliceVar : String) (sz : Nat) : List RustStmt :=
  [ alignedBufDecl storageVar sz,
    letVar sliceVar (.method (.var storageVar) "as_zeroed_mut") ]

/-! ### Shared Protocol Markers, Framework-Error Arm & Crate Attributes -/

/-- Standard `#![no_std]`, `#![forbid(unsafe_code)]`, `#![allow(unused_crate_dependencies)]`
    crate-root inner attributes when `standalone = true`. -/
def standaloneInnerAttrs (standalone : Bool) : List RustAttr :=
  if standalone then
    [ RustAttr.noStd,
      RustAttr.innerAttr "forbid(unsafe_code)",
      RustAttr.allowInner ["unused_crate_dependencies"] ]
  else []

/-- Shared `pub struct EncodedResponse<'a> { pub bytes: &'a [u8] }` item. -/
def mkEncodedResponseItem (fieldDoc : List String := []) : RustItem :=
  .struct_ {
    doc := ["Raw view of a validated two-way FIDL response borrowing its receive buffer."]
    attrs := [RustAttr.derive ["Copy", "Clone"]]
    vis := .pub
    name := "EncodedResponse"
    generics := [.lifetime "a"]
    kind := .named [{ doc := fieldDoc, vis := .pub, name := "bytes", ty := RustTy.byteSlice (some "a") false }]
  }

/-- Block `{ vx_fidl::server::close_handle_infos(<handlesExpr>); return Err(<st>); }`. -/
def closeHandlesBlock (handlesExpr st : RustExpr) : RustBlock :=
  .mk [ exprStmt (callPath (fidlServerPath "close_handle_infos") [handlesExpr]),
        exprStmt (.return_ (some (RustExpr.err st))) ] none

/-- Unwrap `Option<T>` or close `handlesExpr` and return `Err(Status::<variant>)`. -/
def okOrCloseHandles (optExpr handlesExpr : RustExpr) (variant : String := "INVALID_ARGS") :
    RustExpr :=
  .match_ optExpr
    [ .mk (.tupleStruct (RustPath.plain "Some") [.ident "v" false]) none (.var "v"),
      .mk (.path (RustPath.plain "None")) none (.block (closeHandlesBlock handlesExpr (statusExpr variant))) ]

/-- Match arm `3 => { ... }` decoding FIDL v2 `framework_error` (ordinal 3) on flexible
    two-way responses, optionally closing `cleanupHandles?` before returning `Err`. -/
def mkFrameworkErrArm (msgExpr : RustExpr) (cleanupHandles? : Option RustExpr := none) :
    RustMatchArm :=
  let readFw := match cleanupHandles? with
    | some hExpr => okOrCloseHandles (callPath (codecViewPath "u32_at") [msgExpr, intLit 24]) hExpr
    | none => okOrStatus (callPath (codecViewPath "u32_at") [msgExpr, intLit 24]) "INVALID_ARGS"
  let closeStmts := match cleanupHandles? with
    | some hExpr => [exprStmt (callPath (fidlServerPath "close_handle_infos") [hExpr])]
    | none => []
  .mk (.lit (.int 3 none)) none (.block (.mk
    (letVar "fw" (.cast readFw RustTy.i32) :: closeStmts)
    (some (RustExpr.err (.if_ (.binary .ne (.var "fw") (intLit 0))
      (.mk [] (some (callPath (zxPath "Status" ["err_from_raw"]) [.var "fw"])))
      (some (statusExpr "NOT_SUPPORTED")))))))

/-- RAII `DecodeCursor<'a>` wrapper closing any unconsumed `HandleInfo` tail on `Drop`
    (used by `SyncClient` and `AsyncClient` so post-receive validation/decode failures and
    skipped unknown flexible envelopes never leak handles in caller `&mut [HandleInfo]` slices). -/
def mkRespCursorGuardItems (guardName : String) : List RustItem :=
  let dcPath := codecViewPath "DecodeCursor"
  let dcTy (lt : String) := RustTy.named dcPath [.lifetime lt]
  let guardTy (lt : String) := RustTy.named (RustPath.plain guardName) [.lifetime lt]
  let f0 := RustExpr.field (.var "self") "0"
  let newFn : RustImplItem := .fn_ {
    attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
    vis := .priv, name := "new"
    params := [
      { name := "buf", ty := RustTy.byteSlice (some "a") false },
      { name := "handles", ty := .ref (some "a") true (.slice handleInfoTy) },
      { name := "inline_end", ty := RustTy.usize } ]
    retTy := some (RustTy.result RustTy.selfTy statusTy)
    body := .mk
      [ ifStmt (.method (callPath (codecViewPath "DecodeCursor" ["new"])
            [.var "buf", emptyMutSlice, .var "inline_end"]) "is_none")
          [ exprStmt (callPath (fidlServerPath "close_handle_infos") [.var "handles"]),
            retErr "INVALID_ARGS" ] ]
      (some (.match_ (callPath (codecViewPath "DecodeCursor" ["new"])
          [.var "buf", .var "handles", .var "inline_end"])
        [ .mk (.tupleStruct (RustPath.plain "Some") [.ident "cur" false]) none
            (RustExpr.ok (callLocal "Self" [.var "cur"])),
          .mk (.path (RustPath.plain "None")) none (statusErr "INVALID_ARGS") ]))
  }
  let advFn : RustImplItem := .fn_ {
    attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
    vis := .priv, name := "advance_ool", selfParam := .refMut none
    params := [{ name := "bytes", ty := RustTy.usize }]
    retTy := some (RustTy.result RustTy.usize statusTy)
    body := .mk
      [ letVar "base" (.method f0 "ool"),
        letVar "next_ool" (okOrStatus (.method (.var "base") "checked_add" [.var "bytes"])),
        retErrIf (.method (callPath (codecViewPath "DecodeCursor" ["new"])
            [.method f0 "msg", emptyMutSlice, .var "next_ool"]) "is_none") "INVALID_ARGS",
        letVar "msg" (.method f0 "msg"),
        letVar "rem_len" (.method f0 "handles_remaining"),
        letVar "rem" (.match_ (.method f0 "take_handle_slice" [.var "rem_len"])
          [ .mk (.tupleStruct (RustPath.plain "Some") [.ident "s" false]) none (.var "s"),
            .mk (.path (RustPath.plain "None")) none emptyMutSlice ]) ]
      (some (.match_ (callPath (codecViewPath "DecodeCursor" ["new"])
          [.var "msg", .var "rem", .var "next_ool"])
        [ .mk (.tupleStruct (RustPath.plain "Some") [.ident "cur" false]) none
            (.block (.mk [.assign .assign f0 (.var "cur")] (some (RustExpr.ok (.var "base"))))),
          .mk (.path (RustPath.plain "None")) none (statusErr "INVALID_ARGS") ]))
  }
  let disarmFn : RustImplItem := .fn_ {
    attrs := [RustAttr.allow ["dead_code"], RustAttr.inlineAlways]
    vis := .priv, name := "disarm", selfParam := .refMut none
    body := .mk
      [ letVar "rem_len" (.method f0 "handles_remaining"),
        ifStmt (.binary .gt (.var "rem_len") (intLit 0))
          [.let_ .wild none (.method f0 "take_handle_slice" [.var "rem_len"])] ] none
  }
  [ .struct_ {
      attrs := [RustAttr.repr ["transparent"]]
      vis := .priv, name := guardName, generics := [.lifetime "a"]
      kind := .tuple [(.priv, dcTy "a")]
    },
    .impl_ {
      generics := [.lifetime "a"], selfTy := guardTy "a"
      items := [newFn, advFn, disarmFn]
    },
    .impl_ {
      generics := [.lifetime "a"]
      traitPath := some (RustPath.qual ["core", "ops"] "Deref", [])
      selfTy := guardTy "a"
      items := [
        .type_ { vis := .priv, name := "Target", ty := dcTy "a" },
        .fn_ { attrs := [RustAttr.inlineAlways], vis := .priv, name := "deref", selfParam := .ref none,
               retTy := some (.ref none false (.path (RustPath.plainAssoc "Self" ["Target"]) [])),
               body := .mk [] (some (.unary .ref f0)) }
      ]
    },
    .impl_ {
      generics := [.lifetime "a"]
      traitPath := some (RustPath.qual ["core", "ops"] "DerefMut", [])
      selfTy := guardTy "a"
      items := [
        .fn_ { attrs := [RustAttr.inlineAlways], vis := .priv, name := "deref_mut", selfParam := .refMut none,
               retTy := some (.ref none true (.path (RustPath.plainAssoc "Self" ["Target"]) [])),
               body := .mk [] (some (.unary .refMut f0)) }
      ]
    },
    .impl_ {
      traitPath := some (RustPath.plain "Drop", [])
      selfTy := guardTy "_"
      items := [
        .fn_ { vis := .priv, name := "drop", selfParam := .refMut none,
               body := .mk
                 [ letVar "rem_len" (.method f0 "handles_remaining"),
                   ifStmt (.binary .gt (.var "rem_len") (intLit 0))
                     [ ifLetSomeStmt "rem" (.method f0 "take_handle_slice" [.var "rem_len"])
                         [exprStmt (callPath (fidlServerPath "close_handle_infos") [.var "rem"])] ] ]
                 none }
      ]
    } ]

/-- Build `#[derive(Copy, Clone)] pub struct <Proto>Marker;` unit struct item. -/
def mkProtocolMarkerStruct (markerName docLine : String) : RustItem :=
  .struct_ {
    doc := [docLine]
    attrs := [RustAttr.derive ["Copy", "Clone"]]
    vis := .pub
    name := markerName
    kind := .unit
  }

/-- Build `pub const <PROTO>_PROTOCOL_NAME: &str = "<wireName>";` constant item. -/
def mkProtocolNameConst (constName protoQualName wireName : String)
    (lt : Option String := none) : RustItem :=
  .const_ {
    doc := [s!"Discoverable name of protocol `{protoQualName}`."]
    vis := .pub
    name := constName
    ty := RustTy.strRef lt
    value := .lit (.str wireName)
  }

/-- Build `impl ProtocolMarker for <Proto>Marker { type SynchronousProxy = ...; const DEBUG_NAME = ...; }`. -/
def mkProtocolMarkerImpl (markerName : String) (syncProxyTy : RustTy) (debugName : String) : RustItem :=
  .impl_ {
    traitPath := some (endpointsPath "ProtocolMarker", [])
    selfTy := RustTy.named (RustPath.plain markerName)
    items := [
      .type_ { vis := .priv, name := "SynchronousProxy", ty := syncProxyTy },
      .const_ { vis := .priv, name := "DEBUG_NAME", ty := RustTy.strRef (some "static"), value := .lit (.str debugName) }
    ]
  }

/-- Build `impl DiscoverableProtocolMarker for <Proto>Marker { const PROTOCOL_NAME: &'static str = <constName>; }`. -/
def mkDiscoverableMarkerImpl (markerName constName : String) : RustItem :=
  .impl_ {
    traitPath := some (endpointsPath "DiscoverableProtocolMarker", [])
    selfTy := RustTy.named (RustPath.plain markerName)
    items := [
      .const_ { vis := .priv, name := "PROTOCOL_NAME", ty := RustTy.strRef (some "static"), value := .var constName }
    ]
  }

/-! ### Total Structural `unsafe` & Local-Variable AST Checkers -/

mutual

def exprHasUnsafe : RustExpr → Bool
  | .lit _ | .var _ | .path _ _ => false
  | .unsafeBlock _ => true
  | .call c args => exprHasUnsafe c || exprsHasUnsafe args
  | .methodCall r _ _ args => exprHasUnsafe r || exprsHasUnsafe args
  | .field b _ => exprHasUnsafe b
  | .index b i => exprHasUnsafe b || exprHasUnsafe i
  | .range lo hi _ => optExprHasUnsafe lo || optExprHasUnsafe hi
  | .unary _ e | .cast e _ | .try_ e => exprHasUnsafe e
  | .binary _ l r => exprHasUnsafe l || exprHasUnsafe r
  | .tuple es | .array es | .macroCall _ es => exprsHasUnsafe es
  | .arrayRepeat v n => exprHasUnsafe v || exprHasUnsafe n
  | .structLit _ fs rest => fieldInitsHasUnsafe fs || optExprHasUnsafe rest
  | .block b | .constBlock b => blockHasUnsafe b
  | .if_ c t e => exprHasUnsafe c || blockHasUnsafe t || optExprHasUnsafe e
  | .ifLet _ s t e => exprHasUnsafe s || blockHasUnsafe t || optExprHasUnsafe e
  | .match_ s arms => exprHasUnsafe s || armsHasUnsafe arms
  | .return_ v => optExprHasUnsafe v

def exprsHasUnsafe : List RustExpr → Bool
  | [] => false
  | e :: es => exprHasUnsafe e || exprsHasUnsafe es

def optExprHasUnsafe : Option RustExpr → Bool
  | none => false
  | some e => exprHasUnsafe e

def fieldInitsHasUnsafe : List (String × Option RustExpr) → Bool
  | [] => false
  | (_, e) :: rest => optExprHasUnsafe e || fieldInitsHasUnsafe rest

def armsHasUnsafe : List RustMatchArm → Bool
  | [] => false
  | .mk _ g b :: rest => optExprHasUnsafe g || exprHasUnsafe b || armsHasUnsafe rest

def stmtHasUnsafe : RustStmt → Bool
  | .let_ _ _ e | .expr e _ => exprHasUnsafe e
  | .assign _ l r => exprHasUnsafe l || exprHasUnsafe r
  | .while_ c b => exprHasUnsafe c || blockHasUnsafe b
  | .for_ _ it b => exprHasUnsafe it || blockHasUnsafe b
  | .comment _ => false

def stmtsHasUnsafe : List RustStmt → Bool
  | [] => false
  | s :: ss => stmtHasUnsafe s || stmtsHasUnsafe ss

def blockHasUnsafe : RustBlock → Bool
  | .mk ss tail => stmtsHasUnsafe ss || optExprHasUnsafe tail

end

def fnHasUnsafe (f : RustFn) : Bool :=
  f.isUnsafe || blockHasUnsafe f.body

def implItemHasUnsafe : RustImplItem → Bool
  | .fn_ f => fnHasUnsafe f
  | .const_ c => exprHasUnsafe c.value
  | .type_ _ => false

mutual

def itemHasUnsafe : RustItem → Bool
  | .struct_ _ | .typeAlias _ | .use_ _ => false
  | .enum_ e => e.variants.any (fun v => match v.kind with | .unit d => optExprHasUnsafe d | _ => false)
  | .const_ c => exprHasUnsafe c.value
  | .static_ s => exprHasUnsafe s.value
  | .fn_ f => fnHasUnsafe f
  | .impl_ im => im.items.any implItemHasUnsafe
  | .mod_ _ _ _ _ inner => itemsHasUnsafe inner

def itemsHasUnsafe : List RustItem → Bool
  | [] => false
  | it :: rest => itemHasUnsafe it || itemsHasUnsafe rest

end

/-- Returns `true` iff any item in `m` contains an `unsafe fn` or `unsafe { ... }` block. -/
def moduleHasUnsafe (m : RustModule) : Bool :=
  itemsHasUnsafe m.items

mutual

def exprUsesVar (name : String) : RustExpr → Bool
  | .var v => v == name
  | .lit _ | .path _ _ => false
  | .call c args => exprUsesVar name c || exprsUsesVar name args
  | .methodCall r _ _ args => exprUsesVar name r || exprsUsesVar name args
  | .field b _ => exprUsesVar name b
  | .index b i => exprUsesVar name b || exprUsesVar name i
  | .range lo hi _ => optExprUsesVar name lo || optExprUsesVar name hi
  | .unary _ e | .cast e _ | .try_ e => exprUsesVar name e
  | .binary _ l r => exprUsesVar name l || exprUsesVar name r
  | .tuple es | .array es | .macroCall _ es => exprsUsesVar name es
  | .arrayRepeat v n => exprUsesVar name v || exprUsesVar name n
  | .structLit _ fs rest => fieldInitsUsesVar name fs || optExprUsesVar name rest
  | .block b | .unsafeBlock b | .constBlock b => blockUsesVar name b
  | .if_ c t e => exprUsesVar name c || blockUsesVar name t || optExprUsesVar name e
  | .ifLet _ s t e => exprUsesVar name s || blockUsesVar name t || optExprUsesVar name e
  | .match_ s arms => exprUsesVar name s || armsUsesVar name arms
  | .return_ v => optExprUsesVar name v

def exprsUsesVar (name : String) : List RustExpr → Bool
  | [] => false
  | e :: es => exprUsesVar name e || exprsUsesVar name es

def optExprUsesVar (name : String) : Option RustExpr → Bool
  | none => false
  | some e => exprUsesVar name e

def fieldInitsUsesVar (name : String) : List (String × Option RustExpr) → Bool
  | [] => false
  | (k, e) :: rest =>
    (match e with | none => k == name | some ex => exprUsesVar name ex) || fieldInitsUsesVar name rest

def armsUsesVar (name : String) : List RustMatchArm → Bool
  | [] => false
  | .mk _ g b :: rest => optExprUsesVar name g || exprUsesVar name b || armsUsesVar name rest

def stmtUsesVar (name : String) : RustStmt → Bool
  | .let_ _ _ e | .expr e _ => exprUsesVar name e
  | .assign _ l r => exprUsesVar name l || exprUsesVar name r
  | .while_ c b => exprUsesVar name c || blockUsesVar name b
  | .for_ _ it b => exprUsesVar name it || blockUsesVar name b
  | .comment _ => false

def stmtsUsesVar (name : String) : List RustStmt → Bool
  | [] => false
  | s :: ss => stmtUsesVar name s || stmtsUsesVar name ss

def blockUsesVar (name : String) : RustBlock → Bool
  | .mk ss tail => stmtsUsesVar name ss || optExprUsesVar name tail

end

end FidlgenCurry.Codegen.Rust.Builders
