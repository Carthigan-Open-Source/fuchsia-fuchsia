-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Classify
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Types
import tools.fidl.fidlgen_curry.codegen.rust.facets.persist.Persist

/-!
# Unit, Golden & Pure-Kernel Tests for the Rust AST Persist Facet (`PersistTest`)

Covers RFC-0120 persistence codegen for:
* Structs (empty, scalar + padding, strings, vectors, floats, nested/optional box structs)
* Tables (sparse ordinals, inline & OOL envelopes, unknown-ordinal skipping, empty table)
* Unions (small direct dispatch, large chunked jump-table-free dispatch, `vector<string>` isolation,
  nullable union fields)
* Enums (strict & flexible), bits (strict & flexible), and primitive constants
* RFC-0120 magic header emission (`FIDL_PERSIST_HEADER_V2`, `PERSIST_MAGIC_HEADER_V2`,
  `write_persist_header`, `validate_persist_header`), zero-`unsafe` guarantee, automatic
  minimal `use` derivation, resource/result filtering, `wireViewMode` unrooted-type filtering,
  and determinism.
-/

namespace FidlgenCurry.Codegen.Rust.Facets.Persist.Tests

open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.IrAnalysis (payloadWrapperNames)
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.Facets.Persist

/-! ### Test Helpers & Synthetic IR Shapes -/

private def mkShape (sz al : Nat) (mool : Nat := 0) (mh : Nat := 0) (pad : Bool := false) :
    IrTypeShapeV2 :=
  { inlineSize := sz
    alignment := al
    depth := 0
    maxHandles := mh
    maxOutOfLine := mool
    hasPadding := pad
    hasFlexibleEnvelope := false }

private def tyBool : IrType := .primitive "bool" (mkShape 1 1)
private def tyU8 : IrType := .primitive "uint8" (mkShape 1 1)
private def tyU16 : IrType := .primitive "uint16" (mkShape 2 2)
private def tyU32 : IrType := .primitive "uint32" (mkShape 4 4)
private def tyI64 : IrType := .primitive "int64" (mkShape 8 8)
private def tyU64 : IrType := .primitive "uint64" (mkShape 8 8)
private def tyF32 : IrType := .primitive "float32" (mkShape 4 4)
private def tyStr (maxLen : Option Nat := none) (nullable : Bool := false) : IrType :=
  .string maxLen nullable (mkShape 16 8 64)
private def tyVec (elem : IrType) (maxLen : Option Nat := none) (nullable : Bool := false) : IrType :=
  .vector elem maxLen nullable (mkShape 16 8 128)
private def tyId (name : String) (sz al : Nat) (nullable : Bool := false) : IrType :=
  .identifier name nullable (mkShape sz al)
private def tyHandle : IrType :=
  .handle "channel" 4 0x80000000 false (mkShape 4 4 0 1)

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def assertFalse (label : String) (ok : Bool) : IO Unit := do
  if ok then
    throw <| IO.userError s!"FAIL [{label}]: expected false"

/-! ### Fixtures -/

/-- Rich fixture covering consts, strict/flexible enums, strict bits, empty & padded structs,
    floats, vectors, strings, optional box struct, nullable union, sparse table, empty table,
    small & large chunked unions, plus resource/result/wrapper declarations that MUST be excluded. -/
