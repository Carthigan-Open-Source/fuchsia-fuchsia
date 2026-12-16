-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.codegen.coding_table.CodingTable
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitLeanTable

/-!
# Unit, Kernel-Decide & Golden Tests for Coding-Table Lowering and Rust/Lean Emitters

Covers:
1. `Echo` protocol (`fidl.examples.routing.echo/Echo.EchoString`): exact 6-word blob,
   request/response deduplication, `WellFormed`, `denotesMethods`, and exact golden Rust & Lean outputs.
2. `Directory`-style protocol (`fuchsia.io/Directory`): all 14 `vx_fidl_walk` opcodes (`0..13`),
   exact struct gap & tail zero-padding ops, handles with type/rights, strict bits, 32-bit & 64-bit
   strict enums, bounded/unbounded strings, trivial & non-trivial vectors and arrays, sparse tables
   and flexible/nullable unions with `TYPE_UNKNOWN` ordinal gaps, boxed recursive `.ref` back-edges,
   one-way methods (`responseRootIdx = none`), and events (`requestRootIdx = none`).
3. Multi-protocol composed-method ordinal deduplication (no duplicate `match` arms).
4. End-to-end `IrLibrary` compilation via `compileIrLibrary`.
5. Negative rejection tests (unknown `.ref`, inlineSize mismatch, chained `.ref`, inline cycle,
   invalid strict enum/bits, and `WalkStack > 100` overflow).
-/

namespace FidlgenCurry.Codegen.CodingTable.Tests

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Specs.Fidl
open FidlgenCurry.Ir
open FidlgenCurry.Codegen.CodingTable

/-! ### 1. Representative Protocol Fixtures -/

private def echoOrdinal : BitVec 64 := 0x563963c81749b218#64

private def echoMethod : FidlMethod := {
  name := "EchoString"
  ordinal := echoOrdinal
  strict := true
  kind := .twoWay
    (some (.struct 16 [{ name := "value", ty := .string (some 32) true, offset := 0 }] false))
    (some (.struct 16 [{ name := "response", ty := .string (some 32) true, offset := 0 }] false))
}

private def echoSchema : LibrarySchema := {
  name := "fidl.examples.routing.echo"
  protocols := [{
    name := "fidl.examples.routing.echo/Echo"
    methods := [echoMethod]
    openness := .closed
  }]
}

private def dirOpenOrdinal : BitVec 64 := 0x0fedcba987654321#64
private def dirReadDirentsOrdinal : BitVec 64 := 0x1122334455667788#64
private def dirOnOpenOrdinal : BitVec 64 := 0x2233445566778899#64

/-- Recursive directory entry node with gap padding (u8 @0, [pad 1..4], u32 @4, box<DirNode> @8)
    plus tail padding in a separate padded header struct. -/
private def dirNodeType : FidlType :=
  .struct 16 [
    { name := "tag", ty := .prim .uint8, offset := 0 },
    { name := "id", ty := .prim .int32, offset := 4 },
    { name := "next", ty := .box (.ref "fuchsia.io/DirNode" 16 8), offset := 8 }
  ] false

/-- Padded struct exercising both gap padding (1..4) and tail padding (17..24). -/
private def paddedAttrStruct : FidlType :=
  .struct 24 [
    { name := "ok", ty := .prim .bool, offset := 0 },
    { name := "flags", ty := .strictBits .uint32 0x7, offset := 4 },
    { name := "size", ty := .prim .uint64, offset := 8 },
    { name := "mode", ty := .prim .uint8, offset := 16 }
  ] false

/-- Trivial tightly-packed 8-byte struct (`OP_TRIVIAL`) and trivial array (`OP_TRIVIAL`). -/
private def trivialPairStruct : FidlType :=
  .struct 8 [
    { name := "a", ty := .prim .uint32, offset := 0 },
    { name := "b", ty := .prim .int32, offset := 4 }
  ] false

