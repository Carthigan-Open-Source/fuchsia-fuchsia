/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.LimbCert
public import ProofLib.BV.BvSmt
public meta import Lean
meta import ProofLib.BV.BvSmt

/-!
# Proof-Producing Multi-Limb Polynomial & Carry-Chain Tactic (`ProofLib.BV.LimbSmt`)

- **Layer / Role**: Untrusted proof-automation tactic (`ProofLib:Proof`, zero TCB edits,
  zero `Lean.ofReduceBool`, strictly `[propext, Classical.choice, Quot.sound]`).
- **Purpose**: Lowers multi-limb `Int`, `Nat`, and `BitVec w` equalities and modular
  congruences into multivariate integer polynomial ideal-membership queries over
  `ProofLib.BV.LimbCert.PExpr`, automatically emitting kernel-verified bridge hypotheses
  for widening products (`MUL`/`UMULH`), `AddWithCarry`/`ADDS`/`ADC`/`CINC` carry chains,
  right-shift/mask splits, truncations, Barrett reductions, and Euclidean division/modulo,
  invokes `bv-smt --solve-limb`, and closes the goal via `ProofLib.BV.LimbCert.checkLimbCert`
  using `rfl` in `Kernel.whnf`.
-/

set_option autoImplicit false

namespace ProofLib.BV.LimbSmt

open ProofLib.BV.LimbCert

/-! ## 1. Kernel-Checked Lowering & Bridge Lemmas -/

public section

theorem close_int_eq (env : Nat → Int) (a b : Int)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr)) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = a) (hrhs : evalPExpr env rhs = b)
    (hcheck : checkLimbCert lhs rhs 0 hyps (.const 0) cofactors = true)
    (hhyps : evalHyps env hyps) :
    a = b := by
  rw [← hlhs, ← hrhs]
  exact checkLimbCert_eq env lhs rhs hyps cofactors hcheck hhyps

