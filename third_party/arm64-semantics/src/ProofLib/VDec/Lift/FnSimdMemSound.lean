/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnAluArithSound
import ProofLib.VDec.Lift.LeafAluSound
import ProofLib.Sep.Tactics

/-!
# Function-Level General SIMD Memory (`strSimd`, `ldpSimd`, `stpSimd`) Soundness (`VDec.Lift.FnSimdMemSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftFnStrSimdGen_sound`: general `STR`/`STUR` SIMD store across `.Q128`, `.D64`, `.S32`, `.H16`, `.B8`
    with optional non-SP writeback.
  - `liftFnLdpSimdGen_sound`: general `LDP` SIMD pair load across `.Q128`, `.D64`, `.S32`
    with optional non-SP writeback.
  - `liftFnStpSimdGen_sound`: general `STP` SIMD pair store across `.Q128`, `.D64`, `.S32`
    with optional non-SP writeback.
  - `liftFnInst_simdLdSt1Multi_sound`, `liftFnInst_simdLdStMulti_sound`,
    `liftFnInst_simdLd1r_sound`, `liftFnInst_simdLd4r_sound`,
    `liftFnInst_simdLdSt1Single_sound`, `liftFnInst_st1SinglePost_sound`:
    AdvSIMD structure transfers (`LD1`/`ST1`/`LD2`–`LD4`/`ST2`–`ST4`/`LD1R`/`LD4R`/single-lane).
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Atom Memory Steppers & Writeback/VReg Helpers -/

private theorem with_atom_code_align {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (h : (ctx ⊢ codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (leBytes32 (word32OfBytesLE atom.bytes off))) →
          (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 →
          Arm64.decode (word32OfBytesLE atom.bytes off) = some inst →
          Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ R) post := by
  obtain ⟨hoff4, hbound, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  have hwa := Entails.trans hctx (codeAtomLoaded_word_noReloc hoff4 hbound hnone hatom_align)
  refine Reaches.dupl_pers ?_
  refine Reaches.conseq (sepConj_mono_left _ (Entails.trans hwa (sepConj_elim_left _ _)))
    (fun _ => Entails.rfl) ?_
  exact Reaches.pure_left fun halign =>
    h (Entails.trans hwa (sepConj_elim_right _ _)) halign hdec

private theorem step_fnStore_uninit_or_init {onExit : ProcessOutcome → Prop}
    {ctx F Q R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {newBs : List (BitVec 8)} {w : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hlen : newBs.length = w)
    (hpre : (Q ⊢ ptsToUninit addr w ∗ R) ∨
      (∃ oldBs : List (BitVec 8), oldBs.length = w ∧ (Q ⊢ ptsTo addr .full oldBs ∗ R)))
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ F ∗ (ptsTo addr .full newBs ∗ R)) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ Q) post := by
  rcases hpre with hUninit | ⟨oldBs, holdLen, hInit⟩
  · subst hlen
    refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ hUninit)))
      (fun _ => Entails.rfl) ?_
    have heq1 : (ctx ∗ regsOwn rb ∗ F ∗ (ptsToUninit addr newBs.length ∗ R)) =
        (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ (F ∗ R)) := by sep_perm
    rw [heq1]
    exact with_atom_code_align hctx hatom_align hchk fun hcode halign hdec =>
      Reaches.step_evalMemWrite_uninit_in_ctx hcode halign hdec hsp heval
        (Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl) hcont)
  · refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ hInit)))
      (fun _ => Entails.rfl) ?_
    have heq1 : (ctx ∗ regsOwn rb ∗ F ∗ (ptsTo addr .full oldBs ∗ R)) =
        (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ (F ∗ R)) := by sep_perm
    rw [heq1]
    exact with_atom_code_align hctx hatom_align hchk fun hcode halign hdec =>
      Reaches.step_evalMemWrite_ptsTo_in_ctx hcode halign hdec hsp heval (holdLen.trans hlen.symm)
        (Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl) hcont)

private theorem step_fnStorePair_bupd {onExit : ProcessOutcome → Prop}
    {ctx F Q R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {bs1 bs2 : List (BitVec 8)} {half : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, bs1 ++ bs2, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hlen1 : bs1.length = half) (hlen2 : bs2.length = half) (h64 : half + half ≤ 2 ^ 64)
    (hQ : Q ⊢ |==> (ptsToUninit addr (half + half) ∗ R))
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ F ∗ (ptsTo addr .full bs1 ∗ ptsTo (addr + BitVec.ofNat 64 half) .full bs2 ∗ R)) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ Q) post := by
  have heq0 : (ctx ∗ regsOwn rb ∗ F ∗ Q) = ((ctx ∗ regsOwn rb ∗ F) ∗ Q) := by sep_perm
  rw [heq0]
  refine Reaches.bupd_in_pre Entails.rfl hQ ?_
  have hlen : (bs1 ++ bs2).length = half + half := by simp [hlen1, hlen2]
  have heq1 : ((ctx ∗ regsOwn rb ∗ F) ∗ (ptsToUninit addr (half + half) ∗ R)) =
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr (bs1 ++ bs2).length ∗ (F ∗ R)) := by rw [hlen]; sep_perm
  rw [heq1]
  have hsplit : ptsTo addr .full (bs1 ++ bs2) =
      (ptsTo addr .full bs1 ∗ ptsTo (addr + BitVec.ofNat 64 half) .full bs2) := by
    rw [ptsTo_append (by omega), hlen1]
  exact with_atom_code_align hctx hatom_align hchk fun hcode halign hdec =>
    Reaches.step_evalMemWrite_uninit_in_ctx hcode halign hdec hsp heval
      (Reaches.conseq (Entails.of_eq (by rw [hsplit]; sep_perm)) (fun _ => Entails.rfl) hcont)

private theorem step_fnLdrPair_exact {onExit : ProcessOutcome → Prop}
    {ctx F Q R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {dq : Dfrac} {bs1 bs2 : List (BitVec 8)} {half : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, half + half))
    (hlen1 : bs1.length = half) (hlen2 : bs2.length = half) (h64 : half + half ≤ 2 ^ 64)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb (bs1 ++ bs2) =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hQ : Q ⊢ ptsTo addr dq bs1 ∗ ptsTo (addr + BitVec.ofNat 64 half) dq bs2 ∗ R)
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ F ∗ (ptsTo addr dq bs1 ∗ ptsTo (addr + BitVec.ofNat 64 half) dq bs2 ∗ R)) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ Q) post := by
  have hcomb : ptsTo addr dq bs1 ∗ ptsTo (addr + BitVec.ofNat 64 half) dq bs2 =
      ptsTo addr dq (bs1 ++ bs2) := by
    rw [ptsTo_append (by omega), hlen1]
  refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ hQ)))
    (fun _ => Entails.rfl) ?_
  have heq1 : (ctx ∗ regsOwn rb ∗ F ∗ (ptsTo addr dq bs1 ∗ ptsTo (addr + BitVec.ofNat 64 half) dq bs2 ∗ R)) =
      (ctx ∗ regsOwn rb ∗ (ptsTo addr dq bs1 ∗ ptsTo (addr + BitVec.ofNat 64 half) dq bs2) ∗ (F ∗ R)) := by
    sep_perm
  rw [heq1, hcomb]
  exact with_atom_code_align hctx hatom_align hchk fun hcode halign hdec =>
    Reaches.step_evalMemRead_in_ctx hcode halign hdec hsp had (by simp [hlen1, hlen2]) hfin
      (Reaches.conseq (Entails.of_eq (by rw [← hcomb]; sep_perm)) (fun _ => Entails.rfl) hcont)

private theorem reaches_wpOp_step {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} {atom : CodeAtom} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 rb : MachineRegs} {atomBase : BitVec 64} {off : Nat} {op : Op} {opsTail : List Op}
    {env env' : List Val} {n n' : Nat} {slots : List (Option SymVal)}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hfp : framePrivateOwn pl lay rb0 env n slots atomBase ⊢ framePrivateOwn pl lay rb0 env' n' slots atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (op :: opsTail) env' P k)
    (hstep : ∀ Q, wpOpStep callees (allocaBaseOf lay rb0.sp) op env' Q
      (fun e' Q' => wpOps callees (allocaBaseOf lay rb0.sp) opsTail e' Q' k) →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env' n' slots atomBase) ∗ Q) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env n slots atomBase ∗ P) post := by
  refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
    (sepConj_mono_left P hfp)))) (fun _ => Entails.rfl) ?_
  have heq : ∀ Q,
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env' n' slots atomBase ∗ Q) =
      ((ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env' n' slots atomBase)) ∗ Q) := fun Q => by sep_perm
  rw [heq P]
  refine wpOps_ind_reaches_right hwp (fun _ hc => nomatch hc) fun _ _ Q hc hs => ?_
  injection hc with hop hrest; subst hop; subst hrest
  exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl) (hstep Q hs)

private theorem fnStateRel_pushEffect {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) (op : Op) :
    FnStateRel pl lay rb0 (st.pushEffect op) env rb atomBase :=
  ⟨hrel.depth, hrel.vdepth, hrel.slots_len, hrel.len_eq, hrel.sp_bound, hrel.sp_align,
   hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved, hrel.gpr_ok, hrel.vreg_ok,
   hrel.slots_wf, hrel.flags_ok⟩

