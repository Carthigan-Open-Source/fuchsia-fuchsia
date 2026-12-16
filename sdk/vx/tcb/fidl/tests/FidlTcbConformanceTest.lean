/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Kernel-checked conformance, refutation, and universal fuel-sufficiency tests
(`role = "test"`) for the minimal decoder-only FIDL v2 TCB
(`//sdk/vx/tcb/fidl:{wire,schema,ir,persist}`).
-/
import sdk.vx.tcb.zircon.types.Types
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Ir
import sdk.vx.tcb.fidl.Persist

namespace Sdk.Vx.Tcb.Fidl.Tests

open Sdk.Vx.Tcb.Zircon.Types
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Tcb.Fidl.Ir
open Sdk.Vx.Tcb.Fidl.Persist

private def bytesOf (xs : List Nat) : List Byte :=
  xs.map (BitVec.ofNat 8)

private def mkH (h : ZxHandle) (t : ZxObjType) (r : ZxRights) : FidlHandle :=
  { handle := h, objType := t, rights := r }

private def repeatBytes (n : Nat) (b : Byte) : List Byte :=
  List.replicate n b

/-- Canonical 8-byte FIDL v2 `WireMetadata` literal wire bytes (`RFC-0120`:
    `disambiguator = 0x00`, `magic = 0x01`, `at_rest_flags = [0x02, 0x00]`,
    `reserved = [0x00, 0x00, 0x00, 0x00]`). -/
private def literalWireMetadataV2Bytes : List Byte :=
  bytesOf [0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00]

/-! ## Literal Header Layouts, Exhaustive Header Negative Errors & RFC-0138

Literal byte-pinned 16-byte transactional headers and 8-byte RFC-0120 `WireMetadata`
headers, RFC-0138 `dynamic_flags` relaxation, and exhaustive negative header errors. -/

def strictMethod : FidlMethod := {
  name := "StrictCall"
  ordinal := 0x1122334455667788#64
  strict := true
  kind := .twoWay none none
}

def flexMethod : FidlMethod := {
  name := "FlexCall"
  ordinal := 0x2233445566778899#64
  strict := false
  kind := .twoWay none none
}

def eventMethod : FidlMethod := {
  name := "OnReady"
  ordinal := 0x33445566778899aa#64
  strict := true
  kind := .event none
}

theorem rfc0138_dynamicFlags_bitmask_conformance :
    dynamicFlagsKnownMask = 0x80#8 ∧
    dynamicFlagsTruncate 0x00#8 = dynamicFlagsStrict ∧
    dynamicFlagsTruncate 0x7f#8 = dynamicFlagsStrict ∧
    dynamicFlagsTruncate 0x01#8 = dynamicFlagsStrict ∧
    dynamicFlagsTruncate 0x55#8 = dynamicFlagsStrict ∧
    dynamicFlagsTruncate 0x80#8 = dynamicFlagsFlexible ∧
    dynamicFlagsTruncate 0x81#8 = dynamicFlagsFlexible ∧
    dynamicFlagsTruncate 0xff#8 = dynamicFlagsFlexible ∧
    dynamicFlagsIsFlexible 0x00#8 = false ∧
    dynamicFlagsIsFlexible 0x7f#8 = false ∧
    dynamicFlagsIsFlexible 0x80#8 = true ∧
    dynamicFlagsIsFlexible 0xff#8 = true := by
  decide

/-- Literal byte-offset check for `fidl_message_header_t` (preventing symmetric
    `encodeHeader` / `decodeHeaderBytes` field-swap bugs) plus exhaustive negative
    coverage of `decodeHeaderBytes` and `validateHeaderV2`. -/
