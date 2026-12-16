/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnRun
import ProofLib.VDec.Lift.LeafAluSound

/-!
# Function-Level ALU Helpers, MoveWide, & Add/Sub Immediate Soundness (`VDec.Lift.FnAluArithSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - Metadata, alignment, and BitVec helpers (`fnWriteGpr_meta`, `fnSetLoc_meta`, `fnDelta_cons`,
    `fnStateRel_writeGprW`, `fnStateRel_setSpOff`, `fnStateRel_rb_sp_align16`,
    `fnStateRel_checkAddrSPAligned`, `readRegSym_spec`, `finishFnBinAlu`, `finishFnBinAlu_withPres`).
  - Soundness lemmas: `liftFnInst_moveWide_sound`, `liftFnInst_addSubImm_sound`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Metadata & BitVec Helpers -/

theorem fnWriteGpr_meta {st st' : FnLiftState} {rd : Reg} {sv : SymVal}
    (hw : st.writeGpr rd sv = some st') :
    st'.revOps = st.revOps ∧ st'.nextId = st.nextId ∧ st'.slots = st.slots ∧
    st'.spOff = st.spOff ∧ st'.flags = st.flags := by
  cases rd with
  | sp => simp [FnLiftState.writeGpr] at hw
  | xzr => simp only [FnLiftState.writeGpr, Option.some.injEq] at hw; subst hw; exact ⟨rfl, rfl, rfl, rfl, rfl⟩
  | gpr idx =>
    simp only [FnLiftState.writeGpr] at hw
    split at hw
    · simp only [Option.some.injEq] at hw; subst hw; exact ⟨rfl, rfl, rfl, rfl, rfl⟩
    · cases hw

theorem fnSetLoc_meta {st st' : FnLiftState} {loc : Loc} {optSv : Option SymVal}
    (hs : st.setLoc loc optSv = some st') :
    st'.revOps = st.revOps ∧ st'.nextId = st.nextId ∧ st'.spOff = st.spOff ∧ st'.flags = st.flags := by
  cases loc with
  | gpr idx =>
    simp only [FnLiftState.setLoc] at hs
    split at hs
    · simp only [Option.some.injEq] at hs; subst hs; exact ⟨rfl, rfl, rfl, rfl⟩
    · cases hs
  | slot slotId =>
    simp only [FnLiftState.setLoc] at hs
    split at hs
    · simp only [Option.some.injEq] at hs; subst hs; exact ⟨rfl, rfl, rfl, rfl⟩
    · cases hs
  | vreg idx =>
    cases optSv with
    | none =>
      simp only [FnLiftState.setLoc, Option.some.injEq] at hs
      subst hs; exact ⟨rfl, rfl, rfl, rfl⟩
    | some sv =>
      cases sv with
      | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp [FnLiftState.setLoc] at hs
      | ssa id ty =>
        cases ty with
        | i32 | i64 | flags => simp [FnLiftState.setLoc] at hs
        | v128 =>
          simp only [FnLiftState.setLoc, Option.some.injEq] at hs
          subst hs; exact ⟨rfl, rfl, rfl, rfl⟩

theorem fnDelta_cons (op : Op) {xs base : List Op}
    (h : ∃ d, xs = d ++ base) : ∃ d, op :: xs = d ++ base := by
  rcases h with ⟨d, rfl⟩; exact ⟨op :: d, rfl⟩

private theorem setPState_writeReg_comm' (rb : MachineRegs) (ps : PState)
    (w : RegWidth) (rd : Reg) (val64 : BitVec 64) :
    (rb.setPState ps).writeReg w rd val64 = applyOptPState (rb.writeReg w rd val64) (some ps) := by
  cases w <;> cases rd with
  | sp => rfl
  | xzr => rfl
  | gpr idx =>
    simp only [MachineRegs.writeReg, MachineRegs.writeReg64, applyOptPState, MachineRegs.setPState]
    cases idx using fin32_elim <;> rfl

theorem fnStateRel_writeGprW {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st st' : FnLiftState} {env : List Val} {rb : MachineRegs}
    {w : RegWidth} {rd : Reg} {id : Nat} {val64 atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hw : st.writeGpr rd (.ssa id (tyOfWidth w)) = some st')
    (hlt : id < st.nextId)
    (hval : match w with
      | .W64 => envGet env (toDeBruijn st.nextId id) = .i64 val64
      | .W32 => envGet env (toDeBruijn st.nextId id) = .i32 (val64.truncate 32)) :
    FnStateRel pl lay rb0 st' env (rb.writeReg w rd val64) atomBase := by
  cases w with
  | W64 =>
    exact fnWriteGpr_stateRel hrel hw (by exact hlt) (by simpa [symValDenotes64, tyOfWidth] using hval)
  | W32 =>
    exact fnWriteGpr32_stateRel hrel hw hlt hval

theorem fnStateRel_setSpOff {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {newOff : Int} {newSp atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hsp_eq : newSp = rb0.sp + BitVec.ofInt 64 newOff)
    (hrange : -(Int.ofNat lay.frameSize) ≤ newOff ∧ newOff ≤ 0)
    (halign : newOff % 16 = 0) :
    FnStateRel pl lay rb0 { st with spOff := newOff } env (rb.writeReg64 .sp newSp) atomBase := by
  refine ⟨hrel.depth, hrel.vdepth, hrel.slots_len, hrel.len_eq, hrel.sp_bound, hrel.sp_align,
    hsp_eq, hrange, halign, hrel.d_saved,
    ?_, hrel.vreg_ok, hrel.slots_wf, hrel.flags_ok⟩
  intro idx sv hi hget
  have hread : (rb.writeReg64 .sp newSp).readReg64 (.gpr idx) = rb.readReg64 (.gpr idx) := by
    dsimp only [MachineRegs.writeReg64, MachineRegs.readReg64]
    cases idx using fin32_elim <;> rfl
  rw [hread]
  exact hrel.gpr_ok idx sv hi hget

theorem fnStateRel_rb_sp_align16 {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) :
    rb.sp.toNat % 16 = 0 := by
  rw [hrel.sp_eq]
  have hle : 0 ≤ -st.spOff := by have := hrel.sp_range.2; omega
  have hk_eq : Int.ofNat (-st.spOff).toNat = -st.spOff := Int.toNat_of_nonneg hle
  have hk_le : (-st.spOff).toNat ≤ rb0.sp.toNat := by
    have h1 := hrel.sp_range.1
    have h2 := hrel.sp_bound
    rw [Int.ofNat_eq_natCast] at h1
    omega
  have hk_mod : (-st.spOff).toNat % 16 = 0 := by
    have hma := hrel.sp_off_align; omega
  have hof : BitVec.ofInt 64 st.spOff = -(BitVec.ofNat 64 (-st.spOff).toNat) := by
    have hneg : ∀ (k : Nat), st.spOff = -(k : Int) → BitVec.ofInt 64 st.spOff = -(BitVec.ofNat 64 k) := by
      intro k hk; rw [hk, BitVec.ofInt_neg, BitVec.ofInt_natCast]
    exact hneg (-st.spOff).toNat (by omega)
  rw [hof, ← BitVec.sub_eq_add_neg, BitVec.toNat_sub_of_le]
  · have := hrel.sp_align; have hlt : (-st.spOff).toNat < 2 ^ 64 := Nat.lt_of_le_of_lt hk_le rb0.sp.isLt
    rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt]; omega
  · have hlt : (-st.spOff).toNat < 2 ^ 64 := Nat.lt_of_le_of_lt hk_le rb0.sp.isLt
    rw [BitVec.le_def, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt]; exact hk_le

theorem fnStateRel_checkAddrSPAligned {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) (addr : AddrMode) :
    checkAddrSPAlignedPure rb addr = true := by
  unfold checkAddrSPAlignedPure checkRegSPAlignedPure
  cases addr.baseReg with
  | sp =>
    exact (bv64_aligned16_iff_mod16 rb.sp).mpr (fnStateRel_rb_sp_align16 hrel)
  | gpr _ | xzr => rfl

theorem readRegSym_spec {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {r : Reg} {sv : SymVal} {atomBase : BitVec 64}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hsym : st.readRegSym r = some sv) :
    symValWf st.nextId sv ∧ symValDenotes64 pl rb0 env st.nextId sv (rb.readReg64 r) atomBase := by
  cases r with
  | sp =>
    simp only [FnLiftState.readRegSym, Option.some.injEq] at hsym
    subst hsym
    exact ⟨trivial, hrel.sp_eq⟩
  | xzr => simp [FnLiftState.readRegSym] at hsym
  | gpr idx =>
    simp only [FnLiftState.readRegSym] at hsym
    split at hsym
    · rename_i h31
      exact hrel.gpr_ok idx sv (of_decide_eq_true h31) hsym
    · cases hsym

theorem readPrivateSlot64_spec {st : FnLiftState} {slotId : Nat} {sv : SymVal}
    (h : readPrivateSlot64 st slotId = some sv) :
    (st.slots[slotId]?).join = some sv ∧ (∀ id, sv ≠ .ssa id .i32) := by
  unfold readPrivateSlot64 at h
  cases hsl : (st.slots[slotId]?).join with
  | none => simp [hsl] at h
  | some sv0 =>
    simp only [hsl] at h
    cases sv0 with
    | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
      simp only [Option.some.injEq] at h; subst h
      exact ⟨rfl, fun _ hne => by cases hne⟩
    | ssa id ty =>
      cases ty with
      | i32 => simp at h
      | i64 | v128 | flags =>
        simp only [Option.some.injEq] at h; subst h
        exact ⟨rfl, fun _ hne => by cases hne⟩

noncomputable def readRegSymForSlot64_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st st1 : FnLiftState} {rb : MachineRegs} {rt : Reg} {sv : SymVal}
    (h : readRegSymForSlot64 st rt = some (sv, st1)) :
    FnPureRunAt pl lay callees rb0 atomBase st st1 rb (fun env1 =>
      (∀ id, sv ≠ .ssa id .i32) ∧
      symValWf st1.nextId sv ∧
      symValDenotes64 pl rb0 env1 st1.nextId sv (rb.readReg64 rt) atomBase) := by
  have hnonxzr : ∀ (r : Reg),
      (match st.readRegSym r with
       | some (.ssa id .i32) =>
           let (id64, st1) := st.emit1 .zext32to64 id
           some (.ssa id64 .i64, st1)
       | some sv0 => some (sv0, st)
       | none =>
           match r with
           | .gpr idx =>
               if decide (idx.toNat < 31) then
                 let (uId, st1) := st.pushOp .undef64
                 some (.ssa uId .i64, st1)
               else none
           | _ => none) = some (sv, st1) →
      FnPureRunAt pl lay callees rb0 atomBase st st1 rb (fun env1 =>
        (∀ id, sv ≠ .ssa id .i32) ∧
        symValWf st1.nextId sv ∧
        symValDenotes64 pl rb0 env1 st1.nextId sv (rb.readReg64 r) atomBase) := by
    intro r hr
    cases hsym : st.readRegSym r with
    | none =>
      simp only [hsym] at hr
      cases r with
      | sp | xzr => simp at hr
      | gpr idx =>
        by_cases hlt : idx.toNat < 31
        · simp only [decide_eq_true hlt, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at hr
          rcases hr with ⟨rfl, rfl⟩
          exact {
            delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
            spOff_eq := rfl, slots_eq := rfl,
            run := fun env _ _ _ hrel hwp => by
              dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
              refine ⟨.i64 (rb.readReg64 (.gpr idx)) :: env,
                fnStateRel_pushOp hrel .undef64 (.i64 (rb.readReg64 (.gpr idx))),
                fun i hi => envGet_cons_succ _ env st.nextId i hi,
                ⟨(fun _ hne => by cases hne), Nat.lt_succ_self _, ?_⟩,
                wpOps_undef64_inv hwp (rb.readReg64 (.gpr idx))⟩
              dsimp only [symValDenotes64, FnLiftState.pushOp]
              exact envGet_cons_zero _ env st.nextId }
        · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hr; cases hr
    | some sv0 =>
      simp only [hsym] at hr
      cases sv0 with
      | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
        simp only [Option.some.injEq, Prod.mk.injEq] at hr
        rcases hr with ⟨rfl, rfl⟩
        exact {
          delta := [], revOps_eq := rfl, nextId_le := Nat.le_refl _,
          spOff_eq := rfl, slots_eq := rfl,
          run := fun env _ _ _ hrel hwp => by
            obtain ⟨hwf, hden⟩ := readRegSym_spec hrel hsym
            exact ⟨env, hrel, fun _ _ => rfl, ⟨(fun _ hne => by cases hne), hwf, hden⟩, hwp⟩ }
      | ssa id ty =>
        cases ty with
        | i32 =>
          simp only [Option.some.injEq, Prod.mk.injEq] at hr
          rcases hr with ⟨rfl, rfl⟩
          exact {
            delta := [.pure .zext32to64 [toDeBruijn st.nextId id]]
            revOps_eq := rfl
            nextId_le := Nat.le_succ _
            spOff_eq := rfl
            slots_eq := rfl
            run := fun env P rest k hrel hwp => by
              obtain ⟨hid_lt, ⟨w32, hget, hv⟩⟩ := readRegSym_spec hrel hsym
              dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
              have hwp' := wpOps_pure_inv hwp
              dsimp only [envGetList] at hwp'
              refine ⟨evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) .zext32to64
                  [envGet env (toDeBruijn st.nextId id)] :: env,
                fnStateRel_pushOp hrel _ _,
                fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
                ⟨(fun _ hne => by cases hne), Nat.lt_succ_self _, ?_⟩, hwp'⟩
              dsimp only [symValDenotes64, FnLiftState.emit1, FnLiftState.pushOp]
              rw [envGet_cons_zero, hget, hv] }
        | i64 | v128 | flags =>
          simp only [Option.some.injEq, Prod.mk.injEq] at hr
          rcases hr with ⟨rfl, rfl⟩
          exact {
            delta := [], revOps_eq := rfl, nextId_le := Nat.le_refl _,
            spOff_eq := rfl, slots_eq := rfl,
            run := fun env _ _ _ hrel hwp => by
              obtain ⟨hwf, hden⟩ := readRegSym_spec hrel hsym
              exact ⟨env, hrel, fun _ _ => rfl, ⟨(fun _ hne => by cases hne), hwf, hden⟩, hwp⟩ }
  unfold readRegSymForSlot64 at h
  cases rt with
  | xzr =>
    simp only [Option.some.injEq, Prod.mk.injEq] at h
    rcases h with ⟨rfl, rfl⟩
    refine ((fnEmit0_run (pl := pl) lay callees rb0 st rb (.const64 0#64)).atBase atomBase).map
      fun env1 ⟨hlt, hget⟩ => ?_
    refine ⟨(fun _ hne => by cases hne), hlt, ?_⟩
    dsimp only [symValDenotes64]
    exact hget
  | sp => exact hnonxzr .sp h
  | gpr idx => exact hnonxzr (.gpr idx) h

theorem bv64_ofInt_add_ofNat (a : Int) (n : Nat) :
    BitVec.ofInt 64 (a + Int.ofNat n) = BitVec.ofInt 64 a + BitVec.ofNat 64 n := by
  rw [Int.ofNat_eq_natCast, BitVec.ofInt_add, BitVec.ofInt_natCast]

theorem bv64_ofInt_sub_ofNat (a : Int) (n : Nat) :
    BitVec.ofInt 64 (a - Int.ofNat n) = BitVec.ofInt 64 a - BitVec.ofNat 64 n := by
  rw [Int.sub_eq_add_neg, Int.ofNat_eq_natCast, BitVec.ofInt_add, BitVec.ofInt_neg,
    BitVec.ofInt_natCast, ← BitVec.sub_eq_add_neg]

private theorem imm12_shift_eq_ofNat (imm12 : BitVec 12) (shift12 : Bool) :
    (if shift12 then (imm12.zeroExtend 64) <<< 12 else imm12.zeroExtend 64) =
      BitVec.ofNat 64 (imm12.toNat * (if shift12 then 4096 else 1)) := by
  cases shift12
  · apply BitVec.eq_of_toNat_eq; simp
  · apply BitVec.eq_of_toNat_eq
    have hlt : imm12.toNat < 2 ^ 12 := imm12.isLt
    simp [Nat.shiftLeft_eq]

/-! ## 3. Generic Binary ALU Finish Helper -/

theorem finishFnBinAlu {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {stBase stEnd : FnLiftState} {envBase : List Val}
    {rb : MachineRegs} {P : SepProp} {opsTail : List Op} {k : List Val → SepProp → Prop}
    {w : RegWidth} {rd : Reg} {vn vm : Nat} {resOp : PureOp} {flOp? : Option PureOp}
    {delta : List Op} {val64 atomBase : BitVec 64} {optPs : Option PState}
    (hrelBase : FnStateRel pl lay rb0 stBase envBase rb atomBase)
    (hvn_lt : vn < stBase.nextId) (hvm_lt : vm < stBase.nextId)
    (hres_eq : match w with
      | .W64 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i64 val64
      | .W32 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i32 (val64.truncate 32))
    (hfl_eq : match flOp?, optPs with
      | none, none => True
      | some fop, some ps => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) fop
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .flags ps
      | _, _ => False)
    (hw : let p3 := stBase.emit2 resOp vn vm
          let st4 := match flOp? with
            | some fop => let pf := p3.2.emit2 fop vn vm; { pf.2 with flags := some pf.1 }
            | none => p3.2
          st4.writeGpr rd (.ssa p3.1 (tyOfWidth w)) = some stEnd)
    (hrev : stEnd.revOps = delta ++ stBase.revOps)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) envBase P k) :
    ∃ env', FnStateRel pl lay rb0 stEnd env' (applyOptPState (rb.writeReg w rd val64) optPs) atomBase ∧
      stEnd.slots = stBase.slots ∧
      (∀ id, id < stBase.nextId →
        envGet env' (toDeBruijn stEnd.nextId id) = envGet envBase (toDeBruijn stBase.nextId id)) ∧
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
  cases flOp? with
  | none =>
    cases optPs with
    | some _ => cases hfl_eq
    | none =>
      dsimp only at hw
      obtain ⟨hwr_rev, hwr_n, hwr_sl, _, _⟩ := fnWriteGpr_meta hw
      have pr := fnEmit2_run (pl := pl) lay callees rb0 stBase rb resOp vn vm
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr_rev).symm hrelBase hwp
      have hres1 := hvrval1 _ _ (fun h => hpres1 vn h) (fun h => hpres1 vm h) hvn_lt hvm_lt
      have hrel2 := fnStateRel_writeGprW hrel1 hw hvr1 (by
        cases w <;> exact hres1.trans hres_eq)
      refine ⟨env1, hrel2, hwr_sl, ?_, hwp1⟩
      intro id hid; rw [hwr_n]; exact hpres1 id hid
  | some fop =>
    cases optPs with
    | none => cases hfl_eq
    | some ps =>
      dsimp only at hw
      obtain ⟨hwr_rev, hwr_n, hwr_sl, _, _⟩ := fnWriteGpr_meta hw
      let p3 := stBase.emit2 resOp vn vm
      let pf := p3.2.emit2 fop vn vm
      have pr3 := fnEmit2_run (pl := pl) lay callees rb0 stBase rb resOp vn vm
      have prf := fnEmit2_run (pl := pl) lay callees rb0 p3.2 rb fop vn vm
      have pr := FnPureRun.bind pr3 prf
      have hrev_f : pf.2.revOps = delta ++ stBase.revOps := by
        simpa [p3, pf] using (hrev.symm.trans hwr_rev).symm
      obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hvr1, hvrval1⟩, hpres12⟩, ⟨hvf2, hvfval2⟩⟩, hwp2⟩ :=
        fnPureRun_exec pr hrev_f hrelBase hwp
      have hvn1 : vn < p3.2.nextId := Nat.lt_of_lt_of_le hvn_lt pr3.nextId_le
      have hvm1 : vm < p3.2.nextId := Nat.lt_of_lt_of_le hvm_lt pr3.nextId_le
      have hvn_e1 : envGet env1 (toDeBruijn p3.2.nextId vn) = envGet envBase (toDeBruijn stBase.nextId vn) := by
        have := hpres12 vn hvn1; rw [← this, hpres2 vn hvn_lt]
      have hvm_e1 : envGet env1 (toDeBruijn p3.2.nextId vm) = envGet envBase (toDeBruijn stBase.nextId vm) := by
        have := hpres12 vm hvm1; rw [← this, hpres2 vm hvm_lt]
      have hres1 := hvrval1 _ _ (fun _ => hvn_e1) (fun _ => hvm_e1) hvn_lt hvm_lt
      have hres2 : envGet env2 (toDeBruijn pf.2.nextId p3.1) =
          evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
            [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] := by
        rw [hpres12 p3.1 hvr1, hres1]
      have hfl2 := hvfval2 _ _ (fun _ => hpres2 vn hvn_lt) (fun _ => hpres2 vm hvm_lt) hvn1 hvm1
      rw [hfl_eq] at hfl2
      have hrel_ps := fnStateRel_withFlags hrel2 hvf2 hfl2
      have hvr2 : p3.1 < pf.2.nextId := Nat.lt_of_lt_of_le hvr1 prf.nextId_le
      have hrel_end := fnStateRel_writeGprW hrel_ps hw hvr2 (by
        cases w <;> exact hres2.trans hres_eq)
      rw [setPState_writeReg_comm'] at hrel_end
      refine ⟨env2, hrel_end, hwr_sl, ?_, hwp2⟩
      intro id hid; rw [hwr_n]; exact hpres2 id hid

theorem finishFnBinAlu_withPres {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {st0 stBase stEnd : FnLiftState} {env0 envBase : List Val}
    {rb : MachineRegs} {P : SepProp} {opsTail : List Op} {k : List Val → SepProp → Prop}
    {w : RegWidth} {rd : Reg} {vn vm : Nat} {resOp : PureOp} {flOp? : Option PureOp}
    {delta : List Op} {val64 atomBase : BitVec 64} {optPs : Option PState}
    (hsl0 : stBase.slots = st0.slots)
    (hle0 : st0.nextId ≤ stBase.nextId)
    (hpres0 : ∀ id, id < st0.nextId →
      envGet envBase (toDeBruijn stBase.nextId id) = envGet env0 (toDeBruijn st0.nextId id))
    (hrelBase : FnStateRel pl lay rb0 stBase envBase rb atomBase)
    (hvn_lt : vn < stBase.nextId) (hvm_lt : vm < stBase.nextId)
    (hres_eq : match w with
      | .W64 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i64 val64
      | .W32 => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) resOp
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .i32 (val64.truncate 32))
    (hfl_eq : match flOp?, optPs with
      | none, none => True
      | some fop, some ps => evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) fop
          [envGet envBase (toDeBruijn stBase.nextId vn), envGet envBase (toDeBruijn stBase.nextId vm)] =
          .flags ps
      | _, _ => False)
    (hw : let p3 := stBase.emit2 resOp vn vm
          let st4 := match flOp? with
            | some fop => let pf := p3.2.emit2 fop vn vm; { pf.2 with flags := some pf.1 }
            | none => p3.2
          st4.writeGpr rd (.ssa p3.1 (tyOfWidth w)) = some stEnd)
    (hrev : stEnd.revOps = delta ++ stBase.revOps)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) envBase P k) :
    ∃ env', FnStateRel pl lay rb0 stEnd env' (applyOptPState (rb.writeReg w rd val64) optPs) atomBase ∧
      stEnd.slots = st0.slots ∧
      (∀ id, id < st0.nextId →
        envGet env' (toDeBruijn stEnd.nextId id) = envGet env0 (toDeBruijn st0.nextId id)) ∧
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
  obtain ⟨env', hrel', hsl', hpres', hwp'⟩ :=
    finishFnBinAlu hrelBase hvn_lt hvm_lt hres_eq hfl_eq hw hrev hwp
  exact ⟨env', hrel', hsl'.trans hsl0,
    fun id hid => (hpres' id (Nat.lt_of_lt_of_le hid hle0)).trans (hpres0 id hid), hwp'⟩

/-! ## 4. Per-Family Pure ALU & Symbolic SP/Mov Soundness Lemmas -/

theorem liftFnInst_moveWide_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {w : RegWidth} {op : MoveWideOp} {rd : Reg} {imm16 : BitVec 16} {hw : Nat}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop} {atomBase : BitVec 64}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .moveWide w op rd imm16 hw, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .moveWide w op rd imm16 hw, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift
  dsimp only at hlift
  let shifted : BitVec 64 := (imm16.zeroExtend 64) <<< hw
  cases w <;> cases op
  · -- W32, MOVN
    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.const32 ((~~~shifted).truncate 32))
    obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    dsimp only [evalPureOp] at hval1
    have hrel' := fnWriteGpr32_stateRel hrel1 hlift hv1 hval1
    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
      (hcont env1 _ hrel' hsl (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
    dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg, MachineRegs.writeReg32]
    rw [atomOff_add4]
  · -- W32, MOVZ
    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.const32 (shifted.truncate 32))
    obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    dsimp only [evalPureOp] at hval1
    have hrel' := fnWriteGpr32_stateRel hrel1 hlift hv1 hval1
    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
      (hcont env1 _ hrel' hsl (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
    dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg, MachineRegs.writeReg32]
    rw [atomOff_add4]
  · -- W32, MOVK
    cases hr : st.readReg32 rd with
    | none => simp [hr] at hlift
    | some p1 =>
      rcases p1 with ⟨oldId, st1⟩; simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
      let mask32 : BitVec 32 := (~~~(0xffff#64 <<< hw)).truncate 32
      let p2 := st1.emit0 (.const32 mask32)
      let p3 := p2.2.emit2 .and32 oldId p2.1
      let p4 := p3.2.emit0 (.const32 (shifted.truncate 32))
      let p5 := p4.2.emit2 .or32 p3.1 p4.1
      have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
      have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const32 mask32)
      have pr3 := fnEmit2_run (pl := pl) lay callees rb0 p2.2 rb .and32 oldId p2.1
      have pr4 := fnEmit0_run (pl := pl) lay callees rb0 p3.2 rb (.const32 (shifted.truncate 32))
      have pr5 := fnEmit2_run (pl := pl) lay callees rb0 p4.2 rb .or32 p3.1 p4.1
      have pr := (((pr1.bind pr2).bind pr3).bind pr4).bind pr5
      have hrev5 : p5.2.revOps = delta ++ st.revOps := by
        simpa [p2, p3, p4, p5, mask32, shifted] using (hrev.symm.trans hwr).symm
      obtain ⟨env5, hrel5, hpres5,
        ⟨⟨env4, ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨ho1, hov1⟩, hp12⟩, ⟨hm2, hmv2⟩⟩, hp23⟩, ⟨hc3, hcv3⟩⟩, hp34⟩, ⟨hi4, hiv4⟩⟩, hp45⟩, ⟨hr5, hrv5⟩⟩,
        hwp5⟩ := fnPureRun_exec pr hrev5 hrel hwp
      have ho2 : oldId < p2.2.nextId := Nat.lt_of_lt_of_le ho1 pr2.nextId_le
      have hc4 : p3.1 < p4.2.nextId := Nat.lt_of_lt_of_le hc3 pr4.nextId_le
      have hov3 := (hp23 oldId ho2).trans ((hp12 oldId ho1).trans hov1)
      have hmv3 := (hp23 p2.1 hm2).trans (by simpa [evalPureOp] using hmv2)
      have hcl3 := hcv3 _ _ (fun _ => hov3) (fun _ => hmv3) ho2 hm2
      have hcl5 := (hp45 p3.1 hc4).trans ((hp34 p3.1 hc3).trans hcl3)
      have hi5 := (hp45 p4.1 hi4).trans (by simpa [evalPureOp] using hiv4)
      have hres5 := hrv5 _ _ (fun _ => hcl5) (fun _ => hi5) hc4 hi4
      have hrel' := fnWriteGpr32_stateRel
        (w := (((rb.readReg .W32 rd &&& ~~~(0xffff#64 <<< hw)) ||| shifted).truncate 32))
        hrel5 hlift hr5 (by
          rw [hres5]; dsimp only [evalPureOp, Val.as32]; congr 1
          apply BitVec.eq_of_getLsbD_eq; intro i hi
          have hi64 : i < 64 := by omega
          simp [mask32, shifted, MachineRegs.readReg, MachineRegs.readReg32, hi, hi64])
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env5 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres5 id hid) hwp5)
      dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg, MachineRegs.writeReg32]
      rw [atomOff_add4]
  · -- W64, MOVN
    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.const64 (~~~shifted))
    obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    dsimp only [evalPureOp] at hval1
    have hrel' := fnWriteGpr_stateRel hrel1 hlift hv1 (by simpa [symValDenotes64] using hval1)
    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
      (hcont env1 _ hrel' hsl (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
    dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg]
    rw [atomOff_add4]
  · -- W64, MOVZ
    obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
    have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.const64 shifted)
    obtain ⟨env1, hrel1, hpres1, ⟨hv1, hval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    dsimp only [evalPureOp] at hval1
    have hrel' := fnWriteGpr_stateRel hrel1 hlift hv1 (by simpa [symValDenotes64] using hval1)
    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
      (hcont env1 _ hrel' hsl (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
    dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg]
    rw [atomOff_add4]
  · -- W64, MOVK
    cases hr : st.readReg64 lay rd with
    | none => simp [hr] at hlift
    | some p1 =>
      rcases p1 with ⟨oldId, st1⟩; simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
      let mask64 : BitVec 64 := ~~~(0xffff#64 <<< hw)
      let p2 := st1.emit0 (.const64 mask64)
      let p3 := p2.2.emit2 .and64 oldId p2.1
      let p4 := p3.2.emit0 (.const64 shifted)
      let p5 := p4.2.emit2 .or64 p3.1 p4.1
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const64 mask64)
      have pr3 := fnEmit2_run (pl := pl) lay callees rb0 p2.2 rb .and64 oldId p2.1
      have pr4 := fnEmit0_run (pl := pl) lay callees rb0 p3.2 rb (.const64 shifted)
      have pr5 := fnEmit2_run (pl := pl) lay callees rb0 p4.2 rb .or64 p3.1 p4.1
      have pr := (((pr1.bind pr2).bind pr3).bind pr4).bind pr5
      have hrev5 : p5.2.revOps = delta ++ st.revOps := by
        simpa [p2, p3, p4, p5, mask64, shifted] using (hrev.symm.trans hwr).symm
      obtain ⟨env5, hrel5, hpres5,
        ⟨⟨env4, ⟨⟨env3, ⟨⟨env2, ⟨⟨env1, ⟨ho1, hov1⟩, hp12⟩, ⟨hm2, hmv2⟩⟩, hp23⟩, ⟨hc3, hcv3⟩⟩, hp34⟩, ⟨hi4, hiv4⟩⟩, hp45⟩, ⟨hr5, hrv5⟩⟩,
        hwp5⟩ := fnPureRun_exec pr hrev5 hrel hwp
      have ho2 : oldId < p2.2.nextId := Nat.lt_of_lt_of_le ho1 pr2.nextId_le
      have hc4 : p3.1 < p4.2.nextId := Nat.lt_of_lt_of_le hc3 pr4.nextId_le
      have hov3 := (hp23 oldId ho2).trans ((hp12 oldId ho1).trans hov1)
      have hmv3 := (hp23 p2.1 hm2).trans (by simpa [evalPureOp] using hmv2)
      have hcl3 := hcv3 _ _ (fun _ => hov3) (fun _ => hmv3) ho2 hm2
      have hcl5 := (hp45 p3.1 hc4).trans ((hp34 p3.1 hc3).trans hcl3)
      have hi5 := (hp45 p4.1 hi4).trans (by simpa [evalPureOp] using hiv4)
      have hres5 := hrv5 _ _ (fun _ => hcl5) (fun _ => hi5) hc4 hi4
      have hrel' := fnWriteGpr_stateRel
        (v := ((rb.readReg .W64 rd &&& ~~~(0xffff#64 <<< hw)) ||| shifted))
        hrel5 hlift hr5 (by
          rw [symValDenotes64, hres5]
          simp [evalPureOp, Val.as64, mask64, shifted, MachineRegs.readReg])
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env5 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres5 id hid) hwp5)
      dsimp only [evalPureInstr?, evalMoveWidePure, MachineRegs.writeReg]
      rw [atomOff_add4]

private theorem liftFnInst_addSubImm_gen {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {w : RegWidth} {op : AddSubOp} {rd rn : Reg} {imm12 : BitVec 12} {shift12 : Bool}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop} {atomBase : BitVec 64}
    (hgl : liftFnAddSubImmGen lay st w op rd rn imm12 shift12 = some st')
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .addSubImm w op rd rn imm12 shift12, reloc := .none } = true)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnAddSubImmGen at hgl
  let imm : BitVec 64 := if shift12 then (imm12.zeroExtend 64) <<< 12 else imm12.zeroExtend 64
  let awc := evalAddSubNoCarry w op (rb.readReg w rn) imm
  let rbNext := applyOptPState (rb.writeReg w rd awc.1) awc.2
  have himm64_eq : (imm12.zeroExtend 64) <<< (if shift12 then 12 else 0) = imm := by
    cases shift12 <;> simp [imm]
  have himm32_eq : (imm12.zeroExtend 32) <<< (if shift12 then 12 else 0) = imm.truncate 32 := by
    cases shift12 <;> (apply BitVec.eq_of_toNat_eq; have := imm12.isLt; simp [imm, Nat.shiftLeft_eq])
  cases w with
  | W64 =>
    dsimp only at hgl
    cases hr : st.readReg64 lay rn with
    | none => simp [hr] at hgl
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hgl
      let imm64 : BitVec 64 := (imm12.zeroExtend 64) <<< (if shift12 then 12 else 0)
      have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
      have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const64 imm64)
      have pr12 := pr1.bind pr2
      let p2 := st1.emit0 (.const64 imm64)
      cases op
      all_goals
        obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
        have hdTail : ∃ dTail, st'.revOps = dTail ++ p2.2.revOps := by
          rw [hwr]; simp only [p2, FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
          repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
        rcases hdTail with ⟨dTail, hdTail⟩
        have hdeq : delta = dTail ++ pr12.delta := by
          have h1 : st'.revOps = (dTail ++ pr12.delta) ++ st.revOps := by
            rw [hdTail]; dsimp only [p2]; rw [pr12.revOps_eq, List.append_assoc]
          exact List.append_cancel_right (hrev.symm.trans h1)
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvi2, hvival2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr12 pr12.revOps_eq hrel hwp
        have hvn2 : vn < p2.2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
        have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
        have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
            (∀ id, id < st.nextId →
              envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
            wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
          dsimp only [rbNext, awc, evalAddSubNoCarry]
          first
          | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W64)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, imm64, himm64_eq, MachineRegs.readReg])
              trivial hgl hdTail hwp2
          | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W64)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, imm64, himm64_eq, MachineRegs.readReg])
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, imm64, himm64_eq, MachineRegs.readReg])
              hgl hdTail hwp2
        obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env' _ hrel' hsl' hpres' hwp')
        dsimp only [evalPureInstr?, evalAddSubImmPure, rbNext, awc, imm]
        rw [atomOff_add4]
  | W32 =>
    dsimp only at hgl
    cases hr : st.readReg32 rn with
    | none => simp [hr] at hgl
    | some p =>
      rcases p with ⟨vn, st1⟩; simp only [hr, bind, Option.bind] at hgl
      let imm32 : BitVec 32 := (imm12.zeroExtend 32) <<< (if shift12 then 12 else 0)
      have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
      have pr2 := fnEmit0_run (pl := pl) lay callees rb0 st1 rb (.const32 imm32)
      have pr12 := pr1.bind pr2
      let p2 := st1.emit0 (.const32 imm32)
      cases op
      all_goals
        obtain ⟨hwr, _, _, _, _⟩ := fnWriteGpr_meta hgl
        have hdTail : ∃ dTail, st'.revOps = dTail ++ p2.2.revOps := by
          rw [hwr]; simp only [p2, FnLiftState.emit0, FnLiftState.emit2, FnLiftState.pushOp]
          repeat (first | exact ⟨[], rfl⟩ | apply fnDelta_cons)
        rcases hdTail with ⟨dTail, hdTail⟩
        have hdeq : delta = dTail ++ pr12.delta := by
          have h1 : st'.revOps = (dTail ++ pr12.delta) ++ st.revOps := by
            rw [hdTail]; dsimp only [p2]; rw [pr12.revOps_eq, List.append_assoc]
          exact List.append_cancel_right (hrev.symm.trans h1)
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨hvn1, hvnval1⟩, hpres12⟩, ⟨hvi2, hvival2⟩⟩, hwp2⟩ :=
          fnPureRun_exec pr12 pr12.revOps_eq hrel hwp
        have hvn2 : vn < p2.2.nextId := Nat.lt_of_lt_of_le hvn1 pr2.nextId_le
        have hvn_e2 := (hpres12 vn hvn1).trans hvnval1
        have hfin : ∃ env', FnStateRel pl lay rb0 st' env' rbNext atomBase ∧ st'.slots = st.slots ∧
            (∀ id, id < st.nextId →
              envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) ∧
            wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k := by
          dsimp only [rbNext, awc, evalAddSubNoCarry]
          first
          | exact finishFnBinAlu_withPres (flOp? := none) (optPs := none) (w := .W32)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, imm32, himm32_eq, MachineRegs.readReg, MachineRegs.readReg32])
              trivial hgl hdTail hwp2
          | exact finishFnBinAlu_withPres (flOp? := some _) (optPs := some _) (w := .W32)
              pr12.slots_eq pr12.nextId_le hpres02 hrel2 hvn2 hvi2
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, imm32, himm32_eq, MachineRegs.readReg, MachineRegs.readReg32])
              (by rw [hvn_e2, hvival2]; simp [evalPureOp, imm32, himm32_eq, MachineRegs.readReg, MachineRegs.readReg32])
              hgl hdTail hwp2
        obtain ⟨env', hrel', hsl', hpres', hwp'⟩ := hfin
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env' _ hrel' hsl' hpres' hwp')
        dsimp only [evalPureInstr?, evalAddSubImmPure, rbNext, awc, imm]
        rw [atomOff_add4]

