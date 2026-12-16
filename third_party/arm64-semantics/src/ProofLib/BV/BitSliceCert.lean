/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.CertCheck

/-!
# Verified Bit-Slice & Bitwise Structural Leaf Checker (`ProofLib.BV.BitSliceCert`)

- **Layer / Role**: Untrusted proof-certificate leaf checker (`ProofLib:Proof`, strictly
  `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`, zero TCB edits).
- **Purpose**: Checks fixed-width `BitVec` equalities across bitwise and bit-slice operations
  (`var`, `const`, `and`, `or`, `xor`, `not`, `shl`, `lshr`, `ashr`, `setWidth`, `signExtend`,
  `extractLsb'`, `append`, `rotateRight`, `rotateLeft`) via symbolic per-bit normalization and
  tiny local truth-table equivalence (up to 4 distinct bit atoms per output bit), using structurally
  recursive balanced divide-and-conquer over `[0, w)` so `Kernel.whnf` recursion depth stays
  `O(log w)` with zero well-founded recursion overhead.
-/

set_option autoImplicit false

namespace ProofLib.BV.BitSliceCert

open ProofLib.BV.CertCheck

/-! ## 1. Bit-Level Formula Normalizer & Local Truth-Table Equivalence -/

/-- A bit-atom key `(varWidth, varPos, bitIdx)`. -/
public structure BitAtom where
  w : Nat
  p : Pos
  i : Nat
  deriving DecidableEq, Repr, Inhabited

/-- A single-bit symbolic Boolean formula over `BitAtom`s. -/
public inductive BitForm where
  | bfalse : BitForm
  | btrue : BitForm
  | atom : BitAtom → BitForm
  | bnot : BitForm → BitForm
  | band : BitForm → BitForm → BitForm
  | bor : BitForm → BitForm → BitForm
  | bxor : BitForm → BitForm → BitForm
  deriving DecidableEq, Repr, Inhabited

/-- Semantics of `BitForm` given an environment `bitEnv : BitAtom → Bool`. -/
@[expose] public def BitForm.eval (bitEnv : BitAtom → Bool) : BitForm → Bool
  | .bfalse => false
  | .btrue => true
  | .atom a => bitEnv a
  | .bnot a => !(a.eval bitEnv)
  | .band a b => a.eval bitEnv && b.eval bitEnv
  | .bor a b => a.eval bitEnv || b.eval bitEnv
  | .bxor a b => a.eval bitEnv ^^ b.eval bitEnv

/-- Exposed structural equality for `Pos` so `Kernel.whnf` reduces it across modules. -/
@[expose] public def Pos.eqb : Pos → Pos → Bool
  | .one, .one => true
  | .b0 a, .b0 b => eqb a b
  | .b1 a, .b1 b => eqb a b
  | _, _ => false

private theorem Pos.eqb_eq_true {a b : Pos} (h : Pos.eqb a b = true) : a = b := by
  induction a generalizing b with
  | one => cases b <;> simp [Pos.eqb] at h ⊢
  | b0 a ih => cases b <;> simp [Pos.eqb] at h ⊢; exact ih h
  | b1 a ih => cases b <;> simp [Pos.eqb] at h ⊢; exact ih h

/-- Exposed structural equality for `BitAtom` (`Kernel.whnf`-reducible). -/
@[expose] public def BitAtom.eqb (a b : BitAtom) : Bool :=
  (a.w == b.w) && Pos.eqb a.p b.p && (a.i == b.i)

private theorem BitAtom.eqb_eq_true {a b : BitAtom} (h : BitAtom.eqb a b = true) : a = b := by
  rcases a with ⟨w1, p1, i1⟩
  rcases b with ⟨w2, p2, i2⟩
  simp only [BitAtom.eqb, Bool.and_eq_true, beq_iff_eq] at h
  rcases h with ⟨⟨rfl, hp⟩, rfl⟩
  rw [Pos.eqb_eq_true hp]

