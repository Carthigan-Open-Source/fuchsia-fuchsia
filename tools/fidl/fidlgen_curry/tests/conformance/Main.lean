-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-
Executable Lean 4 GIDL conformance test driver (`role = "test"`).

Executes the `gidl --language lean_curry`-generated conformance suite alongside
targeted RFC-0138 `dynamic_flags` and `is_resource` schema distinction probes.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.tests.conformance.conformance_schema_out.Schema
import tools.fidl.fidlgen_curry.tests.conformance.Harness
import tools.fidl.fidlgen_curry.tests.conformance.Generated

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open FidlgenCurry.Tests.Conformance.Harness

namespace FidlgenCurry.Tests.Conformance.Main

private def lookupType (fqName : String) : Option FidlType :=
  (FidlGen.GidlConformance.types.find? (fun (fq, _) => fq == fqName)).map (·.2)

/-- RFC-0138 `dynamic_flags` probe on `decodeTransactionalMsg`: receivers MUST NOT
    check dynamic flags when the ordinal is known. -/
private def rfc0138Probes : List (String × Option String) :=
  let probeMethod : FidlMethod := {
    name := "CheckMyBool"
    ordinal := 0x123456789abcdef0#64
    strict := true
    kind := .oneWay (some (.struct 1 [{ name := "b", ty := .prim .bool, offset := 0 }] false))
  }
  let body : List Byte := [0x01#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8]
  let check (id : String) (flags : Byte) : String × Option String :=
    let hdr : Header := { txid := 0#32, dynamicFlags := flags, ordinal := probeMethod.ordinal }
    match decodeTransactionalMsg [] probeMethod .request (encodeHeader hdr ++ body) [] with
    | .ok _ => (id, none)
    | .error e => (id, some s!"rejected: {reprStr e}")
  [
    check "rfc0138::dynamic_flags::strict_method_accepts_flexible_flag" dynamicFlagsFlexible,
    check "rfc0138::dynamic_flags::known_ordinal_ignores_unknown_bit" 0x01#8,
  ]

/-- RFC-0120 `is_resource` probe on `Sdk.Vx.Tcb.Fidl.Schema`: value and resource
    tables/unions must lower to distinct `FidlType` descriptors. -/
private def isResourceProbes : List (String × Option String) :=
  let checkPair (id vName rName : String) : String × Option String :=
    match lookupType vName, lookupType rName with
    | some (.table _ vr), some (.table _ rr) =>
      if !vr && rr then (id, none)
      else (id, some s!"expected isResource false/true for {vName}/{rName}, got {vr}/{rr}")
    | some (.union _ _ _ vr), some (.union _ _ _ rr) =>
      if !vr && rr then (id, none)
      else (id, some s!"expected isResource false/true for {vName}/{rName}, got {vr}/{rr}")
    | _, _ => (id, some s!"missing or mismatched schema pair {vName}/{rName}")
  [
    checkPair "tcb_schema::is_resource::table_value_vs_resource_distinct"
      "test.conformance/TableFieldUnknown" "test.conformance/TableFieldUnknownResource",
    checkPair "tcb_schema::is_resource::union_value_vs_resource_distinct"
      "test.conformance/EmptyFlexibleUnion" "test.conformance/EmptyFlexibleResourceUnion",
  ]

end FidlgenCurry.Tests.Conformance.Main

def main : IO UInt32 := do
  let (total, suiteFailed) ← runSuite
    FidlGen.GidlConformance.types
    FidlGen.GidlConformance.typeEnv
    FidlgenCurry.Tests.Conformance.Generated.suite
  let probes :=
    FidlgenCurry.Tests.Conformance.Main.rfc0138Probes ++
    FidlgenCurry.Tests.Conformance.Main.isResourceProbes
  let mut probeFailed : Nat := 0
  for (id, err?) in probes do
    if let some msg := err? then
      IO.eprintln s!"FAIL [probe] {id}: {msg}"
      probeFailed := probeFailed + 1
  IO.println s!"{if probeFailed == 0 then "PASS" else "FAIL"} [probes]: {probes.length - probeFailed}/{probes.length}"
  -- Guard against accidentally dropping allowlisted vectors (1,053 `.gidl` blocks
  -- expand into 466 encode_success + 551 decode_success + 103 encode_failure +
  -- 384 decode_failure = 1,504 GIDL cases).
  let minCases : Nat := 1504
  if total < minCases then
    IO.eprintln s!"FAIL: expected at least {minCases} GIDL cases, got {total}"
    return 1
  let totalFailed := suiteFailed + probeFailed
  if totalFailed != 0 then
    IO.eprintln s!"FAIL: {totalFailed} failure(s) out of {total + probes.length} total checks"
    return 1
  IO.println s!"PASS: {total} GIDL cases + {probes.length} probes"
  return 0
