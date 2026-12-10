/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: IR-to-`Sdk.Vx.Tcb.Fidl.Schema` lowering and `fidlc` layout-hint
translation validation (`role = "proof"`, untrusted).

Will lower `FidlgenCurry.Ir.IrLibrary` into trusted `FidlProtocol` and
`FidlType` descriptors while checking `fidlc`'s precomputed `type_shape_v2`
and `field_shape_v2` hints against first-principles FIDL v2 layout rules.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir

namespace FidlgenCurry.Lower

open Sdk.Vx.Tcb.Fidl.Schema
open FidlgenCurry.Ir

/-- Result of lowering an `IrLibrary` into `Sdk.Vx.Tcb.Fidl.Schema` (stub). -/
structure LoweredLibrary where
  name : String
  protocols : List FidlProtocol := []
  deriving BEq, DecidableEq, Repr

/-- Placeholder lowerer mapping an `IrLibrary` to a `LoweredLibrary`. -/
def lowerIrToSchema (lib : IrLibrary) : LoweredLibrary :=
  { name := lib.name }

end FidlgenCurry.Lower
