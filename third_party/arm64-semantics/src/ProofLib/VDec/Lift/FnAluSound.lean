/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnAluArithSound
public import ProofLib.VDec.Lift.FnAluBitSound
import ProofLib.VDec.Lift.LeafAluSound

/-!
# Function-Level Logical, CondSelect, & Atom Memory Steppers (`VDec.Lift.FnAluSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - Exact atom memory steppers: `step_fnAtom_ldr_exact`, `step_fnAtom_str_init`,
    `step_fnAtom_str_uninit`.
  - Per-family ALU soundness: `liftFnInst_addSubShift_sound`, `liftFnInst_logicalImm_sound`,
    `liftFnInst_logicalShift_sound`, `liftFnInst_condSelect_sound`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 2. Exact Atom Memory Steppers (for `FnCFG` `.none` reloc sites) -/

theorem step_fnAtom_ldr_exact {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb bs =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  have hcw := Entails.trans hctx (codeAtomLoaded_word_noReloc ha hb hnone hatom_align)
  refine Reaches.conseq (sepConj_mono_left _ (Entails.trans (Entails.of_eq (pers_dup ctx))
    (sepConj_mono_right ctx hcw))) (fun _ => Entails.rfl) ?_
  refine Reaches.conseq (Entails.of_eq (show (ctx ∗ (⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)))) ∗
      regsOwn rb ∗ ptsTo addr dq bs ∗ R =
      ⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ∗
      regsOwn rb ∗ ptsTo addr dq bs ∗ R by sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.pure_left; intro halign_pc
  have hcode : (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) := sepConj_elim_left _ _
  have hfin' : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb
      (Carbon.Pure.readSlice bs 0 width) =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') := by
    rw [← hlen]; simp [Carbon.Pure.readSlice]; exact hfin
  refine Reaches.step_evalMemRead_slice_in_ctx (off := 0) (width := width)
      hcode halign_pc hdec hsp had (by simp) (by omega) hfin' ?_
  exact Reaches.conseq (Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _))
    (Entails.of_eq (by sep_perm))) (fun _ => Entails.rfl) hcont

theorem step_fnAtom_str_init {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hlen : newBs.length = oldBs.length)
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  have hcw := Entails.trans hctx (codeAtomLoaded_word_noReloc ha hb hnone hatom_align)
  refine Reaches.conseq (sepConj_mono_left _ (Entails.trans (Entails.of_eq (pers_dup ctx))
    (sepConj_mono_right ctx hcw))) (fun _ => Entails.rfl) ?_
  refine Reaches.conseq (Entails.of_eq (show (ctx ∗ (⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)))) ∗
      regsOwn rb ∗ ptsTo addr .full oldBs ∗ R =
      ⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ∗
      regsOwn rb ∗ ptsTo addr .full oldBs ∗ R by sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.pure_left; intro halign_pc
  have hcode : (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) := sepConj_elim_left _ _
  refine Reaches.step_evalMemWrite_slice_in_ctx (off := 0)
      hcode halign_pc hdec hsp heval (by simp) (by omega) ?_
  have hws : Carbon.Pure.writeSlice oldBs 0 newBs = newBs := by simp [Carbon.Pure.writeSlice, hlen]
  rw [hws]
  exact Reaches.conseq (Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _))
    (Entails.of_eq (by sep_perm))) (fun _ => Entails.rfl) hcont

theorem step_fnAtom_str_uninit {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hlen : newBs.length = totalLen)
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr totalLen ∗ R) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  have hcw := Entails.trans hctx (codeAtomLoaded_word_noReloc ha hb hnone hatom_align)
  refine Reaches.conseq (sepConj_mono_left _ (Entails.trans (Entails.of_eq (pers_dup ctx))
    (sepConj_mono_right ctx hcw))) (fun _ => Entails.rfl) ?_
  refine Reaches.conseq (Entails.of_eq (show (ctx ∗ (⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)))) ∗
      regsOwn rb ∗ ptsToUninit addr totalLen ∗ R =
      ⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ∗
      regsOwn rb ∗ ptsToUninit addr totalLen ∗ R by sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.pure_left; intro halign_pc
  have hcode : (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) := sepConj_elim_left _ _
  refine Reaches.step_evalMemWrite_uninit_slice_in_ctx (off := 0) (totalLen := totalLen)
      hcode halign_pc hdec hsp heval (by simp) (by omega) ?_
  have hsub0 : totalLen - (0 + newBs.length) = 0 := by omega
  rw [hsub0]
  have hdrop : (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ∗ regsOwn rb' ∗
      ptsToUninit addr 0 ∗ ptsTo addr .full newBs ∗
      ptsToUninit (addr + BitVec.ofNat 64 (0 + newBs.length)) 0 ∗ R ⊢
      ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R := by
    refine Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _)) ?_
    simp only [ptsToUninit_zero, emp_sepConj]
    exact Entails.rfl
  exact Reaches.conseq hdrop (fun _ => Entails.rfl) hcont

/-! ## 2. Shifted Add/Sub, Logical, & Conditional Select Soundness -/

