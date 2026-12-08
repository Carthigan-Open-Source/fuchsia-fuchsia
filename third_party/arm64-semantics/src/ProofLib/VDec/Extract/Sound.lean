/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.Pure
public import ProofLib.VDec.IR.WP
import ProofLib.Sep.Focus
import ProofLib.Sep.Tactics

/-!
# Once-and-for-All Soundness of `VDec.Extract.Pure` (`VDec.Extract.Sound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Connects the pure / read-only `LowIR` evaluator (`evalPureOps`, `evalPureFuel`,
  `evalPure`) directly to `VDec.IR.wpOps` and `VDec.IR.IRReaches` over `Carbon.SepProp` using
  `ptsTo_focus_eq_simplified`. Works uniformly for both acyclic DAGs (`extractPure_sound`) and
  fuel-indexed loops (`evalPureFuel_sound`).
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Carbon VDec.IR

/-- Separating conjunction of read-only byte-slice ownership over a list of `SepRegion`s. -/
@[expose] def regionsOwn : List SepRegion → SepProp
  | [] => emp
  | (base, dq, bs) :: rest => ptsTo base dq bs ∗ regionsOwn rest

private theorem addr_eq_base_add_sub_toNat (base addr : BitVec 64) :
    addr = base + BitVec.ofNat 64 (addr - base).toNat := by
  have h1 : BitVec.ofNat 64 (addr - base).toNat = addr - base := by
    apply BitVec.eq_of_toNat_eq
    simp [BitVec.toNat_ofNat]
  rw [h1, BitVec.add_comm, BitVec.sub_add_cancel]

/-- Every successful read from `readMemRegions` can be focused out of `regionsOwn` and
    restored unchanged into `regionsOwn`. -/
