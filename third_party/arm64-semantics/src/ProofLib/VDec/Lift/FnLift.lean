/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnLiftState

/-!
# Verified Function Lifter with Stack Frames, Spills, Callee-Saved Regs, & Calls (`VDec.Lift.FnLift`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Architecture**:
  - Lifts decoded `FnMachCFG` basic blocks into typed De Bruijn `LowIR` blocks under cutpoint
    `FnHints` and frame layout `FrameLayout`.
  - Direct `[sp|x29, #imm]` accesses resolve against private slots (zero IR ops); escaped
    `.entrySp` values materialize as `PureOp.allocaAddr` with zero IR access to private slots/pads.
  - Mid-block `.call26` (`BL`) emits `Op.call`, enforcing `i64` ABI boundaries, clobbering
    `x0..x18`, `x30`, `flags`, and preserving `x19..x29`, `sp`, and all private stack slots.
  - Per-block entry certificates (`FnBlockInHint`) verify symbolic invariants by equality on every
    edge, keeping `sp`-derived bases and saved callee registers off IR block parameter lists.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Carbon Carbon.ObjLink VDec.IR

/-! ## 4. Instruction Lifter (`liftFnInst`) -/

@[expose] def liftFnShiftImm (st : FnLiftState) (w : RegWidth) (sh : ShiftType) (amt : Nat)
    (rmId : Nat) (allowRor : Bool := false) : Option (Nat × FnLiftState) :=
  if sh == .ROR && !allowRor then none
  else if amt == 0 then some (rmId, st)
  else
    match w, sh with
    | .W64, .LSL => some (st.emit1 (.shl64Imm amt) rmId)
    | .W64, .LSR => some (st.emit1 (.lsr64Imm amt) rmId)
    | .W64, .ASR => some (st.emit1 (.asr64Imm amt) rmId)
    | .W64, .ROR =>
        let (kId, st1) := st.emit0 (.const64 (BitVec.ofNat 64 (amt % 64)))
        some (st1.emit2 .ror64 rmId kId)
    | .W32, .LSL => some (st.emit1 (.shl32Imm amt) rmId)
    | .W32, .LSR => some (st.emit1 (.lsr32Imm amt) rmId)
    | .W32, .ASR => some (st.emit1 (.asr32Imm amt) rmId)
    | .W32, .ROR =>
        let (kId, st1) := st.emit0 (.const32 (BitVec.ofNat 32 (amt % 32)))
        some (st1.emit2 .ror32 rmId kId)

@[expose] def liftFnAddrMode (lay : FrameLayout) (st : FnLiftState) (addr : AddrMode) :
    Option (Nat × Option (Reg × Nat) × FnLiftState) :=
  match addr with
  | .Offset rn imm | .UnscaledOffset rn imm =>
      let fallback : Option (Nat × Option (Reg × Nat) × FnLiftState) := do
        let (baseId, st1) ← st.readReg64 lay rn
        if imm == 0#64 then some (baseId, none, st1)
        else
          let (immId, st2) := st1.emit0 (.const64 imm)
          let (addrId, st3) := st2.emit2 .add64 baseId immId
          some (addrId, none, st3)
      match st.readRegSym rn with
      | some (.entrySp baseOff) =>
          let targetOff : Int := baseOff + imm.toInt
          let matTarget := materializeEntrySp lay st targetOff
          if imm != 0#64 && isSameEntrySpAlloca (materializeEntrySp lay st baseOff) matTarget then
            fallback
          else
            match matTarget with
            | some (addrId, st1) => some (addrId, none, st1)
            | none => fallback
      | _ => fallback
  | .PreIndex rn imm => do
      if rn == .sp then none
      let (baseId, st1) ← st.readReg64 lay rn
      let (immId, st2) := st1.emit0 (.const64 imm)
      let (addrId, st3) := st2.emit2 .add64 baseId immId
      some (addrId, some (rn, addrId), st3)
  | .PostIndex rn imm => do
      if rn == .sp then none
      let (baseId, st1) ← st.readReg64 lay rn
      let (immId, st2) := st1.emit0 (.const64 imm)
      let (wbId, st3) := st2.emit2 .add64 baseId immId
      some (baseId, some (rn, wbId), st3)
  | .RegOffset rn rm ext shiftAmt =>
      match ext with
      | .UXTX | .SXTX =>
          if decide (shiftAmt ≤ 4) then do
            let (baseId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let (offId, st3) := if shiftAmt == 0 then (rmId, st2) else st2.emit1 (.shl64Imm shiftAmt) rmId
            let (addrId, st4) := st3.emit2 .add64 baseId offId
            some (addrId, none, st4)
          else none
      | .UXTW =>
          if decide (shiftAmt ≤ 4) then do
            let (baseId, st1) ← st.readReg64 lay rn
            let (idx32Id, st2) ← st1.readReg32 rm
            let (idx64Id, st3) := st2.emit1 .zext32to64 idx32Id
            let (offId, st4) := if shiftAmt == 0 then (idx64Id, st3) else st3.emit1 (.shl64Imm shiftAmt) idx64Id
            let (addrId, st5) := st4.emit2 .add64 baseId offId
            some (addrId, none, st5)
          else none
      | .SXTW =>
          if decide (shiftAmt ≤ 4) then do
            let (baseId, st1) ← st.readReg64 lay rn
            let (idx32Id, st2) ← st1.readReg32 rm
            let (idx64Id, st3) := st2.emit1 .sext32to64 idx32Id
            let (offId, st4) := if shiftAmt == 0 then (idx64Id, st3) else st3.emit1 (.shl64Imm shiftAmt) idx64Id
            let (addrId, st5) := st4.emit2 .add64 baseId offId
            some (addrId, none, st5)
          else none
      | _ => none

/-- Read `argCount` ABI argument registers (`x0 .. x(argCount-1)`) as 64-bit SSA IDs
    (materializing undefined sparse argument holes via `.undef64`). -/
@[expose] def liftCallArgsAux (lay : FrameLayout) :
    Nat → Nat → FnLiftState → Option (List Nat × FnLiftState)
  | _, 0, st => some ([], st)
  | i, n + 1, st => do
      let (id, st1) ← st.readReg64OrUndef lay (.gpr (BitVec.ofNat 5 i))
      let (rest, st2) ← liftCallArgsAux lay (i + 1) n st1
      some (id :: rest, st2)

/-- Read an 8-byte private stack slot as a 64-bit `SymVal` (rejects `.ssa _ .i32` partial slots). -/
@[expose] def readPrivateSlot64 (st : FnLiftState) (slotId : Nat) : Option SymVal :=
  match (st.slots[slotId]?).join with
  | some (.ssa _ .i32) => none
  | opt => opt

/-- Read register `rt` as a 64-bit `SymVal` suitable for storing into an 8-byte private stack slot.
    Preserves existing 64-bit and symbolic values with zero IR ops, materializes `xzr` as
    `const64 0`, zero-extends `.i32` SSA values via `zext32to64`, and materializes undefined
    GPRs via `.undef64` so uninitialized store padding lifts cleanly. -/
@[expose] def readRegSymForSlot64 (st : FnLiftState) (rt : Reg) : Option (SymVal × FnLiftState) :=
  match rt with
  | .xzr =>
      let (zId, st1) := st.emit0 (.const64 0#64)
      some (.ssa zId .i64, st1)
  | _ =>
      match st.readRegSym rt with
      | some (.ssa id .i32) =>
          let (id64, st1) := st.emit1 .zext32to64 id
          some (.ssa id64 .i64, st1)
      | some sv => some (sv, st)
      | none =>
          match rt with
          | .gpr idx =>
              if decide (idx.toNat < 31) then
                let (uId, st1) := st.pushOp .undef64
                some (.ssa uId .i64, st1)
              else none
          | _ => none

/-- General (non-symbolic) lifting helper for `addSubImm`. -/
@[expose] def liftFnAddSubImmGen (lay : FrameLayout) (st : FnLiftState)
    (w : RegWidth) (op : AddSubOp) (rd rn : Reg) (imm12 : BitVec 12) (shift12 : Bool) :
    Option FnLiftState :=
  match w with
  | .W64 => do
      let imm64 : BitVec 64 := (imm12.zeroExtend 64) <<< (if shift12 then 12 else 0)
      let (rnId, st1) ← st.readReg64 lay rn
      let (immId, st2) := st1.emit0 (.const64 imm64)
      let (resId, st3) := st2.emit2 (match op with | .ADD | .ADDS => .add64 | .SUB | .SUBS => .sub64) rnId immId
      let st4 := match op with
        | .ADDS => let (fId, s) := st3.emit2 .addFlags64 rnId immId; { s with flags := some fId }
        | .SUBS => let (fId, s) := st3.emit2 .subFlags64 rnId immId; { s with flags := some fId }
        | .ADD | .SUB => st3
      st4.writeGpr rd (.ssa resId .i64)
  | .W32 => do
      let imm32 : BitVec 32 := (imm12.zeroExtend 32) <<< (if shift12 then 12 else 0)
      let (rnId, st1) ← st.readReg32 rn
      let (immId, st2) := st1.emit0 (.const32 imm32)
      let (resId, st3) := st2.emit2 (match op with | .ADD | .ADDS => .add32 | .SUB | .SUBS => .sub32) rnId immId
      let st4 := match op with
        | .ADDS => let (fId, s) := st3.emit2 .addFlags32 rnId immId; { s with flags := some fId }
        | .SUBS => let (fId, s) := st3.emit2 .subFlags32 rnId immId; { s with flags := some fId }
        | .ADD | .SUB => st3
      st4.writeGpr rd (.ssa resId .i32)

/-- General (non-symbolic) lifting helper for `addSubShift`. -/
@[expose] def liftFnAddSubShiftGen (lay : FrameLayout) (st : FnLiftState)
    (w : RegWidth) (op : AddSubOp) (rd rn rm : Reg) (sh : ShiftType) (amt : Nat) :
    Option FnLiftState :=
  match w with
  | .W64 => do
      let (rnId, st1) ← st.readReg64 lay rn
      let (rmId, st2) ← st1.readReg64 lay rm
      let (op2Id, st3) ← liftFnShiftImm st2 .W64 sh amt rmId
      let (resId, st4) := st3.emit2 (match op with | .ADD | .ADDS => .add64 | .SUB | .SUBS => .sub64) rnId op2Id
      let st5 := match op with
        | .ADDS => let (fId, s) := st4.emit2 .addFlags64 rnId op2Id; { s with flags := some fId }
        | .SUBS => let (fId, s) := st4.emit2 .subFlags64 rnId op2Id; { s with flags := some fId }
        | .ADD | .SUB => st4
      st5.writeGpr rd (.ssa resId .i64)
  | .W32 => do
      let (rnId, st1) ← st.readReg32 rn
      let (rmId, st2) ← st1.readReg32 rm
      let (op2Id, st3) ← liftFnShiftImm st2 .W32 sh amt rmId
      let (resId, st4) := st3.emit2 (match op with | .ADD | .ADDS => .add32 | .SUB | .SUBS => .sub32) rnId op2Id
      let st5 := match op with
        | .ADDS => let (fId, s) := st4.emit2 .addFlags32 rnId op2Id; { s with flags := some fId }
        | .SUBS => let (fId, s) := st4.emit2 .subFlags32 rnId op2Id; { s with flags := some fId }
        | .ADD | .SUB => st4
      st5.writeGpr rd (.ssa resId .i32)

/-- General (non-symbolic) lifting helper for `logicalShift`. -/
@[expose] def liftFnLogicalShiftGen (lay : FrameLayout) (st : FnLiftState)
    (w : RegWidth) (op : LogicalOp) (rd rn rm : Reg) (sh : ShiftType) (amt : Nat) :
    Option FnLiftState :=
  match w with
  | .W64 => do
      let (rnId, st1) ← st.readReg64 lay rn
      let (rmId, st2) ← st1.readReg64 lay rm
      let (op2Id, st3) ← liftFnShiftImm st2 .W64 sh amt rmId (allowRor := true)
      let pOp : Option PureOp := match op with
        | .AND | .ANDS => some .and64 | .ORR => some .or64 | .EOR => some .xor64
        | .BIC | .BICS => some .bic64 | .ORN => some .orn64 | .EON => some .eon64
      let op' ← pOp
      let (resId, st4) := st3.emit2 op' rnId op2Id
      let st5 := match op with
        | .ANDS => let (fId, s) := st4.emit2 .andFlags64 rnId op2Id; { s with flags := some fId }
        | .BICS =>
            let (notId, s1) := st4.emit1 .not64 op2Id
            let (fId, s2) := s1.emit2 .andFlags64 rnId notId
            { s2 with flags := some fId }
        | _ => st4
      st5.writeGpr rd (.ssa resId .i64)
  | .W32 => do
      let (rnId, st1) ← st.readReg32 rn
      let (rmId, st2) ← st1.readReg32 rm
      let (op2Id, st3) ← liftFnShiftImm st2 .W32 sh amt rmId (allowRor := true)
      let pOp : Option PureOp := match op with
        | .AND | .ANDS => some .and32 | .ORR => some .or32 | .EOR => some .xor32
        | .BIC | .BICS => some .bic32 | .ORN => some .orn32 | .EON => some .eon32
      let op' ← pOp
      let (resId, st4) := st3.emit2 op' rnId op2Id
      let st5 := match op with
        | .ANDS => let (fId, s) := st4.emit2 .andFlags32 rnId op2Id; { s with flags := some fId }
        | .BICS =>
            let (notId, s1) := st4.emit1 .not32 op2Id
            let (fId, s2) := s1.emit2 .andFlags32 rnId notId
            { s2 with flags := some fId }
        | _ => st4
      st5.writeGpr rd (.ssa resId .i32)

/-- General (non-private-slot) lifting helper for `ldr`. -/
@[expose] def liftFnLdrGen (lay : FrameLayout) (st : FnLiftState)
    (rw : RegWidth) (mw : MemWidth) (signed : Bool) (rt : Reg) (addr : AddrMode) :
    Option FnLiftState := do
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let out64 := rw == .W64
  let (valId, st2) := st1.pushOp (.load mw signed out64 (toDeBruijn st1.nextId addrId))
  let st3 ← match wb? with
    | none => some st2
    | some (wbReg, wbId) => if rt == wbReg then none else st2.writeGpr wbReg (.ssa wbId .i64)
  st3.writeGpr rt (.ssa valId (tyOfWidth rw))

/-- General (non-private-slot) lifting helper for `str`. -/
@[expose] def liftFnStrGen (lay : FrameLayout) (st : FnLiftState)
    (mw : MemWidth) (rt : Reg) (addr : AddrMode) :
    Option FnLiftState := do
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let (valId, st2) ← match mw with
    | .X64 => st1.readReg64OrUndef lay rt
    | _ => st1.readReg32OrUndef rt
  let st3 := st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))
  match wb? with
  | none => some st3
  | some (wbReg, wbId) => if rt == wbReg then none else st3.writeGpr wbReg (.ssa wbId .i64)

/-- General (non-private-slot) lifting helper for 64-bit `ldp` (with optional non-SP writeback). -/
@[expose] def liftFnLdpGen (lay : FrameLayout) (st : FnLiftState)
    (rt1 rt2 : Reg) (addr : AddrMode) : Option FnLiftState := do
  if rt1 == rt2 then none
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let (baseId, st2) := st1.pushPairOp (.loadPair64 (toDeBruijn st1.nextId addrId))
  let st3 ← match wb? with
    | none => some st2
    | some (wbReg, wbId) =>
        if rt1 == wbReg || rt2 == wbReg then none
        else st2.writeGpr wbReg (.ssa wbId .i64)
  let st4 ← st3.writeGpr rt1 (.ssa baseId .i64)
  st4.writeGpr rt2 (.ssa (baseId + 1) .i64)

