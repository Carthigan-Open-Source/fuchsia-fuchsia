/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.LeafAluSound
import ProofLib.Sep.Tactics

/-!
# Memory Soundness & Master Dispatch for the Frameless-Leaf Lifter (`VDec.Lift.LeafInstSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftLeafInst_delta`: every `liftLeafInst` appends ops to `st.revOps`.
  - `liftLeafInst_sound`: single-instruction forward simulation from `wpOps` to `Carbon.Reaches`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Slice & Memory Encoding Helpers -/

private theorem readSlice_full (bs : List (BitVec 8)) :
    Carbon.Pure.readSlice bs 0 bs.length = bs := by
  simp [Carbon.Pure.readSlice]

private theorem writeSlice_full (oldBs newBs : List (BitVec 8)) (h : newBs.length = oldBs.length) :
    Carbon.Pure.writeSlice oldBs 0 newBs = newBs := by
  simp [Carbon.Pure.writeSlice, h]

private theorem encodeStoreVal_eq_encodeMemSizedPure_sub (sz : MemWidth) (v : BitVec 64)
    (h : sz ≠ .X64) :
    encodeStoreVal sz (.i32 (v.truncate 32)) = encodeMemSizedPure sz v := by
  cases sz with
  | X64 => exact absurd rfl h
  | W32 => rfl
  | H16 =>
    simp only [encodeStoreVal, encodeMemSizedPure, Val.as32, BitVec.truncate_eq_setWidth]
    congr 1; exact BitVec.setWidth_setWidth_of_le v (by decide : 16 ≤ 32)
  | B8 =>
    simp only [encodeStoreVal, encodeMemSizedPure, Val.as32, BitVec.truncate_eq_setWidth]
    congr 1; exact BitVec.setWidth_setWidth_of_le v (by decide : 8 ≤ 32)

private theorem encodeStoreVal_length (sz : MemWidth) (v : Val) :
    (encodeStoreVal sz v).length = sz.bytes := by
  cases sz <;> simp [encodeStoreVal, MemWidth.bytes, Arm64.leBytes16, Arm64.leBytes32, Arm64.leBytes64]

private theorem decodeLoadVal_eq_decodeMemSizedPure (rw : RegWidth) (sz : MemWidth) (signed : Bool)
    (bs : List (BitVec 8)) :
    let out64 := match rw with | .W64 => true | .W32 => false
    let raw := decodeMemSizedPure sz signed bs 0
    match rw with
    | .W64 => decodeLoadVal sz signed out64 bs = .i64 raw
    | .W32 => decodeLoadVal sz signed out64 bs = .i32 (raw.truncate 32) := by
  cases rw <;> cases sz <;> cases signed
  all_goals
    dsimp only [decodeLoadVal, decodeMemSizedPure]
    try rfl
  all_goals
    have hhead : bs.headD 0#8 = bs.getD 0 0#8 := by cases bs <;> rfl
    try rw [hhead]
    try rfl
  all_goals
    congr 1
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    have hi64 : i < 64 := by omega
    simp [BitVec.truncate_eq_setWidth, BitVec.getElem_signExtend, hi, hi64]

/-! ## 2. Exact Atom Memory Steppers -/

private theorem step_atom_ldr_exact {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off inst = true)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb bs =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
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
    rw [← hlen, readSlice_full]; exact hfin
  refine Reaches.step_evalMemRead_slice_in_ctx (off := 0) (width := width)
      hcode halign_pc hdec hsp had (by simp) (by omega) hfin' ?_
  exact Reaches.conseq (Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _))
    (Entails.of_eq (by sep_perm))) (fun _ => Entails.rfl) hcont

private theorem step_atom_str_init {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off inst = true)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hlen : newBs.length = oldBs.length)
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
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
  rw [writeSlice_full oldBs newBs hlen]
  exact Reaches.conseq (Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _))
    (Entails.of_eq (by sep_perm))) (fun _ => Entails.rfl) hcont

private theorem step_atom_str_uninit {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off inst = true)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hlen : newBs.length = totalLen)
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr totalLen ∗ R) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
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

/-! ## 3. Op-Delta Lemma (`liftLeafInst_delta`) -/

