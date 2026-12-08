/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnAluArithSound
import ProofLib.VDec.Lift.LeafAluSound

/-!
# Function-Level Bitfield, Extended Add/Sub, & Data-Processing Soundness (`VDec.Lift.FnAluBitSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftFnInst_dataProc1_sound` (`rbit`, `clz`, `cls`)
  - `liftFnInst_dataProc3_sound` (`madd`, `msub`, `mul`)
  - `liftFnInst_bitfield_sound` (`ubfm`, `sbfm`, `bfm`)
  - `liftFnInst_addSubExt_sound` (`add`/`sub` extended register)
  - `liftFnInst_dataProc2_sound` (`udiv`, `sdiv`, variable shifts)
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

theorem liftFnInst_dataProc1_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : DataProc1Op} {rd rn : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .dataProc1 w op rd rn, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .dataProc1 w op rd rn, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W64 =>
    have h1_64 : ∀ (pop : PureOp) (res : BitVec 64),
        (do let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 pop rnId
            st2.writeGpr rd (.ssa resId .i64)) = some st' →
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop [.i64 (rb.readReg64 rn)] = .i64 res →
        evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc1 .W64 op rd rn) rb =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rd res) →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
      intro pop res hl hpop heval
      cases hr : st.readReg64 lay rn with
      | none => simp [hr] at hl
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hl
        obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
        have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
        have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb pop rnId
        have pr := pr1.bind pr2
        obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
        have hrel' := fnWriteGpr_stateRel (v := res) hrel2 hl hvr2 (by rw [symValDenotes64, hres, hrnval1]; exact hpop)
        exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
          (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
    cases op with
    | RBIT =>
      exact h1_64 .rbit64 (reverseBits (rb.readReg64 rn)) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | CLZ =>
      exact h1_64 .clz64 (BitVec.ofNat 64 (countLeadingZeros (rb.readReg64 rn))) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | CLS =>
      exact h1_64 .cls64 (BitVec.ofNat 64 (countLeadingSigns (rb.readReg64 rn))) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | REV =>
      exact h1_64 .rev64 (Arm64.rev64 (rb.readReg64 rn)) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | REV16 =>
      exact h1_64 .rev16_64 (Arm64.rev16_64 (rb.readReg64 rn)) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | REV32 =>
      exact h1_64 .rev32_64 (Arm64.rev32_64 (rb.readReg64 rn)) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
  | W32 =>
    have h1_32 : ∀ (pop : PureOp) (res : BitVec 32),
        (do let (rnId, st1) ← st.readReg32 rn
            let (resId, st2) := st1.emit1 pop rnId
            st2.writeGpr rd (.ssa resId .i32)) = some st' →
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop [.i32 (rb.readReg32 rn)] = .i32 res →
        evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc1 .W32 op rd rn) rb =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg32 rd res) →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
      intro pop res hl hpop heval
      cases hr : st.readReg32 rn with
      | none => simp [hr] at hl
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hl
        obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
        have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
        have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb pop rnId
        have pr := pr1.bind pr2
        obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
        have hrel' := fnWriteGpr32_stateRel (w := res) hrel2 hl hvr2 (by rw [hres, hrnval1]; exact hpop)
        exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
          (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
    cases op with
    | RBIT => exact h1_32 .rbit32 (reverseBits (rb.readReg32 rn)) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | CLZ => exact h1_32 .clz32 (BitVec.ofNat 32 (countLeadingZeros (rb.readReg32 rn))) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        congr 2
        have htr : (((rb.readReg64 rn).truncate 32).zeroExtend 64).truncate 32 = (rb.readReg64 rn).truncate 32 := by
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
        rw [htr]
        congr 2
        simp [BitVec.truncate_eq_setWidth])
    | CLS => exact h1_32 .cls32 (BitVec.ofNat 32 (countLeadingSigns (rb.readReg32 rn))) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        congr 2
        have htr : (((rb.readReg64 rn).truncate 32).zeroExtend 64).truncate 32 = (rb.readReg64 rn).truncate 32 := by
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
        rw [htr]
        congr 2
        simp [BitVec.truncate_eq_setWidth])
    | REV => exact h1_32 .rev32 ((Arm64.rev32_64 ((rb.readReg32 rn).zeroExtend 64)).truncate 32) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | REV16 => exact h1_32 .rev16_32 ((Arm64.rev16_64 ((rb.readReg32 rn).zeroExtend 64)).truncate 32) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc1Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | REV32 => simp at hlift

