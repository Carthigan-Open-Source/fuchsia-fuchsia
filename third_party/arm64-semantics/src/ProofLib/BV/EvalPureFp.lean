/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Semantics
public import ProofLib.BV.Regs

/-!
# Scalar Floating-Point and Integer↔FP Pure Evaluators (`ProofLib.BV.EvalPureFp`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, `Init`-only).
- **Purpose**: Total computable pure evaluators `eval*Pure?` over `(pc, MachineRegs)` and
  `Arm64.CpuProgram.evalInst` soundness theorems for modeled scalar IEEE-754 floating-point
  and integer↔floating-point instructions:
  - 1-source scalar FP (`fpDataProc1`: `FMOV` reg-reg, `FCVT` `S`↔`D`, `FABS`, `FNEG`, `FSQRT`,
    and `FRINT{N,P,M,Z,A,X,I}`),
  - 2-source scalar FP (`fpDataProc2`: `FMUL`, `FDIV`, `FADD`, `FSUB`, `FMAX`, `FMIN`,
    `FMAXNM`, `FMINNM`, `FNMUL`),
  - Conditional scalar FP compare (`fpCondCompare`: `FCCMP`, `FCCMPE`),
  - Conditional scalar FP select (`fpCondSelect`: `FCSEL`),
  - 3-source fused multiply-add (`fpDataProc3`: `FMADD`, `FMSUB`, `FNMADD`, `FNMSUB`),
  - Fixed-point FP↔integer conversions (`fpFixedConv`: `FCVTZS`/`FCVTZU`, `SCVTF`/`UCVTF`),
  - Integer↔FP conversions in `.fmovGprVec` (`FCVT{N,P,M,Z,A}{S,U}`, `SCVTF`/`UCVTF`).
-/

public section

set_option autoImplicit false

namespace Carbon

open Arm64

/-! ## State-Update Bridge Helpers -/

