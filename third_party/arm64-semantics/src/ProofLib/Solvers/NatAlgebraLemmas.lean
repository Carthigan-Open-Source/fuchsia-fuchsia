/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import Lean

/-!
# Reflective Semiring / Ring / Modular Polynomial & Euclidean `div`/`mod` Kernel (`ProofLib.Solvers.NatAlgebraLemmas`)

- **Layer / Role**: Untrusted pure arithmetic reflection & normalization kernel (`ProofLib:Proof`,
  zero Mathlib imports, zero extra axioms).
- **Purpose**:
  - Provides a zero-axiom reflective commutative semiring/ring normalizer for `Nat` (`NExpr` /
    `NModExpr` → `NPoly`) and `Int` (`IExpr` → `IPoly`), handling exact `Nat`/`Int` polynomial
    equalities and `Nat` modular polynomial equalities (`lhs % m = rhs % m` for symbolic or
    concrete `m`).
  - Provides curated Euclidean `div`/`mod`/shift/mask/power-of-two alignment lemmas used by
    `nat_divmod`.
-/

set_option autoImplicit false

/-- Curated Euclidean `div`/`mod`/shift/mask normalization simp set for `nat_divmod`. -/
register_simp_attr nat_divmod_norm

public section

namespace Carbon.Solvers

/-! ## 1. Sorted Monomials (`List Nat`) -/

/-- Lexicographic comparison on sorted variable-index lists. -/
@[expose] def cmpMon : List Nat → List Nat → Ordering
  | [], [] => .eq
  | [], _ :: _ => .lt
  | _ :: _, [] => .gt
  | x :: xs, y :: ys =>
    if x < y then .lt
    else if y < x then .gt
    else cmpMon xs ys

theorem eq_of_cmpMon_eq : ∀ {a b : List Nat}, cmpMon a b = .eq → a = b
  | [], [], _ => rfl
  | [], _ :: _, h => by simp [cmpMon] at h
  | _ :: _, [], h => by simp [cmpMon] at h
  | x :: xs, y :: ys, h => by
    simp only [cmpMon] at h
    split at h
    · cases h
    · split at h
      · cases h
      · have hxy : x = y := by omega
        subst hxy
        exact congrArg (x :: ·) (eq_of_cmpMon_eq h)

/-- Insert one variable into a sorted variable list (100% structural recursion for `rfl`). -/
@[expose] def insertVar (x : Nat) : List Nat → List Nat
  | [] => [x]
  | y :: ys => if x ≤ y then x :: y :: ys else y :: insertVar x ys

/-- Merge two sorted variable lists into a sorted variable list (100% structural recursion). -/
@[expose] def mergeMon : List Nat → List Nat → List Nat
  | [], ys => ys
  | x :: xs, ys => insertVar x (mergeMon xs ys)

/-! ## 2. `Nat` Reflective Commutative Semiring & Modular Polynomials -/

/-- Evaluate a variable-list monomial over `Nat`. -/
@[expose] def evalNMon (env : Nat → Nat) : List Nat → Nat
  | [] => 1
  | i :: ms => env i * evalNMon env ms

theorem evalNMon_insertVar (env : Nat → Nat) (x : Nat) :
    ∀ (ys : List Nat), evalNMon env (insertVar x ys) = env x * evalNMon env ys
  | [] => by simp [insertVar, evalNMon]
  | y :: ys => by
    simp only [insertVar]
    split
    · rfl
    · simp only [evalNMon]
      rw [evalNMon_insertVar env x ys, Nat.mul_left_comm]

theorem evalNMon_mergeMon (env : Nat → Nat) :
    ∀ (a b : List Nat), evalNMon env (mergeMon a b) = evalNMon env a * evalNMon env b
  | [], ys => by simp [mergeMon, evalNMon]
  | x :: xs, ys => by
    simp only [mergeMon, evalNMon]
    rw [evalNMon_insertVar, evalNMon_mergeMon env xs ys, Nat.mul_assoc]

/-- Canonical sorted list of `(monomial, nonzero coeff)` pairs over `Nat`. -/
abbrev NPoly := List (List Nat × Nat)

/-- Evaluate an `NPoly` over `Nat`. -/
@[expose] def evalNPoly (env : Nat → Nat) : NPoly → Nat
  | [] => 0
  | (m, c) :: rest => c * evalNMon env m + evalNPoly env rest

