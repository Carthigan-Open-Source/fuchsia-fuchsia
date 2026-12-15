/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
End-to-end architecture and pure-axiom audit test across `//sdk/vx/tcb/fidl`,
`//sdk/vx/specs/fidl`, and every `//tools/fidl/fidlgen_curry` subsystem
(`Ir`, `Target`, `Names`, `Schema`, `Decoders`, `IrConformance`, `Verify`,
`CodingTable`, `Rust` facets, and `Crate` assembler).
Transitive pure-axiom and Linux/`ProofLib` import exclusion checks are enforced
automatically by `lean_proof_test` (`//build/vx:lean_env_audit.lean`).
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Ir
import sdk.vx.tcb.fidl.Persist
import sdk.vx.tcb.fidl.Transport
import sdk.vx.specs.fidl.Encoder
import sdk.vx.specs.fidl.WirePredicates
import sdk.vx.specs.fidl.ValidatorContract
import sdk.vx.specs.fidl.PersistSpec
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Schema
import tools.fidl.fidlgen_curry.schema.Decoders
import tools.fidl.fidlgen_curry.schema.IrConformance
import tools.fidl.fidlgen_curry.verify.Sha256
import tools.fidl.fidlgen_curry.verify.LayoutCheck
import tools.fidl.fidlgen_curry.codegen.coding_table.CodingTable
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitLeanTable
import tools.fidl.fidlgen_curry.codegen.rust.crate.Crate

namespace FidlgenCurry.Tests

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Tcb.Fidl.Persist
open Sdk.Vx.Tcb.Fidl.Transport
open Sdk.Vx.Specs.Fidl
open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.Lower
open FidlgenCurry.EmitSchema
open FidlgenCurry.EmitIrConformance
open FidlgenCurry.Verify.LayoutCheck
open FidlgenCurry.Codegen.CodingTable
open FidlgenCurry.Codegen.Rust.Crate

theorem fidl_tcb_constants :
    headerSize = 16 ∧
    maxOolDepth = 32 ∧
    wireMetadataSize = 8 ∧
    ZX_CHANNEL_MAX_MSG_BYTES = 65536 ∧
    ZX_CHANNEL_MAX_MSG_HANDLES = 64 := by
  decide

theorem full_pipeline_roundtrip :
    let lib : IrLibrary :=
      { name := "fuchsia.smoke"
        protocols := []
        structs := []
        tables := []
        unions := []
        enums := []
        bits := [] }
    TargetAbi.all.all TargetAbi.isWellFormed = true ∧
    lowerIrToSchema lib = .ok ([], []) ∧
    validateLayoutHints lib = .ok () ∧
    validateIrLayouts lib = .ok () ∧
    validateIrOrdinals lib = .ok () ∧
    (emitSchemaModuleChecked "FidlGen.Smoke" lib [] []).isOk = true ∧
    (emitIrConformanceModule "FidlGen.Smoke" "FidlGen.Smoke" lib [] []).isOk = true ∧
    (compileIrLibrary lib).isOk = true ∧
    (emitUnifiedCrate { target := .arm64 } lib).isOk = true :=
  ⟨by decide, rfl, rfl, rfl, rfl, rfl, rfl, by decide, by decide⟩

theorem spec_encoder_roundtrips_bool :
    encodeValue [] (.prim .bool) (.bool true) =
      .ok ([0x01#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8, 0x00#8], []) :=
  rfl

theorem framework_error_lowers_to_strict_enum (lib : IrLibrary) (sh : IrTypeShapeV2) :
    lowerType lib 1 (.internal "framework_error" sh) =
      .ok (.strictEnum .int32 [frameworkErrUnknownMethod.toNat]) :=
  rfl

end FidlgenCurry.Tests
