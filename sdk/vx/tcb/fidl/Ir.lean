/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Trusted declarative FIDL JSON IR data model and canonical IR-to-`Schema`
conformance relation (`role = "trusted"`, definitions only -- zero theorems,
zero tactics).

Will model the minimal `fidlc` JSON IR (`*.fidl.json`) declarations and define
the canonical lowering and `FidlLibraryMatchesIr` conformance predicates that
connect per-library generated `Schema.lean` files back to their `*.fidl.json`
inputs (checked via build-time `IrConformance.lean` proofs and an independent
Python JSON cross-check). See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Schema

namespace Sdk.Vx.Tcb.Fidl.Ir

open Sdk.Vx.Tcb.Fidl.Schema

/-- Minimal declarative model of a `fidlc` JSON IR library (placeholder stub). -/
structure IrLibraryDecl where
  name : String
  deriving BEq, DecidableEq, Repr

/-- Placeholder conformance relation tying a generated schema to `IrLibraryDecl`. -/
def FidlLibraryMatchesIr (_ir : IrLibraryDecl) (_protos : List FidlProtocol) : Prop :=
  True

end Sdk.Vx.Tcb.Fidl.Ir