theorem liftFnInst_addSubShift_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : AddSubOp} {rd rn rm : Reg} {sh : ShiftType} {amt : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .addSubShift w op rd rn rm sh amt, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .addSubShift w op rd rn rm sh amt, reloc := .none } = some st')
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
  let y := Arm64.shiftVal w (rb.readReg w rm) sh amt
  let awc := evalAddSubNoCarry w op (rb.readReg w rn) y
  let rbNext := applyOptPState (rb.writeReg w rd awc.1) awc.2
  have hgen (hgl : liftFnAddSubShiftGen lay st w op rd rn rm sh amt = some st') :
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
    unfold liftFnAddSubShiftGen at hgl
    cases w with
    | W64 =>
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hgl
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
        cases hr2 : st1.readReg64 lay rm with
        | none => simp [hr2] at hgl
        | some p2 =>
          rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hgl
          cases hsh : liftFnShiftImm st2 .W64 sh amt vm0 with
          | none => simp [hsh] at hgl
          | some p3 =>
            rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hgl
            have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
            have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
            have pr3 := liftFnShiftImm_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hsh
            have pr123 := (pr1.bind pr2).bind pr3
            cases op
            all_goals
              obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
              have hdTail : ∃ dTail, st'.revOps = dTail ++ st3.revOps := by
                rw [hwr]; simp only [FnLiftState.emit2, FnLiftState.pushOp]
                repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
              rcases hdTail with ⟨dTail, hdTail⟩
              have hdeq : delta = dTail ++ pr123.delta := by
                have h1 : st'.revOps = (dTail ++ pr123.delta) ++ st.revOps := by
                  rw [hdTail, pr123.revOps_eq, List.append_assoc]
                exact List.append_cancel_right (hrev.symm.trans h1)
              subst hdeq
              rw [List.reverse_append, List.append_assoc] at hwp
              obtain ⟨env3, hrel3, hpres03, ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm0, hvm0val⟩⟩, hpres23⟩, hshval⟩, hwp3⟩ :=
                fnPureRun_exec pr123 pr123.revOps_eq hrel hwp
              have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
              have hvn3 : vn < st3.nextId := Nat.lt_of_lt_of_le hvn2 pr3.nextId_le
              have hvn_e3 := (hpres23 vn hvn2).trans ((hpres12 vn hvn1).trans hvnval1)
              have hvm0_e3 := (hpres23 vm0 hvm0).trans hvm0val
              obtain ⟨hvm3, hvm_e3⟩ := hshval (rb.readReg64 rm) hvm0 hvm0_e3
              have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
                  (∀ id, id < st.nextId →
                    envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
                  wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
                dsimp only [rbNext, awc, evalAddSubNoCarry]
                first
                | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W64)
                    pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                    (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                    trivial hgl hdTail hwp3
                | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W64)
                    pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                    (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                    (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                    hgl hdTail hwp3
              obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env' _ hrel' hsl' hpres' hwp')
              dsimp only [evalPureInstr?, evalAddSubShiftPure, rbNext, awc, y]
              rw [atomOff_add4]
    | W32 =>
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hgl
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
        cases hr2 : st1.readReg32 rm with
        | none => simp [hr2] at hgl
        | some p2 =>
          rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hgl
          cases hsh : liftFnShiftImm st2 .W32 sh amt vm0 with
          | none => simp [hsh] at hgl
          | some p3 =>
            rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hgl
            have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
            have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
            have pr3 := liftFnShiftImm_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hsh
            have pr123 := (pr1.bind pr2).bind pr3
            cases op
            all_goals
              obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
              have hdTail : ∃ dTail, st'.revOps = dTail ++ st3.revOps := by
                rw [hwr]; simp only [FnLiftState.emit2, FnLiftState.pushOp]
                repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
              rcases hdTail with ⟨dTail, hdTail⟩
              have hdeq : delta = dTail ++ pr123.delta := by
                have h1 : st'.revOps = (dTail ++ pr123.delta) ++ st.revOps := by
                  rw [hdTail, pr123.revOps_eq, List.append_assoc]
                exact List.append_cancel_right (hrev.symm.trans h1)
              subst hdeq
              rw [List.reverse_append, List.append_assoc] at hwp
              obtain ⟨env3, hrel3, hpres03, ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm0, hvm0val⟩⟩, hpres23⟩, hshval⟩, hwp3⟩ :=
                fnPureRun_exec pr123 pr123.revOps_eq hrel hwp
              have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
              have hvn3 : vn < st3.nextId := Nat.lt_of_lt_of_le hvn2 pr3.nextId_le
              have hvn_e3 := (hpres23 vn hvn2).trans ((hpres12 vn hvn1).trans hvnval1)
              have hvm0_e3 := (hpres23 vm0 hvm0).trans hvm0val
              obtain ⟨hvm3, hvm_e3⟩ := hshval (rb.readReg64 rm) hvm0 hvm0_e3
              have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
                  (∀ id, id < st.nextId →
                    envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
                  wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
                dsimp only [rbNext, awc, evalAddSubNoCarry]
                first
                | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W32)
                    pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                    (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
                    trivial hgl hdTail hwp3
                | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W32)
                    pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                    (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
                    (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32])
                    hgl hdTail hwp3
              obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env' _ hrel' hsl' hpres' hwp')
              dsimp only [evalPureInstr?, evalAddSubShiftPure, rbNext, awc, y]
              rw [atomOff_add4]
  have hreadAnchor : ∀ (r : Reg) (anchorOff : Nat),
      st.readGpr r = some (.codeAnchor anchorOff) →
      rb.readReg64 r = atomBase + BitVec.ofNat 64 anchorOff := by
    intro r anchorOff hr
    unfold FnLiftState.readGpr at hr
    cases r with
    | sp | xzr => cases hr
    | gpr idx =>
      by_cases hlt : idx.toNat < 31
      · simp only [decide_eq_true hlt, ↓reduceIte] at hr
        exact (hrel.gpr_ok idx (.codeAnchor anchorOff) hlt hr).2
      · simp [decide_eq_false hlt] at hr
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W32 => exact hgen hlift
  | W64 =>
    cases op with
    | ADDS | SUB | SUBS => exact hgen hlift
    | ADD =>
      cases sh with
      | LSR | ASR | ROR => exact hgen hlift
      | LSL =>
        cases hrn : st.readGpr rn with
        | some sv =>
          cases sv with
          | codeAnchor anchorOff =>
            simp only [hrn] at hlift
            by_cases halt : amt < 64
            · simp only [decide_eq_true halt, ↓reduceIte, bind, Option.bind] at hlift
              cases hrm : st.readReg64 lay rm with
              | none => simp [hrm] at hlift
              | some p1 =>
                rcases p1 with ⟨offId, st1⟩; simp only [hrm] at hlift
                obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                have pr := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hrm
                obtain ⟨env1, hrel1, hpres01, ⟨hoff1, hoff_val1⟩, hwp1⟩ :=
                  fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
                have hrn_val := hreadAnchor rn anchorOff hrn
                have hrel' := fnWriteGpr_stateRel
                  (v := rb.readReg64 rn + Arm64.shiftVal .W64 (rb.readReg .W64 rm) .LSL amt)
                  hrel1 hlift hoff1
                  ⟨rb.readReg64 rm, hoff_val1, by
                    dsimp only [Arm64.shiftVal, Arm64.shift64, MachineRegs.readReg]
                    rw [hrn_val, Nat.mod_eq_of_lt halt]⟩
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                  (hcont env1 _ hrel' (hsl.trans pr.slots_eq)
                    (fun id hid => by rw [hn]; exact hpres01 id hid) hwp1)
                dsimp only [evalPureInstr?, evalAddSubShiftPure, evalAddSubNoCarry, applyOptPState,
                  MachineRegs.readReg, MachineRegs.writeReg]
                rw [atomOff_add4]
            · simp [decide_eq_false halt] at hlift
          | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
            cases hrm : st.readGpr rm with
            | none => simp only [hrn, hrm] at hlift; exact hgen hlift
            | some sv2 =>
              cases sv2 with
              | codeAnchor anchorOff =>
                simp only [hrn, hrm] at hlift
                cases hamt : amt == 0 with
                | false => simp [hamt] at hlift
                | true =>
                  have hamt0 : amt = 0 := beq_iff_eq.mp hamt
                  subst hamt0
                  simp only [hamt, ↓reduceIte, bind, Option.bind] at hlift
                  cases hrn64 : st.readReg64 lay rn with
                  | none => simp [hrn64] at hlift
                  | some p1 =>
                    rcases p1 with ⟨offId, st1⟩; simp only [hrn64] at hlift
                    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                    have pr := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hrn64
                    obtain ⟨env1, hrel1, hpres01, ⟨hoff1, hoff_val1⟩, hwp1⟩ :=
                      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
                    have hrm_val := hreadAnchor rm anchorOff hrm
                    have hrel' := fnWriteGpr_stateRel
                      (v := rb.readReg64 rn + Arm64.shiftVal .W64 (rb.readReg .W64 rm) .LSL 0)
                      hrel1 hlift hoff1
                      ⟨rb.readReg64 rn, hoff_val1, by
                        dsimp only [Arm64.shiftVal, Arm64.shift64, MachineRegs.readReg]
                        simp only [Nat.zero_mod, BitVec.shiftLeft_zero]
                        rw [hrm_val, BitVec.add_comm]⟩
                    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                      (hcont env1 _ hrel' (hsl.trans pr.slots_eq)
                        (fun id hid => by rw [hn]; exact hpres01 id hid) hwp1)
                    dsimp only [evalPureInstr?, evalAddSubShiftPure, evalAddSubNoCarry, applyOptPState,
                      MachineRegs.readReg, MachineRegs.writeReg]
                    rw [atomOff_add4]
              | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
                simp only [hrn, hrm] at hlift; exact hgen hlift
        | none =>
          cases hrm : st.readGpr rm with
          | none => simp only [hrn, hrm] at hlift; exact hgen hlift
          | some sv2 =>
            cases sv2 with
            | codeAnchor anchorOff =>
              simp only [hrn, hrm] at hlift
              cases hamt : amt == 0 with
              | false => simp [hamt] at hlift
              | true =>
                have hamt0 : amt = 0 := beq_iff_eq.mp hamt
                subst hamt0
                simp only [hamt, ↓reduceIte, bind, Option.bind] at hlift
                cases hrn64 : st.readReg64 lay rn with
                | none => simp [hrn64] at hlift
                | some p1 =>
                  rcases p1 with ⟨offId, st1⟩; simp only [hrn64] at hlift
                  obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hrn64
                  obtain ⟨env1, hrel1, hpres01, ⟨hoff1, hoff_val1⟩, hwp1⟩ :=
                    fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
                  have hrm_val := hreadAnchor rm anchorOff hrm
                  have hrel' := fnWriteGpr_stateRel
                    (v := rb.readReg64 rn + Arm64.shiftVal .W64 (rb.readReg .W64 rm) .LSL 0)
                    hrel1 hlift hoff1
                    ⟨rb.readReg64 rn, hoff_val1, by
                      dsimp only [Arm64.shiftVal, Arm64.shift64, MachineRegs.readReg]
                      simp only [Nat.zero_mod, BitVec.shiftLeft_zero]
                      rw [hrm_val, BitVec.add_comm]⟩
                  refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                    (hcont env1 _ hrel' (hsl.trans pr.slots_eq)
                      (fun id hid => by rw [hn]; exact hpres01 id hid) hwp1)
                  dsimp only [evalPureInstr?, evalAddSubShiftPure, evalAddSubNoCarry, applyOptPState,
                    MachineRegs.readReg, MachineRegs.writeReg]
                  rw [atomOff_add4]
            | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
              simp only [hrn, hrm] at hlift; exact hgen hlift

theorem liftFnInst_logicalImm_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : LogicalOp} {rd rn : Reg} {mask : BitVec 64}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .logicalImm w op rd rn mask, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .logicalImm w op rd rn mask, reloc := .none } = some st')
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
  let lg := evalLogicalPure w op (rb.readReg w rn) mask
  let rbNext := applyOptPState (rb.writeReg w rd lg.1) lg.2
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W64 =>
    cases hr : st.readReg64 lay rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const64 mask)
      have pr12 := pr1.bind pr2
      let p2 := st1.emit0 (.const64 mask)
      cases op <;> try simp [reduceCtorEq] at hlift
      all_goals
        obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hlift
        have hdTail : ∃ dTail, st'.revOps = dTail ++ p2.2.revOps := by
          rw [hwr]; simp only [p2, FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
          repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
        rcases hdTail with ⟨dTail, hdTail⟩
        have hdeq : delta = dTail ++ pr12.delta := by
          have h1 : st'.revOps = (dTail ++ pr12.delta) ++ st.revOps := by
            rw [hdTail]; dsimp only [p2]; rw [pr12.revOps_eq, List.append_assoc]
          exact List.append_cancel_right (hrev.symm.trans h1)
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvi2, hvival2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr12 pr12.revOps_eq hrel hwp
        have hvn2 : vn < p2.2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
        have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
        have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
            (∀ id, id < st.nextId →
              envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
            wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
          dsimp only [rbNext, lg, evalLogicalPure]
          first
          | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W64)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg])
              trivial hlift hdTail hwp2
          | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W64)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg])
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg])
              hlift hdTail hwp2
        obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env' _ hrel' hsl' hpres' hwp')
        dsimp only [evalPureInstr?, evalLogicalImmPure, rbNext, lg]
        rw [atomOff_add4]
  | W32 =>
    cases hr : st.readReg32 rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
      have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const32 (mask.truncate 32))
      have pr12 := pr1.bind pr2
      let p2 := st1.emit0 (.const32 (mask.truncate 32))
      cases op <;> try simp [reduceCtorEq] at hlift
      all_goals
        obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hlift
        have hdTail : ∃ dTail, st'.revOps = dTail ++ p2.2.revOps := by
          rw [hwr]; simp only [p2, FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
          repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
        rcases hdTail with ⟨dTail, hdTail⟩
        have hdeq : delta = dTail ++ pr12.delta := by
          have h1 : st'.revOps = (dTail ++ pr12.delta) ++ st.revOps := by
            rw [hdTail]; dsimp only [p2]; rw [pr12.revOps_eq, List.append_assoc]
          exact List.append_cancel_right (hrev.symm.trans h1)
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvi2, hvival2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr12 pr12.revOps_eq hrel hwp
        have hvn2 : vn < p2.2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
        have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
        have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
            (∀ id, id < st.nextId →
              envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
            wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
          dsimp only [rbNext, lg, evalLogicalPure]
          first
          | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W32)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_or, BitVec.setWidth_xor,
                BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
              trivial hlift hdTail hwp2
          | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W32)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
              hlift hdTail hwp2
        obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env' _ hrel' hsl' hpres' hwp')
        dsimp only [evalPureInstr?, evalLogicalImmPure, rbNext, lg]
        rw [atomOff_add4]

