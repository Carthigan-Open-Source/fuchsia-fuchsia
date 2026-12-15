/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import Lean.Data.Json
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Classify
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Types
import tools.fidl.fidlgen_curry.codegen.rust.facets.sync_client.Transport
import tools.fidl.fidlgen_curry.codegen.rust.facets.sync_client.SyncClient

/-!
# Unit, Real-IR & Safety Tests for the `SyncClient` Rust AST Facet

Exercises:
1. One-way calls (`Channel::write` / `send_oneway`) -- empty payload, typed handle
   (`ServerEnd<M>`), and OOL string payload (`_into` + stack wrapper).
2. Two-way calls (`Channel::call` / `call_two_way`) -- borrowed optional string
   response, `status: int32 -> Result<(), Status>`, safe coding-table validation
   (`<vcrate>::validate_response`), and automatic `Imports.deriveImportPlan`.
3. Response handle extraction (`Channel::call` + `pack_reply_handle_infos` +
   schema-order `ObjectType` tagging + `validate_reply_handles` + `DecodeCursor`)
   with ZERO `unsafe` blocks and `#![forbid(unsafe_code)]`.
4. Error-syntax result unions (`Result<T, E>` + `pub type <P><M>Result`) -- both
   0-handle (`framework_error`) and handle-bearing.
5. Fail-closed unknown primitive subtype classification (`primOfSubtype?` -> `.raw`).
6. Real `fidlc` IR end-to-end emission & verification over `fidl.examples.routing.echo`,
   `fuchsia.ldsvc`, `fuchsia.paver`, and `fuchsia.process`.
-/

open Lean (Json)
open FidlgenCurry.Ir
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.Facets.SyncClient

namespace FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests

private def assertEq [BEq α] [Repr α] (label : String) (actual expected : α) : IO Unit := do
  if actual != expected then
    throw <| IO.userError
      s!"FAIL [{label}]\n--- actual ---\n{repr actual}\n--- expected ---\n{repr expected}"

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def assertSafeModule (label : String) (mod : RustModule) (code : String) : IO Unit := do
  assertTrue s!"{label}.ast_no_unsafe" (!moduleHasUnsafe mod)
  assertTrue s!"{label}.forbid_unsafe_attr" (containsSubstr code "#![forbid(unsafe_code)]")
  assertTrue s!"{label}.no_unsafe_block_text" (!containsSubstr code "unsafe {")
  assertTrue s!"{label}.no_unsafe_fn_text" (!containsSubstr code "unsafe fn")
  let plan := deriveImportPlan mod
  assertTrue s!"{label}.no_dup_status"
    (!plan.uses.any (fun u => u.modulePath == ["vx_zx"] && u.items.any (·.name == "Status")))
  assertTrue s!"{label}.no_dup_aligned_buf"
    (!plan.uses.any (fun u => u.modulePath == ["vx_fidl"] && u.items.any (·.name == "AlignedBuf")))

private def mkShape (inl align : Nat) (maxH : Nat := 0) (maxOol : Nat := 0) : IrTypeShapeV2 :=
  { inlineSize := inl, alignment := align, depth := 0
    maxHandles := maxH, maxOutOfLine := maxOol, hasPadding := false, hasFlexibleEnvelope := false }

/-! ### Synthetic Unit Tests (Edge Cases: Events, Framework Error, Boxed Handles, Fail-Closed) -/

