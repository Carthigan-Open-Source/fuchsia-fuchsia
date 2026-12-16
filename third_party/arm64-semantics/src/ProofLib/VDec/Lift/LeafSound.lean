/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.LeafInstSound
import ProofLib.Sep.Tactics

/-!
# Once-and-for-All Soundness of the Frameless-Leaf Lifter (`VDec.Lift.LeafSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Main Theorem (`liftLeafAtom_sound`)**:
  For ANY `CodeAtom`, `MachCFG`, `LeafHints`, and `IRFn` satisfying
  `checkLeafDecompiled atom mach hints fn = true` (certified per function by `by decide +kernel`),
  any `LowIR` proof `IRFnOk fn emptyCalleeEnv irSpec` directly yields a standard
  `Carbon.AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec` over abstract `pl : LinkPlacement`
  with **zero per-function assembly stepping or simulation proofs**.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Straight-Line Sequence Soundness -/

theorem liftLeafInsts_delta {st st' : LeafLiftState} {insts : List Instr}
    (hlift : liftLeafInsts st insts = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  induction insts generalizing st with
  | nil => simp only [liftLeafInsts, Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
  | cons i rest ih =>
    unfold liftLeafInsts at hlift
    cases h1 : liftLeafInst st i with
    | none => simp [h1] at hlift
    | some st1 =>
      simp only [h1, bind, Option.bind] at hlift
      obtain ⟨d1, hd1⟩ := liftLeafInst_delta h1
      obtain ⟨d2, hd2⟩ := ih hlift
      exact ⟨d2 ++ d1, by rw [hd2, hd1, List.append_assoc]⟩

theorem liftLeafInsts_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {insts : List Instr} {off : Nat} {st st' : LeafLiftState}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs} {P : SepProp}
    {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInsts atom off insts = true)
    (hlift : liftLeafInsts st insts = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', StateRel st' env' rb' → AbiLoopPreserved rb rb' →
      wpOps emptyCalleeEnv emptyAllocaBase opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4 * insts.length))
        (ctx ∗ regsOwn rb' ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ P) post := by
  induction insts generalizing off st delta env rb P with
  | nil =>
    simp only [liftLeafInsts, Option.some.injEq] at hlift; subst hlift
    have hd : delta = [] := List.append_cancel_right (hrev.symm.trans rfl)
    subst hd
    simpa using hcont env P rb hrel (AbiLoopPreserved.refl rb) hwp
  | cons i rest ih =>
    unfold checkMachInsts at hchk
    obtain ⟨hchk1, hchkRest⟩ := Bool.and_eq_true _ _ |>.mp hchk
    unfold liftLeafInsts at hlift
    cases h1 : liftLeafInst st i with
    | none => simp [h1] at hlift
    | some st1 =>
      simp only [h1, bind, Option.bind] at hlift
      obtain ⟨d1, hd1⟩ := liftLeafInst_delta h1
      obtain ⟨d2, hd2⟩ := liftLeafInsts_delta hlift
      have hdeq : delta = d2 ++ d1 :=
        List.append_cancel_right (hrev.symm.trans (by rw [hd2, hd1, List.append_assoc]))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      refine liftLeafInst_sound hctx hatom_align hchk1 h1 hd1 hrel hwp ?_
      intro env1 P1 rb1 hrel1 hloop1 hwp1
      refine ih hchkRest hlift hd2 hrel1 hwp1 ?_
      intro env2 P2 rb2 hrel2 hloop2 hwp2
      have hoff : off + 4 + 4 * rest.length = off + 4 * (rest.length + 1) := by omega
      rw [hoff]
      exact hcont env2 P2 rb2 hrel2 (hloop1.trans hloop2) hwp2

/-! ## 2. Block-Argument Gathering & Terminator Soundness -/

/-- Agreement between a register list `regs : List (Reg × Ty)` in `rb` and concrete `vals : List Val`. -/
@[expose] def valsMatchRegList (rb : MachineRegs) : List (Reg × Ty) → List Val → Prop
  | [], [] => True
  | (r, .i64) :: rest, .i64 v :: vrest => rb.readReg64 r = v ∧ valsMatchRegList rb rest vrest
  | (r, .i32) :: rest, .i32 v :: vrest => rb.readReg32 r = v ∧ valsMatchRegList rb rest vrest
  | _, _ => False

/-- Agreement between a block's entry hint `bin : BlockInHint`, `rb`, and `args : List Val`. -/
@[expose] def argsMatchBlockIn (rb : MachineRegs) (bin : BlockInHint) (args : List Val) : Prop :=
  if bin.hasFlags then
    ∃ regArgs, args = regArgs ++ [.flags rb.pstate] ∧ valsMatchRegList rb bin.regs regArgs
  else
    valsMatchRegList rb bin.regs args

private theorem envGetList_cons (env : List Val) (d : Nat) (ds : List Nat) :
    envGetList env (d :: ds) = envGet env d :: envGetList env ds := rfl

private theorem envGetList_append (env : List Val) (xs ys : List Nat) :
    envGetList env (xs ++ ys) = envGetList env xs ++ envGetList env ys := by
  induction xs with
  | nil => rfl
  | cons x rest ih => simp [ih]

private noncomputable def liftReadRegList_run {st st' : LeafLiftState} {rb : MachineRegs}
    {regs : List (Reg × Ty)} {ids : List Nat}
    (h : liftReadRegList st regs = some (ids, st')) :
    PureRun st st' rb (fun env' =>
      (∀ id ∈ ids, id < st'.nextId) ∧
      valsMatchRegList rb regs (envGetList env' (ids.map (toDeBruijn st'.nextId)))) := by
  induction regs generalizing st ids with
  | nil =>
    simp only [liftReadRegList, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact (PureRun.refl st rb).map fun _ _ => ⟨(fun _ hm => nomatch hm), trivial⟩
  | cons pair rest ih =>
    rcases pair with ⟨r, ty⟩
    unfold liftReadRegList at h
    cases ty with
    | v128 | flags => simp at h
    | i64 =>
      cases hr : st.readReg64 r with
      | none => simp [hr] at h
      | some p1 =>
        rcases p1 with ⟨id1, st1⟩; simp only [hr, bind, Option.bind] at h
        cases hrest : liftReadRegList st1 rest with
        | none => simp [hrest] at h
        | some p2 =>
          rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
          have pr1 := readReg64_run (rb := rb) hr
          have pr2 := ih hrest
          refine (PureRun.bind pr1 pr2).map fun env2 ⟨⟨env1, ⟨hid1, hval1⟩, hpres12⟩, ⟨hmem2, hvm2⟩⟩ => ?_
          have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
          have hv2 : envGet env2 (toDeBruijn st2.nextId id1) = .i64 (rb.readReg64 r) := by
            rw [hpres12 id1 hid1, hval1]
          refine ⟨fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩
          rw [List.map_cons, envGetList_cons, hv2]
          exact ⟨rfl, hvm2⟩
    | i32 =>
      cases hr : st.readReg32 r with
      | none => simp [hr] at h
      | some p1 =>
        rcases p1 with ⟨id1, st1⟩; simp only [hr, bind, Option.bind] at h
        cases hrest : liftReadRegList st1 rest with
        | none => simp [hrest] at h
        | some p2 =>
          rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
          have pr1 := readReg32_run (rb := rb) hr
          have pr2 := ih hrest
          refine (PureRun.bind pr1 pr2).map fun env2 ⟨⟨env1, ⟨hid1, hval1⟩, hpres12⟩, ⟨hmem2, hvm2⟩⟩ => ?_
          have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
          have hv2 : envGet env2 (toDeBruijn st2.nextId id1) = .i32 (rb.readReg32 r) := by
            rw [hpres12 id1 hid1, hval1]
          refine ⟨fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩
          rw [List.map_cons, envGetList_cons, hv2]
          exact ⟨rfl, hvm2⟩

private noncomputable def liftJumpArgs_run {hints : LeafHints} {st st' : LeafLiftState} {rb : MachineRegs}
    {bid : Nat} {dArgs : List Nat}
    (h : liftJumpArgs hints st bid = some (dArgs, st')) :
    PureRun st st' rb (fun env' =>
      ∃ bin, hints.blockIns[bid]? = some bin ∧
        (∀ d ∈ dArgs, d < st'.nextId) ∧
        argsMatchBlockIn rb bin (envGetList env' dArgs)) := by
  unfold liftJumpArgs at h
  cases hbin : hints.blockIns[bid]? with
  | none => simp [hbin] at h
  | some bin =>
    simp only [hbin, bind, Option.bind] at h
    cases hr : liftReadRegList st bin.regs with
    | none => simp [hr] at h
    | some p =>
      rcases p with ⟨regIds, st1⟩; simp only [hr] at h
      have pr := liftReadRegList_run (rb := rb) hr
      by_cases hfl : bin.hasFlags = true
      · simp only [hfl, ↓reduceIte] at h
        cases hstf : st1.flags with
        | none => simp [hstf] at h
        | some fid =>
          simp only [hstf, Option.some.injEq] at h
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
          refine ⟨pr.delta, pr.revOps_eq, pr.nextId_le, fun env P rest k hrel hwp => ?_⟩
          obtain ⟨env1, hrel1, hpres1, ⟨hmem, hvm⟩, hk⟩ := pr.run env P rest k hrel hwp
          obtain ⟨hfid, hfeq⟩ := hrel1.flags_ok fid hstf
          refine ⟨env1, hrel1, hpres1, ⟨bin, rfl, ?_, ?_⟩, hk⟩
          · intro d hd
            simp only [List.mem_map] at hd
            rcases hd with ⟨id, hm, rfl⟩
            rcases List.mem_append.mp hm with hm1 | hm2
            · have := hmem id hm1; unfold toDeBruijn; omega
            · simp only [List.mem_singleton] at hm2; subst hm2; unfold toDeBruijn; omega
          · unfold argsMatchBlockIn; simp only [hfl, ↓reduceIte]
            refine ⟨envGetList env1 (regIds.map (toDeBruijn st1.nextId)), ?_, hvm⟩
            rw [List.map_append, envGetList_append, List.map_singleton, envGetList_cons, hfeq]
      · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
        simp only [hflf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h
        obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        refine pr.map fun env1 ⟨hmem, hvm⟩ => ⟨bin, rfl, ?_, ?_⟩
        · intro d hd
          simp only [List.mem_map] at hd
          rcases hd with ⟨id, hm, rfl⟩
          have := hmem id hm; unfold toDeBruijn; omega
        · unfold argsMatchBlockIn; simp only [hflf, Bool.false_eq_true, ↓reduceIte]; exact hvm

private theorem envGetList_shift {env1 env2 : List Val} {n1 n2 : Nat} {ds : List Nat}
    (hle : n1 ≤ n2)
    (hpres : ∀ id, id < n1 → envGet env2 (toDeBruijn n2 id) = envGet env1 (toDeBruijn n1 id))
    (hbnd : ∀ d ∈ ds, d < n1) :
    envGetList env2 (ds.map (fun d => d + (n2 - n1))) = envGetList env1 ds := by
  induction ds with
  | nil => rfl
  | cons d rest ih =>
    have hd : d < n1 := hbnd d (List.mem_cons_self ..)
    have hrest := ih (fun x hx => hbnd x (List.mem_cons_of_mem _ hx))
    rw [List.map_cons, envGetList_cons, envGetList_cons, hrest]
    congr 1
    let id := n1 - 1 - d
    have hid : id < n1 := by omega
    have heq1 : toDeBruijn n1 id = d := by unfold toDeBruijn; omega
    have heq2 : toDeBruijn n2 id = d + (n2 - n1) := by unfold toDeBruijn; omega
    rw [← heq2, ← heq1]
    exact hpres id hid

/-- Terminator soundness for `liftLeafTerm`. -/
private theorem liftLeafTerm_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {m : MachCFG} {hints : LeafHints} {st stEnd : LeafLiftState}
    {termOff : Nat} {term : Instr} {irTerm : Term}
    {delta : List Op} {env : List Val} {rb0 rb : MachineRegs} {P : SepProp}
    {post : BitVec 64 → SepProp}
    {onJump : BlockId → List Val → SepProp → Prop}
    {onRet : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkMachInst atom termOff term = true)
    (hlift : liftLeafTerm m hints st termOff term = some (irTerm, stEnd))
    (hrev : stEnd.revOps = delta ++ st.revOps)
    (hrel : StateRel st env rb)
    (hloop0 : AbiLoopPreserved rb0 rb)
    (hwp : wpOps emptyCalleeEnv emptyAllocaBase delta.reverse env P
      (fun env' P' => wpTerm emptyCalleeEnv onJump onRet irTerm env' P'))
    (hJumpOk : ∀ bid b bin args P',
      m.blocks[bid]? = some b →
      hints.blockIns[bid]? = some bin →
      argsMatchBlockIn rb bin args →
      onJump bid args P' →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 b.startOff)
        (ctx ∗ regsOwn rb ∗ P') post)
    (hRetOk : ∀ retVals P',
      valsMatchRegList rb hints.retRegs retVals →
      onRet retVals P' →
      Reaches onExit rb0.x30 (ctx ∗ regsOwn rb ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 termOff)
      (ctx ∗ regsOwn rb ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkMachInst_spec hchk
  cases term with
  | ret rn =>
    cases rn with
    | sp | xzr => simp [liftLeafTerm] at hlift
    | gpr idx =>
      unfold liftLeafTerm at hlift
      by_cases h30 : idx = 30#5
      · subst h30
        dsimp only at hlift
        cases hr : liftReadRegList st hints.retRegs with
        | none => simp [hr] at hlift
        | some p =>
          rcases p with ⟨retIds, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at hlift
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hlift
          have pr := liftReadRegList_run (rb := rb) hr
          have hwp' : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ []) env P
              (fun env' P' => wpTerm emptyCalleeEnv onJump onRet (.ret (retIds.map (toDeBruijn st1.nextId))) env' P') := by
            simpa using hwp
          obtain ⟨env1, _, _, ⟨_, hvm⟩, hterm⟩ := pureRun_exec pr hrev hrel hwp'
          refine wpOps_nil_reaches2 hterm fun P hterm => ?_
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
            (nextPc := rb0.x30) (rb' := rb) ?_ (hRetOk _ P hvm hterm)
          dsimp only [evalPureInstr?]; change some (rb.x30, rb) = some (rb0.x30, rb); rw [hloop0.x30_eq]
      · cases idx using fin32_elim <;> first | exact absurd rfl h30 | simp at hlift
  | b imm =>
    unfold liftLeafTerm at hlift
    cases htgt : resolveBranchTarget m termOff imm with
    | none => simp [htgt] at hlift
    | some tgt =>
      simp only [htgt, bind, Option.bind] at hlift
      cases hja : liftJumpArgs hints st tgt with
      | none => simp [hja] at hlift
      | some p =>
        rcases p with ⟨dArgs, st1⟩; simp only [hja, Option.some.injEq] at hlift
        obtain ⟨rfl, rfl⟩ := Prod.mk.inj hlift
        have pr := liftJumpArgs_run (rb := rb) hja
        have hwp' : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ []) env P
            (fun env' P' => wpTerm emptyCalleeEnv onJump onRet (.jump tgt dArgs) env' P') := by
          simpa using hwp
        obtain ⟨env1, _, _, ⟨bin, hbin, _, hargs⟩, hterm⟩ := pureRun_exec pr hrev hrel hwp'
        refine wpOps_nil_reaches2 hterm fun P hterm => ?_
        obtain ⟨bTgt, hbTgt, hoffTgt⟩ := MachCFG.findBlockByOff_spec htgt
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
          (nextPc := pl.atomAddr atom.id + BitVec.ofNat 64 bTgt.startOff) (rb' := rb)
          ?_ (hJumpOk tgt bTgt bin _ P hbTgt hbin hargs hterm)
        dsimp only [evalPureInstr?]; rw [atomOff_addImm, hoffTgt]
  | bCond cond imm =>
    unfold liftLeafTerm at hlift
    cases hfl : st.flags with
    | none => simp [hfl] at hlift
    | some fId =>
      simp only [hfl, bind, Option.bind] at hlift
      cases ht : resolveBranchTarget m termOff imm with
      | none => simp [ht] at hlift
      | some tBid =>
        simp only [ht] at hlift
        cases hf : m.findBlockByOff (termOff + 4) with
        | none => simp [hf] at hlift
        | some fBid =>
          simp only [hf] at hlift
          cases hta : liftJumpArgs hints st tBid with
          | none => simp [hta] at hlift
          | some pt =>
            rcases pt with ⟨tArgs, st1⟩; simp only [hta] at hlift
            cases hfa : liftJumpArgs hints st1 fBid with
            | none => simp [hfa] at hlift
            | some pf =>
              rcases pf with ⟨fArgs, st2⟩; simp only [hfa, Option.some.injEq] at hlift
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj hlift
              have pr1 := liftJumpArgs_run (rb := rb) hta
              have pr2 := liftJumpArgs_run (rb := rb) hfa
              have pr12 := PureRun.bind pr1 pr2
              have hwp' : wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ []) env P
                  (fun env' P' => wpTerm emptyCalleeEnv onJump onRet
                    (.condBr (.flags cond (toDeBruijn st2.nextId fId)) tBid
                      (tArgs.map (fun d => d + (st2.nextId - st1.nextId))) fBid fArgs) env' P') := by
                simpa using hwp
              obtain ⟨env2, _, hpres02, ⟨⟨env1, ⟨tBin, htBin, htBnd, htArgs⟩, hpres12⟩, ⟨fBin, hfBin, _, hfArgs⟩⟩, hterm⟩ :=
                pureRun_exec pr12 hrev hrel hwp'
              refine wpOps_nil_reaches2 hterm fun P hterm => ?_
              obtain ⟨hfId_lt, hfl_val⟩ := hrel.flags_ok fId hfl
              have hfl2 : envGet env2 (toDeBruijn st2.nextId fId) = .flags rb.pstate := by
                rw [hpres02 fId hfId_lt, hfl_val]
              have htShift : envGetList env2 (tArgs.map (fun d => d + (st2.nextId - st1.nextId))) =
                  envGetList env1 tArgs := envGetList_shift pr2.nextId_le hpres12 htBnd
              obtain ⟨bT, hbT, hoffT⟩ := MachCFG.findBlockByOff_spec ht
              obtain ⟨bF, hbF, hoffF⟩ := MachCFG.findBlockByOff_spec hf
              apply Reaches.branch_bool (ConditionHolds cond rb.pstate)
              · intro htrue
                have hcond : evalCond env2 (.flags cond (toDeBruijn st2.nextId fId)) = true := by
                  simp [evalCond, hfl2, htrue]
                have hj := hterm.1 hcond
                rw [htShift] at hj
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
                  (nextPc := pl.atomAddr atom.id + BitVec.ofNat 64 bT.startOff) (rb' := rb)
                  ?_ (hJumpOk tBid bT tBin _ P hbT htBin htArgs hj)
                dsimp only [evalPureInstr?]; simp only [htrue, ↓reduceIte]; rw [atomOff_addImm, hoffT]
              · intro hfalse
                have hcond : evalCond env2 (.flags cond (toDeBruijn st2.nextId fId)) = false := by
                  simp [evalCond, hfl2, hfalse]
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
                  (nextPc := pl.atomAddr atom.id + BitVec.ofNat 64 bF.startOff) (rb' := rb)
                  ?_ (hJumpOk fBid bF fBin _ P hbF hfBin hfArgs (hterm.2 hcond))
                dsimp only [evalPureInstr?]; simp only [hfalse, Bool.false_eq_true, ↓reduceIte]; rw [atomOff_add4, hoffF]
  | cbz w isNonZero rt imm =>
    unfold liftLeafTerm at hlift
    cases hv : st.readRegW w rt with
    | none => simp [hv] at hlift
    | some p0 =>
      rcases p0 with ⟨vId, st0⟩; simp only [hv, bind, Option.bind] at hlift
      cases ht : resolveBranchTarget m termOff imm with
      | none => simp [ht] at hlift
      | some tBid =>
        simp only [ht] at hlift
        cases hf : m.findBlockByOff (termOff + 4) with
        | none => simp [hf] at hlift
        | some fBid =>
          simp only [hf] at hlift
          cases hta : liftJumpArgs hints st0 tBid with
          | none => simp [hta] at hlift
          | some pt =>
            rcases pt with ⟨tArgs, st1⟩; simp only [hta] at hlift
            cases hfa : liftJumpArgs hints st1 fBid with
            | none => simp [hfa] at hlift
            | some pf =>
              rcases pf with ⟨fArgs, st2⟩; simp only [hfa, Option.some.injEq] at hlift
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj hlift
              have pr0 := readRegW_run (rb := rb) hv
              have pr1 := liftJumpArgs_run (rb := rb) hta
              have pr2 := liftJumpArgs_run (rb := rb) hfa
              have pr := PureRun.bind (PureRun.bind pr0 pr1) pr2
              obtain ⟨bT, hbT, hoffT⟩ := MachCFG.findBlockByOff_spec ht
              obtain ⟨bF, hbF, hoffF⟩ := MachCFG.findBlockByOff_spec hf
              let condVal := if isNonZero then (rb.readReg w rt == 0#64) != true else rb.readReg w rt == 0#64
              rw [← List.append_nil delta.reverse] at hwp
              obtain ⟨env2, _, _, ⟨⟨env1, ⟨⟨env0, ⟨hvId0, hvVal0⟩, hpres01⟩, ⟨tBin, htBin, htBnd, htArgs⟩⟩, hpres12⟩, ⟨fBin, hfBin, _, hfArgs⟩⟩, hterm⟩ :=
                pureRun_exec pr hrev hrel hwp
              refine wpOps_nil_reaches2 hterm fun P hterm => ?_
              have hvId1 : vId < st1.nextId := Nat.lt_of_lt_of_le hvId0 pr1.nextId_le
              have htShift : envGetList env2 (tArgs.map (fun d => d + (st2.nextId - st1.nextId))) =
                  envGetList env1 tArgs := envGetList_shift pr2.nextId_le hpres12 htBnd
              have hcond_eq : ∀ (w' : RegWidth) (nz' : Bool), w' = w → nz' = isNonZero →
                  evalCond env2 (match w', nz' with
                    | .W64, false => Cond.eqZero64 (toDeBruijn st2.nextId vId)
                    | .W64, true  => Cond.neZero64 (toDeBruijn st2.nextId vId)
                    | .W32, false => Cond.eqZero32 (toDeBruijn st2.nextId vId)
                    | .W32, true  => Cond.neZero32 (toDeBruijn st2.nextId vId)) = condVal := by
                intro w' nz' hw' hnz'; subst hw'; subst hnz'
                cases w' <;> cases nz'
                · have hv2 : envGet env2 (toDeBruijn st2.nextId vId) = .i32 (rb.readReg32 rt) :=
                    (hpres12 vId hvId1).trans ((hpres01 vId hvId0).trans hvVal0)
                  have hz : ((rb.readReg32 rt).zeroExtend 64 == 0#64) = (rb.readReg32 rt == 0#32) := by
                    by_cases h0 : rb.readReg32 rt = 0#32
                    · rw [h0]; decide
                    · have hne : (rb.readReg32 rt).zeroExtend 64 ≠ 0#64 := by
                        intro he; apply h0; have := congrArg (BitVec.truncate 32) he; simpa using this
                      rw [beq_eq_false_iff_ne.mpr hne, beq_eq_false_iff_ne.mpr h0]
                  simp [evalCond, hv2, condVal, MachineRegs.readReg, hz]
                · have hv2 : envGet env2 (toDeBruijn st2.nextId vId) = .i32 (rb.readReg32 rt) :=
                    (hpres12 vId hvId1).trans ((hpres01 vId hvId0).trans hvVal0)
                  have hz : ((rb.readReg32 rt).zeroExtend 64 == 0#64) = (rb.readReg32 rt == 0#32) := by
                    by_cases h0 : rb.readReg32 rt = 0#32
                    · rw [h0]; decide
                    · have hne : (rb.readReg32 rt).zeroExtend 64 ≠ 0#64 := by
                        intro he; apply h0; have := congrArg (BitVec.truncate 32) he; simpa using this
                      rw [beq_eq_false_iff_ne.mpr hne, beq_eq_false_iff_ne.mpr h0]
                  simp [evalCond, hv2, condVal, MachineRegs.readReg, bne, hz]
                · have hv2 : envGet env2 (toDeBruijn st2.nextId vId) = .i64 (rb.readReg64 rt) :=
                    (hpres12 vId hvId1).trans ((hpres01 vId hvId0).trans hvVal0)
                  simp [evalCond, hv2, condVal, MachineRegs.readReg]
                · have hv2 : envGet env2 (toDeBruijn st2.nextId vId) = .i64 (rb.readReg64 rt) :=
                    (hpres12 vId hvId1).trans ((hpres01 vId hvId0).trans hvVal0)
                  simp [evalCond, hv2, condVal, MachineRegs.readReg, bne]
              apply Reaches.branch_bool condVal
              · intro htrue
                have hj := hterm.1 ((hcond_eq w isNonZero rfl rfl).trans htrue)
                rw [htShift] at hj
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
                  (nextPc := pl.atomAddr atom.id + BitVec.ofNat 64 bT.startOff) (rb' := rb)
                  ?_ (hJumpOk tBid bT tBin _ P hbT htBin htArgs hj)
                change some (if condVal then _ else _, rb) = _
                simp only [htrue, ↓reduceIte]; rw [atomOff_addImm, hoffT]
              · intro hfalse
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
                  (nextPc := pl.atomAddr atom.id + BitVec.ofNat 64 bF.startOff) (rb' := rb)
                  ?_ (hJumpOk fBid bF fBin _ P hbF hfBin hfArgs (hterm.2 ((hcond_eq w isNonZero rfl rfl).trans hfalse)))
                change some (if condVal then _ else _, rb) = _
                simp only [hfalse, Bool.false_eq_true, ↓reduceIte]; rw [atomOff_add4, hoffF]
  | tbz _ isNonZero rt bit imm =>
    unfold liftLeafTerm at hlift
    cases hv : st.readReg64 rt with
    | none => simp [hv] at hlift
    | some p0 =>
      rcases p0 with ⟨vId, st0⟩; simp only [hv, bind, Option.bind] at hlift
      cases ht : resolveBranchTarget m termOff imm with
      | none => simp [ht] at hlift
      | some tBid =>
        simp only [ht] at hlift
        cases hf : m.findBlockByOff (termOff + 4) with
        | none => simp [hf] at hlift
        | some fBid =>
          simp only [hf] at hlift
          cases hta : liftJumpArgs hints st0 tBid with
          | none => simp [hta] at hlift
          | some pt =>
            rcases pt with ⟨tArgs, st1⟩; simp only [hta] at hlift
            cases hfa : liftJumpArgs hints st1 fBid with
            | none => simp [hfa] at hlift
            | some pf =>
              rcases pf with ⟨fArgs, st2⟩; simp only [hfa, Option.some.injEq] at hlift
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj hlift
              have pr0 := readReg64_run (rb := rb) hv
              have pr1 := liftJumpArgs_run (rb := rb) hta
              have pr2 := liftJumpArgs_run (rb := rb) hfa
              have pr := PureRun.bind (PureRun.bind pr0 pr1) pr2
              obtain ⟨bT, hbT, hoffT⟩ := MachCFG.findBlockByOff_spec ht
              obtain ⟨bF, hbF, hoffF⟩ := MachCFG.findBlockByOff_spec hf
              let condVal := (rb.readReg64 rt).getLsbD bit == isNonZero
              rw [← List.append_nil delta.reverse] at hwp
              obtain ⟨env2, _, _, ⟨⟨env1, ⟨⟨env0, ⟨hvId0, hvVal0⟩, hpres01⟩, ⟨tBin, htBin, htBnd, htArgs⟩⟩, hpres12⟩, ⟨fBin, hfBin, _, hfArgs⟩⟩, hterm⟩ :=
                pureRun_exec pr hrev hrel hwp
              refine wpOps_nil_reaches2 hterm fun P hterm => ?_
              have hvId1 : vId < st1.nextId := Nat.lt_of_lt_of_le hvId0 pr1.nextId_le
              have hv2 : envGet env2 (toDeBruijn st2.nextId vId) = .i64 (rb.readReg64 rt) := by
                rw [hpres12 vId hvId1, hpres01 vId hvId0]; exact hvVal0
              have htShift : envGetList env2 (tArgs.map (fun d => d + (st2.nextId - st1.nextId))) =
                  envGetList env1 tArgs := envGetList_shift pr2.nextId_le hpres12 htBnd
              have hcond_eq : ∀ (nz' : Bool), nz' = isNonZero →
                  evalCond env2 (match nz' with
                    | false => Cond.bitZero64 (toDeBruijn st2.nextId vId) bit
                    | true  => Cond.bitOne64 (toDeBruijn st2.nextId vId) bit) = condVal := by
                intro nz' hnz'; subst hnz'
                cases nz' <;> simp [evalCond, hv2, condVal]
              apply Reaches.branch_bool condVal
              · intro htrue
                have hj := hterm.1 ((hcond_eq isNonZero rfl).trans htrue)
                rw [htShift] at hj
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
                  (nextPc := pl.atomAddr atom.id + BitVec.ofNat 64 bT.startOff) (rb' := rb)
                  ?_ (hJumpOk tBid bT tBin _ P hbT htBin htArgs hj)
                change some (if condVal then _ else _, rb) = _
                simp only [htrue, ↓reduceIte]; rw [atomOff_addImm, hoffT]
              · intro hfalse
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec
                  (nextPc := pl.atomAddr atom.id + BitVec.ofNat 64 bF.startOff) (rb' := rb)
                  ?_ (hJumpOk fBid bF fBin _ P hbF hfBin hfArgs (hterm.2 ((hcond_eq isNonZero rfl).trans hfalse)))
                change some (if condVal then _ else _, rb) = _
                simp only [hfalse, Bool.false_eq_true, ↓reduceIte]; rw [atomOff_add4, hoffF]
  | _ => cases hlift

/-! ## 3. Block Initialization & Top-Level `liftLeafAtom_sound` -/

private theorem envGet_append_left {xs ys : List Val} {i : Nat} (hi : i < xs.length) :
    envGet (xs ++ ys) i = envGet xs i := by
  induction xs generalizing i with
  | nil => simp at hi
  | cons x xs ih =>
    cases i with
    | zero => rfl
    | succ i => exact ih (by simpa using hi)

private theorem envGet_append_right {xs ys : List Val} {i : Nat} (hi : xs.length ≤ i) :
    envGet (xs ++ ys) i = envGet ys (i - xs.length) := by
  induction xs generalizing i with
  | nil => simp
  | cons x xs ih =>
    cases i with
    | zero => simp at hi
    | succ i =>
      dsimp only [List.cons_append, envGet, List.length_cons]
      have hsub : i + 1 - (xs.length + 1) = i - xs.length := by omega
      rw [hsub]
      exact ih (by simpa using hi)

private theorem envGet_reverse_of_getElem? :
    ∀ (xs : List Val) (k : Nat) (v : Val),
      xs[k]? = some v →
      envGet xs.reverse (xs.length - 1 - k) = v := by
  intro xs
  induction xs with
  | nil => intro k v h; simp at h
  | cons x xs ih =>
    intro k v h
    rw [List.reverse_cons, List.length_cons]
    cases k with
    | zero =>
      simp only [List.getElem?_cons_zero, Option.some.injEq] at h
      subst h
      have hlen : xs.reverse.length ≤ xs.length + 1 - 1 - 0 := by simp
      rw [envGet_append_right hlen]
      have h0 : xs.length + 1 - 1 - 0 - xs.reverse.length = 0 := by simp
      rw [h0]
    | succ k' =>
      simp only [List.getElem?_cons_succ] at h
      have hlt : k' < xs.length := (List.getElem?_eq_some_iff.mp h).1
      have hidx : xs.length + 1 - 1 - (k' + 1) < xs.reverse.length := by simp; omega
      rw [envGet_append_left hidx]
      have heq : xs.length + 1 - 1 - (k' + 1) = xs.length - 1 - k' := by omega
      rw [heq]
      exact ih k' v h

/-- Strict register-list agreement matching `StateRel`'s `valMatchesReg` invariant. -/
@[expose] def valsMatchRegListStrict (rb : MachineRegs) : List (Reg × Ty) → List Val → Prop
  | [], [] => True
  | (r, .i64) :: rest, .i64 v :: vrest => rb.readReg64 r = v ∧ valsMatchRegListStrict rb rest vrest
  | (r, .i32) :: rest, .i32 v :: vrest => rb.readReg64 r = v.zeroExtend 64 ∧ valsMatchRegListStrict rb rest vrest
  | _, _ => False

/-- Strict block-entry agreement matching `StateRel`'s `valMatchesReg` invariant. -/
@[expose] def argsMatchBlockInStrict (rb : MachineRegs) (bin : BlockInHint) (args : List Val) : Prop :=
  if bin.hasFlags then
    ∃ regArgs, args = regArgs ++ [.flags rb.pstate] ∧ valsMatchRegListStrict rb bin.regs regArgs
  else
    valsMatchRegListStrict rb bin.regs args

private theorem initBlockStateAux_spec (rb : MachineRegs) (allArgs : List Val) :
    ∀ (id0 : Nat) (regs : List (Reg × Ty)) (t0 t1 : RegTree (Option (Nat × Ty))) (subArgs : List Val),
      t0.HasDepth 5 →
      initBlockStateAux id0 regs t0 = some t1 →
      valsMatchRegListStrict rb regs subArgs →
      (∀ k v, subArgs[k]? = some v → allArgs[id0 + k]? = some v) →
      (∀ (idx : BitVec 5) (id : Nat) (ty : Ty), idx.toNat < 31 → t0.get idx.toNat = some (id, ty) →
        id < id0 ∧ ∃ v, allArgs[id]? = some v ∧ valMatchesReg rb idx v ty) →
      t1.HasDepth 5 ∧
      ∀ (idx : BitVec 5) (id : Nat) (ty : Ty), idx.toNat < 31 → t1.get idx.toNat = some (id, ty) →
        id < id0 + regs.length ∧ ∃ v, allArgs[id]? = some v ∧ valMatchesReg rb idx v ty := by
  intro id0 regs
  induction regs generalizing id0 with
  | nil =>
    intro t0 t1 subArgs hd hinit hvm _ hbase
    simp only [initBlockStateAux, Option.some.injEq] at hinit; subst hinit
    exact ⟨hd, fun idx id ty hi hg => by
      obtain ⟨hlt, hv⟩ := hbase idx id ty hi hg
      exact ⟨by omega, hv⟩⟩
  | cons pair rest ih =>
    intro t0 t1 subArgs hd hinit hvm hsub hbase
    rcases pair with ⟨r, ty⟩
    cases r with
    | sp | xzr => simp [initBlockStateAux] at hinit
    | gpr ridx =>
      unfold initBlockStateAux at hinit
      by_cases hcond : (decide (ridx.toNat < 31) && (ty == .i64 || ty == .i32) && (t0.get ridx.toNat).isNone) = true
      · simp only [hcond, ↓reduceIte] at hinit
        simp only [Bool.and_eq_true, Bool.or_eq_true, decide_eq_true_eq, beq_iff_eq, Option.isNone_iff_eq_none] at hcond
        obtain ⟨⟨hr31, hty⟩, hnone⟩ := hcond
        cases subArgs with
        | nil => cases ty <;> simp [valsMatchRegListStrict] at hvm
        | cons v0 vrest =>
          have hv0_at : allArgs[id0]? = some v0 := hsub 0 v0 rfl
          have hv0_match : valMatchesReg rb ridx v0 ty := by
            rcases hty with rfl | rfl <;> cases v0 <;> simp [valsMatchRegListStrict, valMatchesReg] at hvm ⊢
            · exact hvm.1
            · exact hvm.1
          have hvrest_m : valsMatchRegListStrict rb rest vrest := by
            rcases hty with rfl | rfl <;> cases v0 <;> simp [valsMatchRegListStrict] at hvm
            · exact hvm.2
            · exact hvm.2
          have hd' : (t0.set (some (id0, ty)) ridx.toNat).HasDepth 5 := RegTree.hasDepth_set _ _ hd
          have hbase' : ∀ (idx : BitVec 5) (id : Nat) (ty' : Ty), idx.toNat < 31 →
              (t0.set (some (id0, ty)) ridx.toNat).get idx.toNat = some (id, ty') →
              id < id0 + 1 ∧ ∃ v, allArgs[id]? = some v ∧ valMatchesReg rb idx v ty' := by
            intro idx id ty' hi hget
            by_cases heq : idx = ridx
            · subst heq; rw [RegTree.get_set_same_aux] at hget
              simp only [Option.some.injEq, Prod.mk.injEq] at hget; rcases hget with ⟨rfl, rfl⟩
              exact ⟨by omega, v0, hv0_at, hv0_match⟩
            · have hne : ridx.toNat ≠ idx.toNat := fun h => heq (BitVec.eq_of_toNat_eq h.symm)
              rw [RegTree.get_set_ne (d := 5) _ hd (by omega) (by omega) hne] at hget
              obtain ⟨hlt, hv⟩ := hbase idx id ty' hi hget
              exact ⟨by omega, hv⟩
          obtain ⟨hd1, hres⟩ := ih (id0 + 1) (t0.set (some (id0, ty)) ridx.toNat) t1 vrest hd' hinit hvrest_m
            (fun k v hk => by simpa [Nat.add_assoc, Nat.add_comm 1 k] using hsub (k + 1) v hk) hbase'
          exact ⟨hd1, fun idx id ty' hi hg => by
            obtain ⟨hlt, hv⟩ := hres idx id ty' hi hg
            exact ⟨by simp; omega, hv⟩⟩
      · have hcf : (decide (ridx.toNat < 31) && (ty == .i64 || ty == .i32) && (t0.get ridx.toNat).isNone) = false :=
          Bool.eq_false_iff.mpr hcond
        simp [hcf] at hinit

private theorem valsMatchRegListStrict_len {rb : MachineRegs} :
    ∀ {regs : List (Reg × Ty)} {vs : List Val},
      valsMatchRegListStrict rb regs vs → vs.length = regs.length
  | [], [], _ => rfl
  | (_, .i64) :: rest, .i64 _ :: vrest, h => by simp [valsMatchRegListStrict_len h.2]
  | (_, .i32) :: rest, .i32 _ :: vrest, h => by simp [valsMatchRegListStrict_len h.2]
  | [], _ :: _, h => by cases h
  | (_, ty) :: _, [], h => by cases ty <;> cases h
  | (_, .i64) :: _, .i32 _ :: _, h => by cases h
  | (_, .i64) :: _, .v128 _ :: _, h => by cases h
  | (_, .i64) :: _, .flags _ :: _, h => by cases h
  | (_, .i32) :: _, .i64 _ :: _, h => by cases h
  | (_, .i32) :: _, .v128 _ :: _, h => by cases h
  | (_, .i32) :: _, .flags _ :: _, h => by cases h
  | (_, .v128) :: _, _ :: _, h => by cases h
  | (_, .flags) :: _, _ :: _, h => by cases h

private theorem initBlockState_sound {bin : BlockInHint} {st0 : LeafLiftState} {paramTys : List Ty}
    {rb : MachineRegs} {args : List Val}
    (hinit : initBlockState bin = some (st0, paramTys))
    (hargs : argsMatchBlockInStrict rb bin args) :
    StateRel st0 args.reverse rb ∧ st0.revOps = [] := by
  unfold initBlockState at hinit
  cases hg : initBlockStateAux 0 bin.regs (RegTree.mk32 none) with
  | none => simp [hg] at hinit
  | some gpr0 =>
    simp only [hg, bind, Option.bind] at hinit
    by_cases hfl : bin.hasFlags = true
    · simp only [hfl, ↓reduceIte, Option.some.injEq] at hinit
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj hinit
      unfold argsMatchBlockInStrict at hargs; simp only [hfl, ↓reduceIte] at hargs
      rcases hargs with ⟨regArgs, rfl, hvm⟩
      have hlen : regArgs.length = bin.regs.length := valsMatchRegListStrict_len hvm
      obtain ⟨hd, hregs⟩ := initBlockStateAux_spec rb (regArgs ++ [.flags rb.pstate]) 0 bin.regs
        (RegTree.mk32 none) gpr0 regArgs (RegTree.hasDepth_mk32 none) hg hvm
        (fun k v hk => by
          have hklt : k < regArgs.length := (List.getElem?_eq_some_iff.mp hk).1
          rw [Nat.zero_add, List.getElem?_append_left hklt]; exact hk)
        (fun idx id ty _ hget => by rw [RegTree.get_mk32] at hget; cases hget)
      refine ⟨⟨hd, by simp [hlen], ?_, ?_⟩, rfl⟩
      · intro idx id ty hi hget
        obtain ⟨hlt, v, hget_v, hmatch⟩ := hregs idx id ty hi hget
        refine ⟨by dsimp only; omega, ?_⟩
        have hrev_eq := envGet_reverse_of_getElem? (regArgs ++ [Val.flags rb.pstate]) id v hget_v
        have hlen_tot : (regArgs ++ [Val.flags rb.pstate]).length = bin.regs.length + 1 := by simp [hlen]
        rw [hlen_tot] at hrev_eq
        dsimp only [toDeBruijn]
        rw [hrev_eq]
        exact hmatch
      · intro fid hf
        simp only [Option.some.injEq] at hf; subst hf
        refine ⟨by dsimp only; omega, ?_⟩
        have hget_f : (regArgs ++ [Val.flags rb.pstate])[bin.regs.length]? = some (Val.flags rb.pstate) := by
          rw [← hlen, List.getElem?_append_right (Nat.le_refl _), Nat.sub_self]; rfl
        have hrev_eq := envGet_reverse_of_getElem? (regArgs ++ [Val.flags rb.pstate]) bin.regs.length _ hget_f
        have hlen_tot : (regArgs ++ [Val.flags rb.pstate]).length = bin.regs.length + 1 := by simp [hlen]
        rw [hlen_tot] at hrev_eq
        dsimp only [toDeBruijn]
        exact hrev_eq
    · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
      simp only [hflf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hinit
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj hinit
      unfold argsMatchBlockInStrict at hargs; simp only [hflf, Bool.false_eq_true, ↓reduceIte] at hargs
      have hlen : args.length = bin.regs.length := valsMatchRegListStrict_len hargs
      obtain ⟨hd, hregs⟩ := initBlockStateAux_spec rb args 0 bin.regs
        (RegTree.mk32 none) gpr0 args (RegTree.hasDepth_mk32 none) hg hargs
        (fun k v hk => by simpa using hk)
        (fun idx id ty _ hget => by rw [RegTree.get_mk32] at hget; cases hget)
      refine ⟨⟨hd, by simp [hlen], ?_, fun _ hf => by cases hf⟩, rfl⟩
      intro idx id ty hi hget
      obtain ⟨hlt, v, hget_v, hmatch⟩ := hregs idx id ty hi hget
      refine ⟨by dsimp only; omega, ?_⟩
      have hrev_eq := envGet_reverse_of_getElem? args id v hget_v
      rw [hlen] at hrev_eq
      simpa [toDeBruijn, hrev_eq] using hmatch

private theorem valsMatchRegList_of_all64 {rb : MachineRegs} :
    ∀ {regs : List (Reg × Ty)} {vs : List Val},
      (∀ p ∈ regs, p.2 = .i64) →
      valsMatchRegList rb regs vs →
      valsMatchRegListStrict rb regs vs
  | [], [], _, _ => trivial
  | (r, .i64) :: rest, .i64 v :: vrest, hall, ⟨h1, h2⟩ =>
      ⟨h1, valsMatchRegList_of_all64 (fun p hp => hall p (List.mem_cons_of_mem _ hp)) h2⟩
  | (_, .i32) :: _, _, hall, _ => nomatch (hall _ (List.mem_cons_self ..))
  | (_, .v128) :: _, _, hall, _ => nomatch (hall _ (List.mem_cons_self ..))
  | (_, .flags) :: _, _, hall, _ => nomatch (hall _ (List.mem_cons_self ..))
  | [], _ :: _, _, h => by cases h
  | (_, .i64) :: _, [], _, h => by cases h
  | (_, .i64) :: _, .i32 _ :: _, _, h => by cases h
  | (_, .i64) :: _, .v128 _ :: _, _, h => by cases h
  | (_, .i64) :: _, .flags _ :: _, _, h => by cases h

private theorem argsMatchBlockIn_of_all64 {rb : MachineRegs} {bin : BlockInHint} {args : List Val}
    (hall : ∀ p ∈ bin.regs, p.2 = .i64)
    (h : argsMatchBlockIn rb bin args) :
    argsMatchBlockInStrict rb bin args := by
  unfold argsMatchBlockIn at h
  unfold argsMatchBlockInStrict
  by_cases hfl : bin.hasFlags = true
  · simp only [hfl, ↓reduceIte] at h ⊢
    rcases h with ⟨regArgs, rfl, hvm⟩
    exact ⟨regArgs, rfl, valsMatchRegList_of_all64 hall hvm⟩
  · simp only [hfl] at h ⊢
    exact valsMatchRegList_of_all64 hall h

/-- Whether all block-in register hints in `hints` use `.i64` (ensuring `readReg64 r = v` without
    relying on caller zero-extension of narrow entry regs). -/
@[expose] def LeafHints.allBlockIn64 (hints : LeafHints) : Bool :=
  hints.blockIns.all (fun bin => bin.regs.all (fun p => p.2 == .i64))

private theorem allBlockIn64_spec {hints : LeafHints} {bid : Nat} {bin : BlockInHint}
    (hall : hints.allBlockIn64 = true) (hget : hints.blockIns[bid]? = some bin) :
    ∀ p ∈ bin.regs, p.2 = .i64 := by
  unfold LeafHints.allBlockIn64 at hall
  rw [List.all_eq_true] at hall
  have hmem : bin ∈ hints.blockIns := List.mem_of_getElem? hget
  have hbin := hall bin hmem
  rw [List.all_eq_true] at hbin
  intro p hp
  exact beq_iff_eq.mp (hbin p hp)

private theorem liftLeafBlocks_getElem? (m : MachCFG) (hints : LeafHints) :
    ∀ (idx : Nat) (mbs : List MachBlock) (irbs : List BasicBlock) (k : Nat) (irb : BasicBlock),
      liftLeafBlocks m hints idx mbs = some irbs →
      irbs[k]? = some irb →
      ∃ mb, mbs[k]? = some mb ∧ liftLeafBlock m hints (idx + k) mb = some irb := by
  intro idx mbs
  induction mbs generalizing idx with
  | nil =>
    intro irbs k irb h hget
    simp only [liftLeafBlocks, Option.some.injEq] at h; subst h; simp at hget
  | cons mb rest ih =>
    intro irbs k irb h hget
    unfold liftLeafBlocks at h
    cases hb : liftLeafBlock m hints idx mb with
    | none => simp [hb] at h
    | some irb0 =>
      simp only [hb, bind, Option.bind] at h
      cases hrest : liftLeafBlocks m hints (idx + 1) rest with
      | none => simp [hrest] at h
      | some irRest =>
        simp only [hrest, Option.some.injEq] at h
        subst h
        cases k with
        | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq] at hget; subst hget
          exact ⟨mb, rfl, by simpa using hb⟩
        | succ k' =>
          simp only [List.getElem?_cons_succ] at hget
          obtain ⟨mb', hmb', hlb'⟩ := ih (idx + 1) irRest k' irb hrest hget
          exact ⟨mb', hmb', by simpa [Nat.add_assoc, Nat.add_comm 1 k'] using hlb'⟩

private theorem wpTerm_frame {callees : CalleeEnv}
    {onJump : BlockId → List Val → SepProp → Prop}
    {onRet : List Val → SepProp → Prop}
    {t : Term} {env : List Val} {P F : SepProp}
    (h : wpTerm callees onJump onRet t env P) :
    wpTerm callees
      (fun bid args Q => ∃ P0, (Q ⊢ P0 ∗ F) ∧ onJump bid args P0)
      (fun retVals Q => ∃ P0, (Q ⊢ P0 ∗ F) ∧ onRet retVals P0)
      t env (P ∗ F) := by
  cases t with
  | jump bid args => exact ⟨P, Entails.rfl, h⟩
  | condBr c tB tA fB fA =>
    exact ⟨fun ht => ⟨P, Entails.rfl, h.1 ht⟩, fun hf => ⟨P, Entails.rfl, h.2 hf⟩⟩
  | ret vals => exact ⟨P, Entails.rfl, h⟩
  | tailCall sym args =>
    rcases h with ⟨sp, R, hcall, hent, hnext⟩
    refine ⟨sp, R ∗ F, hcall,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)),
      fun rv => ⟨sp.post (envGetList env args) rv ∗ R,
        Entails.of_eq (sepConj_assoc _ _ _).symm, hnext rv⟩⟩
  | callNoRet sym args =>
    rcases h with ⟨sp, R, hcall, hent, hfalse⟩
    exact ⟨sp, R ∗ F, hcall,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)),
      hfalse⟩
  | tailCallIndirect target args =>
    rcases h with ⟨sp, R, hcall, hent, hnext⟩
    refine ⟨sp, R ∗ F, hcall,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)),
      fun rv => ⟨sp.post (envGetList env args) rv ∗ R,
        Entails.of_eq (sepConj_assoc _ _ _).symm, hnext rv⟩⟩
  | switch scrut cases =>
    exact wpSwitch_map (fun _ _ h0 => ⟨P, Entails.rfl, h0⟩) h
  | unreachable => exact h

/-- ABI-to-IR contract bridge for a frameless leaf function (`stackNeed = 0`). -/
structure LeafAbiBridge (hints : LeafHints) (entryBin : BlockInHint)
    (irSpec : IRCallSpec) (abiSpec : AbiSpec) : Prop where
  stackZero : abiSpec.stackNeed = 0
  pre_ok : ∀ (rb0 : MachineRegs),
    abiSpec.pre rb0 ⊢ ∃ₛ args : List Val, ⌜argsMatchBlockInStrict rb0 entryBin args⌝ ∗ irSpec.pre args
  post_ok : ∀ (rb0 rb' : MachineRegs) (args retVals : List Val),
    CalleeSavedPreserved rb0 rb' →
    argsMatchBlockInStrict rb0 entryBin args →
    valsMatchRegList rb' hints.retRegs retVals →
    irSpec.post args retVals ⊢ abiSpec.post rb0 rb'

/-- **Main Once-and-for-All Soundness Theorem (`liftLeafAtom_sound`)**:
    Any frameless leaf function whose `MachCFG` + `LeafHints` lifts to `fn` and matches `atom`
    (certified per function by `by decide +kernel`) inherits a standard `Carbon.AbiCallOk`
    from its pure `LowIR` proof `IRFnOk fn emptyCalleeEnv irSpec`. -/
theorem liftLeafAtom_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : MachCFG) (hints : LeafHints) (fn : IRFn)
    (irSpec : IRCallSpec) (abiSpec : AbiSpec)
    (entryBin : BlockInHint)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkLeafDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hbridge : LeafAbiBridge hints entryBin irSpec abiSpec)
    (hok : IRFnOk fn emptyCalleeEnv irSpec) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  unfold checkLeafDecompiled at hdec
  obtain ⟨hchkAtom, hliftEq⟩ := Bool.and_eq_true _ _ |>.mp hdec
  have hlift : liftLeaf m hints = some fn := beq_iff_eq.mp hliftEq
  unfold liftLeaf at hlift
  split at hlift
  · cases hlift
  · simp only [hentryBin, bind, Option.bind] at hlift
    cases hEntryMb : m.blocks[m.entry]? with
    | none => simp [hEntryMb] at hlift
    | some entryMb =>
      simp only [hEntryMb] at hlift
      by_cases hOff0 : (entryMb.startOff != 0) = true
      · simp [hOff0] at hlift
      · have hOff0f : (entryMb.startOff != 0) = false := Bool.eq_false_iff.mpr hOff0
        have hStart0 : entryMb.startOff = 0 := by simpa [bne_iff_ne] using hOff0f
        simp only [hOff0f, Bool.false_eq_true, ↓reduceIte] at hlift
        by_cases hEfl : entryBin.hasFlags = true
        · simp [hEfl] at hlift
        · have hEflf : entryBin.hasFlags = false := Bool.eq_false_iff.mpr hEfl
          simp only [hEflf, Bool.false_eq_true, ↓reduceIte] at hlift
          cases hirBlocks : liftLeafBlocks m hints 0 m.blocks with
          | none => simp [hirBlocks] at hlift
          | some irBlocks =>
            simp only [hirBlocks, Option.some.injEq] at hlift
            subst hlift
            apply AbiCallOk.of_exact_stack
            intro rb0 _hsp
            rw [hbridge.stackZero]
            refine Reaches.conseq (sepConj_mono_right ctx (sepConj_mono_right _
              (sepConj_mono_right _ (hbridge.pre_ok rb0)))) (fun _ => Entails.rfl) ?_
            have hpull : ∀ (A : SepProp) (Φ : List Val → SepProp),
                (∃ₛ x, Φ x) ∗ A ⊢ ∃ₛ x, (Φ x ∗ A) := fun A Φ =>
              sepImp_elim (sepExists_elim fun x => sepImp_intro (sepExists_intro (fun y => Φ y ∗ A) x))
            refine Reaches.conseq
              (Entails.trans (Entails.of_eq (show ctx ∗ regsOwn rb0 ∗ StackBelow rb0.sp 0 ∗
                (∃ₛ args, ⌜argsMatchBlockInStrict rb0 entryBin args⌝ ∗ irSpec.pre args) =
                (∃ₛ args, ⌜argsMatchBlockInStrict rb0 entryBin args⌝ ∗ irSpec.pre args) ∗
                (ctx ∗ regsOwn rb0 ∗ StackBelow rb0.sp 0) by sep_perm)) (hpull _ _))
              (fun _ => Entails.rfl) ?_
            apply Reaches.exists_left; intro entryArgs
            refine Reaches.conseq (Entails.of_eq (show
              (⌜argsMatchBlockInStrict rb0 entryBin entryArgs⌝ ∗ irSpec.pre entryArgs) ∗
              (ctx ∗ regsOwn rb0 ∗ StackBelow rb0.sp 0) =
              ⌜argsMatchBlockInStrict rb0 entryBin entryArgs⌝ ∗
              (ctx ∗ regsOwn rb0 ∗ StackBelow rb0.sp 0 ∗ (irSpec.pre entryArgs ∗ emp)) by sep_perm))
              (fun _ => Entails.rfl) ?_
            apply Reaches.pure_left; intro hEntryArgs
            have hir : IRReaches
                { name := "", entry := m.entry, params := entryBin.regs.map Prod.snd,
                  retTys := hints.retRegs.map Prod.snd, allocas := [], blocks := irBlocks }
                emptyCalleeEnv emptyAllocaBase
                (fun retVals => irSpec.post entryArgs retVals ∗ emp)
                m.entry entryArgs
                (irSpec.pre entryArgs ∗ emp) := hok emptyAllocaBase entryArgs
            let F := StackBelow rb0.sp 0
            have hmain : ∀ {bid args P},
                IRReaches
                  { name := "", entry := m.entry, params := entryBin.regs.map Prod.snd,
                    retTys := hints.retRegs.map Prod.snd, allocas := [], blocks := irBlocks }
                  emptyCalleeEnv emptyAllocaBase
                  (fun retVals => irSpec.post entryArgs retVals ∗ emp)
                  bid args P →
                ∀ (mb : MachBlock) (bin : BlockInHint) (rb : MachineRegs),
                  m.blocks[bid]? = some mb →
                  hints.blockIns[bid]? = some bin →
                  argsMatchBlockInStrict rb bin args →
                  AbiLoopPreserved rb0 rb →
                  Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 mb.startOff)
                    (ctx ∗ regsOwn rb ∗ F ∗ P)
                    (fun pc' =>
                      ⌜pc' = rb0.x30⌝ ∗
                      ∃ₛ rb', ⌜CalleeSavedPreserved rb0 rb'⌝ ∗
                        regsOwn rb' ∗ F ∗ abiSpec.post rb0 rb') := by
              intro bid args P hreach
              induction hreach with
              | conseq hpre _ ih =>
                intro mb bin rb hmb hbin hargs hloop
                refine Reaches.conseq (sepConj_mono_right ctx (sepConj_mono_right _
                  (sepConj_mono_right _ hpre))) (fun _ => Entails.rfl)
                  (ih mb bin rb hmb hbin hargs hloop)
              | bupd hupd _ ih =>
                intro mb bin rb hmb hbin hargs hloop
                refine Reaches.bupd_left
                  (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right _
                    (sepConj_mono_right _ hupd)))
                    (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right _ (bupd_frame_l _ _)))
                      (Entails.trans (sepConj_mono_right ctx (bupd_frame_l _ _)) (bupd_frame_l _ _))))
                  (ih mb bin rb hmb hbin hargs hloop)
              | @pure_left _ _ φ P0 _ ih =>
                intro mb bin rb hmb hbin hargs hloop
                refine Reaches.conseq (Entails.of_eq (show ctx ∗ regsOwn rb ∗ F ∗ (⌜φ⌝ ∗ P0) =
                  ⌜φ⌝ ∗ (ctx ∗ regsOwn rb ∗ F ∗ P0) by sep_perm)) (fun _ => Entails.rfl) ?_
                apply Reaches.pure_left; intro hφ
                exact ih hφ mb bin rb hmb hbin hargs hloop
              | @exists_left α _ _ Φ _ ih =>
                intro mb bin rb hmb hbin hargs hloop
                have hpull' : ∀ (A : SepProp) (Ψ : α → SepProp),
                    (∃ₛ x, Ψ x) ∗ A ⊢ ∃ₛ x, (Ψ x ∗ A) := fun A Ψ =>
                  sepImp_elim (sepExists_elim fun x => sepImp_intro (sepExists_intro (fun y => Ψ y ∗ A) x))
                refine Reaches.conseq (Entails.trans
                  (Entails.of_eq (show ctx ∗ regsOwn rb ∗ F ∗ (∃ₛ x, Φ x) =
                    (∃ₛ x, Φ x) ∗ (ctx ∗ regsOwn rb ∗ F) by sep_perm))
                  (hpull' _ _)) (fun _ => Entails.rfl) ?_
                apply Reaches.exists_left; intro x
                refine Reaches.conseq (Entails.of_eq (show Φ x ∗ (ctx ∗ regsOwn rb ∗ F) =
                  ctx ∗ regsOwn rb ∗ F ∗ Φ x by sep_perm)) (fun _ => Entails.rfl)
                  (ih x mb bin rb hmb hbin hargs hloop)
              | @materialize_uninit _ _ R addr len _ ih =>
                intro mb bin rb hmb hbin hargs hloop
                exact Reaches.conseq (by sep_perm) (fun _ => Entails.rfl)
                  (Reaches.materialize_uninit addr len fun bs hbs =>
                    Reaches.conseq (by sep_perm) (fun _ => Entails.rfl)
                      (ih bs hbs mb bin rb hmb hbin hargs hloop))
              | @step_block bid' args' P' irb K hgetIr hwp _ ih =>
                intro mb bin rb hmb hbin hargs hloop
                obtain ⟨mb', hmb', hlb⟩ := liftLeafBlocks_getElem? m hints 0 m.blocks irBlocks bid' irb hirBlocks hgetIr
                rw [hmb] at hmb'; simp only [Option.some.injEq] at hmb'; subst hmb'
                rw [Nat.zero_add] at hlb
                unfold liftLeafBlock at hlb
                simp only [hbin, bind, Option.bind] at hlb
                cases hinit : initBlockState bin with
                | none => simp [hinit] at hlb
                | some p0 =>
                  rcases p0 with ⟨st0, paramTys⟩; simp only [hinit] at hlb
                  cases hinsts : liftLeafInsts st0 mb.insts with
                  | none => simp [hinsts] at hlb
                  | some st1 =>
                    simp only [hinsts] at hlb
                    cases hterm : liftLeafTerm m hints st1 (mb.startOff + 4 * mb.insts.length) mb.term with
                    | none => simp [hterm] at hlb
                    | some p2 =>
                      rcases p2 with ⟨irTerm, st2⟩
                      simp only [hterm, Option.some.injEq] at hlb
                      subst hlb
                      obtain ⟨hatom_al, hchkB⟩ := checkMachAtom_block hchkAtom hmb
                      unfold checkMachBlock at hchkB
                      obtain ⟨hchkInsts, hchkTerm⟩ := Bool.and_eq_true _ _ |>.mp hchkB
                      obtain ⟨hrel0, hrev0⟩ := initBlockState_sound hinit hargs
                      obtain ⟨dInsts, hdInsts⟩ := liftLeafInsts_delta hinsts
                      have hterm_delta : ∃ dTerm, st2.revOps = dTerm ++ st1.revOps := by
                        let toff := mb.startOff + 4 * mb.insts.length
                        change liftLeafTerm m hints st1 toff mb.term = some (irTerm, st2) at hterm
                        cases hmt : mb.term with
                        | ret rn =>
                          rw [hmt] at hterm; unfold liftLeafTerm at hterm
                          cases rn with
                          | sp | xzr => simp at hterm
                          | gpr idx =>
                            cases idx using fin32_elim
                            all_goals try simp at hterm
                            cases hr : liftReadRegList st1 hints.retRegs with
                            | none => simp [hr] at hterm
                            | some p =>
                              rcases p with ⟨_, stx⟩; simp only [hr, Option.bind, Option.some.injEq] at hterm
                              obtain ⟨_, rfl⟩ := Prod.mk.inj hterm
                              exact ⟨_, (liftReadRegList_run (rb := rb) hr).revOps_eq⟩
                        | b imm =>
                          rw [hmt] at hterm; unfold liftLeafTerm at hterm
                          cases h1 : resolveBranchTarget m toff imm with
                          | none => simp [h1] at hterm
                          | some tgt =>
                            simp only [h1, bind, Option.bind] at hterm
                            cases h2 : liftJumpArgs hints st1 tgt with
                            | none => simp [h2] at hterm
                            | some p =>
                              rcases p with ⟨_, stx⟩; simp only [h2, Option.some.injEq] at hterm
                              obtain ⟨_, rfl⟩ := Prod.mk.inj hterm
                              exact ⟨_, (liftJumpArgs_run (rb := rb) h2).revOps_eq⟩
                        | bCond c imm =>
                          rw [hmt] at hterm; unfold liftLeafTerm at hterm
                          cases h0 : st1.flags with | none => simp [h0] at hterm | some fId =>
                          simp only [h0, bind, Option.bind] at hterm
                          cases h1 : resolveBranchTarget m toff imm with | none => simp [h1] at hterm | some tB =>
                          simp only [h1] at hterm
                          cases h2 : m.findBlockByOff (toff + 4) with | none => simp [h2] at hterm | some fB =>
                          simp only [h2] at hterm
                          cases h3 : liftJumpArgs hints st1 tB with | none => simp [h3] at hterm | some p3 =>
                          rcases p3 with ⟨_, stx1⟩; simp only [h3] at hterm
                          cases h4 : liftJumpArgs hints stx1 fB with | none => simp [h4] at hterm | some p4 =>
                          rcases p4 with ⟨_, stx2⟩; simp only [h4, Option.some.injEq] at hterm
                          obtain ⟨_, rfl⟩ := Prod.mk.inj hterm
                          exact ⟨_, (PureRun.bind (liftJumpArgs_run (rb := rb) h3) (liftJumpArgs_run (rb := rb) h4)).revOps_eq⟩
                        | cbz w nz rt imm =>
                          rw [hmt] at hterm; unfold liftLeafTerm at hterm
                          cases h0 : st1.readRegW w rt with | none => simp [h0] at hterm | some p0 =>
                          rcases p0 with ⟨_, stx0⟩; simp only [h0, bind, Option.bind] at hterm
                          cases h1 : resolveBranchTarget m toff imm with | none => simp [h1] at hterm | some tB =>
                          simp only [h1] at hterm
                          cases h2 : m.findBlockByOff (toff + 4) with | none => simp [h2] at hterm | some fB =>
                          simp only [h2] at hterm
                          cases h3 : liftJumpArgs hints stx0 tB with | none => simp [h3] at hterm | some p3 =>
                          rcases p3 with ⟨_, stx1⟩; simp only [h3] at hterm
                          cases h4 : liftJumpArgs hints stx1 fB with | none => simp [h4] at hterm | some p4 =>
                          rcases p4 with ⟨_, stx2⟩; simp only [h4, Option.some.injEq] at hterm
                          obtain ⟨_, rfl⟩ := Prod.mk.inj hterm
                          exact ⟨_, (PureRun.bind (PureRun.bind (readRegW_run (rb := rb) h0)
                            (liftJumpArgs_run (rb := rb) h3)) (liftJumpArgs_run (rb := rb) h4)).revOps_eq⟩
                        | tbz w nz rt bit imm =>
                          rw [hmt] at hterm; unfold liftLeafTerm at hterm
                          cases h0 : st1.readReg64 rt with | none => simp [h0] at hterm | some p0 =>
                          rcases p0 with ⟨_, stx0⟩; simp only [h0, bind, Option.bind] at hterm
                          cases h1 : resolveBranchTarget m toff imm with | none => simp [h1] at hterm | some tB =>
                          simp only [h1] at hterm
                          cases h2 : m.findBlockByOff (toff + 4) with | none => simp [h2] at hterm | some fB =>
                          simp only [h2] at hterm
                          cases h3 : liftJumpArgs hints stx0 tB with | none => simp [h3] at hterm | some p3 =>
                          rcases p3 with ⟨_, stx1⟩; simp only [h3] at hterm
                          cases h4 : liftJumpArgs hints stx1 fB with | none => simp [h4] at hterm | some p4 =>
                          rcases p4 with ⟨_, stx2⟩; simp only [h4, Option.some.injEq] at hterm
                          obtain ⟨_, rfl⟩ := Prod.mk.inj hterm
                          exact ⟨_, (PureRun.bind (PureRun.bind (readReg64_run (rb := rb) h0)
                            (liftJumpArgs_run (rb := rb) h3)) (liftJumpArgs_run (rb := rb) h4)).revOps_eq⟩
                        | _ => rw [hmt] at hterm; cases hterm
                      rcases hterm_delta with ⟨dTerm, hdTerm⟩
                      have hops_eq : st2.revOps.reverse = dInsts.reverse ++ dTerm.reverse := by
                        rw [hdTerm, hdInsts, hrev0, List.append_nil, List.reverse_append]
                      unfold wpBlock at hwp
                      dsimp only at hwp
                      rw [hops_eq] at hwp
                      have hwp_fr : wpOps emptyCalleeEnv emptyAllocaBase (dInsts.reverse ++ dTerm.reverse)
                          args'.reverse (P' ∗ F)
                          (fun env' Q => wpTerm emptyCalleeEnv
                            (fun b a R => ∃ P0, (R ⊢ P0 ∗ F) ∧ K b a P0)
                            (fun rv R => ∃ P0, (R ⊢ P0 ∗ F) ∧ (P0 ⊢ |==> (irSpec.post entryArgs rv ∗ emp)))
                            irTerm env' Q) :=
                        wpOps_frame (wpOps_mono (fun _ _ ht => wpTerm_frame ht) hwp)
                      refine Reaches.conseq (Entails.of_eq (show ctx ∗ regsOwn rb ∗ F ∗ P' =
                        ctx ∗ regsOwn rb ∗ (P' ∗ F) by sep_perm)) (fun _ => Entails.rfl) ?_
                      refine liftLeafInsts_sound hctx hatom_al hchkInsts hinsts hdInsts hrel0 hwp_fr ?_
                      intro env1 Q1 rb1 hrel1 hloop1 hwp1
                      refine liftLeafTerm_sound hctx hatom_al hchkTerm hterm hdTerm hrel1
                        (hloop.trans hloop1) hwp1 ?_ ?_
                      · intro nextBid nextMb nextBin nextArgs Q2 hnextMb hnextBin hnextArgs hK2
                        rcases hK2 with ⟨P0, hQ2, hK0⟩
                        have hnextStrict := argsMatchBlockIn_of_all64
                          (allBlockIn64_spec hall64 hnextBin) hnextArgs
                        refine Reaches.conseq (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right _ hQ2))
                          (Entails.of_eq (show ctx ∗ regsOwn rb1 ∗ (P0 ∗ F) =
                            ctx ∗ regsOwn rb1 ∗ F ∗ P0 by sep_perm))) (fun _ => Entails.rfl) ?_
                        exact ih nextBid nextArgs P0 hK0 nextMb nextBin rb1
                          hnextMb hnextBin hnextStrict (hloop.trans hloop1)
                      · intro retVals Q2 hretMatch hR2
                        rcases hR2 with ⟨P0, hQ2, hP0⟩
                        have hloop_end : AbiLoopPreserved rb0 rb1 := hloop.trans hloop1
                        have hcs : CalleeSavedPreserved rb0 rb1 := hloop_end.toCalleeSaved
                        have hpost : Q2 ⊢ |==> (F ∗ abiSpec.post rb0 rb1) :=
                          Entails.trans hQ2
                            (Entails.trans (sepConj_mono_left F hP0)
                              (Entails.trans (bupd_frame_r _ _)
                                (bupd_mono (Entails.trans (sepConj_mono_left F
                                  (Entails.trans (Entails.of_eq (sepConj_emp _))
                                    (hbridge.post_ok rb0 rb1 entryArgs retVals hcs hEntryArgs hretMatch)))
                                  (Entails.of_eq (sepConj_comm _ _))))))
                        refine Reaches.bupd_left
                          (Entails.trans (sepConj_mono_right ctx (sepConj_mono_right (regsOwn rb1) hpost))
                            (Entails.trans (sepConj_mono_right ctx (bupd_frame_l _ _)) (bupd_frame_l _ _))) ?_
                        refine Reaches.conseq Entails.rfl ?_
                          (Reaches.refl onExit rb0.x30 (ctx ∗ regsOwn rb1 ∗ (F ∗ abiSpec.post rb0 rb1)))
                        intro pc'
                        refine sepConj_mono_right ⌜pc' = rb0.x30⌝ ?_
                        refine Entails.trans (sepConj_elim_right ctx _) ?_
                        refine Entails.trans ?_ (sepExists_intro
                          (fun rb' => ⌜CalleeSavedPreserved rb0 rb'⌝ ∗ regsOwn rb' ∗ F ∗ abiSpec.post rb0 rb') rb1)
                        exact Entails.trans (Entails.of_eq (emp_sepConj _).symm)
                          (sepConj_mono (pure_intro hcs) Entails.rfl)
            have hrun := hmain hir entryMb entryBin rb0 hEntryMb hentryBin hEntryArgs (AbiLoopPreserved.refl rb0)
            rw [hStart0, show pl.atomAddr atom.id + BitVec.ofNat 64 0 = pl.atomAddr atom.id by simp] at hrun
            refine Reaches.conseq (Entails.of_eq (by sep_perm)) (fun _ => Entails.rfl) hrun

end VDec.Lift