private theorem writeReg_setPState_comm (rb : MachineRegs) (w : RegWidth) (rd : Reg)
    (v : BitVec 64) (ps : PState) :
    (rb.setPState ps).writeReg w rd v = (rb.writeReg w rd v).setPState ps := by
  cases w <;> cases rd with
  | sp | xzr => rfl
  | gpr idx =>
    dsimp only [MachineRegs.writeReg, MachineRegs.writeReg32, MachineRegs.writeReg64, MachineRegs.setPState]
    rcases idx with ⟨⟨n, hlt⟩⟩
    match n, hlt with
    | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ | 5, _ | 6, _ | 7, _
    | 8, _ | 9, _ | 10, _ | 11, _ | 12, _ | 13, _ | 14, _ | 15, _
    | 16, _ | 17, _ | 18, _ | 19, _ | 20, _ | 21, _ | 22, _ | 23, _
    | 24, _ | 25, _ | 26, _ | 27, _ | 28, _ | 29, _ | 30, _ | 31, _ => rfl
    | _ + 32, h => omega

private theorem finishFnBics_withPres {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st0 stBase stEnd : FnLiftState} {env0 envBase : List Val}
    {rb : MachineRegs} {P : SepProp} {opsTail : List Op} {k : List Val → SepProp → Prop}
    {w : RegWidth} {rd : Reg} {vn vm : Nat} {resOp notOp flOp : PureOp}
    {delta : List Op} {val64 : BitVec 64} {ps : PState}
    (hsl0 : stBase.slots = st0.slots)
    (hle0 : st0.nextId ≤ stBase.nextId)
    (hpres0 : ∀ id, id < st0.nextId →
      envGet envBase (toDeBruijn stBase.nextId id) = envGet env0 (toDeBruijn st0.nextId id))
    (hrelBase : FnStateRel pl lay rb0 stBase envBase rb atomBase)
    (hvn_lt : vn < stBase.nextId) (hvm_lt : vm < stBase.nextId)
    (hres_eq : match w with
      | .W64 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i64 val64
      | .W32 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i32 (val64.truncate 32))
    (hfl_eq : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) flOp
      [envGet envBase (toDeBruijn stBase.nextId vn),
       evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) notOp
         [envGet envBase (toDeBruijn stBase.nextId vm)]] = .flags ps)
    (hw : let p4 := stBase.emit2 resOp vn vm
          let pnot := p4.2.emit1 notOp vm
          let pf := pnot.2.emit2 flOp vn pnot.1
          ({ pf.2 with flags := some pf.1 }).writeGpr rd (.ssa p4.1 (tyOfWidth w)) = some stEnd)
    (hrev : stEnd.revOps = delta ++ stBase.revOps)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) envBase P k) :
    ∃ env', FnStateRel pl lay rb0 stEnd env' (applyOptPState (rb.writeReg w rd val64) (some ps)) atomBase ∧
      stEnd.slots = st0.slots ∧
      (∀ id, id < st0.nextId →
        envGet env' (toDeBruijn stEnd.nextId id) = envGet env0 (toDeBruijn st0.nextId id)) ∧
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
  dsimp only at hw
  obtain ⟨hwr_rev, hwr_n, hwr_sl, _, _⟩ := fnWriteGpr_meta hw
  let p4 := stBase.emit2 resOp vn vm
  let pnot := p4.2.emit1 notOp vm
  let pf := pnot.2.emit2 flOp vn pnot.1
  have pr4 := fnEmit2_run (pl := pl) lay callees rb0 stBase rb resOp vn vm
  have prnot := fnEmit1_run (pl := pl) lay callees rb0 p4.2 rb notOp vm
  have prf := fnEmit2_run (pl := pl) lay callees rb0 pnot.2 rb flOp vn pnot.1
  have pr := (pr4.bind prnot).bind prf
  have hrev_f : pf.2.revOps = delta ++ stBase.revOps := by
    simpa [p4, pnot, pf] using (hrev.symm.trans hwr_rev).symm
  obtain ⟨env3, hrel3, hpres03,
    ⟨⟨env2, ⟨⟨env1, ⟨hvr1, hvrval1⟩, hp12⟩, ⟨hvnot2, hvnotval2⟩⟩, hp23⟩, ⟨hvf3, hvfval3⟩⟩, hwp3⟩ :=
    fnPureRun_exec pr hrev_f hrelBase hwp
  have hvn1 : vn < p4.2.nextId := Nat.lt_of_lt_of_le hvn_lt pr4.nextId_le
  have hvm1 : vm < p4.2.nextId := Nat.lt_of_lt_of_le hvm_lt pr4.nextId_le
  have hvn2 : vn < pnot.2.nextId := Nat.lt_of_lt_of_le hvn1 prnot.nextId_le
  have hvm2 : vm < pnot.2.nextId := Nat.lt_of_lt_of_le hvm1 prnot.nextId_le
  have hvr2 : p4.1 < pnot.2.nextId := Nat.lt_of_lt_of_le hvr1 prnot.nextId_le
  have hvr3 : p4.1 < pf.2.nextId := Nat.lt_of_lt_of_le hvr2 prf.nextId_le
  have hvn_e1 : envGet env1 (toDeBruijn p4.2.nextId vn) = envGet envBase (toDeBruijn stBase.nextId vn) := by
    rw [← hp12 vn hvn1, ← hp23 vn hvn2, hpres03 vn hvn_lt]
  have hvm_e1 : envGet env1 (toDeBruijn p4.2.nextId vm) = envGet envBase (toDeBruijn stBase.nextId vm) := by
    rw [← hp12 vm hvm1, ← hp23 vm hvm2, hpres03 vm hvm_lt]
  have hres1 := hvrval1 _ _ (fun _ => hvn_e1) (fun _ => hvm_e1) hvn_lt hvm_lt
  have hres3 : envGet env3 (toDeBruijn pf.2.nextId p4.1) =
      evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
        [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] := by
    rw [hp23 p4.1 hvr2, hp12 p4.1 hvr1, hres1]
  have hvm_e2 : envGet env2 (toDeBruijn pnot.2.nextId vm) = envGet envBase (toDeBruijn stBase.nextId vm) := by
    rw [← hp23 vm hvm2, hpres03 vm hvm_lt]
  have hnot2 : envGet env2 (toDeBruijn pnot.2.nextId pnot.1) =
      evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) notOp
        [envGet envBase (toDeBruijn stBase.nextId vm)] :=
    hvnotval2 _ (fun _ => hvm_e2) hvm1
  have hnot3 : envGet env3 (toDeBruijn pf.2.nextId pnot.1) =
      evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) notOp
        [envGet envBase (toDeBruijn stBase.nextId vm)] := by
    rw [hp23 pnot.1 hvnot2, hnot2]
  have hfl3 := hvfval3 _ _ (fun _ => hpres03 vn hvn_lt) (fun _ => hnot3) hvn2 hvnot2
  rw [hfl_eq] at hfl3
  have hrel_ps := fnStateRel_withFlags hrel3 hvf3 hfl3
  have hrel_end := fnStateRel_writeGprW hrel_ps hw hvr3 (by
    cases w <;> exact hres3.trans hres_eq)
  rw [writeReg_setPState_comm] at hrel_end
  refine ⟨env3, hrel_end, hwr_sl.trans hsl0, ?_, hwp3⟩
  intro id hid; rw [hwr_n]; exact (hpres03 id (Nat.lt_of_lt_of_le hid hle0)).trans (hpres0 id hid)

