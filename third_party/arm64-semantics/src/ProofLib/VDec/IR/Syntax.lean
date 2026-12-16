/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Pure.Bytes
public import ProofLib.BV.Flags
public import ProofLib.VDec.IR.SimdPure

/-!
# Low-Level Typed Block-Argument SSA IR (`VDec.IR.Syntax`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Design**:
  - Typed block-argument SSA CFG (`i32`, `i64`, `v128`, `flags`); `i8`/`i16` live strictly in
    memory access widths and explicit casts.
  - Sequential De Bruijn value indexing (`0` = most recently defined value in the current block)
    so shallow-over-deep WP evaluation reduces lookups definitionally (`rfl`) with zero `env.get` /
    `Env.set` simplification overhead.
  - Pure operators mirror the trusted Arm64 / `ProofLib` evaluators directly so the Layer-1
    verified lifter performs zero algebraic normalization.
-/

public section

set_option autoImplicit false

namespace VDec.IR

open Arm64 Carbon

/-- Block identifier (index into `IRFn.blocks`). -/
abbrev BlockId := Nat

/-- Symbol table index (interned to `Nat` so `decide +kernel` avoids `String` equality). -/
abbrev SymId := Nat

/-- Local escaped `alloca` slot index. -/
abbrev AllocaId := Nat

/-- De Bruijn SSA variable index (`0` = most recently defined value in the current block). -/
abbrev VarId := Nat

/-- Register-level value types in `LowIR`. -/
inductive Ty where
  | i32
  | i64
  | v128
  | flags
  deriving Repr, Inhabited

/-- Runtime value carried in the pure SSA environment. -/
inductive Val where
  | i32 (v : BitVec 32)
  | i64 (v : BitVec 64)
  | v128 (v : BitVec 128)
  | flags (ps : PState)
  deriving Repr

instance : Inhabited Val := ⟨.i64 0#64⟩

/-- Extract a 64-bit value (defaulting to `0#64` on type mismatch). -/
@[expose, reducible] def Val.as64 : Val → BitVec 64
  | .i64 v => v
  | .i32 v => v.zeroExtend 64
  | _ => 0#64

/-- Extract a 32-bit value (defaulting to `0#32` on type mismatch). -/
@[expose, reducible] def Val.as32 : Val → BitVec 32
  | .i32 v => v
  | .i64 v => v.truncate 32
  | _ => 0#32

/-- Extract a 128-bit vector value (defaulting to `0#128` on type mismatch). -/
@[expose, reducible] def Val.as128 : Val → BitVec 128
  | .v128 v => v
  | _ => 0#128

/-- Extract processor `NZCV` flags (defaulting to all-false on type mismatch). -/
@[expose, reducible] def Val.asFlags : Val → PState
  | .flags ps => ps
  | _ => { n := false, z := false, c := false, v := false }

