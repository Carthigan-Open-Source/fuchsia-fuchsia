/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA
public import Specs.Dsl.SepLogic

/-!
# OS- & ABI-Parametric AArch64 Subroutine Hoare Specifications (`Specs.Dsl.Core`)

- **Role:** Opt-in OS-independent library specification vocabulary (`Lib::Specs`, `Role::Spec`,
  `0` `Arm64.Trusted.Linux` / `Process` / `Syscalls` / `ProofLib` / `Iris` imports, `0` theorems).
  Isolated via `LIBRARY_SPEC_MODULES`.
- **Purpose:** Defines configurable AArch64 calling-convention policies (`X18Policy`, `TpidrPolicy`,
  `AbiPolicy`, `CalleeSavedPreserved`, `CallingConventionPreservedWith`,
  `CallingConventionPreserved`, `Returned`, `SubroutineStop`, `AapcsEntry`), OS-parametric
  relational subroutine specifications (`SpecFor`, `BaseSpecFor`, `ToBaseSpecFor`,
  `SubroutineOutcomeWith`), and framed total-correctness subroutine judgments (`subroutine_ok_with`)
  parameterized by an arbitrary `CpuProgram` and `AbiPolicy` with no Linux `WellFormedEntry`
  precondition. Linux-specific wrappers (`WellFormedEntry`, `Program.pureMem`, `ElfLib`) live in
  `Specs.Dsl.Linux`.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Dsl

open Arm64
open scoped Specs.Dsl

/-! ## Configurable AArch64 ABI Policy (`X18Policy`, `TpidrPolicy`, `AbiPolicy`) -/

/-- Platform register `X18` calling-convention policy:
    - `callerClobbered`: Linux/SysV AAPCS64 (callees may clobber `X18`).
    - `reserved`: platform-reserved `X18` (`-Zfixed-x18` on Fuchsia/Zircon, `-ffixed-x18`
      ShadowCallStack on Android, Apple arm64, Windows arm64): callees must preserve `X18`. -/
inductive X18Policy where
  | callerClobbered
  | reserved
  deriving DecidableEq, Repr, Inhabited, BEq

/-- Thread-pointer register `TPIDR_EL0` calling-convention policy:
    - `unconstrained`: callees are not constrained on `TPIDR_EL0` by the calling convention
      (e.g. cooperative context switchers or specs that constrain `tpidrEl0` explicitly).
    - `preserved`: callees must preserve `TPIDR_EL0` across calls. -/
inductive TpidrPolicy where
  | unconstrained
  | preserved
  deriving DecidableEq, Repr, Inhabited, BEq

/-- Calling-convention policy for `CallingConventionPreservedWith` and `subroutine_ok_with`. -/
structure AbiPolicy where
  /-- Policy for platform register `X18`. -/
  x18   : X18Policy := .callerClobbered
  /-- Policy for thread-pointer register `TPIDR_EL0`. -/
  tpidr : TpidrPolicy := .unconstrained
  deriving DecidableEq, Repr, Inhabited, BEq

namespace AbiPolicy

/-- Standard Linux/SysV AAPCS64 policy (`X18` caller-clobbered, `TPIDR_EL0` unconstrained). -/
def sysv : AbiPolicy := { x18 := .callerClobbered, tpidr := .unconstrained }

/-- Platform-reserved `X18` policy (`-Zfixed-x18` / `-ffixed-x18`; `TPIDR_EL0` unconstrained). -/
def fixedX18 : AbiPolicy := { x18 := .reserved, tpidr := .unconstrained }

/-- Platform-reserved `X18` and `TPIDR_EL0`-preserving policy. -/
def fixedX18PreserveTpidr : AbiPolicy := { x18 := .reserved, tpidr := .preserved }

end AbiPolicy

