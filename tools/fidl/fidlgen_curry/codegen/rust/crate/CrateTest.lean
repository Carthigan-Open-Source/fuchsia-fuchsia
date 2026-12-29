-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.crate.Crate

/-!
# Unified Rust Crate Assembler Tests (`CrateTest`)

Verifies `FidlgenCurry.Codegen.Rust.Crate`:
1. Automatic dependency closure (`server`, `asyncClient`, `syncClient`, `persist` pull `types` + `codingTable`).
2. Cross-facet item deduplication (`Marker`, `PROTOCOL_NAME`, `*_ORDINAL`, `EncodedResponse`,
   `send_oneway`, `<Proto><Method>Result`, `impl ProtocolMarker`, `impl DiscoverableProtocolMarker`).
3. Private helper arity disambiguation (`validate_reply` vs `sync_validate_reply`) when both
   `asyncClient` and `syncClient` are enabled.
4. `TargetAbi` register-return / codegen-budget parameterization (`arm64` vs narrow 8-byte target).
5. `types + persist` composition (`sliceOwned` vs `wireView` layout).
6. Real-IR assembly over `echo.fidl.json` and `fuchsia.component.decl.fidl.json`, plus rendering
   real `#![no_std]` `#![forbid(unsafe_code)]` Rust crates compiled with `rustc --edition 2024`.
-/

open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Builders (moduleHasUnsafe)
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.Crate

namespace FidlgenCurry.Codegen.Rust.Crate.Tests

/-! ## 1. Synthetic Fixtures & Target Configurations -/

private def mkShape (inl align maxH maxOol : Nat) (hasPad : Bool := false) : IrTypeShapeV2 :=
  { inlineSize := inl, alignment := align, depth := if maxOol > 0 then 1 else 0,
    maxHandles := maxH, maxOutOfLine := maxOol, hasPadding := hasPad, hasFlexibleEnvelope := false }

private def primTy (sub : String) (sz : Nat) : IrType :=
  .primitive sub (mkShape sz sz 0 0)

private def strTy (maxLen : Option Nat) (nullable : Bool) : IrType :=
  let ool := match maxLen with | some n => ((n + 7) / 8) * 8 | none => 65536
  .string maxLen nullable (mkShape 16 8 0 ool)

/-- Hypothetical narrow 8-byte target proving `TargetAbi` propagation through `Crate`. -/
def narrow8Target : TargetAbi :=
  { name := "hypothetical_narrow8"
    ptrBytes := 8
    stackAlignBytes := 16
    maxRegReturnBytes := 8
    maxRegArgCount := 4
    codegenBudget :=
      { maxLocalInsts := 64
        maxStackFrameBytes := 256
        maxStackSendBytes := 32
        maxInlineFieldsPerFn := 4 } }

/-- Rich synthetic FIDL library exercising one-way, two-way, error-syntax, events, strict enum,
    and bits across ALL 5 protocol/type facets simultaneously. -/
