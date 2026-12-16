/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

import ProofLib.BV.Norm

/-!
# Verified Small-Scale Reflective Leaf Checkers (`ProofLib.BV.CertCheck`)

- **Layer / Role**: Untrusted proof-certificate leaf checkers (`ProofLib:Proof`, strictly
  `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`, zero TCB edits).
- **Purpose**: Provides compact, structurally recursive, `O(log N)`-depth reflective leaf checkers
  tuned for Lean 4's `Kernel.whnf` evaluator (using GMP `Int`/`Nat` operations and balanced binary
  trees so recursion depth stays `O(log N)` and never approaches `maxRecDepth`):
  1. `FarkasCert`: exact nonnegative integer Farkas linear-inequality refutation over `Int`.
  2. `ModLinCert`: exact and modular (`mod 2^w`) linear/affine `BitVec w` equality checker.
  3. `KnownBitsCert`: word-level known-zero / known-one bitmask abstract domain (including exact
     `O(1)`-op carry-monotonic addition transfer and disjoint-OR-to-add soundness).
-/

set_option autoImplicit false

namespace ProofLib.BV.CertCheck

/-! ## 1. Positive Binary Keys (`Pos`), Balanced Trees (`BTree`), and `PosMap` -/

/-- Positive binary natural numbers for `O(log V)` structural-recursion maps in `Kernel.whnf`. -/
public inductive Pos where
  | one : Pos
  | b0 : Pos → Pos
  | b1 : Pos → Pos
  deriving BEq, DecidableEq, Repr, Inhabited

/-- Convert a `Nat` (`n ≥ 0`) to a `Pos` (mapping `n ↦ n + 1` in binary). -/
@[expose] public def Pos.ofNat (n : Nat) : Pos :=
  go (n + 1) (n + 1)
where
  go : Nat → Nat → Pos
    | 0, _ => .one
    | fuel + 1, k =>
      if k ≤ 1 then .one
      else if k % 2 == 0 then .b0 (go fuel (k / 2))
      else .b1 (go fuel (k / 2))

/-- Balanced binary tree container keeping `Kernel.whnf` recursion depth `O(log N)`. -/
public inductive BTree (α : Type) where
  | empty : BTree α
  | leaf : α → BTree α
  | node : BTree α → BTree α → BTree α
  deriving Repr, Inhabited

/-- Sparse binary trie keyed by `Pos`, structurally recursive with `O(log V)` lookup/update. -/
public inductive PosMap (α : Type) where
  | empty : PosMap α
  | node : α → PosMap α → PosMap α → PosMap α
  deriving Repr, Inhabited

/-- Add `c` to the integer coefficient stored at key `p`. -/
@[expose] public def PosMap.addCoeff : Pos → Int → PosMap Int → PosMap Int
  | .one, c, .empty => .node c .empty .empty
  | .b0 p, c, .empty => .node 0 (addCoeff p c .empty) .empty
  | .b1 p, c, .empty => .node 0 .empty (addCoeff p c .empty)
  | .one, c, .node v l r => .node (v + c) l r
  | .b0 p, c, .node v l r => .node v (addCoeff p c l) r
  | .b1 p, c, .node v l r => .node v l (addCoeff p c r)

/-- Pointwise sum of two `PosMap Int` tries (divide-and-conquer, avoids `O(N)` thunk chains in `Kernel.whnf`). -/
@[expose] public def PosMap.mergeAdd : PosMap Int → PosMap Int → PosMap Int
  | .empty, m => m
  | m, .empty => m
  | .node v1 l1 r1, .node v2 l2 r2 => .node (v1 + v2) (mergeAdd l1 l2) (mergeAdd r1 r2)

/-- Scale every coefficient in a `PosMap Int` by `k`. -/
@[expose] public def PosMap.scale (k : Int) : PosMap Int → PosMap Int
  | .empty => .empty
  | .node v l r => .node (k * v) (scale k l) (scale k r)

/-- Singleton `PosMap Int` with coefficient `c` at key `p`. -/
@[expose] public def PosMap.single : Pos → Int → PosMap Int
  | .one, c => .node c .empty .empty
  | .b0 p, c => .node 0 (single p c) .empty
  | .b1 p, c => .node 0 .empty (single p c)

/-- Check that every stored coefficient is `0`. -/
@[expose] public def PosMap.allZero : PosMap Int → Bool
  | .empty => true
  | .node v l r => (v == 0) && l.allZero && r.allZero

/-- Check that every stored coefficient is `0 (mod m)`. -/
@[expose] public def PosMap.allZeroMod (m : Int) : PosMap Int → Bool
  | .empty => true
  | .node v l r => (v % m == 0) && l.allZeroMod m && r.allZeroMod m

/-- Evaluate a `PosMap Int` linear form under `env : Pos → Int`. -/
@[expose] public def PosMap.eval (env : Pos → Int) : PosMap Int → Int
  | .empty => 0
  | .node v l r =>
    v * env .one + l.eval (fun p => env (.b0 p)) + r.eval (fun p => env (.b1 p))

private theorem PosMap.eval_addCoeff (env : Pos → Int) (p : Pos) (c : Int) (m : PosMap Int) :
    (m.addCoeff p c).eval env = m.eval env + c * env p := by
  induction p generalizing env m with
  | one =>
    cases m with
    | empty =>
      simp only [PosMap.addCoeff, PosMap.eval]
      omega
    | node v l r =>
      simp only [PosMap.addCoeff, PosMap.eval]
      have hmul : (v + c) * env .one = v * env .one + c * env .one := Int.add_mul v c (env .one)
      omega
  | b0 p ih =>
    cases m with
    | empty =>
      simp only [PosMap.addCoeff, PosMap.eval, ih]
      omega
    | node v l r =>
      simp only [PosMap.addCoeff, PosMap.eval, ih]
      omega
  | b1 p ih =>
    cases m with
    | empty =>
      simp only [PosMap.addCoeff, PosMap.eval, ih]
      omega
    | node v l r =>
      simp only [PosMap.addCoeff, PosMap.eval, ih]
      omega

private theorem PosMap.eval_mergeAdd (env : Pos → Int) (m1 m2 : PosMap Int) :
    (m1.mergeAdd m2).eval env = m1.eval env + m2.eval env := by
  induction m1 generalizing env m2 with
  | empty => simp [PosMap.mergeAdd, PosMap.eval]
  | node v1 l1 r1 ihl ihr =>
    cases m2 with
    | empty => simp [PosMap.mergeAdd, PosMap.eval]
    | node v2 l2 r2 =>
      simp only [PosMap.mergeAdd, PosMap.eval, ihl, ihr]
      have hmul : (v1 + v2) * env .one = v1 * env .one + v2 * env .one :=
        Int.add_mul v1 v2 (env .one)
      omega