def richPersistLib : IrLibrary :=
  { name := "test.persist"
    consts :=
      [ { name := "test.persist/MAX_ITEMS", subtype := "uint32", value := "64" },
        { name := "test.persist/DEFAULT_GAIN", subtype := "float32", value := "1" },
        { name := "test.persist/ENABLED_BY_DEFAULT", subtype := "bool", value := "true" } ]
    enums :=
      [ { name := "test.persist/Mode"
          subtype := "uint32"
          strict := true
          members := [{ name := "FAST", value := "1" }, { name := "SAFE", value := "2" }] },
        { name := "test.persist/FlexKind"
          subtype := "uint8"
          strict := false
          members := [{ name := "ALPHA", value := "1" }, { name := "BETA", value := "2" }] } ]
    bits :=
      [ { name := "test.persist/Flags"
          subtype := "uint32"
          strict := true
          mask := 3
          members := [{ name := "READ", value := "1" }, { name := "WRITE", value := "2" }] } ]
    structs :=
      [ { name := "test.persist/EmptyTag"
          members := []
          resource := false
          isAnonymous := false
          shape := mkShape 1 1 }
        , { name := "test.persist/Point"
            members :=
              [ { name := "x", type := tyF32, fieldShape := { offset := 0, padding := 0 } },
                { name := "y", type := tyF32, fieldShape := { offset := 4, padding := 0 } } ]
            resource := false
            isAnonymous := false
            shape := mkShape 8 4 }
        , { name := "test.persist/DeviceConfig"
            members :=
              [ { name := "enabled", type := tyBool, fieldShape := { offset := 0, padding := 3 } },
                { name := "mode", type := tyId "test.persist/Mode" 4 4, fieldShape := { offset := 4, padding := 0 } },
                { name := "flags", type := tyId "test.persist/Flags" 4 4, fieldShape := { offset := 8, padding := 4 } },
                { name := "name", type := tyStr (some 64) false, fieldShape := { offset := 16, padding := 0 } },
                { name := "alias", type := tyStr (some 32) true, fieldShape := { offset := 32, padding := 0 } },
                { name := "raw_bytes", type := tyVec tyU8 (some 256) false, fieldShape := { offset := 48, padding := 0 } },
                { name := "opt_point", type := tyId "test.persist/Point" 8 8 true, fieldShape := { offset := 64, padding := 0 } },
                { name := "opt_union", type := tyId "test.persist/SmallChoice" 16 8 true, fieldShape := { offset := 72, padding := 0 } } ]
            resource := false
            isAnonymous := false
            shape := mkShape 88 8 256 0 true }
        , { name := "test.persist/VectorBundle"
            members :=
              [ { name := "bools", type := tyVec tyBool (some 16) false, fieldShape := { offset := 0, padding := 0 } },
                { name := "nums", type := tyVec tyU32 (some 16) false, fieldShape := { offset := 16, padding := 0 } },
                { name := "opt_signed", type := tyVec tyI64 (some 8) true, fieldShape := { offset := 32, padding := 0 } },
                { name := "tags", type := tyVec (tyStr (some 32) false) (some 8) false, fieldShape := { offset := 48, padding := 0 } },
                { name := "opt_tags", type := tyVec (tyStr (some 32) true) (some 8) true, fieldShape := { offset := 64, padding := 0 } } ]
            resource := false
            isAnonymous := false
            shape := mkShape 80 8 512 }
        -- Must be excluded: resource struct
        , { name := "test.persist/ResourceBox"
            members := [{ name := "ch", type := tyHandle, fieldShape := { offset := 0, padding := 0 } }]
            resource := true
            isAnonymous := false
            shape := mkShape 4 4 0 1 }
        -- Must be excluded: protocol payload wrapper
        , { name := "test.persist/PingRequest"
            members := [{ name := "seq", type := tyU64, fieldShape := { offset := 0, padding := 0 } }]
            resource := false
            isAnonymous := true
            shape := mkShape 8 8 } ]
    tables :=
      [ { name := "test.persist/ServiceSettings"
          members :=
            [ { ordinal := 5, name := "ports", type := tyVec tyU32 (some 16) false },
              { ordinal := 1, name := "active", type := tyBool },
              { ordinal := 3, name := "label", type := tyStr (some 64) false } ]
          strict := false
          resource := false
          shape := mkShape 16 8 256 }
        , { name := "test.persist/EmptySettings"
            members := []
            strict := false
            resource := false
            shape := mkShape 16 8 }
        -- Must be excluded: resource table
        , { name := "test.persist/ResourceTable"
            members := [{ ordinal := 1, name := "ch", type := tyHandle }]
            strict := false
            resource := true
            shape := mkShape 16 8 8 1 } ]
    unions :=
      [ { name := "test.persist/SmallChoice"
          members :=
            [ { ordinal := 1, name := "count", type := tyU32 },
              { ordinal := 2, name := "text", type := tyStr (some 64) false } ]
          strict := true
          resource := false
          isResult := false
          shape := mkShape 16 8 64 }
        , { name := "test.persist/ConfigSingleValue"
            members :=
              [ { ordinal := 1, name := "bool", type := tyBool },
                { ordinal := 2, name := "uint8", type := tyU8 },
                { ordinal := 3, name := "uint32", type := tyU32 },
                { ordinal := 4, name := "uint64", type := tyU64 },
                { ordinal := 5, name := "string", type := tyStr (some 128) false } ]
            strict := false
            resource := false
            isResult := false
            shape := mkShape 16 8 128 }
        , { name := "test.persist/ConfigVectorValue"
            members :=
              [ { ordinal := 1, name := "bool_vector", type := tyVec tyBool (some 32) false },
                { ordinal := 2, name := "uint8_vector", type := tyVec tyU8 (some 64) false },
                { ordinal := 3, name := "uint32_vector", type := tyVec tyU32 (some 32) false },
                { ordinal := 4, name := "string_vector", type := tyVec (tyStr (some 64) false) (some 16) false } ]
            strict := false
            resource := false
            isResult := false
            shape := mkShape 16 8 512 }
        -- Must be excluded: result union
        , { name := "test.persist/PingResult"
            members := [{ ordinal := 1, name := "response", type := tyU32 }]
            strict := true
            resource := false
            isResult := true
            shape := mkShape 16 8 }
        -- Must be excluded: resource union
        , { name := "test.persist/ResourceUnion"
            members := [{ ordinal := 1, name := "ch", type := tyHandle }]
            strict := false
            resource := true
            isResult := false
            shape := mkShape 16 8 8 1 } ]
    protocols :=
      [ { name := "test.persist/Ping"
          openness := "closed"
          methods :=
            [ { (default : IrMethod) with
                name := "Send"
                ordinal := 0x123456789abcdef0
                strict := true
                hasRequest := true
                requestPayload := some (tyId "test.persist/PingRequest" 8 8)
                hasResponse := false
                responsePayload := none } ] } ] }

