/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Eval

/-!
# Pure AdvSIMD / NEON Evaluators & Classification Predicates (`VDec.IR.SimdPure`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Pure bitvector evaluators, encoding-validity predicates, and read-modify-write
  (`RMW`) predicates for every modeled AArch64 AdvSIMD / NEON ALU and memory-layout `PureOp`,
  calling `Arm64.Trusted.ISA.Eval` directly so `VDec.IR.Syntax` stays self-contained and
  `VDec.Lift.FnSimdSound` / `FnSimdMemSound` discharge soundness directly against
  `ProofLib.BV.EvalPure` / `ProofLib.BV.MemEval`.
-/

public section

set_option autoImplicit false

namespace VDec.IR

open Arm64

/-! ## 1. Encoding Validity & Read-Modify-Write Predicates -/

/-- Whether a `simdThreeSame` encoding is modeled by `Arm64.Program.evalInst`. -/
@[expose] def validSimdThreeSame (q u : Bool) (size : BitVec 2) (opc : BitVec 5) : Bool :=
  if opc == 0b00011#5 then true
  else if size == 0b11#2 && !q then false
  else if opc == 0b10000#5 || opc == 0b10001#5 || opc == 0b00111#5 ||
      opc == 0b00110#5 || opc == 0b01000#5 then true
  else if !u && opc == 0b10111#5 then true
  else if opc == 0b10010#5 && size != 0b11#2 then true
  else if opc == 0b10011#5 && !u && size != 0b11#2 then true
  else if opc == 0b10011#5 && u && size == 0b00#2 then true
  else if (opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5) && size != 0b11#2 then true
  else if opc == 0b00001#5 || opc == 0b00101#5 then true
  else if opc == 0b01001#5 || opc == 0b01010#5 || opc == 0b01011#5 then true
  else if (opc == 0b01100#5 || opc == 0b01101#5 || opc == 0b01110#5 || opc == 0b01111#5) &&
      size != 0b11#2 then true
  else if (opc == 0b10100#5 || opc == 0b10101#5) && size != 0b11#2 then true
  else if opc == 0b10110#5 && (size == 0b01#2 || size == 0b10#2) then true
  else false

/-- Whether a `simdThreeSame` encoding reads destination register `Vd` (`BSL`/`BIT`/`BIF`,
    `SABA`/`UABA`, `MLA`/`MLS`). -/
@[expose] def simdThreeSameIsRmw (u : Bool) (size : BitVec 2) (opc : BitVec 5) : Bool :=
  (opc == 0b00011#5 && u && size != 0b00#2) ||
  (opc == 0b01111#5 && size != 0b11#2) ||
  (opc == 0b10010#5 && size != 0b11#2)

/-- Whether a `simdTwoRegMisc` encoding is modeled by `Arm64.Program.evalInst`. -/
@[expose] def validSimdTwoRegMisc (q u : Bool) (size : BitVec 2) (opc : BitVec 5) : Bool :=
  if !u && opc == 0b00000#5 && size != 0b11#2 then true
  else if u && opc == 0b00000#5 && size.toNat < 2 then true
  else if !u && opc == 0b00001#5 && size == 0b00#2 then true
  else if (opc == 0b00010#5 || opc == 0b00110#5) && size != 0b11#2 then true
  else if opc == 0b00011#5 && !(size == 0b11#2 && !q) then true
  else if opc == 0b00100#5 && size != 0b11#2 then true
  else if opc == 0b00101#5 && size == 0b00#2 then true
  else if u && opc == 0b00101#5 && size == 0b01#2 then true
  else if (opc == 0b00111#5 || opc == 0b01000#5 || opc == 0b01001#5 || opc == 0b01011#5) &&
      !(size == 0b11#2 && !q) then true
  else if !u && opc == 0b01010#5 && !(size == 0b11#2 && !q) then true
  else if opc == 0b01111#5 && size.getLsbD 1 && !(size == 0b11#2 && !q) then true
  else if (opc == 0b10010#5 || opc == 0b10100#5) && size != 0b11#2 then true
  else if u && opc == 0b10011#5 && size != 0b11#2 then true
  else if opc == 0b11100#5 && size == 0b10#2 then true
  else false

/-- Whether a `simdTwoRegMisc` encoding reads destination register `Vd`
    (`SADALP`/`UADALP`, `SUQADD`/`USQADD`, narrowing `*2`). -/
@[expose] def simdTwoRegMiscIsRmw (q : Bool) (size : BitVec 2) (opc : BitVec 5) : Bool :=
  (opc == 0b00110#5 && size != 0b11#2) ||
  (opc == 0b00011#5 && !(size == 0b11#2 && !q)) ||
  (q && (opc == 0b10010#5 || opc == 0b10100#5) && size != 0b11#2)

/-- Whether a `simdImmShift` encoding with `immh != 0` is modeled by `Arm64.Program.evalInst`. -/
@[expose] def validSimdImmShift (q op : Bool) (immh : BitVec 4) (opc : BitVec 5) : Bool :=
  if immh == 0#4 then false
  else if !op && opc == 0b01010#5 && !(immh.getLsbD 3 && !q) then true
  else if opc == 0b10100#5 && !immh.getLsbD 3 then true
  else if op && (opc == 0b01000#5 || opc == 0b01010#5) && !(immh.getLsbD 3 && !q) then true
  else if (opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5 || opc == 0b00110#5) &&
      !(immh.getLsbD 3 && !q) then true
  else if op && opc == 0b01100#5 && !(immh.getLsbD 3 && !q) then true
  else if opc == 0b01110#5 && !(immh.getLsbD 3 && !q) then true
  else if (opc == 0b10000#5 || opc == 0b10001#5 || opc == 0b10010#5 || opc == 0b10011#5) &&
      !immh.getLsbD 3 then true
  else false

/-- Whether a `simdImmShift` encoding (`immh != 0`) reads destination register `Vd`
    (`SSRA`/`USRA`, `SRSRA`/`URSRA`, `SRI`/`SLI`, narrowing `*2`). -/
@[expose] def simdImmShiftIsRmw (q op : Bool) (opc : BitVec 5) : Bool :=
  (opc == 0b00010#5 || opc == 0b00110#5) ||
  (op && (opc == 0b01000#5 || opc == 0b01010#5)) ||
  (q && (opc == 0b10000#5 || opc == 0b10001#5 || opc == 0b10010#5 || opc == 0b10011#5))

/-- Whether an `immh == 0` modified-immediate encoding is an `ORR`/`BIC` immediate RMW. -/
@[expose] def validSimdModImmRmw (opc : BitVec 5) : Bool :=
  let cmode := opc.extractLsb' 1 4
  !opc.getLsbD 0 && ((cmode &&& 0b1001#4) == 0b0001#4 || (cmode &&& 0b1101#4) == 0b1001#4)

/-- Whether a `simdAcrossLanes` encoding is modeled by `Arm64.Program.evalInst`. -/
@[expose] def validSimdAcrossLanes (q u : Bool) (size : BitVec 2) (opc : BitVec 5) : Bool :=
  !(size == 0b10#2 && !q) && size != 0b11#2 &&
  (opc == 0b00011#5 || (!u && opc == 0b11011#5) || opc == 0b01010#5 || opc == 0b11010#5)

/-- Whether a `simdPermute` encoding is modeled by `Arm64.Program.evalInst`. -/
@[expose] def validSimdPermute (q : Bool) (size : BitVec 2) (opc : BitVec 3) : Bool :=
  !(opc == 0b000#3 || opc == 0b100#3) && !(size == 0b11#2 && !q)

/-- Whether a `simdExt` encoding is architecturally defined. -/
@[expose] def validSimdExt (q : Bool) (imm4 : BitVec 4) : Bool :=
  !(!q && imm4.getLsbD 3)

/-- Whether a `simdThreeDiff` encoding is modeled by `Arm64.Program.evalInst`. -/
@[expose] def validSimdThreeDiffOp (size : BitVec 2) (opc : BitVec 4) : Bool :=
  size != 3#2 &&
  opc != 9#4 && opc != 11#4 && opc != 13#4 && opc != 14#4 && opc != 15#4

/-- Whether a `simdThreeDiff` encoding reads destination register `Vd`
    (`SABAL`/`UABAL`, `SMLAL`/`UMLAL`, `SMLSL`/`UMLSL`, narrowing `*2`). -/
@[expose] def simdThreeDiffIsRmw (q : Bool) (opc : BitVec 4) : Bool :=
  (q && (opc == 4#4 || opc == 6#4)) ||
  opc == 5#4 || opc == 8#4 || opc == 10#4

/-- Whether a `simdDupScalar` encoding is architecturally defined. -/
@[expose] def validSimdDupScalar (imm5 : BitVec 5) : Bool :=
  imm5.extractLsb' 0 4 != 0#4

/-- Element width of a single-structure `LD1`/`ST1` instruction. -/
@[expose] def simdLdSt1SingleMemWidth (opcode : BitVec 3) (size : BitVec 2) : MemWidth :=
  let opcHi := opcode.extractLsb' 1 2
  if opcHi == 0#2 then .B8
  else if opcHi == 1#2 then .H16
  else if size.extractLsb' 0 1 == 0#1 then .W32
  else .X64

/-! ## 2. Pure AdvSIMD ALU Evaluators -/

/-- Pure 128-bit evaluator for `PureOp.simdThreeSame`. -/
@[expose] def evalSimdThreeSameVal (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
    (vn vm vd : BitVec 128) : BitVec 128 :=
  let esize := 8 <<< size.toNat
  let laneMask : BitVec 128 := (1#128 <<< esize) - 1#128
  let truncQ (v : BitVec 128) : BitVec 128 := if q then v else (v.truncate 64).zeroExtend 128
  if opc == 0b00011#5 then
    match u, size with
    | false, 0b00#2 => truncQ (vn &&& vm)
    | false, 0b01#2 => truncQ (vn &&& ~~~vm)
    | false, 0b10#2 => truncQ (vn ||| vm)
    | false, 0b11#2 => truncQ (vn ||| ~~~vm)
    | true,  0b00#2 => truncQ (vn ^^^ vm)
    | true,  0b01#2 => truncQ (((vn ^^^ vm) &&& vd) ^^^ vm)
    | true,  0b10#2 => truncQ (vd ^^^ ((vd ^^^ vn) &&& vm))
    | true,  0b11#2 => truncQ (vd ^^^ ((vd ^^^ vn) &&& ~~~vm))
  else if size == 0b11#2 && !q then
    match evalSimdThreeSameExt q u size opc vd vn vm with
    | .ok res => res
    | .error _ => 0#128
  else if opc == 0b10000#5 then
    zipSimdLanes q esize vn vm (fun a b => if u then a - b else a + b)
  else if opc == 0b10001#5 then
    zipSimdLanes q esize vn vm (fun a b =>
      let cond := if u then a == b else (a &&& b) != 0#128
      if cond then laneMask else 0#128)
  else if opc == 0b00111#5 then
    zipSimdLanes q esize vn vm (fun a b =>
      let cond :=
        if u then BitVec.ule b a
        else
          let signBit := 1#128 <<< (esize - 1)
          BitVec.ule (b ^^^ signBit) (a ^^^ signBit)
      if cond then laneMask else 0#128)
  else if opc == 0b00110#5 then
    zipSimdLanes q esize vn vm (fun a b =>
      let cond :=
        if u then BitVec.ult b a
        else
          let signBit := 1#128 <<< (esize - 1)
          BitVec.ult (b ^^^ signBit) (a ^^^ signBit)
      if cond then laneMask else 0#128)
  else if opc == 0b01000#5 then
    zipSimdLanes q esize vn vm (fun a b =>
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
  else if !u && opc == 0b10111#5 then
    let elems := (if q then 128 else 64) / esize
    let half := elems / 2
    let pairLane (i : Nat) : BitVec 128 :=
      let src := if i < half then vn else vm
      let j := if i < half then i else i - half
      (getSimdLane src esize (2 * j) + getSimdLane src esize (2 * j + 1)) &&& laneMask
    Id.run do
      let mut acc : BitVec 128 := 0#128
      for i in [0:elems] do
        acc := acc ||| (pairLane i <<< (i * esize))
      return acc
  else if opc == 0b10010#5 && size != 0b11#2 then
    let prodVec := zipSimdLanes q esize vn vm (fun a b => a * b)
    zipSimdLanes q esize vd prodVec (fun acc p => if u then acc - p else acc + p)
  else if opc == 0b10011#5 && !u && size != 0b11#2 then
    zipSimdLanes q esize vn vm (fun a b => a * b)
  else if opc == 0b10011#5 && u && size == 0b00#2 then
    zipSimdLanes q 8 vn vm (fun a b => polyMul 8 (a.truncate 64) (b.truncate 64))
  else
    match evalSimdThreeSameExt q u size opc vd vn vm with
    | .ok res => res
    | .error _ => 0#128

/-- Pure 128-bit evaluator for `PureOp.simdTwoRegMisc`. -/
@[expose] def evalSimdTwoRegMiscVal (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
    (vn vd : BitVec 128) : BitVec 128 :=
  let esize := 8 <<< size.toNat
  let laneMask : BitVec 128 := (1#128 <<< esize) - 1#128
  if !u && opc == 0b00000#5 && size != 0b11#2 then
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
    hi ++ lo
  else if u && opc == 0b00000#5 && size.toNat < 2 then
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
    w3 ++ w2 ++ w1 ++ w0
  else if !u && opc == 0b01000#5 && !(size == 0b11#2 && !q) then
    mapSimdLanes q esize vn (fun a => if !a.getLsbD (esize - 1) && a != 0#128 then laneMask else 0#128)
  else if u && opc == 0b01000#5 && !(size == 0b11#2 && !q) then
    mapSimdLanes q esize vn (fun a => if !a.getLsbD (esize - 1) then laneMask else 0#128)
  else if !u && opc == 0b01001#5 && !(size == 0b11#2 && !q) then
    mapSimdLanes q esize vn (fun a => if a == 0#128 then laneMask else 0#128)
  else if u && opc == 0b01001#5 && !(size == 0b11#2 && !q) then
    mapSimdLanes q esize vn (fun a => if a.getLsbD (esize - 1) || a == 0#128 then laneMask else 0#128)
  else if !u && opc == 0b01010#5 && !(size == 0b11#2 && !q) then
    mapSimdLanes q esize vn (fun a => if a.getLsbD (esize - 1) then laneMask else 0#128)
  else if u && opc == 0b00101#5 && size == 0b00#2 then
    let raw := ~~~vn
    if q then raw else (raw.truncate 64).zeroExtend 128
  else if !u && opc == 0b00101#5 && size == 0b00#2 then
    mapSimdLanes q 8 vn (fun a =>
      BitVec.ofNat 128 ((List.range 8).countP (fun i => a.getLsbD i)))
  else if !u && opc == 0b00001#5 && size == 0b00#2 then
    let lo := rev16_64 (vn.truncate 64)
    let hi := if q then rev16_64 (vn.extractLsb' 64 64) else 0#64
    hi ++ lo
  else if !u && opc == 0b10010#5 && size != 0b11#2 then
    narrowSimdLanes q esize vd vn (fun wide => wide)
  else if u && opc == 0b10011#5 && size != 0b11#2 then
    let half : BitVec 128 := if q then vn >>> 64 else (vn.truncate 64).zeroExtend 128
    let dstEsize := 2 * esize
    let numLanes := 64 / esize
    let dstMask : BitVec 128 := (1#128 <<< dstEsize) - 1#128
    (List.range numLanes).foldl (fun acc e =>
      let lane := getSimdLane half esize e
      let wide := (lane <<< esize) &&& dstMask
      acc ||| (wide <<< (e * dstEsize))) 0#128
  else
    match evalSimdTwoRegMiscExt q u size opc vd vn with
    | .ok res => res
    | .error _ => 0#128

/-- Pure 128-bit evaluator for `PureOp.simdImmShift` (`immh != 0`). -/
@[expose] def evalSimdImmShiftVal (q op : Bool) (immh : BitVec 4) (immb : BitVec 3)
    (opc : BitVec 5) (vn vd : BitVec 128) : BitVec 128 :=
  let immhb := (immh ++ immb).toNat
  let esize := if immhb >= 64 then 64 else if immhb >= 32 then 32 else if immhb >= 16 then 16 else 8
  let shiftLeftAmt := immhb - esize
  let shiftRightAmt := 2 * esize - immhb
  if !op && opc == 0b01010#5 && !(immh.getLsbD 3 && !q) then
    mapSimdLanes q esize vn (fun lane => lane <<< shiftLeftAmt)
  else if op && opc == 0b10100#5 && !immh.getLsbD 3 then
    let half : BitVec 64 := if q then vn.extractLsb' 64 64 else vn.truncate 64
    let dstEsize := 2 * esize
    let numLanes := 64 / esize
    let srcMask : BitVec 64 := (1#64 <<< esize) - 1#64
    Id.run do
      let mut acc : BitVec 128 := 0#128
      for i in [0:numLanes] do
        let lane64 := (half >>> (i * esize)) &&& srcMask
        let wide128 := (lane64.zeroExtend 128) <<< shiftLeftAmt
        acc := acc ||| (wide128 <<< (i * dstEsize))
      return acc
  else if op && opc == 0b00000#5 && !(immh.getLsbD 3 && !q) then
    mapSimdLanes q esize vn (fun lane => lane >>> shiftRightAmt)
  else if op && (opc == 0b01000#5 || opc == 0b01010#5) && !(immh.getLsbD 3 && !q) then
    let isSli := opc == 0b01010#5
    let laneMask : BitVec 128 := (1#128 <<< esize) - 1#128
    zipSimdLanes q esize vn vd (fun a d =>
      let m : BitVec 128 :=
        if isSli then (laneMask <<< shiftLeftAmt) &&& laneMask else laneMask >>> shiftRightAmt
      let sh := if isSli then (a <<< shiftLeftAmt) &&& laneMask else a >>> shiftRightAmt
      (d &&& ~~~m) ||| (sh &&& m))
  else if (opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5 || opc == 0b00110#5) &&
      !(immh.getLsbD 3 && !q) then
    let round := opc == 0b00100#5 || opc == 0b00110#5
    let accum := opc == 0b00010#5 || opc == 0b00110#5
    zipSimdLanes q esize vn vd (fun lane acc =>
      let val := if op then simdLaneUInt esize lane else simdLaneSInt esize lane
      let sh := intToSimdLane esize (aslRShr val shiftRightAmt round)
      if accum then acc + sh else sh)
  else if !op && (opc == 0b10000#5 || opc == 0b10001#5) && !immh.getLsbD 3 then
    let round := opc.getLsbD 0
    narrowSimdLanes q esize vd vn (fun wide =>
      intToSimdLane esize (aslRShr (simdLaneUInt (2 * esize) wide) shiftRightAmt round))
  else if !op && opc == 0b10100#5 && !immh.getLsbD 3 then
    let half : BitVec 128 := if q then vn >>> 64 else (vn.truncate 64).zeroExtend 128
    let dstEsize := 2 * esize
    let numLanes := 64 / esize
    (List.range numLanes).foldl (fun acc e =>
      let lane := getSimdLane half esize e
      let sVal := (simdLaneSInt esize lane) * Int.ofNat (1 <<< shiftLeftAmt)
      let wide := intToSimdLane dstEsize sVal
      acc ||| (wide <<< (e * dstEsize))) 0#128
  else
    match evalSimdImmShiftNonZeroExt q op immh immb opc vd vn with
    | .ok res => res
    | .error _ => 0#128

/-- Pure 128-bit evaluator for `PureOp.simdModImmRmw` (`ORR`/`BIC` immediate RMW). -/
@[expose] def evalSimdModImmRmwVal (q op : Bool) (immb : BitVec 3) (opc : BitVec 5)
    (rn : BitVec 5) (vd : BitVec 128) : BitVec 128 :=
  match evalSimdModImmExt q op immb opc rn vd with
  | .ok res => res
  | .error _ => 0#128

/-- Decode element bit width and destination index for `simdInsDup`. -/
@[expose] def simdInsDupEsize (imm5 : BitVec 5) : Nat :=
  if (imm5.extractLsb' 0 1) == 1#1 then 8
  else if (imm5.extractLsb' 0 2) == 2#2 then 16
  else if (imm5.extractLsb' 0 3) == 4#3 then 32
  else 64

/-- Decode destination lane index for `simdInsDup`. -/
@[expose] def simdInsDupDstIdx (imm5 : BitVec 5) : Nat :=
  let esize := simdInsDupEsize imm5
  if esize == 8 then imm5.toNat >>> 1
  else if esize == 16 then imm5.toNat >>> 2
  else if esize == 32 then imm5.toNat >>> 3
  else imm5.toNat >>> 4

/-- Pure 128-bit vector result evaluator for `DUP` and `INS` forms of `PureOp.simdInsDup`. -/
@[expose] def evalSimdInsDupVecVal (q op : Bool) (imm5 : BitVec 5) (imm4 : BitVec 4)
    (src128 vd : BitVec 128) : BitVec 128 :=
  let esize := simdInsDupEsize imm5
  let dstIdx := simdInsDupDstIdx imm5
  let mask : BitVec 128 := (1#128 <<< esize) - 1#128
  if !op && imm4 == 0b0001#4 then
    let elem := src128 &&& mask
    mapSimdLanes q esize 0#128 (fun _ => elem)
  else if !op && imm4 == 0b0000#4 then
    let elem := getSimdLane src128 esize dstIdx
    mapSimdLanes q esize 0#128 (fun _ => elem)
  else if q && !op && imm4 == 0b0011#4 then
    let elem := src128 &&& mask
    let clearMask := ~~~(mask <<< (dstIdx * esize))
    (vd &&& clearMask) ||| (elem <<< (dstIdx * esize))
  else if q && op then
    let srcIdx : Nat :=
      if esize == 8 then imm4.toNat
      else if esize == 16 then imm4.toNat >>> 1
      else if esize == 32 then imm4.toNat >>> 2
      else imm4.toNat >>> 3
    let elem := getSimdLane src128 esize srcIdx
    let clearMask := ~~~(mask <<< (dstIdx * esize))
    (vd &&& clearMask) ||| (elem <<< (dstIdx * esize))
  else 0#128

/-- Pure 64-bit GPR result evaluator for `UMOV` and `SMOV` forms of `PureOp.simdInsDup`. -/
@[expose] def evalSimdInsDupGprVal (imm5 : BitVec 5) (imm4 : BitVec 4)
    (vn : BitVec 128) : BitVec 64 :=
  let esize := simdInsDupEsize imm5
  let dstIdx := simdInsDupDstIdx imm5
  let elem := (getSimdLane vn esize dstIdx).truncate 64
  if imm4 == 0b0101#4 then
    if elem.getLsbD (esize - 1) then elem ||| ~~~((1#64 <<< esize) - 1#64) else elem
  else
    elem

/-- Pure 128-bit evaluator for `PureOp.simdAcrossLanes`. -/
@[expose] def evalSimdAcrossLanesVal (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
    (vn : BitVec 128) : BitVec 128 :=
  let esize := 8 <<< size.toNat
  let numLanes := (if q then 128 else 64) / esize
  let mask : BitVec 128 := (1#128 <<< esize) - 1#128
  if u && opc == 0b01010#5 && !(size == 0b10#2 && !q) && size != 0b11#2 then
    Id.run do
      let mut cur : BitVec 128 := 0#128
      for i in [0:numLanes] do
        let lane := (vn >>> (i * esize)) &&& mask
        if BitVec.ult cur lane then
          cur := lane
      return cur
  else if opc == 0b01100#5 || opc == 0b11100#5 || opc == 0b01111#5 || opc == 0b11111#5 then
    0#128
  else if (size == 0b10#2 && !q) || size == 0b11#2 then
    0#128
  else if opc == 0b00011#5 || (!u && opc == 0b11011#5) then
    let long := opc == 0b00011#5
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
    total &&& outMask
  else if opc == 0b01010#5 || opc == 0b11010#5 then
    let isMin := opc == 0b11010#5
    let signBit : BitVec 128 := 1#128 <<< (esize - 1)
    let key (x : BitVec 128) : BitVec 128 := if u then x else x ^^^ signBit
    Id.run do
      let mut cur : BitVec 128 := vn &&& mask
      for i in [1:numLanes] do
        let lane := (vn >>> (i * esize)) &&& mask
        let better := if isMin then BitVec.ult (key lane) (key cur) else BitVec.ult (key cur) (key lane)
        if better then
          cur := lane
      return cur
  else
    0#128

/-- Pure 128-bit evaluator for `PureOp.simdPermute` (`UZP1`/`TRN1`/`ZIP1`/`UZP2`/`TRN2`/`ZIP2`). -/
@[expose] def evalSimdPermuteVal (q : Bool) (size : BitVec 2) (opc : BitVec 3)
    (vn vm : BitVec 128) : BitVec 128 :=
  let esize := 8 <<< size.toNat
  let halfLanes := ((if q then 128 else 64) / esize) / 2
  if opc == 0b001#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize (2 * i)
      let e1 := getSimdLane vm esize (2 * i)
      (acc ||| (e0 <<< (i * esize))) ||| (e1 <<< ((halfLanes + i) * esize))) 0#128
  else if opc == 0b101#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize (2 * i + 1)
      let e1 := getSimdLane vm esize (2 * i + 1)
      (acc ||| (e0 <<< (i * esize))) ||| (e1 <<< ((halfLanes + i) * esize))) 0#128
  else if opc == 0b011#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize i
      let e1 := getSimdLane vm esize i
      (acc ||| (e0 <<< ((2 * i) * esize))) ||| (e1 <<< ((2 * i + 1) * esize))) 0#128
  else if opc == 0b111#3 then
    (List.range halfLanes).foldl (fun acc i =>
      let e0 := getSimdLane vn esize (halfLanes + i)
      let e1 := getSimdLane vm esize (halfLanes + i)
      (acc ||| (e0 <<< ((2 * i) * esize))) ||| (e1 <<< ((2 * i + 1) * esize))) 0#128
  else
    let part := if opc == 0b110#3 then 1 else 0
    (List.range halfLanes).foldl (fun acc p =>
      (acc ||| (getSimdLane vn esize (2 * p + part) <<< ((2 * p) * esize))) |||
        (getSimdLane vm esize (2 * p + part) <<< ((2 * p + 1) * esize))) 0#128

/-- Pure 128-bit evaluator for `PureOp.simdExt` (`EXT Vd, Vn, Vm, #imm4`). -/
@[expose] def evalSimdExtVal (q : Bool) (imm4 : BitVec 4) (vn vm : BitVec 128) : BitVec 128 :=
  let idx := imm4.toNat
  if q then
    ((vm ++ vn) >>> (idx * 8)).truncate 128
  else
    ((((vm.truncate 64) ++ (vn.truncate 64)) >>> (idx * 8)).truncate 64).zeroExtend 128

/-- Pure 128-bit evaluator for `PureOp.simdTbl` (`TBL` / `TBX`). -/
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

/-! ## 3. Pure AdvSIMD Memory-Layout Evaluators (`ST2`–`ST4`, `LD2`–`LD4`, `LD4R`) -/

/-- Pure 128-bit chunk interleaver for `PureOp.simdInterleave` (`ST2`–`ST4`). -/
@[expose] def evalSimdInterleaveVal (q : Bool) (size : BitVec 2) (selem k : Nat)
    (v0 v1 v2 v3 : BitVec 128) : BitVec 128 :=
  let datasize := if q then 128 else 64
  let esize := 8 <<< size.toNat
  let elements := datasize / esize
  (List.range elements).foldl (fun acc j =>
    let idx := k * elements + j
    let e := idx / selem
    let sIdx := idx % selem
    let regVal := match sIdx with | 0 => v0 | 1 => v1 | 2 => v2 | _ => v3
    let lane := getSimdLane regVal esize e
    acc ||| (lane <<< (j * esize))) 0#128

/-- Pure 128-bit replicated lane extractor for `PureOp.simdLd4rLane` (`LD4R`). -/
@[expose] def evalSimdLd4rLaneVal (q : Bool) (size : BitVec 2) (s : Nat)
    (raw0 raw1 : BitVec 128) : BitVec 128 :=
  let msz := MemWidth.ofBits size
  let elem64 : BitVec 64 :=
    match size with
    | 0#2 => ((raw0 >>> (s * 8)).truncate 8).zeroExtend 64
    | 1#2 => ((raw0 >>> (s * 16)).truncate 16).zeroExtend 64
    | 2#2 => ((raw0 >>> (s * 32)).truncate 32).zeroExtend 64
    | _ =>
        match s with
        | 0 => raw0.truncate 64
        | 1 => (raw0 >>> 64).truncate 64
        | 2 => raw1.truncate 64
        | _ => (raw1 >>> 64).truncate 64
  replicateSimdElem q msz elem64

end VDec.IR
