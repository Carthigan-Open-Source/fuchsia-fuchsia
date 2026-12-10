/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Trusted data-driven specification of the FIDL v2 wire format
(`role = "trusted"`, definitions only -- zero theorems, zero tactics).

Will define schema descriptors (`FidlPrimType`, `FidlHandleSpec`, `FidlType`,
`FidlMethod`, `FidlProtocol`), runtime values (`FidlValue`), and the total,
fuel-bounded generic FIDL v2 wire interpreter (`encodeValue` / `decodeValue`,
`encodeTransactionalMsg` / `decodeTransactionalMsg`) covering scalars, strict
and flexible enums/bits, strings, vectors, arrays, structs with explicit
padding checks, 32-level OOL recursion depth, RFC-0114 envelopes, tables,
unions, RFC-0028 handle rights, and RFC-0120 resource restrictions.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Wire

namespace Sdk.Vx.Tcb.Fidl.Schema

open Sdk.Vx.Tcb.Fidl.Wire

/-- Maximum FIDL v2 out-of-line object recursion depth. -/
def maxOolDepth : Nat := 32

/-- Placeholder descriptor for a lowered FIDL v2 wire type. -/
inductive FidlType where
  | unit
  deriving BEq, DecidableEq, Repr

/-- Placeholder descriptor for a FIDL protocol method. -/
structure FidlMethod where
  name : String
  ordinal : BitVec 64
  strict : Bool := true
  hasRequest : Bool := true
  hasResponse : Bool := false
  deriving BEq, DecidableEq, Repr

/-- Placeholder descriptor for a FIDL protocol. -/
structure FidlProtocol where
  name : String
  methods : List FidlMethod := []
  deriving BEq, DecidableEq, Repr

end Sdk.Vx.Tcb.Fidl.Schema