private theorem PosMap.eval_scale (env : Pos → Int) (k : Int) (m : PosMap Int) :
    (m.scale k).eval env = k * m.eval env := by
  induction m generalizing env with
  | empty => simp [PosMap.scale, PosMap.eval]
  | node v l r ihl ihr =>
    simp only [PosMap.scale, PosMap.eval, ihl, ihr]
    have h1 : k * (v * env .one + l.eval (fun p => env p.b0) + r.eval (fun p => env p.b1)) =
        k * (v * env .one) + k * l.eval (fun p => env p.b0) + k * r.eval (fun p => env p.b1) := by
      rw [Int.mul_add, Int.mul_add]
    have h2 : k * v * env .one = k * (v * env .one) := Int.mul_assoc k v (env .one)
    omega

private theorem PosMap.eval_single (env : Pos → Int) (p : Pos) (c : Int) :
    (PosMap.single p c).eval env = c * env p := by
  induction p generalizing env with
  | one => simp [PosMap.single, PosMap.eval]
  | b0 p ih => simp [PosMap.single, PosMap.eval, ih]
  | b1 p ih => simp [PosMap.single, PosMap.eval, ih]

private theorem PosMap.eval_allZero (env : Pos → Int) (m : PosMap Int)
    (h : m.allZero = true) : m.eval env = 0 := by
  induction m generalizing env with
  | empty => rfl
  | node v l r ihl ihr =>
    simp only [PosMap.allZero, Bool.and_eq_true, beq_iff_eq] at h
    rcases h with ⟨⟨hv, hl⟩, hr⟩
    simp only [PosMap.eval, hv, Int.zero_mul, ihl _ hl, ihr _ hr]
    omega

private theorem PosMap.eval_allZeroMod (env : Pos → Int) (m : PosMap Int) (M : Int)
    (h : m.allZeroMod M = true) : m.eval env % M = 0 := by
  induction m generalizing env with
  | empty => simp [PosMap.eval]
  | node v l r ihl ihr =>
    simp only [PosMap.allZeroMod, Bool.and_eq_true, beq_iff_eq] at h
    rcases h with ⟨⟨hv, hl⟩, hr⟩
    have h1 : (v * env .one) % M = 0 := by
      rw [Int.mul_emod, hv, Int.zero_mul, Int.zero_emod]
    have h2 : l.eval (fun p => env (.b0 p)) % M = 0 := ihl _ hl
    have h3 : r.eval (fun p => env (.b1 p)) % M = 0 := ihr _ hr
    simp only [PosMap.eval]
    rw [Int.add_emod (v * env .one + l.eval (fun p => env (.b0 p))) _,
        Int.add_emod (v * env .one) _, h1, h2, h3]
    simp

/-! ## 2. `FarkasCert`: Linear Integer Inequality Refutation (`Int`) -/

/-- Linear integer expression AST. -/
public inductive LinExpr where
  | zero : LinExpr
  | const : Int → LinExpr
  | var : Pos → LinExpr
  | add : LinExpr → LinExpr → LinExpr
  | sub : LinExpr → LinExpr → LinExpr
  | neg : LinExpr → LinExpr
  | smul : Int → LinExpr → LinExpr
  deriving Repr, Inhabited

/-- Semantics of `LinExpr` over `env : Pos → Int`. -/
@[expose] public def LinExpr.eval (env : Pos → Int) : LinExpr → Int
  | .zero => 0
  | .const c => c
  | .var p => env p
  | .add a b => a.eval env + b.eval env
  | .sub a b => a.eval env - b.eval env
  | .neg a => -(a.eval env)
  | .smul c a => c * a.eval env

/-- Convert `k * e` to `(coeffs, constSum)` via divide-and-conquer (`O(log N)` thunk depth). -/
@[expose] public def LinExpr.toForm (k : Int) : LinExpr → PosMap Int × Int
  | .zero => (.empty, 0)
  | .const c => (.empty, k * c)
  | .var p => (PosMap.single p k, 0)
  | .add a b =>
    let (ma, ca) := a.toForm k
    let (mb, cb) := b.toForm k
    (ma.mergeAdd mb, ca + cb)
  | .sub a b =>
    let (ma, ca) := a.toForm k
    let (mb, cb) := b.toForm (-k)
    (ma.mergeAdd mb, ca + cb)
  | .neg a => a.toForm (-k)
  | .smul c a => a.toForm (k * c)

private theorem LinExpr.toForm_sound (env : Pos → Int) (k : Int) (e : LinExpr) :
    let res := e.toForm k
    res.1.eval env + res.2 = k * e.eval env := by
  induction e generalizing k with
  | zero => simp [LinExpr.toForm, LinExpr.eval, PosMap.eval]
  | const c => simp [LinExpr.toForm, LinExpr.eval, PosMap.eval]
  | var p => simp [LinExpr.toForm, LinExpr.eval, PosMap.eval_single]
  | add a b iha ihb =>
    simp only [LinExpr.toForm, LinExpr.eval, PosMap.eval_mergeAdd]
    have ha := iha k
    have hb := ihb k
    dsimp only at ha hb
    rw [Int.mul_add]
    omega
  | sub a b iha ihb =>
    simp only [LinExpr.toForm, LinExpr.eval, PosMap.eval_mergeAdd]
    have ha := iha k
    have hb := ihb (-k)
    dsimp only at ha hb
    rw [Int.neg_mul] at hb
    rw [Int.mul_sub]
    omega
  | neg a iha =>
    simp only [LinExpr.toForm, LinExpr.eval]
    have ha := iha (-k)
    dsimp only at ha
    rw [Int.neg_mul] at ha
    rw [Int.mul_neg]
    exact ha
  | smul c a iha =>
    simp only [LinExpr.toForm, LinExpr.eval]
    have ha := iha (k * c)
    dsimp only at ha
    rw [Int.mul_assoc] at ha
    exact ha

/-- One weighted inequality `lhs ≤ rhs` with nonnegative multiplier `mult : Nat`. -/
public structure FarkasEntry where
  lhs : LinExpr
  rhs : Int
  mult : Nat
  deriving Repr, Inhabited

/-- Semantics of a tree of Farkas inequalities: every leaf inequality `lhs.eval env ≤ rhs` holds. -/
@[expose] public def FarkasHolds (env : Pos → Int) : BTree FarkasEntry → Prop
  | .empty => True
  | .leaf e => e.lhs.eval env ≤ e.rhs
  | .node l r => FarkasHolds env l ∧ FarkasHolds env r

/-- Divide-and-conquer sum `∑ mult_i * (lhs_i - rhs_i)` over a balanced tree (`O(log N)` depth). -/
@[expose] public def sumFarkas : BTree FarkasEntry → PosMap Int × Int
  | .empty => (.empty, 0)
  | .leaf e =>
    let k : Int := Int.ofNat e.mult
    let (m, s) := e.lhs.toForm k
    (m, s - k * e.rhs)
  | .node l r =>
    let (ml, cl) := sumFarkas l
    let (mr, cr) := sumFarkas r
    (ml.mergeAdd mr, cl + cr)

