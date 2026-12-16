-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-
Executable Lean 4 upstream GIDL conformance runner (`Role::Testing`).

Evaluates ALL 1,100 vectors parsed from the 29 upstream Fuchsia `.gidl` conformance
files directly against Curry's trusted `Sdk.Vx.Tcb.Fidl.Schema` decoder
(`decodeValue`, `decodeTransactionalMsg`) and `Sdk.Vx.Specs.Fidl.Encoder`
reference encoder (`encodeValue`, `encodeValueDispositions`), emitting a per-vector
JSON report consumed by `gidl_upstream_test.py` for shrink-only debt auditing.
-/
import Lean.Data.Json
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.specs.fidl.WirePredicates
import sdk.vx.specs.fidl.Encoder
import tools.fidl.fidlgen_curry.tests.gidl_upstream.upstream_conformance.Schema

open Lean (Json)
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Specs.Fidl

namespace FidlgenCurry.Tests.GidlUpstream.Runner

/-! ### Hex & JSON Parsing Helpers -/

private def hexDigit? (c : Char) : Option Nat :=
  if '0' ≤ c && c ≤ '9' then some (c.toNat - '0'.toNat)
  else if 'a' ≤ c && c ≤ 'f' then some (10 + c.toNat - 'a'.toNat)
  else if 'A' ≤ c && c ≤ 'F' then some (10 + c.toNat - 'A'.toNat)
  else none

private def parseHexBytes (s : String) : Except String (List Byte) :=
  let rec go : List Char → Except String (List Byte)
    | [] => .ok []
    | c1 :: c2 :: rest =>
      match hexDigit? c1, hexDigit? c2 with
      | some hi, some lo => do
        let tl ← go rest
        return BitVec.ofNat 8 (hi * 16 + lo) :: tl
      | _, _ => .error s!"invalid hex characters '{c1}{c2}'"
    | [_] => .error s!"odd-length hex string '{s}'"
  go s.toList

private def getField (j : Json) (k : String) : Except String Json :=
  match j.getObjVal? k with
  | .ok v => .ok v
  | .error _ => .error s!"missing field '{k}'"

private def getStr (j : Json) (k : String) : Except String String := do
  match (← getField j k).getStr? with
  | .ok s => .ok s
  | .error _ => .error s!"field '{k}' is not a string"

private def getNat (j : Json) (k : String) : Except String Nat := do
  match (← getField j k).getNat? with
  | .ok n => .ok n
  | .error _ => .error s!"field '{k}' is not a nat"

private def getBool (j : Json) (k : String) : Except String Bool := do
  match (← getField j k).getBool? with
  | .ok b => .ok b
  | .error _ => .error s!"field '{k}' is not a bool"

private def parseHandle (j : Json) : Except String FidlHandle := do
  let arr ← match j.getArr? with | .ok a => .ok a.toList | .error _ => .error "handle is not array"
  match arr with
  | [jh, jt, jr] =>
    let h ← match jh.getNat? with | .ok n => .ok n | .error _ => .error "bad handle val"
    let t ← match jt.getNat? with | .ok n => .ok n | .error _ => .error "bad handle obj_type"
    let r ← match jr.getNat? with | .ok n => .ok n | .error _ => .error "bad handle rights"
    return { handle := BitVec.ofNat 32 h, objType := BitVec.ofNat 32 t, rights := BitVec.ofNat 32 r }
  | _ => .error "handle array must have 3 elements"

private def parseHandles (j : Json) : Except String (List FidlHandle) := do
  let arr ← match j.getArr? with | .ok a => .ok a.toList | .error _ => .error "handles not array"
  arr.mapM parseHandle

private def lookupType (shortName : String) : Option FidlType :=
  let suffix := "/" ++ shortName
  (FidlGen.GidlUpstream.types.find? (fun (fq, _) => fq.endsWith suffix)).map (·.2)

