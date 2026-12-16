/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.LeafCore

/-!
# ALU Instruction Soundness for the Frameless-Leaf Lifter (`VDec.Lift.LeafAluSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - Pure-run bridges: `atomOff_add4`, `atomOff_addImm`, `writeReg_revOps`, `stateRel_writeRegW`,
    `readRegW_run`, `pureRun_exec`.
  - Per-family ALU soundness lemmas (`moveWide`, `addSubImm`, `addSubShift`, `logicalImm`,
    `logicalShift`, `condSelect`).
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Address, Slice, Memory, & PureRun Bridges -/

theorem atomOff_add4 (base : BitVec 64) (off : Nat) :
    (base + BitVec.ofNat 64 off) + 4#64 = base + BitVec.ofNat 64 (off + 4) := by
  rw [BitVec.add_assoc]; congr 1
  apply BitVec.eq_of_toNat_eq; simp [BitVec.toNat_add, BitVec.toNat_ofNat]

theorem atomOff_addImm (base : BitVec 64) (off : Nat) (imm : BitVec 64) :
    (base + BitVec.ofNat 64 off) + imm =
      base + BitVec.ofNat 64 (BitVec.ofNat 64 off + imm).toNat := by
  rw [BitVec.add_assoc]; congr 1
  apply BitVec.eq_of_toNat_eq; simp

theorem delta_cons (op : Op) {xs base : List Op}
    (h : ∃ d, xs = d ++ base) : ∃ d, (op :: xs) = d ++ base :=
  let ⟨d, hd⟩ := h; ⟨op :: d, by rw [hd]; rfl⟩

