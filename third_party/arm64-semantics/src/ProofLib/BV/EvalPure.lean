/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Semantics
public import ProofLib.BV.Regs
public import ProofLib.BV.Flags
public import ProofLib.BV.EvalPureSimdExt
public import ProofLib.BV.EvalPureFp

/-!
# Pure Architectural Instruction Evaluator (`ProofLib.BV.EvalPure`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, `Init`-only).
- **Purpose**: Total computable evaluator `evalPureInstr?` mirroring `Arm64.CpuProgram.evalInst`
  over flat `(pc, MachineRegs)` for all AArch64 instructions that only read/modify
  `(pc, regs, vregs, sp, pstate, fpsr)` and never fault, trap, access memory, read/write
  `tpidrEl0`, or execute `SVC`.
- **Key Theorem**: `evalPureInstr?_sound` proves exact state equivalence
  `prog.evalInst inst s = ((rb'.applyToState s).setDit ...).setPC nextPc`, preserving all
  non-register machine fields (`status`, `mem`, `tpidrEl0`, `exclFails`, `symtab`, `os`).
-/

@[expose] public section

namespace Carbon

open Arm64

@[elab_as_elim]
private theorem fin32_elim {P : BitVec 5 → Prop}
    (h0  : P 0#5)  (h1  : P 1#5)  (h2  : P 2#5)  (h3  : P 3#5)
    (h4  : P 4#5)  (h5  : P 5#5)  (h6  : P 6#5)  (h7  : P 7#5)
    (h8  : P 8#5)  (h9  : P 9#5)  (h10 : P 10#5) (h11 : P 11#5)
    (h12 : P 12#5) (h13 : P 13#5) (h14 : P 14#5) (h15 : P 15#5)
    (h16 : P 16#5) (h17 : P 17#5) (h18 : P 18#5) (h19 : P 19#5)
    (h20 : P 20#5) (h21 : P 21#5) (h22 : P 22#5) (h23 : P 23#5)
    (h24 : P 24#5) (h25 : P 25#5) (h26 : P 26#5) (h27 : P 27#5)
    (h28 : P 28#5) (h29 : P 29#5) (h30 : P 30#5) (h31 : P 31#5)
    (idx : BitVec 5) : P idx := by
  rcases idx with ⟨⟨n, hn⟩⟩
  match n with
  | 0  => exact h0  | 1  => exact h1  | 2  => exact h2  | 3  => exact h3
  | 4  => exact h4  | 5  => exact h5  | 6  => exact h6  | 7  => exact h7
  | 8  => exact h8  | 9  => exact h9  | 10 => exact h10 | 11 => exact h11
  | 12 => exact h12 | 13 => exact h13 | 14 => exact h14 | 15 => exact h15
  | 16 => exact h16 | 17 => exact h17 | 18 => exact h18 | 19 => exact h19
  | 20 => exact h20 | 21 => exact h21 | 22 => exact h22 | 23 => exact h23
  | 24 => exact h24 | 25 => exact h25 | 26 => exact h26 | 27 => exact h27
  | 28 => exact h28 | 29 => exact h29 | 30 => exact h30 | 31 => exact h31
  | _ + 32 => omega

/-! ## `MachineRegs.applyToState` Preservation & Update Bridges -/

namespace SimdRegs

theorem read_write (sr : SimdRegs) (idx i : BitVec 5) (val : BitVec 128) :
    (sr.write idx val).read i = if i = idx then val else sr.read i := by
  cases idx using fin32_elim <;> cases i using fin32_elim <;> rfl

@[simp]
theorem toVRegFile_write (sr : SimdRegs) (idx : BitVec 5) (val : BitVec 128) :
    (sr.write idx val).toVRegFile = sr.toVRegFile.write idx val := by
  apply VRegFile.ext
  funext i
  exact read_write sr idx i val

end SimdRegs

namespace MachineRegs

@[simp] theorem pc_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).pc = s.pc := rfl
@[simp] theorem status_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).status = s.status := rfl
@[simp] theorem mem_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).mem = s.mem := rfl
@[simp] theorem tpidrEl0_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).tpidrEl0 = s.tpidrEl0 := rfl
@[simp] theorem exclFails_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).exclFails = s.exclFails := rfl
@[simp] theorem symtab_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).symtab = s.symtab := rfl

@[simp] theorem pc_setPC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt)
    (nextPc : BitVec 64) : ((rb.applyToState s).setPC nextPc).pc = nextPc := rfl
@[simp] theorem status_setPC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt)
    (nextPc : BitVec 64) : ((rb.applyToState s).setPC nextPc).status = s.status := rfl
@[simp] theorem mem_setPC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt)
    (nextPc : BitVec 64) : ((rb.applyToState s).setPC nextPc).mem = s.mem := rfl
@[simp] theorem tpidrEl0_setPC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt)
    (nextPc : BitVec 64) : ((rb.applyToState s).setPC nextPc).tpidrEl0 = s.tpidrEl0 := rfl
@[simp] theorem exclFails_setPC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt)
    (nextPc : BitVec 64) : ((rb.applyToState s).setPC nextPc).exclFails = s.exclFails := rfl
@[simp] theorem symtab_setPC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt)
    (nextPc : BitVec 64) : ((rb.applyToState s).setPC nextPc).symtab = s.symtab := rfl
@[simp] theorem os_setPC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt)
    (nextPc : BitVec 64) : ((rb.applyToState s).setPC nextPc).os = s.os := rfl

@[simp] theorem dit_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).dit = s.dit := rfl
@[simp] theorem pc_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).pc = s.pc := rfl
@[simp] theorem status_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).status = s.status := rfl
@[simp] theorem mem_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).mem = s.mem := rfl
@[simp] theorem tpidrEl0_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).tpidrEl0 = s.tpidrEl0 := rfl
@[simp] theorem exclFails_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).exclFails = s.exclFails := rfl
@[simp] theorem symtab_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).symtab = s.symtab := rfl
@[simp] theorem dit_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).dit = d := rfl

@[simp] theorem pc_setPC_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) (nextPc : BitVec 64) :
    ((s.setDit d).setPC nextPc).pc = nextPc := rfl
@[simp] theorem status_setPC_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) (nextPc : BitVec 64) :
    ((s.setDit d).setPC nextPc).status = s.status := rfl
@[simp] theorem mem_setPC_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) (nextPc : BitVec 64) :
    ((s.setDit d).setPC nextPc).mem = s.mem := rfl
@[simp] theorem tpidrEl0_setPC_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) (nextPc : BitVec 64) :
    ((s.setDit d).setPC nextPc).tpidrEl0 = s.tpidrEl0 := rfl
@[simp] theorem exclFails_setPC_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) (nextPc : BitVec 64) :
    ((s.setDit d).setPC nextPc).exclFails = s.exclFails := rfl
@[simp] theorem symtab_setPC_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) (nextPc : BitVec 64) :
    ((s.setDit d).setPC nextPc).symtab = s.symtab := rfl
@[simp] theorem os_setPC_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) (nextPc : BitVec 64) :
    ((s.setDit d).setPC nextPc).os = s.os := rfl

theorem readGpr_writeGpr (rb : MachineRegs) (idx i : BitVec 5) (val : BitVec 64) :
    (rb.writeGpr idx val).readGpr i =
      if idx == 31#5 then rb.readGpr i else if i = idx then val else rb.readGpr i := by
  cases idx using fin32_elim <;> cases i using fin32_elim <;> rfl

private theorem simd_writeGpr (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64) :
    (rb.writeGpr idx val).simd = rb.simd := by
  cases idx using fin32_elim <;> rfl

private theorem sp_writeGpr (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64) :
    (rb.writeGpr idx val).sp = rb.sp := by
  cases idx using fin32_elim <;> rfl

private theorem pstate_writeGpr (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64) :
    (rb.writeGpr idx val).pstate = rb.pstate := by
  cases idx using fin32_elim <;> rfl

private theorem fpsr_writeGpr (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64) :
    (rb.writeGpr idx val).fpsr = rb.fpsr := by
  cases idx using fin32_elim <;> rfl