theorem liftFnInst_dataProc3_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : DataProc3Op} {rd rn rm ra : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .dataProc3 w op rd rn rm ra, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .dataProc3 w op rd rn rm ra, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  have h2_64 : ∀ (pop : PureOp) (res : BitVec 64),
      (do let (rnId, st1) ← st.readReg64 lay rn
          let (rmId, st2) ← st1.readReg64 lay rm
          let (resId, st3) := st2.emit2 pop rnId rmId
          st3.writeGpr rd (.ssa resId .i64)) = some st' →
      evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
        [.i64 (rb.readReg64 rn), .i64 (rb.readReg64 rm)] = .i64 res →
      evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc3 w op rd rn rm ra) rb =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rd res) →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
    intro pop res hl hpop heval
    cases hr1 : st.readReg64 lay rn with
    | none => simp [hr1] at hl
    | some p1 =>
      rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hl
      cases hr2 : st1.readReg64 lay rm with
      | none => simp [hr2] at hl
      | some p2 =>
        rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hl
        obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
        have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
        have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
        have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb pop rnId rmId
        have pr := (pr1.bind pr2).bind pr3
        obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
        have hres := hvrval3 _ _ (fun _ => (hp23 rnId hrn2).trans (hp12 rnId hrn1))
          (fun _ => hp23 rmId hrm2) hrn2 hrm2
        have hrel' := fnWriteGpr_stateRel (v := res) hrel3 hl hvr3 (by
          rw [symValDenotes64, hres, hrnv1, hrmv2]; exact hpop)
        exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
          (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
  have h3_64 : ∀ (pop : PureOp) (res : BitVec 64),
      (do let (rnId, st1) ← st.readReg64 lay rn
          let (rmId, st2) ← st1.readReg64 lay rm
          let (raId, st3) ← st2.readReg64 lay ra
          let (resId, st4) := st3.emit3 pop rnId rmId raId
          st4.writeGpr rd (.ssa resId .i64)) = some st' →
      evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
        [.i64 (rb.readReg64 rn), .i64 (rb.readReg64 rm), .i64 (rb.readReg64 ra)] = .i64 res →
      evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc3 w op rd rn rm ra) rb =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rd res) →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
    intro pop res hl hpop heval
    cases hr1 : st.readReg64 lay rn with
    | none => simp [hr1] at hl
    | some p1 =>
      rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hl
      cases hr2 : st1.readReg64 lay rm with
      | none => simp [hr2] at hl
      | some p2 =>
        rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hl
        cases hr3 : st2.readReg64 lay ra with
        | none => simp [hr3] at hl
        | some p3 =>
          rcases p3 with ⟨raId, st3⟩; simp only [hr3] at hl
          obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          have pr3 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr3
          have pr4 := fnEmit3_run (pl := pl) lay callees rb0 st3 rb pop rnId rmId raId
          have pr := ((pr1.bind pr2).bind pr3).bind pr4
          obtain ⟨env4, hrel4, hpres4,
            ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hra3, hrav3⟩⟩, hp34⟩, ⟨hvr4, hvrval4⟩⟩,
            hwp4⟩ := fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
          have hrn3 : rnId < st3.nextId := Nat.lt_of_lt_of_le hrn2 pr3.nextId_le
          have hrm3 : rmId < st3.nextId := Nat.lt_of_lt_of_le hrm2 pr3.nextId_le
          have hres := hvrval4 _ _ _
            (fun _ => (hp34 rnId hrn3).trans ((hp23 rnId hrn2).trans (hp12 rnId hrn1)))
            (fun _ => (hp34 rmId hrm3).trans (hp23 rmId hrm2))
            (fun _ => hp34 raId hra3) hrn3 hrm3 hra3
          have hrel' := fnWriteGpr_stateRel (v := res) hrel4 hl hvr4 (by
            rw [symValDenotes64, hres, hrnv1, hrmv2, hrav3]; exact hpop)
          exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
            (hcont env4 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres4 id hid) hwp4)
  have h3_64_32 : ∀ (pop : PureOp) (res : BitVec 64),
      (do let (rnId, st1) ← st.readReg32 rn
          let (rmId, st2) ← st1.readReg32 rm
          let (raId, st3) ← st2.readReg64 lay ra
          let (resId, st4) := st3.emit3 pop rnId rmId raId
          st4.writeGpr rd (.ssa resId .i64)) = some st' →
      evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
        [.i32 (rb.readReg32 rn), .i32 (rb.readReg32 rm), .i64 (rb.readReg64 ra)] = .i64 res →
      evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc3 w op rd rn rm ra) rb =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rd res) →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
    intro pop res hl hpop heval
    cases hr1 : st.readReg32 rn with
    | none => simp [hr1] at hl
    | some p1 =>
      rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hl
      cases hr2 : st1.readReg32 rm with
      | none => simp [hr2] at hl
      | some p2 =>
        rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hl
        cases hr3 : st2.readReg64 lay ra with
        | none => simp [hr3] at hl
        | some p3 =>
          rcases p3 with ⟨raId, st3⟩; simp only [hr3] at hl
          obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr3 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr3
          have pr4 := fnEmit3_run (pl := pl) lay callees rb0 st3 rb pop rnId rmId raId
          have pr := ((pr1.bind pr2).bind pr3).bind pr4
          obtain ⟨env4, hrel4, hpres4,
            ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hra3, hrav3⟩⟩, hp34⟩, ⟨hvr4, hvrval4⟩⟩,
            hwp4⟩ := fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
          have hrn3 : rnId < st3.nextId := Nat.lt_of_lt_of_le hrn2 pr3.nextId_le
          have hrm3 : rmId < st3.nextId := Nat.lt_of_lt_of_le hrm2 pr3.nextId_le
          have hres := hvrval4 _ _ _
            (fun _ => (hp34 rnId hrn3).trans ((hp23 rnId hrn2).trans (hp12 rnId hrn1)))
            (fun _ => (hp34 rmId hrm3).trans (hp23 rmId hrm2))
            (fun _ => hp34 raId hra3) hrn3 hrm3 hra3
          have hrel' := fnWriteGpr_stateRel (v := res) hrel4 hl hvr4 (by
            rw [symValDenotes64, hres, hrnv1, hrmv2, hrav3]; exact hpop)
          exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
            (hcont env4 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres4 id hid) hwp4)
  have h3_32 : ∀ (pop : PureOp) (res : BitVec 32),
      (do let (rnId, st1) ← st.readReg32 rn
          let (rmId, st2) ← st1.readReg32 rm
          let (raId, st3) ← st2.readReg32 ra
          let (resId, st4) := st3.emit3 pop rnId rmId raId
          st4.writeGpr rd (.ssa resId .i32)) = some st' →
      evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
        [.i32 (rb.readReg32 rn), .i32 (rb.readReg32 rm), .i32 (rb.readReg32 ra)] = .i32 res →
      evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc3 w op rd rn rm ra) rb =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg32 rd res) →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
    intro pop res hl hpop heval
    cases hr1 : st.readReg32 rn with
    | none => simp [hr1] at hl
    | some p1 =>
      rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hl
      cases hr2 : st1.readReg32 rm with
      | none => simp [hr2] at hl
      | some p2 =>
        rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hl
        cases hr3 : st2.readReg32 ra with
        | none => simp [hr3] at hl
        | some p3 =>
          rcases p3 with ⟨raId, st3⟩; simp only [hr3] at hl
          obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr3 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr3
          have pr4 := fnEmit3_run (pl := pl) lay callees rb0 st3 rb pop rnId rmId raId
          have pr := ((pr1.bind pr2).bind pr3).bind pr4
          obtain ⟨env4, hrel4, hpres4,
            ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hra3, hrav3⟩⟩, hp34⟩, ⟨hvr4, hvrval4⟩⟩,
            hwp4⟩ := fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
          have hrn3 : rnId < st3.nextId := Nat.lt_of_lt_of_le hrn2 pr3.nextId_le
          have hrm3 : rmId < st3.nextId := Nat.lt_of_lt_of_le hrm2 pr3.nextId_le
          have hres := hvrval4 _ _ _
            (fun _ => (hp34 rnId hrn3).trans ((hp23 rnId hrn2).trans (hp12 rnId hrn1)))
            (fun _ => (hp34 rmId hrm3).trans (hp23 rmId hrm2))
            (fun _ => hp34 raId hra3) hrn3 hrm3 hra3
          have hrel' := fnWriteGpr32_stateRel (w := res) hrel4 hl hvr4 (by
            rw [hres, hrnv1, hrmv2, hrav3]; exact hpop)
          exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
            (hcont env4 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres4 id hid) hwp4)
  cases w with
  | W64 =>
    cases op with
    | MADD =>
      cases ra with
      | xzr =>
        exact h2_64 .mul64 (rb.readReg64 rn * rb.readReg64 rm) hlift rfl (by
          dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.readReg64, MachineRegs.writeReg]
          rw [BitVec.zero_add, atomOff_add4])
      | gpr idx =>
        exact h3_64 .madd64 (rb.readReg64 (.gpr idx) + rb.readReg64 rn * rb.readReg64 rm) hlift rfl (by
          dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
      | sp =>
        exact h3_64 .madd64 (rb.readReg64 .sp + rb.readReg64 rn * rb.readReg64 rm) hlift rfl (by
          dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
    | MSUB =>
      exact h3_64 .msub64 (rb.readReg64 ra - rb.readReg64 rn * rb.readReg64 rm) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
    | UMADDL =>
      exact h3_64_32 .umaddl
        (rb.readReg64 ra + (rb.readReg32 rn).zeroExtend 64 * (rb.readReg32 rm).zeroExtend 64) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
    | UMSUBL =>
      exact h3_64_32 .umsubl
        (rb.readReg64 ra - (rb.readReg32 rn).zeroExtend 64 * (rb.readReg32 rm).zeroExtend 64) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
    | SMADDL =>
      exact h3_64_32 .smaddl
        (rb.readReg64 ra + (rb.readReg32 rn).signExtend 64 * (rb.readReg32 rm).signExtend 64) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
    | SMSUBL =>
      exact h3_64_32 .smsubl
        (rb.readReg64 ra - (rb.readReg32 rn).signExtend 64 * (rb.readReg32 rm).signExtend 64) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
    | UMULH =>
      exact h2_64 .umulh
        ((((rb.readReg64 rn).zeroExtend 128 * (rb.readReg64 rm).zeroExtend 128) >>> 64).truncate 64) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
    | SMULH =>
      exact h2_64 .smulh
        ((((rb.readReg64 rn).signExtend 128 * (rb.readReg64 rm).signExtend 128) >>> 64).truncate 64) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg]; rw [atomOff_add4])
  | W32 =>
    cases op with
    | MADD =>
      cases ra with
      | xzr =>
        cases hr1 : st.readReg32 rn with
        | none => simp [hr1] at hlift
        | some p1 =>
          rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
          cases hr2 : st1.readReg32 rm with
          | none => simp [hr2] at hlift
          | some p2 =>
            rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hlift
            obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
            have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
            have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
            have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb .mul32 rnId rmId
            have pr := (pr1.bind pr2).bind pr3
            obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hrm2, hrmval2⟩⟩, hpres23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
            have hres := hvrval3 _ _ (fun _ => (hpres23 rnId hrn2).trans (hpres12 rnId hrn1))
              (fun _ => hpres23 rmId hrm2) hrn2 hrm2
            have hrel' := fnWriteGpr32_stateRel (w := rb.readReg32 rn * rb.readReg32 rm) hrel3 hlift hvr3 (by
              rw [hres, hrnval1, hrmval2])
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
            dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.readReg32, MachineRegs.readReg64,
              MachineRegs.writeReg, MachineRegs.writeReg32]
            have hz : (0#64 : BitVec 64).truncate 32 = 0#32 := rfl
            rw [hz, BitVec.zero_add, atomOff_add4]
            congr 2
            simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
      | gpr idx =>
        exact h3_32 .madd32 (rb.readReg32 (.gpr idx) + rb.readReg32 rn * rb.readReg32 rm) hlift rfl (by
          dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg, MachineRegs.writeReg32]
          rw [atomOff_add4]
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
      | sp =>
        exact h3_32 .madd32 (rb.readReg32 .sp + rb.readReg32 rn * rb.readReg32 rm) hlift rfl (by
          dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg, MachineRegs.writeReg32]
          rw [atomOff_add4]
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | MSUB =>
      exact h3_32 .msub32 (rb.readReg32 ra - rb.readReg32 rn * rb.readReg32 rm) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc3Pure, MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | UMADDL | UMSUBL | SMADDL | SMSUBL | UMULH | SMULH => simp at hlift

private theorem evalBitfield_dst_irrel (w : Width) (op : BitfieldOp) (dst src : BitVec 64)
    (immr imms : Nat) (h : op ≠ .BFM) :
    evalBitfield w op dst src immr imms = evalBitfield w op 0#64 src immr imms := by
  cases op with
  | BFM => exact absurd rfl h
  | UBFM | SBFM =>
    unfold evalBitfield
    cases w <;> dsimp only <;> repeat (first | split | rfl)

private theorem evalBitfield_W32_trunc_zext (op : BitfieldOp) (dst src : BitVec 64)
    (immr imms : Nat) :
    ((evalBitfield .W32 op dst src immr imms).truncate 32).zeroExtend 64 =
      evalBitfield .W32 op dst src immr imms := by
  unfold evalBitfield
  dsimp only
  repeat (first | split | (simp only [BitVec.truncate_eq_setWidth, BitVec.zeroExtend,
    BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64), BitVec.setWidth_eq]))

