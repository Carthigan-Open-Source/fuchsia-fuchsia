/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnAluSound
import ProofLib.BV.Atomics
import ProofLib.VDec.Lift.LeafAluSound

/-!
# Function-Level Atomic Load, Store, RMW, CAS, & Exclusive-Store Soundness (`VDec.Lift.FnAtomicSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftFnLoadAtomic_sound` (`LDAR*`, `LDXR*`, `LDAPR*` → `Op.loadAtomic`),
  - `liftFnStoreAtomic_sound` (`STLR*` → `Op.storeAtomic`),
  - `liftFnAtomicRmw_sound` (`LD<op>*`, `SWP*` → `Op.atomicRmw`),
  - `liftFnCas_sound` (`CAS*` → `Op.cas`),
  - `liftFnStxr_sound` (`STXR*`, `STLXR*` → `Op.stxr`).
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Pure Width, Byte, & Alignment Bridges -/

private theorem fnStateRel_checkRegSPAligned {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) (rn : Reg) :
    checkRegSPAlignedPure rb rn = true := by
  have h := fnStateRel_checkAddrSPAligned hrel (.Offset rn 0#64)
  simpa [checkAddrSPAlignedPure, AddrMode.baseReg] using h

private def atomicRegWidth : MemWidth → RegWidth
  | .X64 => .W64
  | _ => .W32

private theorem decodeUnsigned64_eq (sz : MemWidth) (bs : List (BitVec 8)) :
    decodeUnsigned64 sz bs = decodeMemSizedPure sz false bs 0 := by
  cases sz with
  | B8 => cases bs <;> rfl
  | H16 | W32 | X64 =>
    simp [decodeUnsigned64, decodeMemSizedPure, Val.as64]

private theorem decodeLoadVal_atomic_eq (sz : MemWidth) (bs : List (BitVec 8)) :
    let out64 := sz == .X64
    let raw := decodeMemSizedPure sz false bs 0
    match atomicRegWidth sz with
    | .W64 => decodeLoadVal sz false out64 bs = .i64 raw
    | .W32 => decodeLoadVal sz false out64 bs = .i32 (raw.truncate 32) := by
  cases sz with
  | X64 => rfl
  | W32 =>
    change Val.i32 (word32OfBytesLE bs 0) = Val.i32 ((word32OfBytesLE bs 0).zeroExtend 64 |>.truncate 32)
    congr 1
    simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
  | H16 =>
    change Val.i32 ((word16OfBytesLE bs 0).zeroExtend 32) =
      Val.i32 (((word16OfBytesLE bs 0).zeroExtend 64).truncate 32)
    congr 1
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [BitVec.truncate_eq_setWidth, hi]
  | B8 =>
    have hhead : bs.headD 0#8 = bs.getD 0 0#8 := by cases bs <;> rfl
    change Val.i32 ((bs.headD 0#8).zeroExtend 32) =
      Val.i32 (((bs.getD 0 0#8).zeroExtend 64).truncate 32)
    rw [hhead]
    congr 1
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [BitVec.truncate_eq_setWidth, hi]

private theorem encodeStoreVal_i64_eq (sz : MemWidth) (v : BitVec 64) :
    encodeStoreVal sz (.i64 v) = encodeMemSizedPure sz v := by
  cases sz with
  | X64 => rfl
  | W32 => rfl
  | H16 =>
    simp only [encodeStoreVal, encodeMemSizedPure, Val.as32, BitVec.truncate_eq_setWidth]
    congr 1; exact BitVec.setWidth_setWidth_of_le v (by decide : 16 ≤ 32)
  | B8 =>
    simp only [encodeStoreVal, encodeMemSizedPure, Val.as32, BitVec.truncate_eq_setWidth]
    congr 1; exact BitVec.setWidth_setWidth_of_le v (by decide : 8 ≤ 32)

private theorem encodeStoreVal_sub32_eq (sz : MemWidth) (v : BitVec 64) (h : sz ≠ .X64) :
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

private theorem encodeStoreVal_length_atom (sz : MemWidth) (v : Val) :
    (encodeStoreVal sz v).length = sz.bytes := by
  cases sz <;> simp [encodeStoreVal, MemWidth.bytes, Arm64.leBytes16, Arm64.leBytes32, Arm64.leBytes64]

private theorem mask_zext_trunc32 (sz : MemWidth) (h : sz ≠ .X64) (v : BitVec 64) :
    let bits := sz.bytes * 8
    let mask : BitVec 64 := if bits ≥ 64 then BitVec.allOnes 64 else (1#64 <<< bits) - 1#64
    (v.truncate 32).zeroExtend 64 &&& mask = v &&& mask := by
  cases sz with
  | X64 => exact absurd rfl h
  | W32 =>
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.getLsbD_and, BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, hi]
    by_cases h32 : i < 32
    · simp [h32]
    · have hm : ((4294967295#64 : BitVec 64).getLsbD i) = false := by revert i hi h32; decide
      simpa [MemWidth.bytes] using congrArg (fun b => (decide (i < 32) && v.getLsbD i && b) = (v.getLsbD i && b)) hm |>.mpr (by simp)
  | H16 =>
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.getLsbD_and, BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, hi]
    by_cases h32 : i < 32
    · simp [h32]
    · have hm : ((65535#64 : BitVec 64).getLsbD i) = false := by revert i hi h32; decide
      simpa [MemWidth.bytes] using congrArg (fun b => (decide (i < 32) && v.getLsbD i && b) = (v.getLsbD i && b)) hm |>.mpr (by simp)
  | B8 =>
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.getLsbD_and, BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, hi]
    by_cases h32 : i < 32
    · simp [h32]
    · have hm : ((255#64 : BitVec 64).getLsbD i) = false := by revert i hi h32; decide
      simpa [MemWidth.bytes] using congrArg (fun b => (decide (i < 32) && v.getLsbD i && b) = (v.getLsbD i && b)) hm |>.mpr (by simp)

private theorem evalAtomicOp_sub32_eq (op : AtomicOp) (sz : MemWidth) (h : sz ≠ .X64)
    (old v : BitVec 64) :
    evalAtomicOp op sz old ((v.truncate 32).zeroExtend 64) = evalAtomicOp op sz old v := by
  unfold evalAtomicOp
  dsimp only
  have hm := mask_zext_trunc32 sz h v
  dsimp only at hm
  rw [hm]

private theorem casExpectedVal_sub32_eq (sz : MemWidth) (h : sz ≠ .X64) (v : BitVec 64) :
    casExpectedVal sz (.i32 (v.truncate 32)) = casExpectedPure sz v := by
  cases sz with
  | X64 => exact absurd rfl h
  | W32 => rfl
  | H16 =>
    simp only [casExpectedVal, casExpectedPure, Val.as32, BitVec.truncate_eq_setWidth]
    congr 1; exact BitVec.setWidth_setWidth_of_le v (by decide : 16 ≤ 32)
  | B8 =>
    simp only [casExpectedVal, casExpectedPure, Val.as32, BitVec.truncate_eq_setWidth]
    congr 1; exact BitVec.setWidth_setWidth_of_le v (by decide : 8 ≤ 32)

private theorem regWidth_atomic_ty (sz : MemWidth) :
    tyOfWidth (atomicRegWidth sz) = if (sz == .X64) then .i64 else .i32 := by
  cases sz <;> rfl

/-! ## 2. Exact Atom Steppers for Atomic RMW (`CAS*`, `LD<op>*`, `SWP*`) & `STXR*` -/

private theorem step_fnAtom_rmw_exact {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)} {width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (hlen : oldBs.length = width)
    (hfin : evalMemRmwFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb oldBs =
      some (newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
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
  refine Reaches.step_evalMemRmw_in_ctx hcode halign_pc hdec hal had hlen hfin ?_
  exact Reaches.conseq (Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _))
    (Entails.of_eq (by sep_perm))) (fun _ => Entails.rfl) hcont

private theorem step_fnAtom_stxr_exact {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {sz : MemWidth} {rel : Bool} {ws rn rt : Reg}
    {rb : MachineRegs} {ea : BitVec 64} {oldBs newBs : List (BitVec 8)} {fuel : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stxr sz rel ws rn rt, reloc := .none } = true)
    (hal : checkAtomicAligned (.stxr sz rel ws rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (hlen : oldBs.length = sz.bytes)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn (rb.writeReg .W32 ws 0#64) ∗ ptsTo ea .full newBs ∗ exclFuel fuel ∗ R) post)
    (hcont_fail : 0 < fuel → Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn (rb.writeReg .W32 ws 1#64) ∗ ptsTo ea .full oldBs ∗ exclFuel (fuel - 1) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo ea .full oldBs ∗ exclFuel fuel ∗ R) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  have hcw := Entails.trans hctx (codeAtomLoaded_word_noReloc ha hb hnone hatom_align)
  refine Reaches.conseq (sepConj_mono_left _ (Entails.trans (Entails.of_eq (pers_dup ctx))
    (sepConj_mono_right ctx hcw))) (fun _ => Entails.rfl) ?_
  refine Reaches.conseq (Entails.of_eq (show (ctx ∗ (⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)))) ∗
      regsOwn rb ∗ ptsTo ea .full oldBs ∗ exclFuel fuel ∗ R =
      ⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ∗
      regsOwn rb ∗ ptsTo ea .full oldBs ∗ exclFuel fuel ∗ R by sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.pure_left; intro halign_pc
  have hcode : (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (leBytes32 (word32OfBytesLE atom.bytes off)) := sepConj_elim_left _ _
  refine Reaches.step_stxr_in_ctx hcode halign_pc hdec hal hea hlen hnew ?_ ?_
  · rw [atomOff_add4]
    exact Reaches.conseq (Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _))
      (Entails.of_eq (by sep_perm))) (fun _ => Entails.rfl) hcont_ok
  · intro hf
    rw [atomOff_add4]
    exact Reaches.conseq (Entails.trans (sepConj_mono_left _ (sepConj_elim_right _ _))
      (Entails.of_eq (by sep_perm))) (fun _ => Entails.rfl) (hcont_fail hf)

/-! ## 3. Atomic Load (`LDAR*`, `LDXR*`, `LDAPR*`) & Store-Release (`STLR*`) Soundness -/

theorem liftFnLoadAtomic_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {inst : Instr} {w : MemWidth} {rn rt : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp_eq : checkMemSPAligned inst rb = (checkRegSPAlignedPure rb rn && w.isAligned (rb.readReg64 rn)))
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (rb.readReg64 rn, w.bytes))
    (hfin_eq : ∀ bs : List (BitVec 8),
      evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb bs =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
          rb.writeReg (match w with | .X64 => .W64 | _ => .W32) rt (decodeMemSizedPure w false bs 0)))
    (hlift : liftFnLoadAtomic lay st w rn rt = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnLoadAtomic at hlift
  cases hr : st.readReg64 lay rn with
  | none => simp [hr] at hlift
  | some p =>
    rcases p with ⟨addrId, st1⟩; simp only [hr, bind, Option.bind] at hlift
    have prA := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
    let out64 : Bool := w == .X64
    let loadOp : Op := .loadAtomic w out64 (toDeBruijn st1.nextId addrId)
    let st2 := (st1.pushOp loadOp).2
    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have hdeq : delta = [loadOp] ++ prA.delta :=
      List.append_cancel_right (hrev.symm.trans (by rw [hwr]; dsimp only [FnLiftState.pushOp]; rw [prA.revOps_eq]; rfl))
    subst hdeq
    rw [List.reverse_append, List.append_assoc] at hwp
    obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_val⟩, hwp1⟩ :=
      fnPureRun_exec prA prA.revOps_eq hrel hwp
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
    refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
    dsimp only [wpOpStep, loadOp] at hwp1
    rw [haddr_val] at hwp1
    dsimp only [Val.as64] at hwp1
    rcases hwp1 with ⟨hal_ea, dq, bs, R, hlen, hent, hwp2⟩
    let env2 := decodeLoadVal w false out64 bs :: env1
    have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase := fnStateRel_pushOp hrel1 loadOp _
    have hdec_eq := decodeLoadVal_atomic_eq w bs
    have hval_at : envGet env2 (toDeBruijn st2.nextId st1.nextId) = decodeLoadVal w false out64 bs :=
      envGet_cons_zero _ _ _
    have hlift_rw : st2.writeGpr rt (.ssa (st1.pushOp loadOp).1 (tyOfWidth (atomicRegWidth w))) = some st' := by
      rw [regWidth_atomic_ty]; exact hlift
    have hrel' := fnStateRel_writeGprW (val64 := decodeMemSizedPure w false bs 0) hrel2 hlift_rw
      (by dsimp only [st2, FnLiftState.pushOp]; omega)
      (by cases w <;> (dsimp only [atomicRegWidth, FnLiftState.pushOp]; rw [hval_at]; exact hdec_eq))
    have hpres02 : ∀ id, id < st.nextId →
        envGet env2 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
      intro id hid
      rw [hn]
      have hid1 : id < st1.nextId := Nat.lt_of_lt_of_le hid prA.nextId_le
      exact (envGet_cons_succ _ env1 st1.nextId id hid1).trans (hpres01 id hid)
    have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
        framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase := by
      rw [hsl, show st2.slots = st1.slots from rfl, prA.slots_eq]
      exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
    have hsp_ok : checkMemSPAligned inst rb = true := by
      rw [hsp_eq, fnStateRel_checkRegSPAligned hrel rn, hal_ea]; rfl
    have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
        ctx ∗ regsOwn rb ∗ ptsTo (rb.readReg64 rn) dq bs ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) := by
      refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
        (sepConj_mono hpriv_mono hent)))) ?_
      exact Entails.of_eq (by sep_perm)
    refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
    have hfin_bs : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb bs =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
          rb.writeReg (atomicRegWidth w) rt (decodeMemSizedPure w false bs 0)) := by
      cases w <;> exact hfin_eq bs
    refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had hlen hfin_bs ?_
    refine Reaches.conseq (Entails.of_eq (show
      ctx ∗ regsOwn (rb.writeReg (atomicRegWidth w) rt (decodeMemSizedPure w false bs 0)) ∗ ptsTo (rb.readReg64 rn) dq bs ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) =
      ctx ∗ regsOwn (rb.writeReg (atomicRegWidth w) rt (decodeMemSizedPure w false bs 0)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ (ptsTo (rb.readReg64 rn) dq bs ∗ R)
      by sep_perm)) (fun _ => Entails.rfl) ?_
    exact hcont env2 (ptsTo (rb.readReg64 rn) dq bs ∗ R) _ hrel' hwp2

theorem liftFnStoreAtomic_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : MemWidth} {rn rt : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldarStlr w false rn rt, reloc := .none } = true)
    (hlift : liftFnStoreAtomic lay st w rn rt = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnStoreAtomic at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have prA := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
    have hcore : ∀ (valId : Nat) (st2 : FnLiftState),
        FnPureRun pl lay callees rb0 st1 st2 rb (fun env2 =>
          valId < st2.nextId ∧
          encodeStoreVal w (envGet env2 (toDeBruijn st2.nextId valId)) =
            encodeMemSizedPure w (rb.readReg64 rt)) →
        some (st2.pushEffect (.storeAtomic w (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))) = some st' →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
      intro valId st2 prV hfin_st
      simp only [Option.some.injEq] at hfin_st; subst hfin_st
      have prAV := prA.bind prV
      let storeOp : Op := .storeAtomic w (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)
      have hdeq : delta = [storeOp] ++ prAV.delta :=
        List.append_cancel_right (hrev.symm.trans (by dsimp only [FnLiftState.pushEffect]; rw [prAV.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨haddr_lt, haddr_val⟩, hpres12⟩, ⟨_, hbytes_eq⟩⟩, hwp2⟩ :=
        fnPureRun_exec prAV prAV.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
      refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
      dsimp only [wpOpStep, storeOp] at hwp2
      have haddr_e2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (rb.readReg64 rn) :=
        (hpres12 addrId haddr_lt).trans haddr_val
      rw [haddr_e2, hbytes_eq] at hwp2
      dsimp only [Val.as64] at hwp2
      rcases hwp2 with ⟨hal_ea, R, hbupd_pre, hwp3⟩
      have hrel' : FnStateRel pl lay rb0 (st2.pushEffect storeOp) env2 rb atomBase :=
        ⟨hrel2.depth, hrel2.vdepth, hrel2.slots_len, hrel2.len_eq, hrel2.sp_bound, hrel2.sp_align,
         hrel2.sp_eq, hrel2.sp_range, hrel2.sp_off_align, hrel2.d_saved,
         hrel2.gpr_ok, hrel2.vreg_ok, hrel2.slots_wf, hrel2.flags_ok⟩
      have hlen_new : (encodeMemSizedPure w (rb.readReg64 rt)).length = w.bytes := by
        rw [← hbytes_eq]; exact encodeStoreVal_length_atom w _
      have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase := by
        rw [prAV.slots_eq]; exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
      have hsp_ok : checkMemSPAligned (.ldarStlr w false rn rt) rb = true := by
        dsimp only [checkMemSPAligned]
        rw [fnStateRel_checkRegSPAligned hrel rn, hal_ea]; rfl
      have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldarStlr w false rn rt) rb =
          some (rb.readReg64 rn, encodeMemSizedPure w (rb.readReg64 rt),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb) := by
        dsimp only [evalMemWrite?]; rw [atomOff_add4]
      have hpre_bupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
          |==> (ctx ∗ regsOwn rb ∗ ptsToUninit (rb.readReg64 rn) w.bytes ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗ R)) := by
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono hpriv_mono hbupd_pre)))) ?_
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (bupd_frame_l _ _)))) ?_
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (bupd_frame_l _ _))) ?_
        refine Entails.trans (sepConj_mono_right _ (bupd_frame_l _ _)) ?_
        refine Entails.trans (bupd_frame_l _ _) ?_
        exact bupd_mono (Entails.of_eq (by sep_perm))
      refine Reaches.bupd_left hpre_bupd ?_
      refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval hlen_new ?_
      refine Reaches.conseq (Entails.of_eq (show
        ctx ∗ regsOwn rb ∗ ptsTo (rb.readReg64 rn) .full (encodeMemSizedPure w (rb.readReg64 rt)) ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗ R) =
        ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗
          (ptsTo (rb.readReg64 rn) .full (encodeMemSizedPure w (rb.readReg64 rt)) ∗ R)
        by sep_perm)) (fun _ => Entails.rfl) ?_
      exact hcont env2 _ rb hrel' hwp3
    cases w with
    | X64 =>
      cases hr2 : st1.readReg64 lay rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        exact hcore valId st2
          ((fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2).map
            fun env2 ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; rfl⟩) hlift
    | B8 | H16 | W32 =>
      cases hr2 : st1.readReg32 rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        exact hcore valId st2
          ((fnReadReg32_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) hr2).map
            fun env2 ⟨hlt, hv⟩ => ⟨hlt, by
              rw [hv]; exact encodeStoreVal_sub32_eq _ (rb.readReg64 rt) (by intro hc; cases hc)⟩) hlift