theorem readMemRegions_sound {regs : List SepRegion} {addr : BitVec 64} {w : MemWidth}
    {slice : List (BitVec 8)}
    (hread : readMemRegions (sepRegionsToMem regs) addr w = some slice) :
    ∃ (dq : Dfrac) (R : SepProp),
      slice.length = w.bytes ∧
      (regionsOwn regs ⊢ ptsTo addr dq slice ∗ R) ∧
      (ptsTo addr dq slice ∗ R ⊢ regionsOwn regs) := by
  induction regs with
  | nil =>
      simp [sepRegionsToMem, readMemRegions] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, dq, bs⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegions] at hread
      by_cases hcond : decide ((addr - base).toNat + w.bytes ≤ bs.length) = true
      · simp only [hcond, ↓reduceIte, Option.some.injEq] at hread
        have hbnd : (addr - base).toNat + w.bytes ≤ bs.length := of_decide_eq_true hcond
        subst hread
        have hlen : (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes).length = w.bytes :=
          Carbon.Pure.readSlice_length hbnd
        have hfocus := ptsTo_focus_eq_simplified
          (dq := dq) (addr_eq_base_add_sub_toNat base addr) hbnd rfl
        refine ⟨dq, PtsToFocusedRest base dq bs (addr - base).toNat w.bytes ∗ regionsOwn rest,
          hlen, ?_, ?_⟩
        · dsimp only [regionsOwn]
          rw [hfocus]
          sep_perm
        · dsimp only [regionsOwn]
          rw [hfocus]
          sep_perm
      · have hcond' : decide ((addr - base).toNat + w.bytes ≤ bs.length) = false :=
          Bool.eq_false_iff.mpr hcond
        simp only [hcond', Bool.false_eq_true, ↓reduceIte] at hread
        rcases ih hread with ⟨dq', R', hlen, hfwd, hbwd⟩
        refine ⟨dq', ptsTo base dq bs ∗ R', hlen, ?_, ?_⟩
        · dsimp only [regionsOwn]
          exact Entails.trans (sepConj_mono_right (ptsTo base dq bs) hfwd) (by sep_perm)
        · dsimp only [regionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (ptsTo base dq bs) hbwd)

/-- Every successful 16-byte read from `readMemRegions16` focuses two adjacent 8-byte slices
    under a single fractional permission `dq` out of `regionsOwn` and restores `regionsOwn`
    unchanged. -/
theorem readMemRegions16_sound {regs : List SepRegion} {addr : BitVec 64}
    {slice : List (BitVec 8)}
    (hread : readMemRegions16 (sepRegionsToMem regs) addr = some slice) :
    ∃ (dq : Dfrac) (R : SepProp),
      (slice.take 8).length = 8 ∧
      (slice.drop 8).length = 8 ∧
      (regionsOwn regs ⊢ ptsTo addr dq (slice.take 8) ∗ ptsTo (addr + 8#64) dq (slice.drop 8) ∗ R) ∧
      (ptsTo addr dq (slice.take 8) ∗ ptsTo (addr + 8#64) dq (slice.drop 8) ∗ R ⊢ regionsOwn regs) := by
  induction regs with
  | nil =>
      simp [sepRegionsToMem, readMemRegions16] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, dq, bs⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegions16] at hread
      by_cases hcond : decide ((addr - base).toNat + 16 ≤ bs.length) = true
      · simp only [hcond, ↓reduceIte, Option.some.injEq] at hread
        have hbnd : (addr - base).toNat + 16 ≤ bs.length := of_decide_eq_true hcond
        subst hread
        have hlen : (Carbon.Pure.readSlice bs (addr - base).toNat 16).length = 16 :=
          Carbon.Pure.readSlice_length hbnd
        have hlen1 : ((Carbon.Pure.readSlice bs (addr - base).toNat 16).take 8).length = 8 := by
          rw [List.length_take]; omega
        have hlen2 : ((Carbon.Pure.readSlice bs (addr - base).toNat 16).drop 8).length = 8 := by
          rw [List.length_drop]; omega
        have hfocus := ptsTo_focus_eq_simplified
          (dq := dq) (addr_eq_base_add_sub_toNat base addr) hbnd rfl
        have hsplit :
            ptsTo addr dq (Carbon.Pure.readSlice bs (addr - base).toNat 16) =
              (ptsTo addr dq ((Carbon.Pure.readSlice bs (addr - base).toNat 16).take 8) ∗
               ptsTo (addr + 8#64) dq ((Carbon.Pure.readSlice bs (addr - base).toNat 16).drop 8)) := by
          have happ := ptsTo_append (addr := addr) (dq := dq)
            (bs1 := (Carbon.Pure.readSlice bs (addr - base).toNat 16).take 8)
            (bs2 := (Carbon.Pure.readSlice bs (addr - base).toNat 16).drop 8)
            (by rw [hlen1, hlen2]; decide)
          rw [List.take_append_drop, hlen1] at happ
          exact happ
        refine ⟨dq, PtsToFocusedRest base dq bs (addr - base).toNat 16 ∗ regionsOwn rest,
          hlen1, hlen2, ?_, ?_⟩
        · dsimp only [regionsOwn]
          rw [hfocus, hsplit]
          sep_perm
        · dsimp only [regionsOwn]
          rw [hfocus, hsplit]
          sep_perm
      · have hcond' : decide ((addr - base).toNat + 16 ≤ bs.length) = false :=
          Bool.eq_false_iff.mpr hcond
        simp only [hcond', Bool.false_eq_true, ↓reduceIte] at hread
        rcases ih hread with ⟨dq', R', hlen1, hlen2, hfwd, hbwd⟩
        refine ⟨dq', ptsTo base dq bs ∗ R', hlen1, hlen2, ?_, ?_⟩
        · dsimp only [regionsOwn]
          exact Entails.trans (sepConj_mono_right (ptsTo base dq bs) hfwd) (by sep_perm)
        · dsimp only [regionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (ptsTo base dq bs) hbwd)

/-- Every successful 32-byte read from `readMemRegions32` focuses two adjacent 16-byte slices
    under a single fractional permission `dq` out of `regionsOwn` and restores `regionsOwn`
    unchanged. -/
theorem readMemRegions32_sound {regs : List SepRegion} {addr : BitVec 64}
    {slice : List (BitVec 8)}
    (hread : readMemRegions32 (sepRegionsToMem regs) addr = some slice) :
    ∃ (dq : Dfrac) (R : SepProp),
      (slice.take 16).length = 16 ∧
      (slice.drop 16).length = 16 ∧
      (regionsOwn regs ⊢ ptsTo addr dq (slice.take 16) ∗ ptsTo (addr + 16#64) dq (slice.drop 16) ∗ R) ∧
      (ptsTo addr dq (slice.take 16) ∗ ptsTo (addr + 16#64) dq (slice.drop 16) ∗ R ⊢ regionsOwn regs) := by
  induction regs with
  | nil =>
      simp [sepRegionsToMem, readMemRegions32] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, dq, bs⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegions32] at hread
      by_cases hcond : decide ((addr - base).toNat + 32 ≤ bs.length) = true
      · simp only [hcond, ↓reduceIte, Option.some.injEq] at hread
        have hbnd : (addr - base).toNat + 32 ≤ bs.length := of_decide_eq_true hcond
        subst hread
        have hlen : (Carbon.Pure.readSlice bs (addr - base).toNat 32).length = 32 :=
          Carbon.Pure.readSlice_length hbnd
        have hlen1 : ((Carbon.Pure.readSlice bs (addr - base).toNat 32).take 16).length = 16 := by
          rw [List.length_take]; omega
        have hlen2 : ((Carbon.Pure.readSlice bs (addr - base).toNat 32).drop 16).length = 16 := by
          rw [List.length_drop]; omega
        have hfocus := ptsTo_focus_eq_simplified
          (dq := dq) (addr_eq_base_add_sub_toNat base addr) hbnd rfl
        have hsplit :
            ptsTo addr dq (Carbon.Pure.readSlice bs (addr - base).toNat 32) =
              (ptsTo addr dq ((Carbon.Pure.readSlice bs (addr - base).toNat 32).take 16) ∗
               ptsTo (addr + 16#64) dq ((Carbon.Pure.readSlice bs (addr - base).toNat 32).drop 16)) := by
          have happ := ptsTo_append (addr := addr) (dq := dq)
            (bs1 := (Carbon.Pure.readSlice bs (addr - base).toNat 32).take 16)
            (bs2 := (Carbon.Pure.readSlice bs (addr - base).toNat 32).drop 16)
            (by rw [hlen1, hlen2]; decide)
          rw [List.take_append_drop, hlen1] at happ
          exact happ
        refine ⟨dq, PtsToFocusedRest base dq bs (addr - base).toNat 32 ∗ regionsOwn rest,
          hlen1, hlen2, ?_, ?_⟩
        · dsimp only [regionsOwn]
          rw [hfocus, hsplit]
          sep_perm
        · dsimp only [regionsOwn]
          rw [hfocus, hsplit]
          sep_perm
      · have hcond' : decide ((addr - base).toNat + 32 ≤ bs.length) = false :=
          Bool.eq_false_iff.mpr hcond
        simp only [hcond', Bool.false_eq_true, ↓reduceIte] at hread
        rcases ih hread with ⟨dq', R', hlen1, hlen2, hfwd, hbwd⟩
        refine ⟨dq', ptsTo base dq bs ∗ R', hlen1, hlen2, ?_, ?_⟩
        · dsimp only [regionsOwn]
          exact Entails.trans (sepConj_mono_right (ptsTo base dq bs) hfwd) (by sep_perm)
        · dsimp only [regionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (ptsTo base dq bs) hbwd)

/-- Every successful `len`-byte read from `readMemRegionsN` focuses a single contiguous `len`-byte
    slice under a fractional permission `dq` out of `regionsOwn` and restores `regionsOwn` unchanged. -/
theorem readMemRegionsN_sound {regs : List SepRegion} {addr : BitVec 64} {len : Nat}
    {slice : List (BitVec 8)}
    (hread : readMemRegionsN (sepRegionsToMem regs) addr len = some slice) :
    ∃ (dq : Dfrac) (R : SepProp),
      slice.length = len ∧
      (regionsOwn regs ⊢ ptsTo addr dq slice ∗ R) ∧
      (ptsTo addr dq slice ∗ R ⊢ regionsOwn regs) := by
  induction regs with
  | nil =>
      simp [sepRegionsToMem, readMemRegionsN] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, dq, bs⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegionsN] at hread
      by_cases hcond : decide ((addr - base).toNat + len ≤ bs.length) = true
      · simp only [hcond, ↓reduceIte, Option.some.injEq] at hread
        have hbnd : (addr - base).toNat + len ≤ bs.length := of_decide_eq_true hcond
        subst hread
        have hlen : (Carbon.Pure.readSlice bs (addr - base).toNat len).length = len :=
          Carbon.Pure.readSlice_length hbnd
        have hfocus := ptsTo_focus_eq_simplified
          (dq := dq) (addr_eq_base_add_sub_toNat base addr) hbnd rfl
        refine ⟨dq, PtsToFocusedRest base dq bs (addr - base).toNat len ∗ regionsOwn rest,
          hlen, ?_, ?_⟩
        · dsimp only [regionsOwn]; rw [hfocus]; sep_perm
        · dsimp only [regionsOwn]; rw [hfocus]; sep_perm
      · have hcond' : decide ((addr - base).toNat + len ≤ bs.length) = false :=
          Bool.eq_false_iff.mpr hcond
        simp only [hcond', Bool.false_eq_true, ↓reduceIte] at hread
        rcases ih hread with ⟨dq', R', hlen, hfwd, hbwd⟩
        refine ⟨dq', ptsTo base dq bs ∗ R', hlen, ?_, ?_⟩
        · dsimp only [regionsOwn]
          exact Entails.trans (sepConj_mono_right (ptsTo base dq bs) hfwd) (by sep_perm)
        · dsimp only [regionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (ptsTo base dq bs) hbwd)

/-- Soundness of straight-line pure / read-only operation evaluation into `wpOps`. -/
theorem evalPureOps_sound {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {regs : List SepRegion} {ops : List Op} {env env' : List Val}
    {R : SepProp} {k : List Val → SepProp → Prop}
    (heval : evalPureOps callees.symAddr (sepRegionsToMem regs) ops env = some env')
    (hk : wpOps callees ab [] env' (regionsOwn regs ∗ R) k) :
    wpOps callees ab ops env (regionsOwn regs ∗ R) k := by
  induction ops generalizing env with
  | nil =>
      simp only [evalPureOps, Option.some.injEq] at heval
      subst heval
      exact hk
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ =>
              simp [evalPureOps] at heval
          | _ =>
              simp only [evalPureOps] at heval
              apply wpOps_step
              dsimp only [wpOpStep]
              rw [evalPureOp_allocaBase_irrel callees.symAddr ab (fun _ => 0#64) _ _
                (by intro _ _ h; cases h)]
              exact ih heval
      | load w signed out64 addrIdx =>
          simp only [evalPureOps, bind, Option.bind] at heval
          cases hread : readMemRegions (sepRegionsToMem regs) (envGet env addrIdx).as64 w with
          | none => simp [hread] at heval
          | some bs =>
              simp only [hread] at heval
              rcases readMemRegions_sound hread with ⟨dq, Rreg, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rreg ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (sepConj_mono_left R hfwd) (by sep_perm)
              · refine wpOps.conseq ?_ (ih heval)
                exact Entails.trans (by sep_perm) (sepConj_mono_left R hbwd)
      | loadPair64 addrIdx =>
          simp only [evalPureOps, bind, Option.bind] at heval
          cases hread : readMemRegions16 (sepRegionsToMem regs) (envGet env addrIdx).as64 with
          | none => simp [hread] at heval
          | some bs =>
              simp only [hread] at heval
              rcases readMemRegions16_sound hread with ⟨dq, Rreg, hlen1, hlen2, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs.take 8, bs.drop 8, Rreg ∗ R, hlen1, hlen2, ?_, ?_⟩
              · exact Entails.trans (sepConj_mono_left R hfwd) (by sep_perm)
              · refine wpOps.conseq ?_ (ih heval)
                exact Entails.trans (by sep_perm) (sepConj_mono_left R hbwd)
      | loadD addrIdx =>
          simp only [evalPureOps, bind, Option.bind] at heval
          cases hread : readMemRegions (sepRegionsToMem regs) (envGet env addrIdx).as64 .X64 with
          | none => simp [hread] at heval
          | some bs =>
              simp only [hread] at heval
              rcases readMemRegions_sound hread with ⟨dq, Rreg, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rreg ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (sepConj_mono_left R hfwd) (by sep_perm)
              · refine wpOps.conseq ?_ (ih heval)
                exact Entails.trans (by sep_perm) (sepConj_mono_left R hbwd)
      | undef64 | loadQ _ | loadPairQ _ | loadVecN _ _ _
      | store _ _ _ | storePair64 _ _ _ | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          simp [evalPureOps] at heval

/-- Reduce a `wpSwitch` obligation to the unique matching `lookupSwitch` arm. -/
theorem wpSwitch_of_lookupSwitch {onJump : BlockId → List Val → SepProp → Prop}
    {env : List Val} {v : BitVec 64} {P : SepProp}
    {cases : List (BitVec 64 × BlockId × List Nat)}
    {tgt : BlockId} {jargs : List Nat}
    (hlu : lookupSwitch v cases = some (tgt, jargs))
    (hjump : onJump tgt (envGetList env jargs) P) :
    wpSwitch onJump env v P cases := by
  induction cases with
  | nil => simp [lookupSwitch] at hlu
  | cons hd rest ih =>
      rcases hd with ⟨k, t, args⟩
      constructor
      · intro hvk
        have hEq : some (t, args) = some (tgt, jargs) := by
          simpa [lookupSwitch, hvk] using hlu
        cases hEq
        exact hjump
      · intro hne
        have hbeq : (v == k) = false := beq_false_of_ne hne
        have hrest : lookupSwitch v rest = some (tgt, jargs) := by
          simpa [lookupSwitch, hbeq] using hlu
        exact ih hrest

/-- Once-and-for-all soundness of `evalPureFuel` into `IRReaches` (covers both DAGs and loops). -/
theorem evalPureFuel_sound {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {regs : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args retVals : List Val} {R : SepProp}
    (heval : evalPureFuel fn callees.symAddr (sepRegionsToMem regs) fuel bid args = some retVals)
    (hpost : regionsOwn regs ∗ R ⊢ post retVals) :
    IRReaches fn callees ab post bid args (regionsOwn regs ∗ R) := by
  induction fuel generalizing bid args with
  | zero =>
      simp [evalPureFuel] at heval
  | succ fuel ih =>
      simp only [evalPureFuel, bind, Option.bind] at heval
      cases hblk : fn.blocks[bid]? with
      | none => simp [hblk] at heval
      | some blk =>
          simp only [hblk] at heval
          cases hops : evalPureOps callees.symAddr (sepRegionsToMem regs) blk.ops args.reverse with
          | none => simp [hops] at heval
          | some env =>
              simp only [hops] at heval
              apply IRReaches.step hblk
              dsimp only [wpBlock]
              apply evalPureOps_sound hops
              apply wpOps.nil
              cases hterm : blk.term with
              | ret vs =>
                  simp only [hterm, Option.some.injEq] at heval
                  dsimp only [wpTerm]
                  rw [heval]
                  exact hpost
              | jump tgt jargs =>
                  simp only [hterm] at heval
                  dsimp only [wpTerm]
                  exact ih heval
              | condBr c tTgt tArgs fTgt fArgs =>
                  simp only [hterm] at heval
                  dsimp only [wpTerm]
                  constructor
                  · intro ht
                    simp only [ht, ↓reduceIte] at heval
                    exact ih heval
                  · intro hf
                    simp only [hf, Bool.false_eq_true, ↓reduceIte] at heval
                    exact ih heval
              | switch scrut cases =>
                  simp only [hterm] at heval
                  cases hsw : lookupSwitch (envGet env scrut).as64 cases with
                  | none => simp [hsw] at heval
                  | some arm =>
                      rcases arm with ⟨tgt, jargs⟩
                      simp only [hsw] at heval
                      dsimp only [wpTerm]
                      exact wpSwitch_of_lookupSwitch hsw (ih heval)
              | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable =>
                  simp [hterm] at heval

/-- Soundness corollary for acyclic functions certified by `extractPure`. -/
theorem extractPure_sound {fn : IRFn} {p : PureProg} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {regs : List SepRegion} {post : List Val → SepProp}
    {args retVals : List Val} {R : SepProp}
    (hextract : extractPure fn = some p)
    (heval : evalPure p callees.symAddr (sepRegionsToMem regs) args = some retVals)
    (hpost : regionsOwn regs ∗ R ⊢ post retVals) :
    IRReaches fn callees ab post fn.entry args (regionsOwn regs ∗ R) := by
  have hfn : p.fn = fn := extractPure_fn hextract
  unfold evalPure at heval
  rw [hfn] at heval
  exact evalPureFuel_sound heval hpost

end VDec.Extract
