/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

/-!
# Structured Loop & Control-Flow Combinators (`ProofLib.VDec.High.Control`)

Pure-Lean structured loop combinators (`whileFuel`, `whilePure`, `LoopStep`, `whileStepFuel`,
`whileStepPure`, `forRange`, `forRangePure`) and once-and-for-all monotonicity, invariant/measure
termination, congruence, relational simulation, and fuel-indexed SCC loop-equivalence theorems.
-/

public section

set_option autoImplicit false

namespace VDec.High

universe u v

/-! ## Core Structured Loop Combinators -/

/-- Partial `while` loop bounded by explicit iteration `fuel`. Returns `none` if `fuel`
    reaches `0` before termination or if `body` fails with `none`. -/
@[expose] def whileFuel {σ : Type u} (cond : σ → Bool) (body : σ → Option σ) :
    Nat → σ → Option σ
  | 0, _ => none
  | fuel + 1, s =>
      if cond s then do
        let s' ← body s
        whileFuel cond body fuel s'
      else
        some s

/-- Total-body specialization of `whileFuel`. -/
@[expose] def whilePure {σ : Type u} (cond : σ → Bool) (body : σ → σ) :
    Nat → σ → Option σ
  | 0, _ => none
  | fuel + 1, s =>
      if cond s then whilePure cond body fuel (body s) else some s

/-- Indexed fallible loop executing `body 0`, `body 1`, ..., `body (n - 1)` in order. -/
@[expose] def forRange {σ : Type u} : Nat → (Nat → σ → Option σ) → σ → Option σ
  | 0, _, s => some s
  | n + 1, body, s => do
      let s' ← forRange n body s
      body n s'

/-- Indexed total loop executing `body 0`, `body 1`, ..., `body (n - 1)` in order. -/
@[expose] def forRangePure {σ : Type u} : Nat → (Nat → σ → σ) → σ → σ
  | 0, _, s => s
  | n + 1, body, s => body n (forRangePure n body s)

/-! ## Basic Unfolding & Specialization Lemmas -/

theorem whileFuel_zero {σ : Type u} (cond : σ → Bool) (body : σ → Option σ) (s : σ) :
    whileFuel cond body 0 s = none := rfl

theorem whileFuel_succ {σ : Type u} (cond : σ → Bool) (body : σ → Option σ)
    (fuel : Nat) (s : σ) :
    whileFuel cond body (fuel + 1) s =
      if cond s then (body s).bind (whileFuel cond body fuel) else some s := rfl

theorem whileFuel_succ_true {σ : Type u} {cond : σ → Bool} {body : σ → Option σ}
    {fuel : Nat} {s : σ} (h : cond s = true) :
    whileFuel cond body (fuel + 1) s = (body s).bind (whileFuel cond body fuel) := by
  simp only [whileFuel_succ, h, ite_true]

theorem whileFuel_succ_false {σ : Type u} {cond : σ → Bool} {body : σ → Option σ}
    {fuel : Nat} {s : σ} (h : cond s = false) :
    whileFuel cond body (fuel + 1) s = some s := by
  simp only [whileFuel_succ, h, Bool.false_eq_true, ite_false]

theorem whilePure_zero {σ : Type u} (cond : σ → Bool) (body : σ → σ) (s : σ) :
    whilePure cond body 0 s = none := rfl

theorem whilePure_succ {σ : Type u} (cond : σ → Bool) (body : σ → σ)
    (fuel : Nat) (s : σ) :
    whilePure cond body (fuel + 1) s =
      if cond s then whilePure cond body fuel (body s) else some s := rfl

theorem whilePure_eq_whileFuel {σ : Type u} (cond : σ → Bool) (body : σ → σ)
    (fuel : Nat) (s : σ) :
    whilePure cond body fuel s = whileFuel cond (fun t => some (body t)) fuel s := by
  induction fuel generalizing s with
  | zero => rfl
  | succ fuel ih =>
      simp only [whilePure_succ, whileFuel_succ, Option.bind_some]
      split
      · exact ih (body s)
      · rfl

theorem forRange_zero {σ : Type u} (body : Nat → σ → Option σ) (s : σ) :
    forRange 0 body s = some s := rfl

theorem forRange_succ {σ : Type u} (n : Nat) (body : Nat → σ → Option σ) (s : σ) :
    forRange (n + 1) body s = (forRange n body s).bind (body n) := rfl

theorem forRangePure_zero {σ : Type u} (body : Nat → σ → σ) (s : σ) :
    forRangePure 0 body s = s := rfl

theorem forRangePure_succ {σ : Type u} (n : Nat) (body : Nat → σ → σ) (s : σ) :
    forRangePure (n + 1) body s = body n (forRangePure n body s) := rfl

theorem forRangePure_eq_forRange {σ : Type u} (n : Nat) (body : Nat → σ → σ) (s : σ) :
    forRange n (fun i t => some (body i t)) s = some (forRangePure n body s) := by
  induction n with
  | zero => rfl
  | succ n ih => simp only [forRange_succ, forRangePure_succ, ih, Option.bind_some]

/-! ## Fuel Monotonicity & Invariant / Measure Termination -/

theorem whileFuel_mono {σ : Type u} {cond : σ → Bool} {body : σ → Option σ}
    {f f' : Nat} {s s' : σ}
    (h : whileFuel cond body f s = some s') (hle : f ≤ f') :
    whileFuel cond body f' s = some s' := by
  induction f generalizing f' s with
  | zero => cases h
  | succ f ih =>
      cases f' with
      | zero => exact absurd hle (Nat.not_succ_le_zero f)
      | succ f' =>
          simp only [whileFuel_succ] at h ⊢
          cases hc : cond s with
          | false => simpa only [hc, Bool.false_eq_true, ite_false] using h
          | true =>
              simp only [hc, ite_true] at h ⊢
              cases hb : body s with
              | none => simp only [hb, Option.bind_none] at h; cases h
              | some t =>
                  simp only [hb, Option.bind_some] at h ⊢
                  exact ih h (Nat.le_of_succ_le_succ hle)

