/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Declarative wire-validation predicates over `Sdk.Vx.Tcb.Fidl.Schema`
(`role = "spec"`, definitions only -- zero theorems, zero tactics).

Will define reusable propositions characterizing valid FIDL v2 request,
response, and payload buffers so `CodingTable.lean`, `ValidatorContract.lean`,
and generated per-library `CleanSpec.lean` modules share one vocabulary.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema

namespace Sdk.Vx.Specs.Fidl

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-- Placeholder predicate stating that a byte buffer conforms to a FIDL method. -/
def ValidMethodBytes (_method : FidlMethod) (_bytes : List Byte) : Prop :=
  True

end Sdk.Vx.Specs.Fidl