theorem liftLeafInst_delta {st st' : LeafLiftState} {inst : Instr}
    (hlift : liftLeafInst st inst = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  cases inst with
  | nop => simp only [liftLeafInst, Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
  | moveWide w op rd imm16 hw =>
    cases op with
    | MOVN | MOVK => simp [liftLeafInst] at hlift
    | MOVZ =>
      unfold liftLeafInst at hlift
      obtain ⟨hrev, _, _⟩ := writeReg_revOps hlift
      rw [hrev]
      cases w <;> exact delta_cons _ ⟨[], rfl⟩
  | addSubImm w op rd rn imm12 shift12 =>
    unfold liftLeafInst at hlift
    cases hr : st.readRegW w rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hrev, _, _⟩ := writeReg_revOps hlift
      have hbase : ∃ d, st1.revOps = d ++ st.revOps := ⟨_, (readRegW_run (rb := default) hr).revOps_eq⟩
      rw [hrev]
      cases w <;> cases op <;> simp only [AddSubOp.setsFlags, LeafLiftState.emit0, LeafLiftState.emit2, LeafLiftState.pushOp]
      all_goals repeat (first | exact hbase | apply delta_cons)
  | addSubShift w op rd rn rm sh amt =>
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
          obtain ⟨hrev, _, _⟩ := writeReg_revOps hlift
          have pr := PureRun.bind (PureRun.bind (readRegW_run (rb := default) hr1)
            (readRegW_run (rb := default) hr2)) (liftShiftImm_run (rb := default) hsh)
          have hbase : ∃ d, st3.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
          rw [hrev]
          cases w <;> cases op <;> simp only [AddSubOp.setsFlags, LeafLiftState.emit2, LeafLiftState.pushOp]
          all_goals repeat (first | exact hbase | apply delta_cons)
  | logicalImm w op rd rn mask =>
    unfold liftLeafInst at hlift
    cases hr : st.readRegW w rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      have hbase : ∃ d, st1.revOps = d ++ st.revOps := ⟨_, (readRegW_run (rb := default) hr).revOps_eq⟩
      cases w <;> cases op <;> try simp [reduceCtorEq] at hlift
      all_goals
        obtain ⟨hrev, _, _⟩ := writeReg_revOps hlift
        rw [hrev]
        simp only [LeafLiftState.emit0, LeafLiftState.emit2, LeafLiftState.pushOp]
        repeat (first | exact hbase | apply delta_cons)
  | logicalShift w op rd rn rm sh amt =>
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
          have pr := PureRun.bind (PureRun.bind (readRegW_run (rb := default) hr1)
            (readRegW_run (rb := default) hr2)) (liftShiftImm_run (rb := default) hsh)
          have hbase : ∃ d, st3.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
          cases w <;> cases op <;> try simp [reduceCtorEq] at hlift
          all_goals
            obtain ⟨hrev, _, _⟩ := writeReg_revOps hlift
            rw [hrev]
            simp only [LeafLiftState.emit2, LeafLiftState.pushOp]
            repeat (first | exact hbase | apply delta_cons)
  | condSelect w op rd rn rm cond =>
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
          have pr := PureRun.bind (readRegW_run (rb := default) hr1) (readRegW_run (rb := default) hr2)
          have hbase : ∃ d, st2.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
          cases w <;> cases op <;> try simp [reduceCtorEq] at hlift
          all_goals
            obtain ⟨hrev, _, _⟩ := writeReg_revOps hlift
            rw [hrev]
            simp only [LeafLiftState.emit3, LeafLiftState.pushOp]
            repeat (first | exact hbase | apply delta_cons)
  | ldr rw mw signed rt addr =>
    unfold liftLeafInst at hlift
    cases ha : liftAddrMode st addr with
    | none => simp [ha] at hlift
    | some p =>
      rcases p with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
      have hbase : ∃ d, st1.revOps = d ++ st.revOps := ⟨_, (liftAddrMode_run (rb := default) ha).2.revOps_eq⟩
      cases wb? with
      | none =>
        dsimp only at hlift
        obtain ⟨hrev, _, _⟩ := writeReg_revOps hlift
        rw [hrev]; exact delta_cons _ hbase
      | some wbp =>
        rcases wbp with ⟨rn, wbId⟩; dsimp only at hlift
        split at hlift
        · cases hlift
        · cases hw1 : (st1.pushOp _).2.writeReg rn wbId .i64 with
          | none => rw [hw1] at hlift; cases hlift
          | some st3 =>
            rw [hw1] at hlift; dsimp only at hlift
            obtain ⟨hrev1, _, _⟩ := writeReg_revOps hw1
            obtain ⟨hrev2, _, _⟩ := writeReg_revOps hlift
            rw [hrev2, hrev1]; exact delta_cons _ hbase
  | str mw rt addr =>
    unfold liftLeafInst at hlift
    cases ha : liftAddrMode st addr with
    | none => simp [ha] at hlift
    | some p =>
      rcases p with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
      have hbase1 : ∃ d, st1.revOps = d ++ st.revOps := ⟨_, (liftAddrMode_run (rb := default) ha).2.revOps_eq⟩
      have hstr_finish : ∀ (wb_opt : Option (Reg × Nat)) (valId : Nat) (st2 : LeafLiftState),
          (∃ d2, st2.revOps = d2 ++ st1.revOps) →
          (match wb_opt with
            | none => some (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))
            | some (rn, wbId) =>
                if rt == rn then none
                else (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).writeReg rn wbId .i64) =
            some st' →
          ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
        intro wb_opt valId st2 hd2 hfin
        rcases hbase1 with ⟨d1, hd1⟩; rcases hd2 with ⟨d2, hd2⟩
        have hbase2 : ∃ d, st2.revOps = d ++ st.revOps := ⟨d2 ++ d1, by rw [hd2, hd1, List.append_assoc]⟩
        cases wb_opt with
        | none =>
          simp only [Option.some.injEq] at hfin; subst hfin
          exact delta_cons _ hbase2
        | some wbp =>
          rcases wbp with ⟨rn, wbId⟩; dsimp only at hfin
          split at hfin
          · cases hfin
          · obtain ⟨hrev, _, _⟩ := writeReg_revOps hfin
            rw [hrev]; exact delta_cons _ hbase2
      cases mw with
      | X64 =>
        cases hval : st1.readReg64 rt with
        | none => simp [hval] at hlift
        | some pv =>
          rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
          exact hstr_finish wb? valId st2 ⟨_, (readReg64_run (rb := default) hval).revOps_eq⟩ hlift
      | W32 | H16 | B8 =>
        cases hval : st1.readReg32 rt with
        | none => simp [hval] at hlift
        | some pv =>
          rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
          exact hstr_finish wb? valId st2 ⟨_, (readReg32_run (rb := default) hval).revOps_eq⟩ hlift
  | _ => cases hlift

/-! ## 4. Memory Soundness & Master Dispatcher -/

private theorem liftLeafInst_ldr_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {rw : RegWidth} {mw : MemWidth} {signed : Bool} {rt : Reg} {addr : AddrMode}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.ldr rw mw signed rt addr) = true)
    (hlift : liftLeafInst st (.ldr rw mw signed rt addr) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  have hldr_core : ∀ (rw' : RegWidth) (out64 : Bool),
      out64 = rw'.toBool →
      checkMachInst atom off (.ldr rw' mw signed rt addr) = true →
      (do
        let (addrId, wb?, st1) ← liftAddrMode st addr
        let (valId, st2) := st1.pushOp (.load mw signed out64 (toDeBruijn st1.nextId addrId))
        let st3 ← match wb? with
          | none => some st2
          | some (rn, wbId) => if rt == rn then none else st2.writeReg rn wbId .i64
        st3.writeReg rt valId (tyOfWidth rw')) = some st' →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ P) post := by
    intro rw' out64 hout64 hchk' hlift'
    cases ha_m : liftAddrMode st addr with
    | none => simp [ha_m] at hlift'
    | some p =>
      rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift'
      obtain ⟨⟨hsp⟩, prA⟩ := liftAddrMode_run (rb := rb) ha_m
      let loadOp : Op := .load mw signed out64 (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      have hst'_rev : st'.revOps = loadOp :: st1.revOps := by
        cases wb? with
        | none =>
          dsimp only at hlift'
          exact (writeReg_revOps hlift').1
        | some wbp =>
          rcases wbp with ⟨rn, wbId⟩; dsimp only at hlift'
          split at hlift'
          · cases hlift'
          · cases hw1 : st2.writeReg rn wbId .i64 with
            | none => rw [hw1] at hlift'; cases hlift'
            | some st3 =>
              rw [hw1] at hlift'; dsimp only at hlift'
              rw [(writeReg_revOps hlift').1, (writeReg_revOps hw1).1]; rfl
      have hdeq : delta = [loadOp] ++ prA.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hst'_rev, prA.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env1, hrel1, _, ⟨haddr_lt, haddr_val, hwb_ok⟩, hwp1⟩ :=
        pureRun_exec prA prA.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
      refine wpOps_step_reaches2 hwp1 fun P hwp1 => ?_
      dsimp only [wpOpStep, loadOp] at hwp1
      rw [haddr_val] at hwp1
      dsimp only [Val.as64] at hwp1
      rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
      have hrel2 : StateRel st2 (decodeLoadVal mw signed out64 bs :: env1) rb :=
        stateRel_push_val hrel1 _ _
      have hdec_eq := decodeLoadVal_eq_decodeMemSizedPure rw' mw signed bs
      have hval_at : envGet (decodeLoadVal mw signed out64 bs :: env1) (toDeBruijn st2.nextId st1.nextId) =
          decodeLoadVal mw signed out64 bs := envGet_cons_zero _ _ _
      have hrb_fin : ∃ rb',
          evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.ldr rw' mw signed rt addr) rb bs =
            some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') ∧
          StateRel st' (decodeLoadVal mw signed out64 bs :: env1) rb' ∧
          AbiLoopPreserved rb rb' := by
        cases hwb_e : (evalAddrModePure rb addr).2 with
        | none =>
          cases wb? with
          | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
          | none =>
            dsimp only at hlift'
            obtain ⟨hrel_f, hloop_f⟩ := stateRel_writeRegW (val64 := decodeMemSizedPure mw signed bs 0) hrel2 hlift'
              (by dsimp only [st2, LeafLiftState.pushOp]; omega)
              (by cases rw' <;> (dsimp only [LeafLiftState.pushOp]; rw [hval_at]; subst hout64; exact hdec_eq))
            refine ⟨_, ?_, hrel_f, hloop_f⟩
            dsimp only [evalMemReadFinish?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
        | some wbp_m =>
          rcases wbp_m with ⟨rn_m, v_wb⟩
          cases wb? with
          | none => rw [hwb_e] at hwb_ok; cases hwb_ok
          | some wbp =>
            rcases wbp with ⟨rn, wbId⟩
            rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, hwb_lt, hwb_val⟩
            dsimp only at hlift'
            by_cases hrt_rn : (rt == rn) = true
            · simp [hrt_rn] at hlift'
            · have hne : (rt == rn) = false := Bool.eq_false_iff.mpr hrt_rn
              simp only [hne, Bool.false_eq_true, ↓reduceIte] at hlift'
              cases hw1 : st2.writeReg rn wbId .i64 with
              | none => rw [hw1] at hlift'; cases hlift'
              | some st3 =>
                rw [hw1] at hlift'; dsimp only at hlift'
                have hwb_val2 : envGet (decodeLoadVal mw signed out64 bs :: env1) (toDeBruijn st2.nextId wbId) = .i64 v_wb := by
                  dsimp only [st2, LeafLiftState.pushOp]
                  rw [envGet_cons_succ _ env1 st1.nextId wbId hwb_lt, hwb_val]
                obtain ⟨hrel_wb, hloop_wb⟩ := stateRel_writeReg_64 hrel2 hw1
                  (by dsimp only [st2, LeafLiftState.pushOp]; omega) hwb_val2
                obtain ⟨_, hst3_n, _⟩ := writeReg_revOps hw1
                obtain ⟨hrel_f, hloop_f⟩ := stateRel_writeRegW (val64 := decodeMemSizedPure mw signed bs 0) hrel_wb hlift'
                  (by rw [hst3_n]; dsimp only [st2, LeafLiftState.pushOp]; omega)
                  (by rw [hst3_n]; cases rw' <;> (dsimp only [LeafLiftState.pushOp]; rw [hval_at]; subst hout64; exact hdec_eq))
                refine ⟨_, ?_, hrel_f, hloop_wb.trans hloop_f⟩
                dsimp only [evalMemReadFinish?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
      obtain ⟨rb', hfin, hrel', hloop'⟩ := hrb_fin
      refine Reaches.conseq (sepConj_mono_right ctx (sepConj_mono_right _ hent)) (fun _ => Entails.rfl) ?_
      refine step_atom_ldr_exact hctx hatom_align hchk' hsp
        (by simp [evalMemReadAddr?]) hlen hfin ?_
      exact hcont _ _ rb' hrel' hloop' hwp2
  cases rw with
  | W64 => exact hldr_core .W64 true rfl hchk hlift
  | W32 => exact hldr_core .W32 false rfl hchk hlift

private theorem liftLeafInst_str_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {mw : MemWidth} {rt : Reg} {addr : AddrMode}
    {st st' : LeafLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off (.str mw rt addr) = true)
    (hlift : liftLeafInst st (.str mw rt addr) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  unfold liftLeafInst at hlift
  cases ha_m : liftAddrMode st addr with
  | none => simp [ha_m] at hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
    obtain ⟨⟨hsp⟩, prA⟩ := liftAddrMode_run (rb := rb) ha_m
    have hstr_core : ∀ (wb_opt : Option (Reg × Nat)) (valId : Nat) (st2 : LeafLiftState),
        wb_opt = wb? →
        PureRun st1 st2 rb (fun env2 =>
          valId < st2.nextId ∧
          encodeStoreVal mw (envGet env2 (toDeBruijn st2.nextId valId)) =
            encodeMemSizedPure mw (rb.readReg64 rt)) →
        (match wb_opt with
          | none => some (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))
          | some (rn, wbId) =>
              if rt == rn then none
              else (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).writeReg rn wbId .i64) =
          some st' →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (ctx ∗ regsOwn rb ∗ P) post := by
      intro wb_opt valId st2 hwb_eq prV hfin_str
      subst hwb_eq
      have prAV := PureRun.bind prA prV
      let storeOp : Op := .store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)
      let st3 := st2.pushEffect storeOp
      have hst'_rev : st'.revOps = storeOp :: st2.revOps := by
        cases wb_opt with
        | none => simp only [Option.some.injEq] at hfin_str; subst hfin_str; rfl
        | some wbp =>
          rcases wbp with ⟨rn, wbId⟩; dsimp only at hfin_str
          split at hfin_str
          · cases hfin_str
          · exact (writeReg_revOps hfin_str).1
      have hdeq : delta = [storeOp] ++ prAV.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hst'_rev, prAV.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env2, hrel2, _, ⟨⟨env1, ⟨haddr_lt, haddr_val, hwb_ok⟩, hpres12⟩, ⟨hval_lt, hbytes_eq⟩⟩, hwp2⟩ :=
        pureRun_exec prAV prAV.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
      refine wpOps_step_reaches2 hwp2 fun P hwp2 => ?_
      dsimp only [wpOpStep, storeOp] at hwp2
      have haddr_e2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (evalAddrModePure rb addr).1 := by
        rw [hpres12 addrId haddr_lt, haddr_val]
      rw [haddr_e2, hbytes_eq] at hwp2
      dsimp only [Val.as64] at hwp2
      rcases hwp2 with ⟨R, hpre, hwp3⟩
      have hrel3 : StateRel st3 env2 rb := ⟨hrel2.depth, hrel2.len_eq, hrel2.regs_ok, hrel2.flags_ok⟩
      have hrb_fin : ∃ rb',
          evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.str mw rt addr) rb =
            some ((evalAddrModePure rb addr).1, encodeMemSizedPure mw (rb.readReg64 rt),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') ∧
          StateRel st' env2 rb' ∧
          AbiLoopPreserved rb rb' := by
        cases hwb_e : (evalAddrModePure rb addr).2 with
        | none =>
          cases wb_opt with
          | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
          | none =>
            simp only [Option.some.injEq] at hfin_str; subst hfin_str
            refine ⟨rb, ?_, hrel3, AbiLoopPreserved.refl rb⟩
            dsimp only [evalMemWrite?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
        | some wbp_m =>
          rcases wbp_m with ⟨rn_m, v_wb⟩
          cases wb_opt with
          | none => rw [hwb_e] at hwb_ok; cases hwb_ok
          | some wbp =>
            rcases wbp with ⟨rn, wbId⟩
            rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, hwb_lt, hwb_val⟩
            dsimp only at hfin_str
            by_cases hrt_rn : (rt == rn) = true
            · simp [hrt_rn] at hfin_str
            · have hne : (rt == rn) = false := Bool.eq_false_iff.mpr hrt_rn
              simp only [hne, Bool.false_eq_true, ↓reduceIte] at hfin_str
              have hwb_e2 : envGet env2 (toDeBruijn st3.nextId wbId) = .i64 v_wb := by
                dsimp only [st3, LeafLiftState.pushEffect]
                rw [hpres12 wbId hwb_lt, hwb_val]
              obtain ⟨hrel_f, hloop_f⟩ := stateRel_writeReg_64 hrel3 hfin_str
                (Nat.lt_of_lt_of_le hwb_lt prV.nextId_le) hwb_e2
              refine ⟨_, ?_, hrel_f, hloop_f⟩
              dsimp only [evalMemWrite?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
      obtain ⟨rb', heval, hrel', hloop'⟩ := hrb_fin
      have hlen_new : (encodeMemSizedPure mw (rb.readReg64 rt)).length = mw.bytes := by
        rw [← hbytes_eq]; exact encodeStoreVal_length mw _
      rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
      · refine Reaches.conseq (sepConj_mono_right ctx (sepConj_mono_right _ huninit)) (fun _ => Entails.rfl) ?_
        refine step_atom_str_uninit hctx hatom_align hchk hsp heval hlen_new ?_
        exact hcont env2 _ rb' hrel' hloop' hwp3
      · refine Reaches.conseq (sepConj_mono_right ctx (sepConj_mono_right _ hinit)) (fun _ => Entails.rfl) ?_
        refine step_atom_str_init hctx hatom_align hchk hsp heval (by omega) ?_
        exact hcont env2 _ rb' hrel' hloop' hwp3
    cases mw with
    | X64 =>
      cases hval : st1.readReg64 rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((readReg64_run hval).map fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; rfl⟩) hlift
    | W32 =>
      cases hval : st1.readReg32 rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((readReg32_run hval).map fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; exact encodeStoreVal_eq_encodeMemSizedPure_sub .W32 _ (by decide)⟩) hlift
    | H16 =>
      cases hval : st1.readReg32 rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((readReg32_run hval).map fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; exact encodeStoreVal_eq_encodeMemSizedPure_sub .H16 _ (by decide)⟩) hlift
    | B8 =>
      cases hval : st1.readReg32 rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((readReg32_run hval).map fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; exact encodeStoreVal_eq_encodeMemSizedPure_sub .B8 _ (by decide)⟩) hlift

/-- Single-instruction soundness dispatcher for `liftLeafInst`. -/
theorem liftLeafInst_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {off : Nat} {inst : Instr} {st st' : LeafLiftState}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs} {P : SepProp}
    {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom off inst = true)
    (hlift : liftLeafInst st inst = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  cases inst with
  | nop =>
    obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
    simp only [liftLeafInst, Option.some.injEq] at hlift; subst hlift
    have hd : delta = [] := List.append_cancel_right (hrev.symm.trans rfl)
    subst hd
    have heval : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) .nop rb =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb) := by
      dsimp only [evalPureInstr?]; rw [atomOff_add4]
    exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval
      (hcont env P rb hrel (AbiLoopPreserved.refl rb) hwp)
  | moveWide _ _ _ _ _ => exact liftLeafInst_moveWide_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | addSubImm _ _ _ _ _ _ => exact liftLeafInst_addSubImm_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | addSubShift _ _ _ _ _ _ _ => exact liftLeafInst_addSubShift_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | logicalImm _ _ _ _ _ => exact liftLeafInst_logicalImm_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | logicalShift _ _ _ _ _ _ _ => exact liftLeafInst_logicalShift_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | condSelect _ _ _ _ _ _ => exact liftLeafInst_condSelect_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | ldr _ _ _ _ _ => exact liftLeafInst_ldr_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | str _ _ _ => exact liftLeafInst_str_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | _ => cases hlift

end VDec.Lift
