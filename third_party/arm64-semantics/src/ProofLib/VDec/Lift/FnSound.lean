/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnInstSound
public import ProofLib.VDec.Lift.FnEdgeSound
import ProofLib.VDec.Lift.FnTermSound

/-!
# Once-and-for-All Soundness of the Full-Function Lifter (`VDec.Lift.FnSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Main Theorem (`liftFnAtom_sound`)**:
  For ANY `CodeAtom`, `FnMachCFG`, `FnHints`, and `IRFn` satisfying
  `checkFnDecompiled atom m hints fn = true` (certified per function by `by decide +kernel`),
  any `LowIR` proof `IRFnOk fn callees irSpec` together with `CalleeAbiEnv` bridges for called
  functions directly yields a standard `Carbon.AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec`
  over abstract `pl : LinkPlacement` with **zero per-function assembly stepping or simulation
  proofs**.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Straight-Line Instruction Sequence Soundness -/

theorem liftFnInsts_delta {lay : FrameLayout} {st st' : FnLiftState} {insts : List FnMachInst}
    {flavor : AbiFlavor}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInsts lay st insts flavor = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  induction insts generalizing st with
  | nil => simp only [liftFnInsts, Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
  | cons mi rest ih =>
    unfold liftFnInsts at hlift
    cases h1 : liftFnInst lay st mi flavor with
    | none => simp [h1] at hlift
    | some st1 =>
      simp only [h1, bind, Option.bind] at hlift
      obtain ⟨d1, hd1⟩ := liftFnInst_delta hvalid h1
      obtain ⟨d2, hd2⟩ := ih hlift
      exact ⟨d2 ++ d1, by rw [hd2, hd1, List.append_assoc]⟩

theorem liftFnInsts_sound_tail {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {insts : List FnMachInst} {off : Nat} {st st' : FnLiftState} {allowGot : Bool}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs} {P : SepProp}
    {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx lay.maxCalleeStack (lay.frameSize + lay.maxCalleeStack) symSigs callees sretSyms flavor)
    (hchk : checkFnMachInsts atom off insts allowGot = true)
    (hchkSym : checkFnMachInstsSym symSigs insts sretSyms (some atom.id) = true)
    (hlift : liftFnInsts lay st insts flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + fnMachInstsByteLen insts))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post)
    (hcallAddr : CalleeAddrOk onExit ctx lay.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h)
    (hgot : ∀ mi ∈ insts, ∀ t, mi.reloc.gotTarget? = some t → ctx ⊢ GotSlotFrozen pl t) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post := by
  induction insts generalizing off st delta env rb P with
  | nil =>
    simp only [liftFnInsts, Option.some.injEq] at hlift; subst hlift
    have hd : delta = [] := List.append_cancel_right (hrev.symm.trans rfl)
    subst hd
    simpa [fnMachInstsByteLen] using hcont env P rb hrel hwp
  | cons mi rest ih =>
    unfold checkFnMachInsts at hchk
    obtain ⟨hchk1, hchkRest⟩ := Bool.and_eq_true _ _ |>.mp hchk
    unfold checkFnMachInstsSym at hchkSym
    obtain ⟨hchkSym1, hchkSymRest⟩ := Bool.and_eq_true _ _ |>.mp hchkSym
    unfold liftFnInsts at hlift
    cases h1 : liftFnInst lay st mi flavor with
    | none => simp [h1] at hlift
    | some st1 =>
      simp only [h1, bind, Option.bind] at hlift
      obtain ⟨d1, hd1⟩ := liftFnInst_delta hvalid h1
      obtain ⟨d2, hd2⟩ := liftFnInsts_delta hvalid hlift
      have hdeq : delta = d2 ++ d1 :=
        List.append_cancel_right (hrev.symm.trans (by rw [hd2, hd1, List.append_assoc]))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      refine liftFnInst_sound hvalid hctx hatom_align hcallees hchk1 hchkSym1 h1 hd1 hrel hwp ?_ hcallAddr
        (fun t ht => hgot mi (List.mem_cons_self ..) t ht)
      intro env1 P1 rb1 hrel1 hwp1
      refine ih hchkRest hchkSymRest hlift hd2 hrel1 hwp1 ?_
        (fun mi' hmi' t ht => hgot mi' (List.mem_cons_of_mem _ hmi') t ht)
      intro env2 P2 rb2 hrel2 hwp2
      have hoff : off + mi.byteSize + fnMachInstsByteLen rest = off + fnMachInstsByteLen (mi :: rest) := by
        dsimp only [fnMachInstsByteLen]; omega
      rw [hoff]
      exact hcont env2 P2 rb2 hrel2 hwp2

/-- Backwards-compatible wrapper for `liftFnInsts_sound_tail` accepting `CalleeAbiEnv`. -/
theorem liftFnInsts_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {symSigs : List (TargetRef × Nat × Nat)} {sretSyms : List SymId}
    {flavor : AbiFlavor}
    {callees : CalleeEnv} {rb0 : MachineRegs}
    {insts : List FnMachInst} {off : Nat} {st st' : FnLiftState}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs} {P : SepProp}
    {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hcallees : CalleeAbiEnv onExit atom pl ctx lay.maxCalleeStack symSigs callees sretSyms flavor)
    (hchk : checkFnMachInsts atom off insts = true)
    (hchkSym : checkFnMachInstsSym symSigs insts sretSyms (some atom.id) = true)
    (hlift : liftFnInsts lay st insts flavor = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb (pl.atomAddr atom.id))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' (pl.atomAddr atom.id) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + fnMachInstsByteLen insts))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots (pl.atomAddr atom.id) ∗ P') post)
    (hcallAddr : CalleeAddrOk onExit ctx lay.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots (pl.atomAddr atom.id) ∗ P) post :=
  liftFnInsts_sound_tail hvalid hctx hatom_align (hcallees.toTail (Nat.le_add_left _ _))
    hchk hchkSym hlift hrev hrel hwp hcont hcallAddr
    (fun mi hmi t ht => False.elim (checkFnMachInsts_noGot hchk mi hmi t ht))

/-! ## 6. Function Entry Bridge & Top-Level `liftFnAtom_sound` -/

/-- Agreement between entry argument locations `ssaLocs : List (Loc × Ty)` (GPR `.i64` or
    FP/SIMD `v0..v7` `.v128`) in `rb0` and concrete `args : List Val`. -/
@[expose] def valsMatchEntryLocs (rb0 : MachineRegs) : List (Loc × Ty) → List Val → Prop
  | [], [] => True
  | (.gpr idx, .i64) :: rest, .i64 v :: vrest =>
      rb0.readReg64 (.gpr idx) = v ∧ valsMatchEntryLocs rb0 rest vrest
  | (.vreg idx, .v128) :: rest, .v128 v :: vrest =>
      rb0.readVReg128 idx = v ∧ valsMatchEntryLocs rb0 rest vrest
  | _, _ => False

private theorem valsMatchEntryLocs_len {rb0 : MachineRegs} :
    ∀ {locs : List (Loc × Ty)} {vs : List Val},
      valsMatchEntryLocs rb0 locs vs → vs.length = locs.length
  | [], [], _ => rfl
  | (.gpr _, .i64) :: rest, .i64 _ :: vrest, h => by simp [valsMatchEntryLocs_len h.2]
  | (.vreg _, .v128) :: rest, .v128 _ :: vrest, h => by simp [valsMatchEntryLocs_len h.2]
  | [], _ :: _, h => by cases h
  | (.slot _, _) :: _, _, h => by cases h
  | (.vreg _, .i32) :: _, _, h => by cases h
  | (.vreg _, .i64) :: _, _, h => by cases h
  | (.vreg _, .flags) :: _, _, h => by cases h
  | (.vreg _, .v128) :: _, [], h => by cases h
  | (.vreg _, .v128) :: _, .i32 _ :: _, h => by cases h
  | (.vreg _, .v128) :: _, .i64 _ :: _, h => by cases h
  | (.vreg _, .v128) :: _, .flags _ :: _, h => by cases h
  | (.gpr _, .i32) :: _, _, h => by cases h
  | (.gpr _, .v128) :: _, _, h => by cases h
  | (.gpr _, .flags) :: _, _, h => by cases h
  | (.gpr _, .i64) :: _, [], h => by cases h
  | (.gpr _, .i64) :: _, .i32 _ :: _, h => by cases h
  | (.gpr _, .i64) :: _, .v128 _ :: _, h => by cases h
  | (.gpr _, .i64) :: _, .flags _ :: _, h => by cases h

private theorem valsMatchEntryLocs_getElem? {rb0 : MachineRegs} :
    ∀ {locs : List (Loc × Ty)} {vs : List Val} {k : Nat} {idx : BitVec 5},
      valsMatchEntryLocs rb0 locs vs →
      locs[k]? = some (.gpr idx, .i64) →
      vs[k]? = some (.i64 (rb0.readReg64 (.gpr idx)))
  | [], [], _, _, _, hget => by simp at hget
  | (.gpr idx0, .i64) :: rest, .i64 v :: vrest, 0, idx, h, hget => by
      simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq, Loc.gpr.injEq] at hget
      rcases hget with ⟨rfl, _⟩; simp [h.1]
  | (.gpr _, .i64) :: rest, .i64 _ :: vrest, k + 1, idx, h, hget => by
      simp only [List.getElem?_cons_succ] at hget ⊢
      exact valsMatchEntryLocs_getElem? h.2 hget
  | (.vreg _, .v128) :: _, .v128 _ :: _, 0, _, _, hget => by simp at hget
  | (.vreg _, .v128) :: rest, .v128 _ :: vrest, k + 1, idx, h, hget => by
      simp only [List.getElem?_cons_succ] at hget ⊢
      exact valsMatchEntryLocs_getElem? h.2 hget
  | [], _ :: _, _, _, h, _ => by cases h
  | (.slot _, _) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .i32) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .i64) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .flags) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, [], _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, .i32 _ :: _, _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, .i64 _ :: _, _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, .flags _ :: _, _, _, h, _ => by cases h
  | (.gpr _, .i32) :: _, _, _, _, h, _ => by cases h
  | (.gpr _, .v128) :: _, _, _, _, h, _ => by cases h
  | (.gpr _, .flags) :: _, _, _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, [], _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, .i32 _ :: _, _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, .v128 _ :: _, _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, .flags _ :: _, _, _, h, _ => by cases h