theorem liftFnInst_addSubImm_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs}
    {off : Nat} {w : RegWidth} {op : AddSubOp} {rd rn : Reg} {imm12 : BitVec 12} {shift12 : Bool}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop} {atomBase : BitVec 64}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .addSubImm w op rd rn imm12 shift12, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .addSubImm w op rd rn imm12 shift12, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  let immVal : Nat := imm12.toNat * (if shift12 then 4096 else 1)
  let imm : BitVec 64 := if shift12 then (imm12.zeroExtend 64) <<< 12 else imm12.zeroExtend 64
  unfold liftFnInst at hlift
  dsimp only at hlift
  cases hsym : st.readRegSym rn with
  | none =>
    rw [hsym] at hlift
    exact liftFnInst_addSubImm_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
  | some sv =>
    rw [hsym] at hlift
    cases sv with
    | ssa _ _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
      exact liftFnInst_addSubImm_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
    | entrySp baseOff =>
      obtain ⟨_, hbase_eq⟩ := readRegSym_spec hrel hsym
      dsimp only [symValDenotes64] at hbase_eq
      cases w with
      | W32 => exact liftFnInst_addSubImm_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
      | W64 =>
        cases op with
        | ADDS | SUBS => exact liftFnInst_addSubImm_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
        | SUB =>
          cases rd with
          | xzr => exact liftFnInst_addSubImm_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
          | sp =>
            dsimp only at hlift
            by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ baseOff - Int.ofNat immVal) &&
                decide (baseOff - Int.ofNat immVal ≤ 0) && ((baseOff - Int.ofNat immVal) % 16 == 0)) = true
            · simp only [immVal, hcond, ↓reduceIte, Option.some.injEq] at hlift; subst hlift
              have hd : delta = [] := List.append_cancel_right (hrev.symm.trans rfl)
              subst hd
              simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
              have hsp_new : rb.readReg .W64 rn - imm = rb0.sp + BitVec.ofInt 64 (baseOff - Int.ofNat immVal) := by
                dsimp only [imm, immVal]
                rw [MachineRegs.readReg, hbase_eq, imm12_shift_eq_ofNat, bv64_ofInt_sub_ofNat,
                  BitVec.sub_eq_add_neg, BitVec.sub_eq_add_neg, BitVec.add_assoc]
              have hrel' := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env _ hrel' rfl (fun _ _ => rfl) hwp)
              dsimp only [evalPureInstr?, evalAddSubImmPure, evalAddSubNoCarry, applyOptPState, MachineRegs.writeReg]
              rw [atomOff_add4]
            · simp only [immVal, Bool.eq_false_iff.mpr hcond, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
          | gpr idx =>
            dsimp only at hlift
            by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ baseOff - Int.ofNat immVal) &&
                decide (baseOff - Int.ofNat immVal ≤ 0)) = true
            · simp only [immVal, hcond, ↓reduceIte] at hlift
              obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
              have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
              subst hd
              have hval_new : rb.readReg .W64 rn - imm = rb0.sp + BitVec.ofInt 64 (baseOff - Int.ofNat immVal) := by
                dsimp only [imm, immVal]
                rw [MachineRegs.readReg, hbase_eq, imm12_shift_eq_ofNat, bv64_ofInt_sub_ofNat,
                  BitVec.sub_eq_add_neg, BitVec.sub_eq_add_neg, BitVec.add_assoc]
              have hrel' := fnWriteGpr_stateRel (v := rb.readReg .W64 rn - imm) hrel hlift trivial hval_new
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env _ hrel' hsl (fun _ _ => by rw [hn]) hwp)
              dsimp only [evalPureInstr?, evalAddSubImmPure, evalAddSubNoCarry, applyOptPState, MachineRegs.writeReg]
              rw [atomOff_add4]
            · simp only [immVal, Bool.eq_false_iff.mpr hcond, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
        | ADD =>
          cases rd with
          | xzr => exact liftFnInst_addSubImm_gen hlift hvalid hctx hatom_align hchk hrev hrel hwp hcont
          | sp =>
            dsimp only at hlift
            by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ baseOff + Int.ofNat immVal) &&
                decide (baseOff + Int.ofNat immVal ≤ 0) && ((baseOff + Int.ofNat immVal) % 16 == 0)) = true
            · simp only [immVal, hcond, ↓reduceIte, Option.some.injEq] at hlift; subst hlift
              have hd : delta = [] := List.append_cancel_right (hrev.symm.trans rfl)
              subst hd
              simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
              have hsp_new : rb.readReg .W64 rn + imm = rb0.sp + BitVec.ofInt 64 (baseOff + Int.ofNat immVal) := by
                dsimp only [imm, immVal]
                rw [MachineRegs.readReg, hbase_eq, imm12_shift_eq_ofNat, bv64_ofInt_add_ofNat, BitVec.add_assoc]
              have hrel' := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env _ hrel' rfl (fun _ _ => rfl) hwp)
              dsimp only [evalPureInstr?, evalAddSubImmPure, evalAddSubNoCarry, applyOptPState, MachineRegs.writeReg]
              rw [atomOff_add4]
            · simp only [immVal, Bool.eq_false_iff.mpr hcond, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
          | gpr idx =>
            dsimp only at hlift
            by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ baseOff + Int.ofNat immVal) &&
                decide (baseOff + Int.ofNat immVal ≤ 0)) = true
            · simp only [immVal, hcond, ↓reduceIte] at hlift
              obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
              have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
              subst hd
              have hval_new : rb.readReg .W64 rn + imm = rb0.sp + BitVec.ofInt 64 (baseOff + Int.ofNat immVal) := by
                dsimp only [imm, immVal]
                rw [MachineRegs.readReg, hbase_eq, imm12_shift_eq_ofNat, bv64_ofInt_add_ofNat, BitVec.add_assoc]
              have hrel' := fnWriteGpr_stateRel (v := rb.readReg .W64 rn + imm) hrel hlift trivial hval_new
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env _ hrel' hsl (fun _ _ => by rw [hn]) hwp)
              dsimp only [evalPureInstr?, evalAddSubImmPure, evalAddSubNoCarry, applyOptPState, MachineRegs.writeReg]
              rw [atomOff_add4]
            · simp only [immVal, Bool.eq_false_iff.mpr hcond, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift

end VDec.Lift
