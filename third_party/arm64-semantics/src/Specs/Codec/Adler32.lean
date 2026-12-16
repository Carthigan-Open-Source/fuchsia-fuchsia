/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

/-!
# Adler-32 Checksum (`Specs.Codec.Adler32`)

- **Role:** `Role::Spec` (trusted, 0 theorems). Imports nothing but Lean core.
- **Exports:** `adler32Pure` (RFC 1950 §8.2 Adler-32, the zlib trailer checksum) over
  `List (BitVec 8)`, returning the 64-bit (`uLong`) word that zlib's `adler32` returns.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec

/-- Largest prime smaller than 65536 (`BASE = 65521`). -/
def adlerBase : Nat := 65521

/-- Single-byte Adler-32 state update `(s1, s2) ↦ ((s1 + b) % 65521, (s2 + s1 + b) % 65521)`. -/
def adler32Step (s1 s2 : Nat) (b : BitVec 8) : Nat × Nat :=
  let s1' := (s1 + b.toNat) % adlerBase
  let s2' := (s2 + s1') % adlerBase
  (s1', s2')

/-- Fold `adler32Step` over a sequence of bytes `bs`. -/
def adler32Fold (s1 s2 : Nat) : List (BitVec 8) → Nat × Nat
  | [] => (s1 % adlerBase, s2 % adlerBase)
  | b :: bs =>
    let (s1', s2') := adler32Step (s1 % adlerBase) (s2 % adlerBase) b
    adler32Fold s1' s2' bs

/-- Pack the two 16-bit Adler-32 sums `(s1, s2)` into a 64-bit `uLong` (`s1 | (s2 << 16)`). -/
def adler32Pack (s1 s2 : Nat) : BitVec 64 :=
  BitVec.ofNat 64 (s1 % 65536) ||| (BitVec.ofNat 64 (s2 % 65536) <<< 16)

/-- Pure mathematical Adler-32 specification over a byte slice `bs` starting from `adler`. -/
def adler32Pure (adler : BitVec 64) (bs : List (BitVec 8)) : BitVec 64 :=
  let s1 := (adler &&& 0xffff#64).toNat
  let s2 := ((adler >>> 16) &&& 0xffff#64).toNat
  let (s1', s2') := adler32Fold s1 s2 bs
  adler32Pack s1' s2'

end Specs.Codec