/-- Exposed structural equality for `BitForm` (`Kernel.whnf`-reducible). -/
@[expose] public def BitForm.eqb : BitForm → BitForm → Bool
  | .bfalse, .bfalse => true
  | .btrue, .btrue => true
  | .atom a, .atom b => BitAtom.eqb a b
  | .bnot a, .bnot b => eqb a b
  | .band a1 a2, .band b1 b2 => eqb a1 b1 && eqb a2 b2
  | .bor a1 a2, .bor b1 b2 => eqb a1 b1 && eqb a2 b2
  | .bxor a1 a2, .bxor b1 b2 => eqb a1 b1 && eqb a2 b2
  | _, _ => false

private theorem BitForm.eqb_eq_true {a b : BitForm} (h : BitForm.eqb a b = true) : a = b := by
  induction a generalizing b with
  | bfalse => cases b <;> simp [BitForm.eqb] at h ⊢
  | btrue => cases b <;> simp [BitForm.eqb] at h ⊢
  | atom a => cases b <;> simp [BitForm.eqb] at h ⊢; exact BitAtom.eqb_eq_true h
  | bnot a ih => cases b <;> simp [BitForm.eqb] at h ⊢; exact ih h
  | band a1 a2 ih1 ih2 =>
    cases b <;> simp [BitForm.eqb] at h ⊢
    exact ⟨ih1 h.1, ih2 h.2⟩
  | bor a1 a2 ih1 ih2 =>
    cases b <;> simp [BitForm.eqb] at h ⊢
    exact ⟨ih1 h.1, ih2 h.2⟩
  | bxor a1 a2 ih1 ih2 =>
    cases b <;> simp [BitForm.eqb] at h ⊢
    exact ⟨ih1 h.1, ih2 h.2⟩

/-- Smart constructors with constant folding and cheap syntactic simplification. -/
@[expose] public def BitForm.mkNot : BitForm → BitForm
  | .bfalse => .btrue
  | .btrue => .bfalse
  | .bnot a => a
  | a => .bnot a

@[expose] public def BitForm.mkAnd : BitForm → BitForm → BitForm
  | .bfalse, _ => .bfalse
  | _, .bfalse => .bfalse
  | .btrue, b => b
  | a, .btrue => a
  | a, b => if BitForm.eqb a b then a else .band a b

@[expose] public def BitForm.mkOr : BitForm → BitForm → BitForm
  | .btrue, _ => .btrue
  | _, .btrue => .btrue
  | .bfalse, b => b
  | a, .bfalse => a
  | a, b => if BitForm.eqb a b then a else .bor a b

@[expose] public def BitForm.mkXor : BitForm → BitForm → BitForm
  | .bfalse, b => b
  | a, .bfalse => a
  | .btrue, b => BitForm.mkNot b
  | a, .btrue => BitForm.mkNot a
  | a, b => if BitForm.eqb a b then .bfalse else .bxor a b

private theorem BitForm.eval_mkNot (e : BitAtom → Bool) (a : BitForm) :
    (BitForm.mkNot a).eval e = !(a.eval e) := by
  cases a <;> simp [BitForm.mkNot, BitForm.eval]

private theorem BitForm.eval_mkAnd (e : BitAtom → Bool) (a b : BitForm) :
    (BitForm.mkAnd a b).eval e = (a.eval e && b.eval e) := by
  unfold BitForm.mkAnd
  split
  · simp [BitForm.eval]
  · simp [BitForm.eval]
  · simp [BitForm.eval]
  · simp [BitForm.eval]
  · split
    · next h => rw [BitForm.eqb_eq_true h]; simp
    · rfl

private theorem BitForm.eval_mkOr (e : BitAtom → Bool) (a b : BitForm) :
    (BitForm.mkOr a b).eval e = (a.eval e || b.eval e) := by
  unfold BitForm.mkOr
  split
  · simp [BitForm.eval]
  · simp [BitForm.eval]
  · simp [BitForm.eval]
  · simp [BitForm.eval]
  · split
    · next h => rw [BitForm.eqb_eq_true h]; simp
    · rfl

private theorem BitForm.eval_mkXor (e : BitAtom → Bool) (a b : BitForm) :
    (BitForm.mkXor a b).eval e = (a.eval e ^^ b.eval e) := by
  unfold BitForm.mkXor
  split
  · simp [BitForm.eval]
  · simp [BitForm.eval]
  · simp [BitForm.eval, BitForm.eval_mkNot]
  · simp [BitForm.eval, BitForm.eval_mkNot]
  · split
    · next h => rw [BitForm.eqb_eq_true h]; simp [BitForm.eval]
    · rfl