private theorem writeVReg32_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : BitVec 5) (val : BitVec 32) :
    (s.writeVReg32 rd val).advancePC =
      (((MachineRegs.ofState s).writeVReg32 rd val).applyToState s).setPC (pc + 4#64) := by
  have h1 : ((MachineRegs.ofState s).writeVReg32 rd val).applyToState s = s.writeVReg32 rd val := by
    rw [← MachineRegs.ofState_writeVReg32]
    exact MachineRegs.applyToState_ofState (s.writeVReg32 rd val)
  rw [h1]
  simp [CpuState.advancePC, CpuState.setPC, CpuState.writeVReg32, CpuState.writeVReg128, hpc]

private theorem writeVReg64_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : BitVec 5) (val : BitVec 64) :
    (s.writeVReg64 rd val).advancePC =
      (((MachineRegs.ofState s).writeVReg64 rd val).applyToState s).setPC (pc + 4#64) := by
  have h1 : ((MachineRegs.ofState s).writeVReg64 rd val).applyToState s = s.writeVReg64 rd val := by
    rw [← MachineRegs.ofState_writeVReg64]
    exact MachineRegs.applyToState_ofState (s.writeVReg64 rd val)
  rw [h1]
  simp [CpuState.advancePC, CpuState.setPC, CpuState.writeVReg64, CpuState.writeVReg128, hpc]

private theorem writeVReg32_orFpsr_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : BitVec 5) (val : BitVec 32) (flags : BitVec 32) :
    ((s.writeVReg32 rd val).orFpsr flags).advancePC =
      ((((MachineRegs.ofState s).writeVReg32 rd val).orFpsr flags).applyToState s).setPC (pc + 4#64) := by
  have h1 : (((MachineRegs.ofState s).writeVReg32 rd val).orFpsr flags).applyToState s =
      (s.writeVReg32 rd val).orFpsr flags := by
    rw [← MachineRegs.ofState_writeVReg32, ← MachineRegs.ofState_orFpsr]
    exact MachineRegs.applyToState_ofState ((s.writeVReg32 rd val).orFpsr flags)
  rw [h1]
  simp [CpuState.advancePC, CpuState.setPC, CpuState.writeVReg32, CpuState.writeVReg128, CpuState.orFpsr, hpc]

private theorem writeVReg64_orFpsr_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : BitVec 5) (val : BitVec 64) (flags : BitVec 32) :
    ((s.writeVReg64 rd val).orFpsr flags).advancePC =
      ((((MachineRegs.ofState s).writeVReg64 rd val).orFpsr flags).applyToState s).setPC (pc + 4#64) := by
  have h1 : (((MachineRegs.ofState s).writeVReg64 rd val).orFpsr flags).applyToState s =
      (s.writeVReg64 rd val).orFpsr flags := by
    rw [← MachineRegs.ofState_writeVReg64, ← MachineRegs.ofState_orFpsr]
    exact MachineRegs.applyToState_ofState ((s.writeVReg64 rd val).orFpsr flags)
  rw [h1]
  simp [CpuState.advancePC, CpuState.setPC, CpuState.writeVReg64, CpuState.writeVReg128, CpuState.orFpsr, hpc]

private theorem writeReg64_orFpsr_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : Reg) (val : BitVec 64) (flags : BitVec 32) :
    ((s.writeReg64 rd val).orFpsr flags).advancePC =
      ((((MachineRegs.ofState s).writeReg64 rd val).orFpsr flags).applyToState s).setPC (pc + 4#64) := by
  have h1 : (((MachineRegs.ofState s).writeReg64 rd val).orFpsr flags).applyToState s =
      (s.writeReg64 rd val).orFpsr flags := by
    rw [← MachineRegs.ofState_writeReg64, ← MachineRegs.ofState_orFpsr]
    have h2 := MachineRegs.applyToState_ofState ((s.writeReg64 rd val).orFpsr flags)
    have hsame : (MachineRegs.ofState ((s.writeReg64 rd val).orFpsr flags)).applyToState s =
        (MachineRegs.ofState ((s.writeReg64 rd val).orFpsr flags)).applyToState
          ((s.writeReg64 rd val).orFpsr flags) := by
      cases rd with
      | sp => rfl
      | xzr => rfl
      | gpr idx =>
        simp only [MachineRegs.applyToState, CpuState.orFpsr, CpuState.writeReg64]
        congr 1
        apply RegFile.ext
        funext i
        by_cases hi : i == 31#5
        · simp only [hi, ↓reduceIte, RegFile.write]
          by_cases h31 : idx == 31#5
          · simp [h31]
          · simp only [h31, Bool.false_eq_true, ↓reduceIte]
            have hne : (31#5 : BitVec 5) ≠ idx := fun heq => h31 (beq_iff_eq.mpr heq.symm)
            simp [hne]
        · simp [hi]
    exact hsame.trans h2
  rw [h1]
  cases rd <;>
    simp [CpuState.advancePC, CpuState.setPC, CpuState.writeReg64, CpuState.orFpsr, hpc]

private theorem writeReg32_orFpsr_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : Reg) (val : BitVec 32) (flags : BitVec 32) :
    ((s.writeReg32 rd val).orFpsr flags).advancePC =
      ((((MachineRegs.ofState s).writeReg32 rd val).orFpsr flags).applyToState s).setPC (pc + 4#64) :=
  writeReg64_orFpsr_advancePC_sound hpc rd (val.zeroExtend 64) flags

private theorem setPState_orFpsr_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (ps : PState) (flags : BitVec 32) :
    ((s.setPState ps).orFpsr flags).advancePC =
      ((((MachineRegs.ofState s).setPState ps).orFpsr flags).applyToState s).setPC (pc + 4#64) := by
  have h1 : (((MachineRegs.ofState s).setPState ps).orFpsr flags).applyToState s =
      (s.setPState ps).orFpsr flags := by
    rw [← MachineRegs.ofState_setPState, ← MachineRegs.ofState_orFpsr]
    exact MachineRegs.applyToState_ofState ((s.setPState ps).orFpsr flags)
  rw [h1]
  simp [CpuState.advancePC, CpuState.setPC, CpuState.setPState, CpuState.orFpsr, hpc]

/-! ## Pure Scalar FP & Integer↔FP Evaluators over `(pc, MachineRegs)` -/

/-- Pure evaluator for `.fpDataProc1` (`FMOV` reg-reg, `FCVT` `S`↔`D`, `FABS`, `FNEG`, `FSQRT`,
    and `FRINT{N,P,M,Z,A,X,I}` for single and double precision) over `MachineRegs`. -/
@[expose] def evalFpDataProc1Pure? (pc : BitVec 64) (ftype : BitVec 2) (opcode : BitVec 6)
    (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if opcode == 0b000000#6 then
    if ftype == 0b00#2 then
      some (pc + 4#64, rb.writeVReg32 rd (rb.readVReg32 rn))
    else if ftype == 0b01#2 then
      some (pc + 4#64, rb.writeVReg64 rd (rb.readVReg64 rn))
    else
      none
  else if ftype == 0b00#2 && opcode == 0b000101#6 then
    let x := rb.readVReg32 rn
    some (pc + 4#64, (rb.writeVReg64 rd (evalFpCvt32To64 x)).orFpsr (evalFpCvt32To64Flags x))
  else if ftype == 0b01#2 && opcode == 0b000100#6 then
    let x := rb.readVReg64 rn
    some (pc + 4#64, (rb.writeVReg32 rd (evalFpCvt64To32 x)).orFpsr (evalFpCvt64To32Flags x))
  else if opcode == 0b000001#6 || opcode == 0b000010#6 then
    if ftype == 0b00#2 then
      some (pc + 4#64, rb.writeVReg32 rd (evalFp1Op32 opcode (rb.readVReg32 rn)))
    else if ftype == 0b01#2 then
      some (pc + 4#64, rb.writeVReg64 rd (evalFp1Op64 opcode (rb.readVReg64 rn)))
    else
      none
  else if opcode == 0b000011#6 ||
      opcode == 0b001000#6 || opcode == 0b001001#6 || opcode == 0b001010#6 ||
      opcode == 0b001011#6 || opcode == 0b001100#6 || opcode == 0b001110#6 ||
      opcode == 0b001111#6 then
    if ftype == 0b00#2 then
      let x := rb.readVReg32 rn
      some (pc + 4#64, (rb.writeVReg32 rd (evalFp1Op32 opcode x)).orFpsr (evalFp1OpFlags32 opcode x))
    else if ftype == 0b01#2 then
      let x := rb.readVReg64 rn
      some (pc + 4#64, (rb.writeVReg64 rd (evalFp1Op64 opcode x)).orFpsr (evalFp1OpFlags64 opcode x))
    else
      none
  else
    none

/-- Pure evaluator for `.fpDataProc2` (`FMUL`, `FDIV`, `FADD`, `FSUB`, `FMAX`, `FMIN`,
    `FMAXNM`, `FMINNM`, `FNMUL` for single and double precision) over `MachineRegs`. -/
@[expose] def evalFpDataProc2Pure? (pc : BitVec 64) (ftype : BitVec 2) (rm : VReg)
    (opcode : BitVec 4) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if opcode <= 0b1000#4 then
    if ftype == 0b00#2 then
      let vn := rb.readVReg32 rn
      let vm := rb.readVReg32 rm
      some (pc + 4#64,
        (rb.writeVReg32 rd (evalFp2Op32 opcode vn vm)).orFpsr (evalFp2OpFlags32 opcode vn vm))
    else if ftype == 0b01#2 then
      let vn := rb.readVReg64 rn
      let vm := rb.readVReg64 rm
      some (pc + 4#64,
        (rb.writeVReg64 rd (evalFp2Op64 opcode vn vm)).orFpsr (evalFp2OpFlags64 opcode vn vm))
    else
      none
  else
    none

/-- Pure evaluator for `.fpCondCompare` (`FCCMP` and `FCCMPE` for single and double precision)
    over `MachineRegs`. Keeps `if ConditionHolds ...` inside `setPState` and `orFpsr` so
    symbolic flags still yield a syntactic `some (pc + 4#64, rb')`. -/
@[expose] def evalFpCondComparePure? (pc : BitVec 64) (ftype : BitVec 2) (rm : VReg)
    (cond : BitVec 4) (rn : VReg) (op : Bool) (nzcv : BitVec 4) (rb : MachineRegs) :
    Option (BitVec 64 × MachineRegs) :=
  if ftype == 0b00#2 then
    let holds := ConditionHolds (CondCode.ofBits cond) rb.pstate
    let lhs := rb.readVReg32 rn
    let rhs := rb.readVReg32 rm
    let ps := if holds then evalFpCmp32 op lhs rhs else PState.ofBits4 nzcv
    let flags := if holds then evalFpCmpFlags32 op lhs rhs else 0#32
    some (pc + 4#64, (rb.setPState ps).orFpsr flags)
  else if ftype == 0b01#2 then
    let holds := ConditionHolds (CondCode.ofBits cond) rb.pstate
    let lhs := rb.readVReg64 rn
    let rhs := rb.readVReg64 rm
    let ps := if holds then evalFpCmp64 op lhs rhs else PState.ofBits4 nzcv
    let flags := if holds then evalFpCmpFlags64 op lhs rhs else 0#32
    some (pc + 4#64, (rb.setPState ps).orFpsr flags)
  else
    none

/-- Pure evaluator for `.fpCondSelect` (`FCSEL` for single and double precision) over `MachineRegs`.
    Keeps `if ConditionHolds ...` inside `writeVReg32`/`writeVReg64` so symbolic flags still
    yield a syntactic `some (pc + 4#64, rb')`. -/
@[expose] def evalFpCondSelectPure? (pc : BitVec 64) (ftype : BitVec 2) (rm : VReg)
    (cond : BitVec 4) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let holds := ConditionHolds (CondCode.ofBits cond) rb.pstate
  if ftype == 0b00#2 then
    some (pc + 4#64, rb.writeVReg32 rd (if holds then rb.readVReg32 rn else rb.readVReg32 rm))
  else if ftype == 0b01#2 then
    some (pc + 4#64, rb.writeVReg64 rd (if holds then rb.readVReg64 rn else rb.readVReg64 rm))
  else
    none

/-- Pure evaluator for `.fpDataProc3` (`FMADD`, `FMSUB`, `FNMADD`, `FNMSUB` for single and double
    precision) over `MachineRegs`. -/
@[expose] def evalFpDataProc3Pure? (pc : BitVec 64) (ftype : BitVec 2) (o1 : Bool) (rm : VReg)
    (o0 : Bool) (ra rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if ftype == 0b00#2 then
    let vn := rb.readVReg32 rn
    let vm := rb.readVReg32 rm
    let va := rb.readVReg32 ra
    some (pc + 4#64,
      (rb.writeVReg32 rd (evalFp3Op32 o1 o0 vn vm va)).orFpsr (evalFp3OpFlags32 o1 o0 vn vm va))
  else if ftype == 0b01#2 then
    let vn := rb.readVReg64 rn
    let vm := rb.readVReg64 rm
    let va := rb.readVReg64 ra
    some (pc + 4#64,
      (rb.writeVReg64 rd (evalFp3Op64 o1 o0 vn vm va)).orFpsr (evalFp3OpFlags64 o1 o0 vn vm va))
  else
    none

/-- Pure evaluator for `.fpFixedConv` (fixed-point `FCVTZS`/`FCVTZU` and `SCVTF`/`UCVTF` between
    32/64-bit GPRs and single/double-precision FP registers) over `MachineRegs`. -/
@[expose] def evalFpFixedConvPure? (pc : BitVec 64) (sf : Bool) (ftype rmode : BitVec 2)
    (opcode : BitVec 3) (scale : BitVec 6) (rn rd : VReg) (rb : MachineRegs) :
    Option (BitVec 64 × MachineRegs) :=
  if !sf && !scale.getLsbD 5 then
    none
  else
    let fbits := 64 - scale.toNat
    if rmode == 0b11#2 && (opcode == 0b000#3 || opcode == 0b001#3) then
      let unsigned := opcode == 0b001#3
      let dstReg := Reg.fromZRBits rd
      if !sf && ftype == 0b00#2 then
        let x := rb.readVReg32 rn
        some (pc + 4#64,
          (rb.writeReg32 dstReg (evalFpToIntRound32_32 unsigned .RTZ fbits x)).orFpsr
            (evalFpToIntRoundFlags32_32 unsigned .RTZ fbits x))
      else if sf && ftype == 0b00#2 then
        let x := rb.readVReg32 rn
        some (pc + 4#64,
          (rb.writeReg64 dstReg (evalFpToIntRound64_32 unsigned .RTZ fbits x)).orFpsr
            (evalFpToIntRoundFlags64_32 unsigned .RTZ fbits x))
      else if !sf && ftype == 0b01#2 then
        let x := rb.readVReg64 rn
        some (pc + 4#64,
          (rb.writeReg32 dstReg (evalFpToIntRound32_64 unsigned .RTZ fbits x)).orFpsr
            (evalFpToIntRoundFlags32_64 unsigned .RTZ fbits x))
      else if sf && ftype == 0b01#2 then
        let x := rb.readVReg64 rn
        some (pc + 4#64,
          (rb.writeReg64 dstReg (evalFpToIntRound64_64 unsigned .RTZ fbits x)).orFpsr
            (evalFpToIntRoundFlags64_64 unsigned .RTZ fbits x))
      else
        none
    else if rmode == 0b00#2 && (opcode == 0b010#3 || opcode == 0b011#3) then
      let unsigned := opcode == 0b011#3
      let srcReg := Reg.fromZRBits rn
      if !sf && ftype == 0b00#2 then
        let x := rb.readReg32 srcReg
        some (pc + 4#64,
          (rb.writeVReg32 rd (evalFixedToFp32_32 unsigned fbits x)).orFpsr
            (evalFixedToFpFlags32_32 unsigned fbits x))
      else if sf && ftype == 0b00#2 then
        let x := rb.readReg64 srcReg
        some (pc + 4#64,
          (rb.writeVReg32 rd (evalFixedToFp32_64 unsigned fbits x)).orFpsr
            (evalFixedToFpFlags32_64 unsigned fbits x))
      else if !sf && ftype == 0b01#2 then
        let x := rb.readReg32 srcReg
        some (pc + 4#64,
          (rb.writeVReg64 rd (evalFixedToFp64_32 unsigned fbits x)).orFpsr
            (evalFixedToFpFlags64_32 unsigned fbits x))
      else if sf && ftype == 0b01#2 then
        let x := rb.readReg64 srcReg
        some (pc + 4#64,
          (rb.writeVReg64 rd (evalFixedToFp64_64 unsigned fbits x)).orFpsr
            (evalFixedToFpFlags64_64 unsigned fbits x))
      else
        none
    else
      none

/-- Pure evaluator for the integer↔floating-point conversion cases of `.fmovGprVec`
    (`FCVT{N,P,M,Z,A}{S,U}` and `SCVTF`/`UCVTF` between 32/64-bit GPRs and single/double-precision
    FP registers) over `MachineRegs`. -/
@[expose] def evalFmovGprVecConvPure? (pc : BitVec 64) (sf : Bool) (ftype rmode : BitVec 2)
    (opcode : BitVec 3) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if opcode == 0b000#3 || opcode == 0b001#3 then
    let unsigned := opcode == 0b001#3
    let dstReg := Reg.fromZRBits rd
    if !sf && ftype == 0b00#2 then
      let x := rb.readVReg32 rn
      some (pc + 4#64,
        (rb.writeReg32 dstReg (evalFpToInt32_32 unsigned rmode x)).orFpsr
          (evalFpToIntFlags32_32 unsigned rmode x))
    else if sf && ftype == 0b00#2 then
      let x := rb.readVReg32 rn
      some (pc + 4#64,
        (rb.writeReg64 dstReg (evalFpToInt64_32 unsigned rmode x)).orFpsr
          (evalFpToIntFlags64_32 unsigned rmode x))
    else if !sf && ftype == 0b01#2 then
      let x := rb.readVReg64 rn
      some (pc + 4#64,
        (rb.writeReg32 dstReg (evalFpToInt32_64 unsigned rmode x)).orFpsr
          (evalFpToIntFlags32_64 unsigned rmode x))
    else if sf && ftype == 0b01#2 then
      let x := rb.readVReg64 rn
      some (pc + 4#64,
        (rb.writeReg64 dstReg (evalFpToInt64_64 unsigned rmode x)).orFpsr
          (evalFpToIntFlags64_64 unsigned rmode x))
    else
      none
  else if rmode == 0b00#2 && (opcode == 0b100#3 || opcode == 0b101#3) then
    let unsigned := opcode == 0b101#3
    let dstReg := Reg.fromZRBits rd
    if !sf && ftype == 0b00#2 then
      let x := rb.readVReg32 rn
      some (pc + 4#64,
        (rb.writeReg32 dstReg (evalFpToIntRound32_32 unsigned .RNA 0 x)).orFpsr
          (evalFpToIntRoundFlags32_32 unsigned .RNA 0 x))
    else if sf && ftype == 0b00#2 then
      let x := rb.readVReg32 rn
      some (pc + 4#64,
        (rb.writeReg64 dstReg (evalFpToIntRound64_32 unsigned .RNA 0 x)).orFpsr
          (evalFpToIntRoundFlags64_32 unsigned .RNA 0 x))
    else if !sf && ftype == 0b01#2 then
      let x := rb.readVReg64 rn
      some (pc + 4#64,
        (rb.writeReg32 dstReg (evalFpToIntRound32_64 unsigned .RNA 0 x)).orFpsr
          (evalFpToIntRoundFlags32_64 unsigned .RNA 0 x))
    else if sf && ftype == 0b01#2 then
      let x := rb.readVReg64 rn
      some (pc + 4#64,
        (rb.writeReg64 dstReg (evalFpToIntRound64_64 unsigned .RNA 0 x)).orFpsr
          (evalFpToIntRoundFlags64_64 unsigned .RNA 0 x))
    else
      none
  else if rmode == 0b00#2 && (opcode == 0b010#3 || opcode == 0b011#3) then
    let unsigned := opcode == 0b011#3
    let srcReg := Reg.fromZRBits rn
    if !sf && ftype == 0b00#2 then
      let x := rb.readReg32 srcReg
      some (pc + 4#64,
        (rb.writeVReg32 rd (evalIntToFp32_32 unsigned x)).orFpsr
          (evalIntToFpFlags32_32 unsigned x))
    else if sf && ftype == 0b00#2 then
      let x := rb.readReg64 srcReg
      some (pc + 4#64,
        (rb.writeVReg32 rd (evalIntToFp32_64 unsigned x)).orFpsr
          (evalIntToFpFlags32_64 unsigned x))
    else if !sf && ftype == 0b01#2 then
      let x := rb.readReg32 srcReg
      some (pc + 4#64,
        (rb.writeVReg64 rd (evalIntToFp64_32 unsigned x)).orFpsr
          (evalIntToFpFlags64_32 unsigned x))
    else if sf && ftype == 0b01#2 then
      let x := rb.readReg64 srcReg
      some (pc + 4#64,
        (rb.writeVReg64 rd (evalIntToFp64_64 unsigned x)).orFpsr
          (evalIntToFpFlags64_64 unsigned x))
    else
      none
  else
    none

/-! ## Soundness Theorems -/

private theorem fp1Op_round_cond_eq (opcode : BitVec 6) :
    (opcode == 0b000011#6 ||
      opcode == 0b001000#6 || opcode == 0b001001#6 || opcode == 0b001010#6 ||
      opcode == 0b001011#6 || opcode == 0b001100#6 || opcode == 0b001110#6 ||
      opcode == 0b001111#6) =
    (opcode == 0b000011#6 ||
      (opcode >= 0b001000#6 && opcode <= 0b001111#6 && opcode != 0b001101#6)) := by
  revert opcode; decide

private theorem scale_lt32_eq (scale : BitVec 6) :
    (!scale.getLsbD 5) = decide (scale.toNat < 32) := by
  revert scale; decide

/-- Soundness of `evalFpDataProc1Pure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFpDataProc1Pure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {opcode : BitVec 6} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpDataProc1Pure? pc ftype opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.fpDataProc1 ftype opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpDataProc1Pure?] at h
  rw [fp1Op_round_cond_eq] at h
  simp only [MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hc1; simp only [hc1, ↓reduceIte]
    split at h
    · rename_i hf0; simp only [hf0, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact writeVReg32_advancePC_sound hpc rd _
    · rename_i hf0; simp only [hf0, Bool.false_eq_true, ↓reduceIte]
      split at h
      · rename_i hf1; simp only [hf1, ↓reduceIte]
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact writeVReg64_advancePC_sound hpc rd _
      · cases h
  · rename_i hc1; simp only [hc1, Bool.false_eq_true, ↓reduceIte]
    split at h
    · rename_i hc2; simp only [hc2, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
    · rename_i hc2; simp only [hc2, Bool.false_eq_true, ↓reduceIte]
      split at h
      · rename_i hc3; simp only [hc3, ↓reduceIte]
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
      · rename_i hc3; simp only [hc3, Bool.false_eq_true, ↓reduceIte]
        split at h
        · rename_i hc4; simp only [hc4, ↓reduceIte]
          split at h
          · rename_i hf0; simp only [hf0, ↓reduceIte]
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact writeVReg32_advancePC_sound hpc rd _
          · rename_i hf0; simp only [hf0, Bool.false_eq_true, ↓reduceIte]
            split at h
            · rename_i hf1; simp only [hf1, ↓reduceIte]
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact writeVReg64_advancePC_sound hpc rd _
            · cases h
        · rename_i hc4; simp only [hc4, Bool.false_eq_true, ↓reduceIte]
          split at h
          · rename_i hc5; simp only [hc5, ↓reduceIte]
            split at h
            · rename_i hf0; simp only [hf0, ↓reduceIte]
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
            · rename_i hf0; simp only [hf0, Bool.false_eq_true, ↓reduceIte]
              split at h
              · rename_i hf1; simp only [hf1, ↓reduceIte]
                injection h with hp; injection hp with h1 h2; subst h1 h2
                exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
              · cases h
          · cases h

/-- Soundness of `evalFpDataProc2Pure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFpDataProc2Pure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {rm : VReg} {opcode : BitVec 4} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpDataProc2Pure? pc ftype rm opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.fpDataProc2 ftype rm opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpDataProc2Pure?] at h
  simp only [MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hop; simp only [hop, ↓reduceIte]
    split at h
    · rename_i hf0; simp only [hf0, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
    · rename_i hf0; simp only [hf0, Bool.false_eq_true, ↓reduceIte]
      split at h
      · rename_i hf1; simp only [hf1, ↓reduceIte]
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
      · cases h
  · cases h

/-- Soundness of `evalFpCondComparePure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFpCondComparePure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {rm : VReg} {cond : BitVec 4} {rn : VReg} {op : Bool} {nzcv : BitVec 4}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpCondComparePure? pc ftype rm cond rn op nzcv (MachineRegs.ofState s) =
      some (nextPc, rb')) :
    prog.evalInst (.fpCondCompare ftype rm cond rn op nzcv) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpCondComparePure?] at h
  simp only [MachineRegs.pstate_ofState, MachineRegs.readVReg32_ofState,
    MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hf0; simp only [hf0, ↓reduceIte]
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact setPState_orFpsr_advancePC_sound hpc _ _
  · rename_i hf0; simp only [hf0, Bool.false_eq_true, ↓reduceIte]
    split at h
    · rename_i hf1; simp only [hf1, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact setPState_orFpsr_advancePC_sound hpc _ _
    · cases h

/-- Soundness of `evalFpCondSelectPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFpCondSelectPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {rm : VReg} {cond : BitVec 4} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpCondSelectPure? pc ftype rm cond rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.fpCondSelect ftype rm cond rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpCondSelectPure?] at h
  simp only [MachineRegs.pstate_ofState, MachineRegs.readVReg32_ofState,
    MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hf0; simp only [hf0, ↓reduceIte]
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg32_advancePC_sound hpc rd _
  · rename_i hf0; simp only [hf0, Bool.false_eq_true, ↓reduceIte]
    split at h
    · rename_i hf1; simp only [hf1, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact writeVReg64_advancePC_sound hpc rd _
    · cases h

/-- Soundness of `evalFpDataProc3Pure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFpDataProc3Pure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {o1 : Bool} {rm : VReg} {o0 : Bool} {ra rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpDataProc3Pure? pc ftype o1 rm o0 ra rn rd (MachineRegs.ofState s) =
      some (nextPc, rb')) :
    prog.evalInst (.fpDataProc3 ftype o1 rm o0 ra rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpDataProc3Pure?] at h
  simp only [MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hf0; simp only [hf0, ↓reduceIte]
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
  · rename_i hf0; simp only [hf0, Bool.false_eq_true, ↓reduceIte]
    split at h
    · rename_i hf1; simp only [hf1, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
    · cases h

/-- Soundness of `evalFpFixedConvPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFpFixedConvPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {sf : Bool} {ftype rmode : BitVec 2} {opcode : BitVec 3} {scale : BitVec 6} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpFixedConvPure? pc sf ftype rmode opcode scale rn rd (MachineRegs.ofState s) =
      some (nextPc, rb')) :
    prog.evalInst (.fpFixedConv sf ftype rmode opcode scale rn rd) s =
      (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpFixedConvPure?] at h
  rw [scale_lt32_eq] at h
  simp only [MachineRegs.readReg32_ofState, MachineRegs.readReg64_ofState,
    MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · cases h
  · rename_i hsc; simp only [hsc, Bool.false_eq_true, ↓reduceIte]
    split at h
    · rename_i hm1; simp only [hm1, ↓reduceIte]
      split at h
      · rename_i hc1; simp only [hc1, ↓reduceIte]
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact writeReg32_orFpsr_advancePC_sound hpc _ _ _
      · rename_i hc1; simp only [hc1, Bool.false_eq_true, ↓reduceIte]
        split at h
        · rename_i hc2; simp only [hc2, ↓reduceIte]
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact writeReg64_orFpsr_advancePC_sound hpc _ _ _
        · rename_i hc2; simp only [hc2, Bool.false_eq_true, ↓reduceIte]
          split at h
          · rename_i hc3; simp only [hc3, ↓reduceIte]
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact writeReg32_orFpsr_advancePC_sound hpc _ _ _
          · rename_i hc3; simp only [hc3, Bool.false_eq_true, ↓reduceIte]
            split at h
            · rename_i hc4; simp only [hc4, ↓reduceIte]
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact writeReg64_orFpsr_advancePC_sound hpc _ _ _
            · cases h
    · rename_i hm1; simp only [hm1, Bool.false_eq_true, ↓reduceIte]
      split at h
      · rename_i hm2; simp only [hm2, ↓reduceIte]
        split at h
        · rename_i hc1; simp only [hc1, ↓reduceIte]
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
        · rename_i hc1; simp only [hc1, Bool.false_eq_true, ↓reduceIte]
          split at h
          · rename_i hc2; simp only [hc2, ↓reduceIte]
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
          · rename_i hc2; simp only [hc2, Bool.false_eq_true, ↓reduceIte]
            split at h
            · rename_i hc3; simp only [hc3, ↓reduceIte]
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
            · rename_i hc3; simp only [hc3, Bool.false_eq_true, ↓reduceIte]
              split at h
              · rename_i hc4; simp only [hc4, ↓reduceIte]
                injection h with hp; injection hp with h1 h2; subst h1 h2
                exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
              · cases h
      · cases h

/-- Soundness of `evalFmovGprVecConvPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFmovGprVecConvPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {sf : Bool} {ftype rmode : BitVec 2} {opcode : BitVec 3} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFmovGprVecConvPure? pc sf ftype rmode opcode rn rd (MachineRegs.ofState s) =
      some (nextPc, rb')) :
    prog.evalInst (.fmovGprVec sf ftype rmode opcode rn rd) s =
      (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFmovGprVecConvPure?] at h
  simp only [MachineRegs.readReg32_ofState, MachineRegs.readReg64_ofState,
    MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hm1
    have h6 : (opcode == 0b110#3) = false := by
      rcases Bool.or_eq_true_iff.mp hm1 with h0 | h1 <;> cases eq_of_beq (by assumption) <;> rfl
    have h7 : (opcode == 0b111#3) = false := by
      rcases Bool.or_eq_true_iff.mp hm1 with h0 | h1 <;> cases eq_of_beq (by assumption) <;> rfl
    simp only [h6, h7, hm1, Bool.false_eq_true, ↓reduceIte]
    split at h
    · rename_i hc1; simp only [hc1, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact writeReg32_orFpsr_advancePC_sound hpc _ _ _
    · rename_i hc1; simp only [hc1, Bool.false_eq_true, ↓reduceIte]
      split at h
      · rename_i hc2; simp only [hc2, ↓reduceIte]
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact writeReg64_orFpsr_advancePC_sound hpc _ _ _
      · rename_i hc2; simp only [hc2, Bool.false_eq_true, ↓reduceIte]
        split at h
        · rename_i hc3; simp only [hc3, ↓reduceIte]
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact writeReg32_orFpsr_advancePC_sound hpc _ _ _
        · rename_i hc3; simp only [hc3, Bool.false_eq_true, ↓reduceIte]
          split at h
          · rename_i hc4; simp only [hc4, ↓reduceIte]
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact writeReg64_orFpsr_advancePC_sound hpc _ _ _
          · cases h
  · rename_i hm1
    split at h
    · rename_i hm2
      have h6 : (opcode == 0b110#3) = false := by
        rcases Bool.and_eq_true_iff.mp hm2 with ⟨_, hop⟩
        rcases Bool.or_eq_true_iff.mp hop with h4 | h5 <;> cases eq_of_beq (by assumption) <;> rfl
      have h7 : (opcode == 0b111#3) = false := by
        rcases Bool.and_eq_true_iff.mp hm2 with ⟨_, hop⟩
        rcases Bool.or_eq_true_iff.mp hop with h4 | h5 <;> cases eq_of_beq (by assumption) <;> rfl
      simp only [h6, h7, hm1, hm2, Bool.false_eq_true, ↓reduceIte]
      split at h
      · rename_i hc1; simp only [hc1, ↓reduceIte]
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact writeReg32_orFpsr_advancePC_sound hpc _ _ _
      · rename_i hc1; simp only [hc1, Bool.false_eq_true, ↓reduceIte]
        split at h
        · rename_i hc2; simp only [hc2, ↓reduceIte]
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact writeReg64_orFpsr_advancePC_sound hpc _ _ _
        · rename_i hc2; simp only [hc2, Bool.false_eq_true, ↓reduceIte]
          split at h
          · rename_i hc3; simp only [hc3, ↓reduceIte]
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact writeReg32_orFpsr_advancePC_sound hpc _ _ _
          · rename_i hc3; simp only [hc3, Bool.false_eq_true, ↓reduceIte]
            split at h
            · rename_i hc4; simp only [hc4, ↓reduceIte]
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact writeReg64_orFpsr_advancePC_sound hpc _ _ _
            · cases h
    · rename_i hm2
      split at h
      · rename_i hm3
        have h6 : (opcode == 0b110#3) = false := by
          rcases Bool.and_eq_true_iff.mp hm3 with ⟨_, hop⟩
          rcases Bool.or_eq_true_iff.mp hop with h2 | h3 <;> cases eq_of_beq (by assumption) <;> rfl
        have h7 : (opcode == 0b111#3) = false := by
          rcases Bool.and_eq_true_iff.mp hm3 with ⟨_, hop⟩
          rcases Bool.or_eq_true_iff.mp hop with h2 | h3 <;> cases eq_of_beq (by assumption) <;> rfl
        simp only [h6, h7, hm1, hm2, hm3, Bool.false_eq_true, ↓reduceIte]
        split at h
        · rename_i hc1; simp only [hc1, ↓reduceIte]
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
        · rename_i hc1; simp only [hc1, Bool.false_eq_true, ↓reduceIte]
          split at h
          · rename_i hc2; simp only [hc2, ↓reduceIte]
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
          · rename_i hc2; simp only [hc2, Bool.false_eq_true, ↓reduceIte]
            split at h
            · rename_i hc3; simp only [hc3, ↓reduceIte]
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
            · rename_i hc3; simp only [hc3, Bool.false_eq_true, ↓reduceIte]
              split at h
              · rename_i hc4; simp only [hc4, ↓reduceIte]
                injection h with hp; injection hp with h1 h2; subst h1 h2
                exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _
              · cases h
      · cases h

end Carbon
