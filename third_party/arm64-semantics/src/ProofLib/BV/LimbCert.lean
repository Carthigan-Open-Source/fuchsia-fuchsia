/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.Flags

/-!
# Zero-TCB Reflective Multivariate Polynomial Ring Checker (`ProofLib.BV.LimbCert`)

- **Layer / Role**: Untrusted proof-certificate leaf checker (`ProofLib:Proof`, strictly
  `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`, zero TCB edits).
- **Purpose**: Provides a structurally recursive, `Kernel.whnf`-tuned multivariate integer
  polynomial normalizer and Ideal-membership / cofactor certificate checker:
  1. `PExpr` / `VarEnv`: reflection-friendly multivariate `Int` polynomial AST with optional
     `O(log N)` balanced binary variable lookup (`VarEnv.get`).
  2. `Monom` / `Poly` / `normPExpr`: sparse canonical multivariate polynomial arithmetic
     using pure structural recursion (zero `WellFounded.fix`, zero hash maps) and a
     multiplicatively compatible lexicographic monomial order (`cmpMonom`) so monomial
     scaling preserves sortedness in a single `O(|p|)` pass.
  3. `checkLimbCert` & soundness corollaries (`checkLimbCert_sound`, `checkLimbCert_eq`,
     `checkLimbCert_emod`, `checkLimbCert_nat_eq`, `checkLimbCert_nat_mod`,
     `checkLimbCert_bv_eq`).
  4. Reusable `BitVec` / `AddWithCarry` / widening-product / shift-mask / division bridge
     lemmas over `Int` for emitting multi-limb carry and widening hypotheses.
-/

set_option autoImplicit false

namespace ProofLib.BV.LimbCert

/-! ## 1. Multivariate `Int` Polynomial AST (`PExpr`) and `O(log N)` Environment (`VarEnv`) -/

/-- Balanced binary tree environment providing `O(log N)` structurally recursive lookup
    `VarEnv.get : VarEnv → Nat → Int` in `Kernel.whnf` using GMP `Nat` bit dispatch. -/
public inductive VarEnv where
  | empty : VarEnv
  | node : Int → VarEnv → VarEnv → VarEnv
  deriving Repr, Inhabited

/-- Internal binary-path lookup on `k ≥ 1`, structurally recursive on the tree. -/
@[expose] public def VarEnv.getPos : VarEnv → Nat → Int
  | .empty, _ => 0
  | .node v l r, k =>
    if k ≤ 1 then v
    else if k % 2 == 0 then l.getPos (k / 2)
    else r.getPos (k / 2)

/-- Look up variable `idx : Nat` in a `VarEnv` tree (returns `0` if absent). -/
@[expose] public def VarEnv.get (t : VarEnv) (idx : Nat) : Int :=
  t.getPos (idx + 1)

/-- Reflection-friendly multivariate integer polynomial AST. -/
public inductive PExpr where
  | const (c : Int)
  | var (idx : Nat)
  | add (a b : PExpr)
  | sub (a b : PExpr)
  | mul (a b : PExpr)
  | neg (a : PExpr)
  | pow (a : PExpr) (k : Nat)
  deriving BEq, DecidableEq, Repr, Inhabited

/-- Evaluate a `PExpr` under variable assignment `env : Nat → Int`. -/
@[expose] public def evalPExpr (env : Nat → Int) : PExpr → Int
  | .const c => c
  | .var idx => env idx
  | .add a b => evalPExpr env a + evalPExpr env b
  | .sub a b => evalPExpr env a - evalPExpr env b
  | .mul a b => evalPExpr env a * evalPExpr env b
  | .neg a => -(evalPExpr env a)
  | .pow a k => (evalPExpr env a) ^ k

/-! ## 2. Sparse Canonical Multivariate Polynomials (`Monom`, `Poly`) -/

/-- Sparse monomial: strictly increasing list of `(varIdx, exp)` pairs with `exp > 0`. -/
public abbrev Monom := List (Nat × Nat)

/-- Sparse multivariate polynomial: strictly increasing list of `(monom, coeff)` pairs
    ordered by `cmpMonom`, with nonzero integer coefficients. -/
public abbrev Poly := List (Monom × Int)

/-- Fast `Nat` comparison using primitive `Nat.ble` directly (no `Decidable`/`ite` overhead). -/
@[expose] public def cmpNat (a b : Nat) : Ordering :=
  match Nat.ble a b with
  | true =>
    match Nat.ble b a with
    | true => .eq
    | false => .lt
  | false => .gt

/-- Structurally recursive inner step for merging sorted monomials. -/
@[expose] public def mergeMonomStep (v1 e1 : Nat) (t1 : Monom) (cont : Monom → Monom) :
    Monom → Monom
  | [] => (v1, e1) :: t1
  | (v2, e2) :: t2 =>
    match cmpNat v1 v2 with
    | .lt => (v1, e1) :: cont ((v2, e2) :: t2)
    | .gt => (v2, e2) :: mergeMonomStep v1 e1 t1 cont t2
    | .eq => (v1, e1 + e2) :: cont t2

/-- Multiply two sorted monomials by merging variable indices and adding exponents. -/
@[expose] public def mulMonom : Monom → Monom → Monom
  | [], m2 => m2
  | (v1, e1) :: t1, m2 => mergeMonomStep v1 e1 t1 (mulMonom t1) m2

/-- Multiplicatively compatible lexicographic order on sparse monomials:
    compares exponent vectors `(e(m, 0), e(m, 1), ...)` lexicographically, where a missing
    variable has exponent `0` (so `v1 < v2` means `m1` has `e1 > 0` where `m2` has `0`,
    hence `m1 > m2`). Satisfies `m1 < m2 ↔ mulMonom m m1 < mulMonom m m2`. -/
@[expose] public def cmpMonom : Monom → Monom → Ordering
  | [], [] => .eq
  | [], _ :: _ => .lt
  | _ :: _, [] => .gt
  | (v1, e1) :: t1, (v2, e2) :: t2 =>
    match cmpNat v1 v2 with
    | .lt => .gt
    | .gt => .lt
    | .eq =>
      match cmpNat e1 e2 with
      | .lt => .lt
      | .gt => .gt
      | .eq => cmpMonom t1 t2