theorem writeReg_revOps {st st' : LeafLiftState} {rd : Reg} {id : Nat} {ty : Ty}
    (hw : st.writeReg rd id ty = some st') :
    st'.revOps = st.revOps ∧ st'.nextId = st.nextId ∧ st'.flags = st.flags := by
  cases rd with
  | sp => simp [LeafLiftState.writeReg] at hw
  | xzr => simp only [LeafLiftState.writeReg, Option.some.injEq] at hw; subst hw; exact ⟨rfl, rfl, rfl⟩
  | gpr idx =>
    simp only [LeafLiftState.writeReg] at hw
    split at hw
    · simp only [Option.some.injEq] at hw; subst hw; exact ⟨rfl, rfl, rfl⟩
    · cases hw

theorem stateRel_writeRegW {st st' : LeafLiftState} {env : List Val} {rb : MachineRegs}
    {w : RegWidth} {rd : Reg} {id : Nat} {val64 : BitVec 64}
    (hrel : StateRel st env rb)
    (hw : st.writeReg rd id (tyOfWidth w) = some st')
    (hlt : id < st.nextId)
    (hval : match w with
      | .W64 => envGet env (toDeBruijn st.nextId id) = .i64 val64
      | .W32 => envGet env (toDeBruijn st.nextId id) = .i32 (val64.truncate 32)) :
    StateRel st' env (rb.writeReg w rd val64) ∧ AbiLoopPreserved rb (rb.writeReg w rd val64) := by
  cases w with
  | W64 => exact stateRel_writeReg_64 hrel hw hlt hval
  | W32 => exact stateRel_writeReg_32 hrel hw hlt hval

def readRegW_run {st st' : LeafLiftState} {rb : MachineRegs}
    {w : RegWidth} {r : Reg} {id : Nat}
    (hr : st.readRegW w r = some (id, st')) :
    PureRun st st' rb (fun env' =>
      id < st'.nextId ∧
      match w with
      | .W64 => envGet env' (toDeBruijn st'.nextId id) = .i64 (rb.readReg64 r)
      | .W32 => envGet env' (toDeBruijn st'.nextId id) = .i32 (rb.readReg32 r)) := by
  cases w with
  | W64 => exact readReg64_run hr
  | W32 => exact readReg32_run hr

theorem pureRun_exec {st st' : LeafLiftState} {rb : MachineRegs} {Q : List Val → Prop}
    {delta opsTail : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (pr : PureRun st st' rb Q)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k) :
    ∃ env', StateRel st' env' rb ∧
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
      Q env' ∧
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P k := by
  have hdeq : delta = pr.delta := List.append_cancel_right (hrev.symm.trans pr.revOps_eq)
  subst hdeq
  exact pr.run env P opsTail k hrel hwp

private theorem setPState_writeReg_comm (rb : MachineRegs) (ps : PState)
    (w : RegWidth) (rd : Reg) (val64 : BitVec 64) :
    (rb.setPState ps).writeReg w rd val64 = applyOptPState (rb.writeReg w rd val64) (some ps) := by
  cases w <;> cases rd with
  | sp => rfl
  | xzr => rfl
  | gpr idx =>
    simp only [MachineRegs.writeReg, MachineRegs.writeReg64, applyOptPState, MachineRegs.setPState]
    cases idx using fin32_elim <;> rfl

/-- Generic binary ALU + optional flags + writeReg finish helper. -/
private theorem finishBinAlu {stBase stEnd : LeafLiftState} {envBase : List Val}
    {rb : MachineRegs} {P : SepProp} {opsTail : List Op} {k : List Val → SepProp → Prop}
    {w : RegWidth} {rd : Reg} {vn vm : Nat} {resOp : PureOp} {flOp? : Option PureOp}
    {delta : List Op} {val64 : BitVec 64} {optPs : Option PState}
    (hrelBase : StateRel stBase envBase rb)
    (hvn_lt : vn < stBase.nextId) (hvm_lt : vm < stBase.nextId)
    (hres_eq : match w with
      | .W64 => evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i64 val64
      | .W32 => evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i32 (val64.truncate 32))
    (hfl_eq : match flOp?, optPs with
      | none, none => True
      | some fop, some ps => evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase fop
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .flags ps
      | _, _ => False)
    (hw : let p3 := stBase.emit2 resOp vn vm
          let st4 := match flOp? with
            | some fop => let pf := p3.2.emit2 fop vn vm; { pf.2 with flags := some pf.1 }
            | none => p3.2
          st4.writeReg rd p3.1 (tyOfWidth w) = some stEnd)
    (hrev : stEnd.revOps = delta ++ stBase.revOps)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) envBase P k) :
    ∃ env', StateRel stEnd env' (applyOptPState (rb.writeReg w rd val64) optPs) ∧
      AbiLoopPreserved rb (applyOptPState (rb.writeReg w rd val64) optPs) ∧
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P k := by
  cases flOp? with
  | none =>
    cases optPs with
    | some _ => cases hfl_eq
    | none =>
      dsimp only at hw
      obtain ⟨hwr_rev, _, _⟩ := writeReg_revOps hw
      have pr := emit2_run stBase rb resOp vn vm
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        pureRun_exec pr (hrev.symm.trans hwr_rev).symm hrelBase hwp
      have hres1 := hvrval1 _ _ (fun h => hpres1 vn h) (fun h => hpres1 vm h) hvn_lt hvm_lt
      cases w with
      | W64 =>
        obtain ⟨hrel2, hloop2⟩ := stateRel_writeReg_64 hrel1 hw hvr1 (hres1.trans hres_eq)
        exact ⟨env1, hrel2, hloop2, hwp1⟩
      | W32 =>
        obtain ⟨hrel2, hloop2⟩ := stateRel_writeReg_32 hrel1 hw hvr1 (hres1.trans hres_eq)
        exact ⟨env1, hrel2, hloop2, hwp1⟩
  | some fop =>
    cases optPs with
    | none => cases hfl_eq
    | some ps =>
      dsimp only at hw
      obtain ⟨hwr_rev, _, _⟩ := writeReg_revOps hw
      let p3 := stBase.emit2 resOp vn vm
      let pf := p3.2.emit2 fop vn vm
      have pr3 := emit2_run stBase rb resOp vn vm
      have prf := emit2_run p3.2 rb fop vn vm
      have pr := PureRun.bind pr3 prf
      have hrev_f : pf.2.revOps = delta ++ stBase.revOps := by
        simpa [p3, pf] using (hrev.symm.trans hwr_rev).symm
      obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hvr1, hvrval1⟩, hpres12⟩, ⟨hvf2, hvfval2⟩⟩, hwp2⟩ :=
        pureRun_exec pr hrev_f hrelBase hwp
      have hvn1 : vn < p3.2.nextId := Nat.lt_of_lt_of_le hvn_lt pr3.nextId_le
      have hvm1 : vm < p3.2.nextId := Nat.lt_of_lt_of_le hvm_lt pr3.nextId_le
      have hvn_e1 : envGet env1 (toDeBruijn p3.2.nextId vn) = envGet envBase (toDeBruijn stBase.nextId vn) := by
        have := hpres12 vn hvn1; rw [← this, hpres2 vn hvn_lt]
      have hvm_e1 : envGet env1 (toDeBruijn p3.2.nextId vm) = envGet envBase (toDeBruijn stBase.nextId vm) := by
        have := hpres12 vm hvm1; rw [← this, hpres2 vm hvm_lt]
      have hres1 := hvrval1 _ _ (fun _ => hvn_e1) (fun _ => hvm_e1) hvn_lt hvm_lt
      have hres2 : envGet env2 (toDeBruijn pf.2.nextId p3.1) =
          evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase resOp
            [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] := by
        rw [hpres12 p3.1 hvr1, hres1]
      have hfl2 := hvfval2 _ _ (fun _ => hpres2 vn hvn_lt) (fun _ => hpres2 vm hvm_lt) hvn1 hvm1
      rw [hfl_eq] at hfl2
      have hrel_ps := stateRel_setFlags hrel2 hvf2 hfl2
      have hvr2 : p3.1 < pf.2.nextId := Nat.lt_of_lt_of_le hvr1 prf.nextId_le
      cases w with
      | W64 =>
        obtain ⟨hrel_end, hloop_w⟩ := stateRel_writeReg_64 hrel_ps hw hvr2 (hres2.trans hres_eq)
        have hcomm : (rb.setPState ps).writeReg64 rd val64 = applyOptPState (rb.writeReg .W64 rd val64) (some ps) :=
          setPState_writeReg_comm rb ps .W64 rd val64
        rw [hcomm] at hrel_end hloop_w
        exact ⟨env2, hrel_end, (setPState_preserves_abiLoop rb ps).trans hloop_w, hwp2⟩
      | W32 =>
        obtain ⟨hrel_end, hloop_w⟩ := stateRel_writeReg_32 hrel_ps hw hvr2 (hres2.trans hres_eq)
        have hcomm : (rb.setPState ps).writeReg32 rd (val64.truncate 32) = applyOptPState (rb.writeReg .W32 rd val64) (some ps) := by
          simpa [MachineRegs.writeReg, MachineRegs.writeReg32] using setPState_writeReg_comm rb ps .W32 rd val64
        rw [hcomm] at hrel_end hloop_w
        exact ⟨env2, hrel_end, (setPState_preserves_abiLoop rb ps).trans hloop_w, hwp2⟩

/-! ## 4. Per-Instruction-Family Soundness Lemmas -/

theorem liftLeafInst_moveWide_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {w : RegWidth} {op : MoveWideOp} {rd : Reg} {imm16 : BitVec 16} {hw : Nat}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.moveWide w op rd imm16 hw) = true)
    (hlift : liftLeafInst st (.moveWide w op rd imm16 hw) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
  cases op with
  | MOVN | MOVK => simp [liftLeafInst] at hlift
  | MOVZ =>
    unfold liftLeafInst at hlift; dsimp only at hlift
    obtain ⟨hwr_rev, _, _⟩ := writeReg_revOps hlift
    cases w with
    | W64 =>
      let immVal : BitVec 64 := (imm16.zeroExtend 64) <<< hw
      have pr := emit0_run st rb (.const64 immVal)
      obtain ⟨env1, hrel1, _, ⟨hid1, hval1⟩, hwp1⟩ := pureRun_exec pr (hrev.symm.trans hwr_rev).symm hrel hwp
      obtain ⟨hrel2, hloop⟩ := stateRel_writeReg_64 hrel1 hlift hid1 hval1
      have heval : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.moveWide .W64 .MOVZ rd imm16 hw) rb =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rd immVal) := by
        dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg, immVal]
        rw [atomOff_add4]
      exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
        (hcont env1 P (rb.writeReg64 rd immVal) hrel2 hloop hwp1)
    | W32 =>
      let immVal : BitVec 64 := (imm16.zeroExtend 64) <<< hw
      let imm32 : BitVec 32 := immVal.truncate 32
      have pr := emit0_run st rb (.const32 imm32)
      obtain ⟨env1, hrel1, _, ⟨hid1, hval1⟩, hwp1⟩ := pureRun_exec pr (hrev.symm.trans hwr_rev).symm hrel hwp
      obtain ⟨hrel2, hloop⟩ := stateRel_writeReg_32 hrel1 hlift hid1 hval1
      have heval : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.moveWide .W32 .MOVZ rd imm16 hw) rb =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg32 rd imm32) := by
        dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg, MachineRegs.writeReg32, immVal, imm32]
        rw [atomOff_add4]
      exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
        (hcont env1 P (rb.writeReg32 rd imm32) hrel2 hloop hwp1)