/-- General (non-private-slot) lifting helper for 32-bit `ldp` (with optional non-SP writeback). -/
@[expose] def liftFnLdpGen32 (lay : FrameLayout) (st : FnLiftState)
    (rt1 rt2 : Reg) (addr : AddrMode) : Option FnLiftState := do
  if rt1 == rt2 then none
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let (w64Id, st2) := st1.pushOp (.load .X64 false true (toDeBruijn st1.nextId addrId))
  let (v1Id, st3) := st2.emit1 .trunc64to32 w64Id
  let (hiId, st4) := st3.emit1 (.lsr64Imm 32) w64Id
  let (v2Id, st5) := st4.emit1 .trunc64to32 hiId
  let st6 ← match wb? with
    | none => some st5
    | some (wbReg, wbId) =>
        if rt1 == wbReg || rt2 == wbReg then none
        else st5.writeGpr wbReg (.ssa wbId .i64)
  let st7 ← st6.writeGpr rt1 (.ssa v1Id .i32)
  st7.writeGpr rt2 (.ssa v2Id .i32)

/-- General (non-private-slot) lifting helper for `ldpsw` (signed 32-bit pair load into 64-bit regs,
    with optional non-SP writeback). -/
@[expose] def liftFnLdpGenSW (lay : FrameLayout) (st : FnLiftState)
    (rt1 rt2 : Reg) (addr : AddrMode) : Option FnLiftState := do
  if rt1 == rt2 then none
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let (w64Id, st2) := st1.pushOp (.load .X64 false true (toDeBruijn st1.nextId addrId))
  let (lo32Id, st3) := st2.emit1 .trunc64to32 w64Id
  let (v1Id, st4) := st3.emit1 .sext32to64 lo32Id
  let (hi64Id, st5) := st4.emit1 (.lsr64Imm 32) w64Id
  let (hi32Id, st6) := st5.emit1 .trunc64to32 hi64Id
  let (v2Id, st7) := st6.emit1 .sext32to64 hi32Id
  let st8 ← match wb? with
    | none => some st7
    | some (wbReg, wbId) =>
        if rt1 == wbReg || rt2 == wbReg then none
        else st7.writeGpr wbReg (.ssa wbId .i64)
  let st9 ← st8.writeGpr rt1 (.ssa v1Id .i64)
  st9.writeGpr rt2 (.ssa v2Id .i64)

/-- General (non-private-slot) lifting helper for 64-bit `stp` (with optional non-SP writeback). -/
@[expose] def liftFnStpGen (lay : FrameLayout) (st : FnLiftState)
    (rt1 rt2 : Reg) (addr : AddrMode) : Option FnLiftState := do
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let (v1Id, st2) ← st1.readReg64OrUndef lay rt1
  let (v2Id, st3) ← st2.readReg64OrUndef lay rt2
  let st4 := st3.pushEffect (.storePair64
    (toDeBruijn st3.nextId addrId) (toDeBruijn st3.nextId v1Id) (toDeBruijn st3.nextId v2Id))
  match wb? with
  | none => some st4
  | some (wbReg, wbId) => st4.writeGpr wbReg (.ssa wbId .i64)

/-- General (non-private-slot) lifting helper for 32-bit `stp` (with optional non-SP writeback). -/
@[expose] def liftFnStpGen32 (lay : FrameLayout) (st : FnLiftState)
    (rt1 rt2 : Reg) (addr : AddrMode) : Option FnLiftState := do
  let (v1Id, st1) ← st.readReg32OrUndef rt1
  let (v1_64Id, st2) := st1.emit1 .zext32to64 v1Id
  let (v2Id, st3) ← st2.readReg32OrUndef rt2
  let (v2_64Id, st4) := st3.emit1 .zext32to64 v2Id
  let (v2_hiId, st5) := st4.emit1 (.shl64Imm 32) v2_64Id
  let (packedId, st6) := st5.emit2 .or64 v1_64Id v2_hiId
  let (addrId, wb?, stA) ← liftFnAddrMode lay st6 addr
  let stB := stA.pushEffect (.store .X64 (toDeBruijn stA.nextId addrId) (toDeBruijn stA.nextId packedId))
  match wb? with
  | none => some stB
  | some (wbReg, wbId) => stB.writeGpr wbReg (.ssa wbId .i64)

/-- General lifting helper for `ldrSimd` (`Q128`, `D64`, `S32`, `H16`, `B8`). -/
@[expose] def liftFnLdrSimdGen (lay : FrameLayout) (st : FnLiftState)
    (sz : SimdMemSize) (vt : VReg) (addr : AddrMode) : Option FnLiftState := do
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let (valId, st2) := match sz with
    | .Q128 => st1.pushOp (.loadQ (toDeBruijn st1.nextId addrId))
    | .D64  => st1.pushOp (.loadD (toDeBruijn st1.nextId addrId))
    | .S32  =>
        let (xId, s) := st1.pushOp (.load .W32 false true (toDeBruijn st1.nextId addrId))
        s.emit1 .fmovDFrom64 xId
    | .H16  =>
        let (xId, s) := st1.pushOp (.load .H16 false true (toDeBruijn st1.nextId addrId))
        s.emit1 .fmovDFrom64 xId
    | .B8   =>
        let (xId, s) := st1.pushOp (.load .B8 false true (toDeBruijn st1.nextId addrId))
        s.emit1 .fmovDFrom64 xId
  let st3 ← match wb? with
    | none => some st2
    | some (wbReg, wbId) => st2.writeGpr wbReg (.ssa wbId .i64)
  st3.writeVreg vt valId

/-- General lifting helper for `strSimd` (`Q128`, `D64`, `S32`, `H16`, `B8`). -/
@[expose] def liftFnStrSimdGen (lay : FrameLayout) (st : FnLiftState)
    (sz : SimdMemSize) (vt : VReg) (addr : AddrMode) : Option FnLiftState := do
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let vnId ← st1.readVreg vt
  let st2 := match sz with
    | .Q128 => st1.pushEffect (.storeQ (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId vnId))
    | .D64  => st1.pushEffect (.storeD (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId vnId))
    | .S32  =>
        let (xId, s) := st1.emit1 .fmov64FromD vnId
        s.pushEffect (.store .W32 (toDeBruijn s.nextId addrId) (toDeBruijn s.nextId xId))
    | .H16  =>
        let (xId, s) := st1.emit1 .fmov64FromD vnId
        s.pushEffect (.store .H16 (toDeBruijn s.nextId addrId) (toDeBruijn s.nextId xId))
    | .B8   =>
        let (xId, s) := st1.emit1 .fmov64FromD vnId
        s.pushEffect (.store .B8 (toDeBruijn s.nextId addrId) (toDeBruijn s.nextId xId))
  match wb? with
  | none => some st2
  | some (wbReg, wbId) => st2.writeGpr wbReg (.ssa wbId .i64)

/-- General lifting helper for `ldpSimd` (`Q128`, `D64`, `S32`, with optional non-SP writeback). -/
@[expose] def liftFnLdpSimdGen (lay : FrameLayout) (st : FnLiftState)
    (sz : SimdMemSize) (vt1 vt2 : VReg) (addr : AddrMode) : Option FnLiftState := do
  if vt1 == vt2 then none
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let (v1Id, v2Id, st2) ← match sz with
    | .Q128 =>
        let (baseId, s) := st1.pushPairOp (.loadPairQ (toDeBruijn st1.nextId addrId))
        some (baseId, baseId + 1, s)
    | .D64 =>
        let (baseId, s1) := st1.pushPairOp (.loadPair64 (toDeBruijn st1.nextId addrId))
        let (v1Id, s2) := s1.emit1 .fmovDFrom64 baseId
        let (v2Id, s3) := s2.emit1 .fmovDFrom64 (baseId + 1)
        some (v1Id, v2Id, s3)
    | .S32 =>
        let (w64Id, s1) := st1.pushOp (.load .X64 false true (toDeBruijn st1.nextId addrId))
        let (lo32Id, s2) := s1.emit1 .trunc64to32 w64Id
        let (lo64Id, s3) := s2.emit1 .zext32to64 lo32Id
        let (v1Id, s4) := s3.emit1 .fmovDFrom64 lo64Id
        let (hi64Id, s5) := s4.emit1 (.lsr64Imm 32) w64Id
        let (v2Id, s6) := s5.emit1 .fmovDFrom64 hi64Id
        some (v1Id, v2Id, s6)
    | .B8 | .H16 => none
  let st3 ← match wb? with
    | none => some st2
    | some (wbReg, wbId) => st2.writeGpr wbReg (.ssa wbId .i64)
  let st4 ← st3.writeVreg vt1 v1Id
  st4.writeVreg vt2 v2Id

/-- General lifting helper for `stpSimd` (`Q128`, `D64`, `S32`, with optional non-SP writeback). -/
@[expose] def liftFnStpSimdGen (lay : FrameLayout) (st : FnLiftState)
    (sz : SimdMemSize) (vt1 vt2 : VReg) (addr : AddrMode) : Option FnLiftState := do
  let (addrId, wb?, st1) ← liftFnAddrMode lay st addr
  let v1Id ← st1.readVreg vt1
  let v2Id ← st1.readVreg vt2
  let st2 ← match sz with
    | .Q128 =>
        some (st1.pushEffect (.storePairQ
          (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId v1Id) (toDeBruijn st1.nextId v2Id)))
    | .D64 =>
        let (x1Id, s1) := st1.emit1 .fmov64FromD v1Id
        let (x2Id, s2) := s1.emit1 .fmov64FromD v2Id
        some (s2.pushEffect (.storePair64
          (toDeBruijn s2.nextId addrId) (toDeBruijn s2.nextId x1Id) (toDeBruijn s2.nextId x2Id)))
    | .S32 =>
        let (x1Id, s1) := st1.emit1 .fmov64FromD v1Id
        let (w1Id, s2) := s1.emit1 .trunc64to32 x1Id
        let (lo64Id, s3) := s2.emit1 .zext32to64 w1Id
        let (x2Id, s4) := s3.emit1 .fmov64FromD v2Id
        let (hi64Id, s5) := s4.emit1 (.shl64Imm 32) x2Id
        let (packedId, s6) := s5.emit2 .or64 lo64Id hi64Id
        some (s6.pushEffect (.store .X64 (toDeBruijn s6.nextId addrId) (toDeBruijn s6.nextId packedId)))
    | .B8 | .H16 => none
  match wb? with
  | none => some st2
  | some (wbReg, wbId) => st2.writeGpr wbReg (.ssa wbId .i64)

/-- Lift the extended-register operand `extendVal .W64 rm ext shiftAmt` (`shiftAmt ≤ 4`). -/
@[expose] def liftFnExtend64 (lay : FrameLayout) (st : FnLiftState) (rm : Reg)
    (ext : ExtendType) (shiftAmt : Nat) : Option (Nat × FnLiftState) := do
  let (extId, st2) ← match ext with
    | .UXTW => do let (rm32, s1) ← st.readReg32 rm; some (s1.emit1 .zext32to64 rm32)
    | .SXTW => do let (rm32, s1) ← st.readReg32 rm; some (s1.emit1 .sext32to64 rm32)
    | .UXTB => do let (rm64, s1) ← st.readReg64 lay rm; some (s1.emit1 .zext8to64 rm64)
    | .UXTH => do let (rm64, s1) ← st.readReg64 lay rm; some (s1.emit1 .zext16to64 rm64)
    | .SXTB => do let (rm64, s1) ← st.readReg64 lay rm; some (s1.emit1 .sext8to64 rm64)
    | .SXTH => do let (rm64, s1) ← st.readReg64 lay rm; some (s1.emit1 .sext16to64 rm64)
    | .UXTX | .SXTX => st.readReg64 lay rm
  let (offId, st3) := if shiftAmt == 0 then (extId, st2) else st2.emit1 (.shl64Imm shiftAmt) extId
  some (offId, st3)

/-- Lift the extended-register operand `(extendVal .W32 rm ext shiftAmt).truncate 32` (`shiftAmt ≤ 4`). -/
@[expose] def liftFnExtend32 (st : FnLiftState) (rm : Reg)
    (ext : ExtendType) (shiftAmt : Nat) : Option (Nat × FnLiftState) := do
  let (rmId, st1) ← st.readReg32 rm
  let (extId, st2) := match ext with
    | .UXTB => st1.emit1 .zext8to32 rmId
    | .UXTH => st1.emit1 .zext16to32 rmId
    | .SXTB => st1.emit1 .sext8to32 rmId
    | .SXTH => st1.emit1 .sext16to32 rmId
    | .UXTW | .UXTX | .SXTW | .SXTX => (rmId, st1)
  let (offId, st3) := if shiftAmt == 0 then (extId, st2) else st2.emit1 (.shl32Imm shiftAmt) extId
  some (offId, st3)

/-- General (non-symbolic) lifting helper for `addSubExt` (caller checks `shiftAmt ≤ 4`). -/
@[expose] def liftFnAddSubExtGen (lay : FrameLayout) (st : FnLiftState)
    (w : RegWidth) (op : AddSubOp) (rd rn rm : Reg) (ext : ExtendType) (shiftAmt : Nat) :
    Option FnLiftState :=
  match w with
  | .W64 => do
      let (rnId, st1) ← st.readReg64 lay rn
      let (offId, st2) ← liftFnExtend64 lay st1 rm ext shiftAmt
      let (resId, st3) := st2.emit2 (match op with | .ADD | .ADDS => .add64 | .SUB | .SUBS => .sub64) rnId offId
      let st4 := match op with
        | .ADDS => let (fId, s) := st3.emit2 .addFlags64 rnId offId; { s with flags := some fId }
        | .SUBS => let (fId, s) := st3.emit2 .subFlags64 rnId offId; { s with flags := some fId }
        | .ADD | .SUB => st3
      st4.writeGpr rd (.ssa resId .i64)
  | .W32 => do
      let (rnId, st1) ← st.readReg32 rn
      let (offId, st2) ← liftFnExtend32 st1 rm ext shiftAmt
      let (resId, st3) := st2.emit2 (match op with | .ADD | .ADDS => .add32 | .SUB | .SUBS => .sub32) rnId offId
      let st4 := match op with
        | .ADDS => let (fId, s) := st3.emit2 .addFlags32 rnId offId; { s with flags := some fId }
        | .SUBS => let (fId, s) := st3.emit2 .subFlags32 rnId offId; { s with flags := some fId }
        | .ADD | .SUB => st3
      st4.writeGpr rd (.ssa resId .i32)

/-- Decode pure AdvSIMD non-RMW modified immediate (`immh == 0`, `!opc[0]`) into a 128-bit constant
    (`MOVI`, `MVNI`, and vector `FMOV`). -/
