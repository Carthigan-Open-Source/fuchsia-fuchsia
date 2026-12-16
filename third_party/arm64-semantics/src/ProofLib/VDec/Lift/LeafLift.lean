/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.MachCFG

/-!
# Layer 1a Verified Frameless-Leaf Lifter (`VDec.Lift.LeafLift`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Design (Verified Lifter + Syntactic Equality)**:
  - Purely computable, structurally recursive lifter `liftLeaf : MachCFG → LeafHints → Option IRFn`
    mapping decoded frameless-leaf AArch64 `MachCFG` blocks into typed De Bruijn `LowIR` blocks
    under cutpoint `LeafHints` (register-to-parameter maps per block).
  - Enforces statically that no instruction writes callee-saved registers (`x19..x29`, `sp`, `x30`),
    discharging `CalleeSavedPreserved` and return-PC preservation once and for all.
  - Zero algebraic normalization, zero `HashMap`, zero `String` keys, O(log 32) balanced `RegTree`
    register tracking for fast `decide +kernel` certification.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Carbon Carbon.ObjLink VDec.IR

/-! ## Balanced Depth-5 Register Tree (`O(5)` Kernel Lookup/Update) -/

/-- Balanced binary tree for O(5) kernel-whnf lookup/update over GPR indices `0..31`. -/
inductive RegTree (α : Type) where
  | leaf (v : α)
  | node (l r : RegTree α)
  deriving DecidableEq, BEq, Repr

/-- Constant 32-entry register tree. -/
@[expose] def RegTree.mk32 {α : Type} (v : α) : RegTree α :=
  let t1 := RegTree.node (.leaf v) (.leaf v)
  let t2 := RegTree.node t1 t1
  let t3 := RegTree.node t2 t2
  let t4 := RegTree.node t3 t3
  RegTree.node t4 t4

/-- Structural-recursion lookup indexed by `idx : Nat` (lowest 5 bits). -/
@[expose] def RegTree.get {α : Type} : RegTree α → Nat → α
  | .leaf v, _ => v
  | .node l r, idx =>
      if idx % 2 == 0 then l.get (idx / 2) else r.get (idx / 2)

/-- Structural-recursion update indexed by `idx : Nat` (lowest 5 bits). -/
@[expose] def RegTree.set {α : Type} (v : α) : RegTree α → Nat → RegTree α
  | .leaf _, _ => .leaf v
  | .node l r, idx =>
      if idx % 2 == 0 then .node (l.set v (idx / 2)) r
      else .node l (r.set v (idx / 2))

theorem RegTree.get_mk32 {α : Type} (v : α) (idx : Nat) : (RegTree.mk32 v).get idx = v := by
  unfold RegTree.mk32 RegTree.get
  split <;> (unfold RegTree.get; split <;> (unfold RegTree.get; split <;> (unfold RegTree.get; split <;> (unfold RegTree.get; split <;> rfl))))

theorem RegTree.get_set_same_aux {α : Type} :
    ∀ (t : RegTree α) (v : α) (idx : Nat), (t.set v idx).get idx = v
  | .leaf _, _, _ => rfl
  | .node l r, v, idx => by
      unfold RegTree.set
      by_cases h : (idx % 2 == 0) = true
      · simp [h, RegTree.get, RegTree.get_set_same_aux l v (idx / 2)]
      · have hf : (idx % 2 == 0) = false := Bool.eq_false_iff.mpr h
        simp [hf, RegTree.get, RegTree.get_set_same_aux r v (idx / 2)]

/-- Height predicate for `RegTree`: a tree of exact uniform depth `d` distinguishes all `i, j < 2 ^ d`. -/
@[expose] def RegTree.HasDepth {α : Type} : Nat → RegTree α → Prop
  | 0, .leaf _ => True
  | d + 1, .node l r => l.HasDepth d ∧ r.HasDepth d
  | _, _ => False

theorem RegTree.hasDepth_mk32 {α : Type} (v : α) : (RegTree.mk32 v).HasDepth 5 := by
  simp [RegTree.mk32, RegTree.HasDepth]

