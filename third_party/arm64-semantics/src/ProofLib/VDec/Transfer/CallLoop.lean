/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicRefines
public import ProofLib.VDec.Transfer.Imperative
import ProofLib.Sep.Tactics

/-!
# Call-Containing `MProg` Loops & Stack-Alloca Value Promotion (`VDec.Transfer.CallLoop`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Structured Hoare rules for call-containing `MProg` loops and scoped stack-alloca
  value promotion:
  - Call-containing loop refinement bridges (`whileStepM_typedRefines_of_rec`,
    `whileStepM_typedRefines_of_rec_k`) and structured Hoare rules (`MProgOk.whileCallLoop_ok`,
    `MProgOk.forCallCountdown_ok`) eliminating manual fuel induction and dead ill-typed
    call-return fallback arms.
  - Stack-alloca value promotion (`setRWAt`, `rwRegionShapes_setRWAt`, `AllocaRegionsMatch_setRWAt`,
    `MProgOk.call_alloca_out`, `MProgOk.call_alloca_inout`, `MProgOk.call_sret_struct`,
    `MProgOk.withLocalAllocaM`, `MProgOk.ret_alloca1`, `MProgOk.withSretStructM`) turning escaped
    stack allocas passed as `&mut tmp` or `x8` `sret` into typed local value bindings with
    automatic `allocasUninit` reclamation.
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Carbon VDec.IR VDec.Extract VDec.High

private instance : Trans Entails Entails Entails := ⟨Entails.trans⟩
private instance : Trans Eq Entails Entails := ⟨fun h1 h2 => h1 ▸ h2⟩
private instance : Trans Entails Eq Entails := ⟨fun h1 h2 => h2 ▸ h1⟩

/-! ## Context-Factored `whileStepMCtx` -/

/-- Context-factored `whileStepM`: holds read-only loop-invariant context `ctx : Ctx` outside
    the mutable loop state `σ`, reducing definitionally (`rfl`) to `whileStepM (step ctx)`. -/
@[expose] def whileStepMCtx {Ctx σ ρ : Type} (ctx : Ctx)
    (step : Ctx → σ → MProg (VDec.High.LoopStep σ ρ)) (fuel : Nat) (init : σ) : MProg ρ :=
  whileStepM (step ctx) fuel init

theorem whileStepMCtx_eq_whileStepM {Ctx σ ρ : Type} (ctx : Ctx)
    (step : Ctx → σ → MProg (VDec.High.LoopStep σ ρ)) (fuel : Nat) (init : σ) :
    whileStepMCtx ctx step fuel init = whileStepM (step ctx) fuel init := rfl

@[simp] theorem whileStepMCtx_zero {Ctx σ ρ : Type} (ctx : Ctx)
    (step : Ctx → σ → MProg (VDec.High.LoopStep σ ρ)) (s : σ) :
    whileStepMCtx ctx step 0 s = .fail := rfl

@[simp] theorem whileStepMCtx_succ {Ctx σ ρ : Type} (ctx : Ctx)
    (step : Ctx → σ → MProg (VDec.High.LoopStep σ ρ)) (fuel : Nat) (s : σ) :
    whileStepMCtx ctx step (fuel + 1) s =
      (step ctx s).bind (fun
        | .cont s' => whileStepMCtx ctx step fuel s'
        | .done r => .ret r) := rfl

theorem whileStepMCtx_congr {Ctx σ ρ : Type} (ctx : Ctx)
    (step₁ step₂ : Ctx → σ → MProg (VDec.High.LoopStep σ ρ))
    (hstep : ∀ s, step₁ ctx s = step₂ ctx s) (fuel : Nat) (s : σ) :
    whileStepMCtx ctx step₁ fuel s = whileStepMCtx ctx step₂ fuel s :=
  whileStepM_congr (step₁ ctx) (step₂ ctx) hstep fuel s