/-- Check list membership using exposed `BitAtom.eqb`. -/
@[expose] public def hasAtom (a : BitAtom) : List BitAtom → Bool
  | [] => false
  | x :: xs => if BitAtom.eqb x a then true else hasAtom a xs

/-- Collect up to `cap` distinct `BitAtom`s appearing in `f`. -/
@[expose] public def BitForm.collectAtoms (cap : Nat) (f : BitForm) (acc : List BitAtom) :
    List BitAtom :=
  if acc.length > cap then acc
  else match f with
  | .bfalse | .btrue => acc
  | .atom a => if hasAtom a acc then acc else a :: acc
  | .bnot a => a.collectAtoms cap acc
  | .band a b | .bor a b | .bxor a b =>
    b.collectAtoms cap (a.collectAtoms cap acc)

/-- Substitute atom `target` with constant Boolean `val`. -/
@[expose] public def BitForm.substAtom (target : BitAtom) (val : Bool) : BitForm → BitForm
  | .bfalse => .bfalse
  | .btrue => .btrue
  | .atom a => if BitAtom.eqb a target then (if val then .btrue else .bfalse) else .atom a
  | .bnot a => BitForm.mkNot (a.substAtom target val)
  | .band a b => BitForm.mkAnd (a.substAtom target val) (b.substAtom target val)
  | .bor a b => BitForm.mkOr (a.substAtom target val) (b.substAtom target val)
  | .bxor a b => BitForm.mkXor (a.substAtom target val) (b.substAtom target val)

private theorem BitForm.eval_substAtom (e : BitAtom → Bool) (target : BitAtom) (f : BitForm) :
    (f.substAtom target (e target)).eval e = f.eval e := by
  induction f with
  | bfalse => rfl
  | btrue => rfl
  | atom a =>
    simp only [BitForm.substAtom]
    split
    · next h =>
      rw [BitAtom.eqb_eq_true h]
      cases hval : e target <;> simp [BitForm.eval, hval]
    · rfl
  | bnot a ih => simp [BitForm.substAtom, BitForm.eval_mkNot, BitForm.eval, ih]
  | band a b iha ihb => simp [BitForm.substAtom, BitForm.eval_mkAnd, BitForm.eval, iha, ihb]
  | bor a b iha ihb => simp [BitForm.substAtom, BitForm.eval_mkOr, BitForm.eval, iha, ihb]
  | bxor a b iha ihb => simp [BitForm.substAtom, BitForm.eval_mkXor, BitForm.eval, iha, ihb]

/-- Check `f1 = f2` by case-splitting on a small list of atoms (`≤ 4` atoms ⇒ `≤ 16` leaves). -/
@[expose] public def BitForm.equivUnder : List BitAtom → BitForm → BitForm → Bool
  | [], a, b => BitForm.eqb a b
  | target :: rest, a, b =>
    if BitForm.eqb a b then true
    else
      equivUnder rest (a.substAtom target false) (b.substAtom target false) &&
      equivUnder rest (a.substAtom target true) (b.substAtom target true)

private theorem BitForm.equivUnder_sound (e : BitAtom → Bool)
    (atoms : List BitAtom) (a b : BitForm)
    (h : BitForm.equivUnder atoms a b = true) :
    a.eval e = b.eval e := by
  induction atoms generalizing a b with
  | nil =>
    rw [BitForm.eqb_eq_true h]
  | cons target tl ih =>
    simp only [BitForm.equivUnder] at h
    split at h
    · next heq => rw [BitForm.eqb_eq_true heq]
    · simp only [Bool.and_eq_true] at h
      cases hv : e target with
      | false =>
        have hsub := ih _ _ h.1
        rw [← BitForm.eval_substAtom e target a, ← BitForm.eval_substAtom e target b, hv]
        exact hsub
      | true =>
        have hsub := ih _ _ h.2
        rw [← BitForm.eval_substAtom e target a, ← BitForm.eval_substAtom e target b, hv]
        exact hsub