/-- Minimal scalar-only struct fixture for verifying zero unused imports. -/
def minimalScalarLib : IrLibrary :=
  { name := "test.minimal"
    protocols := []
    structs :=
      [ { name := "test.minimal/Pair"
          members :=
            [ { name := "a", type := tyU32, fieldShape := { offset := 0, padding := 0 } },
              { name := "b", type := tyU32, fieldShape := { offset := 4, padding := 0 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 8 4 } ]
    tables := []
    unions := []
    enums := []
    bits := [] }

/-- Library whose sole struct exceeds coding-table 64 KiB inline-size limits (`codingTableRoots = []`). -/
def oversizedOnlyLib : IrLibrary :=
  { name := "test.oversized"
    protocols := []
    structs :=
      [ { name := "test.oversized/HugeBlob"
          members :=
            [ { name := "buf", type := .array tyU8 65536 (mkShape 65536 1),
                fieldShape := { offset := 0, padding := 0 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 65536 1 } ]
    tables := []
    unions := []
    enums := []
    bits := [] }

private def richRoots : List String :=
  [ "test.persist/EmptyTag",
    "test.persist/Point",
    "test.persist/DeviceConfig",
    "test.persist/VectorBundle",
    "test.persist/ServiceSettings",
    "test.persist/EmptySettings",
    "test.persist/SmallChoice",
    "test.persist/ConfigSingleValue",
    "test.persist/ConfigVectorValue" ]

private def richCfg : PersistConfig :=
  { crateName := "test_persist"
    codingTableRoots := richRoots }

/-! ### Pure-Kernel Structural Theorems (Audited by `lean_axiom_test`) -/

private def findStruct (lib : IrLibrary) (name : String) : Option IrStruct :=
  lib.structs.find? (·.name == name)

private def findTable (lib : IrLibrary) (name : String) : Option IrTable :=
  lib.tables.find? (·.name == name)

private def findUnion (lib : IrLibrary) (name : String) : Option IrUnion :=
  lib.unions.find? (·.name == name)

theorem rich_module_has_forbid_unsafe_attr :
    (emitPersistModule richPersistLib richCfg).innerAttrs.contains
      (RustAttr.innerAttr "forbid(unsafe_code)") = true := by
  decide

theorem rich_module_reexports_persist_magic_header :
    (emitPersistModule richPersistLib richCfg).explicitUses.any (fun u =>
      u.vis == .pub && u.modulePath == ["vx_fidl_persist"] &&
      u.items.contains { name := "FIDL_PERSIST_HEADER_SIZE" } &&
      u.items.contains { name := "FIDL_PERSIST_HEADER_V2" }) = true := by
  decide

theorem rich_excludes_resource_and_result_decls :
    let wrappers := payloadWrapperNames richPersistLib
    ((findStruct richPersistLib "test.persist/ResourceBox").map (isEmittableStruct richPersistLib wrappers) == some false &&
     (findStruct richPersistLib "test.persist/PingRequest").map (isEmittableStruct richPersistLib wrappers) == some false &&
     (findTable richPersistLib "test.persist/ResourceTable").map (isEmittableTable richPersistLib wrappers) == some false &&
     (findUnion richPersistLib "test.persist/PingResult").map (isEmittableUnion richPersistLib wrappers) == some false &&
     (findUnion richPersistLib "test.persist/ResourceUnion").map (isEmittableUnion richPersistLib wrappers) == some false) = true := by
  decide

theorem rich_accepts_struct_table_union_decls :
    let wrappers := payloadWrapperNames richPersistLib
    ((findStruct richPersistLib "test.persist/EmptyTag").map (isEmittableStruct richPersistLib wrappers) == some true &&
     (findStruct richPersistLib "test.persist/Point").map (isEmittableStruct richPersistLib wrappers) == some true &&
     (findStruct richPersistLib "test.persist/DeviceConfig").map (isEmittableStruct richPersistLib wrappers) == some true &&
     (findStruct richPersistLib "test.persist/VectorBundle").map (isEmittableStruct richPersistLib wrappers) == some true &&
     (findTable richPersistLib "test.persist/ServiceSettings").map (isEmittableTable richPersistLib wrappers) == some true &&
     (findTable richPersistLib "test.persist/EmptySettings").map (isEmittableTable richPersistLib wrappers) == some true &&
     (findUnion richPersistLib "test.persist/SmallChoice").map (isEmittableUnion richPersistLib wrappers) == some true &&
     (findUnion richPersistLib "test.persist/ConfigSingleValue").map (isEmittableUnion richPersistLib wrappers) == some true &&
     (findUnion richPersistLib "test.persist/ConfigVectorValue").map (isEmittableUnion richPersistLib wrappers) == some true) = true := by
  decide

theorem rich_borrows_views_and_eq_classification :
    ((findStruct richPersistLib "test.persist/Point").map (structBorrows richPersistLib) == some false &&
     (findStruct richPersistLib "test.persist/DeviceConfig").map (structBorrows richPersistLib) == some true &&
     (findStruct richPersistLib "test.persist/DeviceConfig").map (structNeedsDistinctView richPersistLib) == some false &&
     (findStruct richPersistLib "test.persist/VectorBundle").map (structNeedsDistinctView richPersistLib) == some true &&
     (findTable richPersistLib "test.persist/ServiceSettings").map (tableBorrows richPersistLib) == some true &&
     (findTable richPersistLib "test.persist/ServiceSettings").map (tableNeedsDistinctView richPersistLib) == some true &&
     (findUnion richPersistLib "test.persist/ConfigVectorValue").map (unionNeedsDistinctView richPersistLib) == some true) = true := by
  decide

theorem rich_chunks_large_unions_and_isolates_str_vec :
    let singleMembers := (richPersistLib.unions.find? (·.name == "test.persist/ConfigSingleValue")).get!.members
    let vecMembers := (richPersistLib.unions.find? (·.name == "test.persist/ConfigVectorValue")).get!.members
    (persistUnionChunks 3 singleMembers).length = 2 ∧
    (persistUnionChunks 3 vecMembers).length = 3 := by
  decide

theorem wireViewMode_skips_unrooted_types :
    (emitPersistItems oversizedOnlyLib
      { wireViewMode := true, codingTableRoots := [], emitHeaderWrappers := false }).isEmpty = true := by
  decide

/-- Self-contained host compile/wire-conformance fixture library exercising:
    * `PaddedRecord { tag: u8, count: u32, code: u16, label: string:64 }` with gap padding at
      `1..4` and `10..16`,
    * Flexible vs. strict `uint32` enums (`FlexMode`, `StrictMode`),
    * Flexible vs. strict `uint16` bits (`FlexFlags`, `StrictFlags`),
    * Value structs holding flexible and strict enums/bits (`FlexEnumHolder`, `StrictEnumHolder`,
      `FlexBitsHolder`, `StrictBitsHolder`, `FlexScalars`, `StrictScalars`),
    * Sparse value table `ConfigTable` (ordinals 1 and 3, testing unknown ordinal 2 skipping),
    * Flexible and strict value unions (`ConfigUnion`, `StrictChoice`). -/
def hostPersistFixtureLib : IrLibrary :=
  { name := "test.persist.host"
    enums :=
      [ { name := "test.persist.host/FlexMode"
          subtype := "uint32"
          strict := false
          members := [{ name := "A", value := "1" }, { name := "B", value := "2" }] },
        { name := "test.persist.host/StrictMode"
          subtype := "uint32"
          strict := true
          members := [{ name := "A", value := "1" }, { name := "B", value := "2" }] } ]
    bits :=
      [ { name := "test.persist.host/FlexFlags"
          subtype := "uint16"
          strict := false
          mask := 3
          members := [{ name := "READ", value := "1" }, { name := "WRITE", value := "2" }] },
        { name := "test.persist.host/StrictFlags"
          subtype := "uint16"
          strict := true
          mask := 3
          members := [{ name := "READ", value := "1" }, { name := "WRITE", value := "2" }] } ]
    structs :=
      [ { name := "test.persist.host/PaddedRecord"
          members :=
            [ { name := "tag", type := tyU8, fieldShape := { offset := 0, padding := 3 } },
              { name := "count", type := tyU32, fieldShape := { offset := 4, padding := 0 } },
              { name := "code", type := tyU16, fieldShape := { offset := 8, padding := 6 } },
              { name := "label", type := tyStr (some 64) false, fieldShape := { offset := 16, padding := 0 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 32 8 64 0 true },
        { name := "test.persist.host/FlexEnumHolder"
          members :=
            [ { name := "mode", type := tyId "test.persist.host/FlexMode" 4 4,
                fieldShape := { offset := 0, padding := 0 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 4 4 },
        { name := "test.persist.host/StrictEnumHolder"
          members :=
            [ { name := "mode", type := tyId "test.persist.host/StrictMode" 4 4,
                fieldShape := { offset := 0, padding := 0 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 4 4 },
        { name := "test.persist.host/FlexBitsHolder"
          members :=
            [ { name := "flags", type := tyId "test.persist.host/FlexFlags" 2 2,
                fieldShape := { offset := 0, padding := 0 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 2 2 },
        { name := "test.persist.host/StrictBitsHolder"
          members :=
            [ { name := "flags", type := tyId "test.persist.host/StrictFlags" 2 2,
                fieldShape := { offset := 0, padding := 0 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 2 2 },
        { name := "test.persist.host/FlexScalars"
          members :=
            [ { name := "mode", type := tyId "test.persist.host/FlexMode" 4 4,
                fieldShape := { offset := 0, padding := 0 } },
              { name := "flags", type := tyId "test.persist.host/FlexFlags" 2 2,
                fieldShape := { offset := 4, padding := 2 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 8 4 0 0 true },
        { name := "test.persist.host/StrictScalars"
          members :=
            [ { name := "mode", type := tyId "test.persist.host/StrictMode" 4 4,
                fieldShape := { offset := 0, padding := 0 } },
              { name := "flags", type := tyId "test.persist.host/StrictFlags" 2 2,
                fieldShape := { offset := 4, padding := 2 } } ]
          resource := false
          isAnonymous := false
          shape := mkShape 8 4 0 0 true } ]
    tables :=
      [ { name := "test.persist.host/ConfigTable"
          members :=
            [ { ordinal := 1, name := "count", type := tyU32 },
              { ordinal := 3, name := "label", type := tyStr (some 64) false } ]
          strict := false
          resource := false
          shape := mkShape 16 8 104 } ]
    unions :=
      [ { name := "test.persist.host/ConfigUnion"
          members :=
            [ { ordinal := 1, name := "code", type := tyU32 },
              { ordinal := 2, name := "text", type := tyStr (some 64) false } ]
          strict := false
          resource := false
          isResult := false
          shape := mkShape 16 8 80 },
        { name := "test.persist.host/StrictChoice"
          members :=
            [ { ordinal := 1, name := "code", type := tyU32 },
              { ordinal := 2, name := "text", type := tyStr (some 64) false } ]
          strict := true
          resource := false
          isResult := false
          shape := mkShape 16 8 80 } ]
    protocols := [] }

/-- Assemble a self-contained `#![no_std]` `#![forbid(unsafe_code)]` Rust crate combining
    `Types` (`sliceOwned`) + `CodingTable` + `Persist` for `hostPersistFixtureLib` using
    only CL 8 & CL 9 codegen targets. -/
def assembleHostPersistFixtureModule : Except String RustModule := do
  FidlgenCurry.Lower.validateLayoutHints hostPersistFixtureLib
  let _ ← FidlgenCurry.Lower.lowerIrToSchema hostPersistFixtureLib
  FidlgenCurry.Codegen.Rust.Facets.Types.validateIntLiterals hostPersistFixtureLib
  let compiled ← FidlgenCurry.Codegen.CodingTable.compileIrLibrary hostPersistFixtureLib
  let typesItems := FidlgenCurry.Codegen.Rust.Facets.Types.emitTypesItems hostPersistFixtureLib
    { layoutMode := .sliceOwned
      emitProtocolOrdinals := false
      emitProtocolMarkers := false
      standaloneModule := false }
  let codingTableItems := FidlgenCurry.Codegen.CodingTable.emitRustCodingTableItems compiled
    { standaloneModule := false
      emitLibraryDispatchers := false }
  let persistItems := emitPersistItems hostPersistFixtureLib
    { crateName := "fidl_persist_fixture"
      codingTableRoots := compiled.compiledTypes.map (·.typeName)
      wireViewMode := false
      standaloneModule := false
      emitHeaderWrappers := true }
  let explicitUses : List RustUse :=
    [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
      { vis := .pub, modulePath := ["vx_fidl_persist"],
        items := [{ name := "FIDL_PERSIST_HEADER_SIZE" }, { name := "FIDL_PERSIST_HEADER_V2" }] },
      { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] } ]
  return {
    doc := [
      "Self-contained `#![no_std]` RFC-0120 persistence fixture crate `fidl_persist_fixture`.",
      "",
      "GENERATED by `//tools/fidl/fidlgen_curry/codegen/rust/facets/persist:persist_test_bin`."
    ]
    innerAttrs := standaloneInnerAttrs true
    explicitUses := explicitUses
    items := typesItems ++ codingTableItems ++ persistItems
  }

/-! ### Executable Unit & Golden Assertions -/

private def testHeaderAndReexports : IO Unit := do
  let out := renderPersistCrate richPersistLib richCfg
  assertTrue "attr.no_std" (containsSubstr out "#![no_std]")
  assertTrue "attr.forbid_unsafe" (containsSubstr out "#![forbid(unsafe_code)]")
  assertTrue "reexport.aligned_buf" (containsSubstr out "pub use vx_fidl::AlignedBuf;")
  assertTrue "reexport.persist_hdr"
    (containsSubstr out "pub use vx_fidl_persist::{FIDL_PERSIST_HEADER_SIZE, FIDL_PERSIST_HEADER_V2};")
  assertTrue "reexport.status" (containsSubstr out "pub use vx_zx::Status;")
  assertTrue "const.magic" (containsSubstr out "pub const PERSIST_MAGIC_HEADER_V2: u64 = FIDL_PERSIST_HEADER_V2;")
  assertTrue "fn.write_hdr" (containsSubstr out "pub fn test_persist_write_persist_header")
  assertTrue "fn.validate_hdr" (containsSubstr out "pub fn test_persist_validate_persist_header")
  assertTrue "call.write_hdr" (containsSubstr out "write_persist_header(buf)")
  assertTrue "call.validate_hdr" (containsSubstr out "validate_persist_header(buf)")
  assertTrue "call.walk_validate"
    (containsSubstr out "validate(&CODING_TABLE_DATA, DEVICE_CONFIG_CODING_ROOT_IDX, payload, &[])")
  assertFalse "no_unsafe_block" (containsSubstr out "unsafe {")
  assertFalse "no_unsafe_fn" (containsSubstr out "unsafe fn ")

private def testStructsAndPadding : IO Unit := do
  let out := renderPersistCrate richPersistLib richCfg
  -- Types owns main declarations; Persist emits views, codecs, and table-driven validate_persisted.
  assertFalse "struct.no_dup_main_def" (containsSubstr out "pub struct EmptyTag;")
  assertTrue "struct.empty.view_alias" (containsSubstr out "pub type EmptyTagView = EmptyTag;")
  assertTrue "struct.point.view_alias" (containsSubstr out "pub type PointView = Point;")
  assertTrue "struct.device_config.alias" (containsSubstr out "pub type DeviceConfigView<'a> = DeviceConfig<'a>;")
  assertTrue "struct.device_config.gap_pad" (containsSubstr out "all_zero(bytes_at(bytes, off + 1, 3)?)")
  assertTrue "struct.device_config.opt_box" (containsSubstr out "FIDL_ALLOC_PRESENT")
  assertTrue "struct.device_config.opt_union" (containsSubstr out "write_union_absent")
  assertTrue "struct.device_config.walk_root"
    (containsSubstr out "EMPTY_TAG_CODING_ROOT_IDX" &&
     containsSubstr out "POINT_CODING_ROOT_IDX" &&
     containsSubstr out "DEVICE_CONFIG_CODING_ROOT_IDX")
  assertTrue "struct.device_config.free_fns"
    (containsSubstr out "pub fn persist_device_config" &&
     containsSubstr out "pub fn unpersist_device_config<'a>" &&
     containsSubstr out "pub fn decode_persisted_device_config<'a>" &&
     containsSubstr out "pub fn validate_persisted_device_config")

private def testVectorsAndDistinctViews : IO Unit := do
  let out := renderPersistCrate richPersistLib richCfg
  assertFalse "struct.vec_bundle.no_dup_main" (containsSubstr out "pub struct VectorBundle<'a>")
  assertTrue "struct.vec_bundle.view" (containsSubstr out "pub struct VectorBundleView<'a>")
  assertTrue "view.bool_vec" (containsSubstr out "pub bools: BoolVec<'a>,")
  assertTrue "view.scalar_u32" (containsSubstr out "pub nums: ScalarVec<'a, u32>,")
  assertTrue "view.opt_scalar_i64" (containsSubstr out "pub opt_signed: Option<ScalarVec<'a, i64>>,")
  assertTrue "view.str_vec" (containsSubstr out "pub tags: StringVec<'a>,")
  assertTrue "view.opt_str_vec" (containsSubstr out "pub opt_tags: Option<OptStringVec<'a>>,")
  assertTrue "enc.write_bool_vec" (containsSubstr out "write_bool_vec(")
  assertTrue "enc.write_u32_vec" (containsSubstr out "write_u32_vec(")
  assertTrue "enc.write_vec_signed" (containsSubstr out "write_vec(")
  assertTrue "enc.write_str_vec" (containsSubstr out "write_str_vec(")
  assertTrue "enc.write_opt_str_vec" (containsSubstr out "write_opt_str_vec(")
  assertTrue "dec.bool_vec_helper"
    (containsSubstr out "fn decode_bool_vec<'a>" &&
     containsSubstr out "bool_at(raw, i)?" &&
     containsSubstr out "decode_bool_vec(bytes, off, ool, 16)?")
  assertTrue "dec.str_vec_helper" (containsSubstr out "fn decode_str_vec<'a>")
  assertTrue "dec.opt_str_vec_helper" (containsSubstr out "fn decode_opt_str_vec<'a>")

private def testTables : IO Unit := do
  let out := renderPersistCrate richPersistLib richCfg
  assertFalse "table.no_dup_main_def" (containsSubstr out "pub struct ServiceSettings<'a>")
  assertTrue "table.view" (containsSubstr out "pub struct ServiceSettingsView<'a>")
  assertTrue "table.enc.vec_hdr" (containsSubstr out "write_vec_header(buf, off, max_ord, true)")
  assertTrue "table.enc.inline_env" (containsSubstr out "write_envelope_inline(")
  assertTrue "table.enc.ool_env" (containsSubstr out "write_envelope_ool(")
  assertTrue "table.dec.env" (containsSubstr out "table_envelope(bytes, env_off)")
  assertTrue "table.dec.skip_unknown" (containsSubstr out "env.is_out_of_line()")
  assertTrue "table.empty.view_alias" (containsSubstr out "pub type EmptySettingsView = EmptySettings;")
  assertTrue "table.free_fns"
    (containsSubstr out "pub fn persist_service_settings" &&
     containsSubstr out "pub fn unpersist_service_settings<'a>")

private def testUnionsAndChunking : IO Unit := do
  let out := renderPersistCrate richPersistLib richCfg
  assertFalse "union.small.no_dup_main" (containsSubstr out "pub enum SmallChoice<'a>")
  assertTrue "union.small.view_alias" (containsSubstr out "pub type SmallChoiceView<'a> = SmallChoice<'a>;")
  -- Large unions: chunked encode_chunk_0/1 & decode_chunk_0/1, zero closures
  assertTrue "union.single.chunk0" (containsSubstr out "fn encode_chunk_0(")
  assertTrue "union.single.chunk1" (containsSubstr out "fn encode_chunk_1(")
  assertTrue "union.single.dec_chunk0" (containsSubstr out "fn decode_chunk_0(")
  assertTrue "union.vec.chunk2" (containsSubstr out "fn encode_chunk_2(")
  assertTrue "union.enc.inline" (containsSubstr out "write_union_inline(")
  assertTrue "union.enc.ool" (containsSubstr out "write_union_ool(")
  assertTrue "union.dec.tag" (containsSubstr out "union_tag(bytes, off)")
  assertFalse "union.no_closures" (containsSubstr out "(|| ->")
  -- Flexible chunked union view (`ConfigVectorValueView`) includes `Unknown { ordinal: u64 }`
  -- and decodes unknown ordinals instead of rejecting them, while strict `SmallChoice` rejects unknown ordinals.
  assertTrue "union.flex_vec_view_has_unknown"
    (containsSubstr out "Unknown {\n        ordinal: u64,\n    },")
  assertTrue "union.flex_decodes_unknown_ordinal"
    (containsSubstr out "Self::Unknown {" && containsSubstr out "ordinal: tag.ordinal")
  assertTrue "union.flex_rejects_ordinal_zero"
    (containsSubstr out "tag.ordinal == 0u64")
  assertTrue "union.flex_validates_ool_align8"
    (containsSubstr out "env_bytes % 8 != 0")

  -- Flexible <= 3-variant union (`wireViewMode = false`): unchunked `encode_at` emits
  -- `Self::Unknown { .. } => Err(Status::NOT_SUPPORTED)` (exhaustive `match`), and `decode_at`
  -- validates/skips unknown envelopes into `Self::Unknown { ordinal: tag.ordinal }`.
  let flexSmallLib : IrLibrary :=
    { name := "test.flexsmall"
      protocols := [], structs := [], tables := [], enums := [], bits := []
      unions :=
        [ { name := "test.flexsmall/FlexPair"
            members :=
              [ { ordinal := 1, name := "id", type := tyU32 },
                { ordinal := 2, name := "nums", type := tyVec tyU32 (some 8) false } ]
            strict := false, resource := false, isResult := false
            shape := mkShape 16 8 32 },
          { name := "test.flexsmall/FlexScalarPair"
            members :=
              [ { ordinal := 1, name := "code", type := tyU32 },
                { ordinal := 2, name := "label", type := tyStr (some 32) false } ]
            strict := false, resource := false, isResult := false
            shape := mkShape 16 8 32 } ] }
  let flexSmallOut := renderPersistCrate flexSmallLib
    { crateName := "flex_small"
      codingTableRoots := ["test.flexsmall/FlexPair", "test.flexsmall/FlexScalarPair"] }
  assertTrue "union.flex_small.unchunked"
    (!containsSubstr flexSmallOut "encode_chunk_0")
  assertTrue "union.flex_small.view_has_unknown"
    (containsSubstr flexSmallOut "pub enum FlexPairView<'a>" &&
     containsSubstr flexSmallOut "Unknown {\n        ordinal: u64,\n    },")
  assertTrue "union.flex_small.encode_at_unknown_arm"
    (containsSubstr flexSmallOut "Self::Unknown { .. } => Err(Status::NOT_SUPPORTED)")
  assertTrue "union.flex_small.decode_at_unknown_ctor"
    (containsSubstr flexSmallOut "Self::Unknown {" &&
     containsSubstr flexSmallOut "ordinal: tag.ordinal")
  assertTrue "union.flex_small.decode_at_inline_and_ool_skip"
    (containsSubstr flexSmallOut "env.is_out_of_line()" &&
     containsSubstr flexSmallOut "!env.is_inline()" &&
     containsSubstr flexSmallOut "env.num_handles != 0")

private def testWireViewMode : IO Unit := do
  let wvCfg : PersistConfig :=
    { crateName := "test_wv"
      codingTableRoots := richRoots
      wireViewMode := true
      standaloneModule := false }
  let out := renderPersistCrate richPersistLib wvCfg
  -- In `wireViewMode`, `Types` owns `encode_at` & `decode_at`; `Persist` emits alias views + `DecodeCursor` wrappers.
  assertFalse "wv.no_encode_at" (containsSubstr out "fn encode_at(")
  assertFalse "wv.no_decode_at" (containsSubstr out "fn decode_at(")
  assertFalse "wv.no_bool_vec_helper" (containsSubstr out "fn decode_bool_vec")
  assertTrue "wv.view_aliases"
    (containsSubstr out "pub type VectorBundleView<'a> = VectorBundle<'a>;" &&
     containsSubstr out "pub type ServiceSettingsView<'a> = ServiceSettings<'a>;")
  assertTrue "wv.uses_decode_cursor" (containsSubstr out "DecodeCursor::new(bytes, &mut []")
  assertTrue "wv.uses_walk_validate" (containsSubstr out "validate(&CODING_TABLE_DATA,")

  -- P1-5 regression: when `wireViewMode = true` and `codingTableRoots` is empty (e.g. sole type
  -- skipped by `typeFitsCodingLimits` > 64 KiB), `Persist` must NOT emit a contradictory
  -- `persist_into` + `fn validate_persisted(...) -> bool { false }` stub.
  let emptyRootsOut := renderPersistCrate oversizedOnlyLib
    { crateName := "test_oversized_wv"
      codingTableRoots := []
      wireViewMode := true
      standaloneModule := false }
  assertFalse "wv.empty_roots.no_persist_into" (containsSubstr emptyRootsOut "fn persist_into(")
  assertFalse "wv.empty_roots.no_validate_persisted" (containsSubstr emptyRootsOut "fn validate_persisted(")
  assertFalse "wv.empty_roots.no_decode_persisted" (containsSubstr emptyRootsOut "fn decode_persisted(")
  assertFalse "wv.empty_roots.no_free_persist" (containsSubstr emptyRootsOut "persist_huge_blob")
  assertFalse "wv.empty_roots.no_false_stub" (containsSubstr emptyRootsOut "{\n        false\n    }")

  -- Partial roots in `wireViewMode`: emits only rooted `Point`, omitting unrooted types cleanly.
  let partialOut := renderPersistCrate richPersistLib
    { crateName := "test_partial_wv"
      codingTableRoots := ["test.persist/Point"]
      wireViewMode := true
      standaloneModule := false }
  assertTrue "wv.partial_roots.has_point" (containsSubstr partialOut "pub fn persist_point(")
  assertTrue "wv.partial_roots.point_uses_walk"
    (containsSubstr partialOut "validate(&CODING_TABLE_DATA, POINT_CODING_ROOT_IDX, payload, &[])")
  assertFalse "wv.partial_roots.skips_unrooted" (containsSubstr partialOut "persist_device_config")
  assertFalse "wv.partial_roots.no_false_stub" (containsSubstr partialOut "{\n        false\n    }")

  -- Direct `emitValidatePersistedMethod` without a coding root delegates to `decode_persisted`, never `{ false }`.
  let fallbackFn := renderModule
    { items := [.impl_ { selfTy := RustTy.named (RustPath.plain "Pair"),
                         items := [emitValidatePersistedMethod "test.minimal/Pair" "PairView" false] }] } 100
  assertTrue "wv.fallback_delegates_decode" (containsSubstr fallbackFn "PairView::decode_persisted(buf).is_ok()")
  assertFalse "wv.fallback_never_false_stub" (containsSubstr fallbackFn "false")

  -- `wireViewMode = true` gates `persist_into` / persistence items on `Codec` encodability,
  -- rejecting declarations containing nested vectors (`vector<vector<uint8>>`, which falls back
  -- to `EncodedView<'a>` with no `encode_at`) even when listed in `codingTableRoots`.
  let nestedVecLib : IrLibrary :=
    { name := "test.nestedwv"
      protocols := [], tables := [], unions := [], enums := [], bits := []
      structs :=
        [ { name := "test.nestedwv/Matrix"
            members :=
              [ { name := "rows", type := tyVec (tyVec tyU8 (some 16) false) (some 4) false,
                  fieldShape := { offset := 0, padding := 0 } } ]
            resource := false, isAnonymous := false, shape := mkShape 16 8 128 },
          { name := "test.nestedwv/PlainScalar"
            members :=
              [ { name := "v", type := tyU32, fieldShape := { offset := 0, padding := 0 } } ]
            resource := false, isAnonymous := false, shape := mkShape 4 4 } ] }
  let nestedWvOut := renderPersistCrate nestedVecLib
    { crateName := "test_nested_wv"
      codingTableRoots := ["test.nestedwv/Matrix", "test.nestedwv/PlainScalar"]
      wireViewMode := true
      standaloneModule := false }
  assertTrue "wv.nested_vec.keeps_encodable_scalar"
    (containsSubstr nestedWvOut "pub fn persist_plain_scalar(")
  assertFalse "wv.nested_vec.gates_matrix_persist"
    (containsSubstr nestedWvOut "persist_matrix")
  assertFalse "wv.nested_vec.gates_matrix_view"
    (containsSubstr nestedWvOut "MatrixView")

private def testImportsAndModes : IO Unit := do
  -- Auto-derived grouped imports on rich fixture
  let mod := emitPersistModule richPersistLib richCfg
  let plan := deriveImportPlan mod
  assertTrue "imports.has_enc" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_codec", "enc"]))
  assertTrue "imports.has_view" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_codec", "view"]))
  assertTrue "imports.has_vec_views" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_codec", "vec_views"]))
  assertTrue "imports.has_wire" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_wire"]))
  assertTrue "imports.has_persist" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_persist"]))
  assertTrue "imports.has_walk" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_walk"]))
  -- No duplicate private `use vx_zx::Status;` since `pub use vx_zx::Status;` is explicit
  assertFalse "imports.no_dup_status" (plan.uses.any (fun u => u.modulePath == ["vx_zx"]))
  -- Verify AST structural safety (zero `unsafe` blocks or `unsafe fn`s anywhere in the module).
  assertTrue "ast.no_unsafe" (!moduleHasUnsafe mod)
  -- Verify minimal scalar fixture omits unused vector decode helpers.
  let minOut := renderPersistCrate minimalScalarLib { crateName := "minimal_persist" }
  assertFalse "minimal.no_bool_vec_helper" (containsSubstr minOut "decode_bool_vec")
  assertFalse "minimal.no_str_vec_helper" (containsSubstr minOut "decode_str_vec")
  -- Embedded mode omits crate attrs and header wrappers
  let embedded := renderPersistCrate minimalScalarLib
    { standaloneModule := false, emitHeaderWrappers := false }
  assertFalse "embedded.no_nostd" (containsSubstr embedded "#![no_std]")
  assertFalse "embedded.no_struct_def" (containsSubstr embedded "pub struct Pair")
  assertTrue "embedded.has_view_alias" (containsSubstr embedded "pub type PairView = Pair;")
  assertTrue "embedded.has_persist_into" (containsSubstr embedded "pub fn persist_into")
  assertTrue "embedded.has_unpersist" (containsSubstr embedded "pub fn unpersist_pair")

private def resolveRunfile (p : String) : IO String := do
  if ← System.FilePath.pathExists p then pure p
  else match ← IO.getEnv "RUNFILES_DIR" with
    | some rf => pure s!"{rf}/_main/{p}"
    | none => pure p

/-- Exercise `Persist` end-to-end on real `fuchsia.component.decl.fidl.json` IR. -/
private def testRealComponentDeclIr (irPath : String) (depIrPaths : List String := [])
    (outLean? outRs? : Option String := none) : IO Unit := do
  let raw ← IO.FS.readFile (← resolveRunfile irPath)
  let baseLib ← match FidlgenCurry.Ir.parse raw with
    | .ok l => pure l
    | .error e => throw <| IO.userError s!"FAIL [real_ir.parse]: {e}"
  let mut depLibs : List IrDepLibrary := []
  for dp in depIrPaths do
    let dRaw ← IO.FS.readFile (← resolveRunfile dp)
    match FidlgenCurry.Ir.parse dRaw with
    | .ok dl => depLibs := depLibs ++ [dl.toDep]
    | .error e => throw <| IO.userError s!"FAIL [dep_ir.parse {dp}]: {e}"
  let lib : IrLibrary := { baseLib with deps := depLibs }
  match FidlgenCurry.Lower.validateLayoutHints lib with
  | .ok () => pure ()
  | .error e => throw <| IO.userError s!"FAIL [real_ir.layout]: {e}"
  let cfg : PersistConfig :=
    { crateName := "fuchsia_component_decl_fidl_persist"
      codingTableRoots := [
        "fuchsia.component.decl/ConfigSingleValue",
        "fuchsia.component.decl/ConfigValue",
        "fuchsia.component.decl/ConfigVectorValue"
      ] }
  let mod := emitPersistModule lib cfg
  let out := renderPersistCrate lib cfg
  -- Structural AST & crate-attribute checks
  assertTrue "decl.lib_name" (lib.name == "fuchsia.component.decl")
  assertTrue "decl.ast.no_unsafe" (!moduleHasUnsafe mod)
  assertTrue "decl.attr.forbid_unsafe" (containsSubstr out "#![forbid(unsafe_code)]")
  assertFalse "decl.no_unsafe_block" (containsSubstr out "unsafe {")
  assertFalse "decl.no_unsafe_fn" (containsSubstr out "unsafe fn ")
  -- RFC-0120 header + walk validation
  assertTrue "decl.magic_hdr"
    (containsSubstr out "pub const PERSIST_MAGIC_HEADER_V2: u64 = FIDL_PERSIST_HEADER_V2;")
  assertTrue "decl.write_hdr"
    (containsSubstr out "pub fn fuchsia_component_decl_fidl_persist_write_persist_header")
  assertTrue "decl.walk_validate"
    (containsSubstr out "CONFIG_VALUE_CODING_ROOT_IDX" &&
     containsSubstr out "CONFIG_SINGLE_VALUE_CODING_ROOT_IDX" &&
     containsSubstr out "CONFIG_VECTOR_VALUE_CODING_ROOT_IDX")
  -- Real `ConfigValueView` / `ConfigSingleValueView` / `ConfigVectorValueView`
  assertTrue "decl.views"
    (containsSubstr out "pub enum ConfigValueView<'a>" &&
     containsSubstr out "pub type ConfigSingleValueView<'a> = ConfigSingleValue<'a>;" &&
     containsSubstr out "pub enum ConfigVectorValueView<'a>")
  assertTrue "decl.free_fns"
    (containsSubstr out "pub fn persist_config_value" &&
     containsSubstr out "pub fn unpersist_config_value<'a>" &&
     containsSubstr out "pub fn decode_persisted_config_value<'a>" &&
     containsSubstr out "pub fn validate_persisted_config_value" &&
     containsSubstr out "pub fn persist_config_single_value" &&
     containsSubstr out "pub fn decode_persisted_config_single_value<'a>" &&
     containsSubstr out "pub fn persist_config_vector_value" &&
     containsSubstr out "pub fn decode_persisted_config_vector_value<'a>")
  -- Jump-table-free chunking + eager canonical bool-vector + string-vector decoding
  assertTrue "decl.chunked_unions"
    (containsSubstr out "fn encode_chunk_0(" &&
     containsSubstr out "fn decode_chunk_0(" &&
     !containsSubstr out "(|| ->")
  assertTrue "decl.eager_bool_vec"
    (containsSubstr out "fn decode_bool_vec<'a>" &&
     containsSubstr out "bool_at(raw, i)?")
  assertTrue "decl.str_vec" (containsSubstr out "fn decode_str_vec<'a>")
  -- Auto-derived imports cover enc, view, vec_views, persist, wire without duplicating Status
  let plan := deriveImportPlan mod
  assertTrue "decl.imports.enc" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_codec", "enc"]))
  assertTrue "decl.imports.view" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_codec", "view"]))
  assertTrue "decl.imports.vec_views" (plan.uses.any (fun u => u.modulePath == ["vx_fidl_codec", "vec_views"]))
  assertFalse "decl.imports.no_dup_status" (plan.uses.any (fun u => u.modulePath == ["vx_zx"]))
  if let some rsPath := outRs? then
    IO.FS.writeFile rsPath out
  if let some leanPath := outLean? then
    IO.FS.writeFile leanPath
      s!"def main : IO Unit := IO.println \"PASS: decl_real_ir_test ({out.length} bytes, ConfigValue/ConfigSingleValue/ConfigVectorValue verified)\"\n"
  IO.println s!"PASS: real-IR fuchsia.component.decl ({out.length} bytes)"

private def parseCliArgs : List String → Option String × Option String × Option String
  | [] => (none, none, none)
  | "--real-ir" :: p :: rest =>
    let (_, ol, ors) := parseCliArgs rest
    (some p, ol, ors)
  | "--out-lean" :: p :: rest =>
    let (ir, _, ors) := parseCliArgs rest
    (ir, some p, ors)
  | "--out-rs" :: p :: rest =>
    let (ir, ol, _) := parseCliArgs rest
    (ir, ol, some p)
  | _ :: rest => parseCliArgs rest

def main (args : List String) : IO Unit := do
  let runUnitSuites : IO Unit := do
    testHeaderAndReexports
    testStructsAndPadding
    testVectorsAndDistinctViews
    testTables
    testUnionsAndChunking
    testWireViewMode
    testImportsAndModes
    let fixtureMod ← match assembleHostPersistFixtureModule with
      | .ok m => pure m
      | .error e => throw <| IO.userError s!"FAIL [hostPersistFixture]: {e}"
    assertTrue "host_fixture.no_unsafe" (!moduleHasUnsafe fixtureMod)
    assertTrue "host_fixture.non_empty" (!fixtureMod.items.isEmpty)
    let fixtureRs := renderModule fixtureMod 100
    assertTrue "host_fixture.coding_table" (containsSubstr fixtureRs "pub static CODING_TABLE:")
    assertTrue "host_fixture.padded_root" (containsSubstr fixtureRs "PADDED_RECORD_CODING_ROOT_IDX")
    assertTrue "host_fixture.table_root" (containsSubstr fixtureRs "CONFIG_TABLE_CODING_ROOT_IDX")
    assertTrue "host_fixture.union_root" (containsSubstr fixtureRs "CONFIG_UNION_CODING_ROOT_IDX")
    IO.println "PASS: PersistTest (structs, tables, unions, vectors, strings, eager bool vec, RFC-0120 header, wireViewMode, imports)"
  match args with
  | ["--render-host-test", outPath] =>
    let mod ← match assembleHostPersistFixtureModule with
      | .ok m => pure m
      | .error e => throw <| IO.userError s!"FAIL [render-host-test]: {e}"
    let rs := renderModule mod 100
    IO.FS.writeFile outPath ("#![deny(warnings)]\n" ++ rs)
  | "--with-real-ir" :: irPath :: depPaths =>
    runUnitSuites
    testRealComponentDeclIr irPath depPaths none none
  | _ =>
    let (realIr?, outLean?, outRs?) := parseCliArgs args
    match realIr? with
    | some irPath => testRealComponentDeclIr irPath [] outLean? outRs?
    | none => runUnitSuites

end FidlgenCurry.Codegen.Rust.Facets.Persist.Tests

def main (args : List String) : IO Unit := FidlgenCurry.Codegen.Rust.Facets.Persist.Tests.main args