/-- Insert one `(m, c)` term into a sorted `NPoly` (100% structural recursion for `rfl`). -/
@[expose] def nPolyInsert (m : List Nat) (c : Nat) : NPoly → NPoly
  | [] => if c == 0 then [] else [(m, c)]
  | (m2, c2) :: q =>
    Ordering.casesOn (cmpMon m m2)
      (if c == 0 then (m2, c2) :: q else (m, c) :: (m2, c2) :: q)
      (let s := c + c2
       if s == 0 then q else (m, s) :: q)
      ((m2, c2) :: nPolyInsert m c q)

theorem evalNPoly_nPolyInsert (env : Nat → Nat) (m : List Nat) (c : Nat) :
    ∀ (q : NPoly), evalNPoly env (nPolyInsert m c q) = c * evalNMon env m + evalNPoly env q
  | [] => by
    simp only [nPolyInsert]
    by_cases hc : c = 0
    · subst hc; simp [evalNPoly]
    · have hbeq : (c == 0) = false := by
        cases h : (c == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) hc
      simp [hbeq, evalNPoly]
  | (m2, c2) :: q => by
    simp only [nPolyInsert]
    cases hcmp : cmpMon m m2 with
    | lt =>
      by_cases hc : c = 0
      · subst hc; simp [evalNPoly]
      · have hbeq : (c == 0) = false := by
          cases h : (c == 0)
          · rfl
          · exact absurd (beq_iff_eq.mp h) hc
        simp [hbeq, evalNPoly]
    | gt =>
      simp only [evalNPoly]
      rw [evalNPoly_nPolyInsert env m c q]
      omega
    | eq =>
      have hm : m = m2 := eq_of_cmpMon_eq hcmp
      subst hm
      by_cases hs : c + c2 = 0
      · have hc1 : c = 0 := by omega
        have hc2 : c2 = 0 := by omega
        subst hc1; subst hc2
        simp [evalNPoly]
      · have hbeq : (c + c2 == 0) = false := by
          cases h : (c + c2 == 0)
          · rfl
          · exact absurd (beq_iff_eq.mp h) hs
        simp only [hbeq, Bool.false_eq_true, ↓reduceIte, evalNPoly, Nat.add_mul]
        omega

/-- Add two sorted `NPoly`s (100% structural recursion for `rfl`). -/
@[expose] def nPolyAdd : NPoly → NPoly → NPoly
  | [], q => q
  | (m, c) :: p, q => nPolyInsert m c (nPolyAdd p q)

theorem evalNPoly_nPolyAdd (env : Nat → Nat) :
    ∀ (p q : NPoly), evalNPoly env (nPolyAdd p q) = evalNPoly env p + evalNPoly env q
  | [], q => by simp [nPolyAdd, evalNPoly]
  | (m, c) :: p, q => by
    simp only [nPolyAdd, evalNPoly]
    rw [evalNPoly_nPolyInsert, evalNPoly_nPolyAdd env p q]
    omega

/-- Multiply a single term `(m, c)` by an `NPoly`. -/
@[expose] def nPolyMulTerm (m : List Nat) (c : Nat) : NPoly → NPoly
  | [] => []
  | (m2, c2) :: rest =>
    let cc := c * c2
    if cc == 0 then nPolyMulTerm m c rest
    else nPolyAdd [(mergeMon m m2, cc)] (nPolyMulTerm m c rest)

theorem evalNPoly_nPolyMulTerm (env : Nat → Nat) (m : List Nat) (c : Nat) :
    ∀ (q : NPoly), evalNPoly env (nPolyMulTerm m c q) = c * evalNMon env m * evalNPoly env q
  | [] => by simp [nPolyMulTerm, evalNPoly]
  | (m2, c2) :: rest => by
    simp only [nPolyMulTerm]
    by_cases hcc : c * c2 = 0
    · have hbeq : (c * c2 == 0) = true := beq_iff_eq.mpr hcc
      simp only [hbeq, ↓reduceIte, evalNPoly, Nat.mul_add]
      rw [evalNPoly_nPolyMulTerm env m c rest]
      have hterm : c * evalNMon env m * (c2 * evalNMon env m2) = 0 := by
        have h1 : c * evalNMon env m * (c2 * evalNMon env m2) =
            (c * c2) * (evalNMon env m * evalNMon env m2) := by
          rw [Nat.mul_assoc, Nat.mul_left_comm (evalNMon env m) c2, ← Nat.mul_assoc]
        rw [h1, hcc, Nat.zero_mul]
      rw [hterm, Nat.zero_add]
    · have hbeq : (c * c2 == 0) = false := by
        cases h : (c * c2 == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) hcc
      simp only [hbeq, Bool.false_eq_true, ↓reduceIte]
      rw [evalNPoly_nPolyAdd, evalNPoly_nPolyMulTerm env m c rest]
      simp only [evalNPoly, Nat.add_zero, evalNMon_mergeMon, Nat.mul_add]
      have hterm : c * c2 * (evalNMon env m * evalNMon env m2) =
          c * evalNMon env m * (c2 * evalNMon env m2) := by
        rw [Nat.mul_assoc, Nat.mul_left_comm c2 (evalNMon env m), ← Nat.mul_assoc]
      rw [hterm]