/-- Check that the nonnegative linear combination cancels all variables and yields `0 < const`. -/
@[expose] public def checkFarkas (t : BTree FarkasEntry) : Bool :=
  let (m, c) := sumFarkas t
  m.allZero && decide (0 < c)

private theorem sumFarkas_le (env : Pos → Int) (t : BTree FarkasEntry)
    (h : FarkasHolds env t) :
    let res := sumFarkas t
    res.1.eval env + res.2 ≤ 0 := by
  induction t with
  | empty =>
    simp [sumFarkas, PosMap.eval]
  | leaf e =>
    simp only [sumFarkas]
    have hform := LinExpr.toForm_sound env (Int.ofNat e.mult) e.lhs
    dsimp only at hform ⊢
    have hle : e.lhs.eval env ≤ e.rhs := h
    have hkmul : Int.ofNat e.mult * e.lhs.eval env ≤ Int.ofNat e.mult * e.rhs :=
      Int.mul_le_mul_of_nonneg_left hle (Int.natCast_nonneg e.mult)
    omega
  | node l r ihl ihr =>
    simp only [sumFarkas, PosMap.eval_mergeAdd]
    have hl := ihl h.1
    have hr := ihr h.2
    dsimp only at hl hr
    omega

/-- Soundness of `checkFarkas`: if the reflective check passes, the conjunction of inequalities
    is unsatisfiable. Strictly `[propext, Classical.choice, Quot.sound]`. -/
public theorem checkFarkas_sound (env : Pos → Int) (t : BTree FarkasEntry)
    (hcheck : checkFarkas t = true) (hholds : FarkasHolds env t) : False := by
  unfold checkFarkas at hcheck
  have hle := sumFarkas_le env t hholds
  generalize hres : sumFarkas t = res at hcheck hle
  rcases res with ⟨m, c⟩
  dsimp only at hle hcheck
  simp only [Bool.and_eq_true, decide_eq_true_eq] at hcheck
  have hm0 : m.eval env = 0 := PosMap.eval_allZero env m hcheck.1
  omega

/-! ## 3. `ModLinCert`: Exact & Modular (`mod 2^w`) `BitVec w` Linear Identity Checker -/

/-- Semantics of `LinExpr` directly as a `BitVec w` affine/linear expression. -/
@[expose] public def LinExpr.evalBv {w : Nat} (env : Pos → BitVec w) : LinExpr → BitVec w
  | .zero => 0#w
  | .const c => BitVec.ofInt w c
  | .var p => env p
  | .add a b => a.evalBv env + b.evalBv env
  | .sub a b => a.evalBv env - b.evalBv env
  | .neg a => -(a.evalBv env)
  | .smul c a => BitVec.ofInt w c * a.evalBv env

private theorem bitVec_ofInt_sub {w : Nat} (a b : Int) :
    BitVec.ofInt w a - BitVec.ofInt w b = BitVec.ofInt w (a - b) := by
  rw [BitVec.sub_eq_add_neg, Int.sub_eq_add_neg, BitVec.ofInt_add, BitVec.ofInt_neg]

private theorem LinExpr.evalBv_eq_ofInt {w : Nat} (env : Pos → BitVec w) (e : LinExpr) :
    e.evalBv env = BitVec.ofInt w (e.eval (fun p => (env p).toInt)) := by
  induction e with
  | zero => simp [LinExpr.evalBv, LinExpr.eval]
  | const c => rfl
  | var p => simp [LinExpr.evalBv, LinExpr.eval]
  | add a b iha ihb =>
    simp only [LinExpr.evalBv, LinExpr.eval, iha, ihb, BitVec.ofInt_add]
  | sub a b iha ihb =>
    simp only [LinExpr.evalBv, LinExpr.eval, iha, ihb, bitVec_ofInt_sub]
  | neg a iha =>
    simp only [LinExpr.evalBv, LinExpr.eval, iha, BitVec.ofInt_neg]
  | smul c a iha =>
    simp only [LinExpr.evalBv, LinExpr.eval, iha, BitVec.ofInt_mul]

/-- Check whether two `BitVec w` linear expressions are equal modulo `2 ^ w`. -/
@[expose] public def checkModLin (w : Nat) (lhs rhs : LinExpr) : Bool :=
  let M : Int := Int.ofNat (2 ^ w)
  let (ml, cl) := lhs.toForm 1
  let (mr, cr) := rhs.toForm (-1)
  (ml.mergeAdd mr).allZeroMod M && ((cl + cr) % M == 0)

/-- Width-parametric exact check (coefficients cancel identically in `Int`, valid for all `w`). -/
@[expose] public def checkExactLin (lhs rhs : LinExpr) : Bool :=
  let (ml, cl) := lhs.toForm 1
  let (mr, cr) := rhs.toForm (-1)
  (ml.mergeAdd mr).allZero && (cl + cr == 0)

private theorem bitVec_ofInt_eq_of_sub_emod {w : Nat} {a b : Int}
    (h : (a - b) % (Int.ofNat (2 ^ w)) = 0) : BitVec.ofInt w a = BitVec.ofInt w b := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_ofInt]
  have hmod : a % (Int.ofNat (2 ^ w)) = b % (Int.ofNat (2 ^ w)) :=
    Int.emod_eq_emod_iff_emod_sub_eq_zero.mpr h
  exact congrArg Int.toNat hmod

/-- Soundness of `checkModLin`: proves `lhs.evalBv env = rhs.evalBv env` modulo `2 ^ w`. -/
public theorem checkModLin_sound (w : Nat) (env : Pos → BitVec w) (lhs rhs : LinExpr)
    (hcheck : checkModLin w lhs rhs = true) :
    lhs.evalBv env = rhs.evalBv env := by
  rw [LinExpr.evalBv_eq_ofInt, LinExpr.evalBv_eq_ofInt]
  apply bitVec_ofInt_eq_of_sub_emod
  unfold checkModLin at hcheck
  dsimp only at hcheck
  let ienv : Pos → Int := fun p => (env p).toInt
  have h1 := LinExpr.toForm_sound ienv 1 lhs
  have h2 := LinExpr.toForm_sound ienv (-1) rhs
  generalize hrl : lhs.toForm 1 = rl at hcheck h1
  generalize hrr : rhs.toForm (-1) = rr at hcheck h2
  rcases rl with ⟨ml, cl⟩
  rcases rr with ⟨mr, cr⟩
  dsimp only at h1 h2 hcheck
  simp only [Bool.and_eq_true, beq_iff_eq] at hcheck
  have hm0 : (ml.mergeAdd mr).eval ienv % Int.ofNat (2 ^ w) = 0 :=
    PosMap.eval_allZeroMod ienv (ml.mergeAdd mr) (Int.ofNat (2 ^ w)) hcheck.1
  rw [PosMap.eval_mergeAdd] at hm0
  have hsum : (ml.eval ienv + mr.eval ienv) + (cl + cr) = lhs.eval ienv - rhs.eval ienv := by omega
  rw [← hsum, Int.add_emod, hm0, hcheck.2]
  simp

