/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Trusted specification of RFC-0120 FIDL v2 persistence framing
(`role = "trusted"`, definitions only -- zero theorems, zero tactics).

Will define the 8-byte RFC-0120 `WireMetadata` header
(`fidl_wire_format_metadata_t`) and persisted encode/decode combinators
composing `Sdk.Vx.Tcb.Fidl.Schema` with zero Zircon handles.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema

namespace Sdk.Vx.Tcb.Fidl.Persist

open Sdk.Vx.Tcb.Fidl.Wire

/-- Size in bytes of the RFC-0120 `WireMetadata` header (8-byte aligned). -/
def wireMetadataSize : Nat := 8

/-- 8-byte RFC-0120 FIDL wire format metadata header (placeholder stub). -/
structure WireMetadata where
  disambiguator : Byte
  magicNumber : Byte
  atRestFlags0 : Byte
  atRestFlags1 : Byte
  deriving BEq, DecidableEq, Repr

end Sdk.Vx.Tcb.Fidl.Persist
