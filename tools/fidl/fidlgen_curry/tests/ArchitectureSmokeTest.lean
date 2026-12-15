/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Smoke test exercising the `fidlgen_curry` frontend (`Ir`, `Target`, `Names`,
`Lower`, `Common`, `Schema`, `Decoders`, `IrConformance`), `verify`
(`Sha256`, `LayoutCheck`), and `codegen` core (`Doc`, `Lean`, `Rust`,
`CodingTable`) across `//sdk/vx/tcb/fidl` and `//sdk/vx/specs/fidl`.
Transitive pure-axiom and Linux/`ProofLib` import exclusion checks are enforced
automatically by `lean_proof_test` (`//build/vx:lean_env_audit.lean`).
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Ir
import sdk.vx.tcb.fidl.Persist
import sdk.vx.tcb.fidl.Transport
import sdk.vx.specs.fidl.WirePredicates
import sdk.vx.specs.fidl.Encoder
import tools.fidl.fidlgen_curry.codegen.coding_table.CodingTable
import sdk.vx.specs.fidl.ValidatorContract
import sdk.vx.specs.fidl.PersistSpec
import tools.fidl.fidlgen_curry.Main
import tools.fidl.fidlgen_curry.verify.Sha256
import tools.fidl.fidlgen_curry.verify.LayoutCheck
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Types
import tools.fidl.fidlgen_curry.codegen.rust.facets.persist.Persist
import tools.fidl.fidlgen_curry.codegen.rust.facets.server.Server
import tools.fidl.fidlgen_curry.codegen.rust.facets.sync_client.SyncClient
import tools.fidl.fidlgen_curry.codegen.rust.facets.async_client.AsyncClient

namespace FidlgenCurry.Tests

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Tcb.Fidl.Persist
open Sdk.Vx.Tcb.Fidl.Transport
open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.Lower
open FidlgenCurry.EmitSchema
open FidlgenCurry.EmitIrConformance
open FidlgenCurry.Codegen.CodingTable

theorem fidl_tcb_constants :
    headerSize = 16 ∧
    maxOolDepth = 32 ∧
    wireMetadataSize = 8 ∧
    ZX_CHANNEL_MAX_MSG_BYTES = 65536 ∧
    ZX_CHANNEL_MAX_MSG_HANDLES = 64 := by
  decide

theorem frontend_and_coding_table_roundtrip :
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
    (emitSchemaModuleChecked "FidlGen.Smoke" lib [] []).isOk = true ∧
    (emitIrConformanceModule "FidlGen.Smoke" "FidlGen.Smoke" lib [] []).isOk = true ∧
    (compileIrLibrary lib).isOk = true :=
  ⟨by decide, rfl, rfl, rfl, rfl, by decide⟩

theorem framework_error_lowers_to_strict_enum (lib : IrLibrary) (sh : IrTypeShapeV2) :
    lowerType lib 1 (.internal "framework_error" sh) =
      .ok (.strictEnum .int32 [frameworkErrUnknownMethod.toNat]) :=
  rfl

end FidlgenCurry.Tests