theorem close_int_emod (env : Nat → Int) (a b p : Int)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = a) (hrhs : evalPExpr env rhs = b)
    (hcheck : checkLimbCert lhs rhs p hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % p = b % p := by
  rw [← hlhs, ← hrhs]
  exact checkLimbCert_emod env lhs rhs p hyps q cofactors hcheck hhyps

theorem close_int_emod_const (env : Nat → Int) (a c p : Int)
    (hc0 : 0 ≤ c) (hcp : c < p)
    (lhs : PExpr) (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = a)
    (hcheck : checkLimbCert lhs (.const c) p hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % p = c := by
  have h := close_int_emod env a c p lhs (.const c) hyps q cofactors hlhs rfl hcheck hhyps
  rw [Int.emod_eq_of_lt hc0 hcp] at h
  exact h

theorem close_nat_mod_const (env : Nat → Int) (a c m : Nat) (hcm : c < m)
    (lhs : PExpr) (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = (a : Int))
    (hcheck : checkLimbCert lhs (.const (c : Int)) (m : Int) hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % m = c := by
  have h := checkLimbCert_nat_mod env a c m lhs (.const (c : Int)) hyps q cofactors hlhs rfl hcheck hhyps
  rw [Nat.mod_eq_of_lt hcm] at h
  exact h

theorem checkLimbCert_nat_mod_of_eq (env : Nat → Int) (a b m mVal : Nat)
    (hm : m = mVal)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = (a : Int))
    (hrhs : evalPExpr env rhs = (b : Int))
    (hcheck : checkLimbCert lhs rhs (mVal : Int) hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % m = b % m := by
  subst hm
  exact checkLimbCert_nat_mod env a b m lhs rhs hyps q cofactors hlhs hrhs hcheck hhyps

theorem close_nat_mod_const_of_eq (env : Nat → Int) (a c m mVal : Nat)
    (hm : m = mVal) (hcm : c < mVal)
    (lhs : PExpr) (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = (a : Int))
    (hcheck : checkLimbCert lhs (.const (c : Int)) (mVal : Int) hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % m = c := by
  subst hm
  exact close_nat_mod_const env a c m hcm lhs hyps q cofactors hlhs hcheck hhyps

theorem close_int_emod_of_eq (env : Nat → Int) (a b p pVal : Int)
    (hp : p = pVal)
    (lhs rhs : PExpr) (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = a) (hrhs : evalPExpr env rhs = b)
    (hcheck : checkLimbCert lhs rhs pVal hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % p = b % p := by
  subst hp
  exact close_int_emod env a b p lhs rhs hyps q cofactors hlhs hrhs hcheck hhyps

theorem close_int_emod_const_of_eq (env : Nat → Int) (a c cVal p pVal : Int)
    (hc : c = cVal) (hp : p = pVal) (hc0 : 0 ≤ cVal) (hcp : cVal < pVal)
    (lhs : PExpr) (hyps : List (PExpr × PExpr)) (q : PExpr) (cofactors : List PExpr)
    (hlhs : evalPExpr env lhs = a)
    (hcheck : checkLimbCert lhs (.const cVal) pVal hyps q cofactors = true)
    (hhyps : evalHyps env hyps) :
    a % p = c := by
  subst hc
  subst hp
  exact close_int_emod_const env a c p hc0 hcp lhs hyps q cofactors hlhs hcheck hhyps

theorem int_pow_split_eq (a : Int) (k k1 k2 : Nat) (v1 v2 v : Int)
    (hk : k = k1 + k2) (h1 : a ^ k1 = v1) (h2 : a ^ k2 = v2) (hv : v1 * v2 = v) :
    a ^ k = v := by
  rw [hk, Int.pow_add, h1, h2, hv]

theorem int_pow_const_eq {a va v : Int} {b vb : Nat} (ha : a = va) (hb : b = vb) (hv : va ^ vb = v) :
    a ^ b = v := by
  rw [ha, hb, hv]

theorem int_add_const_eq {a b va vb v : Int} (ha : a = va) (hb : b = vb) (hv : va + vb = v) :
    a + b = v := by
  rw [ha, hb, hv]

theorem int_sub_const_eq {a b va vb v : Int} (ha : a = va) (hb : b = vb) (hv : va - vb = v) :
    a - b = v := by
  rw [ha, hb, hv]

theorem int_mul_const_eq {a b va vb v : Int} (ha : a = va) (hb : b = vb) (hv : va * vb = v) :
    a * b = v := by
  rw [ha, hb, hv]

theorem int_neg_const_eq {a va v : Int} (ha : a = va) (hv : -va = v) :
    -a = v := by
  rw [ha, hv]

theorem int_ofNat_const_eq {a va : Nat} (ha : a = va) :
    (a : Int) = (va : Int) := by
  rw [ha]

theorem nat_pow_split_eq (a k k1 k2 v1 v2 v : Nat)
    (hk : k = k1 + k2) (h1 : a ^ k1 = v1) (h2 : a ^ k2 = v2) (hv : v1 * v2 = v) :
    a ^ k = v := by
  rw [hk, Nat.pow_add, h1, h2, hv]

theorem nat_pow_const_eq {a b va vb v : Nat} (ha : a = va) (hb : b = vb) (hv : va ^ vb = v) :
    a ^ b = v := by
  rw [ha, hb, hv]

theorem nat_add_const_eq {a b va vb v : Nat} (ha : a = va) (hb : b = vb) (hv : va + vb = v) :
    a + b = v := by
  rw [ha, hb, hv]

theorem nat_sub_const_eq {a b va vb v : Nat} (ha : a = va) (hb : b = vb) (hv : va - vb = v) :
    a - b = v := by
  rw [ha, hb, hv]

theorem nat_mul_const_eq {a b va vb v : Nat} (ha : a = va) (hb : b = vb) (hv : va * vb = v) :
    a * b = v := by
  rw [ha, hb, hv]

theorem nat_div_const_eq {a b va vb v : Nat} (ha : a = va) (hb : b = vb) (hv : va / vb = v) :
    a / b = v := by
  rw [ha, hb, hv]

theorem nat_mod_const_eq {a b va vb v : Nat} (ha : a = va) (hb : b = vb) (hv : va % vb = v) :
    a % b = v := by
  rw [ha, hb, hv]

theorem nat_succ_const_eq {a va v : Nat} (ha : a = va) (hv : va.succ = v) :
    a.succ = v := by
  rw [ha, hv]

theorem bv_mul_const_toNat_no_overflow_int {w : Nat} (x : BitVec w) (c : Nat)
    (hc : c < 2 ^ w) (hlt : x.toNat * c < 2 ^ w) :
    ((x * BitVec.ofNat w c).toNat : Int) = (x.toNat : Int) * (c : Int) := by
  rw [BitVec.toNat_mul, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hc, Nat.mod_eq_of_lt hlt, Int.natCast_mul]

theorem bv_const_mul_toNat_no_overflow_int {w : Nat} (x : BitVec w) (c : Nat)
    (hc : c < 2 ^ w) (hlt : c * x.toNat < 2 ^ w) :
    ((BitVec.ofNat w c * x).toNat : Int) = (c : Int) * (x.toNat : Int) := by
  rw [BitVec.toNat_mul, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hc, Nat.mod_eq_of_lt hlt, Int.natCast_mul]

theorem evalPExpr_var_of_getPos (t : VarEnv) (idx : Nat) (v : Int)
    (h : t.getPos (idx + 1) = v) :
    evalPExpr t.get (.var idx) = v := h

theorem varEnv_getPos_one (v : Int) (l r : VarEnv) :
    (VarEnv.node v l r).getPos 1 = v := rfl

theorem varEnv_getPos_even (v : Int) (l r : VarEnv) (k : Nat) (hk : 2 ≤ k) (hm : k % 2 = 0)
    (w : Int) (h : l.getPos (k / 2) = w) :
    (VarEnv.node v l r).getPos k = w := by
  unfold VarEnv.getPos
  have hnotle : ¬ (k ≤ 1) := by omega
  simp only [hnotle, ↓reduceIte, hm, beq_self_eq_true, h]

theorem varEnv_getPos_odd (v : Int) (l r : VarEnv) (k : Nat) (hk : 2 ≤ k) (hm : k % 2 = 1)
    (w : Int) (h : r.getPos (k / 2) = w) :
    (VarEnv.node v l r).getPos k = w := by
  unfold VarEnv.getPos
  have hnotle : ¬ (k ≤ 1) := by omega
  simp only [hnotle, ↓reduceIte, hm]
  exact h

theorem hyp_eq_of_eval (env : Nat → Int) (l r : PExpr) (a b : Int)
    (hl : evalPExpr env l = a) (hr : evalPExpr env r = b) (hab : a = b) :
    evalPExpr env l = evalPExpr env r :=
  hl.trans (hab.trans hr.symm)

theorem evalPExpr_add_eq (env : Nat → Int) (pa pb : PExpr) (a b : Int)
    (ha : evalPExpr env pa = a) (hb : evalPExpr env pb = b) :
    evalPExpr env (.add pa pb) = a + b := by
  simp only [evalPExpr, ha, hb]

theorem evalPExpr_sub_eq (env : Nat → Int) (pa pb : PExpr) (a b : Int)
    (ha : evalPExpr env pa = a) (hb : evalPExpr env pb = b) :
    evalPExpr env (.sub pa pb) = a - b := by
  simp only [evalPExpr, ha, hb]

theorem evalPExpr_mul_eq (env : Nat → Int) (pa pb : PExpr) (a b : Int)
    (ha : evalPExpr env pa = a) (hb : evalPExpr env pb = b) :
    evalPExpr env (.mul pa pb) = a * b := by
  simp only [evalPExpr, ha, hb]

theorem evalPExpr_neg_eq (env : Nat → Int) (pa : PExpr) (a : Int)
    (ha : evalPExpr env pa = a) :
    evalPExpr env (.neg pa) = -a := by
  simp only [evalPExpr, ha]

theorem evalPExpr_pow_eq (env : Nat → Int) (pa : PExpr) (a : Int) (k : Nat)
    (ha : evalPExpr env pa = a) :
    evalPExpr env (.pow pa k) = a ^ k := by
  simp only [evalPExpr, ha]

theorem evalPExpr_nat_add_eq (env : Nat → Int) (pa pb : PExpr) (a b : Nat)
    (ha : evalPExpr env pa = (a : Int)) (hb : evalPExpr env pb = (b : Int)) :
    evalPExpr env (.add pa pb) = ((a + b : Nat) : Int) := by
  simp only [evalPExpr, ha, hb, Int.natCast_add]

theorem evalPExpr_nat_mul_eq (env : Nat → Int) (pa pb : PExpr) (a b : Nat)
    (ha : evalPExpr env pa = (a : Int)) (hb : evalPExpr env pb = (b : Int)) :
    evalPExpr env (.mul pa pb) = ((a * b : Nat) : Int) := by
  simp only [evalPExpr, ha, hb, Int.natCast_mul]

theorem evalPExpr_nat_pow_eq (env : Nat → Int) (pa : PExpr) (a k : Nat)
    (ha : evalPExpr env pa = (a : Int)) :
    evalPExpr env (.pow pa k) = ((a ^ k : Nat) : Int) := by
  simp only [evalPExpr, ha, Int.natCast_pow]

theorem evalPExpr_nat_sub_eq (env : Nat → Int) (pa pb : PExpr) (a b : Nat)
    (hle : b ≤ a)
    (ha : evalPExpr env pa = (a : Int)) (hb : evalPExpr env pb = (b : Int)) :
    evalPExpr env (.sub pa pb) = ((a - b : Nat) : Int) := by
  simp only [evalPExpr, ha, hb]
  omega

theorem evalPExpr_nat_succ_eq (env : Nat → Int) (pa : PExpr) (a : Nat)
    (ha : evalPExpr env pa = (a : Int)) :
    evalPExpr env (.add pa (.const 1)) = ((a.succ : Nat) : Int) := by
  simp only [evalPExpr, ha]
  omega

theorem bv_add_toNat_no_carry_int {w : Nat} (x y : BitVec w)
    (hlt : x.toNat + y.toNat < 2 ^ w) :
    ((x + y).toNat : Int) = (x.toNat : Int) + (y.toNat : Int) := by
  have h := bv_add_toNat_carry_int x y
  simp only [hlt, ↓reduceIte, Int.zero_mul, Int.add_zero] at h
  exact h

theorem bv_sub_toNat_carry_int {w : Nat} (x y : BitVec w) :
    ((x - y).toNat : Int) =
      (x.toNat : Int) - (y.toNat : Int) +
        (if y.toNat ≤ x.toNat then (0 : Int) else 1) * ((2 ^ w : Nat) : Int) := by
  rw [BitVec.toNat_sub]
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  generalize 2 ^ w = N at hx hy ⊢
  by_cases hle : y.toNat ≤ x.toNat
  · simp only [hle, ↓reduceIte, Int.zero_mul, Int.add_zero]
    have hsum : N - y.toNat + x.toNat = N + (x.toNat - y.toNat) := by omega
    rw [hsum, Nat.add_mod_left, Nat.mod_eq_of_lt (by omega)]
    omega
  · simp only [hle, ↓reduceIte, Int.one_mul]
    rw [Nat.mod_eq_of_lt (by omega)]
    omega

theorem bv_sub_toNat_no_borrow_int {w : Nat} (x y : BitVec w)
    (hle : y.toNat ≤ x.toNat) :
    ((x - y).toNat : Int) = (x.toNat : Int) - (y.toNat : Int) := by
  have h := bv_sub_toNat_carry_int x y
  simp only [hle, ↓reduceIte, Int.zero_mul, Int.add_zero] at h
  exact h

theorem bv_mul_toNat_no_overflow_int {w : Nat} (x y : BitVec w)
    (hlt : x.toNat * y.toNat < 2 ^ w) :
    ((x * y).toNat : Int) = (x.toNat : Int) * (y.toNat : Int) := by
  rw [BitVec.toNat_mul, Nat.mod_eq_of_lt hlt, Int.natCast_mul]

theorem bv_neg_toNat_int {w : Nat} (x : BitVec w) :
    ((-x).toNat : Int) + (x.toNat : Int) =
      (if x.toNat = 0 then (0 : Int) else 1) * ((2 ^ w : Nat) : Int) := by
  rw [BitVec.toNat_neg]
  have hx : x.toNat < 2 ^ w := x.isLt
  generalize 2 ^ w = N at hx ⊢
  by_cases h0 : x.toNat = 0
  · simp [h0]
  · simp only [h0, ↓reduceIte, Int.one_mul]
    rw [Nat.mod_eq_of_lt (by omega)]
    omega

private theorem addWithCarry_c_iff {w : Nat} (x y : BitVec w) (cin : Bool) :
    (Carbon.AddWithCarry x y cin).2.c = true ↔
      2 ^ w ≤ x.toNat + y.toNat + (if cin then 1 else 0) := by
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  cases cin with
  | false =>
    have h := bv_addWithCarry_toNat_int x y false
    have hres : (Carbon.AddWithCarry x y false).1.toNat < 2 ^ w := (Carbon.AddWithCarry x y false).1.isLt
    cases hc : (Carbon.AddWithCarry x y false).2.c <;>
      simp only [hc, ↓reduceIte, Bool.false_eq_true, false_iff, true_iff,
                 Int.one_mul, Int.zero_mul, Int.add_zero] at h ⊢ <;>
      omega
  | true =>
    have h := bv_addWithCarry_toNat_int x y true
    have hres : (Carbon.AddWithCarry x y true).1.toNat < 2 ^ w := (Carbon.AddWithCarry x y true).1.isLt
    cases hc : (Carbon.AddWithCarry x y true).2.c <;>
      simp only [hc, ↓reduceIte, Bool.false_eq_true, false_iff, true_iff,
                 Int.one_mul, Int.zero_mul, Int.add_zero] at h ⊢ <;>
      omega

theorem addWithCarry_c_ite_nat {w : Nat} (x y : BitVec w) (cin : Bool) :
    (if (Carbon.AddWithCarry x y cin).2.c = true then (1 : Nat) else 0) =
      if 2 ^ w ≤ x.toNat + y.toNat + (if cin = true then 1 else 0) then 1 else 0 := by
  by_cases h : (Carbon.AddWithCarry x y cin).2.c = true
  · have hge := (addWithCarry_c_iff x y cin).mp h
    simp [h, hge]
  · have hlt : ¬ (2 ^ w ≤ x.toNat + y.toNat + (if cin = true then 1 else 0)) :=
      fun hge => h ((addWithCarry_c_iff x y cin).mpr hge)
    simp [h, hlt]

theorem addPState_c_ite_nat {w : Nat} (x y : BitVec w) :
    (if (Carbon.addPState x y).c = true then (1 : Nat) else 0) =
      if 2 ^ w ≤ x.toNat + y.toNat then 1 else 0 := by
  have h := addWithCarry_c_iff x y false
  simp only [Bool.false_eq_true, ↓reduceIte, Nat.add_zero] at h
  change (if (Carbon.AddWithCarry x y false).2.c = true then (1 : Nat) else 0) = _
  by_cases hc : (Carbon.AddWithCarry x y false).2.c = true
  · simp [hc, h.mp hc]
  · have hlt : ¬ (2 ^ w ≤ x.toNat + y.toNat) := fun hge => hc (h.mpr hge)
    simp [hc, hlt]

theorem addPState_c_ite_eq {w : Nat} (x y : BitVec w) :
    (if (Carbon.addPState x y).c = true then (1 : Int) else 0) =
      (if x.toNat + y.toNat < 2 ^ w then (0 : Int) else 1) := by
  have h := addWithCarry_c_iff x y false
  simp only [Bool.false_eq_true, ↓reduceIte, Nat.add_zero] at h
  change (if (Carbon.AddWithCarry x y false).2.c = true then (1 : Int) else 0) = _
  by_cases hc : (Carbon.AddWithCarry x y false).2.c = true
  · have hge := h.mp hc
    have hnotlt : ¬ (x.toNat + y.toNat < 2 ^ w) := by omega
    simp [hc, hnotlt]
  · have hlt : x.toNat + y.toNat < 2 ^ w := by
      cases Nat.lt_or_ge (x.toNat + y.toNat) (2 ^ w) with
      | inl hlt => exact hlt
      | inr hge => exact absurd (h.mpr hge) hc
    simp [hc, hlt]

theorem bv_add_addPState_toNat_int {w : Nat} (x y : BitVec w) :
    ((x + y).toNat : Int) +
      (if (Carbon.addPState x y).c = true then (1 : Int) else 0) * ((2 ^ w : Nat) : Int) =
      (x.toNat : Int) + (y.toNat : Int) := by
  rw [addPState_c_ite_eq]
  exact bv_add_toNat_carry_int x y

theorem subPState_c_ite_eq {w : Nat} (x y : BitVec w) :
    (if (Carbon.subPState x y).c = true then (1 : Int) else 0) =
      (if y.toNat ≤ x.toNat then (1 : Int) else 0) := by
  have h := addWithCarry_c_iff x (~~~y) true
  simp only [↓reduceIte, BitVec.toNat_not] at h
  have hy : y.toNat < 2 ^ w := y.isLt
  change (if (Carbon.AddWithCarry x (~~~y) true).2.c = true then (1 : Int) else 0) = _
  by_cases hc : (Carbon.AddWithCarry x (~~~y) true).2.c = true
  · have hge := h.mp hc
    have hle : y.toNat ≤ x.toNat := by omega
    simp [hc, hle]
  · have hlt : ¬ (y.toNat ≤ x.toNat) := by
      intro hle
      exact hc (h.mpr (by omega))
    simp [hc, hlt]

theorem bv_addWithCarry_carry_eq_zero {w : Nat} (x y : BitVec w) (cin : Bool)
    (hlt : x.toNat + y.toNat + (if cin = true then 1 else 0) < 2 ^ w) :
    (if (Carbon.AddWithCarry x y cin).2.c = true then (1 : Int) else 0) = 0 := by
  have h := addWithCarry_c_iff x y cin
  have hnc : ¬ ((Carbon.AddWithCarry x y cin).2.c = true) := fun hc => by
    have := h.mp hc
    omega
  simp [hnc]

theorem bv_addWithCarry_carry_eq_one {w : Nat} (x y : BitVec w) (cin : Bool)
    (hge : 2 ^ w ≤ x.toNat + y.toNat + (if cin = true then 1 else 0)) :
    (if (Carbon.AddWithCarry x y cin).2.c = true then (1 : Int) else 0) = 1 := by
  have hc := (addWithCarry_c_iff x y cin).mpr hge
  simp [hc]

theorem bv_bool_ite_eq_zero_of_false (c : Bool) (hc : c = false) :
    (if c = true then (1 : Int) else 0) = 0 := by
  simp [hc]

theorem bv_bool_ite_eq_one_of_true (c : Bool) (hc : c = true) :
    (if c = true then (1 : Int) else 0) = 1 := by
  simp [hc]

theorem bv_prop_ite_zero_one_eq_zero (P : Prop) [Decidable P] (h : P) :
    (if P then (0 : Int) else 1) = 0 := by
  simp [h]

theorem bv_prop_ite_zero_one_eq_one (P : Prop) [Decidable P] (h : ¬ P) :
    (if P then (0 : Int) else 1) = 1 := by
  simp [h]

theorem bv_setWidth_toNat_of_le_int {w v : Nat} (h : w ≤ v) (x : BitVec w) :
    ((x.setWidth v).toNat : Int) = (x.toNat : Int) := by
  rw [BitVec.toNat_setWidth_of_le h]

theorem bv_setWidth_toNat_of_lt_int {w v : Nat} (x : BitVec w) (hlt : x.toNat < 2 ^ v) :
    ((x.setWidth v).toNat : Int) = (x.toNat : Int) := by
  rw [BitVec.toNat_setWidth, Nat.mod_eq_of_lt hlt]

theorem bv_rshift_toNat_lt {w k v : Nat} (h : w ≤ k + v) (x : BitVec w) :
    (x >>> k).toNat < 2 ^ v := by
  rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
  rw [Nat.div_lt_iff_lt_mul (Nat.two_pow_pos k)]
  calc
    x.toNat < 2 ^ w := x.isLt
    _ ≤ 2 ^ (k + v) := Nat.pow_le_pow_right (by omega) h
    _ = 2 ^ k * 2 ^ v := Nat.pow_add 2 k v
    _ = 2 ^ v * 2 ^ k := Nat.mul_comm _ _

theorem bv_lshift_toNat_no_overflow_int {w k : Nat} (x : BitVec w)
    (hlt : x.toNat * 2 ^ k < 2 ^ w) :
    ((x <<< k).toNat : Int) = (x.toNat : Int) * ((2 ^ k : Nat) : Int) := by
  rw [BitVec.toNat_shiftLeft, Nat.shiftLeft_eq, Nat.mod_eq_of_lt hlt, Int.natCast_mul]

theorem bv_lshift_toNat_div_mod_int {w k : Nat} (x : BitVec w) :
    ((x <<< k).toNat : Int) +
      ((x.toNat * 2 ^ k / 2 ^ w : Nat) : Int) * ((2 ^ w : Nat) : Int) =
      (x.toNat : Int) * ((2 ^ k : Nat) : Int) := by
  rw [BitVec.toNat_shiftLeft, Nat.shiftLeft_eq]
  have hnat : (x.toNat * 2 ^ k) % 2 ^ w + (x.toNat * 2 ^ k / 2 ^ w) * 2 ^ w = x.toNat * 2 ^ k := by
    rw [Nat.add_comm, Nat.mul_comm]
    exact Nat.div_add_mod (x.toNat * 2 ^ k) (2 ^ w)
  exact_mod_cast hnat

theorem bv_rshift_mask_zero_of_mod_zero {w k : Nat} (hk : k ≤ w) (x : BitVec w)
    (hmod : x.toNat % 2 ^ k = 0) :
    ((x &&& BitVec.ofNat w (2 ^ k - 1)).toNat : Int) = 0 := by
  have hpow_le : 2 ^ k ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) hk
  have hpow_pos : 0 < 2 ^ k := Nat.two_pow_pos k
  have hmask_lt : 2 ^ k - 1 < 2 ^ w := by omega
  rw [BitVec.toNat_and, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hmask_lt,
      Nat.and_two_pow_sub_one_eq_mod, hmod]
  rfl

theorem bv_and_comm_toNat_int {w : Nat} (x y : BitVec w) :
    ((x &&& y).toNat : Int) = ((y &&& x).toNat : Int) := by
  rw [BitVec.and_comm]

theorem bv_mul_neg_add_toNat_int {w : Nat} (a b : BitVec w) (c d : Nat)
    (hcd : c + d = 2 ^ w) (hd : 0 < d) (hle : a.toNat * d ≤ b.toNat) :
    ((a * BitVec.ofNat w c + b).toNat : Int) = (b.toNat : Int) - (a.toNat : Int) * (d : Int) := by
  rw [BitVec.toNat_add, BitVec.toNat_mul, BitVec.toNat_ofNat]
  have hc_lt : c < 2 ^ w := by omega
  have hb : b.toNat < 2 ^ w := b.isLt
  rw [Nat.mod_eq_of_lt hc_lt, Nat.mod_add_mod]
  have hdecomp : a.toNat * c + b.toNat = (b.toNat - a.toNat * d) + 2 ^ w * a.toNat := by
    have hc_eq : c = 2 ^ w - d := by omega
    rw [hc_eq, Nat.mul_sub_left_distrib]
    have hmul : a.toNat * d ≤ a.toNat * 2 ^ w := Nat.mul_le_mul_left _ (by omega)
    rw [Nat.mul_comm (2 ^ w) a.toNat]
    omega
  rw [hdecomp, Nat.add_mul_mod_self_left, Nat.mod_eq_of_lt (by omega)]
  omega

theorem bv_add_mul_neg_toNat_int {w : Nat} (a b : BitVec w) (c d : Nat)
    (hcd : c + d = 2 ^ w) (hd : 0 < d) (hle : a.toNat * d ≤ b.toNat) :
    ((b + a * BitVec.ofNat w c).toNat : Int) = (b.toNat : Int) - (a.toNat : Int) * (d : Int) := by
  rw [BitVec.add_comm]
  exact bv_mul_neg_add_toNat_int a b c d hcd hd hle

theorem bv_const_mul_neg_add_toNat_int {w : Nat} (a b : BitVec w) (c d : Nat)
    (hcd : c + d = 2 ^ w) (hd : 0 < d) (hle : a.toNat * d ≤ b.toNat) :
    ((BitVec.ofNat w c * a + b).toNat : Int) = (b.toNat : Int) - (a.toNat : Int) * (d : Int) := by
  rw [BitVec.mul_comm]
  exact bv_mul_neg_add_toNat_int a b c d hcd hd hle

theorem bv_add_const_mul_neg_toNat_int {w : Nat} (a b : BitVec w) (c d : Nat)
    (hcd : c + d = 2 ^ w) (hd : 0 < d) (hle : a.toNat * d ≤ b.toNat) :
    ((b + BitVec.ofNat w c * a).toNat : Int) = (b.toNat : Int) - (a.toNat : Int) * (d : Int) := by
  rw [BitVec.mul_comm]
  exact bv_add_mul_neg_toNat_int a b c d hcd hd hle

theorem bv_wide_mul_rshift_le {w v k : Nat} (x : BitVec w) (m d : Nat)
    (hwv : w ≤ v) (hprod : (2 ^ w - 1) * m < 2 ^ v) (hmv : m < 2 ^ v) (hmd : m * d ≤ 2 ^ k) :
    ((((x.setWidth v * BitVec.ofNat v m) >>> k).setWidth w).toNat) * d ≤ x.toNat := by
  have hx : x.toNat < 2 ^ w := x.isLt
  have hxm_lt : x.toNat * m < 2 ^ v := by
    have h1 : x.toNat * m ≤ (2 ^ w - 1) * m := Nat.mul_le_mul_right m (by omega)
    omega
  have hq : (((x.setWidth v * BitVec.ofNat v m) >>> k).setWidth w).toNat ≤ (x.toNat * m) / 2 ^ k := by
    rw [BitVec.toNat_setWidth, BitVec.toNat_ushiftRight, BitVec.toNat_mul,
        BitVec.toNat_setWidth_of_le hwv, BitVec.toNat_ofNat,
        Nat.mod_eq_of_lt hmv, Nat.mod_eq_of_lt hxm_lt, Nat.shiftRight_eq_div_pow]
    exact Nat.mod_le _ _
  have hstep1 : (((x.setWidth v * BitVec.ofNat v m) >>> k).setWidth w).toNat * d * 2 ^ k ≤
      x.toNat * 2 ^ k := by
    calc
      (((x.setWidth v * BitVec.ofNat v m) >>> k).setWidth w).toNat * d * 2 ^ k
          ≤ ((x.toNat * m) / 2 ^ k) * d * 2 ^ k :=
        Nat.mul_le_mul_right _ (Nat.mul_le_mul_right d hq)
      _ = ((x.toNat * m) / 2 ^ k) * 2 ^ k * d := by
        rw [Nat.mul_right_comm]
      _ ≤ (x.toNat * m) * d :=
        Nat.mul_le_mul_right d (Nat.div_mul_le_self (x.toNat * m) (2 ^ k))
      _ = x.toNat * (m * d) := Nat.mul_assoc _ _ _
      _ ≤ x.toNat * 2 ^ k := Nat.mul_le_mul_left x.toNat hmd
  exact Nat.le_of_mul_le_mul_right hstep1 (Nat.two_pow_pos k)

theorem int_ite_eq_linear (P : Prop) [Decidable P] (a b : Int) :
    (if P then a else b) = a + (if P then (0 : Int) else 1) * (b - a) := by
  by_cases h : P <;> simp [h] <;> omega

theorem int_ite_bool_eq_linear (c : Bool) (a b : Int) :
    (if c = true then a else b) = b + (if c = true then (1 : Int) else 0) * (a - b) := by
  cases c <;> simp <;> omega

theorem int_ite_decide_eq (P : Prop) [Decidable P] (a b : Int) :
    (if decide P = true then a else b) = (if P then a else b) := by
  by_cases h : P <;> simp [h]

theorem bv_toNat_ite_int {w : Nat} (P : Prop) [Decidable P] (a b : BitVec w) :
    (((if P then a else b : BitVec w).toNat) : Int) =
      if P then (a.toNat : Int) else (b.toNat : Int) := by
  by_cases h : P <;> simp [h]

theorem nat_ite_int (P : Prop) [Decidable P] (a b : Nat) :
    (((if P then a else b : Nat)) : Int) = if P then (a : Int) else (b : Int) := by
  by_cases h : P <;> simp [h]

theorem int_cond_eq_ite (c : Bool) (a b : Int) :
    cond c a b = if c = true then a else b := by
  cases c <;> rfl

theorem nat_cond_int (c : Bool) (a b : Nat) :
    ((cond c a b : Nat) : Int) = if c = true then (a : Int) else (b : Int) := by
  cases c <;> rfl

theorem bv_toNat_cond_int {w : Nat} (c : Bool) (a b : BitVec w) :
    ((cond c a b).toNat : Int) = if c = true then (a.toNat : Int) else (b.toNat : Int) := by
  cases c <;> rfl

theorem bool_toNat_int (c : Bool) :
    ((c.toNat : Nat) : Int) = if c = true then (1 : Int) else 0 := by
  cases c <;> rfl

theorem bv_toNat_ofNat_int (w n : Nat) :
    ((BitVec.ofNat w n).toNat : Int) = ((n % 2 ^ w : Nat) : Int) := by
  rw [BitVec.toNat_ofNat]

theorem bv_ushiftRight_bv_toNat_eq {w v : Nat} (x : BitVec w) (s : BitVec v) :
    ((x >>> s).toNat : Int) = ((x >>> s.toNat).toNat : Int) := by
  rfl

theorem bv_lshift_bv_toNat_eq {w v : Nat} (x : BitVec w) (s : BitVec v) :
    ((x <<< s).toNat : Int) = ((x <<< s.toNat).toNat : Int) := by
  rfl

theorem bv_extractLsb'_toNat_int {w : Nat} (start len : Nat) (x : BitVec w) :
    ((x.extractLsb' start len).toNat : Int) = (((x >>> start).setWidth len).toNat : Int) := by
  simp [BitVec.extractLsb'_toNat, BitVec.toNat_setWidth, BitVec.toNat_ushiftRight]

theorem int_one_sub_bool_ite (c : Bool) :
    (1 : Int) - (if c = true then (1 : Int) else 0) = if c = true then (0 : Int) else 1 := by
  cases c <;> rfl

theorem bv_eq_toNat_int {w : Nat} {a b : BitVec w} (h : a = b) :
    (a.toNat : Int) = (b.toNat : Int) :=
  congrArg (fun v => (v.toNat : Int)) h

theorem nat_eq_toInt {a b : Nat} (h : a = b) :
    (a : Int) = (b : Int) :=
  congrArg Int.ofNat h

end

/-! ## 2. Options & Wire Codec (`bv-smt --solve-limb`) -/

public meta section

open Lean Meta Elab Tactic

register_option proofLib.limb.timeoutMs : Nat := {
  defValue := 2000
  descr := "Wall-clock timeout in milliseconds for `bv-smt --solve-limb`."
}

register_option proofLib.limb.trace : Bool := {
  defValue := false
  descr := "Log `limb_smt` JSON requests, returned certificates, and lowering diagnostics."
}

/-- Meta-phase polynomial AST mirroring `ProofLib.BV.LimbCert.PExpr` and the Rust
    `bv-smt --solve-limb` wire schema (`PolyExpr`). -/
private inductive MetaPoly where
  | const (c : Int)
  | var (idx : Nat)
  | add (a b : MetaPoly)
  | sub (a b : MetaPoly)
  | mul (a b : MetaPoly)
  | neg (a : MetaPoly)
  | pow (a : MetaPoly) (k : Nat)
  deriving BEq, DecidableEq, Repr, Inhabited

private partial def pexprToJson : MetaPoly → Json
  | .const c =>
    Json.mkObj [("op", Json.str "Const"), ("val", Json.str (toString c))]
  | .var id =>
    Json.mkObj [("op", Json.str "Var"), ("id", Json.num id)]
  | .add a b =>
    Json.mkObj [("op", Json.str "Add"), ("a", pexprToJson a), ("b", pexprToJson b)]
  | .sub a b =>
    Json.mkObj [("op", Json.str "Sub"), ("a", pexprToJson a), ("b", pexprToJson b)]
  | .mul a b =>
    Json.mkObj [("op", Json.str "Mul"), ("a", pexprToJson a), ("b", pexprToJson b)]
  | .neg a =>
    Json.mkObj [("op", Json.str "Neg"), ("a", pexprToJson a)]
  | .pow a k =>
    Json.mkObj [("op", Json.str "Pow"), ("base", pexprToJson a), ("exp", Json.num k)]

private def parseDecNat (s : String) : Except String Nat := do
  if s.isEmpty then
    throw "empty decimal integer"
  let mut acc : Nat := 0
  for c in s.toList do
    if '0' ≤ c && c ≤ '9' then
      acc := acc * 10 + (c.toNat - '0'.toNat)
    else
      throw s!"invalid digit `{c}` in integer `{s}`"
  return acc

private def parseDecInt (s : String) : Except String Int := do
  let s := s.trimAscii.toString
  if s.startsWith "-" then
    let n ← parseDecNat (s.drop 1).toString
    return -(n : Int)
  else if s.startsWith "+" then
    let n ← parseDecNat (s.drop 1).toString
    return (n : Int)
  else
    let n ← parseDecNat s
    return (n : Int)

private def jField (j : Json) (k : String) : Except String Json :=
  j.getObjVal? k

private partial def parsePExpr (j : Json) : Except String MetaPoly := do
  let op ← (← jField j "op").getStr?
  match op with
  | "Const" =>
    let valJson ← jField j "val"
    let s ← valJson.getStr?
    return .const (← parseDecInt s)
  | "Var" =>
    return .var (← (← jField j "id").getNat?)
  | "Add" =>
    return .add (← parsePExpr (← jField j "a")) (← parsePExpr (← jField j "b"))
  | "Sub" =>
    return .sub (← parsePExpr (← jField j "a")) (← parsePExpr (← jField j "b"))
  | "Mul" =>
    return .mul (← parsePExpr (← jField j "a")) (← parsePExpr (← jField j "b"))
  | "Neg" =>
    return .neg (← parsePExpr (← jField j "a"))
  | "Pow" =>
    return .pow (← parsePExpr (← jField j "base")) (← (← jField j "exp").getNat?)
  | other => throw s!"unknown PolyExpr op `{other}`"

private inductive LimbResponse where
  | proved (quotient : MetaPoly) (cofactors : List MetaPoly)
  | unknown (reason : String)
  deriving Repr, Inhabited

private def parseLimbResponse (jsonStr : String) : Except String LimbResponse := do
  let j ← Json.parse jsonStr
  let status ← (← jField j "status").getStr?
  match status with
  | "proved" =>
    let q ← parsePExpr (← jField j "quotient")
    let cofArr ← (← jField j "cofactors").getArr?
    let mut cofs : List MetaPoly := []
    for cJson in cofArr.toList.reverse do
      cofs := (← parsePExpr cJson) :: cofs
    return .proved q cofs
  | "unknown" =>
    return .unknown (← (← jField j "reason").getStr?)
  | other => throw s!"unknown LimbResponse status `{other}`"

private def mkLimbRequestJson (lhs rhs : MetaPoly) (modulus : Int)
    (hyps : List (MetaPoly × MetaPoly)) (timeoutMs : Nat) : String :=
  let hypsJson := Json.arr <| hyps.toArray.map fun (l, r) =>
    Json.mkObj [("lhs", pexprToJson l), ("rhs", pexprToJson r)]
  let obj := Json.mkObj [
    ("lhs", pexprToJson lhs),
    ("rhs", pexprToJson rhs),
    ("modulus", Json.str (toString modulus)),
    ("hyps", hypsJson),
    ("timeout_ms", Json.num timeoutMs)
  ]
  obj.compress

private def runLimbSmt (reqJson : String) (timeoutMs : Nat) : CoreM LimbResponse := do
  let bin ← ProofLib.BV.BvSmt.findBvSmt
  let child ← IO.Process.spawn {
    cmd := bin.toString
    args := #["--solve-limb", "--timeout-ms", toString timeoutMs]
    stdin := .piped
    stdout := .piped
    stderr := .piped
  }
  let child ← do
    let (stdin, child) ← child.takeStdin
    stdin.putStr reqJson
    stdin.flush
    pure child
  let stdout ← child.stdout.readToEnd
  let stderr ← child.stderr.readToEnd
  let exitCode ← child.wait
  if exitCode != 0 then
    throwError "limb_smt: solver exited with code {exitCode}: {stderr.trimAscii.toString}"
  match parseLimbResponse stdout.trimAscii.toString with
  | .ok resp => return resp
  | .error err => throwError "limb_smt: failed to parse solver response: {err}\nraw: {stdout}"

/-! ## 3. Canonical `Expr` Constructors for `PExpr`, `Int`, and `VarEnv` -/

private def mkCanonicalIntExpr (c : Int) : Expr :=
  match c with
  | Int.ofNat n => mkApp (mkConst ``Int.ofNat) (mkRawNatLit n)
  | Int.negSucc n => mkApp (mkConst ``Int.negSucc) (mkRawNatLit n)

private partial def pexprToExpr : MetaPoly → Expr
  | .const c => mkApp (mkConst ``ProofLib.BV.LimbCert.PExpr.const) (mkCanonicalIntExpr c)
  | .var idx => mkApp (mkConst ``ProofLib.BV.LimbCert.PExpr.var) (mkRawNatLit idx)
  | .add a b => mkApp2 (mkConst ``ProofLib.BV.LimbCert.PExpr.add) (pexprToExpr a) (pexprToExpr b)
  | .sub a b => mkApp2 (mkConst ``ProofLib.BV.LimbCert.PExpr.sub) (pexprToExpr a) (pexprToExpr b)
  | .mul a b => mkApp2 (mkConst ``ProofLib.BV.LimbCert.PExpr.mul) (pexprToExpr a) (pexprToExpr b)
  | .neg a => mkApp (mkConst ``ProofLib.BV.LimbCert.PExpr.neg) (pexprToExpr a)
  | .pow a k => mkApp2 (mkConst ``ProofLib.BV.LimbCert.PExpr.pow) (pexprToExpr a) (mkRawNatLit k)

private def mkPExprListExpr (xs : List MetaPoly) : Expr :=
  let ty := mkConst ``ProofLib.BV.LimbCert.PExpr
  let nil := mkApp (mkConst ``List.nil [0]) ty
  let cons := mkApp (mkConst ``List.cons [0]) ty
  xs.foldr (fun x acc => mkApp2 cons (pexprToExpr x) acc) nil

private def mkHypPairListExpr (xs : List (MetaPoly × MetaPoly)) : Expr :=
  let pty := mkConst ``ProofLib.BV.LimbCert.PExpr
  let pairTy := mkApp2 (mkConst ``Prod [0, 0]) pty pty
  let nil := mkApp (mkConst ``List.nil [0]) pairTy
  let cons := mkApp (mkConst ``List.cons [0]) pairTy
  let mkPair := mkApp2 (mkConst ``Prod.mk [0, 0]) pty pty
  xs.foldr (fun (l, r) acc => mkApp2 cons (mkApp2 mkPair (pexprToExpr l) (pexprToExpr r)) acc) nil

private inductive VarTree where
  | empty
  | node (val : Expr) (l r : VarTree)

private partial def VarTree.insertPos (t : VarTree) (k : Nat) (val : Expr) : VarTree :=
  if k ≤ 1 then
    match t with
    | .empty => .node val .empty .empty
    | .node _ l r => .node val l r
  else if k % 2 == 0 then
    match t with
    | .empty => .node (mkCanonicalIntExpr 0) (VarTree.empty.insertPos (k / 2) val) .empty
    | .node v l r => .node v (l.insertPos (k / 2) val) r
  else
    match t with
    | .empty => .node (mkCanonicalIntExpr 0) .empty (VarTree.empty.insertPos (k / 2) val)
    | .node v l r => .node v l (r.insertPos (k / 2) val)

private partial def VarTree.toExpr : VarTree → Expr
  | .empty => mkConst ``ProofLib.BV.LimbCert.VarEnv.empty
  | .node v l r => mkApp3 (mkConst ``ProofLib.BV.LimbCert.VarEnv.node) v l.toExpr r.toExpr

private def buildVarTree (atoms : Array Expr) : VarTree :=
  (atoms.foldl (init := (0, VarTree.empty)) fun (i, t) a =>
    (i + 1, t.insertPos (i + 1) a)).2

/-- Construct an `O(log N)` path proof `t.toExpr.getPos k = v` without unfolding `v` in `Kernel.whnf`. -/
private partial def VarTree.mkGetPosProof (t : VarTree) (k : Nat) : Expr × Expr :=
  match t with
  | .empty =>
    let z := mkCanonicalIntExpr 0
    (z, mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) z)
  | .node v l r =>
    if k ≤ 1 then
      (v, mkApp3 (mkConst ``varEnv_getPos_one) v l.toExpr r.toExpr)
    else
      let kE := mkRawNatLit k
      let hk := mkApp3 (mkConst ``Nat.le_of_ble_eq_true) (mkRawNatLit 2) kE
        (mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) (mkConst ``Bool.true))
      if k % 2 == 0 then
        let (w, hSub) := l.mkGetPosProof (k / 2)
        let hm := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkRawNatLit 0)
        (w, mkAppN (mkConst ``varEnv_getPos_even) #[v, l.toExpr, r.toExpr, kE, hk, hm, w, hSub])
      else
        let (w, hSub) := r.mkGetPosProof (k / 2)
        let hm := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkRawNatLit 1)
        (w, mkAppN (mkConst ``varEnv_getPos_odd) #[v, l.toExpr, r.toExpr, kE, hk, hm, w, hSub])

private def mkEvalVarProof (varTree : VarTree) (envTreeExpr : Expr) (idx : Nat) : Expr :=
  let (w, hPos) := varTree.mkGetPosProof (idx + 1)
  mkApp4 (mkConst ``evalPExpr_var_of_getPos) envTreeExpr (mkRawNatLit idx) w hPos

private def mkIntRefl (e : Expr) : Expr :=
  mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) e

private def mkNatCastInt (n : Expr) : Expr :=
  mkApp (mkConst ``Int.ofNat) n

private def mkBvToNat (w bv : Expr) : Expr :=
  mkApp2 (mkConst ``BitVec.toNat) w bv

private def mkBvToNatInt (w bv : Expr) : Expr :=
  mkNatCastInt (mkBvToNat w bv)

private def mkBoolEqTrue (c : Expr) : Expr :=
  mkApp3 (mkConst ``Eq [1]) (mkConst ``Bool) c (mkConst ``Bool.true)

private def mkOfNatIntLit (n : Nat) : Expr :=
  mkApp3 (mkConst ``OfNat.ofNat [0]) (mkConst ``Int) (mkRawNatLit n)
    (mkApp (mkConst ``instOfNat) (mkRawNatLit n))

private def mkBoolIteInt (c : Expr) : Expr :=
  let eqP := mkBoolEqTrue c
  let dec := mkApp2 (mkConst ``instDecidableEqBool) c (mkConst ``Bool.true)
  mkApp5 (mkConst ``ite [1]) (mkConst ``Int) eqP dec
    (mkOfNatIntLit 1) (mkOfNatIntLit 0)

private def mkPropIteZeroOneInt (p dec : Expr) : Expr :=
  mkApp5 (mkConst ``ite [1]) (mkConst ``Int) p dec
    (mkOfNatIntLit 0) (mkOfNatIntLit 1)

private def mkPropIteOneZeroInt (p dec : Expr) : Expr :=
  mkApp5 (mkConst ``ite [1]) (mkConst ``Int) p dec
    (mkOfNatIntLit 1) (mkOfNatIntLit 0)

/-! ## 4. Lowering Proof AST (`LowerPf`) -/

/-- Delayed `evalPExpr env pe = e` proof tree parameterized over the final `env : Nat → Int`. -/
private inductive LowerPf where
  | rfl (rhs : Expr)
  | var (idx : Nat)
  | add (pa pb : MetaPoly) (ea eb : Expr) (ha hb : LowerPf)
  | sub (pa pb : MetaPoly) (ea eb : Expr) (ha hb : LowerPf)
  | mul (pa pb : MetaPoly) (ea eb : Expr) (ha hb : LowerPf)
  | neg (pa : MetaPoly) (ea : Expr) (ha : LowerPf)
  | pow (pa : MetaPoly) (ea : Expr) (k : Nat) (ha : LowerPf)
  | natAdd (pa pb : MetaPoly) (ea eb : Expr) (ha hb : LowerPf)
  | natMul (pa pb : MetaPoly) (ea eb : Expr) (ha hb : LowerPf)
  | natPow (pa : MetaPoly) (ea : Expr) (k : Nat) (ha : LowerPf)
  | natSub (pa pb : MetaPoly) (ea eb : Expr) (hle : Expr) (ha hb : LowerPf)
  | natSucc (pa : MetaPoly) (ea : Expr) (ha : LowerPf)
  | trans (pa : MetaPoly) (mid rhs : Expr) (h1 : LowerPf) (h2 : Expr)
  deriving Inhabited

private partial def LowerPf.toExpr (envRef envTreeExpr : Expr) (varTree : VarTree) : LowerPf → Expr
  | .rfl rhs => mkIntRefl rhs
  | .var idx => mkEvalVarProof varTree envTreeExpr idx
  | .add pa pb ea eb ha hb =>
    mkAppN (mkConst ``evalPExpr_add_eq)
      #[envRef, pexprToExpr pa, pexprToExpr pb, ea, eb,
        ha.toExpr envRef envTreeExpr varTree, hb.toExpr envRef envTreeExpr varTree]
  | .sub pa pb ea eb ha hb =>
    mkAppN (mkConst ``evalPExpr_sub_eq)
      #[envRef, pexprToExpr pa, pexprToExpr pb, ea, eb,
        ha.toExpr envRef envTreeExpr varTree, hb.toExpr envRef envTreeExpr varTree]
  | .mul pa pb ea eb ha hb =>
    mkAppN (mkConst ``evalPExpr_mul_eq)
      #[envRef, pexprToExpr pa, pexprToExpr pb, ea, eb,
        ha.toExpr envRef envTreeExpr varTree, hb.toExpr envRef envTreeExpr varTree]
  | .neg pa ea ha =>
    mkAppN (mkConst ``evalPExpr_neg_eq)
      #[envRef, pexprToExpr pa, ea, ha.toExpr envRef envTreeExpr varTree]
  | .pow pa ea k ha =>
    mkAppN (mkConst ``evalPExpr_pow_eq)
      #[envRef, pexprToExpr pa, ea, mkRawNatLit k, ha.toExpr envRef envTreeExpr varTree]
  | .natAdd pa pb ea eb ha hb =>
    mkAppN (mkConst ``evalPExpr_nat_add_eq)
      #[envRef, pexprToExpr pa, pexprToExpr pb, ea, eb,
        ha.toExpr envRef envTreeExpr varTree, hb.toExpr envRef envTreeExpr varTree]
  | .natMul pa pb ea eb ha hb =>
    mkAppN (mkConst ``evalPExpr_nat_mul_eq)
      #[envRef, pexprToExpr pa, pexprToExpr pb, ea, eb,
        ha.toExpr envRef envTreeExpr varTree, hb.toExpr envRef envTreeExpr varTree]
  | .natPow pa ea k ha =>
    mkAppN (mkConst ``evalPExpr_nat_pow_eq)
      #[envRef, pexprToExpr pa, ea, mkRawNatLit k, ha.toExpr envRef envTreeExpr varTree]
  | .natSub pa pb ea eb hle ha hb =>
    mkAppN (mkConst ``evalPExpr_nat_sub_eq)
      #[envRef, pexprToExpr pa, pexprToExpr pb, ea, eb, hle,
        ha.toExpr envRef envTreeExpr varTree, hb.toExpr envRef envTreeExpr varTree]
  | .natSucc pa ea ha =>
    mkAppN (mkConst ``evalPExpr_nat_succ_eq)
      #[envRef, pexprToExpr pa, ea, ha.toExpr envRef envTreeExpr varTree]
  | .trans pa mid rhs h1 h2 =>
    let lhs := mkApp2 (mkConst ``evalPExpr) envRef (pexprToExpr pa)
    mkApp6 (mkConst ``Eq.trans [1]) (mkConst ``Int) lhs mid rhs
      (h1.toExpr envRef envTreeExpr varTree) h2

