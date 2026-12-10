/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Emitter producing per-library Lean `CodingTable.lean` modules proving
`table_wellFormed`, `table_denote`, and `codingBlob_eq` against
`Sdk.Vx.Specs.Fidl.CodingTable` (`role = "proof"`, untrusted).

See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.specs.fidl.CodingTable
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable

namespace FidlgenCurry.Codegen.CodingTable

/-- Configuration for rendering a per-library Lean `CodingTable.lean` (stub). -/
structure EmitLeanTableConfig where
  namespaceName : String
  deriving BEq, DecidableEq, Repr

end FidlgenCurry.Codegen.CodingTable
