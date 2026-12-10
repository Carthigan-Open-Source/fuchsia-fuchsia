/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Declarative specification contracts for RFC-0120 persistence codecs
(`role = "spec"`, definitions only -- zero theorems, zero tactics).

Will state the functional specification satisfied by generated `persist` facet
encoders and decoders built atop `//sdk/vx/vx_fidl_wire:vx_fidl_persist` and
`Sdk.Vx.Tcb.Fidl.Persist`.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Persist

namespace Sdk.Vx.Specs.Fidl

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Persist

/-- Placeholder contract for an RFC-0120 persisted value codec. -/
structure PersistedValueSpec where
  header : WireMetadata
  payload : List Byte
  deriving BEq, DecidableEq, Repr

end Sdk.Vx.Specs.Fidl
