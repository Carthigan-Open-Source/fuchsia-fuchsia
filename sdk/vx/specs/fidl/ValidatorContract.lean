/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Architecture-neutral validator contract specifications (`role = "spec"`,
definitions only -- zero theorems, zero tactics).

Will express the exact functional contract satisfied by generated
`validate_request` / `validate_response` entry points backed by
`vx_fidl_walk::validate_transactional` and a library's `CodingTable`.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.specs.fidl.WirePredicates
import sdk.vx.specs.fidl.CodingTable

namespace Sdk.Vx.Specs.Fidl

open Sdk.Vx.Tcb.Fidl.Schema

/-- Placeholder functional contract linking a library's protocols to its coding table. -/
structure LibraryValidatorSpec where
  protocols : List FidlProtocol
  table : CodingTable
  deriving BEq, DecidableEq, Repr

end Sdk.Vx.Specs.Fidl