/-- Fast equivalence check: structural equality first, then up to 4-atom truth table. -/
@[expose] public def BitForm.checkEquiv (a b : BitForm) : Bool :=
  if BitForm.eqb a b then true
  else
    let atoms := b.collectAtoms 4 (a.collectAtoms 4 [])
    if atoms.length ≤ 4 then BitForm.equivUnder atoms a b
    else false

private theorem BitForm.checkEquiv_sound (e : BitAtom → Bool) (a b : BitForm)
    (h : BitForm.checkEquiv a b = true) : a.eval e = b.eval e := by
  unfold BitForm.checkEquiv at h
  split at h
  · next heq => rw [BitForm.eqb_eq_true heq]
  · dsimp only at h
    split at h
    · exact BitForm.equivUnder_sound e _ a b h
    · contradiction

/-! ## 2. Bit-Slice Expression AST & Soundness -/

/-- Width-indexed `BitVec` AST for bitwise & bit-slice expressions. -/
public inductive SliceExpr : Nat → Type where
  | var : (w : Nat) → Pos → SliceExpr w
  | const : (w : Nat) → Nat → SliceExpr w
  | band : {w : Nat} → SliceExpr w → SliceExpr w → SliceExpr w
  | bor : {w : Nat} → SliceExpr w → SliceExpr w → SliceExpr w
  | bxor : {w : Nat} → SliceExpr w → SliceExpr w → SliceExpr w
  | bnot : {w : Nat} → SliceExpr w → SliceExpr w
  | shl : {w : Nat} → SliceExpr w → Nat → SliceExpr w
  | lshr : {w : Nat} → SliceExpr w → Nat → SliceExpr w
  | ashr : {w : Nat} → SliceExpr w → Nat → SliceExpr w
  | setWidth : {w : Nat} → (w' : Nat) → SliceExpr w → SliceExpr w'
  | signExtend : {w : Nat} → (w' : Nat) → SliceExpr w → SliceExpr w'
  | extract : {w : Nat} → (start len : Nat) → SliceExpr w → SliceExpr len
  | append : {w1 w2 : Nat} → SliceExpr w1 → SliceExpr w2 → SliceExpr (w1 + w2)
  | rotR : {w : Nat} → SliceExpr w → Nat → SliceExpr w
  | rotL : {w : Nat} → SliceExpr w → Nat → SliceExpr w

/-- Semantics of `SliceExpr w` over a heterogeneous bitvector environment
    `env : (w : Nat) → Pos → BitVec w`. -/
@[expose] public def SliceExpr.eval (env : (w : Nat) → Pos → BitVec w) :
    {w : Nat} → SliceExpr w → BitVec w
  | _, .var w p => env w p
  | _, .const w v => BitVec.ofNat w v
  | _, .band a b => a.eval env &&& b.eval env
  | _, .bor a b => a.eval env ||| b.eval env
  | _, .bxor a b => a.eval env ^^^ b.eval env
  | _, .bnot a => ~~~(a.eval env)
  | _, .shl a k => a.eval env <<< k
  | _, .lshr a k => a.eval env >>> k
  | _, .ashr a k => (a.eval env).sshiftRight k
  | _, .setWidth w' a => (a.eval env).setWidth w'
  | _, .signExtend w' a => (a.eval env).signExtend w'
  | _, .extract start len a => (a.eval env).extractLsb' start len
  | _, .append a b => a.eval env ++ b.eval env
  | _, .rotR a r => (a.eval env).rotateRight r
  | _, .rotL a r => (a.eval env).rotateLeft r

/-- Symbolic `i`-th LSB of a `SliceExpr w`. -/
@[expose] public def SliceExpr.bitAt : {w : Nat} → SliceExpr w → Nat → BitForm
  | w, .var _ p, i => if i < w then .atom { w := w, p := p, i := i } else .bfalse
  | w, .const _ v, i => if i < w && v.testBit i then .btrue else .bfalse
  | _, .band a b, i => BitForm.mkAnd (a.bitAt i) (b.bitAt i)
  | _, .bor a b, i => BitForm.mkOr (a.bitAt i) (b.bitAt i)
  | _, .bxor a b, i => BitForm.mkXor (a.bitAt i) (b.bitAt i)
  | w, .bnot a, i => if i < w then BitForm.mkNot (a.bitAt i) else .bfalse
  | w, .shl a k, i => if i < w && k ≤ i then a.bitAt (i - k) else .bfalse
  | _, .lshr a k, i => a.bitAt (k + i)
  | w, .ashr a k, i =>
    if i < w then
      if k + i < w then a.bitAt (k + i)
      else if w == 0 then .bfalse else a.bitAt (w - 1)
    else .bfalse
  | _, .setWidth w' a, i => if i < w' then a.bitAt i else .bfalse
  | _, @SliceExpr.signExtend w w' a, i =>
    if i < w' then
      if i < w then a.bitAt i
      else if w == 0 then .bfalse else a.bitAt (w - 1)
    else .bfalse
  | _, .extract start len a, i => if i < len then a.bitAt (start + i) else .bfalse
  | _, @SliceExpr.append _ w2 a b, i =>
    if i < w2 then b.bitAt i else a.bitAt (i - w2)
  | w, .rotR a r, i =>
    let rw := r % w
    if i < w - rw then a.bitAt (rw + i)
    else if i < w then a.bitAt (i - (w - rw))
    else .bfalse
  | w, .rotL a r, i =>
    let rw := r % w
    if i < rw then a.bitAt (w - rw + i)
    else if i < w then a.bitAt (i - rw)
    else .bfalse

/-- Structurally recursive balanced divide-and-conquer bit check over `[lo, lo + len)`.
    With `fuel = 12`, covers any width `w ≤ 4096` at recursion depth `≤ 12` and zero
    well-founded recursion overhead in `Kernel.whnf`. -/
@[expose] public def checkBitRange {w : Nat} (a b : SliceExpr w) : Nat → Nat → Nat → Bool
  | 0, lo, len =>
    if len == 0 then true
    else if len == 1 then BitForm.checkEquiv (a.bitAt lo) (b.bitAt lo)
    else false
  | fuel + 1, lo, len =>
    if len == 0 then true
    else if len == 1 then BitForm.checkEquiv (a.bitAt lo) (b.bitAt lo)
    else
      let half := len / 2
      checkBitRange a b fuel lo half && checkBitRange a b fuel (lo + half) (len - half)

/-- Top-level reflective checker for `a.eval env = b.eval env` (handles `w ≤ 4096`). -/
@[expose] public def checkSliceEq {w : Nat} (a b : SliceExpr w) : Bool :=
  checkBitRange a b 12 0 w

private theorem SliceExpr.bitAt_sound
    (env : (w : Nat) → Pos → BitVec w)
    {w : Nat} (e : SliceExpr w) (i : Nat) :
    (e.bitAt i).eval (fun a => (env a.w a.p).getLsbD a.i) = (e.eval env).getLsbD i := by
  induction e generalizing i with
  | var w p =>
    simp only [SliceExpr.bitAt, SliceExpr.eval]
    split
    · rfl
    · next hi =>
      simp only [BitForm.eval]
      exact (BitVec.getLsbD_of_ge _ _ (by omega)).symm
  | const w v =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_ofNat]
    by_cases hi : i < w
    · cases hv : v.testBit i <;> simp [hi, BitForm.eval]
    · simp [hi, BitForm.eval]
  | band a b iha ihb =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitForm.eval_mkAnd, BitVec.getLsbD_and, iha, ihb]
  | bor a b iha ihb =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitForm.eval_mkOr, BitVec.getLsbD_or, iha, ihb]
  | bxor a b iha ihb =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitForm.eval_mkXor, BitVec.getLsbD_xor, iha, ihb]
  | bnot a iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_not]
    split
    · next hi => simp [BitForm.eval_mkNot, iha, hi]
    · next hi => simp [BitForm.eval, hi]
  | @shl w a k iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_shiftLeft]
    by_cases hi : i < w
    · by_cases hk : k ≤ i
      · have hnot : ¬(i < k) := by omega
        simp [hi, hk, hnot, iha]
      · have hlt : i < k := by omega
        simp [hi, hk, hlt, BitForm.eval]
    · simp [hi, BitForm.eval]
  | lshr a k iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_ushiftRight, iha]
  | @ashr w a k iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_sshiftRight]
    by_cases hi : i < w
    · have hnot : ¬(w ≤ i) := by omega
      simp only [hi, hnot, ↓reduceIte, decide_false, Bool.not_false, Bool.true_and]
      by_cases hik : k + i < w
      · simp [hik, iha]
      · simp only [hik, ↓reduceIte, BitVec.msb_eq_getLsbD_last]
        cases w with
        | zero => omega
        | succ n => simp [iha]
    · have hge : w ≤ i := by omega
      simp [hi, hge, BitForm.eval]
  | @setWidth w w' a iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_setWidth]
    split
    · next hi => simp [hi, iha]
    · next hi => simp [hi, BitForm.eval]
  | @signExtend w w' a iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_signExtend]
    by_cases hi : i < w'
    · simp only [hi, ↓reduceIte]
      by_cases hiw : i < w
      · simp [hiw, iha]
      · simp only [hiw, ↓reduceIte, BitVec.msb_eq_getLsbD_last]
        cases w with
        | zero => simp [BitForm.eval]
        | succ n => simp [iha]
    · simp [hi, BitForm.eval]
  | extract start len a iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_extractLsb']
    split
    · next hi => simp [hi, iha]
    · next hi => simp [hi, BitForm.eval]
  | @append w1 w2 a b iha ihb =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_append]
    split
    · next hi => simp [hi, ihb]
    · next hi => simp [iha]
  | @rotR w a r iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_rotateRight]
    by_cases h1 : i < w - r % w
    · simp [h1, iha]
    · by_cases h2 : i < w
      · simp [h1, h2, iha]
      · simp [h1, h2, BitForm.eval]
  | @rotL w a r iha =>
    simp only [SliceExpr.bitAt, SliceExpr.eval, BitVec.getLsbD_rotateLeft]
    by_cases h1 : i < r % w
    · simp [h1, iha]
    · by_cases h2 : i < w
      · simp [h1, h2, iha]
      · simp [h1, h2, BitForm.eval]

