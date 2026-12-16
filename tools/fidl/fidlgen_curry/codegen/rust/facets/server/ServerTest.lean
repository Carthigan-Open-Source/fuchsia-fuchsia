/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Classify
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Types
import tools.fidl.fidlgen_curry.codegen.rust.facets.server.Server

/-!
# Unit & Golden Tests for the Rust Server Bindings Facet (`ServerTest`)

Exercises:
1. Echo-shaped fixture: one-way, two-way, events, `<Proto>EventSender<'a>`,
   `Responder::control_handle`, `FidlProtocol` impl, `AlignedBuf` stack send, auto-derived `use`.
2. Directory-shaped fixture: resource handles (`Channel`, `Event`, `ServerEnd`), tables, bits,
   error-syntax result unions (empty `Ok(())`, handle-bearing `Ok(Option<Event>)`, multi-field
   large `Ok((i32, &[u8]))` spilling past `maxStackSendBytes`), and handle-bearing events.
3. `TargetAbi.codegenBudget` parameterization: flat vs chunked decoder and
   stack-buffered vs `scratch`-forwarded `send` driven strictly by `TargetAbi`.
4. Rust keyword & server-reserved identifier escaping (`r#type`, `txid_`, `responder_`, `scratch_`)
   and embedded (non-standalone, shared-marker) mode.
-/

open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.Facets.Server

namespace FidlgenCurry.Codegen.Rust.Facets.Server.Tests

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def assertStrEq (label : String) (actual expected : String) : IO Unit := do
  if actual != expected then
    throw <| IO.userError
      s!"FAIL [{label}]\n--- actual ---\n{actual}\n--- expected ---\n{expected}\n--- end ---"

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def mkShape (inlineSize alignment : Nat) (maxHandles : Nat := 0)
    (maxOutOfLine : Nat := 0) (hasPadding : Bool := false) : IrTypeShapeV2 :=
  { inlineSize := inlineSize
    alignment := alignment
    depth := if maxOutOfLine > 0 then 1 else 0
    maxHandles := maxHandles
    maxOutOfLine := maxOutOfLine
    hasPadding := hasPadding
    hasFlexibleEnvelope := false }

/-! ### Fixture 1: Echo-Shaped Protocol (Two-Way + One-Way + Event) -/