private structure LowerRes where
  pe : MetaPoly
  pf : LowerPf
  deriving Inhabited

/-! ## 5. Expression Inspection & Constant Folding Helpers -/

private def isFastDefEq (a b : Expr) : MetaM Bool := do
  if a == b then
    return true
  withTransparency .reducible (isDefEq a b)

private partial def stripMDataLet (e : Expr) : MetaM Expr := do
  let e := (← instantiateMVars e).consumeMData
  if e.isLet then
    return ← stripMDataLet (e.letBody!.instantiate1 e.letValue!)
  return e

private partial def unfoldLetFVars (e : Expr) : MetaM Expr := do
  let e ← stripMDataLet e
  if e.isFVar then
    if let some val := (← e.fvarId!.getDecl).value? then
      return ← unfoldLetFVars val
  return e

private partial def isPow2Nat? (n : Nat) : Option Nat :=
  if n == 0 then none
  else
    let rec go (x k : Nat) : Option Nat :=
      if x == 1 then some k
      else if x % 2 == 1 then none
      else go (x / 2) (k + 1)
    go n 0

mutual

private partial def evalConstNatAux? (fuel : Nat) (e : Expr) : MetaM (Option Nat) := do
  if fuel == 0 then return none
  let e ← unfoldLetFVars e
  match e with
  | .lit (.natVal n) => return some n
  | .const nm _ =>
    if nm == ``Nat.zero then return some 0
    if let some (.defnInfo info) := (← getEnv).find? nm then
      if info.levelParams.isEmpty && !info.type.isForall then
        return ← evalConstNatAux? (fuel - 1) info.value
    return none
  | _ =>
    if e.isAppOfArity ``OfNat.ofNat 3 then
      return ← evalConstNatAux? (fuel - 1) (e.getArg! 1)
    if e.isAppOfArity ``Nat.succ 1 then
      return (← evalConstNatAux? (fuel - 1) (e.getArg! 0)).map (· + 1)
    if e.isAppOfArity ``HAdd.hAdd 6 || e.isAppOfArity ``Nat.add 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        return some (na + nb)
    if e.isAppOfArity ``HSub.hSub 6 || e.isAppOfArity ``Nat.sub 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        return some (na - nb)
    if e.isAppOfArity ``HMul.hMul 6 || e.isAppOfArity ``Nat.mul 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        return some (na * nb)
    if e.isAppOfArity ``HDiv.hDiv 6 || e.isAppOfArity ``Nat.div 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        return some (na / nb)
    if e.isAppOfArity ``HMod.hMod 6 || e.isAppOfArity ``Nat.mod 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        return some (na % nb)
    if e.isAppOfArity ``HPow.hPow 6 || e.isAppOfArity ``Nat.pow 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        if nb ≤ 2048 then
          return some (na ^ nb)
    if e.isAppOfArity ``HShiftLeft.hShiftLeft 6 || e.isAppOfArity ``Nat.shiftLeft 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        if nb ≤ 2048 then
          return some (na <<< nb)
    if e.isAppOfArity ``HShiftRight.hShiftRight 6 || e.isAppOfArity ``Nat.shiftRight 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some na, some nb) := (← evalConstNatAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        return some (na >>> nb)
    if e.isAppOfArity ``BitVec.toNat 2 then
      if let some (_, v) ← evalConstBvAux? (fuel - 1) (e.getArg! 1) then
        return some v
    return none

private partial def evalConstBvAux? (fuel : Nat) (e : Expr) : MetaM (Option (Nat × Nat)) := do
  if fuel == 0 then return none
  let e ← unfoldLetFVars e
  if e.isAppOfArity ``OfNat.ofNat 3 then
    let ty ← whnf (e.getArg! 0)
    if ty.isAppOfArity ``BitVec 1 then
      if let (some w, some n) :=
          (← evalConstNatAux? (fuel - 1) (ty.getArg! 0), ← evalConstNatAux? (fuel - 1) (e.getArg! 1)) then
        return some (w, n % 2 ^ w)
  if e.isAppOfArity ``BitVec.ofNat 2 then
    if let (some w, some n) :=
        (← evalConstNatAux? (fuel - 1) (e.getArg! 0), ← evalConstNatAux? (fuel - 1) (e.getArg! 1)) then
      return some (w, n % 2 ^ w)
  if e.isAppOfArity ``BitVec.ofNatLT 3 then
    if let (some w, some n) :=
        (← evalConstNatAux? (fuel - 1) (e.getArg! 0), ← evalConstNatAux? (fuel - 1) (e.getArg! 1)) then
      return some (w, n % 2 ^ w)
  if e.isAppOfArity ``BitVec.ofFin 2 then
    let w? ← evalConstNatAux? (fuel - 1) (e.getArg! 0)
    let finE := e.getArg! 1
    if finE.isAppOfArity ``Fin.mk 3 then
      if let (some w, some n) := (w?, ← evalConstNatAux? (fuel - 1) (finE.getArg! 1)) then
        return some (w, n % 2 ^ w)
  return none

private partial def evalConstIntAux? (fuel : Nat) (e : Expr) : MetaM (Option Int) := do
  if fuel == 0 then return none
  let e ← unfoldLetFVars e
  match e with
  | .const nm _ =>
    if let some (.defnInfo info) := (← getEnv).find? nm then
      if info.levelParams.isEmpty && !info.type.isForall then
        return ← evalConstIntAux? (fuel - 1) info.value
    return none
  | _ =>
    if e.isAppOfArity ``Int.ofNat 1 then
      return (← evalConstNatAux? (fuel - 1) (e.getArg! 0)).map Int.ofNat
    if e.isAppOfArity ``Int.negSucc 1 then
      return (← evalConstNatAux? (fuel - 1) (e.getArg! 0)).map Int.negSucc
    if e.isAppOfArity ``Nat.cast 3 then
      return (← evalConstNatAux? (fuel - 1) (e.getArg! 2)).map Int.ofNat
    if e.isAppOfArity ``OfNat.ofNat 3 then
      return (← evalConstNatAux? (fuel - 1) (e.getArg! 1)).map Int.ofNat
    if e.isAppOfArity ``Neg.neg 3 || e.isAppOfArity ``Int.neg 1 then
      let a := e.getArg! (e.getAppNumArgs - 1)
      return (← evalConstIntAux? (fuel - 1) a).map (- ·)
    if e.isAppOfArity ``HAdd.hAdd 6 || e.isAppOfArity ``Int.add 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some ia, some ib) := (← evalConstIntAux? (fuel - 1) a, ← evalConstIntAux? (fuel - 1) b) then
        return some (ia + ib)
    if e.isAppOfArity ``HSub.hSub 6 || e.isAppOfArity ``Int.sub 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some ia, some ib) := (← evalConstIntAux? (fuel - 1) a, ← evalConstIntAux? (fuel - 1) b) then
        return some (ia - ib)
    if e.isAppOfArity ``HMul.hMul 6 || e.isAppOfArity ``Int.mul 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some ia, some ib) := (← evalConstIntAux? (fuel - 1) a, ← evalConstIntAux? (fuel - 1) b) then
        return some (ia * ib)
    if e.isAppOfArity ``HDiv.hDiv 6 || e.isAppOfArity ``Int.ediv 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some ia, some ib) := (← evalConstIntAux? (fuel - 1) a, ← evalConstIntAux? (fuel - 1) b) then
        return some (ia / ib)
    if e.isAppOfArity ``HMod.hMod 6 || e.isAppOfArity ``Int.emod 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some ia, some ib) := (← evalConstIntAux? (fuel - 1) a, ← evalConstIntAux? (fuel - 1) b) then
        return some (ia % ib)
    if e.isAppOfArity ``HPow.hPow 6 || e.isAppOfArity ``Int.pow 2 then
      let a := e.getArg! (e.getAppNumArgs - 2)
      let b := e.getArg! (e.getAppNumArgs - 1)
      if let (some ia, some nb) := (← evalConstIntAux? (fuel - 1) a, ← evalConstNatAux? (fuel - 1) b) then
        if nb ≤ 2048 then
          return some (ia ^ nb)
    return none

end

private def evalConstNat? (e : Expr) : MetaM (Option Nat) :=
  evalConstNatAux? 24 e

private def evalConstBv? (e : Expr) : MetaM (Option (Nat × Nat)) :=
  evalConstBvAux? 24 e

private def evalConstInt? (e : Expr) : MetaM (Option Int) :=
  evalConstIntAux? 24 e

private def getBitVecWidth? (ty : Expr) : MetaM (Option Nat) := do
  let ty ← whnf ty
  if ty.isAppOfArity ``BitVec 1 then
    return ← evalConstNat? (ty.getArg! 0)
  return none

/-- Prove `a ^ k = mkNatLit (a ^ k)` without ever evaluating an exponent `> 200` in `whnf`
    (avoiding Lean's default `exponentiation.threshold = 256` limit on `2 ^ 260`, `2 ^ 384`, etc.). -/
private partial def proveNatPowLit (a k : Nat) : Expr :=
  if k ≤ 200 then
    mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit (a ^ k))
  else
    let k1 := 200
    let k2 := k - 200
    let v1 := a ^ k1
    let v2 := a ^ k2
    let v := v1 * v2
    let h1 := proveNatPowLit a k1
    let h2 := proveNatPowLit a k2
    let hk := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit k)
    let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v)
    mkAppN (mkConst ``nat_pow_split_eq)
      #[mkNatLit a, mkNatLit k, mkNatLit k1, mkNatLit k2, mkNatLit v1, mkNatLit v2, mkNatLit v,
        hk, h1, h2, hv]

/-- Evaluate a ground `Nat` expression `e` and produce a kernel proof `e = mkNatLit val`
    that never exceeds `exponentiation.threshold`. -/
private partial def proveConstNatEqAux? (fuel : Nat) (e : Expr) : MetaM (Option (Nat × Expr)) := do
  if fuel == 0 then return none
  let eU ← unfoldLetFVars e
  match eU with
  | .lit (.natVal n) =>
    return some (n, mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit n))
  | .const nm _ =>
    if nm == ``Nat.zero then
      return some (0, mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit 0))
    if let some (.defnInfo info) := (← getEnv).find? nm then
      if info.levelParams.isEmpty && !info.type.isForall then
        return ← proveConstNatEqAux? (fuel - 1) info.value
    return none
  | _ =>
    if eU.isAppOfArity ``OfNat.ofNat 3 then
      return ← proveConstNatEqAux? (fuel - 1) (eU.getArg! 1)
    if eU.isAppOfArity ``Nat.succ 1 then
      let a := eU.getArg! 0
      if let some (va, ha) ← proveConstNatEqAux? (fuel - 1) a then
        let v := va + 1
        let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v)
        return some (v, mkAppN (mkConst ``nat_succ_const_eq) #[a, mkNatLit va, mkNatLit v, ha, hv])
    if eU.isAppOfArity ``HAdd.hAdd 6 || eU.isAppOfArity ``Nat.add 2 then
      let a := eU.getArg! (eU.getAppNumArgs - 2)
      let b := eU.getArg! (eU.getAppNumArgs - 1)
      if let (some (va, ha), some (vb, hb)) :=
          (← proveConstNatEqAux? (fuel - 1) a, ← proveConstNatEqAux? (fuel - 1) b) then
        let v := va + vb
        let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v)
        return some (v, mkAppN (mkConst ``nat_add_const_eq)
          #[a, b, mkNatLit va, mkNatLit vb, mkNatLit v, ha, hb, hv])
    if eU.isAppOfArity ``HSub.hSub 6 || eU.isAppOfArity ``Nat.sub 2 then
      let a := eU.getArg! (eU.getAppNumArgs - 2)
      let b := eU.getArg! (eU.getAppNumArgs - 1)
      if let (some (va, ha), some (vb, hb)) :=
          (← proveConstNatEqAux? (fuel - 1) a, ← proveConstNatEqAux? (fuel - 1) b) then
        let v := va - vb
        let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v)
        return some (v, mkAppN (mkConst ``nat_sub_const_eq)
          #[a, b, mkNatLit va, mkNatLit vb, mkNatLit v, ha, hb, hv])
    if eU.isAppOfArity ``HMul.hMul 6 || eU.isAppOfArity ``Nat.mul 2 then
      let a := eU.getArg! (eU.getAppNumArgs - 2)
      let b := eU.getArg! (eU.getAppNumArgs - 1)
      if let (some (va, ha), some (vb, hb)) :=
          (← proveConstNatEqAux? (fuel - 1) a, ← proveConstNatEqAux? (fuel - 1) b) then
        let v := va * vb
        let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v)
        return some (v, mkAppN (mkConst ``nat_mul_const_eq)
          #[a, b, mkNatLit va, mkNatLit vb, mkNatLit v, ha, hb, hv])
    if eU.isAppOfArity ``HDiv.hDiv 6 || eU.isAppOfArity ``Nat.div 2 then
      let a := eU.getArg! (eU.getAppNumArgs - 2)
      let b := eU.getArg! (eU.getAppNumArgs - 1)
      if let (some (va, ha), some (vb, hb)) :=
          (← proveConstNatEqAux? (fuel - 1) a, ← proveConstNatEqAux? (fuel - 1) b) then
        let v := va / vb
        let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v)
        return some (v, mkAppN (mkConst ``nat_div_const_eq)
          #[a, b, mkNatLit va, mkNatLit vb, mkNatLit v, ha, hb, hv])
    if eU.isAppOfArity ``HMod.hMod 6 || eU.isAppOfArity ``Nat.mod 2 then
      let a := eU.getArg! (eU.getAppNumArgs - 2)
      let b := eU.getArg! (eU.getAppNumArgs - 1)
      if let (some (va, ha), some (vb, hb)) :=
          (← proveConstNatEqAux? (fuel - 1) a, ← proveConstNatEqAux? (fuel - 1) b) then
        let v := va % vb
        let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v)
        return some (v, mkAppN (mkConst ``nat_mod_const_eq)
          #[a, b, mkNatLit va, mkNatLit vb, mkNatLit v, ha, hb, hv])
    if eU.isAppOfArity ``HPow.hPow 6 || eU.isAppOfArity ``Nat.pow 2 then
      let a := eU.getArg! (eU.getAppNumArgs - 2)
      let b := eU.getArg! (eU.getAppNumArgs - 1)
      if let (some (va, ha), some (vb, hb)) :=
          (← proveConstNatEqAux? (fuel - 1) a, ← proveConstNatEqAux? (fuel - 1) b) then
        if vb ≤ 2048 then
          let v := va ^ vb
          let hv := proveNatPowLit va vb
          return some (v, mkAppN (mkConst ``nat_pow_const_eq)
            #[a, b, mkNatLit va, mkNatLit vb, mkNatLit v, ha, hb, hv])
    if eU.isAppOfArity ``BitVec.toNat 2 then
      if let some (_, v) ← evalConstBvAux? (fuel - 1) (eU.getArg! 1) then
        if ← isDefEq (mkNatLit v) eU then
          return some (v, mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit v))
    return none

private def proveConstNatEq? (e : Expr) : MetaM (Option (Nat × Expr)) :=
  proveConstNatEqAux? 24 e

/-- Prove `(a : Int) ^ k = (a ^ k : Int)` without exceeding Lean's `exponentiation.threshold = 256`,
    splitting exponents `> 200` recursively via `Int.pow_add`. -/
private partial def proveIntPowLit (a : Int) (k : Nat) : Expr :=
  if k ≤ 200 then
    mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) (mkCanonicalIntExpr (a ^ k))
  else
    let k1 := k / 2
    let k2 := k - k1
    let v1 := a ^ k1
    let v2 := a ^ k2
    let v := a ^ k
    let hk := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Nat) (mkNatLit k)
    let h1 := proveIntPowLit a k1
    let h2 := proveIntPowLit a k2
    let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) (mkCanonicalIntExpr v)
    mkAppN (mkConst ``int_pow_split_eq)
      #[mkCanonicalIntExpr a, mkNatLit k, mkNatLit k1, mkNatLit k2,
        mkCanonicalIntExpr v1, mkCanonicalIntExpr v2, mkCanonicalIntExpr v,
        hk, h1, h2, hv]