private def dirOpenMethod : FidlMethod := {
  name := "Open"
  ordinal := dirOpenOrdinal
  strict := false
  kind := .oneWay (some (.struct 24 [
    { name := "flags", ty := .strictBits .uint32 0x7, offset := 0 },
    { name := "object", ty := .handle { objType := 4#32, rights := 0x80000000#32, nullable := false }, offset := 4 },
    { name := "path", ty := .string none false, offset := 8 }
  ] true))
}

private def dirReadDirentsMethod : FidlMethod := {
  name := "ReadDirents"
  ordinal := dirReadDirentsOrdinal
  strict := true
  kind := .twoWay
    (some (.table [
      { ordinal := 1, name := "kind", ty := .strictEnum .uint32 [1, 2, 3] },
      { ordinal := 3, name := "bytes", ty := .vector (.prim .uint8) (some 64) true },
      { ordinal := 4, name := "bits_vec", ty := .vector (.prim .bool) (some 8) false },
      { ordinal := 5, name := "flags_arr", ty := .array (.prim .bool) 4 },
      { ordinal := 6, name := "triv_arr", ty := .array (.prim .uint32) 4 },
      { ordinal := 7, name := "pair", ty := trivialPairStruct },
      { ordinal := 8, name := "attr", ty := paddedAttrStruct },
      { ordinal := 9, name := "node", ty := .box (.ref "fuchsia.io/DirNode" 16 8) }
    ] false))
    (some (.union [
      { ordinal := 1#64, name := "ok", ty := .prim .uint64 },
      { ordinal := 3#64, name := "err64", ty := .strictEnum .uint64 [10, 0x100000000] }
    ] true true false))
}

private def dirOnOpenMethod : FidlMethod := {
  name := "OnOpen"
  ordinal := dirOnOpenOrdinal
  strict := true
  kind := .event (some (.struct 8 [
    { name := "status", ty := .prim .int32, offset := 0 },
    { name := "handle", ty := .handle { objType := 0#32, rights := 0x80000000#32, nullable := true }, offset := 4 }
  ] true))
}

private def directorySchema : LibrarySchema := {
  name := "fuchsia.io"
  protocols := [{
    name := "fuchsia.io/Directory"
    methods := [dirOpenMethod, dirReadDirentsMethod, dirOnOpenMethod]
    openness := .open
  }]
  types := [
    ("fuchsia.io/DirNode", dirNodeType),
    ("fuchsia.io/PaddedAttr", paddedAttrStruct),
    ("fuchsia.io/TrivialPair", trivialPairStruct)
  ]
  typeEnv := [("fuchsia.io/DirNode", dirNodeType)]
}

/-- Multi-protocol fixture where two protocols compose the same `Close` method ordinal. -/
private def composedCloseMethod : FidlMethod := {
  name := "Close"
  ordinal := 0x33445566778899aa#64
  strict := true
  kind := .twoWay none (some (.struct 4 [{ name := "status", ty := .prim .int32, offset := 0 }] false))
}

private def composedSchema : LibrarySchema := {
  name := "fuchsia.io.composed"
  protocols := [
    { name := "fuchsia.io.composed/Node", methods := [composedCloseMethod], openness := .closed },
    { name := "fuchsia.io.composed/File", methods := [composedCloseMethod], openness := .closed }
  ]
}

/-! ### 2. Pure-Kernel `by decide` Verification Theorems -/

private def echoExpectedBlob : CodingBlob := [
  0x00100106#32, 0x00000020#32,
  0x0010000a#32, 0x00000001#32, 0x00000000#32, 0x00000000#32
]

theorem echo_compile_wellFormed_and_denotes :
    (match compileLibrarySchema echoSchema with
    | .ok c =>
      c.table.isWellFormed &&
      c.table.fitsWalkStack &&
      c.table.denotesMethods c.denoteFuel [echoMethod] &&
      (c.blob == echoExpectedBlob) &&
      (c.libraryMethods.length == 1) &&
      (c.libraryMethods.map (fun m => (m.requestRootIdx, m.responseRootIdx)) ==
        [(some 2#32, some 2#32)])
    | .error _ => false) = true := by
  decide

theorem directory_compile_wellFormed_and_denotes :
    (match compileLibrarySchema directorySchema with
    | .ok c =>
      c.table.isWellFormedIn directorySchema.typeEnv &&
      c.table.fitsWalkStack &&
      !(c.table.isWellFormedIn []) &&
      c.table.denotesMethods c.denoteFuel [dirOpenMethod, dirReadDirentsMethod, dirOnOpenMethod] &&
      (c.table.encodeBlob == c.blob) &&
      (c.libraryMethods.length == 3) &&
      (c.libraryMethods.map (fun m => (m.requestRootIdx.isSome, m.responseRootIdx.isSome)) ==
        [(true, false), (true, true), (false, true)]) &&
      c.table.minDecodeFuel.isSome &&
      (match c.table.maxStackFrames with | some d => decide (d ≤ codingMaxWalkStack) | none => false)
    | .error _ => false) = true := by
  decide

theorem composed_methods_deduplicated :
    (match compileLibrarySchema composedSchema with
    | .ok c =>
      c.table.isWellFormed &&
      c.table.fitsWalkStack &&
      c.table.denotesMethods c.denoteFuel [composedCloseMethod] &&
      (c.libraryMethods.length == 1) &&
      (c.protocolMethods.length == 2) &&
      (c.protocolMethods.map (fun m => (m.requestRootIdx, m.responseRootIdx)) ==
        [(none, some 1#32), (none, some 1#32)])
    | .error _ => false) = true := by
  decide

/-- Recursive singly-linked list fixture (`recListType`) verifying `isWellFormedIn`,
    `fitsWalkStack`, exact `minDecodeFuel = some 32`, and exact `encodeBlob` word layout
    (0 words emitted for `.ref`, back-edge word offset resolving to node 0). -/
private def recListType : FidlType :=
  .struct 16 [
    { name := "head", ty := .prim .uint64, offset := 0 },
    { name := "next", ty := .box (.ref "test.list/Node" 16 8), offset := 8 }
  ] false

theorem recListType_minDecodeFuel_and_encodeBlob :
    let env : FidlTypeEnv := [("test.list/Node", recListType)]
    let m : FidlMethod := {
      name := "SendList"
      ordinal := 0x7777#64
      strict := true
      kind := .oneWay (some recListType)
    }
    (match compileLibrarySchema {
      name := "test.list"
      protocols := [{ name := "test.list/P", methods := [m], openness := .closed }]
      types := [("test.list/Node", recListType)]
      typeEnv := env
    } with
    | .ok c =>
      c.table.isWellFormed &&
      c.table.isWellFormedIn env &&
      c.table.fitsWalkStack &&
      (c.table.minDecodeFuel == some 33) &&
      (c.blob == c.table.encodeBlob) &&
      -- Node 0: struct 16 (4 words: hdr, 1 op, offset 8, box word offset 5)
      -- Node 1: prim uint64 (1 word: OP_TRIVIAL size 8)
      -- Node 2: ref 0 "test.list/Node" 16 (0 words)
      -- Node 3: box 2 -> target word offset 0 (2 words: OP_BOX size 8, offset 0)
      (c.blob == [
        0x0010000a#32, 0x00000001#32, 0x00000008#32, 0x00000005#32,
        0x00080000#32,
        0x0008000b#32, 0x00000000#32
      ]) &&
      c.table.denotesMethods c.denoteFuel [m]
    | .error _ => false) = true := by
  decide

/-- Tightly packed resource structs (`isResource = true`) are NOT classified as trivial
    (`isTrivialNode = false`), matching `WirePredicates.isTrivialType`. -/
theorem resource_struct_not_trivial :
    let tbl : CodingTable := {
      nodes := [
        .prim .uint32,
        .struct 8 [{ offset := 0, typeIdx := 0 }, { offset := 4, typeIdx := 0 }] false,
        .struct 8 [{ offset := 0, typeIdx := 0 }, { offset := 4, typeIdx := 0 }] true
      ]
      methods := []
    }
    (tbl.isWellFormed &&
     tbl.fitsWalkStack &&
     tbl.isTrivialNode 1 &&
     !tbl.isTrivialNode 2) = true := by
  decide

/-! ### 3. Pure-Kernel Negative Rejection Theorems -/

theorem rejects_unknown_ref :
    (lowerMethodsToCodingTable [{
      name := "Bad"
      ordinal := 1#64
      strict := true
      kind := .oneWay (some (.box (.ref "Missing" 8 8)))
    }] []).isOk = false := by
  decide

theorem rejects_ref_inlineSize_mismatch :
    (lowerMethodsToCodingTable [{
      name := "BadSize"
      ordinal := 1#64
      strict := true
      kind := .oneWay (some (.box (.ref "N" 24 8)))
    }] [("N", .struct 16 [{ name := "x", ty := .prim .uint64, offset := 0 }] false)]).isOk = false := by
  decide

theorem rejects_chained_ref :
    (lowerMethodsToCodingTable [{
      name := "Chained"
      ordinal := 1#64
      strict := true
      kind := .oneWay (some (.box (.ref "A" 8 8)))
    }] [("A", .ref "B" 8 8), ("B", .struct 8 [] false)]).isOk = false := by
  decide

theorem rejects_inline_cycle :
    (lowerMethodsToCodingTable [{
      name := "Cycle"
      ordinal := 1#64
      strict := true
      kind := .oneWay (some (.struct 8 [{ name := "self", ty := .ref "S" 8 8, offset := 0 }] false))
    }] [("S", .struct 8 [{ name := "self", ty := .ref "S" 8 8, offset := 0 }] false)]).isOk = false ∧
    (({ nodes := [.struct 8 [{ offset := 0, typeIdx := 1 }] false, .ref 0 "S" 8]
        methods := [] } : CodingTable).isWellFormed = false) := by
  decide

theorem rejects_bad_strict_enum_and_bits :
    (lowerMethodsToCodingTable [{
      name := "BoolEnum"
      ordinal := 1#64
      strict := true
      kind := .oneWay (some (.strictEnum .bool [0, 1]))
    }] []).isOk = false ∧
    (lowerMethodsToCodingTable [{
      name := "OobEnum"
      ordinal := 2#64
      strict := true
      kind := .oneWay (some (.strictEnum .uint8 [0, 256]))
    }] []).isOk = false ∧
    (lowerMethodsToCodingTable [{
      name := "OobBits"
      ordinal := 3#64
      strict := true
      kind := .oneWay (some (.strictBits .uint8 0x100))
    }] []).isOk = false := by
  decide

/-- Decoupling check: a legal >100-frame deep struct/table (`4 * 32 + 4 = 132 > 100` frames)
    satisfies structural `isWellFormed = true` (and `isWellFormedIn env = true`) while
    `fitsWalkStack = false`, and `lowerMethodsToCodingTable` rejects it for `vx_fidl_walk`. -/
theorem deep_table_wellFormed_without_fitsWalkStack_and_rejected_for_walker :
    let outerTy : FidlType :=
      .struct 8 [{
        name := "s1"
        offset := 0
        ty := .struct 8 [{
          name := "s2"
          offset := 0
          ty := .struct 8 [{
            name := "s3"
            offset := 0
            ty := .struct 8 [{
              name := "next"
              offset := 0
              ty := .box (.ref "Outer" 8 8)
            }] false
          }] false
        }] false
      }] false
    let env : FidlTypeEnv := [("Outer", outerTy)]
    let m : FidlMethod := {
      name := "Deep"
      ordinal := 1#64
      strict := true
      kind := .oneWay (some outerTy)
    }
    (match lowerMethodsToCodingTableRaw [m] env with
    | .ok tbl =>
      tbl.isWellFormed &&
      tbl.isWellFormedIn env &&
      !tbl.fitsWalkStack &&
      (tbl.maxStackFrames == some 132)
    | .error _ => false) = true ∧
    (lowerMethodsToCodingTable [m] env).isOk = false := by
  decide

theorem rejects_conflicting_duplicate_ordinal :
    let m1 : FidlMethod := {
      name := "Foo", ordinal := 0x99#64, strict := true,
      kind := .oneWay (some (.struct 4 [{ name := "a", ty := .prim .uint32, offset := 0 }] false))
    }
    let m2 : FidlMethod := {
      name := "Bar", ordinal := 0x99#64, strict := true,
      kind := .oneWay (some (.struct 8 [{ name := "b", ty := .prim .uint64, offset := 0 }] false))
    }
    (compileLibrarySchema {
      name := "bad.dup"
      protocols := [
        { name := "bad.dup/P1", methods := [m1], openness := .closed },
        { name := "bad.dup/P2", methods := [m2], openness := .closed }
      ]
    }).isOk = false := by
  decide

theorem empty_library_compile_ok :
    (match compileLibrarySchema { name := "empty.lib", protocols := [] } with
    | .ok c => c.table.isWellFormed && c.table.fitsWalkStack && c.blob.isEmpty && c.libraryMethods.isEmpty
    | .error _ => false) = true := by
  decide

theorem mutual_recursion_compile_ok :
    let tyA : FidlType := .struct 8 [{ name := "b", ty := .box (.ref "B" 8 8), offset := 0 }] false
    let tyB : FidlType := .struct 8 [{ name := "a", ty := .box (.ref "A" 8 8), offset := 0 }] false
    let env : FidlTypeEnv := [("A", tyA), ("B", tyB)]
    let m : FidlMethod := {
      name := "Ping", ordinal := 0x42#64, strict := true,
      kind := .oneWay (some tyA)
    }
    (match compileLibrarySchema {
      name := "mutual.rec"
      protocols := [{ name := "mutual.rec/P", methods := [m], openness := .closed }]
      typeEnv := env
    } with
    | .ok c =>
      c.table.isWellFormedIn env &&
      c.table.fitsWalkStack &&
      !(c.table.isWellFormedIn []) &&
      c.table.denotesMethods c.denoteFuel [m]
    | .error _ => false) = true := by
  decide

theorem rejects_zero_or_duplicate_ordinal_and_bad_method_shape :
    (lowerMethodsToCodingTable [{
      name := "ZeroOrd", ordinal := 0#64, strict := true,
      kind := .oneWay none
    }] []).isOk = false ∧
    (lowerMethodsToCodingTable [
      { name := "Dup1", ordinal := 0x11#64, strict := true, kind := .oneWay none },
      { name := "Dup2", ordinal := 0x11#64, strict := true, kind := .oneWay none }
    ] []).isOk = false ∧
    (lowerMethodsToCodingTable [{
      name := "OobUnionOrd", ordinal := 0x12#64, strict := true,
      kind := .oneWay (some (.union [
        { ordinal := 0x100000000#64, name := "x", ty := .prim .uint32 }
      ] false false false))
    }] []).isOk = false ∧
    (({ nodes := [.prim .uint32]
        methods := [{
          ordinal := 0x12#64, strict := true,
          hasRequest := false, hasResponse := true,
          requestIdx := some 0, responseIdx := none
        }] } : CodingTable).isWellFormed = false) ∧
    (lowerMethodsToCodingTable [{
      name := "EmptyRef", ordinal := 0x13#64, strict := true,
      kind := .oneWay (some (.box (.ref "" 8 8)))
    }] [("", .struct 8 [{ name := "x", ty := .prim .uint64, offset := 0 }] false)]).isOk = false := by
  decide

/-! ### 4. End-to-End `IrLibrary` Compilation Fixture & Theorem -/

private def mkShape (sz al mh mool : Nat) (hasPad : Bool := false) : IrTypeShapeV2 :=
  { inlineSize := sz, alignment := al, depth := 0, maxHandles := mh,
    maxOutOfLine := mool, hasPadding := hasPad, hasFlexibleEnvelope := false }

private def sampleIrLibrary : IrLibrary :=
  let u8Ty := IrType.primitive "uint8" (mkShape 1 1 0 0)
  let u32Ty := IrType.primitive "uint32" (mkShape 4 4 0 0)
  let strTy := IrType.string (some 16) false (mkShape 16 8 0 16)
  let hTy := IrType.handle "channel" 4 0x80000000 false (mkShape 4 4 1 0)
  let reqShape := mkShape 24 8 1 16 true
  let reqStruct : IrStruct := {
    name := "test.ir/OpenReq"
    members := [
      { name := "tag", type := u8Ty, fieldShape := { offset := 0, padding := 3 } },
      { name := "ch", type := hTy, fieldShape := { offset := 4, padding := 0 } },
      { name := "name", type := strTy, fieldShape := { offset := 8, padding := 0 } }
    ]
    resource := true
    isAnonymous := false
    shape := reqShape
  }
  let respShape := mkShape 4 4 0 0 false
  let respStruct : IrStruct := {
    name := "test.ir/OpenResp"
    members := [{ name := "code", type := u32Ty, fieldShape := { offset := 0, padding := 0 } }]
    resource := false
    isAnonymous := false
    shape := respShape
  }
  { name := "test.ir"
    structs := [reqStruct, respStruct]
    tables := []
    unions := []
    enums := []
    bits := []
    protocols := [{
      name := "test.ir/Service"
      openness := "closed"
      methods := [{ (default : IrMethod) with
        name := "Open"
        ordinal := 0x0102030405060708
        strict := true
        hasRequest := true
        hasResponse := true
        requestPayload := some (.identifier "test.ir/OpenReq" false reqShape)
        responsePayload := some (.identifier "test.ir/OpenResp" false respShape)
      }]
    }] }

theorem ir_library_compile_ok :
    (match compileIrLibrary sampleIrLibrary with
    | .ok c =>
      c.table.isWellFormed &&
      (c.libraryMethods.length == 1) &&
      (c.blob == c.table.encodeBlob) &&
      c.libraryMethods.all (fun m => m.requestRootIdx.isSome && m.responseRootIdx.isSome) &&
      (c.compiledTypes.map (·.typeName) == ["test.ir/OpenResp"]) &&
      denotesCompiledTypes c.typeDenoteFuel c.table c.compiledTypes
    | .error _ => false) = true := by
  decide

/-- Data-only library with persistable non-resource `struct`, `table`, and non-nullable `union`
    compiles non-empty `CODING_TABLE` roots while filtering out resource structs/tables/unions
    and nullable unions, and gracefully skipping `LargeArrays` (`inlineSize ≥ 2^16`). -/
theorem persistable_types_and_large_arrays_skip_ok :
    let valStruct : FidlType := .struct 8 [
      { name := "ok", ty := .prim .bool, offset := 0 },
      { name := "cnt", ty := .prim .uint32, offset := 4 }
    ] false
    let valTable : FidlType := .table [{ ordinal := 1, name := "s", ty := .string (some 16) false }] false
    let valUnion : FidlType := .union [{ ordinal := 1#64, name := "v", ty := .prim .uint64 }] true false false
    let resStruct : FidlType := .struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] true
    let resTable : FidlType := .table [{ ordinal := 1, name := "s", ty := .prim .uint32 }] true
    let nullUnion : FidlType := .union [{ ordinal := 1#64, name := "v", ty := .prim .uint32 }] true true false
    let hStruct : FidlType := .struct 4 [
      { name := "h", ty := .handle { objType := 4#32, rights := 0x80000000#32, nullable := false }, offset := 0 }
    ] true
    let largeArrays : FidlType := .struct 648 [
      { name := "nested", offset := 0,
        ty := .vector (.array (.array (.string none false) 100) 200) none false }
    ] false
    let schema : LibrarySchema := {
      name := "test.persist.roots"
      protocols := []
      types := [
        ("test.persist.roots/ValStruct", valStruct),
        ("test.persist.roots/ValTable", valTable),
        ("test.persist.roots/ValUnion", valUnion),
        ("test.persist.roots/ResStruct", resStruct),
        ("test.persist.roots/ResTable", resTable),
        ("test.persist.roots/NullUnion", nullUnion),
        ("test.persist.roots/HandleStruct", hStruct),
        ("test.persist.roots/LargeArrays", largeArrays)
      ]
    }
    (match compileLibrarySchema schema with
    | .ok c =>
      c.table.isWellFormed &&
      c.table.fitsWalkStack &&
      !c.blob.isEmpty &&
      (c.compiledTypes.map (·.typeName) == [
        "test.persist.roots/ValStruct",
        "test.persist.roots/ValTable",
        "test.persist.roots/ValUnion"
      ]) &&
      denotesCompiledTypes c.typeDenoteFuel c.table c.compiledTypes
    | .error _ => false) = true := by
  decide

/-- Resource `table` and `union` method payloads preserve `isResource = true` across
    `CodingNode` lowering and `CodingTable.denotesMethods`. -/
theorem resource_table_and_union_payloads_denote :
    let hSpec : FidlHandleSpec := { objType := 4#32, rights := 0x80000000#32, nullable := false }
    let resTbl : FidlType := .table [{ ordinal := 1, name := "h", ty := .handle hSpec }] true
    let resUni : FidlType := .union [{ ordinal := 1#64, name := "h", ty := .handle hSpec }] true false true
    let m : FidlMethod := {
      name := "SendRes"
      ordinal := 0x123456789abcdef0#64
      strict := true
      kind := .twoWay (some resTbl) (some resUni)
    }
    let schema : LibrarySchema := {
      name := "test.res.nodes"
      protocols := [{ name := "test.res.nodes/P", methods := [m], openness := .closed }]
      types := [("test.res.nodes/ResTbl", resTbl), ("test.res.nodes/ResUni", resUni)]
    }
    (match compileLibrarySchema schema with
    | .ok c =>
      c.table.isWellFormed &&
      c.table.denotesMethods c.denoteFuel [m] &&
      c.compiledTypes.isEmpty
    | .error _ => false) = true := by
  decide

/-- An unused recursive named type exceeding `WalkStack <= 100` in `LibrarySchema.types`
    is isolated from `baseTbl` and skipped gracefully without aborting protocol compilation
    or dropping valid sibling persistable types. -/
theorem deep_unused_persist_type_isolated_from_protocol :
    let deepOuter : FidlType :=
      .struct 8 [{
        name := "s1", offset := 0,
        ty := .struct 8 [{
          name := "s2", offset := 0,
          ty := .struct 8 [{
            name := "s3", offset := 0,
            ty := .struct 8 [{
              name := "next", offset := 0,
              ty := .box (.ref "test.isolated/DeepOuter" 8 8)
            }] false
          }] false
        }] false
      }] false
    let valStruct : FidlType := .struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] false
    let schema : LibrarySchema := {
      name := "test.isolated"
      protocols := [{ name := "test.isolated/Echo", methods := [echoMethod], openness := .closed }]
      types := [
        ("test.isolated/DeepOuter", deepOuter),
        ("test.isolated/ValStruct", valStruct)
      ]
      typeEnv := [("test.isolated/DeepOuter", deepOuter)]
    }
    (match compileLibrarySchema schema with
    | .ok c =>
      c.table.isWellFormedIn schema.typeEnv &&
      c.table.fitsWalkStack &&
      c.table.denotesMethods c.denoteFuel [echoMethod] &&
      (c.libraryMethods.length == 1) &&
      (c.compiledTypes.map (·.typeName) == ["test.isolated/ValStruct"]) &&
      denotesCompiledTypes c.typeDenoteFuel c.table c.compiledTypes &&
      c.typeEnv.isEmpty
    | .error _ => false) = true := by
  decide

/-! ### 5. IO Golden & Opcode-Coverage Tests -/

private def assertStrEq (label actual expected : String) : IO Unit := do
  if actual != expected then
    throw <| IO.userError
      s!"FAIL [{label}]\n--- actual ---\n{actual}\n--- expected ---\n{expected}\n--- end ---"

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

private def countOccurrences (haystack needle : String) : Nat :=
  (haystack.splitOn needle).length - 1

private def expectedEchoRust : String :=
  String.intercalate "\n"
    [ "//! Compact table-driven FIDL v2 validator for `fidl.examples.routing.echo`.",
      "//!",
      "//! GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT.",
      "#![no_std]",
      "#![forbid(unsafe_code)]",
      "",
      "use vx_fidl_walk::validate_transactional;",
      "use vx_zx::HandleInfo;",
      "",
      "/// Compact relocation-free FIDL v2 coding table words for `fidl.examples.routing.echo` (6 words).",
      "const CODING_TABLE_WORDS: [u32; 6] =",
      "    [0x00100106, 0x00000020, 0x0010000a, 0x00000001, 0x00000000, 0x00000000];",
      "",
      "/// Local-linkage `.rodata` copy of `CODING_TABLE` so PIC validators address it via",
      "/// direct `ADRP+ADD` rather than a GOT indirection (`R_AARCH64_ADR_GOT_PAGE`).",
      "static CODING_TABLE_DATA: [u32; 6] = CODING_TABLE_WORDS;",
      "",
      "/// Compact relocation-free FIDL v2 coding table for `fidl.examples.routing.echo` (6 words).",
      "/// Matches `Sdk.Vx.Specs.Fidl.CodingTable.encodeBlob` 1-to-1.",
      "pub static CODING_TABLE: [u32; 6] = CODING_TABLE_WORDS;",
      "",
      "/// FIDL method ordinal for `Echo.EchoString`.",
      "pub const ECHO_ECHO_STRING_ORDINAL: u64 = 0x563963c81749b218;",
      "",
      "/// Coding-table root word offset for `Echo.EchoString` request payload.",
      "pub const ECHO_ECHO_STRING_REQ_ROOT: Option<u32> = Some(2);",
      "",
      "/// Validate a transactional `Echo.EchoString` request message.",
      "#[curry::verified]",
      "pub fn validate_echo_echo_string_request(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {",
      "    validate_transactional(",
      "        &CODING_TABLE_DATA,",
      "        ECHO_ECHO_STRING_REQ_ROOT,",
      "        true,",
      "        false,",
      "        ECHO_ECHO_STRING_ORDINAL,",
      "        bytes,",
      "        handles,",
      "    )",
      "}",
      "",
      "/// Coding-table root word offset for `Echo.EchoString` response payload.",
      "pub const ECHO_ECHO_STRING_RESP_ROOT: Option<u32> = Some(2);",
      "",
      "/// Validate a transactional `Echo.EchoString` response message.",
      "#[curry::verified]",
      "pub fn validate_echo_echo_string_response(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {",
      "    validate_transactional(",
      "        &CODING_TABLE_DATA,",
      "        ECHO_ECHO_STRING_RESP_ROOT,",
      "        true,",
      "        false,",
      "        ECHO_ECHO_STRING_ORDINAL,",
      "        bytes,",
      "        handles,",
      "    )",
      "}",
      "",
      "/// Validate any FIDL v2 request message for `fidl.examples.routing.echo` by header ordinal.",
      "#[curry::verified]",
      "pub fn validate_request(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {",
      "    let ord_slice = bytes.get(8..16)?;",
      "    let ord_chunk = ord_slice.first_chunk::<8>()?;",
      "    match u64::from_le_bytes(*ord_chunk) {",
      "        ECHO_ECHO_STRING_ORDINAL => validate_echo_echo_string_request(bytes, handles),",
      "        _ => None,",
      "    }",
      "}",
      "",
      "/// Validate any FIDL v2 response/event message for `fidl.examples.routing.echo` by header ordinal.",
      "#[curry::verified]",
      "pub fn validate_response(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {",
      "    let ord_slice = bytes.get(8..16)?;",
      "    let ord_chunk = ord_slice.first_chunk::<8>()?;",
      "    match u64::from_le_bytes(*ord_chunk) {",
      "        ECHO_ECHO_STRING_ORDINAL => validate_echo_echo_string_response(bytes, handles),",
      "        _ => None,",
      "    }",
      "}" ] ++ "\n"

private def expectedEchoLeanExternalSchema : String :=
  String.intercalate "\n"
    [ "/-",
      "Generated FIDL v2 coding table and denotation witnesses for `fidl.examples.routing.echo`.",
      "",
      "GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT.",
      "-/",
      "import sdk.vx.tcb.fidl.Wire",
      "import sdk.vx.tcb.fidl.Schema",
      "import tools.fidl.fidlgen_curry.codegen.coding_table.CodingTable",
      "import sdk.fidl.fidl.examples.routing.echo.specs.schema.Schema",
      "",
      "namespace FidlGen.Echo.Table",
      "",
      "open Sdk.Vx.Tcb.Fidl.Wire Sdk.Vx.Tcb.Fidl.Schema FidlgenCurry.Codegen.CodingTable",
      "",
      "/-! ### Coding Table -/",
      "",
      "/-- Compiled FIDL v2 coding table for `fidl.examples.routing.echo`. -/",
      "def codingTable : CodingTable :=",
      "  {",
      "    nodes := [.string (some 32) true, .struct 16 [{ offset := 0, typeIdx := 0 }] false],",
      "    methods :=",
      "      [",
      "        {",
      "          ordinal := 0x563963c81749b218#64,",
      "          strict := true,",
      "          hasRequest := true,",
      "          hasResponse := true,",
      "          requestIdx := some 1,",
      "          responseIdx := some 1",
      "        }",
      "      ]",
      "  }",
      "",
      "/-! ### Static Well-Formedness & Denotation Witnesses -/",
      "",
      "/-- Static well-formedness (bounds, layouts, inline acyclicity, and ref targets). -/",
      "theorem table_wellFormed : codingTable.WellFormed := by decide",
      "",
      "/-- Denotation of `codingTable` matches the trusted FIDL schema methods. -/",
      "theorem table_denote : codingTable.denotesMethods 2 EchoSchema.allMethods = true := by decide",
      "",
      "/-- Flat `6`-word `[u32]` blob matching Rust `CODING_TABLE`. -/",
      "def codingBlob : CodingBlob := [0x100106#32, 0x20#32, 0x10000a#32, 0x1#32, 0x0#32, 0x0#32]",
      "",
      "/-- `codingTable.encodeBlob` matches the emitted `CODING_TABLE` words exactly. -/",
      "theorem codingBlob_eq : codingTable.encodeBlob = codingBlob := by decide",
      "",
      "/-- Per-method `(ordinal, twoWay, flexible, requestRoot, responseRoot)` word offsets matching Rust constants. -/",
      "def codingMethodRoots : List CodingMethodRootSummary :=",
      "  [",
      "    {",
      "      ordinal := 0x563963c81749b218#64,",
      "      twoWay := true,",
      "      flexible := false,",
      "      hasRequest := true,",
      "      hasResponse := true,",
      "      requestRoot := some 0x2#32,",
      "      responseRoot := some 0x2#32",
      "    }",
      "  ]",
      "",
      "/-- `codingTable.methodRootSummaries` matches the emitted Rust method ordinals and root word offsets. -/",
      "theorem codingMethodRoots_eq : codingTable.methodRootSummaries = codingMethodRoots := by decide",
      "",
      "private def codingTypeRootEntries : List CodingTypeRootEntry := []",
      "",
      "/-- Per-type `<TYPE>_CODING_ROOT_IDX` word offsets matching Rust constants. -/",
      "def codingTypeRoots : List CodingTypeRootSummary := []",
      "",
      "/-- `codingTable.typeRootSummaries` matches the emitted Rust `<TYPE>_CODING_ROOT_IDX` constants. -/",
      "theorem codingTypeRoots_eq :",
      "    codingTable.typeRootSummaries codingTypeRootEntries = some codingTypeRoots :=",
      "  by decide",
      "",
      "end FidlGen.Echo.Table" ] ++ "\n"

/-- Collect the header opcodes (`word & 0xff`) emitted for every concrete (non-`.ref`) node
    in `tbl`. -/
private def emittedNodeOpcodes (tbl : CodingTable) : List Nat :=
  let offsets := tbl.nodeWordOffsets
  (List.range tbl.nodes.length).filterMap (fun idx =>
    match tbl.encodeNodeAt offsets idx with
    | hdr :: _ => some (hdr.toNat % 256)
    | [] => none)

private def testEchoGolden : IO Unit := do
  assertStrEq "names.reqRoot"
    (reqRootConstName "fidl.examples.routing.echo/Echo" "EchoString")
    "ECHO_ECHO_STRING_REQ_ROOT"
  assertStrEq "names.respRoot"
    (respRootConstName "fidl.examples.routing.echo/Echo" "EchoString")
    "ECHO_ECHO_STRING_RESP_ROOT"
  assertStrEq "names.reqFn"
    (validateMethodReqFnName "fidl.examples.routing.echo/Echo" "EchoString")
    "validate_echo_echo_string_request"
  assertStrEq "names.respFn"
    (validateMethodRespFnName "fidl.examples.routing.echo/Echo" "EchoString")
    "validate_echo_echo_string_response"
  let compiled ← match compileLibrarySchema echoSchema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"echo compile failed: {e}"
  let rustOut := renderRustCodingTable compiled
  assertStrEq "echo.rust.golden" rustOut expectedEchoRust

  let leanExt := renderLeanCodingTable compiled {
    namespaceName := "FidlGen.Echo.Table"
    schemaImport := some "sdk.fidl.fidl.examples.routing.echo.specs.schema.Schema"
    expectedMethodsExpr := some "EchoSchema.allMethods"
  }
  assertStrEq "echo.lean.external_schema.golden" leanExt expectedEchoLeanExternalSchema

  let leanSelf := renderLeanCodingTable compiled {
    namespaceName := "FidlGen.Echo.SelfContained"
  }
  assertTrue "echo.lean.self.expectedMethods" (containsSubstr leanSelf "def expectedMethods : List FidlMethod")
  assertTrue "echo.lean.self.methodKind" (containsSubstr leanSelf "kind :=")
  assertTrue "echo.lean.self.twoWay" (containsSubstr leanSelf ".twoWay")
  assertTrue "echo.lean.self.wellFormed"
    (containsSubstr leanSelf "theorem table_wellFormed : codingTable.WellFormed := by decide")
  assertTrue "echo.lean.self.denote"
    (containsSubstr leanSelf "theorem table_denote : codingTable.denotesMethods 2 expectedMethods = true := by decide")
  assertTrue "echo.lean.self.blobEq"
    (containsSubstr leanSelf "theorem codingBlob_eq : codingTable.encodeBlob = codingBlob := by decide")

private def testDirectoryAll14Opcodes : IO Unit := do
  let compiled ← match compileLibrarySchema directorySchema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"directory compile failed: {e}"

  -- Verify all 14 `vx_fidl_walk` opcodes (0..13) are emitted!
  let ops := emittedNodeOpcodes compiled.table
  for op in List.range 14 do
    assertTrue s!"directory.opcode_{op}_present" (ops.contains op)

  -- Verify struct gap & tail zero-padding ops (`STRUCT_OP_PAD_BIT`) and dense `TYPE_UNKNOWN` gaps.
  let hasPadOp := compiled.blob.any (fun w => (w &&& codingStructOpPadBit) != 0#32 && w != codingTypeUnknown)
  let hasTypeUnknown := compiled.blob.any (fun w => w == codingTypeUnknown)
  assertTrue "directory.has_struct_pad_op" hasPadOp
  assertTrue "directory.has_type_unknown_gap" hasTypeUnknown

  -- Verify `.ref` node emits 0 words and resolves to its concrete `DirNode` word offset.
  let refIndices := (List.range compiled.table.nodes.length).filter (fun idx =>
    match compiled.table.nodes[idx]? with | some (.ref _ _ _) => true | _ => false)
  assertTrue "directory.has_ref_node" (!refIndices.isEmpty)
  for rIdx in refIndices do
    assertTrue "directory.ref_zero_words" (compiled.table.encodedNodeLen rIdx == 0)
    match compiled.table.nodes[rIdx]? with
    | some (.ref targetIdx _ _) =>
      assertTrue "directory.ref_resolves_to_target"
        (compiled.table.nodeWordOffset rIdx == compiled.table.nodeWordOffset targetIdx)
    | _ => pure ()

  -- Verify Rust output covers all methods, directions, constants, and `vx_fidl_walk` call.
  let rustOut := renderRustCodingTable compiled
  assertTrue "directory.rust.use_walk" (containsSubstr rustOut "use vx_fidl_walk::validate_transactional;")
  assertTrue "directory.rust.use_handle" (containsSubstr rustOut "use vx_zx::HandleInfo;")
  assertTrue "directory.rust.static_table" (containsSubstr rustOut "pub static CODING_TABLE: [u32;")
  assertTrue "directory.rust.open_req_root" (containsSubstr rustOut "pub const DIRECTORY_OPEN_REQ_ROOT: Option<u32> = Some(")
  assertTrue "directory.rust.open_no_resp_root" (!containsSubstr rustOut "DIRECTORY_OPEN_RESP_ROOT")
  assertTrue "directory.rust.read_req_root" (containsSubstr rustOut "pub const DIRECTORY_READ_DIRENTS_REQ_ROOT: Option<u32> = Some(")
  assertTrue "directory.rust.read_resp_root" (containsSubstr rustOut "pub const DIRECTORY_READ_DIRENTS_RESP_ROOT: Option<u32> = Some(")
  assertTrue "directory.rust.on_open_no_req_root" (!containsSubstr rustOut "DIRECTORY_ON_OPEN_REQ_ROOT")
  assertTrue "directory.rust.on_open_resp_root" (containsSubstr rustOut "pub const DIRECTORY_ON_OPEN_RESP_ROOT: Option<u32> = Some(")
  assertTrue "directory.rust.validate_request" (containsSubstr rustOut "pub fn validate_request(")
  assertTrue "directory.rust.validate_response" (containsSubstr rustOut "pub fn validate_response(")

  -- Verify Lean output covers `codingTable`, `expectedTypeEnv`, `table_wellFormed`, `table_denote`, and `.ref`.
  let leanOut := renderLeanCodingTable compiled { namespaceName := "FidlGen.FuchsiaIo.Table" }
  assertTrue "directory.lean.codingTable" (containsSubstr leanOut "def codingTable : CodingTable")
  assertTrue "directory.lean.typeEnv" (containsSubstr leanOut "def expectedTypeEnv : FidlTypeEnv")
  assertTrue "directory.lean.ref_node" (containsSubstr leanOut ".ref 0 \"fuchsia.io/DirNode\" 16")
  assertTrue "directory.lean.handle_objType_bv" (containsSubstr leanOut "objType := 4#32")
  assertTrue "directory.lean.handle_rights_bv" (containsSubstr leanOut "rights := 0x80000000#32")
  assertTrue "directory.lean.union_ord_bv64" (containsSubstr leanOut "ordinal := 1#64")
  assertTrue "directory.lean.wellFormed"
    (containsSubstr leanOut "theorem table_wellFormed : codingTable.WellFormed expectedTypeEnv := by decide")
  assertTrue "directory.lean.denote"
    (containsSubstr leanOut "theorem table_denote : codingTable.denotesMethods")

private def testComposedMethodsRust : IO Unit := do
  let compiled ← match compileLibrarySchema composedSchema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"composed compile failed: {e}"
  let rustOut := renderRustCodingTable compiled
  -- Both protocols get their own constants & per-method wrappers.
  assertTrue "composed.rust.node_req_none"
    (containsSubstr rustOut "pub const NODE_CLOSE_REQ_ROOT: Option<u32> = None;")
  assertTrue "composed.rust.file_req_none"
    (containsSubstr rustOut "pub const FILE_CLOSE_REQ_ROOT: Option<u32> = None;")
  assertTrue "composed.rust.node_resp_some"
    (containsSubstr rustOut "pub const NODE_CLOSE_RESP_ROOT: Option<u32> = Some(1);")
  assertTrue "composed.rust.file_resp_some"
    (containsSubstr rustOut "pub const FILE_CLOSE_RESP_ROOT: Option<u32> = Some(1);")
  -- Library-wide `validate_request` / `validate_response` each dispatch the ordinal ONCE.
  assertTrue "composed.rust.single_req_arm"
    (countOccurrences rustOut "=> validate_node_close_request(bytes, handles)," == 1)
  assertTrue "composed.rust.no_dup_file_req_arm"
    (countOccurrences rustOut "=> validate_file_close_request(bytes, handles)," == 0)

private def testIrLibraryEmit : IO Unit := do
  let compiled ← match compileIrLibrary sampleIrLibrary with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"ir compile failed: {e}"
  let rustOut := renderRustCodingTable compiled
  assertTrue "ir.rust.service_open_req"
    (containsSubstr rustOut "pub fn validate_service_open_request(")
  assertTrue "ir.rust.service_open_resp"
    (containsSubstr rustOut "pub fn validate_service_open_response(")
  -- Persistable non-resource `OpenResp` gets a root index constant while resource `OpenReq` does not.
  assertTrue "ir.rust.open_resp_root_const"
    (containsSubstr rustOut "pub const OPEN_RESP_CODING_ROOT_IDX: u32 =")
  assertTrue "ir.rust.no_open_req_root_const"
    (!containsSubstr rustOut "OPEN_REQ_CODING_ROOT_IDX")
  -- Gap padding (offset 1, len 3) in OpenReq must appear as `0x80000001, 0x00000003`.
  assertTrue "ir.rust.gap_pad_word" (containsSubstr rustOut "0x80000001")
  let leanOut := renderLeanCodingTable compiled {
    namespaceName := "FidlGen.TestIr.Table"
    expectedTypesExpr := some "TestIrSchema.types"
  }
  assertTrue "ir.lean.wellFormed"
    (containsSubstr leanOut "theorem table_wellFormed : codingTable.WellFormed := by decide")
  assertTrue "ir.lean.open_resp_type_root"
    (containsSubstr leanOut "constName := \"OPEN_RESP_CODING_ROOT_IDX\"")
  assertTrue "ir.lean.open_resp_type_name"
    (containsSubstr leanOut "typeName := \"test.ir/OpenResp\"")
  assertTrue "ir.lean.type_roots_eq"
    (containsSubstr leanOut "theorem codingTypeRoots_eq")
  assertTrue "ir.lean.type_roots_denote"
    (containsSubstr leanOut "theorem codingTypeRoots_denote")
  -- Negative check: swapping two types' nodes/roots fails `denotesTypeRoots`.
  let swapSchema : LibrarySchema := {
    name := "test.swap"
    protocols := []
    types := [
      ("test.swap/A", .struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] false),
      ("test.swap/B", .struct 8 [{ name := "y", ty := .prim .uint64, offset := 0 }] false)
    ]
  }
  let swapCompiled ← match compileLibrarySchema swapSchema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"swap compile failed: {e}"
  match swapCompiled.compiledTypes with
  | [ctA, ctB] =>
    let goodEntries : List CodingTypeRootEntry := [
      { constName := codingTypeRootConstName ctA.typeName, typeName := ctA.typeName, nodeIdx := ctA.nodeIdx },
      { constName := codingTypeRootConstName ctB.typeName, typeName := ctB.typeName, nodeIdx := ctB.nodeIdx }
    ]
    let swappedNodeEntries : List CodingTypeRootEntry := [
      { constName := codingTypeRootConstName ctA.typeName, typeName := ctA.typeName, nodeIdx := ctB.nodeIdx },
      { constName := codingTypeRootConstName ctB.typeName, typeName := ctB.typeName, nodeIdx := ctA.nodeIdx }
    ]
    let swappedConstEntries : List CodingTypeRootEntry := [
      { constName := codingTypeRootConstName ctB.typeName, typeName := ctA.typeName, nodeIdx := ctA.nodeIdx },
      { constName := codingTypeRootConstName ctA.typeName, typeName := ctB.typeName, nodeIdx := ctB.nodeIdx }
    ]
    assertTrue "swap.good_denotes_type_roots"
      (swapCompiled.table.denotesTypeRoots swapCompiled.typeDenoteFuel goodEntries swapSchema.types)
    assertTrue "swap.swapped_nodes_rejected"
      (!swapCompiled.table.denotesTypeRoots swapCompiled.typeDenoteFuel swappedNodeEntries swapSchema.types)
    assertTrue "swap.swapped_consts_rejected"
      (!swapCompiled.table.denotesTypeRoots swapCompiled.typeDenoteFuel swappedConstEntries swapSchema.types)
  | _ => throw <| IO.userError "swap: expected 2 compiledTypes"

private def testLargeChunkedEmit : IO Unit := do
  let ms := (List.range 60).map (fun i =>
    { name := s!"Op{i}"
      ordinal := BitVec.ofNat 64 (0x1000 + i)
      strict := true
      kind := .oneWay (some (.strictEnum .uint32 [i, i + 1, i + 2])) : FidlMethod })
  let schema : LibrarySchema := {
    name := "test.large_chunked"
    protocols := [{ name := "test.large_chunked/Big", methods := ms, openness := .closed }]
  }
  let compiled ← match compileLibrarySchema schema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"large schema compile failed: {e}"
  let cfg : EmitLeanTableConfig := { namespaceName := "FidlGen.LargeChunked.Table" }
  let leanOut := renderLeanCodingTable compiled cfg
  let syms := leanCodingTableExportedSymbols compiled cfg
  assertTrue "large.chunked_nodes" (containsSubstr leanOut "private def codingNodes_chunk_0")
  assertTrue "large.chunked_methods" (containsSubstr leanOut "private def codingMethods_chunk_0")
  assertTrue "large.chunked_blob" (containsSubstr leanOut "private def codingBlob_chunk_0")
  assertTrue "large.no_maxRecDepth" (!containsSubstr leanOut "maxRecDepth")
  assertTrue "large.no_native_decide" (!containsSubstr leanOut "native_decide")
  assertTrue "large.no_bv_decide" (!containsSubstr leanOut "bv_decide")
  let expectedSyms : List String := [
    "FidlGen.LargeChunked.Table.codingTable",
    "FidlGen.LargeChunked.Table.expectedMethods",
    "FidlGen.LargeChunked.Table.table_wellFormed",
    "FidlGen.LargeChunked.Table.table_denote",
    "FidlGen.LargeChunked.Table.codingBlob",
    "FidlGen.LargeChunked.Table.codingBlob_eq",
    "FidlGen.LargeChunked.Table.codingMethodRoots",
    "FidlGen.LargeChunked.Table.codingMethodRoots_eq",
    "FidlGen.LargeChunked.Table.codingTypeRoots",
    "FidlGen.LargeChunked.Table.codingTypeRoots_eq"
  ]
  assertTrue "large.exported_symbols_exact" (syms == expectedSyms)

  -- External-schema mode (`expectedMethodsExpr := some _`) keeps `table_denote` chunked.
  let cfgExt : EmitLeanTableConfig := {
    namespaceName := "FidlGen.LargeChunked.ExtTable"
    schemaImport := some "ext.Schema"
    expectedMethodsExpr := some "ExtSchema.allMethods"
  }
  let leanExtOut := renderLeanCodingTable compiled cfgExt
  let extSyms := leanCodingTableExportedSymbols compiled cfgExt
  assertTrue "large_ext.target_def"
    (containsSubstr leanExtOut "private def expectedMethodsTarget : List FidlMethod := ExtSchema.allMethods")
  assertTrue "large_ext.chunked_denote_0"
    (containsSubstr leanExtOut "private theorem table_denote_chunk_0")
  assertTrue "large_ext.suffix_split_helper"
    (containsSubstr leanExtOut "private theorem denotesMethodSlice_suffix_split")
  assertTrue "large_ext.not_monolithic_decide"
    (!containsSubstr leanExtOut "ExtSchema.allMethods = true := by decide")
  let expectedExtSyms : List String := [
    "FidlGen.LargeChunked.ExtTable.codingTable",
    "FidlGen.LargeChunked.ExtTable.table_wellFormed",
    "FidlGen.LargeChunked.ExtTable.table_denote",
    "FidlGen.LargeChunked.ExtTable.codingBlob",
    "FidlGen.LargeChunked.ExtTable.codingBlob_eq",
    "FidlGen.LargeChunked.ExtTable.codingMethodRoots",
    "FidlGen.LargeChunked.ExtTable.codingMethodRoots_eq",
    "FidlGen.LargeChunked.ExtTable.codingTypeRoots",
    "FidlGen.LargeChunked.ExtTable.codingTypeRoots_eq"
  ]
  assertTrue "large_ext.exported_symbols_exact" (extSyms == expectedExtSyms)

  -- Large recursive `typeEnv` (`> 16` entries) chunks both `expectedTypeEnv` and `RefEnvConsistent`.
  let recEntries : FidlTypeEnv := (List.range 20).map (fun i =>
    let rName := s!"test.large_rec/Node{i}"
    (rName, FidlType.struct 16 [
      { name := "id", ty := .prim .uint64, offset := 0 },
      { name := "next", ty := .box (.ref rName 16 8), offset := 8 }
    ] false))
  let recMethods : List FidlMethod := (List.range 20).map (fun i =>
    { name := s!"GetNode{i}"
      ordinal := BitVec.ofNat 64 (0x2000 + i)
      strict := true
      kind := .oneWay (some (.box (.ref s!"test.large_rec/Node{i}" 16 8))) })
  let recCompiled ← match compileLibrarySchema {
    name := "test.large_rec"
    protocols := [{ name := "test.large_rec/Tree", methods := recMethods, openness := .closed }]
    typeEnv := recEntries
  } with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"large recursive schema compile failed: {e}"
  let cfgRec : EmitLeanTableConfig := {
    namespaceName := "FidlGen.LargeRec.Table"
    expectedMethodsExpr := some "LargeRecSchema.allMethods"
  }
  let leanRecOut := renderLeanCodingTable recCompiled cfgRec
  assertTrue "large_rec.chunked_typeEnv"
    (containsSubstr leanRecOut "private def expectedTypeEnv_chunk_0 : FidlTypeEnv")
  assertTrue "large_rec.chunked_refEnv"
    (containsSubstr leanRecOut "private theorem refEnv_chunk_0")
  assertTrue "large_rec.refEnv_all"
    (containsSubstr leanRecOut "private theorem refEnvConsistent_all")
  assertTrue "large_rec.wf_uses_refEnv_all"
    (containsSubstr leanRecOut "exact ⟨by decide, refEnvConsistent_all⟩")

  -- Resource table/union `CodingNode` literals emit trailing `true` flag in Lean output.
  let hSpec : FidlHandleSpec := { objType := 4#32, rights := 0x80000000#32, nullable := false }
  let resCompiled ← match compileLibrarySchema {
    name := "test.res.emit"
    protocols := [{
      name := "test.res.emit/P"
      openness := .closed
      methods := [{
        name := "M", ordinal := 0x9999#64, strict := true,
        kind := .twoWay
          (some (.table [{ ordinal := 1, name := "h", ty := .handle hSpec }] true))
          (some (.union [{ ordinal := 1#64, name := "h", ty := .handle hSpec }] true false true))
      }]
    }]
  } with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"resource schema compile failed: {e}"
  let resLeanOut := renderLeanCodingTable resCompiled { namespaceName := "FidlGen.ResEmit.Table" }
  assertTrue "res_emit.table_true"
    (containsSubstr resLeanOut ".table [{ ordinal := 1, typeIdx := 0 }] true")
  assertTrue "res_emit.union_true"
    (containsSubstr resLeanOut ".union [{ ordinal := 1, typeIdx := 0 }] true false true")

/-! ### 6. End-to-End Rendered Rust `[u32; N]` vs. Rendered Lean `codingBlob` Word Parity -/

private def trimStr (s : String) : String :=
  String.ofList (((s.toList.dropWhile Char.isWhitespace).reverse.dropWhile Char.isWhitespace).reverse)

private def stripSuffixChars (cs suffix : List Char) : List Char :=
  let n := suffix.length
  if cs.length ≥ n && cs.drop (cs.length - n) == suffix then
    cs.take (cs.length - n)
  else
    cs

private def hexDigitVal? (c : Char) : Option Nat :=
  if '0'.toNat ≤ c.toNat && c.toNat ≤ '9'.toNat then
    some (c.toNat - '0'.toNat)
  else if 'a'.toNat ≤ c.toNat && c.toNat ≤ 'f'.toNat then
    some (10 + (c.toNat - 'a'.toNat))
  else if 'A'.toNat ≤ c.toNat && c.toNat ≤ 'F'.toNat then
    some (10 + (c.toNat - 'A'.toNat))
  else
    none

private def parseHexCharsAux (acc : Nat) : List Char → Option Nat
  | [] => some acc
  | c :: cs =>
    match hexDigitVal? c with
    | some d => parseHexCharsAux (acc * 16 + d) cs
    | none => none

private def parseDecCharsAux (acc : Nat) : List Char → Option Nat
  | [] => some acc
  | c :: cs =>
    if '0'.toNat ≤ c.toNat && c.toNat ≤ '9'.toNat then
      parseDecCharsAux (acc * 10 + (c.toNat - '0'.toNat)) cs
    else
      none

private def parseDecNat? (s : String) : Option Nat :=
  match (trimStr s).toList.filter (· != '_') with
  | [] => none
  | cs => parseDecCharsAux 0 cs

private def parseCodingWordToken? (raw : String) : Option CodingWord :=
  let cs0 := (trimStr raw).toList.filter (· != '_')
  let cs1 := stripSuffixChars cs0 ['#', '3', '2']
  let cs2 := stripSuffixChars cs1 ['u', '3', '2']
  let valOpt : Option Nat :=
    match cs2 with
    | '0' :: 'x' :: hexCs | '0' :: 'X' :: hexCs =>
      if hexCs.isEmpty then none else parseHexCharsAux 0 hexCs
    | [] => none
    | decCs => parseDecCharsAux 0 decCs
  match valOpt with
  | some n => if n < 2 ^ 32 then some (BitVec.ofNat 32 n) else none
  | none => none

private def parseWordTokensGo : List String → Except String CodingBlob
  | [] => Except.ok []
  | [last] =>
    let t := trimStr last
    if t.isEmpty then Except.ok []
    else
      match parseCodingWordToken? t with
      | some w => Except.ok [w]
      | none => Except.error s!"invalid u32 word token '{t}'"
  | tok :: rest =>
    let t := trimStr tok
    match parseCodingWordToken? t with
    | none => Except.error s!"invalid u32 word token '{t}'"
    | some w =>
      match parseWordTokensGo rest with
      | Except.ok ws => Except.ok (w :: ws)
      | Except.error e => Except.error e

private def parseBracketedWordList (src : String) : Except String CodingBlob :=
  let fromOpen := src.toList.dropWhile (· != '[')
  if fromOpen.isEmpty then
    Except.error "missing '[' in word array initializer"
  else
    let afterOpen := fromOpen.drop 1
    let inside := afterOpen.takeWhile (· != ']')
    let afterClose := afterOpen.dropWhile (· != ']')
    if afterClose.isEmpty then
      Except.error "missing ']' in word array initializer"
    else
      let innerStr := trimStr (String.ofList inside)
      if innerStr.isEmpty then
        Except.ok []
      else
        parseWordTokensGo (innerStr.splitOn ",")

/-- Pure Lean extractor parsing `[u32; N]` words out of rendered `renderRustCodingTable` output
    (following `const CODING_TABLE_WORDS` when `CODING_TABLE` aliases it). -/
private def extractRustCodingTableBlob (rustSrc : String) : Except String CodingBlob :=
  match rustSrc.splitOn "pub static CODING_TABLE: [u32;" with
  | _ :: afterStatic :: _ =>
    match afterStatic.splitOn "] =" with
    | lenPart :: afterEq :: _ =>
      match parseDecNat? lenPart with
      | none => Except.error s!"invalid CODING_TABLE length '{lenPart}'"
      | some declaredLen =>
        match afterEq.splitOn ";" with
        | [] => Except.error "unterminated CODING_TABLE declaration"
        | rhsRaw :: _ =>
          let rhs := trimStr rhsRaw
          let wordsRes : Except String CodingBlob :=
            if rhs.startsWith "[" then
              parseBracketedWordList rhs
            else
              match rustSrc.splitOn s!"const {rhs}: [u32;" with
              | _ :: afterConst :: _ =>
                match afterConst.splitOn "] =" with
                | cLenPart :: cAfterEq :: _ =>
                  if parseDecNat? cLenPart != some declaredLen then
                    Except.error s!"const {rhs} length mismatch against CODING_TABLE ({declaredLen})"
                  else
                    match cAfterEq.splitOn ";" with
                    | cRhs :: _ => parseBracketedWordList cRhs
                    | [] => Except.error s!"unterminated const {rhs}"
                | _ => Except.error s!"malformed const {rhs} header"
              | _ => Except.error s!"referenced const '{rhs}' not found in Rust source"
          match wordsRes with
          | Except.error e => Except.error e
          | Except.ok words =>
            if words.length == declaredLen then Except.ok words
            else Except.error s!"Rust CODING_TABLE word count {words.length} != declared {declaredLen}"
    | _ => Except.error "malformed pub static CODING_TABLE type/initializer"
  | _ => Except.error "pub static CODING_TABLE not found in Rust source"

private def parseLeanBlobChunks : List String → Except String (List (String × CodingBlob))
  | [] => Except.ok []
  | seg :: rest =>
    match seg.splitOn ": CodingBlob :=" with
    | idxPart :: rhsPart :: _ =>
      let chunkName := "codingBlob_chunk_" ++ trimStr idxPart
      match parseBracketedWordList rhsPart with
      | Except.error e => Except.error s!"chunk {chunkName}: {e}"
      | Except.ok ws =>
        match parseLeanBlobChunks rest with
        | Except.error e => Except.error e
        | Except.ok tail => Except.ok ((chunkName, ws) :: tail)
    | _ => Except.error "malformed private def codingBlob_chunk_* header"

private def resolveLeanChunkTokens (chunks : List (String × CodingBlob)) :
    List String → Except String CodingBlob
  | [] => Except.ok []
  | tok :: rest =>
    let ident := String.ofList (tok.toList.filter (fun c => !c.isWhitespace && c != '(' && c != ')'))
    match chunks.find? (fun p => p.1 == ident) with
    | none => Except.error s!"unknown codingBlob chunk reference '{ident}'"
    | some (_, ws) =>
      match resolveLeanChunkTokens chunks rest with
      | Except.error e => Except.error e
      | Except.ok tail => Except.ok (ws ++ tail)

/-- Pure Lean extractor parsing `def codingBlob : CodingBlob` out of rendered Lean
    (`emitLeanCodingTableFile` / `renderLeanCodingTable`), reassembling `codingBlob_chunk_*`
    definitions when chunked. -/
private def extractLeanCodingBlob (leanSrc : String) : Except String CodingBlob :=
  let chunkSegs := (leanSrc.splitOn "private def codingBlob_chunk_").drop 1
  match parseLeanBlobChunks chunkSegs with
  | Except.error e => Except.error e
  | Except.ok chunks =>
    match leanSrc.splitOn "\ndef codingBlob : CodingBlob :=" with
    | _ :: afterDef :: _ =>
      let declBody := trimStr ((afterDef.splitOn "\n\n").headD afterDef)
      if declBody.startsWith "[" then
        parseBracketedWordList declBody
      else
        resolveLeanChunkTokens chunks (declBody.splitOn "++")
    | _ => Except.error "def codingBlob : CodingBlob := not found in Lean source"

private def assertRustLeanBlobParity (label : String) (compiled : CompiledCodingTable) :
    IO CodingBlob := do
  let rustSrc := renderRustCodingTable compiled
  let leanFile := emitLeanCodingTableFile compiled { namespaceName := "FidlGen.Parity.Table" }
  let leanSrc := renderLeanTableFile leanFile
  let rustWords ← match extractRustCodingTableBlob rustSrc with
    | Except.ok ws => pure ws
    | Except.error e => throw <| IO.userError s!"FAIL [{label}.rust_parse]: {e}"
  let leanWords ← match extractLeanCodingBlob leanSrc with
    | Except.ok ws => pure ws
    | Except.error e => throw <| IO.userError s!"FAIL [{label}.lean_parse]: {e}"
  let expected := compiled.table.encodeBlob
  assertTrue s!"{label}.rust_eq_lean" (rustWords == leanWords)
  assertTrue s!"{label}.rust_eq_encodeBlob" (rustWords == expected)
  assertTrue s!"{label}.lean_eq_encodeBlob" (leanWords == expected)
  assertTrue s!"{label}.compiled_blob_eq_encodeBlob" (compiled.blob == expected)
  assertTrue s!"{label}.ast_array_eq"
    (extractRustCodingTableArray? (emitRustCodingTableItems compiled) ==
      some (toString expected.length, codingBlobExprs expected))
  return rustWords

private def testRustVsLeanBlobParity : IO Unit := do
  -- 1. `echo` protocol (6-word blob).
  let echoCompiled ← match compileLibrarySchema echoSchema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"echo compile failed: {e}"
  let echoWords ← assertRustLeanBlobParity "parity.echo" echoCompiled
  assertTrue "parity.echo.len6" (echoWords.length == 6)

  -- 2. Multi-protocol + handle + recursive `recListType` schema (plus full 14-opcode `directorySchema`).
  let hSpec : FidlHandleSpec := { objType := 4#32, rights := 0x80000000#32, nullable := false }
  let sharedClose : FidlMethod := {
    name := "Close"
    ordinal := 0x445566778899aabb#64
    strict := true
    kind := .twoWay none (some (.struct 4 [{ name := "status", ty := .prim .int32, offset := 0 }] false))
  }
  let sendRecWithHandle : FidlMethod := {
    name := "PushList"
    ordinal := 0x777788889999aaaa#64
    strict := false
    kind := .twoWay
      (some (.struct 24 [
        { name := "chan", ty := .handle hSpec, offset := 0 },
        { name := "head", ty := .box (.ref "test.list/Node" 16 8), offset := 8 },
        { name := "flags", ty := .strictBits .uint32 0x3, offset := 16 }
      ] true))
      (some recListType)
  }
  let recMultiSchema : LibrarySchema := {
    name := "test.list"
    protocols := [
      { name := "test.list/Reader", methods := [sharedClose, sendRecWithHandle], openness := .open },
      { name := "test.list/Writer", methods := [sharedClose], openness := .closed }
    ]
    types := [("test.list/Node", recListType)]
    typeEnv := [("test.list/Node", recListType)]
  }
  let recCompiled ← match compileLibrarySchema recMultiSchema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"recMultiSchema compile failed: {e}"
  let recWords ← assertRustLeanBlobParity "parity.rec_multi_handle" recCompiled
  assertTrue "parity.rec_multi_handle.nonempty" (!recWords.isEmpty)

  let dirCompiled ← match compileLibrarySchema directorySchema with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"directorySchema compile failed: {e}"
  let _ ← assertRustLeanBlobParity "parity.directory_14_opcodes" dirCompiled

  -- 3. >128-word large chunked table (60 `strictEnum` methods = 300 words, chunked `codingBlob_chunk_*`).
  let bigMethods := (List.range 60).map (fun i =>
    { name := s!"Op{i}"
      ordinal := BitVec.ofNat 64 (0x1000 + i)
      strict := true
      kind := .oneWay (some (.strictEnum .uint32 [i, i + 1, i + 2])) : FidlMethod })
  let bigCompiled ← match compileLibrarySchema {
    name := "test.large_chunked"
    protocols := [{ name := "test.large_chunked/Big", methods := bigMethods, openness := .closed }]
  } with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"large_chunked compile failed: {e}"
  let bigLeanSrc := renderLeanCodingTable bigCompiled { namespaceName := "FidlGen.LargeChunked.Table" }
  assertTrue "parity.large_chunked.has_chunks"
    (containsSubstr bigLeanSrc "private def codingBlob_chunk_0")
  let bigWords ← assertRustLeanBlobParity "parity.large_chunked" bigCompiled
  assertTrue "parity.large_chunked.gt_128" (bigWords.length > 128)

  -- 4. Empty library (`[u32; 0] = []` vs `codingBlob := []`).
  let emptyCompiled ← match compileLibrarySchema { name := "empty.lib", protocols := [] } with
    | .ok c => pure c
    | .error e => throw <| IO.userError s!"empty.lib compile failed: {e}"
  let emptyWords ← assertRustLeanBlobParity "parity.empty" emptyCompiled
  assertTrue "parity.empty.zero_words" emptyWords.isEmpty

end FidlgenCurry.Codegen.CodingTable.Tests

def main : IO Unit := do
  FidlgenCurry.Codegen.CodingTable.Tests.testEchoGolden
  FidlgenCurry.Codegen.CodingTable.Tests.testDirectoryAll14Opcodes
  FidlgenCurry.Codegen.CodingTable.Tests.testComposedMethodsRust
  FidlgenCurry.Codegen.CodingTable.Tests.testIrLibraryEmit
  FidlgenCurry.Codegen.CodingTable.Tests.testLargeChunkedEmit
  FidlgenCurry.Codegen.CodingTable.Tests.testRustVsLeanBlobParity
  IO.println "PASS: fidlgen_curry coding_table lowering + Rust/Lean emitter tests"
