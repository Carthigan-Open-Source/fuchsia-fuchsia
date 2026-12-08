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

/-!
# Extended SIMD, Cryptographic, and Scalar FP-Compare Pure Evaluators (`ProofLib.BV.EvalPureSimdExt`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, `Init`-only).
- **Purpose**: Total computable pure evaluators `eval*Pure?` over `(pc, MachineRegs)` and
  `Arm64.CpuProgram.evalInst` soundness/completeness theorems for:
  - AdvSIMD vector permute (`simdPermute`: `UZP1`, `TRN1`, `ZIP1`, `UZP2`, `TRN2`, `ZIP2`),
  - AdvSIMD three-different (`simdThreeDiff`: `SADDL`/`UADDL`, `SADDW`/`UADDW`, `SSUBL`/`USUBL`,
    `SSUBW`/`USUBW`, `ADDHN`/`RADDHN`, `SABAL`/`UABAL`, `SUBHN`/`RSUBHN`, `SABDL`/`UABDL`,
    `SMLAL`/`UMLAL`, `SMLSL`/`UMLSL`, `SMULL`/`UMULL`, and `*2` variants),
  - AdvSIMD byte-table lookup (`simdTbl`: `TBL` and `TBX` over 1–4 consecutive registers),
  - AdvSIMD polynomial multiply long (`simdPmull`: `PMULL` and `PMULL2`),
  - Scalar floating-point compare (`fpCompare`: `FCMP` and `FCMPE`, register and `#0.0` forms),
  - AdvSIMD scalar FP & `2S` indexed `FMUL` (`simdFabdScalar`, `simdIntToFpScalar`,
    `simdFpToIntScalar`, `simdFmulElem2s`, `simdFaddpScalar`),
  - `FEAT_AES` (`aes`: `AESE`, `AESD`, `AESMC`, `AESIMC`), and
  - `FEAT_SHA1` / `FEAT_SHA256` / `FEAT_SHA512` / `FEAT_SHA3` (`cryptoSha2Reg`, `cryptoSha3Reg`,
    `cryptoSha512Reg2`, `cryptoSha512Reg3`, `cryptoSha3FourReg`, `cryptoXar`).
-/

public section

namespace Carbon

open Arm64

/-! ## Finite `BitVec` Case-Split & State-Update Bridge Helpers -/

