/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.High.LoopCtx
public import ProofLib.VDec.Transfer.CallLoop

/-!
# Parametric Monomorphization Proof-Reuse Combinators (`VDec.Transfer.MonoReuse`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: General-purpose parametric loop-simulation combinators for proving ONE functional
  specification over a compile-time parameter record `Cfg` (e.g. bit width, endianness, stride,
  or table size of a generic function family) and transferring it into every distinct
  monomorphized binary instantiation by discharging only a single-iteration step simulation:
  - `whileStepFuel_param_sim` / `whileStepFuelCtx_param_sim` for pure/state `whileStepFuel` and
    `whileStepFuelCtx` loops.
  - `whileFuelCtx_param_sim` for single-exit `whileFuelCtx` loops.
  - `MProgOk.whileStepMCtx_param_sim` and `MProgOk.whileStepM_param_sim` for monadic `MProg`
    loops (including loops with callee invocations and stack allocas).
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Carbon VDec.IR VDec.Extract VDec.High

/-! ## Pure / State Parametric Loop Transfer (`whileStepFuel`, `whileStepFuelCtx`, `whileFuelCtx`) -/

/-- Forward relational simulation for `whileStepFuel` parameterized by a compile-time configuration
    `cfg : Cfg`. Given a single-step relational correspondence between an abstract parametric
    stepper `specStep cfg` and a concrete monomorphized stepper `implStep`, any terminating run of
    `specStep cfg` transfers to a terminating run of `implStep` with related exit output `R_out`. -/
theorem whileStepFuel_param_sim {Cfg SpecSt ImplSt SpecOut ImplOut : Type}
    (cfg : Cfg)
    (specStep : Cfg → SpecSt → Option (LoopStep SpecSt SpecOut))
    (implStep : ImplSt → Option (LoopStep ImplSt ImplOut))
    (R_st : SpecSt → ImplSt → Prop)
    (R_out : SpecOut → ImplOut → Prop)
    (hstep : ∀ sS sI, R_st sS sI →
      (∀ sS', specStep cfg sS = some (.cont sS') →
        ∃ sI', implStep sI = some (.cont sI') ∧ R_st sS' sI') ∧
      (∀ rS, specStep cfg sS = some (.done rS) →
        ∃ rI, implStep sI = some (.done rI) ∧ R_out rS rI)) :
    ∀ {fuel : Nat} {sS : SpecSt} {sI : ImplSt} {rS : SpecOut},
      R_st sS sI →
      whileStepFuel (specStep cfg) fuel sS = some rS →
      ∃ rI, whileStepFuel implStep fuel sI = some rI ∧ R_out rS rI
  | 0, _, _, _, _, hrun => by
      simp [whileStepFuel_zero] at hrun
  | fuel + 1, sS, sI, rS, hR, hrun => by
      simp only [whileStepFuel_succ] at hrun ⊢
      cases hs : specStep cfg sS with
      | none => simp [hs] at hrun
      | some res =>
          simp only [hs, Option.bind_some] at hrun
          cases res with
          | cont sS' =>
              obtain ⟨sI', hi, hR'⟩ := (hstep sS sI hR).1 sS' hs
              rw [hi]
              simp only [Option.bind_some]
              exact whileStepFuel_param_sim cfg specStep implStep R_st R_out hstep hR' hrun
          | done rS0 =>
              simp only [Option.some.injEq] at hrun
              subst hrun
              obtain ⟨rI, hi, hRout⟩ := (hstep sS sI hR).2 rS0 hs
              rw [hi]
              exact ⟨rI, rfl, hRout⟩

/-- Context-factored parametric simulation for `whileStepFuelCtx`: separates read-only
    loop-invariant `ctx : Ctx` outside the mutable loop state `ImplSt` while transferring a
    single parametric `Cfg` model across any monomorphized loop instantiation. -/
theorem whileStepFuelCtx_param_sim {Cfg Ctx SpecSt ImplSt SpecOut ImplOut : Type}
    (cfg : Cfg) (ctx : Ctx)
    (specStep : Cfg → SpecSt → Option (LoopStep SpecSt SpecOut))
    (implStep : Ctx → ImplSt → Option (LoopStep ImplSt ImplOut))
    (R_st : SpecSt → ImplSt → Prop)
    (R_out : SpecOut → ImplOut → Prop)
    (hstep : ∀ sS sI, R_st sS sI →
      (∀ sS', specStep cfg sS = some (.cont sS') →
        ∃ sI', implStep ctx sI = some (.cont sI') ∧ R_st sS' sI') ∧
      (∀ rS, specStep cfg sS = some (.done rS) →
        ∃ rI, implStep ctx sI = some (.done rI) ∧ R_out rS rI))
    {fuel : Nat} {sS : SpecSt} {sI : ImplSt} {rS : SpecOut}
    (hR : R_st sS sI)
    (hrun : whileStepFuel (specStep cfg) fuel sS = some rS) :
    ∃ rI, whileStepFuelCtx ctx implStep fuel sI = some rI ∧ R_out rS rI :=
  whileStepFuel_param_sim cfg specStep (implStep ctx) R_st R_out hstep hR hrun