private theorem liftFnInst_logicalShift_gen {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : LogicalOp} {rd rn rm : Reg} {sh : ShiftType} {amt : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hgl : liftFnLogicalShiftGen lay st w op rd rn rm sh amt = some st')
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .logicalShift w op rd rn rm sh amt, reloc := .none } = true)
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
  unfold liftFnLogicalShiftGen at hgl
  let y := Arm64.shiftVal w (rb.readReg w rm) sh amt
  let lg := evalLogicalPure w op (rb.readReg w rn) y
  let rbNext := applyOptPState (rb.writeReg w rd lg.1) lg.2
  cases w with
  | W64 =>
    dsimp only at hgl
    cases hr1 : st.readReg64 lay rn with
    | none => simp [hr1] at hgl
    | some p1 =>
      rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
      cases hr2 : st1.readReg64 lay rm with
      | none => simp [hr2] at hgl
      | some p2 =>
        rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hgl
        cases hsh : liftFnShiftImm st2 .W64 sh amt vm0 (allowRor := true) with
        | none => simp [hsh] at hgl
        | some p3 =>
          rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hgl
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          have pr3 := liftFnShiftImm_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hsh
          have pr123 := (pr1.bind pr2).bind pr3
          cases op
          all_goals
            obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
            have hdTail : ∃ dTail, st'.revOps = dTail ++ st3.revOps := by
              rw [hwr]; simp only [FnLiftState.emit2, FnLiftState.emit1, FnLiftState.pushOp]
              repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
            rcases hdTail with ⟨dTail, hdTail⟩
            have hdeq : delta = dTail ++ pr123.delta := by
              have h1 : st'.revOps = (dTail ++ pr123.delta) ++ st.revOps := by
                rw [hdTail, pr123.revOps_eq, List.append_assoc]
              exact List.append_cancel_right (hrev.symm.trans h1)
            subst hdeq
            rw [List.reverse_append, List.append_assoc] at hwp
            obtain ⟨env3, hrel3, hpres03, ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm0, hvm0val⟩⟩, hpres23⟩, hshval⟩, hwp3⟩ :=
              fnPureRun_exec pr123 pr123.revOps_eq hrel hwp
            have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
            have hvn3 : vn < st3.nextId := Nat.lt_of_lt_of_le hvn2 pr3.nextId_le
            have hvn_e3 := (hpres23 vn hvn2).trans ((hpres12 vn hvn1).trans hvnval1)
            have hvm0_e3 := (hpres23 vm0 hvm0).trans hvm0val
            obtain ⟨hvm3, hvm_e3⟩ := hshval (rb.readReg64 rm) hvm0 hvm0_e3
            have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
                (∀ id, id < st.nextId →
                  envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
                wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
              dsimp only [rbNext, lg, evalLogicalPure]
              first
              | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W64)
                  pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                  trivial hgl hdTail hwp3
              | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W64)
                  pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                  hgl hdTail hwp3
              | exact finishFnBics_withPres (w := .W64)
                  pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg])
                  hgl hdTail hwp3
            obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env' _ hrel' hsl' hpres' hwp')
            dsimp only [evalPureInstr?, evalLogicalShiftPure, rbNext, lg, y]
            rw [atomOff_add4]
  | W32 =>
    dsimp only at hgl
    cases hr1 : st.readReg32 rn with
    | none => simp [hr1] at hgl
    | some p1 =>
      rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
      cases hr2 : st1.readReg32 rm with
      | none => simp [hr2] at hgl
      | some p2 =>
        rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hgl
        cases hsh : liftFnShiftImm st2 .W32 sh amt vm0 (allowRor := true) with
        | none => simp [hsh] at hgl
        | some p3 =>
          rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hgl
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr3 := liftFnShiftImm_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hsh
          have pr123 := (pr1.bind pr2).bind pr3
          cases op
          all_goals
            obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
            have hdTail : ∃ dTail, st'.revOps = dTail ++ st3.revOps := by
              rw [hwr]; simp only [FnLiftState.emit2, FnLiftState.emit1, FnLiftState.pushOp]
              repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
            rcases hdTail with ⟨dTail, hdTail⟩
            have hdeq : delta = dTail ++ pr123.delta := by
              have h1 : st'.revOps = (dTail ++ pr123.delta) ++ st.revOps := by
                rw [hdTail, pr123.revOps_eq, List.append_assoc]
              exact List.append_cancel_right (hrev.symm.trans h1)
            subst hdeq
            rw [List.reverse_append, List.append_assoc] at hwp
            obtain ⟨env3, hrel3, hpres03, ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm0, hvm0val⟩⟩, hpres23⟩, hshval⟩, hwp3⟩ :=
              fnPureRun_exec pr123 pr123.revOps_eq hrel hwp
            have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
            have hvn3 : vn < st3.nextId := Nat.lt_of_lt_of_le hvn2 pr3.nextId_le
            have hvn_e3 := (hpres23 vn hvn2).trans ((hpres12 vn hvn1).trans hvnval1)
            have hvm0_e3 := (hpres23 vm0 hvm0).trans hvm0val
            obtain ⟨hvm3, hvm_e3⟩ := hshval (rb.readReg64 rm) hvm0 hvm0_e3
            have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
                (∀ id, id < st.nextId →
                  envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
                wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
              dsimp only [rbNext, lg, evalLogicalPure]
              first
              | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W32)
                  pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                    BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_or, BitVec.setWidth_xor, BitVec.setWidth_not,
                    BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                  trivial hgl hdTail hwp3
              | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W32)
                  pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                    BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                    BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                  hgl hdTail hwp3
              | exact finishFnBics_withPres (w := .W32)
                  pr123.slots_eq pr123.nextId_le hpres03 hrel3 hvn3 hvm3
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                    BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_not,
                    BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                  (by rw [hvn_e3, hvm_e3]; simp [y, evalPureOp, MachineRegs.readReg, MachineRegs.readReg32,
                    BitVec.truncate_eq_setWidth, BitVec.setWidth_and, BitVec.setWidth_not,
                    BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
                  hgl hdTail hwp3
            obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env' _ hrel' hsl' hpres' hwp')
            dsimp only [evalPureInstr?, evalLogicalShiftPure, rbNext, lg, y]
            rw [atomOff_add4]

theorem liftFnInst_logicalShift_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : LogicalOp} {rd rn rm : Reg} {sh : ShiftType} {amt : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .logicalShift w op rd rn rm sh amt, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .logicalShift w op rd rn rm sh amt, reloc := .none } = some st')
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
  cases hsym : st.readRegSym rm with
  | none =>
    rw [hsym] at hlift
    exact liftFnInst_logicalShift_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
  | some sv =>
    rw [hsym] at hlift
    cases sv with
    | ssa _ _ | savedD _ =>
      exact liftFnInst_logicalShift_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
    | entrySp off0 | savedCallee c | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
      cases w with
      | W32 => exact liftFnInst_logicalShift_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
      | W64 =>
        cases op with
        | ORR =>
          cases rn with
          | gpr _ | sp => exact liftFnInst_logicalShift_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
          | xzr =>
            cases sh with
            | LSR | ASR | ROR => exact liftFnInst_logicalShift_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
            | LSL =>
              cases amt with
              | succ _ => exact liftFnInst_logicalShift_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
              | zero =>
                dsimp only at hlift
                obtain ⟨hwf, hden⟩ := readRegSym_spec hrel hsym
                obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
                subst hd
                have hrel' := fnWriteGpr_stateRel hrel hlift hwf hden
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                  (hcont env _ hrel' hsl (fun _ _ => by rw [hn]) hwp)
                dsimp only [evalPureInstr?, evalLogicalShiftPure, evalLogicalPure,
                  Arm64.shiftVal, Arm64.shift64, applyOptPState, MachineRegs.readReg,
                  MachineRegs.readReg64, MachineRegs.writeReg]
                simp only [Nat.zero_mod, BitVec.shiftLeft_zero, BitVec.zero_or, Bool.false_eq_true, ↓reduceIte]
                rw [atomOff_add4]
        | _ => exact liftFnInst_logicalShift_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont

theorem liftFnInst_condSelect_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : CondSelectOp} {rd rn rm : Reg} {cond : CondCode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .condSelect w op rd rn rm cond, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .condSelect w op rd rn rm cond, reloc := .none } = some st')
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
  cases hfl : st.flags with
  | none => simp [hfl] at hlift
  | some fId =>
    simp only [hfl, bind, Option.bind] at hlift
    obtain ⟨hfId_lt, hfl_val⟩ := hrel.flags_ok fId hfl
    let cselRes : BitVec 64 :=
      if ConditionHolds cond rb.pstate then rb.readReg w rn
      else match op with
        | .CSEL  => rb.readReg w rm
        | .CSINC => rb.readReg w rm + 1#64
        | .CSINV => ~~~(rb.readReg w rm)
        | .CSNEG => 0#64 - rb.readReg w rm
    cases w with
    | W64 =>
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
        cases hr2 : st1.readReg64 lay rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          have pr12 := pr1.bind pr2
          have hcsel64 : ∀ (pop : PureOp) (res : BitVec 64),
              (st2.emit3 pop vn vm fId).2.writeGpr rd (.ssa (st2.emit3 pop vn vm fId).1 .i64) = some st' →
              evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
                [.i64 (rb.readReg64 rn), .i64 (rb.readReg64 rm), .flags rb.pstate] = .i64 res →
              evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.condSelect .W64 op rd rn rm cond) rb =
                some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rd res) →
              Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
            intro pop res hw_cs hpop_eq heval
            obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hw_cs
            have pr3 := fnEmit3_run (pl := pl) lay callees rb0 st2 rb pop vn vm fId
            have pr := pr12.bind pr3
            obtain ⟨env3, hrel3, hpres3,
              ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm2, hvmval2⟩⟩, hpres23⟩, ⟨hvr3, hvrval3⟩⟩,
              hwp3⟩ := fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
            have hfId2 : fId < st2.nextId := Nat.lt_of_lt_of_le hfId_lt pr12.nextId_le
            have hfl3 : envGet env3 (toDeBruijn (st2.emit3 pop vn vm fId).2.nextId fId) = .flags rb.pstate := by
              rw [hpres3 fId hfId_lt]; exact hfl_val
            have hres := hvrval3 _ _ _
              (fun _ => (hpres23 vn hvn2).trans (hpres12 vn hvn1))
              (fun _ => hpres23 vm hvm2)
              (fun _ => hfl3) hvn2 hvm2 hfId2
            have hrel' := fnWriteGpr_stateRel (v := res) hrel3 hw_cs hvr3 (by
              rw [symValDenotes64, hres, hvnval1, hvmval2]; exact hpop_eq)
            exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
              (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
          cases op
          all_goals
            exact hcsel64 _ cselRes hlift
              (by simp [cselRes, evalPureOp, Val.as64, Val.asFlags, MachineRegs.readReg])
              (by dsimp only [evalPureInstr?, evalCondSelectPure, cselRes, MachineRegs.writeReg]; rw [atomOff_add4])
    | W32 =>
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
        cases hr2 : st1.readReg32 rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr12 := pr1.bind pr2
          have hcsel32 : ∀ (pop : PureOp) (res : BitVec 64),
              (st2.emit3 pop vn vm fId).2.writeGpr rd (.ssa (st2.emit3 pop vn vm fId).1 .i32) = some st' →
              evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) pop
                [.i32 (rb.readReg32 rn), .i32 (rb.readReg32 rm), .flags rb.pstate] = .i32 (res.truncate 32) →
              evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.condSelect .W32 op rd rn rm cond) rb =
                some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg32 rd (res.truncate 32)) →
              Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
            intro pop res hw_cs hpop_eq heval
            obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hw_cs
            have pr3 := fnEmit3_run (pl := pl) lay callees rb0 st2 rb pop vn vm fId
            have pr := pr12.bind pr3
            obtain ⟨env3, hrel3, hpres3,
              ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvm2, hvmval2⟩⟩, hpres23⟩, ⟨hvr3, hvrval3⟩⟩,
              hwp3⟩ := fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
            have hfId2 : fId < st2.nextId := Nat.lt_of_lt_of_le hfId_lt pr12.nextId_le
            have hfl3 : envGet env3 (toDeBruijn (st2.emit3 pop vn vm fId).2.nextId fId) = .flags rb.pstate := by
              rw [hpres3 fId hfId_lt]; exact hfl_val
            have hres := hvrval3 _ _ _
              (fun _ => (hpres23 vn hvn2).trans (hpres12 vn hvn1))
              (fun _ => hpres23 vm hvm2)
              (fun _ => hfl3) hvn2 hvm2 hfId2
            have hrel' := fnWriteGpr32_stateRel (w := res.truncate 32) hrel3 hw_cs hvr3 (by
              rw [hres, hvnval1, hvmval2]; exact hpop_eq)
            exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
              (hcont env3 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres3 id hid) hwp3)
          cases op
          all_goals
            exact hcsel32 _ cselRes hlift
              (by
                simp only [cselRes, evalPureOp, Val.as32, Val.asFlags, MachineRegs.readReg, MachineRegs.readReg32]
                cases ConditionHolds cond rb.pstate <;>
                  simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_add, BitVec.setWidth_not,
                    BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])
              (by dsimp only [evalPureInstr?, evalCondSelectPure, cselRes, MachineRegs.writeReg, MachineRegs.writeReg32]; rw [atomOff_add4])