@[elab_as_elim]
private theorem fin4_elim {P : BitVec 2 → Prop}
    (h0 : P 0#2) (h1 : P 1#2) (h2 : P 2#2) (h3 : P 3#2)
    (idx : BitVec 2) : P idx := by
  rcases idx with ⟨⟨n, hn⟩⟩
  match n with
  | 0 => exact h0 | 1 => exact h1 | 2 => exact h2 | 3 => exact h3
  | _ + 4 => omega

@[elab_as_elim]
private theorem fin8_elim {P : BitVec 3 → Prop}
    (h0 : P 0#3) (h1 : P 1#3) (h2 : P 2#3) (h3 : P 3#3)
    (h4 : P 4#3) (h5 : P 5#3) (h6 : P 6#3) (h7 : P 7#3)
    (idx : BitVec 3) : P idx := by
  rcases idx with ⟨⟨n, hn⟩⟩
  match n with
  | 0 => exact h0 | 1 => exact h1 | 2 => exact h2 | 3 => exact h3
  | 4 => exact h4 | 5 => exact h5 | 6 => exact h6 | 7 => exact h7
  | _ + 8 => omega

@[elab_as_elim]
private theorem fin16_elim {P : BitVec 4 → Prop}
    (h0  : P 0#4)  (h1  : P 1#4)  (h2  : P 2#4)  (h3  : P 3#4)
    (h4  : P 4#4)  (h5  : P 5#4)  (h6  : P 6#4)  (h7  : P 7#4)
    (h8  : P 8#4)  (h9  : P 9#4)  (h10 : P 10#4) (h11 : P 11#4)
    (h12 : P 12#4) (h13 : P 13#4) (h14 : P 14#4) (h15 : P 15#4)
    (idx : BitVec 4) : P idx := by
  rcases idx with ⟨⟨n, hn⟩⟩
  match n with
  | 0  => exact h0  | 1  => exact h1  | 2  => exact h2  | 3  => exact h3
  | 4  => exact h4  | 5  => exact h5  | 6  => exact h6  | 7  => exact h7
  | 8  => exact h8  | 9  => exact h9  | 10 => exact h10 | 11 => exact h11
  | 12 => exact h12 | 13 => exact h13 | 14 => exact h14 | 15 => exact h15
  | _ + 16 => omega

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

private theorem simdWrite128_advancePC_sound {OsExt VmExt : Type} {pc : BitVec 64} {s : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : BitVec 5) (val : BitVec 128) :
    (s.writeVReg128 rd val).advancePC =
      (((MachineRegs.ofState s).writeVReg128 rd val).applyToState s).setPC (pc + 4#64) := by
  have h1 : ((MachineRegs.ofState s).writeVReg128 rd val).applyToState s = s.writeVReg128 rd val := by
    rw [← MachineRegs.ofState_writeVReg128]
    exact MachineRegs.applyToState_ofState (s.writeVReg128 rd val)
  rw [h1]
  simp [CpuState.advancePC, CpuState.setPC, CpuState.writeVReg128, hpc]

private theorem eq_setPC_of_advancePC {OsExt VmExt : Type} {pc : BitVec 64} {s lhs : CpuState OsExt VmExt} (hpc : s.pc = pc)
    (rd : VReg) {val : BitVec 128} (h : lhs = (s.writeVReg128 rd val).advancePC) :
    lhs = (((MachineRegs.ofState s).writeVReg128 rd val).applyToState s).setPC (pc + 4#64) :=
  h.trans (simdWrite128_advancePC_sound hpc rd val)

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

/-! ## Pure 128-Bit Vector Value Helpers -/

/-- Pure 128-bit vector permute computation (`UZP1`, `TRN1`, `ZIP1`, `UZP2`, `TRN2`, `ZIP2`)
    expressed via `List.range` so concrete arrangements reduce directly in the kernel without
    `WellFounded` range loops. -/
@[expose] def evalSimdPermuteVal (q : Bool) (size : BitVec 2) (opcode : BitVec 3)
    (vn vm : BitVec 128) : BitVec 128 :=
  let esize := 8 <<< size.toNat
  let halfLanes := ((if q then 128 else 64) / esize) / 2
  if opcode == 0b001#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize (2 * i)
      let e1 := getSimdLane vm esize (2 * i)
      (acc ||| (e0 <<< (i * esize))) ||| (e1 <<< ((halfLanes + i) * esize))) 0#128
  else if opcode == 0b101#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize (2 * i + 1)
      let e1 := getSimdLane vm esize (2 * i + 1)
      (acc ||| (e0 <<< (i * esize))) ||| (e1 <<< ((halfLanes + i) * esize))) 0#128
  else if opcode == 0b011#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize i
      let e1 := getSimdLane vm esize i
      (acc ||| (e0 <<< ((2 * i) * esize))) ||| (e1 <<< ((2 * i + 1) * esize))) 0#128
  else if opcode == 0b111#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize (halfLanes + i)
      let e1 := getSimdLane vm esize (halfLanes + i)
      (acc ||| (e0 <<< ((2 * i) * esize))) ||| (e1 <<< ((2 * i + 1) * esize))) 0#128
  else
    let part := if opcode == 0b110#3 then 1 else 0
    (List.range halfLanes).foldl (fun acc p =>
      (acc ||| (getSimdLane vn esize (2 * p + part) <<< ((2 * p) * esize))) |||
        (getSimdLane vm esize (2 * p + part) <<< ((2 * p + 1) * esize))) 0#128

/-- Pure byte-table lookup computation for `TBL` (`isTbx = false`) and `TBX` (`isTbx = true`)
    over up to 4 pre-read 128-bit table registers `t0..t3`. -/
@[expose] def evalSimdTblVal (q : Bool) (len : BitVec 2) (isTbx : Bool)
    (t0 t1 t2 t3 idxV vd : BitVec 128) : BitVec 128 :=
  let nTbl := len.toNat + 1
  let tblReg (k : Nat) : BitVec 128 :=
    match k with
    | 0 => t0
    | 1 => t1
    | 2 => t2
    | _ => t3
  let elems := if q then 16 else 8
  (List.range elems).foldl (fun acc i =>
    let idx := ((idxV >>> (i * 8)) &&& 0xff#128).toNat
    let b : BitVec 128 :=
      if idx < 16 * nTbl then
        ((tblReg (idx / 16)) >>> ((idx % 16) * 8)) &&& 0xff#128
      else if isTbx then
        (vd >>> (i * 8)) &&& 0xff#128
      else
        0#128
    acc ||| (b <<< (i * 8))) 0#128

/-- Pure 128-bit schedule update 0 helper for `SHA256SU0 Vd.4S, Vn.4S`. -/
@[expose] def evalCryptoSha256Su0Val (vd vn : BitVec 128) : BitVec 128 :=
  let t : BitVec 128 := (vn.extractLsb' 0 32) ++ (vd.extractLsb' 32 96)
  (List.range 4).foldl (fun acc e =>
    let elt := t.extractLsb' (e * 32) 32
    let s0 := elt.rotateRight 7 ^^^ elt.rotateRight 18 ^^^ (elt >>> 3)
    let out := s0 + vd.extractLsb' (e * 32) 32
    acc ||| (out.zeroExtend 128 <<< (e * 32))) 0#128

/-- Pure 128-bit SHA-1 hash update helper for `SHA1C` (`0#3`), `SHA1P` (`1#3`), and `SHA1M` (`2#3`). -/
@[expose] def evalCryptoSha1HashVal (opcode : BitVec 3) (vd vn vm : BitVec 128) : BitVec 128 :=
  ((List.range 4).foldl (fun (xy : BitVec 128 × BitVec 32) e =>
    let x := xy.1
    let y := xy.2
    let x0 := x.extractLsb' 0 32
    let x1 := x.extractLsb' 32 32
    let x2 := x.extractLsb' 64 32
    let x3 := x.extractLsb' 96 32
    let t :=
      if opcode == 0#3 then shaChoose32 x1 x2 x3
      else if opcode == 1#3 then shaParity32 x1 x2 x3
      else shaMajority32 x1 x2 x3
    let y' := y + x0.rotateLeft 5 + t + vm.extractLsb' (e * 32) 32
    let x1' := x1.rotateLeft 30
    (x2 ++ x1' ++ x0 ++ y', x3)) (vd, vn.truncate 32)).1

/-- Pure 128-bit schedule update 1 helper for `SHA256SU1 Vd.4S, Vn.4S, Vm.4S`. -/
@[expose] def evalCryptoSha256Su1Val (vd vn vm : BitVec 128) : BitVec 128 :=
  let t0 : BitVec 128 := (vm.extractLsb' 0 32) ++ (vn.extractLsb' 32 96)
  let sigma1 (elt : BitVec 32) : BitVec 32 :=
    elt.rotateRight 17 ^^^ elt.rotateRight 19 ^^^ (elt >>> 10)
  let r0 := sigma1 (vm.extractLsb' 64 32) + vd.extractLsb' 0 32 + t0.extractLsb' 0 32
  let r1 := sigma1 (vm.extractLsb' 96 32) + vd.extractLsb' 32 32 + t0.extractLsb' 32 32
  let r2 := sigma1 r0 + vd.extractLsb' 64 32 + t0.extractLsb' 64 32
  let r3 := sigma1 r1 + vd.extractLsb' 96 32 + t0.extractLsb' 96 32
  r3 ++ r2 ++ r1 ++ r0

/-! ## Pure Instruction Evaluators over `(pc, MachineRegs)` -/

/-- Pure evaluator for `.simdPermute` (`UZP1`, `TRN1`, `ZIP1`, `UZP2`, `TRN2`, `ZIP2` across
    `8B`/`16B`/`4H`/`8H`/`2S`/`4S`/`2D`). -/
@[expose] def evalSimdPermutePure? (pc : BitVec 64) (q : Bool) (size : BitVec 2) (rm : VReg)
    (opcode : BitVec 3) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if (opcode == 0b000#3 || opcode == 0b100#3) || (size == 0b11#2 && !q) then
    none
  else
    some (pc + 4#64,
      rb.writeVReg128 rd (evalSimdPermuteVal q size opcode (rb.readVReg128 rn) (rb.readVReg128 rm)))

/-- Pure evaluator for `.simdThreeDiff` (`SADDL`/`UADDL`, `SADDW`/`UADDW`, `SSUBL`/`USUBL`,
    `SSUBW`/`USUBW`, `ADDHN`/`RADDHN`, `SABAL`/`UABAL`, `SUBHN`/`RSUBHN`, `SABDL`/`UABDL`,
    `SMLAL`/`UMLAL`, `SMLSL`/`UMLSL`, `SMULL`/`UMULL`, and `*2` variants). Only reads `rd` on
    accumulating or high-half narrowing opcodes. -/
@[expose] def evalSimdThreeDiffPure? (pc : BitVec 64) (q u : Bool) (size : BitVec 2) (rm : VReg)
    (opcode : BitVec 4) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if size == 3#2 ||
      opcode == 9#4 || opcode == 11#4 || opcode == 13#4 || opcode == 14#4 || opcode == 15#4 then
    none
  else
    let vd :=
      if (q && (opcode == 4#4 || opcode == 6#4)) ||
          opcode == 5#4 || opcode == 8#4 || opcode == 10#4 then
        rb.readVReg128 rd
      else
        0#128
    some (pc + 4#64,
      rb.writeVReg128 rd (evalSimdThreeDiff q u size opcode vd (rb.readVReg128 rn) (rb.readVReg128 rm)))

/-- Pure evaluator for `.simdTbl` (`TBL` and `TBX`), reading only the active `1..4` sequential
    source registers `(rn + k) mod 32` at concrete register indices and reading `rd` only for `TBX`. -/
@[expose] def evalSimdTblPure? (pc : BitVec 64) (q : Bool) (rm : VReg) (len : BitVec 2)
    (isTbx : Bool) (rn rd : VReg) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let t0 := rb.readVReg128 rn
  let t1 := if len == 0#2 then 0#128 else rb.readVReg128 (rn + 1#5)
  let t2 := if len == 2#2 || len == 3#2 then rb.readVReg128 (rn + 2#5) else 0#128
  let t3 := if len == 3#2 then rb.readVReg128 (rn + 3#5) else 0#128
  let vd := if isTbx then rb.readVReg128 rd else 0#128
  some (pc + 4#64,
    rb.writeVReg128 rd (evalSimdTblVal q len isTbx t0 t1 t2 t3 (rb.readVReg128 rm) vd))

/-- Pure evaluator for `.simdPmull` (`PMULL` and `PMULL2`). -/
@[expose] def evalSimdPmullPure? (pc : BitVec 64) (q is64 : Bool) (rm rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  some (pc + 4#64, rb.writeVReg128 rd (evalPmull q is64 (rb.readVReg128 rn) (rb.readVReg128 rm)))

/-- Pure evaluator for `.fpCompare` (`FCMP` and `FCMPE`, register and `#0.0` forms for `S`/`D`). -/
@[expose] def evalFpComparePure? (pc : BitVec 64) (ftype : BitVec 2) (rm : VReg) (op : BitVec 2)
    (rn : VReg) (opcode2 : BitVec 5) (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if op == 0b00#2 &&
      (opcode2 == 0b00000#5 || opcode2 == 0b01000#5 ||
       opcode2 == 0b10000#5 || opcode2 == 0b11000#5) then
    let withZero := opcode2.getLsbD 3
    let signalNaN := opcode2.getLsbD 4
    if ftype == 0b00#2 then
      let lhs := rb.readVReg32 rn
      let rhs := if withZero then 0#32 else rb.readVReg32 rm
      some (pc + 4#64,
        (rb.setPState (evalFpCmp32 signalNaN lhs rhs)).orFpsr (evalFpCmpFlags32 signalNaN lhs rhs))
    else if ftype == 0b01#2 then
      let lhs := rb.readVReg64 rn
      let rhs := if withZero then 0#64 else rb.readVReg64 rm
      some (pc + 4#64,
        (rb.setPState (evalFpCmp64 signalNaN lhs rhs)).orFpsr (evalFpCmpFlags64 signalNaN lhs rhs))
    else
      none
  else
    none

/-- Pure evaluator for `.aes` (`AESE`, `AESD`, `AESMC`, `AESIMC`). Only reads `rd` on `AESE`/`AESD`. -/
@[expose] def evalAesPure? (pc : BitVec 64) (op : AesOp) (rd rn : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vd :=
    match op with
    | .AESE | .AESD => rb.readVReg128 rd
    | .AESMC | .AESIMC => 0#128
  some (pc + 4#64, rb.writeVReg128 rd (evalAesOp op vd (rb.readVReg128 rn)))

/-- Pure evaluator for `.cryptoSha2Reg` (`SHA1H`, `SHA1SU1`, `SHA256SU0`). -/
@[expose] def evalCryptoSha2RegPure? (pc : BitVec 64) (opcode : BitVec 5) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if opcode == 0#5 then
    let vn := rb.readVReg128 rn
    some (pc + 4#64, rb.writeVReg128 rd (((vn.truncate 32).rotateLeft 30).zeroExtend 128))
  else if opcode == 1#5 then
    let vd := rb.readVReg128 rd
    let vn := rb.readVReg128 rn
    let t : BitVec 128 := vd ^^^ (vn >>> 32)
    let t0 := (t.extractLsb' 0 32).rotateLeft 1
    let t1 := (t.extractLsb' 32 32).rotateLeft 1
    let t2 := (t.extractLsb' 64 32).rotateLeft 1
    let t3 := (t.extractLsb' 96 32).rotateLeft 1 ^^^ (t0.rotateLeft 1)
    some (pc + 4#64, rb.writeVReg128 rd (t3 ++ t2 ++ t1 ++ t0))
  else if opcode == 2#5 then
    some (pc + 4#64,
      rb.writeVReg128 rd (evalCryptoSha256Su0Val (rb.readVReg128 rd) (rb.readVReg128 rn)))
  else
    none

/-- Pure evaluator for `.cryptoSha3Reg` (`SHA1C`, `SHA1P`, `SHA1M`, `SHA1SU0`, `SHA256H`,
    `SHA256H2`, `SHA256SU1`). -/
@[expose] def evalCryptoSha3RegPure? (pc : BitVec 64) (opcode : BitVec 3) (rm rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vd := rb.readVReg128 rd
  let vn := rb.readVReg128 rn
  let vm := rb.readVReg128 rm
  if opcode == 0#3 || opcode == 1#3 || opcode == 2#3 then
    some (pc + 4#64, rb.writeVReg128 rd (evalCryptoSha1HashVal opcode vd vn vm))
  else if opcode == 3#3 then
    some (pc + 4#64, rb.writeVReg128 rd (((vn.extractLsb' 0 64) ++ (vd.extractLsb' 64 64)) ^^^ vd ^^^ vm))
  else if opcode == 4#3 then
    some (pc + 4#64, rb.writeVReg128 rd (sha256Hash vd vn vm true))
  else if opcode == 5#3 then
    some (pc + 4#64, rb.writeVReg128 rd (sha256Hash vn vd vm false))
  else if opcode == 6#3 then
    some (pc + 4#64, rb.writeVReg128 rd (evalCryptoSha256Su1Val vd vn vm))
  else
    none

/-- Pure evaluator for `.cryptoSha512Reg2` (`SHA512SU0`). -/
@[expose] def evalCryptoSha512Reg2Pure? (pc : BitVec 64) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  some (pc + 4#64, rb.writeVReg128 rd (evalCryptoSha512Reg2 (rb.readVReg128 rd) (rb.readVReg128 rn)))

/-- Pure evaluator for `.cryptoSha512Reg3` (`SHA512H`, `SHA512H2`, `SHA512SU1`, `RAX1`).
    Only reads `rd` on `SHA512*` (`opcode != 3#2`), omitting `rd` on `RAX1`. -/
@[expose] def evalCryptoSha512Reg3Pure? (pc : BitVec 64) (opcode : BitVec 2) (rm rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vn := rb.readVReg128 rn
  let vm := rb.readVReg128 rm
  if opcode == 3#2 then
    let x0 := vn.extractLsb' 0 64
    let x1 := vn.extractLsb' 64 64
    let y0 := vm.extractLsb' 0 64
    let y1 := vm.extractLsb' 64 64
    some (pc + 4#64, rb.writeVReg128 rd ((x1 ^^^ y1.rotateLeft 1) ++ (x0 ^^^ y0.rotateLeft 1)))
  else
    some (pc + 4#64, rb.writeVReg128 rd (evalCryptoSha512Reg3 opcode (rb.readVReg128 rd) vn vm))

/-- Pure evaluator for `.cryptoSha3FourReg` (`EOR3` and `BCAX`). -/
@[expose] def evalCryptoSha3FourRegPure? (pc : BitVec 64) (isBcax : Bool) (rm ra rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vn := rb.readVReg128 rn
  let vm := rb.readVReg128 rm
  let va := rb.readVReg128 ra
  let res := if isBcax then vn ^^^ (vm &&& ~~~va) else vn ^^^ vm ^^^ va
  some (pc + 4#64, rb.writeVReg128 rd res)

/-- Pure evaluator for `.cryptoXar` (`XAR`). -/
@[expose] def evalCryptoXarPure? (pc : BitVec 64) (rm : VReg) (imm6 : BitVec 6) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let sh := imm6.toNat
  let tmp := rb.readVReg128 rn ^^^ rb.readVReg128 rm
  let res := ((tmp.extractLsb' 64 64).rotateRight sh) ++ ((tmp.extractLsb' 0 64).rotateRight sh)
  some (pc + 4#64, rb.writeVReg128 rd res)

/-- Pure evaluator for `.simdFabdScalar` (`FABD <Sd>, <Sn>, <Sm>` / `<Dd>, <Dn>, <Dm>`). -/
@[expose] def evalSimdFabdScalarPure? (pc : BitVec 64) (is64 : Bool) (rm rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if is64 then
    let vn := rb.readVReg64 rn
    let vm := rb.readVReg64 rm
    some (pc + 4#64, (rb.writeVReg64 rd (fpAbs64 (fpSub64 vn vm))).orFpsr (fpSub64Flags vn vm))
  else
    let vn := rb.readVReg32 rn
    let vm := rb.readVReg32 rm
    some (pc + 4#64, (rb.writeVReg32 rd (fpAbs32 (fpSub32 vn vm))).orFpsr (fpSub32Flags vn vm))

/-- Pure evaluator for `.simdIntToFpScalar` (`SCVTF` / `UCVTF <Sd>, <Sn>` and `<Dd>, <Dn>`). -/
@[expose] def evalSimdIntToFpScalarPure? (pc : BitVec 64) (unsigned is64 : Bool) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if is64 then
    let x := rb.readVReg64 rn
    some (pc + 4#64,
      (rb.writeVReg64 rd (evalIntToFp64_64 unsigned x)).orFpsr (evalIntToFpFlags64_64 unsigned x))
  else
    let x := rb.readVReg32 rn
    some (pc + 4#64,
      (rb.writeVReg32 rd (evalIntToFp32_32 unsigned x)).orFpsr (evalIntToFpFlags32_32 unsigned x))

/-- Pure evaluator for `.simdFpToIntScalar` (`FCVTZS` / `FCVTZU <Sd>, <Sn>` and `<Dd>, <Dn>`). -/
@[expose] def evalSimdFpToIntScalarPure? (pc : BitVec 64) (unsigned is64 : Bool) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if is64 then
    let x := rb.readVReg64 rn
    some (pc + 4#64,
      (rb.writeVReg64 rd (evalFpToInt64_64 unsigned 0b11#2 x)).orFpsr
        (evalFpToIntFlags64_64 unsigned 0b11#2 x))
  else
    let x := rb.readVReg32 rn
    some (pc + 4#64,
      (rb.writeVReg32 rd (evalFpToInt32_32 unsigned 0b11#2 x)).orFpsr
        (evalFpToIntFlags32_32 unsigned 0b11#2 x))

/-- Pure evaluator for `.simdFmulElem2s` (`FMUL <Vd>.2S, <Vn>.2S, <Vm>.S[<idx>]`). -/
@[expose] def evalSimdFmulElem2sPure? (pc : BitVec 64) (idx : BitVec 2) (rm rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  let vn := rb.readVReg64 rn
  let vm := rb.readVReg128 rm
  let e0 := vn.truncate 32
  let e1 := vn.extractLsb' 32 32
  let em := vm.extractLsb' (idx.toNat * 32) 32
  let res : BitVec 64 := fpMul32 e1 em ++ fpMul32 e0 em
  let flags := fpMul32Flags e0 em ||| fpMul32Flags e1 em
  some (pc + 4#64, (rb.writeVReg64 rd res).orFpsr flags)

/-- Pure evaluator for `.simdFaddpScalar` (`FADDP <Sd>, <Vn>.2S` / `<Dd>, <Vn>.2D`). -/
@[expose] def evalSimdFaddpScalarPure? (pc : BitVec 64) (is64 : Bool) (rn rd : VReg)
    (rb : MachineRegs) : Option (BitVec 64 × MachineRegs) :=
  if is64 then
    let vn := rb.readVReg128 rn
    let e0 := vn.truncate 64
    let e1 := vn.extractLsb' 64 64
    some (pc + 4#64, (rb.writeVReg64 rd (fpAdd64 e0 e1)).orFpsr (fpAdd64Flags e0 e1))
  else
    let vn := rb.readVReg64 rn
    let e0 := vn.truncate 32
    let e1 := vn.extractLsb' 32 32
    some (pc + 4#64, (rb.writeVReg32 rd (fpAdd32 e0 e1)).orFpsr (fpAdd32Flags e0 e1))

/-! ## Soundness & Non-Exception Completeness Theorems -/

private theorem forIn_halfLanes_eq_foldl (q : Bool) (size : BitVec 2)
    (step : BitVec 128 → Nat → BitVec 128) :
    (do
      let acc ← forIn [0 : ((if q then 128 else 64) / (8 <<< size.toNat)) / 2] (0#128)
        (fun i acc => pure (ForInStep.yield (step acc i)))
      pure acc : Id (BitVec 128)) =
    (List.range (((if q then 128 else 64) / (8 <<< size.toNat)) / 2)).foldl step 0#128 := by
  cases q <;> cases size using fin4_elim <;>
    simp only [Bool.false_eq_true, ↓reduceIte, Std.Legacy.Range.forIn_eq_forIn_range'] <;> rfl

/-- Soundness of `evalSimdPermutePure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdPermutePure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 3} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdPermutePure? pc q size rm opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdPermute q size rm opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdPermutePure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  by_cases hsz : (size == 0b11#2 && !q) = true
  · cases opcode using fin8_elim <;>
      (simp only [hsz, Bool.or_true, ↓reduceIte] at h; cases h)
  · simp only [Bool.not_eq_true] at hsz
    cases opcode using fin8_elim <;> simp only [hsz] at h ⊢ <;> cases h
    all_goals
      apply eq_setPC_of_advancePC hpc rd
      exact congrArg (fun v => (s.writeVReg128 rd v).advancePC)
        (forIn_halfLanes_eq_foldl q size _)

/-- Completeness of `evalSimdPermutePure?`: `none` occurs only on `.Exception` encodings. -/
theorem evalSimdPermutePure?_complete {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 3} {rn rd : VReg}
    (h : evalSimdPermutePure? pc q size rm opcode rn rd (MachineRegs.ofState s) = none) :
    ∃ msg, prog.evalInst (.simdPermute q size rm opcode rn rd) s =
      { s with status := .Exception msg } := by
  dsimp only [evalSimdPermutePure?] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  by_cases hsz : (size == 0b11#2 && !q) = true
  · simp only [hsz, Bool.not_true, Bool.and_false, Bool.false_eq_true, ↓reduceIte]
    exact ⟨_, rfl⟩
  · simp only [Bool.not_eq_true] at hsz
    cases opcode using fin8_elim
    · exact ⟨_, rfl⟩
    · simp only [hsz] at h; cases h
    · simp only [hsz] at h; cases h
    · simp only [hsz] at h; cases h
    · exact ⟨_, rfl⟩
    · simp only [hsz] at h; cases h
    · simp only [hsz] at h; cases h
    · simp only [hsz] at h; cases h

private theorem evalSimdThreeDiff_vd_irrel (q u : Bool) (size : BitVec 2) (opcode : BitVec 4)
    (vd vn vm : BitVec 128)
    (h : ((q && (opcode == 4#4 || opcode == 6#4)) ||
      opcode == 5#4 || opcode == 8#4 || opcode == 10#4) = false) :
    evalSimdThreeDiff q u size opcode 0#128 vn vm =
      evalSimdThreeDiff q u size opcode vd vn vm := by
  cases q <;> cases opcode using fin16_elim <;> cases h <;> rfl

/-- Soundness of `evalSimdThreeDiffPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdThreeDiffPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q u : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 4} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdThreeDiffPure? pc q u size rm opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdThreeDiff q u size rm opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  have hguard :
      (size == 3#2 || opcode == 9#4 || opcode == 11#4 ||
        opcode == 13#4 || opcode == 14#4 || opcode == 15#4) =
      !validSimdThreeDiff size opcode := by
    cases size using fin4_elim <;> cases opcode using fin16_elim <;> rfl
  dsimp only [evalSimdThreeDiffPure?] at h
  rw [hguard] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · cases h
  · rename_i hvalid
    simp only [hvalid]
    injection h with hp; injection hp with h1 h2; subst h1 h2
    by_cases hvd :
        ((q && (opcode == 4#4 || opcode == 6#4)) ||
          opcode == 5#4 || opcode == 8#4 || opcode == 10#4) = true
    · simp only [hvd, ↓reduceIte]
      exact simdWrite128_advancePC_sound hpc rd _
    · simp only [Bool.not_eq_true] at hvd
      simp only [hvd, Bool.false_eq_true, ↓reduceIte]
      rw [← evalSimdThreeDiff_vd_irrel q u size opcode (s.readVReg128 rd)
        (s.readVReg128 rn) (s.readVReg128 rm) hvd]
      exact simdWrite128_advancePC_sound hpc rd _

/-- Completeness of `evalSimdThreeDiffPure?`: `none` occurs only on `.Exception` encodings. -/
theorem evalSimdThreeDiffPure?_complete {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q u : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 4} {rn rd : VReg}
    (h : evalSimdThreeDiffPure? pc q u size rm opcode rn rd (MachineRegs.ofState s) = none) :
    ∃ msg, prog.evalInst (.simdThreeDiff q u size rm opcode rn rd) s =
      { s with status := .Exception msg } := by
  have hguard :
      (size == 3#2 || opcode == 9#4 || opcode == 11#4 ||
        opcode == 13#4 || opcode == 14#4 || opcode == 15#4) =
      !validSimdThreeDiff size opcode := by
    cases size using fin4_elim <;> cases opcode using fin16_elim <;> rfl
  dsimp only [evalSimdThreeDiffPure?] at h
  rw [hguard] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hinv
    simp only [hinv]
    exact ⟨_, rfl⟩
  · cases h

private theorem simdTblByte_eq {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (len : BitVec 2) (isTbx : Bool) (rn rd : VReg)
    (i idx : Nat) :
    (if idx < 16 * (len.toNat + 1) then
      let tblReg (k : Nat) : BitVec 128 :=
        match k with
        | 0 => s.readVReg128 rn
        | 1 => if len == 0#2 then 0#128 else s.readVReg128 (rn + 1#5)
        | 2 => if len == 2#2 || len == 3#2 then s.readVReg128 (rn + 2#5) else 0#128
        | _ => if len == 3#2 then s.readVReg128 (rn + 3#5) else 0#128
      ((tblReg (idx / 16)) >>> ((idx % 16) * 8)) &&& 0xff#128
    else if isTbx then
      ((if isTbx then s.readVReg128 rd else 0#128) >>> (i * 8)) &&& 0xff#128
    else 0#128) =
    (if idx < 16 * (len.toNat + 1) then
      ((s.readVReg128 (rn + BitVec.ofNat 5 (idx / 16))) >>> ((idx % 16) * 8)) &&& 0xff#128
    else if isTbx then
      (s.readVReg128 rd >>> (i * 8)) &&& 0xff#128
    else 0#128) := by
  split
  · rename_i hlt
    have hrn0 : rn + BitVec.ofNat 5 0 = rn := BitVec.add_zero rn
    cases len using fin4_elim
    · have hk : idx / 16 = 0 := by change idx < 16 * 1 at hlt; omega
      rw [hk, hrn0]; rfl
    · have hk : idx / 16 < 2 := by change idx < 16 * 2 at hlt; omega
      match hq : idx / 16 with
      | 0 => rw [hrn0]; rfl
      | 1 => rfl
      | _ + 2 => omega
    · have hk : idx / 16 < 3 := by change idx < 16 * 3 at hlt; omega
      match hq : idx / 16 with
      | 0 => rw [hrn0]; rfl
      | 1 => rfl
      | 2 => rfl
      | _ + 3 => omega
    · have hk : idx / 16 < 4 := by change idx < 16 * 4 at hlt; omega
      match hq : idx / 16 with
      | 0 => rw [hrn0]; rfl
      | 1 => rfl
      | 2 => rfl
      | 3 => rfl
      | _ + 4 => omega
  · cases isTbx <;> rfl

private theorem idRun_for_eq_foldl_8_16 (q : Bool) (step : BitVec 128 → Nat → BitVec 128) :
    (Id.run do
      let mut acc : BitVec 128 := 0#128
      for i in [0 : if q then 16 else 8] do
        acc := step acc i
      return acc) =
    (List.range (if q then 16 else 8)).foldl step 0#128 := by
  cases q <;> simp only [↓reduceIte, Std.Legacy.Range.forIn_eq_forIn_range'] <;> rfl

/-- Soundness of `evalSimdTblPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdTblPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q : Bool} {rm : VReg} {len : BitVec 2} {isTbx : Bool} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdTblPure? pc q rm len isTbx rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdTbl q rm len isTbx rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdTblPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  injection h with hp; injection hp with h1 h2; subst h1 h2
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  have hval :
      (Id.run do
        let mut acc : BitVec 128 := 0#128
        for i in [0 : if q then 16 else 8] do
          let idx := (((s.readVReg128 rm >>> (i * 8)) &&& 0xff#128)).toNat
          let b : BitVec 128 :=
            if idx < 16 * (len.toNat + 1) then
              ((s.readVReg128 (rn + BitVec.ofNat 5 (idx / 16))) >>> ((idx % 16) * 8)) &&& 0xff#128
            else if isTbx then (s.readVReg128 rd >>> (i * 8)) &&& 0xff#128 else 0#128
          acc := acc ||| (b <<< (i * 8))
        return acc) =
      evalSimdTblVal q len isTbx
        (s.readVReg128 rn)
        (if len == 0#2 then 0#128 else s.readVReg128 (rn + 1#5))
        (if len == 2#2 || len == 3#2 then s.readVReg128 (rn + 2#5) else 0#128)
        (if len == 3#2 then s.readVReg128 (rn + 3#5) else 0#128)
        (s.readVReg128 rm)
        (if isTbx then s.readVReg128 rd else 0#128) := by
    rw [idRun_for_eq_foldl_8_16 q]
    dsimp only [evalSimdTblVal]
    congr 1
    funext acc i
    rw [simdTblByte_eq s len isTbx rn rd i (((s.readVReg128 rm >>> (i * 8)) &&& 0xff#128)).toNat]
  rw [hval]
  exact simdWrite128_advancePC_sound hpc rd _

/-- Soundness of `evalSimdPmullPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdPmullPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {q is64 : Bool} {rm rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdPmullPure? pc q is64 rm rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdPmull q is64 rm rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdPmullPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  injection h with hp; injection hp with h1 h2; subst h1 h2
  exact simdWrite128_advancePC_sound hpc rd _

/-- Soundness of `evalFpComparePure?` with respect to `CpuProgram.evalInst`. -/
theorem evalFpComparePure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {rm : VReg} {op : BitVec 2} {rn : VReg} {opcode2 : BitVec 5}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalFpComparePure? pc ftype rm op rn opcode2 (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.fpCompare ftype rm op rn opcode2) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalFpComparePure?] at h
  simp only [MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hop
    simp only [hop, ↓reduceIte]
    split at h
    · rename_i hf0
      simp only [hf0, ↓reduceIte]
      injection h with hp; injection hp with h1 h2; subst h1 h2
      exact setPState_orFpsr_advancePC_sound hpc _ _
    · rename_i hf0
      simp only [hf0, Bool.false_eq_true, ↓reduceIte]
      split at h
      · rename_i hf1
        simp only [hf1, ↓reduceIte]
        injection h with hp; injection hp with h1 h2; subst h1 h2
        exact setPState_orFpsr_advancePC_sound hpc _ _
      · cases h
  · cases h

/-- Completeness of `evalFpComparePure?`: `none` occurs only on `.Exception` encodings. -/
theorem evalFpComparePure?_complete {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {ftype : BitVec 2} {rm : VReg} {op : BitVec 2} {rn : VReg} {opcode2 : BitVec 5}
    (h : evalFpComparePure? pc ftype rm op rn opcode2 (MachineRegs.ofState s) = none) :
    ∃ msg, prog.evalInst (.fpCompare ftype rm op rn opcode2) s =
      { s with status := .Exception msg } := by
  dsimp only [evalFpComparePure?] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  split at h
  · rename_i hop
    simp only [hop, ↓reduceIte]
    split at h
    · cases h
    · rename_i hf0
      simp only [hf0, Bool.false_eq_true, ↓reduceIte]
      split at h
      · cases h
      · rename_i hf1
        simp only [hf1, Bool.false_eq_true, ↓reduceIte]
        exact ⟨_, rfl⟩
  · rename_i hop
    simp only [hop, Bool.false_eq_true, ↓reduceIte]
    exact ⟨_, rfl⟩

/-- Soundness of `evalAesPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalAesPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {op : AesOp} {rd rn : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalAesPure? pc op rd rn (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.aes op rd rn) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalAesPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  injection h with hp; injection hp with h1 h2; subst h1 h2
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases op <;> exact simdWrite128_advancePC_sound hpc rd _

private theorem applySimdResult_error_exists {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (rd : BitVec 5)
    {r : Except String (BitVec 128)} {msg : String} (hr : r = .error msg) :
    ∃ m, applySimdResult s rd r = { s with status := .Exception m } := by
  subst hr; exact ⟨msg, rfl⟩

/-- Soundness of `evalCryptoSha2RegPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalCryptoSha2RegPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {opcode : BitVec 5} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalCryptoSha2RegPure? pc opcode rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.cryptoSha2Reg opcode rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalCryptoSha2RegPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases opcode using fin32_elim <;> cases h <;>
    exact eq_setPC_of_advancePC hpc rd rfl

/-- Completeness of `evalCryptoSha2RegPure?`: `none` occurs only on `.Exception` encodings. -/
theorem evalCryptoSha2RegPure?_complete {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {opcode : BitVec 5} {rn rd : VReg}
    (h : evalCryptoSha2RegPure? pc opcode rn rd (MachineRegs.ofState s) = none) :
    ∃ msg, prog.evalInst (.cryptoSha2Reg opcode rn rd) s =
      { s with status := .Exception msg } := by
  dsimp only [evalCryptoSha2RegPure?] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases opcode using fin32_elim <;> cases h <;>
    exact applySimdResult_error_exists s rd rfl

/-- Soundness of `evalCryptoSha3RegPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalCryptoSha3RegPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {opcode : BitVec 3} {rm rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalCryptoSha3RegPure? pc opcode rm rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.cryptoSha3Reg opcode rm rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalCryptoSha3RegPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases opcode using fin8_elim <;> cases h <;>
    exact eq_setPC_of_advancePC hpc rd rfl

/-- Completeness of `evalCryptoSha3RegPure?`: `none` occurs only on `.Exception` encodings. -/
theorem evalCryptoSha3RegPure?_complete {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {opcode : BitVec 3} {rm rn rd : VReg}
    (h : evalCryptoSha3RegPure? pc opcode rm rn rd (MachineRegs.ofState s) = none) :
    ∃ msg, prog.evalInst (.cryptoSha3Reg opcode rm rn rd) s =
      { s with status := .Exception msg } := by
  dsimp only [evalCryptoSha3RegPure?] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases opcode using fin8_elim <;> cases h <;>
    exact applySimdResult_error_exists s rd rfl

/-- Soundness of `evalCryptoSha512Reg2Pure?` with respect to `CpuProgram.evalInst`. -/
theorem evalCryptoSha512Reg2Pure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalCryptoSha512Reg2Pure? pc rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.cryptoSha512Reg2 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalCryptoSha512Reg2Pure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  injection h with hp; injection hp with h1 h2; subst h1 h2
  exact simdWrite128_advancePC_sound hpc rd _

/-- Soundness of `evalCryptoSha512Reg3Pure?` with respect to `CpuProgram.evalInst`. -/
theorem evalCryptoSha512Reg3Pure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {opcode : BitVec 2} {rm rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalCryptoSha512Reg3Pure? pc opcode rm rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.cryptoSha512Reg3 opcode rm rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalCryptoSha512Reg3Pure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases opcode using fin4_elim <;>
    (injection h with hp; injection hp with h1 h2; subst h1 h2
     exact simdWrite128_advancePC_sound hpc rd _)

/-- Soundness of `evalCryptoSha3FourRegPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalCryptoSha3FourRegPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {isBcax : Bool} {rm ra rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalCryptoSha3FourRegPure? pc isBcax rm ra rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.cryptoSha3FourReg isBcax rm ra rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalCryptoSha3FourRegPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  injection h with hp; injection hp with h1 h2; subst h1 h2
  exact simdWrite128_advancePC_sound hpc rd _

/-- Soundness of `evalCryptoXarPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalCryptoXarPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {rm : VReg} {imm6 : BitVec 6} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalCryptoXarPure? pc rm imm6 rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.cryptoXar rm imm6 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalCryptoXarPure?] at h
  simp only [MachineRegs.readVReg128_ofState] at h
  injection h with hp; injection hp with h1 h2; subst h1 h2
  exact simdWrite128_advancePC_sound hpc rd _

/-- Soundness of `evalSimdFabdScalarPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdFabdScalarPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {is64 : Bool} {rm rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdFabdScalarPure? pc is64 rm rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdFabdScalar is64 rm rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdFabdScalarPure?] at h
  simp only [MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases is64
  · simp only [Bool.false_eq_true, ↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
  · simp only [↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _

/-- Soundness of `evalSimdIntToFpScalarPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdIntToFpScalarPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {unsigned is64 : Bool} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdIntToFpScalarPure? pc unsigned is64 rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdIntToFpScalar unsigned is64 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdIntToFpScalarPure?] at h
  simp only [MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases is64
  · simp only [Bool.false_eq_true, ↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
  · simp only [↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _

/-- Soundness of `evalSimdFpToIntScalarPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdFpToIntScalarPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {unsigned is64 : Bool} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdFpToIntScalarPure? pc unsigned is64 rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdFpToIntScalar unsigned is64 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdFpToIntScalarPure?] at h
  simp only [MachineRegs.readVReg32_ofState, MachineRegs.readVReg64_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases is64
  · simp only [Bool.false_eq_true, ↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
  · simp only [↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _

/-- Soundness of `evalSimdFmulElem2sPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdFmulElem2sPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {idx : BitVec 2} {rm rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdFmulElem2sPure? pc idx rm rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdFmulElem2s idx rm rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdFmulElem2sPure?] at h
  simp only [MachineRegs.readVReg64_ofState, MachineRegs.readVReg128_ofState] at h
  injection h with hp; injection hp with h1 h2; subst h1 h2
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _

/-- Soundness of `evalSimdFaddpScalarPure?` with respect to `CpuProgram.evalInst`. -/
theorem evalSimdFaddpScalarPure?_sound {OsExt VmExt : Type} [VmMeta VmExt] {prog : CpuProgram OsExt VmExt} {pc : BitVec 64} {s : CpuState OsExt VmExt}
    {is64 : Bool} {rn rd : VReg}
    {nextPc : BitVec 64} {rb' : MachineRegs}
    (hpc : s.pc = pc)
    (h : evalSimdFaddpScalarPure? pc is64 rn rd (MachineRegs.ofState s) = some (nextPc, rb')) :
    prog.evalInst (.simdFaddpScalar is64 rn rd) s = (rb'.applyToState s).setPC nextPc := by
  dsimp only [evalSimdFaddpScalarPure?] at h
  simp only [MachineRegs.readVReg64_ofState, MachineRegs.readVReg128_ofState] at h
  dsimp (config := { proj := false }) only [CpuProgram.evalInst, execInstWithSvc]
  cases is64
  · simp only [Bool.false_eq_true, ↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg32_orFpsr_advancePC_sound hpc rd _ _
  · simp only [↓reduceIte] at h ⊢
    injection h with hp; injection hp with h1 h2; subst h1 h2
    exact writeVReg64_orFpsr_advancePC_sound hpc rd _ _

end Carbon