/-- Structurally recursive inner step for merging two sorted polynomials. -/
@[expose] public def addPolyStep (m1 : Monom) (c1 : Int) (t1 : Poly) (cont : Poly → Poly) :
    Poly → Poly
  | [] => (m1, c1) :: t1
  | (m2, c2) :: t2 =>
    match cmpMonom m1 m2 with
    | .lt => (m1, c1) :: cont ((m2, c2) :: t2)
    | .gt => (m2, c2) :: addPolyStep m1 c1 t1 cont t2
    | .eq =>
      match c1 + c2 with
      | Int.ofNat 0 => cont t2
      | Int.ofNat (n + 1) => (m1, Int.ofNat (n + 1)) :: cont t2
      | Int.negSucc n => (m1, Int.negSucc n) :: cont t2

/-- Add two sorted polynomials, merging like monomials and dropping zero terms. -/
@[expose] public def addPoly : Poly → Poly → Poly
  | [], p2 => p2
  | (m1, c1) :: t1, p2 => addPolyStep m1 c1 t1 (addPoly t1) p2

/-- Negate every coefficient of a polynomial. -/
@[expose] public def negPoly : Poly → Poly
  | [] => []
  | (m, c) :: t => (m, -c) :: negPoly t

/-- Linear-pass constant-scaling helper (`m = []`), avoiding `mulMonom [] m'` thunks. -/
@[expose] public def scaleConstPolyAux (c : Int) : Poly → Poly
  | [] => []
  | (m', c') :: t => (m', c * c') :: scaleConstPolyAux c t

/-- Linear-pass term-scaling helper preserving `cmpMonom` order. -/
@[expose] public def scaleTermPolyAux (m : Monom) (c : Int) : Poly → Poly
  | [] => []
  | (m', c') :: t => (mulMonom m m', c * c') :: scaleTermPolyAux m c t

/-- Multiply a sorted polynomial by a single term `c * m` in `O(|p|)`. -/
@[expose] public def scaleTermPoly (m : Monom) (c : Int) (p : Poly) : Poly :=
  match c with
  | Int.ofNat 0 => []
  | Int.ofNat (n + 1) =>
    match m with
    | [] => scaleConstPolyAux (Int.ofNat (n + 1)) p
    | _ => scaleTermPolyAux m (Int.ofNat (n + 1)) p
  | Int.negSucc n =>
    match m with
    | [] => scaleConstPolyAux (Int.negSucc n) p
    | _ => scaleTermPolyAux m (Int.negSucc n) p

/-- Tail-recursive polynomial reversal helper (`O(1)` `whnf` stack depth). -/
@[expose] public def revPolyK {α : Type} (acc : Poly) : Poly → (Poly → α) → α
  | [], k => k acc
  | (m, c) :: t, k => revPolyK ((m, c) :: acc) t k

/-- Strictly force a `Poly` spine and its integer coefficients in a single tail-recursive pass
    (`O(1)` `whnf` stack depth; semantically `k (p.reverseAux acc |>.reverse)`, so
    `forcePolyRevK [] p k = k p`). -/
@[expose] public def forcePolyRevK {α : Type} (acc : Poly) : Poly → (Poly → α) → α
  | [], k => revPolyK [] acc k
  | (m, Int.ofNat n) :: t, k =>
    forcePolyRevK ((m, Int.ofNat n) :: acc) t k
  | (m, Int.negSucc n) :: t, k =>
    forcePolyRevK ((m, Int.negSucc n) :: acc) t k

/-- Force two `Poly` arguments to constructor normal form before applying `f`. -/
@[expose] public def forcePoly2 (a b : Poly) (f : Poly → Poly → Poly) : Poly :=
  forcePolyRevK [] a (fun pa => forcePolyRevK [] b (fun pb => f pa pb))

/-- Structurally recursive polynomial multiplication loop over forced `p2`. -/
@[expose] public def mulPolyGo : Poly → Poly → Poly
  | [], _ => []
  | [(m, c)], p2 => scaleTermPoly m c p2
  | (m, c) :: t, p2 => forcePoly2 (scaleTermPoly m c p2) (mulPolyGo t p2) addPoly

/-- Multiply two sorted polynomials (`O(|p|)` fast path when either operand is a single term;
    forces `p2` once before iterating `p1` to prevent call-by-name thunk duplication). -/
@[expose] public def mulPoly : Poly → Poly → Poly
  | [], _ => []
  | _, [] => []
  | [(m, c)], p2 => scaleTermPoly m c p2
  | p1, [(m, c)] => scaleTermPoly m c p1
  | p1, p2 => forcePolyRevK [] p2 (fun p2' => mulPolyGo p1 p2')

/-- Odd/even combine step for binary exponentiation. -/
@[expose] public def powPolyStep (p half : Poly) (k : Nat) : Poly :=
  match Nat.beq (k % 2) 0 with
  | true => half
  | false => mulPoly p half

/-- Fuel-bounded structurally recursive binary exponentiation (`O(log k)` steps in `Kernel.whnf`). -/
@[expose] public def powPolyAux : Nat → Poly → Nat → Poly
  | 0, _, _ => [([], 1)]
  | _, _, 0 => [([], 1)]
  | fuel + 1, p, k =>
    match Nat.beq k 1 with
    | true => p
    | false =>
      forcePolyRevK [] (powPolyAux fuel (mulPoly p p) (k / 2)) (fun half =>
        powPolyStep p half k)

/-- Raise a sorted polynomial to a natural-number power via binary exponentiation. -/
@[expose] public def powPoly (p : Poly) (k : Nat) : Poly :=
  powPolyAux k p k

/-- Normalize a `PExpr` into a canonical sparse `Poly`, forcing child polynomials locally
    with constant-size continuations so every sub-expression is evaluated once without
    call-by-name thunk duplication or global CPS closure growth. -/
@[expose] public def normPExpr : PExpr → Poly
  | .const c =>
    match c with
    | Int.ofNat 0 => []
    | Int.ofNat (n + 1) => [([], Int.ofNat (n + 1))]
    | Int.negSucc n => [([], Int.negSucc n)]
  | .var idx => [([(idx, 1)], 1)]
  | .add a b => forcePoly2 (normPExpr a) (normPExpr b) addPoly
  | .sub a b => forcePoly2 (normPExpr a) (negPoly (normPExpr b)) addPoly
  | .mul a b => forcePoly2 (normPExpr a) (normPExpr b) mulPoly
  | .neg a => negPoly (normPExpr a)
  | .pow a n => forcePolyRevK [] (normPExpr a) (fun pa => powPoly pa n)