private def syntheticEventAndErrorLib : IrLibrary :=
  let cfgEnum : IrEnum :=
    { name := "test.syn/Mode", subtype := "uint32", strict := true
      members := [{ name := "Fast", value := "1" }, { name := "Safe", value := "2" }] }
  let startData : IrStruct :=
    { name := "test.syn/StartData"
      members :=
        [ { name := "vmo", type := .handle "vmo" 3 0 false (mkShape 4 4 1 0), fieldShape := { offset := 0, padding := 0 } },
          { name := "bootstrap", type := .handle "channel" 4 0 false (mkShape 4 4 1 0), fieldShape := { offset := 4, padding := 0 } },
          { name := "opt_ep", type := .handle "eventpair" 16 0 true (mkShape 4 4 1 0), fieldShape := { offset := 8, padding := 4 } },
          { name := "stack_size", type := .primitive "uint64" (mkShape 8 8), fieldShape := { offset := 16, padding := 0 } } ]
      resource := true, isAnonymous := false, shape := mkShape 24 8 3 0 }
  let pingMethod : IrMethod :=
    { name := "Ping", ordinal := 0x1111222233334444, strict := true
      hasRequest := true, requestPayload := none, hasResponse := false, responsePayload := none }
  let onEvent : IrMethod :=
    { name := "OnReady", ordinal := 0x5555666677778888, strict := true
      hasRequest := false, requestPayload := none, hasResponse := true, responsePayload := none }
  let createResp : IrStruct :=
    { name := "test.syn/SvcCreateResponse"
      members :=
        [ { name := "status", type := .primitive "int32" (mkShape 4 4), fieldShape := { offset := 0, padding := 4 } },
          { name := "data", type := .identifier startData.name true (mkShape 8 8 3 24), fieldShape := { offset := 8, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 16 8 3 24 }
  let fetchReq : IrStruct :=
    { name := "test.syn/SvcFetchVmoRequest"
      members :=
        [ { name := "id", type := .primitive "uint32" (mkShape 4 4), fieldShape := { offset := 0, padding := 0 } },
          { name := "token", type := .handle "event" 5 0 false (mkShape 4 4 1 0), fieldShape := { offset := 4, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 8 4 1 0 }
  let fetchOk : IrStruct :=
    { name := "test.syn/Svc_FetchVmo_Response"
      members := [{ name := "vmo", type := .handle "vmo" 3 0 false (mkShape 4 4 1 0), fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := true, shape := mkShape 4 4 1 0 }
  let fetchRes : IrUnion :=
    { name := "test.syn/Svc_FetchVmo_Result"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier fetchOk.name false fetchOk.shape },
          { ordinal := 2, name := "err", type := .primitive "uint32" (mkShape 4 4) },
          { ordinal := 3, name := "framework_err", type := .internal "framework_error" (mkShape 4 4) } ]
      strict := true, resource := true, isResult := true, shape := mkShape 16 8 1 0 }
  let pointStruct : IrStruct :=
    { name := "test.syn/Point"
      members :=
        [ { name := "x", type := .primitive "int32" (mkShape 4 4), fieldShape := { offset := 0, padding := 0 } },
          { name := "y", type := .primitive "int32" (mkShape 4 4), fieldShape := { offset := 4, padding := 0 } } ]
      resource := false, isAnonymous := false, shape := mkShape 8 4 }
  let structWithStr : IrStruct :=
    { name := "test.syn/StructWithString"
      members :=
        [ { name := "tag", type := .primitive "uint32" (mkShape 4 4), fieldShape := { offset := 0, padding := 4 } },
          { name := "label", type := .string (some 32) false (mkShape 16 8 0 32), fieldShape := { offset := 8, padding := 0 } } ]
      resource := false, isAnonymous := false, shape := mkShape 24 8 0 32 }
  let twoBoxesResp : IrStruct :=
    { name := "test.syn/SvcTwoBoxesResponse"
      members :=
        [ { name := "tok", type := .handle "event" 5 0 false (mkShape 4 4 1 0), fieldShape := { offset := 0, padding := 4 } },
          { name := "a", type := .identifier pointStruct.name true (mkShape 8 8 0 8), fieldShape := { offset := 8, padding := 0 } },
          { name := "b", type := .identifier pointStruct.name true (mkShape 8 8 0 8), fieldShape := { offset := 16, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 24 8 1 16 }
  let boxStrResp : IrStruct :=
    { name := "test.syn/SvcBoxStrResponse"
      members :=
        [ { name := "tok", type := .handle "event" 5 0 false (mkShape 4 4 1 0), fieldShape := { offset := 0, padding := 4 } },
          { name := "item", type := .identifier structWithStr.name true (mkShape 8 8 0 56), fieldShape := { offset := 8, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 16 8 1 56 }
  let emptyOk : IrStruct :=
    { name := "test.syn/Svc_FailFlat_Response"
      members := [], resource := false, isAnonymous := true, isEmptySuccessStruct := true, shape := mkShape 1 1 }
  let errStrTy : IrType := .string (some 64) false (mkShape 16 8 0 64)
  let failFlatRes : IrUnion :=
    { name := "test.syn/Svc_FailFlat_Result"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier emptyOk.name false emptyOk.shape },
          { ordinal := 2, name := "err", type := errStrTy } ]
      strict := true, resource := false, isResult := true, shape := mkShape 16 8 0 80 }
  let failHandleRes : IrUnion :=
    { name := "test.syn/Svc_FailHandle_Result"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier fetchOk.name false fetchOk.shape },
          { ordinal := 2, name := "err", type := errStrTy } ]
      strict := true, resource := true, isResult := true, shape := mkShape 16 8 1 80 }
  let flexUnknownUnion : IrUnion :=
    { name := "test.syn/FlexItem"
      members :=
        [ { ordinal := 1, name := "unknown", type := .primitive "uint32" (mkShape 4 4) },
          { ordinal := 2, name := "text", type := errStrTy } ]
      strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 80 }
  let sendUnionReq : IrStruct :=
    { name := "test.syn/SvcSendUnionRequest"
      members := [{ name := "item", type := .identifier flexUnknownUnion.name false flexUnknownUnion.shape, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 80 }
  { name := "test.syn"
    protocols :=
      [ { name := "test.syn/Svc", openness := "open"
          discoverableName := some "test.syn.CustomSvc"
          methods :=
            [ pingMethod, onEvent,
              { name := "CreateWithoutStarting", ordinal := 0x1001000000000002, strict := true
                hasRequest := true, requestPayload := none, hasResponse := true
                responsePayload := some (.identifier createResp.name false createResp.shape) },
              { name := "FetchVmo", ordinal := 0x1001000000000004, strict := false
                hasRequest := true, requestPayload := some (.identifier fetchReq.name false fetchReq.shape)
                hasResponse := true, responsePayload := some (.identifier fetchRes.name false fetchRes.shape) },
              { name := "GetTwoBoxes", ordinal := 0x1001000000000005, strict := true
                hasRequest := true, requestPayload := none, hasResponse := true
                responsePayload := some (.identifier twoBoxesResp.name false twoBoxesResp.shape) },
              { name := "GetBoxedStr", ordinal := 0x1001000000000006, strict := true
                hasRequest := true, requestPayload := none, hasResponse := true
                responsePayload := some (.identifier boxStrResp.name false boxStrResp.shape) },
              { name := "FailFlat", ordinal := 0x1001000000000007, strict := true
                hasRequest := true, requestPayload := none, hasResponse := true
                responsePayload := some (.identifier failFlatRes.name false failFlatRes.shape) },
              { name := "FailHandle", ordinal := 0x1001000000000008, strict := true
                hasRequest := true, requestPayload := none, hasResponse := true
                responsePayload := some (.identifier failHandleRes.name false failHandleRes.shape) },
              { name := "SendUnion", ordinal := 0x1001000000000009, strict := true
                hasRequest := true, requestPayload := some (.identifier sendUnionReq.name false sendUnionReq.shape)
                hasResponse := false, responsePayload := none } ] } ]
    structs := [startData, pointStruct, structWithStr, createResp, fetchReq, fetchOk,
                twoBoxesResp, boxStrResp, emptyOk, sendUnionReq]
    tables := [], unions := [fetchRes, failFlatRes, failHandleRes, flexUnknownUnion],
    enums := [cfgEnum], bits := [] }

private def testSyntheticEdgeCases : IO Unit := do
  -- Fail-closed unknown primitive subtype.
  assertEq "prim.unknown_none" (primOfSubtype? "int128") none
  assertEq "prim.classify_unknown_raw"
    (classifyType syntheticEventAndErrorLib [] (.primitive "int128" (mkShape 16 16))) .raw

  let cfg : SyncClientConfig := { validatorCrate := "syn_fidl" }
  let mod := emitSyncClientModule cfg syntheticEventAndErrorLib
  let code := renderSyncClientModule cfg syntheticEventAndErrorLib 160
  assertSafeModule "syn" mod code

  -- Events skipped; one-way uses `send_oneway` -> `chan.write`.
  assertTrue "syn.event_skipped" (!containsSubstr code "fn on_ready")
  assertTrue "syn.ping_oneway" (containsSubstr code "pub fn ping(&self) -> Result<(), Status>")
  assertTrue "syn.chan_write" (containsSubstr code "chan.write_etc(buf, handles)")
  -- `send_oneway` and `validate_reply_handles` are `#[doc(hidden)] pub fn` even when `standalonePub = false`.
  assertTrue "syn.pub_send_oneway_default"
    (containsSubstr code "#[doc(hidden)]\n#[curry::verified]\npub fn send_oneway(")
  assertTrue "syn.pub_validate_reply_handles_default"
    (containsSubstr code "#[doc(hidden)]\n#[curry::verified]\npub fn validate_reply_handles(")

  -- Handle-bearing responses use safe `Channel::call` + safe coding-table validator `syn_fidl::validate_response`.
  assertTrue "syn.safe_validate_response" (containsSubstr code "syn_fidl::validate_response(buf, handle_infos)")
  assertTrue "syn.no_call_uninit" (!containsSubstr code "call_uninit")
  assertTrue "syn.create_boxed_sig"
    (containsSubstr code "pub fn create_without_starting(&self) -> Result<(Result<(), Status>, Option<StartData>), Status>")
  assertTrue "syn.fetch_vmo_alias"
    (containsSubstr code "pub type SvcFetchVmoResult = Result<Vmo, u32>;")
  assertTrue "syn.fetch_vmo_sig"
    (containsSubstr code "pub fn fetch_vmo(&self, id: u32, token: Event) -> Result<SvcFetchVmoResult, Status>")
  assertTrue "syn.framework_err" (containsSubstr code "Status::NOT_SUPPORTED")
  -- Direct `IrProtocol.discoverableName` fallback when `cfg.discoverables = []`.
  assertTrue "syn.direct_discoverable_name"
    (containsSubstr code "pub const SVC_PROTOCOL_NAME: &str = \"test.syn.CustomSvc\";")
  -- `(box<Point>, box<Point>)` advances `cur.ool` by `al8 8 = 8` before decoding `b`.
  assertTrue "syn.two_boxes_sig"
    (containsSubstr code "pub fn get_two_boxes(&self) -> Result<(Event, Option<Point>, Option<Point>), Status>")
  assertTrue "syn.two_boxes_advances_cur_ool"
    (containsSubstr code "let f_a_bo = cur.advance_ool(8)?;")
  -- `box<StructWithString>` advances `cur.ool` by `al8 24 = 24` before `take_str_present` decodes `label`.
  assertTrue "syn.box_str_sig"
    (containsSubstr code "pub fn get_boxed_str<'a>(&self, resp_buf: &'a mut [u8], resp_handles: &'a mut [HandleInfo]) -> Result<(Event, Option<StructWithString<'a>>), Status>")
  assertTrue "syn.box_str_advances_24_before_str"
    (containsSubstr code "let f_item_bo = cur.advance_ool(24)?;")
  assertTrue "syn.box_str_decodes_inner_str"
    (containsSubstr code "let f_item_label = cur.take_str_present(f_item_bo + 8, 32).ok_or(Status::INVALID_ARGS)?;")
  assertTrue "syn.closes_handles_on_validate_err"
    (containsSubstr code "if let Err(err) = validate_reply_handles(reply, SVC_GET_BOXED_STR_ORDINAL, hslice) {\n            close_handle_infos(hslice);\n            return Err(err);\n        }")
  assertTrue "syn.uses_resp_cursor_guard"
    (containsSubstr code "struct SyncRespCursorGuard<'a>(DecodeCursor<'a>);")
  -- OOL `error string` computes `errOol = 32 + al8 16 = 48` (never hardcoded `32`) on both flat and cursor result unions.
  assertTrue "syn.fail_flat_alias"
    (containsSubstr code "pub type SvcFailFlatResult<'a> = Result<(), &'a str>;")
  assertTrue "syn.fail_flat_ool_48"
    (containsSubstr code "let mut err_val_ool: usize = 48;")
  assertTrue "syn.fail_flat_take_str_32"
    (containsSubstr code "let err_val: &'a str = take_str_present(reply, 32, &mut err_val_ool, 64).ok_or(Status::INVALID_ARGS)?;")
  assertTrue "syn.fail_handle_alias"
    (containsSubstr code "pub type SvcFailHandleResult<'a> = Result<Vmo, &'a str>;")
  assertTrue "syn.fail_handle_ool_48"
    (containsSubstr code "let mut cur = SyncRespCursorGuard::new(reply, hslice, 48)?;")
  -- Empty flexible enum (`en.members.isEmpty`) lowers to `.raw` and disqualifies simple struct/union/table.
  let emptyEn : IrEnum := { name := "test.empty/EmptyFlex", subtype := "uint32", strict := false, members := [] }
  let emptySt : IrStruct :=
    { name := "test.empty/Wrap",
      members := [{ name := "e", type := .identifier emptyEn.name false (mkShape 4 4 0 0), fieldShape := { offset := 0, padding := 0 } }],
      resource := false, isAnonymous := false, shape := mkShape 4 4 0 0 }
  let emptyUn : IrUnion :=
    { name := "test.empty/Choice",
      members := [{ ordinal := 1, name := "e", type := .identifier emptyEn.name false (mkShape 4 4 0 0) }],
      strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 8 }
  let emptyLib : IrLibrary :=
    { name := "test.empty", protocols := [], structs := [emptySt], tables := [], unions := [emptyUn],
      enums := [emptyEn], bits := [] }
  assertTrue "syn.empty_enum_raw"
    (classifyType emptyLib [] (.identifier emptyEn.name false (mkShape 4 4 0 0)) == .raw)
  assertTrue "syn.empty_enum_not_simple_struct" (!isSimpleSyncStruct emptyLib [] emptySt)
  assertTrue "syn.empty_enum_not_simple_union" (!isSimpleSyncUnion emptyLib emptyUn)
  -- Flexible union with member `unknown` delegates directly to `Types`'s `encode_at` (never hardcoding `FlexItem::Unknown`).
  let modUnknown := emitSyncClientModule { cfg with includeUnknownUnionArm := true } syntheticEventAndErrorLib
  let codeUnknown := renderModule modUnknown 160
  assertTrue "syn.union_delegates_encode_at"
    (containsSubstr codeUnknown "item.encode_at(req_buf, 16, &mut ool)?;")
  assertTrue "syn.union_no_hardcoded_unknown_arm"
    (!containsSubstr codeUnknown "FlexItem::Unknown")
  -- Deep (> 4-level) nested table checks succeed under `codecFuel` (`32`).
  let leafTbl : IrTable :=
    { name := "test.tbl/T6", members := [{ ordinal := 1, name := "s", type := .string (some 16) false (mkShape 16 8 0 16) }],
      strict := false, resource := false, shape := mkShape 16 8 0 24 }
  let mkWrapTbl (idx : Nat) (childName : String) : IrTable :=
    { name := s!"test.tbl/T{idx}",
      members := [{ ordinal := 1, name := "sub", type := .identifier childName false (mkShape 16 8 0 32) }],
      strict := false, resource := false, shape := mkShape 16 8 0 40 }
  let t5 := mkWrapTbl 5 leafTbl.name
  let t4 := mkWrapTbl 4 t5.name
  let t3 := mkWrapTbl 3 t4.name
  let t2 := mkWrapTbl 2 t3.name
  let t1 := mkWrapTbl 1 t2.name
  let deepTblLib : IrLibrary :=
    { name := "test.tbl", protocols := [], structs := [], tables := [t1, t2, t3, t4, t5, leafTbl],
      unions := [], enums := [], bits := [] }
  assertTrue "syn.deep_table_simple" (isSimpleSyncTable deepTblLib t1)
  assertTrue "syn.deep_table_borrows" (tableBorrows deepTblLib t1)

  -- Embeddability options (`emitMarkers := false`, `emitEncodedResponse := false`, `standalonePub := true`).
  let embedCfg : SyncClientConfig :=
    { validatorCrate := "syn_fidl", standalonePub := true, emitMarkers := false, emitEncodedResponse := false }
  let items := emitSyncClientItems embedCfg syntheticEventAndErrorLib
  assertTrue "embed.no_unsafe" (!itemsHasUnsafe items)
  let rendered := String.intercalate "\n\n" (items.map (renderItem · 120))
  assertTrue "embed.no_encoded_resp" (!containsSubstr rendered "struct EncodedResponse")
  assertTrue "embed.no_marker_struct" (!containsSubstr rendered "struct SvcMarker")
  assertTrue "embed.pub_send_oneway" (containsSubstr rendered "#[doc(hidden)]\n#[curry::verified]\npub fn send_oneway(")

  -- Configurable helper names (`sendOnewayFnName`, `validateReplyFnName`) emit both definitions and
  -- call sites directly without AST post-processing.
  let customHelperCfg : SyncClientConfig :=
    { validatorCrate := "syn_fidl"
      sendOnewayFnName := "sync_send_oneway"
      validateReplyFnName := "sync_validate_reply" }
  let customItems := emitSyncClientItems customHelperCfg syntheticEventAndErrorLib
  assertTrue "custom_helpers.no_unsafe" (!itemsHasUnsafe customItems)
  let customRendered := String.intercalate "\n\n" (customItems.map (renderItem · 120))
  assertTrue "custom_helpers.def_send_oneway"
    (containsSubstr customRendered "#[doc(hidden)]\n#[curry::verified]\npub fn sync_send_oneway(")
  assertTrue "custom_helpers.call_send_oneway" (containsSubstr customRendered "sync_send_oneway(&self.channel,")
  assertTrue "custom_helpers.no_default_send_oneway" (!containsSubstr customRendered "fn send_oneway(")
  assertTrue "custom_helpers.def_validate_reply" (containsSubstr customRendered "fn sync_validate_reply(")
  assertTrue "custom_helpers.call_validate_reply" (containsSubstr customRendered "sync_validate_reply(reply, ordinal)?;")
  assertTrue "custom_helpers.no_default_validate_reply" (!containsSubstr customRendered "fn validate_reply(")

  -- Reserved inherent proxy method names and request local bindings never collide.
  assertEq "ident.method_new" (clientMethodIdent "New") "new_"
  assertEq "ident.method_into_channel" (clientMethodIdent "IntoChannel") "into_channel_"
  assertEq "ident.method_channel" (clientMethodIdent "Channel") "channel_"
  for reservedParam in ["ool", "hcount", "req_slice", "req_storage"] do
    assertEq s!"ident.param_{reservedParam}" (clientParamIdent reservedParam) s!"{reservedParam}_"

  -- `.structVec` lifetime gating: lifetime-free `&[Point]` vs borrowing `&[StructWithString<'_>]`.
  let pointVecIrTy : IrType :=
    .vector (.identifier "test.syn/Point" false (mkShape 8 4)) (some 8) false (mkShape 16 8 0 64)
  let strStructVecIrTy : IrType :=
    .vector (.identifier "test.syn/StructWithString" false (mkShape 24 8 0 32)) (some 4) false (mkShape 16 8 0 224)
  let pointVecTy := classifyType syntheticEventAndErrorLib [] pointVecIrTy
  let strStructVecTy := classifyType syntheticEventAndErrorLib [] strStructVecIrTy
  assertEq "structVec.non_borrowing_param" pointVecTy.paramTy
    (.ref none false (.slice (RustTy.named (RustPath.plain "Point") [])))
  assertEq "structVec.borrowing_param" strStructVecTy.paramTy
    (.ref none false (.slice (RustTy.named (RustPath.plain "StructWithString") [.lifetime "_"])))

  -- No premature mid-struct `cur.disarm()` in `encFallback` before sibling typed/handle fields,
  -- unknown flexible union/table envelopes advance `tag_ool` & `tag_hidx`, and 20-deep OOL handle
  -- tagging succeeds under `maxOolDepth = 32`.
  let structVecReq : IrStruct :=
    { name := "test.syn/SendStructVecsReq"
      members :=
        [ { name := "pts", type := pointVecIrTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "labeled", type := strStructVecIrTy, fieldShape := { offset := 16, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 32 8 0 288 }
  let flexResTable : IrTable :=
    { name := "test.syn/FlexResTable"
      members := [{ ordinal := 1, name := "x", type := .primitive "uint32" (mkShape 4 4) }]
      strict := false, resource := true, shape := mkShape 16 8 1 24 }
  let mixedFallbackResp : IrStruct :=
    { name := "test.syn/MixedFallbackResp"
      members :=
        [ { name := "items",
            type := .vector (.string (some 16) false (mkShape 16 8 0 16)) (some 4) false (mkShape 16 8 0 128),
            fieldShape := { offset := 0, padding := 0 } },
          { name := "vmo", type := .handle "vmo" 3 0 false (mkShape 4 4 1 0),
            fieldShape := { offset := 16, padding := 0 } },
          { name := "mode", type := .identifier "test.syn/Mode" false (mkShape 4 4),
            fieldShape := { offset := 20, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 24 8 1 128 }
  let unknownEnvThenHandleResp : IrStruct :=
    { name := "test.syn/UnknownEnvThenHandleResp"
      members :=
        [ { name := "u", type := .identifier "test.syn/FlexItem" false (mkShape 16 8 0 80),
            fieldShape := { offset := 0, padding := 0 } },
          { name := "tbl", type := .identifier flexResTable.name false flexResTable.shape,
            fieldShape := { offset := 16, padding := 0 } },
          { name := "vmo", type := .handle "vmo" 3 0 false (mkShape 4 4 1 0),
            fieldShape := { offset := 32, padding := 4 } } ]
      resource := true, isAnonymous := true, shape := mkShape 40 8 2 104 }
  let deepLeaf : IrStruct :=
    { name := "test.syn/DeepBox20"
      members := [{ name := "vmo", type := .handle "vmo" 3 0 false (mkShape 4 4 1 0), fieldShape := { offset := 0, padding := 4 } }]
      resource := true, isAnonymous := false, shape := mkShape 8 8 1 0 }
  let deepChain : List IrStruct :=
    (List.range 19).reverse.map (fun idx =>
      let curIdx := idx + 1
      let childName := s!"test.syn/DeepBox{curIdx + 1}"
      { name := s!"test.syn/DeepBox{curIdx}"
        members := [{ name := "next", type := .identifier childName true (mkShape 8 8 1 16), fieldShape := { offset := 0, padding := 0 } }]
        resource := true, isAnonymous := (curIdx == 1), shape := mkShape 8 8 1 16 })
  let edgeProto : IrProtocol :=
    { name := "test.syn/Edge", openness := "open"
      methods :=
        [ { name := "New", ordinal := 0x2002000000000001, strict := true
            hasRequest := true, requestPayload := none, hasResponse := true
            responsePayload := some (.identifier mixedFallbackResp.name false mixedFallbackResp.shape) },
          { name := "UnknownThenVmo", ordinal := 0x2002000000000002, strict := true
            hasRequest := true, requestPayload := none, hasResponse := true
            responsePayload := some (.identifier unknownEnvThenHandleResp.name false unknownEnvThenHandleResp.shape) },
          { name := "DeepHandle20", ordinal := 0x2002000000000003, strict := true
            hasRequest := true, requestPayload := none, hasResponse := true
            responsePayload := some (.identifier "test.syn/DeepBox1" false (mkShape 8 8 1 16)) },
          { name := "SendStructVecs", ordinal := 0x2002000000000004, strict := true
            hasRequest := true, requestPayload := some (.identifier structVecReq.name false structVecReq.shape)
            hasResponse := false, responsePayload := none } ] }
  let edgeLib : IrLibrary :=
    { syntheticEventAndErrorLib with
      protocols := [edgeProto]
      structs := syntheticEventAndErrorLib.structs ++ [structVecReq, mixedFallbackResp, unknownEnvThenHandleResp, deepLeaf] ++ deepChain
      tables := [flexResTable] }
  let edgeMod := emitSyncClientModule cfg edgeLib
  let edgeCode := renderModule edgeMod 160
  assertSafeModule "edge" edgeMod edgeCode
  assertTrue "edge.reserved_new_method" (containsSubstr edgeCode "pub fn new_<'a>(")
  assertTrue "edge.struct_vec_sigs"
    (containsSubstr edgeCode "pts: &[Point], labeled: &[StructWithString<'_>]")
  -- Opaque handle-bearing responses fail closed (closing handles and returning
  -- `Err(Status::NOT_SUPPORTED)` with zero `cur.disarm()`), flexible handle-returning methods
  -- without error syntax decode via `take_handle_present_checked` (`zx_handle_replace`), and
  -- unknown flexible union/table envelopes advance `tag_ool` & `tag_hidx`.
  let afterCallNew := ((edgeCode.splitOn "pub fn new_<'a>(").drop 1).headD ""
  let callNewBody := (afterCallNew.splitOn "\n    #[").headD afterCallNew
  assertTrue "edge.opaque_handle_fail_closed"
    (containsSubstr callNewBody "opaque handle-bearing response rejected: handles cannot be attenuated without typed decoding")
  assertTrue "edge.opaque_handle_closes"
    (containsSubstr callNewBody "close_handle_infos(hslice)")
  assertTrue "edge.opaque_handle_not_supported"
    (containsSubstr callNewBody "Err(Status::NOT_SUPPORTED)")
  assertTrue "edge.no_disarm" (!containsSubstr edgeCode "cur.disarm()")
  -- Verify `array<zx.Handle:<VMO, READ>, 2>`, `array<..., 17>`, and `flexible GetVmo() -> (vmo Vmo)`.
  let vmoReadTy : IrType := .handle "vmo" 3 4 false (mkShape 4 4 1 0)
  let arr2Resp : IrStruct :=
    { name := "test.syn/Arr2Resp"
      members := [{ name := "vmos", type := .array vmoReadTy 2 (mkShape 8 4 2 0), fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := true, shape := mkShape 8 4 2 0 }
  let arr17Resp : IrStruct :=
    { name := "test.syn/Arr17Resp"
      members := [{ name := "vmos", type := .array vmoReadTy 17 (mkShape 68 4 17 0), fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := true, shape := mkShape 68 4 17 0 }
  let flexVmoOk : IrStruct :=
    { name := "test.syn/FlexGetVmoResponse"
      members := [{ name := "vmo", type := vmoReadTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := true, shape := mkShape 4 4 1 0 }
  let flexVmoRes : IrUnion :=
    { name := "test.syn/FlexGetVmoResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier flexVmoOk.name false flexVmoOk.shape },
          { ordinal := 3, name := "framework_err", type := .internal "framework_error" (mkShape 4 4) } ]
      strict := true, resource := true, isResult := true, shape := mkShape 16 8 1 0 }
  let handlePolicyProto : IrProtocol :=
    { name := "test.syn/HandlePolicy", openness := "open"
      methods :=
        [ { name := "GetArr2", ordinal := 0x2003000000000001, strict := true
            hasRequest := true, requestPayload := none, hasResponse := true
            responsePayload := some (.identifier arr2Resp.name false arr2Resp.shape) },
          { name := "GetArr17", ordinal := 0x2003000000000002, strict := true
            hasRequest := true, requestPayload := none, hasResponse := true
            responsePayload := some (.identifier arr17Resp.name false arr17Resp.shape) },
          { name := "FlexGetVmo", ordinal := 0x2003000000000003, strict := false
            hasRequest := true, requestPayload := none, hasResponse := true
            responsePayload := some (.identifier flexVmoRes.name false flexVmoRes.shape) } ] }
  let handlePolicyLib : IrLibrary :=
    { syntheticEventAndErrorLib with
      protocols := [handlePolicyProto]
      structs := [arr2Resp, arr17Resp, flexVmoOk]
      unions := [flexVmoRes] }
  let hpMod := emitSyncClientModule cfg handlePolicyLib
  let hpCode := renderModule hpMod 160
  assertSafeModule "sync_handle_policy" hpMod hpCode
  let afterArr2 := ((hpCode.splitOn "pub fn get_arr2<'a>(").drop 1).headD ""
  let arr2Body := (afterArr2.splitOn "\n    #[").headD afterArr2
  assertTrue "sync_hp.arr2_fail_closed"
    (containsSubstr arr2Body "opaque handle-bearing response rejected" &&
     containsSubstr arr2Body "close_handle_infos(hslice)" &&
     containsSubstr arr2Body "Err(Status::NOT_SUPPORTED)")
  let afterArr17 := ((hpCode.splitOn "pub fn get_arr17<'a>(").drop 1).headD ""
  let arr17Body := (afterArr17.splitOn "\n    #[").headD afterArr17
  assertTrue "sync_hp.arr17_fail_closed"
    (containsSubstr arr17Body "opaque handle-bearing response rejected" &&
     containsSubstr arr17Body "close_handle_infos(hslice)" &&
     containsSubstr arr17Body "Err(Status::NOT_SUPPORTED)")
  let afterFlexVmo := ((hpCode.splitOn "pub fn flex_get_vmo(").drop 1).headD ""
  let flexVmoBody := (afterFlexVmo.splitOn "\n    #[").headD afterFlexVmo
  assertTrue "sync_hp.flex_vmo_typed_checked"
    (containsSubstr flexVmoBody "take_handle_present_checked(ObjectType::VMO, Rights::from_bits_retain(4u32))" &&
     !containsSubstr flexVmoBody "EncodedResponse")
  assertTrue "sync_hp.no_disarm" (!containsSubstr hpCode "cur.disarm()")
  -- Flexible union and table unknown envelopes advance `tag_ool` & `tag_hidx`.
  assertTrue "edge.flex_union_tags_unknown_env"
    (containsSubstr edgeCode "tag_unknown_envelope(reply, 16 + 8, hslice.len(), &mut tag_ool, &mut tag_hidx)")
  assertTrue "edge.table_tags_unknown_env"
    (containsSubstr edgeCode "tag_unknown_envelope(reply, t_eo, hslice.len(), &mut tag_ool, &mut tag_hidx)")
  -- 20-deep boxed handle response (`> syncFuel = 16`, `<= maxOolDepth = 32`) still emits `tag_handle_at`.
  let afterDeep := ((edgeCode.splitOn "pub fn deep_handle").drop 1).headD ""
  let deepBody := (afterDeep.splitOn "\n    #[").headD afterDeep
  assertTrue "edge.deep20_tags_vmo"
    (containsSubstr deepBody "tag_handle_at(" && containsSubstr deepBody "3u32")

/-! ### Real `fidlc` IR Loading, Emission & End-to-End Verification -/

private def resolveRunfile (p : String) : IO String := do
  if ← System.FilePath.pathExists p then pure p
  else match ← IO.getEnv "RUNFILES_DIR" with
    | some rf => pure s!"{rf}/_main/{p}"
    | none => pure p

private def parseRealIr (irPath : String) (depPaths : List String := []) : IO IrLibrary := do
  let raw ← IO.FS.readFile (← resolveRunfile irPath)
  let j ← IO.ofExcept (Json.parse raw)
  let baseLib ← IO.ofExcept (parseLibrary j)
  let mut depLibs : List IrDepLibrary := []
  for dp in depPaths do
    let dRaw ← IO.FS.readFile (← resolveRunfile dp)
    let dj ← IO.ofExcept (Json.parse dRaw)
    let dl ← IO.ofExcept (parseLibrary dj)
    depLibs := depLibs ++ [dl.toDep]
  let lib := { baseLib with deps := depLibs }
  IO.ofExcept (FidlgenCurry.Lower.validateLayoutHints lib)
  return lib

private def emitFromRealIrFile (irPath vcrate outPath : String) : IO Unit := do
  let lib ← parseRealIr irPath
  let cfg : SyncClientConfig := { validatorCrate := vcrate }
  let mod := emitSyncClientModule cfg lib
  let code := renderModule mod 100
  assertSafeModule s!"emit.{vcrate}" mod code
  IO.FS.writeFile outPath code

private def verifyRealIrBundle
    (echoIr ldsvcIr paverIr processIr echoRs ldsvcRs paverRs processRs : String) : IO Unit := do
  -- 1. Real `fidl.examples.routing.echo` (`Echo.EchoString`).
  let echoLib ← parseRealIr echoIr
  let echoCfg : SyncClientConfig := { validatorCrate := "echo_fidl" }
  let echoMod := emitSyncClientModule echoCfg echoLib
  let echoCode := renderModule echoMod 100
  let echoFile ← IO.FS.readFile echoRs
  assertEq "real.echo.genrule_matches" echoFile echoCode
  assertSafeModule "real.echo" echoMod echoCode
  let echoCodeWide := renderModule echoMod 160
  assertTrue "real.echo.discoverable"
    (containsSubstr echoCodeWide "pub const ECHO_PROTOCOL_NAME: &str = \"fidl.examples.routing.echo.Echo\";")
  assertTrue "real.echo.ordinal_reexport" (containsSubstr echoCodeWide "ECHO_ECHO_STRING_ORDINAL")
  assertTrue "real.echo.proxy_struct" (containsSubstr echoCodeWide "pub struct EchoSynchronousProxy")
  assertTrue "real.echo.echo_string_into"
    (containsSubstr echoCodeWide "pub fn echo_string_into<'a>(&self, value: Option<&str>, req_buf: &mut [u8], resp_buf: &'a mut [u8]) -> Result<Option<&'a str>, Status>")
  assertTrue "real.echo.echo_string"
    (containsSubstr echoCodeWide "pub fn echo_string<'a>(&self, value: Option<&str>, resp_buf: &'a mut [u8]) -> Result<Option<&'a str>, Status>")
  assertTrue "real.echo.safe_validator" (containsSubstr echoCodeWide "echo_fidl::validate_response(buf, &[])")
  assertTrue "real.echo.no_send_oneway" (!containsSubstr echoCodeWide "fn send_oneway(")

  -- 2. Real `fuchsia.ldsvc` (`Loader`: handle-bearing `LoadObject` returning `(Result<(), Status>, Option<Vmo>)` + `Config` + `Clone`).
  let ldLib ← parseRealIr ldsvcIr
  let ldCfg : SyncClientConfig := { validatorCrate := "ldsvc_fidl" }
  let ldMod := emitSyncClientModule ldCfg ldLib
  let ldCode := renderModule ldMod 100
  let ldFile ← IO.FS.readFile ldsvcRs
  assertEq "real.ldsvc.genrule_matches" ldFile ldCode
  assertSafeModule "real.ldsvc" ldMod ldCode
  let ldCodeWide := renderModule ldMod 160
  let ldPlan := deriveImportPlan ldMod
  assertTrue "real.ldsvc.imports_vmo" (ldPlan.isImported (RustPath.ext ["vx_zx"] "Vmo"))
  assertTrue "real.ldsvc.imports_server_end" (ldPlan.isImported (RustPath.ext ["vx_fidl", "endpoints"] "ServerEnd"))
  assertTrue "real.ldsvc.imports_handle_info" (ldPlan.isImported (RustPath.ext ["vx_zx"] "HandleInfo"))
  assertTrue "real.ldsvc.imports_decode_cursor"
    (ldPlan.isImported (RustPath.ext ["vx_fidl_codec", "view"] "DecodeCursor"))
  assertTrue "real.ldsvc.proxy_struct" (containsSubstr ldCodeWide "pub struct LoaderSynchronousProxy")
  assertTrue "real.ldsvc.pub_send_oneway"
    (containsSubstr ldCodeWide "#[doc(hidden)]\n#[curry::verified]\npub fn send_oneway(")
  assertTrue "real.ldsvc.pub_validate_reply_handles"
    (containsSubstr ldCodeWide "#[doc(hidden)]\n#[curry::verified]\npub fn validate_reply_handles(")
  assertTrue "real.ldsvc.done_oneway"
    (containsSubstr ldCodeWide "pub fn done(&self) -> Result<(), Status>")
  assertTrue "real.ldsvc.load_object_sig"
    (containsSubstr ldCodeWide "pub fn load_object(&self, object_name: &str, req_buf: &mut [u8]) -> Result<(i32, Option<Vmo>), Status>")
  assertTrue "real.ldsvc.config_sig"
    (containsSubstr ldCodeWide "pub fn config(&self, config: &str, req_buf: &mut [u8]) -> Result<i32, Status>")
  assertTrue "real.ldsvc.clone_sig"
    (containsSubstr ldCodeWide "pub fn clone(&self, loader: ServerEnd<LoaderMarker>) -> Result<i32, Status>")
  assertTrue "real.ldsvc.safe_handle_validator"
    (containsSubstr ldCodeWide "ldsvc_fidl::validate_response(buf, handle_infos)")
  assertTrue "real.ldsvc.tag_vmo"
    (containsSubstr ldCodeWide "tag_handle_at(reply, 16 + 4, hslice, &mut tag_hidx, 3u32)")
  assertTrue "real.ldsvc.no_unused_tag_ool" (!containsSubstr ldCodeWide "tag_ool")

  -- 3. Real `fuchsia.paver` (`Paver.FindBootManager` one-way + `BootManager.{QueryCurrentConfiguration,SetConfigurationHealthy,Flush}` error-syntax & status).
  let paverLib ← parseRealIr paverIr
  let paverCfg : SyncClientConfig := { validatorCrate := "paver_fidl" }
  let paverMod := emitSyncClientModule paverCfg paverLib
  let paverCode := renderModule paverMod 100
  let paverFile ← IO.FS.readFile paverRs
  assertEq "real.paver.genrule_matches" paverFile paverCode
  assertSafeModule "real.paver" paverMod paverCode
  let paverCodeWide := renderModule paverMod 160
  assertTrue "real.paver.find_boot_manager"
    (containsSubstr paverCodeWide "pub fn find_boot_manager(&self, boot_manager: ServerEnd<BootManagerMarker>) -> Result<(), Status>")
  assertTrue "real.paver.write_handle_mut"
    (containsSubstr (renderModule paverMod 180)
      "write_handle_disposition(req_slice, 16, &mut handles, &mut hcount, boot_manager.into_channel().into_handle(), ObjectType::CHANNEL, Rights::CHANNEL_DEFAULT)?")
  assertTrue "resp_empty.stackRespBytes_24" (RespPlan.empty.stackRespBytes == 24)
  assertTrue "real.paver.result_alias"
    (containsSubstr paverCodeWide "pub type BootManagerQueryCurrentConfigurationResult = Result<Configuration, Status>;")
  assertTrue "real.paver.query_sig"
    (containsSubstr paverCodeWide "pub fn query_current_configuration(&self) -> Result<BootManagerQueryCurrentConfigurationResult, Status>")
  assertTrue "real.paver.set_healthy_sig"
    (containsSubstr paverCodeWide "pub fn set_configuration_healthy(&self, configuration: Configuration) -> Result<Result<(), Status>, Status>")
  assertTrue "real.paver.flush_sig"
    (containsSubstr paverCodeWide "pub fn flush(&self) -> Result<Result<(), Status>, Status>")
  assertTrue "real.paver.safe_validator"
    (containsSubstr paverCodeWide "paver_fidl::validate_response(buf, &[])")

  -- 4. Real `fuchsia.process` (`Launcher`: `send_oneway` & `validate_reply_handles` exported as `#[doc(hidden)] pub fn`).
  let procLib ← parseRealIr processIr
  let procCfg : SyncClientConfig := { validatorCrate := "process_fidl" }
  let procMod := emitSyncClientModule procCfg procLib
  let procCode := renderModule procMod 100
  let procFile ← IO.FS.readFile processRs
  assertEq "real.process.genrule_matches" procFile procCode
  assertSafeModule "real.process" procMod procCode
  let procCodeWide := renderModule procMod 160
  assertTrue "real.process.proxy_struct" (containsSubstr procCodeWide "pub struct LauncherSynchronousProxy")
  assertTrue "real.process.pub_send_oneway"
    (containsSubstr procCodeWide "#[doc(hidden)]\n#[curry::verified]\npub fn send_oneway(")
  assertTrue "real.process.pub_validate_reply_handles"
    (containsSubstr procCodeWide "#[doc(hidden)]\n#[curry::verified]\npub fn validate_reply_handles(")

private def verifyLiveInTreeIrs (echoIr ldsvcIr processIr ioIr unkIr : String) : IO Unit := do
  let echoLib ← parseRealIr echoIr
  let echoMod := emitSyncClientModule { validatorCrate := "echo_fidl" } echoLib
  let echoCode := renderModule echoMod 100
  assertSafeModule "real.echo" echoMod echoCode
  let echoWide := renderModule echoMod 160
  assertTrue "real.echo.proxy_struct" (containsSubstr echoWide "pub struct EchoSynchronousProxy")
  assertTrue "real.echo.echo_string"
    (containsSubstr echoWide "pub fn echo_string<'a>(&self, value: Option<&str>, resp_buf: &'a mut [u8]) -> Result<Option<&'a str>, Status>")

  let ldLib ← parseRealIr ldsvcIr
  let ldMod := emitSyncClientModule { validatorCrate := "ldsvc_fidl" } ldLib
  let ldCode := renderModule ldMod 100
  assertSafeModule "real.ldsvc" ldMod ldCode
  let ldWide := renderModule ldMod 160
  assertTrue "real.ldsvc.proxy_struct" (containsSubstr ldWide "pub struct LoaderSynchronousProxy")
  assertTrue "real.ldsvc.load_object_sig"
    (containsSubstr ldWide "pub fn load_object(&self, object_name: &str, req_buf: &mut [u8]) -> Result<(i32, Option<Vmo>), Status>")

  let procLib ← parseRealIr processIr [ioIr, unkIr, ldsvcIr]
  let procMod := emitSyncClientModule { validatorCrate := "process_fidl" } procLib
  let procCode := renderModule procMod 100
  assertSafeModule "real.process" procMod procCode
  let procWide := renderModule procMod 160
  assertTrue "real.process.proxy_struct" (containsSubstr procWide "pub struct LauncherSynchronousProxy")

/-! ### Self-Contained Host-Compile Test Crate (`Types` + `CodingTable` + `SyncClient`) -/

private def mkAutoStruct (name : String) (members : List (String × IrType))
    (resource : Bool := false) (isAnonymous : Bool := true) : IrStruct :=
  let mShapes := members.map (fun (_, ty) => (ty.shape.inlineSize, ty.shape.alignment))
  let (size, align, fieldShapes) := FidlgenCurry.Lower.structLayout mShapes
  let hasPad := fieldShapes.any (fun p => p.2 != 0) || members.any (fun (_, ty) => ty.shape.hasPadding)
  let sumH := members.foldl (fun acc (_, ty) => acc + ty.shape.maxHandles) 0
  let sumOol := members.foldl (fun acc (_, ty) => acc + ty.shape.maxOutOfLine) 0
  let irMembers := (members.zip fieldShapes).map (fun ((mname, mty), (off, pad)) =>
    { name := mname, type := mty, fieldShape := { offset := off, padding := pad } : IrStructMember })
  { name := name
    members := irMembers
    resource := resource
    isAnonymous := isAnonymous
    shape :=
      { inlineSize := size
        alignment := align
        depth := if sumOol > 0 then 1 else 0
        maxHandles := sumH
        maxOutOfLine := sumOol
        hasPadding := hasPad
        hasFlexibleEnvelope := false } }

private def boxTypeOf (s : IrStruct) : IrType :=
  let boxOol := FidlgenCurry.Lower.alignUp s.shape.inlineSize 8 + s.shape.maxOutOfLine
  .identifier s.name true
    { inlineSize := 8
      alignment := 8
      depth := s.shape.depth + 1
      maxHandles := s.shape.maxHandles
      maxOutOfLine := boxOol
      hasPadding := s.shape.hasPadding || s.shape.inlineSize % 8 != 0
      hasFlexibleEnvelope := s.shape.hasFlexibleEnvelope }

private def envOolBytes (sh : IrTypeShapeV2) : Nat :=
  sh.maxOutOfLine + (if sh.inlineSize <= 4 then 0 else FidlgenCurry.Lower.alignUp sh.inlineSize 8)

private def mkAutoTable (name : String) (members : List IrTableMember)
    (strict : Bool := false) (resource : Bool := false) : IrTable :=
  let maxOrd := members.foldl (fun acc m => Nat.max acc m.ordinal) 0
  let sumH := members.foldl (fun acc m => acc + m.type.shape.maxHandles) 0
  let sumEnv := members.foldl (fun acc m => acc + envOolBytes m.type.shape) 0
  { name := name
    members := members
    strict := strict
    resource := resource
    shape :=
      { inlineSize := 16
        alignment := 8
        depth := 2
        maxHandles := sumH
        maxOutOfLine := sumEnv + maxOrd * 8
        hasPadding := false
        hasFlexibleEnvelope := !strict } }

private def mkAutoUnion (name : String) (members : List IrUnionMember)
    (strict : Bool := true) (resource : Bool := false) (isResult : Bool := false) : IrUnion :=
  let maxH := members.foldl (fun acc m => Nat.max acc m.type.shape.maxHandles) 0
  let maxOol := members.foldl (fun acc m => Nat.max acc (envOolBytes m.type.shape)) 0
  { name := name
    members := members
    strict := strict
    resource := resource
    isResult := isResult
    shape :=
      { inlineSize := 16
        alignment := 8
        depth := 1
        maxHandles := maxH
        maxOutOfLine := maxOol
        hasPadding := false
        hasFlexibleEnvelope := !strict } }

def syncHostFixtureLib : IrLibrary :=
  let u8Ty : IrType := .primitive "uint8" (mkShape 1 1)
  let u16Ty : IrType := .primitive "uint16" (mkShape 2 2)
  let u32Ty : IrType := .primitive "uint32" (mkShape 4 4)
  let u64Ty : IrType := .primitive "uint64" (mkShape 8 8)
  let i32Ty : IrType := .primitive "int32" (mkShape 4 4)
  let fwErrTy : IrType := .internal "framework_error" (mkShape 4 4)
  let str32Ty : IrType := .string (some 32) false (mkShape 16 8 0 32)
  let genericHandleTy : IrType := .handle "handle" 0 0x80000000 false (mkShape 4 4 1 0)
  -- ZX_OBJ_TYPE_EVENT = 5, ZX_RIGHTS_BASIC = 0x0000c003
  let basicEventTy : IrType := .handle "event" 5 0x0000c003 false (mkShape 4 4 1 0)

  let itemErr : IrEnum :=
    { name := "test.sync.host/ItemError"
      subtype := "uint32"
      strict := true
      members := [{ name := "NOT_FOUND", value := "1" }, { name := "DENIED", value := "2" }] }
  let itemErrTy : IrType := .identifier itemErr.name false (mkShape 4 4)

  let paddedRecord := mkAutoStruct "test.sync.host/PaddedRecord"
    [("tag", u8Ty), ("count", u32Ty), ("code", u16Ty), ("label", str32Ty)]
    (resource := false) (isAnonymous := false)
  let paddedRecordTy : IrType := .identifier paddedRecord.name false paddedRecord.shape
  let optPaddedRecordTy : IrType := boxTypeOf paddedRecord

  let cfgTable := mkAutoTable "test.sync.host/CfgTable"
    [ { ordinal := 1, name := "retries", type := u32Ty },
      { ordinal := 3, name := "tag_str", type := str32Ty } ]
  let cfgTableTy : IrType := .identifier cfgTable.name false cfgTable.shape

  let cfgUnion := mkAutoUnion "test.sync.host/CfgUnion"
    [ { ordinal := 1, name := "small", type := u32Ty },
      { ordinal := 2, name := "count64", type := u64Ty },
      { ordinal := 3, name := "note", type := str32Ty } ]
    (strict := false) (resource := false) (isResult := false)
  let cfgUnionTy : IrType := .identifier cfgUnion.name false cfgUnion.shape

  -- 1. Multi-field padded one-way with attenuated Event (`ZX_RIGHTS_BASIC`)
  let notifyMultiReq := mkAutoStruct "test.sync.host/SyncSvcNotifyMultiRequest"
    [("tag", u8Ty), ("count", u32Ty), ("label", str32Ty), ("evt", basicEventTy)]
    (resource := true)

  -- 2. Multi-field two-way sending `(PaddedRecord, &CfgTable, CfgUnion)` -> `(ack: u32)`
  let sendCompoundReq := mkAutoStruct "test.sync.host/SyncSvcSendCompoundRequest"
    [("rec", paddedRecordTy), ("tbl", cfgTableTy), ("choice", cfgUnionTy)]
  let sendCompoundResp := mkAutoStruct "test.sync.host/SyncSvcSendCompoundResponse"
    [("ack", u32Ty)]

  -- 3. Multi-field two-way decoding `(u8, u32, PaddedRecord, Option<PaddedRecord>, Event<BASIC>)`
  let fetchBundleReq := mkAutoStruct "test.sync.host/SyncSvcFetchBundleRequest"
    [("query_id", u32Ty)]
  let fetchBundleResp := mkAutoStruct "test.sync.host/SyncSvcFetchBundleResponse"
    [ ("lead_tag", u8Ty),
      ("total", u32Ty),
      ("rec", paddedRecordTy),
      ("opt_rec", optPaddedRecordTy),
      ("evt", basicEventTy) ]
    (resource := true)

  -- 4 & 5. Table & Union two-way responses (`EncodedResponse` validated by `vx_fidl_walk`)
  let queryTableResp := mkAutoStruct "test.sync.host/SyncSvcQueryTableResponse"
    [("cfg", cfgTableTy)]
  let queryUnionResp := mkAutoStruct "test.sync.host/SyncSvcQueryUnionResponse"
    [("choice", cfgUnionTy)]

  -- 6. Flexible two-way `error ItemError` with multi-field + attenuated handle `Ok`
  let flexOpenReq := mkAutoStruct "test.sync.host/SyncSvcFlexOpenResourceRequest"
    [("id", u32Ty)]
  let flexOpenOk := mkAutoStruct "test.sync.host/SyncSvcFlexOpenResourceResponse"
    [("code", u16Ty), ("rec", paddedRecordTy), ("token", basicEventTy)]
    (resource := true)
  let flexOpenRes := mkAutoUnion "test.sync.host/SyncSvcFlexOpenResourceResult"
    [ { ordinal := 1, name := "response", type := .identifier flexOpenOk.name false flexOpenOk.shape },
      { ordinal := 2, name := "err", type := itemErrTy },
      { ordinal := 3, name := "framework_err", type := fwErrTy } ]
    (strict := true) (resource := true) (isResult := true)

  -- 7. Flexible two-way `error int32` (0 handles)
  let flexCheckReq := mkAutoStruct "test.sync.host/SyncSvcFlexCheckStatusRequest"
    [("val_in", u32Ty)]
  let flexCheckOk := mkAutoStruct "test.sync.host/SyncSvcFlexCheckStatusResponse"
    [("val_out", u32Ty)]
  let flexCheckRes := mkAutoUnion "test.sync.host/SyncSvcFlexCheckStatusResult"
    [ { ordinal := 1, name := "response", type := .identifier flexCheckOk.name false flexCheckOk.shape },
      { ordinal := 2, name := "err", type := i32Ty },
      { ordinal := 3, name := "framework_err", type := fwErrTy } ]
    (strict := true) (resource := false) (isResult := true)

  -- 8. Two-handle response `(Handle, Event<BASIC>)` exercising `SyncRespCursorGuard` leak-freedom
  let fetchTwoHandlesResp := mkAutoStruct "test.sync.host/SyncSvcFetchTwoHandlesResponse"
    [("raw_h", genericHandleTy), ("evt", basicEventTy)]
    (resource := true)

  -- 9. Server-to-client event (`SyncClient` skips event proxy fn; `CodingTable` emits validator)
  let onReadyEvt := mkAutoStruct "test.sync.host/SyncSvcOnReadyEventRequest"
    [("code", u32Ty), ("note", str32Ty)]

  { name := "test.sync.host"
    protocols :=
      [ { name := "test.sync.host/SyncSvc"
          openness := "open"
          discoverableName := some "test.sync.host.SyncSvc"
          methods :=
            [ { name := "NotifyMulti", ordinal := 0x4040000000000001, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier notifyMultiReq.name false notifyMultiReq.shape),
                hasResponse := false, responsePayload := none },
              { name := "SendCompound", ordinal := 0x4040000000000002, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier sendCompoundReq.name false sendCompoundReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier sendCompoundResp.name false sendCompoundResp.shape) },
              { name := "FetchBundle", ordinal := 0x4040000000000003, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier fetchBundleReq.name false fetchBundleReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier fetchBundleResp.name false fetchBundleResp.shape) },
              { name := "QueryTable", ordinal := 0x4040000000000004, strict := true,
                hasRequest := true, requestPayload := none,
                hasResponse := true,
                responsePayload := some (.identifier queryTableResp.name false queryTableResp.shape) },
              { name := "QueryUnion", ordinal := 0x4040000000000005, strict := true,
                hasRequest := true, requestPayload := none,
                hasResponse := true,
                responsePayload := some (.identifier queryUnionResp.name false queryUnionResp.shape) },
              { name := "FlexOpenResource", ordinal := 0x4040000000000006, strict := false,
                hasRequest := true,
                requestPayload := some (.identifier flexOpenReq.name false flexOpenReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier flexOpenRes.name false flexOpenRes.shape) },
              { name := "FlexCheckStatus", ordinal := 0x4040000000000007, strict := false,
                hasRequest := true,
                requestPayload := some (.identifier flexCheckReq.name false flexCheckReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier flexCheckRes.name false flexCheckRes.shape) },
              { name := "FetchTwoHandles", ordinal := 0x4040000000000008, strict := true,
                hasRequest := true, requestPayload := none,
                hasResponse := true,
                responsePayload := some (.identifier fetchTwoHandlesResp.name false fetchTwoHandlesResp.shape) },
              { name := "OnReadyEvent", ordinal := 0x4040000000000009, strict := true,
                hasRequest := false, requestPayload := none,
                hasResponse := true,
                responsePayload := some (.identifier onReadyEvt.name false onReadyEvt.shape) } ] } ]
    structs :=
      [ paddedRecord, notifyMultiReq, sendCompoundReq, sendCompoundResp, fetchBundleReq,
        fetchBundleResp, queryTableResp, queryUnionResp, flexOpenReq, flexOpenOk,
        flexCheckReq, flexCheckOk, fetchTwoHandlesResp, onReadyEvt ]
    tables := [cfgTable]
    unions := [cfgUnion, flexOpenRes, flexCheckRes]
    enums := [itemErr]
    bits := [] }

theorem syncHostFixtureLib_valid_layout :
    (match FidlgenCurry.Lower.validateLayoutHints syncHostFixtureLib with
     | .ok () => true
     | .error _ => false) = true := by
  decide

def renderSyncHostFixtureCrate : IO String := do
  let compiled ← match FidlgenCurry.Codegen.CodingTable.compileIrLibrary syncHostFixtureLib with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"FAIL [syncHostFixtureLib.compileIrLibrary]: {e}"
  let typesCfg : FidlgenCurry.Codegen.Rust.Facets.Types.TypesConfig :=
    { layoutMode := .wireView
      hasClientMarkers := true
      includeUnknownVariants := true
      emitWireScalarImpls := false
      emitProtocolOrdinals := false
      emitProtocolMarkers := true
      markerProxyMode := .omitImpl
      standaloneModule := false
      lineWidth := 100 }
  let ctCfg : FidlgenCurry.Codegen.CodingTable.EmitRustTableConfig :=
    { standaloneModule := false
      emitLibraryDispatchers := true
      lineWidth := 100 }
  let syncCfg : SyncClientConfig :=
    { validatorCrate := "wire"
      standalonePub := false
      emitMarkers := false
      emitProtocolNameConsts := false
      includeUnknownUnionArm := true
      emitEncodedResponse := true
      emitOrdinalReexports := false }
  let items : List RustItem :=
    FidlgenCurry.Codegen.Rust.Facets.Types.emitTypesItems syncHostFixtureLib typesCfg ++
    FidlgenCurry.Codegen.CodingTable.emitRustCodingTableItems compiled ctCfg ++
    emitSyncClientItems syncCfg syncHostFixtureLib
  let mod : RustModule :=
    { doc :=
        [ "Self-contained `#![no_std]` `#![forbid(unsafe_code)]` `#![deny(warnings)]` sync-client fixture crate (`Types` + `CodingTable` + `SyncClient`).",
          "",
          "GENERATED by `//tools/fidl/fidlgen_curry/codegen/rust/facets/sync_client:sync_client_test_bin`. DO NOT EDIT." ]
      innerAttrs :=
        [ RustAttr.noStd,
          RustAttr.innerAttr "forbid(unsafe_code)",
          RustAttr.innerAttr "deny(warnings)",
          RustAttr.allowInner ["unused_crate_dependencies"] ]
      explicitUses :=
        [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
          { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] },
          { vis := .pub, modulePath := [], items := [{ name := "self", alias := some "wire" }] } ]
      items := items }
  let rs := renderModule mod 100
  assertTrue "sync_host_fixture.no_unsafe" (!moduleHasUnsafe mod)
  assertTrue "sync_host_fixture.deny_warnings" (containsSubstr rs "#![deny(warnings)]")
  assertTrue "sync_host_fixture.proxy" (containsSubstr rs "pub struct SyncSvcSynchronousProxy")
  return rs

end FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests

def main (args : List String) : IO Unit := do
  match args with
  | [] =>
    FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.testSyntheticEdgeCases
    let _ ← FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.renderSyncHostFixtureCrate
    IO.println "PASS: fidlgen_curry SyncClient Rust AST facet unit tests"
  | ["--render-host-test", outPath] =>
    let rs ← FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.renderSyncHostFixtureCrate
    IO.FS.writeFile outPath rs
  | ["--with-real-ir", echoIr, ldsvcIr, processIr, ioIr, unkIr] =>
    FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.testSyntheticEdgeCases
    let _ ← FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.renderSyncHostFixtureCrate
    FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.verifyLiveInTreeIrs echoIr ldsvcIr processIr ioIr unkIr
    IO.println "PASS: fidlgen_curry SyncClient unit + live real-IR (echo, fuchsia.ldsvc, fuchsia.process) tests"
  | ["--emit", irPath, vcrate, outPath] =>
    FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.emitFromRealIrFile irPath vcrate outPath
  | ["--verify-real-ir", echoIr, ldsvcIr, paverIr, processIr, echoRs, ldsvcRs, paverRs, processRs] =>
    FidlgenCurry.Codegen.Rust.Facets.SyncClient.Tests.verifyRealIrBundle
      echoIr ldsvcIr paverIr processIr echoRs ldsvcRs paverRs processRs
    IO.println "PASS: fidlgen_curry SyncClient real-IR (echo + fuchsia.ldsvc + fuchsia.paver + fuchsia.process) tests"
  | _ =>
    throw <| IO.userError s!"unexpected arguments: {args}"
