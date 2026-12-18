-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-
Runtime harness for `gidl --language lean_curry` conformance suites (`role = "test"`).

Evaluates generated `EncodeSuccessCase`, `DecodeSuccessCase`, `EncodeFailureCase`, and
`DecodeFailureCase` records directly against `Sdk.Vx.Tcb.Fidl.Schema.decodeValue` and
`Sdk.Vx.Specs.Fidl.Encoder.{encodeValue, encodeValueDispositions}`.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.specs.fidl.Encoder

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Specs.Fidl

namespace FidlgenCurry.Tests.Conformance.Harness

/-- Construct a `FidlHandle` (`ZxHandleInfo`) from raw `UInt32` handle, object type, and rights. -/
def mkH (handle objType rights : UInt32) : FidlHandle :=
  { handle := handle.toBitVec, objType := objType.toBitVec, rights := rights.toBitVec }

/-- Compact syntax for an unknown flexible envelope payload in generated Lean tests. -/
inductive UnknownEnvExpr where
  | inline (data : UInt32) (handles : List FidlHandle)
  | outOfLine (hex : String) (handles : List FidlHandle)

mutual
  /-- Compact syntax for a `FidlValue` (or `decode(...)` expression) in generated Lean tests. -/
  inductive ValueExpr where
    | null
    | bool (v : Bool)
    | int8 (v : UInt8)
    | uint8 (v : UInt8)
    | int16 (v : UInt16)
    | uint16 (v : UInt16)
    | int32 (v : UInt32)
    | uint32 (v : UInt32)
    | int64 (v : UInt64)
    | uint64 (v : UInt64)
    | float32 (bits : UInt32)
    | float64 (bits : UInt64)
    | str (hex : String)
    | byteVec (hex : String)
    | byteArray (hex : String)
    | vector (elems : List ValueExpr)
    | array (elems : List ValueExpr)
    | struct (fields : List ValueExpr)
    | table (entries : List TableEntryExpr)
    | union (ord : UInt64) (val : ValueExpr)
    | unionUnknown (ord : UInt64) (env : UnknownEnvExpr)
    | unionUnknownDropped (ord : UInt64)
    | handle (h : FidlHandle)
    | box (val : ValueExpr)
    | decode (typeName : String) (hex : String) (handles : List FidlHandle)

  /-- Entry in a `ValueExpr.table` (ordered by ascending ordinal). -/
  inductive TableEntryExpr where
    | known (ord : Nat) (val : ValueExpr)
    | unknown (ord : Nat) (env : UnknownEnvExpr)
end

structure EncodeSuccessCase where
  name : String
  typeName : String
  value : ValueExpr
  bytesHex : String
  handles : List FidlHandle
  checkHandleRights : Bool

structure DecodeSuccessCase where
  name : String
  typeName : String
  bytesHex : String
  handles : List FidlHandle
  value : ValueExpr
  dropUnknown : Bool

structure EncodeFailureCase where
  name : String
  typeName : String
  value : ValueExpr
  expectedErrs : List SchemaError

structure DecodeFailureCase where
  name : String
  typeName : String
  bytesHex : String
  handles : List FidlHandle
  expectedErrs : List SchemaError

structure Suite where
  encodeSuccess : List EncodeSuccessCase
  decodeSuccess : List DecodeSuccessCase
  encodeFailure : List EncodeFailureCase
  decodeFailure : List DecodeFailureCase

private def hexDigit? (c : UInt8) : Option UInt8 :=
  if 48 ≤ c && c ≤ 57 then some (c - 48)
  else if 97 ≤ c && c ≤ 102 then some (c - 87)
  else if 65 ≤ c && c ≤ 70 then some (c - 55)
  else none

/-- Tail-recursive parser turning an even-length ASCII hex string into `List Byte`. -/
def parseHexBytes (s : String) : Except String (List Byte) :=
  let rec go (bs : ByteArray) (i : Nat) (acc : List Byte) : Except String (List Byte) :=
    if h : i + 1 < bs.size then
      match hexDigit? bs[i], hexDigit? bs[i + 1] with
      | some hi, some lo =>
        go bs (i + 2) (BitVec.ofNat 8 (hi.toNat * 16 + lo.toNat) :: acc)
      | _, _ => .error s!"invalid hex characters at offset {i}"
    else if i == bs.size then
      .ok acc.reverse
    else
      .error s!"odd-length hex string ({bs.size} bytes)"
  termination_by bs.size - i
  go s.toUTF8 0 []

private def evalUnknownEnv : UnknownEnvExpr → Except String FidlUnknownEnvelope
  | .inline d hs => .ok (.inline d.toBitVec hs)
  | .outOfLine hex hs => return .outOfLine (← parseHexBytes hex) hs

private def lookupType (types : List (String × FidlType)) (fqName : String) : Option FidlType :=
  (types.find? (fun (fq, _) => fq == fqName)).map (·.2)

