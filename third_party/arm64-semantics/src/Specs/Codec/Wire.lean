/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Codec.Codec

/-!
# Shared Wire Primitives (`Specs.Codec.Wire`)

- **Role:** `Role::Spec` (trusted, 0 theorems, 0 `Arm64.*` imports).
- **Purpose:** machine-free byte-string, bit-stream, fixed-width integer, ASCII, and RFC 3629
  UTF-8 primitives shared across codec specifications.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec

/-- Low byte `n mod 256`. -/
def byte (n : Nat) : BitVec 8 := BitVec.ofNat 8 n

/-! ## Fixed-Width Integer Encodings -/

/-- `n` encoded in `width` little-endian bytes (`n mod 256 ^ width`). -/
def leBytes : Nat → Nat → Bytes
  | 0, _ => []
  | w + 1, n => byte n :: leBytes w (n / 256)

/-- `n` encoded in `width` big-endian bytes (`n mod 256 ^ width`). -/
def beBytes : Nat → Nat → Bytes
  | 0, _ => []
  | w + 1, n => beBytes w (n / 256) ++ [byte n]

abbrev u8be  (n : Nat) : Bytes := beBytes 1 n
abbrev u16be (n : Nat) : Bytes := beBytes 2 n
abbrev u32be (n : Nat) : Bytes := beBytes 4 n
abbrev u64be (n : Nat) : Bytes := beBytes 8 n

abbrev u16le (n : Nat) : Bytes := leBytes 2 n
abbrev u32le (n : Nat) : Bytes := leBytes 4 n
abbrev u64le (n : Nat) : Bytes := leBytes 8 n

/-- Unsigned value of a little-endian byte list. -/
def leNat : Bytes → Nat
  | [] => 0
  | b :: bs => b.toNat + 256 * leNat bs

/-- Unsigned value of a big-endian byte list. -/
def beNat (bs : Bytes) : Nat :=
  bs.foldl (fun acc b => 256 * acc + b.toNat) 0

/-! ## Bit Streams (LSB-First & MSB-First Fields) -/

/-- Bit stream (`List Bool`). -/
abbrev BitStream := List Bool

/-- Bits of `bs` in LSB-first byte order (bit `i` of byte `k` at index `8 * k + i`, RFC 1951 §3.1.1). -/
def bytesToBits (bs : Bytes) : BitStream :=
  bs.flatMap fun b => (List.range 8).map b.getLsbD

/-- `width`-bit unsigned field in LSB-first order (`n mod 2 ^ width`). -/
def leBits : Nat → Nat → BitStream
  | 0, _ => []
  | w + 1, n => (n % 2 == 1) :: leBits w (n / 2)

/-- Read an `n`-bit unsigned field stored LSB-first from a `BitStream`. -/
def readBits : Nat → BitStream → Option (Nat × BitStream)
  | 0, bs => some (0, bs)
  | n + 1, b :: bs => (readBits n bs).map fun (v, rest) => ((if b then 1 else 0) + 2 * v, rest)
  | _ + 1, [] => none

/-! ## ASCII & RFC 3629 UTF-8 -/

/-- Raw bytes of an ASCII string literal (low 8 bits per `Char`). -/
def ascii (s : String) : Bytes :=
  s.toList.map fun c => byte c.toNat

/-- RFC 3629 §3 UTF-8 encoding of one Unicode scalar value `c : Char`
    (`Char` excludes UTF-16 surrogates `U+D800..U+DFFF` and code points above `U+10FFFF`). -/
def utf8Char (c : Char) : Bytes :=
  let n := c.toNat
  if n < 0x80 then
    [byte n]
  else if n < 0x800 then
    [byte (0xc0 + n / 64), byte (0x80 + n % 64)]
  else if n < 0x10000 then
    [byte (0xe0 + n / 4096), byte (0x80 + n / 64 % 64), byte (0x80 + n % 64)]
  else
    [byte (0xf0 + n / 262144), byte (0x80 + n / 4096 % 64),
     byte (0x80 + n / 64 % 64), byte (0x80 + n % 64)]

/-- RFC 3629 UTF-8 byte sequence of `cs`. -/
def utf8 (cs : List Char) : Bytes :=
  cs.flatMap utf8Char

/-- `bs` is well-formed UTF-8 (RFC 3629 §3–§4: shortest-form scalar values, no surrogates). -/
def ValidUtf8 (bs : Bytes) : Prop :=
  ∃ cs : List Char, utf8 cs = bs

end Specs.Codec
