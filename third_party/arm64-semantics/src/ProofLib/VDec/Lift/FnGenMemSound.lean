/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnSimdSound
import ProofLib.VDec.Lift.LeafAluSound

/-!
# Function-Level General Memory Load/Store Soundness (`VDec.Lift.FnGenMemSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftFnLdrGen_sound`, `liftFnStrGen_sound`, `liftFnLdpGen32_sound`, `liftFnLdpGenSW_sound`,
    `liftFnStpGen32_sound`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Byte Encoding/Decoding Bridges -/

private theorem encodeStoreVal_eq_encodeMemSizedPure_sub' (sz : MemWidth) (v : BitVec 64)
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

private theorem encodeStoreVal_length' (sz : MemWidth) (v : Val) :
    (encodeStoreVal sz v).length = sz.bytes := by
  cases sz <;> simp [encodeStoreVal, MemWidth.bytes, Arm64.leBytes16, Arm64.leBytes32, Arm64.leBytes64]

private theorem decodeLoadVal_eq_decodeMemSizedPure' (rw : RegWidth) (sz : MemWidth) (signed : Bool)
    (bs : List (BitVec 8)) :
    let out64 := rw == .W64
    let raw := decodeMemSizedPure sz signed bs 0
    match rw with
    | .W64 => decodeLoadVal sz signed out64 bs = .i64 raw
    | .W32 => decodeLoadVal sz signed out64 bs = .i32 (raw.truncate 32) := by
  have hbeq64 : (RegWidth.W64 == .W64) = true := rfl
  have hbeq32 : (RegWidth.W32 == .W64) = false := rfl
  cases rw <;> cases sz <;> cases signed
  all_goals
    dsimp only
    try rw [hbeq64]
    try rw [hbeq32]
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

/-! ## 2. General Memory (`liftFnLdrGen` / `liftFnStrGen`) Soundness -/

theorem liftFnLdrGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rw : RegWidth} {mw : MemWidth} {signed : Bool} {rt : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldr rw mw signed rt addr, reloc := .none } = true)
    (hlift : liftFnLdrGen lay st rw mw signed rt addr = some st')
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
  unfold liftFnLdrGen at hlift
  cases ha_m : liftFnAddrMode lay st addr with
  | none => simp [ha_m] at hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
    have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
    let out64 : Bool := rw == .W64
    let loadOp : Op := .load mw signed out64 (toDeBruijn st1.nextId addrId)
    let st2 := (st1.pushOp loadOp).2
    have hmeta : st'.revOps = loadOp :: st1.revOps ∧ st'.nextId = st2.nextId ∧ st'.slots = st1.slots := by
      cases wb? with
      | none =>
        dsimp only at hlift
        obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hlift
        exact ⟨h1, h2, h3⟩
      | some wbp =>
        rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hlift
        split at hlift
        · cases hlift
        · cases hw1 : st2.writeGpr wbReg (.ssa wbId .i64) with
          | none => rw [hw1] at hlift; cases hlift
          | some st3 =>
            rw [hw1] at hlift; dsimp only at hlift
            obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hlift
            obtain ⟨h1', h2', h3', _, _⟩ := fnWriteGpr_meta hw1
            exact ⟨h1.trans h1', h2.trans h2', h3.trans h3'⟩
    have hdeq : delta = [loadOp] ++ prA.delta :=
      List.append_cancel_right (hrev.symm.trans (by rw [hmeta.1, prA.revOps_eq]; rfl))
    subst hdeq
    rw [List.reverse_append, List.append_assoc] at hwp
    obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_val, hwb_ok⟩, hwp1⟩ :=
      fnPureRun_exec prA prA.revOps_eq hrel hwp
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
    refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
    dsimp only [wpOpStep, loadOp] at hwp1
    rw [haddr_val] at hwp1
    dsimp only [Val.as64] at hwp1
    rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
    let env2 := decodeLoadVal mw signed out64 bs :: env1
    have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase := fnStateRel_pushOp hrel1 loadOp _
    have hdec_eq := decodeLoadVal_eq_decodeMemSizedPure' rw mw signed bs
    have hval_at : envGet env2 (toDeBruijn st2.nextId st1.nextId) = decodeLoadVal mw signed out64 bs :=
      envGet_cons_zero _ _ _
    have hpres02 : ∀ id, id < st.nextId →
        envGet env2 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
      intro id hid
      rw [hmeta.2.1]
      have hid1 : id < st1.nextId := Nat.lt_of_lt_of_le hid prA.nextId_le
      exact (envGet_cons_succ _ env1 st1.nextId id hid1).trans (hpres01 id hid)
    have hrb_fin : ∃ rb',
        evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.ldr rw mw signed rt addr) rb bs =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') ∧
        FnStateRel pl lay rb0 st' env2 rb' atomBase := by
      cases hwb_e : (evalAddrModePure rb addr).2 with
      | none =>
        cases wb? with
        | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
        | none =>
          dsimp only at hlift
          have hrel_f := fnStateRel_writeGprW (val64 := decodeMemSizedPure mw signed bs 0) hrel2 hlift
            (by dsimp only [st2, FnLiftState.pushOp]; omega)
            (by cases rw <;> (dsimp only [FnLiftState.pushOp]; rw [hval_at]; exact hdec_eq))
          refine ⟨_, ?_, hrel_f⟩
          dsimp only [evalMemReadFinish?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
      | some wbp_m =>
        rcases wbp_m with ⟨rn_m, v_wb⟩
        cases wb? with
        | none => rw [hwb_e] at hwb_ok; cases hwb_ok
        | some wbp =>
          rcases wbp with ⟨rn, wbId⟩
          rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
          dsimp only at hlift
          by_cases hrt_rn : (rt == rn) = true
          · simp [hrt_rn] at hlift
          · simp only [Bool.eq_false_iff.mpr hrt_rn, Bool.false_eq_true, ↓reduceIte] at hlift
            cases hw1 : st2.writeGpr rn (.ssa wbId .i64) with
            | none => rw [hw1] at hlift; cases hlift
            | some st3 =>
              rw [hw1] at hlift; dsimp only at hlift
              have hwb_val2 : envGet env2 (toDeBruijn st2.nextId wbId) = .i64 v_wb := by
                dsimp only [st2, FnLiftState.pushOp]
                rw [envGet_cons_succ _ env1 st1.nextId wbId hwb_lt, hwb_val]
              have hrel_wb := fnWriteGpr_stateRel (v := v_wb) hrel2 hw1
                (Nat.lt_of_lt_of_le hwb_lt (by dsimp only [st2, FnLiftState.pushOp]; omega)) hwb_val2
              obtain ⟨_, hst3_n, _, _, _⟩ := fnWriteGpr_meta hw1
              have hrel_f := fnStateRel_writeGprW (val64 := decodeMemSizedPure mw signed bs 0) hrel_wb hlift
                (by rw [hst3_n]; dsimp only [st2, FnLiftState.pushOp]; omega)
                (by rw [hst3_n]; cases rw <;> (dsimp only [FnLiftState.pushOp]; rw [hval_at]; exact hdec_eq))
              refine ⟨_, ?_, hrel_f⟩
              dsimp only [evalMemReadFinish?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
    obtain ⟨rb', hfin, hrel'⟩ := hrb_fin
    have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
        framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase := by
      rw [hmeta.2.2, prA.slots_eq]
      exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
    have hsp_ok : checkMemSPAligned (.ldr rw mw signed rt addr) rb = true :=
      fnStateRel_checkAddrSPAligned hrel addr
    have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
        ctx ∗ regsOwn rb ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) := by
      refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
        (sepConj_mono hpriv_mono hent)))) ?_
      exact Entails.of_eq (by sep_perm)
    refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
    refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok
      (by simp [evalMemReadAddr?]) hlen hfin ?_
    refine Reaches.conseq (Entails.of_eq (show
      ctx ∗ regsOwn rb' ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) =
      ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R)
      by sep_perm)) (fun _ => Entails.rfl) ?_
    exact hcont env2 (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R) rb' hrel' hwp2