/-- Width-parametric soundness of `checkExactLin`: works for any `w : Nat` (even symbolic). -/
public theorem checkExactLin_sound {w : Nat} (env : Pos → BitVec w) (lhs rhs : LinExpr)
    (hcheck : checkExactLin lhs rhs = true) :
    lhs.evalBv env = rhs.evalBv env := by
  rw [LinExpr.evalBv_eq_ofInt, LinExpr.evalBv_eq_ofInt]
  unfold checkExactLin at hcheck
  dsimp only at hcheck
  let ienv : Pos → Int := fun p => (env p).toInt
  have h1 := LinExpr.toForm_sound ienv 1 lhs
  have h2 := LinExpr.toForm_sound ienv (-1) rhs
  generalize hrl : lhs.toForm 1 = rl at hcheck h1
  generalize hrr : rhs.toForm (-1) = rr at hcheck h2
  rcases rl with ⟨ml, cl⟩
  rcases rr with ⟨mr, cr⟩
  dsimp only at h1 h2 hcheck
  simp only [Bool.and_eq_true, beq_iff_eq] at hcheck
  have hm0 : (ml.mergeAdd mr).eval ienv = 0 := PosMap.eval_allZero ienv (ml.mergeAdd mr) hcheck.1
  rw [PosMap.eval_mergeAdd] at hm0
  have heq : lhs.eval ienv = rhs.eval ienv := by omega
  rw [heq]

/-! ## 4. `KnownBitsCert`: Word-Level Known-Bits Abstract Domain (`Nat` GMP) -/

/-- Width mask `2^w - 1` as a `Nat`. -/
@[expose] public def widthMask (w : Nat) : Nat := 2 ^ w - 1

/-- Known-bits summary for a `BitVec w`:
    - bit `i` of `z` is 1 ⇒ bit `i` of `x` is provably `0`.
    - bit `i` of `o` is 1 ⇒ bit `i` of `x` is provably `1`. -/
public structure KnownBits where
  z : Nat
  o : Nat
  deriving BEq, DecidableEq, Repr, Inhabited

/-- Semantics of `KnownBits`: `x` matches `kb` at every bit `< w`. -/
@[expose] public def KnownBits.Matches (w : Nat) (kb : KnownBits) (x : BitVec w) : Prop :=
  ∀ i : Nat, i < w →
    (kb.z.testBit i = true → x.getLsbD i = false) ∧
    (kb.o.testBit i = true → x.getLsbD i = true)

/-- Word-level `BitVec w` expression AST for known-bits transfer. -/
public inductive KbExpr where
  | const : Nat → KbExpr
  | var : Pos → KbExpr
  | and : KbExpr → KbExpr → KbExpr
  | or : KbExpr → KbExpr → KbExpr
  | xor : KbExpr → KbExpr → KbExpr
  | not : KbExpr → KbExpr
  | shl : KbExpr → Nat → KbExpr
  | lshr : KbExpr → Nat → KbExpr
  | add : KbExpr → KbExpr → KbExpr
  deriving Repr, Inhabited

/-- Semantics of `KbExpr` as a `BitVec w`. -/
@[expose] public def KbExpr.eval {w : Nat} (env : Pos → BitVec w) : KbExpr → BitVec w
  | .const v => BitVec.ofNat w v
  | .var p => env p
  | .and a b => a.eval env &&& b.eval env
  | .or a b => a.eval env ||| b.eval env
  | .xor a b => a.eval env ^^^ b.eval env
  | .not a => ~~~(a.eval env)
  | .shl a k => a.eval env <<< k
  | .lshr a k => a.eval env >>> k
  | .add a b => a.eval env + b.eval env

/-- Look up a `KnownBits` entry in a `PosMap KnownBits`, defaulting to unknown `{ z := 0, o := 0 }`. -/
@[expose] public def PosMap.getKb : Pos → PosMap KnownBits → KnownBits
  | _, .empty => { z := 0, o := 0 }
  | .one, .node v _ _ => v
  | .b0 p, .node _ l _ => getKb p l
  | .b1 p, .node _ _ r => getKb p r

/-- Every variable in `kbMap` satisfies its declared `KnownBits` under `env`. -/
@[expose] public def KbEnvHolds (w : Nat) (env : Pos → BitVec w) : PosMap KnownBits → Prop
  | .empty => True
  | .node kb l r =>
    kb.Matches w (env .one) ∧
    KbEnvHolds w (fun p => env (.b0 p)) l ∧
    KbEnvHolds w (fun p => env (.b1 p)) r

private theorem PosMap.getKb_sound (w : Nat) (env : Pos → BitVec w) (m : PosMap KnownBits)
    (p : Pos) (h : KbEnvHolds w env m) : (m.getKb p).Matches w (env p) := by
  induction p generalizing env m with
  | one =>
    cases m with
    | empty => intro i _; simp [PosMap.getKb]
    | node kb l r => exact h.1
  | b0 p ih =>
    cases m with
    | empty => intro i _; simp [PosMap.getKb]
    | node kb l r => exact ih (fun q => env (.b0 q)) l h.2.1
  | b1 p ih =>
    cases m with
    | empty => intro i _; simp [PosMap.getKb]
    | node kb l r => exact ih (fun q => env (.b1 q)) r h.2.2

/-- Exact word-level `KnownBits` transfer for `a + b` (LLVM `computeForAddSub` formula). -/
@[expose] public def KnownBits.add (w : Nat) (a b : KnownBits) : KnownBits :=
  let M := widthMask w
  let az := a.z &&& M
  let ao := a.o &&& M
  let bz := b.z &&& M
  let bo := b.o &&& M
  if ((az &&& ao) != 0) || ((bz &&& bo) != 0) then
    { z := 0, o := 0 }
  else
    let aMin := ao
    let aMax := M - az
    let bMin := bo
    let bMax := M - bz
    let sumMin := aMin + bMin
    let sumMax := aMax + bMax
    let carryMin := (sumMin ^^^ aMin) ^^^ bMin
    let carryMax := (sumMax ^^^ aMax) ^^^ bMax
    let knownCarryZero := M - (carryMax &&& M)
    let knownCarryOne := carryMin &&& M
    let abZ := (az &&& bz) ||| (ao &&& bo)
    let abO := (az &&& bo) ||| (ao &&& bz)
    let z := ((abZ &&& knownCarryZero) ||| (abO &&& knownCarryOne)) &&& M
    let o := ((abZ &&& knownCarryOne) ||| (abO &&& knownCarryZero)) &&& M
    { z := z, o := o }