/-! ### Structural Equality & Error Tagging -/

private def schemaErrTag : SchemaError → String
  | .wire .tooFewBytes => "tooFewBytes"
  | .wire .tooManyBytes => "tooManyBytes"
  | .wire .nonZeroPadding => "nonZeroPadding"
  | .wire .invalidPresenceIndicator => "invalidPresenceIndicator"
  | .wire .nonNullableWithNullValue => "nonNullableWithNullValue"
  | .wire .nonEmptyStringWithNullBody => "nonEmptyStringWithNullBody"
  | .wire .stringTooLong => "stringTooLong"
  | .wire .countExceeds32BitLimit => "countExceeds32BitLimit"
  | .wire .invalidUtf8 => "invalidUtf8"
  | .wire .unexpectedHandles => "unexpectedHandles"
  | .wire .invalidMagicNumber => "invalidMagicNumber"
  | .wire .unsupportedWireFormat => "unsupportedWireFormat"
  | .wire .invalidDynamicFlags => "invalidDynamicFlags"
  | .wire .invalidOrdinal => "invalidOrdinal"
  | .wire .invalidTxid => "invalidTxid"
  | .wire .invalidDisambiguator => "invalidDisambiguator"
  | .wire .nonZeroReservedBytes => "nonZeroReservedBytes"
  | .depthExceeded => "depthExceeded"
  | .cyclicInlineType => "cyclicInlineType"
  | .typeMismatch => "typeMismatch"
  | .invalidBool => "invalidBool"
  | .vectorTooLong => "vectorTooLong"
  | .nonEmptyVectorWithNullBody => "nonEmptyVectorWithNullBody"
  | .arrayLengthMismatch => "arrayLengthMismatch"
  | .invalidStructLayout => "invalidStructLayout"
  | .invalidEnvelopeFlags => "invalidEnvelopeFlags"
  | .invalidEnvelopeNumBytes => "invalidEnvelopeNumBytes"
  | .invalidEnvelopeNumHandles => "invalidEnvelopeNumHandles"
  | .nonEmptyZeroEnvelope => "nonEmptyZeroEnvelope"
  | .tableTrailingZeroEnvelope => "tableTrailingZeroEnvelope"
  | .invalidTableOrder => "invalidTableOrder"
  | .unknownTableOrdinal => "unknownTableOrdinal"
  | .knownTableOrdinalAsUnknown => "knownTableOrdinalAsUnknown"
  | .invalidUnionOrdinal => "invalidUnionOrdinal"
  | .unionOrdinalZeroWithNonNull => "unionOrdinalZeroWithNonNull"
  | .unknownStrictUnionOrdinal => "unknownStrictUnionOrdinal"
  | .knownUnionOrdinalAsUnknown => "knownUnionOrdinalAsUnknown"
  | .missingHandle => "missingHandle"
  | .handleTypeMismatch => "handleTypeMismatch"
  | .handleRightsMismatch => "handleRightsMismatch"
  | .invalidDirection => "invalidDirection"
  | .invalidStrictEnum => "invalidStrictEnum"
  | .invalidStrictBits => "invalidStrictBits"
  | .unknownTypeRef => "unknownTypeRef"
  | .handleInValueType => "handleInValueType"
  | .resourceTypeNotPersistable => "resourceTypeNotPersistable"

private def evalErrTag : EvalError → String
  | .schema err => schemaErrTag err
  | .outOfFuel => "OUT_OF_FUEL"

/-- Parse a GIDL value JSON node into `Sdk.Vx.Tcb.Fidl.Schema.FidlValue`
    (evaluating `decode({...})` expressions end-to-end via `Schema.decodeValue`). -/
