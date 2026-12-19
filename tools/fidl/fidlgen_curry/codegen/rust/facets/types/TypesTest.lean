-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import Lean.Data.Json
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Types

/-!
# Unit, Kernel-Decide, Real-IR & Golden Tests for the Rust AST Types Facet

Verifies `FidlgenCurry.Codegen.Rust.Facets.Types` over layout-validated, schema-lowered
FIDL IR fixtures and real `fidlc` `*.fidl.json` files (via `--render` / `--check-echo` CLI modes):
* Primitive `const`s (unsigned, negative signed, bool, float),
* `bits` (`#[repr(transparent)]`, `EMPTY`, member consts, `7u32` mask literal, bitwise helpers,
  `core::ops::BitOr`, `EMPTY`-member collision guard, automatic/opt-in `WireScalar`),
* `enum`s (strict `≤ 3` `match`, strict `> 3` jump-table-free `if`-chain with signed discriminants,
  and flexible `#[repr(transparent)]` with `from_raw_allow_unknown` / `is_unknown`),
* `struct`s (value POD with optional `#[repr(C)]`, value with floats, empty unit struct,
  borrowing wire-view vs slice-owned layouts, keyword-escaped fields, resource structs with
  `vx_zx` handles & `ClientEnd`/`ServerEnd` endpoints, payload-wrapper exclusion),
* `vector<Color>`, `vector<Point>`, `vector<handle:VMO>` (automatic `WireScalar` for enum/bits
  in `ScalarVec<'a, T>` under `wireView`, plus `PointVec<'a>`, `OptPointVec<'a>`, `VmoVec<'a>`,
  `OptVmoVec<'a>` cross-facet view references),
* `table`s (ordinal sorting, `Option<T>` fields, `EMPTY`, `core::default::Default`, value vs resource),
* `union`s (strict & flexible with `Unknown { ordinal: u64 }`, `UnknownOrdinal` collision guard,
  value vs resource, result exclusion),
* Protocol method ordinal constants, protocol markers, and `impl ProtocolMarker` /
  `impl DiscoverableProtocolMarker` (`NoSyncProxy`, `generatedSyncProxy`, `omitImpl`),
* Automatic `Imports.deriveImportPlan` collection and collision-safety (no local shadowing),
* Fail-closed integer literal validation (`validateIntLiterals`),
* Real `//third_party/fuchsia/sdk/fidl:fidl/examples/routing/echo/echo.fidl.json` end-to-end golden test.
-/

open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.Facets.Types

namespace FidlgenCurry.Codegen.Rust.Facets.Types.Tests

/-! ## 1. Layout-Validated Comprehensive IR Fixtures -/

private def mkShape (sz al mh mool : Nat) (hasPad : Bool := false) : IrTypeShapeV2 :=
  { inlineSize := sz, alignment := al, depth := 0, maxHandles := mh,
    maxOutOfLine := mool, hasPadding := hasPad, hasFlexibleEnvelope := false }

private def u32MaxSat : Nat := 4294967295

