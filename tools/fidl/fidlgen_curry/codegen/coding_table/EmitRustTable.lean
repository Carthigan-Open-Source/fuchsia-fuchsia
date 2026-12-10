/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Emitter producing relocation-free Rust `.rodata`
`static CODING_TABLE: [u32; N]` and `vx_fidl_walk::validate_transactional`
wrappers (`role = "proof"`, untrusted).

See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.specs.fidl.CodingTable
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable

namespace FidlgenCurry.Codegen.CodingTable

/-- Canonical Rust symbol name emitted for a library's `.rodata` coding table. -/
def codingTableStaticName : String := "CODING_TABLE"

end FidlgenCurry.Codegen.CodingTable
