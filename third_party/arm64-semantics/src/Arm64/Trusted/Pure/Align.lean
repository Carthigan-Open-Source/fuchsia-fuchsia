/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

/-!
# Trusted Pure Page and Alignment Definitions (`Arm64.Trusted.Pure.Align`)

- **Layer / Role**: `Arm64` Trusted Computing Base (`Role::Spec`, `Init`-only pure definitions,
  0 theorems). Safe for import by untrusted `Proofs/Pure/` modules (`D10.A`).
- **Purpose & Key Exports**: AArch64 4 KiB page constants and alignment operations (`Obj.pageSize`,
  `Obj.pageOf`, `Obj.lo12Of`, `Process.pageAlignDown`, `Process.pageAlignUp`, `Process.alignUp16`).
-/

@[expose] public section

namespace Arm64.Obj

/-- Page size (4096 bytes on AArch64). -/
def pageSize : Nat := 4096

/-- Page address (`x & ~0xfff`), clearing the low 12 bits. -/
def pageOf (x : BitVec 64) : BitVec 64 := x &&& 0xfffffffffffff000#64

/-- Intra-page 12-bit offset (`x & 0xfff`). -/
def lo12Of (x : BitVec 64) : BitVec 64 := x &&& 0xfff#64

end Arm64.Obj

namespace Arm64.Process

/-- Round `n` down to a multiple of `Obj.pageSize` (`4096`). -/
def pageAlignDown (n : Nat) : Nat :=
  (n / Obj.pageSize) * Obj.pageSize

/-- Round `n` up to a multiple of `Obj.pageSize` (`4096`). -/
def pageAlignUp (n : Nat) : Nat :=
  ((n + (Obj.pageSize - 1)) / Obj.pageSize) * Obj.pageSize

/-- Round `n` up to a multiple of `16`. -/
def alignUp16 (n : Nat) : Nat :=
  ((n + 15) / 16) * 16

end Arm64.Process
