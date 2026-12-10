/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Smoke test exercising the `fidlgen_curry` stub dependency graph across
`//sdk/vx/tcb/fidl`, `//sdk/vx/specs/fidl`, and `//tools/fidl/fidlgen_curry`.
Transitive pure-axiom and Linux/`ProofLib` import exclusion checks are enforced
automatically by `lean_proof_test` (`//build/vx:lean_env_audit.lean`).
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Ir
import sdk.vx.tcb.fidl.Persist
import sdk.vx.tcb.fidl.Transport
import sdk.vx.specs.fidl.WirePredicates
import sdk.vx.specs.fidl.CodingTable
import sdk.vx.specs.fidl.ValidatorContract
import sdk.vx.specs.fidl.PersistSpec
import tools.fidl.fidlgen_curry.Main
import tools.fidl.fidlgen_curry.verify.Verify

namespace FidlgenCurry.Tests

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Tcb.Fidl.Persist
open Sdk.Vx.Tcb.Fidl.Transport
open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.EmitIrConformance
open FidlgenCurry.Codegen.CodingTable

theorem fidl_tcb_constants :
    headerSize = 16 ∧
    maxOolDepth = 32 ∧
    wireMetadataSize = 8 ∧
    ZX_CHANNEL_MAX_MSG_BYTES = 65536 ∧
    ZX_CHANNEL_MAX_MSG_HANDLES = 64 := by
  decide

theorem stub_pipeline_roundtrip (name : String) :
    let lib : IrLibrary := { name := name }
    let lowered := lowerIrToSchema lib
    let compiled := compileLibrarySchema lowered
    let irDecl := toIrDecl lowered
    lowered.name = name ∧
    compiled.libraryName = name ∧
    irDecl.name = name ∧
    codingTableStaticName = "CODING_TABLE" :=
  ⟨rfl, rfl, rfl, rfl⟩

end FidlgenCurry.Tests