private theorem valsMatchEntryLocs_vreg_getElem? {rb0 : MachineRegs} :
    ∀ {locs : List (Loc × Ty)} {vs : List Val} {k : Nat} {idx : BitVec 5},
      valsMatchEntryLocs rb0 locs vs →
      locs[k]? = some (.vreg idx, .v128) →
      vs[k]? = some (.v128 (rb0.readVReg128 idx))
  | [], [], _, _, _, hget => by simp at hget
  | (.vreg idx0, .v128) :: rest, .v128 v :: vrest, 0, idx, h, hget => by
      simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq, Loc.vreg.injEq] at hget
      rcases hget with ⟨rfl, _⟩; simp [h.1]
  | (.vreg _, .v128) :: rest, .v128 _ :: vrest, k + 1, idx, h, hget => by
      simp only [List.getElem?_cons_succ] at hget ⊢
      exact valsMatchEntryLocs_vreg_getElem? h.2 hget
  | (.gpr _, .i64) :: _, .i64 _ :: _, 0, _, _, hget => by simp at hget
  | (.gpr _, .i64) :: rest, .i64 _ :: vrest, k + 1, idx, h, hget => by
      simp only [List.getElem?_cons_succ] at hget ⊢
      exact valsMatchEntryLocs_vreg_getElem? h.2 hget
  | [], _ :: _, _, _, h, _ => by cases h
  | (.slot _, _) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .i32) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .i64) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .flags) :: _, _, _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, [], _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, .i32 _ :: _, _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, .i64 _ :: _, _, _, h, _ => by cases h
  | (.vreg _, .v128) :: _, .flags _ :: _, _, _, h, _ => by cases h
  | (.gpr _, .i32) :: _, _, _, _, h, _ => by cases h
  | (.gpr _, .v128) :: _, _, _, _, h, _ => by cases h
  | (.gpr _, .flags) :: _, _, _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, [], _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, .i32 _ :: _, _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, .v128 _ :: _, _, _, h, _ => by cases h
  | (.gpr _, .i64) :: _, .flags _ :: _, _, _, h, _ => by cases h

private theorem initFnBlockState_entry_sound {pl : LinkPlacement} {lay : FrameLayout} {entryBin : FnBlockInHint}
    {st0 : FnLiftState} {paramTys : List Ty} {rb0 : MachineRegs} {entryArgs : List Val}
    {atomBase : BitVec 64}
    (hchk : checkEntryBin entryBin = true)
    (hinit : initFnBlockState lay entryBin = some (st0, paramTys))
    (hsp_bound : lay.frameSize ≤ rb0.sp.toNat)
    (hsp_align : rb0.sp.toNat % 16 = 0)
    (hvm : valsMatchEntryLocs rb0 entryBin.ssaLocs entryArgs) :
    FnStateRel pl lay rb0 st0 entryArgs.reverse rb0 atomBase ∧
    st0.slots = List.replicate lay.numSlots none := by
  unfold checkEntryBin at hchk
  simp only [Bool.and_eq_true, beq_iff_eq, Bool.not_eq_true', List.all_eq_true] at hchk
  obtain ⟨⟨⟨⟨hsp0, hfl0⟩, hsymAll⟩, hssaAll⟩, _⟩ := hchk
  obtain ⟨hd, hvd, hspT, hspLo, hspHi, hspAl, hslLen, _, hflNext, hgprT, hvregT, hslotT⟩ :=
    initFnBlockState_spec hinit
  simp only [hfl0, Bool.false_eq_true, ↓reduceIte] at hflNext
  have hlen : entryArgs.length = entryBin.ssaLocs.length := valsMatchEntryLocs_len hvm
  have hslots_none : ∀ (sid : Nat) (sv : SymVal), (st0.slots[sid]?).join = some sv → False := by
    intro sid sv hs
    rcases hslotT sid sv hs with ⟨_, hmem⟩ | ⟨k, ty, _, hgetk, _, _⟩
    · have := hsymAll (.slot sid, sv) hmem; simp at this
    · have := hssaAll (.slot sid, ty) (List.mem_of_getElem? hgetk); simp at this
  have hslots_eq : st0.slots = List.replicate lay.numSlots none := by
    apply List.ext_getElem
    · simp [hslLen]
    · intro i hi1 hi2
      rw [List.getElem_replicate]
      cases hget : st0.slots[i] with
      | none => rfl
      | some sv =>
        exfalso; apply hslots_none i sv
        rw [List.getElem?_eq_getElem hi1, hget]; rfl
  refine ⟨{
    depth := hd
    vdepth := hvd
    slots_len := hslLen
    len_eq := by simp [hlen, hflNext.2]
    sp_bound := hsp_bound
    sp_align := hsp_align
    sp_eq := by rw [hspT, hsp0]; simp
    sp_range := by rw [hspT]; exact ⟨hspLo, hspHi⟩
    sp_off_align := by rw [hspT]; exact hspAl
    d_saved := SimdCalleePreservedMask.refl _ rb0
    gpr_ok := ?_
    vreg_ok := by
      intro idx id hv
      obtain ⟨k, hk, hgetk, rfl⟩ := hvregT idx id hv
      have hget_v := valsMatchEntryLocs_vreg_getElem? hvm hgetk
      have hrev_v := envGet_reverse_of_getElem?' entryArgs id _ hget_v
      rw [hlen, ← hflNext.2] at hrev_v
      exact ⟨by rw [hflNext.2]; exact hk, hrev_v⟩
    slots_wf := fun sid sv hs => (hslots_none sid sv hs).elim
    flags_ok := fun _ hf => by rw [hflNext.1] at hf; cases hf }, hslots_eq⟩
  intro idx sv h31 hg
  rcases hgprT idx sv h31 hg with ⟨hsym_sv, hmem⟩ | ⟨k, ty, hk, hgetk, _, rfl⟩
  · have h1 := hsymAll (.gpr idx, sv) hmem
    cases sv with
    | ssa _ _ | entrySp _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp at h1
    | savedCallee c =>
      have hidx : idx = c.toIdx := beq_iff_eq.mp h1
      subst hidx
      exact ⟨trivial, (CalleeReg.read_eq_readReg64 rb0 c).symm⟩
  · have h1 := hssaAll (.gpr idx, ty) (List.mem_of_getElem? hgetk)
    cases ty with
    | i32 | v128 | flags => simp at h1
    | i64 =>
      have hget_v := valsMatchEntryLocs_getElem? hvm hgetk
      have hrev_v := envGet_reverse_of_getElem?' entryArgs k _ hget_v
      rw [hlen, ← hflNext.2] at hrev_v
      exact ⟨by rw [hflNext.2]; exact hk, hrev_v⟩

private theorem liftFnBlocks_getElem? (flavor : AbiFlavor) (m : FnMachCFG) (hints : FnHints) :
    ∀ (idx : Nat) (mbs : List FnMachBlock) (irbs : List BasicBlock) (k : Nat) (irb : BasicBlock),
      liftFnBlocks m hints idx mbs flavor = some irbs →
      irbs[k]? = some irb →
      ∃ mb, mbs[k]? = some mb ∧ liftFnBlock m hints (idx + k) mb flavor = some irb := by
  intro idx mbs
  induction mbs generalizing idx with
  | nil =>
    intro irbs k irb h hget
    simp only [liftFnBlocks, Option.some.injEq] at h; subst h; simp at hget
  | cons mb rest ih =>
    intro irbs k irb h hget
    unfold liftFnBlocks at h
    cases hb : liftFnBlock m hints idx mb flavor with
    | none => simp [hb] at h
    | some irb0 =>
      simp only [hb, bind, Option.bind] at h
      cases hrest : liftFnBlocks m hints (idx + 1) rest flavor with
      | none => simp [hrest] at h
      | some irRest =>
        simp only [hrest, Option.some.injEq] at h; subst h
        cases k with
        | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq] at hget; subst hget
          exact ⟨mb, rfl, by simpa using hb⟩
        | succ k' =>
          simp only [List.getElem?_cons_succ] at hget
          obtain ⟨mb', hmb', hlb'⟩ := ih (idx + 1) irRest k' irb hrest hget
          exact ⟨mb', hmb', by simpa [Nat.add_assoc, Nat.add_comm 1 k'] using hlb'⟩

private theorem liftFnBlocks_of_mach_getElem? (flavor : AbiFlavor) (m : FnMachCFG) (hints : FnHints) :
    ∀ (idx : Nat) (mbs : List FnMachBlock) (irbs : List BasicBlock) (k : Nat) (mb : FnMachBlock),
      liftFnBlocks m hints idx mbs flavor = some irbs →
      mbs[k]? = some mb →
      ∃ irb, liftFnBlock m hints (idx + k) mb flavor = some irb := by
  intro idx mbs
  induction mbs generalizing idx with
  | nil => intro _ _ _ _ hget; simp at hget
  | cons mb0 rest ih =>
    intro irbs k mb h hget
    unfold liftFnBlocks at h
    cases hb : liftFnBlock m hints idx mb0 flavor with
    | none => simp [hb] at h
    | some irb0 =>
      simp only [hb, bind, Option.bind] at h
      cases hrest : liftFnBlocks m hints (idx + 1) rest flavor with
      | none => simp [hrest] at h
      | some irRest =>
        cases k with
        | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq] at hget; subst hget
          exact ⟨irb0, by simpa using hb⟩
        | succ k' =>
          simp only [List.getElem?_cons_succ] at hget
          obtain ⟨irb', hlb'⟩ := ih (idx + 1) irRest k' mb hrest hget
          exact ⟨irb', by simpa [Nat.add_assoc, Nat.add_comm 1 k'] using hlb'⟩