theorem whileStepMCtx_ok_rw {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {Ctx σ ρ : Type} (ctx : Ctx)
    (step : Ctx → σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → List RWRegion → Nat)
    (Post : ρ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step ctx s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' rw' < meas s rw⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim)
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : meas s rw < fuel) :
    MProgOk callees ro tailPost (whileStepMCtx ctx step fuel s) rw (Inv s rw)
      (fun r rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post r rw') tailReclaim :=
  whileStepM_ok_rw (step ctx) Inv meas Post hstep hfuel

theorem whileStepMCtx_ok {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {Ctx σ ρ : Type} (ctx : Ctx)
    (step : Ctx → σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → Nat)
    (Post : ρ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step ctx s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' < meas s⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim)
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : meas s < fuel) :
    MProgOk callees ro tailPost (whileStepMCtx ctx step fuel s) rw (Inv s rw)
      (fun r rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post r rw') tailReclaim :=
  whileStepM_ok (step ctx) Inv meas Post hstep hfuel

theorem MProgOk.whileStepMCtx_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {Ctx σ ρ : Type} (ctx : Ctx)
    (step : Ctx → σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → Nat)
    (Post : ρ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step ctx s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' < meas s⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim)
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : meas s < fuel) :
    MProgOk callees ro tailPost (whileStepMCtx ctx step fuel s) rw (Inv s rw)
      (fun r rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post r rw') tailReclaim :=
  whileStepMCtx_ok ctx step Inv meas Post hstep hfuel

/-! ## Call-Containing Structured `whileStepM` Loops -/

/-- Refinement bridge connecting any 1-fuel-per-iteration call-containing recursive function
    `f : Nat → σ → MProg γ` with exit fuel `exitFuel` to a clean, fuel-free `whileStepM` loop
    bound to `exitCont`. Dead ill-typed call-return fallback arms are eliminated automatically by
    `MProgTypedRefines`. -/
theorem whileStepM_typedRefines_of_rec {σ ρ γ : Type}
    (f : Nat → σ → MProg γ)
    (step : σ → MProg (LoopStep σ ρ))
    (exitCont : ρ → MProg γ)
    (exitFuel : Nat)
    (hstep : ∀ fuel s,
      MProgTypedRefines
        ((step s).bind fun
          | .cont s' => f (fuel + exitFuel) s'
          | .done r => exitCont r)
        (f (fuel + exitFuel + 1) s)) :
    ∀ (iters : Nat) (s : σ),
      MProgTypedRefines ((whileStepM step iters s).bind exitCont) (f (iters + exitFuel) s)
  | 0, _ => .fail_left _
  | iters + 1, s => by
      simp only [whileStepM_succ, MProg.bind_assoc]
      have h1 : MProgTypedRefines
          ((step s).bind fun a =>
            (match a with
              | .cont s' => whileStepM step iters s'
              | .done r => .ret r).bind exitCont)
          ((step s).bind fun
            | .cont s' => f (iters + exitFuel) s'
            | .done r => exitCont r) := by
        refine MProgTypedRefines.bind_congr (.refl _) fun res => ?_
        cases res with
        | cont s' => exact whileStepM_typedRefines_of_rec f step exitCont exitFuel hstep iters s'
        | done r => simpa only [MProg.ret_bind] using .refl (exitCont r)
      have h2 := hstep iters s
      have heq : iters + 1 + exitFuel = iters + exitFuel + 1 := by omega
      rw [heq]
      exact .trans h1 h2

/-- Multi-block (`k`-fuel-per-iteration) variant of `whileStepM_typedRefines_of_rec`. -/
theorem whileStepM_typedRefines_of_rec_k {σ ρ γ : Type}
    (f : Nat → σ → MProg γ)
    (step : σ → MProg (LoopStep σ ρ))
    (exitCont : ρ → MProg γ)
    (k exitFuel : Nat)
    (hstep : ∀ fuel s,
      MProgTypedRefines
        ((step s).bind fun
          | .cont s' => f (fuel + exitFuel) s'
          | .done r => exitCont r)
        (f (fuel + exitFuel + k) s)) :
    ∀ (iters : Nat) (s : σ),
      MProgTypedRefines ((whileStepM step iters s).bind exitCont) (f (iters * k + exitFuel) s)
  | 0, _ => .fail_left _
  | iters + 1, s => by
      simp only [whileStepM_succ, MProg.bind_assoc]
      have h1 : MProgTypedRefines
          ((step s).bind fun a =>
            (match a with
              | .cont s' => whileStepM step iters s'
              | .done r => .ret r).bind exitCont)
          ((step s).bind fun
            | .cont s' => f (iters * k + exitFuel) s'
            | .done r => exitCont r) := by
        refine MProgTypedRefines.bind_congr (.refl _) fun res => ?_
        cases res with
        | cont s' =>
            exact whileStepM_typedRefines_of_rec_k f step exitCont k exitFuel hstep iters s'
        | done r => simpa only [MProg.ret_bind] using .refl (exitCont r)
      have h2 := hstep (iters * k) s
      have heq : (iters + 1) * k + exitFuel = iters * k + exitFuel + k := by
        rw [Nat.succ_mul]; omega
      rw [heq]
      exact .trans h1 h2

/-- Context-factored multi-block (`k`-fuel-per-iteration) variant of
    `whileStepM_typedRefines_of_rec_k`. -/
theorem whileStepMCtx_typedRefines_of_rec_k {Ctx σ ρ γ : Type} (ctx : Ctx)
    (f : Nat → σ → MProg γ)
    (step : Ctx → σ → MProg (LoopStep σ ρ))
    (exitCont : ρ → MProg γ)
    (k exitFuel : Nat)
    (hstep : ∀ fuel s,
      MProgTypedRefines
        ((step ctx s).bind fun
          | .cont s' => f (fuel + exitFuel) s'
          | .done r => exitCont r)
        (f (fuel + exitFuel + k) s))
    (iters : Nat) (s : σ) :
    MProgTypedRefines ((whileStepMCtx ctx step iters s).bind exitCont) (f (iters * k + exitFuel) s) :=
  whileStepM_typedRefines_of_rec_k f (step ctx) exitCont k exitFuel hstep iters s

/-- Structured Hoare invariant rule for call-containing loops over `evalMonadicFuel` /
    fuel-indexed monadic SCC functions: eliminates manual fuel induction and dead
    `match rv | _ => ...` fallback arms in one step. Works with arbitrary `callees` and
    `rw`-dependent decreasing measures. -/
theorem MProgOk.whileCallLoop_ok {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ ρ γ : Type}
    (f : Nat → σ → MProg γ)
    (step : σ → MProg (LoopStep σ ρ))
    (exitCont : ρ → MProg γ)
    (exitFuel : Nat)
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → List RWRegion → Nat)
    (Post : ρ → List RWRegion → SepProp)
    {Q : γ → List RWRegion → SepProp}
    (hstep_ref : ∀ fuel s,
      MProgTypedRefines
        ((step s).bind fun
          | .cont s' => f (fuel + exitFuel) s'
          | .done r => exitCont r)
        (f (fuel + exitFuel + 1) s))
    (hbody : ∀ s rw,
      MProgOk callees ro tailPost (step s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' rw' < meas s rw⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim)
    (hexit : ∀ r rw', MProgOk callees ro tailPost (exitCont r) rw' (Post r rw') Q tailReclaim)
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : meas s rw + exitFuel < fuel) :
    MProgOk callees ro tailPost (f fuel s) rw (Inv s rw) Q tailReclaim := by
  have hiters : fuel = (fuel - exitFuel) + exitFuel := by omega
  rw [hiters]
  refine MProgOk.of_typedRefines
    (whileStepM_typedRefines_of_rec f step exitCont exitFuel hstep_ref (fuel - exitFuel) s) ?_
  refine MProgOk.bind (whileStepM_ok_rw step Inv meas Post hbody (by omega)) ?_
  intro r rw'
  exact hexit r rw'

/-- Specialized counted-loop Hoare rule for call-containing countdown loops (`remaining : Nat`,
    `remaining > 0`, decrementing by `1` each iteration until `remaining = 1` exits with `done r`).
    Composes directly with callee specs with zero manual measure or `LoopStep` plumbing. -/
theorem MProgOk.forCallCountdown_ok {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ ρ γ : Type}
    (f : Nat → Nat → σ → MProg γ)
    (iterBody : Nat → σ → MProg (σ × ρ))
    (exitCont : ρ → MProg γ)
    (exitFuel : Nat)
    (Inv : Nat → σ → List RWRegion → SepProp)
    (Post : ρ → List RWRegion → SepProp)
    {Q : γ → List RWRegion → SepProp}
    (bound : Nat)
    (hstep_ref : ∀ fuel rem s, 0 < rem → rem ≤ bound →
      MProgTypedRefines
        ((iterBody rem s).bind fun (s', r) =>
          if rem = 1 then exitCont r else f (fuel + exitFuel) (rem - 1) s')
        (f (fuel + exitFuel + 1) rem s))
    (hbody : ∀ rem s rw, 0 < rem → rem ≤ bound →
      MProgOk callees ro tailPost (iterBody rem s) rw (Inv rem s rw)
        (fun (s', r) rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            if rem = 1 then Post r rw' else Inv (rem - 1) s' rw') tailReclaim)
    (hexit : ∀ r rw', MProgOk callees ro tailPost (exitCont r) rw' (Post r rw') Q tailReclaim)
    {fuel rem : Nat} {s : σ} {rw : List RWRegion}
    (hpos : 0 < rem)
    (hbound : rem ≤ bound)
    (hfuel : rem + exitFuel < fuel) :
    MProgOk callees ro tailPost (f fuel rem s) rw (Inv rem s rw) Q tailReclaim := by
  let step : Nat × σ → MProg (LoopStep (Nat × σ) ρ) := fun (rem, s) =>
    if rem = 0 ∨ bound < rem then .fail
    else (iterBody rem s).bind fun (s', r) =>
      if rem = 1 then .ret (.done r) else .ret (.cont (rem - 1, s'))
  have hmain : MProgOk callees ro tailPost (f fuel rem s) rw
      (⌜0 < rem ∧ rem ≤ bound⌝ ∗ Inv rem s rw) Q tailReclaim :=
    MProgOk.whileCallLoop_ok
      (f := fun fl (st : Nat × σ) => f fl st.1 st.2)
      (step := step)
      (exitCont := exitCont)
      (exitFuel := exitFuel)
      (Inv := fun (st : Nat × σ) rw => ⌜0 < st.1 ∧ st.1 ≤ bound⌝ ∗ Inv st.1 st.2 rw)
      (meas := fun (st : Nat × σ) _ => st.1)
      (Post := Post)
      (by
        intro fuel' ⟨rem', s'⟩
        by_cases hbad : rem' = 0 ∨ bound < rem'
        · simp only [step, hbad, ↓reduceIte, MProg.fail_bind]; exact .fail_left _
        · simp only [step, hbad, ↓reduceIte, MProg.bind_assoc]
          refine .trans ?_ (hstep_ref fuel' rem' s' (by omega) (by omega))
          refine MProgTypedRefines.bind_congr (.refl _) fun ⟨s'', r''⟩ => ?_
          split <;> simp [MProg.ret_bind] <;> exact .refl _)
      (by
        intro ⟨rem', s'⟩ rw'
        refine .pure_left fun ⟨hrem, hle⟩ => ?_
        have hok : ¬ (rem' = 0 ∨ bound < rem') := by omega
        simp only [step, hok, ↓reduceIte]
        refine MProgOk.bind (hbody rem' s' rw' hrem hle) ?_
        intro ⟨s'', r''⟩ rw''
        by_cases h1 : rem' = 1
        · simp only [h1, ↓reduceIte]
          exact .ret (bupd_intro _)
        · simp only [h1, ↓reduceIte]
          refine .ret (Entails.trans ?_ (bupd_intro _))
          have hlt : rem' - 1 < rem' := by omega
          have hrange' : 0 < rem' - 1 ∧ rem' - 1 ≤ bound := by omega
          dsimp only
          exact (pure_sepConj_intro_left hlt (pure_sepConj_intro_left hrange' Entails.rfl)).trans
            (by sep_perm))
      hexit (fuel := fuel) (s := (rem, s)) (rw := rw) hfuel
  exact hmain.conseq_pre (pure_sepConj_intro_left ⟨hpos, hbound⟩ Entails.rfl)

/-! ## Stack-Alloca Value Promotion (`withLocalAllocaM`, `withSretStructM`, `call_alloca_*`) -/

/-- Replace the `idx`-th region of `rw` with `reg`. -/
@[expose] def setRWAt (rw : List RWRegion) (idx : Nat) (reg : RWRegion) : List RWRegion :=
  rw.set idx reg

theorem rwRegionShapes_setRWAt {rw : List RWRegion} {idx : Nat} {reg : RWRegion}
    (hi : idx < rw.length)
    (hsh : reg.1 = rw[idx].1 ∧ reg.2.length = rw[idx].2.length) :
    rwRegionShapes (setRWAt rw idx reg) = rwRegionShapes rw := by
  simp only [setRWAt, rwRegionShapes]
  apply List.ext_getElem
  · simp
  · intro k _ _
    simp only [List.getElem_map, List.getElem_set]
    split
    · rename_i heq; subst heq; exact Prod.ext hsh.1 hsh.2
    · rfl

theorem AllocaRegionsMatch_setRWAt {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw : List RWRegion} {idx : Nat} {reg : RWRegion}
    (hm : AllocaRegionsMatch ab allocas rw)
    (hi : idx < rw.length)
    (hsh : reg.1 = rw[idx].1 ∧ reg.2.length = rw[idx].2.length) :
    AllocaRegionsMatch ab allocas (setRWAt rw idx reg) :=
  AllocaRegionsMatch_of_shapes (rwRegionShapes_setRWAt hi hsh) hm

/-- Head-alloca (`rw = (ab 0, obs) :: rwRest`) out-param call rule (`ptsToUninit (ab 0) sz` →
    `ptsTo (ab 0) .full outBs`): discharges an `&mut tmp` / `sret` callee call directly into
    `rw' = RWRegion.init (ab 0) outBs :: rwRest` with zero manual `SepProp` framing. -/
theorem MProgOk.call_alloca_out {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rwRest : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {sz : Nat} {outBs : List (BitVec 8)}
    {PostVal : List Val → Prop}
    (hlen : obs.length = sz)
    (hcall : callees.hasCall sym spec)
    (hpre : ptsToUninit base sz ⊢ |==> spec.pre args)
    (hpost : ∀ rv : List Val, WellTypedRetVals rc rv →
      spec.post args rv ⊢ |==> (⌜PostVal rv⌝ ∗ ptsTo base .full outBs))
    (hk : ∀ rv : List Val, WellTypedRetVals rc rv → PostVal rv →
      MProgOk callees ro tailPost (k rv) (RWRegion.init base outBs :: rwRest) P Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args rc k) ((base, obs) :: rwRest) P Q tailReclaim := by
  refine .call hcall (R := rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)
    (rwOf := fun _ => RWRegion.init base outBs :: rwRest)
    (pOf := fun rv => ⌜PostVal rv⌝ ∗ P) ?_ ?_ ?_
  · calc rwRegionsOwn ((base, obs) :: rwRest) ∗ regionsOwn ro ∗ P
      _ = rwBytesOwn base obs ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := by
          simp only [rwRegionsOwn]; sep_perm
      _ ⊢ (|==> ptsToUninit base sz) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := by
          refine sepConj_mono ?_ Entails.rfl
          rw [← hlen]; exact rwBytesOwn_to_ptsToUninit base obs
      _ ⊢ (|==> spec.pre args) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) :=
          sepConj_mono ((bupd_mono hpre).trans (by rw [bupd_trans]; exact Entails.rfl)) Entails.rfl
      _ ⊢ |==> (spec.pre args ∗ rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := bupd_frame_r _ _
  · intro rv hrlen hall
    calc spec.post args rv ∗ rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P
      _ ⊢ (|==> (⌜PostVal rv⌝ ∗ ptsTo base .full outBs)) ∗
          (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) :=
          sepConj_mono (hpost rv ⟨hrlen, hall⟩) Entails.rfl
      _ ⊢ |==> ((⌜PostVal rv⌝ ∗ ptsTo base .full outBs) ∗
          (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)) := bupd_frame_r _ _
      _ ⊢ |==> (rwRegionsOwn (RWRegion.init base outBs :: rwRest) ∗ regionsOwn ro ∗
            (⌜PostVal rv⌝ ∗ P)) := by
          refine bupd_mono ?_
          simp only [rwRegionsOwn, RWRegion.init]
          calc (⌜PostVal rv⌝ ∗ ptsTo base .full outBs) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)
            _ ⊢ ptsTo base .full outBs ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ ⌜PostVal rv⌝ ∗ P) := by
                sep_perm
            _ ⊢ rwBytesOwn base (outBs.map some) ∗ _ :=
                sepConj_mono (ptsTo_to_rwBytesOwn base outBs) Entails.rfl
            _ ⊢ _ := by sep_perm
  · intro rv hrlen hall
    exact .pure_left fun hpv => hk rv ⟨hrlen, hall⟩ hpv

/-- Head-alloca in-out call rule (`ptsTo base .full inBs` → `ptsTo base .full outBs`) for callees
    that read and mutate an already-initialized stack alloca `&mut tmp`. -/
theorem MProgOk.call_alloca_inout {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {base : BitVec 64} {inBs outBs : List (BitVec 8)} {rwRest : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {PostVal : List Val → Prop}
    (hcall : callees.hasCall sym spec)
    (hpre : ptsTo base .full inBs ⊢ |==> spec.pre args)
    (hpost : ∀ rv : List Val, WellTypedRetVals rc rv →
      spec.post args rv ⊢ |==> (⌜PostVal rv⌝ ∗ ptsTo base .full outBs))
    (hk : ∀ rv : List Val, WellTypedRetVals rc rv → PostVal rv →
      MProgOk callees ro tailPost (k rv) (RWRegion.init base outBs :: rwRest) P Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args rc k) (RWRegion.init base inBs :: rwRest) P Q tailReclaim := by
  refine .call hcall (R := rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)
    (rwOf := fun _ => RWRegion.init base outBs :: rwRest)
    (pOf := fun rv => ⌜PostVal rv⌝ ∗ P) ?_ ?_ ?_
  · calc rwRegionsOwn (RWRegion.init base inBs :: rwRest) ∗ regionsOwn ro ∗ P
      _ = rwBytesOwn base (inBs.map some) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := by
          simp only [rwRegionsOwn, RWRegion.init]; sep_perm
      _ ⊢ ptsTo base .full inBs ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) :=
          sepConj_mono (rwBytesOwn_to_ptsTo base inBs) Entails.rfl
      _ ⊢ (|==> spec.pre args) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) :=
          sepConj_mono hpre Entails.rfl
      _ ⊢ |==> (spec.pre args ∗ rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := bupd_frame_r _ _
  · intro rv hrlen hall
    calc spec.post args rv ∗ rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P
      _ ⊢ (|==> (⌜PostVal rv⌝ ∗ ptsTo base .full outBs)) ∗
          (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) :=
          sepConj_mono (hpost rv ⟨hrlen, hall⟩) Entails.rfl
      _ ⊢ |==> ((⌜PostVal rv⌝ ∗ ptsTo base .full outBs) ∗
          (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)) := bupd_frame_r _ _
      _ ⊢ |==> (rwRegionsOwn (RWRegion.init base outBs :: rwRest) ∗ regionsOwn ro ∗
            (⌜PostVal rv⌝ ∗ P)) := by
          refine bupd_mono ?_
          simp only [rwRegionsOwn, RWRegion.init]
          calc (⌜PostVal rv⌝ ∗ ptsTo base .full outBs) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)
            _ ⊢ ptsTo base .full outBs ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ ⌜PostVal rv⌝ ∗ P) := by
                sep_perm
            _ ⊢ rwBytesOwn base (outBs.map some) ∗ _ :=
                sepConj_mono (ptsTo_to_rwBytesOwn base outBs) Entails.rfl
            _ ⊢ _ := by sep_perm
  · intro rv hrlen hall
    exact .pure_left fun hpv => hk rv ⟨hrlen, hall⟩ hpv

/-- Typed `StructCodec S` `sret` / out-param call rule (`call_sret_struct`): promotes a callee
    writing an `sret` struct/enum value `v : S` (encoded by `codec : StructCodec S`) into the head
    stack alloca `(base, obs)` directly into a typed local value `v : S` in the continuation `k`,
    updating `rw` to `(base, codec.encode v) :: rwRest` with zero manual `SepProp` framing. -/
theorem MProgOk.call_sret_struct {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {S α : Type}
    {codec : StructCodec S}
    {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rwRest : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {PostVal : List Val → S → Prop}
    (hlen : obs.length = codec.size)
    (hcall : callees.hasCall sym spec)
    (hpre : ptsToUninit base codec.size ⊢ |==> spec.pre args)
    (hpost : ∀ rv : List Val, WellTypedRetVals rc rv →
      spec.post args rv ⊢ |==> (∃ₛ v : S, ⌜PostVal rv v⌝ ∗ structOwn codec base v))
    (hk : ∀ (rv : List Val) (v : S), WellTypedRetVals rc rv → PostVal rv v →
      MProgOk callees ro tailPost (k rv) ((base, codec.encode v) :: rwRest) P Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args rc k) ((base, obs) :: rwRest) P Q tailReclaim := by
  refine .call hcall (R := rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)
    (rwOf := fun _ => rwRest)
    (pOf := fun rv => (∃ₛ v : S, ⌜PostVal rv v⌝ ∗ rwBytesOwn base (codec.encode v)) ∗ P) ?_ ?_ ?_
  · calc rwRegionsOwn ((base, obs) :: rwRest) ∗ regionsOwn ro ∗ P
      _ = rwBytesOwn base obs ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := by
          simp only [rwRegionsOwn]; sep_perm
      _ ⊢ (|==> ptsToUninit base codec.size) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := by
          refine sepConj_mono ?_ Entails.rfl
          rw [← hlen]; exact rwBytesOwn_to_ptsToUninit base obs
      _ ⊢ (|==> spec.pre args) ∗ (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) :=
          sepConj_mono ((bupd_mono hpre).trans (by rw [bupd_trans]; exact Entails.rfl)) Entails.rfl
      _ ⊢ |==> (spec.pre args ∗ rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) := bupd_frame_r _ _
  · intro rv hrlen hall
    calc spec.post args rv ∗ rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P
      _ ⊢ (|==> (∃ₛ v : S, ⌜PostVal rv v⌝ ∗ structOwn codec base v)) ∗
          (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P) :=
          sepConj_mono (hpost rv ⟨hrlen, hall⟩) Entails.rfl
      _ ⊢ |==> ((∃ₛ v : S, ⌜PostVal rv v⌝ ∗ structOwn codec base v) ∗
          (rwRegionsOwn rwRest ∗ regionsOwn ro ∗ P)) := bupd_frame_r _ _
      _ ⊢ |==> (rwRegionsOwn rwRest ∗ regionsOwn ro ∗
          ((∃ₛ v : S, ⌜PostVal rv v⌝ ∗ rwBytesOwn base (codec.encode v)) ∗ P)) := by
          refine bupd_mono ?_
          have hconv : (∃ₛ v : S, ⌜PostVal rv v⌝ ∗ structOwn codec base v) ⊢
              (∃ₛ v : S, ⌜PostVal rv v⌝ ∗ rwBytesOwn base (codec.encode v)) :=
            sepExists_elim fun v =>
              (sepConj_mono Entails.rfl (by rw [structOwn_eq_rwBytesOwn]; exact Entails.rfl)).trans
                (sepExists_intro (fun v : S => ⌜PostVal rv v⌝ ∗ rwBytesOwn base (codec.encode v)) v)
          exact (sepConj_mono hconv Entails.rfl).trans (by sep_perm)
  · intro rv hrlen hall
    rw [sepExists_sepConj_left]
    refine .exists_left fun v => ?_
    rw [sepConj_assoc]
    refine .pure_left fun hpv => ?_
    refine .bupd (rw' := (base, codec.encode v) :: rwRest) (P' := P) ?_
      (hk rv v ⟨hrlen, hall⟩ hpv)
    refine Entails.trans ?_ (bupd_intro _)
    simp only [rwRegionsOwn]
    sep_perm

/-- Scoped local stack-alloca combinator (`withLocalAllocaM`): manages a single escaped stack
    alloca `(ab 0, sz)` prepended to `rwCaller`, running `p` and automatically reclaiming the
    stack alloca back into `allocasUninit ab [sz] 0` on exit. -/
theorem MProgOk.withLocalAllocaM {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {ab : AllocaId → BitVec 64} {sz : Nat}
    {p : MProg α} {rwCaller : List RWRegion} {P : SepProp}
    {post : α → SepProp}
    (hp : MProgOk callees ro tailPost p (RWRegion.uninit (ab 0) sz :: rwCaller) P
      (fun a rw' =>
        match rw' with
        | (base', obs') :: _ =>
            ⌜base' = ab 0 ∧ obs'.length = sz⌝ ∗ rwBytesOwn base' obs' ∗ post a
        | [] => ⌜False⌝) tailReclaim) :
    MProgOk callees ro tailPost p (allocasToRWRegions ab [sz] 0 ++ rwCaller) P
      (fun a _ => post a ∗ allocasUninit ab [sz] 0) tailReclaim := by
  simp only [allocasToRWRegions, List.singleton_append]
  refine hp.conseq Entails.rfl ?_ (fun _ => Entails.rfl)
  intro a rw'
  cases rw' with
  | nil => exact pure_elim False.elim
  | cons hd _ =>
      rcases hd with ⟨base', obs'⟩
      refine pure_sepConj_elim_left fun ⟨hbase, hlen⟩ => ?_
      subst hbase
      simp only [allocasUninit, sepConj_emp]
      calc rwBytesOwn (ab 0) obs' ∗ post a
        _ ⊢ (|==> ptsToUninit (ab 0) sz) ∗ post a := by
            refine sepConj_mono ?_ Entails.rfl
            rw [← hlen]; exact rwBytesOwn_to_ptsToUninit (ab 0) obs'
        _ ⊢ |==> (ptsToUninit (ab 0) sz ∗ post a) := bupd_frame_r _ _
        _ ⊢ |==> (post a ∗ ptsToUninit (ab 0) sz) := bupd_mono (by sep_perm)

/-- One-line return rule inside `MProgOk.withLocalAllocaM`: discharges the head stack alloca
    automatically and leaves only `rwRegionsOwn rwCaller ∗ regionsOwn ro ∗ P ⊢ |==> post a`. -/
theorem MProgOk.ret_alloca1 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type} {a : α}
    {ab : AllocaId → BitVec 64} {sz : Nat}
    {obs : List (Option (BitVec 8))} {rwCaller : List RWRegion}
    {P : SepProp} {post : α → SepProp}
    (hlen : obs.length = sz)
    (hpost : rwRegionsOwn rwCaller ∗ regionsOwn ro ∗ P ⊢ |==> post a) :
    MProgOk callees ro tailPost (.ret a) ((ab 0, obs) :: rwCaller) P
      (fun x rw' =>
        match rw' with
        | (base', obs') :: _ =>
            ⌜base' = ab 0 ∧ obs'.length = sz⌝ ∗ rwBytesOwn base' obs' ∗ post x
        | [] => ⌜False⌝) tailReclaim := by
  refine .ret ?_
  calc rwRegionsOwn ((ab 0, obs) :: rwCaller) ∗ regionsOwn ro ∗ P
    _ = rwBytesOwn (ab 0) obs ∗ (rwRegionsOwn rwCaller ∗ regionsOwn ro ∗ P) := by
        simp only [rwRegionsOwn]; sep_perm
    _ ⊢ rwBytesOwn (ab 0) obs ∗ |==> post a := sepConj_mono Entails.rfl hpost
    _ ⊢ |==> (rwBytesOwn (ab 0) obs ∗ post a) := bupd_frame_l _ _
    _ ⊢ |==> (⌜ab 0 = ab 0 ∧ obs.length = sz⌝ ∗ rwBytesOwn (ab 0) obs ∗ post a) :=
        bupd_mono (pure_sepConj_intro_left ⟨rfl, hlen⟩ Entails.rfl)

/-- Scoped `sret` / `&mut tmp` struct value-promotion combinator (`withSretStructM`): given a
    callee `sym` initializing a local stack `alloca` of size `codec.size` with a typed value
    `v : S` and a continuation `k` consuming `v`, combines `call_sret_struct` and automatic
    alloca reclamation so the caller works directly with `(rv, v : S)`. -/
theorem MProgOk.withSretStructM {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {S α : Type}
    (codec : StructCodec S)
    {ab : AllocaId → BitVec 64}
    {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {rwCaller : List RWRegion} {P : SepProp} {post : α → SepProp}
    {spec : IRCallSpec} {PostVal : List Val → S → Prop}
    (hcall : callees.hasCall sym spec)
    (hpre : ptsToUninit (ab 0) codec.size ⊢ |==> spec.pre args)
    (hpost : ∀ rv : List Val, WellTypedRetVals rc rv →
      spec.post args rv ⊢ |==> (∃ₛ v : S, ⌜PostVal rv v⌝ ∗ structOwn codec (ab 0) v))
    (hk : ∀ (rv : List Val) (v : S), WellTypedRetVals rc rv → PostVal rv v →
      MProgOk callees ro tailPost (k rv) ((ab 0, codec.encode v) :: rwCaller) P
        (fun a rw' =>
          match rw' with
          | (base', obs') :: _ =>
              ⌜base' = ab 0 ∧ obs'.length = codec.size⌝ ∗ rwBytesOwn base' obs' ∗ post a
          | [] => ⌜False⌝) tailReclaim) :
    MProgOk callees ro tailPost (.call sym args rc k)
      (allocasToRWRegions ab [codec.size] 0 ++ rwCaller) P
      (fun a _ => post a ∗ allocasUninit ab [codec.size] 0) tailReclaim :=
  MProgOk.withLocalAllocaM <|
    MProgOk.call_sret_struct (codec := codec) (by simp) hcall hpre hpost hk

end VDec.Transfer