theorem RegTree.hasDepth_set {α : Type} :
    ∀ {d : Nat} {t : RegTree α} (v : α) (idx : Nat),
      t.HasDepth d → (t.set v idx).HasDepth d
  | 0, .leaf _, _, _, _ => trivial
  | d + 1, .node l r, v, idx, ⟨hl, hr⟩ => by
      unfold RegTree.set
      by_cases h : (idx % 2 == 0) = true
      · simp only [h, ↓reduceIte]; exact ⟨hasDepth_set v (idx / 2) hl, hr⟩
      · have hf : (idx % 2 == 0) = false := Bool.eq_false_iff.mpr h
        simp only [hf, Bool.false_eq_true, ↓reduceIte]; exact ⟨hl, hasDepth_set v (idx / 2) hr⟩

theorem RegTree.get_set_ne {α : Type} :
    ∀ {d : Nat} {t : RegTree α} (v : α) {i j : Nat},
      t.HasDepth d → i < 2 ^ d → j < 2 ^ d → i ≠ j →
      (t.set v i).get j = t.get j
  | 0, .leaf _, _, i, j, _, hi, hj, hne => by omega
  | d + 1, .node l r, v, i, j, ⟨hl, hr⟩, hi, hj, hne => by
      unfold RegTree.set
      by_cases hi2 : (i % 2 == 0) = true
      · simp only [hi2, ↓reduceIte, RegTree.get]
        by_cases hj2 : (j % 2 == 0) = true
        · simp only [hj2, ↓reduceIte]
          have him : i % 2 = 0 := beq_iff_eq.mp hi2
          have hjm : j % 2 = 0 := beq_iff_eq.mp hj2
          exact get_set_ne v hl (by omega) (by omega) (by omega)
        · have hjf : (j % 2 == 0) = false := Bool.eq_false_iff.mpr hj2
          simp only [hjf, Bool.false_eq_true, ↓reduceIte]
      · have hif : (i % 2 == 0) = false := Bool.eq_false_iff.mpr hi2
        simp only [hif, Bool.false_eq_true, ↓reduceIte, RegTree.get]
        by_cases hj2 : (j % 2 == 0) = true
        · simp only [hj2, ↓reduceIte]
        · have hjf : (j % 2 == 0) = false := Bool.eq_false_iff.mpr hj2
          simp only [hjf, Bool.false_eq_true, ↓reduceIte]
          have him : i % 2 ≠ 0 := fun h => hi2 (beq_iff_eq.mpr h)
          have hjm : j % 2 ≠ 0 := fun h => hj2 (beq_iff_eq.mpr h)
          exact get_set_ne v hr (by omega) (by omega) (by omega)

/-! ## Frameless-Leaf Cutpoint Hints & Lifter State -/

/-- Whether GPR `r` is a caller-clobberable scratch/argument register (`x0..x18`) safe for a
    frameless leaf function to overwrite (never `x19..x29`, `x30`, `sp`). -/
@[expose] def isLeafWritableReg : Reg → Bool
  | .gpr idx => decide (idx.toNat ≤ 18)
  | .xzr => true
  | .sp => false

/-- Per-block entry specification: live-in GPRs (in parameter order) + optional live-in `NZCV` flags. -/
structure BlockInHint where
  regs : List (Reg × Ty)
  hasFlags : Bool := false
  deriving DecidableEq, BEq, Repr

/-- Hints for lifting a frameless leaf function (`stackNeed = 0`, no calls, no callee-saved writes). -/
structure LeafHints where
  blockIns : List BlockInHint
  retRegs : List (Reg × Ty)
  deriving DecidableEq, BEq, Repr

/-- Forward SSA lifter state inside a single basic block.
    Each slot in `gpr` stores `some (ssaId, ty)` where `0 ≤ ssaId < nextId`. -/
structure LeafLiftState where
  gpr : RegTree (Option (Nat × Ty))
  flags : Option Nat
  nextId : Nat
  revOps : List Op
  deriving DecidableEq, BEq, Repr

/-- Convert a forward SSA id `id` (`< nextId`) to a De Bruijn index at `nextId`. -/
@[expose, inline] def toDeBruijn (nextId id : Nat) : Nat :=
  nextId - 1 - id

/-- Push a new `Op` onto `st`, returning `(newSsaId, st')`. -/
@[expose] def LeafLiftState.pushOp (st : LeafLiftState) (op : Op) : Nat × LeafLiftState :=
  (st.nextId, { st with nextId := st.nextId + 1, revOps := op :: st.revOps })

