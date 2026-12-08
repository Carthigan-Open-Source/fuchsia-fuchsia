/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Process
public import Specs.Dsl.Core

/-!
# Linux User-Space AArch64 Subroutine Specifications (`Specs.Dsl.Linux`)

- **Role:** Opt-in Linux library specification wrapper (`Lib::Specs`, `Role::Spec`, `0` `ProofLib` /
  `Iris` imports, `0` theorems). Isolated via `LIBRARY_SPEC_MODULES`.
- **Purpose:** Specializes `Specs.Dsl.Core` to Linux user-space `State` and `Program.pureMem`,
  adding Linux entry well-formedness (`WellFormedEntry`: `UserVaMapped ∧ SigStateInv`), the
  Linux `subroutine_ok` judgment (via `subroutine_ok_with .sysv Program.pureMem`), and static ELF64
  library bindings (`ElfCodeLoaded`, `findSymbolAddr?`, `elfSubroutineOk`, `ElfLib`).
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Dsl

open Arm64 Arm64.Process
open scoped Specs.Dsl

/-! ## Linux User-Space Entry Well-Formedness (`WellFormedEntry`) -/

/-- Canonical 48-bit user virtual-address mapping invariant: every mapped byte in `m` lies
    strictly below `USER_VA_LIMIT` (`2 ^ 48`). -/
def UserVaMapped (m : Memory) : Prop :=
  ∀ a : BitVec 64, (m.perm a).mapped = true → a.toNat < USER_VA_LIMIT

/-- Per-thread signal-mask invariant across `.Running` states: every pending signal bit is
    blocked in `s.sigMask`, and at most `SIGABRT_MASK` (`0x20#64`) is ever pending. -/
def SigStateInv (s : State) : Prop :=
  (s.sigPending &&& ~~~s.sigMask) = 0#64 ∧
  (s.sigPending &&& ~~~SIGABRT_MASK) = 0#64

/-- Entry well-formedness required for AArch64 Linux user-space execution (`Program.pureMem`):
    canonical 48-bit user virtual addresses (`UserVaMapped s.mem`) and signal-mask invariant
    (`SigStateInv s`). -/
def WellFormedEntry (s : State) : Prop :=
  UserVaMapped s.mem ∧ SigStateInv s

/-! ## Linux Relational Specifications (`Spec`, `subroutine_ok`) -/

/-- Separation-logic specification over Linux `State`, parameterized by logical ghost state `α`. -/
abbrev Spec (α : Type := Unit) : Type := SpecFor LinuxOsState LinuxVmMeta α

/-- Linux specification parameterized by the load (base) address `BitVec 64` of the image. -/
abbrev BaseSpec (α : Type := Unit) : Type := BaseSpecFor LinuxOsState LinuxVmMeta α

/-- Lift either a position-independent `Spec α` or a base-parameterized `BaseSpec α` into a
    `BaseSpec α`. -/
abbrev ToBaseSpec (σ : Type) (α : outParam Type) := ToBaseSpecFor LinuxOsState LinuxVmMeta σ α

/-- Terminal outcome of a Linux subroutine execution from entry state `s0` to final state `sf`
    with caller frame `R` under `AbiPolicy.sysv`. -/
def SubroutineOutcome {α : Type} (spec : Spec α) (x : α) (R : SepProp) (s0 sf : State) : Prop :=
  SubroutineOutcomeWith .sysv spec x R s0 sf

/-- Framed total-correctness Linux AAPCS64 subroutine Hoare triple under `Program.pureMem`:
    specializes `subroutine_ok_with` to `AbiPolicy.sysv`, `Program.pureMem`, and
    `WellFormedEntry`. -/
def subroutine_ok {α : Type} (codeLoaded : Memory → Prop) (entry_pc : BitVec 64)
    (spec : Spec α) : Prop :=
  subroutine_ok_with .sysv Program.pureMem codeLoaded entry_pc spec WellFormedEntry

/-! ## Static ELF64 Code Loading & Symbol Contracts (`ElfCodeLoaded`, `ElfLib`) -/

/-- Every read-execute (`Perm.rx`) and read-only (`Perm.ro`) `PT_LOAD` segment of `img` is mapped
    in memory `m` with matching permissions, `isLazyFree = false`, and exact bytes. -/
def ElfCodeLoaded (img : ElfImage) (m : Memory) : Prop :=
  ∀ reg ∈ img.segments, reg.perm = Perm.rx ∨ reg.perm = Perm.ro →
    ∀ i : Nat, (hi : i < reg.bytes.length) →
      let a := reg.start + BitVec.ofNat 64 i
      m.perm a = some reg.perm ∧ m.isLazyFree a = false ∧ m.read8 a = reg.bytes[i]'hi

/-- Look up the virtual address of defined function symbol `sym` in a parsed `ElfImage`. -/
def findSymbolAddr? (img : ElfImage) (sym : String) : Option (BitVec 64) :=
  (img.symbols.find? fun p => p.1 == sym).map Prod.snd

/-- Whole-ELF subroutine contract for symbol `sym` in raw static AArch64 ELF bytes `elfBytes`:
    `ElfImage.parse elfBytes` succeeds with `img`, defines symbol `sym` at `entry`, and
    `subroutine_ok (ElfCodeLoaded img) entry spec` holds under `Program.pureMem`. -/
def elfSubroutineOk {α : Type} (elfBytes : List (BitVec 8)) (sym : String)
    (spec : Spec α) : Prop :=
  ∃ img entry,
    ElfImage.parse elfBytes = .ok img ∧
    findSymbolAddr? img sym = some entry ∧
    subroutine_ok (ElfCodeLoaded img) entry spec

/-- A static AArch64 ELF64 binary viewed as a library of callable symbols. -/
structure ElfLib where
  /-- Raw ELF64 (`ET_EXEC`) bytes (typically embedded via `file_bytes% ... sha256 ...`). -/
  bytes : List (BitVec 8)

namespace ElfLib

/-- Symbol `sym` in `lib` satisfies `spec` (either `Spec α` or `BaseSpec α`, evaluated at
    `img.phdrVaddr` when base-parameterized) under `Program.pureMem`. -/
def subroutineOk {σ α : Type} [ToBaseSpec σ α] (lib : ElfLib) (sym : String) (spec : σ) : Prop :=
  ∃ img entry,
    ElfImage.parse lib.bytes = .ok img ∧
    findSymbolAddr? img sym = some entry ∧
    subroutine_ok (ElfCodeLoaded img) entry (ToBaseSpecFor.toBaseSpec spec img.phdrVaddr)

end ElfLib

end Specs.Dsl