/-- Evaluate a closed `Int` expression `e` and construct a kernel-checked proof
    `e = mkCanonicalIntExpr v` that avoids `exponentiation.threshold` on wide powers. -/
private partial def proveConstIntEqAux? (fuel : Nat) (e : Expr) : MetaM (Option (Int × Expr)) := do
  if fuel == 0 then return none
  let eU ← stripMDataLet e
  let eU ← unfoldLetFVars eU
  if let some n := eU.nat? then
    let v : Int := n
    let vE := mkCanonicalIntExpr v
    if ← isDefEq eU vE then
      return some (v, mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) vE)
  if eU.isAppOfArity ``OfNat.ofNat 3 then
    if let some n := (eU.getArg! 1).nat? then
      let v : Int := n
      let vE := mkCanonicalIntExpr v
      if ← isDefEq eU vE then
        return some (v, mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) vE)
  if eU.isAppOfArity ``Int.ofNat 1 then
    if let some (vn, hn) ← proveConstNatEqAux? (fuel - 1) (eU.getArg! 0) then
      return some ((vn : Int), mkApp3 (mkConst ``int_ofNat_const_eq) (eU.getArg! 0) (mkNatLit vn) hn)
  if eU.isAppOfArity ``Nat.cast 3 then
    if let some (vn, hn) ← proveConstNatEqAux? (fuel - 1) (eU.getArg! 2) then
      return some ((vn : Int), mkApp3 (mkConst ``int_ofNat_const_eq) (eU.getArg! 2) (mkNatLit vn) hn)
  if eU.isAppOfArity ``Int.negSucc 1 then
    if let some n := (eU.getArg! 0).nat? then
      let v : Int := Int.negSucc n
      let vE := mkCanonicalIntExpr v
      if ← isDefEq eU vE then
        return some (v, mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) vE)
  if eU.isAppOfArity ``Neg.neg 3 || eU.isAppOfArity ``Int.neg 1 then
    let a := eU.getArg! (eU.getAppNumArgs - 1)
    if let some (va, ha) ← proveConstIntEqAux? (fuel - 1) a then
      let v := -va
      let vE := mkCanonicalIntExpr v
      let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) vE
      return some (v, mkAppN (mkConst ``int_neg_const_eq) #[a, mkCanonicalIntExpr va, vE, ha, hv])
  if eU.isAppOfArity ``HAdd.hAdd 6 || eU.isAppOfArity ``Int.add 2 then
    let a := eU.getArg! (eU.getAppNumArgs - 2)
    let b := eU.getArg! (eU.getAppNumArgs - 1)
    if let (some (va, ha), some (vb, hb)) :=
        (← proveConstIntEqAux? (fuel - 1) a, ← proveConstIntEqAux? (fuel - 1) b) then
      let v := va + vb
      let vE := mkCanonicalIntExpr v
      let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) vE
      return some (v, mkAppN (mkConst ``int_add_const_eq)
        #[a, b, mkCanonicalIntExpr va, mkCanonicalIntExpr vb, vE, ha, hb, hv])
  if eU.isAppOfArity ``HSub.hSub 6 || eU.isAppOfArity ``Int.sub 2 then
    let a := eU.getArg! (eU.getAppNumArgs - 2)
    let b := eU.getArg! (eU.getAppNumArgs - 1)
    if let (some (va, ha), some (vb, hb)) :=
        (← proveConstIntEqAux? (fuel - 1) a, ← proveConstIntEqAux? (fuel - 1) b) then
      let v := va - vb
      let vE := mkCanonicalIntExpr v
      let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) vE
      return some (v, mkAppN (mkConst ``int_sub_const_eq)
        #[a, b, mkCanonicalIntExpr va, mkCanonicalIntExpr vb, vE, ha, hb, hv])
  if eU.isAppOfArity ``HMul.hMul 6 || eU.isAppOfArity ``Int.mul 2 then
    let a := eU.getArg! (eU.getAppNumArgs - 2)
    let b := eU.getArg! (eU.getAppNumArgs - 1)
    if let (some (va, ha), some (vb, hb)) :=
        (← proveConstIntEqAux? (fuel - 1) a, ← proveConstIntEqAux? (fuel - 1) b) then
      let v := va * vb
      let vE := mkCanonicalIntExpr v
      let hv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) vE
      return some (v, mkAppN (mkConst ``int_mul_const_eq)
        #[a, b, mkCanonicalIntExpr va, mkCanonicalIntExpr vb, vE, ha, hb, hv])
  if eU.isAppOfArity ``HPow.hPow 6 || eU.isAppOfArity ``Int.pow 2 then
    let a := eU.getArg! (eU.getAppNumArgs - 2)
    let b := eU.getArg! (eU.getAppNumArgs - 1)
    if let (some (va, ha), some (vb, hb)) :=
        (← proveConstIntEqAux? (fuel - 1) a, ← proveConstNatEqAux? (fuel - 1) b) then
      if vb ≤ 2048 then
        let v := va ^ vb
        let vE := mkCanonicalIntExpr v
        let hv := proveIntPowLit va vb
        return some (v, mkAppN (mkConst ``int_pow_const_eq)
          #[a, mkCanonicalIntExpr va, vE, b, mkNatLit vb, ha, hb, hv])
  -- Try unfolding a 0-ary constant definition (e.g., `def P384Int : Int := ...`).
  if let .const nm lvls := eU then
    let env ← getEnv
    if let some (.defnInfo d) := env.find? nm then
      if !d.value.isLambda then
        let val := d.value.instantiateLevelParams d.levelParams lvls
        if let some (v, hVal) ← proveConstIntEqAux? (fuel - 1) val then
          let vE := mkCanonicalIntExpr v
          let hDef := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) eU
          let eqTy := mkApp3 (mkConst ``Eq [1]) (mkConst ``Int) eU vE
          return some (v, ← mkExpectedTypeHint (← mkEqTrans hDef hVal) eqTy)
  return none

private def proveConstIntEq? (e : Expr) : MetaM (Option (Int × Expr)) :=
  proveConstIntEqAux? 24 e

/-- Try proving a side-condition proposition using `rfl`, `assumption`, `decide`, or `omega`,
    strictly suppressing leaked error logs and rejecting any proof containing `sorry` or mvars. -/
private def tryProveByOmega (prop : Expr) : MetaM (Option Expr) := do
  let s ← saveState
  let savedMsgs := (← getThe Core.State).messages
  modifyThe Core.State fun st => { st with messages := {} }
  try
    let mvar ← mkFreshExprMVar prop
    let g := mvar.mvarId!
    let gs ← Term.TermElabM.run' (Tactic.run g (do
      evalTactic (← `(tactic|
        first
        | rfl
        | assumption
        | decide
        | omega
        | ((try simp (disch := decide) only [ProofLib.BV.LimbSmt.addPState_c_ite_nat,
                      ProofLib.BV.LimbSmt.addWithCarry_c_ite_nat,
                      BitVec.zeroExtend_eq_setWidth,
                      BitVec.truncate_eq_setWidth,
                      BitVec.toNat_setWidth_of_le,
                      BitVec.toNat_mul,
                      BitVec.toNat_ofNat,
                      BitVec.toNat_ushiftRight,
                      Nat.shiftRight_eq_div_pow] at *) <;>
            (try simp (disch := omega) only [Nat.mod_eq_of_lt] at *) <;>
            (try split) <;> omega)))))
    let hasErr := (← getThe Core.State).messages.hasErrors
    let pf ← instantiateMVars mvar
    if gs.isEmpty && !hasErr && !pf.hasSorry && !pf.hasExprMVar then
      modifyThe Core.State fun st => { st with messages := savedMsgs }
      return some pf
    restoreState s
    modifyThe Core.State fun st => { st with messages := savedMsgs }
    return none
  catch _ =>
    restoreState s
    modifyThe Core.State fun st => { st with messages := savedMsgs }
    return none

/-! ## 6. Pattern Matchers for `BitVec`, `AddWithCarry`, and `PState` Expressions -/

/-- Match `BitVec.setWidth v x` / `BitVec.zeroExtend v x` / `BitVec.truncate v x`.
    Returns `(wIn, vOut, x)`. -/
private def matchSetWidth? (bv : Expr) : MetaM (Option (Nat × Nat × Expr)) := do
  let bv ← stripMDataLet bv
  let fn := bv.getAppFn
  let args := bv.getAppArgs
  if (fn.isConstOf ``BitVec.setWidth || fn.isConstOf ``BitVec.zeroExtend ||
      fn.isConstOf ``BitVec.truncate) && args.size == 3 then
    if let (some wIn, some vOut) := (← evalConstNat? args[0]!, ← evalConstNat? args[1]!) then
      return some (wIn, vOut, args[2]!)
  return none

/-- Match a right-shift `x >>> k` (either `Nat` or constant `BitVec` shift amount).
    Returns `(x, k, isBvShift)`. -/
private def matchBvRShift? (bv : Expr) : MetaM (Option (Expr × Nat × Bool)) := do
  let bv ← stripMDataLet bv
  if bv.isAppOfArity ``BitVec.ushiftRight 3 then
    if let some k ← evalConstNat? (bv.getArg! 2) then
      return some (bv.getArg! 1, k, false)
  if bv.isAppOfArity ``HShiftRight.hShiftRight 6 then
    let x := bv.getArg! 4
    let s := bv.getArg! 5
    let sTy ← whnf (← inferType s)
    if sTy.isConstOf ``Nat then
      if let some k ← evalConstNat? s then
        return some (x, k, false)
    else if sTy.isAppOfArity ``BitVec 1 then
      if let some (_, k) ← evalConstBv? s then
        return some (x, k, true)
  return none

/-- Match a left-shift `x <<< k` (either `Nat` or constant `BitVec` shift amount).
    Returns `(x, k, isBvShift)`. -/
private def matchBvLShift? (bv : Expr) : MetaM (Option (Expr × Nat × Bool)) := do
  let bv ← stripMDataLet bv
  if bv.isAppOfArity ``BitVec.shiftLeft 3 then
    if let some k ← evalConstNat? (bv.getArg! 2) then
      return some (bv.getArg! 1, k, false)
  if bv.isAppOfArity ``HShiftLeft.hShiftLeft 6 then
    let x := bv.getArg! 4
    let s := bv.getArg! 5
    let sTy ← whnf (← inferType s)
    if sTy.isConstOf ``Nat then
      if let some k ← evalConstNat? s then
        return some (x, k, false)
    else if sTy.isAppOfArity ``BitVec 1 then
      if let some (_, k) ← evalConstBv? s then
        return some (x, k, true)
  return none

/-- Match `a * b` on `BitVec`. -/
private def matchBvMul? (bv : Expr) : MetaM (Option (Expr × Expr)) := do
  let bv ← stripMDataLet bv
  if bv.isAppOfArity ``HMul.hMul 6 then
    return some (bv.getArg! 4, bv.getArg! 5)
  if bv.isAppOfArity ``BitVec.mul 3 then
    return some (bv.getArg! 1, bv.getArg! 2)
  return none

/-- Match `a + b` on `BitVec`. -/
private def matchBvAdd? (bv : Expr) : MetaM (Option (Expr × Expr)) := do
  let bv ← stripMDataLet bv
  if bv.isAppOfArity ``HAdd.hAdd 6 then
    return some (bv.getArg! 4, bv.getArg! 5)
  if bv.isAppOfArity ``BitVec.add 3 then
    return some (bv.getArg! 1, bv.getArg! 2)
  return none

/-- Match `a - b` on `BitVec`. -/
private def matchBvSub? (bv : Expr) : MetaM (Option (Expr × Expr)) := do
  let bv ← stripMDataLet bv
  if bv.isAppOfArity ``HSub.hSub 6 then
    return some (bv.getArg! 4, bv.getArg! 5)
  if bv.isAppOfArity ``BitVec.sub 3 then
    return some (bv.getArg! 1, bv.getArg! 2)
  return none

/-- Match `a &&& b` on `BitVec`. -/
private def matchBvAnd? (bv : Expr) : MetaM (Option (Expr × Expr)) := do
  let bv ← stripMDataLet bv
  if bv.isAppOfArity ``HAnd.hAnd 6 then
    return some (bv.getArg! 4, bv.getArg! 5)
  if bv.isAppOfArity ``BitVec.and 3 then
    return some (bv.getArg! 1, bv.getArg! 2)
  return none

/-- Normalize a `BitVec w × PState` expression representing `AddWithCarry x y cin`.
    Returns `(w, x, y, cin)`. -/
private partial def matchAddWithCarryPair? (e : Expr) : MetaM (Option (Nat × Expr × Expr × Expr)) := do
  let e ← unfoldLetFVars e
  if e.isAppOfArity ``Carbon.AddWithCarry 4 then
    if let some w ← evalConstNat? (e.getArg! 0) then
      return some (w, e.getArg! 1, e.getArg! 2, e.getArg! 3)
  if e.isAppOfArity ``Arm64.AddWithCarry64 3 then
    return some (64, e.getArg! 0, e.getArg! 1, e.getArg! 2)
  if e.isAppOfArity ``Arm64.AddWithCarry32 3 then
    return some (32, e.getArg! 0, e.getArg! 1, e.getArg! 2)
  return none

/-- Match the result `.1` of `AddWithCarry` / `Arm64.AddWithCarry64` / `32` / `adcVal` / `sbcVal`. -/
private def matchAddWithCarryVal? (bv : Expr) : MetaM (Option (Nat × Expr × Expr × Expr)) := do
  let bv ← stripMDataLet bv
  if bv.isAppOfArity ``Carbon.adcVal 4 then
    if let some w ← evalConstNat? (bv.getArg! 0) then
      return some (w, bv.getArg! 1, bv.getArg! 2, bv.getArg! 3)
  if bv.isAppOfArity ``Carbon.sbcVal 4 then
    if let some w ← evalConstNat? (bv.getArg! 0) then
      let notY ← mkAppM ``Complement.complement #[bv.getArg! 2]
      return some (w, bv.getArg! 1, notY, bv.getArg! 3)
  let inner? : Option Expr :=
    if bv.isAppOfArity ``Prod.fst 3 then some (bv.getArg! 2)
    else match bv with
      | .proj ``Prod 0 s => some s
      | _ => none
  if let some inner := inner? then
    return ← matchAddWithCarryPair? inner
  return none

/-- Match `PState` expression for `addPState`, `subPState`, or `(AddWithCarry ...).2`. -/
private def matchCarryBool? (c : Expr) : MetaM (Option (Nat × Expr × Expr × Expr × Bool)) := do
  -- Returns `(w, x, y, cin, isAddPState)` where `isAddPState` means `Carbon.addPState x y`.
  let c ← unfoldLetFVars c
  let ps? : Option Expr :=
    if c.isAppOfArity ``Arm64.PState.c 1 then some (c.getArg! 0)
    else match c with
      | .proj ``Arm64.PState 2 s => some s
      | _ => none
  let some ps := ps? | return none
  let ps ← unfoldLetFVars ps
  if ps.isAppOfArity ``Carbon.addPState 3 then
    if let some w ← evalConstNat? (ps.getArg! 0) then
      return some (w, ps.getArg! 1, ps.getArg! 2, mkConst ``Bool.false, true)
  if ps.isAppOfArity ``Carbon.adcPState 4 then
    if let some w ← evalConstNat? (ps.getArg! 0) then
      return some (w, ps.getArg! 1, ps.getArg! 2, ps.getArg! 3, false)
  if ps.isAppOfArity ``Carbon.subPState 3 then
    if let some w ← evalConstNat? (ps.getArg! 0) then
      let notY ← mkAppM ``Complement.complement #[ps.getArg! 2]
      return some (w, ps.getArg! 1, notY, mkConst ``Bool.true, false)
  if ps.isAppOfArity ``Carbon.sbcPState 4 then
    if let some w ← evalConstNat? (ps.getArg! 0) then
      let notY ← mkAppM ``Complement.complement #[ps.getArg! 2]
      return some (w, ps.getArg! 1, notY, ps.getArg! 3, false)
  let pair? : Option Expr :=
    if ps.isAppOfArity ``Prod.snd 3 then some (ps.getArg! 2)
    else match ps with
      | .proj ``Prod 1 s => some s
      | _ => none
  if let some pair := pair? then
    if let some (w, x, y, cin) ← matchAddWithCarryPair? pair then
      return some (w, x, y, cin, false)
  return none

/-- Match widening product `(((x.setWidth (2*w) * y.setWidth (2*w)) >>> w).setWidth w)`
    (unfolding intermediate `let`s and accepting `zeroExtend`/`truncate`/`extractLsb'`). -/
private def matchUmulh? (w : Nat) (bv : Expr) : MetaM (Option (Expr × Expr)) := do
  let bv ← stripMDataLet bv
  -- Form 1: ((a * b) >>> w).setWidth w
  if let some (wIn, vOut, inner) ← matchSetWidth? bv then
    if vOut == w && wIn == 2 * w then
      let inner ← unfoldLetFVars inner
      if let some (prod, k, _) ← matchBvRShift? inner then
        if k == w then
          let prod ← unfoldLetFVars prod
          if let some (a, b) ← matchBvMul? prod then
            let a ← unfoldLetFVars a
            let b ← unfoldLetFVars b
            if let (some (wa, va, x), some (wb, vb, y)) := (← matchSetWidth? a, ← matchSetWidth? b) then
              if wa == w && wb == w && va == 2 * w && vb == 2 * w then
                return some (x, y)
  -- Form 2: (a * b).extractLsb' w w
  if bv.isAppOfArity ``BitVec.extractLsb' 4 then
    let wIn? ← evalConstNat? (bv.getArg! 0)
    let start? ← evalConstNat? (bv.getArg! 1)
    let len? ← evalConstNat? (bv.getArg! 2)
    if wIn? == some (2 * w) && start? == some w && len? == some w then
      let prod ← unfoldLetFVars (bv.getArg! 3)
      if let some (a, b) ← matchBvMul? prod then
        let a ← unfoldLetFVars a
        let b ← unfoldLetFVars b
        if let (some (wa, va, x), some (wb, vb, y)) := (← matchSetWidth? a, ← matchSetWidth? b) then
          if wa == w && wb == w && va == 2 * w && vb == 2 * w then
            return some (x, y)
  return none

/-- Match Barrett-style widened constant multiply-shift:
    `((x.setWidth v * BitVec.ofNat v m) >>> k).setWidth w`.
    Returns `(x, v, m, k)`. -/
private def matchWideMulRShift? (w : Nat) (bv : Expr) : MetaM (Option (Expr × Nat × Nat × Nat)) := do
  let bv ← unfoldLetFVars bv
  if let some (vIn, vOut, inner) ← matchSetWidth? bv then
    if vOut == w then
      let inner ← unfoldLetFVars inner
      if let some (prod, k, _) ← matchBvRShift? inner then
        let prod ← unfoldLetFVars prod
        if let some (a, b) ← matchBvMul? prod then
          let a ← unfoldLetFVars a
          let b ← unfoldLetFVars b
          if let (some (wa, va, x), some (vb, m)) := (← matchSetWidth? a, ← evalConstBv? b) then
            if wa == w && va == vIn && vb == vIn then
              return some (x, vIn, m, k)
          if let (some (va, m), some (wb, vb, x)) := (← evalConstBv? a, ← matchSetWidth? b) then
            if wb == w && va == vIn && vb == vIn then
              return some (x, vIn, m, k)
  return none

/-! ## 7. Lowering Monad & State -/

private inductive PhantomKind where
  | nat (dividendExpr : Expr) (divisor : Nat)
  | int (dividendExpr : Expr) (divisor : Int)
  | bvMask (w k : Nat) (xExpr : Expr)

private structure PhantomRem where
  remVarId : Nat
  dividendPe : MetaPoly
  dividendPf : LowerPf
  modulus : Int
  kind : PhantomKind

private structure HypEntry where
  lhs : MetaPoly
  rhs : MetaPoly
  /-- Builds `evalPExpr env lhs = evalPExpr env rhs` given `(envRef, envTreeExpr, varTree)`. -/
  mkProof : Expr → Expr → VarTree → Expr

private structure LowerState where
  atoms : Array Expr := #[]
  atomMap : Std.HashMap Expr Nat := {}
  hyps : Array HypEntry := #[]
  expandedFVars : Std.HashSet FVarId := {}
  boolEqs : Std.HashMap Expr (Bool × Expr) := {}
  userRefVars : Std.HashSet Nat := {}
  phantomRems : Array PhantomRem := #[]
  deriving Inhabited

private abbrev LowerM := StateRefT LowerState MetaM

private def internAtom (e : Expr) (markUserRef : Bool := true) : LowerM (Nat × LowerRes) := do
  let st ← get
  if let some idx := st.atomMap.get? e then
    if markUserRef then
      modify fun s => { s with userRefVars := s.userRefVars.insert idx }
    return (idx, { pe := .var idx, pf := .var idx })
  -- Fast defeq deduplication across already-interned atoms.
  for i in [:st.atoms.size] do
    if ← isFastDefEq st.atoms[i]! e then
      if markUserRef then
        modify fun s => { s with userRefVars := s.userRefVars.insert i }
      return (i, { pe := .var i, pf := .var i })
  let idx := st.atoms.size
  modify fun s => {
    s with
    atoms := s.atoms.push e
    atomMap := s.atomMap.insert e idx
    userRefVars := if markUserRef then s.userRefVars.insert idx else s.userRefVars
  }
  return (idx, { pe := .var idx, pf := .var idx })

private def addHyp (lhs rhs : MetaPoly) (ea eb : Expr)
    (hl : LowerPf) (hr : LowerPf) (hab : Expr) : LowerM Unit := do
  if lhs == rhs then return
  let st ← get
  if st.hyps.any (fun h => (h.lhs == lhs && h.rhs == rhs) || (h.lhs == rhs && h.rhs == lhs)) then
    return
  let mkPf : Expr → Expr → VarTree → Expr := fun envRef envTreeExpr varTree =>
    mkAppN (mkConst ``hyp_eq_of_eval)
      #[envRef, pexprToExpr lhs, pexprToExpr rhs, ea, eb,
        hl.toExpr envRef envTreeExpr varTree, hr.toExpr envRef envTreeExpr varTree, hab]
  modify fun s => { s with hyps := s.hyps.push { lhs, rhs, mkProof := mkPf } }

/-- Check if `boolEqs` knows `c = false` or `c = true` (by exact or fast defeq match). -/
private def lookupBoolEq? (c : Expr) : LowerM (Option (Bool × Expr)) := do
  let st ← get
  if let some res := st.boolEqs.get? c then
    return some res
  for (k, v) in st.boolEqs.toList do
    if ← isFastDefEq k c then
      return some v
  return none

/-- Record `c = false` or `c = true` from a local hypothesis. -/
private def recordBoolEq (c : Expr) (b : Bool) (h : Expr) : LowerM Unit := do
  let cNorm ← unfoldLetFVars c
  modify fun s => {
    s with
    boolEqs := (s.boolEqs.insert c (b, h)).insert cNorm (b, h)
  }

/-! ## 8. Core Mutual Lowering Engine (`lowerInt`, `lowerNat`, `lowerBvToNat`) -/

mutual

/-- Emit carry/flag hypotheses for a canonical `Bool` indicator `(if c = true then (1 : Int) else 0)`. -/
private partial def lowerBoolIndicator (c : Expr) : LowerM LowerRes := do
  let cOrig ← stripMDataLet c
  let cNorm ← unfoldLetFVars cOrig
  if cNorm.isConstOf ``Bool.true then
    return { pe := .const 1, pf := .rfl (mkBoolIteInt cOrig) }
  if cNorm.isConstOf ``Bool.false then
    return { pe := .const 0, pf := .rfl (mkBoolIteInt cOrig) }
  -- `decide P`: rewrite to `if P then 1 else 0` / `if P then 0 else 1`
  if cNorm.isAppOfArity ``decide 2 then
    let p := cNorm.getArg! 0
    let dec := cNorm.getArg! 1
    let res ← lowerPropIndicator p dec (oneOnTrue := true)
    let hDec := mkApp4 (mkConst ``int_ite_decide_eq) p dec
      (mkCanonicalIntExpr 1) (mkCanonicalIntExpr 0)
    -- `mkBoolIteInt cOrig` is defeq to `if decide p = true then 1 else 0`
    let rhs := mkBoolIteInt cOrig
    let mid := mkPropIteOneZeroInt p dec
    return { pe := res.pe, pf := .trans res.pe mid rhs res.pf (← mkEqSymm hDec) }
  let indExpr := mkBoolIteInt cNorm
  -- Check if `cNorm` is a `PState.c` from `addPState`/`adcPState`/`subPState`/`sbcPState`/`AddWithCarry`,
  -- and canonicalize all five forms to `(Carbon.AddWithCarry x y cin).2.c` so multi-limb chains share
  -- a single carry variable.
  if let some (w, x, y, cin, isAddPS) ← matchCarryBool? cNorm then
    let wExpr := mkNatLit w
    let awcPair := mkApp4 (mkConst ``Carbon.AddWithCarry) wExpr x y cin
    let canonCarry := mkApp (mkConst ``Arm64.PState.c)
      (mkApp3 (mkConst ``Prod.snd [0, 0]) (mkApp (mkConst ``BitVec) wExpr) (mkConst ``Arm64.PState) awcPair)
    let canonInd := mkBoolIteInt canonCarry
    let useCanon ← isDefEq canonInd indExpr
    let (atomCarry, atomInd) := if useCanon then (canonCarry, canonInd) else (cNorm, indExpr)
    let (_, atomRes) ← internAtom atomInd
    -- Check if local bool equality proves `cNorm = false/true` or `canonCarry = false/true`.
    let bEq? ← do
      if let some r ← lookupBoolEq? atomCarry then pure (some (atomCarry, r))
      else if let some r ← lookupBoolEq? cNorm then pure (some (cNorm, r))
      else pure none
    if let some (eqTarget, bval, hEq) := bEq? then
      let eqInd := mkBoolIteInt eqTarget
      let hBridge : Expr ←
        if eqInd == atomInd then pure (mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) atomInd)
        else
          mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) atomInd)
            (mkApp3 (mkConst ``Eq [1]) (mkConst ``Int) atomInd eqInd)
      let atomToEqPf : LowerPf :=
        if eqInd == atomInd then atomRes.pf
        else .trans atomRes.pe atomInd eqInd atomRes.pf hBridge
      if bval then
        let h1 := mkApp2 (mkConst ``bv_bool_ite_eq_one_of_true) eqTarget hEq
        addHyp atomRes.pe (.const 1) eqInd (mkCanonicalIntExpr 1) atomToEqPf (.rfl (mkCanonicalIntExpr 1)) h1
      else
        let h0 := mkApp2 (mkConst ``bv_bool_ite_eq_zero_of_false) eqTarget hEq
        addHyp atomRes.pe (.const 0) eqInd (mkCanonicalIntExpr 0) atomToEqPf (.rfl (mkCanonicalIntExpr 0)) h0
    let atomToOrigPf : LowerPf ←
      if atomInd == indExpr then pure atomRes.pf
      else
        let hDef ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) atomInd)
          (mkApp3 (mkConst ``Eq [1]) (mkConst ``Int) atomInd indExpr)
        pure (.trans atomRes.pe atomInd indExpr atomRes.pf hDef)
    if isAddPS then
      -- Link `(if (addPState x y).c then 1 else 0) = (if x.toNat + y.toNat < 2^w then 0 else 1)`
      let ltProp ← mkAppM ``LT.lt #[← mkAppM ``HAdd.hAdd #[mkBvToNat wExpr x, mkBvToNat wExpr y],
        ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]]
      let ltDec ← synthInstance (mkApp (mkConst ``Decidable) ltProp)
      let propInd ← lowerPropIndicator ltProp ltDec (oneOnTrue := false)
      let hBridge := mkApp3 (mkConst ``addPState_c_ite_eq) wExpr x y
      addHyp atomRes.pe propInd.pe indExpr (mkPropIteZeroOneInt ltProp ltDec) atomToOrigPf propInd.pf hBridge
      -- Also emit `bv_add_addPState_toNat_int` if not yet emitted.
      let sumBv ← mkAppM ``HAdd.hAdd #[x, y]
      let sumExpr := mkBvToNatInt wExpr sumBv
      let (_, lSum) ← internAtom sumExpr
      let lx ← lowerBvToNat x
      let ly ← lowerBvToNat y
      let powW : Int := (2 : Int) ^ w
      let lhsPe : MetaPoly := .add lSum.pe (.mul atomRes.pe (.const powW))
      let rhsPe : MetaPoly := .add lx.pe ly.pe
      let powWInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr])
      let mulE ← mkAppM ``HMul.hMul #[indExpr, powWInt]
      let lhsE ← mkAppM ``HAdd.hAdd #[sumExpr, mulE]
      let rhsE ← mkAppM ``HAdd.hAdd #[mkBvToNatInt wExpr x, mkBvToNatInt wExpr y]
      let hSum := mkApp3 (mkConst ``bv_add_addPState_toNat_int) wExpr x y
      let lPow : LowerPf := .rfl powWInt
      let lMul : LowerPf := .mul atomRes.pe (.const powW) indExpr powWInt atomToOrigPf lPow
      let lLhs : LowerPf := .add lSum.pe (.mul atomRes.pe (.const powW)) sumExpr mulE lSum.pf lMul
      let lRhs : LowerPf := .add lx.pe ly.pe (mkBvToNatInt wExpr x) (mkBvToNatInt wExpr y) lx.pf ly.pf
      addHyp lhsPe rhsPe lhsE rhsE lLhs lRhs hSum
    else
      -- Also bridge `subPState` carry flag to `y.toNat ≤ x.toNat` if `cNorm` came from `Carbon.subPState`.
      let psOpt? : Option Expr :=
        if cNorm.isAppOfArity ``Arm64.PState.c 1 then some (cNorm.getArg! 0)
        else match cNorm with
          | .proj ``Arm64.PState 2 s => some s
          | _ => none
      if let some psRaw := psOpt? then
        let psUnf ← unfoldLetFVars psRaw
        if psUnf.isAppOfArity ``Carbon.subPState 3 then
          let sx := psUnf.getArg! 1
          let sy := psUnf.getArg! 2
          let leProp ← mkAppM ``LE.le #[mkBvToNat wExpr sy, mkBvToNat wExpr sx]
          let leDec ← synthInstance (mkApp (mkConst ``Decidable) leProp)
          let propInd ← lowerPropIndicator leProp leDec (oneOnTrue := true)
          let hSub := mkApp3 (mkConst ``subPState_c_ite_eq) wExpr sx sy
          addHyp atomRes.pe propInd.pe indExpr (mkPropIteOneZeroInt leProp leDec) atomToOrigPf propInd.pf hSub
      -- General `AddWithCarry x y cin`: check if `omega` proves carry = 0 or carry = 1!
      let cinNatIte := mkApp5 (mkConst ``ite [1]) (mkConst ``Nat) (mkBoolEqTrue cin)
        (mkApp2 (mkConst ``instDecidableEqBool) cin (mkConst ``Bool.true)) (mkNatLit 1) (mkNatLit 0)
      let sumNat ← mkAppM ``HAdd.hAdd #[← mkAppM ``HAdd.hAdd #[mkBvToNat wExpr x, mkBvToNat wExpr y], cinNatIte]
      let pow2w ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]
      let ltProp ← mkAppM ``LT.lt #[sumNat, pow2w]
      if let some hlt ← tryProveByOmega ltProp then
        let h0 := mkApp5 (mkConst ``bv_addWithCarry_carry_eq_zero) wExpr x y cin hlt
        addHyp atomRes.pe (.const 0) atomInd (mkCanonicalIntExpr 0) atomRes.pf (.rfl (mkCanonicalIntExpr 0)) h0
      else
        let geProp ← mkAppM ``LE.le #[pow2w, sumNat]
        if let some hge ← tryProveByOmega geProp then
          let h1 := mkApp5 (mkConst ``bv_addWithCarry_carry_eq_one) wExpr x y cin hge
          addHyp atomRes.pe (.const 1) atomInd (mkCanonicalIntExpr 1) atomRes.pf (.rfl (mkCanonicalIntExpr 1)) h1
    return { pe := atomRes.pe, pf := atomToOrigPf }
  let (_, res) ← internAtom indExpr
  -- Check if local bool equality proves `cNorm = false` or `cNorm = true`.
  if let some (bval, hEq) ← lookupBoolEq? cNorm then
    if bval then
      let h1 := mkApp2 (mkConst ``bv_bool_ite_eq_one_of_true) cNorm hEq
      addHyp res.pe (.const 1) indExpr (mkCanonicalIntExpr 1) res.pf (.rfl (mkCanonicalIntExpr 1)) h1
    else
      let h0 := mkApp2 (mkConst ``bv_bool_ite_eq_zero_of_false) cNorm hEq
      addHyp res.pe (.const 0) indExpr (mkCanonicalIntExpr 0) res.pf (.rfl (mkCanonicalIntExpr 0)) h0
  return res

