/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnFrameMemSound
public import ProofLib.VDec.Lift.FnInstDelta
import ProofLib.VDec.Lift.FnAtomicSound
import ProofLib.VDec.Lift.FnSimdMemSound
import ProofLib.VDec.Lift.FnStackProbeSound
import ProofLib.VDec.Lift.LeafAluSound
import ProofLib.Pure.Align

/-!
# Function-Level Relocated Call/ADRP Soundness & Instruction Dispatcher (`VDec.Lift.FnInstSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftFnInst_sound`: complete single-instruction forward simulation for `FnMachInst`
    (pure ALU, symbolic `sp`/`mov`, SIMD/NEON, private slot `ldr`/`str`/`stp`/`ldp`,
    general `ldr`/`str`/`ldp`/`stp`, `.adrpAdd`, and `.call26` via `CalleeAbiEnv`).
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Relocated Symbol Addressing (`adrpAdd`) & Direct Call (`.call26`) Soundness -/

private theorem atomOff_add8 (base : BitVec 64) (off : Nat) :
    (base + BitVec.ofNat 64 off) + 8#64 = base + BitVec.ofNat 64 (off + 8) := by
  rw [BitVec.add_assoc, ← BitVec.ofNat_add]

private theorem liftFnInst_adrpAdd_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {addend : Int} {rd : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .adrpAdd symId target addend rd } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .adrpAdd symId target addend rd } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .adrpAdd symId target addend rd } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 8))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, rdBits, r, hpair, hrd_eq, hrtgt, hradd⟩ := checkFnMachInst_adrpAdd_spec hchk
  have hsym_sig : symSigs[symId]? = some (target, 0, 0) := by
    simpa [checkFnMachInstSym] using hchkSym
  have hsym_addr : callees.symAddr symId = pl.targetBase target :=
    hcallees.symAddr_ok symId target 0 0 hsym_sig
  unfold liftFnInst at hlift; dsimp only at hlift
  obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
  have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
  obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
    fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
  have hval_res : envGet env1 (toDeBruijn (st.emit0 (.symAddr symId addend)).2.nextId
      (st.emit0 (.symAddr symId addend)).1) = .i64 (pl.resolveTarget r.target r.addend) := by
    rw [hval1]
    dsimp only [evalPureOp]
    rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
  have hrel' := fnWriteGpr_stateRel (v := pl.resolveTarget r.target r.addend) hrel1 hlift hv1
    (by simpa [symValDenotes64] using hval_res)
  have hpriv : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) := by
    rw [hn, hsl]; dsimp only [FnLiftState.emit0, FnLiftState.pushOp]
    exact framePrivateOwn_mono_env hpres1 hrel.slots_wf
  refine step_atom_adrpAdd hctx hpair hatom_align ?_
  rw [atomOff_add8, hrd_eq]
  have hent : ctx ∗ regsOwn (rb.writeReg64 rd (pl.resolveTarget r.target r.addend)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
      ctx ∗ regsOwn (rb.writeReg64 rd (pl.resolveTarget r.target r.addend)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P :=
    sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ hpriv)))
  exact Reaches.conseq hent (fun _ => Entails.rfl) (hcont env1 P _ hrel' hwp1)

private theorem fnReadGpr_spec {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st : FnLiftState} {env : List Val} {rb : MachineRegs} {r : Reg} {sv : SymVal}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (h : st.readGpr r = some sv) :
    r ≠ .sp ∧ symValWf st.nextId sv ∧ symValDenotes64 pl rb0 env st.nextId sv (rb.readReg64 r) atomBase := by
  cases r with
  | sp | xzr => simp [FnLiftState.readGpr] at h
  | gpr idx =>
    unfold FnLiftState.readGpr at h
    by_cases hlt : idx.toNat < 31
    · simp only [decide_eq_true hlt, ↓reduceIte] at h
      exact ⟨(by intro hc; cases hc), hrel.gpr_ok idx sv hlt h⟩
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at h; cases h

private theorem decodeLo12MemWord?_ldr_target {scale : Nat} {w0 : BitVec 32} {target : BitVec 64}
    {rw : RegWidth} {mw : MemWidth} {signed : Bool} {rt rn : Reg}
    (h : Carbon.decodeLo12MemWord? scale w0 0#64 = some (.ldr rw mw signed rt (.Offset rn 0#64))) :
    Carbon.decodeLo12MemWord? scale w0 target =
      some (.ldr rw mw signed rt (.Offset rn (target &&& 0xfff#64))) := by
  unfold Carbon.decodeLo12MemWord? at h ⊢
  dsimp only at h ⊢
  split at h
  · rename_i h39
    simp only [h39, ↓reduceIte]
    split at h
    · rename_i hcond
      simp only [hcond, ↓reduceIte]
      have hsc_lt : scale < 4 := by
        simp only [Bool.and_eq_true, beq_iff_eq] at hcond
        rw [← hcond.1]; exact ((w0 &&& 0xffc00000#32).extractLsb' 30 2).isLt
      have hopc_lt : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat < 4 :=
        ((w0 &&& 0xffc00000#32).extractLsb' 22 2).isLt
      rcases scale with _ | _ | _ | _ | _ <;> try omega
      all_goals
        match h_opc : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat with
        | 0 | 1 | 2 | 3 =>
          rw [h_opc] at h
          simp only [Arm64.mkLoadStoreInst] at h ⊢
          cases h <;> rfl
        | n + 4 => omega
    · cases h
  · split at h
    · split at h
      · split at h
        · split at h <;> cases h
        · cases h
      · cases h
    · cases h

private theorem decodeLo12MemWord?_str_target {scale : Nat} {w0 : BitVec 32} {target : BitVec 64}
    {mw : MemWidth} {rt rn : Reg}
    (h : Carbon.decodeLo12MemWord? scale w0 0#64 = some (.str mw rt (.Offset rn 0#64))) :
    Carbon.decodeLo12MemWord? scale w0 target =
      some (.str mw rt (.Offset rn (target &&& 0xfff#64))) := by
  unfold Carbon.decodeLo12MemWord? at h ⊢
  dsimp only at h ⊢
  split at h
  · rename_i h39
    simp only [h39, ↓reduceIte]
    split at h
    · rename_i hcond
      simp only [hcond, ↓reduceIte]
      have hsc_lt : scale < 4 := by
        simp only [Bool.and_eq_true, beq_iff_eq] at hcond
        rw [← hcond.1]; exact ((w0 &&& 0xffc00000#32).extractLsb' 30 2).isLt
      have hopc_lt : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat < 4 :=
        ((w0 &&& 0xffc00000#32).extractLsb' 22 2).isLt
      rcases scale with _ | _ | _ | _ | _ <;> try omega
      all_goals
        match h_opc : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat with
        | 0 | 1 | 2 | 3 =>
          rw [h_opc] at h
          simp only [Arm64.mkLoadStoreInst] at h ⊢
          cases h <;> rfl
        | n + 4 => omega
    · cases h
  · split at h
    · split at h
      · split at h
        · split at h <;> cases h
        · cases h
      · cases h
    · cases h

private theorem decodeLo12MemWord?_ldrSimd_target {scale : Nat} {w0 : BitVec 32} {target : BitVec 64}
    {sz : SimdMemSize} {vt : VReg} {rn : Reg}
    (h : Carbon.decodeLo12MemWord? scale w0 0#64 = some (.ldrSimd sz vt (.Offset rn 0#64))) :
    Carbon.decodeLo12MemWord? scale w0 target =
      some (.ldrSimd sz vt (.Offset rn (target &&& 0xfff#64))) := by
  unfold Carbon.decodeLo12MemWord? at h ⊢
  dsimp only at h ⊢
  split at h
  · rename_i h39
    split at h
    · rename_i hcond
      have hsc_lt : scale < 4 := by
        simp only [Bool.and_eq_true, beq_iff_eq] at hcond
        rw [← hcond.1]; exact ((w0 &&& 0xffc00000#32).extractLsb' 30 2).isLt
      have hopc_lt : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat < 4 :=
        ((w0 &&& 0xffc00000#32).extractLsb' 22 2).isLt
      rcases scale with _ | _ | _ | _ | _ <;> try omega
      all_goals
        match h_opc : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat with
        | 0 | 1 | 2 | 3 => rw [h_opc] at h; simp only [Arm64.mkLoadStoreInst] at h; cases h
        | n + 4 => omega
    · cases h
  · rename_i hnot39
    simp only [hnot39]
    split at h
    · rename_i h3d
      simp only [h3d, ↓reduceIte]
      split at h
      · split at h
        · rename_i hsc
          simp only [hsc, ↓reduceIte]
          split at h
          · rename_i his
            simp only [his, ↓reduceIte]
            cases h; rfl
          · cases h
        · cases h
      · cases h
    · cases h

private theorem decodeLo12MemWord?_strSimd_target {scale : Nat} {w0 : BitVec 32} {target : BitVec 64}
    {sz : SimdMemSize} {vt : VReg} {rn : Reg}
    (h : Carbon.decodeLo12MemWord? scale w0 0#64 = some (.strSimd sz vt (.Offset rn 0#64))) :
    Carbon.decodeLo12MemWord? scale w0 target =
      some (.strSimd sz vt (.Offset rn (target &&& 0xfff#64))) := by
  unfold Carbon.decodeLo12MemWord? at h ⊢
  dsimp only at h ⊢
  split at h
  · rename_i h39
    split at h
    · rename_i hcond
      have hsc_lt : scale < 4 := by
        simp only [Bool.and_eq_true, beq_iff_eq] at hcond
        rw [← hcond.1]; exact ((w0 &&& 0xffc00000#32).extractLsb' 30 2).isLt
      have hopc_lt : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat < 4 :=
        ((w0 &&& 0xffc00000#32).extractLsb' 22 2).isLt
      rcases scale with _ | _ | _ | _ | _ <;> try omega
      all_goals
        match h_opc : ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat with
        | 0 | 1 | 2 | 3 => rw [h_opc] at h; simp only [Arm64.mkLoadStoreInst] at h; cases h
        | n + 4 => omega
    · cases h
  · rename_i hnot39
    simp only [hnot39]
    split at h
    · rename_i h3d
      simp only [h3d, ↓reduceIte]
      split at h
      · split at h
        · rename_i hsc
          simp only [hsc, ↓reduceIte]
          split at h
          · cases h
          · rename_i his
            simp only [his]
            cases h; rfl
        · cases h
      · cases h
    · cases h

private theorem encodeStoreVal_eq_encodeMemSizedPure_sub'' (sz : MemWidth) (v : BitVec 64)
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

private theorem encodeStoreVal_length'' (sz : MemWidth) (v : Val) :
    (encodeStoreVal sz v).length = sz.bytes := by
  cases sz <;> simp [encodeStoreVal, MemWidth.bytes, Arm64.leBytes16, Arm64.leBytes32, Arm64.leBytes64]

private theorem decodeLoadVal_eq_decodeMemSizedPure'' (rw : RegWidth) (sz : MemWidth) (signed : Bool)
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

private theorem liftFnInst_adrpPage_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {addend : Int} {rd : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .adrpPage symId target addend rd } allowGot = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .adrpPage symId target addend rd } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, r, hreloc, hrkind, hrtgt, hradd, hstand, hw0, hrd_eq, _⟩ :=
    checkFnMachInst_adrpPage_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
    subst hd
    have hrel' := fnWriteGpr_stateRel
      (v := Arm64.Obj.pageOf (pl.resolveTarget r.target r.addend))
      hrel hlift trivial (by simp [symValDenotes64, hrtgt, hradd])
    refine step_atom_single_adrp hctx hreloc hrkind hstand hw0 hatom_align ?_
    rw [atomOff_add4, hrd_eq, ← hn, ← hsl]
    exact hcont env P _ hrel' hwp
  · cases hlift

private theorem liftFnInst_adrAnchor_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {anchorOff : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .adrAnchor anchorOff } allowGot = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .adrAnchor anchorOff } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec, rd, imm, hinst_eq, htarget, _, _⟩ :=
    checkFnMachInst_adrAnchor_spec hchk
  subst hinst_eq
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
    subst hd
    have hpc_eq : (pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm =
        pl.atomAddr atom.id + BitVec.ofNat 64 anchorOff := by
      rw [BitVec.add_assoc, htarget]
    have hrel' := fnWriteGpr_stateRel
      (v := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm)
      hrel hlift trivial (by dsimp only [symValDenotes64]; exact hpc_eq)
    have heval : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.adr false rd imm) rb =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
              rb.writeReg64 rd ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm)) := by
      dsimp only [evalPureInstr?, evalAdrPure]
      rw [atomOff_add4]; simp only [Bool.false_eq_true, ↓reduceIte]
    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec heval ?_
    rw [← hn, ← hsl]
    exact hcont env P _ hrel' hwp
  · cases hlift

private theorem liftFnInst_addLo12_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {addend : Int} {rd rn : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .addLo12 symId target addend rd rn } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .addLo12 symId target addend rd rn } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .addLo12 symId target addend rd rn } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, r, hreloc, hrkind, hrtgt, hradd, hstand, hw0, hrd_eq, hrn_eq, _, _⟩ :=
    checkFnMachInst_addLo12_spec hchk
  have hsym_sig : symSigs[symId]? = some (target, 0, 0) := by
    simpa [checkFnMachInstSym] using hchkSym
  have hsym_addr : callees.symAddr symId = pl.targetBase target :=
    hcallees.symAddr_ok symId target 0 0 hsym_sig
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i hcond
    simp only [Bool.and_eq_true, beq_iff_eq] at hcond
    have hrn_page : st.readGpr rn = some (.symPage symId target addend) := hcond.2
    obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
    dsimp only [symValDenotes64] at hrn_val
    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
    obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    have hval_res : envGet env1 (toDeBruijn (st.emit0 (.symAddr symId addend)).2.nextId
        (st.emit0 (.symAddr symId addend)).1) = .i64 (pl.resolveTarget r.target r.addend) := by
      rw [hval1]
      dsimp only [evalPureOp]
      rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
    have hsum : rb.readReg64 rn + Arm64.Obj.lo12Of (pl.resolveTarget r.target r.addend) =
        pl.resolveTarget r.target r.addend := by
      rw [hrn_val, ← hrtgt, ← hradd, Carbon.Pure.pageOf_add_lo12Of]
    have hrel' := fnWriteGpr_stateRel (v := pl.resolveTarget r.target r.addend) hrel1 hlift hv1
      (by simpa [symValDenotes64] using hval_res)
    have hpriv : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
        framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) := by
      rw [hn, hsl]; dsimp only [FnLiftState.emit0, FnLiftState.pushOp]
      exact framePrivateOwn_mono_env hpres1 hrel.slots_wf
    refine step_atom_single_addLo12 hctx hreloc hrkind hstand hw0 hatom_align ?_
    rw [atomOff_add4, hrd_eq, hrn_eq, hsum]
    have hent : ctx ∗ regsOwn (rb.writeReg64 rd (pl.resolveTarget r.target r.addend)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
        ctx ∗ regsOwn (rb.writeReg64 rd (pl.resolveTarget r.target r.addend)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P :=
      sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ hpriv)))
    exact Reaches.conseq hent (fun _ => Entails.rfl) (hcont env1 P _ hrel' hwp1)
  · cases hlift

private theorem liftFnInst_gotPair_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {rd : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : ctx ⊢ GotSlotFrozen pl target)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .gotPair symId target rd } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .gotPair symId target rd } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .gotPair symId target rd } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 8))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, rdBits, r, hpair, hrd_eq, hrtgt, _⟩ := checkFnMachInst_gotPair_spec hchk
  have hsym_addr : callees.symAddr symId = pl.targetBase target := by
    unfold checkFnMachInstSym at hchkSym
    cases hget : symSigs[symId]? with
    | none => simp [hget] at hchkSym
    | some triple =>
      rcases triple with ⟨t, ac, rc⟩
      simp only [hget, beq_iff_eq] at hchkSym
      subst hchkSym
      exact hcallees.symAddr_ok symId t ac rc hget
  unfold liftFnInst at hlift; dsimp only at hlift
  obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
  have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId 0)
  obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
    fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
  have hval_res : envGet env1 (toDeBruijn (st.emit0 (.symAddr symId 0)).2.nextId
      (st.emit0 (.symAddr symId 0)).1) = .i64 (pl.targetBase r.target) := by
    rw [hval1]
    dsimp only [evalPureOp]
    rw [hsym_addr, hrtgt]
    simp
  have hrel' := fnWriteGpr_stateRel (v := pl.targetBase r.target) hrel1 hlift hv1
    (by simpa [symValDenotes64] using hval_res)
  have hpriv : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) := by
    rw [hn, hsl]; dsimp only [FnLiftState.emit0, FnLiftState.pushOp]
    exact framePrivateOwn_mono_env hpres1 hrel.slots_wf
  refine step_atom_gotPair hctx (hrtgt.symm ▸ hgot) hpair hatom_align ?_
  rw [atomOff_add8, hrd_eq]
  have hent : ctx ∗ regsOwn (rb.writeReg64 rd (pl.targetBase r.target)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
      ctx ∗ regsOwn (rb.writeReg64 rd (pl.targetBase r.target)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P :=
    sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ hpriv)))
  exact Reaches.conseq hent (fun _ => Entails.rfl) (hcont env1 P _ hrel' hwp1)

private theorem liftFnInst_adrGotPage_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {rd : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .adrGotPage symId target rd } allowGot = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .adrGotPage symId target rd } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, r, hreloc, hrkind, hrtgt, _, hstand, hw0, hrd_eq, _⟩ :=
    checkFnMachInst_adrGotPage_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
    subst hd
    have hrel' := fnWriteGpr_stateRel
      (v := Arm64.Obj.pageOf (pl.gotSlot r.target))
      hrel hlift trivial (by simp [symValDenotes64, hrtgt])
    refine step_atom_single_adrpGot hctx hreloc hrkind hstand hw0 hatom_align ?_
    rw [atomOff_add4, hrd_eq, ← hn, ← hsl]
    exact hcont env P _ hrel' hwp
  · cases hlift

private theorem liftFnInst_ld64GotLo12_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {rt rn : Reg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : ctx ⊢ GotSlotFrozen pl target)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .ld64GotLo12 symId target rt rn } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .ld64GotLo12 symId target rt rn } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .ld64GotLo12 symId target rt rn } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, r, hreloc, hrkind, hrtgt, _, hstand, hw0, hrt_eq, hrn_eq, _, hrn_ne_sp⟩ :=
    checkFnMachInst_ld64GotLo12_spec hchk
  have hsym_addr : callees.symAddr symId = pl.targetBase target := by
    unfold checkFnMachInstSym at hchkSym
    cases hget : symSigs[symId]? with
    | none => simp [hget] at hchkSym
    | some triple =>
      rcases triple with ⟨t, ac, rc⟩
      simp only [hget, beq_iff_eq] at hchkSym
      subst hchkSym
      exact hcallees.symAddr_ok symId t ac rc hget
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i hcond
    simp only [Bool.and_eq_true, beq_iff_eq] at hcond
    have hrn_page : st.readGpr rn = some (.gotPage symId target) := hcond.2
    obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
    dsimp only [symValDenotes64] at hrn_val
    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId 0)
    obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    have hval_res : envGet env1 (toDeBruijn (st.emit0 (.symAddr symId 0)).2.nextId
        (st.emit0 (.symAddr symId 0)).1) = .i64 (pl.targetBase r.target) := by
      rw [hval1]
      dsimp only [evalPureOp]
      rw [hsym_addr, hrtgt]
      simp
    have hrel' := fnWriteGpr_stateRel (v := pl.targetBase r.target) hrel1 hlift hv1
      (by simpa [symValDenotes64] using hval_res)
    have hpriv : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
        framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) := by
      rw [hn, hsl]; dsimp only [FnLiftState.emit0, FnLiftState.pushOp]
      exact framePrivateOwn_mono_env hpres1 hrel.slots_wf
    refine step_atom_single_gotLdr hctx (hrtgt.symm ▸ hgot) hreloc hrkind hstand hw0
      (by rwa [hrn_eq]) (by rw [hrn_eq, hrn_val, hrtgt]) hatom_align ?_
    rw [atomOff_add4, hrt_eq]
    have hent : ctx ∗ regsOwn (rb.writeReg64 rt (pl.targetBase r.target)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
        ctx ∗ regsOwn (rb.writeReg64 rt (pl.targetBase r.target)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P :=
      sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ hpriv)))
    exact Reaches.conseq hent (fun _ => Entails.rfl) (hcont env1 P _ hrel' hwp1)
  · cases hlift

private theorem liftFnInst_ldstLo12_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {addend : Int}
    {kind : Arm64.Obj.RelocKind}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .ldstLo12 symId target addend kind } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .ldstLo12 symId target addend kind } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .ldstLo12 symId target addend kind } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, _, scale, r, hscale, hreloc, hrkind, hrtgt, hradd, hstand, hdec0, hlo12⟩ :=
    checkFnMachInst_ldstLo12_spec hchk
  have hsym_sig : symSigs[symId]? = some (target, 0, 0) := by
    simpa [checkFnMachInstSym] using hchkSym
  have hsym_addr : callees.symAddr symId = pl.targetBase target :=
    hcallees.symAddr_ok symId target 0 0 hsym_sig
  let t : BitVec 64 := pl.resolveTarget r.target r.addend
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · next rw mw signed rt rn =>
    split at hlift
    · rename_i hcond
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      have hrn_page : st.readGpr rn = some (.symPage symId target addend) := hcond.2
      obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
      dsimp only [symValDenotes64] at hrn_val
      have hea_eq : rb.readReg64 rn + (t &&& 0xfff#64) = t := by
        rw [hrn_val, ← hrtgt, ← hradd]
        exact Carbon.Pure.pageOf_add_lo12Of t
      let st1 := (st.emit0 (.symAddr symId addend)).2
      let addrId := (st.emit0 (.symAddr symId addend)).1
      let out64 : Bool := rw == .W64
      let loadOp : Op := .load mw signed out64 (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
      have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
      have hdeq : delta = [loadOp] ++ pr1.delta :=
        List.append_cancel_right (hrev.symm.trans (by
          rw [hwr]; dsimp only [FnLiftState.pushOp]; rw [pr1.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_val⟩, hwp1⟩ :=
        fnPureRun_exec pr1 pr1.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
      refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
      have haddr_t : envGet env1 (toDeBruijn st1.nextId addrId) = .i64 t := by
        rw [haddr_val]; dsimp only [evalPureOp, t]
        rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
      dsimp only [wpOpStep, loadOp] at hwp1
      rw [haddr_t] at hwp1
      dsimp only [Val.as64] at hwp1
      rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
      let env2 := decodeLoadVal mw signed out64 bs :: env1
      have hrel2 : FnStateRel pl lay rb0 st2 env2 rb (pl.atomAddr atom.id) := fnStateRel_pushOp hrel1 loadOp _
      have hdec_eq := decodeLoadVal_eq_decodeMemSizedPure'' rw mw signed bs
      have hval_at : envGet env2 (toDeBruijn st2.nextId st1.nextId) = decodeLoadVal mw signed out64 bs :=
        envGet_cons_zero _ _ _
      have hrel' := fnStateRel_writeGprW (val64 := decodeMemSizedPure mw signed bs 0) hrel2 hlift
        (by dsimp only [st2, st1, FnLiftState.pushOp, FnLiftState.emit0]; omega)
        (by cases rw <;> (dsimp only [FnLiftState.pushOp]; rw [hval_at]; exact hdec_eq))
      have hpres02 : ∀ id, id < st.nextId →
          envGet env2 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
        intro id hid
        rw [hn]
        have hid1 : id < st1.nextId := Nat.lt_of_lt_of_le hid pr1.nextId_le
        exact (envGet_cons_succ _ env1 st1.nextId id hid1).trans (hpres01 id hid)
      have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) := by
        rw [hsl]; dsimp only [st2, st1, FnLiftState.pushOp, FnLiftState.emit0]
        exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
      have hsp_ok : checkMemSPAligned (.ldr rw mw signed rt (.Offset rn (t &&& 0xfff#64))) rb = true :=
        fnStateRel_checkAddrSPAligned hrel _
      have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldr rw mw signed rt (.Offset rn (t &&& 0xfff#64))) rb = some (t, mw.bytes) := by
        simp [evalMemReadAddr?, evalAddrModePure, hea_eq]
      have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldr rw mw signed rt (.Offset rn (t &&& 0xfff#64))) rb bs =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            rb.writeReg rw rt (decodeMemSizedPure mw signed bs 0)) := by
        dsimp only [evalMemReadFinish?, evalAddrModePure, applyAddrWritebackPure]
        rw [atomOff_add4]
      have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
          ctx ∗ regsOwn rb ∗ ptsTo t dq bs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ R) := by
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono hpriv_mono hent)))) ?_
        exact Entails.of_eq (by sep_perm)
      refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
      refine step_atom_ldstLo12_memRead hctx hreloc (by rw [hrkind]; exact hscale) hatom_align
        (decodeLo12MemWord?_ldr_target hlo12) hsp_ok had hlen hfin ?_
      refine Reaches.conseq (Entails.of_eq (show
        ctx ∗ regsOwn (rb.writeReg rw rt (decodeMemSizedPure mw signed bs 0)) ∗ ptsTo t dq bs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ R) =
        ctx ∗ regsOwn (rb.writeReg rw rt (decodeMemSizedPure mw signed bs 0)) ∗
          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ (ptsTo t dq bs ∗ R)
        by sep_perm)) (fun _ => Entails.rfl) ?_
      exact hcont env2 (ptsTo t dq bs ∗ R) _ hrel' hwp2
    · cases hlift
  · next mw rt rn =>
    split at hlift
    · rename_i hcond
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      have hrn_page : st.readGpr rn = some (.symPage symId target addend) := hcond.2
      obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
      dsimp only [symValDenotes64] at hrn_val
      have hea_eq : rb.readReg64 rn + (t &&& 0xfff#64) = t := by
        rw [hrn_val, ← hrtgt, ← hradd]
        exact Carbon.Pure.pageOf_add_lo12Of t
      let st1 := (st.emit0 (.symAddr symId addend)).2
      let addrId := (st.emit0 (.symAddr symId addend)).1
      have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
      have hstr_core : ∀ (valId : Nat) (st2 : FnLiftState),
          FnPureRun pl lay callees rb0 st1 st2 rb (fun env2 =>
            valId < st2.nextId ∧
            encodeStoreVal mw (envGet env2 (toDeBruijn st2.nextId valId)) =
              encodeMemSizedPure mw (rb.readReg64 rt)) →
          some (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))) =
            some st' →
          Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
        intro valId st2 prV hfin_str
        simp only [Option.some.injEq] at hfin_str; subst hfin_str
        have prAV := pr1.bind prV
        let storeOp : Op := .store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)
        have hdeq : delta = [storeOp] ++ prAV.delta :=
          List.append_cancel_right (hrev.symm.trans (by
            dsimp only [FnLiftState.pushEffect]; rw [prAV.revOps_eq]; rfl))
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨haddr_lt, haddr_val⟩, hpres12⟩, ⟨_, hbytes_eq⟩⟩, hwp2⟩ :=
          fnPureRun_exec prAV prAV.revOps_eq hrel hwp
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
        refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
        have haddr_e2 : envGet env2 (toDeBruijn st2.nextId addrId) = .i64 t := by
          rw [hpres12 addrId haddr_lt, haddr_val]; dsimp only [evalPureOp, t]
          rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
        dsimp only [wpOpStep, storeOp] at hwp2
        rw [haddr_e2, hbytes_eq] at hwp2
        dsimp only [Val.as64] at hwp2
        rcases hwp2 with ⟨R, hpre, hwp3⟩
        have hrel' : FnStateRel pl lay rb0 (st2.pushEffect storeOp) env2 rb (pl.atomAddr atom.id) :=
          ⟨hrel2.depth, hrel2.vdepth, hrel2.slots_len, hrel2.len_eq, hrel2.sp_bound, hrel2.sp_align,
           hrel2.sp_eq, hrel2.sp_range, hrel2.sp_off_align, hrel2.d_saved,
           hrel2.gpr_ok, hrel2.vreg_ok, hrel2.slots_wf, hrel2.flags_ok⟩
        have hlen_new : (encodeMemSizedPure mw (rb.readReg64 rt)).length = mw.bytes := by
          rw [← hbytes_eq]; exact encodeStoreVal_length'' mw _
        have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
            framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) := by
          rw [prAV.slots_eq]
          exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
        have hsp_ok : checkMemSPAligned (.str mw rt (.Offset rn (t &&& 0xfff#64))) rb = true :=
          fnStateRel_checkAddrSPAligned hrel _
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.str mw rt (.Offset rn (t &&& 0xfff#64))) rb =
            some (t, encodeMemSizedPure mw (rb.readReg64 rt),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb) := by
          dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure]
          rw [hea_eq, atomOff_add4]
        rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsToUninit t (encodeMemSizedPure mw (rb.readReg64 rt)).length ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ R) := by
            rw [hlen_new]
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono huninit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_atom_ldstLo12_memWrite_uninit hctx hreloc (by rw [hrkind]; exact hscale)
            hatom_align (decodeLo12MemWord?_str_target hlo12) hsp_ok heval ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb ∗ ptsTo t .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ R) =
            ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗
              (ptsTo t .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env2 _ rb hrel' hwp3
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsTo t .full oldBs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ R) := by
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono hinit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_atom_ldstLo12_memWrite_ptsTo hctx hreloc (by rw [hrkind]; exact hscale)
            hatom_align (decodeLo12MemWord?_str_target hlo12) hsp_ok heval (hold_len.trans hlen_new.symm) ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb ∗ ptsTo t .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ R) =
            ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗
              (ptsTo t .full (encodeMemSizedPure mw (rb.readReg64 rt)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env2 _ rb hrel' hwp3
      cases mw with
      | X64 =>
        cases hr : st1.readReg64 lay rt with
        | none => simp [st1, hr] at hlift
        | some p2 =>
          rcases p2 with ⟨valId, st2⟩
          simp only [st1, hr, bind, Option.bind] at hlift
          exact hstr_core valId st2
            ((fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr).map
              fun env2 ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; rfl⟩)
            hlift
      | W32 | H16 | B8 =>
        cases hr : st1.readReg32 rt with
        | none => simp [st1, hr] at hlift
        | some p2 =>
          rcases p2 with ⟨valId, st2⟩
          simp only [st1, hr, bind, Option.bind] at hlift
          exact hstr_core valId st2
            ((fnReadReg32_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) hr).map
              fun env2 ⟨hlt, hv⟩ => ⟨hlt, by rw [hv]; exact encodeStoreVal_eq_encodeMemSizedPure_sub'' _ _ (by decide)⟩)
            hlift
    · cases hlift
  · next vt rn =>
    split at hlift
    · rename_i hcond
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      have hrn_page : st.readGpr rn = some (.symPage symId target addend) := hcond.2
      obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
      dsimp only [symValDenotes64] at hrn_val
      have hea_eq : rb.readReg64 rn + (t &&& 0xfff#64) = t := by
        rw [hrn_val, ← hrtgt, ← hradd]; exact Carbon.Pure.pageOf_add_lo12Of t
      let st1 := (st.emit0 (.symAddr symId addend)).2
      let addrId := (st.emit0 (.symAddr symId addend)).1
      let loadOp : Op := .loadQ (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
      have hdeq : delta = [loadOp] ++ pr1.delta :=
        List.append_cancel_right (hrev.symm.trans (by
          rw [hwr]; dsimp only [FnLiftState.pushOp]; rw [pr1.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_val⟩, hwp1⟩ :=
        fnPureRun_exec pr1 pr1.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
      refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
      have haddr_t : envGet env1 (toDeBruijn st1.nextId addrId) = .i64 t := by
        rw [haddr_val]; dsimp only [evalPureOp, t]
        rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
      dsimp only [wpOpStep, loadOp] at hwp1
      rw [haddr_t] at hwp1; dsimp only [Val.as64] at hwp1
      rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
      let env2 := Val.v128 (Arm64.word128OfBytesLE bs 0) :: env1
      have hrel2 : FnStateRel pl lay rb0 st2 env2 rb (pl.atomAddr atom.id) := fnStateRel_pushOp hrel1 loadOp _
      have hrel' := fnWriteVreg_stateRel (val := Arm64.word128OfBytesLE bs 0) hrel2 hlift
        (by dsimp only [st2, st1, FnLiftState.pushOp]; omega)
        (by dsimp only [st2, FnLiftState.pushOp, env2]; exact envGet_cons_zero _ _ _)
      have hpres02 : ∀ id, id < st.nextId →
          envGet env2 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
        intro id hid; rw [hn]
        exact (envGet_cons_succ _ env1 st1.nextId id (Nat.lt_of_lt_of_le hid pr1.nextId_le)).trans (hpres01 id hid)
      have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) := by
        rw [hsl]; dsimp only [st2, st1, FnLiftState.pushOp, FnLiftState.emit0]
        exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
      have hsp_ok : checkMemSPAligned (.ldrSimd .Q128 vt (.Offset rn (t &&& 0xfff#64))) rb = true :=
        fnStateRel_checkAddrSPAligned hrel _
      have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldrSimd .Q128 vt (.Offset rn (t &&& 0xfff#64))) rb = some (t, 16) := by
        simp [evalMemReadAddr?, evalAddrModePure, hea_eq, SimdMemSize.bytes]
      have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldrSimd .Q128 vt (.Offset rn (t &&& 0xfff#64))) rb bs =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            rb.writeVReg128 vt (Arm64.word128OfBytesLE bs 0)) := by
        dsimp only [evalMemReadFinish?, evalAddrModePure, applyAddrWritebackPure, decodeSimdSizedPure]
        rw [atomOff_add4]
      have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
          ctx ∗ regsOwn rb ∗ ptsTo t dq bs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ R) := by
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono hpriv_mono hent)))) ?_
        exact Entails.of_eq (by sep_perm)
      refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
      refine step_atom_ldstLo12_memRead hctx hreloc (by rw [hrkind]; exact hscale) hatom_align
        (decodeLo12MemWord?_ldrSimd_target hlo12) hsp_ok had hlen hfin ?_
      refine Reaches.conseq (Entails.of_eq (show
        ctx ∗ regsOwn (rb.writeVReg128 vt (Arm64.word128OfBytesLE bs 0)) ∗ ptsTo t dq bs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ R) =
        ctx ∗ regsOwn (rb.writeVReg128 vt (Arm64.word128OfBytesLE bs 0)) ∗
          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ (ptsTo t dq bs ∗ R)
        by sep_perm)) (fun _ => Entails.rfl) ?_
      exact hcont env2 (ptsTo t dq bs ∗ R) _ hrel' hwp2
    · cases hlift
  · next vt rn =>
    split at hlift
    · rename_i hcond
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      have hrn_page : st.readGpr rn = some (.symPage symId target addend) := hcond.2
      obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
      dsimp only [symValDenotes64] at hrn_val
      have hea_eq : rb.readReg64 rn + (t &&& 0xfff#64) = t := by
        rw [hrn_val, ← hrtgt, ← hradd]; exact Carbon.Pure.pageOf_add_lo12Of t
      let st1 := (st.emit0 (.symAddr symId addend)).2
      let addrId := (st.emit0 (.symAddr symId addend)).1
      let loadOp : Op := .loadD (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
      have hdeq : delta = [loadOp] ++ pr1.delta :=
        List.append_cancel_right (hrev.symm.trans (by
          rw [hwr]; dsimp only [FnLiftState.pushOp]; rw [pr1.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_val⟩, hwp1⟩ :=
        fnPureRun_exec pr1 pr1.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
      refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
      have haddr_t : envGet env1 (toDeBruijn st1.nextId addrId) = .i64 t := by
        rw [haddr_val]; dsimp only [evalPureOp, t]
        rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
      dsimp only [wpOpStep, loadOp] at hwp1
      rw [haddr_t] at hwp1; dsimp only [Val.as64] at hwp1
      rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
      let env2 := Val.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env1
      have hrel2 : FnStateRel pl lay rb0 st2 env2 rb (pl.atomAddr atom.id) := fnStateRel_pushOp hrel1 loadOp _
      have hrel' := fnWriteVreg_stateRel (val := (Arm64.word64OfBytesLE bs 0).zeroExtend 128) hrel2 hlift
        (by dsimp only [st2, st1, FnLiftState.pushOp]; omega)
        (by dsimp only [st2, FnLiftState.pushOp, env2]; exact envGet_cons_zero _ _ _)
      have hpres02 : ∀ id, id < st.nextId →
          envGet env2 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
        intro id hid; rw [hn]
        exact (envGet_cons_succ _ env1 st1.nextId id (Nat.lt_of_lt_of_le hid pr1.nextId_le)).trans (hpres01 id hid)
      have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) := by
        rw [hsl]; dsimp only [st2, st1, FnLiftState.pushOp, FnLiftState.emit0]
        exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
      have hsp_ok : checkMemSPAligned (.ldrSimd .D64 vt (.Offset rn (t &&& 0xfff#64))) rb = true :=
        fnStateRel_checkAddrSPAligned hrel _
      have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldrSimd .D64 vt (.Offset rn (t &&& 0xfff#64))) rb = some (t, 8) := by
        simp [evalMemReadAddr?, evalAddrModePure, hea_eq, SimdMemSize.bytes]
      have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldrSimd .D64 vt (.Offset rn (t &&& 0xfff#64))) rb bs =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            rb.writeVReg128 vt ((Arm64.word64OfBytesLE bs 0).zeroExtend 128)) := by
        dsimp only [evalMemReadFinish?, evalAddrModePure, applyAddrWritebackPure, decodeSimdSizedPure]
        rw [atomOff_add4]
      have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
          ctx ∗ regsOwn rb ∗ ptsTo t dq bs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ R) := by
        refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
          (sepConj_mono hpriv_mono hent)))) ?_
        exact Entails.of_eq (by sep_perm)
      refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
      refine step_atom_ldstLo12_memRead hctx hreloc (by rw [hrkind]; exact hscale) hatom_align
        (decodeLo12MemWord?_ldrSimd_target hlo12) hsp_ok had hlen hfin ?_
      refine Reaches.conseq (Entails.of_eq (show
        ctx ∗ regsOwn (rb.writeVReg128 vt ((Arm64.word64OfBytesLE bs 0).zeroExtend 128)) ∗ ptsTo t dq bs ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ R) =
        ctx ∗ regsOwn (rb.writeVReg128 vt ((Arm64.word64OfBytesLE bs 0).zeroExtend 128)) ∗
          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots (pl.atomAddr atom.id) ∗ (ptsTo t dq bs ∗ R)
        by sep_perm)) (fun _ => Entails.rfl) ?_
      exact hcont env2 (ptsTo t dq bs ∗ R) _ hrel' hwp2
    · cases hlift
  · next vt rn =>
    split at hlift
    · rename_i hcond
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      have hrn_page : st.readGpr rn = some (.symPage symId target addend) := hcond.2
      obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
      dsimp only [symValDenotes64] at hrn_val
      have hea_eq : rb.readReg64 rn + (t &&& 0xfff#64) = t := by
        rw [hrn_val, ← hrtgt, ← hradd]; exact Carbon.Pure.pageOf_add_lo12Of t
      let st1 := (st.emit0 (.symAddr symId addend)).2
      let addrId := (st.emit0 (.symAddr symId addend)).1
      cases hv : st1.readVreg vt with
      | none => simp [st1, hv] at hlift
      | some valId =>
        simp only [st1, hv, bind, Option.bind, Option.some.injEq] at hlift; subst hlift
        have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
        let storeOp : Op := .storeQ (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId valId)
        have hdeq : delta = [storeOp] ++ pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (by
            dsimp only [FnLiftState.pushEffect]; rw [pr1.revOps_eq]; rfl))
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_val⟩, hwp1⟩ :=
          fnPureRun_exec pr1 pr1.revOps_eq hrel hwp
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
        refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
        have haddr_t : envGet env1 (toDeBruijn st1.nextId addrId) = .i64 t := by
          rw [haddr_val]; dsimp only [evalPureOp, t]
          rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
        have hval_e1 : envGet env1 (toDeBruijn st1.nextId valId) = .v128 (rb.readVReg128 vt) :=
          (hrel1.vreg_ok vt valId hv).2
        dsimp only [wpOpStep, storeOp] at hwp1
        rw [haddr_t, hval_e1] at hwp1; dsimp only [Val.as64, Val.as128] at hwp1
        rcases hwp1 with ⟨R, hpre, hwp2⟩
        have hrel' : FnStateRel pl lay rb0 (st1.pushEffect storeOp) env1 rb (pl.atomAddr atom.id) :=
          ⟨hrel1.depth, hrel1.vdepth, hrel1.slots_len, hrel1.len_eq, hrel1.sp_bound, hrel1.sp_align,
           hrel1.sp_eq, hrel1.sp_range, hrel1.sp_off_align, hrel1.d_saved,
           hrel1.gpr_ok, hrel1.vreg_ok, hrel1.slots_wf, hrel1.flags_ok⟩
        have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
            framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) := by
          rw [pr1.slots_eq]; exact framePrivateOwn_mono_env hpres01 hrel.slots_wf
        have hsp_ok : checkMemSPAligned (.strSimd .Q128 vt (.Offset rn (t &&& 0xfff#64))) rb = true :=
          fnStateRel_checkAddrSPAligned hrel _
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.strSimd .Q128 vt (.Offset rn (t &&& 0xfff#64))) rb =
            some (t, leBytes128 (rb.readVReg128 vt),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb) := by
          dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure, encodeSimdSizedPure]
          rw [hea_eq, atomOff_add4]
        rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsToUninit t (leBytes128 (rb.readVReg128 vt)).length ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) := by
            rw [length_leBytes128]
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono huninit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_atom_ldstLo12_memWrite_uninit hctx hreloc (by rw [hrkind]; exact hscale)
            hatom_align (decodeLo12MemWord?_strSimd_target hlo12) hsp_ok heval ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb ∗ ptsTo t .full (leBytes128 (rb.readVReg128 vt)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) =
            ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗
              (ptsTo t .full (leBytes128 (rb.readVReg128 vt)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env1 _ rb hrel' hwp2
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsTo t .full oldBs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) := by
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono hinit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_atom_ldstLo12_memWrite_ptsTo hctx hreloc (by rw [hrkind]; exact hscale)
            hatom_align (decodeLo12MemWord?_strSimd_target hlo12) hsp_ok heval
            (hold_len.trans (length_leBytes128 _).symm) ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb ∗ ptsTo t .full (leBytes128 (rb.readVReg128 vt)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) =
            ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗
              (ptsTo t .full (leBytes128 (rb.readVReg128 vt)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env1 _ rb hrel' hwp2
    · cases hlift
  · next vt rn =>
    split at hlift
    · rename_i hcond
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      have hrn_page : st.readGpr rn = some (.symPage symId target addend) := hcond.2
      obtain ⟨_, _, hrn_val⟩ := fnReadGpr_spec hrel hrn_page
      dsimp only [symValDenotes64] at hrn_val
      have hea_eq : rb.readReg64 rn + (t &&& 0xfff#64) = t := by
        rw [hrn_val, ← hrtgt, ← hradd]; exact Carbon.Pure.pageOf_add_lo12Of t
      let st1 := (st.emit0 (.symAddr symId addend)).2
      let addrId := (st.emit0 (.symAddr symId addend)).1
      cases hv : st1.readVreg vt with
      | none => simp [st1, hv] at hlift
      | some valId =>
        simp only [st1, hv, bind, Option.bind, Option.some.injEq] at hlift; subst hlift
        have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.symAddr symId addend)
        let storeOp : Op := .storeD (toDeBruijn st1.nextId addrId) (toDeBruijn st1.nextId valId)
        have hdeq : delta = [storeOp] ++ pr1.delta :=
          List.append_cancel_right (hrev.symm.trans (by
            dsimp only [FnLiftState.pushEffect]; rw [pr1.revOps_eq]; rfl))
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_val⟩, hwp1⟩ :=
          fnPureRun_exec pr1 pr1.revOps_eq hrel hwp
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
        refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
        have haddr_t : envGet env1 (toDeBruijn st1.nextId addrId) = .i64 t := by
          rw [haddr_val]; dsimp only [evalPureOp, t]
          rw [hsym_addr, hrtgt, hradd, LinkPlacement.resolveTarget]
        have hval_e1 : envGet env1 (toDeBruijn st1.nextId valId) = .v128 (rb.readVReg128 vt) :=
          (hrel1.vreg_ok vt valId hv).2
        dsimp only [wpOpStep, storeOp] at hwp1
        rw [haddr_t, hval_e1] at hwp1; dsimp only [Val.as64, Val.as128] at hwp1
        rcases hwp1 with ⟨R, hpre, hwp2⟩
        have hrel' : FnStateRel pl lay rb0 (st1.pushEffect storeOp) env1 rb (pl.atomAddr atom.id) :=
          ⟨hrel1.depth, hrel1.vdepth, hrel1.slots_len, hrel1.len_eq, hrel1.sp_bound, hrel1.sp_align,
           hrel1.sp_eq, hrel1.sp_range, hrel1.sp_off_align, hrel1.d_saved,
           hrel1.gpr_ok, hrel1.vreg_ok, hrel1.slots_wf, hrel1.flags_ok⟩
        have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
            framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) := by
          rw [pr1.slots_eq]; exact framePrivateOwn_mono_env hpres01 hrel.slots_wf
        have hsp_ok : checkMemSPAligned (.strSimd .D64 vt (.Offset rn (t &&& 0xfff#64))) rb = true :=
          fnStateRel_checkAddrSPAligned hrel _
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.strSimd .D64 vt (.Offset rn (t &&& 0xfff#64))) rb =
            some (t, leBytes64 ((rb.readVReg128 vt).truncate 64),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb) := by
          dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure, encodeSimdSizedPure]
          rw [hea_eq, atomOff_add4]
        rcases hpre with huninit | ⟨oldBs, hold_len, hinit⟩
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsToUninit t (leBytes64 ((rb.readVReg128 vt).truncate 64)).length ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) := by
            rw [length_leBytes64]
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono huninit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_atom_ldstLo12_memWrite_uninit hctx hreloc (by rw [hrkind]; exact hscale)
            hatom_align (decodeLo12MemWord?_strSimd_target hlo12) hsp_ok heval ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb ∗ ptsTo t .full (leBytes64 ((rb.readVReg128 vt).truncate 64)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) =
            ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗
              (ptsTo t .full (leBytes64 ((rb.readVReg128 vt).truncate 64)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env1 _ rb hrel' hwp2
        · have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
              ctx ∗ regsOwn rb ∗ ptsTo t .full oldBs ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) := by
            refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
              (sepConj_mono hpriv_mono hinit)))) ?_
            exact Entails.of_eq (by sep_perm)
          refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
          refine step_atom_ldstLo12_memWrite_ptsTo hctx hreloc (by rw [hrkind]; exact hscale)
            hatom_align (decodeLo12MemWord?_strSimd_target hlo12) hsp_ok heval
            (hold_len.trans (length_leBytes64 _).symm) ?_
          refine Reaches.conseq (Entails.of_eq (show
            ctx ∗ regsOwn rb ∗ ptsTo t .full (leBytes64 ((rb.readVReg128 vt).truncate 64)) ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) =
            ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗
              (ptsTo t .full (leBytes64 ((rb.readVReg128 vt).truncate 64)) ∗ R)
            by sep_perm)) (fun _ => Entails.rfl) ?_
          exact hcont env1 _ rb hrel' hwp2
    · cases hlift
  · cases hlift

private def finishCallOp (st1 : FnLiftState) (op : Op) (retCount : Nat)
    (flavor : AbiFlavor := .sysv) (preserveDMask : BitVec 8 := 0#8) :
    Option FnLiftState :=
  let (retBase, st2) := st1.pushCallOp op retCount
  let st3 := st2.clobberForCall flavor preserveDMask
  match retCount with
  | 0 => some st3
  | 1 => st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
  | 2 => do
      let st4 ← st3.writeGpr (.gpr 0#5) (.ssa retBase .i64)
      st4.writeGpr (.gpr 1#5) (.ssa (retBase + 1) .i64)
  | _ => none

private theorem finishCallOp_meta {st1 st' : FnLiftState} {op : Op} {retCount : Nat}
    {flavor : AbiFlavor} {preserveDMask : BitVec 8}
    (hlift : finishCallOp st1 op retCount flavor preserveDMask = some st') :
    let st3 := (st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask
    ∃ dPres,
      st3.revOps = dPres ++ (op :: st1.revOps) ∧
      st'.revOps = dPres ++ (op :: st1.revOps) ∧
      st'.nextId = st3.nextId ∧
      st1.nextId + retCount ≤ st3.nextId ∧
      st'.slots = st1.slots := by
  let st2 := (st1.pushCallOp op retCount).2
  let st3 := st2.clobberForCall flavor preserveDMask
  obtain ⟨dPres, hPresRev, hPresLe, hPresSlots, _, _, _, _⟩ :=
    clobberForCall_meta st2 flavor preserveDMask
  have hst3_rev : st3.revOps = dPres ++ (op :: st1.revOps) := hPresRev
  have hst3_le : st1.nextId + retCount ≤ st3.nextId := hPresLe
  have hst3_slots : st3.slots = st1.slots := hPresSlots
  cases retCount with
  | zero =>
    dsimp only [finishCallOp] at hlift
    simp only [Option.some.injEq] at hlift; subst hlift
    exact ⟨dPres, hst3_rev, hst3_rev, rfl, hst3_le, hst3_slots⟩
  | succ rc1 =>
    cases rc1 with
    | zero =>
      dsimp only [finishCallOp] at hlift
      obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hlift
      exact ⟨dPres, hst3_rev, h1.trans hst3_rev, h2, hst3_le, h3.trans hst3_slots⟩
    | succ rc2 =>
      cases rc2 with
      | zero =>
        dsimp only [finishCallOp] at hlift
        cases hw0r : st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64) with
        | none =>
          have hl : (st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)).bind (fun st4 =>
              st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)) = some st' := hlift
          rw [hw0r] at hl; cases hl
        | some st4 =>
          have hl : (st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)).bind (fun st4 =>
              st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)) = some st' := hlift
          rw [hw0r] at hl; dsimp only [Option.bind] at hl
          obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hl
          obtain ⟨h1', h2', h3', _, _⟩ := fnWriteGpr_meta hw0r
          exact ⟨dPres, hst3_rev, (h1.trans h1').trans hst3_rev, h2.trans h2', hst3_le,
            (h3.trans h3').trans hst3_slots⟩
      | succ _ =>
        dsimp only [finishCallOp] at hlift
        cases hlift

private theorem finishCallOp_afterCall {pl : LinkPlacement} {lay : FrameLayout}
    {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {st1 st' : FnLiftState} {op : Op} {retCount : Nat} {flavor : AbiFlavor} {preserveDMask : BitVec 8}
    {env1 : List Val} {rb rb' : MachineRegs} {dPres opsTail : List Op}
    {P : SepProp} {k : List Val → SepProp → Prop}
    (hret_le : retCount ≤ 2)
    (hrel1 : FnStateRel pl lay rb0 st1 env1 rb atomBase)
    (hcs : CalleeSavedPreservedFor flavor rb rb')
    (hlift : finishCallOp st1 op retCount flavor preserveDMask = some st')
    (hrev3 : ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask).revOps =
      dPres ++ (op :: st1.revOps))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (dPres.reverse ++ opsTail)
      ((readCallRetVals rb' retCount).reverse ++ env1) P k) :
    ∃ env3,
      FnStateRel pl lay rb0 st' env3 rb' atomBase ∧
      (∀ id, id < st1.nextId →
        envGet env3 (toDeBruijn st'.nextId id) = envGet env1 (toDeBruijn st1.nextId id)) ∧
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env3 P k := by
  let retVals := readCallRetVals rb' retCount
  have hrlen : retVals.length = retCount := by
    rcases retCount with _ | _ | _ | _ <;> simp [retVals, readCallRetVals] at hret_le ⊢
  obtain ⟨dPres', _, _, hnext', hle3, _⟩ := finishCallOp_meta hlift
  obtain ⟨env3, hrel3, hpres23, hwp3⟩ :=
    fnClobberForCall_preserveD_exec (op := op) hrel1 hcs hrlen hrev3 hwp
  let st3 := (st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask
  have hpres12 : ∀ id, id < st1.nextId →
      envGet (retVals.reverse ++ env1) (toDeBruijn (st1.nextId + retCount) id) =
        envGet env1 (toDeBruijn st1.nextId id) := by
    intro id hid
    have hge : retVals.reverse.length ≤ toDeBruijn (st1.nextId + retCount) id := by
      simp [toDeBruijn, hrlen]; omega
    have hsub : toDeBruijn (st1.nextId + retCount) id - retVals.reverse.length =
        toDeBruijn st1.nextId id := by
      simp [toDeBruijn, hrlen]; omega
    have hget_app : ∀ (xs ys : List Val) (i : Nat), xs.length ≤ i →
        envGet (xs ++ ys) i = envGet ys (i - xs.length) := by
      intro xs ys; induction xs with
      | nil => intro i _; simp
      | cons x xs ih =>
        intro i hi; cases i with
        | zero => simp at hi
        | succ i =>
          dsimp only [List.cons_append, envGet, List.length_cons]
          have : i + 1 - (xs.length + 1) = i - xs.length := by omega
          rw [this]; exact ih i (by simpa using hi)
    rw [hget_app _ _ _ hge, hsub]
  have hpres13 : ∀ id, id < st1.nextId →
      envGet env3 (toDeBruijn st'.nextId id) = envGet env1 (toDeBruijn st1.nextId id) := by
    intro id hid
    rw [hnext']
    exact (hpres23 id (by omega)).trans (hpres12 id hid)
  have hrel' : FnStateRel pl lay rb0 st' env3 rb' atomBase := by
    rcases retCount with _ | _ | _ | _
    · dsimp only [finishCallOp] at hlift
      simp only [Option.some.injEq] at hlift; subst hlift; exact hrel3
    · dsimp only [finishCallOp] at hlift
      have hget0 : envGet env3 (toDeBruijn st3.nextId st1.nextId) = .i64 rb'.x0 := by
        rw [hpres23 st1.nextId (by omega)]
        simp [retVals, readCallRetVals, toDeBruijn, envGet]
      have hw0' := fnWriteGpr_stateRel (v := rb'.x0) hrel3 hlift
        (by change st1.nextId < st3.nextId; dsimp only [st3]; omega) hget0
      have hrb_id : rb'.writeReg64 (.gpr 0#5) rb'.x0 = rb' := by cases rb'; rfl
      rwa [hrb_id] at hw0'
    · dsimp only [finishCallOp] at hlift
      cases hw0r : st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64) with
      | none =>
        have hl : (st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)).bind (fun st4 =>
            st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)) = some st' := hlift
        rw [hw0r] at hl; cases hl
      | some st4 =>
        have hl : (st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)).bind (fun st4 =>
            st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)) = some st' := hlift
        rw [hw0r] at hl; dsimp only [Option.bind] at hl
        have hget0 : envGet env3 (toDeBruijn st3.nextId st1.nextId) = .i64 rb'.x0 := by
          rw [hpres23 st1.nextId (by omega)]
          have hdb : toDeBruijn (st1.nextId + 2) st1.nextId = 1 := by simp [toDeBruijn]
          rw [hdb]; rfl
        have hw0' := fnWriteGpr_stateRel (v := rb'.x0) hrel3 hw0r
          (by dsimp only [symValWf, st3]; omega) hget0
        have hrb_id0 : rb'.writeReg64 (.gpr 0#5) rb'.x0 = rb' := by cases rb'; rfl
        rw [hrb_id0] at hw0'
        obtain ⟨_, hn4, _, _, _⟩ := fnWriteGpr_meta hw0r
        have hget1 : envGet env3 (toDeBruijn st4.nextId (st1.nextId + 1)) = .i64 rb'.x1 := by
          rw [hn4, hpres23 (st1.nextId + 1) (by omega)]
          have hdb : toDeBruijn (st1.nextId + 2) (st1.nextId + 1) = 0 := by simp [toDeBruijn]
          rw [hdb]; rfl
        have hw1' := fnWriteGpr_stateRel (v := rb'.x1) hw0' hl
          (by dsimp only [symValWf]; rw [hn4]; dsimp only [st3]; omega) hget1
        have hrb_id1 : rb'.writeReg64 (.gpr 1#5) rb'.x1 = rb' := by cases rb'; rfl
        rwa [hrb_id1] at hw1'
    · omega
  exact ⟨env3, hrel', hpres13, hwp3⟩

private def finishCall26 (st1 : FnLiftState) (symId : SymId) (argDbs : List Nat) (retCount : Nat)
    (flavor : AbiFlavor := .sysv) (preserveDMask : BitVec 8 := 0#8) :
    Option FnLiftState :=
  finishCallOp st1 (.call symId argDbs retCount) retCount flavor preserveDMask

private theorem liftFnInst_call26_core {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {symId : SymId} {target : TargetRef} {argCount retCount : Nat} {preserveDMask : BitVec 8}
    {addend : Int}
    {st st1 st' : FnLiftState} {argDbs : List Nat} {delta opsTail : List Op}
    {env : List Val} {rb : MachineRegs} {r : RelocSite}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    (harg_le : argCount ≤ 8) (hret_le : retCount ≤ 2)
    (hreloc : relocSiteAt atom.relocs off = some r)
    (hrkind : r.kind = .call26) (hradd : r.addend = addend) (hva : validCallAddend target addend = true) (hrtgt : r.target = target)
    (hw0 : (word32OfBytesLE atom.bytes off &&& 0xfc000000#32) = 0x94000000#32)
    (hsym_sig : symSigs[symId]? = some (effectiveCallTarget target addend, argCount, retCount))
    (hsp_eq_off : st.spOff = -(Int.ofNat lay.frameSize))
    (prA : FnPureRun pl lay callees rb0 st st1 rb (fun env' =>
      valsMatchCallArgsBy (sretSyms.contains symId) rb argCount (envGetList env' argDbs)))
    (hlift : finishCall26 st1 symId argDbs retCount flavor preserveDMask = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  let callOp : Op := .call symId argDbs retCount
  obtain ⟨dPres, hrev3, hrev', _, _, hslots'⟩ := finishCallOp_meta hlift
  have hdeq : delta = (dPres ++ [callOp]) ++ prA.delta :=
    List.append_cancel_right (hrev.symm.trans (by rw [hrev', prA.revOps_eq]; simp [callOp, List.append_assoc]))
  subst hdeq
  rw [List.reverse_append, List.append_assoc] at hwp
  obtain ⟨env1, hrel1, hpres01, hvm, hwp1⟩ :=
    fnPureRun_exec prA prA.revOps_eq hrel hwp
  rw [List.reverse_append, List.append_assoc] at hwp1
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
  refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
  dsimp only [wpOpStep, callOp] at hwp1
  rcases hwp1 with ⟨irSpec, R, hhasCall, hpre_ir, hpost_ir⟩
  obtain ⟨hundef_tgt, abiSpec, hx30, hneed, hok, hpre_bridge, hpost_bridge⟩ :=
    hcallees.call26_ok off symId (effectiveCallTarget target addend) target addend argCount retCount irSpec
      hhasCall hsym_sig rfl hva ⟨r, hreloc, hrkind, hradd, hrtgt⟩ harg_le hret_le
  have hrb_sp_eq : rb.sp = rb0.sp - BitVec.ofNat 64 lay.frameSize := by
    rw [hrel.sp_eq, hsp_eq_off, BitVec.ofInt_neg, Int.ofNat_eq_natCast,
        BitVec.ofInt_natCast, ← BitVec.sub_eq_add_neg]
  have hsp_align := fnStateRel_rb_sp_align16 hrel
  have hundef : pl.isUndefWeakTarget r.target = false := by
    rw [hrtgt]; exact hundef_tgt
  have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
      ctx ∗ regsOwn rb ∗ StackBelow rb.sp lay.maxCalleeStack ∗ abiSpec.pre rb ∗
      (framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) := by
    rw [← hrb_sp_eq]
    have hpriv1 : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
        framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) := by
      rw [prA.slots_eq]; exact framePrivateOwn_mono_env hpres01 hrel.slots_wf
    have hpre_all : P ⊢ abiSpec.pre rb ∗ R :=
      Entails.trans hpre_ir (sepConj_mono_left R (hpre_bridge rb _ hvm))
    refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
      (sepConj_mono hpriv1 hpre_all)))) ?_
    exact Entails.of_eq (by sep_perm)
  refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
  refine step_atom_call26_addend_frameX30 hx30 hctx hreloc hrkind hundef hw0 hatom_align
    hsp_align hneed (by rw [hrtgt, hradd]; exact hok) (fun rb' hcs => ?_)
  let retVals := readCallRetVals rb' retCount
  have hrlen : retVals.length = retCount := by
    rcases retCount with _ | _ | _ | _ <;> simp [retVals, readCallRetVals] at hret_le ⊢
  have hri64 : ∀ v ∈ retVals, ∃ x : BitVec 64, v = .i64 x := by
    rcases retCount with _ | _ | _ | _ <;> simp [retVals, readCallRetVals] at hret_le ⊢
  obtain ⟨env3, hrel', hpres13, hwp3⟩ :=
    finishCallOp_afterCall hret_le hrel1 hcs hlift hrev3 (hpost_ir retVals hrlen hri64)
  have hpriv2 : framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ⊢
      framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots (pl.atomAddr atom.id) := by
    rw [hslots']
    exact framePrivateOwn_mono_env hpres13 hrel1.slots_wf
  have hpost_rw : ctx ∗ regsOwn rb' ∗ StackBelow rb.sp lay.maxCalleeStack ∗ abiSpec.post rb rb' ∗
      (framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) ⊢
      ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots (pl.atomAddr atom.id) ∗
      (irSpec.post (envGetList env1 argDbs) retVals ∗ R) := by
    rw [hrb_sp_eq]
    have hpb := hpost_bridge rb rb' _ hvm hcs
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        abiSpec.post rb rb' ∗ (framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) =
      ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ (abiSpec.post rb rb' ∗ R)
      by sep_perm)) ?_
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
      (sepConj_mono hpriv2 (sepConj_mono_left R hpb))))
  rw [atomOff_add4]
  refine Reaches.conseq hpost_rw (fun _ => Entails.rfl) ?_
  exact hcont env3 _ rb' hrel' hwp3

private theorem liftFnInst_call26_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {argCount retCount : Nat} {preserveDMask : BitVec 8}
    {addend : Int}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .call26 symId target argCount retCount preserveDMask addend } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .call26 symId target argCount retCount preserveDMask addend } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .call26 symId target argCount retCount preserveDMask addend } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, harg_le, hret_le, r, hreloc, hrkind, hradd, hva, hrtgt, hw0⟩ := checkFnMachInst_call26_spec hchk
  simp only [checkFnMachInstSym, Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hchkSym
  obtain ⟨hnotSret, hsym_sig⟩ := hchkSym
  unfold liftFnInst at hlift; dsimp only at hlift
  by_cases hsp_full : (st.spOff != -(Int.ofNat lay.frameSize)) = true
  · simp only [hsp_full, ↓reduceIte] at hlift; cases hlift
  · have hsp_eq_off : st.spOff = -(Int.ofNat lay.frameSize) := by
      have hf : (st.spOff != -(Int.ofNat lay.frameSize)) = false := Bool.eq_false_iff.mpr hsp_full
      simpa [bne_eq_false_iff_eq] using hf
    simp only [Bool.eq_false_iff.mpr hsp_full, Bool.false_eq_true, ↓reduceIte] at hlift
    cases hargs : liftCallArgsAux lay 0 argCount st with
    | none => simp [hargs] at hlift
    | some pa =>
      rcases pa with ⟨argIds, st1⟩; simp only [hargs, bind, Option.bind] at hlift
      have prA : FnPureRun pl lay callees rb0 st st1 rb (fun env' =>
          valsMatchCallArgsBy (sretSyms.contains symId) rb argCount
            (envGetList env' (argIds.map (toDeBruijn st1.nextId)))) :=
        (liftCallArgsAux_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hargs).map
          (fun _ h => by rw [valsMatchCallArgsBy, hnotSret]; exact h.2)
      exact liftFnInst_call26_core hctx hatom_align hcallees harg_le hret_le hreloc hrkind hradd hva hrtgt hw0
        hsym_sig hsp_eq_off prA hlift hrev hrel hwp hcont

private theorem liftFnInst_call26Sret_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {target : TargetRef} {argCount retCount : Nat} {preserveDMask : BitVec 8}
    {addend : Int}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .call26Sret symId target argCount retCount preserveDMask addend } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .call26Sret symId target argCount retCount preserveDMask addend } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .call26Sret symId target argCount retCount preserveDMask addend } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨_, _, harg_le, hret_le, r, hreloc, hrkind, hradd, hva, hrtgt, hw0⟩ := checkFnMachInst_call26Sret_spec hchk
  simp only [checkFnMachInstSym, Bool.and_eq_true, beq_iff_eq] at hchkSym
  obtain ⟨hSret, hsym_sig⟩ := hchkSym
  unfold liftFnInst at hlift; dsimp only at hlift
  by_cases hsp_full : (st.spOff != -(Int.ofNat lay.frameSize)) = true
  · simp only [hsp_full, ↓reduceIte] at hlift; cases hlift
  · have hsp_eq_off : st.spOff = -(Int.ofNat lay.frameSize) := by
      have hf : (st.spOff != -(Int.ofNat lay.frameSize)) = false := Bool.eq_false_iff.mpr hsp_full
      simpa [bne_eq_false_iff_eq] using hf
    simp only [Bool.eq_false_iff.mpr hsp_full, Bool.false_eq_true, ↓reduceIte] at hlift
    cases hx8 : st.readReg64 lay (.gpr 8#5) with
    | none => simp [hx8] at hlift
    | some px8 =>
      rcases px8 with ⟨x8Id, st0⟩; simp only [hx8, bind, Option.bind] at hlift
      cases hargs : liftCallArgsAux lay 0 argCount st0 with
      | none => simp [hargs] at hlift
      | some pa =>
        rcases pa with ⟨argIds, st1⟩; simp only [hargs] at hlift
        have prA : FnPureRun pl lay callees rb0 st st1 rb (fun env' =>
            valsMatchCallArgsBy (sretSyms.contains symId) rb argCount
              (envGetList env' ((x8Id :: argIds).map (toDeBruijn st1.nextId)))) :=
          (liftCallArgsSret_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hx8 hargs).map
            (fun _ h => by rw [valsMatchCallArgsBy, hSret]; exact h.2)
        exact liftFnInst_call26_core hctx hatom_align hcallees harg_le hret_le hreloc hrkind hradd hva hrtgt hw0
          hsym_sig hsp_eq_off prA hlift hrev hrel hwp hcont

private theorem liftFnInst_selfCall_core {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {imm : BitVec 64} {symId : SymId} {argCount retCount : Nat} {preserveDMask : BitVec 8}
    {st st1 st' : FnLiftState} {argDbs : List Nat} {delta opsTail : List Op}
    {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    (hoff_align : off % 4 = 0)
    (hoff_bound : off + 4 ≤ atom.bytes.length)
    (hnone : relocSiteAt atom.relocs off = none)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some (.bl imm))
    (hzero : BitVec.ofNat 64 off + imm = 0#64)
    (harg_le : argCount ≤ 8) (hret_le : retCount ≤ 2)
    (hsym_sig : symSigs[symId]? = some (.atom atom.id 0, argCount, retCount))
    (hsp_eq_off : st.spOff = -(Int.ofNat lay.frameSize))
    (prA : FnPureRun pl lay callees rb0 st st1 rb (fun env' =>
      valsMatchCallArgsBy (sretSyms.contains symId) rb argCount (envGetList env' argDbs)))
    (hlift : finishCall26 st1 symId argDbs retCount flavor preserveDMask = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  let callOp : Op := .call symId argDbs retCount
  obtain ⟨dPres, hrev3, hrev', _, _, hslots'⟩ := finishCallOp_meta hlift
  have hdeq : delta = (dPres ++ [callOp]) ++ prA.delta :=
    List.append_cancel_right (hrev.symm.trans (by rw [hrev', prA.revOps_eq]; simp [callOp, List.append_assoc]))
  subst hdeq
  rw [List.reverse_append, List.append_assoc] at hwp
  obtain ⟨env1, hrel1, hpres01, hvm, hwp1⟩ :=
    fnPureRun_exec prA prA.revOps_eq hrel hwp
  rw [List.reverse_append, List.append_assoc] at hwp1
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
  refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
  dsimp only [wpOpStep, callOp] at hwp1
  rcases hwp1 with ⟨irSpec, R, hhasCall, hpre_ir, hpost_ir⟩
  obtain ⟨abiSpec, hx30, hneed, hok, hpre_bridge, hpost_bridge⟩ :=
    hcallees.selfCall_ok off symId argCount retCount irSpec hhasCall hsym_sig hnone
      hoff_align hoff_bound ⟨imm, hdec⟩ harg_le hret_le
  have hrb_sp_eq : rb.sp = rb0.sp - BitVec.ofNat 64 lay.frameSize := by
    rw [hrel.sp_eq, hsp_eq_off, BitVec.ofInt_neg, Int.ofNat_eq_natCast,
        BitVec.ofInt_natCast, ← BitVec.sub_eq_add_neg]
  have hsp_align := fnStateRel_rb_sp_align16 hrel
  have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
      ctx ∗ regsOwn rb ∗ StackBelow rb.sp lay.maxCalleeStack ∗ abiSpec.pre rb ∗
      (framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) := by
    rw [← hrb_sp_eq]
    have hpriv1 : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
        framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) := by
      rw [prA.slots_eq]; exact framePrivateOwn_mono_env hpres01 hrel.slots_wf
    have hpre_all : P ⊢ abiSpec.pre rb ∗ R :=
      Entails.trans hpre_ir (sepConj_mono_left R (hpre_bridge rb _ hvm))
    refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
      (sepConj_mono hpriv1 hpre_all)))) ?_
    exact Entails.of_eq (by sep_perm)
  refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
  have htarget : (pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm = pl.atomAddr atom.id := by
    rw [BitVec.add_assoc, hzero, BitVec.add_zero]
  refine step_atom_bl_noReloc_frameX30 hx30 hctx hoff_align hoff_bound hnone hatom_align hdec
    htarget hsp_align hneed hok (fun rb' hcs => ?_)
  let retVals := readCallRetVals rb' retCount
  have hrlen : retVals.length = retCount := by
    rcases retCount with _ | _ | _ | _ <;> simp [retVals, readCallRetVals] at hret_le ⊢
  have hri64 : ∀ v ∈ retVals, ∃ x : BitVec 64, v = .i64 x := by
    rcases retCount with _ | _ | _ | _ <;> simp [retVals, readCallRetVals] at hret_le ⊢
  obtain ⟨env3, hrel', hpres13, hwp3⟩ :=
    finishCallOp_afterCall hret_le hrel1 hcs hlift hrev3 (hpost_ir retVals hrlen hri64)
  have hpriv2 : framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ⊢
      framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots (pl.atomAddr atom.id) := by
    rw [hslots']
    exact framePrivateOwn_mono_env hpres13 hrel1.slots_wf
  have hpost_rw : ctx ∗ regsOwn rb' ∗ StackBelow rb.sp lay.maxCalleeStack ∗ abiSpec.post rb rb' ∗
      (framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) ⊢
      ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots (pl.atomAddr atom.id) ∗
      (irSpec.post (envGetList env1 argDbs) retVals ∗ R) := by
    rw [hrb_sp_eq]
    have hpb := hpost_bridge rb rb' _ hvm hcs
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        abiSpec.post rb rb' ∗ (framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ R) =
      ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗ (abiSpec.post rb rb' ∗ R)
      by sep_perm)) ?_
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
      (sepConj_mono hpriv2 (sepConj_mono_left R hpb))))
  rw [atomOff_add4]
  refine Reaches.conseq hpost_rw (fun _ => Entails.rfl) ?_
  exact hcont env3 _ rb' hrel' hwp3

private theorem liftFnInst_selfCall_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {inst : Instr} {symId : SymId} {argCount retCount : Nat} {isSret : Bool} {preserveDMask : BitVec 8}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .selfCall symId argCount retCount isSret preserveDMask } allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs { inst := inst, reloc := .selfCall symId argCount retCount isSret preserveDMask } sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .selfCall symId argCount retCount isSret preserveDMask } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec, harg_le, hret_le, imm, rfl, hzero⟩ := checkFnMachInst_selfCall_spec hchk
  simp only [checkFnMachInstSym, Bool.and_eq_true, beq_iff_eq] at hchkSym
  obtain ⟨hSret, hsym_sig⟩ := hchkSym
  unfold liftFnInst at hlift; dsimp only at hlift
  by_cases hsp_full : (st.spOff != -(Int.ofNat lay.frameSize)) = true
  · simp only [hsp_full, ↓reduceIte] at hlift; cases hlift
  · have hsp_eq_off : st.spOff = -(Int.ofNat lay.frameSize) := by
      have hf : (st.spOff != -(Int.ofNat lay.frameSize)) = false := Bool.eq_false_iff.mpr hsp_full
      simpa [bne_eq_false_iff_eq] using hf
    simp only [Bool.eq_false_iff.mpr hsp_full, Bool.false_eq_true, ↓reduceIte] at hlift
    cases isSret with
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte] at hlift
      cases hargs : liftCallArgsAux lay 0 argCount st with
      | none => simp [hargs] at hlift
      | some pa =>
        rcases pa with ⟨argIds, st1⟩; simp only [hargs, bind, Option.bind] at hlift
        have prA : FnPureRun pl lay callees rb0 st st1 rb (fun env' =>
            valsMatchCallArgsBy (sretSyms.contains symId) rb argCount
              (envGetList env' (argIds.map (toDeBruijn st1.nextId)))) :=
          (liftCallArgsAux_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hargs).map
            (fun _ h => by rw [valsMatchCallArgsBy, hSret]; exact h.2)
        exact liftFnInst_selfCall_core hctx hatom_align hcallees ha hb hnone hdec hzero
          harg_le hret_le hsym_sig hsp_eq_off prA hlift hrev hrel hwp hcont
    | true =>
      simp only [↓reduceIte] at hlift
      cases hx8 : st.readReg64 lay (.gpr 8#5) with
      | none => simp [hx8] at hlift
      | some px8 =>
        rcases px8 with ⟨x8Id, st0⟩; simp only [hx8, bind, Option.bind] at hlift
        cases hargs : liftCallArgsAux lay 0 argCount st0 with
        | none => simp [hargs] at hlift
        | some pa =>
          rcases pa with ⟨argIds, st1⟩; simp only [hargs] at hlift
          have prA : FnPureRun pl lay callees rb0 st st1 rb (fun env' =>
              valsMatchCallArgsBy (sretSyms.contains symId) rb argCount
                (envGetList env' ((x8Id :: argIds).map (toDeBruijn st1.nextId)))) :=
            (liftCallArgsSret_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hx8 hargs).map
              (fun _ h => by rw [valsMatchCallArgsBy, hSret]; exact h.2)
          exact liftFnInst_selfCall_core hctx hatom_align hcallees ha hb hnone hdec hzero
            harg_le hret_le hsym_sig hsp_eq_off prA hlift hrev hrel hwp hcont

private theorem liftFnInst_blr_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {flavor : AbiFlavor}
    {off : Nat} {inst : Instr} {argCount retCount : Nat} {preserveDMask : BitVec 8}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallAddr : CalleeAddrOk onExit ctx lay.maxCalleeStack callees.hasCallAddr flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off { inst := inst, reloc := .blr argCount retCount preserveDMask } allowGot = true)
    (hlift : liftFnInst lay st { inst := inst, reloc := .blr argCount retCount preserveDMask } flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec, harg_le, hret_le⟩ := checkFnMachInst_blr_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases inst with
  | blr rn =>
    dsimp only at hlift
    split at hlift
    · cases hlift
    · split at hlift
      · cases hlift
      · rename_i hsp_not
        have hsp_eq_off : st.spOff = -(Int.ofNat lay.frameSize) := by
          have hf : (st.spOff != -(Int.ofNat lay.frameSize)) = false := Bool.eq_false_iff.mpr hsp_not
          simpa [bne_eq_false_iff_eq] using hf
        split at hlift
        · cases hlift
        · cases htr : st.readReg64 lay rn with
          | none => simp [htr] at hlift
          | some pt =>
            rcases pt with ⟨targetId, st1⟩; simp only [htr, bind, Option.bind] at hlift
            cases hargs : liftCallArgsAux lay 0 argCount st1 with
            | none => simp [hargs] at hlift
            | some pa =>
              rcases pa with ⟨argIds, st2⟩; simp only [hargs] at hlift
              have prT := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid htr
              have prA := liftCallArgsAux_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hargs
              have prTA := prT.bind prA
              let dbTarget := toDeBruijn st2.nextId targetId
              let dbArgs := argIds.map (toDeBruijn st2.nextId)
              let callOp : Op := .callIndirect dbTarget dbArgs retCount
              have hlift' : finishCallOp st2 callOp retCount flavor preserveDMask = some st' := hlift
              obtain ⟨dPres, hrev3, hrev', _, _, hslots'⟩ := finishCallOp_meta hlift'
              have hdeq : delta = (dPres ++ [callOp]) ++ prTA.delta :=
                List.append_cancel_right (hrev.symm.trans (by rw [hrev', prTA.revOps_eq]; simp [List.append_assoc]))
              subst hdeq
              rw [List.reverse_append, List.append_assoc] at hwp
              obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨htid_lt, htid_val⟩, hpres12⟩, hargs_ok⟩, hwp2⟩ :=
                fnPureRun_exec prTA prTA.revOps_eq hrel hwp
              rw [List.reverse_append, List.append_assoc] at hwp2
              dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp2
              refine wpOps_step_reaches4 hwp2 fun P hwp2 => ?_
              dsimp only [wpOpStep, callOp] at hwp2
              rcases hwp2 with ⟨irSpec, R, hhasCall, hpre_ir, hpost_ir⟩
              have htgt_val : envGet env2 dbTarget = .i64 (rb.readReg64 rn) :=
                (hpres12 targetId htid_lt).trans htid_val
              have htgt_as64 : (envGet env2 dbTarget).as64 = rb.readReg64 rn := by
                rw [htgt_val]
              rw [htgt_as64] at hhasCall
              have hvm := hargs_ok.2
              obtain ⟨abiSpec, hx30, hneed, hok, hpre_bridge, hpost_bridge⟩ :=
                hcallAddr (rb.readReg64 rn) argCount retCount irSpec hhasCall harg_le hret_le
              have hrb_sp_eq : rb.sp = rb0.sp - BitVec.ofNat 64 lay.frameSize := by
                rw [hrel.sp_eq, hsp_eq_off, BitVec.ofInt_neg, Int.ofNat_eq_natCast,
                    BitVec.ofInt_natCast, ← BitVec.sub_eq_add_neg]
              have hsp_align := fnStateRel_rb_sp_align16 hrel
              have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                  framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P ⊢
                  ctx ∗ regsOwn rb ∗ StackBelow rb.sp lay.maxCalleeStack ∗ abiSpec.pre rb ∗
                  (framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ R) := by
                rw [← hrb_sp_eq]
                have hpriv2 : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
                    framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) := by
                  rw [prTA.slots_eq]; exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
                have hpre_all : P ⊢ abiSpec.pre rb ∗ R :=
                  Entails.trans hpre_ir (sepConj_mono_left R (hpre_bridge rb _ hvm))
                refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
                  (sepConj_mono hpriv2 hpre_all)))) ?_
                exact Entails.of_eq (by sep_perm)
              refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
              refine step_atom_blr_frameX30 hx30 hctx ha hb hnone hatom_align hdec rfl
                hsp_align hneed hok (fun rb' hcs => ?_)
              let retVals := readCallRetVals rb' retCount
              have hrlen : retVals.length = retCount := by
                rcases retCount with _ | _ | _ | _ <;> simp [retVals, readCallRetVals] at hret_le ⊢
              have hri64 : ∀ v ∈ retVals, ∃ x : BitVec 64, v = .i64 x := by
                rcases retCount with _ | _ | _ | _ <;> simp [retVals, readCallRetVals] at hret_le ⊢
              obtain ⟨env3, hrel', hpres23, hwp3⟩ :=
                finishCallOp_afterCall hret_le hrel2 hcs hlift' hrev3 (hpost_ir retVals hrlen hri64)
              have hpriv3 : framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ⊢
                  framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots (pl.atomAddr atom.id) := by
                rw [hslots']
                exact framePrivateOwn_mono_env hpres23 hrel2.slots_wf
              have hpost_rw : ctx ∗ regsOwn rb' ∗ StackBelow rb.sp lay.maxCalleeStack ∗ abiSpec.post rb rb' ∗
                  (framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ R) ⊢
                  ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                  framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots (pl.atomAddr atom.id) ∗
                  (irSpec.post (envGetList env2 dbArgs) retVals ∗ R) := by
                rw [hrb_sp_eq]
                have hpb := hpost_bridge rb rb' _ hvm hcs
                refine Entails.trans (Entails.of_eq (show
                  ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                    abiSpec.post rb rb' ∗ (framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ R) =
                  ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                    framePrivateOwn pl lay rb0 env2 st2.nextId st2.slots (pl.atomAddr atom.id) ∗ (abiSpec.post rb rb' ∗ R)
                  by sep_perm)) ?_
                exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
                  (sepConj_mono hpriv3 (sepConj_mono_left R hpb))))
              rw [atomOff_add4]
              refine Reaches.conseq hpost_rw (fun _ => Entails.rfl) ?_
              exact hcont env3 _ rb' hrel' hwp3
  | _ => cases hlift

/-! ## 2. Master Single-Instruction Dispatcher -/

/-- Master single-instruction soundness theorem for `liftFnInst`. -/
theorem liftFnInst_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {mi : FnMachInst}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    {allowGot : Bool}
    (hchk : checkFnMachInst atom off mi allowGot = true)
    (hchkSym : checkFnMachInstSym symSigs mi sretSyms (some atom.id) = true)
    (hlift : liftFnInst lay st mi flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + mi.byteSize))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post)
    (hcallAddr : CalleeAddrOk onExit ctx lay.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h)
    (hgot : ∀ t, mi.reloc.gotTarget? = some t → ctx ⊢ GotSlotFrozen pl t :=
      by intro _ h; cases h) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  let F : SepProp := StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
    framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id)
  have hpreF : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P = ctx ∗ regsOwn rb ∗ F ∗ P := by
    dsimp only [F]; sep_perm
  rcases mi with ⟨inst, reloc⟩
  cases reloc with
  | jump26 _ _ _ _ | jump26Sret _ _ _ _ | selfTailCall _ _ _ | tailBr _ | jumpTable _ => simp [liftFnInst] at hlift
  | adrAnchor anchorOff =>
    exact liftFnInst_adrAnchor_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | adrpAdd symId target addend rd =>
    exact liftFnInst_adrpAdd_sound hctx hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | adrpPage symId target addend rd =>
    exact liftFnInst_adrpPage_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | addLo12 symId target addend rd rn =>
    exact liftFnInst_addLo12_sound hctx hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | gotPair symId target rd =>
    exact liftFnInst_gotPair_sound hctx (hgot target rfl) hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | adrGotPage symId target rd =>
    exact liftFnInst_adrGotPage_sound hctx hatom_align hchk hlift hrev hrel hwp hcont
  | ld64GotLo12 symId target rt rn =>
    exact liftFnInst_ld64GotLo12_sound hctx (hgot target rfl) hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | ldstLo12 symId target addend kind =>
    exact liftFnInst_ldstLo12_sound hvalid hctx hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | call26 symId target argCount retCount preserveDMask addend =>
    exact liftFnInst_call26_sound hvalid hctx hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | call26Sret symId target argCount retCount preserveDMask addend =>
    exact liftFnInst_call26Sret_sound hvalid hctx hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | selfCall symId argCount retCount isSret preserveDMask =>
    exact liftFnInst_selfCall_sound hvalid hctx hatom_align hcallees hchk hchkSym hlift hrev hrel hwp hcont
  | stackProbeLoop limReg stepPages strBeforeCmp =>
    exact liftFnInst_stackProbeLoop_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
  | blr argCount retCount preserveDMask =>
    exact liftFnInst_blr_sound hvalid hctx hatom_align hcallAddr hchk hlift hrev hrel hwp hcont
  | none =>
    have hwrapAlu :
        (∀ env' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
          st'.slots = st.slots →
          (∀ id, id < st.nextId →
            envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
          wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
          Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
            (ctx ∗ regsOwn rb' ∗ F ∗ P) post) := by
      intro env' rb' hrel' hsl' hpres' hwp'
      have hpriv : framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ⊢
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) := by
        rw [hsl']; exact framePrivateOwn_mono_env hpres' hrel.slots_wf
      have hent : ctx ∗ regsOwn rb' ∗ F ∗ P ⊢
          ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P := by
        dsimp only [F]
        refine Entails.trans (Entails.of_eq (by sep_perm)) ?_
        refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ hpriv)))
      exact Reaches.conseq hent (fun _ => Entails.rfl) (hcont env' P rb' hrel' hwp')
    cases inst with
    | nop | prfm _ _ | prfmLit _ _ | barrier _ _ | hint _ =>
      obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
      simp only [liftFnInst, Option.some.injEq] at hlift; subst hlift
      have hd : delta = [] := List.append_cancel_right (hrev.symm.trans rfl)
      subst hd
      exact step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
        (by dsimp only [evalPureInstr?]; rw [atomOff_add4]; rfl) (hcont env P rb hrel hwp)
    | moveWide _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_moveWide_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | addSubImm _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_addSubImm_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | addSubShift _ _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_addSubShift_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | addSubExt _ _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_addSubExt_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | addSubCarry _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_addSubCarry_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | logicalImm _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_logicalImm_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | logicalShift _ _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_logicalShift_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | condSelect _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_condSelect_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | condCompareReg _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_condCompareReg_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | condCompareImm _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_condCompareImm_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | ldr rw mw signed rt addr =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases rw with
      | W32 =>
        cases mw with
        | B8 | H16 | X64 => exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
        | W32 =>
          cases signed with
          | true => exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
          | false =>
            cases addr with
            | Offset rn imm | UnscaledOffset rn imm =>
              dsimp only at hlift
              cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
              | none => rw [hres] at hlift; exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
              | some slotId =>
                simp only [hres] at hlift
                cases hsl : (st.slots[slotId]?).join with
                | none => simp [hsl] at hlift
                | some sv =>
                  simp only [hsl] at hlift
                  cases sv with
                  | ssa id ty =>
                    cases ty with
                    | i32 =>
                      exact liftFnInst_private_ldr32_sound hvalid hctx hatom_align rfl hchk hres hsl hlift hrev hrel hwp hcont
                    | i64 | v128 | flags => simp at hlift
                  | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp at hlift
            | _ => exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | W64 =>
        cases mw with
        | B8 | H16 | W32 => exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
        | X64 =>
          cases signed with
          | true => exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
          | false =>
            cases addr with
            | Offset rn imm | UnscaledOffset rn imm =>
              dsimp only at hlift
              cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
              | none => rw [hres] at hlift; exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
              | some slotId =>
                simp only [hres, bind, Option.bind] at hlift
                cases hsl : readPrivateSlot64 st slotId with
                | none => simp [hsl] at hlift
                | some sv =>
                  simp only [hsl] at hlift
                  obtain ⟨hsl', hnon32⟩ := readPrivateSlot64_spec hsl
                  exact liftFnInst_private_ldr_sound hvalid hctx hatom_align rfl hchk hres hsl' hnon32 hlift hrev hrel hwp hcont
            | PostIndex rn imm =>
              cases rn with
              | gpr _ | xzr => exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
              | sp =>
                dsimp only at hlift
                cases hres : resolveDirectPrivateSlot lay .sp st 0#64 8 with
                | none => simp [hres] at hlift
                | some slotId =>
                  simp only [hres, bind, Option.bind] at hlift
                  cases hsl : readPrivateSlot64 st slotId with
                  | none => simp [hsl] at hlift
                  | some sv =>
                    simp only [hsl] at hlift
                    obtain ⟨hsl', hnon32⟩ := readPrivateSlot64_spec hsl
                    let newOff : Int := st.spOff + imm.toInt
                    by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
                        decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
                    · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
                      simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
                      exact liftFnInst_private_ldr_postSp_sound hvalid hctx hatom_align hchk hres hsl' hnon32
                        hcond.1.1 hcond.1.2 hcond.2 hlift hrev hrel hwp hcont
                    · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift
                      cases hlift
            | _ => exact liftFnLdrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | str mw rt addr =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases mw with
      | B8 | H16 => exact liftFnStrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | W32 =>
        cases addr with
        | Offset rn imm | UnscaledOffset rn imm =>
          dsimp only at hlift
          cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
          | none => rw [hres] at hlift; exact liftFnStrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
          | some slotId =>
            simp only [hres, bind, Option.bind] at hlift
            cases hr : st.readReg32 rt with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨id, st1⟩; simp only [hr] at hlift
              exact liftFnInst_private_str32_sound hvalid hctx hatom_align rfl hchk hres hr hlift hrev hrel hwp hcont
        | _ => exact liftFnStrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | X64 =>
        cases addr with
        | Offset rn imm | UnscaledOffset rn imm =>
          dsimp only at hlift
          cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
          | none => rw [hres] at hlift; exact liftFnStrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
          | some slotId =>
            simp only [hres, bind, Option.bind] at hlift
            cases hsym : readRegSymForSlot64 st rt with
            | none => simp [hsym] at hlift
            | some p =>
              rcases p with ⟨sv, st1⟩; simp only [hsym] at hlift
              exact liftFnInst_private_str_sound hvalid hctx hatom_align rfl hchk hres hsym hlift hrev hrel hwp hcont
        | PreIndex rn imm =>
          cases rn with
          | gpr _ | xzr => exact liftFnStrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
          | sp =>
            dsimp only at hlift
            let newOff : Int := st.spOff + imm.toInt
            by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
                decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
            · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
              simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
              cases hres : resolveDirectPrivateSlot lay .sp { st with spOff := newOff } 0#64 8 with
              | none =>
                simp only [newOff, hres, bind, Option.bind] at hlift
                cases hmat : materializeEntrySp lay st (st.spOff + imm.toInt) with
                | none => simp [hmat] at hlift
                | some p1 =>
                  rcases p1 with ⟨addrId, st1⟩; simp only [hmat] at hlift
                  cases hval : st1.readReg64 lay rt with
                  | none => simp [hval] at hlift
                  | some p2 =>
                    rcases p2 with ⟨valId, st2⟩; simp only [hval, Option.some.injEq] at hlift; subst hlift
                    have haddr_ev : evalAddrModePure rb (.PreIndex .sp imm) =
                        (rb0.sp + BitVec.ofInt 64 (st.spOff + imm.toInt), some (.sp, rb.sp + imm)) := by
                      dsimp only [evalAddrModePure, MachineRegs.readReg64]
                      rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
                    exact liftFnInst_alloca_str_spWb_sound hvalid hctx hatom_align hchk haddr_ev
                      hcond.1.1 hcond.1.2 hcond.2 hmat hval hrev hrel hwp hcont
              | some slotId =>
                simp only [newOff, hres, bind, Option.bind] at hlift
                cases hsym : readRegSymForSlot64 st rt with
                | none => simp [hsym] at hlift
                | some p =>
                  rcases p with ⟨sv, st1⟩; simp only [hsym] at hlift
                  exact liftFnInst_private_str_preSp_sound hvalid hctx hatom_align hchk
                    hcond.1.1 hcond.1.2 hcond.2 hres hsym hlift hrev hrel hwp hcont
            · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift
              cases hlift
        | PostIndex rn imm =>
          cases rn with
          | gpr _ | xzr => exact liftFnStrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
          | sp =>
            dsimp only at hlift
            let newOff : Int := st.spOff + imm.toInt
            by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
                decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
            · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
              simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
              cases hres : resolveDirectPrivateSlot lay .sp st 0#64 8 with
              | none =>
                simp only [hres, bind, Option.bind] at hlift
                cases hmat : materializeEntrySp lay st st.spOff with
                | none => simp [hmat] at hlift
                | some p1 =>
                  rcases p1 with ⟨addrId, st1⟩; simp only [hmat] at hlift
                  cases hval : st1.readReg64 lay rt with
                  | none => simp [hval] at hlift
                  | some p2 =>
                    rcases p2 with ⟨valId, st2⟩; simp only [hval, Option.some.injEq] at hlift; subst hlift
                    have haddr_ev : evalAddrModePure rb (.PostIndex .sp imm) =
                        (rb0.sp + BitVec.ofInt 64 st.spOff, some (.sp, rb.sp + imm)) := by
                      dsimp only [evalAddrModePure, MachineRegs.readReg64]
                      rw [hrel.sp_eq]
                    exact liftFnInst_alloca_str_spWb_sound hvalid hctx hatom_align hchk haddr_ev
                      hcond.1.1 hcond.1.2 hcond.2 hmat hval hrev hrel hwp hcont
              | some slotId =>
                simp only [hres, bind, Option.bind] at hlift
                cases hsym : readRegSymForSlot64 st rt with
                | none => simp [hsym] at hlift
                | some p =>
                  rcases p with ⟨sv, st1⟩; simp only [hsym] at hlift
                  exact liftFnInst_private_str_postSp_sound hvalid hctx hatom_align hchk
                    hcond.1.1 hcond.1.2 hcond.2 hres hsym hlift hrev hrel hwp hcont
            · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift
              cases hlift
        | _ => exact liftFnStrGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | stp _ _ _ _ =>
      exact liftFnInst_stp_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | ldp _ _ _ _ _ =>
      exact liftFnInst_ldp_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | dataProc1 _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_dataProc1_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | dataProc2 _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_dataProc2_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | dataProc3 _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_dataProc3_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | bitfield _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_bitfield_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | extr _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_extr_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | ldrSimd _ _ _ =>
      exact liftFnInst_ldrSimd_private_or_gen hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
        (fun hgen => liftFnInst_ldrSimd_sound hvalid hctx hatom_align hchk hgen hrev hrel hwp hcont)
    | strSimd _ _ _ =>
      exact liftFnInst_strSimd_private_or_gen hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
        (fun hgen => liftFnStrSimdGen_sound hvalid hctx hatom_align hchk hgen hrev hrel hwp hcont)
    | ldpSimd _ _ _ _ =>
      exact liftFnInst_ldpSimd_private_or_gen hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
        (fun hgen => liftFnLdpSimdGen_sound hvalid hctx hatom_align hchk hgen hrev hrel hwp hcont)
    | stpSimd _ _ _ _ =>
      exact liftFnInst_stpSimd_private_or_gen hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
        (fun hgen => liftFnStpSimdGen_sound hvalid hctx hatom_align hchk hgen hrev hrel hwp hcont)
    | fmovGprVec _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_fmovGprVec_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdImmShift _ _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdImmShift_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdInsDup _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdInsDup_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdThreeSame _ _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdThreeSame_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdTwoRegMisc _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdTwoRegMisc_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdAcrossLanes _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdAcrossLanes_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdPermute _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdPermute_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdExt _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdExt_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdTbl _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdTbl_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdThreeDiff _ _ _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdThreeDiff_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdDupScalar _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdDupScalar_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdAddpScalar _ _ =>
      rw [hpreF]; exact liftFnInst_simdAddpScalar_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdShlScalar _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdShlScalar_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | simdPmull _ _ _ _ _ =>
      rw [hpreF]; exact liftFnInst_simdPmull_sound hctx hatom_align hchk hlift hrev hrel hwp hwrapAlu
    | st1SinglePost _ _ _ _ _ _ _ =>
      exact liftFnInst_st1SinglePost_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | simdLdSt1Single _ _ _ _ _ _ _ _ _ =>
      exact liftFnInst_simdLdSt1Single_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | simdLdSt1Multi _ _ _ _ _ _ _ _ =>
      exact liftFnInst_simdLdSt1Multi_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | simdLdStMulti _ _ _ _ _ _ _ _ =>
      exact liftFnInst_simdLdStMulti_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | simdLd1r _ _ _ _ _ _ =>
      exact liftFnInst_simdLd1r_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | simdLd4r _ _ _ _ _ _ =>
      exact liftFnInst_simdLd4r_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | ldarStlr w isLoad rn rt =>
      cases isLoad with
      | true =>
        exact liftFnLoadAtomic_sound hvalid hctx hatom_align hchk rfl rfl
          (fun bs => by dsimp only [evalMemReadFinish?]; rw [atomOff_add4]; cases w <;> rfl)
          hlift hrev hrel hwp hcont
      | false =>
        exact liftFnStoreAtomic_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | ldxr w acq rn rt =>
      exact liftFnLoadAtomic_sound hvalid hctx hatom_align hchk rfl rfl
        (fun bs => by dsimp only [evalMemReadFinish?]; rw [atomOff_add4]; cases w <;> rfl)
        hlift hrev hrel hwp hcont
    | ldapr w rn rt =>
      exact liftFnLoadAtomic_sound hvalid hctx hatom_align hchk rfl rfl
        (fun bs => by dsimp only [evalMemReadFinish?]; rw [atomOff_add4]; cases w <;> rfl)
        hlift hrev hrel hwp hcont
    | atomicRmw _ _ _ _ _ _ _ =>
      exact liftFnAtomicRmw_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | cas _ _ _ _ _ _ =>
      exact liftFnCas_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | stxr _ _ _ _ _ =>
      exact liftFnStxr_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | _ => simp [liftFnInst] at hlift

end VDec.Lift