/-! ## 4. LSE Atomic RMW (`LD<op>*`, `SWP*`), `CAS*`, & `STXR*` Soundness -/

theorem liftFnAtomicRmw_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {op : AtomicOp} {w : MemWidth} {acq rel : Bool} {rs rn rt : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .atomicRmw op w acq rel rs rn rt, reloc := .none } = true)
    (hlift : liftFnAtomicRmw lay st op w rs rn rt = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnAtomicRmw at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have prA := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
    let out64 : Bool := w == .X64
    have hcore : ∀ (valId : Nat) (st2 : FnLiftState),
        FnPureRun pl lay callees rb0 st1 st2 rb (fun env2 =>
          valId < st2.nextId ∧
          ∀ oldBs : List (BitVec 8),
            encodeAtomicRmwBytes op w oldBs (envGet env2 (toDeBruijn st2.nextId valId)) =
              encodeMemSizedPure w (evalAtomicOp op w (decodeMemSizedPure w false oldBs 0) (rb.readReg64 rs))) →
        (st2.pushOp (.atomicRmw op w out64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).2.writeGpr
          rt (.ssa (st2.pushOp (.atomicRmw op w out64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).1
            (if out64 then .i64 else .i32)) = some st' →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
      intro valId st2 prV hwg
      have prAV := prA.bind prV
      let rmwOp : Op := .atomicRmw op w out64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)
      let st3 := (st2.pushOp rmwOp).2
      obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hwg
      have hdeq : delta = [rmwOp] ++ prAV.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hwr]; dsimp only [FnLiftState.pushOp]; rw [prAV.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨haddr_lt, haddr_val⟩, hpres12⟩, ⟨_, hrmw_eq⟩⟩, hwp2⟩ :=
        fnPureRun_exec prAV prAV.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
      refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
      dsimp only [wpOpStep, rmwOp] at hwp2
      have haddr_e2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (rb.readReg64 rn) :=
        (hpres12 addrId haddr_lt).trans haddr_val
      rw [haddr_e2] at hwp2
      dsimp only [Val.as64] at hwp2
      rcases hwp2 with ⟨hal_ea, oldBs, R, hlen, hent, hwp3⟩
      rw [hrmw_eq oldBs] at hwp3
      let newBs := encodeMemSizedPure w (evalAtomicOp op w (decodeMemSizedPure w false oldBs 0) (rb.readReg64 rs))
      let env3 := decodeLoadVal w false out64 oldBs :: env2
      have hrel3 : FnStateRel pl lay rb0 st3 env3 rb atomBase := fnStateRel_pushOp hrel2 rmwOp _
      have hdec_eq := decodeLoadVal_atomic_eq w oldBs
      have hval_at : envGet env3 (toDeBruijn st3.nextId st2.nextId) = decodeLoadVal w false out64 oldBs :=
        envGet_cons_zero _ _ _
      have hwg_rw : st3.writeGpr rt (.ssa (st2.pushOp rmwOp).1 (tyOfWidth (atomicRegWidth w))) = some st' := by
        rw [regWidth_atomic_ty]; exact hwg
      have hrel' := fnStateRel_writeGprW (val64 := decodeMemSizedPure w false oldBs 0) hrel3 hwg_rw
        (by dsimp only [st3, FnLiftState.pushOp]; omega)
        (by cases w <;> (dsimp only [atomicRegWidth, FnLiftState.pushOp]; rw [hval_at]; exact hdec_eq))
      have hpres03 : ∀ id, id < st.nextId →
          envGet env3 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
        intro id hid
        rw [hn]
        have hid2 : id < st2.nextId := Nat.lt_of_lt_of_le hid prAV.nextId_le
        exact (envGet_cons_succ _ env2 st2.nextId id hid2).trans (hpres02 id hid)
      have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase := by
        rw [hsl, show st3.slots = st2.slots from rfl, prAV.slots_eq]
        exact framePrivateOwn_mono_env hpres03 hrel.slots_wf
      have hal : checkAtomicAligned (.atomicRmw op w acq rel rs rn rt) rb = true := by
        dsimp only [checkAtomicAligned]
        rw [fnStateRel_checkRegSPAligned hrel rn, hal_ea]; rfl
      have had : evalMemRmwAddr? (.atomicRmw op w acq rel rs rn rt) rb = some (rb.readReg64 rn, w.bytes) := rfl
      have hfin : evalMemRmwFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.atomicRmw op w acq rel rs rn rt) rb oldBs =
          some (newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            rb.writeReg (atomicRegWidth w) rt (decodeMemSizedPure w false oldBs 0)) := by
        cases w <;> (dsimp only [evalMemRmwFinish?, newBs, atomicRegWidth]; rw [atomOff_add4])
      have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
          ctx ∗ regsOwn rb ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase ∗ R) := by
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono hpriv_mono hent)))) ?_
        exact Entails.of_eq (by sep_perm)
      refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
      refine step_fnAtom_rmw_exact hctx hatom_align hchk hal had hlen hfin ?_
      refine Reaches.conseq (Entails.of_eq (show
        ctx ∗ regsOwn (rb.writeReg (atomicRegWidth w) rt (decodeMemSizedPure w false oldBs 0)) ∗ ptsTo (rb.readReg64 rn) .full newBs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase ∗ R) =
        ctx ∗ regsOwn (rb.writeReg (atomicRegWidth w) rt (decodeMemSizedPure w false oldBs 0)) ∗
          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase ∗ (ptsTo (rb.readReg64 rn) .full newBs ∗ R)
        by sep_perm)) (fun _ => Entails.rfl) ?_
      exact hcont env3 (ptsTo (rb.readReg64 rn) .full newBs ∗ R) _ hrel' hwp3
    cases w with
    | X64 =>
      dsimp only at hlift
      cases hr2 : st1.readReg64 lay rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        exact hcore valId st2
          ((fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2).map
            fun env2 ⟨hlt, hv⟩ => ⟨hlt, fun oldBs => by
              rw [hv]; dsimp only [encodeAtomicRmwBytes, Val.as64]
              rw [decodeUnsigned64_eq, encodeStoreVal_i64_eq]⟩) hlift
    | B8 | H16 | W32 =>
      dsimp only at hlift
      cases hr2 : st1.readReg32 rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        exact hcore valId st2
          ((fnReadReg32_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) hr2).map
            fun env2 ⟨hlt, hv⟩ => ⟨hlt, fun oldBs => by
              rw [hv]; dsimp only [encodeAtomicRmwBytes, Val.as64, MachineRegs.readReg32]
              rw [decodeUnsigned64_eq, evalAtomicOp_sub32_eq op _ (by intro hc; cases hc), encodeStoreVal_i64_eq]⟩) hlift