private def echoFixtureLib : IrLibrary :=
  let optStrTy : IrType := .string (some 32) true (mkShape 16 8 0 32)
  let reqStrTy : IrType := .string (some 32) false (mkShape 16 8 0 32)
  let echoReqStruct : IrStruct :=
    { name := "fidl.examples.routing.echo/EchoEchoStringRequest"
      members := [{ name := "value", type := optStrTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := true
      shape := mkShape 16 8 0 32 }
  let echoRespStruct : IrStruct :=
    { name := "fidl.examples.routing.echo/EchoEchoStringResponse"
      members := [{ name := "response", type := optStrTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := true
      shape := mkShape 16 8 0 32 }
  let sendStrReqStruct : IrStruct :=
    { name := "fidl.examples.routing.echo/EchoSendStringRequest"
      members := [{ name := "value", type := reqStrTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := true
      shape := mkShape 16 8 0 32 }
  let onStrEventStruct : IrStruct :=
    { name := "fidl.examples.routing.echo/EchoOnStringRequest"
      members := [{ name := "response", type := reqStrTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := true
      shape := mkShape 16 8 0 32 }
  { name := "fidl.examples.routing.echo"
    protocols :=
      [ { name := "fidl.examples.routing.echo/Echo"
          openness := "closed"
          methods :=
            [ { name := "EchoString"
                ordinal := 0x638ea3c09c0084f2
                strict := true
                hasRequest := true
                requestPayload := some (.identifier echoReqStruct.name false echoReqStruct.shape)
                hasResponse := true
                responsePayload := some (.identifier echoRespStruct.name false echoRespStruct.shape) },
              { name := "SendString"
                ordinal := 0x2a10c4b11f890001
                strict := true
                hasRequest := true
                requestPayload := some (.identifier sendStrReqStruct.name false sendStrReqStruct.shape)
                hasResponse := false
                responsePayload := none },
              { name := "OnString"
                ordinal := 0x132e5bed81197eeb
                strict := true
                hasRequest := false
                requestPayload := none
                hasResponse := true
                responsePayload := some (.identifier onStrEventStruct.name false onStrEventStruct.shape) } ] } ]
    structs := [echoReqStruct, echoRespStruct, sendStrReqStruct, onStrEventStruct]
    tables := []
    unions := []
    enums := []
    bits := [] }

/-! ### Fixture 2: Directory-Shaped Protocol (Handles, Tables, Bits, Error Syntax, Events) -/

private def directoryFixtureLib : IrLibrary :=
  let u64Ty : IrType := .primitive "uint64" (mkShape 8 8)
  let i32Ty : IrType := .primitive "int32" (mkShape 4 4)
  let u8Ty : IrType := .primitive "uint8" (mkShape 1 1)
  let pathStrTy : IrType := .string (some 4095) false (mkShape 16 8 0 4096)
  let nameStrTy : IrType := .string (some 255) false (mkShape 16 8 0 256)
  let flagsBits : IrBits :=
    { name := "fuchsia.io/Flags"
      subtype := "uint64"
      strict := false
      mask := 3
      members := [{ name := "PERM_READ", value := "1" }, { name := "PERM_WRITE", value := "2" }] }
  let flagsTy : IrType := .identifier flagsBits.name false (mkShape 8 8)
  let optionsTable : IrTable :=
    { name := "fuchsia.io/Options"
      members := [{ ordinal := 1, name := "attributes", type := u64Ty }]
      strict := false
      resource := false
      shape := mkShape 16 8 0 32 }
  let optionsTy : IrType := .identifier optionsTable.name false optionsTable.shape
  let nodeInfoStruct : IrStruct :=
    { name := "fuchsia.io/NodeInfo"
      members := [{ name := "id", type := u64Ty, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := false
      shape := mkShape 8 8 }
  let nodeInfoTy : IrType := .identifier nodeInfoStruct.name false nodeInfoStruct.shape
  let serverEndNodeTy : IrType := .endpoint "server" "fuchsia.io/Node" false (mkShape 4 4 1 0)
  let optEventTy : IrType := .handle "event" 5 0x80000000 true (mkShape 4 4 1 0)
  let reqEventTy : IrType := .handle "event" 5 0x80000000 false (mkShape 4 4 1 0)
  let direntsBytesTy : IrType := .vector u8Ty (some 8192) false (mkShape 16 8 0 8192)
  -- Open(path, flags, options, object) -- one-way with handle + table + bits
  let openReqStruct : IrStruct :=
    { name := "fuchsia.io/DirectoryOpenRequest"
      members :=
        [ { name := "path", type := pathStrTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "flags", type := flagsTy, fieldShape := { offset := 16, padding := 0 } },
          { name := "options", type := optionsTy, fieldShape := { offset := 24, padding := 0 } },
          { name := "object", type := serverEndNodeTy, fieldShape := { offset := 40, padding := 4 } } ]
      resource := true
      isAnonymous := true
      shape := mkShape 48 8 1 4128 true }
  -- GetToken() -> (token: Event?) error int32
  let getTokenOkStruct : IrStruct :=
    { name := "fuchsia.io/DirectoryGetTokenResponse"
      members := [{ name := "token", type := optEventTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true
      isAnonymous := true
      shape := mkShape 4 4 1 0 }
  let getTokenResultUnion : IrUnion :=
    { name := "fuchsia.io/DirectoryGetTokenResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier getTokenOkStruct.name false getTokenOkStruct.shape },
          { ordinal := 2, name := "err", type := i32Ty } ]
      strict := true
      resource := true
      isResult := true
      shape := mkShape 16 8 1 0 }
  -- Unlink(name) -> () error int32
  let unlinkReqStruct : IrStruct :=
    { name := "fuchsia.io/DirectoryUnlinkRequest"
      members := [{ name := "name", type := nameStrTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := true
      shape := mkShape 16 8 0 256 }
  let unlinkEmptyOk : IrStruct :=
    { name := "fuchsia.io/DirectoryUnlinkResponse"
      members := []
      resource := false
      isAnonymous := true
      shape := mkShape 1 1 0 0
      isEmptySuccessStruct := true }
  let unlinkResultUnion : IrUnion :=
    { name := "fuchsia.io/DirectoryUnlinkResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier unlinkEmptyOk.name false unlinkEmptyOk.shape },
          { ordinal := 2, name := "err", type := i32Ty } ]
      strict := true
      resource := false
      isResult := true
      shape := mkShape 16 8 0 0 }
  -- ReadDirents(max_bytes) -> (status: int32, dirents: vector<u8>:8192) error int32
  let readDirentsReqStruct : IrStruct :=
    { name := "fuchsia.io/DirectoryReadDirentsRequest"
      members := [{ name := "max_bytes", type := u64Ty, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := true
      shape := mkShape 8 8 0 0 }
  let readDirentsOkStruct : IrStruct :=
    { name := "fuchsia.io/DirectoryReadDirentsResponse"
      members :=
        [ { name := "status", type := i32Ty, fieldShape := { offset := 0, padding := 4 } },
          { name := "dirents", type := direntsBytesTy, fieldShape := { offset := 8, padding := 0 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 24 8 0 8192 true }
  let readDirentsResultUnion : IrUnion :=
    { name := "fuchsia.io/DirectoryReadDirentsResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier readDirentsOkStruct.name false readDirentsOkStruct.shape },
          { ordinal := 2, name := "err", type := i32Ty } ]
      strict := true
      resource := false
      isResult := true
      shape := mkShape 16 8 0 8216 }
  -- Event OnRepresentation(info: NodeInfo, event: Event)
  let onRepEventStruct : IrStruct :=
    { name := "fuchsia.io/DirectoryOnRepresentationRequest"
      members :=
        [ { name := "info", type := nodeInfoTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "event", type := reqEventTy, fieldShape := { offset := 8, padding := 4 } } ]
      resource := true
      isAnonymous := true
      shape := mkShape 16 8 1 0 true }
  { name := "fuchsia.io"
    protocols :=
      [ { name := "fuchsia.io/Node"
          openness := "open"
          methods := [] },
        { name := "fuchsia.io/Directory"
          openness := "open"
          methods :=
            [ { name := "Open"
                ordinal := 0x568ddcb9a9cbb6d9
                strict := false
                hasRequest := true
                requestPayload := some (.identifier openReqStruct.name false openReqStruct.shape)
                hasResponse := false
                responsePayload := none },
              { name := "GetToken"
                ordinal := 0x30a0111122223333
                strict := true
                hasRequest := true
                requestPayload := none
                hasResponse := true
                responsePayload := some (.identifier getTokenResultUnion.name false getTokenResultUnion.shape) },
              { name := "Unlink"
                ordinal := 0x40b0111122224444
                strict := false
                hasRequest := true
                requestPayload := some (.identifier unlinkReqStruct.name false unlinkReqStruct.shape)
                hasResponse := true
                responsePayload := some (.identifier unlinkResultUnion.name false unlinkResultUnion.shape) },
              { name := "ReadDirents"
                ordinal := 0x50c0111122225555
                strict := true
                hasRequest := true
                requestPayload := some (.identifier readDirentsReqStruct.name false readDirentsReqStruct.shape)
                hasResponse := true
                responsePayload := some (.identifier readDirentsResultUnion.name false readDirentsResultUnion.shape) },
              { name := "OnRepresentation"
                ordinal := 0x60d0111122226666
                strict := false
                hasRequest := false
                requestPayload := none
                hasResponse := true
                responsePayload := some (.identifier onRepEventStruct.name false onRepEventStruct.shape) } ] } ]
    structs :=
      [ nodeInfoStruct, openReqStruct, getTokenOkStruct, unlinkReqStruct,
        unlinkEmptyOk, readDirentsReqStruct, readDirentsOkStruct, onRepEventStruct ]
    tables := [optionsTable]
    unions := [getTokenResultUnion, unlinkResultUnion, readDirentsResultUnion]
    enums := []
    bits := [flagsBits] }

/-! ### Fixture 3: 4-Method Scalar Protocol for `TargetAbi.codegenBudget` & Escaping Tests -/

private def budgetAndEscapeFixtureLib : IrLibrary :=
  let u32Ty : IrType := .primitive "uint32" (mkShape 4 4)
  let mkReq (idx : Nat) (fname : String) : IrStruct :=
    { name := s!"test.budget/SvcM{idx}Request"
      members := [{ name := fname, type := u32Ty, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := true
      shape := mkShape 4 4 }
  let mkResp (idx : Nat) (fname : String) : IrStruct :=
    { name := s!"test.budget/SvcM{idx}Response"
      members :=
        [ { name := fname, type := u32Ty, fieldShape := { offset := 0, padding := 0 } },
          { name := "val2", type := u32Ty, fieldShape := { offset := 4, padding := 0 } },
          { name := "val3", type := u32Ty, fieldShape := { offset := 8, padding := 0 } },
          { name := "val4", type := u32Ty, fieldShape := { offset := 12, padding := 0 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 16 4 }
  let s1 := mkReq 1 "type"
  let s2 := mkReq 2 "txid"
  let s3 := mkReq 3 "responder"
  let s4 := mkReq 4 "self"
  let r1 := mkResp 1 "scratch"
  { name := "test.budget"
    protocols :=
      [ { name := "test.budget/Svc"
          openness := "closed"
          methods :=
            [ { name := "OpOne"
                ordinal := 0x1001
                strict := true
                hasRequest := true
                requestPayload := some (.identifier s1.name false s1.shape)
                hasResponse := true
                responsePayload := some (.identifier r1.name false r1.shape) },
              { name := "OpTwo"
                ordinal := 0x1002
                strict := true
                hasRequest := true
                requestPayload := some (.identifier s2.name false s2.shape)
                hasResponse := false
                responsePayload := none },
              { name := "OpThree"
                ordinal := 0x1003
                strict := true
                hasRequest := true
                requestPayload := some (.identifier s3.name false s3.shape)
                hasResponse := false
                responsePayload := none },
              { name := "OpFour"
                ordinal := 0x1004
                strict := true
                hasRequest := true
                requestPayload := some (.identifier s4.name false s4.shape)
                hasResponse := false
                responsePayload := none } ] } ]
    structs := [s1, s2, s3, s4, r1]
    tables := []
    unions := []
    enums := []
    bits := [] }

/-! ### Runtime Unit & Golden Tests -/

private def testEchoFixture : IO Unit := do
  let cfg : ServerConfig :=
    { validatorCrate := "echo_fidl"
      targetAbi := TargetAbi.arm64 }
  let out := renderServerModule cfg echoFixtureLib
  let out2 := renderServerModule cfg echoFixtureLib
  assertStrEq "echo.deterministic" out out2
  assertTrue "echo.no_std" (containsSubstr out "#![no_std]")
  assertTrue "echo.forbid_unsafe" (containsSubstr out "#![forbid(unsafe_code)]")
  assertTrue "echo.zero_unsafe_blocks" (!containsSubstr out "unsafe {")
  assertTrue "echo.pub_use_wire" (containsSubstr out "pub use echo_fidl as wire;")
  assertTrue "echo.pub_use_ordinals" (containsSubstr out "ECHO_ECHO_STRING_ORDINAL")
  assertTrue "echo.auto_use_fidl" (containsSubstr out "use vx_fidl::{AlignedBuf, EventSender, FidlProtocol, Responder};")
  assertTrue "echo.auto_use_enc" (containsSubstr out "use vx_fidl_codec::enc::{write_str, zero_range};")
  assertTrue "echo.auto_use_view" (containsSubstr out "use vx_fidl_codec::view::{DecodeCursor, u64_at};")
  assertTrue "echo.marker" (containsSubstr out "pub struct EchoMarker;")
  assertTrue "echo.fidl_protocol_impl" (containsSubstr out "impl FidlProtocol for EchoMarker {")
  assertTrue "echo.control_handle_type" (containsSubstr out "type ControlHandle<'a> = EchoEventSender<'a>;")
  assertTrue "echo.control_handle_ctor" (containsSubstr out "EchoEventSender::new(chan)")
  assertTrue "echo.responder_struct" (containsSubstr out "pub struct EchoEchoStringResponder<'a>")
  assertTrue "echo.responder_control_handle" (containsSubstr out "pub fn control_handle(&self) -> EchoEventSender<'_>")
  assertTrue "echo.responder_stack_send" (containsSubstr out "let mut __curry_buf: AlignedBuf<64> = AlignedBuf::uninit();")
  assertTrue "echo.responder_unique_alias" (containsSubstr out "pub type EchoResponder<'a> = EchoEchoStringResponder<'a>;")
  assertTrue "echo.request_enum" (containsSubstr out "pub enum EchoRequest<'a>")
  assertTrue "echo.request_twoway_variant" (containsSubstr out "responder: EchoEchoStringResponder<'a>,")
  assertTrue "echo.request_oneway_variant" (containsSubstr out "SendString {")
  assertTrue "echo.decode_fn" (containsSubstr out "pub fn decode_echo_request<'a>(")
  assertTrue "echo.decode_flat_no_chunks" (!containsSubstr out "decode_echo_request_chunk_")
  assertTrue "echo.decode_calls_wire_validator" (containsSubstr out "wire::validate_request(msg, handles)?")
  assertTrue "echo.decode_uses_cursor" (containsSubstr out "DecodeCursor::new(msg, handles, 32)?")
  assertTrue "echo.event_sender_struct" (containsSubstr out "pub struct EchoEventSender<'a>")
  assertTrue "echo.no_control_handle_struct" (!containsSubstr out "EchoControlHandle")
  assertTrue "echo.event_send_method" (containsSubstr out "pub fn send_on_string(")
  assertTrue "echo.single_proto_alias" (containsSubstr out "pub use self::decode_echo_request as decode_request;")
  -- Per-method request decoders (two-way includes chan/txid/responder; one-way omits them; events skipped)
  assertTrue "echo.decode_method_twoway_sig"
    (containsSubstr out "pub fn decode_echo_echo_string_request<'a>(\n    chan: HandleRef<'a>,\n    msg: &'a [u8],\n    handles: &'a mut [HandleInfo],\n) -> Option<(u32, Option<&'a str>, EchoEchoStringResponder<'a>)>")
  assertTrue "echo.decode_method_twoway_validates"
    (containsSubstr out "wire::validate_echo_echo_string_request(msg, handles)?")
  assertTrue "echo.decode_method_oneway_sig"
    (containsSubstr out "pub fn decode_echo_send_string_request<'a>(\n    msg: &'a [u8],\n    handles: &'a mut [HandleInfo],\n) -> Option<&'a str>")
  assertTrue "echo.decode_method_oneway_validates"
    (containsSubstr out "wire::validate_echo_send_string_request(msg, handles)?")
  assertTrue "echo.decode_method_skips_event"
    (!containsSubstr out "decode_echo_on_string_request")

private def testDirectoryFixture : IO Unit := do
  -- Default standalone mode (`useTypedEndpoints := false`) uses `vx_zx::Channel` (no client ProtocolMarker dep).
  let standaloneCfg : ServerConfig :=
    { validatorCrate := "io_fidl"
      targetAbi := TargetAbi.arm64
      discoverables := [("fuchsia.io/Directory", "fuchsia.io.Directory")] }
  let standaloneOut := renderServerModule standaloneCfg directoryFixtureLib
  assertTrue "dir.standalone.channel_endpoint" (containsSubstr standaloneOut "object: Channel,")
  assertTrue "dir.standalone.no_server_end" (!containsSubstr standaloneOut "ServerEnd<NodeMarker>")

  -- Unified mode (`useTypedEndpoints := true`) emits typed `ServerEnd<NodeMarker>`.
  let cfg : ServerConfig :=
    { validatorCrate := "io_fidl"
      targetAbi := TargetAbi.arm64
      useTypedEndpoints := true
      discoverables := [("fuchsia.io/Directory", "fuchsia.io.Directory")] }
  let out := renderServerModule cfg directoryFixtureLib
  assertTrue "dir.zero_unsafe" (!containsSubstr out "unsafe {")
  -- Resource handles & typed ServerEnd endpoint
  assertTrue "dir.server_end_import" (containsSubstr out "use vx_fidl::endpoints::ServerEnd;")
  assertTrue "dir.server_end_field" (containsSubstr out "object: ServerEnd<NodeMarker>,")
  assertTrue "dir.options_table_field" (containsSubstr out "options: Options,")
  assertTrue "dir.flags_bits_field" (containsSubstr out "flags: Flags,")
  assertTrue "dir.max_handles_1" (containsSubstr out "const MAX_HANDLES: usize = 1;")
  -- RFC-0138 openness & known request ordinal table on `open` protocols (`Directory`, `Node`)
  assertTrue "dir.openness_open" (containsSubstr out "const OPENNESS: ProtocolOpenness = ProtocolOpenness::Open;")
  assertTrue "dir.openness_table" (containsSubstr out "const OPENNESS_TABLE: &'static [u64] =")
  -- Error-syntax result wrappers
  assertTrue "dir.get_token_result_alias"
    (containsSubstr out "pub type DirectoryGetTokenResult = Result<Option<Event>, Status>;")
  assertTrue "dir.unlink_result_alias"
    (containsSubstr out "pub type DirectoryUnlinkResult = Result<(), Status>;")
  assertTrue "dir.read_dirents_result_alias"
    (containsSubstr out "pub type DirectoryReadDirentsResult<'a> = Result<(i32, &'a [u8]), Status>;")
  -- Handle-bearing responder send_encoded_handles + write_handle
  assertTrue "dir.get_token_send_encoded_handles"
    (containsSubstr out "pub fn send_encoded_handles(\n        &self,\n        msg: &mut [u8],\n        handles: &mut [HandleDisposition<'_>],\n    ) -> Result<(), Status>")
  assertTrue "dir.write_handle_call" (containsSubstr out "write_handle_disposition(")
  assertTrue "dir.decode_method_open"
    (containsSubstr out "pub fn decode_directory_open_request<'a>(")
  assertTrue "dir.decode_method_open_validates"
    (containsSubstr out "wire::validate_directory_open_request(msg, handles)?")
  assertTrue "dir.decode_method_get_token_sig"
    (containsSubstr out "pub fn decode_directory_get_token_request<'a>(\n    chan: HandleRef<'a>,\n    msg: &'a [u8],\n    handles: &'a mut [HandleInfo],\n) -> Option<(u32, DirectoryGetTokenResponder<'a>)>")
  -- Error-syntax send_ok / send_err helpers
  assertTrue "dir.send_ok_unit" (containsSubstr out "pub fn send_ok(&self) -> Result<(), Status>")
  assertTrue "dir.send_err_status" (containsSubstr out "pub fn send_err(&self, err: Status)")
  assertTrue "dir.write_union_inline" (containsSubstr out "write_union_inline(")
  assertTrue "dir.write_union_ool" (containsSubstr out "write_union_ool(")
  -- Large ReadDirents response (> 192B maxStackSendBytes) falls back to scratch-forwarding `send`
  -- while keeping `Ok` field `status` as plain `i32` (never non-zero `vx_zx::Status`!).
  assertTrue "dir.read_dirents_scratch_send"
    (containsSubstr out "pub fn send(\n        &self,\n        result: Result<(i32, &[u8]), Status>,\n        scratch: &mut [u8],\n    ) -> Result<(), Status>")
  assertTrue "dir.read_dirents_send_ok_i32_status"
    (containsSubstr out "pub fn send_ok(&self, status: i32, dirents: &[u8], scratch: &mut [u8]) -> Result<(), Status>")
  -- Event with resource handle on `Directory`, and event-free `Node` uses `ControlHandle<'a> = ()`
  assertTrue "dir.node_unit_control_handle" (containsSubstr out "type ControlHandle<'a> = ();")
  assertTrue "dir.node_no_event_sender" (!containsSubstr out "NodeEventSender")
  assertTrue "dir.node_no_control_handle_struct" (!containsSubstr out "NodeControlHandle")
  assertTrue "dir.event_sender" (containsSubstr out "pub struct DirectoryEventSender<'a>")
  assertTrue "dir.event_control_handle_type" (containsSubstr out "type ControlHandle<'a> = DirectoryEventSender<'a>;")
  assertTrue "dir.no_control_handle_struct" (!containsSubstr out "DirectoryControlHandle")
  assertTrue "dir.event_encoded_handles"
    (containsSubstr out "pub fn send_on_representation_encoded_handles(")
  assertTrue "dir.event_typed_send"
    (containsSubstr out "pub fn send_on_representation(&self, info: &NodeInfo, event: Event)")
  -- Multi-protocol library omits single-protocol `decode_request` alias
  assertTrue "dir.multi_proto_no_single_alias"
    (!containsSubstr out "as decode_request;")

private def testBudgetParameterizationAndEscaping : IO Unit := do
  -- Wide budget (TargetAbi.arm64): flat decoder (4 * 12 + 12 = 60 <= 80) + stack-buffered send (32 <= 192).
  let wideCfg : ServerConfig :=
    { validatorCrate := "budget_fidl"
      targetAbi := TargetAbi.arm64 }
  let wideOut := renderServerModule wideCfg budgetAndEscapeFixtureLib
  assertTrue "budget.wide.no_chunks" (!containsSubstr wideOut "decode_svc_request_chunk_")
  assertTrue "budget.wide.stack_send" (containsSubstr wideOut "let mut __curry_buf: AlignedBuf<32> = AlignedBuf::uninit();")
  -- Event-free protocol parity with legacy `EmitBindings.lean`: `ControlHandle<'a> = ()`, no EventSender
  assertTrue "budget.event_free.unit_control_handle" (containsSubstr wideOut "type ControlHandle<'a> = ();")
  assertTrue "budget.event_free.let_wild_chan" (containsSubstr wideOut "let _ = chan;")
  assertTrue "budget.event_free.no_event_sender" (!containsSubstr wideOut "EventSender")
  assertTrue "budget.event_free.no_control_handle_struct" (!containsSubstr wideOut "SvcControlHandle")
  assertTrue "budget.event_free.no_responder_control_handle" (!containsSubstr wideOut "pub fn control_handle(&self)")
  -- Keyword & reserved server-field escaping
  assertTrue "escape.r_hash_type" (containsSubstr wideOut "r#type: u32,")
  assertTrue "escape.txid_" (containsSubstr wideOut "txid_: u32,")
  assertTrue "escape.responder_" (containsSubstr wideOut "responder_: u32,")
  assertTrue "escape.self_" (containsSubstr wideOut "self_: u32,")
  assertTrue "escape.param_scratch_" (containsSubstr wideOut "scratch_: u32,")

  -- Tight budget: forces chunked decoder AND scratch-forwarded send.
  let tightAbi : TargetAbi :=
    { TargetAbi.arm64 with
      name := "tight_test_abi"
      codegenBudget :=
        { maxLocalInsts := 24
          maxStackFrameBytes := 64
          maxStackSendBytes := 24
          maxInlineFieldsPerFn := 2 } }
  let tightCfg : ServerConfig :=
    { validatorCrate := "budget_fidl"
      targetAbi := tightAbi }
  let tightOut := renderServerModule tightCfg budgetAndEscapeFixtureLib
  assertTrue "budget.tight.chunk_0" (containsSubstr tightOut "fn decode_svc_request_chunk_0<'a>(")
  assertTrue "budget.tight.chunk_1" (containsSubstr tightOut "fn decode_svc_request_chunk_1<'a>(")
  assertTrue "budget.tight.no_stack_send" (!containsSubstr tightOut "AlignedBuf::")

  -- Embedded mode: no inner attrs, no duplicate marker, local `validate_request`
  let embCfg : ServerConfig :=
    { validatorCrate := ""
      targetAbi := TargetAbi.arm64
      emitSharedMarker := false
      standaloneModule := false }
  let embOut := renderServerModule embCfg echoFixtureLib
  assertTrue "embedded.no_inner_no_std" (!containsSubstr embOut "\n#![no_std]\n")
  assertTrue "embedded.no_inner_forbid_unsafe" (!containsSubstr embOut "\n#![forbid(unsafe_code)]\n")
  assertTrue "embedded.no_marker_struct" (!containsSubstr embOut "pub struct EchoMarker;")
  assertTrue "embedded.local_validate_request" (containsSubstr embOut "validate_request(msg, handles)?")
  assertTrue "embedded.local_decode_method_twoway_validates"
    (containsSubstr embOut "let txid = validate_echo_echo_string_request(msg, handles)?;")
  assertTrue "embedded.local_decode_method_oneway_validates"
    (containsSubstr embOut "let txid = validate_echo_send_string_request(msg, handles)?;")
  assertTrue "embedded.no_wire_decode_method"
    (!containsSubstr embOut "wire::validate_echo_send_string_request")

/-! ### Fixture 4: OOL Cursor Tracking, Raw Handles & Local Shadowing Regressions -/

private def reviewRegressionsFixtureLib : IrLibrary :=
  let u32Ty : IrType := .primitive "uint32" (mkShape 4 4)
  let strTy : IrType := .string (some 64) false (mkShape 16 8 0 64)
  let strVecTy : IrType := .vector strTy (some 8) false (mkShape 16 8 0 640)
  let chanTy : IrType := .handle "channel" 4 0x80000000 false (mkShape 4 4 1 0)
  -- Opaque handle-bearing type (`vector<vector<handle:VMO>>` classifies as `.raw 16 true true`).
  let vmoVecInnerTy : IrType :=
    .vector (.handle "vmo" 3 0x80000000 false (mkShape 4 4 1 0)) (some 2) false (mkShape 16 8 2 8)
  let rawResTy : IrType :=
    .vector vmoVecInnerTy (some 2) false (mkShape 16 8 4 48)
  -- Opaque OOL value type (`vector<vector<u8>>` classifies as `.raw 16 true false`).
  let u8Ty : IrType := .primitive "uint8" (mkShape 1 1)
  let bytesVecTy : IrType := .vector (.vector u8Ty (some 32) false (mkShape 16 8 0 32)) (some 8) false (mkShape 16 8 0 384)
  -- Typed compound vector (`vector<SomeStruct>` classifies as `.compoundVec`, NOT `.raw`).
  let someStruct : IrStruct :=
    { name := "test.reg/SomeStruct"
      members := [{ name := "x", type := u32Ty, fieldShape := { offset := 0, padding := 0 } }]
      resource := false
      isAnonymous := false
      shape := mkShape 4 4 }
  let structVecTy : IrType :=
    .vector (.identifier someStruct.name false someStruct.shape) (some 8) false (mkShape 16 8 0 32)
  -- `vector<vector<u8>>` (`.raw 16 true false`) followed by `string` -> `name` demotes to `EncodedView`.
  let rawOolThenStrReq : IrStruct :=
    { name := "test.reg/RegRawOolThenStrRequest"
      members :=
        [ { name := "items", type := bytesVecTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "name", type := strTy, fieldShape := { offset := 16, padding := 0 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 32 8 0 448 }
  -- Typed `vector<SomeStruct>` followed by `string`: `SomeStructVec::decode_at` tracks OOL accurately,
  -- so BOTH `items` and `name` stay typed!
  let structVecThenStrReq : IrStruct :=
    { name := "test.reg/RegStructVecThenStrRequest"
      members :=
        [ { name := "items", type := structVecTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "name", type := strTy, fieldShape := { offset := 16, padding := 0 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 32 8 0 96 }
  -- Borrowing resource struct `BorrowedRes { label: string:64, ch: handle:channel }` in
  -- response, result-union, and event positions tests shared `<'b>` invariance handling.
  let borrowedRes : IrStruct :=
    { name := "test.reg/BorrowedRes"
      members :=
        [ { name := "label", type := strTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "ch", type := chanTy, fieldShape := { offset := 16, padding := 4 } } ]
      resource := true
      isAnonymous := false
      shape := mkShape 24 8 1 64 true }
  let borrowedResVecTy : IrType :=
    .vector (.identifier borrowedRes.name false borrowedRes.shape) (some 2) false (mkShape 16 8 2 176)
  let listBorrowedResp : IrStruct :=
    { name := "test.reg/RegListBorrowedResponse"
      members := [{ name := "entries", type := borrowedResVecTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true
      isAnonymous := true
      shape := mkShape 16 8 2 176 }
  let listBorrowedResult : IrUnion :=
    { name := "test.reg/RegListBorrowedResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier listBorrowedResp.name false listBorrowedResp.shape },
          { ordinal := 2, name := "err", type := u32Ty } ]
      strict := true
      resource := true
      isResult := true
      shape := mkShape 16 8 2 192 }
  let onBorrowedEvent : IrStruct :=
    { name := "test.reg/RegOnBorrowedRequest"
      members := [{ name := "entries", type := borrowedResVecTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true
      isAnonymous := true
      shape := mkShape 16 8 2 176 }
  -- `vector<string>` as the last OOL field (followed only by inline u32) -> direct `StringVec`.
  let lastStrVecReq : IrStruct :=
    { name := "test.reg/RegLastStrVecRequest"
      members :=
        [ { name := "prefix", type := strTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "tags", type := strVecTy, fieldShape := { offset := 16, padding := 0 } },
          { name := "count", type := u32Ty, fieldShape := { offset := 32, padding := 4 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 40 8 0 704 true }
  -- `vector<string>` followed by another OOL `string` -> walks element string headers so both stay typed.
  let midStrVecReq : IrStruct :=
    { name := "test.reg/RegMidStrVecRequest"
      members :=
        [ { name := "tags", type := strVecTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "suffix", type := strTy, fieldShape := { offset := 16, padding := 0 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 32 8 0 704 }
  -- `(array<vector<string>, 2> a, string b)` -> walks both elements' string bodies before decoding `b`.
  let arrStrVecTy : IrType := .array strVecTy 2 (mkShape 32 8 0 1280)
  let arrStrVecThenStrReq : IrStruct :=
    { name := "test.reg/RegArrStrVecThenStrRequest"
      members :=
        [ { name := "a", type := arrStrVecTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "b", type := strTy, fieldShape := { offset := 32, padding := 0 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 48 8 0 1344 }
  -- Sole raw handle-bearing field + inline scalar -> rejected fail-closed so handles are never
  -- returned without typed RFC-0028 rights attenuation.
  let soleRawResReq : IrStruct :=
    { name := "test.reg/RegSoleRawResRequest"
      members :=
        [ { name := "tag", type := u32Ty, fieldShape := { offset := 0, padding := 4 } },
          { name := "opaque", type := rawResTy, fieldShape := { offset := 8, padding := 0 } } ]
      resource := true
      isAnonymous := true
      shape := mkShape 24 8 4 16 true }
  -- Raw handle-bearing field + sibling handle -> refuses typed decode (`return None;`).
  let mixedRawResReq : IrStruct :=
    { name := "test.reg/RegMixedRawResRequest"
      members :=
        [ { name := "ch", type := chanTy, fieldShape := { offset := 0, padding := 4 } },
          { name := "opaque", type := rawResTy, fieldShape := { offset := 8, padding := 0 } } ]
      resource := true
      isAnonymous := true
      shape := mkShape 24 8 5 16 true }
  -- Response params literally named `buf`, `slice`, `ool`, `cap` must never shadow `__curry_*` locals.
  let shadowResp : IrStruct :=
    { name := "test.reg/RegShadowRespResponse"
      members :=
        [ { name := "buf", type := strTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "slice", type := u32Ty, fieldShape := { offset := 16, padding := 0 } },
          { name := "ool", type := u32Ty, fieldShape := { offset := 20, padding := 0 } },
          { name := "cap", type := u32Ty, fieldShape := { offset := 24, padding := 4 } } ]
      resource := false
      isAnonymous := true
      shape := mkShape 32 8 0 64 true }
  { name := "test.reg"
    protocols :=
      [ { name := "test.reg/Reg"
          openness := "closed"
          methods :=
            [ { name := "LastStrVec"
                ordinal := 0x9001
                strict := true
                hasRequest := true
                requestPayload := some (.identifier lastStrVecReq.name false lastStrVecReq.shape)
                hasResponse := false
                responsePayload := none },
              { name := "MidStrVec"
                ordinal := 0x9002
                strict := true
                hasRequest := true
                requestPayload := some (.identifier midStrVecReq.name false midStrVecReq.shape)
                hasResponse := false
                responsePayload := none },
              { name := "SoleRawRes"
                ordinal := 0x9003
                strict := true
                hasRequest := true
                requestPayload := some (.identifier soleRawResReq.name false soleRawResReq.shape)
                hasResponse := false
                responsePayload := none },
              { name := "MixedRawRes"
                ordinal := 0x9004
                strict := true
                hasRequest := true
                requestPayload := some (.identifier mixedRawResReq.name false mixedRawResReq.shape)
                hasResponse := false
                responsePayload := none },
              { name := "ShadowResp"
                ordinal := 0x9005
                strict := true
                hasRequest := true
                requestPayload := none
                hasResponse := true
                responsePayload := some (.identifier shadowResp.name false shadowResp.shape) },
              { name := "RawOolThenStr"
                ordinal := 0x9006
                strict := true
                hasRequest := true
                requestPayload := some (.identifier rawOolThenStrReq.name false rawOolThenStrReq.shape)
                hasResponse := false
                responsePayload := none },
              { name := "StructVecThenStr"
                ordinal := 0x9007
                strict := true
                hasRequest := true
                requestPayload := some (.identifier structVecThenStrReq.name false structVecThenStrReq.shape)
                hasResponse := false
                responsePayload := none },
              { name := "ListBorrowed"
                ordinal := 0x9008
                strict := true
                hasRequest := true
                requestPayload := none
                hasResponse := true
                responsePayload := some (.identifier listBorrowedResult.name false listBorrowedResult.shape) },
              { name := "OnBorrowed"
                ordinal := 0x9009
                strict := true
                hasRequest := false
                requestPayload := none
                hasResponse := true
                responsePayload := some (.identifier onBorrowedEvent.name false onBorrowedEvent.shape) },
              { name := "ArrStrVecThenStr"
                ordinal := 0x900a
                strict := true
                hasRequest := true
                requestPayload := some (.identifier arrStrVecThenStrReq.name false arrStrVecThenStrReq.shape)
                hasResponse := false
                responsePayload := none } ] } ]
    structs :=
      [ someStruct, borrowedRes, lastStrVecReq, midStrVecReq, arrStrVecThenStrReq, soleRawResReq,
        mixedRawResReq, shadowResp, rawOolThenStrReq, structVecThenStrReq, listBorrowedResp, onBorrowedEvent ]
    tables := []
    unions := [listBorrowedResult]
    enums := []
    bits := [] }

private def testReviewRegressions : IO Unit := do
  let cfg : ServerConfig :=
    { validatorCrate := "reg_fidl"
      targetAbi := TargetAbi.arm64 }
  let out := renderServerModule cfg reviewRegressionsFixtureLib
  assertTrue "reg.zero_unsafe" (!containsSubstr out "unsafe {")
  -- `LastStrVec` keeps typed `tags: StringVec<'a>` and `prefix: &'a str`.
  assertTrue "reg.last_strvec_typed" (containsSubstr out "tags: StringVec<'a>,")
  assertTrue "reg.last_strvec_from_wire"
    (containsSubstr out "StringVec::from_wire(__curry_msg, __curry_hdrs_start, __curry_sub_ool, __curry_cnt)")
  -- `MidStrVec` walks element string headers so both `tags: StringVec<'a>` and trailing `suffix: &'a str` stay typed.
  assertTrue "reg.mid_strvec_typed"
    (containsSubstr out "MidStrVec {\n        /// Transaction ID (always `0`).\n        txid: u32,\n        /// `tags`.\n        tags: StringVec<'a>,\n        /// `suffix`.\n        suffix: &'a str,")
  -- `(array<vector<string>, 2> a, string b)` walks element string bodies for both `f_a_e0` and `f_a_e1`
  -- before decoding trailing `f_b` at inline offset 48 (`16 + 32`).
  assertTrue "reg.arr_strvec_then_str_typed"
    (containsSubstr out "ArrStrVecThenStr {\n        /// Transaction ID (always `0`).\n        txid: u32,\n        /// `a`.\n        a: [StringVec<'a>; 2],\n        /// `b`.\n        b: &'a str,")
  assertTrue "reg.arr_strvec_walks_elem_strings"
    (containsSubstr out "take_str_present(__curry_msg, __curry_sh, &mut __curry_ool, 64)?;")
  assertTrue "reg.arr_strvec_decodes_e0_e1_and_trailing_b"
    (containsSubstr out "let f_a = [f_a_e0, f_a_e1];\n        let f_b = __curry_cur.take_str_present(48, 64)?;")
  -- `RawOolThenStr` (`vector<vector<u8>>` + `string`) demotes trailing `name` to `EncodedView<'a>`.
  assertTrue "reg.raw_ool_then_str_demoted"
    (containsSubstr out "RawOolThenStr {\n        /// Transaction ID (always `0`).\n        txid: u32,\n        /// `items`.\n        items: EncodedView<'a>,\n        /// `name`.\n        name: EncodedView<'a>,")
  -- `EncodedView` is re-exported as `pub use`, while private `view` helpers stay private `use`.
  assertTrue "reg.pub_use_encoded_view"
    (containsSubstr out "pub use vx_fidl_codec::view::EncodedView;")
  assertTrue "reg.priv_use_view_helpers"
    (containsSubstr out "use vx_fidl_codec::view::{DecodeCursor, ")
  -- Typed `vector<SomeStruct>` emits `SomeStructVec<'a>` and `SomeStructVec::decode_at(...)`,
  -- leaving trailing `name: &'a str` typed!
  assertTrue "reg.struct_vec_typed_variant"
    (containsSubstr out "StructVecThenStr {\n        /// Transaction ID (always `0`).\n        txid: u32,\n        /// `items`.\n        items: SomeStructVec<'a>,\n        /// `name`.\n        name: &'a str,")
  assertTrue "reg.struct_vec_decode_at"
    (containsSubstr out "let f_items = SomeStructVec::decode_at(&mut __curry_cur, 16, 8)?;")
  -- Borrowing resource `.compoundVec` response/result/event emits shared `<'b>` lifetime so
  -- `&'b mut [Option<BorrowedRes<'b>>]` satisfies `BorrowedResVec::from_slice` invariance,
  -- while `send_err` omits unused `'b`.
  assertTrue "reg.borrowed_res_vec_result_alias"
    (containsSubstr out "pub type RegListBorrowedResult<'a> = Result<&'a mut [Option<BorrowedRes<'a>>], u32>;")
  assertTrue "reg.borrowed_res_vec_send_into_lt"
    (containsSubstr out "pub fn send_into<'b>(\n        &self,\n        result: Result<&'b mut [Option<BorrowedRes<'b>>], u32>,\n        scratch: &mut [u8],\n    ) -> Result<(), Status>")
  assertTrue "reg.borrowed_res_vec_send_ok_lt"
    (containsSubstr out "pub fn send_ok<'b>(\n        &self,\n        entries: &'b mut [Option<BorrowedRes<'b>>],\n        scratch: &mut [u8],\n    ) -> Result<(), Status>")
  assertTrue "reg.borrowed_res_vec_send_err_no_unused_lt"
    (containsSubstr out "pub fn send_err(&self, err: u32, scratch: &mut [u8]) -> Result<(), Status>")
  assertTrue "reg.borrowed_res_vec_event_lt"
    (containsSubstr out "pub fn send_on_borrowed_into<'b>(\n        &self,\n        entries: &'b mut [Option<BorrowedRes<'b>>],\n        scratch: &mut [u8],\n    ) -> Result<(), Status>")
  assertTrue "reg.borrowed_res_vec_from_slice_encode"
    (containsSubstr out "BorrowedResVec::from_slice(entries).encode_at(")
  -- Both SoleRawRes and MixedRawRes reject opaque handle-bearing fields fail-closed so handles
  -- are never exposed via `EncodedView` without typed RFC-0028 rights attenuation.
  assertTrue "reg.sole_raw_no_into_encoded_view"
    (!containsSubstr out "into_encoded_view")
  assertTrue "reg.raw_handle_refuses_decode"
    (containsSubstr out "// opaque handle-bearing field rejected: handles cannot be attenuated without typed decoding")
  -- FIDL params `buf`, `slice`, `ool`, `cap` coexist cleanly with `__curry_*` locals.
  assertTrue "reg.shadow_params"
    (containsSubstr out "buf: &str")
  assertTrue "reg.shadow_locals_prefixed"
    (containsSubstr out "let mut __curry_buf: AlignedBuf<112> = AlignedBuf::uninit();")
  assertTrue "reg.shadow_write_str_uses_param_and_prefixed_ool"
    (containsSubstr out "write_str(scratch, 16, __curry_ool, buf, 64)?;")

  -- `Server.lean` reads `p.discoverableName` directly when `cfg.discoverables` has no override,
  -- and `Plan.lean` checks member handles even when top-level `resource` / `shape.maxHandles` are zero.
  let discProto : IrProtocol :=
    { (echoFixtureLib.protocols.head!) with discoverableName := some "custom.echo.WireEcho" }
  let discOut := renderServerModule { validatorCrate := "echo_fidl", targetAbi := TargetAbi.arm64 }
    { echoFixtureLib with protocols := [discProto] }
  assertTrue "reg.proto_discoverable_name_direct"
    (containsSubstr discOut "pub const ECHO_PROTOCOL_NAME: &'static str = \"custom.echo.WireEcho\";")
  let hMemTy : IrType := .handle "vmo" 3 0x80000000 false (mkShape 4 4 1 0)
  let unflaggedHStruct : IrStruct :=
    { name := "test.h/S", members := [{ name := "h", type := hMemTy, fieldShape := { offset := 0, padding := 0 } }],
      resource := false, isAnonymous := false, shape := mkShape 4 4 0 0 }
  let unflaggedHTable : IrTable :=
    { name := "test.h/T", members := [{ ordinal := 1, name := "h", type := hMemTy }],
      strict := false, resource := false, shape := mkShape 16 8 0 8 }
  let unflaggedHUnion : IrUnion :=
    { name := "test.h/U", members := [{ ordinal := 1, name := "h", type := hMemTy }],
      strict := true, resource := false, isResult := false, shape := mkShape 16 8 0 0 }
  let hLib : IrLibrary :=
    { name := "test.h", protocols := [], structs := [unflaggedHStruct],
      tables := [unflaggedHTable], unions := [unflaggedHUnion], enums := [], bits := [] }
  assertTrue "reg.struct_member_has_handles"
    ((classifyServerType hLib [] false codecFuel (.identifier "test.h/S" false (mkShape 4 4))).hasHandles)
  assertTrue "reg.table_member_has_handles"
    ((classifyServerType hLib [] false codecFuel (.identifier "test.h/T" false (mkShape 16 8))).hasHandles)
  assertTrue "reg.union_member_has_handles"
    ((classifyServerType hLib [] false codecFuel (.identifier "test.h/U" false (mkShape 16 8))).hasHandles)

  -- Compound-payload single-method table request: isolates `validate_request` from table stack
  -- locals via `#[inline(never)] decode_runner_request_chunk_0` and decodes via `StartInfo::decode_into`.
  let startInfoTable : IrTable :=
    { name := "test.runner/StartInfo", strict := false, resource := false,
      members := [{ name := "url", ordinal := 1, type := .string (some 64) false (mkShape 16 8 64 0) }],
      shape := mkShape 16 8 128 0 }
  let startReq : IrStruct :=
    { name := "test.runner/RunnerStartRequest", isAnonymous := true, resource := false,
      members := [{ name := "start_info", type := .identifier "test.runner/StartInfo" false (mkShape 16 8 128 0),
                    fieldShape := { offset := 0, padding := 0 } }],
      shape := mkShape 16 8 128 0 }
  let singleTableLib : IrLibrary :=
    { name := "test.runner"
      protocols := [{ name := "test.runner/Runner", openness := "closed",
                      methods := [{ name := "Start", ordinal := 0x1111222233334444,
                                    strict := true,
                                    hasRequest := true,
                                    requestPayload := some (.identifier "test.runner/RunnerStartRequest" false (mkShape 16 8 128 0)),
                                    hasResponse := false, responsePayload := none }] }]
      structs := [startReq]
      tables := [startInfoTable]
      unions := []
      enums := []
      bits := [] }
  let tableOut := renderServerModule cfg singleTableLib
  assertTrue "reg.single_table_outlined_chunk_0"
    (containsSubstr tableOut "fn decode_runner_request_chunk_0<'a>(")
  assertTrue "reg.single_table_calls_chunk_0"
    (containsSubstr tableOut "return decode_runner_request_chunk_0(chan, txid, __curry_ord, msg, handles);")
  assertTrue "reg.single_table_uses_decode_into"
    (containsSubstr tableOut "let mut f_start_info = StartInfo::EMPTY;\n        StartInfo::decode_into(&mut __curry_cur, 16, &mut f_start_info)?;")
  assertTrue "reg.single_table_no_decode_at"
    (!containsSubstr tableOut "StartInfo::decode_at(")

/-! ### Pure-Kernel Fixture Theorems (Audited by `lean_axiom_test`) -/

theorem budget_wide_no_chunks_vs_tight_chunks :
    let wrappers := []
    let p := budgetAndEscapeFixtureLib.protocols.head!
    let plans := (p.methods.filter (·.hasRequest)).map
      (planRequestMethod budgetAndEscapeFixtureLib wrappers true)
    let tightAbi : TargetAbi :=
      { TargetAbi.arm64 with
        codegenBudget :=
          { maxLocalInsts := 24
            maxStackFrameBytes := 64
            maxStackSendBytes := 24
            maxInlineFieldsPerFn := 2 } }
    (planRequestChunks TargetAbi.arm64 plans).isEmpty = true ∧
    (planRequestChunks tightAbi plans).length ≥ 2 := by
  decide

theorem directory_protocol_bounds :
    (directoryFixtureLib.protocols.find? (·.name == "fuchsia.io/Directory")).map protocolBufBounds =
      some (4192, 1) := by
  decide

theorem review_mid_strvec_and_raw_ool_sanitized :
    let p := reviewRegressionsFixtureLib.protocols.head!
    let m1 := (p.methods.find? (·.name == "MidStrVec")).get!
    let m2 := (p.methods.find? (·.name == "RawOolThenStr")).get!
    let m3 := (p.methods.find? (·.name == "ArrStrVecThenStr")).get!
    let mp1 := planRequestMethod reviewRegressionsFixtureLib [] false m1
    let mp2 := planRequestMethod reviewRegressionsFixtureLib [] false m2
    let mp3 := planRequestMethod reviewRegressionsFixtureLib [] false m3
    let rawArrField : ReqFieldPlan :=
      { fidlName := "a", fieldName := "a", varName := "f_a", offset := 16,
        ty := .array (.raw 16 true false) 16 2 }
    let strField : ReqFieldPlan :=
      { fidlName := "b", fieldName := "b", varName := "f_b", offset := 48,
        ty := .string (some 64) false }
    rawArrField.ty.isOpaqueOol = true ∧
    (sanitizeOpaqueOol [rawArrField, strField]).all (fun f => !f.ty.consumesOol) = true ∧
    noOolAfterOpaqueOol mp1.fields = true ∧
    mp1.fields.all (fun f => f.ty.consumesOol) = true ∧
    noOolAfterOpaqueOol mp2.fields = true ∧
    mp2.fields.all (fun f => !f.ty.consumesOol) = true ∧
    noOolAfterOpaqueOol mp3.fields = true ∧
    mp3.fields.all (fun f => f.ty.consumesOol) = true := by
  decide

/-! ### Fixture 5: Calculator-Shaped 6-Method Protocol (Chunking & Out-Param Dispatch) -/

private def calculatorFixtureLib : IrLibrary :=
  let str256 : IrType := .string (some 256) false (mkShape 16 8 0 256)
  let str32 : IrType := .string (some 32) false (mkShape 16 8 0 32)
  let i64Ty : IrType := .primitive "int64" (mkShape 8 8)
  let evalReq : IrStruct :=
    { name := "test.calc/CalculatorEvalRequest", isAnonymous := true, resource := false,
      members := [{ name := "expr", type := str256, fieldShape := { offset := 0, padding := 0 } }],
      shape := mkShape 16 8 0 256 }
  let setVarReq : IrStruct :=
    { name := "test.calc/CalculatorSetVarRequest", isAnonymous := true, resource := false,
      members :=
        [ { name := "name", type := str32, fieldShape := { offset := 0, padding := 0 } },
          { name := "value", type := i64Ty, fieldShape := { offset := 16, padding := 0 } } ],
      shape := mkShape 24 8 0 32 }
  let getVarReq : IrStruct :=
    { name := "test.calc/CalculatorGetVarRequest", isAnonymous := true, resource := false,
      members := [{ name := "name", type := str32, fieldShape := { offset := 0, padding := 0 } }],
      shape := mkShape 16 8 0 32 }
  let delVarReq : IrStruct :=
    { name := "test.calc/CalculatorDeleteVarRequest", isAnonymous := true, resource := false,
      members := [{ name := "name", type := str32, fieldShape := { offset := 0, padding := 0 } }],
      shape := mkShape 16 8 0 32 }
  { name := "test.calc"
    protocols :=
      [ { name := "test.calc/Calculator", openness := "closed"
          methods :=
            [ { name := "Eval", ordinal := 0x2c55aa1361bd8412, strict := true,
                hasRequest := true, requestPayload := some (.identifier evalReq.name false evalReq.shape),
                hasResponse := true, responsePayload := none },
              { name := "SetVar", ordinal := 0x032f1aa57db31f4b, strict := true,
                hasRequest := true, requestPayload := some (.identifier setVarReq.name false setVarReq.shape),
                hasResponse := true, responsePayload := none },
              { name := "GetVar", ordinal := 0x2330de73bb0bb40b, strict := true,
                hasRequest := true, requestPayload := some (.identifier getVarReq.name false getVarReq.shape),
                hasResponse := true, responsePayload := none },
              { name := "DeleteVar", ordinal := 0x5e44a42c9c01fdc9, strict := true,
                hasRequest := true, requestPayload := some (.identifier delVarReq.name false delVarReq.shape),
                hasResponse := true, responsePayload := none },
              { name := "History", ordinal := 0x6e4716038a282c5d, strict := true,
                hasRequest := true, requestPayload := none,
                hasResponse := true, responsePayload := none },
              { name := "Clear", ordinal := 0x0cecc85088e0c054, strict := true,
                hasRequest := true, requestPayload := none,
                hasResponse := true, responsePayload := none } ] } ]
    structs := [evalReq, setVarReq, getVarReq, delVarReq]
    tables := []
    unions := []
    enums := []
    bits := [] }

private def testCalculatorChunking : IO Unit := do
  let cfg : ServerConfig := { validatorCrate := "calc_fidl", targetAbi := TargetAbi.arm64 }
  let out := renderServerModule cfg calculatorFixtureLib
  assertTrue "calc.decode_msg_ordinal" (containsSubstr out "fn decode_msg_ordinal(msg: &[u8]) -> Option<u64>")
  assertTrue "calc.chunk_idx" (containsSubstr out "fn decode_calculator_request_chunk_idx(__curry_ord: u64) -> Option<u32>")
  assertTrue "calc.dispatch" (containsSubstr out "fn decode_calculator_request_dispatch<'a>(")
  assertTrue "calc.dispatch_0" (containsSubstr out "fn decode_calculator_request_dispatch_0<'a>(")
  assertTrue "calc.chunk_0" (containsSubstr out "fn decode_calculator_request_chunk_0<'a>(")
  assertTrue "calc.chunk_1" (containsSubstr out "fn decode_calculator_request_chunk_1<'a>(")
  assertTrue "calc.chunk_2" (containsSubstr out "fn decode_calculator_request_chunk_2<'a>(")
  assertTrue "calc.chunk_3" (containsSubstr out "fn decode_calculator_request_chunk_3<'a>(")
  -- Non-resource multi-chunk helpers use `&mut Option<CalculatorRequest<'a>>` out-param (zero SRET)
  assertTrue "calc.out_param" (containsSubstr out "__curry_out: &mut Option<CalculatorRequest<'a>>,")
  -- Cursor-using arms decode signed `i64` via verified `DecodeCursor::u64_at` instead of inlined `i64_at`
  assertTrue "calc.cursor_u64_as_i64" (containsSubstr out "__curry_cur.u64_at(32)? as i64")
  assertTrue "calc.no_inlined_i64_at" (!containsSubstr out "i64_at(")

theorem calculator_chunks_respect_arm64_budget :
    let p := calculatorFixtureLib.protocols.head!
    let plans := (p.methods.filter (·.hasRequest)).map
      (planRequestMethod calculatorFixtureLib [] false)
    let chunks := planRequestChunks TargetAbi.arm64 plans
    chunks.length = 4 ∧
    chunks.all (fun ch =>
      ch.foldl (fun acc m => acc + m.estInsts) decoderPrologueInsts ≤
        TargetAbi.arm64.codegenBudget.maxLocalInsts) = true := by
  decide

private def testMultiLevelResourceDispatchTree : IO Unit := do
  -- 10 handle-bearing request methods with tight budget forcing 10 chunks (≥ 4 leaf dispatch
  -- groups) exercises the recursive `≤ 3`-ary tail-call dispatch tree (`_dispatch_l1_0`) that
  -- prevents LLVM jump-table `br` lowering on large protocols like `fuchsia.io.Directory`/`File`.
  let hTy : IrType := .handle "channel" 4 0x80000000 false (mkShape 4 4 1 0)
  let sTy : IrType := .string (some 64) false (mkShape 16 8 0 64)
  let mkReqStruct (i : Nat) : IrStruct :=
    { name := s!"test.big/BigOp{i}Request"
      members :=
        [ { name := "h", type := hTy, fieldShape := { offset := 0, padding := 4 } },
          { name := "s", type := sTy, fieldShape := { offset := 8, padding := 0 } } ]
      resource := true
      isAnonymous := false
      shape := mkShape 24 8 1 64 }
  let structs := (List.range 10).map mkReqStruct
  let methods : List IrMethod := (List.range 10).map fun i =>
    { name := s!"Op{i}"
      ordinal := 0x1000000000000001 + i * 0x10001
      strict := true
      hasRequest := true
      requestPayload := some (.identifier s!"test.big/BigOp{i}Request" false (mkShape 24 8 1 64))
      hasResponse := false, responsePayload := none }
  let lib : IrLibrary :=
    { name := "test.big"
      protocols := [{ name := "test.big/Big", openness := "closed", methods := methods }]
      structs := structs, tables := [], unions := [], enums := [], bits := [] }
  let tightAbi : TargetAbi :=
    { TargetAbi.arm64 with
      codegenBudget := { TargetAbi.arm64.codegenBudget with maxLocalInsts := 60 } }
  let cfg : ServerConfig := { validatorCrate := "big_fidl", targetAbi := tightAbi }
  let out := renderServerModule cfg lib
  assertTrue "big.chunk_idx_0" (containsSubstr out "fn decode_big_request_chunk_idx_0(")
  assertTrue "big.chunk_9" (containsSubstr out "fn decode_big_request_chunk_9<'a>(")
  assertTrue "big.dispatch_0" (containsSubstr out "fn decode_big_request_dispatch_0<'a>(")
  assertTrue "big.dispatch_3" (containsSubstr out "fn decode_big_request_dispatch_3<'a>(")
  assertTrue "big.dispatch_l1_0" (containsSubstr out "fn decode_big_request_dispatch_l1_0<'a>(")
  assertTrue "big.dispatch_top_takes_ci"
    (containsSubstr out "fn decode_big_request_dispatch<'a>(\n    __curry_ci: u32,")
  assertTrue "big.no_out_param" (!containsSubstr out "__curry_out")

private def resolveRunfile (p : String) : IO String := do
  if ← System.FilePath.pathExists p then pure p
  else match ← IO.getEnv "RUNFILES_DIR" with
    | some rf => pure s!"{rf}/_main/{p}"
    | none => pure p

private def checkRealIrFile (label path vcrate : String) (expectedSubstrs : List String)
    (forbiddenSubstrs : List String := []) (depPaths : List String := []) : IO Unit := do
  let text ← IO.FS.readFile (← resolveRunfile path)
  let baseLib ← match FidlgenCurry.Ir.parse text with
    | .ok l => pure l
    | .error e => throw <| IO.userError s!"FAIL [{label}.parse]: {e}"
  let mut depLibs : List IrDepLibrary := []
  for dp in depPaths do
    let dText ← IO.FS.readFile (← resolveRunfile dp)
    match FidlgenCurry.Ir.parse dText with
    | .ok dl => depLibs := depLibs ++ [dl.toDep]
    | .error e => throw <| IO.userError s!"FAIL [{label}.dep_parse {dp}]: {e}"
  let lib : IrLibrary := { baseLib with deps := depLibs }
  match FidlgenCurry.Lower.validateLayoutHints lib with
  | .ok () => pure ()
  | .error e => throw <| IO.userError s!"FAIL [{label}.layout]: {e}"
  let cfg : ServerConfig := { validatorCrate := vcrate, targetAbi := TargetAbi.arm64 }
  let out := renderServerModule cfg lib
  let out2 := renderServerModule cfg lib
  assertStrEq s!"{label}.deterministic" out out2
  assertTrue s!"{label}.forbid_unsafe" (containsSubstr out "#![forbid(unsafe_code)]")
  assertTrue s!"{label}.zero_unsafe" (!containsSubstr out "unsafe {")
  assertTrue s!"{label}.no_refused_mixed_raw_handles" (!containsSubstr out "cannot be safely partitioned")
  for needle in expectedSubstrs do
    assertTrue s!"{label}.contains({needle})" (containsSubstr out needle)
  for needle in forbiddenSubstrs do
    assertTrue s!"{label}.forbids({needle})" (!containsSubstr out needle)

def testAjarOpenness : IO Unit := do
  let ajarLib : IrLibrary := {
    name := "test.openness"
    structs := []
    tables := []
    unions := []
    enums := []
    bits := []
    protocols := [
      { name := "test.openness/AjarEmpty", openness := "ajar", methods := [] },
      { name := "test.openness/ClosedEmpty", openness := "closed", methods := [] }
    ]
  }
  let cfg : ServerConfig := { validatorCrate := "openness_fidl", targetAbi := TargetAbi.arm64 }
  let out := renderServerModule cfg ajarLib
  assertTrue "ajar.openness_ajar" (containsSubstr out "const OPENNESS: ProtocolOpenness = ProtocolOpenness::Ajar;")
  assertTrue "ajar.openness_table" (containsSubstr out "const OPENNESS_TABLE: &'static [u64] = &[1, 0];")
  assertTrue "closed.no_openness_closed" (!containsSubstr out "ProtocolOpenness::Closed")

private def testCl10Regressions : IO Unit := do
  let i32Ty : IrType := .primitive "int32" (mkShape 4 4)
  let u8Ty : IrType := .primitive "uint8" (mkShape 1 1)
  let strTy : IrType := .string (some 32) false (mkShape 16 8 0 32)
  let bytes32Ty : IrType := .vector u8Ty (some 32) false (mkShape 16 8 0 32)
  let fwErrTy : IrType := .internal "framework_error" (mkShape 4 4)
  let vmoTy : IrType := .handle "vmo" 3 0x80000000 false (mkShape 4 4 1 0)
  let optEvtTy : IrType := .handle "event" 5 0x80000000 true (mkShape 4 4 1 0)
  let chanTy : IrType := .handle "channel" 4 0x80000000 false (mkShape 4 4 1 0)
  let clientPeerTy : IrType := .endpoint "client" "test.cl10/Peer" false (mkShape 4 4 1 0)
  let protoPeerTy : IrType := .identifier "test.cl10/Peer" false (mkShape 4 4 1 0)

  -- 1. Single-field `Ok { status: int32 } error int32` keeps `Ok` arm `i32` and `Err` arm `Status`.
  let checkStatusOk : IrStruct :=
    { name := "test.cl10/SvcCheckStatusResponse"
      members := [{ name := "status", type := i32Ty, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 4 4 }
  let checkStatusRes : IrUnion :=
    { name := "test.cl10/SvcCheckStatusResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier checkStatusOk.name false checkStatusOk.shape },
          { ordinal := 2, name := "err", type := i32Ty } ]
      strict := true, resource := false, isResult := true, shape := mkShape 16 8 }

  -- 2. Flexible two-way methods without `error` syntax (ordinals 1 `response` and 3 `framework_err`,
  --    no ordinal 2 `err`): both payload-bearing (`Query`) and empty (`Sync`).
  let queryOk : IrStruct :=
    { name := "test.cl10/SvcQueryResponse"
      members := [{ name := "info", type := bytes32Ty, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := true, shape := mkShape 16 8 0 32 }
  let queryFlexRes : IrUnion :=
    { name := "test.cl10/SvcQueryResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier queryOk.name false queryOk.shape },
          { ordinal := 3, name := "framework_err", type := fwErrTy } ]
      strict := false, resource := false, isResult := true, shape := mkShape 16 8 0 48 }
  let syncEmptyOk : IrStruct :=
    { name := "test.cl10/SvcSyncResponse"
      members := [], resource := false, isAnonymous := true, isEmptySuccessStruct := true,
      shape := mkShape 1 1 }
  let syncFlexRes : IrUnion :=
    { name := "test.cl10/SvcSyncResult"
      members :=
        [ { ordinal := 1, name := "response", type := .identifier syncEmptyOk.name false syncEmptyOk.shape },
          { ordinal := 3, name := "framework_err", type := fwErrTy } ]
      strict := false, resource := false, isResult := true, shape := mkShape 16 8 }

  -- 3. Handle & endpoint vectors (`<Handle>Vec` / `Opt<Handle>Vec`) in request & response payloads.
  let vmoVecTy : IrType := .vector vmoTy (some 4) false (mkShape 16 8 4 16)
  let optEvtVecTy : IrType := .vector optEvtTy (some 4) true (mkShape 16 8 4 16)
  let clientVecTy : IrType := .vector clientPeerTy (some 2) false (mkShape 16 8 2 8)
  let protoVecTy : IrType := .vector protoPeerTy (some 2) false (mkShape 16 8 2 8)
  let xferVecsReq : IrStruct :=
    { name := "test.cl10/SvcXferVecsRequest"
      members :=
        [ { name := "vmos", type := vmoVecTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "clients", type := clientVecTy, fieldShape := { offset := 16, padding := 0 } },
          { name := "protos", type := protoVecTy, fieldShape := { offset := 32, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 48 8 8 32 }
  let xferVecsResp : IrStruct :=
    { name := "test.cl10/SvcXferVecsResponse"
      members :=
        [ { name := "vmos", type := vmoVecTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "events", type := optEvtVecTy, fieldShape := { offset := 16, padding := 0 } },
          { name := "clients", type := clientVecTy, fieldShape := { offset := 32, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 48 8 10 40 }

  -- 4. Inner `EncodedView` propagation through `.structTy`, `.boxTy`, and `.compoundVec`.
  let nestedBytesVecTy : IrType :=
    .vector (.vector u8Ty (some 16) false (mkShape 16 8 0 16)) (some 4) false (mkShape 16 8 0 80)
  let nestedVmoVecTy : IrType :=
    .vector (.vector vmoTy (some 2) false (mkShape 16 8 2 8)) (some 2) false (mkShape 16 8 4 48)
  let opaqueBag : IrStruct :=
    { name := "test.cl10/OpaqueBag"
      members := [{ name := "nested", type := nestedBytesVecTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := false, isAnonymous := false, shape := mkShape 16 8 0 80 }
  let rawHandleBag : IrStruct :=
    { name := "test.cl10/RawHandleBag"
      members := [{ name := "nested_h", type := nestedVmoVecTy, fieldShape := { offset := 0, padding := 0 } }]
      resource := true, isAnonymous := false, shape := mkShape 16 8 4 48 }
  let opaqueBagTy : IrType := .identifier opaqueBag.name false opaqueBag.shape
  let optOpaqueBagTy : IrType := .identifier opaqueBag.name true (mkShape 8 8 0 96)
  let opaqueBagVecTy : IrType := .vector opaqueBagTy (some 2) false (mkShape 16 8 0 192)
  let rawHandleBagTy : IrType := .identifier rawHandleBag.name false rawHandleBag.shape
  let optRawHandleBagTy : IrType := .identifier rawHandleBag.name true (mkShape 8 8 4 64)
  let rawHandleBagVecTy : IrType := .vector rawHandleBagTy (some 2) false (mkShape 16 8 8 128)
  let bagThenStrReq : IrStruct :=
    { name := "test.cl10/SvcBagThenStrRequest"
      members :=
        [ { name := "bag", type := opaqueBagTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "after", type := strTy, fieldShape := { offset := 16, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 32 8 0 112 }
  let mixedBagHandlesReq : IrStruct :=
    { name := "test.cl10/SvcMixedBagHandlesRequest"
      members :=
        [ { name := "ch", type := chanTy, fieldShape := { offset := 0, padding := 4 } },
          { name := "hbag", type := rawHandleBagTy, fieldShape := { offset := 8, padding := 0 } } ]
      resource := true, isAnonymous := true, shape := mkShape 24 8 5 48 true }
  let getOpaqueBagResp : IrStruct :=
    { name := "test.cl10/SvcGetOpaqueBagResponse"
      members :=
        [ { name := "bag", type := opaqueBagTy, fieldShape := { offset := 0, padding := 0 } },
          { name := "opt_bag", type := optOpaqueBagTy, fieldShape := { offset := 16, padding := 0 } },
          { name := "bags", type := opaqueBagVecTy, fieldShape := { offset := 24, padding := 0 } } ]
      resource := false, isAnonymous := true, shape := mkShape 40 8 0 368 }

  let cl10Lib : IrLibrary :=
    { name := "test.cl10"
      protocols :=
        [ { name := "test.cl10/Peer", openness := "closed", methods := [] },
          { name := "test.cl10/Svc"
            openness := "open"
            methods :=
              [ { name := "CheckStatus", ordinal := 0xa001, strict := true,
                  hasRequest := true, requestPayload := none,
                  hasResponse := true,
                  responsePayload := some (.identifier checkStatusRes.name false checkStatusRes.shape) },
                { name := "Query", ordinal := 0xa002, strict := false,
                  hasRequest := true, requestPayload := none,
                  hasResponse := true,
                  responsePayload := some (.identifier queryFlexRes.name false queryFlexRes.shape) },
                { name := "Sync", ordinal := 0xa003, strict := false,
                  hasRequest := true, requestPayload := none,
                  hasResponse := true,
                  responsePayload := some (.identifier syncFlexRes.name false syncFlexRes.shape) },
                { name := "XferVecs", ordinal := 0xa004, strict := true,
                  hasRequest := true,
                  requestPayload := some (.identifier xferVecsReq.name false xferVecsReq.shape),
                  hasResponse := true,
                  responsePayload := some (.identifier xferVecsResp.name false xferVecsResp.shape) },
                { name := "BagThenStr", ordinal := 0xa005, strict := true,
                  hasRequest := true,
                  requestPayload := some (.identifier bagThenStrReq.name false bagThenStrReq.shape),
                  hasResponse := false, responsePayload := none },
                { name := "MixedBagHandles", ordinal := 0xa006, strict := true,
                  hasRequest := true,
                  requestPayload := some (.identifier mixedBagHandlesReq.name false mixedBagHandlesReq.shape),
                  hasResponse := false, responsePayload := none },
                { name := "GetOpaqueBag", ordinal := 0xa007, strict := true,
                  hasRequest := true, requestPayload := none,
                  hasResponse := true,
                  responsePayload := some (.identifier getOpaqueBagResp.name false getOpaqueBagResp.shape) } ] } ]
      structs :=
        [ opaqueBag, rawHandleBag, checkStatusOk, queryOk, syncEmptyOk,
          xferVecsReq, xferVecsResp, bagThenStrReq, mixedBagHandlesReq, getOpaqueBagResp ]
      tables := []
      unions := [checkStatusRes, queryFlexRes, syncFlexRes]
      enums := []
      bits := [] }

  -- Verify inner `EncodedView` propagation flags directly on `.structTy`, `.boxTy`, and `.compoundVec`.
  let wrappers := FidlgenCurry.Codegen.Rust.IrAnalysis.payloadWrapperNames cl10Lib
  let cls := classifyServerType cl10Lib wrappers true codecFuel
  let stBag := cls opaqueBagTy
  let stBoxBag := cls optOpaqueBagTy
  let stVecBag := cls opaqueBagVecTy
  assertTrue "cl10.opaque_bag.struct_opaque_ool" stBag.isOpaqueOol
  assertTrue "cl10.opaque_bag.box_opaque_ool" stBoxBag.isOpaqueOol
  assertTrue "cl10.opaque_bag.vec_opaque_ool" stVecBag.isOpaqueOol
  assertTrue "cl10.opaque_bag.struct_not_encodable" (!stBag.encodable)
  assertTrue "cl10.opaque_bag.box_not_encodable" (!stBoxBag.encodable)
  assertTrue "cl10.opaque_bag.vec_not_encodable" (!stVecBag.encodable)
  let stHBag := cls rawHandleBagTy
  let stBoxHBag := cls optRawHandleBagTy
  let stVecHBag := cls rawHandleBagVecTy
  assertTrue "cl10.raw_hbag.struct_raw_handles" stHBag.isRawWithHandles
  assertTrue "cl10.raw_hbag.box_raw_handles" stBoxHBag.isRawWithHandles
  assertTrue "cl10.raw_hbag.vec_raw_handles" stVecHBag.isRawWithHandles
  assertTrue "cl10.raw_hbag.struct_not_encodable" (!stHBag.encodable)

  let cfg : ServerConfig :=
    { validatorCrate := "cl10_fidl"
      targetAbi := TargetAbi.arm64
      useTypedEndpoints := true }
  let out := renderServerModule cfg cl10Lib
  assertTrue "cl10.zero_unsafe" (!containsSubstr out "unsafe {")

  -- 1. `Ok { status: i32 }` stays `Result<i32, Status>`, `send_ok(&self, status: i32)`, `send_err(&self, err: Status)`.
  assertTrue "cl10.status_ok.result_alias"
    (containsSubstr out "pub type SvcCheckStatusResult = Result<i32, Status>;")
  assertTrue "cl10.status_ok.send_ok_i32"
    (containsSubstr out "pub fn send_ok(&self, status: i32) -> Result<(), Status>")
  assertTrue "cl10.status_ok.send_err_status"
    (containsSubstr out "pub fn send_err(&self, err: Status) -> Result<(), Status>")

  -- 2. Flexible two-way methods without `error` syntax emit typed `send` / `send_into` (not `.raw`
  --    and not `Result` / `send_ok` / `send_err`).
  assertTrue "cl10.flex_no_err.no_query_result_alias"
    (!containsSubstr out "SvcQueryResult")
  assertTrue "cl10.flex_no_err.no_sync_result_alias"
    (!containsSubstr out "SvcSyncResult")
  let queryRespImpl := ((out.splitOn "impl<'a> SvcQueryResponder<'a> {").drop 1).headD ""
  let queryRespBody := (queryRespImpl.splitOn "\n}\n").headD queryRespImpl
  assertTrue "cl10.flex_no_err.query_send_into"
    (containsSubstr queryRespBody "pub fn send_into(&self, info: &[u8], scratch: &mut [u8]) -> Result<(), Status>")
  assertTrue "cl10.flex_no_err.query_send"
    (containsSubstr queryRespBody "pub fn send(&self, info: &[u8]) -> Result<(), Status>")
  assertTrue "cl10.flex_no_err.query_writes_ord1_union"
    (containsSubstr queryRespBody "write_union_ool(scratch, 16, 1, __curry_env_bytes, 0)")
  assertTrue "cl10.flex_no_err.query_no_send_ok"
    (!containsSubstr queryRespBody "fn send_ok(")
  let syncRespImpl := ((out.splitOn "impl<'a> SvcSyncResponder<'a> {").drop 1).headD ""
  let syncRespBody := (syncRespImpl.splitOn "\n}\n").headD syncRespImpl
  assertTrue "cl10.flex_no_err.sync_send_into"
    (containsSubstr syncRespBody "pub fn send_into(&self, scratch: &mut [u8]) -> Result<(), Status>")
  assertTrue "cl10.flex_no_err.sync_send"
    (containsSubstr syncRespBody "pub fn send(&self) -> Result<(), Status>")
  assertTrue "cl10.flex_no_err.sync_writes_inline_ord1"
    (containsSubstr syncRespBody "write_union_inline(scratch, 16, 1, 0, 0)")
  assertTrue "cl10.flex_no_err.sync_no_send_ok"
    (!containsSubstr syncRespBody "fn send_ok(")

  -- 3. Handle & endpoint vector request fields + responder parameters.
  assertTrue "cl10.hvec.req_vmo_vec_field"
    (containsSubstr out "vmos: VmoVec<'a>,")
  assertTrue "cl10.hvec.req_client_vec_field"
    (containsSubstr out "clients: ClientEndPeerMarkerVec<'a>,")
  assertTrue "cl10.hvec.req_proto_vec_field"
    (containsSubstr out "protos: ClientEndPeerMarkerVec<'a>,")
  assertTrue "cl10.hvec.req_vmo_vec_decode"
    (containsSubstr out "VmoVec::decode_at(&mut __curry_cur, 16, 4,")
  assertTrue "cl10.hvec.req_client_vec_decode"
    (containsSubstr out "ClientEndPeerMarkerVec::decode_at(")
  assertTrue "cl10.hvec.resp_vmo_slice_param"
    (containsSubstr out "vmos: &mut [Option<Vmo>],")
  assertTrue "cl10.hvec.resp_opt_event_slice_param"
    (containsSubstr out "events: Option<&mut [Option<Option<Event>>]>,")
  assertTrue "cl10.hvec.resp_client_slice_param"
    (containsSubstr out "clients: &mut [Option<ClientEnd<PeerMarker>>],")
  assertTrue "cl10.hvec.resp_vmo_from_slice_encode"
    (containsSubstr out "VmoVec::from_slice(vmos).encode_at(")
  assertTrue "cl10.hvec.resp_opt_event_from_slice_encode"
    (containsSubstr out "OptEventVec::from_slice(__curry_hv).encode_at(")

  -- 4. Inner `EncodedView` propagation in generated code:
  --    * `BagThenStr` demotes both `bag` and `after` to `EncodedView<'a>`.
  --    * `MixedBagHandles` rejects opaque handle-bearing fields fail-closed.
  --    * `SvcGetOpaqueBagResponder` falls back to `.raw` (`send_encoded` only, no `OpaqueBag.encode_at`).
  assertTrue "cl10.prop.bag_then_str_demoted"
    (containsSubstr out "BagThenStr {\n        /// Transaction ID (always `0`).\n        txid: u32,\n        /// `bag`.\n        bag: EncodedView<'a>,\n        /// `after`.\n        after: EncodedView<'a>,")
  assertTrue "cl10.prop.mixed_bag_handles_refused"
    (containsSubstr out "// opaque handle-bearing field rejected: handles cannot be attenuated without typed decoding")
  let opaqueRespImpl := ((out.splitOn "impl<'a> SvcGetOpaqueBagResponder<'a> {").drop 1).headD ""
  let opaqueRespBody := (opaqueRespImpl.splitOn "\n}\n").headD opaqueRespImpl
  assertTrue "cl10.prop.opaque_bag_responder_has_send_encoded"
    (containsSubstr opaqueRespBody "pub fn send_encoded(")
  assertTrue "cl10.prop.opaque_bag_responder_no_typed_send"
    (!containsSubstr opaqueRespBody "pub fn send_into(" &&
     !containsSubstr opaqueRespBody "OpaqueBag" &&
     !containsSubstr opaqueRespBody ".encode_at(")

/-! ### Fixture 6: Self-Contained Host-Compile Test Crate (`Types` + `CodingTable` + `Server`) -/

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

private def envOolBytes (sh : IrTypeShapeV2) : Nat :=
  sh.maxOutOfLine + (if sh.inlineSize <= 4 then 0 else FidlgenCurry.Lower.alignUp sh.inlineSize 8)

private def mkAutoResultUnion (name : String) (members : List IrUnionMember)
    (resource : Bool := false) : IrUnion :=
  let maxH := members.foldl (fun acc m => Nat.max acc m.type.shape.maxHandles) 0
  let maxOol := members.foldl (fun acc m => Nat.max acc (envOolBytes m.type.shape)) 0
  { name := name
    members := members
    strict := true
    resource := resource
    isResult := true
    shape :=
      { inlineSize := 16
        alignment := 8
        depth := 1
        maxHandles := maxH
        maxOutOfLine := maxOol
        hasPadding := false
        hasFlexibleEnvelope := false } }

def serverHostFixtureLib : IrLibrary :=
  let u8Ty : IrType := .primitive "uint8" (mkShape 1 1)
  let u16Ty : IrType := .primitive "uint16" (mkShape 2 2)
  let u32Ty : IrType := .primitive "uint32" (mkShape 4 4)
  let u64Ty : IrType := .primitive "uint64" (mkShape 8 8)
  let i32Ty : IrType := .primitive "int32" (mkShape 4 4)
  let fwErrTy : IrType := .internal "framework_error" (mkShape 4 4)
  let str32Ty : IrType := .string (some 32) false (mkShape 16 8 0 32)
  -- ZX_OBJ_TYPE_EVENT = 5, ZX_RIGHTS_BASIC = 0x0000c003
  let basicEventTy : IrType := .handle "event" 5 0x0000c003 false (mkShape 4 4 1 0)
  let optBasicEventTy : IrType := .handle "event" 5 0x0000c003 true (mkShape 4 4 1 0)

  -- 1. `closed protocol ClosedSvc`
  let closedNotifyReq := mkAutoStruct "test.server.host/ClosedSvcNotifyPaddedRequest"
    [("tag", u8Ty), ("count", u32Ty), ("label", str32Ty), ("token", basicEventTy)]
    (resource := true)
  let closedFetchReq := mkAutoStruct "test.server.host/ClosedSvcFetchPairRequest"
    [("key", u32Ty)]
  let closedFetchResp := mkAutoStruct "test.server.host/ClosedSvcFetchPairResponse"
    [("code", u16Ty), ("note", str32Ty)]
  let closedApplyReq := mkAutoStruct "test.server.host/ClosedSvcApplyConfigRequest"
    [("mode", u16Ty)]
  let closedApplyOk := mkAutoStruct "test.server.host/ClosedSvcApplyConfigResponse"
    [("applied", u64Ty), ("tag", u8Ty)]
  let closedApplyRes := mkAutoResultUnion "test.server.host/ClosedSvcApplyConfigResult"
    [ { ordinal := 1, name := "response", type := .identifier closedApplyOk.name false closedApplyOk.shape },
      { ordinal := 2, name := "err", type := u32Ty } ]
  let closedOnReadyEvt := mkAutoStruct "test.server.host/ClosedSvcOnReadyRequest"
    [("code", u32Ty), ("message", str32Ty)]

  -- 2. `ajar protocol AjarSvc`
  let ajarStrictPokeReq := mkAutoStruct "test.server.host/AjarSvcStrictPokeRequest" [("val", u32Ty)]
  let ajarFlexPokeReq := mkAutoStruct "test.server.host/AjarSvcFlexPokeRequest" [("val", u32Ty)]
  let ajarStrictPingReq := mkAutoStruct "test.server.host/AjarSvcStrictPingRequest" [("val", u32Ty)]
  let ajarStrictPingResp := mkAutoStruct "test.server.host/AjarSvcStrictPingResponse" [("out", u32Ty)]
  let ajarOnNoticeEvt := mkAutoStruct "test.server.host/AjarSvcOnNoticeRequest"
    [("val", u32Ty), ("evt", basicEventTy)]
    (resource := true)

  -- 3. `open protocol OpenSvc`
  let openStrictFireReq := mkAutoStruct "test.server.host/OpenSvcStrictFireRequest" [("val", u32Ty)]
  let openFlexFireReq := mkAutoStruct "test.server.host/OpenSvcFlexFireRequest"
    [("val", u32Ty), ("opt_tok", optBasicEventTy)]
    (resource := true)
  let openStrictEchoReq := mkAutoStruct "test.server.host/OpenSvcStrictEchoRequest" [("val", u32Ty)]
  let openStrictEchoResp := mkAutoStruct "test.server.host/OpenSvcStrictEchoResponse" [("out", u32Ty)]
  let openFlexEchoReq := mkAutoStruct "test.server.host/OpenSvcFlexEchoRequest" [("val", u32Ty)]
  let openFlexEchoOk := mkAutoStruct "test.server.host/OpenSvcFlexEchoResponse" [("out", u32Ty)]
  let openFlexEchoRes := mkAutoResultUnion "test.server.host/OpenSvcFlexEchoResult"
    [ { ordinal := 1, name := "response", type := .identifier openFlexEchoOk.name false openFlexEchoOk.shape },
      { ordinal := 2, name := "err", type := i32Ty },
      { ordinal := 3, name := "framework_err", type := fwErrTy } ]

  { name := "test.server.host"
    protocols :=
      [ { name := "test.server.host/ClosedSvc"
          openness := "closed"
          methods :=
            [ { name := "NotifyPadded", ordinal := 0x1010000000000001, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier closedNotifyReq.name false closedNotifyReq.shape),
                hasResponse := false, responsePayload := none },
              { name := "FetchPair", ordinal := 0x1010000000000002, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier closedFetchReq.name false closedFetchReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier closedFetchResp.name false closedFetchResp.shape) },
              { name := "ApplyConfig", ordinal := 0x1010000000000003, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier closedApplyReq.name false closedApplyReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier closedApplyRes.name false closedApplyRes.shape) },
              { name := "OnReady", ordinal := 0x1010000000000004, strict := true,
                hasRequest := false, requestPayload := none,
                hasResponse := true,
                responsePayload := some (.identifier closedOnReadyEvt.name false closedOnReadyEvt.shape) } ] },
        { name := "test.server.host/AjarSvc"
          openness := "ajar"
          methods :=
            [ { name := "StrictPoke", ordinal := 0x2020000000000001, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier ajarStrictPokeReq.name false ajarStrictPokeReq.shape),
                hasResponse := false, responsePayload := none },
              { name := "FlexPoke", ordinal := 0x2020000000000002, strict := false,
                hasRequest := true,
                requestPayload := some (.identifier ajarFlexPokeReq.name false ajarFlexPokeReq.shape),
                hasResponse := false, responsePayload := none },
              { name := "StrictPing", ordinal := 0x2020000000000003, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier ajarStrictPingReq.name false ajarStrictPingReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier ajarStrictPingResp.name false ajarStrictPingResp.shape) },
              { name := "OnNotice", ordinal := 0x2020000000000004, strict := false,
                hasRequest := false, requestPayload := none,
                hasResponse := true,
                responsePayload := some (.identifier ajarOnNoticeEvt.name false ajarOnNoticeEvt.shape) } ] },
        { name := "test.server.host/OpenSvc"
          openness := "open"
          methods :=
            [ { name := "StrictFire", ordinal := 0x3030000000000001, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier openStrictFireReq.name false openStrictFireReq.shape),
                hasResponse := false, responsePayload := none },
              { name := "FlexFire", ordinal := 0x3030000000000002, strict := false,
                hasRequest := true,
                requestPayload := some (.identifier openFlexFireReq.name false openFlexFireReq.shape),
                hasResponse := false, responsePayload := none },
              { name := "StrictEcho", ordinal := 0x3030000000000003, strict := true,
                hasRequest := true,
                requestPayload := some (.identifier openStrictEchoReq.name false openStrictEchoReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier openStrictEchoResp.name false openStrictEchoResp.shape) },
              { name := "FlexEcho", ordinal := 0x3030000000000004, strict := false,
                hasRequest := true,
                requestPayload := some (.identifier openFlexEchoReq.name false openFlexEchoReq.shape),
                hasResponse := true,
                responsePayload := some (.identifier openFlexEchoRes.name false openFlexEchoRes.shape) } ] } ]
    structs :=
      [ closedNotifyReq, closedFetchReq, closedFetchResp, closedApplyReq, closedApplyOk,
        closedOnReadyEvt, ajarStrictPokeReq, ajarFlexPokeReq, ajarStrictPingReq,
        ajarStrictPingResp, ajarOnNoticeEvt, openStrictFireReq, openFlexFireReq,
        openStrictEchoReq, openStrictEchoResp, openFlexEchoReq, openFlexEchoOk ]
    tables := []
    unions := [closedApplyRes, openFlexEchoRes]
    enums := []
    bits := [] }

theorem serverHostFixtureLib_valid_layout :
    (match FidlgenCurry.Lower.validateLayoutHints serverHostFixtureLib with
     | .ok () => true
     | .error _ => false) = true := by
  decide

def renderServerHostFixtureCrate : IO String := do
  let compiled ← match FidlgenCurry.Codegen.CodingTable.compileIrLibrary serverHostFixtureLib with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"FAIL [serverHostFixtureLib.compileIrLibrary]: {e}"
  let typesCfg : FidlgenCurry.Codegen.Rust.Facets.Types.TypesConfig :=
    { layoutMode := .wireView
      hasClientMarkers := true
      includeUnknownVariants := true
      emitWireScalarImpls := false
      emitProtocolOrdinals := false
      emitProtocolMarkers := true
      markerProxyMode := .noSyncProxy
      standaloneModule := false
      lineWidth := 100 }
  let ctCfg : FidlgenCurry.Codegen.CodingTable.EmitRustTableConfig :=
    { standaloneModule := false
      emitLibraryDispatchers := true
      lineWidth := 100 }
  let srvCfg : ServerConfig :=
    { validatorCrate := ""
      targetAbi := TargetAbi.arm64
      emitSharedMarker := false
      useTypedEndpoints := true
      standaloneModule := false
      lineWidth := 100 }
  let items : List RustItem :=
    FidlgenCurry.Codegen.Rust.Facets.Types.emitTypesItems serverHostFixtureLib typesCfg ++
    FidlgenCurry.Codegen.CodingTable.emitRustCodingTableItems compiled ctCfg ++
    emitServerItems srvCfg serverHostFixtureLib
  let mod : RustModule :=
    { doc :=
        [ "Self-contained `#![no_std]` `#![forbid(unsafe_code)]` `#![deny(warnings)]` server fixture crate (`Types` + `CodingTable` + `Server`).",
          "",
          "GENERATED by `//tools/fidl/fidlgen_curry/codegen/rust/facets/server:server_test_bin`. DO NOT EDIT." ]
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
  assertTrue "host_fixture.no_unsafe" (!containsSubstr rs "unsafe {")
  assertTrue "host_fixture.deny_warnings" (containsSubstr rs "#![deny(warnings)]")
  assertTrue "host_fixture.closed_svc" (containsSubstr rs "pub fn decode_closed_svc_request<'a>(")
  assertTrue "host_fixture.ajar_svc" (containsSubstr rs "pub fn decode_ajar_svc_request<'a>(")
  assertTrue "host_fixture.open_svc" (containsSubstr rs "pub fn decode_open_svc_request<'a>(")
  return rs

end FidlgenCurry.Codegen.Rust.Facets.Server.Tests

def main (args : List String) : IO Unit := do
  let runUnitSuites : IO Unit := do
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testEchoFixture
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testDirectoryFixture
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testBudgetParameterizationAndEscaping
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testReviewRegressions
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testCalculatorChunking
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testMultiLevelResourceDispatchTree
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testAjarOpenness
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.testCl10Regressions
    let _ ← FidlgenCurry.Codegen.Rust.Facets.Server.Tests.renderServerHostFixtureCrate
    IO.println "PASS: fidlgen_curry Rust AST server facet tests"
  match args with
  | ["--render-host-test", outPath] =>
    let rs ← FidlgenCurry.Codegen.Rust.Facets.Server.Tests.renderServerHostFixtureCrate
    IO.FS.writeFile outPath rs
  | ["--with-real-ir", echoPath, examplesPath, ioPath, unkPath, processPath, ldsvcPath] =>
    runUnitSuites
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.checkRealIrFile
      "real_echo" echoPath "echo_fidl"
      [ "pub struct EchoMarker;",
        "impl FidlProtocol for EchoMarker {",
        "type ControlHandle<'a> = ();",
        "let _ = chan;",
        "pub struct EchoEchoStringResponder<'a>",
        "pub type EchoResponder<'a> = EchoEchoStringResponder<'a>;",
        "pub enum EchoRequest<'a>",
        "pub fn decode_echo_request<'a>(",
        "pub use self::decode_echo_request as decode_request;" ]
      [ "EchoControlHandle",
        "EchoEventSender",
        "EventSender",
        "const OPENNESS:",
        "pub fn control_handle(&self)" ]
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.checkRealIrFile
      "real_examples" examplesPath "examples_fidl"
      [ "pub struct EchoMarker;",
        "type ControlHandle<'a> = EchoEventSender<'a>;",
        "EchoEventSender::new(chan)",
        "pub fn control_handle(&self) -> EchoEventSender<'_>",
        "pub enum EchoRequest<'a>",
        "EchoString {",
        "SendString {",
        "pub struct EchoEventSender<'a>",
        "pub fn send_on_string_into(" ]
      [ "EchoControlHandle" ]
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.checkRealIrFile
      "real_io" ioPath "io_fidl"
      [ "pub struct DirectoryMarker;",
        "impl FidlProtocol for DirectoryMarker {",
        "const OPENNESS: ProtocolOpenness = ProtocolOpenness::Open;",
        "const OPENNESS_TABLE: &'static [u64] =",
        "pub enum DirectoryRequest<'a>",
        "pub fn decode_directory_request<'a>(" ]
      [ "DirectoryControlHandle" ]
      [unkPath]
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.checkRealIrFile
      "real_process" processPath "process_fidl"
      [ "pub use vx_fidl_codec::view::EncodedView;",
        "pub enum LauncherRequest<'a>",
        "args: EncodedView<'a>,",
        "environ: EncodedView<'a>,",
        "names: NameInfoVec<'a>,",
        "handles: HandleInfoVec<'a>,",
        "NameInfoVec::decode_at(&mut __curry_cur, 16, u32::MAX as usize)?",
        "HandleInfoVec::decode_at(&mut __curry_cur, 16, u32::MAX as usize)?" ]
      [ "names: EncodedView<'a>",
        "handles: EncodedView<'a>" ]
      [ioPath, unkPath, ldsvcPath]
    FidlgenCurry.Codegen.Rust.Facets.Server.Tests.checkRealIrFile
      "real_ldsvc" ldsvcPath "ldsvc_fidl"
      [ "pub struct LoaderMarker;",
        "pub enum LoaderRequest<'a>",
        "pub fn decode_loader_request<'a>(" ]
      []
    IO.println "PASS: real fidlc IR server codegen verified (echo, fuchsia.examples, fuchsia.io, fuchsia.process, fuchsia.ldsvc)"
  | _ =>
    runUnitSuites
