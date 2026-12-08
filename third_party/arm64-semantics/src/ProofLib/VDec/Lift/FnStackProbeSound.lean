/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnFrameMemSound
import ProofLib.VDec.Lift.FnAluArithSound
import ProofLib.VDec.Lift.FnInstDelta

/-!
# Function-Level Inline Stack-Probe Loop Soundness (`VDec.Lift.FnStackProbeSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftFnInst_stackProbeLoop_sound`
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Flags-Irrelevance & Step-Metadata Helpers -/

private theorem liftStackProbeStep_flags_irrel {lay : FrameLayout} {st st' : FnLiftState}
    {probeOff : Int} (h : liftStackProbeStep lay st probeOff = some st') :
    liftStackProbeStep lay { st with flags := none } probeOff = some { st' with flags := none } := by
  unfold liftStackProbeStep at h ⊢
  split at h
  · cases h
  · rename_i hcond
    simp only [hcond]
    dsimp only at h ⊢
    change (match resolveDirectPrivateSlot lay .sp { st with spOff := probeOff } 0#64 8 with
      | some slotId => ({ st with spOff := probeOff, flags := none }).setLoc (.slot slotId) none
      | none =>
        if lay.isInPad (Int.ofNat lay.frameSize + probeOff).toNat 8 then
          some { st with spOff := probeOff, flags := none }
        else do
          let (addrId, st1) ← materializeEntrySp lay { st with flags := none } probeOff
          let (zeroId, st2) := st1.emit0 (.const64 0#64)
          let st3 := st2.pushEffect (.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId zeroId))
          some { st3 with spOff := probeOff }) = some { st' with flags := none }
    cases hres : resolveDirectPrivateSlot lay .sp { st with spOff := probeOff } 0#64 8 with
    | some slotId =>
      rw [hres] at h; dsimp only at h ⊢
      unfold FnLiftState.setLoc at h ⊢
      dsimp only at h ⊢
      split at h
      · rename_i hlt
        simp only [hlt, ↓reduceIte]
        simp only [Option.some.injEq] at h ⊢
        subst h; rfl
      · cases h
    | none =>
      rw [hres] at h; dsimp only at h ⊢
      split at h
      · rename_i hpad
        simp only [hpad, ↓reduceIte]
        simp only [Option.some.injEq] at h ⊢
        subst h; rfl
      · rename_i hpad
        simp only [hpad]
        unfold materializeEntrySp at h ⊢
        dsimp only at h ⊢
        split at h
        · rename_i hnn
          simp only [hnn, ↓reduceIte]
          cases hf : lay.findAllocaPtr (Int.ofNat lay.frameSize + probeOff).toNat with
          | none => rw [hf] at h; cases h
          | some p =>
            rcases p with ⟨aId, delta⟩
            rw [hf] at h
            simp only [bind, Option.bind, Option.some.injEq] at h ⊢
            subst h; rfl
        · cases h

private theorem liftStackProbeStep_spOff {lay : FrameLayout} {st st1 : FnLiftState}
    {probeOff : Int} (h : liftStackProbeStep lay st probeOff = some st1) :
    st1.spOff = probeOff := by
  unfold liftStackProbeStep at h
  split at h
  · cases h
  · dsimp only at h
    cases hres : resolveDirectPrivateSlot lay .sp { st with spOff := probeOff } 0#64 8 with
    | some slotId =>
      rw [hres] at h
      exact (fnSetLoc_meta h).2.2.1
    | none =>
      rw [hres] at h; dsimp only at h
      split at h
      · simp only [Option.some.injEq] at h; subst h; rfl
      · cases hmat : materializeEntrySp lay st probeOff with
        | none => rw [hmat] at h; cases h
        | some p =>
          rw [hmat] at h; simp only [bind, Option.bind, Option.some.injEq] at h
          subst h; rfl

private theorem liftStackProbeStep_preserves_none_flags {lay : FrameLayout} {st st1 : FnLiftState}
    {probeOff : Int} (hfl : st.flags = none)
    (h : liftStackProbeStep lay st probeOff = some st1) :
    st1.flags = none := by
  have h' := liftStackProbeStep_flags_irrel h
  have heq : { st with flags := none } = st := by cases st; simp_all
  rw [heq, h] at h'
  injection h' with hst
  exact congrArg FnLiftState.flags hst

private theorem liftStackProbeLoopAux_flags_irrel {lay : FrameLayout} {stepBytes : Nat} :
    ∀ {k : Nat} {st st' : FnLiftState},
      liftStackProbeLoopAux lay stepBytes k st = some st' →
      liftStackProbeLoopAux lay stepBytes k { st with flags := none } = some st'
  | 0, st, st', h => by
      simp only [liftStackProbeLoopAux, Option.some.injEq] at h ⊢
      exact h
  | k + 1, st, st', h => by
      unfold liftStackProbeLoopAux at h ⊢
      cases hstep : liftStackProbeStep lay st (st.spOff - Int.ofNat stepBytes) with
      | none => rw [hstep] at h; cases h
      | some st1 =>
        rw [hstep] at h; dsimp only [bind, Option.bind] at h
        have hstep' := liftStackProbeStep_flags_irrel hstep
        rw [hstep']; dsimp only [bind, Option.bind]
        exact liftStackProbeLoopAux_flags_irrel h

/-! ## 2. Frame-Pad Focusing & BitVec Arithmetic Helpers -/

private theorem checkFramePartitionAux_pad_le {frameSize : Nat} :
    ∀ {curOff nextA nextS : Nat} {regs : List FrameRegion},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      curOff ≤ frameSize
  | curOff, _, _, [], h => by
      simp only [checkFramePartitionAux, beq_iff_eq] at h; omega
  | curOff, nextA, nextS, .alloca id off sz :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      have hrest := checkFramePartitionAux_pad_le h.2
      omega
  | curOff, nextA, nextS, .slot id off w :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true, beq_iff_eq] at h
      have hrest := checkFramePartitionAux_pad_le h.2
      omega
  | curOff, nextA, nextS, .pad off sz :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      have hrest := checkFramePartitionAux_pad_le h.2
      omega

private theorem framePrivateOwnAux_pad_focus {pl : LinkPlacement} {frameBase atomBase : BitVec 64}
    {rb0 : MachineRegs} {env : List Val} {nextId frameSize relOff width : Nat}
    {slots : List (Option SymVal)} :
    ∀ {curOff nextA nextS : Nat} {regs : List FrameRegion},
      frameSize ≤ 2 ^ 64 →
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      FrameLayout.isInPadAux relOff width regs = true →
      ∃ Hole : SepProp,
        framePrivateOwnAux pl frameBase rb0 env nextId slots regs atomBase =
          (ptsToUninit (frameBase + BitVec.ofNat 64 relOff) width ∗ Hole)
  | _, _, _, [], _, _, hpad => by simp [FrameLayout.isInPadAux] at hpad
  | curOff, nextA, nextS, .alloca id off sz :: rest, hfs, hchk, hpad => by
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true] at hchk
      exact framePrivateOwnAux_pad_focus (regs := rest) hfs hchk.2 hpad
  | curOff, nextA, nextS, .slot id off w :: rest, hfs, hchk, hpad => by
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true] at hchk
      obtain ⟨Hole, hEq⟩ := framePrivateOwnAux_pad_focus (pl := pl) (frameBase := frameBase)
        (atomBase := atomBase) (rb0 := rb0) (env := env) (nextId := nextId) (slots := slots)
        (regs := rest) hfs hchk.2 hpad
      refine ⟨slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 off) w ((slots[id]?).join) atomBase ∗ Hole, ?_⟩
      dsimp only [framePrivateOwnAux]
      rw [hEq]; sep_perm
  | curOff, nextA, nextS, .pad pOff pSz :: rest, hfs, hchk, hpad => by
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨hpOff, _⟩, hrest⟩ := hchk
      unfold FrameLayout.isInPadAux at hpad
      simp only [Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq] at hpad
      rcases hpad with ⟨hle, hhi⟩ | hpadRest
      · have hsz_le : pSz ≤ 2 ^ 64 := by
          have := checkFramePartitionAux_pad_le hrest
          omega
        have hsplit := ptsToUninit_split_three
          (base := frameBase + BitVec.ofNat 64 pOff)
          (totalLen := pSz) (off := relOff - pOff) (width := width)
          (by omega) hsz_le
        have haddr : (frameBase + BitVec.ofNat 64 pOff) + BitVec.ofNat 64 (relOff - pOff) =
            frameBase + BitVec.ofNat 64 relOff := by
          rw [BitVec.add_assoc, ← BitVec.ofNat_add, Nat.add_sub_of_le hle]
        rw [haddr] at hsplit
        refine ⟨ptsToUninit (frameBase + BitVec.ofNat 64 pOff) (relOff - pOff) ∗
          ptsToUninit ((frameBase + BitVec.ofNat 64 pOff) + BitVec.ofNat 64 (relOff - pOff + width))
            (pSz - (relOff - pOff + width)) ∗
          framePrivateOwnAux pl frameBase rb0 env nextId slots rest atomBase, ?_⟩
        dsimp only [framePrivateOwnAux]
        rw [hsplit]; sep_perm
      · obtain ⟨Hole, hEq⟩ := framePrivateOwnAux_pad_focus (pl := pl) (frameBase := frameBase)
          (atomBase := atomBase) (rb0 := rb0) (env := env) (nextId := nextId) (slots := slots)
          hfs hrest hpadRest
        refine ⟨ptsToUninit (frameBase + BitVec.ofNat 64 pOff) pSz ∗ Hole, ?_⟩
        dsimp only [framePrivateOwnAux]
        rw [hEq]; sep_perm

private theorem framePrivateOwn_pad_focus {pl : LinkPlacement} {lay : FrameLayout}
    {rb0 : MachineRegs} {env : List Val} {nextId relOff width : Nat}
    {slots : List (Option SymVal)} {atomBase : BitVec 64}
    (hvalid : lay.checkValid = true)
    (hpad : lay.isInPad relOff width = true) :
    ∃ Hole : SepProp,
      framePrivateOwn pl lay rb0 env nextId slots atomBase =
        (ptsToUninit ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 relOff) width ∗ Hole) := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hvalid
  exact framePrivateOwnAux_pad_focus (by omega) hvalid.2 hpad

private theorem frameBase_add_relOff {frameSize : Nat} {sp : BitVec 64} {probeOff : Int}
    (hlo : -(Int.ofNat frameSize) ≤ probeOff) :
    (sp - BitVec.ofNat 64 frameSize) + BitVec.ofNat 64 (Int.ofNat frameSize + probeOff).toNat =
      sp + BitVec.ofInt 64 probeOff := by
  have hnn : 0 ≤ Int.ofNat frameSize + probeOff := by
    simp only [Int.ofNat_eq_natCast] at hlo ⊢; omega
  have h1 : BitVec.ofNat 64 (Int.ofNat frameSize + probeOff).toNat =
      BitVec.ofInt 64 (Int.ofNat frameSize + probeOff) := by
    rw [← BitVec.ofInt_natCast, Int.toNat_of_nonneg hnn]
  rw [h1, BitVec.ofInt_add]
  have hnat : BitVec.ofInt 64 (Int.ofNat frameSize) = BitVec.ofNat 64 frameSize := by
    rw [Int.ofNat_eq_natCast, BitVec.ofInt_natCast]
  rw [hnat]
  bv_omega

private theorem bv64_ofInt_sub (a b : Int) :
    BitVec.ofInt 64 (a - b) = BitVec.ofInt 64 a - BitVec.ofInt 64 b := by
  rw [Int.sub_eq_add_neg, BitVec.ofInt_add, BitVec.ofInt_neg, ← BitVec.sub_eq_add_neg]

private theorem shift12_eq_ofNat (stepPages : BitVec 12) :
    BitVec.zeroExtend 64 stepPages <<< 12 = BitVec.ofNat 64 (stepPages.toNat * 4096) := by
  apply BitVec.eq_of_toNat_eq
  have hlt : stepPages.toNat < 4096 := stepPages.isLt
  simp [BitVec.toNat_shiftLeft, Nat.shiftLeft_eq]

private theorem atomOff_add4' {base : BitVec 64} {off : Nat} :
    (base + BitVec.ofNat 64 off) + 4#64 = base + BitVec.ofNat 64 (off + 4) := by
  rw [BitVec.add_assoc, ← BitVec.ofNat_add]

private theorem atomOff_loopBack {base : BitVec 64} {off : Nat} :
    (base + BitVec.ofNat 64 (off + 12)) + (-12#64) = base + BitVec.ofNat 64 off := by
  have h12 : BitVec.ofNat 64 (off + 12) = BitVec.ofNat 64 off + 12#64 := by
    rw [BitVec.ofNat_add]
  rw [h12]; bv_omega

private theorem fnStateRel_clearFlags {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) :
    FnStateRel pl lay rb0 { st with flags := none } env rb atomBase :=
  ⟨hrel.depth, hrel.vdepth, hrel.slots_len, hrel.len_eq, hrel.sp_bound, hrel.sp_align,
   hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved,
   hrel.gpr_ok, hrel.vreg_ok, hrel.slots_wf, fun _ h => by cases h⟩

private theorem fnStateRel_setPState_noFlags {pl : LinkPlacement} {lay : FrameLayout}
    {rb0 : MachineRegs} {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    {ps : PState} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) (hfl : st.flags = none) :
    FnStateRel pl lay rb0 st env (rb.setPState ps) atomBase := by
  refine ⟨hrel.depth, hrel.vdepth, hrel.slots_len, hrel.len_eq, hrel.sp_bound, hrel.sp_align,
    hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved,
    ?_, ?_, hrel.slots_wf, fun _ h => by rw [hfl] at h; cases h⟩
  · intro idx sv hi hget
    exact hrel.gpr_ok idx sv hi hget
  · intro idx id hget
    exact hrel.vreg_ok idx id hget

private theorem fnStateRel_setSlot_none {pl : LinkPlacement} {lay : FrameLayout}
    {rb0 : MachineRegs} {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    {slotId : Nat} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) :
    FnStateRel pl lay rb0 { st with slots := st.slots.set slotId none } env rb atomBase := by
  refine ⟨hrel.depth, hrel.vdepth, by rw [List.length_set, hrel.slots_len], hrel.len_eq,
    hrel.sp_bound, hrel.sp_align, hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved,
    hrel.gpr_ok, hrel.vreg_ok, ?_, hrel.flags_ok⟩
  intro id sv hget
  by_cases heq : id = slotId
  · subst heq
    by_cases hlt : id < st.slots.length
    · rw [List.getElem?_set_self hlt] at hget; simp at hget
    · rw [List.getElem?_eq_none (by rw [List.length_set]; omega)] at hget; simp at hget
  · rw [List.getElem?_set_ne (Ne.symm heq)] at hget
    exact hrel.slots_wf id sv hget

/-! ## 3. Single-Step Probe Store Soundness -/

private theorem liftStackProbeStep_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {strOff : Nat} {st st1 : FnLiftState} {probeOff : Int}
    {deltaStep opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {kPost : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchkStr : checkFnMachInst atom strOff
      { inst := .str .X64 .xzr (.Offset .sp 0#64), reloc := .none } = true)
    (hstep : liftStackProbeStep lay st probeOff = some st1)
    (hrev : st1.revOps = deltaStep ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 { st with spOff := probeOff } env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (deltaStep.reverse ++ opsTail) env P kPost)
    (hcont : ∀ env' P', FnStateRel pl lay rb0 st1 env' rb atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' kPost →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (strOff + 4))
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st1.nextId st1.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 strOff)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  have hsp_ok : checkMemSPAligned (.str .X64 .xzr (.Offset .sp 0#64)) rb = true :=
    fnStateRel_checkAddrSPAligned hrel (.Offset .sp 0#64)
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 strOff)
      (.str .X64 .xzr (.Offset .sp 0#64)) rb =
      some (rb.sp, leBytes64 0#64, pl.atomAddr atom.id + BitVec.ofNat 64 (strOff + 4), rb) := by
    dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure,
      encodeMemSizedPure, MachineRegs.readReg64]
    rw [BitVec.add_zero, atomOff_add4']
  unfold liftStackProbeStep at hstep
  by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ probeOff) && decide (probeOff ≤ 0) &&
      (probeOff % 16 == 0)) = true
  · simp only [hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hstep
    simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
    obtain ⟨⟨hlo, hhi⟩, _⟩ := hcond
    let st0 : FnLiftState := { st with spOff := probeOff }
    cases hres : resolveDirectPrivateSlot lay .sp st0 0#64 8 with
    | some slotId =>
      rw [hres] at hstep; dsimp only at hstep
      obtain ⟨hwr, _, _, _⟩ := fnSetLoc_meta hstep
      have hd : deltaStep = [] := List.append_cancel_right (hrev.symm.trans hwr)
      subst hd
      dsimp only [List.reverse_nil, List.nil_append] at hwp
      have hfind : lay.findSlotExact (Int.ofNat lay.frameSize + probeOff).toNat 8 = some slotId := by
        unfold resolveDirectPrivateSlot FnLiftState.readRegSym at hres
        dsimp only [st0] at hres
        have hzero : (0#64 : BitVec 64).toInt = 0 := rfl
        rw [hzero, Int.add_zero] at hres
        have hnn : 0 ≤ Int.ofNat lay.frameSize + probeOff := by
          simp only [Int.ofNat_eq_natCast] at hlo ⊢; omega
        simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte,
          decide_eq_true (Int.le_refl probeOff), decide_eq_true hnn, Bool.and_self] at hres
        exact hres
      obtain ⟨hlt, Hole, hfo, hup⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env)
        (nextId := st0.nextId) hvalid hrel.slots_len hfind
      have hst1_eq : st1 = { st0 with slots := st0.slots.set slotId none } := by
        simp only [FnLiftState.setLoc, hrel.slots_len, decide_eq_true hlt, ↓reduceIte,
          Option.some.injEq] at hstep
        exact hstep.symm
      have hrel1 : FnStateRel pl lay rb0 st1 env rb atomBase := by
        rw [hst1_eq]; exact fnStateRel_setSlot_none hrel
      have haddr_eq : (rb0.sp - BitVec.ofNat 64 lay.frameSize) +
          BitVec.ofNat 64 (Int.ofNat lay.frameSize + probeOff).toNat = rb.sp := by
        rw [frameBase_add_relOff hlo, hrel.sp_eq]
      have hbupd1 : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
          |==> (ctx ∗ regsOwn rb ∗ ptsToUninit rb.sp 8 ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
        change ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st0.nextId st0.slots atomBase ∗ P ⊢ _
        rw [hfo, haddr_eq]
        have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env st0.nextId
          rb.sp 8 ((st0.slots[slotId]?).join)
        refine Entails.trans (Entails.of_eq (show
          ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            (slotOwn pl rb0 env st0.nextId rb.sp 8 ((st0.slots[slotId]?).join) atomBase ∗ Hole) ∗ P =
          (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
            slotOwn pl rb0 env st0.nextId rb.sp 8 ((st0.slots[slotId]?).join) atomBase
          by sep_perm)) ?_
        refine Entails.trans (sepConj_mono_right _ h1) ?_
        refine Entails.trans (bupd_frame_l _ _) ?_
        exact bupd_mono (Entails.of_eq (by sep_perm))
      refine Reaches.bupd_left hbupd1 ?_
      refine step_fnAtom_str_uninit hctx hatom_align hchkStr hsp_ok heval (length_leBytes64 _) ?_
      have hbupd2 : ctx ∗ regsOwn rb ∗ ptsTo rb.sp .full (leBytes64 0#64) ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
          |==> (ctx ∗ regsOwn rb ∗
            StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st1.nextId st1.slots atomBase ∗ P) := by
        rw [hst1_eq]; dsimp only; rw [← hup none, haddr_eq]
        have h2 : ptsTo rb.sp .full (leBytes64 0#64) ⊢
            |==> slotOwn pl rb0 env st0.nextId rb.sp 8 none atomBase := by
          simpa [slotOwn, length_leBytes64] using ptsTo_uninit_of_full rb.sp (leBytes64 0#64)
        refine Entails.trans (Entails.of_eq (show
          ctx ∗ regsOwn rb ∗ ptsTo rb.sp .full (leBytes64 0#64) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
          (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
            ptsTo rb.sp .full (leBytes64 0#64)
          by sep_perm)) ?_
        refine Entails.trans (sepConj_mono_right _ h2) ?_
        refine Entails.trans (bupd_frame_l _ _) ?_
        exact bupd_mono (Entails.of_eq (by sep_perm))
      exact Reaches.bupd_left hbupd2 (hcont env P hrel1 hwp)
    | none =>
      rw [hres] at hstep; dsimp only at hstep
      by_cases hpad : lay.isInPad (Int.ofNat lay.frameSize + probeOff).toNat 8 = true
      · simp only [hpad, ↓reduceIte, Option.some.injEq] at hstep
        subst hstep
        have hd : deltaStep = [] := List.append_cancel_right (hrev.symm.trans rfl)
        subst hd
        dsimp only [List.reverse_nil, List.nil_append] at hwp
        obtain ⟨Hole, hfo⟩ := framePrivateOwn_pad_focus (pl := pl) (rb0 := rb0) (env := env)
          (nextId := st.nextId) (slots := st.slots) (atomBase := atomBase) hvalid hpad
        have haddr_eq : (rb0.sp - BitVec.ofNat 64 lay.frameSize) +
            BitVec.ofNat 64 (Int.ofNat lay.frameSize + probeOff).toNat = rb.sp := by
          rw [frameBase_add_relOff hlo, hrel.sp_eq]
        rw [haddr_eq] at hfo
        have hpre : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
            ctx ∗ regsOwn rb ∗ ptsToUninit rb.sp 8 ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) := by
          rw [hfo]; exact Entails.of_eq (by sep_perm)
        refine Reaches.conseq hpre (fun _ => Entails.rfl) ?_
        refine step_fnAtom_str_uninit hctx hatom_align hchkStr hsp_ok heval (length_leBytes64 _) ?_
        have hbupd2 : ctx ∗ regsOwn rb ∗ ptsTo rb.sp .full (leBytes64 0#64) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
            |==> (ctx ∗ regsOwn rb ∗
              StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st0.nextId st0.slots atomBase ∗ P) := by
          change _ ⊢ |==> (ctx ∗ regsOwn rb ∗
            StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P)
          rw [hfo]
          have h2 : ptsTo rb.sp .full (leBytes64 0#64) ⊢ |==> ptsToUninit rb.sp 8 := by
            simpa [length_leBytes64] using ptsTo_uninit_of_full rb.sp (leBytes64 0#64)
          refine Entails.trans (Entails.of_eq (show
            ctx ∗ regsOwn rb ∗ ptsTo rb.sp .full (leBytes64 0#64) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
            (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
              ptsTo rb.sp .full (leBytes64 0#64)
            by sep_perm)) ?_
          refine Entails.trans (sepConj_mono_right _ h2) ?_
          refine Entails.trans (bupd_frame_l _ _) ?_
          exact bupd_mono (Entails.of_eq (by sep_perm))
        exact Reaches.bupd_left hbupd2 (hcont env P hrel hwp)
      · simp only [Bool.eq_false_iff.mpr hpad, Bool.false_eq_true, ↓reduceIte] at hstep
        cases hmat : materializeEntrySp lay st probeOff with
        | none => rw [hmat] at hstep; cases hstep
        | some p =>
          rcases p with ⟨addrId, stA⟩
          rw [hmat] at hstep; simp only [bind, Option.bind, Option.some.injEq] at hstep
          subst hstep
          have hmat0 : materializeEntrySp lay st0 probeOff =
              some (addrId, { stA with spOff := probeOff }) := by
            unfold materializeEntrySp at hmat ⊢
            dsimp only [st0] at hmat ⊢
            split at hmat
            · rename_i hnn
              simp only [hnn, ↓reduceIte]
              cases hf : lay.findAllocaPtr (Int.ofNat lay.frameSize + probeOff).toNat with
              | none => rw [hf] at hmat; cases hmat
              | some q =>
                rcases q with ⟨aId, d⟩
                rw [hf] at hmat; simp only [Option.some.injEq] at hmat ⊢
                obtain ⟨rfl, rfl⟩ := Prod.mk.inj hmat
                rfl
            · cases hmat
          have prA := materializeEntrySp_run (pl := pl) (callees := callees) (rb0 := rb0)
            (rb := rb) hvalid hmat0
          let stB := ({ stA with spOff := probeOff }).emit0 (.const64 0#64) |>.2
          let zeroId := ({ stA with spOff := probeOff }).emit0 (.const64 0#64) |>.1
          have prZ := fnEmit0_run (pl := pl) lay callees rb0 { stA with spOff := probeOff } rb
            (.const64 0#64)
          have prAZ := prA.bind prZ
          let storeOp : Op := .store .X64 (toDeBruijn stB.nextId addrId) (toDeBruijn stB.nextId zeroId)
          have hst1_rev : ({ (stA.emit0 (.const64 0#64)).2.pushEffect
              (.store .X64 (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId addrId)
                (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId (stA.emit0 (.const64 0#64)).1))
              with spOff := probeOff }).revOps = storeOp :: stB.revOps := rfl
          have hdeq : deltaStep = [storeOp] ++ prAZ.delta :=
            List.append_cancel_right (hrev.symm.trans (by rw [hst1_rev, prAZ.revOps_eq]; rfl))
          subst hdeq
          rw [List.reverse_append, List.append_assoc] at hwp
          obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨haddr_lt, haddr_val⟩, hpres12⟩, ⟨_, hzero_val⟩⟩, hwp2⟩ :=
            fnPureRun_exec prAZ prAZ.revOps_eq hrel hwp
          dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
          refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
          dsimp only [wpOpStep, storeOp] at hwp2
          have haddr_e2 : envGet env2 (toDeBruijn stB.nextId addrId) = .i64 rb.sp := by
            rw [hpres12 addrId haddr_lt, haddr_val, hrel.sp_eq]
          have hzero_e2 : envGet env2 (toDeBruijn stB.nextId zeroId) = .i64 0#64 := by
            simpa [zeroId, stB, FnLiftState.emit0, evalPureOp] using hzero_val
          rw [haddr_e2, hzero_e2] at hwp2
          dsimp only [Val.as64, encodeStoreVal] at hwp2
          rcases hwp2 with ⟨R, hpre, hwp3⟩
          have hrel_fin : FnStateRel pl lay rb0
              { (stA.emit0 (.const64 0#64)).2.pushEffect
                  (.store .X64 (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId addrId)
                    (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId (stA.emit0 (.const64 0#64)).1))
                  with spOff := probeOff } env2 rb atomBase :=
            ⟨hrel2.depth, hrel2.vdepth, hrel2.slots_len, hrel2.len_eq, hrel2.sp_bound, hrel2.sp_align,
             hrel2.sp_eq, hrel2.sp_range, hrel2.sp_off_align, hrel2.d_saved,
             hrel2.gpr_ok, hrel2.vreg_ok, hrel2.slots_wf, hrel2.flags_ok⟩
          have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 env2
                ({ (stA.emit0 (.const64 0#64)).2.pushEffect
                    (.store .X64 (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId addrId)
                      (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId (stA.emit0 (.const64 0#64)).1))
                    with spOff := probeOff }).nextId
                ({ (stA.emit0 (.const64 0#64)).2.pushEffect
                    (.store .X64 (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId addrId)
                      (toDeBruijn (stA.emit0 (.const64 0#64)).2.nextId (stA.emit0 (.const64 0#64)).1))
                    with spOff := probeOff }).slots atomBase := by
            change framePrivateOwn pl lay rb0 env st0.nextId st0.slots atomBase ⊢
              framePrivateOwn pl lay rb0 env2 stB.nextId stB.slots atomBase
            rw [prAZ.slots_eq]
            exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
          rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
          · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
                ctx ∗ regsOwn rb ∗ ptsToUninit rb.sp 8 ∗
                (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                  framePrivateOwn pl lay rb0 env2 stB.nextId stB.slots atomBase ∗ R) := by
              refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
                (sepConj_mono hpriv_mono huninit)))) ?_
              exact Entails.of_eq (by sep_perm)
            refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
            refine step_fnAtom_str_uninit hctx hatom_align hchkStr hsp_ok heval (length_leBytes64 _) ?_
            refine Reaches.conseq (Entails.of_eq (show
              ctx ∗ regsOwn rb ∗ ptsTo rb.sp .full (leBytes64 0#64) ∗
                (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                  framePrivateOwn pl lay rb0 env2 stB.nextId stB.slots atomBase ∗ R) =
              ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env2 stB.nextId stB.slots atomBase ∗
                (ptsTo rb.sp .full (leBytes64 0#64) ∗ R)
              by sep_perm)) (fun _ => Entails.rfl) ?_
            exact hcont env2 _ hrel_fin hwp3
          · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
                ctx ∗ regsOwn rb ∗ ptsTo rb.sp .full oldBs ∗
                (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                  framePrivateOwn pl lay rb0 env2 stB.nextId stB.slots atomBase ∗ R) := by
              refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
                (sepConj_mono hpriv_mono hinit)))) ?_
              exact Entails.of_eq (by sep_perm)
            refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
            refine step_fnAtom_str_init hctx hatom_align hchkStr hsp_ok heval (by rw [length_leBytes64, hold_len]) ?_
            refine Reaches.conseq (Entails.of_eq (show
              ctx ∗ regsOwn rb ∗ ptsTo rb.sp .full (leBytes64 0#64) ∗
                (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                  framePrivateOwn pl lay rb0 env2 stB.nextId stB.slots atomBase ∗ R) =
              ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env2 stB.nextId stB.slots atomBase ∗
                (ptsTo rb.sp .full (leBytes64 0#64) ∗ R)
              by sep_perm)) (fun _ => Entails.rfl) ?_
            exact hcont env2 _ hrel_fin hwp3
  · simp only [Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hstep
    cases hstep

/-! ## 4. Multi-Iteration Stack-Probe Loop Soundness -/

private theorem addWithCarry_sub_z (x y : BitVec 64) :
    (AddWithCarry x (~~~y) true).2.z = (x - y == 0#64) := by
  dsimp only [AddWithCarry, AddWithCarry64]
  simp only [↓reduceIte]
  congr 1
  apply BitVec.eq_of_toNat_eq
  have hx := x.isLt
  have hy := y.isLt
  simp only [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth,
    BitVec.toNat_add, BitVec.toNat_not, BitVec.toNat_sub, BitVec.toNat_ofNat]
  omega

private theorem cmp_sp_lim_z_flag {lay : FrameLayout} {rb0 : MachineRegs}
    {limOff probeOff : Int} {m stepBytes : Nat}
    (hvalid : lay.checkValid = true)
    (hstep_pos : 0 < stepBytes)
    (hlim_lo : -(Int.ofNat lay.frameSize) ≤ limOff)
    (hprobe_hi : probeOff ≤ 0)
    (hdiff : probeOff - limOff = Int.ofNat (m * stepBytes)) :
    ((rb0.sp + BitVec.ofInt 64 probeOff) - (rb0.sp + BitVec.ofInt 64 limOff) == 0#64) =
      decide (m = 0) := by
  have hfs_le : lay.frameSize ≤ 1048576 := by
    unfold FrameLayout.checkValid at hvalid
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hvalid
    exact hvalid.1.2
  have hsub : (rb0.sp + BitVec.ofInt 64 probeOff) - (rb0.sp + BitVec.ofInt 64 limOff) =
      BitVec.ofNat 64 (m * stepBytes) := by
    have h1 : (rb0.sp + BitVec.ofInt 64 probeOff) - (rb0.sp + BitVec.ofInt 64 limOff) =
        BitVec.ofInt 64 probeOff - BitVec.ofInt 64 limOff := by bv_omega
    rw [h1, ← bv64_ofInt_sub, hdiff, Int.ofNat_eq_natCast, BitVec.ofInt_natCast]
  rw [hsub]
  have hlt : m * stepBytes < 2 ^ 64 := by
    simp only [Int.ofNat_eq_natCast] at hlim_lo hdiff
    omega
  by_cases hm : m = 0
  · subst hm; simp
  · have hpos : 0 < m * stepBytes := Nat.mul_pos (Nat.pos_of_ne_zero hm) hstep_pos
    have hne : BitVec.ofNat 64 (m * stepBytes) ≠ 0#64 := by
      intro heq
      have hto := congrArg BitVec.toNat heq
      simp only [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt] at hto
      omega
    simp [hm, hne]

/-- Execute one full iteration (`sub sp`; `cmp`/`str`; `b.ne`) of a stack-probe loop.
    When `m = 0` it falls through to `off + 16`; when `m > 0` it branches back to `off`. -/
private theorem liftStackProbeIter_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {limReg : BitVec 5} {stepPages : BitVec 12} {strBeforeCmp : Bool}
    {limOff : Int} {m : Nat} {st st1 : FnLiftState} {dStep opsTail : List Op}
    {env : List Val} {rb : MachineRegs} {P : SepProp}
    {post : BitVec 64 → SepProp} {kPost : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hstep_pos : 0 < stepPages.toNat)
    (hlim_range : -(Int.ofNat lay.frameSize) ≤ limOff ∧ limOff ≤ 0)
    (hchkSub : checkFnMachInst atom off
      { inst := .addSubImm .W64 .SUB .sp .sp stepPages true, reloc := .none } = true)
    (hchk12 : if strBeforeCmp then
        checkFnMachInst atom (off + 4)
          { inst := .str .X64 .xzr (.Offset .sp 0#64), reloc := .none } = true ∧
        checkFnMachInst atom (off + 8)
          { inst := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0, reloc := .none } = true
      else
        checkFnMachInst atom (off + 4)
          { inst := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0, reloc := .none } = true ∧
        checkFnMachInst atom (off + 8)
          { inst := .str .X64 .xzr (.Offset .sp 0#64), reloc := .none } = true)
    (hchkBne : checkFnMachInst atom (off + 12)
      { inst := .bCond .NE (-12#64), reloc := .none } = true)
    (hfl : st.flags = none)
    (hlim_val : rb.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff)
    (hdiff : st.spOff - limOff = Int.ofNat ((m + 1) * (stepPages.toNat * 4096)))
    (hstep : liftStackProbeStep lay st (st.spOff - Int.ofNat (stepPages.toNat * 4096)) = some st1)
    (hdStep : st1.revOps = dStep ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (dStep.reverse ++ opsTail) env P kPost)
    (hnext : ∀ env' P' rb',
      FnStateRel pl lay rb0 st1 env' rb' atomBase →
      rb'.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' kPost →
      Reaches onExit
        (pl.atomAddr atom.id + BitVec.ofNat 64 (if m = 0 then off + 16 else off))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st1.nextId st1.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  have hst1_fl : st1.flags = none := liftStackProbeStep_preserves_none_flags hfl hstep
  have hmul : (m + 1) * (stepPages.toNat * 4096) = m * (stepPages.toNat * 4096) + stepPages.toNat * 4096 := by
    rw [Nat.add_mul, Nat.one_mul]
  have hprobe_diff : (st.spOff - Int.ofNat (stepPages.toNat * 4096)) - limOff =
      Int.ofNat (m * (stepPages.toNat * 4096)) := by
    rw [hmul] at hdiff
    simp only [Int.ofNat_eq_natCast, Int.natCast_add] at hdiff ⊢
    omega
  have hprobe_range : -(Int.ofNat lay.frameSize) ≤ st.spOff - Int.ofNat (stepPages.toNat * 4096) ∧
      st.spOff - Int.ofNat (stepPages.toNat * 4096) ≤ 0 := by
    have hsp_hi := hrel.sp_range.2
    have hlim_lo := hlim_range.1
    simp only [Int.ofNat_eq_natCast] at hprobe_diff hlim_lo ⊢
    omega
  have hprobe_mod16 : (st.spOff - Int.ofNat (stepPages.toNat * 4096)) % 16 = 0 := by
    have hsp16 := hrel.sp_off_align
    simp only [Int.ofNat_eq_natCast]
    omega
  -- Step 1: `sub sp, sp, #stepPages, lsl #12`
  obtain ⟨ha0, hb0, hnone0, hdec0⟩ := checkFnMachInst_none_spec hchkSub
  have hsp1_eq : rb.sp - (BitVec.zeroExtend 64 stepPages <<< 12) =
      rb0.sp + BitVec.ofInt 64 (st.spOff - Int.ofNat (stepPages.toNat * 4096)) := by
    rw [hrel.sp_eq, shift12_eq_ofNat, bv64_ofInt_sub, Int.ofNat_eq_natCast, BitVec.ofInt_natCast]
    bv_omega
  let rb1 : MachineRegs := rb.writeReg64 .sp (rb.sp - (BitVec.zeroExtend 64 stepPages <<< 12))
  have hrel1 : FnStateRel pl lay rb0 { st with spOff := st.spOff - Int.ofNat (stepPages.toNat * 4096) }
      env rb1 atomBase :=
    fnStateRel_setSpOff hrel hsp1_eq hprobe_range hprobe_mod16
  have hlim_val1 : rb1.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff := by
    have hr : rb1.readReg64 (.gpr limReg) = rb.readReg64 (.gpr limReg) := by
      dsimp only [rb1, MachineRegs.writeReg64, MachineRegs.readReg64]
      cases limReg using fin32_elim <;> rfl
    rw [hr, hlim_val]
  have heval0 : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.addSubImm .W64 .SUB .sp .sp stepPages true) rb =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb1) := by
    dsimp only [evalPureInstr?, evalAddSubImmPure, evalAddSubNoCarry, applyOptPState,
      MachineRegs.writeReg, MachineRegs.readReg, rb1]
    rw [atomOff_add4']
    rfl
  refine step_atom_pure_noReloc hctx ha0 hb0 hnone0 hatom_align hdec0 heval0 ?_
  -- Steps 2 & 3: `cmp` and `str` in either order, followed by Step 4: `b.ne #-12`
  obtain ⟨ha3, hb3, hnone3, hdec3⟩ := checkFnMachInst_none_spec hchkBne
  have hstep_cmp : ∀ (cmpOff : Nat) (stC : FnLiftState) (envC : List Val) (rbC : MachineRegs)
      (PC : SepProp),
      checkFnMachInst atom cmpOff
        { inst := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0, reloc := .none } = true →
      stC.flags = none →
      rbC.sp = rb0.sp + BitVec.ofInt 64 (st.spOff - Int.ofNat (stepPages.toNat * 4096)) →
      rbC.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff →
      FnStateRel pl lay rb0 stC envC rbC atomBase →
      (∀ rbC', FnStateRel pl lay rb0 stC envC rbC' atomBase →
        rbC'.pstate.z = decide (m = 0) →
        rbC'.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (cmpOff + 4))
          (ctx ∗ regsOwn rbC' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 envC stC.nextId stC.slots atomBase ∗ PC) post) →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 cmpOff)
        (ctx ∗ regsOwn rbC ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 envC stC.nextId stC.slots atomBase ∗ PC) post := by
    intro cmpOff stC envC rbC PC hchkC hflC hspC hlimC hrelC hkC
    obtain ⟨haC, hbC, hnoneC, hdecC⟩ := checkFnMachInst_none_spec hchkC
    let awc := evalAddSubNoCarry .W64 .SUBS rbC.sp (rbC.readReg64 (.gpr limReg))
    let rbC' := applyOptPState rbC awc.2
    have hrelC' : FnStateRel pl lay rb0 stC envC rbC' atomBase := by
      dsimp only [rbC', awc, evalAddSubNoCarry, applyOptPState]
      exact fnStateRel_setPState_noFlags hrelC hflC
    have hzC' : rbC'.pstate.z = decide (m = 0) := by
      dsimp only [rbC', awc, evalAddSubNoCarry, applyOptPState, MachineRegs.setPState, subPState]
      rw [hspC, hlimC, addWithCarry_sub_z]
      exact cmp_sp_lim_z_flag hvalid (by omega) hlim_range.1 hprobe_range.2 hprobe_diff
    have hevalC : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 cmpOff)
        (.addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0) rbC =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (cmpOff + 4), rbC') := by
      dsimp only [evalPureInstr?, evalAddSubExtPure, Arm64.extendVal, MachineRegs.readReg,
        MachineRegs.writeReg, MachineRegs.writeReg64, rbC', awc]
      simp only [BitVec.shiftLeft_zero]
      rw [atomOff_add4']
      rfl
    refine step_atom_pure_noReloc hctx haC hbC hnoneC hatom_align hdecC hevalC ?_
    exact hkC rbC' hrelC' hzC' hlimC
  have hstep_bne : ∀ (envC : List Val) (PC : SepProp) (rbC : MachineRegs),
      FnStateRel pl lay rb0 st1 envC rbC atomBase →
      rbC.pstate.z = decide (m = 0) →
      rbC.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail envC PC kPost →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 12))
        (ctx ∗ regsOwn rbC ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 envC st1.nextId st1.slots atomBase ∗ PC) post := by
    intro envC PC rbC hrelC hzC hlimC hwpC
    have hcondBne : ConditionHolds .NE rbC.pstate = !decide (m = 0) := by
      unfold ConditionHolds; rw [hzC]
    have heval3 : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 12))
        (.bCond .NE (-12#64)) rbC =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (if m = 0 then off + 16 else off), rbC) := by
      dsimp only [evalPureInstr?]
      rw [hcondBne]
      by_cases hm : m = 0
      · simp only [hm, decide_true, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
        rw [atomOff_add4']
      · simp only [hm, decide_false, Bool.not_false, ↓reduceIte]
        rw [atomOff_loopBack]
    refine step_atom_pure_noReloc hctx ha3 hb3 hnone3 hatom_align hdec3 heval3 ?_
    exact hnext envC PC rbC hrelC hlimC hwpC
  cases strBeforeCmp with
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte] at hchk12
    refine hstep_cmp (off + 4) { st with spOff := st.spOff - Int.ofNat (stepPages.toNat * 4096) }
      env rb1 P hchk12.1 hfl hrel1.sp_eq hlim_val1 hrel1 ?_
    intro rb2 hrel2 hz2 hlim2
    refine liftStackProbeStep_sound (st := st) hvalid hctx hatom_align hchk12.2 hstep hdStep hrel2 hwp ?_
    intro env' P' hrel' hwp'
    exact hstep_bne env' P' rb2 hrel' hz2 hlim2 hwp'
  | true =>
    simp only [↓reduceIte] at hchk12
    refine liftStackProbeStep_sound hvalid hctx hatom_align hchk12.1 hstep hdStep hrel1 hwp ?_
    intro env' P' hrel' hwp'
    refine hstep_cmp (off + 8) st1 env' rb1 P' hchk12.2 hst1_fl
      (by rw [hrel'.sp_eq, liftStackProbeStep_spOff hstep]) hlim_val1 hrel' ?_
    intro rb2 hrel2 hz2 hlim2
    exact hstep_bne env' P' rb2 hrel2 hz2 hlim2 hwp'

private theorem liftStackProbeLoopAux_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {limReg : BitVec 5} {stepPages : BitVec 12} {strBeforeCmp : Bool}
    {limOff : Int}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hstep_pos : 0 < stepPages.toNat)
    (hlim_range : -(Int.ofNat lay.frameSize) ≤ limOff ∧ limOff ≤ 0)
    (hchkSub : checkFnMachInst atom off
      { inst := .addSubImm .W64 .SUB .sp .sp stepPages true, reloc := .none } = true)
    (hchk12 : if strBeforeCmp then
        checkFnMachInst atom (off + 4)
          { inst := .str .X64 .xzr (.Offset .sp 0#64), reloc := .none } = true ∧
        checkFnMachInst atom (off + 8)
          { inst := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0, reloc := .none } = true
      else
        checkFnMachInst atom (off + 4)
          { inst := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0, reloc := .none } = true ∧
        checkFnMachInst atom (off + 8)
          { inst := .str .X64 .xzr (.Offset .sp 0#64), reloc := .none } = true)
    (hchkBne : checkFnMachInst atom (off + 12)
      { inst := .bCond .NE (-12#64), reloc := .none } = true) :
    ∀ (m : Nat) {st st' : FnLiftState} {delta opsTail : List Op}
      {env : List Val} {rb : MachineRegs} {P : SepProp}
      {post : BitVec 64 → SepProp} {kPost : List Val → SepProp → Prop},
      st.flags = none →
      rb.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff →
      st.spOff - limOff = Int.ofNat ((m + 1) * (stepPages.toNat * 4096)) →
      liftStackProbeLoopAux lay (stepPages.toNat * 4096) (m + 1) st = some st' →
      st'.revOps = delta ++ st.revOps →
      FnStateRel pl lay rb0 st env rb atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P kPost →
      (∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
        wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' kPost →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 16))
          (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  intro m
  induction m with
  | zero =>
    intro st st' delta opsTail env rb P post kPost hfl hlim_val hdiff hlift hrev hrel hwp hcont
    unfold liftStackProbeLoopAux at hlift
    cases hstep : liftStackProbeStep lay st (st.spOff - Int.ofNat (stepPages.toNat * 4096)) with
    | none => rw [hstep] at hlift; cases hlift
    | some st1 =>
      rw [hstep] at hlift
      dsimp only [bind, Option.bind, liftStackProbeLoopAux] at hlift
      injection hlift with hst'_eq
      have hst1_fl : st1.flags = none := liftStackProbeStep_preserves_none_flags hfl hstep
      have hst1_eq : st1 = st' := by
        rw [← hst'_eq]; cases st1; simp_all
      subst hst1_eq
      refine liftStackProbeIter_sound (m := 0) hvalid hctx hatom_align hstep_pos hlim_range
        hchkSub hchk12 hchkBne hfl hlim_val hdiff hstep hrev hrel hwp ?_
      intro env' P' rb' hrel' _ hwp'
      simpa using hcont env' P' rb' hrel' hwp'
  | succ m ih =>
    intro st st' delta opsTail env rb P post kPost hfl hlim_val hdiff hlift hrev hrel hwp hcont
    unfold liftStackProbeLoopAux at hlift
    cases hstep : liftStackProbeStep lay st (st.spOff - Int.ofNat (stepPages.toNat * 4096)) with
    | none => rw [hstep] at hlift; cases hlift
    | some st1 =>
      rw [hstep] at hlift; dsimp only [bind, Option.bind] at hlift
      obtain ⟨dStep, hdStep⟩ := liftStackProbeStep_delta hvalid hstep
      obtain ⟨dRest, hdRest⟩ := liftStackProbeLoopAux_delta hvalid hlift
      have hdeq : delta = dRest ++ dStep :=
        List.append_cancel_right (hrev.symm.trans (by rw [hdRest, hdStep, List.append_assoc]))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      have hst1_fl : st1.flags = none := liftStackProbeStep_preserves_none_flags hfl hstep
      have hst1_diff : st1.spOff - limOff = Int.ofNat ((m + 1) * (stepPages.toNat * 4096)) := by
        rw [liftStackProbeStep_spOff hstep]
        have hmul : (m + 1 + 1) * (stepPages.toNat * 4096) =
            (m + 1) * (stepPages.toNat * 4096) + stepPages.toNat * 4096 := by
          rw [Nat.add_mul, Nat.one_mul]
        rw [hmul] at hdiff
        simp only [Int.ofNat_eq_natCast, Int.natCast_add] at hdiff ⊢
        omega
      refine liftStackProbeIter_sound (m := m + 1) hvalid hctx hatom_align hstep_pos hlim_range
        hchkSub hchk12 hchkBne hfl hlim_val hdiff hstep hdStep hrel hwp ?_
      intro env' P' rb' hrel' hlim' hwp'
      simpa using ih hst1_fl hlim' hst1_diff hlift hdRest hrel' hwp' hcont

theorem liftFnInst_stackProbeLoop_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {inst : Instr} {limReg : BitVec 5} {stepPages : BitVec 12} {strBeforeCmp : Bool}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {kPost : List Val → SepProp → Prop}
    {flavor : AbiFlavor}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off
      { inst := inst, reloc := .stackProbeLoop limReg stepPages strBeforeCmp } = true)
    (hlift : liftFnInst lay st
      { inst := inst, reloc := .stackProbeLoop limReg stepPages strBeforeCmp } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P kPost)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' kPost →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 16))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  obtain ⟨_, _, hlim_lt, hstep_pos, hchkSub, hchk12, hchkBne⟩ := checkFnMachInst_stackProbeLoop_spec hchk
  unfold liftFnInst at hlift
  simp only [decide_eq_true hlim_lt, decide_eq_true hstep_pos, Bool.and_self,
    Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
  cases hget : st.gpr.get limReg.toNat with
  | none => rw [hget] at hlift; cases hlift
  | some sv =>
    cases sv with
    | ssa _ _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
      rw [hget] at hlift; cases hlift
    | entrySp limOff =>
      rw [hget] at hlift; dsimp only at hlift
      by_cases hcond : (decide (0 < st.spOff - limOff) &&
          ((st.spOff - limOff) % Int.ofNat (stepPages.toNat * 4096) == 0) &&
          decide (-(Int.ofNat lay.frameSize) ≤ limOff) && decide (limOff ≤ 0) &&
          (limOff % 16 == 0)) = true
      · simp only [hcond, ↓reduceIte] at hlift
        by_cases hk_le : decide (((st.spOff - limOff) / Int.ofNat (stepPages.toNat * 4096)).toNat ≤ 256) = true
        · simp only [hk_le, ↓reduceIte] at hlift
          simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
          obtain ⟨⟨⟨⟨hpos, hmod⟩, hlim_lo⟩, hlim_hi⟩, _⟩ := hcond
          have hdiff_nat : Int.ofNat (st.spOff - limOff).toNat = st.spOff - limOff := by
            simp only [Int.ofNat_eq_natCast]; omega
          have hmod_nat : (st.spOff - limOff).toNat % (stepPages.toNat * 4096) = 0 := by
            rw [← hdiff_nat, Int.ofNat_eq_natCast, Int.ofNat_eq_natCast, ← Int.natCast_emod] at hmod
            exact Int.ofNat.inj hmod
          have hdiv_eq : ((st.spOff - limOff) / Int.ofNat (stepPages.toNat * 4096)).toNat =
              (st.spOff - limOff).toNat / (stepPages.toNat * 4096) := by
            rw [← hdiff_nat, Int.ofNat_eq_natCast, Int.ofNat_eq_natCast, ← Int.natCast_ediv]; rfl
          have hk_pos : 0 < ((st.spOff - limOff) / Int.ofNat (stepPages.toNat * 4096)).toNat := by
            rw [hdiv_eq]
            have hdn : 0 < (st.spOff - limOff).toNat := by omega
            have hdm := Nat.div_add_mod (st.spOff - limOff).toNat (stepPages.toNat * 4096)
            rw [hmod_nat, Nat.add_zero] at hdm
            by_cases hz : (st.spOff - limOff).toNat / (stepPages.toNat * 4096) = 0
            · rw [hz, Nat.mul_zero] at hdm; omega
            · omega
          obtain ⟨m, hm⟩ := Nat.exists_eq_succ_of_ne_zero (Nat.ne_of_gt hk_pos)
          have hm' : ((st.spOff - limOff) / Int.ofNat (stepPages.toNat * 4096)).toNat = m + 1 := hm
          have hdiff_eq : st.spOff - limOff = Int.ofNat ((m + 1) * (stepPages.toNat * 4096)) := by
            have hdm := Nat.div_add_mod (st.spOff - limOff).toNat (stepPages.toNat * 4096)
            rw [hmod_nat, Nat.add_zero, ← hdiv_eq, hm', Nat.mul_comm] at hdm
            rw [← hdiff_nat, hdm]
          have hlim_val : rb.readReg64 (.gpr limReg) = rb0.sp + BitVec.ofInt 64 limOff :=
            (hrel.gpr_ok limReg (.entrySp limOff) hlim_lt hget).2
          have hlift' : liftStackProbeLoopAux lay (stepPages.toNat * 4096) (m + 1)
              { st with flags := none } = some st' := by
            rw [← hm']
            exact liftStackProbeLoopAux_flags_irrel hlift
          exact liftStackProbeLoopAux_sound (st := { st with flags := none })
            hvalid hctx hatom_align hstep_pos
            ⟨hlim_lo, hlim_hi⟩ hchkSub hchk12 hchkBne m rfl hlim_val hdiff_eq hlift' hrev
            (fnStateRel_clearFlags hrel) hwp hcont
        · simp only [Bool.eq_false_iff.mpr hk_le, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
      · simp only [Bool.eq_false_iff.mpr hcond, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift

end VDec.Lift