/-- Lower a proposition indicator `if P then 0 else 1` (`oneOnTrue = false`) or
    `if P then 1 else 0` (`oneOnTrue = true`). -/
private partial def lowerPropIndicator (p dec : Expr) (oneOnTrue : Bool) : LowerM LowerRes := do
  -- If `p` is `c = true` for `c : Bool`, delegate to `lowerBoolIndicator`.
  if let some (eqTy, lhs, rhs) := p.eq? then
    if eqTy.isConstOf ``Bool then
      let rhs ← unfoldLetFVars rhs
      if rhs.isConstOf ``Bool.true then
        let lBool ← lowerBoolIndicator lhs
        if oneOnTrue then
          return lBool
        else
          -- `if c = true then 0 else 1 = 1 - (if c = true then 1 else 0)`
          let orig := mkPropIteZeroOneInt p dec
          let subExpr ← mkAppM ``HSub.hSub #[mkCanonicalIntExpr 1, mkBoolIteInt lhs]
          let hEq := mkApp (mkConst ``int_one_sub_bool_ite) lhs
          let pfSub : LowerPf := .sub (.const 1) lBool.pe (mkCanonicalIntExpr 1) (mkBoolIteInt lhs)
            (.rfl (mkCanonicalIntExpr 1)) lBool.pf
          return { pe := .sub (.const 1) lBool.pe, pf := .trans (.sub (.const 1) lBool.pe) subExpr orig pfSub hEq }
  let indExpr := if oneOnTrue then mkPropIteOneZeroInt p dec else mkPropIteZeroOneInt p dec
  let (_, res) ← internAtom indExpr
  if !oneOnTrue then
    if let some hp ← tryProveByOmega p then
      let h0 := mkApp3 (mkConst ``bv_prop_ite_zero_one_eq_zero) p dec hp
      addHyp res.pe (.const 0) indExpr (mkCanonicalIntExpr 0) res.pf (.rfl (mkCanonicalIntExpr 0)) h0
    else
      let negP := mkApp (mkConst ``Not) p
      if let some hnp ← tryProveByOmega negP then
        let h1 := mkApp3 (mkConst ``bv_prop_ite_zero_one_eq_one) p dec hnp
        addHyp res.pe (.const 1) indExpr (mkCanonicalIntExpr 1) res.pf (.rfl (mkCanonicalIntExpr 1)) h1
  return res

/-- Lower an `Int`-typed expression `e` to `(pe, pf : evalPExpr env pe = e)`. -/
private partial def lowerInt (e : Expr) : LowerM LowerRes := do
  let e ← stripMDataLet e
  -- 1. `Int.ofNat n` or `Nat.cast n` (delegate early so large `Nat` powers use `proveConstNatEq?`).
  if e.isAppOfArity ``Int.ofNat 1 then
    return ← lowerNat (e.getArg! 0)
  if e.isAppOfArity ``Nat.cast 3 then
    let res ← lowerNat (e.getArg! 2)
    return { pe := res.pe, pf := res.pf }
  -- 2. `let`-bound `Int` FVar: constant-fold if ground, else intern + emit defining equation once.
  if e.isFVar then
    if let some val := (← e.fvarId!.getDecl).value? then
      if let some (c, hEq) ← proveConstIntEq? val then
        let cCanon := mkCanonicalIntExpr c
        let hDef := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Int) e
        let hE ← mkExpectedTypeHint (← mkEqTrans hDef hEq) (mkApp3 (mkConst ``Eq [1]) (mkConst ``Int) e cCanon)
        return { pe := .const c, pf := .trans (.const c) cCanon e (.rfl cCanon) (← mkEqSymm hE) }
      let (_, vRes) ← internAtom e
      if !(← get).expandedFVars.contains e.fvarId! then
        modify fun s => { s with expandedFVars := s.expandedFVars.insert e.fvarId! }
        let lVal ← lowerInt val
        addHyp vRes.pe lVal.pe e val vRes.pf lVal.pf (mkIntRefl e)
      return vRes
  -- 3. Ground `Int` constant (supports arbitrarily large powers via `Int.pow_add`).
  if let some (c, hEq) ← proveConstIntEq? e then
    let cCanon := mkCanonicalIntExpr c
    return { pe := .const c, pf := .trans (.const c) cCanon e (.rfl cCanon) (← mkEqSymm hEq) }
  -- 4. Binary/unary `Int` ring operations.
  if e.isAppOfArity ``HAdd.hAdd 6 || e.isAppOfArity ``Int.add 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let b := e.getArg! (e.getAppNumArgs - 1)
    let la ← lowerInt a
    let lb ← lowerInt b
    return { pe := .add la.pe lb.pe, pf := .add la.pe lb.pe a b la.pf lb.pf }
  if e.isAppOfArity ``HSub.hSub 6 || e.isAppOfArity ``Int.sub 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let b := e.getArg! (e.getAppNumArgs - 1)
    let la ← lowerInt a
    let lb ← lowerInt b
    return { pe := .sub la.pe lb.pe, pf := .sub la.pe lb.pe a b la.pf lb.pf }
  if e.isAppOfArity ``HMul.hMul 6 || e.isAppOfArity ``Int.mul 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let b := e.getArg! (e.getAppNumArgs - 1)
    let la ← lowerInt a
    let lb ← lowerInt b
    return { pe := .mul la.pe lb.pe, pf := .mul la.pe lb.pe a b la.pf lb.pf }
  if e.isAppOfArity ``Neg.neg 3 || e.isAppOfArity ``Int.neg 1 then
    let a := e.getArg! (e.getAppNumArgs - 1)
    let la ← lowerInt a
    return { pe := .neg la.pe, pf := .neg la.pe a la.pf }
  if e.isAppOfArity ``HPow.hPow 6 || e.isAppOfArity ``Int.pow 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let kE := e.getArg! (e.getAppNumArgs - 1)
    if let some k ← evalConstNat? kE then
      if k ≤ 16 then
        let la ← lowerInt a
        return { pe := .pow la.pe k, pf := .pow la.pe a k la.pf }
  -- 5. `Int` Euclidean division / modulo by a positive constant `k`.
  if e.isAppOfArity ``HDiv.hDiv 6 || e.isAppOfArity ``Int.ediv 2 ||
     e.isAppOfArity ``HMod.hMod 6 || e.isAppOfArity ``Int.emod 2 then
    let isDiv := e.isAppOfArity ``HDiv.hDiv 6 || e.isAppOfArity ``Int.ediv 2
    let a := e.getArg! (e.getAppNumArgs - 2)
    let kE := e.getArg! (e.getAppNumArgs - 1)
    if let some kv ← evalConstInt? kE then
      if kv > 0 then
        let qExpr ← mkAppM ``HDiv.hDiv #[a, kE]
        let rExpr ← mkAppM ``HMod.hMod #[a, kE]
        let (_, lq) ← internAtom qExpr (markUserRef := isDiv)
        let (rIdx, lr) ← internAtom rExpr (markUserRef := !isDiv)
        let la ← lowerInt a
        if isDiv then
          modify fun s => {
            s with
            phantomRems := s.phantomRems.push {
              remVarId := rIdx
              dividendPe := la.pe
              dividendPf := la.pf
              modulus := kv
              kind := .int a kv
            }
          }
        let mulE ← mkAppM ``HMul.hMul #[qExpr, kE]
        let lhsE ← mkAppM ``HAdd.hAdd #[mulE, rExpr]
        let hDiv := mkApp2 (mkConst ``int_ediv_emod_limb) a kE
        let kPf : LowerPf ← do
          if let some (_, hk) ← proveConstIntEq? kE then
            let kCanon := mkCanonicalIntExpr kv
            pure (.trans (.const kv) kCanon kE (.rfl kCanon) (← mkEqSymm hk))
          else
            pure (.rfl kE)
        let lMul : LowerPf := .mul lq.pe (.const kv) qExpr kE lq.pf kPf
        let lLhs : LowerPf := .add (.mul lq.pe (.const kv)) lr.pe mulE rExpr lMul lr.pf
        addHyp (.add (.mul lq.pe (.const kv)) lr.pe) la.pe lhsE a lLhs la.pf hDiv
        let res := if isDiv then lq else lr
        return res
  -- 6. `cond c t f` on `Int`.
  if e.isAppOfArity ``cond 4 then
    let c := e.getArg! 1
    let t := e.getArg! 2
    let f := e.getArg! 3
    let hCond := mkApp3 (mkConst ``int_cond_eq_ite) c t f
    let iteE := mkApp5 (mkConst ``ite [1]) (mkConst ``Int) (mkBoolEqTrue c)
      (mkApp2 (mkConst ``instDecidableEqBool) c (mkConst ``Bool.true)) t f
    let lIte ← lowerInt iteE
    return { pe := lIte.pe, pf := .trans lIte.pe iteE e lIte.pf (← mkEqSymm hCond) }
  -- 7. `ite P t f` on `Int`.
  if e.isAppOfArity ``ite 5 then
    let p := e.getArg! 1
    let dec := e.getArg! 2
    let t := e.getArg! 3
    let f := e.getArg! 4
    -- Check `if decide Q = true then t else f` → normalize to `if Q then t else f`.
    if let some (eqTy, lhs, rhs) := p.eq? then
      if eqTy.isConstOf ``Bool then
        let rhs ← unfoldLetFVars rhs
        let lhsNorm ← unfoldLetFVars lhs
        if rhs.isConstOf ``Bool.true && lhsNorm.isAppOfArity ``decide 2 then
          let q := lhsNorm.getArg! 0
          let qDec := lhsNorm.getArg! 1
          let hDec := mkApp4 (mkConst ``int_ite_decide_eq) q qDec t f
          let qIte := mkApp5 (mkConst ``ite [1]) (mkConst ``Int) q qDec t f
          let lQ ← lowerInt qIte
          return { pe := lQ.pe, pf := .trans lQ.pe qIte e lQ.pf (← mkEqSymm hDec) }
    -- Indicator special cases: `0/1` or `1/0`.
    let tVal? ← evalConstInt? t
    let fVal? ← evalConstInt? f
    if tVal? == some 1 && fVal? == some 0 then
      if let some (eqTy, lhs, rhs) := p.eq? then
        if eqTy.isConstOf ``Bool && (← unfoldLetFVars rhs).isConstOf ``Bool.true then
          return ← lowerBoolIndicator lhs
      return ← lowerPropIndicator p dec (oneOnTrue := true)
    if tVal? == some 0 && fVal? == some 1 then
      return ← lowerPropIndicator p dec (oneOnTrue := false)
    -- General `ite` on `Int`: linearize via `int_ite_bool_eq_linear` or `int_ite_eq_linear`.
    if let some (eqTy, lhs, rhs) := p.eq? then
      if eqTy.isConstOf ``Bool && (← unfoldLetFVars rhs).isConstOf ``Bool.true then
        let lInd ← lowerBoolIndicator lhs
        let lt ← lowerInt t
        let lf ← lowerInt f
        let diffE ← mkAppM ``HSub.hSub #[t, f]
        let indE := mkBoolIteInt lhs
        let prodE ← mkAppM ``HMul.hMul #[indE, diffE]
        let linE ← mkAppM ``HAdd.hAdd #[f, prodE]
        let pe : MetaPoly := .add lf.pe (.mul lInd.pe (.sub lt.pe lf.pe))
        let pfSub : LowerPf := .sub lt.pe lf.pe t f lt.pf lf.pf
        let pfMul : LowerPf := .mul lInd.pe (.sub lt.pe lf.pe) indE diffE lInd.pf pfSub
        let pfLin : LowerPf := .add lf.pe (.mul lInd.pe (.sub lt.pe lf.pe)) f prodE lf.pf pfMul
        let hLin := mkApp3 (mkConst ``int_ite_bool_eq_linear) lhs t f
        return { pe, pf := .trans pe linE e pfLin (← mkEqSymm hLin) }
    let lInd ← lowerPropIndicator p dec (oneOnTrue := false)
    let lt ← lowerInt t
    let lf ← lowerInt f
    let diffE ← mkAppM ``HSub.hSub #[f, t]
    let indE := mkPropIteZeroOneInt p dec
    let prodE ← mkAppM ``HMul.hMul #[indE, diffE]
    let linE ← mkAppM ``HAdd.hAdd #[t, prodE]
    let pe : MetaPoly := .add lt.pe (.mul lInd.pe (.sub lf.pe lt.pe))
    let pfSub : LowerPf := .sub lf.pe lt.pe f t lf.pf lt.pf
    let pfMul : LowerPf := .mul lInd.pe (.sub lf.pe lt.pe) indE diffE lInd.pf pfSub
    let pfLin : LowerPf := .add lt.pe (.mul lInd.pe (.sub lf.pe lt.pe)) t prodE lt.pf pfMul
    let hLin := mkApp4 (mkConst ``int_ite_eq_linear) p dec t f
    return { pe, pf := .trans pe linE e pfLin (← mkEqSymm hLin) }
  -- 8. Fallback: opaque `Int` atom.
  let (_, res) ← internAtom e
  return res