/-- Multiply two `NPoly`s. -/
@[expose] def nPolyMul : NPoly → NPoly → NPoly
  | [], _ => []
  | (m, c) :: p, q => nPolyAdd (nPolyMulTerm m c q) (nPolyMul p q)

theorem evalNPoly_nPolyMul (env : Nat → Nat) :
    ∀ (p q : NPoly), evalNPoly env (nPolyMul p q) = evalNPoly env p * evalNPoly env q
  | [], _ => by simp [nPolyMul, evalNPoly]
  | (m, c) :: p, q => by
    simp only [nPolyMul, evalNPoly]
    rw [evalNPoly_nPolyAdd, evalNPoly_nPolyMulTerm, evalNPoly_nPolyMul env p q, Nat.add_mul]

/-- Binary exponentiation on `NPoly`. -/
@[expose] def nPolyPow (p : NPoly) : Nat → NPoly
  | 0 => [([], 1)]
  | k + 1 => nPolyMul p (nPolyPow p k)

theorem evalNPoly_nPolyPow (env : Nat → Nat) (p : NPoly) :
    ∀ (k : Nat), evalNPoly env (nPolyPow p k) = (evalNPoly env p) ^ k
  | 0 => by simp [nPolyPow, evalNPoly, evalNMon]
  | k + 1 => by
    simp only [nPolyPow]
    rw [evalNPoly_nPolyMul, evalNPoly_nPolyPow env p k, Nat.pow_succ, Nat.mul_comm]

/-- Reduce all coefficients of an `NPoly` modulo `m`. -/
@[expose] def nPolyMod (m : Nat) : NPoly → NPoly
  | [] => []
  | (mon, c) :: rest =>
    let cm := c % m
    if cm == 0 then nPolyMod m rest else (mon, cm) :: nPolyMod m rest

theorem evalNPoly_nPolyMod (m : Nat) (env : Nat → Nat) :
    ∀ (p : NPoly), evalNPoly env (nPolyMod m p) % m = evalNPoly env p % m
  | [] => rfl
  | (mon, c) :: rest => by
    simp only [nPolyMod]
    by_cases h0 : c % m = 0
    · have hbeq : (c % m == 0) = true := beq_iff_eq.mpr h0
      simp only [hbeq, ↓reduceIte, evalNPoly]
      rw [evalNPoly_nPolyMod m env rest, Nat.add_mod, Nat.mul_mod, h0, Nat.zero_mul,
          Nat.zero_mod, Nat.zero_add, Nat.mod_mod]
    · have hbeq : (c % m == 0) = false := by
        cases h : (c % m == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) h0
      simp only [hbeq, Bool.false_eq_true, ↓reduceIte, evalNPoly]
      rw [Nat.add_mod, evalNPoly_nPolyMod m env rest, Nat.mul_mod (c % m), Nat.mod_mod]
      conv => rhs; rw [Nat.add_mod, Nat.mul_mod c]

/-- Reflected `Nat` polynomial expression AST. -/
inductive NExpr where
  | const (c : Nat)
  | var (i : Nat)
  | add (a b : NExpr)
  | mul (a b : NExpr)
  | pow (a : NExpr) (k : Nat)

@[expose] def evalNExpr (env : Nat → Nat) : NExpr → Nat
  | .const c => c
  | .var i => env i
  | .add a b => evalNExpr env a + evalNExpr env b
  | .mul a b => evalNExpr env a * evalNExpr env b
  | .pow a k => (evalNExpr env a) ^ k

@[expose] def normNExpr : NExpr → NPoly
  | .const c => if c == 0 then [] else [([], c)]
  | .var i => [([i], 1)]
  | .add a b => nPolyAdd (normNExpr a) (normNExpr b)
  | .mul a b => nPolyMul (normNExpr a) (normNExpr b)
  | .pow a k => nPolyPow (normNExpr a) k

