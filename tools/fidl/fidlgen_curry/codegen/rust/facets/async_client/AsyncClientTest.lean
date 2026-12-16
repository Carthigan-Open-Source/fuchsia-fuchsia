-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import Lean.Data.Json
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.facets.async_client.Plan
import tools.fidl.fidlgen_curry.codegen.rust.facets.async_client.AsyncClient

/-!
# Unit, Real-IR & Architecture-Independence Tests for Rust `AsyncClient` Facet

Covers:
1. Real fidlc JSON IR files (`//third_party/fuchsia/sdk/fidl:fidl/examples/routing/echo/echo.fidl.json`
   and `//third_party/fuchsia/sdk/fidl:fuchsia/io/fuchsia_io.fidl.json`) parsed, layout-validated,
   lowered, and rendered under both `TargetAbi.arm64` and `hypothetical8ByteTarget`.
2. Full protocol surface: one-way, two-way scalar/string, flexible non-error `[1, 3]`,
   flexible error-syntax `[1, 2, 3]` with strict enum error (`from_raw`), flexible enum
   (`from_raw_allow_unknown`), bits (`from_bits_retain`), generic `Handle` (`Handle::try_from`),
   `ClientEnd`/`ServerEnd`, `vector<u32>`/`vector<string>` (typed request encode + `.raw`
   response fallback), borrow+handle responses (`resp_handles: &'a mut [HandleInfo]`),
   server-to-client events, and `emitMarkers := false` (unified) vs `true` (standalone).
3. `--render-host-test <echo.fidl.json> <out.rs>` mode generating a real Rust test crate
   compiled and executed by `rustc --edition 2024 -D warnings` against the real
   `vx_fidl_codec` and `vx_fidl_async_client` SDK crates (`vx_fidl_host_test`).
-/

open Lean (Json)
open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.Facets.AsyncClient

namespace FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests

/-! ### Target Configurations -/

/-- Hypothetical narrow-register, tight-stack target proving target-ABI
    architecture independence (`maxRegReturnBytes = 8`, `maxStackSendBytes = 64`). -/
def hypothetical8ByteTarget : TargetAbi :=
  { name := "narrow8"
    ptrBytes := 8
    stackAlignBytes := 16
    maxRegReturnBytes := 8
    maxRegArgCount := 6
    codegenBudget :=
      { maxLocalInsts := 64
        maxStackFrameBytes := 256
        maxStackSendBytes := 64
        maxInlineFieldsPerFn := 8 } }

/-! ### Full-Surface Layout-Validated IR Fixture -/

private def mkShape (inl align maxH maxOol : Nat) (hasPad : Bool := false) : IrTypeShapeV2 :=
  { inlineSize := inl, alignment := align, depth := if maxOol > 0 then 1 else 0,
    maxHandles := maxH, maxOutOfLine := maxOol, hasPadding := hasPad, hasFlexibleEnvelope := false }

private def tyU8 : IrType := .primitive "uint8" (mkShape 1 1 0 0)
private def tyU16 : IrType := .primitive "uint16" (mkShape 2 2 0 0)
private def tyU32 : IrType := .primitive "uint32" (mkShape 4 4 0 0)
private def tyU64 : IrType := .primitive "uint64" (mkShape 8 8 0 0)
private def tyStr32 : IrType := .string (some 32) false (mkShape 16 8 0 32)
private def tyStr16 : IrType := .string (some 16) false (mkShape 16 8 0 16)
private def tyOptStr64 : IrType := .string (some 64) true (mkShape 16 8 0 64)
private def tyVmo : IrType := .handle "vmo" 3 0x80000000 false (mkShape 4 4 1 0)
private def tyGenericH : IrType := .handle "handle" 0 0x80000000 false (mkShape 4 4 1 0)
private def tyEventPair : IrType := .handle "eventpair" 16 0x80000000 false (mkShape 4 4 1 0)
private def tyIob : IrType := .handle "iob" 33 0x80000000 false (mkShape 4 4 1 0)
private def tyBasicEvent : IrType := .handle "event" 5 0x0000c003 false (mkShape 4 4 1 0)
private def tyFwErr : IrType := .internal "framework_error" (mkShape 4 4 0 0)
private def tyU32Vec8 : IrType := .vector tyU32 (some 8) false (mkShape 16 8 0 32)
private def tyStrVec4 : IrType := .vector tyStr16 (some 4) false (mkShape 16 8 0 128)
private def tyItemErr : IrType := .identifier "test.async/ItemError" false (mkShape 4 4 0 0)
private def tyMode : IrType := .identifier "test.async/Mode" false (mkShape 4 4 0 0)
private def tyPerms : IrType := .identifier "test.async/Perms" false (mkShape 4 4 0 0)
private def tyClientEnd : IrType := .endpoint "client" "test.async/Service" false (mkShape 4 4 1 0)
private def tyServerEnd : IrType := .endpoint "server" "test.async/Service" false (mkShape 4 4 1 0)

/-- Comprehensive layout-validated FIDL library exercising one-way, two-way `u64`, string,
    flexible non-error `[1, 3]` (flexible enum + bits), flexible error-syntax `[1, 2, 3]`
    (strict enum error), borrow+handle response, generic `Handle` + `ClientEnd`/`ServerEnd`,
    `vector<u32>`/`vector<string>` (typed request + `.raw` response), and events. -/
