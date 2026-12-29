/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Canonical trusted exact-width little-endian byte codecs
(`role = "trusted"`, definitions only -- zero theorems, zero tactics, zero Linux imports).

Deduplicates `Byte` (single-sourced from `Sdk.Vx.Tcb.Unicode.Byte`) and 16/32/64-bit
little-endian integer codecs across Zircon and FIDL onto `Arm64.Trusted.Pure.Bytes`.
All decoders require an exact byte-list length and return `none` otherwise.
-/
module

public import Arm64.Trusted.Pure.Bytes
public import sdk.vx.tcb.unicode.Utf8

namespace Sdk.Vx.Tcb.Zircon.Types

@[expose] public section

export Sdk.Vx.Tcb.Unicode (Byte)

/-- Encode a 16-bit value into 2 little-endian bytes. -/
def encodeU16LE (v : BitVec 16) : List Byte :=
  Arm64.leBytes16 v

/-- Encode a 32-bit value into 4 little-endian bytes. -/
def encodeU32LE (v : BitVec 32) : List Byte :=
  Arm64.leBytes32 v

/-- Encode a 64-bit value into 8 little-endian bytes. -/
def encodeU64LE (v : BitVec 64) : List Byte :=
  Arm64.leBytes64 v

/-- Decode exactly 2 little-endian bytes into a 16-bit value (`none` on any other length). -/
def decodeU16LE : List Byte → Option (BitVec 16)
  | [b0, b1] => some (Arm64.word16OfBytesLE [b0, b1] 0)
  | _ => none

/-- Decode exactly 4 little-endian bytes into a 32-bit value (`none` on any other length). -/
def decodeU32LE : List Byte → Option (BitVec 32)
  | [b0, b1, b2, b3] => some (Arm64.word32OfBytesLE [b0, b1, b2, b3] 0)
  | _ => none

/-- Decode exactly 8 little-endian bytes into a 64-bit value (`none` on any other length). -/
def decodeU64LE : List Byte → Option (BitVec 64)
  | [b0, b1, b2, b3, b4, b5, b6, b7] =>
    some (Arm64.word64OfBytesLE [b0, b1, b2, b3, b4, b5, b6, b7] 0)
  | _ => none

end

end Sdk.Vx.Tcb.Zircon.Types