/-- Push a side-effecting `Op` (e.g. `store`) that produces no SSA value. -/
@[expose] def LeafLiftState.pushEffect (st : LeafLiftState) (op : Op) : LeafLiftState :=
  { st with revOps := op :: st.revOps }

/-- Write an SSA value `(id, ty)` to destination register `rd` (rejecting callee-saved/`sp`). -/
@[expose] def LeafLiftState.writeReg (st : LeafLiftState) (rd : Reg) (id : Nat) (ty : Ty) :
    Option LeafLiftState :=
  match rd with
  | .xzr => some st
  | .sp => none
  | .gpr idx =>
      if decide (idx.toNat ≤ 18) then
        some { st with gpr := st.gpr.set (some (id, ty)) idx.toNat }
      else
        none

/-- Read a GPR as a 64-bit value (emitting `.const64 0` for `XZR`, or `.zext32to64` for `.i32`). -/
@[expose] def LeafLiftState.readReg64 (st : LeafLiftState) (r : Reg) : Option (Nat × LeafLiftState) :=
  match r with
  | .xzr => some (st.pushOp (.pure (.const64 0#64) []))
  | .sp => none
  | .gpr idx =>
      if decide (idx.toNat < 31) then
        match st.gpr.get idx.toNat with
        | some (id, .i64) => some (id, st)
        | some (id, .i32) => some (st.pushOp (.pure .zext32to64 [toDeBruijn st.nextId id]))
        | _ => none
      else none

/-- Read a GPR as a 32-bit value (emitting `.const32 0` for `WZR`, or `.trunc64to32` for `.i64`). -/
@[expose] def LeafLiftState.readReg32 (st : LeafLiftState) (r : Reg) : Option (Nat × LeafLiftState) :=
  match r with
  | .xzr => some (st.pushOp (.pure (.const32 0#32) []))
  | .sp => none
  | .gpr idx =>
      if decide (idx.toNat < 31) then
        match st.gpr.get idx.toNat with
        | some (id, .i32) => some (id, st)
        | some (id, .i64) => some (st.pushOp (.pure .trunc64to32 [toDeBruijn st.nextId id]))
        | _ => none
      else none

/-- Read a GPR at `RegWidth` (`W32` or `W64`). -/
@[expose] def LeafLiftState.readRegW (st : LeafLiftState) (w : RegWidth) (r : Reg) :
    Option (Nat × LeafLiftState) :=
  match w with
  | .W64 => st.readReg64 r
  | .W32 => st.readReg32 r

/-- Convert `RegWidth` to `LowIR.Ty`. -/
@[expose, inline] def tyOfWidth : RegWidth → Ty
  | .W32 => .i32
  | .W64 => .i64

/-- Emit a `PureOp` reading 0 args. -/
@[expose] def LeafLiftState.emit0 (st : LeafLiftState) (op : PureOp) : Nat × LeafLiftState :=
  st.pushOp (.pure op [])

/-- Emit a `PureOp` reading 1 forward SSA id `a`. -/
@[expose] def LeafLiftState.emit1 (st : LeafLiftState) (op : PureOp) (a : Nat) : Nat × LeafLiftState :=
  st.pushOp (.pure op [toDeBruijn st.nextId a])

/-- Emit a `PureOp` reading 2 forward SSA ids `a, b`. -/
@[expose] def LeafLiftState.emit2 (st : LeafLiftState) (op : PureOp) (a b : Nat) : Nat × LeafLiftState :=
  st.pushOp (.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b])

/-- Emit a `PureOp` reading 3 forward SSA ids `a, b, c`. -/
@[expose] def LeafLiftState.emit3 (st : LeafLiftState) (op : PureOp) (a b c : Nat) :
    Nat × LeafLiftState :=
  st.pushOp (.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b, toDeBruijn st.nextId c])

/-- Apply a shift `ShiftType` by constant `amt` to SSA id `v` at width `w`. -/
@[expose] def liftShiftImm (st : LeafLiftState) (w : RegWidth) (sh : ShiftType) (amt : Nat)
    (v : Nat) : Option (Nat × LeafLiftState) :=
  if amt == 0 then some (v, st)
  else match w, sh with
  | .W64, .LSL => some (st.emit1 (.shl64Imm amt) v)
  | .W64, .LSR => some (st.emit1 (.lsr64Imm amt) v)
  | .W64, .ASR => some (st.emit1 (.asr64Imm amt) v)
  | .W32, .LSL => some (st.emit1 (.shl32Imm amt) v)
  | .W32, .LSR => some (st.emit1 (.lsr32Imm amt) v)
  | .W32, .ASR => some (st.emit1 (.asr32Imm amt) v)
  | _, .ROR => none

/-- Compute effective address (and optional post/pre writeback `(rn, wbId)`) for `AddrMode`
    on a non-`SP` base register. -/
@[expose] def liftAddrMode (st : LeafLiftState) (addr : AddrMode) :
    Option (Nat × Option (Reg × Nat) × LeafLiftState) :=
  match addr with
  | .Offset rn imm => do
      let (baseId, st1) ← st.readReg64 rn
      if imm == 0#64 then
        some (baseId, none, st1)
      else
        let (immId, st2) := st1.emit0 (.const64 imm)
        let (addrId, st3) := st2.emit2 .add64 baseId immId
        some (addrId, none, st3)
  | .UnscaledOffset rn imm => do
      let (baseId, st1) ← st.readReg64 rn
      if imm == 0#64 then
        some (baseId, none, st1)
      else
        let (immId, st2) := st1.emit0 (.const64 imm)
        let (addrId, st3) := st2.emit2 .add64 baseId immId
        some (addrId, none, st3)
  | .PreIndex rn imm => do
      let (baseId, st1) ← st.readReg64 rn
      let (immId, st2) := st1.emit0 (.const64 imm)
      let (addrId, st3) := st2.emit2 .add64 baseId immId
      some (addrId, some (rn, addrId), st3)
  | .PostIndex rn imm => do
      let (baseId, st1) ← st.readReg64 rn
      let (immId, st2) := st1.emit0 (.const64 imm)
      let (wbId, st3) := st2.emit2 .add64 baseId immId
      some (baseId, some (rn, wbId), st3)
  | _ => none

/-- Lift one straight-line (non-terminating) AArch64 `Instr` into `LowIR` ops on `st`. -/
@[expose] def liftLeafInst (st : LeafLiftState) (inst : Instr) : Option LeafLiftState :=
  match inst with
  | .nop => some st
  | .addSubImm w op rd rn imm12 shift12 => do
      let isSub := match op with | .SUB | .SUBS => true | _ => false
      let setFlags := op.setsFlags
      let immVal : BitVec 64 := (imm12.zeroExtend 64) <<< (if shift12 then 12 else 0)
      let (vn, st1) ← st.readRegW w rn
      let (vi, st2) := match w with
        | .W64 => st1.emit0 (.const64 immVal)
        | .W32 => st1.emit0 (.const32 (immVal.truncate 32))
      let resOp : PureOp := match w, isSub with
        | .W64, false => .add64 | .W64, true => .sub64
        | .W32, false => .add32 | .W32, true => .sub32
      let (vres, st3) := st2.emit2 resOp vn vi
      let st4 := if setFlags then
        let flOp : PureOp := match w, isSub with
          | .W64, false => .addFlags64 | .W64, true => .subFlags64
          | .W32, false => .addFlags32 | .W32, true => .subFlags32
        let (vfl, s) := st3.emit2 flOp vn vi
        { s with flags := some vfl }
      else st3
      st4.writeReg rd vres (tyOfWidth w)
  | .addSubShift w op rd rn rm sh amt => do
      let isSub := match op with | .SUB | .SUBS => true | _ => false
      let setFlags := op.setsFlags
      let (vn, st1) ← st.readRegW w rn
      let (vm0, st2) ← st1.readRegW w rm
      let (vm, st3) ← liftShiftImm st2 w sh amt vm0
      let resOp : PureOp := match w, isSub with
        | .W64, false => .add64 | .W64, true => .sub64
        | .W32, false => .add32 | .W32, true => .sub32
      let (vres, st4) := st3.emit2 resOp vn vm
      let st5 := if setFlags then
        let flOp : PureOp := match w, isSub with
          | .W64, false => .addFlags64 | .W64, true => .subFlags64
          | .W32, false => .addFlags32 | .W32, true => .subFlags32
        let (vfl, s) := st4.emit2 flOp vn vm
        { s with flags := some vfl }
      else st4
      st5.writeReg rd vres (tyOfWidth w)
  | .logicalImm w op rd rn mask => do
      let (vn, st1) ← st.readRegW w rn
      let (vi, st2) := match w with
        | .W64 => st1.emit0 (.const64 mask)
        | .W32 => st1.emit0 (.const32 (mask.truncate 32))
      let resOp : Option PureOp := match w, op with
        | .W64, .AND | .W64, .ANDS => some .and64
        | .W64, .ORR => some .or64
        | .W64, .EOR => some .xor64
        | .W32, .AND | .W32, .ANDS => some .and32
        | .W32, .ORR => some .or32
        | .W32, .EOR => some .xor32
        | _, _ => none
      let rop ← resOp
      let (vres, st3) := st2.emit2 rop vn vi
      let st4 := match op with
        | .ANDS =>
            let flOp := match w with | .W64 => PureOp.andFlags64 | .W32 => PureOp.andFlags32
            let (vfl, s) := st3.emit2 flOp vn vi
            { s with flags := some vfl }
        | _ => st3
      st4.writeReg rd vres (tyOfWidth w)
  | .logicalShift w op rd rn rm sh amt => do
      let (vn, st1) ← st.readRegW w rn
      let (vm0, st2) ← st1.readRegW w rm
      let (vm, st3) ← liftShiftImm st2 w sh amt vm0
      let resOp : Option PureOp := match w, op with
        | .W64, .AND | .W64, .ANDS => some .and64
        | .W64, .ORR => some .or64
        | .W64, .EOR => some .xor64
        | .W64, .BIC => some .bic64
        | .W32, .AND | .W32, .ANDS => some .and32
        | .W32, .ORR => some .or32
        | .W32, .EOR => some .xor32
        | .W32, .BIC => some .bic32
        | _, _ => none
      let rop ← resOp
      let (vres, st4) := st3.emit2 rop vn vm
      let st5 := match op with
        | .ANDS =>
            let flOp := match w with | .W64 => PureOp.andFlags64 | .W32 => PureOp.andFlags32
            let (vfl, s) := st4.emit2 flOp vn vm
            { s with flags := some vfl }
        | _ => st4
      st5.writeReg rd vres (tyOfWidth w)
  | .moveWide w .MOVZ rd imm16 hw => do
      let val64 : BitVec 64 := (imm16.zeroExtend 64) <<< hw
      let (vres, st1) := match w with
        | .W64 => st.emit0 (.const64 val64)
        | .W32 => st.emit0 (.const32 (val64.truncate 32))
      st1.writeReg rd vres (tyOfWidth w)
  | .condSelect w op rd rn rm cond => do
      let fId ← st.flags
      let (vn, st1) ← st.readRegW w rn
      let (vm, st2) ← st1.readRegW w rm
      let pop : Option PureOp := match w, op with
        | .W64, .CSEL  => some (.csel64 cond)
        | .W32, .CSEL  => some (.csel32 cond)
        | .W64, .CSINC => some (.csinc64 cond)
        | .W32, .CSINC => some (.csinc32 cond)
        | .W64, .CSINV => some (.csinv64 cond)
        | .W64, .CSNEG => some (.csneg64 cond)
        | _, _ => none
      let p ← pop
      let (vres, st3) := st2.emit3 p vn vm fId
      st3.writeReg rd vres (tyOfWidth w)
  | .ldr rw mw signed rt addr => do
      let (addrId, wb?, st1) ← liftAddrMode st addr
      let out64 : Bool := match rw with | .W64 => true | .W32 => false
      let (valId, st2) := st1.pushOp (.load mw signed out64 (toDeBruijn st1.nextId addrId))
      let st3 ← match wb? with
        | none => some st2
        | some (rn, wbId) =>
            if rt == rn then none else st2.writeReg rn wbId .i64
      st3.writeReg rt valId (tyOfWidth rw)
  | .str mw rt addr => do
      let (addrId, wb?, st1) ← liftAddrMode st addr
      let (valId, st2) ← match mw with
        | .X64 => st1.readReg64 rt
        | _    => st1.readReg32 rt
      let st3 := st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))
      match wb? with
      | none => some st3
      | some (rn, wbId) =>
          if rt == rn then none else st3.writeReg rn wbId .i64
  | _ => none

/-- Lift a list of straight-line instructions. -/
@[expose] def liftLeafInsts (st : LeafLiftState) : List Instr → Option LeafLiftState
  | [] => some st
  | i :: rest => do
      let st' ← liftLeafInst st i
      liftLeafInsts st' rest

/-- Gather De Bruijn indices for a list of `(Reg, Ty)` outputs (for jump args or return values). -/
@[expose] def liftReadRegList (st : LeafLiftState) :
    List (Reg × Ty) → Option (List Nat × LeafLiftState)
  | [] => some ([], st)
  | (r, ty) :: rest => do
      let (id, st1) ← match ty with
        | .i64 => st.readReg64 r
        | .i32 => st.readReg32 r
        | _ => none
      let (restIds, st2) ← liftReadRegList st1 rest
      some (id :: restIds, st2)

/-- Gather jump arguments for target block `bid` according to `hints.blockIns[bid]?`. -/
@[expose] def liftJumpArgs (hints : LeafHints) (st : LeafLiftState) (bid : Nat) :
    Option (List Nat × LeafLiftState) := do
  let bin ← hints.blockIns[bid]?
  let (regIds, st1) ← liftReadRegList st bin.regs
  let allIds ← if bin.hasFlags then
    match st1.flags with
    | some fid => some (regIds ++ [fid])
    | none => none
  else some regIds
  some (allIds.map (toDeBruijn st1.nextId), st1)

/-- Resolve signed PC-relative branch offset `pcOff + imm` into a target `BlockId`. -/
@[expose] def resolveBranchTarget (m : MachCFG) (pcOff : Nat) (imm : BitVec 64) : Option Nat :=
  let target : BitVec 64 := BitVec.ofNat 64 pcOff + imm
  m.findBlockByOff target.toNat

/-- Lift a basic-block terminator at `termOff = b.startOff + 4 * b.insts.length`. -/
@[expose] def liftLeafTerm (m : MachCFG) (hints : LeafHints) (st : LeafLiftState)
    (termOff : Nat) (term : Instr) : Option (Term × LeafLiftState) :=
  match term with
  | .ret .x30 => do
      let (retIds, st1) ← liftReadRegList st hints.retRegs
      some (.ret (retIds.map (toDeBruijn st1.nextId)), st1)
  | .b imm => do
      let tgt ← resolveBranchTarget m termOff imm
      let (args, st1) ← liftJumpArgs hints st tgt
      some (.jump tgt args, st1)
  | .bCond cond imm => do
      let fId ← st.flags
      let tBid ← resolveBranchTarget m termOff imm
      let fBid ← m.findBlockByOff (termOff + 4)
      let (tArgs, st1) ← liftJumpArgs hints st tBid
      let (fArgs, st2) ← liftJumpArgs hints st1 fBid
      let tArgsAdj := tArgs.map (fun d => d + (st2.nextId - st1.nextId))
      some (.condBr (.flags cond (toDeBruijn st2.nextId fId)) tBid tArgsAdj fBid fArgs, st2)
  | .cbz w isNonZero rt imm => do
      let (vId, st0) ← st.readRegW w rt
      let tBid ← resolveBranchTarget m termOff imm
      let fBid ← m.findBlockByOff (termOff + 4)
      let (tArgs, st1) ← liftJumpArgs hints st0 tBid
      let (fArgs, st2) ← liftJumpArgs hints st1 fBid
      let tArgsAdj := tArgs.map (fun d => d + (st2.nextId - st1.nextId))
      let cond := match w, isNonZero with
        | .W64, false => Cond.eqZero64 (toDeBruijn st2.nextId vId)
        | .W64, true  => Cond.neZero64 (toDeBruijn st2.nextId vId)
        | .W32, false => Cond.eqZero32 (toDeBruijn st2.nextId vId)
        | .W32, true  => Cond.neZero32 (toDeBruijn st2.nextId vId)
      some (.condBr cond tBid tArgsAdj fBid fArgs, st2)
  | .tbz _ isNonZero rt bit imm => do
      let (vId, st0) ← st.readReg64 rt
      let tBid ← resolveBranchTarget m termOff imm
      let fBid ← m.findBlockByOff (termOff + 4)
      let (tArgs, st1) ← liftJumpArgs hints st0 tBid
      let (fArgs, st2) ← liftJumpArgs hints st1 fBid
      let tArgsAdj := tArgs.map (fun d => d + (st2.nextId - st1.nextId))
      let cond := match isNonZero with
        | false => Cond.bitZero64 (toDeBruijn st2.nextId vId) bit
        | true  => Cond.bitOne64 (toDeBruijn st2.nextId vId) bit
      some (.condBr cond tBid tArgsAdj fBid fArgs, st2)
  | _ => none

/-- Initialize a `LeafLiftState` from a `BlockInHint`, checking all entry regs are valid GPRs `< 31`
    with distinct indices. -/
@[expose] def initBlockStateAux : Nat → List (Reg × Ty) → RegTree (Option (Nat × Ty)) →
    Option (RegTree (Option (Nat × Ty)))
  | _, [], t => some t
  | id, (.gpr idx, ty) :: rest, t =>
      if decide (idx.toNat < 31) && (ty == .i64 || ty == .i32) && (t.get idx.toNat).isNone then
        initBlockStateAux (id + 1) rest (t.set (some (id, ty)) idx.toNat)
      else
        none
  | _, _, _ => none

/-- Initialize `LeafLiftState` and parameter type list for a block from `bin : BlockInHint`. -/
@[expose] def initBlockState (bin : BlockInHint) : Option (LeafLiftState × List Ty) := do
  let gpr0 ← initBlockStateAux 0 bin.regs (RegTree.mk32 none)
  let n := bin.regs.length
  let baseTys := bin.regs.map Prod.snd
  if bin.hasFlags then
    some ({ gpr := gpr0, flags := some n, nextId := n + 1, revOps := [] }, baseTys ++ [.flags])
  else
    some ({ gpr := gpr0, flags := none, nextId := n, revOps := [] }, baseTys)

/-- Lift a single `MachBlock` at index `bid`. -/
@[expose] def liftLeafBlock (m : MachCFG) (hints : LeafHints) (bid : Nat) (b : MachBlock) :
    Option BasicBlock := do
  let bin ← hints.blockIns[bid]?
  let (st0, paramTys) ← initBlockState bin
  let st1 ← liftLeafInsts st0 b.insts
  let (term, st2) ← liftLeafTerm m hints st1 (b.startOff + 4 * b.insts.length) b.term
  some { params := paramTys, ops := st2.revOps.reverse, term := term }

/-- Lift all blocks of `m` in index order. -/
@[expose] def liftLeafBlocks (m : MachCFG) (hints : LeafHints) :
    Nat → List MachBlock → Option (List BasicBlock)
  | _, [] => some []
  | bid, b :: rest => do
      let irb ← liftLeafBlock m hints bid b
      let irRest ← liftLeafBlocks m hints (bid + 1) rest
      some (irb :: irRest)

/-- Complete Layer-1a frameless-leaf lifter: `MachCFG + LeafHints → Option IRFn`. -/
@[expose] def liftLeaf (m : MachCFG) (hints : LeafHints) : Option IRFn := do
  if hints.blockIns.length != m.blocks.length then none
  let entryBin ← hints.blockIns[m.entry]?
  let entryBlock ← m.blocks[m.entry]?
  if entryBlock.startOff != 0 then none
  if entryBin.hasFlags then none
  let irBlocks ← liftLeafBlocks m hints 0 m.blocks
  some {
    name := ""
    entry := m.entry
    params := entryBin.regs.map Prod.snd
    retTys := hints.retRegs.map Prod.snd
    allocas := []
    blocks := irBlocks
  }

/-- Combined Layer-1b + Layer-1a certification predicate checked per function by `decide +kernel`. -/
@[expose] def checkLeafDecompiled (atom : CodeAtom) (m : MachCFG) (hints : LeafHints) (fn : IRFn) :
    Bool :=
  checkMachAtom atom m && (liftLeaf m hints == some fn)

end VDec.Lift
