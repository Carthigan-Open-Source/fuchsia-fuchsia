/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnBlockInitSound

/-!
# Function-Level Return-Register & Control-Flow Edge Runs (`VDec.Lift.FnEdgeSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `valsMatchRetRegs`, `fnReadRetRegs_run`, `liftFnJumpArgs_run`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 3. Pure Runs for Return Registers & Edge Locations -/

private noncomputable def materialize64_any_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st st' : FnLiftState} {rb : MachineRegs} {sv : SymVal} {id : Nat}
    (hvalid : lay.checkValid = true)
    (h : materialize64 lay st sv = some (id, st'))
    (hwf : ∀ env, FnStateRel pl lay rb0 st env rb atomBase → symValWf st.nextId sv) :
    FnPureRunAt pl lay callees rb0 atomBase st st' rb (fun env' =>
      id < st'.nextId ∧
      ∀ v, symValDenotes64 pl rb0 env' st'.nextId sv v atomBase →
        envGet env' (toDeBruijn st'.nextId id) = .i64 v) := by
  cases sv with
  | symPage _ target addend =>
    simp only [materialize64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    let v0 : BitVec 64 := Arm64.Obj.pageOf (pl.resolveTarget target addend)
    exact {
      delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        refine ⟨.i64 v0 :: env, fnStateRel_pushOp hrel .undef64 (.i64 v0),
          fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
          ⟨Nat.lt_succ_self _, fun v hv => ?_⟩,
          wpOps_undef64_inv hwp v0⟩
        dsimp only [symValDenotes64] at hv
        rw [hv, envGet_cons_zero] }
  | gotPage _ target =>
    simp only [materialize64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    let v0 : BitVec 64 := Arm64.Obj.pageOf (pl.gotSlot target)
    exact {
      delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        refine ⟨.i64 v0 :: env, fnStateRel_pushOp hrel .undef64 (.i64 v0),
          fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
          ⟨Nat.lt_succ_self _, fun v hv => ?_⟩,
          wpOps_undef64_inv hwp v0⟩
        dsimp only [symValDenotes64] at hv
        rw [hv, envGet_cons_zero] }
  | codeAnchor anchorOff =>
    simp only [materialize64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    let v0 : BitVec 64 := atomBase + BitVec.ofNat 64 anchorOff
    exact {
      delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        refine ⟨.i64 v0 :: env, fnStateRel_pushOp hrel .undef64 (.i64 v0),
          fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
          ⟨Nat.lt_succ_self _, fun v hv => ?_⟩,
          wpOps_undef64_inv hwp v0⟩
        dsimp only [symValDenotes64] at hv
        rw [hv, envGet_cons_zero] }
  | codeTarget anchorOff offId shift =>
    simp only [materialize64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact {
      delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        have hltOff : offId < st.nextId := hwf env hrel
        let w0 : BitVec 64 := (envGet env (toDeBruijn st.nextId offId)).as64
        let v0 : BitVec 64 := (atomBase + BitVec.ofNat 64 anchorOff) + (w0 <<< shift)
        refine ⟨.i64 v0 :: env, fnStateRel_pushOp hrel .undef64 (.i64 v0),
          fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
          ⟨Nat.lt_succ_self _, fun v hv => ?_⟩,
          wpOps_undef64_inv hwp v0⟩
        dsimp only [symValDenotes64] at hv
        obtain ⟨w, hwGet, hvEq⟩ := hv
        rw [envGet_cons_succ _ env st.nextId offId hltOff] at hwGet
        have hwEq : w0 = w := by dsimp only [w0]; rw [hwGet]
        rw [hvEq, ← hwEq, envGet_cons_zero] }
  | savedCallee c =>
    simp only [materialize64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact {
      delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        refine ⟨.i64 (c.read rb0) :: env, fnStateRel_pushOp hrel .undef64 (.i64 (c.read rb0)),
          fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
          ⟨Nat.lt_succ_self _, fun v hv => ?_⟩,
          wpOps_undef64_inv hwp (c.read rb0)⟩
        dsimp only [symValDenotes64] at hv
        rw [hv, envGet_cons_zero] }
  | savedD c =>
    simp only [materialize64, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact {
      delta := [.undef64], revOps_eq := rfl, nextId_le := Nat.le_succ _,
      spOff_eq := rfl, slots_eq := rfl,
      run := fun env _ _ _ hrel hwp => by
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
        refine ⟨.i64 (c.read rb0) :: env, fnStateRel_pushOp hrel .undef64 (.i64 (c.read rb0)),
          fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
          ⟨Nat.lt_succ_self _, fun v hv => ?_⟩,
          wpOps_undef64_inv hwp (c.read rb0)⟩
        dsimp only [symValDenotes64] at hv
        rw [hv, envGet_cons_zero] }
  | entrySp off =>
    have pr := (materializeEntrySp_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid h).atBase atomBase
    exact pr.map fun env' ⟨hlt, hget⟩ => ⟨hlt, fun v hv => by rw [hget, hv]⟩
  | ssa sId ty =>
    cases ty with
    | v128 | flags => simp [materialize64] at h
    | i64 =>
      simp only [materialize64, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      exact {
        delta := [], revOps_eq := rfl, nextId_le := Nat.le_refl _,
        spOff_eq := rfl, slots_eq := rfl,
        run := fun env _ _ _ hrel hwp =>
          ⟨env, hrel, fun _ _ => rfl, ⟨hwf env hrel, fun _ hv => hv⟩, hwp⟩ }
    | i32 =>
      simp only [materialize64, Option.some.injEq] at h
      obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
      exact {
        delta := [.pure .zext32to64 [toDeBruijn st.nextId sId]],
        revOps_eq := rfl, nextId_le := Nat.le_succ _,
        spOff_eq := rfl, slots_eq := rfl,
        run := fun env P rest k hrel hwp => by
          have hs_lt : sId < st.nextId := hwf env hrel
          dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
          have hwp' := wpOps_pure_inv hwp
          dsimp only [envGetList] at hwp'
          refine ⟨evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) .zext32to64
              [envGet env (toDeBruijn st.nextId sId)] :: env,
            fnStateRel_pushOp hrel _ _,
            fun i hlt => envGet_cons_succ _ env st.nextId i hlt,
            ⟨Nat.lt_succ_self _, fun v hv => ?_⟩, hwp'⟩
          rcases hv with ⟨w, hget', rfl⟩
          rw [envGet_cons_succ _ env st.nextId sId hs_lt] at hget'
          rw [envGet_cons_zero, hget'] }

/-- Agreement between a return register list `regs : List (Reg × Ty)` in `rb` and `vals : List Val`. -/
@[expose] def valsMatchRetRegs (rb : MachineRegs) : List (Reg × Ty) → List Val → Prop
  | [], [] => True
  | (r, .i64) :: rest, .i64 v :: vrest => rb.readReg64 r = v ∧ valsMatchRetRegs rb rest vrest
  | (r, .i32) :: rest, .i32 v :: vrest => rb.readReg32 r = v ∧ valsMatchRetRegs rb rest vrest
  | _, _ => False

noncomputable def fnReadRetRegs_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {st st' : FnLiftState} {rb : MachineRegs}
    {regs : List (Reg × Ty)} {ids : List Nat}
    (hvalid : lay.checkValid = true)
    (h : liftFnReadRetRegs lay st regs = some (ids, st')) :
    FnPureRun pl lay callees rb0 st st' rb (fun env' =>
      (∀ id ∈ ids, id < st'.nextId) ∧
      valsMatchRetRegs rb regs (envGetList env' (ids.map (toDeBruijn st'.nextId)))) := by
  induction regs generalizing st ids with
  | nil =>
    simp only [liftFnReadRetRegs, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact (FnPureRun.refl (pl := pl) lay callees rb0 st rb).map fun _ _ => ⟨(fun _ hm => nomatch hm), trivial⟩
  | cons pair rest ih =>
    rcases pair with ⟨r, ty⟩
    unfold liftFnReadRetRegs at h
    cases ty with
    | i32 | v128 | flags => simp at h
    | i64 =>
      cases hr : st.readReg64 lay r with
      | none => simp [hr] at h
      | some p1 =>
        rcases p1 with ⟨id1, st1⟩; simp only [hr, bind, Option.bind] at h
        cases hrest : liftFnReadRetRegs lay st1 rest with
        | none => simp [hrest] at h
        | some p2 =>
          rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
          have pr2 := ih hrest
          refine (pr1.bind pr2).map fun env2 ⟨⟨env1, ⟨hid1, hval1⟩, hpres12⟩, ⟨hmem2, hvm2⟩⟩ => ?_
          have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
          have hv2 : envGet env2 (toDeBruijn st2.nextId id1) = .i64 (rb.readReg64 r) := by
            rw [hpres12 id1 hid1, hval1]
          refine ⟨fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩
          rw [List.map_cons, envGetList_cons', hv2]
          exact ⟨rfl, hvm2⟩

/-- Pointwise agreement between one location (`.i64` GPR/slot, `.i32` private slot, or `.v128` VReg)
    in `st`/`rb` and a materialized SSA value in `env`. -/
private def ssaLocValOk (pl : LinkPlacement) (rb0 rb : MachineRegs) (st : FnLiftState) (env : List Val) (n : Nat)
    (loc : Loc) (ty : Ty) (val : Val) (atomBase : BitVec 64 := 0#64) : Prop :=
  match loc, ty with
  | .gpr idx, .i64 => idx.toNat < 31 ∧ val = .i64 (rb.readReg64 (.gpr idx))
  | .slot sid, .i64 =>
      ∃ svSrc, (st.slots[sid]?).join = some svSrc ∧
        (∀ id, svSrc ≠ .ssa id .i32) ∧
        ∀ v, symValDenotes64 pl rb0 env n svSrc v atomBase → val = .i64 v
  | .slot sid, .i32 =>
      ∃ idSrc, (st.slots[sid]?).join = some (.ssa idSrc .i32) ∧
        val = envGet env (toDeBruijn n idSrc)
  | .vreg idx, .v128 => val = .v128 (rb.readVReg128 idx)
  | _, _ => False

/-- Allowed block-entry SSA parameter type predicate matching `FnHints.allBlockIn64`. -/
private def locFullWidthTy : Loc × Ty → Prop
  | (.gpr _, .i64) => True
  | (.slot _, .i64) => True
  | (.slot _, .i32) => True
  | (.vreg _, .v128) => True
  | _ => False

private theorem ssaLocValOk_slots_congr {pl : LinkPlacement} {rb0 rb : MachineRegs}
    {st st1 : FnLiftState} {env : List Val} {n : Nat} {loc : Loc} {ty : Ty} {val : Val} {atomBase : BitVec 64}
    (hsl : st1.slots = st.slots)
    (h : ssaLocValOk pl rb0 rb st1 env n loc ty val atomBase) :
    ssaLocValOk pl rb0 rb st env n loc ty val atomBase := by
  cases loc with
  | gpr _ | vreg _ => cases ty <;> exact h
  | slot sid =>
    cases ty with
    | i32 =>
      rcases h with ⟨idS, hslS, heq⟩
      rw [hsl] at hslS; exact ⟨idS, hslS, heq⟩
    | i64 =>
      rcases h with ⟨svS, hslS, hnon32, hdenS⟩
      rw [hsl] at hslS; exact ⟨svS, hslS, hnon32, hdenS⟩
    | v128 | flags => exact h

private noncomputable def liftReadLocList_run {pl : LinkPlacement} {lay : FrameLayout} {callees : CalleeEnv}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st st' : FnLiftState} {rb : MachineRegs}
    {locs : List (Loc × Ty)} {ids : List Nat}
    (hvalid : lay.checkValid = true)
    (hall64 : ∀ p ∈ locs, locFullWidthTy p)
    (h : liftReadLocList lay st locs = some (ids, st')) :
    FnPureRunAt pl lay callees rb0 atomBase st st' rb (fun env' =>
      ids.length = locs.length ∧
      (∀ id ∈ ids, id < st'.nextId) ∧
      ∀ (k : Nat) (loc : Loc) (ty : Ty) (id : Nat),
        locs[k]? = some (loc, ty) →
        ids[k]? = some id →
        ssaLocValOk pl rb0 rb st env' st'.nextId loc ty (envGet env' (toDeBruijn st'.nextId id)) atomBase) := by
  induction locs generalizing st ids with
  | nil =>
    simp only [liftReadLocList, Option.some.injEq] at h
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
    exact (FnPureRunAt.refl (pl := pl) lay callees rb0 atomBase st rb).map fun _ _ =>
      ⟨rfl, (fun _ hm => nomatch hm), fun _ _ _ _ hl _ => by simp at hl⟩
  | cons pair rest ih =>
    rcases pair with ⟨loc, ty⟩
    have hty_ok : locFullWidthTy (loc, ty) := hall64 (loc, ty) (List.mem_cons_self ..)
    unfold liftReadLocList at h
    cases hget : st.getLoc loc with
    | none =>
      simp only [hget] at h
      cases loc with
      | slot _ => simp at h
      | vreg vidx =>
        cases ty with
        | i32 | i64 | flags => cases hty_ok
        | v128 =>
          let p1 := st.pushOp .undef64
          let p2 := p1.2.pushOp .undef64
          let p3 := p2.2.emit1 .fmovDFrom64 p1.1
          let p4 := p3.2.emit2 .fmovHiDFrom64 p3.1 p2.1
          simp only [bind, Option.bind] at h
          cases hrest : liftReadLocList lay p4.2 rest with
          | none => simp [p1, p2, p3, p4, hrest] at h
          | some prest =>
            rcases prest with ⟨restIds, st2⟩
            simp only [p1, p2, p3, p4, hrest, Option.some.injEq] at h
            obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
            have pr2 := ih (fun p hp => hall64 p (List.mem_cons_of_mem _ hp)) hrest
            let v128 : BitVec 128 := rb.readVReg128 vidx
            let vLo : BitVec 64 := v128.truncate 64
            let vHi : BitVec 64 := (v128 >>> 64).truncate 64
            have hv128_eq :
                ((vLo.zeroExtend 128 &&& 0xffffffffffffffff#128) ||| (vHi.zeroExtend 128 <<< 64)) = v128 := by
              apply BitVec.eq_of_getLsbD_eq; intro i hi
              simp only [vLo, vHi, BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft,
                BitVec.zeroExtend, BitVec.truncate, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight]
              by_cases h64 : i < 64
              · have hmask : (0xffffffffffffffff#128).getLsbD i = true := by
                  rw [BitVec.getLsbD_eq_getElem?_getD, BitVec.getElem?_eq_getElem (by omega),
                    Option.getD_some, BitVec.getElem_eq_testBit_toNat]
                  change Nat.testBit (2 ^ 64 - 1) i = true
                  rw [Nat.testBit_two_pow_sub_one]
                  exact decide_eq_true h64
                simp [h64, hmask, hi]
              · have hsub : i - 64 < 64 := by omega
                have hsub128 : i - 64 < 128 := by omega
                have h64sub : 64 + (i - 64) = i := by omega
                simp [h64, hsub, hsub128, h64sub, hi]
            have hdb1 : toDeBruijn (st.nextId + 2) st.nextId = 1 := by unfold toDeBruijn; omega
            have hdb2a : toDeBruijn (st.nextId + 3) (st.nextId + 2) = 0 := by unfold toDeBruijn; omega
            have hdb2b : toDeBruijn (st.nextId + 3) (st.nextId + 1) = 1 := by unfold toDeBruijn; omega
            have pr1 : FnPureRunAt pl lay callees rb0 atomBase st p4.2 rb (fun env1 =>
                p4.1 < p4.2.nextId ∧ envGet env1 (toDeBruijn p4.2.nextId p4.1) = .v128 v128) :=
              { delta :=
                  [.pure .fmovHiDFrom64 [toDeBruijn (st.nextId + 3) (st.nextId + 2),
                                         toDeBruijn (st.nextId + 3) (st.nextId + 1)],
                   .pure .fmovDFrom64 [toDeBruijn (st.nextId + 2) st.nextId],
                   .undef64, .undef64]
                revOps_eq := rfl
                nextId_le := by dsimp [p1, p2, p3, p4, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]; omega
                spOff_eq := rfl
                slots_eq := rfl
                run := fun env P restOps k hrel hwp => by
                  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
                  have hwp1 := wpOps_undef64_inv hwp vLo
                  have hwp2 := wpOps_undef64_inv hwp1 vHi
                  have hwp3 := wpOps_pure_inv hwp2
                  dsimp only [envGetList] at hwp3
                  rw [hdb1] at hwp3
                  dsimp only [envGet, List.getD, List.getElem?_cons_succ, List.getElem?_cons_zero,
                    Option.getD_some, evalPureOp, Val.as64] at hwp3
                  have hwp4 := wpOps_pure_inv hwp3
                  dsimp only [envGetList] at hwp4
                  rw [hdb2a, hdb2b] at hwp4
                  dsimp only [envGet, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
                    Option.getD_some, evalPureOp, Val.as128, Val.as64] at hwp4
                  rw [hv128_eq] at hwp4
                  have hrel1 := fnStateRel_pushOp hrel .undef64 (.i64 vLo)
                  have hrel2 := fnStateRel_pushOp hrel1 .undef64 (.i64 vHi)
                  have hrel3 := fnStateRel_pushOp hrel2 (.pure .fmovDFrom64 [toDeBruijn (st.nextId + 2) st.nextId])
                    (.v128 (vLo.zeroExtend 128))
                  have hrel4 := fnStateRel_pushOp hrel3
                    (.pure .fmovHiDFrom64 [toDeBruijn (st.nextId + 3) (st.nextId + 2),
                                           toDeBruijn (st.nextId + 3) (st.nextId + 1)])
                    (.v128 v128)
                  refine ⟨.v128 v128 :: .v128 (vLo.zeroExtend 128) :: .i64 vHi :: .i64 vLo :: env,
                    hrel4, ?_, ?_, hwp4⟩
                  · intro id hid
                    dsimp only [p1, p2, p3, p4, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]
                    rw [envGet_cons_succ _ _ (st.nextId + 3) id (by omega)]
                    rw [envGet_cons_succ _ _ (st.nextId + 2) id (by omega)]
                    rw [envGet_cons_succ _ _ (st.nextId + 1) id (by omega)]
                    exact envGet_cons_succ _ env st.nextId id hid
                  · dsimp only [p1, p2, p3, p4, FnLiftState.emit1, FnLiftState.emit2, FnLiftState.pushOp]
                    exact ⟨by omega, envGet_cons_zero _ _ (st.nextId + 3)⟩ }
            refine (pr1.bind pr2).map fun env2 ⟨⟨env1, ⟨hid1, hval1⟩, hpres12⟩, ⟨hlen2, hmem2, hloc2⟩⟩ => ?_
            have hid1' : p4.1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
            have hv2 : envGet env2 (toDeBruijn st2.nextId p4.1) = .v128 (rb.readVReg128 vidx) := by
              rw [hpres12 p4.1 hid1, hval1]
            refine ⟨by simp [hlen2],
              fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩
            intro k loc' ty' id' hlk hidk
            cases k with
            | zero =>
              simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at hlk hidk
              rcases hlk with ⟨rfl, rfl⟩; subst hidk
              exact hv2
            | succ k' =>
              simp only [List.getElem?_cons_succ] at hlk hidk
              exact ssaLocValOk_slots_congr pr1.slots_eq (hloc2 k' loc' ty' id' hlk hidk)
      | gpr idx =>
        cases ty with
        | i32 | v128 | flags => cases hty_ok
        | i64 =>
          by_cases hlt31 : idx.toNat < 31
          · simp only [hlt31, ↓reduceIte, bind, Option.bind] at h
            let p1 := st.pushOp .undef64
            cases hrest : liftReadLocList lay p1.2 rest with
            | none => simp [p1, hrest] at h
            | some p2 =>
              rcases p2 with ⟨restIds, st2⟩; simp only [p1, hrest, Option.some.injEq] at h
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
              have pr2 := ih (fun p hp => hall64 p (List.mem_cons_of_mem _ hp)) hrest
              have pr1 : FnPureRunAt pl lay callees rb0 atomBase st p1.2 rb (fun env1 =>
                  p1.1 < p1.2.nextId ∧ envGet env1 (toDeBruijn p1.2.nextId p1.1) = .i64 (rb.readReg64 (.gpr idx))) :=
                { delta := [.undef64]
                  revOps_eq := rfl
                  nextId_le := Nat.le_succ _
                  spOff_eq := rfl
                  slots_eq := rfl
                  run := fun env P rest k hrel hwp => by
                    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
                    let hv := rb.readReg64 (.gpr idx)
                    refine ⟨.i64 hv :: env, fnStateRel_pushOp hrel .undef64 (.i64 hv),
                      fun id hid => envGet_cons_succ _ env st.nextId id hid,
                      ⟨Nat.lt_succ_self _, envGet_cons_zero _ _ _⟩, wpOps_undef64_inv hwp hv⟩ }
              refine (pr1.bind pr2).map fun env2 ⟨⟨env1, ⟨hid1, hval1⟩, hpres12⟩, ⟨hlen2, hmem2, hloc2⟩⟩ => ?_
              have hid1' : p1.1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
              have hv2 : envGet env2 (toDeBruijn st2.nextId p1.1) = .i64 (rb.readReg64 (.gpr idx)) := by
                rw [hpres12 p1.1 hid1, hval1]
              refine ⟨by simp [hlen2],
                fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩
              intro k loc' ty' id' hlk hidk
              cases k with
              | zero =>
                simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at hlk hidk
                rcases hlk with ⟨rfl, rfl⟩; subst hidk
                exact ⟨hlt31, hv2⟩
              | succ k' =>
                simp only [List.getElem?_cons_succ] at hlk hidk
                exact ssaLocValOk_slots_congr pr1.slots_eq (hloc2 k' loc' ty' id' hlk hidk)
          · simp [hlt31] at h
    | some sv =>
      simp only [hget, bind, Option.bind] at h
      cases loc with
      | vreg vidx =>
        cases ty with
        | i32 | i64 | flags => cases hty_ok
        | v128 =>
          dsimp only [FnLiftState.getLoc] at hget
          cases hvg : st.vreg.get vidx.toNat with
          | none => simp [hvg] at hget
          | some id1 =>
            simp only [hvg, Option.map_some, Option.some.injEq] at hget
            subst hget
            dsimp only at h
            cases hrest : liftReadLocList lay st rest with
            | none => simp [hrest] at h
            | some p2 =>
              rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
              have pr2 := ih (fun p hp => hall64 p (List.mem_cons_of_mem _ hp)) hrest
              refine {
                delta := pr2.delta
                revOps_eq := pr2.revOps_eq
                nextId_le := pr2.nextId_le
                spOff_eq := pr2.spOff_eq
                slots_eq := pr2.slots_eq
                run := fun env P rest k hrel hwp => by
                  obtain ⟨hid1, hv1⟩ := hrel.vreg_ok vidx id1 hvg
                  obtain ⟨env2, hrel2, hpres02, ⟨hlen2, hmem2, hloc2⟩, hk⟩ := pr2.run env P rest k hrel hwp
                  have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
                  have hv2 : envGet env2 (toDeBruijn st2.nextId id1) = .v128 (rb.readVReg128 vidx) := by
                    rw [hpres02 id1 hid1, hv1]
                  refine ⟨env2, hrel2, hpres02, ⟨by simp [hlen2],
                    fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩, hk⟩
                  intro k' loc' ty' id' hlk hidk
                  cases k' with
                  | zero =>
                    simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at hlk hidk
                    rcases hlk with ⟨rfl, rfl⟩; subst hidk
                    exact hv2
                  | succ k'' =>
                    simp only [List.getElem?_cons_succ] at hlk hidk
                    exact hloc2 k'' loc' ty' id' hlk hidk }
      | gpr idx =>
        cases ty with
        | i32 | v128 | flags => cases hty_ok
        | i64 =>
          dsimp only at h
          cases hmat : materialize64 lay st sv with
          | none => simp [hmat] at h
          | some p1 =>
            rcases p1 with ⟨id1, st1⟩; simp only [hmat] at h
            cases hrest : liftReadLocList lay st1 rest with
            | none => simp [hrest] at h
            | some p2 =>
              rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
              have pr2 := ih (fun p hp => hall64 p (List.mem_cons_of_mem _ hp)) hrest
              have hlt31 : idx.toNat < 31 := by
                unfold FnLiftState.getLoc at hget
                by_cases h31 : idx.toNat < 31
                · exact h31
                · simp [decide_eq_false h31] at hget
              have hgpr : st.gpr.get idx.toNat = some sv := by
                unfold FnLiftState.getLoc at hget
                simpa [decide_eq_true hlt31] using hget
              have pr1 := (materialize64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb)
                (v := rb.readReg64 (.gpr idx)) hvalid hmat
                (fun _ _ hrel => hrel.gpr_ok idx sv hlt31 hgpr)).atBase atomBase
              refine (pr1.bind pr2).map fun env2 ⟨⟨env1, ⟨hid1, hval1⟩, hpres12⟩, ⟨hlen2, hmem2, hloc2⟩⟩ => ?_
              have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
              have hv2 : envGet env2 (toDeBruijn st2.nextId id1) = .i64 (rb.readReg64 (.gpr idx)) := by
                rw [hpres12 id1 hid1, hval1]
              refine ⟨by simp [hlen2],
                fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩
              intro k loc' ty' id' hlk hidk
              cases k with
              | zero =>
                simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at hlk hidk
                rcases hlk with ⟨rfl, rfl⟩; subst hidk
                exact ⟨hlt31, hv2⟩
              | succ k' =>
                simp only [List.getElem?_cons_succ] at hlk hidk
                exact ssaLocValOk_slots_congr pr1.slots_eq (hloc2 k' loc' ty' id' hlk hidk)
      | slot sid =>
        cases ty with
        | v128 | flags => cases hty_ok
        | i32 =>
          dsimp only at h
          cases sv with
          | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp at h
          | ssa id1 sty =>
            cases sty with
            | i64 | v128 | flags => simp at h
            | i32 =>
              dsimp only at h
              cases hrest : liftReadLocList lay st rest with
              | none => simp [hrest] at h
              | some p2 =>
                rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h
                obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
                have pr2 := ih (fun p hp => hall64 p (List.mem_cons_of_mem _ hp)) hrest
                have hsl : (st.slots[sid]?).join = some (.ssa id1 .i32) := hget
                refine {
                  delta := pr2.delta
                  revOps_eq := pr2.revOps_eq
                  nextId_le := pr2.nextId_le
                  spOff_eq := pr2.spOff_eq
                  slots_eq := pr2.slots_eq
                  run := fun env P rest k hrel hwp => by
                    have hid1 : id1 < st.nextId := hrel.slots_wf sid (.ssa id1 .i32) hsl
                    obtain ⟨env2, hrel2, hpres02, ⟨hlen2, hmem2, hloc2⟩, hk⟩ := pr2.run env P rest k hrel hwp
                    have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
                    refine ⟨env2, hrel2, hpres02, ⟨by simp [hlen2],
                      fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩, hk⟩
                    intro k' loc' ty' id' hlk hidk
                    cases k' with
                    | zero =>
                      simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at hlk hidk
                      rcases hlk with ⟨rfl, rfl⟩; subst hidk
                      exact ⟨id1, hsl, rfl⟩
                    | succ k'' =>
                      simp only [List.getElem?_cons_succ] at hlk hidk
                      exact hloc2 k'' loc' ty' id' hlk hidk }
        | i64 =>
          dsimp only at h
          have hnon32 : ∀ id, sv ≠ .ssa id .i32 := by
            intro id heq; subst heq; simp at h
          have h' : (do let (id1, st1) ← materialize64 lay st sv
                        let (restIds, st2) ← liftReadLocList lay st1 rest
                        some (id1 :: restIds, st2)) = some (ids, st') := by
            cases sv with
            | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => exact h
            | ssa id sty =>
              cases sty with
              | i32 => exact (hnon32 id rfl).elim
              | i64 | v128 | flags => exact h
          cases hmat : materialize64 lay st sv with
          | none => simp [hmat] at h'
          | some p1 =>
            rcases p1 with ⟨id1, st1⟩; simp only [hmat, bind, Option.bind] at h'
            cases hrest : liftReadLocList lay st1 rest with
            | none => simp [hrest] at h'
            | some p2 =>
              rcases p2 with ⟨restIds, st2⟩; simp only [hrest, Option.some.injEq] at h'
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj h'
              have pr2 := ih (fun p hp => hall64 p (List.mem_cons_of_mem _ hp)) hrest
              have hsl : (st.slots[sid]?).join = some sv := hget
              have pr1 := materialize64_any_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hvalid hmat
                (fun _ hrel => hrel.slots_wf sid sv hsl)
              refine {
                delta := (pr1.bind pr2).delta
                revOps_eq := (pr1.bind pr2).revOps_eq
                nextId_le := (pr1.bind pr2).nextId_le
                spOff_eq := (pr1.bind pr2).spOff_eq
                slots_eq := (pr1.bind pr2).slots_eq
                run := fun env P rest k hrel hwp => by
                  obtain ⟨env2, hrel2, hpres02, ⟨⟨env1, ⟨hid1, hden1⟩, hpres12⟩, ⟨hlen2, hmem2, hloc2⟩⟩, hk⟩ :=
                    (pr1.bind pr2).run env P rest k hrel hwp
                  have hid1' : id1 < st2.nextId := Nat.lt_of_lt_of_le hid1 pr2.nextId_le
                  have hwf_sv : symValWf st.nextId sv := hrel.slots_wf sid sv hsl
                  have hwf_sv1 : symValWf st1.nextId sv := symValWf_mono pr1.nextId_le hwf_sv
                  refine ⟨env2, hrel2, hpres02, ⟨by simp [hlen2],
                    fun id hm => (List.mem_cons.mp hm).elim (fun he => he ▸ hid1') (hmem2 id), ?_⟩, hk⟩
                  intro k' loc' ty' id' hlk hidk
                  cases k' with
                  | zero =>
                    simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at hlk hidk
                    rcases hlk with ⟨rfl, rfl⟩; subst hidk
                    refine ⟨sv, hsl, hnon32, fun v hv2 => ?_⟩
                    have hv1 : symValDenotes64 pl rb0 env1 st1.nextId sv v atomBase :=
                      symValDenotes64_rev hpres12 hwf_sv1 hv2
                    rw [hpres12 id1 hid1, hden1 v hv1]
                  | succ k'' =>
                    simp only [List.getElem?_cons_succ] at hlk hidk
                    exact ssaLocValOk_slots_congr pr1.slots_eq (hloc2 k'' loc' ty' id' hlk hidk) }

/-- **Edge Transition Pure Run (`liftFnJumpArgs_run`)**:
    verifies edge agreement against target `bin`, produces `FnStateRel` for the target's
    initialized `stTgt`, AND proves the `|==>` transition on `framePrivateOwn`. -/
noncomputable def liftFnJumpArgs_run {pl : LinkPlacement} {hints : FnHints} {callees : CalleeEnv}
    {rb0 : MachineRegs} {atomBase : BitVec 64} {st st1 : FnLiftState} {rb : MachineRegs}
    {bid : Nat} {dArgs : List Nat}
    (hvalid : hints.layout.checkValid = true)
    (hall64 : hints.allBlockIn64 = true)
    (h : liftFnJumpArgs hints st bid = some (dArgs, st1)) :
    FnPureRunAt pl hints.layout callees rb0 atomBase st st1 rb (fun env1 =>
      ∃ bin, hints.blockIns[bid]? = some bin ∧
        (∀ d ∈ dArgs, d < st1.nextId) ∧
        ∀ (stTgt : FnLiftState) (paramTys : List Ty),
          initFnBlockState hints.layout bin = some (stTgt, paramTys) →
          FnStateRel pl hints.layout rb0 stTgt (envGetList env1 dArgs).reverse rb atomBase ∧
          (framePrivateOwn pl hints.layout rb0 env1 st1.nextId st1.slots atomBase ⊢
            |==> framePrivateOwn pl hints.layout rb0 (envGetList env1 dArgs).reverse stTgt.nextId stTgt.slots atomBase)) := by
  unfold liftFnJumpArgs at h
  cases hbin : hints.blockIns[bid]? with
  | none => simp [hbin] at h
  | some bin =>
    simp only [hbin, bind, Option.bind] at h
    by_cases hsp : (st.spOff != bin.spOff) = true
    · simp [hsp] at h
    · have hsp_eq : st.spOff = bin.spOff := by
        have hf : (st.spOff != bin.spOff) = false := Bool.eq_false_iff.mpr hsp
        simpa [bne_iff_ne] using hf
      simp only [Bool.eq_false_iff.mpr hsp, Bool.false_eq_true, ↓reduceIte] at h
      have hds_f : ((st.dSaved &&& bin.dSaved) != bin.dSaved) = false := by
        cases hc : ((st.dSaved &&& bin.dSaved) != bin.dSaved)
        · rfl
        · simp [hc] at h
      have hds_eq : (st.dSaved &&& bin.dSaved) = bin.dSaved := by
        simpa [bne_eq_false_iff_eq] using hds_f
      simp only [hds_f, Bool.false_eq_true, ↓reduceIte] at h
      by_cases hsym : checkSymLocs st bin.symLocs = true
      · simp only [hsym, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
        have hbin64 : ∀ p ∈ bin.ssaLocs, locFullWidthTy p := by
          unfold FnHints.allBlockIn64 at hall64
          rw [List.all_eq_true] at hall64
          have h1 := hall64 bin (List.mem_of_getElem? hbin)
          rw [List.all_eq_true] at h1
          intro p hp
          have h2 := h1 p hp
          rcases p with ⟨l, t⟩
          cases l <;> cases t <;> simp [locFullWidthTy] at h2 ⊢
        cases hr : liftReadLocList hints.layout st bin.ssaLocs with
        | none => simp [hr] at h
        | some p =>
          rcases p with ⟨ssaIds, stA⟩; simp only [hr] at h
          have pr := liftReadLocList_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hvalid hbin64 hr
          have hsym_spec := checkSymLocs_spec hsym
          -- helper building target FnStateRel + framePrivateOwn transition once `dArgs` and `st1` are fixed
          have hbuild : ∀ (env1 : List Val) (dArgs0 : List Nat),
              FnStateRel pl hints.layout rb0 stA env1 rb atomBase →
              ssaIds.length = bin.ssaLocs.length →
              (∀ id ∈ ssaIds, id < stA.nextId) →
              (∀ (k : Nat) (loc : Loc) (ty : Ty) (id : Nat), bin.ssaLocs[k]? = some (loc, ty) → ssaIds[k]? = some id →
                ssaLocValOk pl rb0 rb st env1 stA.nextId loc ty (envGet env1 (toDeBruijn stA.nextId id)) atomBase) →
              (∀ (id : Nat), id < st.nextId →
                envGet env1 (toDeBruijn stA.nextId id) = envGet env1 (toDeBruijn stA.nextId id)) →
              (if bin.hasFlags then
                 dArgs0.length = bin.ssaLocs.length + 1 ∧
                 (∀ (k : Nat) (id : Nat), ssaIds[k]? = some id →
                   (envGetList env1 dArgs0)[k]? = some (envGet env1 (toDeBruijn stA.nextId id))) ∧
                 (envGetList env1 dArgs0)[bin.ssaLocs.length]? = some (.flags rb.pstate)
               else
                 dArgs0.length = bin.ssaLocs.length ∧
                 (∀ (k : Nat) (id : Nat), ssaIds[k]? = some id →
                   (envGetList env1 dArgs0)[k]? = some (envGet env1 (toDeBruijn stA.nextId id)))) →
              (∀ env0, FnStateRel pl hints.layout rb0 st env0 rb atomBase →
                ∀ (stTgt : FnLiftState) (paramTys : List Ty),
                  initFnBlockState hints.layout bin = some (stTgt, paramTys) →
                  FnStateRel pl hints.layout rb0 stTgt (envGetList env1 dArgs0).reverse rb atomBase ∧
                  (framePrivateOwn pl hints.layout rb0 env1 stA.nextId stA.slots atomBase ⊢
                    |==> framePrivateOwn pl hints.layout rb0 (envGetList env1 dArgs0).reverse stTgt.nextId stTgt.slots atomBase)) := by
            intro env1 dArgs0 hrelA hlen_ids _hmem_ids hloc_ok _ hdArgs_spec env0 hrel0 stTgt paramTys hinit
            obtain ⟨hdT, hvdT, hspT, hspLo, hspHi, hspAl, hslLenT, _, hflNext, hgprT, hvregT, hslotT⟩ :=
              initFnBlockState_spec hinit
            let targetArgs := envGetList env1 dArgs0
            have hta_len : targetArgs.length = stTgt.nextId := by
              dsimp only [targetArgs]; rw [envGetList_length']
              by_cases hfl : bin.hasFlags = true
              · simp only [hfl, ↓reduceIte] at hflNext hdArgs_spec; omega
              · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
                simp only [hflf, Bool.false_eq_true, ↓reduceIte] at hflNext hdArgs_spec; omega
            have hget_ssa : ∀ (k : Nat) (id : Nat), ssaIds[k]? = some id →
                targetArgs[k]? = some (envGet env1 (toDeBruijn stA.nextId id)) := by
              intro k id hk
              by_cases hfl : bin.hasFlags = true
              · simp only [hfl, ↓reduceIte] at hdArgs_spec; exact hdArgs_spec.2.1 k id hk
              · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
                simp only [hflf, Bool.false_eq_true, ↓reduceIte] at hdArgs_spec; exact hdArgs_spec.2 k id hk
            have hk_lt_next : ∀ k, k < bin.ssaLocs.length → k < stTgt.nextId := by
              intro k hk
              by_cases hfl : bin.hasFlags = true
              · simp only [hfl, ↓reduceIte] at hflNext; omega
              · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
                simp only [hflf, Bool.false_eq_true, ↓reduceIte] at hflNext; omega
            have hrelTgt : FnStateRel pl hints.layout rb0 stTgt targetArgs.reverse rb atomBase := by
              refine {
                depth := hdT
                vdepth := hvdT
                slots_len := hslLenT
                len_eq := by simp [hta_len]
                sp_bound := hrelA.sp_bound
                sp_align := hrelA.sp_align
                sp_eq := by rw [hspT, ← hsp_eq, ← pr.spOff_eq]; exact hrelA.sp_eq
                sp_range := by rw [hspT]; exact ⟨hspLo, hspHi⟩
                sp_off_align := by rw [hspT]; exact hspAl
                d_saved := by rw [initFnBlockState_dSaved hinit]; exact hrel0.d_saved.mono hds_eq
                gpr_ok := ?_
                vreg_ok := ?_
                slots_wf := ?_
                flags_ok := ?_ }
              · intro idx sv h31 hg
                rcases hgprT idx sv h31 hg with ⟨hsym_sv, hmem_sv⟩ | ⟨k, ty, hk, hgetk, _, rfl⟩
                · obtain ⟨_, hget_st⟩ := hsym_spec (.gpr idx) sv hmem_sv
                  have hg0 : st.gpr.get idx.toNat = some sv := by
                    unfold FnLiftState.getLoc at hget_st
                    simpa [decide_eq_true h31] using hget_st
                  obtain ⟨_, hden0⟩ := hrel0.gpr_ok idx sv h31 hg0
                  exact ⟨symValWf_of_symbolic hsym_sv,
                    (symValDenotes64_of_symbolic hsym_sv).mp hden0⟩
                · have hty64 : ty = .i64 := by
                    have h := hbin64 (.gpr idx, ty) (List.mem_of_getElem? hgetk)
                    cases ty <;> first | rfl | cases h
                  subst hty64
                  have hkid : k < ssaIds.length := by omega
                  have hsrc : ssaIds[k]? = some ssaIds[k] := List.getElem?_eq_getElem hkid
                  have hloc := hloc_ok k (.gpr idx) .i64 ssaIds[k] hgetk hsrc
                  have hta_k := hget_ssa k ssaIds[k] hsrc
                  have hrev_k := envGet_reverse_of_getElem?' targetArgs k _ hta_k
                  rw [hta_len] at hrev_k
                  refine ⟨hk_lt_next k hk, ?_⟩
                  dsimp only [symValDenotes64, toDeBruijn]
                  rw [hrev_k]; exact hloc.2
              · intro idx id hv
                obtain ⟨k, hk, hgetk, rfl⟩ := hvregT idx id hv
                have hkid : id < ssaIds.length := by omega
                have hsrc : ssaIds[id]? = some ssaIds[id] := List.getElem?_eq_getElem hkid
                have hloc := hloc_ok id (.vreg idx) .v128 ssaIds[id] hgetk hsrc
                have hta_k := hget_ssa id ssaIds[id] hsrc
                have hrev_k := envGet_reverse_of_getElem?' targetArgs id _ hta_k
                rw [hta_len] at hrev_k
                refine ⟨hk_lt_next id hk, ?_⟩
                dsimp only [toDeBruijn]
                rw [hrev_k]; exact hloc
              · intro sid sv hs
                rcases hslotT sid sv hs with ⟨hsym_sv, _⟩ | ⟨k, ty, hk, _, hty, rfl⟩
                · exact symValWf_of_symbolic hsym_sv
                · rcases hty with rfl | rfl <;> exact hk_lt_next k hk
              · intro fid hfid
                by_cases hfl : bin.hasFlags = true
                · simp only [hfl, ↓reduceIte] at hflNext hdArgs_spec
                  rw [hflNext.1] at hfid; simp only [Option.some.injEq] at hfid; subst hfid
                  refine ⟨by omega, ?_⟩
                  have hrev_f := envGet_reverse_of_getElem?' targetArgs bin.ssaLocs.length _ hdArgs_spec.2.2
                  rw [hta_len] at hrev_f
                  simpa [toDeBruijn] using hrev_f
                · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
                  simp only [hflf, Bool.false_eq_true, ↓reduceIte] at hflNext
                  rw [hflNext.1] at hfid; cases hfid
            have hbupd : framePrivateOwn pl hints.layout rb0 env1 stA.nextId stA.slots atomBase ⊢
                |==> framePrivateOwn pl hints.layout rb0 targetArgs.reverse stTgt.nextId stTgt.slots atomBase := by
              unfold framePrivateOwn
              refine framePrivateOwnAux_bupd (fun sid addr w => ?_) hints.layout.regions
              cases hts : (stTgt.slots[sid]?).join with
              | none =>
                rw [slotOwn_none]
                exact slotOwn_to_uninit _ _ _ _ _ _ _
              | some svT =>
                rcases hslotT sid svT hts with ⟨hsym_sv, hmem_sv⟩ | ⟨k, ty, hk, hgetk, _, rfl⟩
                · obtain ⟨_, hget_st⟩ := hsym_spec (.slot sid) svT hmem_sv
                  have hslA : (stA.slots[sid]?).join = some svT := by rw [pr.slots_eq]; exact hget_st
                  rw [hslA]
                  have hnon32T : ∀ id, svT ≠ .ssa id .i32 := by
                    intro id heq; subst heq; simp [SymVal.isSymbolic] at hsym_sv
                  have heq_own : slotOwn pl rb0 env1 stA.nextId addr w (some svT) atomBase =
                      slotOwn pl rb0 targetArgs.reverse stTgt.nextId addr w (some svT) atomBase := by
                    by_cases hw : w = 8
                    · subst hw
                      rw [slotOwn8_some_non32_eq _ _ _ _ _ hnon32T, slotOwn8_some_non32_eq _ _ _ _ _ hnon32T]
                      congr 1; funext v
                      rw [propext (symValDenotes64_of_symbolic hsym_sv (env1 := env1) (n1 := stA.nextId)
                        (env2 := targetArgs.reverse) (n2 := stTgt.nextId) (atomBase := atomBase))]
                    · simp [slotOwn, hw]
                  rw [heq_own]; exact bupd_intro _
                · have hkid : k < ssaIds.length := by omega
                  have hsrc : ssaIds[k]? = some ssaIds[k] := List.getElem?_eq_getElem hkid
                  have hta_k := hget_ssa k ssaIds[k] hsrc
                  have hrev_k := envGet_reverse_of_getElem?' targetArgs k _ hta_k
                  rw [hta_len] at hrev_k
                  have hty_slot := hbin64 (.slot sid, ty) (List.mem_of_getElem? hgetk)
                  cases ty with
                  | v128 | flags => cases hty_slot
                  | i32 =>
                    obtain ⟨idSrc, hslSrc, hvalEq⟩ := hloc_ok k (.slot sid) .i32 ssaIds[k] hgetk hsrc
                    have hslA : (stA.slots[sid]?).join = some (.ssa idSrc .i32) := by rw [pr.slots_eq]; exact hslSrc
                    rw [hslA]
                    refine Entails.trans ?_ (bupd_intro _)
                    by_cases hw : w = 8
                    · subst hw
                      rw [slotOwn8_some_i32_eq, slotOwn8_some_i32_eq]
                      have henvEq : envGet targetArgs.reverse (toDeBruijn stTgt.nextId k) =
                          envGet env1 (toDeBruijn stA.nextId idSrc) := by
                        dsimp only [toDeBruijn] at hrev_k ⊢
                        exact hrev_k.trans hvalEq
                      rw [henvEq]; exact Entails.rfl
                    · simp [slotOwn, hw]; exact Entails.rfl
                  | i64 =>
                    obtain ⟨svSrc, hslSrc, hnon32Src, hdenSrc⟩ := hloc_ok k (.slot sid) .i64 ssaIds[k] hgetk hsrc
                    have hslA : (stA.slots[sid]?).join = some svSrc := by rw [pr.slots_eq]; exact hslSrc
                    rw [hslA]
                    refine Entails.trans ?_ (bupd_intro _)
                    by_cases hw : w = 8
                    · subst hw
                      rw [slotOwn8_some_non32_eq _ _ _ _ _ hnon32Src,
                          slotOwn8_some_non32_eq _ _ _ _ _ (fun _ h => by cases h)]
                      refine sepExists_elim fun v => pure_sepConj_elim_left fun hdv => ?_
                      refine Entails.trans ?_ (sepExists_intro
                        (fun x => ⌜symValDenotes64 pl rb0 targetArgs.reverse stTgt.nextId (.ssa k .i64) x atomBase⌝ ∗
                          ptsToU64 addr .full x) v)
                      have hdenT : symValDenotes64 pl rb0 targetArgs.reverse stTgt.nextId (.ssa k .i64) v atomBase := by
                        dsimp only [symValDenotes64, toDeBruijn]
                        rw [hrev_k]; exact hdenSrc v hdv
                      exact pure_sepConj_intro_left hdenT Entails.rfl
                    · simp [slotOwn, hw]; exact Entails.rfl
            exact ⟨hrelTgt, hbupd⟩
          by_cases hfl : bin.hasFlags = true
          · simp only [hfl, ↓reduceIte] at h
            cases hstf : stA.flags with
            | none => simp [hstf] at h
            | some fid =>
              simp only [hstf, Option.some.injEq] at h
              obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
              refine ⟨pr.delta, pr.revOps_eq, pr.nextId_le, pr.spOff_eq, pr.slots_eq,
                fun env0 P rest k hrel0 hwp => ?_⟩
              obtain ⟨env1, hrel1, hpres01, ⟨hlen_ids, hmem_ids, hloc_ok⟩, hk⟩ :=
                pr.run env0 P rest k hrel0 hwp
              obtain ⟨hfid_lt, hfeq⟩ := hrel1.flags_ok fid hstf
              refine ⟨env1, hrel1, hpres01, ⟨bin, rfl, ?_, ?_⟩, hk⟩
              · intro d hd
                simp only [List.mem_map] at hd
                rcases hd with ⟨id, hm, rfl⟩
                rcases List.mem_append.mp hm with hm1 | hm2
                · have := hmem_ids id hm1; unfold toDeBruijn; omega
                · simp only [List.mem_singleton] at hm2; subst hm2; unfold toDeBruijn; omega
              · refine hbuild env1 ((ssaIds ++ [fid]).map (toDeBruijn stA.nextId)) hrel1
                  hlen_ids hmem_ids hloc_ok (fun _ _ => rfl) ?_ env0 hrel0
                simp only [hfl, ↓reduceIte]
                refine ⟨by simp [hlen_ids], fun k' id' hk' => ?_, ?_⟩
                · have hklt : k' < ssaIds.length := (List.getElem?_eq_some_iff.mp hk').1
                  have hmap : ((ssaIds ++ [fid]).map (toDeBruijn stA.nextId))[k']? =
                      some (toDeBruijn stA.nextId id') := by
                    rw [List.getElem?_map, List.getElem?_append_left hklt, hk']; rfl
                  exact envGetList_getElem? env1 _ k' _ hmap
                · have hmap : ((ssaIds ++ [fid]).map (toDeBruijn stA.nextId))[bin.ssaLocs.length]? =
                      some (toDeBruijn stA.nextId fid) := by
                    rw [List.getElem?_map, ← hlen_ids, List.getElem?_append_right (Nat.le_refl _),
                      Nat.sub_self]; rfl
                  rw [envGetList_getElem? env1 _ _ _ hmap, hfeq]
          · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
            simp only [hflf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h
            obtain ⟨rfl, rfl⟩ := Prod.mk.inj h
            refine ⟨pr.delta, pr.revOps_eq, pr.nextId_le, pr.spOff_eq, pr.slots_eq,
              fun env0 P rest k hrel0 hwp => ?_⟩
            obtain ⟨env1, hrel1, hpres01, ⟨hlen_ids, hmem_ids, hloc_ok⟩, hk⟩ :=
              pr.run env0 P rest k hrel0 hwp
            refine ⟨env1, hrel1, hpres01, ⟨bin, rfl, ?_, ?_⟩, hk⟩
            · intro d hd
              simp only [List.mem_map] at hd
              rcases hd with ⟨id, hm, rfl⟩
              have := hmem_ids id hm; unfold toDeBruijn; omega
            · refine hbuild env1 (ssaIds.map (toDeBruijn stA.nextId)) hrel1
                hlen_ids hmem_ids hloc_ok (fun _ _ => rfl) ?_ env0 hrel0
              simp only [hflf, Bool.false_eq_true, ↓reduceIte]
              refine ⟨by simp [hlen_ids], fun k' id' hk' => ?_⟩
              have hmap : (ssaIds.map (toDeBruijn stA.nextId))[k']? = some (toDeBruijn stA.nextId id') := by
                rw [List.getElem?_map, hk']; rfl
              exact envGetList_getElem? env1 _ k' _ hmap
      · simp only [Bool.eq_false_iff.mpr hsym, Bool.not_false, ↓reduceIte] at h; cases h

end VDec.Lift