theorem liftFnCas_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : MemWidth} {acq rel : Bool} {rs rn rt : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .cas w acq rel rs rn rt, reloc := .none } = true)
    (hlift : liftFnCas lay st w rs rn rt = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnCas at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have prA := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
    let out64 : Bool := w == .X64
    have hcore : ∀ (cmpId newId : Nat) (st3 : FnLiftState),
        FnPureRun pl lay callees rb0 st1 st3 rb (fun env3 =>
          cmpId < st3.nextId ∧ newId < st3.nextId ∧
          ∀ oldBs : List (BitVec 8),
            encodeCasBytes w oldBs
              (envGet env3 (toDeBruijn st3.nextId cmpId))
              (envGet env3 (toDeBruijn st3.nextId newId)) =
              (if decodeMemSizedPure w false oldBs 0 == casExpectedPure w (rb.readReg64 rs)
               then encodeMemSizedPure w (rb.readReg64 rt) else oldBs)) →
        (st3.pushOp (.cas w out64 (toDeBruijn st3.nextId addrId)
          (toDeBruijn st3.nextId cmpId) (toDeBruijn st3.nextId newId))).2.writeGpr
          rs (.ssa (st3.pushOp (.cas w out64 (toDeBruijn st3.nextId addrId)
            (toDeBruijn st3.nextId cmpId) (toDeBruijn st3.nextId newId))).1
            (if out64 then .i64 else .i32)) = some st' →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
      intro cmpId newId st3 prCN hwg
      have prAll := prA.bind prCN
      let casOp : Op := .cas w out64 (toDeBruijn st3.nextId addrId)
        (toDeBruijn st3.nextId cmpId) (toDeBruijn st3.nextId newId)
      let st4 := (st3.pushOp casOp).2
      obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hwg
      have hdeq : delta = [casOp] ++ prAll.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hwr]; dsimp only [FnLiftState.pushOp]; rw [prAll.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env3, hrel3, hpres03, ⟨⟨env1, ⟨haddr_lt, haddr_val⟩, hpres13⟩, ⟨_, _, hcas_eq⟩⟩, hwp3⟩ :=
        fnPureRun_exec prAll prAll.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp3
      refine wpOps_step_reaches4 hwp3 fun P hwp3 => ?_
      dsimp only [wpOpStep, casOp] at hwp3
      have haddr_e3 : envGet env3 (toDeBruijn st3.nextId addrId) = .i64 (rb.readReg64 rn) :=
        (hpres13 addrId haddr_lt).trans haddr_val
      rw [haddr_e3] at hwp3
      dsimp only [Val.as64] at hwp3
      rcases hwp3 with ⟨hal_ea, oldBs, R, hlen, hent, hwp4⟩
      rw [hcas_eq oldBs] at hwp4
      let newBs := if decodeMemSizedPure w false oldBs 0 == casExpectedPure w (rb.readReg64 rs)
        then encodeMemSizedPure w (rb.readReg64 rt) else oldBs
      let env4 := decodeLoadVal w false out64 oldBs :: env3
      have hrel4 : FnStateRel pl lay rb0 st4 env4 rb atomBase := fnStateRel_pushOp hrel3 casOp _
      have hdec_eq := decodeLoadVal_atomic_eq w oldBs
      have hval_at : envGet env4 (toDeBruijn st4.nextId st3.nextId) = decodeLoadVal w false out64 oldBs :=
        envGet_cons_zero _ _ _
      have hwg_rw : st4.writeGpr rs (.ssa (st3.pushOp casOp).1 (tyOfWidth (atomicRegWidth w))) = some st' := by
        rw [regWidth_atomic_ty]; exact hwg
      have hrel' := fnStateRel_writeGprW (val64 := decodeMemSizedPure w false oldBs 0) hrel4 hwg_rw
        (by dsimp only [st4, FnLiftState.pushOp]; omega)
        (by cases w <;> (dsimp only [atomicRegWidth, FnLiftState.pushOp]; rw [hval_at]; exact hdec_eq))
      have hpres04 : ∀ id, id < st.nextId →
          envGet env4 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
        intro id hid
        rw [hn]
        have hid3 : id < st3.nextId := Nat.lt_of_lt_of_le hid prAll.nextId_le
        exact (envGet_cons_succ _ env3 st3.nextId id hid3).trans (hpres03 id hid)
      have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env4 st'.nextId st'.slots atomBase := by
        rw [hsl, show st4.slots = st3.slots from rfl, prAll.slots_eq]
        exact framePrivateOwn_mono_env hpres04 hrel.slots_wf
      have hal : checkAtomicAligned (.cas w acq rel rs rn rt) rb = true := by
        dsimp only [checkAtomicAligned]
        rw [fnStateRel_checkRegSPAligned hrel rn, hal_ea]; rfl
      have had : evalMemRmwAddr? (.cas w acq rel rs rn rt) rb = some (rb.readReg64 rn, w.bytes) := rfl
      have hfin : evalMemRmwFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.cas w acq rel rs rn rt) rb oldBs =
          some (newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            rb.writeReg (atomicRegWidth w) rs (decodeMemSizedPure w false oldBs 0)) := by
        cases w <;> (dsimp only [evalMemRmwFinish?, newBs, atomicRegWidth]; rw [atomOff_add4])
      have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
          ctx ∗ regsOwn rb ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env4 st'.nextId st'.slots atomBase ∗ R) := by
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono hpriv_mono hent)))) ?_
        exact Entails.of_eq (by sep_perm)
      refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
      refine step_fnAtom_rmw_exact hctx hatom_align hchk hal had hlen hfin ?_
      refine Reaches.conseq (Entails.of_eq (show
        ctx ∗ regsOwn (rb.writeReg (atomicRegWidth w) rs (decodeMemSizedPure w false oldBs 0)) ∗ ptsTo (rb.readReg64 rn) .full newBs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env4 st'.nextId st'.slots atomBase ∗ R) =
        ctx ∗ regsOwn (rb.writeReg (atomicRegWidth w) rs (decodeMemSizedPure w false oldBs 0)) ∗
          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env4 st'.nextId st'.slots atomBase ∗ (ptsTo (rb.readReg64 rn) .full newBs ∗ R)
        by sep_perm)) (fun _ => Entails.rfl) ?_
      exact hcont env4 (ptsTo (rb.readReg64 rn) .full newBs ∗ R) _ hrel' hwp4
    cases w with
    | X64 =>
      dsimp only at hlift
      cases hr2 : st1.readReg64 lay rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨cmpId, st2⟩; simp only [hr2] at hlift
        cases hr3 : st2.readReg64 lay rt with
        | none => simp [hr3] at hlift
        | some p3 =>
          rcases p3 with ⟨newId, st3⟩; simp only [hr3] at hlift
          have pr2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
          have pr3 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr3
          exact hcore cmpId newId st3
            ((pr2.bind pr3).map fun env3 ⟨⟨env2, ⟨hcmp_lt, hcmp_v⟩, hpres23⟩, ⟨hnew_lt, hnew_v⟩⟩ =>
              ⟨Nat.lt_of_lt_of_le hcmp_lt pr3.nextId_le, hnew_lt, fun oldBs => by
                rw [hpres23 cmpId hcmp_lt, hcmp_v, hnew_v]; rfl⟩) hlift
    | B8 | H16 | W32 =>
      dsimp only at hlift
      cases hr2 : st1.readReg32 rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨cmpId, st2⟩; simp only [hr2] at hlift
        cases hr3 : st2.readReg32 rt with
        | none => simp [hr3] at hlift
        | some p3 =>
          rcases p3 with ⟨newId, st3⟩; simp only [hr3] at hlift
          have pr2 := fnReadReg32_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) hr2
          have pr3 := fnReadReg32_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) hr3
          exact hcore cmpId newId st3
            ((pr2.bind pr3).map fun env3 ⟨⟨env2, ⟨hcmp_lt, hcmp_v⟩, hpres23⟩, ⟨hnew_lt, hnew_v⟩⟩ =>
              ⟨Nat.lt_of_lt_of_le hcmp_lt pr3.nextId_le, hnew_lt, fun oldBs => by
                rw [hpres23 cmpId hcmp_lt, hcmp_v, hnew_v]
                dsimp only [encodeCasBytes, MachineRegs.readReg32]
                rw [decodeUnsigned64_eq,
                  casExpectedVal_sub32_eq _ (by intro hc; cases hc),
                  encodeStoreVal_sub32_eq _ _ (by intro hc; cases hc)]⟩) hlift

