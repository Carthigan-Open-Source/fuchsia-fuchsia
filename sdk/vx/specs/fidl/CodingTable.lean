/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Architecture-neutral FIDL v2 coding-table AST, denotational semantics,
and `vx_fidl_walk` `.rodata` word-stream encoding (`role = "spec"`, definitions
only -- zero theorems, zero tactics).

Matches `//sdk/vx/vx_fidl_wire/src/walk/format.rs`: each generated FIDL crate
emits a relocation-free `static CODING_TABLE: [u32; N]` consumed by
`vx_fidl_walk::validate_transactional`, paired with a generated Lean
`CodingTable.lean` proving that the table denotes the library's trusted
`Sdk.Vx.Tcb.Fidl.Schema` descriptors.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.specs.fidl.WirePredicates

namespace Sdk.Vx.Specs.Fidl

/-- One 32-bit word in a flat `.rodata` coding table (`static CODING_TABLE: [u32; N]`). -/
abbrev CodingWord := BitVec 32

/-- Flat 32-bit word array representing a compiled `.rodata` coding table. -/
abbrev CodingBlob := List CodingWord

/-- Placeholder descriptor for a compiled library coding table. -/
structure CodingTable where
  words : CodingBlob := []
  deriving BEq, DecidableEq, Repr

end Sdk.Vx.Specs.Fidl