theorem evalNPoly_normNExpr (env : Nat → Nat) :
    ∀ (e : NExpr), evalNPoly env (normNExpr e) = evalNExpr env e
  | .const c => by
    by_cases hc : c = 0
    · subst hc; rfl
    · have hbeq : (c == 0) = false := by
        cases h : (c == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) hc
      simp [normNExpr, hbeq, evalNPoly, evalNMon, evalNExpr]
  | .var i => by simp [normNExpr, evalNPoly, evalNMon, evalNExpr]
  | .add a b => by
    simp only [normNExpr, evalNExpr]
    rw [evalNPoly_nPolyAdd, evalNPoly_normNExpr env a, evalNPoly_normNExpr env b]
  | .mul a b => by
    simp only [normNExpr, evalNExpr]
    rw [evalNPoly_nPolyMul, evalNPoly_normNExpr env a, evalNPoly_normNExpr env b]
  | .pow a k => by
    simp only [normNExpr, evalNExpr]
    rw [evalNPoly_nPolyPow, evalNPoly_normNExpr env a]

/-- Zero-axiom reflection theorem for exact `Nat` commutative semiring equalities. -/
theorem nat_ring_reflect (env : Nat → Nat) (e₁ e₂ : NExpr)
    (h : normNExpr e₁ = normNExpr e₂) :
    evalNExpr env e₁ = evalNExpr env e₂ := by
  rw [← evalNPoly_normNExpr env e₁, ← evalNPoly_normNExpr env e₂, h]

/-- Reflected modular `Nat` polynomial AST (`modZero` denotes the modulus `m`; `innerMod` denotes `% m`). -/
inductive NModExpr where
  | const (c : Nat)
  | var (i : Nat)
  | modZero
  | innerMod (a : NModExpr)
  | add (a b : NModExpr)
  | mul (a b : NModExpr)
  | pow (a : NModExpr) (k : Nat)

@[expose] def evalNModExpr (m : Nat) (env : Nat → Nat) : NModExpr → Nat
  | .const c => c
  | .var i => env i
  | .modZero => m
  | .innerMod a => evalNModExpr m env a % m
  | .add a b => evalNModExpr m env a + evalNModExpr m env b
  | .mul a b => evalNModExpr m env a * evalNModExpr m env b
  | .pow a k => (evalNModExpr m env a) ^ k

@[expose] def normNModExpr : NModExpr → NPoly
  | .const c => if c == 0 then [] else [([], c)]
  | .var i => [([i], 1)]
  | .modZero => []
  | .innerMod a => normNModExpr a
  | .add a b => nPolyAdd (normNModExpr a) (normNModExpr b)
  | .mul a b => nPolyMul (normNModExpr a) (normNModExpr b)
  | .pow a k => nPolyPow (normNModExpr a) k

private theorem nat_pow_mod_congr (a b m : Nat) (h : a % m = b % m) :
    ∀ k : Nat, a ^ k % m = b ^ k % m
  | 0 => rfl
  | k + 1 => by
    rw [Nat.pow_succ, Nat.pow_succ, Nat.mul_mod, Nat.mul_mod (b ^ k) b,
        nat_pow_mod_congr a b m h k, h]

theorem evalNPoly_normNModExpr (m : Nat) (env : Nat → Nat) :
    ∀ (e : NModExpr), evalNPoly env (normNModExpr e) % m = evalNModExpr m env e % m
  | .const c => by
    by_cases hc : c = 0
    · subst hc; rfl
    · have hbeq : (c == 0) = false := by
        cases h : (c == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) hc
      simp [normNModExpr, hbeq, evalNPoly, evalNMon, evalNModExpr]
  | .var i => by simp [normNModExpr, evalNPoly, evalNMon, evalNModExpr]
  | .modZero => by simp [normNModExpr, evalNPoly, evalNModExpr]
  | .innerMod a => by
    simp only [normNModExpr, evalNModExpr, Nat.mod_mod]
    exact evalNPoly_normNModExpr m env a
  | .add a b => by
    simp only [normNModExpr, evalNModExpr]
    rw [evalNPoly_nPolyAdd, Nat.add_mod, evalNPoly_normNModExpr m env a,
        evalNPoly_normNModExpr m env b, ← Nat.add_mod]
  | .mul a b => by
    simp only [normNModExpr, evalNModExpr]
    rw [evalNPoly_nPolyMul, Nat.mul_mod, evalNPoly_normNModExpr m env a,
        evalNPoly_normNModExpr m env b, ← Nat.mul_mod]
  | .pow a k => by
    simp only [normNModExpr, evalNModExpr]
    rw [evalNPoly_nPolyPow]
    exact nat_pow_mod_congr _ _ m (evalNPoly_normNModExpr m env a) k

