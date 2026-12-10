/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Emitter for per-library declarative `Schema.lean` (and opt-in
`Decoders.lean`) modules (`role = "proof"`, untrusted).

The generated `Schema.lean` contains definitions only (zero theorems, zero
tactics) and lives in a `specs/` package (`role = "spec"`), where it is
interpreted by `Sdk.Vx.Tcb.Fidl.Schema`.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower

namespace FidlgenCurry.EmitSchema

open FidlgenCurry.Lower

/-- Configuration for rendering a per-library `Schema.lean` module (stub). -/
structure SchemaEmitConfig where
  namespaceName : String
  library : LoweredLibrary
  deriving BEq, DecidableEq, Repr

end FidlgenCurry.EmitSchema