/-- Obligation imposed by `X18Policy` between entry state `s0` and return state `sf`. -/
def X18Policy.Preserved {OsExt VmExt : Type} (p : X18Policy)
    (s0 sf : CpuState OsExt VmExt) : Prop :=
  match p with
  | .callerClobbered => True
  | .reserved => sf.readReg64 (.gpr 18#5) = s0.readReg64 (.gpr 18#5)

/-- Obligation imposed by `TpidrPolicy` between entry state `s0` and return state `sf`. -/
def TpidrPolicy.Preserved {OsExt VmExt : Type} (p : TpidrPolicy)
    (s0 sf : CpuState OsExt VmExt) : Prop :=
  match p with
  | .unconstrained => True
  | .preserved => sf.tpidrEl0 = s0.tpidrEl0

/-- Combined `AbiPolicy` preservation obligations between entry state `s0` and return state `sf`. -/
def AbiPolicyPreserved {OsExt VmExt : Type} (abi : AbiPolicy)
    (s0 sf : CpuState OsExt VmExt) : Prop :=
  abi.x18.Preserved s0 sf ∧ abi.tpidr.Preserved s0 sf

/-! ## AAPCS64 Calling Convention & Return State -/

/-- Snapshot of the 8 AAPCS64 callee-saved SIMD registers (`D8..D15`, low 64 bits of `V8..V15`). -/
def calleeSavedVRegs {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    BitVec 64 × BitVec 64 × BitVec 64 × BitVec 64 × BitVec 64 × BitVec 64 × BitVec 64 × BitVec 64 :=
  ((s.vregs.read 8#5).truncate 64,  (s.vregs.read 9#5).truncate 64,
   (s.vregs.read 10#5).truncate 64, (s.vregs.read 11#5).truncate 64,
   (s.vregs.read 12#5).truncate 64, (s.vregs.read 13#5).truncate 64,
   (s.vregs.read 14#5).truncate 64, (s.vregs.read 15#5).truncate 64)

/-- AAPCS64 callee-saved registers have identical values in `s0` and `sf`:
    general-purpose registers `X19..X28`, frame pointer `X29` (`fp`), and the low 64 bits
    (`D8..D15`) of SIMD registers `V8..V15`. -/
def CalleeSavedPreserved {OsExt VmExt : Type} (s0 sf : CpuState OsExt VmExt) : Prop :=
  sf.readReg64 (.gpr 19#5) = s0.readReg64 (.gpr 19#5) ∧
  sf.readReg64 (.gpr 20#5) = s0.readReg64 (.gpr 20#5) ∧
  sf.readReg64 (.gpr 21#5) = s0.readReg64 (.gpr 21#5) ∧
  sf.readReg64 (.gpr 22#5) = s0.readReg64 (.gpr 22#5) ∧
  sf.readReg64 (.gpr 23#5) = s0.readReg64 (.gpr 23#5) ∧
  sf.readReg64 (.gpr 24#5) = s0.readReg64 (.gpr 24#5) ∧
  sf.readReg64 (.gpr 25#5) = s0.readReg64 (.gpr 25#5) ∧
  sf.readReg64 (.gpr 26#5) = s0.readReg64 (.gpr 26#5) ∧
  sf.readReg64 (.gpr 27#5) = s0.readReg64 (.gpr 27#5) ∧
  sf.readReg64 (.gpr 28#5) = s0.readReg64 (.gpr 28#5) ∧
  sf.readReg64 Reg.fp = s0.readReg64 Reg.fp ∧
  calleeSavedVRegs sf = calleeSavedVRegs s0

/-- AAPCS64 calling-convention register preservation between entry state `s0` and return state `sf`:
    stack pointer `sp` and callee-saved registers (`X19..X29`, `D8..D15`) are preserved. -/
def CallingConventionPreserved {OsExt VmExt : Type} (s0 sf : CpuState OsExt VmExt) : Prop :=
  sf.sp = s0.sp ∧
  CalleeSavedPreserved s0 sf

/-- ABI-policy-parametric calling-convention preservation between entry state `s0` and return
    state `sf`: preserves `sp`, `X19..X29`, `D8..D15`, plus `X18` / `TPIDR_EL0` as configured by
    `abi`. -/
def CallingConventionPreservedWith {OsExt VmExt : Type} (abi : AbiPolicy)
    (s0 sf : CpuState OsExt VmExt) : Prop :=
  CallingConventionPreserved s0 sf ∧ AbiPolicyPreserved abi s0 sf

/-- The machine has returned to the caller of entry state `s0`: `pc` equals `s0.readReg64 Reg.lr`,
    the stack pointer `sp` is restored to `s0.sp`, and `status = .Running`. -/
def Returned {OsExt VmExt : Type} (s0 s : CpuState OsExt VmExt) : Prop :=
  s.pc = s0.readReg64 Reg.lr ∧ s.sp = s0.sp ∧ s.status = .Running

/-- Terminal stopping condition for a subroutine entered at `s0`. -/
def SubroutineStop {OsExt VmExt : Type} (s0 s : CpuState OsExt VmExt) : Prop :=
  Returned s0 s ∨ s.status = .Panicked ∨ (∃ code, s.status = .Exited code) ∨ s.status = .OutOfMemory

/-- Standard AAPCS64 subroutine entry invariant: the machine is `.Running` at `entry_pc` with a
    16-byte-aligned stack pointer (`s0.spAligned = true`). -/
def AapcsEntry {OsExt VmExt : Type} (s0 : CpuState OsExt VmExt) (entry_pc : BitVec 64) : Prop :=
  s0.pc = entry_pc ∧ s0.status = .Running ∧ s0.spAligned = true

/-! ## OS- & ABI-Parametric Relational Specifications (`SpecFor`, `subroutine_ok_with`) -/

/-- Separation-logic specification over `CpuState OsExt VmExt`, parameterized by logical ghost
    state `α` (defaulting to `Unit`). -/
structure SpecFor (OsExt : Type := Unit) (VmExt : Type := Unit) (α : Type := Unit) where
  pre     : α → CpuState OsExt VmExt → SepProp
  post    : α → CpuState OsExt VmExt → CpuState OsExt VmExt → SepProp
  onPanic : α → CpuState OsExt VmExt → CpuState OsExt VmExt → SepProp := fun _ _ _ => ⌜False⌝
  onExit  : α → BitVec 64 → CpuState OsExt VmExt → CpuState OsExt VmExt → SepProp := fun _ _ _ _ => ⌜False⌝
  onOom   : α → CpuState OsExt VmExt → CpuState OsExt VmExt → SepProp := fun _ _ _ => ⌜False⌝

/-- Specification over `CpuState OsExt VmExt` parameterized by the load (base) address `BitVec 64`
    of the containing image. -/
abbrev BaseSpecFor (OsExt : Type := Unit) (VmExt : Type := Unit) (α : Type := Unit) : Type :=
  BitVec 64 → SpecFor OsExt VmExt α

/-- Lift either a position-independent `SpecFor` or a base-parameterized `BaseSpecFor` into a
    `BaseSpecFor`. -/
class ToBaseSpecFor (OsExt VmExt : Type) (σ : Type) (α : outParam Type) where
  toBaseSpec : σ → BaseSpecFor OsExt VmExt α

instance instToBaseSpecForSpec {OsExt VmExt α : Type} :
    ToBaseSpecFor OsExt VmExt (SpecFor OsExt VmExt α) α where
  toBaseSpec s := fun _ => s

instance instToBaseSpecForBase {OsExt VmExt α : Type} :
    ToBaseSpecFor OsExt VmExt (BaseSpecFor OsExt VmExt α) α where
  toBaseSpec s := s

/-- Terminal outcome of a subroutine execution from entry state `s0` to final state `sf` with
    caller frame `R` under calling-convention policy `abi`. -/
def SubroutineOutcomeWith {OsExt VmExt α : Type} [VmMeta VmExt]
    (abi : AbiPolicy) (spec : SpecFor OsExt VmExt α)
    (x : α) (R : SepProp) (s0 sf : CpuState OsExt VmExt) : Prop :=
  (Returned s0 sf ∧ CallingConventionPreservedWith abi s0 sf ∧ (sf.mem ⊨ spec.post x s0 sf ∗ R)) ∨
  (sf.status = .Panicked ∧ (sf.mem ⊨ spec.onPanic x s0 sf ∗ R)) ∨
  (∃ code, sf.status = .Exited code ∧ (sf.mem ⊨ spec.onExit x code s0 sf ∗ R)) ∨
  (sf.status = .OutOfMemory ∧ (sf.mem ⊨ spec.onOom x s0 sf ∗ R))

/-- OS- and ABI-parametric framed total-correctness AArch64 subroutine Hoare triple under an
    arbitrary `prog : CpuProgram OsExt VmExt`, with no Linux `WellFormedEntry` precondition
    (an optional `entryInv` defaults to `fun _ => True`). -/
def subroutine_ok_with {OsExt VmExt α : Type} [VmMeta VmExt]
    (abi : AbiPolicy) (prog : CpuProgram OsExt VmExt)
    (codeLoaded : Mem VmExt → Prop) (entry_pc : BitVec 64)
    (spec : SpecFor OsExt VmExt α)
    (entryInv : CpuState OsExt VmExt → Prop := fun _ => True) : Prop :=
  ∀ (x : α) (R : SepProp) (s0 : CpuState OsExt VmExt),
    AapcsEntry s0 entry_pc →
    entryInv s0 →
    codeLoaded s0.mem →
    (s0.mem ⊨ spec.pre x s0 ∗ R) →
    ∃ sf, Steps prog s0 sf ∧ SubroutineOutcomeWith abi spec x R s0 sf

end Specs.Dsl