private theorem checkBitRange_sound {w : Nat} (a b : SliceExpr w)
    (bitEnv : BitAtom → Bool) (fuel lo len : Nat)
    (h : checkBitRange a b fuel lo len = true) :
    ∀ i, lo ≤ i → i < lo + len → (a.bitAt i).eval bitEnv = (b.bitAt i).eval bitEnv := by
  induction fuel generalizing lo len with
  | zero =>
    unfold checkBitRange at h
    split at h
    · next h0 =>
      simp only [beq_iff_eq] at h0
      intro i h1 h2; omega
    · split at h
      · next h1 =>
        simp only [beq_iff_eq] at h1
        intro i ha hb
        have hi : i = lo := by omega
        subst hi
        exact BitForm.checkEquiv_sound bitEnv _ _ h
      · contradiction
  | succ fuel ih =>
    unfold checkBitRange at h
    split at h
    · next h0 =>
      simp only [beq_iff_eq] at h0
      intro i h1 h2; omega
    · split at h
      · next h1 =>
        simp only [beq_iff_eq] at h1
        intro i ha hb
        have hi : i = lo := by omega
        subst hi
        exact BitForm.checkEquiv_sound bitEnv _ _ h
      · dsimp only at h
        simp only [Bool.and_eq_true] at h
        intro i ha hb
        by_cases hlt : i < lo + len / 2
        · exact ih lo (len / 2) h.1 i ha hlt
        · exact ih (lo + len / 2) (len - len / 2) h.2 i (by omega) (by omega)