theorem liftFnStrGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {mw : MemWidth} {rt : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .str mw rt addr, reloc := .none } = true)
    (hlift : liftFnStrGen lay st mw rt addr = some st')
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
  unfold liftFnStrGen at hlift
  cases ha_m : liftFnAddrMode lay st addr with
  | none => simp [ha_m] at hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
    have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
    have hstr_core : ∀ (wb_opt : Option (Reg × Nat)) (valId : Nat) (st2 : FnLiftState),
        wb_opt = wb? →
        FnPureRun pl lay callees rb0 st1 st2 rb (fun env2 =>
          valId < st2.nextId ∧
          encodeStoreVal mw (envGet env2 (toDeBruijn st2.nextId valId)) =
            encodeMemSizedPure mw (rb.readReg64 rt)) →
        (match wb_opt with
          | none => some (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))
          | some (rn, wbId) =>
              if rt == rn then none
              else (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).writeGpr rn (.ssa wbId .i64)) =
          some st' →
        Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
      intro wb_opt valId st2 hwb_eq prV hfin_str
      subst hwb_eq
      have prAV := prA.bind prV
      let storeOp : Op := .store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)
      let st3 := st2.pushEffect storeOp
      have hmeta : st'.revOps = storeOp :: st2.revOps ∧ st'.nextId = st2.nextId ∧ st'.slots = st2.slots := by
        cases wb_opt with
        | none => simp only [Option.some.injEq] at hfin_str; subst hfin_str; exact ⟨rfl, rfl, rfl⟩
        | some wbp =>
          rcases wbp with ⟨rn, wbId⟩; dsimp only at hfin_str
          split at hfin_str
          · cases hfin_str
          · obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hfin_str
            exact ⟨h1, h2, h3⟩
      have hdeq : delta = [storeOp] ++ prAV.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hmeta.1, prAV.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨haddr_lt, haddr_val, hwb_ok⟩, hpres12⟩, ⟨hval_lt, hbytes_eq⟩⟩, hwp2⟩ :=
        fnPureRun_exec prAV prAV.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
      refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
      dsimp only [wpOpStep, storeOp] at hwp2
      have haddr_e2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (evalAddrModePure rb addr).1 := by
        rw [hpres12 addrId haddr_lt, haddr_val]
      rw [haddr_e2, hbytes_eq] at hwp2
      dsimp only [Val.as64] at hwp2
      rcases hwp2 with ⟨R, hpre, hwp3⟩
      have hrel3 : FnStateRel pl lay rb0 st3 env2 rb atomBase :=
        ⟨hrel2.depth, hrel2.vdepth, hrel2.slots_len, hrel2.len_eq, hrel2.sp_bound, hrel2.sp_align,
         hrel2.sp_eq, hrel2.sp_range, hrel2.sp_off_align, hrel2.d_saved,
         hrel2.gpr_ok, hrel2.vreg_ok, hrel2.slots_wf, hrel2.flags_ok⟩
      have hrb_fin : ∃ rb',
          evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.str mw rt addr) rb =
            some ((evalAddrModePure rb addr).1, encodeMemSizedPure mw (rb.readReg64 rt),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') ∧
          FnStateRel pl lay rb0 st' env2 rb' atomBase := by
        cases hwb_e : (evalAddrModePure rb addr).2 with
        | none =>
          cases wb_opt with
          | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
          | none =>
            simp only [Option.some.injEq] at hfin_str; subst hfin_str
            refine ⟨rb, ?_, hrel3⟩
            dsimp only [evalMemWrite?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
        | some wbp_m =>
          rcases wbp_m with ⟨rn_m, v_wb⟩
          cases wb_opt with
          | none => rw [hwb_e] at hwb_ok; cases hwb_ok
          | some wbp =>
            rcases wbp with ⟨rn, wbId⟩
            rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
            dsimp only at hfin_str
            by_cases hrt_rn : (rt == rn) = true
            · simp [hrt_rn] at hfin_str
            · simp only [Bool.eq_false_iff.mpr hrt_rn, Bool.false_eq_true, ↓reduceIte] at hfin_str
              have hwb_e2 : envGet env2 (toDeBruijn st3.nextId wbId) = .i64 v_wb := by
                dsimp only [st3, FnLiftState.pushEffect]
                rw [hpres12 wbId hwb_lt, hwb_val]
              have hrel_f := fnWriteGpr_stateRel (v := v_wb) hrel3 hfin_str
                (Nat.lt_of_lt_of_le hwb_lt prV.nextId_le) hwb_e2
              refine ⟨_, ?_, hrel_f⟩
              dsimp only [evalMemWrite?]; rw [hwb_e]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
      obtain ⟨rb', heval, hrel'⟩ := hrb_fin
      have hlen_new : (encodeMemSizedPure mw (rb.readReg64 rt)).length = mw.bytes := by
        rw [← hbytes_eq]; exact encodeStoreVal_length' mw _
      have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase := by
        rw [hmeta.2.1, hmeta.2.2, prAV.slots_eq]
        exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
      have hsp_ok : checkMemSPAligned (.str mw rt addr) rb = true :=
        fnStateRel_checkAddrSPAligned hrel addr
      rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
      · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
            ctx ∗ regsOwn rb ∗ ptsToUninit (evalAddrModePure rb addr).1 mw.bytes ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) := by
          refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
            (sepConj_mono hpriv_mono huninit)))) ?_
          exact Entails.of_eq (by sep_perm)
        refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
        refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval hlen_new ?_
        refine Reaches.conseq (Entails.of_eq (show
          ctx ∗ regsOwn rb' ∗ ptsTo (evalAddrModePure rb addr).1 .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) =
          ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗
            (ptsTo (evalAddrModePure rb addr).1 .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗ R)
          by sep_perm)) (fun _ => Entails.rfl) ?_
        exact hcont env2 _ rb' hrel' hwp3
      · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
            ctx ∗ regsOwn rb ∗ ptsTo (evalAddrModePure rb addr).1 .full oldBs ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) := by
          refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
            (sepConj_mono hpriv_mono hinit)))) ?_
          exact Entails.of_eq (by sep_perm)
        refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
        refine step_fnAtom_str_init hctx hatom_align hchk hsp_ok heval (by omega) ?_
        refine Reaches.conseq (Entails.of_eq (show
          ctx ∗ regsOwn rb' ∗ ptsTo (evalAddrModePure rb addr).1 .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) =
          ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗
            (ptsTo (evalAddrModePure rb addr).1 .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗ R)
          by sep_perm)) (fun _ => Entails.rfl) ?_
        exact hcont env2 _ rb' hrel' hwp3
    cases mw with
    | X64 =>
      dsimp only at hlift
      cases hval : st1.readReg64OrUndef lay rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((fnReadReg64OrUndef_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hval).map
          fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; rfl⟩) hlift
    | W32 =>
      dsimp only at hlift
      cases hval : st1.readReg32OrUndef rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((fnReadReg32OrUndef_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hval).map
          fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; exact encodeStoreVal_eq_encodeMemSizedPure_sub' .W32 _ (by decide)⟩) hlift
    | H16 =>
      dsimp only at hlift
      cases hval : st1.readReg32OrUndef rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((fnReadReg32OrUndef_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hval).map
          fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; exact encodeStoreVal_eq_encodeMemSizedPure_sub' .H16 _ (by decide)⟩) hlift
    | B8 =>
      dsimp only at hlift
      cases hval : st1.readReg32OrUndef rt with
      | none => simp [hval] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hval] at hlift
        exact hstr_core wb? valId st2 rfl ((fnReadReg32OrUndef_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hval).map
          fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; exact encodeStoreVal_eq_encodeMemSizedPure_sub' .B8 _ (by decide)⟩) hlift

/-- Soundness for 64-bit `STR` with `SP` pre-index or post-index writeback targeting an escaped
    stack alloca (for example, inline stack-probe stores overlapping an escaped local buffer). -/
theorem liftFnInst_alloca_str_spWb_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt : Reg} {imm : BitVec 64} {addr : AddrMode} {eaOff : Int}
    {st st1 st2 : FnLiftState} {addrId valId : Nat}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .str .X64 rt addr, reloc := .none } = true)
    (haddr_eval : evalAddrModePure rb addr = (rb0.sp + BitVec.ofInt 64 eaOff, some (.sp, rb.sp + imm)))
    (hlo : -(Int.ofNat lay.frameSize) ≤ st.spOff + imm.toInt)
    (hhi : st.spOff + imm.toInt ≤ 0)
    (hal : (st.spOff + imm.toInt) % 16 = 0)
    (hmat : materializeEntrySp lay st eaOff = some (addrId, st1))
    (hval : st1.readReg64 lay rt = some (valId, st2))
    (hrev : ({ (st2.pushEffect (.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))
              with spOff := st.spOff + imm.toInt } : FnLiftState).revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb',
      FnStateRel pl lay rb0
        { (st2.pushEffect (.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))
          with spOff := st.spOff + imm.toInt } env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st2.nextId st2.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  let storeOp : Op := .store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)
  let newOff : Int := st.spOff + imm.toInt
  let st' : FnLiftState := { st2.pushEffect storeOp with spOff := newOff }
  have prA := materializeEntrySp_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hmat
  have prV := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hval
  have prAV := prA.bind prV
  have hdeq : delta = [storeOp] ++ prAV.delta :=
    List.append_cancel_right (hrev.symm.trans (by dsimp only [FnLiftState.pushEffect]; rw [prAV.revOps_eq]; rfl))
  subst hdeq
  rw [List.reverse_append, List.append_assoc] at hwp
  obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨haddr_lt, haddr_val⟩, hpres12⟩, ⟨_, hval_eq⟩⟩, hwp2⟩ :=
    fnPureRun_exec prAV prAV.revOps_eq hrel hwp
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
  refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
  dsimp only [wpOpStep, storeOp] at hwp2
  have haddr_e2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (rb0.sp + BitVec.ofInt 64 eaOff) := by
    rw [hpres12 addrId haddr_lt, haddr_val]
  rw [haddr_e2, hval_eq] at hwp2
  dsimp only [Val.as64, encodeStoreVal, encodeMemSizedPure] at hwp2
  rcases hwp2 with ⟨R, hpre, hwp3⟩
  have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
    dsimp only [newOff]
    rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
  have hrel3 : FnStateRel pl lay rb0 (st2.pushEffect storeOp) env2 rb atomBase :=
    ⟨hrel2.depth, hrel2.vdepth, hrel2.slots_len, hrel2.len_eq, hrel2.sp_bound, hrel2.sp_align,
     hrel2.sp_eq, hrel2.sp_range, hrel2.sp_off_align, hrel2.d_saved,
     hrel2.gpr_ok, hrel2.vreg_ok, hrel2.slots_wf, hrel2.flags_ok⟩
  have hrel' : FnStateRel pl lay rb0 st' env2 (rb.writeReg64 .sp (rb.sp + imm)) atomBase :=
    fnStateRel_setSpOff hrel3 hsp_new ⟨hlo, hhi⟩ hal
  have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
      framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase := by
    rw [prAV.slots_eq]
    exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
  have hsp_ok : checkMemSPAligned (.str .X64 rt addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.str .X64 rt addr) rb =
      some (rb0.sp + BitVec.ofInt 64 eaOff, leBytes64 (rb.readReg64 rt),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 .sp (rb.sp + imm)) := by
    dsimp only [evalMemWrite?, encodeMemSizedPure]
    rw [haddr_eval]; dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
  rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
  · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
        ctx ∗ regsOwn rb ∗ ptsToUninit (rb0.sp + BitVec.ofInt 64 eaOff) 8 ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗ R) := by
      refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
        (sepConj_mono hpriv_mono huninit)))) ?_
      exact Entails.of_eq (by sep_perm)
    refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
    refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval (length_leBytes64 _) ?_
    refine Reaches.conseq (Entails.of_eq (show
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        ptsTo (rb0.sp + BitVec.ofInt 64 eaOff) .full (leBytes64 (rb.readReg64 rt)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗ R) =
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗
        (ptsTo (rb0.sp + BitVec.ofInt 64 eaOff) .full (leBytes64 (rb.readReg64 rt)) ∗ R)
      by sep_perm)) (fun _ => Entails.rfl) ?_
    exact hcont env2 _ _ hrel' hwp3
  · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
        ctx ∗ regsOwn rb ∗ ptsTo (rb0.sp + BitVec.ofInt 64 eaOff) .full oldBs ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗ R) := by
      refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
        (sepConj_mono hpriv_mono hinit)))) ?_
      exact Entails.of_eq (by sep_perm)
    refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
    refine step_fnAtom_str_init hctx hatom_align hchk hsp_ok heval
      (by rw [length_leBytes64]; dsimp [MemWidth.bytes] at hold_len; omega) ?_
    refine Reaches.conseq (Entails.of_eq (show
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        ptsTo (rb0.sp + BitVec.ofInt 64 eaOff) .full (leBytes64 (rb.readReg64 rt)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗ R) =
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots atomBase ∗
        (ptsTo (rb0.sp + BitVec.ofInt 64 eaOff) .full (leBytes64 (rb.readReg64 rt)) ∗ R)
      by sep_perm)) (fun _ => Entails.rfl) ?_
    exact hcont env2 _ _ hrel' hwp3