def sampleUnifiedLib : IrLibrary :=
  let itemErrEnum : IrEnum :=
    { name := "test.unified/ItemError"
      subtype := "uint32"
      members := [{ name := "NOT_FOUND", value := "1" }, { name := "DENIED", value := "2" }]
      strict := true }
  let permsBits : IrBits :=
    { name := "test.unified/Perms"
      subtype := "uint32"
      mask := 3
      members := [{ name := "READ", value := "1" }, { name := "WRITE", value := "2" }]
      strict := true }
  let pingReq : IrStruct :=
    { name := "test.unified/ServicePingRequest"
      members := [{ name := "tag", type := primTy "uint32" 4, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 4 4 0 0 }
  let pingResp : IrStruct :=
    { name := "test.unified/ServicePingResponse"
      members := [{ name := "reply", type := primTy "uint64" 8, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 8 8 0 0 }
  let notifyReq : IrStruct :=
    { name := "test.unified/ServiceNotifyRequest"
      members := [{ name := "msg", type := strTy (some 32) false, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 32 }
  let openReq : IrStruct :=
    { name := "test.unified/ServiceOpenItemRequest"
      members :=
        [ { name := "id", type := primTy "uint32" 4, fieldShape := { offset := 0, padding := 0 } },
          { name := "perms", type := .identifier permsBits.name false (mkShape 4 4 0 0),
            fieldShape := { offset := 4, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 8 4 0 0 }
  let openOk : IrStruct :=
    { name := "test.unified/ServiceOpenItemResponse"
      members := [{ name := "code", type := primTy "uint32" 4, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 4 4 0 0 }
  let openResult : IrUnion :=
    { name := "test.unified/ServiceOpenItemResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier openOk.name false openOk.shape },
          { ordinal := 2, name := "err", type := .identifier itemErrEnum.name false (mkShape 4 4 0 0) } ]
      strict := true
      resource := false
      isResult := true
      shape := mkShape 16 8 0 0 }
  let onTickEvent : IrStruct :=
    { name := "test.unified/ServiceOnTickRequest"
      members := [{ name := "seq", type := primTy "uint64" 8, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 8 8 0 0 }
  -- Borrowing resource struct (`label: string:32, h: handle:channel`) returned via `vector<BorrowedEntry>:4`
  -- in both a result-union response (`ListEntries`) and an event (`OnEntries`), exercising real `rustc`
  -- lifetime invariance for `&'b mut [Option<BorrowedEntry<'b>>]` + `BorrowedEntryVec::from_slice`.
  let borrowedEntry : IrStruct :=
    { name := "test.unified/BorrowedEntry"
      members :=
        [ { name := "label", type := strTy (some 32) false, fieldShape := { offset := 0, padding := 0 } },
          { name := "h", type := .handle "channel" 4 0 false (mkShape 4 4 1 0),
            fieldShape := { offset := 16, padding := 4 } } ]
      resource := true, isAnonymous := false, shape := mkShape 24 8 1 32 true }
  let borrowedEntryVecTy : IrType :=
    .vector (.identifier borrowedEntry.name false borrowedEntry.shape) (some 4) false
      { inlineSize := 16, alignment := 8, depth := 2, maxHandles := 4, maxOutOfLine := 224,
        hasPadding := true, hasFlexibleEnvelope := false }
  let listEntriesOk : IrStruct :=
    { name := "test.unified/ServiceListEntriesResponse"
      members := [{ name := "entries", type := borrowedEntryVecTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := true,
      shape := { inlineSize := 16, alignment := 8, depth := 2, maxHandles := 4, maxOutOfLine := 224,
                 hasPadding := true, hasFlexibleEnvelope := false } }
  let listEntriesResult : IrUnion :=
    { name := "test.unified/ServiceListEntriesResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier listEntriesOk.name false listEntriesOk.shape },
          { ordinal := 2, name := "err", type := .identifier itemErrEnum.name false (mkShape 4 4 0 0) } ]
      strict := true, resource := true, isResult := true,
      shape := { inlineSize := 16, alignment := 8, depth := 3, maxHandles := 4, maxOutOfLine := 240,
                 hasPadding := true, hasFlexibleEnvelope := false } }
  let onEntriesEvent : IrStruct :=
    { name := "test.unified/ServiceOnEntriesRequest"
      members := [{ name := "entries", type := borrowedEntryVecTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := true,
      shape := { inlineSize := 16, alignment := 8, depth := 2, maxHandles := 4, maxOutOfLine := 224,
                 hasPadding := true, hasFlexibleEnvelope := false } }
  let svcProto : IrProtocol :=
    { name := "test.unified/Service"
      openness := "closed"
      discoverableName := some "test.unified.Service"
      methods :=
        [ { (default : IrMethod) with
            name := "Ping", ordinal := 0x1111222233334444, strict := true,
            hasRequest := true, requestPayload := some (.identifier pingReq.name false pingReq.shape),
            hasResponse := true, responsePayload := some (.identifier pingResp.name false pingResp.shape) },
          { (default : IrMethod) with
            name := "Notify", ordinal := 0x2222333344445555, strict := true,
            hasRequest := true, requestPayload := some (.identifier notifyReq.name false notifyReq.shape),
            hasResponse := false, responsePayload := none },
          { (default : IrMethod) with
            name := "OpenItem", ordinal := 0x3333444455556666, strict := true,
            hasRequest := true, requestPayload := some (.identifier openReq.name false openReq.shape),
            hasResponse := true, responsePayload := some (.identifier openResult.name false openResult.shape) },
          { (default : IrMethod) with
            name := "OnTick", ordinal := 0x4444555566667777, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier onTickEvent.name false onTickEvent.shape) },
          { (default : IrMethod) with
            name := "Ack", ordinal := 0x5555666677778888, strict := true,
            hasRequest := true, requestPayload := some (.identifier pingReq.name false pingReq.shape),
            hasResponse := true, responsePayload := none },
          { (default : IrMethod) with
            name := "ListEntries", ordinal := 0x6666777788889999, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier listEntriesResult.name false listEntriesResult.shape) },
          { (default : IrMethod) with
            name := "OnEntries", ordinal := 0x777788889999aaaa, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier onEntriesEvent.name false onEntriesEvent.shape) } ] }
  let serviceCfgStruct : IrStruct :=
    { name := "test.unified/ServiceConfig"
      members :=
        [ { name := "retries", type := primTy "uint32" 4, fieldShape := { offset := 0, padding := 4 } },
          { name := "label", type := strTy (some 32) false, fieldShape := { offset := 8, padding := 0 } } ]
      resource := false, isAnonymous := false, shape := mkShape 24 8 0 32 true }
  { name := "test.unified"
    consts := [{ name := "test.unified/MAX_ITEMS", subtype := "uint32", value := "16" }]
    enums := [itemErrEnum]
    bits := [permsBits]
    structs := [serviceCfgStruct, borrowedEntry, pingReq, pingResp, notifyReq, openReq, openOk, onTickEvent, listEntriesOk, onEntriesEvent]
    tables := []
    unions := [openResult, listEntriesResult]
    protocols := [svcProto] }

/-- Pure-value data library for testing `persist`-only and `types + persist` unified composition. -/
def samplePersistLib : IrLibrary :=
  let modeEnum : IrEnum :=
    { name := "test.cfg/Mode"
      subtype := "uint32"
      members := [{ name := "FAST", value := "1" }, { name := "SAFE", value := "2" }]
      strict := true }
  let settingsStruct : IrStruct :=
    { name := "test.cfg/Settings"
      members :=
        [ { name := "mode", type := .identifier modeEnum.name false (mkShape 4 4 0 0),
            fieldShape := { offset := 0, padding := 0 } },
          { name := "retries", type := primTy "uint32" 4, fieldShape := { offset := 4, padding := 0 } },
          { name := "label", type := strTy (some 32) false, fieldShape := { offset := 8, padding := 0 } } ]
      resource := false, isAnonymous := false, shape := mkShape 24 8 0 32 }
  { name := "test.cfg"
    consts := [{ name := "test.cfg/DEFAULT_RETRIES", subtype := "uint32", value := "3" }]
    enums := [modeEnum]
    bits := []
    structs := [settingsStruct]
    tables := []
    unions := []
    protocols := [] }

/-! ## 2. Pure-Kernel Fixture & Closure Theorems (Audited by `lean_axiom_test`) -/

theorem closeFacets_server_only_exact :
    closeFacets [.server] = [.types, .codingTable, .server] := by
  decide

theorem closeFacets_async_and_sync_dedup_order :
    closeFacets [.syncClient, .asyncClient, .syncClient] =
      [.types, .codingTable, .asyncClient, .syncClient] := by
  decide

theorem closeFacets_persist_closure :
    closeFacets [.persist] = [.types, .codingTable, .persist] := by
  decide

theorem buildUnifiedExplicitUses_protocol_includes_wire_self_alias :
    let uses := buildUnifiedExplicitUses (closeFacets [.server])
    uses.any (fun u => u.vis == .pub && u.modulePath.isEmpty &&
      u.items == [{ name := "self", alias := some "wire" }]) = true := by
  decide

/-! ## 3. Executable Unit, Real-IR & Host-Rust Codegen Tests -/

private def countOccurrences (haystack needle : String) : Nat :=
  if needle.isEmpty then 0 else (haystack.splitOn needle).length - 1

private def containsSubstr (haystack needle : String) : Bool :=
  countOccurrences haystack needle > 0

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def assertEqCount (label : String) (haystack needle : String) (expected : Nat) : IO Unit := do
  let actual := countOccurrences haystack needle
  if actual != expected then
    throw <| IO.userError s!"FAIL [{label}]: expected {expected} occurrence(s) of '{needle}', found {actual}"

private def loadRealIr (path : String) (depPaths : List String := []) : IO IrLibrary := do
  let text ← IO.FS.readFile path
  let baseLib ← match parse text with
    | .ok lib => pure lib
    | .error e => throw <| IO.userError s!"IR parse failed for {path}: {e}"
  let mut depLibs : List IrDepLibrary := []
  for dp in depPaths do
    let dText ← IO.FS.readFile dp
    match parse dText with
    | .ok dl => depLibs := depLibs ++ [dl.toDep]
    | .error e => throw <| IO.userError s!"IR parse failed for {dp}: {e}"
  return { baseLib with deps := depLibs }

private def testSampleUnifiedMultiFacet : IO Unit := do
  let fullCfg : CrateConfig :=
    { target := TargetAbi.arm64
      facets := [.syncClient, .server, .asyncClient] }
  assertTrue "closure.full"
    (closeFacets fullCfg.facets == [.types, .codingTable, .server, .asyncClient, .syncClient])
  let fullMod ← match emitUnifiedCrate fullCfg sampleUnifiedLib with
    | .ok m => pure m
    | .error e => throw <| IO.userError s!"FAIL [sampleUnified full]: {e}"
  let fullRs ← match renderUnifiedCrate fullCfg sampleUnifiedLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [sampleUnified render]: {e}"
  -- Zero unsafe across entire unified AST.
  assertTrue "full.no_unsafe" (!moduleHasUnsafe fullMod)
  -- Crate root attributes & single wire self-alias.
  assertEqCount "full.no_std" fullRs "\n#![no_std]\n" 1
  assertEqCount "full.forbid_unsafe" fullRs "\n#![forbid(unsafe_code)]\n" 1
  assertEqCount "full.pub_use_wire" fullRs "pub use self as wire;" 1
  -- Zero duplicate markers, protocol names, trait impls, ordinals, result aliases, or shared helpers!
  assertEqCount "full.marker_struct" fullRs "pub struct ServiceMarker;" 1
  assertEqCount "full.proto_name" fullRs "pub const SERVICE_PROTOCOL_NAME:" 1
  assertEqCount "full.impl_protocol_marker" fullRs "impl ProtocolMarker for ServiceMarker" 1
  assertEqCount "full.sync_proxy_assoc" fullRs "type SynchronousProxy = ServiceSynchronousProxy;" 1
  assertEqCount "full.impl_discoverable" fullRs "impl DiscoverableProtocolMarker for ServiceMarker" 1
  assertEqCount "full.impl_fidl_protocol" fullRs "impl FidlProtocol for ServiceMarker" 1
  assertEqCount "full.control_handle_event_sender" fullRs "type ControlHandle<'a> = ServiceEventSender<'a>;" 1
  assertEqCount "full.event_sender" fullRs "pub struct ServiceEventSender<'a>" 1
  assertEqCount "full.no_control_handle_struct" fullRs "ServiceControlHandle" 0
  assertEqCount "full.impl_async_marker" fullRs "impl AsyncProtocolMarker for ServiceMarker" 1
  assertEqCount "full.ping_ordinal" fullRs "pub const SERVICE_PING_ORDINAL: u64" 1
  assertEqCount "full.open_result_alias" fullRs "pub type ServiceOpenItemResult =" 1
  assertEqCount "full.send_oneway" fullRs "fn send_oneway(" 1
  assertEqCount "full.sync_send_oneway" fullRs "fn sync_send_oneway(" 1
  assertEqCount "full.validate_reply_async" fullRs "fn validate_reply(" 1
  assertEqCount "full.sync_validate_reply" fullRs "fn sync_validate_reply(" 1
  assertEqCount "full.coding_table" fullRs "pub static CODING_TABLE:" 1
  assertEqCount "full.validate_request" fullRs "pub fn validate_request(" 1
  assertEqCount "full.validate_response" fullRs "pub fn validate_response(" 1
  assertEqCount "full.encoded_response" fullRs "pub struct EncodedResponse<'a>" 1
  assertEqCount "full.async_future" fullRs "pub struct AsyncResponseFuture" 1
  -- Single unified import plan (no duplicate `use` lines).
  let plan := deriveImportPlan fullMod
  assertTrue "full.imports.validate_transactional"
    (plan.isImported (RustPath.ext ["vx_fidl_walk"] "validate_transactional"))
  assertTrue "full.imports.ProtocolMarker"
    (plan.isImported (RustPath.ext ["vx_fidl", "endpoints"] "ProtocolMarker"))
  assertTrue "full.imports.AsyncClient"
    (plan.isImported (RustPath.ext ["vx_fidl_async_client"] "AsyncClient"))
  assertTrue "full.imports.FidlProtocol"
    (plan.isImported (RustPath.ext ["vx_fidl"] "FidlProtocol"))

  -- Server-only facet request automatically pulls in types + codingTable and uses NoSyncProxy.
  let srvCfg : CrateConfig := { target := TargetAbi.arm64, facets := [.server] }
  let srvRs ← match renderUnifiedCrate srvCfg sampleUnifiedLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [server-only]: {e}"
  assertEqCount "srv.marker" srvRs "pub struct ServiceMarker;" 1
  assertEqCount "srv.no_sync_proxy" srvRs "type SynchronousProxy = NoSyncProxy;" 1
  assertEqCount "srv.coding_table" srvRs "pub static CODING_TABLE:" 1
  assertEqCount "srv.no_async_proxy" srvRs "ServiceAsyncProxy" 0
  assertEqCount "srv.no_sync_proxy_struct" srvRs "ServiceSynchronousProxy" 0

  -- Async-only facet keeps `validate_reply` without `sync_validate_reply`.
  let asyncCfg : CrateConfig := { target := TargetAbi.arm64, facets := [.asyncClient] }
  let asyncRs ← match renderUnifiedCrate asyncCfg sampleUnifiedLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [async-only]: {e}"
  assertEqCount "async.no_sync_proxy" asyncRs "type SynchronousProxy = NoSyncProxy;" 1
  assertEqCount "async.validate_reply" asyncRs "fn validate_reply(" 1
  assertEqCount "async.no_sync_validate_reply" asyncRs "fn sync_validate_reply(" 0

  -- Empty-response two-way method (`Ack`) never binds an unused `let reply = ...` variable.
  assertTrue "full.empty_resp_no_unused_reply"
    (containsSubstr fullRs "let _ = resp_buf.get(..len.byte_len()).ok_or(Status::INVALID_ARGS)?;")
  -- `TargetAbi` register-return divergence propagates cleanly through `Crate`.
  let narrowCfg : CrateConfig := { fullCfg with target := narrow8Target }
  let narrowRs ← match renderUnifiedCrate narrowCfg sampleUnifiedLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [narrow8]: {e}"
  assertTrue "target.arm64_no_ping_call" (!containsSubstr fullRs "fn ping_call(")
  assertTrue "target.narrow8_has_ping_call" (containsSubstr narrowRs "fn ping_call(")

private def testPersistComposition : IO Unit := do
  -- `persist` automatically pulls in `types` + `codingTable` and delegates `validate_persisted` to `vx_fidl_walk::validate`.
  let pOnlyCfg : CrateConfig := { target := TargetAbi.arm64, facets := [.persist] }
  assertTrue "persist.closure"
    (closeFacets pOnlyCfg.facets == [.types, .codingTable, .persist])
  let pOnlyRs ← match renderUnifiedCrate pOnlyCfg samplePersistLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [persist]: {e}"
  assertEqCount "persist.settings" pOnlyRs "pub struct Settings<'a>" 1
  assertEqCount "persist.mode_enum" pOnlyRs "pub enum Mode" 1
  assertEqCount "persist.magic" pOnlyRs "pub const PERSIST_MAGIC_HEADER_V2: u64" 1
  assertEqCount "persist.wire" pOnlyRs "pub use self as wire;" 1
  assertEqCount "persist.coding_table" pOnlyRs "pub static CODING_TABLE:" 1
  assertEqCount "persist.settings_root_idx" pOnlyRs "pub const SETTINGS_CODING_ROOT_IDX: u32 =" 1
  assertTrue "persist.uses_walk_validate"
    (containsSubstr pOnlyRs "validate(&CODING_TABLE_DATA, SETTINGS_CODING_ROOT_IDX, payload, &[])")
  assertEqCount "persist.fn_persist" pOnlyRs "pub fn persist_settings(" 1
  assertEqCount "persist.fn_unpersist" pOnlyRs "pub fn unpersist_settings<'a>(" 1

  -- Single-crate composition: combining protocol facets (`server`, `asyncClient`, `syncClient`)
  -- with `persist` succeeds in ONE unified crate (`wireView` layout + `vx_fidl_walk::validate`).
  for pf in [CrateFacet.server, CrateFacet.asyncClient, CrateFacet.syncClient] do
    let mixCfg : CrateConfig := { target := TargetAbi.arm64, facets := [pf, .persist] }
    let mixRs ← match renderUnifiedCrate mixCfg sampleUnifiedLib with
      | .ok s => pure s
      | .error e => throw <| IO.userError s!"FAIL [{pf.label}+persist]: {e}"
    assertEqCount s!"{pf.label}_persist.service_cfg" mixRs "pub struct ServiceConfig<'a>" 1
    assertEqCount s!"{pf.label}_persist.view_alias" mixRs "pub type ServiceConfigView<'a> = ServiceConfig<'a>;" 1
    assertEqCount s!"{pf.label}_persist.root_idx" mixRs "pub const SERVICE_CONFIG_CODING_ROOT_IDX: u32 =" 1
    assertEqCount s!"{pf.label}_persist.fn_persist" mixRs "pub fn persist_service_config(" 1

  -- `checkUniqueItems` preserves multiple inherent impls and rejects duplicate namespace/trait keys.
  let encA : RustItem := .struct_
    { vis := .pub, name := "EncodedResponse", kind := .named [{ vis := .pub, name := "bytes", ty := RustTy.byteSlice none false }] }
  let encConflict : RustItem := .struct_
    { vis := .pub, name := "EncodedResponse", kind := .named [{ vis := .pub, name := "other", ty := RustTy.u32 }] }
  let inh1 : RustItem := .impl_ { selfTy := RustTy.named (RustPath.plain "Foo"), items := [] }
  let inh2 : RustItem := .impl_ { selfTy := RustTy.named (RustPath.plain "Foo"), items := [] }
  match checkUniqueItems [encA, inh1, inh2] with
  | .ok () => pure ()
  | .error e => throw <| IO.userError s!"FAIL [unique.inherent_ok]: {e}"
  match checkUniqueItems [encA, encConflict] with
  | .ok () => throw <| IO.userError "FAIL [unique.conflict_struct]: expected error on duplicate EncodedResponse"
  | .error _ => pure ()
  let resAsync : RustTypeAlias := { doc := ["A"], vis := .pub, name := "SvcFooResult", ty := RustTy.result RustTy.u32 RustTy.u32 }
  let resSyncBad : RustItem := .typeAlias { doc := ["B"], vis := .pub, name := "SvcFooResult", ty := RustTy.result RustTy.u64 RustTy.u32 }
  match pruneAsyncOwnedAliases [resAsync] [resSyncBad] with
  | .ok _ => throw <| IO.userError "FAIL [prune.conflict_alias]: expected error on conflicting SvcFooResult"
  | .error _ => pure ()

  -- `deriveSyncClientConfig` configures disambiguated helper names directly during codegen when
  -- `asyncClient` coexists, and preserves default names for sync-only crates.
  let syncWithAsyncCfg := deriveSyncClientConfig { target := TargetAbi.arm64 } (closeFacets [.asyncClient, .syncClient])
  assertTrue "cfg.with_async.send_oneway" (syncWithAsyncCfg.sendOnewayFnName == "sync_send_oneway")
  assertTrue "cfg.with_async.validate_reply" (syncWithAsyncCfg.validateReplyFnName == "sync_validate_reply")
  let syncOnlyCfg := deriveSyncClientConfig { target := TargetAbi.arm64 } (closeFacets [.syncClient])
  assertTrue "cfg.sync_only.send_oneway" (syncOnlyCfg.sendOnewayFnName == "send_oneway")
  assertTrue "cfg.sync_only.validate_reply" (syncOnlyCfg.validateReplyFnName == "validate_reply")

  -- Facet parsing (`CrateFacet.parse?`), `validCrateFacetDisplay`, `validateFacetSet`, and `RustModule.exportedSymbols`.
  assertTrue "parse.display_eq" (validCrateFacetDisplay == allFacets.map CrateFacet.label)
  for f in allFacets do
    assertTrue s!"parse.roundtrip.{f.label}" (CrateFacet.parse? f.label == some f)
  assertTrue "parse.kebab_coding_table" (CrateFacet.parse? "coding-table" == some .codingTable)
  assertTrue "parse.kebab_async_client" (CrateFacet.parse? "async-client" == some .asyncClient)
  assertTrue "parse.kebab_sync_client" (CrateFacet.parse? "sync-client" == some .syncClient)
  assertTrue "parse.unknown_none" (CrateFacet.parse? "unknown" == none)
  assertTrue "parse.upper_none" (CrateFacet.parse? "SERVER" == none)
  assertTrue "validateFacetSet.ok_proto" ((validateFacetSet (closeFacets [.server])).isOk)
  assertTrue "validateFacetSet.ok_persist" ((validateFacetSet (closeFacets [.types, .persist])).isOk)
  assertTrue "validateFacetSet.ok_mix" ((validateFacetSet (closeFacets [.server, .persist])).isOk)
  let symMod : RustModule :=
    { items :=
        [ .struct_ { vis := .pub, name := "Foo", kind := .unit },
          .fn_ { vis := .priv, name := "priv_helper", body := .mk [] none },
          .fn_ { vis := .pubCrate, name := "crate_helper", body := .mk [] none },
          .fn_ { vis := .pub, name := "run", body := .mk [] none },
          .const_ { vis := .pub, name := "Foo", ty := RustTy.u32, value := .lit (.int 1 none) },
          .impl_ { selfTy := RustTy.named (RustPath.plain "Foo"),
                   items := [.fn_ { vis := .pub, name := "method_not_top_level", body := .mk [] none }] } ] }
  assertTrue "exportedSymbols.exact" (symMod.exportedSymbols == ["Foo", "run"])

/-- Regression suite for error-syntax `*Result` alias disambiguation across `Server`, `AsyncClient`,
    and `SyncClient` (table/union handle-bearing results as in `fuchsia.scheduler`
    & `fuchsia.io_fs`, plus `vector<bool>` decoded-vs-borrowed results and inline-arm handle unions). -/
private def testResultAliasDisambiguation : IO Unit := do
  let vmoTy : IrType := .handle "vmo" 3 0 false (mkShape 4 4 1 0)
  let bytesTy : IrType := .vector (primTy "uint8" 1) (some 64) false (mkShape 16 8 0 64)
  let boolVecTy : IrType := .vector (primTy "bool" 1) (some 16) false (mkShape 16 8 0 16)
  -- 1. Table-with-handle Ok payload (models `fuchsia.scheduler/RoleManager.GetProfileForRole`).
  let profileTable : IrTable :=
    { name := "test.res/ProfileResp"
      members :=
        [ { ordinal := 1, name := "profile", type := vmoTy },
          { ordinal := 2, name := "label", type := strTy (some 32) false } ]
      resource := true, strict := false, shape := mkShape 16 8 1 64 }
  let profileResult : IrUnion :=
    { name := "test.res/Svc_GetProfile_Result"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier profileTable.name false profileTable.shape },
          { ordinal := 2, name := "err", type := primTy "int32" 4 } ]
      strict := true, resource := true, isResult := true, shape := mkShape 16 8 1 80 }
  -- 2. Union-with-handle Ok payload (models `fuchsia.io/Directory.GetExtendedAttribute`).
  let attrUnion : IrUnion :=
    { name := "test.res/AttrValue"
      members :=
        [ { ordinal := 1, name := "bytes", type := bytesTy },
          { ordinal := 2, name := "buffer", type := vmoTy } ]
      strict := false, resource := true, isResult := false, shape := mkShape 16 8 1 80 }
  let attrResult : IrUnion :=
    { name := "test.res/Svc_GetAttr_Result"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier attrUnion.name false attrUnion.shape },
          { ordinal := 2, name := "err", type := primTy "int32" 4 } ]
      strict := true, resource := true, isResult := true, shape := mkShape 16 8 1 96 }
  -- 3. `vector<bool>` Ok payload (Server borrows `&'a [bool]`, clients decode `BoolVec<'a>`).
  let flagsOk : IrStruct :=
    { name := "test.res/Svc_GetFlags_Response"
      members := [{ name := "flags", type := boolVecTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 16 }
  let flagsResult : IrUnion :=
    { name := "test.res/Svc_GetFlags_Result"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier flagsOk.name false flagsOk.shape },
          { ordinal := 2, name := "err", type := primTy "int32" 4 } ]
      strict := true, resource := false, isResult := true, shape := mkShape 16 8 0 32 }
  -- 4. Inline-arm handle union (models `fuchsia.io/File.GetBackingMemory`: zero `tag_ool` needed).
  let vmoOk : IrStruct :=
    { name := "test.res/Svc_GetVmo_Response"
      members := [{ name := "vmo", type := vmoTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := true, shape := mkShape 4 4 1 0 }
  let vmoResult : IrUnion :=
    { name := "test.res/Svc_GetVmo_Result"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier vmoOk.name false vmoOk.shape },
          { ordinal := 2, name := "err", type := primTy "int32" 4 } ]
      strict := true, resource := true, isResult := true, shape := mkShape 16 8 1 0 }
  let proto : IrProtocol :=
    { name := "test.res/Svc", openness := "closed"
      methods :=
        [ { (default : IrMethod) with
            name := "GetProfile", ordinal := 0x1010101010101010, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier profileResult.name false profileResult.shape) },
          { (default : IrMethod) with
            name := "GetAttr", ordinal := 0x2020202020202020, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier attrResult.name false attrResult.shape) },
          { (default : IrMethod) with
            name := "GetFlags", ordinal := 0x3030303030303030, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier flagsResult.name false flagsResult.shape) },
          { (default : IrMethod) with
            name := "GetVmo", ordinal := 0x4040404040404040, strict := true,
            hasRequest := true, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier vmoResult.name false vmoResult.shape) } ] }
  let lib : IrLibrary :=
    { name := "test.res", enums := [], bits := [], structs := [flagsOk, vmoOk], tables := [profileTable],
      unions := [profileResult, attrUnion, attrResult, flagsResult, vmoResult], protocols := [proto] }
  let cfg : CrateConfig :=
    { target := TargetAbi.arm64
      facets := [.types, .codingTable, .server, .asyncClient, .syncClient] }
  let rs ← match renderUnifiedCrate cfg lib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [result_alias_disambig]: {e}"
  -- Server keeps the rich typed aliases for table/union Ok payloads (zero `EncodedResponse` collision).
  assertEqCount "res.profile_alias" rs "pub type SvcGetProfileResult<'a> = Result<ProfileResp<'a>, Status>;" 1
  assertEqCount "res.attr_alias" rs "pub type SvcGetAttrResult<'a> = Result<AttrValue<'a>, Status>;" 1
  assertEqCount "res.no_encoded_profile_alias" rs "pub type SvcGetProfileResult<'a> = Result<EncodedResponse<'a>, Status>;" 0
  assertEqCount "res.no_encoded_attr_alias" rs "pub type SvcGetAttrResult<'a> = Result<EncodedResponse<'a>, Status>;" 0
  -- Clients own `BoolVec<'a>` alias for `GetFlags` (`Server` skips `&'a [bool]` via `clientOwnedResultAliases`).
  assertEqCount "res.flags_alias" rs "pub type SvcGetFlagsResult<'a> = Result<BoolVec<'a>, Status>;" 1
  assertEqCount "res.vmo_alias" rs "pub type SvcGetVmoResult = Result<Vmo, Status>;" 1
  -- SyncClient borrows `resp_handles: &'a mut [HandleInfo]` for handle+borrowing results (zero E0515).
  assertTrue "res.sync_takes_resp_handles" (containsSubstr rs "resp_handles: &'a mut [HandleInfo]")
  -- Inline-arm handle union (`GetVmo`) does not emit an unused `tag_ool` binding.
  let vmoOnlyLib : IrLibrary :=
    { name := "test.vmo", enums := [], bits := [], structs := [vmoOk], tables := [], unions := [vmoResult],
      protocols := [{ name := "test.vmo/Svc", openness := "closed", methods := [proto.methods[3]!] }] }
  let vmoRs ← match renderUnifiedCrate cfg vmoOnlyLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [vmo_only]: {e}"
  assertEqCount "res.vmo_no_unused_tag_ool" vmoRs "let mut tag_ool" 0

def checkRealResultAliasIrs (schedPath ioFsPath unknownPath uiActPath : String) : IO String := do
  let schedLib ← loadRealIr schedPath
  let cfgBase : CrateConfig :=
    { target := TargetAbi.arm64
      facets := [.types, .codingTable, .server, .asyncClient, .syncClient] }
  let schedRs ← match renderUnifiedCrate cfgBase schedLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.scheduler]: {e}"
  assertEqCount "real_sched.profile_result" schedRs
    "pub type RoleManagerGetProfileForRoleResult<'a> = Result<RoleManagerGetProfileForRoleResponse<'a>, Status>;" 1
  let ioLib0 ← loadRealIr ioFsPath
  let unkLib ← loadRealIr unknownPath
  let ioLib := { ioLib0 with deps := [unkLib.toDep] }
  let ioRs ← match renderUnifiedCrate cfgBase ioLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia_io_fs]: {e}"
  assertEqCount "real_io_fs.dir_ext_attr" ioRs
    "pub type DirectoryGetExtendedAttributeResult<'a> = Result<ExtendedAttributeValue<'a>, Status>;" 1
  assertEqCount "real_io_fs.file_ext_attr" ioRs
    "pub type FileGetExtendedAttributeResult<'a> = Result<ExtendedAttributeValue<'a>, Status>;" 1
  let uiLib ← loadRealIr uiActPath
  let uiRs ← match renderUnifiedCrate { cfgBase with crateName := some "fidl_ui_activity" } uiLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real fuchsia.ui.activity]: {e}"
  assertEqCount "real_ui_act.no_unused_reply" uiRs "let reply = resp_buf.get(..len.byte_len())" 0
  return uiRs

def checkAndRenderRealEcho (echoPath : String) : IO String := do
  let echoLib ← loadRealIr echoPath
  let cfg : CrateConfig :=
    { target := TargetAbi.arm64
      facets := [.types, .codingTable, .server, .asyncClient, .syncClient]
      crateName := some "fidl_echo" }
  let m ← match emitUnifiedCrate cfg echoLib with
    | .ok m => pure m
    | .error e => throw <| IO.userError s!"FAIL [real echo emit]: {e}"
  let rs ← match renderUnifiedCrate cfg echoLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real echo render]: {e}"
  assertTrue "real_echo.no_unsafe" (!moduleHasUnsafe m)
  assertEqCount "real_echo.no_std" rs "\n#![no_std]\n" 1
  assertEqCount "real_echo.forbid_unsafe" rs "\n#![forbid(unsafe_code)]\n" 1
  assertEqCount "real_echo.wire" rs "pub use self as wire;" 1
  assertEqCount "real_echo.marker" rs "pub struct EchoMarker;" 1
  assertEqCount "real_echo.proto_name" rs "pub const ECHO_PROTOCOL_NAME:" 1
  assertEqCount "real_echo.ordinal" rs "pub const ECHO_ECHO_STRING_ORDINAL: u64" 1
  assertEqCount "real_echo.impl_proto_marker" rs "impl ProtocolMarker for EchoMarker" 1
  assertEqCount "real_echo.sync_proxy_type" rs "type SynchronousProxy = EchoSynchronousProxy;" 1
  assertEqCount "real_echo.impl_disc" rs "impl DiscoverableProtocolMarker for EchoMarker" 1
  assertEqCount "real_echo.impl_fidl_proto" rs "impl FidlProtocol for EchoMarker" 1
  assertEqCount "real_echo.control_handle_unit" rs "type ControlHandle<'a> = ();" 1
  assertEqCount "real_echo.no_event_sender" rs "EchoEventSender" 0
  assertEqCount "real_echo.no_control_handle_struct" rs "EchoControlHandle" 0
  assertEqCount "real_echo.impl_async_marker" rs "impl AsyncProtocolMarker for EchoMarker" 1
  assertEqCount "real_echo.coding_table" rs "pub static CODING_TABLE:" 1
  assertEqCount "real_echo.validate_req" rs "pub fn validate_request(" 1
  assertEqCount "real_echo.validate_resp" rs "pub fn validate_response(" 1
  assertEqCount "real_echo.decode_req" rs "pub fn decode_echo_request<'a>(" 1
  assertEqCount "real_echo.async_proxy" rs "pub struct EchoAsyncProxy" 1
  assertEqCount "real_echo.sync_proxy" rs "pub struct EchoSynchronousProxy" 1
  assertEqCount "real_echo.validate_reply" rs "fn validate_reply(" 1
  assertEqCount "real_echo.sync_validate_reply" rs "fn sync_validate_reply(" 1
  return rs

