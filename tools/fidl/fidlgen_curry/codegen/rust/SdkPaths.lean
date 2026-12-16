-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import tools.fidl.fidlgen_curry.codegen.rust.Ast

/-!
# Canonical External SDK `RustPath`s & Common `RustTy`s (`SdkPaths`)

Single source of truth for external `vx_*` / `core::*` `RustPath` constructors, common
Zircon/FIDL `RustTy`s, and RFC-0028 `ObjectType` / `Rights` expression renderers shared
across all Rust codegen facets (`Types`, `Server`, `AsyncClient`, `SyncClient`).
-/

namespace FidlgenCurry.Codegen.Rust.SdkPaths

open FidlgenCurry.Codegen.Rust

/-! ### External Crate `RustPath` Constructors (Eligible for Automatic `use` Hoisting) -/

def zxPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_zx"] item tail

def typesPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_types"] item tail

def fidlPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl"] item tail

def fidlServerPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl", "server"] item tail

def endpointsPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl", "endpoints"] item tail

def asyncClientPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl_async_client"] item tail

def codecEncPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl_codec", "enc"] item tail

def codecViewPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl_codec", "view"] item tail

def vecViewsPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl_codec", "vec_views"] item tail

def wirePath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl_wire"] item tail

def persistPath (item : String) (tail : List String := []) : RustPath :=
  RustPath.extAssoc ["vx_fidl_persist"] item tail

/-! ### Standard Qualified `core::*` Paths -/

def bitOrTraitPath : RustPath :=
  RustPath.qual ["core", "ops"] "BitOr"

def defaultTraitPath : RustPath :=
  RustPath.qual ["core", "default"] "Default"

def iterTraitPath : RustPath :=
  RustPath.qual ["core", "iter"] "Iterator"

def memReplacePath : RustPath :=
  RustPath.qual ["core", "mem"] "replace"

def memTakePath : RustPath :=
  RustPath.qual ["core", "mem"] "take"

def memForgetPath : RustPath :=
  RustPath.qual ["core", "mem"] "forget"

def manuallyDropNewPath : RustPath :=
  RustPath.qual ["core", "mem"] "ManuallyDrop" ["new"]

/-! ### Canonical Zircon & FIDL SDK `RustTy`s -/

def statusTy : RustTy :=
  RustTy.named (zxPath "Status")

def zxTimeTy : RustTy :=
  RustTy.named (typesPath "ZxTime")

def unitResultTy : RustTy :=
  RustTy.result .unit statusTy

def channelTy : RustTy :=
  RustTy.named (zxPath "Channel")

def handleTy : RustTy :=
  RustTy.named (zxPath "Handle")

def handleInfoTy : RustTy :=
  RustTy.named (zxPath "HandleInfo")

def nullableHandleTy : RustTy :=
  RustTy.named (zxPath "NullableHandle")

def objectTypeTy : RustTy :=
  RustTy.named (zxPath "ObjectType")

def rightsTy : RustTy :=
  RustTy.named (zxPath "Rights")

def handleDispTy (lt : String := "static") : RustTy :=
  RustTy.named (zxPath "HandleDisposition") [.lifetime lt]

def handleRefTy (lt : Option String := some "a") : RustTy :=
  RustTy.named (zxPath "HandleRef") (match lt with | some l => [.lifetime l] | none => [])

def mutByteSliceTy : RustTy :=
  RustTy.byteSlice none true

def mutHandleSliceTy (lt : String := "static") : RustTy :=
  .ref none true (.slice (handleDispTy lt))

def decodeCursorTy (lt : Option String := none) : RustTy :=
  RustTy.named (codecViewPath "DecodeCursor") [.lifetime (lt.getD "_")]

def encodedViewTy (lt : String := "a") : RustTy :=
  RustTy.named (codecViewPath "EncodedView") [.lifetime lt]

def alignedBufTy (bytes : Nat) : RustTy :=
  RustTy.named (fidlPath "AlignedBuf") [.constExpr (toString bytes)]

def asyncClientTy : RustTy :=
  RustTy.named (asyncClientPath "AsyncClient")

def pendingCallTy : RustTy :=
  RustTy.named (asyncClientPath "PendingCall")

def replyLenTy : RustTy :=
  RustTy.named (asyncClientPath "ReplyLen")

/-! ### RFC-0028 Zircon Handle ObjectType & Rights AST Expressions -/

/-- Zircon channel object type (`ZX_OBJ_TYPE_CHANNEL = 4`) for FIDL endpoints. -/
def zxEndpointObjType : Nat := 4

/-- Default channel rights (`ZX_DEFAULT_CHANNEL_RIGHTS = 0x0000_F00E`) for FIDL endpoints. -/
def zxEndpointRights : Nat := 0x0000f00e

/-- Render a FIDL IR `zx_obj_type_t` natural number as a `vx_zx::ObjectType` expression. -/
def zxObjTypeExpr (objType : Nat) : RustExpr :=
  match objType with
  | 0 => .pathOf (zxPath "ObjectType" ["NONE"])
  | 3 => .pathOf (zxPath "ObjectType" ["VMO"])
  | 4 => .pathOf (zxPath "ObjectType" ["CHANNEL"])
  | 5 => .pathOf (zxPath "ObjectType" ["EVENT"])
  | 6 => .pathOf (zxPath "ObjectType" ["PORT"])
  | 16 => .pathOf (zxPath "ObjectType" ["EVENTPAIR"])
  | 31 => .pathOf (zxPath "ObjectType" ["STREAM"])
  | 33 => .pathOf (zxPath "ObjectType" ["IOB"])
  | n => .call (.pathOf (zxPath "ObjectType" ["from_raw"])) [.lit (.int n (some "u32"))]

/-- Render a FIDL IR `zx_rights_t` natural number as a `vx_zx::Rights` expression. -/
def zxRightsExpr (rights : Nat) : RustExpr :=
  if rights == 0x80000000 then .pathOf (zxPath "Rights" ["SAME_RIGHTS"])
  else if rights == 0x0000f00e then .pathOf (zxPath "Rights" ["CHANNEL_DEFAULT"])
  else if rights == 0 then .pathOf (zxPath "Rights" ["NONE"])
  else .call (.pathOf (zxPath "Rights" ["from_bits_retain"])) [.lit (.int rights (some "u32"))]

end FidlgenCurry.Codegen.Rust.SdkPaths