/-- Functional-model specialization of `whileStepFuelCtx_param_sim`: transfers a total
    parametric functional model `model : Cfg → SpecSt → SpecOut` with decreasing measure
    `meas : SpecSt → Nat` into a monomorphized `whileStepFuelCtx` loop in one step. -/
theorem whileStepFuelCtx_of_param_model {Cfg Ctx SpecSt ImplSt SpecOut ImplOut : Type}
    (cfg : Cfg) (ctx : Ctx)
    (model : Cfg → SpecSt → SpecOut)
    (meas : SpecSt → Nat)
    (implStep : Ctx → ImplSt → Option (LoopStep ImplSt ImplOut))
    (R_st : SpecSt → ImplSt → Prop)
    (R_out : SpecOut → ImplOut → Prop)
    (hstep : ∀ sS sI, R_st sS sI →
      (∃ sS' sI', implStep ctx sI = some (.cont sI') ∧
        R_st sS' sI' ∧ model cfg sS' = model cfg sS ∧ meas sS' < meas sS) ∨
      (∃ rI, implStep ctx sI = some (.done rI) ∧ R_out (model cfg sS) rI)) :
    ∀ {fuel : Nat} {sS : SpecSt} {sI : ImplSt},
      R_st sS sI →
      meas sS < fuel →
      ∃ rI, whileStepFuelCtx ctx implStep fuel sI = some rI ∧ R_out (model cfg sS) rI
  | 0, _, _, _, hlt => by omega
  | fuel + 1, sS, sI, hR, hlt => by
      simp only [whileStepFuelCtx_succ]
      rcases hstep sS sI hR with
        ⟨sS', sI', hi, hR', hmod, hdec⟩ | ⟨rI, hi, hRout⟩
      · rw [hi]
        simp only [Option.bind_some]
        have ⟨rI, hrun, hRout⟩ :=
          whileStepFuelCtx_of_param_model cfg ctx model meas implStep R_st R_out hstep
            (fuel := fuel) hR' (by omega)
        exact ⟨rI, hrun, hmod ▸ hRout⟩
      · rw [hi]
        exact ⟨rI, rfl, hRout⟩

/-- Context-factored parametric simulation for single-exit `whileFuelCtx` loops. -/
theorem whileFuelCtx_param_sim {Cfg Ctx SpecSt ImplSt : Type}
    (cfg : Cfg) (ctx : Ctx)
    (specCond : Cfg → SpecSt → Bool) (specBody : Cfg → SpecSt → Option SpecSt)
    (implCond : Ctx → ImplSt → Bool) (implBody : Ctx → ImplSt → Option ImplSt)
    (R_st : SpecSt → ImplSt → Prop)
    (hcond : ∀ sS sI, R_st sS sI → implCond ctx sI = specCond cfg sS)
    (hbody : ∀ sS sI sS', R_st sS sI → specCond cfg sS = true →
      specBody cfg sS = some sS' →
      ∃ sI', implBody ctx sI = some sI' ∧ R_st sS' sI') :
    ∀ {fuel : Nat} {sS : SpecSt} {sI : ImplSt} {sS' : SpecSt},
      R_st sS sI →
      whileFuel (specCond cfg) (specBody cfg) fuel sS = some sS' →
      ∃ sI', whileFuelCtx ctx implCond implBody fuel sI = some sI' ∧ R_st sS' sI'
  | 0, _, _, _, _, hrun => by
      simp [whileFuel_zero] at hrun
  | fuel + 1, sS, sI, sS', hR, hrun => by
      simp only [whileFuel_succ, whileFuelCtx_succ, hcond sS sI hR] at hrun ⊢
      cases hc : specCond cfg sS with
      | false =>
          simp only [hc, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hrun ⊢
          subst hrun
          exact ⟨sI, rfl, hR⟩
      | true =>
          simp only [hc, ↓reduceIte] at hrun ⊢
          cases hb : specBody cfg sS with
          | none => simp [hb] at hrun
          | some sS1 =>
              simp only [hb, Option.bind_some] at hrun
              obtain ⟨sI1, hi, hR1⟩ := hbody sS sI sS1 hR hc hb
              rw [hi]
              simp only [Option.bind_some]
              exact whileFuelCtx_param_sim cfg ctx specCond specBody implCond implBody
                R_st hcond hbody hR1 hrun

/-! ## Monadic Parametric Loop Transfer (`whileStepMCtx`, `whileStepM`) -/

/-- Parametric `MProgOk` transfer for `whileStepMCtx`: proves ONE family-level specification
    `model : Cfg → SpecSt → SpecOut` with decreasing measure `meas : SpecSt → Nat` and
    separation-logic state relation `Rel : SpecSt → ImplSt → List RWRegion → SepProp`, then
    discharges any concrete monomorphized `whileStepMCtx` loop by proving a single-step
    Hoare triple relating `implStep ctx sI` to one step of `model cfg`. -/
theorem MProgOk.whileStepMCtx_of_param_model
    {callees : CalleeEnv} {ro : List SepRegion} {tailPost : List Val → SepProp}
    {Cfg Ctx SpecSt ImplSt SpecOut ImplOut : Type}
    (cfg : Cfg) (ctx : Ctx)
    (model : Cfg → SpecSt → SpecOut)
    (meas : SpecSt → Nat)
    (implStep : Ctx → ImplSt → MProg (LoopStep ImplSt ImplOut))
    (Rel : SpecSt → ImplSt → List RWRegion → SepProp)
    (Post : SpecOut → ImplOut → List RWRegion → SepProp)
    (hstep : ∀ sS sI rw,
      MProgOk callees ro tailPost (implStep ctx sI) rw (Rel sS sI rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont sI' =>
                ∃ₛ sS', ⌜model cfg sS' = model cfg sS ∧ meas sS' < meas sS⌝ ∗ Rel sS' sI' rw'
            | .done rI => Post (model cfg sS) rI rw')) :
    ∀ {fuel : Nat} {sS : SpecSt} {sI : ImplSt} {rw : List RWRegion},
      meas sS < fuel →
      MProgOk callees ro tailPost (whileStepMCtx ctx implStep fuel sI) rw (Rel sS sI rw)
        (fun rI rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post (model cfg sS) rI rw')
  | 0, _, _, _, hlt => by omega
  | fuel + 1, sS, sI, rw, hlt => by
      simp only [whileStepMCtx_succ]
      refine MProgOk.bind (hstep sS sI rw) ?_
      intro res rw'
      cases res with
      | cont sI' =>
          refine .exists_left fun sS' => .pure_left fun ⟨hmod, hdec⟩ => ?_
          rw [← hmod]
          exact MProgOk.whileStepMCtx_of_param_model cfg ctx model meas implStep Rel Post hstep
            (by omega)
      | done rI =>
          exact .ret (bupd_intro _)

/-- Unfactored `whileStepM` specialization of `MProgOk.whileStepMCtx_of_param_model`. -/
theorem MProgOk.whileStepM_of_param_model
    {callees : CalleeEnv} {ro : List SepRegion} {tailPost : List Val → SepProp}
    {Cfg SpecSt ImplSt SpecOut ImplOut : Type}
    (cfg : Cfg)
    (model : Cfg → SpecSt → SpecOut)
    (meas : SpecSt → Nat)
    (implStep : ImplSt → MProg (LoopStep ImplSt ImplOut))
    (Rel : SpecSt → ImplSt → List RWRegion → SepProp)
    (Post : SpecOut → ImplOut → List RWRegion → SepProp)
    (hstep : ∀ sS sI rw,
      MProgOk callees ro tailPost (implStep sI) rw (Rel sS sI rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont sI' =>
                ∃ₛ sS', ⌜model cfg sS' = model cfg sS ∧ meas sS' < meas sS⌝ ∗ Rel sS' sI' rw'
            | .done rI => Post (model cfg sS) rI rw'))
    {fuel : Nat} {sS : SpecSt} {sI : ImplSt} {rw : List RWRegion}
    (hlt : meas sS < fuel) :
    MProgOk callees ro tailPost (whileStepM implStep fuel sI) rw (Rel sS sI rw)
      (fun rI rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post (model cfg sS) rI rw') :=
  MProgOk.whileStepMCtx_of_param_model cfg () model meas (fun _ => implStep) Rel Post hstep hlt

end VDec.Transfer
