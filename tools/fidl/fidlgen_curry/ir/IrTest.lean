/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import tools.fidl.fidlgen_curry.ir.Ir

/-!
# Unit Tests for `FidlgenCurry.Ir`

Exercises `filterLibraryByProtocols`:
1. Single-protocol filtering keeps only the requested protocol and its transitively
   reachable structs, tables, unions, enums, and bits (through structs, vectors,
   arrays, tables, and unions), dropping unreachable protocols and types.
2. Multi-protocol filtering preserves the union of reachable declarations and
   preserves library metadata (`name`, `consts`, `libraryDeps`, `deps`).
3. Cyclic type references terminate cleanly without losing declarations.
4. Unknown protocol names fail closed with an error naming both the protocol and library.
5. Empty requested protocol list produces an empty protocol and type set.
-/

open FidlgenCurry.Ir

private def placeholderShape : IrTypeShapeV2 := {
  inlineSize := 8
  alignment := 8
  depth := 0
  maxHandles := 0
  maxOutOfLine := 0
  hasPadding := false
  hasFlexibleEnvelope := false
}

private def placeholderFieldShape : IrFieldShapeV2 := {
  offset := 0
  padding := 0
}

private def idTy (name : String) : IrType :=
  .identifier name false placeholderShape

private def u32Ty : IrType :=
  .primitive "uint32" placeholderShape

private def mkStruct (name : String) (members : List (String × IrType)) : IrStruct := {
  name := name
  members := members.map fun (mn, mt) => { name := mn, type := mt, fieldShape := placeholderFieldShape }
  resource := false
  isAnonymous := false
  shape := placeholderShape
}

private def mkTable (name : String) (members : List (Nat × String × IrType)) : IrTable := {
  name := name
  members := members.map fun (ord, mn, mt) => { ordinal := ord, name := mn, type := mt }
  strict := false
  resource := false
  shape := placeholderShape
}

private def mkUnion (name : String) (members : List (Nat × String × IrType)) : IrUnion := {
  name := name
  members := members.map fun (ord, mn, mt) => { ordinal := ord, name := mn, type := mt }
  strict := true
  resource := false
  isResult := false
  shape := placeholderShape
}

private def mkEnum (name : String) : IrEnum := {
  name := name
  subtype := "uint32"
  strict := true
  members := [{ name := "A", value := "1" }]
}

private def mkBits (name : String) : IrBits := {
  name := name
  subtype := "uint32"
  strict := true
  mask := 1
  members := [{ name := "FLAG", value := "1" }]
}

private def mkMethod (name : String) (ord : Nat)
    (req : Option IrType) (resp : Option IrType) : IrMethod := {
  name := name
  ordinal := ord
  strict := true
  hasRequest := req.isSome
  requestPayload := req
  hasResponse := resp.isSome
  responsePayload := resp
}