/-- ABI-to-IR contract bridge for a full function with stack frame and direct calls. -/
structure FnAbiBridge (hints : FnHints) (entryBin : FnBlockInHint)
    (irSpec : IRCallSpec) (abiSpec : AbiSpec) (flavor : AbiFlavor := .sysv) : Prop where
  stackEq : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack
  pre_ok : ∀ (rb0 : MachineRegs),
    abiSpec.pre rb0 ⊢
      ∃ₛ args : List Val, ⌜valsMatchEntryLocs rb0 entryBin.ssaLocs args⌝ ∗ irSpec.pre args
  post_ok : ∀ (rb0 rb' : MachineRegs) (args retVals : List Val),
    CalleeSavedPreservedFor flavor rb0 rb' →
    valsMatchEntryLocs rb0 entryBin.ssaLocs args →
    valsMatchRetRegs rb' hints.retRegs retVals →
    irSpec.post args retVals ⊢ abiSpec.post rb0 rb'

private theorem wpOps_nil_unreachable_reaches
    {onExit : ProcessOutcome → Prop} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {pc : BitVec 64} {F : SepProp}
    {post : BitVec 64 → SepProp} {ops : List Op} {env : List Val} {P : SepProp}
    {k : List Val → SepProp → Prop}
    (hops : ops = [])
    (hk : ∀ e Q, k e Q → False)
    (hwp : wpOps callees allocaBase ops env P k) :
    Reaches onExit pc (F ∗ P) post := by
  induction hwp with
  | nil h => exact False.elim (hk _ _ h)
  | step _ _ _ => cases hops
  | conseq hpre _ ih =>
      exact Reaches.conseq (sepConj_mono_right F hpre) (fun _ => Entails.rfl) (ih hops hk)
  | bupd _ ih =>
      exact Reaches.bupd_left (bupd_frame_l F _) (ih hops hk)
  | @pure_left _ _ φ P0 _ _ ih =>
      refine Reaches.conseq
        (Entails.of_eq (show F ∗ (⌜φ⌝ ∗ P0) = ⌜φ⌝ ∗ (F ∗ P0) by sep_perm))
        (fun _ => Entails.rfl) ?_
      exact Reaches.pure_left fun hφ => ih hφ hops hk
  | @exists_left α _ _ f _ _ ih =>
      refine Reaches.conseq
        (Entails.of_eq (show F ∗ (∃ₛ x, f x) = ∃ₛ x, (F ∗ f x) by
          simp only [sepExists_sepConj_right]))
        (fun _ => Entails.rfl) ?_
      exact Reaches.exists_left fun x => ih x hops hk
  | @materialize_uninit _ _ R _ addr len _ ih =>
      exact Reaches.conseq (by sep_perm) (fun _ => Entails.rfl)
        (Reaches.materialize_uninit addr len fun bs hbs =>
          Reaches.conseq (by sep_perm) (fun _ => Entails.rfl) (ih bs hbs hops hk))

private theorem stackBelow_le_sp (sp : BitVec 64) (cap : Nat) :
    StackBelow sp cap ⊢ ⌜cap ≤ sp.toNat⌝ ∗ StackBelow sp cap := by
  unfold StackBelow
  refine pure_sepConj_elim_left fun hcap => ?_
  exact pure_sepConj_intro_left hcap (pure_sepConj_intro_left hcap Entails.rfl)

private theorem liftFnAtom_sound_core {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (inv : (AllocaId → BitVec 64) → Prop)
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGotAt atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hinv : ∀ (rb0 : MachineRegs),
      hints.layout.checkValid = true →
      hints.layout.frameSize + hints.layout.maxCalleeStack ≤ rb0.sp.toNat →
      rb0.sp.toNat % 16 = 0 →
      (∀ (i sz : Nat), hints.layout.allocaSizes[i]? = some sz →
        (allocaBaseOf hints.layout rb0.sp i).toNat + sz ≤ USER_VA_LIMIT) →
      inv (allocaBaseOf hints.layout rb0.sp))
    (hok : IRFnOkWith inv fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id + BitVec.ofNat 64 m.entryOff) ctx abiSpec flavor := by
  unfold checkFnDecompiledGotAt at hdec
  obtain ⟨hchkAtom, hliftEq⟩ := Bool.and_eq_true _ _ |>.mp hdec
  have hlift : liftFnAt m hints flavor = some fn := beq_iff_eq.mp hliftEq
  unfold liftFnAt at hlift
  by_cases hvalid : hints.layout.checkValid = true
  · simp only [hvalid, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
    by_cases hlen : (hints.blockIns.length != m.blocks.length) = true
    · simp [hlen] at hlift
    · simp only [Bool.eq_false_iff.mpr hlen, Bool.false_eq_true, ↓reduceIte, hentryBin, bind, Option.bind] at hlift
      cases hEntryMb : m.blocks[m.entry]? with
      | none => simp [hEntryMb] at hlift
      | some entryMb =>
        simp only [hEntryMb] at hlift
        by_cases hOff0 : (entryMb.startOff != m.entryOff) = true
        · simp [hOff0] at hlift
        · have hStart0 : entryMb.startOff = m.entryOff := by
            simpa [bne_iff_ne] using Bool.eq_false_iff.mpr hOff0
          simp only [Bool.eq_false_iff.mpr hOff0, Bool.false_eq_true, ↓reduceIte] at hlift
          by_cases hEchk : checkEntryBin entryBin = true
          · simp only [hEchk, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
            cases hirBlocks : liftFnBlocks m hints 0 m.blocks flavor with
            | none => simp [hirBlocks] at hlift
            | some irBlocks =>
              simp only [hirBlocks, Option.some.injEq] at hlift
              subst hlift
              let lay := hints.layout
              have hInitOfMach : ∀ (bid : Nat) (b : FnMachBlock), m.blocks[bid]? = some b →
                  ∃ bin stTgt paramTys, hints.blockIns[bid]? = some bin ∧
                    initFnBlockState lay bin = some (stTgt, paramTys) := by
                intro bid b hb
                obtain ⟨_, hlb⟩ := liftFnBlocks_of_mach_getElem? flavor m hints 0 m.blocks irBlocks bid b hirBlocks hb
                rw [Nat.zero_add] at hlb; unfold liftFnBlock at hlb
                cases hbin : hints.blockIns[bid]? with
                | none => simp [hbin] at hlb
                | some bin =>
                  simp only [hbin, bind, Option.bind] at hlb
                  cases hinit : initFnBlockState hints.layout bin with
                  | none => simp [hinit] at hlb
                  | some p0 => exact ⟨bin, p0.1, p0.2, rfl, hinit⟩
              apply AbiCallOk.of_exact_stack
              intro rb0 hsp_align
              rw [hbridge.stackEq]
              -- Extract total capacity bound `frameSize + maxCalleeStack ≤ rb0.sp.toNat` and split StackBelow.
              have halloc : StackBelow rb0.sp (lay.frameSize + lay.maxCalleeStack) ⊢
                  ⌜lay.frameSize + lay.maxCalleeStack ≤ rb0.sp.toNat⌝ ∗
                    ⌜lay.frameSize ≤ rb0.sp.toNat⌝ ∗
                    StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                    ptsToUninit (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.frameSize := by
                refine Entails.trans (stackBelow_le_sp rb0.sp (lay.frameSize + lay.maxCalleeStack)) ?_
                have h := stackBelow_alloc (sp := rb0.sp)
                  (cap := lay.frameSize + lay.maxCalleeStack) (frame := lay.frameSize)
                  (Nat.le_add_right _ _)
                exact sepConj_mono_right _ (by simpa [Nat.add_sub_cancel_left] using h)
              have hpre_eq := Entails.of_eq (show
                  ctx ∗ regsOwn rb0 ∗
                    (⌜lay.frameSize + lay.maxCalleeStack ≤ rb0.sp.toNat⌝ ∗
                      ⌜lay.frameSize ≤ rb0.sp.toNat⌝ ∗
                      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                      ptsToUninit (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.frameSize) ∗
                    (∃ₛ args, ⌜valsMatchEntryLocs rb0 entryBin.ssaLocs args⌝ ∗ irSpec.pre args) =
                  ⌜lay.frameSize + lay.maxCalleeStack ≤ rb0.sp.toNat⌝ ∗
                    ⌜lay.frameSize ≤ rb0.sp.toNat⌝ ∗
                    (∃ₛ args, ⌜valsMatchEntryLocs rb0 entryBin.ssaLocs args⌝ ∗
                      (ctx ∗ regsOwn rb0 ∗
                        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                        ptsToUninit (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.frameSize ∗
                        irSpec.pre args))
                  by
                    simp only [sepExists_sepConj_right]
                    congr 1; funext args; sep_perm)
              refine Reaches.conseq (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right _
                (sepConj_mono halloc (hbridge.pre_ok rb0)))) hpre_eq) (fun _ => Entails.rfl) ?_
              apply Reaches.pure_left; intro hcap_bound
              apply Reaches.pure_left; intro hsp_bound
              apply Reaches.exists_left; intro entryArgs
              apply Reaches.pure_left; intro hEntryArgs
              obtain ⟨entryBin', stEntry, entryParamTys, hentryBin', hinitEntry⟩ :=
                hInitOfMach m.entry entryMb hEntryMb
              rw [hentryBin] at hentryBin'; simp only [Option.some.injEq] at hentryBin'; subst hentryBin'
              obtain ⟨hrelEntry, hslotsEntry⟩ :=
                initFnBlockState_entry_sound (atomBase := pl.atomAddr atom.id) hEchk hinitEntry hsp_bound hsp_align hEntryArgs
              have hsplit := framePartition_split (pl := pl) (rb0 := rb0) (env := entryArgs.reverse)
                (nextId := stEntry.nextId) (atomBase := pl.atomAddr atom.id) hvalid
              rw [← hslotsEntry] at hsplit
              refine Reaches.conseq
                (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right (regsOwn rb0)
                  (sepConj_mono_right _ (sepConj_mono_left (irSpec.pre entryArgs) hsplit))))
                  (Entails.of_eq (show
                    ctx ∗ regsOwn rb0 ∗
                      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                      (allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0 ∗
                        framePrivateOwn pl lay rb0 entryArgs.reverse stEntry.nextId stEntry.slots (pl.atomAddr atom.id)) ∗
                      irSpec.pre entryArgs =
                    ctx ∗ regsOwn rb0 ∗
                      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                      framePrivateOwn pl lay rb0 entryArgs.reverse stEntry.nextId stEntry.slots (pl.atomAddr atom.id) ∗
                      (irSpec.pre entryArgs ∗ allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0) by sep_perm)))
                (fun _ => Entails.rfl) ?_
              have hva_ent :
                  ctx ∗ regsOwn rb0 ∗
                    StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                    framePrivateOwn pl lay rb0 entryArgs.reverse stEntry.nextId stEntry.slots (pl.atomAddr atom.id) ∗
                    (irSpec.pre entryArgs ∗ allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0) ⊢
                  ⌜∀ (i sz : Nat), lay.allocaSizes[i]? = some sz →
                    (allocaBaseOf lay rb0.sp i).toNat + sz ≤ USER_VA_LIMIT⌝ :=
                Entails.trans (sepConj_elim_right ctx _)
                  (Entails.trans (sepConj_elim_right (regsOwn rb0) _)
                    (Entails.trans (sepConj_elim_right _ _)
                      (Entails.trans (sepConj_elim_right _ _)
                        (Entails.trans (sepConj_elim_right (irSpec.pre entryArgs) _)
                          (allocasUninit_va_bounds_all (fun i sz hi => frameLayout_alloca_pos hvalid hi))))))
              refine Reaches.assert_pure hva_ent fun hva_all => ?_
              let irTailPost : List Val → SepProp :=
                match lay.allocaSizes with
                | [] => fun rv => irSpec.post entryArgs rv ∗ allocasUninit (allocaBaseOf lay rb0.sp) [] 0
                | _ => irSpec.post entryArgs
              have hir : IRReaches
                  { name := "", entry := m.entry, params := entryBin.ssaLocs.map Prod.snd,
                    retTys := hints.retRegs.map Prod.snd, allocas := lay.allocaSizes, blocks := irBlocks }
                  callees (allocaBaseOf lay rb0.sp)
                  (fun retVals => irSpec.post entryArgs retVals ∗
                    allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0)
                  m.entry entryArgs
                  (irSpec.pre entryArgs ∗
                    allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0)
                  (tailPost := irTailPost) :=
                hok (allocaBaseOf lay rb0.sp) entryArgs (hinv rb0 hvalid hcap_bound hsp_align hva_all)
              let finalPost : BitVec 64 → SepProp := fun pc' =>
                ⌜pc' = rb0.x30⌝ ∗
                ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗
                  regsOwn rb' ∗ StackBelow rb0.sp (lay.frameSize + lay.maxCalleeStack) ∗
                  abiSpec.post rb0 rb'
              have hmain : ∀ {bid args P},
                  IRReaches
                    { name := "", entry := m.entry, params := entryBin.ssaLocs.map Prod.snd,
                      retTys := hints.retRegs.map Prod.snd, allocas := lay.allocaSizes, blocks := irBlocks }
                    callees (allocaBaseOf lay rb0.sp)
                    (fun retVals => irSpec.post entryArgs retVals ∗
                      allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0)
                    bid args P
                    (tailPost := irTailPost) →
                  ∀ (mb : FnMachBlock) (bin : FnBlockInHint) (st0 : FnLiftState) (paramTys : List Ty)
                    (rb : MachineRegs),
                    m.blocks[bid]? = some mb →
                    hints.blockIns[bid]? = some bin →
                    initFnBlockState lay bin = some (st0, paramTys) →
                    FnStateRel pl lay rb0 st0 args.reverse rb (pl.atomAddr atom.id) →
                    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 mb.startOff)
                      (ctx ∗ regsOwn rb ∗
                        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                        framePrivateOwn pl lay rb0 args.reverse st0.nextId st0.slots (pl.atomAddr atom.id) ∗ P)
                      finalPost := by
                intro bid args P hreach
                induction hreach with
                | conseq hpre _ ih =>
                  intro mb bin st0 paramTys rb hmb hbin hinit hrel
                  refine Reaches.conseq (sepConj_mono_right ctx (sepConj_mono_right _
                    (sepConj_mono_right _ (sepConj_mono_right _ hpre)))) (fun _ => Entails.rfl)
                    (ih mb bin st0 paramTys rb hmb hbin hinit hrel)
                | bupd hupd _ ih =>
                  intro mb bin st0 paramTys rb hmb hbin hinit hrel
                  refine Reaches.bupd_left
                    (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right _
                      (sepConj_mono_right _ (sepConj_mono_right _ hupd))))
                      (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right _
                        (sepConj_mono_right _ (bupd_frame_l _ _))))
                        (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right _ (bupd_frame_l _ _)))
                          (Entails.trans (sepConj_mono_right ctx (bupd_frame_l _ _)) (bupd_frame_l _ _)))))
                    (ih mb bin st0 paramTys rb hmb hbin hinit hrel)
                | @pure_left _ args' φ P0 _ ih =>
                  intro mb bin st0 paramTys rb hmb hbin hinit hrel
                  refine Reaches.conseq (Entails.of_eq (show
                    ctx ∗ regsOwn rb ∗
                      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                      framePrivateOwn pl lay rb0 args'.reverse st0.nextId st0.slots (pl.atomAddr atom.id) ∗ (⌜φ⌝ ∗ P0) =
                    ⌜φ⌝ ∗ (ctx ∗ regsOwn rb ∗
                      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                      framePrivateOwn pl lay rb0 args'.reverse st0.nextId st0.slots (pl.atomAddr atom.id) ∗ P0) by sep_perm))
                    (fun _ => Entails.rfl) ?_
                  apply Reaches.pure_left; intro hφ
                  exact ih hφ mb bin st0 paramTys rb hmb hbin hinit hrel
                | @exists_left α _ args' Φ _ ih =>
                  intro mb bin st0 paramTys rb hmb hbin hinit hrel
                  refine Reaches.conseq (Entails.of_eq (show
                    ctx ∗ regsOwn rb ∗
                      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                      framePrivateOwn pl lay rb0 args'.reverse st0.nextId st0.slots (pl.atomAddr atom.id) ∗ (∃ₛ x, Φ x) =
                    ∃ₛ x, (ctx ∗ regsOwn rb ∗
                      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                      framePrivateOwn pl lay rb0 args'.reverse st0.nextId st0.slots (pl.atomAddr atom.id) ∗ Φ x)
                    by simp only [sepExists_sepConj_right])) (fun _ => Entails.rfl) ?_
                  apply Reaches.exists_left; intro x
                  exact ih x mb bin st0 paramTys rb hmb hbin hinit hrel
                | @materialize_uninit _ args' R addr len _ ih =>
                  intro mb bin st0 paramTys rb hmb hbin hinit hrel
                  exact Reaches.conseq (by sep_perm) (fun _ => Entails.rfl)
                    (Reaches.materialize_uninit addr len fun bs hbs =>
                      Reaches.conseq (by sep_perm) (fun _ => Entails.rfl)
                        (ih bs hbs mb bin st0 paramTys rb hmb hbin hinit hrel))
                | @step_block bid' args' P' irb K hgetIr hwp _ ih =>
                  intro mb bin st0 paramTys rb hmb hbin hinit hrel0
                  obtain ⟨mb', hmb', hlb⟩ :=
                    liftFnBlocks_getElem? flavor m hints 0 m.blocks irBlocks bid' irb hirBlocks hgetIr
                  rw [hmb] at hmb'; simp only [Option.some.injEq] at hmb'; subst hmb'
                  rw [Nat.zero_add] at hlb; unfold liftFnBlock at hlb
                  have hinit' : initFnBlockState hints.layout bin = some (st0, paramTys) := hinit
                  simp only [hbin, hinit', bind, Option.bind] at hlb
                  by_cases hbu : mb.isUnreachable = true
                  · simp only [hbu, ↓reduceIte, Option.some.injEq] at hlb
                    subst hlb
                    unfold wpBlock at hwp; dsimp only [wpTerm] at hwp
                    exact Reaches.conseq
                      (Entails.of_eq (show
                        ctx ∗ regsOwn rb ∗
                          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                          framePrivateOwn pl lay rb0 args'.reverse st0.nextId st0.slots (pl.atomAddr atom.id) ∗ P' =
                        (ctx ∗ regsOwn rb ∗
                          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                          framePrivateOwn pl lay rb0 args'.reverse st0.nextId st0.slots (pl.atomAddr atom.id)) ∗ P'
                        by sep_perm))
                      (fun _ => Entails.rfl)
                      (wpOps_nil_unreachable_reaches rfl (fun _ _ h => h) hwp)
                  simp only [Bool.eq_false_iff.mpr hbu, Bool.false_eq_true, ↓reduceIte] at hlb
                  cases hinsts : liftFnInsts hints.layout st0 mb.insts flavor with
                  | none => simp [hinsts] at hlb
                  | some st1 =>
                    simp only [hinsts] at hlb
                    cases hterm : liftFnTerm m hints st1 (mb.startOff + fnMachInstsByteLen mb.insts) mb.term flavor with
                    | none => simp [hterm] at hlb
                    | some p2 =>
                      rcases p2 with ⟨irTerm, st2⟩
                      simp only [hterm, Option.some.injEq] at hlb; subst hlb
                      obtain ⟨hatom_al, hchkB, hchkSymInsts⟩ := checkFnMachAtom_block hchkAtom hmb
                      have hchkTermSym := checkFnMachAtom_block_term_sym hchkAtom hmb
                      unfold checkFnMachBlock at hchkB
                      obtain ⟨hchkInsts, hchkTerm⟩ := Bool.and_eq_true _ _ |>.mp hchkB
                      have hrev0 : st0.revOps = [] := (initFnBlockState_spec hinit).2.2.2.2.2.2.2.1
                      obtain ⟨dInsts, hdInsts⟩ := liftFnInsts_delta hvalid hinsts
                      obtain ⟨dTerm, hdTerm⟩ := liftFnTerm_delta hvalid hall64 hterm
                      have hops_eq : st2.revOps.reverse = dInsts.reverse ++ dTerm.reverse := by
                        rw [hdTerm, hdInsts, hrev0, List.append_nil, List.reverse_append]
                      unfold wpBlock at hwp; dsimp only at hwp; rw [hops_eq] at hwp
                      refine liftFnInsts_sound_tail hvalid hctx hatom_al hcallees hchkInsts hchkSymInsts hinsts hdInsts
                        hrel0 hwp ?_ hcallAddr
                        (fun mi hmi t ht => gotSlotsOk_of_mem_block_inst hgot (List.mem_of_getElem? hmb) hmi ht)
                      intro env1 Q1 rb1 hrel1 hwp1
                      refine liftFnTerm_sound_tail hvalid hall64 hctx hatom_al hcallees hcallAddr hchkTerm hchkTermSym
                        hterm hdTerm hrel1 hwp1 hInitOfMach ?_ ?_ ?_
                      · intro nextBid nextMb nextBin nextSt0 nextPT nextArgs Q2
                            hnextMb hnextBin hnextInit hnextRel hK2
                        exact ih nextBid nextArgs Q2 hK2 nextMb nextBin nextSt0 nextPT rb1
                          hnextMb hnextBin hnextInit hnextRel
                      · intro retVals Q2 hcs hretMatch hpostIr
                        refine Reaches.bupd_left
                          (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right (regsOwn rb1)
                            (sepConj_mono_right _ (sepConj_mono_right _ hpostIr))))
                            (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right (regsOwn rb1)
                              (sepConj_mono_right _ (bupd_frame_l _ _))))
                              (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right (regsOwn rb1) (bupd_frame_l _ _)))
                                (Entails.trans (sepConj_mono_right ctx (bupd_frame_l _ _)) (bupd_frame_l _ _))))) ?_
                        have hremerge := framePartition_remerge (pl := pl) (lay := lay) (rb0 := rb0)
                          (env := env1) (nextId := st1.nextId) (slots := st1.slots) (atomBase := pl.atomAddr atom.id) hvalid
                        have hfree := stackBelow_free_uninit (sp := rb0.sp)
                          (rem := lay.maxCalleeStack) (frame := lay.frameSize) hsp_bound
                        rw [Nat.add_comm lay.maxCalleeStack lay.frameSize] at hfree
                        have hpost_abi := hbridge.post_ok rb0 rb1 entryArgs retVals hcs hEntryArgs hretMatch
                        have hbupd_fin :
                            ctx ∗ regsOwn rb1 ∗
                              StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                              framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗
                              (irSpec.post entryArgs retVals ∗
                                allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0) ⊢
                            |==> (ctx ∗ regsOwn rb1 ∗
                              StackBelow rb0.sp (lay.frameSize + lay.maxCalleeStack) ∗
                              abiSpec.post rb0 rb1) := by
                          refine Entails.trans (Entails.of_eq (show
                            ctx ∗ regsOwn rb1 ∗
                              StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                              framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id) ∗
                              (irSpec.post entryArgs retVals ∗
                                allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0) =
                            (ctx ∗ regsOwn rb1 ∗
                              StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                              irSpec.post entryArgs retVals) ∗
                            (allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0 ∗
                              framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots (pl.atomAddr atom.id)) by sep_perm)) ?_
                          refine Entails.trans (sepConj_mono_right _ hremerge) ?_
                          refine Entails.trans (bupd_frame_l _ _) ?_
                          refine bupd_mono ?_
                          refine Entails.trans (Entails.of_eq (show
                            (ctx ∗ regsOwn rb1 ∗
                              StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                              irSpec.post entryArgs retVals) ∗
                            ptsToUninit (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.frameSize =
                            ctx ∗ regsOwn rb1 ∗
                              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                                ptsToUninit (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.frameSize) ∗
                              irSpec.post entryArgs retVals by sep_perm)) ?_
                          rw [hfree]
                          exact sepConj_mono_right ctx (sepConj_mono_right (regsOwn rb1)
                            (sepConj_mono_right _ hpost_abi))
                        refine Reaches.bupd_left hbupd_fin ?_
                        refine Reaches.conseq Entails.rfl ?_
                          (Reaches.refl onExit rb0.x30
                            (ctx ∗ regsOwn rb1 ∗
                              StackBelow rb0.sp (lay.frameSize + lay.maxCalleeStack) ∗
                              abiSpec.post rb0 rb1))
                        intro pc'
                        refine sepConj_mono_right ⌜pc' = rb0.x30⌝ ?_
                        refine Entails.trans (sepConj_elim_right ctx _) ?_
                        refine Entails.trans ?_ (sepExists_intro
                          (fun rb' => ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗
                            StackBelow rb0.sp (lay.frameSize + lay.maxCalleeStack) ∗
                            abiSpec.post rb0 rb') rb1)
                        exact Entails.trans (Entails.of_eq (emp_sepConj _).symm)
                          (sepConj_mono (pure_intro hcs) Entails.rfl)
                      · intro rb' retVals Q2 hcs hretMatch hpostIr
                        have hpost_abi := hbridge.post_ok rb0 rb' entryArgs retVals hcs hEntryArgs hretMatch
                        have hq : Q2 ⊢ |==> abiSpec.post rb0 rb' := by
                          have h1 : Q2 ⊢ |==> irSpec.post entryArgs retVals := by
                            cases hA : lay.allocaSizes with
                            | nil =>
                              rw [hA] at hpostIr
                              simpa [allocasUninit, sepConj_emp] using hpostIr
                            | cons a as =>
                              rw [hA] at hpostIr
                              simpa [irTailPost, hA] using hpostIr
                          exact Entails.trans h1 (bupd_mono hpost_abi)
                        refine Entails.trans (sepConj_mono_right (regsOwn rb')
                          (sepConj_mono_right _ hq)) ?_
                        refine Entails.trans (sepConj_mono_right (regsOwn rb') (bupd_frame_l _ _)) ?_
                        refine Entails.trans (bupd_frame_l _ _) (bupd_mono ?_)
                        refine Entails.trans (Entails.of_eq (emp_sepConj _).symm) ?_
                        refine sepConj_mono (pure_intro rfl) ?_
                        refine Entails.trans ?_ (sepExists_intro
                          (fun rb'' => ⌜CalleeSavedPreservedFor flavor rb0 rb''⌝ ∗ regsOwn rb'' ∗
                            StackBelow rb0.sp (lay.frameSize + lay.maxCalleeStack) ∗
                            abiSpec.post rb0 rb'') rb')
                        exact Entails.trans (Entails.of_eq (emp_sepConj _).symm)
                          (sepConj_mono (pure_intro hcs) Entails.rfl)
              have hrun := hmain hir entryMb entryBin stEntry entryParamTys rb0
                hEntryMb hentryBin hinitEntry hrelEntry
              rw [hStart0] at hrun
              exact hrun
          · simp [Bool.eq_false_iff.mpr hEchk] at hlift
  · simp [Bool.eq_false_iff.mpr hvalid] at hlift

private theorem checkFnDecompiledAt_split {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints}
    {fn : IRFn} {flavor : AbiFlavor}
    (hdec : checkFnDecompiledAt atom m hints fn flavor = true) :
    checkFnDecompiledGotAt atom m hints fn flavor = true ∧ m.hasGotRelocs = false := by
  unfold checkFnDecompiledAt at hdec
  obtain ⟨hmach, hlift⟩ := Bool.and_eq_true _ _ |>.mp hdec
  exact ⟨Bool.and_eq_true _ _ |>.mpr ⟨checkFnMachAtom_mono_got hmach, hlift⟩,
    checkFnMachAtom_noGot hmach⟩

private theorem liftFnTerm_withEntryOff0 (m : FnMachCFG) (hints : FnHints)
    (st : FnLiftState) (termOff : Nat) (term? : Option FnMachInst) (flavor : AbiFlavor) :
    liftFnTerm { m with entryOff := 0 } hints st termOff term? flavor =
      liftFnTerm m hints st termOff term? flavor := by
  cases term? <;> rfl

private theorem liftFnBlock_withEntryOff0 (m : FnMachCFG) (hints : FnHints)
    (bid : BlockId) (mb : FnMachBlock) (flavor : AbiFlavor) :
    liftFnBlock { m with entryOff := 0 } hints bid mb flavor =
      liftFnBlock m hints bid mb flavor := by
  simp only [liftFnBlock, liftFnTerm_withEntryOff0]

private theorem liftFnBlocks_withEntryOff0 (m : FnMachCFG) (hints : FnHints)
    (bid : BlockId) (mbs : List FnMachBlock) (flavor : AbiFlavor) :
    liftFnBlocks { m with entryOff := 0 } hints bid mbs flavor =
      liftFnBlocks m hints bid mbs flavor := by
  induction mbs generalizing bid with
  | nil => rfl
  | cons mb rest ih => simp only [liftFnBlocks, liftFnBlock_withEntryOff0, ih]

private theorem liftFnAt_withEntryOff0 (m : FnMachCFG) (hints : FnHints) (flavor : AbiFlavor) :
    liftFnAt { m with entryOff := 0 } hints flavor = liftFn m hints flavor := by
  simp only [liftFnAt, liftFn, liftFnBlocks_withEntryOff0]

private theorem checkFnMachAtom_withEntryOff0 (atom : CodeAtom) (m : FnMachCFG) (allowGot : Bool) :
    checkFnMachAtom atom { m with entryOff := 0 } allowGot = checkFnMachAtom atom m allowGot :=
  rfl

private theorem checkFnDecompiledGot_eq_zeroOff (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints)
    (fn : IRFn) (flavor : AbiFlavor) :
    checkFnDecompiledGotAt atom { m with entryOff := 0 } hints fn flavor =
      checkFnDecompiledGot atom m hints fn flavor := by
  simp only [checkFnDecompiledGotAt, checkFnDecompiledGot, checkFnMachAtom_withEntryOff0,
    liftFnAt_withEntryOff0]

private theorem checkFnDecompiled_eq_zeroOff (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints)
    (fn : IRFn) (flavor : AbiFlavor) :
    checkFnDecompiledAt atom { m with entryOff := 0 } hints fn flavor =
      checkFnDecompiled atom m hints fn flavor := by
  simp only [checkFnDecompiledAt, checkFnDecompiled, checkFnMachAtom_withEntryOff0,
    liftFnAt_withEntryOff0]

private theorem checkFnDecompiledGot_zeroOff {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints}
    {fn : IRFn} {flavor : AbiFlavor}
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true) :
    checkFnDecompiledGotAt atom { m with entryOff := 0 } hints fn flavor = true := by
  rw [checkFnDecompiledGot_eq_zeroOff]; exact hdec

private theorem checkFnDecompiled_split {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints}
    {fn : IRFn} {flavor : AbiFlavor}
    (hdec : checkFnDecompiled atom m hints fn flavor = true) :
    checkFnDecompiledGotAt atom { m with entryOff := 0 } hints fn flavor = true ∧
      ({ m with entryOff := 0 } : FnMachCFG).hasGotRelocs = false :=
  checkFnDecompiledAt_split (m := { m with entryOff := 0 })
    (by rw [checkFnDecompiled_eq_zeroOff]; exact hdec)

private theorem checkFnDecompiledGotAt_allocas_eq {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints}
    {fn : IRFn} {flavor : AbiFlavor} {entryBin : FnBlockInHint}
    (hdec : checkFnDecompiledGotAt atom m hints fn flavor = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) :
    fn.allocas = hints.layout.allocaSizes := by
  unfold checkFnDecompiledGotAt at hdec
  have hlift : liftFnAt m hints flavor = some fn := beq_iff_eq.mp (Bool.and_eq_true _ _ |>.mp hdec).2
  unfold liftFnAt at hlift
  by_cases hvalid : hints.layout.checkValid = true
  · simp only [hvalid, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
    by_cases hlen : (hints.blockIns.length != m.blocks.length) = true
    · simp [hlen] at hlift
    · simp only [Bool.eq_false_iff.mpr hlen, Bool.false_eq_true, ↓reduceIte, hentryBin, bind, Option.bind] at hlift
      cases h2 : m.blocks[m.entry]? with
      | none => simp [h2] at hlift
      | some entryMb =>
        simp only [h2] at hlift
        by_cases hOff0 : (entryMb.startOff != m.entryOff) = true
        · simp [hOff0] at hlift
        · simp only [Bool.eq_false_iff.mpr hOff0, Bool.false_eq_true, ↓reduceIte] at hlift
          by_cases hEchk : checkEntryBin entryBin = true
          · simp only [hEchk, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
            cases h3 : liftFnBlocks m hints 0 m.blocks flavor with
            | none => simp [h3] at hlift
            | some _ =>
              simp only [h3, Option.some.injEq] at hlift
              subst hlift; rfl
          · simp [Bool.eq_false_iff.mpr hEchk] at hlift
  · simp [Bool.eq_false_iff.mpr hvalid] at hlift

/-- Generalized soundness theorem parameterized by a pure alloca-base invariant `inv` implied
    by `AllocaBaseOk hints.layout.allocaSizes`. -/
theorem liftFnAtom_sound_with {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (inv : (AllocaId → BitVec 64) → Prop)
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hinv : ∀ ab, AllocaBaseOk hints.layout.allocaSizes ab → inv ab)
    (hok : IRFnOkWith inv fn callees irSpec)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  let ⟨hdecGot, hnoGot⟩ := checkFnDecompiled_split hdec
  simpa using liftFnAtom_sound_core inv atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge
    (fun rb0 hvalid hcap hsp_align hva_all =>
      hinv (allocaBaseOf hints.layout rb0.sp) fun i sz hi =>
        let ⟨_, hnn, hal8⟩ := allocaBaseOf_nonNull_and_align8 hvalid halign hnonnull hcap hsp_align hi
        ⟨hnn, hal8, hva_all i sz hi⟩)
    hok hcallAddr

/-- **Stack-Alloca-Aware Soundness Theorem (`liftFnAtom_sound_alloca`)**:
    Like `liftFnAtom_sound`, but provides `AllocaBaseOk fn.allocas allocaBase` (non-null, 8-byte
    aligned, and non-wrapping within `USER_VA_LIMIT`) to the `LowIR` proof `IRFnOkAlloca`. -/
theorem liftFnAtom_sound_alloca {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOkAlloca fn callees irSpec)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  have hallocas : fn.allocas = hints.layout.allocaSizes :=
    checkFnDecompiledGotAt_allocas_eq (checkFnDecompiled_split hdec).1 hentryBin
  exact liftFnAtom_sound_with (AllocaBaseOk fn.allocas) atom m hints fn callees irSpec abiSpec entryBin
    hctx hdec hall64 hentryBin hcallees hbridge
    (fun ab hab => by rwa [hallocas]) hok halign hnonnull hcallAddr

/-- **Alignment-Agnostic Stack-Alloca Soundness Theorem (`liftFnAtom_sound_alloca_bounds`)**:
    Like `liftFnAtom_sound_alloca`, but provides `AllocaBaseBoundsOk fn.allocas allocaBase`
    (non-null and non-wrapping within `USER_VA_LIMIT`) without requiring `allAllocasAligned8`. -/
theorem liftFnAtom_sound_alloca_bounds {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOkAllocaBounds fn callees irSpec)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  obtain ⟨hdecGot, hnoGot⟩ := checkFnDecompiled_split hdec
  have hallocas : fn.allocas = hints.layout.allocaSizes :=
    checkFnDecompiledGotAt_allocas_eq hdecGot hentryBin
  simpa using liftFnAtom_sound_core (AllocaBaseBoundsOk fn.allocas) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge
    (fun rb0 hvalid hcap _ hva_all => by
      rw [hallocas]
      intro i sz hi
      let ⟨_, hnn⟩ := allocaBaseOf_nonNull hvalid hnonnull hcap hi
      exact ⟨hnn, hva_all i sz hi⟩)
    hok hcallAddr

/-- **Main Once-and-for-All Soundness Theorem (`liftFnAtom_sound`)**:
    Any function with stack frame, callee-saved spills/restores, escaped allocas, fallthrough
    blocks, and relocated `.call26` / `.call26Sret` direct calls whose `FnMachCFG` + `FnHints`
    lifts to `fn` and matches `atom` (certified per function by `by decide +kernel`) inherits a
    standard `Carbon.AbiCallOk` from its `LowIR` proof `IRFnOk fn callees irSpec` and `CalleeAbiEnv`. -/
theorem liftFnAtom_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOk fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  let ⟨hdecGot, hnoGot⟩ := checkFnDecompiled_split hdec
  simpa using liftFnAtom_sound_core (fun _ => True) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge (fun _ _ _ _ _ => trivial) hok.toWith hcallAddr

/-- Multi-entry variant of `liftFnAtom_sound` concluding `AbiCallOk` at `pl.atomAddr atom.id + m.entryOff`. -/
theorem liftFnAtom_sound_at {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiledAt atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOk fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id + BitVec.ofNat 64 m.entryOff) ctx abiSpec flavor :=
  let ⟨hdecGot, hnoGot⟩ := checkFnDecompiledAt_split hdec
  liftFnAtom_sound_core (fun _ => True) atom m hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge (fun _ _ _ _ _ => trivial) hok.toWith hcallAddr

/-- Tail-call-aware multi-entry variant of `liftFnAtom_sound` concluding `AbiCallOk` at `pl.atomAddr atom.id + m.entryOff`. -/
theorem liftFnAtom_sound_tail_at {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiledAt atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOk fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id + BitVec.ofNat 64 m.entryOff) ctx abiSpec flavor :=
  let ⟨hdecGot, hnoGot⟩ := checkFnDecompiledAt_split hdec
  liftFnAtom_sound_core (fun _ => True) atom m hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin hcallees hbridge (fun _ _ _ _ _ => trivial) hok.toWith hcallAddr

/-- Tail-call-aware variant of `liftFnAtom_sound`: accepts `CalleeAbiEnvTail` whose `.jump26` tail
    calls only require `callee.stackNeed ≤ hints.layout.frameSize + hints.layout.maxCalleeStack`
    (since `.jump26` frees `frameSize` before jumping). -/
theorem liftFnAtom_sound_tail {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOk fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  let ⟨hdecGot, hnoGot⟩ := checkFnDecompiled_split hdec
  simpa using liftFnAtom_sound_core (fun _ => True) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin hcallees hbridge (fun _ _ _ _ _ => trivial) hok.toWith hcallAddr

/-- Tail-call-aware variant of `liftFnAtom_sound_alloca`. -/
theorem liftFnAtom_sound_alloca_tail {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOkAlloca fn callees irSpec)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  obtain ⟨hdecGot, hnoGot⟩ := checkFnDecompiled_split hdec
  have hallocas : fn.allocas = hints.layout.allocaSizes :=
    checkFnDecompiledGotAt_allocas_eq hdecGot hentryBin
  simpa using liftFnAtom_sound_core (AllocaBaseOk fn.allocas) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin hcallees hbridge
    (fun rb0 hvalid hcap hsp_align hva_all => by
      rw [hallocas]
      intro i sz hi
      let ⟨_, hnn, hal8⟩ := allocaBaseOf_nonNull_and_align8 hvalid halign hnonnull hcap hsp_align hi
      exact ⟨hnn, hal8, hva_all i sz hi⟩)
    hok hcallAddr

/-- GOT-aware variant of `liftFnAtom_sound`: accepts `checkFnDecompiledGot` and a `GotSlotsOk`
    proof that `ctx` freezes every GOT slot referenced by `m`. -/
theorem liftFnAtom_sound_got {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOk fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  have hdecAt := checkFnDecompiledGot_zeroOff hdec
  simpa using liftFnAtom_sound_core (fun _ => True) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx hgot hdecAt hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge
    (fun _ _ _ _ _ => trivial) hok.toWith hcallAddr

/-- Tail-call-aware GOT variant of `liftFnAtom_sound`. -/
theorem liftFnAtom_sound_tail_got {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOk fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  have hdecAt := checkFnDecompiledGot_zeroOff hdec
  simpa using liftFnAtom_sound_core (fun _ => True) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx hgot hdecAt hall64 hentryBin hcallees hbridge (fun _ _ _ _ _ => trivial) hok.toWith hcallAddr

/-- Stack-alloca-aware GOT variant of `liftFnAtom_sound`. -/
theorem liftFnAtom_sound_alloca_got {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOkAlloca fn callees irSpec)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  have hdecAt := checkFnDecompiledGot_zeroOff hdec
  have hallocas : fn.allocas = hints.layout.allocaSizes :=
    checkFnDecompiledGotAt_allocas_eq hdecAt hentryBin
  simpa using liftFnAtom_sound_core (AllocaBaseOk fn.allocas) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx hgot hdecAt hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge
    (fun rb0 hvalid hcap hsp_align hva_all => by
      rw [hallocas]
      intro i sz hi
      let ⟨_, hnn, hal8⟩ := allocaBaseOf_nonNull_and_align8 hvalid halign hnonnull hcap hsp_align hi
      exact ⟨hnn, hal8, hva_all i sz hi⟩)
    hok hcallAddr

/-- Tail-call-aware stack-alloca GOT variant of `liftFnAtom_sound`. -/
theorem liftFnAtom_sound_alloca_tail_got {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOkAlloca fn callees irSpec)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  have hdecAt := checkFnDecompiledGot_zeroOff hdec
  have hallocas : fn.allocas = hints.layout.allocaSizes :=
    checkFnDecompiledGotAt_allocas_eq hdecAt hentryBin
  simpa using liftFnAtom_sound_core (AllocaBaseOk fn.allocas) atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx hgot hdecAt hall64 hentryBin hcallees hbridge
    (fun rb0 hvalid hcap hsp_align hva_all => by
      rw [hallocas]
      intro i sz hi
      let ⟨_, hnn, hal8⟩ := allocaBaseOf_nonNull_and_align8 hvalid halign hnonnull hcap hsp_align hi
      exact ⟨hnn, hal8, hva_all i sz hi⟩)
    hok hcallAddr

/-- `checkFnDecompiledGotAt` is independent of `hints.layout.maxCalleeStack`. -/
theorem checkFnDecompiledGotAt_withMaxCalleeStack
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn} {flavor : AbiFlavor} (mcs : Nat)
    (hchk : checkFnDecompiledGotAt atom m hints fn flavor = true) :
    checkFnDecompiledGotAt atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } } fn flavor = true := by
  let lay := hints.layout
  let lay' : FrameLayout := { lay with maxCalleeStack := mcs }
  let hints' : FnHints := { hints with layout := lay' }
  have hmatE : ∀ st off, materializeEntrySp lay' st off = materializeEntrySp lay st off := fun _ _ => rfl
  have hmat64 : ∀ st sv, materialize64 lay' st sv = materialize64 lay st sv := by
    intro st sv; cases sv <;> rfl
  have hr64 : ∀ st r, FnLiftState.readReg64 lay' st r = FnLiftState.readReg64 lay st r := by
    intro st r; cases r <;> simp [FnLiftState.readReg64, hmat64, hmatE]
  have hr64u : ∀ st r, FnLiftState.readReg64OrUndef lay' st r = FnLiftState.readReg64OrUndef lay st r := by
    intro st r; cases r <;> simp [FnLiftState.readReg64OrUndef, hmat64, hmatE]
  have hslot : ∀ rn st imm w, resolveDirectPrivateSlot lay' rn st imm w = resolveDirectPrivateSlot lay rn st imm w :=
    fun _ _ _ _ => rfl
  have hpair : ∀ rn st imm, resolveDirectPrivateSlotPair lay' rn st imm = resolveDirectPrivateSlotPair lay rn st imm :=
    fun _ _ _ => rfl
  have haddr : ∀ st a, liftFnAddrMode lay' st a = liftFnAddrMode lay st a := by
    intro st a; cases a <;> simp [liftFnAddrMode, hr64, hmatE]
  have hsimdAddr : ∀ st rn postIdx rm step,
      liftFnSimdMemAddr lay' st rn postIdx rm step = liftFnSimdMemAddr lay st rn postIdx rm step := by
    intro st rn postIdx rm step
    simp only [liftFnSimdMemAddr, hr64]
  have hargs : ∀ i n st, liftCallArgsAux lay' i n st = liftCallArgsAux lay i n st := by
    intro i n; induction n generalizing i with
    | zero => intro _; rfl
    | succ n ih => intro st; simp [liftCallArgsAux, hr64u, ih]
  have hprobeStep : ∀ st probeOff,
      liftStackProbeStep lay' st probeOff = liftStackProbeStep lay st probeOff := by
    intro st probeOff
    simp only [liftStackProbeStep, hslot, hmatE, FrameLayout.isInPad, lay']
    rfl
  have hprobeLoop : ∀ stepBytes k st,
      liftStackProbeLoopAux lay' stepBytes k st = liftStackProbeLoopAux lay stepBytes k st := by
    intro stepBytes k
    induction k with
    | zero => intro _; rfl
    | succ k ih => intro st; simp only [liftStackProbeLoopAux, hprobeStep, ih]
  have hinst : ∀ st mi, liftFnInst lay' st mi flavor = liftFnInst lay st mi flavor := by
    intro st mi
    unfold liftFnInst
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | call26 _ _ _ _ _ _ => simp only [hargs, lay']
    | call26Sret _ _ _ _ _ _ => simp only [hr64, hargs, lay']
    | selfCall _ _ _ isSret _ => cases isSret <;> simp only [hr64, hargs, lay']
    | stackProbeLoop _ _ _ => simp only [hprobeLoop, lay']
    | jump26 _ _ _ _ | jump26Sret _ _ _ _ | selfTailCall _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ => rfl
    | adrpAdd _ _ _ _ | adrpPage _ _ _ _ | addLo12 _ _ _ _ _
    | gotPair _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _ => rfl
    | ldstLo12 _ _ _ _ =>
      dsimp only
      simp only [hr64]
    | blr _ _ _ => cases inst <;> simp only [hr64, hargs, lay']
    | none =>
      simp only [liftFnAddSubImmGen, liftFnAddSubShiftGen, liftFnAddSubExtGen,
        liftFnLogicalShiftGen, liftFnLdrGen, liftFnStrGen,
        liftFnLdpGen, liftFnLdpGen32, liftFnLdpGenSW, liftFnStpGen, liftFnStpGen32,
        liftFnLdrSimdGen, liftFnStrSimdGen, liftFnLdpSimdGen, liftFnStpSimdGen,
        liftFnSimdLdSt1Multi, liftFnSimdLdStMulti, liftFnSimdLd1r, liftFnSimdLd4r,
        liftFnSimdLdSt1Single, liftFnLoadAtomic, liftFnStoreAtomic, liftFnAtomicRmw,
        liftFnCas, liftFnStxr, liftFnExtend64, FnLiftState.readRegW,
        hmatE, hr64, hr64u, hslot, hpair, haddr, hsimdAddr, lay']
  have hinsts : ∀ st ms, liftFnInsts lay' st ms flavor = liftFnInsts lay st ms flavor := by
    intro st ms; induction ms generalizing st with
    | nil => rfl
    | cons mi rest ih => simp only [liftFnInsts, hinst, ih]
  have hlocs : ∀ st ls, liftReadLocList lay' st ls = liftReadLocList lay st ls := by
    intro st ls; induction ls generalizing st with
    | nil => rfl
    | cons p rest ih =>
      rcases p with ⟨loc, ty⟩
      simp only [liftReadLocList, hmat64, ih]
  have hrets : ∀ st rs, liftFnReadRetRegs lay' st rs = liftFnReadRetRegs lay st rs := by
    intro st rs; induction rs generalizing st with
    | nil => rfl
    | cons p rest ih =>
      rcases p with ⟨r, ty⟩
      cases ty <;> simp only [liftFnReadRetRegs, hr64, ih]
  have hjmp : ∀ st bid, liftFnJumpArgs hints' st bid = liftFnJumpArgs hints st bid := by
    intro st bid; simp only [liftFnJumpArgs, hints', hlocs, lay]
  have hsw : ∀ anchorOff shift st cs,
      liftFnSwitchArmsAux m.findBlockByOff hints' anchorOff shift st cs =
        liftFnSwitchArmsAux m.findBlockByOff hints anchorOff shift st cs := by
    intro anchorOff shift st cs
    induction cs generalizing st with
    | nil => rfl
    | cons p rest ih =>
      rcases p with ⟨k, tgtOff⟩
      simp only [liftFnSwitchArmsAux, hjmp, ih]
  have hterm : ∀ st off t?, liftFnTerm m hints' st off t? flavor = liftFnTerm m hints st off t? flavor := by
    intro st off t?
    unfold liftFnTerm
    simp only [hjmp, hsw, hrets, FnLiftState.readRegW, hr64, hargs, hints', lay', lay]
  have hblk : ∀ bid mb, liftFnBlock m hints' bid mb flavor = liftFnBlock m hints bid mb flavor := by
    intro bid mb
    have hinit : ∀ bin, initFnBlockState lay' bin = initFnBlockState lay bin := fun _ => rfl
    simp only [liftFnBlock, hints', hinit, hinsts, hterm, lay]
  have hblks : ∀ bid mbs, liftFnBlocks m hints' bid mbs flavor = liftFnBlocks m hints bid mbs flavor := by
    intro bid mbs; induction mbs generalizing bid with
    | nil => rfl
    | cons mb rest ih => simp only [liftFnBlocks, hblk, ih]
  have hlift : liftFnAt m hints' flavor = liftFnAt m hints flavor := by
    have hcv : lay'.checkValid = lay.checkValid := rfl
    have hasz : lay'.allocaSizes = lay.allocaSizes := rfl
    simp only [liftFnAt, hints', hcv, hasz, hblks, lay]
  change checkFnDecompiledGotAt atom m hints' fn flavor = true
  unfold checkFnDecompiledGotAt at hchk ⊢
  rw [hlift]; exact hchk

/-- `checkFnDecompiledAt` is independent of `hints.layout.maxCalleeStack`. -/
theorem checkFnDecompiledAt_withMaxCalleeStack
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn} {flavor : AbiFlavor} (mcs : Nat)
    (hchk : checkFnDecompiledAt atom m hints fn flavor = true) :
    checkFnDecompiledAt atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } } fn flavor = true := by
  obtain ⟨hgot, hno⟩ := checkFnDecompiledAt_split hchk
  have hgot' := checkFnDecompiledGotAt_withMaxCalleeStack mcs hgot
  unfold checkFnDecompiledGotAt at hgot'
  obtain ⟨hmachGot, hlift'⟩ := Bool.and_eq_true _ _ |>.mp hgot'
  unfold checkFnDecompiledAt
  exact Bool.and_eq_true _ _ |>.mpr ⟨checkFnMachAtom_of_got_noGot hmachGot hno, hlift'⟩

/-- `checkFnDecompiledGot` is independent of `hints.layout.maxCalleeStack`. -/
theorem checkFnDecompiledGot_withMaxCalleeStack
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn} {flavor : AbiFlavor} (mcs : Nat)
    (hchk : checkFnDecompiledGot atom m hints fn flavor = true) :
    checkFnDecompiledGot atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } } fn flavor = true := by
  rw [← checkFnDecompiledGot_eq_zeroOff] at hchk ⊢
  exact checkFnDecompiledGotAt_withMaxCalleeStack mcs hchk

/-- `checkFnDecompiled` is independent of `hints.layout.maxCalleeStack`, enabling a single
    `decide +kernel` certificate to instantiate `liftFnAtom_sound` with symbolic callee stack
    requirements (e.g., `192 + Nat.max m.mallocStackNeed m.freeStackNeed`). -/
theorem checkFnDecompiled_withMaxCalleeStack
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn} {flavor : AbiFlavor} (mcs : Nat)
    (hchk : checkFnDecompiled atom m hints fn flavor = true) :
    checkFnDecompiled atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } } fn flavor = true := by
  rw [← checkFnDecompiled_eq_zeroOff] at hchk ⊢
  exact checkFnDecompiledAt_withMaxCalleeStack mcs hchk

/-- `allBlockIn64` is preserved when changing `hints.layout.maxCalleeStack`. -/
theorem allBlockIn64_withMaxCalleeStack {hints : FnHints} (mcs : Nat)
    (h : hints.allBlockIn64 = true) :
    ({ hints with layout := { hints.layout with maxCalleeStack := mcs } } : FnHints).allBlockIn64 = true :=
  h

/-! ## Exact Per-Alloca Mod-16 Alignment Soundness (Additive) -/

/-- Frame-bottom byte offsets of all escaped `alloca` regions in order `0 .. n-1`. -/
@[expose] def allocaOffsOfRegions : List FrameRegion → List Nat
  | [] => []
  | .alloca _ off _ :: rest => off :: allocaOffsOfRegions rest
  | _ :: rest => allocaOffsOfRegions rest

/-- Convenience accessor for the list of frame-bottom alloca offsets in a `FrameLayout`. -/
@[expose] def FrameLayout.allocaOffs (lay : FrameLayout) : List Nat :=
  allocaOffsOfRegions lay.regions

private theorem checkFramePartitionAux_curOff_le {frameSize : Nat} :
    ∀ {curOff nextA nextS : Nat} {regs : List FrameRegion},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      curOff ≤ frameSize
  | curOff, _, _, [], h => by
      unfold checkFramePartitionAux at h; exact Nat.le_of_eq (beq_iff_eq.mp h)
  | curOff, nextA, nextS, .alloca _ _ sz :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      have := checkFramePartitionAux_curOff_le h.2; omega
  | curOff, nextA, nextS, .slot _ _ w :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true] at h
      have := checkFramePartitionAux_curOff_le h.2; omega
  | curOff, nextA, nextS, .pad _ sz :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true] at h
      have := checkFramePartitionAux_curOff_le h.2; omega

private theorem allocaOffsOfRegions_getElem?_region {frameSize : Nat} :
    ∀ {curOff nextA nextS : Nat} {regs : List FrameRegion} {i off : Nat},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      (allocaOffsOfRegions regs)[i]? = some off →
      ∃ pre post sz, regs = pre ++ .alloca (nextA + i) off sz :: post ∧
        0 < sz ∧ off + sz ≤ frameSize
  | _, _, _, [], _, _, _, hi => by simp [allocaOffsOfRegions] at hi
  | curOff, nextA, nextS, .alloca id off0 sz0 :: rest, i, off, hpart, hi => by
      unfold checkFramePartitionAux at hpart
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hpart
      obtain ⟨⟨⟨hid, hoff0⟩, hpos⟩, hrest⟩ := hpart
      cases i with
      | zero =>
          simp only [allocaOffsOfRegions, List.getElem?_cons_zero, Option.some.injEq] at hi
          subst hi; subst hid; subst hoff0
          have hle := checkFramePartitionAux_curOff_le hrest
          exact ⟨[], rest, sz0, by simp, hpos, hle⟩
      | succ i' =>
          simp only [allocaOffsOfRegions, List.getElem?_cons_succ] at hi
          obtain ⟨pre, post, sz, hregs, hpos', hle'⟩ := allocaOffsOfRegions_getElem?_region hrest hi
          refine ⟨.alloca id off0 sz0 :: pre, post, sz, ?_, hpos', hle'⟩
          rw [hregs]
          simp only [List.cons_append, Nat.add_assoc, Nat.add_comm 1 i']
  | curOff, nextA, nextS, .slot id off0 w :: rest, i, off, hpart, hi => by
      unfold checkFramePartitionAux at hpart
      simp only [Bool.and_eq_true] at hpart
      simp only [allocaOffsOfRegions] at hi
      obtain ⟨pre, post, sz, hregs, hpos, hle⟩ := allocaOffsOfRegions_getElem?_region hpart.2 hi
      exact ⟨.slot id off0 w :: pre, post, sz, by rw [hregs]; rfl, hpos, hle⟩
  | curOff, nextA, nextS, .pad off0 sz0 :: rest, i, off, hpart, hi => by
      unfold checkFramePartitionAux at hpart
      simp only [Bool.and_eq_true] at hpart
      simp only [allocaOffsOfRegions] at hi
      obtain ⟨pre, post, sz, hregs, hpos, hle⟩ := allocaOffsOfRegions_getElem?_region hpart.2 hi
      exact ⟨.pad off0 sz0 :: pre, post, sz, by rw [hregs]; rfl, hpos, hle⟩

/-- Exact mod-16 alignment of every escaped alloca base address in a valid `FrameLayout`:
    since `sp0.toNat % 16 = 0` and `lay.frameSize % 16 = 0`, every `.alloca i off sz` satisfies
    `(allocaBaseOf lay sp0 i).toNat % 16 = off % 16` without any global `allAllocasAligned8` flag. -/
theorem allocaBaseOf_mod16 {lay : FrameLayout} {sp0 : BitVec 64}
    (hvalid : lay.checkValid = true)
    (hcap : lay.frameSize ≤ sp0.toNat)
    (hsp_align : sp0.toNat % 16 = 0) :
    AllocaBaseMod16Ok lay.allocaOffs (allocaBaseOf lay sp0) := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hvalid
  obtain ⟨⟨hfs_align, _⟩, hpart⟩ := hvalid
  intro i off hi
  obtain ⟨pre, post, sz, hregs, _, hle⟩ := allocaOffsOfRegions_getElem?_region hpart hi
  simp only [Nat.zero_add] at hregs
  have hbase := allocaBaseOf_eq_of_region (sp0 := sp0) hregs hpart
  have hsp_lt : sp0.toNat < 2 ^ 64 := sp0.isLt
  have hfs_lt : lay.frameSize < 2 ^ 64 := by omega
  have hoff_lt : off < 2 ^ 64 := by omega
  have hsub_toNat : (sp0 - BitVec.ofNat 64 lay.frameSize).toNat = sp0.toNat - lay.frameSize := by
    rw [BitVec.toNat_sub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hfs_lt]
    have heq : 2 ^ 64 - lay.frameSize + sp0.toNat = (sp0.toNat - lay.frameSize) + 1 * 2 ^ 64 := by omega
    rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]
  have hbase_toNat : (allocaBaseOf lay sp0 i).toNat = sp0.toNat - lay.frameSize + off := by
    rw [hbase, BitVec.toNat_add, hsub_toNat, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff_lt,
        Nat.mod_eq_of_lt (by omega)]
  rw [hbase_toNat]
  omega

/-- **Exact Mod-16 Per-Alloca Stack-Alloca Soundness (`liftFnAtom_sound_alloca_bounds_mod16`)**:
    Supplies `AllocaBaseBoundsMod16Ok fn.allocas hints.layout.allocaOffs ab` (non-null,
    `USER_VA_LIMIT` bounds, and exact per-alloca `(ab i).toNat % 16 = off % 16`) without requiring
    a global `allAllocasAligned8` boolean. -/
theorem liftFnAtom_sound_alloca_bounds_mod16 {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOkAllocaBoundsMod16 hints.layout.allocaOffs fn callees irSpec)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  obtain ⟨hdecGot, hnoGot⟩ := checkFnDecompiled_split hdec
  have hallocas : fn.allocas = hints.layout.allocaSizes :=
    checkFnDecompiledGotAt_allocas_eq hdecGot hentryBin
  simpa using liftFnAtom_sound_core (AllocaBaseBoundsMod16Ok fn.allocas hints.layout.allocaOffs)
    atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge
    (fun rb0 hvalid hcap hsp_align hva_all => by
      refine ⟨?_, allocaBaseOf_mod16 hvalid (Nat.le_trans (Nat.le_add_right _ _) hcap) hsp_align⟩
      rw [hallocas]
      intro i sz hi
      let ⟨_, hnn⟩ := allocaBaseOf_nonNull hvalid hnonnull hcap hi
      exact ⟨hnn, hva_all i sz hi⟩)
    hok hcallAddr

/-- **Unconditional Mod-16 Per-Alloca Soundness (`liftFnAtom_sound_alloca_mod16`)**:
    Supplies `AllocaBaseMod16Ok hints.layout.allocaOffs ab` without even requiring
    `allAllocasNonNull = true` (works on leaf functions with `maxCalleeStack = 0` and `.alloca 0 0 sz`). -/
theorem liftFnAtom_sound_alloca_mod16 {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : FnBlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hbridge : FnAbiBridge hints entryBin irSpec abiSpec flavor)
    (hok : IRFnOkWith (AllocaBaseMod16Ok hints.layout.allocaOffs) fn callees irSpec)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor := by
  obtain ⟨hdecGot, hnoGot⟩ := checkFnDecompiled_split hdec
  simpa using liftFnAtom_sound_core (AllocaBaseMod16Ok hints.layout.allocaOffs)
    atom { m with entryOff := 0 } hints fn callees irSpec abiSpec entryBin
    hctx (gotSlotsOk_of_noGot hnoGot) hdecGot hall64 hentryBin (hcallees.toTail (Nat.le_add_left _ _)) hbridge
    (fun rb0 hvalid hcap hsp_align _ =>
      allocaBaseOf_mod16 hvalid (Nat.le_trans (Nat.le_add_right _ _) hcap) hsp_align)
    hok hcallAddr

end VDec.Lift