/-- Reflection theorem for symbolic-modulus `Nat` polynomial congruences `lhs % m = rhs % m`. -/
theorem nat_mod_ring_reflect_sym (m : Nat) (env : Nat → Nat) (e₁ e₂ : NModExpr)
    (h : normNModExpr e₁ = normNModExpr e₂) :
    evalNModExpr m env e₁ % m = evalNModExpr m env e₂ % m := by
  rw [← evalNPoly_normNModExpr m env e₁, ← evalNPoly_normNModExpr m env e₂, h]

/-- Reflection theorem for concrete-modulus `Nat` polynomial congruences `lhs % m = rhs % m`. -/
theorem nat_mod_ring_reflect_const (m : Nat) (env : Nat → Nat) (e₁ e₂ : NModExpr)
    (h : nPolyMod m (normNModExpr e₁) = nPolyMod m (normNModExpr e₂)) :
    evalNModExpr m env e₁ % m = evalNModExpr m env e₂ % m := by
  rw [← evalNPoly_normNModExpr m env e₁, ← evalNPoly_normNModExpr m env e₂,
      ← evalNPoly_nPolyMod m env (normNModExpr e₁),
      ← evalNPoly_nPolyMod m env (normNModExpr e₂), h]

/-! ## 3. `Int` Reflective Commutative Ring & Modular Polynomials -/

@[expose] def evalIMon (env : Nat → Int) : List Nat → Int
  | [] => 1
  | i :: ms => env i * evalIMon env ms

theorem evalIMon_insertVar (env : Nat → Int) (x : Nat) :
    ∀ (ys : List Nat), evalIMon env (insertVar x ys) = env x * evalIMon env ys
  | [] => by simp [insertVar, evalIMon]
  | y :: ys => by
    simp only [insertVar]
    split
    · rfl
    · simp only [evalIMon]
      rw [evalIMon_insertVar env x ys, Int.mul_left_comm]

theorem evalIMon_mergeMon (env : Nat → Int) :
    ∀ (a b : List Nat), evalIMon env (mergeMon a b) = evalIMon env a * evalIMon env b
  | [], ys => by simp [mergeMon, evalIMon]
  | x :: xs, ys => by
    simp only [mergeMon, evalIMon]
    rw [evalIMon_insertVar, evalIMon_mergeMon env xs ys, Int.mul_assoc]

abbrev IPoly := List (List Nat × Int)

@[expose] def evalIPoly (env : Nat → Int) : IPoly → Int
  | [] => 0
  | (m, c) :: rest => c * evalIMon env m + evalIPoly env rest

@[expose] def iPolyInsert (m : List Nat) (c : Int) : IPoly → IPoly
  | [] => if c == 0 then [] else [(m, c)]
  | (m2, c2) :: q =>
    Ordering.casesOn (cmpMon m m2)
      (if c == 0 then (m2, c2) :: q else (m, c) :: (m2, c2) :: q)
      (let s := c + c2
       if s == 0 then q else (m, s) :: q)
      ((m2, c2) :: iPolyInsert m c q)

theorem evalIPoly_iPolyInsert (env : Nat → Int) (m : List Nat) (c : Int) :
    ∀ (q : IPoly), evalIPoly env (iPolyInsert m c q) = c * evalIMon env m + evalIPoly env q
  | [] => by
    simp only [iPolyInsert]
    by_cases hc : c = 0
    · subst hc; simp [evalIPoly]
    · have hbeq : (c == 0) = false := by
        cases h : (c == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) hc
      simp [hbeq, evalIPoly]
  | (m2, c2) :: q => by
    simp only [iPolyInsert]
    cases hcmp : cmpMon m m2 with
    | lt =>
      by_cases hc : c = 0
      · subst hc; simp [evalIPoly]
      · have hbeq : (c == 0) = false := by
          cases h : (c == 0)
          · rfl
          · exact absurd (beq_iff_eq.mp h) hc
        simp [hbeq, evalIPoly]
    | gt =>
      simp only [evalIPoly]
      rw [evalIPoly_iPolyInsert env m c q]
      omega
    | eq =>
      have hm : m = m2 := eq_of_cmpMon_eq hcmp
      subst hm
      by_cases hs : c + c2 = 0
      · have hbeq : (c + c2 == 0) = true := beq_iff_eq.mpr hs
        simp only [hbeq, ↓reduceIte, evalIPoly]
        have hsum : c * evalIMon env m + c2 * evalIMon env m = 0 := by
          rw [← Int.add_mul, hs, Int.zero_mul]
        omega
      · have hbeq : (c + c2 == 0) = false := by
          cases h : (c + c2 == 0)
          · rfl
          · exact absurd (beq_iff_eq.mp h) hs
        simp only [hbeq, Bool.false_eq_true, ↓reduceIte, evalIPoly, Int.add_mul]
        omega