theorem liftFnInst_condCompareReg_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {isSub : Bool} {rn rm : Reg} {nzcv : BitVec 4} {cond : CondCode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .condCompareReg w isSub rn rm nzcv cond, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .condCompareReg w isSub rn rm nzcv cond, reloc := .none } = some st')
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
  cases hfl : st.flags with
  | none => simp [hfl] at hlift
  | some fId =>
    simp only [hfl, bind, Option.bind] at hlift
    obtain ⟨hfId_lt, hfl_val⟩ := hrel.flags_ok fId hfl
    cases w with
    | W64 =>
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
        cases hr2 : st1.readReg64 lay rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hr2, Option.some.injEq] at hlift
          subst hlift
          let pop : PureOp := if isSub then .ccmp64 cond nzcv else .ccmn64 cond nzcv
          let psNew : PState :=
            if ConditionHolds cond rb.pstate then
              if isSub then subPState (rb.readReg64 rn) (rb.readReg64 rm)
              else addPState (rb.readReg64 rn) (rb.readReg64 rm)
            else PState.ofBits4 nzcv
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          have pr3 := fnEmit3_run (pl := pl) lay callees rb0 st2 rb pop vn vm fId
          have pr := (pr1.bind pr2).bind pr3
          obtain ⟨env3, hrel3, hpres3,
            ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnv1⟩, hp12⟩, ⟨hvm2, hvmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩,
            hwp3⟩ := fnPureRun_exec pr hrev hrel hwp
          have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
          have hfId2 : fId < st2.nextId := Nat.lt_of_lt_of_le hfId_lt (pr1.bind pr2).nextId_le
          have hfl3 : envGet env3 (toDeBruijn (st2.emit3 pop vn vm fId).2.nextId fId) = .flags rb.pstate := by
            rw [hpres3 fId hfId_lt]; exact hfl_val
          have hres := hvrval3 _ _ _
            (fun _ => (hp23 vn hvn2).trans (hp12 vn hvn1))
            (fun _ => hp23 vm hvm2)
            (fun _ => hfl3) hvn2 hvm2 hfId2
          have hrel' := fnStateRel_withFlags (ps := psNew) hrel3 hvr3 (by
            rw [hres, hvnv1, hvmv2]
            cases isSub <;> simp [pop, psNew, evalPureOp, Val.as64, Val.asFlags])
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env3 _ hrel' pr.slots_eq hpres3 hwp3)
          dsimp only [evalPureInstr?, evalCondComparePure, evalAddSubNoCarry, applyOptPState,
            MachineRegs.readReg, psNew]
          rw [atomOff_add4]
          cases ConditionHolds cond rb.pstate <;> cases isSub <;> rfl
    | W32 =>
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
        cases hr2 : st1.readReg32 rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hr2, Option.some.injEq] at hlift
          subst hlift
          let pop : PureOp := if isSub then .ccmp32 cond nzcv else .ccmn32 cond nzcv
          let psNew : PState :=
            if ConditionHolds cond rb.pstate then
              if isSub then subPState (rb.readReg32 rn) (rb.readReg32 rm)
              else addPState (rb.readReg32 rn) (rb.readReg32 rm)
            else PState.ofBits4 nzcv
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr3 := fnEmit3_run (pl := pl) lay callees rb0 st2 rb pop vn vm fId
          have pr := (pr1.bind pr2).bind pr3
          obtain ⟨env3, hrel3, hpres3,
            ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnv1⟩, hp12⟩, ⟨hvm2, hvmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩,
            hwp3⟩ := fnPureRun_exec pr hrev hrel hwp
          have hvn2 : vn < st2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
          have hfId2 : fId < st2.nextId := Nat.lt_of_lt_of_le hfId_lt (pr1.bind pr2).nextId_le
          have hfl3 : envGet env3 (toDeBruijn (st2.emit3 pop vn vm fId).2.nextId fId) = .flags rb.pstate := by
            rw [hpres3 fId hfId_lt]; exact hfl_val
          have hres := hvrval3 _ _ _
            (fun _ => (hp23 vn hvn2).trans (hp12 vn hvn1))
            (fun _ => hp23 vm hvm2)
            (fun _ => hfl3) hvn2 hvm2 hfId2
          have hrel' := fnStateRel_withFlags (ps := psNew) hrel3 hvr3 (by
            rw [hres, hvnv1, hvmv2]
            cases isSub <;> simp [pop, psNew, evalPureOp, Val.as32, Val.asFlags])
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env3 _ hrel' pr.slots_eq hpres3 hwp3)
          dsimp only [evalPureInstr?, evalCondComparePure, evalAddSubNoCarry, applyOptPState,
            MachineRegs.readReg, MachineRegs.readReg32, psNew]
          rw [atomOff_add4]
          cases ConditionHolds cond rb.pstate <;> cases isSub <;>
            simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]