theorem liftLeafInst_addSubImm_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {w : RegWidth} {op : AddSubOp} {rd rn : Reg} {imm12 : BitVec 12} {shift12 : Bool}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.addSubImm w op rd rn imm12 shift12) = true)
    (hlift : liftLeafInst st (.addSubImm w op rd rn imm12 shift12) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
  let immVal : BitVec 64 := (imm12.zeroExtend 64) <<< (if shift12 then 12 else 0)
  have himm_eq : (imm12.zeroExtend 64) <<< (if shift12 then 12 else 0) =
      (if shift12 then (imm12.zeroExtend 64) <<< 12 else imm12.zeroExtend 64) := by
    cases shift12 <;> simp
  have hfin_all : ∀ (w' : RegWidth) (st1 : LeafLiftState) (vn : Nat) (constOp : PureOp),
      (match w' with | .W64 => constOp = .const64 immVal | .W32 => constOp = .const32 (immVal.truncate 32)) →
      checkMachInst atom off (.addSubImm w' op rd rn imm12 shift12) = true →
      st.readRegW w' rn = some (vn, st1) →
      (let p2 := st1.emit0 constOp
       let isSub := match op with | .SUB | .SUBS => true | _ => false
       let resOp : PureOp := match w', isSub with
         | .W64, false => .add64 | .W64, true => .sub64
         | .W32, false => .add32 | .W32, true => .sub32
       let p3 := p2.2.emit2 resOp vn p2.1
       let st4 := if op.setsFlags then
         let flOp : PureOp := match w', isSub with
           | .W64, false => .addFlags64 | .W64, true => .subFlags64
           | .W32, false => .addFlags32 | .W32, true => .subFlags32
         let pf := p3.2.emit2 flOp vn p2.1
         { pf.2 with flags := some pf.1 }
       else p3.2
       st4.writeReg rd p3.1 (tyOfWidth w') = some st') →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ P) post := by
    intro w' st1 vn constOp hcop hchk' hr hwr_eq
    obtain ⟨ha', hb', hnone', hdec'⟩ := checkMachInst_spec hchk'
    let awc' := evalAddSubNoCarry w' op (rb.readReg w' rn) immVal
    have pr1 := readRegW_run (rb := rb) hr
    have pr2 := emit0_run st1 rb constOp
    have pr12 := PureRun.bind pr1 pr2
    have hst'_delta : ∃ dTail, st'.revOps = dTail ++ (st1.emit0 constOp).2.revOps := by
      obtain ⟨hwr, _, _⟩ := writeReg_revOps hwr_eq
      rw [hwr]
      cases w' <;> cases op <;> simp only [AddSubOp.setsFlags, LeafLiftState.emit0, LeafLiftState.emit2, LeafLiftState.pushOp]
      all_goals repeat (first | exact ⟨[], rfl⟩ | apply delta_cons)
    rcases hst'_delta with ⟨dTail, hdTail⟩
    have hdeq : delta = dTail ++ pr12.delta :=
      List.append_cancel_right (hrev.symm.trans (by rw [hdTail, pr12.revOps_eq, List.append_assoc]))
    subst hdeq
    rw [List.reverse_append, List.append_assoc] at hwp
    obtain ⟨env2, hrel2, _, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvi2, hvival2⟩⟩, hwp2⟩ :=
      pureRun_exec pr12 pr12.revOps_eq hrel hwp
    have hvn2 : vn < (st1.emit0 constOp).2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
    have hfin : ∃ env', StateRel st' env' (applyOptPState (rb.writeReg w' rd awc'.1) awc'.2) ∧
        AbiLoopPreserved rb (applyOptPState (rb.writeReg w' rd awc'.1) awc'.2) ∧
        wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P k := by
      cases w' <;> cases op
      all_goals
        subst hcop
        have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
        dsimp only [AddSubOp.setsFlags] at hwr_eq
        first
        | exact finishBinAlu (flOp? := none) (optPs := none) hrel2 hvn2 hvi2
            (by rw [hvn_e2, hvival2]; simp [awc', evalPureOp, evalAddSubNoCarry, MachineRegs.readReg, MachineRegs.readReg32])
            trivial hwr_eq hdTail hwp2
        | exact finishBinAlu (flOp? := some _) (optPs := some _) hrel2 hvn2 hvi2
            (by rw [hvn_e2, hvival2]; simp [awc', evalPureOp, evalAddSubNoCarry, MachineRegs.readReg, MachineRegs.readReg32])
            (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
            hwr_eq hdTail hwp2
    obtain ⟨env', hrel', hloop', hwp'⟩ := hfin
    refine step_atom_pure_noReloc hctx ha' hb' hnone' hatom_align hdec' ?_
      (hcont env' P _ hrel' hloop' hwp')
    dsimp only [evalPureInstr?, evalAddSubImmPure, awc', immVal]
    rw [← himm_eq, atomOff_add4]
  cases w with
  | W64 =>
    unfold liftLeafInst at hlift
    cases hr : st.readRegW .W64 rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      exact hfin_all .W64 st1 vn (.const64 immVal) rfl hchk hr hlift
  | W32 =>
    unfold liftLeafInst at hlift
    cases hr : st.readRegW .W32 rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      exact hfin_all .W32 st1 vn (.const32 (immVal.truncate 32)) rfl hchk hr hlift

theorem liftLeafInst_addSubShift_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {w : RegWidth} {op : AddSubOp} {rd rn rm : Reg} {sh : ShiftType} {amt : Nat}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.addSubShift w op rd rn rm sh amt) = true)
    (hlift : liftLeafInst st (.addSubShift w op rd rn rm sh amt) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
  let y := Arm64.shiftVal w (rb.readReg w rm) sh amt
  let awc := evalAddSubNoCarry w op (rb.readReg w rn) y
  unfold liftLeafInst at hlift
  cases hr1 : st.readRegW w rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    cases hr2 : st1.readRegW w rm with
    | none => simp [hr2] at hlift
    | some p2 =>
      rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hlift
      cases hsh : liftShiftImm st2 w sh amt vm0 with
      | none => simp [hsh] at hlift
      | some p3 =>
        rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hlift
        have pr1 := readRegW_run (rb := rb) hr1
        have pr2 := readRegW_run (rb := rb) hr2
        have pr3 := liftShiftImm_run (rb := rb) hsh
        have pr123 := PureRun.bind (PureRun.bind pr1 pr2) pr3
        have hdTail : ∃ dTail, st'.revOps = dTail ++ st3.revOps := by
          obtain ⟨hwr, _, _⟩ := writeReg_revOps hlift
          rw [hwr]
          cases w <;> cases op <;> simp only [AddSubOp.setsFlags, LeafLiftState.emit2, LeafLiftState.pushOp]
          all_goals repeat (first | exact ⟨[], rfl⟩ | apply delta_cons)
        rcases hdTail with ⟨dTail, hdTail⟩
        have hdeq : delta = dTail ++ pr123.delta :=
          List.append_cancel_right (hrev.symm.trans (by rw [hdTail, pr123.revOps_eq, List.append_assoc]))
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env3, hrel3, _, ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm0, hvm0val⟩⟩, hpres23⟩, hshval⟩, hwp3⟩ :=
          pureRun_exec pr123 pr123.revOps_eq hrel hwp
        have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
        have hvn3 : vn < st3.nextId := Nat.lt_of_lt_of_le hvn2 pr3.nextId_le
        have hfin : ∃ env', StateRel st' env' (applyOptPState (rb.writeReg w rd awc.1) awc.2) ∧
            AbiLoopPreserved rb (applyOptPState (rb.writeReg w rd awc.1) awc.2) ∧
            wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P k := by
          cases w <;> cases op
          all_goals
            have hvn_e3 := (hpres23 vn hvn2).trans ((hpres12 vn hvn1).trans hvnval1)
            have hvm0_e3 := (hpres23 vm0 hvm0).trans hvm0val
            obtain ⟨hvm3, hvm_e3⟩ := hshval (rb.readReg64 rm) hvm0 hvm0_e3
            dsimp only [AddSubOp.setsFlags] at hlift
            first
            | exact finishBinAlu (flOp? := none) (optPs := none) hrel3 hvn3 hvm3
                (by rw [hvn_e3, hvm_e3]; simp [awc, y, evalPureOp, evalAddSubNoCarry, MachineRegs.readReg, MachineRegs.readReg32])
                trivial hlift hdTail hwp3
            | exact finishBinAlu (flOp? := some _) (optPs := some _) hrel3 hvn3 hvm3
                (by rw [hvn_e3, hvm_e3]; simp [awc, y, evalPureOp, evalAddSubNoCarry, MachineRegs.readReg, MachineRegs.readReg32])
                (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
                hlift hdTail hwp3
        obtain ⟨env', hrel', hloop', hwp'⟩ := hfin
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env' P _ hrel' hloop' hwp')
        dsimp only [evalPureInstr?, evalAddSubShiftPure, y, awc]
        rw [atomOff_add4]

theorem liftLeafInst_logicalImm_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {w : RegWidth} {op : LogicalOp} {rd rn : Reg} {mask : BitVec 64}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.logicalImm w op rd rn mask) = true)
    (hlift : liftLeafInst st (.logicalImm w op rd rn mask) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
  let lg := evalLogicalPure w op (rb.readReg w rn) mask
  let rbNext := applyOptPState (rb.writeReg w rd lg.1) lg.2
  unfold liftLeafInst at hlift
  cases hr : st.readRegW w rn with
  | none => simp [hr] at hlift
  | some p =>
    rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
    have pr1 := readRegW_run (rb := rb) hr
    have pr2 := emit0_run st1 rb (match w with | .W64 => .const64 mask | .W32 => .const32 (mask.truncate 32))
    have pr12 := PureRun.bind pr1 pr2
    let p2 := st1.emit0 (match w with | .W64 => .const64 mask | .W32 => .const32 (mask.truncate 32))
    cases w <;> cases op <;> try simp [reduceCtorEq] at hlift
    all_goals
      obtain ⟨hwr, _, _⟩ := writeReg_revOps hlift
      have hdTail : ∃ dTail, st'.revOps = dTail ++ p2.2.revOps := by
        rw [hwr]; simp only [p2, LeafLiftState.emit0, LeafLiftState.emit2, LeafLiftState.pushOp]
        repeat (first | exact ⟨[], rfl⟩ | apply delta_cons)
      rcases hdTail with ⟨dTail, hdTail⟩
      have hdeq : delta = dTail ++ pr12.delta := by
        have h1 : st'.revOps = (dTail ++ pr12.delta) ++ st.revOps := by
          rw [hdTail]; dsimp only [p2]; rw [pr12.revOps_eq, List.append_assoc]
        exact List.append_cancel_right (hrev.symm.trans h1)
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env2, hrel2, _, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvi2, hvival2⟩⟩, hwp2⟩ :=
        pureRun_exec pr12 pr12.revOps_eq hrel hwp
      have hvn2 : vn < p2.2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
      have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
      have hfin : ∃ env', StateRel st' env' rbNext ∧
          AbiLoopPreserved rb rbNext ∧
          wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P k := by
        first
        | exact finishBinAlu (flOp? := none) (optPs := none) hrel2 hvn2 hvi2
            (by rw [hvn_e2, hvival2]; simp [lg, evalPureOp, evalLogicalPure, MachineRegs.readReg, MachineRegs.readReg32,
              BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_or, BitVec.setWidth_xor,
              BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
            trivial hlift hdTail hwp2
        | exact finishBinAlu (flOp? := some _) (optPs := some _) hrel2 hvn2 hvi2
            (by rw [hvn_e2, hvival2]; simp [lg, evalPureOp, evalLogicalPure, MachineRegs.readReg, MachineRegs.readReg32,
              BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
            (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
              BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
            hlift hdTail hwp2
      obtain ⟨env', hrel', hloop', hwp'⟩ := hfin
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env' P _ hrel' hloop' hwp')
      dsimp only [evalPureInstr?, evalLogicalImmPure, rbNext, lg]
      rw [atomOff_add4]

theorem liftLeafInst_logicalShift_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {w : RegWidth} {op : LogicalOp} {rd rn rm : Reg} {sh : ShiftType} {amt : Nat}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.logicalShift w op rd rn rm sh amt) = true)
    (hlift : liftLeafInst st (.logicalShift w op rd rn rm sh amt) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
  let y := Arm64.shiftVal w (rb.readReg w rm) sh amt
  let lg := evalLogicalPure w op (rb.readReg w rn) y
  let rbNext := applyOptPState (rb.writeReg w rd lg.1) lg.2
  unfold liftLeafInst at hlift
  cases hr1 : st.readRegW w rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    cases hr2 : st1.readRegW w rm with
    | none => simp [hr2] at hlift
    | some p2 =>
      rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hlift
      cases hsh : liftShiftImm st2 w sh amt vm0 with
      | none => simp [hsh] at hlift
      | some p3 =>
        rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hlift
        have pr1 := readRegW_run (rb := rb) hr1
        have pr2 := readRegW_run (rb := rb) hr2
        have pr3 := liftShiftImm_run (rb := rb) hsh
        have pr123 := PureRun.bind (PureRun.bind pr1 pr2) pr3
        cases w <;> cases op <;> try simp [reduceCtorEq] at hlift
        all_goals
          obtain ⟨hwr, _, _⟩ := writeReg_revOps hlift
          have hdTail : ∃ dTail, st'.revOps = dTail ++ st3.revOps := by
            rw [hwr]; simp only [LeafLiftState.emit2, LeafLiftState.pushOp]
            repeat (first | exact ⟨[], rfl⟩ | apply delta_cons)
          rcases hdTail with ⟨dTail, hdTail⟩
          have hdeq : delta = dTail ++ pr123.delta :=
            List.append_cancel_right (hrev.symm.trans (by rw [hdTail, pr123.revOps_eq, List.append_assoc]))
          subst hdeq
          rw [List.reverse_append, List.append_assoc] at hwp
          obtain ⟨env3, hrel3, _, ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm0, hvm0val⟩⟩, hpres23⟩, hshval⟩, hwp3⟩ :=
            pureRun_exec pr123 pr123.revOps_eq hrel hwp
          have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
          have hvn3 : vn < st3.nextId := Nat.lt_of_lt_of_le hvn2 pr3.nextId_le
          have hvn_e3 := (hpres23 vn hvn2).trans ((hpres12 vn hvn1).trans hvnval1)
          have hvm0_e3 := (hpres23 vm0 hvm0).trans hvm0val
          obtain ⟨hvm3, hvm_e3⟩ := hshval (rb.readReg64 rm) hvm0 hvm0_e3
          have hfin : ∃ env', StateRel st' env' rbNext ∧
              AbiLoopPreserved rb rbNext ∧
              wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P k := by
            first
            | exact finishBinAlu (flOp? := none) (optPs := none) hrel3 hvn3 hvm3
                (by rw [hvn_e3, hvm_e3]; simp [lg, y, evalPureOp, evalLogicalPure, MachineRegs.readReg, MachineRegs.readReg32,
                  BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_or, BitVec.setWidth_xor,
                  BitVec.setWidth_not, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                trivial hlift hdTail hwp3
            | exact finishBinAlu (flOp? := some _) (optPs := some _) hrel3 hvn3 hvm3
                (by rw [hvn_e3, hvm_e3]; simp [lg, y, evalPureOp, evalLogicalPure, MachineRegs.readReg, MachineRegs.readReg32,
                  BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                  BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                hlift hdTail hwp3
          obtain ⟨env', hrel', hloop', hwp'⟩ := hfin
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env' P _ hrel' hloop' hwp')
          dsimp only [evalPureInstr?, evalLogicalShiftPure, rbNext, y, lg]
          rw [atomOff_add4]

theorem liftLeafInst_condSelect_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {w : RegWidth} {op : CondSelectOp} {rd rn rm : Reg} {cond : CondCode}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.condSelect w op rd rn rm cond) = true)
    (hlift : liftLeafInst st (.condSelect w op rd rn rm cond) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
  unfold liftLeafInst at hlift
  cases hfl : st.flags with
  | none => simp [hfl] at hlift
  | some fId =>
    simp only [hfl, bind, Option.bind] at hlift
    cases hr1 : st.readRegW w rn with
    | none => simp [hr1] at hlift
    | some p1 =>
      rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
      cases hr2 : st1.readRegW w rm with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
        have pr1 := readRegW_run (rb := rb) hr1
        have pr2 := readRegW_run (rb := rb) hr2
        have pr12 := PureRun.bind pr1 pr2
        obtain ⟨hfId_lt, hfl_val⟩ := hrel.flags_ok fId hfl
        have hcsel_done : ∀ (pop : PureOp) (res : BitVec 64),
            ((st2.emit3 pop vn vm fId).2.writeReg rd (st2.emit3 pop vn vm fId).1 (tyOfWidth w) = some st') →
            (match w with
              | .W64 => evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase pop
                  [.i64 (rb.readReg64 rn), .i64 (rb.readReg64 rm), .flags rb.pstate] = .i64 res
              | .W32 => evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase pop
                  [.i32 (rb.readReg32 rn), .i32 (rb.readReg32 rm), .flags rb.pstate] = .i32 (res.truncate 32)) →
            evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.condSelect w op rd rn rm cond) rb =
              some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg w rd res) →
            Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (ctx ∗ regsOwn rb ∗ P) post := by
          intro pop res hw_cs hpop_eq heval
          obtain ⟨hwr, _, _⟩ := writeReg_revOps hw_cs
          have pr3 := emit3_run st2 rb pop vn vm fId
          have pr := PureRun.bind pr12 pr3
          obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm2, hvmval2⟩⟩, hpres23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
            pureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
          have hfId2 : fId < st2.nextId := Nat.lt_of_lt_of_le hfId_lt pr12.nextId_le
          have hfl3 : envGet env3 (toDeBruijn (st2.emit3 pop vn vm fId).2.nextId fId) = .flags rb.pstate := by
            rw [hpres3 fId hfId_lt]; exact hfl_val
          have hres := hvrval3 _ _ _
            (fun _ => (hpres23 vn hvn2).trans (hpres12 vn hvn1))
            (fun _ => hpres23 vm hvm2)
            (fun _ => hfl3) hvn2 hvm2 hfId2
          cases w with
          | W64 =>
            obtain ⟨hrel', hloop'⟩ := stateRel_writeReg_64 hrel3 hw_cs hvr3
              (by rw [hres, hvnval1, hvmval2]; exact hpop_eq)
            exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
              (hcont env3 P _ hrel' hloop' hwp3)
          | W32 =>
            obtain ⟨hrel', hloop'⟩ := stateRel_writeReg_32 hrel3 hw_cs hvr3
              (by rw [hres, hvnval1, hvmval2]; exact hpop_eq)
            exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
              (hcont env3 P _ hrel' hloop' hwp3)
        let cselRes : BitVec 64 :=
          if ConditionHolds cond rb.pstate then rb.readReg w rn
          else match op with
            | .CSEL  => rb.readReg w rm
            | .CSINC => rb.readReg w rm + 1#64
            | .CSINV => ~~~(rb.readReg w rm)
            | .CSNEG => 0#64 - rb.readReg w rm
        cases w <;> cases op <;> try simp [reduceCtorEq] at hlift
        all_goals
          exact hcsel_done _ cselRes hlift
            (by
              simp only [cselRes, evalPureOp, Val.as64, Val.as32, Val.asFlags, MachineRegs.readReg, MachineRegs.readReg32]
              try (cases ConditionHolds cond rb.pstate <;>
                simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_add,
                  BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]))
            (by dsimp only [evalPureInstr?, evalCondSelectPure, cselRes]; rw [atomOff_add4])

end VDec.Lift
