/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

/-!
# Trusted Pure Byte-Encoding and Lookup Definitions (`Arm64.Trusted.Pure.Bytes`)

- **Layer / Role**: `Arm64` Trusted Computing Base (`Role::Spec`, `Init`-only pure definitions,
  0 theorems). Safe for import by untrusted `Proofs/Pure/` modules (`D10.A`).
- **Purpose & Key Exports**: Little-endian byte/word conversions (`Obj.bytesLE`,
  `Obj.wordOfBytesLE`, `Obj.bytesOfWordLE`, `leBytes16`/`32`/`64`/`128`,
  `word16OfBytesLE`/`32`/`64`/`128`, `Process.listGetByte`, `Process.listReadU16LE`/`32`/`64`,
  `Process.bytesOfString`) and association-list / byte-subslice helpers (`Obj.lookup`,
  `Obj.lookupUnique`, `Obj.bytesAt`).
-/

@[expose] public section

namespace Arm64

/-- 2-byte little-endian encoding of a 16-bit halfword. -/
def leBytes16 (v : BitVec 16) : List (BitVec 8) :=
  [v.extractLsb' 0 8, v.extractLsb' 8 8]

/-- 4-byte little-endian encoding of a 32-bit word. -/
def leBytes32 (v : BitVec 32) : List (BitVec 8) :=
  [v.extractLsb' 0 8, v.extractLsb' 8 8, v.extractLsb' 16 8, v.extractLsb' 24 8]

/-- 8-byte little-endian encoding of a 64-bit doubleword. -/
def leBytes64 (v : BitVec 64) : List (BitVec 8) :=
  [v.extractLsb' 0 8, v.extractLsb' 8 8, v.extractLsb' 16 8, v.extractLsb' 24 8,
   v.extractLsb' 32 8, v.extractLsb' 40 8, v.extractLsb' 48 8, v.extractLsb' 56 8]

/-- 16-byte little-endian encoding of a 128-bit quadword. -/
def leBytes128 (v : BitVec 128) : List (BitVec 8) :=
  leBytes64 (v.extractLsb' 0 64) ++ leBytes64 (v.extractLsb' 64 64)

/-- Decode a 16-bit little-endian halfword from `xs` at byte offset `off` (0-padded). -/
def word16OfBytesLE (xs : List (BitVec 8)) (off : Nat) : BitVec 16 :=
  (xs.getD (off + 1) 0#8) ++ (xs.getD off 0#8)

/-- Decode a 32-bit little-endian word from `xs` at byte offset `off` (0-padded). -/
def word32OfBytesLE (xs : List (BitVec 8)) (off : Nat) : BitVec 32 :=
  (xs.getD (off + 3) 0#8) ++ (xs.getD (off + 2) 0#8) ++
  (xs.getD (off + 1) 0#8) ++ (xs.getD off 0#8)

/-- Decode a 64-bit little-endian doubleword from `xs` at byte offset `off` (0-padded). -/
def word64OfBytesLE (xs : List (BitVec 8)) (off : Nat) : BitVec 64 :=
  (word32OfBytesLE xs (off + 4)) ++ (word32OfBytesLE xs off)

/-- Decode a 128-bit little-endian quadword from `xs` at byte offset `off` (0-padded). -/
def word128OfBytesLE (xs : List (BitVec 8)) (off : Nat) : BitVec 128 :=
  (word64OfBytesLE xs (off + 8)) ++ (word64OfBytesLE xs off)

end Arm64

namespace Arm64.Obj

/-- Little-endian bytes of a 64-bit value. -/
def bytesLE (n : Nat) (v : BitVec 64) : List (BitVec 8) :=
  (List.range n).map fun i => v.extractLsb' (8 * i) 8

/-- Read a 32-bit little-endian word from `xs` at byte offset `off` (0-padded if out of bounds). -/
def wordOfBytesLE (xs : List (BitVec 8)) (off : Nat) : BitVec 32 :=
  let b0 := (xs.getD off 0#8).zeroExtend 32
  let b1 := (xs.getD (off + 1) 0#8).zeroExtend 32 <<< 8
  let b2 := (xs.getD (off + 2) 0#8).zeroExtend 32 <<< 16
  let b3 := (xs.getD (off + 3) 0#8).zeroExtend 32 <<< 24
  b0 ||| b1 ||| b2 ||| b3

/-- 4-byte little-endian encoding of a 32-bit word `w`. -/
def bytesOfWordLE (w : BitVec 32) : List (BitVec 8) :=
  bytesLE 4 (w.zeroExtend 64)

/-- Look up `name` in an association list (first occurrence). -/
def lookup {α} (name : String) (xs : List (String × α)) : Option α :=
  (xs.find? (·.1 == name)).map (·.2)

/-- Unique-occurrence lookup (`some v` iff `name` appears in `xs` exactly once). -/
def lookupUnique {α} (name : String) (xs : List (String × α)) : Option α :=
  match xs.filter (·.1 == name) with
  | [(_, v)] => some v
  | _ => none

/-- `bs` occurs in `xs` at offset `off`. -/
def bytesAt (xs : List (BitVec 8)) (off : Nat) (bs : List (BitVec 8)) : Bool :=
  off + bs.length ≤ xs.length && (xs.drop off).take bs.length == bs

end Arm64.Obj

namespace Arm64.Process

/-- Convert an ASCII `String` into `List (BitVec 8)` (kernel-reducible via `String.toList`). -/
def bytesOfString (s : String) : List (BitVec 8) :=
  s.toList.map fun c => BitVec.ofNat 8 c.toNat

/-- Read byte `off` of `bs : List (BitVec 8)` as a `Nat` (`0` if out of bounds). -/
def listGetByte (bs : List (BitVec 8)) (off : Nat) : Nat :=
  match (bs.drop off).head? with
  | some b => b.toNat
  | none   => 0

/-- Read a 16-bit little-endian unsigned integer from `bs : List (BitVec 8)` at byte offset `off`. -/
def listReadU16LE (bs : List (BitVec 8)) (off : Nat) : Nat :=
  match bs.drop off with
  | b0 :: b1 :: _ => b0.toNat ||| (b1.toNat <<< 8)
  | [b0]          => b0.toNat
  | []            => 0

/-- Read a 32-bit little-endian unsigned integer from `bs : List (BitVec 8)` at byte offset `off`. -/
def listReadU32LE (bs : List (BitVec 8)) (off : Nat) : Nat :=
  match bs.drop off with
  | b0 :: b1 :: b2 :: b3 :: _ =>
    b0.toNat ||| (b1.toNat <<< 8) ||| (b2.toNat <<< 16) ||| (b3.toNat <<< 24)
  | _ => listReadU16LE bs off ||| (listReadU16LE bs (off + 2) <<< 16)

/-- Read a 64-bit little-endian unsigned integer from `bs : List (BitVec 8)` at byte offset `off`. -/
def listReadU64LE (bs : List (BitVec 8)) (off : Nat) : Nat :=
  match bs.drop off with
  | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: _ =>
    b0.toNat ||| (b1.toNat <<< 8) ||| (b2.toNat <<< 16) ||| (b3.toNat <<< 24) |||
    (b4.toNat <<< 32) ||| (b5.toNat <<< 40) ||| (b6.toNat <<< 48) ||| (b7.toNat <<< 56)
  | _ => listReadU32LE bs off ||| (listReadU32LE bs (off + 4) <<< 32)

end Arm64.Process