theorem literal_transactional_header_layout_and_negative_errors :
    -- Exact wire layout of `fidl_message_header_t`:
    -- [0..3] txid LE (`0x01020304`), [4] at_rest_flags[0] (`0x02`), [5] at_rest_flags[1] (`0x00`),
    -- [6] dynamic_flags (`0x00`), [7] magic_number (`0x01`), [8..15] ordinal LE (`0x1122334455667788`)
    let rawStrictHdr := bytesOf [
      0x04, 0x03, 0x02, 0x01,
      0x02, 0x00, 0x00, 0x01,
      0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11
    ]
    let rawFlexOnStrictHdr := bytesOf [
      0x01, 0x00, 0x00, 0x00,
      0x02, 0x00, 0xff, 0x01,
      0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11
    ]
    let rawUnknownAtRestHdr := bytesOf [
      0x01, 0x00, 0x00, 0x00,
      0xfd ||| 0x02, 0xff, 0x7f, 0x01,
      0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22
    ]
    let rawEventHdr := bytesOf [
      0x00, 0x00, 0x00, 0x00,
      0x02, 0x00, 0x00, 0x01,
      0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33
    ]
    -- Swapping byte 4 (`at_rest_flags[0]`) and byte 7 (`magic_number`) is caught!
    let swappedMagicAndFlagsHdr := bytesOf [
      0x01, 0x00, 0x00, 0x00,
      0x01, 0x00, 0x00, 0x02,
      0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11
    ]
    let badMagicHdr := bytesOf [
      0x01, 0x00, 0x00, 0x00,
      0x02, 0x00, 0x00, 0x00,
      0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11
    ]
    let missingV2FlagHdr := bytesOf [
      0x01, 0x00, 0x00, 0x00,
      0x00, 0x00, 0x00, 0x01,
      0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11
    ]
    let zeroOrdinalHdr := bytesOf [
      0x01, 0x00, 0x00, 0x00,
      0x02, 0x00, 0x00, 0x01,
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00
    ]
    encodeHeader { txid := 0x01020304#32, dynamicFlags := 0x00#8, ordinal := strictMethod.ordinal } =
      rawStrictHdr ∧
    decodeHeaderBytes rawStrictHdr = .ok {
      txid := 0x01020304#32
      atRestFlags0 := 0x02#8
      atRestFlags1 := 0x00#8
      dynamicFlags := 0x00#8
      magicNumber := 0x01#8
      ordinal := strictMethod.ordinal
    } ∧
    -- RFC-0138: known ordinals accept ALL dynamic_flags & unknown at-rest flag bits
    decodeTransactionalMsg [] strictMethod .request rawStrictHdr [] =
      .ok { txid := 0x01020304#32, ordinal := strictMethod.ordinal, payload := none } ∧
    decodeTransactionalMsg [] strictMethod .request rawFlexOnStrictHdr [] =
      .ok { txid := 1#32, ordinal := strictMethod.ordinal, payload := none } ∧
    decodeTransactionalMsg [] flexMethod .request rawUnknownAtRestHdr [] =
      .ok { txid := 1#32, ordinal := flexMethod.ordinal, payload := none } ∧
    -- `FidlMethodKind.event` accepts `.response` with `txid = 0` and rejects `.request`
    decodeTransactionalMsg [] eventMethod .response rawEventHdr [] =
      .ok { txid := 0#32, ordinal := eventMethod.ordinal, payload := none } ∧
    decodeTransactionalMsg [] eventMethod .request rawEventHdr [] =
      .error (.schema .invalidDirection) ∧
    -- Negative cases for every `decodeHeaderBytes` and `validateHeaderV2` error
    decodeHeaderBytes (rawStrictHdr.take 15) = .error .tooFewBytes ∧
    decodeHeaderBytes (rawStrictHdr ++ [0x00#8]) = .error .tooManyBytes ∧
    decodeTransactionalMsg [] strictMethod .request swappedMagicAndFlagsHdr [] =
      .error (.schema (.wire .invalidMagicNumber)) ∧
    decodeTransactionalMsg [] strictMethod .request badMagicHdr [] =
      .error (.schema (.wire .invalidMagicNumber)) ∧
    decodeTransactionalMsg [] strictMethod .request missingV2FlagHdr [] =
      .error (.schema (.wire .unsupportedWireFormat)) ∧
    decodeTransactionalMsg [] strictMethod .request zeroOrdinalHdr [] =
      .error (.schema (.wire .invalidOrdinal)) ∧
    decodeTransactionalMsg [] strictMethod .request rawEventHdr [] =
      .error (.schema (.wire .invalidTxid)) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-! ## IEEE-754 `float32` / `float64` Scalar Wire Conformance (`float.gidl`)

IEEE-754 `float32` / `float64` scalar wire decoding matching upstream `float.gidl`. -/

def float32StructTy : FidlType :=
  .struct 4 [{ name := "value", ty := .prim .float32, offset := 0 }] false

def float64StructTy : FidlType :=
  .struct 8 [{ name := "value", ty := .prim .float64, offset := 0 }] false

theorem float32_and_float64_gidl_decode_conformance :
    FidlPrimType.float32.inlineSize = 4 ∧
    FidlPrimType.float32.alignment = 4 ∧
    FidlPrimType.float64.inlineSize = 8 ∧
    FidlPrimType.float64.alignment = 8 ∧
    -- float32: +0.0, -0.0, +1.0, -1.0, Max, SmallestDenormPos, +Inf, QNaN, SNaN
    decodeValue [] float32StructTy (bytesOf [0x00, 0x00, 0x00, 0x00, 0, 0, 0, 0]) [] =
      .ok (.struct [.float32 0x00000000#32]) ∧
    decodeValue [] float32StructTy (bytesOf [0x00, 0x00, 0x00, 0x80, 0, 0, 0, 0]) [] =
      .ok (.struct [.float32 0x80000000#32]) ∧
    decodeValue [] float32StructTy (bytesOf [0x00, 0x00, 0x80, 0x3f, 0, 0, 0, 0]) [] =
      .ok (.struct [.float32 0x3f800000#32]) ∧
    decodeValue [] float32StructTy (bytesOf [0x00, 0x00, 0x80, 0xbf, 0, 0, 0, 0]) [] =
      .ok (.struct [.float32 0xbf800000#32]) ∧
    decodeValue [] float32StructTy (bytesOf [0xff, 0xff, 0x7f, 0x7f, 0, 0, 0, 0]) [] =
      .ok (.struct [.float32 0x7f7fffff#32]) ∧
    decodeValue [] float32StructTy (bytesOf [0x01, 0x00, 0x00, 0x00, 0, 0, 0, 0]) [] =
      .ok (.struct [.float32 0x00000001#32]) ∧
    decodeValue [] float32StructTy (bytesOf [0x00, 0x00, 0x80, 0x3f, 0, 0, 0, 0x01]) [] =
      .error (.schema (.wire .nonZeroPadding)) ∧
    -- float64: -0.0, +1.0, -1.0, Max, SmallestDenormPos
    decodeValue [] float64StructTy (bytesOf [0, 0, 0, 0, 0, 0, 0, 0x80]) [] =
      .ok (.struct [.float64 0x8000000000000000#64]) ∧
    decodeValue [] float64StructTy (bytesOf [0, 0, 0, 0, 0, 0, 0xf0, 0x3f]) [] =
      .ok (.struct [.float64 0x3ff0000000000000#64]) ∧
    decodeValue [] float64StructTy (bytesOf [0, 0, 0, 0, 0, 0, 0xf0, 0xbf]) [] =
      .ok (.struct [.float64 0xbff0000000000000#64]) ∧
    decodeValue [] float64StructTy (bytesOf [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xef, 0x7f]) [] =
      .ok (.struct [.float64 0x7fefffffffffffff#64]) ∧
    decodeValue [] float64StructTy (bytesOf [0x01, 0, 0, 0, 0, 0, 0, 0]) [] =
      .ok (.struct [.float64 0x0000000000000001#64]) ∧
    (FidlValue.float32 0x3f800000#32).scalarBits? = none ∧
    (FidlValue.float64 0x3ff0000000000000#64).scalarBits? = none :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-! ## Explicit 32-Level OOL Recursion Depth (`recursive_depth.gidl`)

Explicit 32-level out-of-line recursion depth (`maxOolDepth = 32`), covering empty vs.
non-empty strings, vectors, tables, boxes, and inline/out-of-line known and unknown
envelopes matching upstream `recursive_depth.gidl`. -/

def recBoxTy : FidlType :=
  .struct 8 [{ name := "inner", ty := .box (.ref "RecBox" 8 8), offset := 0 }] false

def recBoxEnv : FidlTypeEnv := [("RecBox", recBoxTy)]

def mkRecBoxVal : Nat → FidlValue
  | 0 => .struct [.null]
  | n + 1 => .struct [.box (mkRecBoxVal n)]

def mkRecBoxWire (n : Nat) : List Byte :=
  repeatBytes (n * 8) 0xff#8 ++ repeatBytes 8 0x00#8

set_option maxRecDepth 8192 in
theorem oolDepth32_recursive_box_conformance :
    maxOolDepth = 32 ∧
    refUnfoldFuel recBoxEnv = 34 ∧
    decodeValue recBoxEnv recBoxTy (mkRecBoxWire 32) [] = .ok (mkRecBoxVal 32) ∧
    decodeValue recBoxEnv recBoxTy (mkRecBoxWire 33) [] = .error (.schema .depthExceeded) :=
  ⟨rfl, rfl, rfl, rfl⟩

def recStrTy : FidlType :=
  .struct 24 [
    { name := "inner", ty := .box (.ref "RecStr" 24 8), offset := 0 },
    { name := "str", ty := .string none true, offset := 8 }
  ] false

def recStrEnv : FidlTypeEnv := [("RecStr", recStrTy)]

def mkRecStrVal (leafStr : FidlValue) : Nat → FidlValue
  | 0 => .struct [.null, leafStr]
  | n + 1 => .struct [.box (mkRecStrVal leafStr n), .null]

def recVecTy : FidlType :=
  .struct 24 [
    { name := "inner", ty := .box (.ref "RecVec" 24 8), offset := 0 },
    { name := "vec", ty := .vector (.prim .uint8) none true, offset := 8 }
  ] false

def recVecEnv : FidlTypeEnv := [("RecVec", recVecTy)]

def mkRecVecVal (leafVec : FidlValue) : Nat → FidlValue
  | 0 => .struct [.null, leafVec]
  | n + 1 => .struct [.box (mkRecVecVal leafVec n), .null]

private def recLeafFrame (count : Nat) (present : Bool) : List Byte :=
  repeatBytes 8 0x00#8 ++
  encodeU64LE (BitVec.ofNat 64 count) ++
  encodeU64LE (if present then presencePresent else presenceAbsent)

private def recPrefixFrames (n : Nat) : List Byte :=
  (List.replicate n (repeatBytes 8 0xff#8 ++ repeatBytes 16 0x00#8)).flatten

set_option maxRecDepth 8192 in
theorem oolDepth32_empty_vs_nonempty_string_and_vector :
    let emptyAt32Wire := recPrefixFrames 32 ++ recLeafFrame 0 true
    let strXAt31Wire := recPrefixFrames 31 ++ recLeafFrame 1 true ++ bytesOf [0x58, 0, 0, 0, 0, 0, 0, 0]
    let strXAt32Wire := recPrefixFrames 32 ++ recLeafFrame 1 true ++ bytesOf [0x58, 0, 0, 0, 0, 0, 0, 0]
    let vec1At31Wire := recPrefixFrames 31 ++ recLeafFrame 1 true ++ bytesOf [0x2a, 0, 0, 0, 0, 0, 0, 0]
    let vec1At32Wire := recPrefixFrames 32 ++ recLeafFrame 1 true ++ bytesOf [0x2a, 0, 0, 0, 0, 0, 0, 0]
    decodeValue recStrEnv recStrTy emptyAt32Wire [] = .ok (mkRecStrVal (.string []) 32) ∧
    decodeValue recStrEnv recStrTy strXAt31Wire [] = .ok (mkRecStrVal (.string [0x58#8]) 31) ∧
    decodeValue recStrEnv recStrTy strXAt32Wire [] = .error (.schema .depthExceeded) ∧
    decodeValue recVecEnv recVecTy emptyAt32Wire [] = .ok (mkRecVecVal (.vector []) 32) ∧
    decodeValue recVecEnv recVecTy vec1At31Wire [] = .ok (mkRecVecVal (.vector [.uint8 0x2a#8]) 31) ∧
    decodeValue recVecEnv recVecTy vec1At32Wire [] = .error (.schema .depthExceeded) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

def recUnionTy : FidlType :=
  .struct 24 [
    { name := "inner", ty := .box (.ref "RecUnion" 24 8), offset := 0 },
    { name := "u", ty := .union [{ ordinal := 1#64, name := "x", ty := .prim .uint32 }] true true false, offset := 8 }
  ] false

def recUnionEnv : FidlTypeEnv := [("RecUnion", recUnionTy)]

def mkRecUnionVal (leafU : FidlValue) : Nat → FidlValue
  | 0 => .struct [.null, leafU]
  | n + 1 => .struct [.box (mkRecUnionVal leafU n), .null]

def recTableTy : FidlType :=
  .struct 24 [
    { name := "inner", ty := .box (.ref "RecTable" 24 8), offset := 0 },
    { name := "t", ty := .table [] false, offset := 8 }
  ] false

def recTableEnv : FidlTypeEnv := [("RecTable", recTableTy)]

def mkRecTableVal (leafT : FidlValue) : Nat → FidlValue
  | 0 => .struct [.null, leafT]
  | n + 1 => .struct [.box (mkRecTableVal leafT n), .table []]

private def recTablePrefixFrames (n : Nat) : List Byte :=
  (List.replicate n (repeatBytes 8 0xff#8 ++ encodeU64LE 0#64 ++ encodeU64LE presencePresent)).flatten

set_option maxRecDepth 8192 in
theorem oolDepth32_union_and_table_envelopes :
    let inlineKnownEnv := bytesOf [1, 0, 0, 0, 0, 0, 0, 0, 42, 0, 0, 0, 0, 0, 1, 0]
    let inlineUnkEnv := bytesOf [99, 0, 0, 0, 0, 0, 0, 0, 42, 0, 0, 0, 0, 0, 1, 0]
    let unionAt31Wire := recPrefixFrames 31 ++ repeatBytes 8 0x00#8 ++ inlineKnownEnv
    let unionAt32Wire := recPrefixFrames 32 ++ repeatBytes 8 0x00#8 ++ inlineKnownEnv
    let unkUnionAt31Wire := recPrefixFrames 31 ++ repeatBytes 8 0x00#8 ++ inlineUnkEnv
    let unkUnionAt32Wire := recPrefixFrames 32 ++ repeatBytes 8 0x00#8 ++ inlineUnkEnv
    let emptyTableAt32Wire :=
      recTablePrefixFrames 32 ++ repeatBytes 8 0x00#8 ++ encodeU64LE 0#64 ++ encodeU64LE presencePresent
    let tblUnkInlineAt30Wire :=
      recTablePrefixFrames 30 ++ repeatBytes 8 0x00#8 ++
      encodeU64LE 1#64 ++ encodeU64LE presencePresent ++
      bytesOf [42, 0, 0, 0, 0, 0, 1, 0]
    let tblUnkInlineAt31Wire :=
      recTablePrefixFrames 31 ++ repeatBytes 8 0x00#8 ++
      encodeU64LE 1#64 ++ encodeU64LE presencePresent ++
      bytesOf [42, 0, 0, 0, 0, 0, 1, 0]
    decodeValue recUnionEnv recUnionTy unionAt31Wire [] =
      .ok (mkRecUnionVal (.union 1#64 (.uint32 42#32)) 31) ∧
    decodeValue recUnionEnv recUnionTy unionAt32Wire [] = .error (.schema .depthExceeded) ∧
    decodeValue recUnionEnv recUnionTy unkUnionAt31Wire [] =
      .ok (mkRecUnionVal (.unionUnknown 99#64 (.inline 42#32 [])) 31) ∧
    decodeValue recUnionEnv recUnionTy unkUnionAt32Wire [] = .error (.schema .depthExceeded) ∧
    decodeValue recTableEnv recTableTy emptyTableAt32Wire [] =
      .ok (mkRecTableVal (.table []) 32) ∧
    decodeValue recTableEnv recTableTy tblUnkInlineAt30Wire [] =
      .ok (mkRecTableVal (.table [(1, .unknown (.inline 42#32 []))]) 30) ∧
    decodeValue recTableEnv recTableTy tblUnkInlineAt31Wire [] = .error (.schema .depthExceeded) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-! ## RFC-0120 `isResource` Value/Resource & Persistence Validation

`isResource : Bool` value/resource struct, table, union, and persistence validation,
including `resource struct { x uint32 }` with zero handle fields and unknown flexible
table/union envelopes carrying handles on value types per GIDL. -/

def valStructTy : FidlType :=
  .struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] false

/-- `resource struct { x uint32 }` with zero handle fields (must still be rejected by RFC-0120
    persistence and value-type checks!). -/
def handlelessResStructTy : FidlType :=
  .struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] true

def resStructTy : FidlType :=
  .struct 4 [{
    name := "h"
    ty := .handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHTS_BASIC, nullable := false }
    offset := 0
  }] true

def valTableTy : FidlType :=
  .table [{ ordinal := 1, name := "y", ty := .prim .uint64 }] false

def resTableTy : FidlType :=
  .table [{ ordinal := 1, name := "y", ty := .prim .uint64 }] true

def emptyResTableWrapStructTy : FidlType :=
  .struct 16 [{ name := "rt", ty := .table [] true, offset := 0 }] false

def resOuterWithValTableTy : FidlType :=
  .struct 24 [
    {
      name := "h"
      ty := .handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHTS_BASIC, nullable := false }
      offset := 0
    },
    { name := "vt", ty := valTableTy, offset := 8 }
  ] true

def valFlexUnionTy : FidlType :=
  .union [{ ordinal := 1#64, name := "x", ty := .prim .uint32 }] true false false

def valStrictUnionTy : FidlType :=
  .union [{ ordinal := 1#64, name := "x", ty := .prim .uint32 }] false false false

def recValTableTy : FidlType :=
  .table [
    { ordinal := 1, name := "child", ty := .box (.ref "RecValTable" 16 8) },
    { ordinal := 2, name := "x", ty := .prim .uint32 }
  ] false

def recValTableEnv : FidlTypeEnv := [("RecValTable", recValTableTy)]

def recResBoxTy : FidlType :=
  .struct 16 [
    { name := "inner", ty := .box (.ref "RecResBox" 16 8), offset := 0 },
    {
      name := "h"
      ty := .handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHTS_BASIC, nullable := true }
      offset := 8
    }
  ] true

def recResBoxEnv : FidlTypeEnv := [("RecResBox", recResBoxTy)]

theorem rfc0120_isResource_value_and_unknown_handles :
    let h0 := mkH 0x10#32 ZX_OBJ_TYPE_EVENT ZX_DEFAULT_EVENT_RIGHTS
    let h1 := mkH 0x11#32 ZX_OBJ_TYPE_EVENT ZX_DEFAULT_EVENT_RIGHTS
    let h2 := mkH 0x12#32 ZX_OBJ_TYPE_EVENT ZX_DEFAULT_EVENT_RIGHTS
    let valWire := bytesOf [0x2a, 0, 0, 0, 0, 0, 0, 0]
    let tblUnkWire := bytesOf [
      2, 0, 0, 0, 0, 0, 0, 0,
      0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
      8, 0, 0, 0, 0, 0, 0, 0,
      16, 0, 0, 0, 3, 0, 0, 0,
      67, 0, 0, 0, 0, 0, 0, 0
    ] ++ repeatBytes 16 0xab#8
    let unionUnkWire := bytesOf [
      0xd2, 0x04, 0, 0, 0, 0, 0, 0,
      16, 0, 0, 0, 2, 0, 0, 0
    ] ++ repeatBytes 16 0xcd#8
    valStructTy.containsHandle [] = false ∧
    handlelessResStructTy.containsHandle [] = true ∧
    resStructTy.containsHandle [] = true ∧
    valStructTy.isResourceValid false [] = true ∧
    handlelessResStructTy.isResourceValid false [] = false ∧
    resStructTy.isResourceValid false [] = false ∧
    resStructTy.isResourceValid true [] = true ∧
    decodeValueWithResource [] valStructTy false valWire [] = .ok (.struct [.uint32 42#32]) ∧
    decodeValueWithResource [] valStructTy false valWire [h0] =
      .error (.schema (.wire .unexpectedHandles)) ∧
    decodeValueWithResource [] resStructTy false (bytesOf [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]) [h0] =
      .error (.schema .handleInValueType) ∧
    -- Value flexible table skips unknown envelope with handles and closes/drops its handles
    decodeValueWithResource [] valTableTy false tblUnkWire [h0, h1, h2] =
      .ok (.table [(1, .known (.uint64 67#64)), (2, .unknown (.outOfLine (repeatBytes 16 0xab#8) []))]) ∧
    -- Resource flexible table (`isResource = true`) preserves handles in unknown envelope
    decodeValueWithResource [] resTableTy true tblUnkWire [h0, h1, h2] =
      .ok (.table [(1, .known (.uint64 67#64)), (2, .unknown (.outOfLine (repeatBytes 16 0xab#8) [h0, h1, h2]))]) ∧
    -- Nested value table inside an outer resource struct still drops handles from the nested value table's unknown envelopes
    (let outerWire := bytesOf [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0] ++ tblUnkWire
     let h0Atten := mkH 0x10#32 ZX_OBJ_TYPE_EVENT ZX_RIGHTS_BASIC
     decodeValueWithResource [] resOuterWithValTableTy true outerWire [h0, h1, h2, h0] =
       .ok (.struct [
         .handle h0Atten,
         .table [(1, .known (.uint64 67#64)), (2, .unknown (.outOfLine (repeatBytes 16 0xab#8) []))]
       ])) ∧
    emptyResTableWrapStructTy.containsHandle [] = true ∧
    emptyResTableWrapStructTy.isResourceValid false [] = false ∧
    decodeValueWithResource [] valFlexUnionTy false unionUnkWire [h0, h1] =
      .ok (.unionUnknown 1234#64 (.outOfLine (repeatBytes 16 0xcd#8) [])) ∧
    decodeValueWithResource [] valStrictUnionTy false
      (bytesOf [1, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 1, 0]) [h0] =
      .error (.schema (.wire .unexpectedHandles)) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-- Literal 8-byte RFC-0120 `WireMetadata` header tests covering every error of
    `decodeWireMetadata`, `validateWireMetadataV2`, and `decodePersisted` (including
    `resource struct { x uint32 }` with zero handle fields). -/
theorem rfc0120_persist_literal_metadata_and_negative_errors :
    let payload := bytesOf [0x2a, 0, 0, 0, 0, 0, 0, 0]
    let validPersisted := literalWireMetadataV2Bytes ++ payload
    let unknownAtRestPersisted := bytesOf [0x00, 0x01, 0xfe, 0xff, 0x00, 0x00, 0x00, 0x00] ++ payload
    let badDisambig := bytesOf [0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00] ++ payload
    let badMagic := bytesOf [0x00, 0x02, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00] ++ payload
    let missingV2Bit := bytesOf [0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00] ++ payload
    let nonZeroRes0 := bytesOf [0x00, 0x01, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00] ++ payload
    let nonZeroRes1 := bytesOf [0x00, 0x01, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00] ++ payload
    let nonZeroRes2 := bytesOf [0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00] ++ payload
    let nonZeroRes3 := bytesOf [0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01] ++ payload
    let optUnionTy := FidlType.union [{ ordinal := 1#64, name := "x", ty := .prim .uint32 }] true true false
    -- Literal byte layout of `WireMetadata`
    decodeWireMetadata literalWireMetadataV2Bytes = .ok wireMetadataV2 ∧
    decodeWireMetadata (literalWireMetadataV2Bytes.take 7) = .error .tooFewBytes ∧
    decodeWireMetadata (literalWireMetadataV2Bytes ++ [0x00#8]) = .error .tooManyBytes ∧
    -- Persistable top-level layout classification (rejecting resource structs/tables/unions!)
    isPersistableTopLevel valStructTy = true ∧
    isPersistableTopLevel handlelessResStructTy = false ∧
    isPersistableTopLevel valTableTy = true ∧
    isPersistableTopLevel resTableTy = false ∧
    isPersistableTopLevel valFlexUnionTy = true ∧
    isPersistableTopLevel (.prim .uint32) = false ∧
    isPersistableTopLevel (.string none false) = false ∧
    isPersistableTopLevel optUnionTy = false ∧
    -- Valid decode + unknown at-rest flag bits ignored
    decodePersisted [] valStructTy validPersisted = .ok (.struct [.uint32 42#32]) ∧
    decodePersisted [] valStructTy unknownAtRestPersisted = .ok (.struct [.uint32 42#32]) ∧
    -- `resource struct { x uint32 }` (zero handles!) rejected with `.resourceTypeNotPersistable`
    decodePersisted [] handlelessResStructTy validPersisted =
      .error (.schema .resourceTypeNotPersistable) ∧
    decodePersistedValue [] valStructTy true validPersisted =
      .error (.schema .resourceTypeNotPersistable) ∧
    decodePersisted [] resStructTy validPersisted =
      .error (.schema .resourceTypeNotPersistable) ∧
    decodePersisted [] emptyResTableWrapStructTy (literalWireMetadataV2Bytes ++ repeatBytes 16 0x00#8) =
      .error (.schema .resourceTypeNotPersistable) ∧
    -- Non-top-level types rejected with `.typeMismatch`
    decodePersisted [] (.prim .uint32) validPersisted = .error (.schema .typeMismatch) ∧
    decodePersisted [] optUnionTy (literalWireMetadataV2Bytes ++ repeatBytes 16 0x00#8) =
      .error (.schema .typeMismatch) ∧
    -- Exhaustive negative tests for all `WireMetadata` header errors
    decodePersisted [] valStructTy (literalWireMetadataV2Bytes.take 7) =
      .error (.schema (.wire .tooFewBytes)) ∧
    decodePersisted [] valStructTy badDisambig =
      .error (.schema (.wire .invalidDisambiguator)) ∧
    decodePersisted [] valStructTy badMagic =
      .error (.schema (.wire .invalidMagicNumber)) ∧
    decodePersisted [] valStructTy missingV2Bit =
      .error (.schema (.wire .unsupportedWireFormat)) ∧
    decodePersisted [] valStructTy nonZeroRes0 =
      .error (.schema (.wire .nonZeroReservedBytes)) ∧
    decodePersisted [] valStructTy nonZeroRes1 =
      .error (.schema (.wire .nonZeroReservedBytes)) ∧
    decodePersisted [] valStructTy nonZeroRes2 =
      .error (.schema (.wire .nonZeroReservedBytes)) ∧
    decodePersisted [] valStructTy nonZeroRes3 =
      .error (.schema (.wire .nonZeroReservedBytes)) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
   rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

set_option maxRecDepth 8192 in
theorem rfc0120_recursive_value_vs_resource_cycle_conformance :
    let recTblVal := FidlValue.table [(2, .known (.uint32 99#32))]
    let recTblPersisted := literalWireMetadataV2Bytes ++ bytesOf [
      2, 0, 0, 0, 0, 0, 0, 0,
      0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
      0, 0, 0, 0, 0, 0, 0, 0,
      99, 0, 0, 0, 0, 0, 1, 0
    ]
    recBoxTy.containsHandle recBoxEnv = false ∧
    decodeValueWithResource recBoxEnv recBoxTy false (mkRecBoxWire 32) [] = .ok (mkRecBoxVal 32) ∧
    recValTableTy.containsHandle recValTableEnv = false ∧
    decodePersistedValue recValTableEnv recValTableTy false recTblPersisted = .ok recTblVal ∧
    recResBoxTy.containsHandle recResBoxEnv = true ∧
    decodePersistedValue recResBoxEnv recResBoxTy false (literalWireMetadataV2Bytes ++ repeatBytes 16 0x00#8) =
      .error (.schema .resourceTypeNotPersistable) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

/-! ## RFC-0028 Handle Rights Validation, Rights Update & Zircon `Types` Coupling

RFC-0028 handle rights validation and post-decode rights updates coupled to
`Sdk.Vx.Tcb.Zircon.Types` (`ZxHandleInfo`, `ZxObjType`, `ZxRights`, `hasRights`). -/

theorem rfc0028_handle_rights_attenuation_conformance :
    let hEventDefault := mkH 0x100#32 ZX_OBJ_TYPE_EVENT ZX_DEFAULT_EVENT_RIGHTS
    let hEventBasic := mkH 0x100#32 ZX_OBJ_TYPE_EVENT ZX_RIGHTS_BASIC
    let hEventpair := mkH 0x200#32 ZX_OBJ_TYPE_EVENTPAIR ZX_DEFAULT_EVENT_RIGHTS
    let hWire := bytesOf [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]
    let basicEventTy := FidlType.handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHTS_BASIC, nullable := false }
    let defaultEventTy := FidlType.handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_DEFAULT_EVENT_RIGHTS, nullable := false }
    let plainHandleTy := FidlType.handle { objType := ZX_OBJ_TYPE_NONE, rights := ZX_RIGHT_SAME_RIGHTS, nullable := false }
    let zeroRightsEventTy := FidlType.handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHT_NONE, nullable := false }
    let hEventNone := mkH 0x100#32 ZX_OBJ_TYPE_EVENT ZX_RIGHT_NONE
    let typedSameRightsTy := FidlType.handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHT_SAME_RIGHTS, nullable := false }
    decodeValue [] basicEventTy hWire [hEventDefault] = .ok (.handle hEventBasic) ∧
    decodeValue [] defaultEventTy hWire [hEventDefault] = .ok (.handle hEventDefault) ∧
    decodeValue [] defaultEventTy hWire [hEventBasic] = .error (.schema .handleRightsMismatch) ∧
    decodeValue [] basicEventTy hWire [hEventpair] = .error (.schema .handleTypeMismatch) ∧
    decodeValue [] plainHandleTy hWire [hEventDefault] = .ok (.handle hEventDefault) ∧
    decodeValue [] plainHandleTy hWire [hEventpair] = .ok (.handle hEventpair) ∧
    decodeValue [] typedSameRightsTy hWire [hEventDefault] = .ok (.handle hEventDefault) ∧
    decodeValue [] typedSameRightsTy hWire [hEventpair] = .error (.schema .handleTypeMismatch) ∧
    decodeValue [] zeroRightsEventTy hWire [hEventDefault] = .ok (.handle hEventNone) ∧
    updateHandleRights { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHT_NONE, nullable := false } hEventDefault = hEventNone ∧
    (FidlType.struct 4 [] false ≠ FidlType.struct 4 [] true) ∧
    (FidlType.table [] false ≠ FidlType.table [] true) ∧
    (FidlType.union [] true false false ≠ FidlType.union [] true false true) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
   (by intro h; cases h), (by intro h; cases h), (by intro h; cases h)⟩

/-! ## Unified `FidlValue.null` & 64-Bit Union Wire Ordinals -/

theorem unified_null_and_u64_union_ordinal_decode_conformance :
    let reqStrTy := FidlType.string none false
    let optStrTy := FidlType.string none true
    let nullStrWire := encodeU64LE 0#64 ++ encodeU64LE presenceAbsent
    let highOrd : BitVec 64 := 0x8000000000000001#64
    let highUnionTy := FidlType.union [{ ordinal := highOrd, name := "hi", ty := .prim .uint32 }] false false false
    let highUnionWire := encodeU64LE highOrd ++ bytesOf [7, 0, 0, 0, 0, 0, 1, 0]
    decodeValue [] reqStrTy nullStrWire [] = .error (.schema (.wire .nonNullableWithNullValue)) ∧
    decodeValue [] optStrTy nullStrWire [] = .ok .null ∧
    decodeValue [] highUnionTy highUnionWire [] = .ok (.union highOrd (.uint32 7#32)) :=
  ⟨rfl, rfl, rfl⟩

/-! ## Fuel-Free FIDL JSON IR Lowering, Alignment & Range Refutation (`Ir.lean`)

Fuel-free `Ir.lean` lowering with exact FIDL v2 natural struct alignment, `isResource`
preservation, and fail-closed enum/bits range validation. -/

def sampleIrModeEnum : IrEnumDecl := {
  name := "test.ir/Mode"
  subtype := .uint32
  strict := true
  members := [("READ", 1), ("WRITE", 2)]
}

def sampleIrRightsBits : IrBitsDecl := {
  name := "test.ir/Rights"
  subtype := .uint32
  strict := true
  mask := 0x7
  members := [("R", 1), ("W", 2), ("X", 4)]
}

def sampleIrOpenReqStruct : IrStructDecl := {
  name := "test.ir/OpenReq"
  size := 32
  isResource := true
  members := [
    { name := "flags", ty := .identifier "test.ir/Rights" false, offset := 0 },
    { name := "mode", ty := .identifier "test.ir/Mode" false, offset := 4 },
    { name := "path", ty := .string (some 256) false, offset := 8 },
    {
      name := "object"
      ty := .handle { objType := ZX_OBJ_TYPE_CHANNEL, rights := ZX_DEFAULT_CHANNEL_RIGHTS, nullable := false }
      offset := 24
    }
  ]
}

def sampleIrOptionsTable : IrTableDecl := {
  name := "test.ir/Options"
  isResource := false
  members := [
    { ordinal := 1, name := "label", ty := .string (some 64) false },
    { ordinal := 3, name := "count", ty := .prim .uint32 }
  ]
}

def sampleIrReplyUnion : IrUnionDecl := {
  name := "test.ir/Reply"
  strict := false
  isResource := false
  members := [
    { ordinal := 1#64, name := "ok", ty := .prim .uint32 },
    { ordinal := 2#64, name := "err", ty := .prim .int32 }
  ]
}

def sampleIrOpenMethod : IrMethodDecl := {
  name := "Open"
  ordinal := 0x1122334455667788#64
  strict := true
  hasRequest := true
  hasResponse := false
  requestPayload := some (.identifier "test.ir/OpenReq" false)
  responsePayload := none
}

def sampleIrPingMethod : IrMethodDecl := {
  name := "Ping"
  ordinal := 0x9988776655443322#64
  strict := false
  hasRequest := true
  hasResponse := true
  requestPayload := some (.identifier "test.ir/Options" false)
  responsePayload := some (.identifier "test.ir/Reply" false)
}

def sampleIrProtocol : IrProtocolDecl := {
  name := "test.ir/Service"
  openness := .open
  methods := [sampleIrOpenMethod, sampleIrPingMethod]
}

def sampleIrLib : IrLibraryDecl := {
  name := "test.ir"
  protocols := [sampleIrProtocol]
  structs := [sampleIrOpenReqStruct]
  tables := [sampleIrOptionsTable]
  unions := [sampleIrReplyUnion]
  enums := [sampleIrModeEnum]
  bits := [sampleIrRightsBits]
}

def sampleOpenReqSchema : FidlType :=
  .struct 32 [
    { name := "flags", ty := .strictBits .uint32 0x7, offset := 0 },
    { name := "mode", ty := .strictEnum .uint32 [1, 2], offset := 4 },
    { name := "path", ty := .string (some 256) false, offset := 8 },
    {
      name := "object"
      ty := .handle { objType := ZX_OBJ_TYPE_CHANNEL, rights := ZX_DEFAULT_CHANNEL_RIGHTS, nullable := false }
      offset := 24
    }
  ] true

def sampleOptionsSchema : FidlType :=
  .table [
    { ordinal := 1, name := "label", ty := .string (some 64) false },
    { ordinal := 3, name := "count", ty := .prim .uint32 }
  ] false

def sampleReplySchema : FidlType :=
  .union [
    { ordinal := 1#64, name := "ok", ty := .prim .uint32 },
    { ordinal := 2#64, name := "err", ty := .prim .int32 }
  ] true false false

def sampleOpenMethodSchema : FidlMethod := {
  name := "Open"
  ordinal := 0x1122334455667788#64
  strict := true
  kind := .oneWay (some sampleOpenReqSchema)
}

def samplePingMethodSchema : FidlMethod := {
  name := "Ping"
  ordinal := 0x9988776655443322#64
  strict := false
  kind := .twoWay (some sampleOptionsSchema) (some sampleReplySchema)
}

def sampleServiceProtoSchema : FidlProtocol := {
  name := "test.ir/Service"
  openness := .open
  methods := [sampleOpenMethodSchema, samplePingMethodSchema]
}

theorem fidlIr_lowering_and_conformance :
    FidlNamedTypeMatchesIr sampleIrLib "test.ir/OpenReq" sampleOpenReqSchema ∧
    FidlNamedTypeMatchesIr sampleIrLib "test.ir/Options" sampleOptionsSchema ∧
    FidlNamedTypeMatchesIr sampleIrLib "test.ir/Reply" sampleReplySchema ∧
    FidlMethodMatchesIr sampleIrLib sampleIrOpenMethod sampleOpenMethodSchema ∧
    FidlMethodMatchesIr sampleIrLib sampleIrPingMethod samplePingMethodSchema ∧
    FidlProtocolMatchesIr sampleIrLib sampleIrProtocol sampleServiceProtoSchema ∧
    FidlLibraryMatchesIr sampleIrLib [sampleServiceProtoSchema]
      [("test.ir/OpenReq", sampleOpenReqSchema),
       ("test.ir/Options", sampleOptionsSchema),
       ("test.ir/Reply", sampleReplySchema)] [] :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, ⟨rfl, rfl, rfl⟩⟩

def sampleRecIrLib : IrLibraryDecl := {
  name := "test.rec"
  structs := [
    {
      name := "test.rec/RecursiveUnionStruct"
      size := 16
      isResource := false
      members := [{ name := "u", ty := .identifier "test.rec/RecursiveUnion" false, offset := 0 }]
    },
    {
      name := "test.rec/RecursiveTableHolder"
      size := 16
      isResource := false
      members := [{ name := "t", ty := .identifier "test.rec/RecursiveTable" false, offset := 0 }]
    }
  ]
  tables := [
    {
      name := "test.rec/Dict"
      isResource := false
      members := [{ ordinal := 1, name := "nested", ty := .vector (.identifier "test.rec/Dict" false) none false }]
    },
    {
      name := "test.rec/RecursiveTable"
      isResource := false
      members := [{ ordinal := 1, name := "h", ty := .identifier "test.rec/RecursiveTableHolder" false }]
    }
  ]
  unions := [
    {
      name := "test.rec/RecursiveUnion"
      strict := true
      isResource := false
      members := [{ ordinal := 1#64, name := "s", ty := .identifier "test.rec/RecursiveUnionStruct" false }]
    }
  ]
}

def sampleRecDictSchema : FidlType :=
  .table [{ ordinal := 1, name := "nested", ty := .vector (.ref "test.rec/Dict" 16 8) none false }] false

def sampleRecUnionSchema : FidlType :=
  .union [{
    ordinal := 1#64
    name := "s"
    ty := .struct 16 [{ name := "u", ty := .ref "test.rec/RecursiveUnion" 16 8, offset := 0 }] false
  }] false false false

def sampleRecUnionStructSchema : FidlType :=
  .struct 16 [{
    name := "u"
    ty := .union [{
      ordinal := 1#64
      name := "s"
      ty := .ref "test.rec/RecursiveUnionStruct" 16 8
    }] false false false
    offset := 0
  }] false

def sampleRecTableSchema : FidlType :=
  .table [{
    ordinal := 1
    name := "h"
    ty := .struct 16 [{ name := "t", ty := .ref "test.rec/RecursiveTable" 16 8, offset := 0 }] false
  }] false

def sampleRecTableHolderSchema : FidlType :=
  .struct 16 [{
    name := "t"
    ty := .table [{
      ordinal := 1
      name := "h"
      ty := .ref "test.rec/RecursiveTableHolder" 16 8
    }] false
    offset := 0
  }] false

theorem fidlIr_recursive_typeEnv_conformance_and_refutation :
    FidlLibraryMatchesIr sampleRecIrLib []
      [("test.rec/RecursiveUnionStruct", sampleRecUnionStructSchema),
       ("test.rec/RecursiveTableHolder", sampleRecTableHolderSchema),
       ("test.rec/Dict", sampleRecDictSchema),
       ("test.rec/RecursiveTable", sampleRecTableSchema),
       ("test.rec/RecursiveUnion", sampleRecUnionSchema)]
      [("test.rec/RecursiveUnionStruct", sampleRecUnionStructSchema),
       ("test.rec/RecursiveTableHolder", sampleRecTableHolderSchema),
       ("test.rec/Dict", sampleRecDictSchema),
       ("test.rec/RecursiveTable", sampleRecTableSchema),
       ("test.rec/RecursiveUnion", sampleRecUnionSchema)] ∧
    (¬ FidlLibraryMatchesIr sampleRecIrLib []
      [("test.rec/RecursiveUnionStruct", sampleRecUnionStructSchema),
       ("test.rec/RecursiveTableHolder", sampleRecTableHolderSchema),
       ("test.rec/Dict", sampleRecDictSchema),
       ("test.rec/RecursiveTable", sampleRecTableSchema),
       ("test.rec/RecursiveUnion", sampleRecUnionSchema)] []) ∧
    (¬ FidlLibraryMatchesIr sampleRecIrLib []
      [("test.rec/RecursiveUnionStruct", sampleRecUnionStructSchema),
       ("test.rec/RecursiveTableHolder", sampleRecTableHolderSchema),
       ("test.rec/Dict", sampleRecDictSchema),
       ("test.rec/RecursiveTable", sampleRecTableSchema),
       ("test.rec/RecursiveUnion", sampleRecUnionSchema)]
      [("test.rec/Dict", .table [] false)]) := by
  refine ⟨⟨rfl, rfl, rfl⟩, ?_, ?_⟩
  · intro ⟨_, _, hEnv⟩
    have hLen : Option.map List.length (lowerIrTypeEnv sampleRecIrLib []
      [("test.rec/RecursiveUnionStruct", sampleRecUnionStructSchema),
       ("test.rec/RecursiveTableHolder", sampleRecTableHolderSchema),
       ("test.rec/Dict", sampleRecDictSchema),
       ("test.rec/RecursiveTable", sampleRecTableSchema),
       ("test.rec/RecursiveUnion", sampleRecUnionSchema)]) = some 0 := congrArg (Option.map List.length) hEnv
    cases hLen
  · intro ⟨_, _, hEnv⟩
    have hLen : Option.map List.length (lowerIrTypeEnv sampleRecIrLib []
      [("test.rec/RecursiveUnionStruct", sampleRecUnionStructSchema),
       ("test.rec/RecursiveTableHolder", sampleRecTableHolderSchema),
       ("test.rec/Dict", sampleRecDictSchema),
       ("test.rec/RecursiveTable", sampleRecTableSchema),
       ("test.rec/RecursiveUnion", sampleRecUnionSchema)]) = some 1 := congrArg (Option.map List.length) hEnv
    cases hLen

theorem fidlIr_refutes_misaligned_structs_outOfRange_enums_and_bad_ordinals :
    -- Flipping struct `isResource` (`false` instead of `true`) fails `FidlTypeMatchesIr`.
    (¬ FidlTypeMatchesIr sampleIrLib (.identifier "test.ir/OpenReq" false)
      (.struct 32 [
        { name := "flags", ty := .strictBits .uint32 0x7, offset := 0 },
        { name := "mode", ty := .strictEnum .uint32 [1, 2], offset := 4 },
        { name := "path", ty := .string (some 256) false, offset := 8 },
        { name := "object", ty := .handle { objType := ZX_OBJ_TYPE_CHANNEL, rights := ZX_DEFAULT_CHANNEL_RIGHTS, nullable := false }, offset := 24 }
      ] false)) ∧
    -- Misaligned `uint32` at offset 1 in a 5-byte struct fails `lowerIrType` (`none`)!
    lowerIrType { sampleIrLib with
      structs := [{
        name := "test.ir/Misaligned5"
        size := 5
        isResource := false
        members := [
          { name := "a", ty := .prim .uint8, offset := 0 },
          { name := "b", ty := .prim .uint32, offset := 1 }
        ]
      }]
    } (.identifier "test.ir/Misaligned5" false) = none ∧
    -- Misaligned `uint32` at offset 1 in an 8-byte struct (`Padding3ByteMiddle` corrupted) fails!
    lowerIrType { sampleIrLib with
      structs := [{
        name := "test.ir/Misaligned8"
        size := 8
        isResource := false
        members := [
          { name := "a", ty := .prim .uint8, offset := 0 },
          { name := "b", ty := .prim .uint32, offset := 1 }
        ]
      }]
    } (.identifier "test.ir/Misaligned8" false) = none ∧
    -- Unaligned tail struct size (`uint32` + `uint8` with size 5 instead of 8) fails!
    lowerIrType { sampleIrLib with
      structs := [{
        name := "test.ir/BadTailAlign"
        size := 5
        isResource := false
        members := [
          { name := "a", ty := .prim .uint32, offset := 0 },
          { name := "b", ty := .prim .uint8, offset := 4 }
        ]
      }]
    } (.identifier "test.ir/BadTailAlign" false) = none ∧
    -- Properly aligned `uint8` @ 0 + `uint32` @ 4 in an 8-byte struct lowers cleanly!
    lowerIrType { sampleIrLib with
      structs := [{
        name := "test.ir/Aligned8"
        size := 8
        isResource := false
        members := [
          { name := "a", ty := .prim .uint8, offset := 0 },
          { name := "b", ty := .prim .uint32, offset := 4 }
        ]
      }]
    } (.identifier "test.ir/Aligned8" false) = some (.struct 8 [
      { name := "a", ty := .prim .uint8, offset := 0 },
      { name := "b", ty := .prim .uint32, offset := 4 }
    ] false) ∧
    -- Direct inline zero-OOL recursive struct (`struct S { s S }`) and array cycle fail `lowerIrType` (`none`)!
    lowerIrType { sampleIrLib with
      structs := [{
        name := "test.ir/InlineSelf"
        size := 8
        isResource := false
        members := [{ name := "s", ty := .identifier "test.ir/InlineSelf" false, offset := 0 }]
      }]
    } (.identifier "test.ir/InlineSelf" false) = none ∧
    lowerIrType { sampleIrLib with
      structs := [{
        name := "test.ir/InlineArraySelf"
        size := 16
        isResource := false
        members := [{ name := "arr", ty := .array (.identifier "test.ir/InlineArraySelf" false) 2, offset := 0 }]
      }]
    } (.identifier "test.ir/InlineArraySelf" false) = none ∧
    -- Out-of-range `uint32` enum member `4294967296` (`2^32`) fails closed (`none`) instead of wrapping to `0`!
    lowerIrType { sampleIrLib with
      enums := [{ name := "test.ir/OverflowEnum", subtype := .uint32, strict := true, members := [("BAR", 4294967296)] }]
    } (.identifier "test.ir/OverflowEnum" false) = none ∧
    -- Out-of-range `uint32` bits mask `4294967296` (`2^32`) and signed `bits : int16` fail closed (`none`)!
    lowerIrType { sampleIrLib with
      bits := [{ name := "test.ir/OverflowBits", subtype := .uint32, strict := true, mask := 4294967296, members := [("B", 1)] }]
    } (.identifier "test.ir/OverflowBits" false) = none ∧
    lowerIrType { sampleIrLib with
      bits := [{ name := "test.ir/SignedBits", subtype := .int16, strict := true, mask := 1, members := [("B", 1)] }]
    } (.identifier "test.ir/SignedBits" false) = none ∧
    -- Duplicate method ordinals, duplicate method names, and absent-direction payloads fail lowering (`none`).
    lowerIrProtocol sampleIrLib {
      sampleIrProtocol with
      methods := [sampleIrOpenMethod, { sampleIrPingMethod with ordinal := sampleIrOpenMethod.ordinal }]
    } = none ∧
    lowerIrProtocol sampleIrLib {
      sampleIrProtocol with
      methods := [sampleIrOpenMethod, { sampleIrPingMethod with name := sampleIrOpenMethod.name }]
    } = none ∧
    lowerIrMethod sampleIrLib {
      sampleIrOpenMethod with responsePayload := some (.prim .uint32)
    } = none ∧
    lowerIrMethod sampleIrLib {
      sampleIrOpenMethod with hasRequest := false, requestPayload := none
    } = none := by
  refine ⟨?_, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  intro h; change some sampleOpenReqSchema = _ at h; cases h

/-! ## `FuelError.outOfFuel` Separation, `cyclicInlineType`, and `Ir.lean` Structural Nesting

Zero-OOL inline `.ref` cycle rejection (`SchemaError.cyclicInlineType`), separation of
`FuelError.outOfFuel` from wire errors, and structural `Ir.lean` nesting. -/

def badInlineCycleTy : FidlType :=
  .struct 8 [{ name := "self_", ty := .ref "BadInline" 8 8, offset := 0 }] false

def badInlineCycleEnv : FidlTypeEnv := [("BadInline", badInlineCycleTy)]

set_option maxRecDepth 8192 in
theorem fuelError_separation_and_cyclicInlineType_conformance :
    boundedDecodeValue 0 recBoxEnv true (.ref "RecBox" 8 8) (mkRecBoxWire 0) [] = .error .outOfFuel ∧
    boundedDecodeValue 0 [] true valStructTy (bytesOf [0x2a, 0, 0, 0, 0, 0, 0, 0]) [] =
      .ok (.struct [.uint32 42#32]) ∧
    decodeValue badInlineCycleEnv (.ref "BadInline" 8 8) (repeatBytes 8 0x00#8) [] =
      .error (.schema .cyclicInlineType) ∧
    decodeValue [] (.ref "Missing" 8 8) (repeatBytes 8 0x00#8) [] =
      .error (.schema .unknownTypeRef) ∧
    decodeValue recBoxEnv recBoxTy (mkRecBoxWire 33) [] = .error (.schema .depthExceeded) :=
  ⟨rfl, rfl, rfl, rfl, rfl⟩

theorem transactional_value_payload_handle_decode_conformance :
    let h0 := mkH 0x55#32 ZX_OBJ_TYPE_CHANNEL ZX_DEFAULT_CHANNEL_RIGHTS
    let unkInlineWithHandleWire :=
      encodeHeader { txid := 9#32, dynamicFlags := dynamicFlagsFlexible, ordinal := samplePingMethodSchema.ordinal } ++
      bytesOf [99, 0, 0, 0, 0, 0, 0, 0, 0x2a, 0, 0, 0, 1, 0, 1, 0]
    decodeTransactionalMsg [] samplePingMethodSchema .response unkInlineWithHandleWire [h0] =
      .ok { txid := 9#32, ordinal := samplePingMethodSchema.ordinal,
            payload := some (.unionUnknown 99#64 (.inline 0x2a#32 [])) } :=
  rfl

private def mkNestedIrVectors : Nat → IrType
  | 0 => .prim .uint8
  | n + 1 => .vector (mkNestedIrVectors n) none false

private def mkNestedFidlVectors : Nat → FidlType
  | 0 => .prim .uint8
  | n + 1 => .vector (mkNestedFidlVectors n) none false

set_option maxRecDepth 8192 in
theorem fidlIr_frameworkErr_transport_emptyStruct_and_fuelFree_conformance :
    let fwSchema := FidlType.strictEnum .int32 [frameworkErrUnknownMethod.toNat]
    let manyDictRefs : List (String × FidlType) :=
      List.replicate 200 ("test.rec/Dict", sampleRecDictSchema)
    let driverProto : IrProtocolDecl :=
      { sampleIrProtocol with name := "test.ir/DriverSvc", protocolTransport := "Driver" }
    let libWithDriver : IrLibraryDecl :=
      { sampleIrLib with protocols := [sampleIrProtocol, driverProto] }
    lowerIrType sampleIrLib (.internal "framework_error") = some fwSchema ∧
    decodeValue [] fwSchema (bytesOf [0xfe, 0xff, 0xff, 0xff, 0, 0, 0, 0]) [] =
      .ok (.int32 frameworkErrUnknownMethod) ∧
    decodeValue [] fwSchema (bytesOf [0, 0, 0, 0, 0, 0, 0, 0]) [] =
      .error (.schema .invalidStrictEnum) ∧
    decodeValue [] fwSchema (bytesOf [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]) [] =
      .error (.schema .invalidStrictEnum) ∧
    lowerIrType { sampleIrLib with structs := [{ name := "test.ir/EmptyOk", size := 1, isResource := false, members := [] }] }
      (.identifier "test.ir/EmptyOk" false) = some (.struct 1 [] false) ∧
    lowerIrType { sampleIrLib with structs := [{ name := "test.ir/Empty0", size := 0, isResource := false, members := [] }] }
      (.identifier "test.ir/Empty0" false) = none ∧
    lowerIrType { sampleIrLib with structs := [{ name := "test.ir/Empty8", size := 8, isResource := false, members := [] }] }
      (.identifier "test.ir/Empty8" false) = none ∧
    lowerIrType sampleIrLib (.array (.prim .uint8) 0) = none ∧
    lowerIrType sampleIrLib (.endpoint "client" "test.ir/Service" false "Channel") =
      some (.handle (channelHandleSpec false)) ∧
    lowerIrType sampleIrLib (.endpoint "client" "test.ir/Service" false "Driver") = none ∧
    lowerIrType libWithDriver (.endpoint "client" "test.ir/DriverSvc" false "Channel") = none ∧
    lowerIrType libWithDriver (.identifier "test.ir/DriverSvc" false) = none ∧
    lowerIrProtocol libWithDriver driverProto = none ∧
    lowerIrType sampleIrLib (mkNestedIrVectors 100) = some (mkNestedFidlVectors 100) ∧
    lowerIrTypeEnv sampleRecIrLib [] manyDictRefs =
      some [("test.rec/Dict", sampleRecDictSchema)] :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-! ## Universal Fuel-Sufficiency Proofs (`refUnfoldFuel` Never Returns `.outOfFuel`)

Universal kernel-checked proofs that `refUnfoldFuel env` never returns
`FuelError.outOfFuel` for any valid call. -/

private theorem liftSchemaExcept_ne_outOfFuel {α : Type} (r : Except SchemaError α) :
    liftSchemaExcept r ≠ .error .outOfFuel := by
  cases r <;> intro h <;> cases h

private def countUnvisited (env : FidlTypeEnv) (vis : List String) : Nat :=
  (env.filter (fun p => !vis.contains p.1)).length

private theorem filter_length_mono {α : Type} (p q : α → Bool)
    (hImp : ∀ x, p x = true → q x = true) :
    ∀ (l : List α), (l.filter p).length ≤ (l.filter q).length
  | [] => Nat.le_refl _
  | x :: xs => by
    simp only [List.filter]
    cases hp : p x
    · cases hq : q x
      · exact filter_length_mono p q hImp xs
      · exact Nat.le_trans (filter_length_mono p q hImp xs) (Nat.le_succ _)
    · rw [hImp x hp]
      exact Nat.succ_le_succ (filter_length_mono p q hImp xs)

private theorem countUnvisited_nil (env : FidlTypeEnv) :
    countUnvisited env [] = env.length := by
  unfold countUnvisited
  induction env with
  | nil => rfl
  | cons hd tl ih =>
    change (List.filter (fun p => !List.contains [] p.1) (hd :: tl)).length = tl.length + 1
    have hHead : (!List.contains ([] : List String) hd.1) = true := rfl
    simp only [List.filter, hHead]
    exact congrArg Nat.succ ih

private theorem contains_cons_of_contains (name : String) (vis : List String) (x : String)
    (h : vis.contains x = true) : (name :: vis).contains x = true := by
  change (match x == name with | true => true | false => vis.contains x) = true
  cases x == name
  · exact h
  · rfl

private theorem contains_cons_self (name : String) (vis : List String) :
    (name :: vis).contains name = true := by
  change (match name == name with | true => true | false => vis.contains name) = true
  have hSelf : (name == name) = true := beq_self_eq_true name
  rw [hSelf]

private theorem contains_cons_ne (name : String) (vis : List String) (k : String)
    (hNe : k ≠ name) : (name :: vis).contains k = vis.contains k := by
  change (match k == name with | true => true | false => vis.contains k) = vis.contains k
  have hBeq : (k == name) = false := beq_false_of_ne hNe
  rw [hBeq]

private theorem countUnvisited_mono_cons (env : FidlTypeEnv) (name : String) (vis : List String) :
    countUnvisited env (name :: vis) ≤ countUnvisited env vis := by
  apply filter_length_mono
  intro p hp
  cases hVis : vis.contains p.1
  · rfl
  · rw [contains_cons_of_contains name vis p.1 hVis] at hp
    cases hp

private theorem countUnvisited_cons_lt :
    ∀ (env : FidlTypeEnv) {vis : List String} {name : String} {t : FidlType},
      vis.contains name = false →
      lookupTypeEnv env name = some t →
      countUnvisited env (name :: vis) + 1 ≤ countUnvisited env vis
  | [], _, _, _, _, hLook => by cases hLook
  | (k, ty) :: rest, vis, name, t, hNotIn, hLook => by
    unfold lookupTypeEnv at hLook
    by_cases hEq : k = name
    · subst hEq
      unfold countUnvisited
      simp only [List.filter, hNotIn, contains_cons_self, Bool.not_false, Bool.not_true, List.length]
      exact Nat.succ_le_succ (countUnvisited_mono_cons rest k vis)
    · have hBeq : (k == name) = false := beq_false_of_ne hEq
      simp only [hBeq, Bool.false_eq_true, ↓reduceIte] at hLook
      have ih := countUnvisited_cons_lt rest hNotIn hLook
      unfold countUnvisited at ih ⊢
      simp only [List.filter, contains_cons_ne name vis k hEq]
      cases (!vis.contains k) <;> simp only [List.length] <;> omega

private theorem ok_ne_outOfFuel {α : Type} (a : α) :
    (Except.ok a : Except EvalError α) ≠ .error .outOfFuel := by
  intro h; cases h

private theorem schemaErr_ne_outOfFuel {α : Type} (e : SchemaError) :
    (Except.error (.schema e) : Except EvalError α) ≠ .error .outOfFuel := by
  intro h; cases h

private theorem ite_ne_outOfFuel {α : Type} {c : Prop} [Decidable c]
    {a b : Except EvalError α}
    (ha : a ≠ .error .outOfFuel) (hb : b ≠ .error .outOfFuel) :
    (if c then a else b) ≠ .error .outOfFuel := by
  by_cases hc : c <;> simp only [hc, ↓reduceIte]
  · exact ha
  · exact hb

private theorem decodeSeqElems_ne_outOfFuel (dec : InlineDecoder) (elemTy : FidlType)
    (elemSize : Nat)
    (hDec : ∀ ib ool hs, dec elemTy ib ool hs ≠ .error .outOfFuel) :
    ∀ (n : Nat) (ib ool : List Byte) (hs : List FidlHandle),
      decodeSeqElems dec elemTy elemSize n ib ool hs ≠ .error .outOfFuel
  | 0, _, _, _ => ok_ne_outOfFuel _
  | n + 1, ib, ool, hs => by
    unfold decodeSeqElems
    dsimp only
    cases h1 : dec elemTy (ib.take elemSize) ool hs with
    | error e =>
      cases e with
      | schema e' => exact schemaErr_ne_outOfFuel e'
      | outOfFuel => exact False.elim (hDec _ _ _ h1)
    | ok triple =>
      rcases triple with ⟨v, ool1, hs1⟩
      dsimp only
      cases h2 : decodeSeqElems dec elemTy elemSize n (ib.drop elemSize) ool1 hs1 with
      | error e =>
        cases e with
        | schema e' => exact schemaErr_ne_outOfFuel e'
        | outOfFuel => exact False.elim (decodeSeqElems_ne_outOfFuel dec elemTy elemSize hDec n _ _ _ h2)
      | ok triple2 =>
        rcases triple2 with ⟨vs, ool2, hs2⟩
        exact ok_ne_outOfFuel _

private theorem decodeEnvelopeWith_ne_outOfFuel (dec : InlineDecoder) (ty : FidlType)
    (hDec : ∀ ib ool hs, dec ty ib ool hs ≠ .error .outOfFuel)
    (envBytes ool : List Byte) (hs : List FidlHandle) :
    decodeEnvelopeWith dec ty envBytes ool hs ≠ .error .outOfFuel := by
  unfold decodeEnvelopeWith
  refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
  cases decodeU32LE (envBytes.take 4) with
  | none => exact schemaErr_ne_outOfFuel _
  | some first4 =>
    cases decodeU16LE ((envBytes.drop 4).take 2) with
    | none => exact schemaErr_ne_outOfFuel _
    | some numHandlesBv =>
      cases decodeU16LE ((envBytes.drop 6).take 2) with
      | none => exact schemaErr_ne_outOfFuel _
      | some flags =>
        dsimp only
        refine ite_ne_outOfFuel ?inlBranch (ite_ne_outOfFuel ?oolBranch (schemaErr_ne_outOfFuel _))
        · refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          cases hCall : dec ty ((envBytes.take 4).take ty.inlineSize) [] (hs.take numHandlesBv.toNat) with
          | error e =>
            cases e with
            | schema e' => exact schemaErr_ne_outOfFuel e'
            | outOfFuel => exact False.elim (hDec _ _ _ hCall)
          | ok res =>
            rcases res with ⟨val, remOol, remHs⟩
            dsimp only
            exact ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
              (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _))
        · refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          cases hCall : dec ty ((ool.take first4.toNat).take ty.inlineSize)
              ((ool.take first4.toNat).drop (align8 ty.inlineSize))
              (hs.take numHandlesBv.toNat) with
          | error e =>
            cases e with
            | schema e' => exact schemaErr_ne_outOfFuel e'
            | outOfFuel => exact False.elim (hDec _ _ _ hCall)
          | ok res =>
            rcases res with ⟨val, remOol, remHs⟩
            dsimp only
            exact ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
              (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _))

private theorem decodeTableSlotsWith_ne_outOfFuel
    (decKnown : Nat → Option (List Byte → List Byte → List FidlHandle →
      Except EvalError (FidlValue × List Byte × List FidlHandle)))
    (keepUnknownHandles : Bool) (slotDepth : Nat)
    (hKnown : slotDepth < maxOolDepth → ∀ ord fn, decKnown ord = some fn →
      ∀ eb ool hs, fn eb ool hs ≠ .error .outOfFuel) :
    ∀ (remCount curOrd : Nat) (envBytes ool : List Byte) (hs : List FidlHandle),
      decodeTableSlotsWith decKnown keepUnknownHandles slotDepth curOrd remCount envBytes ool hs ≠
        .error .outOfFuel
  | 0, _, _, _, _ => ok_ne_outOfFuel _
  | remCount' + 1, curOrd, envBytes, ool, hs => by
    unfold decodeTableSlotsWith
    dsimp only
    refine ite_ne_outOfFuel
      (decodeTableSlotsWith_ne_outOfFuel decKnown keepUnknownHandles slotDepth hKnown remCount' (curOrd + 1) _ _ _) ?_
    by_cases hGe : slotDepth ≥ maxOolDepth
    · simp only [hGe, ↓reduceIte]; exact schemaErr_ne_outOfFuel _
    · simp only [hGe, ↓reduceIte]
      have hLt : slotDepth < maxOolDepth := Nat.lt_of_not_le hGe
      cases hSlot : decKnown curOrd with
      | some decSlot =>
        dsimp only
        cases h1 : decSlot (envBytes.take 8) ool hs with
        | error e =>
          cases e with
          | schema e' => exact schemaErr_ne_outOfFuel e'
          | outOfFuel => exact False.elim (hKnown hLt curOrd decSlot hSlot _ _ _ h1)
        | ok res =>
          rcases res with ⟨val, ool1, hs1⟩
          dsimp only
          cases h2 : decodeTableSlotsWith decKnown keepUnknownHandles slotDepth (curOrd + 1) remCount' (envBytes.drop 8) ool1 hs1 with
          | error e =>
            cases e with
            | schema e' => exact schemaErr_ne_outOfFuel e'
            | outOfFuel =>
              exact False.elim (decodeTableSlotsWith_ne_outOfFuel decKnown keepUnknownHandles slotDepth hKnown remCount' (curOrd + 1) _ _ _ h2)
          | ok res2 =>
            rcases res2 with ⟨restEntries, ool2, hs2⟩
            exact ok_ne_outOfFuel _
      | none =>
        dsimp only
        cases decodeUnknownEnvelope (envBytes.take 8) ool hs with
        | error e' => exact schemaErr_ne_outOfFuel e'
        | ok res =>
          rcases res with ⟨unk, ool1, hs1⟩
          dsimp only
          cases h2 : decodeTableSlotsWith decKnown keepUnknownHandles slotDepth (curOrd + 1) remCount' (envBytes.drop 8) ool1 hs1 with
          | error e =>
            cases e with
            | schema e' => exact schemaErr_ne_outOfFuel e'
            | outOfFuel =>
              exact False.elim (decodeTableSlotsWith_ne_outOfFuel decKnown keepUnknownHandles slotDepth hKnown remCount' (curOrd + 1) _ _ _ h2)
          | ok res2 =>
            rcases res2 with ⟨restEntries, ool2, hs2⟩
            exact ok_ne_outOfFuel _

private theorem decodeInlineStep_ne_outOfFuel
    (onRef : Bool → Nat → List String → String → Nat → List Byte → List Byte → List FidlHandle →
      Except EvalError (FidlValue × List Byte × List FidlHandle))
    (P : Nat → List String → Prop)
    (hOol1 : ∀ d vis, d < maxOolDepth → P d vis → P (d + 1) [])
    (hOol2 : ∀ d vis, d + 1 < maxOolDepth → P d vis → P (d + 2) [])
    (hRef : ∀ allow d vis nm sz ib ool hs, P d vis →
      onRef allow d vis nm sz ib ool hs ≠ .error .outOfFuel) :
    ∀ (ty : FidlType) (allow : Bool) (d : Nat) (vis : List String)
      (ib ool : List Byte) (hs : List FidlHandle),
      P d vis → decodeInlineStep onRef ty allow d vis ib ool hs ≠ .error .outOfFuel := by
  intro ty
  refine FidlType.rec
    (motive_1 := fun ty => ∀ allow d vis ib ool hs, P d vis →
      decodeInlineStep onRef ty allow d vis ib ool hs ≠ .error .outOfFuel)
    (motive_2 := fun f => ∀ allow d vis ib ool hs, P d vis →
      decodeInlineStep onRef f.ty allow d vis ib ool hs ≠ .error .outOfFuel)
    (motive_3 := fun tf => ∀ allow innerD ib ool hs, P innerD [] →
      decodeEnvelopeWith (fun _ => decodeInlineStep onRef tf.ty allow innerD []) tf.ty ib ool hs ≠ .error .outOfFuel)
    (motive_4 := fun uv => ∀ allow innerD ib ool hs, P innerD [] →
      decodeEnvelopeWith (fun _ => decodeInlineStep onRef uv.ty allow innerD []) uv.ty ib ool hs ≠ .error .outOfFuel)
    (motive_5 := fun fs => ∀ sz pos allow d vis ib ool hs, P d vis →
      decodeInlineStep.goStruct onRef sz pos fs allow d vis ib ool hs ≠ .error .outOfFuel)
    (motive_6 := fun tfs => ∀ allow innerD ord fn, P innerD [] →
      decodeInlineStep.goTableField onRef tfs allow innerD ord = some fn →
      ∀ eb ool hs, fn eb ool hs ≠ .error .outOfFuel)
    (motive_7 := fun uvs => ∀ allow innerD ord fn, P innerD [] →
      decodeInlineStep.goUnionVariant onRef uvs allow innerD ord = some fn →
      ∀ eb ool hs, fn eb ool hs ≠ .error .outOfFuel)
    ?prim ?string ?vector ?array ?struct ?table ?union ?handle ?strictEnum ?strictBits ?box ?ref
    ?mkField ?mkTableField ?mkUnionVariant
    ?nilFields ?consFields ?nilTableFields ?consTableFields ?nilVariants ?consVariants
    ty
  · intro p allow d vis ib ool hs _
    unfold decodeInlineStep
    exact liftSchemaExcept_ne_outOfFuel _
  · intro maxLen nullable allow d vis ib ool hs _
    unfold decodeInlineStep
    cases decodeU64LE (ib.take 8) with
    | none => exact schemaErr_ne_outOfFuel _
    | some count =>
      cases decodeU64LE ((ib.drop 8).take 8) with
      | none => exact schemaErr_ne_outOfFuel _
      | some presence =>
        refine ite_ne_outOfFuel
          (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
            (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _)))
          (ite_ne_outOfFuel ?_ (schemaErr_ne_outOfFuel _))
        dsimp only
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (ok_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        exact ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
          (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _))
  · intro elemTy maxLen nullable ih allow d vis ib ool hs hP
    unfold decodeInlineStep
    cases decodeU64LE (ib.take 8) with
    | none => exact schemaErr_ne_outOfFuel _
    | some count =>
      cases decodeU64LE ((ib.drop 8).take 8) with
      | none => exact schemaErr_ne_outOfFuel _
      | some presence =>
        refine ite_ne_outOfFuel
          (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
            (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _)))
          (ite_ne_outOfFuel ?_ (schemaErr_ne_outOfFuel _))
        dsimp only
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (ok_ne_outOfFuel _) ?_
        by_cases hGe : d ≥ maxOolDepth
        · simp only [hGe, ↓reduceIte]; exact schemaErr_ne_outOfFuel _
        · simp only [hGe, ↓reduceIte]
          have hLt : d < maxOolDepth := Nat.lt_of_not_le hGe
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          have hSeq := decodeSeqElems_ne_outOfFuel
            (fun _ => decodeInlineStep onRef elemTy allow (d + 1) []) elemTy elemTy.inlineSize
            (fun ib' ool' hs' => ih allow (d + 1) [] ib' ool' hs' (hOol1 d vis hLt hP))
            count.toNat
          cases hCall : decodeSeqElems (fun _ => decodeInlineStep onRef elemTy allow (d + 1) [])
              elemTy elemTy.inlineSize count.toNat
              (ool.take (count.toNat * elemTy.inlineSize))
              (ool.drop (align8 (count.toNat * elemTy.inlineSize))) hs with
          | error e =>
            cases e with
            | schema e' => exact schemaErr_ne_outOfFuel e'
            | outOfFuel => exact False.elim (hSeq _ _ _ hCall)
          | ok res =>
            rcases res with ⟨elems, finalOol, finalHs⟩
            exact ok_ne_outOfFuel _
  · intro elemTy count ih allow d vis ib ool hs hP
    unfold decodeInlineStep
    have hSeq := decodeSeqElems_ne_outOfFuel
      (fun _ => decodeInlineStep onRef elemTy allow d vis) elemTy elemTy.inlineSize
      (fun ib' ool' hs' => ih allow d vis ib' ool' hs' hP)
      count ib ool hs
    cases hCall : decodeSeqElems (fun _ => decodeInlineStep onRef elemTy allow d vis)
        elemTy elemTy.inlineSize count ib ool hs with
    | error e =>
      cases e with
      | schema e' => exact schemaErr_ne_outOfFuel e'
      | outOfFuel => exact False.elim (hSeq hCall)
    | ok res =>
      rcases res with ⟨elems, finalOol, finalHs⟩
      exact ok_ne_outOfFuel _
  · intro sz fs isRes ihFs allow d vis ib ool hs hP
    unfold decodeInlineStep
    refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
    dsimp only
    have hGo := ihFs sz 0 (allow && isRes) d vis ib ool hs hP
    cases hCall : decodeInlineStep.goStruct onRef sz 0 fs (allow && isRes) d vis ib ool hs with
    | error e =>
      cases e with
      | schema e' => exact schemaErr_ne_outOfFuel e'
      | outOfFuel => exact False.elim (hGo hCall)
    | ok res =>
      rcases res with ⟨vals, finalOol, finalHs⟩
      exact ok_ne_outOfFuel _
  · intro tfs isRes ihTfs allow d vis ib ool hs hP
    unfold decodeInlineStep
    refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
    dsimp only
    cases decodeU64LE (ib.take 8) with
    | none => exact schemaErr_ne_outOfFuel _
    | some maxOrdBv =>
      cases decodeU64LE ((ib.drop 8).take 8) with
      | none => exact schemaErr_ne_outOfFuel _
      | some presence =>
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (ok_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        have hSlots := decodeTableSlotsWith_ne_outOfFuel
          (decodeInlineStep.goTableField onRef tfs (allow && isRes) (d + 2))
          (allow && isRes) (d + 1)
          (fun hSlotLt ord fn hFn => ihTfs (allow && isRes) (d + 2) ord fn (hOol2 d vis hSlotLt hP) hFn)
          maxOrdBv.toNat 1
        cases hCall : decodeTableSlotsWith
            (decodeInlineStep.goTableField onRef tfs (allow && isRes) (d + 2))
            (allow && isRes) (d + 1) 1 maxOrdBv.toNat
            (ool.take (maxOrdBv.toNat * 8)) (ool.drop (maxOrdBv.toNat * 8)) hs with
        | error e =>
          cases e with
          | schema e' => exact schemaErr_ne_outOfFuel e'
          | outOfFuel => exact False.elim (hSlots _ _ _ hCall)
        | ok res =>
          rcases res with ⟨entries, finalOol, finalHs⟩
          exact ok_ne_outOfFuel _
  · intro uvs flex nl isRes ihUvs allow d vis ib ool hs hP
    unfold decodeInlineStep
    refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
    dsimp only
    cases decodeU64LE (ib.take 8) with
    | none => exact schemaErr_ne_outOfFuel _
    | some ordBv =>
      dsimp only
      refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
      refine ite_ne_outOfFuel
        (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
          (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _))) ?_
      refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
      by_cases hGe : d ≥ maxOolDepth
      · simp only [hGe, ↓reduceIte]; exact schemaErr_ne_outOfFuel _
      · simp only [hGe, ↓reduceIte]
        have hLt : d < maxOolDepth := Nat.lt_of_not_le hGe
        cases hVar : decodeInlineStep.goUnionVariant onRef uvs (allow && isRes) (d + 1) ordBv with
        | some decVar =>
          dsimp only
          cases hCall : decVar ((ib.drop 8).take 8) ool hs with
          | error e =>
            cases e with
            | schema e' => exact schemaErr_ne_outOfFuel e'
            | outOfFuel =>
              exact False.elim (ihUvs (allow && isRes) (d + 1) ordBv decVar (hOol1 d vis hLt hP) hVar _ _ _ hCall)
          | ok res =>
            rcases res with ⟨val, finalOol, finalHs⟩
            exact ok_ne_outOfFuel _
        | none =>
          dsimp only
          refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
          cases decodeUnknownEnvelope ((ib.drop 8).take 8) ool hs with
          | error e' => exact schemaErr_ne_outOfFuel e'
          | ok res =>
            rcases res with ⟨unk, finalOol, finalHs⟩
            exact ok_ne_outOfFuel _
  · intro spec allow d vis ib ool hs _
    unfold decodeInlineStep
    refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
    cases decodeU32LE ib with
    | none => exact schemaErr_ne_outOfFuel _
    | some indicator =>
      refine ite_ne_outOfFuel
        (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _)) ?_
      refine ite_ne_outOfFuel ?_ (schemaErr_ne_outOfFuel _)
      cases hs with
      | nil => exact schemaErr_ne_outOfFuel _
      | cons h0 rest =>
        dsimp only
        cases checkHandleSpec spec h0 with
        | error e' => exact schemaErr_ne_outOfFuel e'
        | ok u => cases u; exact ok_ne_outOfFuel _
  · intro p ms allow d vis ib ool hs _
    unfold decodeInlineStep
    cases decodePrim p ib ool hs with
    | error e' => exact schemaErr_ne_outOfFuel e'
    | ok res =>
      rcases res with ⟨v, finalOol, finalHs⟩
      exact ite_ne_outOfFuel (ok_ne_outOfFuel _) (schemaErr_ne_outOfFuel _)
  · intro p mask allow d vis ib ool hs _
    unfold decodeInlineStep
    cases decodePrim p ib ool hs with
    | error e' => exact schemaErr_ne_outOfFuel e'
    | ok res =>
      rcases res with ⟨v, finalOol, finalHs⟩
      exact ite_ne_outOfFuel (ok_ne_outOfFuel _) (schemaErr_ne_outOfFuel _)
  · intro inner ih allow d vis ib ool hs hP
    unfold decodeInlineStep
    cases decodeU64LE ib with
    | none => exact schemaErr_ne_outOfFuel _
    | some presence =>
      refine ite_ne_outOfFuel (ok_ne_outOfFuel _) ?_
      refine ite_ne_outOfFuel ?_ (schemaErr_ne_outOfFuel _)
      by_cases hGe : d ≥ maxOolDepth
      · simp only [hGe, ↓reduceIte]; exact schemaErr_ne_outOfFuel _
      · simp only [hGe, ↓reduceIte]
        have hLt : d < maxOolDepth := Nat.lt_of_not_le hGe
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        cases hCall : decodeInlineStep onRef inner allow (d + 1) []
            (ool.take inner.inlineSize) (ool.drop (align8 inner.inlineSize)) hs with
        | error e =>
          cases e with
          | schema e' => exact schemaErr_ne_outOfFuel e'
          | outOfFuel => exact False.elim (ih allow (d + 1) [] _ _ _ (hOol1 d vis hLt hP) hCall)
        | ok res =>
          rcases res with ⟨val, finalOol, finalHs⟩
          exact ok_ne_outOfFuel _
  · intro nm sz _align allow d vis ib ool hs hP
    unfold decodeInlineStep
    exact hRef allow d vis nm sz ib ool hs hP
  · intro nm fTy off ih allow d vis ib ool hs hP
    exact ih allow d vis ib ool hs hP
  · intro ord nm fTy ih allow innerD eb ool hs hP
    exact decodeEnvelopeWith_ne_outOfFuel _ fTy (fun ib' ool' hs' => ih allow innerD [] ib' ool' hs' hP) eb ool hs
  · intro ord nm vTy ih allow innerD eb ool hs hP
    exact decodeEnvelopeWith_ne_outOfFuel _ vTy (fun ib' ool' hs' => ih allow innerD [] ib' ool' hs' hP) eb ool hs
  · intro sz pos allow d vis ib ool hs _
    unfold decodeInlineStep.goStruct
    refine ite_ne_outOfFuel ?_ (schemaErr_ne_outOfFuel _)
    dsimp only
    exact ite_ne_outOfFuel (ok_ne_outOfFuel _) (schemaErr_ne_outOfFuel _)
  · intro f fs ihF ihFs sz pos allow d vis ib ool hs hP
    rcases f with ⟨nm, fTy, fOff⟩
    unfold decodeInlineStep.goStruct
    dsimp only
    refine ite_ne_outOfFuel ?_ (schemaErr_ne_outOfFuel _)
    refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
    cases h1 : decodeInlineStep onRef fTy allow d vis
        ((ib.drop (fOff - pos)).take fTy.inlineSize) ool hs with
    | error e =>
      cases e with
      | schema e' => exact schemaErr_ne_outOfFuel e'
      | outOfFuel => exact False.elim (ihF allow d vis _ ool hs hP h1)
    | ok res =>
      rcases res with ⟨v, ool1, hs1⟩
      dsimp only
      cases h2 : decodeInlineStep.goStruct onRef sz (fOff + fTy.inlineSize) fs allow d vis
          ((ib.drop (fOff - pos)).drop fTy.inlineSize) ool1 hs1 with
      | error e =>
        cases e with
        | schema e' => exact schemaErr_ne_outOfFuel e'
        | outOfFuel => exact False.elim (ihFs sz (fOff + fTy.inlineSize) allow d vis _ ool1 hs1 hP h2)
      | ok res2 =>
        rcases res2 with ⟨vs, ool2, hs2⟩
        exact ok_ne_outOfFuel _
  · intro allow innerD ord fn _ hFn
    cases hFn
  · intro tf tfs ihTf ihTfs allow innerD ord fn hP hFn
    rcases tf with ⟨fOrd, nm, fTy⟩
    unfold decodeInlineStep.goTableField at hFn
    split at hFn
    · injection hFn with hEq; subst hEq
      intro eb ool hs
      exact ihTf allow innerD eb ool hs hP
    · exact ihTfs allow innerD ord fn hP hFn
  · intro allow innerD ord fn _ hFn
    cases hFn
  · intro uv uvs ihUv ihUvs allow innerD ord fn hP hFn
    rcases uv with ⟨vOrd, nm, vTy⟩
    unfold decodeInlineStep.goUnionVariant at hFn
    split at hFn
    · injection hFn with hEq; subst hEq
      intro eb ool hs
      exact ihUv allow innerD eb ool hs hP
    · exact ihUvs allow innerD ord fn hP hFn

private def fuelInv (env : FidlTypeEnv) (fuel d : Nat) (vis : List String) : Prop :=
  d ≤ maxOolDepth ∧ (maxOolDepth - d) * env.length + countUnvisited env vis + 1 ≤ fuel

private theorem fuelInv_step_ool1 (env : FidlTypeEnv) (fuel d : Nat) (vis : List String)
    (hLt : d < maxOolDepth) (hP : fuelInv env fuel d vis) :
    fuelInv env fuel (d + 1) [] := by
  rcases hP with ⟨_, hFuel⟩
  refine ⟨Nat.succ_le_of_lt hLt, ?_⟩
  rw [countUnvisited_nil]
  have hSub : maxOolDepth - d = (maxOolDepth - (d + 1)) + 1 := by omega
  have hMul : (maxOolDepth - d) * env.length = (maxOolDepth - (d + 1)) * env.length + env.length := by
    rw [hSub, Nat.succ_mul]
  omega

private theorem fuelInv_step_ool2 (env : FidlTypeEnv) (fuel d : Nat) (vis : List String)
    (hLt : d + 1 < maxOolDepth) (hP : fuelInv env fuel d vis) :
    fuelInv env fuel (d + 2) [] := by
  rcases hP with ⟨_, hFuel⟩
  refine ⟨by omega, ?_⟩
  rw [countUnvisited_nil]
  have hLe : (maxOolDepth - (d + 2)) + 1 ≤ maxOolDepth - d := by omega
  have hMul : ((maxOolDepth - (d + 2)) + 1) * env.length ≤ (maxOolDepth - d) * env.length :=
    Nat.mul_le_mul_right env.length hLe
  rw [Nat.succ_mul] at hMul
  omega

private theorem decodeRefAtDepth_ne_outOfFuel (env : FidlTypeEnv) :
    ∀ (fuel : Nat) (allow : Bool) (d : Nat) (vis : List String) (nm : String) (sz : Nat)
      (ib ool : List Byte) (hs : List FidlHandle),
      fuelInv env fuel d vis →
      decodeRefAtDepth env fuel allow d vis nm sz ib ool hs ≠ .error .outOfFuel
  | 0, _, _, _, _, _, _, _, _, ⟨_, hFuel⟩ => by omega
  | fuel' + 1, allow, d, vis, nm, sz, ib, ool, hs, ⟨hdLe, hFuel⟩ => by
    unfold decodeRefAtDepth
    cases hContains : vis.contains nm
    · simp only [Bool.false_eq_true, ↓reduceIte]
      cases hLook : lookupTypeEnv env nm with
      | none => exact schemaErr_ne_outOfFuel _
      | some t' =>
        dsimp only
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        have hDecVis : countUnvisited env (nm :: vis) + 1 ≤ countUnvisited env vis :=
          countUnvisited_cons_lt env hContains hLook
        have hNextInv : fuelInv env fuel' d (nm :: vis) :=
          ⟨hdLe, by omega⟩
        exact decodeInlineStep_ne_outOfFuel (decodeRefAtDepth env fuel') (fuelInv env fuel')
          (fuelInv_step_ool1 env fuel')
          (fuelInv_step_ool2 env fuel')
          (fun a d' vis' nm' sz' ib' ool' hs' hInv =>
            decodeRefAtDepth_ne_outOfFuel env fuel' a d' vis' nm' sz' ib' ool' hs' hInv)
          t' allow d (nm :: vis) ib ool hs hNextInv
    · simp only [↓reduceIte]; exact schemaErr_ne_outOfFuel _

private theorem fuelInv_init (env : FidlTypeEnv) :
    fuelInv env (refUnfoldFuel env) 0 [] := by
  refine ⟨Nat.zero_le _, ?_⟩
  unfold refUnfoldFuel
  rw [Nat.sub_zero, countUnvisited_nil, Nat.succ_mul]
  exact Nat.le_refl _

/-- Universal fuel-sufficiency theorem: `boundedDecodeValue` with `fuel ≥ refUnfoldFuel env`
    never fails with `FuelError.outOfFuel` for any environment, type, or wire payload. -/
theorem boundedDecodeValue_ne_outOfFuel (env : FidlTypeEnv) (fuel : Nat)
    (hFuel : refUnfoldFuel env ≤ fuel) (allowHandles : Bool) (ty : FidlType)
    (bytes : List Byte) (handles : List FidlHandle) :
    boundedDecodeValue fuel env allowHandles ty bytes handles ≠ .error .outOfFuel := by
  unfold boundedDecodeValue
  dsimp only
  refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
  refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
  have hInit0 := fuelInv_init env
  have hInit : fuelInv env fuel 0 [] := ⟨hInit0.1, Nat.le_trans hInit0.2 hFuel⟩
  have hInl := decodeInlineStep_ne_outOfFuel (decodeRefAtDepth env fuel) (fuelInv env fuel)
    (fuelInv_step_ool1 env fuel)
    (fuelInv_step_ool2 env fuel)
    (fun a d vis nm sz ib ool hs hInv =>
      decodeRefAtDepth_ne_outOfFuel env fuel a d vis nm sz ib ool hs hInv)
    ty allowHandles 0 []
    (bytes.take ty.inlineSize) (bytes.drop (align8 ty.inlineSize)) handles hInit
  unfold boundedDecodeInline boundedDecodeInlineAtDepth
  cases hCall : decodeInlineStep (decodeRefAtDepth env fuel) ty allowHandles 0 []
      (bytes.take ty.inlineSize) (bytes.drop (align8 ty.inlineSize)) handles with
  | error e =>
    cases e with
    | schema e' => exact schemaErr_ne_outOfFuel e'
    | outOfFuel => exact False.elim (hInl hCall)
  | ok res =>
    rcases res with ⟨val, remOol, remHs⟩
    dsimp only
    exact ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
      (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _))

/-- `decodeValue` never fails with `FuelError.outOfFuel`. -/
theorem decodeValue_ne_outOfFuel (env : FidlTypeEnv) (ty : FidlType)
    (bytes : List Byte) (handles : List FidlHandle) :
    decodeValue env ty bytes handles ≠ .error .outOfFuel :=
  boundedDecodeValue_ne_outOfFuel env (refUnfoldFuel env) (Nat.le_refl _) true ty bytes handles

/-- `decodeTransactionalMsg` never fails with `FuelError.outOfFuel`. -/
theorem decodeTransactionalMsg_ne_outOfFuel (env : FidlTypeEnv) (method : FidlMethod)
    (dir : MsgDirection) (bytes : List Byte) (handles : List FidlHandle) :
    decodeTransactionalMsg env method dir bytes handles ≠ .error .outOfFuel := by
  unfold decodeTransactionalMsg boundedDecodeTransactionalMsg
  cases method.kind.directionSpec dir with
  | none => exact schemaErr_ne_outOfFuel _
  | some pair =>
    rcases pair with ⟨isTwoWay, payloadTy⟩
    dsimp only
    refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
    cases decodeHeaderBytes (bytes.take 16) with
    | error e' => exact schemaErr_ne_outOfFuel (.wire e')
    | ok hdr =>
      dsimp only
      cases validateHeaderV2 hdr with
      | error e' => exact schemaErr_ne_outOfFuel (.wire e')
      | ok u =>
        cases u
        dsimp only
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        refine ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) ?_
        cases payloadTy with
        | none =>
          dsimp only
          exact ite_ne_outOfFuel (schemaErr_ne_outOfFuel _)
            (ite_ne_outOfFuel (schemaErr_ne_outOfFuel _) (ok_ne_outOfFuel _))
        | some ty =>
          dsimp only
          have hBody := boundedDecodeValue_ne_outOfFuel env (refUnfoldFuel env)
            (Nat.le_refl _) true ty (bytes.drop 16) handles
          cases hCall : boundedDecodeValue (refUnfoldFuel env) env true ty (bytes.drop 16) handles with
          | error e =>
            cases e with
            | schema e' => exact schemaErr_ne_outOfFuel e'
            | outOfFuel => exact False.elim (hBody hCall)
          | ok val => exact ok_ne_outOfFuel _

end Sdk.Vx.Tcb.Fidl.Tests