@[simp]
theorem applyToState_writeReg64 {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (r : Reg) (val : BitVec 64) :
    (rb.writeReg64 r val).applyToState s = (rb.applyToState s).writeReg64 r val := by
  cases r with
  | sp => rfl
  | xzr => rfl
  | gpr idx =>
    simp only [writeReg64, CpuState.writeReg64, applyToState, simd_writeGpr, sp_writeGpr,
      pstate_writeGpr, fpsr_writeGpr]
    congr 1
    apply RegFile.ext
    funext i
    dsimp only
    rw [readGpr_writeGpr]
    by_cases h31 : idx == 31#5
    · simp [h31]
    · simp only [h31, Bool.false_eq_true, ↓reduceIte, RegFile.write]
      by_cases hi : i = idx
      · subst hi
        simp [h31]
      · simp [hi]

@[simp]
theorem applyToState_writeReg32 {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (r : Reg) (val : BitVec 32) :
    (rb.writeReg32 r val).applyToState s = (rb.applyToState s).writeReg32 r val :=
  applyToState_writeReg64 rb s r (val.zeroExtend 64)

@[simp]
theorem applyToState_writeReg {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (w : Width) (r : Reg) (val : BitVec 64) :
    (rb.writeReg w r val).applyToState s = (rb.applyToState s).writeReg w r val := by
  cases w <;> exact applyToState_writeReg64 rb s r _

private theorem simd_toVRegFile_write (sr : SimdRegs) (idx : BitVec 5) (val : BitVec 128) :
    (sr.write idx val).toVRegFile = sr.toVRegFile.write idx val := by
  apply VRegFile.ext
  funext i
  cases idx using fin32_elim <;> cases i using fin32_elim <;> rfl

private theorem readGpr_writeVReg128 (rb : MachineRegs) (idx i : BitVec 5) (val : BitVec 128) :
    (rb.writeVReg128 idx val).readGpr i = rb.readGpr i := by
  cases i using fin32_elim <;> rfl

@[simp]
theorem applyToState_writeVReg128 {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (idx : BitVec 5) (val : BitVec 128) :
    (rb.writeVReg128 idx val).applyToState s = (rb.applyToState s).writeVReg128 idx val := by
  simp only [CpuState.writeVReg128, applyToState, readGpr_writeVReg128]
  simp only [writeVReg128, simd_toVRegFile_write]

@[simp]
theorem applyToState_writeVReg64 {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (idx : BitVec 5) (val : BitVec 64) :
    (rb.writeVReg64 idx val).applyToState s = (rb.applyToState s).writeVReg64 idx val :=
  applyToState_writeVReg128 rb s idx (val.zeroExtend 128)

@[simp]
theorem applyToState_writeVReg32 {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (idx : BitVec 5) (val : BitVec 32) :
    (rb.writeVReg32 idx val).applyToState s = (rb.applyToState s).writeVReg32 idx val :=
  applyToState_writeVReg128 rb s idx (val.zeroExtend 128)

@[simp]
theorem applyToState_setPState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (ps : PState) :
    (rb.setPState ps).applyToState s = (rb.applyToState s).setPState ps := rfl

@[simp]
theorem applyToState_setFpsr {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (f : BitVec 32) :
    (rb.setFpsr f).applyToState s = (rb.applyToState s).setFpsr f := rfl

@[simp]
theorem applyToState_orFpsr {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (flags : BitVec 32) :
    (rb.orFpsr flags).applyToState s = (rb.applyToState s).orFpsr flags := rfl

@[simp]
theorem applyToState_optSetPState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) (optPs : Option PState) :
    (match optPs with | some ps => rb.setPState ps | none => rb).applyToState s =
      (match optPs with | some ps => (rb.applyToState s).setPState ps | none => rb.applyToState s) := by
  cases optPs <;> rfl

theorem advancePC_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) {pc : BitVec 64} (hpc : s.pc = pc) :
    (rb.applyToState s).advancePC = (rb.applyToState s).setPC (pc + 4#64) := by
  simp [CpuState.advancePC, CpuState.setPC, hpc]

end MachineRegs

/-! ## Pure Arithmetic, Logical, and SIMD Helpers -/

/-- Pure `ADD`/`ADDS`/`SUB`/`SUBS` evaluator (without carry-in) producing direct `+`/`-`
    `BitVec` terms and symbolic `addPState`/`subPState` flags. -/
def evalAddSubNoCarry (w : Width) (op : AddSubOp) (x y : BitVec 64) : BitVec 64 × Option PState :=
  match w, op with
  | .W64, .ADD  => (x + y, none)
  | .W64, .ADDS => (x + y, some (addPState x y))
  | .W64, .SUB  => (x - y, none)
  | .W64, .SUBS => (x - y, some (subPState x y))
  | .W32, .ADD  => ((x.truncate 32 + y.truncate 32).zeroExtend 64, none)
  | .W32, .ADDS =>
    let x32 := x.truncate 32
    let y32 := y.truncate 32
    ((x32 + y32).zeroExtend 64, some (addPState x32 y32))
  | .W32, .SUB  => ((x.truncate 32 - y.truncate 32).zeroExtend 64, none)
  | .W32, .SUBS =>
    let x32 := x.truncate 32
    let y32 := y.truncate 32
    ((x32 - y32).zeroExtend 64, some (subPState x32 y32))

theorem evalAddSubNoCarry_eq (w : Width) (op : AddSubOp) (x y : BitVec 64) :
    evalAddSubNoCarry w op x y = Arm64.evalAddSub w op x y none := by
  cases w <;> cases op <;>
    simp [evalAddSubNoCarry, Arm64.evalAddSub, addPState, subPState,
          ← AddWithCarry32_eq, ← AddWithCarry64_eq]

/-- Pure `LogicalOp` evaluator producing `logicalPState` on `ANDS`/`BICS`. -/
def evalLogicalPure (w : Width) (op : LogicalOp) (x y : BitVec 64) : BitVec 64 × Option PState :=
  let yMod := match op with
    | .BIC | .ORN | .EON | .BICS => ~~~y
    | _ => y
  let raw := match op with
    | .AND | .BIC | .ANDS | .BICS => x &&& yMod
    | .ORR | .ORN => x ||| yMod
    | .EOR | .EON => x ^^^ yMod
  let setFlags := match op with | .ANDS | .BICS => true | _ => false
  match w with
  | .W32 =>
    let res32 := raw.truncate 32
    (res32.zeroExtend 64, if setFlags then some (logicalPState res32) else none)
  | .W64 =>
    (raw, if setFlags then some (logicalPState raw) else none)

theorem evalLogicalPure_eq (w : Width) (op : LogicalOp) (x y : BitVec 64) (psOld : PState) :
    evalLogicalPure w op x y = Arm64.evalLogical w op x y psOld := by
  cases w <;> rfl

/-- Apply optional `PState` update to `rb`. -/
@[inline] def applyOptPState (rb : MachineRegs) (optPs : Option PState) : MachineRegs :=
  match optPs with
  | some ps => rb.setPState ps
  | none    => rb

/-! ## Per-Class Pure Evaluators -/

/-- Pure evaluator for PC-relative `ADR` (`page = false`) and `ADRP` (`page = true`) over `MachineRegs`. -/
def evalAdrPure (pc : BitVec 64) (page : Bool) (rd : Reg) (offset : BitVec 64)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let base := if page then pc &&& 0xfffffffffffff000#64 else pc
  (pc + 4#64, rb.writeReg64 rd (base + offset))

/-- Pure evaluator for immediate `ADD`/`ADDS`/`SUB`/`SUBS` (with optional `LSL #12`) over `MachineRegs`. -/
def evalAddSubImmPure (pc : BitVec 64) (w : Width) (op : AddSubOp) (rd rn : Reg)
    (imm12 : BitVec 12) (shift12 : Bool) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let x := rb.readReg w rn
  let imm : BitVec 64 := if shift12 then (imm12.zeroExtend 64) <<< 12 else imm12.zeroExtend 64
  let awc := evalAddSubNoCarry w op x imm
  (pc + 4#64, applyOptPState (rb.writeReg w rd awc.1) awc.2)

/-- Pure evaluator for logical-immediate `AND`/`ORR`/`EOR`/`ANDS` over `MachineRegs`. -/
def evalLogicalImmPure (pc : BitVec 64) (w : Width) (op : LogicalOp) (rd rn : Reg)
    (mask : BitVec 64) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let x := rb.readReg w rn
  let lg := evalLogicalPure w op x mask
  (pc + 4#64, applyOptPState (rb.writeReg w rd lg.1) lg.2)

/-- Pure evaluator for wide-immediate moves `MOVZ`/`MOVN`/`MOVK` over `MachineRegs`. -/
def evalMoveWidePure (pc : BitVec 64) (w : Width) (op : MoveWideOp) (rd : Reg)
    (imm16 : BitVec 16) (hw : Nat) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let shifted : BitVec 64 := (imm16.zeroExtend 64) <<< hw
  let res : BitVec 64 :=
    match op with
    | .MOVZ => shifted
    | .MOVN => ~~~shifted
    | .MOVK =>
      let old := rb.readReg w rd
      let clearMask := ~~~(0xffff#64 <<< hw)
      (old &&& clearMask) ||| shifted
  (pc + 4#64, rb.writeReg w rd res)

/-- Pure evaluator for bitfield instructions `SBFM`/`BFM`/`UBFM` over `MachineRegs`. -/
def evalBitfieldPure (pc : BitVec 64) (w : Width) (op : BitfieldOp) (rd rn : Reg)
    (immr imms : Nat) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let res := Arm64.evalBitfield w op (rb.readReg w rd) (rb.readReg w rn) immr imms
  (pc + 4#64, rb.writeReg w rd res)

/-- Pure evaluator for bit-extract `EXTR` (`ROR` when `rn = rm`) over `MachineRegs`. -/
def evalExtrPure (pc : BitVec 64) (w : Width) (rd rn rm : Reg) (lsb : Nat)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let res : BitVec 64 :=
    match w with
    | .W32 =>
      let pair64 : BitVec 64 := rb.readReg32 rn ++ rb.readReg32 rm
      ((pair64 >>> (lsb % 32)).truncate 32).zeroExtend 64
    | .W64 =>
      let pair128 : BitVec 128 := rb.readReg64 rn ++ rb.readReg64 rm
      (pair128 >>> (lsb % 64)).truncate 64
  (pc + 4#64, rb.writeReg w rd res)

/-- Pure evaluator for shifted-register logical ops (`AND`/`BIC`/`ORR`/`ORN`/`EOR`/`EON`/`ANDS`/`BICS`) over `MachineRegs`. -/
def evalLogicalShiftPure (pc : BitVec 64) (w : Width) (op : LogicalOp) (rd rn rm : Reg)
    (shift : ShiftType) (amount : Nat) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let x := rb.readReg w rn
  let y := Arm64.shiftVal w (rb.readReg w rm) shift amount
  let lg := evalLogicalPure w op x y
  (pc + 4#64, applyOptPState (rb.writeReg w rd lg.1) lg.2)

/-- Pure evaluator for shifted-register `ADD`/`ADDS`/`SUB`/`SUBS` over `MachineRegs`. -/
def evalAddSubShiftPure (pc : BitVec 64) (w : Width) (op : AddSubOp) (rd rn rm : Reg)
    (shift : ShiftType) (amount : Nat) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let x := rb.readReg w rn
  let y := Arm64.shiftVal w (rb.readReg w rm) shift amount
  let awc := evalAddSubNoCarry w op x y
  (pc + 4#64, applyOptPState (rb.writeReg w rd awc.1) awc.2)

/-- Pure evaluator for extended-register `ADD`/`ADDS`/`SUB`/`SUBS` over `MachineRegs`. -/
def evalAddSubExtPure (pc : BitVec 64) (w : Width) (op : AddSubOp) (rd rn rm : Reg)
    (ext : ExtendType) (amount : Nat) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let x := rb.readReg w rn
  let y := Arm64.extendVal w (rb.readReg64 rm) ext amount
  let awc := evalAddSubNoCarry w op x y
  (pc + 4#64, applyOptPState (rb.writeReg w rd awc.1) awc.2)

/-- Pure evaluator for carry-consuming `ADC`/`ADCS`/`SBC`/`SBCS` over `MachineRegs`. -/
def evalAddSubCarryPure (pc : BitVec 64) (w : Width) (op : AddSubOp) (rd rn rm : Reg)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let x := rb.readReg w rn
  let y := rb.readReg w rm
  let awc := Arm64.evalAddSub w op x y (some rb.pstate.c)
  (pc + 4#64, applyOptPState (rb.writeReg w rd awc.1) awc.2)

/-- Pure evaluator for conditional compares `CCMP`/`CCMN` (register and immediate forms) over `MachineRegs`. -/
def evalCondComparePure (pc : BitVec 64) (w : Width) (isSub isImm : Bool)
    (rn : Reg) (rhs : BitVec 64) (rm : Reg) (nzcv : BitVec 4) (cond : CondCode)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  if ConditionHolds cond rb.pstate then
    let x := rb.readReg w rn
    let y := if isImm then rhs else rb.readReg w rm
    let op : AddSubOp := if isSub then .SUBS else .ADDS
    let awc := evalAddSubNoCarry w op x y
    (pc + 4#64, applyOptPState rb awc.2)
  else
    (pc + 4#64, rb.setPState (PState.ofBits4 nzcv))

/-- Tuple-unpacking rewrite for `evalCondComparePure` used by `Stepper.lean`'s `evalRewriteLemmas`:
    pushes `if ConditionHolds cond rb.pstate` inside `rb.setPState (...)` so symbolic-flag
    `CCMP`/`CCMN` steps unpack directly into syntactic `(pc + 4#64, MachineRegs.mk ...)`. -/
theorem evalCondComparePure_unpack (pc : BitVec 64) (w : Width) (isSub isImm : Bool)
    (rn : Reg) (rhs : BitVec 64) (rm : Reg) (nzcv : BitVec 4) (cond : CondCode)
    (rb : MachineRegs) :
    evalCondComparePure pc w isSub isImm rn rhs rm nzcv cond rb =
      (pc + 4#64,
        rb.setPState
          (if ConditionHolds cond rb.pstate then
            (applyOptPState rb
              (evalAddSubNoCarry w (if isSub then .SUBS else .ADDS)
                (rb.readReg w rn) (if isImm then rhs else rb.readReg w rm)).2).pstate
           else PState.ofBits4 nzcv)) := by
  unfold evalCondComparePure
  split
  · cases w <;> cases isSub <;> rfl
  · rfl

/-- Pure evaluator for conditional selects `CSEL`/`CSINC`/`CSINV`/`CSNEG` over `MachineRegs`. -/
def evalCondSelectPure (pc : BitVec 64) (w : Width) (op : CondSelectOp) (rd rn rm : Reg)
    (cond : CondCode) (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let res : BitVec 64 :=
    if ConditionHolds cond rb.pstate then
      rb.readReg w rn
    else
      CondSelectOp.casesOn op
        (rb.readReg w rm)
        (rb.readReg w rm + 1#64)
        (~~~(rb.readReg w rm))
        (0#64 - rb.readReg w rm)
  (pc + 4#64, rb.writeReg w rd res)

/-- Pure evaluator for 1-source data-processing ops (`RBIT`, `REV16`, `REV32`, `REV`, `CLZ`, `CLS`) over `MachineRegs`. -/
def evalDataProc1Pure (pc : BitVec 64) (w : Width) (op : DataProc1Op) (rd rn : Reg)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let v := rb.readReg w rn
  let res : BitVec 64 :=
    match w, op with
    | .W32, .RBIT  => (reverseBits (v.truncate 32)).zeroExtend 64
    | .W64, .RBIT  => reverseBits v
    | .W32, .REV16 => ((rev16_64 v).truncate 32).zeroExtend 64
    | .W64, .REV16 => rev16_64 v
    | .W32, .REV32 => ((rev32_64 v).truncate 32).zeroExtend 64
    | .W64, .REV32 => rev32_64 v
    | .W32, .REV   => ((rev32_64 v).truncate 32).zeroExtend 64
    | .W64, .REV   => rev64 v
    | .W32, .CLZ   => BitVec.ofNat 64 (countLeadingZeros (v.truncate 32))
    | .W64, .CLZ   => BitVec.ofNat 64 (countLeadingZeros v)
    | .W32, .CLS   => BitVec.ofNat 64 (countLeadingSigns (v.truncate 32))
    | .W64, .CLS   => BitVec.ofNat 64 (countLeadingSigns v)
  (pc + 4#64, rb.writeReg w rd res)

/-- Pure evaluator for 2-source data-processing ops (`UDIV`, `SDIV`, `LSLV`, `LSRV`, `ASRV`, `RORV`) over `MachineRegs`. -/
def evalDataProc2Pure (pc : BitVec 64) (w : Width) (op : DataProc2Op) (rd rn rm : Reg)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let x := rb.readReg w rn
  let y := rb.readReg w rm
  let res : BitVec 64 :=
    match w, op with
    | .W32, .UDIV =>
      let x32 := x.truncate 32
      let y32 := y.truncate 32
      (if y32 == 0#32 then 0#32 else x32 / y32).zeroExtend 64
    | .W64, .UDIV =>
      if y == 0#64 then 0#64 else x / y
    | .W32, .SDIV =>
      let x32 := x.truncate 32
      let y32 := y.truncate 32
      (if y32 == 0#32 then 0#32 else BitVec.sdiv x32 y32).zeroExtend 64
    | .W64, .SDIV =>
      if y == 0#64 then 0#64 else BitVec.sdiv x y
    | .W32, .LSLV => (shift32 (x.truncate 32) .LSL (y.truncate 32).toNat).zeroExtend 64
    | .W64, .LSLV => shift64 x .LSL y.toNat
    | .W32, .LSRV => (shift32 (x.truncate 32) .LSR (y.truncate 32).toNat).zeroExtend 64
    | .W64, .LSRV => shift64 x .LSR y.toNat
    | .W32, .ASRV => (shift32 (x.truncate 32) .ASR (y.truncate 32).toNat).zeroExtend 64
    | .W64, .ASRV => shift64 x .ASR y.toNat
    | .W32, .RORV => (shift32 (x.truncate 32) .ROR (y.truncate 32).toNat).zeroExtend 64
    | .W64, .RORV => shift64 x .ROR y.toNat
  (pc + 4#64, rb.writeReg w rd res)

/-- Pure evaluator for 3-source multiply-accumulate ops (`MADD`, `MSUB`, `SMADDL`, `SMSUBL`, `UMADDL`, `UMSUBL`, `SMULH`, `UMULH`) over `MachineRegs`. -/
def evalDataProc3Pure (pc : BitVec 64) (w : Width) (op : DataProc3Op) (rd rn rm ra : Reg)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let res : BitVec 64 :=
    match op with
    | .MADD =>
      match w with
      | .W32 => (rb.readReg32 ra + rb.readReg32 rn * rb.readReg32 rm).zeroExtend 64
      | .W64 => rb.readReg64 ra + rb.readReg64 rn * rb.readReg64 rm
    | .MSUB =>
      match w with
      | .W32 => (rb.readReg32 ra - rb.readReg32 rn * rb.readReg32 rm).zeroExtend 64
      | .W64 => rb.readReg64 ra - rb.readReg64 rn * rb.readReg64 rm
    | .SMADDL =>
      rb.readReg64 ra + (rb.readReg32 rn).signExtend 64 * (rb.readReg32 rm).signExtend 64
    | .SMSUBL =>
      rb.readReg64 ra - (rb.readReg32 rn).signExtend 64 * (rb.readReg32 rm).signExtend 64
    | .UMADDL =>
      rb.readReg64 ra + (rb.readReg32 rn).zeroExtend 64 * (rb.readReg32 rm).zeroExtend 64
    | .UMSUBL =>
      rb.readReg64 ra - (rb.readReg32 rn).zeroExtend 64 * (rb.readReg32 rm).zeroExtend 64
    | .SMULH =>
      (((rb.readReg64 rn).signExtend 128 * (rb.readReg64 rm).signExtend 128) >>> 64).truncate 64
    | .UMULH =>
      (((rb.readReg64 rn).zeroExtend 128 * (rb.readReg64 rm).zeroExtend 128) >>> 64).truncate 64
  (pc + 4#64, rb.writeReg w rd res)

/-- Pure evaluator for `CRC32B`/`CRC32H`/`CRC32W`/`CRC32X` and `CRC32C*` over `MachineRegs`. -/
def evalCrc32Pure (pc : BitVec 64) (c : Bool) (sz : MemWidth) (rd rn rm : Reg)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  (pc + 4#64, rb.writeReg32 rd (evalCrc32 c sz (rb.readReg32 rn) (rb.readReg64 rm)))

/-- Lift `Except String (BitVec 128)` SIMD result onto `MachineRegs` (`none` on `.error`). -/
def liftSimdResult? (pc : BitVec 64) (rb : MachineRegs) (rd : BitVec 5)
    (r : Except String (BitVec 128)) : Option (BitVec 64 × MachineRegs) :=
  match r with
  | .ok res   => some (pc + 4#64, rb.writeVReg128 rd res)
  | .error _  => none

/-- Lift `Except String (BitVec 128)` + optional `FPSR.QC` saturation flags onto `MachineRegs`. -/
def liftSimdSatResult? (pc : BitVec 64) (rb : MachineRegs) (rd : BitVec 5)
    (r : Except String (BitVec 128)) (satFlags : Option (BitVec 32)) :
    Option (BitVec 64 × MachineRegs) :=
  match r, satFlags with
  | .ok res, none       => some (pc + 4#64, rb.writeVReg128 rd res)
  | .ok res, some flags => some (pc + 4#64, (rb.writeVReg128 rd res).orFpsr flags)
  | .error _, _         => none

/-- Pure evaluator for GPR-to-SIMD/FP and SIMD/FP-to-GPR `FMOV` (32-bit, low 64-bit, and high 64-bit lane transfers) over `MachineRegs`. -/
def evalFmovGprVecPure? (pc : BitVec 64) (sf : Bool) (ftype rmode : BitVec 2)
    (opcode : BitVec 3) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if opcode == 0b110#3 then
    let dstReg := Reg.fromZRBits rd
    if !sf && ftype == 0b00#2 && rmode == 0b00#2 then
      some (pc + 4#64, rb.writeReg32 dstReg (rb.readVReg32 rn))
    else if sf && ftype == 0b01#2 && rmode == 0b00#2 then
      some (pc + 4#64, rb.writeReg64 dstReg (rb.readVReg64 rn))
    else if sf && ftype == 0b10#2 && rmode == 0b01#2 then
      let hi64 := (rb.readVReg128 rn).extractLsb' 64 64
      some (pc + 4#64, rb.writeReg64 dstReg hi64)
    else
      none
  else if opcode == 0b111#3 then
    let srcReg := Reg.fromZRBits rn
    if !sf && ftype == 0b00#2 && rmode == 0b00#2 then
      some (pc + 4#64, rb.writeVReg32 rd (rb.readReg32 srcReg))
    else if sf && ftype == 0b01#2 && rmode == 0b00#2 then
      some (pc + 4#64, rb.writeVReg64 rd (rb.readReg64 srcReg))
    else if sf && ftype == 0b10#2 && rmode == 0b01#2 then
      let lo64 := (rb.readVReg128 rd).truncate 64
      let hi64 := rb.readReg64 srcReg
      some (pc + 4#64, rb.writeVReg128 rd (hi64 ++ lo64))
    else
      none
  else
    evalFmovGprVecConvPure? pc sf ftype rmode opcode rn rd rb

/-- Pure evaluator for scalar floating-point immediate `FMOV Sd/Dd, #imm8` over `MachineRegs`. -/
def evalFpImmPure? (pc : BitVec 64) (ftype : BitVec 2) (imm8 : BitVec 8) (rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if ftype == 0b00#2 then
    some (pc + 4#64, rb.writeVReg32 rd (vfpExpandImm32 imm8))
  else if ftype == 0b01#2 then
    some (pc + 4#64, rb.writeVReg64 rd (vfpExpandImm64 imm8))
  else
    none

/-- Pure evaluator for AdvSIMD modified-immediate (`MOVI`/`MVNI`/`ORR`/`BIC`) and vector shift-by-immediate (`SHL`, `USHR`, `SSHLL`/`USHLL`, `SLI`/`SRI`, and saturating/rounding shifts) over `MachineRegs`. -/
def evalSimdImmShiftPure? (pc : BitVec 64) (q op : Bool) (immh : BitVec 4) (immb : BitVec 3)
    (opc : BitVec 5) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if immh == 0#4 then
    if opc.getLsbD 0 then
      liftSimdResult? pc rb rd (evalSimdModImmExt q op immb opc rn (rb.readVReg128 rd))
    else
      let imm8 : BitVec 8 := immb ++ rn
      let cmode := opc.extractLsb' 1 4
      let writeD64 (d64 : BitVec 64) : Option (BitVec 64 × MachineRegs) :=
        let res128 : BitVec 128 := if q then d64 ++ d64 else d64.zeroExtend 128
        some (pc + 4#64, rb.writeVReg128 rd res128)
      if !op && cmode == 0b1110#4 then
        writeD64 (imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8)
      else if op && cmode == 0b1110#4 then
        let b (i : Nat) : BitVec 8 := if imm8.getLsbD i then 0xff#8 else 0x00#8
        writeD64 (b 7 ++ b 6 ++ b 5 ++ b 4 ++ b 3 ++ b 2 ++ b 1 ++ b 0)
      else if !op && (cmode &&& 0b1001#4) == 0b0000#4 then
        let sh := (cmode.extractLsb' 1 2).toNat * 8
        let w32 : BitVec 32 := (imm8.zeroExtend 32) <<< sh
        writeD64 (w32 ++ w32)
      else if !op && (cmode &&& 0b1101#4) == 0b1000#4 then
        let sh := (cmode.extractLsb' 1 1).toNat * 8
        let h16 : BitVec 16 := (imm8.zeroExtend 16) <<< sh
        writeD64 (h16 ++ h16 ++ h16 ++ h16)
      else
        liftSimdResult? pc rb rd (evalSimdModImmExt q op immb opc rn (rb.readVReg128 rd))
  else
    let immhb := (immh ++ immb).toNat
    let esize := if immhb >= 64 then 64 else if immhb >= 32 then 32 else if immhb >= 16 then 16 else 8
    let shiftLeftAmt := immhb - esize
    let shiftRightAmt := 2 * esize - immhb
    let vn := rb.readVReg128 rn
    if !op && opc == 0b01010#5 && !(immh.getLsbD 3 && !q) then
      let res := mapSimdLanes q esize vn (fun lane => lane <<< shiftLeftAmt)
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if op && opc == 0b10100#5 && !immh.getLsbD 3 then
      let half : BitVec 64 := if q then vn.extractLsb' 64 64 else vn.truncate 64
      let dstEsize := 2 * esize
      let numLanes := 64 / esize
      let srcMask : BitVec 64 := (1#64 <<< esize) - 1#64
      let res : BitVec 128 := Id.run do
        let mut acc : BitVec 128 := 0#128
        for i in [0:numLanes] do
          let lane64 := (half >>> (i * esize)) &&& srcMask
          let wide128 := (lane64.zeroExtend 128) <<< shiftLeftAmt
          acc := acc ||| (wide128 <<< (i * dstEsize))
        return acc
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if op && opc == 0b00000#5 && !(immh.getLsbD 3 && !q) then
      let res := mapSimdLanes q esize vn (fun lane => lane >>> shiftRightAmt)
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if op && (opc == 0b01000#5 || opc == 0b01010#5) && !(immh.getLsbD 3 && !q) then
      let isSli := opc == 0b01010#5
      let laneMask : BitVec 128 := (1#128 <<< esize) - 1#128
      let res := zipSimdLanes q esize vn (rb.readVReg128 rd) (fun a d =>
        let m : BitVec 128 :=
          if isSli then (laneMask <<< shiftLeftAmt) &&& laneMask else laneMask >>> shiftRightAmt
        let sh := if isSli then (a <<< shiftLeftAmt) &&& laneMask else a >>> shiftRightAmt
        (d &&& ~~~m) ||| (sh &&& m))
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if (opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5 || opc == 0b00110#5) &&
        !(immh.getLsbD 3 && !q) then
      let round := opc == 0b00100#5 || opc == 0b00110#5
      let accum := opc == 0b00010#5 || opc == 0b00110#5
      let res := zipSimdLanes q esize vn (rb.readVReg128 rd) (fun lane acc =>
        let val := if op then simdLaneUInt esize lane else simdLaneSInt esize lane
        let sh := intToSimdLane esize (aslRShr val shiftRightAmt round)
        if accum then acc + sh else sh)
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if !op && (opc == 0b10000#5 || opc == 0b10001#5) && !immh.getLsbD 3 then
      let round := opc.getLsbD 0
      let res := narrowSimdLanes q esize (rb.readVReg128 rd) vn (fun wide =>
        intToSimdLane esize (aslRShr (simdLaneUInt (2 * esize) wide) shiftRightAmt round))
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if !op && opc == 0b10100#5 && !immh.getLsbD 3 then
      let half : BitVec 128 := if q then vn >>> 64 else (vn.truncate 64).zeroExtend 128
      let dstEsize := 2 * esize
      let numLanes := 64 / esize
      let res : BitVec 128 :=
        (List.range numLanes).foldl (fun acc e =>
          let lane := getSimdLane half esize e
          let sVal := (simdLaneSInt esize lane) * Int.ofNat (1 <<< shiftLeftAmt)
          let wide := intToSimdLane dstEsize sVal
          acc ||| (wide <<< (e * dstEsize))) 0#128
      some (pc + 4#64, rb.writeVReg128 rd res)
    else
      liftSimdSatResult? pc rb rd
        (evalSimdImmShiftNonZeroExt q op immh immb opc (rb.readVReg128 rd) vn)
        (evalSimdImmShiftNonZeroExtSatFlags q op immh immb opc vn)

/-- Pure evaluator for AdvSIMD element `DUP`, `INS` (GPR and lane), `UMOV`, and `SMOV` over `MachineRegs`. -/
def evalSimdInsDupPure? (pc : BitVec 64) (q op : Bool) (imm5 : BitVec 5) (imm4 : BitVec 4)
    (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if (imm5.extractLsb' 0 4) == 0#4 then
    none
  else
    let esize : Nat :=
      if (imm5.extractLsb' 0 1) == 1#1 then 8
      else if (imm5.extractLsb' 0 2) == 2#2 then 16
      else if (imm5.extractLsb' 0 3) == 4#3 then 32
      else 64
    let dstIdx : Nat :=
      if esize == 8 then imm5.toNat >>> 1
      else if esize == 16 then imm5.toNat >>> 2
      else if esize == 32 then imm5.toNat >>> 3
      else imm5.toNat >>> 4
    let mask : BitVec 128 := (1#128 <<< esize) - 1#128
    if !op && imm4 == 0b0001#4 && !(esize == 64 && !q) then
      let elem := ((rb.readReg64 (Reg.fromZRBits rn)).zeroExtend 128) &&& mask
      let res := mapSimdLanes q esize 0#128 (fun _ => elem)
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if !op && imm4 == 0b0000#4 && !(esize == 64 && !q) then
      let elem := getSimdLane (rb.readVReg128 rn) esize dstIdx
      let res := mapSimdLanes q esize 0#128 (fun _ => elem)
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if q && !op && imm4 == 0b0011#4 then
      let elem := ((rb.readReg64 (Reg.fromZRBits rn)).zeroExtend 128) &&& mask
      let old := rb.readVReg128 rd
      let clearMask := ~~~(mask <<< (dstIdx * esize))
      let res := (old &&& clearMask) ||| (elem <<< (dstIdx * esize))
      some (pc + 4#64, rb.writeVReg128 rd res)
    else if !op && imm4 == 0b0111#4 && ((q && esize == 64) || (!q && esize < 64)) then
      let elem := (getSimdLane (rb.readVReg128 rn) esize dstIdx).truncate 64
      let w : Width := if q then .W64 else .W32
      some (pc + 4#64, rb.writeReg w (Reg.fromZRBits rd) elem)
    else if !op && imm4 == 0b0101#4 && ((q && esize < 64) || (!q && esize < 32)) then
      let elem := (getSimdLane (rb.readVReg128 rn) esize dstIdx).truncate 64
      let signExt :=
        if elem.getLsbD (esize - 1) then elem ||| ~~~((1#64 <<< esize) - 1#64) else elem
      let w : Width := if q then .W64 else .W32
      some (pc + 4#64, rb.writeReg w (Reg.fromZRBits rd) signExt)
    else if q && op then
      let srcIdx : Nat :=
        if esize == 8 then imm4.toNat
        else if esize == 16 then imm4.toNat >>> 1
        else if esize == 32 then imm4.toNat >>> 2
        else imm4.toNat >>> 3
      let elem := getSimdLane (rb.readVReg128 rn) esize srcIdx
      let old := rb.readVReg128 rd
      let clearMask := ~~~(mask <<< (dstIdx * esize))
      let res := (old &&& clearMask) ||| (elem <<< (dstIdx * esize))
      some (pc + 4#64, rb.writeVReg128 rd res)
    else
      none

/-- Pure evaluator for AdvSIMD three-same vector bitwise, arithmetic, compare, variable-shift, pairwise-add (`ADDP`), and saturating ops over `MachineRegs`. -/
def evalSimdThreeSamePure? (pc : BitVec 64) (q u : Bool) (size : BitVec 2) (rm : VReg)
    (opcode : BitVec 5) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vn := rb.readVReg128 rn
  let vm := rb.readVReg128 rm
  let esize := 8 <<< size.toNat
  let laneMask : BitVec 128 := (1#128 <<< esize) - 1#128
  let truncQ (v : BitVec 128) : BitVec 128 := if q then v else (v.truncate 64).zeroExtend 128
  if opcode == 0b00011#5 then
    match u, size with
    | false, 0b00#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (vn &&& vm)))
    | false, 0b01#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (vn &&& ~~~vm)))
    | false, 0b10#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (vn ||| vm)))
    | false, 0b11#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (vn ||| ~~~vm)))
    | true,  0b00#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (vn ^^^ vm)))
    | true,  0b01#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (((vn ^^^ vm) &&& rb.readVReg128 rd) ^^^ vm)))
    | true,  0b10#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (rb.readVReg128 rd ^^^ ((rb.readVReg128 rd ^^^ vn) &&& vm))))
    | true,  0b11#2 => some (pc + 4#64, rb.writeVReg128 rd (truncQ (rb.readVReg128 rd ^^^ ((rb.readVReg128 rd ^^^ vn) &&& ~~~vm))))
  else if size == 0b11#2 && !q then
    liftSimdSatResult? pc rb rd
      (evalSimdThreeSameExt q u size opcode (rb.readVReg128 rd) vn vm)
      (evalSimdThreeSameExtSatFlags q u size opcode vn vm)
  else if opcode == 0b10000#5 then
    let res := zipSimdLanes q esize vn vm (fun a b => if u then a - b else a + b)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if opcode == 0b10001#5 then
    let res := zipSimdLanes q esize vn vm (fun a b =>
      let cond := if u then a == b else (a &&& b) != 0#128
      if cond then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if opcode == 0b00111#5 then
    let res := zipSimdLanes q esize vn vm (fun a b =>
      let cond :=
        if u then BitVec.ule b a
        else
          let signBit := 1#128 <<< (esize - 1)
          BitVec.ule (b ^^^ signBit) (a ^^^ signBit)
      if cond then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if opcode == 0b00110#5 then
    let res := zipSimdLanes q esize vn vm (fun a b =>
      let cond :=
        if u then BitVec.ult b a
        else
          let signBit := 1#128 <<< (esize - 1)
          BitVec.ult (b ^^^ signBit) (a ^^^ signBit)
      if cond then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if opcode == 0b01000#5 then
    let res := zipSimdLanes q esize vn vm (fun a b =>
      let shByte : BitVec 8 := b.truncate 8
      let shInt : Int := shByte.toInt
      if shInt >= 0 then
        let amt := shInt.toNat
        if amt >= esize then 0#128 else (a <<< amt) &&& laneMask
      else
        let amt := (-shInt).toNat
        if u || !a.getLsbD (esize - 1) then
          if amt >= esize then 0#128 else a >>> amt
        else
          if amt >= esize then laneMask
          else ((a >>> amt) ||| (laneMask <<< (esize - amt))) &&& laneMask)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if !u && opcode == 0b10111#5 then
    let elems := (if q then 128 else 64) / esize
    let half := elems / 2
    let pairLane (i : Nat) : BitVec 128 :=
      let src := if i < half then vn else vm
      let j := if i < half then i else i - half
      (getSimdLane src esize (2 * j) + getSimdLane src esize (2 * j + 1)) &&& laneMask
    let res : BitVec 128 := Id.run do
      let mut acc : BitVec 128 := 0#128
      for i in [0:elems] do
        acc := acc ||| (pairLane i <<< (i * esize))
      return acc
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if opcode == 0b10010#5 && size != 0b11#2 then
    let prodVec := zipSimdLanes q esize vn vm (fun a b => a * b)
    let res := zipSimdLanes q esize (rb.readVReg128 rd) prodVec (fun acc p => if u then acc - p else acc + p)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if opcode == 0b10011#5 && !u && size != 0b11#2 then
    some (pc + 4#64, rb.writeVReg128 rd (zipSimdLanes q esize vn vm (fun a b => a * b)))
  else if opcode == 0b10011#5 && u && size == 0b00#2 then
    some (pc + 4#64, rb.writeVReg128 rd (zipSimdLanes q 8 vn vm (fun a b => polyMul 8 (a.truncate 64) (b.truncate 64))))
  else
    liftSimdSatResult? pc rb rd
      (evalSimdThreeSameExt q u size opcode (rb.readVReg128 rd) vn vm)
      (evalSimdThreeSameExtSatFlags q u size opcode vn vm)

/-- Pure evaluator for AdvSIMD two-register miscellaneous ops (`REV64`/`REV32`/`REV16`, zero-compares `CM* #0`, `MVN`/`NOT`, `CNT`, and narrowing/widening/abs/neg extensions) over `MachineRegs`. -/
def evalSimdTwoRegMiscPure? (pc : BitVec 64) (q u : Bool) (size : BitVec 2)
    (opcode : BitVec 5) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vn := rb.readVReg128 rn
  let esize := 8 <<< size.toNat
  let laneMask : BitVec 128 := (1#128 <<< esize) - 1#128
  if !u && opcode == 0b00000#5 && size != 0b11#2 then
    let subLanes := 64 / esize
    let revDword (d : BitVec 64) : BitVec 64 := Id.run do
      let mut acc : BitVec 64 := 0#64
      let m64 : BitVec 64 := (1#64 <<< esize) - 1#64
      for i in [0:subLanes] do
        let elem := (d >>> (i * esize)) &&& m64
        acc := acc ||| (elem <<< ((subLanes - 1 - i) * esize))
      return acc
    let lo := revDword (vn.truncate 64)
    let hi := if q then revDword (vn.extractLsb' 64 64) else 0#64
    some (pc + 4#64, rb.writeVReg128 rd (hi ++ lo))
  else if u && opcode == 0b00000#5 && size.toNat < 2 then
    let subLanes := 32 / esize
    let revWord (w : BitVec 32) : BitVec 32 := Id.run do
      let mut acc : BitVec 32 := 0#32
      let m32 : BitVec 64 := (1#64 <<< esize) - 1#64
      for i in [0:subLanes] do
        let elem := (w >>> (i * esize)) &&& (m32.truncate 32)
        acc := acc ||| (elem <<< ((subLanes - 1 - i) * esize))
      return acc
    let w0 := revWord (vn.extractLsb' 0 32)
    let w1 := revWord (vn.extractLsb' 32 32)
    let w2 := if q then revWord (vn.extractLsb' 64 32) else 0#32
    let w3 := if q then revWord (vn.extractLsb' 96 32) else 0#32
    some (pc + 4#64, rb.writeVReg128 rd (w3 ++ w2 ++ w1 ++ w0))
  else if !u && opcode == 0b01000#5 && !(size == 0b11#2 && !q) then
    let res := mapSimdLanes q esize vn (fun a => if !a.getLsbD (esize - 1) && a != 0#128 then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if u && opcode == 0b01000#5 && !(size == 0b11#2 && !q) then
    let res := mapSimdLanes q esize vn (fun a => if !a.getLsbD (esize - 1) then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if !u && opcode == 0b01001#5 && !(size == 0b11#2 && !q) then
    let res := mapSimdLanes q esize vn (fun a => if a == 0#128 then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if u && opcode == 0b01001#5 && !(size == 0b11#2 && !q) then
    let res := mapSimdLanes q esize vn (fun a => if a.getLsbD (esize - 1) || a == 0#128 then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if !u && opcode == 0b01010#5 && !(size == 0b11#2 && !q) then
    let res := mapSimdLanes q esize vn (fun a => if a.getLsbD (esize - 1) then laneMask else 0#128)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if u && opcode == 0b00101#5 && size == 0b00#2 then
    let raw := ~~~vn
    let res := if q then raw else (raw.truncate 64).zeroExtend 128
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if !u && opcode == 0b00101#5 && size == 0b00#2 then
    let res := mapSimdLanes q 8 vn (fun a =>
      BitVec.ofNat 128 ((List.range 8).countP (fun i => a.getLsbD i)))
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if !u && opcode == 0b00001#5 && size == 0b00#2 then
    let lo := rev16_64 (vn.truncate 64)
    let hi := if q then rev16_64 (vn.extractLsb' 64 64) else 0#64
    some (pc + 4#64, rb.writeVReg128 rd (hi ++ lo))
  else if !u && opcode == 0b10010#5 && size != 0b11#2 then
    let res := narrowSimdLanes q esize (rb.readVReg128 rd) vn (fun wide => wide)
    some (pc + 4#64, rb.writeVReg128 rd res)
  else if u && opcode == 0b10011#5 && size != 0b11#2 then
    let half : BitVec 128 := if q then vn >>> 64 else (vn.truncate 64).zeroExtend 128
    let dstEsize := 2 * esize
    let numLanes := 64 / esize
    let dstMask : BitVec 128 := (1#128 <<< dstEsize) - 1#128
    let res : BitVec 128 :=
      (List.range numLanes).foldl (fun acc e =>
        let lane := getSimdLane half esize e
        let wide := (lane <<< esize) &&& dstMask
        acc ||| (wide <<< (e * dstEsize))) 0#128
    some (pc + 4#64, rb.writeVReg128 rd res)
  else
    let vd := rb.readVReg128 rd
    liftSimdSatResult? pc rb rd
      (evalSimdTwoRegMiscExt q u size opcode vd vn)
      (evalSimdTwoRegMiscExtSatFlags q u size opcode vd vn)

/-- Compute the unsigned maximum lane value across `numLanes` lanes of width `esize` in `vn` (helper for `UMAXV`). -/
def simdUmaxvVal (numLanes esize : Nat) (mask vn : BitVec 128) : BitVec 128 :=
  Id.run do
    let mut cur : BitVec 128 := 0#128
    for i in [0:numLanes] do
      let lane := (vn >>> (i * esize)) &&& mask
      if BitVec.ult cur lane then
        cur := lane
    return cur

/-- Pure evaluator for AdvSIMD across-lanes reductions (`ADDV`, `SADDLV`/`UADDLV`, `SMAXV`/`UMAXV`, `SMINV`/`UMINV`) over `MachineRegs`. -/
def evalSimdAcrossLanesPure? (pc : BitVec 64) (q u : Bool) (size : BitVec 2)
    (opcode : BitVec 5) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vn := rb.readVReg128 rn
  let esize := 8 <<< size.toNat
  let numLanes := (if q then 128 else 64) / esize
  let mask : BitVec 128 := (1#128 <<< esize) - 1#128
  if u && opcode == 0b01010#5 && !(size == 0b10#2 && !q) && size != 0b11#2 then
    some (pc + 4#64, rb.writeVReg128 rd (simdUmaxvVal numLanes esize mask vn))
  else if opcode == 0b01100#5 || opcode == 0b11100#5 || opcode == 0b01111#5 || opcode == 0b11111#5 then
    none
  else if (size == 0b10#2 && !q) || size == 0b11#2 then
    none
  else if opcode == 0b00011#5 || (!u && opcode == 0b11011#5) then
    let long := opcode == 0b00011#5
    let outBits := if long then 2 * esize else esize
    let outMask : BitVec 128 := (1#128 <<< outBits) - 1#128
    let signBit : BitVec 128 := 1#128 <<< (esize - 1)
    let total : BitVec 128 := Id.run do
      let mut acc : BitVec 128 := 0#128
      for i in [0:numLanes] do
        let lane := (vn >>> (i * esize)) &&& mask
        let ext := if long && !u && (lane &&& signBit) != 0#128 then lane ||| ~~~mask else lane
        acc := acc + ext
      return acc
    some (pc + 4#64, rb.writeVReg128 rd (total &&& outMask))
  else if opcode == 0b01010#5 || opcode == 0b11010#5 then
    let isMin := opcode == 0b11010#5
    let signBit : BitVec 128 := 1#128 <<< (esize - 1)
    let key (x : BitVec 128) : BitVec 128 := if u then x else x ^^^ signBit
    let best : BitVec 128 := Id.run do
      let mut cur : BitVec 128 := vn &&& mask
      for i in [1:numLanes] do
        let lane := (vn >>> (i * esize)) &&& mask
        let better := if isMin then BitVec.ult (key lane) (key cur) else BitVec.ult (key cur) (key lane)
        if better then
          cur := lane
      return cur
    some (pc + 4#64, rb.writeVReg128 rd best)
  else
    none

/-- Pure evaluator for AdvSIMD byte-extract `EXT Vd.8B/16B, Vn, Vm, #imm4` over `MachineRegs`. -/
def evalSimdExtPure? (pc : BitVec 64) (q : Bool) (rm : VReg) (imm4 : BitVec 4) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if !q && imm4.getLsbD 3 then
    none
  else
    let vn := rb.readVReg128 rn
    let vm := rb.readVReg128 rm
    let idx := imm4.toNat
    if q then
      let pair256 : BitVec 256 := vm ++ vn
      let res128 : BitVec 128 := (pair256 >>> (idx * 8)).truncate 128
      some (pc + 4#64, rb.writeVReg128 rd res128)
    else
      let pair128 : BitVec 128 := (vm.truncate 64) ++ (vn.truncate 64)
      let res64 : BitVec 64 := (pair128 >>> (idx * 8)).truncate 64
      some (pc + 4#64, rb.writeVReg64 rd res64)

/-- Pure evaluator for AdvSIMD scalar element duplicate `DUP Sd/Dd, Vn.T[index]` over `MachineRegs`. -/
def evalSimdDupScalarPure? (pc : BitVec 64) (imm5 : BitVec 5) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if imm5.extractLsb' 0 4 == 0#4 then
    none
  else
    some (pc + 4#64, rb.writeVReg128 rd (evalSimdDupScalar imm5 (rb.readVReg128 rn)))

/-- Pure evaluator for AdvSIMD scalar pairwise add `ADDP Dd, Vn.2D` over `MachineRegs`. -/
def evalSimdAddpScalarPure (pc : BitVec 64) (rn rd : VReg)
    (rb : MachineRegs) : BitVec 64 × MachineRegs :=
  let vn := rb.readVReg128 rn
  (pc + 4#64, rb.writeVReg64 rd (vn.extractLsb' 0 64 + vn.extractLsb' 64 64))

/-! ## Total Pure Evaluator `evalPureInstr?` -/

/-- Evaluate a single AArch64 instruction `inst` at `pc` over `rb : MachineRegs`, returning
    `some (nextPc, rb')` whenever `inst` is a pure architectural register/flag/PC operation,
    or `none` on any memory, system, trapping, or unmodeled instruction. -/
def evalPureInstr? (pc : BitVec 64) (inst : Instr) (rb : MachineRegs) :
    Option (BitVec 64 × MachineRegs) :=
  match inst with
  -- Data Processing — Immediate
  | .adr page rd offset =>
    some (evalAdrPure pc page rd offset rb)
  | .addSubImm w op rd rn imm12 shift12 =>
    some (evalAddSubImmPure pc w op rd rn imm12 shift12 rb)
  | .logicalImm w op rd rn mask =>
    some (evalLogicalImmPure pc w op rd rn mask rb)
  | .moveWide w op rd imm16 hw =>
    some (evalMoveWidePure pc w op rd imm16 hw rb)
  | .bitfield w op rd rn immr imms =>
    some (evalBitfieldPure pc w op rd rn immr imms rb)
  | .extr w rd rn rm lsb =>
    some (evalExtrPure pc w rd rn rm lsb rb)

  -- Data Processing — Register
  | .logicalShift w op rd rn rm shift amount =>
    some (evalLogicalShiftPure pc w op rd rn rm shift amount rb)
  | .addSubShift w op rd rn rm shift amount =>
    some (evalAddSubShiftPure pc w op rd rn rm shift amount rb)
  | .addSubExt w op rd rn rm ext amount =>
    some (evalAddSubExtPure pc w op rd rn rm ext amount rb)
  | .addSubCarry w op rd rn rm =>
    some (evalAddSubCarryPure pc w op rd rn rm rb)
  | .condCompareReg w isSub rn rm nzcv cond =>
    some (evalCondComparePure pc w isSub false rn 0#64 rm nzcv cond rb)
  | .condCompareImm w isSub rn imm5 nzcv cond =>
    some (evalCondComparePure pc w isSub true rn (imm5.zeroExtend 64) .xzr nzcv cond rb)
  | .condSelect w op rd rn rm cond =>
    some (evalCondSelectPure pc w op rd rn rm cond rb)
  | .dataProc1 w op rd rn =>
    some (evalDataProc1Pure pc w op rd rn rb)
  | .dataProc2 w op rd rn rm =>
    some (evalDataProc2Pure pc w op rd rn rm rb)
  | .dataProc3 w op rd rn rm ra =>
    some (evalDataProc3Pure pc w op rd rn rm ra rb)
  | .crc32 c sz rd rn rm =>
    some (evalCrc32Pure pc c sz rd rn rm rb)

  -- Branches, Hints, and Barriers
  | .b offset =>
    some (pc + offset, rb)
  | .bl offset =>
    some (pc + offset, rb.writeReg64 Reg.lr (pc + 4#64))
  | .bCond cond offset =>
    some (if ConditionHolds cond rb.pstate then pc + offset else pc + 4#64, rb)
  | .br rn =>
    some (rb.readReg64 rn, rb)
  | .blr rn =>
    let targetAddr := rb.readReg64 rn
    some (targetAddr, rb.writeReg64 Reg.lr (pc + 4#64))
  | .ret rn =>
    some (rb.readReg64 rn, rb)
  | .cbz w isNonZero rt offset =>
    let val := rb.readReg w rt
    let cond := if isNonZero then (val == 0#64) != true else val == 0#64
    some (if cond then pc + offset else pc + 4#64, rb)
  | .tbz _ isNonZero rt bitPos offset =>
    let val := rb.readReg64 rt
    some (if val.getLsbD bitPos == isNonZero then pc + offset else pc + 4#64, rb)
  | .nop =>
    some (pc + 4#64, rb)
  | .hint _ =>
    some (pc + 4#64, rb)
  | .barrier _ _ =>
    some (pc + 4#64, rb)
  | .prfm _ _ =>
    some (pc + 4#64, rb)
  | .prfmLit _ _ =>
    some (pc + 4#64, rb)
  | .sysReg isRead sysreg rt =>
    if isRead && sysreg == 0x5807#15 then
      some (pc + 4#64, rb.writeReg64 rt 4#64)
    else if !isRead && sysreg == 0x5a15#15 then
      some (pc + 4#64, rb)
    else
      none
  | .msrDitImm _ =>
    some (pc + 4#64, rb)

  -- Pure AdvSIMD / Scalar FP-GPR Moves & Vector Ops
  | .fmovGprVec sf ftype rmode opcode rn rd =>
    evalFmovGprVecPure? pc sf ftype rmode opcode rn rd rb
  | .fpImm ftype imm8 rd =>
    evalFpImmPure? pc ftype imm8 rd rb
  | .simdImmShift q op immh immb opc rn rd =>
    evalSimdImmShiftPure? pc q op immh immb opc rn rd rb
  | .simdInsDup q op imm5 imm4 rn rd =>
    evalSimdInsDupPure? pc q op imm5 imm4 rn rd rb
  | .simdThreeSame q u size rm opcode rn rd =>
    evalSimdThreeSamePure? pc q u size rm opcode rn rd rb
  | .simdTwoRegMisc q u size opcode rn rd =>
    evalSimdTwoRegMiscPure? pc q u size opcode rn rd rb
  | .simdAcrossLanes q u size opcode rn rd =>
    evalSimdAcrossLanesPure? pc q u size opcode rn rd rb
  | .simdExt q rm imm4 rn rd =>
    evalSimdExtPure? pc q rm imm4 rn rd rb
  | .simdDupScalar imm5 rn rd =>
    evalSimdDupScalarPure? pc imm5 rn rd rb
  | .simdAddpScalar rn rd =>
    some (evalSimdAddpScalarPure pc rn rd rb)
  | .simdShlScalar shift rn rd =>
    some (pc + 4#64, rb.writeVReg64 rd (rb.readVReg64 rn <<< shift.toNat))
  | .simdPermute q size rm opcode rn rd =>
    evalSimdPermutePure? pc q size rm opcode rn rd rb
  | .simdThreeDiff q u size rm opcode rn rd =>
    evalSimdThreeDiffPure? pc q u size rm opcode rn rd rb
  | .simdTbl q rm len isTbx rn rd =>
    evalSimdTblPure? pc q rm len isTbx rn rd rb
  | .simdPmull q is64 rm rn rd =>
    evalSimdPmullPure? pc q is64 rm rn rd rb
  | .fpCompare ftype rm op rn opcode2 =>
    evalFpComparePure? pc ftype rm op rn opcode2 rb
  | .fpDataProc1 ftype opcode rn rd =>
    evalFpDataProc1Pure? pc ftype opcode rn rd rb
  | .fpDataProc2 ftype rm opcode rn rd =>
    evalFpDataProc2Pure? pc ftype rm opcode rn rd rb
  | .fpCondCompare ftype rm cond rn op nzcv =>
    evalFpCondComparePure? pc ftype rm cond rn op nzcv rb
  | .fpCondSelect ftype rm cond rn rd =>
    evalFpCondSelectPure? pc ftype rm cond rn rd rb
  | .fpDataProc3 ftype o1 rm o0 ra rn rd =>
    evalFpDataProc3Pure? pc ftype o1 rm o0 ra rn rd rb
  | .fpFixedConv sf ftype rmode opcode scale rn rd =>
    evalFpFixedConvPure? pc sf ftype rmode opcode scale rn rd rb
  | .aes op rd rn =>
    evalAesPure? pc op rd rn rb
  | .cryptoSha2Reg opcode rn rd =>
    evalCryptoSha2RegPure? pc opcode rn rd rb
  | .cryptoSha3Reg opcode rm rn rd =>
    evalCryptoSha3RegPure? pc opcode rm rn rd rb
  | .cryptoSha512Reg2 rn rd =>
    evalCryptoSha512Reg2Pure? pc rn rd rb
  | .cryptoSha512Reg3 opcode rm rn rd =>
    evalCryptoSha512Reg3Pure? pc opcode rm rn rd rb
  | .cryptoSha3FourReg isBcax rm ra rn rd =>
    evalCryptoSha3FourRegPure? pc isBcax rm ra rn rd rb
  | .cryptoXar rm imm6 rn rd =>
    evalCryptoXarPure? pc rm imm6 rn rd rb
  | .simdFabdScalar is64 rm rn rd =>
    evalSimdFabdScalarPure? pc is64 rm rn rd rb
  | .simdIntToFpScalar unsigned is64 rn rd =>
    evalSimdIntToFpScalarPure? pc unsigned is64 rn rd rb
  | .simdFpToIntScalar unsigned is64 rn rd =>
    evalSimdFpToIntScalarPure? pc unsigned is64 rn rd rb
  | .simdFmulElem2s idx rm rn rd =>
    evalSimdFmulElem2sPure? pc idx rm rn rd rb
  | .simdFaddpScalar is64 rn rd =>
    evalSimdFaddpScalarPure? pc is64 rn rd rb

  -- Memory, System, Trapping, and Other Instructions
  | _ => none

/-! ## Per-Instruction-Class Soundness Lemmas -/

@[simp] private theorem advancePC_eq_setPC {OsExt VmExt : Type} (s : CpuState OsExt VmExt) : s.advancePC = s.setPC (s.pc + 4#64) := rfl
@[simp] private theorem pc_writeReg64 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (r : Reg) (v : BitVec 64) :
    (s.writeReg64 r v).pc = s.pc := by cases r <;> rfl
@[simp] private theorem pc_writeReg32 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (r : Reg) (v : BitVec 32) :
    (s.writeReg32 r v).pc = s.pc := by cases r <;> rfl
@[simp] private theorem pc_writeReg {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.writeReg w r v).pc = s.pc := by cases w <;> cases r <;> rfl
@[simp] private theorem pc_writeVReg128 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) (v : BitVec 128) :
    (s.writeVReg128 idx v).pc = s.pc := rfl
@[simp] private theorem pc_writeVReg64 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) (v : BitVec 64) :
    (s.writeVReg64 idx v).pc = s.pc := rfl
@[simp] private theorem pc_writeVReg32 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) (v : BitVec 32) :
    (s.writeVReg32 idx v).pc = s.pc := rfl
@[simp] private theorem pc_setPState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (ps : PState) :
    (s.setPState ps).pc = s.pc := rfl
@[simp] private theorem pc_setFpsr {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (f : BitVec 32) :
    (s.setFpsr f).pc = s.pc := rfl
@[simp] private theorem pc_orFpsr {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (f : BitVec 32) :
    (s.orFpsr f).pc = s.pc := rfl

private theorem simdWrite128_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : BitVec 5) (val : BitVec 128) :
    (s.writeVReg128 rd val).advancePC =
      (((MachineRegs.ofState s).writeVReg128 rd val).applyToState s).setPC (pc + 4#64) := by
  simp [hpc]

private theorem gprWrite_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (w : Width) (rd : Reg) (val : BitVec 64) :
    (s.writeReg w rd val).advancePC =
      (((MachineRegs.ofState s).writeReg w rd val).applyToState s).setPC (pc + 4#64) := by
  simp [hpc]

private theorem liftSimdResult?_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} {rd : BitVec 5}
    {r : Except String (BitVec 128)} {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : liftSimdResult? pc (MachineRegs.ofState s) rd r = some (nextPc, rb')) :
    applySimdResult s rd r = (rb'.applyToState s).setPC nextPc := by
  cases r with
  | error msg => cases h
  | ok res =>
    injection h with hpair
    injection hpair with hpc' hrb'
    subst hpc' hrb'
    simp [applySimdResult, hpc]

private theorem liftSimdSatResult?_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} {rd : BitVec 5}
    {r : Except String (BitVec 128)} {satFlags : Option (BitVec 32)}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : liftSimdSatResult? pc (MachineRegs.ofState s) rd r satFlags = some (nextPc, rb')) :
    applySimdSatResult s rd r satFlags = (rb'.applyToState s).setPC nextPc := by
  cases r with
  | error msg => cases h
  | ok res =>
    cases satFlags with
    | none =>
      injection h with hpair
      injection hpair with hpc' hrb'
      subst hpc' hrb'
      simp [applySimdSatResult, hpc]
    | some flags =>
      injection h with hpair
      injection hpair with hpc' hrb'
      subst hpc' hrb'
      simp [applySimdSatResult, hpc]

private theorem writeReg_optPState_advancePC_sound {OsExt VmExt : Type} (s : CpuState OsExt VmExt) {pc : BitVec 64} (hpc : s.pc = pc)
    (w : Width) (rd : Reg) (p : BitVec 64 × Option PState) :
    (match p.2 with | some ps => (s.writeReg w rd p.1).setPState ps | none => s.writeReg w rd p.1).advancePC =
      ((applyOptPState ((MachineRegs.ofState s).writeReg w rd p.1) p.2).applyToState s).setPC (pc + 4#64) := by
  rcases p with ⟨res, optPs⟩
  cases optPs <;>
    simp [applyOptPState, hpc]

private theorem evalAdrPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (page : Bool) (rd : Reg) (offset : BitVec 64) (hpc : s.pc = pc) :
    prog.evalInst (.adr page rd offset) s =
      ((evalAdrPure pc page rd offset (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalAdrPure pc page rd offset (MachineRegs.ofState s)).1 := by
  change (s.writeReg64 rd ((if page then s.pc &&& 0xfffffffffffff000#64 else s.pc) + offset)).advancePC = _
  simp [evalAdrPure, hpc]

private theorem evalAddSubImmPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : AddSubOp) (rd rn : Reg) (imm12 : BitVec 12) (shift12 : Bool)
    (hpc : s.pc = pc) :
    prog.evalInst (.addSubImm w op rd rn imm12 shift12) s =
      ((evalAddSubImmPure pc w op rd rn imm12 shift12 (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalAddSubImmPure pc w op rd rn imm12 shift12 (MachineRegs.ofState s)).1 := by
  change execAddSubImm w op rd rn imm12 shift12 s = _
  dsimp only [execAddSubImm, evalAddSubImmPure]
  rw [MachineRegs.readReg_ofState, evalAddSubNoCarry_eq]
  exact writeReg_optPState_advancePC_sound s hpc w rd _

private theorem evalLogicalImmPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : LogicalOp) (rd rn : Reg) (mask : BitVec 64) (hpc : s.pc = pc) :
    prog.evalInst (.logicalImm w op rd rn mask) s =
      ((evalLogicalImmPure pc w op rd rn mask (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalLogicalImmPure pc w op rd rn mask (MachineRegs.ofState s)).1 := by
  change execLogicalImm w op rd rn mask s = _
  dsimp only [execLogicalImm, evalLogicalImmPure]
  rw [MachineRegs.readReg_ofState, evalLogicalPure_eq w op _ _ s.pstate]
  exact writeReg_optPState_advancePC_sound s hpc w rd _

private theorem evalMoveWidePure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : MoveWideOp) (rd : Reg) (imm16 : BitVec 16) (hw : Nat) (hpc : s.pc = pc) :
    prog.evalInst (.moveWide w op rd imm16 hw) s =
      ((evalMoveWidePure pc w op rd imm16 hw (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalMoveWidePure pc w op rd imm16 hw (MachineRegs.ofState s)).1 := by
  change execMoveWide w op rd imm16 hw s = _
  dsimp only [execMoveWide, evalMoveWidePure]
  cases op <;> simp only [MachineRegs.readReg_ofState] <;>
    exact gprWrite_advancePC_sound hpc w rd _

private theorem evalBitfieldPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : BitfieldOp) (rd rn : Reg) (immr imms : Nat) (hpc : s.pc = pc) :
    prog.evalInst (.bitfield w op rd rn immr imms) s =
      ((evalBitfieldPure pc w op rd rn immr imms (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalBitfieldPure pc w op rd rn immr imms (MachineRegs.ofState s)).1 := by
  change execBitfield w op rd rn immr imms s = _
  dsimp only [execBitfield, evalBitfieldPure]
  rw [MachineRegs.readReg_ofState, MachineRegs.readReg_ofState]
  exact gprWrite_advancePC_sound hpc w rd _

private theorem evalExtrPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (rd rn rm : Reg) (lsb : Nat) (hpc : s.pc = pc) :
    prog.evalInst (.extr w rd rn rm lsb) s =
      ((evalExtrPure pc w rd rn rm lsb (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalExtrPure pc w rd rn rm lsb (MachineRegs.ofState s)).1 := by
  change (s.writeReg w rd _).advancePC = _
  dsimp only [evalExtrPure]
  cases w <;> simp only [MachineRegs.readReg32_ofState, MachineRegs.readReg64_ofState] <;>
    exact gprWrite_advancePC_sound hpc _ rd _

private theorem evalLogicalShiftPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : LogicalOp) (rd rn rm : Reg) (shift : ShiftType) (amount : Nat)
    (hpc : s.pc = pc) :
    prog.evalInst (.logicalShift w op rd rn rm shift amount) s =
      ((evalLogicalShiftPure pc w op rd rn rm shift amount (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalLogicalShiftPure pc w op rd rn rm shift amount (MachineRegs.ofState s)).1 := by
  change execLogicalShift w op rd rn rm shift amount s = _
  dsimp only [execLogicalShift, evalLogicalShiftPure]
  rw [MachineRegs.readReg_ofState, MachineRegs.readReg_ofState, evalLogicalPure_eq w op _ _ s.pstate]
  exact writeReg_optPState_advancePC_sound s hpc w rd _

private theorem evalAddSubShiftPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : AddSubOp) (rd rn rm : Reg) (shift : ShiftType) (amount : Nat)
    (hpc : s.pc = pc) :
    prog.evalInst (.addSubShift w op rd rn rm shift amount) s =
      ((evalAddSubShiftPure pc w op rd rn rm shift amount (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalAddSubShiftPure pc w op rd rn rm shift amount (MachineRegs.ofState s)).1 := by
  change execAddSubShift w op rd rn rm shift amount s = _
  dsimp only [execAddSubShift, evalAddSubShiftPure]
  rw [MachineRegs.readReg_ofState, MachineRegs.readReg_ofState, evalAddSubNoCarry_eq]
  exact writeReg_optPState_advancePC_sound s hpc w rd _

private theorem evalAddSubExtPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : AddSubOp) (rd rn rm : Reg) (ext : ExtendType) (amount : Nat)
    (hpc : s.pc = pc) :
    prog.evalInst (.addSubExt w op rd rn rm ext amount) s =
      ((evalAddSubExtPure pc w op rd rn rm ext amount (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalAddSubExtPure pc w op rd rn rm ext amount (MachineRegs.ofState s)).1 := by
  change execAddSubExt w op rd rn rm ext amount s = _
  dsimp only [execAddSubExt, evalAddSubExtPure]
  rw [MachineRegs.readReg_ofState, MachineRegs.readReg64_ofState, evalAddSubNoCarry_eq]
  exact writeReg_optPState_advancePC_sound s hpc w rd _

private theorem evalAddSubCarryPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : AddSubOp) (rd rn rm : Reg) (hpc : s.pc = pc) :
    prog.evalInst (.addSubCarry w op rd rn rm) s =
      ((evalAddSubCarryPure pc w op rd rn rm (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalAddSubCarryPure pc w op rd rn rm (MachineRegs.ofState s)).1 := by
  change execAddSubCarry w op rd rn rm s = _
  dsimp only [execAddSubCarry, evalAddSubCarryPure]
  rw [MachineRegs.readReg_ofState, MachineRegs.readReg_ofState, MachineRegs.pstate_ofState]
  exact writeReg_optPState_advancePC_sound s hpc w rd _

private theorem evalCondComparePure_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (isSub isImm : Bool) (rn : Reg) (rhs : BitVec 64) (rm : Reg)
    (nzcv : BitVec 4) (cond : CondCode) (hpc : s.pc = pc) :
    execCondCompare w isSub isImm rn rhs rm nzcv cond s =
      ((evalCondComparePure pc w isSub isImm rn rhs rm nzcv cond (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalCondComparePure pc w isSub isImm rn rhs rm nzcv cond (MachineRegs.ofState s)).1 := by
  dsimp only [execCondCompare, evalCondComparePure]
  rw [MachineRegs.pstate_ofState]
  by_cases hcond : ConditionHolds cond s.pstate
  · simp only [hcond, ↓reduceIte, MachineRegs.readReg_ofState, evalAddSubNoCarry_eq]
    generalize Arm64.evalAddSub w (if isSub then .SUBS else .ADDS) (s.readReg w rn)
      (if isImm then rhs else s.readReg w rm) none = awc
    rcases awc with ⟨_, optPs⟩
    cases optPs <;> simp [applyOptPState, hpc]
  · simp [hcond, hpc]

private theorem evalCondSelectPure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : CondSelectOp) (rd rn rm : Reg) (cond : CondCode) (hpc : s.pc = pc) :
    prog.evalInst (.condSelect w op rd rn rm cond) s =
      ((evalCondSelectPure pc w op rd rn rm cond (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalCondSelectPure pc w op rd rn rm cond (MachineRegs.ofState s)).1 := by
  change execCondSelect w op rd rn rm cond s = _
  cases op <;>
    (dsimp only [execCondSelect, evalCondSelectPure]
     simp only [MachineRegs.pstate_ofState, MachineRegs.readReg_ofState]
     exact gprWrite_advancePC_sound hpc w rd _)

private theorem evalDataProc1Pure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : DataProc1Op) (rd rn : Reg) (hpc : s.pc = pc) :
    prog.evalInst (.dataProc1 w op rd rn) s =
      ((evalDataProc1Pure pc w op rd rn (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalDataProc1Pure pc w op rd rn (MachineRegs.ofState s)).1 := by
  change execDataProc1 w op rd rn s = _
  dsimp only [execDataProc1, evalDataProc1Pure]
  rw [MachineRegs.readReg_ofState]
  exact gprWrite_advancePC_sound hpc w rd _

private theorem evalDataProc2Pure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : DataProc2Op) (rd rn rm : Reg) (hpc : s.pc = pc) :
    prog.evalInst (.dataProc2 w op rd rn rm) s =
      ((evalDataProc2Pure pc w op rd rn rm (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalDataProc2Pure pc w op rd rn rm (MachineRegs.ofState s)).1 := by
  change execDataProc2 w op rd rn rm s = _
  dsimp only [execDataProc2, evalDataProc2Pure]
  rw [MachineRegs.readReg_ofState, MachineRegs.readReg_ofState]
  exact gprWrite_advancePC_sound hpc w rd _

private theorem evalDataProc3Pure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (w : Width) (op : DataProc3Op) (rd rn rm ra : Reg) (hpc : s.pc = pc) :
    prog.evalInst (.dataProc3 w op rd rn rm ra) s =
      ((evalDataProc3Pure pc w op rd rn rm ra (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalDataProc3Pure pc w op rd rn rm ra (MachineRegs.ofState s)).1 := by
  change execDataProc3 w op rd rn rm ra s = _
  dsimp only [execDataProc3, evalDataProc3Pure]
  simp only [MachineRegs.readReg32_ofState, MachineRegs.readReg64_ofState]
  exact gprWrite_advancePC_sound hpc w rd _

private theorem evalCrc32Pure_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    (c : Bool) (sz : MemWidth) (rd rn rm : Reg) (hpc : s.pc = pc) :
    prog.evalInst (.crc32 c sz rd rn rm) s =
      ((evalCrc32Pure pc c sz rd rn rm (MachineRegs.ofState s)).2.applyToState s).setPC
        (evalCrc32Pure pc c sz rd rn rm (MachineRegs.ofState s)).1 := by
  change (s.writeReg32 rd (evalCrc32 c sz (s.readReg32 rn) (s.readReg64 rm))).advancePC = _
  simp [evalCrc32Pure, hpc]

private theorem evalFmovGprVecPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {sf : Bool} {ftype rmode : BitVec 2} {opcode : BitVec 3} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFmovGprVecPure? pc sf ftype rmode opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.fmovGprVec sf ftype rmode opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFmovGprVecPure?] at h
  split at h
  · split at h
    · injection h with hp; injection hp with h1 h2; subst h1 h2
      rename_i h6 hc
      simp [CpuProgram.evalInst, execInstWithSvc, h6, hc, hpc]
    · split at h
      · injection h with hp; injection hp with h1 h2; subst h1 h2
        rename_i h6 hc1 hc2
        simp [CpuProgram.evalInst, execInstWithSvc, h6, hc1, hc2, hpc]
      · split at h
        · injection h with hp; injection hp with h1 h2; subst h1 h2
          rename_i h6 hc1 hc2 hc3
          simp [CpuProgram.evalInst, execInstWithSvc, h6, hc1, hc2, hc3, hpc]
        · cases h
  · split at h
    · split at h
      · injection h with hp; injection hp with h1 h2; subst h1 h2
        rename_i h6 h7 hc
        simp [CpuProgram.evalInst, execInstWithSvc, h6, h7, hc, hpc]
      · split at h
        · injection h with hp; injection hp with h1 h2; subst h1 h2
          rename_i h6 h7 hc1 hc2
          simp [CpuProgram.evalInst, execInstWithSvc, h6, h7, hc1, hc2, hpc]
        · split at h
          · injection h with hp; injection hp with h1 h2; subst h1 h2
            rename_i h6 h7 hc1 hc2 hc3
            simp [CpuProgram.evalInst, execInstWithSvc, h6, h7, hc1, hc2, hc3, hpc]
          · cases h
    · exact evalFmovGprVecConvPure?_sound hpc h

private theorem evalFpImmPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {imm8 : BitVec 8} {rd : VReg} {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpImmPure? pc ftype imm8 rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.fpImm ftype imm8 rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpImmPure?] at h
  split at h
  · injection h with hp; injection hp with h1 h2; subst h1 h2
    rename_i hc
    simp [CpuProgram.evalInst, execInstWithSvc, hc, hpc]
  · split at h
    · injection h with hp; injection hp with h1 h2; subst h1 h2
      rename_i hc1 hc2
      simp [CpuProgram.evalInst, execInstWithSvc, hc1, hc2, hpc]
    · cases h

private theorem ite_true {α : Sort _} {c : Prop} [inst : Decidable c] (hc : c) (t e : α) :
    (if c then t else e) = t := by
  cases inst with
  | isTrue _ => rfl
  | isFalse hnc => exact absurd hc hnc

private theorem ite_false {α : Sort _} {c : Prop} [inst : Decidable c] (hc : ¬c) (t e : α) :
    (if c then t else e) = e := by
  cases inst with
  | isTrue hc' => exact absurd hc' hc
  | isFalse _ => rfl

private theorem evalSimdImmShiftPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q op : Bool} {immh : BitVec 4} {immb : BitVec 3} {opc : BitVec 5} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdImmShiftPure? pc q op immh immb opc rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdImmShift q op immh immb opc rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp (config := { iota := false }) only [evalSimdImmShiftPure?] at h
  repeat rw [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  by_cases himmh : (immh == 0#4) = true
  · rw [ite_true himmh] at h ⊢
    by_cases hopc0 : opc.getLsbD 0 = true
    · rw [ite_true hopc0] at h ⊢
      exact liftSimdResult?_sound hpc h
    · rw [ite_false hopc0] at h ⊢
      by_cases hc1 : (!op && opc.extractLsb' 1 4 == 0b1110#4) = true
      · rw [ite_true hc1] at h ⊢
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact simdWrite128_advancePC_sound hpc rd _
      · rw [ite_false hc1] at h ⊢
        by_cases hc2 : (op && opc.extractLsb' 1 4 == 0b1110#4) = true
        · rw [ite_true hc2] at h ⊢
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact simdWrite128_advancePC_sound hpc rd _
        · rw [ite_false hc2] at h ⊢
          by_cases hc3 : (!op && (opc.extractLsb' 1 4 &&& 0b1001#4) == 0b0000#4) = true
          · rw [ite_true hc3] at h ⊢
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact simdWrite128_advancePC_sound hpc rd _
          · rw [ite_false hc3] at h ⊢
            by_cases hc4 : (!op && (opc.extractLsb' 1 4 &&& 0b1101#4) == 0b1000#4) = true
            · rw [ite_true hc4] at h ⊢
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact simdWrite128_advancePC_sound hpc rd _
            · rw [ite_false hc4] at h ⊢
              exact liftSimdResult?_sound hpc h
  · rw [ite_false himmh] at h ⊢
    by_cases hc1 : (!op && opc == 0b01010#5 && !(immh.getLsbD 3 && !q)) = true
    · rw [ite_true hc1] at h ⊢
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact simdWrite128_advancePC_sound hpc rd _
    · rw [ite_false hc1] at h ⊢
      by_cases hc2 : (op && opc == 0b10100#5 && !immh.getLsbD 3) = true
      · rw [ite_true hc2] at h ⊢
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact simdWrite128_advancePC_sound hpc rd _
      · rw [ite_false hc2] at h ⊢
        by_cases hc3 : (op && opc == 0b00000#5 && !(immh.getLsbD 3 && !q)) = true
        · rw [ite_true hc3] at h ⊢
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact simdWrite128_advancePC_sound hpc rd _
        · rw [ite_false hc3] at h ⊢
          by_cases hc4 : (op && (opc == 0b01000#5 || opc == 0b01010#5) && !(immh.getLsbD 3 && !q)) = true
          · rw [ite_true hc4] at h ⊢
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact simdWrite128_advancePC_sound hpc rd _
          · rw [ite_false hc4] at h ⊢
            by_cases hc5 : ((opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5 || opc == 0b00110#5) &&
                !(immh.getLsbD 3 && !q)) = true
            · rw [ite_true hc5] at h
              apply liftSimdSatResult?_sound hpc
              rcases Bool.and_eq_true_iff.mp hc5 with ⟨hopc, _⟩
              have closeOpc (ho : opc = 0#5 ∨ opc = 2#5 ∨ opc = 4#5 ∨ opc = 6#5) :
                  liftSimdSatResult? pc (MachineRegs.ofState s) rd
                    (evalSimdImmShiftNonZeroExt q op immh immb opc (s.readVReg128 rd) (s.readVReg128 rn))
                    (evalSimdImmShiftNonZeroExtSatFlags q op immh immb opc (s.readVReg128 rn)) =
                  some (nextPc, rb') := by
                rcases ho with rfl | rfl | rfl | rfl <;>
                  cases op <;> cases q <;> cases hi3 : immh.getLsbD 3 <;>
                  (rw [hi3] at hc5; try cases hc5) <;>
                  (dsimp only [liftSimdSatResult?, evalSimdImmShiftNonZeroExt,
                    evalSimdImmShiftNonZeroExtSatFlags]; rw [hi3]; exact h)
              apply closeOpc
              rcases Bool.or_eq_true_iff.mp hopc with hopc123 | hopc4
              · rcases Bool.or_eq_true_iff.mp hopc123 with hopc12 | hopc3
                · rcases Bool.or_eq_true_iff.mp hopc12 with hopc1 | hopc2
                  · exact .inl (eq_of_beq hopc1)
                  · exact .inr (.inl (eq_of_beq hopc2))
                · exact .inr (.inr (.inl (eq_of_beq hopc3)))
              · exact .inr (.inr (.inr (eq_of_beq hopc4)))
            · rw [ite_false hc5] at h
              by_cases hc6 : (!op && (opc == 0b10000#5 || opc == 0b10001#5) && !immh.getLsbD 3) = true
              · rw [ite_true hc6] at h
                apply liftSimdSatResult?_sound hpc
                rcases Bool.and_eq_true_iff.mp hc6 with ⟨hop1, hi3⟩
                rcases Bool.and_eq_true_iff.mp hop1 with ⟨hnop, hopc⟩
                have hopf : op = false := by cases op <;> cases hnop; rfl
                subst hopf
                have hi3f : immh.getLsbD 3 = false := by
                  cases h3 : immh.getLsbD 3
                  · rfl
                  · rw [h3] at hi3; cases hi3
                rcases Bool.or_eq_true_iff.mp hopc with hopc0 | hopc1
                · cases eq_of_beq hopc0
                  cases q <;>
                    (dsimp only [liftSimdSatResult?, evalSimdImmShiftNonZeroExt,
                      evalSimdImmShiftNonZeroExtSatFlags]; rw [hi3f]; exact h)
                · cases eq_of_beq hopc1
                  cases q <;>
                    (dsimp only [liftSimdSatResult?, evalSimdImmShiftNonZeroExt,
                      evalSimdImmShiftNonZeroExtSatFlags]; rw [hi3f]; exact h)
              · rw [ite_false hc6] at h
                by_cases hc7 : (!op && opc == 0b10100#5 && !immh.getLsbD 3) = true
                · rw [ite_true hc7] at h
                  apply liftSimdSatResult?_sound hpc
                  rcases Bool.and_eq_true_iff.mp hc7 with ⟨hop1, hi3⟩
                  rcases Bool.and_eq_true_iff.mp hop1 with ⟨hnop, hopc⟩
                  have hopf : op = false := by cases op <;> cases hnop; rfl
                  subst hopf; cases eq_of_beq hopc
                  have hi3f : immh.getLsbD 3 = false := by
                    cases h3 : immh.getLsbD 3
                    · rfl
                    · rw [h3] at hi3; cases hi3
                  cases q <;>
                    (dsimp only [liftSimdSatResult?, evalSimdImmShiftNonZeroExt,
                      evalSimdImmShiftNonZeroExtSatFlags]; rw [hi3f]; exact h)
                · rw [ite_false hc7] at h
                  exact liftSimdSatResult?_sound hpc h

private theorem evalSimdInsDupPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q op : Bool} {imm5 : BitVec 5} {imm4 : BitVec 4} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdInsDupPure? pc q op imm5 imm4 rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdInsDup q op imm5 imm4 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp (config := { iota := false }) only [evalSimdInsDupPure?] at h
  repeat rw [MachineRegs.readVReg128_ofState] at h
  repeat rw [MachineRegs.readReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  by_cases himm5 : ((imm5.extractLsb' 0 4) == 0#4) = true
  · rw [ite_true himm5] at h; cases h
  · rw [ite_false himm5] at h ⊢
    by_cases hc1 : (!op && imm4 == 0b0001#4 && !((if (imm5.extractLsb' 0 1) == 1#1 then 8 else if (imm5.extractLsb' 0 2) == 2#2 then 16 else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) == 64 && !q)) = true
    · rw [ite_true hc1] at h ⊢
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact simdWrite128_advancePC_sound hpc rd _
    · rw [ite_false hc1] at h ⊢
      by_cases hc2 : (!op && imm4 == 0b0000#4 && !((if (imm5.extractLsb' 0 1) == 1#1 then 8 else if (imm5.extractLsb' 0 2) == 2#2 then 16 else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) == 64 && !q)) = true
      · rw [ite_true hc2] at h ⊢
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact simdWrite128_advancePC_sound hpc rd _
      · rw [ite_false hc2] at h ⊢
        by_cases hc3 : (q && !op && imm4 == 0b0011#4) = true
        · rw [ite_true hc3] at h ⊢
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact simdWrite128_advancePC_sound hpc rd _
        · rw [ite_false hc3] at h ⊢
          by_cases hc4 : (!op && imm4 == 0b0111#4 && ((q && (if (imm5.extractLsb' 0 1) == 1#1 then 8 else if (imm5.extractLsb' 0 2) == 2#2 then 16 else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) == 64) || (!q && (if (imm5.extractLsb' 0 1) == 1#1 then 8 else if (imm5.extractLsb' 0 2) == 2#2 then 16 else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) < 64))) = true
          · rw [ite_true hc4] at h ⊢
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact gprWrite_advancePC_sound hpc _ _ _
          · rw [ite_false hc4] at h ⊢
            by_cases hc5 : (!op && imm4 == 0b0101#4 && ((q && (if (imm5.extractLsb' 0 1) == 1#1 then 8 else if (imm5.extractLsb' 0 2) == 2#2 then 16 else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) < 64) || (!q && (if (imm5.extractLsb' 0 1) == 1#1 then 8 else if (imm5.extractLsb' 0 2) == 2#2 then 16 else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) < 32))) = true
            · rw [ite_true hc5] at h ⊢
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact gprWrite_advancePC_sound hpc _ _ _
            · rw [ite_false hc5] at h ⊢
              by_cases hc6 : (q && op) = true
              · rw [ite_true hc6] at h ⊢
                injection h with hp; injection hp with h1 h2; subst h1 h2
                exact simdWrite128_advancePC_sound hpc rd _
              · rw [ite_false hc6] at h; cases h

private theorem evalSimdThreeSamePure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q u : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 5} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdThreeSamePure? pc q u size rm opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdThreeSame q u size rm opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp (config := { iota := false }) only [evalSimdThreeSamePure?] at h
  repeat rw [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  by_cases hopc3 : (opcode == 0b00011#5) = true
  · rw [ite_true hopc3] at h ⊢
    cases eq_of_beq hopc3
    rcases size with ⟨⟨sz, hsz⟩⟩
    cases u <;> (
      match sz with
      | 0 | 1 =>
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact simdWrite128_advancePC_sound hpc rd _
      | 2 | 3 =>
        first
        | (injection h with hp; injection hp with h1 h2; subst h1 h2
           exact simdWrite128_advancePC_sound hpc rd _)
        | (cases q <;> exact liftSimdSatResult?_sound hpc h)
      | _ + 4 => omega)
  · rw [ite_false hopc3] at h ⊢
    by_cases hsz : (size == 0b11#2 && !q) = true
    · rw [ite_true hsz] at h ⊢
      exact liftSimdSatResult?_sound hpc h
    · rw [ite_false hsz] at h ⊢
      by_cases hc1 : (opcode == 0b10000#5) = true
      · rw [ite_true hc1] at h ⊢
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact simdWrite128_advancePC_sound hpc rd _
      · rw [ite_false hc1] at h ⊢
        by_cases hc2 : (opcode == 0b10001#5) = true
        · rw [ite_true hc2] at h ⊢
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact simdWrite128_advancePC_sound hpc rd _
        · rw [ite_false hc2] at h ⊢
          by_cases hc3 : (opcode == 0b00111#5) = true
          · rw [ite_true hc3] at h ⊢
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact simdWrite128_advancePC_sound hpc rd _
          · rw [ite_false hc3] at h ⊢
            by_cases hc4 : (opcode == 0b00110#5) = true
            · rw [ite_true hc4] at h ⊢
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact simdWrite128_advancePC_sound hpc rd _
            · rw [ite_false hc4] at h ⊢
              by_cases hc5 : (opcode == 0b01000#5) = true
              · rw [ite_true hc5] at h ⊢
                injection h with hp; injection hp with h1 h2; subst h1 h2
                exact simdWrite128_advancePC_sound hpc rd _
              · rw [ite_false hc5] at h ⊢
                by_cases hc6 : (!u && opcode == 0b10111#5) = true
                · rw [ite_true hc6] at h ⊢
                  injection h with hp; injection hp with h1 h2; subst h1 h2
                  exact simdWrite128_advancePC_sound hpc rd _
                · rw [ite_false hc6] at h ⊢
                  by_cases hc7 : (opcode == 0b10010#5 && size != 0b11#2) = true
                  · rw [ite_true hc7] at h
                    apply liftSimdSatResult?_sound hpc
                    rcases Bool.and_eq_true_iff.mp hc7 with ⟨hopc, hsz3⟩
                    cases eq_of_beq hopc
                    rcases size with ⟨⟨sz, hlt⟩⟩
                    match sz with
                    | 0 | 1 | 2 => cases q <;> cases u <;> exact h
                    | 3 => cases hsz3
                    | _ + 4 => omega
                  · rw [ite_false hc7] at h
                    by_cases hc8 : (opcode == 0b10011#5 && !u && size != 0b11#2) = true
                    · rw [ite_true hc8] at h
                      apply liftSimdSatResult?_sound hpc
                      rcases Bool.and_eq_true_iff.mp hc8 with ⟨hop1, hsz3⟩
                      rcases Bool.and_eq_true_iff.mp hop1 with ⟨hopc, hnu⟩
                      cases eq_of_beq hopc
                      have huf : u = false := by cases u <;> cases hnu; rfl
                      subst huf
                      rcases size with ⟨⟨sz, hlt⟩⟩
                      match sz with
                      | 0 | 1 | 2 => cases q <;> exact h
                      | 3 => cases hsz3
                      | _ + 4 => omega
                    · rw [ite_false hc8] at h
                      by_cases hc9 : (opcode == 0b10011#5 && u && size == 0b00#2) = true
                      · rw [ite_true hc9] at h
                        apply liftSimdSatResult?_sound hpc
                        rcases Bool.and_eq_true_iff.mp hc9 with ⟨hop1, hsz0⟩
                        rcases Bool.and_eq_true_iff.mp hop1 with ⟨hopc, hu⟩
                        cases eq_of_beq hopc; subst hu; cases eq_of_beq hsz0
                        exact h
                      · rw [ite_false hc9] at h
                        exact liftSimdSatResult?_sound hpc h

private theorem evalSimdTwoRegMiscPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q u : Bool} {size : BitVec 2} {opcode : BitVec 5} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdTwoRegMiscPure? pc q u size opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdTwoRegMisc q u size opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp (config := { iota := false }) only [evalSimdTwoRegMiscPure?] at h
  repeat rw [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  by_cases hc1 : (!u && opcode == 0b00000#5 && size != 0b11#2) = true
  · rw [ite_true hc1] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact simdWrite128_advancePC_sound hpc rd _
  · rw [ite_false hc1] at h ⊢
    by_cases hc2 : (u && opcode == 0b00000#5 && decide (size.toNat < 2)) = true
    · rw [ite_true hc2] at h ⊢
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact simdWrite128_advancePC_sound hpc rd _
    · rw [ite_false hc2] at h ⊢
      by_cases hc3 : (!u && opcode == 0b01000#5 && !(size == 0b11#2 && !q)) = true
      · rw [ite_true hc3] at h ⊢
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact simdWrite128_advancePC_sound hpc rd _
      · rw [ite_false hc3] at h ⊢
        by_cases hc4 : (u && opcode == 0b01000#5 && !(size == 0b11#2 && !q)) = true
        · rw [ite_true hc4] at h ⊢
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact simdWrite128_advancePC_sound hpc rd _
        · rw [ite_false hc4] at h ⊢
          by_cases hc5 : (!u && opcode == 0b01001#5 && !(size == 0b11#2 && !q)) = true
          · rw [ite_true hc5] at h ⊢
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact simdWrite128_advancePC_sound hpc rd _
          · rw [ite_false hc5] at h ⊢
            by_cases hc6 : (u && opcode == 0b01001#5 && !(size == 0b11#2 && !q)) = true
            · rw [ite_true hc6] at h ⊢
              injection h with hp; injection hp with h1 h2; subst h1 h2
              exact simdWrite128_advancePC_sound hpc rd _
            · rw [ite_false hc6] at h ⊢
              by_cases hc7 : (!u && opcode == 0b01010#5 && !(size == 0b11#2 && !q)) = true
              · rw [ite_true hc7] at h ⊢
                injection h with hp; injection hp with h1 h2; subst h1 h2
                exact simdWrite128_advancePC_sound hpc rd _
              · rw [ite_false hc7] at h ⊢
                by_cases hc8 : (u && opcode == 0b00101#5 && size == 0b00#2) = true
                · rw [ite_true hc8] at h ⊢
                  injection h with hp; injection hp with h1 h2; subst h1 h2
                  exact simdWrite128_advancePC_sound hpc rd _
                · rw [ite_false hc8] at h ⊢
                  by_cases hc9 : (!u && opcode == 0b00101#5 && size == 0b00#2) = true
                  · rw [ite_true hc9] at h ⊢
                    injection h with hp; injection hp with h1 h2; subst h1 h2
                    exact simdWrite128_advancePC_sound hpc rd _
                  · rw [ite_false hc9] at h ⊢
                    by_cases hc10 : (!u && opcode == 0b00001#5 && size == 0b00#2) = true
                    · rw [ite_true hc10] at h
                      apply liftSimdSatResult?_sound hpc
                      rcases Bool.and_eq_true_iff.mp hc10 with ⟨huo, hsz0⟩
                      rcases Bool.and_eq_true_iff.mp huo with ⟨hnu, hopc⟩
                      have huf : u = false := by cases u <;> cases hnu; rfl
                      subst huf; cases eq_of_beq hopc; cases eq_of_beq hsz0
                      exact h
                    · rw [ite_false hc10] at h
                      by_cases hc11 : (!u && opcode == 0b10010#5 && size != 0b11#2) = true
                      · rw [ite_true hc11] at h
                        apply liftSimdSatResult?_sound hpc
                        rcases Bool.and_eq_true_iff.mp hc11 with ⟨huo, hsz3⟩
                        rcases Bool.and_eq_true_iff.mp huo with ⟨hnu, hopc⟩
                        have huf : u = false := by cases u <;> cases hnu; rfl
                        subst huf; cases eq_of_beq hopc
                        rcases size with ⟨⟨sz, hlt⟩⟩
                        match sz with
                        | 0 | 1 | 2 => cases q <;> exact h
                        | 3 => cases hsz3
                        | _ + 4 => omega
                      · rw [ite_false hc11] at h
                        by_cases hc12 : (u && opcode == 0b10011#5 && size != 0b11#2) = true
                        · rw [ite_true hc12] at h
                          apply liftSimdSatResult?_sound hpc
                          rcases Bool.and_eq_true_iff.mp hc12 with ⟨huo, hsz3⟩
                          rcases Bool.and_eq_true_iff.mp huo with ⟨hu, hopc⟩
                          subst hu; cases eq_of_beq hopc
                          rcases size with ⟨⟨sz, hlt⟩⟩
                          match sz with
                          | 0 | 1 | 2 => cases q <;> exact h
                          | 3 => cases hsz3
                          | _ + 4 => omega
                        · rw [ite_false hc12] at h
                          exact liftSimdSatResult?_sound hpc h

private theorem evalSimdAcrossLanesPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q u : Bool} {size : BitVec 2} {opcode : BitVec 5} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdAcrossLanesPure? pc q u size opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdAcrossLanes q u size opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp (config := { iota := false }) only [evalSimdAcrossLanesPure?, simdUmaxvVal] at h
  repeat rw [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  by_cases hc1 : (u && opcode == 0b01010#5 && !(size == 0b10#2 && !q) && size != 0b11#2) = true
  · rw [ite_true hc1] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact simdWrite128_advancePC_sound hpc rd _
  · rw [ite_false hc1] at h ⊢
    by_cases hc2 : (opcode == 0b01100#5 || opcode == 0b11100#5 || opcode == 0b01111#5 || opcode == 0b11111#5) = true
    · rw [ite_true hc2] at h; cases h
    · rw [ite_false hc2] at h ⊢
      by_cases hc3 : ((size == 0b10#2 && !q) || size == 0b11#2) = true
      · rw [ite_true hc3] at h; cases h
      · rw [ite_false hc3] at h ⊢
        by_cases hc4 : (opcode == 0b00011#5 || (!u && opcode == 0b11011#5)) = true
        · rw [ite_true hc4] at h ⊢
          injection h with hp; injection hp with h1 h2; subst h1 h2
          exact simdWrite128_advancePC_sound hpc rd _
        · rw [ite_false hc4] at h ⊢
          by_cases hc5 : (opcode == 0b01010#5 || opcode == 0b11010#5) = true
          · rw [ite_true hc5] at h ⊢
            injection h with hp; injection hp with h1 h2; subst h1 h2
            exact simdWrite128_advancePC_sound hpc rd _
          · rw [ite_false hc5] at h; cases h

private theorem evalSimdExtPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q : Bool} {rm : VReg} {imm4 : BitVec 4} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdExtPure? pc q rm imm4 rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdExt q rm imm4 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdExtPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  split at h
  · cases h
  · rename_i hc
    simp only [CpuProgram.evalInst, execInstWithSvc, hc, Bool.false_eq_true, ↓reduceIte]
    split at h
    · rename_i hq; simp only [hq, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact simdWrite128_advancePC_sound hpc rd _
    · rename_i hq; simp only [hq, Bool.false_eq_true, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      simp [hpc]

private theorem evalSimdDupScalarPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {imm5 : BitVec 5} {rn rd : VReg} {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdDupScalarPure? pc imm5 rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdDupScalar imm5 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdDupScalarPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  split at h
  · cases h
  · rename_i hc
    injection h with hp; injection hp with h1 h2; subst h1 h2
    simp only [CpuProgram.evalInst, execInstWithSvc, hc, Bool.false_eq_true, ↓reduceIte]
    exact simdWrite128_advancePC_sound hpc rd _

/-! ## Master Soundness Theorem -/

private theorem setDit_self_setPC {OsExt VmExt : Type} {s s' : CpuState OsExt VmExt} {rb' : MachineRegs} {nextPc : BitVec 64}
    (h : s' = (rb'.applyToState s).setPC nextPc) :
    s' = ((rb'.applyToState s).setDit s'.dit).setPC nextPc := by
  subst h; cases s; rfl

/-- Master soundness theorem for `evalPureInstr?`: whenever `evalPureInstr?` returns
    `some (nextPc, rb')` on `(pc, MachineRegs.ofState s)` with `s.pc = pc`, single-step
    instruction evaluation `prog.evalInst inst s` produces
    `((rb'.applyToState s).setDit (prog.evalInst inst s).dit).setPC nextPc`
    (preserving `status`, `mem`, `tpidrEl0`, `exclFails`, `symtab`, and `os`). -/
theorem evalPureInstr?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {inst : Instr}
    {s : CpuState OsExt VmExt} {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (heval : evalPureInstr? pc inst (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst inst s =
      ((rb'.applyToState s).setDit (prog.evalInst inst s).dit).setPC nextPc := by
  cases inst with
  | sysReg isRead sysreg rt =>
    dsimp only [evalPureInstr?] at heval
    split at heval
    · next hcond =>
      apply setDit_self_setPC
      injection heval with hp; injection hp with h1 h2; subst h1 h2
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      rcases hcond with ⟨rfl, rfl⟩
      change (s.writeReg64 rt 4#64).advancePC = _
      simp [hpc]
    · split at heval
      · next _ hcond =>
        injection heval with hp; injection hp with h1 h2; subst h1 h2
        simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hcond
        rcases hcond with ⟨rfl, rfl⟩
        cases s
        simp [CpuProgram.evalInst, execInstWithSvc, CpuState.advancePC, CpuState.setPC, CpuState.setDit,
          MachineRegs.applyToState, MachineRegs.ofState, SimdRegs.toVRegFile_ofVRegFile] at hpc ⊢
        refine ⟨?_, hpc⟩
        apply RegFile.ext; funext idx; cases idx using fin32_elim <;> rfl
      · cases heval
  | msrDitImm imm4 =>
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    cases s
    simp [CpuProgram.evalInst, execInstWithSvc, CpuState.advancePC, CpuState.setPC, CpuState.setDit,
      MachineRegs.applyToState, MachineRegs.ofState, SimdRegs.toVRegFile_ofVRegFile] at hpc ⊢
    refine ⟨?_, hpc⟩
    apply RegFile.ext; funext idx; cases idx using fin32_elim <;> rfl
  | simdShlScalar shift rn rd =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change (s.writeVReg64 rd (s.readVReg64 rn <<< shift.toNat)).advancePC = _
    simp [CpuState.advancePC, CpuState.setPC, CpuState.writeVReg64, CpuState.writeVReg128, hpc]
  | adr page rd offset =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalAdrPure_sound page rd offset hpc
  | addSubImm w op rd rn imm12 shift12 =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalAddSubImmPure_sound w op rd rn imm12 shift12 hpc
  | logicalImm w op rd rn mask =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalLogicalImmPure_sound w op rd rn mask hpc
  | moveWide w op rd imm16 hw =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalMoveWidePure_sound w op rd imm16 hw hpc
  | bitfield w op rd rn immr imms =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalBitfieldPure_sound w op rd rn immr imms hpc
  | extr w rd rn rm lsb =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalExtrPure_sound w rd rn rm lsb hpc
  | logicalShift w op rd rn rm shift amount =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalLogicalShiftPure_sound w op rd rn rm shift amount hpc
  | addSubShift w op rd rn rm shift amount =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalAddSubShiftPure_sound w op rd rn rm shift amount hpc
  | addSubExt w op rd rn rm ext amount =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalAddSubExtPure_sound w op rd rn rm ext amount hpc
  | addSubCarry w op rd rn rm =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalAddSubCarryPure_sound w op rd rn rm hpc
  | condCompareReg w isSub rn rm nzcv cond =>
    apply setDit_self_setPC
    injection heval with hp
    have h1 := congrArg Prod.fst hp; have h2 := congrArg Prod.snd hp; subst h1 h2
    exact evalCondComparePure_sound w isSub false rn 0#64 rm nzcv cond hpc
  | condCompareImm w isSub rn imm5 nzcv cond =>
    apply setDit_self_setPC
    injection heval with hp
    have h1 := congrArg Prod.fst hp; have h2 := congrArg Prod.snd hp; subst h1 h2
    exact evalCondComparePure_sound w isSub true rn (imm5.zeroExtend 64) .xzr nzcv cond hpc
  | condSelect w op rd rn rm cond =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalCondSelectPure_sound w op rd rn rm cond hpc
  | dataProc1 w op rd rn =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalDataProc1Pure_sound w op rd rn hpc
  | dataProc2 w op rd rn rm =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalDataProc2Pure_sound w op rd rn rm hpc
  | dataProc3 w op rd rn rm ra =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalDataProc3Pure_sound w op rd rn rm ra hpc
  | crc32 c sz rd rn rm =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    exact evalCrc32Pure_sound c sz rd rn rm hpc
  | b offset =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.setPC (s.pc + offset) = _
    simp [hpc]
  | bl offset =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change (s.writeReg64 Reg.lr (s.pc + 4#64)).setPC (s.pc + offset) = _
    simp [hpc]
  | bCond cond offset =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change (if ConditionHolds cond s.pstate then s.setPC (s.pc + offset) else s.advancePC) = _
    by_cases hc : ConditionHolds cond s.pstate <;>
      simp [hc, hpc, CpuState.advancePC, CpuState.setPC]
  | br rn =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.setPC (s.readReg64 rn) = _
    simp
  | blr rn =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change (s.writeReg64 Reg.lr (s.pc + 4#64)).setPC (s.readReg64 rn) = _
    simp [hpc]
  | ret rn =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.setPC (s.readReg64 rn) = _
    simp
  | cbz w isNonZero rt offset =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change (if (if isNonZero then (s.readReg w rt == 0#64) != true else s.readReg w rt == 0#64)
            then s.setPC (s.pc + offset) else s.advancePC) = _
    cases isNonZero <;> by_cases hz : s.readReg w rt = 0#64 <;>
      simp [hz, hpc, CpuState.advancePC, CpuState.setPC]
  | tbz w isNonZero rt bitPos offset =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change (if (s.readReg64 rt).getLsbD bitPos == isNonZero
            then s.setPC (s.pc + offset) else s.advancePC) = _
    by_cases hc : (s.readReg64 rt).getLsbD bitPos == isNonZero <;>
      simp [hc, hpc, CpuState.advancePC, CpuState.setPC]
  | nop =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.advancePC = _
    simpa using (MachineRegs.advancePC_applyToState (MachineRegs.ofState s) s hpc)
  | hint imm =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.advancePC = _
    simpa using (MachineRegs.advancePC_applyToState (MachineRegs.ofState s) s hpc)
  | barrier crm op2 =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.advancePC = _
    simpa using (MachineRegs.advancePC_applyToState (MachineRegs.ofState s) s hpc)
  | prfm prfop addr =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.advancePC = _
    simpa using (MachineRegs.advancePC_applyToState (MachineRegs.ofState s) s hpc)
  | prfmLit prfop offset =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change s.advancePC = _
    simpa using (MachineRegs.advancePC_applyToState (MachineRegs.ofState s) s hpc)
  | fmovGprVec sf ftype rmode opcode rn rd =>
    exact setDit_self_setPC (evalFmovGprVecPure?_sound hpc heval)
  | fpImm ftype imm8 rd =>
    exact setDit_self_setPC (evalFpImmPure?_sound hpc heval)
  | simdImmShift q op immh immb opc rn rd =>
    exact setDit_self_setPC (evalSimdImmShiftPure?_sound hpc heval)
  | simdInsDup q op imm5 imm4 rn rd =>
    exact setDit_self_setPC (evalSimdInsDupPure?_sound hpc heval)
  | simdThreeSame q u size rm opcode rn rd =>
    exact setDit_self_setPC (evalSimdThreeSamePure?_sound hpc heval)
  | simdTwoRegMisc q u size opcode rn rd =>
    exact setDit_self_setPC (evalSimdTwoRegMiscPure?_sound hpc heval)
  | simdAcrossLanes q u size opcode rn rd =>
    exact setDit_self_setPC (evalSimdAcrossLanesPure?_sound hpc heval)
  | simdExt q rm imm4 rn rd =>
    exact setDit_self_setPC (evalSimdExtPure?_sound hpc heval)
  | simdDupScalar imm5 rn rd =>
    exact setDit_self_setPC (evalSimdDupScalarPure?_sound hpc heval)
  | simdAddpScalar rn rd =>
    apply setDit_self_setPC
    injection heval with hp; injection hp with h1 h2; subst h1 h2
    change (s.writeVReg64 rd ((s.readVReg128 rn).extractLsb' 0 64 + (s.readVReg128 rn).extractLsb' 64 64)).advancePC = _
    simp [CpuState.advancePC, CpuState.setPC, CpuState.writeVReg64, CpuState.writeVReg128, hpc]
  | simdPermute q size rm opcode rn rd => exact setDit_self_setPC (evalSimdPermutePure?_sound hpc heval)
  | simdThreeDiff q u size rm opcode rn rd => exact setDit_self_setPC (evalSimdThreeDiffPure?_sound hpc heval)
  | simdTbl q rm len isTbx rn rd => exact setDit_self_setPC (evalSimdTblPure?_sound hpc heval)
  | simdPmull q is64 rm rn rd => exact setDit_self_setPC (evalSimdPmullPure?_sound hpc heval)
  | fpCompare ftype rm op rn opcode2 => exact setDit_self_setPC (evalFpComparePure?_sound hpc heval)
  | fpDataProc1 ftype opcode rn rd => exact setDit_self_setPC (evalFpDataProc1Pure?_sound hpc heval)
  | fpDataProc2 ftype rm opcode rn rd => exact setDit_self_setPC (evalFpDataProc2Pure?_sound hpc heval)
  | fpCondCompare ftype rm cond rn op nzcv => exact setDit_self_setPC (evalFpCondComparePure?_sound hpc heval)
  | fpCondSelect ftype rm cond rn rd => exact setDit_self_setPC (evalFpCondSelectPure?_sound hpc heval)
  | fpDataProc3 ftype o1 rm o0 ra rn rd => exact setDit_self_setPC (evalFpDataProc3Pure?_sound hpc heval)
  | fpFixedConv sf ftype rmode opcode scale rn rd => exact setDit_self_setPC (evalFpFixedConvPure?_sound hpc heval)
  | aes op rd rn => exact setDit_self_setPC (evalAesPure?_sound hpc heval)
  | cryptoSha2Reg opcode rn rd => exact setDit_self_setPC (evalCryptoSha2RegPure?_sound hpc heval)
  | cryptoSha3Reg opcode rm rn rd => exact setDit_self_setPC (evalCryptoSha3RegPure?_sound hpc heval)
  | cryptoSha512Reg2 rn rd => exact setDit_self_setPC (evalCryptoSha512Reg2Pure?_sound hpc heval)
  | cryptoSha512Reg3 opcode rm rn rd => exact setDit_self_setPC (evalCryptoSha512Reg3Pure?_sound hpc heval)
  | cryptoSha3FourReg isBcax rm ra rn rd => exact setDit_self_setPC (evalCryptoSha3FourRegPure?_sound hpc heval)
  | cryptoXar rm imm6 rn rd => exact setDit_self_setPC (evalCryptoXarPure?_sound hpc heval)
  | simdFabdScalar is64 rm rn rd => exact setDit_self_setPC (evalSimdFabdScalarPure?_sound hpc heval)
  | simdIntToFpScalar unsigned is64 rn rd => exact setDit_self_setPC (evalSimdIntToFpScalarPure?_sound hpc heval)
  | simdFpToIntScalar unsigned is64 rn rd => exact setDit_self_setPC (evalSimdFpToIntScalarPure?_sound hpc heval)
  | simdFmulElem2s idx rm rn rd => exact setDit_self_setPC (evalSimdFmulElem2sPure?_sound hpc heval)
  | simdFaddpScalar is64 rn rd => exact setDit_self_setPC (evalSimdFaddpScalarPure?_sound hpc heval)
  | _ => cases heval

end Carbon