def renderRealDeclPersist (declPath : String) (depPaths : List String := []) : IO String := do
  let declLib ← loadRealIr declPath depPaths
  -- Single-crate `[.server, .persist]` over real `fuchsia.component.decl` succeeds cleanly.
  let mixDeclCfg : CrateConfig := { target := TargetAbi.arm64, facets := [.server, .persist] }
  match emitUnifiedCrate mixDeclCfg declLib with
  | .ok _ => pure ()
  | .error e => throw <| IO.userError s!"FAIL [real decl server+persist]: {e}"
  let cfg : CrateConfig :=
    { target := TargetAbi.arm64
      facets := [.persist]
      crateName := some "fidl_decl_persist" }
  let m ← match emitUnifiedCrate cfg declLib with
    | .ok m => pure m
    | .error e => throw <| IO.userError s!"FAIL [real decl persist emit]: {e}"
  let rs ← match renderUnifiedCrate cfg declLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [real decl persist render]: {e}"
  assertTrue "real_decl.no_unsafe" (!moduleHasUnsafe m)
  assertEqCount "real_decl.magic" rs "pub const PERSIST_MAGIC_HEADER_V2: u64" 1
  assertEqCount "real_decl.coding_table" rs "pub static CODING_TABLE:" 1
  assertEqCount "real_decl.config_value_root" rs "pub const CONFIG_VALUE_CODING_ROOT_IDX: u32 =" 1
  assertEqCount "real_decl.config_value" rs "pub enum ConfigValue<'a>" 1
  assertEqCount "real_decl.config_single" rs "pub enum ConfigSingleValue<'a>" 1
  return rs