private def comprehensiveLib : IrLibrary :=
  let shU8 := mkShape 1 1 0 0
  let shU16 := mkShape 2 2 0 0
  let shI32 := mkShape 4 4 0 0
  let shU32 := mkShape 4 4 0 0
  let shF64 := mkShape 8 8 0 0
  let shH := mkShape 4 4 1 0
  let shStr16 := mkShape 16 8 0 16
  let shBytes32 := mkShape 16 8 0 32
  let shU32Vec4 := mkShape 16 8 0 16
  let shBoolVec8 := mkShape 16 8 0 8
  let shStrVec2 := mkShape 16 8 0 64

  let tBool := IrType.primitive "bool" shU8
  let tU8 := IrType.primitive "uint8" shU8
  let tI32 := IrType.primitive "int32" shI32
  let tU32 := IrType.primitive "uint32" shU32
  let tF64 := IrType.primitive "float64" shF64
  let tStr16 := IrType.string (some 16) false shStr16
  let tOptBytes32 := IrType.vector tU8 (some 32) true shBytes32
  let tU32Vec4 := IrType.vector tU32 (some 4) false shU32Vec4
  let tBoolVec8 := IrType.vector tBool (some 8) false shBoolVec8
  let tStrVec2 := IrType.vector (IrType.string (some 16) false shStr16) (some 2) false shStrVec2
  let tOptStrVec2 := IrType.vector (IrType.string (some 16) true shStr16) (some 2) true shStrVec2

  let tFlags := IrType.identifier "test.types/OpenFlags" false shU32
  let tColor := IrType.identifier "test.types/Color" false shU8
  let tErrCode := IrType.identifier "test.types/ErrorCode" false shI32
  let tMode := IrType.identifier "test.types/Mode" false shU16

  let tChan := IrType.handle "channel" 4 0x80000000 false shH
  let tOptVmo := IrType.handle "vmo" 3 0x80000000 true shH
  let tEvent := IrType.handle "event" 5 0x80000000 false shH
  let tRawH := IrType.handle "handle" 0 0x80000000 false shH
  let tOptRawH := IrType.handle "handle" 0 0x80000000 true shH
  let tClientEnd := IrType.endpoint "client" "test.types/Store" false shH
  let tOptServerEnd := IrType.endpoint "server" "test.types/Store" true shH

  let openFlagsBits : IrBits := {
    name := "test.types/OpenFlags", subtype := "uint32", strict := true, mask := 7
    members := [{ name := "READ", value := "1" }, { name := "WRITE", value := "2" }, { name := "EXEC", value := "4" }]
  }
  let colorEnum : IrEnum := {
    name := "test.types/Color", subtype := "uint8", strict := true
    members := [{ name := "RED", value := "1" }, { name := "GREEN", value := "2" }, { name := "BLUE", value := "3" }]
  }
  let errorCodeEnum : IrEnum := {
    name := "test.types/ErrorCode", subtype := "int32", strict := true
    members := [
      { name := "OK", value := "0" }, { name := "NOT_FOUND", value := "-1" },
      { name := "ACCESS_DENIED", value := "-2" }, { name := "INTERNAL", value := "-3" }
    ]
  }
  let modeEnum : IrEnum := {
    name := "test.types/Mode", subtype := "uint16", strict := false
    members := [{ name := "FAST", value := "1" }, { name := "SAFE", value := "2" }]
  }

  let emptyStruct : IrStruct := {
    name := "test.types/Empty", members := []
    resource := false, isAnonymous := false, shape := mkShape 1 1 0 0
  }
  let pointStruct : IrStruct := {
    name := "test.types/Point"
    members := [
      { name := "x", type := tI32, fieldShape := { offset := 0, padding := 0 } },
      { name := "y", type := tI32, fieldShape := { offset := 4, padding := 0 } },
      { name := "flags", type := tFlags, fieldShape := { offset := 8, padding := 0 } }
    ]
    resource := false, isAnonymous := false, shape := mkShape 12 4 0 0
  }
  let sampleStruct : IrStruct := {
    name := "test.types/Sample"
    members := [
      { name := "weight", type := tF64, fieldShape := { offset := 0, padding := 0 } },
      { name := "tag", type := tU8, fieldShape := { offset := 8, padding := 7 } }
    ]
    resource := false, isAnonymous := false, shape := mkShape 16 8 0 0 true
  }
  let messageStruct : IrStruct := {
    name := "test.types/Message"
    members := [
      { name := "name", type := tStr16, fieldShape := { offset := 0, padding := 0 } },
      { name := "data", type := tOptBytes32, fieldShape := { offset := 16, padding := 0 } },
      { name := "ids", type := tU32Vec4, fieldShape := { offset := 32, padding := 0 } },
      { name := "bits", type := tBoolVec8, fieldShape := { offset := 48, padding := 0 } },
      { name := "labels", type := tStrVec2, fieldShape := { offset := 64, padding := 0 } },
      { name := "opt_labels", type := tOptStrVec2, fieldShape := { offset := 80, padding := 0 } },
      { name := "type", type := tU32, fieldShape := { offset := 96, padding := 0 } },
      { name := "self", type := tU8, fieldShape := { offset := 100, padding := 3 } }
    ]
    resource := false, isAnonymous := false, shape := mkShape 104 8 0 (16 + 32 + 16 + 8 + 64 + 64) true
  }
  let transferStruct : IrStruct := {
    name := "test.types/Transfer"
    members := [
      { name := "chan", type := tChan, fieldShape := { offset := 0, padding := 0 } },
      { name := "opt_vmo", type := tOptVmo, fieldShape := { offset := 4, padding := 0 } },
      { name := "raw_h", type := tRawH, fieldShape := { offset := 8, padding := 0 } },
      { name := "opt_raw", type := tOptRawH, fieldShape := { offset := 12, padding := 0 } },
      { name := "client", type := tClientEnd, fieldShape := { offset := 16, padding := 0 } },
      { name := "server", type := tOptServerEnd, fieldShape := { offset := 20, padding := 0 } }
    ]
    resource := true, isAnonymous := false, shape := mkShape 24 4 6 0
  }
  -- Internal protocol request wrapper (must be excluded from user structs via `payloadWrapperNames`).
  let reqWrapperStruct : IrStruct := {
    name := "test.types/StoreOpenRequest"
    members := [{ name := "flags", type := tFlags, fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := mkShape 4 4 0 0
  }
  -- Internal synthetic empty-success response wrapper (must be excluded from user structs).
  let emptySuccessStruct : IrStruct := {
    name := "test.types/StoreOpenResponse", members := []
    resource := false, isAnonymous := true, isEmptySuccessStruct := true, shape := mkShape 1 1 0 0
  }

  let validOptionsTable : IrTable := {
    name := "test.types/Options"
    members := [{ ordinal := 1, name := "color", type := tColor }, { ordinal := 3, name := "label", type := tStr16 }]
    strict := false, resource := false, shape := mkShape 16 8 0 56
  }
  let openArgsTable : IrTable := {
    name := "test.types/OpenArgs"
    members := [{ ordinal := 1, name := "vmo", type := tOptVmo }, { ordinal := 2, name := "mode", type := tMode }]
    strict := false, resource := true, shape := mkShape 16 8 1 16
  }

  let strictPayloadUnion : IrUnion := {
    name := "test.types/Payload"
    members := [{ ordinal := 1, name := "code", type := tErrCode }, { ordinal := 2, name := "text", type := tStr16 }]
    strict := true, resource := false, isResult := false, shape := mkShape 16 8 0 32
  }
  let flexValueUnion : IrUnion := {
    name := "test.types/FlexValue"
    members := [
      { ordinal := 1, name := "count", type := tU32 },
      { ordinal := 2, name := "point", type := IrType.identifier "test.types/Point" false (mkShape 12 4 0 0) }
    ]
    strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 16
  }
  let resourceUnion : IrUnion := {
    name := "test.types/ResourceChoice"
    members := [{ ordinal := 1, name := "event", type := tEvent }, { ordinal := 2, name := "flags", type := tFlags }]
    strict := false, resource := true, isResult := false, shape := mkShape 16 8 1 0
  }
  -- Internal result union (must be excluded from user unions).
  let openResultUnion : IrUnion := {
    name := "test.types/StoreOpenResult"
    members := [
      { ordinal := 1, name := "response", type := IrType.identifier "test.types/StoreOpenResponse" false (mkShape 1 1 0 0) },
      { ordinal := 2, name := "err", type := tI32 }
    ]
    strict := true, resource := false, isResult := true, shape := mkShape 16 8 0 0
  }

  let storeProto : IrProtocol := {
    name := "test.types/Store", openness := "closed"
    methods := [
      { name := "Open", ordinal := 0x1122334455667788, strict := true,
        hasRequest := true, requestPayload := some (IrType.identifier "test.types/StoreOpenRequest" false (mkShape 4 4 0 0)),
        hasResponse := true, responsePayload := some (IrType.identifier "test.types/StoreOpenResult" false (mkShape 16 8 0 0)) },
      { name := "Ping", ordinal := 0x2233445566778899, strict := true,
        hasRequest := true, requestPayload := none, hasResponse := false, responsePayload := none },
      { name := "OnReady", ordinal := 0x33445566778899aa, strict := true,
        hasRequest := false, requestPayload := none, hasResponse := true, responsePayload := none }
    ]
  }

  { name := "test.types"
    consts := [
      { name := "test.types/MAX_ITEMS", subtype := "uint64", value := "128" },
      { name := "test.types/MIN_OFFSET", subtype := "int32", value := "-16" },
      { name := "test.types/ENABLE_CACHE", subtype := "bool", value := "true" },
      { name := "test.types/DEFAULT_RATIO", subtype := "float64", value := "2" },
      { name := "test.types/EPSILON", subtype := "float32", value := "0.25" }
    ]
    bits := [openFlagsBits]
    enums := [colorEnum, errorCodeEnum, modeEnum]
    structs := [emptyStruct, pointStruct, sampleStruct, messageStruct, transferStruct, reqWrapperStruct, emptySuccessStruct]
    tables := [validOptionsTable, openArgsTable]
    unions := [strictPayloadUnion, flexValueUnion, resourceUnion, openResultUnion]
    protocols := [storeProto] }

/-- Vector-element showcase fixture exercising `vector<Color>`, `vector<OpenFlags>`,
    `vector<Point>`, `vector<Point:optional>:optional`, `vector<handle:VMO>`, and
    `vector<handle:VMO:optional>:optional` (all layout-validated & schema-lowered). -/
private def vectorShowcaseLib : IrLibrary :=
  let shU8 := mkShape 1 1 0 0
  let shI32 := mkShape 4 4 0 0
  let shU32 := mkShape 4 4 0 0
  let shH := mkShape 4 4 1 0
  let shPoint := mkShape 8 4 0 0
  let shBoxPoint := mkShape 8 8 0 8
  let tI32 := IrType.primitive "int32" shI32
  let tColor := IrType.identifier "test.vecs/Color" false shU8
  let tFlags := IrType.identifier "test.vecs/OpenFlags" false shU32
  let tPoint := IrType.identifier "test.vecs/Point" false shPoint
  let tOptPoint := IrType.identifier "test.vecs/Point" true shBoxPoint
  let tVmo := IrType.handle "vmo" 3 0x80000000 false shH
  let tOptVmo := IrType.handle "vmo" 3 0x80000000 true shH
  let colorEnum : IrEnum := {
    name := "test.vecs/Color"
    subtype := "uint8"
    strict := true
    members := [{ name := "RED", value := "1" }, { name := "BLUE", value := "2" }]
  }
  let unusedEnum : IrEnum := {
    name := "test.vecs/UnusedKind"
    subtype := "uint8"
    strict := true
    members := [{ name := "A", value := "1" }]
  }
  let flagsBits : IrBits := {
    name := "test.vecs/OpenFlags"
    subtype := "uint32"
    strict := true
    mask := 3
    members := [{ name := "READ", value := "1" }, { name := "WRITE", value := "2" }]
  }
  let pointStruct : IrStruct := {
    name := "test.vecs/Point"
    members := [
      { name := "x", type := tI32, fieldShape := { offset := 0, padding := 0 } },
      { name := "y", type := tI32, fieldShape := { offset := 4, padding := 0 } }
    ]
    resource := false
    isAnonymous := false
    shape := shPoint
  }
  let bundleStruct : IrStruct := {
    name := "test.vecs/Bundle"
    members := [
      -- vector<Color>:4 => 4*1 = 4 => align8 = 8
      { name := "colors", type := IrType.vector tColor (some 4) false (mkShape 16 8 0 8),
        fieldShape := { offset := 0, padding := 0 } },
      -- vector<OpenFlags>:2 => 2*4 = 8
      { name := "flags_list", type := IrType.vector tFlags (some 2) false (mkShape 16 8 0 8),
        fieldShape := { offset := 16, padding := 0 } },
      -- vector<Point>:3 => 3*8 = 24
      { name := "points", type := IrType.vector tPoint (some 3) false (mkShape 16 8 0 24),
        fieldShape := { offset := 32, padding := 0 } },
      -- vector<box<Point>>:2 => 2*8 + 2*8 = 32
      { name := "opt_points", type := IrType.vector tOptPoint (some 2) true (mkShape 16 8 0 32),
        fieldShape := { offset := 48, padding := 0 } },
      -- vector<handle:VMO>:2 => 2*4 = 8, 2 handles
      { name := "vmos", type := IrType.vector tVmo (some 2) false (mkShape 16 8 2 8),
        fieldShape := { offset := 64, padding := 0 } },
      -- vector<handle:VMO:optional>:2 => 2*4 = 8, 2 handles
      { name := "opt_vmos", type := IrType.vector tOptVmo (some 2) true (mkShape 16 8 2 8),
        fieldShape := { offset := 80, padding := 0 } }
    ]
    resource := true
    isAnonymous := false
    shape := mkShape 96 8 4 (8 + 8 + 24 + 32 + 8 + 8)
  }
  { name := "test.vecs"
    protocols := []
    enums := [colorEnum, unusedEnum]
    bits := [flagsBits]
    structs := [pointStruct, bundleStruct]
    tables := []
    unions := [] }

/-- Collision-safety fixture: defines local structs named `Channel` and `Default`, a bits
    member named `EMPTY`, and a flexible union member named `unknown`. -/
private def collisionLib : IrLibrary :=
  let shU32 := mkShape 4 4 0 0
  let shH := mkShape 4 4 1 0
  let localChannelStruct : IrStruct := {
    name := "test.collision/Channel"
    members := [{ name := "id", type := .primitive "uint32" shU32, fieldShape := { offset := 0, padding := 0 } }]
    resource := false
    isAnonymous := false
    shape := shU32
  }
  let localDefaultStruct : IrStruct := {
    name := "test.collision/Default"
    members := [{ name := "v", type := .primitive "uint32" shU32, fieldShape := { offset := 0, padding := 0 } }]
    resource := false
    isAnonymous := false
    shape := shU32
  }
  let holderStruct : IrStruct := {
    name := "test.collision/Holder"
    members := [
      { name := "meta", type := .identifier "test.collision/Channel" false shU32,
        fieldShape := { offset := 0, padding := 0 } },
      { name := "zx_chan", type := .handle "channel" 4 0x80000000 false shH,
        fieldShape := { offset := 4, padding := 0 } }
    ]
    resource := true
    isAnonymous := false
    shape := mkShape 8 4 1 0
  }
  let tbl : IrTable := {
    name := "test.collision/Cfg"
    members := [{ ordinal := 1, name := "def", type := .identifier "test.collision/Default" false shU32 }]
    strict := false
    resource := false
    shape := mkShape 16 8 0 8
  }
  let emptyNamedBits : IrBits := {
    name := "test.collision/HasEmpty"
    subtype := "uint32"
    strict := true
    mask := 1
    members := [{ name := "EMPTY", value := "0" }, { name := "BIT0", value := "1" }]
  }
  let unknownNamedUnion : IrUnion := {
    name := "test.collision/HasUnknown"
    members := [{ ordinal := 1, name := "unknown", type := .primitive "uint32" shU32 }]
    strict := false
    resource := false
    isResult := false
    shape := mkShape 16 8 0 0
  }
  { name := "test.collision"
    protocols := []
    structs := [localChannelStruct, localDefaultStruct, holderStruct]
    tables := [tbl]
    unions := [unknownNamedUnion]
    enums := []
    bits := [emptyNamedBits] }

/-- Cyclic struct fixture: `Node` references `box<Node>`, and `Holder` references `Node`. -/
private def cyclicLib : IrLibrary :=
  let shU32 := mkShape 4 4 0 0
  let shBox := mkShape 8 8 0 u32MaxSat
  let shNode := mkShape 16 8 0 u32MaxSat true
  let nodeStruct : IrStruct := {
    name := "test.cyclic/Node"
    members := [
      { name := "val", type := .primitive "uint32" shU32, fieldShape := { offset := 0, padding := 4 } },
      { name := "next", type := .identifier "test.cyclic/Node" true shBox,
        fieldShape := { offset := 8, padding := 0 } }
    ]
    resource := false
    isAnonymous := false
    shape := shNode
  }
  let holderStruct : IrStruct := {
    name := "test.cyclic/Holder"
    members := [
      { name := "head", type := .identifier "test.cyclic/Node" true shBox,
        fieldShape := { offset := 0, padding := 0 } }
    ]
    resource := false
    isAnonymous := false
    shape := shBox
  }
  { name := "test.cyclic"
    protocols := []
    structs := [nodeStruct, holderStruct]
    tables := []
    unions := []
    enums := []
    bits := [] }

/-! ## 2. Pure-Kernel `by decide` Verification Theorems -/

theorem handle_classification_all_kinds :
    classifyHandleKind "channel" 0 = .channel ∧
    classifyHandleKind "vmo" 0 = .vmo ∧
    classifyHandleKind "event" 0 = .event ∧
    classifyHandleKind "eventpair" 0 = .eventpair ∧
    classifyHandleKind "port" 0 = .port ∧
    classifyHandleKind "stream" 0 = .stream ∧
    classifyHandleKind "iob" 0 = .iob ∧
    classifyHandleKind "handle" 0 = .generic ∧
    classifyHandleKind "" 4 = .channel ∧
    classifyHandleKind "" 3 = .vmo := by
  decide

theorem prim_subtype_mapping_complete :
    subtypeToRustTy? "bool" = some RustTy.bool ∧
    subtypeToRustTy? "int8" = some RustTy.i8 ∧
    subtypeToRustTy? "uint8" = some RustTy.u8 ∧
    subtypeToRustTy? "int16" = some RustTy.i16 ∧
    subtypeToRustTy? "uint16" = some RustTy.u16 ∧
    subtypeToRustTy? "int32" = some RustTy.i32 ∧
    subtypeToRustTy? "uint32" = some RustTy.u32 ∧
    subtypeToRustTy? "int64" = some RustTy.i64 ∧
    subtypeToRustTy? "uint64" = some RustTy.u64 ∧
    subtypeToRustTy? "float32" = some RustTy.f32 ∧
    subtypeToRustTy? "float64" = some RustTy.f64 ∧
    subtypeToRustTy? "unknown" = none :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

theorem vec_type_names_canonical :
    handleVecTypeName .channel false = "ChannelVec" ∧
    handleVecTypeName .channel true = "OptChannelVec" ∧
    handleVecTypeName .generic false = "HandleVec" ∧
    handleVecTypeName .generic true = "OptHandleVec" ∧
    compoundVecTypeName "Point" false = "PointVec" ∧
    compoundVecTypeName "Point" true = "OptPointVec" := by
  decide

theorem empty_library_emits_empty_items_and_uses :
    let emptyLib : IrLibrary :=
      { name := "empty.lib", protocols := [], structs := [], tables := [], unions := [],
        enums := [], bits := [] }
    let m := emitTypesModule emptyLib
    m.items = [] ∧ (deriveImportPlan m).uses = [] := by
  have hItems : (emitTypesItems
    { name := "empty.lib", protocols := [], structs := [], tables := [], unions := [],
      enums := [], bits := [] }) = [] := rfl
  refine ⟨hItems, ?_⟩
  simp only [deriveImportPlan, emitTypesModule, hItems]
  exact deriveImportPlan_empty

private def findStructAttrs (items : List RustItem) (name : String) : Option (List RustAttr) :=
  items.findSome? (fun it =>
    match it with
    | .struct_ s => if s.name == name then some s.attrs else none
    | _ => none)

private def findEnumAttrs (items : List RustItem) (name : String) : Option (List RustAttr) :=
  items.findSome? (fun it =>
    match it with
    | .enum_ e => if e.name == name then some e.attrs else none
    | _ => none)

/-! ## 3. IO Structure, Golden, Cross-Facet & Real-IR Tests -/

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def assertStrEq (label actual expected : String) : IO Unit := do
  if actual != expected then
    throw <| IO.userError
      s!"FAIL [{label}]\n--- actual ---\n{actual}\n--- expected ---\n{expected}\n--- end ---"

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def countOccurrences (haystack needle : String) : Nat :=
  (haystack.splitOn needle).length - 1

private def testComprehensiveEmission : IO Unit := do
  match validateLayoutHints comprehensiveLib with
  | .ok () => pure ()
  | .error e => throw <| IO.userError s!"comprehensiveLib validateLayoutHints failed: {e}"
  match lowerIrToSchema comprehensiveLib with
  | .ok _ => pure ()
  | .error e => throw <| IO.userError s!"comprehensiveLib lowerIrToSchema failed: {e}"

  let discCfg : TypesConfig := { discoverables := [("test.types/Store", "test.types.Store")] }
  let m := emitTypesModule comprehensiveLib discCfg
  let plan := deriveImportPlan m
  assertTrue "comprehensive.plan.vx_zx"
    (plan.uses.any (fun u =>
      u.modulePath == ["vx_zx"] &&
      u.items.map (·.name) ==
        ["Channel", "Event", "Handle", "HandleDisposition", "NullableHandle", "ObjectType", "Rights", "Status", "Vmo"]))
  assertTrue "comprehensive.plan.endpoints"
    (plan.uses.any (fun u =>
      u.modulePath == ["vx_fidl", "endpoints"] &&
      u.items.map (·.name) == ["ClientEnd", "DiscoverableProtocolMarker", "ProtocolMarker", "ServerEnd"]))
  assertTrue "comprehensive.plan.async_client"
    (plan.uses.any (fun u =>
      u.modulePath == ["vx_fidl_async_client"] &&
      u.items.map (·.name) == ["NoSyncProxy"]))
  assertTrue "comprehensive.plan.vec_views"
    (plan.uses.any (fun u =>
      u.modulePath == ["vx_fidl_codec", "vec_views"] &&
      u.items.map (·.name) == ["BoolVec", "OptStringVec", "ScalarVec", "StringVec"]))

  -- Value vs resource derive discipline + internal wrapper/result exclusion.
  assertTrue "comprehensive.derive.point"
    (findStructAttrs m.items "Point" == some [RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq"]])
  assertTrue "comprehensive.derive.sample"
    (findStructAttrs m.items "Sample" == some [RustAttr.derive ["Copy", "Clone"]])
  assertTrue "comprehensive.derive.options"
    (findStructAttrs m.items "Options" == some [RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq"]])
  assertTrue "comprehensive.derive.payload"
    (findEnumAttrs m.items "Payload" == some [RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq"]])
  assertTrue "comprehensive.derive.transfer_resource"
    (findStructAttrs m.items "Transfer" == some [])
  assertTrue "comprehensive.derive.open_args_resource"
    (findStructAttrs m.items "OpenArgs" == some [])
  assertTrue "comprehensive.derive.resource_union"
    (findEnumAttrs m.items "ResourceChoice" == some [])
  assertTrue "comprehensive.exclude_req_wrapper"
    (findStructAttrs m.items "StoreOpenRequest" == none)
  assertTrue "comprehensive.exclude_result_union"
    (findEnumAttrs m.items "StoreOpenResult" == none)

  -- `reprCForPod = true` attaches `#[curry::stable]` + `#[repr(C)]` ONLY to non-empty POD value structs.
  let podItems := emitTypesItems comprehensiveLib { reprCForPod := true }
  assertTrue "comprehensive.pod.point_repr_c"
    (findStructAttrs podItems "Point" ==
      some [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq"], RustAttr.repr ["C"]])
  assertTrue "comprehensive.pod.sample_repr_c"
    (findStructAttrs podItems "Sample" ==
      some [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone"], RustAttr.repr ["C"]])
  assertTrue "comprehensive.pod.message_no_repr_c"
    (findStructAttrs podItems "Message" == some [RustAttr.derive ["Copy", "Clone"]])
  assertTrue "comprehensive.pod.transfer_no_repr_c"
    (findStructAttrs podItems "Transfer" == some [])
  assertTrue "comprehensive.pod.empty_no_repr_c"
    (findStructAttrs podItems "Empty" == some [RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq"]])

  -- Bits and enums carry `#[curry::stable]` first plus `Hash` (and `Ord`/`PartialOrd` on enums).
  assertTrue "comprehensive.stable.bits"
    (findStructAttrs m.items "OpenFlags" ==
      some [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq", "Hash"], RustAttr.repr ["transparent"]])
  assertTrue "comprehensive.stable.strict_enum"
    (findEnumAttrs m.items "Color" ==
      some [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq", "Ord", "PartialOrd", "Hash"], RustAttr.repr ["u8"]])
  assertTrue "comprehensive.stable.flex_enum"
    (findStructAttrs m.items "Mode" ==
      some [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq", "Ord", "PartialOrd", "Hash"], RustAttr.repr ["transparent"]])

  let rendered ← match renderValidatedTypesModule comprehensiveLib discCfg with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"renderValidatedTypesModule failed: {e}"

  -- Determinism check.
  assertStrEq "comprehensive.deterministic" rendered (renderTypesModule comprehensiveLib discCfg)

  -- Module header (`#![no_std]` + `#![forbid(unsafe_code)]`) & auto-derived imports.
  assertTrue "comprehensive.no_std" (containsSubstr rendered "#![no_std]")
  assertTrue "comprehensive.forbid_unsafe" (containsSubstr rendered "#![forbid(unsafe_code)]")
  assertTrue "comprehensive.use_endpoints"
    (containsSubstr rendered
      "use vx_fidl::endpoints::{ClientEnd, DiscoverableProtocolMarker, ProtocolMarker, ServerEnd};")
  assertTrue "comprehensive.use_async_client"
    (containsSubstr rendered "use vx_fidl_async_client::NoSyncProxy;")
  assertTrue "comprehensive.use_vec_views"
    (containsSubstr rendered
      "use vx_fidl_codec::vec_views::{BoolVec, OptStringVec, ScalarVec, StringVec};")
  assertTrue "comprehensive.use_zx"
    (containsSubstr rendered "use vx_zx::{" &&
      containsSubstr rendered "HandleDisposition" &&
      containsSubstr rendered "ObjectType" &&
      containsSubstr rendered "Rights")
  assertTrue "comprehensive.no_skip_unknown_env_value"
    (!containsSubstr rendered "skip_unknown_env_value")
  assertTrue "comprehensive.take_handle_checked"
    (containsSubstr rendered "take_handle_checked(")
  assertTrue "comprehensive.write_handle_disposition"
    (containsSubstr rendered "write_handle_disposition(")

  -- Protocol ordinals, inline wire-size constants, marker struct, `impl ProtocolMarker`, and `impl DiscoverableProtocolMarker`.
  assertTrue "comprehensive.ord_open"
    (containsSubstr rendered "pub const STORE_OPEN_ORDINAL: u64 = 0x1122334455667788;")
  assertTrue "comprehensive.ord_ping"
    (containsSubstr rendered "pub const STORE_PING_ORDINAL: u64 = 0x2233445566778899;")
  assertTrue "comprehensive.ord_on_ready"
    (containsSubstr rendered "pub const STORE_ON_READY_ORDINAL: u64 = 0x33445566778899aa;")
  assertTrue "comprehensive.inline_open_req"
    (containsSubstr rendered "pub const STORE_OPEN_REQUEST_INLINE_BYTES: usize = 24;")
  assertTrue "comprehensive.inline_open_resp"
    (containsSubstr rendered "pub const STORE_OPEN_RESPONSE_INLINE_BYTES: usize = 32;")
  assertTrue "comprehensive.inline_ping_req"
    (containsSubstr rendered "pub const STORE_PING_REQUEST_INLINE_BYTES: usize = 16;")
  assertTrue "comprehensive.inline_on_ready_event"
    (containsSubstr rendered "pub const STORE_ON_READY_EVENT_INLINE_BYTES: usize = 16;")
  assertTrue "comprehensive.max_open_req"
    (containsSubstr rendered "pub const STORE_OPEN_REQUEST_MAX_BYTES: usize = 24;")
  assertTrue "comprehensive.max_open_resp"
    (containsSubstr rendered "pub const STORE_OPEN_RESPONSE_MAX_BYTES: usize = 32;")
  assertTrue "comprehensive.max_ping_req"
    (containsSubstr rendered "pub const STORE_PING_REQUEST_MAX_BYTES: usize = 16;")
  assertTrue "comprehensive.max_on_ready_event"
    (containsSubstr rendered "pub const STORE_ON_READY_EVENT_MAX_BYTES: usize = 16;")
  assertTrue "comprehensive.proto_name"
    (containsSubstr rendered "pub const STORE_PROTOCOL_NAME: &str = \"test.types.Store\";")
  assertTrue "comprehensive.proto_marker" (containsSubstr rendered "pub struct StoreMarker;")
  assertTrue "comprehensive.impl_proto_marker"
    (containsSubstr rendered "impl ProtocolMarker for StoreMarker {")
  assertTrue "comprehensive.sync_proxy_no_sync"
    (containsSubstr rendered "type SynchronousProxy = NoSyncProxy;")
  assertTrue "comprehensive.impl_disc_marker"
    (containsSubstr rendered "impl DiscoverableProtocolMarker for StoreMarker {")

  -- Check `.generatedSyncProxy` and `.omitImpl` marker modes as well.
  let genSync := renderTypesModule comprehensiveLib { markerProxyMode := .generatedSyncProxy }
  assertTrue "comprehensive.sync_proxy_generated"
    (containsSubstr genSync "type SynchronousProxy = StoreSynchronousProxy;")
  let omitMarker := renderTypesModule comprehensiveLib { markerProxyMode := .omitImpl }
  assertTrue "comprehensive.omit_proto_marker_impl"
    (!containsSubstr omitMarker "impl ProtocolMarker for StoreMarker")

  -- Library primitive constants.
  assertTrue "comprehensive.const_u64" (containsSubstr rendered "pub const MAX_ITEMS: u64 = 128;")
  assertTrue "comprehensive.const_neg_i32" (containsSubstr rendered "pub const MIN_OFFSET: i32 = -16;")
  assertTrue "comprehensive.const_bool" (containsSubstr rendered "pub const ENABLE_CACHE: bool = true;")
  assertTrue "comprehensive.const_f64_dot0" (containsSubstr rendered "pub const DEFAULT_RATIO: f64 = 2.0;")
  assertTrue "comprehensive.const_f32" (containsSubstr rendered "pub const EPSILON: f32 = 0.25;")

  -- Strict enum <= 3 variants uses `match`; > 3 variants uses jump-table-free `if` chain.
  assertTrue "comprehensive.strict_enum_repr_u8" (containsSubstr rendered "#[repr(u8)]\npub enum Color {")
  assertTrue "comprehensive.strict_enum_match" (containsSubstr rendered "match raw {")
  assertTrue "comprehensive.strict_enum_repr_i32" (containsSubstr rendered "#[repr(i32)]\npub enum ErrorCode {")
  assertTrue "comprehensive.strict_enum_neg_disc" (containsSubstr rendered "NotFound = -1,")
  assertTrue "comprehensive.strict_enum_if_chain"
    (containsSubstr rendered "if raw == -1 {\n            return Some(Self::NotFound);\n        }")

  -- Flexible enum (`#[repr(transparent)]`, `from_raw_allow_unknown`, `is_unknown`).
  assertTrue "comprehensive.flex_enum_struct"
    (containsSubstr rendered "#[repr(transparent)]\npub struct Mode(pub u16);")
  assertTrue "comprehensive.flex_enum_allow_unk"
    (containsSubstr rendered "pub const fn from_raw_allow_unknown(raw: u16) -> Self")
  assertTrue "comprehensive.flex_enum_is_unk"
    (containsSubstr rendered "pub const fn is_unknown(self) -> bool")

  -- Bits (`#[repr(transparent)]`, `EMPTY`, direct `7u32` mask literal, `core::ops::BitOr`).
  assertTrue "comprehensive.bits_struct"
    (containsSubstr rendered "#[repr(transparent)]\npub struct OpenFlags(pub u32);")
  assertTrue "comprehensive.bits_empty" (containsSubstr rendered "pub const EMPTY: Self = Self(0);")
  assertTrue "comprehensive.bits_direct_mask_lit" (containsSubstr rendered "Self(bits & 7u32)")
  assertTrue "comprehensive.bits_bitor" (containsSubstr rendered "impl core::ops::BitOr for OpenFlags")

  -- Structs: unit, value, borrowing + keyword-escaped fields, resource.
  assertTrue "comprehensive.empty_struct" (containsSubstr rendered "pub struct Empty;")
  assertTrue "comprehensive.msg_lifetime" (containsSubstr rendered "pub struct Message<'a> {")
  assertTrue "comprehensive.msg_kw_type" (containsSubstr rendered "pub r#type: u32,")
  assertTrue "comprehensive.msg_kw_self" (containsSubstr rendered "pub self_: u8,")
  assertTrue "comprehensive.msg_scalar_vec" (containsSubstr rendered "pub ids: ScalarVec<'a, u32>,")
  assertTrue "comprehensive.transfer_client_end" (containsSubstr rendered "pub client: ClientEnd<StoreMarker>,")
  assertTrue "comprehensive.transfer_opt_server_end"
    (containsSubstr rendered "pub server: Option<ServerEnd<StoreMarker>>,")
  assertTrue "comprehensive.transfer_opt_raw" (containsSubstr rendered "pub opt_raw: NullableHandle,")

  -- Tables: sorted Option fields, EMPTY, `core::default::Default`.
  assertTrue "comprehensive.table_options" (containsSubstr rendered "pub struct Options<'a> {")
  assertTrue "comprehensive.table_empty" (containsSubstr rendered "pub const EMPTY: Self = Self {")
  assertTrue "comprehensive.table_default"
    (containsSubstr rendered "impl<'a> core::default::Default for Options<'a>")

  -- Unions: strict (no Unknown) vs flexible (with Unknown).
  assertTrue "comprehensive.union_strict_payload" (containsSubstr rendered "pub enum Payload<'a> {")
  assertTrue "comprehensive.union_flex_unknown" (containsSubstr rendered "Unknown {\n        ordinal: u64,\n    },")

  -- Wire codecs (`encode_at` / `decode_at`) emitted on structs, tables, and unions in `wireView` mode.
  assertTrue "comprehensive.codec_encode_at" (containsSubstr rendered "pub(crate) fn encode_at(")
  assertTrue "comprehensive.codec_decode_at" (containsSubstr rendered "pub(crate) fn decode_at(")
  assertTrue "comprehensive.codec_decode_cursor" (containsSubstr rendered "DecodeCursor")
  assertTrue "comprehensive.codec_advance_ool_to" (containsSubstr rendered "advance_ool_to(__ct_ool)")
  assertTrue "comprehensive.codec_no_mem_replace" (!containsSubstr rendered "mem::replace")
  assertTrue "comprehensive.codec_no_unsafe" (!containsSubstr rendered "unsafe ")

private def testVectorElementPathsAndAutoWireScalar : IO Unit := do
  -- Validate layout hints and schema lowering on `vectorShowcaseLib`.
  let rendered ← match renderValidatedTypesModule vectorShowcaseLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"vectorShowcaseLib failed: {e}"

  -- `vector<Color>` and `vector<OpenFlags>` in `wireView` mode emit `ScalarVec<'a, T>` AND
  -- automatically emit `impl WireScalar for Color` and `impl WireScalar for OpenFlags`
  -- (while `UnusedKind`, which is NOT in any `ScalarVec`, does NOT get a dead `WireScalar` impl!).
  assertTrue "vecs.colors_scalar_vec" (containsSubstr rendered "pub colors: ScalarVec<'a, Color>,")
  assertTrue "vecs.flags_scalar_vec" (containsSubstr rendered "pub flags_list: ScalarVec<'a, OpenFlags>,")
  assertTrue "vecs.auto_wire_scalar_color" (containsSubstr rendered "impl WireScalar for Color {")
  assertTrue "vecs.auto_wire_scalar_flags" (containsSubstr rendered "impl WireScalar for OpenFlags {")
  assertTrue "vecs.no_unused_wire_scalar" (!containsSubstr rendered "impl WireScalar for UnusedKind {")
  assertTrue "vecs.auto_use_wire_scalar" (containsSubstr rendered "WireScalar")
  assertTrue "vecs.auto_use_enc" (containsSubstr rendered "use vx_fidl_codec::enc::{")

  -- `vector<Point>`, `vector<Point:optional>:optional`, `vector<handle:VMO>`, and
  -- `vector<handle:VMO:optional>:optional` emit both field types AND wrapper structs + accessors!
  assertTrue "vecs.points_vec" (containsSubstr rendered "pub points: PointVec<'a>,")
  assertTrue "vecs.opt_points_vec" (containsSubstr rendered "pub opt_points: Option<OptPointVec<'a>>,")
  assertTrue "vecs.vmos_vec" (containsSubstr rendered "pub vmos: VmoVec<'a>,")
  assertTrue "vecs.opt_vmos_vec" (containsSubstr rendered "pub opt_vmos: Option<OptVmoVec<'a>>,")
  assertTrue "vecs.struct_point_vec" (containsSubstr rendered "pub struct PointVec<'a> {")
  assertTrue "vecs.struct_opt_point_vec" (containsSubstr rendered "pub struct OptPointVec<'a> {")
  assertTrue "vecs.struct_vmo_vec" (containsSubstr rendered "pub struct VmoVec<'a> {")
  assertTrue "vecs.struct_opt_vmo_vec" (containsSubstr rendered "pub struct OptVmoVec<'a> {")
  assertTrue "vecs.point_vec_get" (containsSubstr rendered "pub fn get(&self, i: usize) -> Option<Point>")
  assertTrue "vecs.point_vec_iter" (containsSubstr rendered "impl<'a> core::iter::Iterator for PointVec<'a>")
  assertTrue "vecs.vmo_vec_iter" (containsSubstr rendered "impl<'a> core::iter::Iterator for VmoVec<'a>")

  -- Protocol request payload `vector<ResourceItem>` emits both `ResourceItemVec<'a>` AND
  -- `ResourceItem::skip_at` even when `ResourceItem` never appears in a non-wrapper struct vector!
  let resItem : IrStruct := {
    name := "test.pv/ResourceItem"
    members := [
      { name := "h", type := IrType.handle "handle" 0 0 false (mkShape 4 4 1 0), fieldShape := { offset := 0, padding := 0 } },
      { name := "id", type := IrType.primitive "uint32" (mkShape 4 4 0 0), fieldShape := { offset := 4, padding := 0 } }
    ]
    resource := true, isAnonymous := false, shape := mkShape 8 4 1 0
  }
  let addItemsReq : IrStruct := {
    name := "test.pv/SvcAddItemsRequest"
    members := [
      { name := "items", type := IrType.vector (IrType.identifier resItem.name false resItem.shape) (some 16) false (mkShape 16 8 16 128),
        fieldShape := { offset := 0, padding := 0 } }
    ]
    resource := true, isAnonymous := true, shape := mkShape 16 8 16 128
  }
  let protoVecLib : IrLibrary := {
    name := "test.pv"
    protocols := [{
      name := "test.pv/Svc", openness := "closed"
      methods := [{
        name := "AddItems", ordinal := 0x1234, strict := true,
        hasRequest := true, requestPayload := some (IrType.identifier addItemsReq.name false addItemsReq.shape),
        hasResponse := false, responsePayload := none
      }]
    }]
    structs := [resItem, addItemsReq], tables := [], unions := [], enums := [], bits := []
  }
  let pvRendered ← match renderValidatedTypesModule protoVecLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"protoVecLib failed: {e}"
  assertTrue "proto_vec.emits_vec_struct" (containsSubstr pvRendered "pub struct ResourceItemVec<'a> {")
  assertTrue "proto_vec.emits_skip_at" (containsSubstr pvRendered "pub(crate) fn skip_at(")
  assertTrue "proto_vec.emits_decode_at" (containsSubstr pvRendered "pub(crate) fn decode_at(")

private def testWireScalarAndSliceOwned : IO Unit := do
  -- Explicit `emitWireScalarImpls = true` emits `WireScalar` for every enum and bits.
  let wsRendered := renderTypesModule comprehensiveLib { emitWireScalarImpls := true }
  assertTrue "wire_scalar.use_view" (containsSubstr wsRendered "use vx_fidl_codec::view::{")
  assertTrue "wire_scalar.use_enc" (containsSubstr wsRendered "use vx_fidl_codec::enc::{")
  assertTrue "wire_scalar.impl_color" (containsSubstr wsRendered "impl WireScalar for Color {")
  assertTrue "wire_scalar.impl_errcode" (containsSubstr wsRendered "impl WireScalar for ErrorCode {")
  assertTrue "wire_scalar.impl_mode" (containsSubstr wsRendered "impl WireScalar for Mode {")
  assertTrue "wire_scalar.impl_flags" (containsSubstr wsRendered "impl WireScalar for OpenFlags {")

  -- `sliceOwned` layout mode uses Rust slices (`&'a [u32]`, `&'a [bool]`, `&'a [&'a str]`)
  -- and emits zero `vx_fidl_codec::vec_views` imports and zero wire `encode_at`/`decode_at`
  -- (keeping `Persist` composition 100% conflict-free).
  let sliceRendered := renderTypesModule comprehensiveLib { layoutMode := .sliceOwned }
  assertTrue "slice_owned.u32_slice" (containsSubstr sliceRendered "pub ids: &'a [u32],")
  assertTrue "slice_owned.bool_slice" (containsSubstr sliceRendered "pub bits: &'a [bool],")
  assertTrue "slice_owned.str_slice" (containsSubstr sliceRendered "pub labels: &'a [&'a str],")
  assertTrue "slice_owned.opt_str_slice"
    (containsSubstr sliceRendered "pub opt_labels: Option<&'a [Option<&'a str>]>,")
  assertTrue "slice_owned.no_vec_views_use" (!containsSubstr sliceRendered "vx_fidl_codec::vec_views")
  assertTrue "slice_owned.no_encode_at" (!containsSubstr sliceRendered "fn encode_at(")
  assertTrue "slice_owned.no_decode_at" (!containsSubstr sliceRendered "fn decode_at(")

  -- Regression test: in `sliceOwned` mode, `Types` suppresses `<Compound>Vec` and `<Handle>Vec`
  -- wrapper definitions, so vectors of structs, tables, unions, handles, endpoints, and protocols
  -- must classify to `&'a [T]` slices rather than dangling `*Vec<'a>` references.
  let showcaseSlice := renderTypesModule vectorShowcaseLib { layoutMode := .sliceOwned }
  assertTrue "slice_owned.enum_slice" (containsSubstr showcaseSlice "pub colors: &'a [Color],")
  assertTrue "slice_owned.bits_slice" (containsSubstr showcaseSlice "pub flags_list: &'a [OpenFlags],")
  assertTrue "slice_owned.struct_slice" (containsSubstr showcaseSlice "pub points: &'a [Point],")
  assertTrue "slice_owned.opt_struct_slice"
    (containsSubstr showcaseSlice "pub opt_points: Option<&'a [Option<Point>]>,")
  assertTrue "slice_owned.handle_slice" (containsSubstr showcaseSlice "pub vmos: &'a [Vmo],")
  assertTrue "slice_owned.opt_handle_slice"
    (containsSubstr showcaseSlice "pub opt_vmos: Option<&'a [Option<Vmo>]>,")
  assertTrue "slice_owned.no_point_vec" (!containsSubstr showcaseSlice "PointVec")
  assertTrue "slice_owned.no_vmo_vec" (!containsSubstr showcaseSlice "VmoVec")

  let shU32 := mkShape 4 4 0 0
  let shF32 := mkShape 4 4 0 0
  let shStr := mkShape 16 8 0 16
  let shTbl := mkShape 16 8 0 32
  let shUnion := mkShape 16 8 0 16
  let shEnd := mkShape 4 4 1 0
  let shVec := mkShape 16 8 0 64
  let shHVec := mkShape 16 8 4 16
  let tblItem : IrTable := {
    name := "test.so/ItemCfg"
    members := [{ ordinal := 1, name := "tag", type := IrType.string (some 16) false shStr }]
    strict := false, resource := false, shape := shTbl
  }
  let unionItem : IrUnion := {
    name := "test.so/Param"
    members := [
      { ordinal := 1, name := "label", type := IrType.string (some 16) false shStr },
      { ordinal := 2, name := "weight", type := IrType.primitive "float32" shF32 }
    ]
    strict := true, resource := false, isResult := false, shape := shUnion
  }
  let svcProto : IrProtocol := { name := "test.so/Svc", openness := "closed", methods := [] }
  let holderVal : IrStruct := {
    name := "test.so/ValueHolder"
    members := [
      { name := "cfgs", type := IrType.vector (IrType.identifier tblItem.name false shTbl) (some 4) false shVec,
        fieldShape := { offset := 0, padding := 0 } },
      { name := "params", type := IrType.vector (IrType.identifier unionItem.name true shUnion) (some 4) true shVec,
        fieldShape := { offset := 16, padding := 0 } },
      { name := "tag_id", type := IrType.primitive "uint32" shU32,
        fieldShape := { offset := 32, padding := 4 } }
    ]
    resource := false, isAnonymous := false, shape := mkShape 40 8 0 128
  }
  let holderRes : IrStruct := {
    name := "test.so/EndpointHolder"
    members := [
      { name := "clients", type := IrType.vector (IrType.endpoint "client" svcProto.name false shEnd) (some 4) false shHVec,
        fieldShape := { offset := 0, padding := 0 } },
      { name := "servers", type := IrType.vector (IrType.endpoint "server" svcProto.name true shEnd) (some 4) true shHVec,
        fieldShape := { offset := 16, padding := 0 } },
      { name := "protos", type := IrType.vector (IrType.identifier svcProto.name false shEnd) (some 4) false shHVec,
        fieldShape := { offset := 32, padding := 0 } }
    ]
    resource := true, isAnonymous := false, shape := mkShape 48 8 12 48
  }
  let compoundSliceLib : IrLibrary := {
    name := "test.so"
    protocols := [svcProto]
    structs := [holderVal, holderRes]
    tables := [tblItem]
    unions := [unionItem]
    enums := [], bits := []
  }
  let compoundSlice := renderTypesModule compoundSliceLib { layoutMode := .sliceOwned }
  assertTrue "slice_owned.table_slice" (containsSubstr compoundSlice "pub cfgs: &'a [ItemCfg<'a>],")
  assertTrue "slice_owned.opt_union_slice"
    (containsSubstr compoundSlice "pub params: Option<&'a [Option<Param<'a>>]>,")
  assertTrue "slice_owned.float_union_no_eq"
    (findStructAttrs (emitTypesItems compoundSliceLib { layoutMode := .sliceOwned }) "ValueHolder" ==
      some [RustAttr.derive ["Copy", "Clone"]])
  assertTrue "slice_owned.client_end_slice"
    (containsSubstr compoundSlice "pub clients: &'a [ClientEnd<SvcMarker>],")
  assertTrue "slice_owned.opt_server_end_slice"
    (containsSubstr compoundSlice "pub servers: Option<&'a [Option<ServerEnd<SvcMarker>>]>,")
  assertTrue "slice_owned.proto_slice"
    (containsSubstr compoundSlice "pub protos: &'a [ClientEnd<SvcMarker>],")
  assertTrue "slice_owned.no_item_cfg_vec" (!containsSubstr compoundSlice "ItemCfgVec")
  assertTrue "slice_owned.no_param_vec" (!containsSubstr compoundSlice "ParamVec")
  assertTrue "slice_owned.no_client_end_vec" (!containsSubstr compoundSlice "ClientEndSvcMarkerVec")
  assertTrue "slice_owned.no_server_end_vec" (!containsSubstr compoundSlice "OptServerEndSvcMarkerVec")

  -- Fuel-exhaustion guard: when `classifyFieldTypeWith` runs out of fuel on the element type
  -- of a `sliceOwned` compound vector, it falls back to `EncodedView<'a>` directly rather than
  -- wrapping it as `&'a [EncodedView<'a>]`.
  let fuelFallBack :=
    classifyFieldTypeWith compoundSliceLib [] [] [] { layoutMode := .sliceOwned } 1
      (IrType.vector (IrType.identifier tblItem.name false shTbl) (some 4) false shVec)
  assertTrue "slice_owned.fuel_exhaust_encoded_view"
    (fuelFallBack.rustTy == RustTy.named (RustPath.ext ["vx_fidl_codec", "view"] "EncodedView") [.lifetime "a"])

  -- Deep non-borrowing array nesting (`array<array<array<Leaf, 2>, 2>, 2>`) must stay
  -- lifetime-free in `computeDeclSummaries` (matching `typeFuel` used by declaration emission).
  let leafStruct : IrStruct := {
    name := "test.deep/Leaf"
    members := [{ name := "x", type := IrType.primitive "uint32" shU32, fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := shU32
  }
  let deepArrTy :=
    IrType.array (IrType.array (IrType.array (IrType.identifier leafStruct.name false shU32) 2 (mkShape 8 4 0 0)) 2 (mkShape 16 4 0 0)) 2 (mkShape 32 4 0 0)
  let deepHolder : IrStruct := {
    name := "test.deep/DeepHolder"
    members := [{ name := "grid", type := deepArrTy, fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := mkShape 32 4 0 0
  }
  let deepWrapper : IrStruct := {
    name := "test.deep/DeepWrapper"
    members := [{ name := "inner", type := IrType.identifier deepHolder.name false (mkShape 32 4 0 0), fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := mkShape 32 4 0 0
  }
  let deepLib : IrLibrary := {
    name := "test.deep", protocols := [], structs := [leafStruct, deepHolder, deepWrapper],
    tables := [], unions := [], enums := [], bits := []
  }
  let deepRendered := renderTypesModule deepLib { layoutMode := .sliceOwned }
  assertTrue "slice_owned.deep_array_no_lifetime"
    (containsSubstr deepRendered "pub struct DeepHolder {" &&
      containsSubstr deepRendered "pub inner: DeepHolder,")

private def testCollisionSafetyAndValidation : IO Unit := do
  let m := emitTypesModule collisionLib
  let plan := deriveImportPlan m
  assertTrue "collision.plan_no_channel"
    (!plan.uses.any (fun u => u.modulePath == ["vx_zx"] && u.items.any (fun i => i.name == "Channel")))
  assertTrue "collision.plan_not_imported" (!plan.isImported (RustPath.ext ["vx_zx"] "Channel"))
  let rendered ← match renderValidatedTypesModule collisionLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"collisionLib validation failed: {e}"
  assertTrue "collision.no_use_channel" (!containsSubstr rendered "use vx_zx::Channel;")
  assertTrue "collision.local_meta_unqual" (containsSubstr rendered "pub meta: Channel,")
  assertTrue "collision.ext_zx_qual" (containsSubstr rendered "pub zx_chan: vx_zx::Channel,")
  -- Local `struct Default` cannot shadow `core::default::Default` on table impl.
  assertTrue "collision.core_default"
    (containsSubstr rendered "impl core::default::Default for Cfg")
  -- Bits member named `EMPTY` is not duplicated (table `Cfg` has its own `EMPTY = Self { ... }`).
  assertTrue "collision.single_empty_const"
    (countOccurrences rendered "pub const EMPTY: Self = Self(0);" == 1)
  -- Flexible union with user member `unknown` uses `UnknownOrdinal` for synthetic variant.
  assertTrue "collision.union_unknown_ordinal"
    (containsSubstr rendered "UnknownOrdinal {\n        ordinal: u64,\n    },")

  -- Fail-closed check on malformed integer literal.
  let badLib : IrLibrary := {
    name := "test.bad"
    protocols := [], structs := [], tables := [], unions := [], bits := []
    enums := [{ name := "test.bad/E", subtype := "uint32", strict := false,
                members := [{ name := "BAD", value := "not_an_int" }] }]
  }
  assertTrue "validation.rejects_bad_int_lit" (!(validateIntLiterals badLib).isOk)

private def testCyclicAndFiltering : IO Unit := do
  let cyclicMod := emitTypesModule cyclicLib
  assertTrue "cyclic.node_excluded" (findStructAttrs cyclicMod.items "Node" == none)
  assertTrue "cyclic.holder_present" (findStructAttrs cyclicMod.items "Holder" == some [RustAttr.derive ["Copy", "Clone"]])
  let cyclicRendered := renderTypesModule cyclicLib
  assertTrue "cyclic.use_encoded_view"
    (containsSubstr cyclicRendered "EncodedView")
  assertTrue "cyclic.holder_field_view"
    (containsSubstr cyclicRendered "pub head: EncodedView<'a>,")

  let filteredItems := emitTypesItems comprehensiveLib { filterReachable := true }
  assertTrue "filter_reachable.omits_point" (findStructAttrs filteredItems "Point" == none)
  assertTrue "filter_reachable.omits_empty_success" (findStructAttrs filteredItems "StoreOpenResponse" == none)
  assertTrue "filter_reachable.keeps_flags_bits"
    (filteredItems.any (fun it => match it with | .struct_ s => s.name == "OpenFlags" | _ => false))

private def testChunkedTableAndUnionDecode : IO Unit := do
  let shU32 := mkShape 4 4 0 0
  let shU64 := mkShape 8 8 0 0
  let shStr := mkShape 16 8 0 16
  let shTbl := mkShape 16 8 0 48
  let shStrVec := mkShape 16 8 0 128
  let tU32 := IrType.primitive "uint32" shU32
  let tU64 := IrType.primitive "uint64" shU64
  let tStr := IrType.string (some 16) false shStr
  let tStrVec := IrType.vector tStr (some 4) false shStrVec
  let innerTbl : IrTable := {
    name := "test.chunk/InnerCfg"
    members := [
      { ordinal := 1, name := "id", type := tU32 },
      { ordinal := 2, name := "tag", type := tStr }
    ]
    strict := false, resource := false, shape := shTbl
  }
  let denseTbl : IrTable := {
    name := "test.chunk/DenseSettings"
    members := [
      { ordinal := 1, name := "f1", type := tU32 },
      { ordinal := 2, name := "f2", type := tU64 },
      { ordinal := 3, name := "f3", type := tStr },
      { ordinal := 4, name := "inner", type := IrType.identifier "test.chunk/InnerCfg" false shTbl },
      { ordinal := 5, name := "f5", type := tU32 },
      { ordinal := 6, name := "f6", type := tU64 },
      { ordinal := 7, name := "labels", type := tStrVec },
      { ordinal := 8, name := "f8", type := tU32 },
      { ordinal := 9, name := "f9", type := tU64 },
      { ordinal := 10, name := "f10", type := tStr }
    ]
    strict := false, resource := false, shape := mkShape 16 8 0 376
  }
  let wideUnion : IrUnion := {
    name := "test.chunk/WideChoice"
    members := [
      { ordinal := 1, name := "a", type := tU32 },
      { ordinal := 2, name := "b", type := tU64 },
      { ordinal := 3, name := "c", type := tStr },
      { ordinal := 4, name := "d", type := tU32 },
      { ordinal := 5, name := "e", type := tU64 }
    ]
    strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 32
  }
  let chunkLib : IrLibrary := {
    name := "test.chunk"
    protocols := [], structs := [], enums := [], bits := []
    tables := [innerTbl, denseTbl]
    unions := [wideUnion]
  }
  let rendered ← match renderValidatedTypesModule chunkLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"chunkLib failed: {e}"
  -- Dense 10-field table (with every OOL/heavy field isolated) emits 10 chunked decode helpers
  -- (`decode_chunk_0..decode_chunk_9`), `decode_arm_{ool,hdr,entry}`, `decode_into`, `decode_at`,
  -- and in-place `InnerCfg::decode_into`, while 2-field `InnerCfg` remains unchunked.
  assertTrue "chunk.table_decode_into" (containsSubstr rendered "pub(crate) fn decode_into(")
  assertTrue "chunk.table_nested_decode_into" (containsSubstr rendered "InnerCfg::decode_into(")
  assertTrue "chunk.table_vec_bytes_present" (containsSubstr rendered "vec_bytes_present(")
  assertTrue "chunk.table_arm_ool" (containsSubstr rendered "fn decode_arm_ool(")
  assertTrue "chunk.table_arm_hdr" (containsSubstr rendered "fn decode_arm_hdr(")
  assertTrue "chunk.table_arm_entry" (containsSubstr rendered "fn decode_arm_entry(")
  assertTrue "chunk.table_chunk_0" (containsSubstr rendered "fn decode_chunk_0(")
  assertTrue "chunk.table_chunk_9" (containsSubstr rendered "fn decode_chunk_9(")
  assertTrue "chunk.table_no_chunk_10" (!containsSubstr rendered "fn decode_chunk_10(")
  assertTrue "chunk.decode_at_never_inlined"
    (!containsSubstr rendered "#[inline(always)]\n    pub(crate) fn decode_at(")
  assertTrue "chunk.no_unsafe" (!containsSubstr rendered "unsafe ")
  -- Every generated `decode_chunk_*` helper must have at most 2 ordinal dispatch checks (`<= 2` arms
  -- keeps each chunk small for `curry lift` and prevents LLVM AArch64 indirect `br` jump tables).
  let parts := rendered.splitOn "fn decode_chunk_"
  assertTrue "chunk.total_chunks_table_plus_union" (parts.length == 1 + 10 + 5)
  for part in parts.drop 1 do
    let body := (part.splitOn "\n    #[allow(").headD part
    assertTrue "chunk.at_most_2_arms" (countOccurrences body "if __ct_ord ==" ≤ 2)

  -- 3-field table (`EchoConfig` shape: 1 OOL string + 2 inline scalars -> 2 chunks) and
  -- 3-arm union (`EchoPayload` shape: 2 OOL + 1 inline -> 3 chunks) both chunk cleanly,
  -- while 2-member tables/unions stay unchunked.
  let shBool := mkShape 1 1 0 0
  let tBool := IrType.primitive "bool" shBool
  let triTbl : IrTable := {
    name := "test.tri/EchoCfg"
    members := [
      { ordinal := 1, name := "prefix", type := tStr },
      { ordinal := 2, name := "repeat", type := tU32 },
      { ordinal := 3, name := "uppercase", type := tBool }
    ]
    strict := false, resource := false, shape := mkShape 16 8 0 56
  }
  let triUnion : IrUnion := {
    name := "test.tri/EchoPay"
    members := [
      { ordinal := 1, name := "text", type := tStr },
      { ordinal := 2, name := "number", type := tU64 },
      { ordinal := 3, name := "flag", type := tBool }
    ]
    strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 32
  }
  let biUnion : IrUnion := {
    name := "test.tri/PairChoice"
    members := [
      { ordinal := 1, name := "a", type := tU32 },
      { ordinal := 2, name := "b", type := tU64 }
    ]
    strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 8
  }
  let triLib : IrLibrary := {
    name := "test.tri"
    protocols := [], structs := [], enums := [], bits := []
    tables := [innerTbl, triTbl]
    unions := [biUnion, triUnion]
  }
  let triRendered ← match renderValidatedTypesModule triLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"triLib failed: {e}"
  let triParts := triRendered.splitOn "fn decode_chunk_"
  -- 2 chunks for `EchoCfg` (`[prefix]`, `[repeat, uppercase]`) + 3 chunks for `EchoPay` (`[text]`, `[number]`, `[flag]`);
  -- 0 chunks for 2-field `InnerCfg` and 2-arm `PairChoice`.
  assertTrue "tri.total_chunks" (triParts.length == 1 + 2 + 3)
  assertTrue "tri.has_arm_ool" (countOccurrences triRendered "fn decode_arm_ool(" == 2)
  assertTrue "tri.has_arm_hdr" (countOccurrences triRendered "fn decode_arm_hdr(" == 1)
  assertTrue "tri.has_arm_entry" (countOccurrences triRendered "fn decode_arm_entry(" == 1)
  for part in triParts.drop 1 do
    let body := (part.splitOn "\n    #[allow(").headD part
    assertTrue "tri.at_most_2_arms" (countOccurrences body "if __ct_ord ==" ≤ 2)

/-- 2-field table with 2 heavy/OOL fields (`fuchsia.io/Options` shape: 8B `uint64` bits + 16B nested
    table) chunks cleanly into `decode_arm_{ool,hdr,entry}` + `decode_chunk_{0,1}` + `decode_into`,
    while `InnerCfg` (1 inline + 1 OOL) remains unchunked. -/
private def testTwoHeavyFieldTableChunking : IO Unit := do
  let shU32 := mkShape 4 4 0 0
  let shU64 := mkShape 8 8 0 0
  let shStr := mkShape 16 8 0 16
  let shTbl := mkShape 16 8 0 48
  let tU32 := IrType.primitive "uint32" shU32
  let tStr := IrType.string (some 16) false shStr
  let attrQueryBits : IrBits := {
    name := "test.twoheavy/AttrQuery"
    subtype := "uint64"
    strict := false
    mask := 3
    members := [
      { name := "CREATION_TIME", value := "1" },
      { name := "MODIFICATION_TIME", value := "2" }
    ]
  }
  let innerCfg2 : IrTable := {
    name := "test.twoheavy/InnerCfg"
    members := [
      { ordinal := 1, name := "id", type := tU32 },
      { ordinal := 2, name := "tag", type := tStr }
    ]
    strict := false, resource := false, shape := shTbl
  }
  let twoHeavyOpts : IrTable := {
    name := "test.twoheavy/Options"
    members := [
      { ordinal := 1, name := "attributes",
        type := IrType.identifier "test.twoheavy/AttrQuery" false shU64 },
      { ordinal := 2, name := "create_attributes",
        type := IrType.identifier "test.twoheavy/InnerCfg" false shTbl }
    ]
    strict := false, resource := false, shape := mkShape 16 8 0 88
  }
  let twoHeavyLib : IrLibrary := {
    name := "test.twoheavy"
    protocols := [], structs := [], enums := [], unions := []
    bits := [attrQueryBits]
    tables := [innerCfg2, twoHeavyOpts]
  }
  let twoHeavyRendered ← match renderValidatedTypesModule twoHeavyLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"twoHeavyLib failed: {e}"
  let twoHeavyParts := twoHeavyRendered.splitOn "fn decode_chunk_"
  -- Exactly 2 chunks from `Options` (`[attributes]`, `[create_attributes]`); 0 chunks from `InnerCfg`.
  assertTrue "twoheavy.total_chunks" (twoHeavyParts.length == 1 + 2)
  assertTrue "twoheavy.has_arm_ool" (countOccurrences twoHeavyRendered "fn decode_arm_ool(" == 1)
  assertTrue "twoheavy.has_arm_hdr" (countOccurrences twoHeavyRendered "fn decode_arm_hdr(" == 1)
  assertTrue "twoheavy.has_arm_entry" (countOccurrences twoHeavyRendered "fn decode_arm_entry(" == 1)
  assertTrue "twoheavy.has_chunk_0" (countOccurrences twoHeavyRendered "fn decode_chunk_0(" == 1)
  assertTrue "twoheavy.has_chunk_1" (countOccurrences twoHeavyRendered "fn decode_chunk_1(" == 1)
  assertTrue "twoheavy.no_chunk_2" (!containsSubstr twoHeavyRendered "fn decode_chunk_2(")
  assertTrue "twoheavy.two_decode_into" (countOccurrences twoHeavyRendered "pub(crate) fn decode_into(" == 2)
  assertTrue "twoheavy.nested_decode_into" (containsSubstr twoHeavyRendered "InnerCfg::decode_into(")
  -- Verify `InnerCfg`'s impl block stays unchunked while `Options`'s impl block owns all helpers.
  let innerImpl := ((twoHeavyRendered.splitOn "impl<'a> InnerCfg<'a> {").drop 1).headD ""
  let innerBlock := (innerImpl.splitOn "\n/// FIDL table `").headD innerImpl
  assertTrue "twoheavy.inner_unchunked_no_chunk" (!containsSubstr innerBlock "fn decode_chunk_")
  assertTrue "twoheavy.inner_unchunked_no_arm" (!containsSubstr innerBlock "fn decode_arm_")
  let optsImpl := ((twoHeavyRendered.splitOn "impl<'a> Options<'a> {").drop 1).headD ""
  assertTrue "twoheavy.opts_arm_ool" (containsSubstr optsImpl "fn decode_arm_ool(")
  assertTrue "twoheavy.opts_chunk_0" (containsSubstr optsImpl "fn decode_chunk_0(")
  assertTrue "twoheavy.opts_chunk_1" (containsSubstr optsImpl "fn decode_chunk_1(")
  assertTrue "twoheavy.opts_arm_hdr" (containsSubstr optsImpl "fn decode_arm_hdr(")
  assertTrue "twoheavy.opts_arm_entry" (containsSubstr optsImpl "fn decode_arm_entry(")
  assertTrue "twoheavy.opts_decode_into" (containsSubstr optsImpl "pub(crate) fn decode_into(")
  for part in twoHeavyParts.drop 1 do
    let body := (part.splitOn "\n    #[allow(").headD part
    assertTrue "twoheavy.single_arm_per_chunk" (countOccurrences body "if __ct_ord ==" == 1)

/-! ## 4. Wave-3 Regression Tests (`<Handle>Vec` on Payloads, Constants, `payloadWrapperNames`, Deep Cycles) -/

private def testWave3Regressions : IO Unit := do
  let shU32 := mkShape 4 4 0 0
  let shH := mkShape 4 4 1 0
  let tU32 := IrType.primitive "uint32" shU32
  let tI32 := IrType.primitive "int32" shU32
  let tVmo := IrType.handle "vmo" 3 0x80000000 false shH
  let tOptEvt := IrType.handle "event" 5 0x80000000 true shH
  let tClientSvc := IrType.endpoint "client" "test.hvec/Svc" false shH

  -- 1. `<Handle>Vec` / `Opt<Handle>Vec` wrappers emitted when handle/endpoint vectors appear
  --    ONLY on protocol request and result-`Ok` response payloads (`Classify.lean:hSpecs`).
  let sendHReq : IrStruct := {
    name := "test.hvec/SvcSendHandlesRequest"
    members := [
      { name := "vmos", type := IrType.vector tVmo (some 4) false (mkShape 16 8 4 16),
        fieldShape := { offset := 0, padding := 0 } },
      { name := "clients", type := IrType.vector tClientSvc (some 2) false (mkShape 16 8 2 8),
        fieldShape := { offset := 16, padding := 0 } }
    ]
    resource := true, isAnonymous := true, shape := mkShape 32 8 6 24
  }
  let sendHOk : IrStruct := {
    name := "test.hvec/SvcSendHandlesResponse"
    members := [
      { name := "events", type := IrType.vector tOptEvt (some 4) true (mkShape 16 8 4 16),
        fieldShape := { offset := 0, padding := 0 } }
    ]
    resource := true, isAnonymous := true, shape := mkShape 16 8 4 16
  }
  let sendHRes : IrUnion := {
    name := "test.hvec/SvcSendHandlesResult"
    members := [
      { ordinal := 1, name := "response", type := IrType.identifier sendHOk.name false sendHOk.shape },
      { ordinal := 2, name := "err", type := tI32 }
    ]
    strict := true, resource := true, isResult := true, shape := mkShape 16 8 4 32
  }
  let protoHandleVecLib : IrLibrary := {
    name := "test.hvec"
    protocols := [{
      name := "test.hvec/Svc", openness := "closed", discoverableName := some "test.hvec.Svc"
      methods := [{
        name := "SendHandles", ordinal := 0x4321, strict := true,
        hasRequest := true, requestPayload := some (IrType.identifier sendHReq.name false sendHReq.shape),
        hasResponse := true, responsePayload := some (IrType.identifier sendHRes.name false sendHRes.shape)
      }]
    }]
    structs := [sendHReq, sendHOk], tables := [], unions := [sendHRes], enums := [], bits := []
  }
  let hvRs ← match renderValidatedTypesModule protoHandleVecLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"protoHandleVecLib failed: {e}"
  assertTrue "hvec.proto_req_vmo_vec" (containsSubstr hvRs "pub struct VmoVec<'a> {")
  assertTrue "hvec.proto_req_client_end_vec" (containsSubstr hvRs "pub struct ClientEndSvcMarkerVec<'a> {")
  assertTrue "hvec.proto_resp_opt_event_vec" (containsSubstr hvRs "pub struct OptEventVec<'a> {")
  assertTrue "hvec.proto_discoverable_from_ir"
    (containsSubstr hvRs "impl DiscoverableProtocolMarker for SvcMarker {")
  -- `HandleVec::decode_env_at` validates exact envelope OOL length, per-slot handle presence tags,
  -- and exact envelope handle count (`__ct_hs.len() != __ct_nh`).
  let decEnvParts := hvRs.splitOn "pub(crate) fn decode_env_at("
  assertTrue "hvec.decode_env_at_count" (decEnvParts.length == 1 + 3)
  for envPart in decEnvParts.drop 1 do
    let envFnBody := (envPart.splitOn "pub(crate) fn encode_at(").headD envPart
    assertTrue "hvec.decode_env_at_verify_ool_exact"
      (containsSubstr envFnBody "cur.verify_env_ool_exact(off, env_off)")
    assertTrue "hvec.decode_env_at_no_blind_advance"
      (!containsSubstr envFnBody "advance_env_ool")
    assertTrue "hvec.decode_env_at_tag_check"
      (containsSubstr envFnBody "FIDL_HANDLE_PRESENT")
    assertTrue "hvec.decode_env_at_handle_len_check"
      (containsSubstr envFnBody "__ct_hs.len() != __ct_nh")
  let optEventEnvPart := (decEnvParts.drop 3).headD ""
  let optEventEnvBody := (optEventEnvPart.splitOn "pub(crate) fn encode_at(").headD optEventEnvPart
  assertTrue "hvec.opt_decode_env_at_absent_tag_check"
    (containsSubstr optEventEnvBody "FIDL_HANDLE_ABSENT")

  -- 1b. Table-bearing struct with an optional nested vector (`vector<vector<uint8>>:optional`,
  --     which classifies to `EncodedView<'a>` rather than `Option<...>`) must NOT emit an invalid
  --     `const EMPTY: Self` initializing the `EncodedView<'a>` field with `None`.
  let shU8 := mkShape 1 1 0 0
  let shBytesVec := mkShape 16 8 0 16
  let shNestedOptVec := mkShape 16 8 0 64
  let shSmallTbl := mkShape 16 8 0 8
  let smallTbl : IrTable := {
    name := "test.emptyguard/SmallTbl"
    members := [{ ordinal := 1, name := "v", type := tU32 }]
    strict := false, resource := false, shape := shSmallTbl
  }
  let tableWithOptNestedVec : IrStruct := {
    name := "test.emptyguard/HolderWithNestedOptVec"
    members := [
      { name := "tbl", type := IrType.identifier smallTbl.name false shSmallTbl,
        fieldShape := { offset := 0, padding := 0 } },
      { name := "nested_opt",
        type := IrType.vector (IrType.vector (IrType.primitive "uint8" shU8) (some 16) false shBytesVec)
          (some 2) true shNestedOptVec,
        fieldShape := { offset := 16, padding := 0 } }
    ]
    resource := false, isAnonymous := false, shape := mkShape 32 8 0 72
  }
  let emptyGuardLib : IrLibrary := {
    name := "test.emptyguard"
    protocols := [], structs := [tableWithOptNestedVec], tables := [smallTbl],
    unions := [], enums := [], bits := []
  }
  let egRs ← match renderValidatedTypesModule emptyGuardLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"emptyGuardLib failed: {e}"
  assertTrue "emptyguard.field_is_encoded_view"
    (containsSubstr egRs "pub nested_opt: EncodedView<'a>,")
  assertTrue "emptyguard.no_struct_empty_const"
    (!containsSubstr egRs "pub(crate) const EMPTY: Self")
  assertTrue "emptyguard.no_invalid_none_init"
    (!containsSubstr egRs "nested_opt: None")
  assertTrue "emptyguard.still_emits_decode_at"
    (containsSubstr egRs "pub(crate) fn decode_at(")

  -- 2. `emitConstItems`: Rust keyword escaping, strict bool parsing, and IEEE 754 float specials.
  let specialConstsLib : IrLibrary := {
    name := "test.consts"
    consts := [
      { name := "test.consts/type", subtype := "uint32", value := "1" },
      { name := "test.consts/Self", subtype := "uint32", value := "2" },
      { name := "test.consts/self", subtype := "uint32", value := "3" },
      { name := "test.consts/_", subtype := "uint32", value := "4" },
      { name := "test.consts/3D", subtype := "uint32", value := "5" },
      { name := "test.consts/FLAG_OFF", subtype := "bool", value := "false" },
      { name := "test.consts/F32_INF", subtype := "float32", value := "inf" },
      { name := "test.consts/F32_NEG_INF", subtype := "float32", value := "-inf" },
      { name := "test.consts/F32_NAN", subtype := "float32", value := "nan" },
      { name := "test.consts/F64_INF", subtype := "float64", value := "inf" },
      { name := "test.consts/F64_NEG_INF", subtype := "float64", value := "-inf" },
      { name := "test.consts/F64_NAN", subtype := "float64", value := "nan" }
    ]
    protocols := [], structs := [], tables := [], unions := [], enums := [], bits := []
  }
  let cRs ← match renderValidatedTypesModule specialConstsLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"specialConstsLib failed: {e}"
  assertTrue "consts.kw_type" (containsSubstr cRs "pub const r#type: u32 = 1;")
  assertTrue "consts.kw_Self" (containsSubstr cRs "pub const Self_: u32 = 2;")
  assertTrue "consts.kw_self" (containsSubstr cRs "pub const self_: u32 = 3;")
  assertTrue "consts.kw_underscore" (containsSubstr cRs "pub const __: u32 = 4;")
  assertTrue "consts.leading_digit" (containsSubstr cRs "pub const C_3D: u32 = 5;")
  assertTrue "consts.bool_false" (containsSubstr cRs "pub const FLAG_OFF: bool = false;")
  assertTrue "consts.f32_inf" (containsSubstr cRs "pub const F32_INF: f32 = f32::INFINITY;")
  assertTrue "consts.f32_neg_inf" (containsSubstr cRs "pub const F32_NEG_INF: f32 = f32::NEG_INFINITY;")
  assertTrue "consts.f32_nan" (containsSubstr cRs "pub const F32_NAN: f32 = f32::NAN;")
  assertTrue "consts.f64_inf" (containsSubstr cRs "pub const F64_INF: f64 = f64::INFINITY;")
  assertTrue "consts.f64_neg_inf" (containsSubstr cRs "pub const F64_NEG_INF: f64 = f64::NEG_INFINITY;")
  assertTrue "consts.f64_nan" (containsSubstr cRs "pub const F64_NAN: f64 = f64::NAN;")
  let badBoolLib : IrLibrary := {
    name := "test.badbool", protocols := [], structs := [], tables := [], unions := [], enums := [], bits := []
    consts := [{ name := "test.badbool/BAD", subtype := "bool", value := "maybe" }]
  }
  assertTrue "consts.rejects_invalid_bool" (!(validateIntLiterals badBoolLib).isOk)
  assertTrue "consts.unvalidated_omits_invalid_bool" (emitConstItems badBoolLib.consts == [])
  let badFloatLib : IrLibrary := {
    name := "test.badfloat", protocols := [], structs := [], tables := [], unions := [], enums := [], bits := []
    consts := [{ name := "test.badfloat/BAD", subtype := "float32", value := "not_a_float" }]
  }
  assertTrue "consts.rejects_invalid_float" (!(validateIntLiterals badFloatLib).isOk)

  -- 3. `payloadWrapperNames`: named user struct (`isAnonymous = false`) shared as BOTH a method
  --    payload and a struct/vector member is emitted as a first-class Rust struct (never `EncodedView`).
  let sharedCfg : IrStruct := {
    name := "test.shared/SharedCfg"
    members := [{ name := "rate", type := tU32, fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := shU32
  }
  let onlyWrapper : IrStruct := {
    name := "test.shared/SvcOnlyPayloadRequest"
    members := [{ name := "code", type := tU32, fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := shU32
  }
  let holder : IrStruct := {
    name := "test.shared/Holder"
    members := [
      { name := "cfg", type := IrType.identifier sharedCfg.name false shU32,
        fieldShape := { offset := 0, padding := 0 } },
      { name := "extra_pad_u32", type := tU32, fieldShape := { offset := 4, padding := 0 } },
      { name := "list", type := IrType.vector (IrType.identifier sharedCfg.name false shU32) (some 4) false (mkShape 16 8 0 16),
        fieldShape := { offset := 8, padding := 0 } }
    ]
    resource := false, isAnonymous := false, shape := mkShape 24 8 0 16
  }
  let sharedLib : IrLibrary := {
    name := "test.shared"
    protocols := [{
      name := "test.shared/Svc", openness := "closed"
      methods := [
        { name := "ApplyCfg", ordinal := 0x1111, strict := true,
          hasRequest := true, requestPayload := some (IrType.identifier sharedCfg.name false shU32),
          hasResponse := true, responsePayload := some (IrType.identifier sharedCfg.name false shU32) },
        { name := "OnlyPayload", ordinal := 0x2222, strict := true,
          hasRequest := true, requestPayload := some (IrType.identifier onlyWrapper.name false shU32),
          hasResponse := false, responsePayload := none }
      ]
    }]
    structs := [sharedCfg, onlyWrapper, holder], tables := [], unions := [], enums := [], bits := []
  }
  let shRs ← match renderValidatedTypesModule sharedLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"sharedLib failed: {e}"
  assertTrue "shared.emits_shared_struct" (containsSubstr shRs "pub struct SharedCfg {")
  assertTrue "shared.emits_shared_vec" (containsSubstr shRs "pub struct SharedCfgVec<'a> {")
  assertTrue "shared.holder_uses_typed_field" (containsSubstr shRs "pub cfg: SharedCfg,")
  assertTrue "shared.no_encoded_view_degradation" (!containsSubstr shRs "EncodedView")
  assertTrue "shared.omits_unreferenced_wrapper" (!containsSubstr shRs "pub struct SvcOnlyPayloadRequest")
  -- Table-bearing `fromResults` wrapper struct (`fuchsia.io/NodeAttributes2` shape) stays in
  -- `payloadWrapperNames` so nested union-variant tables preserve compact `EncodedView` niche layout.
  let shTbl16 := mkShape 16 8 0 32
  let attrTbl : IrTable := {
    name := "test.shared/AttrTbl", members := [{ ordinal := 1, name := "v", type := tU32 }],
    strict := false, resource := false, shape := shTbl16
  }
  let nodeAttrs : IrStruct := {
    name := "test.shared/NodeAttrs",
    members := [{ name := "attrs", type := IrType.identifier attrTbl.name false shTbl16,
                  fieldShape := { offset := 0, padding := 0 } }],
    resource := false, isAnonymous := false, shape := shTbl16
  }
  let fileInfoTbl : IrTable := {
    name := "test.shared/FileInfo",
    members := [{ ordinal := 1, name := "attributes", type := IrType.identifier nodeAttrs.name false shTbl16 }],
    strict := false, resource := false, shape := shTbl16
  }
  let getAttrsRes : IrUnion := {
    name := "test.shared/NodeGetAttrsResult",
    members := [{ ordinal := 1, name := "response", type := IrType.identifier nodeAttrs.name false shTbl16 },
                { ordinal := 2, name := "err", type := tI32 }],
    strict := true, resource := false, isResult := true, shape := shTbl16
  }
  let tblResLib : IrLibrary := {
    name := "test.shared", protocols := [], structs := [nodeAttrs],
    tables := [attrTbl, fileInfoTbl], unions := [getAttrsRes], enums := [], bits := []
  }
  assertTrue "shared.table_result_wrapper_excluded"
    ((payloadWrapperNames tblResLib).contains nodeAttrs.name)

  -- 4. `isSizeCyclic` + zero-fuel `irInlineSizeRefs`: >8-deep struct chain & >8-deep nested arrays.
  let nestArr1 (depth : Nat) (base : IrType) : IrType :=
    (List.range depth).foldl (fun acc _ => .array acc 1 shU32) base
  let mkChainStruct (pfx : String) (idx : Nat) (nextTy : IrType) : IrStruct := {
    name := s!"{pfx}/N{idx}"
    members := [{ name := "next", type := nextTy, fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := shU32
  }
  -- 10-node cycle `N0 -> N1 -> ... -> N9 -> array^10<N0, 1>`: both >8 decls and >8 arrays deep!
  let cycDecls : List IrStruct := (List.range 10).map (fun i =>
    let nextIdx := (i + 1) % 10
    let refTy := IrType.identifier s!"test.deepcyc/N{nextIdx}" false shU32
    mkChainStruct "test.deepcyc" i (if i == 9 then nestArr1 10 refTy else refTy))
  let deepCycLib : IrLibrary := {
    name := "test.deepcyc", protocols := [], structs := cycDecls,
    tables := [], unions := [], enums := [], bits := []
  }
  let cycFound := computeCyclicDecls deepCycLib
  assertTrue "deep_cycle.all_10_detected" (cycFound.length == 10)
  -- 40-node acyclic chain `A0 -> A1 -> ... -> A39 -> uint32` (> 32 hops): zero false positives!
  let acycDecls : List IrStruct := (List.range 40).map (fun i =>
    let nextTy :=
      if i == 39 then tU32
      else nestArr1 10 (IrType.identifier s!"test.deepacyc/N{i + 1}" false shU32)
    mkChainStruct "test.deepacyc" i nextTy)
  let deepAcycLib : IrLibrary := {
    name := "test.deepacyc", protocols := [], structs := acycDecls,
    tables := [], unions := [], enums := [], bits := []
  }
  assertTrue "deep_acyc.zero_false_positives" ((computeCyclicDecls deepAcycLib).isEmpty)
  -- Struct-only vector cycle (`struct R { vec: vector<R>:optional }`) is detected as cyclic
  -- (preventing unbounded `R::decode_at <-> RVec::decode_at` stack recursion), while
  -- envelope-guarded `Dictionary` (`table -> vector<Entry> -> union -> vector<Dictionary>`) is NOT.
  let recVecStruct : IrStruct := {
    name := "test.recvec/RecVec"
    members := [{ name := "vec",
                  type := IrType.vector (IrType.identifier "test.recvec/RecVec" false (mkShape 16 8 0 u32MaxSat))
                    none true (mkShape 16 8 0 u32MaxSat),
                  fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := mkShape 16 8 0 u32MaxSat
  }
  let recVecLib : IrLibrary := {
    name := "test.recvec", protocols := [], structs := [recVecStruct],
    tables := [], unions := [], enums := [], bits := []
  }
  assertTrue "recvec_struct.is_cyclic" (computeCyclicDecls recVecLib == ["test.recvec/RecVec"])
  let dictTbl : IrTable := {
    name := "test.dict/Dict"
    members := [{ ordinal := 1, name := "entries",
                  type := IrType.vector (IrType.identifier "test.dict/Entry" false (mkShape 16 8 0 u32MaxSat))
                    none false (mkShape 16 8 0 u32MaxSat) }]
    strict := false, resource := false, shape := mkShape 16 8 0 u32MaxSat
  }
  let dictEntry : IrStruct := {
    name := "test.dict/Entry"
    members := [{ name := "val", type := IrType.identifier "test.dict/Val" true (mkShape 16 8 0 u32MaxSat),
                  fieldShape := { offset := 0, padding := 0 } }]
    resource := false, isAnonymous := false, shape := mkShape 16 8 0 u32MaxSat
  }
  let dictVal : IrUnion := {
    name := "test.dict/Val"
    members := [{ ordinal := 1, name := "objs",
                  type := IrType.vector (IrType.identifier "test.dict/Dict" false (mkShape 16 8 0 u32MaxSat))
                    none false (mkShape 16 8 0 u32MaxSat) }]
    strict := false, resource := false, isResult := false, shape := mkShape 16 8 0 u32MaxSat
  }
  let dictLib : IrLibrary := {
    name := "test.dict", protocols := [], structs := [dictEntry],
    tables := [dictTbl], unions := [dictVal], enums := [], bits := []
  }
  assertTrue "envelope_dict.not_cyclic" ((computeCyclicDecls dictLib).isEmpty)

  -- 5. Opaque handle-bearing `EncodedView` fields (such as `array<client_end:P, 17>`) must fail
  --    closed (`None`) in struct, table, and union decoders rather than exposing unattenuated handles.
  let peerEp : IrType := IrType.endpoint "client" "test.opqh/Peer" false (mkShape 4 4 1 0)
  let arr17Ep : IrType := IrType.array peerEp 17 (mkShape 68 4 17 0)
  let opqStruct : IrStruct := {
    name := "test.opqh/Only"
    members := [{ name := "a", type := arr17Ep, fieldShape := { offset := 0, padding := 0 } }]
    resource := true, isAnonymous := false, shape := mkShape 68 4 17 0
  }
  let opqTable : IrTable := {
    name := "test.opqh/OpqTable"
    members := [{ ordinal := 1, name := "a", type := arr17Ep }]
    strict := false, resource := true, shape := mkShape 16 8 17 80
  }
  let opqUnion : IrUnion := {
    name := "test.opqh/OpqUnion"
    members := [{ ordinal := 1, name := "a", type := arr17Ep },
                { ordinal := 2, name := "x", type := tU32 }]
    strict := true, resource := true, isResult := false, shape := mkShape 16 8 17 72
  }
  let opqLib : IrLibrary := {
    name := "test.opqh"
    protocols := [{ name := "test.opqh/Peer", openness := "closed", methods := [] }]
    structs := [opqStruct], tables := [opqTable], unions := [opqUnion]
    enums := [], bits := []
  }
  let opqRs := renderTypesModule opqLib {}
  assertTrue "opq_handles.reject_comment_present"
    (containsSubstr opqRs "// opaque handle-bearing field rejected: handles cannot be attenuated without typed decoding")
  assertTrue "opq_handles.no_take_env_handles"
    (!containsSubstr opqRs "take_env_handles")
  assertTrue "opq_handles.no_unattenuated_view_slice"
    (!containsSubstr opqRs "let __ct_evh = cur.take_handle_slice")

  -- 6. Handle-free compound vector views (`vector<ValUnion>`, `vector<ValTable>`, `vector<PlainPt>`)
  --    use `DecodeCursor::new_decoded_value` for lazy re-traversal (`next`, `get`, `encode_at`),
  --    preserve mode across `advance_ool_to`, and close unknown handles in `decode_env_at` while
  --    resource compound vector views keep `DecodeCursor::new(msg, rem_h, ...)` + `take_env_handles`.
  let shU := mkShape 16 8 0 0
  let shRU := mkShape 16 8 1 0
  let shT := mkShape 16 8 0 8
  let shPt := mkShape 8 4 0 0
  let tEvt := IrType.handle "event" 5 0x80000000 false (mkShape 4 4 1 0)
  let valUnion : IrUnion := {
    name := "test.cvec/ValUnion"
    members := [{ ordinal := 1, name := "x", type := tU32 }]
    strict := false, resource := false, isResult := false, shape := shU
  }
  let resUnion : IrUnion := {
    name := "test.cvec/ResUnion"
    members := [{ ordinal := 1, name := "h", type := tEvt }]
    strict := false, resource := true, isResult := false, shape := shRU
  }
  let valTable : IrTable := {
    name := "test.cvec/ValTable"
    members := [{ ordinal := 1, name := "x", type := tU32 }]
    strict := false, resource := false, shape := shT
  }
  let plainPt : IrStruct := {
    name := "test.cvec/PlainPt"
    members := [
      { name := "x", type := tU32, fieldShape := { offset := 0, padding := 0 } },
      { name := "y", type := tU32, fieldShape := { offset := 4, padding := 0 } }
    ]
    resource := false, isAnonymous := false, shape := shPt
  }
  let holderTbl : IrTable := {
    name := "test.cvec/Holder"
    members := [
      { ordinal := 1, name := "uvec", type := IrType.vector (IrType.identifier valUnion.name false shU) (some 2) false (mkShape 16 8 0 32) },
      { ordinal := 2, name := "tvec", type := IrType.vector (IrType.identifier valTable.name false shT) (some 2) false (mkShape 16 8 0 48) },
      { ordinal := 3, name := "pvec", type := IrType.vector (IrType.identifier plainPt.name false shPt) (some 2) false (mkShape 16 8 0 16) },
      { ordinal := 4, name := "rvec", type := IrType.vector (IrType.identifier resUnion.name false shRU) (some 2) false (mkShape 16 8 2 32) }
    ]
    strict := false, resource := true, shape := mkShape 16 8 2 224
  }
  let cvecLib : IrLibrary := {
    name := "test.cvec", protocols := [], structs := [plainPt],
    tables := [valTable, holderTbl], unions := [valUnion, resUnion], enums := [], bits := []
  }
  let cvecRs ← match renderValidatedTypesModule cvecLib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"cvecLib failed: {e}"
  let vecImplFor (name : String) : String :=
    let after := (cvecRs.splitOn s!"impl<'a> {name}<'a> \{").drop 1 |>.headD ""
    (after.splitOn s!"impl<'a> core::iter::Iterator for {name}<'a>").headD ""
  let valUnionVecCode := vecImplFor "ValUnionVec"
  let valTableVecCode := vecImplFor "ValTableVec"
  let plainPtVecCode := vecImplFor "PlainPtVec"
  let resUnionVecCode := vecImplFor "ResUnionVec"
  assertTrue "cvec.val_union_decoded_value_cursor"
    (containsSubstr valUnionVecCode "DecodeCursor::new_decoded_value(msg, *cur_ool)" &&
     containsSubstr valUnionVecCode "DecodeCursor::new_decoded_value(msg, *start_ool)" &&
     !containsSubstr valUnionVecCode "DecodeCursor::new(msg, &mut []")
  assertTrue "cvec.val_union_decode_env_closes_handles"
    (containsSubstr valUnionVecCode "cur.close_env_handles(env_off)")
  assertTrue "cvec.val_table_decoded_value_cursor"
    (containsSubstr valTableVecCode "DecodeCursor::new_decoded_value(msg, *cur_ool)" &&
     containsSubstr valTableVecCode "DecodeCursor::new_decoded_value(msg, *start_ool)")
  assertTrue "cvec.val_table_decode_env_closes_handles"
    (containsSubstr valTableVecCode "cur.close_env_handles(env_off)")
  assertTrue "cvec.plain_pt_get_decoded_value_cursor"
    (containsSubstr plainPtVecCode "DecodeCursor::new_decoded_value(msg, start_ool)")
  assertTrue "cvec.plain_pt_decode_env_rejects_handles"
    (containsSubstr plainPtVecCode "cur.table_envelope(env_off)?.num_handles != 0")
  assertTrue "cvec.res_union_keeps_live_handles"
    (containsSubstr resUnionVecCode "DecodeCursor::new(msg, rem_h, *cur_ool)" &&
     containsSubstr resUnionVecCode "cur.take_env_handles(env_off)")

/-! ## 5. Real `*.fidl.json` CLI Render & Echo Golden Verification -/

private def renderRealIrFile (irPath : String) : IO (IrLibrary × String) := do
  let raw ← IO.FS.readFile irPath
  let json ← match Lean.Json.parse raw with
    | .ok j => pure j
    | .error e => throw <| IO.userError s!"{irPath}: JSON parse failed: {e}"
  let lib ← match parseLibrary json with
    | .ok l => pure l
    | .error e => throw <| IO.userError s!"{irPath}: IR parse failed: {e}"
  let rendered ← match renderValidatedTypesModule lib with
    | .ok s => pure s
    | .error e => throw <| IO.userError s!"{irPath}: renderValidatedTypesModule failed: {e}"
  pure (lib, rendered)

private def checkRealEchoIr (irPath : String) (genRsPath? : Option String) : IO Unit := do
  let (lib, rendered) ← renderRealIrFile irPath
  -- Confirm the REAL `echo.fidl.json` payload structs do NOT set `is_anonymous`, proving
  -- their exclusion exercises `payloadWrapperNames` genuinely.
  assertTrue "real_echo.has_two_payload_structs" (lib.structs.length == 2)
  assertTrue "real_echo.structs_not_marked_anonymous"
    (lib.structs.all (fun s => !s.isAnonymous))
  let expected := String.intercalate "\n"
    [ "//! Structured `#![no_std]` FIDL v2 Rust types for library `fidl.examples.routing.echo`.",
      "//!",
      "//! GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT.",
      "#![no_std]",
      "#![forbid(unsafe_code)]",
      "#![allow(unused_crate_dependencies)]",
      "",
      "use vx_fidl::endpoints::{DiscoverableProtocolMarker, ProtocolMarker};",
      "use vx_fidl_async_client::NoSyncProxy;",
      "",
      "/// FIDL method ordinal for `fidl.examples.routing.echo/Echo.EchoString`.",
      "pub const ECHO_ECHO_STRING_ORDINAL: u64 = 0x638ea3c09c0084f2;",
      "",
      "/// Inline wire size (including the 16-byte FIDL header) for `fidl.examples.routing.echo/Echo.EchoString` requests.",
      "pub const ECHO_ECHO_STRING_REQUEST_INLINE_BYTES: usize = 32;",
      "",
      "/// Inline wire size (including the 16-byte FIDL header) for `fidl.examples.routing.echo/Echo.EchoString` responses.",
      "pub const ECHO_ECHO_STRING_RESPONSE_INLINE_BYTES: usize = 32;",
      "",
      "/// Maximum wire size (including the 16-byte FIDL header) for `fidl.examples.routing.echo/Echo.EchoString` requests.",
      "pub const ECHO_ECHO_STRING_REQUEST_MAX_BYTES: usize = 96;",
      "",
      "/// Maximum wire size (including the 16-byte FIDL header) for `fidl.examples.routing.echo/Echo.EchoString` responses.",
      "pub const ECHO_ECHO_STRING_RESPONSE_MAX_BYTES: usize = 96;",
      "",
      "/// Discoverable name of protocol `fidl.examples.routing.echo/Echo`.",
      "pub const ECHO_PROTOCOL_NAME: &str = \"fidl.examples.routing.echo.Echo\";",
      "",
      "/// Zero-sized protocol marker for `fidl.examples.routing.echo/Echo`.",
      "#[derive(Copy, Clone)]",
      "pub struct EchoMarker;",
      "",
      "impl ProtocolMarker for EchoMarker {",
      "    type SynchronousProxy = NoSyncProxy;",
      "",
      "    const DEBUG_NAME: &'static str = \"fidl.examples.routing.echo.Echo\";",
      "}",
      "",
      "impl DiscoverableProtocolMarker for EchoMarker {",
      "    const PROTOCOL_NAME: &'static str = ECHO_PROTOCOL_NAME;",
      "}",
      "",
      "/// FIDL constant `fidl.examples.routing.echo/MAX_STRING_LENGTH`.",
      "pub const MAX_STRING_LENGTH: u64 = 64;" ] ++ "\n"
  assertStrEq "real_echo.golden" rendered expected
  match genRsPath? with
  | none => pure ()
  | some p =>
    let genText ← IO.FS.readFile p
    assertStrEq "real_echo.genrule_matches" genText expected
  IO.println "PASS: real echo.fidl.json Types facet golden check"

def testProtocolMaxSizeConstants : IO Unit := do
  let proto : IrProtocol := {
    name := "test.sizes/Svc", openness := "closed"
    methods := [
      -- Bounded with non-zero out-of-line (unaligned inline + unaligned ool).
      { name := "Bounded", ordinal := 1, strict := true,
        hasRequest := true, requestPayload := some (IrType.identifier "test.sizes/Req" false (mkShape 16 8 0 768)),
        hasResponse := true, responsePayload := some (IrType.identifier "test.sizes/Resp" false (mkShape 4 4 0 5)) },
      -- Exact 65536-byte boundary fits; 65537+ and 0xFFFFFFFF are omitted.
      { name := "ExactMax", ordinal := 2, strict := true,
        hasRequest := true, requestPayload := some (IrType.identifier "test.sizes/Exact" false (mkShape 16 8 0 65504)),
        hasResponse := true, responsePayload := some (IrType.identifier "test.sizes/Over" false (mkShape 16 8 0 65512)) },
      { name := "Unbounded", ordinal := 3, strict := true,
        hasRequest := true, requestPayload := some (IrType.identifier "test.sizes/Unb" false (mkShape 16 8 0 0xFFFFFFFF)),
        hasResponse := false, responsePayload := none },
      -- Flexible-envelope payloads emit `*_MAX_KNOWN_BYTES` instead of `*_MAX_BYTES`.
      { name := "Flex", ordinal := 4, strict := true,
        hasRequest := true, requestPayload := some (IrType.identifier "test.sizes/FlexReq" false { mkShape 16 8 0 40 with hasFlexibleEnvelope := true }),
        hasResponse := true, responsePayload := some (IrType.identifier "test.sizes/FlexResp" false { mkShape 16 8 0 64 with hasFlexibleEnvelope := true }) },
      { name := "OnFlex", ordinal := 5, strict := true,
        hasRequest := false, requestPayload := none,
        hasResponse := true, responsePayload := some (IrType.identifier "test.sizes/FlexEv" false { mkShape 16 8 0 40 with hasFlexibleEnvelope := true }) }
    ]
  }
  let rendered := renderTypesModule {
    name := "test.sizes"
    protocols := [proto]
    structs := [], tables := [], unions := [], enums := [], bits := []
  }
  assertTrue "max_sizes.bounded_req"
    (containsSubstr rendered "pub const SVC_BOUNDED_REQUEST_MAX_BYTES: usize = 800;")
  assertTrue "max_sizes.bounded_resp"
    (containsSubstr rendered "pub const SVC_BOUNDED_RESPONSE_MAX_BYTES: usize = 32;")
  assertTrue "max_sizes.exact_max_req"
    (containsSubstr rendered "pub const SVC_EXACT_MAX_REQUEST_MAX_BYTES: usize = 65536;")
  assertTrue "max_sizes.omit_over_max"
    (!containsSubstr rendered "SVC_EXACT_MAX_RESPONSE_MAX_BYTES")
  assertTrue "max_sizes.omit_unbounded"
    (!containsSubstr rendered "SVC_UNBOUNDED_REQUEST_MAX_BYTES")
  assertTrue "max_sizes.flex_req_known"
    (containsSubstr rendered "pub const SVC_FLEX_REQUEST_MAX_KNOWN_BYTES: usize = 72;")
  assertTrue "max_sizes.flex_req_no_max"
    (!containsSubstr rendered "SVC_FLEX_REQUEST_MAX_BYTES")
  assertTrue "max_sizes.flex_resp_known"
    (containsSubstr rendered "pub const SVC_FLEX_RESPONSE_MAX_KNOWN_BYTES: usize = 96;")
  assertTrue "max_sizes.flex_event_known"
    (containsSubstr rendered "pub const SVC_ON_FLEX_EVENT_MAX_KNOWN_BYTES: usize = 72;")

end FidlgenCurry.Codegen.Rust.Facets.Types.Tests

private def resolveRunfile (p : String) : IO String := do
  if ← System.FilePath.pathExists p then pure p
  else match ← IO.getEnv "RUNFILES_DIR" with
    | some rf => pure s!"{rf}/_main/{p}"
    | none => pure p

def main (args : List String) : IO Unit := do
  let runUnitSuites : IO Unit := do
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testComprehensiveEmission
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testVectorElementPathsAndAutoWireScalar
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testWireScalarAndSliceOwned
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testCollisionSafetyAndValidation
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testCyclicAndFiltering
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testChunkedTableAndUnionDecode
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testTwoHeavyFieldTableChunking
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testWave3Regressions
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.testProtocolMaxSizeConstants
    IO.println "PASS: fidlgen_curry Rust AST Types facet tests"
  match args with
  | ["--render", irPath, outPath] =>
    let (_, rendered) ← FidlgenCurry.Codegen.Rust.Facets.Types.Tests.renderRealIrFile (← resolveRunfile irPath)
    IO.FS.writeFile outPath rendered
  | ["--check-echo", irPath] =>
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.checkRealEchoIr (← resolveRunfile irPath) none
  | ["--check-echo", irPath, genRsPath] =>
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.checkRealEchoIr (← resolveRunfile irPath) (some (← resolveRunfile genRsPath))
  | ["--with-echo", irPath] =>
    runUnitSuites
    FidlgenCurry.Codegen.Rust.Facets.Types.Tests.checkRealEchoIr (← resolveRunfile irPath) none
  | [] =>
    runUnitSuites
  | _ =>
    throw <| IO.userError s!"usage: TypesTest [--render <ir> <out> | --check-echo <ir> [gen.rs] | --with-echo <ir>]"