@[expose] def iPolyAdd : IPoly → IPoly → IPoly
  | [], q => q
  | (m, c) :: p, q => iPolyInsert m c (iPolyAdd p q)

theorem evalIPoly_iPolyAdd (env : Nat → Int) :
    ∀ (p q : IPoly), evalIPoly env (iPolyAdd p q) = evalIPoly env p + evalIPoly env q
  | [], q => by simp [iPolyAdd, evalIPoly]
  | (m, c) :: p, q => by
    simp only [iPolyAdd, evalIPoly]
    rw [evalIPoly_iPolyInsert, evalIPoly_iPolyAdd env p q]
    omega

@[expose] def iPolyNeg : IPoly → IPoly
  | [] => []
  | (m, c) :: rest => (m, -c) :: iPolyNeg rest

theorem evalIPoly_iPolyNeg (env : Nat → Int) :
    ∀ (p : IPoly), evalIPoly env (iPolyNeg p) = -evalIPoly env p
  | [] => rfl
  | (m, c) :: rest => by
    simp only [iPolyNeg, evalIPoly, evalIPoly_iPolyNeg env rest, Int.neg_mul]
    omega

@[expose] def iPolyMulTerm (m : List Nat) (c : Int) : IPoly → IPoly
  | [] => []
  | (m2, c2) :: rest =>
    let cc := c * c2
    if cc == 0 then iPolyMulTerm m c rest
    else iPolyAdd [(mergeMon m m2, cc)] (iPolyMulTerm m c rest)

theorem evalIPoly_iPolyMulTerm (env : Nat → Int) (m : List Nat) (c : Int) :
    ∀ (q : IPoly), evalIPoly env (iPolyMulTerm m c q) = c * evalIMon env m * evalIPoly env q
  | [] => by simp [iPolyMulTerm, evalIPoly]
  | (m2, c2) :: rest => by
    simp only [iPolyMulTerm]
    by_cases hcc : c * c2 = 0
    · have hbeq : (c * c2 == 0) = true := beq_iff_eq.mpr hcc
      simp only [hbeq, ↓reduceIte, evalIPoly, Int.mul_add]
      rw [evalIPoly_iPolyMulTerm env m c rest]
      have hterm : c * evalIMon env m * (c2 * evalIMon env m2) = 0 := by
        have h1 : c * evalIMon env m * (c2 * evalIMon env m2) =
            (c * c2) * (evalIMon env m * evalIMon env m2) := by
          rw [Int.mul_assoc, Int.mul_left_comm (evalIMon env m) c2, ← Int.mul_assoc]
        rw [h1, hcc, Int.zero_mul]
      rw [hterm, Int.zero_add]
    · have hbeq : (c * c2 == 0) = false := by
        cases h : (c * c2 == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) hcc
      simp only [hbeq, Bool.false_eq_true, ↓reduceIte]
      rw [evalIPoly_iPolyAdd, evalIPoly_iPolyMulTerm env m c rest]
      simp only [evalIPoly, Int.add_zero, evalIMon_mergeMon, Int.mul_add]
      have hterm : c * c2 * (evalIMon env m * evalIMon env m2) =
          c * evalIMon env m * (c2 * evalIMon env m2) := by
        rw [Int.mul_assoc, Int.mul_left_comm c2 (evalIMon env m), ← Int.mul_assoc]
      rw [hterm]

@[expose] def iPolyMul : IPoly → IPoly → IPoly
  | [], _ => []
  | (m, c) :: p, q => iPolyAdd (iPolyMulTerm m c q) (iPolyMul p q)

theorem evalIPoly_iPolyMul (env : Nat → Int) :
    ∀ (p q : IPoly), evalIPoly env (iPolyMul p q) = evalIPoly env p * evalIPoly env q
  | [], _ => by simp [iPolyMul, evalIPoly]
  | (m, c) :: p, q => by
    simp only [iPolyMul, evalIPoly]
    rw [evalIPoly_iPolyAdd, evalIPoly_iPolyMulTerm, evalIPoly_iPolyMul env p q, Int.add_mul]

