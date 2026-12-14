/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: `fidlgen_curry` CLI entry point (`role = "proof"`, untrusted).

Planned single-invocation directory mode:
  fidlgen_curry --ir <in.fidl.json> [--dep-ir <dep.fidl.json> ...]
                [--protocols <p1,p2,...>] [--namespace <LeanNS>]
                --out-dir <dir>
                --emit <schema,ir-conformance,coding-table-rs,coding-table-lean,
                        clean-spec,clean-proof,arm64-spec,arm64-e2e,unified-rs>
                [--facets <types,coding_table,server,async_client,sync_client,persist>]
                [--arch arm64|x86_64|riscv64]

See `README.md` for how each pipeline stage connects to the FIDL TCB, FIDL
specs, and downstream VX component proofs.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Schema
import tools.fidl.fidlgen_curry.schema.Decoders
import tools.fidl.fidlgen_curry.schema.IrConformance
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitLeanTable
import tools.fidl.fidlgen_curry.codegen.rust.Crate
import tools.fidl.fidlgen_curry.codegen.proofs.Proofs

namespace FidlgenCurry

/-- Planned `--emit` artifact kinds supported in single-invocation `--out-dir` mode. -/
inductive EmitKind where
  | schema
  | irConformance
  | codingTableRs
  | codingTableLean
  | cleanSpec
  | cleanProof
  | arm64Spec
  | arm64E2E
  | unifiedRs
  deriving BEq, DecidableEq, Repr

/-- Parsed CLI options (placeholder stub). -/
structure Options where
  ir : Option String := none
  depIrs : List String := []
  protocols : List String := []
  outDir : Option String := none
  emit : List EmitKind := []
  facets : List Codegen.Rust.CrateFacet := []
  arch : Arch.TargetAbi := .arm64
  deriving BEq, DecidableEq, Repr

end FidlgenCurry
