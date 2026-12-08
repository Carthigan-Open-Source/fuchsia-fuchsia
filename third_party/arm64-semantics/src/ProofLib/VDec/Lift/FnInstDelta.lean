/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnAluArithSound

/-!
# Function-Level Op-Delta Soundness (`VDec.Lift.FnInstDelta`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `liftFnInst_delta`: every `liftFnInst` appends ops monotonically to `st.revOps`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 4. Op-Delta Lemma (`liftFnInst_delta`) & Master Dispatcher (`liftFnInst_sound`) -/

theorem liftStackProbeStep_delta {lay : FrameLayout} {st st' : FnLiftState} {probeOff : Int}
    (hvalid : lay.checkValid = true)
    (hlift : liftStackProbeStep lay st probeOff = some st') :
    ∃ delta, st'.revOps = delta ++ st.revOps := by
  unfold liftStackProbeStep at hlift
  split at hlift
  · cases hlift
  · dsimp only at hlift
    cases hres : resolveDirectPrivateSlot lay .sp { st with spOff := probeOff } 0#64 8 with
    | some slotId =>
      rw [hres] at hlift
      obtain ⟨hwr, _, _, _⟩ := fnSetLoc_meta hlift
      exact ⟨[], by simpa using hwr⟩
    | none =>
      rw [hres] at hlift; dsimp only at hlift
      split at hlift
      · simp only [Option.some.injEq] at hlift; subst hlift
        exact ⟨[], rfl⟩
      · cases hmat : materializeEntrySp lay st probeOff with
        | none => simp [hmat] at hlift
        | some p =>
          rcases p with ⟨addrId, st1⟩
          simp only [hmat, bind, Option.bind, Option.some.injEq] at hlift
          subst hlift
          have pr := materializeEntrySp_run (pl := default) (callees := emptyCalleeEnv)
            (rb0 := default) (rb := default) hvalid hmat
          exact fnDelta_cons _ (fnDelta_cons _ ⟨_, pr.revOps_eq⟩)

theorem liftStackProbeLoopAux_delta {lay : FrameLayout} {stepBytes : Nat} :
    ∀ {k : Nat} {st st' : FnLiftState},
      lay.checkValid = true →
      liftStackProbeLoopAux lay stepBytes k st = some st' →
      ∃ delta, st'.revOps = delta ++ st.revOps
  | 0, _, _, _, hlift => by
      simp only [liftStackProbeLoopAux, Option.some.injEq] at hlift
      subst hlift; exact ⟨[], rfl⟩
  | k + 1, st, st', hvalid, hlift => by
      unfold liftStackProbeLoopAux at hlift
      cases hstep : liftStackProbeStep lay st (st.spOff - Int.ofNat stepBytes) with
      | none => rw [hstep] at hlift; cases hlift
      | some st1 =>
        rw [hstep] at hlift; dsimp only [bind, Option.bind] at hlift
        obtain ⟨d1, hd1⟩ := liftStackProbeStep_delta hvalid hstep
        obtain ⟨d2, hd2⟩ := liftStackProbeLoopAux_delta hvalid hlift
        exact ⟨d2 ++ d1, by rw [hd2, hd1, List.append_assoc]⟩

private theorem liftFnAddSubImmGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {w : RegWidth} {op : AddSubOp} {rd rn : Reg} {imm12 : BitVec 12} {shift12 : Bool}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnAddSubImmGen lay st w op rd rn imm12 shift12 = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnAddSubImmGen at hlift
  cases w with
  | W64 =>
    cases hr : st.readReg64 lay rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
        ⟨_, (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr).revOps_eq⟩
      obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hlift
      rw [hwr]
      cases op <;> simp only [FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
      all_goals repeat (first | exact hbase | apply fnDelta_cons)
  | W32 =>
    cases hr : st.readReg32 rn with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
      have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
        ⟨_, (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr).revOps_eq⟩
      obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hlift
      rw [hwr]
      cases op <;> simp only [FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
      all_goals repeat (first | exact hbase | apply fnDelta_cons)

private theorem liftFnLogicalShiftGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {w : RegWidth} {op : LogicalOp} {rd rn rm : Reg} {sh : ShiftType} {amt : Nat}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLogicalShiftGen lay st w op rd rn rm sh amt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLogicalShiftGen at hlift
  cases w with
  | W64 =>
    cases hr1 : st.readReg64 lay rn with
    | none => simp [hr1] at hlift
    | some p1 =>
      rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
      cases hr2 : st1.readReg64 lay rm with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hlift
        cases hsh : liftFnShiftImm st2 .W64 sh amt vm0 (allowRor := true) with
        | none => simp [hsh] at hlift
        | some p3 =>
          rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hlift
          have pr := ((fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
            (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)).bind
            (liftFnShiftImm_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hsh)
          have hbase : ∃ d, st3.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
          cases op
          all_goals
            obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hlift
            rw [hwr]; simp only [FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]
            repeat (first | exact hbase | apply fnDelta_cons)
  | W32 =>
    cases hr1 : st.readReg32 rn with
    | none => simp [hr1] at hlift
    | some p1 =>
      rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
      cases hr2 : st1.readReg32 rm with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hlift
        cases hsh : liftFnShiftImm st2 .W32 sh amt vm0 (allowRor := true) with
        | none => simp [hsh] at hlift
        | some p3 =>
          rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hlift
          have pr := ((fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
            (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)).bind
            (liftFnShiftImm_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hsh)
          have hbase : ∃ d, st3.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
          cases op
          all_goals
            obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hlift
            rw [hwr]; simp only [FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]
            repeat (first | exact hbase | apply fnDelta_cons)

private theorem liftFnLdrGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {rw : RegWidth} {mw : MemWidth} {signed : Bool} {rt : Reg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLdrGen lay st rw mw signed rt addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLdrGen at hlift
  cases ha : liftFnAddrMode lay st addr with
  | none => simp [ha] at hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
      ⟨_, (liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha).revOps_eq⟩
    cases wb? with
    | none =>
      dsimp only at hlift
      obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hlift
      rw [hwr]; exact fnDelta_cons _ hbase
    | some wbp =>
      rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hlift
      split at hlift
      · cases hlift
      · cases hw1 : (st1.pushOp _).2.writeGpr wbReg (.ssa wbId .i64) with
        | none => rw [hw1] at hlift; cases hlift
        | some st3 =>
          rw [hw1] at hlift; dsimp only at hlift
          obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
          obtain ⟨h1', _, _, _, _⟩ := fnWriteGpr_meta hw1
          rw [h1, h1']; exact fnDelta_cons _ hbase

private theorem liftFnStrGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {mw : MemWidth} {rt : Reg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnStrGen lay st mw rt addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnStrGen at hlift
  cases ha : liftFnAddrMode lay st addr with
  | none => simp [ha] at hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
    have hfin : ∀ (wb_opt : Option (Reg × Nat)) {st2 : FnLiftState} {valId : Nat},
        wb_opt = wb? →
        (∃ d, st2.revOps = d ++ st.revOps) →
        (match wb_opt with
          | none => some (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId)))
          | some (wbReg, wbId) => if rt == wbReg then none else
              (st2.pushEffect (.store mw (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId))).writeGpr wbReg (.ssa wbId .i64)) = some st' →
        ∃ delta, st'.revOps = delta ++ st.revOps := by
      intro wb_opt st2 valId hwb_eq hbase hf
      subst hwb_eq
      cases wb_opt with
      | none => simp only [Option.some.injEq] at hf; subst hf; exact fnDelta_cons _ hbase
      | some wbp =>
        rcases wbp with ⟨wbReg, wbId⟩; dsimp only at hf
        split at hf
        · cases hf
        · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hf
          rw [h1]; exact fnDelta_cons _ hbase
    cases mw with
    | X64 =>
      dsimp only at hlift
      cases hv : st1.readReg64OrUndef lay rt with
      | none => simp [hv] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hv] at hlift
        have pr := prA.bind (fnReadReg64OrUndef_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hv)
        exact hfin wb? rfl ⟨_, pr.revOps_eq⟩ hlift
    | W32 | H16 | B8 =>
      dsimp only at hlift
      cases hv : st1.readReg32OrUndef rt with
      | none => simp [hv] at hlift
      | some pv =>
        rcases pv with ⟨valId, st2⟩; simp only [hv] at hlift
        have pr := prA.bind (fnReadReg32OrUndef_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hv)
        exact hfin wb? rfl ⟨_, pr.revOps_eq⟩ hlift

private theorem fnWriteGprPair_delta {st0 st' : FnLiftState} {rt1 rt2 : Reg} {sv1 sv2 : SymVal}
    {wb? : Option (Reg × Nat)} {base : FnLiftState}
    (hbase : ∃ d, st0.revOps = d ++ base.revOps)
    (hlift : (do
      let st3 ← match wb? with
        | none => some st0
        | some (wbReg, wbId) =>
            if rt1 == wbReg || rt2 == wbReg then none
            else st0.writeGpr wbReg (.ssa wbId .i64)
      let st4 ← st3.writeGpr rt1 sv1
      st4.writeGpr rt2 sv2) = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ base.revOps := by
  cases wb? with
  | none =>
    dsimp only [bind, Option.bind] at hlift
    cases hw1 : st0.writeGpr rt1 sv1 with
    | none => simp [hw1] at hlift
    | some st4 =>
      simp only [hw1] at hlift
      obtain ⟨hr1, _, _, _, _⟩ := fnWriteGpr_meta hw1
      obtain ⟨hr2, _, _, _, _⟩ := fnWriteGpr_meta hlift
      rw [hr2, hr1]; exact hbase
  | some wbp =>
    rcases wbp with ⟨wbReg, wbId⟩
    dsimp only [bind, Option.bind] at hlift
    split at hlift
    · cases hlift
    · cases hwb : st0.writeGpr wbReg (.ssa wbId .i64) with
      | none => simp [hwb] at hlift
      | some st3 =>
        simp only [hwb] at hlift
        cases hw1 : st3.writeGpr rt1 sv1 with
        | none => simp [hw1] at hlift
        | some st4 =>
          simp only [hw1] at hlift
          obtain ⟨h0, _, _, _, _⟩ := fnWriteGpr_meta hwb
          obtain ⟨hr1, _, _, _, _⟩ := fnWriteGpr_meta hw1
          obtain ⟨hr2, _, _, _, _⟩ := fnWriteGpr_meta hlift
          rw [hr2, hr1, h0]; exact hbase

private theorem fnWriteWbOpt_delta {st0 st' : FnLiftState} {wb? : Option (Reg × Nat)}
    {base : FnLiftState}
    (hbase : ∃ d, st0.revOps = d ++ base.revOps)
    (hlift : (match wb? with
      | none => some st0
      | some (wbReg, wbId) => st0.writeGpr wbReg (.ssa wbId .i64)) = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ base.revOps := by
  cases wb? with
  | none => simp only [Option.some.injEq] at hlift; subst hlift; exact hbase
  | some wbp =>
    rcases wbp with ⟨wbReg, wbId⟩
    obtain ⟨h0, _, _, _, _⟩ := fnWriteGpr_meta hlift
    rw [h0]; exact hbase

private theorem liftFnLdpGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {rt1 rt2 : Reg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLdpGen lay st rt1 rt2 addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLdpGen at hlift
  split at hlift
  · cases hlift
  · cases ha : liftFnAddrMode lay st addr with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
      have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
      exact fnWriteGprPair_delta (fnDelta_cons _ ⟨_, prA.revOps_eq⟩) hlift

private theorem liftFnLdpGen32_delta {lay : FrameLayout} {st st' : FnLiftState}
    {rt1 rt2 : Reg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLdpGen32 lay st rt1 rt2 addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLdpGen32 at hlift
  split at hlift
  · cases hlift
  · cases ha : liftFnAddrMode lay st addr with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
      have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
      refine fnWriteGprPair_delta ?_ hlift
      simp only [FnLiftState.emit1, FnLiftState.pushOp]
      repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)

private theorem liftFnLdpGenSW_delta {lay : FrameLayout} {st st' : FnLiftState}
    {rt1 rt2 : Reg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLdpGenSW lay st rt1 rt2 addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLdpGenSW at hlift
  split at hlift
  · cases hlift
  · cases ha : liftFnAddrMode lay st addr with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
      have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
      refine fnWriteGprPair_delta ?_ hlift
      simp only [FnLiftState.emit1, FnLiftState.pushOp]
      repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)

private theorem liftFnStpGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {rt1 rt2 : Reg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnStpGen lay st rt1 rt2 addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnStpGen at hlift
  cases ha : liftFnAddrMode lay st addr with
  | none => simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    cases hr1 : st1.readReg64OrUndef lay rt1 with
    | none => simp [hr1] at hlift
    | some p1 =>
      rcases p1 with ⟨v1Id, st2⟩; simp only [hr1] at hlift
      cases hr2 : st2.readReg64OrUndef lay rt2 with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨v2Id, st3⟩; simp only [hr2] at hlift
        have pr := ((liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha).bind
          (fnReadReg64OrUndef_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1)).bind
          (fnReadReg64OrUndef_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
        exact fnWriteWbOpt_delta (fnDelta_cons _ ⟨_, pr.revOps_eq⟩) hlift

private theorem liftFnStpGen32_delta {lay : FrameLayout} {st st' : FnLiftState}
    {rt1 rt2 : Reg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnStpGen32 lay st rt1 rt2 addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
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
      cases ha : liftFnAddrMode lay p6.2 addr with
      | none => simp [p6, p5, p4, p2, ha] at hlift
      | some pa =>
        rcases pa with ⟨addrId, wb?, stA⟩; simp only [p6, p5, p4, p2, ha] at hlift
        have pr1 := fnReadReg32OrUndef_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1
        have pr2 := fnEmit1_run (pl := default) lay emptyCalleeEnv default st1 default .zext32to64 v1Id
        have pr3 := fnReadReg32OrUndef_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2
        have pr4 := fnEmit1_run (pl := default) lay emptyCalleeEnv default st3 default .zext32to64 v2Id
        have pr5 := fnEmit1_run (pl := default) lay emptyCalleeEnv default p4.2 default (.shl64Imm 32) p4.1
        have pr6 := fnEmit2_run (pl := default) lay emptyCalleeEnv default p5.2 default .or64 p2.1 p5.1
        have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
        have prAll := (((((pr1.bind pr2).bind pr3).bind pr4).bind pr5).bind pr6).bind prA
        exact fnWriteWbOpt_delta (fnDelta_cons _ ⟨_, prAll.revOps_eq⟩) hlift

private theorem fnWriteVreg_delta {st st' : FnLiftState} {vd : VReg} {id : Nat}
    {st0 : FnLiftState}
    (hbase : ∃ delta, st.revOps = delta ++ st0.revOps)
    (hw : st.writeVreg vd id = some st') :
    ∃ delta, st'.revOps = delta ++ st0.revOps := by
  obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hw
  rw [h1]; exact hbase

private theorem applyWbOpt_delta {st st' st0 : FnLiftState} {wb? : Option (Reg × Nat)}
    (hbase : ∃ delta, st.revOps = delta ++ st0.revOps)
    (hw : applyWbOpt st wb? = some st') :
    ∃ delta, st'.revOps = delta ++ st0.revOps := by
  unfold applyWbOpt at hw
  exact fnWriteWbOpt_delta hbase hw

private theorem liftFnSimdMemAddr_delta {lay : FrameLayout} {st st' : FnLiftState}
    {rn : Reg} {postIdx : Bool} {rm : VReg} {stepBytes : Nat}
    {addrId : Nat} {wb? : Option (Reg × Nat)}
    (hvalid : lay.checkValid = true)
    (h : liftFnSimdMemAddr lay st rn postIdx rm stepBytes = some (addrId, wb?, st')) :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnSimdMemAddr at h
  by_cases hsp : (postIdx && rn == .sp) = true
  · simp [hsp] at h
  · simp only [hsp, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at h
    cases hr : st.readReg64 lay rn with
    | none => simp [hr] at h
    | some p1 =>
      rcases p1 with ⟨baseId, st1⟩; simp only [hr] at h
      have pr1 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
      cases postIdx with
      | false =>
        simp only [Bool.not_false, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨_, _, rfl⟩ := h
        exact ⟨_, pr1.revOps_eq⟩
      | true =>
        simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
        by_cases hrm : (rm == 31#5) = true
        · simp only [hrm, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
          obtain ⟨_, _, rfl⟩ := h
          simp only [FnLiftState.emit2, FnLiftState.emit0, FnLiftState.pushOp]
          exact fnDelta_cons _ (fnDelta_cons _ ⟨_, pr1.revOps_eq⟩)
        · simp only [hrm, Bool.false_eq_true, ↓reduceIte] at h
          cases hr2 : st1.readReg64 lay (Reg.fromZRBits rm) with
          | none => simp [hr2] at h
          | some p2 =>
            rcases p2 with ⟨incId, st2⟩; simp only [hr2, Option.some.injEq, Prod.mk.injEq] at h
            obtain ⟨_, _, rfl⟩ := h
            have pr2 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2
            have pr := pr1.bind pr2
            simp only [FnLiftState.emit2, FnLiftState.pushOp]
            exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩

private theorem liftFnSimdLdSt1Multi_delta {lay : FrameLayout} {st st' : FnLiftState}
    {isLoad q : Bool} {nregs : Nat} {rn : Reg} {postIdx : Bool} {rm vt : VReg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnSimdLdSt1Multi lay st isLoad q nregs rn postIdx rm vt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnSimdLdSt1Multi at hlift
  by_cases hn : (!(nregs == 1 || nregs == 2 || nregs == 3 || nregs == 4)) = true
  · simp [hn] at hlift
  · have hn' : nregs = 1 ∨ nregs = 2 ∨ nregs = 3 ∨ nregs = 4 := by
      simp only [Bool.not_eq_true', Bool.or_eq_false_iff, beq_eq_false_iff_ne] at hn
      by_cases h1 : nregs = 1; · exact .inl h1
      by_cases h2 : nregs = 2; · exact .inr (.inl h2)
      by_cases h3 : nregs = 3; · exact .inr (.inr (.inl h3))
      by_cases h4 : nregs = 4; · exact .inr (.inr (.inr h4))
      exact absurd ⟨⟨⟨h1, h2⟩, h3⟩, h4⟩ hn
    simp only [hn, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hlift
    cases ha : liftFnSimdMemAddr lay st rn postIdx rm (nregs * (if q then 16 else 8)) with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha] at hlift
      have hbase := liftFnSimdMemAddr_delta hvalid ha
      cases isLoad with
      | true =>
        simp only [↓reduceIte] at hlift
        cases hwb : applyWbOpt (st1.pushCallOp (.loadVecN q nregs (toDeBruijn st1.nextId addrId)) nregs).2 wb? with
        | none => simp [hwb] at hlift
        | some st3 =>
          simp only [hwb] at hlift
          have h3 := applyWbOpt_delta (fnDelta_cons _ hbase) hwb
          rcases hn' with rfl | rfl | rfl | rfl
          all_goals
            simp only [FnLiftState.writeVreg, Option.some.injEq] at hlift
            subst hlift; exact h3
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at hlift
        rcases hn' with rfl | rfl | rfl | rfl
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some _ => simp only [hv0] at hlift; exact applyWbOpt_delta (fnDelta_cons _ hbase) hlift
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some _ =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some _ => simp only [hv0, hv1] at hlift; exact applyWbOpt_delta (fnDelta_cons _ hbase) hlift
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some _ =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some _ =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some _ => simp only [hv0, hv1, hv2] at hlift; exact applyWbOpt_delta (fnDelta_cons _ hbase) hlift
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some _ =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some _ =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some _ =>
                cases hv3 : st1.readVreg (vt + 3#5) with
                | none => simp [hv0, hv1, hv2, hv3] at hlift
                | some _ => simp only [hv0, hv1, hv2, hv3] at hlift; exact applyWbOpt_delta (fnDelta_cons _ hbase) hlift

private theorem liftFnSimdLdStMulti_delta {lay : FrameLayout} {st st' : FnLiftState}
    {isLoad q : Bool} {size : BitVec 2} {selem : Nat} {rn : Reg} {postIdx : Bool} {rm vt : VReg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnSimdLdStMulti lay st isLoad q size selem rn postIdx rm vt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnSimdLdStMulti at hlift
  by_cases hc : ((size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4)) = true
  · simp only [hc, ↓reduceIte] at hlift; cases hlift
  · have hselem : selem = 2 ∨ selem = 3 ∨ selem = 4 := by
      simp only [Bool.or_eq_true, Bool.not_eq_true', not_or] at hc
      have hne := hc.2
      simp only [Bool.or_eq_false_iff, beq_eq_false_iff_ne] at hne
      by_cases h2 : selem = 2; · exact .inl h2
      by_cases h3 : selem = 3; · exact .inr (.inl h3)
      by_cases h4 : selem = 4; · exact .inr (.inr h4)
      exact absurd ⟨⟨h2, h3⟩, h4⟩ hne
    simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hlift
    cases ha : liftFnSimdMemAddr lay st rn postIdx rm (selem * (if q then 16 else 8)) with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha] at hlift
      have hbase := liftFnSimdMemAddr_delta hvalid ha
      cases isLoad with
      | true =>
        simp only [↓reduceIte] at hlift
        have hldFin : ∀ (st3 : FnLiftState) (f : FnLiftState → Option FnLiftState),
            (∃ d, st3.revOps = d ++ st.revOps) →
            (∀ s4 s5, f s4 = some s5 → s5.revOps = s4.revOps) →
            (applyWbOpt st3 wb? >>= f) = some st' →
            ∃ d, st'.revOps = d ++ st.revOps := by
          intro st3 f h3 hf hdo
          cases hwb : applyWbOpt st3 wb? with
          | none => simp [hwb] at hdo
          | some st4 =>
            simp only [hwb, bind, Option.bind] at hdo
            have ⟨d, hd⟩ := applyWbOpt_delta h3 hwb
            exact ⟨d, (hf st4 st' hdo).trans hd⟩
        rcases hselem with rfl | rfl | rfl
        all_goals
          refine hldFin _ _ ?_ (fun s4 s5 hs => by
            simp only [FnLiftState.writeVreg, Option.some.injEq] at hs
            subst hs; rfl) hlift
          simp only [emitMany, FnLiftState.pushOp, FnLiftState.pushCallOp]
          repeat (first | exact hbase | apply fnDelta_cons)
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at hlift
        rcases hselem with rfl | rfl | rfl
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some _ =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some _ =>
              simp only [hv0, hv1] at hlift
              refine applyWbOpt_delta ?_ hlift
              simp only [emitMany, FnLiftState.pushOp, FnLiftState.pushEffect]
              repeat (first | exact hbase | apply fnDelta_cons)
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some _ =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some _ =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some _ =>
                simp only [hv0, hv1, hv2] at hlift
                refine applyWbOpt_delta ?_ hlift
                simp only [emitMany, FnLiftState.pushOp, FnLiftState.pushEffect]
                repeat (first | exact hbase | apply fnDelta_cons)
        · cases hv0 : st1.readVreg vt with
          | none => simp [hv0] at hlift
          | some _ =>
            cases hv1 : st1.readVreg (vt + 1#5) with
            | none => simp [hv0, hv1] at hlift
            | some _ =>
              cases hv2 : st1.readVreg (vt + 2#5) with
              | none => simp [hv0, hv1, hv2] at hlift
              | some _ =>
                cases hv3 : st1.readVreg (vt + 3#5) with
                | none => simp [hv0, hv1, hv2, hv3] at hlift
                | some _ =>
                  simp only [hv0, hv1, hv2, hv3] at hlift
                  refine applyWbOpt_delta ?_ hlift
                  simp only [emitMany, FnLiftState.pushOp, FnLiftState.pushEffect]
                  repeat (first | exact hbase | apply fnDelta_cons)

private theorem liftFnSimdLd1r_delta {lay : FrameLayout} {st st' : FnLiftState}
    {q : Bool} {size : BitVec 2} {rn : Reg} {postIdx : Bool} {rm vt : VReg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnSimdLd1r lay st q size rn postIdx rm vt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnSimdLd1r at hlift
  cases ha : liftFnSimdMemAddr lay st rn postIdx rm (MemWidth.ofBits size).bytes with
  | none => simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    have hbase := liftFnSimdMemAddr_delta hvalid ha
    let s2 := ((st1.pushOp (.load (MemWidth.ofBits size) false true (toDeBruijn st1.nextId addrId))).2.emit1
        (.simdReplicate q (MemWidth.ofBits size))
        (st1.pushOp (.load (MemWidth.ofBits size) false true (toDeBruijn st1.nextId addrId))).1).2
    have h3 : ∃ d, s2.revOps = d ++ st.revOps := by
      simp only [s2, FnLiftState.emit1, FnLiftState.pushOp]
      exact fnDelta_cons _ (fnDelta_cons _ hbase)
    cases hwb : applyWbOpt s2 wb? with
    | none => simp [s2, hwb] at hlift
    | some st4 =>
      simp only [s2, hwb, FnLiftState.writeVreg, Option.some.injEq] at hlift
      subst hlift
      have ⟨d, hd⟩ := applyWbOpt_delta h3 hwb
      exact ⟨d, hd⟩

private theorem liftFnSimdLd4r_delta {lay : FrameLayout} {st st' : FnLiftState}
    {q : Bool} {size : BitVec 2} {rn : Reg} {postIdx : Bool} {rm vt : VReg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnSimdLd4r lay st q size rn postIdx rm vt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnSimdLd4r at hlift
  cases ha : liftFnSimdMemAddr lay st rn postIdx rm (4 * (MemWidth.ofBits size).bytes) with
  | none => simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    have hbase := liftFnSimdMemAddr_delta hvalid ha
    have hfin : ∀ (p2 : List Nat × FnLiftState),
        (∃ d, p2.2.revOps = d ++ st.revOps) →
        (let s0 := (emitMany p2.2 (.simdLd4rLane q size 0) p2.1).2
         let s1 := (emitMany s0 (.simdLd4rLane q size 1) p2.1).2
         let s2 := (emitMany s1 (.simdLd4rLane q size 2) p2.1).2
         let s3 := (emitMany s2 (.simdLd4rLane q size 3) p2.1).2
         do
           let st4 ← applyWbOpt s3 wb?
           let s4 ← st4.writeVreg vt (emitMany p2.2 (.simdLd4rLane q size 0) p2.1).1
           let s5 ← s4.writeVreg (vt + 1#5) (emitMany s0 (.simdLd4rLane q size 1) p2.1).1
           let s6 ← s5.writeVreg (vt + 2#5) (emitMany s1 (.simdLd4rLane q size 2) p2.1).1
           s6.writeVreg (vt + 3#5) (emitMany s2 (.simdLd4rLane q size 3) p2.1).1) = some st' →
        ∃ d, st'.revOps = d ++ st.revOps := by
      intro p2 h2 hf
      dsimp only [bind, Option.bind] at hf
      let s3 := (emitMany (emitMany (emitMany (emitMany p2.2 (.simdLd4rLane q size 0) p2.1).2
          (.simdLd4rLane q size 1) p2.1).2
          (.simdLd4rLane q size 2) p2.1).2
          (.simdLd4rLane q size 3) p2.1).2
      have h3 : ∃ d, s3.revOps = d ++ st.revOps := by
        simp only [s3, emitMany, FnLiftState.pushOp]
        exact fnDelta_cons _ (fnDelta_cons _ (fnDelta_cons _ (fnDelta_cons _ h2)))
      cases hwb : applyWbOpt s3 wb? with
      | none => simp [s3, hwb] at hf
      | some st4 =>
        simp only [s3, hwb, FnLiftState.writeVreg, Option.some.injEq] at hf
        subst hf
        have ⟨d, hd⟩ := applyWbOpt_delta h3 hwb
        exact ⟨d, hd⟩
    rcases size with ⟨⟨val, hlt⟩⟩
    match val, hlt with
    | 0, _ | 1, _ | 2, _ | 3, _ =>
      exact hfin _ (fnDelta_cons _ hbase) hlift

private theorem liftFnSimdLdSt1Single_delta {lay : FrameLayout} {st st' : FnLiftState}
    {isLoad q postIdx : Bool} {rm : VReg} {opcode : BitVec 3} {sBit : Bool}
    {size : BitVec 2} {rn : Reg} {vt : VReg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnSimdLdSt1Single lay st isLoad q postIdx rm opcode sBit size rn vt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnSimdLdSt1Single at hlift
  by_cases hv : (!Arm64.validSimdLdSt1Single opcode sBit size) = true
  · simp [hv] at hlift
  · simp only [hv, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hlift
    cases ha : liftFnSimdMemAddr lay st rn postIdx rm (simdLdSt1SingleMemWidth opcode size).bytes with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha] at hlift
      have hbase := liftFnSimdMemAddr_delta hvalid ha
      cases isLoad with
      | true =>
        simp only [↓reduceIte] at hlift
        cases hrv : st1.readVreg vt with
        | none => simp [hrv] at hlift
        | some oldV =>
          simp only [hrv] at hlift
          have h3 : ∃ d,
              ((st1.pushOp (.load (simdLdSt1SingleMemWidth opcode size) false true (toDeBruijn st1.nextId addrId))).2.emit2
                (.simdSetLane (simdLdSt1SingleMemWidth opcode size).bytes (Arm64.simdLdSt1SingleLaneIdx q opcode sBit size))
                oldV
                (st1.pushOp (.load (simdLdSt1SingleMemWidth opcode size) false true (toDeBruijn st1.nextId addrId))).1).2.revOps =
              d ++ st.revOps := by
            simp only [FnLiftState.emit2, FnLiftState.pushOp]
            exact fnDelta_cons _ (fnDelta_cons _ hbase)
          cases hwb : applyWbOpt ((st1.pushOp (.load (simdLdSt1SingleMemWidth opcode size) false true (toDeBruijn st1.nextId addrId))).2.emit2
              (.simdSetLane (simdLdSt1SingleMemWidth opcode size).bytes (Arm64.simdLdSt1SingleLaneIdx q opcode sBit size))
              oldV
              (st1.pushOp (.load (simdLdSt1SingleMemWidth opcode size) false true (toDeBruijn st1.nextId addrId))).1).2 wb? with
          | none => simp [hwb] at hlift
          | some st4 =>
            simp only [hwb, FnLiftState.writeVreg, Option.some.injEq] at hlift
            subst hlift
            have ⟨d, hd⟩ := applyWbOpt_delta h3 hwb
            exact ⟨d, hd⟩
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at hlift
        cases hrv : st1.readVreg vt with
        | none => simp [hrv] at hlift
        | some vId =>
          simp only [hrv] at hlift
          refine applyWbOpt_delta ?_ hlift
          simp only [FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushEffect]
          exact fnDelta_cons _ (fnDelta_cons _ hbase)

private theorem liftFnFmovGprVec_delta {lay : FrameLayout} {st st' : FnLiftState}
    {flavor : AbiFlavor}
    {sf : Bool} {ftype rmode : BitVec 2} {opcode : BitVec 3} {rn rd : VReg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInst lay st { inst := .fmovGprVec sf ftype rmode opcode rn rd, reloc := .none } flavor = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · cases hr : st.readVreg rn with
    | none => simp [hr] at hlift
    | some vnId =>
      simp only [hr] at hlift; obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
      rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
  · split at hlift
    · cases hr : st.readVreg rn with
      | none => simp [hr] at hlift
      | some vnId =>
        simp only [hr] at hlift; obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
        rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
    · split at hlift
      · cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
        | none => simp [hr] at hlift
        | some p =>
          rcases p with ⟨rnId, st1⟩; simp only [hr] at hlift
          obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
          rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
      · split at hlift
        · cases hr : st.readVreg rn with
          | none => simp [hr] at hlift
          | some vnId =>
            simp only [hr] at hlift; obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
            rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
        · split at hlift
          · cases hr : st.readReg32 (Reg.fromZRBits rn) with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨rnId, st1⟩; simp only [hr] at hlift
              obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
              have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · split at hlift
            · cases hv : st.readVreg rd with
              | none => simp [hv] at hlift
              | some vdId =>
                simp only [hv] at hlift
                cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
                | none => simp [hr] at hlift
                | some p =>
                  rcases p with ⟨rnId, st1⟩; simp only [hr] at hlift
                  obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
                  have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
                  rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
            · cases hlift

private theorem liftFnSimdImmShift_delta {lay : FrameLayout} {st st' : FnLiftState}
    {flavor : AbiFlavor}
    {q op : Bool} {immh : BitVec 4} {immb : BitVec 3} {opc : BitVec 5} {rn rd : VReg}
    (hlift : liftFnInst lay st { inst := .simdImmShift q op immh immb opc rn rd, reloc := .none } flavor = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · cases hm : evalSimdMoviImm? q op immh immb opc rn with
    | some c128 =>
      simp only [hm] at hlift; obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
      rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
    | none =>
      simp only [hm] at hlift
      split at hlift
      · cases hv : st.readVreg rd with
        | none => simp [hv] at hlift
        | some vdId =>
          simp only [hv, bind, Option.bind] at hlift
          obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
          rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
      · cases hlift
  · split at hlift
    · cases hlift
    · split at hlift
      · cases hr1 : st.readVreg rn with
        | none => simp [hr1] at hlift
        | some vnId =>
          cases hr2 : st.readVreg rd with
          | none => simp [hr1, hr2] at hlift
          | some vdId =>
            simp only [hr1, hr2, bind, Option.bind] at hlift
            obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
            rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
      · cases hr1 : st.readVreg rn with
        | none => simp [hr1] at hlift
        | some vnId =>
          simp only [hr1, bind, Option.bind] at hlift
          obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
          rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩

private theorem liftFnSimdInsDup_delta {lay : FrameLayout} {st st' : FnLiftState}
    {flavor : AbiFlavor}
    {q op : Bool} {imm5 : BitVec 5} {imm4 : BitVec 4} {rn rd : VReg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInst lay st { inst := .simdInsDup q op imm5 imm4 rn rd, reloc := .none } flavor = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · cases hr : st.readReg32 (Reg.fromZRBits rn) with
    | none => simp [hr] at hlift
    | some p =>
      rcases p with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
      obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
      rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
  · split at hlift
    · cases hlift
    · split at hlift
      · cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
        | none => simp [hr] at hlift
        | some p =>
          rcases p with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
          obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
          rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
      · split at hlift
        · cases hr : st.readVreg rn with
          | none => simp [hr] at hlift
          | some vnId =>
            simp only [hr, bind, Option.bind] at hlift
            obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
            rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
        · split at hlift
          · cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
              cases hv : st1.readVreg rd with
              | none => simp [hv] at hlift
              | some vdId =>
                simp only [hv] at hlift
                obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
                have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · split at hlift
            · cases hr : st.readVreg rn with
              | none => simp [hr] at hlift
              | some vnId =>
                simp only [hr, bind, Option.bind] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
            · split at hlift
              · cases hr : st.readVreg rn with
                | none => simp [hr] at hlift
                | some vnId =>
                  simp only [hr, bind, Option.bind] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                  rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
              · split at hlift
                · cases hr1 : st.readVreg rn with
                  | none => simp [hr1] at hlift
                  | some vnId =>
                    cases hr2 : st.readVreg rd with
                    | none => simp [hr1, hr2] at hlift
                    | some vdId =>
                      simp only [hr1, hr2, bind, Option.bind] at hlift
                      obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
                      rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
                · cases hlift

private theorem liftFnSimdAlu_delta {lay : FrameLayout} {st st' : FnLiftState}
    {flavor : AbiFlavor} {inst : Instr}
    (hlift : liftFnInst lay st { inst := inst, reloc := .none } flavor = some st')
    (hk : (∃ q u s rm o rn rd, inst = .simdThreeSame q u s rm o rn rd) ∨
          (∃ q u s o rn rd, inst = .simdTwoRegMisc q u s o rn rd) ∨
          (∃ q u s o rn rd, inst = .simdAcrossLanes q u s o rn rd) ∨
          (∃ q s rm o rn rd, inst = .simdPermute q s rm o rn rd) ∨
          (∃ q rm i rn rd, inst = .simdExt q rm i rn rd) ∨
          (∃ q rm l t rn rd, inst = .simdTbl q rm l t rn rd) ∨
          (∃ q u s rm o rn rd, inst = .simdThreeDiff q u s rm o rn rd) ∨
          (∃ i rn rd, inst = .simdDupScalar i rn rd) ∨
          (∃ rn rd, inst = .simdAddpScalar rn rd) ∨
          (∃ sh rn rd, inst = .simdShlScalar sh rn rd) ∨
          (∃ q b rm rn rd, inst = .simdPmull q b rm rn rd)) :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  have h1 : ∀ {op : PureOp} {rn rd : VReg},
      (do let vnId ← st.readVreg rn; let (resId, st1) := st.emit1 op vnId; st1.writeVreg rd resId) = some st' →
      ∃ delta, st'.revOps = delta ++ st.revOps := by
    intro op rn rd h; dsimp only [bind, Option.bind] at h
    cases hr : st.readVreg rn with
    | none => simp [hr] at h
    | some _ => simp only [hr] at h; exact fnWriteVreg_delta (fnDelta_cons _ ⟨[], rfl⟩) h
  have h2 : ∀ {op : PureOp} {rn rm rd : VReg},
      (do let vnId ← st.readVreg rn; let vmId ← st.readVreg rm; let (resId, st1) := st.emit2 op vnId vmId; st1.writeVreg rd resId) = some st' →
      ∃ delta, st'.revOps = delta ++ st.revOps := by
    intro op rn rm rd h; dsimp only [bind, Option.bind] at h
    cases hr1 : st.readVreg rn with
    | none => simp [hr1] at h
    | some _ =>
      cases hr2 : st.readVreg rm with
      | none => simp [hr1, hr2] at h
      | some _ => simp only [hr1, hr2] at h; exact fnWriteVreg_delta (fnDelta_cons _ ⟨[], rfl⟩) h
  have h3 : ∀ {op : PureOp} {rn rm rd : VReg},
      (do let vnId ← st.readVreg rn; let vmId ← st.readVreg rm; let vdId ← st.readVreg rd; let (resId, st1) := st.emit3 op vnId vmId vdId; st1.writeVreg rd resId) = some st' →
      ∃ delta, st'.revOps = delta ++ st.revOps := by
    intro op rn rm rd h; dsimp only [bind, Option.bind] at h
    cases hr1 : st.readVreg rn with
    | none => simp [hr1] at h
    | some _ =>
      cases hr2 : st.readVreg rm with
      | none => simp [hr1, hr2] at h
      | some _ =>
        cases hr3 : st.readVreg rd with
        | none => simp [hr1, hr2, hr3] at h
        | some _ => simp only [hr1, hr2, hr3] at h; exact fnWriteVreg_delta (fnDelta_cons _ ⟨[], rfl⟩) h
  rcases hk with ⟨q, u, size, rm, opcode, rn, rd, rfl⟩ |
    ⟨q, u, size, opcode, rn, rd, rfl⟩ |
    ⟨q, u, size, opcode, rn, rd, rfl⟩ |
    ⟨q, size, rm, opcode, rn, rd, rfl⟩ |
    ⟨q, rm, imm4, rn, rd, rfl⟩ |
    ⟨q, rm, len, isTbx, rn, rd, rfl⟩ |
    ⟨q, u, size, rm, opcode, rn, rd, rfl⟩ |
    ⟨imm5, rn, rd, rfl⟩ |
    ⟨rn, rd, rfl⟩ |
    ⟨shift, rn, rd, rfl⟩ |
    ⟨q, is64, rm, rn, rd, rfl⟩
  · unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · exact h2 hlift
    · split at hlift
      · cases hlift
      · split at hlift
        · exact h3 hlift
        · exact h2 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · exact h1 hlift
    · split at hlift
      · cases hlift
      · split at hlift
        · exact h2 hlift
        · exact h1 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · exact h1 hlift
    · split at hlift
      · cases hlift
      · exact h1 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · exact h2 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · exact h2 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift
    have htblFin : ∀ (len' : BitVec 2) (tblIds : List Nat),
        (do
          let vmId ← st.readVreg rm
          let (resId, st1) ←
            if isTbx then
              do
                let vdId ← st.readVreg rd
                some (emitMany st (.simdTbl q len' isTbx) (tblIds ++ [vmId, vdId]))
            else
              some (emitMany st (.simdTbl q len' isTbx) (tblIds ++ [vmId]))
          st1.writeVreg rd resId) = some st' →
        ∃ delta, st'.revOps = delta ++ st.revOps := by
      intro len' tblIds hf
      cases hrm : st.readVreg rm with
      | none => simp [hrm] at hf
      | some vmId =>
        simp only [hrm, bind, Option.bind] at hf
        cases isTbx with
        | false =>
          simp only [Bool.false_eq_true, ↓reduceIte, FnLiftState.writeVreg, Option.some.injEq] at hf
          subst hf; exact fnDelta_cons _ ⟨[], rfl⟩
        | true =>
          simp only [↓reduceIte] at hf
          cases hvd : st.readVreg rd with
          | none => simp [hvd] at hf
          | some vdId =>
            simp only [hvd, FnLiftState.writeVreg, Option.some.injEq] at hf
            subst hf; exact fnDelta_cons _ ⟨[], rfl⟩
    have hlen : len = 0#2 ∨ len = 1#2 ∨ len = 2#2 ∨ len = 3#2 := by bv_omega
    rcases hlen with rfl | rfl | rfl | rfl
    · cases h0 : st.readVreg rn with
      | none => simp [h0] at hlift
      | some t0 => simp only [h0, bind, Option.bind] at hlift; exact htblFin 0#2 [t0] hlift
    · cases h0 : st.readVreg rn with
      | none => simp [h0] at hlift
      | some t0 =>
        cases h1' : st.readVreg (rn + 1#5) with
        | none => simp [h0, h1'] at hlift
        | some t1 => simp only [h0, h1', bind, Option.bind] at hlift; exact htblFin 1#2 [t0, t1] hlift
    · cases h0 : st.readVreg rn with
      | none => simp [h0] at hlift
      | some t0 =>
        cases h1' : st.readVreg (rn + 1#5) with
        | none => simp [h0, h1'] at hlift
        | some t1 =>
          cases h2' : st.readVreg (rn + 2#5) with
          | none => simp [h0, h1', h2'] at hlift
          | some t2 => simp only [h0, h1', h2', bind, Option.bind] at hlift; exact htblFin 2#2 [t0, t1, t2] hlift
    · cases h0 : st.readVreg rn with
      | none => simp [h0] at hlift
      | some t0 =>
        cases h1' : st.readVreg (rn + 1#5) with
        | none => simp [h0, h1'] at hlift
        | some t1 =>
          cases h2' : st.readVreg (rn + 2#5) with
          | none => simp [h0, h1', h2'] at hlift
          | some t2 =>
            cases h3' : st.readVreg (rn + 3#5) with
            | none => simp [h0, h1', h2', h3'] at hlift
            | some t3 =>
              simp only [h0, h1', h2', h3', bind, Option.bind] at hlift
              exact htblFin 3#2 [t0, t1, t2, t3] hlift
  · unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · split at hlift
      · exact h3 hlift
      · exact h2 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · exact h1 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift; exact h1 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift; exact h1 hlift
  · unfold liftFnInst at hlift; dsimp only at hlift; exact h2 hlift

private theorem liftFnLdrSimdGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLdrSimdGen lay st sz vt addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLdrSimdGen at hlift
  cases ha : liftFnAddrMode lay st addr with
  | none => simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
    have hfin : ∀ (p2 : Nat × FnLiftState),
        (∃ d, p2.2.revOps = d ++ st.revOps) →
        (do
          let st3 ← match wb? with
            | none => some p2.2
            | some (wbReg, wbId) => p2.2.writeGpr wbReg (.ssa wbId .i64)
          st3.writeVreg vt p2.1) = some st' →
        ∃ delta, st'.revOps = delta ++ st.revOps := by
      intro p2 hbase hf
      cases wb? with
      | none =>
        dsimp only [bind, Option.bind] at hf
        obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hf
        rw [h1]; exact hbase
      | some wbp =>
        rcases wbp with ⟨wbReg, wbId⟩; dsimp only [bind, Option.bind] at hf
        cases hw : p2.2.writeGpr wbReg (.ssa wbId .i64) with
        | none => simp [hw] at hf
        | some st3 =>
          simp only [hw] at hf
          obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hf
          obtain ⟨h2, _, _, _, _⟩ := fnWriteGpr_meta hw
          rw [h1, h2]; exact hbase
    cases sz <;> dsimp only at hlift
    all_goals
      refine hfin _ ?_ hlift
      simp only [FnLiftState.emit1, FnLiftState.pushOp]
      repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)

private theorem liftFnStrSimdGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnStrSimdGen lay st sz vt addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnStrSimdGen at hlift
  cases ha : liftFnAddrMode lay st addr with
  | none => simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    cases hv : st1.readVreg vt with
    | none => simp [hv] at hlift
    | some vnId =>
      simp only [hv] at hlift
      have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
      cases sz <;> dsimp only at hlift
      all_goals
        refine fnWriteWbOpt_delta ?_ hlift
        simp only [FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushEffect]
        repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)

private theorem liftFnLdpSimdGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLdpSimdGen lay st sz vt1 vt2 addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLdpSimdGen at hlift
  by_cases heq : (vt1 == vt2) = true
  · simp [heq] at hlift
  · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
    cases ha : liftFnAddrMode lay st addr with
    | none => simp [ha] at hlift
    | some pa =>
      rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
      have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
      have hfin : ∀ (v1Id v2Id : Nat) (st2 : FnLiftState),
          (∃ d, st2.revOps = d ++ st.revOps) →
          (do
            let st3 ← match wb? with
              | none => some st2
              | some (wbReg, wbId) => st2.writeGpr wbReg (.ssa wbId .i64)
            let st4 ← st3.writeVreg vt1 v1Id
            st4.writeVreg vt2 v2Id) = some st' →
          ∃ delta, st'.revOps = delta ++ st.revOps := by
        intro v1Id v2Id st2 hbase hf
        cases wb? with
        | none =>
          dsimp only [bind, Option.bind] at hf
          cases hw1 : st2.writeVreg vt1 v1Id with
          | none => simp [hw1] at hf
          | some st4 =>
            simp only [hw1] at hf
            obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hw1
            obtain ⟨h2, _, _, _, _, _⟩ := fnWriteVreg_meta hf
            rw [h2, h1]; exact hbase
        | some wbp =>
          rcases wbp with ⟨wbReg, wbId⟩; dsimp only [bind, Option.bind] at hf
          cases hwb : st2.writeGpr wbReg (.ssa wbId .i64) with
          | none => simp [hwb] at hf
          | some st3 =>
            simp only [hwb] at hf
            cases hw1 : st3.writeVreg vt1 v1Id with
            | none => simp [hw1] at hf
            | some st4 =>
              simp only [hw1] at hf
              obtain ⟨h0, _, _, _, _⟩ := fnWriteGpr_meta hwb
              obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hw1
              obtain ⟨h2, _, _, _, _, _⟩ := fnWriteVreg_meta hf
              rw [h2, h1, h0]; exact hbase
      cases sz <;> dsimp only at hlift
      · cases hlift
      · cases hlift
      · refine hfin _ _ _ ?_ hlift
        simp only [FnLiftState.emit1, FnLiftState.pushOp]
        repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)
      · refine hfin _ _ _ ?_ hlift
        simp only [FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushPairOp]
        repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)
      · refine hfin _ _ _ ?_ hlift
        simp only [FnLiftState.pushPairOp]
        repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)

private theorem liftFnStpSimdGen_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnStpSimdGen lay st sz vt1 vt2 addr = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnStpSimdGen at hlift
  cases ha : liftFnAddrMode lay st addr with
  | none => simp [ha] at hlift
  | some pa =>
    rcases pa with ⟨addrId, wb?, st1⟩; simp only [ha, bind, Option.bind] at hlift
    cases hv1 : st1.readVreg vt1 with
    | none => simp [hv1] at hlift
    | some v1Id =>
      simp only [hv1] at hlift
      cases hv2 : st1.readVreg vt2 with
      | none => simp [hv2] at hlift
      | some v2Id =>
        simp only [hv2] at hlift
        have prA := liftFnAddrMode_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid ha
        cases sz <;> dsimp only at hlift
        · cases hlift
        · cases hlift
        · refine fnWriteWbOpt_delta ?_ hlift
          simp only [FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp, FnLiftState.pushEffect]
          repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)
        · refine fnWriteWbOpt_delta ?_ hlift
          simp only [FnLiftState.emit1, FnLiftState.pushOp, FnLiftState.pushEffect]
          repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)
        · refine fnWriteWbOpt_delta ?_ hlift
          simp only [FnLiftState.pushEffect]
          repeat (first | exact ⟨_, prA.revOps_eq⟩ | apply fnDelta_cons)

private theorem liftFnLoadAtomic_delta {lay : FrameLayout} {st st' : FnLiftState}
    {w : MemWidth} {rn rt : Reg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnLoadAtomic lay st w rn rt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnLoadAtomic at hlift
  cases hr : st.readReg64 lay rn with
  | none => simp [hr] at hlift
  | some p =>
    rcases p with ⟨addrId, st1⟩; simp only [hr, bind, Option.bind] at hlift
    obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
    have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
    rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩

private theorem liftFnStoreAtomic_delta {lay : FrameLayout} {st st' : FnLiftState}
    {w : MemWidth} {rn rt : Reg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnStoreAtomic lay st w rn rt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnStoreAtomic at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have pr1 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1
    cases w with
    | X64 =>
      cases hr2 : st1.readReg64 lay rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2, Option.some.injEq] at hlift; subst hlift
        have pr2 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2
        exact fnDelta_cons _ ⟨_, (pr1.bind pr2).revOps_eq⟩
    | B8 | H16 | W32 =>
      cases hr2 : st1.readReg32 rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2, Option.some.injEq] at hlift; subst hlift
        have pr2 := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2
        exact fnDelta_cons _ ⟨_, (pr1.bind pr2).revOps_eq⟩

private theorem liftFnAtomicRmw_delta {lay : FrameLayout} {st st' : FnLiftState}
    {op : AtomicOp} {w : MemWidth} {rs rn rt : Reg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnAtomicRmw lay st op w rs rn rt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnAtomicRmw at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have pr1 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1
    cases w with
    | X64 =>
      cases hr2 : st1.readReg64 lay rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
        have pr2 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2
        rw [h1]; exact fnDelta_cons _ ⟨_, (pr1.bind pr2).revOps_eq⟩
    | B8 | H16 | W32 =>
      cases hr2 : st1.readReg32 rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
        have pr2 := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2
        rw [h1]; exact fnDelta_cons _ ⟨_, (pr1.bind pr2).revOps_eq⟩

private theorem liftFnCas_delta {lay : FrameLayout} {st st' : FnLiftState}
    {w : MemWidth} {rs rn rt : Reg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnCas lay st w rs rn rt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnCas at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have pr1 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1
    cases w with
    | X64 =>
      cases hr2 : st1.readReg64 lay rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨cmpId, st2⟩; simp only [hr2] at hlift
        cases hr3 : st2.readReg64 lay rt with
        | none => simp [hr3] at hlift
        | some p3 =>
          rcases p3 with ⟨newId, st3⟩; simp only [hr3] at hlift
          obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
          have pr2 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2
          have pr3 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr3
          rw [h1]; exact fnDelta_cons _ ⟨_, ((pr1.bind pr2).bind pr3).revOps_eq⟩
    | B8 | H16 | W32 =>
      cases hr2 : st1.readReg32 rs with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨cmpId, st2⟩; simp only [hr2] at hlift
        cases hr3 : st2.readReg32 rt with
        | none => simp [hr3] at hlift
        | some p3 =>
          rcases p3 with ⟨newId, st3⟩; simp only [hr3] at hlift
          obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
          have pr2 := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2
          have pr3 := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr3
          rw [h1]; exact fnDelta_cons _ ⟨_, ((pr1.bind pr2).bind pr3).revOps_eq⟩

private theorem liftFnStxr_delta {lay : FrameLayout} {st st' : FnLiftState}
    {w : MemWidth} {ws rn rt : Reg}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnStxr lay st w ws rn rt = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnStxr at hlift
  cases hr1 : st.readReg64 lay rn with
  | none => simp [hr1] at hlift
  | some p1 =>
    rcases p1 with ⟨addrId, st1⟩; simp only [hr1, bind, Option.bind] at hlift
    have pr1 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1
    cases w with
    | X64 =>
      cases hr2 : st1.readReg64 lay rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
        have pr2 := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2
        rw [h1]; exact fnDelta_cons _ ⟨_, (pr1.bind pr2).revOps_eq⟩
    | B8 | H16 | W32 =>
      cases hr2 : st1.readReg32 rt with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨valId, st2⟩; simp only [hr2] at hlift
        obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
        have pr2 := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2
        rw [h1]; exact fnDelta_cons _ ⟨_, (pr1.bind pr2).revOps_eq⟩

private theorem fnFinishCallOp_delta {st st1 st' : FnLiftState} {op : Op}
    {retCount : Nat} {flavor : AbiFlavor} {preserveDMask : BitVec 8}
    (hbase : ∃ d, st1.revOps = d ++ st.revOps)
    (hf : (match retCount with
           | 0 => some ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask)
           | 1 => ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask).writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)
           | 2 => do
               let st4 ← ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask).writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)
               st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)
           | _ => none) = some st') :
    ∃ delta, st'.revOps = delta ++ st.revOps := by
  obtain ⟨dPres, hPresRev, _, _, _, _, _, _⟩ :=
    clobberForCall_meta (st1.pushCallOp op retCount).2 flavor preserveDMask
  have hclob : ∃ d, ((st1.pushCallOp op retCount).2.clobberForCall flavor preserveDMask).revOps = d ++ st.revOps := by
    obtain ⟨d0, hd0⟩ := hbase
    exact ⟨dPres ++ [op] ++ d0, by rw [hPresRev]; dsimp only [FnLiftState.pushCallOp]; rw [hd0]; simp [List.append_assoc]⟩
  rcases retCount with _ | _ | _ | _
  · simp only [Option.some.injEq] at hf; subst hf; exact hclob
  · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hf; rw [h1]; exact hclob
  · let st3 := (st1.pushCallOp op 2).2.clobberForCall flavor preserveDMask
    cases hw0 : st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64) with
    | none =>
      have hl : (st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)).bind (fun st4 =>
          st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)) = some st' := hf
      rw [hw0] at hl; cases hl
    | some st4 =>
      have hl : (st3.writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)).bind (fun st4 =>
          st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)) = some st' := hf
      rw [hw0] at hl; dsimp only [Option.bind] at hl
      obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hl
      obtain ⟨h1', _, _, _, _⟩ := fnWriteGpr_meta hw0
      rw [h1, h1']; exact hclob
  · cases hf

private theorem fnFinishCall_delta {st st1 st' : FnLiftState} {symId : SymId}
    {argDbs : List Nat} {retCount : Nat} {flavor : AbiFlavor} {preserveDMask : BitVec 8}
    (hbase : ∃ d, st1.revOps = d ++ st.revOps)
    (hf : (match retCount with
           | 0 => some ((st1.pushCall symId argDbs retCount).2.clobberForCall flavor preserveDMask)
           | 1 => ((st1.pushCall symId argDbs retCount).2.clobberForCall flavor preserveDMask).writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)
           | 2 => do
               let st4 ← ((st1.pushCall symId argDbs retCount).2.clobberForCall flavor preserveDMask).writeGpr (.gpr 0#5) (.ssa st1.nextId .i64)
               st4.writeGpr (.gpr 1#5) (.ssa (st1.nextId + 1) .i64)
           | _ => none) = some st') :
    ∃ delta, st'.revOps = delta ++ st.revOps :=
  fnFinishCallOp_delta (op := .call symId argDbs retCount) hbase hf

private theorem liftFnLdrSimdInst_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInst lay st { inst := .ldrSimd sz vt addr, reloc := .none } = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | D64 =>
    cases addr with
    | Offset rn imm | UnscaledOffset rn imm =>
      dsimp only at hlift
      cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
      | none => rw [hres] at hlift; exact liftFnLdrSimdGen_delta hvalid hlift
      | some slotId =>
        simp only [hres] at hlift
        cases hr : readPrivateSlot64 st slotId with
        | none => simp [hr] at hlift
        | some sv =>
          cases sv with
          | savedD c =>
            simp only [hr] at hlift
            split at hlift
            · simp only [Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
            · cases hlift
          | _ => simp [hr] at hlift
    | PostIndex rn imm =>
      cases rn with
      | sp =>
        dsimp only at hlift
        cases hres : resolveDirectPrivateSlot lay .sp st 0#64 8 with
        | none => simp [hres] at hlift
        | some slotId =>
          simp only [hres, bind, Option.bind] at hlift
          cases hr : readPrivateSlot64 st slotId with
          | none => simp [hr] at hlift
          | some sv =>
            cases sv with
            | savedD c =>
              simp only [hr] at hlift
              split at hlift
              · cases hlift
              · split at hlift
                · cases hlift
                · simp only [Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
            | _ => simp [hr] at hlift
      | _ => exact liftFnLdrSimdGen_delta hvalid hlift
    | _ => exact liftFnLdrSimdGen_delta hvalid hlift
  | _ => exact liftFnLdrSimdGen_delta hvalid hlift

private theorem liftFnStrSimdInst_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInst lay st { inst := .strSimd sz vt addr, reloc := .none } = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | D64 =>
    cases addr with
    | Offset rn imm | UnscaledOffset rn imm =>
      dsimp only at hlift
      cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
      | none => rw [hres] at hlift; exact liftFnStrSimdGen_delta hvalid hlift
      | some slotId =>
        simp only [hres] at hlift
        cases hof : SimdCalleeReg.ofVReg? vt with
        | none => simp [hof] at hlift
        | some c =>
          simp only [hof] at hlift
          split at hlift
          · obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hlift; exact ⟨[], h1⟩
          · cases hlift
    | PreIndex rn imm =>
      cases rn with
      | sp =>
        dsimp only at hlift
        split at hlift
        · cases hlift
        · cases hres : resolveDirectPrivateSlot lay .sp { st with spOff := st.spOff + imm.toInt } 0#64 8 with
          | none => simp [hres] at hlift
          | some slotId =>
            simp only [hres, bind, Option.bind] at hlift
            cases hof : SimdCalleeReg.ofVReg? vt with
            | none => simp [hof] at hlift
            | some c =>
              simp only [hof] at hlift
              split at hlift
              · obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hlift; exact ⟨[], h1⟩
              · cases hlift
      | _ => exact liftFnStrSimdGen_delta hvalid hlift
    | _ => exact liftFnStrSimdGen_delta hvalid hlift
  | _ => exact liftFnStrSimdGen_delta hvalid hlift

private theorem liftFnLdpSimdInst_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInst lay st { inst := .ldpSimd sz vt1 vt2 addr, reloc := .none } = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | D64 =>
    cases addr with
    | Offset rn imm =>
      dsimp only at hlift
      split at hlift
      · cases hlift
      · cases hres : resolveDirectPrivateSlotPair lay rn st imm with
        | none => rw [hres] at hlift; exact liftFnLdpSimdGen_delta hvalid hlift
        | some p =>
          rcases p with ⟨s1, s2⟩; simp only [hres] at hlift
          cases hr1 : readPrivateSlot64 st s1 with
          | none => simp [hr1] at hlift
          | some sv1 =>
            cases sv1 with
            | savedD c1 =>
              cases hr2 : readPrivateSlot64 st s2 with
              | none => simp [hr1, hr2] at hlift
              | some sv2 =>
                cases sv2 with
                | savedD c2 =>
                  simp only [hr1, hr2] at hlift
                  split at hlift
                  · simp only [Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
                  · cases hlift
                | _ => simp [hr1, hr2] at hlift
            | _ => simp [hr1] at hlift
    | PostIndex rn imm =>
      cases rn with
      | sp =>
        dsimp only at hlift
        split at hlift
        · cases hlift
        · cases hres : resolveDirectPrivateSlotPair lay .sp st 0#64 with
          | none => simp [hres] at hlift
          | some p =>
            rcases p with ⟨s1, s2⟩; simp only [hres, bind, Option.bind] at hlift
            cases hr1 : readPrivateSlot64 st s1 with
            | none => simp [hr1] at hlift
            | some sv1 =>
              cases sv1 with
              | savedD c1 =>
                cases hr2 : readPrivateSlot64 st s2 with
                | none => simp [hr1, hr2] at hlift
                | some sv2 =>
                  cases sv2 with
                  | savedD c2 =>
                    simp only [hr1, hr2] at hlift
                    split at hlift
                    · cases hlift
                    · split at hlift
                      · cases hlift
                      · simp only [Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
                  | _ => simp [hr1, hr2] at hlift
              | _ => simp [hr1] at hlift
      | _ => exact liftFnLdpSimdGen_delta hvalid hlift
    | _ => exact liftFnLdpSimdGen_delta hvalid hlift
  | _ => exact liftFnLdpSimdGen_delta hvalid hlift

private theorem liftFnStpSimdInst_delta {lay : FrameLayout} {st st' : FnLiftState}
    {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInst lay st { inst := .stpSimd sz vt1 vt2 addr, reloc := .none } = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | D64 =>
    cases addr with
    | Offset rn imm =>
      dsimp only at hlift
      cases hres : resolveDirectPrivateSlotPair lay rn st imm with
      | none => rw [hres] at hlift; exact liftFnStpSimdGen_delta hvalid hlift
      | some p =>
        rcases p with ⟨s1, s2⟩; simp only [hres] at hlift
        cases hof1 : SimdCalleeReg.ofVReg? vt1 with
        | none => simp [hof1] at hlift
        | some c1 =>
          cases hof2 : SimdCalleeReg.ofVReg? vt2 with
          | none => simp [hof1, hof2] at hlift
          | some c2 =>
            simp only [hof1, hof2] at hlift
            split at hlift
            · cases hs1 : st.setLoc (.slot s1) (some (.savedD c1)) with
              | none => simp [hs1] at hlift
              | some st1 =>
                simp only [hs1, bind, Option.bind] at hlift
                obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hs1
                obtain ⟨h2, _, _, _⟩ := fnSetLoc_meta hlift
                exact ⟨[], h2.trans h1⟩
            · cases hlift
    | PreIndex rn imm =>
      cases rn with
      | sp =>
        dsimp only at hlift
        split at hlift
        · cases hlift
        · cases hres : resolveDirectPrivateSlotPair lay .sp { st with spOff := st.spOff + imm.toInt } 0#64 with
          | none => simp [hres] at hlift
          | some p =>
            rcases p with ⟨s1, s2⟩; simp only [hres, bind, Option.bind] at hlift
            cases hof1 : SimdCalleeReg.ofVReg? vt1 with
            | none => simp [hof1] at hlift
            | some c1 =>
              cases hof2 : SimdCalleeReg.ofVReg? vt2 with
              | none => simp [hof1, hof2] at hlift
              | some c2 =>
                simp only [hof1, hof2] at hlift
                split at hlift
                · cases hs1 : ({ st with spOff := st.spOff + imm.toInt }).setLoc (.slot s1) (some (.savedD c1)) with
                  | none => simp [hs1] at hlift
                  | some st1 =>
                    simp only [hs1] at hlift
                    obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hs1
                    obtain ⟨h2, _, _, _⟩ := fnSetLoc_meta hlift
                    exact ⟨[], h2.trans h1⟩
                · cases hlift
      | _ => exact liftFnStpSimdGen_delta hvalid hlift
    | _ => exact liftFnStpSimdGen_delta hvalid hlift
  | _ => exact liftFnStpSimdGen_delta hvalid hlift

theorem liftFnInst_delta {lay : FrameLayout} {st st' : FnLiftState} {mi : FnMachInst}
    {flavor : AbiFlavor}
    (hvalid : lay.checkValid = true)
    (hlift : liftFnInst lay st mi flavor = some st') :
    ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
  rcases mi with ⟨inst, reloc⟩
  cases reloc with
  | jump26 _ _ _ _ | jump26Sret _ _ _ _ | selfTailCall _ _ _ | tailBr _ | jumpTable _ => simp [liftFnInst] at hlift
  | adrAnchor anchorOff =>
    cases inst with
    | adr isAdrp rd _ =>
      cases isAdrp with
      | true => simp [liftFnInst] at hlift
      | false =>
        unfold liftFnInst at hlift; dsimp only at hlift
        split at hlift
        · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; exact ⟨[], h1⟩
        · cases hlift
    | _ => simp [liftFnInst] at hlift
  | blr argCount retCount preserveDMask =>
    cases inst with
    | blr rn =>
      unfold liftFnInst at hlift; dsimp only at hlift
      split at hlift
      · cases hlift
      · split at hlift
        · cases hlift
        · split at hlift
          · cases hlift
          · cases htr : st.readReg64 lay rn with
            | none => simp [htr] at hlift
            | some pt =>
              rcases pt with ⟨targetId, st1⟩; simp only [htr, bind, Option.bind] at hlift
              cases hargs : liftCallArgsAux lay 0 argCount st1 with
              | none => simp [hargs] at hlift
              | some pa =>
                rcases pa with ⟨argIds, st2⟩; simp only [hargs] at hlift
                have hbase : ∃ d, st2.revOps = d ++ st.revOps :=
                  ⟨_, ((fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid htr).bind
                    (liftCallArgsAux_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hargs)).revOps_eq⟩
                exact fnFinishCallOp_delta (preserveDMask := preserveDMask) hbase hlift
    | _ => simp [liftFnInst] at hlift
  | adrpAdd symId _ addend rd =>
    unfold liftFnInst at hlift; dsimp only at hlift
    obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
    rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
  | adrpPage symId target addend rd =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
      exact ⟨[], by rw [h1]; rfl⟩
    · cases hlift
  | addLo12 symId target addend rd rn =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
      rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
    · cases hlift
  | gotPair symId _ rd =>
    unfold liftFnInst at hlift; dsimp only at hlift
    obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
    rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
  | adrGotPage symId target rd =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
      exact ⟨[], by rw [h1]; rfl⟩
    · cases hlift
  | ld64GotLo12 symId target rt rn =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
      rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
    · cases hlift
  | ldstLo12 symId target addend kind =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · split at hlift
      · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
        rw [h1]
        exact fnDelta_cons _ (fnDelta_cons _ ⟨[], rfl⟩)
      · cases hlift
    · rename_i mw rt rn
      split at hlift
      · let st1 := (st.emit0 (.symAddr symId addend)).2
        have h1 : st1.revOps = [.pure (.symAddr symId addend) []] ++ st.revOps := rfl
        cases mw with
        | X64 =>
          cases hr : st1.readReg64 lay rt with
          | none => simp [st1, hr] at hlift
          | some p2 =>
            rcases p2 with ⟨valId, st2⟩
            simp only [st1, hr, bind, Option.bind, Option.some.injEq] at hlift
            subst hlift
            have hbase : ∃ d, st2.revOps = d ++ st1.revOps :=
              ⟨_, (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr).revOps_eq⟩
            rcases hbase with ⟨d2, hd2⟩
            exact fnDelta_cons _ ⟨d2 ++ [.pure (.symAddr symId addend) []], by rw [hd2, h1, List.append_assoc]⟩
        | B8 | H16 | W32 =>
          cases hr : st1.readReg32 rt with
          | none => simp [st1, hr] at hlift
          | some p2 =>
            rcases p2 with ⟨valId, st2⟩
            simp only [st1, hr, bind, Option.bind, Option.some.injEq] at hlift
            subst hlift
            have hbase : ∃ d, st2.revOps = d ++ st1.revOps :=
              ⟨_, (fnReadReg32_run (pl := default) (lay := lay) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr).revOps_eq⟩
            rcases hbase with ⟨d2, hd2⟩
            exact fnDelta_cons _ ⟨d2 ++ [.pure (.symAddr symId addend) []], by rw [hd2, h1, List.append_assoc]⟩
      · cases hlift
    · split at hlift
      · obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
        rw [h1]; exact fnDelta_cons _ (fnDelta_cons _ ⟨[], rfl⟩)
      · cases hlift
    · split at hlift
      · obtain ⟨h1, _, _, _, _, _⟩ := fnWriteVreg_meta hlift
        rw [h1]; exact fnDelta_cons _ (fnDelta_cons _ ⟨[], rfl⟩)
      · cases hlift
    · rename_i vt rn
      split at hlift
      · cases hv : (st.emit0 (.symAddr symId addend)).2.readVreg vt with
        | none => simp [hv] at hlift
        | some valId =>
          simp only [hv, bind, Option.bind, Option.some.injEq] at hlift; subst hlift
          exact fnDelta_cons _ (fnDelta_cons _ ⟨[], rfl⟩)
      · cases hlift
    · rename_i vt rn
      split at hlift
      · cases hv : (st.emit0 (.symAddr symId addend)).2.readVreg vt with
        | none => simp [hv] at hlift
        | some valId =>
          simp only [hv, bind, Option.bind, Option.some.injEq] at hlift; subst hlift
          exact fnDelta_cons _ (fnDelta_cons _ ⟨[], rfl⟩)
      · cases hlift
    · cases hlift
  | call26 symId _ argCount retCount preserveDMask _ =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · cases hargs : liftCallArgsAux lay 0 argCount st with
      | none => simp [hargs] at hlift
      | some pa =>
        rcases pa with ⟨argIds, st1⟩; simp only [hargs, bind, Option.bind] at hlift
        exact fnFinishCall_delta (preserveDMask := preserveDMask)
          ⟨_, (liftCallArgsAux_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hargs).revOps_eq⟩
          hlift
  | call26Sret symId _ argCount retCount preserveDMask _ =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · cases hx8 : st.readReg64 lay (.gpr 8#5) with
      | none => simp [hx8] at hlift
      | some px8 =>
        rcases px8 with ⟨x8Id, st0⟩; simp only [hx8, bind, Option.bind] at hlift
        cases hargs : liftCallArgsAux lay 0 argCount st0 with
        | none => simp [hargs] at hlift
        | some pa =>
          rcases pa with ⟨argIds, st1⟩; simp only [hargs] at hlift
          exact fnFinishCall_delta (preserveDMask := preserveDMask)
            ⟨_, (liftCallArgsSret_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default)
              hvalid hx8 hargs).revOps_eq⟩
            hlift
  | selfCall symId argCount retCount isSret preserveDMask =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · cases isSret with
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte] at hlift
        cases hargs : liftCallArgsAux lay 0 argCount st with
        | none => simp [hargs] at hlift
        | some pa =>
          rcases pa with ⟨argIds, st1⟩; simp only [hargs, bind, Option.bind] at hlift
          exact fnFinishCall_delta (preserveDMask := preserveDMask)
            ⟨_, (liftCallArgsAux_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hargs).revOps_eq⟩
            hlift
      | true =>
        simp only [↓reduceIte] at hlift
        cases hx8 : st.readReg64 lay (.gpr 8#5) with
        | none => simp [hx8] at hlift
        | some px8 =>
          rcases px8 with ⟨x8Id, st0⟩; simp only [hx8, bind, Option.bind] at hlift
          cases hargs : liftCallArgsAux lay 0 argCount st0 with
          | none => simp [hargs] at hlift
          | some pa =>
            rcases pa with ⟨restIds, st1⟩; simp only [hargs] at hlift
            exact fnFinishCall_delta (preserveDMask := preserveDMask)
              ⟨_, (liftCallArgsSret_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hx8 hargs).revOps_eq⟩
              hlift
  | stackProbeLoop limReg stepPages _ =>
    unfold liftFnInst at hlift; dsimp only at hlift
    split at hlift
    · cases hlift
    · cases hget : st.gpr.get limReg.toNat with
      | none => simp [hget] at hlift
      | some sv =>
        cases sv with
        | ssa _ _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
          simp [hget] at hlift
        | entrySp limOff =>
          simp only [hget] at hlift
          split at hlift
          · split at hlift
            · exact liftStackProbeLoopAux_delta hvalid hlift
            · cases hlift
          · cases hlift
  | none =>
    cases inst with
    | nop | prfm _ _ | prfmLit _ _ | barrier _ _ | hint _ =>
        simp only [liftFnInst, Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
    | moveWide w op rd imm16 hw =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w <;> cases op
      · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
      · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
      · cases hr : st.readReg32 rd with
        | none => simp [hr] at hlift
        | some p1 =>
          rcases p1 with ⟨_, st1⟩; simp only [hr, bind, Option.bind] at hlift
          obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
          have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
            ⟨_, (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr).revOps_eq⟩
          rw [h1]; simp only [FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
          repeat (first | exact hbase | apply fnDelta_cons)
      · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
      · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; rw [h1]; exact fnDelta_cons _ ⟨[], rfl⟩
      · cases hr : st.readReg64 lay rd with
        | none => simp [hr] at hlift
        | some p1 =>
          rcases p1 with ⟨_, st1⟩; simp only [hr, bind, Option.bind] at hlift
          obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
          have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
            ⟨_, (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr).revOps_eq⟩
          rw [h1]; simp only [FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
          repeat (first | exact hbase | apply fnDelta_cons)
    | addSubImm w op rd rn imm12 shift12 =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases hsym : st.readRegSym rn with
      | none => rw [hsym] at hlift; exact liftFnAddSubImmGen_delta hvalid hlift
      | some sv =>
        rw [hsym] at hlift
        cases sv with
        | ssa _ _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => exact liftFnAddSubImmGen_delta hvalid hlift
        | entrySp off0 =>
          cases w with
          | W32 => exact liftFnAddSubImmGen_delta hvalid hlift
          | W64 =>
            cases op with
            | ADDS | SUBS => exact liftFnAddSubImmGen_delta hvalid hlift
            | SUB =>
              cases rd with
              | xzr => exact liftFnAddSubImmGen_delta hvalid hlift
              | sp =>
                dsimp only at hlift
                by_cases hc : (decide (-(Int.ofNat lay.frameSize) ≤ off0 - Int.ofNat (imm12.toNat * if shift12 then 4096 else 1)) &&
                    decide (off0 - Int.ofNat (imm12.toNat * if shift12 then 4096 else 1) ≤ 0) &&
                    (off0 - Int.ofNat (imm12.toNat * if shift12 then 4096 else 1)) % 16 == 0) = true
                · simp only [hc, ↓reduceIte, Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
                · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
              | gpr _ =>
                dsimp only at hlift
                by_cases hc : (decide (-(Int.ofNat lay.frameSize) ≤ off0 - Int.ofNat (imm12.toNat * if shift12 then 4096 else 1)) &&
                    decide (off0 - Int.ofNat (imm12.toNat * if shift12 then 4096 else 1) ≤ 0)) = true
                · simp only [hc, ↓reduceIte] at hlift; obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; exact ⟨[], h1⟩
                · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
            | ADD =>
              cases rd with
              | xzr => exact liftFnAddSubImmGen_delta hvalid hlift
              | sp =>
                dsimp only at hlift
                by_cases hc : (decide (-(Int.ofNat lay.frameSize) ≤ off0 + Int.ofNat (imm12.toNat * if shift12 then 4096 else 1)) &&
                    decide (off0 + Int.ofNat (imm12.toNat * if shift12 then 4096 else 1) ≤ 0) &&
                    (off0 + Int.ofNat (imm12.toNat * if shift12 then 4096 else 1)) % 16 == 0) = true
                · simp only [hc, ↓reduceIte, Option.some.injEq] at hlift; subst hlift; exact ⟨[], rfl⟩
                · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
              | gpr _ =>
                dsimp only at hlift
                by_cases hc : (decide (-(Int.ofNat lay.frameSize) ≤ off0 + Int.ofNat (imm12.toNat * if shift12 then 4096 else 1)) &&
                    decide (off0 + Int.ofNat (imm12.toNat * if shift12 then 4096 else 1) ≤ 0)) = true
                · simp only [hc, ↓reduceIte] at hlift; obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; exact ⟨[], h1⟩
                · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | addSubShift w op rd rn rm sh amt =>
      have hgen (hgl : liftFnAddSubShiftGen lay st w op rd rn rm sh amt = some st') :
          ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
        unfold liftFnAddSubShiftGen at hgl
        cases w with
        | W64 =>
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hgl
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
            cases hr2 : st1.readReg64 lay rm with
            | none => simp [hr2] at hgl
            | some p2 =>
              rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hgl
              cases hsh : liftFnShiftImm st2 .W64 sh amt vm0 with
              | none => simp [hsh] at hgl
              | some p3 =>
                rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hgl
                have pr := ((fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                  (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)).bind
                  (liftFnShiftImm_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hsh)
                have hbase : ∃ d, st3.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hgl; rw [h1]
                cases op <;> simp only [FnLiftState.emit2, FnLiftState.pushOp]
                all_goals repeat (first | exact hbase | apply fnDelta_cons)
        | W32 =>
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hgl
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hgl
            cases hr2 : st1.readReg32 rm with
            | none => simp [hr2] at hgl
            | some p2 =>
              rcases p2 with ⟨vm0, st2⟩; simp only [hr2] at hgl
              cases hsh : liftFnShiftImm st2 .W32 sh amt vm0 with
              | none => simp [hsh] at hgl
              | some p3 =>
                rcases p3 with ⟨vm, st3⟩; simp only [hsh] at hgl
                have pr := ((fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                  (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)).bind
                  (liftFnShiftImm_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hsh)
                have hbase : ∃ d, st3.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hgl; rw [h1]
                cases op <;> simp only [FnLiftState.emit2, FnLiftState.pushOp]
                all_goals repeat (first | exact hbase | apply fnDelta_cons)
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W32 => exact hgen hlift
      | W64 =>
        cases op with
        | ADDS | SUB | SUBS => exact hgen hlift
        | ADD =>
          cases sh with
          | LSR | ASR | ROR => exact hgen hlift
          | LSL =>
            cases hrn : st.readGpr rn with
            | some sv =>
              cases sv with
              | codeAnchor anchorOff =>
                simp only [hrn] at hlift
                split at hlift
                · simp only [bind, Option.bind] at hlift
                  cases hrm : st.readReg64 lay rm with
                  | none => simp [hrm] at hlift
                  | some p1 =>
                    rcases p1 with ⟨offId, st1⟩; simp only [hrm] at hlift
                    obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                    have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hrm
                    exact ⟨pr.delta, h1.trans pr.revOps_eq⟩
                · cases hlift
              | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
                cases hrm : st.readGpr rm with
                | none => simp only [hrn, hrm] at hlift; exact hgen hlift
                | some sv2 =>
                  cases sv2 with
                  | codeAnchor anchorOff =>
                    simp only [hrn, hrm] at hlift
                    split at hlift
                    · simp only [bind, Option.bind] at hlift
                      cases hrn64 : st.readReg64 lay rn with
                      | none => simp [hrn64] at hlift
                      | some p1 =>
                        rcases p1 with ⟨offId, st1⟩; simp only [hrn64] at hlift
                        obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                        have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hrn64
                        exact ⟨pr.delta, h1.trans pr.revOps_eq⟩
                    · cases hlift
                  | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
                    simp only [hrn, hrm] at hlift; exact hgen hlift
            | none =>
              cases hrm : st.readGpr rm with
              | none => simp only [hrn, hrm] at hlift; exact hgen hlift
              | some sv2 =>
                cases sv2 with
                | codeAnchor anchorOff =>
                  simp only [hrn, hrm] at hlift
                  split at hlift
                  · simp only [bind, Option.bind] at hlift
                    cases hrn64 : st.readReg64 lay rn with
                    | none => simp [hrn64] at hlift
                    | some p1 =>
                      rcases p1 with ⟨offId, st1⟩; simp only [hrn64] at hlift
                      obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                      have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hrn64
                      exact ⟨pr.delta, h1.trans pr.revOps_eq⟩
                  · cases hlift
                | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
                  simp only [hrn, hrm] at hlift; exact hgen hlift
    | addSubExt w op rd rn rm ext shiftAmt =>
      have hgen (hle : shiftAmt ≤ 4) (hgl : liftFnAddSubExtGen lay st w op rd rn rm ext shiftAmt = some st') :
          ∃ delta : List Op, st'.revOps = delta ++ st.revOps := by
        unfold liftFnAddSubExtGen at hgl
        cases w with
        | W64 =>
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hgl
          | some p1 =>
            rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hgl
            cases hr2 : liftFnExtend64 lay st1 rm ext shiftAmt with
            | none => simp [hr2] at hgl
            | some p2 =>
              rcases p2 with ⟨offId, st2⟩; simp only [hr2] at hgl
              have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                (liftFnExtend64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hle hr2)
              have hbase : ∃ d, st2.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hgl; rw [h1]
              cases op <;> simp only [FnLiftState.emit2, FnLiftState.pushOp]
              all_goals repeat (first | exact hbase | apply fnDelta_cons)
        | W32 =>
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hgl
          | some p1 =>
            rcases p1 with ⟨rnId, st1⟩; simp only [hr1, bind, Option.bind] at hgl
            cases hr2 : liftFnExtend32 st1 rm ext shiftAmt with
            | none => simp [hr2] at hgl
            | some p2 =>
              rcases p2 with ⟨offId, st2⟩; simp only [hr2] at hgl
              have pr := (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                (liftFnExtend32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hle hr2)
              have hbase : ∃ d, st2.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hgl; rw [h1]
              cases op <;> simp only [FnLiftState.emit2, FnLiftState.pushOp]
              all_goals repeat (first | exact hbase | apply fnDelta_cons)
      unfold liftFnInst at hlift; dsimp only at hlift
      by_cases hle : decide (shiftAmt ≤ 4) = true
      · simp only [hle, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
        have hle' : shiftAmt ≤ 4 := decide_eq_true_eq.mp hle
        cases w with
        | W32 => exact hgen hle' hlift
        | W64 =>
          cases op with
          | ADDS | SUB | SUBS => exact hgen hle' hlift
          | ADD =>
            cases hrn : st.readGpr rn with
            | none => simp only [hrn] at hlift; exact hgen hle' hlift
            | some sv =>
              cases sv with
              | codeAnchor anchorOff =>
                simp only [hrn, bind, Option.bind] at hlift
                cases hext : liftFnExtend64 lay st rm ext 0 with
                | none => simp [hext] at hlift
                | some p1 =>
                  rcases p1 with ⟨offId, st1⟩; simp only [hext] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := liftFnExtend64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid (Nat.zero_le 4) hext
                  exact ⟨pr.delta, h1.trans pr.revOps_eq⟩
              | ssa _ _ | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeTarget _ _ _ =>
                simp only [hrn] at hlift; exact hgen hle' hlift
      · simp only [Bool.eq_false_iff.mpr hle, Bool.not_false, ↓reduceIte] at hlift
        cases hlift
    | addSubCarry w op rd rn rm =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases hf : st.flags with
      | none => simp [hf] at hlift
      | some fId =>
        simp only [hf, bind, Option.bind] at hlift
        cases hr1 : st.readRegW lay w rn with
        | none => simp [hr1] at hlift
        | some p1 =>
          rcases p1 with ⟨rnId, st1⟩; simp only [hr1] at hlift
          cases hr2 : st1.readRegW lay w rm with
          | none => simp [hr2] at hlift
          | some p2 =>
            rcases p2 with ⟨rmId, st2⟩; simp only [hr2] at hlift
            have pr := (fnReadRegW_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
              (fnReadRegW_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
            have hbase : ∃ d, st2.revOps = d ++ st.revOps := ⟨_, pr.revOps_eq⟩
            obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; rw [h1]
            cases op <;> simp only [AddSubOp.setsFlags, Bool.false_eq_true, ↓reduceIte,
              FnLiftState.emit3, FnLiftState.pushOp]
            all_goals repeat (first | exact hbase | apply fnDelta_cons)
    | logicalImm w op rd rn imm =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W64 =>
        cases hr : st.readReg64 lay rn with
        | none => simp [hr] at hlift
        | some p =>
          rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
          have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
            ⟨_, (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr).revOps_eq⟩
          cases op <;> try simp [reduceCtorEq] at hlift
          all_goals
            obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
            rw [h1]; simp only [FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
            repeat (first | exact hbase | apply fnDelta_cons)
      | W32 =>
        cases hr : st.readReg32 rn with
        | none => simp [hr] at hlift
        | some p =>
          rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
          have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
            ⟨_, (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr).revOps_eq⟩
          cases op <;> try simp [reduceCtorEq] at hlift
          all_goals
            obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
            rw [h1]; simp only [FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
            repeat (first | exact hbase | apply fnDelta_cons)
    | logicalShift w op rd rn rm sh amt =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases hsym : st.readRegSym rm with
      | none => rw [hsym] at hlift; exact liftFnLogicalShiftGen_delta hvalid hlift
      | some sv =>
        rw [hsym] at hlift
        cases sv with
        | ssa _ _ | savedD _ => exact liftFnLogicalShiftGen_delta hvalid hlift
        | entrySp _ | savedCallee _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
          cases w with
          | W32 => exact liftFnLogicalShiftGen_delta hvalid hlift
          | W64 =>
            cases op with
            | ORR =>
              cases rn with
              | gpr _ | sp => exact liftFnLogicalShiftGen_delta hvalid hlift
              | xzr =>
                cases sh with
                | LSR | ASR | ROR => exact liftFnLogicalShiftGen_delta hvalid hlift
                | LSL =>
                  cases amt with
                  | succ _ => exact liftFnLogicalShiftGen_delta hvalid hlift
                  | zero =>
                    dsimp only at hlift
                    obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; exact ⟨[], h1⟩
            | _ => exact liftFnLogicalShiftGen_delta hvalid hlift
    | condSelect w op rd rn rm cond =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases hfl : st.flags with
      | none => simp [hfl] at hlift
      | some fId =>
        simp only [hfl, bind, Option.bind] at hlift
        cases w with
        | W64 =>
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
            cases hr2 : st1.readReg64 lay rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        | W32 =>
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
            cases hr2 : st1.readReg32 rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              have pr := (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
    | condCompareReg w isSub rn rm nzcv cond =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases hfl : st.flags with
      | none => simp [hfl] at hlift
      | some fId =>
        simp only [hfl, bind, Option.bind] at hlift
        cases w with
        | W64 =>
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
            cases hr2 : st1.readReg64 lay rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2, Option.some.injEq] at hlift
              subst hlift
              have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
              exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        | W32 =>
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1] at hlift
            cases hr2 : st1.readReg32 rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2, Option.some.injEq] at hlift
              subst hlift
              have pr := (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)
              exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
    | condCompareImm w isSub rn imm5 nzcv cond =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases hfl : st.flags with
      | none => simp [hfl] at hlift
      | some fId =>
        simp only [hfl, bind, Option.bind] at hlift
        cases w with
        | W64 =>
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, Option.some.injEq] at hlift
            subst hlift
            have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1
            exact fnDelta_cons _ (fnDelta_cons _ ⟨_, pr.revOps_eq⟩)
        | W32 =>
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, Option.some.injEq] at hlift
            subst hlift
            have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1
            exact fnDelta_cons _ (fnDelta_cons _ ⟨_, pr.revOps_eq⟩)
    | ldr rw mw signed rt addr =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases rw with
      | W32 =>
        cases mw with
        | B8 | H16 | X64 => exact liftFnLdrGen_delta hvalid hlift
        | W32 =>
          cases signed with
          | true => exact liftFnLdrGen_delta hvalid hlift
          | false =>
            cases addr with
            | Offset rn imm | UnscaledOffset rn imm =>
              dsimp only at hlift
              cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
              | none => rw [hres] at hlift; exact liftFnLdrGen_delta hvalid hlift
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
                      obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; exact ⟨[], h1⟩
                    | i64 | v128 | flags => simp at hlift
                  | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp at hlift
            | _ => exact liftFnLdrGen_delta hvalid hlift
      | W64 =>
        cases mw with
        | B8 | H16 | W32 => exact liftFnLdrGen_delta hvalid hlift
        | X64 =>
          cases signed with
          | true => exact liftFnLdrGen_delta hvalid hlift
          | false =>
            cases addr with
            | Offset rn imm | UnscaledOffset rn imm =>
              dsimp only at hlift
              cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
              | none => rw [hres] at hlift; exact liftFnLdrGen_delta hvalid hlift
              | some slotId =>
                simp only [hres, bind, Option.bind] at hlift
                cases hsl : readPrivateSlot64 st slotId with
                | none => simp [hsl] at hlift
                | some sv =>
                  simp only [hsl] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; exact ⟨[], h1⟩
            | PostIndex rn imm =>
              cases rn with
              | gpr _ | xzr => exact liftFnLdrGen_delta hvalid hlift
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
                    split at hlift
                    · cases hlift
                    · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; exact ⟨[], h1⟩
            | _ => exact liftFnLdrGen_delta hvalid hlift
    | str mw rt addr =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases mw with
      | B8 | H16 => exact liftFnStrGen_delta hvalid hlift
      | W32 =>
        cases addr with
        | Offset rn imm | UnscaledOffset rn imm =>
          dsimp only at hlift
          cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
          | none => rw [hres] at hlift; exact liftFnStrGen_delta hvalid hlift
          | some slotId =>
            simp only [hres, bind, Option.bind] at hlift
            cases hr : st.readReg32 rt with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨id, st1⟩; simp only [hr] at hlift
              obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hlift
              have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
              rw [h1]; exact ⟨_, pr.revOps_eq⟩
        | _ => exact liftFnStrGen_delta hvalid hlift
      | X64 =>
        cases addr with
        | Offset rn imm | UnscaledOffset rn imm =>
          dsimp only at hlift
          cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
          | none => rw [hres] at hlift; exact liftFnStrGen_delta hvalid hlift
          | some slotId =>
            simp only [hres, bind, Option.bind] at hlift
            cases hsym : readRegSymForSlot64 st rt with
            | none => simp [hsym] at hlift
            | some p =>
              rcases p with ⟨sv, st1⟩; simp only [hsym] at hlift
              obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hlift
              have pr := readRegSymForSlot64_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) (atomBase := 0#64) hsym
              rw [h1]; exact ⟨_, pr.revOps_eq⟩
        | PreIndex rn imm =>
          cases rn with
          | gpr _ | xzr => exact liftFnStrGen_delta hvalid hlift
          | sp =>
            dsimp only at hlift; split at hlift
            · cases hlift
            · cases hres : resolveDirectPrivateSlot lay .sp { st with spOff := st.spOff + imm.toInt } 0#64 8 with
              | none =>
                simp only [hres, bind, Option.bind] at hlift
                cases hmat : materializeEntrySp lay st (st.spOff + imm.toInt) with
                | none => simp [hmat] at hlift
                | some p1 =>
                  rcases p1 with ⟨addrId, st1⟩; simp only [hmat] at hlift
                  cases hval : st1.readReg64 lay rt with
                  | none => simp [hval] at hlift
                  | some p2 =>
                    rcases p2 with ⟨valId, st2⟩; simp only [hval, Option.some.injEq] at hlift; subst hlift
                    have prA := materializeEntrySp_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hmat
                    have prV := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hval
                    exact ⟨Op.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId) :: (prA.bind prV).delta,
                      by dsimp [FnLiftState.pushEffect]; rw [(prA.bind prV).revOps_eq]⟩
              | some slotId =>
                simp only [hres, bind, Option.bind] at hlift
                cases hsym : readRegSymForSlot64 st rt with
                | none => simp [hsym] at hlift
                | some p =>
                  rcases p with ⟨sv, st1⟩; simp only [hsym] at hlift
                  obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hlift
                  have pr := readRegSymForSlot64_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) (atomBase := 0#64) hsym
                  rw [h1]; exact ⟨_, pr.revOps_eq⟩
        | PostIndex rn imm =>
          cases rn with
          | gpr _ | xzr => exact liftFnStrGen_delta hvalid hlift
          | sp =>
            dsimp only at hlift; split at hlift
            · cases hlift
            · cases hres : resolveDirectPrivateSlot lay .sp st 0#64 8 with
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
                    have prA := materializeEntrySp_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hmat
                    have prV := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hval
                    exact ⟨Op.store .X64 (toDeBruijn st2.nextId addrId) (toDeBruijn st2.nextId valId) :: (prA.bind prV).delta,
                      by dsimp [FnLiftState.pushEffect]; rw [(prA.bind prV).revOps_eq]⟩
              | some slotId =>
                simp only [hres, bind, Option.bind] at hlift
                cases hsym : readRegSymForSlot64 st rt with
                | none => simp [hsym] at hlift
                | some p =>
                  rcases p with ⟨sv, st1⟩; simp only [hsym] at hlift
                  obtain ⟨h1, _, _, _⟩ := fnSetLoc_meta hlift
                  have pr := readRegSymForSlot64_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) (atomBase := 0#64) hsym
                  rw [h1]; exact ⟨_, pr.revOps_eq⟩
        | _ => exact liftFnStrGen_delta hvalid hlift
    | stp w rt1 rt2 addr =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W32 =>
        cases addr with
        | Offset _ _ | UnscaledOffset _ _ | PreIndex _ _ | PostIndex _ _ =>
            exact liftFnStpGen32_delta hvalid hlift
        | _ => simp at hlift
      | W64 =>
        cases addr with
        | Offset rn imm =>
          cases hpair : resolveDirectPrivateSlotPair lay rn st imm with
          | none =>
            dsimp only at hlift; rw [hpair] at hlift
            exact liftFnStpGen_delta hvalid hlift
          | some sp =>
            rcases sp with ⟨s1, s2⟩; simp only [hpair, bind, Option.bind] at hlift
            cases h1 : readRegSymForSlot64 st rt1 with
            | none => simp [h1] at hlift
            | some p1 =>
              rcases p1 with ⟨sv1, st1⟩; simp only [h1] at hlift
              cases h2 : readRegSymForSlot64 st1 rt2 with
              | none => simp [h2] at hlift
              | some p2 =>
                rcases p2 with ⟨sv2, st2⟩; simp only [h2] at hlift
                cases hs1 : st2.setLoc (.slot s1) (some sv1) with
                | none => simp [hs1] at hlift
                | some st3 =>
                  simp only [hs1] at hlift
                  obtain ⟨hr1, _, _, _⟩ := fnSetLoc_meta hs1
                  obtain ⟨hr2, _, _, _⟩ := fnSetLoc_meta hlift
                  have pr1 := readRegSymForSlot64_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) (atomBase := 0#64) h1
                  have pr2 := readRegSymForSlot64_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) (atomBase := 0#64) h2
                  rw [hr2, hr1]; exact ⟨_, (pr1.bind pr2).revOps_eq⟩
        | PreIndex rn imm =>
          cases rn with
          | gpr _ | xzr => exact liftFnStpGen_delta hvalid hlift
          | sp =>
            dsimp only at hlift; split at hlift
            · cases hlift
            · cases hpair : resolveDirectPrivateSlotPair lay .sp { st with spOff := st.spOff + imm.toInt } 0#64 with
              | none => simp [hpair] at hlift
              | some sp =>
                rcases sp with ⟨s1, s2⟩; simp only [hpair, bind, Option.bind] at hlift
                cases h1 : readRegSymForSlot64 st rt1 with
                | none => simp [h1] at hlift
                | some p1 =>
                  rcases p1 with ⟨sv1, st1⟩; simp only [h1] at hlift
                  cases h2 : readRegSymForSlot64 st1 rt2 with
                  | none => simp [h2] at hlift
                  | some p2 =>
                    rcases p2 with ⟨sv2, st2⟩; simp only [h2] at hlift
                    cases hs1 : ({ st2 with spOff := st.spOff + imm.toInt } : FnLiftState).setLoc (.slot s1) (some sv1) with
                    | none => simp [hs1] at hlift
                    | some st3 =>
                      simp only [hs1] at hlift
                      obtain ⟨hr1, _, _, _⟩ := fnSetLoc_meta hs1
                      obtain ⟨hr2, _, _, _⟩ := fnSetLoc_meta hlift
                      have pr1 := readRegSymForSlot64_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) (atomBase := 0#64) h1
                      have pr2 := readRegSymForSlot64_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) (atomBase := 0#64) h2
                      rw [hr2, hr1]; exact ⟨_, (pr1.bind pr2).revOps_eq⟩
        | UnscaledOffset _ _ | PostIndex _ _ => exact liftFnStpGen_delta hvalid hlift
        | _ => simp at hlift
    | ldp w signed rt1 rt2 addr =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W32 =>
        cases signed with
        | true => simp at hlift
        | false =>
          cases addr with
          | Offset _ _ | UnscaledOffset _ _ | PreIndex _ _ | PostIndex _ _ =>
              exact liftFnLdpGen32_delta hvalid hlift
          | _ => simp at hlift
      | W64 =>
        cases signed with
        | true =>
          cases addr with
          | Offset _ _ | UnscaledOffset _ _ | PreIndex _ _ | PostIndex _ _ =>
              exact liftFnLdpGenSW_delta hvalid hlift
          | _ => simp at hlift
        | false =>
          cases addr with
          | Offset rn imm =>
            dsimp only at hlift
            by_cases heq : (rt1 == rt2) = true
            · simp [heq] at hlift
            · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
              cases hpair : resolveDirectPrivateSlotPair lay rn st imm with
              | none =>
                rw [hpair] at hlift; dsimp only at hlift
                exact liftFnLdpGen_delta hvalid hlift
              | some sp =>
                rcases sp with ⟨s1, s2⟩; rw [hpair] at hlift; dsimp only [bind, Option.bind] at hlift
                cases h1 : readPrivateSlot64 st s1 with
                | none => simp [h1] at hlift
                | some sv1 =>
                  simp only [h1] at hlift
                  cases h2 : readPrivateSlot64 st s2 with
                  | none => simp [h2] at hlift
                  | some sv2 =>
                    simp only [h2] at hlift
                    cases hw1 : st.writeGpr rt1 sv1 with
                    | none => simp [hw1] at hlift
                    | some st1 =>
                      simp only [hw1] at hlift
                      obtain ⟨hr1, _, _, _, _⟩ := fnWriteGpr_meta hw1
                      obtain ⟨hr2, _, _, _, _⟩ := fnWriteGpr_meta hlift
                      exact ⟨[], hr2.trans hr1⟩
          | PostIndex rn imm =>
            cases rn with
            | gpr _ | xzr => exact liftFnLdpGen_delta hvalid hlift
            | sp =>
              dsimp only at hlift; split at hlift
              · cases hlift
              · cases hpair : resolveDirectPrivateSlotPair lay .sp st 0#64 with
                | none => simp [hpair] at hlift
                | some sp =>
                  rcases sp with ⟨s1, s2⟩; simp only [hpair, bind, Option.bind] at hlift
                  cases h1 : readPrivateSlot64 st s1 with
                  | none => simp [h1] at hlift
                  | some sv1 =>
                    simp only [h1] at hlift
                    cases h2 : readPrivateSlot64 st s2 with
                    | none => simp [h2] at hlift
                    | some sv2 =>
                      simp only [h2] at hlift
                      split at hlift
                      · cases hlift
                      · cases hw1 : ({ st with spOff := st.spOff + imm.toInt } : FnLiftState).writeGpr rt1 sv1 with
                        | none => simp [hw1] at hlift
                        | some st1 =>
                          simp only [hw1] at hlift
                          obtain ⟨hr1, _, _, _, _⟩ := fnWriteGpr_meta hw1
                          obtain ⟨hr2, _, _, _, _⟩ := fnWriteGpr_meta hlift
                          exact ⟨[], hr2.trans hr1⟩
          | UnscaledOffset _ _ | PreIndex _ _ => exact liftFnLdpGen_delta hvalid hlift
          | _ => simp at hlift
    | dataProc1 w op rd rn =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w <;> cases op <;> try simp [reduceCtorEq] at hlift
      all_goals
        first
        | (cases hr : st.readReg64 lay rn with
           | none => simp [hr] at hlift
           | some p =>
             rcases p with ⟨vn, st1⟩; simp only [hr, Option.bind] at hlift
             obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
             have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
             rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩)
        | (cases hr : st.readReg32 rn with
           | none => simp [hr] at hlift
           | some p =>
             rcases p with ⟨vn, st1⟩; simp only [hr, Option.bind] at hlift
             obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
             have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
             rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩)
    | dataProc2 w op rd rn rm =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W64 =>
        cases hr1 : st.readReg64 lay rn with
        | none => simp [hr1] at hlift
        | some p1 =>
          rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
          cases hr2 : st1.readReg64 lay rm with
          | none => simp [hr2] at hlift
          | some p2 =>
            rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
            obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
            have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
              (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
            rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
      | W32 =>
        cases hr1 : st.readReg32 rn with
        | none => simp [hr1] at hlift
        | some p1 =>
          rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
          cases hr2 : st1.readReg32 rm with
          | none => simp [hr2] at hlift
          | some p2 =>
            rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
            obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
            have pr := (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
              (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)
            rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
    | dataProc3 w op rd rn rm ra =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W64 =>
        cases op with
        | MADD =>
          cases ra with
          | xzr =>
            cases hr1 : st.readReg64 lay rn with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg64 lay rm with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                  (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          | gpr idx =>
            cases hr1 : st.readReg64 lay rn with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg64 lay rm with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
                cases hr3 : st2.readReg64 lay (.gpr idx) with
                | none => simp [hr3] at hlift
                | some p3 =>
                  rcases p3 with ⟨va, st3⟩; simp only [hr3] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := ((fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                    (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)).bind
                    (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr3)
                  rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          | sp =>
            cases hr1 : st.readReg64 lay rn with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg64 lay rm with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
                cases hr3 : st2.readReg64 lay .sp with
                | none => simp [hr3] at hlift
                | some p3 =>
                  rcases p3 with ⟨va, st3⟩; simp only [hr3] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := ((fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                    (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)).bind
                    (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr3)
                  rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        | MSUB =>
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
            cases hr2 : st1.readReg64 lay rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              cases hr3 : st2.readReg64 lay ra with
              | none => simp [hr3] at hlift
              | some p3 =>
                rcases p3 with ⟨va, st3⟩; simp only [hr3] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := ((fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                  (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)).bind
                  (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr3)
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        | UMADDL | UMSUBL | SMADDL | SMSUBL =>
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
            cases hr2 : st1.readReg32 rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              cases hr3 : st2.readReg64 lay ra with
              | none => simp [hr3] at hlift
              | some p3 =>
                rcases p3 with ⟨va, st3⟩; simp only [hr3] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := ((fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                  (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)).bind
                  (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr3)
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        | UMULH | SMULH =>
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
            cases hr2 : st1.readReg64 lay rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
      | W32 =>
        cases op with
        | MADD =>
          cases ra with
          | xzr =>
            cases hr1 : st.readReg32 rn with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg32 rm with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                  (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          | gpr idx =>
            cases hr1 : st.readReg32 rn with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg32 rm with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
                cases hr3 : st2.readReg32 (.gpr idx) with
                | none => simp [hr3] at hlift
                | some p3 =>
                  rcases p3 with ⟨va, st3⟩; simp only [hr3] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := ((fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                    (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)).bind
                    (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr3)
                  rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          | sp =>
            cases hr1 : st.readReg32 rn with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg32 rm with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
                cases hr3 : st2.readReg32 .sp with
                | none => simp [hr3] at hlift
                | some p3 =>
                  rcases p3 with ⟨va, st3⟩; simp only [hr3] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := ((fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                    (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)).bind
                    (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr3)
                  rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        | MSUB =>
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
            cases hr2 : st1.readReg32 rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              cases hr3 : st2.readReg32 ra with
              | none => simp [hr3] at hlift
              | some p3 =>
                rcases p3 with ⟨va, st3⟩; simp only [hr3] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := ((fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                  (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)).bind
                  (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr3)
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        | UMADDL | UMSUBL | SMADDL | SMSUBL | UMULH | SMULH => simp at hlift
    | bitfield w op rd rn immr imms =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W64 =>
        cases op with
        | BFM =>
          dsimp only at hlift
          split at hlift
          · cases hr1 : st.readReg64 lay rd with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vd, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg64 lay rn with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vn, st2⟩; simp only [hr2] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                  (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · cases hlift
        | UBFM =>
          dsimp only at hlift
          split at hlift
          · cases hr : st.readReg64 lay rn with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · split at hlift
            · cases hr : st.readReg64 lay rn with
              | none => simp [hr] at hlift
              | some p =>
                rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
            · split at hlift
              · cases hr : st.readReg64 lay rn with
                | none => simp [hr] at hlift
                | some p =>
                  rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
                  obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
                  rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
              · cases hlift
        | SBFM =>
          dsimp only at hlift
          split at hlift
          · cases hr : st.readReg64 lay rn with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · split at hlift
            · cases hr : st.readReg64 lay rn with
              | none => simp [hr] at hlift
              | some p =>
                rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
            · cases hlift
      | W32 =>
        cases op with
        | BFM =>
          dsimp only at hlift
          split at hlift
          · cases hr1 : st.readReg32 rd with
            | none => simp [hr1] at hlift
            | some p1 =>
              rcases p1 with ⟨vd, st1⟩; simp only [hr1, bind, Option.bind] at hlift
              cases hr2 : st1.readReg32 rn with
              | none => simp [hr2] at hlift
              | some p2 =>
                rcases p2 with ⟨vn, st2⟩; simp only [hr2] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                  (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · cases hlift
        | UBFM =>
          dsimp only at hlift
          split at hlift
          · cases hr : st.readReg32 rn with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · split at hlift
            · cases hr : st.readReg32 rn with
              | none => simp [hr] at hlift
              | some p =>
                rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
            · split at hlift
              · cases hr : st.readReg32 rn with
                | none => simp [hr] at hlift
                | some p =>
                  rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hlift
                  have hbase : ∃ d, st1.revOps = d ++ st.revOps :=
                    ⟨_, (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr).revOps_eq⟩
                  split at hlift
                  · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; rw [h1]
                    simp only [FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
                    repeat (first | exact hbase | apply fnDelta_cons)
                  · obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift; rw [h1]
                    simp only [FnLiftState.emit0, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]
                    repeat (first | exact hbase | apply fnDelta_cons)
              · split at hlift
                · cases hr : st.readReg32 rn with
                  | none => simp [hr] at hlift
                  | some p =>
                    rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
                    obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                    have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
                    rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
                · cases hlift
        | SBFM =>
          dsimp only at hlift
          split at hlift
          · cases hr : st.readReg32 rn with
            | none => simp [hr] at hlift
            | some p =>
              rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
          · split at hlift
            · cases hr : st.readReg32 rn with
              | none => simp [hr] at hlift
              | some p =>
                rcases p with ⟨vn, st1⟩; simp only [hr] at hlift
                obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
                have pr := fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr
                rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
            · cases hlift
    | extr w rd rn rm lsb =>
      unfold liftFnInst at hlift; dsimp only at hlift
      cases w with
      | W64 =>
        by_cases hlt : lsb < 64
        · simp only [decide_eq_true hlt, ↓reduceIte] at hlift
          cases hr1 : st.readReg64 lay rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
            cases hr2 : st1.readReg64 lay rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              have pr := (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr1).bind
                (fnReadReg64_run (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hvalid hr2)
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
      | W32 =>
        by_cases hlt : lsb < 32
        · simp only [decide_eq_true hlt, ↓reduceIte] at hlift
          cases hr1 : st.readReg32 rn with
          | none => simp [hr1] at hlift
          | some p1 =>
            rcases p1 with ⟨vn, st1⟩; simp only [hr1, bind, Option.bind] at hlift
            cases hr2 : st1.readReg32 rm with
            | none => simp [hr2] at hlift
            | some p2 =>
              rcases p2 with ⟨vm, st2⟩; simp only [hr2] at hlift
              obtain ⟨h1, _, _, _, _⟩ := fnWriteGpr_meta hlift
              have pr := (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr1).bind
                (fnReadReg32_run (lay := lay) (pl := default) (callees := emptyCalleeEnv) (rb0 := default) (rb := default) hr2)
              rw [h1]; exact fnDelta_cons _ ⟨_, pr.revOps_eq⟩
        · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | ldrSimd _ _ _ => exact liftFnLdrSimdInst_delta hvalid hlift
    | strSimd _ _ _ => exact liftFnStrSimdInst_delta hvalid hlift
    | ldpSimd _ _ _ _ => exact liftFnLdpSimdInst_delta hvalid hlift
    | stpSimd _ _ _ _ => exact liftFnStpSimdInst_delta hvalid hlift
    | fmovGprVec _ _ _ _ _ _ => exact liftFnFmovGprVec_delta hvalid hlift
    | simdImmShift _ _ _ _ _ _ _ => exact liftFnSimdImmShift_delta hlift
    | simdInsDup _ _ _ _ _ _ => exact liftFnSimdInsDup_delta hvalid hlift
    | simdThreeSame _ _ _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inl ⟨_, _, _, _, _, _, _, rfl⟩)
    | simdTwoRegMisc _ _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inl ⟨_, _, _, _, _, _, rfl⟩))
    | simdAcrossLanes _ _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inl ⟨_, _, _, _, _, _, rfl⟩)))
    | simdPermute _ _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inl ⟨_, _, _, _, _, _, rfl⟩))))
    | simdExt _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inr (.inl ⟨_, _, _, _, _, rfl⟩)))))
    | simdTbl _ _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inr (.inr (.inl ⟨_, _, _, _, _, _, rfl⟩))))))
    | simdThreeDiff _ _ _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inr (.inr (.inr (.inl ⟨_, _, _, _, _, _, _, rfl⟩)))))))
    | simdDupScalar _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inl ⟨_, _, _, rfl⟩))))))))
    | simdAddpScalar _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inl ⟨_, _, rfl⟩)))))))))
    | simdShlScalar _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inl ⟨_, _, _, rfl⟩))))))))))
    | simdPmull _ _ _ _ _ => exact liftFnSimdAlu_delta hlift (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inr (.inr ⟨_, _, _, _, _, rfl⟩))))))))))
    | st1SinglePost _ _ _ _ _ _ _ => exact liftFnSimdLdSt1Single_delta hvalid hlift
    | simdLdSt1Single _ _ _ _ _ _ _ _ _ => exact liftFnSimdLdSt1Single_delta hvalid hlift
    | simdLdSt1Multi _ _ _ _ _ _ _ _ => exact liftFnSimdLdSt1Multi_delta hvalid hlift
    | simdLdStMulti _ _ _ _ _ _ _ _ => exact liftFnSimdLdStMulti_delta hvalid hlift
    | simdLd1r _ _ _ _ _ _ => exact liftFnSimdLd1r_delta hvalid hlift
    | simdLd4r _ _ _ _ _ _ => exact liftFnSimdLd4r_delta hvalid hlift
    | ldarStlr w isLoad rn rt =>
      cases isLoad with
      | true => exact liftFnLoadAtomic_delta hvalid hlift
      | false => exact liftFnStoreAtomic_delta hvalid hlift
    | ldxr w _ rn rt => exact liftFnLoadAtomic_delta hvalid hlift
    | ldapr w rn rt => exact liftFnLoadAtomic_delta hvalid hlift
    | atomicRmw op w _ _ rs rn rt => exact liftFnAtomicRmw_delta hvalid hlift
    | cas w _ _ rs rn rt => exact liftFnCas_delta hvalid hlift
    | stxr w _ ws rn rt => exact liftFnStxr_delta hvalid hlift
    | _ => simp [liftFnInst] at hlift

end VDec.Lift