@[expose] def iPolyPow (p : IPoly) : Nat → IPoly
  | 0 => [([], 1)]
  | k + 1 => iPolyMul p (iPolyPow p k)

theorem evalIPoly_iPolyPow (env : Nat → Int) (p : IPoly) :
    ∀ (k : Nat), evalIPoly env (iPolyPow p k) = (evalIPoly env p) ^ k
  | 0 => by simp [iPolyPow, evalIPoly, evalIMon]
  | k + 1 => by
    simp only [iPolyPow]
    rw [evalIPoly_iPolyMul, evalIPoly_iPolyPow env p k, Int.pow_succ, Int.mul_comm]

inductive IExpr where
  | const (c : Int)
  | var (i : Nat)
  | neg (a : IExpr)
  | add (a b : IExpr)
  | sub (a b : IExpr)
  | mul (a b : IExpr)
  | pow (a : IExpr) (k : Nat)

@[expose] def evalIExpr (env : Nat → Int) : IExpr → Int
  | .const c => c
  | .var i => env i
  | .neg a => -evalIExpr env a
  | .add a b => evalIExpr env a + evalIExpr env b
  | .sub a b => evalIExpr env a - evalIExpr env b
  | .mul a b => evalIExpr env a * evalIExpr env b
  | .pow a k => (evalIExpr env a) ^ k

@[expose] def normIExpr : IExpr → IPoly
  | .const c => if c == 0 then [] else [([], c)]
  | .var i => [([i], 1)]
  | .neg a => iPolyNeg (normIExpr a)
  | .add a b => iPolyAdd (normIExpr a) (normIExpr b)
  | .sub a b => iPolyAdd (normIExpr a) (iPolyNeg (normIExpr b))
  | .mul a b => iPolyMul (normIExpr a) (normIExpr b)
  | .pow a k => iPolyPow (normIExpr a) k

theorem evalIPoly_normIExpr (env : Nat → Int) :
    ∀ (e : IExpr), evalIPoly env (normIExpr e) = evalIExpr env e
  | .const c => by
    by_cases hc : c = 0
    · subst hc; rfl
    · have hbeq : (c == 0) = false := by
        cases h : (c == 0)
        · rfl
        · exact absurd (beq_iff_eq.mp h) hc
      simp [normIExpr, hbeq, evalIPoly, evalIMon, evalIExpr]
  | .var i => by simp [normIExpr, evalIPoly, evalIMon, evalIExpr]
  | .neg a => by
    simp only [normIExpr, evalIExpr]
    rw [evalIPoly_iPolyNeg, evalIPoly_normIExpr env a]
  | .add a b => by
    simp only [normIExpr, evalIExpr]
    rw [evalIPoly_iPolyAdd, evalIPoly_normIExpr env a, evalIPoly_normIExpr env b]
  | .sub a b => by
    simp only [normIExpr, evalIExpr]
    rw [evalIPoly_iPolyAdd, evalIPoly_iPolyNeg, evalIPoly_normIExpr env a,
        evalIPoly_normIExpr env b, Int.sub_eq_add_neg]
  | .mul a b => by
    simp only [normIExpr, evalIExpr]
    rw [evalIPoly_iPolyMul, evalIPoly_normIExpr env a, evalIPoly_normIExpr env b]
  | .pow a k => by
    simp only [normIExpr, evalIExpr]
    rw [evalIPoly_iPolyPow, evalIPoly_normIExpr env a]

/-- Zero-axiom reflection theorem for exact `Int` commutative ring equalities. -/
theorem int_ring_reflect (env : Nat → Int) (e₁ e₂ : IExpr)
    (h : normIExpr e₁ = normIExpr e₂) :
    evalIExpr env e₁ = evalIExpr env e₂ := by
  rw [← evalIPoly_normIExpr env e₁, ← evalIPoly_normIExpr env e₂, h]

/-! ## 4. Euclidean `div`/`mod`/Shift/Mask & Power-of-Two Alignment Lemmas -/

theorem nat_mod_eq_of_lt_explicit (a d : Nat) (h : a < d) : a % d = a :=
  Nat.mod_eq_of_lt h

theorem nat_div_eq_zero_of_lt_explicit (a d : Nat) (h : a < d) : a / d = 0 :=
  Nat.div_eq_of_lt h

theorem nat_and_mask_eq_mod (x k : Nat) : x &&& (2 ^ k - 1) = x % 2 ^ k :=
  Nat.and_two_pow_sub_one_eq_mod x k