def renderSampleUnifiedForHost : IO String := do
  let cfg : CrateConfig :=
    { target := TargetAbi.arm64
      facets := [.types, .codingTable, .server, .asyncClient, .syncClient, .persist]
      crateName := some "fidl_sample_unified" }
  match renderUnifiedCrate cfg sampleUnifiedLib with
  | .ok s => pure s
  | .error e => throw <| IO.userError s!"FAIL [sample host render]: {e}"

/-- Render a self-contained `vx_fidl_host_test` source (`rustc --edition 2024 -D warnings`)
    embedding the unified `fidl_echo` crate (`types + codingTable + server + asyncClient + syncClient`). -/
def renderVxFidlHostTestSrc (echoPath : String) : IO String := do
  let echoLib ← loadRealIr echoPath
  let cfg : CrateConfig :=
    { target := TargetAbi.arm64
      facets := [.types, .codingTable, .server, .asyncClient, .syncClient]
      crateName := some "fidl_echo"
      standaloneModule := false }
  let embeddedBody ← match renderUnifiedCrate cfg echoLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [vx_fidl_host_test echo render]: {e}"
  let header := String.intercalate "\n"
    [ "// Generated host compile + roundtrip test for `vx_fidl_host_test` (`rustc --edition 2024 -D warnings`).",
      "// Note: `vx_fidl_host_test` does not link `vx_fidl_walk`, so this test provides a minimal",
      "// `vx_fidl_walk` shim; the sibling `crate_host_compile_test` compiles the standalone",
      "// `#![no_std]` `#![forbid(unsafe_code)]` `#![deny(warnings)]` `fidl_echo` crate against",
      "// the real `vx_fidl_walk` SDK crate.",
      "",
      "mod vx_fidl_walk {",
      "    pub fn validate_transactional(",
      "        _table: &[u32],",
      "        _root: Option<u32>,",
      "        _two_way: bool,",
      "        _flexible: bool,",
      "        expected_ordinal: u64,",
      "        bytes: &[u8],",
      "        _handles: &[vx_zx::HandleInfo],",
      "    ) -> Option<u32> {",
      "        let ord = vx_fidl_codec::view::u64_at(bytes, 8)?;",
      "        if ord != expected_ordinal { return None; }",
      "        vx_fidl_codec::view::u32_at(bytes, 0)",
      "    }",
      "}",
      "",
      "#[forbid(unsafe_code)]",
      "pub mod fidl_echo {",
      "    use super::vx_fidl_walk;",
      embeddedBody,
      "}",
      "",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_handle_close(_h: u32) -> i32 { 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_handle_replace(h: u32, _r: u32, out: *mut u32) -> i32 { if !out.is_null() { unsafe { *out = h; } } 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_channel_write(_h: u32, _o: u32, _b: *const u8, _nb: u32, _hs: *const u32, _nh: u32) -> i32 { 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_channel_write_etc(_h: u32, _o: u32, _b: *const u8, _nb: u32, _hs: *mut vx_types::ZxHandleDisposition, _nh: u32) -> i32 { 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_channel_read_etc(_h: u32, _o: u32, _b: *mut u8, _hs: *mut vx_types::ZxHandleInfo, _nb: u32, _nh: u32, _ab: *mut u32, _ah: *mut u32) -> i32 { vx_types::ZX_ERR_SHOULD_WAIT }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_channel_call(_h: u32, _o: u32, _d: i64, _a: *const vx_types::ZxChannelCallArgs, _ab: *mut u32, _ah: *mut u32) -> i32 { vx_types::ZX_ERR_TIMED_OUT }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_object_wait_one(_h: u32, _s: u32, _d: i64, _obs: *mut u32) -> i32 { vx_types::ZX_ERR_TIMED_OUT }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_object_wait_async(_h: u32, _p: u32, _k: u64, _s: u32, _o: u32) -> i32 { 0 }",
      "#[unsafe(no_mangle)] pub extern \"C\" fn zx_port_wait(_p: u32, _d: i64, _pkt: *mut vx_types::ZxPortPacket) -> i32 { vx_types::ZX_ERR_TIMED_OUT }",
      "",
      "fn assert_all_marker_traits<M>()",
      "where",
      "    M: vx_fidl::endpoints::ProtocolMarker",
      "        + vx_fidl::endpoints::DiscoverableProtocolMarker",
      "        + vx_fidl::FidlProtocol",
      "        + vx_fidl_async_client::AsyncProtocolMarker,",
      "{}",
      "",
      "fn unwrap_status<T>(r: Result<T, vx_zx::Status>) -> T {",
      "    match r { Ok(v) => v, Err(st) => panic!(\"unexpected status: {}\", st.into_raw()) }",
      "}",
      "",
      "#[test]",
      "fn unified_echo_vx_fidl_host_roundtrip() {",
      "    assert_all_marker_traits::<fidl_echo::EchoMarker>();",
      "    let mut buf: vx_fidl::AlignedBuf<96> = vx_fidl::AlignedBuf::uninit();",
      "    let slice = buf.as_zeroed_mut();",
      "    let n = unwrap_status(fidl_echo::EchoAsyncProxy::encode_echo_string_request_into(7, Some(\"hello\"), slice));",
      "    let mut handles: [vx_zx::HandleInfo; 0] = [];",
      "    let dummy_chan = vx_zx::HandleRef::invalid();",
      "    let req = fidl_echo::decode_echo_request(dummy_chan, &slice[..n], &mut handles).expect(\"decode\");",
      "    match req {",
      "        fidl_echo::EchoRequest::EchoString { txid, value, .. } => {",
      "            assert_eq!(txid, 7);",
      "            assert_eq!(value, Some(\"hello\"));",
      "        }",
      "    }",
      "    let decoded = unwrap_status(fidl_echo::EchoAsyncProxy::decode_echo_string_response(&slice[..n]));",
      "    assert_eq!(decoded, Some(\"hello\"));",
      "}" ]
  return header ++ "\n"

/-- Verify unknown-bit rejection guards for strict `bits` across all 5 Rust facets, including
    `vector<StrictBits>`, `AsyncClient` cursor vs raw/`structVec` paths, `Persist` inline
    (`<= 4`-byte) table/union envelopes, empty (`mask = 0`) and full (`mask = 2^w - 1`) strict
    bits, and omission on flexible `bits`. -/
private def testStrictBitsEncodeGuards : IO Unit := do
  let strict16 : IrBits :=
    { name := "test.bits/Strict16", subtype := "uint16", strict := true, mask := 3,
      members := [{ name := "A", value := "1" }, { name := "B", value := "2" }] }
  let empty8 : IrBits :=
    { name := "test.bits/Empty8", subtype := "uint8", strict := true, mask := 0, members := [] }
  let full8 : IrBits :=
    { name := "test.bits/Full8", subtype := "uint8", strict := true, mask := 255, members := [] }
  let flex16 : IrBits :=
    { name := "test.bits/Flex16", subtype := "uint16", strict := false, mask := 5,
      members := [{ name := "A", value := "1" }] }
  let tS16 : IrType := .identifier strict16.name false (mkShape 2 2 0 0)
  let tE8 : IrType := .identifier empty8.name false (mkShape 1 1 0 0)
  let tF8 : IrType := .identifier full8.name false (mkShape 1 1 0 0)
  let tX16 : IrType := .identifier flex16.name false (mkShape 2 2 0 0)
  let leafMembers : List IrStructMember :=
    [ { name := "s", type := tS16, fieldShape := { offset := 0, padding := 0 } },
      { name := "e", type := tE8, fieldShape := { offset := 2, padding := 0 } },
      { name := "f", type := tF8, fieldShape := { offset := 3, padding := 0 } },
      { name := "x", type := tX16, fieldShape := { offset := 4, padding := 0 } } ]
  let leafStruct : IrStruct :=
    { name := "test.bits/Leaf", members := leafMembers, resource := false, isAnonymous := false,
      shape := mkShape 6 2 0 0 false }
  let tLeaf : IrType := .identifier leafStruct.name false leafStruct.shape
  let tVecS16 : IrType := .vector tS16 (some 4) false (mkShape 16 8 0 8)
  let tVecX16 : IrType := .vector tX16 (some 4) false (mkShape 16 8 0 8)
  let vecHolder : IrStruct :=
    { name := "test.bits/VecHolder"
      members :=
        [ { name := "vs", type := tVecS16, fieldShape := { offset := 0, padding := 0 } },
          { name := "vx", type := tVecX16, fieldShape := { offset := 16, padding := 0 } } ]
      resource := false, isAnonymous := false, shape := mkShape 32 8 0 16 }
  let inlTable : IrTable :=
    { name := "test.bits/InlTable"
      members :=
        [ { ordinal := 1, name := "s", type := tS16 },
          { ordinal := 2, name := "x", type := tX16 } ]
      resource := false, strict := false, shape := mkShape 16 8 0 16 }
  let inlUnion : IrUnion :=
    { name := "test.bits/InlUnion"
      members :=
        [ { ordinal := 1, name := "s", type := tS16 },
          { ordinal := 2, name := "x", type := tX16 } ]
      resource := false, strict := true, isResult := false, shape := mkShape 16 8 0 0 }
  let scalarPayload (nm : String) : IrStruct :=
    { name := nm, members := leafMembers, resource := false, isAnonymous := true,
      shape := mkShape 6 2 0 0 false }
  let rawReq : IrStruct :=
    { name := "test.bits/SendRawRequest"
      members :=
        [ { name := "s", type := tS16, fieldShape := { offset := 0, padding := 6 } },
          { name := "items", type := .vector tLeaf (some 4) false (mkShape 16 8 0 24),
            fieldShape := { offset := 8, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 24 8 0 24 true }
  let vecEv : IrStruct :=
    { name := "test.bits/OnVecEvent", members := vecHolder.members, resource := false,
      isAnonymous := true, shape := vecHolder.shape }
  let holderReq : IrStruct :=
    { name := "test.bits/UseHolderRequest"
      members := [{ name := "h", type := .identifier vecHolder.name false vecHolder.shape,
                    fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := vecHolder.shape }
  let sendScalarReq := scalarPayload "test.bits/SendScalarRequest"
  let onScalarEv := scalarPayload "test.bits/OnScalarEvent"
  let proto : IrProtocol :=
    { name := "test.bits/BitsSvc", openness := "closed"
      methods :=
        [ { name := "SendScalar", ordinal := 1, strict := true,
            hasRequest := true, requestPayload := some (.identifier sendScalarReq.name false sendScalarReq.shape),
            hasResponse := false, responsePayload := none },
          { name := "SendRaw", ordinal := 2, strict := true,
            hasRequest := true, requestPayload := some (.identifier rawReq.name false rawReq.shape),
            hasResponse := false, responsePayload := none },
          { name := "UseHolder", ordinal := 3, strict := true,
            hasRequest := true, requestPayload := some (.identifier holderReq.name false holderReq.shape),
            hasResponse := false, responsePayload := none },
          { name := "OnScalar", ordinal := 4, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier onScalarEv.name false onScalarEv.shape) },
          { name := "OnVec", ordinal := 5, strict := true,
            hasRequest := false, requestPayload := none,
            hasResponse := true, responsePayload := some (.identifier vecEv.name false vecEv.shape) } ] }
  let bitsList := [strict16, empty8, full8, flex16]
  let protoLib : IrLibrary :=
    { name := "test.bits", protocols := [proto]
      structs := [leafStruct, vecHolder, sendScalarReq, rawReq, holderReq, onScalarEv, vecEv]
      tables := [inlTable], unions := [inlUnion], enums := [], bits := bitsList }
  let protoRs ← match renderUnifiedCrate { target := TargetAbi.arm64, facets := [.server, .asyncClient, .syncClient] } protoLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [strict_bits proto]: {e}"
  let persistLib : IrLibrary :=
    { name := "test.bits", protocols := []
      structs := [leafStruct], tables := [inlTable], unions := [inlUnion],
      enums := [], bits := bitsList }
  let persistRs ← match renderUnifiedCrate { target := TargetAbi.arm64, facets := [.persist] } persistLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"FAIL [strict_bits persist]: {e}"
  let fnBody (src sig : String) : String :=
    let rest := ((src.splitOn sig).drop 1).headD ""
    ((rest.splitOn "\n    #[").headD rest).splitOn "\n}\n" |>.headD rest
  let implEncodeBody (src tyName : String) : String :=
    let implBlocks := (src.splitOn s!"impl {tyName} \{\n").drop 1
    let hit := implBlocks.findSome? (fun blk =>
      let body := (blk.splitOn "\n}\n").headD blk
      match (body.splitOn "fn encode_at").drop 1 with
      | [] => none
      | encRest :: _ => some (((encRest.splitOn "\n    #[").headD encRest).splitOn "\n    pub" |>.headD encRest))
    hit.getD ""
  let syncProxy := ((protoRs.splitOn "impl BitsSvcSynchronousProxy {\n").drop 1).headD ""
  let syncProxy := (syncProxy.splitOn "\n}\n").headD syncProxy
  let asyncProxy := ((protoRs.splitOn "impl BitsSvcAsyncProxy {\n").drop 1).headD ""
  let asyncProxy := (asyncProxy.splitOn "\n}\n").headD asyncProxy
  -- Every strict bits encode path rejects unknown bits; flexible, full-mask, and vacuous `!0u8` are absent.
  for (lbl, body) in
    [ ("codec.leaf", implEncodeBody protoRs "Leaf")
    , ("async.scalar", fnBody asyncProxy "pub fn encode_send_scalar_request_into(")
    , ("async.raw", fnBody asyncProxy "pub fn encode_send_raw_request_into(")
    , ("sync.scalar", fnBody syncProxy "pub fn send_scalar(")
    , ("sync.raw", fnBody syncProxy "pub fn send_raw_into(")
    , ("server.scalar", fnBody protoRs "pub fn send_on_scalar_into(")
    , ("persist.leaf", implEncodeBody persistRs "Leaf") ] do
    assertTrue s!"{lbl}.nonempty" (!body.isEmpty)
    assertTrue s!"{lbl}.checks_strict16" (containsSubstr body "& !3u16 != 0" && containsSubstr body "Status::INVALID_ARGS")
    assertTrue s!"{lbl}.no_flex_guard" (!containsSubstr body "!5u16")
    assertTrue s!"{lbl}.no_full_guard" (!containsSubstr body "!255u8")
    assertTrue s!"{lbl}.no_vacuous_zero_mask" (!containsSubstr body "!0u8")
    assertTrue s!"{lbl}.checks_empty8" (containsSubstr body "e.bits() != 0" || containsSubstr body "e.0 != 0")
  -- Vector-of-strict-bits guards in `Types/Codec` (`VecHolder::encode_at`) and `Server` (`send_on_vec_into`).
  let srvVecBody := fnBody protoRs "pub fn send_on_vec_into("
  assertTrue "server.vec.checks_strict16" (containsSubstr srvVecBody "__curry_bv.bits() & !3u16 != 0")
  assertTrue "codec.vec.checks_strict16" (containsSubstr protoRs "__ct_bv.bits() & !3u16 != 0")
  -- `Persist` inline (`<= 4`-byte) table & union envelope encode paths check strict bits before writing the header.
  let persistTblEnc := implEncodeBody persistRs "InlTable"
  assertTrue "persist.table.inline_guard"
    (containsSubstr persistTblEnc "& !3u16 != 0" &&
     containsSubstr persistTblEnc "Status::INVALID_ARGS" &&
     containsSubstr persistTblEnc "write_envelope_inline(")
  let persistUniEnc := implEncodeBody persistRs "InlUnion"
  assertTrue "persist.union.inline_guard"
    (containsSubstr persistUniEnc "& !3u16 != 0" &&
     containsSubstr persistUniEnc "Status::INVALID_ARGS" &&
     containsSubstr persistUniEnc "write_union_inline(")
  -- No spurious guards anywhere in either crate for flexible/full/zero-mask bits.
  assertTrue "all.no_flex_guard" (!containsSubstr protoRs "!5u16" && !containsSubstr persistRs "!5u16")
  assertTrue "all.no_full_guard" (!containsSubstr protoRs "!255u8" && !containsSubstr persistRs "!255u8")
  assertTrue "all.no_vacuous_zero_mask" (!containsSubstr protoRs "!0u8" && !containsSubstr persistRs "!0u8")

end FidlgenCurry.Codegen.Rust.Crate.Tests

def main (args : List String) : IO Unit := do
  match args with
  | ["--render-echo-deny-warnings", echoPath, outPath] =>
    let rs ← FidlgenCurry.Codegen.Rust.Crate.Tests.checkAndRenderRealEcho echoPath
    IO.FS.writeFile outPath ("#![deny(warnings)]\n" ++ rs)
  | ["--render-sample-deny-warnings", outPath] =>
    let rs ← FidlgenCurry.Codegen.Rust.Crate.Tests.renderSampleUnifiedForHost
    IO.FS.writeFile outPath ("#![deny(warnings)]\n" ++ rs)
  | "--render-decl-persist-deny-warnings" :: declPath :: rest =>
    match rest.reverse with
    | outPath :: revDeps =>
      let rs ← FidlgenCurry.Codegen.Rust.Crate.Tests.renderRealDeclPersist declPath revDeps.reverse
      IO.FS.writeFile outPath ("#![deny(warnings)]\n" ++ rs)
    | [] => throw <| IO.userError "missing output path for --render-decl-persist-deny-warnings"
  | ["--render-vx-fidl-host-test", echoPath, outPath] =>
    let rs ← FidlgenCurry.Codegen.Rust.Crate.Tests.renderVxFidlHostTestSrc echoPath
    IO.FS.writeFile outPath rs
  | ["--check-real-result-aliases-and-render-ui-activity", schedPath, ioFsPath, unknownPath, uiActPath, outPath] =>
    let rs ← FidlgenCurry.Codegen.Rust.Crate.Tests.checkRealResultAliasIrs schedPath ioFsPath unknownPath uiActPath
    IO.FS.writeFile outPath ("#![deny(warnings)]\n" ++ rs)
  | _ =>
    FidlgenCurry.Codegen.Rust.Crate.Tests.testSampleUnifiedMultiFacet
    FidlgenCurry.Codegen.Rust.Crate.Tests.testPersistComposition
    FidlgenCurry.Codegen.Rust.Crate.Tests.testResultAliasDisambiguation
    FidlgenCurry.Codegen.Rust.Crate.Tests.testStrictBitsEncodeGuards
    IO.println "PASS: Unified Rust Crate Assembler tests (multi-facet closure, dedup, disambiguation, TargetAbi, persist, result aliases)"