/-- Word-level `KnownBits` transfer for `KbExpr`. -/
@[expose] public def evalKb (w : Nat) (ctx : PosMap KnownBits) : KbExpr → KnownBits
  | .const v =>
    let M := widthMask w
    let vm := v &&& M
    { z := M - vm, o := vm }
  | .var p => ctx.getKb p
  | .and a b =>
    let ka := evalKb w ctx a
    let kb := evalKb w ctx b
    { z := ka.z ||| kb.z, o := ka.o &&& kb.o }
  | .or a b =>
    let ka := evalKb w ctx a
    let kb := evalKb w ctx b
    { z := ka.z &&& kb.z, o := ka.o ||| kb.o }
  | .xor a b =>
    let ka := evalKb w ctx a
    let kb := evalKb w ctx b
    { z := (ka.z &&& kb.z) ||| (ka.o &&& kb.o),
      o := (ka.z &&& kb.o) ||| (ka.o &&& kb.z) }
  | .not a =>
    let ka := evalKb w ctx a
    { z := ka.o, o := ka.z }
  | .shl a k =>
    let ka := evalKb w ctx a
    let lowMask := widthMask (min k w)
    { z := (ka.z <<< k) ||| lowMask,
      o := ka.o <<< k }
  | .lshr a k =>
    let ka := evalKb w ctx a
    let M := widthMask w
    let hiMask := M - widthMask (w - k)
    { z := (ka.z >>> k) ||| hiMask,
      o := (ka.o &&& M) >>> k }
  | .add a b =>
    KnownBits.add w (evalKb w ctx a) (evalKb w ctx b)

private theorem testBit_widthMask (w i : Nat) :
    (widthMask w).testBit i = decide (i < w) := by
  simp only [widthMask, Nat.testBit_two_pow_sub_one]

private theorem testBit_sub_of_le_mask {w i n : Nat} (hn : n ≤ widthMask w) (hi : i < w) :
    (widthMask w - n).testBit i = !(n.testBit i) := by
  have hlt : n < 2 ^ w := by
    have hpos : 0 < 2 ^ w := Nat.two_pow_pos w
    unfold widthMask at hn
    omega
  have hsub : (~~~(BitVec.ofNat w n)).toNat = widthMask w - n := by
    rw [BitVec.toNat_not, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt]
    unfold widthMask
    omega
  have hbit := BitVec.getLsbD_not (x := BitVec.ofNat w n) (i := i)
  rw [← BitVec.testBit_toNat, hsub] at hbit
  rw [hbit, BitVec.getLsbD_ofNat]
  simp [hi]

private theorem nat_and_widthMask_le (n w : Nat) : n &&& widthMask w ≤ widthMask w := by
  have h : n &&& widthMask w = n % 2 ^ w := by
    unfold widthMask
    exact Nat.and_two_pow_sub_one_eq_mod n w
  rw [h]
  have hpos : 0 < 2 ^ w := Nat.two_pow_pos w
  have hlt : n % 2 ^ w < 2 ^ w := Nat.mod_lt n hpos
  unfold widthMask
  omega

private theorem mod_two_pow_succ (a k : Nat) :
    a % 2 ^ (k + 1) = a % 2 ^ k + (if a.testBit k then 2 ^ k else 0) := by
  have hpos : 0 < 2 ^ k := Nat.two_pow_pos k
  have hdiv : (a / 2 ^ k) % 2 = if a.testBit k then 1 else 0 := by
    rw [Nat.testBit_eq_decide_div_mod_eq]
    cases hmod : (a / 2 ^ k) % 2 with
    | zero => simp
    | succ m =>
      have hlt2 : (a / 2 ^ k) % 2 < 2 := Nat.mod_lt _ (by omega)
      have hm0 : m = 0 := by omega
      subst hm0
      simp
  have hsplit : a % 2 ^ (k + 1) = a % 2 ^ k + 2 ^ k * ((a / 2 ^ k) % 2) := by
    rw [Nat.pow_succ, Nat.mod_mul]
  rw [hsplit, hdiv]
  split <;> omega

private theorem mod_le_of_bit_le {a b : Nat} (k : Nat)
    (h : ∀ j, j < k → a.testBit j = true → b.testBit j = true) :
    a % 2 ^ k ≤ b % 2 ^ k := by
  induction k with
  | zero => simp [Nat.mod_one]
  | succ k ih =>
    have h1 := ih (fun j hj => h j (by omega))
    rw [mod_two_pow_succ a k, mod_two_pow_succ b k]
    cases hak : a.testBit k with
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte]
      split <;> omega
    | true =>
      have hbk : b.testBit k = true := h k (by omega) hak
      simp only [hbk, ↓reduceIte]
      omega

private theorem testBit_add_eq_xor_carry (x y i : Nat) :
    (x + y).testBit i =
      (x.testBit i ^^ y.testBit i ^^ decide (2 ^ i ≤ x % 2 ^ i + y % 2 ^ i)) := by
  have hpos : 0 < 2 ^ i := Nat.two_pow_pos i
  have hx : x = 2 ^ i * (x / 2 ^ i) + x % 2 ^ i := (Nat.div_add_mod x (2 ^ i)).symm
  have hy : y = 2 ^ i * (y / 2 ^ i) + y % 2 ^ i := (Nat.div_add_mod y (2 ^ i)).symm
  have hxy : x + y = (x % 2 ^ i + y % 2 ^ i) + 2 ^ i * (x / 2 ^ i + y / 2 ^ i) := by
    have hmul : 2 ^ i * (x / 2 ^ i + y / 2 ^ i) = 2 ^ i * (x / 2 ^ i) + 2 ^ i * (y / 2 ^ i) :=
      Nat.mul_add _ _ _
    omega
  have h1 : (x + y) / 2 ^ i = x / 2 ^ i + y / 2 ^ i + (x % 2 ^ i + y % 2 ^ i) / 2 ^ i := by
    rw [hxy, Nat.add_mul_div_left _ _ hpos]
    omega
  have hcarry : (x % 2 ^ i + y % 2 ^ i) / 2 ^ i =
      if 2 ^ i ≤ x % 2 ^ i + y % 2 ^ i then 1 else 0 := by
    have hxlt : x % 2 ^ i < 2 ^ i := Nat.mod_lt x hpos
    have hylt : y % 2 ^ i < 2 ^ i := Nat.mod_lt y hpos
    split
    · next hge =>
      have hsub : x % 2 ^ i + y % 2 ^ i - 2 ^ i < 2 ^ i := by omega
      have heq : x % 2 ^ i + y % 2 ^ i = (x % 2 ^ i + y % 2 ^ i - 2 ^ i) + 2 ^ i * 1 := by omega
      rw [heq, Nat.add_mul_div_left _ _ hpos, Nat.div_eq_of_lt hsub]
    · next hlt =>
      exact Nat.div_eq_of_lt (by omega)
  simp only [Nat.testBit_eq_decide_div_mod_eq, h1, hcarry]
  cases hx2 : (x / 2 ^ i) % 2 with
  | zero =>
    cases hy2 : (y / 2 ^ i) % 2 with
    | zero =>
      split
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega
    | succ m =>
      have hm : m = 0 := by have := Nat.mod_lt (y / 2 ^ i) (by omega : 0 < 2); omega
      subst hm
      split
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega
  | succ m =>
    have hm : m = 0 := by have := Nat.mod_lt (x / 2 ^ i) (by omega : 0 < 2); omega
    subst hm
    cases hy2 : (y / 2 ^ i) % 2 with
    | zero =>
      split
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega
    | succ k =>
      have hk : k = 0 := by have := Nat.mod_lt (y / 2 ^ i) (by omega : 0 < 2); omega
      subst hk
      split
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega
      · rw [Nat.add_mod, Nat.add_mod (x / 2 ^ i), hx2, hy2]; simp; omega