private def WbRel (wb? : Option (Reg × Nat)) (wb : Option (Reg × BitVec 64))
    (n : Nat) (env : List Val) : Prop :=
  match wb?, wb with
  | none, none => True
  | some (r, wbId), some (r', wbVal) =>
      r = r' ∧ r ≠ Reg.sp ∧ wbId < n ∧ envGet env (toDeBruijn n wbId) = Val.i64 wbVal
  | _, _ => False

private noncomputable def liftFnAddrMode_run' {pl : LinkPlacement} {lay : FrameLayout}
    {callees : CalleeEnv} {rb0 : MachineRegs} {st st' : FnLiftState} {rb : MachineRegs}
    {addr : AddrMode} {addrId : Nat} {wb? : Option (Reg × Nat)}
    (hvalid : lay.checkValid = true) (h : liftFnAddrMode lay st addr = some (addrId, wb?, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      addrId < st'.nextId ∧
      envGet env' (toDeBruijn st'.nextId addrId) = .i64 (evalAddrModePure rb addr).1 ∧
      WbRel wb? (evalAddrModePure rb addr).2 st'.nextId env') :=
  (liftFnAddrMode_run hvalid h).map fun _ ⟨h1, h2, h3⟩ =>
    ⟨h1, h2, by
      cases wb? with
      | none =>
        cases hwb : (evalAddrModePure rb addr).2 with
        | none => rw [hwb] at h3; exact h3
        | some _ => rw [hwb] at h3; exact h3
      | some _ =>
        cases hwb : (evalAddrModePure rb addr).2 with
        | none => rw [hwb] at h3; exact h3
        | some _ => rw [hwb] at h3; exact h3⟩

private theorem wbRel_mono {wb? : Option (Reg × Nat)} {wb : Option (Reg × BitVec 64)}
    {n1 n2 : Nat} {env1 env2 : List Val}
    (hle : n1 ≤ n2)
    (hpres : ∀ id, id < n1 → envGet env2 (toDeBruijn n2 id) = envGet env1 (toDeBruijn n1 id))
    (h : WbRel wb? wb n1 env1) : WbRel wb? wb n2 env2 := by
  cases wb? with
  | none => cases wb <;> exact h
  | some q =>
    rcases q with ⟨r, wbId⟩
    cases wb with
    | none => exact h
    | some q' =>
      rcases q' with ⟨r', wbVal⟩
      obtain ⟨h1, h2, h3, h4⟩ := h
      exact ⟨h1, h2, Nat.lt_of_lt_of_le h3 hle, by rw [hpres wbId h3, h4]⟩

private theorem fnWbLift_meta {st st' : FnLiftState} {wb? : Option (Reg × Nat)}
    (h : (match wb? with
      | none => some st
      | some (wbReg, wbId) => st.writeGpr wbReg (.ssa wbId .i64)) = some st') :
    st'.revOps = st.revOps ∧ st'.nextId = st.nextId ∧ st'.slots = st.slots := by
  cases wb? with
  | none => simp only [Option.some.injEq] at h; subst h; exact ⟨rfl, rfl, rfl⟩
  | some q => rcases q with ⟨_, _⟩; obtain ⟨a, b, c, _, _⟩ := fnWriteGpr_meta h; exact ⟨a, b, c⟩

private theorem fnApplyWb_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st st' : FnLiftState} {env : List Val} {rb : MachineRegs}
    {wb? : Option (Reg × Nat)} {wb : Option (Reg × BitVec 64)}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwb_lift : (match wb? with
      | none => some st
      | some (wbReg, wbId) => st.writeGpr wbReg (.ssa wbId .i64)) = some st')
    (hwb_ok : WbRel wb? wb st.nextId env) :
    FnStateRel pl lay rb0 st' env (applyAddrWritebackPure rb wb) atomBase := by
  cases wb? with
  | none =>
    cases wb with
    | none => simp only [Option.some.injEq] at hwb_lift; subst hwb_lift; exact hrel
    | some _ => cases hwb_ok
  | some p =>
    rcases p with ⟨wbReg, wbId⟩
    cases wb with
    | none => cases hwb_ok
    | some p' =>
      rcases p' with ⟨r', wbVal⟩
      obtain ⟨rfl, _, hwb_lt, hwb_get⟩ := hwb_ok
      exact fnWriteGpr_stateRel hrel hwb_lift hwb_lt hwb_get

private theorem fnFinishLdpVreg_meta {s st' : FnLiftState} {wb? : Option (Reg × Nat)}
    {vt1 vt2 : VReg} {v1Id v2Id : Nat}
    (h : (do
      let st3 ← match wb? with
        | none => some s
        | some (wbReg, wbId) => s.writeGpr wbReg (.ssa wbId .i64)
      let st4 ← st3.writeVreg vt1 v1Id
      st4.writeVreg vt2 v2Id) = some st') :
    st'.revOps = s.revOps ∧ st'.nextId = s.nextId ∧ st'.slots = s.slots := by
  simp only [bind, Option.bind] at h
  cases wb? with
  | none =>
    dsimp only at h
    cases hv1 : s.writeVreg vt1 v1Id with
    | none => rw [hv1] at h; cases h
    | some st4 =>
      rw [hv1] at h; dsimp only at h
      obtain ⟨a2, b2, c2, _, _, _⟩ := fnWriteVreg_meta hv1
      obtain ⟨a3, b3, c3, _, _, _⟩ := fnWriteVreg_meta h
      exact ⟨a3.trans a2, b3.trans b2, c3.trans c2⟩
  | some p =>
    rcases p with ⟨wbReg, wbId⟩; dsimp only at h
    cases hwb : s.writeGpr wbReg (.ssa wbId .i64) with
    | none => rw [hwb] at h; cases h
    | some st3 =>
      rw [hwb] at h; dsimp only at h
      cases hv1 : st3.writeVreg vt1 v1Id with
      | none => rw [hv1] at h; cases h
      | some st4 =>
        rw [hv1] at h; dsimp only at h
        obtain ⟨a1, b1, c1, _, _⟩ := fnWriteGpr_meta hwb
        obtain ⟨a2, b2, c2, _, _, _⟩ := fnWriteVreg_meta hv1
        obtain ⟨a3, b3, c3, _, _, _⟩ := fnWriteVreg_meta h
        exact ⟨a3.trans (a2.trans a1), b3.trans (b2.trans b1), c3.trans (c2.trans c1)⟩

private theorem fnFinishLdpVreg_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {s st' : FnLiftState} {env : List Val} {rb : MachineRegs}
    {wb? : Option (Reg × Nat)} {wb : Option (Reg × BitVec 64)}
    {vt1 vt2 : VReg} {v1Id v2Id : Nat} {d1 d2 : BitVec 128}
    (hrel : FnStateRel pl lay rb0 s env rb atomBase)
    (h : (do
      let st3 ← match wb? with
        | none => some s
        | some (wbReg, wbId) => s.writeGpr wbReg (.ssa wbId .i64)
      let st4 ← st3.writeVreg vt1 v1Id
      st4.writeVreg vt2 v2Id) = some st')
    (hwb_ok : WbRel wb? wb s.nextId env)
    (hv1_lt : v1Id < s.nextId) (hv1_get : envGet env (toDeBruijn s.nextId v1Id) = .v128 d1)
    (hv2_lt : v2Id < s.nextId) (hv2_get : envGet env (toDeBruijn s.nextId v2Id) = .v128 d2) :
    FnStateRel pl lay rb0 st' env (((applyAddrWritebackPure rb wb).writeVReg128 vt1 d1).writeVReg128 vt2 d2) atomBase := by
  simp only [bind, Option.bind] at h
  cases wb? with
  | none =>
    cases wb with
    | some _ => cases hwb_ok
    | none =>
      dsimp only [applyAddrWritebackPure] at h ⊢
      cases hv1 : s.writeVreg vt1 v1Id with
      | none => rw [hv1] at h; cases h
      | some st4 =>
        rw [hv1] at h; dsimp only at h
        obtain ⟨_, hv1_nid, _, _, _, _⟩ := fnWriteVreg_meta hv1
        have hrel4 := fnWriteVreg_stateRel hrel hv1 hv1_lt hv1_get
        exact fnWriteVreg_stateRel hrel4 h (by rw [hv1_nid]; exact hv2_lt) (by rw [hv1_nid]; exact hv2_get)
  | some p =>
    rcases p with ⟨wbReg, wbId⟩
    cases wb with
    | none => cases hwb_ok
    | some p' =>
      rcases p' with ⟨r', wbVal⟩
      obtain ⟨rfl, _, hwb_lt, hwb_get⟩ := hwb_ok
      dsimp only [applyAddrWritebackPure] at h ⊢
      cases hwb : s.writeGpr wbReg (.ssa wbId .i64) with
      | none => rw [hwb] at h; cases h
      | some st3 =>
        rw [hwb] at h; dsimp only at h
        cases hv1 : st3.writeVreg vt1 v1Id with
        | none => rw [hv1] at h; cases h
        | some st4 =>
          rw [hv1] at h; dsimp only at h
          obtain ⟨_, hwb_nid, _, _, _⟩ := fnWriteGpr_meta hwb
          obtain ⟨_, hv1_nid, _, _, _, _⟩ := fnWriteVreg_meta hv1
          have hrel3 := fnWriteGpr_stateRel hrel hwb hwb_lt hwb_get
          have hrel4 := fnWriteVreg_stateRel hrel3 hv1 (by rw [hwb_nid]; exact hv1_lt) (by rw [hwb_nid]; exact hv1_get)
          exact fnWriteVreg_stateRel hrel4 h (by rw [hv1_nid, hwb_nid]; exact hv2_lt) (by rw [hv1_nid, hwb_nid]; exact hv2_get)

/-! ## 2. Pure Byte & BitVec Equivalence Bridges -/

private theorem encodeStoreVal_fmov64FromD_S32 (v : BitVec 128) :
    encodeStoreVal .W32 (.i64 (v.truncate 64)) = encodeSimdSizedPure .S32 v := by
  simp only [encodeStoreVal, encodeSimdSizedPure, Val.as32, BitVec.truncate_eq_setWidth]
  congr 1; exact BitVec.setWidth_setWidth_of_le v (by decide : 32 ≤ 64)

private theorem encodeStoreVal_fmov64FromD_H16 (v : BitVec 128) :
    encodeStoreVal .H16 (.i64 (v.truncate 64)) = encodeSimdSizedPure .H16 v := by
  simp only [encodeStoreVal, encodeSimdSizedPure, Val.as32, BitVec.truncate_eq_setWidth]
  congr 1; rw [BitVec.setWidth_setWidth_of_le _ (by decide : 16 ≤ 32)]
  exact BitVec.setWidth_setWidth_of_le v (by decide : 16 ≤ 64)

private theorem encodeStoreVal_fmov64FromD_B8 (v : BitVec 128) :
    encodeStoreVal .B8 (.i64 (v.truncate 64)) = encodeSimdSizedPure .B8 v := by
  simp only [encodeStoreVal, encodeSimdSizedPure, Val.as32, BitVec.truncate_eq_setWidth]
  congr 1; rw [BitVec.setWidth_setWidth_of_le _ (by decide : 8 ≤ 32)]
  exact BitVec.setWidth_setWidth_of_le v (by decide : 8 ≤ 64)

private theorem list_getD_append_left {α : Type} (xs ys : List α) (i : Nat) (d : α)
    (hi : i < xs.length) : (xs ++ ys).getD i d = xs.getD i d := by
  simp only [List.getD_eq_getElem?_getD, List.getElem?_append_left hi]

private theorem list_getD_append_right {α : Type} (xs ys : List α) (i : Nat) (d : α)
    (hi : xs.length ≤ i) : (xs ++ ys).getD i d = ys.getD (i - xs.length) d := by
  simp only [List.getD_eq_getElem?_getD, List.getElem?_append_right hi]

private theorem word32OfBytesLE_append_left (bs1 bs2 : List (BitVec 8)) (off : Nat)
    (h : off + 4 ≤ bs1.length) : word32OfBytesLE (bs1 ++ bs2) off = word32OfBytesLE bs1 off := by
  simp only [word32OfBytesLE]
  rw [list_getD_append_left _ _ _ _ (by omega), list_getD_append_left _ _ _ _ (by omega),
      list_getD_append_left _ _ _ _ (by omega), list_getD_append_left _ _ _ _ (by omega)]

private theorem word32OfBytesLE_append_right (bs1 bs2 : List (BitVec 8)) (off : Nat)
    (h : bs1.length ≤ off) :
    word32OfBytesLE (bs1 ++ bs2) off = word32OfBytesLE bs2 (off - bs1.length) := by
  simp only [word32OfBytesLE]
  rw [list_getD_append_right _ _ _ _ (by omega), list_getD_append_right _ _ _ _ (by omega),
      list_getD_append_right _ _ _ _ (by omega), list_getD_append_right _ _ _ _ (by omega),
      show off + 3 - bs1.length = off - bs1.length + 3 by omega,
      show off + 2 - bs1.length = off - bs1.length + 2 by omega,
      show off + 1 - bs1.length = off - bs1.length + 1 by omega]

private theorem word64OfBytesLE_append_left (bs1 bs2 : List (BitVec 8)) (off : Nat)
    (h : off + 8 ≤ bs1.length) : word64OfBytesLE (bs1 ++ bs2) off = word64OfBytesLE bs1 off := by
  simp only [word64OfBytesLE]
  rw [word32OfBytesLE_append_left _ _ _ (by omega), word32OfBytesLE_append_left _ _ _ (by omega)]

private theorem word64OfBytesLE_append_right (bs1 bs2 : List (BitVec 8)) (off : Nat)
    (h : bs1.length ≤ off) :
    word64OfBytesLE (bs1 ++ bs2) off = word64OfBytesLE bs2 (off - bs1.length) := by
  simp only [word64OfBytesLE]
  rw [word32OfBytesLE_append_right _ _ _ (by omega), word32OfBytesLE_append_right _ _ _ (by omega),
      show off + 4 - bs1.length = off - bs1.length + 4 by omega]

private theorem word128OfBytesLE_append_zero (bs1 bs2 : List (BitVec 8)) (h1 : bs1.length = 16) :
    word128OfBytesLE (bs1 ++ bs2) 0 = word128OfBytesLE bs1 0 := by
  simp only [word128OfBytesLE]
  rw [word64OfBytesLE_append_left _ _ _ (by omega), word64OfBytesLE_append_left _ _ _ (by omega)]

private theorem word128OfBytesLE_append_sixteen (bs1 bs2 : List (BitVec 8)) (h1 : bs1.length = 16) :
    word128OfBytesLE (bs1 ++ bs2) 16 = word128OfBytesLE bs2 0 := by
  simp only [word128OfBytesLE]
  rw [word64OfBytesLE_append_right _ _ _ (by omega), word64OfBytesLE_append_right _ _ _ (by omega), h1]

private theorem word64OfBytesLE_trunc32_zext128 (bs : List (BitVec 8)) :
    (((word64OfBytesLE bs 0).truncate 32).zeroExtend 64).zeroExtend 128 =
      (word32OfBytesLE bs 0).zeroExtend 128 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [word64OfBytesLE, BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_append]
  by_cases h32 : i < 32
  · have h64 : i < 64 := by omega
    simp [hi, h32, h64]
  · simp [hi, h32, BitVec.getLsbD_of_ge (word32OfBytesLE bs 0) i (by omega)]

private theorem word64OfBytesLE_shr32_zext128 (bs : List (BitVec 8)) :
    ((word64OfBytesLE bs 0) >>> 32).zeroExtend 128 =
      (word32OfBytesLE bs 4).zeroExtend 128 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [word64OfBytesLE, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_append]
  by_cases h32 : i < 32
  · have hge32 : ¬(32 + i < 32) := by omega
    have hsub : 32 + i - 32 = i := by omega
    simp [hi, h32, hge32, hsub]
  · have hge32 : ¬(32 + i < 32) := by omega
    have hhi : (word32OfBytesLE bs 4).getLsbD i = false := BitVec.getLsbD_of_ge _ i (by omega)
    simp [hi, hge32, hhi]

private theorem extractLsb'_pack32_lo (v1 v2 : BitVec 128) (k : Nat) (hk : k + 8 ≤ 32) :
    (((v1.truncate 32).zeroExtend 64) ||| ((v2.truncate 64) <<< 32)).extractLsb' k 8 =
      (v1.truncate 32).extractLsb' k 8 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_extractLsb', BitVec.getLsbD_or,
    BitVec.getLsbD_shiftLeft, BitVec.getLsbD_setWidth, hi, decide_true, Bool.true_and]
  have h1 : k + i < 32 := by omega
  have h2 : k + i < 64 := by omega
  simp [h1, h2]

private theorem extractLsb'_pack32_hi (v1 v2 : BitVec 128) (k : Nat) (hk : k + 8 ≤ 32) :
    (((v1.truncate 32).zeroExtend 64) ||| ((v2.truncate 64) <<< 32)).extractLsb' (32 + k) 8 =
      (v2.truncate 32).extractLsb' k 8 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_extractLsb', BitVec.getLsbD_or,
    BitVec.getLsbD_shiftLeft, BitVec.getLsbD_setWidth, hi, decide_true, Bool.true_and]
  have h1 : ¬(32 + k + i < 32) := by omega
  have h2 : 32 + k + i < 64 := by omega
  have h4 : 32 + k + i - 32 = k + i := by omega
  have h5 : k + i < 64 := by omega
  have h6 : k + i < 32 := by omega
  simp [h1, h2, h4, h5, h6]

private theorem leBytes64_pack32_simd (v1 v2 : BitVec 128) :
    leBytes64 (((v1.truncate 32).zeroExtend 64) ||| ((v2.truncate 64) <<< 32)) =
      leBytes32 (v1.truncate 32) ++ leBytes32 (v2.truncate 32) := by
  simp only [leBytes64, leBytes32, List.cons_append, List.nil_append, List.cons.injEq, and_true]
  exact ⟨extractLsb'_pack32_lo v1 v2 0 (by omega), extractLsb'_pack32_lo v1 v2 8 (by omega),
         extractLsb'_pack32_lo v1 v2 16 (by omega), extractLsb'_pack32_lo v1 v2 24 (by omega),
         extractLsb'_pack32_hi v1 v2 0 (by omega), extractLsb'_pack32_hi v1 v2 8 (by omega),
         extractLsb'_pack32_hi v1 v2 16 (by omega), extractLsb'_pack32_hi v1 v2 24 (by omega)⟩

/-! ## 3. General `strSimd` (`Q128`, `D64`, `S32`, `H16`, `B8`) Soundness -/

private theorem liftFnStrSimd_sub64_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {mw : MemWidth} {vt : VReg} {addr : AddrMode}
    {addrId vnId : Nat} {wb? : Option (Reg × Nat)} {st st1 st' : FnLiftState}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .strSimd sz vt addr, reloc := .none } = true)
    (hlift : (match wb? with
      | none => some ((st1.emit1 .fmov64FromD vnId).2.pushEffect
          (.store mw (toDeBruijn (st1.emit1 .fmov64FromD vnId).2.nextId addrId)
            (toDeBruijn (st1.emit1 .fmov64FromD vnId).2.nextId (st1.emit1 .fmov64FromD vnId).1)))
      | some (wbReg, wbId) => ((st1.emit1 .fmov64FromD vnId).2.pushEffect
          (.store mw (toDeBruijn (st1.emit1 .fmov64FromD vnId).2.nextId addrId)
            (toDeBruijn (st1.emit1 .fmov64FromD vnId).2.nextId (st1.emit1 .fmov64FromD vnId).1))).writeGpr
          wbReg (.ssa wbId .i64)) = some st')
    (haddr : liftFnAddrMode lay st addr = some (addrId, wb?, st1))
    (hvn : st1.readVreg vt = some vnId)
    (henc : encodeStoreVal mw (.i64 ((rb.readVReg128 vt).truncate 64)) =
      encodeSimdSizedPure sz (rb.readVReg128 vt))
    (hbytes : sz.bytes = mw.bytes)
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
  let pr1 := liftFnAddrMode_run' (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid haddr
  let xId := (st1.emit1 .fmov64FromD vnId).1
  let s := (st1.emit1 .fmov64FromD vnId).2
  let op1 : Op := .pure .fmov64FromD [toDeBruijn st1.nextId vnId]
  let storeOp : Op := .store mw (toDeBruijn s.nextId addrId) (toDeBruijn s.nextId xId)
  have hst'_meta := fnWbLift_meta hlift
  have hs_rev : (s.pushEffect storeOp).revOps = (storeOp :: op1 :: pr1.delta) ++ st.revOps := by
    simp only [s, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.pushOp, pr1.revOps_eq,
      List.cons_append, op1]
  have hdelta : delta = storeOp :: op1 :: pr1.delta :=
    List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hs_rev))
  rw [hdelta] at hwp
  simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
  obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
    pr1.run env P (op1 :: storeOp :: opsTail) k hrel hwp
  obtain ⟨_, hvn_get⟩ := hrel1.vreg_ok vt vnId hvn
  have hwp2 := wpOps_pure_inv hwp1
  simp only [hvn_get, evalPureOp, Val.as128] at hwp2
  let env2 := Val.i64 ((rb.readVReg128 vt).truncate 64) :: env1
  have hrel2 := fnStateRel_pushOp hrel1 op1 (.i64 ((rb.readVReg128 vt).truncate 64))
  have hpres12 : ∀ id, id < st1.nextId →
      envGet env2 (toDeBruijn s.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
    fun id hlt => envGet_cons_succ _ env1 st1.nextId id hlt
  have hwb_ok2 : WbRel wb? (evalAddrModePure rb addr).2 (s.pushEffect storeOp).nextId env2 :=
    wbRel_mono (Nat.le_succ _) hpres12 hwb_ok1
  have hrel' := fnApplyWb_stateRel (fnStateRel_pushEffect hrel2 storeOp) hlift hwb_ok2
  have hslots : st'.slots = st.slots := hst'_meta.2.2.trans pr1.slots_eq
  have hfp : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
      framePrivateOwn pl lay rb0 env2 st'.nextId st.slots atomBase := by
    rw [hst'_meta.2.1]; dsimp only [FnLiftState.pushEffect]
    refine framePrivateOwn_mono_env (fun id hlt => ?_) hrel.slots_wf
    rw [hpres12 id (Nat.lt_of_lt_of_le hlt pr1.nextId_le), hpres01 id hlt]
  refine reaches_wpOp_step (n' := st'.nextId) hfp hwp2 fun Q hs => ?_
  rcases hs with ⟨R, hpre, hnext⟩
  have haddr_get2 : envGet env2 (toDeBruijn s.nextId addrId) = .i64 (evalAddrModePure rb addr).1 := by
    rw [hpres12 addrId haddr_lt, haddr_get1]
  have hx_get : envGet env2 (toDeBruijn s.nextId xId) = .i64 ((rb.readVReg128 vt).truncate 64) :=
    envGet_cons_zero _ env1 st1.nextId
  simp only [haddr_get2, hx_get, Val.as64, henc] at hpre hnext
  have hsp : checkMemSPAligned (.strSimd sz vt addr) rb = true := fnStateRel_checkAddrSPAligned hrel addr
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.strSimd sz vt addr) rb =
      some ((evalAddrModePure rb addr).1, encodeSimdSizedPure sz (rb.readVReg128 vt),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            applyAddrWritebackPure rb (evalAddrModePure rb addr).2) := by
    simp only [evalMemWrite?, atomOff_add4]
  refine step_fnStore_uninit_or_init hctx hatom_align hchk hsp heval
    (by rw [length_encodeSimdSizedPure, hbytes]) hpre ?_
  exact Reaches.conseq (Entails.of_eq (by rw [← hslots]; sep_perm)) (fun _ => Entails.rfl)
    (hcont env2 _ _ hrel' hnext)

theorem liftFnStrSimdGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .strSimd sz vt addr, reloc := .none } = true)
    (hlift : liftFnStrSimdGen lay st sz vt addr = some st')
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
  unfold liftFnStrSimdGen at hlift
  simp only [bind, Option.bind] at hlift
  cases haddr : liftFnAddrMode lay st addr with
  | none => rw [haddr] at hlift; cases hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩
    rw [haddr] at hlift; dsimp only at hlift
    cases hvn : st1.readVreg vt with
    | none => rw [hvn] at hlift; cases hlift
    | some vnId =>
      rw [hvn] at hlift; dsimp only at hlift
      cases sz with
      | S32 =>
        exact liftFnStrSimd_sub64_sound hvalid hctx hatom_align hchk hlift haddr hvn
          (encodeStoreVal_fmov64FromD_S32 _) rfl hrev hrel hwp hcont
      | H16 =>
        exact liftFnStrSimd_sub64_sound hvalid hctx hatom_align hchk hlift haddr hvn
          (encodeStoreVal_fmov64FromD_H16 _) rfl hrev hrel hwp hcont
      | B8 =>
        exact liftFnStrSimd_sub64_sound hvalid hctx hatom_align hchk hlift haddr hvn
          (encodeStoreVal_fmov64FromD_B8 _) rfl hrev hrel hwp hcont
      | Q128 =>
        let pr1 := liftFnAddrMode_run' (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid haddr
        have hsp : checkMemSPAligned (.strSimd .Q128 vt addr) rb = true := fnStateRel_checkAddrSPAligned hrel addr
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.strSimd .Q128 vt addr) rb =
            some ((evalAddrModePure rb addr).1, leBytes128 (rb.readVReg128 vt),
                  pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                  applyAddrWritebackPure rb (evalAddrModePure rb addr).2) := by
          simp only [evalMemWrite?, encodeSimdSizedPure, atomOff_add4]
        let storeOp : Op := .storeQ (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId vnId)
        have hst'_meta := fnWbLift_meta hlift
        have hst2_rev : (st1.pushEffect storeOp).revOps = (storeOp :: pr1.delta) ++ st.revOps := by
          simp only [FnLiftState.pushEffect, pr1.revOps_eq, List.cons_append]
        have hdelta : delta = storeOp :: pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
        rw [hdelta, List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get, hwb_ok1⟩, hwp1⟩ :=
          pr1.run env P (storeOp :: opsTail) k hrel hwp
        obtain ⟨_, hvn_get⟩ := hrel1.vreg_ok vt vnId hvn
        have hrel' := fnApplyWb_stateRel (fnStateRel_pushEffect hrel1 storeOp) hlift hwb_ok1
        have hslots : st'.slots = st.slots := hst'_meta.2.2.trans pr1.slots_eq
        have hfp : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 env1 st'.nextId st.slots atomBase := by
          rw [hst'_meta.2.1]; exact framePrivateOwn_mono_env hpres01 hrel.slots_wf
        refine reaches_wpOp_step (n' := st'.nextId) hfp hwp1 fun Q hs => ?_
        rcases hs with ⟨R, hpre, hnext⟩
        simp only [haddr_get, hvn_get, Val.as64, Val.as128] at hpre hnext
        refine step_fnStore_uninit_or_init hctx hatom_align hchk hsp heval (by simp) hpre ?_
        exact Reaches.conseq (Entails.of_eq (by rw [← hslots]; sep_perm)) (fun _ => Entails.rfl)
          (hcont env1 _ _ hrel' hnext)
      | D64 =>
        let pr1 := liftFnAddrMode_run' (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid haddr
        have hsp : checkMemSPAligned (.strSimd .D64 vt addr) rb = true := fnStateRel_checkAddrSPAligned hrel addr
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.strSimd .D64 vt addr) rb =
            some ((evalAddrModePure rb addr).1, leBytes64 ((rb.readVReg128 vt).truncate 64),
                  pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                  applyAddrWritebackPure rb (evalAddrModePure rb addr).2) := by
          simp only [evalMemWrite?, encodeSimdSizedPure, atomOff_add4]
        let storeOp : Op := .storeD (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId vnId)
        have hst'_meta := fnWbLift_meta hlift
        have hst2_rev : (st1.pushEffect storeOp).revOps = (storeOp :: pr1.delta) ++ st.revOps := by
          simp only [FnLiftState.pushEffect, pr1.revOps_eq, List.cons_append]
        have hdelta : delta = storeOp :: pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
        rw [hdelta, List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get, hwb_ok1⟩, hwp1⟩ :=
          pr1.run env P (storeOp :: opsTail) k hrel hwp
        obtain ⟨_, hvn_get⟩ := hrel1.vreg_ok vt vnId hvn
        have hrel' := fnApplyWb_stateRel (fnStateRel_pushEffect hrel1 storeOp) hlift hwb_ok1
        have hslots : st'.slots = st.slots := hst'_meta.2.2.trans pr1.slots_eq
        have hfp : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 env1 st'.nextId st.slots atomBase := by
          rw [hst'_meta.2.1]; exact framePrivateOwn_mono_env hpres01 hrel.slots_wf
        refine reaches_wpOp_step (n' := st'.nextId) hfp hwp1 fun Q hs => ?_
        rcases hs with ⟨R, hpre, hnext⟩
        simp only [haddr_get, hvn_get, Val.as64, Val.as128] at hpre hnext
        refine step_fnStore_uninit_or_init hctx hatom_align hchk hsp heval (by simp) hpre ?_
        exact Reaches.conseq (Entails.of_eq (by rw [← hslots]; sep_perm)) (fun _ => Entails.rfl)
          (hcont env1 _ _ hrel' hnext)

/-! ## 4. General `ldpSimd` (`Q128`, `D64`, `S32`) Soundness -/

theorem liftFnLdpSimdGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldpSimd sz vt1 vt2 addr, reloc := .none } = true)
    (hlift : liftFnLdpSimdGen lay st sz vt1 vt2 addr = some st')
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
  unfold liftFnLdpSimdGen at hlift
  simp only [bind, Option.bind] at hlift
  split at hlift
  · cases hlift
  · cases haddr : liftFnAddrMode lay st addr with
    | none => rw [haddr] at hlift; cases hlift
    | some p =>
      rcases p with ⟨addrId, wb?, st1⟩
      rw [haddr] at hlift; dsimp only at hlift
      let pr1 := liftFnAddrMode_run' (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid haddr
      have hsp : checkMemSPAligned (.ldpSimd sz vt1 vt2 addr) rb = true :=
        fnStateRel_checkAddrSPAligned hrel addr
      cases sz with
      | B8 | H16 => cases hlift
      | Q128 =>
        dsimp only at hlift
        let loadOp : Op := .loadPairQ (toDeBruijn st1.nextId addrId)
        let baseId := st1.nextId
        let s2 := (st1.pushPairOp loadOp).2
        obtain ⟨hf_rev, hf_nid, hf_sl⟩ := fnFinishLdpVreg_meta (s := s2) (v1Id := baseId) (v2Id := baseId + 1) hlift
        have hs2_rev : s2.revOps = (loadOp :: pr1.delta) ++ st.revOps := by
          simp only [s2, FnLiftState.pushPairOp, pr1.revOps_eq, List.cons_append]
        have hdelta : delta = loadOp :: pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (hf_rev.trans hs2_rev))
        rw [hdelta, List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get, hwb_ok1⟩, hwp1⟩ :=
          pr1.run env P (loadOp :: opsTail) k hrel hwp
        have hslots : st'.slots = st.slots := hf_sl.trans pr1.slots_eq
        refine reaches_wpOp_step (n' := st1.nextId) (framePrivateOwn_mono_env hpres01 hrel.slots_wf) hwp1 fun Q hs => ?_
        rcases hs with ⟨dq, bs1, bs2, R, hlen1, hlen2, hQ, hnext⟩
        simp only [haddr_get, Val.as64] at hQ hnext
        let env2 := Val.v128 (word128OfBytesLE bs2 0) :: Val.v128 (word128OfBytesLE bs1 0) :: env1
        have hrel2 := fnStateRel_pushPairOp hrel1 loadOp
          (.v128 (word128OfBytesLE bs1 0)) (.v128 (word128OfBytesLE bs2 0))
        have hpres12 : ∀ id, id < st1.nextId →
            envGet env2 (toDeBruijn s2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hlt => by
          dsimp only [s2, FnLiftState.pushPairOp, env2]
          rw [show st1.nextId + 2 = (st1.nextId + 1) + 1 from rfl,
              envGet_cons_succ _ _ (st1.nextId + 1) id (by omega), envGet_cons_succ _ _ st1.nextId id hlt]
        have hwb_ok2 : WbRel wb? (evalAddrModePure rb addr).2 s2.nextId env2 :=
          wbRel_mono (by dsimp only [s2, FnLiftState.pushPairOp]; omega) hpres12 hwb_ok1
        have hv1_get : envGet env2 (toDeBruijn s2.nextId baseId) = .v128 (word128OfBytesLE bs1 0) := by
          dsimp only [s2, FnLiftState.pushPairOp, baseId, env2, toDeBruijn]
          rw [show st1.nextId + 2 - 1 - st1.nextId = 1 by omega]
        have hv2_get : envGet env2 (toDeBruijn s2.nextId (baseId + 1)) = .v128 (word128OfBytesLE bs2 0) := by
          dsimp only [s2, FnLiftState.pushPairOp, baseId, env2, toDeBruijn]
          rw [show st1.nextId + 2 - 1 - (st1.nextId + 1) = 0 by omega]
        have hrel' := fnFinishLdpVreg_stateRel hrel2 hlift hwb_ok2
          (by dsimp only [s2, FnLiftState.pushPairOp, baseId]; omega) hv1_get
          (by dsimp only [s2, FnLiftState.pushPairOp, baseId]; omega) hv2_get
        have hfp : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase := by
          rw [hf_nid, hslots]; exact framePrivateOwn_mono_env hpres12 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
        have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldpSimd .Q128 vt1 vt2 addr) rb = some ((evalAddrModePure rb addr).1, 16 + 16) := by
          simp only [evalMemReadAddr?, SimdMemSize.bytes]
        have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldpSimd .Q128 vt1 vt2 addr) rb (bs1 ++ bs2) =
            some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
              ((applyAddrWritebackPure rb (evalAddrModePure rb addr).2).writeVReg128 vt1
                (word128OfBytesLE bs1 0)).writeVReg128 vt2 (word128OfBytesLE bs2 0)) := by
          dsimp only [evalMemReadFinish?, decodeSimdSizedPure, SimdMemSize.bytes]
          rw [atomOff_add4, word128OfBytesLE_append_zero bs1 bs2 hlen1,
              word128OfBytesLE_append_sixteen bs1 bs2 hlen1]
        refine step_fnLdrPair_exact (half := 16) hctx hatom_align hchk hsp had hlen1 hlen2
          (by decide) hfin hQ ?_
        refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
          (sepConj_mono_right _ hfp)))) (fun _ => Entails.rfl) ?_
        exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
          (hcont env2 _ _ hrel' hnext)
      | D64 =>
        dsimp only at hlift
        let loadOp : Op := .loadPair64 (toDeBruijn st1.nextId addrId)
        let baseId := st1.nextId
        let s1 := (st1.pushPairOp loadOp).2
        let op1 : Op := .pure .fmovDFrom64 [toDeBruijn s1.nextId baseId]
        let v1Id := (s1.emit1 .fmovDFrom64 baseId).1
        let s2 := (s1.emit1 .fmovDFrom64 baseId).2
        let op2 : Op := .pure .fmovDFrom64 [toDeBruijn s2.nextId (baseId + 1)]
        let v2Id := (s2.emit1 .fmovDFrom64 (baseId + 1)).1
        let s3 := (s2.emit1 .fmovDFrom64 (baseId + 1)).2
        obtain ⟨hf_rev, hf_nid, hf_sl⟩ := fnFinishLdpVreg_meta (s := s3) (v1Id := v1Id) (v2Id := v2Id) hlift
        have hs3_rev : s3.revOps = (op2 :: op1 :: loadOp :: pr1.delta) ++ st.revOps := by
          simp only [s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp,
            pr1.revOps_eq, List.cons_append, op2, op1]
        have hdelta : delta = op2 :: op1 :: loadOp :: pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (hf_rev.trans hs3_rev))
        rw [hdelta] at hwp
        simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get, hwb_ok1⟩, hwp1⟩ :=
          pr1.run env P (loadOp :: op1 :: op2 :: opsTail) k hrel hwp
        have hslots : st'.slots = st.slots := hf_sl.trans pr1.slots_eq
        refine reaches_wpOp_step (n' := st1.nextId) (framePrivateOwn_mono_env hpres01 hrel.slots_wf) hwp1 fun Q hs => ?_
        rcases hs with ⟨dq, bs1, bs2, R, hlen1, hlen2, hQ, hnext1⟩
        simp only [haddr_get, Val.as64] at hQ hnext1
        have hidx1 : toDeBruijn s1.nextId baseId = 1 := by dsimp only [s1, FnLiftState.pushPairOp, baseId, toDeBruijn]; omega
        have hidx2 : toDeBruijn s2.nextId (baseId + 1) = 1 := by
          dsimp only [s2, s1, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp, baseId, toDeBruijn]; omega
        have hnext2 := wpOps_pure_inv hnext1
        simp only [hidx1, evalPureOp, Val.as64] at hnext2
        have hnext3 := wpOps_pure_inv hnext2
        simp only [hidx2, evalPureOp, Val.as64] at hnext3
        let d1 := (word64OfBytesLE bs1 0).zeroExtend 128
        let d2 := (word64OfBytesLE bs2 0).zeroExtend 128
        let envS3 := Val.v128 d2 :: Val.v128 d1 :: Val.i64 (word64OfBytesLE bs2 0) ::
          Val.i64 (word64OfBytesLE bs1 0) :: env1
        have hrelS3 := fnStateRel_pushOp (fnStateRel_pushOp
          (fnStateRel_pushPairOp hrel1 loadOp (.i64 (word64OfBytesLE bs1 0)) (.i64 (word64OfBytesLE bs2 0)))
          op1 (.v128 d1)) op2 (.v128 d2)
        have hpres13 : ∀ id, id < st1.nextId →
            envGet envS3 (toDeBruijn s3.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hlt => by
          dsimp only [s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp, envS3]
          rw [envGet_cons_succ _ _ (st1.nextId + 2 + 1) id (by omega),
              envGet_cons_succ _ _ (st1.nextId + 2) id (by omega),
              show st1.nextId + 2 = (st1.nextId + 1) + 1 from rfl,
              envGet_cons_succ _ _ (st1.nextId + 1) id (by omega), envGet_cons_succ _ _ st1.nextId id hlt]
        have hwb_ok3 : WbRel wb? (evalAddrModePure rb addr).2 s3.nextId envS3 :=
          wbRel_mono (by dsimp only [s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp]; omega) hpres13 hwb_ok1
        have hv1_get : envGet envS3 (toDeBruijn s3.nextId v1Id) = .v128 d1 := by
          dsimp only [s3, s2, s1, v1Id, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp, envS3, toDeBruijn]
          rw [show st1.nextId + 2 + 1 + 1 - 1 - (st1.nextId + 2) = 1 by omega]
        have hv2_get : envGet envS3 (toDeBruijn s3.nextId v2Id) = .v128 d2 := by
          dsimp only [s3, s2, s1, v2Id, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp, envS3, toDeBruijn]
          rw [show st1.nextId + 2 + 1 + 1 - 1 - (st1.nextId + 2 + 1) = 0 by omega]
        have hrel' := fnFinishLdpVreg_stateRel hrelS3 hlift hwb_ok3
          (by dsimp only [s3, s2, s1, v1Id, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp]; omega) hv1_get
          (by dsimp only [s3, s2, s1, v2Id, FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp]; omega) hv2_get
        have hfp : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 envS3 st'.nextId st'.slots atomBase := by
          rw [hf_nid, hslots]; exact framePrivateOwn_mono_env hpres13 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
        have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldpSimd .D64 vt1 vt2 addr) rb = some ((evalAddrModePure rb addr).1, 8 + 8) := by
          simp only [evalMemReadAddr?, SimdMemSize.bytes]
        have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldpSimd .D64 vt1 vt2 addr) rb (bs1 ++ bs2) =
            some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
              ((applyAddrWritebackPure rb (evalAddrModePure rb addr).2).writeVReg128 vt1 d1).writeVReg128 vt2 d2) := by
          dsimp only [evalMemReadFinish?, decodeSimdSizedPure, SimdMemSize.bytes]
          rw [atomOff_add4, word64OfBytesLE_append_left bs1 bs2 0 (by omega),
              word64OfBytesLE_append_right bs1 bs2 8 (by omega), hlen1, Nat.sub_self]
        refine step_fnLdrPair_exact (half := 8) hctx hatom_align hchk hsp had hlen1 hlen2
          (by decide) hfin hQ ?_
        refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
          (sepConj_mono_right _ hfp)))) (fun _ => Entails.rfl) ?_
        exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
          (hcont envS3 _ _ hrel' hnext3)
      | S32 =>
        dsimp only at hlift
        let loadOp : Op := .load .X64 false true (toDeBruijn st1.nextId addrId)
        let w64Id := st1.nextId
        let s1 := (st1.pushOp loadOp).2
        let op1 : Op := .pure .trunc64to32 [toDeBruijn s1.nextId w64Id]
        let lo32Id := (s1.emit1 .trunc64to32 w64Id).1
        let s2 := (s1.emit1 .trunc64to32 w64Id).2
        let op2 : Op := .pure .zext32to64 [toDeBruijn s2.nextId lo32Id]
        let lo64Id := (s2.emit1 .zext32to64 lo32Id).1
        let s3 := (s2.emit1 .zext32to64 lo32Id).2
        let op3 : Op := .pure .fmovDFrom64 [toDeBruijn s3.nextId lo64Id]
        let v1Id := (s3.emit1 .fmovDFrom64 lo64Id).1
        let s4 := (s3.emit1 .fmovDFrom64 lo64Id).2
        let op4 : Op := .pure (.lsr64Imm 32) [toDeBruijn s4.nextId w64Id]
        let hi64Id := (s4.emit1 (.lsr64Imm 32) w64Id).1
        let s5 := (s4.emit1 (.lsr64Imm 32) w64Id).2
        let op5 : Op := .pure .fmovDFrom64 [toDeBruijn s5.nextId hi64Id]
        let v2Id := (s5.emit1 .fmovDFrom64 hi64Id).1
        let s6 := (s5.emit1 .fmovDFrom64 hi64Id).2
        obtain ⟨hf_rev, hf_nid, hf_sl⟩ := fnFinishLdpVreg_meta (s := s6) (v1Id := v1Id) (v2Id := v2Id) hlift
        have hs6_rev : s6.revOps = (op5 :: op4 :: op3 :: op2 :: op1 :: loadOp :: pr1.delta) ++ st.revOps := by
          simp only [s6, s5, s4, s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp,
            pr1.revOps_eq, List.cons_append, op5, op4, op3, op2, op1]
        have hdelta : delta = op5 :: op4 :: op3 :: op2 :: op1 :: loadOp :: pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (hf_rev.trans hs6_rev))
        rw [hdelta] at hwp
        simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get, hwb_ok1⟩, hwp1⟩ :=
          pr1.run env P (loadOp :: op1 :: op2 :: op3 :: op4 :: op5 :: opsTail) k hrel hwp
        have hslots : st'.slots = st.slots := hf_sl.trans pr1.slots_eq
        refine reaches_wpOp_step (n' := st1.nextId) (framePrivateOwn_mono_env hpres01 hrel.slots_wf) hwp1 fun Q hs => ?_
        rcases hs with ⟨dq, bs, R, hlen, hQ, hnext0⟩
        simp only [haddr_get, Val.as64, decodeLoadVal] at hQ hnext0
        have hi1 : toDeBruijn s1.nextId w64Id = 0 := by dsimp only [s1, w64Id, FnLiftState.pushOp, toDeBruijn]; omega
        have hi2 : toDeBruijn s2.nextId lo32Id = 0 := by dsimp only [s2, lo32Id, s1, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
        have hi3 : toDeBruijn s3.nextId lo64Id = 0 := by dsimp only [s3, lo64Id, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
        have hi4 : toDeBruijn s4.nextId w64Id = 3 := by dsimp only [s4, s3, s2, s1, w64Id, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
        have hi5 : toDeBruijn s5.nextId hi64Id = 0 := by dsimp only [s5, hi64Id, s4, s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
        have hnext1 := wpOps_pure_inv hnext0; simp only [hi1, evalPureOp, Val.as64] at hnext1
        have hnext2 := wpOps_pure_inv hnext1; simp only [hi2, evalPureOp, Val.as32] at hnext2
        have hnext3 := wpOps_pure_inv hnext2; simp only [hi3, evalPureOp, Val.as64] at hnext3
        have hnext4 := wpOps_pure_inv hnext3; simp only [hi4, evalPureOp, Val.as64] at hnext4
        have hnext5 := wpOps_pure_inv hnext4; simp only [hi5, evalPureOp, Val.as64] at hnext5
        let w64 := word64OfBytesLE bs 0
        let lo32 := w64.truncate 32
        let lo64 := lo32.zeroExtend 64
        let d1 := lo64.zeroExtend 128
        let hi64 := w64 >>> 32
        let d2 := hi64.zeroExtend 128
        let envS6 := Val.v128 d2 :: Val.i64 hi64 :: Val.v128 d1 :: Val.i64 lo64 :: Val.i32 lo32 :: Val.i64 w64 :: env1
        have hrelS6 := fnStateRel_pushOp (fnStateRel_pushOp (fnStateRel_pushOp (fnStateRel_pushOp
          (fnStateRel_pushOp (fnStateRel_pushOp hrel1 loadOp (.i64 w64)) op1 (.i32 lo32))
          op2 (.i64 lo64)) op3 (.v128 d1)) op4 (.i64 hi64)) op5 (.v128 d2)
        have hpres16 : ∀ id, id < st1.nextId →
            envGet envS6 (toDeBruijn s6.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hlt => by
          dsimp only [s6, s5, s4, s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, envS6]
          rw [envGet_cons_succ _ _ (st1.nextId + 1 + 1 + 1 + 1 + 1) id (by omega),
              envGet_cons_succ _ _ (st1.nextId + 1 + 1 + 1 + 1) id (by omega),
              envGet_cons_succ _ _ (st1.nextId + 1 + 1 + 1) id (by omega),
              envGet_cons_succ _ _ (st1.nextId + 1 + 1) id (by omega),
              envGet_cons_succ _ _ (st1.nextId + 1) id (by omega), envGet_cons_succ _ _ st1.nextId id hlt]
        have hwb_ok6 : WbRel wb? (evalAddrModePure rb addr).2 s6.nextId envS6 :=
          wbRel_mono (by dsimp only [s6, s5, s4, s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp]; omega) hpres16 hwb_ok1
        have hv1_get : envGet envS6 (toDeBruijn s6.nextId v1Id) = .v128 d1 := by
          dsimp only [s6, s5, s4, s3, s2, s1, v1Id, FnLiftState.emit1, FnLiftState.pushOp, envS6, toDeBruijn]
          rw [show st1.nextId + 1 + 1 + 1 + 1 + 1 + 1 - 1 - (st1.nextId + 1 + 1 + 1) = 2 by omega]
        have hv2_get : envGet envS6 (toDeBruijn s6.nextId v2Id) = .v128 d2 := by
          dsimp only [s6, s5, s4, s3, s2, s1, v2Id, FnLiftState.emit1, FnLiftState.pushOp, envS6, toDeBruijn]
          rw [show st1.nextId + 1 + 1 + 1 + 1 + 1 + 1 - 1 - (st1.nextId + 1 + 1 + 1 + 1 + 1) = 0 by omega]
        have hrel' := fnFinishLdpVreg_stateRel hrelS6 hlift hwb_ok6
          (by dsimp only [s6, s5, s4, s3, s2, s1, v1Id, FnLiftState.emit1, FnLiftState.pushOp]; omega) hv1_get
          (by dsimp only [s6, s5, s4, s3, s2, s1, v2Id, FnLiftState.emit1, FnLiftState.pushOp]; omega) hv2_get
        have hfp : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 envS6 st'.nextId st'.slots atomBase := by
          rw [hf_nid, hslots]; exact framePrivateOwn_mono_env hpres16 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
        have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldpSimd .S32 vt1 vt2 addr) rb = some ((evalAddrModePure rb addr).1, 8) := by
          simp only [evalMemReadAddr?, SimdMemSize.bytes]
        have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldpSimd .S32 vt1 vt2 addr) rb bs =
            some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
              ((applyAddrWritebackPure rb (evalAddrModePure rb addr).2).writeVReg128 vt1 d1).writeVReg128 vt2 d2) := by
          dsimp only [evalMemReadFinish?, decodeSimdSizedPure, SimdMemSize.bytes, d1, d2, lo64, lo32, hi64, w64]
          rw [atomOff_add4, word64OfBytesLE_trunc32_zext128 bs, word64OfBytesLE_shr32_zext128 bs]
        refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ hQ)))
          (fun _ => Entails.rfl) ?_
        have heq1 : (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase) ∗
              (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R)) =
            (ctx ∗ regsOwn rb ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
              ((StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase) ∗ R)) := by sep_perm
        rw [heq1]
        refine with_atom_code_align hctx hatom_align hchk fun hcode halign hdec =>
          Reaches.step_evalMemRead_in_ctx hcode halign hdec hsp had hlen hfin ?_
        refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono_left _ (sepConj_mono_right _ hfp))))) (fun _ => Entails.rfl) ?_
        exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
          (hcont envS6 _ _ hrel' hnext5)

/-! ## 5. General `stpSimd` (`Q128`, `D64`, `S32`) Soundness -/

theorem liftFnStpSimdGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stpSimd sz vt1 vt2 addr, reloc := .none } = true)
    (hlift : liftFnStpSimdGen lay st sz vt1 vt2 addr = some st')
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
  unfold liftFnStpSimdGen at hlift
  simp only [bind, Option.bind] at hlift
  cases haddr : liftFnAddrMode lay st addr with
  | none => rw [haddr] at hlift; cases hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩
    rw [haddr] at hlift; dsimp only at hlift
    cases hv1 : st1.readVreg vt1 with
    | none => rw [hv1] at hlift; cases hlift
    | some v1Id =>
      rw [hv1] at hlift; dsimp only at hlift
      cases hv2 : st1.readVreg vt2 with
      | none => rw [hv2] at hlift; cases hlift
      | some v2Id =>
        rw [hv2] at hlift; dsimp only at hlift
        let pr1 := liftFnAddrMode_run' (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid haddr
        have hsp : checkMemSPAligned (.stpSimd sz vt1 vt2 addr) rb = true :=
          fnStateRel_checkAddrSPAligned hrel addr
        cases sz with
        | B8 | H16 => cases hlift
        | Q128 =>
          dsimp only at hlift
          let storeOp : Op := .storePairQ (toDeBruijn st1.nextId addrId)
            (toDeBruijn st1.nextId v1Id) (toDeBruijn st1.nextId v2Id)
          have hst'_meta := fnWbLift_meta hlift
          have hst2_rev : (st1.pushEffect storeOp).revOps = (storeOp :: pr1.delta) ++ st.revOps := by
            simp only [FnLiftState.pushEffect, pr1.revOps_eq, List.cons_append]
          have hdelta : delta = storeOp :: pr1.delta :=
            List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
          rw [hdelta, List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get, hwb_ok1⟩, hwp1⟩ :=
            pr1.run env P (storeOp :: opsTail) k hrel hwp
          obtain ⟨_, hv1_get⟩ := hrel1.vreg_ok vt1 v1Id hv1
          obtain ⟨_, hv2_get⟩ := hrel1.vreg_ok vt2 v2Id hv2
          have hrel' := fnApplyWb_stateRel (fnStateRel_pushEffect hrel1 storeOp) hlift hwb_ok1
          have hslots : st'.slots = st.slots := hst'_meta.2.2.trans pr1.slots_eq
          have hfp : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 env1 st'.nextId st.slots atomBase := by
            rw [hst'_meta.2.1]; exact framePrivateOwn_mono_env hpres01 hrel.slots_wf
          have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.stpSimd .Q128 vt1 vt2 addr) rb =
              some ((evalAddrModePure rb addr).1,
                    leBytes128 (rb.readVReg128 vt1) ++ leBytes128 (rb.readVReg128 vt2),
                    pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                    applyAddrWritebackPure rb (evalAddrModePure rb addr).2) := by
            simp only [evalMemWrite?, encodeSimdSizedPure, atomOff_add4]
          refine reaches_wpOp_step (n' := st'.nextId) hfp hwp1 fun Q hs => ?_
          rcases hs with ⟨R, hQ, hnext⟩
          simp only [haddr_get, hv1_get, hv2_get, Val.as64, Val.as128] at hQ hnext
          refine step_fnStorePair_bupd (half := 16) hctx hatom_align hchk hsp heval
            (by simp) (by simp) (by decide) hQ ?_
          exact Reaches.conseq (Entails.of_eq (by rw [← hslots]; sep_perm)) (fun _ => Entails.rfl)
            (hcont env1 _ _ hrel' hnext)
        | D64 =>
          dsimp only at hlift
          let x1Id := (st1.emit1 .fmov64FromD v1Id).1
          let s1 := (st1.emit1 .fmov64FromD v1Id).2
          let x2Id := (s1.emit1 .fmov64FromD v2Id).1
          let s2 := (s1.emit1 .fmov64FromD v2Id).2
          let op1 : Op := .pure .fmov64FromD [toDeBruijn st1.nextId v1Id]
          let op2 : Op := .pure .fmov64FromD [toDeBruijn s1.nextId v2Id]
          let storeOp : Op := .storePair64 (toDeBruijn s2.nextId addrId)
            (toDeBruijn s2.nextId x1Id) (toDeBruijn s2.nextId x2Id)
          have hst'_meta := fnWbLift_meta hlift
          have hst2_rev : (s2.pushEffect storeOp).revOps = (storeOp :: op2 :: op1 :: pr1.delta) ++ st.revOps := by
            simp only [s2, s1, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.pushOp,
              pr1.revOps_eq, List.cons_append, op2, op1]
          have hdelta : delta = storeOp :: op2 :: op1 :: pr1.delta :=
            List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
          rw [hdelta] at hwp
          simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
            pr1.run env P (op1 :: op2 :: storeOp :: opsTail) k hrel hwp
          obtain ⟨_, hv1_get⟩ := hrel1.vreg_ok vt1 v1Id hv1
          obtain ⟨hv2_lt, hv2_get⟩ := hrel1.vreg_ok vt2 v2Id hv2
          have hwp2 := wpOps_pure_inv hwp1
          simp only [hv1_get, evalPureOp, Val.as128] at hwp2
          have hv2_get' : envGet (Val.i64 ((rb.readVReg128 vt1).truncate 64) :: env1) (toDeBruijn s1.nextId v2Id) =
              .v128 (rb.readVReg128 vt2) := by
            dsimp only [s1, FnLiftState.emit1, FnLiftState.pushOp]
            rw [envGet_cons_succ _ _ st1.nextId v2Id hv2_lt, hv2_get]
          have hwp3 := wpOps_pure_inv hwp2
          simp only [hv2_get', evalPureOp, Val.as128] at hwp3
          let envS2 := Val.i64 ((rb.readVReg128 vt2).truncate 64) ::
            Val.i64 ((rb.readVReg128 vt1).truncate 64) :: env1
          have hrelS2 := fnStateRel_pushOp
            (fnStateRel_pushOp hrel1 op1 (.i64 ((rb.readVReg128 vt1).truncate 64)))
            op2 (.i64 ((rb.readVReg128 vt2).truncate 64))
          have hpres12 : ∀ id, id < st1.nextId →
              envGet envS2 (toDeBruijn s2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hlt => by
            dsimp only [s2, s1, FnLiftState.emit1, FnLiftState.pushOp, envS2]
            rw [envGet_cons_succ _ _ (st1.nextId + 1) id (by omega), envGet_cons_succ _ _ st1.nextId id hlt]
          have hwb_ok2 : WbRel wb? (evalAddrModePure rb addr).2 (s2.pushEffect storeOp).nextId envS2 :=
            wbRel_mono (by dsimp only [s2, s1, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.pushOp]; omega) hpres12 hwb_ok1
          have hrel' := fnApplyWb_stateRel (fnStateRel_pushEffect hrelS2 storeOp) hlift hwb_ok2
          have hslots : st'.slots = st.slots := hst'_meta.2.2.trans pr1.slots_eq
          have hfp : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 envS2 st'.nextId st.slots atomBase := by
            rw [hst'_meta.2.1]; dsimp only [FnLiftState.pushEffect]
            refine framePrivateOwn_mono_env (fun id hlt => ?_) hrel.slots_wf
            rw [hpres12 id (Nat.lt_of_lt_of_le hlt pr1.nextId_le), hpres01 id hlt]
          have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.stpSimd .D64 vt1 vt2 addr) rb =
              some ((evalAddrModePure rb addr).1,
                    leBytes64 ((rb.readVReg128 vt1).truncate 64) ++ leBytes64 ((rb.readVReg128 vt2).truncate 64),
                    pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                    applyAddrWritebackPure rb (evalAddrModePure rb addr).2) := by
            simp only [evalMemWrite?, encodeSimdSizedPure, atomOff_add4]
          refine reaches_wpOp_step (n' := st'.nextId) hfp hwp3 fun Q hs => ?_
          rcases hs with ⟨R, hQ, hnext⟩
          have haddr_get2 : envGet envS2 (toDeBruijn s2.nextId addrId) = .i64 (evalAddrModePure rb addr).1 := by
            rw [hpres12 addrId haddr_lt, haddr_get1]
          have hx1_get : envGet envS2 (toDeBruijn s2.nextId x1Id) = .i64 ((rb.readVReg128 vt1).truncate 64) := by
            dsimp only [s2, s1, x1Id, FnLiftState.emit1, FnLiftState.pushOp, envS2, toDeBruijn]
            rw [show st1.nextId + 1 + 1 - 1 - st1.nextId = 1 by omega]
          have hx2_get : envGet envS2 (toDeBruijn s2.nextId x2Id) = .i64 ((rb.readVReg128 vt2).truncate 64) := by
            dsimp only [s2, s1, x2Id, FnLiftState.emit1, FnLiftState.pushOp, envS2, toDeBruijn]
            rw [show st1.nextId + 1 + 1 - 1 - (st1.nextId + 1) = 0 by omega]
          simp only [haddr_get2, hx1_get, hx2_get, Val.as64] at hQ hnext
          refine step_fnStorePair_bupd (half := 8) hctx hatom_align hchk hsp heval
            (by simp) (by simp) (by decide) hQ ?_
          exact Reaches.conseq (Entails.of_eq (by rw [← hslots]; sep_perm)) (fun _ => Entails.rfl)
            (hcont envS2 _ _ hrel' hnext)
        | S32 =>
          dsimp only at hlift
          let x1Id := (st1.emit1 .fmov64FromD v1Id).1
          let s1 := (st1.emit1 .fmov64FromD v1Id).2
          let w1Id := (s1.emit1 .trunc64to32 x1Id).1
          let s2 := (s1.emit1 .trunc64to32 x1Id).2
          let lo64Id := (s2.emit1 .zext32to64 w1Id).1
          let s3 := (s2.emit1 .zext32to64 w1Id).2
          let x2Id := (s3.emit1 .fmov64FromD v2Id).1
          let s4 := (s3.emit1 .fmov64FromD v2Id).2
          let hi64Id := (s4.emit1 (.shl64Imm 32) x2Id).1
          let s5 := (s4.emit1 (.shl64Imm 32) x2Id).2
          let packedId := (s5.emit2 .or64 lo64Id hi64Id).1
          let s6 := (s5.emit2 .or64 lo64Id hi64Id).2
          let op1 : Op := .pure .fmov64FromD [toDeBruijn st1.nextId v1Id]
          let op2 : Op := .pure .trunc64to32 [toDeBruijn s1.nextId x1Id]
          let op3 : Op := .pure .zext32to64 [toDeBruijn s2.nextId w1Id]
          let op4 : Op := .pure .fmov64FromD [toDeBruijn s3.nextId v2Id]
          let op5 : Op := .pure (.shl64Imm 32) [toDeBruijn s4.nextId x2Id]
          let op6 : Op := .pure .or64 [toDeBruijn s5.nextId lo64Id, toDeBruijn s5.nextId hi64Id]
          let storeOp : Op := .store .X64 (toDeBruijn s6.nextId addrId) (toDeBruijn s6.nextId packedId)
          have hst'_meta := fnWbLift_meta hlift
          have hst2_rev : (s6.pushEffect storeOp).revOps =
              (storeOp :: op6 :: op5 :: op4 :: op3 :: op2 :: op1 :: pr1.delta) ++ st.revOps := by
            simp only [s6, s5, s4, s3, s2, s1, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.emit2,
              FnLiftState.pushOp, pr1.revOps_eq, List.cons_append, op6, op5, op4, op3, op2, op1]
          have hdelta : delta = storeOp :: op6 :: op5 :: op4 :: op3 :: op2 :: op1 :: pr1.delta :=
            List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
          rw [hdelta] at hwp
          simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
            pr1.run env P (op1 :: op2 :: op3 :: op4 :: op5 :: op6 :: storeOp :: opsTail) k hrel hwp
          obtain ⟨_, hv1_get⟩ := hrel1.vreg_ok vt1 v1Id hv1
          obtain ⟨hv2_lt, hv2_get⟩ := hrel1.vreg_ok vt2 v2Id hv2
          have hi2 : toDeBruijn s1.nextId x1Id = 0 := by dsimp only [s1, x1Id, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          have hi3 : toDeBruijn s2.nextId w1Id = 0 := by dsimp only [s2, w1Id, s1, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          have hi5 : toDeBruijn s4.nextId x2Id = 0 := by dsimp only [s4, x2Id, s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          have hi6a : toDeBruijn s5.nextId lo64Id = 2 := by dsimp only [s5, s4, s3, lo64Id, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          have hi6b : toDeBruijn s5.nextId hi64Id = 0 := by dsimp only [s5, hi64Id, s4, s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          let x1 := (rb.readVReg128 vt1).truncate 64
          let w1 := (rb.readVReg128 vt1).truncate 32
          let lo64 := w1.zeroExtend 64
          let x2 := (rb.readVReg128 vt2).truncate 64
          let hi64 := x2 <<< 32
          let packed := lo64 ||| hi64
          have hx1_trunc : ((rb.readVReg128 vt1).truncate 64).truncate 32 = (rb.readVReg128 vt1).truncate 32 :=
            BitVec.setWidth_setWidth_of_le (rb.readVReg128 vt1) (by decide : 32 ≤ 64)
          have hwp2 := wpOps_pure_inv hwp1
          simp only [hv1_get, evalPureOp, Val.as128] at hwp2
          have hwp3 := wpOps_pure_inv hwp2
          simp only [hi2, evalPureOp, Val.as64, hx1_trunc] at hwp3
          have hwp4 := wpOps_pure_inv hwp3
          simp only [hi3, evalPureOp, Val.as32] at hwp4
          let envS3 := Val.i64 lo64 :: Val.i32 w1 :: Val.i64 x1 :: env1
          have hv2_get3 : envGet envS3 (toDeBruijn s3.nextId v2Id) = .v128 (rb.readVReg128 vt2) := by
            dsimp only [s3, s2, s1, FnLiftState.emit1, FnLiftState.pushOp, envS3]
            rw [envGet_cons_succ _ _ (st1.nextId + 1 + 1) v2Id (by omega),
                envGet_cons_succ _ _ (st1.nextId + 1) v2Id (by omega),
                envGet_cons_succ _ _ st1.nextId v2Id hv2_lt, hv2_get]
          have hwp5 := wpOps_pure_inv hwp4
          simp only [evalPureOp] at hwp5
          rw [show envGet (Val.i64 lo64 :: Val.i32 w1 :: Val.i64 x1 :: env1) (toDeBruijn s3.nextId v2Id) =
              .v128 (rb.readVReg128 vt2) from hv2_get3] at hwp5
          simp only [Val.as128] at hwp5
          have hwp6 := wpOps_pure_inv hwp5
          simp only [hi5, evalPureOp, Val.as64] at hwp6
          have hwp7 := wpOps_pure_inv hwp6
          simp only [hi6a, hi6b, evalPureOp, Val.as64] at hwp7
          let envS6 := Val.i64 packed :: Val.i64 hi64 :: Val.i64 x2 :: envS3
          have hrelS6 := fnStateRel_pushOp (fnStateRel_pushOp (fnStateRel_pushOp (fnStateRel_pushOp
            (fnStateRel_pushOp (fnStateRel_pushOp hrel1 op1 (.i64 x1)) op2 (.i32 w1))
            op3 (.i64 lo64)) op4 (.i64 x2)) op5 (.i64 hi64)) op6 (.i64 packed)
          have hpres16 : ∀ id, id < st1.nextId →
              envGet envS6 (toDeBruijn s6.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hlt => by
            dsimp only [s6, s5, s4, s3, s2, s1, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp, envS6, envS3]
            rw [envGet_cons_succ _ _ (st1.nextId + 1 + 1 + 1 + 1 + 1) id (by omega),
                envGet_cons_succ _ _ (st1.nextId + 1 + 1 + 1 + 1) id (by omega),
                envGet_cons_succ _ _ (st1.nextId + 1 + 1 + 1) id (by omega),
                envGet_cons_succ _ _ (st1.nextId + 1 + 1) id (by omega),
                envGet_cons_succ _ _ (st1.nextId + 1) id (by omega), envGet_cons_succ _ _ st1.nextId id hlt]
          have hwb_ok6 : WbRel wb? (evalAddrModePure rb addr).2 (s6.pushEffect storeOp).nextId envS6 :=
            wbRel_mono (by dsimp only [s6, s5, s4, s3, s2, s1, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]; omega) hpres16 hwb_ok1
          have hrel' := fnApplyWb_stateRel (fnStateRel_pushEffect hrelS6 storeOp) hlift hwb_ok6
          have hs6_sl : (s6.pushEffect storeOp).slots = st1.slots := by
            simp only [s6, s5, s4, s3, s2, s1, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]
          have hslots : st'.slots = st.slots := hst'_meta.2.2.trans (hs6_sl.trans pr1.slots_eq)
          have hfp : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 envS6 st'.nextId st.slots atomBase := by
            rw [hst'_meta.2.1]; dsimp only [FnLiftState.pushEffect]
            refine framePrivateOwn_mono_env (fun id hlt => ?_) hrel.slots_wf
            rw [hpres16 id (Nat.lt_of_lt_of_le hlt pr1.nextId_le), hpres01 id hlt]
          have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.stpSimd .S32 vt1 vt2 addr) rb =
              some ((evalAddrModePure rb addr).1,
                    leBytes32 (rb.readVReg128 vt1 |>.truncate 32) ++ leBytes32 (rb.readVReg128 vt2 |>.truncate 32),
                    pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                    applyAddrWritebackPure rb (evalAddrModePure rb addr).2) := by
            simp only [evalMemWrite?, encodeSimdSizedPure, atomOff_add4]
          refine reaches_wpOp_step (n' := st'.nextId) hfp hwp7 fun Q hs => ?_
          rcases hs with ⟨R, hpre, hnext⟩
          have haddr_get6 : envGet envS6 (toDeBruijn s6.nextId addrId) = .i64 (evalAddrModePure rb addr).1 := by
            rw [hpres16 addrId haddr_lt, haddr_get1]
          have hpacked_get : envGet envS6 (toDeBruijn s6.nextId packedId) = .i64 packed := by
            dsimp only [s6, packedId, s5, s4, s3, s2, s1, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp, envS6, toDeBruijn]
            rw [show st1.nextId + 1 + 1 + 1 + 1 + 1 + 1 - 1 - (st1.nextId + 1 + 1 + 1 + 1 + 1) = 0 by omega]
          simp only [haddr_get6, hpacked_get, Val.as64, encodeStoreVal] at hpre hnext
          have henc : leBytes64 packed =
              leBytes32 ((rb.readVReg128 vt1).truncate 32) ++ leBytes32 ((rb.readVReg128 vt2).truncate 32) :=
            leBytes64_pack32_simd (rb.readVReg128 vt1) (rb.readVReg128 vt2)
          rw [henc] at hnext
          refine step_fnStore_uninit_or_init hctx hatom_align hchk hsp heval (by simp) hpre ?_
          exact Reaches.conseq (Entails.of_eq (by rw [← hslots]; sep_perm)) (fun _ => Entails.rfl)
            (hcont envS6 _ _ hrel' hnext)

/-! ## 5. AdvSIMD Structure Load/Store Helpers (`LD1`/`ST1`/`LD2`–`LD4`/`ST2`–`ST4`/`LD1R`/`LD4R`) -/

private theorem step_fnLdr_exact {onExit : ProcessOutcome → Prop}
    {ctx F Q R : SepProp} [SepPersistent ctx] {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {inst : Instr} {rb rb' : MachineRegs} {addr : BitVec 64}
    {dq : Dfrac} {bs : List (BitVec 8)} {w : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, w))
    (hlen : bs.length = w)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb bs =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb'))
    (hQ : Q ⊢ ptsTo addr dq bs ∗ R)
    (hcont : Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
      (ctx ∗ regsOwn rb' ∗ F ∗ (ptsTo addr dq bs ∗ R)) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ Q) post := by
  refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ hQ)))
    (fun _ => Entails.rfl) ?_
  have heq1 : (ctx ∗ regsOwn rb ∗ F ∗ (ptsTo addr dq bs ∗ R)) =
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ (F ∗ R)) := by sep_perm
  rw [heq1]
  exact with_atom_code_align hctx hatom_align hchk fun hcode halign hdec =>
    Reaches.step_evalMemRead_in_ctx hcode halign hdec hsp had hlen hfin
      (Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl) hcont)

private theorem fnStateRel_checkRegSPAligned {pl : LinkPlacement} {lay : FrameLayout}
    {rb0 : MachineRegs} {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) (rn : Reg) :
    checkRegSPAlignedPure rb rn = true := by
  cases rn with
  | sp =>
    have hsp := fnStateRel_rb_sp_align16 hrel
    simp only [checkRegSPAlignedPure, MachineRegs.spAligned, beq_iff_eq]
    apply BitVec.eq_of_toNat_eq
    have hand : (rb.sp &&& 15#64).toNat = rb.sp.toNat % 16 := by
      rw [BitVec.toNat_and, show (15#64 : BitVec 64).toNat = 2 ^ 4 - 1 from rfl,
          Nat.and_two_pow_sub_one_eq_mod]
    rw [hand, hsp]; rfl
  | gpr _ | xzr => rfl

private def simdMemWb (rb : MachineRegs) (rn : Reg) (postIdx : Bool) (rm : VReg)
    (stepBytes : Nat) : Option (Reg × BitVec 64) :=
  if postIdx then
    let inc := if rm == 31#5 then BitVec.ofNat 64 stepBytes else rb.readReg64 (Reg.fromZRBits rm)
    some (rn, rb.readReg64 rn + inc)
  else none

private theorem applyAddrWritebackPure_simdMemWb (rb1 rb : MachineRegs) (rn : Reg)
    (postIdx : Bool) (rm : VReg) (stepBytes : Nat) :
    applyAddrWritebackPure rb1 (simdMemWb rb rn postIdx rm stepBytes) =
      if postIdx then
        rb1.writeReg64 rn
          (rb.readReg64 rn + if rm == 31#5 then BitVec.ofNat 64 stepBytes else rb.readReg64 (Reg.fromZRBits rm))
      else rb1 := by
  cases postIdx <;> rfl

private theorem writeVReg128_writeReg64_comm (rb : MachineRegs) (r : Reg) (v : BitVec 64)
    (vt : VReg) (d : BitVec 128) :
    (rb.writeReg64 r v).writeVReg128 vt d = (rb.writeVReg128 vt d).writeReg64 r v := by
  cases r with
  | gpr idx =>
    unfold MachineRegs.writeReg64 MachineRegs.writeVReg128 MachineRegs.writeGpr
    dsimp only
    generalize idx.toNat = k
    match k with
    | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15
    | 16 | 17 | 18 | 19 | 20 | 21 | 22 | 23 | 24 | 25 | 26 | 27 | 28 | 29 | 30 => rfl
    | _ + 31 => rfl
  | sp | xzr => rfl

private theorem writeVReg128_applyAddrWritebackPure_comm (rb : MachineRegs)
    (wb : Option (Reg × BitVec 64)) (vt : VReg) (d : BitVec 128) :
    (applyAddrWritebackPure rb wb).writeVReg128 vt d =
      applyAddrWritebackPure (rb.writeVReg128 vt d) wb := by
  cases wb with
  | none => rfl
  | some p => exact writeVReg128_writeReg64_comm rb p.1 p.2 vt d

private theorem applyWbOpt_meta {st st' : FnLiftState} {wb? : Option (Reg × Nat)}
    (h : applyWbOpt st wb? = some st') :
    st'.revOps = st.revOps ∧ st'.nextId = st.nextId ∧ st'.slots = st.slots :=
  fnWbLift_meta h

private theorem applyWbOpt_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st st' : FnLiftState} {env : List Val} {rb : MachineRegs}
    {wb? : Option (Reg × Nat)} {wb : Option (Reg × BitVec 64)}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwb_lift : applyWbOpt st wb? = some st')
    (hwb_ok : WbRel wb? wb st.nextId env) :
    FnStateRel pl lay rb0 st' env (applyAddrWritebackPure rb wb) atomBase :=
  fnApplyWb_stateRel hrel hwb_lift hwb_ok

private noncomputable def liftFnSimdMemAddr_run {pl : LinkPlacement} {lay : FrameLayout}
    {callees : CalleeEnv} {rb0 : MachineRegs} {st st1 : FnLiftState} {rb : MachineRegs}
    {rn : Reg} {postIdx : Bool} {rm : VReg} {stepBytes : Nat}
    {addrId : Nat} {wb? : Option (Reg × Nat)}
    (hvalid : lay.checkValid = true)
    (h : liftFnSimdMemAddr lay st rn postIdx rm stepBytes = some (addrId, wb?, st1)) :
    FnPureRun pl lay callees rb0 st st1 rb (fun env1 =>
      addrId < st1.nextId ∧
      envGet env1 (toDeBruijn st1.nextId addrId) = .i64 (rb.readReg64 rn) ∧
      WbRel wb? (simdMemWb rb rn postIdx rm stepBytes) st1.nextId env1) := by
  unfold liftFnSimdMemAddr at h
  by_cases hsp : (postIdx && rn == .sp) = true
  · simp [hsp] at h
  · simp only [Bool.eq_false_iff.mpr hsp, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at h
    cases hr : st.readReg64 lay rn with
    | none => simp [hr] at h
    | some p =>
      rcases p with ⟨baseId, stA⟩; simp only [hr] at h
      have prA := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      cases postIdx with
      | false =>
        simp only [Bool.not_false, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨rfl, rfl, rfl⟩ := h
        exact prA.map fun _ ⟨h1, h2⟩ => ⟨h1, h2, trivial⟩
      | true =>
        have hrn_ne : rn ≠ .sp := by
          intro hEq; subst hEq
          have : (true && Reg.sp == Reg.sp) = true := rfl
          exact hsp this
        simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
        by_cases hrm : (rm == 31#5) = true
        · simp only [hrm, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
          obtain ⟨rfl, rfl, rfl⟩ := h
          let stB := (stA.emit0 (.const64 (BitVec.ofNat 64 stepBytes))).2
          let incId := (stA.emit0 (.const64 (BitVec.ofNat 64 stepBytes))).1
          have prB := fnEmit0_run (pl := pl) lay callees rb0 stA rb (.const64 (BitVec.ofNat 64 stepBytes))
          have prC := fnEmit2_run (pl := pl) lay callees rb0 stB rb .add64 baseId incId
          exact ((prA.bind prB).bind prC).map fun env3 ⟨⟨env2, ⟨⟨env1, ⟨hb1, hbval1⟩, hpres12⟩, ⟨hi2, hival2⟩⟩, hpres23⟩, ⟨hw3, hwval3⟩⟩ => by
            have hb2 : baseId < stB.nextId := Nat.lt_of_lt_of_le hb1 prB.nextId_le
            have hbval2 : envGet env2 (toDeBruijn stB.nextId baseId) = .i64 (rb.readReg64 rn) := by
              rw [hpres12 baseId hb1, hbval1]
            have hbval3 : envGet env3 (toDeBruijn (stB.emit2 .add64 baseId incId).2.nextId baseId) = .i64 (rb.readReg64 rn) := by
              rw [hpres23 baseId hb2, hbval2]
            have hres := hwval3 _ _ (fun h => hpres23 baseId h) (fun h => hpres23 incId h) hb2 hi2
            refine ⟨Nat.lt_of_lt_of_le hb2 prC.nextId_le, hbval3, ?_⟩
            dsimp only [WbRel, simdMemWb]
            refine ⟨rfl, hrn_ne, hw3, ?_⟩
            simp only [hrm, ↓reduceIte]
            rw [hres, hbval2, hival2]
        · simp only [Bool.eq_false_iff.mpr hrm, Bool.false_eq_true, ↓reduceIte] at h
          cases hr2 : stA.readReg64 lay (Reg.fromZRBits rm) with
          | none => simp [hr2] at h
          | some p2 =>
            rcases p2 with ⟨incId, stB⟩
            simp only [hr2, Option.some.injEq, Prod.mk.injEq] at h
            obtain ⟨rfl, rfl, rfl⟩ := h
            have prB := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
            have prC := fnEmit2_run (pl := pl) lay callees rb0 stB rb .add64 baseId incId
            exact ((prA.bind prB).bind prC).map fun env3 ⟨⟨env2, ⟨⟨env1, ⟨hb1, hbval1⟩, hpres12⟩, ⟨hi2, hival2⟩⟩, hpres23⟩, ⟨hw3, hwval3⟩⟩ => by
              have hb2 : baseId < stB.nextId := Nat.lt_of_lt_of_le hb1 prB.nextId_le
              have hbval2 : envGet env2 (toDeBruijn stB.nextId baseId) = .i64 (rb.readReg64 rn) := by
                rw [hpres12 baseId hb1, hbval1]
              have hbval3 : envGet env3 (toDeBruijn (stB.emit2 .add64 baseId incId).2.nextId baseId) = .i64 (rb.readReg64 rn) := by
                rw [hpres23 baseId hb2, hbval2]
              have hres := hwval3 _ _ (fun h => hpres23 baseId h) (fun h => hpres23 incId h) hb2 hi2
              refine ⟨Nat.lt_of_lt_of_le hb2 prC.nextId_le, hbval3, ?_⟩
              dsimp only [WbRel, simdMemWb]
              refine ⟨rfl, hrn_ne, hw3, ?_⟩
              simp only [Bool.eq_false_iff.mpr hrm, Bool.false_eq_true, ↓reduceIte]
              rw [hres, hbval2, hival2]

private theorem envGet_append_left_lt (vs env : List Val) (n id : Nat) {m : Nat}
    (hvlen : vs.length = m) (hlt : id < n) :
    envGet (vs ++ env) (toDeBruijn (n + m) id) = envGet env (toDeBruijn n id) := by
  have hdb : toDeBruijn (n + m) id = m + toDeBruijn n id := by
    unfold toDeBruijn; omega
  rw [hdb]; clear hdb
  induction vs generalizing m with
  | nil => cases hvlen; simp
  | cons _ rest ih =>
    cases m with
    | zero => simp at hvlen
    | succ m' =>
      simp only [List.length_cons, Nat.add_right_cancel_iff] at hvlen
      rw [List.cons_append, Nat.succ_add]
      exact ih hvlen

private theorem fnStateRel_pushCallOp_vals {pl : LinkPlacement} {lay : FrameLayout}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st : FnLiftState} {env : List Val}
    {rb : MachineRegs} (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (op : Op) (n : Nat) (vals : List Val) (hlen : vals.length = n) :
    FnStateRel pl lay rb0 (st.pushCallOp op n).2 (vals.reverse ++ env) rb atomBase := by
  have hpres : ∀ id, id < st.nextId →
      envGet (vals.reverse ++ env) (toDeBruijn (st.nextId + n) id) =
        envGet env (toDeBruijn st.nextId id) :=
    fun id hlt => envGet_append_left_lt vals.reverse env st.nextId id (by simp [hlen]) hlt
  refine
    { depth := hrel.depth
      vdepth := hrel.vdepth
      slots_len := hrel.slots_len
      len_eq := by dsimp only [FnLiftState.pushCallOp]; simp [hrel.len_eq, hlen]; omega
      sp_bound := hrel.sp_bound
      sp_align := hrel.sp_align
      sp_eq := hrel.sp_eq
      sp_range := hrel.sp_range
      sp_off_align := hrel.sp_off_align
      d_saved := hrel.d_saved
      gpr_ok := fun idx sv hlt hget => by
        obtain ⟨hwf, hden⟩ := hrel.gpr_ok idx sv hlt hget
        dsimp only [FnLiftState.pushCallOp]
        exact ⟨symValWf_mono (Nat.le_add_right _ _) hwf,
          symValDenotes64_mono hpres hwf hden⟩
      vreg_ok := fun idx id hget => by
        obtain ⟨hlt, hval⟩ := hrel.vreg_ok idx id hget
        dsimp only [FnLiftState.pushCallOp]
        exact ⟨Nat.lt_of_lt_of_le hlt (Nat.le_add_right _ _), by rw [hpres id hlt, hval]⟩
      slots_wf := fun id sv hget => by
        dsimp only [FnLiftState.pushCallOp]
        exact symValWf_mono (Nat.le_add_right _ _) (hrel.slots_wf id sv hget)
      flags_ok := fun id hget => by
        obtain ⟨hlt, hval⟩ := hrel.flags_ok id hget
        dsimp only [FnLiftState.pushCallOp]
        exact ⟨Nat.lt_of_lt_of_le hlt (Nat.le_add_right _ _), by rw [hpres id hlt, hval]⟩ }

private theorem decodeVecN_eq_cons (q : Bool) (bs : List (BitVec 8)) :
    (decodeVecN q 1 bs = [.v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0)]) ∧
    (decodeVecN q 2 bs =
      [.v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0),
       .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes)]) ∧
    (decodeVecN q 3 bs =
      [.v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0),
       .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes),
       .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes))]) ∧
    (decodeVecN q 4 bs =
      [.v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0),
       .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes),
       .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)),
       .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes))]) := by
  cases q <;> exact ⟨rfl, rfl, rfl, rfl⟩

private theorem encodeVecN_eq_append (q : Bool) (vs : List (BitVec 128)) :
    encodeVecN q (vs.map Val.v128) =
      vs.flatMap (encodeSimdSizedPure (SimdMemSize.ofQ q)) := by
  induction vs with
  | nil => rfl
  | cons v rest ih =>
    cases q <;> simp [encodeVecN, encodeSimdSizedPure, SimdMemSize.ofQ, ih]

private theorem simdStoreRegsBytes_eq_flatMap (sz : SimdMemSize) (rd : BitVec 5 → BitVec 128)
    (vt : VReg) :
    (simdStoreRegsBytes sz rd 1 vt = [rd vt].flatMap (encodeSimdSizedPure sz)) ∧
    (simdStoreRegsBytes sz rd 2 vt = [rd vt, rd (vt + 1#5)].flatMap (encodeSimdSizedPure sz)) ∧
    (simdStoreRegsBytes sz rd 3 vt = [rd vt, rd (vt + 1#5), rd (vt + 2#5)].flatMap (encodeSimdSizedPure sz)) ∧
    (simdStoreRegsBytes sz rd 4 vt = [rd vt, rd (vt + 1#5), rd (vt + 2#5), rd (vt + 3#5)].flatMap (encodeSimdSizedPure sz)) := by
  have h2 : (vt + 1#5) + 1#5 = vt + 2#5 := by bv_omega
  have h3 : (vt + 2#5) + 1#5 = vt + 3#5 := by bv_omega
  refine ⟨by simp [simdStoreRegsBytes], by simp [simdStoreRegsBytes],
    by simp [simdStoreRegsBytes, h2], by simp [simdStoreRegsBytes, h2, h3]⟩

private theorem evalSimdInterleaveVal_eq_chunk (q : Bool) (size : BitVec 2)
    (selem k : Nat) (hselem : selem = 2 ∨ selem = 3 ∨ selem = 4) (hk : k < 32)
    (vt : VReg) (rd : BitVec 5 → BitVec 128) :
    evalSimdInterleaveVal q size selem k
      (rd vt) (rd (vt + 1#5)) (rd (vt + 2#5)) (rd (vt + 3#5)) =
    simdInterleaveChunk q size selem vt rd (vt + BitVec.ofNat 5 k) := by
  unfold evalSimdInterleaveVal simdInterleaveChunk
  have hk_eq : ((vt + BitVec.ofNat 5 k) - vt).toNat = k := by
    have hsub : (vt + BitVec.ofNat 5 k) - vt = BitVec.ofNat 5 k := by bv_omega
    rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hk]
  rw [hk_eq]
  refine congrArg (fun f => List.foldl f 0#128 _) (funext fun acc => funext fun j => ?_)
  dsimp only
  have hs_lt : (k * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % selem < 4 := by
    have hpos : 0 < selem := by omega
    have hle : selem ≤ 4 := by omega
    exact Nat.lt_of_lt_of_le (Nat.mod_lt _ hpos) hle
  generalize (k * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % selem = sIdx at hs_lt ⊢
  have hs_cases : sIdx = 0 ∨ sIdx = 1 ∨ sIdx = 2 ∨ sIdx = 3 := by omega
  rcases hs_cases with rfl | rfl | rfl | rfl <;> simp

private theorem foldl_rep_getLsbD (esize n : Nat) (he : esize > 0) (he64 : esize ≤ 64)
    (elem : BitVec 64) (i : Nat) (hi : i < 128) :
    ((List.range n).foldl (fun acc j =>
      acc ||| (((elem.zeroExtend 128) &&& ((1#128 <<< esize) - 1#128)) <<< (j * esize))) 0#128).getLsbD i =
      (decide (i < n * esize) && elem.getLsbD (i % esize)) := by
  have hmask_bit : ∀ k, k < 128 → (((1#128 <<< esize) - 1#128 : BitVec 128).getLsbD k) = decide (k < esize) := by
    intro k hk
    have hval : ((1#128 <<< esize) - 1#128 : BitVec 128).toNat = 2 ^ esize - 1 := by
      have hpow : 1 ≤ 2 ^ esize := Nat.one_le_two_pow
      have hlt : 2 ^ esize < 2 ^ 128 := Nat.pow_lt_pow_right (by decide) (by omega)
      simp only [BitVec.toNat_sub, BitVec.toNat_shiftLeft, BitVec.toNat_ofNat]
      rw [Nat.mod_eq_of_lt (by omega : 1 < 2 ^ 128), Nat.one_shiftLeft, Nat.mod_eq_of_lt hlt]
      omega
    rw [BitVec.getLsbD, hval, Nat.testBit_two_pow_sub_one]
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append]
    simp only [List.foldl_cons, List.foldl_nil, BitVec.getLsbD_or, ih, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_and, BitVec.getLsbD_setWidth]
    by_cases hlt1 : i < m * esize
    · have hlt2 : i < (m + 1) * esize := by rw [Nat.succ_mul]; omega
      simp [hlt1, hlt2]
    · by_cases hlt2 : i < (m + 1) * esize
      · have hge : m * esize ≤ i := by omega
        have hsub : i - m * esize < esize := by rw [Nat.succ_mul] at hlt2; omega
        have hsub64 : i - m * esize < 64 := by omega
        have hsub128 : i - m * esize < 128 := by omega
        have hmod : i % esize = i - m * esize := by
          have h1 : i = (i - m * esize) + esize * m := by have := Nat.mul_comm esize m; omega
          have h2 : ((i - m * esize) + esize * m) % esize = i - m * esize := by
            rw [Nat.add_mul_mod_self_left, Nat.mod_eq_of_lt hsub]
          rwa [← h1] at h2
        have hmbit := hmask_bit (i - m * esize) hsub128
        rw [hmbit]
        simp only [hlt1, hlt2, hsub128, hsub, hmod, hi, decide_true, decide_false,
          Bool.not_false, Bool.false_and, Bool.false_or, Bool.true_and, Bool.and_true]
      · have hsub_ge : ¬(i - m * esize < esize) := by rw [Nat.succ_mul] at hlt2; omega
        by_cases hsub128 : i - m * esize < 128
        · have hmbit := hmask_bit (i - m * esize) hsub128
          rw [hmbit]
          simp only [hlt1, hlt2, hsub128, hsub_ge, hi, decide_true, decide_false,
            Bool.false_and, Bool.false_or, Bool.and_false]
        · simp only [hlt1, hlt2, hsub128, decide_false, Bool.false_and, Bool.false_or, Bool.and_false]

private theorem getLsbD_append_mod {n w : Nat} (_hw : 0 < w) (y : BitVec n) (x : BitVec w)
    (i : Nat) (hi : i < n + w) (hy : ∀ k, k < n → y.getLsbD k = x.getLsbD (k % w)) :
    (y ++ x).getLsbD i = x.getLsbD (i % w) := by
  rw [BitVec.getLsbD_append]
  split
  · next hlt => rw [Nat.mod_eq_of_lt hlt]
  · next hge =>
    have hsub : i - w < n := by omega
    rw [hy (i - w) hsub]
    congr 1
    have h1 : i = (i - w) + w * 1 := by omega
    have h2 : ((i - w) + w * 1) % w = (i - w) % w := Nat.add_mul_mod_self_left (i - w) w 1
    rw [← h1] at h2
    exact h2.symm

private theorem replicateSimdElem_eq_mapSimdLanes (q : Bool) (msz : MemWidth) (elem : BitVec 64) :
    replicateSimdElem q msz elem =
      mapSimdLanes q (msz.bytes * 8) 0#128 (fun _ => elem.zeroExtend 128) := by
  have hfor : ∀ (n : Nat) (f : Nat → BitVec 128 → BitVec 128) (acc : BitVec 128),
      (Id.run do
        let mut a := acc
        for i in [0:n] do
          a := f i a
        return a) = (List.range n).foldl (fun a i => f i a) acc := by
    intro n f acc
    have hstep : ∀ (xs : List Nat) (a : BitVec 128),
        Id.run (forIn (m := Id) xs a (fun i cur => pure (ForInStep.yield (f i cur)))) =
          xs.foldl (fun cur i => f i cur) a := by
      intro xs; induction xs with
      | nil => intro a; rfl
      | cons x xs ih =>
        intro a
        simpa only [forIn, List.forIn'_cons, List.foldl_cons, Id.run_pure, Id.run_bind] using ih (f x a)
    have hlo : ([:n] : Std.Legacy.Range).size = n := by simp [Std.Legacy.Range.size]
    have hrg : List.range' 0 n = List.range n := by rw [List.range_eq_range']
    simpa only [Id.run_bind, Id.run_pure, Std.Legacy.Range.forIn_eq_forIn_range', hlo, hrg]
      using hstep (List.range n) acc
  have hmap : mapSimdLanes q (msz.bytes * 8) 0#128 (fun _ => elem.zeroExtend 128) =
      (List.range ((if q then 128 else 64) / (msz.bytes * 8))).foldl (fun acc j =>
        acc ||| (((elem.zeroExtend 128) &&& ((1#128 <<< (msz.bytes * 8)) - 1#128)) <<< (j * (msz.bytes * 8)))) 0#128 := by
    unfold mapSimdLanes
    exact hfor _ _ 0#128
  have hrep64 : ∀ (w : MemWidth) (k : Nat), k < 64 →
      (match w with
        | .B8  => elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++
                  elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8
        | .H16 => elem.truncate 16 ++ elem.truncate 16 ++ elem.truncate 16 ++ elem.truncate 16
        | .W32 => elem.truncate 32 ++ elem.truncate 32
        | .X64 => elem).getLsbD k = elem.getLsbD (k % (w.bytes * 8)) := by
    intro w k hk
    have hbase : ∀ (m : Nat) (hm : 0 < m) (j : Nat), j < m →
        (elem.truncate m).getLsbD j = (elem.truncate m).getLsbD (j % m) := fun m _ j hj => by
      rw [Nat.mod_eq_of_lt hj]
    cases w with
    | B8 =>
      dsimp only [MemWidth.bytes]
      have h1 : ∀ j, j < 8 → (elem.truncate 8).getLsbD j = (elem.truncate 8).getLsbD (j % 8) := hbase 8 (by decide)
      have h2 : ∀ j, j < 16 → (elem.truncate 8 ++ elem.truncate 8).getLsbD j = (elem.truncate 8).getLsbD (j % 8) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h1
      have h3 : ∀ j, j < 24 → (elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8).getLsbD j = (elem.truncate 8).getLsbD (j % 8) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h2
      have h4 : ∀ j, j < 32 → (elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8).getLsbD j = (elem.truncate 8).getLsbD (j % 8) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h3
      have h5 : ∀ j, j < 40 → (elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8).getLsbD j = (elem.truncate 8).getLsbD (j % 8) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h4
      have h6 : ∀ j, j < 48 → (elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8).getLsbD j = (elem.truncate 8).getLsbD (j % 8) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h5
      have h7 : ∀ j, j < 56 → (elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8 ++ elem.truncate 8).getLsbD j = (elem.truncate 8).getLsbD (j % 8) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h6
      rw [getLsbD_append_mod (by decide) _ _ k hk h7, BitVec.truncate_eq_setWidth,
          BitVec.getLsbD_setWidth, decide_eq_true (Nat.mod_lt k (by decide)), Bool.true_and]
    | H16 =>
      dsimp only [MemWidth.bytes]
      have h1 : ∀ j, j < 16 → (elem.truncate 16).getLsbD j = (elem.truncate 16).getLsbD (j % 16) := hbase 16 (by decide)
      have h2 : ∀ j, j < 32 → (elem.truncate 16 ++ elem.truncate 16).getLsbD j = (elem.truncate 16).getLsbD (j % 16) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h1
      have h3 : ∀ j, j < 48 → (elem.truncate 16 ++ elem.truncate 16 ++ elem.truncate 16).getLsbD j = (elem.truncate 16).getLsbD (j % 16) :=
        fun j hj => getLsbD_append_mod (by decide) _ _ j hj h2
      rw [getLsbD_append_mod (by decide) _ _ k hk h3, BitVec.truncate_eq_setWidth,
          BitVec.getLsbD_setWidth, decide_eq_true (Nat.mod_lt k (by decide)), Bool.true_and]
    | W32 =>
      dsimp only [MemWidth.bytes]
      have h1 : ∀ j, j < 32 → (elem.truncate 32).getLsbD j = (elem.truncate 32).getLsbD (j % 32) := hbase 32 (by decide)
      rw [getLsbD_append_mod (by decide) _ _ k hk h1, BitVec.truncate_eq_setWidth,
          BitVec.getLsbD_setWidth, decide_eq_true (Nat.mod_lt k (by decide)), Bool.true_and]
    | X64 =>
      dsimp only [MemWidth.bytes]; rw [Nat.mod_eq_of_lt hk]
  rw [hmap]
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  rw [foldl_rep_getLsbD (msz.bytes * 8) _ (by cases msz <;> decide) (by cases msz <;> decide) elem i hi]
  unfold replicateSimdElem
  cases q with
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte, BitVec.getLsbD_setWidth, hi, decide_true, Bool.true_and]
    have hmul : 64 / (msz.bytes * 8) * (msz.bytes * 8) = 64 := by cases msz <;> decide
    rw [hmul]
    by_cases h64 : i < 64
    · simp only [h64, decide_true, Bool.true_and]; exact hrep64 msz i h64
    · simp only [h64, decide_false, Bool.false_and]
      exact BitVec.getLsbD_of_ge _ i (by omega)
  | true =>
    simp only [↓reduceIte]
    have hmul : 128 / (msz.bytes * 8) * (msz.bytes * 8) = 128 := by cases msz <;> decide
    rw [hmul, decide_eq_true hi, Bool.true_and]
    rw [getLsbD_append_mod (by decide) _ _ i hi (fun k hk => by rw [Nat.mod_eq_of_lt hk])]
    have hdvd : msz.bytes * 8 ∣ 64 := by cases msz <;> decide
    have hrep := hrep64 msz (i % 64) (Nat.mod_lt i (by decide))
    rw [Nat.mod_mod_of_dvd i hdvd] at hrep
    cases msz <;> exact hrep

private theorem word16OfBytesLE_getLsbD (bs : List (BitVec 8)) (off i : Nat) (hi : i < 16) :
    (word16OfBytesLE bs off).getLsbD i = (bs.getD (off + i / 8) 0#8).getLsbD (i % 8) := by
  simp only [word16OfBytesLE, BitVec.getLsbD_append]
  split
  · rw [show off + i / 8 = off by omega, show i % 8 = i by omega]
  · rw [show off + i / 8 = off + 1 by omega, show i % 8 = i - 8 by omega]

private theorem word32OfBytesLE_getLsbD (bs : List (BitVec 8)) (off i : Nat) (hi : i < 32) :
    (word32OfBytesLE bs off).getLsbD i = (bs.getD (off + i / 8) 0#8).getLsbD (i % 8) := by
  simp only [word32OfBytesLE, BitVec.getLsbD_append]
  split
  · rw [show off + i / 8 = off by omega, show i % 8 = i by omega]
  · split
    · rw [show off + i / 8 = off + 1 by omega, show i % 8 = i - 8 by omega]
    · split
      · rw [show off + i / 8 = off + 2 by omega, show i % 8 = i - 8 - 8 by omega]
      · rw [show off + i / 8 = off + 3 by omega, show i % 8 = i - 8 - 8 - 8 by omega]

private theorem word64OfBytesLE_getLsbD (bs : List (BitVec 8)) (off i : Nat) (hi : i < 64) :
    (word64OfBytesLE bs off).getLsbD i = (bs.getD (off + i / 8) 0#8).getLsbD (i % 8) := by
  simp only [word64OfBytesLE, BitVec.getLsbD_append]
  split
  · rw [word32OfBytesLE_getLsbD bs off i (by omega)]
  · rw [word32OfBytesLE_getLsbD bs (off + 4) (i - 32) (by omega),
        show off + 4 + (i - 32) / 8 = off + i / 8 by omega,
        show (i - 32) % 8 = i % 8 by omega]

private theorem word128OfBytesLE_getLsbD (bs : List (BitVec 8)) (off i : Nat) (hi : i < 128) :
    (word128OfBytesLE bs off).getLsbD i = (bs.getD (off + i / 8) 0#8).getLsbD (i % 8) := by
  simp only [word128OfBytesLE, BitVec.getLsbD_append]
  split
  · rw [word64OfBytesLE_getLsbD bs off i (by omega)]
  · rw [word64OfBytesLE_getLsbD bs (off + 8) (i - 64) (by omega),
        show off + 8 + (i - 64) / 8 = off + i / 8 by omega,
        show (i - 64) % 8 = i % 8 by omega]

private theorem word32_extract_byte (bs : List (BitVec 8)) (s : Nat) (hs : s < 4) :
    ((((word32OfBytesLE bs 0).zeroExtend 128) >>> (s * 8)).truncate 8).zeroExtend 64 =
      (bs.getD s 0#8).zeroExtend 64 := by
  congr 1
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    hi, decide_true, Bool.true_and, show s * 8 + i < 128 by omega]
  rw [word32OfBytesLE_getLsbD bs 0 (s * 8 + i) (by omega),
      show 0 + (s * 8 + i) / 8 = s by omega, show (s * 8 + i) % 8 = i by omega]

private theorem word64_extract_h16 (bs : List (BitVec 8)) (s : Nat) (hs : s < 4) :
    ((((word64OfBytesLE bs 0).zeroExtend 128) >>> (s * 16)).truncate 16).zeroExtend 64 =
      (word16OfBytesLE bs (s * 2)).zeroExtend 64 := by
  congr 1
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    hi, decide_true, Bool.true_and, show s * 16 + i < 128 by omega]
  rw [word64OfBytesLE_getLsbD bs 0 (s * 16 + i) (by omega), word16OfBytesLE_getLsbD bs (s * 2) i hi,
      show 0 + (s * 16 + i) / 8 = s * 2 + i / 8 by omega, show (s * 16 + i) % 8 = i % 8 by omega]

private theorem word128_extract_w32 (bs : List (BitVec 8)) (s : Nat) (hs : s < 4) :
    (((word128OfBytesLE bs 0 >>> (s * 32)).truncate 32).zeroExtend 64) =
      (word32OfBytesLE bs (s * 4)).zeroExtend 64 := by
  congr 1
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    hi, decide_true, Bool.true_and]
  rw [word128OfBytesLE_getLsbD bs 0 (s * 32 + i) (by omega), word32OfBytesLE_getLsbD bs (s * 4) i hi,
      show 0 + (s * 32 + i) / 8 = s * 4 + i / 8 by omega, show (s * 32 + i) % 8 = i % 8 by omega]

private theorem word128_extract_x64 (bs : List (BitVec 8)) :
    (word128OfBytesLE bs 0).truncate 64 = word64OfBytesLE bs 0 ∧
    (word128OfBytesLE bs 0 >>> 64).truncate 64 = word64OfBytesLE bs 8 := by
  constructor
  · apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, hi, decide_true, Bool.true_and]
    rw [word128OfBytesLE_getLsbD bs 0 i (by omega), word64OfBytesLE_getLsbD bs 0 i hi]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
      hi, decide_true, Bool.true_and]
    rw [word128OfBytesLE_getLsbD bs 0 (64 + i) (by omega), word64OfBytesLE_getLsbD bs 8 i hi,
        show 0 + (64 + i) / 8 = 8 + i / 8 by omega, show (64 + i) % 8 = i % 8 by omega]

private theorem word64OfBytesLE_append_of_len16 (bs1 bs2 : List (BitVec 8)) (h1 : bs1.length = 16) :
    word64OfBytesLE (bs1 ++ bs2) 0 = word64OfBytesLE bs1 0 ∧
    word64OfBytesLE (bs1 ++ bs2) 8 = word64OfBytesLE bs1 8 ∧
    word64OfBytesLE (bs1 ++ bs2) 16 = word64OfBytesLE bs2 0 ∧
    word64OfBytesLE (bs1 ++ bs2) 24 = word64OfBytesLE bs2 8 := by
  have hl : ∀ k, k < 16 → (bs1 ++ bs2)[k]? = bs1[k]? := fun k hk =>
    List.getElem?_append_left (by omega : k < bs1.length)
  have hr : ∀ k, 16 ≤ k → (bs1 ++ bs2)[k]? = bs2[k - 16]? := fun k hk => by
    rw [List.getElem?_append_right (by omega : bs1.length ≤ k), h1]
  refine ⟨?_, ?_, ?_, ?_⟩ <;>
    (unfold word64OfBytesLE word32OfBytesLE; simp [List.getD_eq_getElem?_getD, hl, hr])

private theorem encodeStoreVal_simdGetLane (msz : MemWidth) (lane64 : BitVec 64) :
    encodeStoreVal msz (if msz.bytes == 8 then Val.i64 lane64 else Val.i32 (lane64.truncate 32)) =
      encodeMemSizedPure msz lane64 := by
  cases msz <;> simp only [MemWidth.bytes, encodeStoreVal, encodeMemSizedPure, Val.as32, Val.as64,
    BitVec.truncate_eq_setWidth, show (1 == 8) = false from rfl, show (2 == 8) = false from rfl,
    show (4 == 8) = false from rfl, show (8 == 8) = true from rfl, Bool.false_eq_true, ↓reduceIte]
  · congr 1
    rw [BitVec.setWidth_setWidth_of_le _ (by decide : 8 ≤ 32)]
  · congr 1
    rw [BitVec.setWidth_setWidth_of_le _ (by decide : 16 ≤ 32)]

private theorem st1SinglePostPayload_eq (q : Bool) (opcode : BitVec 3) (sBit : Bool)
    (size : BitVec 2) (v : BitVec 128) :
    st1SinglePostPayload q opcode sBit size v =
      (encodeMemSizedPure (simdLdSt1SingleWidth opcode size)
        ((getSimdLane v ((simdLdSt1SingleWidth opcode size).bytes * 8)
          (simdLdSt1SingleLaneIdx q opcode sBit size)).truncate 64),
       BitVec.ofNat 64 (simdLdSt1SingleWidth opcode size).bytes) := by
  unfold st1SinglePostPayload simdLdSt1SingleWidth simdLdSt1SingleLaneIdx
  by_cases h0 : (opcode.extractLsb' 1 2 == 0#2) = true
  · simp only [h0, ↓reduceIte, MemWidth.bytes, encodeMemSizedPure, getSimdLane]
    congr 1; congr 1
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and,
      hi, decide_true, Bool.true_and]
    have h8 : i < 64 := by omega
    simp [h8, BitVec.getLsbD]; intro _; exact (show ∀ k < 8, Nat.testBit 255 k = true by decide) i hi
  · simp only [Bool.eq_false_iff.mpr h0, Bool.false_eq_true, ↓reduceIte]
    by_cases h1 : (opcode.extractLsb' 1 2 == 1#2) = true
    · simp only [h1, ↓reduceIte, MemWidth.bytes, encodeMemSizedPure, getSimdLane]
      congr 1; congr 1
      apply BitVec.eq_of_getLsbD_eq; intro i hi
      simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and,
        hi, decide_true, Bool.true_and]
      have h16 : i < 64 := by omega
      simp [h16, BitVec.getLsbD]; intro _; exact (show ∀ k < 16, Nat.testBit 65535 k = true by decide) i hi
    · simp only [Bool.eq_false_iff.mpr h1, Bool.false_eq_true, ↓reduceIte]
      by_cases h2 : (size.extractLsb' 0 1 == 0#1) = true
      · simp only [h2, ↓reduceIte, MemWidth.bytes, encodeMemSizedPure, getSimdLane]
        congr 1; congr 1
        apply BitVec.eq_of_getLsbD_eq; intro i hi
        simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and,
          hi, decide_true, Bool.true_and]
        have h32 : i < 64 := by omega
        simp [h32, BitVec.getLsbD]; intro _; exact (show ∀ k < 32, Nat.testBit 4294967295 k = true by decide) i hi
      · simp only [Bool.eq_false_iff.mpr h2, Bool.false_eq_true, ↓reduceIte, MemWidth.bytes,
          encodeMemSizedPure, getSimdLane]
        congr 1; congr 1
        apply BitVec.eq_of_getLsbD_eq; intro i hi
        simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and,
          hi, decide_true, Bool.true_and]
        simp [BitVec.getLsbD]; intro _; exact (show ∀ k < 64, Nat.testBit 18446744073709551615 k = true by decide) i hi

/-! ## 6. AdvSIMD Structure Load/Store Soundness Theorems -/

private theorem fnSimdMemStore_finish {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {inst : Instr} {rn : Reg} {postIdx : Bool} {rm : VReg} {stepBytes : Nat}
    {st st2 st' : FnLiftState} {wb? : Option (Reg × Nat)}
    {opsTail : List Op} {env env2 : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    {storeOp : Op} {newBs : List (BitVec 8)} {w : Nat}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .none } = true)
    (hsp : checkMemSPAligned inst rb = true)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase)
    (hslots2 : st2.slots = st.slots)
    (hpres02 : ∀ id, id < st.nextId →
      envGet env2 (toDeBruijn st2.nextId id) = envGet env (toDeBruijn st.nextId id))
    (hwb_ok2 : WbRel wb? (simdMemWb rb rn postIdx rm stepBytes) st2.nextId env2)
    (hlift_wb : applyWbOpt (st2.pushEffect storeOp) wb? = some st')
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (rb.readReg64 rn, newBs, pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
        applyAddrWritebackPure rb (simdMemWb rb rn postIdx rm stepBytes)))
    (hlen : newBs.length = w)
    (hwp2 : wpOps callees (allocaBaseOf lay rb0.sp) (storeOp :: opsTail) env2 P k)
    (hstep : ∀ Q, wpOpStep callees (allocaBaseOf lay rb0.sp) storeOp env2 Q
        (fun e' Q' => wpOps callees (allocaBaseOf lay rb0.sp) opsTail e' Q' k) →
      ∃ R, ((Q ⊢ ptsToUninit (rb.readReg64 rn) w ∗ R) ∨
          (∃ oldBs : List (BitVec 8), oldBs.length = w ∧ (Q ⊢ ptsTo (rb.readReg64 rn) .full oldBs ∗ R))) ∧
        wpOps callees (allocaBaseOf lay rb0.sp) opsTail env2 (ptsTo (rb.readReg64 rn) .full newBs ∗ R) k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  have hst'_meta := applyWbOpt_meta hlift_wb
  have hrel' := applyWbOpt_stateRel (fnStateRel_pushEffect hrel2 storeOp) hlift_wb hwb_ok2
  have hslots : st'.slots = st.slots := hst'_meta.2.2.trans hslots2
  have hfp : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
      framePrivateOwn pl lay rb0 env2 st'.nextId st.slots atomBase := by
    rw [hst'_meta.2.1]; dsimp only [FnLiftState.pushEffect]
    exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
  refine reaches_wpOp_step (n' := st'.nextId) hfp hwp2 fun Q hs => ?_
  obtain ⟨R, hpre, hnext⟩ := hstep Q hs
  refine step_fnStore_uninit_or_init hctx hatom_align hchk hsp heval hlen hpre ?_
  exact Reaches.conseq (Entails.of_eq (by rw [← hslots]; sep_perm)) (fun _ => Entails.rfl)
    (hcont env2 _ _ hrel' hnext)

private theorem fnSimdMemLoad_finish_wb {pl : LinkPlacement} {lay : FrameLayout}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st st3 : FnLiftState} {env : List Val}
    {rb : MachineRegs} {wb? : Option (Reg × Nat)} {wb : Option (Reg × BitVec 64)}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwb : applyWbOpt st wb? = some st3)
    (hwb_ok : WbRel wb? wb st.nextId env) :
    FnStateRel pl lay rb0 st3 env (applyAddrWritebackPure rb wb) atomBase ∧
    st3.revOps = st.revOps ∧ st3.nextId = st.nextId ∧ st3.slots = st.slots :=
  ⟨applyWbOpt_stateRel hrel hwb hwb_ok, applyWbOpt_meta hwb⟩

theorem liftFnInst_simdLdSt1Multi_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {isLoad q : Bool} {size : BitVec 2} {nregs : Nat} {rn : Reg}
    {postIdx : Bool} {rm vt : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdLdSt1Multi isLoad q size nregs rn postIdx rm vt, reloc := .none } = true)
    (hlift : liftFnSimdLdSt1Multi lay st isLoad q nregs rn postIdx rm vt = some st')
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
  have hsp : checkMemSPAligned (.simdLdSt1Multi isLoad q size nregs rn postIdx rm vt) rb = true :=
    fnStateRel_checkRegSPAligned hrel rn
  unfold liftFnSimdLdSt1Multi at hlift
  by_cases hn : (!(nregs == 1 || nregs == 2 || nregs == 3 || nregs == 4)) = true
  · simp [hn] at hlift
  · have hn_cases : nregs = 1 ∨ nregs = 2 ∨ nregs = 3 ∨ nregs = 4 := by
      simp only [Bool.not_eq_true', Bool.or_eq_false_iff, beq_eq_false_iff_ne] at hn
      by_cases h1 : nregs = 1; · exact .inl h1
      by_cases h2 : nregs = 2; · exact .inr (.inl h2)
      by_cases h3 : nregs = 3; · exact .inr (.inr (.inl h3))
      by_cases h4 : nregs = 4; · exact .inr (.inr (.inr h4))
      exact absurd ⟨⟨⟨h1, h2⟩, h3⟩, h4⟩ hn
    simp only [Bool.eq_false_iff.mpr hn, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hlift
    cases ha : liftFnSimdMemAddr lay st rn postIdx rm (nregs * (if q then 16 else 8)) with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha] at hlift
      have pr1 := liftFnSimdMemAddr_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha
      have hsz_eq : (SimdMemSize.ofQ q).bytes = if q then 16 else 8 := by cases q <;> rfl
      cases isLoad with
      | true =>
        simp only [↓reduceIte] at hlift
        let loadOp : Op := .loadVecN q nregs (toDeBruijn st1.nextId addrId)
        let st2 := (st1.pushCallOp loadOp nregs).2
        cases hwb : applyWbOpt st2 wb? with
        | none => simp [st2, loadOp, hwb] at hlift
        | some st3 =>
          simp only [st2, loadOp, hwb] at hlift
          have hst3_meta := applyWbOpt_meta hwb
          have hst'_meta : st'.revOps = st2.revOps ∧ st'.nextId = st2.nextId ∧ st'.slots = st2.slots := by
            rcases hn_cases with rfl | rfl | rfl | rfl <;>
              (simp only [FnLiftState.writeVreg, Option.some.injEq] at hlift; subst hlift; exact hst3_meta)
          have hst2_rev : st2.revOps = (loadOp :: pr1.delta) ++ st.revOps := by
            simp only [st2, FnLiftState.pushCallOp, pr1.revOps_eq, List.cons_append]
          have hdelta : delta = loadOp :: pr1.delta :=
            List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
          rw [hdelta] at hwp
          simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
            pr1.run env P (loadOp :: opsTail) k hrel hwp
          have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
            framePrivateOwn_mono_env hpres01 hrel.slots_wf
          have hsl1 : st1.slots = st.slots := pr1.slots_eq
          have hsl' : st'.slots = st.slots := hst'_meta.2.2.trans hsl1
          refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
          dsimp only [wpOpStep, loadOp] at hs
          rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
          rcases hs with ⟨dq, bs, R, hblen, hQ, hnext⟩
          let vals := decodeVecN q nregs bs
          have hvlen : vals.length = nregs := length_decodeVecN q nregs bs
          let env2 := vals.reverse ++ env1
          have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase :=
            fnStateRel_pushCallOp_vals hrel1 loadOp nregs vals hvlen
          have hpres12 : ∀ id, id < st1.nextId →
              envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
            fun id hid => envGet_append_left_lt vals.reverse env1 st1.nextId id (m := nregs) (by simp [hvlen]) hid
          have hwb_ok2 := wbRel_mono (Nat.le_add_right st1.nextId nregs) hpres12 hwb_ok1
          obtain ⟨hrel3, _, hn3, _⟩ := fnSimdMemLoad_finish_wb hrel2 hwb hwb_ok2
          have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
              framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase := by
            rw [hst'_meta.2.1, hsl']
            exact framePrivateOwn_mono_env hpres12 (by rw [← hsl1]; exact hrel1.slots_wf)
          have hhad : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.simdLdSt1Multi true q size nregs rn postIdx rm vt) rb =
              some (rb.readReg64 rn, nregs * (SimdMemSize.ofQ q).bytes) := rfl
          have hblen' : bs.length = nregs * (SimdMemSize.ofQ q).bytes := by rw [hsz_eq]; exact hblen
          have hdec := decodeVecN_eq_cons q bs
          have hstep_done : ∃ rb',
              evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (.simdLdSt1Multi true q size nregs rn postIdx rm vt) rb bs =
                some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') ∧
              FnStateRel pl lay rb0 st' env2 rb' atomBase := by
            have h2 : (vt + 1#5) + 1#5 = vt + 2#5 := by bv_omega
            have h3 : (vt + 2#5) + 1#5 = vt + 3#5 := by bv_omega
            have hld1 : simdLoadRegsPure (SimdMemSize.ofQ q) bs 1 0 vt rb =
                rb.writeVReg128 vt (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0) := rfl
            have hld2 : simdLoadRegsPure (SimdMemSize.ofQ q) bs 2 0 vt rb =
                (rb.writeVReg128 vt (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0)).writeVReg128
                  (vt + 1#5) (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes) := by
              simp only [simdLoadRegsPure, Nat.zero_add]
            have hld3 : simdLoadRegsPure (SimdMemSize.ofQ q) bs 3 0 vt rb =
                ((rb.writeVReg128 vt (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0)).writeVReg128
                  (vt + 1#5) (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes)).writeVReg128
                  (vt + 2#5) (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)) := by
              simp only [simdLoadRegsPure, Nat.zero_add, h2]
            have hld4 : simdLoadRegsPure (SimdMemSize.ofQ q) bs 4 0 vt rb =
                (((rb.writeVReg128 vt (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0)).writeVReg128
                  (vt + 1#5) (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes)).writeVReg128
                  (vt + 2#5) (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes))).writeVReg128
                  (vt + 3#5) (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)) := by
              simp only [simdLoadRegsPure, Nat.zero_add, h2, h3]
            rcases hn_cases with rfl | rfl | rfl | rfl
            · have hv0 : envGet env2 (toDeBruijn st3.nextId st1.nextId) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.1]; simp [toDeBruijn, envGet]
              have hrel' := fnWriteVreg_stateRel hrel3 (show st3.writeVreg vt st1.nextId = some st' from hlift)
                (by rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv0
              rw [writeVReg128_applyAddrWritebackPure_comm, applyAddrWritebackPure_simdMemWb] at hrel'
              refine ⟨_, ?_, hrel'⟩
              dsimp only [evalMemReadFinish?]
              rw [hld1, atomOff_add4, hsz_eq]
            · simp only [FnLiftState.writeVreg, Option.some.injEq] at hlift
              have hv0 : envGet env2 (toDeBruijn st3.nextId st1.nextId) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.1]; simp [toDeBruijn, envGet]
              have hv1 : envGet env2 (toDeBruijn st3.nextId (st1.nextId + 1)) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.1]; simp [toDeBruijn, envGet]
              let s1 := { st3 with vreg := st3.vreg.set (some st1.nextId) vt.toNat, dSaved := clearDSaved st3.dSaved vt }
              have hr1 := fnWriteVreg_stateRel hrel3 (show st3.writeVreg vt st1.nextId = some s1 from rfl)
                (by rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv0
              have hr2 := fnWriteVreg_stateRel hr1 (show s1.writeVreg (vt + 1#5) (st1.nextId + 1) = some st' from congrArg some hlift)
                (by dsimp only [s1]; rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv1
              rw [writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                  applyAddrWritebackPure_simdMemWb] at hr2
              refine ⟨_, ?_, hr2⟩
              dsimp only [evalMemReadFinish?]
              rw [hld2, atomOff_add4, hsz_eq]
            · simp only [FnLiftState.writeVreg, Option.some.injEq] at hlift
              have hv0 : envGet env2 (toDeBruijn st3.nextId st1.nextId) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.2.1]; simp [toDeBruijn, envGet]
              have hv1 : envGet env2 (toDeBruijn st3.nextId (st1.nextId + 1)) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.2.1]; simp [toDeBruijn, envGet]
              have hv2 : envGet env2 (toDeBruijn st3.nextId (st1.nextId + 2)) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.2.1]; simp [toDeBruijn, envGet]
              let s1 := { st3 with vreg := st3.vreg.set (some st1.nextId) vt.toNat, dSaved := clearDSaved st3.dSaved vt }
              let s2 := { s1 with vreg := s1.vreg.set (some (st1.nextId + 1)) (vt + 1#5).toNat, dSaved := clearDSaved s1.dSaved (vt + 1#5) }
              have hr1 := fnWriteVreg_stateRel hrel3 (show st3.writeVreg vt st1.nextId = some s1 from rfl)
                (by rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv0
              have hr2 := fnWriteVreg_stateRel hr1 (show s1.writeVreg (vt + 1#5) (st1.nextId + 1) = some s2 from rfl)
                (by dsimp only [s1]; rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv1
              have hr3 := fnWriteVreg_stateRel hr2 (show s2.writeVreg (vt + 2#5) (st1.nextId + 2) = some st' from congrArg some hlift)
                (by dsimp only [s2, s1]; rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv2
              rw [writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                  writeVReg128_applyAddrWritebackPure_comm, applyAddrWritebackPure_simdMemWb] at hr3
              refine ⟨_, ?_, hr3⟩
              dsimp only [evalMemReadFinish?]
              rw [hld3, atomOff_add4, hsz_eq]
            · simp only [FnLiftState.writeVreg, Option.some.injEq] at hlift
              have hv0 : envGet env2 (toDeBruijn st3.nextId st1.nextId) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.2.2]; simp [toDeBruijn, envGet]
              have hv1 : envGet env2 (toDeBruijn st3.nextId (st1.nextId + 1)) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.2.2]; simp [toDeBruijn, envGet]
              have hv2 : envGet env2 (toDeBruijn st3.nextId (st1.nextId + 2)) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.2.2]; simp [toDeBruijn, envGet]
              have hv3 : envGet env2 (toDeBruijn st3.nextId (st1.nextId + 3)) =
                  .v128 (decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)) := by
                rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp, env2, vals]
                rw [hdec.2.2.2]; simp [toDeBruijn, envGet]
              let s1 := { st3 with vreg := st3.vreg.set (some st1.nextId) vt.toNat, dSaved := clearDSaved st3.dSaved vt }
              let s2 := { s1 with vreg := s1.vreg.set (some (st1.nextId + 1)) (vt + 1#5).toNat, dSaved := clearDSaved s1.dSaved (vt + 1#5) }
              let s3 := { s2 with vreg := s2.vreg.set (some (st1.nextId + 2)) (vt + 2#5).toNat, dSaved := clearDSaved s2.dSaved (vt + 2#5) }
              have hr1 := fnWriteVreg_stateRel hrel3 (show st3.writeVreg vt st1.nextId = some s1 from rfl)
                (by rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv0
              have hr2 := fnWriteVreg_stateRel hr1 (show s1.writeVreg (vt + 1#5) (st1.nextId + 1) = some s2 from rfl)
                (by dsimp only [s1]; rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv1
              have hr3 := fnWriteVreg_stateRel hr2 (show s2.writeVreg (vt + 2#5) (st1.nextId + 2) = some s3 from rfl)
                (by dsimp only [s2, s1]; rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv2
              have hr4 := fnWriteVreg_stateRel hr3 (show s3.writeVreg (vt + 3#5) (st1.nextId + 3) = some st' from congrArg some hlift)
                (by dsimp only [s3, s2, s1]; rw [hn3]; dsimp only [st2, FnLiftState.pushCallOp]; omega) hv3
              rw [writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                  writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                  applyAddrWritebackPure_simdMemWb] at hr4
              refine ⟨_, ?_, hr4⟩
              dsimp only [evalMemReadFinish?]
              rw [hld4, atomOff_add4, hsz_eq]
          obtain ⟨rb', hfin, hrel'⟩ := hstep_done
          refine step_fnLdr_exact hctx hatom_align hchk hsp hhad hblen' hfin hQ ?_
          refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
            (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
          exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
            (hcont env2 _ rb' hrel' hnext)
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at hlift
        have hst1_run : ∀ (vIds : List Nat) (vs : List (BitVec 128)),
            (∀ env1, FnStateRel pl lay rb0 st1 env1 rb atomBase →
              envGetList env1 (vIds.map (toDeBruijn st1.nextId)) = vs.map Val.v128) →
            vs.length = nregs →
            encodeVecN q (vs.map Val.v128) = simdStoreRegsBytes (SimdMemSize.ofQ q) rb.readVReg128 nregs vt →
            applyWbOpt (st1.pushEffect (.storeVecN q (toDeBruijn st1.nextId addrId)
              (vIds.map (toDeBruijn st1.nextId)))) wb? = some st' →
            Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
          intro vIds vs hvals hvslen henc hwb_lift
          let storeOp : Op := .storeVecN q (toDeBruijn st1.nextId addrId) (vIds.map (toDeBruijn st1.nextId))
          have hst'_meta := applyWbOpt_meta hwb_lift
          have hst2_rev : (st1.pushEffect storeOp).revOps = (storeOp :: pr1.delta) ++ st.revOps := by
            simp only [FnLiftState.pushEffect, pr1.revOps_eq, List.cons_append]
          have hdelta : delta = storeOp :: pr1.delta :=
            List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
          rw [hdelta] at hwp
          simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
            pr1.run env P (storeOp :: opsTail) k hrel hwp
          have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.simdLdSt1Multi false q size nregs rn postIdx rm vt) rb =
              some (rb.readReg64 rn, simdStoreRegsBytes (SimdMemSize.ofQ q) rb.readVReg128 nregs vt,
                pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                applyAddrWritebackPure rb (simdMemWb rb rn postIdx rm (nregs * (if q then 16 else 8)))) := by
            simp [evalMemWrite?, applyAddrWritebackPure_simdMemWb, hsz_eq]
          refine fnSimdMemStore_finish hctx hatom_align hchk hsp hrel hrel1 pr1.slots_eq hpres01
            hwb_ok1 hwb_lift heval (length_simdStoreRegsBytes _ _ _ _) hwp1 ?_ hcont
          intro Q hs
          dsimp only [wpOpStep, storeOp] at hs
          rw [haddr_get1, hvals env1 hrel1, henc] at hs
          dsimp only [Val.as64] at hs
          rcases hs with ⟨R, hpre, hnext⟩
          have hlen_eq : (vIds.map (toDeBruijn st1.nextId)).length * (if q then 16 else 8) =
              nregs * (SimdMemSize.ofQ q).bytes := by
            have hvl : vIds.length = vs.length := by
              have h1 := congrArg List.length (hvals env1 hrel1)
              have h2 : ∀ (ls : List Nat), (envGetList env1 ls).length = ls.length := fun ls => by
                induction ls with | nil => rfl | cons _ _ ih => simp [envGetList, ih]
              rw [h2, List.length_map, List.length_map] at h1; exact h1
            rw [List.length_map, hvl, hvslen, hsz_eq]
          rw [hlen_eq] at hpre
          exact ⟨R, hpre, hnext⟩
        have hsb := simdStoreRegsBytes_eq_flatMap (SimdMemSize.ofQ q) rb.readVReg128 vt
        rcases hn_cases with rfl | rfl | rfl | rfl
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some v0 =>
            simp only [hv0] at hlift
            exact hst1_run [v0] [rb.readVReg128 vt]
              (fun env1 hrel1 => by simp [envGetList, (hrel1.vreg_ok vt v0 hv0).2])
              rfl (by rw [encodeVecN_eq_append, hsb.1]) hlift
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some v0 =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some v1 =>
              simp only [hv0, hv1] at hlift
              exact hst1_run [v0, v1] [rb.readVReg128 vt, rb.readVReg128 (vt + 1#5)]
                (fun env1 hrel1 => by
                  simp [envGetList, (hrel1.vreg_ok vt v0 hv0).2, (hrel1.vreg_ok (vt + 1#5) v1 hv1).2])
                rfl (by rw [encodeVecN_eq_append, hsb.2.1]) hlift
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some v0 =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some v1 =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some v2 =>
                simp only [hv0, hv1, hv2] at hlift
                exact hst1_run [v0, v1, v2]
                  [rb.readVReg128 vt, rb.readVReg128 (vt + 1#5), rb.readVReg128 (vt + 2#5)]
                  (fun env1 hrel1 => by
                    simp [envGetList, (hrel1.vreg_ok vt v0 hv0).2, (hrel1.vreg_ok (vt + 1#5) v1 hv1).2,
                      (hrel1.vreg_ok (vt + 2#5) v2 hv2).2])
                  rfl (by rw [encodeVecN_eq_append, hsb.2.2.1]) hlift
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some v0 =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some v1 =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some v2 =>
                cases hv3 : st1.readVreg (vt + 3#5) with
                | none => simp [hv0, hv1, hv2, hv3] at hlift
                | some v3 =>
                  simp only [hv0, hv1, hv2, hv3] at hlift
                  exact hst1_run [v0, v1, v2, v3]
                    [rb.readVReg128 vt, rb.readVReg128 (vt + 1#5), rb.readVReg128 (vt + 2#5), rb.readVReg128 (vt + 3#5)]
                    (fun env1 hrel1 => by
                      simp [envGetList, (hrel1.vreg_ok vt v0 hv0).2, (hrel1.vreg_ok (vt + 1#5) v1 hv1).2,
                        (hrel1.vreg_ok (vt + 2#5) v2 hv2).2, (hrel1.vreg_ok (vt + 3#5) v3 hv3).2])
                    rfl (by rw [encodeVecN_eq_append, hsb.2.2.2]) hlift

private theorem envGetList_map_toDeBruijn_of_eq (env : List Val) (n : Nat) :
    ∀ (ids : List Nat) (vals : List Val),
      ids.map (fun id => envGet env (toDeBruijn n id)) = vals →
      envGetList env (ids.map (toDeBruijn n)) = vals
  | [], [], _ => rfl
  | _ :: _, [], h => by simp at h
  | [], _ :: _, h => by simp at h
  | x :: xs, y :: ys, h => by
    simp only [List.map, List.cons.injEq] at h
    simp only [List.map, envGetList, h.1, envGetList_map_toDeBruijn_of_eq env n xs ys h.2]

private theorem fnEmitMany_step {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st : FnLiftState} {env : List Val}
    {rb : MachineRegs} {P : SepProp} {k : List Val → SepProp → Prop}
    {op : PureOp} {ids : List Nat} {vals : List Val} {v : Val} {opsTail : List Op}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (.pure op (ids.map (toDeBruijn st.nextId)) :: opsTail) env P k)
    (hvals : ids.map (fun id => envGet env (toDeBruijn st.nextId id)) = vals)
    (heval : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) op vals = v) :
    FnStateRel pl lay rb0 (emitMany st op ids).2 (v :: env) rb atomBase ∧
    (∀ id, id < st.nextId →
      envGet (v :: env) (toDeBruijn (emitMany st op ids).2.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
    envGet (v :: env) (toDeBruijn (emitMany st op ids).2.nextId (emitMany st op ids).1) = v ∧
    wpOps callees (allocaBaseOf lay rb0.sp) opsTail (v :: env) P k := by
  have hwp' := wpOps_pure_inv hwp
  rw [envGetList_map_toDeBruijn_of_eq env st.nextId ids vals hvals, heval] at hwp'
  exact ⟨fnStateRel_pushOp hrel _ v,
    fun id hlt => envGet_cons_succ v env st.nextId id hlt,
    envGet_cons_zero v env st.nextId, hwp'⟩

theorem liftFnInst_simdLdStMulti_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {isLoad q : Bool} {size : BitVec 2} {selem : Nat} {rn : Reg}
    {postIdx : Bool} {rm vt : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdLdStMulti isLoad q size selem rn postIdx rm vt, reloc := .none } = true)
    (hlift : liftFnSimdLdStMulti lay st isLoad q size selem rn postIdx rm vt = some st')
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
  have hsp : checkMemSPAligned (.simdLdStMulti isLoad q size selem rn postIdx rm vt) rb = true :=
    fnStateRel_checkRegSPAligned hrel rn
  unfold liftFnSimdLdStMulti at hlift
  by_cases hbad : ((size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4)) = true
  · simp only [hbad, ↓reduceIte] at hlift; cases hlift
  · have hbadf : ((size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4)) = false :=
      Bool.eq_false_iff.mpr hbad
    have hselem : selem = 2 ∨ selem = 3 ∨ selem = 4 := by
      simp only [Bool.or_eq_false_iff, Bool.not_eq_false', Bool.or_eq_true, beq_iff_eq] at hbadf
      rcases hbadf.2 with (h | h) | h
      · exact .inl h
      · exact .inr (.inl h)
      · exact .inr (.inr h)
    simp only [hbadf, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hlift
    cases ha : liftFnSimdMemAddr lay st rn postIdx rm (selem * (if q then 16 else 8)) with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha] at hlift
      have pr1 := liftFnSimdMemAddr_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha
      have hsz_eq : (SimdMemSize.ofQ q).bytes = if q then 16 else 8 := by cases q <;> rfl
      cases isLoad with
      | true =>
        simp only [↓reduceIte] at hlift
        have hhad : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.simdLdStMulti true q size selem rn postIdx rm vt) rb =
            some (rb.readReg64 rn, selem * (SimdMemSize.ofQ q).bytes) := by
          simp only [evalMemReadAddr?, hbadf, Bool.false_eq_true, ↓reduceIte]
        rcases hselem with rfl | rfl | rfl
        · let loadOp : Op := .loadVecN q 2 (toDeBruijn st1.nextId addrId)
          let st2 := (st1.pushCallOp loadOp 2).2
          let rawIds := [st1.nextId, st1.nextId + 1]
          let s0 := (emitMany st2 (.simdDeinterleave q size 2 0) rawIds).2
          let s1 := (emitMany s0 (.simdDeinterleave q size 2 1) rawIds).2
          let op0 : Op := .pure (.simdDeinterleave q size 2 0) (rawIds.map (toDeBruijn st2.nextId))
          let op1 : Op := .pure (.simdDeinterleave q size 2 1) (rawIds.map (toDeBruijn s0.nextId))
          simp only [FnLiftState.pushCallOp] at hlift
          cases hwb : applyWbOpt s1 wb? with
          | none => simp only [s1, s0, rawIds, st2, loadOp, FnLiftState.pushCallOp] at hwb; simp [hwb] at hlift
          | some st4 =>
            have hwb' : applyWbOpt
                (emitMany (emitMany (st1.pushCallOp loadOp 2).2 (.simdDeinterleave q size 2 0) rawIds).2
                  (.simdDeinterleave q size 2 1) rawIds).2 wb? = some st4 := hwb
            simp only [FnLiftState.pushCallOp, rawIds, loadOp] at hwb'
            simp only [hwb', FnLiftState.writeVreg, Option.some.injEq] at hlift
            have hst4_meta := applyWbOpt_meta hwb
            have hst'_rev : st'.revOps = (op1 :: op0 :: loadOp :: pr1.delta) ++ st.revOps := by
              rw [← hlift]; dsimp only
              rw [hst4_meta.1]
              simp only [s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp,
                pr1.revOps_eq, List.cons_append, op1, op0]
            have hdelta : delta = op1 :: op0 :: loadOp :: pr1.delta :=
              List.append_cancel_right (hrev.symm.trans hst'_rev)
            rw [hdelta] at hwp
            simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
            obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
              pr1.run env P (loadOp :: op0 :: op1 :: opsTail) k hrel hwp
            have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
              framePrivateOwn_mono_env hpres01 hrel.slots_wf
            refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
            dsimp only [wpOpStep, loadOp] at hs
            rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
            rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
            let c0 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0
            let c1 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes
            have hdec := (decodeVecN_eq_cons q bs).2.1
            let env2 := (decodeVecN q 2 bs).reverse ++ env1
            have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase :=
              fnStateRel_pushCallOp_vals hrel1 loadOp 2 (decodeVecN q 2 bs) (length_decodeVecN q 2 bs)
            have hpres12 : ∀ id, id < st1.nextId →
                envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
              fun id hid => envGet_append_left_lt _ env1 st1.nextId id (m := 2) (by simp [length_decodeVecN]) hid
            have hraw2 : rawIds.map (fun id => envGet env2 (toDeBruijn st2.nextId id)) = [.v128 c0, .v128 c1] := by
              dsimp only [rawIds, st2, FnLiftState.pushCallOp, env2]; rw [hdec]
              simp [toDeBruijn, envGet, c0, c1]
            let d0 := simdDeinterleaveReg q size 2 0 c0 c1 0#128 0#128
            let d1 := simdDeinterleaveReg q size 2 1 c0 c1 0#128 0#128
            obtain ⟨hrel_s0, hpres20, hd0_get0, hwp3⟩ :=
              fnEmitMany_step hrel2 hwp2 hraw2 (v := .v128 d0) rfl
            have hraw3 : rawIds.map (fun id => envGet (.v128 d0 :: env2) (toDeBruijn s0.nextId id)) =
                [.v128 c0, .v128 c1] := by
              rw [← hraw2]
              refine List.map_congr_left fun id hid => hpres20 id (by
                simp only [rawIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                dsimp only [st2, FnLiftState.pushCallOp]; omega)
            obtain ⟨hrel_s1, hpres01', hd1_get1, hwp4⟩ :=
              fnEmitMany_step hrel_s0 hwp3 hraw3 (v := .v128 d1) rfl
            let env4 := Val.v128 d1 :: Val.v128 d0 :: env2
            have hpres14 : ∀ id, id < st1.nextId →
                envGet env4 (toDeBruijn s1.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
              rw [hpres01' id (by dsimp only [s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega),
                  hpres20 id (by dsimp only [st2, FnLiftState.pushCallOp]; omega), hpres12 id hid]
            have hwb_ok4 := wbRel_mono (by dsimp only [s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega)
              hpres14 hwb_ok1
            obtain ⟨hrel4, _, hn4, hsl4⟩ := fnSimdMemLoad_finish_wb hrel_s1 hwb hwb_ok4
            have hd0_get1 : envGet env4 (toDeBruijn st4.nextId (emitMany st2 (.simdDeinterleave q size 2 0) rawIds).1) = .v128 d0 := by
              rw [hn4, hpres01' _ (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hd0_get0]
            have hd1_get1' : envGet env4 (toDeBruijn st4.nextId (emitMany s0 (.simdDeinterleave q size 2 1) rawIds).1) = .v128 d1 := by
              rw [hn4]; exact hd1_get1
            let t1 := { st4 with vreg := st4.vreg.set (some (emitMany st2 (.simdDeinterleave q size 2 0) rawIds).1) vt.toNat,
                                 dSaved := clearDSaved st4.dSaved vt }
            have hr1 := fnWriteVreg_stateRel hrel4 (show st4.writeVreg vt _ = some t1 from rfl)
              (by rw [hn4]; dsimp only [s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd0_get1
            have hr2 := fnWriteVreg_stateRel hr1 (show t1.writeVreg (vt + 1#5) _ = some st' from congrArg some hlift)
              (by dsimp only [t1]; rw [hn4]; dsimp only [s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd1_get1'
            rw [writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                applyAddrWritebackPure_simdMemWb] at hr2
            have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (.simdLdStMulti true q size 2 rn postIdx rm vt) rb bs =
                some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                  if postIdx then
                    ((rb.writeVReg128 vt d0).writeVReg128 (vt + 1#5) d1).writeReg64 rn
                      (rb.readReg64 rn + if rm == 31#5 then BitVec.ofNat 64 (2 * (if q then 16 else 8)) else rb.readReg64 (Reg.fromZRBits rm))
                  else (rb.writeVReg128 vt d0).writeVReg128 (vt + 1#5) d1) := by
              unfold evalMemReadFinish?
              simp only [hbadf, Bool.false_eq_true, ↓reduceIte,
                show ¬(2 ≥ 3) by decide, show ¬(2 ≥ 4) by decide, atomOff_add4]
              rw [← hsz_eq]
            have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env4 st'.nextId st'.slots atomBase := by
              rw [← hlift]; dsimp only [t1]; rw [hn4, hsl4]
              have hs1_sl : s1.slots = st.slots := pr1.slots_eq
              rw [hs1_sl]
              exact framePrivateOwn_mono_env hpres14 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
            refine step_fnLdr_exact hctx hatom_align hchk hsp hhad (by rw [hsz_eq]; exact hblen) hfin hQ ?_
            refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
              (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
            exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
              (hcont env4 _ _ hr2 hwp4)
        · let loadOp : Op := .loadVecN q 3 (toDeBruijn st1.nextId addrId)
          let st2 := (st1.pushCallOp loadOp 3).2
          let rawIds := [st1.nextId, st1.nextId + 1, st1.nextId + 2]
          let s0 := (emitMany st2 (.simdDeinterleave q size 3 0) rawIds).2
          let s1 := (emitMany s0 (.simdDeinterleave q size 3 1) rawIds).2
          let s2 := (emitMany s1 (.simdDeinterleave q size 3 2) rawIds).2
          let op0 : Op := .pure (.simdDeinterleave q size 3 0) (rawIds.map (toDeBruijn st2.nextId))
          let op1 : Op := .pure (.simdDeinterleave q size 3 1) (rawIds.map (toDeBruijn s0.nextId))
          let op2 : Op := .pure (.simdDeinterleave q size 3 2) (rawIds.map (toDeBruijn s1.nextId))
          simp only [FnLiftState.pushCallOp] at hlift
          cases hwb : applyWbOpt s2 wb? with
          | none => simp only [s2, s1, s0, rawIds, st2, loadOp, FnLiftState.pushCallOp] at hwb; simp [hwb] at hlift
          | some st4 =>
            have hwb' : applyWbOpt
                (emitMany (emitMany (emitMany (st1.pushCallOp loadOp 3).2 (.simdDeinterleave q size 3 0) rawIds).2
                  (.simdDeinterleave q size 3 1) rawIds).2 (.simdDeinterleave q size 3 2) rawIds).2 wb? = some st4 := hwb
            simp only [FnLiftState.pushCallOp, rawIds, loadOp] at hwb'
            simp only [hwb', FnLiftState.writeVreg, Option.some.injEq] at hlift
            have hst4_meta := applyWbOpt_meta hwb
            have hst'_rev : st'.revOps = (op2 :: op1 :: op0 :: loadOp :: pr1.delta) ++ st.revOps := by
              rw [← hlift]; dsimp only
              rw [hst4_meta.1]
              simp only [s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp,
                pr1.revOps_eq, List.cons_append, op2, op1, op0]
            have hdelta : delta = op2 :: op1 :: op0 :: loadOp :: pr1.delta :=
              List.append_cancel_right (hrev.symm.trans hst'_rev)
            rw [hdelta] at hwp
            simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
            obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
              pr1.run env P (loadOp :: op0 :: op1 :: op2 :: opsTail) k hrel hwp
            have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
              framePrivateOwn_mono_env hpres01 hrel.slots_wf
            refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
            dsimp only [wpOpStep, loadOp] at hs
            rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
            rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
            let c0 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0
            let c1 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes
            let c2 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)
            have hdec := (decodeVecN_eq_cons q bs).2.2.1
            let env2 := (decodeVecN q 3 bs).reverse ++ env1
            have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase :=
              fnStateRel_pushCallOp_vals hrel1 loadOp 3 (decodeVecN q 3 bs) (length_decodeVecN q 3 bs)
            have hpres12 : ∀ id, id < st1.nextId →
                envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
              fun id hid => envGet_append_left_lt _ env1 st1.nextId id (m := 3) (by simp [length_decodeVecN]) hid
            have hraw2 : rawIds.map (fun id => envGet env2 (toDeBruijn st2.nextId id)) = [.v128 c0, .v128 c1, .v128 c2] := by
              dsimp only [rawIds, st2, FnLiftState.pushCallOp, env2]; rw [hdec]
              simp [toDeBruijn, envGet, c0, c1, c2]
            let d0 := simdDeinterleaveReg q size 3 0 c0 c1 c2 0#128
            let d1 := simdDeinterleaveReg q size 3 1 c0 c1 c2 0#128
            let d2 := simdDeinterleaveReg q size 3 2 c0 c1 c2 0#128
            obtain ⟨hrel_s0, hpres20, hd0_get0, hwp3⟩ :=
              fnEmitMany_step hrel2 hwp2 hraw2 (v := .v128 d0) rfl
            have hraw3 : rawIds.map (fun id => envGet (.v128 d0 :: env2) (toDeBruijn s0.nextId id)) =
                [.v128 c0, .v128 c1, .v128 c2] := by
              rw [← hraw2]; refine List.map_congr_left fun id hid => hpres20 id (by
                simp only [rawIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                dsimp only [st2, FnLiftState.pushCallOp]; omega)
            obtain ⟨hrel_s1, hpres01', hd1_get1, hwp4⟩ :=
              fnEmitMany_step hrel_s0 hwp3 hraw3 (v := .v128 d1) rfl
            have hraw4 : rawIds.map (fun id => envGet (.v128 d1 :: .v128 d0 :: env2) (toDeBruijn s1.nextId id)) =
                [.v128 c0, .v128 c1, .v128 c2] := by
              rw [← hraw3]; refine List.map_congr_left fun id hid => hpres01' id (by
                simp only [rawIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                dsimp only [s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega)
            obtain ⟨hrel_s2, hpres12', hd2_get2, hwp5⟩ :=
              fnEmitMany_step hrel_s1 hwp4 hraw4 (v := .v128 d2) rfl
            let env5 := Val.v128 d2 :: Val.v128 d1 :: Val.v128 d0 :: env2
            have hpres15 : ∀ id, id < st1.nextId →
                envGet env5 (toDeBruijn s2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
              rw [hpres12' id (by dsimp only [s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega),
                  hpres01' id (by dsimp only [s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega),
                  hpres20 id (by dsimp only [st2, FnLiftState.pushCallOp]; omega), hpres12 id hid]
            have hwb_ok5 := wbRel_mono (by dsimp only [s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega)
              hpres15 hwb_ok1
            obtain ⟨hrel4, _, hn4, hsl4⟩ := fnSimdMemLoad_finish_wb hrel_s2 hwb hwb_ok5
            have hd0_g : envGet env5 (toDeBruijn st4.nextId (emitMany st2 (.simdDeinterleave q size 3 0) rawIds).1) = .v128 d0 := by
              rw [hn4, hpres12' _ (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega),
                  hpres01' _ (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hd0_get0]
            have hd1_g : envGet env5 (toDeBruijn st4.nextId (emitMany s0 (.simdDeinterleave q size 3 1) rawIds).1) = .v128 d1 := by
              rw [hn4, hpres12' _ (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega), hd1_get1]
            have hd2_g : envGet env5 (toDeBruijn st4.nextId (emitMany s1 (.simdDeinterleave q size 3 2) rawIds).1) = .v128 d2 := by
              rw [hn4]; exact hd2_get2
            let t1 := { st4 with vreg := st4.vreg.set (some (emitMany st2 (.simdDeinterleave q size 3 0) rawIds).1) vt.toNat,
                                 dSaved := clearDSaved st4.dSaved vt }
            let t2 := { t1 with vreg := t1.vreg.set (some (emitMany s0 (.simdDeinterleave q size 3 1) rawIds).1) (vt + 1#5).toNat,
                                dSaved := clearDSaved t1.dSaved (vt + 1#5) }
            have hr1 := fnWriteVreg_stateRel hrel4 (show st4.writeVreg vt _ = some t1 from rfl)
              (by rw [hn4]; dsimp only [s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd0_g
            have hr2 := fnWriteVreg_stateRel hr1 (show t1.writeVreg (vt + 1#5) _ = some t2 from rfl)
              (by dsimp only [t1]; rw [hn4]; dsimp only [s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd1_g
            have hr3 := fnWriteVreg_stateRel hr2 (show t2.writeVreg (vt + 2#5) _ = some st' from congrArg some hlift)
              (by dsimp only [t2, t1]; rw [hn4]; dsimp only [s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd2_g
            rw [writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                writeVReg128_applyAddrWritebackPure_comm, applyAddrWritebackPure_simdMemWb] at hr3
            have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (.simdLdStMulti true q size 3 rn postIdx rm vt) rb bs =
                some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                  if postIdx then
                    (((rb.writeVReg128 vt d0).writeVReg128 (vt + 1#5) d1).writeVReg128 (vt + 2#5) d2).writeReg64 rn
                      (rb.readReg64 rn + if rm == 31#5 then BitVec.ofNat 64 (3 * (if q then 16 else 8)) else rb.readReg64 (Reg.fromZRBits rm))
                  else ((rb.writeVReg128 vt d0).writeVReg128 (vt + 1#5) d1).writeVReg128 (vt + 2#5) d2) := by
              unfold evalMemReadFinish?
              simp only [hbadf, Bool.false_eq_true, ↓reduceIte,
                show (3 ≥ 3) by decide, show ¬(3 ≥ 4) by decide, atomOff_add4]
              rw [← hsz_eq]
            have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env5 st'.nextId st'.slots atomBase := by
              rw [← hlift]; dsimp only [t2, t1]; rw [hn4, hsl4]
              have hs2_sl : s2.slots = st.slots := pr1.slots_eq
              rw [hs2_sl]
              exact framePrivateOwn_mono_env hpres15 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
            refine step_fnLdr_exact hctx hatom_align hchk hsp hhad (by rw [hsz_eq]; exact hblen) hfin hQ ?_
            refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
              (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
            exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
              (hcont env5 _ _ hr3 hwp5)
        · let loadOp : Op := .loadVecN q 4 (toDeBruijn st1.nextId addrId)
          let st2 := (st1.pushCallOp loadOp 4).2
          let rawIds := [st1.nextId, st1.nextId + 1, st1.nextId + 2, st1.nextId + 3]
          let s0 := (emitMany st2 (.simdDeinterleave q size 4 0) rawIds).2
          let s1 := (emitMany s0 (.simdDeinterleave q size 4 1) rawIds).2
          let s2 := (emitMany s1 (.simdDeinterleave q size 4 2) rawIds).2
          let s3 := (emitMany s2 (.simdDeinterleave q size 4 3) rawIds).2
          let op0 : Op := .pure (.simdDeinterleave q size 4 0) (rawIds.map (toDeBruijn st2.nextId))
          let op1 : Op := .pure (.simdDeinterleave q size 4 1) (rawIds.map (toDeBruijn s0.nextId))
          let op2 : Op := .pure (.simdDeinterleave q size 4 2) (rawIds.map (toDeBruijn s1.nextId))
          let op3 : Op := .pure (.simdDeinterleave q size 4 3) (rawIds.map (toDeBruijn s2.nextId))
          simp only [FnLiftState.pushCallOp] at hlift
          cases hwb : applyWbOpt s3 wb? with
          | none => simp only [s3, s2, s1, s0, rawIds, st2, loadOp, FnLiftState.pushCallOp] at hwb; simp [hwb] at hlift
          | some st4 =>
            have hwb' : applyWbOpt
                (emitMany (emitMany (emitMany (emitMany (st1.pushCallOp loadOp 4).2 (.simdDeinterleave q size 4 0) rawIds).2
                  (.simdDeinterleave q size 4 1) rawIds).2 (.simdDeinterleave q size 4 2) rawIds).2
                  (.simdDeinterleave q size 4 3) rawIds).2 wb? = some st4 := hwb
            simp only [FnLiftState.pushCallOp, rawIds, loadOp] at hwb'
            simp only [hwb', FnLiftState.writeVreg, Option.some.injEq] at hlift
            have hst4_meta := applyWbOpt_meta hwb
            have hst'_rev : st'.revOps = (op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta) ++ st.revOps := by
              rw [← hlift]; dsimp only
              rw [hst4_meta.1]
              simp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp,
                pr1.revOps_eq, List.cons_append, op3, op2, op1, op0]
            have hdelta : delta = op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta :=
              List.append_cancel_right (hrev.symm.trans hst'_rev)
            rw [hdelta] at hwp
            simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
            obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
              pr1.run env P (loadOp :: op0 :: op1 :: op2 :: op3 :: opsTail) k hrel hwp
            have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
              framePrivateOwn_mono_env hpres01 hrel.slots_wf
            refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
            dsimp only [wpOpStep, loadOp] at hs
            rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
            rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
            let c0 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0
            let c1 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes
            let c2 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)
            let c3 := decodeSimdSizedPure (SimdMemSize.ofQ q) bs ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)
            have hdec := (decodeVecN_eq_cons q bs).2.2.2
            let env2 := (decodeVecN q 4 bs).reverse ++ env1
            have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase :=
              fnStateRel_pushCallOp_vals hrel1 loadOp 4 (decodeVecN q 4 bs) (length_decodeVecN q 4 bs)
            have hpres12 : ∀ id, id < st1.nextId →
                envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
              fun id hid => envGet_append_left_lt _ env1 st1.nextId id (m := 4) (by simp [length_decodeVecN]) hid
            have hraw2 : rawIds.map (fun id => envGet env2 (toDeBruijn st2.nextId id)) =
                [.v128 c0, .v128 c1, .v128 c2, .v128 c3] := by
              dsimp only [rawIds, st2, FnLiftState.pushCallOp, env2]; rw [hdec]
              simp [toDeBruijn, envGet, c0, c1, c2, c3]
            let d0 := simdDeinterleaveReg q size 4 0 c0 c1 c2 c3
            let d1 := simdDeinterleaveReg q size 4 1 c0 c1 c2 c3
            let d2 := simdDeinterleaveReg q size 4 2 c0 c1 c2 c3
            let d3 := simdDeinterleaveReg q size 4 3 c0 c1 c2 c3
            obtain ⟨hrel_s0, hpres20, hd0_get0, hwp3⟩ :=
              fnEmitMany_step hrel2 hwp2 hraw2 (v := .v128 d0) rfl
            have hraw3 : rawIds.map (fun id => envGet (.v128 d0 :: env2) (toDeBruijn s0.nextId id)) =
                [.v128 c0, .v128 c1, .v128 c2, .v128 c3] := by
              rw [← hraw2]; refine List.map_congr_left fun id hid => hpres20 id (by
                simp only [rawIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                dsimp only [st2, FnLiftState.pushCallOp]; omega)
            obtain ⟨hrel_s1, hpres01', hd1_get1, hwp4⟩ :=
              fnEmitMany_step hrel_s0 hwp3 hraw3 (v := .v128 d1) rfl
            have hraw4 : rawIds.map (fun id => envGet (.v128 d1 :: .v128 d0 :: env2) (toDeBruijn s1.nextId id)) =
                [.v128 c0, .v128 c1, .v128 c2, .v128 c3] := by
              rw [← hraw3]; refine List.map_congr_left fun id hid => hpres01' id (by
                simp only [rawIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                dsimp only [s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega)
            obtain ⟨hrel_s2, hpres12', hd2_get2, hwp5⟩ :=
              fnEmitMany_step hrel_s1 hwp4 hraw4 (v := .v128 d2) rfl
            have hraw5 : rawIds.map (fun id => envGet (.v128 d2 :: .v128 d1 :: .v128 d0 :: env2) (toDeBruijn s2.nextId id)) =
                [.v128 c0, .v128 c1, .v128 c2, .v128 c3] := by
              rw [← hraw4]; refine List.map_congr_left fun id hid => hpres12' id (by
                simp only [rawIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                dsimp only [s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega)
            obtain ⟨hrel_s3, hpres23', hd3_get3, hwp6⟩ :=
              fnEmitMany_step hrel_s2 hwp5 hraw5 (v := .v128 d3) rfl
            let env6 := Val.v128 d3 :: Val.v128 d2 :: Val.v128 d1 :: Val.v128 d0 :: env2
            have hpres16 : ∀ id, id < st1.nextId →
                envGet env6 (toDeBruijn s3.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
              rw [hpres23' id (by dsimp only [s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega),
                  hpres12' id (by dsimp only [s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega),
                  hpres01' id (by dsimp only [s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega),
                  hpres20 id (by dsimp only [st2, FnLiftState.pushCallOp]; omega), hpres12 id hid]
            have hwb_ok6 := wbRel_mono (by dsimp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega)
              hpres16 hwb_ok1
            obtain ⟨hrel4, _, hn4, hsl4⟩ := fnSimdMemLoad_finish_wb hrel_s3 hwb hwb_ok6
            have hd0_g : envGet env6 (toDeBruijn st4.nextId (emitMany st2 (.simdDeinterleave q size 4 0) rawIds).1) = .v128 d0 := by
              rw [hn4, hpres23' _ (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega),
                  hpres12' _ (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega),
                  hpres01' _ (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hd0_get0]
            have hd1_g : envGet env6 (toDeBruijn st4.nextId (emitMany s0 (.simdDeinterleave q size 4 1) rawIds).1) = .v128 d1 := by
              rw [hn4, hpres23' _ (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega),
                  hpres12' _ (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega), hd1_get1]
            have hd2_g : envGet env6 (toDeBruijn st4.nextId (emitMany s1 (.simdDeinterleave q size 4 2) rawIds).1) = .v128 d2 := by
              rw [hn4, hpres23' _ (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega), hd2_get2]
            have hd3_g : envGet env6 (toDeBruijn st4.nextId (emitMany s2 (.simdDeinterleave q size 4 3) rawIds).1) = .v128 d3 := by
              rw [hn4]; exact hd3_get3
            let t1 := { st4 with vreg := st4.vreg.set (some (emitMany st2 (.simdDeinterleave q size 4 0) rawIds).1) vt.toNat,
                                 dSaved := clearDSaved st4.dSaved vt }
            let t2 := { t1 with vreg := t1.vreg.set (some (emitMany s0 (.simdDeinterleave q size 4 1) rawIds).1) (vt + 1#5).toNat,
                                dSaved := clearDSaved t1.dSaved (vt + 1#5) }
            let t3 := { t2 with vreg := t2.vreg.set (some (emitMany s1 (.simdDeinterleave q size 4 2) rawIds).1) (vt + 2#5).toNat,
                                dSaved := clearDSaved t2.dSaved (vt + 2#5) }
            have hr1 := fnWriteVreg_stateRel hrel4 (show st4.writeVreg vt _ = some t1 from rfl)
              (by rw [hn4]; dsimp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd0_g
            have hr2 := fnWriteVreg_stateRel hr1 (show t1.writeVreg (vt + 1#5) _ = some t2 from rfl)
              (by dsimp only [t1]; rw [hn4]; dsimp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd1_g
            have hr3 := fnWriteVreg_stateRel hr2 (show t2.writeVreg (vt + 2#5) _ = some t3 from rfl)
              (by dsimp only [t2, t1]; rw [hn4]; dsimp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd2_g
            have hr4 := fnWriteVreg_stateRel hr3 (show t3.writeVreg (vt + 3#5) _ = some st' from congrArg some hlift)
              (by dsimp only [t3, t2, t1]; rw [hn4]; dsimp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]; omega) hd3_g
            rw [writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
                applyAddrWritebackPure_simdMemWb] at hr4
            have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (.simdLdStMulti true q size 4 rn postIdx rm vt) rb bs =
                some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                  if postIdx then
                    ((((rb.writeVReg128 vt d0).writeVReg128 (vt + 1#5) d1).writeVReg128 (vt + 2#5) d2).writeVReg128 (vt + 3#5) d3).writeReg64 rn
                      (rb.readReg64 rn + if rm == 31#5 then BitVec.ofNat 64 (4 * (if q then 16 else 8)) else rb.readReg64 (Reg.fromZRBits rm))
                  else (((rb.writeVReg128 vt d0).writeVReg128 (vt + 1#5) d1).writeVReg128 (vt + 2#5) d2).writeVReg128 (vt + 3#5) d3) := by
              unfold evalMemReadFinish?
              simp only [hbadf, Bool.false_eq_true, ↓reduceIte,
                show (4 ≥ 3) by decide, show (4 ≥ 4) by decide, atomOff_add4]
              rw [← hsz_eq]
            have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env6 st'.nextId st'.slots atomBase := by
              rw [← hlift]; dsimp only [t3, t2, t1]; rw [hn4, hsl4]
              have hs3_sl : s3.slots = st.slots := pr1.slots_eq
              rw [hs3_sl]
              exact framePrivateOwn_mono_env hpres16 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
            refine step_fnLdr_exact hctx hatom_align hchk hsp hhad (by rw [hsz_eq]; exact hblen) hfin hQ ?_
            refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
              (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
            exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
              (hcont env6 _ _ hr4 hwp6)
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at hlift
        have hsb := simdStoreRegsBytes_eq_flatMap (SimdMemSize.ofQ q)
          (simdInterleaveChunk q size selem vt rb.readVReg128) vt
        have hchunk := fun (k : Nat) (hk : k < 32) =>
          evalSimdInterleaveVal_eq_chunk q size selem k hselem hk vt rb.readVReg128
        rcases hselem with rfl | rfl | rfl
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some v0 =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some v1 =>
              simp only [hv0, hv1] at hlift
              let vIds := [v0, v1]
              let s0 := (emitMany st1 (.simdInterleave q size 2 0) vIds).2
              let s1 := (emitMany s0 (.simdInterleave q size 2 1) vIds).2
              let c0Id := (emitMany st1 (.simdInterleave q size 2 0) vIds).1
              let c1Id := (emitMany s0 (.simdInterleave q size 2 1) vIds).1
              let op0 : Op := .pure (.simdInterleave q size 2 0) (vIds.map (toDeBruijn st1.nextId))
              let op1 : Op := .pure (.simdInterleave q size 2 1) (vIds.map (toDeBruijn s0.nextId))
              let storeOp : Op := .storeVecN q (toDeBruijn s1.nextId addrId) ([c0Id, c1Id].map (toDeBruijn s1.nextId))
              have hst'_meta := applyWbOpt_meta hlift
              have hst2_rev : (s1.pushEffect storeOp).revOps = (storeOp :: op1 :: op0 :: pr1.delta) ++ st.revOps := by
                simp only [s1, s0, FnLiftState.pushEffect, emitMany, FnLiftState.pushOp,
                  pr1.revOps_eq, List.cons_append, op1, op0]
              have hdelta : delta = storeOp :: op1 :: op0 :: pr1.delta :=
                List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
              rw [hdelta] at hwp
              simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
              obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
                pr1.run env P (op0 :: op1 :: storeOp :: opsTail) k hrel hwp
              obtain ⟨hv0_lt, hv0_get⟩ := hrel1.vreg_ok vt v0 hv0
              obtain ⟨hv1_lt, hv1_get⟩ := hrel1.vreg_ok (vt + 1#5) v1 hv1
              let d0 := simdInterleaveChunk q size 2 vt rb.readVReg128 vt
              let d1 := simdInterleaveChunk q size 2 vt rb.readVReg128 (vt + 1#5)
              have hv1_map : vIds.map (fun id => envGet env1 (toDeBruijn st1.nextId id)) =
                  [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5))] := by
                simp [vIds, hv0_get, hv1_get]
              have hev0 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 2 0)
                  [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5))] = .v128 d0 := by
                dsimp only [evalPureOp, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
                  List.getElem?_nil, Option.getD, Val.as128]
                have := hchunk 0 (by decide)
                have h2_0 : evalSimdInterleaveVal q size 2 0 (rb.readVReg128 vt) (rb.readVReg128 (vt + 1#5)) 0#128 0#128 =
                    evalSimdInterleaveVal q size 2 0 (rb.readVReg128 vt) (rb.readVReg128 (vt + 1#5))
                      (rb.readVReg128 (vt + 2#5)) (rb.readVReg128 (vt + 3#5)) := by
                  unfold evalSimdInterleaveVal
                  refine congrArg (fun f => List.foldl f 0#128 _) (funext fun acc => funext fun j => ?_)
                  dsimp only
                  have hlt2 : (0 * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % 2 < 2 := Nat.mod_lt _ (by decide)
                  generalize (0 * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % 2 = sIdx at hlt2 ⊢
                  have : sIdx = 0 ∨ sIdx = 1 := by omega
                  rcases this with rfl | rfl <;> rfl
                rw [h2_0, this]; simp [d0]
              obtain ⟨hrel_s0, hpres10, hd0_get0, hwp2⟩ := fnEmitMany_step hrel1 hwp1 hv1_map hev0
              have hv2_map : vIds.map (fun id => envGet (.v128 d0 :: env1) (toDeBruijn s0.nextId id)) =
                  [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5))] := by
                rw [← hv1_map]; refine List.map_congr_left fun id hid => hpres10 id (by
                  simp only [vIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                  rcases hid with rfl | rfl <;> assumption)
              have hev1 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 2 1)
                  [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5))] = .v128 d1 := by
                dsimp only [evalPureOp, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
                  List.getElem?_nil, Option.getD, Val.as128]
                have := hchunk 1 (by decide)
                have h2_1 : evalSimdInterleaveVal q size 2 1 (rb.readVReg128 vt) (rb.readVReg128 (vt + 1#5)) 0#128 0#128 =
                    evalSimdInterleaveVal q size 2 1 (rb.readVReg128 vt) (rb.readVReg128 (vt + 1#5))
                      (rb.readVReg128 (vt + 2#5)) (rb.readVReg128 (vt + 3#5)) := by
                  unfold evalSimdInterleaveVal
                  refine congrArg (fun f => List.foldl f 0#128 _) (funext fun acc => funext fun j => ?_)
                  dsimp only
                  have hlt2 : (1 * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % 2 < 2 := Nat.mod_lt _ (by decide)
                  generalize (1 * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % 2 = sIdx at hlt2 ⊢
                  have : sIdx = 0 ∨ sIdx = 1 := by omega
                  rcases this with rfl | rfl <;> rfl
                rw [h2_1, this]
              obtain ⟨hrel_s1, hpres01', hd1_get1, hwp3⟩ := fnEmitMany_step hrel_s0 hwp2 hv2_map hev1
              let envS := Val.v128 d1 :: Val.v128 d0 :: env1
              have hpres1S : ∀ id, id < st1.nextId →
                  envGet envS (toDeBruijn s1.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
                rw [hpres01' id (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hpres10 id hid]
              have hpres0S : ∀ id, id < st.nextId →
                  envGet envS (toDeBruijn s1.nextId id) = envGet env (toDeBruijn st.nextId id) := fun id hid => by
                rw [hpres1S id (Nat.lt_of_lt_of_le hid pr1.nextId_le), hpres01 id hid]
              have hwb_okS := wbRel_mono (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega) hpres1S hwb_ok1
              have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                  (.simdLdStMulti false q size 2 rn postIdx rm vt) rb =
                  some (rb.readReg64 rn,
                    simdStoreRegsBytes (SimdMemSize.ofQ q) (simdInterleaveChunk q size 2 vt rb.readVReg128) 2 vt,
                    pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                    applyAddrWritebackPure rb (simdMemWb rb rn postIdx rm (2 * (if q then 16 else 8)))) := by
                simp only [evalMemWrite?, hbadf, Bool.false_eq_true, ↓reduceIte,
                  applyAddrWritebackPure_simdMemWb, hsz_eq, atomOff_add4]
              refine fnSimdMemStore_finish hctx hatom_align hchk hsp hrel hrel_s1 pr1.slots_eq hpres0S
                hwb_okS hlift heval (length_simdStoreRegsBytes _ _ _ _) hwp3 ?_ hcont
              intro Q hs
              dsimp only [wpOpStep, storeOp] at hs
              have haddrS : envGet envS (toDeBruijn s1.nextId addrId) = .i64 (rb.readReg64 rn) := by
                rw [hpres1S addrId haddr_lt, haddr_get1]
              have hc0_g : envGet envS (toDeBruijn s1.nextId c0Id) = .v128 d0 := by
                rw [hpres01' c0Id (by dsimp only [s0, c0Id, emitMany, FnLiftState.pushOp]; omega), hd0_get0]
              have hvsS : envGetList envS ([c0Id, c1Id].map (toDeBruijn s1.nextId)) = [.v128 d0, .v128 d1] := by
                dsimp only [List.map, envGetList]
                rw [hc0_g]; exact congrArg (List.cons (.v128 d0)) (congrArg (fun x => [x]) hd1_get1)
              rw [haddrS, hvsS] at hs; dsimp only [Val.as64] at hs
              have henc : encodeVecN q [.v128 d0, .v128 d1] =
                  simdStoreRegsBytes (SimdMemSize.ofQ q) (simdInterleaveChunk q size 2 vt rb.readVReg128) 2 vt := by
                rw [show ([.v128 d0, .v128 d1] : List Val) = [d0, d1].map Val.v128 from rfl,
                    encodeVecN_eq_append, hsb.2.1]
              rw [henc, List.length_map, show [c0Id, c1Id].length = 2 from rfl, ← hsz_eq] at hs
              exact hs
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some v0 =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some v1 =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some v2 =>
                simp only [hv0, hv1, hv2] at hlift
                let vIds := [v0, v1, v2]
                let s0 := (emitMany st1 (.simdInterleave q size 3 0) vIds).2
                let s1 := (emitMany s0 (.simdInterleave q size 3 1) vIds).2
                let s2 := (emitMany s1 (.simdInterleave q size 3 2) vIds).2
                let c0Id := (emitMany st1 (.simdInterleave q size 3 0) vIds).1
                let c1Id := (emitMany s0 (.simdInterleave q size 3 1) vIds).1
                let c2Id := (emitMany s1 (.simdInterleave q size 3 2) vIds).1
                let op0 : Op := .pure (.simdInterleave q size 3 0) (vIds.map (toDeBruijn st1.nextId))
                let op1 : Op := .pure (.simdInterleave q size 3 1) (vIds.map (toDeBruijn s0.nextId))
                let op2 : Op := .pure (.simdInterleave q size 3 2) (vIds.map (toDeBruijn s1.nextId))
                let storeOp : Op := .storeVecN q (toDeBruijn s2.nextId addrId) ([c0Id, c1Id, c2Id].map (toDeBruijn s2.nextId))
                have hst'_meta := applyWbOpt_meta hlift
                have hst2_rev : (s2.pushEffect storeOp).revOps = (storeOp :: op2 :: op1 :: op0 :: pr1.delta) ++ st.revOps := by
                  simp only [s2, s1, s0, FnLiftState.pushEffect, emitMany, FnLiftState.pushOp,
                    pr1.revOps_eq, List.cons_append, op2, op1, op0]
                have hdelta : delta = storeOp :: op2 :: op1 :: op0 :: pr1.delta :=
                  List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
                rw [hdelta] at hwp
                simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
                obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
                  pr1.run env P (op0 :: op1 :: op2 :: storeOp :: opsTail) k hrel hwp
                obtain ⟨hv0_lt, hv0_get⟩ := hrel1.vreg_ok vt v0 hv0
                obtain ⟨hv1_lt, hv1_get⟩ := hrel1.vreg_ok (vt + 1#5) v1 hv1
                obtain ⟨hv2_lt, hv2_get⟩ := hrel1.vreg_ok (vt + 2#5) v2 hv2
                let d0 := simdInterleaveChunk q size 3 vt rb.readVReg128 vt
                let d1 := simdInterleaveChunk q size 3 vt rb.readVReg128 (vt + 1#5)
                let d2 := simdInterleaveChunk q size 3 vt rb.readVReg128 (vt + 2#5)
                have hv1_map : vIds.map (fun id => envGet env1 (toDeBruijn st1.nextId id)) =
                    [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5)), .v128 (rb.readVReg128 (vt + 2#5))] := by
                  simp [vIds, hv0_get, hv1_get, hv2_get]
                have h3_irrel : ∀ k, evalSimdInterleaveVal q size 3 k (rb.readVReg128 vt)
                    (rb.readVReg128 (vt + 1#5)) (rb.readVReg128 (vt + 2#5)) 0#128 =
                    evalSimdInterleaveVal q size 3 k (rb.readVReg128 vt)
                    (rb.readVReg128 (vt + 1#5)) (rb.readVReg128 (vt + 2#5)) (rb.readVReg128 (vt + 3#5)) := fun k => by
                  unfold evalSimdInterleaveVal
                  refine congrArg (fun f => List.foldl f 0#128 _) (funext fun acc => funext fun j => ?_)
                  dsimp only
                  have hlt3 : (k * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % 3 < 3 := Nat.mod_lt _ (by decide)
                  generalize (k * ((if q then 128 else 64) / (8 <<< size.toNat)) + j) % 3 = sIdx at hlt3 ⊢
                  have : sIdx = 0 ∨ sIdx = 1 ∨ sIdx = 2 := by omega
                  rcases this with rfl | rfl | rfl <;> rfl
                have hev0 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 3 0)
                    [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5)), .v128 (rb.readVReg128 (vt + 2#5))] = .v128 d0 := by
                  dsimp only [evalPureOp, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
                    List.getElem?_nil, Option.getD, Val.as128]
                  rw [h3_irrel 0, hchunk 0 (by decide)]; simp [d0]
                obtain ⟨hrel_s0, hpres10, hd0_get0, hwp2⟩ := fnEmitMany_step hrel1 hwp1 hv1_map hev0
                have hv2_map : vIds.map (fun id => envGet (.v128 d0 :: env1) (toDeBruijn s0.nextId id)) =
                    [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5)), .v128 (rb.readVReg128 (vt + 2#5))] := by
                  rw [← hv1_map]; refine List.map_congr_left fun id hid => hpres10 id (by
                    simp only [vIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                    rcases hid with rfl | rfl | rfl <;> assumption)
                have hev1 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 3 1)
                    [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5)), .v128 (rb.readVReg128 (vt + 2#5))] = .v128 d1 := by
                  dsimp only [evalPureOp, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
                    List.getElem?_nil, Option.getD, Val.as128]
                  rw [h3_irrel 1, hchunk 1 (by decide)]
                obtain ⟨hrel_s1, hpres01', hd1_get1, hwp3⟩ := fnEmitMany_step hrel_s0 hwp2 hv2_map hev1
                have hv3_map : vIds.map (fun id => envGet (.v128 d1 :: .v128 d0 :: env1) (toDeBruijn s1.nextId id)) =
                    [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5)), .v128 (rb.readVReg128 (vt + 2#5))] := by
                  rw [← hv2_map]; refine List.map_congr_left fun id hid => hpres01' id (by
                    simp only [vIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                    dsimp only [s0, emitMany, FnLiftState.pushOp]; rcases hid with rfl | rfl | rfl <;> omega)
                have hev2 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 3 2)
                    [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5)), .v128 (rb.readVReg128 (vt + 2#5))] = .v128 d2 := by
                  dsimp only [evalPureOp, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
                    List.getElem?_nil, Option.getD, Val.as128]
                  rw [h3_irrel 2, hchunk 2 (by decide)]
                obtain ⟨hrel_s2, hpres12', hd2_get2, hwp4⟩ := fnEmitMany_step hrel_s1 hwp3 hv3_map hev2
                let envS := Val.v128 d2 :: Val.v128 d1 :: Val.v128 d0 :: env1
                have hpres1S : ∀ id, id < st1.nextId →
                    envGet envS (toDeBruijn s2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
                  rw [hpres12' id (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega),
                      hpres01' id (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hpres10 id hid]
                have hpres0S : ∀ id, id < st.nextId →
                    envGet envS (toDeBruijn s2.nextId id) = envGet env (toDeBruijn st.nextId id) := fun id hid => by
                  rw [hpres1S id (Nat.lt_of_lt_of_le hid pr1.nextId_le), hpres01 id hid]
                have hwb_okS := wbRel_mono (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega) hpres1S hwb_ok1
                have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                    (.simdLdStMulti false q size 3 rn postIdx rm vt) rb =
                    some (rb.readReg64 rn,
                      simdStoreRegsBytes (SimdMemSize.ofQ q) (simdInterleaveChunk q size 3 vt rb.readVReg128) 3 vt,
                      pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                      applyAddrWritebackPure rb (simdMemWb rb rn postIdx rm (3 * (if q then 16 else 8)))) := by
                  simp only [evalMemWrite?, hbadf, Bool.false_eq_true, ↓reduceIte,
                    applyAddrWritebackPure_simdMemWb, hsz_eq, atomOff_add4]
                refine fnSimdMemStore_finish hctx hatom_align hchk hsp hrel hrel_s2 pr1.slots_eq hpres0S
                  hwb_okS hlift heval (length_simdStoreRegsBytes _ _ _ _) hwp4 ?_ hcont
                intro Q hs
                dsimp only [wpOpStep, storeOp] at hs
                have haddrS : envGet envS (toDeBruijn s2.nextId addrId) = .i64 (rb.readReg64 rn) := by
                  rw [hpres1S addrId haddr_lt, haddr_get1]
                have hc0_g : envGet envS (toDeBruijn s2.nextId c0Id) = .v128 d0 := by
                  rw [hpres12' c0Id (by dsimp only [s1, s0, c0Id, emitMany, FnLiftState.pushOp]; omega),
                      hpres01' c0Id (by dsimp only [s0, c0Id, emitMany, FnLiftState.pushOp]; omega), hd0_get0]
                have hc1_g : envGet envS (toDeBruijn s2.nextId c1Id) = .v128 d1 := by
                  rw [hpres12' c1Id (by dsimp only [s1, s0, c1Id, emitMany, FnLiftState.pushOp]; omega), hd1_get1]
                have hvsS : envGetList envS ([c0Id, c1Id, c2Id].map (toDeBruijn s2.nextId)) =
                    [.v128 d0, .v128 d1, .v128 d2] := by
                  dsimp only [List.map, envGetList]
                  rw [hc0_g, hc1_g]; exact congrArg (List.cons (.v128 d0)) (congrArg (List.cons (.v128 d1)) (congrArg (fun x => [x]) hd2_get2))
                rw [haddrS, hvsS] at hs; dsimp only [Val.as64] at hs
                have henc : encodeVecN q [.v128 d0, .v128 d1, .v128 d2] =
                    simdStoreRegsBytes (SimdMemSize.ofQ q) (simdInterleaveChunk q size 3 vt rb.readVReg128) 3 vt := by
                  rw [show ([.v128 d0, .v128 d1, .v128 d2] : List Val) = [d0, d1, d2].map Val.v128 from rfl,
                      encodeVecN_eq_append, hsb.2.2.1]
                rw [henc, List.length_map, show [c0Id, c1Id, c2Id].length = 3 from rfl, ← hsz_eq] at hs
                exact hs
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some v0 =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some v1 =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some v2 =>
                cases hv3 : st1.readVreg (vt + 3#5) with
                | none => simp [hv0, hv1, hv2, hv3] at hlift
                | some v3 =>
                  simp only [hv0, hv1, hv2, hv3] at hlift
                  let vIds := [v0, v1, v2, v3]
                  let s0 := (emitMany st1 (.simdInterleave q size 4 0) vIds).2
                  let s1 := (emitMany s0 (.simdInterleave q size 4 1) vIds).2
                  let s2 := (emitMany s1 (.simdInterleave q size 4 2) vIds).2
                  let s3 := (emitMany s2 (.simdInterleave q size 4 3) vIds).2
                  let c0Id := (emitMany st1 (.simdInterleave q size 4 0) vIds).1
                  let c1Id := (emitMany s0 (.simdInterleave q size 4 1) vIds).1
                  let c2Id := (emitMany s1 (.simdInterleave q size 4 2) vIds).1
                  let c3Id := (emitMany s2 (.simdInterleave q size 4 3) vIds).1
                  let op0 : Op := .pure (.simdInterleave q size 4 0) (vIds.map (toDeBruijn st1.nextId))
                  let op1 : Op := .pure (.simdInterleave q size 4 1) (vIds.map (toDeBruijn s0.nextId))
                  let op2 : Op := .pure (.simdInterleave q size 4 2) (vIds.map (toDeBruijn s1.nextId))
                  let op3 : Op := .pure (.simdInterleave q size 4 3) (vIds.map (toDeBruijn s2.nextId))
                  let storeOp : Op := .storeVecN q (toDeBruijn s3.nextId addrId)
                    ([c0Id, c1Id, c2Id, c3Id].map (toDeBruijn s3.nextId))
                  have hst'_meta := applyWbOpt_meta hlift
                  have hst2_rev : (s3.pushEffect storeOp).revOps =
                      (storeOp :: op3 :: op2 :: op1 :: op0 :: pr1.delta) ++ st.revOps := by
                    simp only [s3, s2, s1, s0, FnLiftState.pushEffect, emitMany, FnLiftState.pushOp,
                      pr1.revOps_eq, List.cons_append, op3, op2, op1, op0]
                  have hdelta : delta = storeOp :: op3 :: op2 :: op1 :: op0 :: pr1.delta :=
                    List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
                  rw [hdelta] at hwp
                  simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
                  obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
                    pr1.run env P (op0 :: op1 :: op2 :: op3 :: storeOp :: opsTail) k hrel hwp
                  obtain ⟨hv0_lt, hv0_get⟩ := hrel1.vreg_ok vt v0 hv0
                  obtain ⟨hv1_lt, hv1_get⟩ := hrel1.vreg_ok (vt + 1#5) v1 hv1
                  obtain ⟨hv2_lt, hv2_get⟩ := hrel1.vreg_ok (vt + 2#5) v2 hv2
                  obtain ⟨hv3_lt, hv3_get⟩ := hrel1.vreg_ok (vt + 3#5) v3 hv3
                  let d0 := simdInterleaveChunk q size 4 vt rb.readVReg128 vt
                  let d1 := simdInterleaveChunk q size 4 vt rb.readVReg128 (vt + 1#5)
                  let d2 := simdInterleaveChunk q size 4 vt rb.readVReg128 (vt + 2#5)
                  let d3 := simdInterleaveChunk q size 4 vt rb.readVReg128 (vt + 3#5)
                  let vVals : List Val := [.v128 (rb.readVReg128 vt), .v128 (rb.readVReg128 (vt + 1#5)),
                    .v128 (rb.readVReg128 (vt + 2#5)), .v128 (rb.readVReg128 (vt + 3#5))]
                  have hv1_map : vIds.map (fun id => envGet env1 (toDeBruijn st1.nextId id)) = vVals := by
                    simp [vIds, vVals, hv0_get, hv1_get, hv2_get, hv3_get]
                  have hev0 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 4 0) vVals = .v128 d0 := by
                    dsimp only [evalPureOp, vVals, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD, Val.as128]
                    rw [hchunk 0 (by decide)]; simp [d0]
                  obtain ⟨hrel_s0, hpres10, hd0_get0, hwp2⟩ := fnEmitMany_step hrel1 hwp1 hv1_map hev0
                  have hv2_map : vIds.map (fun id => envGet (.v128 d0 :: env1) (toDeBruijn s0.nextId id)) = vVals := by
                    rw [← hv1_map]; refine List.map_congr_left fun id hid => hpres10 id (by
                      simp only [vIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                      rcases hid with rfl | rfl | rfl | rfl <;> assumption)
                  have hev1 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 4 1) vVals = .v128 d1 := by
                    dsimp only [evalPureOp, vVals, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD, Val.as128]
                    rw [hchunk 1 (by decide)]
                  obtain ⟨hrel_s1, hpres01', hd1_get1, hwp3⟩ := fnEmitMany_step hrel_s0 hwp2 hv2_map hev1
                  have hv3_map : vIds.map (fun id => envGet (.v128 d1 :: .v128 d0 :: env1) (toDeBruijn s1.nextId id)) = vVals := by
                    rw [← hv2_map]; refine List.map_congr_left fun id hid => hpres01' id (by
                      simp only [vIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                      dsimp only [s0, emitMany, FnLiftState.pushOp]; rcases hid with rfl | rfl | rfl | rfl <;> omega)
                  have hev2 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 4 2) vVals = .v128 d2 := by
                    dsimp only [evalPureOp, vVals, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD, Val.as128]
                    rw [hchunk 2 (by decide)]
                  obtain ⟨hrel_s2, hpres12', hd2_get2, hwp4⟩ := fnEmitMany_step hrel_s1 hwp3 hv3_map hev2
                  have hv4_map : vIds.map (fun id => envGet (.v128 d2 :: .v128 d1 :: .v128 d0 :: env1) (toDeBruijn s2.nextId id)) = vVals := by
                    rw [← hv3_map]; refine List.map_congr_left fun id hid => hpres12' id (by
                      simp only [vIds, List.mem_cons, List.not_mem_nil, or_false] at hid
                      dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; rcases hid with rfl | rfl | rfl | rfl <;> omega)
                  have hev3 : evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdInterleave q size 4 3) vVals = .v128 d3 := by
                    dsimp only [evalPureOp, vVals, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD, Val.as128]
                    rw [hchunk 3 (by decide)]
                  obtain ⟨hrel_s3, hpres23', hd3_get3, hwp5⟩ := fnEmitMany_step hrel_s2 hwp4 hv4_map hev3
                  let envS := Val.v128 d3 :: Val.v128 d2 :: Val.v128 d1 :: Val.v128 d0 :: env1
                  have hpres1S : ∀ id, id < st1.nextId →
                      envGet envS (toDeBruijn s3.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
                    rw [hpres23' id (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega),
                        hpres12' id (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega),
                        hpres01' id (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hpres10 id hid]
                  have hpres0S : ∀ id, id < st.nextId →
                      envGet envS (toDeBruijn s3.nextId id) = envGet env (toDeBruijn st.nextId id) := fun id hid => by
                    rw [hpres1S id (Nat.lt_of_lt_of_le hid pr1.nextId_le), hpres01 id hid]
                  have hwb_okS := wbRel_mono (by dsimp only [s3, s2, s1, s0, emitMany, FnLiftState.pushOp]; omega) hpres1S hwb_ok1
                  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                      (.simdLdStMulti false q size 4 rn postIdx rm vt) rb =
                      some (rb.readReg64 rn,
                        simdStoreRegsBytes (SimdMemSize.ofQ q) (simdInterleaveChunk q size 4 vt rb.readVReg128) 4 vt,
                        pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                        applyAddrWritebackPure rb (simdMemWb rb rn postIdx rm (4 * (if q then 16 else 8)))) := by
                    simp only [evalMemWrite?, hbadf, Bool.false_eq_true, ↓reduceIte,
                      applyAddrWritebackPure_simdMemWb, hsz_eq, atomOff_add4]
                  refine fnSimdMemStore_finish hctx hatom_align hchk hsp hrel hrel_s3 pr1.slots_eq hpres0S
                    hwb_okS hlift heval (length_simdStoreRegsBytes _ _ _ _) hwp5 ?_ hcont
                  intro Q hs
                  dsimp only [wpOpStep, storeOp] at hs
                  have haddrS : envGet envS (toDeBruijn s3.nextId addrId) = .i64 (rb.readReg64 rn) := by
                    rw [hpres1S addrId haddr_lt, haddr_get1]
                  have hc0_g : envGet envS (toDeBruijn s3.nextId c0Id) = .v128 d0 := by
                    rw [hpres23' c0Id (by dsimp only [s2, s1, s0, c0Id, emitMany, FnLiftState.pushOp]; omega),
                        hpres12' c0Id (by dsimp only [s1, s0, c0Id, emitMany, FnLiftState.pushOp]; omega),
                        hpres01' c0Id (by dsimp only [s0, c0Id, emitMany, FnLiftState.pushOp]; omega), hd0_get0]
                  have hc1_g : envGet envS (toDeBruijn s3.nextId c1Id) = .v128 d1 := by
                    rw [hpres23' c1Id (by dsimp only [s2, s1, s0, c1Id, emitMany, FnLiftState.pushOp]; omega),
                        hpres12' c1Id (by dsimp only [s1, s0, c1Id, emitMany, FnLiftState.pushOp]; omega), hd1_get1]
                  have hc2_g : envGet envS (toDeBruijn s3.nextId c2Id) = .v128 d2 := by
                    rw [hpres23' c2Id (by dsimp only [s2, s1, s0, c2Id, emitMany, FnLiftState.pushOp]; omega), hd2_get2]
                  have hvsS : envGetList envS ([c0Id, c1Id, c2Id, c3Id].map (toDeBruijn s3.nextId)) =
                      [.v128 d0, .v128 d1, .v128 d2, .v128 d3] := by
                    dsimp only [List.map, envGetList]
                    rw [hc0_g, hc1_g, hc2_g]
                    exact congrArg (List.cons (.v128 d0)) (congrArg (List.cons (.v128 d1)) (congrArg (List.cons (.v128 d2)) (congrArg (fun x => [x]) hd3_get3)))
                  rw [haddrS, hvsS] at hs; dsimp only [Val.as64] at hs
                  have henc : encodeVecN q [.v128 d0, .v128 d1, .v128 d2, .v128 d3] =
                      simdStoreRegsBytes (SimdMemSize.ofQ q) (simdInterleaveChunk q size 4 vt rb.readVReg128) 4 vt := by
                    rw [show ([.v128 d0, .v128 d1, .v128 d2, .v128 d3] : List Val) = [d0, d1, d2, d3].map Val.v128 from rfl,
                        encodeVecN_eq_append, hsb.2.2.2]
                  rw [henc, List.length_map, show [c0Id, c1Id, c2Id, c3Id].length = 4 from rfl, ← hsz_eq] at hs
                  exact hs

theorem liftFnInst_simdLd1r_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q : Bool} {size : BitVec 2} {rn : Reg} {postIdx : Bool} {rm vt : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdLd1r q size rn postIdx rm vt, reloc := .none } = true)
    (hlift : liftFnSimdLd1r lay st q size rn postIdx rm vt = some st')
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
  have hsp : checkMemSPAligned (.simdLd1r q size rn postIdx rm vt) rb = true :=
    fnStateRel_checkRegSPAligned hrel rn
  unfold liftFnSimdLd1r at hlift; dsimp only [bind, Option.bind] at hlift
  let msz := MemWidth.ofBits size
  cases ha : liftFnSimdMemAddr lay st rn postIdx rm msz.bytes with
  | none => simp only [msz] at ha; simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [msz] at ha; simp only [ha] at hlift
    have pr1 := liftFnSimdMemAddr_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha
    let loadOp : Op := .load msz false true (toDeBruijn st1.nextId addrId)
    let st2 := (st1.pushOp loadOp).2
    let repOp : Op := .pure (.simdReplicate q msz) [toDeBruijn st2.nextId st1.nextId]
    let st3 := (st2.emit1 (.simdReplicate q msz) st1.nextId).2
    have hwb_arg : ((st1.pushOp (.load (MemWidth.ofBits size) false true (toDeBruijn st1.nextId addrId))).2.emit1
        (.simdReplicate q (MemWidth.ofBits size))
        (st1.pushOp (.load (MemWidth.ofBits size) false true (toDeBruijn st1.nextId addrId))).1).2 = st3 := rfl
    have hwb_id : ((st1.pushOp (.load (MemWidth.ofBits size) false true (toDeBruijn st1.nextId addrId))).2.emit1
        (.simdReplicate q (MemWidth.ofBits size))
        (st1.pushOp (.load (MemWidth.ofBits size) false true (toDeBruijn st1.nextId addrId))).1).1 =
        (st2.emit1 (.simdReplicate q msz) st1.nextId).1 := rfl
    rw [hwb_arg, hwb_id] at hlift
    cases hwb : applyWbOpt st3 wb? with
    | none => simp [hwb] at hlift
    | some st4 =>
      simp only [hwb, FnLiftState.writeVreg, Option.some.injEq] at hlift
      have hst4_meta := applyWbOpt_meta hwb
      have hst'_rev : st'.revOps = (repOp :: loadOp :: pr1.delta) ++ st.revOps := by
        rw [← hlift]; dsimp only
        rw [hst4_meta.1]
        simp only [st3, st2, FnLiftState.emit1, FnLiftState.pushOp, pr1.revOps_eq, List.cons_append, repOp]
      have hdelta : delta = repOp :: loadOp :: pr1.delta :=
        List.append_cancel_right (hrev.symm.trans hst'_rev)
      rw [hdelta] at hwp
      simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
        pr1.run env P (loadOp :: repOp :: opsTail) k hrel hwp
      have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
        framePrivateOwn_mono_env hpres01 hrel.slots_wf
      refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
      dsimp only [wpOpStep, loadOp] at hs
      rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
      rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
      have hdec64 : (decodeLoadVal msz false true bs).as64 = decodeMemSizedPure msz false bs 0 := by
        cases msz with
        | B8 => simp [decodeMemSizedPure, Val.as64]; cases bs <;> rfl
        | H16 | W32 | X64 => rfl
      let v0 := decodeLoadVal msz false true bs
      let res := replicateSimdElem q msz (decodeMemSizedPure msz false bs 0)
      have hwp3 : wpOps callees (allocaBaseOf lay rb0.sp) opsTail (.v128 res :: v0 :: env1)
          (ptsTo (rb.readReg64 rn) dq bs ∗ R) k := by
        have hs' := wpOps_pure_inv hwp2
        have hidx0 : toDeBruijn st2.nextId st1.nextId = 0 := by
          dsimp only [st2, FnLiftState.pushOp, toDeBruijn]; omega
        rw [hidx0] at hs'
        dsimp only [envGetList, envGet, List.getD, List.getElem?_cons_zero, Option.getD, evalPureOp] at hs'
        rw [hdec64] at hs'
        exact hs'
      let env3 := Val.v128 res :: v0 :: env1
      have hrel2 := fnStateRel_pushOp hrel1 loadOp v0
      have hrel3 := fnStateRel_pushOp hrel2 repOp (.v128 res)
      have hpres13 : ∀ id, id < st1.nextId →
          envGet env3 (toDeBruijn st3.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
        dsimp only [st3, st2, FnLiftState.emit1, FnLiftState.pushOp, env3]
        rw [envGet_cons_succ _ _ (st1.nextId + 1) id (Nat.lt_succ_of_lt hid),
            envGet_cons_succ _ _ st1.nextId id hid]
      have hwb_ok3 := wbRel_mono (by dsimp only [st3, st2, FnLiftState.emit1, FnLiftState.pushOp]; omega)
        hpres13 hwb_ok1
      obtain ⟨hrel4, _, hn4, hsl4⟩ := fnSimdMemLoad_finish_wb hrel3 hwb hwb_ok3
      have hres_get : envGet env3 (toDeBruijn st4.nextId (st2.emit1 (.simdReplicate q msz) st1.nextId).1) = .v128 res := by
        rw [hn4]; dsimp only [st3, st2, FnLiftState.emit1, FnLiftState.pushOp, env3]
        exact envGet_cons_zero _ _ _
      have hrel' := fnWriteVreg_stateRel hrel4 (show st4.writeVreg vt _ = some st' from congrArg some hlift)
        (by rw [hn4]; dsimp only [st3, st2, FnLiftState.emit1, FnLiftState.pushOp]; omega) hres_get
      rw [writeVReg128_applyAddrWritebackPure_comm, applyAddrWritebackPure_simdMemWb] at hrel'
      have hhad : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.simdLd1r q size rn postIdx rm vt) rb = some (rb.readReg64 rn, msz.bytes) := rfl
      have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.simdLd1r q size rn postIdx rm vt) rb bs =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            if postIdx then
              (rb.writeVReg128 vt res).writeReg64 rn
                (rb.readReg64 rn + if rm == 31#5 then BitVec.ofNat 64 msz.bytes else rb.readReg64 (Reg.fromZRBits rm))
            else rb.writeVReg128 vt res) := by
        unfold evalMemReadFinish?
        simp only [atomOff_add4]
        rw [← replicateSimdElem_eq_mapSimdLanes q msz (decodeMemSizedPure msz false bs 0)]
      have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase := by
        rw [← hlift]; dsimp only; rw [hn4, hsl4]
        change framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env3 st3.nextId st1.slots atomBase
        rw [pr1.slots_eq]
        exact framePrivateOwn_mono_env hpres13 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
      refine step_fnLdr_exact hctx hatom_align hchk hsp hhad hblen hfin hQ ?_
      refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
        (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
      exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
        (hcont env3 _ _ hrel' hwp3)

theorem liftFnInst_simdLd4r_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q : Bool} {size : BitVec 2} {rn : Reg} {postIdx : Bool} {rm vt : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdLd4r q size rn postIdx rm vt, reloc := .none } = true)
    (hlift : liftFnSimdLd4r lay st q size rn postIdx rm vt = some st')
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
  have hsp : checkMemSPAligned (.simdLd4r q size rn postIdx rm vt) rb = true :=
    fnStateRel_checkRegSPAligned hrel rn
  unfold liftFnSimdLd4r at hlift; dsimp only [bind, Option.bind] at hlift
  let msz := MemWidth.ofBits size
  cases ha : liftFnSimdMemAddr lay st rn postIdx rm (4 * msz.bytes) with
  | none => simp only [msz] at ha; simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [msz] at ha; simp only [ha] at hlift
    have pr1 := liftFnSimdMemAddr_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha
    have h4step : ∀ (size' : BitVec 2) (st2 : FnLiftState) (rawIds : List Nat) (rawVals : List Val)
        (env2 : List Val) (bs : List (BitVec 8)) (P2 : SepProp),
        size' = size →
        FnStateRel pl lay rb0 st2 env2 rb atomBase →
        st1.nextId ≤ st2.nextId →
        st2.slots = st.slots →
        (∀ id, id < st1.nextId → envGet env2 (toDeBruijn st2.nextId id) = envGet env (toDeBruijn st.nextId id) ∨ True) →
        WbRel wb? (simdMemWb rb rn postIdx rm (4 * msz.bytes)) st2.nextId env2 →
        (∀ id ∈ rawIds, id < st2.nextId) →
        rawIds.map (fun id => envGet env2 (toDeBruijn st2.nextId id)) = rawVals →
        (∀ s, s < 4 →
          evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdLd4rLane q size' s) rawVals =
            .v128 (replicateSimdElem q (MemWidth.ofBits size')
              (decodeMemSizedPure (MemWidth.ofBits size') false bs (s * (MemWidth.ofBits size').bytes)))) →
        let s0 := (emitMany st2 (.simdLd4rLane q size' 0) rawIds).2
        let s1 := (emitMany s0 (.simdLd4rLane q size' 1) rawIds).2
        let s2 := (emitMany s1 (.simdLd4rLane q size' 2) rawIds).2
        let s3 := (emitMany s2 (.simdLd4rLane q size' 3) rawIds).2
        let op0 : Op := .pure (.simdLd4rLane q size' 0) (rawIds.map (toDeBruijn st2.nextId))
        let op1 : Op := .pure (.simdLd4rLane q size' 1) (rawIds.map (toDeBruijn s0.nextId))
        let op2 : Op := .pure (.simdLd4rLane q size' 2) (rawIds.map (toDeBruijn s1.nextId))
        let op3 : Op := .pure (.simdLd4rLane q size' 3) (rawIds.map (toDeBruijn s2.nextId))
        (do
          let st4 ← applyWbOpt s3 wb?
          let t4 ← st4.writeVreg vt (emitMany st2 (.simdLd4rLane q size' 0) rawIds).1
          let t5 ← t4.writeVreg (vt + 1#5) (emitMany s0 (.simdLd4rLane q size' 1) rawIds).1
          let t6 ← t5.writeVreg (vt + 2#5) (emitMany s1 (.simdLd4rLane q size' 2) rawIds).1
          t6.writeVreg (vt + 3#5) (emitMany s2 (.simdLd4rLane q size' 3) rawIds).1) = some st' →
        wpOps callees (allocaBaseOf lay rb0.sp) (op0 :: op1 :: op2 :: op3 :: opsTail) env2 P2 k →
        ∃ env6 rb',
          evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.simdLd4r q size' rn postIdx rm vt) rb bs =
            some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') ∧
          FnStateRel pl lay rb0 st' env6 rb' atomBase ∧
          (∀ id, id < st2.nextId → envGet env6 (toDeBruijn st'.nextId id) = envGet env2 (toDeBruijn st2.nextId id)) ∧
          st'.slots = st.slots ∧
          wpOps callees (allocaBaseOf lay rb0.sp) opsTail env6 P2 k := by
      intro size' st2 rawIds rawVals env2 bs P2 hsz hrel2 _ hsl2 _ hwb2 hraw_lt hraw_map hraw_ev s0 s1 s2 s3 op0 op1 op2 op3 hdo hwp2
      subst hsz
      have hdo' : (Option.bind (applyWbOpt s3 wb?) fun st4 =>
        Option.bind (st4.writeVreg vt (emitMany st2 (.simdLd4rLane q size' 0) rawIds).1) fun t4 =>
        Option.bind (t4.writeVreg (vt + 1#5) (emitMany s0 (.simdLd4rLane q size' 1) rawIds).1) fun t5 =>
        Option.bind (t5.writeVreg (vt + 2#5) (emitMany s1 (.simdLd4rLane q size' 2) rawIds).1) fun t6 =>
        t6.writeVreg (vt + 3#5) (emitMany s2 (.simdLd4rLane q size' 3) rawIds).1) = some st' := hdo
      cases hwb : applyWbOpt s3 wb? with
      | none => simp [hwb] at hdo'
      | some st4 =>
        simp only [hwb, Option.bind, FnLiftState.writeVreg, Option.some.injEq] at hdo'
        let e0 := replicateSimdElem q (MemWidth.ofBits size') (decodeMemSizedPure (MemWidth.ofBits size') false bs 0)
        let e1 := replicateSimdElem q (MemWidth.ofBits size') (decodeMemSizedPure (MemWidth.ofBits size') false bs (MemWidth.ofBits size').bytes)
        let e2 := replicateSimdElem q (MemWidth.ofBits size') (decodeMemSizedPure (MemWidth.ofBits size') false bs (2 * (MemWidth.ofBits size').bytes))
        let e3 := replicateSimdElem q (MemWidth.ofBits size') (decodeMemSizedPure (MemWidth.ofBits size') false bs (3 * (MemWidth.ofBits size').bytes))
        obtain ⟨hrel_s0, hp0, hg0, hwp3⟩ := fnEmitMany_step hrel2 hwp2 hraw_map (v := .v128 e0)
          (by have h := hraw_ev 0 (by decide); rw [Nat.zero_mul] at h; exact h)
        have hm1 : rawIds.map (fun id => envGet (.v128 e0 :: env2) (toDeBruijn s0.nextId id)) = rawVals := by
          rw [← hraw_map]; exact List.map_congr_left fun id hid => hp0 id (hraw_lt id hid)
        obtain ⟨hrel_s1, hp1, hg1, hwp4⟩ := fnEmitMany_step hrel_s0 hwp3 hm1 (v := .v128 e1)
          (by have h := hraw_ev 1 (by decide); rw [Nat.one_mul] at h; exact h)
        have hm2 : rawIds.map (fun id => envGet (.v128 e1 :: .v128 e0 :: env2) (toDeBruijn s1.nextId id)) = rawVals := by
          rw [← hm1]; exact List.map_congr_left fun id hid => hp1 id (by
            dsimp only [s0, emitMany, FnLiftState.pushOp]; exact Nat.lt_succ_of_lt (hraw_lt id hid))
        obtain ⟨hrel_s2, hp2, hg2, hwp5⟩ := fnEmitMany_step hrel_s1 hwp4 hm2 (v := .v128 e2) (hraw_ev 2 (by decide))
        have hm3 : rawIds.map (fun id => envGet (.v128 e2 :: .v128 e1 :: .v128 e0 :: env2) (toDeBruijn s2.nextId id)) = rawVals := by
          rw [← hm2]; exact List.map_congr_left fun id hid => hp2 id (by
            dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; exact Nat.lt_succ_of_lt (Nat.lt_succ_of_lt (hraw_lt id hid)))
        obtain ⟨hrel_s3, hp3, hg3, hwp6⟩ := fnEmitMany_step hrel_s2 hwp5 hm3 (v := .v128 e3) (hraw_ev 3 (by decide))
        let env6 := Val.v128 e3 :: Val.v128 e2 :: Val.v128 e1 :: Val.v128 e0 :: env2
        have hp26 : ∀ id, id < st2.nextId →
            envGet env6 (toDeBruijn s3.nextId id) = envGet env2 (toDeBruijn st2.nextId id) := fun id hid => by
          rw [hp3 id (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega),
              hp2 id (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega),
              hp1 id (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hp0 id hid]
        have hwb6 := wbRel_mono (by dsimp only [s3, s2, s1, s0, emitMany, FnLiftState.pushOp]; omega) hp26 hwb2
        obtain ⟨hrel4, _, hn4, hsl4⟩ := fnSimdMemLoad_finish_wb hrel_s3 hwb hwb6
        have hg0' : envGet env6 (toDeBruijn st4.nextId (emitMany st2 (.simdLd4rLane q size' 0) rawIds).1) = .v128 e0 := by
          rw [hn4, hp3 _ (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega),
              hp2 _ (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega),
              hp1 _ (by dsimp only [s0, emitMany, FnLiftState.pushOp]; omega), hg0]
        have hg1' : envGet env6 (toDeBruijn st4.nextId (emitMany s0 (.simdLd4rLane q size' 1) rawIds).1) = .v128 e1 := by
          rw [hn4, hp3 _ (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega),
              hp2 _ (by dsimp only [s1, s0, emitMany, FnLiftState.pushOp]; omega), hg1]
        have hg2' : envGet env6 (toDeBruijn st4.nextId (emitMany s1 (.simdLd4rLane q size' 2) rawIds).1) = .v128 e2 := by
          rw [hn4, hp3 _ (by dsimp only [s2, s1, s0, emitMany, FnLiftState.pushOp]; omega), hg2]
        have hg3' : envGet env6 (toDeBruijn st4.nextId (emitMany s2 (.simdLd4rLane q size' 3) rawIds).1) = .v128 e3 := by
          rw [hn4]; exact hg3
        let t1 := { st4 with vreg := st4.vreg.set (some (emitMany st2 (.simdLd4rLane q size' 0) rawIds).1) vt.toNat,
                             dSaved := clearDSaved st4.dSaved vt }
        let t2 := { t1 with vreg := t1.vreg.set (some (emitMany s0 (.simdLd4rLane q size' 1) rawIds).1) (vt + 1#5).toNat,
                            dSaved := clearDSaved t1.dSaved (vt + 1#5) }
        let t3 := { t2 with vreg := t2.vreg.set (some (emitMany s1 (.simdLd4rLane q size' 2) rawIds).1) (vt + 2#5).toNat,
                            dSaved := clearDSaved t2.dSaved (vt + 2#5) }
        have hr1 := fnWriteVreg_stateRel hrel4 (show st4.writeVreg vt _ = some t1 from rfl)
          (by rw [hn4]; dsimp only [s3, s2, s1, s0, emitMany, FnLiftState.pushOp]; omega) hg0'
        have hr2 := fnWriteVreg_stateRel hr1 (show t1.writeVreg (vt + 1#5) _ = some t2 from rfl)
          (by dsimp only [t1]; rw [hn4]; dsimp only [s3, s2, s1, s0, emitMany, FnLiftState.pushOp]; omega) hg1'
        have hr3 := fnWriteVreg_stateRel hr2 (show t2.writeVreg (vt + 2#5) _ = some t3 from rfl)
          (by dsimp only [t2, t1]; rw [hn4]; dsimp only [s3, s2, s1, s0, emitMany, FnLiftState.pushOp]; omega) hg2'
        have hr4 := fnWriteVreg_stateRel hr3 (show t3.writeVreg (vt + 3#5) _ = some st' from congrArg some hdo')
          (by dsimp only [t3, t2, t1]; rw [hn4]; dsimp only [s3, s2, s1, s0, emitMany, FnLiftState.pushOp]; omega) hg3'
        rw [writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
            writeVReg128_applyAddrWritebackPure_comm, writeVReg128_applyAddrWritebackPure_comm,
            applyAddrWritebackPure_simdMemWb] at hr4
        have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.simdLd4r q size' rn postIdx rm vt) rb bs =
            some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
              if postIdx then
                ((((rb.writeVReg128 vt e0).writeVReg128 (vt + 1#5) e1).writeVReg128 (vt + 2#5) e2).writeVReg128 (vt + 3#5) e3).writeReg64 rn
                  (rb.readReg64 rn + if rm == 31#5 then BitVec.ofNat 64 (4 * (MemWidth.ofBits size').bytes) else rb.readReg64 (Reg.fromZRBits rm))
              else (((rb.writeVReg128 vt e0).writeVReg128 (vt + 1#5) e1).writeVReg128 (vt + 2#5) e2).writeVReg128 (vt + 3#5) e3) := by
          have hm2 : (MemWidth.ofBits size').bytes + (MemWidth.ofBits size').bytes = 2 * (MemWidth.ofBits size').bytes := by omega
          have hm3 : 2 * (MemWidth.ofBits size').bytes + (MemWidth.ofBits size').bytes =
              3 * (MemWidth.ofBits size').bytes := by omega
          dsimp only [evalMemReadFinish?]
          rw [hm2, hm3, atomOff_add4]
        refine ⟨env6, _, hfin, hr4, fun id hid => by rw [← hdo']; dsimp only [t3, t2, t1]; rw [hn4]; exact hp26 id hid,
          by rw [← hdo']; dsimp only [t3, t2, t1]; rw [hsl4]; exact hsl2, hwp6⟩
    have hsz_cases : size = 0#2 ∨ size = 1#2 ∨ size = 2#2 ∨ size = 3#2 := by bv_omega
    rcases hsz_cases with rfl | rfl | rfl | rfl
    · let loadOp : Op := .load .W32 false false (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      let rawIds := [st1.nextId]
      let s0 := (emitMany st2 (.simdLd4rLane q 0#2 0) rawIds).2
      let s1 := (emitMany s0 (.simdLd4rLane q 0#2 1) rawIds).2
      let s2 := (emitMany s1 (.simdLd4rLane q 0#2 2) rawIds).2
      let s3 := (emitMany s2 (.simdLd4rLane q 0#2 3) rawIds).2
      let op0 : Op := .pure (.simdLd4rLane q 0#2 0) (rawIds.map (toDeBruijn st2.nextId))
      let op1 : Op := .pure (.simdLd4rLane q 0#2 1) (rawIds.map (toDeBruijn s0.nextId))
      let op2 : Op := .pure (.simdLd4rLane q 0#2 2) (rawIds.map (toDeBruijn s1.nextId))
      let op3 : Op := .pure (.simdLd4rLane q 0#2 3) (rawIds.map (toDeBruijn s2.nextId))
      have hlift' : (do
          let st4 ← applyWbOpt s3 wb?
          let t4 ← st4.writeVreg vt (emitMany st2 (.simdLd4rLane q 0#2 0) rawIds).1
          let t5 ← t4.writeVreg (vt + 1#5) (emitMany s0 (.simdLd4rLane q 0#2 1) rawIds).1
          let t6 ← t5.writeVreg (vt + 2#5) (emitMany s1 (.simdLd4rLane q 0#2 2) rawIds).1
          t6.writeVreg (vt + 3#5) (emitMany s2 (.simdLd4rLane q 0#2 3) rawIds).1) = some st' := by
        simpa only [s3, s2, s1, s0, rawIds, st2, loadOp, bind, Option.bind, FnLiftState.pushOp] using hlift
      have hst'_rev : st'.revOps = (op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta) ++ st.revOps := by
        cases hwb : applyWbOpt s3 wb? with
        | none => simp [hwb] at hlift'
        | some st4 =>
          simp only [hwb, bind, Option.bind, FnLiftState.writeVreg, Option.some.injEq] at hlift'
          rw [← hlift']; dsimp only; rw [(applyWbOpt_meta hwb).1]
          simp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, pr1.revOps_eq, List.cons_append, op3, op2, op1, op0]
      have hdelta : delta = op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta :=
        List.append_cancel_right (hrev.symm.trans hst'_rev)
      rw [hdelta] at hwp
      simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
        pr1.run env P (loadOp :: op0 :: op1 :: op2 :: op3 :: opsTail) k hrel hwp
      have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
        framePrivateOwn_mono_env hpres01 hrel.slots_wf
      refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
      dsimp only [wpOpStep, loadOp] at hs
      rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
      rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
      let v0 := decodeLoadVal .W32 false false bs
      let env2 := v0 :: env1
      have hrel2 := fnStateRel_pushOp hrel1 loadOp v0
      have hpres12 : ∀ id, id < st1.nextId → envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
        fun id hid => envGet_cons_succ v0 env1 st1.nextId id hid
      have hwb2 := wbRel_mono (Nat.le_succ _) hpres12 hwb_ok1
      obtain ⟨env6, rb', hfin, hrel', hp26, hsl', hwp6⟩ :=
        h4step 0#2 st2 rawIds [v0] env2 bs (ptsTo (rb.readReg64 rn) dq bs ∗ R) rfl hrel2
          (Nat.le_succ _) pr1.slots_eq (fun _ _ => .inr trivial) hwb2
          (by simp [rawIds, st2, FnLiftState.pushOp])
          (by simp [rawIds, st2, FnLiftState.pushOp, env2, toDeBruijn, envGet])
          (fun s hs => by
            change Val.v128 (replicateSimdElem q .B8 (((((word32OfBytesLE bs 0).zeroExtend 128) >>> (s * 8)).truncate 8).zeroExtend 64)) =
              Val.v128 (replicateSimdElem q .B8 ((bs.getD (s * 1) 0#8).zeroExtend 64))
            rw [Nat.mul_one, word32_extract_byte bs s hs])
          hlift' hwp2
      have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env6 st'.nextId st'.slots atomBase := by
        rw [hsl']
        exact framePrivateOwn_mono_env (fun id hid => by
          rw [hp26 id (Nat.lt_succ_of_lt hid), hpres12 id hid]) (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
      refine step_fnLdr_exact hctx hatom_align hchk hsp rfl hblen hfin hQ ?_
      refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
        (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
      exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
        (hcont env6 _ rb' hrel' hwp6)
    · let loadOp : Op := .load .X64 false true (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      let rawIds := [st1.nextId]
      let s0 := (emitMany st2 (.simdLd4rLane q 1#2 0) rawIds).2
      let s1 := (emitMany s0 (.simdLd4rLane q 1#2 1) rawIds).2
      let s2 := (emitMany s1 (.simdLd4rLane q 1#2 2) rawIds).2
      let s3 := (emitMany s2 (.simdLd4rLane q 1#2 3) rawIds).2
      let op0 : Op := .pure (.simdLd4rLane q 1#2 0) (rawIds.map (toDeBruijn st2.nextId))
      let op1 : Op := .pure (.simdLd4rLane q 1#2 1) (rawIds.map (toDeBruijn s0.nextId))
      let op2 : Op := .pure (.simdLd4rLane q 1#2 2) (rawIds.map (toDeBruijn s1.nextId))
      let op3 : Op := .pure (.simdLd4rLane q 1#2 3) (rawIds.map (toDeBruijn s2.nextId))
      have hlift' : (do
          let st4 ← applyWbOpt s3 wb?
          let t4 ← st4.writeVreg vt (emitMany st2 (.simdLd4rLane q 1#2 0) rawIds).1
          let t5 ← t4.writeVreg (vt + 1#5) (emitMany s0 (.simdLd4rLane q 1#2 1) rawIds).1
          let t6 ← t5.writeVreg (vt + 2#5) (emitMany s1 (.simdLd4rLane q 1#2 2) rawIds).1
          t6.writeVreg (vt + 3#5) (emitMany s2 (.simdLd4rLane q 1#2 3) rawIds).1) = some st' := by
        simpa only [s3, s2, s1, s0, rawIds, st2, loadOp, bind, Option.bind, FnLiftState.pushOp] using hlift
      have hst'_rev : st'.revOps = (op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta) ++ st.revOps := by
        cases hwb : applyWbOpt s3 wb? with
        | none => simp [hwb] at hlift'
        | some st4 =>
          simp only [hwb, bind, Option.bind, FnLiftState.writeVreg, Option.some.injEq] at hlift'
          rw [← hlift']; dsimp only; rw [(applyWbOpt_meta hwb).1]
          simp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, pr1.revOps_eq, List.cons_append, op3, op2, op1, op0]
      have hdelta : delta = op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta :=
        List.append_cancel_right (hrev.symm.trans hst'_rev)
      rw [hdelta] at hwp
      simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
        pr1.run env P (loadOp :: op0 :: op1 :: op2 :: op3 :: opsTail) k hrel hwp
      have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
        framePrivateOwn_mono_env hpres01 hrel.slots_wf
      refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
      dsimp only [wpOpStep, loadOp] at hs
      rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
      rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
      let v0 := decodeLoadVal .X64 false true bs
      let env2 := v0 :: env1
      have hrel2 := fnStateRel_pushOp hrel1 loadOp v0
      have hpres12 : ∀ id, id < st1.nextId → envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
        fun id hid => envGet_cons_succ v0 env1 st1.nextId id hid
      have hwb2 := wbRel_mono (Nat.le_succ _) hpres12 hwb_ok1
      obtain ⟨env6, rb', hfin, hrel', hp26, hsl', hwp6⟩ :=
        h4step 1#2 st2 rawIds [v0] env2 bs (ptsTo (rb.readReg64 rn) dq bs ∗ R) rfl hrel2
          (Nat.le_succ _) pr1.slots_eq (fun _ _ => .inr trivial) hwb2
          (by simp [rawIds, st2, FnLiftState.pushOp])
          (by simp [rawIds, st2, FnLiftState.pushOp, env2, toDeBruijn, envGet])
          (fun s hs => by
            change Val.v128 (replicateSimdElem q .H16 (((((word64OfBytesLE bs 0).zeroExtend 128) >>> (s * 16)).truncate 16).zeroExtend 64)) =
              Val.v128 (replicateSimdElem q .H16 ((word16OfBytesLE bs (s * 2)).zeroExtend 64))
            rw [word64_extract_h16 bs s hs])
          hlift' hwp2
      have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env6 st'.nextId st'.slots atomBase := by
        rw [hsl']
        exact framePrivateOwn_mono_env (fun id hid => by
          rw [hp26 id (Nat.lt_succ_of_lt hid), hpres12 id hid]) (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
      refine step_fnLdr_exact hctx hatom_align hchk hsp rfl hblen hfin hQ ?_
      refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
        (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
      exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
        (hcont env6 _ rb' hrel' hwp6)
    · let loadOp : Op := .loadQ (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      let rawIds := [st1.nextId]
      let s0 := (emitMany st2 (.simdLd4rLane q 2#2 0) rawIds).2
      let s1 := (emitMany s0 (.simdLd4rLane q 2#2 1) rawIds).2
      let s2 := (emitMany s1 (.simdLd4rLane q 2#2 2) rawIds).2
      let s3 := (emitMany s2 (.simdLd4rLane q 2#2 3) rawIds).2
      let op0 : Op := .pure (.simdLd4rLane q 2#2 0) (rawIds.map (toDeBruijn st2.nextId))
      let op1 : Op := .pure (.simdLd4rLane q 2#2 1) (rawIds.map (toDeBruijn s0.nextId))
      let op2 : Op := .pure (.simdLd4rLane q 2#2 2) (rawIds.map (toDeBruijn s1.nextId))
      let op3 : Op := .pure (.simdLd4rLane q 2#2 3) (rawIds.map (toDeBruijn s2.nextId))
      have hlift' : (do
          let st4 ← applyWbOpt s3 wb?
          let t4 ← st4.writeVreg vt (emitMany st2 (.simdLd4rLane q 2#2 0) rawIds).1
          let t5 ← t4.writeVreg (vt + 1#5) (emitMany s0 (.simdLd4rLane q 2#2 1) rawIds).1
          let t6 ← t5.writeVreg (vt + 2#5) (emitMany s1 (.simdLd4rLane q 2#2 2) rawIds).1
          t6.writeVreg (vt + 3#5) (emitMany s2 (.simdLd4rLane q 2#2 3) rawIds).1) = some st' := by
        simpa only [s3, s2, s1, s0, rawIds, st2, loadOp, bind, Option.bind, FnLiftState.pushOp] using hlift
      have hst'_rev : st'.revOps = (op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta) ++ st.revOps := by
        cases hwb : applyWbOpt s3 wb? with
        | none => simp [hwb] at hlift'
        | some st4 =>
          simp only [hwb, bind, Option.bind, FnLiftState.writeVreg, Option.some.injEq] at hlift'
          rw [← hlift']; dsimp only; rw [(applyWbOpt_meta hwb).1]
          simp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, pr1.revOps_eq, List.cons_append, op3, op2, op1, op0]
      have hdelta : delta = op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta :=
        List.append_cancel_right (hrev.symm.trans hst'_rev)
      rw [hdelta] at hwp
      simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
        pr1.run env P (loadOp :: op0 :: op1 :: op2 :: op3 :: opsTail) k hrel hwp
      have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
        framePrivateOwn_mono_env hpres01 hrel.slots_wf
      refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
      dsimp only [wpOpStep, loadOp] at hs
      rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
      rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
      let v0 := Val.v128 (word128OfBytesLE bs 0)
      let env2 := v0 :: env1
      have hrel2 := fnStateRel_pushOp hrel1 loadOp v0
      have hpres12 : ∀ id, id < st1.nextId → envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
        fun id hid => envGet_cons_succ v0 env1 st1.nextId id hid
      have hwb2 := wbRel_mono (Nat.le_succ _) hpres12 hwb_ok1
      obtain ⟨env6, rb', hfin, hrel', hp26, hsl', hwp6⟩ :=
        h4step 2#2 st2 rawIds [v0] env2 bs (ptsTo (rb.readReg64 rn) dq bs ∗ R) rfl hrel2
          (Nat.le_succ _) pr1.slots_eq (fun _ _ => .inr trivial) hwb2
          (by simp [rawIds, st2, FnLiftState.pushOp])
          (by simp [rawIds, st2, FnLiftState.pushOp, env2, toDeBruijn, envGet])
          (fun s hs => by
            change Val.v128 (replicateSimdElem q .W32 (((word128OfBytesLE bs 0 >>> (s * 32)).truncate 32).zeroExtend 64)) =
              Val.v128 (replicateSimdElem q .W32 ((word32OfBytesLE bs (s * 4)).zeroExtend 64))
            rw [word128_extract_w32 bs s hs])
          hlift' hwp2
      have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env6 st'.nextId st'.slots atomBase := by
        rw [hsl']
        exact framePrivateOwn_mono_env (fun id hid => by
          rw [hp26 id (Nat.lt_succ_of_lt hid), hpres12 id hid]) (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
      refine step_fnLdr_exact hctx hatom_align hchk hsp rfl hblen hfin hQ ?_
      refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
        (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
      exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
        (hcont env6 _ rb' hrel' hwp6)
    · let loadOp : Op := .loadPairQ (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushPairOp loadOp).2
      let rawIds := [st1.nextId, st1.nextId + 1]
      let s0 := (emitMany st2 (.simdLd4rLane q 3#2 0) rawIds).2
      let s1 := (emitMany s0 (.simdLd4rLane q 3#2 1) rawIds).2
      let s2 := (emitMany s1 (.simdLd4rLane q 3#2 2) rawIds).2
      let s3 := (emitMany s2 (.simdLd4rLane q 3#2 3) rawIds).2
      let op0 : Op := .pure (.simdLd4rLane q 3#2 0) (rawIds.map (toDeBruijn st2.nextId))
      let op1 : Op := .pure (.simdLd4rLane q 3#2 1) (rawIds.map (toDeBruijn s0.nextId))
      let op2 : Op := .pure (.simdLd4rLane q 3#2 2) (rawIds.map (toDeBruijn s1.nextId))
      let op3 : Op := .pure (.simdLd4rLane q 3#2 3) (rawIds.map (toDeBruijn s2.nextId))
      have hlift' : (do
          let st4 ← applyWbOpt s3 wb?
          let t4 ← st4.writeVreg vt (emitMany st2 (.simdLd4rLane q 3#2 0) rawIds).1
          let t5 ← t4.writeVreg (vt + 1#5) (emitMany s0 (.simdLd4rLane q 3#2 1) rawIds).1
          let t6 ← t5.writeVreg (vt + 2#5) (emitMany s1 (.simdLd4rLane q 3#2 2) rawIds).1
          t6.writeVreg (vt + 3#5) (emitMany s2 (.simdLd4rLane q 3#2 3) rawIds).1) = some st' := by
        dsimp only [s3, s2, s1, s0, rawIds, st2, loadOp, bind, Option.bind, FnLiftState.pushPairOp] at hlift ⊢
        exact hlift
      have hst'_rev : st'.revOps = (op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta) ++ st.revOps := by
        cases hwb : applyWbOpt s3 wb? with
        | none => simp [hwb] at hlift'
        | some st4 =>
          simp only [hwb, bind, Option.bind, FnLiftState.writeVreg, Option.some.injEq] at hlift'
          rw [← hlift']; dsimp only; rw [(applyWbOpt_meta hwb).1]
          simp only [s3, s2, s1, s0, st2, emitMany, FnLiftState.pushOp, FnLiftState.pushPairOp, pr1.revOps_eq, List.cons_append, op3, op2, op1, op0]
      have hdelta : delta = op3 :: op2 :: op1 :: op0 :: loadOp :: pr1.delta :=
        List.append_cancel_right (hrev.symm.trans hst'_rev)
      rw [hdelta] at hwp
      simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
        pr1.run env P (loadOp :: op0 :: op1 :: op2 :: op3 :: opsTail) k hrel hwp
      have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
        framePrivateOwn_mono_env hpres01 hrel.slots_wf
      refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
      dsimp only [wpOpStep, loadOp] at hs
      rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
      rcases hs with ⟨dq, bs1, bs2, R, hlen1, hlen2, hQ, hwp2⟩
      let v0 := Val.v128 (word128OfBytesLE bs1 0)
      let v1 := Val.v128 (word128OfBytesLE bs2 0)
      let env2 := v1 :: v0 :: env1
      have hrel2 := fnStateRel_pushPairOp hrel1 loadOp v0 v1
      have hpres12 : ∀ id, id < st1.nextId → envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
        dsimp only [st2, FnLiftState.pushPairOp, env2]
        rw [envGet_cons_succ _ _ (st1.nextId + 1) id (Nat.lt_succ_of_lt hid), envGet_cons_succ _ _ st1.nextId id hid]
      have hwb2 := wbRel_mono (by dsimp only [st2, FnLiftState.pushPairOp]; omega) hpres12 hwb_ok1
      have hw64 := word64OfBytesLE_append_of_len16 bs1 bs2 hlen1
      have hx1 := word128_extract_x64 bs1
      have hx2 := word128_extract_x64 bs2
      obtain ⟨env6, rb', hfin, hrel', hp26, hsl', hwp6⟩ :=
        h4step 3#2 st2 rawIds [v0, v1] env2 (bs1 ++ bs2)
          (ptsTo (rb.readReg64 rn) dq bs1 ∗ ptsTo (rb.readReg64 rn + 16#64) dq bs2 ∗ R) rfl hrel2
          (by dsimp only [st2, FnLiftState.pushPairOp]; omega) pr1.slots_eq (fun _ _ => .inr trivial) hwb2
          (by simp [rawIds, st2, FnLiftState.pushPairOp])
          (by simp [rawIds, st2, FnLiftState.pushPairOp, env2, toDeBruijn, envGet])
          (fun s hs => by
            have hs' : s = 0 ∨ s = 1 ∨ s = 2 ∨ s = 3 := by omega
            rcases hs' with rfl | rfl | rfl | rfl
            · change Val.v128 (replicateSimdElem q .X64 ((word128OfBytesLE bs1 0).truncate 64)) =
                Val.v128 (replicateSimdElem q .X64 (word64OfBytesLE (bs1 ++ bs2) 0))
              rw [hx1.1, hw64.1]
            · change Val.v128 (replicateSimdElem q .X64 ((word128OfBytesLE bs1 0 >>> 64).truncate 64)) =
                Val.v128 (replicateSimdElem q .X64 (word64OfBytesLE (bs1 ++ bs2) 8))
              rw [hx1.2, hw64.2.1]
            · change Val.v128 (replicateSimdElem q .X64 ((word128OfBytesLE bs2 0).truncate 64)) =
                Val.v128 (replicateSimdElem q .X64 (word64OfBytesLE (bs1 ++ bs2) 16))
              rw [hx2.1, hw64.2.2.1]
            · change Val.v128 (replicateSimdElem q .X64 ((word128OfBytesLE bs2 0 >>> 64).truncate 64)) =
                Val.v128 (replicateSimdElem q .X64 (word64OfBytesLE (bs1 ++ bs2) 24))
              rw [hx2.2, hw64.2.2.2])
          hlift' hwp2
      have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
          framePrivateOwn pl lay rb0 env6 st'.nextId st'.slots atomBase := by
        rw [hsl']
        exact framePrivateOwn_mono_env (fun id hid => by
          rw [hp26 id (by dsimp only [st2, FnLiftState.pushPairOp]; omega), hpres12 id hid])
          (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
      refine step_fnLdrPair_exact (half := 16) hctx hatom_align hchk hsp rfl hlen1 hlen2 (by decide) hfin hQ ?_
      refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
        (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
      exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
        (hcont env6 _ rb' hrel' hwp6)

theorem liftFnInst_simdLdSt1Single_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {isLoad q postIdx : Bool} {rm : VReg} {opcode : BitVec 3} {sBit : Bool}
    {size : BitVec 2} {rn : Reg} {vt : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdLdSt1Single isLoad q postIdx rm opcode sBit size rn vt, reloc := .none } = true)
    (hlift : liftFnSimdLdSt1Single lay st isLoad q postIdx rm opcode sBit size rn vt = some st')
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
  have hsp : checkMemSPAligned (.simdLdSt1Single isLoad q postIdx rm opcode sBit size rn vt) rb = true :=
    fnStateRel_checkRegSPAligned hrel rn
  unfold liftFnSimdLdSt1Single at hlift
  by_cases hv : (!validSimdLdSt1Single opcode sBit size) = true
  · simp [hv] at hlift
  · have hvf : (!validSimdLdSt1Single opcode sBit size) = false := Bool.eq_false_iff.mpr hv
    simp only [hvf, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hlift
    let msz := simdLdSt1SingleMemWidth opcode size
    let idx := simdLdSt1SingleLaneIdx q opcode sBit size
    have hmsz_eq : simdLdSt1SingleWidth opcode size = msz := rfl
    cases ha : liftFnSimdMemAddr lay st rn postIdx rm msz.bytes with
    | none => simp only [msz] at ha; simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [msz] at ha; simp only [ha] at hlift
      have pr1 := liftFnSimdMemAddr_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha
      cases isLoad with
      | true =>
        simp only [↓reduceIte] at hlift
        cases hrv : st1.readVreg vt with
        | none => simp [hrv] at hlift
        | some oldV =>
          simp only [hrv] at hlift
          let loadOp : Op := .load msz false true (toDeBruijn st1.nextId addrId)
          let st2 := (st1.pushOp loadOp).2
          let setOp : Op := .pure (.simdSetLane msz.bytes idx) [toDeBruijn st2.nextId oldV, toDeBruijn st2.nextId st1.nextId]
          let st3 := (st2.emit2 (.simdSetLane msz.bytes idx) oldV st1.nextId).2
          have hlift' : (Option.bind (applyWbOpt st3 wb?) fun st4 =>
              st4.writeVreg vt (st2.emit2 (.simdSetLane msz.bytes idx) oldV st1.nextId).1) = some st' := hlift
          cases hwb : applyWbOpt st3 wb? with
          | none => simp [hwb] at hlift'
          | some st4 =>
            simp only [hwb, Option.bind, FnLiftState.writeVreg, Option.some.injEq] at hlift'
            have hst4_meta := applyWbOpt_meta hwb
            have hst'_rev : st'.revOps = (setOp :: loadOp :: pr1.delta) ++ st.revOps := by
              rw [← hlift']; dsimp only
              rw [hst4_meta.1]
              simp only [st3, st2, FnLiftState.emit2, FnLiftState.pushOp, pr1.revOps_eq, List.cons_append, setOp]
            have hdelta : delta = setOp :: loadOp :: pr1.delta :=
              List.append_cancel_right (hrev.symm.trans hst'_rev)
            rw [hdelta] at hwp
            simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
            obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
              pr1.run env P (loadOp :: setOp :: opsTail) k hrel hwp
            obtain ⟨hold_lt, hold_get⟩ := hrel1.vreg_ok vt oldV hrv
            have hfp1 : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase :=
              framePrivateOwn_mono_env hpres01 hrel.slots_wf
            refine reaches_wpOp_step (n' := st1.nextId) hfp1 hwp1 fun Q hs => ?_
            dsimp only [wpOpStep, loadOp] at hs
            rw [haddr_get1] at hs; dsimp only [Val.as64] at hs
            rcases hs with ⟨dq, bs, R, hblen, hQ, hwp2⟩
            have hdec64 : (decodeLoadVal msz false true bs).as64 = decodeMemSizedPure msz false bs 0 := by
              cases msz with
              | B8 => simp [decodeMemSizedPure, Val.as64]; cases bs <;> rfl
              | H16 | W32 | X64 => rfl
            let v0 := decodeLoadVal msz false true bs
            let res := setSimdLane (rb.readVReg128 vt) (msz.bytes * 8) idx ((decodeMemSizedPure msz false bs 0).zeroExtend 128)
            have hwp3 : wpOps callees (allocaBaseOf lay rb0.sp) opsTail (.v128 res :: v0 :: env1)
                (ptsTo (rb.readReg64 rn) dq bs ∗ R) k := by
              have hs' := wpOps_pure_inv hwp2
              have hidx0 : toDeBruijn st2.nextId st1.nextId = 0 := by
                dsimp only [st2, FnLiftState.pushOp, toDeBruijn]; omega
              have hold2 : envGet (v0 :: env1) (toDeBruijn st2.nextId oldV) = .v128 (rb.readVReg128 vt) := by
                dsimp only [st2, FnLiftState.pushOp]; rw [envGet_cons_succ _ _ _ _ hold_lt, hold_get]
              dsimp only [setOp, envGetList] at hs'
              rw [hold2, hidx0] at hs'
              dsimp only [envGet, List.getD, List.getElem?_cons_zero, Option.getD, evalPureOp, Val.as128] at hs'
              rw [hdec64] at hs'
              exact hs'
            let env3 := Val.v128 res :: v0 :: env1
            have hrel2 := fnStateRel_pushOp hrel1 loadOp v0
            have hrel3 := fnStateRel_pushOp hrel2 setOp (.v128 res)
            have hpres13 : ∀ id, id < st1.nextId →
                envGet env3 (toDeBruijn st3.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := fun id hid => by
              dsimp only [st3, st2, FnLiftState.emit2, FnLiftState.pushOp, env3]
              rw [envGet_cons_succ _ _ (st1.nextId + 1) id (Nat.lt_succ_of_lt hid),
                  envGet_cons_succ _ _ st1.nextId id hid]
            have hwb_ok3 := wbRel_mono (by dsimp only [st3, st2, FnLiftState.emit2, FnLiftState.pushOp]; omega)
              hpres13 hwb_ok1
            obtain ⟨hrel4, _, hn4, hsl4⟩ := fnSimdMemLoad_finish_wb hrel3 hwb hwb_ok3
            have hres_get : envGet env3 (toDeBruijn st4.nextId (st2.emit2 (.simdSetLane msz.bytes idx) oldV st1.nextId).1) = .v128 res := by
              rw [hn4]; dsimp only [st3, st2, FnLiftState.emit2, FnLiftState.pushOp, env3]
              exact envGet_cons_zero _ _ _
            have hrel' := fnWriteVreg_stateRel hrel4 (show st4.writeVreg vt _ = some st' from congrArg some hlift')
              (by rw [hn4]; dsimp only [st3, st2, FnLiftState.emit2, FnLiftState.pushOp]; omega) hres_get
            rw [writeVReg128_applyAddrWritebackPure_comm, applyAddrWritebackPure_simdMemWb] at hrel'
            have hhad : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (.simdLdSt1Single true q postIdx rm opcode sBit size rn vt) rb = some (rb.readReg64 rn, msz.bytes) := by
              simp [evalMemReadAddr?, hvf, hmsz_eq]
            have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
                (.simdLdSt1Single true q postIdx rm opcode sBit size rn vt) rb bs =
                some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                  if postIdx then
                    (rb.writeVReg128 vt res).writeReg64 rn
                      (rb.readReg64 rn + if rm == 31#5 then BitVec.ofNat 64 msz.bytes else rb.readReg64 (Reg.fromZRBits rm))
                  else rb.writeVReg128 vt res) := by
              dsimp only [evalMemReadFinish?]
              simp only [hvf, Bool.false_eq_true, ↓reduceIte, atomOff_add4]
              rfl
            have hfp2 : framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase := by
              rw [← hlift']; dsimp only; rw [hn4, hsl4]
              change framePrivateOwn pl lay rb0 env1 st1.nextId st.slots atomBase ⊢
                framePrivateOwn pl lay rb0 env3 st3.nextId st1.slots atomBase
              rw [pr1.slots_eq]
              exact framePrivateOwn_mono_env hpres13 (by rw [← pr1.slots_eq]; exact hrel1.slots_wf)
            refine step_fnLdr_exact hctx hatom_align hchk hsp hhad hblen hfin hQ ?_
            refine Reaches.conseq (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
              (sepConj_mono_right _ hfp2)))) (fun _ => Entails.rfl) ?_
            exact Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl)
              (hcont env3 _ _ hrel' hwp3)
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at hlift
        cases hrv : st1.readVreg vt with
        | none => simp [hrv] at hlift
        | some vId =>
          simp only [hrv] at hlift
          let getOp : Op := .pure (.simdGetLane msz.bytes idx) [toDeBruijn st1.nextId vId]
          let st2 := (st1.emit1 (.simdGetLane msz.bytes idx) vId).2
          let elemId := (st1.emit1 (.simdGetLane msz.bytes idx) vId).1
          let storeOp : Op := .store msz (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId elemId)
          have hst'_meta := applyWbOpt_meta hlift
          have hst2_rev : (st2.pushEffect storeOp).revOps = (storeOp :: getOp :: pr1.delta) ++ st.revOps := by
            simp only [st2, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.pushOp,
              pr1.revOps_eq, List.cons_append, getOp]
          have hdelta : delta = storeOp :: getOp :: pr1.delta :=
            List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
          rw [hdelta] at hwp
          simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
          obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
            pr1.run env P (getOp :: storeOp :: opsTail) k hrel hwp
          obtain ⟨_, hv_get⟩ := hrel1.vreg_ok vt vId hrv
          let lane64 := (getSimdLane (rb.readVReg128 vt) (msz.bytes * 8) idx).truncate 64
          let laneVal : Val := if msz.bytes == 8 then .i64 lane64 else .i32 (lane64.truncate 32)
          have hwp2 : wpOps callees (allocaBaseOf lay rb0.sp) (storeOp :: opsTail) (laneVal :: env1) P k := by
            have hs' := wpOps_pure_inv hwp1
            dsimp only [getOp, envGetList] at hs'
            rw [hv_get] at hs'
            exact hs'
          let env2 := laneVal :: env1
          have hrel2 := fnStateRel_pushOp hrel1 getOp laneVal
          have hpres12 : ∀ id, id < st1.nextId →
              envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
            fun id hid => envGet_cons_succ laneVal env1 st1.nextId id hid
          have hpres02 : ∀ id, id < st.nextId →
              envGet env2 (toDeBruijn st2.nextId id) = envGet env (toDeBruijn st.nextId id) := fun id hid => by
            rw [hpres12 id (Nat.lt_of_lt_of_le hid pr1.nextId_le), hpres01 id hid]
          have hwb_ok2 := wbRel_mono (Nat.le_succ _) hpres12 hwb_ok1
          have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
              (.simdLdSt1Single false q postIdx rm opcode sBit size rn vt) rb =
              some (rb.readReg64 rn, encodeMemSizedPure msz lane64,
                pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
                applyAddrWritebackPure rb (simdMemWb rb rn postIdx rm msz.bytes)) := by
            simp [evalMemWrite?, hvf, hmsz_eq, idx, lane64, applyAddrWritebackPure_simdMemWb]
          refine fnSimdMemStore_finish hctx hatom_align hchk hsp hrel hrel2 pr1.slots_eq hpres02
            hwb_ok2 hlift heval (length_encodeMemSizedPure msz lane64) hwp2 ?_ hcont
          intro Q hs
          dsimp only [wpOpStep, storeOp] at hs
          have haddr2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (rb.readReg64 rn) := by
            rw [hpres12 addrId haddr_lt, haddr_get1]
          have helem2 : envGet env2 (toDeBruijn st2.nextId elemId) = laneVal :=
            envGet_cons_zero laneVal env1 st1.nextId
          rw [haddr2, helem2] at hs
          dsimp only [Val.as64, laneVal] at hs
          rw [encodeStoreVal_simdGetLane] at hs
          exact hs

theorem liftFnInst_st1SinglePost_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q : Bool} {rm : VReg} {opcode : BitVec 3} {sBit : Bool}
    {size : BitVec 2} {rn : Reg} {vt : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .st1SinglePost q rm opcode sBit size rn vt, reloc := .none } = true)
    (hlift : liftFnSimdLdSt1Single lay st false q true rm opcode sBit size rn vt = some st')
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
  have hsp : checkMemSPAligned (.st1SinglePost q rm opcode sBit size rn vt) rb = true :=
    fnStateRel_checkRegSPAligned hrel rn
  unfold liftFnSimdLdSt1Single at hlift
  by_cases hv : (!validSimdLdSt1Single opcode sBit size) = true
  · simp [hv] at hlift
  · have hvf : (!validSimdLdSt1Single opcode sBit size) = false := Bool.eq_false_iff.mpr hv
    simp only [hvf, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hlift
    let msz := simdLdSt1SingleMemWidth opcode size
    let idx := simdLdSt1SingleLaneIdx q opcode sBit size
    have hmsz_eq : simdLdSt1SingleWidth opcode size = msz := rfl
    cases ha : liftFnSimdMemAddr lay st rn true rm msz.bytes with
    | none => simp only [msz] at ha; simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [msz] at ha; simp only [ha] at hlift
      have pr1 := liftFnSimdMemAddr_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha
      cases hrv : st1.readVreg vt with
      | none => simp [hrv] at hlift
      | some vId =>
        simp only [hrv] at hlift
        let getOp : Op := .pure (.simdGetLane msz.bytes idx) [toDeBruijn st1.nextId vId]
        let st2 := (st1.emit1 (.simdGetLane msz.bytes idx) vId).2
        let elemId := (st1.emit1 (.simdGetLane msz.bytes idx) vId).1
        let storeOp : Op := .store msz (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId elemId)
        have hst'_meta := applyWbOpt_meta hlift
        have hst2_rev : (st2.pushEffect storeOp).revOps = (storeOp :: getOp :: pr1.delta) ++ st.revOps := by
          simp only [st2, FnLiftState.pushEffect, FnLiftState.emit1, FnLiftState.pushOp,
            pr1.revOps_eq, List.cons_append, getOp]
        have hdelta : delta = storeOp :: getOp :: pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (hst'_meta.1.trans hst2_rev))
        rw [hdelta] at hwp
        simp only [List.reverse_cons, List.append_assoc, List.singleton_append] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_get1, hwb_ok1⟩, hwp1⟩ :=
          pr1.run env P (getOp :: storeOp :: opsTail) k hrel hwp
        obtain ⟨_, hv_get⟩ := hrel1.vreg_ok vt vId hrv
        let lane64 := (getSimdLane (rb.readVReg128 vt) (msz.bytes * 8) idx).truncate 64
        let laneVal : Val := if msz.bytes == 8 then .i64 lane64 else .i32 (lane64.truncate 32)
        have hwp2 : wpOps callees (allocaBaseOf lay rb0.sp) (storeOp :: opsTail) (laneVal :: env1) P k := by
          have hs' := wpOps_pure_inv hwp1
          dsimp only [getOp, envGetList] at hs'
          rw [hv_get] at hs'
          exact hs'
        let env2 := laneVal :: env1
        have hrel2 := fnStateRel_pushOp hrel1 getOp laneVal
        have hpres12 : ∀ id, id < st1.nextId →
            envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id) :=
          fun id hid => envGet_cons_succ laneVal env1 st1.nextId id hid
        have hpres02 : ∀ id, id < st.nextId →
            envGet env2 (toDeBruijn st2.nextId id) = envGet env (toDeBruijn st.nextId id) := fun id hid => by
          rw [hpres12 id (Nat.lt_of_lt_of_le hid pr1.nextId_le), hpres01 id hid]
        have hwb_ok2 := wbRel_mono (Nat.le_succ _) hpres12 hwb_ok1
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.st1SinglePost q rm opcode sBit size rn vt) rb =
            some (rb.readReg64 rn, encodeMemSizedPure msz lane64,
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
              applyAddrWritebackPure rb (simdMemWb rb rn true rm msz.bytes)) := by
          simp only [evalMemWrite?, hvf, Bool.false_eq_true, ↓reduceIte, st1SinglePostPayload_eq,
            hmsz_eq, idx, lane64, applyAddrWritebackPure_simdMemWb, atomOff_add4]
        refine fnSimdMemStore_finish hctx hatom_align hchk hsp hrel hrel2 pr1.slots_eq hpres02
          hwb_ok2 hlift heval (length_encodeMemSizedPure msz lane64) hwp2 ?_ hcont
        intro Q hs
        dsimp only [wpOpStep, storeOp] at hs
        have haddr2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 (rb.readReg64 rn) := by
          rw [hpres12 addrId haddr_lt, haddr_get1]
        have helem2 : envGet env2 (toDeBruijn st2.nextId elemId) = laneVal :=
          envGet_cons_zero laneVal env1 st1.nextId
        rw [haddr2, helem2] at hs
        dsimp only [Val.as64, laneVal] at hs
        rw [encodeStoreVal_simdGetLane] at hs
        exact hs

end VDec.Lift