/-- Pure SIMD 8-byte lane-wise equality (`CMEQ Vd.8B, Vn.8B, Vm.8B`). -/
@[expose] def evalCmeq8b (vn vm : BitVec 128) : BitVec 128 :=
  Arm64.zipSimdLanes false 8 vn vm (fun a b => if a == b then 0xff#128 else 0#128)

/-- Pure SIMD 8-byte lane-wise `< 0` signed compare (`CMLT Vd.8B, Vn.8B, #0`). -/
@[expose] def evalCmltZero8b (vn : BitVec 128) : BitVec 128 :=
  Arm64.mapSimdLanes false 8 vn (fun a => if a.getLsbD 7 then 0xff#128 else 0#128)

/-- Pure SIMD 8-byte unsigned max across lanes (`UMAXV Bd, Vn.8B`). -/
@[expose] def evalUmaxv8bAux : Nat → BitVec 128 → BitVec 128 → BitVec 128
  | 0, _, cur => cur
  | i + 1, vn, cur =>
      let lane := (vn >>> (i * 8)) &&& 0xff#128
      evalUmaxv8bAux i vn (if BitVec.ult cur lane then lane else cur)

/-- Pure SIMD 8-byte unsigned max across lanes (`UMAXV Bd, Vn.8B`). -/
@[expose] def evalUmaxv8b (vn : BitVec 128) : BitVec 128 :=
  evalUmaxv8bAux 8 vn 0#128

/-- Pure SIMD 8-byte duplicate from GPR low byte (`DUP Vd.8B, Wn`). -/
@[expose] def evalDup8bAux : Nat → BitVec 128 → BitVec 128 → BitVec 128
  | 0, _, acc => acc
  | i + 1, b, acc => evalDup8bAux i b (acc ||| (b <<< (i * 8)))

/-- Pure SIMD 8-byte duplicate from GPR low byte (`DUP Vd.8B, Wn`). -/
@[expose] def evalDup8b (w : BitVec 32) : BitVec 128 :=
  evalDup8bAux 8 ((w.truncate 8).zeroExtend 128) 0#128

/-- Pure `LowIR` operators backed directly by trusted Arm64 / `ProofLib` operations. -/
inductive PureOp where
  -- Constants & addresses
  | const32 (v : BitVec 32)
  | const64 (v : BitVec 64)
  | const128 (v : BitVec 128)
  | symAddr (sym : SymId) (addend : Int)
  | allocaAddr (slot : AllocaId) (offset : Int)
  -- 64-bit integer ALU
  | add64 | sub64 | mul64 | udiv64 | sdiv64
  | and64 | or64 | xor64 | bic64 | orn64 | eon64
  | shl64 | lsr64 | asr64 | ror64
  | shl64Imm (n : Nat) | lsr64Imm (n : Nat) | asr64Imm (n : Nat)
  | rbit64 | clz64 | cls64 | neg64 | not64
  | rev64 | rev16_64 | rev32_64
  -- 32-bit integer ALU
  | add32 | sub32 | mul32 | udiv32 | sdiv32
  | and32 | or32 | xor32 | bic32 | orn32 | eon32
  | shl32 | lsr32 | asr32 | ror32
  | shl32Imm (n : Nat) | lsr32Imm (n : Nat) | asr32Imm (n : Nat)
  | rbit32 | clz32 | cls32 | neg32 | not32
  | rev32 | rev16_32
  -- 3-source multiply-accumulate & high multiply
  | madd64 | msub64 | madd32 | msub32
  | umaddl | umsubl | smaddl | smsubl
  | umulh | smulh
  -- General bitfield & extract
  | ubfm64 (immr imms : Nat) | ubfm32 (immr imms : Nat)
  | sbfm64 (immr imms : Nat) | sbfm32 (immr imms : Nat)
  | bfm64 (immr imms : Nat) | bfm32 (immr imms : Nat)
  | extr64 (lsb : Nat) | extr32 (lsb : Nat)
  -- Width conversions
  | zext32to64 | sext32to64 | trunc64to32
  | zext8to32 | zext16to32 | sext8to32 | sext16to32
  | zext8to64 | zext16to64 | sext8to64 | sext16to64
  -- Flag producers (`NZCV`)
  | subFlags64 | subFlags32 | addFlags64 | addFlags32 | andFlags64 | andFlags32
  -- Carry-chain ALU & flag producers (`ADC`/`ADCS`/`SBC`/`SBCS`/`NGC`/`NGCS`)
  | adc64 | adc32 | sbc64 | sbc32
  | adcFlags64 | adcFlags32 | sbcFlags64 | sbcFlags32
  -- Flag consumers (`CSEL`/`CSINC`/`CSINV`/`CSNEG`/`CCMP`/`CCMN`)
  | csel64 (cond : CondCode) | csel32 (cond : CondCode)
  | csinc64 (cond : CondCode) | csinc32 (cond : CondCode)
  | csinv64 (cond : CondCode) | csinv32 (cond : CondCode)
  | csneg64 (cond : CondCode) | csneg32 (cond : CondCode)
  | ccmp64 (cond : CondCode) (nzcv : BitVec 4)
  | ccmp32 (cond : CondCode) (nzcv : BitVec 4)
  | ccmn64 (cond : CondCode) (nzcv : BitVec 4)
  | ccmn32 (cond : CondCode) (nzcv : BitVec 4)
  -- SIMD / NEON pure ops
  | dup8b | cmeq8b | cmltZero8b | umaxv8b
  | fmov64FromD | fmov32FromS | fmovDFrom64
  | fmovSFrom32 | fmov64FromHiD | fmovHiDFrom64
  | simdThreeSame (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
  | simdTwoRegMisc (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
  | simdImmShift (q op : Bool) (immh : BitVec 4) (immb : BitVec 3) (opc : BitVec 5)
  | simdModImmRmw (q op : Bool) (immb : BitVec 3) (opc : BitVec 5) (rn : BitVec 5)
  | simdInsDup (q op : Bool) (imm5 : BitVec 5) (imm4 : BitVec 4)
  | simdAcrossLanes (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
  | simdPermute (q : Bool) (size : BitVec 2) (opc : BitVec 3)
  | simdExt (q : Bool) (imm4 : BitVec 4)
  | simdTbl (q : Bool) (len : BitVec 2) (isTbx : Bool)
  | simdThreeDiff (q u : Bool) (size : BitVec 2) (opc : BitVec 4)
  | simdDupScalar (imm5 : BitVec 5)
  | simdAddpScalar
  | simdShlScalar (shift : BitVec 6)
  | simdPmull (q is64 : Bool)
  | simdReplicate (q : Bool) (w : MemWidth)
  | simdSetLane (esize idx : Nat)
  | simdGetLane (esize idx : Nat)
  | simdDeinterleave (q : Bool) (size : BitVec 2) (selem sIdx : Nat)
  | simdInterleave (q : Bool) (size : BitVec 2) (selem k : Nat)
  | simdLd4rLane (q : Bool) (size : BitVec 2) (s : Nat)
  deriving Repr

/-- Alias for `Arm64.AtomicOp` used by `Op.atomicRmw`. -/
abbrev AtomicRmwOp := Arm64.AtomicOp

/-- Straight-line operation in a `LowIR` basic block.
    Every non-store operation pushes its result(s) onto the front of the De Bruijn environment. -/
inductive Op where
  | pure (op : PureOp) (args : List Nat)
  | undef64
  | load (w : MemWidth) (signed : Bool) (out64 : Bool) (addr : Nat)
  | loadPair64 (addr : Nat)
  | loadD (addr : Nat)
  | loadQ (addr : Nat)
  | loadPairQ (addr : Nat)
  | loadVecN (q : Bool) (n : Nat) (addr : Nat)
  | store (w : MemWidth) (addr : Nat) (val : Nat)
  | storePair64 (addr : Nat) (val1 : Nat) (val2 : Nat)
  | storeD (addr : Nat) (val : Nat)
  | storeQ (addr : Nat) (val : Nat)
  | storePairQ (addr : Nat) (val1 : Nat) (val2 : Nat)
  | storeVecN (q : Bool) (addr : Nat) (vals : List Nat)
  | loadAtomic (w : MemWidth) (out64 : Bool) (addr : Nat)
  | storeAtomic (w : MemWidth) (addr : Nat) (val : Nat)
  | atomicRmw (op : AtomicRmwOp) (w : MemWidth) (out64 : Bool) (addr : Nat) (val : Nat)
  | cas (w : MemWidth) (out64 : Bool) (addr : Nat) (cmp : Nat) (newVal : Nat)
  | stxr (w : MemWidth) (addr : Nat) (val : Nat)
  | call (sym : SymId) (args : List Nat) (retCount : Nat)
  | callIndirect (target : VarId) (args : List VarId) (retCount : Nat)
  deriving Repr

/-- Branch condition evaluated over De Bruijn variable indices. -/
inductive Cond where
  | flags (cond : CondCode) (fIdx : Nat)
  | eqZero64 (vIdx : Nat)
  | neZero64 (vIdx : Nat)
  | eqZero32 (vIdx : Nat)
  | neZero32 (vIdx : Nat)
  | bitZero64 (vIdx : Nat) (bit : Nat)
  | bitOne64 (vIdx : Nat) (bit : Nat)
  | bitZero32 (vIdx : Nat) (bit : Nat)
  | bitOne32 (vIdx : Nat) (bit : Nat)
  deriving Repr

/-- Basic-block terminator. -/
inductive Term where
  | jump (target : BlockId) (args : List Nat)
  | condBr (c : Cond) (tTarget : BlockId) (tArgs : List Nat) (fTarget : BlockId) (fArgs : List Nat)
  | ret (vals : List Nat)
  | tailCall (sym : SymId) (args : List Nat)
  | callNoRet (sym : SymId) (args : List Nat)
  | tailCallIndirect (target : VarId) (args : List VarId)
  | switch (scrut : Nat) (cases : List (BitVec 64 × BlockId × List Nat))
  | unreachable
  deriving Repr

/-- Single `LowIR` basic block with explicit block parameter types, operations, and terminator. -/
structure BasicBlock where
  params : List Ty := []
  ops : List Op := []
  term : Term
  deriving Repr

/-- Complete `LowIR` function definition. -/
structure IRFn where
  name : String := ""
  entry : BlockId := 0
  params : List Ty := []
  retTys : List Ty := []
  allocas : List Nat := []
  blocks : List BasicBlock := []
  deriving Repr

@[expose] section
deriving instance DecidableEq for Ty, Val, PureOp, Op, Cond, Term, BasicBlock, IRFn
end

/-! ## Pure Evaluators for `PureOp`, `Cond`, & Memory Decoding/Encoding -/

/-- Look up De Bruijn index `i` in `env` (structural recursion so `dsimp` reduces directly). -/
@[expose, reducible] def envGet : List Val → Nat → Val
  | [], _ => .i64 0#64
  | v :: _, 0 => v
  | _ :: rest, i + 1 => envGet rest i

/-- Evaluate a list of De Bruijn indices against `env`. -/
@[expose, reducible] def envGetList (env : List Val) : List Nat → List Val
  | [] => []
  | i :: rest => envGet env i :: envGetList env rest

/-- Evaluate a `PureOp` given concrete argument values, symbol resolver, and alloca bases. -/
@[expose, reducible] def evalPureOp (symAddr : SymId → BitVec 64)
    (allocaBase : AllocaId → BitVec 64) : PureOp → List Val → Val
  | .const32 v, _ => .i32 v
  | .const64 v, _ => .i64 v
  | .const128 v, _ => .v128 v
  | .symAddr s off, _ => .i64 (symAddr s + BitVec.ofInt 64 off)
  | .allocaAddr slot off, _ => .i64 (allocaBase slot + BitVec.ofInt 64 off)
  -- 64-bit ALU
  | .add64, [a, b] => .i64 (a.as64 + b.as64)
  | .sub64, [a, b] => .i64 (a.as64 - b.as64)
  | .mul64, [a, b] => .i64 (a.as64 * b.as64)
  | .udiv64, [a, b] => .i64 (if b.as64 == 0#64 then 0#64 else a.as64 / b.as64)
  | .sdiv64, [a, b] => .i64 (if b.as64 == 0#64 then 0#64 else BitVec.sdiv a.as64 b.as64)
  | .and64, [a, b] => .i64 (a.as64 &&& b.as64)
  | .or64, [a, b] => .i64 (a.as64 ||| b.as64)
  | .xor64, [a, b] => .i64 (a.as64 ^^^ b.as64)
  | .bic64, [a, b] => .i64 (a.as64 &&& ~~~b.as64)
  | .orn64, [a, b] => .i64 (a.as64 ||| ~~~b.as64)
  | .eon64, [a, b] => .i64 (a.as64 ^^^ ~~~b.as64)
  | .shl64, [a, b] => .i64 (a.as64 <<< (b.as64.toNat % 64))
  | .lsr64, [a, b] => .i64 (a.as64 >>> (b.as64.toNat % 64))
  | .asr64, [a, b] => .i64 (BitVec.sshiftRight a.as64 (b.as64.toNat % 64))
  | .ror64, [a, b] => .i64 (BitVec.rotateRight a.as64 (b.as64.toNat % 64))
  | .shl64Imm n, [a] => .i64 (a.as64 <<< (n % 64))
  | .lsr64Imm n, [a] => .i64 (a.as64 >>> (n % 64))
  | .asr64Imm n, [a] => .i64 (BitVec.sshiftRight a.as64 (n % 64))
  | .rbit64, [a] => .i64 (Arm64.reverseBits a.as64)
  | .clz64, [a] => .i64 (BitVec.ofNat 64 (Arm64.countLeadingZeros a.as64))
  | .cls64, [a] => .i64 (BitVec.ofNat 64 (Arm64.countLeadingSigns a.as64))
  | .neg64, [a] => .i64 (0#64 - a.as64)
  | .not64, [a] => .i64 (~~~a.as64)
  | .rev64, [a] => .i64 (Arm64.rev64 a.as64)
  | .rev16_64, [a] => .i64 (Arm64.rev16_64 a.as64)
  | .rev32_64, [a] => .i64 (Arm64.rev32_64 a.as64)
  -- 32-bit ALU
  | .add32, [a, b] => .i32 (a.as32 + b.as32)
  | .sub32, [a, b] => .i32 (a.as32 - b.as32)
  | .mul32, [a, b] => .i32 (a.as32 * b.as32)
  | .udiv32, [a, b] => .i32 (if b.as32 == 0#32 then 0#32 else a.as32 / b.as32)
  | .sdiv32, [a, b] => .i32 (if b.as32 == 0#32 then 0#32 else BitVec.sdiv a.as32 b.as32)
  | .and32, [a, b] => .i32 (a.as32 &&& b.as32)
  | .or32, [a, b] => .i32 (a.as32 ||| b.as32)
  | .xor32, [a, b] => .i32 (a.as32 ^^^ b.as32)
  | .bic32, [a, b] => .i32 (a.as32 &&& ~~~b.as32)
  | .orn32, [a, b] => .i32 (a.as32 ||| ~~~b.as32)
  | .eon32, [a, b] => .i32 (a.as32 ^^^ ~~~b.as32)
  | .shl32, [a, b] => .i32 (a.as32 <<< (b.as32.toNat % 32))
  | .lsr32, [a, b] => .i32 (a.as32 >>> (b.as32.toNat % 32))
  | .asr32, [a, b] => .i32 (BitVec.sshiftRight a.as32 (b.as32.toNat % 32))
  | .ror32, [a, b] => .i32 (BitVec.rotateRight a.as32 (b.as32.toNat % 32))
  | .shl32Imm n, [a] => .i32 (a.as32 <<< (n % 32))
  | .lsr32Imm n, [a] => .i32 (a.as32 >>> (n % 32))
  | .asr32Imm n, [a] => .i32 (BitVec.sshiftRight a.as32 (n % 32))
  | .rbit32, [a] => .i32 (Arm64.reverseBits a.as32)
  | .clz32, [a] => .i32 (BitVec.ofNat 32 (Arm64.countLeadingZeros a.as32))
  | .cls32, [a] => .i32 (BitVec.ofNat 32 (Arm64.countLeadingSigns a.as32))
  | .neg32, [a] => .i32 (0#32 - a.as32)
  | .not32, [a] => .i32 (~~~a.as32)
  | .rev32, [a] => .i32 ((Arm64.rev32_64 (a.as32.zeroExtend 64)).truncate 32)
  | .rev16_32, [a] => .i32 ((Arm64.rev16_64 (a.as32.zeroExtend 64)).truncate 32)
  -- 3-source multiply-accumulate & high multiply
  | .madd64, [rn, rm, ra] => .i64 (ra.as64 + rn.as64 * rm.as64)
  | .msub64, [rn, rm, ra] => .i64 (ra.as64 - rn.as64 * rm.as64)
  | .madd32, [rn, rm, ra] => .i32 (ra.as32 + rn.as32 * rm.as32)
  | .msub32, [rn, rm, ra] => .i32 (ra.as32 - rn.as32 * rm.as32)
  | .umaddl, [rn, rm, ra] => .i64 (ra.as64 + rn.as32.zeroExtend 64 * rm.as32.zeroExtend 64)
  | .umsubl, [rn, rm, ra] => .i64 (ra.as64 - rn.as32.zeroExtend 64 * rm.as32.zeroExtend 64)
  | .smaddl, [rn, rm, ra] => .i64 (ra.as64 + rn.as32.signExtend 64 * rm.as32.signExtend 64)
  | .smsubl, [rn, rm, ra] => .i64 (ra.as64 - rn.as32.signExtend 64 * rm.as32.signExtend 64)
  | .umulh, [rn, rm] => .i64 (((rn.as64.zeroExtend 128 * rm.as64.zeroExtend 128) >>> 64).truncate 64)
  | .smulh, [rn, rm] => .i64 (((rn.as64.signExtend 128 * rm.as64.signExtend 128) >>> 64).truncate 64)
  -- General bitfield & extract
  | .ubfm64 immr imms, [a] => .i64 (Arm64.evalBitfield .W64 .UBFM 0#64 a.as64 immr imms)
  | .ubfm32 immr imms, [a] => .i32 ((Arm64.evalBitfield .W32 .UBFM 0#64 (a.as32.zeroExtend 64) immr imms).truncate 32)
  | .sbfm64 immr imms, [a] => .i64 (Arm64.evalBitfield .W64 .SBFM 0#64 a.as64 immr imms)
  | .sbfm32 immr imms, [a] => .i32 ((Arm64.evalBitfield .W32 .SBFM 0#64 (a.as32.zeroExtend 64) immr imms).truncate 32)
  | .bfm64 immr imms, [dst, src] => .i64 (Arm64.evalBitfield .W64 .BFM dst.as64 src.as64 immr imms)
  | .bfm32 immr imms, [dst, src] => .i32 ((Arm64.evalBitfield .W32 .BFM (dst.as32.zeroExtend 64) (src.as32.zeroExtend 64) immr imms).truncate 32)
  | .extr64 lsb, [rn, rm] => .i64 (((rn.as64 ++ rm.as64) >>> (lsb % 64)).truncate 64)
  | .extr32 lsb, [rn, rm] => .i32 (((rn.as32 ++ rm.as32) >>> (lsb % 32)).truncate 32)
  -- Width conversions
  | .zext32to64, [a] => .i64 (a.as32.zeroExtend 64)
  | .sext32to64, [a] => .i64 (a.as32.signExtend 64)
  | .trunc64to32, [a] => .i32 (a.as64.truncate 32)
  | .zext8to32, [a] => .i32 ((a.as32.truncate 8).zeroExtend 32)
  | .zext16to32, [a] => .i32 ((a.as32.truncate 16).zeroExtend 32)
  | .sext8to32, [a] => .i32 ((a.as32.truncate 8).signExtend 32)
  | .sext16to32, [a] => .i32 ((a.as32.truncate 16).signExtend 32)
  | .zext8to64, [a] => .i64 ((a.as64.truncate 8).zeroExtend 64)
  | .zext16to64, [a] => .i64 ((a.as64.truncate 16).zeroExtend 64)
  | .sext8to64, [a] => .i64 ((a.as64.truncate 8).signExtend 64)
  | .sext16to64, [a] => .i64 ((a.as64.truncate 16).signExtend 64)
  -- Flags
  | .subFlags64, [a, b] => .flags (subPState a.as64 b.as64)
  | .subFlags32, [a, b] => .flags (subPState a.as32 b.as32)
  | .addFlags64, [a, b] => .flags (addPState a.as64 b.as64)
  | .addFlags32, [a, b] => .flags (addPState a.as32 b.as32)
  | .andFlags64, [a, b] => .flags (logicalPState (a.as64 &&& b.as64))
  | .andFlags32, [a, b] => .flags (logicalPState (a.as32 &&& b.as32))
  -- Carry-chain ALU & flags
  | .adc64, [a, b, f] => .i64 (adcVal a.as64 b.as64 f.asFlags.c)
  | .adc32, [a, b, f] => .i32 (adcVal a.as32 b.as32 f.asFlags.c)
  | .sbc64, [a, b, f] => .i64 (sbcVal a.as64 b.as64 f.asFlags.c)
  | .sbc32, [a, b, f] => .i32 (sbcVal a.as32 b.as32 f.asFlags.c)
  | .adcFlags64, [a, b, f] => .flags (adcPState a.as64 b.as64 f.asFlags.c)
  | .adcFlags32, [a, b, f] => .flags (adcPState a.as32 b.as32 f.asFlags.c)
  | .sbcFlags64, [a, b, f] => .flags (sbcPState a.as64 b.as64 f.asFlags.c)
  | .sbcFlags32, [a, b, f] => .flags (sbcPState a.as32 b.as32 f.asFlags.c)
  -- Flag consumers
  | .csel64 c, [a, b, f] => .i64 (if Arm64.ConditionHolds c f.asFlags then a.as64 else b.as64)
  | .csel32 c, [a, b, f] => .i32 (if Arm64.ConditionHolds c f.asFlags then a.as32 else b.as32)
  | .csinc64 c, [a, b, f] => .i64 (if Arm64.ConditionHolds c f.asFlags then a.as64 else b.as64 + 1#64)
  | .csinc32 c, [a, b, f] => .i32 (if Arm64.ConditionHolds c f.asFlags then a.as32 else b.as32 + 1#32)
  | .csinv64 c, [a, b, f] => .i64 (if Arm64.ConditionHolds c f.asFlags then a.as64 else ~~~b.as64)
  | .csinv32 c, [a, b, f] => .i32 (if Arm64.ConditionHolds c f.asFlags then a.as32 else ~~~b.as32)
  | .csneg64 c, [a, b, f] => .i64 (if Arm64.ConditionHolds c f.asFlags then a.as64 else 0#64 - b.as64)
  | .csneg32 c, [a, b, f] => .i32 (if Arm64.ConditionHolds c f.asFlags then a.as32 else 0#32 - b.as32)
  | .ccmp64 c nzcv, [a, b, f] =>
      .flags (if Arm64.ConditionHolds c f.asFlags then subPState a.as64 b.as64 else PState.ofBits4 nzcv)
  | .ccmp32 c nzcv, [a, b, f] =>
      .flags (if Arm64.ConditionHolds c f.asFlags then subPState a.as32 b.as32 else PState.ofBits4 nzcv)
  | .ccmn64 c nzcv, [a, b, f] =>
      .flags (if Arm64.ConditionHolds c f.asFlags then addPState a.as64 b.as64 else PState.ofBits4 nzcv)
  | .ccmn32 c nzcv, [a, b, f] =>
      .flags (if Arm64.ConditionHolds c f.asFlags then addPState a.as32 b.as32 else PState.ofBits4 nzcv)
  -- SIMD
  | .dup8b, [a] => .v128 (evalDup8b a.as32)
  | .cmeq8b, [a, b] => .v128 (evalCmeq8b a.as128 b.as128)
  | .cmltZero8b, [a] => .v128 (evalCmltZero8b a.as128)
  | .umaxv8b, [a] => .v128 (evalUmaxv8b a.as128)
  | .fmov64FromD, [a] => .i64 (a.as128.truncate 64)
  | .fmov32FromS, [a] => .i32 (a.as128.truncate 32)
  | .fmovDFrom64, [a] => .v128 (a.as64.zeroExtend 128)
  | .fmovSFrom32, [a] => .v128 (a.as32.zeroExtend 128)
  | .fmov64FromHiD, [a] => .i64 ((a.as128 >>> 64).truncate 64)
  | .fmovHiDFrom64, [vd, val64] =>
      .v128 ((vd.as128 &&& 0xffffffffffffffff#128) ||| (val64.as64.zeroExtend 128 <<< 64))
  | .simdThreeSame q u size opc, [vn, vm] =>
      .v128 (evalSimdThreeSameVal q u size opc vn.as128 vm.as128 0#128)
  | .simdThreeSame q u size opc, [vn, vm, vd] =>
      .v128 (evalSimdThreeSameVal q u size opc vn.as128 vm.as128 vd.as128)
  | .simdTwoRegMisc q u size opc, [vn] =>
      .v128 (evalSimdTwoRegMiscVal q u size opc vn.as128 0#128)
  | .simdTwoRegMisc q u size opc, [vn, vd] =>
      .v128 (evalSimdTwoRegMiscVal q u size opc vn.as128 vd.as128)
  | .simdImmShift q op immh immb opc, [vn] =>
      .v128 (evalSimdImmShiftVal q op immh immb opc vn.as128 0#128)
  | .simdImmShift q op immh immb opc, [vn, vd] =>
      .v128 (evalSimdImmShiftVal q op immh immb opc vn.as128 vd.as128)
  | .simdModImmRmw q op immb opc rn, [vd] =>
      .v128 (evalSimdModImmRmwVal q op immb opc rn vd.as128)
  | .simdInsDup q op imm5 imm4, args =>
      if !op && (imm4 == 0b0111#4 || imm4 == 0b0101#4) then
        let vn := (args.getD 0 (.v128 0#128)).as128
        let res64 := evalSimdInsDupGprVal imm5 imm4 vn
        if q then .i64 res64 else .i32 (res64.truncate 32)
      else if !op && (imm4 == 0b0001#4 || imm4 == 0b0011#4) then
        let src128 := (args.getD 0 (.i64 0#64)).as64.zeroExtend 128
        let vd := (args.getD 1 (.v128 0#128)).as128
        .v128 (evalSimdInsDupVecVal q op imm5 imm4 src128 vd)
      else
        let src128 := (args.getD 0 (.v128 0#128)).as128
        let vd := (args.getD 1 (.v128 0#128)).as128
        .v128 (evalSimdInsDupVecVal q op imm5 imm4 src128 vd)
  | .simdAcrossLanes q u size opc, [vn] =>
      .v128 (evalSimdAcrossLanesVal q u size opc vn.as128)
  | .simdPermute q size opc, [vn, vm] =>
      .v128 (evalSimdPermuteVal q size opc vn.as128 vm.as128)
  | .simdExt q imm4, [vn, vm] =>
      .v128 (evalSimdExtVal q imm4 vn.as128 vm.as128)
  | .simdTbl q len isTbx, args =>
      let nTbl := len.toNat + 1
      let t0 := (args.getD 0 (.v128 0#128)).as128
      let t1 := if len == 0#2 then 0#128 else (args.getD 1 (.v128 0#128)).as128
      let t2 := if len == 2#2 || len == 3#2 then (args.getD 2 (.v128 0#128)).as128 else 0#128
      let t3 := if len == 3#2 then (args.getD 3 (.v128 0#128)).as128 else 0#128
      let vm := (args.getD nTbl (.v128 0#128)).as128
      let vd := if isTbx then (args.getD (nTbl + 1) (.v128 0#128)).as128 else 0#128
      .v128 (evalSimdTblVal q len isTbx t0 t1 t2 t3 vm vd)
  | .simdThreeDiff q u size opc, [vn, vm] =>
      .v128 (Arm64.evalSimdThreeDiff q u size opc 0#128 vn.as128 vm.as128)
  | .simdThreeDiff q u size opc, [vn, vm, vd] =>
      .v128 (Arm64.evalSimdThreeDiff q u size opc vd.as128 vn.as128 vm.as128)
  | .simdDupScalar imm5, [vn] =>
      .v128 (Arm64.evalSimdDupScalar imm5 vn.as128)
  | .simdAddpScalar, [vn] =>
      .v128 ((vn.as128.extractLsb' 0 64 + vn.as128.extractLsb' 64 64).zeroExtend 128)
  | .simdShlScalar shift, [vn] =>
      .v128 (((vn.as128.truncate 64) <<< shift.toNat).zeroExtend 128)
  | .simdPmull q is64, [vn, vm] =>
      .v128 (Arm64.evalPmull q is64 vn.as128 vm.as128)
  | .simdReplicate q w, [elem] =>
      .v128 (Arm64.replicateSimdElem q w elem.as64)
  | .simdSetLane esize idx, [vt, elem] =>
      .v128 (Arm64.setSimdLane vt.as128 (esize * 8) idx (elem.as64.zeroExtend 128))
  | .simdGetLane esize idx, [vt] =>
      let lane64 := (Arm64.getSimdLane vt.as128 (esize * 8) idx).truncate 64
      if esize == 8 then .i64 lane64 else .i32 (lane64.truncate 32)
  | .simdDeinterleave q size selem sIdx, args =>
      let c0 := (args.getD 0 (.v128 0#128)).as128
      let c1 := (args.getD 1 (.v128 0#128)).as128
      let c2 := (args.getD 2 (.v128 0#128)).as128
      let c3 := (args.getD 3 (.v128 0#128)).as128
      .v128 (Arm64.simdDeinterleaveReg q size selem sIdx c0 c1 c2 c3)
  | .simdInterleave q size selem k, args =>
      let v0 := (args.getD 0 (.v128 0#128)).as128
      let v1 := (args.getD 1 (.v128 0#128)).as128
      let v2 := (args.getD 2 (.v128 0#128)).as128
      let v3 := (args.getD 3 (.v128 0#128)).as128
      .v128 (evalSimdInterleaveVal q size selem k v0 v1 v2 v3)
  | .simdLd4rLane q size s, args =>
      let raw0 : BitVec 128 :=
        match size with
        | 0#2 => (args.getD 0 (.i32 0#32)).as32.zeroExtend 128
        | 1#2 => (args.getD 0 (.i64 0#64)).as64.zeroExtend 128
        | _   => (args.getD 0 (.v128 0#128)).as128
      let raw1 : BitVec 128 := (args.getD 1 (.v128 0#128)).as128
      .v128 (evalSimdLd4rLaneVal q size s raw0 raw1)
  | _, _ => .i64 0#64

/-- Evaluate a `Cond` against `env`. -/
@[expose, reducible] def evalCond (env : List Val) : Cond → Bool
  | .flags c fIdx => Arm64.ConditionHolds c (envGet env fIdx).asFlags
  | .eqZero64 vIdx => (envGet env vIdx).as64 == 0#64
  | .neZero64 vIdx => (envGet env vIdx).as64 != 0#64
  | .eqZero32 vIdx => (envGet env vIdx).as32 == 0#32
  | .neZero32 vIdx => (envGet env vIdx).as32 != 0#32
  | .bitZero64 vIdx bit => !(envGet env vIdx).as64.getLsbD bit
  | .bitOne64 vIdx bit => (envGet env vIdx).as64.getLsbD bit
  | .bitZero32 vIdx bit => !(envGet env vIdx).as32.getLsbD bit
  | .bitOne32 vIdx bit => (envGet env vIdx).as32.getLsbD bit

/-- Decode a little-endian byte list into a `LowIR` `Val` for width `w`, sign `signed`, and target width `out64`. -/
@[expose, reducible] def decodeLoadVal (w : MemWidth) (signed : Bool) (out64 : Bool)
    (bs : List (BitVec 8)) : Val :=
  match w, signed, out64 with
  | .B8,  false, false => .i32 ((bs.headD 0#8).zeroExtend 32)
  | .B8,  false, true  => .i64 ((bs.headD 0#8).zeroExtend 64)
  | .B8,  true,  false => .i32 ((bs.headD 0#8).signExtend 32)
  | .B8,  true,  true  => .i64 ((bs.headD 0#8).signExtend 64)
  | .H16, false, false => .i32 ((Arm64.word16OfBytesLE bs 0).zeroExtend 32)
  | .H16, false, true  => .i64 ((Arm64.word16OfBytesLE bs 0).zeroExtend 64)
  | .H16, true,  false => .i32 ((Arm64.word16OfBytesLE bs 0).signExtend 32)
  | .H16, true,  true  => .i64 ((Arm64.word16OfBytesLE bs 0).signExtend 64)
  | .W32, false, false => .i32 (Arm64.word32OfBytesLE bs 0)
  | .W32, false, true  => .i64 ((Arm64.word32OfBytesLE bs 0).zeroExtend 64)
  | .W32, true,  false => .i32 (Arm64.word32OfBytesLE bs 0)
  | .W32, true,  true  => .i64 ((Arm64.word32OfBytesLE bs 0).signExtend 64)
  | .X64, _,     false => .i32 ((Arm64.word64OfBytesLE bs 0).truncate 32)
  | .X64, _,     true  => .i64 (Arm64.word64OfBytesLE bs 0)

/-- Encode a `LowIR` `Val` to little-endian bytes for store width `w`. -/
@[expose, reducible] def encodeStoreVal (w : MemWidth) (v : Val) : List (BitVec 8) :=
  match w with
  | .B8  => [v.as32.truncate 8]
  | .H16 => leBytes16 (v.as32.truncate 16)
  | .W32 => leBytes32 v.as32
  | .X64 => leBytes64 v.as64

/-- Decode an unsigned `w`-width value from little-endian bytes `bs` as a zero-extended `BitVec 64`. -/
@[expose, reducible] def decodeUnsigned64 (w : MemWidth) (bs : List (BitVec 8)) : BitVec 64 :=
  (decodeLoadVal w false true bs).as64

/-- Compute updated little-endian bytes for `Op.atomicRmw`. -/
@[expose, reducible] def encodeAtomicRmwBytes (op : AtomicRmwOp) (w : MemWidth)
    (oldBs : List (BitVec 8)) (arg : Val) : List (BitVec 8) :=
  let old64 := decodeUnsigned64 w oldBs
  let newVal := Arm64.evalAtomicOp op w old64 arg.as64
  encodeStoreVal w (.i64 newVal)

/-- Expected comparison value in `Op.cas`, truncated and zero-extended to `w`. -/
@[expose, reducible] def casExpectedVal (w : MemWidth) (cmp : Val) : BitVec 64 :=
  match w with
  | .B8  => (cmp.as32.truncate 8).zeroExtend 64
  | .H16 => (cmp.as32.truncate 16).zeroExtend 64
  | .W32 => cmp.as32.zeroExtend 64
  | .X64 => cmp.as64

/-- Compute updated little-endian bytes for `Op.cas`. -/
@[expose, reducible] def encodeCasBytes (w : MemWidth) (oldBs : List (BitVec 8))
    (cmp newVal : Val) : List (BitVec 8) :=
  if decodeUnsigned64 w oldBs == casExpectedVal w cmp then encodeStoreVal w newVal else oldBs

/-- Decode `n` consecutive 64-bit (`q = false`, zero-extended) or 128-bit (`q = true`) vector
    values starting at byte offset `off` in `bs`. -/
@[expose] def decodeVecNAux (q : Bool) (bs : List (BitVec 8)) : Nat → Nat → List Val
  | 0, _ => []
  | k + 1, off =>
      let v : Val :=
        if q then .v128 (Arm64.word128OfBytesLE bs off)
        else .v128 ((Arm64.word64OfBytesLE bs off).zeroExtend 128)
      v :: decodeVecNAux q bs k (off + (if q then 16 else 8))

/-- Decode `n` consecutive vector chunks (`0..n-1`) from a contiguous little-endian byte slice `bs`. -/
@[expose] def decodeVecN (q : Bool) (n : Nat) (bs : List (BitVec 8)) : List Val :=
  decodeVecNAux q bs n 0

/-- Encode a list of `.v128` values into contiguous 8-byte (`q = false`) or 16-byte (`q = true`)
    little-endian byte chunks for `Op.storeVecN`. -/
@[expose] def encodeVecN (q : Bool) : List Val → List (BitVec 8)
  | [] => []
  | v :: rest =>
      (if q then leBytes128 v.as128 else leBytes64 (v.as128.truncate 64)) ++ encodeVecN q rest

theorem length_decodeVecNAux (q : Bool) (bs : List (BitVec 8)) :
    ∀ n off, (decodeVecNAux q bs n off).length = n
  | 0, _ => rfl
  | k + 1, off => by simp [decodeVecNAux, length_decodeVecNAux q bs k]

theorem length_decodeVecN (q : Bool) (n : Nat) (bs : List (BitVec 8)) :
    (decodeVecN q n bs).length = n :=
  length_decodeVecNAux q bs n 0

theorem length_encodeVecN (q : Bool) :
    ∀ vals : List Val, (encodeVecN q vals).length = vals.length * (if q then 16 else 8)
  | [] => by simp [encodeVecN]
  | v :: rest => by
      cases q <;> simp [encodeVecN, leBytes64, leBytes128, length_encodeVecN, Nat.add_mul] <;> omega

end VDec.IR