@[expose] def evalSimdMoviImm? (q op : Bool) (immh : BitVec 4) (immb : BitVec 3) (opc : BitVec 5)
    (rn : VReg) : Option (BitVec 128) :=
  if immh != 0#4 || opc.getLsbD 0 then none
  else
    let imm8 : BitVec 8 := immb ++ rn
    let cmode := opc.extractLsb' 1 4
    let expand (d64 : BitVec 64) : BitVec 128 :=
      if q then d64 ++ d64 else d64.zeroExtend 128
    if !op && cmode == 0b1110#4 then
      some (expand (imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8 ++ imm8))
    else if op && cmode == 0b1110#4 then
      let b (i : Nat) : BitVec 8 := if imm8.getLsbD i then 0xff#8 else 0x00#8
      some (expand (b 7 ++ b 6 ++ b 5 ++ b 4 ++ b 3 ++ b 2 ++ b 1 ++ b 0))
    else if !op && (cmode &&& 0b1001#4) == 0b0000#4 then
      let sh := (cmode.extractLsb' 1 2).toNat * 8
      let w32 : BitVec 32 := (imm8.zeroExtend 32) <<< sh
      some (expand (w32 ++ w32))
    else if !op && (cmode &&& 0b1101#4) == 0b1000#4 then
      let sh := (cmode.extractLsb' 1 1).toNat * 8
      let h16 : BitVec 16 := (imm8.zeroExtend 16) <<< sh
      some (expand (h16 ++ h16 ++ h16 ++ h16))
    else if !op && ((cmode &&& 0b1110#4) == 0b1100#4 || cmode == 0b1111#4) then
      some (expand (Arm64.advSimdExpandImm op cmode imm8))
    else if op && ((cmode &&& 0b1001#4) == 0b0000#4 || (cmode &&& 0b1101#4) == 0b1000#4 ||
        (cmode &&& 0b1110#4) == 0b1100#4) then
      some (expand (~~~(Arm64.advSimdExpandImm op cmode imm8)))
    else if op && cmode == 0b1111#4 && q then
      some (expand (Arm64.advSimdExpandImm op cmode imm8))
    else none

/-- Push a pure `LowIR` op taking an arbitrary list of SSA value IDs. -/
@[expose] def emitMany (st : FnLiftState) (op : PureOp) (ids : List Nat) : Nat × FnLiftState :=
  st.pushOp (.pure op (ids.map (toDeBruijn st.nextId)))

/-- Lift the base address and optional post-index writeback for AdvSIMD structure loads/stores
    (`LD1`/`ST1`/`LD2`–`LD4`/`ST2`–`ST4`/`LD1R`/`LD4R`). Rejects `rn == .sp` on post-index. -/
@[expose] def liftFnSimdMemAddr (lay : FrameLayout) (st : FnLiftState)
    (rn : Reg) (postIdx : Bool) (rm : VReg) (stepBytes : Nat) :
    Option (Nat × Option (Reg × Nat) × FnLiftState) :=
  if postIdx && rn == .sp then none
  else do
    let (baseId, st1) ← st.readReg64 lay rn
    if !postIdx then
      some (baseId, none, st1)
    else
      let (incId, st2) ←
        if rm == 31#5 then
          some (st1.emit0 (.const64 (BitVec.ofNat 64 stepBytes)))
        else
          st1.readReg64 lay (Reg.fromZRBits rm)
      let (wbId, st3) := st2.emit2 .add64 baseId incId
      some (baseId, some (rn, wbId), st3)

/-- Apply an optional post-index GPR writeback to `FnLiftState`. -/
@[expose] def applyWbOpt (st : FnLiftState) (wb? : Option (Reg × Nat)) : Option FnLiftState :=
  match wb? with
  | none => some st
  | some (wbReg, wbId) => st.writeGpr wbReg (.ssa wbId .i64)

/-- General lifting helper for AdvSIMD `LD1`/`ST1` multiple-structure transfers (`nregs ∈ 1..4`). -/
@[expose] def liftFnSimdLdSt1Multi (lay : FrameLayout) (st : FnLiftState)
    (isLoad q : Bool) (nregs : Nat) (rn : Reg) (postIdx : Bool) (rm vt : VReg) :
    Option FnLiftState :=
  if !(nregs == 1 || nregs == 2 || nregs == 3 || nregs == 4) then none
  else do
    let elemBytes := if q then 16 else 8
    let total := nregs * elemBytes
    let (addrId, wb?, st1) ← liftFnSimdMemAddr lay st rn postIdx rm total
    if isLoad then
      let (baseId, st2) := st1.pushCallOp (.loadVecN q nregs (toDeBruijn st1.nextId addrId)) nregs
      let st3 ← applyWbOpt st2 wb?
      match nregs with
      | 1 => st3.writeVreg vt baseId
      | 2 => do
          let s1 ← st3.writeVreg vt baseId
          s1.writeVreg (vt + 1#5) (baseId + 1)
      | 3 => do
          let s1 ← st3.writeVreg vt baseId
          let s2 ← s1.writeVreg (vt + 1#5) (baseId + 1)
          s2.writeVreg (vt + 2#5) (baseId + 2)
      | _ => do
          let s1 ← st3.writeVreg vt baseId
          let s2 ← s1.writeVreg (vt + 1#5) (baseId + 1)
          let s3 ← s2.writeVreg (vt + 2#5) (baseId + 2)
          s3.writeVreg (vt + 3#5) (baseId + 3)
    else
      let vIds ← match nregs with
        | 1 => do let v0 ← st1.readVreg vt; some [v0]
        | 2 => do let v0 ← st1.readVreg vt; let v1 ← st1.readVreg (vt + 1#5); some [v0, v1]
        | 3 => do
            let v0 ← st1.readVreg vt; let v1 ← st1.readVreg (vt + 1#5)
            let v2 ← st1.readVreg (vt + 2#5); some [v0, v1, v2]
        | _ => do
            let v0 ← st1.readVreg vt; let v1 ← st1.readVreg (vt + 1#5)
            let v2 ← st1.readVreg (vt + 2#5); let v3 ← st1.readVreg (vt + 3#5)
            some [v0, v1, v2, v3]
      let st2 := st1.pushEffect (.storeVecN q (toDeBruijn st1.nextId addrId)
        (vIds.map (toDeBruijn st1.nextId)))
      applyWbOpt st2 wb?

/-- General lifting helper for AdvSIMD `LD2`–`LD4`/`ST2`–`ST4` interleaved transfers (`selem ∈ 2..4`). -/
@[expose] def liftFnSimdLdStMulti (lay : FrameLayout) (st : FnLiftState)
    (isLoad q : Bool) (size : BitVec 2) (selem : Nat) (rn : Reg) (postIdx : Bool)
    (rm vt : VReg) : Option FnLiftState :=
  if (size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4) then none
  else do
    let elemBytes := if q then 16 else 8
    let total := selem * elemBytes
    let (addrId, wb?, st1) ← liftFnSimdMemAddr lay st rn postIdx rm total
    if isLoad then
      let (baseId, st2) := st1.pushCallOp (.loadVecN q selem (toDeBruijn st1.nextId addrId)) selem
      let rawIds : List Nat := match selem with
        | 2 => [baseId, baseId + 1]
        | 3 => [baseId, baseId + 1, baseId + 2]
        | _ => [baseId, baseId + 1, baseId + 2, baseId + 3]
      let (outIds, st3) := match selem with
        | 2 =>
            let (r0, s0) := emitMany st2 (.simdDeinterleave q size 2 0) rawIds
            let (r1, s1) := emitMany s0 (.simdDeinterleave q size 2 1) rawIds
            ([r0, r1], s1)
        | 3 =>
            let (r0, s0) := emitMany st2 (.simdDeinterleave q size 3 0) rawIds
            let (r1, s1) := emitMany s0 (.simdDeinterleave q size 3 1) rawIds
            let (r2, s2) := emitMany s1 (.simdDeinterleave q size 3 2) rawIds
            ([r0, r1, r2], s2)
        | _ =>
            let (r0, s0) := emitMany st2 (.simdDeinterleave q size 4 0) rawIds
            let (r1, s1) := emitMany s0 (.simdDeinterleave q size 4 1) rawIds
            let (r2, s2) := emitMany s1 (.simdDeinterleave q size 4 2) rawIds
            let (r3, s3) := emitMany s2 (.simdDeinterleave q size 4 3) rawIds
            ([r0, r1, r2, r3], s3)
      let st4 ← applyWbOpt st3 wb?
      match outIds with
      | [r0, r1] => do
          let s1 ← st4.writeVreg vt r0
          s1.writeVreg (vt + 1#5) r1
      | [r0, r1, r2] => do
          let s1 ← st4.writeVreg vt r0
          let s2 ← s1.writeVreg (vt + 1#5) r1
          s2.writeVreg (vt + 2#5) r2
      | [r0, r1, r2, r3] => do
          let s1 ← st4.writeVreg vt r0
          let s2 ← s1.writeVreg (vt + 1#5) r1
          let s3 ← s2.writeVreg (vt + 2#5) r2
          s3.writeVreg (vt + 3#5) r3
      | _ => none
    else
      let vIds ← match selem with
        | 2 => do let v0 ← st1.readVreg vt; let v1 ← st1.readVreg (vt + 1#5); some [v0, v1]
        | 3 => do
            let v0 ← st1.readVreg vt; let v1 ← st1.readVreg (vt + 1#5)
            let v2 ← st1.readVreg (vt + 2#5); some [v0, v1, v2]
        | _ => do
            let v0 ← st1.readVreg vt; let v1 ← st1.readVreg (vt + 1#5)
            let v2 ← st1.readVreg (vt + 2#5); let v3 ← st1.readVreg (vt + 3#5)
            some [v0, v1, v2, v3]
      let (chunkIds, st2) := match selem with
        | 2 =>
            let (c0, s0) := emitMany st1 (.simdInterleave q size 2 0) vIds
            let (c1, s1) := emitMany s0 (.simdInterleave q size 2 1) vIds
            ([c0, c1], s1)
        | 3 =>
            let (c0, s0) := emitMany st1 (.simdInterleave q size 3 0) vIds
            let (c1, s1) := emitMany s0 (.simdInterleave q size 3 1) vIds
            let (c2, s2) := emitMany s1 (.simdInterleave q size 3 2) vIds
            ([c0, c1, c2], s2)
        | _ =>
            let (c0, s0) := emitMany st1 (.simdInterleave q size 4 0) vIds
            let (c1, s1) := emitMany s0 (.simdInterleave q size 4 1) vIds
            let (c2, s2) := emitMany s1 (.simdInterleave q size 4 2) vIds
            let (c3, s3) := emitMany s2 (.simdInterleave q size 4 3) vIds
            ([c0, c1, c2, c3], s3)
      let st3 := st2.pushEffect (.storeVecN q (toDeBruijn st2.nextId addrId)
        (chunkIds.map (toDeBruijn st2.nextId)))
      applyWbOpt st3 wb?

/-- General lifting helper for AdvSIMD `LD1R` load-and-replicate. -/
@[expose] def liftFnSimdLd1r (lay : FrameLayout) (st : FnLiftState)
    (q : Bool) (size : BitVec 2) (rn : Reg) (postIdx : Bool) (rm vt : VReg) :
    Option FnLiftState := do
  let msz := MemWidth.ofBits size
  let (addrId, wb?, st1) ← liftFnSimdMemAddr lay st rn postIdx rm msz.bytes
  let (elemId, st2) := st1.pushOp (.load msz false true (toDeBruijn st1.nextId addrId))
  let (resId, st3) := st2.emit1 (.simdReplicate q msz) elemId
  let st4 ← applyWbOpt st3 wb?
  st4.writeVreg vt resId

/-- General lifting helper for AdvSIMD `LD4R` 4-element load-and-replicate. -/
@[expose] def liftFnSimdLd4r (lay : FrameLayout) (st : FnLiftState)
    (q : Bool) (size : BitVec 2) (rn : Reg) (postIdx : Bool) (rm vt : VReg) :
    Option FnLiftState := do
  let msz := MemWidth.ofBits size
  let total := 4 * msz.bytes
  let (addrId, wb?, st1) ← liftFnSimdMemAddr lay st rn postIdx rm total
  let (rawIds, st2) := match size with
    | 0#2 =>
        let (r0, s) := st1.pushOp (.load .W32 false false (toDeBruijn st1.nextId addrId))
        ([r0], s)
    | 1#2 =>
        let (r0, s) := st1.pushOp (.load .X64 false true (toDeBruijn st1.nextId addrId))
        ([r0], s)
    | 2#2 =>
        let (r0, s) := st1.pushOp (.loadQ (toDeBruijn st1.nextId addrId))
        ([r0], s)
    | _ =>
        let (baseId, s) := st1.pushPairOp (.loadPairQ (toDeBruijn st1.nextId addrId))
        ([baseId, baseId + 1], s)
  let (v0Id, s0) := emitMany st2 (.simdLd4rLane q size 0) rawIds
  let (v1Id, s1) := emitMany s0 (.simdLd4rLane q size 1) rawIds
  let (v2Id, s2) := emitMany s1 (.simdLd4rLane q size 2) rawIds
  let (v3Id, s3) := emitMany s2 (.simdLd4rLane q size 3) rawIds
  let st4 ← applyWbOpt s3 wb?
  let s4 ← st4.writeVreg vt v0Id
  let s5 ← s4.writeVreg (vt + 1#5) v1Id
  let s6 ← s5.writeVreg (vt + 2#5) v2Id
  s6.writeVreg (vt + 3#5) v3Id

/-- General lifting helper for AdvSIMD single-structure `LD1`/`ST1` (including `st1SinglePost`). -/
@[expose] def liftFnSimdLdSt1Single (lay : FrameLayout) (st : FnLiftState)
    (isLoad q postIdx : Bool) (rm : VReg) (opcode : BitVec 3) (sBit : Bool)
    (size : BitVec 2) (rn : Reg) (vt : VReg) : Option FnLiftState :=
  if !Arm64.validSimdLdSt1Single opcode sBit size then none
  else do
    let msz := simdLdSt1SingleMemWidth opcode size
    let idx := Arm64.simdLdSt1SingleLaneIdx q opcode sBit size
    let esize := msz.bytes
    let (addrId, wb?, st1) ← liftFnSimdMemAddr lay st rn postIdx rm esize
    if isLoad then
      let oldV ← st1.readVreg vt
      let (elemId, st2) := st1.pushOp (.load msz false true (toDeBruijn st1.nextId addrId))
      let (resId, st3) := st2.emit2 (.simdSetLane esize idx) oldV elemId
      let st4 ← applyWbOpt st3 wb?
      st4.writeVreg vt resId
    else
      let vId ← st1.readVreg vt
      let (elemId, st2) := st1.emit1 (.simdGetLane esize idx) vId
      let st3 := st2.pushEffect (.store msz (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId elemId))
      applyWbOpt st3 wb?

/-- Whether scaled `:lo12:` relocation kind `k` matches memory access width `mw`. -/
@[expose] def mwMatchesLdstLo12 : Arm64.Obj.RelocKind → MemWidth → Bool
  | .ldst64Lo12, .X64 => true
  | .ldst32Lo12, .W32 => true
  | .ldst16Lo12, .H16 => true
  | .ldst8Lo12,  .B8  => true
  | _, _ => false

/-- Lifting helper for atomic/ordered/exclusive loads (`LDAR*`, `LDXR*`, `LDAPR*`). -/
@[expose] def liftFnLoadAtomic (lay : FrameLayout) (st : FnLiftState)
    (w : MemWidth) (rn rt : Reg) : Option FnLiftState := do
  let (addrId, st1) ← st.readReg64 lay rn
  let out64 := w == .X64
  let (valId, st2) := st1.pushOp (.loadAtomic w out64 (toDeBruijn st1.nextId addrId))
  st2.writeGpr rt (.ssa valId (if out64 then .i64 else .i32))

/-- Lifting helper for store-release (`STLR*`). -/
@[expose] def liftFnStoreAtomic (lay : FrameLayout) (st : FnLiftState)
    (w : MemWidth) (rn rt : Reg) : Option FnLiftState := do
  let (addrId, st1) ← st.readReg64 lay rn
  let (valId, st2) ← match w with
    | .X64 => st1.readReg64 lay rt
    | _ => st1.readReg32 rt
  some (st2.pushEffect (.storeAtomic w (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))

/-- Lifting helper for LSE atomic read-modify-write (`LDADD*`, `SWP*`, `LDCLR*`, `LDSET*`, ...). -/
@[expose] def liftFnAtomicRmw (lay : FrameLayout) (st : FnLiftState)
    (op : AtomicOp) (w : MemWidth) (rs rn rt : Reg) : Option FnLiftState := do
  let (addrId, st1) ← st.readReg64 lay rn
  let (valId, st2) ← match w with
    | .X64 => st1.readReg64 lay rs
    | _ => st1.readReg32 rs
  let out64 := w == .X64
  let (oldId, st3) := st2.pushOp (.atomicRmw op w out64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))
  st3.writeGpr rt (.ssa oldId (if out64 then .i64 else .i32))

/-- Lifting helper for LSE compare-and-swap (`CAS*`). -/
@[expose] def liftFnCas (lay : FrameLayout) (st : FnLiftState)
    (w : MemWidth) (rs rn rt : Reg) : Option FnLiftState := do
  let (addrId, st1) ← st.readReg64 lay rn
  let (cmpId, st2) ← match w with
    | .X64 => st1.readReg64 lay rs
    | _ => st1.readReg32 rs
  let (newId, st3) ← match w with
    | .X64 => st2.readReg64 lay rt
    | _ => st2.readReg32 rt
  let out64 := w == .X64
  let (oldId, st4) := st3.pushOp (.cas w out64 (toDeBruijn st3.nextId addrId)
    (toDeBruijn st3.nextId cmpId) (toDeBruijn st3.nextId newId))
  st4.writeGpr rs (.ssa oldId (if out64 then .i64 else .i32))

/-- Lifting helper for store-exclusive (`STXR*`, `STLXR*`). -/
@[expose] def liftFnStxr (lay : FrameLayout) (st : FnLiftState)
    (w : MemWidth) (ws rn rt : Reg) : Option FnLiftState := do
  let (addrId, st1) ← st.readReg64 lay rn
  let (valId, st2) ← match w with
    | .X64 => st1.readReg64 lay rt
    | _ => st1.readReg32 rt
  let (statusId, st3) := st2.pushOp (.stxr w (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))
  st3.writeGpr ws (.ssa statusId .i32)

/-- Lift one guard-page probe store `str xzr, [sp]` at `probeOff` inside a stack-probe loop:
    private slots and `.pad` regions require zero IR ops (forgetting any slot value to uninit),
    while probes landing inside an escaped `alloca` emit a 64-bit zero store to that alloca. -/
@[expose] def liftStackProbeStep (lay : FrameLayout) (st : FnLiftState) (probeOff : Int) :
    Option FnLiftState :=
  if !(decide (-(Int.ofNat lay.frameSize) ≤ probeOff) && decide (probeOff ≤ 0) &&
       (probeOff % 16 == 0)) then none
  else
    let st0 : FnLiftState := { st with spOff := probeOff }
    match resolveDirectPrivateSlot lay .sp st0 0#64 8 with
    | some slotId => st0.setLoc (.slot slotId) none
    | none =>
        let relOff : Nat := (Int.ofNat lay.frameSize + probeOff).toNat
        if lay.isInPad relOff 8 then
          some st0
        else do
          let (addrId, st1) ← materializeEntrySp lay st probeOff
          let (zeroId, st2) := st1.emit0 (.const64 0#64)
          let st3 := st2.pushEffect (.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId zeroId))
          some { st3 with spOff := probeOff }

/-- Unroll `k` iterations of a multi-page stack-probe loop (`sp -= stepBytes; str xzr, [sp]`)
    and clear dead CPU flags produced by `cmp sp, x_lim`. -/
@[expose] def liftStackProbeLoopAux (lay : FrameLayout) (stepBytes : Nat) :
    Nat → FnLiftState → Option FnLiftState
  | 0, st => some { st with flags := none }
  | k + 1, st => do
      let st1 ← liftStackProbeStep lay st (st.spOff - Int.ofNat stepBytes)
      liftStackProbeLoopAux lay stepBytes k st1

/-- Lift a single `FnMachInst` (including `.call26`, symbolic `sp` adjustments, private slot
    `str`/`ldr`/`stp`/`ldp`, standalone/paired `ADRP`/`:lo12:` addressing, and general ALU/memory). -/
@[expose] def liftFnInst (lay : FrameLayout) (st : FnLiftState) (mi : FnMachInst)
    (flavor : Carbon.AbiFlavor := .sysv) : Option FnLiftState :=
  match mi.reloc with
  | .call26 symId _ argCount retCount preserveDMask _ => do
      -- Require full 16-aligned frame allocated before calling a callee.
      if st.spOff != -(Int.ofNat lay.frameSize) then none
      let (argIds, st1) ← liftCallArgsAux lay 0 argCount st
      let argDbs := argIds.map (toDeBruijn st1.nextId)
      let (retBase, st2) := st1.pushCall symId argDbs retCount
      let st3 := st2.clobberForCall flavor preserveDMask
      match retCount with
      | 0 => some st3
      | 1 => st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
      | 2 => do
          let st4 ← st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
          st4.writeGpr (.gpr 1#5) (.ssa (retBase + 1) .i64)
      | _ => none
  | .call26Sret symId _ argCount retCount preserveDMask _ => do
      -- Require full 16-aligned frame allocated before calling an sret callee.
      if st.spOff != -(Int.ofNat lay.frameSize) then none
      let (x8Id, st0) ← st.readReg64 lay (.gpr 8#5)
      let (argIds, st1) ← liftCallArgsAux lay 0 argCount st0
      let argDbs := (x8Id :: argIds).map (toDeBruijn st1.nextId)
      let (retBase, st2) := st1.pushCall symId argDbs retCount
      let st3 := st2.clobberForCall flavor preserveDMask
      match retCount with
      | 0 => some st3
      | 1 => st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
      | 2 => do
          let st4 ← st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
          st4.writeGpr (.gpr 1#5) (.ssa (retBase + 1) .i64)
      | _ => none
  | .jump26 _ _ _ _ | .jump26Sret _ _ _ _ | .selfTailCall _ _ _ => none
  | .adrpAdd symId _ addend rd =>
      let (valId, st1) := st.emit0 (.symAddr symId addend)
      st1.writeGpr rd (.ssa valId .i64)
  | .adrpPage symId target addend rd =>
      if rd != .sp && rd != .xzr then
        st.writeGpr rd (.symPage symId target addend)
      else none
  | .addLo12 symId target addend rd rn =>
      if rd != .sp && rd != .xzr && rn != .sp && rn != .xzr &&
          st.readGpr rn == some (.symPage symId target addend) then
        let (valId, st1) := st.emit0 (.symAddr symId addend)
        st1.writeGpr rd (.ssa valId .i64)
      else none
  | .gotPair symId _ rd =>
      let (valId, st1) := st.emit0 (.symAddr symId 0)
      st1.writeGpr rd (.ssa valId .i64)
  | .adrGotPage symId target rd =>
      if rd != .sp && rd != .xzr then
        st.writeGpr rd (.gotPage symId target)
      else none
  | .ld64GotLo12 symId target rt rn =>
      if rt != .sp && rt != .xzr && rn != .sp && rn != .xzr &&
          st.readGpr rn == some (.gotPage symId target) then
        let (valId, st1) := st.emit0 (.symAddr symId 0)
        st1.writeGpr rt (.ssa valId .i64)
      else none
  | .ldstLo12 symId target addend kind =>
      match mi.inst with
      | .ldr rw mw signed rt (.Offset rn 0#64) =>
          if mwMatchesLdstLo12 kind mw && rn != .sp && rn != .xzr &&
              st.readGpr rn == some (.symPage symId target addend) then
            let (addrId, st1) := st.emit0 (.symAddr symId addend)
            let out64 := rw == .W64
            let (valId, st2) := st1.pushOp (.load mw signed out64 (toDeBruijn st1.nextId addrId))
            st2.writeGpr rt (.ssa valId (tyOfWidth rw))
          else none
      | .str mw rt (.Offset rn 0#64) =>
          if mwMatchesLdstLo12 kind mw && rn != .sp && rn != .xzr &&
              st.readGpr rn == some (.symPage symId target addend) then do
            let (addrId, st1) := st.emit0 (.symAddr symId addend)
            let (valId, st2) ← match mw with
              | .X64 => st1.readReg64 lay rt
              | _ => st1.readReg32 rt
            some (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))
          else none
      | .ldrSimd .Q128 vt (.Offset rn 0#64) =>
          if kind == .ldst128Lo12 && rn != .sp && rn != .xzr &&
              st.readGpr rn == some (.symPage symId target addend) then
            let (addrId, st1) := st.emit0 (.symAddr symId addend)
            let (valId, st2) := st1.pushOp (.loadQ (toDeBruijn st1.nextId addrId))
            st2.writeVreg vt valId
          else none
      | .ldrSimd .D64 vt (.Offset rn 0#64) =>
          if kind == .ldst64Lo12 && rn != .sp && rn != .xzr &&
              st.readGpr rn == some (.symPage symId target addend) then
            let (addrId, st1) := st.emit0 (.symAddr symId addend)
            let (valId, st2) := st1.pushOp (.loadD (toDeBruijn st1.nextId addrId))
            st2.writeVreg vt valId
          else none
      | .strSimd .Q128 vt (.Offset rn 0#64) =>
          if kind == .ldst128Lo12 && rn != .sp && rn != .xzr &&
              st.readGpr rn == some (.symPage symId target addend) then do
            let (addrId, st1) := st.emit0 (.symAddr symId addend)
            let valId ← st1.readVreg vt
            some (st1.pushEffect (.storeQ (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId valId)))
          else none
      | .strSimd .D64 vt (.Offset rn 0#64) =>
          if kind == .ldst64Lo12 && rn != .sp && rn != .xzr &&
              st.readGpr rn == some (.symPage symId target addend) then do
            let (addrId, st1) := st.emit0 (.symAddr symId addend)
            let valId ← st1.readVreg vt
            some (st1.pushEffect (.storeD (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId valId)))
          else none
      | _ => none
  | .blr argCount retCount preserveDMask =>
      match mi.inst with
      | .blr rn => do
          if rn == .sp then none
          if st.spOff != -(Int.ofNat lay.frameSize) then none
          if !decide (argCount ≤ 8) || !decide (retCount ≤ 2) then none
          let (targetId, st1) ← st.readReg64 lay rn
          let (argIds, st2) ← liftCallArgsAux lay 0 argCount st1
          let dbTarget := toDeBruijn st2.nextId targetId
          let dbArgs := argIds.map (toDeBruijn st2.nextId)
          let (retBase, st3) := st2.pushCallOp (.callIndirect dbTarget dbArgs retCount) retCount
          let st4 := st3.clobberForCall flavor preserveDMask
          match retCount with
          | 0 => some st4
          | 1 => st4.writeGpr (.gpr 0#5) (.ssa retBase .i64)
          | 2 => do
              let st5 ← st4.writeGpr (.gpr 0#5) (.ssa retBase .i64)
              st5.writeGpr (.gpr 1#5) (.ssa (retBase + 1) .i64)
          | _ => none
      | _ => none
  | .tailBr _ => none
  | .adrAnchor anchorOff =>
      match mi.inst with
      | .adr false rd _ =>
          if rd != .sp && rd != .xzr then
            st.writeGpr rd (.codeAnchor anchorOff)
          else none
      | _ => none
  | .jumpTable _ => none
  | .selfCall symId argCount retCount isSret preserveDMask => do
      if st.spOff != -(Int.ofNat lay.frameSize) then none
      let (argIds, st1) ←
        if isSret then do
          let (x8Id, st0) ← st.readReg64 lay (.gpr 8#5)
          let (restIds, st1) ← liftCallArgsAux lay 0 argCount st0
          some (x8Id :: restIds, st1)
        else
          liftCallArgsAux lay 0 argCount st
      let argDbs := argIds.map (toDeBruijn st1.nextId)
      let (retBase, st2) := st1.pushCall symId argDbs retCount
      let st3 := st2.clobberForCall flavor preserveDMask
      match retCount with
      | 0 => some st3
      | 1 => st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
      | 2 => do
          let st4 ← st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
          st4.writeGpr (.gpr 1#5) (.ssa (retBase + 1) .i64)
      | _ => none
  | .stackProbeLoop limReg stepPages _ =>
      if !(decide (limReg.toNat < 31) && decide (0 < stepPages.toNat)) then none
      else
        match st.gpr.get limReg.toNat with
        | some (.entrySp limOff) =>
            let stepBytes : Nat := stepPages.toNat * 4096
            let diff : Int := st.spOff - limOff
            if decide (0 < diff) && (diff % Int.ofNat stepBytes == 0) &&
               decide (-(Int.ofNat lay.frameSize) ≤ limOff) && decide (limOff ≤ 0) &&
               (limOff % 16 == 0) then
              let k : Nat := (diff / Int.ofNat stepBytes).toNat
              if decide (k ≤ 256) then
                liftStackProbeLoopAux lay stepBytes k st
              else none
            else none
        | _ => none
  | .none =>
    match mi.inst with
    | .nop | .prfm _ _ | .prfmLit _ _ | .barrier _ _ | .hint _ => some st
    | .moveWide w op rd imm16 hw =>
        let shifted : BitVec 64 := (imm16.zeroExtend 64) <<< hw
        match w, op with
        | .W64, .MOVZ =>
            let (id, st1) := st.emit0 (.const64 shifted)
            st1.writeGpr rd (.ssa id .i64)
        | .W32, .MOVZ =>
            let (id, st1) := st.emit0 (.const32 (shifted.truncate 32))
            st1.writeGpr rd (.ssa id .i32)
        | .W64, .MOVN =>
            let (id, st1) := st.emit0 (.const64 (~~~shifted))
            st1.writeGpr rd (.ssa id .i64)
        | .W32, .MOVN =>
            let (id, st1) := st.emit0 (.const32 ((~~~shifted).truncate 32))
            st1.writeGpr rd (.ssa id .i32)
        | .W64, .MOVK => do
            let (oldId, st1) ← st.readReg64 lay rd
            let mask : BitVec 64 := ~~~(0xffff#64 <<< hw)
            let (maskId, st2) := st1.emit0 (.const64 mask)
            let (clearedId, st3) := st2.emit2 .and64 oldId maskId
            let (insId, st4) := st3.emit0 (.const64 shifted)
            let (resId, st5) := st4.emit2 .or64 clearedId insId
            st5.writeGpr rd (.ssa resId .i64)
        | .W32, .MOVK => do
            let (oldId, st1) ← st.readReg32 rd
            let mask : BitVec 32 := (~~~(0xffff#64 <<< hw)).truncate 32
            let (maskId, st2) := st1.emit0 (.const32 mask)
            let (clearedId, st3) := st2.emit2 .and32 oldId maskId
            let (insId, st4) := st3.emit0 (.const32 (shifted.truncate 32))
            let (resId, st5) := st4.emit2 .or32 clearedId insId
            st5.writeGpr rd (.ssa resId .i32)
    | .addSubImm w op rd rn imm12 shift12 =>
        let immVal : Nat := imm12.toNat * (if shift12 then 4096 else 1)
        -- Symbolic SP / frame-pointer arithmetic (`sub sp, sp, #N`, `add sp, sp, #N`, `add rd, sp, #N`)
        match st.readRegSym rn with
        | some (.entrySp baseOff) =>
          match w, op, rd with
          | .W64, .SUB, .sp =>
              let newOff : Int := baseOff - Int.ofNat immVal
              if decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0) then
                some { st with spOff := newOff }
              else none
          | .W64, .ADD, .sp =>
              let newOff : Int := baseOff + Int.ofNat immVal
              if decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0) then
                some { st with spOff := newOff }
              else none
          | .W64, .ADD, .gpr _ =>
              let newOff : Int := baseOff + Int.ofNat immVal
              if decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) then
                st.writeGpr rd (.entrySp newOff)
              else none
          | .W64, .SUB, .gpr _ =>
              let newOff : Int := baseOff - Int.ofNat immVal
              if decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) then
                st.writeGpr rd (.entrySp newOff)
              else none
          | _, _, _ => liftFnAddSubImmGen lay st w op rd rn imm12 shift12
        | _ => liftFnAddSubImmGen lay st w op rd rn imm12 shift12
    | .addSubShift w op rd rn rm sh amt =>
        match w, op, sh with
        | .W64, .ADD, .LSL =>
            match st.readGpr rn, st.readGpr rm with
            | some (.codeAnchor anchorOff), _ =>
                if decide (amt < 64) then do
                  let (offId, st1) ← st.readReg64 lay rm
                  st1.writeGpr rd (.codeTarget anchorOff offId amt)
                else none
            | _, some (.codeAnchor anchorOff) =>
                if amt == 0 then do
                  let (offId, st1) ← st.readReg64 lay rn
                  st1.writeGpr rd (.codeTarget anchorOff offId 0)
                else none
            | _, _ => liftFnAddSubShiftGen lay st .W64 .ADD rd rn rm .LSL amt
        | _, _, _ => liftFnAddSubShiftGen lay st w op rd rn rm sh amt
    | .addSubExt w op rd rn rm ext shiftAmt =>
        if !decide (shiftAmt ≤ 4) then none
        else
          match w, op, st.readGpr rn with
          | .W64, .ADD, some (.codeAnchor anchorOff) => do
              let (offId, st1) ← liftFnExtend64 lay st rm ext 0
              st1.writeGpr rd (.codeTarget anchorOff offId shiftAmt)
          | _, _, _ => liftFnAddSubExtGen lay st w op rd rn rm ext shiftAmt
    | .addSubCarry w op rd rn rm => do
        let fId ← st.flags
        let (rnId, st1) ← st.readRegW lay w rn
        let (rmId, st2) ← st1.readRegW lay w rm
        let resOp : PureOp := match w, op with
          | .W64, .ADD | .W64, .ADDS => .adc64
          | .W32, .ADD | .W32, .ADDS => .adc32
          | .W64, .SUB | .W64, .SUBS => .sbc64
          | .W32, .SUB | .W32, .SUBS => .sbc32
        let (resId, st3) := st2.emit3 resOp rnId rmId fId
        let st4 : FnLiftState :=
          if op.setsFlags then
            let flOp : PureOp := match w, op with
              | .W64, .ADD | .W64, .ADDS => .adcFlags64
              | .W32, .ADD | .W32, .ADDS => .adcFlags32
              | .W64, .SUB | .W64, .SUBS => .sbcFlags64
              | .W32, .SUB | .W32, .SUBS => .sbcFlags32
            let (newFId, stF) := st3.emit3 flOp rnId rmId fId
            { stF with flags := some newFId }
          else st3
        st4.writeGpr rd (.ssa resId (tyOfWidth w))
    | .logicalImm w op rd rn imm =>
        match w with
        | .W64 => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (immId, st2) := st1.emit0 (.const64 imm)
            let pOp : Option PureOp := match op with
              | .AND | .ANDS => some .and64 | .ORR => some .or64 | .EOR => some .xor64 | _ => none
            let op' ← pOp
            let (resId, st3) := st2.emit2 op' rnId immId
            let st4 := match op with
              | .ANDS => let (fId, s) := st3.emit2 .andFlags64 rnId immId; { s with flags := some fId }
              | _ => st3
            st4.writeGpr rd (.ssa resId .i64)
        | .W32 => do
            let (rnId, st1) ← st.readReg32 rn
            let (immId, st2) := st1.emit0 (.const32 (imm.truncate 32))
            let pOp : Option PureOp := match op with
              | .AND | .ANDS => some .and32 | .ORR => some .or32 | .EOR => some .xor32 | _ => none
            let op' ← pOp
            let (resId, st3) := st2.emit2 op' rnId immId
            let st4 := match op with
              | .ANDS => let (fId, s) := st3.emit2 .andFlags32 rnId immId; { s with flags := some fId }
              | _ => st3
            st4.writeGpr rd (.ssa resId .i32)
    | .logicalShift w op rd rn rm sh amt =>
        -- Symbolic `mov rd, rm` (`orr xD, xzr, xM, lsl #0`) preserving `.entrySp`, `.savedCallee`, and `.symPage`!
        match st.readRegSym rm with
        | some (.entrySp off) =>
            match w, op, rn, sh, amt with
            | .W64, .ORR, .xzr, .LSL, 0 => st.writeGpr rd (.entrySp off)
            | _, _, _, _, _ => liftFnLogicalShiftGen lay st w op rd rn rm sh amt
        | some (.savedCallee c) =>
            match w, op, rn, sh, amt with
            | .W64, .ORR, .xzr, .LSL, 0 => st.writeGpr rd (.savedCallee c)
            | _, _, _, _, _ => liftFnLogicalShiftGen lay st w op rd rn rm sh amt
        | some (.symPage symId target addend) =>
            match w, op, rn, sh, amt with
            | .W64, .ORR, .xzr, .LSL, 0 => st.writeGpr rd (.symPage symId target addend)
            | _, _, _, _, _ => liftFnLogicalShiftGen lay st w op rd rn rm sh amt
        | some (.gotPage symId target) =>
            match w, op, rn, sh, amt with
            | .W64, .ORR, .xzr, .LSL, 0 => st.writeGpr rd (.gotPage symId target)
            | _, _, _, _, _ => liftFnLogicalShiftGen lay st w op rd rn rm sh amt
        | some (.codeAnchor anchorOff) =>
            match w, op, rn, sh, amt with
            | .W64, .ORR, .xzr, .LSL, 0 => st.writeGpr rd (.codeAnchor anchorOff)
            | _, _, _, _, _ => liftFnLogicalShiftGen lay st w op rd rn rm sh amt
        | some (.codeTarget anchorOff offId shift) =>
            match w, op, rn, sh, amt with
            | .W64, .ORR, .xzr, .LSL, 0 => st.writeGpr rd (.codeTarget anchorOff offId shift)
            | _, _, _, _, _ => liftFnLogicalShiftGen lay st w op rd rn rm sh amt
        | _ => liftFnLogicalShiftGen lay st w op rd rn rm sh amt
    | .condSelect w op rd rn rm cond => do
        let fId ← st.flags
        match w with
        | .W64 => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let pOp : PureOp := match op with
              | .CSEL => .csel64 cond | .CSINC => .csinc64 cond
              | .CSINV => .csinv64 cond | .CSNEG => .csneg64 cond
            let (resId, st3) := st2.emit3 pOp rnId rmId fId
            st3.writeGpr rd (.ssa resId .i64)
        | .W32 => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let pOp : PureOp := match op with
              | .CSEL => .csel32 cond | .CSINC => .csinc32 cond
              | .CSINV => .csinv32 cond | .CSNEG => .csneg32 cond
            let (resId, st3) := st2.emit3 pOp rnId rmId fId
            st3.writeGpr rd (.ssa resId .i32)
    | .condCompareReg w isSub rn rm nzcv cond => do
        let fId ← st.flags
        match w with
        | .W64 => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let pOp : PureOp := if isSub then .ccmp64 cond nzcv else .ccmn64 cond nzcv
            let (newFId, st3) := st2.emit3 pOp rnId rmId fId
            some { st3 with flags := some newFId }
        | .W32 => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let pOp : PureOp := if isSub then .ccmp32 cond nzcv else .ccmn32 cond nzcv
            let (newFId, st3) := st2.emit3 pOp rnId rmId fId
            some { st3 with flags := some newFId }
    | .condCompareImm w isSub rn imm5 nzcv cond => do
        let fId ← st.flags
        match w with
        | .W64 => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (immId, st2) := st1.emit0 (.const64 (imm5.zeroExtend 64))
            let pOp : PureOp := if isSub then .ccmp64 cond nzcv else .ccmn64 cond nzcv
            let (newFId, st3) := st2.emit3 pOp rnId immId fId
            some { st3 with flags := some newFId }
        | .W32 => do
            let (rnId, st1) ← st.readReg32 rn
            let (immId, st2) := st1.emit0 (.const32 (imm5.zeroExtend 32))
            let pOp : PureOp := if isSub then .ccmp32 cond nzcv else .ccmn32 cond nzcv
            let (newFId, st3) := st2.emit3 pOp rnId immId fId
            some { st3 with flags := some newFId }
    | .ldr rw mw signed rt addr =>
        -- Private slot restore (`ldr x28, [sp, #272]`, `ldr w0, [sp, #272]`, or post-index `ldr x30, [sp], #16`): zero IR ops!
        match rw, mw, signed, addr with
        | .W64, .X64, false, .Offset rn imm | .W64, .X64, false, .UnscaledOffset rn imm =>
            match resolveDirectPrivateSlot lay rn st imm 8 with
            | some slotId => do
                let sv ← readPrivateSlot64 st slotId
                st.writeGpr rt sv
            | none => liftFnLdrGen lay st .W64 .X64 false rt addr
        | .W64, .X64, false, .PostIndex .sp imm => do
            let slotId ← resolveDirectPrivateSlot lay .sp st 0#64 8
            let sv ← readPrivateSlot64 st slotId
            let newOff : Int := st.spOff + imm.toInt
            if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
            let st0 : FnLiftState := { st with spOff := newOff }
            st0.writeGpr rt sv
        | .W32, .W32, false, .Offset rn imm | .W32, .W32, false, .UnscaledOffset rn imm =>
            match resolveDirectPrivateSlot lay rn st imm 8 with
            | some slotId =>
                match (st.slots[slotId]?).join with
                | some (.ssa id .i32) => st.writeGpr rt (.ssa id .i32)
                | _ => none
            | none => liftFnLdrGen lay st .W32 .W32 false rt addr
        | _, _, _, _ => liftFnLdrGen lay st rw mw signed rt addr
    | .str mw rt addr =>
        -- Private slot save (`str x28, [sp, #272]`, `str w0, [sp, #272]`, or pre-index `str x30, [sp, #-16]!`):
        match mw, addr with
        | .X64, .Offset rn imm | .X64, .UnscaledOffset rn imm =>
            match resolveDirectPrivateSlot lay rn st imm 8 with
            | some slotId => do
                let (sv, st1) ← readRegSymForSlot64 st rt
                st1.setLoc (.slot slotId) (some sv)
            | none => liftFnStrGen lay st .X64 rt addr
        | .X64, .PreIndex .sp imm => do
            let newOff : Int := st.spOff + imm.toInt
            if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
            let st0 : FnLiftState := { st with spOff := newOff }
            match resolveDirectPrivateSlot lay .sp st0 0#64 8 with
            | some slotId => do
                let (sv, st1) ← readRegSymForSlot64 st rt
                let st2 : FnLiftState := { st1 with spOff := newOff }
                st2.setLoc (.slot slotId) (some sv)
            | none => do
                let (addrId, st1) ← materializeEntrySp lay st newOff
                let (valId, st2) ← st1.readReg64 lay rt
                let st3 := st2.pushEffect (.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))
                some { st3 with spOff := newOff }
        | .X64, .PostIndex .sp imm => do
            let newOff : Int := st.spOff + imm.toInt
            if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
            match resolveDirectPrivateSlot lay .sp st 0#64 8 with
            | some slotId => do
                let (sv, st1) ← readRegSymForSlot64 st rt
                let st2 : FnLiftState := { st1 with spOff := newOff }
                st2.setLoc (.slot slotId) (some sv)
            | none => do
                let (addrId, st1) ← materializeEntrySp lay st st.spOff
                let (valId, st2) ← st1.readReg64 lay rt
                let st3 := st2.pushEffect (.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))
                some { st3 with spOff := newOff }
        | .W32, .Offset rn imm | .W32, .UnscaledOffset rn imm =>
            match resolveDirectPrivateSlot lay rn st imm 8 with
            | some slotId => do
                let (id, st1) ← st.readReg32 rt
                st1.setLoc (.slot slotId) (some (.ssa id .i32))
            | none => liftFnStrGen lay st .W32 rt addr
        | _, _ => liftFnStrGen lay st mw rt addr
    | .stp w rt1 rt2 addr =>
        -- Private 64-bit pair save (`stp x29, x30, [sp, #256]` or pre-index `stp x29, x30, [sp, #-64]!`),
        -- falling back to general `storePair64` for non-private-slot memory pairs.
        match w, addr with
        | .W64, .Offset rn imm =>
            match resolveDirectPrivateSlotPair lay rn st imm with
            | some (s1, s2) => do
                let (sv1, st1) ← readRegSymForSlot64 st rt1
                let (sv2, st2) ← readRegSymForSlot64 st1 rt2
                let st3 ← st2.setLoc (.slot s1) (some sv1)
                st3.setLoc (.slot s2) (some sv2)
            | none => liftFnStpGen lay st rt1 rt2 (.Offset rn imm)
        | .W64, .PreIndex .sp imm => do
            let newOff : Int := st.spOff + imm.toInt
            if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
            let st0 : FnLiftState := { st with spOff := newOff }
            let (s1, s2) ← resolveDirectPrivateSlotPair lay .sp st0 0#64
            let (sv1, st1) ← readRegSymForSlot64 st rt1
            let (sv2, st2) ← readRegSymForSlot64 st1 rt2
            let st3 : FnLiftState := { st2 with spOff := newOff }
            let st4 ← st3.setLoc (.slot s1) (some sv1)
            st4.setLoc (.slot s2) (some sv2)
        | .W64, .UnscaledOffset _ _ | .W64, .PreIndex _ _ | .W64, .PostIndex _ _ =>
            liftFnStpGen lay st rt1 rt2 addr
        | .W32, .Offset _ _ | .W32, .UnscaledOffset _ _
        | .W32, .PreIndex _ _ | .W32, .PostIndex _ _ =>
            liftFnStpGen32 lay st rt1 rt2 addr
        | _, _ => none
    | .ldp w signed rt1 rt2 addr =>
        -- Private 64-bit pair restore (`ldp x29, x30, [sp, #256]` or post-index `ldp x29, x30, [sp], #64`),
        -- falling back to general `loadPair64` for non-private-slot memory pairs.
        match w, signed, addr with
        | .W64, false, .Offset rn imm => do
            if rt1 == rt2 then none
            match resolveDirectPrivateSlotPair lay rn st imm with
            | some (s1, s2) => do
                let sv1 ← readPrivateSlot64 st s1
                let sv2 ← readPrivateSlot64 st s2
                let st1 ← st.writeGpr rt1 sv1
                st1.writeGpr rt2 sv2
            | none => liftFnLdpGen lay st rt1 rt2 (.Offset rn imm)
        | .W64, false, .PostIndex .sp imm => do
            if rt1 == rt2 then none
            let (s1, s2) ← resolveDirectPrivateSlotPair lay .sp st 0#64
            let sv1 ← readPrivateSlot64 st s1
            let sv2 ← readPrivateSlot64 st s2
            let newOff : Int := st.spOff + imm.toInt
            if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
            let st0 : FnLiftState := { st with spOff := newOff }
            let st1 ← st0.writeGpr rt1 sv1
            st1.writeGpr rt2 sv2
        | .W64, false, .UnscaledOffset _ _ | .W64, false, .PreIndex _ _ | .W64, false, .PostIndex _ _ =>
            liftFnLdpGen lay st rt1 rt2 addr
        | .W64, true, .Offset _ _ | .W64, true, .UnscaledOffset _ _
        | .W64, true, .PreIndex _ _ | .W64, true, .PostIndex _ _ =>
            liftFnLdpGenSW lay st rt1 rt2 addr
        | .W32, false, .Offset _ _ | .W32, false, .UnscaledOffset _ _
        | .W32, false, .PreIndex _ _ | .W32, false, .PostIndex _ _ =>
            liftFnLdpGen32 lay st rt1 rt2 addr
        | _, _, _ => none
    | .dataProc1 w op rd rn =>
        match w, op with
        | .W64, .RBIT => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 .rbit64 rnId
            st2.writeGpr rd (.ssa resId .i64)
        | .W64, .CLZ => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 .clz64 rnId
            st2.writeGpr rd (.ssa resId .i64)
        | .W64, .CLS => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 .cls64 rnId
            st2.writeGpr rd (.ssa resId .i64)
        | .W64, .REV => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 .rev64 rnId
            st2.writeGpr rd (.ssa resId .i64)
        | .W64, .REV16 => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 .rev16_64 rnId
            st2.writeGpr rd (.ssa resId .i64)
        | .W64, .REV32 => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 .rev32_64 rnId
            st2.writeGpr rd (.ssa resId .i64)
        | .W32, .RBIT => do
            let (rnId, st1) ← st.readReg32 rn
            let (resId, st2) := st1.emit1 .rbit32 rnId
            st2.writeGpr rd (.ssa resId .i32)
        | .W32, .CLZ => do
            let (rnId, st1) ← st.readReg32 rn
            let (resId, st2) := st1.emit1 .clz32 rnId
            st2.writeGpr rd (.ssa resId .i32)
        | .W32, .CLS => do
            let (rnId, st1) ← st.readReg32 rn
            let (resId, st2) := st1.emit1 .cls32 rnId
            st2.writeGpr rd (.ssa resId .i32)
        | .W32, .REV => do
            let (rnId, st1) ← st.readReg32 rn
            let (resId, st2) := st1.emit1 .rev32 rnId
            st2.writeGpr rd (.ssa resId .i32)
        | .W32, .REV16 => do
            let (rnId, st1) ← st.readReg32 rn
            let (resId, st2) := st1.emit1 .rev16_32 rnId
            st2.writeGpr rd (.ssa resId .i32)
        | _, _ => none
    | .dataProc2 w op rd rn rm =>
        match w with
        | .W64 =>
            let op' : PureOp := match op with
              | .LSLV => .shl64 | .LSRV => .lsr64 | .ASRV => .asr64
              | .RORV => .ror64 | .UDIV => .udiv64 | .SDIV => .sdiv64
            do
              let (rnId, st1) ← st.readReg64 lay rn
              let (rmId, st2) ← st1.readReg64 lay rm
              let (resId, st3) := st2.emit2 op' rnId rmId
              st3.writeGpr rd (.ssa resId .i64)
        | .W32 =>
            let op' : PureOp := match op with
              | .LSLV => .shl32 | .LSRV => .lsr32 | .ASRV => .asr32
              | .RORV => .ror32 | .UDIV => .udiv32 | .SDIV => .sdiv32
            do
              let (rnId, st1) ← st.readReg32 rn
              let (rmId, st2) ← st1.readReg32 rm
              let (resId, st3) := st2.emit2 op' rnId rmId
              st3.writeGpr rd (.ssa resId .i32)
    | .dataProc3 w op rd rn rm ra =>
        match w, op, ra with
        | .W64, .MADD, .xzr => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let (resId, st3) := st2.emit2 .mul64 rnId rmId
            st3.writeGpr rd (.ssa resId .i64)
        | .W32, .MADD, .xzr => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (resId, st3) := st2.emit2 .mul32 rnId rmId
            st3.writeGpr rd (.ssa resId .i32)
        | .W64, .MADD, _ => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let (raId, st3) ← st2.readReg64 lay ra
            let (resId, st4) := st3.emit3 .madd64 rnId rmId raId
            st4.writeGpr rd (.ssa resId .i64)
        | .W64, .MSUB, _ => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let (raId, st3) ← st2.readReg64 lay ra
            let (resId, st4) := st3.emit3 .msub64 rnId rmId raId
            st4.writeGpr rd (.ssa resId .i64)
        | .W32, .MADD, _ => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (raId, st3) ← st2.readReg32 ra
            let (resId, st4) := st3.emit3 .madd32 rnId rmId raId
            st4.writeGpr rd (.ssa resId .i32)
        | .W32, .MSUB, _ => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (raId, st3) ← st2.readReg32 ra
            let (resId, st4) := st3.emit3 .msub32 rnId rmId raId
            st4.writeGpr rd (.ssa resId .i32)
        | .W64, .UMADDL, _ => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (raId, st3) ← st2.readReg64 lay ra
            let (resId, st4) := st3.emit3 .umaddl rnId rmId raId
            st4.writeGpr rd (.ssa resId .i64)
        | .W64, .UMSUBL, _ => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (raId, st3) ← st2.readReg64 lay ra
            let (resId, st4) := st3.emit3 .umsubl rnId rmId raId
            st4.writeGpr rd (.ssa resId .i64)
        | .W64, .SMADDL, _ => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (raId, st3) ← st2.readReg64 lay ra
            let (resId, st4) := st3.emit3 .smaddl rnId rmId raId
            st4.writeGpr rd (.ssa resId .i64)
        | .W64, .SMSUBL, _ => do
            let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (raId, st3) ← st2.readReg64 lay ra
            let (resId, st4) := st3.emit3 .smsubl rnId rmId raId
            st4.writeGpr rd (.ssa resId .i64)
        | .W64, .UMULH, _ => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let (resId, st3) := st2.emit2 .umulh rnId rmId
            st3.writeGpr rd (.ssa resId .i64)
        | .W64, .SMULH, _ => do
            let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let (resId, st3) := st2.emit2 .smulh rnId rmId
            st3.writeGpr rd (.ssa resId .i64)
        | _, _, _ => none
    | .bitfield w op rd rn immr imms =>
        match w, op with
        | .W64, .UBFM =>
            if imms == 63 && decide (immr < 64) then do
              let (rnId, st1) ← st.readReg64 lay rn
              let (resId, st2) := st1.emit1 (.lsr64Imm immr) rnId
              st2.writeGpr rd (.ssa resId .i64)
            else if decide (immr < 64) && imms + 1 == immr then do
              let (rnId, st1) ← st.readReg64 lay rn
              let (resId, st2) := st1.emit1 (.shl64Imm (64 - immr)) rnId
              st2.writeGpr rd (.ssa resId .i64)
            else if decide (immr < 64) && decide (imms < 64) then do
              let (rnId, st1) ← st.readReg64 lay rn
              let (resId, st2) := st1.emit1 (.ubfm64 immr imms) rnId
              st2.writeGpr rd (.ssa resId .i64)
            else none
        | .W32, .UBFM =>
            if imms == 31 && decide (immr < 32) then do
              let (rnId, st1) ← st.readReg32 rn
              let (resId, st2) := st1.emit1 (.lsr32Imm immr) rnId
              st2.writeGpr rd (.ssa resId .i32)
            else if decide (immr < 32) && imms + 1 == immr then do
              let (rnId, st1) ← st.readReg32 rn
              let (resId, st2) := st1.emit1 (.shl32Imm (32 - immr)) rnId
              st2.writeGpr rd (.ssa resId .i32)
            else if decide (immr ≤ imms) && decide (imms < 31) then do
              let (rnId, st1) ← st.readReg32 rn
              let (shId, st2) := if immr == 0 then (rnId, st1) else st1.emit1 (.lsr32Imm immr) rnId
              let mask : BitVec 32 := BitVec.ofNat 32 ((1 <<< (imms - immr + 1)) - 1)
              let (maskId, st3) := st2.emit0 (.const32 mask)
              let (resId, st4) := st3.emit2 .and32 shId maskId
              st4.writeGpr rd (.ssa resId .i32)
            else if decide (immr < 32) && decide (imms < 32) then do
              let (rnId, st1) ← st.readReg32 rn
              let (resId, st2) := st1.emit1 (.ubfm32 immr imms) rnId
              st2.writeGpr rd (.ssa resId .i32)
            else none
        | .W64, .SBFM =>
            if imms == 63 && decide (immr < 64) then do
              let (rnId, st1) ← st.readReg64 lay rn
              let (resId, st2) := st1.emit1 (.asr64Imm immr) rnId
              st2.writeGpr rd (.ssa resId .i64)
            else if decide (immr < 64) && decide (imms < 64) then do
              let (rnId, st1) ← st.readReg64 lay rn
              let (resId, st2) := st1.emit1 (.sbfm64 immr imms) rnId
              st2.writeGpr rd (.ssa resId .i64)
            else none
        | .W32, .SBFM =>
            if imms == 31 && decide (immr < 32) then do
              let (rnId, st1) ← st.readReg32 rn
              let (resId, st2) := st1.emit1 (.asr32Imm immr) rnId
              st2.writeGpr rd (.ssa resId .i32)
            else if decide (immr < 32) && decide (imms < 32) then do
              let (rnId, st1) ← st.readReg32 rn
              let (resId, st2) := st1.emit1 (.sbfm32 immr imms) rnId
              st2.writeGpr rd (.ssa resId .i32)
            else none
        | .W64, .BFM =>
            if decide (immr < 64) && decide (imms < 64) then do
              let (rdId, st1) ← st.readReg64 lay rd
              let (rnId, st2) ← st1.readReg64 lay rn
              let (resId, st3) := st2.emit2 (.bfm64 immr imms) rdId rnId
              st3.writeGpr rd (.ssa resId .i64)
            else none
        | .W32, .BFM =>
            if decide (immr < 32) && decide (imms < 32) then do
              let (rdId, st1) ← st.readReg32 rd
              let (rnId, st2) ← st1.readReg32 rn
              let (resId, st3) := st2.emit2 (.bfm32 immr imms) rdId rnId
              st3.writeGpr rd (.ssa resId .i32)
            else none
    | .extr w rd rn rm lsb =>
        match w with
        | .W64 =>
            if decide (lsb < 64) then do
              let (rnId, st1) ← st.readReg64 lay rn
              let (rmId, st2) ← st1.readReg64 lay rm
              let (resId, st3) := st2.emit2 (.extr64 lsb) rnId rmId
              st3.writeGpr rd (.ssa resId .i64)
            else none
        | .W32 =>
            if decide (lsb < 32) then do
              let (rnId, st1) ← st.readReg32 rn
              let (rmId, st2) ← st1.readReg32 rm
              let (resId, st3) := st2.emit2 (.extr32 lsb) rnId rmId
              st3.writeGpr rd (.ssa resId .i32)
            else none
    | .ldrSimd sz vt addr =>
        match sz, addr with
        | .D64, .Offset rn imm | .D64, .UnscaledOffset rn imm =>
            match resolveDirectPrivateSlot lay rn st imm 8 with
            | some slotId =>
                match readPrivateSlot64 st slotId with
                | some (.savedD c) =>
                    if vt == c.toIdx then some (st.restoreDSaved c) else none
                | _ => none
            | none => liftFnLdrSimdGen lay st .D64 vt addr
        | .D64, .PostIndex .sp imm => do
            let slotId ← resolveDirectPrivateSlot lay .sp st 0#64 8
            match readPrivateSlot64 st slotId with
            | some (.savedD c) =>
                if vt != c.toIdx then none
                let newOff : Int := st.spOff + imm.toInt
                if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
                some { st.restoreDSaved c with spOff := newOff }
            | _ => none
        | _, _ => liftFnLdrSimdGen lay st sz vt addr
    | .strSimd sz vt addr =>
        match sz, addr with
        | .D64, .Offset rn imm | .D64, .UnscaledOffset rn imm =>
            match resolveDirectPrivateSlot lay rn st imm 8 with
            | some slotId =>
                match SimdCalleeReg.ofVReg? vt with
                | some c =>
                    if st.dSaved.getLsbD c.bitIdx then st.setLoc (.slot slotId) (some (.savedD c))
                    else none
                | none => none
            | none => liftFnStrSimdGen lay st .D64 vt addr
        | .D64, .PreIndex .sp imm => do
            let newOff : Int := st.spOff + imm.toInt
            if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
            let st0 : FnLiftState := { st with spOff := newOff }
            let slotId ← resolveDirectPrivateSlot lay .sp st0 0#64 8
            match SimdCalleeReg.ofVReg? vt with
            | some c =>
                if st.dSaved.getLsbD c.bitIdx then st0.setLoc (.slot slotId) (some (.savedD c))
                else none
            | none => none
        | _, _ => liftFnStrSimdGen lay st sz vt addr
    | .ldpSimd sz vt1 vt2 addr =>
        match sz, addr with
        | .D64, .Offset rn imm =>
            if vt1 == vt2 then none
            else
              match resolveDirectPrivateSlotPair lay rn st imm with
              | some (s1, s2) =>
                  match readPrivateSlot64 st s1, readPrivateSlot64 st s2 with
                  | some (.savedD c1), some (.savedD c2) =>
                      if vt1 == c1.toIdx && vt2 == c2.toIdx then
                        some ((st.restoreDSaved c1).restoreDSaved c2)
                      else none
                  | _, _ => none
              | none => liftFnLdpSimdGen lay st .D64 vt1 vt2 addr
        | .D64, .PostIndex .sp imm =>
            if vt1 == vt2 then none
            else do
              let (s1, s2) ← resolveDirectPrivateSlotPair lay .sp st 0#64
              match readPrivateSlot64 st s1, readPrivateSlot64 st s2 with
              | some (.savedD c1), some (.savedD c2) =>
                  if !(vt1 == c1.toIdx && vt2 == c2.toIdx) then none
                  let newOff : Int := st.spOff + imm.toInt
                  if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
                  some { (st.restoreDSaved c1).restoreDSaved c2 with spOff := newOff }
              | _, _ => none
        | _, _ => liftFnLdpSimdGen lay st sz vt1 vt2 addr
    | .stpSimd sz vt1 vt2 addr =>
        match sz, addr with
        | .D64, .Offset rn imm =>
            match resolveDirectPrivateSlotPair lay rn st imm with
            | some (s1, s2) =>
                match SimdCalleeReg.ofVReg? vt1, SimdCalleeReg.ofVReg? vt2 with
                | some c1, some c2 =>
                    if st.dSaved.getLsbD c1.bitIdx && st.dSaved.getLsbD c2.bitIdx then do
                      let st1 ← st.setLoc (.slot s1) (some (.savedD c1))
                      st1.setLoc (.slot s2) (some (.savedD c2))
                    else none
                | _, _ => none
            | none => liftFnStpSimdGen lay st .D64 vt1 vt2 addr
        | .D64, .PreIndex .sp imm => do
            let newOff : Int := st.spOff + imm.toInt
            if !(decide (-(Int.ofNat lay.frameSize) ≤ newOff) && decide (newOff ≤ 0) && (newOff % 16 == 0)) then none
            let st0 : FnLiftState := { st with spOff := newOff }
            let (s1, s2) ← resolveDirectPrivateSlotPair lay .sp st0 0#64
            match SimdCalleeReg.ofVReg? vt1, SimdCalleeReg.ofVReg? vt2 with
            | some c1, some c2 =>
                if st.dSaved.getLsbD c1.bitIdx && st.dSaved.getLsbD c2.bitIdx then do
                  let st1 ← st0.setLoc (.slot s1) (some (.savedD c1))
                  st1.setLoc (.slot s2) (some (.savedD c2))
                else none
            | _, _ => none
        | _, _ => liftFnStpSimdGen lay st sz vt1 vt2 addr
    | .fmovGprVec sf ftype rmode opcode rn rd =>
        if opcode == 0b110#3 && sf && ftype == 0b01#2 && rmode == 0b00#2 then do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 .fmov64FromD vnId
          st1.writeGpr (Reg.fromZRBits rd) (.ssa resId .i64)
        else if opcode == 0b110#3 && !sf && ftype == 0b00#2 && rmode == 0b00#2 then do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 .fmov32FromS vnId
          st1.writeGpr (Reg.fromZRBits rd) (.ssa resId .i32)
        else if opcode == 0b111#3 && sf && ftype == 0b01#2 && rmode == 0b00#2 then do
          let (rnId, st1) ← st.readReg64 lay (Reg.fromZRBits rn)
          let (resId, st2) := st1.emit1 .fmovDFrom64 rnId
          st2.writeVreg rd resId
        else if opcode == 0b110#3 && sf && ftype == 0b10#2 && rmode == 0b01#2 then do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 .fmov64FromHiD vnId
          st1.writeGpr (Reg.fromZRBits rd) (.ssa resId .i64)
        else if opcode == 0b111#3 && !sf && ftype == 0b00#2 && rmode == 0b00#2 then do
          let (rnId, st1) ← st.readReg32 (Reg.fromZRBits rn)
          let (resId, st2) := st1.emit1 .fmovSFrom32 rnId
          st2.writeVreg rd resId
        else if opcode == 0b111#3 && sf && ftype == 0b10#2 && rmode == 0b01#2 then do
          let vdId ← st.readVreg rd
          let (rnId, st1) ← st.readReg64 lay (Reg.fromZRBits rn)
          let (resId, st2) := st1.emit2 .fmovHiDFrom64 vdId rnId
          st2.writeVreg rd resId
        else none
    | .simdImmShift q op immh immb opc rn rd =>
        if immh == 0#4 then
          match evalSimdMoviImm? q op immh immb opc rn with
          | some c128 =>
              let (resId, st1) := st.emit0 (.const128 c128)
              st1.writeVreg rd resId
          | none =>
              if validSimdModImmRmw opc then do
                let vdId ← st.readVreg rd
                let (resId, st1) := st.emit1 (.simdModImmRmw q op immb opc rn) vdId
                st1.writeVreg rd resId
              else none
        else if !validSimdImmShift q op immh opc then none
        else if simdImmShiftIsRmw q op opc then do
          let vnId ← st.readVreg rn
          let vdId ← st.readVreg rd
          let (resId, st1) := st.emit2 (.simdImmShift q op immh immb opc) vnId vdId
          st1.writeVreg rd resId
        else do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 (.simdImmShift q op immh immb opc) vnId
          st1.writeVreg rd resId
    | .simdInsDup q op imm5 imm4 rn rd =>
        if !q && !op && imm5 == 0b00001#5 && imm4 == 0b0001#4 then do
          let (rnId, st1) ← st.readReg32 (Reg.fromZRBits rn)
          let (resId, st2) := st1.emit1 .dup8b rnId
          st2.writeVreg rd resId
        else if (imm5.extractLsb' 0 4) == 0#4 then none
        else
          let esize := simdInsDupEsize imm5
          let pureOp := PureOp.simdInsDup q op imm5 imm4
          if !op && imm4 == 0b0001#4 && !(esize == 64 && !q) then do
            let (rnId, st1) ← st.readReg64 lay (Reg.fromZRBits rn)
            let (resId, st2) := st1.emit1 pureOp rnId
            st2.writeVreg rd resId
          else if !op && imm4 == 0b0000#4 && !(esize == 64 && !q) then do
            let vnId ← st.readVreg rn
            let (resId, st1) := st.emit1 pureOp vnId
            st1.writeVreg rd resId
          else if q && !op && imm4 == 0b0011#4 then do
            let (rnId, st1) ← st.readReg64 lay (Reg.fromZRBits rn)
            let vdId ← st1.readVreg rd
            let (resId, st2) := st1.emit2 pureOp rnId vdId
            st2.writeVreg rd resId
          else if !op && imm4 == 0b0111#4 && ((q && esize == 64) || (!q && esize < 64)) then do
            let vnId ← st.readVreg rn
            let (resId, st1) := st.emit1 pureOp vnId
            st1.writeGpr (Reg.fromZRBits rd) (.ssa resId (if q then .i64 else .i32))
          else if !op && imm4 == 0b0101#4 && ((q && esize < 64) || (!q && esize < 32)) then do
            let vnId ← st.readVreg rn
            let (resId, st1) := st.emit1 pureOp vnId
            st1.writeGpr (Reg.fromZRBits rd) (.ssa resId (if q then .i64 else .i32))
          else if q && op then do
            let vnId ← st.readVreg rn
            let vdId ← st.readVreg rd
            let (resId, st1) := st.emit2 pureOp vnId vdId
            st1.writeVreg rd resId
          else none
    | .simdThreeSame q u size rm opcode rn rd =>
        if !q && u && size == 0b00#2 && opcode == 0b10001#5 then do
          let vnId ← st.readVreg rn
          let vmId ← st.readVreg rm
          let (resId, st1) := st.emit2 .cmeq8b vnId vmId
          st1.writeVreg rd resId
        else if !validSimdThreeSame q u size opcode then none
        else if simdThreeSameIsRmw u size opcode then do
          let vnId ← st.readVreg rn
          let vmId ← st.readVreg rm
          let vdId ← st.readVreg rd
          let (resId, st1) := st.emit3 (.simdThreeSame q u size opcode) vnId vmId vdId
          st1.writeVreg rd resId
        else do
          let vnId ← st.readVreg rn
          let vmId ← st.readVreg rm
          let (resId, st1) := st.emit2 (.simdThreeSame q u size opcode) vnId vmId
          st1.writeVreg rd resId
    | .simdTwoRegMisc q u size opcode rn rd =>
        if !q && !u && size == 0b00#2 && opcode == 0b01010#5 then do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 .cmltZero8b vnId
          st1.writeVreg rd resId
        else if !validSimdTwoRegMisc q u size opcode then none
        else if simdTwoRegMiscIsRmw q size opcode then do
          let vnId ← st.readVreg rn
          let vdId ← st.readVreg rd
          let (resId, st1) := st.emit2 (.simdTwoRegMisc q u size opcode) vnId vdId
          st1.writeVreg rd resId
        else do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 (.simdTwoRegMisc q u size opcode) vnId
          st1.writeVreg rd resId
    | .simdAcrossLanes q u size opcode rn rd =>
        if !q && u && size == 0b00#2 && opcode == 0b01010#5 then do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 .umaxv8b vnId
          st1.writeVreg rd resId
        else if !validSimdAcrossLanes q u size opcode then none
        else do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 (.simdAcrossLanes q u size opcode) vnId
          st1.writeVreg rd resId
    | .simdPermute q size rm opcode rn rd =>
        if !validSimdPermute q size opcode then none
        else do
          let vnId ← st.readVreg rn
          let vmId ← st.readVreg rm
          let (resId, st1) := st.emit2 (.simdPermute q size opcode) vnId vmId
          st1.writeVreg rd resId
    | .simdExt q rm imm4 rn rd =>
        if !validSimdExt q imm4 then none
        else do
          let vnId ← st.readVreg rn
          let vmId ← st.readVreg rm
          let (resId, st1) := st.emit2 (.simdExt q imm4) vnId vmId
          st1.writeVreg rd resId
    | .simdTbl q rm len isTbx rn rd => do
        let tblIds ← match len with
          | 0#2 => do let t0 ← st.readVreg rn; some [t0]
          | 1#2 => do let t0 ← st.readVreg rn; let t1 ← st.readVreg (rn + 1#5); some [t0, t1]
          | 2#2 => do
              let t0 ← st.readVreg rn; let t1 ← st.readVreg (rn + 1#5)
              let t2 ← st.readVreg (rn + 2#5); some [t0, t1, t2]
          | _ => do
              let t0 ← st.readVreg rn; let t1 ← st.readVreg (rn + 1#5)
              let t2 ← st.readVreg (rn + 2#5); let t3 ← st.readVreg (rn + 3#5)
              some [t0, t1, t2, t3]
        let vmId ← st.readVreg rm
        let argIds ← if isTbx then do
          let vdId ← st.readVreg rd
          some (tblIds ++ [vmId, vdId])
        else
          some (tblIds ++ [vmId])
        let (resId, st1) := emitMany st (.simdTbl q len isTbx) argIds
        st1.writeVreg rd resId
    | .simdThreeDiff q u size rm opcode rn rd =>
        if !validSimdThreeDiffOp size opcode then none
        else if simdThreeDiffIsRmw q opcode then do
          let vnId ← st.readVreg rn
          let vmId ← st.readVreg rm
          let vdId ← st.readVreg rd
          let (resId, st1) := st.emit3 (.simdThreeDiff q u size opcode) vnId vmId vdId
          st1.writeVreg rd resId
        else do
          let vnId ← st.readVreg rn
          let vmId ← st.readVreg rm
          let (resId, st1) := st.emit2 (.simdThreeDiff q u size opcode) vnId vmId
          st1.writeVreg rd resId
    | .simdDupScalar imm5 rn rd =>
        if !validSimdDupScalar imm5 then none
        else do
          let vnId ← st.readVreg rn
          let (resId, st1) := st.emit1 (.simdDupScalar imm5) vnId
          st1.writeVreg rd resId
    | .simdAddpScalar rn rd => do
        let vnId ← st.readVreg rn
        let (resId, st1) := st.emit1 .simdAddpScalar vnId
        st1.writeVreg rd resId
    | .simdShlScalar shift rn rd => do
        let vnId ← st.readVreg rn
        let (resId, st1) := st.emit1 (.simdShlScalar shift) vnId
        st1.writeVreg rd resId
    | .simdPmull q is64 rm rn rd => do
        let vnId ← st.readVreg rn
        let vmId ← st.readVreg rm
        let (resId, st1) := st.emit2 (.simdPmull q is64) vnId vmId
        st1.writeVreg rd resId
    | .st1SinglePost q rm opcode sBit size rn vt =>
        liftFnSimdLdSt1Single lay st false q true rm opcode sBit size rn vt
    | .simdLdSt1Single isLoad q postIdx rm opcode sBit size rn vt =>
        liftFnSimdLdSt1Single lay st isLoad q postIdx rm opcode sBit size rn vt
    | .simdLdSt1Multi isLoad q _size nregs rn postIdx rm vt =>
        liftFnSimdLdSt1Multi lay st isLoad q nregs rn postIdx rm vt
    | .simdLdStMulti isLoad q size selem rn postIdx rm vt =>
        liftFnSimdLdStMulti lay st isLoad q size selem rn postIdx rm vt
    | .simdLd1r q size rn postIdx rm vt =>
        liftFnSimdLd1r lay st q size rn postIdx rm vt
    | .simdLd4r q size rn postIdx rm vt =>
        liftFnSimdLd4r lay st q size rn postIdx rm vt
    | .ldarStlr w true rn rt | .ldxr w _ rn rt | .ldapr w rn rt =>
        liftFnLoadAtomic lay st w rn rt
    | .ldarStlr w false rn rt =>
        liftFnStoreAtomic lay st w rn rt
    | .atomicRmw op w _ _ rs rn rt =>
        liftFnAtomicRmw lay st op w rs rn rt
    | .cas w _ _ rs rn rt =>
        liftFnCas lay st w rs rn rt
    | .stxr w _ ws rn rt =>
        liftFnStxr lay st w ws rn rt
    | _ => none

@[expose] def liftFnInsts (lay : FrameLayout) (st : FnLiftState) (insts : List FnMachInst)
    (flavor : Carbon.AbiFlavor := .sysv) : Option FnLiftState :=
  match insts with
  | [] => some st
  | mi :: rest => do
      let st1 ← liftFnInst lay st mi flavor
      liftFnInsts lay st1 rest flavor

/-! ## 5. Per-Block Edge Verification, Terminators, & Whole-Function `liftFn` -/

/-- Check that every declared symbolic location in `symLocs` matches `st` exactly. -/
@[expose] def checkSymLocs (st : FnLiftState) : List (Loc × SymVal) → Bool
  | [] => true
  | (loc, sv) :: rest =>
      sv.isSymbolic && (st.getLoc loc == some sv) && checkSymLocs st rest

/-- Read a list of `(Loc × Ty)` SSA locations as SSA IDs (materializing `.entrySp` if needed). -/
@[expose] def liftReadLocList (lay : FrameLayout) (st : FnLiftState) :
    List (Loc × Ty) → Option (List Nat × FnLiftState)
  | [] => some ([], st)
  | (loc, ty) :: rest => do
      let (id, st1) ←
        match st.getLoc loc with
        | some sv =>
            match loc, ty with
            | .slot _, .i64 =>
                match sv with
                | .ssa _ .i32 => none
                | _ => materialize64 lay st sv
            | .slot _, .i32 =>
                match sv with
                | .ssa id .i32 => some (id, st)
                | _ => none
            | _, .i64 => materialize64 lay st sv
            | _, .i32 => materialize32 st sv
            | _, .v128 => match sv with | .ssa id .v128 => some (id, st) | _ => none
            | _, _ => none
        | none =>
            match loc, ty with
            | .gpr idx, .i64 =>
                if idx.toNat < 31 then some (st.pushOp .undef64) else none
            | .vreg _, .v128 =>
                let (lo, st1) := st.pushOp .undef64
                let (hi, st2) := st1.pushOp .undef64
                let (v0, st3) := st2.emit1 .fmovDFrom64 lo
                some (st3.emit2 .fmovHiDFrom64 v0 hi)
            | _, _ => none
      let (restIds, st2) ← liftReadLocList lay st1 rest
      some (id :: restIds, st2)

/-- Read ABI return registers (`x0`, or `x0, x1`) as `.i64` SSA IDs. -/
@[expose] def liftFnReadRetRegs (lay : FrameLayout) (st : FnLiftState) :
    List (Reg × Ty) → Option (List Nat × FnLiftState)
  | [] => some ([], st)
  | (r, .i64) :: rest => do
      let (id, st1) ← st.readReg64 lay r
      let (restIds, st2) ← liftFnReadRetRegs lay st1 rest
      some (id :: restIds, st2)
  | _ => none

/-- Verify edge agreement against target block `bid`'s `FnBlockInHint` and compute De Bruijn args. -/
@[expose] def liftFnJumpArgs (hints : FnHints) (st : FnLiftState) (bid : Nat) :
    Option (List Nat × FnLiftState) := do
  let bin ← hints.blockIns[bid]?
  if st.spOff != bin.spOff then none
  if (st.dSaved &&& bin.dSaved) != bin.dSaved then none
  if !checkSymLocs st bin.symLocs then none
  let (ssaIds, st1) ← liftReadLocList hints.layout st bin.ssaLocs
  if bin.hasFlags then
    let fId ← st1.flags
    some ((ssaIds ++ [fId]).map (toDeBruijn st1.nextId), st1)
  else
    some (ssaIds.map (toDeBruijn st1.nextId), st1)

/-- Check that every callee-saved GPR (`x19..x29`, plus `x18` under `.fixedX18`), `x30`,
    and callee-saved SIMD (`d8..d15`) is restored. -/
@[expose] def checkAllCalleeRestored (st : FnLiftState)
    (flavor : Carbon.AbiFlavor := .sysv) : Bool :=
  (CalleeReg.allFor flavor).all (fun c => st.gpr.get c.toIdx.toNat == some (.savedCallee c)) &&
  (st.dSaved == 0xff#8)

/-- Check that `retRegs` follows the standard AAPCS64 `i64` return-register convention (`[]`, `[x0]`, or `[x0, x1]`). -/
@[expose] def isStandardRetRegs : List (Reg × Ty) → Bool
  | [] => true
  | [(.gpr 0#5, .i64)] => true
  | [(.gpr 0#5, .i64), (.gpr 1#5, .i64)] => true
  | _ => false

/-- Lift all arms of a `.jumpTable` switch, returning `(k, tgtBid, stAfterArm.nextId, rawArgs)` per arm
    together with the final `FnLiftState` after materializing all arms' jump arguments. -/
@[expose] def liftFnSwitchArmsAux (findBlock : Nat → Option Nat) (hints : FnHints)
    (anchorOff shift : Nat) (st : FnLiftState) :
    List (BitVec 64 × Nat) →
    Option (List (BitVec 64 × BlockId × Nat × List Nat) × FnLiftState)
  | [] => some ([], st)
  | (k, tgtOff) :: rest => do
      if BitVec.ofNat 64 anchorOff + (k <<< shift) != BitVec.ofNat 64 tgtOff then none
      let tgt ← findBlock tgtOff
      let (args, st1) ← liftFnJumpArgs hints st tgt
      let (restArms, stEnd) ← liftFnSwitchArmsAux findBlock hints anchorOff shift st1 rest
      some ((k, tgt, st1.nextId, args) :: restArms, stEnd)

/-- Adjust each switch arm's De Bruijn argument indices from its intermediate `nextId` to `finalNextId`. -/
@[expose] def shiftSwitchArms (finalNextId : Nat) :
    List (BitVec 64 × BlockId × Nat × List Nat) →
    List (BitVec 64 × BlockId × List Nat)
  | [] => []
  | (k, tgt, armNextId, args) :: rest =>
      let delta := finalNextId - armNextId
      (k, tgt, args.map (fun d => d + delta)) :: shiftSwitchArms finalNextId rest

/-- Lift an optional terminator (where `none` is a fallthrough jump to `termOff`) under `flavor`. -/
@[expose] def liftFnTerm (m : FnMachCFG) (hints : FnHints)
    (st : FnLiftState) (termOff : Nat) (term? : Option FnMachInst)
    (flavor : Carbon.AbiFlavor := .sysv) : Option (Term × FnLiftState) :=
  match term? with
  | none => do
      let tgt ← m.findBlockByOff termOff
      let (args, st1) ← liftFnJumpArgs hints st tgt
      some (.jump tgt args, st1)
  | some mi =>
      match mi.reloc with
      | .none =>
          match mi.inst with
          | .ret (.gpr 30#5) => do
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              let (retIds, st1) ← liftFnReadRetRegs hints.layout st hints.retRegs
              some (.ret (retIds.map (toDeBruijn st1.nextId)), st1)
          | .b imm => do
              let tgt ← resolveFnBranchTarget m termOff imm
              let (args, st1) ← liftFnJumpArgs hints st tgt
              some (.jump tgt args, st1)
          | .bCond cond imm => do
              let fId ← st.flags
              let tBid ← resolveFnBranchTarget m termOff imm
              let fBid ← m.findBlockByOff (termOff + 4)
              let (tArgs, st1) ← liftFnJumpArgs hints st tBid
              let (fArgs, st2) ← liftFnJumpArgs hints st1 fBid
              let shift := st2.nextId - st1.nextId
              let tArgsShifted := tArgs.map (fun d => d + shift)
              some (.condBr (.flags cond (toDeBruijn st2.nextId fId)) tBid tArgsShifted fBid fArgs, st2)
          | .cbz w isNonZero rt imm => do
              let (vId, st0) ← st.readRegW hints.layout w rt
              let tBid ← resolveFnBranchTarget m termOff imm
              let fBid ← m.findBlockByOff (termOff + 4)
              let (tArgs, st1) ← liftFnJumpArgs hints st0 tBid
              let (fArgs, st2) ← liftFnJumpArgs hints st1 fBid
              let shift := st2.nextId - st1.nextId
              let tArgsShifted := tArgs.map (fun d => d + shift)
              let c : Cond := match w, isNonZero with
                | .W64, false => .eqZero64 (toDeBruijn st2.nextId vId)
                | .W64, true  => .neZero64 (toDeBruijn st2.nextId vId)
                | .W32, false => .eqZero32 (toDeBruijn st2.nextId vId)
                | .W32, true  => .neZero32 (toDeBruijn st2.nextId vId)
              some (.condBr c tBid tArgsShifted fBid fArgs, st2)
          | .tbz _ isNonZero rt bit imm => do
              let (vId, st0) ← st.readReg64 hints.layout rt
              let tBid ← resolveFnBranchTarget m termOff imm
              let fBid ← m.findBlockByOff (termOff + 4)
              let (tArgs, st1) ← liftFnJumpArgs hints st0 tBid
              let (fArgs, st2) ← liftFnJumpArgs hints st1 fBid
              let shift := st2.nextId - st1.nextId
              let tArgsShifted := tArgs.map (fun d => d + shift)
              let c : Cond := match isNonZero with
                | false => .bitZero64 (toDeBruijn st2.nextId vId) bit
                | true  => .bitOne64 (toDeBruijn st2.nextId vId) bit
              some (.condBr c tBid tArgsShifted fBid fArgs, st2)
          | _ => none
      | .tailBr argCount =>
          match mi.inst with
          | .br rn => do
              if rn == .sp then none
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              let (targetId, st1) ← st.readReg64 hints.layout rn
              let (argIds, st2) ← liftCallArgsAux hints.layout 0 argCount st1
              let dbTarget := toDeBruijn st2.nextId targetId
              let dbArgs := argIds.map (toDeBruijn st2.nextId)
              some (.tailCallIndirect dbTarget dbArgs, st2)
          | _ => none
      | .jump26 symId target argCount addend =>
          match mi.inst with
          | .b imm => do
              if imm != 0#64 then none
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              if m.symSigs[symId]? != some (effectiveCallTarget target addend, argCount, hints.retRegs.length) then none
              let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st
              some (.tailCall symId (argIds.map (toDeBruijn st1.nextId)), st1)
          | _ => none
      | .jump26Sret symId target argCount addend =>
          match mi.inst with
          | .b imm => do
              if imm != 0#64 then none
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              if m.symSigs[symId]? != some (effectiveCallTarget target addend, argCount, hints.retRegs.length) then none
              let (x8Id, st0) ← st.readReg64 hints.layout (.gpr 8#5)
              let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st0
              some (.tailCall symId ((x8Id :: argIds).map (toDeBruijn st1.nextId)), st1)
          | _ => none
      | .selfTailCall symId argCount isSret =>
          match mi.inst with
          | .b _ => do
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              match m.symSigs[symId]? with
              | some (_, ac, rc) =>
                  if ac != argCount || rc != hints.retRegs.length then none
                  if isSret then
                    let (x8Id, st0) ← st.readReg64 hints.layout (.gpr 8#5)
                    let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st0
                    some (.tailCall symId ((x8Id :: argIds).map (toDeBruijn st1.nextId)), st1)
                  else
                    let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st
                    some (.tailCall symId (argIds.map (toDeBruijn st1.nextId)), st1)
              | none => none
          | _ => none
      | .call26 symId _ argCount retCount _ _ => do
          if st.spOff != -(Int.ofNat hints.layout.frameSize) then none
          if !decide (argCount ≤ 8) || !decide (retCount ≤ 2) then none
          let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st
          some (.callNoRet symId (argIds.map (toDeBruijn st1.nextId)), st1)
      | .call26Sret symId _ argCount retCount _ _ => do
          if st.spOff != -(Int.ofNat hints.layout.frameSize) then none
          if !decide (argCount ≤ 8) || !decide (retCount ≤ 2) then none
          let (x8Id, st0) ← st.readReg64 hints.layout (.gpr 8#5)
          let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st0
          some (.callNoRet symId ((x8Id :: argIds).map (toDeBruijn st1.nextId)), st1)
      | .jumpTable cases =>
          match mi.inst with
          | .br rn => do
              if rn == .sp || rn == .xzr then none
              if cases.isEmpty then none
              match st.readGpr rn with
              | some (.codeTarget anchorOff offId shift) => do
                  let (rawArms, stEnd) ← liftFnSwitchArmsAux m.findBlockByOff hints anchorOff shift st cases
                  let arms := shiftSwitchArms stEnd.nextId rawArms
                  some (.switch (toDeBruijn stEnd.nextId offId) arms, stEnd)
              | _ => none
          | _ => none
      | _ => none

/-- Initialize symbolic locations (`.entrySp` / `.savedCallee`) at block entry (no duplicates). -/
@[expose] def initFnSymLocs : List (Loc × SymVal) → FnLiftState → Option FnLiftState
  | [], st => some st
  | (loc, sv) :: rest, st =>
      if sv.isSymbolic && (st.getLoc loc).isNone then
        match st.setLoc loc (some sv) with
        | some st1 => initFnSymLocs rest st1
        | none => none
      else none

/-- Initialize SSA block-parameter locations at block entry (no duplicates or overlap with `symLocs`). -/
@[expose] def initFnSsaLocs : Nat → List (Loc × Ty) → FnLiftState → Option FnLiftState
  | _, [], st => some st
  | id, (loc, ty) :: rest, st =>
      let validTy : Bool :=
        match loc, ty with
        | .vreg _, .v128 => true
        | .gpr _, .i64 | .gpr _, .i32 | .slot _, .i64 | .slot _, .i32 => true
        | _, _ => false
      if validTy && (st.getLoc loc).isNone then
        match st.setLoc loc (some (.ssa id ty)) with
        | some st1 => initFnSsaLocs (id + 1) rest st1
        | none => none
      else none

/-- Initialize a `FnLiftState` at block entry from `bin : FnBlockInHint`. -/
@[expose] def initFnBlockState (lay : FrameLayout) (bin : FnBlockInHint) :
    Option (FnLiftState × List Ty) := do
  if !(decide (-(Int.ofNat lay.frameSize) ≤ bin.spOff) && decide (bin.spOff ≤ 0) && (bin.spOff % 16 == 0)) then none
  let emptySt : FnLiftState := {
    spOff := bin.spOff
    gpr := RegTree.mk32 none
    vreg := RegTree.mk32 none
    slots := List.replicate lay.numSlots none
    flags := none
    nextId := 0
    revOps := []
    dSaved := bin.dSaved }
  let st1 ← initFnSymLocs bin.symLocs emptySt
  let st2 ← initFnSsaLocs 0 bin.ssaLocs st1
  let regTys := bin.ssaLocs.map Prod.snd
  if bin.hasFlags then
    some ({ st2 with flags := some bin.ssaLocs.length, nextId := bin.ssaLocs.length + 1 },
          regTys ++ [.flags])
  else
    some ({ st2 with nextId := bin.ssaLocs.length }, regTys)

/-- Lift a single `FnMachBlock` to a `LowIR` `BasicBlock` under `flavor` (defaults to `.sysv`). -/
@[expose] def liftFnBlock (m : FnMachCFG) (hints : FnHints) (bid : Nat) (b : FnMachBlock)
    (flavor : Carbon.AbiFlavor := .sysv) : Option BasicBlock := do
  let bin ← hints.blockIns[bid]?
  let (st0, paramTys) ← initFnBlockState hints.layout bin
  if b.isUnreachable then
    some { params := paramTys, ops := [], term := .unreachable }
  else
    let st1 ← liftFnInsts hints.layout st0 b.insts flavor
    let termOff := b.startOff + fnMachInstsByteLen b.insts
    let (irTerm, st2) ← liftFnTerm m hints st1 termOff b.term flavor
    some { params := paramTys, ops := st2.revOps.reverse, term := irTerm }

@[expose] def liftFnBlocks (m : FnMachCFG) (hints : FnHints)
    (idx : Nat) (bs : List FnMachBlock) (flavor : Carbon.AbiFlavor := .sysv) :
    Option (List BasicBlock) :=
  match bs with
  | [] => some []
  | b :: rest => do
      let irB ← liftFnBlock m hints idx b flavor
      let irRest ← liftFnBlocks m hints (idx + 1) rest flavor
      some (irB :: irRest)

/-- Check that entry `symLocs` contain only initial callee-saved register bindings `(.gpr c, .savedCallee c)`
    and entry `ssaLocs` contain only GPRs (`x0..x8`, `.i64`) or FP/SIMD argument registers (`v0..v7`, `.v128`). -/
@[expose] def checkEntryBin (bin : FnBlockInHint) : Bool :=
  (bin.spOff == 0) &&
  (!bin.hasFlags) &&
  bin.symLocs.all (fun p =>
    match p with
    | (.gpr idx, .savedCallee c) => idx == c.toIdx
    | _ => false) &&
  bin.ssaLocs.all (fun p =>
    match p with
    | (.gpr idx, .i64) => decide (idx.toNat ≤ 8)
    | (.vreg idx, .v128) => decide (idx.toNat ≤ 7)
    | _ => false) &&
  (bin.dSaved == 0xff#8)

/-- Check that every block's SSA parameters are full-width (`.i64` for GPR, `.i64`/`.i32` for private slot, `.v128` for VReg). -/
@[expose] def FnHints.allBlockIn64 (hints : FnHints) : Bool :=
  hints.blockIns.all (fun bin => bin.ssaLocs.all (fun p =>
    match p with
    | (.gpr _, .i64) => true
    | (.slot _, .i64) => true
    | (.slot _, .i32) => true
    | (.vreg _, .v128) => true
    | _ => false))

/-- Whole-function computable lifter `FnMachCFG → FnHints → Option IRFn` under `flavor`
    (defaults to `.sysv`) at entry offset `0`. -/
@[expose] def liftFn (m : FnMachCFG) (hints : FnHints)
    (flavor : Carbon.AbiFlavor := .sysv) : Option IRFn := do
  if !hints.layout.checkValid then none
  if hints.blockIns.length != m.blocks.length then none
  let entryBin ← hints.blockIns[m.entry]?
  let entryMb ← m.blocks[m.entry]?
  if entryMb.startOff != 0 then none
  if !checkEntryBin entryBin then none
  let irBlocks ← liftFnBlocks m hints 0 m.blocks flavor
  some {
    name := ""
    entry := m.entry
    params := entryBin.ssaLocs.map Prod.snd
    retTys := hints.retRegs.map Prod.snd
    allocas := hints.layout.allocaSizes
    blocks := irBlocks }

/-- Whole-function computable lifter `FnMachCFG → FnHints → Option IRFn` under `flavor`
    (defaults to `.sysv`) at arbitrary `m.entryOff`. -/
@[expose] def liftFnAt (m : FnMachCFG) (hints : FnHints)
    (flavor : Carbon.AbiFlavor := .sysv) : Option IRFn := do
  if !hints.layout.checkValid then none
  if hints.blockIns.length != m.blocks.length then none
  let entryBin ← hints.blockIns[m.entry]?
  let entryMb ← m.blocks[m.entry]?
  if entryMb.startOff != m.entryOff then none
  if !checkEntryBin entryBin then none
  let irBlocks ← liftFnBlocks m hints 0 m.blocks flavor
  some {
    name := ""
    entry := m.entry
    params := entryBin.ssaLocs.map Prod.snd
    retTys := hints.retRegs.map Prod.snd
    allocas := hints.layout.allocaSizes
    blocks := irBlocks }

/-- Complete `decide +kernel` translation certificate checker at arbitrary `m.entryOff` under
    `flavor` (defaults to `.sysv`) allowing GOT-slot relocations (`.gotPair`, `.adrGotPage`,
    `.ld64GotLo12`); soundness requires an accompanying `GotSlotsOk m pl ctx` proof. -/
@[expose] def checkFnDecompiledGotAt (atom : CodeAtom)
    (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (flavor : Carbon.AbiFlavor := .sysv) : Bool :=
  checkFnMachAtom atom m true && (liftFnAt m hints flavor == some fn)

/-- Complete `decide +kernel` translation certificate checker at arbitrary `m.entryOff` under
    `flavor` (defaults to `.sysv`) for functions without GOT-slot relocations. -/
@[expose] def checkFnDecompiledAt (atom : CodeAtom)
    (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (flavor : Carbon.AbiFlavor := .sysv) : Bool :=
  checkFnMachAtom atom m && (liftFnAt m hints flavor == some fn)

/-- Complete `decide +kernel` translation certificate checker under `flavor` (defaults to `.sysv`)
    at entry offset `0`, allowing GOT-slot relocations. -/
@[expose] def checkFnDecompiledGot (atom : CodeAtom)
    (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (flavor : Carbon.AbiFlavor := .sysv) : Bool :=
  checkFnMachAtom atom m true && (liftFn m hints flavor == some fn)

/-- Complete `decide +kernel` translation certificate checker under `flavor` (defaults to `.sysv`)
    at entry offset `0`, for functions without GOT-slot relocations. -/
@[expose] def checkFnDecompiled (atom : CodeAtom)
    (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (flavor : Carbon.AbiFlavor := .sysv) : Bool :=
  checkFnMachAtom atom m && (liftFn m hints flavor == some fn)

end VDec.Lift
