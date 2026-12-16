/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ObjUnit
public import ProofLib.BV.MemEval
public import ProofLib.VDec.IR.WP
public import ProofLib.VDec.Lift.LeafLift
import ProofLib.SymExec.Stepper

/-!
# Core Invariants & Pure Micro-Step Lemmas for Frameless-Leaf Soundness (`VDec.Lift.LeafCore`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**: `emptyCalleeEnv`, `emptyAllocaBase`, `wpOps_append`, `valMatchesReg`, `StateRel`,
  `PureRun`, and micro-step soundness lemmas for register reads/writes, `emit*`, `liftShiftImm`,
  and `liftAddrMode`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-- Empty callee environment for frameless leaf functions (no calls, no symbol relocs). -/
@[expose] def emptyCalleeEnv : CalleeEnv where
  symAddr := fun _ => 0#64
  hasCall := fun _ _ => False

/-- Dummy alloca base resolver for functions with `allocas = []`. -/
@[expose] def emptyAllocaBase : AllocaId → BitVec 64 := fun _ => 0#64

theorem wpOps_append {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops1 ops2 : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop} :
    wpOps callees allocaBase (ops1 ++ ops2) env P k →
    wpOps callees allocaBase ops1 env P (fun env' P' => wpOps callees allocaBase ops2 env' P' k) :=
  wpOps_append_mp

/-! ## Machine-to-IR Register State Relation (`StateRel`) -/

/-- Exact value agreement between architectural GPR `idx` in `rb` and typed `LowIR` `Val`:
    - `.i64 v`: `rb.readReg64 (.gpr idx) = v`
    - `.i32 v`: `rb.readReg64 (.gpr idx) = v.zeroExtend 64`. -/
@[expose] def valMatchesReg (rb : MachineRegs) (idx : BitVec 5) : Val → Ty → Prop
  | .i64 v, .i64 => rb.readReg64 (.gpr idx) = v
  | .i32 v, .i32 => rb.readReg64 (.gpr idx) = v.zeroExtend 64
  | _, _ => False

theorem valMatchesReg_congr {rb1 rb2 : MachineRegs} {idx : BitVec 5} {v : Val} {ty : Ty}
    (hr : rb1.readReg64 (.gpr idx) = rb2.readReg64 (.gpr idx)) :
    valMatchesReg rb1 idx v ty ↔ valMatchesReg rb2 idx v ty := by
  cases v <;> cases ty <;> simp [valMatchesReg, hr]

/-- Invariant linking lifter state `st`, runtime De Bruijn environment `env`, and `MachineRegs` `rb`. -/
structure StateRel (st : LeafLiftState) (env : List Val) (rb : MachineRegs) : Prop where
  depth : st.gpr.HasDepth 5
  len_eq : env.length = st.nextId
  regs_ok : ∀ (idx : BitVec 5) (id : Nat) (ty : Ty),
    idx.toNat < 31 →
    st.gpr.get idx.toNat = some (id, ty) →
    id < st.nextId ∧ valMatchesReg rb idx (envGet env (toDeBruijn st.nextId id)) ty
  flags_ok : ∀ (fid : Nat),
    st.flags = some fid →
    fid < st.nextId ∧ envGet env (toDeBruijn st.nextId fid) = .flags rb.pstate

theorem envGet_cons_succ (v : Val) (env : List Val) (n id : Nat) (h : id < n) :
    envGet (v :: env) (toDeBruijn (n + 1) id) = envGet env (toDeBruijn n id) := by
  have heq : toDeBruijn (n + 1) id = toDeBruijn n id + 1 := by unfold toDeBruijn; omega
  rw [heq]

theorem envGet_cons_zero (v : Val) (env : List Val) (n : Nat) :
    envGet (v :: env) (toDeBruijn (n + 1) n) = v := by
  have heq : toDeBruijn (n + 1) n = 0 := by unfold toDeBruijn; omega
  rw [heq]

theorem stateRel_push_val {st : LeafLiftState} {env : List Val} {rb : MachineRegs}
    (hrel : StateRel st env rb) (v : Val) (op : Op) :
    StateRel (st.pushOp op).2 (v :: env) rb := by
  refine ⟨hrel.depth, by simp [LeafLiftState.pushOp, hrel.len_eq], ?_, ?_⟩
  · intro idx id ty hidx hget
    obtain ⟨hlt, hval⟩ := hrel.regs_ok idx id ty hidx hget
    refine ⟨by dsimp [LeafLiftState.pushOp]; omega, ?_⟩
    dsimp only [LeafLiftState.pushOp]
    rw [envGet_cons_succ v env st.nextId id hlt]
    exact hval
  · intro fid hfl
    obtain ⟨hlt, hval⟩ := hrel.flags_ok fid hfl
    refine ⟨by dsimp [LeafLiftState.pushOp]; omega, ?_⟩
    dsimp only [LeafLiftState.pushOp]
    rw [envGet_cons_succ v env st.nextId fid hlt]
    exact hval

theorem stateRel_setFlags {st : LeafLiftState} {env : List Val} {rb : MachineRegs}
    (hrel : StateRel st env rb) {fid : Nat} {ps : PState}
    (hlt : fid < st.nextId)
    (heq : envGet env (toDeBruijn st.nextId fid) = .flags ps) :
    StateRel { st with flags := some fid } env (rb.setPState ps) := by
  refine ⟨hrel.depth, hrel.len_eq, ?_, ?_⟩
  · intro idx id ty hidx hget
    obtain ⟨hid, hval⟩ := hrel.regs_ok idx id ty hidx hget
    exact ⟨hid, (valMatchesReg_congr (rb1 := rb.setPState ps) (rb2 := rb) (by cases idx; rfl)).mpr hval⟩
  · intro fid' hfl
    simp only [Option.some.injEq] at hfl; subst hfl
    exact ⟨hlt, heq⟩