/-- Lower a `Nat`-typed expression `e` to `(pe, pf : evalPExpr env pe = (e : Int))`. -/
private partial def lowerNat (e : Expr) : LowerM LowerRes := do
  let e ← stripMDataLet e
  let eInt := mkNatCastInt e
  -- 1. `let`-bound `Nat` FVar.
  if e.isFVar then
    if let some val := (← e.fvarId!.getDecl).value? then
      if let some (n, hEq) ← proveConstNatEq? val then
        let hInt := mkApp3 (mkConst ``nat_eq_toInt) e (mkNatLit n) hEq
        return { pe := .const n, pf := .trans (.const n) (mkCanonicalIntExpr n) eInt (.rfl (mkCanonicalIntExpr n)) (← mkEqSymm hInt) }
      let (_, vRes) ← internAtom eInt
      if !(← get).expandedFVars.contains e.fvarId! then
        modify fun s => { s with expandedFVars := s.expandedFVars.insert e.fvarId! }
        let lVal ← lowerNat val
        addHyp vRes.pe lVal.pe eInt (mkNatCastInt val) vRes.pf lVal.pf (mkIntRefl eInt)
      return vRes
  -- 2. Ground `Nat` constant (supports arbitrarily large powers via `Nat.pow_add`).
  if let some (n, hEq) ← proveConstNatEq? e then
    let hInt := mkApp3 (mkConst ``nat_eq_toInt) e (mkNatLit n) hEq
    return { pe := .const n, pf := .trans (.const n) (mkCanonicalIntExpr n) eInt (.rfl (mkCanonicalIntExpr n)) (← mkEqSymm hInt) }
  -- 3. `BitVec.toNat`.
  if e.isAppOfArity ``BitVec.toNat 2 then
    return ← lowerBvToNat (e.getArg! 1)
  -- 4. `Bool.toNat`.
  if e.isAppOfArity ``Bool.toNat 1 then
    let c := e.getArg! 0
    let lInd ← lowerBoolIndicator c
    let hB := mkApp (mkConst ``bool_toNat_int) c
    return { pe := lInd.pe, pf := .trans lInd.pe (mkBoolIteInt c) eInt lInd.pf (← mkEqSymm hB) }
  -- 5. `Nat` arithmetic.
  if e.isAppOfArity ``HAdd.hAdd 6 || e.isAppOfArity ``Nat.add 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let b := e.getArg! (e.getAppNumArgs - 1)
    let la ← lowerNat a
    let lb ← lowerNat b
    return { pe := .add la.pe lb.pe, pf := .natAdd la.pe lb.pe a b la.pf lb.pf }
  if e.isAppOfArity ``HMul.hMul 6 || e.isAppOfArity ``Nat.mul 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let b := e.getArg! (e.getAppNumArgs - 1)
    let la ← lowerNat a
    let lb ← lowerNat b
    return { pe := .mul la.pe lb.pe, pf := .natMul la.pe lb.pe a b la.pf lb.pf }
  if e.isAppOfArity ``HPow.hPow 6 || e.isAppOfArity ``Nat.pow 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let kE := e.getArg! (e.getAppNumArgs - 1)
    if let some k ← evalConstNat? kE then
      if k ≤ 16 then
        let la ← lowerNat a
        return { pe := .pow la.pe k, pf := .natPow la.pe a k la.pf }
  if e.isAppOfArity ``Nat.succ 1 then
    let a := e.getArg! 0
    let la ← lowerNat a
    return { pe := .add la.pe (.const 1), pf := .natSucc la.pe a la.pf }
  if e.isAppOfArity ``HSub.hSub 6 || e.isAppOfArity ``Nat.sub 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let b := e.getArg! (e.getAppNumArgs - 1)
    let leProp ← mkAppM ``LE.le #[b, a]
    if let some hle ← tryProveByOmega leProp then
      let la ← lowerNat a
      let lb ← lowerNat b
      return { pe := .sub la.pe lb.pe, pf := .natSub la.pe lb.pe a b hle la.pf lb.pf }
  -- 6. `Nat` division / modulo by a positive constant `k`.
  if e.isAppOfArity ``HDiv.hDiv 6 || e.isAppOfArity ``Nat.div 2 ||
     e.isAppOfArity ``HMod.hMod 6 || e.isAppOfArity ``Nat.mod 2 then
    let isDiv := e.isAppOfArity ``HDiv.hDiv 6 || e.isAppOfArity ``Nat.div 2
    let a := e.getArg! (e.getAppNumArgs - 2)
    let kE := e.getArg! (e.getAppNumArgs - 1)
    if let some kv ← evalConstNat? kE then
      if kv > 0 then
        let qNat ← mkAppM ``HDiv.hDiv #[a, kE]
        let rNat ← mkAppM ``HMod.hMod #[a, kE]
        let qInt := mkNatCastInt qNat
        let rInt := mkNatCastInt rNat
        let (_, lq) ← internAtom qInt (markUserRef := isDiv)
        let (rIdx, lr) ← internAtom rInt (markUserRef := !isDiv)
        let la ← lowerNat a
        if isDiv then
          modify fun s => {
            s with
            phantomRems := s.phantomRems.push {
              remVarId := rIdx
              dividendPe := la.pe
              dividendPf := la.pf
              modulus := (kv : Int)
              kind := .nat a kv
            }
          }
        let kInt := mkNatCastInt kE
        let mulE ← mkAppM ``HMul.hMul #[qInt, kInt]
        let lhsE ← mkAppM ``HAdd.hAdd #[mulE, rInt]
        let hDiv := mkApp2 (mkConst ``nat_div_mod_int) a kE
        let kPf : LowerPf ← do
          if let some (_, hk) ← proveConstNatEq? kE then
            let kCanon := mkCanonicalIntExpr (kv : Int)
            let hCast := mkApp3 (mkConst ``int_ofNat_const_eq) kE (mkNatLit kv) hk
            pure (.trans (.const kv) kCanon kInt (.rfl kCanon) (← mkEqSymm hCast))
          else
            pure (.rfl kInt)
        let lMul : LowerPf := .mul lq.pe (.const kv) qInt kInt lq.pf kPf
        let lLhs : LowerPf := .add (.mul lq.pe (.const kv)) lr.pe mulE rInt lMul lr.pf
        addHyp (.add (.mul lq.pe (.const kv)) lr.pe) la.pe lhsE (mkNatCastInt a) lLhs la.pf hDiv
        let res := if isDiv then lq else lr
        return res
  -- 7. `ite` / `cond` on `Nat`.
  if e.isAppOfArity ``ite 5 then
    let p := e.getArg! 1
    let dec := e.getArg! 2
    let t := e.getArg! 3
    let f := e.getArg! 4
    let hIte := mkApp4 (mkConst ``nat_ite_int) p dec t f
    let intIte := mkApp5 (mkConst ``ite [1]) (mkConst ``Int) p dec (mkNatCastInt t) (mkNatCastInt f)
    let lI ← lowerInt intIte
    return { pe := lI.pe, pf := .trans lI.pe intIte eInt lI.pf (← mkEqSymm hIte) }
  if e.isAppOfArity ``cond 4 then
    let c := e.getArg! 1
    let t := e.getArg! 2
    let f := e.getArg! 3
    let hC := mkApp3 (mkConst ``nat_cond_int) c t f
    let intIte := mkApp5 (mkConst ``ite [1]) (mkConst ``Int) (mkBoolEqTrue c)
      (mkApp2 (mkConst ``instDecidableEqBool) c (mkConst ``Bool.true))
      (mkNatCastInt t) (mkNatCastInt f)
    let lI ← lowerInt intIte
    return { pe := lI.pe, pf := .trans lI.pe intIte eInt lI.pf (← mkEqSymm hC) }
  -- 8. Fallback: opaque `Nat` atom.
  let (_, res) ← internAtom eInt
  return res

/-- Lower `(bv.toNat : Int)` for a `BitVec w` expression `bv`, automatically emitting
    multi-limb widening, carry, shift/mask, truncation, and Barrett hypotheses. -/