private def sampleLib : IrLibrary := {
  name := "fuchsia.example"
  consts := [{ name := "fuchsia.example/MAX_LEN", subtype := "uint32", value := "64" }]
  libraryDeps := [{ name := "zx", declarations := [] }]
  deps := []
  structs := [
    -- Reachable from Alpha: AlphaReq -> SharedTable -> LeafUnion -> LeafEnum + LeafBits
    mkStruct "fuchsia.example/AlphaReq" [
      ("tbl", .vector (idTy "fuchsia.example/SharedTable") (some 4) false placeholderShape)
    ],
    -- Reachable from Beta only
    mkStruct "fuchsia.example/BetaReq" [
      ("arr", .array (idTy "fuchsia.example/BetaOnlyEnum") 2 placeholderShape),
      ("ep", .endpoint "server" "fuchsia.example/Alpha" false placeholderShape)
    ],
    -- Cyclic pair reachable from Gamma only
    mkStruct "fuchsia.example/CycleA" [("b", idTy "fuchsia.example/CycleB")],
    mkStruct "fuchsia.example/CycleB" [("a", idTy "fuchsia.example/CycleA")],
    -- Unreachable dead struct
    mkStruct "fuchsia.example/UnusedStruct" [("x", u32Ty)]
  ]
  tables := [
    mkTable "fuchsia.example/SharedTable" [(1, "u", idTy "fuchsia.example/LeafUnion")],
    mkTable "fuchsia.example/UnusedTable" [(1, "x", u32Ty)]
  ]
  unions := [
    mkUnion "fuchsia.example/LeafUnion" [
      (1, "e", idTy "fuchsia.example/LeafEnum"),
      (2, "b", idTy "fuchsia.example/LeafBits")
    ],
    mkUnion "fuchsia.example/UnusedUnion" [(1, "x", u32Ty)]
  ]
  enums := [
    mkEnum "fuchsia.example/LeafEnum",
    mkEnum "fuchsia.example/BetaOnlyEnum",
    mkEnum "fuchsia.example/UnusedEnum"
  ]
  bits := [
    mkBits "fuchsia.example/LeafBits",
    mkBits "fuchsia.example/UnusedBits"
  ]
  protocols := [
    { name := "fuchsia.example/Alpha"
      openness := "closed"
      methods := [mkMethod "CallAlpha" 1 (some (idTy "fuchsia.example/AlphaReq")) none] },
    { name := "fuchsia.example/Beta"
      openness := "closed"
      methods := [mkMethod "CallBeta" 2 (some (idTy "fuchsia.example/BetaReq")) none] },
    { name := "fuchsia.example/Gamma"
      openness := "closed"
      methods := [mkMethod "CallGamma" 3 none (some (idTy "fuchsia.example/CycleA"))] }
  ]
}

private def assertEq [BEq α] [Repr α] (label : String) (actual expected : α) : IO Unit := do
  if actual != expected then
    throw (IO.userError s!"FAIL {label}: expected {repr expected}, got {repr actual}")

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def assertTrue (label : String) (cond : Bool) : IO Unit := do
  if !cond then
    throw (IO.userError s!"FAIL {label}")

