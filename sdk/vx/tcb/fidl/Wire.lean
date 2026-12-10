/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Trusted specification of the FIDL v2 wire format (`role = "trusted"`,
definitions only -- zero theorems, zero tactics).

Will define core wire primitives, the 16-byte transactional header, strict
RFC-3629 UTF-8 validation (via `Sdk.Vx.Tcb.Unicode`), 8-byte alignment and
zero-padding checks, and bounded strings (adding `Sdk.Vx.Tcb.Zircon.Types`
little-endian codecs once landed).
See `//tools/fidl/fidlgen_curry/README.md` for how this module fits into VX.
-/
import sdk.vx.tcb.unicode.Utf8

namespace Sdk.Vx.Tcb.Fidl.Wire

export Sdk.Vx.Tcb.Unicode (Byte)

/-- Size in bytes of a FIDL v2 transactional message header. -/
def headerSize : Nat := 16

/-- FIDL v2 transactional message header (placeholder stub). -/
structure Header where
  txid : BitVec 32
  atRestFlags0 : Byte
  atRestFlags1 : Byte
  dynamicFlags : Byte
  magicNumber : Byte
  ordinal : BitVec 64
  deriving BEq, DecidableEq, Repr

/-- Wire-format decode error categories aligned with GIDL conformance errors (stub). -/
inductive DecodeError where
  | tooFewBytes
  | tooManyBytes
  | invalidMagicNumber
  | nonZeroPadding
  | invalidUtf8
  deriving BEq, DecidableEq, Repr

end Sdk.Vx.Tcb.Fidl.Wire