/-- Unconditional soundness of `checkSliceEq` over any heterogeneous environment. -/
public theorem checkSliceEq_sound (env : (w : Nat) → Pos → BitVec w) {w : Nat}
    (a b : SliceExpr w) (h : checkSliceEq a b = true) :
    a.eval env = b.eval env := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  let bitEnv : BitAtom → Bool := fun x => (env x.w x.p).getLsbD x.i
  rw [← SliceExpr.bitAt_sound env a i, ← SliceExpr.bitAt_sound env b i]
  exact checkBitRange_sound a b bitEnv 12 0 w h i (Nat.zero_le i) (by omega)

/-! ## 3. Width-Parametric Bitwise Checker (`O(1)` in `w` for Uniform Bitwise Identities) -/

/-- Pure bit-by-bit (width-uniform) `BitVec` expression AST: every bit `i < w` satisfies the
    same Boolean formula, so one symbolic-bit check proves equality for any width `w` in `O(1)`. -/
public inductive BitwiseExpr where
  | zero : BitwiseExpr
  | allOnes : BitwiseExpr
  | var : Pos → BitwiseExpr
  | band : BitwiseExpr → BitwiseExpr → BitwiseExpr
  | bor : BitwiseExpr → BitwiseExpr → BitwiseExpr
  | bxor : BitwiseExpr → BitwiseExpr → BitwiseExpr
  | bnot : BitwiseExpr → BitwiseExpr
  deriving Repr, Inhabited