theorem liftFnStxr_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : MemWidth} {rel : Bool} {ws rn rt : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stxr w rel ws rn rt, reloc := .none } = true)
    (hlift : liftFnStxr lay st w ws rn rt = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnStxr at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have prA := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
    have hcore : ∀ (valId : Nat) (st2 : FnLiftState),
        FnPureRun pl lay callees rb0 st1 st2 rb (fun env2 =>
          valId < st2.nextId ∧
          encodeStoreVal w (envGet env2 (toDeBruijn st2.nextId valId)) =
            evalStxrBytes w rt rb) →
        (st2.pushOp (.stxr w (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).2.writeGpr
          ws (.ssa (st2.pushOp (.stxr w (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).1 .i32) = some st' →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
      intro valId st2 prV hwg
      have prAV := prA.bind prV
      let stxrOp : Op := .stxr w (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)
      let st3 := (st2.pushOp stxrOp).2
      obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hwg
      have hdeq : delta = [stxrOp] ++ prAV.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hwr]; dsimp only [FnLiftState.pushOp]; rw [prAV.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨haddr_lt, haddr_val⟩, hpres12⟩, ⟨_, hbytes_eq⟩⟩, hwp2⟩ :=
        fnPureRun_exec prAV prAV.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
      refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
      dsimp only [wpOpStep, stxrOp] at hwp2
      have haddr_e2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (rb.readReg64 rn) :=
        (hpres12 addrId haddr_lt).trans haddr_val
      rw [haddr_e2, hbytes_eq] at hwp2
      dsimp only [Val.as64] at hwp2
      rcases hwp2 with ⟨hal_ea, fuel, oldBs, R, hlen, hent, hwp_ok, hwp_fail⟩
      let newBs := evalStxrBytes w rt rb
      let envOk := Val.i32 0#32 :: env2
      let envFail := Val.i32 1#32 :: env2
      have hrelOk : FnStateRel pl lay rb0 st' envOk (rb.writeReg .W32 ws 0#64) atomBase := by
        have hrel3 := fnStateRel_pushOp hrel2 stxrOp (Val.i32 0#32)
        have hwg_rw : st3.writeGpr ws (.ssa (st2.pushOp stxrOp).1 (tyOfWidth .W32)) = some st' := hwg
        exact fnStateRel_writeGprW (val64 := 0#64) hrel3 hwg_rw
          (by dsimp only [st3, FnLiftState.pushOp]; omega)
          (by dsimp only [st3, FnLiftState.pushOp, envOk]; exact envGet_cons_zero _ _ _)
      have hrelFail : FnStateRel pl lay rb0 st' envFail (rb.writeReg .W32 ws 1#64) atomBase := by
        have hrel3 := fnStateRel_pushOp hrel2 stxrOp (Val.i32 1#32)
        have hwg_rw : st3.writeGpr ws (.ssa (st2.pushOp stxrOp).1 (tyOfWidth .W32)) = some st' := hwg
        exact fnStateRel_writeGprW (val64 := 1#64) hrel3 hwg_rw
          (by dsimp only [st3, FnLiftState.pushOp]; omega)
          (by dsimp only [st3, FnLiftState.pushOp, envFail]; exact envGet_cons_zero _ _ _)
      have hpresOk : ∀ id, id < st.nextId →
          envGet envOk (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
        intro id hid; rw [hn]
        exact (envGet_cons_succ _ env2 st2.nextId id (Nat.lt_of_lt_of_le hid prAV.nextId_le)).trans (hpres02 id hid)
      have hpresFail : ∀ id, id < st.nextId →
          envGet envFail (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
        intro id hid; rw [hn]
        exact (envGet_cons_succ _ env2 st2.nextId id (Nat.lt_of_lt_of_le hid prAV.nextId_le)).trans (hpres02 id hid)
      have hprivOk : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 envOk st'.nextId st'.slots atomBase := by
        rw [hsl, show st3.slots = st2.slots from rfl, prAV.slots_eq]
        exact framePrivateOwn_mono_env hpresOk hrel.slots_wf
      have hprivFail : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 envFail st'.nextId st'.slots atomBase := by
        rw [hsl, show st3.slots = st2.slots from rfl, prAV.slots_eq]
        exact framePrivateOwn_mono_env hpresFail hrel.slots_wf
      have hal : checkAtomicAligned (.stxr w rel ws rn rt) rb = true := by
        dsimp only [checkAtomicAligned]
        rw [fnStateRel_checkRegSPAligned hrel rn, hal_ea]; rfl
      have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
          ctx ∗ regsOwn rb ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel fuel ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ R) := by
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono_right _ hent)))) ?_
        exact Entails.of_eq (by sep_perm)
      refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
      refine step_fnAtom_stxr_exact hctx hatom_align hchk hal rfl hlen rfl ?_ ?_
      · refine Reaches.conseq ?_ (fun _ => Entails.rfl)
          (hcont envOk (ptsTo (rb.readReg64 rn) .full newBs ∗ exclFuel fuel ∗ R) _ hrelOk hwp_ok)
        refine Entails.trans (Entails.of_eq (show
          ctx ∗ regsOwn (rb.writeReg .W32 ws 0#64) ∗ ptsTo (rb.readReg64 rn) .full newBs ∗ exclFuel fuel ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ R) =
          ctx ∗ regsOwn (rb.writeReg .W32 ws 0#64) ∗
            StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗
            (ptsTo (rb.readReg64 rn) .full newBs ∗ exclFuel fuel ∗ R) by sep_perm)) ?_
        exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ hprivOk)))
      · intro hf
        refine Reaches.conseq ?_ (fun _ => Entails.rfl)
          (hcont envFail (ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel (fuel - 1) ∗ R) _ hrelFail (hwp_fail hf))
        refine Entails.trans (Entails.of_eq (show
          ctx ∗ regsOwn (rb.writeReg .W32 ws 1#64) ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel (fuel - 1) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ R) =
          ctx ∗ regsOwn (rb.writeReg .W32 ws 1#64) ∗
            StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗
            (ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel (fuel - 1) ∗ R) by sep_perm)) ?_
        exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ hprivFail)))
    cases w with
    | X64 =>
      cases hr2 : st1.readReg64 lay rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        exact hcore valId st2
          ((fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2).map
            fun env2 ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; rfl⟩) hlift
    | B8 | H16 | W32 =>
      cases hr2 : st1.readReg32 rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        exact hcore valId st2
          ((fnReadReg32_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) hr2).map
            fun env2 ⟨hlt, hv⟩ => ⟨hlt, by
              rw [hv]; exact encodeStoreVal_sub32_eq _ (rb.readReg64 rt) (by intro hc; cases hc)⟩) hlift

end VDec.Lift