def main : IO Unit := do
  -- 1. Single protocol keeps only Alpha and its transitive closure.
  match filterLibraryByProtocols sampleLib ["fuchsia.example/Alpha"] with
  | .error e => throw (IO.userError s!"FAIL single.ok: unexpected error: {e}")
  | .ok filtered =>
    assertEq "single.name" filtered.name "fuchsia.example"
    assertEq "single.consts" (filtered.consts.map (·.name)) ["fuchsia.example/MAX_LEN"]
    assertEq "single.libraryDeps" (filtered.libraryDeps.map (·.name)) ["zx"]
    assertEq "single.protocols" (filtered.protocols.map (·.name)) ["fuchsia.example/Alpha"]
    assertEq "single.structs" (filtered.structs.map (·.name)) ["fuchsia.example/AlphaReq"]
    assertEq "single.tables" (filtered.tables.map (·.name)) ["fuchsia.example/SharedTable"]
    assertEq "single.unions" (filtered.unions.map (·.name)) ["fuchsia.example/LeafUnion"]
    assertEq "single.enums" (filtered.enums.map (·.name)) ["fuchsia.example/LeafEnum"]
    assertEq "single.bits" (filtered.bits.map (·.name)) ["fuchsia.example/LeafBits"]

  -- 2. Beta alone does not pull in Alpha protocol even though BetaReq has `server_end:Alpha`.
  match filterLibraryByProtocols sampleLib ["fuchsia.example/Beta"] with
  | .error e => throw (IO.userError s!"FAIL beta.ok: unexpected error: {e}")
  | .ok filtered =>
    assertEq "beta.protocols" (filtered.protocols.map (·.name)) ["fuchsia.example/Beta"]
    assertEq "beta.structs" (filtered.structs.map (·.name)) ["fuchsia.example/BetaReq"]
    assertEq "beta.tables" (filtered.tables.map (·.name)) []
    assertEq "beta.unions" (filtered.unions.map (·.name)) []
    assertEq "beta.enums" (filtered.enums.map (·.name)) ["fuchsia.example/BetaOnlyEnum"]
    assertEq "beta.bits" (filtered.bits.map (·.name)) []

  -- 3. Multi-protocol union preserves both Alpha and Beta declarations and drops unused/Gamma.
  match filterLibraryByProtocols sampleLib ["fuchsia.example/Alpha", "fuchsia.example/Beta"] with
  | .error e => throw (IO.userError s!"FAIL multi.ok: unexpected error: {e}")
  | .ok filtered =>
    assertEq "multi.protocols" (filtered.protocols.map (·.name))
      ["fuchsia.example/Alpha", "fuchsia.example/Beta"]
    assertEq "multi.structs" (filtered.structs.map (·.name))
      ["fuchsia.example/AlphaReq", "fuchsia.example/BetaReq"]
    assertEq "multi.enums" (filtered.enums.map (·.name))
      ["fuchsia.example/LeafEnum", "fuchsia.example/BetaOnlyEnum"]

  -- 4. Cyclic struct declarations terminate cleanly and retain the entire cycle.
  match filterLibraryByProtocols sampleLib ["fuchsia.example/Gamma"] with
  | .error e => throw (IO.userError s!"FAIL cycle.ok: unexpected error: {e}")
  | .ok filtered =>
    assertEq "cycle.protocols" (filtered.protocols.map (·.name)) ["fuchsia.example/Gamma"]
    assertEq "cycle.structs" (filtered.structs.map (·.name))
      ["fuchsia.example/CycleA", "fuchsia.example/CycleB"]
    assertEq "cycle.enums" (filtered.enums.map (·.name)) []

  -- 5. Unknown protocol fails closed with descriptive error.
  match filterLibraryByProtocols sampleLib ["fuchsia.example/DoesNotExist"] with
  | .ok _ => throw (IO.userError "FAIL missing.err: expected error for unknown protocol")
  | .error msg =>
    assertTrue "missing.contains_proto" (containsSubstr msg "fuchsia.example/DoesNotExist")
    assertTrue "missing.contains_lib" (containsSubstr msg "fuchsia.example")

  -- 6. Empty wanted list yields empty protocols and declarations.
  match filterLibraryByProtocols sampleLib [] with
  | .error e => throw (IO.userError s!"FAIL empty.ok: unexpected error: {e}")
  | .ok filtered =>
    assertEq "empty.protocols" filtered.protocols.length 0
    assertEq "empty.structs" filtered.structs.length 0
    assertEq "empty.tables" filtered.tables.length 0
    assertEq "empty.unions" filtered.unions.length 0
    assertEq "empty.enums" filtered.enums.length 0
    assertEq "empty.bits" filtered.bits.length 0

  -- 6b. extraTypes keeps unreferenced local types (and their transitive deps) and rejects unknown ones.
  match filterLibraryByProtocols sampleLib ["fuchsia.example/Beta"] ["fuchsia.example/SharedTable"] with
  | .error e => throw (IO.userError s!"FAIL extra.ok: unexpected error: {e}")
  | .ok filtered =>
    assertEq "extra.protocols" (filtered.protocols.map (·.name)) ["fuchsia.example/Beta"]
    assertEq "extra.tables" (filtered.tables.map (·.name)) ["fuchsia.example/SharedTable"]
    assertEq "extra.unions" (filtered.unions.map (·.name)) ["fuchsia.example/LeafUnion"]
    assertEq "extra.enums" (filtered.enums.map (·.name))
      ["fuchsia.example/LeafEnum", "fuchsia.example/BetaOnlyEnum"]
    assertEq "extra.bits" (filtered.bits.map (·.name)) ["fuchsia.example/LeafBits"]
  match filterLibraryByProtocols sampleLib ["fuchsia.example/Beta"] ["fuchsia.example/NoSuchType"] with
  | .ok _ => throw (IO.userError "FAIL extra.missing: expected error for unknown extra type")
  | .error msg =>
    assertTrue "extra.missing.name" (containsSubstr msg "fuchsia.example/NoSuchType")
  match filterLibraryByProtocols sampleLib ["fuchsia.example/Beta"] ["fuchsia.example/Alpha"] with
  | .ok _ => throw (IO.userError "FAIL extra.proto: expected error when protocol passed as extra type")
  | .error msg =>
    assertTrue "extra.proto.name" (containsSubstr msg "fuchsia.example/Alpha")

  -- 6c. extraTypes works standalone with empty wanted protocols and still rejects unknown/protocol names.
  match filterLibraryByProtocols sampleLib [] ["fuchsia.example/SharedTable"] with
  | .error e => throw (IO.userError s!"FAIL extra_only.ok: unexpected error: {e}")
  | .ok filtered =>
    assertEq "extra_only.protocols" (filtered.protocols.map (·.name)) []
    assertEq "extra_only.structs" (filtered.structs.map (·.name)) []
    assertEq "extra_only.tables" (filtered.tables.map (·.name)) ["fuchsia.example/SharedTable"]
    assertEq "extra_only.unions" (filtered.unions.map (·.name)) ["fuchsia.example/LeafUnion"]
    assertEq "extra_only.enums" (filtered.enums.map (·.name)) ["fuchsia.example/LeafEnum"]
    assertEq "extra_only.bits" (filtered.bits.map (·.name)) ["fuchsia.example/LeafBits"]
  match filterLibraryByProtocols sampleLib [] ["fuchsia.example/NoSuchType"] with
  | .ok _ => throw (IO.userError "FAIL extra_only.missing: expected error for unknown extra type")
  | .error msg =>
    assertTrue "extra_only.missing.name" (containsSubstr msg "fuchsia.example/NoSuchType")
  match filterLibraryByProtocols sampleLib [] ["fuchsia.example/Alpha"] with
  | .ok _ => throw (IO.userError "FAIL extra_only.proto: expected error when protocol passed as extra type")
  | .error msg =>
    assertTrue "extra_only.proto.name" (containsSubstr msg "fuchsia.example/Alpha")

  -- 7. Fail-closed JSON parser checks: missing/malformed strict, openness, mask, handle keys.
  let assertParseFails (label jsonText expected : String) : IO Unit := do
    match parse jsonText with
    | .ok _ => throw (IO.userError s!"FAIL {label}: expected parse error containing '{expected}', got ok")
    | .error msg =>
      assertTrue s!"{label} ({msg})" (containsSubstr msg expected)

  let shapeJson := "{\"inline_size\":4,\"alignment\":4,\"depth\":0,\"max_handles\":0,\"max_out_of_line\":0}"
  assertParseFails "missing_openness"
    "{\"name\":\"t\",\"protocol_declarations\":[{\"name\":\"t/P\",\"methods\":[]}]}"
    "openness"
  assertParseFails "invalid_openness"
    "{\"name\":\"t\",\"protocol_declarations\":[{\"name\":\"t/P\",\"openness\":\"bogus\",\"methods\":[]}]}"
    "unsupported protocol openness"
  assertParseFails "missing_method_strict"
    "{\"name\":\"t\",\"protocol_declarations\":[{\"name\":\"t/P\",\"openness\":\"closed\",\"methods\":[{\"name\":\"M\",\"ordinal\":1,\"has_request\":true,\"has_response\":false}]}]}"
    "strict"
  assertParseFails "missing_method_has_request"
    "{\"name\":\"t\",\"protocol_declarations\":[{\"name\":\"t/P\",\"openness\":\"closed\",\"methods\":[{\"name\":\"M\",\"ordinal\":1,\"strict\":true,\"has_response\":false}]}]}"
    "has_request"
  assertParseFails "missing_method_has_response"
    "{\"name\":\"t\",\"protocol_declarations\":[{\"name\":\"t/P\",\"openness\":\"closed\",\"methods\":[{\"name\":\"M\",\"ordinal\":1,\"strict\":true,\"has_request\":true}]}]}"
    "has_response"
  assertParseFails "missing_struct_resource"
    ("{\"name\":\"t\",\"struct_declarations\":[{\"name\":\"t/S\",\"members\":[],\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "resource"
  assertParseFails "missing_table_resource"
    ("{\"name\":\"t\",\"table_declarations\":[{\"name\":\"t/T\",\"members\":[],\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "resource"
  assertParseFails "missing_union_strict"
    ("{\"name\":\"t\",\"union_declarations\":[{\"name\":\"t/U\",\"members\":[],\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "strict"
  assertParseFails "missing_union_resource"
    ("{\"name\":\"t\",\"union_declarations\":[{\"name\":\"t/U\",\"members\":[],\"strict\":true,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "resource"
  assertParseFails "missing_table_member_type"
    ("{\"name\":\"t\",\"table_declarations\":[{\"name\":\"t/T\",\"members\":[{\"ordinal\":1,\"name\":\"x\"}],\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "missing field 'type'"
  assertParseFails "missing_table_member_type_explicit_nonreserved"
    ("{\"name\":\"t\",\"table_declarations\":[{\"name\":\"t/T\",\"members\":[{\"ordinal\":1,\"name\":\"x\",\"reserved\":false}],\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "missing field 'type'"
  assertParseFails "missing_union_member_type"
    ("{\"name\":\"t\",\"union_declarations\":[{\"name\":\"t/U\",\"members\":[{\"ordinal\":1,\"name\":\"x\"}],\"strict\":true,\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "missing field 'type'"
  assertParseFails "missing_union_member_type_explicit_nonreserved"
    ("{\"name\":\"t\",\"union_declarations\":[{\"name\":\"t/U\",\"members\":[{\"ordinal\":1,\"name\":\"x\",\"reserved\":false}],\"strict\":true,\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "missing field 'type'"
  -- Reserved table and union members without `type` continue to parse cleanly and are dropped.
  match parse ("{\"name\":\"t\"," ++
      "\"table_declarations\":[{\"name\":\"t/T\",\"members\":[{\"ordinal\":1,\"reserved\":true}],\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}]," ++
      "\"union_declarations\":[{\"name\":\"t/U\",\"members\":[{\"ordinal\":1,\"reserved\":true}],\"strict\":false,\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}]}") with
  | .error e => throw (IO.userError s!"FAIL reserved_members.parse: unexpected error: {e}")
  | .ok rlib =>
    assertEq "reserved_table_members_dropped" (rlib.tables.map (·.members.length)) [0]
    assertEq "reserved_union_members_dropped" (rlib.unions.map (·.members.length)) [0]
  assertParseFails "missing_bits_mask"
    "{\"name\":\"t\",\"bits_declarations\":[{\"name\":\"t/B\",\"type\":{\"subtype\":\"uint32\"},\"strict\":true,\"members\":[]}]}"
    "mask"
  assertParseFails "unparseable_bits_mask"
    "{\"name\":\"t\",\"bits_declarations\":[{\"name\":\"t/B\",\"type\":{\"subtype\":\"uint32\"},\"strict\":true,\"mask\":\"not_a_num\",\"members\":[]}]}"
    "mask"
  assertParseFails "missing_handle_rights"
    ("{\"name\":\"t\",\"struct_declarations\":[{\"name\":\"t/S\",\"members\":[{\"name\":\"h\",\"type\":{\"kind_v2\":\"handle\",\"subtype\":\"vmo\",\"obj_type\":3,\"type_shape_v2\":" ++ shapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":true,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "rights"
  assertParseFails "overflow_handle_obj_type"
    ("{\"name\":\"t\",\"struct_declarations\":[{\"name\":\"t/S\",\"members\":[{\"name\":\"h\",\"type\":{\"kind_v2\":\"handle\",\"subtype\":\"vmo\",\"obj_type\":4294967296,\"rights\":2147483648,\"type_shape_v2\":" ++ shapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":true,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "exceeds 32-bit unsigned range"
  assertParseFails "overflow_handle_rights"
    ("{\"name\":\"t\",\"struct_declarations\":[{\"name\":\"t/S\",\"members\":[{\"name\":\"h\",\"type\":{\"kind_v2\":\"handle\",\"subtype\":\"vmo\",\"obj_type\":3,\"rights\":4294967296,\"type_shape_v2\":" ++ shapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":true,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "exceeds 32-bit unsigned range"
  assertParseFails "invalid_endpoint_role"
    ("{\"name\":\"t\",\"struct_declarations\":[{\"name\":\"t/S\",\"members\":[{\"name\":\"e\",\"type\":{\"kind_v2\":\"endpoint\",\"role\":\"bogus\",\"protocol\":\"t/P\",\"type_shape_v2\":" ++ shapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":true,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "unsupported endpoint role"
  assertParseFails "malformed_endpoint_transport"
    ("{\"name\":\"t\",\"struct_declarations\":[{\"name\":\"t/S\",\"members\":[{\"name\":\"e\",\"type\":{\"kind_v2\":\"endpoint\",\"role\":\"client\",\"protocol\":\"t/P\",\"protocol_transport\":42,\"type_shape_v2\":" ++ shapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":true,\"type_shape_v2\":" ++ shapeJson ++ "}]}")
    "field 'protocol_transport' is not a string"
  assertParseFails "malformed_protocol_transport_field"
    "{\"name\":\"t\",\"protocol_declarations\":[{\"name\":\"t/P\",\"openness\":\"closed\",\"protocol_transport\":99,\"methods\":[]}]}"
    "field 'protocol_transport' is not a string"

  -- 7b. Mixed-transport `.fidl.json` parses cleanly in `Ir.parse` (deferring Channel transport
  --     enforcement to `Lower` after `filterLibraryByProtocols`).
  let mixedTransportJson :=
    "{\"name\":\"t\"," ++
    "\"struct_declarations\":[" ++
      "{\"name\":\"t/ChanReq\",\"members\":[{\"name\":\"x\",\"type\":{\"kind_v2\":\"primitive\",\"subtype\":\"uint32\",\"type_shape_v2\":" ++ shapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":false,\"type_shape_v2\":" ++ shapeJson ++ "}," ++
      "{\"name\":\"t/DrvReq\",\"members\":[{\"name\":\"ep\",\"type\":{\"kind_v2\":\"endpoint\",\"role\":\"client\",\"protocol\":\"ext/DrvExt\",\"protocol_transport\":\"Driver\",\"type_shape_v2\":" ++ shapeJson ++ "},\"field_shape_v2\":{\"offset\":0,\"padding\":0}}],\"resource\":true,\"type_shape_v2\":" ++ shapeJson ++ "}" ++
    "]," ++
    "\"protocol_declarations\":[" ++
      "{\"name\":\"t/ChanProto\",\"openness\":\"closed\",\"methods\":[{\"name\":\"Ping\",\"ordinal\":1,\"strict\":true,\"has_request\":true,\"maybe_request_payload\":{\"kind_v2\":\"identifier\",\"identifier\":\"t/ChanReq\",\"type_shape_v2\":" ++ shapeJson ++ "},\"has_response\":false}]}," ++
      "{\"name\":\"t/DrvProto\",\"openness\":\"closed\",\"maybe_attributes\":[{\"name\":\"transport\",\"arguments\":[{\"name\":\"value\",\"value\":{\"value\":\"Driver\"}}]}],\"methods\":[{\"name\":\"SendDrv\",\"ordinal\":2,\"strict\":true,\"has_request\":true,\"maybe_request_payload\":{\"kind_v2\":\"endpoint\",\"role\":\"server\",\"protocol\":\"t/DrvProto\",\"protocol_transport\":\"Driver\",\"type_shape_v2\":" ++ shapeJson ++ "},\"has_response\":false}]}," ++
      "{\"name\":\"t/ChanUsingDrvEp\",\"openness\":\"closed\",\"methods\":[{\"name\":\"TakeDrv\",\"ordinal\":3,\"strict\":true,\"has_request\":true,\"maybe_request_payload\":{\"kind_v2\":\"identifier\",\"identifier\":\"t/DrvReq\",\"type_shape_v2\":" ++ shapeJson ++ "},\"has_response\":false}]}," ++
      "{\"name\":\"t/SyscallProto\",\"openness\":\"closed\",\"protocol_transport\":\"Syscall\",\"methods\":[]}" ++
    "]}"
  match parse mixedTransportJson with
  | .error e => throw (IO.userError s!"FAIL mixed_transport.parse: unexpected error: {e}")
  | .ok mlib =>
    assertEq "mixed_transport.proto_transports"
      (mlib.protocols.map fun p => (p.name, p.protocolTransport))
      [ ("t/ChanProto", "Channel"),
        ("t/DrvProto", "Driver"),
        ("t/ChanUsingDrvEp", "Channel"),
        ("t/SyscallProto", "Syscall") ]
    assertEq "mixed_transport.ep_transports" mlib.endpointTransports
      [ ("t/DrvProto", "Driver"), ("ext/DrvExt", "Driver") ]
    -- Selecting only the Channel protocol drops Driver/Syscall protocols and unreachable Driver endpoints.
    match filterLibraryByProtocols mlib ["t/ChanProto"] with
    | .error e => throw (IO.userError s!"FAIL mixed_transport.filter_chan: unexpected error: {e}")
    | .ok chanOnly =>
      assertEq "mixed_transport.filter_chan.protos"
        (chanOnly.protocols.map fun p => (p.name, p.protocolTransport))
        [("t/ChanProto", "Channel")]
      assertEq "mixed_transport.filter_chan.structs"
        (chanOnly.structs.map (·.name))
        ["t/ChanReq"]
      assertEq "mixed_transport.filter_chan.ep_transports"
        chanOnly.endpointTransports []
      assertEq "mixed_transport.filter_chan.lookup_ext"
        (chanOnly.endpointTransport "ext/DrvExt") "Channel"
    -- Selecting a Channel protocol that transitively reaches a Driver endpoint preserves that endpoint transport.
    match filterLibraryByProtocols mlib ["t/ChanUsingDrvEp"] with
    | .error e => throw (IO.userError s!"FAIL mixed_transport.filter_drv_ep: unexpected error: {e}")
    | .ok withDrvEp =>
      assertEq "mixed_transport.filter_drv_ep.ep_transports"
        withDrvEp.endpointTransports [("ext/DrvExt", "Driver")]
      assertEq "mixed_transport.filter_drv_ep.lookup_ext"
        (withDrvEp.endpointTransport "ext/DrvExt") "Driver"

  -- 7c. `filterLibraryByProtocolsWithFuel` fails closed (`Except.error`) on closure fuel exhaustion.
  match filterLibraryByProtocolsWithFuel 0 sampleLib ["fuchsia.example/Alpha"] with
  | .ok _ => throw (IO.userError "FAIL fuel0: expected closure fuel exhaustion error")
  | .error msg =>
    assertTrue "fuel0.msg" (containsSubstr msg "exceeded fuel")
  match filterLibraryByProtocolsWithFuel 2 sampleLib ["fuchsia.example/Alpha"] with
  | .ok _ => throw (IO.userError "FAIL fuel2: expected closure fuel exhaustion error on 4-hop chain")
  | .error msg =>
    assertTrue "fuel2.msg" (containsSubstr msg "exceeded fuel")

  -- 8. Single-pass `@discoverable` parsing (`IrProtocol.discoverableName`):
  --    none, bare `@discoverable`, `@discoverable(server="platform")`, and `@discoverable(name="custom.Name")`,
  --    plus preservation through `IrLibrary.toDep` and `filterLibraryByProtocols`.
  let discJson :=
    "{\"name\":\"fuchsia.example\",\"protocol_declarations\":[" ++
      "{\"name\":\"fuchsia.example/Plain\",\"openness\":\"closed\",\"maybe_attributes\":[{\"name\":\"doc\",\"arguments\":[]}],\"methods\":[]}," ++
      "{\"name\":\"fuchsia.example/Bare\",\"openness\":\"closed\",\"maybe_attributes\":[{\"name\":\"discoverable\",\"arguments\":[]}],\"methods\":[]}," ++
      "{\"name\":\"fuchsia.example/ServerScoped\",\"openness\":\"open\",\"maybe_attributes\":[{\"name\":\"discoverable\",\"arguments\":[{\"name\":\"server\",\"value\":{\"value\":\"platform\"}}]}],\"methods\":[]}," ++
      "{\"name\":\"fuchsia.example/Custom\",\"openness\":\"ajar\",\"maybe_attributes\":[{\"name\":\"discoverable\",\"arguments\":[{\"name\":\"name\",\"value\":{\"value\":\"custom.Name\"}}]}],\"methods\":[]}" ++
    "]}"
  match parse discJson with
  | .error e => throw (IO.userError s!"FAIL discoverable.parse: unexpected error: {e}")
  | .ok dlib =>
    assertEq "discoverable.names"
      (dlib.protocols.map fun p => (p.name, p.discoverableName))
      [ ("fuchsia.example/Plain", none),
        ("fuchsia.example/Bare", some "fuchsia.example.Bare"),
        ("fuchsia.example/ServerScoped", some "fuchsia.example.ServerScoped"),
        ("fuchsia.example/Custom", some "custom.Name") ]
    assertEq "discoverable.list" dlib.discoverables
      [ ("fuchsia.example/Bare", "fuchsia.example.Bare"),
        ("fuchsia.example/ServerScoped", "fuchsia.example.ServerScoped"),
        ("fuchsia.example/Custom", "custom.Name") ]
    let dep := dlib.toDep
    assertEq "discoverable.toDep"
      (dep.protocols.map fun p => (p.name, p.discoverableName))
      [ ("fuchsia.example/Plain", none),
        ("fuchsia.example/Bare", some "fuchsia.example.Bare"),
        ("fuchsia.example/ServerScoped", some "fuchsia.example.ServerScoped"),
        ("fuchsia.example/Custom", some "custom.Name") ]
    match dep.lookup "fuchsia.example/Custom" with
    | some (.protocol p) =>
      assertEq "discoverable.toDep.lookup" p.discoverableName (some "custom.Name")
    | _ => throw (IO.userError "FAIL discoverable.toDep.lookup: protocol not found")
    match filterLibraryByProtocols dlib ["fuchsia.example/Plain", "fuchsia.example/Custom"] with
    | .error e => throw (IO.userError s!"FAIL discoverable.filter: unexpected error: {e}")
    | .ok flib =>
      assertEq "discoverable.filter.preserved"
        (flib.protocols.map fun p => (p.name, p.discoverableName))
        [ ("fuchsia.example/Plain", none),
          ("fuchsia.example/Custom", some "custom.Name") ]
  assertParseFails "malformed_discoverable_name_arg"
    "{\"name\":\"t\",\"protocol_declarations\":[{\"name\":\"t/P\",\"openness\":\"closed\",\"maybe_attributes\":[{\"name\":\"discoverable\",\"arguments\":[{\"name\":\"name\",\"value\":{\"value\":42}}]}],\"methods\":[]}]}"
    "not a string"

  IO.println "OK: IrTest passed all filterLibraryByProtocols, @discoverable, and fail-closed parser assertions"