private def parseFidlValue : Nat → Json → Except String FidlValue
  | 0, _ => .error "value JSON nesting too deep"
  | fuel + 1, j => do
    let k ← getStr j "k"
    match k with
    | "null" => return .null
    | "bool" => return .bool (← getBool j "v")
    | "int8" => return .int8 (BitVec.ofNat 8 (← getNat j "v"))
    | "uint8" => return .uint8 (BitVec.ofNat 8 (← getNat j "v"))
    | "int16" => return .int16 (BitVec.ofNat 16 (← getNat j "v"))
    | "uint16" => return .uint16 (BitVec.ofNat 16 (← getNat j "v"))
    | "int32" => return .int32 (BitVec.ofNat 32 (← getNat j "v"))
    | "uint32" => return .uint32 (BitVec.ofNat 32 (← getNat j "v"))
    | "int64" => return .int64 (BitVec.ofNat 64 (← getNat j "v"))
    | "uint64" => return .uint64 (BitVec.ofNat 64 (← getNat j "v"))
    | "float32" => return .float32 (BitVec.ofNat 32 (← getNat j "v"))
    | "float64" => return .float64 (BitVec.ofNat 64 (← getNat j "v"))
    | "decode_expr" =>
      let innerTyName ← getStr j "type"
      let innerTy ← match lookupType innerTyName with
        | some t => .ok t
        | none => .error s!"decode_expr: unknown schema type {innerTyName}"
      let innerBytes ← parseHexBytes (← getStr j "bytes")
      let innerHandles ← parseHandles (← getField j "handles")
      match decodeValue FidlGen.GidlUpstream.typeEnv innerTy innerBytes innerHandles with
      | .ok decoded => return decoded
      | .error e => .error s!"decode_expr: decodeValue failed ({evalErrTag e})"
    | "unionUnknownDropped" =>
      -- Expected value for modern drop-unknown-data union decoding; handled by `beqFidlValue`.
      let ord ← getNat j "ord"
      return .unionUnknown (BitVec.ofNat 64 ord) (.inline 0#32 [])
    | "string" =>
      match ← getField j "v" with
      | .null => return .null
      | jv =>
        let hex ← match jv.getStr? with | .ok s => .ok s | .error _ => .error "string v not str"
        return .string (← parseHexBytes hex)
    | "handle" =>
      match ← getField j "v" with
      | .null => return .null
      | jv => return .handle (← parseHandle jv)
    | "vector" =>
      match ← getField j "v" with
      | .null => return .null
      | jv =>
        let arr ← match jv.getArr? with | .ok a => .ok a.toList | .error _ => .error "vector v not arr"
        return .vector (← arr.mapM (parseFidlValue fuel))
    | "array" =>
      let jv ← getField j "v"
      let arr ← match jv.getArr? with | .ok a => .ok a.toList | .error _ => .error "array v not arr"
      return .array (← arr.mapM (parseFidlValue fuel))
    | "struct" =>
      let jv ← getField j "v"
      let arr ← match jv.getArr? with | .ok a => .ok a.toList | .error _ => .error "struct v not arr"
      return .struct (← arr.mapM (parseFidlValue fuel))
    | "table" =>
      let jv ← getField j "v"
      let arr ← match jv.getArr? with | .ok a => .ok a.toList | .error _ => .error "table v not arr"
      let entries ← arr.mapM fun ej => do
        let ord ← getNat ej "ord"
        let known ← getBool ej "known"
        if known then
          return (ord, FidlTableEntryValue.known (← parseFidlValue fuel (← getField ej "v")))
        else
          let isInl ← getBool ej "inline"
          let hs ← parseHandles (← getField ej "handles")
          if isInl then
            let d ← getNat ej "data"
            return (ord, FidlTableEntryValue.unknown (.inline (BitVec.ofNat 32 d) hs))
          else
            let bs ← parseHexBytes (← getStr ej "bytes")
            return (ord, FidlTableEntryValue.unknown (.outOfLine bs hs))
      return .table entries
    | "unionAbsent" => return .null
    | "union" =>
      let ord ← getNat j "ord"
      let v ← parseFidlValue fuel (← getField j "v")
      return .union (BitVec.ofNat 64 ord) v
    | "unionUnknown" =>
      let ord ← getNat j "ord"
      let isInl ← getBool j "inline"
      let hs ← parseHandles (← getField j "handles")
      if isInl then
        return .unionUnknown (BitVec.ofNat 64 ord) (.inline (BitVec.ofNat 32 (← getNat j "data")) hs)
      else
        return .unionUnknown (BitVec.ofNat 64 ord) (.outOfLine (← parseHexBytes (← getStr j "bytes")) hs)
    | "boxAbsent" => return .null
    | "boxPresent" | "box" => return .box (← parseFidlValue fuel (← getField j "v"))
    | other => .error s!"unknown FidlValue kind '{other}'"

private def beqList {α : Type} (eq : α → α → Bool) : List α → List α → Bool
  | [], [] => true
  | a :: as, b :: bs => eq a b && beqList eq as bs
  | _, _ => false

/-- Structural equality on `FidlValue`. When `dropUnknown` is true (for modern
    drop-unknown-data `decode_success` tests), unknown table entries are stripped
    from the decoded value and unknown union variants compare by ordinal only. -/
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
    let xs' := if dropUnknown then xs.filter (fun (_, e) => match e with | .known _ => true | .unknown _ => false) else xs
    let ys' := if dropUnknown then ys.filter (fun (_, e) => match e with | .known _ => true | .unknown _ => false) else ys
    beqList (fun (o1, e1) (o2, e2) =>
      o1 == o2 && match e1, e2 with
      | .known v1, .known v2 => beqFidlValue dropUnknown fuel v1 v2
      | .unknown u1, .unknown u2 => u1 == u2
      | _, _ => false) xs' ys'
  | fuel + 1, .box v1, .box v2 => beqFidlValue dropUnknown fuel v1 v2
  | _, _, _ => false

private def getStrList (j : Json) (k : String) : Except String (List String) := do
  let arr ← match (← getField j k).getArr? with
    | .ok a => .ok a.toList
    | .error _ => .error s!"field '{k}' not array"
  arr.mapM fun x => match x.getStr? with | .ok s => .ok s | .error _ => .error "non-string in list"

private def checkOne (vj : Json) : String × Bool × String :=
  match run vj with
  | .ok (id, detail) => (id, true, detail)
  | .error (id, detail) => (id, false, detail)
where
  run (vj : Json) : Except (String × String) (String × String) := do
    let id := match getStr vj "id" with | .ok s => s | .error _ => "<unknown>"
    let fail {α : Type} (msg : String) : Except (String × String) α := .error (id, msg)
    let kind ← match getStr vj "kind" with | .ok s => .ok s | .error e => fail e
    let tyName ← match getStr vj "type" with | .ok s => .ok s | .error e => fail e
    let ty ← match lookupType tyName with
      | some t => .ok t
      | none => fail s!"unknown schema type {tyName}"
    let env := FidlGen.GidlUpstream.typeEnv
    let bytes ← match getStr vj "bytes" >>= parseHexBytes with | .ok b => .ok b | .error e => fail e
    let hs ← match getField vj "handles" >>= parseHandles with | .ok h => .ok h | .error e => fail e
    let metaJ ← match getField vj "meta" with | .ok m => .ok m | .error e => fail e
    let hasUnknownVal := match getBool metaJ "has_unknown_data_in_value" with | .ok b => b | .error _ => false
    match kind with
    | "success" =>
      let val ← match getField vj "value" >>= parseFidlValue 128 with | .ok v => .ok v | .error e => fail e
      match encodeValue env ty val with
      | .error e => fail s!"encodeValue failed: {evalErrTag e}"
      | .ok (encBytes, encHs) =>
        if encBytes != bytes then
          fail s!"encodeValue byte mismatch (got {encBytes.length}B, want {bytes.length}B)"
        else if encHs != hs then
          fail s!"encodeValue handle mismatch"
        else
          match decodeValue env ty bytes hs with
          | .error e => fail s!"decodeValue failed: {evalErrTag e}"
          | .ok decVal =>
            if !beqFidlValue (!hasUnknownVal) 128 decVal val then
              fail s!"decodeValue value mismatch"
            else .ok (id, "ok")
    | "encode_success" =>
      let val ← match getField vj "value" >>= parseFidlValue 128 with | .ok v => .ok v | .error e => fail e
      match encodeValueDispositions env ty val with
      | .error e => fail s!"encode_success encodeValueDispositions failed: {evalErrTag e}"
      | .ok (encBytes, encHs) =>
        if encBytes != bytes then
          fail s!"encode_success byte mismatch (got {encBytes.length}B, want {bytes.length}B)"
        else if encHs != hs then
          fail s!"encode_success handle/disposition mismatch"
        else .ok (id, "ok")
    | "decode_success" =>
      let val ← match getField vj "value" >>= parseFidlValue 128 with | .ok v => .ok v | .error e => fail e
      match decodeValue env ty bytes hs with
      | .error e => fail s!"decode_success decodeValue failed: {evalErrTag e}"
      | .ok decVal =>
        if !beqFidlValue (!hasUnknownVal) 128 decVal val then
          fail s!"decode_success value mismatch (e.g. unattenuated handle rights or unknown data)"
        else .ok (id, "ok")
    | "decode_failure" =>
      let wantErrs ← match getStrList vj "schema_errs" with | .ok xs => .ok xs | .error e => fail e
      if wantErrs.isEmpty then
        fail "decode_failure missing expected schema_errs"
      else
        match decodeValue env ty bytes hs with
        | .ok _ => fail s!"decode_failure unexpectedly succeeded (want {wantErrs})"
        | .error e =>
          let tag := evalErrTag e
          if wantErrs.contains tag then
            .ok (id, s!"rejected:{tag}")
          else
            fail s!"decode_failure error mismatch: got {tag}, want one of {wantErrs}"
    | "encode_failure" =>
      let wantErrs ← match getStrList vj "schema_errs" with | .ok xs => .ok xs | .error e => fail e
      if wantErrs.isEmpty then
        fail "encode_failure missing expected schema_errs"
      else
        let val ← match getField vj "value" >>= parseFidlValue 128 with | .ok v => .ok v | .error e => fail e
        match encodeValue env ty val with
        | .ok _ => fail s!"encode_failure unexpectedly succeeded (want {wantErrs})"
        | .error e =>
          let tag := evalErrTag e
          if wantErrs.contains tag then
            .ok (id, s!"rejected:{tag}")
          else
            fail s!"encode_failure error mismatch: got {tag}, want one of {wantErrs}"
    | other => fail s!"unknown kind '{other}'"

/-- RFC-0138 `dynamic_flags` probe on `decodeTransactionalMsg` (`BUG-R5`):
    A strict method receiving a transactional header with `dynamic_flags = 0x80` (or
    unknown non-zero dynamic flag bit `0x01`) MUST be accepted per RFC-0138 ("Receivers
    MUST NOT check dynamic flags when the ordinal is known"). -/
private def checkDynamicFlagsRfc0138 : List (String × Bool × String) :=
  let probeMethod : FidlMethod := {
    name := "CheckMyBool"
    ordinal := 0x123456789abcdef0#64
    strict := true
    kind := .oneWay (some (.struct 1 [{ name := "b", ty := .prim .bool, offset := 0 }] false))
  }
  let body : List Byte := [0x01#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8]
  let flexHdr : Header := {
    txid := 0#32
    dynamicFlags := dynamicFlagsFlexible
    ordinal := probeMethod.ordinal
  }
  let resFlex := decodeTransactionalMsg [] probeMethod .request (encodeHeader flexHdr ++ body) []
  let r1 := match resFlex with
    | .ok _ => ("rfc0138::dynamic_flags::strict_method_accepts_flexible_flag", true, "ok")
    | .error e => ("rfc0138::dynamic_flags::strict_method_accepts_flexible_flag", false, s!"rejected:{evalErrTag e}")
  let unkBitHdr : Header := {
    txid := 0#32
    dynamicFlags := 0x01#8
    ordinal := probeMethod.ordinal
  }
  let resUnk := decodeTransactionalMsg [] probeMethod .request (encodeHeader unkBitHdr ++ body) []
  let r2 := match resUnk with
    | .ok _ => ("rfc0138::dynamic_flags::known_ordinal_ignores_unknown_bit", true, "ok")
    | .error e => ("rfc0138::dynamic_flags::known_ordinal_ignores_unknown_bit", false, s!"rejected:{evalErrTag e}")
  [r1, r2]

/-- RFC-0120 `is_resource` probe on `Sdk.Vx.Tcb.Fidl.Schema` (`BUG-T7`):
    Value tables/unions (`TableFieldUnknown`, `EmptyFlexibleUnion`) and resource
    tables/unions (`TableFieldUnknownResource`, `EmptyFlexibleResourceUnion`) must
    lower to distinct `FidlType` descriptors carrying `is_resource`. -/
private def checkIsResourceSchema : List (String × Bool × String) :=
  let checkPair (id vName rName : String) : String × Bool × String :=
    match lookupType vName, lookupType rName with
    | some vt, some rt =>
      if reprStr vt != reprStr rt then
        (id, true, "ok")
      else
        (id, false, s!"BUG-T7: Schema.lean erases is_resource ({vName} == {rName})")
    | _, _ => (id, false, s!"missing schema pair {vName}/{rName}")
  [
    checkPair "tcb_schema::is_resource::table_value_vs_resource_distinct"
      "TableFieldUnknown" "TableFieldUnknownResource",
    checkPair "tcb_schema::is_resource::union_value_vs_resource_distinct"
      "EmptyFlexibleUnion" "EmptyFlexibleResourceUnion",
  ]

private def resultToJson (r : String × Bool × String) : Json :=
  let (id, ok, detail) := r
  Json.mkObj [("id", Json.str id), ("ok", Json.bool ok), ("detail", Json.str detail)]

end FidlgenCurry.Tests.GidlUpstream.Runner

def main (args : List String) : IO UInt32 := do
  match args with
  | [inPath, outPath] =>
    let raw ← IO.FS.readFile inPath
    let j ← match Json.parse raw with
      | .ok v => pure v
      | .error e => IO.eprintln s!"JSON parse error: {e}"; return 1
    let arr ← match j.getArr? with
      | .ok a => pure a.toList
      | .error e => IO.eprintln s!"Expected JSON array: {e}"; return 1
    let results := arr.map FidlgenCurry.Tests.GidlUpstream.Runner.checkOne
    let dynResults := FidlgenCurry.Tests.GidlUpstream.Runner.checkDynamicFlagsRfc0138
    let resResults := FidlgenCurry.Tests.GidlUpstream.Runner.checkIsResourceSchema
    let report := Json.mkObj [
      ("vectors", Json.arr (results.map FidlgenCurry.Tests.GidlUpstream.Runner.resultToJson).toArray),
      ("rfc0138_dynamic_flags", Json.arr (dynResults.map FidlgenCurry.Tests.GidlUpstream.Runner.resultToJson).toArray),
      ("tcb_is_resource", Json.arr (resResults.map FidlgenCurry.Tests.GidlUpstream.Runner.resultToJson).toArray),
    ]
    IO.FS.writeFile outPath (report.compress ++ "\n")
    return 0
  | _ =>
    IO.eprintln "usage: gidl_upstream_runner <vectors.json> <out_report.json>"
    return 2