private def mapMTR {α β : Type} (f : α → Except String β) (xs : List α) : Except String (List β) :=
  let rec go (rem : List α) (acc : List β) : Except String (List β) :=
    match rem with
    | [] => .ok acc.reverse
    | a :: rest =>
      match f a with
      | .ok b => go rest (b :: acc)
      | .error e => .error e
  go xs []

private def evalValue (types : List (String × FidlType)) (env : FidlTypeEnv) :
    Nat → ValueExpr → Except String FidlValue
  | 0, _ => .error "value expression nesting too deep"
  | fuel + 1, expr =>
    match expr with
    | .null => .ok .null
    | .bool v => .ok (.bool v)
    | .int8 v => .ok (.int8 v.toBitVec)
    | .uint8 v => .ok (.uint8 v.toBitVec)
    | .int16 v => .ok (.int16 v.toBitVec)
    | .uint16 v => .ok (.uint16 v.toBitVec)
    | .int32 v => .ok (.int32 v.toBitVec)
    | .uint32 v => .ok (.uint32 v.toBitVec)
    | .int64 v => .ok (.int64 v.toBitVec)
    | .uint64 v => .ok (.uint64 v.toBitVec)
    | .float32 v => .ok (.float32 v.toBitVec)
    | .float64 v => .ok (.float64 v.toBitVec)
    | .str hex => return .string (← parseHexBytes hex)
    | .byteVec hex => return .vector ((← parseHexBytes hex).map FidlValue.uint8)
    | .byteArray hex => return .array ((← parseHexBytes hex).map FidlValue.uint8)
    | .vector elems => return .vector (← mapMTR (evalValue types env fuel) elems)
    | .array elems => return .array (← mapMTR (evalValue types env fuel) elems)
    | .struct fields => return .struct (← mapMTR (evalValue types env fuel) fields)
    | .table entries =>
      let evalEntry : TableEntryExpr → Except String (Nat × FidlTableEntryValue)
        | .known ord v => return (ord, .known (← evalValue types env fuel v))
        | .unknown ord e => return (ord, .unknown (← evalUnknownEnv e))
      return .table (← mapMTR evalEntry entries)
    | .union ord v => return .union ord.toBitVec (← evalValue types env fuel v)
    | .unionUnknown ord e => return .unionUnknown ord.toBitVec (← evalUnknownEnv e)
    | .unionUnknownDropped ord => .ok (.unionUnknown ord.toBitVec (.inline 0#32 []))
    | .handle h => .ok (.handle h)
    | .box v => return .box (← evalValue types env fuel v)
    | .decode typeName hex hs => do
      let ty ← match lookupType types typeName with
        | some t => .ok t
        | none => .error s!"decode(): unknown schema type {typeName}"
      let bs ← parseHexBytes hex
      match decodeValue env ty bs hs with
      | .ok decoded => .ok decoded
      | .error e => .error s!"decode(): decodeValue failed ({reprStr e})"

private def beqList {α : Type} (eq : α → α → Bool) : List α → List α → Bool
  | [], [] => true
  | a :: as, b :: bs => if eq a b then beqList eq as bs else false
  | _, _ => false

/-- Structural equality on `FidlValue`. When `dropUnknown` is true, unknown table entries are
    stripped from both sides and unknown union variants compare by ordinal only. -/
private def beqFidlValue (dropUnknown : Bool) : Nat → FidlValue → FidlValue → Bool
  | 0, _, _ => false
  | _ + 1, .null, .null => true
  | _ + 1, .bool a, .bool b => a == b
  | _ + 1, .int8 a, .int8 b => a == b
  | _ + 1, .uint8 a, .uint8 b => a == b
  | _ + 1, .int16 a, .int16 b => a == b
  | _ + 1, .uint16 a, .uint16 b => a == b
  | _ + 1, .int32 a, .int32 b => a == b
  | _ + 1, .uint32 a, .uint32 b => a == b
  | _ + 1, .int64 a, .int64 b => a == b
  | _ + 1, .uint64 a, .uint64 b => a == b
  | _ + 1, .float32 a, .float32 b => a == b
  | _ + 1, .float64 a, .float64 b => a == b
  | _ + 1, .string a, .string b => a == b
  | _ + 1, .handle a, .handle b => a == b
  | _ + 1, .unionUnknown o1 e1, .unionUnknown o2 e2 =>
    if dropUnknown then o1 == o2 else o1 == o2 && e1 == e2
  | fuel + 1, .vector xs, .vector ys => beqList (beqFidlValue dropUnknown fuel) xs ys
  | fuel + 1, .array xs, .array ys => beqList (beqFidlValue dropUnknown fuel) xs ys
  | fuel + 1, .struct xs, .struct ys => beqList (beqFidlValue dropUnknown fuel) xs ys
  | fuel + 1, .union o1 v1, .union o2 v2 => o1 == o2 && beqFidlValue dropUnknown fuel v1 v2
  | fuel + 1, .table xs, .table ys =>
    let keepKnown := fun (_, e) => match e with | .known _ => true | .unknown _ => false
    let xs' := if dropUnknown then xs.filter keepKnown else xs
    let ys' := if dropUnknown then ys.filter keepKnown else ys
    beqList (fun (o1, e1) (o2, e2) =>
      o1 == o2 && match e1, e2 with
      | .known v1, .known v2 => beqFidlValue dropUnknown fuel v1 v2
      | .unknown u1, .unknown u2 => u1 == u2
      | _, _ => false) xs' ys'
  | fuel + 1, .box v1, .box v2 => beqFidlValue dropUnknown fuel v1 v2
  | _, _, _ => false

private def evalFuel : Nat := 128

private def checkEncodeSuccess (types : List (String × FidlType)) (env : FidlTypeEnv)
    (tc : EncodeSuccessCase) : Option String :=
  match lookupType types tc.typeName with
  | none => some s!"unknown schema type {tc.typeName}"
  | some ty =>
    match evalValue types env evalFuel tc.value, parseHexBytes tc.bytesHex with
    | .error e, _ => some e
    | _, .error e => some e
    | .ok val, .ok wantBytes =>
      let res := if tc.checkHandleRights then encodeValueDispositions env ty val else encodeValue env ty val
      match res with
      | .error e => some s!"encode failed: {reprStr e}"
      | .ok (encBytes, encHs) =>
        if encBytes != wantBytes then
          some s!"byte mismatch (got {encBytes.length}B, want {wantBytes.length}B)"
        else if encHs != tc.handles then
          some s!"handle mismatch (got {reprStr encHs}, want {reprStr tc.handles})"
        else none

private def checkDecodeSuccess (types : List (String × FidlType)) (env : FidlTypeEnv)
    (tc : DecodeSuccessCase) : Option String :=
  match lookupType types tc.typeName with
  | none => some s!"unknown schema type {tc.typeName}"
  | some ty =>
    match evalValue types env evalFuel tc.value, parseHexBytes tc.bytesHex with
    | .error e, _ => some e
    | _, .error e => some e
    | .ok wantVal, .ok bytes =>
      match decodeValue env ty bytes tc.handles with
      | .error e => some s!"decode failed: {reprStr e}"
      | .ok decVal =>
        if beqFidlValue tc.dropUnknown evalFuel decVal wantVal then none
        else some "decoded value mismatch"

private def checkExpectedErr (expected : List SchemaError) (got : EvalError) : Option String :=
  match got with
  | .outOfFuel => some s!"unexpected outOfFuel (want {reprStr expected})"
  | .schema err =>
    if expected.contains err then none
    else some s!"error mismatch: got {reprStr err}, want one of {reprStr expected}"

private def checkEncodeFailure (types : List (String × FidlType)) (env : FidlTypeEnv)
    (tc : EncodeFailureCase) : Option String :=
  match lookupType types tc.typeName with
  | none => some s!"unknown schema type {tc.typeName}"
  | some ty =>
    match evalValue types env evalFuel tc.value with
    | .error e => some e
    | .ok val =>
      match encodeValue env ty val with
      | .ok _ => some s!"unexpectedly succeeded (want {reprStr tc.expectedErrs})"
      | .error e => checkExpectedErr tc.expectedErrs e

private def checkDecodeFailure (types : List (String × FidlType)) (env : FidlTypeEnv)
    (tc : DecodeFailureCase) : Option String :=
  match lookupType types tc.typeName with
  | none => some s!"unknown schema type {tc.typeName}"
  | some ty =>
    match parseHexBytes tc.bytesHex with
    | .error e => some e
    | .ok bytes =>
      match decodeValue env ty bytes tc.handles with
      | .ok _ => some s!"unexpectedly succeeded (want {reprStr tc.expectedErrs})"
      | .error e => checkExpectedErr tc.expectedErrs e

private def runCategory {α : Type} (label : String) (nameOf : α → String)
    (check : α → Option String) (cases : List α) : IO (Nat × Nat) := do
  let mut failed : Nat := 0
  for tc in cases do
    if let some msg := check tc then
      IO.eprintln s!"FAIL [{label}] {nameOf tc}: {msg}"
      failed := failed + 1
  let total := cases.length
  IO.println s!"{if failed == 0 then "PASS" else "FAIL"} [{label}]: {total - failed}/{total}"
  return (total, failed)

/-- Run all four conformance categories and return `(totalCases, failedCases)`. -/
def runSuite (types : List (String × FidlType)) (env : FidlTypeEnv) (suite : Suite) :
    IO (Nat × Nat) := do
  let (t1, f1) ← runCategory "encode_success" (·.name) (checkEncodeSuccess types env) suite.encodeSuccess
  let (t2, f2) ← runCategory "decode_success" (·.name) (checkDecodeSuccess types env) suite.decodeSuccess
  let (t3, f3) ← runCategory "encode_failure" (·.name) (checkEncodeFailure types env) suite.encodeFailure
  let (t4, f4) ← runCategory "decode_failure" (·.name) (checkDecodeFailure types env) suite.decodeFailure
  return (t1 + t2 + t3 + t4, f1 + f2 + f3 + f4)

end FidlgenCurry.Tests.Conformance.Harness
