/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnCore

/-!
# Function-Level Composable Pure Execution Runs (`VDec.Lift.FnRun`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Contents**:
  - `FnPureRun`: composable execution relation for pure `FnLift` helpers (`emit0..emit3`,
    `materializeEntrySp`, `materialize64/32`, `readReg64/32/W`, `liftFnShiftImm`, `liftFnAddrMode`,
    `liftCallArgsAux`) under any `callees : CalleeEnv` and concrete `allocaBaseOf lay rb0.sp`.
  - Register-write, slot-write, and post-call preservation lemmas for `FnStateRel`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. `findAllocaPtr` Soundness -/

theorem findAllocaPtrStrictAux_spec {lay : FrameLayout} {sp0 : BitVec 64}
    (hpart : checkFramePartitionAux lay.frameSize 0 0 0 lay.regions = true) :
    ∀ {pre post : List FrameRegion} {curOff nextA nextS off aId : Nat} {delta : Int},
      lay.regions = pre ++ post →
      checkFramePartitionAux lay.frameSize curOff nextA nextS post = true →
      FrameLayout.findAllocaPtrStrictAux off post = some (aId, delta) →
      allocaBaseOf lay sp0 aId + BitVec.ofInt 64 delta =
        (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off := by
  intro pre post
  induction post generalizing pre with
  | nil => intro _ _ _ _ _ _ _ _ hfind; simp [FrameLayout.findAllocaPtrStrictAux] at hfind
  | cons r rest ih =>
    intro curOff nextA nextS off aId delta hregs hchk hfind
    cases r with
    | slot id sOff w =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      unfold FrameLayout.findAllocaPtrStrictAux at hfind
      exact ih (pre := pre ++ [.slot id sOff w]) (by simpa [List.append_assoc] using hregs) hchk.2 hfind
    | pad pOff sz =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      unfold FrameLayout.findAllocaPtrStrictAux at hfind
      exact ih (pre := pre ++ [.pad pOff sz]) (by simpa [List.append_assoc] using hregs) hchk.2 hfind
    | alloca id aOff sz =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨⟨hid, hoff⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      unfold FrameLayout.findAllocaPtrStrictAux at hfind
      by_cases hhit : (decide (aOff ≤ off) && decide (off < aOff + sz)) = true
      · simp only [hhit, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at hfind
        rcases hfind with ⟨rfl, rfl⟩
        simp only [Bool.and_eq_true, decide_eq_true_eq] at hhit
        have hbase := allocaBaseOf_eq_of_region (sp0 := sp0) hregs hpart
        rw [hbase, Int.ofNat_eq_natCast, BitVec.ofInt_natCast, BitVec.add_assoc, ← BitVec.ofNat_add]
        have hadd : aOff + (off - aOff) = off := by omega
        rw [hadd]
      · have hf : (decide (aOff ≤ off) && decide (off < aOff + sz)) = false :=
          Bool.eq_false_iff.mpr hhit
        simp only [hf, Bool.false_eq_true, ↓reduceIte] at hfind
        exact ih (pre := pre ++ [.alloca id aOff sz]) (by simpa [List.append_assoc] using hregs) hrest hfind

theorem findAllocaPtrAux_spec {lay : FrameLayout} {sp0 : BitVec 64}
    (hpart : checkFramePartitionAux lay.frameSize 0 0 0 lay.regions = true) :
    ∀ {pre post : List FrameRegion} {curOff nextA nextS off aId : Nat} {delta : Int},
      lay.regions = pre ++ post →
      checkFramePartitionAux lay.frameSize curOff nextA nextS post = true →
      FrameLayout.findAllocaPtrAux off post = some (aId, delta) →
      allocaBaseOf lay sp0 aId + BitVec.ofInt 64 delta =
        (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off := by
  intro pre post
  induction post generalizing pre with
  | nil => intro _ _ _ _ _ _ _ _ hfind; simp [FrameLayout.findAllocaPtrAux] at hfind
  | cons r rest ih =>
    intro curOff nextA nextS off aId delta hregs hchk hfind
    cases r with
    | slot id sOff w =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      unfold FrameLayout.findAllocaPtrAux at hfind
      exact ih (pre := pre ++ [.slot id sOff w]) (by simpa [List.append_assoc] using hregs) hchk.2 hfind
    | pad pOff sz =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      unfold FrameLayout.findAllocaPtrAux at hfind
      exact ih (pre := pre ++ [.pad pOff sz]) (by simpa [List.append_assoc] using hregs) hchk.2 hfind
    | alloca id aOff sz =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨⟨hid, hoff⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      unfold FrameLayout.findAllocaPtrAux at hfind
      by_cases hhit : (decide (aOff ≤ off) && decide (off ≤ aOff + sz)) = true
      · simp only [hhit, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at hfind
        rcases hfind with ⟨rfl, rfl⟩
        simp only [Bool.and_eq_true, decide_eq_true_eq] at hhit
        have hbase := allocaBaseOf_eq_of_region (sp0 := sp0) hregs hpart
        rw [hbase, Int.ofNat_eq_natCast, BitVec.ofInt_natCast, BitVec.add_assoc, ← BitVec.ofNat_add]
        have hadd : aOff + (off - aOff) = off := by omega
        rw [hadd]
      · have hf : (decide (aOff ≤ off) && decide (off ≤ aOff + sz)) = false :=
          Bool.eq_false_iff.mpr hhit
        simp only [hf, Bool.false_eq_true, ↓reduceIte] at hfind
        exact ih (pre := pre ++ [.alloca id aOff sz]) (by simpa [List.append_assoc] using hregs) hrest hfind

theorem findAllocaPtr_addr_eq {lay : FrameLayout} {sp0 : BitVec 64} {off : Int}
    {aId : Nat} {delta : Int}
    (hvalid : lay.checkValid = true)
    (hnonneg : 0 ≤ Int.ofNat lay.frameSize + off)
    (hfind : lay.findAllocaPtr (Int.ofNat lay.frameSize + off).toNat = some (aId, delta)) :
    allocaBaseOf lay sp0 aId + BitVec.ofInt 64 delta = sp0 + BitVec.ofInt 64 off := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true] at hvalid
  have h : allocaBaseOf lay sp0 aId + BitVec.ofInt 64 delta =
      (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 (Int.ofNat lay.frameSize + off).toNat := by
    unfold FrameLayout.findAllocaPtr at hfind
    cases hstrict : FrameLayout.findAllocaPtrStrictAux (Int.ofNat lay.frameSize + off).toNat lay.regions with
    | some res =>
        simp only [hstrict, Option.some.injEq] at hfind
        subst hfind
        exact findAllocaPtrStrictAux_spec (sp0 := sp0) hvalid.2 (pre := []) rfl hvalid.2 hstrict
    | none =>
        simp only [hstrict] at hfind
        exact findAllocaPtrAux_spec (sp0 := sp0) hvalid.2 (pre := []) rfl hvalid.2 hfind
  rw [h]
  have hcast : BitVec.ofNat 64 (Int.ofNat lay.frameSize + off).toNat =
      BitVec.ofNat 64 lay.frameSize + BitVec.ofInt 64 off := by
    have hEq : ((Int.ofNat lay.frameSize + off).toNat : Int) = Int.ofNat lay.frameSize + off :=
      Int.toNat_of_nonneg hnonneg
    rw [← BitVec.ofInt_natCast, hEq, BitVec.ofInt_add, Int.ofNat_eq_natCast, BitVec.ofInt_natCast]
  rw [hcast, ← BitVec.add_assoc, BitVec.sub_add_cancel]

/-! ## 2. `FnPureRun` Composable Pure Execution Relation -/

structure FnPureRun (pl : LinkPlacement) (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (st st' : FnLiftState) (rb : MachineRegs) (Q : List Val → Prop) : Type where
  delta : List Op
  revOps_eq : st'.revOps = delta ++ st.revOps
  nextId_le : st.nextId ≤ st'.nextId
  spOff_eq : st'.spOff = st.spOff
  slots_eq : st'.slots = st.slots
  run : ∀ {atomBase : BitVec 64} (env : List Val) (P : SepProp) (rest : List Op) (k : List Val → SepProp → Prop),
    FnStateRel pl lay rb0 st env rb atomBase →
    wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ rest) env P k →
    ∃ env',
      FnStateRel pl lay rb0 st' env' rb atomBase ∧
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
      Q env' ∧
      wpOps callees (allocaBaseOf lay rb0.sp) rest env' P k

/-- Variant of `FnPureRun` whose postcondition `Q` depends on a fixed `atomBase : BitVec 64`. -/
structure FnPureRunAt (pl : LinkPlacement) (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (atomBase : BitVec 64) (st st' : FnLiftState) (rb : MachineRegs) (Q : List Val → Prop) : Type where
  delta : List Op
  revOps_eq : st'.revOps = delta ++ st.revOps
  nextId_le : st.nextId ≤ st'.nextId
  spOff_eq : st'.spOff = st.spOff
  slots_eq : st'.slots = st.slots
  run : ∀ (env : List Val) (P : SepProp) (rest : List Op) (k : List Val → SepProp → Prop),
    FnStateRel pl lay rb0 st env rb atomBase →
    wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ rest) env P k →
    ∃ env',
      FnStateRel pl lay rb0 st' env' rb atomBase ∧
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
      Q env' ∧
      wpOps callees (allocaBaseOf lay rb0.sp) rest env' P k

def FnPureRun.atBase {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {Q : List Val → Prop}
    (atomBase : BitVec 64) (pr : FnPureRun pl lay callees rb0 st st' rb Q) :
    FnPureRunAt pl lay callees rb0 atomBase st st' rb Q where
  delta := pr.delta
  revOps_eq := pr.revOps_eq
  nextId_le := pr.nextId_le
  spOff_eq := pr.spOff_eq
  slots_eq := pr.slots_eq
  run := fun env P rest k hrel hwp => pr.run env P rest k hrel hwp

def FnPureRunAt.refl {pl : LinkPlacement} (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (atomBase : BitVec 64) (st : FnLiftState) (rb : MachineRegs) :
    FnPureRunAt pl lay callees rb0 atomBase st st rb (fun _ => True) where
  delta := []
  revOps_eq := rfl
  nextId_le := Nat.le_refl _
  spOff_eq := rfl
  slots_eq := rfl
  run := fun env _ _ _ hrel hwp => ⟨env, hrel, fun _ _ => rfl, trivial, hwp⟩

def FnPureRunAt.map {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st st' : FnLiftState} {rb : MachineRegs} {Q1 Q2 : List Val → Prop}
    (pr : FnPureRunAt pl lay callees rb0 atomBase st st' rb Q1)
    (h : ∀ env', Q1 env' → Q2 env') :
    FnPureRunAt pl lay callees rb0 atomBase st st' rb Q2 where
  delta := pr.delta
  revOps_eq := pr.revOps_eq
  nextId_le := pr.nextId_le
  spOff_eq := pr.spOff_eq
  slots_eq := pr.slots_eq
  run := fun env P rest k hrel hwp => by
    obtain ⟨env', hrel', hpres, hq, hk⟩ := pr.run env P rest k hrel hwp
    exact ⟨env', hrel', hpres, h env' hq, hk⟩

def FnPureRunAt.bind {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st0 st1 st2 : FnLiftState} {rb : MachineRegs} {Q1 Q2 : List Val → Prop}
    (p1 : FnPureRunAt pl lay callees rb0 atomBase st0 st1 rb Q1)
    (p2 : FnPureRunAt pl lay callees rb0 atomBase st1 st2 rb Q2) :
    FnPureRunAt pl lay callees rb0 atomBase st0 st2 rb (fun env3 =>
      (∃ env2, Q1 env2 ∧
        ∀ id, id < st1.nextId →
          envGet env3 (toDeBruijn st2.nextId id) = envGet env2 (toDeBruijn st1.nextId id)) ∧
      Q2 env3) where
  delta := p2.delta ++ p1.delta
  revOps_eq := by rw [p2.revOps_eq, p1.revOps_eq, List.append_assoc]
  nextId_le := Nat.le_trans p1.nextId_le p2.nextId_le
  spOff_eq := p2.spOff_eq.trans p1.spOff_eq
  slots_eq := p2.slots_eq.trans p1.slots_eq
  run := fun env P rest k hrel hwp => by
    rw [List.reverse_append, List.append_assoc] at hwp
    obtain ⟨env1, hrel1, hpres01, hq1, hwp1⟩ := p1.run env P (p2.delta.reverse ++ rest) k hrel hwp
    obtain ⟨env2, hrel2, hpres12, hq2, hk⟩ := p2.run env1 P rest k hrel1 hwp1
    refine ⟨env2, hrel2, fun id hlt => ?_, ⟨⟨env1, hq1, hpres12⟩, hq2⟩, hk⟩
    rw [hpres12 id (Nat.lt_of_lt_of_le hlt p1.nextId_le), hpres01 id hlt]

theorem fnPureRunAt_exec {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st st' : FnLiftState} {rb : MachineRegs} {Q : List Val → Prop}
    {delta : List Op} {rest : List Op} {env : List Val} {P : SepProp}
    {k : List Val → SepProp → Prop}
    (pr : FnPureRunAt pl lay callees rb0 atomBase st st' rb Q)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ rest) env P k) :
    ∃ env',
      FnStateRel pl lay rb0 st' env' rb atomBase ∧
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
      Q env' ∧
      wpOps callees (allocaBaseOf lay rb0.sp) rest env' P k := by
  have hdeq : delta = pr.delta := List.append_cancel_right (hrev.symm.trans pr.revOps_eq)
  subst hdeq
  exact pr.run env P rest k hrel hwp

def FnPureRun.refl {pl : LinkPlacement} (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (st : FnLiftState) (rb : MachineRegs) :
    FnPureRun pl lay callees rb0 st st rb (fun _ => True) where
  delta := []
  revOps_eq := rfl
  nextId_le := Nat.le_refl _
  spOff_eq := rfl
  slots_eq := rfl
  run := fun env _ _ _ hrel hwp => ⟨env, hrel, fun _ _ => rfl, trivial, hwp⟩

def FnPureRun.map {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {Q1 Q2 : List Val → Prop}
    (pr : FnPureRun pl lay callees rb0 st st' rb Q1)
    (h : ∀ env', Q1 env' → Q2 env') :
    FnPureRun pl lay callees rb0 st st' rb Q2 where
  delta := pr.delta
  revOps_eq := pr.revOps_eq
  nextId_le := pr.nextId_le
  spOff_eq := pr.spOff_eq
  slots_eq := pr.slots_eq
  run := fun env P rest k hrel hwp => by
    obtain ⟨env', hrel', hpres, hq, hk⟩ := pr.run env P rest k hrel hwp
    exact ⟨env', hrel', hpres, h env' hq, hk⟩

def FnPureRun.bind {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st0 st1 st2 : FnLiftState} {rb : MachineRegs} {Q1 Q2 : List Val → Prop}
    (p1 : FnPureRun pl lay callees rb0 st0 st1 rb Q1)
    (p2 : FnPureRun pl lay callees rb0 st1 st2 rb Q2) :
    FnPureRun pl lay callees rb0 st0 st2 rb (fun env3 =>
      (∃ env2, Q1 env2 ∧
        ∀ id, id < st1.nextId →
          envGet env3 (toDeBruijn st2.nextId id) = envGet env2 (toDeBruijn st1.nextId id)) ∧
      Q2 env3) where
  delta := p2.delta ++ p1.delta
  revOps_eq := by rw [p2.revOps_eq, p1.revOps_eq, List.append_assoc]
  nextId_le := Nat.le_trans p1.nextId_le p2.nextId_le
  spOff_eq := p2.spOff_eq.trans p1.spOff_eq
  slots_eq := p2.slots_eq.trans p1.slots_eq
  run := fun env P rest k hrel hwp => by
    rw [List.reverse_append, List.append_assoc] at hwp
    obtain ⟨env1, hrel1, hpres01, hq1, hwp1⟩ := p1.run env P (p2.delta.reverse ++ rest) k hrel hwp
    obtain ⟨env2, hrel2, hpres12, hq2, hk⟩ := p2.run env1 P rest k hrel1 hwp1
    refine ⟨env2, hrel2, fun id hlt => ?_, ⟨⟨env1, hq1, hpres12⟩, hq2⟩, hk⟩
    rw [hpres12 id (Nat.lt_of_lt_of_le hlt p1.nextId_le), hpres01 id hlt]

theorem fnPureRun_exec {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {Q : List Val → Prop} {atomBase : BitVec 64}
    {delta : List Op} {rest : List Op} {env : List Val} {P : SepProp}
    {k : List Val → SepProp → Prop}
    (pr : FnPureRun pl lay callees rb0 st st' rb Q)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ rest) env P k) :
    ∃ env',
      FnStateRel pl lay rb0 st' env' rb atomBase ∧
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
      Q env' ∧
      wpOps callees (allocaBaseOf lay rb0.sp) rest env' P k := by
  have hdeq : delta = pr.delta := List.append_cancel_right (hrev.symm.trans pr.revOps_eq)
  subst hdeq
  exact pr.run env P rest k hrel hwp

/-! ## 3. Primitive `emit` & `materialize` `FnPureRun` Lemmas -/

theorem fnStateRel_pushOp {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) (op : Op) (v : Val) :
    FnStateRel pl lay rb0 (st.pushOp op).2 (v :: env) rb atomBase := by
  dsimp only [FnLiftState.pushOp]
  refine ⟨hrel.depth, hrel.vdepth, hrel.slots_len, by simp [hrel.len_eq], hrel.sp_bound, hrel.sp_align,
    hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved, ?_, ?_, ?_, ?_⟩
  · intro idx sv hi hget
    obtain ⟨hwf, hden⟩ := hrel.gpr_ok idx sv hi hget
    refine ⟨symValWf_mono (Nat.le_succ _) hwf,
      symValDenotes64_mono (fun id hlt => envGet_cons_succ v env st.nextId id hlt) hwf hden⟩
  · intro idx id hget
    obtain ⟨hlt, hv⟩ := hrel.vreg_ok idx id hget
    exact ⟨Nat.lt_succ_of_lt hlt, by rw [envGet_cons_succ v env st.nextId id hlt]; exact hv⟩
  · intro id sv hget
    exact symValWf_mono (Nat.le_succ _) (hrel.slots_wf id sv hget)
  · intro fid hf
    obtain ⟨hlt, hfl⟩ := hrel.flags_ok fid hf
    exact ⟨Nat.lt_succ_of_lt hlt, by rw [envGet_cons_succ v env st.nextId fid hlt]; exact hfl⟩

theorem fnStateRel_pushPairOp {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) (op : Op) (v1 v2 : Val) :
    FnStateRel pl lay rb0 (st.pushPairOp op).2 (v2 :: v1 :: env) rb atomBase := by
  have hpres : ∀ id, id < st.nextId →
      envGet (v2 :: v1 :: env) (toDeBruijn (st.nextId + 2) id) = envGet env (toDeBruijn st.nextId id) := by
    intro id hlt
    have h1 := envGet_cons_succ v2 (v1 :: env) (st.nextId + 1) id (Nat.lt_succ_of_lt hlt)
    have h2 := envGet_cons_succ v1 env st.nextId id hlt
    exact h1.trans h2
  dsimp only [FnLiftState.pushPairOp]
  refine ⟨hrel.depth, hrel.vdepth, hrel.slots_len, by simp [hrel.len_eq], hrel.sp_bound, hrel.sp_align,
    hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved, ?_, ?_, ?_, ?_⟩
  · intro idx sv hi hget
    obtain ⟨hwf, hden⟩ := hrel.gpr_ok idx sv hi hget
    exact ⟨symValWf_mono (Nat.le_add_right _ 2) hwf, symValDenotes64_mono hpres hwf hden⟩
  · intro idx id hget
    obtain ⟨hlt, hv⟩ := hrel.vreg_ok idx id hget
    exact ⟨Nat.lt_of_lt_of_le hlt (Nat.le_add_right _ 2), by rw [hpres id hlt]; exact hv⟩
  · intro id sv hget
    exact symValWf_mono (Nat.le_add_right _ 2) (hrel.slots_wf id sv hget)
  · intro fid hf
    obtain ⟨hlt, hfl⟩ := hrel.flags_ok fid hf
    exact ⟨Nat.lt_of_lt_of_le hlt (Nat.le_add_right _ 2), by rw [hpres fid hlt]; exact hfl⟩

def fnEmit0_run {pl : LinkPlacement} (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (st : FnLiftState) (rb : MachineRegs) (op : PureOp) :
    FnPureRun pl lay callees rb0 st (st.emit0 op).2 rb (fun env' =>
      (st.emit0 op).1 < (st.emit0 op).2.nextId ∧
      envGet env' (toDeBruijn (st.emit0 op).2.nextId (st.emit0 op).1) =
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) op []) where
  delta := [.pure op []]
  revOps_eq := rfl
  nextId_le := Nat.le_succ _
  spOff_eq := rfl
  slots_eq := rfl
  run := fun env P rest k hrel hwp => by
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
    have hwp' := wpOps_pure_inv hwp
    dsimp only [envGetList] at hwp'
    refine ⟨evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) op [] :: env,
      fnStateRel_pushOp hrel _ _,
      fun id hlt => envGet_cons_succ _ env st.nextId id hlt,
      ⟨Nat.lt_succ_self _, envGet_cons_zero _ env st.nextId⟩,
      hwp'⟩

def fnEmit1_run {pl : LinkPlacement} (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (st : FnLiftState) (rb : MachineRegs) (op : PureOp) (a : Nat) :
    FnPureRun pl lay callees rb0 st (st.emit1 op a).2 rb (fun env' =>
      (st.emit1 op a).1 < (st.emit1 op a).2.nextId ∧
      ∀ va,
        (a < st.nextId → envGet env' (toDeBruijn (st.emit1 op a).2.nextId a) = va) →
        a < st.nextId →
        envGet env' (toDeBruijn (st.emit1 op a).2.nextId (st.emit1 op a).1) =
          evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) op [va]) where
  delta := [.pure op [toDeBruijn st.nextId a]]
  revOps_eq := rfl
  nextId_le := Nat.le_succ _
  spOff_eq := rfl
  slots_eq := rfl
  run := fun env P rest k hrel hwp => by
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
    have hwp' := wpOps_pure_inv hwp
    dsimp only [envGetList] at hwp'
    refine ⟨_ :: env, fnStateRel_pushOp hrel _ _,
      fun id hlt => envGet_cons_succ _ env st.nextId id hlt,
      ⟨Nat.lt_succ_self _, fun va hva ha => ?_⟩, hwp'⟩
    dsimp only [FnLiftState.emit1, FnLiftState.pushOp] at hva ⊢
    rw [envGet_cons_succ _ env st.nextId a ha] at hva
    rw [envGet_cons_zero, hva ha]

def fnEmit2_run {pl : LinkPlacement} (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (st : FnLiftState) (rb : MachineRegs) (op : PureOp) (a b : Nat) :
    FnPureRun pl lay callees rb0 st (st.emit2 op a b).2 rb (fun env' =>
      (st.emit2 op a b).1 < (st.emit2 op a b).2.nextId ∧
      ∀ va vb,
        (a < st.nextId → envGet env' (toDeBruijn (st.emit2 op a b).2.nextId a) = va) →
        (b < st.nextId → envGet env' (toDeBruijn (st.emit2 op a b).2.nextId b) = vb) →
        a < st.nextId → b < st.nextId →
        envGet env' (toDeBruijn (st.emit2 op a b).2.nextId (st.emit2 op a b).1) =
          evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) op [va, vb]) where
  delta := [.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b]]
  revOps_eq := rfl
  nextId_le := Nat.le_succ _
  spOff_eq := rfl
  slots_eq := rfl
  run := fun env P rest k hrel hwp => by
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
    have hwp' := wpOps_pure_inv hwp
    dsimp only [envGetList] at hwp'
    refine ⟨_ :: env, fnStateRel_pushOp hrel _ _,
      fun id hlt => envGet_cons_succ _ env st.nextId id hlt,
      ⟨Nat.lt_succ_self _, fun va vb hva hvb ha hb => ?_⟩, hwp'⟩
    dsimp only [FnLiftState.emit2, FnLiftState.pushOp] at hva hvb ⊢
    rw [envGet_cons_succ _ env st.nextId a ha] at hva
    rw [envGet_cons_succ _ env st.nextId b hb] at hvb
    rw [envGet_cons_zero, hva ha, hvb hb]

def fnEmit3_run {pl : LinkPlacement} (lay : FrameLayout) (callees : CalleeEnv) (rb0 : MachineRegs)
    (st : FnLiftState) (rb : MachineRegs) (op : PureOp) (a b c : Nat) :
    FnPureRun pl lay callees rb0 st (st.emit3 op a b c).2 rb (fun env' =>
      (st.emit3 op a b c).1 < (st.emit3 op a b c).2.nextId ∧
      ∀ va vb vc,
        (a < st.nextId → envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId a) = va) →
        (b < st.nextId → envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId b) = vb) →
        (c < st.nextId → envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId c) = vc) →
        a < st.nextId → b < st.nextId → c < st.nextId →
        envGet env' (toDeBruijn (st.emit3 op a b c).2.nextId (st.emit3 op a b c).1) =
          evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) op [va, vb, vc]) where
  delta := [.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b, toDeBruijn st.nextId c]]
  revOps_eq := rfl
  nextId_le := Nat.le_succ _
  spOff_eq := rfl
  slots_eq := rfl
  run := fun env P rest k hrel hwp => by
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
    have hwp' := wpOps_pure_inv hwp
    dsimp only [envGetList] at hwp'
    refine ⟨_ :: env, fnStateRel_pushOp hrel _ _,
      fun id hlt => envGet_cons_succ _ env st.nextId id hlt,
      ⟨Nat.lt_succ_self _, fun va vb vc hva hvb hvc ha hb hc => ?_⟩, hwp'⟩
    dsimp only [FnLiftState.emit3, FnLiftState.pushOp] at hva hvb hvc ⊢
    rw [envGet_cons_succ _ env st.nextId a ha] at hva
    rw [envGet_cons_succ _ env st.nextId b hb] at hvb
    rw [envGet_cons_succ _ env st.nextId c hc] at hvc
    rw [envGet_cons_zero, hva ha, hvb hb, hvc hc]

noncomputable def materializeEntrySp_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {off : Int} {id : Nat}
    (hvalid : lay.checkValid = true)
    (h : materializeEntrySp lay st off = some (id, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧
      envGet env' (toDeBruijn st'.nextId id) = .i64 (rb0.sp + BitVec.ofInt 64 off)) := by
  unfold materializeEntrySp at h
  by_cases hnn : (0 ≤ Int.ofNat lay.frameSize + off)
  · simp only [decide_eq_true hnn, ↓reduceIte] at h
    cases hf : lay.findAllocaPtr (Int.ofNat lay.frameSize + off).toNat with
    | none => rw [hf] at h; cases h
    | some p =>
      rcases p with ⟨aId, delta⟩
      rw [hf] at h; simp only [Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      refine (fnEmit0_run (pl := pl) lay callees rb0 st rb (.allocaAddr aId delta)).map fun env' ⟨hlt, hget⟩ => ?_
      refine ⟨hlt, ?_⟩
      dsimp only [FnLiftState.emit0, FnLiftState.pushOp] at hget
      rw [hget]
      dsimp only [evalPureOp]
      rw [findAllocaPtr_addr_eq hvalid hnn hf]
  · simp only [decide_eq_false hnn, Bool.false_eq_true, ↓reduceIte] at h
    cases h

noncomputable def materialize64_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {sv : SymVal} {v : BitVec 64} {id : Nat}
    (hvalid : lay.checkValid = true)
    (h : materialize64 lay st sv = some (id, st'))
    (hden : ∀ (atomBase : BitVec 64) env, FnStateRel pl lay rb0 st env rb atomBase →
      symValWf st.nextId sv ∧ symValDenotes64 pl rb0 env st.nextId sv v atomBase) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i64 v) := by
  cases sv with
  | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
    simp only [materialize64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact {
      delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun {atomBase} env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        exact ⟨.i64 v :: env, fnStateRel_pushOp hrel .undef64 (.i64 v),
          fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
          ⟨Nat.lt_succ_self _, envGet_cons_zero _ env st.nextId⟩,
          wpOps_undef64_inv hwp v⟩ }
  | entrySp off =>
    have pr := materializeEntrySp_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h
    exact {
      delta := pr.delta, revOps_eq := pr.revOps_eq, nextId_le := pr.nextId_le,
      spOff_eq := pr.spOff_eq, slots_eq := pr.slots_eq,
      run := fun {atomBase} env P rest k hrel hwp => by
        obtain ⟨_, hv⟩ := hden atomBase env hrel
        obtain ⟨env', hrel', hpres, ⟨hlt, hget⟩, hk⟩ := pr.run env P rest k hrel hwp
        exact ⟨env', hrel', hpres, ⟨hlt, hv ▸ hget⟩, hk⟩ }
  | ssa sId ty =>
    cases ty with
    | v128 | flags => simp [materialize64] at h
    | i64 =>
      simp only [materialize64, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      exact {
        delta := [], revOps_eq := rfl, nextId_le := Nat.le_refl _,
        spOff_eq := rfl, slots_eq := rfl,
        run := fun {atomBase} env _ _ _ hrel hwp => by
          obtain ⟨hwf, hd⟩ := hden atomBase env hrel
          exact ⟨env, hrel, fun _ _ => rfl, ⟨hwf, hd⟩, hwp⟩ }
    | i32 =>
      simp only [materialize64, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      exact {
        delta := [.pure .zext32to64 [toDeBruijn st.nextId sId]],
        revOps_eq := rfl, nextId_le := Nat.le_succ _,
        spOff_eq := rfl, slots_eq := rfl,
        run := fun {atomBase} env P rest k hrel hwp => by
          obtain ⟨hwf, w, hget, hv⟩ := hden atomBase env hrel
          dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
          have hwp' := wpOps_pure_inv hwp
          dsimp only [envGetList] at hwp'
          rw [hget] at hwp'
          dsimp only [evalPureOp, Val.as32] at hwp'
          rw [← hv] at hwp'
          refine ⟨.i64 v :: env, fnStateRel_pushOp hrel _ _,
            fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
            ⟨Nat.lt_succ_self _, envGet_cons_zero _ env st.nextId⟩,
            hwp'⟩ }

private theorem trunc32_zext64 (w : BitVec 32) : (w.zeroExtend 64).truncate 32 = w := by
  apply BitVec.eq_of_toNat_eq
  simp

noncomputable def materialize32_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {sv : SymVal} {v : BitVec 64} {id : Nat}
    (h : materialize32 st sv = some (id, st'))
    (hden : ∀ (atomBase : BitVec 64) env, FnStateRel pl lay rb0 st env rb atomBase →
      symValWf st.nextId sv ∧ symValDenotes64 pl rb0 env st.nextId sv v atomBase) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i32 (v.truncate 32)) := by
  cases sv with
  | entrySp _ => simp [materialize32] at h
  | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
    simp only [materialize32, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    have hdb : toDeBruijn (st.nextId + 1) st.nextId = 0 := by unfold toDeBruijn; omega
    exact {
      delta := [.pure .trunc64to32 [toDeBruijn (st.nextId + 1) st.nextId], .undef64],
      revOps_eq := rfl, nextId_le := by dsimp [FnLiftState.emit1, FnLiftState.pushOp]; omega,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun {atomBase} env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        have hwp1 := wpOps_undef64_inv hwp v
        have hwp2 := wpOps_pure_inv hwp1
        dsimp only [envGetList] at hwp2
        rw [hdb] at hwp2
        dsimp only [envGet, List.getD, List.getElem?_cons_zero, Option.getD_some,
          evalPureOp, Val.as64] at hwp2
        have hrel1 := fnStateRel_pushOp hrel .undef64 (.i64 v)
        have hrel2 := fnStateRel_pushOp hrel1 (.pure .trunc64to32 [toDeBruijn (st.nextId + 1) st.nextId])
          (.i32 (v.truncate 32))
        refine ⟨.i32 (v.truncate 32) :: .i64 v :: env, hrel2, ?_,
          ⟨by dsimp [FnLiftState.emit1, FnLiftState.pushOp]; omega,
           by dsimp [FnLiftState.emit1, FnLiftState.pushOp]; exact envGet_cons_zero _ _ (st.nextId + 1)⟩,
          hwp2⟩
        intro i hlt
        dsimp only [FnLiftState.emit1, FnLiftState.pushOp]
        rw [envGet_cons_succ _ _ (st.nextId + 1) i (Nat.lt_succ_of_lt hlt)]
        exact envGet_cons_succ _ env st.nextId i hlt }
  | ssa sId ty =>
    cases ty with
    | v128 | flags => simp [materialize32] at h
    | i32 =>
      simp only [materialize32, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      exact {
        delta := [], revOps_eq := rfl, nextId_le := Nat.le_refl _,
        spOff_eq := rfl, slots_eq := rfl,
        run := fun {atomBase} env _ _ _ hrel hwp => by
          obtain ⟨hwf, w, hget, hv⟩ := hden atomBase env hrel
          have htr : v.truncate 32 = w := by rw [hv]; exact trunc32_zext64 w
          exact ⟨env, hrel, fun _ _ => rfl, ⟨hwf, htr ▸ hget⟩, hwp⟩ }
    | i64 =>
      simp only [materialize32, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      exact {
        delta := [.pure .trunc64to32 [toDeBruijn st.nextId sId]],
        revOps_eq := rfl, nextId_le := Nat.le_succ _,
        spOff_eq := rfl, slots_eq := rfl,
        run := fun {atomBase} env P rest k hrel hwp => by
          obtain ⟨hwf, hget⟩ := hden atomBase env hrel
          dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
          have hwp' := wpOps_pure_inv hwp
          dsimp only [envGetList] at hwp'
          rw [hget] at hwp'
          dsimp only [evalPureOp, Val.as64] at hwp'
          refine ⟨.i32 (v.truncate 32) :: env, fnStateRel_pushOp hrel _ _,
            fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
            ⟨Nat.lt_succ_self _, envGet_cons_zero _ env st.nextId⟩,
            hwp'⟩ }

noncomputable def fnReadReg64_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {r : Reg} {id : Nat}
    (hvalid : lay.checkValid = true)
    (h : st.readReg64 lay r = some (id, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i64 (rb.readReg64 r)) := by
  cases r with
  | xzr =>
    simp only [FnLiftState.readReg64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact (fnEmit0_run (pl := pl) lay callees rb0 st rb (.const64 0#64)).map fun _ h => h
  | sp =>
    unfold FnLiftState.readReg64 at h
    have pr := materializeEntrySp_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h
    exact {
      delta := pr.delta, revOps_eq := pr.revOps_eq, nextId_le := pr.nextId_le,
      spOff_eq := pr.spOff_eq, slots_eq := pr.slots_eq,
      run := fun env P rest k hrel hwp => by
        obtain ⟨env', hrel', hpres, ⟨hlt, hget⟩, hk⟩ := pr.run env P rest k hrel hwp
        refine ⟨env', hrel', hpres, ⟨hlt, ?_⟩, hk⟩
        dsimp only [MachineRegs.readReg64]; rw [hrel.sp_eq]; exact hget }
  | gpr idx =>
    unfold FnLiftState.readReg64 at h
    by_cases hlt : idx.toNat < 31
    · simp only [decide_eq_true hlt, ↓reduceIte] at h
      cases hg : st.gpr.get idx.toNat with
      | none => simp [hg] at h
      | some sv =>
        simp only [hg] at h
        exact materialize64_run hvalid h (fun _ env hrel => hrel.gpr_ok idx sv hlt hg)
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at h; cases h

noncomputable def fnReadReg32_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {r : Reg} {id : Nat}
    (h : st.readReg32 r = some (id, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i32 (rb.readReg32 r)) := by
  cases r with
  | xzr =>
    simp only [FnLiftState.readReg32, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact (fnEmit0_run (pl := pl) lay callees rb0 st rb (.const32 0#32)).map fun _ h => h
  | sp => simp [FnLiftState.readReg32] at h
  | gpr idx =>
    unfold FnLiftState.readReg32 at h
    by_cases hlt : idx.toNat < 31
    · simp only [decide_eq_true hlt, ↓reduceIte] at h
      cases hg : st.gpr.get idx.toNat with
      | none => simp [hg] at h
      | some sv =>
        simp only [hg] at h
        exact materialize32_run h (fun _ env hrel => hrel.gpr_ok idx sv hlt hg)
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at h; cases h

noncomputable def fnReadReg64OrUndef_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {r : Reg} {id : Nat}
    (hvalid : lay.checkValid = true)
    (h : st.readReg64OrUndef lay r = some (id, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i64 (rb.readReg64 r)) := by
  cases r with
  | xzr =>
    simp only [FnLiftState.readReg64OrUndef, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact (fnEmit0_run (pl := pl) lay callees rb0 st rb (.const64 0#64)).map fun _ h => h
  | sp =>
    unfold FnLiftState.readReg64OrUndef at h
    have pr := materializeEntrySp_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h
    exact {
      delta := pr.delta, revOps_eq := pr.revOps_eq, nextId_le := pr.nextId_le,
      spOff_eq := pr.spOff_eq, slots_eq := pr.slots_eq,
      run := fun env P rest k hrel hwp => by
        obtain ⟨env', hrel', hpres, ⟨hlt, hget⟩, hk⟩ := pr.run env P rest k hrel hwp
        refine ⟨env', hrel', hpres, ⟨hlt, ?_⟩, hk⟩
        dsimp only [MachineRegs.readReg64]; rw [hrel.sp_eq]; exact hget }
  | gpr idx =>
    unfold FnLiftState.readReg64OrUndef at h
    by_cases hlt : idx.toNat < 31
    · simp only [decide_eq_true hlt, ↓reduceIte] at h
      cases hg : st.gpr.get idx.toNat with
      | none =>
        simp only [hg, Option.some.injEq] at h
        obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        exact {
          delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
          spOff_eq := rfl, slots_eq := rfl,
          run := fun {atomBase} env _ _ _ hrel hwp => by
            dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
            exact ⟨.i64 (rb.readReg64 (.gpr idx)) :: env,
              fnStateRel_pushOp hrel .undef64 (.i64 (rb.readReg64 (.gpr idx))),
              fun i hi => envGet_cons_succ _ env st.nextId i hi,
              ⟨Nat.lt_succ_self _, envGet_cons_zero _ env st.nextId⟩,
              wpOps_undef64_inv hwp (rb.readReg64 (.gpr idx))⟩ }
      | some sv =>
        simp only [hg] at h
        exact materialize64_run hvalid h (fun _ env hrel => hrel.gpr_ok idx sv hlt hg)
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at h; cases h

noncomputable def fnReadReg32OrUndef_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {r : Reg} {id : Nat}
    (h : st.readReg32OrUndef r = some (id, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧ envGet env' (toDeBruijn st'.nextId id) = .i32 (rb.readReg32 r)) := by
  cases r with
  | xzr =>
    simp only [FnLiftState.readReg32OrUndef, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact (fnEmit0_run (pl := pl) lay callees rb0 st rb (.const32 0#32)).map fun _ h => h
  | sp => simp [FnLiftState.readReg32OrUndef] at h
  | gpr idx =>
    unfold FnLiftState.readReg32OrUndef at h
    by_cases hlt : idx.toNat < 31
    · simp only [decide_eq_true hlt, ↓reduceIte] at h
      cases hg : st.gpr.get idx.toNat with
      | none =>
        simp only [hg, Option.some.injEq] at h
        obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        have hdb : toDeBruijn (st.nextId + 1) st.nextId = 0 := by unfold toDeBruijn; omega
        exact {
          delta := [.pure .trunc64to32 [toDeBruijn (st.nextId + 1) st.nextId], .undef64],
          revOps_eq := rfl, nextId_le := by dsimp [FnLiftState.emit1, FnLiftState.pushOp]; omega,
          spOff_eq := rfl, slots_eq := rfl,
          run := fun {atomBase} env P rest k hrel hwp => by
            dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
            have hwp1 := wpOps_undef64_inv hwp (rb.readReg64 (.gpr idx))
            have hwp2 := wpOps_pure_inv hwp1
            dsimp only [envGetList] at hwp2
            rw [hdb] at hwp2
            dsimp only [envGet, evalPureOp, Val.as64] at hwp2
            have hrel1 := fnStateRel_pushOp hrel .undef64 (.i64 (rb.readReg64 (.gpr idx)))
            have hrel2 := fnStateRel_pushOp hrel1 (.pure .trunc64to32 [toDeBruijn (st.nextId + 1) st.nextId])
              (.i32 ((rb.readReg64 (.gpr idx)).truncate 32))
            refine ⟨.i32 ((rb.readReg64 (.gpr idx)).truncate 32) :: .i64 (rb.readReg64 (.gpr idx)) :: env,
              hrel2, ?_, ⟨by dsimp [FnLiftState.emit1, FnLiftState.pushOp]; omega, ?_⟩, hwp2⟩
            · intro j hj
              have h1 := envGet_cons_succ (.i32 ((rb.readReg64 (.gpr idx)).truncate 32))
                (.i64 (rb.readReg64 (.gpr idx)) :: env) (st.nextId + 1) j (by omega)
              have h2 := envGet_cons_succ (.i64 (rb.readReg64 (.gpr idx))) env st.nextId j hj
              simpa [FnLiftState.emit1, FnLiftState.pushOp, Nat.add_assoc] using h1.trans h2
            · have h3 := envGet_cons_zero (.i32 ((rb.readReg64 (.gpr idx)).truncate 32))
                (.i64 (rb.readReg64 (.gpr idx)) :: env) (st.nextId + 1)
              simpa [FnLiftState.emit1, FnLiftState.pushOp, MachineRegs.readReg32] using h3 }
      | some sv =>
        simp only [hg] at h
        exact materialize32_run h (fun _ env hrel => hrel.gpr_ok idx sv hlt hg)
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at h; cases h

noncomputable def fnReadRegW_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {w : RegWidth} {r : Reg} {id : Nat}
    (hvalid : lay.checkValid = true)
    (h : st.readRegW lay w r = some (id, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      id < st'.nextId ∧
      match w with
      | .W64 => envGet env' (toDeBruijn st'.nextId id) = .i64 (rb.readReg64 r)
      | .W32 => envGet env' (toDeBruijn st'.nextId id) = .i32 (rb.readReg32 r)) := by
  cases w with
  | W64 => exact fnReadReg64_run hvalid h
  | W32 => exact fnReadReg32_run h

private theorem setWidth32_setWidth64_eq' (x : BitVec 32) :
    (x.setWidth 64).setWidth 32 = x := by
  apply BitVec.eq_of_toNat_eq
  simp

noncomputable def liftFnShiftImm_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {w : RegWidth} {sh : ShiftType}
    {amt v out : Nat} {allowRor : Bool}
    (h : liftFnShiftImm st w sh amt v allowRor = some (out, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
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
  unfold liftFnShiftImm at h
  by_cases hguard : (sh == .ROR && !allowRor) = true
  · simp [hguard] at h
  · have hgf : (sh == .ROR && !allowRor) = false := Bool.eq_false_iff.mpr hguard
    simp only [hgf, Bool.false_eq_true, ↓reduceIte] at h
    by_cases hamt : (amt == 0) = true
    · simp only [hamt, ↓reduceIte, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      have hz : amt = 0 := beq_iff_eq.mp hamt
      subst hz
      refine (FnPureRun.refl lay callees rb0 st rb).map fun env' _ raw hlt hget => ⟨hlt, ?_⟩
      cases w <;> cases sh <;> simpa [Arm64.shiftVal, trunc32_zext64] using hget
    · have hf : (amt == 0) = false := Bool.eq_false_iff.mpr hamt
      simp only [hf, Bool.false_eq_true, ↓reduceIte] at h
      cases w <;> cases sh <;> simp only [Option.some.injEq] at h
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        refine (fnEmit1_run (pl := pl) lay callees rb0 st rb (.shl32Imm amt) v).map fun env' ⟨hlt, hval⟩ raw hv hget =>
          ⟨hlt, by simpa [FnLiftState.emit1, FnLiftState.pushOp, Arm64.shiftVal, Arm64.shift32, evalPureOp, setWidth32_setWidth64_eq'] using hval _ (fun _ => hget) hv⟩
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        refine (fnEmit1_run (pl := pl) lay callees rb0 st rb (.lsr32Imm amt) v).map fun env' ⟨hlt, hval⟩ raw hv hget =>
          ⟨hlt, by
            have h1 := hval _ (fun _ => hget) hv
            dsimp only [FnLiftState.emit1, FnLiftState.pushOp, evalPureOp, Val.as32] at h1
            rw [h1]; congr 1
            dsimp only [Arm64.shiftVal, Arm64.shift32]
            rw [trunc32_zext64, trunc32_zext64]⟩
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        refine (fnEmit1_run (pl := pl) lay callees rb0 st rb (.asr32Imm amt) v).map fun env' ⟨hlt, hval⟩ raw hv hget =>
          ⟨hlt, by simpa [FnLiftState.emit1, FnLiftState.pushOp, Arm64.shiftVal, Arm64.shift32, evalPureOp, setWidth32_setWidth64_eq'] using hval _ (fun _ => hget) hv⟩
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        let p0 := st.emit0 (.const32 (BitVec.ofNat 32 (amt % 32)))
        have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.const32 (BitVec.ofNat 32 (amt % 32)))
        have pr2 := fnEmit2_run (pl := pl) lay callees rb0 p0.2 rb .ror32 v p0.1
        refine (pr1.bind pr2).map fun env' ⟨⟨env1, ⟨hk1, hkval1⟩, hpres⟩, ⟨hlt, hval⟩⟩ raw hv hget => ?_
        have hv1 : v < p0.2.nextId := Nat.lt_of_lt_of_le hv pr1.nextId_le
        have hres := hval _ _ (fun _ => hget) (fun _ => (hpres p0.1 hk1).trans hkval1) hv1 hk1
        refine ⟨hlt, ?_⟩
        dsimp only [FnLiftState.emit2, FnLiftState.emit0, FnLiftState.pushOp, evalPureOp, Val.as32] at hres
        rw [hres]; congr 1
        dsimp only [Arm64.shiftVal, Arm64.shift32]
        rw [trunc32_zext64, trunc32_zext64]
        have hmod : (BitVec.ofNat 32 (amt % 32)).toNat % 32 = amt % 32 := by
          rw [BitVec.toNat_ofNat]; omega
        rw [hmod]
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        refine (fnEmit1_run (pl := pl) lay callees rb0 st rb (.shl64Imm amt) v).map fun env' ⟨hlt, hval⟩ raw hv hget =>
          ⟨hlt, by simpa [FnLiftState.emit1, FnLiftState.pushOp, Arm64.shiftVal, Arm64.shift64, evalPureOp, Val.as64] using hval _ (fun _ => hget) hv⟩
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        refine (fnEmit1_run (pl := pl) lay callees rb0 st rb (.lsr64Imm amt) v).map fun env' ⟨hlt, hval⟩ raw hv hget =>
          ⟨hlt, by simpa [FnLiftState.emit1, FnLiftState.pushOp, Arm64.shiftVal, Arm64.shift64, evalPureOp, Val.as64] using hval _ (fun _ => hget) hv⟩
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        refine (fnEmit1_run (pl := pl) lay callees rb0 st rb (.asr64Imm amt) v).map fun env' ⟨hlt, hval⟩ raw hv hget =>
          ⟨hlt, by simpa [FnLiftState.emit1, FnLiftState.pushOp, Arm64.shiftVal, Arm64.shift64, evalPureOp, Val.as64] using hval _ (fun _ => hget) hv⟩
      · obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
        let p0 := st.emit0 (.const64 (BitVec.ofNat 64 (amt % 64)))
        have pr1 := fnEmit0_run (pl := pl) lay callees rb0 st rb (.const64 (BitVec.ofNat 64 (amt % 64)))
        have pr2 := fnEmit2_run (pl := pl) lay callees rb0 p0.2 rb .ror64 v p0.1
        refine (pr1.bind pr2).map fun env' ⟨⟨env1, ⟨hk1, hkval1⟩, hpres⟩, ⟨hlt, hval⟩⟩ raw hv hget => ?_
        have hv1 : v < p0.2.nextId := Nat.lt_of_lt_of_le hv pr1.nextId_le
        have hres := hval _ _ (fun _ => hget) (fun _ => (hpres p0.1 hk1).trans hkval1) hv1 hk1
        refine ⟨hlt, ?_⟩
        dsimp only [FnLiftState.emit2, FnLiftState.emit0, FnLiftState.pushOp, evalPureOp, Val.as64] at hres
        rw [hres]; congr 1
        dsimp only [Arm64.shiftVal, Arm64.shift64]
        have hmod : (BitVec.ofNat 64 (amt % 64)).toNat % 64 = amt % 64 := by
          rw [BitVec.toNat_ofNat]; omega
        rw [hmod]

noncomputable def liftFnExtend64_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {st st' : FnLiftState} {rb : MachineRegs}
    {rm : Reg} {ext : ExtendType} {shiftAmt out : Nat}
    (hvalid : lay.checkValid = true)
    (hle : shiftAmt ≤ 4)
    (h : liftFnExtend64 lay st rm ext shiftAmt = some (out, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      out < st'.nextId ∧
      envGet env' (toDeBruijn st'.nextId out) =
        .i64 (Arm64.extendVal .W64 (rb.readReg64 rm) ext shiftAmt)) := by
  have hfinish : ∀ (extId : Nat) (st2 : FnLiftState) (extVal : BitVec 64),
      FnPureRun pl lay callees rb0 st st2 rb (fun env2 =>
        extId < st2.nextId ∧ envGet env2 (toDeBruijn st2.nextId extId) = .i64 extVal) →
      (if shiftAmt == 0 then (extId, st2) else st2.emit1 (.shl64Imm shiftAmt) extId) = (out, st') →
      extVal <<< shiftAmt = Arm64.extendVal .W64 (rb.readReg64 rm) ext shiftAmt →
      FnPureRun pl lay callees rb0 st st' rb (fun env' =>
        out < st'.nextId ∧
        envGet env' (toDeBruijn st'.nextId out) =
          .i64 (Arm64.extendVal .W64 (rb.readReg64 rm) ext shiftAmt)) := by
    intro extId st2 extVal prExt hsh heqExt
    by_cases hz : (shiftAmt == 0) = true
    · simp only [hz, ↓reduceIte] at hsh
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj hsh
      have hsh0 : shiftAmt = 0 := beq_iff_eq.mp hz
      rw [hsh0, BitVec.shiftLeft_zero] at heqExt
      exact prExt.map fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hsh0, hv, heqExt]⟩
    · have hzf : (shiftAmt == 0) = false := Bool.eq_false_iff.mpr hz
      simp only [hzf, Bool.false_eq_true, ↓reduceIte] at hsh
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj hsh
      have prSh := fnEmit1_run (pl := pl) lay callees rb0 st2 rb (.shl64Imm shiftAmt) extId
      refine (prExt.bind prSh).map fun env' ⟨⟨env2, ⟨helt, hev⟩, hp⟩, ⟨hslt, hsv⟩⟩ => ⟨hslt, ?_⟩
      have hv' := hsv _ (fun _ => (hp extId helt).trans hev) helt
      have hmod : shiftAmt % 64 = shiftAmt := Nat.mod_eq_of_lt (by omega)
      simpa [FnLiftState.emit1, FnLiftState.pushOp, evalPureOp, Val.as64, hmod, heqExt] using hv'
  unfold liftFnExtend64 at h
  cases ext with
  | UXTW =>
    cases hr : st.readReg32 rm with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨rm32, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
      have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .zext32to64 rm32
      refine hfinish _ _ ((rb.readReg32 rm).zeroExtend 64)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as32] using hv2 _ (fun _ => (hp rm32 h1).trans hv1) h1⟩)
        h (by simp [Arm64.extendVal, MachineRegs.readReg32])
  | SXTW =>
    cases hr : st.readReg32 rm with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨rm32, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
      have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .sext32to64 rm32
      refine hfinish _ _ ((rb.readReg32 rm).signExtend 64)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as32] using hv2 _ (fun _ => (hp rm32 h1).trans hv1) h1⟩)
        h (by simp [Arm64.extendVal, MachineRegs.readReg32])
  | UXTB =>
    cases hr : st.readReg64 lay rm with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨rm64, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .zext8to64 rm64
      refine hfinish _ _ (((rb.readReg64 rm).truncate 8).zeroExtend 64)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as64] using hv2 _ (fun _ => (hp rm64 h1).trans hv1) h1⟩)
        h (by simp [Arm64.extendVal])
  | UXTH =>
    cases hr : st.readReg64 lay rm with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨rm64, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .zext16to64 rm64
      refine hfinish _ _ (((rb.readReg64 rm).truncate 16).zeroExtend 64)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as64] using hv2 _ (fun _ => (hp rm64 h1).trans hv1) h1⟩)
        h (by simp [Arm64.extendVal])
  | SXTB =>
    cases hr : st.readReg64 lay rm with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨rm64, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .sext8to64 rm64
      refine hfinish _ _ (((rb.readReg64 rm).truncate 8).signExtend 64)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as64] using hv2 _ (fun _ => (hp rm64 h1).trans hv1) h1⟩)
        h (by simp [Arm64.extendVal])
  | SXTH =>
    cases hr : st.readReg64 lay rm with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨rm64, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .sext16to64 rm64
      refine hfinish _ _ (((rb.readReg64 rm).truncate 16).signExtend 64)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as64] using hv2 _ (fun _ => (hp rm64 h1).trans hv1) h1⟩)
        h (by simp [Arm64.extendVal])
  | UXTX | SXTX =>
    cases hr : st.readReg64 lay rm with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨rm64, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      refine hfinish _ _ (rb.readReg64 rm) pr1 h (by simp [Arm64.extendVal])

private theorem extendVal32_trunc32 (v : BitVec 64) (ext : ExtendType) (amt : Nat) :
    (Arm64.extendVal .W32 v ext amt).truncate 32 =
      ((match ext with
        | .UXTB => ((v.truncate 32).truncate 8).zeroExtend 32
        | .UXTH => ((v.truncate 32).truncate 16).zeroExtend 32
        | .SXTB => ((v.truncate 32).truncate 8).signExtend 32
        | .SXTH => ((v.truncate 32).truncate 16).signExtend 32
        | .UXTW | .UXTX | .SXTW | .SXTX => v.truncate 32) : BitVec 32) <<< amt := by
  cases ext
  all_goals
    unfold Arm64.extendVal
    dsimp only
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    have hi64 : i < 64 := by omega
    simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_shiftLeft,
      hi, hi64, decide_true, Bool.true_and]
    by_cases hlt : i < amt
    · simp [hlt]
    · simp only [hlt, decide_false, Bool.not_false, Bool.true_and]
      have hsub32 : i - amt < 32 := by omega
      have hsub64 : i - amt < 64 := by omega
      simp [BitVec.getElem_signExtend, hsub32, hsub64]

noncomputable def liftFnExtend32_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {st st' : FnLiftState} {rb : MachineRegs}
    {rm : Reg} {ext : ExtendType} {shiftAmt out : Nat}
    (hle : shiftAmt ≤ 4)
    (h : liftFnExtend32 st rm ext shiftAmt = some (out, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      out < st'.nextId ∧
      envGet env' (toDeBruijn st'.nextId out) =
        .i32 ((Arm64.extendVal .W32 (rb.readReg64 rm) ext shiftAmt).truncate 32)) := by
  unfold liftFnExtend32 at h
  cases hr : st.readReg32 rm with
  | none => simp [hr] at h
  | some p1 =>
    rcases p1 with ⟨rmId, st1⟩; simp only [hr, bind, Option.bind, Option.some.injEq] at h
    have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
    have hfinish : ∀ (extId : Nat) (st2 : FnLiftState) (extVal : BitVec 32),
        FnPureRun pl lay callees rb0 st st2 rb (fun env2 =>
          extId < st2.nextId ∧ envGet env2 (toDeBruijn st2.nextId extId) = .i32 extVal) →
        (if shiftAmt == 0 then (extId, st2) else st2.emit1 (.shl32Imm shiftAmt) extId) = (out, st') →
        extVal <<< shiftAmt = (Arm64.extendVal .W32 (rb.readReg64 rm) ext shiftAmt).truncate 32 →
        FnPureRun pl lay callees rb0 st st' rb (fun env' =>
          out < st'.nextId ∧
          envGet env' (toDeBruijn st'.nextId out) =
            .i32 ((Arm64.extendVal .W32 (rb.readReg64 rm) ext shiftAmt).truncate 32)) := by
      intro extId st2 extVal prExt hsh heqExt
      by_cases hz : (shiftAmt == 0) = true
      · simp only [hz, ↓reduceIte] at hsh
        obtain ⟨rfl, rfl⟩ := Prod.mk.inj hsh
        have hsh0 : shiftAmt = 0 := beq_iff_eq.mp hz
        rw [hsh0, BitVec.shiftLeft_zero] at heqExt
        exact prExt.map fun _ ⟨hlt, hv⟩ => ⟨hlt, by rw [hsh0, hv, heqExt]⟩
      · have hzf : (shiftAmt == 0) = false := Bool.eq_false_iff.mpr hz
        simp only [hzf, Bool.false_eq_true, ↓reduceIte] at hsh
        obtain ⟨rfl, rfl⟩ := Prod.mk.inj hsh
        have prSh := fnEmit1_run (pl := pl) lay callees rb0 st2 rb (.shl32Imm shiftAmt) extId
        refine (prExt.bind prSh).map fun env' ⟨⟨env2, ⟨helt, hev⟩, hp⟩, ⟨hslt, hsv⟩⟩ => ⟨hslt, ?_⟩
        have hv' := hsv _ (fun _ => (hp extId helt).trans hev) helt
        have hmod : shiftAmt % 32 = shiftAmt := Nat.mod_eq_of_lt (by omega)
        simpa [FnLiftState.emit1, FnLiftState.pushOp, evalPureOp, Val.as32, hmod, heqExt] using hv'
    cases ext with
    | UXTB =>
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .zext8to32 rmId
      refine hfinish _ _ (((rb.readReg32 rm).truncate 8).zeroExtend 32)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as32] using hv2 _ (fun _ => (hp rmId h1).trans hv1) h1⟩)
        h (by rw [extendVal32_trunc32]; rfl)
    | UXTH =>
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .zext16to32 rmId
      refine hfinish _ _ (((rb.readReg32 rm).truncate 16).zeroExtend 32)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as32] using hv2 _ (fun _ => (hp rmId h1).trans hv1) h1⟩)
        h (by rw [extendVal32_trunc32]; rfl)
    | SXTB =>
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .sext8to32 rmId
      refine hfinish _ _ (((rb.readReg32 rm).truncate 8).signExtend 32)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as32] using hv2 _ (fun _ => (hp rmId h1).trans hv1) h1⟩)
        h (by rw [extendVal32_trunc32]; rfl)
    | SXTH =>
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .sext16to32 rmId
      refine hfinish _ _ (((rb.readReg32 rm).truncate 16).signExtend 32)
        ((pr1.bind pr2).map fun _ ⟨⟨_, ⟨h1, hv1⟩, hp⟩, ⟨h2, hv2⟩⟩ => ⟨h2, by
          simpa [evalPureOp, Val.as32] using hv2 _ (fun _ => (hp rmId h1).trans hv1) h1⟩)
        h (by rw [extendVal32_trunc32]; rfl)
    | UXTW | UXTX | SXTW | SXTX =>
      refine hfinish _ _ (rb.readReg32 rm) pr1 h (by rw [extendVal32_trunc32]; rfl)

noncomputable def liftCallArgsAux_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {rb : MachineRegs} (hvalid : lay.checkValid = true) :
    ∀ {i n : Nat} {st st' : FnLiftState} {ids : List Nat},
      liftCallArgsAux lay i n st = some (ids, st') →
      FnPureRun pl lay callees rb0 st st' rb (fun env' =>
        (∀ id ∈ ids, id < st'.nextId) ∧
        valsMatchCallArgs rb i n (envGetList env' (ids.map (toDeBruijn st'.nextId))))
  | _, 0, st, st', ids, h => by
      simp only [liftCallArgsAux, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      exact (FnPureRun.refl lay callees rb0 st rb).map fun _ _ => ⟨(fun _ hm => nomatch hm), trivial⟩
  | i, n + 1, st, st', ids, h => by
      unfold liftCallArgsAux at h
      cases hr : st.readReg64OrUndef lay (.gpr (BitVec.ofNat 5 i)) with
      | none => simp [hr] at h
      | some p1 =>
        rcases p1 with ⟨id1, st1⟩; simp only [hr, bind, Option.bind] at h
        cases hrest : liftCallArgsAux lay (i + 1) n st1 with
        | none => simp [hrest] at h
        | some p2 =>
          rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
          have pr1 := fnReadReg64OrUndef_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
          have pr2 := liftCallArgsAux_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hrest
          refine (FnPureRun.bind pr1 pr2).map fun env2 ⟨⟨env1, ⟨hid1, hval1⟩, hpres12⟩, ⟨hmem2, hvm2⟩⟩ => ?_
          have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
          have hv2 : envGet env2 (toDeBruijn st2.nextId id1) = .i64 (rb.readReg64 (.gpr (BitVec.ofNat 5 i))) := by
            rw [hpres12 id1 hid1, hval1]
          refine ⟨fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩
          rw [List.map_cons]
          dsimp only [envGetList]
          rw [hv2]
          exact ⟨rfl, hvm2⟩

noncomputable def liftCallArgsSret_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 rb : MachineRegs} (hvalid : lay.checkValid = true)
    {argCount : Nat} {st st0 st1 : FnLiftState} {x8Id : Nat} {argIds : List Nat}
    (hx8 : st.readReg64 lay (.gpr 8#5) = some (x8Id, st0))
    (hargs : liftCallArgsAux lay 0 argCount st0 = some (argIds, st1)) :
    FnPureRun pl lay callees rb0 st st1 rb (fun env' =>
      (∀ id ∈ x8Id :: argIds, id < st1.nextId) ∧
      valsMatchCallArgsSret rb argCount (envGetList env' ((x8Id :: argIds).map (toDeBruijn st1.nextId)))) := by
  have prX8 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hx8
  have prA := liftCallArgsAux_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hargs
  refine (FnPureRun.bind prX8 prA).map fun env1 ⟨⟨env0, ⟨hx8lt, hx8v⟩, hpres01⟩, ⟨hmem, hvm⟩⟩ => ?_
  have hx8lt' : x8Id < st1.nextId := Nat.lt_of_lt_of_le hx8lt prA.nextId_le
  have hx8v' : envGet env1 (toDeBruijn st1.nextId x8Id) = .i64 rb.x8 :=
    (hpres01 x8Id hx8lt).trans hx8v
  refine ⟨fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hx8lt') (hmem id), ?_⟩
  refine ⟨envGetList env1 (argIds.map (toDeBruijn st1.nextId)), ?_, hvm⟩
  rw [List.map_cons]
  dsimp only [envGetList]
  rw [hx8v']

/-! ## 4. State-Relation Update Lemmas (`writeGpr`, `setSlot`, `clobberForCall`) -/

theorem fnWriteGpr_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st st' : FnLiftState} {env : List Val} {rb : MachineRegs}
    {rd : Reg} {sv : SymVal} {v atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hw : st.writeGpr rd sv = some st')
    (hwf : symValWf st.nextId sv)
    (hden : symValDenotes64 pl rb0 env st.nextId sv v atomBase) :
    FnStateRel pl lay rb0 st' env (rb.writeReg64 rd v) atomBase := by
  cases rd with
  | sp => simp [FnLiftState.writeGpr] at hw
  | xzr =>
    simp only [FnLiftState.writeGpr, Option.some.injEq] at hw; subst hw
    simpa [MachineRegs.writeReg64] using hrel
  | gpr ridx =>
    unfold FnLiftState.writeGpr at hw
    by_cases h31 : ridx.toNat < 31
    · simp only [decide_eq_true h31, ↓reduceIte, Option.some.injEq] at hw; subst hw
      have hsp_eq : (rb.writeGpr ridx v).sp = rb.sp := by cases ridx using fin32_elim <;> rfl
      have hsimd_eq : (rb.writeGpr ridx v).simd = rb.simd := by cases ridx using fin32_elim <;> rfl
      have hps_eq : (rb.writeGpr ridx v).pstate = rb.pstate := writeGpr_pstate rb ridx v
      refine ⟨RegTree.hasDepth_set _ _ hrel.depth, hrel.vdepth, hrel.slots_len, hrel.len_eq,
        hrel.sp_bound, hrel.sp_align, hsp_eq.trans hrel.sp_eq, hrel.sp_range, hrel.sp_off_align,
        hrel.d_saved.of_simd_eq (by simp [MachineRegs.writeReg64, hsimd_eq]),
        ?_, ?_, hrel.slots_wf, ?_⟩
      · intro idx sv' hi hget
        by_cases heq : idx = ridx
        · subst heq
          rw [RegTree.get_set_same_aux] at hget
          simp only [Option.some.injEq] at hget; subst hget
          dsimp only [MachineRegs.writeReg64, MachineRegs.readReg64]
          rw [readGpr_writeGpr_same rb idx v h31]
          exact ⟨hwf, hden⟩
        · have hne : ridx.toNat ≠ idx.toNat := fun h => heq (BitVec.eq_of_toNat_eq h.symm)
          rw [RegTree.get_set_ne (d := 5) _ hrel.depth (by omega) (by omega) hne] at hget
          dsimp only [MachineRegs.writeReg64, MachineRegs.readReg64]
          rw [readGpr_writeGpr_ne rb ridx idx v (Ne.symm heq)]
          exact hrel.gpr_ok idx sv' hi hget
      · intro idx id hget
        have hv : (rb.writeReg64 (.gpr ridx) v).readVReg128 idx = rb.readVReg128 idx := by
          simp [MachineRegs.writeReg64, MachineRegs.readVReg128, hsimd_eq]
        rw [hv]; exact hrel.vreg_ok idx id hget
      · intro fid hf; dsimp only [MachineRegs.writeReg64]; rw [hps_eq]; exact hrel.flags_ok fid hf
    · simp only [decide_eq_false h31, Bool.false_eq_true, ↓reduceIte] at hw; cases hw

theorem fnWriteVreg_meta {st st' : FnLiftState} {vd : VReg} {id : Nat}
    (hw : st.writeVreg vd id = some st') :
    st'.revOps = st.revOps ∧ st'.nextId = st.nextId ∧ st'.slots = st.slots ∧
    st'.spOff = st.spOff ∧ st'.flags = st.flags ∧ st'.dSaved = clearDSaved st.dSaved vd := by
  unfold FnLiftState.writeVreg at hw
  simp only [Option.some.injEq] at hw
  subst hw
  exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

theorem fnWriteVreg_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st st' : FnLiftState} {env : List Val} {rb : MachineRegs}
    {vd : VReg} {id : Nat} {val : BitVec 128} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hw : st.writeVreg vd id = some st')
    (hlt : id < st.nextId)
    (hget : envGet env (toDeBruijn st.nextId id) = .v128 val) :
    FnStateRel pl lay rb0 st' env (rb.writeVReg128 vd val) atomBase := by
  unfold FnLiftState.writeVreg at hw
  simp only [Option.some.injEq] at hw
  subst hw
  refine ⟨hrel.depth, RegTree.hasDepth_set _ _ hrel.vdepth, hrel.slots_len, hrel.len_eq,
    hrel.sp_bound, hrel.sp_align, hrel.sp_eq, hrel.sp_range, hrel.sp_off_align,
    hrel.d_saved.clearDSaved_writeVReg,
    ?_, ?_, hrel.slots_wf, hrel.flags_ok⟩
  · intro idx sv hi hg
    have hread : (rb.writeVReg128 vd val).readReg64 (.gpr idx) = rb.readReg64 (.gpr idx) := by
      cases idx using fin32_elim <;> rfl
    rw [hread]; exact hrel.gpr_ok idx sv hi hg
  · intro idx id' hg
    by_cases heq : idx = vd
    · subst heq
      rw [RegTree.get_set_same_aux] at hg
      simp only [Option.some.injEq] at hg; subst hg
      have hr : (rb.writeVReg128 idx val).readVReg128 idx = val := by
        simp [MachineRegs.readVReg128, MachineRegs.writeVReg128]
      rw [hr]; exact ⟨hlt, hget⟩
    · have hne : vd.toNat ≠ idx.toNat := fun h => heq (BitVec.eq_of_toNat_eq h.symm)
      rw [RegTree.get_set_ne (d := 5) _ hrel.vdepth vd.isLt idx.isLt hne] at hg
      have hr : (rb.writeVReg128 vd val).readVReg128 idx = rb.readVReg128 idx := by
        simp [MachineRegs.readVReg128, MachineRegs.writeVReg128, SimdRegs.read_write, heq]
      rw [hr]; exact hrel.vreg_ok idx id' hg

theorem fnRestoreDSaved_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    {c : SimdCalleeReg} {val : BitVec 128} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hval : val.truncate 64 = c.read rb0) :
    FnStateRel pl lay rb0 (st.restoreDSaved c) env (rb.writeVReg128 c.toIdx val) atomBase := by
  refine ⟨hrel.depth, RegTree.hasDepth_set _ _ hrel.vdepth, hrel.slots_len, hrel.len_eq,
    hrel.sp_bound, hrel.sp_align, hrel.sp_eq, hrel.sp_range, hrel.sp_off_align,
    hrel.d_saved.setDSaved_writeVReg hval, ?_, ?_, hrel.slots_wf, hrel.flags_ok⟩
  · intro idx sv hi hg
    have hread : (rb.writeVReg128 c.toIdx val).readReg64 (.gpr idx) = rb.readReg64 (.gpr idx) := by
      cases idx using fin32_elim <;> rfl
    rw [hread]; exact hrel.gpr_ok idx sv hi hg
  · intro idx id' hg
    by_cases heq : idx = c.toIdx
    · subst heq
      dsimp only [FnLiftState.restoreDSaved] at hg
      rw [RegTree.get_set_same_aux] at hg; cases hg
    · have hne : c.toIdx.toNat ≠ idx.toNat := fun h => heq (BitVec.eq_of_toNat_eq h.symm)
      dsimp only [FnLiftState.restoreDSaved] at hg
      rw [RegTree.get_set_ne (d := 5) _ hrel.vdepth c.toIdx.isLt idx.isLt hne] at hg
      have hr : (rb.writeVReg128 c.toIdx val).readVReg128 idx = rb.readVReg128 idx := by
        simp [MachineRegs.readVReg128, MachineRegs.writeVReg128, SimdRegs.read_write, heq]
      rw [hr]; exact hrel.vreg_ok idx id' hg

theorem fnWriteGpr32_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st st' : FnLiftState} {env : List Val} {rb : MachineRegs}
    {rd : Reg} {id : Nat} {w : BitVec 32} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hw : st.writeGpr rd (.ssa id .i32) = some st')
    (hlt : id < st.nextId)
    (hget : envGet env (toDeBruijn st.nextId id) = .i32 w) :
    FnStateRel pl lay rb0 st' env (rb.writeReg32 rd w) atomBase := by
  have hwr : rb.writeReg32 rd w = rb.writeReg64 rd (w.zeroExtend 64) := rfl
  rw [hwr]
  exact fnWriteGpr_stateRel hrel hw hlt ⟨w, hget, rfl⟩

theorem fnStateRel_withFlags {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {fId : Nat} {ps : PState} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hf : fId < st.nextId)
    (hget : envGet env (toDeBruijn st.nextId fId) = .flags ps) :
    FnStateRel pl lay rb0 { st with flags := some fId } env (rb.setPState ps) atomBase := by
  refine ⟨hrel.depth, hrel.vdepth, hrel.slots_len, hrel.len_eq, hrel.sp_bound, hrel.sp_align,
    hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved,
    ?_, hrel.vreg_ok, hrel.slots_wf, ?_⟩
  · intro idx sv hi hg
    have hread : (rb.setPState ps).readReg64 (.gpr idx) = rb.readReg64 (.gpr idx) := by
      cases idx using fin32_elim <;> rfl
    rw [hread]; exact hrel.gpr_ok idx sv hi hg
  · intro fid hfid; simp only [Option.some.injEq] at hfid; subst hfid; exact ⟨hf, hget⟩

theorem fnSetSlot_stateRel {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    {slotId : Nat} {sv : SymVal} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hlt : slotId < st.slots.length)
    (hwf : symValWf st.nextId sv) :
    FnStateRel pl lay rb0 { st with slots := st.slots.set slotId (some sv) } env rb atomBase := by
  refine ⟨hrel.depth, hrel.vdepth, by simp [hrel.slots_len], hrel.len_eq, hrel.sp_bound, hrel.sp_align,
    hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved, hrel.gpr_ok, hrel.vreg_ok, ?_, hrel.flags_ok⟩
  intro id sv' hg
  by_cases heq : id = slotId
  · subst heq; simp [hlt] at hg; subst hg; exact hwf
  · rw [List.getElem?_set_ne (Ne.symm heq)] at hg
    exact hrel.slots_wf id sv' hg

private theorem maskRegTreeAux_hasDepth {α : Type} (keep : Nat → Bool) :
    ∀ {d : Nat} (base step : Nat) {t : RegTree (Option α)},
      t.HasDepth d → (maskRegTreeAux keep base step t).HasDepth d
  | 0, _, _, .leaf _, _ => trivial
  | _ + 1, base, step, .node _ _, ⟨hl, hr⟩ =>
      ⟨maskRegTreeAux_hasDepth keep base (step * 2) hl,
       maskRegTreeAux_hasDepth keep (base + step) (step * 2) hr⟩

private theorem maskRegTreeAux_get {α : Type} (keep : Nat → Bool) :
    ∀ {d : Nat} (base step k : Nat) {t : RegTree (Option α)},
      t.HasDepth d → k < 2 ^ d →
      (maskRegTreeAux keep base step t).get k =
        if keep (base + step * k) then t.get k else none
  | 0, base, step, k, .leaf v, _, hk => by
      have hk0 : k = 0 := by omega
      subst hk0; simp [maskRegTreeAux, RegTree.get]
  | d + 1, base, step, k, .node l r, ⟨hl, hr⟩, hk => by
      dsimp only [maskRegTreeAux, RegTree.get]
      have hk2 : k / 2 < 2 ^ d := by rw [Nat.pow_succ] at hk; omega
      by_cases he : (k % 2 == 0) = true
      · simp only [he, ↓reduceIte]
        have hmod : k % 2 = 0 := beq_iff_eq.mp he
        have heq : base + step * 2 * (k / 2) = base + step * k := by
          have : 2 * (k / 2) = k := by omega
          rw [Nat.mul_assoc, this]
        rw [maskRegTreeAux_get keep base (step * 2) (k / 2) hl hk2, heq]
      · have hf : (k % 2 == 0) = false := Bool.eq_false_iff.mpr he
        simp only [hf, Bool.false_eq_true, ↓reduceIte]
        have hmod : k % 2 = 1 := by
          have hne : k % 2 ≠ 0 := fun h0 => he (beq_iff_eq.mpr h0)
          omega
        have heq : base + step + step * 2 * (k / 2) = base + step * k := by
          have hk1 : 2 * (k / 2) + 1 = k := by omega
          calc base + step + step * 2 * (k / 2)
              = base + (step * (2 * (k / 2)) + step) := by rw [Nat.mul_assoc]; omega
            _ = base + step * (2 * (k / 2) + 1) := by rw [Nat.mul_add, Nat.mul_one]
            _ = base + step * k := by rw [hk1]
        rw [maskRegTreeAux_get keep (base + step) (step * 2) (k / 2) hr hk2, heq]

/-- If a GPR index survives `st.clobberForCall flavor`, then `isCalleeSavedGprIdxFor flavor idx.toNat = true`
    and its entry equals `st.gpr.get idx.toNat`. -/
theorem clobberForCall_get_some {st : FnLiftState} {flavor : AbiFlavor} (hd : st.gpr.HasDepth 5)
    {idx : BitVec 5} {sv : SymVal}
    (hg : (st.clobberForCall flavor).gpr.get idx.toNat = some sv) :
    isCalleeSavedGprIdxFor flavor idx.toNat = true ∧ st.gpr.get idx.toNat = some sv := by
  have hlt : idx.toNat < 2 ^ 5 := idx.isLt
  have hget := maskRegTreeAux_get (isCalleeSavedGprIdxFor flavor) 0 1 idx.toNat hd hlt
  simp only [Nat.zero_add, Nat.one_mul] at hget
  dsimp only [FnLiftState.clobberForCall] at hg
  simp only [beq_self_eq_true, ↓reduceIte] at hg
  rw [hget] at hg
  cases hk : isCalleeSavedGprIdxFor flavor idx.toNat with
  | false => rw [hk] at hg; cases hg
  | true =>
    rw [hk] at hg
    exact ⟨rfl, hg⟩

theorem readReg64_calleeSaved_eq {rb rb' : MachineRegs} (hcs : CalleeSavedPreserved rb rb')
    {idx : BitVec 5} (hlo : 19 ≤ idx.toNat) (hhi : idx.toNat ≤ 29) :
    rb'.readReg64 (.gpr idx) = rb.readReg64 (.gpr idx) := by
  have h19 := hcs.x19_eq; have h20 := hcs.x20_eq; have h21 := hcs.x21_eq
  have h22 := hcs.x22_eq; have h23 := hcs.x23_eq; have h24 := hcs.x24_eq
  have h25 := hcs.x25_eq; have h26 := hcs.x26_eq; have h27 := hcs.x27_eq
  have h28 := hcs.x28_eq; have h29 := hcs.x29_eq
  cases idx using fin32_elim
  all_goals first
    | exact h19 | exact h20 | exact h21 | exact h22 | exact h23 | exact h24
    | exact h25 | exact h26 | exact h27 | exact h28 | exact h29
    | (exfalso; revert hlo hhi; decide)

theorem readReg64_calleeSavedFor_eq {flavor : AbiFlavor} {rb rb' : MachineRegs}
    (hcs : CalleeSavedPreservedFor flavor rb rb')
    {idx : BitVec 5} (hkept : isCalleeSavedGprIdxFor flavor idx.toNat = true) :
    rb'.readReg64 (.gpr idx) = rb.readReg64 (.gpr idx) := by
  cases flavor with
  | sysv =>
    simp only [isCalleeSavedGprIdxFor, isCalleeSavedGprIdx, Bool.and_eq_true, decide_eq_true_eq] at hkept
    exact readReg64_calleeSaved_eq hcs hkept.1 hkept.2
  | fixedX18 =>
    simp only [isCalleeSavedGprIdxFor, isCalleeSavedGprIdx, Bool.or_eq_true, Bool.and_eq_true,
      decide_eq_true_eq] at hkept
    rcases hkept with h18 | ⟨hlo, hhi⟩
    · have hidx : idx = 18#5 := by
        apply BitVec.eq_of_toNat_eq; exact h18
      subst hidx
      exact hcs.2
    · exact readReg64_calleeSaved_eq hcs.1 hlo hhi

/-- After a call op returning `retVals` (length `retCount`) with `CalleeSavedPreservedFor flavor rb rb'`,
    `(st.pushCallOp op retCount).2.clobberForCall flavor` satisfies `FnStateRel` on `rb'`. -/
theorem fnStateRel_afterCallOp {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb rb' : MachineRegs}
    {op : Op} {retCount : Nat} {retVals : List Val} {atomBase : BitVec 64}
    {flavor : AbiFlavor}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hcs : CalleeSavedPreservedFor flavor rb rb')
    (hrlen : retVals.length = retCount) :
    FnStateRel pl lay rb0 ((st.pushCallOp op retCount).2.clobberForCall flavor)
      (retVals.reverse ++ env) rb' atomBase := by
  have hpres : ∀ id, id < st.nextId →
      envGet (retVals.reverse ++ env) (toDeBruijn (st.nextId + retCount) id) =
        envGet env (toDeBruijn st.nextId id) := by
    intro id hlt
    have hge : retVals.reverse.length ≤ toDeBruijn (st.nextId + retCount) id := by
      simp [toDeBruijn, hrlen]; omega
    have hsub : toDeBruijn (st.nextId + retCount) id - retVals.reverse.length =
        toDeBruijn st.nextId id := by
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
  have hcsCore : CalleeSavedPreserved rb rb' := CalleeSavedPreservedFor.toSysv hcs
  refine ⟨maskRegTreeAux_hasDepth (isCalleeSavedGprIdxFor flavor) 0 1 hrel.depth, RegTree.hasDepth_mk32 _, hrel.slots_len,
    by simp [FnLiftState.pushCallOp, FnLiftState.clobberForCall, hrel.len_eq, hrlen, Nat.add_comm],
    hrel.sp_bound, hrel.sp_align,
    hcsCore.sp_eq.trans hrel.sp_eq, hrel.sp_range, hrel.sp_off_align,
    hrel.d_saved.trans_preserved (SimdCalleePreserved.ofCalleeSaved hcsCore),
    ?_, (fun idx _ hg => by
      dsimp only [FnLiftState.clobberForCall] at hg
      simp only [beq_self_eq_true, ↓reduceIte] at hg
      rw [RegTree.get_mk32] at hg; cases hg),
    ?_, (fun _ hf => by cases hf)⟩
  · intro idx sv hi hget
    obtain ⟨hkept, horig⟩ := clobberForCall_get_some (st := (st.pushCallOp op retCount).2) hrel.depth hget
    obtain ⟨hwf, hden⟩ := hrel.gpr_ok idx sv hi horig
    rw [readReg64_calleeSavedFor_eq hcs hkept]
    exact ⟨symValWf_mono (Nat.le_add_right _ _) hwf, symValDenotes64_mono hpres hwf hden⟩
  · intro id sv hget
    exact symValWf_mono (Nat.le_add_right _ _) (hrel.slots_wf id sv hget)

/-- After a `BL` call returning `retVals` (length `retCount`) with `CalleeSavedPreservedFor flavor rb rb'`,
    `st.clobberForCall flavor` with `nextId := st.nextId + retCount` satisfies `FnStateRel` on `rb'`. -/
theorem fnStateRel_afterCall {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb rb' : MachineRegs}
    {sym : SymId} {argDbs : List Nat} {retCount : Nat} {retVals : List Val} {atomBase : BitVec 64}
    {flavor : AbiFlavor}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hcs : CalleeSavedPreservedFor flavor rb rb')
    (hrlen : retVals.length = retCount) :
    FnStateRel pl lay rb0 ((st.pushCall sym argDbs retCount).2.clobberForCall flavor)
      (retVals.reverse ++ env) rb' atomBase :=
  fnStateRel_afterCallOp (op := .call sym argDbs retCount) hrel hcs hrlen

/-- Metadata invariants for `preserveCalleeSavedDAux`: appends ops monotonically, grows `nextId`,
    and leaves `gpr`, `slots`, `spOff`, `flags`, and `dSaved` untouched. -/
theorem preserveCalleeSavedDAux_meta (vregPre : RegTree (Option Nat)) (mask : BitVec 8) :
    ∀ (cs : List SimdCalleeReg) (st : FnLiftState),
      ∃ d,
        let st' := preserveCalleeSavedDAux vregPre mask cs st
        st'.revOps = d ++ st.revOps ∧
        st.nextId ≤ st'.nextId ∧
        st'.slots = st.slots ∧
        st'.gpr = st.gpr ∧
        st'.spOff = st.spOff ∧
        st'.flags = st.flags ∧
        st'.dSaved = st.dSaved
  | [], _ => ⟨[], rfl, Nat.le_refl _, rfl, rfl, rfl, rfl, rfl⟩
  | c :: rest, st => by
      dsimp only [preserveCalleeSavedDAux]
      by_cases hb : mask.getLsbD c.bitIdx = true
      · simp only [hb, ↓reduceIte]
        cases hv : vregPre.get c.toIdx.toNat with
        | none =>
          dsimp only
          exact preserveCalleeSavedDAux_meta vregPre mask rest st
        | some oldId =>
          dsimp only
          let stA := (st.emit1 .fmov64FromD oldId).2
          let loId := (st.emit1 .fmov64FromD oldId).1
          let stB := (stA.pushOp .undef64).2
          let hiId := (stA.pushOp .undef64).1
          let stC := (stB.emit1 .fmovDFrom64 loId).2
          let v0Id := (stB.emit1 .fmovDFrom64 loId).1
          let stD := (stC.emit2 .fmovHiDFrom64 v0Id hiId).2
          let vNewId := (stC.emit2 .fmovHiDFrom64 v0Id hiId).1
          let st1 : FnLiftState := { stD with vreg := stD.vreg.set (some vNewId) c.toIdx.toNat }
          obtain ⟨dRest, hrev, hle, hsl, hgpr, hsp, hfl, hds⟩ :=
            preserveCalleeSavedDAux_meta vregPre mask rest st1
          refine ⟨dRest ++ [
              .pure .fmovHiDFrom64 [toDeBruijn stC.nextId v0Id, toDeBruijn stC.nextId hiId],
              .pure .fmovDFrom64 [toDeBruijn stB.nextId loId],
              .undef64,
              .pure .fmov64FromD [toDeBruijn st.nextId oldId]], ?_, ?_, hsl, hgpr, hsp, hfl, hds⟩
          · rw [hrev, List.append_assoc]; rfl
          · have h1 : st.nextId ≤ st1.nextId := by
              dsimp only [st1, stD, stC, stB, stA, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]
              omega
            exact Nat.le_trans h1 hle
      · simp only [Bool.eq_false_iff.mpr hb, Bool.false_eq_true, ↓reduceIte]
        exact preserveCalleeSavedDAux_meta vregPre mask rest st

/-- Metadata invariants for `clobberForCall flavor preserveDMask`. -/
theorem clobberForCall_meta (st : FnLiftState) (flavor : AbiFlavor := .sysv)
    (preserveDMask : BitVec 8 := 0#8) :
    ∃ d,
      (st.clobberForCall flavor preserveDMask).revOps = d ++ st.revOps ∧
      st.nextId ≤ (st.clobberForCall flavor preserveDMask).nextId ∧
      (st.clobberForCall flavor preserveDMask).slots = st.slots ∧
      (st.clobberForCall flavor preserveDMask).gpr = maskRegTreeAux (isCalleeSavedGprIdxFor flavor) 0 1 st.gpr ∧
      (st.clobberForCall flavor preserveDMask).spOff = st.spOff ∧
      (st.clobberForCall flavor preserveDMask).flags = none ∧
      (st.clobberForCall flavor preserveDMask).dSaved = st.dSaved := by
  unfold FnLiftState.clobberForCall
  dsimp only
  split
  · exact ⟨[], rfl, Nat.le_refl _, rfl, rfl, rfl, rfl, rfl⟩
  · exact preserveCalleeSavedDAux_meta st.vreg preserveDMask SimdCalleeReg.all _

private theorem reconstruct_v128_lo_hi (v : BitVec 128) :
    ((v.truncate 64).zeroExtend 128 &&& 0xffffffffffffffff#128) |||
      (((v >>> 64).truncate 64).zeroExtend 128 <<< 64) = v := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  have hmask : (0xffffffffffffffff#128).getLsbD i = decide (i < 64) := by
    rw [show (0xffffffffffffffff#128) = BitVec.ofNat 128 (2 ^ 64 - 1) from rfl,
      BitVec.getLsbD_ofNat, Nat.testBit_two_pow_sub_one]
    simp [hi]
  simp only [BitVec.truncate_eq_setWidth,
    BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft,
    BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight, hmask]
  by_cases h64 : i < 64
  · simp [hi, h64]
  · have hsub : i - 64 < 64 := by omega
    have hsub128 : i - 64 < 128 := by omega
    have hadd : 64 + (i - 64) = i := by omega
    simp [hi, h64, hsub, hsub128, hadd]

private theorem simdCalleeReg_lo64_eq {rb rb' : MachineRegs} (hcs : CalleeSavedPreserved rb rb')
    (c : SimdCalleeReg) :
    (rb'.readVReg128 c.toIdx).truncate 64 = (rb.readVReg128 c.toIdx).truncate 64 := by
  cases c
  · exact hcs.d8_eq
  · exact hcs.d9_eq
  · exact hcs.d10_eq
  · exact hcs.d11_eq
  · exact hcs.d12_eq
  · exact hcs.d13_eq
  · exact hcs.d14_eq
  · exact hcs.d15_eq

private theorem preserveCalleeSavedDAux_exec {pl : LinkPlacement} {lay : FrameLayout}
    {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {vregPre : RegTree (Option Nat)} {mask : BitVec 8} {rb rb' : MachineRegs}
    (hcs : CalleeSavedPreserved rb rb') :
    ∀ (cs : List SimdCalleeReg) {st : FnLiftState} {env : List Val}
      {d opsTail : List Op} {P : SepProp} {k : List Val → SepProp → Prop},
      FnStateRel pl lay rb0 st env rb' atomBase →
      (∀ c ∈ cs, ∀ oldId, vregPre.get c.toIdx.toNat = some oldId →
        oldId < st.nextId ∧ envGet env (toDeBruijn st.nextId oldId) = .v128 (rb.readVReg128 c.toIdx)) →
      (preserveCalleeSavedDAux vregPre mask cs st).revOps = d ++ st.revOps →
      wpOps callees (allocaBaseOf lay rb0.sp) (d.reverse ++ opsTail) env P k →
      ∃ env',
        FnStateRel pl lay rb0 (preserveCalleeSavedDAux vregPre mask cs st) env' rb' atomBase ∧
        (∀ id, id < st.nextId →
          envGet env' (toDeBruijn (preserveCalleeSavedDAux vregPre mask cs st).nextId id) =
            envGet env (toDeBruijn st.nextId id)) ∧
        wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k
  | [], st, env, d, opsTail, P, k, hrel, _, hrev, hwp => by
      have hd : d = [] := List.append_cancel_right (hrev.symm.trans rfl)
      subst hd
      exact ⟨env, hrel, fun _ _ => rfl, hwp⟩
  | c :: rest, st, env, d, opsTail, P, k, hrel, hpre, hrev, hwp => by
      dsimp only [preserveCalleeSavedDAux] at hrev ⊢
      by_cases hb : mask.getLsbD c.bitIdx = true
      · simp only [hb, ↓reduceIte] at hrev ⊢
        cases hv : vregPre.get c.toIdx.toNat with
        | none =>
          simp only [hv] at hrev ⊢
          exact preserveCalleeSavedDAux_exec hcs rest hrel
            (fun c' hc' => hpre c' (List.mem_cons_of_mem c hc')) hrev hwp
        | some oldId =>
          simp only [hv] at hrev ⊢
          obtain ⟨hold_lt, hold_val⟩ := hpre c (List.mem_cons_self ..) oldId hv
          let stA := (st.emit1 .fmov64FromD oldId).2
          let loId := (st.emit1 .fmov64FromD oldId).1
          let stB := (stA.pushOp .undef64).2
          let hiId := (stA.pushOp .undef64).1
          let stC := (stB.emit1 .fmovDFrom64 loId).2
          let v0Id := (stB.emit1 .fmovDFrom64 loId).1
          let stD := (stC.emit2 .fmovHiDFrom64 v0Id hiId).2
          let vNewId := (stC.emit2 .fmovHiDFrom64 v0Id hiId).1
          let st1 : FnLiftState := { stD with vreg := stD.vreg.set (some vNewId) c.toIdx.toNat }
          obtain ⟨dRest, hdRest, _, _, _, _, _, _⟩ :=
            preserveCalleeSavedDAux_meta vregPre mask rest st1
          let dStep : List Op := [
            .pure .fmovHiDFrom64 [toDeBruijn stC.nextId v0Id, toDeBruijn stC.nextId hiId],
            .pure .fmovDFrom64 [toDeBruijn stB.nextId loId],
            .undef64,
            .pure .fmov64FromD [toDeBruijn st.nextId oldId]]
          have hdEq : d = dRest ++ dStep :=
            List.append_cancel_right (hrev.symm.trans (by rw [hdRest, List.append_assoc]; rfl))
          subst hdEq
          rw [List.reverse_append, List.append_assoc] at hwp
          dsimp only [dStep, List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
          -- Step 1: fmov64FromD oldId
          have hwp1 := wpOps_pure_inv hwp
          dsimp only [envGetList] at hwp1
          rw [hold_val] at hwp1
          dsimp only [evalPureOp] at hwp1
          let lo64 : BitVec 64 := (rb.readVReg128 c.toIdx).truncate 64
          let envA : List Val := .i64 lo64 :: env
          -- Step 2: undef64 instantiated with upper 64 bits of rb'.readVReg128 c.toIdx
          let hi64 : BitVec 64 := ((rb'.readVReg128 c.toIdx) >>> 64).truncate 64
          have hwp2 := wpOps_undef64_inv hwp1 hi64
          let envB : List Val := .i64 hi64 :: envA
          -- Step 3: fmovDFrom64 loId
          have hwp3 := wpOps_pure_inv hwp2
          have hdb_lo : toDeBruijn stB.nextId loId = 1 := by
            dsimp only [stB, stA, loId, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          dsimp only [envGetList] at hwp3
          rw [hdb_lo] at hwp3
          dsimp only [envGet, envB, envA, evalPureOp, Val.as64] at hwp3
          let v0_128 : BitVec 128 := lo64.zeroExtend 128
          let envC : List Val := .v128 v0_128 :: envB
          -- Step 4: fmovHiDFrom64 v0Id hiId
          have hwp4 := wpOps_pure_inv hwp3
          have hdb_v0 : toDeBruijn stC.nextId v0Id = 0 := by
            dsimp only [stC, stB, stA, v0Id, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          have hdb_hi : toDeBruijn stC.nextId hiId = 1 := by
            dsimp only [stC, stB, stA, hiId, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
          dsimp only [envGetList] at hwp4
          rw [hdb_v0, hdb_hi] at hwp4
          dsimp only [envGet, envC, envB, evalPureOp, Val.as64] at hwp4
          have hv128_eq : (v0_128 &&& 0xffffffffffffffff#128) ||| (hi64.zeroExtend 128 <<< 64) =
              rb'.readVReg128 c.toIdx := by
            dsimp only [v0_128, lo64, hi64]
            rw [← simdCalleeReg_lo64_eq hcs c]
            exact reconstruct_v128_lo_hi (rb'.readVReg128 c.toIdx)
          rw [hv128_eq] at hwp4
          let envD : List Val := .v128 (rb'.readVReg128 c.toIdx) :: envC
          have hrelA := fnStateRel_pushOp hrel (.pure .fmov64FromD [toDeBruijn st.nextId oldId]) (.i64 lo64)
          have hrelB := fnStateRel_pushOp hrelA .undef64 (.i64 hi64)
          have hrelC := fnStateRel_pushOp hrelB (.pure .fmovDFrom64 [toDeBruijn stB.nextId loId]) (.v128 v0_128)
          have hrelD := fnStateRel_pushOp hrelC
            (.pure .fmovHiDFrom64 [toDeBruijn stC.nextId v0Id, toDeBruijn stC.nextId hiId])
            (.v128 (rb'.readVReg128 c.toIdx))
          have hrel1 : FnStateRel pl lay rb0 st1 envD rb' atomBase := by
            refine ⟨hrelD.depth, RegTree.hasDepth_set _ _ hrelD.vdepth, hrelD.slots_len,
              hrelD.len_eq, hrelD.sp_bound, hrelD.sp_align, hrelD.sp_eq, hrelD.sp_range,
              hrelD.sp_off_align, hrelD.d_saved, hrelD.gpr_ok, ?_, hrelD.slots_wf, hrelD.flags_ok⟩
            intro idx id hget
            by_cases heq : idx.toNat = c.toIdx.toNat
            · rw [heq, RegTree.get_set_same_aux] at hget
              injection hget with hid; subst hid
              have hidx_eq : idx = c.toIdx := BitVec.eq_of_toNat_eq heq
              subst hidx_eq
              refine ⟨by dsimp only [st1, stD, stC, stB, stA, vNewId, FnLiftState.emit2, FnLiftState.emit1, FnLiftState.pushOp]; omega, ?_⟩
              have hdb_new : toDeBruijn st1.nextId vNewId = 0 := by
                dsimp only [st1, stD, stC, stB, stA, vNewId, FnLiftState.emit2, FnLiftState.emit1, FnLiftState.pushOp, toDeBruijn]; omega
              rw [hdb_new]
            · dsimp only [st1] at hget
              have hvdepthD : stD.vreg.HasDepth 5 := hrelD.vdepth
              rw [RegTree.get_set_ne (some vNewId) hvdepthD c.toIdx.isLt idx.isLt (Ne.symm heq)] at hget
              exact hrelD.vreg_ok idx id hget
          have hpres01 : ∀ id, id < st.nextId →
              envGet envD (toDeBruijn st1.nextId id) = envGet env (toDeBruijn st.nextId id) := by
            intro id hid
            have h1 := envGet_cons_succ (.v128 (rb'.readVReg128 c.toIdx)) envC (st.nextId + 3) id (by omega)
            have h2 := envGet_cons_succ (.v128 v0_128) envB (st.nextId + 2) id (by omega)
            have h3 := envGet_cons_succ (.i64 hi64) envA (st.nextId + 1) id (by omega)
            have h4 := envGet_cons_succ (.i64 lo64) env st.nextId id hid
            have hst1_next : st1.nextId = st.nextId + 4 := rfl
            rw [hst1_next]
            exact (h1.trans (h2.trans (h3.trans h4)))
          have hpre1 : ∀ c' ∈ rest, ∀ oid, vregPre.get c'.toIdx.toNat = some oid →
              oid < st1.nextId ∧ envGet envD (toDeBruijn st1.nextId oid) = .v128 (rb.readVReg128 c'.toIdx) := by
            intro c' hc' oid hoid
            obtain ⟨hlt', hval'⟩ := hpre c' (List.mem_cons_of_mem c hc') oid hoid
            have hst1_next : st1.nextId = st.nextId + 4 := rfl
            exact ⟨by omega, (hpres01 oid hlt').trans hval'⟩
          obtain ⟨env', hrel', hpres1', hwp'⟩ :=
            preserveCalleeSavedDAux_exec hcs rest hrel1 hpre1 hdRest hwp4
          refine ⟨env', hrel', ?_, hwp'⟩
          intro id hid
          have hlt1 : id < st1.nextId := by
            dsimp only [st1, stD, stC, stB, stA, FnLiftState.emit2, FnLiftState.emit1, FnLiftState.pushOp]; omega
          exact (hpres1' id hlt1).trans (hpres01 id hid)
      · simp only [Bool.eq_false_iff.mpr hb, Bool.false_eq_true, ↓reduceIte] at hrev ⊢
        exact preserveCalleeSavedDAux_exec hcs rest hrel
          (fun c' hc' => hpre c' (List.mem_cons_of_mem c hc')) hrev hwp

/-- After a call op returning `retVals` (length `retCount`) with `CalleeSavedPreservedFor flavor rb rb'`,
    execute any `preserveDMask` reconstruction ops emitted by `clobberForCall flavor preserveDMask`
    and return the resulting `env'` satisfying `FnStateRel` on `rb'`. -/
theorem fnClobberForCall_preserveD_exec {pl : LinkPlacement} {lay : FrameLayout}
    {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {st1 : FnLiftState} {op : Op} {retCount : Nat} {flavor : AbiFlavor} {preserveDMask : BitVec 8}
    {env1 : List Val} {retVals : List Val} {rb rb' : MachineRegs}
    {dPres opsTail : List Op} {P : SepProp} {k : List Val → SepProp → Prop}
    (hrel1 : FnStateRel pl lay rb0 st1 env1 rb atomBase)
    (hcs : CalleeSavedPreservedFor flavor rb rb')
    (hrlen : retVals.length = retCount)
    (hrev : ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask).revOps =
      dPres ++ (op :: st1.revOps))
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (dPres.reverse ++ opsTail) (retVals.reverse ++ env1) P k) :
    ∃ env3,
      FnStateRel pl lay rb0 ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask) env3 rb' atomBase ∧
      (∀ id, id < st1.nextId + retCount →
        envGet env3 (toDeBruijn ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask).nextId id) =
          envGet (retVals.reverse ++ env1) (toDeBruijn (st1.nextId + retCount) id)) ∧
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env3 P k := by
  have hrel0 : FnStateRel pl lay rb0 ((st1.pushCallOp op retCount).2.clobberForCall flavor 0#8)
      (retVals.reverse ++ env1) rb' atomBase :=
    fnStateRel_afterCallOp hrel1 hcs hrlen
  dsimp only [FnLiftState.clobberForCall] at hrel0
  simp only [beq_self_eq_true, ↓reduceIte] at hrel0
  unfold FnLiftState.clobberForCall at hrev ⊢
  dsimp only at hrev ⊢
  by_cases hm : (preserveDMask == 0#8) = true
  · simp only [hm, ↓reduceIte] at hrev ⊢
    have hd : dPres = [] := List.append_cancel_right (hrev.symm.trans rfl)
    subst hd
    exact ⟨retVals.reverse ++ env1, hrel0, fun _ _ => rfl, hwp⟩
  · have hmf : (preserveDMask == 0#8) = false := Bool.eq_false_iff.mpr hm
    simp only [hmf, Bool.false_eq_true, ↓reduceIte] at hrev ⊢
    have hpres01 : ∀ id, id < st1.nextId →
        envGet (retVals.reverse ++ env1) (toDeBruijn (st1.nextId + retCount) id) =
          envGet env1 (toDeBruijn st1.nextId id) := by
      intro id hlt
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
    have hpreV : ∀ c ∈ SimdCalleeReg.all, ∀ oldId,
        (st1.pushCallOp op retCount).2.vreg.get c.toIdx.toNat = some oldId →
        oldId < st1.nextId + retCount ∧
        envGet (retVals.reverse ++ env1) (toDeBruijn (st1.nextId + retCount) oldId) =
          .v128 (rb.readVReg128 c.toIdx) := by
      intro c _ oldId hget
      obtain ⟨hlt, hval⟩ := hrel1.vreg_ok c.toIdx oldId hget
      exact ⟨by omega, (hpres01 oldId hlt).trans hval⟩
    exact preserveCalleeSavedDAux_exec (CalleeSavedPreservedFor.toSysv hcs)
      SimdCalleeReg.all hrel0 hpreV hrev hwp

/-! ## 5. `liftFnAddrMode_run` -/

private noncomputable def liftFnAddrModeOffsetFallback_run
    {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {rn : Reg} {imm : BitVec 64}
    {addrId : Nat} {wb? : Option (Reg × Nat)}
    (hvalid : lay.checkValid = true)
    (h : (do
        let (baseId, st1) ← st.readReg64 lay rn
        if imm == 0#64 then some (baseId, none, st1)
        else
          let (immId, st2) := st1.emit0 (.const64 imm)
          let (addrId, st3) := st2.emit2 .add64 baseId immId
          some (addrId, none, st3)) = some (addrId, wb?, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      addrId < st'.nextId ∧
      envGet env' (toDeBruijn st'.nextId addrId) = .i64 (rb.readReg64 rn + imm) ∧
      wb? = none) := by
  simp only [Option.bind_eq_bind] at h
  cases hr : st.readReg64 lay rn with
  | none => simp [hr] at h
  | some p =>
    rcases p with ⟨baseId, st1⟩
    simp only [hr, Option.bind_some] at h
    by_cases hz : (imm == 0#64) = true
    · simp only [hz, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      have himm : imm = 0#64 := beq_iff_eq.mp hz
      subst himm
      refine (fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) hvalid hr).map fun env' ⟨hlt, hv⟩ => ?_
      refine ⟨hlt, ?_, rfl⟩
      simpa using hv
    · have hf : (imm == 0#64) = false := Bool.eq_false_iff.mpr hz
      simp only [hf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      let r2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const64 imm)
      let r3 := fnEmit2_run (pl := pl) lay callees rb0 (st1.emit0 (.const64 imm)).2 rb .add64 baseId
        (st1.emit0 (.const64 imm)).1
      refine ((r1.bind r2).bind r3).map fun env' ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hpres1⟩, ⟨hilt, hiv⟩⟩, hpres2⟩, hadd⟩ => ?_
      have hblt2 : baseId < (st1.emit0 (.const64 imm)).2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
      have hbv2 : envGet env2 (toDeBruijn (st1.emit0 (.const64 imm)).2.nextId baseId) = .i64 (rb.readReg64 rn) :=
        (hpres1 baseId hblt).trans hbv
      have hbv3 : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId baseId) =
          .i64 (rb.readReg64 rn) := (hpres2 baseId hblt2).trans hbv2
      have hiv3 : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId (st1.emit0 (.const64 imm)).1) =
          .i64 imm := (hpres2 _ hilt).trans (by simpa [evalPureOp] using hiv)
      refine ⟨hadd.1, ?_, rfl⟩
      have heq := hadd.2 _ _ (fun _ => hbv3) (fun _ => hiv3) hblt2 hilt
      simpa [evalPureOp, Val.as64] using heq

/-- Run `liftFnAddrMode`, producing the exact `evalAddrModePure` EA and optional writeback value. -/
noncomputable def liftFnAddrMode_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st st' : FnLiftState} {rb : MachineRegs} {addr : AddrMode}
    {addrId : Nat} {wb? : Option (Reg × Nat)}
    (hvalid : lay.checkValid = true)
    (h : liftFnAddrMode lay st addr = some (addrId, wb?, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      addrId < st'.nextId ∧
      envGet env' (toDeBruijn st'.nextId addrId) = .i64 (evalAddrModePure rb addr).1 ∧
      match wb?, (evalAddrModePure rb addr).2 with
      | none, none => True
      | some (r, wbId), some (r', wbVal) =>
          r = r' ∧ r ≠ Reg.sp ∧ wbId < st'.nextId ∧
          envGet env' (toDeBruijn st'.nextId wbId) = Val.i64 wbVal
      | _, _ => False) := by
  cases addr with
  | Offset rn imm | UnscaledOffset rn imm =>
    simp only [liftFnAddrMode] at h
    cases hsym : st.readRegSym rn with
    | some sv =>
      simp only [hsym] at h
      cases sv with
      | entrySp baseOff =>
        simp only at h
        split at h
        · exact (liftFnAddrModeOffsetFallback_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h).map
            fun _ ⟨hlt, hget, hwb⟩ => by subst hwb; exact ⟨hlt, by simpa [evalAddrModePure] using hget, trivial⟩
        · cases hmat : materializeEntrySp lay st (baseOff + imm.toInt) with
          | none =>
            simp only [hmat] at h
            exact (liftFnAddrModeOffsetFallback_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h).map
              fun _ ⟨hlt, hget, hwb⟩ => by subst hwb; exact ⟨hlt, by simpa [evalAddrModePure] using hget, trivial⟩
          | some p =>
            rcases p with ⟨aId, st1⟩
            simp only [hmat, Option.some.injEq, Prod.mk.injEq] at h
            obtain ⟨rfl, rfl, rfl⟩ := h
            have pr := materializeEntrySp_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hmat
            exact {
              delta := pr.delta, revOps_eq := pr.revOps_eq, nextId_le := pr.nextId_le,
              spOff_eq := pr.spOff_eq, slots_eq := pr.slots_eq,
              run := fun env P rest k hrel hwp => by
                have hrn_eq : rb.readReg64 rn = rb0.sp + BitVec.ofInt 64 baseOff := by
                  cases rn with
                  | sp =>
                    simp only [FnLiftState.readRegSym, Option.some.injEq, SymVal.entrySp.injEq] at hsym
                    subst hsym
                    exact hrel.sp_eq
                  | xzr => simp [FnLiftState.readRegSym] at hsym
                  | gpr idx =>
                    unfold FnLiftState.readRegSym at hsym
                    by_cases hlt : idx.toNat < 31
                    · simp only [decide_eq_true hlt, ↓reduceIte] at hsym
                      exact (hrel.gpr_ok idx (.entrySp baseOff) hlt hsym).2
                    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hsym; cases hsym
                have hea : rb.readReg64 rn + imm =
                    rb0.sp + BitVec.ofInt 64 (baseOff + imm.toInt) := by
                  rw [hrn_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
                obtain ⟨env', hrel', hpres, ⟨hlt, hget⟩, hk⟩ := pr.run env P rest k hrel hwp
                refine ⟨env', hrel', hpres, ⟨hlt, ?_, trivial⟩, hk⟩
                simpa [evalAddrModePure, hea] using hget }
      | ssa _ _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
        exact (liftFnAddrModeOffsetFallback_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h).map
          fun _ ⟨hlt, hget, hwb⟩ => by subst hwb; exact ⟨hlt, by simpa [evalAddrModePure] using hget, trivial⟩
    | none =>
      simp only [hsym] at h
      exact (liftFnAddrModeOffsetFallback_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h).map
        fun _ ⟨hlt, hget, hwb⟩ => by subst hwb; exact ⟨hlt, by simpa [evalAddrModePure] using hget, trivial⟩
  | PreIndex rn imm =>
    simp only [liftFnAddrMode, Option.bind_eq_bind] at h
    by_cases hsp : (rn == .sp) = true
    · simp [hsp] at h
    · have hspf : (rn == .sp) = false := Bool.eq_false_iff.mpr hsp
      have hne : rn ≠ .sp := fun heq => hsp (by subst heq; decide)
      simp only [hspf, Bool.false_eq_true, ↓reduceIte] at h
      cases hr : st.readReg64 lay rn with
      | none => simp [hr] at h
      | some p =>
        rcases p with ⟨baseId, st1⟩
        simp only [hr, Option.bind_some, Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨rfl, rfl, rfl⟩ := h
        let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
        let r2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const64 imm)
        let r3 := fnEmit2_run (pl := pl) lay callees rb0 (st1.emit0 (.const64 imm)).2 rb .add64 baseId
          (st1.emit0 (.const64 imm)).1
        refine ((r1.bind r2).bind r3).map fun env' ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hpres1⟩, ⟨hilt, hiv⟩⟩, hpres2⟩, hadd⟩ => ?_
        have hblt2 : baseId < (st1.emit0 (.const64 imm)).2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
        have hbv3 : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId baseId) =
            .i64 (rb.readReg64 rn) := (hpres2 baseId hblt2).trans ((hpres1 baseId hblt).trans hbv)
        have hiv3 : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId (st1.emit0 (.const64 imm)).1) =
            .i64 imm := (hpres2 _ hilt).trans (by simpa [evalPureOp] using hiv)
        have heq := hadd.2 _ _ (fun _ => hbv3) (fun _ => hiv3) hblt2 hilt
        have heq' : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId
            ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).1) =
            .i64 (rb.readReg64 rn + imm) := by
          simpa [evalPureOp, Val.as64] using heq
        exact ⟨hadd.1, by simpa [evalAddrModePure] using heq', ⟨rfl, hne, hadd.1, by simpa [evalAddrModePure] using heq'⟩⟩
  | PostIndex rn imm =>
    simp only [liftFnAddrMode, Option.bind_eq_bind] at h
    by_cases hsp : (rn == .sp) = true
    · simp [hsp] at h
    · have hspf : (rn == .sp) = false := Bool.eq_false_iff.mpr hsp
      have hne : rn ≠ .sp := fun heq => hsp (by subst heq; decide)
      simp only [hspf, Bool.false_eq_true, ↓reduceIte] at h
      cases hr : st.readReg64 lay rn with
      | none => simp [hr] at h
      | some p =>
        rcases p with ⟨baseId, st1⟩
        simp only [hr, Option.bind_some, Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨rfl, rfl, rfl⟩ := h
        let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
        let r2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const64 imm)
        let r3 := fnEmit2_run (pl := pl) lay callees rb0 (st1.emit0 (.const64 imm)).2 rb .add64 baseId
          (st1.emit0 (.const64 imm)).1
        refine ((r1.bind r2).bind r3).map fun env' ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hpres1⟩, ⟨hilt, hiv⟩⟩, hpres2⟩, hadd⟩ => ?_
        have hblt2 : baseId < (st1.emit0 (.const64 imm)).2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
        have hblt3 : baseId < ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId :=
          Nat.lt_of_lt_of_le hblt2 r3.nextId_le
        have hbv3 : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId baseId) =
            .i64 (rb.readReg64 rn) := (hpres2 baseId hblt2).trans ((hpres1 baseId hblt).trans hbv)
        have hiv3 : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId (st1.emit0 (.const64 imm)).1) =
            .i64 imm := (hpres2 _ hilt).trans (by simpa [evalPureOp] using hiv)
        have heq := hadd.2 _ _ (fun _ => hbv3) (fun _ => hiv3) hblt2 hilt
        have heq' : envGet env' (toDeBruijn ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).2.nextId
            ((st1.emit0 (.const64 imm)).2.emit2 .add64 baseId (st1.emit0 (.const64 imm)).1).1) =
            .i64 (rb.readReg64 rn + imm) := by
          simpa [evalPureOp, Val.as64] using heq
        exact ⟨hblt3, by simpa [evalAddrModePure] using hbv3, ⟨rfl, hne, hadd.1, by simpa [evalAddrModePure] using heq'⟩⟩
  | RegOffset rn rm ext shiftAmt =>
    simp only [liftFnAddrMode, Option.bind_eq_bind] at h
    cases ext with
    | UXTB | UXTH | SXTB | SXTH => simp at h
    | UXTX | SXTX =>
      by_cases hle : shiftAmt ≤ 4
      · simp only [decide_eq_true hle, ↓reduceIte] at h
        cases hr1 : st.readReg64 lay rn with
        | none => simp [hr1] at h
        | some p1 =>
          rcases p1 with ⟨baseId, st1⟩
          simp only [hr1, Option.bind_some] at h
          cases hr2 : st1.readReg64 lay rm with
          | none => simp [hr2] at h
          | some p2 =>
            rcases p2 with ⟨rmId, st2⟩
            simp only [hr2, Option.bind_some] at h
            by_cases hz : (shiftAmt == 0) = true
            · simp only [hz, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              obtain ⟨rfl, rfl, rfl⟩ := h
              have hsh0 : shiftAmt = 0 := beq_iff_eq.mp hz
              subst hsh0
              let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
              let r2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
              let r3 := fnEmit2_run (pl := pl) lay callees rb0 st2 rb .add64 baseId rmId
              refine ((r1.bind r2).bind r3).map fun env' ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hpres1⟩, ⟨holt, hov⟩⟩, hpres2⟩, hadd⟩ => ?_
              have hblt2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
              have hbv3 : envGet env' (toDeBruijn (st2.emit2 .add64 baseId rmId).2.nextId baseId) =
                  .i64 (rb.readReg64 rn) := (hpres2 baseId hblt2).trans ((hpres1 baseId hblt).trans hbv)
              have hov3 : envGet env' (toDeBruijn (st2.emit2 .add64 baseId rmId).2.nextId rmId) =
                  .i64 (rb.readReg64 rm) := (hpres2 rmId holt).trans hov
              have heq := hadd.2 _ _ (fun _ => hbv3) (fun _ => hov3) hblt2 holt
              refine ⟨hadd.1, ?_, trivial⟩
              simpa [evalAddrModePure, Arm64.extendVal, evalPureOp, Val.as64] using heq
            · have hzf : (shiftAmt == 0) = false := Bool.eq_false_iff.mpr hz
              simp only [hzf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              obtain ⟨rfl, rfl, rfl⟩ := h
              let p3 := st2.emit1 (.shl64Imm shiftAmt) rmId
              let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
              let r2 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
              let r3 := fnEmit1_run (pl := pl) lay callees rb0 st2 rb (.shl64Imm shiftAmt) rmId
              let r4 := fnEmit2_run (pl := pl) lay callees rb0 p3.2 rb .add64 baseId p3.1
              refine (((r1.bind r2).bind r3).bind r4).map fun env'
                  ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hp1⟩, ⟨hmlt, hmv⟩⟩, hp2⟩, ⟨hslt, hsv⟩⟩, hp3⟩, hadd⟩ => ?_
              have hblt2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
              have hblt3 : baseId < p3.2.nextId := Nat.lt_of_lt_of_le hblt2 r3.nextId_le
              have hbv4 := (hp3 baseId hblt3).trans ((hp2 baseId hblt2).trans ((hp1 baseId hblt).trans hbv))
              have hsv3 : envGet env3 (toDeBruijn p3.2.nextId p3.1) = .i64 (rb.readReg64 rm <<< shiftAmt) := by
                have := hsv _ (fun _ => (hp2 rmId hmlt).trans hmv) hmlt
                have hmod : shiftAmt % 64 = shiftAmt := Nat.mod_eq_of_lt (by omega)
                simpa [evalPureOp, Val.as64, hmod] using this
              have hsv4 := (hp3 p3.1 hslt).trans hsv3
              have heq := hadd.2 _ _ (fun _ => hbv4) (fun _ => hsv4) hblt3 hslt
              refine ⟨hadd.1, ?_, trivial⟩
              simpa [evalAddrModePure, Arm64.extendVal, evalPureOp, Val.as64] using heq
      · simp only [decide_eq_false hle, Bool.false_eq_true, ↓reduceIte] at h; cases h
    | UXTW =>
      by_cases hle : shiftAmt ≤ 4
      · simp only [decide_eq_true hle, ↓reduceIte] at h
        cases hr1 : st.readReg64 lay rn with
        | none => simp [hr1] at h
        | some p1 =>
          rcases p1 with ⟨baseId, st1⟩
          simp only [hr1, Option.bind_some] at h
          cases hr2 : st1.readReg32 rm with
          | none => simp [hr2] at h
          | some p2 =>
            rcases p2 with ⟨idx32Id, st2⟩
            simp only [hr2, Option.bind_some] at h
            let p3 := st2.emit1 .zext32to64 idx32Id
            by_cases hz : (shiftAmt == 0) = true
            · simp only [hz, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              obtain ⟨rfl, rfl, rfl⟩ := h
              have hsh0 : shiftAmt = 0 := beq_iff_eq.mp hz
              subst hsh0
              let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
              let r2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
              let r3 := fnEmit1_run (pl := pl) lay callees rb0 st2 rb .zext32to64 idx32Id
              let r4 := fnEmit2_run (pl := pl) lay callees rb0 p3.2 rb .add64 baseId p3.1
              refine (((r1.bind r2).bind r3).bind r4).map fun env' ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hp1⟩, ⟨hilt, hiv⟩⟩, hp2⟩, ⟨helt, hev⟩⟩, hp3⟩, hadd⟩ => ?_
              have hblt2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
              have hblt3 : baseId < p3.2.nextId := Nat.lt_of_lt_of_le hblt2 r3.nextId_le
              have hbv4 := (hp3 baseId hblt3).trans ((hp2 baseId hblt2).trans ((hp1 baseId hblt).trans hbv))
              have hev3 : envGet env3 (toDeBruijn p3.2.nextId p3.1) = .i64 ((rb.readReg32 rm).zeroExtend 64) := by
                have := hev _ (fun _ => (hp2 idx32Id hilt).trans hiv) hilt
                simpa [evalPureOp, Val.as32] using this
              have hev4 := (hp3 p3.1 helt).trans hev3
              have heq := hadd.2 _ _ (fun _ => hbv4) (fun _ => hev4) hblt3 helt
              refine ⟨hadd.1, ?_, trivial⟩
              simpa [evalAddrModePure, Arm64.extendVal, MachineRegs.readReg32, evalPureOp, Val.as64] using heq
            · have hzf : (shiftAmt == 0) = false := Bool.eq_false_iff.mpr hz
              simp only [hzf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              obtain ⟨rfl, rfl, rfl⟩ := h
              let p4 := p3.2.emit1 (.shl64Imm shiftAmt) p3.1
              let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
              let r2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
              let r3 := fnEmit1_run (pl := pl) lay callees rb0 st2 rb .zext32to64 idx32Id
              let r4 := fnEmit1_run (pl := pl) lay callees rb0 p3.2 rb (.shl64Imm shiftAmt) p3.1
              let r5 := fnEmit2_run (pl := pl) lay callees rb0 p4.2 rb .add64 baseId p4.1
              refine ((((r1.bind r2).bind r3).bind r4).bind r5).map fun env'
                  ⟨⟨env4, ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hp1⟩, ⟨hilt, hiv⟩⟩, hp2⟩, ⟨helt, hev⟩⟩, hp3⟩, ⟨hslt, hsv⟩⟩, hp4⟩, hadd⟩ => ?_
              have hblt2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
              have hblt3 : baseId < p3.2.nextId := Nat.lt_of_lt_of_le hblt2 r3.nextId_le
              have hblt4 : baseId < p4.2.nextId := Nat.lt_of_lt_of_le hblt3 r4.nextId_le
              have hbv5 := (hp4 baseId hblt4).trans ((hp3 baseId hblt3).trans ((hp2 baseId hblt2).trans ((hp1 baseId hblt).trans hbv)))
              have hev3 : envGet env3 (toDeBruijn p3.2.nextId p3.1) = .i64 ((rb.readReg32 rm).zeroExtend 64) := by
                have := hev _ (fun _ => (hp2 idx32Id hilt).trans hiv) hilt
                simpa [evalPureOp, Val.as32] using this
              have hsv4 : envGet env4 (toDeBruijn p4.2.nextId p4.1) = .i64 (((rb.readReg32 rm).zeroExtend 64) <<< shiftAmt) := by
                have := hsv _ (fun _ => (hp3 p3.1 helt).trans hev3) helt
                have hmod : shiftAmt % 64 = shiftAmt := Nat.mod_eq_of_lt (by omega)
                simpa [evalPureOp, Val.as64, hmod] using this
              have hsv5 := (hp4 p4.1 hslt).trans hsv4
              have heq := hadd.2 _ _ (fun _ => hbv5) (fun _ => hsv5) hblt4 hslt
              refine ⟨hadd.1, ?_, trivial⟩
              simpa [evalAddrModePure, Arm64.extendVal, MachineRegs.readReg32, evalPureOp, Val.as64] using heq
      · simp only [decide_eq_false hle, Bool.false_eq_true, ↓reduceIte] at h; cases h
    | SXTW =>
      by_cases hle : shiftAmt ≤ 4
      · simp only [decide_eq_true hle, ↓reduceIte] at h
        cases hr1 : st.readReg64 lay rn with
        | none => simp [hr1] at h
        | some p1 =>
          rcases p1 with ⟨baseId, st1⟩
          simp only [hr1, Option.bind_some] at h
          cases hr2 : st1.readReg32 rm with
          | none => simp [hr2] at h
          | some p2 =>
            rcases p2 with ⟨idx32Id, st2⟩
            simp only [hr2, Option.bind_some] at h
            let p3 := st2.emit1 .sext32to64 idx32Id
            by_cases hz : (shiftAmt == 0) = true
            · simp only [hz, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              obtain ⟨rfl, rfl, rfl⟩ := h
              have hsh0 : shiftAmt = 0 := beq_iff_eq.mp hz
              subst hsh0
              let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
              let r2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
              let r3 := fnEmit1_run (pl := pl) lay callees rb0 st2 rb .sext32to64 idx32Id
              let r4 := fnEmit2_run (pl := pl) lay callees rb0 p3.2 rb .add64 baseId p3.1
              refine (((r1.bind r2).bind r3).bind r4).map fun env' ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hp1⟩, ⟨hilt, hiv⟩⟩, hp2⟩, ⟨helt, hev⟩⟩, hp3⟩, hadd⟩ => ?_
              have hblt2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
              have hblt3 : baseId < p3.2.nextId := Nat.lt_of_lt_of_le hblt2 r3.nextId_le
              have hbv4 := (hp3 baseId hblt3).trans ((hp2 baseId hblt2).trans ((hp1 baseId hblt).trans hbv))
              have hev3 : envGet env3 (toDeBruijn p3.2.nextId p3.1) = .i64 ((rb.readReg32 rm).signExtend 64) := by
                have := hev _ (fun _ => (hp2 idx32Id hilt).trans hiv) hilt
                simpa [evalPureOp, Val.as32] using this
              have hev4 := (hp3 p3.1 helt).trans hev3
              have heq := hadd.2 _ _ (fun _ => hbv4) (fun _ => hev4) hblt3 helt
              refine ⟨hadd.1, ?_, trivial⟩
              simpa [evalAddrModePure, Arm64.extendVal, MachineRegs.readReg32, evalPureOp, Val.as64] using heq
            · have hzf : (shiftAmt == 0) = false := Bool.eq_false_iff.mpr hz
              simp only [hzf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              obtain ⟨rfl, rfl, rfl⟩ := h
              let p4 := p3.2.emit1 (.shl64Imm shiftAmt) p3.1
              let r1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
              let r2 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr2
              let r3 := fnEmit1_run (pl := pl) lay callees rb0 st2 rb .sext32to64 idx32Id
              let r4 := fnEmit1_run (pl := pl) lay callees rb0 p3.2 rb (.shl64Imm shiftAmt) p3.1
              let r5 := fnEmit2_run (pl := pl) lay callees rb0 p4.2 rb .add64 baseId p4.1
              refine ((((r1.bind r2).bind r3).bind r4).bind r5).map fun env'
                  ⟨⟨env4, ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨hblt, hbv⟩, hp1⟩, ⟨hilt, hiv⟩⟩, hp2⟩, ⟨helt, hev⟩⟩, hp3⟩, ⟨hslt, hsv⟩⟩, hp4⟩, hadd⟩ => ?_
              have hblt2 : baseId < st2.nextId := Nat.lt_of_lt_of_le hblt r2.nextId_le
              have hblt3 : baseId < p3.2.nextId := Nat.lt_of_lt_of_le hblt2 r3.nextId_le
              have hblt4 : baseId < p4.2.nextId := Nat.lt_of_lt_of_le hblt3 r4.nextId_le
              have hbv5 := (hp4 baseId hblt4).trans ((hp3 baseId hblt3).trans ((hp2 baseId hblt2).trans ((hp1 baseId hblt).trans hbv)))
              have hev3 : envGet env3 (toDeBruijn p3.2.nextId p3.1) = .i64 ((rb.readReg32 rm).signExtend 64) := by
                have := hev _ (fun _ => (hp2 idx32Id hilt).trans hiv) hilt
                simpa [evalPureOp, Val.as32] using this
              have hsv4 : envGet env4 (toDeBruijn p4.2.nextId p4.1) = .i64 (((rb.readReg32 rm).signExtend 64) <<< shiftAmt) := by
                have := hsv _ (fun _ => (hp3 p3.1 helt).trans hev3) helt
                have hmod : shiftAmt % 64 = shiftAmt := Nat.mod_eq_of_lt (by omega)
                simpa [evalPureOp, Val.as64, hmod] using this
              have hsv5 := (hp4 p4.1 hslt).trans hsv4
              have heq := hadd.2 _ _ (fun _ => hbv5) (fun _ => hsv5) hblt4 hslt
              refine ⟨hadd.1, ?_, trivial⟩
              simpa [evalAddrModePure, Arm64.extendVal, MachineRegs.readReg32, evalPureOp, Val.as64] using heq
      · simp only [decide_eq_false hle, Bool.false_eq_true, ↓reduceIte] at h; cases h

end VDec.Lift
