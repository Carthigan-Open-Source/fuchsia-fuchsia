/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Structured Rust AST, pretty-printer, facet emitters (`types`,
`coding_table`, `server`, `sync_client`, `async_client`, `persist`), and
unified `#![no_std]` `#![forbid(unsafe_code)]` crate assembler targeting
`//sdk/vx/vx_fidl` and `//sdk/vx/vx_fidl_wire` (`role = "proof"`, untrusted).

See `//tools/fidl/fidlgen_curry/README.md`.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable

namespace FidlgenCurry.Codegen.Rust

/-- Composable Rust code-generation facets emitted into a unified VX FIDL crate. -/
inductive CrateFacet where
  | types
  | codingTable
  | server
  | syncClient
  | asyncClient
  | persist
  deriving BEq, DecidableEq, Repr

end FidlgenCurry.Codegen.Rust