theorem liftFnInst_condCompareImm_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {isSub : Bool} {rn : Reg} {imm5 : BitVec 5} {nzcv : BitVec 4} {cond : CondCode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .condCompareImm w isSub rn imm5 nzcv cond, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .condCompareImm w isSub rn imm5 nzcv cond, reloc := .none } = some st')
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
  cases hfl : st.flags with
  | none => simp [hfl] at hlift
  | some fId =>
    simp only [hfl, bind, Option.bind] at hlift
    obtain ⟨hfId_lt, hfl_val⟩ := hrel.flags_ok fId hfl
    cases w with
    | W64 =>
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1, Option.some.injEq] at hlift
        subst hlift
        let p2 := st1.emit0 (.const64 (imm5.zeroExtend 64))
        let pop : PureOp := if isSub then .ccmp64 cond nzcv else .ccmn64 cond nzcv
        let psNew : PState :=
          if ConditionHolds cond rb.pstate then
            if isSub then subPState (rb.readReg64 rn) (imm5.zeroExtend 64)
            else addPState (rb.readReg64 rn) (imm5.zeroExtend 64)
          else PState.ofBits4 nzcv
        have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
        have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const64 (imm5.zeroExtend 64))
        have pr3 := fnEmit3_run (pl := pl) lay callees rb0 p2.2 rb pop vn p2.1 fId
        have pr := (pr1.bind pr2).bind pr3
        obtain ⟨env3, hrel3, hpres3,
          ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnv1⟩, hp12⟩, ⟨hvm2, hvmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩,
          hwp3⟩ := fnPureRun_exec pr hrev hrel hwp
        have hvn2 : vn < p2.2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
        have hfId2 : fId < p2.2.nextId := Nat.lt_of_lt_of_le hfId_lt (pr1.bind pr2).nextId_le
        have hfl3 : envGet env3 (toDeBruijn (p2.2.emit3 pop vn p2.1 fId).2.nextId fId) = .flags rb.pstate := by
          rw [hpres3 fId hfId_lt]; exact hfl_val
        have hres := hvrval3 _ _ _
          (fun _ => (hp23 vn hvn2).trans (hp12 vn hvn1))
          (fun _ => hp23 p2.1 hvm2)
          (fun _ => hfl3) hvn2 hvm2 hfId2
        have hrel' := fnStateRel_withFlags (ps := psNew) hrel3 hvr3 (by
          rw [hres, hvnv1, hvmv2]
          cases isSub <;> simp [pop, psNew, evalPureOp, Val.as64, Val.asFlags])
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env3 _ hrel' pr.slots_eq hpres3 hwp3)
        dsimp only [evalPureInstr?, evalCondComparePure, evalAddSubNoCarry, applyOptPState,
          MachineRegs.readReg, psNew]
        rw [atomOff_add4]
        cases ConditionHolds cond rb.pstate <;> cases isSub <;> rfl
    | W32 =>
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1, Option.some.injEq] at hlift
        subst hlift
        let p2 := st1.emit0 (.const32 (imm5.zeroExtend 32))
        let pop : PureOp := if isSub then .ccmp32 cond nzcv else .ccmn32 cond nzcv
        let psNew : PState :=
          if ConditionHolds cond rb.pstate then
            if isSub then subPState (rb.readReg32 rn) (imm5.zeroExtend 32)
            else addPState (rb.readReg32 rn) (imm5.zeroExtend 32)
          else PState.ofBits4 nzcv
        have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
        have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const32 (imm5.zeroExtend 32))
        have pr3 := fnEmit3_run (pl := pl) lay callees rb0 p2.2 rb pop vn p2.1 fId
        have pr := (pr1.bind pr2).bind pr3
        obtain ⟨env3, hrel3, hpres3,
          ⟨⟨env2, ⟨⟨env1, ⟨hvn1, hvnv1⟩, hp12⟩, ⟨hvm2, hvmv2⟩⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩,
          hwp3⟩ := fnPureRun_exec pr hrev hrel hwp
        have hvn2 : vn < p2.2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
        have hfId2 : fId < p2.2.nextId := Nat.lt_of_lt_of_le hfId_lt (pr1.bind pr2).nextId_le
        have hfl3 : envGet env3 (toDeBruijn (p2.2.emit3 pop vn p2.1 fId).2.nextId fId) = .flags rb.pstate := by
          rw [hpres3 fId hfId_lt]; exact hfl_val
        have hres := hvrval3 _ _ _
          (fun _ => (hp23 vn hvn2).trans (hp12 vn hvn1))
          (fun _ => hp23 p2.1 hvm2)
          (fun _ => hfl3) hvn2 hvm2 hfId2
        have hrel' := fnStateRel_withFlags (ps := psNew) hrel3 hvr3 (by
          rw [hres, hvnv1, hvmv2]
          cases isSub <;> simp [pop, psNew, evalPureOp, Val.as32, Val.asFlags])
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env3 _ hrel' pr.slots_eq hpres3 hwp3)
        dsimp only [evalPureInstr?, evalCondComparePure, evalAddSubNoCarry, applyOptPState,
          MachineRegs.readReg, MachineRegs.readReg32, psNew]
        rw [atomOff_add4]
        cases ConditionHolds cond rb.pstate <;> cases isSub <;>
          simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]