theorem liftFnInst_bitfield_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : BitfieldOp} {rd rn : Reg} {immr imms : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .bitfield w op rd rn immr imms, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .bitfield w op rd rn immr imms, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W64 =>
    have h1_64 : ∀ (pop : PureOp) (res : BitVec 64),
        (do let (rnId, st1) ← st.readReg64 lay rn
            let (resId, st2) := st1.emit1 pop rnId
            st2.writeGpr rd (.ssa resId .i64)) = some st' →
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop [.i64 (rb.readReg64 rn)] = .i64 res →
        evalBitfield .W64 op (rb.readReg64 rd) (rb.readReg64 rn) immr imms = res →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
      intro pop res hl hpop hbf
      cases hr : st.readReg64 lay rn with
      | none => simp [hr] at hl
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hl
        obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
        have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
        have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb pop rnId
        have pr := pr1.bind pr2
        obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
        have hrel' := fnWriteGpr_stateRel (v := res) hrel2 hl hvr2 (by rw [symValDenotes64, hres, hrnval1]; exact hpop)
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
        dsimp only [evalPureInstr?, evalBitfieldPure, MachineRegs.readReg, MachineRegs.writeReg]
        rw [hbf, atomOff_add4]
    cases op with
    | BFM =>
      by_cases hc : (decide (immr < 64) && decide (imms < 64)) = true
      · simp only [hc, ↓reduceIte] at hlift
        cases hr1 : st.readReg64 lay rd with
        | none => simp [hr1] at hlift
        | some p1 =>
          rcases p1 with ⟨rdId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
          cases hr2 : st1.readReg64 lay rn with
          | none => simp [hr2] at hlift
          | some p2 =>
            rcases p2 with ⟨rnId, st2⟩; simp only [hr2] at hlift
            obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
            have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
            have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
            have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb (.bfm64 immr imms) rdId rnId
            have pr := (pr1.bind pr2).bind pr3
            obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrd1, hrdv1⟩, hp12⟩, ⟨hrn2, hrnv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hrd2 : rdId < st2.nextId := Nat.lt_of_lt_of_le hrd1 pr2.nextId_le
            have hres := hvrval3 _ _ (fun _ => (hp23 rdId hrd2).trans (hp12 rdId hrd1))
              (fun _ => hp23 rnId hrn2) hrd2 hrn2
            have hrel' := fnWriteGpr_stateRel
              (v := evalBitfield .W64 .BFM (rb.readReg64 rd) (rb.readReg64 rn) immr imms)
              hrel3 hlift hvr3 (by rw [symValDenotes64, hres, hrdv1, hrnv2])
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
            dsimp only [evalPureInstr?, evalBitfieldPure, MachineRegs.readReg, MachineRegs.writeReg]
            rw [atomOff_add4]
      · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | SBFM =>
      by_cases hc : (imms == 63 && decide (immr < 64)) = true
      · simp only [hc, ↓reduceIte] at hlift
        simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hc
        obtain ⟨rfl, hlt⟩ := hc
        exact h1_64 (.asr64Imm immr) (BitVec.sshiftRight (rb.readReg64 rn) (immr % 64)) hlift rfl (by
          unfold evalBitfield
          have hne : (BitfieldOp.SBFM == .UBFM) = false := rfl
          have heq : (BitfieldOp.SBFM == .SBFM) = true := rfl
          simp [hne, heq, Nat.mod_eq_of_lt hlt])
      · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift
        by_cases hc2 : (decide (immr < 64) && decide (imms < 64)) = true
        · simp only [hc2, ↓reduceIte] at hlift
          exact h1_64 (.sbfm64 immr imms) (evalBitfield .W64 .SBFM 0#64 (rb.readReg64 rn) immr imms) hlift rfl
            (evalBitfield_dst_irrel .W64 .SBFM _ _ _ _ (by decide))
        · simp only [Bool.eq_false_iff.mpr hc2, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | UBFM =>
      by_cases hc1 : (imms == 63 && decide (immr < 64)) = true
      · simp only [hc1, ↓reduceIte] at hlift
        simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hc1
        obtain ⟨rfl, hlt⟩ := hc1
        exact h1_64 (.lsr64Imm immr) (rb.readReg64 rn >>> (immr % 64)) hlift rfl (by
          unfold evalBitfield
          have heq : (BitfieldOp.UBFM == .UBFM) = true := rfl
          simp [heq, Nat.mod_eq_of_lt hlt])
      · simp only [Bool.eq_false_iff.mpr hc1, Bool.false_eq_true, ↓reduceIte] at hlift
        by_cases hc2 : (decide (immr < 64) && (imms + 1 == immr)) = true
        · simp only [hc2, ↓reduceIte] at hlift
          simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hc2
          obtain ⟨hlt, heq⟩ := hc2
          have hms_lt : imms < 64 := by omega
          exact h1_64 (.shl64Imm (64 - immr)) (rb.readReg64 rn <<< ((64 - immr) % 64)) hlift rfl (by
            unfold evalBitfield
            have hu : (BitfieldOp.UBFM == .UBFM) = true := rfl
            have hs : (BitfieldOp.UBFM == .SBFM) = false := rfl
            have hm1 : immr % 64 = immr := Nat.mod_eq_of_lt hlt
            have hm2 : imms % 64 = imms := Nat.mod_eq_of_lt hms_lt
            have hgt : immr > imms := by omega
            have hsh : (64 - immr) % 64 = 64 - immr := Nat.mod_eq_of_lt (by omega)
            have hne64 : immr ≠ 64 := by omega
            simp [hu, hs, hm1, hm2, hsh, hgt, heq, hne64])
        · simp only [Bool.eq_false_iff.mpr hc2, Bool.false_eq_true, ↓reduceIte] at hlift
          by_cases hc3 : (decide (immr < 64) && decide (imms < 64)) = true
          · simp only [hc3, ↓reduceIte] at hlift
            exact h1_64 (.ubfm64 immr imms) (evalBitfield .W64 .UBFM 0#64 (rb.readReg64 rn) immr imms) hlift rfl
              (evalBitfield_dst_irrel .W64 .UBFM _ _ _ _ (by decide))
          · simp only [Bool.eq_false_iff.mpr hc3, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
  | W32 =>
    have h1_32 : ∀ (pop : PureOp) (res : BitVec 32),
        (do let (rnId, st1) ← st.readReg32 rn
            let (resId, st2) := st1.emit1 pop rnId
            st2.writeGpr rd (.ssa resId .i32)) = some st' →
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop [.i32 (rb.readReg32 rn)] = .i32 res →
        evalBitfield .W32 op (rb.readReg .W32 rd) (rb.readReg .W32 rn) immr imms = res.zeroExtend 64 →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
      intro pop res hl hpop hbf
      cases hr : st.readReg32 rn with
      | none => simp [hr] at hl
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hl
        obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
        have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
        have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb pop rnId
        have pr := pr1.bind pr2
        obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
        have hrel' := fnWriteGpr32_stateRel (w := res) hrel2 hl hvr2 (by rw [hres, hrnval1]; exact hpop)
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
        dsimp only [evalPureInstr?, evalBitfieldPure, MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [hbf, atomOff_add4]
        congr 2; congr 1
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
    cases op with
    | BFM =>
      by_cases hc : (decide (immr < 32) && decide (imms < 32)) = true
      · simp only [hc, ↓reduceIte] at hlift
        cases hr1 : st.readReg32 rd with
        | none => simp [hr1] at hlift
        | some p1 =>
          rcases p1 with ⟨rdId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
          cases hr2 : st1.readReg32 rn with
          | none => simp [hr2] at hlift
          | some p2 =>
            rcases p2 with ⟨rnId, st2⟩; simp only [hr2] at hlift
            obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
            have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
            have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
            have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb (.bfm32 immr imms) rdId rnId
            have pr := (pr1.bind pr2).bind pr3
            obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrd1, hrdv1⟩, hp12⟩, ⟨hrn2, hrnv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hrd2 : rdId < st2.nextId := Nat.lt_of_lt_of_le hrd1 pr2.nextId_le
            have hres := hvrval3 _ _ (fun _ => (hp23 rdId hrd2).trans (hp12 rdId hrd1))
              (fun _ => hp23 rnId hrn2) hrd2 hrn2
            let res32 := (evalBitfield .W32 .BFM ((rb.readReg32 rd).zeroExtend 64)
              ((rb.readReg32 rn).zeroExtend 64) immr imms).truncate 32
            have hrel' := fnWriteGpr32_stateRel (w := res32)
              hrel3 hlift hvr3 (by rw [hres, hrdv1, hrnv2])
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
            dsimp only [evalPureInstr?, evalBitfieldPure, MachineRegs.readReg, MachineRegs.readReg32,
              MachineRegs.writeReg, MachineRegs.writeReg32, res32]
            rw [atomOff_add4]
      · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | SBFM =>
      by_cases hc : (imms == 31 && decide (immr < 32)) = true
      · simp only [hc, ↓reduceIte] at hlift
        simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hc
        obtain ⟨rfl, hlt⟩ := hc
        exact h1_32 (.asr32Imm immr) (BitVec.sshiftRight (rb.readReg32 rn) (immr % 32)) hlift rfl (by
          unfold evalBitfield
          have hne : (BitfieldOp.SBFM == .UBFM) = false := rfl
          have heq : (BitfieldOp.SBFM == .SBFM) = true := rfl
          simp [hne, heq, Nat.mod_eq_of_lt hlt, MachineRegs.readReg, MachineRegs.readReg32,
            BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
      · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift
        by_cases hc2 : (decide (immr < 32) && decide (imms < 32)) = true
        · simp only [hc2, ↓reduceIte] at hlift
          exact h1_32 (.sbfm32 immr imms)
            ((evalBitfield .W32 .SBFM 0#64 ((rb.readReg32 rn).zeroExtend 64) immr imms).truncate 32) hlift rfl (by
              rw [evalBitfield_W32_trunc_zext]
              exact evalBitfield_dst_irrel .W32 .SBFM _ _ _ _ (by decide))
        · simp only [Bool.eq_false_iff.mpr hc2, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | UBFM =>
      by_cases hc1 : (imms == 31 && decide (immr < 32)) = true
      · simp only [hc1, ↓reduceIte] at hlift
        simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hc1
        obtain ⟨rfl, hlt⟩ := hc1
        exact h1_32 (.lsr32Imm immr) (rb.readReg32 rn >>> (immr % 32)) hlift rfl (by
          unfold evalBitfield
          have hu : (BitfieldOp.UBFM == .UBFM) = true := rfl
          simp only [hu, Nat.mod_eq_of_lt hlt, beq_self_eq_true, Bool.and_self, ↓reduceIte,
            MachineRegs.readReg, MachineRegs.readReg32]
          congr 1
          apply BitVec.eq_of_getLsbD_eq; intro i hi
          simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight, hi,
            decide_true, Bool.true_and]
          by_cases hsum : immr + i < 32 <;> simp [hsum, show immr + i < 64 by omega])
      · simp only [Bool.eq_false_iff.mpr hc1, Bool.false_eq_true, ↓reduceIte] at hlift
        by_cases hc2 : (decide (immr < 32) && (imms + 1 == immr)) = true
        · simp only [hc2, ↓reduceIte] at hlift
          simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hc2
          obtain ⟨hlt, heq⟩ := hc2
          have hms_lt : imms < 32 := by omega
          exact h1_32 (.shl32Imm (32 - immr)) (rb.readReg32 rn <<< ((32 - immr) % 32)) hlift rfl (by
            unfold evalBitfield
            have hu : (BitfieldOp.UBFM == .UBFM) = true := rfl
            have hs : (BitfieldOp.UBFM == .SBFM) = false := rfl
            have hm1 : immr % 32 = immr := Nat.mod_eq_of_lt hlt
            have hm2 : imms % 32 = imms := Nat.mod_eq_of_lt hms_lt
            have hgt : immr > imms := by omega
            have hsh : (32 - immr) % 32 = 32 - immr := Nat.mod_eq_of_lt (by omega)
            have hne32 : (imms + 1 == 32) = false := beq_false_of_ne (by omega)
            have heqb : (imms + 1 == immr) = true := beq_iff_eq.mpr heq
            simp only [hu, hs, hm1, hm2, hsh, hne32, decide_eq_true hgt, heqb,
              Bool.and_false, Bool.and_true, Bool.false_eq_true, ↓reduceIte,
              MachineRegs.readReg, MachineRegs.readReg32]
            congr 1
            apply BitVec.eq_of_getLsbD_eq; intro i hi
            simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_shiftLeft, hi,
              decide_true, Bool.true_and]
            by_cases hge : 32 - immr ≤ i
            · simp [show ¬(i < 32 - immr) by omega, show i - (32 - immr) < 32 by omega,
                    show i - (32 - immr) < 64 by omega, show i < 64 by omega]
            · simp [show i < 32 - immr by omega])
        · simp only [Bool.eq_false_iff.mpr hc2, Bool.false_eq_true, ↓reduceIte] at hlift
          by_cases hc3 : (decide (immr ≤ imms) && decide (imms < 31)) = true
          · simp only [hc3, ↓reduceIte] at hlift
            simp only [Bool.and_eq_true, decide_eq_true_eq] at hc3
            obtain ⟨hle_rs, hlt31⟩ := hc3
            cases hr : st.readReg32 rn with
            | none => simp [hr] at hlift
            | some p1 =>
              rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
              let mask : BitVec 32 := BitVec.ofNat 32 ((1 <<< (imms - immr + 1)) - 1)
              have hbf_eq : evalBitfield .W32 .UBFM (rb.readReg .W32 rd) (rb.readReg .W32 rn) immr imms =
                  (((rb.readReg32 rn >>> immr) &&& mask)).zeroExtend 64 := by
                unfold evalBitfield
                have hu : (BitfieldOp.UBFM == .UBFM) = true := rfl
                have hs : (BitfieldOp.UBFM == .SBFM) = false := rfl
                have hm1 : immr % 32 = immr := Nat.mod_eq_of_lt (by omega)
                have hm2 : imms % 32 = imms := Nat.mod_eq_of_lt (by omega)
                have hne32 : (imms + 1 == 32) = false := beq_false_of_ne (by omega)
                have hngt : ¬(immr > imms) := by omega
                simp only [hu, hs, hm1, hm2, hne32, decide_eq_false hngt, hle_rs,
                  Bool.and_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte,
                  MachineRegs.readReg, MachineRegs.readReg32]
                congr 1
                apply BitVec.eq_of_getLsbD_eq; intro i hi
                simp only [mask, BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth,
                  BitVec.getLsbD_and, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_ofNat,
                  hi, decide_true, Bool.true_and, show i < 64 by omega]
                by_cases hsum : immr + i < 32
                · simp [hsum, show immr + i < 64 by omega]
                · simp [hsum, show immr + i < 64 by omega]
              have hpr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
              by_cases hz : (immr == 0) = true
              · simp only [hz, ↓reduceIte] at hlift
                have hrz : immr = 0 := beq_iff_eq.mp hz
                obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                let p3 := st1.emit0 (.const32 mask)
                let p4 := p3.2.emit2 .and32 rnId p3.1
                have pr3 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const32 mask)
                have pr4 := fnEmit2_run (pl := pl) lay callees rb0 p3.2 rb .and32 rnId p3.1
                have pr := (hpr1.bind pr3).bind pr4
                have hrev4 : p4.2.revOps = delta ++ st.revOps := by
                  simpa [p3, p4, mask] using (hrev.symm.trans hwr).symm
                obtain ⟨env4, hrel4, hpres4, ⟨⟨env3, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp13⟩, ⟨hm3, hmv3⟩⟩, hp34⟩, ⟨hr4, hrv4⟩⟩, hwp4⟩ :=
                  fnPureRun_exec pr hrev4 hrel hwp
                have hrn3 : rnId < p3.2.nextId := Nat.lt_of_lt_of_le hrn1 pr3.nextId_le
                have hrnv4 := (hp34 rnId hrn3).trans ((hp13 rnId hrn1).trans hrnv1)
                have hmv4 := (hp34 p3.1 hm3).trans (by simpa [evalPureOp] using hmv3)
                have hres4 := hrv4 _ _ (fun _ => hrnv4) (fun _ => hmv4) hrn3 hm3
                have hrel' := fnWriteGpr32_stateRel (w := (rb.readReg32 rn >>> immr) &&& mask)
                  hrel4 hlift hr4 (by rw [hres4, hrz]; simp [evalPureOp, Val.as32])
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                  (hcont env4 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres4 id hid) hwp4)
                dsimp only [evalPureInstr?, evalBitfieldPure, MachineRegs.writeReg, MachineRegs.writeReg32]
                rw [hbf_eq, atomOff_add4]
                simp only [BitVec.truncate_eq_setWidth, BitVec.zeroExtend,
                  BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64), BitVec.setWidth_eq]
              · have hzf : (immr == 0) = false := Bool.eq_false_iff.mpr hz
                simp only [hzf, Bool.false_eq_true, ↓reduceIte] at hlift
                obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                let p2 := st1.emit1 (.lsr32Imm immr) rnId
                let p3 := p2.2.emit0 (.const32 mask)
                let p4 := p3.2.emit2 .and32 p2.1 p3.1
                have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb (.lsr32Imm immr) rnId
                have pr3 := fnEmit0_run (pl := pl) lay callees rb0 p2.2 rb (.const32 mask)
                have pr4 := fnEmit2_run (pl := pl) lay callees rb0 p3.2 rb .and32 p2.1 p3.1
                have pr := ((hpr1.bind pr2).bind pr3).bind pr4
                have hrev4 : p4.2.revOps = delta ++ st.revOps := by
                  simpa [p2, p3, p4, mask] using (hrev.symm.trans hwr).symm
                obtain ⟨env4, hrel4, hpres4, ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hs2, hsv2⟩⟩, hp23⟩, ⟨hm3, hmv3⟩⟩, hp34⟩, ⟨hr4, hrv4⟩⟩, hwp4⟩ :=
                  fnPureRun_exec pr hrev4 hrel hwp
                have hmod : immr % 32 = immr := Nat.mod_eq_of_lt (by omega)
                have hsh2 : envGet env2 (toDeBruijn p2.2.nextId p2.1) = .i32 (rb.readReg32 rn >>> immr) := by
                  have := hsv2 _ (fun _ => (hp12 rnId hrn1).trans hrnv1) hrn1
                  simpa [evalPureOp, Val.as32, hmod] using this
                have hs3 : p2.1 < p3.2.nextId := Nat.lt_of_lt_of_le hs2 pr3.nextId_le
                have hsh4 := (hp34 p2.1 hs3).trans ((hp23 p2.1 hs2).trans hsh2)
                have hmv4 := (hp34 p3.1 hm3).trans (by simpa [evalPureOp] using hmv3)
                have hres4 := hrv4 _ _ (fun _ => hsh4) (fun _ => hmv4) hs3 hm3
                have hrel' := fnWriteGpr32_stateRel (w := (rb.readReg32 rn >>> immr) &&& mask)
                  hrel4 hlift hr4 (by rw [hres4])
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                  (hcont env4 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres4 id hid) hwp4)
                dsimp only [evalPureInstr?, evalBitfieldPure, MachineRegs.writeReg, MachineRegs.writeReg32]
                rw [hbf_eq, atomOff_add4]
                simp only [BitVec.truncate_eq_setWidth, BitVec.zeroExtend,
                  BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64), BitVec.setWidth_eq]
          · simp only [Bool.eq_false_iff.mpr hc3, Bool.false_eq_true, ↓reduceIte] at hlift
            by_cases hc4 : (decide (immr < 32) && decide (imms < 32)) = true
            · simp only [hc4, ↓reduceIte] at hlift
              exact h1_32 (.ubfm32 immr imms)
                ((evalBitfield .W32 .UBFM 0#64 ((rb.readReg32 rn).zeroExtend 64) immr imms).truncate 32) hlift rfl (by
                  rw [evalBitfield_W32_trunc_zext]
                  exact evalBitfield_dst_irrel .W32 .UBFM _ _ _ _ (by decide))
            · simp only [Bool.eq_false_iff.mpr hc4, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift

theorem liftFnInst_extr_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {rd rn rm : Reg} {lsb : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .extr w rd rn rm lsb, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .extr w rd rn rm lsb, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W64 =>
    by_cases hlt : lsb < 64
    · simp only [decide_eq_true hlt, ↓reduceIte] at hlift
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
        cases hr2 : st1.readReg64 lay rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hlift
          obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb (.extr64 lsb) rnId rmId
          have pr := (pr1.bind pr2).bind pr3
          obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
          have hres := hvrval3 _ _ (fun _ => (hp23 rnId hrn2).trans (hp12 rnId hrn1))
            (fun _ => hp23 rmId hrm2) hrn2 hrm2
          have hrel' := fnWriteGpr_stateRel
            (v := (((rb.readReg64 rn ++ rb.readReg64 rm) >>> (lsb % 64)).truncate 64))
            hrel3 hlift hvr3 (by rw [symValDenotes64, hres, hrnv1, hrmv2])
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
          dsimp only [evalPureInstr?, evalExtrPure, MachineRegs.writeReg]; rw [atomOff_add4]
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
  | W32 =>
    by_cases hlt : lsb < 32
    · simp only [decide_eq_true hlt, ↓reduceIte] at hlift
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
        cases hr2 : st1.readReg32 rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hlift
          obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb (.extr32 lsb) rnId rmId
          have pr := (pr1.bind pr2).bind pr3
          obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
          have hres := hvrval3 _ _ (fun _ => (hp23 rnId hrn2).trans (hp12 rnId hrn1))
            (fun _ => hp23 rmId hrm2) hrn2 hrm2
          have hrel' := fnWriteGpr32_stateRel
            (w := (((rb.readReg32 rn ++ rb.readReg32 rm) >>> (lsb % 32)).truncate 32))
            hrel3 hlift hvr3 (by rw [hres, hrnv1, hrmv2])
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
          dsimp only [evalPureInstr?, evalExtrPure, MachineRegs.writeReg, MachineRegs.writeReg32]
          rw [atomOff_add4]
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift

private theorem extendVal_W64_shift (v : BitVec 64) (ext : ExtendType) (shiftAmt : Nat) :
    Arm64.extendVal .W64 v ext shiftAmt = (Arm64.extendVal .W64 v ext 0) <<< shiftAmt := by
  cases ext <;> simp [Arm64.extendVal]

theorem liftFnInst_addSubExt_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : AddSubOp} {rd rn rm : Reg} {ext : ExtendType} {shiftAmt : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .addSubExt w op rd rn rm ext shiftAmt, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .addSubExt w op rd rn rm ext shiftAmt, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  let y := Arm64.extendVal w (rb.readReg64 rm) ext shiftAmt
  let awc := evalAddSubNoCarry w op (rb.readReg w rn) y
  let rbNext := applyOptPState (rb.writeReg w rd awc.1) awc.2
  have hgen (hle : shiftAmt ≤ 4)
      (hgl : liftFnAddSubExtGen lay st w op rd rn rm ext shiftAmt = some st') :
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
    unfold liftFnAddSubExtGen at hgl
    cases w with
    | W64 =>
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hgl
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
        cases hext : liftFnExtend64 lay st1 rm ext shiftAmt with
        | none => simp [hext] at hgl
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hext] at hgl
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := liftFnExtend64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hle hext
          have pr12 := pr1.bind pr2
          cases op
          all_goals
            obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
            have hdTail : ∃ dTail, st'.revOps = dTail ++ st2.revOps := by
              rw [hwr]; simp only [FnLiftState.emit2, FnLiftState.pushOp]
              repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
            rcases hdTail with ⟨dTail, hdTail⟩
            have hdeq : delta = dTail ++ pr12.delta := by
              have h1 : st'.revOps = (dTail ++ pr12.delta) ++ st.revOps := by
                rw [hdTail, pr12.revOps_eq, List.append_assoc]
              exact List.append_cancel_right (hrev.symm.trans h1)
            subst hdeq
            rw [List.reverse_append, List.append_assoc] at hwp
            obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm2, hvm_e2⟩⟩, hwp2⟩ :=
              fnPureRun_exec pr12 pr12.revOps_eq hrel hwp
            have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
            have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
            have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
                (∀ id, id < st.nextId →
                  envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
                wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
              dsimp only [rbNext, awc, evalAddSubNoCarry]
              first
              | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W64)
                  pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvm2
                  (by rw [hvn_e2, hvm_e2]; simp [y, evalPureOp, MachineRegs.readReg])
                  trivial hgl hdTail hwp2
              | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W64)
                  pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvm2
                  (by rw [hvn_e2, hvm_e2]; simp [y, evalPureOp, MachineRegs.readReg])
                  (by rw [hvn_e2, hvm_e2]; simp [y, evalPureOp, MachineRegs.readReg])
                  hgl hdTail hwp2
            obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env' _ hrel' hsl' hpres' hwp')
            dsimp only [evalPureInstr?, evalAddSubExtPure, rbNext, awc, y]
            rw [atomOff_add4]
    | W32 =>
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hgl
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
        cases hext : liftFnExtend32 st1 rm ext shiftAmt with
        | none => simp [hext] at hgl
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hext] at hgl
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := liftFnExtend32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hle hext
          have pr12 := pr1.bind pr2
          cases op
          all_goals
            obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
            have hdTail : ∃ dTail, st'.revOps = dTail ++ st2.revOps := by
              rw [hwr]; simp only [FnLiftState.emit2, FnLiftState.pushOp]
              repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
            rcases hdTail with ⟨dTail, hdTail⟩
            have hdeq : delta = dTail ++ pr12.delta := by
              have h1 : st'.revOps = (dTail ++ pr12.delta) ++ st.revOps := by
                rw [hdTail, pr12.revOps_eq, List.append_assoc]
              exact List.append_cancel_right (hrev.symm.trans h1)
            subst hdeq
            rw [List.reverse_append, List.append_assoc] at hwp
            obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm2, hvm_e2⟩⟩, hwp2⟩ :=
              fnPureRun_exec pr12 pr12.revOps_eq hrel hwp
            have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
            have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
            have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
                (∀ id, id < st.nextId →
                  envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
                wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
              dsimp only [rbNext, awc, evalAddSubNoCarry]
              first
              | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W32)
                  pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvm2
                  (by rw [hvn_e2, hvm_e2]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
                  trivial hgl hdTail hwp2
              | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W32)
                  pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvm2
                  (by rw [hvn_e2, hvm_e2]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
                  (by rw [hvn_e2, hvm_e2]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
                  hgl hdTail hwp2
            obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env' _ hrel' hsl' hpres' hwp')
            dsimp only [evalPureInstr?, evalAddSubExtPure, rbNext, awc, y]
            rw [atomOff_add4]
  unfold liftFnInst at hlift; dsimp only at hlift
  by_cases hle : shiftAmt ≤ 4
  · simp only [decide_eq_true hle, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
    cases w with
    | W32 => exact hgen hle hlift
    | W64 =>
      cases op with
      | ADDS | SUB | SUBS => exact hgen hle hlift
      | ADD =>
        cases hrn : st.readGpr rn with
        | none =>
          simp only [hrn] at hlift
          exact hgen hle hlift
        | some sv =>
          cases sv with
          | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
            simp only [hrn] at hlift
            exact hgen hle hlift
          | codeAnchor anchorOff =>
            simp only [hrn, bind, Option.bind] at hlift
            have hrn_val : rb.readReg64 rn = atomBase + BitVec.ofNat 64 anchorOff := by
              unfold FnLiftState.readGpr at hrn
              cases rn with
              | sp | xzr => cases hrn
              | gpr idx =>
                by_cases hlt : idx.toNat < 31
                · simp only [decide_eq_true hlt, ↓reduceIte] at hrn
                  exact (hrel.gpr_ok idx (.codeAnchor anchorOff) hlt hrn).2
                · simp [decide_eq_false hlt] at hrn
            cases hext : liftFnExtend64 lay st rm ext 0 with
            | none => simp [hext] at hlift
            | some p1 =>
              rcases p1 with ⟨offId, st1⟩; simp only [hext] at hlift
              obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
              have pr := liftFnExtend64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb)
                hvalid (Nat.zero_le 4) hext
              obtain ⟨env1, hrel1, hpres01, ⟨hoff1, hoff_val1⟩, hwp1⟩ :=
                fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
              have hrel' := fnWriteGpr_stateRel
                (v := rb.readReg64 rn + Arm64.extendVal .W64 (rb.readReg64 rm) ext shiftAmt)
                hrel1 hlift hoff1
                ⟨Arm64.extendVal .W64 (rb.readReg64 rm) ext 0, hoff_val1, by
                  rw [hrn_val, extendVal_W64_shift]⟩
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env1 _ hrel' (hsl.trans pr.slots_eq)
                  (fun id hid => by rw [hn]; exact hpres01 id hid) hwp1)
              dsimp only [evalPureInstr?, evalAddSubExtPure, evalAddSubNoCarry, applyOptPState,
                MachineRegs.readReg, MachineRegs.writeReg]
              rw [atomOff_add4]
  · simp only [decide_eq_false hle, Bool.not_false, ↓reduceIte] at hlift; cases hlift

theorem liftFnInst_dataProc2_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : DataProc2Op} {rd rn rm : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .dataProc2 w op rd rn rm, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .dataProc2 w op rd rn rm, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W64 =>
    have h2_64 : ∀ (pop : PureOp) (res : BitVec 64),
        (do let (rnId, st1) ← st.readReg64 lay rn
            let (rmId, st2) ← st1.readReg64 lay rm
            let (resId, st3) := st2.emit2 pop rnId rmId
            st3.writeGpr rd (.ssa resId .i64)) = some st' →
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
          [.i64 (rb.readReg64 rn), .i64 (rb.readReg64 rm)] = .i64 res →
        evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc2 .W64 op rd rn rm) rb =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rd res) →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
      intro pop res hl hpop heval
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hl
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hl
        cases hr2 : st1.readReg64 lay rm with
        | none => simp [hr2] at hl
        | some p2 =>
          rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hl
          obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb pop rnId rmId
          have pr := (pr1.bind pr2).bind pr3
          obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
          have hres := hvrval3 _ _ (fun _ => (hp23 rnId hrn2).trans (hp12 rnId hrn1))
            (fun _ => hp23 rmId hrm2) hrn2 hrm2
          have hrel' := fnWriteGpr_stateRel (v := res) hrel3 hl hvr3 (by
            rw [symValDenotes64, hres, hrnv1, hrmv2]; exact hpop)
          exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
            (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
    cases op with
    | LSLV =>
      exact h2_64 .shl64 (Arm64.shift64 (rb.readReg64 rn) .LSL (rb.readReg64 rm).toNat) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | LSRV =>
      exact h2_64 .lsr64 (Arm64.shift64 (rb.readReg64 rn) .LSR (rb.readReg64 rm).toNat) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | ASRV =>
      exact h2_64 .asr64 (Arm64.shift64 (rb.readReg64 rn) .ASR (rb.readReg64 rm).toNat) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | RORV =>
      exact h2_64 .ror64 (Arm64.shift64 (rb.readReg64 rn) .ROR (rb.readReg64 rm).toNat) hlift rfl
        (by dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.writeReg]; rw [atomOff_add4])
    | UDIV =>
      exact h2_64 .udiv64 (if rb.readReg64 rm == 0#64 then 0#64 else rb.readReg64 rn / rb.readReg64 rm) hlift rfl
        (by
          dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.writeReg]
          rw [atomOff_add4]
          by_cases h0 : rb.readReg64 rm = 0#64 <;> simp [h0])
    | SDIV =>
      exact h2_64 .sdiv64 (if rb.readReg64 rm == 0#64 then 0#64 else BitVec.sdiv (rb.readReg64 rn) (rb.readReg64 rm)) hlift rfl
        (by
          dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.writeReg]
          rw [atomOff_add4]
          by_cases h0 : rb.readReg64 rm = 0#64 <;> simp [h0])
  | W32 =>
    have h2_32 : ∀ (pop : PureOp) (res : BitVec 32),
        (do let (rnId, st1) ← st.readReg32 rn
            let (rmId, st2) ← st1.readReg32 rm
            let (resId, st3) := st2.emit2 pop rnId rmId
            st3.writeGpr rd (.ssa resId .i32)) = some st' →
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
          [.i32 (rb.readReg32 rn), .i32 (rb.readReg32 rm)] = .i32 res →
        evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.dataProc2 .W32 op rd rn rm) rb =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg32 rd res) →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
      intro pop res hl hpop heval
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hl
      | some p1 =>
        rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hl
        cases hr2 : st1.readReg32 rm with
        | none => simp [hr2] at hl
        | some p2 =>
          rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hl
          obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hl
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb pop rnId rmId
          have pr := (pr1.bind pr2).bind pr3
          obtain ⟨env3, hrel3, hpres3, ⟨⟨env2, ⟨⟨env1, ⟨hrn1, hrnv1⟩, hp12⟩, ⟨hrm2, hrmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hrn2 : rnId < st2.nextId := Nat.lt_of_lt_of_le hrn1 pr2.nextId_le
          have hres := hvrval3 _ _ (fun _ => (hp23 rnId hrn2).trans (hp12 rnId hrn1))
            (fun _ => hp23 rmId hrm2) hrn2 hrm2
          have hrel' := fnWriteGpr32_stateRel (w := res) hrel3 hl hvr3 (by
            rw [hres, hrnv1, hrmv2]; exact hpop)
          exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
            (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
    cases op with
    | UDIV =>
      exact h2_32 .udiv32 (if rb.readReg32 rm == 0#32 then 0#32 else rb.readReg32 rn / rb.readReg32 rm) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        have htr : ∀ r : Reg, (((rb.readReg64 r).truncate 32).zeroExtend 64).truncate 32 = (rb.readReg64 r).truncate 32 := fun r => by
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
        rw [htr rn, htr rm]
        by_cases h0 : (rb.readReg64 rm).truncate 32 = 0#32
        · simp [h0, BitVec.truncate_eq_setWidth]
        · simp [h0, BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | SDIV =>
      exact h2_32 .sdiv32 (if rb.readReg32 rm == 0#32 then 0#32 else BitVec.sdiv (rb.readReg32 rn) (rb.readReg32 rm)) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        have htr : ∀ r : Reg, (((rb.readReg64 r).truncate 32).zeroExtend 64).truncate 32 = (rb.readReg64 r).truncate 32 := fun r => by
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
        rw [htr rn, htr rm]
        by_cases h0 : (rb.readReg64 rm).truncate 32 = 0#32
        · simp [h0, BitVec.truncate_eq_setWidth]
        · simp [h0, BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | RORV =>
      exact h2_32 .ror32 (Arm64.shift32 (rb.readReg32 rn) .ROR (rb.readReg32 rm).toNat) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | LSLV =>
      exact h2_32 .shl32 (Arm64.shift32 (rb.readReg32 rn) .LSL (rb.readReg32 rm).toNat) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | LSRV =>
      exact h2_32 .lsr32 (Arm64.shift32 (rb.readReg32 rn) .LSR (rb.readReg32 rm).toNat) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
    | ASRV =>
      exact h2_32 .asr32 (Arm64.shift32 (rb.readReg32 rn) .ASR (rb.readReg32 rm).toNat) hlift rfl (by
        dsimp only [evalPureInstr?, evalDataProc2Pure, MachineRegs.readReg, MachineRegs.readReg32,
          MachineRegs.writeReg, MachineRegs.writeReg32]
        rw [atomOff_add4]
        simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])

end VDec.Lift