theorem nat_and_1 (x : Nat) : x &&& 1 = x % 2 := Nat.and_two_pow_sub_one_eq_mod x 1
theorem nat_and_3 (x : Nat) : x &&& 3 = x % 4 := Nat.and_two_pow_sub_one_eq_mod x 2
theorem nat_and_7 (x : Nat) : x &&& 7 = x % 8 := Nat.and_two_pow_sub_one_eq_mod x 3
theorem nat_and_15 (x : Nat) : x &&& 15 = x % 16 := Nat.and_two_pow_sub_one_eq_mod x 4
theorem nat_and_31 (x : Nat) : x &&& 31 = x % 32 := Nat.and_two_pow_sub_one_eq_mod x 5
theorem nat_and_63 (x : Nat) : x &&& 63 = x % 64 := Nat.and_two_pow_sub_one_eq_mod x 6
theorem nat_and_127 (x : Nat) : x &&& 127 = x % 128 := Nat.and_two_pow_sub_one_eq_mod x 7
theorem nat_and_255 (x : Nat) : x &&& 255 = x % 256 := Nat.and_two_pow_sub_one_eq_mod x 8
theorem nat_and_65535 (x : Nat) : x &&& 65535 = x % 65536 := Nat.and_two_pow_sub_one_eq_mod x 16
theorem nat_and_u32 (x : Nat) : x &&& 4294967295 = x % 4294967296 :=
  Nat.and_two_pow_sub_one_eq_mod x 32

theorem nat_mul_add_div_right (a q r : Nat) (ha : 0 < a) : (q * a + r) / a = q + r / a := by
  rw [Nat.mul_comm q a, Nat.mul_add_div ha]

theorem nat_add_mul_div_left (a q r : Nat) (ha : 0 < a) : (r + a * q) / a = r / a + q := by
  rw [Nat.add_comm, Nat.mul_add_div ha, Nat.add_comm]

theorem nat_add_mul_div_right (a q r : Nat) (ha : 0 < a) : (r + q * a) / a = r / a + q := by
  rw [Nat.mul_comm q a, nat_add_mul_div_left a q r ha]

theorem nat_mul_add_mod_right (a q r : Nat) : (q * a + r) % a = r % a := by
  rw [Nat.mul_comm q a, Nat.mul_add_mod]

theorem nat_add_mul_mod_left (a q r : Nat) : (r + a * q) % a = r % a := by
  rw [Nat.add_comm, Nat.mul_add_mod]

theorem nat_add_mul_mod_right (a q r : Nat) : (r + q * a) % a = r % a := by
  rw [Nat.mul_comm q a, nat_add_mul_mod_left]

theorem pow_mod_pow_eq_zero (b k j : Nat) (h : j ≤ k) : (b ^ k) % (b ^ j) = 0 := by
  have hsplit : k = j + (k - j) := by omega
  rw [hsplit, Nat.pow_add, Nat.mul_mod_right]

theorem add_mod_eq_zero (a b d : Nat) (ha : a % d = 0) (hb : b % d = 0) : (a + b) % d = 0 := by
  rw [Nat.add_mod, ha, hb]
  simp

theorem sub_mod_eq_zero (a b d : Nat) (ha : a % d = 0) (hb : b % d = 0) :
    (a - b) % d = 0 := by
  have h1 := Nat.div_add_mod a d
  have h2 := Nat.div_add_mod b d
  rw [ha, Nat.add_zero] at h1
  rw [hb, Nat.add_zero] at h2
  have hsub : a - b = d * (a / d - b / d) := by
    rw [Nat.mul_sub, h1, h2]
  rw [hsub, Nat.mul_mod_right]

theorem mul_mod_eq_zero_left (a b d : Nat) (ha : a % d = 0) : (a * b) % d = 0 := by
  rw [Nat.mul_mod, ha, Nat.zero_mul, Nat.zero_mod]

theorem mul_mod_eq_zero_right (a b d : Nat) (hb : b % d = 0) : (a * b) % d = 0 := by
  rw [Nat.mul_mod, hb, Nat.mul_zero, Nat.zero_mod]

theorem mul_self_mod_eq_zero_left (d b : Nat) : (d * b) % d = 0 :=
  Nat.mul_mod_right d b

theorem mul_self_mod_eq_zero_right (a d : Nat) : (a * d) % d = 0 :=
  Nat.mul_mod_left a d

theorem nat_pow_mul_eq_pow_add (b x y : Nat) : b ^ x * b ^ y = b ^ (x + y) :=
  (Nat.pow_add b x y).symm

end Carbon.Solvers
