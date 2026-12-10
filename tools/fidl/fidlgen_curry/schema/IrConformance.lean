/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Emitter for build-time kernel-checked `IrConformance.lean` proof modules
(`role = "proof"`, untrusted).

For each generated `Schema.lean`, will emit a companion module embedding the
library's `Sdk.Vx.Tcb.Fidl.Ir.IrLibraryDecl` (independently cross-checked
against the raw `*.fidl.json` by a Python stdlib `json` verifier) and proving
by pure definitional equality (`rfl`) that every generated `FidlProtocol` and
`FidlType` satisfies `Sdk.Vx.Tcb.Fidl.Ir.FidlLibraryMatchesIr`.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Ir
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.EmitSchema

namespace FidlgenCurry.EmitIrConformance

open Sdk.Vx.Tcb.Fidl.Ir
open FidlgenCurry.Lower

/-- Placeholder projection of a lowered library to its declarative IR stub. -/
def toIrDecl (lib : LoweredLibrary) : IrLibraryDecl :=
  { name := lib.name }

end FidlgenCurry.EmitIrConformance