/-! ## 3. General 32-Bit Pair Load (`liftFnLdpGen32`) Soundness -/

private theorem word64OfBytesLE_trunc32 (bs : List (BitVec 8)) :
    (word64OfBytesLE bs 0).truncate 32 = word32OfBytesLE bs 0 := by
  unfold word64OfBytesLE
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  rw [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth]
  simp only [hi, decide_true, Bool.true_and]
  rw [BitVec.getLsbD_append]
  simp [hi]

private theorem word64OfBytesLE_shr32_trunc32 (bs : List (BitVec 8)) :
    ((word64OfBytesLE bs 0) >>> 32).truncate 32 = word32OfBytesLE bs 4 := by
  unfold word64OfBytesLE
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  rw [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight]
  simp only [hi, decide_true, Bool.true_and]
  rw [BitVec.getLsbD_append]
  have h1 : ¬(32 + i < 32) := by omega
  have h2 : 32 + i - 32 = i := by omega
  simp [h1, h2]

theorem liftFnLdpGen32_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt1 rt2 : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldp .W32 false rt1 rt2 addr, reloc := .none } = true)
    (hlift : liftFnLdpGen32 lay st rt1 rt2 addr = some st')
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
  unfold liftFnLdpGen32 at hlift
  by_cases heq : (rt1 == rt2) = true
  · simp [heq] at hlift
  · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
    cases ha_m : liftFnAddrMode lay st addr with
    | none => simp [ha_m] at hlift
    | some p =>
      rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
      have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
      let loadOp : Op := .load .X64 false true (toDeBruijn st1.nextId addrId)
      let p2 := st1.pushOp loadOp
      let p3 := p2.2.emit1 .trunc64to32 p2.1
      let p4 := p3.2.emit1 (.lsr64Imm 32) p2.1
      let p5 := p4.2.emit1 .trunc64to32 p4.1
      have hlift_w : (do
          let st6 ← match wb? with
            | none => some p5.2
            | some (wbReg, wbId) =>
                if rt1 == wbReg || rt2 == wbReg then none
                else p5.2.writeGpr wbReg (.ssa wbId .i64)
          let st7 ← st6.writeGpr rt1 (.ssa p3.1 .i32)
          st7.writeGpr rt2 (.ssa p5.1 .i32)) = some st' := hlift
      cases hwb_m : (match (generalizing := false) wb? with
        | none => some p5.2
        | some (wbReg, wbId) =>
            if rt1 == wbReg || rt2 == wbReg then none
            else p5.2.writeGpr wbReg (.ssa wbId .i64)) with
      | none =>
        exfalso
        cases wb? with
        | none => cases hwb_m
        | some wbp =>
          rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hwb_m hlift_w
          split at hwb_m
          · simp_all
          · simp_all [bind, Option.bind]
      | some st6 =>
        have hlift_b : (do let st7 ← st6.writeGpr rt1 (.ssa p3.1 .i32); st7.writeGpr rt2 (.ssa p5.1 .i32)) = some st' := by
          cases wb? with
          | none => simp only [Option.some.injEq] at hwb_m; subst hwb_m; exact hlift_w
          | some wbp =>
            rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hwb_m hlift_w
            split at hwb_m
            · cases hwb_m
            · simp_all [bind, Option.bind]
        have hmeta_wb : st6.revOps = p5.2.revOps ∧ st6.nextId = p5.2.nextId ∧ st6.slots = p5.2.slots := by
          cases wb? with
          | none => simp only [Option.some.injEq] at hwb_m; subst hwb_m; exact ⟨rfl, rfl, rfl⟩
          | some wbp =>
            rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hwb_m
            split at hwb_m
            · cases hwb_m
            · obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hwb_m
              exact ⟨h1, h2, h3⟩
        cases hw1 : st6.writeGpr rt1 (.ssa p3.1 .i32) with
        | none => simp [hw1] at hlift_b
        | some st7 =>
          have hlift' : st7.writeGpr rt2 (.ssa p5.1 .i32) = some st' := by simpa [hw1] using hlift_b
          obtain ⟨hwr1, hn1, hsl1, _, _⟩ := fnWriteGpr_meta hw1
          obtain ⟨hwr2, hn2, hsl2, _, _⟩ := fnWriteGpr_meta hlift'
          let postOps : List Op := [
            .pure .trunc64to32 [toDeBruijn p4.2.nextId p4.1],
            .pure (.lsr64Imm 32) [toDeBruijn p3.2.nextId p2.1],
            .pure .trunc64to32 [toDeBruijn p2.2.nextId p2.1],
            loadOp]
          have hdeq : delta = postOps ++ prA.delta :=
            List.append_cancel_right (hrev.symm.trans (by
              rw [hwr2, hwr1, hmeta_wb.1]
              simp only [p5, p4, p3, p2, postOps, FnLiftState.emit1, FnLiftState.pushOp, prA.revOps_eq]
              rfl))
          subst hdeq
          rw [List.reverse_append, List.append_assoc] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_val, hwb_ok⟩, hwp1⟩ :=
            fnPureRun_exec prA prA.revOps_eq hrel hwp
          dsimp only [postOps, List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
          refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
          dsimp only [wpOpStep, loadOp] at hwp1
          rw [haddr_val] at hwp1
          dsimp only [Val.as64] at hwp1
          rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
          let w64 := word64OfBytesLE bs 0
          let v1 := word32OfBytesLE bs 0
          let v2 := word32OfBytesLE bs 4
          have hv1_eq : w64.truncate 32 = v1 := word64OfBytesLE_trunc32 bs
          have hv2_eq : (w64 >>> 32).truncate 32 = v2 := word64OfBytesLE_shr32_trunc32 bs
          let env2 := Val.i64 w64 :: env1
          have hrel2 : FnStateRel pl lay rb0 p2.2 env2 rb atomBase := fnStateRel_pushOp hrel1 loadOp (.i64 w64)
          have pr3 := fnEmit1_run (pl := pl) lay callees rb0 p2.2 rb .trunc64to32 p2.1
          have pr4 := fnEmit1_run (pl := pl) lay callees rb0 p3.2 rb (.lsr64Imm 32) p2.1
          have pr5 := fnEmit1_run (pl := pl) lay callees rb0 p4.2 rb .trunc64to32 p4.1
          have hwp2' : wpOps callees (allocaBaseOf lay rb0.sp)
              ([.pure .trunc64to32 [toDeBruijn p2.2.nextId p2.1]] ++
               ([.pure (.lsr64Imm 32) [toDeBruijn p3.2.nextId p2.1]] ++
                ([.pure .trunc64to32 [toDeBruijn p4.2.nextId p4.1]] ++ opsTail)))
              env2 (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R) k := by
            simpa [env2, w64, decodeLoadVal] using hwp2
          have hrev3 : p3.2.revOps = [.pure .trunc64to32 [toDeBruijn p2.2.nextId p2.1]] ++ p2.2.revOps := rfl
          have hrev4 : p4.2.revOps = [.pure (.lsr64Imm 32) [toDeBruijn p3.2.nextId p2.1]] ++ p3.2.revOps := rfl
          have hrev5 : p5.2.revOps = [.pure .trunc64to32 [toDeBruijn p4.2.nextId p4.1]] ++ p4.2.revOps := rfl
          obtain ⟨env3, hrel3, hp23, ⟨hv1_lt3, hv1_val3⟩, hwp3⟩ := fnPureRun_exec pr3 hrev3 hrel2 hwp2'
          obtain ⟨env4, hrel4, hp34, ⟨hhi_lt4, hhi_val4⟩, hwp4⟩ := fnPureRun_exec pr4 hrev4 hrel3 hwp3
          obtain ⟨env5, hrel5, hp45, ⟨hv2_lt5, hv2_val5⟩, hwp5⟩ := fnPureRun_exec pr5 hrev5 hrel4 hwp4
          have hw64_lt2 : p2.1 < p2.2.nextId := Nat.lt_succ_self _
          have hw64_e2 : envGet env2 (toDeBruijn p2.2.nextId p2.1) = .i64 w64 := envGet_cons_zero _ _ _
          have hw64_lt3 : p2.1 < p3.2.nextId := Nat.lt_of_lt_of_le hw64_lt2 pr3.nextId_le
          have hv1_e3 : envGet env3 (toDeBruijn p3.2.nextId p3.1) = .i32 v1 := by
            have := hv1_val3 _ (fun _ => (hp23 p2.1 hw64_lt2).trans hw64_e2) hw64_lt2
            simpa [evalPureOp, Val.as64, hv1_eq] using this
          have hv1_lt4 : p3.1 < p4.2.nextId := Nat.lt_of_lt_of_le hv1_lt3 pr4.nextId_le
          have hv1_lt5 : p3.1 < p5.2.nextId := Nat.lt_of_lt_of_le hv1_lt4 pr5.nextId_le
          have hv1_e5 : envGet env5 (toDeBruijn p5.2.nextId p3.1) = .i32 v1 :=
            (hp45 p3.1 hv1_lt4).trans ((hp34 p3.1 hv1_lt3).trans hv1_e3)
          have hw64_e4 : envGet env4 (toDeBruijn p4.2.nextId p2.1) = .i64 w64 :=
            (hp34 p2.1 hw64_lt3).trans ((hp23 p2.1 hw64_lt2).trans hw64_e2)
          have hhi_e4 : envGet env4 (toDeBruijn p4.2.nextId p4.1) = .i64 (w64 >>> 32) := by
            have := hhi_val4 _ (fun _ => hw64_e4) hw64_lt3
            simpa [evalPureOp, Val.as64] using this
          have hv2_e5 : envGet env5 (toDeBruijn p5.2.nextId p5.1) = .i32 v2 := by
            have := hv2_val5 _ (fun _ => (hp45 p4.1 hhi_lt4).trans hhi_e4) hhi_lt4
            simpa [evalPureOp, Val.as64, hv2_eq] using this
          let rb1 := applyAddrWritebackPure rb (evalAddrModePure rb addr).2
          have hrel6 : FnStateRel pl lay rb0 st6 env5 rb1 atomBase := by
            dsimp only [rb1]
            cases hwb_e : (evalAddrModePure rb addr).2 with
            | none =>
              cases wb? with
              | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
              | none =>
                simp only [Option.some.injEq] at hwb_m; subst hwb_m
                exact hrel5
            | some wbp_m =>
              rcases wbp_m with ⟨rn_m, v_wb⟩
              cases wb? with
              | none => rw [hwb_e] at hwb_ok; cases hwb_ok
              | some wbp =>
                rcases wbp with ⟨rn, wbId⟩
                rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
                dsimp only at hwb_m
                split at hwb_m
                · cases hwb_m
                · have hwb_lt2 : wbId < p2.2.nextId := Nat.lt_succ_of_lt hwb_lt
                  have hwb_lt3 : wbId < p3.2.nextId := Nat.lt_of_lt_of_le hwb_lt2 pr3.nextId_le
                  have hwb_lt4 : wbId < p4.2.nextId := Nat.lt_of_lt_of_le hwb_lt3 pr4.nextId_le
                  have hwb_lt5 : wbId < p5.2.nextId := Nat.lt_of_lt_of_le hwb_lt4 pr5.nextId_le
                  have hwb_e5 : envGet env5 (toDeBruijn p5.2.nextId wbId) = .i64 v_wb :=
                    (hp45 wbId hwb_lt4).trans ((hp34 wbId hwb_lt3).trans ((hp23 wbId hwb_lt2).trans
                      ((envGet_cons_succ _ env1 st1.nextId wbId hwb_lt).trans hwb_val)))
                  exact fnWriteGpr_stateRel (v := v_wb) hrel5 hwb_m hwb_lt5 hwb_e5
          have hrel7 := fnWriteGpr32_stateRel (w := v1) hrel6 hw1
            (by rw [hmeta_wb.2.1]; exact hv1_lt5) (by rw [hmeta_wb.2.1]; exact hv1_e5)
          have hrel' := fnWriteGpr32_stateRel (w := v2) hrel7 hlift'
            (by rw [hn1, hmeta_wb.2.1]; exact hv2_lt5) (by rw [hn1, hmeta_wb.2.1]; exact hv2_e5)
          have hpres05 : ∀ id, id < st.nextId →
              envGet env5 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
            intro id hid
            rw [hn2, hn1, hmeta_wb.2.1]
            have hid1 : id < st1.nextId := Nat.lt_of_lt_of_le hid prA.nextId_le
            have hid2 : id < p2.2.nextId := Nat.lt_succ_of_lt hid1
            have hid3 : id < p3.2.nextId := Nat.lt_of_lt_of_le hid2 pr3.nextId_le
            have hid4 : id < p4.2.nextId := Nat.lt_of_lt_of_le hid3 pr4.nextId_le
            exact (hp45 id hid4).trans ((hp34 id hid3).trans ((hp23 id hid2).trans
              ((envGet_cons_succ _ env1 st1.nextId id hid1).trans (hpres01 id hid))))
          have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 env5 st'.nextId st'.slots atomBase := by
            rw [hsl2, hsl1, hmeta_wb.2.2, pr5.slots_eq, pr4.slots_eq, pr3.slots_eq]; dsimp only [p2, FnLiftState.pushOp]
            rw [prA.slots_eq]
            exact framePrivateOwn_mono_env hpres05 hrel.slots_wf
          have hsp_ok : checkMemSPAligned (.ldp .W32 false rt1 rt2 addr) rb = true :=
            fnStateRel_checkAddrSPAligned hrel addr
          have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.ldp .W32 false rt1 rt2 addr) rb = some ((evalAddrModePure rb addr).1, 8) := by
            dsimp only [evalMemReadAddr?, MemWidth.bytes]; rfl
          have hwr32 : ∀ (m : MachineRegs) (r : Reg) (x : BitVec 32),
              m.writeReg .W32 r (x.zeroExtend 64) = m.writeReg32 r x := fun m r x => by
            dsimp only [MachineRegs.writeReg, MachineRegs.writeReg32]
            simp only [BitVec.truncate_eq_setWidth, BitVec.zeroExtend,
              BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64), BitVec.setWidth_eq]
          have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.ldp .W32 false rt1 rt2 addr) rb bs =
              some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                (rb1.writeReg32 rt1 v1).writeReg32 rt2 v2) := by
            dsimp only [evalMemReadFinish?, decodeMemSizedPure, MemWidth.bytes, rb1]
            simp only [Bool.false_eq_true, ↓reduceIte]
            rw [hwr32, hwr32, atomOff_add4]
          have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env5 st'.nextId st'.slots atomBase ∗ R) := by
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono hent)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had hlen hfin ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn ((rb1.writeReg32 rt1 v1).writeReg32 rt2 v2) ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env5 st'.nextId st'.slots atomBase ∗ R) =
            ctx ∗ regsOwn ((rb1.writeReg32 rt1 v1).writeReg32 rt2 v2) ∗
              StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env5 st'.nextId st'.slots atomBase ∗
              (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env5 _ _ hrel' hwp5

/-! ## 4. General Signed 32-Bit Pair Load (`liftFnLdpGenSW`) Soundness -/

theorem liftFnLdpGenSW_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt1 rt2 : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldp .W64 true rt1 rt2 addr, reloc := .none } = true)
    (hlift : liftFnLdpGenSW lay st rt1 rt2 addr = some st')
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
  unfold liftFnLdpGenSW at hlift
  by_cases heq : (rt1 == rt2) = true
  · simp [heq] at hlift
  · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
    cases ha_m : liftFnAddrMode lay st addr with
    | none => simp [ha_m] at hlift
    | some p =>
      rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
      have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
      let loadOp : Op := .load .X64 false true (toDeBruijn st1.nextId addrId)
      let p2 := st1.pushOp loadOp
      let p3 := p2.2.emit1 .trunc64to32 p2.1
      let p4 := p3.2.emit1 .sext32to64 p3.1
      let p5 := p4.2.emit1 (.lsr64Imm 32) p2.1
      let p6 := p5.2.emit1 .trunc64to32 p5.1
      let p7 := p6.2.emit1 .sext32to64 p6.1
      have hlift_w : (do
          let st8 ← match wb? with
            | none => some p7.2
            | some (wbReg, wbId) =>
                if rt1 == wbReg || rt2 == wbReg then none
                else p7.2.writeGpr wbReg (.ssa wbId .i64)
          let st9 ← st8.writeGpr rt1 (.ssa p4.1 .i64)
          st9.writeGpr rt2 (.ssa p7.1 .i64)) = some st' := hlift
      cases hwb_m : (match (generalizing := false) wb? with
        | none => some p7.2
        | some (wbReg, wbId) =>
            if rt1 == wbReg || rt2 == wbReg then none
            else p7.2.writeGpr wbReg (.ssa wbId .i64)) with
      | none =>
        exfalso
        cases wb? with
        | none => cases hwb_m
        | some wbp =>
          rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hwb_m hlift_w
          split at hwb_m
          · simp_all
          · simp_all [bind, Option.bind]
      | some st8 =>
        have hlift_b : (do let st9 ← st8.writeGpr rt1 (.ssa p4.1 .i64); st9.writeGpr rt2 (.ssa p7.1 .i64)) = some st' := by
          cases wb? with
          | none => simp only [Option.some.injEq] at hwb_m; subst hwb_m; exact hlift_w
          | some wbp =>
            rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hwb_m hlift_w
            split at hwb_m
            · cases hwb_m
            · simp_all [bind, Option.bind]
        have hmeta_wb : st8.revOps = p7.2.revOps ∧ st8.nextId = p7.2.nextId ∧ st8.slots = p7.2.slots := by
          cases wb? with
          | none => simp only [Option.some.injEq] at hwb_m; subst hwb_m; exact ⟨rfl, rfl, rfl⟩
          | some wbp =>
            rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hwb_m
            split at hwb_m
            · cases hwb_m
            · obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hwb_m
              exact ⟨h1, h2, h3⟩
        cases hw1 : st8.writeGpr rt1 (.ssa p4.1 .i64) with
        | none => simp [hw1] at hlift_b
        | some st9 =>
          have hlift' : st9.writeGpr rt2 (.ssa p7.1 .i64) = some st' := by simpa [hw1] using hlift_b
          obtain ⟨hwr1, hn1, hsl1, _, _⟩ := fnWriteGpr_meta hw1
          obtain ⟨hwr2, hn2, hsl2, _, _⟩ := fnWriteGpr_meta hlift'
          let postOps : List Op := [
            .pure .sext32to64 [toDeBruijn p6.2.nextId p6.1],
            .pure .trunc64to32 [toDeBruijn p5.2.nextId p5.1],
            .pure (.lsr64Imm 32) [toDeBruijn p4.2.nextId p2.1],
            .pure .sext32to64 [toDeBruijn p3.2.nextId p3.1],
            .pure .trunc64to32 [toDeBruijn p2.2.nextId p2.1],
            loadOp]
          have hdeq : delta = postOps ++ prA.delta :=
            List.append_cancel_right (hrev.symm.trans (by
              rw [hwr2, hwr1, hmeta_wb.1]
              simp only [p7, p6, p5, p4, p3, p2, postOps, FnLiftState.emit1, FnLiftState.pushOp, prA.revOps_eq]
              rfl))
          subst hdeq
          rw [List.reverse_append, List.append_assoc] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_val, hwb_ok⟩, hwp1⟩ :=
            fnPureRun_exec prA prA.revOps_eq hrel hwp
          dsimp only [postOps, List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
          refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
          dsimp only [wpOpStep, loadOp] at hwp1
          rw [haddr_val] at hwp1
          dsimp only [Val.as64] at hwp1
          rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
          let w64 := word64OfBytesLE bs 0
          let lo32 := word32OfBytesLE bs 0
          let hi32 := word32OfBytesLE bs 4
          let v1 := lo32.signExtend 64
          let v2 := hi32.signExtend 64
          have hlo32_eq : w64.truncate 32 = lo32 := word64OfBytesLE_trunc32 bs
          have hhi32_eq : (w64 >>> 32).truncate 32 = hi32 := word64OfBytesLE_shr32_trunc32 bs
          let env2 := Val.i64 w64 :: env1
          have hrel2 : FnStateRel pl lay rb0 p2.2 env2 rb atomBase := fnStateRel_pushOp hrel1 loadOp (.i64 w64)
          have pr3 := fnEmit1_run (pl := pl) lay callees rb0 p2.2 rb .trunc64to32 p2.1
          have pr4 := fnEmit1_run (pl := pl) lay callees rb0 p3.2 rb .sext32to64 p3.1
          have pr5 := fnEmit1_run (pl := pl) lay callees rb0 p4.2 rb (.lsr64Imm 32) p2.1
          have pr6 := fnEmit1_run (pl := pl) lay callees rb0 p5.2 rb .trunc64to32 p5.1
          have pr7 := fnEmit1_run (pl := pl) lay callees rb0 p6.2 rb .sext32to64 p6.1
          have hwp2' : wpOps callees (allocaBaseOf lay rb0.sp)
              ([.pure .trunc64to32 [toDeBruijn p2.2.nextId p2.1]] ++
               ([.pure .sext32to64 [toDeBruijn p3.2.nextId p3.1]] ++
                ([.pure (.lsr64Imm 32) [toDeBruijn p4.2.nextId p2.1]] ++
                 ([.pure .trunc64to32 [toDeBruijn p5.2.nextId p5.1]] ++
                  ([.pure .sext32to64 [toDeBruijn p6.2.nextId p6.1]] ++ opsTail)))))
              env2 (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R) k := by
            simpa [env2, w64, decodeLoadVal] using hwp2
          have hrev3 : p3.2.revOps = [.pure .trunc64to32 [toDeBruijn p2.2.nextId p2.1]] ++ p2.2.revOps := rfl
          have hrev4 : p4.2.revOps = [.pure .sext32to64 [toDeBruijn p3.2.nextId p3.1]] ++ p3.2.revOps := rfl
          have hrev5 : p5.2.revOps = [.pure (.lsr64Imm 32) [toDeBruijn p4.2.nextId p2.1]] ++ p4.2.revOps := rfl
          have hrev6 : p6.2.revOps = [.pure .trunc64to32 [toDeBruijn p5.2.nextId p5.1]] ++ p5.2.revOps := rfl
          have hrev7 : p7.2.revOps = [.pure .sext32to64 [toDeBruijn p6.2.nextId p6.1]] ++ p6.2.revOps := rfl
          obtain ⟨env3, hrel3, hp23, ⟨hlo32_lt3, hlo32_val3⟩, hwp3⟩ := fnPureRun_exec pr3 hrev3 hrel2 hwp2'
          obtain ⟨env4, hrel4, hp34, ⟨hv1_lt4, hv1_val4⟩, hwp4⟩ := fnPureRun_exec pr4 hrev4 hrel3 hwp3
          obtain ⟨env5, hrel5, hp45, ⟨hhi64_lt5, hhi64_val5⟩, hwp5⟩ := fnPureRun_exec pr5 hrev5 hrel4 hwp4
          obtain ⟨env6, hrel6, hp56, ⟨hhi32_lt6, hhi32_val6⟩, hwp6⟩ := fnPureRun_exec pr6 hrev6 hrel5 hwp5
          obtain ⟨env7, hrel7, hp67, ⟨hv2_lt7, hv2_val7⟩, hwp7⟩ := fnPureRun_exec pr7 hrev7 hrel6 hwp6
          have hw64_lt2 : p2.1 < p2.2.nextId := Nat.lt_succ_self _
          have hw64_e2 : envGet env2 (toDeBruijn p2.2.nextId p2.1) = .i64 w64 := envGet_cons_zero _ _ _
          have hw64_lt3 : p2.1 < p3.2.nextId := Nat.lt_of_lt_of_le hw64_lt2 pr3.nextId_le
          have hw64_lt4 : p2.1 < p4.2.nextId := Nat.lt_of_lt_of_le hw64_lt3 pr4.nextId_le
          have hlo32_e3 : envGet env3 (toDeBruijn p3.2.nextId p3.1) = .i32 lo32 := by
            have := hlo32_val3 _ (fun _ => (hp23 p2.1 hw64_lt2).trans hw64_e2) hw64_lt2
            simpa [evalPureOp, Val.as64, hlo32_eq] using this
          have hv1_e4 : envGet env4 (toDeBruijn p4.2.nextId p4.1) = .i64 v1 := by
            have := hv1_val4 _ (fun _ => (hp34 p3.1 hlo32_lt3).trans hlo32_e3) hlo32_lt3
            simpa [evalPureOp, Val.as32, v1] using this
          have hv1_lt5 : p4.1 < p5.2.nextId := Nat.lt_of_lt_of_le hv1_lt4 pr5.nextId_le
          have hv1_lt6 : p4.1 < p6.2.nextId := Nat.lt_of_lt_of_le hv1_lt5 pr6.nextId_le
          have hv1_lt7 : p4.1 < p7.2.nextId := Nat.lt_of_lt_of_le hv1_lt6 pr7.nextId_le
          have hv1_e7 : envGet env7 (toDeBruijn p7.2.nextId p4.1) = .i64 v1 :=
            (hp67 p4.1 hv1_lt6).trans ((hp56 p4.1 hv1_lt5).trans ((hp45 p4.1 hv1_lt4).trans hv1_e4))
          have hw64_e5 : envGet env5 (toDeBruijn p5.2.nextId p2.1) = .i64 w64 :=
            (hp45 p2.1 hw64_lt4).trans ((hp34 p2.1 hw64_lt3).trans ((hp23 p2.1 hw64_lt2).trans hw64_e2))
          have hhi64_e5 : envGet env5 (toDeBruijn p5.2.nextId p5.1) = .i64 (w64 >>> 32) := by
            have := hhi64_val5 _ (fun _ => hw64_e5) hw64_lt4
            simpa [evalPureOp, Val.as64] using this
          have hhi32_e6 : envGet env6 (toDeBruijn p6.2.nextId p6.1) = .i32 hi32 := by
            have := hhi32_val6 _ (fun _ => (hp56 p5.1 hhi64_lt5).trans hhi64_e5) hhi64_lt5
            simpa [evalPureOp, Val.as64, hhi32_eq] using this
          have hv2_e7 : envGet env7 (toDeBruijn p7.2.nextId p7.1) = .i64 v2 := by
            have := hv2_val7 _ (fun _ => (hp67 p6.1 hhi32_lt6).trans hhi32_e6) hhi32_lt6
            simpa [evalPureOp, Val.as32, v2] using this
          let rb1 := applyAddrWritebackPure rb (evalAddrModePure rb addr).2
          have hrel8 : FnStateRel pl lay rb0 st8 env7 rb1 atomBase := by
            dsimp only [rb1]
            cases hwb_e : (evalAddrModePure rb addr).2 with
            | none =>
              cases wb? with
              | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
              | none =>
                simp only [Option.some.injEq] at hwb_m; subst hwb_m
                exact hrel7
            | some wbp_m =>
              rcases wbp_m with ⟨rn_m, v_wb⟩
              cases wb? with
              | none => rw [hwb_e] at hwb_ok; cases hwb_ok
              | some wbp =>
                rcases wbp with ⟨rn, wbId⟩
                rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
                dsimp only at hwb_m
                split at hwb_m
                · cases hwb_m
                · have hwb_lt2 : wbId < p2.2.nextId := Nat.lt_succ_of_lt hwb_lt
                  have hwb_lt3 : wbId < p3.2.nextId := Nat.lt_of_lt_of_le hwb_lt2 pr3.nextId_le
                  have hwb_lt4 : wbId < p4.2.nextId := Nat.lt_of_lt_of_le hwb_lt3 pr4.nextId_le
                  have hwb_lt5 : wbId < p5.2.nextId := Nat.lt_of_lt_of_le hwb_lt4 pr5.nextId_le
                  have hwb_lt6 : wbId < p6.2.nextId := Nat.lt_of_lt_of_le hwb_lt5 pr6.nextId_le
                  have hwb_lt7 : wbId < p7.2.nextId := Nat.lt_of_lt_of_le hwb_lt6 pr7.nextId_le
                  have hwb_e7 : envGet env7 (toDeBruijn p7.2.nextId wbId) = .i64 v_wb :=
                    (hp67 wbId hwb_lt6).trans ((hp56 wbId hwb_lt5).trans ((hp45 wbId hwb_lt4).trans
                      ((hp34 wbId hwb_lt3).trans ((hp23 wbId hwb_lt2).trans
                        ((envGet_cons_succ _ env1 st1.nextId wbId hwb_lt).trans hwb_val)))))
                  exact fnWriteGpr_stateRel (v := v_wb) hrel7 hwb_m hwb_lt7 hwb_e7
          have hrel9 := fnWriteGpr_stateRel (v := v1) hrel8 hw1
            (by rw [hmeta_wb.2.1]; exact hv1_lt7) (by rw [hmeta_wb.2.1]; exact hv1_e7)
          have hrel' := fnWriteGpr_stateRel (v := v2) hrel9 hlift'
            (by rw [hn1, hmeta_wb.2.1]; exact hv2_lt7) (by rw [hn1, hmeta_wb.2.1]; exact hv2_e7)
          have hpres07 : ∀ id, id < st.nextId →
              envGet env7 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
            intro id hid
            rw [hn2, hn1, hmeta_wb.2.1]
            have hid1 : id < st1.nextId := Nat.lt_of_lt_of_le hid prA.nextId_le
            have hid2 : id < p2.2.nextId := Nat.lt_succ_of_lt hid1
            have hid3 : id < p3.2.nextId := Nat.lt_of_lt_of_le hid2 pr3.nextId_le
            have hid4 : id < p4.2.nextId := Nat.lt_of_lt_of_le hid3 pr4.nextId_le
            have hid5 : id < p5.2.nextId := Nat.lt_of_lt_of_le hid4 pr5.nextId_le
            have hid6 : id < p6.2.nextId := Nat.lt_of_lt_of_le hid5 pr6.nextId_le
            exact (hp67 id hid6).trans ((hp56 id hid5).trans ((hp45 id hid4).trans
              ((hp34 id hid3).trans ((hp23 id hid2).trans
                ((envGet_cons_succ _ env1 st1.nextId id hid1).trans (hpres01 id hid))))))
          have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 env7 st'.nextId st'.slots atomBase := by
            rw [hsl2, hsl1, hmeta_wb.2.2, pr7.slots_eq, pr6.slots_eq, pr5.slots_eq, pr4.slots_eq, pr3.slots_eq]
            dsimp only [p2, FnLiftState.pushOp]
            rw [prA.slots_eq]
            exact framePrivateOwn_mono_env hpres07 hrel.slots_wf
          have hsp_ok : checkMemSPAligned (.ldp .W64 true rt1 rt2 addr) rb = true :=
            fnStateRel_checkAddrSPAligned hrel addr
          have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.ldp .W64 true rt1 rt2 addr) rb = some ((evalAddrModePure rb addr).1, 8) := by
            dsimp only [evalMemReadAddr?, MemWidth.bytes]; rfl
          have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.ldp .W64 true rt1 rt2 addr) rb bs =
              some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                (rb1.writeReg64 rt1 v1).writeReg64 rt2 v2) := by
            dsimp only [evalMemReadFinish?, decodeMemSizedPure, MemWidth.bytes, MachineRegs.writeReg, rb1, v1, v2, lo32, hi32]
            simp only [↓reduceIte]
            rw [atomOff_add4]
          have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env7 st'.nextId st'.slots atomBase ∗ R) := by
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono hent)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had hlen hfin ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn ((rb1.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env7 st'.nextId st'.slots atomBase ∗ R) =
            ctx ∗ regsOwn ((rb1.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗
              StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env7 st'.nextId st'.slots atomBase ∗
              (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env7 _ _ hrel' hwp7

/-! ## 5. General 32-Bit Pair Store (`liftFnStpGen32`) Soundness -/

private theorem leBytes64_pack32 (v1 v2 : BitVec 32) :
    leBytes64 (v1.zeroExtend 64 ||| (v2.zeroExtend 64 <<< 32)) = leBytes32 v1 ++ leBytes32 v2 := by
  simp only [leBytes64, leBytes32, List.cons_append, List.nil_append, List.cons.injEq, and_true]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show i < 32 by omega, show i < 64 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 8 + i < 32 by omega, show 8 + i < 64 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 16 + i < 32 by omega, show 16 + i < 64 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 24 + i < 32 by omega, show 24 + i < 64 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [hi, show ¬(32 + i < 32) by omega, show 32 + i - 32 = i by omega, show i < 32 by omega, show 32 + i < 64 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [hi, BitVec.getLsbD_of_ge v1 (40 + i) (by omega), show ¬(40 + i < 32) by omega,
      show 40 + i - 32 = 8 + i by omega, show 8 + i < 32 by omega, show 40 + i < 64 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [hi, BitVec.getLsbD_of_ge v1 (48 + i) (by omega), show ¬(48 + i < 32) by omega,
      show 48 + i - 32 = 16 + i by omega, show 16 + i < 32 by omega, show 48 + i < 64 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [hi, BitVec.getLsbD_of_ge v1 (56 + i) (by omega), show ¬(56 + i < 32) by omega,
      show 56 + i - 32 = 24 + i by omega, show 24 + i < 32 by omega, show 56 + i < 64 by omega]

theorem liftFnStpGen32_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt1 rt2 : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stp .W32 rt1 rt2 addr, reloc := .none } = true)
    (hlift : liftFnStpGen32 lay st rt1 rt2 addr = some st')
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
  unfold liftFnStpGen32 at hlift
  cases hr1 : st.readReg32OrUndef rt1 with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨v1Id, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    let p2 := st1.emit1 .zext32to64 v1Id
    cases hr2 : p2.2.readReg32OrUndef rt2 with
    | none => simp [p2, hr2] at hlift
    | some p3 =>
      rcases p3 with ⟨v2Id, st3⟩; simp only [p2, hr2] at hlift
      let p4 := st3.emit1 .zext32to64 v2Id
      let p5 := p4.2.emit1 (.shl64Imm 32) p4.1
      let p6 := p5.2.emit2 .or64 p2.1 p5.1
      cases ha_m : liftFnAddrMode lay p6.2 addr with
      | none => simp [p6, p5, p4, p2, ha_m] at hlift
      | some pa =>
        rcases pa with ⟨addrId, wb?, stA⟩; simp only [p6, p5, p4, p2, ha_m] at hlift
        have pr1 := fnReadReg32OrUndef_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr1
        have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .zext32to64 v1Id
        have pr3 := fnReadReg32OrUndef_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
        have pr4 := fnEmit1_run (pl := pl) lay callees rb0 st3 rb .zext32to64 v2Id
        have pr5 := fnEmit1_run (pl := pl) lay callees rb0 p4.2 rb (.shl64Imm 32) p4.1
        have pr6 := fnEmit2_run (pl := pl) lay callees rb0 p5.2 rb .or64 p2.1 p5.1
        have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
        have prAll := (((((pr1.bind pr2).bind pr3).bind pr4).bind pr5).bind pr6).bind prA
        let storeOp : Op := .store .X64 (toDeBruijn stA.nextId addrId) (toDeBruijn stA.nextId p6.1)
        let stB := stA.pushEffect storeOp
        have hlift_wb : (match (generalizing := false) wb? with
            | none => some stB
            | some (wbReg, wbId) => stB.writeGpr wbReg (.ssa wbId .i64)) = some st' := hlift
        have hmeta : st'.revOps = storeOp :: stA.revOps ∧ st'.nextId = stA.nextId ∧ st'.slots = stA.slots := by
          cases wb? with
          | none => simp only [Option.some.injEq] at hlift_wb; subst hlift_wb; exact ⟨rfl, rfl, rfl⟩
          | some wbp =>
            rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hlift_wb
            obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hlift_wb
            exact ⟨h1, h2, h3⟩
        have hdeq : delta = [storeOp] ++ prAll.delta :=
          List.append_cancel_right (hrev.symm.trans (by
            rw [hmeta.1, prAll.revOps_eq]; rfl))
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨envA, hrelA, hpres0A,
          ⟨⟨env6,
            ⟨⟨env5,
              ⟨⟨env4,
                ⟨⟨env3,
                  ⟨⟨env2, ⟨⟨env1, ⟨hv1_lt1, hv1_e1⟩, hp12⟩, ⟨hv1_64_lt2, hv1_64_val2⟩⟩, hp23⟩,
                    ⟨hv2_lt3, hv2_e3⟩⟩, hp34⟩,
                  ⟨hv2_64_lt4, hv2_64_val4⟩⟩, hp45⟩,
                ⟨hv2_hi_lt5, hv2_hi_val5⟩⟩, hp56⟩,
              ⟨hp6_lt6, hp6_val6⟩⟩, hp6A⟩,
            ⟨haddr_lt, haddr_val, hwb_ok⟩⟩,
          hwpA⟩ := fnPureRun_exec prAll prAll.revOps_eq hrel hwp
        have hv1_64_e2 : envGet env2 (toDeBruijn p2.2.nextId p2.1) = .i64 ((rb.readReg32 rt1).zeroExtend 64) := by
          have := hv1_64_val2 _ (fun _ => (hp12 v1Id hv1_lt1).trans hv1_e1) hv1_lt1
          simpa [evalPureOp, Val.as32] using this
        have hv2_64_e4 : envGet env4 (toDeBruijn p4.2.nextId p4.1) = .i64 ((rb.readReg32 rt2).zeroExtend 64) := by
          have := hv2_64_val4 _ (fun _ => (hp34 v2Id hv2_lt3).trans hv2_e3) hv2_lt3
          simpa [evalPureOp, Val.as32] using this
        have hv2_hi_e5 : envGet env5 (toDeBruijn p5.2.nextId p5.1) = .i64 (((rb.readReg32 rt2).zeroExtend 64) <<< 32) := by
          have := hv2_hi_val5 _ (fun _ => (hp45 p4.1 hv2_64_lt4).trans hv2_64_e4) hv2_64_lt4
          simpa [evalPureOp, Val.as64] using this
        have hv1_64_lt3 : p2.1 < st3.nextId := Nat.lt_of_lt_of_le hv1_64_lt2 pr3.nextId_le
        have hv1_64_lt4 : p2.1 < p4.2.nextId := Nat.lt_of_lt_of_le hv1_64_lt3 pr4.nextId_le
        have hv1_64_lt5 : p2.1 < p5.2.nextId := Nat.lt_of_lt_of_le hv1_64_lt4 pr5.nextId_le
        have hv1_64_e6 : envGet env6 (toDeBruijn p6.2.nextId p2.1) = .i64 ((rb.readReg32 rt1).zeroExtend 64) :=
          (hp56 p2.1 hv1_64_lt5).trans ((hp45 p2.1 hv1_64_lt4).trans ((hp34 p2.1 hv1_64_lt3).trans
            ((hp23 p2.1 hv1_64_lt2).trans hv1_64_e2)))
        have hv2_hi_e6 : envGet env6 (toDeBruijn p6.2.nextId p5.1) = .i64 (((rb.readReg32 rt2).zeroExtend 64) <<< 32) :=
          (hp56 p5.1 hv2_hi_lt5).trans hv2_hi_e5
        have hpacked_e6 : envGet env6 (toDeBruijn p6.2.nextId p6.1) =
            .i64 ((rb.readReg32 rt1).zeroExtend 64 ||| ((rb.readReg32 rt2).zeroExtend 64 <<< 32)) := by
          have := hp6_val6 _ _ (fun _ => hv1_64_e6) (fun _ => hv2_hi_e6) hv1_64_lt5 hv2_hi_lt5
          simpa [evalPureOp, Val.as64] using this
        have hpacked_eA : envGet envA (toDeBruijn stA.nextId p6.1) =
            .i64 ((rb.readReg32 rt1).zeroExtend 64 ||| ((rb.readReg32 rt2).zeroExtend 64 <<< 32)) :=
          (hp6A p6.1 hp6_lt6).trans hpacked_e6
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwpA
        refine wpOps_step_reaches4 hwpA fun P hwpA => ?_
        dsimp only [wpOpStep, storeOp] at hwpA
        rw [haddr_val, hpacked_eA] at hwpA
        dsimp only [Val.as64, encodeStoreVal] at hwpA
        rw [leBytes64_pack32] at hwpA
        rcases hwpA with ⟨R, hpre, hwpB⟩
        have hrelB : FnStateRel pl lay rb0 stB envA rb atomBase :=
          ⟨hrelA.depth, hrelA.vdepth, hrelA.slots_len, hrelA.len_eq, hrelA.sp_bound, hrelA.sp_align,
           hrelA.sp_eq, hrelA.sp_range, hrelA.sp_off_align, hrelA.d_saved,
           hrelA.gpr_ok, hrelA.vreg_ok, hrelA.slots_wf, hrelA.flags_ok⟩
        let rb' := applyAddrWritebackPure rb (evalAddrModePure rb addr).2
        have hrel_fin : FnStateRel pl lay rb0 st' envA rb' atomBase := by
          dsimp only [rb']
          cases hwb_e : (evalAddrModePure rb addr).2 with
          | none =>
            cases wb? with
            | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
            | none =>
              simp only [Option.some.injEq] at hlift_wb; subst hlift_wb
              exact hrelB
          | some wbp_m =>
            rcases wbp_m with ⟨rn_m, v_wb⟩
            cases wb? with
            | none => rw [hwb_e] at hwb_ok; cases hwb_ok
            | some wbp =>
              rcases wbp with ⟨rn, wbId⟩
              rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
              dsimp only at hlift_wb
              exact fnWriteGpr_stateRel (v := v_wb) hrelB hlift_wb hwb_lt hwb_val
        have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 envA st'.nextId st'.slots atomBase := by
          rw [hmeta.2.1, hmeta.2.2, prAll.slots_eq]
          exact framePrivateOwn_mono_env hpres0A hrel.slots_wf
        have hsp_ok : checkMemSPAligned (.stp .W32 rt1 rt2 addr) rb = true :=
          fnStateRel_checkAddrSPAligned hrel addr
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.stp .W32 rt1 rt2 addr) rb =
            some ((evalAddrModePure rb addr).1,
              leBytes32 (rb.readReg32 rt1) ++ leBytes32 (rb.readReg32 rt2),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') := by
          dsimp only [evalMemWrite?, encodeMemSizedPure, MachineRegs.readReg32, rb']
          rw [atomOff_add4]
        have hlen8 : (leBytes32 (rb.readReg32 rt1) ++ leBytes32 (rb.readReg32 rt2)).length = 8 := by
          simp [leBytes32]
        rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsToUninit (evalAddrModePure rb addr).1 8 ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 envA st'.nextId st'.slots atomBase ∗ R) := by
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono huninit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval hlen8 ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb' ∗ ptsTo (evalAddrModePure rb addr).1 .full
                (leBytes32 (rb.readReg32 rt1) ++ leBytes32 (rb.readReg32 rt2)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 envA st'.nextId st'.slots atomBase ∗ R) =
            ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 envA st'.nextId st'.slots atomBase ∗
              (ptsTo (evalAddrModePure rb addr).1 .full
                (leBytes32 (rb.readReg32 rt1) ++ leBytes32 (rb.readReg32 rt2)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont envA _ rb' hrel_fin hwpB
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsTo (evalAddrModePure rb addr).1 .full oldBs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 envA st'.nextId st'.slots atomBase ∗ R) := by
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono hinit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_fnAtom_str_init hctx hatom_align hchk hsp_ok heval
            (by rw [hlen8]; exact hold_len.symm) ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb' ∗ ptsTo (evalAddrModePure rb addr).1 .full
                (leBytes32 (rb.readReg32 rt1) ++ leBytes32 (rb.readReg32 rt2)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 envA st'.nextId st'.slots atomBase ∗ R) =
            ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 envA st'.nextId st'.slots atomBase ∗
              (ptsTo (evalAddrModePure rb addr).1 .full
                (leBytes32 (rb.readReg32 rt1) ++ leBytes32 (rb.readReg32 rt2)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont envA _ rb' hrel_fin hwpB

end VDec.Lift
