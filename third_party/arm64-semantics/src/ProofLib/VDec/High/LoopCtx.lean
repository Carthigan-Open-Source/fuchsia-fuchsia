/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.High.Control

/-!
# Context-Factored Loop Combinators (`VDec.High.LoopCtx`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Definitional `whileFuelCtx` and `whileStepFuelCtx` combinators separating read-only
  loop-invariant context (`Ctx`, e.g., LICM-hoisted registers and base pointers) from compact
  mutable loop state (`σ`). Both combinators reduce definitionally (`rfl`) to `whileFuel` and
  `whileStepFuel`, inheriting fuel monotonicity, invariant-preservation, termination, and
  SCC-recursion bridge lemmas directly from `ProofLib.VDec.High.Control`.
-/

public section

set_option autoImplicit false

namespace VDec.High

universe u v w

/-! ## Context-Factored `whileFuelCtx` -/

/-- Context-factored `whileFuel`: holds read-only loop-invariant context `ctx : Ctx` outside
    the mutable loop state `σ`, avoiding invariant-preservation boilerplate in loop invariants. -/
@[expose] def whileFuelCtx {Ctx : Type w} {σ : Type u} (ctx : Ctx) (cond : Ctx → σ → Bool)
    (body : Ctx → σ → Option σ) (fuel : Nat) (init : σ) : Option σ :=
  whileFuel (cond ctx) (body ctx) fuel init

theorem whileFuelCtx_eq_whileFuel {Ctx : Type w} {σ : Type u} (ctx : Ctx) (cond : Ctx → σ → Bool)
    (body : Ctx → σ → Option σ) (fuel : Nat) (init : σ) :
    whileFuelCtx ctx cond body fuel init = whileFuel (cond ctx) (body ctx) fuel init := rfl

theorem whileFuelCtx_zero {Ctx : Type w} {σ : Type u} (ctx : Ctx) (cond : Ctx → σ → Bool)
    (body : Ctx → σ → Option σ) (s : σ) :
    whileFuelCtx ctx cond body 0 s = none := rfl

theorem whileFuelCtx_succ {Ctx : Type w} {σ : Type u} (ctx : Ctx) (cond : Ctx → σ → Bool)
    (body : Ctx → σ → Option σ) (fuel : Nat) (s : σ) :
    whileFuelCtx ctx cond body (fuel + 1) s =
      if cond ctx s then (body ctx s).bind (whileFuelCtx ctx cond body fuel) else some s := rfl

theorem whileFuelCtx_mono {Ctx : Type w} {σ : Type u} {ctx : Ctx}
    {cond : Ctx → σ → Bool} {body : Ctx → σ → Option σ}
    {f f' : Nat} {s s' : σ}
    (h : whileFuelCtx ctx cond body f s = some s') (hle : f ≤ f') :
    whileFuelCtx ctx cond body f' s = some s' :=
  whileFuel_mono h hle