/-- Evaluate a sparse monomial under `env : Nat → Int`. -/
@[expose] public def evalMonom (env : Nat → Int) : Monom → Int
  | [] => 1
  | (v, e) :: rest => (env v) ^ e * evalMonom env rest

/-- Evaluate a sparse polynomial under `env : Nat → Int`. -/
@[expose] public def evalPoly (env : Nat → Int) : Poly → Int
  | [] => 0
  | (m, c) :: rest => c * evalMonom env m + evalPoly env rest

/-! ## 3. Soundness Proofs for `Monom`, `Poly`, and `normPExpr` -/

private theorem cmpNat_eq {a b : Nat} (h : cmpNat a b = .eq) : a = b := by
  unfold cmpNat at h
  cases h1 : Nat.ble a b <;> rw [h1] at h
  · contradiction
  · cases h2 : Nat.ble b a <;> rw [h2] at h
    · contradiction
    · have hle1 : a ≤ b := Nat.le_of_ble_eq_true h1
      have hle2 : b ≤ a := Nat.le_of_ble_eq_true h2
      omega

private theorem cmpMonom_eq : ∀ {m1 m2 : Monom}, cmpMonom m1 m2 = .eq → m1 = m2
  | [], [], _ => rfl
  | [], _ :: _, h => by simp [cmpMonom] at h
  | _ :: _, [], h => by simp [cmpMonom] at h
  | (v1, e1) :: t1, (v2, e2) :: t2, h => by
    simp only [cmpMonom] at h
    cases hv : cmpNat v1 v2 with
    | lt => rw [hv] at h; contradiction
    | gt => rw [hv] at h; contradiction
    | eq =>
      rw [hv] at h
      have hvEq : v1 = v2 := cmpNat_eq hv
      cases he : cmpNat e1 e2 with
      | lt => rw [he] at h; contradiction
      | gt => rw [he] at h; contradiction
      | eq =>
        rw [he] at h
        have heEq : e1 = e2 := cmpNat_eq he
        have htEq : t1 = t2 := cmpMonom_eq h
        subst hvEq; subst heEq; subst htEq; rfl

private theorem evalMonom_mergeMonomStep (env : Nat → Int)
    (v1 e1 : Nat) (t1 : Monom) (cont : Monom → Monom)
    (hcont : ∀ m2, evalMonom env (cont m2) = evalMonom env t1 * evalMonom env m2)
    (m2 : Monom) :
    evalMonom env (mergeMonomStep v1 e1 t1 cont m2) =
      (env v1 ^ e1 * evalMonom env t1) * evalMonom env m2 := by
  induction m2 with
  | nil =>
    simp [mergeMonomStep, evalMonom]
  | cons hd tl ih =>
    rcases hd with ⟨v2, e2⟩
    simp only [mergeMonomStep]
    cases hcmp : cmpNat v1 v2 with
    | lt =>
      simp only [evalMonom, hcont, Int.mul_assoc]
    | gt =>
      simp only [evalMonom, ih]
      rw [Int.mul_left_comm (env v2 ^ e2) (env v1 ^ e1 * evalMonom env t1)]
    | eq =>
      have hv : v1 = v2 := cmpNat_eq hcmp
      subst hv
      simp only [evalMonom, hcont, Int.pow_add]
      rw [Int.mul_assoc (env v1 ^ e1) (env v1 ^ e2),
          Int.mul_left_comm (env v1 ^ e2) (evalMonom env t1),
          ← Int.mul_assoc (env v1 ^ e1)]

public theorem evalMonom_mulMonom (env : Nat → Int) (m1 m2 : Monom) :
    evalMonom env (mulMonom m1 m2) = evalMonom env m1 * evalMonom env m2 := by
  induction m1 generalizing m2 with
  | nil =>
    simp [mulMonom, evalMonom]
  | cons hd tl ih =>
    rcases hd with ⟨v1, e1⟩
    simpa [mulMonom, evalMonom] using
      evalMonom_mergeMonomStep env v1 e1 tl (mulMonom tl) ih m2

private theorem evalPoly_addPolyStep (env : Nat → Int)
    (m1 : Monom) (c1 : Int) (t1 : Poly) (cont : Poly → Poly)
    (hcont : ∀ p2, evalPoly env (cont p2) = evalPoly env t1 + evalPoly env p2)
    (p2 : Poly) :
    evalPoly env (addPolyStep m1 c1 t1 cont p2) =
      (c1 * evalMonom env m1 + evalPoly env t1) + evalPoly env p2 := by
  induction p2 with
  | nil =>
    simp [addPolyStep, evalPoly]
  | cons hd tl ih =>
    rcases hd with ⟨m2, c2⟩
    simp only [addPolyStep]
    cases hcmp : cmpMonom m1 m2 with
    | lt =>
      simp only [evalPoly, hcont]
      omega
    | gt =>
      simp only [evalPoly, ih]
      omega
    | eq =>
      have hm : m1 = m2 := cmpMonom_eq hcmp
      subst hm
      cases hc : c1 + c2 with
      | ofNat n =>
        cases n with
        | zero =>
          simp only [evalPoly, hcont]
          have hsum : c1 * evalMonom env m1 + c2 * evalMonom env m1 = 0 := by
            rw [← Int.add_mul, hc]
            exact Int.zero_mul _
          omega
        | succ n' =>
          simp only [evalPoly, hcont, ← hc, Int.add_mul]
          omega
      | negSucc n =>
        simp only [evalPoly, hcont, ← hc, Int.add_mul]
        omega

public theorem evalPoly_addPoly (env : Nat → Int) (p1 p2 : Poly) :
    evalPoly env (addPoly p1 p2) = evalPoly env p1 + evalPoly env p2 := by
  induction p1 generalizing p2 with
  | nil =>
    simp [addPoly, evalPoly]
  | cons hd tl ih =>
    rcases hd with ⟨m1, c1⟩
    simpa [addPoly, evalPoly] using
      evalPoly_addPolyStep env m1 c1 tl (addPoly tl) ih p2

public theorem evalPoly_negPoly (env : Nat → Int) (p : Poly) :
    evalPoly env (negPoly p) = -(evalPoly env p) := by
  induction p with
  | nil =>
    simp [negPoly, evalPoly]
  | cons hd tl ih =>
    rcases hd with ⟨m, c⟩
    simp only [negPoly, evalPoly, ih, Int.neg_mul]
    omega