theorem whileFuel_inv_post {σ : Type u} (cond : σ → Bool) (body : σ → Option σ)
    (Inv : σ → Prop)
    (hpres : ∀ t t', Inv t → cond t = true → body t = some t' → Inv t')
    {fuel : Nat} {s s' : σ}
    (hs : Inv s) (hrun : whileFuel cond body fuel s = some s') :
    Inv s' ∧ cond s' = false := by
  induction fuel generalizing s with
  | zero => cases hrun
  | succ fuel ih =>
      simp only [whileFuel_succ] at hrun
      cases hc : cond s with
      | false =>
          simp only [hc, Bool.false_eq_true, ite_false, Option.some.injEq] at hrun
          exact ⟨hrun ▸ hs, hrun ▸ hc⟩
      | true =>
          simp only [hc, ite_true] at hrun
          cases hb : body s with
          | none => simp only [hb, Option.bind_none] at hrun; cases hrun
          | some t =>
              simp only [hb, Option.bind_some] at hrun
              exact ih (hpres s t hs hc hb) hrun

private theorem whileFuel_inv_aux {σ : Type u} (cond : σ → Bool) (body : σ → Option σ)
    (Inv : σ → Prop) (m : σ → Nat)
    (hstep : ∀ t, Inv t → cond t = true → ∃ t', body t = some t' ∧ Inv t' ∧ m t' < m t) :
    ∀ k s, m s ≤ k → Inv s →
      ∃ s', whileFuel cond body (k + 1) s = some s' ∧ Inv s' ∧ cond s' = false := by
  intro k
  induction k with
  | zero =>
      intro s hm hs
      cases hc : cond s with
      | false => exact ⟨s, whileFuel_succ_false hc, hs, hc⟩
      | true => obtain ⟨_, _, _, hlt⟩ := hstep s hs hc; omega
  | succ k ih =>
      intro s hm hs
      cases hc : cond s with
      | false => exact ⟨s, whileFuel_succ_false hc, hs, hc⟩
      | true =>
          obtain ⟨t', hbody, ht', hlt⟩ := hstep s hs hc
          obtain ⟨s', hrun, hs', hcf⟩ := ih t' (by omega) ht'
          exact ⟨s', by rw [whileFuel_succ_true hc, hbody, Option.bind_some]; exact hrun, hs', hcf⟩

/-- Total-termination invariant rule for `whileFuel` with decreasing measure `m`. -/
theorem whileFuel_inv {σ : Type u} (cond : σ → Bool) (body : σ → Option σ)
    (Inv : σ → Prop) (m : σ → Nat)
    (hstep : ∀ t, Inv t → cond t = true → ∃ t', body t = some t' ∧ Inv t' ∧ m t' < m t)
    {s : σ} (hs : Inv s) :
    ∃ s', whileFuel cond body (m s + 1) s = some s' ∧ Inv s' ∧ cond s' = false :=
  whileFuel_inv_aux cond body Inv m hstep (m s) s (Nat.le_refl _) hs

/-- Invariant termination rule for `whileFuel` at any `fuel ≥ m s + 1`. -/
theorem whileFuel_inv_ge {σ : Type u} (cond : σ → Bool) (body : σ → Option σ)
    (Inv : σ → Prop) (m : σ → Nat)
    (hstep : ∀ t, Inv t → cond t = true → ∃ t', body t = some t' ∧ Inv t' ∧ m t' < m t)
    {s : σ} (hs : Inv s) {fuel : Nat} (hfuel : m s + 1 ≤ fuel) :
    ∃ s', whileFuel cond body fuel s = some s' ∧ Inv s' ∧ cond s' = false := by
  obtain ⟨s', hrun, hs', hcf⟩ := whileFuel_inv cond body Inv m hstep hs
  exact ⟨s', whileFuel_mono hrun hfuel, hs', hcf⟩

theorem whilePure_mono {σ : Type u} {cond : σ → Bool} {body : σ → σ}
    {f f' : Nat} {s s' : σ}
    (h : whilePure cond body f s = some s') (hle : f ≤ f') :
    whilePure cond body f' s = some s' := by
  rw [whilePure_eq_whileFuel] at h ⊢
  exact whileFuel_mono h hle

theorem whilePure_inv {σ : Type u} (cond : σ → Bool) (body : σ → σ)
    (Inv : σ → Prop) (m : σ → Nat)
    (hstep : ∀ t, Inv t → cond t = true → Inv (body t) ∧ m (body t) < m t)
    {s : σ} (hs : Inv s) :
    ∃ s', whilePure cond body (m s + 1) s = some s' ∧ Inv s' ∧ cond s' = false := by
  have h := whileFuel_inv cond (fun t => some (body t)) Inv m
    (fun t ht hc => let ⟨h1, h2⟩ := hstep t ht hc; ⟨body t, rfl, h1, h2⟩) hs
  simpa only [← whilePure_eq_whileFuel] using h

theorem whilePure_inv_ge {σ : Type u} (cond : σ → Bool) (body : σ → σ)
    (Inv : σ → Prop) (m : σ → Nat)
    (hstep : ∀ t, Inv t → cond t = true → Inv (body t) ∧ m (body t) < m t)
    {s : σ} (hs : Inv s) {fuel : Nat} (hfuel : m s + 1 ≤ fuel) :
    ∃ s', whilePure cond body fuel s = some s' ∧ Inv s' ∧ cond s' = false := by
  obtain ⟨s', hrun, hs', hcf⟩ := whilePure_inv cond body Inv m hstep hs
  exact ⟨s', whilePure_mono hrun hfuel, hs', hcf⟩

/-! ## Congruence & Relational Simulation -/

/-- Pointwise congruence between two `whileFuel` loops under a preserved invariant `Inv`. -/
theorem whileFuel_congr {σ : Type u} (cond₁ cond₂ : σ → Bool)
    (body₁ body₂ : σ → Option σ) (Inv : σ → Prop)
    (hcond : ∀ t, Inv t → cond₁ t = cond₂ t)
    (hbody : ∀ t, Inv t → cond₁ t = true → body₁ t = body₂ t)
    (hpres : ∀ t t', Inv t → cond₁ t = true → body₁ t = some t' → Inv t')
    (fuel : Nat) {s : σ} (hs : Inv s) :
    whileFuel cond₁ body₁ fuel s = whileFuel cond₂ body₂ fuel s := by
  induction fuel generalizing s with
  | zero => rfl
  | succ fuel ih =>
      simp only [whileFuel_succ]
      rw [← hcond s hs]
      cases hc : cond₁ s with
      | false => simp only [Bool.false_eq_true, ite_false]
      | true =>
          simp only [ite_true]
          rw [← hbody s hs hc]
          cases hb : body₁ s with
          | none => rfl
          | some t => simp only [Option.bind_some]; exact ih (hpres s t hs hc hb)

/-- Lockstep relational simulation between two `whileFuel` loops at identical fuel. -/
theorem whileFuel_sim_lockstep {σ₁ : Type u} {σ₂ : Type v}
    (cond₁ : σ₁ → Bool) (body₁ : σ₁ → Option σ₁)
    (cond₂ : σ₂ → Bool) (body₂ : σ₂ → Option σ₂)
    (R : σ₁ → σ₂ → Prop)
    (hcond : ∀ s₁ s₂, R s₁ s₂ → cond₁ s₁ = cond₂ s₂)
    (hstep : ∀ s₁ s₂ s₁', R s₁ s₂ → cond₁ s₁ = true → body₁ s₁ = some s₁' →
      ∃ s₂', body₂ s₂ = some s₂' ∧ R s₁' s₂')
    {fuel : Nat} {s₁ s₁' : σ₁} {s₂ : σ₂}
    (hR : R s₁ s₂) (hrun : whileFuel cond₁ body₁ fuel s₁ = some s₁') :
    ∃ s₂', whileFuel cond₂ body₂ fuel s₂ = some s₂' ∧ R s₁' s₂' ∧ cond₁ s₁' = false := by
  induction fuel generalizing s₁ s₂ with
  | zero => cases hrun
  | succ fuel ih =>
      simp only [whileFuel_succ] at hrun ⊢
      have hcEq := hcond s₁ s₂ hR
      cases hc₁ : cond₁ s₁ with
      | false =>
          have hc₂ : cond₂ s₂ = false := hcEq.symm.trans hc₁
          simp only [hc₁, Bool.false_eq_true, ite_false, Option.some.injEq] at hrun
          subst hrun
          exact ⟨s₂, by simp only [hc₂, Bool.false_eq_true, ite_false], hR, hc₁⟩
      | true =>
          have hc₂ : cond₂ s₂ = true := hcEq.symm.trans hc₁
          simp only [hc₁, ite_true] at hrun
          simp only [hc₂, ite_true]
          cases hb₁ : body₁ s₁ with
          | none => simp only [hb₁, Option.bind_none] at hrun; cases hrun
          | some t₁ =>
              simp only [hb₁, Option.bind_some] at hrun
              obtain ⟨t₂, hb₂, hRt⟩ := hstep s₁ s₂ t₁ hR hc₁ hb₁
              rw [hb₂, Option.bind_some]
              exact ih hRt hrun

/-- Relational simulation between two `whileFuel` loops allowing extra fuel `fuel₁ ≤ fuel₂`. -/
theorem whileFuel_sim {σ₁ : Type u} {σ₂ : Type v}
    (cond₁ : σ₁ → Bool) (body₁ : σ₁ → Option σ₁)
    (cond₂ : σ₂ → Bool) (body₂ : σ₂ → Option σ₂)
    (R : σ₁ → σ₂ → Prop)
    (hcond : ∀ s₁ s₂, R s₁ s₂ → cond₁ s₁ = cond₂ s₂)
    (hstep : ∀ s₁ s₂ s₁', R s₁ s₂ → cond₁ s₁ = true → body₁ s₁ = some s₁' →
      ∃ s₂', body₂ s₂ = some s₂' ∧ R s₁' s₂')
    {fuel₁ fuel₂ : Nat} {s₁ s₁' : σ₁} {s₂ : σ₂}
    (hR : R s₁ s₂) (hrun : whileFuel cond₁ body₁ fuel₁ s₁ = some s₁')
    (hfuel : fuel₁ ≤ fuel₂) :
    ∃ s₂', whileFuel cond₂ body₂ fuel₂ s₂ = some s₂' ∧ R s₁' s₂' ∧ cond₁ s₁' = false := by
  obtain ⟨s₂', hrun₂, hR', hc'⟩ :=
    whileFuel_sim_lockstep cond₁ body₁ cond₂ body₂ R hcond hstep hR hrun
  exact ⟨s₂', whileFuel_mono hrun₂ hfuel, hR', hc'⟩

/-! ## Equivalence with Fuel-Indexed Recursive SCC Functions -/

/-- Connect any 1-fuel-per-iteration recursive function `f` to `whileFuel` composed with `exitK`. -/
theorem whileFuel_eq_of_rec {σ : Type u} {α : Type v}
    (f : Nat → σ → Option α)
    (cond : σ → Bool) (body : σ → Option σ) (exitK : σ → Option α)
    (h0 : ∀ s, f 0 s = none)
    (hsucc : ∀ fuel s, f (fuel + 1) s =
      if cond s then (body s).bind (f fuel) else exitK s)
    (fuel : Nat) (s : σ) :
    f fuel s = (whileFuel cond body fuel s).bind exitK := by
  induction fuel generalizing s with
  | zero => simp only [h0, whileFuel_zero, Option.bind_none]
  | succ fuel ih =>
      rw [hsucc, whileFuel_succ]
      cases cond s with
      | false => simp only [Bool.false_eq_true, ite_false, Option.bind_some]
      | true =>
          simp only [ite_true]
          cases body s with
          | none => rfl
          | some t => simp only [Option.bind_some]; exact ih t

private theorem whileFuel_eq_of_rec_k_aux {σ : Type u} {α : Type v}
    (f : Nat → σ → Option α)
    (cond : σ → Bool) (body : σ → Option σ) (exitK : σ → Option α)
    (k : Nat) (hsmall : ∀ r, r < k → ∀ s, f r s = none)
    (hstep : ∀ fuel s, f (fuel + k) s =
      if cond s then (body s).bind (f fuel) else exitK s) :
    ∀ iters r, r < k → ∀ s,
      f (iters * k + r) s = (whileFuel cond body iters s).bind exitK := by
  intro iters
  induction iters with
  | zero =>
      intro r hr s
      simp only [Nat.zero_mul, Nat.zero_add, hsmall r hr s, whileFuel_zero, Option.bind_none]
  | succ iters ih =>
      intro r hr s
      have hmul : (iters + 1) * k + r = (iters * k + r) + k := by
        rw [Nat.add_mul, Nat.one_mul, Nat.add_right_comm]
      rw [hmul, hstep, whileFuel_succ]
      cases cond s with
      | false => simp only [Bool.false_eq_true, ite_false, Option.bind_some]
      | true =>
          simp only [ite_true]
          cases body s with
          | none => rfl
          | some t => simp only [Option.bind_some]; exact ih r hr t

/-- Connect any `k`-fuel-per-iteration recursive SCC function `f` (`k > 0`) to `whileFuel`. -/
theorem whileFuel_eq_of_rec_k {σ : Type u} {α : Type v}
    (f : Nat → σ → Option α)
    (cond : σ → Bool) (body : σ → Option σ) (exitK : σ → Option α)
    (k : Nat) (hk : 0 < k)
    (hsmall : ∀ r, r < k → ∀ s, f r s = none)
    (hstep : ∀ fuel s, f (fuel + k) s =
      if cond s then (body s).bind (f fuel) else exitK s)
    (fuel : Nat) (s : σ) :
    f fuel s = (whileFuel cond body (fuel / k) s).bind exitK := by
  have hdiv : (fuel / k) * k + fuel % k = fuel := by
    rw [Nat.mul_comm]; exact Nat.div_add_mod fuel k
  have h := whileFuel_eq_of_rec_k_aux f cond body exitK k hsmall hstep
    (fuel / k) (fuel % k) (Nat.mod_lt fuel hk) s
  rwa [hdiv] at h

/-- Variant of `whileFuel_eq_of_rec_k` for SCC loops whose exit continuation consumes up to
    `exitFuel` additional fuel steps; does not require characterizing `f` below `k + exitFuel`. -/
theorem whileFuel_eq_of_rec_k_some {σ : Type u} {α : Type v}
    (f : Nat → σ → Option α)
    (cond : σ → Bool) (body : σ → Option σ) (exitK : σ → Option α)
    (k exitFuel : Nat)
    (hstep : ∀ fuel s, exitFuel ≤ fuel →
      f (fuel + k) s = if cond s then (body s).bind (f fuel) else exitK s)
    {iters fuel : Nat} {s s' : σ}
    (hrun : whileFuel cond body iters s = some s')
    (hfuel : iters * k + exitFuel ≤ fuel) :
    f fuel s = exitK s' := by
  induction iters generalizing fuel s with
  | zero => cases hrun
  | succ iters ih =>
      have hmul : (iters + 1) * k = iters * k + k := by rw [Nat.add_mul, Nat.one_mul]
      have hsub : fuel - k + k = fuel := Nat.sub_add_cancel (by omega)
      rw [← hsub, hstep (fuel - k) s (by omega)]
      simp only [whileFuel_succ] at hrun
      cases hc : cond s with
      | false =>
          simp only [hc, Bool.false_eq_true, ite_false, Option.some.injEq] at hrun ⊢
          subst hrun; rfl
      | true =>
          simp only [hc, ite_true] at hrun ⊢
          cases hb : body s with
          | none => simp only [hb, Option.bind_none] at hrun; cases hrun
          | some t =>
              simp only [hb, Option.bind_some] at hrun ⊢
              exact ih hrun (by omega)

/-! ## Indexed `forRange` & `forRangePure` Theorems -/

theorem forRange_inv {σ : Type u} (n : Nat) (body : Nat → σ → Option σ)
    (Inv : Nat → σ → Prop)
    (hstep : ∀ i s, i < n → Inv i s → ∃ s', body i s = some s' ∧ Inv (i + 1) s')
    {s₀ : σ} (h0 : Inv 0 s₀) :
    ∃ s', forRange n body s₀ = some s' ∧ Inv n s' := by
  induction n with
  | zero => exact ⟨s₀, rfl, h0⟩
  | succ n ih =>
      obtain ⟨s, hrun, hs⟩ := ih (fun i s hi => hstep i s (Nat.lt_succ_of_lt hi))
      obtain ⟨s', hbody, hs'⟩ := hstep n s (Nat.lt_succ_self n) hs
      exact ⟨s', by simp only [forRange_succ, hrun, Option.bind_some, hbody], hs'⟩

theorem forRangePure_inv {σ : Type u} (n : Nat) (body : Nat → σ → σ)
    (Inv : Nat → σ → Prop)
    (hstep : ∀ i s, i < n → Inv i s → Inv (i + 1) (body i s))
    {s₀ : σ} (h0 : Inv 0 s₀) :
    Inv n (forRangePure n body s₀) := by
  induction n with
  | zero => exact h0
  | succ n ih =>
      exact hstep n (forRangePure n body s₀) (Nat.lt_succ_self n)
        (ih (fun i s hi => hstep i s (Nat.lt_succ_of_lt hi)))

theorem forRange_congr {σ : Type u} (n : Nat) (body₁ body₂ : Nat → σ → Option σ)
    (Inv : Nat → σ → Prop)
    (hbody : ∀ i s, i < n → Inv i s → body₁ i s = body₂ i s)
    (hpres : ∀ i s s', i < n → Inv i s → body₁ i s = some s' → Inv (i + 1) s')
    {s₀ : σ} (h0 : Inv 0 s₀) :
    forRange n body₁ s₀ = forRange n body₂ s₀ := by
  have aux : ∀ m, m ≤ n →
      forRange m body₁ s₀ = forRange m body₂ s₀ ∧
      ∀ s, forRange m body₁ s₀ = some s → Inv m s := by
    intro m
    induction m with
    | zero =>
        intro _
        exact ⟨rfl, fun s hs => by simp only [forRange_zero, Option.some.injEq] at hs; exact hs ▸ h0⟩
    | succ m ih =>
        intro hle
        obtain ⟨heq, hinv⟩ := ih (Nat.le_of_succ_le hle)
        refine ⟨?_, ?_⟩
        · simp only [forRange_succ, ← heq]
          cases hr : forRange m body₁ s₀ with
          | none => rfl
          | some s => simp only [Option.bind_some]; exact hbody m s hle (hinv s hr)
        · intro s' hs'
          simp only [forRange_succ] at hs'
          cases hr : forRange m body₁ s₀ with
          | none => simp only [hr, Option.bind_none] at hs'; cases hs'
          | some s =>
              simp only [hr, Option.bind_some] at hs'
              exact hpres m s s' hle (hinv s hr) hs'
  exact (aux n (Nat.le_refl n)).1

theorem forRangePure_congr {σ : Type u} (n : Nat) (body₁ body₂ : Nat → σ → σ)
    (Inv : Nat → σ → Prop)
    (hbody : ∀ i s, i < n → Inv i s → body₁ i s = body₂ i s)
    (hpres : ∀ i s, i < n → Inv i s → Inv (i + 1) (body₁ i s))
    {s₀ : σ} (h0 : Inv 0 s₀) :
    forRangePure n body₁ s₀ = forRangePure n body₂ s₀ := by
  have h := forRange_congr n (fun i s => some (body₁ i s)) (fun i s => some (body₂ i s)) Inv
    (fun i s hi hinv => congrArg some (hbody i s hi hinv))
    (fun i s s' hi hinv hs' => by
      simp only [Option.some.injEq] at hs'; subst hs'; exact hpres i s hi hinv)
    h0
  simp only [forRangePure_eq_forRange, Option.some.injEq] at h
  exact h

theorem forRange_shift {σ : Type u} (i : Nat) (body : Nat → σ → Option σ) :
    ∀ m s, forRange (m + 1) (fun k t => body (i + k) t) s =
      (body i s).bind (forRange m (fun k t => body (i + 1 + k) t)) := by
  intro m
  induction m with
  | zero =>
      intro s
      simp only [forRange_succ, forRange_zero, Nat.add_zero, Option.bind_some]
      cases body i s <;> rfl
  | succ m ih =>
      intro s
      rw [forRange_succ (m + 1), ih s, Option.bind_assoc]
      have hidx : i + (m + 1) = i + 1 + m := by omega
      simp only [hidx]
      rfl

theorem forRange_succ_front {σ : Type u} (n : Nat) (body : Nat → σ → Option σ) (s : σ) :
    forRange (n + 1) body s = (body 0 s).bind (forRange n (fun k t => body (k + 1) t)) := by
  have h := forRange_shift 0 body n s
  simpa only [Nat.zero_add, Nat.add_comm 1] using h

private theorem forRange_eq_whileFuel_aux {σ : Type u} (n : Nat) (body : Nat → σ → Option σ) :
    ∀ rem i s fuel, i + rem = n → rem + 1 ≤ fuel →
      whileFuel (fun p : Nat × σ => decide (p.1 < n))
        (fun p => (body p.1 p.2).map (fun s' => (p.1 + 1, s')))
        fuel (i, s) =
      (forRange rem (fun k t => body (i + k) t) s).map (fun s' => (n, s')) := by
  intro rem
  induction rem with
  | zero =>
      intro i s fuel hi hfuel
      cases fuel with
      | zero => omega
      | succ fuel =>
          have hni : i = n := by omega
          subst hni
          have hc : decide (i < i) = false := by simp
          rw [whileFuel_succ, hc]
          simp only [Bool.false_eq_true, ite_false, forRange_zero, Option.map_some]
  | succ rem ih =>
      intro i s fuel hi hfuel
      cases fuel with
      | zero => omega
      | succ fuel =>
          have hc : decide (i < n) = true := by simp; omega
          rw [whileFuel_succ, hc]
          simp only [ite_true]
          rw [forRange_shift]
          cases hb : body i s with
          | none => rfl
          | some s' =>
              simp only [Option.map_some, Option.bind_some]
              exact ih (i + 1) s' fuel (by omega) (by omega)

/-- Connect a counted `whileFuel` over `(i, s)` with guard `i < n` directly to `forRange n`. -/
theorem forRange_eq_whileFuel {σ : Type u} (n : Nat) (body : Nat → σ → Option σ)
    (s : σ) {fuel : Nat} (hfuel : n + 1 ≤ fuel) :
    whileFuel (fun p : Nat × σ => decide (p.1 < n))
      (fun p => (body p.1 p.2).map (fun s' => (p.1 + 1, s')))
      fuel (0, s) =
    (forRange n body s).map (fun s' => (n, s')) := by
  have h := forRange_eq_whileFuel_aux n body n 0 s fuel (Nat.zero_add n) hfuel
  simpa only [Nat.zero_add] using h

/-- Pure specialization of `forRange_eq_whileFuel` connecting `whilePure` to `forRangePure`. -/
theorem forRangePure_eq_whilePure {σ : Type u} (n : Nat) (body : Nat → σ → σ)
    (s : σ) {fuel : Nat} (hfuel : n + 1 ≤ fuel) :
    whilePure (fun p : Nat × σ => decide (p.1 < n))
      (fun p => (p.1 + 1, body p.1 p.2))
      fuel (0, s) =
    some (n, forRangePure n body s) := by
  rw [whilePure_eq_whileFuel]
  have h := forRange_eq_whileFuel n (fun i t => some (body i t)) s hfuel
  simpa only [Option.map_some, forRangePure_eq_forRange] using h

/-! ## General Multi-Exit Loop-Step Combinators (`LoopStep`, `whileStepFuel`, `whileStepPure`) -/

/-- Outcome of one structured loop iteration: either continue with updated loop-carried state
    `s : σ` (`continue` / back-edge), or exit the loop with result `r : ρ` (`break` / `return`).
    Supports multi-exit loops, `break`/`continue`, and nested structured loops. -/
inductive LoopStep (σ : Type u) (ρ : Type v) : Type (max u v) where
  | cont (s : σ)
  | done (r : ρ)
  deriving Repr, DecidableEq

/-- General fuel-bounded structured loop whose fallible iteration `step` returns `.cont s'` to
    continue or `.done r` to exit with `r`. Returns `none` if `fuel` reaches `0` or `step`
    returns `none`. -/
@[expose] def whileStepFuel {σ : Type u} {ρ : Type v}
    (step : σ → Option (LoopStep σ ρ)) : Nat → σ → Option ρ
  | 0, _ => none
  | fuel + 1, s =>
      (step s).bind fun
        | .cont s' => whileStepFuel step fuel s'
        | .done r => some r

/-- Total-step specialization of `whileStepFuel`. -/
@[expose] def whileStepPure {σ : Type u} {ρ : Type v}
    (step : σ → LoopStep σ ρ) : Nat → σ → Option ρ
  | 0, _ => none
  | fuel + 1, s =>
      match step s with
      | .cont s' => whileStepPure step fuel s'
      | .done r => some r

theorem whileStepFuel_zero {σ : Type u} {ρ : Type v}
    (step : σ → Option (LoopStep σ ρ)) (s : σ) :
    whileStepFuel step 0 s = none := rfl

theorem whileStepFuel_succ {σ : Type u} {ρ : Type v}
    (step : σ → Option (LoopStep σ ρ)) (fuel : Nat) (s : σ) :
    whileStepFuel step (fuel + 1) s =
      (step s).bind (fun
        | .cont s' => whileStepFuel step fuel s'
        | .done r => some r) := rfl

theorem whileStepPure_zero {σ : Type u} {ρ : Type v}
    (step : σ → LoopStep σ ρ) (s : σ) :
    whileStepPure step 0 s = none := rfl

theorem whileStepPure_succ {σ : Type u} {ρ : Type v}
    (step : σ → LoopStep σ ρ) (fuel : Nat) (s : σ) :
    whileStepPure step (fuel + 1) s =
      match step s with
      | .cont s' => whileStepPure step fuel s'
      | .done r => some r := rfl

theorem whileStepPure_eq_whileStepFuel {σ : Type u} {ρ : Type v}
    (step : σ → LoopStep σ ρ) (fuel : Nat) (s : σ) :
    whileStepPure step fuel s = whileStepFuel (fun t => some (step t)) fuel s := by
  induction fuel generalizing s with
  | zero => rfl
  | succ fuel ih =>
      simp only [whileStepPure_succ, whileStepFuel_succ, Option.bind_some]
      cases step s with
      | cont s' => exact ih s'
      | done r => rfl

/-- Monotonicity of `whileStepFuel` in its `fuel` bound. -/
theorem whileStepFuel_mono {σ : Type u} {ρ : Type v}
    {step : σ → Option (LoopStep σ ρ)} {fuel fuel' : Nat} {s : σ} {r : ρ}
    (h : whileStepFuel step fuel s = some r) (hle : fuel ≤ fuel') :
    whileStepFuel step fuel' s = some r := by
  induction fuel generalizing fuel' s with
  | zero => cases h
  | succ fuel ih =>
      cases fuel' with
      | zero => exact absurd hle (Nat.not_succ_le_zero fuel)
      | succ fuel' =>
          simp only [whileStepFuel_succ] at h ⊢
          cases hs : step s with
          | none => simp only [hs, Option.bind_none] at h; cases h
          | some ls =>
              cases ls with
              | done r' => simpa only [hs, Option.bind_some] using h
              | cont s' =>
                  simp only [hs, Option.bind_some] at h ⊢
                  exact ih h (Nat.le_of_succ_le_succ hle)

theorem whileStepPure_mono {σ : Type u} {ρ : Type v}
    {step : σ → LoopStep σ ρ} {fuel fuel' : Nat} {s : σ} {r : ρ}
    (h : whileStepPure step fuel s = some r) (hle : fuel ≤ fuel') :
    whileStepPure step fuel' s = some r := by
  rw [whileStepPure_eq_whileStepFuel] at h ⊢
  exact whileStepFuel_mono h hle

/-- Pointwise congruence between two `whileStepFuel` loops on invariant-satisfying states. -/
theorem whileStepFuel_congr {σ : Type u} {ρ : Type v}
    (step₁ step₂ : σ → Option (LoopStep σ ρ)) (Inv : σ → Prop)
    (hstep : ∀ t, Inv t → step₁ t = step₂ t)
    (hpres : ∀ t t', Inv t → step₁ t = some (.cont t') → Inv t')
    (fuel : Nat) {s : σ} (hs : Inv s) :
    whileStepFuel step₁ fuel s = whileStepFuel step₂ fuel s := by
  induction fuel generalizing s with
  | zero => rfl
  | succ fuel ih =>
      simp only [whileStepFuel_succ]
      rw [← hstep s hs]
      cases h1 : step₁ s with
      | none => rfl
      | some ls =>
          cases ls with
          | done r => rfl
          | cont s' =>
              simp only [Option.bind_some]
              exact ih (hpres s s' hs h1)

/-- Partial-correctness invariant rule for `whileStepFuel`: any terminating run from an
    invariant-satisfying state establishes `Post`. -/
theorem whileStepFuel_inv_post {σ : Type u} {ρ : Type v}
    (step : σ → Option (LoopStep σ ρ)) (Inv : σ → Prop) (Post : ρ → Prop)
    (hcont : ∀ t t', Inv t → step t = some (.cont t') → Inv t')
    (hdone : ∀ t r, Inv t → step t = some (.done r) → Post r)
    {fuel : Nat} {s : σ} {r : ρ}
    (hs : Inv s) (hrun : whileStepFuel step fuel s = some r) :
    Post r := by
  induction fuel generalizing s with
  | zero => cases hrun
  | succ fuel ih =>
      simp only [whileStepFuel_succ] at hrun
      cases hst : step s with
      | none => simp only [hst, Option.bind_none] at hrun; cases hrun
      | some ls =>
          cases ls with
          | done r' =>
              simp only [hst, Option.bind_some, Option.some.injEq] at hrun
              subst hrun
              exact hdone s r' hs hst
          | cont s' =>
              simp only [hst, Option.bind_some] at hrun
              exact ih (hcont s s' hs hst) hrun

/-- Total-termination invariant + decreasing measure rule for `whileStepFuel`:
    whenever `fuel > meas s` and every `Inv`-satisfying state either steps to `.cont s'` with
    `Inv s' ∧ meas s' < meas s` or exits with `.done r` satisfying `Post r`, the loop terminates
    with `Post r`. -/
theorem whileStepFuel_inv {σ : Type u} {ρ : Type v}
    (step : σ → Option (LoopStep σ ρ))
    (Inv : σ → Prop) (meas : σ → Nat) (Post : ρ → Prop)
    (hstep : ∀ t, Inv t →
      (∃ t', step t = some (.cont t') ∧ Inv t' ∧ meas t' < meas t) ∨
      (∃ r, step t = some (.done r) ∧ Post r))
    {s : σ} (hs : Inv s) {fuel : Nat} (hfuel : meas s < fuel) :
    ∃ r, whileStepFuel step fuel s = some r ∧ Post r := by
  induction fuel generalizing s with
  | zero => omega
  | succ fuel ih =>
      rcases hstep s hs with ⟨s', hst, hs', hlt⟩ | ⟨r, hst, hpost⟩
      · obtain ⟨r, hrun, hpost⟩ := ih hs' (by omega)
        exact ⟨r, by rw [whileStepFuel_succ, hst, Option.bind_some]; exact hrun, hpost⟩
      · exact ⟨r, by rw [whileStepFuel_succ, hst, Option.bind_some], hpost⟩

/-- Total-termination invariant + decreasing measure rule for `whileStepPure`. -/
theorem whileStepPure_inv {σ : Type u} {ρ : Type v}
    (step : σ → LoopStep σ ρ)
    (Inv : σ → Prop) (meas : σ → Nat) (Post : ρ → Prop)
    (hstep : ∀ t, Inv t →
      (∃ t', step t = .cont t' ∧ Inv t' ∧ meas t' < meas t) ∨
      (∃ r, step t = .done r ∧ Post r))
    {s : σ} (hs : Inv s) {fuel : Nat} (hfuel : meas s < fuel) :
    ∃ r, whileStepPure step fuel s = some r ∧ Post r := by
  have h := whileStepFuel_inv (fun t => some (step t)) Inv meas Post
    (fun t ht => by
      rcases hstep t ht with ⟨t', hst, ht', hlt⟩ | ⟨r, hst, hpost⟩
      · exact Or.inl ⟨t', congrArg some hst, ht', hlt⟩
      · exact Or.inr ⟨r, congrArg some hst, hpost⟩)
    hs hfuel
  simpa only [← whileStepPure_eq_whileStepFuel] using h

/-- Bridge any 1-fuel-per-iteration recursive function `f` satisfying the `LoopStep` step equation
    directly to `whileStepFuel step`. -/
theorem whileStepFuel_eq_of_rec {σ : Type u} {ρ : Type v}
    (f : Nat → σ → Option ρ)
    (step : σ → Option (LoopStep σ ρ))
    (h0 : ∀ s, f 0 s = none)
    (hsucc : ∀ fuel s, f (fuel + 1) s =
      (step s).bind (fun
        | .cont s' => f fuel s'
        | .done r => some r))
    (fuel : Nat) (s : σ) :
    f fuel s = whileStepFuel step fuel s := by
  induction fuel generalizing s with
  | zero => exact h0 s
  | succ fuel ih =>
      rw [hsucc, whileStepFuel_succ]
      cases step s with
      | none => rfl
      | some ls =>
          cases ls with
          | done r => rfl
          | cont s' => simp only [Option.bind_some]; exact ih s'

private theorem whileStepFuel_eq_of_rec_k_aux {σ : Type u} {ρ : Type v}
    (f : Nat → σ → Option ρ)
    (step : σ → Option (LoopStep σ ρ))
    (k : Nat)
    (hsmall : ∀ r, r < k → ∀ s, f r s = none)
    (hstep : ∀ fuel s, f (fuel + k) s =
      (step s).bind (fun
        | .cont s' => f fuel s'
        | .done r => some r)) :
    ∀ iters r, r < k → ∀ s, f (iters * k + r) s = whileStepFuel step iters s := by
  intro iters
  induction iters with
  | zero =>
      intro r hr s
      simp only [Nat.zero_mul, Nat.zero_add, whileStepFuel_zero]
      exact hsmall r hr s
  | succ iters ih =>
      intro r hr s
      have hmul : (iters + 1) * k + r = (iters * k + r) + k := by
        rw [Nat.add_mul, Nat.one_mul, Nat.add_right_comm]
      rw [hmul, hstep, whileStepFuel_succ]
      cases step s with
      | none => rfl
      | some ls =>
          cases ls with
          | done rv => rfl
          | cont s' => simp only [Option.bind_some]; exact ih r hr s'

/-- Connect any `k`-fuel-per-iteration recursive SCC function `f` (`k > 0`) to `whileStepFuel`. -/
theorem whileStepFuel_eq_of_rec_k {σ : Type u} {ρ : Type v}
    (f : Nat → σ → Option ρ)
    (step : σ → Option (LoopStep σ ρ))
    (k : Nat) (hk : 0 < k)
    (hsmall : ∀ r, r < k → ∀ s, f r s = none)
    (hstep : ∀ fuel s, f (fuel + k) s =
      (step s).bind (fun
        | .cont s' => f fuel s'
        | .done r => some r))
    (fuel : Nat) (s : σ) :
    f fuel s = whileStepFuel step (fuel / k) s := by
  have hdiv : (fuel / k) * k + fuel % k = fuel := by
    rw [Nat.mul_comm]; exact Nat.div_add_mod fuel k
  have h := whileStepFuel_eq_of_rec_k_aux f step k hsmall hstep
    (fuel / k) (fuel % k) (Nat.mod_lt fuel hk) s
  rwa [hdiv] at h

/-- Connect any multi-block SCC function `f` whose structured iterations consume at most `k`
    flat-CFG fuel steps (plus up to `exitFuel` on exit) to a terminating `whileStepFuel` run. -/
theorem whileStepFuel_eq_of_rec_le_k {σ : Type u} {ρ : Type v}
    (f : Nat → σ → Option ρ)
    (step : σ → Option (LoopStep σ ρ))
    (k exitFuel : Nat)
    (hstep : ∀ fuel s, k + exitFuel ≤ fuel →
      (∀ s', step s = some (.cont s') → ∃ fuel', fuel - k ≤ fuel' ∧ f fuel s = f fuel' s') ∧
      (∀ r, step s = some (.done r) → f fuel s = some r))
    {iters fuel : Nat} {s : σ} {r : ρ}
    (hrun : whileStepFuel step iters s = some r)
    (hfuel : iters * k + exitFuel ≤ fuel) :
    f fuel s = some r := by
  induction iters generalizing fuel s with
  | zero => cases hrun
  | succ iters ih =>
      have hmul : (iters + 1) * k = iters * k + k := by rw [Nat.add_mul, Nat.one_mul]
      obtain ⟨hcont, hdone⟩ := hstep fuel s (by omega)
      simp only [whileStepFuel_succ] at hrun
      cases hst : step s with
      | none => simp only [hst, Option.bind_none] at hrun; cases hrun
      | some ls =>
          cases ls with
          | done r' =>
              simp only [hst, Option.bind_some, Option.some.injEq] at hrun
              subst hrun
              exact hdone r' hst
          | cont s' =>
              simp only [hst, Option.bind_some] at hrun
              obtain ⟨fuel', hge, heq⟩ := hcont s' hst
              rw [heq]
              exact ih hrun (by omega)

/-- Variant of `whileStepFuel_eq_of_rec_k` for SCC loops whose exit path consumes up to `exitFuel`
    additional fuel steps; does not require characterizing `f` below `k + exitFuel`. -/
theorem whileStepFuel_eq_of_rec_k_some {σ : Type u} {ρ : Type v}
    (f : Nat → σ → Option ρ)
    (step : σ → Option (LoopStep σ ρ))
    (k exitFuel : Nat)
    (hstep : ∀ fuel s, exitFuel ≤ fuel →
      f (fuel + k) s =
        (step s).bind (fun
          | .cont s' => f fuel s'
          | .done r => some r))
    {iters fuel : Nat} {s : σ} {r : ρ}
    (hrun : whileStepFuel step iters s = some r)
    (hfuel : iters * k + exitFuel ≤ fuel) :
    f fuel s = some r := by
  refine whileStepFuel_eq_of_rec_le_k f step k exitFuel ?_ hrun hfuel
  intro fuel' s' hge
  have hsub : fuel' - k + k = fuel' := Nat.sub_add_cancel (by omega)
  have heq := hstep (fuel' - k) s' (by omega)
  rw [hsub] at heq
  refine ⟨?_, ?_⟩
  · intro s'' hst
    refine ⟨fuel' - k, Nat.le_refl _, ?_⟩
    rw [heq, hst, Option.bind_some]
  · intro r' hst
    rw [heq, hst, Option.bind_some]

/-- Express `whileFuel cond body` directly as an instance of `whileStepFuel`. -/
theorem whileFuel_eq_whileStepFuel {σ : Type u} (cond : σ → Bool) (body : σ → Option σ)
    (fuel : Nat) (s : σ) :
    whileFuel cond body fuel s =
      whileStepFuel
        (fun t => if cond t then (body t).map LoopStep.cont else some (.done t))
        fuel s := by
  induction fuel generalizing s with
  | zero => rfl
  | succ fuel ih =>
      simp only [whileFuel_succ, whileStepFuel_succ]
      cases cond s with
      | false => simp only [Bool.false_eq_true, ite_false, Option.bind_some]
      | true =>
          simp only [ite_true]
          cases body s with
          | none => rfl
          | some s' =>
              simp only [Option.map_some, Option.bind_some]
              exact ih s'

end VDec.High