theorem liftFnInst_addSubCarry_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {op : AddSubOp} {rd rn rm : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .addSubCarry w op rd rn rm, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .addSubCarry w op rd rn rm, reloc := .none } = some st')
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
  cases hf : st.flags with
  | none => simp [hf] at hlift
  | some fId =>
    simp only [hf, bind, Option.bind] at hlift
    obtain ⟨hfId_lt, hfl_val⟩ := hrel.flags_ok fId hf
    have hcore : ∀ (st2 : FnLiftState) (vn vm : Nat) (resOp : PureOp) (flOp : PureOp)
        (awc : BitVec 64 × Option PState)
        (pr12 : FnPureRun pl lay callees rb0 st st2 rb (fun env2 =>
          vn < st2.nextId ∧ vm < st2.nextId ∧
          (match w with
           | .W64 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
               [envGet env2 (toDeBruijn st2.nextId vn), envGet env2 (toDeBruijn st2.nextId vm), .flags rb.pstate] = .i64 awc.1
           | .W32 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
               [envGet env2 (toDeBruijn st2.nextId vn), envGet env2 (toDeBruijn st2.nextId vm), .flags rb.pstate] = .i32 (awc.1.truncate 32)) ∧
          (match op.setsFlags, awc.2 with
           | false, none => True
           | true, some psNew => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) flOp
               [envGet env2 (toDeBruijn st2.nextId vn), envGet env2 (toDeBruijn st2.nextId vm), .flags rb.pstate] = .flags psNew
           | _, _ => False))),
        awc = Arm64.evalAddSub w op (rb.readReg w rn) (rb.readReg w rm) (some rb.pstate.c) →
        (let p3 := st2.emit3 resOp vn vm fId
         let st4 : FnLiftState :=
           if op.setsFlags then
             let pf := p3.2.emit3 flOp vn vm fId
             { pf.2 with flags := some pf.1 }
           else p3.2
         st4.writeGpr rd (.ssa p3.1 (tyOfWidth w)) = some st') →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
      intro st2 vn vm resOp flOp awc pr12 hawc hw
      let p3 := st2.emit3 resOp vn vm fId
      have pr3 := fnEmit3_run (pl := pl) lay callees rb0 st2 rb resOp vn vm fId
      let rbNext := applyOptPState (rb.writeReg w rd awc.1) awc.2
      have hstep : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.addSubCarry w op rd rn rm) rb =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rbNext) := by
        dsimp only [evalPureInstr?, evalAddSubCarryPure, rbNext]; rw [← hawc, atomOff_add4]
      cases hsf : op.setsFlags with
      | false =>
        simp only [hsf, Bool.false_eq_true, ↓reduceIte] at hw
        obtain ⟨hwr_rev, hwr_n, hwr_sl, _, _⟩ := fnWriteGpr_meta hw
        have pr := pr12.bind pr3
        obtain ⟨env3, hrel3, hpres3,
          ⟨⟨env2, ⟨hvn2, hvm2, hres_ev, hfl_ev⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hwp3⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr_rev).symm hrel hwp
        simp only [hsf] at hfl_ev
        cases hawc2 : awc.2 with
        | some _ => simp [hawc2] at hfl_ev
        | none =>
          have hfId2 : fId < st2.nextId := Nat.lt_of_lt_of_le hfId_lt pr12.nextId_le
          have hfl3 : envGet env3 (toDeBruijn p3.2.nextId fId) = .flags rb.pstate := by
            rw [hpres3 fId hfId_lt]; exact hfl_val
          have hres := hvrval3 _ _ _ (fun _ => hp23 vn hvn2) (fun _ => hp23 vm hvm2) (fun _ => hfl3) hvn2 hvm2 hfId2
          have hrel' : FnStateRel pl lay rb0 st' env3 rbNext atomBase := by
            have hrb_eq : rbNext = rb.writeReg w rd awc.1 := by dsimp only [rbNext]; rw [hawc2]; rfl
            rw [hrb_eq]
            exact fnStateRel_writeGprW hrel3 hw hvr3 (by cases w <;> rw [hres] <;> exact hres_ev)
          have hpres' : ∀ id, id < st.nextId →
              envGet env3 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
            intro id hid; rw [hwr_n]; exact hpres3 id hid
          exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec hstep
            (hcont env3 rbNext hrel' (hwr_sl.trans pr.slots_eq) hpres' hwp3)
      | true =>
        simp only [hsf, ↓reduceIte] at hw
        let pf := p3.2.emit3 flOp vn vm fId
        have prf := fnEmit3_run (pl := pl) lay callees rb0 p3.2 rb flOp vn vm fId
        obtain ⟨hwr_rev, hwr_n, hwr_sl, _, _⟩ := fnWriteGpr_meta hw
        have pr := (pr12.bind pr3).bind prf
        obtain ⟨env4, hrel4, hpres4,
          ⟨⟨env3, ⟨⟨env2, ⟨hvn2, hvm2, hres_ev, hfl_ev⟩, hp23⟩, ⟨hvr3, hvrval3⟩⟩, hp34⟩, ⟨hvf4, hvfval4⟩⟩,
          hwp4⟩ := fnPureRun_exec pr (hrev.symm.trans hwr_rev).symm hrel hwp
        simp only [hsf] at hfl_ev
        cases hawc2 : awc.2 with
        | none => simp [hawc2] at hfl_ev
        | some psNew =>
          simp only [hawc2] at hfl_ev
          have hvn3 : vn < p3.2.nextId := Nat.lt_of_lt_of_le hvn2 pr3.nextId_le
          have hvm3 : vm < p3.2.nextId := Nat.lt_of_lt_of_le hvm2 pr3.nextId_le
          have hfId2 : fId < st2.nextId := Nat.lt_of_lt_of_le hfId_lt pr12.nextId_le
          have hfId3 : fId < p3.2.nextId := Nat.lt_of_lt_of_le hfId2 pr3.nextId_le
          have hfl4 : envGet env4 (toDeBruijn pf.2.nextId fId) = .flags rb.pstate := by
            rw [hpres4 fId hfId_lt]; exact hfl_val
          have hfl3 : envGet env3 (toDeBruijn p3.2.nextId fId) = .flags rb.pstate :=
            (hp34 fId hfId3).symm.trans hfl4
          have hres3 := hvrval3 _ _ _ (fun _ => hp23 vn hvn2) (fun _ => hp23 vm hvm2) (fun _ => hfl3) hvn2 hvm2 hfId2
          have hres4 : envGet env4 (toDeBruijn pf.2.nextId p3.1) =
              evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
                [envGet env2 (toDeBruijn st2.nextId vn), envGet env2 (toDeBruijn st2.nextId vm), .flags rb.pstate] :=
            (hp34 p3.1 hvr3).trans hres3
          have hflNew := hvfval4 _ _ _
            (fun _ => (hp34 vn hvn3).trans (hp23 vn hvn2))
            (fun _ => (hp34 vm hvm3).trans (hp23 vm hvm2))
            (fun _ => hfl4) hvn3 hvm3 hfId3
          have hrel4_fl := fnStateRel_withFlags (ps := psNew) hrel4 hvf4 (hflNew.trans hfl_ev)
          have hvr4 : p3.1 < ({ pf.2 with flags := some pf.1 } : FnLiftState).nextId :=
            Nat.lt_of_lt_of_le hvr3 prf.nextId_le
          have hrel' : FnStateRel pl lay rb0 st' env4 rbNext atomBase := by
            have hrb_eq : rbNext = (rb.setPState psNew).writeReg w rd awc.1 := by
              dsimp only [rbNext]; rw [hawc2, applyOptPState, writeReg_setPState_comm]
            rw [hrb_eq]
            exact fnStateRel_writeGprW hrel4_fl hw hvr4 (by cases w <;> rw [hres4] <;> exact hres_ev)
          have hpres' : ∀ id, id < st.nextId →
              envGet env4 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
            intro id hid; rw [hwr_n]; exact hpres4 id hid
          exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec hstep
            (hcont env4 rbNext hrel' (hwr_sl.trans pr.slots_eq) hpres' hwp4)
    cases w with
    | W64 =>
      dsimp only [FnLiftState.readRegW] at hlift
      cases hr1 : st.readReg64 lay rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
        cases hr2 : st1.readReg64 lay rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          cases op
          all_goals
            refine hcore st2 vn vm _ _ _ ((pr1.bind pr2).map fun env2 ⟨⟨env1, ⟨hvn1, hvnv1⟩, hp12⟩, ⟨hvm2, hvmv2⟩⟩ => ?_) rfl hlift
            refine ⟨Nat.lt_of_lt_of_le hvn1 pr2.nextId_le, hvm2, ?_, ?_⟩
            · rw [hp12 vn hvn1, hvnv1, hvmv2]
              dsimp only [Arm64.evalAddSub, evalPureOp, Val.as64, Val.asFlags,
                MachineRegs.readReg, adcVal, sbcVal, AddWithCarry64_eq]
              rfl
            · first
              | trivial
              | (rw [hp12 vn hvn1, hvnv1, hvmv2]
                 dsimp only [Arm64.evalAddSub, evalPureOp, Val.as64, Val.asFlags,
                   MachineRegs.readReg, adcPState, sbcPState, AddWithCarry64_eq]
                 rfl)
    | W32 =>
      dsimp only [FnLiftState.readRegW] at hlift
      cases hr1 : st.readReg32 rn with
      | none => simp [hr1] at hlift
      | some p1 =>
        rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
        cases hr2 : st1.readReg32 rm with
        | none => simp [hr2] at hlift
        | some p2 =>
          rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
          have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
          have pr2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          cases op
          all_goals
            refine hcore st2 vn vm _ _ _ ((pr1.bind pr2).map fun env2 ⟨⟨env1, ⟨hvn1, hvnv1⟩, hp12⟩, ⟨hvm2, hvmv2⟩⟩ => ?_) rfl hlift
            refine ⟨Nat.lt_of_lt_of_le hvn1 pr2.nextId_le, hvm2, ?_, ?_⟩
            · rw [hp12 vn hvn1, hvnv1, hvmv2]
              dsimp only [Arm64.evalAddSub, evalPureOp, Val.as32, Val.asFlags,
                MachineRegs.readReg, MachineRegs.readReg32, adcVal, sbcVal, AddWithCarry32_eq]
              simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
            · first
              | trivial
              | (rw [hp12 vn hvn1, hvnv1, hvmv2]
                 dsimp only [Arm64.evalAddSub, AddSubOp.setsFlags, evalPureOp, Val.as32, Val.asFlags,
                   MachineRegs.readReg, MachineRegs.readReg32, adcPState, sbcPState, AddWithCarry32_eq]
                 simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)])

end VDec.Lift