theorem whileFuelCtx_inv_post {Ctx : Type w} {σ : Type u} (ctx : Ctx)
    (cond : Ctx → σ → Bool) (body : Ctx → σ → Option σ) (Inv : σ → Prop)
    (hpres : ∀ t t', Inv t → cond ctx t = true → body ctx t = some t' → Inv t')
    {fuel : Nat} {s s' : σ}
    (hs : Inv s) (hrun : whileFuelCtx ctx cond body fuel s = some s') :
    Inv s' ∧ cond ctx s' = false :=
  whileFuel_inv_post (cond ctx) (body ctx) Inv hpres hs hrun

/-- Total-termination invariant rule for `whileFuelCtx` with decreasing measure `m`. -/
theorem whileFuelCtx_inv {Ctx : Type w} {σ : Type u} (ctx : Ctx)
    (cond : Ctx → σ → Bool) (body : Ctx → σ → Option σ)
    (Inv : σ → Prop) (m : σ → Nat)
    (hstep : ∀ t, Inv t → cond ctx t = true → ∃ t', body ctx t = some t' ∧ Inv t' ∧ m t' < m t)
    {s : σ} (hs : Inv s) :
    ∃ s', whileFuelCtx ctx cond body (m s + 1) s = some s' ∧ Inv s' ∧ cond ctx s' = false :=
  whileFuel_inv (cond ctx) (body ctx) Inv m hstep hs

/-- Invariant termination rule for `whileFuelCtx` at any `fuel ≥ m s + 1`. -/
theorem whileFuelCtx_inv_ge {Ctx : Type w} {σ : Type u} (ctx : Ctx)
    (cond : Ctx → σ → Bool) (body : Ctx → σ → Option σ)
    (Inv : σ → Prop) (m : σ → Nat)
    (hstep : ∀ t, Inv t → cond ctx t = true → ∃ t', body ctx t = some t' ∧ Inv t' ∧ m t' < m t)
    {s : σ} (hs : Inv s) {fuel : Nat} (hfuel : m s + 1 ≤ fuel) :
    ∃ s', whileFuelCtx ctx cond body fuel s = some s' ∧ Inv s' ∧ cond ctx s' = false :=
  whileFuel_inv_ge (cond ctx) (body ctx) Inv m hstep hs hfuel

/-! ## Context-Factored `whileStepFuelCtx` -/

/-- Context-factored `whileStepFuel` for multi-exit structured loops (`LoopStep σ ρ`). -/
@[expose] def whileStepFuelCtx {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (step : Ctx → σ → Option (LoopStep σ ρ)) (fuel : Nat) (init : σ) : Option ρ :=
  whileStepFuel (step ctx) fuel init

theorem whileStepFuelCtx_eq_whileStepFuel {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (step : Ctx → σ → Option (LoopStep σ ρ)) (fuel : Nat) (init : σ) :
    whileStepFuelCtx ctx step fuel init = whileStepFuel (step ctx) fuel init := rfl

theorem whileStepFuelCtx_zero {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (step : Ctx → σ → Option (LoopStep σ ρ)) (s : σ) :
    whileStepFuelCtx ctx step 0 s = none := rfl

theorem whileStepFuelCtx_succ {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (step : Ctx → σ → Option (LoopStep σ ρ)) (fuel : Nat) (s : σ) :
    whileStepFuelCtx ctx step (fuel + 1) s =
      (step ctx s).bind (fun
        | .cont s' => whileStepFuelCtx ctx step fuel s'
        | .done r => some r) := rfl

theorem whileStepFuelCtx_mono {Ctx : Type w} {σ : Type u} {ρ : Type v} {ctx : Ctx}
    {step : Ctx → σ → Option (LoopStep σ ρ)} {fuel fuel' : Nat} {s : σ} {r : ρ}
    (h : whileStepFuelCtx ctx step fuel s = some r) (hle : fuel ≤ fuel') :
    whileStepFuelCtx ctx step fuel' s = some r :=
  whileStepFuel_mono h hle

theorem whileStepFuelCtx_inv_post {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (step : Ctx → σ → Option (LoopStep σ ρ)) (Inv : σ → Prop) (Post : ρ → Prop)
    (hcont : ∀ t t', Inv t → step ctx t = some (.cont t') → Inv t')
    (hdone : ∀ t r, Inv t → step ctx t = some (.done r) → Post r)
    {fuel : Nat} {s : σ} {r : ρ}
    (hs : Inv s) (hrun : whileStepFuelCtx ctx step fuel s = some r) :
    Post r :=
  whileStepFuel_inv_post (step ctx) Inv Post hcont hdone hs hrun

/-- Total-termination invariant + decreasing measure rule for `whileStepFuelCtx`. -/
theorem whileStepFuelCtx_inv {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (step : Ctx → σ → Option (LoopStep σ ρ))
    (Inv : σ → Prop) (meas : σ → Nat) (Post : ρ → Prop)
    (hstep : ∀ t, Inv t →
      (∃ t', step ctx t = some (.cont t') ∧ Inv t' ∧ meas t' < meas t) ∨
      (∃ r, step ctx t = some (.done r) ∧ Post r))
    {s : σ} (hs : Inv s) {fuel : Nat} (hfuel : meas s < fuel) :
    ∃ r, whileStepFuelCtx ctx step fuel s = some r ∧ Post r :=
  whileStepFuel_inv (step ctx) Inv meas Post hstep hs hfuel

/-- Bridge a 1-fuel-per-iteration recursive function `f` directly to `whileStepFuelCtx`. -/
theorem whileStepFuelCtx_eq_of_rec {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (f : Nat → σ → Option ρ) (step : Ctx → σ → Option (LoopStep σ ρ))
    (h0 : ∀ s, f 0 s = none)
    (hsucc : ∀ fuel s, f (fuel + 1) s =
      (step ctx s).bind (fun
        | .cont s' => f fuel s'
        | .done r => some r))
    (fuel : Nat) (s : σ) :
    f fuel s = whileStepFuelCtx ctx step fuel s :=
  whileStepFuel_eq_of_rec f (step ctx) h0 hsucc fuel s

/-- Connect a multi-block SCC function `f` (at most `k` fuel per iteration plus `exitFuel`)
    to a terminating `whileStepFuelCtx` run. -/
theorem whileStepFuelCtx_eq_of_rec_le_k {Ctx : Type w} {σ : Type u} {ρ : Type v} (ctx : Ctx)
    (f : Nat → σ → Option ρ) (step : Ctx → σ → Option (LoopStep σ ρ))
    (k exitFuel : Nat)
    (hstep : ∀ fuel s, k + exitFuel ≤ fuel →
      (∀ s', step ctx s = some (.cont s') → ∃ fuel', fuel - k ≤ fuel' ∧ f fuel s = f fuel' s') ∧
      (∀ r, step ctx s = some (.done r) → f fuel s = some r))
    {iters fuel : Nat} {s : σ} {r : ρ}
    (hrun : whileStepFuelCtx ctx step iters s = some r)
    (hfuel : iters * k + exitFuel ≤ fuel) :
    f fuel s = some r :=
  whileStepFuel_eq_of_rec_le_k f (step ctx) k exitFuel hstep hrun hfuel

end VDec.High