/-! ## GPR Write & Callee-Saved Preservation -/

@[elab_as_elim]
theorem fin32_elim {P : BitVec 5 → Prop}
    (h0  : P 0#5)  (h1  : P 1#5)  (h2  : P 2#5)  (h3  : P 3#5)
    (h4  : P 4#5)  (h5  : P 5#5)  (h6  : P 6#5)  (h7  : P 7#5)
    (h8  : P 8#5)  (h9  : P 9#5)  (h10 : P 10#5) (h11 : P 11#5)
    (h12 : P 12#5) (h13 : P 13#5) (h14 : P 14#5) (h15 : P 15#5)
    (h16 : P 16#5) (h17 : P 17#5) (h18 : P 18#5) (h19 : P 19#5)
    (h20 : P 20#5) (h21 : P 21#5) (h22 : P 22#5) (h23 : P 23#5)
    (h24 : P 24#5) (h25 : P 25#5) (h26 : P 26#5) (h27 : P 27#5)
    (h28 : P 28#5) (h29 : P 29#5) (h30 : P 30#5) (h31 : P 31#5)
    (idx : BitVec 5) : P idx := by
  rcases idx with ⟨⟨n, hn⟩⟩
  match n with
  | 0  => exact h0  | 1  => exact h1  | 2  => exact h2  | 3  => exact h3
  | 4  => exact h4  | 5  => exact h5  | 6  => exact h6  | 7  => exact h7
  | 8  => exact h8  | 9  => exact h9  | 10 => exact h10 | 11 => exact h11
  | 12 => exact h12 | 13 => exact h13 | 14 => exact h14 | 15 => exact h15
  | 16 => exact h16 | 17 => exact h17 | 18 => exact h18 | 19 => exact h19
  | 20 => exact h20 | 21 => exact h21 | 22 => exact h22 | 23 => exact h23
  | 24 => exact h24 | 25 => exact h25 | 26 => exact h26 | 27 => exact h27
  | 28 => exact h28 | 29 => exact h29 | 30 => exact h30 | 31 => exact h31
  | _ + 32 => omega

theorem readGpr_writeGpr_same (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64)
    (h31 : idx.toNat < 31) :
    (rb.writeGpr idx val).readGpr idx = val := by
  cases idx using fin32_elim <;> first | rfl | (exfalso; revert h31; decide)

theorem readGpr_writeGpr_ne (rb : MachineRegs) (i j : BitVec 5) (val : BitVec 64)
    (hne : i ≠ j) :
    (rb.writeGpr i val).readGpr j = rb.readGpr j := by
  cases i using fin32_elim <;> cases j using fin32_elim <;>
    first | rfl | exact absurd rfl hne

theorem writeGpr_pstate (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64) :
    (rb.writeGpr idx val).pstate = rb.pstate := by
  cases idx using fin32_elim <;> rfl

theorem writeGpr_preserves_abiLoop (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64)
    (h18 : idx.toNat ≤ 18) :
    AbiLoopPreserved rb (rb.writeGpr idx val) := by
  cases idx using fin32_elim <;>
    first | exact ⟨⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
                    rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩, rfl⟩
          | (exfalso; revert h18; decide)

theorem setPState_preserves_abiLoop (rb : MachineRegs) (ps : PState) :
    AbiLoopPreserved rb (rb.setPState ps) :=
  ⟨⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
    rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩, rfl⟩

theorem stateRel_writeReg_64 {st st' : LeafLiftState} {env : List Val} {rb : MachineRegs}
    {rd : Reg} {id : Nat} {v : BitVec 64}
    (hrel : StateRel st env rb)
    (hw : st.writeReg rd id .i64 = some st')
    (hlt : id < st.nextId)
    (hval : envGet env (toDeBruijn st.nextId id) = .i64 v) :
    StateRel st' env (rb.writeReg64 rd v) ∧ AbiLoopPreserved rb (rb.writeReg64 rd v) := by
  cases rd with
  | sp => simp [LeafLiftState.writeReg] at hw
  | xzr =>
    simp only [LeafLiftState.writeReg, Option.some.injEq] at hw; subst hw
    exact ⟨hrel, AbiLoopPreserved.refl rb⟩
  | gpr idx =>
    unfold LeafLiftState.writeReg at hw
    by_cases h18 : idx.toNat ≤ 18
    · simp only [h18, decide_true, ↓reduceIte, Option.some.injEq] at hw; subst hw
      have h31 : idx.toNat < 31 := by omega
      refine ⟨⟨RegTree.hasDepth_set _ _ hrel.depth, hrel.len_eq, ?_, ?_⟩,
        writeGpr_preserves_abiLoop rb idx v h18⟩
      · intro j id' ty hj hget
        by_cases hjeq : j = idx
        · subst hjeq; rw [RegTree.get_set_same_aux] at hget
          simp only [Option.some.injEq, Prod.mk.injEq] at hget; rcases hget with ⟨rfl, rfl⟩
          refine ⟨hlt, ?_⟩; rw [hval]; exact readGpr_writeGpr_same rb j v h31
        · have hne : idx.toNat ≠ j.toNat := fun heq => hjeq (BitVec.eq_of_toNat_eq heq.symm)
          rw [RegTree.get_set_ne (d := 5) _ hrel.depth (by omega) (by omega) hne] at hget
          obtain ⟨hid', hvm⟩ := hrel.regs_ok j id' ty hj hget
          exact ⟨hid', (valMatchesReg_congr (readGpr_writeGpr_ne rb idx j v (fun h => hjeq h.symm))).mpr hvm⟩
      · intro fid hfl
        obtain ⟨hfid, hfeq⟩ := hrel.flags_ok fid hfl
        exact ⟨hfid, by simpa [MachineRegs.writeReg64, writeGpr_pstate] using hfeq⟩
    · simp only [h18, decide_false, Bool.false_eq_true, ↓reduceIte, reduceCtorEq] at hw

theorem stateRel_writeReg_32 {st st' : LeafLiftState} {env : List Val} {rb : MachineRegs}
    {rd : Reg} {id : Nat} {v : BitVec 32}
    (hrel : StateRel st env rb)
    (hw : st.writeReg rd id .i32 = some st')
    (hlt : id < st.nextId)
    (hval : envGet env (toDeBruijn st.nextId id) = .i32 v) :
    StateRel st' env (rb.writeReg32 rd v) ∧ AbiLoopPreserved rb (rb.writeReg32 rd v) := by
  cases rd with
  | sp => simp [LeafLiftState.writeReg] at hw
  | xzr =>
    simp only [LeafLiftState.writeReg, Option.some.injEq] at hw; subst hw
    exact ⟨hrel, AbiLoopPreserved.refl rb⟩
  | gpr idx =>
    unfold LeafLiftState.writeReg at hw
    by_cases h18 : idx.toNat ≤ 18
    · simp only [h18, decide_true, ↓reduceIte, Option.some.injEq] at hw; subst hw
      have h31 : idx.toNat < 31 := by omega
      refine ⟨⟨RegTree.hasDepth_set _ _ hrel.depth, hrel.len_eq, ?_, ?_⟩,
        writeGpr_preserves_abiLoop rb idx (v.zeroExtend 64) h18⟩
      · intro j id' ty hj hget
        by_cases hjeq : j = idx
        · subst hjeq; rw [RegTree.get_set_same_aux] at hget
          simp only [Option.some.injEq, Prod.mk.injEq] at hget; rcases hget with ⟨rfl, rfl⟩
          refine ⟨hlt, ?_⟩; rw [hval]; exact readGpr_writeGpr_same rb j (v.zeroExtend 64) h31
        · have hne : idx.toNat ≠ j.toNat := fun heq => hjeq (BitVec.eq_of_toNat_eq heq.symm)
          rw [RegTree.get_set_ne (d := 5) _ hrel.depth (by omega) (by omega) hne] at hget
          obtain ⟨hid', hvm⟩ := hrel.regs_ok j id' ty hj hget
          exact ⟨hid', (valMatchesReg_congr
            (readGpr_writeGpr_ne rb idx j (v.zeroExtend 64) (fun h => hjeq h.symm))).mpr hvm⟩
      · intro fid hfl
        obtain ⟨hfid, hfeq⟩ := hrel.flags_ok fid hfl
        exact ⟨hfid, by simpa [MachineRegs.writeReg32, MachineRegs.writeReg64, writeGpr_pstate] using hfeq⟩
    · simp only [h18, decide_false, Bool.false_eq_true, ↓reduceIte, reduceCtorEq] at hw

/-! ## Compositional Pure Micro-Step Relation (`PureRun`) -/

/-- `PureRun st st' rb Q`: `st'` extends `st` by pure ops `delta` (`st'.revOps = delta ++ st.revOps`),
    preserving `StateRel` and all prior SSA values while establishing `Q env'`. -/
structure PureRun (st st' : LeafLiftState) (rb : MachineRegs) (Q : List Val → Prop) where
  delta : List Op
  revOps_eq : st'.revOps = delta ++ st.revOps
  nextId_le : st.nextId ≤ st'.nextId
  run : ∀ (env : List Val) (P : SepProp) (rest : List Op) (k : List Val → SepProp → Prop),
    StateRel st env rb →
    wpOps emptyCalleeEnv emptyAllocaBase (delta.reverse ++ rest) env P k →
    ∃ env', StateRel st' env' rb ∧
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
      Q env' ∧
      wpOps emptyCalleeEnv emptyAllocaBase rest env' P k

def PureRun.refl (st : LeafLiftState) (rb : MachineRegs) : PureRun st st rb (fun _ => True) :=
  ⟨[], rfl, Nat.le_refl _, fun env _ _ _ hrel hwp => ⟨env, hrel, fun _ _ => rfl, trivial, hwp⟩⟩

def PureRun.map {st st' : LeafLiftState} {rb : MachineRegs} {Q1 Q2 : List Val → Prop}
    (h : PureRun st st' rb Q1) (f : ∀ env', Q1 env' → Q2 env') : PureRun st st' rb Q2 :=
  ⟨h.delta, h.revOps_eq, h.nextId_le, fun env P rest k hrel hwp =>
    let ⟨env', hrel', hpres, hq1, hk⟩ := h.run env P rest k hrel hwp
    ⟨env', hrel', hpres, f env' hq1, hk⟩⟩

def PureRun.bind {st1 st2 st3 : LeafLiftState} {rb : MachineRegs}
    {Q1 Q2 : List Val → Prop}
    (h1 : PureRun st1 st2 rb Q1) (h2 : PureRun st2 st3 rb Q2) :
    PureRun st1 st3 rb (fun env3 =>
      (∃ env2, Q1 env2 ∧
        (∀ id, id < st2.nextId →
          envGet env3 (toDeBruijn st3.nextId id) = envGet env2 (toDeBruijn st2.nextId id))) ∧
      Q2 env3) where
  delta := h2.delta ++ h1.delta
  revOps_eq := by rw [h2.revOps_eq, h1.revOps_eq, List.append_assoc]
  nextId_le := Nat.le_trans h1.nextId_le h2.nextId_le
  run := fun env P rest k hrel1 hwp => by
    rw [List.reverse_append, List.append_assoc] at hwp
    obtain ⟨env2, hrel2, hpres1, hq1, hwp2⟩ := h1.run env P (h2.delta.reverse ++ rest) k hrel1 hwp
    obtain ⟨env3, hrel3, hpres2, hq2, hk⟩ := h2.run env2 P rest k hrel2 hwp2
    refine ⟨env3, hrel3, fun id hid => ?_, ⟨⟨env2, hq1, hpres2⟩, hq2⟩, hk⟩
    rw [hpres2 id (Nat.lt_of_lt_of_le hid h1.nextId_le), hpres1 id hid]

def readReg64_run {st st' : LeafLiftState} {rb : MachineRegs} {r : Reg} {id : Nat}
    (hr : st.readReg64 r = some (id, st')) :
    PureRun st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i64 (rb.readReg64 r)) := by
  cases r with
  | sp => simp [LeafLiftState.readReg64] at hr
  | xzr =>
    simp only [LeafLiftState.readReg64, Option.some.injEq] at hr
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj hr
    refine ⟨[.pure (.const64 0#64) []], rfl, by dsimp [LeafLiftState.pushOp]; omega, ?_⟩
    intro env P rest k hrel hwp
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
    have hwp' := wpOps_pure_inv hwp
    dsimp only [evalPureOp] at hwp'
    refine ⟨.i64 0#64 :: env, stateRel_push_val hrel _ _,
      fun i hi => envGet_cons_succ _ env st.nextId i hi,
      ⟨by dsimp [LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
    exact envGet_cons_zero (.i64 0#64) env st.nextId
  | gpr idx =>
    unfold LeafLiftState.readReg64 at hr
    by_cases h31 : idx.toNat < 31
    · simp only [h31, decide_true, ↓reduceIte] at hr
      cases hget : st.gpr.get idx.toNat with
      | none => simp [hget] at hr
      | some p =>
        rcases p with ⟨rid, ty⟩
        cases ty with
        | i64 =>
          simp only [hget, Option.some.injEq] at hr
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hr
          refine ⟨[], rfl, Nat.le_refl _, ?_⟩
          intro env P rest k hrel hwp
          obtain ⟨hlt, hvm⟩ := hrel.regs_ok idx rid .i64 h31 hget
          cases hv : envGet env (toDeBruijn st.nextId rid) with
          | i64 val =>
            rw [hv] at hvm; simp only [valMatchesReg] at hvm
            exact ⟨env, hrel, fun _ _ => rfl, ⟨hlt, by rw [hv, hvm]⟩, hwp⟩
          | i32 _ | v128 _ | flags _ => rw [hv] at hvm; cases hvm
        | i32 =>
          simp only [hget, Option.some.injEq] at hr
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hr
          refine ⟨[.pure .zext32to64 [toDeBruijn st.nextId rid]], rfl,
            by dsimp [LeafLiftState.pushOp]; omega, ?_⟩
          intro env P rest k hrel hwp
          obtain ⟨hlt, hvm⟩ := hrel.regs_ok idx rid .i32 h31 hget
          cases hv : envGet env (toDeBruijn st.nextId rid) with
          | i32 val =>
            rw [hv] at hvm; simp only [valMatchesReg] at hvm
            dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
            have hwp' := wpOps_pure_inv hwp
            dsimp only [evalPureOp, envGetList] at hwp'
            rw [hv] at hwp'
            dsimp only [Val.as32] at hwp'
            refine ⟨.i64 (val.zeroExtend 64) :: env, stateRel_push_val hrel _ _,
              fun i hi => envGet_cons_succ _ env st.nextId i hi,
              ⟨by dsimp [LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
            dsimp only [LeafLiftState.pushOp]
            rw [envGet_cons_zero, hvm]
          | i64 _ | v128 _ | flags _ => rw [hv] at hvm; cases hvm
        | v128 | flags => simp [hget] at hr
    · simp only [h31, decide_false, Bool.false_eq_true, ↓reduceIte, reduceCtorEq] at hr

def readReg32_run {st st' : LeafLiftState} {rb : MachineRegs} {r : Reg} {id : Nat}
    (hr : st.readReg32 r = some (id, st')) :
    PureRun st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i32 (rb.readReg32 r)) := by
  cases r with
  | sp => simp [LeafLiftState.readReg32] at hr
  | xzr =>
    simp only [LeafLiftState.readReg32, Option.some.injEq] at hr
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj hr
    refine ⟨[.pure (.const32 0#32) []], rfl, by dsimp [LeafLiftState.pushOp]; omega, ?_⟩
    intro env P rest k hrel hwp
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
    have hwp' := wpOps_pure_inv hwp
    dsimp only [evalPureOp] at hwp'
    refine ⟨.i32 0#32 :: env, stateRel_push_val hrel _ _,
      fun i hi => envGet_cons_succ _ env st.nextId i hi,
      ⟨by dsimp [LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
    exact envGet_cons_zero (.i32 0#32) env st.nextId
  | gpr idx =>
    unfold LeafLiftState.readReg32 at hr
    by_cases h31 : idx.toNat < 31
    · simp only [h31, decide_true, ↓reduceIte] at hr
      cases hget : st.gpr.get idx.toNat with
      | none => simp [hget] at hr
      | some p =>
        rcases p with ⟨rid, ty⟩
        cases ty with
        | i32 =>
          simp only [hget, Option.some.injEq] at hr
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hr
          refine ⟨[], rfl, Nat.le_refl _, ?_⟩
          intro env P rest k hrel hwp
          obtain ⟨hlt, hvm⟩ := hrel.regs_ok idx rid .i32 h31 hget
          cases hv : envGet env (toDeBruijn st.nextId rid) with
          | i32 val =>
            rw [hv] at hvm; simp only [valMatchesReg] at hvm
            have htr : rb.readReg32 (.gpr idx) = val := by
              simp [MachineRegs.readReg32, hvm]
            exact ⟨env, hrel, fun _ _ => rfl, ⟨hlt, by rw [hv, htr]⟩, hwp⟩
          | i64 _ | v128 _ | flags _ => rw [hv] at hvm; cases hvm
        | i64 =>
          simp only [hget, Option.some.injEq] at hr
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hr
          refine ⟨[.pure .trunc64to32 [toDeBruijn st.nextId rid]], rfl,
            by dsimp [LeafLiftState.pushOp]; omega, ?_⟩
          intro env P rest k hrel hwp
          obtain ⟨hlt, hvm⟩ := hrel.regs_ok idx rid .i64 h31 hget
          cases hv : envGet env (toDeBruijn st.nextId rid) with
          | i64 val =>
            rw [hv] at hvm; simp only [valMatchesReg] at hvm
            dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
            have hwp' := wpOps_pure_inv hwp
            dsimp only [evalPureOp, envGetList] at hwp'
            rw [hv] at hwp'
            dsimp only [Val.as64] at hwp'
            refine ⟨.i32 (val.truncate 32) :: env, stateRel_push_val hrel _ _,
              fun i hi => envGet_cons_succ _ env st.nextId i hi,
              ⟨by dsimp [LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
            dsimp only [LeafLiftState.pushOp]
            rw [envGet_cons_zero]
            simp [MachineRegs.readReg32, hvm]
          | i32 _ | v128 _ | flags _ => rw [hv] at hvm; cases hvm
        | v128 | flags => simp [hget] at hr
    · simp only [h31, decide_false, Bool.false_eq_true, ↓reduceIte, reduceCtorEq] at hr

def emit0_run (st : LeafLiftState) (rb : MachineRegs) (op : PureOp) :
    PureRun st (st.emit0 op).2 rb (fun env' =>
      (st.emit0 op).1 < (st.emit0 op).2.nextId ∧
      envGet env' (toDeBruijn (st.emit0 op).2.nextId (st.emit0 op).1) =
        evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase op []) := by
  refine ⟨[.pure op []], rfl, by dsimp [LeafLiftState.emit0, LeafLiftState.pushOp]; omega, ?_⟩
  intro env P rest k hrel hwp
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
  have hwp' := wpOps_pure_inv hwp
  dsimp only [envGetList] at hwp'
  refine ⟨_ :: env, stateRel_push_val hrel _ _,
    fun i hi => envGet_cons_succ _ env st.nextId i hi,
    ⟨by dsimp [LeafLiftState.emit0, LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
  exact envGet_cons_zero _ env st.nextId

def emit1_run (st : LeafLiftState) (rb : MachineRegs) (op : PureOp) (a : Nat) :
    PureRun st (st.emit1 op a).2 rb (fun env' =>
      (st.emit1 op a).1 < (st.emit1 op a).2.nextId ∧
      ∀ va, (a < st.nextId → envGet env' (toDeBruijn (st.emit1 op a).2.nextId a) = va) →
        a < st.nextId →
        envGet env' (toDeBruijn (st.emit1 op a).2.nextId (st.emit1 op a).1) =
          evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase op [va]) := by
  refine ⟨[.pure op [toDeBruijn st.nextId a]], rfl,
    by dsimp [LeafLiftState.emit1, LeafLiftState.pushOp]; omega, ?_⟩
  intro env P rest k hrel hwp
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
  have hwp' := wpOps_pure_inv hwp
  dsimp only [envGetList] at hwp'
  refine ⟨_ :: env, stateRel_push_val hrel _ _,
    fun i hi => envGet_cons_succ _ env st.nextId i hi,
    ⟨by dsimp [LeafLiftState.emit1, LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
  intro va hva ha
  dsimp only [LeafLiftState.emit1, LeafLiftState.pushOp] at hva ⊢
  rw [envGet_cons_succ _ env st.nextId a ha] at hva
  rw [envGet_cons_zero, hva ha]

def emit2_run (st : LeafLiftState) (rb : MachineRegs) (op : PureOp) (a b : Nat) :
    PureRun st (st.emit2 op a b).2 rb (fun env' =>
      (st.emit2 op a b).1 < (st.emit2 op a b).2.nextId ∧
      ∀ va vb,
        (a < st.nextId → envGet env' (toDeBruijn (st.emit2 op a b).2.nextId a) = va) →
        (b < st.nextId → envGet env' (toDeBruijn (st.emit2 op a b).2.nextId b) = vb) →
        a < st.nextId → b < st.nextId →
        envGet env' (toDeBruijn (st.emit2 op a b).2.nextId (st.emit2 op a b).1) =
          evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase op [va, vb]) := by
  refine ⟨[.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b]], rfl,
    by dsimp [LeafLiftState.emit2, LeafLiftState.pushOp]; omega, ?_⟩
  intro env P rest k hrel hwp
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
  have hwp' := wpOps_pure_inv hwp
  dsimp only [envGetList] at hwp'
  refine ⟨_ :: env, stateRel_push_val hrel _ _,
    fun i hi => envGet_cons_succ _ env st.nextId i hi,
    ⟨by dsimp [LeafLiftState.emit2, LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
  intro va vb hva hvb ha hb
  dsimp only [LeafLiftState.emit2, LeafLiftState.pushOp] at hva hvb ⊢
  rw [envGet_cons_succ _ env st.nextId a ha] at hva
  rw [envGet_cons_succ _ env st.nextId b hb] at hvb
  rw [envGet_cons_zero, hva ha, hvb hb]

def emit3_run (st : LeafLiftState) (rb : MachineRegs) (op : PureOp) (a b c : Nat) :
    PureRun st (st.emit3 op a b c).2 rb (fun env' =>
      (st.emit3 op a b c).1 < (st.emit3 op a b c).2.nextId ∧
      ∀ va vb vc,
        (a < st.nextId → envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId a) = va) →
        (b < st.nextId → envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId b) = vb) →
        (c < st.nextId → envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId c) = vc) →
        a < st.nextId → b < st.nextId → c < st.nextId →
        envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId (st.emit3 op a b c).1) =
          evalPureOp emptyCalleeEnv.symAddr emptyAllocaBase op [va, vb, vc]) := by
  refine ⟨[.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b, toDeBruijn st.nextId c]], rfl,
    by dsimp [LeafLiftState.emit3, LeafLiftState.pushOp]; omega, ?_⟩
  intro env P rest k hrel hwp
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
  have hwp' := wpOps_pure_inv hwp
  dsimp only [envGetList] at hwp'
  refine ⟨_ :: env, stateRel_push_val hrel _ _,
    fun i hi => envGet_cons_succ _ env st.nextId i hi,
    ⟨by dsimp [LeafLiftState.emit3, LeafLiftState.pushOp]; omega, ?_⟩, hwp'⟩
  intro va vb vc hva hvb hvc ha hb hc
  dsimp only [LeafLiftState.emit3, LeafLiftState.pushOp] at hva hvb hvc ⊢
  rw [envGet_cons_succ _ env st.nextId a ha] at hva
  rw [envGet_cons_succ _ env st.nextId b hb] at hvb
  rw [envGet_cons_succ _ env st.nextId c hc] at hvc
  rw [envGet_cons_zero, hva ha, hvb hb, hvc hc]

/-! ## `liftShiftImm` & `liftAddrMode` Soundness -/

private theorem setWidth32_setWidth64_eq (x : BitVec 32) :
    (x.setWidth 64).setWidth 32 = x := by
  rw [BitVec.setWidth_setWidth_of_le x (by decide : 32 ≤ 64), BitVec.setWidth_eq]

def liftShiftImm_run {st st' : LeafLiftState} {rb : MachineRegs}
    {w : RegWidth} {sh : ShiftType} {amt v out : Nat}
    (h : liftShiftImm st w sh amt v = some (out, st')) :
    PureRun st st' rb (fun env' =>
      ∀ raw : BitVec 64,
        v < st.nextId →
        (match w with
         | .W64 => envGet env' (toDeBruijn st'.nextId v) = .i64 raw
         | .W32 => envGet env' (toDeBruijn st'.nextId v) = .i32 (raw.truncate 32)) →
        out < st'.nextId ∧
        match w with
        | .W64 => envGet env' (toDeBruijn st'.nextId out) = .i64 (Arm64.shiftVal .W64 raw sh amt)
        | .W32 => envGet env' (toDeBruijn st'.nextId out) =
            .i32 ((Arm64.shiftVal .W32 ((raw.truncate 32).zeroExtend 64) sh amt).truncate 32)) := by
  unfold liftShiftImm at h
  by_cases hamt : (amt == 0) = true
  · simp only [hamt, ↓reduceIte, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    have ha0 : amt = 0 := beq_iff_eq.mp hamt
    subst ha0
    refine ⟨[], rfl, Nat.le_refl _, fun env P rest k hrel hwp =>
      ⟨env, hrel, fun _ _ => rfl, ?_, hwp⟩⟩
    intro raw hv hget
    cases w <;> cases sh <;>
      simp [Arm64.shiftVal, hv, hget]
  · have hamtf : (amt == 0) = false := Bool.eq_false_iff.mpr hamt
    simp only [hamtf, Bool.false_eq_true, ↓reduceIte] at h
    cases w <;> cases sh <;> simp only [Option.some.injEq, reduceCtorEq] at h
    all_goals
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      refine (emit1_run st rb _ v).map fun env' ⟨hout, hval⟩ raw hv hget => ?_
      refine ⟨hout, ?_⟩
      have h1 := hval _ (fun _ => hget) hv
      dsimp only [LeafLiftState.emit1, LeafLiftState.pushOp] at h1
      simp only [evalPureOp, Val.as64, Val.as32, Arm64.shiftVal, Arm64.shift32, Arm64.shift64,
        BitVec.truncate_eq_setWidth, setWidth32_setWidth64_eq] at h1 ⊢
      exact h1

def liftAddrMode_run {st st' : LeafLiftState} {rb : MachineRegs}
    {addr : AddrMode} {addrId : Nat} {wb? : Option (Reg × Nat)}
    (h : liftAddrMode st addr = some (addrId, wb?, st')) :
    PLift (checkAddrSPAlignedPure rb addr = true) ×
    PureRun st st' rb (fun env' =>
      addrId < st'.nextId ∧
      envGet env' (toDeBruijn st'.nextId addrId) = .i64 (evalAddrModePure rb addr).1 ∧
      match wb?, (evalAddrModePure rb addr).2 with
      | none, none => True
      | some (r1, id1), some (r2, v2) =>
          r1 = r2 ∧ id1 < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id1) = .i64 v2
      | _, _ => False) := by
  cases addr with
  | RegOffset _ _ _ _ => simp [liftAddrMode] at h
  | Offset rn imm =>
    unfold liftAddrMode at h
    cases hr : st.readReg64 rn with
    | none => simp [hr] at h
    | some p =>
      rcases p with ⟨baseId, st1⟩
      have hrn_ne_sp : rn ≠ .sp := by intro hs; subst hs; simp [LeafLiftState.readReg64] at hr
      have hsp : checkAddrSPAlignedPure rb (.Offset rn imm) = true := by
        cases rn <;> simp_all [checkAddrSPAlignedPure, checkRegSPAlignedPure, AddrMode.baseReg]
      refine ⟨⟨hsp⟩, ?_⟩
      simp only [hr, bind, Option.bind] at h
      have h1 := readReg64_run (rb := rb) hr
      by_cases himm : (imm == 0#64) = true
      · simp only [himm, ↓reduceIte, Option.some.injEq] at h
        obtain ⟨rfl, rfl, rfl⟩ := by simpa using h
        have hi0 : imm = 0#64 := beq_iff_eq.mp himm
        subst hi0
        refine ⟨h1.delta, h1.revOps_eq, h1.nextId_le, fun env P rest k hrel hwp => ?_⟩
        obtain ⟨env1, hrel1, hpres1, ⟨hbid, hbval⟩, hk⟩ := h1.run env P rest k hrel hwp
        exact ⟨env1, hrel1, hpres1, ⟨hbid, by simp [evalAddrModePure, hbval], trivial⟩, hk⟩
      · have himmf : (imm == 0#64) = false := Bool.eq_false_iff.mpr himm
        simp only [himmf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h
        obtain ⟨rfl, rfl, rfl⟩ := by simpa using h
        have h2 := emit0_run st1 rb (.const64 imm)
        let st2 := (st1.emit0 (.const64 imm)).2
        let immId := (st1.emit0 (.const64 imm)).1
        have h3 := emit2_run st2 rb .add64 baseId immId
        let st3 := (st2.emit2 .add64 baseId immId).2
        refine (PureRun.bind (PureRun.bind h1 h2) h3).map fun env3
            ⟨⟨env2, ⟨⟨env1, ⟨hbid, hbval⟩, hpres12⟩, ⟨hiid, hival⟩⟩, hpres23⟩, ⟨haid, haval⟩⟩ => ?_
        have hbid2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hbid h2.nextId_le
        have hb3 : envGet env3 (toDeBruijn st3.nextId baseId) = .i64 (rb.readReg64 rn) := by
          rw [hpres23 baseId hbid2, hpres12 baseId hbid, hbval]
        have hi3 : envGet env3 (toDeBruijn st3.nextId immId) = .i64 imm := by
          rw [hpres23 immId hiid, hival]
        have hres := haval (.i64 (rb.readReg64 rn)) (.i64 imm) (fun _ => hb3) (fun _ => hi3)
          hbid2 hiid
        exact ⟨haid, by simpa [evalAddrModePure, evalPureOp] using hres, trivial⟩
  | UnscaledOffset rn imm =>
    unfold liftAddrMode at h
    cases hr : st.readReg64 rn with
    | none => simp [hr] at h
    | some p =>
      rcases p with ⟨baseId, st1⟩
      have hrn_ne_sp : rn ≠ .sp := by intro hs; subst hs; simp [LeafLiftState.readReg64] at hr
      have hsp : checkAddrSPAlignedPure rb (.UnscaledOffset rn imm) = true := by
        cases rn <;> simp_all [checkAddrSPAlignedPure, checkRegSPAlignedPure, AddrMode.baseReg]
      refine ⟨⟨hsp⟩, ?_⟩
      simp only [hr, bind, Option.bind] at h
      have h1 := readReg64_run (rb := rb) hr
      by_cases himm : (imm == 0#64) = true
      · simp only [himm, ↓reduceIte, Option.some.injEq] at h
        obtain ⟨rfl, rfl, rfl⟩ := by simpa using h
        have hi0 : imm = 0#64 := beq_iff_eq.mp himm
        subst hi0
        exact h1.map fun env1 ⟨hbid, hbval⟩ => ⟨hbid, by simp [evalAddrModePure, hbval], trivial⟩
      · have himmf : (imm == 0#64) = false := Bool.eq_false_iff.mpr himm
        simp only [himmf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h
        obtain ⟨rfl, rfl, rfl⟩ := by simpa using h
        have h2 := emit0_run st1 rb (.const64 imm)
        let st2 := (st1.emit0 (.const64 imm)).2
        let immId := (st1.emit0 (.const64 imm)).1
        have h3 := emit2_run st2 rb .add64 baseId immId
        let st3 := (st2.emit2 .add64 baseId immId).2
        refine (PureRun.bind (PureRun.bind h1 h2) h3).map fun env3
            ⟨⟨env2, ⟨⟨env1, ⟨hbid, hbval⟩, hpres12⟩, ⟨hiid, hival⟩⟩, hpres23⟩, ⟨haid, haval⟩⟩ => ?_
        have hbid2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hbid h2.nextId_le
        have hb3 : envGet env3 (toDeBruijn st3.nextId baseId) = .i64 (rb.readReg64 rn) := by
          rw [hpres23 baseId hbid2, hpres12 baseId hbid, hbval]
        have hi3 : envGet env3 (toDeBruijn st3.nextId immId) = .i64 imm := by
          rw [hpres23 immId hiid, hival]
        have hres := haval (.i64 (rb.readReg64 rn)) (.i64 imm) (fun _ => hb3) (fun _ => hi3)
          hbid2 hiid
        exact ⟨haid, by simpa [evalAddrModePure, evalPureOp] using hres, trivial⟩
  | PreIndex rn imm =>
    unfold liftAddrMode at h
    cases hr : st.readReg64 rn with
    | none => simp [hr] at h
    | some p =>
      rcases p with ⟨baseId, st1⟩
      have hrn_ne_sp : rn ≠ .sp := by intro hs; subst hs; simp [LeafLiftState.readReg64] at hr
      have hsp : checkAddrSPAlignedPure rb (.PreIndex rn imm) = true := by
        cases rn <;> simp_all [checkAddrSPAlignedPure, checkRegSPAlignedPure, AddrMode.baseReg]
      refine ⟨⟨hsp⟩, ?_⟩
      simp only [hr, bind, Option.bind, Option.some.injEq] at h
      obtain ⟨rfl, rfl, rfl⟩ := by simpa using h
      have h1 := readReg64_run (rb := rb) hr
      have h2 := emit0_run st1 rb (.const64 imm)
      let st2 := (st1.emit0 (.const64 imm)).2
      let immId := (st1.emit0 (.const64 imm)).1
      have h3 := emit2_run st2 rb .add64 baseId immId
      let st3 := (st2.emit2 .add64 baseId immId).2
      refine (PureRun.bind (PureRun.bind h1 h2) h3).map fun env3
          ⟨⟨env2, ⟨⟨env1, ⟨hbid, hbval⟩, hpres12⟩, ⟨hiid, hival⟩⟩, hpres23⟩, ⟨haid, haval⟩⟩ => ?_
      have hbid2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hbid h2.nextId_le
      have hb3 : envGet env3 (toDeBruijn st3.nextId baseId) = .i64 (rb.readReg64 rn) := by
        rw [hpres23 baseId hbid2, hpres12 baseId hbid, hbval]
      have hi3 : envGet env3 (toDeBruijn st3.nextId immId) = .i64 imm := by
        rw [hpres23 immId hiid, hival]
      have hres := haval (.i64 (rb.readReg64 rn)) (.i64 imm) (fun _ => hb3) (fun _ => hi3)
        hbid2 hiid
      exact ⟨haid, by simpa [evalAddrModePure, evalPureOp] using hres,
        rfl, haid, by simpa [evalAddrModePure, evalPureOp] using hres⟩
  | PostIndex rn imm =>
    unfold liftAddrMode at h
    cases hr : st.readReg64 rn with
    | none => simp [hr] at h
    | some p =>
      rcases p with ⟨baseId, st1⟩
      have hrn_ne_sp : rn ≠ .sp := by intro hs; subst hs; simp [LeafLiftState.readReg64] at hr
      have hsp : checkAddrSPAlignedPure rb (.PostIndex rn imm) = true := by
        cases rn <;> simp_all [checkAddrSPAlignedPure, checkRegSPAlignedPure, AddrMode.baseReg]
      refine ⟨⟨hsp⟩, ?_⟩
      simp only [hr, bind, Option.bind, Option.some.injEq] at h
      obtain ⟨rfl, rfl, rfl⟩ := by simpa using h
      have h1 := readReg64_run (rb := rb) hr
      have h2 := emit0_run st1 rb (.const64 imm)
      let st2 := (st1.emit0 (.const64 imm)).2
      let immId := (st1.emit0 (.const64 imm)).1
      have h3 := emit2_run st2 rb .add64 baseId immId
      let st3 := (st2.emit2 .add64 baseId immId).2
      refine (PureRun.bind (PureRun.bind h1 h2) h3).map fun env3
          ⟨⟨env2, ⟨⟨env1, ⟨hbid, hbval⟩, hpres12⟩, ⟨hiid, hival⟩⟩, hpres23⟩, ⟨haid, haval⟩⟩ => ?_
      have hbid2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hbid h2.nextId_le
      have hb3 : envGet env3 (toDeBruijn st3.nextId baseId) = .i64 (rb.readReg64 rn) := by
        rw [hpres23 baseId hbid2, hpres12 baseId hbid, hbval]
      have hi3 : envGet env3 (toDeBruijn st3.nextId immId) = .i64 imm := by
        rw [hpres23 immId hiid, hival]
      have hres := haval (.i64 (rb.readReg64 rn)) (.i64 imm) (fun _ => hb3) (fun _ => hi3)
        hbid2 hiid
      exact ⟨Nat.lt_of_lt_of_le hbid2 h3.nextId_le, by simpa [evalAddrModePure] using hb3,
        rfl, haid, by simpa [evalAddrModePure, evalPureOp] using hres⟩

end VDec.Lift