def sampleAsyncLib : IrLibrary :=
  let itemErrEnum : IrEnum :=
    { name := "test.async/ItemError", subtype := "uint32", strict := true,
      members := [{ name := "NOT_FOUND", value := "1" }, { name := "DENIED", value := "2" }] }
  let modeEnum : IrEnum :=
    { name := "test.async/Mode", subtype := "uint32", strict := false,
      members := [{ name := "FAST", value := "1" }, { name := "SAFE", value := "2" }] }
  let permsBits : IrBits :=
    { name := "test.async/Perms", subtype := "uint32", strict := true, mask := 3,
      members := [{ name := "READ", value := "1" }, { name := "WRITE", value := "2" }] }
  let notifyReq : IrStruct :=
    { name := "test.async/NotifyRequest"
      members :=
        [ { name := "code", type := tyU32, fieldShape := { offset := 0, padding := 4 } },
          { name := "tag", type := tyStr32, fieldShape := { offset := 8, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 24 8 0 32 true }
  let counterResp : IrStruct :=
    { name := "test.async/GetCounterResponse"
      members := [{ name := "value", type := tyU64, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 8 8 0 0 }
  let echoPayload : IrStruct :=
    { name := "test.async/EchoStringPayload"
      members := [{ name := "value", type := tyOptStr64, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 64 }
  let openReq : IrStruct :=
    { name := "test.async/OpenItemRequest"
      members :=
        [ { name := "path", type := tyStr32, fieldShape := { offset := 0, padding := 0 } },
          { name := "flags", type := tyU32, fieldShape := { offset := 16, padding := 4 } } ]
      resource := false, isAnonymous := true, shape := mkShape 24 8 0 32 true }
  let openOk : IrStruct :=
    { name := "test.async/OpenItemOk"
      members := [{ name := "item_id", type := tyU32, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 4 4 0 0 }
  let openResult : IrUnion :=
    { name := "test.async/OpenItemResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier openOk.name false openOk.shape },
          { ordinal := 2, name := "err", type := tyItemErr },
          { ordinal := 3, name := "framework_err", type := tyFwErr } ]
      strict := true, resource := false, isResult := true, shape := mkShape 16 8 0 0 }
  let flexOk : IrStruct :=
    { name := "test.async/FlexPingOk"
      members :=
        [ { name := "mode", type := tyMode, fieldShape := { offset := 0, padding := 0 } },
          { name := "perms", type := tyPerms, fieldShape := { offset := 4, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 8 4 0 0 }
  let flexResult : IrUnion :=
    { name := "test.async/FlexPingResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier flexOk.name false flexOk.shape },
          { ordinal := 3, name := "framework_err", type := tyFwErr } ]
      strict := true, resource := false, isResult := true, shape := mkShape 16 8 0 8 }
  let namedVmoResp : IrStruct :=
    { name := "test.async/FetchNamedVmoResponse"
      members :=
        [ { name := "name", type := tyStr32, fieldShape := { offset := 0, padding := 0 } },
          { name := "vmo", type := tyVmo, fieldShape := { offset := 16, padding := 4 } } ]
      resource := true, isAnonymous := true, shape := mkShape 24 8 1 32 true }
  let bindReq : IrStruct :=
    { name := "test.async/BindEndpointsRequest"
      members :=
        [ { name := "raw_h", type := tyGenericH, fieldShape := { offset := 0, padding := 0 } },
          { name := "peer", type := tyClientEnd, fieldShape := { offset := 4, padding := 0 } },
          { name := "srv", type := tyServerEnd, fieldShape := { offset := 8, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 12 4 3 0 }
  let bindResp : IrStruct :=
    { name := "test.async/BindEndpointsResponse"
      members :=
        [ { name := "out_h", type := tyGenericH, fieldShape := { offset := 0, padding := 0 } },
          { name := "out_ep", type := tyClientEnd, fieldShape := { offset := 4, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 8 4 2 0 }
  let vecReq : IrStruct :=
    { name := "test.async/SendVectorsRequest"
      members :=
        [ { name := "nums", type := tyU32Vec8, fieldShape := { offset := 0, padding := 0 } },
          { name := "labels", type := tyStrVec4, fieldShape := { offset := 16, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 32 8 0 160 }
  let vecResp : IrStruct :=
    { name := "test.async/SendVectorsResponse"
      members := [{ name := "nums", type := tyU32Vec8, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 32 }
  let changedEvent : IrStruct :=
    { name := "test.async/OnChangedEvent"
      members :=
        [ { name := "seq", type := tyU64, fieldShape := { offset := 0, padding := 0 } },
          { name := "peer", type := tyEventPair, fieldShape := { offset := 8, padding := 4 } } ]
      resource := true, isAnonymous := true, shape := mkShape 16 8 1 0 true }
  let ctxStruct : IrStruct :=
    { name := "test.async/ResolveCtx"
      members := [{ name := "bytes", type := .vector (.primitive "uint8" (mkShape 1 1 0 0)) (some 64) false (mkShape 16 8 0 64), fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := false, shape := mkShape 16 8 0 64 }
  let compoundOk : IrStruct :=
    { name := "test.async/ResolveCompoundOk"
      members := [{ name := "ctx", type := .identifier ctxStruct.name false ctxStruct.shape, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 64 }
  let compoundResult : IrUnion :=
    { name := "test.async/ResolveCompoundResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier compoundOk.name false compoundOk.shape },
          { ordinal := 2, name := "err", type := tyItemErr },
          { ordinal := 3, name := "framework_err", type := tyFwErr } ]
      strict := true, resource := false, isResult := true, shape := mkShape 16 8 0 80 }
  let initInfoTable : IrTable :=
    { name := "test.async/InitInfo"
      members :=
        [ { ordinal := 1, name := "buffer", type := tyIob },
          { ordinal := 2, name := "level", type := tyU8 } ]
      strict := false, resource := true, shape := mkShape 16 8 1 16 true }
  let dataValUnion : IrUnion :=
    { name := "test.async/DataValue"
      members :=
        [ { ordinal := 1, name := "bytes", type := .vector tyU8 (some 64) false (mkShape 16 8 0 64) },
          { ordinal := 2, name := "count", type := tyU64 } ]
      strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 80 true }
  let createDataReq : IrStruct :=
    { name := "test.async/CreateDataRequest"
      members :=
        [ { name := "token", type := tyEventPair, fieldShape := { offset := 0, padding := 4 } },
          { name := "value", type := .identifier dataValUnion.name false dataValUnion.shape,
            fieldShape := { offset := 8, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 24 8 1 80 true }
  let paddedStatsResp : IrStruct :=
    { name := "test.async/GetPaddedStatsResponse"
      members :=
        [ { name := "tag", type := tyU8, fieldShape := { offset := 0, padding := 3 } },
          { name := "count", type := tyU32, fieldShape := { offset := 4, padding := 0 } },
          { name := "code", type := tyU16, fieldShape := { offset := 8, padding := 6 } },
          { name := "label", type := tyStr32, fieldShape := { offset := 16, padding := 0 } },
          { name := "evt", type := tyBasicEvent, fieldShape := { offset := 32, padding := 4 } } ]
      resource := true, isAnonymous := true, shape := mkShape 40 8 1 32 true }
  let paddedEvtPayload : IrStruct :=
    { name := "test.async/OnPaddedEventPayload"
      members :=
        [ { name := "tag", type := tyU8, fieldShape := { offset := 0, padding := 3 } },
          { name := "count", type := tyU32, fieldShape := { offset := 4, padding := 0 } },
          { name := "label", type := tyStr32, fieldShape := { offset := 8, padding := 0 } },
          { name := "evt", type := tyBasicEvent, fieldShape := { offset := 24, padding := 4 } } ]
      resource := true, isAnonymous := true, shape := mkShape 32 8 1 32 true }
  let proto : IrProtocol :=
    { name := "test.async/Service"
      openness := "open"
      discoverableName := some "test.async.Service"
      methods :=
        [ { name := "Notify", ordinal := 0x1111222233334444, strict := true,
            hasRequest := true, requestPayload := some (.identifier notifyReq.name false notifyReq.shape),
            hasResponse := false, responsePayload := none },
          { name := "GetCounter", ordinal := 0x2222333344445555, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier counterResp.name false counterResp.shape) },
          { name := "EchoString", ordinal := 0x3333444455556666, strict := true,
            hasRequest := true, requestPayload := some (.identifier echoPayload.name false echoPayload.shape),
            hasResponse := true, responsePayload := some (.identifier echoPayload.name false echoPayload.shape) },
          { name := "OpenItem", ordinal := 0x4444555566667777, strict := false,
            hasRequest := true, requestPayload := some (.identifier openReq.name false openReq.shape),
            hasResponse := true, responsePayload := some (.identifier openResult.name false openResult.shape) },
          { name := "FlexPing", ordinal := 0x5555666677778888, strict := false,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier flexResult.name false flexResult.shape) },
          { name := "FetchNamedVmo", ordinal := 0x6666777788889999, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier namedVmoResp.name false namedVmoResp.shape) },
          { name := "BindEndpoints", ordinal := 0x777788889999aaaa, strict := true,
            hasRequest := true, requestPayload := some (.identifier bindReq.name false bindReq.shape),
            hasResponse := true, responsePayload := some (.identifier bindResp.name false bindResp.shape) },
          { name := "SendVectors", ordinal := 0x88889999aaaabbbb, strict := true,
            hasRequest := true, requestPayload := some (.identifier vecReq.name false vecReq.shape),
            hasResponse := true, responsePayload := some (.identifier vecResp.name false vecResp.shape) },
          { name := "ResolveCompound", ordinal := 0xaaaa111122223333, strict := false,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier compoundResult.name false compoundResult.shape) },
          { name := "CreateData", ordinal := 0xbbbb111122223333, strict := true,
            hasRequest := true, requestPayload := some (.identifier createDataReq.name false createDataReq.shape),
            hasResponse := false, responsePayload := none },
          { name := "GetPaddedStats", ordinal := 0xeeee111122223333, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier paddedStatsResp.name false paddedStatsResp.shape) },
          { name := "QueryInitTable", ordinal := 0xeeee222233334444, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier initInfoTable.name false initInfoTable.shape) },
          { name := "QueryDataUnion", ordinal := 0xeeee333344445555, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier dataValUnion.name false dataValUnion.shape) },
          { name := "OnChanged", ordinal := 0x9999aaaabbbbcccc, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier changedEvent.name false changedEvent.shape) },
          { name := "OnTableInit", ordinal := 0xcccc111122223333, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier initInfoTable.name false initInfoTable.shape) },
          { name := "OnUnionData", ordinal := 0xdddd111122223333, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier dataValUnion.name false dataValUnion.shape) },
          { name := "OnPaddedEvent", ordinal := 0xffff111122223334, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier paddedEvtPayload.name false paddedEvtPayload.shape) } ] }
  { name := "test.async"
    protocols := [proto]
    structs := [notifyReq, counterResp, echoPayload, openReq, openOk, flexOk, namedVmoResp, bindReq, bindResp, vecReq, vecResp, changedEvent, ctxStruct, compoundOk, createDataReq, paddedStatsResp, paddedEvtPayload]
    tables := [initInfoTable]
    unions := [openResult, flexResult, compoundResult, dataValUnion]
    enums := [itemErrEnum, modeEnum]
    bits := [permsBits] }

/-- Minimal one-way handle-free library for verifying zero unused imports via `Imports`. -/
def oneWayOnlyLib : IrLibrary :=
  let pingReq : IrStruct :=
    { name := "test.ping/PingRequest"
      members := [{ name := "seq", type := tyU32, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 4 4 0 0 }
  { name := "test.ping"
    protocols :=
      [ { name := "test.ping/Pinger"
          openness := "closed"
          methods :=
            [ { name := "Ping", ordinal := 0xabcdef0123456789, strict := true,
                hasRequest := true, requestPayload := some (.identifier pingReq.name false pingReq.shape),
                hasResponse := false, responsePayload := none } ] } ]
    structs := [pingReq], tables := [], unions := [], enums := [], bits := [] }

/-! ### Kernel-Verified Target-ABI & Safety Theorems -/

theorem hypothetical8ByteTarget_wellFormed :
    hypothetical8ByteTarget.isWellFormed = true := by decide

private def u64Plan : AsyncRespPlan :=
  .fields [{ fidlName := "value", ident := "value", offset := 0, ty := .prim .uint64 }] 8 24 0

private def errEnumU32Plan : AsyncRespPlan :=
  .resultUnion "ServiceOpenItemResult"
    [{ fidlName := "item_id", ident := "item_id", offset := 0, ty := .prim .uint32 }]
    true 4 (.enumTy "test.async/ItemError" "ItemError" .uint32 true) true 4 true 32 0

private def optStrPlan : AsyncRespPlan :=
  .fields [{ fidlName := "value", ident := "value", offset := 0, ty := .string (some 64) true }] 16 96 0

private def borrowHandlePlan : AsyncRespPlan :=
  .fields
    [ { fidlName := "name", ident := "name", offset := 0, ty := .string (some 32) false },
      { fidlName := "vmo", ident := "vmo", offset := 16, ty := .handle .vmo false } ]
    24 72 1

private def rawOkErrEnumPlan : AsyncRespPlan :=
  .resultUnionRawOk (.enumTy "test.async/ItemError" "ItemError" .uint32 true) true 4 true 112 0

private def vmoStatusResultPlan : AsyncRespPlan :=
  .resultUnion "FileGetBackingMemoryResult"
    [{ fidlName := "vmo", ident := "vmo", offset := 0, ty := .handle .vmo false }]
    true 4 (.prim .int32) true 4 false 32 1

private def smallTablePlan : AsyncRespPlan :=
  .fields
    [{ fidlName := "payload", ident := "payload", offset := 0,
       ty := .tableTy "fuchsia.logger/LogSinkOnInitRequest" "LogSinkOnInitRequest" false true 12 4 }]
    16 72 1

private def largeTablePlan : AsyncRespPlan :=
  .fields
    [{ fidlName := "payload", ident := "payload", offset := 0,
       ty := .tableTy "fuchsia.io/FileInfo" "FileInfo" true true 24 8 }]
    16 816 2

private def largeUnionPlan : AsyncRespPlan :=
  .fields
    [{ fidlName := "payload", ident := "payload", offset := 0,
       ty := .unionTy "fuchsia.io/Representation" "Representation" true true 48 8 }]
    16 832 8

theorem raw_ok_result_union_both_use_sret :
    respUsesSret TargetAbi.arm64 rawOkErrEnumPlan = true ∧
    respUsesSret hypothetical8ByteTarget rawOkErrEnumPlan = true := by decide

theorem vmo_status_result_arm64_no_sret_narrow8_sret :
    respResultBytes TargetAbi.arm64 vmoStatusResultPlan = 12 ∧
    respUsesSret TargetAbi.arm64 vmoStatusResultPlan = false ∧
    respUsesSret hypothetical8ByteTarget vmoStatusResultPlan = true := by decide

theorem small_table_resp_arm64_no_sret_narrow8_sret :
    respResultBytes TargetAbi.arm64 smallTablePlan = 16 ∧
    respUsesSret TargetAbi.arm64 smallTablePlan = false ∧
    respUsesSret hypothetical8ByteTarget smallTablePlan = true := by decide

theorem large_table_resp_both_use_sret :
    respUsesSret TargetAbi.arm64 largeTablePlan = true ∧
    respUsesSret hypothetical8ByteTarget largeTablePlan = true := by decide

theorem large_union_resp_both_use_sret :
    respUsesSret TargetAbi.arm64 largeUnionPlan = true ∧
    respUsesSret hypothetical8ByteTarget largeUnionPlan = true := by decide

theorem u64_resp_arm64_no_sret :
    respUsesSret TargetAbi.arm64 u64Plan = false := by decide

theorem u64_poll_arm64_uses_sret :
    pollRespResultBytes TargetAbi.arm64 u64Plan = 24 ∧
    pollRespUsesSret TargetAbi.arm64 u64Plan = true := by decide

theorem u64_resp_narrow8_uses_sret :
    respUsesSret hypothetical8ByteTarget u64Plan = true := by decide

theorem err_enum_u32_resp_arm64_no_sret :
    respUsesSret TargetAbi.arm64 errEnumU32Plan = false := by decide

theorem err_enum_u32_resp_narrow8_uses_sret :
    respUsesSret hypothetical8ByteTarget errEnumU32Plan = true := by decide

theorem string_resp_both_use_sret :
    respUsesSret TargetAbi.arm64 optStrPlan = true ∧
    respUsesSret hypothetical8ByteTarget optStrPlan = true := by decide

theorem borrow_handle_requires_caller_handles :
    borrowHandlePlan.needsRespHandles = true := by decide

private def manyOwnedHandlesPlan : AsyncRespPlan :=
  .fields
    ((List.range 9).map (fun i =>
      { fidlName := s!"h{i}", ident := s!"h{i}", offset := 4 * i, ty := .handle .vmo false }))
    36 56 9

theorem non_borrowing_over_max_stack_handles_requires_caller_handles :
    manyOwnedHandlesPlan.borrows = false ∧
    manyOwnedHandlesPlan.needsRespHandles = true := by decide

theorem stack_send_budget_differs_between_targets :
    fitsStackReq TargetAbi.arm64 96 = true ∧
    fitsStackReq hypothetical8ByteTarget 96 = false := by decide

/-- Collect all inherent method names emitted inside `impl ...AsyncProxy` blocks. -/
def collectImplFnNames (items : List RustItem) : List String :=
  items.flatMap (fun it =>
    match it with
    | .impl_ im =>
      if im.traitPath.isNone then
        im.items.filterMap (fun ii => match ii with | .fn_ f => some f.name | _ => none)
      else []
    | _ => [])

theorem arm64_vs_narrow8_emit_different_ast :
    let arm64Fns := collectImplFnNames
      (emitAsyncClientItems { target := TargetAbi.arm64, validatorCrate := "test_async_fidl" } sampleAsyncLib)
    let narrow8Fns := collectImplFnNames
      (emitAsyncClientItems { target := hypothetical8ByteTarget, validatorCrate := "test_async_fidl" } sampleAsyncLib)
    !arm64Fns.contains "get_counter_call" ∧
    narrow8Fns.contains "get_counter_call" ∧
    !arm64Fns.contains "open_item_call" ∧
    narrow8Fns.contains "open_item_call" ∧
    arm64Fns.contains "echo_string_into" ∧
    !narrow8Fns.contains "echo_string_into" := by
  decide

/-! ### Executable Unit, Real-IR & Host-Rust-Test Renderer -/

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def assertFalse (label : String) (ok : Bool) : IO Unit := do
  if ok then
    throw <| IO.userError s!"FAIL [{label}]: expected false"

private def resolveRunfile (p : String) : IO String := do
  if ← System.FilePath.pathExists p then pure p
  else match ← IO.getEnv "RUNFILES_DIR" with
    | some rf => pure s!"{rf}/_main/{p}"
    | none => pure p

private def loadRealIr (path : String) (depPaths : List String := []) : IO IrLibrary := do
  let text ← IO.FS.readFile (← resolveRunfile path)
  let j ← match Json.parse text with
    | .ok v => pure v
    | .error e => throw <| IO.userError s!"JSON parse failed for {path}: {e}"
  let baseLib ← match parseLibrary j with
    | .ok l => pure l
    | .error e => throw <| IO.userError s!"IR parse failed for {path}: {e}"
  let mut depLibs : List IrDepLibrary := []
  for dp in depPaths do
    let dText ← IO.FS.readFile (← resolveRunfile dp)
    let dj ← match Json.parse dText with
      | .ok v => pure v
      | .error e => throw <| IO.userError s!"JSON parse failed for {dp}: {e}"
    match parseLibrary dj with
    | .ok dl => depLibs := depLibs ++ [dl.toDep]
    | .error e => throw <| IO.userError s!"IR parse failed for {dp}: {e}"
  return { baseLib with deps := depLibs }

private def extractFnBlock (rs fnHeader : String) : String :=
  let after := ((rs.splitOn fnHeader).drop 1).headD ""
  (after.splitOn "\n    #[").headD after

private def testSampleSurfaceAndTargets : IO Unit := do
  let cfgArm64 : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "test_async_fidl" }
  let cfgNarrow8 : AsyncClientConfig :=
    { target := hypothetical8ByteTarget, validatorCrate := "test_async_fidl" }
  let cfgStandalone : AsyncClientConfig := { cfgArm64 with emitMarkers := true }
  let cfgEmbedded : AsyncClientConfig := { cfgArm64 with standaloneModule := false }
  let cfgOverride : AsyncClientConfig :=
    { cfgStandalone with discoverables := [("test.async/Service", "custom.override.Service")] }

  let modArm64 := emitAsyncClientModule cfgArm64 sampleAsyncLib
  let modNarrow8 := emitAsyncClientModule cfgNarrow8 sampleAsyncLib
  let rsArm64 := renderAsyncClientModule cfgArm64 sampleAsyncLib
  let rsNarrow8 := renderAsyncClientModule cfgNarrow8 sampleAsyncLib
  let rsStandalone := renderAsyncClientModule cfgStandalone sampleAsyncLib
  let rsEmbedded := renderAsyncClientModule cfgEmbedded sampleAsyncLib

  -- Layout validation + schema lowering succeeds fail-closed.
  match renderValidatedAsyncClientModule cfgArm64 sampleAsyncLib with
  | .ok vrs => assertTrue "validated.arm64_matches" (vrs == rsArm64)
  | .error e => throw <| IO.userError s!"FAIL [validated.arm64]: {e}"
  match renderValidatedAsyncClientModule cfgNarrow8 sampleAsyncLib with
  | .ok vrs => assertTrue "validated.narrow8_matches" (vrs == rsNarrow8)
  | .error e => throw <| IO.userError s!"FAIL [validated.narrow8]: {e}"

  -- Determinism & safety (both AST-level `itemsHaveUnsafe` and rendered text).
  assertTrue "determinism.arm64" (rsArm64 == renderAsyncClientModule cfgArm64 sampleAsyncLib)
  assertFalse "ast.arm64.no_unsafe" (itemsHaveUnsafe (emitAsyncClientItems cfgArm64 sampleAsyncLib))
  assertFalse "ast.narrow8.no_unsafe" (itemsHaveUnsafe (emitAsyncClientItems cfgNarrow8 sampleAsyncLib))
  assertTrue "arm64.forbid_unsafe" (containsSubstr rsArm64 "#![forbid(unsafe_code)]")
  assertFalse "arm64.no_channel_call" (containsSubstr rsArm64 "zx_channel_call")
  assertFalse "arm64.no_unsafe_block" (containsSubstr rsArm64 "unsafe {")

  -- B5: `impl AsyncProtocolMarker` is gated on `cfg.emitMarkers || !cfg.standaloneModule`,
  -- and shared support helpers are emitted unless `emitSharedHelpers := false`.
  assertFalse "B5.default_no_marker_struct" (containsSubstr rsArm64 "pub struct ServiceMarker;")
  assertFalse "B5.standalone_no_markers_omits_async_marker_impl"
    (containsSubstr rsArm64 "impl AsyncProtocolMarker for ServiceMarker")
  assertFalse "B5.embedded_no_marker_struct" (containsSubstr rsEmbedded "pub struct ServiceMarker;")
  assertTrue "B5.embedded_has_async_marker_impl"
    (containsSubstr rsEmbedded "impl AsyncProtocolMarker for ServiceMarker")
  assertTrue "B5.embedded_has_shared_helpers"
    (containsSubstr rsEmbedded "pub struct AsyncResponseFuture")
  let rsEmbeddedNoEnc := renderAsyncClientModule
    { cfgEmbedded with emitEncodedResponse := false } sampleAsyncLib
  assertFalse "B5.embedded_omits_encoded_resp_when_crate_supplies"
    (containsSubstr rsEmbeddedNoEnc "pub struct EncodedResponse")
  let rsNoHelpers := renderAsyncClientModule
    { cfgEmbedded with emitSharedHelpers := false } sampleAsyncLib
  assertFalse "B5.no_shared_helpers_when_disabled"
    (containsSubstr rsNoHelpers "pub struct AsyncResponseFuture")
  assertTrue "B5.standalone_has_marker_struct" (containsSubstr rsStandalone "pub struct ServiceMarker;")
  assertTrue "B5.standalone_has_async_marker_impl"
    (containsSubstr rsStandalone "impl AsyncProtocolMarker for ServiceMarker")
  assertTrue "B5.standalone_has_discoverable" (containsSubstr rsStandalone "impl DiscoverableProtocolMarker for ServiceMarker")
  assertTrue "B5.standalone_reads_ir_discoverable_name"
    (containsSubstr rsStandalone "pub const SERVICE_PROTOCOL_NAME: &str = \"test.async.Service\";")
  let rsOverride := renderAsyncClientModule cfgOverride sampleAsyncLib
  assertTrue "B5.discoverables_override_precedence"
    (containsSubstr rsOverride "pub const SERVICE_PROTOCOL_NAME: &str = \"custom.override.Service\";")

  -- Reserved local bindings in `asyncReservedParams` never shadow encoder/SRET/deadline locals.
  for reservedParam in ["out", "out_bytes", "out_handles", "ool", "hcount", "elems_start", "vi", "deadline"] do
    assertTrue s!"reserved.param_{reservedParam}"
      (asyncParamIdent reservedParam == s!"{reservedParam}_")

  -- `poll_get_counter` checks SRET on `Result<Option<u64>, Status>` (24B > 16B on arm64 -> `#[inline(always)]`),
  -- `get_counter` is an `#[inline(always)]` forwarder to `get_counter_with_deadline(ZX_TIME_INFINITE)`,
  -- and `get_counter_with_deadline` returns `Result<u64, Status>` (16B <= 16B on arm64 -> `#[inline(never)]`).
  assertTrue "sret.arm64.get_counter_inline_always"
    (containsSubstr rsArm64 "#[inline(always)]\n    pub fn get_counter(")
  assertTrue "sret.arm64.get_counter_with_deadline_inline_never"
    (containsSubstr rsArm64 "#[inline(never)]\n    pub fn get_counter_with_deadline(&mut self, deadline: ZxTime)")
  assertTrue "sret.arm64.get_counter_forwards_infinite"
    (containsSubstr (extractFnBlock rsArm64 "pub fn get_counter(") "self.get_counter_with_deadline(ZX_TIME_INFINITE)")
  assertTrue "sret.arm64.poll_get_counter_inline_always"
    (containsSubstr rsArm64 "#[inline(always)]\n    pub fn poll_get_counter(")

  -- Handle-bearing `poll_<method>` closes `resp_handles` via `close_handle_infos` on validation failure.
  let pollFetchVmo := extractFnBlock rsArm64 "pub fn poll_fetch_named_vmo"
  let pollBindEps := extractFnBlock rsArm64 "pub fn poll_bind_endpoints"
  let pollGetCounter := extractFnBlock rsArm64 "pub fn poll_get_counter"
  assertTrue "poll.caller_handles_closes_on_err"
    (containsSubstr pollFetchVmo "close_handle_infos(resp_handles);")
  assertTrue "poll.stack_handles_closes_on_err"
    (containsSubstr pollBindEps "close_handle_infos(&mut resp_handles);")
  assertFalse "poll.no_handles_no_close_call"
    (containsSubstr pollGetCounter "close_handle_infos")

  -- B1: canonical `from_raw` / `from_raw_allow_unknown` / `from_bits_retain` (zero `from_primitive`).
  assertFalse "B1.no_from_primitive" (containsSubstr rsArm64 "from_primitive")
  assertTrue "B1.has_item_err_from_raw" (containsSubstr rsArm64 "ItemError::from_raw(")
  assertTrue "B1.has_mode_from_raw_allow_unknown" (containsSubstr rsArm64 "Mode::from_raw_allow_unknown(")
  assertTrue "B1.has_perms_from_bits_retain" (containsSubstr rsArm64 "Perms::from_bits_retain(")

  -- B2: generic `Handle` uses `Handle::try_from`, never `Handle::from` (excluding `NullableHandle::from`).
  assertFalse "B2.no_handle_from" (containsSubstr (rsArm64.replace "NullableHandle::from(" "") "Handle::from(")
  assertTrue "B2.has_handle_try_from" (containsSubstr rsArm64 "Handle::try_from(")
  assertTrue "B2.has_client_end_new" (containsSubstr rsArm64 "ClientEnd::new(")
  assertTrue "B2.has_server_end_param" (containsSubstr rsArm64 "ServerEnd<ServiceMarker>")

  -- B3: borrow+handle response (`FetchNamedVmo`) takes caller `resp_handles: &'a mut [HandleInfo]`.
  assertTrue "B3.proxy_takes_resp_handles_a" (containsSubstr rsArm64 "resp_handles: &'a mut [HandleInfo]")
  assertTrue "B3.split_decode_fn_a" (containsSubstr rsArm64 "pub fn decode_fetch_named_vmo_response<'a>(")
  assertTrue "B3.split_decode_takes_handles_a" (containsSubstr rsArm64 "handles: &'a mut [HandleInfo]")

  -- B4: vector request uses `write_vec`/`write_str_vec`; vector response falls back to `EncodedResponse<'a>`.
  assertTrue "B4.req_write_vec" (containsSubstr rsArm64 "cur.write_vec(")
  assertTrue "B4.req_write_str_vec" (containsSubstr rsArm64 "cur.write_str_vec(")
  assertTrue "B4.resp_vec_raw" (containsSubstr rsArm64 "pub fn decode_send_vectors_response<'a>(msg: &'a [u8]) -> Result<EncodedResponse<'a>, Status>")

  -- N1: flexible non-error `[1, 3]` method decodes typed `(Mode, Perms)`.
  assertTrue "N1.flex_ping_typed" (containsSubstr rsArm64 "pub fn flex_ping(&mut self) -> Result<(Mode, Perms), Status>")

  -- P3e: error-syntax result union with compound/raw Ok arm (`ResolveCompound`):
  -- split decoder returns `Result<Result<EncodedResponse<'a>, ItemError>, Status>` while
  -- proxy method keeps `Result<EncodedResponse<'a>, Status>` and `Server` keeps alias ownership.
  assertTrue "P3e.decode_raw_ok_result_union"
    (containsSubstr rsArm64 "pub fn decode_resolve_compound_response<'a>(\n        msg: &'a [u8],\n    ) -> Result<Result<EncodedResponse<'a>, ItemError>, Status>" ||
     containsSubstr rsArm64 "pub fn decode_resolve_compound_response<'a>(msg: &'a [u8]) -> Result<Result<EncodedResponse<'a>, ItemError>, Status>")
  assertTrue "P3e.proxy_raw_ok_keeps_encoded"
    (containsSubstr rsArm64 "pub fn resolve_compound<'a>(\n        &mut self,\n        resp_buf: &'a mut [u8],\n    ) -> Result<EncodedResponse<'a>, Status>" ||
     containsSubstr rsArm64 "pub fn resolve_compound<'a>(&mut self, resp_buf: &'a mut [u8]) -> Result<EncodedResponse<'a>, Status>")
  assertFalse "P3e.no_raw_ok_result_alias" (containsSubstr rsArm64 "pub type ServiceResolveCompoundResult")

  -- P3e: table-payload event (`OnTableInit`) decodes typed `Result<InitInfo, Status>` via
  -- `DecodeCursor::new(msg, handles, 32)` + `InitInfo::decode_into`, `#[inline(never)]` on arm64
  -- (<= 16B) and `#[inline(always)]` on narrow8 (> 8B), with zero `*Result` alias conflicts.
  assertTrue "P3e.arm64.table_event_inline_never"
    (containsSubstr rsArm64 "#[inline(never)]\n    pub fn decode_on_table_init_event(")
  assertTrue "P3e.narrow8.table_event_inline_always"
    (containsSubstr rsNarrow8 "#[inline(always)]\n    pub fn decode_on_table_init_event(")
  assertTrue "P3e.table_event_ret_ty"
    (containsSubstr rsArm64 "-> Result<InitInfo, Status>")
  assertTrue "P3e.table_event_decode_into"
    (containsSubstr rsArm64 "InitInfo::decode_into(&mut cur, 16, &mut v_payload)")
  assertFalse "P3e.table_event_no_result_alias"
    (containsSubstr rsArm64 "pub type ServiceOnTableInitResult")

  -- P3e: non-result union event (`OnUnionData`) decodes typed `Result<DataValue<'a>, Status>`
  -- via `DecodeCursor::new(msg, &mut [], 32)` + `DataValue::decode_at(&mut cur, 16)`,
  -- `#[inline(always)]` on both targets (> 16B).
  assertTrue "P3e.arm64.union_event_inline_always"
    (containsSubstr rsArm64 "#[inline(always)]\n    pub fn decode_on_union_data_event<'a>(")
  assertTrue "P3e.union_event_ret_ty"
    (containsSubstr rsArm64 "-> Result<DataValue<'a>, Status>")
  assertTrue "P3e.union_event_decode_at"
    (containsSubstr rsArm64 "DataValue::decode_at(&mut cur, 16)")
  assertFalse "P3e.union_event_no_result_alias"
    (containsSubstr rsArm64 "pub type ServiceOnUnionDataResult")

  assertTrue "empty_resp.stackRespBytes_ge_24" (AsyncRespPlan.empty.stackRespBytes == 24)
  assertTrue "small_fields_resp.stackRespBytes_ge_24"
    ((AsyncRespPlan.fields [] 0 16 0).stackRespBytes == 24)
  assertTrue "large_handles.needsReqHandlesBuf" (needsReqHandlesBuf 64)
  assertTrue "small_handles.no_needsReqHandlesBuf" (!needsReqHandlesBuf 8)

  -- P3e: union request field (`CreateData`) encodes typed `DataValue<'_>` via `value.encode_at(`.
  assertTrue "P3e.union_req_param" (containsSubstr rsArm64 "value: DataValue<'_>,")
  assertTrue "P3e.union_req_encode_at" (containsSubstr rsArm64 "value.encode_at(")
  assertFalse "P3e.union_req_no_encoded_fallback" (containsSubstr rsArm64 "fn create_data_encoded")

  -- Target-ABI return-slot & stack-budget divergence checks.
  assertFalse "abi.arm64.get_counter_no_call" (containsSubstr rsArm64 "fn get_counter_call(")
  assertTrue "abi.narrow8.get_counter_has_call" (containsSubstr rsNarrow8 "fn get_counter_call(")
  assertFalse "abi.arm64.open_item_no_call" (containsSubstr rsArm64 "fn open_item_into_call(")
  assertTrue "abi.narrow8.open_item_has_call" (containsSubstr rsNarrow8 "fn open_item_call(")
  assertTrue "abi.arm64.echo_has_into" (containsSubstr rsArm64 "pub fn echo_string_into<'a>(")
  assertFalse "abi.narrow8.echo_no_into" (containsSubstr rsNarrow8 "pub fn echo_string_into")

  -- AsyncResponseFuture and <Proto>AsyncProxy use `#[curry::opaque]` (+ `#[owned]` on
  -- `client: AsyncClient`), with zero manual `impl Drop` / `sealed_drop` boilerplate,
  -- and AsyncResponseFuture must not derive `Debug` (`PendingCall` does not implement `Debug`).
  assertTrue "future.curry_opaque"
    (containsSubstr rsArm64 "#[curry::opaque]\n#[repr(transparent)]\n#[derive(Copy, Clone, PartialEq, Eq)]\npub struct AsyncResponseFuture")
  assertTrue "proxy.curry_opaque"
    (containsSubstr rsArm64 "#[curry::opaque(align = 4)]\n#[repr(transparent)]\npub struct ServiceAsyncProxy {\n    #[owned]\n    client: AsyncClient,\n}")
  assertFalse "proxy.no_manual_drop" (containsSubstr rsArm64 "impl Drop for ServiceAsyncProxy")
  assertFalse "proxy.no_manual_sealed_drop" (containsSubstr rsArm64 "fn sealed_drop(")
  assertTrue "proxy.default_impl" (containsSubstr rsArm64 "impl Default for ServiceAsyncProxy")
  assertFalse "future.no_debug_in_derive" (containsSubstr rsArm64 "Debug, PartialEq")

  -- Auto-derived imports.
  let planArm64 := deriveImportPlan modArm64
  let planNarrow8 := deriveImportPlan modNarrow8
  assertTrue "imports.EncodeCursor" (planArm64.isImported (RustPath.ext ["vx_fidl_codec", "enc"] "EncodeCursor"))
  assertTrue "imports.DecodeCursor" (planArm64.isImported (RustPath.ext ["vx_fidl_codec", "view"] "DecodeCursor"))
  assertTrue "imports.Handle" (planArm64.isImported (RustPath.ext ["vx_zx"] "Handle"))
  assertTrue "imports.Vmo" (planArm64.isImported (RustPath.ext ["vx_zx"] "Vmo"))
  assertTrue "imports.EventPair" (planArm64.isImported (RustPath.ext ["vx_zx"] "EventPair"))
  assertTrue "imports.narrow8.ReplyLen" (planNarrow8.isImported (RustPath.ext ["vx_fidl_async_client"] "ReplyLen"))

private def testAutoImportsMinimalOneWay : IO Unit := do
  let cfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "ping_fidl", emitMarkers := true }
  let modPing := emitAsyncClientModule cfg oneWayOnlyLib
  let plan := deriveImportPlan modPing
  let rs := renderAsyncClientModule cfg oneWayOnlyLib
  assertTrue "oneway.EncodeCursor" (plan.isImported (RustPath.ext ["vx_fidl_codec", "enc"] "EncodeCursor"))
  assertFalse "oneway.no_DecodeCursor" (plan.isImported (RustPath.ext ["vx_fidl_codec", "view"] "DecodeCursor"))
  assertFalse "oneway.no_PendingCall" (plan.isImported (RustPath.ext ["vx_fidl_async_client"] "PendingCall"))
  assertFalse "oneway.no_HandleInfo" (plan.isImported (RustPath.ext ["vx_zx"] "HandleInfo"))
  assertFalse "oneway.no_AsyncResponseFuture" (containsSubstr rs "AsyncResponseFuture")
  assertFalse "oneway.non_discoverable_omits_marker_impl"
    (containsSubstr rs "impl DiscoverableProtocolMarker")
  match renderValidatedAsyncClientModule cfg oneWayOnlyLib with
  | .ok vrs => assertTrue "validated.oneway" (vrs == rs)
  | .error e => throw <| IO.userError s!"FAIL [validated.oneway]: {e}"

/-- Regression test for >8-deep non-borrowing types: `AsyncClient` (`codecFuel = 32`) agrees
    with `Types` (`typeFuel = 32`) that a 10-level deep fixed-array/struct hierarchy inside a
    table or union does NOT borrow lifetime `'a`. -/
private def testDeepBorrowsFuelAgreement : IO Unit := do
  let leaf : IrStruct :=
    { name := "test.deep/Leaf"
      members := [{ name := "v", type := tyU32, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := false, shape := mkShape 4 4 0 0 }
  let nestArray (depth : Nat) (base : IrType) : IrType :=
    (List.range depth).foldl (fun acc _ => .array acc 1 (mkShape 4 4 0 0)) base
  let deep10Ty := nestArray 10 (.identifier leaf.name false leaf.shape)
  let deepTable : IrTable :=
    { name := "test.deep/DeepTable"
      members := [{ ordinal := 1, name := "item", type := deep10Ty }]
      strict := false, resource := false, shape := mkShape 16 8 0 16 }
  let deepUnion : IrUnion :=
    { name := "test.deep/DeepUnion"
      members := [{ ordinal := 1, name := "item", type := deep10Ty }]
      strict := true, resource := false, isResult := false, shape := mkShape 16 8 0 0 }
  let deepReq : IrStruct :=
    { name := "test.deep/SendUnionReq"
      members := [{ name := "u", type := .identifier deepUnion.name false deepUnion.shape,
                    fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 0 }
  let deepLib : IrLibrary :=
    { name := "test.deep"
      protocols :=
        [{ name := "test.deep/Svc"
           openness := "closed"
           methods :=
             [ { name := "CheckTable", ordinal := 0x1111, strict := true,
                 hasRequest := true, requestPayload := some (.identifier deepTable.name false deepTable.shape),
                 hasResponse := true, responsePayload := some (.identifier deepTable.name false deepTable.shape) },
               { name := "CheckUnion", ordinal := 0x2222, strict := true,
                 hasRequest := true, requestPayload := some (.identifier deepReq.name false deepReq.shape),
                 hasResponse := true, responsePayload := some (.identifier deepUnion.name false deepUnion.shape) } ] }]
      structs := [leaf, deepReq]
      tables := [deepTable]
      unions := [deepUnion]
      enums := [], bits := [] }
  let rs := renderAsyncClientModule { target := TargetAbi.arm64, validatorCrate := "deep_fidl" } deepLib
  assertFalse "deep10.no_table_lifetime" (containsSubstr rs "DeepTable<")
  assertFalse "deep10.no_union_lifetime" (containsSubstr rs "DeepUnion<")
  assertTrue "deep10.table_ret_no_lt" (containsSubstr rs "Result<DeepTable, Status>")
  assertTrue "deep10.union_ret_no_lt" (containsSubstr rs "Result<DeepUnion, Status>")

private def testRealProtocolIrs (echoPath ioPath : String) (ioDeps : List String := []) : IO Unit := do
  -- 1. Real `echo.fidl.json` (`discoverables := []` reads `IrProtocol.discoverableName` directly).
  let echoLib ← loadRealIr echoPath
  let echoCfgA : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "echo_fidl", emitMarkers := true }
  let echoCfgN : AsyncClientConfig := { echoCfgA with target := hypothetical8ByteTarget }
  let echoRsA ← match renderValidatedAsyncClientModule echoCfgA echoLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real echo arm64]: {e}"
  let echoRsN ← match renderValidatedAsyncClientModule echoCfgN echoLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real echo narrow8]: {e}"
  assertTrue "real_echo.marker" (containsSubstr echoRsA "pub struct EchoMarker;")
  assertTrue "real_echo.discoverable" (containsSubstr echoRsA "fidl.examples.routing.echo.Echo")
  assertTrue "real_echo.discoverable_impl"
    (containsSubstr echoRsA "impl DiscoverableProtocolMarker for EchoMarker")
  assertTrue "real_echo.proxy" (containsSubstr echoRsA "pub struct EchoAsyncProxy")
  assertTrue "real_echo.method" (containsSubstr echoRsA "pub fn echo_string<'a>(")
  assertTrue "real_echo.start" (containsSubstr echoRsA "pub fn start_echo_string(")
  assertTrue "real_echo.poll" (containsSubstr echoRsA "pub fn poll_echo_string<'a>(")
  assertTrue "real_echo.decode" (containsSubstr echoRsA "pub fn decode_echo_string_response<'a>(")
  assertTrue "real_echo.arm64_stack_wrap" (containsSubstr echoRsA "pub fn echo_string_into<'a>(")
  assertFalse "real_echo.narrow8_no_stack_wrap" (containsSubstr echoRsN "pub fn echo_string_into")
  assertFalse "real_echo.no_unsafe" (itemsHaveUnsafe (emitAsyncClientItems echoCfgA echoLib))

  -- 2. Real `fuchsia_io.fidl.json`.
  let ioLib ← loadRealIr ioPath ioDeps
  let ioCfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_io_fidl", standaloneModule := false }
  let ioStandaloneNoMarkersCfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_io_fidl" }
  let ioRs ← match renderValidatedAsyncClientModule ioCfg ioLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.io]: {e}"
  let ioStandaloneRs ← match renderValidatedAsyncClientModule ioStandaloneNoMarkersCfg ioLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.io standalone]: {e}"
  assertTrue "real_io.has_directory_proxy" (containsSubstr ioRs "pub struct DirectoryAsyncProxy")
  assertTrue "real_io.typed_directory_send_open" (containsSubstr ioRs "pub fn send_open(")
  assertTrue "real_io.typed_directory_open_options" (containsSubstr ioRs "options: &Options<'_>")
  assertFalse "real_io.no_directory_open_encoded" (containsSubstr ioRs "fn open_encoded")
  assertTrue "real_io.has_async_marker" (containsSubstr ioRs "impl AsyncProtocolMarker for DirectoryMarker")
  assertFalse "real_io.standalone_no_markers_omits_async_marker"
    (containsSubstr ioStandaloneRs "impl AsyncProtocolMarker for DirectoryMarker")
  assertFalse "real_io.no_from_primitive" (containsSubstr ioRs "from_primitive")
  assertFalse "real_io.no_handle_from" (containsSubstr (ioRs.replace "NullableHandle::from(" "") "Handle::from(")
  assertFalse "real_io.no_unsafe" (itemsHaveUnsafe (emitAsyncClientItems ioCfg ioLib))

private def testRealPkgResolverAndIoFileIrs (pkgPath ioFilePath : String) : IO Unit := do
  -- 3. Real `fuchsia.pkg.resolver.fidl.json` (`PackageResolver.Resolve`).
  let pkgLib ← loadRealIr pkgPath
  let pkgCfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_pkg_resolver_fidl" }
  let pkgRs ← match renderValidatedAsyncClientModule pkgCfg pkgLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.pkg.resolver]: {e}"
  assertTrue "real_pkg.proxy" (containsSubstr pkgRs "pub struct PackageResolverAsyncProxy")
  assertTrue "real_pkg.decode_result_union"
    (containsSubstr pkgRs "Result<Result<EncodedResponse<'a>, ResolveError>, Status>")
  assertTrue "real_pkg.decode_err_from_raw" (containsSubstr pkgRs "ResolveError::from_raw(")
  assertTrue "real_pkg.proxy_resolve_encoded"
    (containsSubstr pkgRs "-> Result<EncodedResponse<'a>, Status>")
  assertFalse "real_pkg.no_server_alias_clash"
    (containsSubstr pkgRs "pub type PackageResolverResolveResult")
  assertFalse "real_pkg.no_unsafe" (itemsHaveUnsafe (emitAsyncClientItems pkgCfg pkgLib))

  -- 4. Real `fuchsia.io.file.fidl.json` (`File.GetBackingMemory`, 12B return <= 16B on arm64).
  let ioFileLib ← loadRealIr ioFilePath
  let ioFileCfgA : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_io_file_fidl" }
  let ioFileCfgN : AsyncClientConfig := { ioFileCfgA with target := hypothetical8ByteTarget }
  let ioFileRsA ← match renderValidatedAsyncClientModule ioFileCfgA ioFileLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.io.file arm64]: {e}"
  let ioFileRsN ← match renderValidatedAsyncClientModule ioFileCfgN ioFileLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.io.file narrow8]: {e}"
  assertTrue "real_io_file.proxy" (containsSubstr ioFileRsA "pub struct FileAsyncProxy")
  assertTrue "real_io_file.result_alias"
    (containsSubstr ioFileRsA "pub type FileGetBackingMemoryResult = Result<Vmo, Status>;")
  assertTrue "real_io_file.arm64_out_of_line_get_backing_memory"
    (containsSubstr ioFileRsA "pub fn get_backing_memory(\n        &mut self,\n        flags: VmoFlags,\n    ) -> Result<FileGetBackingMemoryResult, Status>" ||
     containsSubstr ioFileRsA "pub fn get_backing_memory(&mut self, flags: VmoFlags) -> Result<FileGetBackingMemoryResult, Status>")
  assertFalse "real_io_file.arm64_no_sret_call" (containsSubstr ioFileRsA "fn get_backing_memory_call(")
  assertTrue "real_io_file.narrow8_uses_sret_call" (containsSubstr ioFileRsN "fn get_backing_memory_call(")
  assertFalse "real_io_file.no_unsafe" (itemsHaveUnsafe (emitAsyncClientItems ioFileCfgA ioFileLib))

private def testRealBootAndInspectIrs (bootPath inspectPath memPath : String) : IO Unit := do
  -- 5. Real `fuchsia.boot.fidl.json` (`Arguments.GetBools` structVec + `GetStrings` OptStringVec + `pub use` vec_views).
  let bootLib ← loadRealIr bootPath
  let bootCfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_boot_fidl" }
  let bootRs ← match renderValidatedAsyncClientModule bootCfg bootLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.boot]: {e}"
  assertTrue "real_boot.pub_use_vec_views"
    (containsSubstr bootRs "pub use vx_fidl_codec::vec_views::{BoolVec, OptStringVec};")
  assertTrue "real_boot.get_bools_typed"
    (containsSubstr bootRs "keys: &[BoolPair<'_>],")
  assertTrue "real_boot.get_bools_ret"
    (containsSubstr bootRs "-> Result<BoolVec<'a>, Status>")
  assertFalse "real_boot.no_get_bools_encoded"
    (containsSubstr bootRs "fn get_bools_encoded")
  assertTrue "real_boot.get_strings_ret"
    (containsSubstr bootRs "-> Result<OptStringVec<'a>, Status>")
  assertFalse "real_boot.no_unsafe"
    (itemsHaveUnsafe (emitAsyncClientItems bootCfg bootLib))

  -- 6. Real `fuchsia.inspect.fidl.json` (`InspectSink` resource-table one-way + `TreeNameIterator.GetNext` StringVec).
  let insLib0 ← loadRealIr inspectPath
  let memLib ← loadRealIr memPath
  let insLib := { insLib0 with deps := [memLib.toDep] }
  let insCfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_inspect_fidl" }
  let insRs ← match renderValidatedAsyncClientModule insCfg insLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.inspect]: {e}"
  assertTrue "real_inspect.encode_publish"
    (containsSubstr insRs "pub fn encode_publish_request_into(")
  assertTrue "real_inspect.send_publish"
    (containsSubstr insRs "pub fn send_publish(")
  assertTrue "real_inspect.proxy_publish"
    (containsSubstr insRs "pub fn publish(")
  assertTrue "real_inspect.publish_payload_ty"
    (containsSubstr insRs "payload: InspectSinkPublishRequest<'_>,")
  assertTrue "real_inspect.fetch_escrow_no_lt"
    (containsSubstr insRs "payload: InspectSinkFetchEscrowRequest,")
  assertTrue "real_inspect.tree_iter_string_vec"
    (containsSubstr insRs "-> Result<StringVec<'a>, Status>")
  assertTrue "real_inspect.pub_use_string_vec"
    (containsSubstr insRs "pub use vx_fidl_codec::vec_views::StringVec;")
  assertFalse "real_inspect.no_unsafe"
    (itemsHaveUnsafe (emitAsyncClientItems insCfg insLib))

private def testRealLoggerAndRuntimeIrs (loggerPath diagTypesPath runtimePath : String) : IO Unit := do
  -- 7. Real `fuchsia.logger.fidl.json` (`LogSink.OnInit` table-payload event -> `Result<LogSinkOnInitRequest, Status>`).
  let logLib0 ← loadRealIr loggerPath
  let diagLib ← loadRealIr diagTypesPath
  let logLib := { logLib0 with deps := [diagLib.toDep] }
  let onInitTable? := logLib.lookup "fuchsia.logger/LogSinkOnInitRequest"
  match onInitTable? with
  | some (.table tb) =>
    assertTrue "real_logger.on_init_has_buffer" (tb.members.any (·.name == "buffer"))
    assertTrue "real_logger.on_init_has_interest" (tb.members.any (·.name == "interest"))
  | _ => throw <| IO.userError "FAIL [real_logger.on_init_table_decl]: expected table decl"
  let logCfgA : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_logger_fidl" }
  let logCfgN : AsyncClientConfig := { logCfgA with target := hypothetical8ByteTarget }
  let logRsA ← match renderValidatedAsyncClientModule logCfgA logLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.logger arm64]: {e}"
  let logRsN ← match renderValidatedAsyncClientModule logCfgN logLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.logger narrow8]: {e}"
  assertTrue "real_logger.proxy" (containsSubstr logRsA "pub struct LogSinkAsyncProxy")
  assertTrue "real_logger.arm64_inline_never"
    (containsSubstr logRsA "#[inline(never)]\n    pub fn decode_on_init_event(")
  assertTrue "real_logger.narrow8_inline_always"
    (containsSubstr logRsN "#[inline(always)]\n    pub fn decode_on_init_event(")
  assertTrue "real_logger.decode_on_init_sig"
    (containsSubstr logRsA "msg: &[u8],\n        handles: &mut [HandleInfo],\n    ) -> Result<LogSinkOnInitRequest, Status>" ||
     containsSubstr logRsA "decode_on_init_event(msg: &[u8], handles: &mut [HandleInfo]) -> Result<LogSinkOnInitRequest, Status>")
  assertTrue "real_logger.decode_cursor_32"
    (containsSubstr logRsA "DecodeCursor::new(msg, handles, 32)")
  assertTrue "real_logger.decode_into"
    (containsSubstr logRsA "LogSinkOnInitRequest::decode_into(&mut cur, 16, &mut v_payload)")
  assertFalse "real_logger.no_on_init_result_alias"
    (containsSubstr logRsA "pub type LogSinkOnInitResult")
  assertFalse "real_logger.no_wait_interest_result_alias"
    (containsSubstr logRsA "pub type LogSinkWaitForInterestChangeResult")
  assertFalse "real_logger.no_unsafe"
    (itemsHaveUnsafe (emitAsyncClientItems logCfgA logLib))

  -- 8. Real `fuchsia.component.runtime.fidl.json` (`Capabilities.DataCreate` union request field `Data<'_>`).
  let rtLib ← loadRealIr runtimePath
  let rtCfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "fuchsia_component_runtime_fidl" }
  let rtRs ← match renderValidatedAsyncClientModule rtCfg rtLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.component.runtime]: {e}"
  assertTrue "real_runtime.proxy" (containsSubstr rtRs "pub struct CapabilitiesAsyncProxy")
  assertTrue "real_runtime.data_create_fn" (containsSubstr rtRs "pub fn data_create(")
  assertTrue "real_runtime.data_create_union_param" (containsSubstr rtRs "data: Data<'_>,")
  assertTrue "real_runtime.data_create_ret"
    (containsSubstr rtRs "-> Result<CapabilitiesDataCreateResult, Status>")
  assertTrue "real_runtime.data_encode_at" (containsSubstr rtRs "data.encode_at(")
  assertFalse "real_runtime.no_data_create_encoded" (containsSubstr rtRs "fn data_create_encoded")
  assertFalse "real_runtime.no_unsafe" (itemsHaveUnsafe (emitAsyncClientItems rtCfg rtLib))

/-- Render an embedded `#[forbid(unsafe_code)] pub mod <modName>` wrapping `lib`'s generated
    `AsyncClient` items plus `preludeRust` (validator stub, `Types`-owned markers/enums/bits)
    so `rustc --edition 2024 -D warnings` compiles the real generated code against the real SDK. -/
private def renderSubmoduleForCompileTest (modName : String) (cfg : AsyncClientConfig)
    (lib : IrLibrary) (preludeRust : String) : String :=
  let subCfg := { cfg with standaloneModule := false }
  let m : RustModule :=
    { explicitUses :=
        [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
          { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] } ]
      items := emitAsyncClientItems subCfg lib }
  let body := renderModule m subCfg.lineWidth
  s!"#[forbid(unsafe_code)]\npub mod {modName} \{\n{preludeRust}\n{body}\n}\n"

/-- Emit a complete host Rust `--test` crate compiling the real `echo.fidl.json` standalone
    output plus `sampleAsyncLib` (both `TargetAbi.arm64` and `hypothetical8ByteTarget`, unified
    `emitMarkers := false` mode) against the real `vx_fidl_codec` & `vx_fidl_async_client`. -/
def renderHostCompileTestRust (echoPath : String) : IO String := do
  let echoLib ← loadRealIr echoPath
  let echoCfg : AsyncClientConfig :=
    { target := TargetAbi.arm64, validatorCrate := "echo_fidl", emitMarkers := true }
  let echoOrd := echoLib.protocols.head!.methods.head!.ordinal
  let echoPrelude := String.intercalate "\n"
    [ "    pub mod wire {",
      s!"        pub const ECHO_ECHO_STRING_ORDINAL: u64 = 0x{String.ofList (Nat.toDigits 16 echoOrd)};",
      "        pub fn validate_response(bytes: &[u8], _handles: &[vx_zx::HandleInfo]) -> Option<u32> {",
      "            vx_fidl_codec::view::u32_at(bytes, 0)",
      "        }",
      "    }" ]
  let servicePrelude := String.intercalate "\n"
    [ "    pub mod wire {",
      "        pub const SERVICE_NOTIFY_ORDINAL: u64 = 0x1111222233334444;",
      "        pub const SERVICE_GET_COUNTER_ORDINAL: u64 = 0x2222333344445555;",
      "        pub const SERVICE_ECHO_STRING_ORDINAL: u64 = 0x3333444455556666;",
      "        pub const SERVICE_OPEN_ITEM_ORDINAL: u64 = 0x4444555566667777;",
      "        pub const SERVICE_FLEX_PING_ORDINAL: u64 = 0x5555666677778888;",
      "        pub const SERVICE_FETCH_NAMED_VMO_ORDINAL: u64 = 0x6666777788889999;",
      "        pub const SERVICE_BIND_ENDPOINTS_ORDINAL: u64 = 0x777788889999aaaa;",
      "        pub const SERVICE_SEND_VECTORS_ORDINAL: u64 = 0x88889999aaaabbbb;",
      "        pub const SERVICE_RESOLVE_COMPOUND_ORDINAL: u64 = 0xaaaa111122223333;",
      "        pub const SERVICE_CREATE_DATA_ORDINAL: u64 = 0xbbbb111122223333;",
      "        pub const SERVICE_GET_PADDED_STATS_ORDINAL: u64 = 0xeeee111122223333;",
      "        pub const SERVICE_QUERY_INIT_TABLE_ORDINAL: u64 = 0xeeee222233334444;",
      "        pub const SERVICE_QUERY_DATA_UNION_ORDINAL: u64 = 0xeeee333344445555;",
      "        pub const SERVICE_ON_CHANGED_ORDINAL: u64 = 0x9999aaaabbbbcccc;",
      "        pub const SERVICE_ON_TABLE_INIT_ORDINAL: u64 = 0xcccc111122223333;",
      "        pub const SERVICE_ON_UNION_DATA_ORDINAL: u64 = 0xdddd111122223333;",
      "        pub const SERVICE_ON_PADDED_EVENT_ORDINAL: u64 = 0xffff111122223334;",
      "        pub fn validate_response(bytes: &[u8], _handles: &[vx_zx::HandleInfo]) -> Option<u32> {",
      "            if vx_fidl_codec::view::u64_at(bytes, 8) == Some(SERVICE_FETCH_NAMED_VMO_ORDINAL) && bytes.len() < 40 {",
      "                return None;",
      "            }",
      "            vx_fidl_codec::view::u32_at(bytes, 0)",
      "        }",
      "    }",
      "    #[derive(Copy, Clone)]",
      "    pub struct ServiceMarker;",
      "    impl vx_fidl::endpoints::ProtocolMarker for ServiceMarker {",
      "        type SynchronousProxy = vx_fidl_async_client::NoSyncProxy;",
      "        const DEBUG_NAME: &'static str = \"test.async.Service\";",
      "    }",
      "    #[derive(Copy, Clone, Debug, PartialEq, Eq)]",
      "    #[repr(u32)]",
      "    pub enum ItemError { NotFound = 1, Denied = 2 }",
      "    impl ItemError {",
      "        pub const fn from_raw(v: u32) -> Option<Self> {",
      "            match v { 1 => Some(Self::NotFound), 2 => Some(Self::Denied), _ => None }",
      "        }",
      "        pub const fn into_raw(self) -> u32 { self as u32 }",
      "    }",
      "    #[derive(Copy, Clone, Debug, PartialEq, Eq)]",
      "    #[repr(transparent)]",
      "    pub struct Mode(pub u32);",
      "    impl Mode {",
      "        pub const fn from_raw_allow_unknown(v: u32) -> Self { Self(v) }",
      "        pub const fn into_raw(self) -> u32 { self.0 }",
      "    }",
      "    #[derive(Copy, Clone, Debug, PartialEq, Eq)]",
      "    #[repr(transparent)]",
      "    pub struct Perms(pub u32);",
      "    impl Perms {",
      "        pub const fn from_bits_retain(v: u32) -> Self { Self(v) }",
      "    }",
      "    pub struct InitInfo {",
      "        pub buffer: Option<vx_zx::Iob>,",
      "        pub level: Option<u8>,",
      "    }",
      "    impl InitInfo {",
      "        pub const EMPTY: Self = Self { buffer: None, level: None };",
      "        pub(crate) fn decode_into(cur: &mut vx_fidl_codec::view::DecodeCursor<'_>, off: usize, out: &mut Self) -> Option<()> {",
      "            let envs_start = cur.ool();",
      "            let mut next_ool = envs_start;",
      "            let eb = vx_fidl_codec::view::vec_bytes_present(cur.msg(), off, &mut next_ool, 8, u32::MAX as usize)?;",
      "            let max_ord = eb.len() / 8;",
      "            let msg = cur.msg();",
      "            let rem_len = cur.handles_remaining();",
      "            let rem = cur.take_handle_slice(rem_len)?;",
      "            *cur = vx_fidl_codec::view::DecodeCursor::new(msg, rem, next_ool)?;",
      "            let mut ord: usize = 1;",
      "            while ord <= max_ord {",
      "                let eoff = envs_start + (ord - 1) * 8;",
      "                let env = cur.table_envelope(eoff)?;",
      "                if !env.is_zero() {",
      "                    if ord == 1 {",
      "                        if !env.is_inline() { return None; }",
      "                        let h = cur.take_handle_checked(eoff, vx_zx::ObjectType::IOB, vx_zx::Rights::SAME_RIGHTS)??;",
      "                        out.buffer = Some(vx_zx::Iob::from(h));",
      "                    } else if ord == 2 {",
      "                        if !env.is_inline() || env.num_handles != 0 { return None; }",
      "                        out.level = Some(cur.u8_at(eoff)?);",
      "                    } else if !cur.skip_unknown_env(eoff) {",
      "                        return None;",
      "                    }",
      "                }",
      "                ord += 1;",
      "            }",
      "            Some(())",
      "        }",
      "    }",
      "    #[derive(Copy, Clone, Debug, PartialEq, Eq)]",
      "    pub enum DataValue<'a> {",
      "        Bytes(&'a [u8]),",
      "        Count(u64),",
      "    }",
      "    impl<'a> DataValue<'a> {",
      "        pub(crate) fn encode_at(&self, buf: &mut [u8], off: usize, ool: &mut usize) -> Result<(), vx_zx::Status> {",
      "            match *self {",
      "                Self::Bytes(bs) => {",
      "                    let start = *ool;",
      "                    if start > buf.len() || 16 > buf.len() - start { return Err(vx_zx::Status::BUFFER_TOO_SMALL); }",
      "                    *ool = start + 16;",
      "                    vx_fidl_codec::enc::write_u8_vec(buf, start, ool, bs, 64)?;",
      "                    if !vx_fidl_codec::enc::write_union_ool(buf, off, 1, (*ool - start) as u32, 0) {",
      "                        return Err(vx_zx::Status::BUFFER_TOO_SMALL);",
      "                    }",
      "                }",
      "                Self::Count(v) => {",
      "                    let start = *ool;",
      "                    if start > buf.len() || 8 > buf.len() - start { return Err(vx_zx::Status::BUFFER_TOO_SMALL); }",
      "                    *ool = start + 8;",
      "                    if !vx_fidl_codec::enc::write_u64(buf, start, v) { return Err(vx_zx::Status::BUFFER_TOO_SMALL); }",
      "                    if !vx_fidl_codec::enc::write_union_ool(buf, off, 2, 8, 0) { return Err(vx_zx::Status::BUFFER_TOO_SMALL); }",
      "                }",
      "            }",
      "            Ok(())",
      "        }",
      "        pub(crate) fn decode_at(cur: &mut vx_fidl_codec::view::DecodeCursor<'a>, off: usize) -> Option<Self> {",
      "            let tag = cur.union_tag(off)?;",
      "            if tag.ordinal == 1 {",
      "                if !tag.envelope.is_out_of_line() || tag.envelope.num_handles != 0 { return None; }",
      "                let hdr_off = cur.ool();",
      "                let mut sub_ool = hdr_off.checked_add(16)?;",
      "                let bs = vx_fidl_codec::view::vec_bytes_present(cur.msg(), hdr_off, &mut sub_ool, 1, 64)?;",
      "                if !cur.advance_env_ool(hdr_off, off + 8) || cur.ool() != sub_ool { return None; }",
      "                return Some(Self::Bytes(bs));",
      "            }",
      "            if tag.ordinal == 2 {",
      "                if !tag.envelope.is_out_of_line() || tag.envelope.bytes_or_inline != 8 || tag.envelope.num_handles != 0 { return None; }",
      "                let v_off = cur.ool();",
      "                if !cur.advance_env_ool(v_off, off + 8) { return None; }",
      "                let v = cur.u64_at(v_off)?;",
      "                return Some(Self::Count(v));",
      "            }",
      "            None",
      "        }",
      "    }" ]
  let svcCfgA : AsyncClientConfig := { target := TargetAbi.arm64, validatorCrate := "test_async_fidl" }
  let svcCfgN : AsyncClientConfig := { target := hypothetical8ByteTarget, validatorCrate := "test_async_fidl" }
  let echoMod := renderSubmoduleForCompileTest "echo_standalone_arm64" echoCfg echoLib echoPrelude
  let svcModA := renderSubmoduleForCompileTest "service_unified_arm64" svcCfgA sampleAsyncLib servicePrelude
  let svcModN := renderSubmoduleForCompileTest "service_unified_narrow8" svcCfgN sampleAsyncLib servicePrelude
  let hostStubsAndTests := String.intercalate "\n"
    [ "// Minimal host stubs for Zircon syscalls linked by vx_zx / vx_fidl_async_client.",
      "std::thread_local! {",
      "    static CLOSED_HANDLES: core::cell::RefCell<Vec<u32>> = const { core::cell::RefCell::new(Vec::new()) };",
      "    static REPLACED_HANDLES: core::cell::RefCell<Vec<(u32, u32)>> = const { core::cell::RefCell::new(Vec::new()) };",
      "    static MOCK_READ_REPLY: core::cell::RefCell<Option<(Vec<u8>, Vec<vx_types::ZxHandleInfo>)>> =",
      "        const { core::cell::RefCell::new(None) };",
      "}",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_handle_close(h: u32) -> i32 {",
      "    if h != 0 { CLOSED_HANDLES.with(|c| c.borrow_mut().push(h)); }",
      "    0",
      "}",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_handle_replace(h: u32, r: u32, out: *mut u32) -> i32 {",
      "    REPLACED_HANDLES.with(|cell| cell.borrow_mut().push((h, r)));",
      "    if !out.is_null() { unsafe { *out = h | 0x1000_0000; } }",
      "    0",
      "}",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_channel_write(_h: u32, _o: u32, _b: *const u8, _nb: u32, _hs: *const u32, _nh: u32) -> i32 { 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_channel_write_etc(_h: u32, _o: u32, _b: *const u8, _nb: u32, _hs: *mut vx_types::ZxHandleDisposition, _nh: u32) -> i32 { 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_channel_read_etc(_h: u32, _o: u32, b: *mut u8, hs: *mut vx_types::ZxHandleInfo, nb: u32, nh: u32, ab: *mut u32, ah: *mut u32) -> i32 {",
      "    MOCK_READ_REPLY.with(|cell| {",
      "        let Some((msg, handles)) = cell.borrow_mut().take() else {",
      "            return vx_types::ZX_ERR_SHOULD_WAIT;",
      "        };",
      "        unsafe {",
      "            if !ab.is_null() { *ab = msg.len() as u32; }",
      "            if !ah.is_null() { *ah = handles.len() as u32; }",
      "            if msg.len() > nb as usize || handles.len() > nh as usize {",
      "                return vx_types::ZX_ERR_BUFFER_TOO_SMALL;",
      "            }",
      "            core::ptr::copy_nonoverlapping(msg.as_ptr(), b, msg.len());",
      "            core::ptr::copy_nonoverlapping(handles.as_ptr(), hs, handles.len());",
      "        }",
      "        0",
      "    })",
      "}",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_object_wait_one(_h: u32, _s: u32, _d: i64, _obs: *mut u32) -> i32 { vx_types::ZX_ERR_TIMED_OUT }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_object_wait_async(_h: u32, _p: u32, _k: u64, _s: u32, _o: u32) -> i32 { 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_port_wait(_p: u32, _d: i64, _pkt: *mut vx_types::ZxPortPacket) -> i32 { vx_types::ZX_ERR_TIMED_OUT }",
      "",
      "fn unwrap_status<T>(r: Result<T, vx_zx::Status>) -> T {",
      "    match r { Ok(v) => v, Err(st) => panic!(\"unexpected status: {}\", st.into_raw()) }",
      "}",
      "",
      "#[test]",
      "fn echo_real_ir_encode_decode_roundtrip() {",
      "    let mut buf: vx_fidl::AlignedBuf<96> = vx_fidl::AlignedBuf::uninit();",
      "    let slice = buf.as_zeroed_mut();",
      "    let n = unwrap_status(echo_standalone_arm64::EchoAsyncProxy::encode_echo_string_request_into(7, Some(\"hello\"), slice));",
      "    assert_eq!(n, 40);",
      "    let decoded = unwrap_status(echo_standalone_arm64::EchoAsyncProxy::decode_echo_string_response(&slice[..n]));",
      "    assert_eq!(decoded, Some(\"hello\"));",
      "}",
      "",
      "#[test]",
      "fn service_encode_decode_all_shapes() {",
      "    // One-way request encode.",
      "    let mut buf: vx_fidl::AlignedBuf<256> = vx_fidl::AlignedBuf::uninit();",
      "    let slice = buf.as_zeroed_mut();",
      "    let n = unwrap_status(service_unified_arm64::ServiceAsyncProxy::encode_notify_request_into(42, \"hi\", slice));",
      "    assert_eq!(n, 48);",
      "    // Vector request encode (write_vec + write_str_vec).",
      "    let slice = buf.as_zeroed_mut();",
      "    let vn = unwrap_status(service_unified_arm64::ServiceAsyncProxy::encode_send_vectors_request_into(9, &[1, 2, 3], &[\"a\", \"bb\"], slice));",
      "    assert!(vn >= 48);",
      "    // Vector response cleanly decodes as EncodedResponse.",
      "    let raw_resp = unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_send_vectors_response(&slice[..vn]));",
      "    assert_eq!(raw_resp.bytes.len(), vn);",
      "    // Strict enum error-syntax decode (B1 from_raw).",
      "    let mut rbuf: vx_fidl::AlignedBuf<64> = vx_fidl::AlignedBuf::uninit();",
      "    let rslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(rslice, 5, service_unified_arm64::wire::SERVICE_OPEN_ITEM_ORDINAL, true));",
      "    assert!(vx_fidl_codec::enc::write_union_inline(rslice, 16, 2, 2, 0));",
      "    let err_res = unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_open_item_response(&rslice[..32]));",
      "    assert_eq!(err_res, Err(service_unified_arm64::ItemError::Denied));",
      "    // Flexible non-error [1, 3] decode (N1 + B1 from_raw_allow_unknown + from_bits_retain).",
      "    let fslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(fslice, 5, service_unified_arm64::wire::SERVICE_FLEX_PING_ORDINAL, true));",
      "    assert!(vx_fidl_codec::enc::write_union_ool(fslice, 16, 1, 8, 0));",
      "    assert!(vx_fidl_codec::enc::write_u32(fslice, 32, 99));",
      "    assert!(vx_fidl_codec::enc::write_u32(fslice, 36, 3));",
      "    let (mode, perms) = unwrap_status(service_unified_narrow8::ServiceAsyncProxy::decode_flex_ping_response(&fslice[..40]));",
      "    assert_eq!(mode.0, 99);",
      "    assert_eq!(perms.0, 3);",
      "    // Error-syntax result-union with compound/raw Ok arm (ordinal 1 Ok, ordinal 2 Err, ordinal 3 fw).",
      "    let cslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(cslice, 7, service_unified_arm64::wire::SERVICE_RESOLVE_COMPOUND_ORDINAL, true));",
      "    assert!(vx_fidl_codec::enc::write_union_ool(cslice, 16, 1, 16, 0));",
      "    let raw_ok = unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_resolve_compound_response(&cslice[..48]));",
      "    assert!(matches!(raw_ok, Ok(enc) if enc.bytes.len() == 48));",
      "    let eslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(eslice, 7, service_unified_arm64::wire::SERVICE_RESOLVE_COMPOUND_ORDINAL, true));",
      "    assert!(vx_fidl_codec::enc::write_union_inline(eslice, 16, 2, 1, 0));",
      "    let raw_err = unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_resolve_compound_response(&eslice[..32]));",
      "    assert!(matches!(raw_err, Err(service_unified_arm64::ItemError::NotFound)));",
      "    let fwslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(fwslice, 7, service_unified_arm64::wire::SERVICE_RESOLVE_COMPOUND_ORDINAL, true));",
      "    assert!(vx_fidl_codec::enc::write_union_inline(fwslice, 16, 3, (-2i32) as u32, 0));",
      "    assert!(matches!(service_unified_arm64::ServiceAsyncProxy::decode_resolve_compound_response(&fwslice[..32]), Err(vx_zx::Status::NOT_SUPPORTED)));",
      "    let badslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(badslice, 7, service_unified_arm64::wire::SERVICE_RESOLVE_COMPOUND_ORDINAL, true));",
      "    assert!(vx_fidl_codec::enc::write_union_inline(badslice, 16, 9, 0, 0));",
      "    assert!(matches!(service_unified_arm64::ServiceAsyncProxy::decode_resolve_compound_response(&badslice[..32]), Err(vx_zx::Status::INVALID_ARGS)));",
      "    // Union request field encode (`CreateData` with `DataValue::Bytes`).",
      "    let dslice = buf.as_zeroed_mut();",
      "    let mut dhandles = [vx_zx::HandleDisposition::move_handle(vx_zx::NullableHandle::invalid(), vx_zx::ObjectType::NONE, vx_zx::Rights::SAME_RIGHTS); 1];",
      "    let (dn, dnh) = unwrap_status(service_unified_arm64::ServiceAsyncProxy::encode_create_data_request_into(",
      "        vx_zx::EventPair::from(unsafe { vx_zx::NullableHandle::from_raw(77) }),",
      "        service_unified_arm64::DataValue::Bytes(b\"abc\"),",
      "        dslice,",
      "        &mut dhandles,",
      "    ));",
      "    assert!(dn >= 64);",
      "    assert_eq!(dnh, 1);",
      "    assert!(dhandles[0].object_type() == vx_zx::ObjectType::EVENTPAIR);",
      "    assert!(dhandles[0].rights() == vx_zx::Rights::SAME_RIGHTS);",
      "    // Table-payload event decode (`OnTableInit` -> `Result<InitInfo, Status>`).",
      "    let tslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(tslice, 0, service_unified_arm64::wire::SERVICE_ON_TABLE_INIT_ORDINAL, false));",
      "    assert!(vx_fidl_codec::enc::write_u64(tslice, 16, 2));",
      "    assert!(vx_fidl_codec::enc::write_u64(tslice, 24, vx_fidl_wire::FIDL_ALLOC_PRESENT));",
      "    assert!(vx_fidl_codec::enc::write_envelope_inline(tslice, 40, 48, 0));",
      "    let mut thandles: [vx_zx::HandleInfo; 0] = [];",
      "    let tinfo = unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_on_table_init_event(&tslice[..48], &mut thandles));",
      "    assert!(tinfo.buffer.is_none());",
      "    assert_eq!(tinfo.level, Some(48));",
      "    // Union-payload event decode (`OnUnionData` -> `Result<DataValue<'a>, Status>`).",
      "    let uslice = rbuf.as_zeroed_mut();",
      "    unwrap_status(vx_fidl_codec::enc::write_header(uslice, 0, service_unified_arm64::wire::SERVICE_ON_UNION_DATA_ORDINAL, false));",
      "    assert!(vx_fidl_codec::enc::write_union_ool(uslice, 16, 2, 8, 0));",
      "    assert!(vx_fidl_codec::enc::write_u64(uslice, 32, 0x1234_5678));",
      "    let uval = unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_on_union_data_event(&uslice[..40]));",
      "    assert_eq!(uval, service_unified_arm64::DataValue::Count(0x1234_5678));",
      "}",
      "",
      "#[test]",
      "fn poll_fetch_named_vmo_closes_caller_handles_on_validation_failure() {",
      "    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());",
      "    let chan = vx_zx::Channel::from_handle(unsafe { vx_zx::NullableHandle::from_raw(0x100) });",
      "    let mut proxy = service_unified_arm64::ServiceAsyncProxy::new(chan);",
      "    let fut = unwrap_status(proxy.start_fetch_named_vmo());",
      "    // Queue a reply with matching header/txid/ordinal (passes `poll_pending`) and 1 live handle",
      "    // `0x55aa`, but truncated body (24B < 40B, failing `wire::validate_response`).",
      "    let mut bad_reply = [0u8; 24];",
      "    unwrap_status(vx_fidl_codec::enc::write_header(",
      "        &mut bad_reply,",
      "        fut.txid(),",
      "        service_unified_arm64::wire::SERVICE_FETCH_NAMED_VMO_ORDINAL,",
      "        false,",
      "    ));",
      "    MOCK_READ_REPLY.with(|cell| {",
      "        *cell.borrow_mut() = Some((",
      "            bad_reply.to_vec(),",
      "            vec![vx_types::ZxHandleInfo {",
      "                handle: 0x55aa,",
      "                ty: vx_types::ZX_OBJ_TYPE_VMO,",
      "                rights: vx_types::ZX_RIGHT_SAME_RIGHTS,",
      "                unused: 0,",
      "            }],",
      "        ));",
      "    });",
      "    let mut rbuf: vx_fidl::AlignedBuf<96> = vx_fidl::AlignedBuf::uninit();",
      "    let mut resp_handles = [vx_zx::HandleInfo::invalid(); 1];",
      "    let res = proxy.poll_fetch_named_vmo(fut, rbuf.as_zeroed_mut(), &mut resp_handles);",
      "    assert!(matches!(res, Err(vx_zx::Status::INVALID_ARGS)));",
      "    assert!(resp_handles[0].take_handle().is_invalid());",
      "    let closed = CLOSED_HANDLES.with(|c| c.borrow().clone());",
      "    assert!(closed.contains(&0x55aa), \"expected handle 0x55aa to be closed, got {:?}\", closed);",
      "}",
      "",
      "#[test]",
      "fn poll_and_call_close_caller_handles_on_post_validation_decode_failure() {",
      "    // Exercise post-validation decode failure (`take_handle_checked` attenuation error / truncated cursor)",
      "    // where `wire::validate_response` passes, verifying `AsyncRespCursorGuard` closes remaining handles.",
      "    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());",
      "    let chan = vx_zx::Channel::from_handle(unsafe { vx_zx::NullableHandle::from_raw(0x101) });",
      "    let mut proxy = service_unified_arm64::ServiceAsyncProxy::new(chan);",
      "    let fut = unwrap_status(proxy.start_fetch_named_vmo());",
      "    // Valid 48B `FetchNamedVmo` reply (`name = \"ok\"`, `vmo = FIDL_HANDLE_PRESENT`),",
      "    // but incoming handle has `ty = ZX_OBJ_TYPE_CHANNEL` (mismatching expected `ObjectType::VMO` in",
      "    // `take_handle_checked`, while `sampleAsyncLib`'s stub `validate_response` returns `Some(len)`!).",
      "    let mut reply = [0u8; 48];",
      "    unwrap_status(vx_fidl_codec::enc::write_header(",
      "        &mut reply,",
      "        fut.txid(),",
      "        service_unified_arm64::wire::SERVICE_FETCH_NAMED_VMO_ORDINAL,",
      "        false,",
      "    ));",
      "    assert!(vx_fidl_codec::enc::write_u64(&mut reply, 16, 2));",
      "    assert!(vx_fidl_codec::enc::write_u64(&mut reply, 24, vx_fidl_wire::FIDL_ALLOC_PRESENT));",
      "    assert!(vx_fidl_codec::enc::write_u32(&mut reply, 32, vx_fidl_wire::FIDL_HANDLE_PRESENT));",
      "    reply[40] = b'o';",
      "    reply[41] = b'k';",
      "    MOCK_READ_REPLY.with(|cell| {",
      "        *cell.borrow_mut() = Some((",
      "            reply.to_vec(),",
      "            vec![vx_types::ZxHandleInfo {",
      "                handle: 0x66bb,",
      "                ty: vx_types::ZX_OBJ_TYPE_CHANNEL,",
      "                rights: vx_types::ZX_RIGHT_SAME_RIGHTS,",
      "                unused: 0,",
      "            }],",
      "        ));",
      "    });",
      "    let mut rbuf: vx_fidl::AlignedBuf<96> = vx_fidl::AlignedBuf::uninit();",
      "    let mut resp_handles = [vx_zx::HandleInfo::invalid(); 1];",
      "    let res = proxy.poll_fetch_named_vmo(fut, rbuf.as_zeroed_mut(), &mut resp_handles);",
      "    assert!(matches!(res, Err(vx_zx::Status::INVALID_ARGS)));",
      "    assert!(resp_handles[0].take_handle().is_invalid());",
      "    let closed = CLOSED_HANDLES.with(|c| c.borrow().clone());",
      "    assert!(closed.contains(&0x66bb), \"expected handle 0x66bb closed on post-validation failure, got {:?}\", closed);",
      "}",
      "",
      "fn aligned_wire<'a, const CAP: usize>(buf: &'a mut vx_fidl::AlignedBuf<CAP>, raw: &[u8]) -> &'a [u8] {",
      "    let s = buf.as_zeroed_mut();",
      "    s[..raw.len()].copy_from_slice(raw);",
      "    &s[..raw.len()]",
      "}",
      "",
      "#[test]",
      "fn literal_wire_decode_response_and_event_structs_tables_unions_results_and_rights() {",
      "    let mut abuf: vx_fidl::AlignedBuf<128> = vx_fidl::AlignedBuf::uninit();",
      "",
      "    // 1. Multi-field padded struct response (`decode_get_padded_stats_response`) from literal",
      "    //    64-byte FIDL v2 bytes, verifying exact field order/offsets + `zx_handle_replace`",
      "    //    attenuation (`ZX_RIGHTS_BASIC`).",
      "    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());",
      "    REPLACED_HANDLES.with(|r| r.borrow_mut().clear());",
      "    const PADDED_STATS_RESP_WIRE: [u8; 64] = [",
      "        0x0b, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 11, strict",
      "        0x33, 0x33, 0x22, 0x22, 0x11, 0x11, 0xee, 0xee, // SERVICE_GET_PADDED_STATS_ORDINAL",
      "        0x5a, 0x00, 0x00, 0x00, // +0: tag = 0x5a + 3 zero pad bytes",
      "        0x78, 0x56, 0x34, 0x12, // +4: count = 0x1234_5678 LE",
      "        0xbc, 0x9a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // +8: code = 0x9abc + 6 zero pad bytes",
      "        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // +16: label.len = 5",
      "        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT",
      "        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, // +32: evt = FIDL_HANDLE_PRESENT + 4 pad",
      "        b's', b't', b'a', b't', b's', 0x00, 0x00, 0x00, // OOL \"stats\"",
      "    ];",
      "    let msg = aligned_wire(&mut abuf, &PADDED_STATS_RESP_WIRE);",
      "    let mut hs = [vx_zx::HandleInfo::new(",
      "        unsafe { vx_zx::NullableHandle::from_raw(0x3311) },",
      "        vx_zx::ObjectType::EVENT,",
      "        vx_zx::Rights::EVENT_DEFAULT,",
      "    )];",
      "    let (tag, count, code, label, evt) = unwrap_status(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_get_padded_stats_response(msg, &mut hs),",
      "    );",
      "    assert_eq!(tag, 0x5a);",
      "    assert_eq!(count, 0x1234_5678);",
      "    assert_eq!(code, 0x9abc);",
      "    assert_eq!(label, \"stats\");",
      "    assert_eq!(evt.raw_handle(), 0x1000_3311);",
      "    assert_eq!(",
      "        REPLACED_HANDLES.with(|r| r.borrow().clone()),",
      "        vec![(0x3311, vx_types::ZX_RIGHTS_BASIC)]",
      "    );",
      "    drop(evt);",
      "    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x1000_3311]);",
      "",
      "    // 2. Multi-field padded event (`decode_on_padded_event_event`, `txid = 0`) from literal",
      "    //    56-byte FIDL v2 bytes + `zx_handle_replace` rights attenuation.",
      "    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());",
      "    REPLACED_HANDLES.with(|r| r.borrow_mut().clear());",
      "    const PADDED_EVENT_WIRE: [u8; 56] = [",
      "        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 0, strict event",
      "        0x34, 0x33, 0x22, 0x22, 0x11, 0x11, 0xff, 0xff, // SERVICE_ON_PADDED_EVENT_ORDINAL",
      "        0xa5, 0x00, 0x00, 0x00, // +0: tag = 0xa5 + 3 pad",
      "        0xef, 0xcd, 0xab, 0x89, // +4: count = 0x89ab_cdef LE",
      "        0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // +8: label.len = 6",
      "        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT",
      "        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, // +24: evt = FIDL_HANDLE_PRESENT + 4 pad",
      "        b'e', b'v', b'e', b'n', b't', b'!', 0x00, 0x00, // OOL \"event!\"",
      "    ];",
      "    let ev_msg = aligned_wire(&mut abuf, &PADDED_EVENT_WIRE);",
      "    let mut ev_hs = [vx_zx::HandleInfo::new(",
      "        unsafe { vx_zx::NullableHandle::from_raw(0x4422) },",
      "        vx_zx::ObjectType::EVENT,",
      "        vx_zx::Rights::EVENT_DEFAULT,",
      "    )];",
      "    let (etag, ecount, elabel, eevt) = unwrap_status(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_on_padded_event_event(ev_msg, &mut ev_hs),",
      "    );",
      "    assert_eq!(etag, 0xa5);",
      "    assert_eq!(ecount, 0x89ab_cdef);",
      "    assert_eq!(elabel, \"event!\");",
      "    assert_eq!(eevt.raw_handle(), 0x1000_4422);",
      "    assert_eq!(",
      "        REPLACED_HANDLES.with(|r| r.borrow().clone()),",
      "        vec![(0x4422, vx_types::ZX_RIGHTS_BASIC)]",
      "    );",
      "    drop(eevt);",
      "",
      "    // 3. Table response (`decode_query_init_table_response`) & event (`decode_on_table_init_event`)",
      "    //    against literal wire bytes with BOTH `buffer: Iob` (ord 1) and `level: u8` (ord 2),",
      "    //    plus an unknown flexible OOL envelope (ord 3) skipped cleanly.",
      "    const TABLE_RESP_WIRE: [u8; 64] = [",
      "        0x0c, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 12",
      "        0x44, 0x44, 0x33, 0x33, 0x22, 0x22, 0xee, 0xee, // SERVICE_QUERY_INIT_TABLE_ORDINAL",
      "        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // max_ordinal = 3",
      "        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT",
      "        0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x01, 0x00, // ord 1: inline IOB handle (nh=1, flags=1)",
      "        0x7f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, // ord 2: inline level = 0x7f (nh=0, flags=1)",
      "        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 3: unknown OOL 8B envelope",
      "        0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0xba, 0xbe, // ord 3 unknown OOL bytes",
      "    ];",
      "    let tbl_resp_msg = aligned_wire(&mut abuf, &TABLE_RESP_WIRE);",
      "    let mut tbl_hs = [vx_zx::HandleInfo::new(",
      "        unsafe { vx_zx::NullableHandle::from_raw(0x5511) },",
      "        vx_zx::ObjectType::IOB,",
      "        vx_zx::Rights::SAME_RIGHTS,",
      "    )];",
      "    let tbl_out = unwrap_status(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_query_init_table_response(",
      "            tbl_resp_msg,",
      "            &mut tbl_hs,",
      "        ),",
      "    );",
      "    assert_eq!(tbl_out.buffer.expect(\"buffer\").raw_handle(), 0x5511);",
      "    assert_eq!(tbl_out.level, Some(0x7f));",
      "",
      "    let mut tbl_ev_wire = TABLE_RESP_WIRE;",
      "    tbl_ev_wire[0..4].copy_from_slice(&0u32.to_le_bytes());",
      "    tbl_ev_wire[8..16].copy_from_slice(",
      "        &service_unified_arm64::wire::SERVICE_ON_TABLE_INIT_ORDINAL.to_le_bytes(),",
      "    );",
      "    let tbl_ev_msg = aligned_wire(&mut abuf, &tbl_ev_wire);",
      "    let mut tbl_ev_hs = [vx_zx::HandleInfo::new(",
      "        unsafe { vx_zx::NullableHandle::from_raw(0x5522) },",
      "        vx_zx::ObjectType::IOB,",
      "        vx_zx::Rights::SAME_RIGHTS,",
      "    )];",
      "    let tbl_ev_out = unwrap_status(",
      "        service_unified_narrow8::ServiceAsyncProxy::decode_on_table_init_event(",
      "            tbl_ev_msg,",
      "            &mut tbl_ev_hs,",
      "        ),",
      "    );",
      "    assert_eq!(tbl_ev_out.buffer.expect(\"event buffer\").raw_handle(), 0x5522);",
      "    assert_eq!(tbl_ev_out.level, Some(0x7f));",
      "",
      "    // 4. Union response (`decode_query_data_union_response`) & event (`decode_on_union_data_event`)",
      "    //    against literal wire byte arrays for BOTH `DataValue::Bytes` and `DataValue::Count`.",
      "    const UNION_BYTES_RESP_WIRE: [u8; 56] = [",
      "        0x0d, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 13",
      "        0x55, 0x55, 0x44, 0x44, 0x33, 0x33, 0xee, 0xee, // SERVICE_QUERY_DATA_UNION_ORDINAL",
      "        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ordinal 1 (Bytes)",
      "        0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // OOL 24B envelope",
      "        0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // vec len = 4",
      "        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT",
      "        b'w', b'i', b'r', b'e', 0x00, 0x00, 0x00, 0x00, // b\"wire\"",
      "    ];",
      "    let u_resp_msg = aligned_wire(&mut abuf, &UNION_BYTES_RESP_WIRE);",
      "    let u_resp = unwrap_status(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_query_data_union_response(u_resp_msg),",
      "    );",
      "    assert_eq!(u_resp, service_unified_arm64::DataValue::Bytes(b\"wire\"));",
      "",
      "    let mut u_ev_wire = UNION_BYTES_RESP_WIRE;",
      "    u_ev_wire[0..4].copy_from_slice(&0u32.to_le_bytes());",
      "    u_ev_wire[8..16].copy_from_slice(",
      "        &service_unified_arm64::wire::SERVICE_ON_UNION_DATA_ORDINAL.to_le_bytes(),",
      "    );",
      "    let u_ev_msg = aligned_wire(&mut abuf, &u_ev_wire);",
      "    let u_ev = unwrap_status(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_on_union_data_event(u_ev_msg),",
      "    );",
      "    assert_eq!(u_ev, service_unified_arm64::DataValue::Bytes(b\"wire\"));",
      "",
      "    const UNION_COUNT_EVENT_WIRE: [u8; 40] = [",
      "        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 0",
      "        0x33, 0x33, 0x22, 0x22, 0x11, 0x11, 0xdd, 0xdd, // SERVICE_ON_UNION_DATA_ORDINAL",
      "        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ordinal 2 (Count)",
      "        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // OOL 8B envelope",
      "        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // 0x0102_0304_0506_0708 LE",
      "    ];",
      "    let uc_msg = aligned_wire(&mut abuf, &UNION_COUNT_EVENT_WIRE);",
      "    let uc_val = unwrap_status(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_on_union_data_event(uc_msg),",
      "    );",
      "    assert_eq!(uc_val, service_unified_arm64::DataValue::Count(0x0102_0304_0506_0708));",
      "",
      "    // 5. `Result` `Ok` & `Err` & `UnknownMethod` (`decode_open_item_response`) against literal",
      "    //    32-byte FIDL v2 arrays.",
      "    const OPEN_ITEM_OK_WIRE: [u8; 32] = [",
      "        0x0e, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01,",
      "        0x77, 0x77, 0x66, 0x66, 0x55, 0x55, 0x44, 0x44, // SERVICE_OPEN_ITEM_ORDINAL",
      "        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ordinal 1 (Ok)",
      "        0xaa, 0x99, 0x88, 0x77, 0x00, 0x00, 0x01, 0x00, // item_id = 0x7788_99aa inline",
      "    ];",
      "    let ok_msg = aligned_wire(&mut abuf, &OPEN_ITEM_OK_WIRE);",
      "    assert_eq!(",
      "        unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_open_item_response(ok_msg)),",
      "        Ok(0x7788_99aa)",
      "    );",
      "",
      "    const OPEN_ITEM_ERR_WIRE: [u8; 32] = [",
      "        0x0e, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01,",
      "        0x77, 0x77, 0x66, 0x66, 0x55, 0x55, 0x44, 0x44,",
      "        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ordinal 2 (Err)",
      "        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, // ItemError::NotFound (1u32)",
      "    ];",
      "    let err_msg = aligned_wire(&mut abuf, &OPEN_ITEM_ERR_WIRE);",
      "    assert_eq!(",
      "        unwrap_status(service_unified_arm64::ServiceAsyncProxy::decode_open_item_response(err_msg)),",
      "        Err(service_unified_arm64::ItemError::NotFound)",
      "    );",
      "",
      "    const OPEN_ITEM_UNK_METHOD_WIRE: [u8; 32] = [",
      "        0x0e, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01,",
      "        0x77, 0x77, 0x66, 0x66, 0x55, 0x55, 0x44, 0x44,",
      "        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ordinal 3 (transport_err)",
      "        0xfe, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, // -2i32 (UNKNOWN_METHOD)",
      "    ];",
      "    let unk_msg = aligned_wire(&mut abuf, &OPEN_ITEM_UNK_METHOD_WIRE);",
      "    assert!(matches!(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_open_item_response(unk_msg),",
      "        Err(vx_zx::Status::NOT_SUPPORTED)",
      "    ));",
      "}",
      "",
      "#[test]",
      "fn async_resp_cursor_guard_closes_unconsumed_handles_on_malformed_response_and_event() {",
      "    // 1. `poll_get_padded_stats` with invalid UTF-8 in `label` (at offset 16, BEFORE `evt` at",
      "    //    offset 32 is consumed!) verifies `AsyncRespCursorGuard::drop` closes the unconsumed",
      "    //    live `Event` handle `0x7733` via `zx_handle_close`!",
      "    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());",
      "    let chan = vx_zx::Channel::from_handle(unsafe { vx_zx::NullableHandle::from_raw(0x102) });",
      "    let mut proxy = service_unified_arm64::ServiceAsyncProxy::new(chan);",
      "    let fut = unwrap_status(proxy.start_get_padded_stats());",
      "    let txid_b = fut.txid().to_le_bytes();",
      "    let bad_utf8_reply: [u8; 64] = [",
      "        txid_b[0], txid_b[1], txid_b[2], txid_b[3], 0x02, 0x00, 0x00, 0x01,",
      "        0x33, 0x33, 0x22, 0x22, 0x11, 0x11, 0xee, 0xee, // SERVICE_GET_PADDED_STATS_ORDINAL",
      "        0x5a, 0x00, 0x00, 0x00, // tag",
      "        0x78, 0x56, 0x34, 0x12, // count",
      "        0xbc, 0x9a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // code",
      "        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // label.len = 2",
      "        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT",
      "        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, // evt = FIDL_HANDLE_PRESENT",
      "        0xff, 0xfe, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // invalid UTF-8 bytes!",
      "    ];",
      "    MOCK_READ_REPLY.with(|cell| {",
      "        *cell.borrow_mut() = Some((",
      "            bad_utf8_reply.to_vec(),",
      "            vec![vx_types::ZxHandleInfo {",
      "                handle: 0x7733,",
      "                ty: vx_types::ZX_OBJ_TYPE_EVENT,",
      "                rights: vx_types::ZX_DEFAULT_EVENT_RIGHTS,",
      "                unused: 0,",
      "            }],",
      "        ));",
      "    });",
      "    let mut rbuf: vx_fidl::AlignedBuf<128> = vx_fidl::AlignedBuf::uninit();",
      "    let mut resp_handles = [vx_zx::HandleInfo::invalid(); 1];",
      "    let res = proxy.poll_get_padded_stats(fut, rbuf.as_zeroed_mut(), &mut resp_handles);",
      "    assert!(matches!(res, Err(vx_zx::Status::INVALID_ARGS)));",
      "    assert!(resp_handles[0].take_handle().is_invalid());",
      "    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x7733]);",
      "",
      "    // 2. Malformed event payloads close handles cleanly (`decode_on_padded_event_event` with",
      "    //    insufficient handle rights `Rights::TRANSFER`, and `decode_on_table_init_event` with",
      "    //    an unknown handle-bearing envelope followed by a malformed envelope).",
      "    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());",
      "    const EVENT_WIRE_FOR_RIGHTS_ERR: [u8; 56] = [",
      "        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01,",
      "        0x34, 0x33, 0x22, 0x22, 0x11, 0x11, 0xff, 0xff,",
      "        0x01, 0x00, 0x00, 0x00,",
      "        0x02, 0x00, 0x00, 0x00,",
      "        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,",
      "        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,",
      "        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,",
      "        b'o', b'k', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,",
      "    ];",
      "    let ev_msg = aligned_wire(&mut rbuf, &EVENT_WIRE_FOR_RIGHTS_ERR);",
      "    let mut low_ev_hs = [vx_zx::HandleInfo::new(",
      "        unsafe { vx_zx::NullableHandle::from_raw(0x7744) },",
      "        vx_zx::ObjectType::EVENT,",
      "        vx_zx::Rights::TRANSFER,",
      "    )];",
      "    let ev_res =",
      "        service_unified_arm64::ServiceAsyncProxy::decode_on_padded_event_event(ev_msg, &mut low_ev_hs);",
      "    assert!(matches!(ev_res, Err(vx_zx::Status::INVALID_ARGS)));",
      "    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x7744]);",
      "",
      "    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());",
      "    const MALFORMED_TABLE_EVENT_WIRE: [u8; 56] = [",
      "        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01,",
      "        0x33, 0x33, 0x22, 0x22, 0x11, 0x11, 0xcc, 0xcc, // SERVICE_ON_TABLE_INIT_ORDINAL",
      "        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // max_ordinal = 3",
      "        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT",
      "        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 1: absent",
      "        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 2: absent",
      "        0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x01, 0x00, // ord 3: unknown inline handle (nh=1) -> closed!",
      "    ];",
      "    let tbl_ev_msg = aligned_wire(&mut rbuf, &MALFORMED_TABLE_EVENT_WIRE);",
      "    let mut unk_tbl_hs = [vx_zx::HandleInfo::new(",
      "        unsafe { vx_zx::NullableHandle::from_raw(0x7755) },",
      "        vx_zx::ObjectType::EVENT,",
      "        vx_zx::Rights::SAME_RIGHTS,",
      "    )];",
      "    let tbl_ok = unwrap_status(",
      "        service_unified_arm64::ServiceAsyncProxy::decode_on_table_init_event(",
      "            tbl_ev_msg,",
      "            &mut unk_tbl_hs,",
      "        ),",
      "    );",
      "    assert!(tbl_ok.buffer.is_none());",
      "    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x7755]);",
      "}" ]
  return echoMod ++ "\n" ++ svcModA ++ "\n" ++ svcModN ++ "\n" ++ hostStubsAndTests ++ "\n"

private def testOpaqueHandleResponsesFailClosed : IO Unit := do
  let vmoReadTy : IrType := .handle "vmo" 3 4 false (mkShape 4 4 1 0)
  let arr2Resp : IrStruct := {
    name := "test.async.hp/Arr2Resp"
    members := [{ name := "vmos", type := .array vmoReadTy 2 (mkShape 8 4 2 0), fieldShape := { offset := 0, padding := 0 } }]
    resource := true, isAnonymous := true, shape := mkShape 8 4 2 0
  }
  let arr17Resp : IrStruct := {
    name := "test.async.hp/Arr17Resp"
    members := [{ name := "vmos", type := .array vmoReadTy 17 (mkShape 68 4 17 0), fieldShape := { offset := 0, padding := 0 } }]
    resource := true, isAnonymous := true, shape := mkShape 68 4 17 0
  }
  let flexVmoOk : IrStruct := {
    name := "test.async.hp/FlexGetVmoResponse"
    members := [{ name := "vmo", type := vmoReadTy, fieldShape := { offset := 0, padding := 0 } }]
    resource := true, isAnonymous := true, shape := mkShape 4 4 1 0
  }
  let flexVmoRes : IrUnion := {
    name := "test.async.hp/FlexGetVmoResult"
    members := [
      { ordinal := 1, name := "response", type := .identifier flexVmoOk.name false flexVmoOk.shape },
      { ordinal := 3, name := "framework_err", type := .internal "framework_error" (mkShape 4 4 0 0) }
    ]
    strict := true, resource := true, isResult := true, shape := mkShape 16 8 1 0
  }
  let getTwoErrRes : IrUnion := {
    name := "test.async.hp/GetTwoErrResult"
    members := [
      { ordinal := 1, name := "response", type := .identifier arr2Resp.name false arr2Resp.shape },
      { ordinal := 2, name := "err", type := .primitive "uint32" (mkShape 4 4 0 0) },
      { ordinal := 3, name := "framework_err", type := .internal "framework_error" (mkShape 4 4 0 0) }
    ]
    strict := true, resource := true, isResult := true, shape := mkShape 16 8 2 8
  }
  let hpProto : IrProtocol := {
    name := "test.async.hp/HandlePolicy", openness := "open"
    methods := [
      { name := "GetArr2", ordinal := 0x3001000000000001, strict := true
        hasRequest := true, requestPayload := none, hasResponse := true
        responsePayload := some (.identifier arr2Resp.name false arr2Resp.shape) },
      { name := "GetArr17", ordinal := 0x3001000000000002, strict := true
        hasRequest := true, requestPayload := none, hasResponse := true
        responsePayload := some (.identifier arr17Resp.name false arr17Resp.shape) },
      { name := "OnArr2", ordinal := 0x3001000000000003, strict := true
        hasRequest := false, requestPayload := none, hasResponse := true
        responsePayload := some (.identifier arr2Resp.name false arr2Resp.shape) },
      { name := "FlexGetVmo", ordinal := 0x3001000000000004, strict := false
        hasRequest := true, requestPayload := none, hasResponse := true
        responsePayload := some (.identifier flexVmoRes.name false flexVmoRes.shape) },
      { name := "GetTwoErr", ordinal := 0x3001000000000005, strict := false
        hasRequest := true, requestPayload := none, hasResponse := true
        responsePayload := some (.identifier getTwoErrRes.name false getTwoErrRes.shape) }
    ]
  }
  let hpLib : IrLibrary := {
    name := "test.async.hp"
    protocols := [hpProto]
    structs := [arr2Resp, arr17Resp, flexVmoOk]
    tables := []
    unions := [flexVmoRes, getTwoErrRes]
    enums := []
    bits := []
  }
  let cfg : AsyncClientConfig := { target := TargetAbi.arm64, validatorCrate := "hp_wire" }
  let rs := renderAsyncClientModule cfg hpLib
  for fnSig in ["fn get_arr2_call<'a>(", "pub fn poll_get_arr2<'a>(", "pub fn decode_get_arr2_response<'a>(",
                "fn get_arr17_call<'a>(", "pub fn decode_on_arr2_event<'a>(",
                "fn get_two_err_call<'a>(", "pub fn poll_get_two_err<'a>(", "pub fn decode_get_two_err_response<'a>("] do
    let afterFn := ((rs.splitOn fnSig).drop 1).headD ""
    let body := (afterFn.splitOn "\n    #[").headD afterFn
    assertTrue s!"async_hp.{fnSig}.fail_closed"
      (containsSubstr body "opaque handle-bearing response rejected" &&
       containsSubstr body "close_handle_infos(" &&
       containsSubstr body "Err(Status::NOT_SUPPORTED)" &&
       !containsSubstr body "EncodedResponse {")
  -- Specifically verify `poll_*` slices `rh_slice` from `resp_handles` and closes `rh_slice`
  -- (catching any regression where `.raw` passes `emptyMutSlice` to `close_handle_infos`).
  for pollSig in ["pub fn poll_get_arr2<'a>(", "pub fn poll_get_two_err<'a>("] do
    let afterPoll := ((rs.splitOn pollSig).drop 1).headD ""
    let pollBody := (afterPoll.splitOn "\n    #[").headD afterPoll
    assertTrue s!"async_hp.{pollSig}.closes_rh_slice"
      (containsSubstr pollBody "let rh_slice =" &&
       containsSubstr pollBody "close_handle_infos(rh_slice)")
  -- Verify `resultUnionRawOk` (`decode_get_two_err_response`) still decodes arm 2 (`err: u32`)
  -- while closing `handles` and failing closed on arm 1.
  let afterTwoErr := ((rs.splitOn "pub fn decode_get_two_err_response<'a>(").drop 1).headD ""
  let twoErrBody := (afterTwoErr.splitOn "\n    #[").headD afterTwoErr
  assertTrue "async_hp.get_two_err_decodes_err_arm"
    (containsSubstr twoErrBody "1 =>" &&
     containsSubstr twoErrBody "2 =>" &&
     containsSubstr twoErrBody "Ok(Err(err_val))")
  assertTrue "async_hp.opaque_doc_note"
    (containsSubstr rs "always closes received handles and returns `Err(Status::NOT_SUPPORTED)`")
  let afterFlex := ((rs.splitOn "pub fn flex_get_vmo_with_deadline(").drop 1).headD ""
  let flexBody := (afterFlex.splitOn "\n    #[").headD afterFlex
  assertTrue "async_hp.flex_vmo_checked"
    (containsSubstr flexBody "take_handle_checked(" && !containsSubstr flexBody "EncodedResponse {")

end FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests

def main (args : List String) : IO Unit := do
  match args with
  | ["--render-host-test", echoPath, ioPath, pkgPath, ioFilePath, bootPath, inspectPath, memPath, loggerPath, diagTypesPath, runtimePath, outPath] =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealProtocolIrs echoPath ioPath
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealPkgResolverAndIoFileIrs pkgPath ioFilePath
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealBootAndInspectIrs bootPath inspectPath memPath
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealLoggerAndRuntimeIrs loggerPath diagTypesPath runtimePath
    let rs ← FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.renderHostCompileTestRust echoPath
    IO.FS.writeFile outPath rs
  | ["--render-host-test", echoPath, ioPath, pkgPath, ioFilePath, bootPath, inspectPath, memPath, outPath] =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealProtocolIrs echoPath ioPath
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealPkgResolverAndIoFileIrs pkgPath ioFilePath
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealBootAndInspectIrs bootPath inspectPath memPath
    let rs ← FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.renderHostCompileTestRust echoPath
    IO.FS.writeFile outPath rs
  | ["--render-host-test", echoPath, ioPath, pkgPath, ioFilePath, outPath] =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealProtocolIrs echoPath ioPath
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealPkgResolverAndIoFileIrs pkgPath ioFilePath
    let rs ← FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.renderHostCompileTestRust echoPath
    IO.FS.writeFile outPath rs
  | ["--render-host-test-with-unk", echoPath, ioPath, unkPath, outPath] =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealProtocolIrs echoPath ioPath [unkPath]
    let rs ← FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.renderHostCompileTestRust echoPath
    IO.FS.writeFile outPath rs
  | ["--render-host-test", echoPath, ioPath, outPath] =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealProtocolIrs echoPath ioPath
    let rs ← FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.renderHostCompileTestRust echoPath
    IO.FS.writeFile outPath rs
  | [echoPath, ioPath, unkPath] =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testSampleSurfaceAndTargets
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testAutoImportsMinimalOneWay
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testDeepBorrowsFuelAgreement
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testOpaqueHandleResponsesFailClosed
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealProtocolIrs echoPath ioPath [unkPath]
    IO.println "PASS: AsyncClient facet tests (real echo + fuchsia.io IRs, arm64 vs narrow8)"
  | [echoPath, ioPath] =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testSampleSurfaceAndTargets
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testAutoImportsMinimalOneWay
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testDeepBorrowsFuelAgreement
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testOpaqueHandleResponsesFailClosed
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testRealProtocolIrs echoPath ioPath
    IO.println "PASS: AsyncClient facet tests (real echo + fuchsia.io IRs, arm64 vs narrow8)"
  | _ =>
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testSampleSurfaceAndTargets
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testAutoImportsMinimalOneWay
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testDeepBorrowsFuelAgreement
    FidlgenCurry.Codegen.Rust.Facets.AsyncClient.Tests.testOpaqueHandleResponsesFailClosed
    IO.println "PASS: AsyncClient facet tests (sampleAsyncLib + oneWayOnlyLib)"