private theorem KnownBits.add_sound {w : Nat} (a b : KnownBits) (x y : BitVec w)
    (ha : a.Matches w x) (hb : b.Matches w y) :
    (KnownBits.add w a b).Matches w (x + y) := by
  unfold KnownBits.add
  dsimp only
  split
  · intro i _; simp
  · next _ =>
    let M := widthMask w
    let az := a.z &&& M
    let ao := a.o &&& M
    let bz := b.z &&& M
    let bo := b.o &&& M
    let aMin := ao
    let aMax := M - az
    let bMin := bo
    let bMax := M - bz
    let carryMin := ((aMin + bMin) ^^^ aMin) ^^^ bMin
    let carryMax := ((aMax + bMax) ^^^ aMax) ^^^ bMax
    have hCarryBit : ∀ (u v i : Nat),
        (((u + v) ^^^ u) ^^^ v).testBit i =
          decide (2 ^ i ≤ u % 2 ^ i + v % 2 ^ i) := by
      intro u v i
      rw [Nat.testBit_xor, Nat.testBit_xor, testBit_add_eq_xor_carry]
      cases u.testBit i <;> cases v.testBit i <;> cases decide (2 ^ i ≤ u % 2 ^ i + v % 2 ^ i) <;> rfl
    have haMin_le : ∀ j, j < w → aMin.testBit j = true → x.toNat.testBit j = true := by
      intro j hj hbit
      rw [Nat.testBit_and, testBit_widthMask, decide_eq_true hj, Bool.and_true] at hbit
      rw [BitVec.testBit_toNat]
      exact (ha j hj).2 hbit
    have haMax_ge : ∀ j, j < w → x.toNat.testBit j = true → aMax.testBit j = true := by
      intro j hj hbit
      rw [testBit_sub_of_le_mask (nat_and_widthMask_le a.z w) hj]
      rw [Nat.testBit_and, testBit_widthMask, decide_eq_true hj, Bool.and_true]
      cases haz : a.z.testBit j with
      | false => rfl
      | true =>
        have hx0 := (ha j hj).1 haz
        rw [BitVec.testBit_toNat] at hbit
        rw [hx0] at hbit
        contradiction
    have hbMin_le : ∀ j, j < w → bMin.testBit j = true → y.toNat.testBit j = true := by
      intro j hj hbit
      rw [Nat.testBit_and, testBit_widthMask, decide_eq_true hj, Bool.and_true] at hbit
      rw [BitVec.testBit_toNat]
      exact (hb j hj).2 hbit
    have hbMax_ge : ∀ j, j < w → y.toNat.testBit j = true → bMax.testBit j = true := by
      intro j hj hbit
      rw [testBit_sub_of_le_mask (nat_and_widthMask_le b.z w) hj]
      rw [Nat.testBit_and, testBit_widthMask, decide_eq_true hj, Bool.and_true]
      cases hbz : b.z.testBit j with
      | false => rfl
      | true =>
        have hy0 := (hb j hj).1 hbz
        rw [BitVec.testBit_toNat] at hbit
        rw [hy0] at hbit
        contradiction
    intro i hi
    have hxyBit : (x + y).getLsbD i =
        (x.getLsbD i ^^ y.getLsbD i ^^ decide (2 ^ i ≤ x.toNat % 2 ^ i + y.toNat % 2 ^ i)) := by
      rw [← BitVec.testBit_toNat, BitVec.toNat_add, Nat.testBit_mod_two_pow,
          decide_eq_true hi, Bool.true_and, testBit_add_eq_xor_carry,
          BitVec.testBit_toNat, BitVec.testBit_toNat]
    have hmod_lo_a : aMin % 2 ^ i ≤ x.toNat % 2 ^ i :=
      mod_le_of_bit_le i (fun j hj => haMin_le j (by omega))
    have hmod_hi_a : x.toNat % 2 ^ i ≤ aMax % 2 ^ i :=
      mod_le_of_bit_le i (fun j hj => haMax_ge j (by omega))
    have hmod_lo_b : bMin % 2 ^ i ≤ y.toNat % 2 ^ i :=
      mod_le_of_bit_le i (fun j hj => hbMin_le j (by omega))
    have hmod_hi_b : y.toNat % 2 ^ i ≤ bMax % 2 ^ i :=
      mod_le_of_bit_le i (fun j hj => hbMax_ge j (by omega))
    have hkc0 : (M - (carryMax &&& M)).testBit i = true →
        decide (2 ^ i ≤ x.toNat % 2 ^ i + y.toNat % 2 ^ i) = false := by
      intro hbit
      rw [testBit_sub_of_le_mask (nat_and_widthMask_le carryMax w) hi,
          Nat.testBit_and, testBit_widthMask, decide_eq_true hi, Bool.and_true,
          hCarryBit aMax bMax i] at hbit
      simp only [Bool.not_eq_true', decide_eq_false_iff_not] at hbit
      simp only [decide_eq_false_iff_not]
      omega
    have hkc1 : carryMin.testBit i = true →
        decide (2 ^ i ≤ x.toNat % 2 ^ i + y.toNat % 2 ^ i) = true := by
      intro hbit
      rw [hCarryBit aMin bMin i] at hbit
      simp only [decide_eq_true_eq] at hbit ⊢
      omega
    constructor
    · intro hz
      simp only [Nat.testBit_and, Nat.testBit_or, testBit_widthMask, decide_eq_true hi,
                 Bool.and_true, Bool.or_eq_true, Bool.and_eq_true] at hz
      rw [hxyBit]
      rcases hz with ⟨⟨haz', hbz'⟩ | ⟨hao', hbo'⟩, hkc⟩ | ⟨⟨haz', hbo'⟩ | ⟨hao', hbz'⟩, hkc⟩
      · rw [(ha i hi).1 haz', (hb i hi).1 hbz', hkc0 hkc]; rfl
      · rw [(ha i hi).2 hao', (hb i hi).2 hbo', hkc0 hkc]; rfl
      · rw [(ha i hi).1 haz', (hb i hi).2 hbo', hkc1 hkc]; rfl
      · rw [(ha i hi).2 hao', (hb i hi).1 hbz', hkc1 hkc]; rfl
    · intro ho
      simp only [Nat.testBit_and, Nat.testBit_or, testBit_widthMask, decide_eq_true hi,
                 Bool.and_true, Bool.or_eq_true, Bool.and_eq_true] at ho
      rw [hxyBit]
      rcases ho with ⟨⟨haz', hbz'⟩ | ⟨hao', hbo'⟩, hkc⟩ | ⟨⟨haz', hbo'⟩ | ⟨hao', hbz'⟩, hkc⟩
      · rw [(ha i hi).1 haz', (hb i hi).1 hbz', hkc1 hkc]; rfl
      · rw [(ha i hi).2 hao', (hb i hi).2 hbo', hkc1 hkc]; rfl
      · rw [(ha i hi).1 haz', (hb i hi).2 hbo', hkc0 hkc]; rfl
      · rw [(ha i hi).2 hao', (hb i hi).1 hbz', hkc0 hkc]; rfl

/-- Soundness of `evalKb`: the abstract known-bits summary holds for `e.eval env`. -/
public theorem evalKb_sound (w : Nat) (env : Pos → BitVec w) (ctx : PosMap KnownBits)
    (e : KbExpr) (hctx : KbEnvHolds w env ctx) :
    (evalKb w ctx e).Matches w (e.eval env) := by
  induction e with
  | const v =>
    intro i hi
    simp only [evalKb, KbExpr.eval, BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and]
    constructor
    · intro hz
      rw [testBit_sub_of_le_mask (nat_and_widthMask_le v w) hi,
          Nat.testBit_and, testBit_widthMask, decide_eq_true hi, Bool.and_true] at hz
      simpa using hz
    · intro ho
      rw [Nat.testBit_and, testBit_widthMask, decide_eq_true hi, Bool.and_true] at ho
      exact ho
  | var p =>
    exact PosMap.getKb_sound w env ctx p hctx
  | and a b iha ihb =>
    intro i hi
    simp only [evalKb, KbExpr.eval, BitVec.getLsbD_and, Nat.testBit_or, Nat.testBit_and,
               Bool.or_eq_true, Bool.and_eq_true]
    constructor
    · rintro (h1 | h2)
      · rw [(iha i hi).1 h1]; rfl
      · rw [(ihb i hi).1 h2]; simp
    · rintro ⟨h1, h2⟩
      exact ⟨(iha i hi).2 h1, (ihb i hi).2 h2⟩
  | or a b iha ihb =>
    intro i hi
    simp only [evalKb, KbExpr.eval, BitVec.getLsbD_or, Nat.testBit_or, Nat.testBit_and,
               Bool.or_eq_true, Bool.and_eq_true]
    constructor
    · rintro ⟨h1, h2⟩
      rw [(iha i hi).1 h1, (ihb i hi).1 h2]; rfl
    · rintro (h1 | h2)
      · exact Or.inl ((iha i hi).2 h1)
      · exact Or.inr ((ihb i hi).2 h2)
  | xor a b iha ihb =>
    intro i hi
    simp only [evalKb, KbExpr.eval, BitVec.getLsbD_xor, Nat.testBit_or, Nat.testBit_and,
               Bool.or_eq_true, Bool.and_eq_true]
    constructor
    · rintro (⟨h1, h2⟩ | ⟨h1, h2⟩)
      · rw [(iha i hi).1 h1, (ihb i hi).1 h2]; rfl
      · rw [(iha i hi).2 h1, (ihb i hi).2 h2]; rfl
    · rintro (⟨h1, h2⟩ | ⟨h1, h2⟩)
      · rw [(iha i hi).1 h1, (ihb i hi).2 h2]; rfl
      · rw [(iha i hi).2 h1, (ihb i hi).1 h2]; rfl
  | not a iha =>
    intro i hi
    simp only [evalKb, KbExpr.eval, BitVec.getLsbD_not, decide_eq_true hi, Bool.true_and]
    constructor
    · intro h1; rw [(iha i hi).2 h1]; rfl
    · intro h1; rw [(iha i hi).1 h1]; rfl
  | shl a k iha =>
    intro i hi
    simp only [evalKb, KbExpr.eval, BitVec.getLsbD_shiftLeft, decide_eq_true hi, Bool.true_and,
               Nat.testBit_or, Nat.testBit_shiftLeft, testBit_widthMask, Bool.or_eq_true,
               Bool.and_eq_true, decide_eq_true_eq]
    constructor
    · rintro (⟨hge, hbit⟩ | hlt)
      · have hle' : ¬(i < k) := by omega
        simp only [hle', decide_false, Bool.not_false, Bool.true_and]
        exact (iha (i - k) (by omega)).1 hbit
      · have hlt' : i < k := by omega
        simp [hlt']
    · rintro ⟨hge, hbit⟩
      have hle' : ¬(i < k) := by omega
      simp only [hle', decide_false, Bool.not_false, true_and]
      exact (iha (i - k) (by omega)).2 hbit
  | lshr a k iha =>
    intro i hi
    simp only [evalKb, KbExpr.eval, BitVec.getLsbD_ushiftRight, Nat.testBit_or,
               Nat.testBit_shiftRight, Nat.testBit_and, testBit_widthMask, Bool.or_eq_true,
               Bool.and_eq_true, decide_eq_true_eq]
    constructor
    · rintro (hbit | hhi)
      · by_cases hlt : k + i < w
        · exact (iha (k + i) hlt).1 hbit
        · exact BitVec.getLsbD_of_ge _ _ (by omega)
      · have hle_w : widthMask (w - k) ≤ widthMask w := by
          unfold widthMask
          have : 2 ^ (w - k) ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) (Nat.sub_le w k)
          omega
        rw [testBit_sub_of_le_mask hle_w hi, testBit_widthMask] at hhi
        simp only [Bool.not_eq_true', decide_eq_false_iff_not] at hhi
        exact BitVec.getLsbD_of_ge _ _ (by omega)
    · rintro ⟨hbit, hlt⟩
      exact (iha (k + i) hlt).2 hbit
  | add a b iha ihb =>
    exact KnownBits.add_sound _ _ _ _ iha ihb

/-! ### Known-Bits Payoff Checkers (Disjoint-OR, Constant Folding, Contradiction) -/

/-- Check if two `KbExpr`s are provably bit-disjoint (`a &&& b = 0#w`, hence `a ||| b = a + b`). -/
@[expose] public def checkKbDisjoint (w : Nat) (ctx : PosMap KnownBits) (a b : KbExpr) : Bool :=
  let ka := evalKb w ctx a
  let kb := evalKb w ctx b
  let M := widthMask w
  ((ka.z ||| kb.z) &&& M) == M

/-- Soundness of `checkKbDisjoint`: `a &&& b = 0#w`. -/
public theorem checkKbDisjoint_and_zero (w : Nat) (env : Pos → BitVec w) (ctx : PosMap KnownBits)
    (a b : KbExpr) (hcheck : checkKbDisjoint w ctx a b = true) (hctx : KbEnvHolds w env ctx) :
    a.eval env &&& b.eval env = 0#w := by
  unfold checkKbDisjoint at hcheck
  simp only [beq_iff_eq] at hcheck
  have ha := evalKb_sound w env ctx a hctx
  have hb := evalKb_sound w env ctx b hctx
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_zero]
  have hbit : (((evalKb w ctx a).z ||| (evalKb w ctx b).z) &&& widthMask w).testBit i =
      (widthMask w).testBit i := congrArg (fun n => n.testBit i) hcheck
  rw [Nat.testBit_and, Nat.testBit_or, testBit_widthMask, decide_eq_true hi, Bool.and_true] at hbit
  rcases Bool.or_eq_true _ _ |>.mp hbit with hz1 | hz2
  · rw [(ha i hi).1 hz1]; rfl
  · rw [(hb i hi).1 hz2]; simp

/-- Soundness of `checkKbDisjoint`: `a ||| b = a + b`. -/
public theorem checkKbDisjoint_or_eq_add (w : Nat) (env : Pos → BitVec w) (ctx : PosMap KnownBits)
    (a b : KbExpr) (hcheck : checkKbDisjoint w ctx a b = true) (hctx : KbEnvHolds w env ctx) :
    a.eval env ||| b.eval env = a.eval env + b.eval env :=
  Carbon.BV.or_eq_add_of_and_eq_zero (checkKbDisjoint_and_zero w env ctx a b hcheck hctx)

/-- Check if `e` has contradictory known bits (`z &&& o &&& M ≠ 0`). -/
@[expose] public def checkKbContra (w : Nat) (ctx : PosMap KnownBits) (e : KbExpr) : Bool :=
  let ke := evalKb w ctx e
  ((ke.z &&& ke.o) &&& widthMask w) != 0

/-- Soundness of `checkKbContra`: contradictory known bits derive `False`. -/
public theorem checkKbContra_sound (w : Nat) (env : Pos → BitVec w) (ctx : PosMap KnownBits)
    (e : KbExpr) (hcheck : checkKbContra w ctx e = true) (hctx : KbEnvHolds w env ctx) : False := by
  unfold checkKbContra at hcheck
  simp only [bne_iff_ne, ne_eq] at hcheck
  have he := evalKb_sound w env ctx e hctx
  have hex : ∃ i, (((evalKb w ctx e).z &&& (evalKb w ctx e).o) &&& widthMask w).testBit i = true := by
    apply Classical.byContradiction
    intro hall
    apply hcheck
    apply Nat.eq_of_testBit_eq
    intro j
    rw [Nat.zero_testBit]
    cases h : (((evalKb w ctx e).z &&& (evalKb w ctx e).o) &&& widthMask w).testBit j with
    | false => rfl
    | true => exact False.elim (hall ⟨j, h⟩)
  rcases hex with ⟨i, hbit⟩
  simp only [Nat.testBit_and, testBit_widthMask, Bool.and_eq_true, decide_eq_true_eq] at hbit
  rcases hbit with ⟨⟨hz, ho⟩, hi⟩
  have h0 := (he i hi).1 hz
  have h1 := (he i hi).2 ho
  rw [h0] at h1
  contradiction

/-- Check if `e` is completely determined to constant `v` (`(z ||| o) &&& M = M` and `o &&& M = v &&& M`). -/
@[expose] public def checkKbConst (w : Nat) (ctx : PosMap KnownBits) (e : KbExpr) (v : Nat) : Bool :=
  let ke := evalKb w ctx e
  let M := widthMask w
  (((ke.z ||| ke.o) &&& M) == M) && ((ke.o &&& M) == (v &&& M))

/-- Soundness of `checkKbConst`: `e.eval env = BitVec.ofNat w v`. -/
public theorem checkKbConst_sound (w : Nat) (env : Pos → BitVec w) (ctx : PosMap KnownBits)
    (e : KbExpr) (v : Nat) (hcheck : checkKbConst w ctx e v = true) (hctx : KbEnvHolds w env ctx) :
    e.eval env = BitVec.ofNat w v := by
  unfold checkKbConst at hcheck
  simp only [Bool.and_eq_true, beq_iff_eq] at hcheck
  rcases hcheck with ⟨hdet, hval⟩
  have he := evalKb_sound w env ctx e hctx
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  rw [BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and]
  have hbit := congrArg (fun n => n.testBit i) hdet
  have hvb := congrArg (fun n => n.testBit i) hval
  rw [Nat.testBit_and, Nat.testBit_or, testBit_widthMask, decide_eq_true hi, Bool.and_true] at hbit
  rw [Nat.testBit_and, Nat.testBit_and, testBit_widthMask, decide_eq_true hi,
      Bool.and_true, Bool.and_true] at hvb
  cases hv : v.testBit i with
  | true =>
    rw [hv] at hvb
    exact (he i hi).2 hvb
  | false =>
    rw [hv] at hvb
    rcases Bool.or_eq_true _ _ |>.mp hbit with hz | ho
    · exact (he i hi).1 hz
    · rw [ho] at hvb; contradiction

/-- Helper: build `KnownBits` from alignment `x.toNat % 2^k = 0`. -/
public theorem knownBits_of_mod_pow2_eq_zero {w k : Nat} {x : BitVec w}
    (h : x.toNat % 2 ^ k = 0) :
    KnownBits.Matches w { z := widthMask k, o := 0 } x := by
  intro i _
  constructor
  · intro hz
    rw [testBit_widthMask, decide_eq_true_eq] at hz
    rw [← BitVec.testBit_toNat]
    have hdvd : (x.toNat % 2 ^ k).testBit i = x.toNat.testBit i := by
      rw [Nat.testBit_mod_two_pow, decide_eq_true hz, Bool.true_and]
    rw [← hdvd, h, Nat.zero_testBit]
  · intro ho
    simp at ho

end ProofLib.BV.CertCheck