private theorem evalPoly_scaleConstPolyAux (env : Nat → Int) (c : Int) (p : Poly) :
    evalPoly env (scaleConstPolyAux c p) = c * evalPoly env p := by
  induction p with
  | nil =>
    simp [scaleConstPolyAux, evalPoly]
  | cons hd tl ih =>
    rcases hd with ⟨m', c'⟩
    simp only [scaleConstPolyAux, evalPoly, ih, Int.mul_add, Int.mul_assoc]

private theorem evalPoly_scaleTermPolyAux (env : Nat → Int) (m : Monom) (c : Int) (p : Poly) :
    evalPoly env (scaleTermPolyAux m c p) = c * evalMonom env m * evalPoly env p := by
  induction p with
  | nil =>
    simp [scaleTermPolyAux, evalPoly]
  | cons hd tl ih =>
    rcases hd with ⟨m', c'⟩
    simp only [scaleTermPolyAux, evalPoly, ih, evalMonom_mulMonom]
    rw [Int.mul_add]
    congr 1
    rw [Int.mul_assoc c c', Int.mul_left_comm c' (evalMonom env m), ← Int.mul_assoc c]

public theorem evalPoly_scaleTermPoly (env : Nat → Int) (m : Monom) (c : Int) (p : Poly) :
    evalPoly env (scaleTermPoly m c p) = c * evalMonom env m * evalPoly env p := by
  unfold scaleTermPoly
  cases c with
  | ofNat n =>
    cases n with
    | zero => simp [evalPoly]
    | succ n' =>
      cases m with
      | nil => simp [evalPoly_scaleConstPolyAux, evalMonom]
      | cons _ _ => exact evalPoly_scaleTermPolyAux env _ (Int.ofNat (n' + 1)) p
  | negSucc n =>
    cases m with
    | nil => simp [evalPoly_scaleConstPolyAux, evalMonom]
    | cons _ _ => exact evalPoly_scaleTermPolyAux env _ (Int.negSucc n) p

private theorem revPolyK_eq {α : Type} (acc p : Poly) (k : Poly → α) :
    revPolyK acc p k = k (p.reverseAux acc) := by
  induction p generalizing acc with
  | nil => rfl
  | cons hd tl ih =>
    rcases hd with ⟨m, c⟩
    exact ih ((m, c) :: acc)

private theorem forcePolyRevK_eq {α : Type} (acc p : Poly) (k : Poly → α) :
    forcePolyRevK acc p k = k (p.reverseAux acc).reverse := by
  induction p generalizing acc with
  | nil =>
    simp only [forcePolyRevK, revPolyK_eq, List.reverseAux_nil]
    rfl
  | cons hd tl ih =>
    rcases hd with ⟨m, c⟩
    cases c <;> exact ih _

private theorem forcePolyRevK_nil {α : Type} (p : Poly) (k : Poly → α) :
    forcePolyRevK [] p k = k p := by
  rw [forcePolyRevK_eq]
  change k p.reverse.reverse = k p
  rw [List.reverse_reverse]

private theorem forcePoly2_eq (a b : Poly) (f : Poly → Poly → Poly) :
    forcePoly2 a b f = f a b := by
  simp only [forcePoly2, forcePolyRevK_nil]

private theorem evalPoly_mulPolyGo (env : Nat → Int) (p1 p2 : Poly) :
    evalPoly env (mulPolyGo p1 p2) = evalPoly env p1 * evalPoly env p2 := by
  induction p1 with
  | nil =>
    simp [mulPolyGo, evalPoly]
  | cons hd tl ih =>
    rcases hd with ⟨m, c⟩
    cases tl with
    | nil =>
      simp only [mulPolyGo, evalPoly, evalPoly_scaleTermPoly, Int.add_zero]
    | cons hd1 tl1 =>
      simp only [mulPolyGo, forcePoly2_eq, evalPoly, evalPoly_addPoly, evalPoly_scaleTermPoly,
        ih, Int.add_mul]

public theorem evalPoly_mulPoly (env : Nat → Int) (p1 p2 : Poly) :
    evalPoly env (mulPoly p1 p2) = evalPoly env p1 * evalPoly env p2 := by
  cases p1 with
  | nil => simp [mulPoly, evalPoly]
  | cons hd1 tl1 =>
    cases p2 with
    | nil =>
      cases tl1 <;> simp [mulPoly, evalPoly]
    | cons hd2 tl2 =>
      cases tl1 with
      | nil =>
        rcases hd1 with ⟨m1, c1⟩
        simp only [mulPoly, evalPoly, evalPoly_scaleTermPoly, Int.add_zero]
      | cons hd1' tl1' =>
        cases tl2 with
        | nil =>
          rcases hd2 with ⟨m2, c2⟩
          simp only [mulPoly, evalPoly, evalPoly_scaleTermPoly, Int.add_zero, Int.mul_comm]
        | cons hd2' tl2' =>
          simp only [mulPoly, forcePolyRevK_nil, evalPoly_mulPolyGo]

private theorem int_mul_self_pow (x : Int) (n : Nat) :
    (x * x) ^ n = x ^ (2 * n) := by
  induction n with
  | zero =>
    simp
  | succ n ih =>
    rw [Int.pow_succ, ih]
    have hexp : 2 * (n + 1) = (2 * n + 1) + 1 := by omega
    rw [hexp, Int.pow_succ, Int.pow_succ, Int.mul_assoc]

private theorem evalPoly_powPolyAux (env : Nat → Int) (fuel : Nat) (p : Poly) (k : Nat)
    (hk : k ≤ fuel) :
    evalPoly env (powPolyAux fuel p k) = (evalPoly env p) ^ k := by
  induction fuel generalizing p k with
  | zero =>
    have hk0 : k = 0 := by omega
    subst hk0
    simp [powPolyAux, evalPoly, evalMonom]
  | succ fuel ih =>
    cases k with
    | zero =>
      simp [powPolyAux, evalPoly, evalMonom]
    | succ k' =>
      simp only [powPolyAux]
      cases hk1 : Nat.beq (k' + 1) 1 with
      | true =>
        have h1 : k' + 1 = 1 := Nat.eq_of_beq_eq_true hk1
        rw [h1, Int.pow_one]
      | false =>
        have hne1 : k' + 1 ≠ 1 := Nat.ne_of_beq_eq_false hk1
        simp only [forcePolyRevK_nil, powPolyStep]
        have hdiv : (k' + 1) / 2 ≤ fuel := by omega
        have ih' := ih (mulPoly p p) ((k' + 1) / 2) hdiv
        rw [evalPoly_mulPoly, int_mul_self_pow] at ih'
        cases heven : Nat.beq ((k' + 1) % 2) 0 with
        | true =>
          have hm0 : (k' + 1) % 2 = 0 := Nat.eq_of_beq_eq_true heven
          have heq : 2 * ((k' + 1) / 2) = k' + 1 := by omega
          rw [ih', heq]
        | false =>
          have hm1 : (k' + 1) % 2 ≠ 0 := Nat.ne_of_beq_eq_false heven
          have heq : (2 * ((k' + 1) / 2)).succ = k' + 1 := by omega
          rw [evalPoly_mulPoly, ih', Int.mul_comm, ← Int.pow_succ, heq]

public theorem evalPoly_powPoly (env : Nat → Int) (p : Poly) (k : Nat) :
    evalPoly env (powPoly p k) = (evalPoly env p) ^ k :=
  evalPoly_powPolyAux env k p k (Nat.le_refl k)

public theorem evalPoly_normPExpr (env : Nat → Int) (e : PExpr) :
    evalPoly env (normPExpr e) = evalPExpr env e := by
  induction e with
  | const c =>
    simp only [normPExpr, evalPExpr]
    cases c with
    | ofNat n =>
      cases n with
      | zero => simp [evalPoly]
      | succ n' => simp [evalPoly, evalMonom]
    | negSucc n => simp [evalPoly, evalMonom]
  | var idx =>
    simp [normPExpr, evalPoly, evalMonom, evalPExpr, Int.pow_one]
  | add a b iha ihb =>
    simp [normPExpr, forcePoly2_eq, evalPExpr, evalPoly_addPoly, iha, ihb]
  | sub a b iha ihb =>
    simp only [normPExpr, forcePoly2_eq, evalPExpr, evalPoly_addPoly, evalPoly_negPoly, iha, ihb]
    omega
  | mul a b iha ihb =>
    simp [normPExpr, forcePoly2_eq, evalPExpr, evalPoly_mulPoly, iha, ihb]
  | neg a iha =>
    simp [normPExpr, evalPExpr, evalPoly_negPoly, iha]
  | pow a n iha =>
    simp [normPExpr, forcePolyRevK_nil, evalPExpr, evalPoly_powPoly, iha]

/-! ## 4. Top-Level Ideal-Membership / Cofactor Certificate Checker & Soundness -/

/-- Right-nested conjunction asserting every polynomial hypothesis `l = r` holds under `env`. -/
@[expose] public def evalHyps (env : Nat → Int) : List (PExpr × PExpr) → Prop
  | [] => True
  | (l, r) :: rest => evalPExpr env l = evalPExpr env r ∧ evalHyps env rest

/-- Build the linear combination `∑ k_i * (l_i - r_i)` over zipped `(hyps, cofactors)`. -/
@[expose] public def buildHypSum : List (PExpr × PExpr) → List PExpr → PExpr
  | (l, r) :: hs, k :: ks => .add (.mul k (.sub l r)) (buildHypSum hs ks)
  | _, _ => .const 0

/-- Build the residual `(lhs - rhs) - (q * p + ∑ k_i * (l_i - r_i))`. -/
@[expose] public def buildCertResidual (lhs rhs : PExpr) (p : Int)
    (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr) : PExpr :=
  .sub (.sub lhs rhs) (.add (.mul q (.const p)) (buildHypSum hyps cofactors))

/-- Reflective polynomial ring checker: returns `true` iff the certificate residual
    normalizes to the zero polynomial `[]`. -/
@[expose] public def checkLimbCert (lhs rhs : PExpr) (p : Int)
    (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr) : Bool :=
  (normPExpr (buildCertResidual lhs rhs p hyps q cofactors)).isEmpty

private theorem evalPExpr_buildHypSum (env : Nat → Int)
    (hyps : List (PExpr × PExpr)) (cofactors : List PExpr)
    (hhyps : evalHyps env hyps) :
    evalPExpr env (buildHypSum hyps cofactors) = 0 := by
  induction hyps generalizing cofactors with
  | nil =>
    cases cofactors <;> rfl
  | cons h hs ih =>
    rcases h with ⟨l, r⟩
    cases cofactors with
    | nil => rfl
    | cons k ks =>
      simp only [evalHyps] at hhyps
      simp only [buildHypSum, evalPExpr, hhyps.1, ih ks hhyps.2]
      rw [Int.sub_self, Int.mul_zero, Int.add_zero]

/-- Main soundness theorem: if `checkLimbCert` reduces to `true` and all hypothesis equations
    hold under `env`, then `evalPExpr env lhs - evalPExpr env rhs = evalPExpr env q * p`. -/
public theorem checkLimbCert_sound (env : Nat → Int)
    (lhs rhs : PExpr) (p : Int) (hyps : List (PExpr × PExpr))
    (q : PExpr) (cofactors : List PExpr)
    (hcheck : checkLimbCert lhs rhs p hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    evalPExpr env lhs - evalPExpr env rhs = evalPExpr env q * p := by
  unfold checkLimbCert at hcheck
  have hnil : normPExpr (buildCertResidual lhs rhs p hyps q cofactors) = [] := by
    cases h : normPExpr (buildCertResidual lhs rhs p hyps q cofactors) with
    | nil => rfl
    | cons hd tl => simp [h] at hcheck
  have heval0 : evalPExpr env (buildCertResidual lhs rhs p hyps q cofactors) = 0 := by
    rw [← evalPoly_normPExpr, hnil]
    rfl
  simp only [buildCertResidual, evalPExpr] at heval0
  rw [evalPExpr_buildHypSum env hyps cofactors hhyps, Int.add_zero] at heval0
  omega

/-- Exact `Int` equality corollary (`p = 0`). -/
public theorem checkLimbCert_eq (env : Nat → Int)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr))
    (cofactors : List PExpr)
    (hcheck : checkLimbCert lhs rhs 0 hyps (.const 0) cofactors = true)
    (hhyps : evalHyps env hyps) :
    evalPExpr env lhs = evalPExpr env rhs := by
  have h := checkLimbCert_sound env lhs rhs 0 hyps (.const 0) cofactors hcheck hhyps
  simp only [evalPExpr, Int.mul_zero] at h
  omega

/-- Modular `Int` congruence corollary (`evalPExpr env lhs % p = evalPExpr env rhs % p`). -/
public theorem checkLimbCert_emod (env : Nat → Int)
    (lhs rhs : PExpr) (p : Int) (hyps : List (PExpr × PExpr))
    (q : PExpr) (cofactors : List PExpr)
    (hcheck : checkLimbCert lhs rhs p hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    evalPExpr env lhs % p = evalPExpr env rhs % p := by
  have h := checkLimbCert_sound env lhs rhs p hyps q cofactors hcheck hhyps
  have hlhs : evalPExpr env lhs = evalPExpr env rhs + evalPExpr env q * p := by omega
  rw [hlhs, Int.add_mul_emod_self_right]

/-- Exact `Nat` equality corollary (`p = 0`). -/
public theorem checkLimbCert_nat_eq (env : Nat → Int) (a b : Nat)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr))
    (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = (a : Int))
    (hrhs : evalPExpr env rhs = (b : Int))
    (hcheck : checkLimbCert lhs rhs 0 hyps (.const 0) cofactors = true)
    (hhyps : evalHyps env hyps) :
    a = b := by
  have h := checkLimbCert_eq env lhs rhs hyps cofactors hcheck hhyps
  rw [hlhs, hrhs] at h
  exact Int.ofNat.inj h

/-- Modular `Nat` congruence corollary (`a % m = b % m`). -/
public theorem checkLimbCert_nat_mod (env : Nat → Int) (a b m : Nat)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr))
    (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = (a : Int))
    (hrhs : evalPExpr env rhs = (b : Int))
    (hcheck : checkLimbCert lhs rhs (m : Int) hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % m = b % m := by
  have h := checkLimbCert_emod env lhs rhs (m : Int) hyps q cofactors hcheck hhyps
  rw [hlhs, hrhs, ← Int.natCast_emod, ← Int.natCast_emod] at h
  exact Int.ofNat.inj h

/-- Fixed-width `BitVec w` equality corollary (`p = 2 ^ w`). -/
public theorem checkLimbCert_bv_eq {w : Nat} (env : Nat → Int) (a b : BitVec w)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr))
    (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = (a.toNat : Int))
    (hrhs : evalPExpr env rhs = (b.toNat : Int))
    (hcheck : checkLimbCert lhs rhs ((2 ^ w : Nat) : Int) hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a = b := by
  have hmod := checkLimbCert_nat_mod env a.toNat b.toNat (2 ^ w) lhs rhs hyps q cofactors
    hlhs hrhs hcheck hhyps
  rw [Nat.mod_eq_of_lt a.isLt, Nat.mod_eq_of_lt b.isLt] at hmod
  exact BitVec.eq_of_toNat_eq hmod

/-! ## 5. Reusable `BitVec` / `AddWithCarry` / Widening-Product Bridge Lemmas -/

/-- Exact widening-product decomposition (`UMULH * 2^w + MUL = x * y`) over `Int`. -/
public theorem bv_umulh_mul_int {w : Nat} (x y : BitVec w) :
    ((((x.setWidth (2 * w) * y.setWidth (2 * w)) >>> w).setWidth w).toNat : Int) * ((2 ^ w : Nat) : Int) +
      ((x * y).toNat : Int) = (x.toNat : Int) * (y.toNat : Int) := by
  have hw2 : w ≤ 2 * w := by omega
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  have hpow : 2 ^ (2 * w) = 2 ^ w * 2 ^ w := by
    rw [Nat.two_mul, Nat.pow_add]
  have hprod_lt : x.toNat * y.toNat < 2 ^ (2 * w) := by
    rw [hpow]
    exact Nat.mul_lt_mul_of_lt_of_lt hx hy
  have hhi_lt : x.toNat * y.toNat / 2 ^ w < 2 ^ w := by
    rw [Nat.div_lt_iff_lt_mul (Nat.two_pow_pos w)]
    rw [← hpow]
    exact hprod_lt
  have hhi : (((x.setWidth (2 * w) * y.setWidth (2 * w)) >>> w).setWidth w).toNat =
      x.toNat * y.toNat / 2 ^ w := by
    rw [BitVec.toNat_setWidth, BitVec.toNat_ushiftRight, BitVec.toNat_mul,
        BitVec.toNat_setWidth_of_le hw2, BitVec.toNat_setWidth_of_le hw2,
        Nat.mod_eq_of_lt hprod_lt, Nat.shiftRight_eq_div_pow, Nat.mod_eq_of_lt hhi_lt]
  have hlo : (x * y).toNat = x.toNat * y.toNat % 2 ^ w := BitVec.toNat_mul x y
  rw [hhi, hlo]
  have hnat : (x.toNat * y.toNat / 2 ^ w) * 2 ^ w + x.toNat * y.toNat % 2 ^ w = x.toNat * y.toNat := by
    rw [Nat.mul_comm]
    exact Nat.div_add_mod (x.toNat * y.toNat) (2 ^ w)
  exact_mod_cast hnat

/-- Low-half `BitVec` multiplication plus quotient carry over `Int`. -/
public theorem bv_mul_toNat_int {w : Nat} (x y : BitVec w) :
    ((x * y).toNat : Int) + ((x.toNat * y.toNat / 2 ^ w : Nat) : Int) * ((2 ^ w : Nat) : Int) =
      (x.toNat : Int) * (y.toNat : Int) := by
  rw [BitVec.toNat_mul]
  have hnat : x.toNat * y.toNat % 2 ^ w + (x.toNat * y.toNat / 2 ^ w) * 2 ^ w = x.toNat * y.toNat := by
    rw [Nat.add_comm, Nat.mul_comm]
    exact Nat.div_add_mod (x.toNat * y.toNat) (2 ^ w)
  exact_mod_cast hnat

/-- Wrapping `BitVec` addition plus unsigned carry bit over `Int`. -/
public theorem bv_add_toNat_carry_int {w : Nat} (x y : BitVec w) :
    ((x + y).toNat : Int) + (if x.toNat + y.toNat < 2 ^ w then (0 : Int) else 1) * ((2 ^ w : Nat) : Int) =
      (x.toNat : Int) + (y.toNat : Int) := by
  rw [BitVec.toNat_add]
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  generalize 2 ^ w = N at hx hy ⊢
  split
  · rename_i hlt
    rw [Nat.mod_eq_of_lt hlt]
    omega
  · rename_i hge
    have hmod : (x.toNat + y.toNat) % N = x.toNat + y.toNat - N := by
      rw [Nat.mod_eq_sub_mod (by omega)]
      exact Nat.mod_eq_of_lt (by omega)
    rw [hmod]
    omega

/-- Logical right shift plus low `k`-bit mask decomposition over `Int`. -/
public theorem bv_rshift_mask_int {w k : Nat} (hk : k ≤ w) (x : BitVec w) :
    ((x >>> k).toNat : Int) * ((2 ^ k : Nat) : Int) +
      ((x &&& BitVec.ofNat w (2 ^ k - 1)).toNat : Int) = (x.toNat : Int) := by
  have hpow_le : 2 ^ k ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) hk
  have hpow_pos : 0 < 2 ^ k := Nat.two_pow_pos k
  have hmask_lt : 2 ^ k - 1 < 2 ^ w := by omega
  have hlo : (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = x.toNat % 2 ^ k := by
    rw [BitVec.toNat_and, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hmask_lt,
        Nat.and_two_pow_sub_one_eq_mod]
  rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow, hlo]
  have hnat : (x.toNat / 2 ^ k) * 2 ^ k + x.toNat % 2 ^ k = x.toNat := by
    rw [Nat.mul_comm]
    exact Nat.div_add_mod x.toNat (2 ^ k)
  exact_mod_cast hnat

/-- Euclidean division-remainder identity for `Nat` lifted to `Int`. -/
public theorem nat_div_mod_int (a k : Nat) :
    ((a / k : Nat) : Int) * (k : Int) + ((a % k : Nat) : Int) = (a : Int) := by
  have hnat : (a / k) * k + a % k = a := by
    rw [Nat.mul_comm]
    exact Nat.div_add_mod a k
  exact_mod_cast hnat

/-- Euclidean division-remainder identity over `Int`. -/
public theorem int_ediv_emod_limb (a k : Int) :
    (a / k) * k + (a % k) = a := by
  rw [Int.mul_comm]
  exact Int.mul_ediv_add_emod a k

/-- `BitVec.setWidth` truncation plus high quotient over `Int`. -/
public theorem bv_setWidth_toNat_div_mod {w v : Nat} (x : BitVec w) :
    ((x.setWidth v).toNat : Int) + ((x.toNat / 2 ^ v : Nat) : Int) * ((2 ^ v : Nat) : Int) =
      (x.toNat : Int) := by
  rw [BitVec.toNat_setWidth]
  have hnat : x.toNat % 2 ^ v + (x.toNat / 2 ^ v) * 2 ^ v = x.toNat := by
    rw [Nat.add_comm, Nat.mul_comm]
    exact Nat.div_add_mod x.toNat (2 ^ v)
  exact_mod_cast hnat

/-- Bitwise complement `~~~x` identity over `Int` (`(~~~x).toNat + x.toNat = 2^w - 1`). -/
public theorem bv_not_toNat_int {w : Nat} (x : BitVec w) :
    ((~~~x).toNat : Int) + (x.toNat : Int) = ((2 ^ w : Nat) : Int) - 1 := by
  rw [BitVec.toNat_not]
  have hx : x.toNat < 2 ^ w := x.isLt
  omega

/-- Exact `Carbon.AddWithCarry` sum-and-carry relation over `Int` for any bitwidth `w`. -/
public theorem bv_addWithCarry_toNat_int {w : Nat} (x y : BitVec w) (cin : Bool) :
    ((Carbon.AddWithCarry x y cin).1.toNat : Int) +
      (if (Carbon.AddWithCarry x y cin).2.c then (1 : Int) else 0) * ((2 ^ w : Nat) : Int) =
      (x.toNat : Int) + (y.toNat : Int) + (if cin then (1 : Int) else 0) := by
  dsimp only [Carbon.AddWithCarry]
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  have hpow : 2 ^ (w + 1) = 2 * 2 ^ w := by rw [Nat.pow_succ]; omega
  let cNat : Nat := if cin then 1 else 0
  have hc_lt : cNat ≤ 1 := by cases cin <;> simp [cNat]
  have hcin_toNat : (if cin then 1#(w + 1) else 0#(w + 1)).toNat = cNat := by
    cases cin with
    | false => simp [cNat]
    | true =>
      simp only [↓reduceIte, BitVec.toNat_ofNat, cNat]
      have hpos : 0 < 2 ^ w := Nat.two_pow_pos w
      exact Nat.mod_eq_of_lt (by omega)
  have husum :
      ((if cin then 1#(w + 1) else 0#(w + 1)) +
        (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))).toNat =
        x.toNat + y.toNat + cNat := by
    change ((if cin then 1#(w + 1) else 0#(w + 1)) +
      (BitVec.setWidth (w + 1) y + BitVec.setWidth (w + 1) x)).toNat = _
    rw [BitVec.toNat_add, BitVec.toNat_add, hcin_toNat,
        BitVec.toNat_setWidth_of_le (Nat.le_succ w),
        BitVec.toNat_setWidth_of_le (Nat.le_succ w), hpow]
    generalize 2 ^ w = N at hx hy ⊢
    have h1 : (y.toNat + x.toNat) % (2 * N) = y.toNat + x.toNat := Nat.mod_eq_of_lt (by omega)
    rw [h1]
    have h2 : (cNat + (y.toNat + x.toNat)) % (2 * N) = cNat + (y.toNat + x.toNat) :=
      Nat.mod_eq_of_lt (by omega)
    rw [h2]
    omega
  have hres :
      (((if cin then 1#(w + 1) else 0#(w + 1)) +
        (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))).truncate w).toNat =
        (x.toNat + y.toNat + cNat) % 2 ^ w := by
    rw [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth, husum]
  have hcarry :
      ((if cin then 1#(w + 1) else 0#(w + 1)) +
        (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))).msb =
        decide (2 ^ w ≤ x.toNat + y.toNat + cNat) := by
    apply Bool.eq_iff_iff.mpr
    rw [BitVec.msb_eq_true_iff_two_mul_ge, decide_eq_true_iff, husum, hpow]
    omega
  simp only [hres, hcarry]
  have hcin_int : (if cin then (1 : Int) else 0) = (cNat : Int) := by
    cases cin <;> simp [cNat]
  rw [hcin_int]
  generalize 2 ^ w = N at hx hy ⊢
  by_cases hge : N ≤ x.toNat + y.toNat + cNat
  · simp only [hge, decide_true, ↓reduceIte]
    have hmod : (x.toNat + y.toNat + cNat) % N = x.toNat + y.toNat + cNat - N := by
      rw [Nat.mod_eq_sub_mod hge]
      exact Nat.mod_eq_of_lt (by omega)
    rw [hmod]
    omega
  · simp only [hge, decide_false, Bool.false_eq_true, ↓reduceIte]
    rw [Nat.mod_eq_of_lt (by omega)]
    omega

/-! ## 6. Micro-Benchmark Sanity Check (5-Limb Radix-`2^51` Modular Multiplication) -/

private def bench5P51 : Int := 2251799813685248
private def bench5P102 : Int := 5070602400912917605986812821504
private def bench5P153 : Int := 11417981541647679048466287755595961091061972992
private def bench5P204 : Int := 25711008708143844408671393477458601640355247900524685364822016
private def bench5ModP : Int := 57896044618658097711785492504343953926634992332820282019728792003956564819949

private def bench5S0 : PExpr :=
  .add (.add (.add (.mul (.var 1) (.var 9)) (.mul (.var 2) (.var 8))) (.mul (.var 3) (.var 7)))
    (.mul (.var 4) (.var 6))

private def bench5S1 : PExpr :=
  .add (.add (.mul (.var 2) (.var 9)) (.mul (.var 3) (.var 8))) (.mul (.var 4) (.var 7))

private def bench5S2 : PExpr :=
  .add (.mul (.var 3) (.var 9)) (.mul (.var 4) (.var 8))

private def bench5S3 : PExpr :=
  .mul (.var 4) (.var 9)

private def bench5Lhs : PExpr :=
  .mul
    (.add (.add (.add (.add (.var 0) (.mul (.const bench5P51) (.var 1)))
      (.mul (.const bench5P102) (.var 2))) (.mul (.const bench5P153) (.var 3)))
      (.mul (.const bench5P204) (.var 4)))
    (.add (.add (.add (.add (.var 5) (.mul (.const bench5P51) (.var 6)))
      (.mul (.const bench5P102) (.var 7))) (.mul (.const bench5P153) (.var 8)))
      (.mul (.const bench5P204) (.var 9)))

private def bench5Rhs : PExpr :=
  .add (.add (.add (.add (.var 10) (.mul (.const bench5P51) (.var 11)))
    (.mul (.const bench5P102) (.var 12))) (.mul (.const bench5P153) (.var 13)))
    (.mul (.const bench5P204) (.var 14))

private def bench5Hyps : List (PExpr × PExpr) := [
  (.var 10, .add (.mul (.var 0) (.var 5)) (.mul (.const 19) bench5S0)),
  (.var 11, .add (.add (.mul (.var 0) (.var 6)) (.mul (.var 1) (.var 5))) (.mul (.const 19) bench5S1)),
  (.var 12, .add (.add (.add (.mul (.var 0) (.var 7)) (.mul (.var 1) (.var 6))) (.mul (.var 2) (.var 5)))
    (.mul (.const 19) bench5S2)),
  (.var 13, .add (.add (.add (.add (.mul (.var 0) (.var 8)) (.mul (.var 1) (.var 7)))
    (.mul (.var 2) (.var 6))) (.mul (.var 3) (.var 5))) (.mul (.const 19) bench5S3)),
  (.var 14, .add (.add (.add (.add (.mul (.var 0) (.var 9)) (.mul (.var 1) (.var 8)))
    (.mul (.var 2) (.var 7))) (.mul (.var 3) (.var 6))) (.mul (.var 4) (.var 5)))
]

private def bench5Q : PExpr :=
  .add (.add (.add bench5S0 (.mul (.const bench5P51) bench5S1))
    (.mul (.const bench5P102) bench5S2)) (.mul (.const bench5P153) bench5S3)

private def bench5Cofactors : List PExpr :=
  [.const (-1), .const (-bench5P51), .const (-bench5P102), .const (-bench5P153), .const (-bench5P204)]

/-- Sanity check: 5-limb radix-`2^51` schoolbook multiplication modulo `2^255 - 19`
    (15 variables, 5 limb-definition hypotheses, 25 products), checked purely by `rfl`
    in `Kernel.whnf` with strictly `[propext, Classical.choice, Quot.sound]`. -/
private example (a0 a1 a2 a3 a4 b0 b1 b2 b3 b4 r0 r1 r2 r3 r4 : Int)
    (hr0 : r0 = a0 * b0 + 19 * (a1 * b4 + a2 * b3 + a3 * b2 + a4 * b1))
    (hr1 : r1 = a0 * b1 + a1 * b0 + 19 * (a2 * b4 + a3 * b3 + a4 * b2))
    (hr2 : r2 = a0 * b2 + a1 * b1 + a2 * b0 + 19 * (a3 * b4 + a4 * b3))
    (hr3 : r3 = a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + 19 * (a4 * b4))
    (hr4 : r4 = a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0) :
    ((a0 + bench5P51 * a1 + bench5P102 * a2 + bench5P153 * a3 + bench5P204 * a4) *
      (b0 + bench5P51 * b1 + bench5P102 * b2 + bench5P153 * b3 + bench5P204 * b4)) %
      bench5ModP =
    (r0 + bench5P51 * r1 + bench5P102 * r2 + bench5P153 * r3 + bench5P204 * r4) %
      bench5ModP := by
  let env : Nat → Int := fun
    | 0 => a0 | 1 => a1 | 2 => a2 | 3 => a3 | 4 => a4
    | 5 => b0 | 6 => b1 | 7 => b2 | 8 => b3 | 9 => b4
    | 10 => r0 | 11 => r1 | 12 => r2 | 13 => r3 | 14 => r4
    | _ => 0
  exact checkLimbCert_emod env bench5Lhs bench5Rhs bench5ModP bench5Hyps bench5Q bench5Cofactors rfl
    ⟨hr0, hr1, hr2, hr3, hr4, trivial⟩

end ProofLib.BV.LimbCert