/-- Semantics of `BitwiseExpr` at any width `w : Nat`. -/
@[expose] public def BitwiseExpr.eval {w : Nat} (env : Pos → BitVec w) : BitwiseExpr → BitVec w
  | .zero => 0#w
  | .allOnes => ~~~(0#w)
  | .var p => env p
  | .band a b => a.eval env &&& b.eval env
  | .bor a b => a.eval env ||| b.eval env
  | .bxor a b => a.eval env ^^^ b.eval env
  | .bnot a => ~~~(a.eval env)

/-- Convert a `BitwiseExpr` into a single-bit `BitForm` (independent of bit index `i`). -/
@[expose] public def BitwiseExpr.toBitForm : BitwiseExpr → BitForm
  | .zero => .bfalse
  | .allOnes => .btrue
  | .var p => .atom { w := 0, p := p, i := 0 }
  | .band a b => BitForm.mkAnd a.toBitForm b.toBitForm
  | .bor a b => BitForm.mkOr a.toBitForm b.toBitForm
  | .bxor a b => BitForm.mkXor a.toBitForm b.toBitForm
  | .bnot a => BitForm.mkNot a.toBitForm

/-- Check equivalence of two `BitwiseExpr`s in `O(1)` time independent of width `w`. -/
@[expose] public def checkBitwiseEq (a b : BitwiseExpr) : Bool :=
  BitForm.checkEquiv a.toBitForm b.toBitForm

private theorem BitwiseExpr.toBitForm_sound {w : Nat} (env : Pos → BitVec w)
    (e : BitwiseExpr) (i : Nat) (hi : i < w) :
    e.toBitForm.eval (fun a => (env a.p).getLsbD i) = (e.eval env).getLsbD i := by
  induction e with
  | zero => simp [BitwiseExpr.toBitForm, BitwiseExpr.eval, BitForm.eval]
  | allOnes => simp [BitwiseExpr.toBitForm, BitwiseExpr.eval, BitForm.eval, hi]
  | var p => rfl
  | band a b iha ihb =>
    simp [BitwiseExpr.toBitForm, BitwiseExpr.eval, BitForm.eval_mkAnd, iha, ihb]
  | bor a b iha ihb =>
    simp [BitwiseExpr.toBitForm, BitwiseExpr.eval, BitForm.eval_mkOr, iha, ihb]
  | bxor a b iha ihb =>
    simp [BitwiseExpr.toBitForm, BitwiseExpr.eval, BitForm.eval_mkXor, iha, ihb]
  | bnot a iha =>
    simp only [BitwiseExpr.toBitForm, BitwiseExpr.eval, BitForm.eval_mkNot,
               BitVec.getLsbD_not, decide_eq_true hi, Bool.true_and, iha]

/-- Soundness of `checkBitwiseEq`: proves `a.eval env = b.eval env` for ANY width `w : Nat`
    (even symbolic) in `O(1)` `Kernel.whnf` time. -/
public theorem checkBitwiseEq_sound {w : Nat} (env : Pos → BitVec w) (a b : BitwiseExpr)
    (h : checkBitwiseEq a b = true) : a.eval env = b.eval env := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  let bitEnv : BitAtom → Bool := fun x => (env x.p).getLsbD i
  rw [← BitwiseExpr.toBitForm_sound env a i hi, ← BitwiseExpr.toBitForm_sound env b i hi]
  exact BitForm.checkEquiv_sound bitEnv _ _ h

end ProofLib.BV.BitSliceCert