private partial def lowerBvToNat (bv : Expr) : LowerM LowerRes := do
  let bv ← stripMDataLet bv
  let bvTy ← inferType bv
  let some w ← getBitVecWidth? bvTy
    | do
      let bvToNatE ← mkAppM ``BitVec.toNat #[bv]
      let (_, res) ← internAtom (mkNatCastInt bvToNatE)
      return res
  let wExpr := mkNatLit w
  let eInt := mkBvToNatInt wExpr bv
  -- 1. `let`-bound `BitVec w` FVar.
  if bv.isFVar then
    if let some val := (← bv.fvarId!.getDecl).value? then
      if let some (_, v) ← evalConstBv? val then
        if ← isDefEq (mkCanonicalIntExpr v) eInt then
          return { pe := .const v, pf := .rfl eInt }
      let (_, vRes) ← internAtom eInt
      if !(← get).expandedFVars.contains bv.fvarId! then
        modify fun s => { s with expandedFVars := s.expandedFVars.insert bv.fvarId! }
        let lVal ← lowerBvToNat val
        addHyp vRes.pe lVal.pe eInt (mkBvToNatInt wExpr val) vRes.pf lVal.pf (mkIntRefl eInt)
      return vRes
  -- 2. Ground `BitVec` constant.
  if let some (_, v) ← evalConstBv? bv then
    if ← isDefEq (mkCanonicalIntExpr v) eInt then
      return { pe := .const v, pf := .rfl eInt }
    let hConst := mkApp2 (mkConst ``bv_toNat_ofNat_int) wExpr (mkNatLit v)
    let rhs := mkNatCastInt (← mkAppM ``HMod.hMod #[mkNatLit v, ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]])
    if ← isDefEq (mkCanonicalIntExpr v) rhs then
      return { pe := .const v, pf := .trans (.const v) rhs eInt (.rfl rhs) (← mkEqSymm hConst) }
  -- 3. `ite` / `cond` on `BitVec w`.
  if bv.isAppOfArity ``ite 5 then
    let p := bv.getArg! 1
    let dec := bv.getArg! 2
    let t := bv.getArg! 3
    let f := bv.getArg! 4
    let hIte := mkApp5 (mkConst ``bv_toNat_ite_int) wExpr p dec t f
    let intIte := mkApp5 (mkConst ``ite [1]) (mkConst ``Int) p dec
      (mkBvToNatInt wExpr t) (mkBvToNatInt wExpr f)
    let lI ← lowerInt intIte
    return { pe := lI.pe, pf := .trans lI.pe intIte eInt lI.pf (← mkEqSymm hIte) }
  if bv.isAppOfArity ``cond 4 then
    let c := bv.getArg! 1
    let t := bv.getArg! 2
    let f := bv.getArg! 3
    let hC := mkApp4 (mkConst ``bv_toNat_cond_int) wExpr c t f
    let intIte := mkApp5 (mkConst ``ite [1]) (mkConst ``Int) (mkBoolEqTrue c)
      (mkApp2 (mkConst ``instDecidableEqBool) c (mkConst ``Bool.true))
      (mkBvToNatInt wExpr t) (mkBvToNatInt wExpr f)
    let lI ← lowerInt intIte
    return { pe := lI.pe, pf := .trans lI.pe intIte eInt lI.pf (← mkEqSymm hC) }
  -- 4. Widening product `UMULH`: `(((x.setWidth (2*w) * y.setWidth (2*w)) >>> w).setWidth w)`.
  if let some (x, y) ← matchUmulh? w bv then
    let w2Expr := mkNatLit (2 * w)
    let xW := mkApp3 (mkConst ``BitVec.setWidth) wExpr w2Expr x
    let yW := mkApp3 (mkConst ``BitVec.setWidth) wExpr w2Expr y
    let prodW ← mkAppM ``HMul.hMul #[xW, yW]
    let shiftW ← mkAppM ``HShiftRight.hShiftRight #[prodW, wExpr]
    let canonHi := mkApp3 (mkConst ``BitVec.setWidth) w2Expr wExpr shiftW
    let canonHiInt := mkBvToNatInt wExpr canonHi
    let (_, lHi) ← internAtom canonHiInt
    let mulLo ← mkAppM ``HMul.hMul #[x, y]
    let mulLoInt := mkBvToNatInt wExpr mulLo
    let (_, lLo) ← internAtom mulLoInt
    let lx ← lowerBvToNat x
    let ly ← lowerBvToNat y
    let powW : Int := (2 : Int) ^ w
    let powWInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr])
    let mulTermE ← mkAppM ``HMul.hMul #[canonHiInt, powWInt]
    let lhsE ← mkAppM ``HAdd.hAdd #[mulTermE, mulLoInt]
    let rhsE ← mkAppM ``HMul.hMul #[mkBvToNatInt wExpr x, mkBvToNatInt wExpr y]
    let hUmulh := mkApp3 (mkConst ``bv_umulh_mul_int) wExpr x y
    let lMul : LowerPf := .mul lHi.pe (.const powW) canonHiInt powWInt lHi.pf (.rfl powWInt)
    let lLhs : LowerPf := .add (.mul lHi.pe (.const powW)) lLo.pe mulTermE mulLoInt lMul lLo.pf
    let lRhs : LowerPf := .mul lx.pe ly.pe (mkBvToNatInt wExpr x) (mkBvToNatInt wExpr y) lx.pf ly.pf
    addHyp (.add (.mul lHi.pe (.const powW)) lLo.pe) (.mul lx.pe ly.pe) lhsE rhsE lLhs lRhs hUmulh
    if ← isDefEq canonHiInt eInt then
      return lHi
    -- Handle `extractLsb' w w` case via `bv_extractLsb'_toNat_int`.
    if bv.isAppOfArity ``BitVec.extractLsb' 4 then
      let hExt := mkApp4 (mkConst ``bv_extractLsb'_toNat_int) w2Expr wExpr wExpr (bv.getArg! 3)
      return { pe := lHi.pe, pf := .trans lHi.pe canonHiInt eInt lHi.pf (← mkEqSymm hExt) }
  -- 5. `AddWithCarry` / `Arm64.AddWithCarry64` / `32` / `adcVal` / `sbcVal`.
  if let some (wAc, x, y, cin) ← matchAddWithCarryVal? bv then
    if wAc == w then
      let canonPair := mkApp4 (mkConst ``Carbon.AddWithCarry) wExpr x y cin
      let canonRes := mkApp3 (mkConst ``Prod.fst [0, 0]) (mkApp (mkConst ``BitVec) wExpr)
        (mkConst ``Arm64.PState) canonPair
      let canonResInt := mkBvToNatInt wExpr canonRes
      let (_, lRes) ← internAtom canonResInt
      let lx ← lowerBvToNat x
      let ly ← lowerBvToNat y
      let lCin ← lowerBoolIndicator cin
      let cOutBool := mkApp (mkConst ``Arm64.PState.c)
        (mkApp3 (mkConst ``Prod.snd [0, 0]) (mkApp (mkConst ``BitVec) wExpr)
          (mkConst ``Arm64.PState) canonPair)
      let lCout ← lowerBoolIndicator cOutBool
      let powW : Int := (2 : Int) ^ w
      let powWInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr])
      let cOutInt := mkBoolIteInt cOutBool
      let cInInt := mkBoolIteInt cin
      let mulE ← mkAppM ``HMul.hMul #[cOutInt, powWInt]
      let lhsE ← mkAppM ``HAdd.hAdd #[canonResInt, mulE]
      let sumXY ← mkAppM ``HAdd.hAdd #[mkBvToNatInt wExpr x, mkBvToNatInt wExpr y]
      let rhsE ← mkAppM ``HAdd.hAdd #[sumXY, cInInt]
      let hAwc := mkApp4 (mkConst ``bv_addWithCarry_toNat_int) wExpr x y cin
      let lMul : LowerPf := .mul lCout.pe (.const powW) cOutInt powWInt lCout.pf (.rfl powWInt)
      let lLhs : LowerPf := .add lRes.pe (.mul lCout.pe (.const powW)) canonResInt mulE lRes.pf lMul
      let lXY : LowerPf := .add lx.pe ly.pe (mkBvToNatInt wExpr x) (mkBvToNatInt wExpr y) lx.pf ly.pf
      let lRhs : LowerPf := .add (.add lx.pe ly.pe) lCin.pe sumXY cInInt lXY lCin.pf
      addHyp (.add lRes.pe (.mul lCout.pe (.const powW))) (.add (.add lx.pe ly.pe) lCin.pe)
        lhsE rhsE lLhs lRhs hAwc
      return lRes
  -- 6. `BitVec` addition `a + b` (including Barrett fused negative-constant multiply-add!).
  if let some (lhsBv, rhsBv) ← matchBvAdd? bv then
    -- 6a. Check Barrett pattern: `a * c#w + b` or `b + a * c#w` with `c > 2^(w-1)`.
    let tryBarrett (mulSide addSide : Expr) (mulOnLeft : Bool) : LowerM (Option LowerRes) := do
      let mulSideUnf ← unfoldLetFVars mulSide
      if let some (m1, m2) ← matchBvMul? mulSideUnf then
        let cCand? ← do
          if let some (_, c) ← evalConstBv? m2 then pure (some (m1, c, false))
          else if let some (_, c) ← evalConstBv? m1 then pure (some (m2, c, true))
          else pure none
        if let some (aBv, cVal, constOnLeft) := cCand? then
          let powW := 2 ^ w
          if w > 1 && powW / 2 < cVal && cVal < powW then
            let dVal := powW - cVal
            -- Try proving `aBv.toNat * dVal ≤ addSide.toNat`.
            let leProp ← mkAppM ``LE.le #[← mkAppM ``HMul.hMul #[mkBvToNat wExpr aBv, mkNatLit dVal],
              mkBvToNat wExpr addSide]
            let mut hle? : Option Expr := none
            -- Fast path: `aBv = ((addSide.setWidth v * m#v) >>> k).setWidth w` with `m * d ≤ 2^k`.
            if let some (xBv, vIn, mVal, kShift) ← matchWideMulRShift? w aBv then
              if (← isFastDefEq xBv addSide) && w ≤ vIn &&
                 (2 ^ w - 1) * mVal < 2 ^ vIn && mVal < 2 ^ vIn && mVal * dVal ≤ 2 ^ kShift then
                let h1 ← tryProveByOmega (← mkAppM ``LE.le #[wExpr, mkNatLit vIn])
                let h2 ← tryProveByOmega (← mkAppM ``LT.lt #[← mkAppM ``HMul.hMul #[← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr], mkNatLit 1], mkNatLit mVal], ← mkAppM ``HPow.hPow #[mkNatLit 2, mkNatLit vIn]])
                let h3 ← tryProveByOmega (← mkAppM ``LT.lt #[mkNatLit mVal, ← mkAppM ``HPow.hPow #[mkNatLit 2, mkNatLit vIn]])
                let h4 ← tryProveByOmega (← mkAppM ``LE.le #[← mkAppM ``HMul.hMul #[mkNatLit mVal, mkNatLit dVal], ← mkAppM ``HPow.hPow #[mkNatLit 2, mkNatLit kShift]])
                if let (some p1, some p2, some p3, some p4) := (h1, h2, h3, h4) then
                  let pf := mkAppN (mkConst ``bv_wide_mul_rshift_le)
                    #[wExpr, mkNatLit vIn, mkNatLit kShift, xBv, mkNatLit mVal, mkNatLit dVal, p1, p2, p3, p4]
                  if ← isDefEq (← inferType pf) leProp then
                    hle? := some pf
            if hle?.isNone then
              hle? ← tryProveByOmega leProp
            if let some hle := hle? then
              let hcd ← tryProveByOmega (← mkAppM ``Eq #[← mkAppM ``HAdd.hAdd #[mkNatLit cVal, mkNatLit dVal], ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]])
              let hd ← tryProveByOmega (← mkAppM ``LT.lt #[mkNatLit 0, mkNatLit dVal])
              if let (some pcd, some pd) := (hcd, hd) then
                let thmName :=
                  match mulOnLeft, constOnLeft with
                  | true, false  => ``bv_mul_neg_add_toNat_int
                  | false, false => ``bv_add_mul_neg_toNat_int
                  | true, true   => ``bv_const_mul_neg_add_toNat_int
                  | false, true  => ``bv_add_const_mul_neg_toNat_int
                let hEq := mkAppN (mkConst thmName)
                  #[wExpr, aBv, addSide, mkNatLit cVal, mkNatLit dVal, pcd, pd, hle]
                let eqTy ← inferType hEq
                if let some (_, lhsT, rhsT) := eqTy.eq? then
                  if ← isDefEq lhsT eInt then
                    let la ← lowerBvToNat aBv
                    let lb ← lowerBvToNat addSide
                    let dInt := mkNatCastInt (mkNatLit dVal)
                    let mulE ← mkAppM ``HMul.hMul #[mkBvToNatInt wExpr aBv, dInt]
                    let pfMul : LowerPf := .mul la.pe (.const dVal) (mkBvToNatInt wExpr aBv) dInt la.pf (.rfl dInt)
                    let pfSub : LowerPf := .sub lb.pe (.mul la.pe (.const dVal)) (mkBvToNatInt wExpr addSide) mulE lb.pf pfMul
                    let pe : MetaPoly := .sub lb.pe (.mul la.pe (.const dVal))
                    return some { pe, pf := .trans pe rhsT eInt pfSub (← mkEqSymm hEq) }
      return none
    if let some res ← tryBarrett lhsBv rhsBv true then
      return res
    if let some res ← tryBarrett rhsBv lhsBv false then
      return res
    -- 6b. Check no-carry addition via `omega`.
    let ltProp ← mkAppM ``LT.lt #[← mkAppM ``HAdd.hAdd #[mkBvToNat wExpr lhsBv, mkBvToNat wExpr rhsBv],
      ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]]
    if let some hlt ← tryProveByOmega ltProp then
      let lx ← lowerBvToNat lhsBv
      let ly ← lowerBvToNat rhsBv
      let sumIntE ← mkAppM ``HAdd.hAdd #[mkBvToNatInt wExpr lhsBv, mkBvToNatInt wExpr rhsBv]
      let hNoCarry := mkApp4 (mkConst ``bv_add_toNat_no_carry_int) wExpr lhsBv rhsBv hlt
      let pfAdd : LowerPf := .add lx.pe ly.pe (mkBvToNatInt wExpr lhsBv) (mkBvToNatInt wExpr rhsBv) lx.pf ly.pf
      return { pe := .add lx.pe ly.pe, pf := .trans (.add lx.pe ly.pe) sumIntE eInt pfAdd (← mkEqSymm hNoCarry) }
    -- 6c. General wrapping addition with carry bit.
    let (_, lSum) ← internAtom eInt
    let lx ← lowerBvToNat lhsBv
    let ly ← lowerBvToNat rhsBv
    let ltDec ← synthInstance (mkApp (mkConst ``Decidable) ltProp)
    let lCarry ← lowerPropIndicator ltProp ltDec (oneOnTrue := false)
    let powW : Int := (2 : Int) ^ w
    let powWInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr])
    let carryInt := mkPropIteZeroOneInt ltProp ltDec
    let mulE ← mkAppM ``HMul.hMul #[carryInt, powWInt]
    let lhsE ← mkAppM ``HAdd.hAdd #[eInt, mulE]
    let rhsE ← mkAppM ``HAdd.hAdd #[mkBvToNatInt wExpr lhsBv, mkBvToNatInt wExpr rhsBv]
    let hCarry := mkApp3 (mkConst ``bv_add_toNat_carry_int) wExpr lhsBv rhsBv
    let lMul : LowerPf := .mul lCarry.pe (.const powW) carryInt powWInt lCarry.pf (.rfl powWInt)
    let lLhs : LowerPf := .add lSum.pe (.mul lCarry.pe (.const powW)) eInt mulE lSum.pf lMul
    let lRhs : LowerPf := .add lx.pe ly.pe (mkBvToNatInt wExpr lhsBv) (mkBvToNatInt wExpr rhsBv) lx.pf ly.pf
    addHyp (.add lSum.pe (.mul lCarry.pe (.const powW))) (.add lx.pe ly.pe) lhsE rhsE lLhs lRhs hCarry
    return lSum
  -- 7. `BitVec` subtraction `a - b`.
  if let some (lhsBv, rhsBv) ← matchBvSub? bv then
    let leProp ← mkAppM ``LE.le #[mkBvToNat wExpr rhsBv, mkBvToNat wExpr lhsBv]
    if let some hle ← tryProveByOmega leProp then
      let lx ← lowerBvToNat lhsBv
      let ly ← lowerBvToNat rhsBv
      let diffE ← mkAppM ``HSub.hSub #[mkBvToNatInt wExpr lhsBv, mkBvToNatInt wExpr rhsBv]
      let hNoBorrow := mkApp4 (mkConst ``bv_sub_toNat_no_borrow_int) wExpr lhsBv rhsBv hle
      let pfSub : LowerPf := .sub lx.pe ly.pe (mkBvToNatInt wExpr lhsBv) (mkBvToNatInt wExpr rhsBv) lx.pf ly.pf
      return { pe := .sub lx.pe ly.pe, pf := .trans (.sub lx.pe ly.pe) diffE eInt pfSub (← mkEqSymm hNoBorrow) }
    let (_, lDiff) ← internAtom eInt
    let lx ← lowerBvToNat lhsBv
    let ly ← lowerBvToNat rhsBv
    let leDec ← synthInstance (mkApp (mkConst ``Decidable) leProp)
    let lBorrow ← lowerPropIndicator leProp leDec (oneOnTrue := false)
    let powW : Int := (2 : Int) ^ w
    let powWInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr])
    let borrowInt := mkPropIteZeroOneInt leProp leDec
    let subE ← mkAppM ``HSub.hSub #[mkBvToNatInt wExpr lhsBv, mkBvToNatInt wExpr rhsBv]
    let mulE ← mkAppM ``HMul.hMul #[borrowInt, powWInt]
    let rhsE ← mkAppM ``HAdd.hAdd #[subE, mulE]
    let hSub := mkApp3 (mkConst ``bv_sub_toNat_carry_int) wExpr lhsBv rhsBv
    let lSub : LowerPf := .sub lx.pe ly.pe (mkBvToNatInt wExpr lhsBv) (mkBvToNatInt wExpr rhsBv) lx.pf ly.pf
    let lMul : LowerPf := .mul lBorrow.pe (.const powW) borrowInt powWInt lBorrow.pf (.rfl powWInt)
    let lRhs : LowerPf := .add (.sub lx.pe ly.pe) (.mul lBorrow.pe (.const powW)) subE mulE lSub lMul
    addHyp lDiff.pe (.add (.sub lx.pe ly.pe) (.mul lBorrow.pe (.const powW))) eInt rhsE lDiff.pf lRhs hSub
    return lDiff
  -- 8. `BitVec` multiplication `a * b`.
  if let some (lhsBv, rhsBv) ← matchBvMul? bv then
    -- Fast no-overflow check when one operand is a constant `c#w`, avoiding `BitVec.toNat_ofNat`
    -- inside `Nat.mul` (which can trigger unary `Nat.mul` unfolding in `Kernel.isDefEq`).
    if let some (_, cVal) ← evalConstBv? rhsBv then
      let powWNat ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]
      let ltProp ← mkAppM ``LT.lt #[← mkAppM ``HMul.hMul #[mkBvToNat wExpr lhsBv, mkNatLit cVal], powWNat]
      if let some hlt ← tryProveByOmega ltProp then
        if let some hc ← tryProveByOmega (← mkAppM ``LT.lt #[mkNatLit cVal, powWNat]) then
          let hNoOv := mkApp5 (mkConst ``bv_mul_const_toNat_no_overflow_int) wExpr lhsBv (mkNatLit cVal) hc hlt
          if let some (_, lhsT, rhsT) := (← inferType hNoOv).eq? then
            if ← isDefEq lhsT eInt then
              let lx ← lowerBvToNat lhsBv
              let cInt := mkNatCastInt (mkNatLit cVal)
              let pfMul : LowerPf := .mul lx.pe (.const cVal) (mkBvToNatInt wExpr lhsBv) cInt lx.pf (.rfl cInt)
              return { pe := .mul lx.pe (.const cVal), pf := .trans (.mul lx.pe (.const cVal)) rhsT eInt pfMul (← mkEqSymm hNoOv) }
    else if let some (_, cVal) ← evalConstBv? lhsBv then
      let powWNat ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]
      let ltProp ← mkAppM ``LT.lt #[← mkAppM ``HMul.hMul #[mkNatLit cVal, mkBvToNat wExpr rhsBv], powWNat]
      if let some hlt ← tryProveByOmega ltProp then
        if let some hc ← tryProveByOmega (← mkAppM ``LT.lt #[mkNatLit cVal, powWNat]) then
          let hNoOv := mkApp5 (mkConst ``bv_const_mul_toNat_no_overflow_int) wExpr rhsBv (mkNatLit cVal) hc hlt
          if let some (_, lhsT, rhsT) := (← inferType hNoOv).eq? then
            if ← isDefEq lhsT eInt then
              let ly ← lowerBvToNat rhsBv
              let cInt := mkNatCastInt (mkNatLit cVal)
              let pfMul : LowerPf := .mul (.const cVal) ly.pe cInt (mkBvToNatInt wExpr rhsBv) (.rfl cInt) ly.pf
              return { pe := .mul (.const cVal) ly.pe, pf := .trans (.mul (.const cVal) ly.pe) rhsT eInt pfMul (← mkEqSymm hNoOv) }
    else
      let ltProp ← mkAppM ``LT.lt #[← mkAppM ``HMul.hMul #[mkBvToNat wExpr lhsBv, mkBvToNat wExpr rhsBv],
        ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]]
      if let some hlt ← tryProveByOmega ltProp then
        let lx ← lowerBvToNat lhsBv
        let ly ← lowerBvToNat rhsBv
        let prodE ← mkAppM ``HMul.hMul #[mkBvToNatInt wExpr lhsBv, mkBvToNatInt wExpr rhsBv]
        let hNoOv := mkApp4 (mkConst ``bv_mul_toNat_no_overflow_int) wExpr lhsBv rhsBv hlt
        let pfMul : LowerPf := .mul lx.pe ly.pe (mkBvToNatInt wExpr lhsBv) (mkBvToNatInt wExpr rhsBv) lx.pf ly.pf
        return { pe := .mul lx.pe ly.pe, pf := .trans (.mul lx.pe ly.pe) prodE eInt pfMul (← mkEqSymm hNoOv) }
    let (_, lProd) ← internAtom eInt
    let lx ← lowerBvToNat lhsBv
    let ly ← lowerBvToNat rhsBv
    let powW : Int := (2 : Int) ^ w
    let pow2wNat ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]
    let qNat ← mkAppM ``HDiv.hDiv #[← mkAppM ``HMul.hMul #[mkBvToNat wExpr lhsBv, mkBvToNat wExpr rhsBv], pow2wNat]
    let qInt := mkNatCastInt qNat
    let (_, lQ) ← internAtom qInt (markUserRef := false)
    let powWInt := mkNatCastInt pow2wNat
    let mulE ← mkAppM ``HMul.hMul #[qInt, powWInt]
    let lhsE ← mkAppM ``HAdd.hAdd #[eInt, mulE]
    let rhsE ← mkAppM ``HMul.hMul #[mkBvToNatInt wExpr lhsBv, mkBvToNatInt wExpr rhsBv]
    let hMul := mkApp3 (mkConst ``bv_mul_toNat_int) wExpr lhsBv rhsBv
    let lMul : LowerPf := .mul lQ.pe (.const powW) qInt powWInt lQ.pf (.rfl powWInt)
    let lLhs : LowerPf := .add lProd.pe (.mul lQ.pe (.const powW)) eInt mulE lProd.pf lMul
    let lRhs : LowerPf := .mul lx.pe ly.pe (mkBvToNatInt wExpr lhsBv) (mkBvToNatInt wExpr rhsBv) lx.pf ly.pf
    addHyp (.add lProd.pe (.mul lQ.pe (.const powW))) (.mul lx.pe ly.pe) lhsE rhsE lLhs lRhs hMul
    return lProd
  -- 9. `BitVec` unary negation `-x`.
  if bv.isAppOfArity ``Neg.neg 3 || bv.isAppOfArity ``BitVec.neg 2 then
    let x := bv.getArg! (bv.getAppNumArgs - 1)
    let (_, lNeg) ← internAtom eInt
    let lx ← lowerBvToNat x
    let eq0Prop ← mkAppM ``Eq #[mkBvToNat wExpr x, mkNatLit 0]
    let eq0Dec ← synthInstance (mkApp (mkConst ``Decidable) eq0Prop)
    let lInd ← lowerPropIndicator eq0Prop eq0Dec (oneOnTrue := false)
    let powW : Int := (2 : Int) ^ w
    let powWInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr])
    let indInt := mkPropIteZeroOneInt eq0Prop eq0Dec
    let lhsE ← mkAppM ``HAdd.hAdd #[eInt, mkBvToNatInt wExpr x]
    let rhsE ← mkAppM ``HMul.hMul #[indInt, powWInt]
    let hNeg := mkApp2 (mkConst ``bv_neg_toNat_int) wExpr x
    let lLhs : LowerPf := .add lNeg.pe lx.pe eInt (mkBvToNatInt wExpr x) lNeg.pf lx.pf
    let lRhs : LowerPf := .mul lInd.pe (.const powW) indInt powWInt lInd.pf (.rfl powWInt)
    addHyp (.add lNeg.pe lx.pe) (.mul lInd.pe (.const powW)) lhsE rhsE lLhs lRhs hNeg
    return lNeg
  -- 10. `BitVec` bitwise NOT `~~~x`.
  if bv.isAppOfArity ``Complement.complement 3 || bv.isAppOfArity ``BitVec.not 2 then
    let x := bv.getArg! (bv.getAppNumArgs - 1)
    let (_, lNot) ← internAtom eInt
    let lx ← lowerBvToNat x
    let powW : Int := (2 : Int) ^ w
    let powWInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr])
    let lhsE ← mkAppM ``HAdd.hAdd #[eInt, mkBvToNatInt wExpr x]
    let rhsE ← mkAppM ``HSub.hSub #[powWInt, mkCanonicalIntExpr 1]
    let hNot := mkApp2 (mkConst ``bv_not_toNat_int) wExpr x
    let lLhs : LowerPf := .add lNot.pe lx.pe eInt (mkBvToNatInt wExpr x) lNot.pf lx.pf
    let lRhs : LowerPf := .sub (.const powW) (.const 1) powWInt (mkCanonicalIntExpr 1) (.rfl powWInt) (.rfl (mkCanonicalIntExpr 1))
    addHyp (.add lNot.pe lx.pe) (.sub (.const powW) (.const 1)) lhsE rhsE lLhs lRhs hNot
    return lNot
  -- 11. `BitVec` right shift `x >>> k` (`k ≤ w`).
  if let some (x, k, _) ← matchBvRShift? bv then
    if k ≤ w then
      let kExpr := mkNatLit k
      let canonShift ← mkAppM ``HShiftRight.hShiftRight #[x, kExpr]
      let canonShiftInt := mkBvToNatInt wExpr canonShift
      let (_, lHi) ← internAtom canonShiftInt (markUserRef := true)
      let maskBv := mkApp2 (mkConst ``BitVec.ofNat) wExpr (← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr], mkNatLit 1])
      let maskAnd ← mkAppM ``HAnd.hAnd #[x, maskBv]
      let maskAndInt := mkBvToNatInt wExpr maskAnd
      let (loIdx, lLo) ← internAtom maskAndInt (markUserRef := false)
      let lx ← lowerBvToNat x
      let powK : Int := (2 : Int) ^ k
      let powKInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr])
      modify fun s => {
        s with
        phantomRems := s.phantomRems.push {
          remVarId := loIdx
          dividendPe := lx.pe
          dividendPf := lx.pf
          modulus := powK
          kind := .bvMask w k x
        }
      }
      if let some hk ← tryProveByOmega (← mkAppM ``LE.le #[kExpr, wExpr]) then
        let mulE ← mkAppM ``HMul.hMul #[canonShiftInt, powKInt]
        let lhsE ← mkAppM ``HAdd.hAdd #[mulE, maskAndInt]
        let hRsh := mkApp4 (mkConst ``bv_rshift_mask_int) wExpr kExpr hk x
        let lMul : LowerPf := .mul lHi.pe (.const powK) canonShiftInt powKInt lHi.pf (.rfl powKInt)
        let lLhs : LowerPf := .add (.mul lHi.pe (.const powK)) lLo.pe mulE maskAndInt lMul lLo.pf
        addHyp (.add (.mul lHi.pe (.const powK)) lLo.pe) lx.pe lhsE (mkBvToNatInt wExpr x) lLhs lx.pf hRsh
      return lHi
  -- 12. `BitVec` power-of-2 mask `x &&& (2^k - 1)#w` or `(2^k - 1)#w &&& x`.
  if let some (aBv, bBv) ← matchBvAnd? bv then
    let maskInfo? ← do
      if let some (_, mVal) ← evalConstBv? bBv then
        if let some k := isPow2Nat? (mVal + 1) then
          if k ≤ w then pure (some (aBv, k, false)) else pure none
        else pure none
      else if let some (_, mVal) ← evalConstBv? aBv then
        if let some k := isPow2Nat? (mVal + 1) then
          if k ≤ w then pure (some (bBv, k, true)) else pure none
        else pure none
      else pure none
    if let some (x, k, flipped) := maskInfo? then
      let kExpr := mkNatLit k
      let maskBv := mkApp2 (mkConst ``BitVec.ofNat) wExpr (← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr], mkNatLit 1])
      let canonMask ← mkAppM ``HAnd.hAnd #[x, maskBv]
      let canonMaskInt := mkBvToNatInt wExpr canonMask
      let (_, lLo) ← internAtom canonMaskInt (markUserRef := true)
      let canonShift ← mkAppM ``HShiftRight.hShiftRight #[x, kExpr]
      let canonShiftInt := mkBvToNatInt wExpr canonShift
      let (_, lHi) ← internAtom canonShiftInt (markUserRef := false)
      let lx ← lowerBvToNat x
      let powK : Int := (2 : Int) ^ k
      let powKInt := mkNatCastInt (← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr])
      if let some hk ← tryProveByOmega (← mkAppM ``LE.le #[kExpr, wExpr]) then
        let mulE ← mkAppM ``HMul.hMul #[canonShiftInt, powKInt]
        let lhsE ← mkAppM ``HAdd.hAdd #[mulE, canonMaskInt]
        let hRsh := mkApp4 (mkConst ``bv_rshift_mask_int) wExpr kExpr hk x
        let lMul : LowerPf := .mul lHi.pe (.const powK) canonShiftInt powKInt lHi.pf (.rfl powKInt)
        let lLhs : LowerPf := .add (.mul lHi.pe (.const powK)) lLo.pe mulE canonMaskInt lMul lLo.pf
        addHyp (.add (.mul lHi.pe (.const powK)) lLo.pe) lx.pe lhsE (mkBvToNatInt wExpr x) lLhs lx.pf hRsh
      if flipped then
        let hComm := mkApp3 (mkConst ``bv_and_comm_toNat_int) wExpr aBv bBv
        return { pe := lLo.pe, pf := .trans lLo.pe canonMaskInt eInt lLo.pf (← mkEqSymm hComm) }
      else
        return lLo
  -- 13. `BitVec` left shift `x <<< k`.
  if let some (x, k, _) ← matchBvLShift? bv then
    let kExpr := mkNatLit k
    let powK : Int := (2 : Int) ^ k
    let powKNat ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
    let powKInt := mkNatCastInt powKNat
    let powWNat ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]
    let ltProp ← mkAppM ``LT.lt #[← mkAppM ``HMul.hMul #[mkBvToNat wExpr x, powKNat], powWNat]
    if let some hlt ← tryProveByOmega ltProp then
      let lx ← lowerBvToNat x
      let mulE ← mkAppM ``HMul.hMul #[mkBvToNatInt wExpr x, powKInt]
      let hNoOv := mkApp4 (mkConst ``bv_lshift_toNat_no_overflow_int) wExpr kExpr x hlt
      let pfMul : LowerPf := .mul lx.pe (.const powK) (mkBvToNatInt wExpr x) powKInt lx.pf (.rfl powKInt)
      return { pe := .mul lx.pe (.const powK), pf := .trans (.mul lx.pe (.const powK)) mulE eInt pfMul (← mkEqSymm hNoOv) }
    let (_, lShl) ← internAtom eInt
    let lx ← lowerBvToNat x
    let powW : Int := (2 : Int) ^ w
    let powWInt := mkNatCastInt powWNat
    let qNat ← mkAppM ``HDiv.hDiv #[← mkAppM ``HMul.hMul #[mkBvToNat wExpr x, powKNat], powWNat]
    let qInt := mkNatCastInt qNat
    let (_, lQ) ← internAtom qInt (markUserRef := false)
    let mulQ ← mkAppM ``HMul.hMul #[qInt, powWInt]
    let lhsE ← mkAppM ``HAdd.hAdd #[eInt, mulQ]
    let rhsE ← mkAppM ``HMul.hMul #[mkBvToNatInt wExpr x, powKInt]
    let hShl := mkApp3 (mkConst ``bv_lshift_toNat_div_mod_int) wExpr kExpr x
    let lMulQ : LowerPf := .mul lQ.pe (.const powW) qInt powWInt lQ.pf (.rfl powWInt)
    let lLhs : LowerPf := .add lShl.pe (.mul lQ.pe (.const powW)) eInt mulQ lShl.pf lMulQ
    let lRhs : LowerPf := .mul lx.pe (.const powK) (mkBvToNatInt wExpr x) powKInt lx.pf (.rfl powKInt)
    addHyp (.add lShl.pe (.mul lQ.pe (.const powW))) (.mul lx.pe (.const powK)) lhsE rhsE lLhs lRhs hShl
    return lShl
  -- 14. `BitVec.setWidth` / `zeroExtend` / `truncate`.
  if let some (wIn, vOut, x) ← matchSetWidth? bv then
    if vOut == w then
      let wInExpr := mkNatLit wIn
      if wIn ≤ vOut then
        if let some hle ← tryProveByOmega (← mkAppM ``LE.le #[wInExpr, wExpr]) then
          let lx ← lowerBvToNat x
          let hEq := mkApp4 (mkConst ``bv_setWidth_toNat_of_le_int) wInExpr wExpr hle x
          return { pe := lx.pe, pf := .trans lx.pe (mkBvToNatInt wInExpr x) eInt lx.pf (← mkEqSymm hEq) }
      -- Check if `x = s >>> k` with `wIn ≤ k + vOut` (exact truncation after right-shift!).
      let xUnf ← unfoldLetFVars x
      if let some (sBv, kShift, _) ← matchBvRShift? xUnf then
        if wIn ≤ kShift + vOut then
          if let some hle ← tryProveByOmega (← mkAppM ``LE.le #[wInExpr, ← mkAppM ``HAdd.hAdd #[mkNatLit kShift, wExpr]]) then
            let hlt := mkApp5 (mkConst ``bv_rshift_toNat_lt) wInExpr (mkNatLit kShift) wExpr hle sBv
            let lx ← lowerBvToNat x
            let hEq := mkApp4 (mkConst ``bv_setWidth_toNat_of_lt_int) wInExpr wExpr x hlt
            if ← isDefEq (← inferType hEq) (← mkEq eInt (mkBvToNatInt wInExpr x)) then
              return { pe := lx.pe, pf := .trans lx.pe (mkBvToNatInt wInExpr x) eInt lx.pf (← mkEqSymm hEq) }
      -- Check if `omega` proves `x.toNat < 2^vOut`.
      let ltProp ← mkAppM ``LT.lt #[mkBvToNat wInExpr x, ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]]
      if let some hlt ← tryProveByOmega ltProp then
        let lx ← lowerBvToNat x
        let hEq := mkApp4 (mkConst ``bv_setWidth_toNat_of_lt_int) wInExpr wExpr x hlt
        return { pe := lx.pe, pf := .trans lx.pe (mkBvToNatInt wInExpr x) eInt lx.pf (← mkEqSymm hEq) }
      -- General truncation with quotient.
      let (_, lLo) ← internAtom eInt
      let lx ← lowerBvToNat x
      let powV : Int := (2 : Int) ^ vOut
      let powVNat ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]
      let powVInt := mkNatCastInt powVNat
      let qNat ← mkAppM ``HDiv.hDiv #[mkBvToNat wInExpr x, powVNat]
      let qInt := mkNatCastInt qNat
      let (_, lQ) ← internAtom qInt (markUserRef := false)
      let mulQ ← mkAppM ``HMul.hMul #[qInt, powVInt]
      let lhsE ← mkAppM ``HAdd.hAdd #[eInt, mulQ]
      let hSw := mkApp3 (mkConst ``bv_setWidth_toNat_div_mod) wInExpr wExpr x
      let lMulQ : LowerPf := .mul lQ.pe (.const powV) qInt powVInt lQ.pf (.rfl powVInt)
      let lLhs : LowerPf := .add lLo.pe (.mul lQ.pe (.const powV)) eInt mulQ lLo.pf lMulQ
      addHyp (.add lLo.pe (.mul lQ.pe (.const powV))) lx.pe lhsE (mkBvToNatInt wInExpr x) lLhs lx.pf hSw
      return lLo
  -- 15. `BitVec.extractLsb' start len x`.
  if bv.isAppOfArity ``BitVec.extractLsb' 4 then
    let wInExpr := bv.getArg! 0
    let startE := bv.getArg! 1
    let lenE := bv.getArg! 2
    let x := bv.getArg! 3
    let shiftX ← mkAppM ``HShiftRight.hShiftRight #[x, startE]
    let truncX := mkApp3 (mkConst ``BitVec.setWidth) wInExpr lenE shiftX
    let lTrunc ← lowerBvToNat truncX
    let hExt := mkApp4 (mkConst ``bv_extractLsb'_toNat_int) wInExpr startE lenE x
    return { pe := lTrunc.pe, pf := .trans lTrunc.pe (mkBvToNatInt lenE truncX) eInt lTrunc.pf (← mkEqSymm hExt) }
  -- 16. Fallback: opaque `BitVec` atom.
  let (_, res) ← internAtom eInt
  return res

end

/-! ## 9. Local Context Collection & Phantom Remainder Zero-Probing -/

private partial def collectHyp (hExpr ty : Expr) : LowerM Unit := do
  let ty ← stripMDataLet ty
  if ty.isAppOfArity ``And 2 then
    let p := ty.getArg! 0
    let q := ty.getArg! 1
    collectHyp (mkApp3 (mkConst ``And.left) p q hExpr) p
    collectHyp (mkApp3 (mkConst ``And.right) p q hExpr) q
    return
  let some (eqTy, lhs, rhs) := ty.eq? | return
  let eqTyW ← whnf eqTy
  if eqTyW.isConstOf ``Bool then
    let lhsU ← unfoldLetFVars lhs
    let rhsU ← unfoldLetFVars rhs
    if rhsU.isConstOf ``Bool.true then
      recordBoolEq lhs true hExpr
    else if rhsU.isConstOf ``Bool.false then
      recordBoolEq lhs false hExpr
    else if lhsU.isConstOf ``Bool.true then
      recordBoolEq rhs true (← mkEqSymm hExpr)
    else if lhsU.isConstOf ``Bool.false then
      recordBoolEq rhs false (← mkEqSymm hExpr)
    return
  if eqTyW.isConstOf ``Int then
    let ll ← lowerInt lhs
    let lr ← lowerInt rhs
    addHyp ll.pe lr.pe lhs rhs ll.pf lr.pf hExpr
    return
  if eqTyW.isConstOf ``Nat then
    let ll ← lowerNat lhs
    let lr ← lowerNat rhs
    let hInt := mkApp3 (mkConst ``nat_eq_toInt) lhs rhs hExpr
    addHyp ll.pe lr.pe (mkNatCastInt lhs) (mkNatCastInt rhs) ll.pf lr.pf hInt
    return
  if let some w ← getBitVecWidth? eqTyW then
    let wExpr := mkNatLit w
    let ll ← lowerBvToNat lhs
    let lr ← lowerBvToNat rhs
    let hInt := mkApp4 (mkConst ``bv_eq_toNat_int) wExpr lhs rhs hExpr
    addHyp ll.pe lr.pe (mkBvToNatInt wExpr lhs) (mkBvToNatInt wExpr rhs) ll.pf lr.pf hInt
    return

private def collectLocalContext : LowerM Unit := do
  let lctx ← getLCtx
  -- Pass 1: collect `Bool` equalities first so `AddWithCarry` carry indicators see `c = false`/`true`.
  for ldecl in lctx do
    if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
    if ldecl.isLet then continue
    let ty ← instantiateMVars ldecl.type
    if let some (eqTy, _, _) := ty.eq? then
      if (← whnf eqTy).isConstOf ``Bool then
        collectHyp ldecl.toExpr ty
  -- Pass 2: collect `Int` / `Nat` / `BitVec` equalities (and `And` bundles).
  for ldecl in lctx do
    if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
    if ldecl.isLet then continue
    let ty ← instantiateMVars ldecl.type
    if ← isProp ty then
      collectHyp ldecl.toExpr ty

/-- Build right-nested `evalHyps env hyps` proof term from filtered `HypEntry` array. -/
private def mkEvalHypsProof (envRef envTreeExpr : Expr) (varTree : VarTree) (hyps : List HypEntry) : Expr :=
  match hyps with
  | [] => mkConst ``True.intro
  | h :: rest =>
    let restList := mkHypPairListExpr (rest.map fun e => (e.lhs, e.rhs))
    let p1 := mkApp3 (mkConst ``Eq [1]) (mkConst ``Int)
      (mkApp2 (mkConst ``evalPExpr) envRef (pexprToExpr h.lhs))
      (mkApp2 (mkConst ``evalPExpr) envRef (pexprToExpr h.rhs))
    let p2 := mkApp2 (mkConst ``evalHyps) envRef restList
    mkApp4 (mkConst ``And.intro) p1 p2
      (h.mkProof envRef envTreeExpr varTree)
      (mkEvalHypsProof envRef envTreeExpr varTree rest)

/-- Filter `(hyps, cofactors)` to only keep entries whose cofactor is not `.const 0`. -/
private def filterActiveHyps (hyps : Array HypEntry) (cofactors : List MetaPoly) :
    List HypEntry × List MetaPoly :=
  let rec go (hs : List HypEntry) (cs : List MetaPoly) : List HypEntry × List MetaPoly :=
    match hs, cs with
    | h :: hs', c :: cs' =>
      let (fhs, fcs) := go hs' cs'
      if c == .const 0 then (fhs, fcs) else (h :: fhs, c :: fcs)
    | _, _ => ([], [])
  go hyps.toList cofactors

/-- Probe unreferenced ("phantom") remainders from divisions `a / K` or shifts `x >>> k`
    (such as Montgomery exact divisions `(a + m * q) / R`): if `bv-smt --solve-limb` proves
    `dividend ≡ 0 (mod K)`, emit a kernel-checked `rem = 0` hypothesis! -/
private def probePhantomRemainders (timeoutMs : Nat) (trace : Bool) : LowerM Unit := do
  let probeTimeout := min timeoutMs 400
  let phantoms := (← get).phantomRems
  for pr in phantoms do
    let st ← get
    if st.userRefVars.contains pr.remVarId then
      continue
    let hypPairs := st.hyps.toList.map fun h => (h.lhs, h.rhs)
    let reqJson := mkLimbRequestJson pr.dividendPe (.const 0) pr.modulus hypPairs probeTimeout
    let resp ← try
      runLimbSmt reqJson probeTimeout
    catch _ =>
      pure (.unknown "probe failed")
    match resp with
    | .unknown _ => pure ()
    | .proved q cofs =>
      let (activeHyps, activeCofs) := filterActiveHyps st.hyps cofs
      let activePairs := activeHyps.map fun h => (h.lhs, h.rhs)
      if trace then
        logInfo m!"limb_smt: proved phantom remainder var {pr.remVarId} = 0 (mod {pr.modulus})"
      -- Build a self-contained closed proof of `rem = 0` using the current snapshot of `atoms` & `hyps`.
      let atomsSnap := st.atoms
      let varTree := buildVarTree atomsSnap
      let envTree := varTree.toExpr
      let envVal := mkApp (mkConst ``VarEnv.get) envTree
      let hCheck := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) (mkConst ``Bool.true)
      let remAtom := atomsSnap[pr.remVarId]!
      let remZeroPf? : Option Expr ← withLetDecl `env (← mkArrow (mkConst ``Nat) (mkConst ``Int)) envVal fun envFVar => do
        let hHyps := mkEvalHypsProof envFVar envTree varTree activeHyps
        let hypsE := mkHypPairListExpr activePairs
        let cofsE := mkPExprListExpr activeCofs
        let qE := pexprToExpr q
        let divE := pexprToExpr pr.dividendPe
        let hDiv := pr.dividendPf.toExpr envFVar envTree varTree
        match pr.kind with
        | .nat aExpr k =>
          if let some hkPos ← tryProveByOmega (← mkAppM ``LT.lt #[mkNatLit 0, mkNatLit k]) then
            let body := mkAppN (mkConst ``close_nat_mod_const)
              #[envFVar, aExpr, mkNatLit 0, mkNatLit k, hkPos, divE, hypsE, qE, cofsE, hDiv, hCheck, hHyps]
            let hNat ← mkLetFVars #[envFVar] body
            let hInt := mkApp3 (mkConst ``nat_eq_toInt) (← mkAppM ``HMod.hMod #[aExpr, mkNatLit k]) (mkNatLit 0) hNat
            pure (some hInt)
          else pure none
        | .int aExpr k =>
          if let (some h0, some hp) :=
              (← tryProveByOmega (← mkAppM ``LE.le #[mkCanonicalIntExpr 0, mkCanonicalIntExpr 0]),
               ← tryProveByOmega (← mkAppM ``LT.lt #[mkCanonicalIntExpr 0, mkCanonicalIntExpr k])) then
            let body := mkAppN (mkConst ``close_int_emod_const)
              #[envFVar, aExpr, mkCanonicalIntExpr 0, mkCanonicalIntExpr k, h0, hp, divE, hypsE, qE, cofsE, hDiv, hCheck, hHyps]
            pure (some (← mkLetFVars #[envFVar] body))
          else pure none
        | .bvMask w k xExpr =>
          let wE := mkNatLit w
          let kE := mkNatLit k
          let powK := 2 ^ k
          if let (some hkLe, some hPos) :=
              (← tryProveByOmega (← mkAppM ``LE.le #[kE, wE]),
               ← tryProveByOmega (← mkAppM ``LT.lt #[mkNatLit 0, mkNatLit powK])) then
            let body := mkAppN (mkConst ``close_nat_mod_const)
              #[envFVar, mkBvToNat wE xExpr, mkNatLit 0, mkNatLit powK, hPos, divE, hypsE, qE, cofsE, hDiv, hCheck, hHyps]
            let hMod ← mkLetFVars #[envFVar] body
            let hMask := mkApp4 (mkConst ``bv_rshift_mask_zero_of_mod_zero) wE kE hkLe xExpr
            let hMask := mkApp hMask hMod
            pure (some hMask)
          else pure none
      if let some pfZero := remZeroPf? then
        addHyp (.var pr.remVarId) (.const 0) remAtom (mkCanonicalIntExpr 0)
          (.var pr.remVarId) (.rfl (mkCanonicalIntExpr 0)) pfZero

/-! ## 10. Goal Classification & Top-Level `limbSmtGoal` / `limb_smt` Tactic -/

private inductive GoalKind where
  | intEq (a b : Expr)
  | intMod (a b pExpr : Expr) (p : Int)
  | intModConst (a cExpr pExpr : Expr) (c p : Int) (symm : Bool)
  | natEq (a b : Expr)
  | natMod (a b mExpr : Expr) (m : Nat)
  | natModConst (a cExpr mExpr : Expr) (c m : Nat) (symm : Bool)
  | bvEq (w : Nat) (a b : Expr)

private def matchIntMod? (e : Expr) : MetaM (Option (Expr × Expr × Int)) := do
  let e ← stripMDataLet e
  if e.isAppOfArity ``HMod.hMod 6 || e.isAppOfArity ``Int.emod 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let pE := e.getArg! (e.getAppNumArgs - 1)
    if let some p ← evalConstInt? pE then
      if p > 0 then
        return some (a, pE, p)
  return none

private def matchNatMod? (e : Expr) : MetaM (Option (Expr × Expr × Nat)) := do
  let e ← stripMDataLet e
  if e.isAppOfArity ``HMod.hMod 6 || e.isAppOfArity ``Nat.mod 2 then
    let a := e.getArg! (e.getAppNumArgs - 2)
    let mE := e.getArg! (e.getAppNumArgs - 1)
    if let some m ← evalConstNat? mE then
      if m > 0 then
        return some (a, mE, m)
  return none

private def classifyGoal (eqTy lhs rhs : Expr) : MetaM GoalKind := do
  let eqTyW ← whnf eqTy
  if eqTyW.isConstOf ``Int then
    match (← matchIntMod? lhs), (← matchIntMod? rhs) with
    | some (a, pE, p), some (b, _, p') =>
      if p == p' then
        return .intMod a b pE p
    | some (a, pE, p), none =>
      if let some c ← evalConstInt? rhs then
        if 0 ≤ c && c < p then
          return .intModConst a rhs pE c p false
    | none, some (b, pE, p) =>
      if let some c ← evalConstInt? lhs then
        if 0 ≤ c && c < p then
          return .intModConst b lhs pE c p true
    | none, none => pure ()
    return .intEq lhs rhs
  if eqTyW.isConstOf ``Nat then
    match (← matchNatMod? lhs), (← matchNatMod? rhs) with
    | some (a, mE, m), some (b, _, m') =>
      if m == m' then
        return .natMod a b mE m
    | some (a, mE, m), none =>
      if let some c ← evalConstNat? rhs then
        if c < m then
          return .natModConst a rhs mE c m false
    | none, some (b, mE, m) =>
      if let some c ← evalConstNat? lhs then
        if c < m then
          return .natModConst b lhs mE c m true
    | none, none => pure ()
    return .natEq lhs rhs
  if let some w ← getBitVecWidth? eqTyW then
    if w > 0 then
      return .bvEq w lhs rhs
  throwError "limb_smt: expected an equality on `Int`, `Nat`, or `BitVec w`, got type:\n  {eqTy}"

/-- Close a multi-limb polynomial equality or modular congruence goal `g` via
    `bv-smt --solve-limb` and zero-TCB reflective verification in `ProofLib.BV.LimbCert`. -/
def limbSmtGoal (g : MVarId) (timeoutMsOverride? : Option Nat := none) : MetaM Unit := do
  let (_, g) ← g.intros
  g.withContext do
    let tgt ← instantiateMVars (← g.getType)
    let some (eqTy, lhs, rhs) := tgt.eq?
      | throwError "limb_smt: expected an equality goal, got:\n  {tgt}"
    let kind ← classifyGoal eqTy lhs rhs
    if ← isFastDefEq lhs rhs then
      g.assign (← mkEqRefl lhs)
      return
    let opts ← getOptions
    let optTimeout := proofLib.limb.timeoutMs.get opts
    let timeoutMs :=
      if opts.contains proofLib.limb.timeoutMs.name then optTimeout
      else timeoutMsOverride?.getD optTimeout
    let trace := proofLib.limb.trace.get opts
    let ((lRes, rRes, modulus), st) ← (do
      -- First collect local context (especially Bool equalities like `c = false`) before lowering!
      collectLocalContext
      let (lRes, rRes, modulus) ← match kind with
        | .intEq a b =>
          pure (← lowerInt a, ← lowerInt b, (0 : Int))
        | .intMod a b _ p =>
          pure (← lowerInt a, ← lowerInt b, p)
        | .intModConst a cExpr _ c p _ =>
          pure (← lowerInt a, { pe := .const c, pf := .rfl cExpr }, p)
        | .natEq a b =>
          pure (← lowerNat a, ← lowerNat b, (0 : Int))
        | .natMod a b _ m =>
          pure (← lowerNat a, ← lowerNat b, (m : Int))
        | .natModConst a cExpr _ c m _ =>
          pure (← lowerNat a, { pe := .const c, pf := .rfl (mkNatCastInt cExpr) }, (m : Int))
        | .bvEq w a b =>
          pure (← lowerBvToNat a, ← lowerBvToNat b, (2 : Int) ^ w)
      -- Probe any unreferenced Montgomery/exact-division phantom remainders.
      probePhantomRemainders timeoutMs trace
      pure (lRes, rRes, modulus)
    ).run {}
    let hypPairs := st.hyps.toList.map fun h => (h.lhs, h.rhs)
    let reqJson := mkLimbRequestJson lRes.pe rRes.pe modulus hypPairs timeoutMs
    if trace then
      logInfo m!"limb_smt atoms ({st.atoms.size}): {st.atoms.toList}"
      logInfo m!"limb_smt request:\n{reqJson}"
    let resp ← runLimbSmt reqJson timeoutMs
    match resp with
    | .unknown reason =>
      throwError "limb_smt: {reason}"
    | .proved q cofs =>
      if trace then
        logInfo m!"limb_smt proved: q = {repr q}, cofactors = {repr cofs}"
      let (activeHyps, activeCofs) := filterActiveHyps st.hyps cofs
      let activePairs := activeHyps.map fun h => (h.lhs, h.rhs)
      let qFinal := if modulus == 0 then MetaPoly.const 0 else q
      let varTree := buildVarTree st.atoms
      let envTree := varTree.toExpr
      let envVal := mkApp (mkConst ``VarEnv.get) envTree
      let hCheck := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) (mkConst ``Bool.true)
      let pf ← withLetDecl `env (← mkArrow (mkConst ``Nat) (mkConst ``Int)) envVal fun envFVar => do
        let hHyps := mkEvalHypsProof envFVar envTree varTree activeHyps
        let hypsE := mkHypPairListExpr activePairs
        let cofsE := mkPExprListExpr activeCofs
        let lhsE := pexprToExpr lRes.pe
        let rhsE := pexprToExpr rRes.pe
        let qE := pexprToExpr qFinal
        let hlhs := lRes.pf.toExpr envFVar envTree varTree
        let hrhs := rRes.pf.toExpr envFVar envTree varTree
        let body ← match kind with
          | .intEq a b =>
            pure <| mkAppN (mkConst ``close_int_eq)
              #[envFVar, a, b, lhsE, rhsE, hypsE, cofsE, hlhs, hrhs, hCheck, hHyps]
          | .intMod a b pExpr pVal =>
            if let some (_, hp) ← proveConstIntEq? pExpr then
              pure <| mkAppN (mkConst ``close_int_emod_of_eq)
                #[envFVar, a, b, pExpr, mkCanonicalIntExpr pVal, hp, lhsE, rhsE, hypsE, qE, cofsE, hlhs, hrhs, hCheck, hHyps]
            else
              pure <| mkAppN (mkConst ``close_int_emod)
                #[envFVar, a, b, pExpr, lhsE, rhsE, hypsE, qE, cofsE, hlhs, hrhs, hCheck, hHyps]
          | .intModConst a cExpr pExpr cVal pVal isSymm =>
            if let (some (_, hc), some (_, hp)) := (← proveConstIntEq? cExpr, ← proveConstIntEq? pExpr) then
              let cCanon := mkCanonicalIntExpr cVal
              let pCanon := mkCanonicalIntExpr pVal
              let some hc0 ← tryProveByOmega (← mkAppM ``LE.le #[mkCanonicalIntExpr 0, cCanon])
                | throwError "limb_smt: failed to prove 0 ≤ constant remainder"
              let some hcp ← tryProveByOmega (← mkAppM ``LT.lt #[cCanon, pCanon])
                | throwError "limb_smt: failed to prove constant remainder < modulus"
              let p := mkAppN (mkConst ``close_int_emod_const_of_eq)
                #[envFVar, a, cExpr, cCanon, pExpr, pCanon, hc, hp, hc0, hcp, lhsE, hypsE, qE, cofsE, hlhs, hCheck, hHyps]
              if isSymm then mkEqSymm p else pure p
            else
              let some hc0 ← tryProveByOmega (← mkAppM ``LE.le #[mkCanonicalIntExpr 0, cExpr])
                | throwError "limb_smt: failed to prove 0 ≤ constant remainder"
              let some hcp ← tryProveByOmega (← mkAppM ``LT.lt #[cExpr, pExpr])
                | throwError "limb_smt: failed to prove constant remainder < modulus"
              let p := mkAppN (mkConst ``close_int_emod_const)
                #[envFVar, a, cExpr, pExpr, hc0, hcp, lhsE, hypsE, qE, cofsE, hlhs, hCheck, hHyps]
              if isSymm then mkEqSymm p else pure p
          | .natEq a b =>
            pure <| mkAppN (mkConst ``checkLimbCert_nat_eq)
              #[envFVar, a, b, lhsE, rhsE, hypsE, cofsE, hlhs, hrhs, hCheck, hHyps]
          | .natMod a b mExpr m =>
            if let some (_, hm) ← proveConstNatEq? mExpr then
              pure <| mkAppN (mkConst ``checkLimbCert_nat_mod_of_eq)
                #[envFVar, a, b, mExpr, mkNatLit m, hm, lhsE, rhsE, hypsE, qE, cofsE, hlhs, hrhs, hCheck, hHyps]
            else
              pure <| mkAppN (mkConst ``checkLimbCert_nat_mod)
                #[envFVar, a, b, mExpr, lhsE, rhsE, hypsE, qE, cofsE, hlhs, hrhs, hCheck, hHyps]
          | .natModConst a cExpr mExpr _ m isSymm =>
            if let some (_, hm) ← proveConstNatEq? mExpr then
              let some hcm ← tryProveByOmega (← mkAppM ``LT.lt #[cExpr, mkNatLit m])
                | throwError "limb_smt: failed to prove constant remainder < modulus"
              let p := mkAppN (mkConst ``close_nat_mod_const_of_eq)
                #[envFVar, a, cExpr, mExpr, mkNatLit m, hm, hcm, lhsE, hypsE, qE, cofsE, hlhs, hCheck, hHyps]
              if isSymm then mkEqSymm p else pure p
            else
              let some hcm ← tryProveByOmega (← mkAppM ``LT.lt #[cExpr, mExpr])
                | throwError "limb_smt: failed to prove constant remainder < modulus"
              let p := mkAppN (mkConst ``close_nat_mod_const)
                #[envFVar, a, cExpr, mExpr, hcm, lhsE, hypsE, qE, cofsE, hlhs, hCheck, hHyps]
              if isSymm then mkEqSymm p else pure p
          | .bvEq w a b =>
            pure <| mkAppN (mkConst ``checkLimbCert_bv_eq)
              #[mkNatLit w, envFVar, a, b, lhsE, rhsE, hypsE, qE, cofsE, hlhs, hrhs, hCheck, hHyps]
        mkLetFVars #[envFVar] body
      g.assign pf

/-- Kernel-checked proof-producing multi-limb polynomial and carry-chain SMT tactic
    (zero `Lean.ofReduceBool`, strictly `[propext, Classical.choice, Quot.sound]`).
    Optionally accepts `[id1, id2, ...]` to unfold user definitions cleanly before lowering. -/
syntax (name := limbSmtTac) "limb_smt" (" [" ident,* "]")? : tactic

@[tactic limbSmtTac]
def evalLimbSmt : Tactic := fun stx => do
  match stx with
  | `(tactic| limb_smt) =>
    let g ← getMainGoal
    limbSmtGoal g
    replaceMainGoal []
  | `(tactic| limb_smt [$ids,*]) =>
    let idArr := ids.getElems
    if !idArr.isEmpty then
      for id in idArr do
        discard <| realizeGlobalConstNoOverloadWithInfo id
      let simpArgs : Array (TSyntax `Lean.Parser.Tactic.simpLemma) ←
        idArr.mapM fun id => `(Lean.Parser.Tactic.simpLemma| $id:term)
      evalTactic (← `(tactic| try simp only [$simpArgs,*] at *))
    if (← getGoals).isEmpty then
      return
    let g ← getMainGoal
    limbSmtGoal g
    replaceMainGoal []
  | _ => throwUnsupportedSyntax

end

end ProofLib.BV.LimbSmt
