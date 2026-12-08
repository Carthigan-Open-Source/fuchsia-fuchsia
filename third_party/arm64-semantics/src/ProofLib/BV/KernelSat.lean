/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Std.Tactic.BVDecide.Normalize
public meta import Lean
meta import Lean.Meta.Tactic.BVDecide.Normalize
meta import Std.Tactic.BVDecide.LRAT.Parser
meta import Std.Tactic.BVDecide.LRAT.Actions

/-!
# Direct Proof-Term AIG + Trimmed-LRAT Kernel Reconstructor (`ProofLib.BV.KernelSat`)

- **Layer / Role**: Untrusted bitvector proof automation (`ProofLib:Proof`, zero extra axioms).
- **Purpose**: Proves fixed-width `BitVec` / `Bool` / `Prop` goals with zero `Lean.ofReduceBool`
  and zero `Kernel.whnf` reflection evaluation. Runs kernel-checked preprocessing and
  `bv_normalize`, bitblasts into a CSE-hashed constant-folding AIG in `MetaM` with direct
  bit-level semantic proofs, queries `cadical` for an LRAT UNSAT proof, backward-trims both
  the LRAT chain and the AIG/CNF cone, and emits a compact linear-size CPS proof term checked
  directly by the Lean kernel using only `[propext, Classical.choice, Quot.sound]`.
-/

set_option autoImplicit false

public section

namespace ProofLib.BV.KernelSat

/-! ## 1. CPS RUP & Tseitin Clause Lemmas -/

theorem elim_false_branch {b : Bool} (hnotf : b = false → False) (k : b = true → False) : False := by
  cases b with
  | false => exact hnotf rfl
  | true => exact k rfl

theorem elim_true_branch {b : Bool} (hnott : b = true → False) (k : b = false → False) : False := by
  cases b with
  | true => exact hnott rfl
  | false => exact k rfl

theorem prop2_0_t {b : Bool} {A : Prop} (c : b = false → A → False) (ha : A)
    (k : b = true → False) : False := by
  cases b with
  | false => exact c rfl ha
  | true => exact k rfl

theorem prop2_0_f {b : Bool} {A : Prop} (c : b = true → A → False) (ha : A)
    (k : b = false → False) : False := by
  cases b with
  | true => exact c rfl ha
  | false => exact k rfl

theorem prop3_0_t {b : Bool} {A B : Prop} (c : b = false → A → B → False) (ha : A) (hb : B)
    (k : b = true → False) : False := by
  cases b with
  | false => exact c rfl ha hb
  | true => exact k rfl

theorem prop3_0_f {b : Bool} {A B : Prop} (c : b = true → A → B → False) (ha : A) (hb : B)
    (k : b = false → False) : False := by
  cases b with
  | true => exact c rfl ha hb
  | false => exact k rfl

theorem prop3_1_t {b : Bool} {A B : Prop} (c : A → b = false → B → False) (ha : A) (hb : B)
    (k : b = true → False) : False := by
  cases b with
  | false => exact c ha rfl hb
  | true => exact k rfl

theorem prop3_1_f {b : Bool} {A B : Prop} (c : A → b = true → B → False) (ha : A) (hb : B)
    (k : b = false → False) : False := by
  cases b with
  | true => exact c ha rfl hb
  | false => exact k rfl

theorem clash_tf {b : Bool} (ht : b = true) (hf : b = false) : False := by
  rw [ht] at hf; contradiction

theorem unit_pos {w e : Bool} (pf : w = e) (he : e = true) (hf : w = false) : False := by
  rw [hf] at pf; rw [he] at pf; contradiction

theorem unit_neg {w e : Bool} (pf : (!w) = e) (he : e = true) (ht : w = true) : False := by
  rw [ht] at pf; rw [he] at pf; contradiction

theorem unit_false {e : Bool} (pf : false = e) (he : e = true) : False := by
  rw [he] at pf; contradiction

-- Tseitin clauses for AIG AND gate `w := l1 && l2` across the 4 child-polarity pairs.
-- Polarity tag: p = positive (`x`), n = negative (`!x`).

theorem ts_and_pp_1 {a b : Bool} (h : (a && b) = true) (ha : a = false) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_pp_2 {a b : Bool} (h : (a && b) = true) (hb : b = false) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_pp_3 {a b : Bool} (h : (a && b) = false) (ha : a = true) (hb : b = true) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_pn_1 {a b : Bool} (h : (a && !b) = true) (ha : a = false) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_pn_2 {a b : Bool} (h : (a && !b) = true) (hb : b = true) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_pn_3 {a b : Bool} (h : (a && !b) = false) (ha : a = true) (hb : b = false) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_np_1 {a b : Bool} (h : (!a && b) = true) (ha : a = true) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_np_2 {a b : Bool} (h : (!a && b) = true) (hb : b = false) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_np_3 {a b : Bool} (h : (!a && b) = false) (ha : a = false) (hb : b = true) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_nn_1 {a b : Bool} (h : (!a && !b) = true) (ha : a = true) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_nn_2 {a b : Bool} (h : (!a && !b) = true) (hb : b = true) : False := by
  cases a <;> cases b <;> contradiction

theorem ts_and_nn_3 {a b : Bool} (h : (!a && !b) = false) (ha : a = false) (hb : b = false) : False := by
  cases a <;> cases b <;> contradiction

/-! ## 2. AIG Gate & Boolean Semantic Link Lemmas -/

theorem not_not_symm (a : Bool) : a = !(!a) := by cases a <;> rfl
theorem and_false_l (a : Bool) : false = (false && a) := rfl
theorem and_false_r (a : Bool) : false = (a && false) := by cases a <;> rfl
theorem and_true_l (a : Bool) : a = (true && a) := rfl
theorem and_true_r (a : Bool) : a = (a && true) := by cases a <;> rfl
theorem and_self_symm (a : Bool) : a = (a && a) := by cases a <;> rfl
theorem and_not_self_l (a : Bool) : false = (a && !a) := by cases a <;> rfl
theorem and_not_self_r (a : Bool) : false = (!a && a) := by cases a <;> rfl

theorem and_comm_eq {w a b : Bool} (h : w = (b && a)) : w = (a && b) := by
  rw [h, Bool.and_comm]

theorem or_false_l (a : Bool) : a = (false || a) := rfl
theorem or_false_r (a : Bool) : a = (a || false) := by cases a <;> rfl
theorem or_true_l (a : Bool) : true = (true || a) := rfl
theorem or_true_r (a : Bool) : true = (a || true) := by cases a <;> rfl
theorem or_self_symm (a : Bool) : a = (a || a) := by cases a <;> rfl
theorem or_not_self_l (a : Bool) : true = (a || !a) := by cases a <;> rfl
theorem or_not_self_r (a : Bool) : true = (!a || a) := by cases a <;> rfl

theorem xor_false_l (a : Bool) : a = (false ^^ a) := by cases a <;> rfl
theorem xor_false_r (a : Bool) : a = (a ^^ false) := by cases a <;> rfl
theorem xor_true_l {a r : Bool} (h : r = !a) : r = (true ^^ a) := by subst h; cases a <;> rfl
theorem xor_true_r {a r : Bool} (h : r = !a) : r = (a ^^ true) := by subst h; cases a <;> rfl
theorem xor_self_symm (a : Bool) : false = (a ^^ a) := by cases a <;> rfl
theorem xor_not_self_l (a : Bool) : true = (a ^^ !a) := by cases a <;> rfl
theorem xor_not_self_r (a : Bool) : true = (!a ^^ a) := by cases a <;> rfl

theorem beq_true_l (a : Bool) : a = (true == a) := by cases a <;> rfl
theorem beq_true_r (a : Bool) : a = (a == true) := by cases a <;> rfl
theorem beq_false_l {a r : Bool} (h : r = !a) : r = (false == a) := by subst h; cases a <;> rfl
theorem beq_false_r {a r : Bool} (h : r = !a) : r = (a == false) := by subst h; cases a <;> rfl
theorem beq_self_symm (a : Bool) : true = (a == a) := by cases a <;> rfl
theorem beq_not_self_l (a : Bool) : false = (a == !a) := by cases a <;> rfl
theorem beq_not_self_r (a : Bool) : false = (!a == a) := by cases a <;> rfl

theorem cond_true_l (t f : Bool) : t = cond true t f := rfl
theorem cond_false_l (t f : Bool) : f = cond false t f := rfl
theorem cond_same_symm (c a : Bool) : a = cond c a a := by cases c <;> rfl

theorem link_not {a x r : Bool} (ha : a = x) (hr : r = !a) : r = !x := by
  subst ha; exact hr

theorem link_and {a b x y r : Bool} (ha : a = x) (hb : b = y) (hr : r = (a && b)) :
    r = (x && y) := by
  subst ha hb; exact hr

theorem link_or {a b x y r : Bool} (ha : a = x) (hb : b = y) (hr : r = (a || b)) :
    r = (x || y) := by
  subst ha hb; exact hr

theorem link_xor {a b x y r : Bool} (ha : a = x) (hb : b = y) (hr : r = (a ^^ b)) :
    r = (x ^^ y) := by
  subst ha hb; exact hr

theorem link_beq_bool {a b x y r : Bool} (ha : a = x) (hb : b = y) (hr : r = (a == b)) :
    r = (x == y) := by
  subst ha hb; exact hr

theorem link_cond_bool {c t f xc xt xf r : Bool}
    (hc : c = xc) (ht : t = xt) (hf : f = xf) (hr : r = cond c t f) :
    r = cond xc xt xf := by
  subst hc ht hf; exact hr

theorem mk_or_gate {a b na nb g r : Bool}
    (hna : na = !a) (hnb : nb = !b) (hg : g = (na && nb)) (hr : r = !g) :
    r = (a || b) := by
  subst hna hnb hg hr; cases a <;> cases b <;> rfl

theorem mk_xor_gate {a b na nb g z ng nz p : Bool}
    (hna : na = !a) (hnb : nb = !b)
    (hg : g = (a && b)) (hz : z = (na && nb))
    (hng : ng = !g) (hnz : nz = !z) (hp : p = (ng && nz)) :
    p = (a ^^ b) := by
  subst hna hnb hg hz hng hnz hp; cases a <;> cases b <;> rfl

theorem mk_beq_gate {a b na nb u v nu nv r : Bool}
    (hna : na = !a) (hnb : nb = !b)
    (hu : u = (a && nb)) (hv : v = (na && b))
    (hnu : nu = !u) (hnv : nv = !v) (hr : r = (nu && nv)) :
    r = (a == b) := by
  subst hna hnb hu hv hnu hnv hr; cases a <;> cases b <;> rfl

theorem mk_cond_gate {c t f nc u v nu nv w r : Bool}
    (hnc : nc = !c)
    (hu : u = (c && t)) (hv : v = (nc && f))
    (hnu : nu = !u) (hnv : nv = !v) (hw : w = (nu && nv)) (hr : r = !w) :
    r = cond c t f := by
  subst hnc hu hv hnu hnv hw hr; cases c <;> cases t <;> cases f <;> rfl

/-! ## 3. BitVec Bit-Level Semantic Link Lemmas (GMP-only `Nat` checks) -/

private theorem lt_of_blt {a b : Nat} (h : Nat.blt a b = true) : a < b := by
  simp [Nat.blt] at h; omega

private theorem le_of_ble {a b : Nat} (h : Nat.ble a b = true) : a ≤ b := by
  simpa [Nat.ble_eq] using h

private theorem eq_of_beq {a b : Nat} (h : Nat.beq a b = true) : a = b :=
  Nat.eq_of_beq_eq_true h

theorem bv_zero_getLsbD (w i : Nat) : false = (BitVec.ofNat w 0).getLsbD i := by
  change false = (0#w).getLsbD i
  exact (BitVec.getLsbD_zero).symm

theorem bv_ofNat_getLsbD {w c i : Nat} {b : Bool}
    (h : (Nat.blt i w && Nat.beq ((c / (2 ^ i)) % 2) 1) = b) :
    b = (BitVec.ofNat w c).getLsbD i := by
  rw [BitVec.getLsbD_ofNat, ← h]
  congr 1
  rw [Nat.testBit, Nat.shiftRight_eq_div_pow, Nat.and_comm, Nat.and_one_is_mod]
  cases hmod : (c / 2 ^ i) % 2 with
  | zero => rfl
  | succ n =>
    have hlt : (c / 2 ^ i) % 2 < 2 := Nat.mod_lt _ (by omega)
    rw [hmod] at hlt
    have : n = 0 := by omega
    subst this; rfl

theorem bv_getLsbD_ge {w i : Nat} {x : BitVec w} (h : Nat.ble w i = true) :
    false = x.getLsbD i := by
  have hle : w ≤ i := le_of_ble h
  exact (BitVec.getLsbD_of_ge x i hle).symm

theorem bv_and_bit {w i : Nat} {x y : BitVec w} {a b r : Bool}
    (ha : a = x.getLsbD i) (hb : b = y.getLsbD i) (hr : r = (a && b)) :
    r = (x &&& y).getLsbD i := by
  rw [BitVec.getLsbD_and, ← ha, ← hb]; exact hr

theorem bv_or_bit {w i : Nat} {x y : BitVec w} {a b r : Bool}
    (ha : a = x.getLsbD i) (hb : b = y.getLsbD i) (hr : r = (a || b)) :
    r = (x ||| y).getLsbD i := by
  rw [BitVec.getLsbD_or, ← ha, ← hb]; exact hr

theorem bv_xor_bit {w i : Nat} {x y : BitVec w} {a b r : Bool}
    (ha : a = x.getLsbD i) (hb : b = y.getLsbD i) (hr : r = (a ^^ b)) :
    r = (x ^^^ y).getLsbD i := by
  rw [BitVec.getLsbD_xor, ← ha, ← hb]; exact hr

theorem bv_not_bit {w i : Nat} {x : BitVec w} {a r : Bool}
    (hi : Nat.blt i w = true) (ha : a = x.getLsbD i) (hr : r = !a) :
    r = (~~~x).getLsbD i := by
  have hlt : i < w := lt_of_blt hi
  rw [BitVec.getLsbD_not, decide_eq_true hlt, Bool.true_and, ← ha]; exact hr

theorem bv_extract_bit_in {w start len i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i len = true) (hj : Nat.beq (start + i) j = true) (ha : a = x.getLsbD j) :
    a = (BitVec.extractLsb' start len x).getLsbD i := by
  have hlt : i < len := lt_of_blt hi
  have heq : start + i = j := eq_of_beq hj
  rw [BitVec.getLsbD_extractLsb', decide_eq_true hlt, Bool.true_and, heq]; exact ha

theorem bv_extract_bit_out {w start len i : Nat} {x : BitVec w}
    (ho : Nat.ble w (start + i) = true) :
    false = (BitVec.extractLsb' start len x).getLsbD i := by
  have hle : w ≤ start + i := le_of_ble ho
  rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_of_ge x (start + i) hle, Bool.and_false]

theorem bv_append_bit_lo {n m i : Nat} {x : BitVec n} {y : BitVec m} {a : Bool}
    (hi : Nat.blt i m = true) (ha : a = y.getLsbD i) :
    a = (x ++ y).getLsbD i := by
  have hlt : i < m := lt_of_blt hi
  rw [BitVec.getLsbD_append]; simp only [hlt, ↓reduceIte]; exact ha

theorem bv_append_bit_hi {n m i j : Nat} {x : BitVec n} {y : BitVec m} {a : Bool}
    (hi : Nat.ble m i = true) (hj : Nat.beq (i - m) j = true) (ha : a = x.getLsbD j) :
    a = (x ++ y).getLsbD i := by
  have hle : m ≤ i := le_of_ble hi
  have heq : i - m = j := eq_of_beq hj
  rw [BitVec.getLsbD_append, ite_eq_right (fun h => absurd h (by omega)), heq]; exact ha

theorem bv_replicate_bit {w n i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i (w * n) = true) (hj : Nat.beq (i % w) j = true) (ha : a = x.getLsbD j) :
    a = (BitVec.replicate n x).getLsbD i := by
  have hlt : i < w * n := lt_of_blt hi
  have heq : i % w = j := eq_of_beq hj
  rw [BitVec.getLsbD_replicate, decide_eq_true hlt, Bool.true_and, heq]; exact ha

theorem bv_setWidth_bit_in {n m i : Nat} {x : BitVec n} {a : Bool}
    (hi : Nat.blt i m = true) (ha : a = x.getLsbD i) :
    a = (BitVec.setWidth m x).getLsbD i := by
  have hlt : i < m := lt_of_blt hi
  rw [BitVec.getLsbD_setWidth, decide_eq_true hlt, Bool.true_and]; exact ha

theorem bv_setWidth_bit_out {n m i : Nat} {x : BitVec n}
    (ho : Nat.ble n i = true) :
    false = (BitVec.setWidth m x).getLsbD i := by
  have hle : n ≤ i := le_of_ble ho
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_of_ge x i hle, Bool.and_false]

theorem bv_signExtend_bit_in {w v i : Nat} {x : BitVec w} {a : Bool}
    (hv : Nat.blt i v = true) (hw : Nat.blt i w = true) (ha : a = x.getLsbD i) :
    a = (BitVec.signExtend v x).getLsbD i := by
  have hltw : i < w := lt_of_blt hw
  rw [BitVec.getLsbD_signExtend, decide_eq_true (lt_of_blt hv), Bool.true_and]
  simp only [hltw, ↓reduceIte]; exact ha

theorem bv_signExtend_bit_msb {w v i m : Nat} {x : BitVec w} {a : Bool}
    (hv : Nat.blt i v = true) (hw : Nat.ble w i = true)
    (hm : Nat.beq (w - 1) m = true) (hpos : Nat.blt 0 w = true) (ha : a = x.getLsbD m) :
    a = (BitVec.signExtend v x).getLsbD i := by
  have hle : w ≤ i := le_of_ble hw
  have hlt : 0 < w := lt_of_blt hpos
  have heq : w - 1 = m := eq_of_beq hm
  rw [BitVec.getLsbD_signExtend, decide_eq_true (lt_of_blt hv), Bool.true_and,
    ite_eq_right (fun h => absurd h (by omega)), BitVec.msb_eq_getLsbD_last, heq]
  exact ha

theorem bv_signExtend_bit_zero {v i : Nat} {x : BitVec 0} :
    false = (BitVec.signExtend v x).getLsbD i := by
  rw [BitVec.getLsbD_signExtend]
  simp [BitVec.msb]

theorem bv_sshiftRight_bit_in {w s i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i w = true) (hj : Nat.beq (s + i) j = true)
    (hjw : Nat.blt j w = true) (ha : a = x.getLsbD j) :
    a = (x.sshiftRight s).getLsbD i := by
  have hlti : i < w := lt_of_blt hi
  have heq : s + i = j := eq_of_beq hj
  have hltj : j < w := lt_of_blt hjw
  rw [BitVec.getLsbD_sshiftRight, decide_eq_false (by omega), Bool.not_false, Bool.true_and, heq]
  simp only [hltj, ↓reduceIte]; exact ha

theorem bv_sshiftRight_bit_msb {w s i m : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i w = true) (hge : Nat.ble w (s + i) = true)
    (hm : Nat.beq (w - 1) m = true) (ha : a = x.getLsbD m) :
    a = (x.sshiftRight s).getLsbD i := by
  have hlti : i < w := lt_of_blt hi
  have hle : w ≤ s + i := le_of_ble hge
  have heq : w - 1 = m := eq_of_beq hm
  rw [BitVec.getLsbD_sshiftRight, decide_eq_false (by omega), Bool.not_false, Bool.true_and,
    ite_eq_right (fun h => absurd h (by omega)), BitVec.msb_eq_getLsbD_last, heq]
  exact ha

theorem bv_shiftLeft_const_lo {w s i : Nat} {x : BitVec w}
    (hi : Nat.blt i s = true) :
    false = (x <<< s).getLsbD i := by
  rw [BitVec.getLsbD_shiftLeft, decide_eq_true (lt_of_blt hi)]
  simp

theorem bv_shiftLeft_const_hi {w s i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i w = true) (hge : Nat.ble s i = true)
    (hj : Nat.beq (i - s) j = true) (ha : a = x.getLsbD j) :
    a = (x <<< s).getLsbD i := by
  have hlt : i < w := lt_of_blt hi
  have hle : s ≤ i := le_of_ble hge
  have heq : i - s = j := eq_of_beq hj
  rw [BitVec.getLsbD_shiftLeft, decide_eq_true hlt, decide_eq_false (by omega),
    Bool.not_false, Bool.true_and, Bool.true_and, heq]
  exact ha

theorem bv_shiftRight_const_in {w s i j : Nat} {x : BitVec w} {a : Bool}
    (hj : Nat.beq (s + i) j = true) (ha : a = x.getLsbD j) :
    a = (x >>> s).getLsbD i := by
  rw [BitVec.getLsbD_ushiftRight, eq_of_beq hj]; exact ha

theorem bv_shiftRight_const_out {w s i : Nat} {x : BitVec w}
    (ho : Nat.ble w (s + i) = true) :
    false = (x >>> s).getLsbD i := by
  rw [BitVec.getLsbD_ushiftRight, BitVec.getLsbD_of_ge x (s + i) (le_of_ble ho)]

theorem bv_rotateLeft_bit_lo {w r i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i (r % w) = true) (hj : Nat.beq (w - r % w + i) j = true) (ha : a = x.getLsbD j) :
    a = (x.rotateLeft r).getLsbD i := by
  have hlt : i < r % w := lt_of_blt hi
  rw [BitVec.getLsbD_rotateLeft]; simp only [hlt, ↓reduceIte, eq_of_beq hj]; exact ha

theorem bv_rotateLeft_bit_hi {w r i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i w = true) (hge : Nat.ble (r % w) i = true)
    (hj : Nat.beq (i - r % w) j = true) (ha : a = x.getLsbD j) :
    a = (x.rotateLeft r).getLsbD i := by
  have hle : r % w ≤ i := le_of_ble hge
  rw [BitVec.getLsbD_rotateLeft, ite_eq_right (fun h => absurd h (by omega)),
    decide_eq_true (lt_of_blt hi), Bool.true_and, eq_of_beq hj]
  exact ha

theorem bv_rotateRight_bit_lo {w r i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i (w - r % w) = true) (hj : Nat.beq (r % w + i) j = true) (ha : a = x.getLsbD j) :
    a = (x.rotateRight r).getLsbD i := by
  have hlt : i < w - r % w := lt_of_blt hi
  rw [BitVec.getLsbD_rotateRight]; simp only [hlt, ↓reduceIte, eq_of_beq hj]; exact ha

theorem bv_rotateRight_bit_hi {w r i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i w = true) (hge : Nat.ble (w - r % w) i = true)
    (hj : Nat.beq (i - (w - r % w)) j = true) (ha : a = x.getLsbD j) :
    a = (x.rotateRight r).getLsbD i := by
  have hle : w - r % w ≤ i := le_of_ble hge
  rw [BitVec.getLsbD_rotateRight, ite_eq_right (fun h => absurd h (by omega)),
    decide_eq_true (lt_of_blt hi), Bool.true_and, eq_of_beq hj]
  exact ha

theorem bv_reverse_bit {w i j : Nat} {x : BitVec w} {a : Bool}
    (hi : Nat.blt i w = true) (hj : Nat.beq (w - 1 - i) j = true) (ha : a = x.getLsbD j) :
    a = x.reverse.getLsbD i := by
  have hlt : i < w := lt_of_blt hi
  rw [BitVec.getLsbD_reverse, BitVec.getMsbD, decide_eq_true hlt, Bool.true_and, eq_of_beq hj]
  exact ha

theorem bv_cond_bit {w i : Nat} {c : Bool} {t f : BitVec w} {rc rt rf r : Bool}
    (hc : rc = c) (ht : rt = t.getLsbD i) (hf : rf = f.getLsbD i) (hr : r = cond rc rt rf) :
    r = (cond c t f).getLsbD i := by
  subst hc hr; cases rc <;> assumption

theorem bv_carry_zero {w : Nat} (x y : BitVec w) (c : Bool) :
    c = BitVec.carry 0 x y c :=
  (BitVec.carry_zero).symm

theorem bv_add_bit {w i : Nat} {x y : BitVec w} {a b c p s : Bool}
    (hi : Nat.blt i w = true)
    (ha : a = x.getLsbD i) (hb : b = y.getLsbD i)
    (hc : c = BitVec.carry i x y false)
    (hp : p = (a ^^ b)) (hs : s = (p ^^ c)) :
    s = (x + y).getLsbD i := by
  rw [BitVec.getLsbD_add (lt_of_blt hi), ← ha, ← hb, ← hc, hs, hp]
  cases a <;> cases b <;> cases c <;> rfl

theorem bv_carry_step {w i i' : Nat} {x y : BitVec w} {initC a b c g p pc nc : Bool}
    (hi : Nat.beq (i + 1) i' = true)
    (ha : a = x.getLsbD i) (hb : b = y.getLsbD i)
    (hc : c = BitVec.carry i x y initC)
    (hg : g = (a && b)) (hp : p = (a ^^ b)) (hpc : pc = (p && c)) (hnc : nc = (g || pc)) :
    nc = BitVec.carry i' x y initC := by
  rw [← eq_of_beq hi, BitVec.carry_succ, ← ha, ← hb, ← hc, hnc, hpc, hg, hp]
  cases a <;> cases b <;> cases c <;> rfl

theorem bv_sub_bit {w i : Nat} {x y : BitVec w} {a b nb c p s : Bool}
    (hi : Nat.blt i w = true)
    (ha : a = x.getLsbD i) (hb : b = y.getLsbD i) (hnb : nb = !b)
    (hc : c = BitVec.carry i x (~~~y) true)
    (hp : p = (a ^^ nb)) (hs : s = (p ^^ c)) :
    s = (x - y).getLsbD i := by
  have hlt : i < w := lt_of_blt hi
  have hsub : x - y = x + ~~~y + BitVec.setWidth w (BitVec.ofBool true) := by
    rw [BitVec.sub_eq_add_neg, BitVec.neg_eq_not_add, BitVec.add_assoc]
    congr 1
    apply BitVec.eq_of_toNat_eq
    simp
  rw [hsub, BitVec.getLsbD_add_add_bool hlt, BitVec.getLsbD_not, decide_eq_true hlt,
    Bool.true_and, ← ha, ← hb, ← hc, hs, hp, hnb]
  cases a <;> cases b <;> cases c <;> rfl

theorem bv_ult_carry_step {w i i' : Nat} {x y : BitVec w} {a b c na nb gt lt nlt keep nc : Bool}
    (hi : Nat.blt i w = true) (hi' : Nat.beq (i + 1) i' = true)
    (ha : a = x.getLsbD i) (hb : b = y.getLsbD i)
    (hc : c = BitVec.carry i x (~~~y) true)
    (hna : na = !a) (hnb : nb = !b)
    (hgt : gt = (a && nb)) (hlt : lt = (na && b))
    (hnlt : nlt = !lt) (hkeep : keep = (nlt && c)) (hnc : nc = (gt || keep)) :
    nc = BitVec.carry i' x (~~~y) true := by
  have hltw : i < w := lt_of_blt hi
  rw [← eq_of_beq hi', BitVec.carry_succ, BitVec.getLsbD_not, decide_eq_true hltw,
    Bool.true_and, ← ha, ← hb, ← hc, hnc, hkeep, hnlt, hgt, hlt, hna, hnb]
  cases a <;> cases b <;> cases c <;> rfl

theorem bv_ult_final {w : Nat} {x y : BitVec w} {c r : Bool}
    (hc : c = BitVec.carry w x (~~~y) true) (hr : r = !c) :
    r = x.ult y := by
  rw [BitVec.ult_eq_not_carry, ← hc]; exact hr

def EqBelow {w : Nat} (x y : BitVec w) (k : Nat) : Prop :=
  ∀ i : Nat, i < k → x.getLsbD i = y.getLsbD i

theorem eqBelow_zero {w : Nat} (x y : BitVec w) : (true = true) ↔ EqBelow x y 0 :=
  ⟨fun _ _ h => absurd h (Nat.not_lt_zero _), fun _ => rfl⟩

theorem eqBelow_step {w k k' : Nat} {x y : BitVec w} {acc a b eqb newAcc : Bool}
    (hk : Nat.beq (k + 1) k' = true)
    (hacc : (acc = true) ↔ EqBelow x y k)
    (ha : a = x.getLsbD k) (hb : b = y.getLsbD k)
    (heq : eqb = (a == b)) (hnew : newAcc = (acc && eqb)) :
    (newAcc = true) ↔ EqBelow x y k' := by
  rw [← eq_of_beq hk, hnew, Bool.and_eq_true, hacc, heq, beq_iff_eq, ha, hb]
  constructor
  · rintro ⟨h1, h2⟩ i hi
    rcases Nat.lt_succ_iff_lt_or_eq.mp hi with hlt | rfl
    · exact h1 i hlt
    · exact h2
  · intro h
    exact ⟨fun i hi => h i (Nat.lt_succ_of_lt hi), h k (Nat.lt_succ_self k)⟩

theorem bv_beq_of_eqBelow {w : Nat} {x y : BitVec w} {acc : Bool}
    (h : (acc = true) ↔ EqBelow x y w) :
    acc = (x == y) := by
  cases acc with
  | true =>
    have heq : x = y := BitVec.eq_of_getLsbD_eq (h.mp rfl)
    subst heq; simp
  | false =>
    cases hxy : (x == y) with
    | false => rfl
    | true =>
      have heq : x = y := beq_iff_eq.mp hxy
      subst heq
      have ht : false = true := h.mpr (fun _ _ => rfl)
      contradiction

/-! ### Shift-and-Add Multiplication & Barrel-Shifter Helpers -/

private theorem toNat_mod_pow2_succ {w : Nat} (y : BitVec w) (k : Nat) :
    y.toNat % 2 ^ (k + 1) = y.toNat % 2 ^ k + (if y.getLsbD k then 2 ^ k else 0) := by
  rw [BitVec.getLsbD, Nat.testBit, Nat.shiftRight_eq_div_pow, Nat.and_comm, Nat.and_one_is_mod]
  have h1 : y.toNat % (2 ^ k * 2) = y.toNat % 2 ^ k + 2 ^ k * ((y.toNat / 2 ^ k) % 2) :=
    Nat.mod_mul
  rw [Nat.pow_succ, h1]
  cases hmod : (y.toNat / 2 ^ k) % 2 with
  | zero => simp
  | succ n =>
    have hlt : (y.toNat / 2 ^ k) % 2 < 2 := Nat.mod_lt _ (by omega)
    rw [hmod] at hlt
    have : n = 0 := by omega
    subst this; simp

def mulAcc {w : Nat} (x y : BitVec w) : Nat → BitVec w
  | 0 => 0#w
  | k + 1 => mulAcc x y k + if y.getLsbD k then x <<< k else 0#w

private theorem mulAcc_toNat {w : Nat} (x y : BitVec w) :
    ∀ k, (mulAcc x y k).toNat = (x.toNat * (y.toNat % 2 ^ k)) % 2 ^ w
  | 0 => by simp [mulAcc, Nat.mod_one]
  | k + 1 => by
    have ih := mulAcc_toNat x y k
    simp only [mulAcc, BitVec.toNat_add, ih]
    rw [toNat_mod_pow2_succ, Nat.mul_add]
    cases hy : y.getLsbD k with
    | false => simp
    | true =>
      simp only [↓reduceIte, BitVec.toNat_shiftLeft, Nat.shiftLeft_eq]
      rw [Nat.add_mod_mod, Nat.mod_add_mod]

theorem mulAcc_eq_mul {w : Nat} (x y : BitVec w) : mulAcc x y w = x * y := by
  apply BitVec.eq_of_toNat_eq
  rw [mulAcc_toNat, Nat.mod_eq_of_lt y.isLt, BitVec.toNat_mul]

theorem bv_mulAcc_zero {w i : Nat} (x y : BitVec w) :
    false = (mulAcc x y 0).getLsbD i :=
  (BitVec.getLsbD_zero).symm

theorem bv_mulAcc_step_skip {w k k' i : Nat} {x y : BitVec w} {a : Bool}
    (hk : Nat.beq (k + 1) k' = true)
    (hy : false = y.getLsbD k) (ha : a = (mulAcc x y k).getLsbD i) :
    a = (mulAcc x y k').getLsbD i := by
  rw [← eq_of_beq hk, mulAcc, ← hy]
  simp only [Bool.false_eq_true, ↓reduceIte, BitVec.add_zero]
  exact ha

theorem bv_mulTerm_lo {w k i : Nat} {x y : BitVec w} (hi : Nat.blt i k = true) :
    false = (if y.getLsbD k then x <<< k else 0#w).getLsbD i := by
  cases y.getLsbD k with
  | false => simp
  | true => simp [BitVec.getLsbD_shiftLeft, lt_of_blt hi]

theorem bv_mulTerm_hi {w k i j : Nat} {x y : BitVec w} {ly lx r : Bool}
    (hi : Nat.blt i w = true) (hge : Nat.ble k i = true) (hj : Nat.beq (i - k) j = true)
    (hy : ly = y.getLsbD k) (hx : lx = x.getLsbD j) (hr : r = (ly && lx)) :
    r = (if y.getLsbD k then x <<< k else 0#w).getLsbD i := by
  have hlt : i < w := lt_of_blt hi
  have hle : k ≤ i := le_of_ble hge
  have heq : i - k = j := eq_of_beq hj
  rw [← hy]
  cases ly with
  | false => simp [hr]
  | true =>
    simp only [↓reduceIte, BitVec.getLsbD_shiftLeft, decide_eq_true hlt,
      decide_eq_false (by omega : ¬(i < k)), Bool.not_false, Bool.true_and, heq, ← hx]
    simpa using hr

theorem bv_mulAcc_step_eq {w k k' i : Nat} {x y : BitVec w} {a : Bool}
    (hk : Nat.beq (k + 1) k' = true)
    (ha : a = (mulAcc x y k + if y.getLsbD k then x <<< k else 0#w).getLsbD i) :
    a = (mulAcc x y k').getLsbD i := by
  rw [← eq_of_beq hk, mulAcc]; exact ha

theorem bv_mul_final {w i : Nat} {x y : BitVec w} {a : Bool}
    (ha : a = (mulAcc x y w).getLsbD i) :
    a = (x * y).getLsbD i := by
  rw [← mulAcc_eq_mul]; exact ha

theorem bv_mul_final_comm {w i : Nat} {x y : BitVec w} {a : Bool}
    (ha : a = (mulAcc y x w).getLsbD i) :
    a = (x * y).getLsbD i := by
  rw [BitVec.mul_comm, ← mulAcc_eq_mul]; exact ha

def shlAcc {w m : Nat} (x : BitVec w) (y : BitVec m) : Nat → BitVec w
  | 0 => x
  | k + 1 => if y.getLsbD k then shlAcc x y k <<< (2 ^ k) else shlAcc x y k

private theorem shlAcc_eq {w m : Nat} (x : BitVec w) (y : BitVec m) :
    ∀ k, shlAcc x y k = x <<< (y.toNat % 2 ^ k)
  | 0 => by simp [shlAcc, Nat.mod_one]
  | k + 1 => by
    have ih := shlAcc_eq x y k
    simp only [shlAcc, ih]
    rw [toNat_mod_pow2_succ]
    cases hy : y.getLsbD k with
    | false => simp
    | true =>
      simp only [↓reduceIte]
      apply BitVec.eq_of_getLsbD_eq
      intro i hi
      simp only [BitVec.getLsbD_shiftLeft, decide_eq_true hi, Bool.true_and]
      by_cases h1 : i < 2 ^ k
      · have h2 : i < y.toNat % 2 ^ k + 2 ^ k := by omega
        simp [h1, h2]
      · have hsub : i - 2 ^ k < w := Nat.lt_of_le_of_lt (Nat.sub_le _ _) hi
        simp only [h1, decide_false, Bool.not_false, Bool.true_and, decide_eq_true hsub]
        by_cases h2 : i - 2 ^ k < y.toNat % 2 ^ k
        · have h3 : i < y.toNat % 2 ^ k + 2 ^ k := by omega
          simp [h2, h3]
        · have h3 : ¬(i < y.toNat % 2 ^ k + 2 ^ k) := by omega
          rw [decide_eq_false h2, decide_eq_false h3, Bool.not_false, Bool.true_and,
            Bool.true_and, Nat.sub_sub, Nat.add_comm]

theorem shlAcc_eq_shiftLeft {w m : Nat} (x : BitVec w) (y : BitVec m) :
    shlAcc x y m = x <<< y := by
  rw [shlAcc_eq, Nat.mod_eq_of_lt y.isLt]
  rfl

def ushrAcc {w m : Nat} (x : BitVec w) (y : BitVec m) : Nat → BitVec w
  | 0 => x
  | k + 1 => if y.getLsbD k then ushrAcc x y k >>> (2 ^ k) else ushrAcc x y k

private theorem ushrAcc_eq {w m : Nat} (x : BitVec w) (y : BitVec m) :
    ∀ k, ushrAcc x y k = x >>> (y.toNat % 2 ^ k)
  | 0 => by simp [ushrAcc, Nat.mod_one]
  | k + 1 => by
    have ih := ushrAcc_eq x y k
    simp only [ushrAcc, ih]
    rw [toNat_mod_pow2_succ]
    cases hy : y.getLsbD k with
    | false => simp
    | true =>
      simp only [↓reduceIte]
      apply BitVec.eq_of_getLsbD_eq
      intro i _
      simp [BitVec.getLsbD_ushiftRight, Nat.add_assoc, Nat.add_comm]

theorem ushrAcc_eq_shiftRight {w m : Nat} (x : BitVec w) (y : BitVec m) :
    ushrAcc x y m = x >>> y := by
  rw [ushrAcc_eq, Nat.mod_eq_of_lt y.isLt]
  rfl

theorem bv_shlAcc_zero {w m i : Nat} {x : BitVec w} {y : BitVec m} {a : Bool}
    (ha : a = x.getLsbD i) : a = (shlAcc x y 0).getLsbD i := ha

theorem bv_shlAcc_step_lo {w m k k' i : Nat} {x : BitVec w} {y : BitVec m} {ly la r : Bool}
    (hk : Nat.beq (k + 1) k' = true) (hlo : Nat.blt i (2 ^ k) = true)
    (hy : ly = y.getLsbD k) (ha : la = (shlAcc x y k).getLsbD i)
    (hr : r = cond ly false la) :
    r = (shlAcc x y k').getLsbD i := by
  rw [← eq_of_beq hk, shlAcc, ← hy]
  cases ly with
  | false => simpa [hr] using ha
  | true => simp [hr, BitVec.getLsbD_shiftLeft, lt_of_blt hlo]

theorem bv_shlAcc_step_hi {w m k k' i j : Nat} {x : BitVec w} {y : BitVec m} {ly lt lf r : Bool}
    (hk : Nat.beq (k + 1) k' = true) (hi : Nat.blt i w = true)
    (hge : Nat.ble (2 ^ k) i = true) (hj : Nat.beq (i - 2 ^ k) j = true)
    (hy : ly = y.getLsbD k)
    (ht : lt = (shlAcc x y k).getLsbD j) (hf : lf = (shlAcc x y k).getLsbD i)
    (hr : r = cond ly lt lf) :
    r = (shlAcc x y k').getLsbD i := by
  have hlt : i < w := lt_of_blt hi
  have hle : 2 ^ k ≤ i := le_of_ble hge
  have heq : i - 2 ^ k = j := eq_of_beq hj
  rw [← eq_of_beq hk, shlAcc, ← hy]
  cases ly with
  | false => simpa [hr] using hf
  | true =>
    simp only [↓reduceIte, BitVec.getLsbD_shiftLeft, decide_eq_true hlt,
      decide_eq_false (by omega : ¬(i < 2 ^ k)), Bool.not_false, Bool.true_and, heq]
    simpa [hr] using ht

theorem bv_shl_final {w m i : Nat} {x : BitVec w} {y : BitVec m} {a : Bool}
    (ha : a = (shlAcc x y m).getLsbD i) : a = (x <<< y).getLsbD i := by
  rw [← shlAcc_eq_shiftLeft]; exact ha

theorem bv_ushrAcc_zero {w m i : Nat} {x : BitVec w} {y : BitVec m} {a : Bool}
    (ha : a = x.getLsbD i) : a = (ushrAcc x y 0).getLsbD i := ha

theorem bv_ushrAcc_step_in {w m k k' i j : Nat} {x : BitVec w} {y : BitVec m} {ly lt lf r : Bool}
    (hk : Nat.beq (k + 1) k' = true) (hj : Nat.beq (2 ^ k + i) j = true)
    (hy : ly = y.getLsbD k)
    (ht : lt = (ushrAcc x y k).getLsbD j) (hf : lf = (ushrAcc x y k).getLsbD i)
    (hr : r = cond ly lt lf) :
    r = (ushrAcc x y k').getLsbD i := by
  rw [← eq_of_beq hk, ushrAcc, ← hy]
  cases ly with
  | false => simpa [hr] using hf
  | true =>
    simp only [↓reduceIte, BitVec.getLsbD_ushiftRight, eq_of_beq hj]
    simpa [hr] using ht

theorem bv_ushrAcc_step_out {w m k k' i : Nat} {x : BitVec w} {y : BitVec m} {ly lf r : Bool}
    (hk : Nat.beq (k + 1) k' = true) (ho : Nat.ble w (2 ^ k + i) = true)
    (hy : ly = y.getLsbD k) (hf : lf = (ushrAcc x y k).getLsbD i)
    (hr : r = cond ly false lf) :
    r = (ushrAcc x y k').getLsbD i := by
  rw [← eq_of_beq hk, ushrAcc, ← hy]
  cases ly with
  | false => simpa [hr] using hf
  | true =>
    simp only [↓reduceIte, BitVec.getLsbD_ushiftRight]
    rw [BitVec.getLsbD_of_ge _ _ (le_of_ble ho)]
    simpa using hr

theorem bv_ushr_final {w m i : Nat} {x : BitVec w} {y : BitVec m} {a : Bool}
    (ha : a = (ushrAcc x y m).getLsbD i) : a = (x >>> y).getLsbD i := by
  rw [← ushrAcc_eq_shiftRight]; exact ha

/-! ## 4. General Preprocessing Bridge Lemmas (`.toNat` & Bounded `Fin`) -/

theorem bv_toNat_mod_pow2_eq {w k r : Nat} {x : BitVec w}
    (hk : k ≤ w) (hr : r < 2 ^ k) :
    (x.toNat % 2 ^ k = r) ↔ (x &&& BitVec.ofNat w (2 ^ k - 1)) = BitVec.ofNat w r := by
  have hpow_le : 2 ^ k ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) hk
  have hrw : r < 2 ^ w := Nat.lt_of_lt_of_le hr hpow_le
  have hmask : (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = x.toNat % 2 ^ k := by
    rw [BitVec.toNat_and, BitVec.toNat_ofNat]
    have hlt : 2 ^ k - 1 < 2 ^ w := by
      have : 1 ≤ 2 ^ k := Nat.one_le_pow _ _ (by omega)
      omega
    rw [Nat.mod_eq_of_lt hlt, Nat.and_two_pow_sub_one_eq_mod]
  constructor
  · intro h
    apply BitVec.eq_of_toNat_eq
    rw [hmask, h, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hrw]
  · intro h
    have ht := congrArg BitVec.toNat h
    rw [hmask, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hrw] at ht
    exact ht

theorem bv_toNat_add_of_lt {w : Nat} (x : BitVec w) (c : Nat) (h : x.toNat + c < 2 ^ w) :
    x.toNat + c = (x + BitVec.ofNat w c).toNat := by
  rw [BitVec.toNat_add, BitVec.toNat_ofNat]
  have hc : c < 2 ^ w := by omega
  rw [Nat.mod_eq_of_lt hc, Nat.mod_eq_of_lt h]

theorem bv_toNat_eq_iff {w : Nat} (x y : BitVec w) : x.toNat = y.toNat ↔ x = y :=
  BitVec.toNat_eq.symm

theorem bv_toNat_div_mul_pow2 {w : Nat} (y : BitVec w) (m k : Nat) (hm : m = 2 ^ k) :
    (y.toNat / m) * m = ((y >>> k) <<< k).toNat := by
  subst hm
  rw [BitVec.toNat_shiftLeft, BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow, Nat.shiftLeft_eq]
  have hle : (y.toNat / 2 ^ k) * 2 ^ k ≤ y.toNat := Nat.div_mul_le_self _ _
  have hlt : y.toNat < 2 ^ w := y.isLt
  rw [Nat.mod_eq_of_lt (by omega)]

end ProofLib.BV.KernelSat

/-! ## 5. MetaM Direct Bitblaster, CaDiCaL Runner, Trimmer & CPS Reconstructor -/

namespace ProofLib.BV.KernelSat.Meta

meta section

open Lean Meta Elab Tactic
open Std.Tactic.BVDecide

initialize registerTraceClass `bv_kernel

/-- A literal in our AIG: either a boolean constant or a 1-indexed wire with polarity. -/
inductive Lit where
  | const (b : Bool)
  | wire (id : Nat) (pos : Bool)
  deriving BEq, Hashable, Inhabited, Repr

def Lit.neg : Lit → Lit
  | .const b => .const !b
  | .wire id pos => .wire id !pos

def Lit.toDimacs : Lit → Int
  | .const _ => 0
  | .wire id true => (id : Int)
  | .wire id false => -((id : Int))

def Lit.ordKey : Lit → Nat × Bool
  | .const b => (0, b)
  | .wire id pos => (id, pos)

def Lit.le (a b : Lit) : Bool :=
  let (ai, ap) := a.ordKey
  let (bi, bp) := b.ordKey
  ai < bi || (ai == bi && (!ap || bp))

/-- An AIG node (1-indexed; node `id` corresponds to `nodes[id - 1]`). -/
inductive AigNode where
  | input (expr : Expr)
  | and (lhs rhs : Lit)
  deriving Inhabited

/-- Bitblasted representation of a `BitVec w` expression. -/
structure BvBits where
  width : Nat
  bits : Array Lit
  bitPfs : Array Expr -- `bitPfs[i] : litExpr bits[i] = expr.getLsbD i`
  deriving Inhabited

/-- Bitblasted representation of a `Bool` expression. -/
structure BoolRes where
  lit : Lit
  pf : Expr -- `pf : litExpr lit = expr`
  deriving Inhabited

/-- A shared `have`-bound semantic proof emitted once in the proof term (eliminates quadratic/cubic blowup). -/
structure ProofBind where
  fvarId : FVarId
  type : Expr
  val : Expr
  deriving Inhabited

/-- State of the MetaM direct proof-term AIG bitblaster. -/
structure BitblastState where
  nodes : Array AigNode := #[]
  fvars : Array FVarId := #[]
  proofs : Array ProofBind := #[]
  andCache : Std.HashMap (Lit × Lit) Nat := {}
  atomCache : Std.HashMap Expr Nat := {}
  bvCache : Std.HashMap Expr BvBits := {}
  boolCache : Std.HashMap Expr BoolRes := {}

abbrev BitblastM := StateRefT BitblastState MetaM

private def wireFVar (id : Nat) : BitblastM Expr := do
  let st ← get
  return Expr.fvar st.fvars[id - 1]!

/-- Lean `Expr` (of type `Bool`) representing a `Lit`, using synthetic `FVarId`s for wires. -/
private def litExpr (l : Lit) : BitblastM Expr := do
  match l with
  | .const true => return mkConst ``Bool.true
  | .const false => return mkConst ``Bool.false
  | .wire id true => wireFVar id
  | .wire id false => return mkApp (mkConst ``Bool.not) (← wireFVar id)

private def shareProof (ty val : Expr) : BitblastM Expr := do
  if val.isFVar then return val
  let st ← get
  let id := st.proofs.size
  let fvarId : FVarId := { name := Name.mkNum `_bv_ks_p id }
  set { st with proofs := st.proofs.push { fvarId, type := ty, val } }
  return Expr.fvar fvarId

private def mkEqBoolExpr (lhs rhs : Expr) : Expr :=
  mkApp3 (mkConst ``Eq [1]) (mkConst ``Bool) lhs rhs

private def mkBitEqType (lit : Lit) (wE bvExpr iE : Expr) : BitblastM Expr := do
  return mkEqBoolExpr (← litExpr lit) (mkApp3 (mkConst ``BitVec.getLsbD) wE bvExpr iE)

private def mkCarryEqType (lit : Lit) (wE iE lhsExpr rhsExpr initCarryE : Expr) : BitblastM Expr := do
  return mkEqBoolExpr (← litExpr lit)
    (mkApp5 (mkConst ``BitVec.carry) wE iE lhsExpr rhsExpr initCarryE)

private def allocWire (node : AigNode) : BitblastM Nat := do
  let st ← get
  let id := st.nodes.size + 1
  let fvarId : FVarId := { name := Name.mkNum `_bv_ks_w id }
  set { st with nodes := st.nodes.push node, fvars := st.fvars.push fvarId }
  return id

private def mkBoolRefl (e : Expr) : Expr :=
  mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) e

private def mkInput (e : Expr) : BitblastM (Lit × Expr) := do
  let st ← get
  if let some id := st.atomCache[e]? then
    return (.wire id true, mkBoolRefl (← wireFVar id))
  let id ← allocWire (.input e)
  modify fun s => { s with atomCache := s.atomCache.insert e id }
  let w ← wireFVar id
  return (.wire id true, mkBoolRefl w)

/-- Negate a `Lit`, returning `(l.neg, pf : litExpr l.neg = !litExpr l)`. -/
private def mkNot (l : Lit) : BitblastM (Lit × Expr) := do
  let nl := l.neg
  match l with
  | .const true => return (nl, mkBoolRefl (mkConst ``Bool.false))
  | .const false => return (nl, mkBoolRefl (mkConst ``Bool.true))
  | .wire id true =>
    let w ← wireFVar id
    return (nl, mkBoolRefl (mkApp (mkConst ``Bool.not) w))
  | .wire id false =>
    let w ← wireFVar id
    return (nl, mkApp (mkConst ``ProofLib.BV.KernelSat.not_not_symm) w)

/-- Conjoin two `Lit`s with constant folding + commutative CSE,
    returning `(res, pf : litExpr res = (litExpr a && litExpr b))`. -/
private def mkAnd (a b : Lit) : BitblastM (Lit × Expr) := do
  match a, b with
  | .const false, _ =>
    return (.const false, mkApp (mkConst ``ProofLib.BV.KernelSat.and_false_l) (← litExpr b))
  | _, .const false =>
    return (.const false, mkApp (mkConst ``ProofLib.BV.KernelSat.and_false_r) (← litExpr a))
  | .const true, _ =>
    return (b, mkApp (mkConst ``ProofLib.BV.KernelSat.and_true_l) (← litExpr b))
  | _, .const true =>
    return (a, mkApp (mkConst ``ProofLib.BV.KernelSat.and_true_r) (← litExpr a))
  | .wire ia pa, .wire ib pb =>
    if ia == ib then
      if pa == pb then
        return (a, mkApp (mkConst ``ProofLib.BV.KernelSat.and_self_symm) (← litExpr a))
      else if pa then
        return (.const false, mkApp (mkConst ``ProofLib.BV.KernelSat.and_not_self_l) (← wireFVar ia))
      else
        return (.const false, mkApp (mkConst ``ProofLib.BV.KernelSat.and_not_self_r) (← wireFVar ia))
    let (l1, l2, swapped) := if a.le b then (a, b, false) else (b, a, true)
    let st ← get
    let id ← match st.andCache[(l1, l2)]? with
      | some id => pure id
      | none =>
        let id ← allocWire (.and l1 l2)
        modify fun s => { s with andCache := s.andCache.insert (l1, l2) id }
        pure id
    let w ← wireFVar id
    let rflW := mkBoolRefl w
    if swapped then
      let pf := mkApp4 (mkConst ``ProofLib.BV.KernelSat.and_comm_eq) w (← litExpr a) (← litExpr b) rflW
      return (.wire id true, pf)
    else
      return (.wire id true, rflW)

/-- Disjoin two `Lit`s, returning `(res, pf : litExpr res = (litExpr a || litExpr b))`. -/
private def mkOr (a b : Lit) : BitblastM (Lit × Expr) := do
  match a, b with
  | .const false, _ =>
    return (b, mkApp (mkConst ``ProofLib.BV.KernelSat.or_false_l) (← litExpr b))
  | _, .const false =>
    return (a, mkApp (mkConst ``ProofLib.BV.KernelSat.or_false_r) (← litExpr a))
  | .const true, _ =>
    return (.const true, mkApp (mkConst ``ProofLib.BV.KernelSat.or_true_l) (← litExpr b))
  | _, .const true =>
    return (.const true, mkApp (mkConst ``ProofLib.BV.KernelSat.or_true_r) (← litExpr a))
  | .wire ia pa, .wire ib pb =>
    if ia == ib then
      if pa == pb then
        return (a, mkApp (mkConst ``ProofLib.BV.KernelSat.or_self_symm) (← litExpr a))
      else if pa then
        return (.const true, mkApp (mkConst ``ProofLib.BV.KernelSat.or_not_self_l) (← wireFVar ia))
      else
        return (.const true, mkApp (mkConst ``ProofLib.BV.KernelSat.or_not_self_r) (← wireFVar ia))
    let (na, hna) ← mkNot a
    let (nb, hnb) ← mkNot b
    let (g, hg) ← mkAnd na nb
    let (r, hr) ← mkNot g
    let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.mk_or_gate)
      #[← litExpr a, ← litExpr b, ← litExpr na, ← litExpr nb, ← litExpr g, ← litExpr r,
        hna, hnb, hg, hr]
    return (r, pf)

/-- XOR two `Lit`s, optionally reusing an already-built `g = (a && b)`,
    returning `(res, pf : litExpr res = (litExpr a ^^ litExpr b))`. -/
private def mkXor (a b : Lit) (preG? : Option (Lit × Expr) := none) : BitblastM (Lit × Expr) := do
  match a, b with
  | .const false, _ =>
    return (b, mkApp (mkConst ``ProofLib.BV.KernelSat.xor_false_l) (← litExpr b))
  | _, .const false =>
    return (a, mkApp (mkConst ``ProofLib.BV.KernelSat.xor_false_r) (← litExpr a))
  | .const true, _ =>
    let (nb, hnb) ← mkNot b
    return (nb, mkApp3 (mkConst ``ProofLib.BV.KernelSat.xor_true_l) (← litExpr b) (← litExpr nb) hnb)
  | _, .const true =>
    let (na, hna) ← mkNot a
    return (na, mkApp3 (mkConst ``ProofLib.BV.KernelSat.xor_true_r) (← litExpr a) (← litExpr na) hna)
  | .wire ia pa, .wire ib pb =>
    if ia == ib then
      if pa == pb then
        return (.const false, mkApp (mkConst ``ProofLib.BV.KernelSat.xor_self_symm) (← litExpr a))
      else if pa then
        return (.const true, mkApp (mkConst ``ProofLib.BV.KernelSat.xor_not_self_l) (← wireFVar ia))
      else
        return (.const true, mkApp (mkConst ``ProofLib.BV.KernelSat.xor_not_self_r) (← wireFVar ia))
    let (na, hna) ← mkNot a
    let (nb, hnb) ← mkNot b
    let (g, hg) ← match preG? with
      | some p => pure p
      | none => mkAnd a b
    let (z, hz) ← mkAnd na nb
    let (ng, hng) ← mkNot g
    let (nz, hnz) ← mkNot z
    let (p, hp) ← mkAnd ng nz
    let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.mk_xor_gate)
      #[← litExpr a, ← litExpr b, ← litExpr na, ← litExpr nb,
        ← litExpr g, ← litExpr z, ← litExpr ng, ← litExpr nz, ← litExpr p,
        hna, hnb, hg, hz, hng, hnz, hp]
    return (p, pf)

/-- Bool equality `a == b` using 3 AND gates (with constant/self folding). -/
private def mkBeqBool (a b : Lit) : BitblastM (Lit × Expr) := do
  match a, b with
  | .const true, _ =>
    return (b, mkApp (mkConst ``ProofLib.BV.KernelSat.beq_true_l) (← litExpr b))
  | _, .const true =>
    return (a, mkApp (mkConst ``ProofLib.BV.KernelSat.beq_true_r) (← litExpr a))
  | .const false, _ =>
    let (nb, hnb) ← mkNot b
    return (nb, mkApp3 (mkConst ``ProofLib.BV.KernelSat.beq_false_l) (← litExpr b) (← litExpr nb) hnb)
  | _, .const false =>
    let (na, hna) ← mkNot a
    return (na, mkApp3 (mkConst ``ProofLib.BV.KernelSat.beq_false_r) (← litExpr a) (← litExpr na) hna)
  | .wire ia pa, .wire ib pb =>
    if ia == ib then
      if pa == pb then
        return (.const true, mkApp (mkConst ``ProofLib.BV.KernelSat.beq_self_symm) (← litExpr a))
      else if pa then
        return (.const false, mkApp (mkConst ``ProofLib.BV.KernelSat.beq_not_self_l) (← wireFVar ia))
      else
        return (.const false, mkApp (mkConst ``ProofLib.BV.KernelSat.beq_not_self_r) (← wireFVar ia))
    let (na, hna) ← mkNot a
    let (nb, hnb) ← mkNot b
    let (u, hu) ← mkAnd a nb
    let (v, hv) ← mkAnd na b
    let (nu, hnu) ← mkNot u
    let (nv, hnv) ← mkNot v
    let (r, hr) ← mkAnd nu nv
    let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.mk_beq_gate)
      #[← litExpr a, ← litExpr b, ← litExpr na, ← litExpr nb,
        ← litExpr u, ← litExpr v, ← litExpr nu, ← litExpr nv, ← litExpr r,
        hna, hnb, hu, hv, hnu, hnv, hr]
    return (r, pf)

/-- Mux `cond c t f` (with constant/equal folding). -/
private def mkCondBool (c t f : Lit) : BitblastM (Lit × Expr) := do
  match c with
  | .const true =>
    return (t, mkApp2 (mkConst ``ProofLib.BV.KernelSat.cond_true_l) (← litExpr t) (← litExpr f))
  | .const false =>
    return (f, mkApp2 (mkConst ``ProofLib.BV.KernelSat.cond_false_l) (← litExpr t) (← litExpr f))
  | _ =>
    if t == f then
      return (t, mkApp2 (mkConst ``ProofLib.BV.KernelSat.cond_same_symm) (← litExpr c) (← litExpr t))
    let (nc, hnc) ← mkNot c
    let (u, hu) ← mkAnd c t
    let (v, hv) ← mkAnd nc f
    let (nu, hnu) ← mkNot u
    let (nv, hnv) ← mkNot v
    let (w, hw) ← mkAnd nu nv
    let (r, hr) ← mkNot w
    let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.mk_cond_gate)
      #[← litExpr c, ← litExpr t, ← litExpr f, ← litExpr nc,
        ← litExpr u, ← litExpr v, ← litExpr nu, ← litExpr nv, ← litExpr w, ← litExpr r,
        hnc, hu, hv, hnu, hnv, hw, hr]
    return (r, pf)

private partial def getNatLit? (e : Expr) : MetaM (Option Nat) := do
  if let some n := e.rawNatLit? then
    return some n
  match_expr e with
  | OfNat.ofNat _ n _ =>
    if let some v := n.rawNatLit? then return some v
  | HPow.hPow _ _ _ _ b p =>
    if let (some bv, some pv) := (← getNatLit? b, ← getNatLit? p) then
      if pv ≤ 256 then return some (bv ^ pv)
  | _ => pure ()
  let e' ← whnf e
  if let some n := e'.rawNatLit? then
    return some n
  match_expr e' with
  | OfNat.ofNat _ n _ =>
    if let some v := n.rawNatLit? then return some v
    return none
  | Nat.zero => return some 0
  | Nat.succ k =>
    if let some kv ← getNatLit? k then return some (kv + 1)
    return none
  | _ => return none

private def getBvWidth? (e : Expr) : MetaM (Option Nat) := do
  let ty ← inferType e
  let ty ← whnf ty
  let_expr BitVec wExpr := ty | return none
  getNatLit? wExpr

private def mkRflTrue : Expr :=
  mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) (mkConst ``Bool.true)

private def mkRflBool (b : Bool) : Expr :=
  mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) (mkConst (if b then ``Bool.true else ``Bool.false))

private def mkNatLitExpr (n : Nat) : Expr := mkRawNatLit n

private def mkBitAtom (e : Expr) (w : Nat) : BitblastM BvBits := do
  let wE := mkNatLitExpr w
  let mut bits := Array.mkEmpty w
  let mut pfs := Array.mkEmpty w
  for i in [0:w] do
    let bitExpr := mkApp3 (mkConst ``BitVec.getLsbD) wE e (mkNatLitExpr i)
    let (lit, pf) ← mkInput bitExpr
    bits := bits.push lit
    pfs := pfs.push pf
  return { width := w, bits, bitPfs := pfs }

mutual

/-- Bitblast a fixed-width `BitVec` expression `e` into `w` AIG literals + per-bit semantic proofs. -/
partial def bitblastBV (e : Expr) : BitblastM (Option BvBits) := do
  if let some cached := (← get).bvCache[e]? then
    return some cached
  let some w ← getBvWidth? e | return none
  let res ← bitblastBVCore e w
  let wE := mkNatLitExpr w
  let mut sharedPfs := Array.mkEmpty w
  for i in [0:w] do
    let pf := res.bitPfs[i]!
    -- Skip sharing tiny `Eq.refl` proofs (atom bits); share all compound bit proofs once.
    let spf ←
      if pf.isFVar || pf.isAppOf ``Eq.refl then
        pure pf
      else
        shareProof (← mkBitEqType res.bits[i]! wE e (mkNatLitExpr i)) pf
    sharedPfs := sharedPfs.push spf
  let res := { res with bitPfs := sharedPfs }
  modify fun s => { s with bvCache := s.bvCache.insert e res }
  return some res

partial def bitblastBVCore (e : Expr) (w : Nat) : BitblastM BvBits := do
  let wE := mkNatLitExpr w
  match_expr e with
  | BitVec.ofNat _ cExpr =>
    if let some c ← getNatLit? cExpr then
      let mut bits := Array.mkEmpty w
      let mut pfs := Array.mkEmpty w
      for i in [0:w] do
        let b := c.testBit i
        let iE := mkNatLitExpr i
        let pf :=
          if c == 0 then
            mkApp2 (mkConst ``ProofLib.BV.KernelSat.bv_zero_getLsbD) wE iE
          else
            mkApp5 (mkConst ``ProofLib.BV.KernelSat.bv_ofNat_getLsbD)
              wE cExpr iE (mkConst (if b then ``Bool.true else ``Bool.false)) (mkRflBool b)
        bits := bits.push (.const b)
        pfs := pfs.push pf
      return { width := w, bits, bitPfs := pfs }
    else
      mkBitAtom e w
  | OfNat.ofNat _ cExpr _ =>
    if let some c ← getNatLit? cExpr then
      -- `OfNat.ofNat (BitVec w) c _` is defeq to `BitVec.ofNat w c`.
      let mut bits := Array.mkEmpty w
      let mut pfs := Array.mkEmpty w
      for i in [0:w] do
        let b := c.testBit i
        let iE := mkNatLitExpr i
        let pf :=
          if c == 0 then
            mkApp2 (mkConst ``ProofLib.BV.KernelSat.bv_zero_getLsbD) wE iE
          else
            mkApp5 (mkConst ``ProofLib.BV.KernelSat.bv_ofNat_getLsbD)
              wE cExpr iE (mkConst (if b then ``Bool.true else ``Bool.false)) (mkRflBool b)
        bits := bits.push (.const b)
        pfs := pfs.push pf
      return { width := w, bits, bitPfs := pfs }
    else
      mkBitAtom e w
  | HAnd.hAnd _ _ _ _ lhsExpr rhsExpr =>
    let some lhs ← bitblastBV lhsExpr | return ← mkBitAtom e w
    let some rhs ← bitblastBV rhsExpr | return ← mkBitAtom e w
    if lhs.width != w || rhs.width != w then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let a := lhs.bits[i]!
      let b := rhs.bits[i]!
      let (r, hr) ← mkAnd a b
      let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_and_bit)
        #[wE, mkNatLitExpr i, lhsExpr, rhsExpr,
          ← litExpr a, ← litExpr b, ← litExpr r,
          lhs.bitPfs[i]!, rhs.bitPfs[i]!, hr]
      bits := bits.push r
      pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | HOr.hOr _ _ _ _ lhsExpr rhsExpr =>
    let some lhs ← bitblastBV lhsExpr | return ← mkBitAtom e w
    let some rhs ← bitblastBV rhsExpr | return ← mkBitAtom e w
    if lhs.width != w || rhs.width != w then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let a := lhs.bits[i]!
      let b := rhs.bits[i]!
      let (r, hr) ← mkOr a b
      let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_or_bit)
        #[wE, mkNatLitExpr i, lhsExpr, rhsExpr,
          ← litExpr a, ← litExpr b, ← litExpr r,
          lhs.bitPfs[i]!, rhs.bitPfs[i]!, hr]
      bits := bits.push r
      pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | HXor.hXor _ _ _ _ lhsExpr rhsExpr =>
    let some lhs ← bitblastBV lhsExpr | return ← mkBitAtom e w
    let some rhs ← bitblastBV rhsExpr | return ← mkBitAtom e w
    if lhs.width != w || rhs.width != w then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let a := lhs.bits[i]!
      let b := rhs.bits[i]!
      let (r, hr) ← mkXor a b
      let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_xor_bit)
        #[wE, mkNatLitExpr i, lhsExpr, rhsExpr,
          ← litExpr a, ← litExpr b, ← litExpr r,
          lhs.bitPfs[i]!, rhs.bitPfs[i]!, hr]
      bits := bits.push r
      pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | Complement.complement _ _ innerExpr =>
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    if inner.width != w then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let a := inner.bits[i]!
      let (r, hr) ← mkNot a
      let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_not_bit)
        #[wE, mkNatLitExpr i, innerExpr, ← litExpr a, ← litExpr r,
          mkRflTrue, inner.bitPfs[i]!, hr]
      bits := bits.push r
      pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | HAdd.hAdd _ _ _ _ lhsExpr rhsExpr =>
    let some lhs ← bitblastBV lhsExpr | return ← mkBitAtom e w
    let some rhs ← bitblastBV rhsExpr | return ← mkBitAtom e w
    if lhs.width != w || rhs.width != w then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    let mut carryLit : Lit := .const false
    let mut carryPf : Expr :=
      mkApp4 (mkConst ``ProofLib.BV.KernelSat.bv_carry_zero) wE lhsExpr rhsExpr (mkConst ``Bool.false)
    for i in [0:w] do
      let iE := mkNatLitExpr i
      let a := lhs.bits[i]!
      let b := rhs.bits[i]!
      let needCarry := i + 1 < w
      let (g, hg) ← if needCarry then mkAnd a b else pure (.const false, mkRflTrue)
      let (p, hp) ← mkXor a b (if needCarry then some (g, hg) else none)
      let (pc, hpc) ← if needCarry then mkAnd p carryLit else pure (.const false, mkRflTrue)
      let (s, hs) ← mkXor p carryLit (if needCarry then some (pc, hpc) else none)
      let sumPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_add_bit)
        #[wE, iE, lhsExpr, rhsExpr,
          ← litExpr a, ← litExpr b, ← litExpr carryLit, ← litExpr p, ← litExpr s,
          mkRflTrue, lhs.bitPfs[i]!, rhs.bitPfs[i]!, carryPf, hp, hs]
      bits := bits.push s
      pfs := pfs.push sumPf
      if needCarry then
        let (nc, hnc) ← mkOr g pc
        let iNextE := mkNatLitExpr (i + 1)
        let rawCarryPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_carry_step)
          #[wE, iE, iNextE, lhsExpr, rhsExpr, mkConst ``Bool.false,
            ← litExpr a, ← litExpr b, ← litExpr carryLit,
            ← litExpr g, ← litExpr p, ← litExpr pc, ← litExpr nc,
            mkRflTrue, lhs.bitPfs[i]!, rhs.bitPfs[i]!, carryPf, hg, hp, hpc, hnc]
        carryPf ← shareProof
          (← mkCarryEqType nc wE iNextE lhsExpr rhsExpr (mkConst ``Bool.false)) rawCarryPf
        carryLit := nc
    return { width := w, bits, bitPfs := pfs }
  | HSub.hSub _ _ _ _ lhsExpr rhsExpr =>
    let some lhs ← bitblastBV lhsExpr | return ← mkBitAtom e w
    let some rhs ← bitblastBV rhsExpr | return ← mkBitAtom e w
    if lhs.width != w || rhs.width != w then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    let mut carryLit : Lit := .const true
    let notRhsExpr := mkApp3 (mkConst ``Complement.complement [0])
      (mkApp (mkConst ``BitVec) wE)
      (mkApp (mkConst ``BitVec.instComplement) wE)
      rhsExpr
    let mut carryPf : Expr :=
      mkApp4 (mkConst ``ProofLib.BV.KernelSat.bv_carry_zero) wE lhsExpr notRhsExpr (mkConst ``Bool.true)
    for i in [0:w] do
      let iE := mkNatLitExpr i
      let a := lhs.bits[i]!
      let b := rhs.bits[i]!
      let (nb, hnb) ← mkNot b
      let (p, hp) ← mkXor a nb
      let (s, hs) ← mkXor p carryLit
      let sumPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_sub_bit)
        #[wE, iE, lhsExpr, rhsExpr,
          ← litExpr a, ← litExpr b, ← litExpr nb, ← litExpr carryLit, ← litExpr p, ← litExpr s,
          mkRflTrue, lhs.bitPfs[i]!, rhs.bitPfs[i]!, hnb, carryPf, hp, hs]
      bits := bits.push s
      pfs := pfs.push sumPf
      if i + 1 < w then
        let (na, hna) ← mkNot a
        let (gt, hgt) ← mkAnd a nb
        let (lt, hlt) ← mkAnd na b
        let (nlt, hnlt) ← mkNot lt
        let (keep, hkeep) ← mkAnd nlt carryLit
        let (nc, hnc) ← mkOr gt keep
        let iNextE := mkNatLitExpr (i + 1)
        let rawCarryPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_ult_carry_step)
          #[wE, iE, iNextE, lhsExpr, rhsExpr,
            ← litExpr a, ← litExpr b, ← litExpr carryLit,
            ← litExpr na, ← litExpr nb, ← litExpr gt, ← litExpr lt,
            ← litExpr nlt, ← litExpr keep, ← litExpr nc,
            mkRflTrue, mkRflTrue, lhs.bitPfs[i]!, rhs.bitPfs[i]!, carryPf,
            hna, hnb, hgt, hlt, hnlt, hkeep, hnc]
        carryPf ← shareProof
          (← mkCarryEqType nc wE iNextE lhsExpr notRhsExpr (mkConst ``Bool.true)) rawCarryPf
        carryLit := nc
    return { width := w, bits, bitPfs := pfs }
  | HMul.hMul _ _ _ _ lhsExpr rhsExpr =>
    let some lhs ← bitblastBV lhsExpr | return ← mkBitAtom e w
    let some rhs ← bitblastBV rhsExpr | return ← mkBitAtom e w
    if lhs.width != w || rhs.width != w then return ← mkBitAtom e w
    -- Put whichever operand has fewer non-false bits on the multiplier (`y`) side!
    let countActive (bs : Array Lit) : Nat :=
      bs.foldl (fun acc l => match l with | .const false => acc | _ => acc + 1) 0
    let swapped := countActive lhs.bits < countActive rhs.bits
    let (xBits, yBits, xExpr, yExpr) :=
      if swapped then (rhs, lhs, rhsExpr, lhsExpr) else (lhs, rhs, lhsExpr, rhsExpr)
    let mut accBits : Array Lit := Array.replicate w (.const false)
    let mut accPfs : Array Expr := Array.mkEmpty w
    for i in [0:w] do
      accPfs := accPfs.push
        (mkApp4 (mkConst ``ProofLib.BV.KernelSat.bv_mulAcc_zero) wE (mkNatLitExpr i) xExpr yExpr)
    for k in [0:w] do
      let kE := mkNatLitExpr k
      let kNextE := mkNatLitExpr (k + 1)
      let accKExpr := mkApp4 (mkConst ``ProofLib.BV.KernelSat.mulAcc) wE xExpr yExpr kE
      let accNextExpr := mkApp4 (mkConst ``ProofLib.BV.KernelSat.mulAcc) wE xExpr yExpr kNextE
      let ly := yBits.bits[k]!
      match ly with
      | .const false =>
        let mut nextPfs := Array.mkEmpty w
        for i in [0:w] do
          let iE := mkNatLitExpr i
          let a := accBits[i]!
          let rawPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_mulAcc_step_skip)
            #[wE, kE, kNextE, iE, xExpr, yExpr, ← litExpr a,
              mkRflTrue, yBits.bitPfs[k]!, accPfs[i]!]
          let spf ← shareProof (← mkBitEqType a wE accNextExpr iE) rawPf
          nextPfs := nextPfs.push spf
        accPfs := nextPfs
      | _ =>
        -- Build `termExpr := if y.getLsbD k then x <<< k else 0#w` bits + shared proofs.
        let condProp := mkEqBoolExpr (mkApp3 (mkConst ``BitVec.getLsbD) wE yExpr kE) (mkConst ``Bool.true)
        let condDec := mkApp2 (mkConst ``instDecidableEqBool)
          (mkApp3 (mkConst ``BitVec.getLsbD) wE yExpr kE) (mkConst ``Bool.true)
        let bvTy := mkApp (mkConst ``BitVec) wE
        let shlX := mkApp6 (mkConst ``HShiftLeft.hShiftLeft [0, 0, 0])
          bvTy (mkConst ``Nat) bvTy (mkApp (mkConst ``BitVec.instHShiftLeftNat) wE) xExpr kE
        let zeroBv := mkApp3 (mkConst ``OfNat.ofNat [0]) bvTy (mkNatLitExpr 0)
          (mkApp2 (mkConst ``BitVec.instOfNat) wE (mkNatLitExpr 0))
        let termExpr := mkApp5 (mkConst ``ite [1]) bvTy condProp condDec shlX zeroBv
        let mut termBits := Array.mkEmpty w
        let mut termPfs := Array.mkEmpty w
        for i in [0:w] do
          let iE := mkNatLitExpr i
          if i < k then
            let rawPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_mulTerm_lo)
              #[wE, kE, iE, xExpr, yExpr, mkRflTrue]
            let spf ← shareProof (← mkBitEqType (.const false) wE termExpr iE) rawPf
            termBits := termBits.push (.const false)
            termPfs := termPfs.push spf
          else
            let j := i - k
            let lx := xBits.bits[j]!
            let (r, hr) ← mkAnd ly lx
            let rawPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_mulTerm_hi)
              #[wE, kE, iE, mkNatLitExpr j, xExpr, yExpr,
                ← litExpr ly, ← litExpr lx, ← litExpr r,
                mkRflTrue, mkRflTrue, mkRflTrue, yBits.bitPfs[k]!, xBits.bitPfs[j]!, hr]
            let spf ← shareProof (← mkBitEqType r wE termExpr iE) rawPf
            termBits := termBits.push r
            termPfs := termPfs.push spf
        -- Ripple-carry add `accKExpr + termExpr`.
        let mut nextBits := Array.mkEmpty w
        let mut nextPfs := Array.mkEmpty w
        let mut carryLit : Lit := .const false
        let mut carryPf : Expr :=
          mkApp4 (mkConst ``ProofLib.BV.KernelSat.bv_carry_zero) wE accKExpr termExpr (mkConst ``Bool.false)
        for i in [0:w] do
          let iE := mkNatLitExpr i
          let a := accBits[i]!
          let b := termBits[i]!
          let needCarry := i + 1 < w
          let (g, hg) ← if needCarry then mkAnd a b else pure (.const false, mkRflTrue)
          let (p, hp) ← mkXor a b (if needCarry then some (g, hg) else none)
          let (pc, hpc) ← if needCarry then mkAnd p carryLit else pure (.const false, mkRflTrue)
          let (s, hs) ← mkXor p carryLit (if needCarry then some (pc, hpc) else none)
          let sumPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_add_bit)
            #[wE, iE, accKExpr, termExpr,
              ← litExpr a, ← litExpr b, ← litExpr carryLit, ← litExpr p, ← litExpr s,
              mkRflTrue, accPfs[i]!, termPfs[i]!, carryPf, hp, hs]
          let rawStepPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_mulAcc_step_eq)
            #[wE, kE, kNextE, iE, xExpr, yExpr, ← litExpr s, mkRflTrue, sumPf]
          let spf ← shareProof (← mkBitEqType s wE accNextExpr iE) rawStepPf
          nextBits := nextBits.push s
          nextPfs := nextPfs.push spf
          if needCarry then
            let (nc, hnc) ← mkOr g pc
            let iNextE := mkNatLitExpr (i + 1)
            let rawCarryPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_carry_step)
              #[wE, iE, iNextE, accKExpr, termExpr, mkConst ``Bool.false,
                ← litExpr a, ← litExpr b, ← litExpr carryLit,
                ← litExpr g, ← litExpr p, ← litExpr pc, ← litExpr nc,
                mkRflTrue, accPfs[i]!, termPfs[i]!, carryPf, hg, hp, hpc, hnc]
            carryPf ← shareProof
              (← mkCarryEqType nc wE iNextE accKExpr termExpr (mkConst ``Bool.false)) rawCarryPf
            carryLit := nc
        accBits := nextBits
        accPfs := nextPfs
    let finalConst :=
      if swapped then ``ProofLib.BV.KernelSat.bv_mul_final_comm
      else ``ProofLib.BV.KernelSat.bv_mul_final
    let mut finalPfs := Array.mkEmpty w
    for i in [0:w] do
      let a := accBits[i]!
      let pf := mkApp6 (mkConst finalConst) wE (mkNatLitExpr i) lhsExpr rhsExpr (← litExpr a) accPfs[i]!
      finalPfs := finalPfs.push pf
    return { width := w, bits := accBits, bitPfs := finalPfs }
  | BitVec.extractLsb' _ startExpr lenExpr innerExpr =>
    let some start ← getNatLit? startExpr | return ← mkBitAtom e w
    let some len ← getNatLit? lenExpr | return ← mkBitAtom e w
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    if len != w then return ← mkBitAtom e w
    let inWE := mkNatLitExpr inner.width
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      let j := start + i
      if j < inner.width then
        let a := inner.bits[j]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_extract_bit_in)
          #[inWE, startExpr, lenExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
        bits := bits.push a
        pfs := pfs.push pf
      else
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_extract_bit_out)
          #[inWE, startExpr, lenExpr, iE, innerExpr, mkRflTrue]
        bits := bits.push (.const false)
        pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | HAppend.hAppend _ _ _ _ lhsExpr rhsExpr =>
    let some lhs ← bitblastBV lhsExpr | return ← mkBitAtom e w
    let some rhs ← bitblastBV rhsExpr | return ← mkBitAtom e w
    if lhs.width + rhs.width != w then return ← mkBitAtom e w
    let nE := mkNatLitExpr lhs.width
    let mE := mkNatLitExpr rhs.width
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      if i < rhs.width then
        let a := rhs.bits[i]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_append_bit_lo)
          #[nE, mE, iE, lhsExpr, rhsExpr, ← litExpr a, mkRflTrue, rhs.bitPfs[i]!]
        bits := bits.push a
        pfs := pfs.push pf
      else
        let j := i - rhs.width
        let a := lhs.bits[j]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_append_bit_hi)
          #[nE, mE, iE, mkNatLitExpr j, lhsExpr, rhsExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, lhs.bitPfs[j]!]
        bits := bits.push a
        pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | BitVec.replicate _ nExpr innerExpr =>
    let some n ← getNatLit? nExpr | return ← mkBitAtom e w
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    if inner.width * n != w || inner.width == 0 then return ← mkBitAtom e w
    let inWE := mkNatLitExpr inner.width
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      let j := i % inner.width
      let a := inner.bits[j]!
      let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_replicate_bit)
        #[inWE, nExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
          mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
      bits := bits.push a
      pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | BitVec.setWidth _ mExpr innerExpr =>
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    let inWE := mkNatLitExpr inner.width
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      if i < inner.width then
        let a := inner.bits[i]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_setWidth_bit_in)
          #[inWE, mExpr, iE, innerExpr, ← litExpr a, mkRflTrue, inner.bitPfs[i]!]
        bits := bits.push a
        pfs := pfs.push pf
      else
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_setWidth_bit_out)
          #[inWE, mExpr, iE, innerExpr, mkRflTrue]
        bits := bits.push (.const false)
        pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | BitVec.signExtend _ vExpr innerExpr =>
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    let inWE := mkNatLitExpr inner.width
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      if inner.width == 0 then
        let pf := mkApp3 (mkConst ``ProofLib.BV.KernelSat.bv_signExtend_bit_zero) vExpr iE innerExpr
        bits := bits.push (.const false)
        pfs := pfs.push pf
      else if i < inner.width then
        let a := inner.bits[i]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_signExtend_bit_in)
          #[inWE, vExpr, iE, innerExpr, ← litExpr a, mkRflTrue, mkRflTrue, inner.bitPfs[i]!]
        bits := bits.push a
        pfs := pfs.push pf
      else
        let m := inner.width - 1
        let a := inner.bits[m]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_signExtend_bit_msb)
          #[inWE, vExpr, iE, mkNatLitExpr m, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, mkRflTrue, mkRflTrue, inner.bitPfs[m]!]
        bits := bits.push a
        pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | BitVec.sshiftRight _ innerExpr sExpr =>
    let some s ← getNatLit? sExpr | return ← mkBitAtom e w
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    if inner.width != w || w == 0 then return ← mkBitAtom e w
    let m := w - 1
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      let j := s + i
      if j < w then
        let a := inner.bits[j]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_sshiftRight_bit_in)
          #[wE, sExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
        bits := bits.push a
        pfs := pfs.push pf
      else
        let a := inner.bits[m]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_sshiftRight_bit_msb)
          #[wE, sExpr, iE, mkNatLitExpr m, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, mkRflTrue, inner.bitPfs[m]!]
        bits := bits.push a
        pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | HShiftLeft.hShiftLeft _ β _ _ innerExpr sExpr =>
    match_expr β with
    | Nat =>
      let some s ← getNatLit? sExpr | return ← mkBitAtom e w
      let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
      if inner.width != w then return ← mkBitAtom e w
      let mut bits := Array.mkEmpty w
      let mut pfs := Array.mkEmpty w
      for i in [0:w] do
        let iE := mkNatLitExpr i
        if i < s then
          let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_shiftLeft_const_lo)
            #[wE, sExpr, iE, innerExpr, mkRflTrue]
          bits := bits.push (.const false)
          pfs := pfs.push pf
        else
          let j := i - s
          let a := inner.bits[j]!
          let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_shiftLeft_const_hi)
            #[wE, sExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
              mkRflTrue, mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
          bits := bits.push a
          pfs := pfs.push pf
      return { width := w, bits, bitPfs := pfs }
    | BitVec mExpr =>
      let some m ← getNatLit? mExpr | return ← mkBitAtom e w
      let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
      let some dist ← bitblastBV sExpr | return ← mkBitAtom e w
      if inner.width != w || dist.width != m then return ← mkBitAtom e w
      let mut accBits := inner.bits
      let mut accPfs := Array.mkEmpty w
      for i in [0:w] do
        let a := accBits[i]!
        accPfs := accPfs.push
          (mkApp7 (mkConst ``ProofLib.BV.KernelSat.bv_shlAcc_zero)
            wE mExpr (mkNatLitExpr i) innerExpr sExpr (← litExpr a) inner.bitPfs[i]!)
      for k in [0:m] do
        let kE := mkNatLitExpr k
        let kNextE := mkNatLitExpr (k + 1)
        let accNextExpr := mkApp5 (mkConst ``ProofLib.BV.KernelSat.shlAcc) wE mExpr innerExpr sExpr kNextE
        let ly := dist.bits[k]!
        let shiftAmt := if k < 64 then 1 <<< k else w
        let mut nextBits := Array.mkEmpty w
        let mut nextPfs := Array.mkEmpty w
        for i in [0:w] do
          let iE := mkNatLitExpr i
          let lf := accBits[i]!
          if i < shiftAmt then
            let (r, hr) ← mkCondBool ly (.const false) lf
            let rawPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_shlAcc_step_lo)
              #[wE, mExpr, kE, kNextE, iE, innerExpr, sExpr,
                ← litExpr ly, ← litExpr lf, ← litExpr r,
                mkRflTrue, mkRflTrue, dist.bitPfs[k]!, accPfs[i]!, hr]
            let spf ← shareProof (← mkBitEqType r wE accNextExpr iE) rawPf
            nextBits := nextBits.push r
            nextPfs := nextPfs.push spf
          else
            let j := i - shiftAmt
            let lt := accBits[j]!
            let (r, hr) ← mkCondBool ly lt lf
            let rawPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_shlAcc_step_hi)
              #[wE, mExpr, kE, kNextE, iE, mkNatLitExpr j, innerExpr, sExpr,
                ← litExpr ly, ← litExpr lt, ← litExpr lf, ← litExpr r,
                mkRflTrue, mkRflTrue, mkRflTrue, mkRflTrue,
                dist.bitPfs[k]!, accPfs[j]!, accPfs[i]!, hr]
            let spf ← shareProof (← mkBitEqType r wE accNextExpr iE) rawPf
            nextBits := nextBits.push r
            nextPfs := nextPfs.push spf
        accBits := nextBits
        accPfs := nextPfs
      let mut finalPfs := Array.mkEmpty w
      for i in [0:w] do
        let a := accBits[i]!
        finalPfs := finalPfs.push
          (mkApp7 (mkConst ``ProofLib.BV.KernelSat.bv_shl_final)
            wE mExpr (mkNatLitExpr i) innerExpr sExpr (← litExpr a) accPfs[i]!)
      return { width := w, bits := accBits, bitPfs := finalPfs }
    | _ => return ← mkBitAtom e w
  | HShiftRight.hShiftRight _ β _ _ innerExpr sExpr =>
    match_expr β with
    | Nat =>
      let some s ← getNatLit? sExpr | return ← mkBitAtom e w
      let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
      if inner.width != w then return ← mkBitAtom e w
      let mut bits := Array.mkEmpty w
      let mut pfs := Array.mkEmpty w
      for i in [0:w] do
        let iE := mkNatLitExpr i
        let j := s + i
        if j < w then
          let a := inner.bits[j]!
          let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_shiftRight_const_in)
            #[wE, sExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a, mkRflTrue, inner.bitPfs[j]!]
          bits := bits.push a
          pfs := pfs.push pf
        else
          let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_shiftRight_const_out)
            #[wE, sExpr, iE, innerExpr, mkRflTrue]
          bits := bits.push (.const false)
          pfs := pfs.push pf
      return { width := w, bits, bitPfs := pfs }
    | BitVec mExpr =>
      let some m ← getNatLit? mExpr | return ← mkBitAtom e w
      let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
      let some dist ← bitblastBV sExpr | return ← mkBitAtom e w
      if inner.width != w || dist.width != m then return ← mkBitAtom e w
      let mut accBits := inner.bits
      let mut accPfs := Array.mkEmpty w
      for i in [0:w] do
        let a := accBits[i]!
        accPfs := accPfs.push
          (mkApp7 (mkConst ``ProofLib.BV.KernelSat.bv_ushrAcc_zero)
            wE mExpr (mkNatLitExpr i) innerExpr sExpr (← litExpr a) inner.bitPfs[i]!)
      for k in [0:m] do
        let kE := mkNatLitExpr k
        let kNextE := mkNatLitExpr (k + 1)
        let accNextExpr := mkApp5 (mkConst ``ProofLib.BV.KernelSat.ushrAcc) wE mExpr innerExpr sExpr kNextE
        let ly := dist.bits[k]!
        let shiftAmt := if k < 64 then 1 <<< k else w
        let mut nextBits := Array.mkEmpty w
        let mut nextPfs := Array.mkEmpty w
        for i in [0:w] do
          let iE := mkNatLitExpr i
          let lf := accBits[i]!
          let j := shiftAmt + i
          if j < w then
            let lt := accBits[j]!
            let (r, hr) ← mkCondBool ly lt lf
            let rawPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_ushrAcc_step_in)
              #[wE, mExpr, kE, kNextE, iE, mkNatLitExpr j, innerExpr, sExpr,
                ← litExpr ly, ← litExpr lt, ← litExpr lf, ← litExpr r,
                mkRflTrue, mkRflTrue, dist.bitPfs[k]!, accPfs[j]!, accPfs[i]!, hr]
            let spf ← shareProof (← mkBitEqType r wE accNextExpr iE) rawPf
            nextBits := nextBits.push r
            nextPfs := nextPfs.push spf
          else
            let (r, hr) ← mkCondBool ly (.const false) lf
            let rawPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_ushrAcc_step_out)
              #[wE, mExpr, kE, kNextE, iE, innerExpr, sExpr,
                ← litExpr ly, ← litExpr lf, ← litExpr r,
                mkRflTrue, mkRflTrue, dist.bitPfs[k]!, accPfs[i]!, hr]
            let spf ← shareProof (← mkBitEqType r wE accNextExpr iE) rawPf
            nextBits := nextBits.push r
            nextPfs := nextPfs.push spf
        accBits := nextBits
        accPfs := nextPfs
      let mut finalPfs := Array.mkEmpty w
      for i in [0:w] do
        let a := accBits[i]!
        finalPfs := finalPfs.push
          (mkApp7 (mkConst ``ProofLib.BV.KernelSat.bv_ushr_final)
            wE mExpr (mkNatLitExpr i) innerExpr sExpr (← litExpr a) accPfs[i]!)
      return { width := w, bits := accBits, bitPfs := finalPfs }
    | _ => return ← mkBitAtom e w
  | BitVec.rotateLeft _ innerExpr rExpr =>
    let some r ← getNatLit? rExpr | return ← mkBitAtom e w
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    if inner.width != w || w == 0 then return ← mkBitAtom e w
    let rw := r % w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      if i < rw then
        let j := w - rw + i
        let a := inner.bits[j]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_rotateLeft_bit_lo)
          #[wE, rExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
        bits := bits.push a
        pfs := pfs.push pf
      else
        let j := i - rw
        let a := inner.bits[j]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_rotateLeft_bit_hi)
          #[wE, rExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
        bits := bits.push a
        pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | BitVec.rotateRight _ innerExpr rExpr =>
    let some r ← getNatLit? rExpr | return ← mkBitAtom e w
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    if inner.width != w || w == 0 then return ← mkBitAtom e w
    let rw := r % w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      if i < w - rw then
        let j := rw + i
        let a := inner.bits[j]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_rotateRight_bit_lo)
          #[wE, rExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
        bits := bits.push a
        pfs := pfs.push pf
      else
        let j := i - (w - rw)
        let a := inner.bits[j]!
        let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_rotateRight_bit_hi)
          #[wE, rExpr, iE, mkNatLitExpr j, innerExpr, ← litExpr a,
            mkRflTrue, mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
        bits := bits.push a
        pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | BitVec.reverse _ innerExpr =>
    let some inner ← bitblastBV innerExpr | return ← mkBitAtom e w
    if inner.width != w || w == 0 then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let iE := mkNatLitExpr i
      let j := w - 1 - i
      let a := inner.bits[j]!
      let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_reverse_bit)
        #[wE, iE, mkNatLitExpr j, innerExpr, ← litExpr a, mkRflTrue, mkRflTrue, inner.bitPfs[j]!]
      bits := bits.push a
      pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | cond _ cExpr tExpr fExpr =>
    let cRes ← bitblastBool cExpr
    let some tBits ← bitblastBV tExpr | return ← mkBitAtom e w
    let some fBits ← bitblastBV fExpr | return ← mkBitAtom e w
    if tBits.width != w || fBits.width != w then return ← mkBitAtom e w
    let mut bits := Array.mkEmpty w
    let mut pfs := Array.mkEmpty w
    for i in [0:w] do
      let rt := tBits.bits[i]!
      let rf := fBits.bits[i]!
      let (r, hr) ← mkCondBool cRes.lit rt rf
      let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_cond_bit)
        #[wE, mkNatLitExpr i, cExpr, tExpr, fExpr,
          ← litExpr cRes.lit, ← litExpr rt, ← litExpr rf, ← litExpr r,
          cRes.pf, tBits.bitPfs[i]!, fBits.bitPfs[i]!, hr]
      bits := bits.push r
      pfs := pfs.push pf
    return { width := w, bits, bitPfs := pfs }
  | _ =>
    mkBitAtom e w

/-- Bitblast a `Bool` expression `e` into an AIG `Lit` + semantic proof `litExpr lit = e`. -/
partial def bitblastBool (e : Expr) : BitblastM BoolRes := do
  if let some cached := (← get).boolCache[e]? then
    return cached
  let res ← bitblastBoolCore e
  let spf ←
    if res.pf.isFVar || res.pf.isAppOf ``Eq.refl then
      pure res.pf
    else
      shareProof (mkEqBoolExpr (← litExpr res.lit) e) res.pf
  let res := { res with pf := spf }
  modify fun s => { s with boolCache := s.boolCache.insert e res }
  return res

partial def bitblastBoolCore (e : Expr) : BitblastM BoolRes := do
  match_expr e with
  | Bool.true =>
    return { lit := .const true, pf := mkBoolRefl (mkConst ``Bool.true) }
  | Bool.false =>
    return { lit := .const false, pf := mkBoolRefl (mkConst ``Bool.false) }
  | Bool.not subExpr =>
    let sub ← bitblastBool subExpr
    let (r, hr) ← mkNot sub.lit
    let pf := mkApp5 (mkConst ``ProofLib.BV.KernelSat.link_not)
      (← litExpr sub.lit) subExpr (← litExpr r) sub.pf hr
    return { lit := r, pf }
  | Bool.and lhsExpr rhsExpr =>
    let lhs ← bitblastBool lhsExpr
    let rhs ← bitblastBool rhsExpr
    let (r, hr) ← mkAnd lhs.lit rhs.lit
    let pf := mkApp8 (mkConst ``ProofLib.BV.KernelSat.link_and)
      (← litExpr lhs.lit) (← litExpr rhs.lit) lhsExpr rhsExpr (← litExpr r)
      lhs.pf rhs.pf hr
    return { lit := r, pf }
  | Bool.or lhsExpr rhsExpr =>
    let lhs ← bitblastBool lhsExpr
    let rhs ← bitblastBool rhsExpr
    let (r, hr) ← mkOr lhs.lit rhs.lit
    let pf := mkApp8 (mkConst ``ProofLib.BV.KernelSat.link_or)
      (← litExpr lhs.lit) (← litExpr rhs.lit) lhsExpr rhsExpr (← litExpr r)
      lhs.pf rhs.pf hr
    return { lit := r, pf }
  | Bool.xor lhsExpr rhsExpr =>
    let lhs ← bitblastBool lhsExpr
    let rhs ← bitblastBool rhsExpr
    let (r, hr) ← mkXor lhs.lit rhs.lit
    let pf := mkApp8 (mkConst ``ProofLib.BV.KernelSat.link_xor)
      (← litExpr lhs.lit) (← litExpr rhs.lit) lhsExpr rhsExpr (← litExpr r)
      lhs.pf rhs.pf hr
    return { lit := r, pf }
  | cond _ cExpr tExpr fExpr =>
    let c ← bitblastBool cExpr
    let t ← bitblastBool tExpr
    let f ← bitblastBool fExpr
    let (r, hr) ← mkCondBool c.lit t.lit f.lit
    let pf := mkAppN (mkConst ``ProofLib.BV.KernelSat.link_cond_bool)
      #[← litExpr c.lit, ← litExpr t.lit, ← litExpr f.lit,
        cExpr, tExpr, fExpr, ← litExpr r,
        c.pf, t.pf, f.pf, hr]
    return { lit := r, pf }
  | BEq.beq α _ lhsExpr rhsExpr =>
    match_expr α with
    | Bool =>
      let lhs ← bitblastBool lhsExpr
      let rhs ← bitblastBool rhsExpr
      let (r, hr) ← mkBeqBool lhs.lit rhs.lit
      let pf := mkApp8 (mkConst ``ProofLib.BV.KernelSat.link_beq_bool)
        (← litExpr lhs.lit) (← litExpr rhs.lit) lhsExpr rhsExpr (← litExpr r)
        lhs.pf rhs.pf hr
      return { lit := r, pf }
    | BitVec wExpr =>
      let some w ← getNatLit? wExpr | return ← mkBoolAtom e
      let some lhs ← bitblastBV lhsExpr | return ← mkBoolAtom e
      let some rhs ← bitblastBV rhsExpr | return ← mkBoolAtom e
      if lhs.width != w || rhs.width != w then return ← mkBoolAtom e
      let mut acc : Lit := .const true
      let mut accPf : Expr :=
        mkApp3 (mkConst ``ProofLib.BV.KernelSat.eqBelow_zero) wExpr lhsExpr rhsExpr
      for i in [0:w] do
        let a := lhs.bits[i]!
        let b := rhs.bits[i]!
        let (eqb, heq) ← mkBeqBool a b
        let (newAcc, hnew) ← mkAnd acc eqb
        let iNextE := mkNatLitExpr (i + 1)
        let rawAccPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.eqBelow_step)
          #[wExpr, mkNatLitExpr i, iNextE, lhsExpr, rhsExpr,
            ← litExpr acc, ← litExpr a, ← litExpr b, ← litExpr eqb, ← litExpr newAcc,
            mkRflTrue, accPf, lhs.bitPfs[i]!, rhs.bitPfs[i]!, heq, hnew]
        let accTy := mkApp2 (mkConst ``Iff)
          (mkEqBoolExpr (← litExpr newAcc) (mkConst ``Bool.true))
          (mkApp4 (mkConst ``ProofLib.BV.KernelSat.EqBelow) wExpr lhsExpr rhsExpr iNextE)
        accPf ← shareProof accTy rawAccPf
        acc := newAcc
      let pf := mkApp5 (mkConst ``ProofLib.BV.KernelSat.bv_beq_of_eqBelow)
        wExpr lhsExpr rhsExpr (← litExpr acc) accPf
      return { lit := acc, pf }
    | _ => mkBoolAtom e
  | BitVec.ult wExpr lhsExpr rhsExpr =>
    let some w ← getNatLit? wExpr | return ← mkBoolAtom e
    let some lhs ← bitblastBV lhsExpr | return ← mkBoolAtom e
    let some rhs ← bitblastBV rhsExpr | return ← mkBoolAtom e
    if lhs.width != w || rhs.width != w then return ← mkBoolAtom e
    let notRhsExpr := mkApp3 (mkConst ``Complement.complement [0])
      (mkApp (mkConst ``BitVec) wExpr)
      (mkApp (mkConst ``BitVec.instComplement) wExpr)
      rhsExpr
    let mut carryLit : Lit := .const true
    let mut carryPf : Expr :=
      mkApp4 (mkConst ``ProofLib.BV.KernelSat.bv_carry_zero) wExpr lhsExpr notRhsExpr (mkConst ``Bool.true)
    for i in [0:w] do
      let a := lhs.bits[i]!
      let b := rhs.bits[i]!
      let (na, hna) ← mkNot a
      let (nb, hnb) ← mkNot b
      let (gt, hgt) ← mkAnd a nb
      let (lt, hlt) ← mkAnd na b
      let (nlt, hnlt) ← mkNot lt
      let (keep, hkeep) ← mkAnd nlt carryLit
      let (nc, hnc) ← mkOr gt keep
      let iNextE := mkNatLitExpr (i + 1)
      let rawCarryPf := mkAppN (mkConst ``ProofLib.BV.KernelSat.bv_ult_carry_step)
        #[wExpr, mkNatLitExpr i, iNextE, lhsExpr, rhsExpr,
          ← litExpr a, ← litExpr b, ← litExpr carryLit,
          ← litExpr na, ← litExpr nb, ← litExpr gt, ← litExpr lt,
          ← litExpr nlt, ← litExpr keep, ← litExpr nc,
          mkRflTrue, mkRflTrue, lhs.bitPfs[i]!, rhs.bitPfs[i]!, carryPf,
          hna, hnb, hgt, hlt, hnlt, hkeep, hnc]
      carryPf ← shareProof
        (← mkCarryEqType nc wExpr iNextE lhsExpr notRhsExpr (mkConst ``Bool.true)) rawCarryPf
      carryLit := nc
    let (r, hr) ← mkNot carryLit
    let pf := mkApp7 (mkConst ``ProofLib.BV.KernelSat.bv_ult_final)
      wExpr lhsExpr rhsExpr (← litExpr carryLit) (← litExpr r) carryPf hr
    return { lit := r, pf }
  | BitVec.getLsbD wExpr subExpr idxExpr =>
    let some w ← getNatLit? wExpr | return ← mkBoolAtom e
    let some idx ← getNatLit? idxExpr | return ← mkBoolAtom e
    let some sub ← bitblastBV subExpr | return ← mkBoolAtom e
    if sub.width != w then return ← mkBoolAtom e
    if idx < w then
      return { lit := sub.bits[idx]!, pf := sub.bitPfs[idx]! }
    else
      let pf := mkApp4 (mkConst ``ProofLib.BV.KernelSat.bv_getLsbD_ge)
        wExpr idxExpr subExpr mkRflTrue
      return { lit := .const false, pf }
  | _ => mkBoolAtom e

partial def mkBoolAtom (e : Expr) : BitblastM BoolRes := do
  let (lit, pf) ← mkInput e
  return { lit, pf }

end

/-! ### CNF Generation, CaDiCaL Execution, & Backward Trimming -/

/-- Provenance of each 1-indexed original CNF clause. -/
inductive OrigClauseKind where
  | tseitin (gateId : Nat) (clauseIdx : Nat) -- clauseIdx ∈ {0, 1, 2}
  | hypUnit (hypIdx : Nat)
  deriving Inhabited

structure OrigClause where
  lits : Array Int
  kind : OrigClauseKind
  deriving Inhabited

structure HypInfo where
  boolExpr : Expr
  hypProof : Expr -- proof of `boolExpr = true`
  lit : Lit
  linkPf : Expr   -- proof of `litExpr lit = boolExpr` (with synthetic wire FVars)
  deriving Inhabited

/-- Build Tseitin clauses for all AIG AND gates plus unit clauses for all hypotheses. -/
private def buildCnf (nodes : Array AigNode) (hyps : Array HypInfo) :
    Array OrigClause := Id.run do
  let mut clauses : Array OrigClause := #[]
  for idx in [0:nodes.size] do
    let w := idx + 1
    let wPos : Int := (w : Int)
    let wNeg : Int := -wPos
    match nodes[idx]! with
    | .input _ => pure ()
    | .and l1 l2 =>
      let i1 := l1.toDimacs
      let i2 := l2.toDimacs
      -- Clause 0: [-w, l1]
      clauses := clauses.push { lits := #[wNeg, i1], kind := .tseitin w 0 }
      -- Clause 1: [-w, l2]
      clauses := clauses.push { lits := #[wNeg, i2], kind := .tseitin w 1 }
      -- Clause 2: [+w, -l1, -l2]
      clauses := clauses.push { lits := #[wPos, -i1, -i2], kind := .tseitin w 2 }
  for hIdx in [0:hyps.size] do
    let h := hyps[hIdx]!
    match h.lit with
    | .const true => pure ()
    | .const false => pure () -- handled before SAT call
    | .wire _ _ =>
      clauses := clauses.push { lits := #[h.lit.toDimacs], kind := .hypUnit hIdx }
  return clauses

private def serializeDimacs (numVars : Nat) (clauses : Array OrigClause) : String := Id.run do
  let mut out := s!"p cnf {numVars} {clauses.size}\n"
  for c in clauses do
    for l in c.lits do
      out := out ++ s!"{l} "
    out := out ++ "0\n"
  return out

initialize cadicalPathCache : IO.Ref (Option System.FilePath) ← IO.mkRef none

private def findCadical : CoreM System.FilePath := do
  if let some p ← cadicalPathCache.get then
    return p
  -- Fast path: `cadical` lives next to the running `lean` binary (0ms, no subprocess!).
  let app ← IO.appPath
  if let some binDir := app.parent then
    let candidate := binDir / "cadical"
    if ← candidate.pathExists then
      cadicalPathCache.set (some candidate)
      return candidate
  let sysroot ← Lean.findSysroot
  let bundled := sysroot / "bin" / "cadical"
  let chosen := if ← bundled.pathExists then bundled else System.FilePath.mk "cadical"
  cadicalPathCache.set (some chosen)
  return chosen

private def runCadical (cnfText : String) (plainMode : Bool) :
    CoreM (Except String (Array LRAT.IntAction)) := do
  let cadical ← findCadical
  let tmpDir := System.FilePath.mk ".lake" / "bv_kernel_tmp"
  IO.FS.createDirAll tmpDir
  let pid ← IO.Process.getPID
  let nanos ← IO.monoNanosNow
  let stem := s!"ks_{pid}_{nanos}"
  let cnfPath := tmpDir / s!"{stem}.cnf"
  let lratPath := tmpDir / s!"{stem}.lrat"
  try
    IO.FS.writeFile cnfPath cnfText
    let mut args := #[
      cnfPath.toString,
      lratPath.toString,
      "--lrat",
      "--binary=true",
      "--quiet",
      "--shrink=0",
      "--unsat",
      "--block=false",
      "--cover=false",
      "--condition=false"
    ]
    if plainMode then
      args := args.push "--plain"
    let out ← IO.Process.output { cmd := cadical.toString, args }
    if out.stdout.startsWith "s UNSATISFIABLE" then
      let proofBytes ← IO.FS.readBinFile lratPath
      match LRAT.parseLRATProof proofBytes with
      | .ok actions => return .ok actions
      | .error err => throwError "bv_kernel: failed to parse LRAT proof: {err}"
    else if out.stdout.startsWith "s SATISFIABLE" then
      return .error "SAT"
    else
      throwError "bv_kernel: cadical failed (exit {out.exitCode}):\nstdout: {out.stdout}\nstderr: {out.stderr}"
  finally
    try IO.FS.removeFile cnfPath catch _ => pure ()
    try IO.FS.removeFile lratPath catch _ => pure ()

/-- Backward-trim an LRAT proof from the final `.addEmpty` step.
    Returns `(usedOrigIdsSorted, trimmedRupStepsInOrder, hasRat)`. -/
private def trimLratProof (numOrigClauses : Nat) (actions : Array LRAT.IntAction) :
    Except String (Array Nat × Array LRAT.IntAction × Bool) := do
  let mut stepMap : Std.HashMap Nat LRAT.IntAction := {}
  let mut emptyId? : Option Nat := none
  for a in actions do
    match a with
    | .addEmpty id _ =>
      stepMap := stepMap.insert id a
      emptyId? := some id
    | .addRup id _ _ =>
      stepMap := stepMap.insert id a
    | .addRat id _ _ _ _ =>
      stepMap := stepMap.insert id a
    | .del _ => pure ()
  let some emptyId := emptyId?
    | throw "LRAT proof does not contain an empty clause derivation"
  let mut visited : Std.HashSet Nat := {}
  let mut worklist : Array Nat := #[emptyId]
  let mut usedOrig : Std.HashSet Nat := {}
  let mut usedSteps : Array Nat := #[]
  let mut hasRat : Bool := false
  while !worklist.isEmpty do
    let id := worklist.back!
    worklist := worklist.pop
    if visited.contains id then continue
    visited := visited.insert id
    if id ≤ numOrigClauses then
      usedOrig := usedOrig.insert id
    else
      match stepMap[id]? with
      | none => throw s!"LRAT hint references missing clause id {id}"
      | some step =>
        usedSteps := usedSteps.push id
        match step with
        | .addEmpty _ hints =>
          for h in hints do
            if !visited.contains h then worklist := worklist.push h
        | .addRup _ _ hints =>
          for h in hints do
            if !visited.contains h then worklist := worklist.push h
        | .addRat _ _ _ _ _ =>
          hasRat := true
        | .del _ => pure ()
  let usedOrigArr := usedOrig.toArray.qsort (· < ·)
  let usedStepIds := usedSteps.qsort (· < ·)
  let trimmedSteps := usedStepIds.filterMap (stepMap[·]?)
  return (usedOrigArr, trimmedSteps, hasRat)

/-! ### Direct CPS Proof-Term Emission (`0` `Kernel.whnf`, `O(|proof|)` de Bruijn construction) -/

/-- Collect synthetic wire IDs and newly discovered shared proof IDs referenced in `e`. -/
private def collectExprDeps (wireFVarToId : Std.HashMap FVarId Nat)
    (pfFVarToId : Std.HashMap FVarId Nat) (e : Expr)
    (wires : Std.HashSet Nat) (pfs : Std.HashSet Nat) (pfWork : Array Nat) :
    Std.HashSet Nat × Std.HashSet Nat × Array Nat := Id.run do
  let mut wires := wires
  let mut pfs := pfs
  let mut pfWork := pfWork
  let mut stack : Array Expr := #[e]
  let mut seen : Std.HashSet Expr := {}
  while !stack.isEmpty do
    let cur := stack.back!
    stack := stack.pop
    if !cur.hasFVar then continue
    if seen.contains cur then continue
    seen := seen.insert cur
    match cur with
    | .fvar fv =>
      if let some id := wireFVarToId[fv]? then
        wires := wires.insert id
      else if let some pid := pfFVarToId[fv]? then
        if !pfs.contains pid then
          pfs := pfs.insert pid
          pfWork := pfWork.push pid
    | .app f a =>
      stack := stack.push f
      stack := stack.push a
    | .lam _ t b _ =>
      stack := stack.push t
      stack := stack.push b
    | .forallE _ t b _ =>
      stack := stack.push t
      stack := stack.push b
    | .letE _ t v b _ =>
      stack := stack.push t
      stack := stack.push v
      stack := stack.push b
    | .mdata _ b =>
      stack := stack.push b
    | .proj _ _ b =>
      stack := stack.push b
    | _ => pure ()
  return (wires, pfs, pfWork)

/-- Close wire and shared-proof dependency sets transitively in O(|cone|) time. -/
private def closeDeps (nodes : Array AigNode) (proofs : Array ProofBind)
    (wireFVarToId : Std.HashMap FVarId Nat) (pfFVarToId : Std.HashMap FVarId Nat)
    (initWires : Std.HashSet Nat) (initPfs : Std.HashSet Nat) (initPfWork : Array Nat) :
    Array Nat × Array Nat := Id.run do
  let mut neededWires := initWires
  let mut neededPfs := initPfs
  let mut pfWork := initPfWork
  while !pfWork.isEmpty do
    let pid := pfWork.back!
    pfWork := pfWork.pop
    let pb := proofs[pid]!
    let (w1, p1, pw1) := collectExprDeps wireFVarToId pfFVarToId pb.type neededWires neededPfs pfWork
    let (w2, p2, pw2) := collectExprDeps wireFVarToId pfFVarToId pb.val w1 p1 pw1
    neededWires := w2
    neededPfs := p2
    pfWork := pw2
  let mut wireWork := neededWires.toArray
  while !wireWork.isEmpty do
    let id := wireWork.back!
    wireWork := wireWork.pop
    match nodes[id - 1]! with
    | .input _ => pure ()
    | .and l1 l2 =>
      if let .wire id1 _ := l1 then
        if !neededWires.contains id1 then
          neededWires := neededWires.insert id1
          wireWork := wireWork.push id1
      if let .wire id2 _ := l2 then
        if !neededWires.contains id2 then
          neededWires := neededWires.insert id2
          wireWork := wireWork.push id2
  return (neededWires.toArray.qsort (· < ·), neededPfs.toArray.qsort (· < ·))

/-- Collect the exact backward cone of wire IDs and shared proof IDs needed by the trimmed proof. -/
private def collectUsedCone (nodes : Array AigNode) (fvars : Array FVarId)
    (proofs : Array ProofBind) (origClauses : Array OrigClause) (usedOrigIds : Array Nat)
    (trimmedSteps : Array LRAT.IntAction) (hyps : Array HypInfo) : Array Nat × Array Nat := Id.run do
  let mut wireFVarToId : Std.HashMap FVarId Nat := {}
  for idx in [0:fvars.size] do
    wireFVarToId := wireFVarToId.insert fvars[idx]! (idx + 1)
  let mut pfFVarToId : Std.HashMap FVarId Nat := {}
  for idx in [0:proofs.size] do
    pfFVarToId := pfFVarToId.insert proofs[idx]!.fvarId idx
  let mut neededWires : Std.HashSet Nat := {}
  let mut neededPfs : Std.HashSet Nat := {}
  let mut pfWork : Array Nat := #[]
  for cid in usedOrigIds do
    let oc := origClauses[cid - 1]!
    for l in oc.lits do
      neededWires := neededWires.insert l.natAbs
    match oc.kind with
    | .tseitin g _ => neededWires := neededWires.insert g
    | .hypUnit hIdx =>
      let (w', p', pw') :=
        collectExprDeps wireFVarToId pfFVarToId hyps[hIdx]!.linkPf neededWires neededPfs pfWork
      neededWires := w'
      neededPfs := p'
      pfWork := pw'
  for step in trimmedSteps do
    match step with
    | .addRup _ lits _ =>
      for l in lits do
        neededWires := neededWires.insert l.natAbs
    | _ => pure ()
  closeDeps nodes proofs wireFVarToId pfFVarToId neededWires neededPfs pfWork

/-- Substitute synthetic `FVarId`s with exact de Bruijn `bvar`s at current binder depth `curDepth`. -/
private partial def substFVars (fvarToDepth : Std.HashMap FVarId Nat)
    (curDepth : Nat) (e : Expr) : Expr :=
  if !e.hasFVar then e
  else match e with
  | .fvar fv =>
    match fvarToDepth[fv]? with
    | some d => Expr.bvar (curDepth - 1 - d)
    | none => e
  | .app f a =>
    let f' := substFVars fvarToDepth curDepth f
    let a' := substFVars fvarToDepth curDepth a
    e.updateApp! f' a'
  | .lam _ t b _ =>
    let t' := substFVars fvarToDepth curDepth t
    let b' := substFVars fvarToDepth (curDepth + 1) b
    e.updateLambdaE! t' b'
  | .forallE _ t b _ =>
    let t' := substFVars fvarToDepth curDepth t
    let b' := substFVars fvarToDepth (curDepth + 1) b
    e.updateForallE! t' b'
  | .letE _ t v b _ =>
    let t' := substFVars fvarToDepth curDepth t
    let v' := substFVars fvarToDepth curDepth v
    let b' := substFVars fvarToDepth (curDepth + 1) b
    e.updateLetE! t' v' b'
  | .mdata _ b => e.updateMData! (substFVars fvarToDepth curDepth b)
  | .proj _ _ b => e.updateProj! (substFVars fvarToDepth curDepth b)
  | _ => e

private def mkEqBool (lhs : Expr) (b : Bool) : Expr :=
  mkApp3 (mkConst ``Eq [1]) (mkConst ``Bool) lhs (mkConst (if b then ``Bool.true else ``Bool.false))

/-- Build the CPS type `(w_1 = !p_1) → ... → (w_k = !p_k) → False` at binder depth `depth`. -/
private def mkClauseType (wirePos : Std.HashMap Nat Nat) (depth : Nat) (lits : Array Int) : Expr := Id.run do
  let mut ty := mkConst ``False
  for revIdx in [0:lits.size] do
    let i := lits.size - 1 - revIdx
    let l := lits[i]!
    let v := l.natAbs
    let negVal := !(l > 0) -- positive literal `+v` has negated hypothesis `w_v = false`
    let wPos := wirePos[v]!
    -- At this forallE binder, `i` binders from this clause have already been opened above us!
    let curDepth := depth + i
    let wBVar := Expr.bvar (curDepth - 1 - wPos)
    let dom := mkEqBool wBVar negVal
    ty := Expr.forallE `_ dom ty .default
  return ty

private def mkLitBVar (wirePos : Std.HashMap Nat Nat) (depth : Nat) (l : Lit) : Expr :=
  match l with
  | .const true => mkConst ``Bool.true
  | .const false => mkConst ``Bool.false
  | .wire id true => Expr.bvar (depth - 1 - wirePos[id]!)
  | .wire id false => mkApp (mkConst ``Bool.not) (Expr.bvar (depth - 1 - wirePos[id]!))

/-- Build the O(1) Tseitin clause proof term at current binder depth `depth`. -/
private def mkTseitinProof (nodes : Array AigNode) (wirePos : Std.HashMap Nat Nat)
    (depth : Nat) (gateId : Nat) (clauseIdx : Nat) : Expr :=
  match nodes[gateId - 1]! with
  | .and (.wire id1 p1) (.wire id2 p2) =>
    let e1 := Expr.bvar (depth - 1 - wirePos[id1]!)
    let e2 := Expr.bvar (depth - 1 - wirePos[id2]!)
    let thmName :=
      match p1, p2, clauseIdx with
      | true,  true,  0 => ``ProofLib.BV.KernelSat.ts_and_pp_1
      | true,  true,  1 => ``ProofLib.BV.KernelSat.ts_and_pp_2
      | true,  true,  _ => ``ProofLib.BV.KernelSat.ts_and_pp_3
      | true,  false, 0 => ``ProofLib.BV.KernelSat.ts_and_pn_1
      | true,  false, 1 => ``ProofLib.BV.KernelSat.ts_and_pn_2
      | true,  false, _ => ``ProofLib.BV.KernelSat.ts_and_pn_3
      | false, true,  0 => ``ProofLib.BV.KernelSat.ts_and_np_1
      | false, true,  1 => ``ProofLib.BV.KernelSat.ts_and_np_2
      | false, true,  _ => ``ProofLib.BV.KernelSat.ts_and_np_3
      | false, false, 0 => ``ProofLib.BV.KernelSat.ts_and_nn_1
      | false, false, 1 => ``ProofLib.BV.KernelSat.ts_and_nn_2
      | false, false, _ => ``ProofLib.BV.KernelSat.ts_and_nn_3
    mkApp2 (mkConst thmName) e1 e2
  | _ => unreachable!

/-- Walk RUP hints in order, emitting nested CPS `elim_*_branch` binders until conflict. -/
private partial def walkRupHints (wirePos : Std.HashMap Nat Nat)
    (clauseLits : Std.HashMap Nat (Array Int)) (clausePos : Std.HashMap Nat Nat)
    (hints : Array Nat) (hIdx : Nat) (curDepth : Nat)
    (env : Std.HashMap Nat (Bool × Nat)) : Except String Expr := do
  if hIdx ≥ hints.size then
    throw "LRAT RUP hint chain exhausted without reaching conflict"
  let hid := hints[hIdx]!
  let some hLits := clauseLits[hid]?
    | throw s!"LRAT RUP hint {hid} not found in clause table"
  let some hDepth := clausePos[hid]?
    | throw s!"LRAT RUP hint {hid} missing binder depth"
  -- Classify literals in hint clause `hLits` under `env`.
  let mut unassigned? : Option (Nat × Bool) := none -- `(var, litPolarity)`
  let mut satisfied := false
  for l in hLits do
    let v := l.natAbs
    let pol := l > 0
    match env[v]? with
    | some (val, _) =>
      if val == pol then
        satisfied := true
        break
    | none =>
      match unassigned? with
      | none => unassigned? := some (v, pol)
      | some (uv, upol) =>
        if uv != v || upol != pol then
          throw s!"LRAT RUP hint {hid} is not unit (multiple unassigned literals)"
  if satisfied then
    walkRupHints wirePos clauseLits clausePos hints (hIdx + 1) curDepth env
  else
    match unassigned? with
    | none =>
      -- All literals falsified: conflict! Apply `hc` to falsifying proofs.
      let mut app := Expr.bvar (curDepth - 1 - hDepth)
      for l in hLits do
        let v := l.natAbs
        let (_, pfDepth) := env[v]!
        app := Expr.app app (Expr.bvar (curDepth - 1 - pfDepth))
      return app
    | some (uv, upol) =>
      -- Unit propagation: `uv` must take value `upol`.
      let uWirePos := wirePos[uv]!
      let wOuter := Expr.bvar (curDepth - 1 - uWirePos)
      let posDom := mkEqBool wOuter upol
      let rest ← walkRupHints wirePos clauseLits clausePos hints (hIdx + 1) (curDepth + 1)
        (env.insert uv (upol, curDepth))
      let kBranch := Expr.lam `_ posDom rest .default
      let hc := Expr.bvar (curDepth - 1 - hDepth)
      -- Count occurrences of `uv` and locate its index for lambda-free fast paths.
      let mut occCount : Nat := 0
      let mut lastOccIdx : Nat := 0
      for idx in [0:hLits.size] do
        if hLits[idx]!.natAbs == uv then
          occCount := occCount + 1
          lastOccIdx := idx
      if occCount == 1 && lastOccIdx + 1 == hLits.size then
        -- Unassigned literal is last: eta-reduced `hc pf_0 ... pf_{k-2}` (zero inner lambda!).
        let mut partialApp := hc
        for idx in [0:hLits.size - 1] do
          let (_, pfDepth) := env[hLits[idx]!.natAbs]!
          partialApp := Expr.app partialApp (Expr.bvar (curDepth - 1 - pfDepth))
        let elimConst :=
          if upol then ``ProofLib.BV.KernelSat.elim_false_branch
          else ``ProofLib.BV.KernelSat.elim_true_branch
        return mkApp3 (mkConst elimConst) wOuter partialApp kBranch
      else if occCount == 1 && hLits.size == 2 && lastOccIdx == 0 then
        let l1 := hLits[1]!
        let v1 := l1.natAbs
        let (val1, pf1Depth) := env[v1]!
        let dom1 := mkEqBool (Expr.bvar (curDepth - 1 - wirePos[v1]!)) val1
        let pf1 := Expr.bvar (curDepth - 1 - pf1Depth)
        let propConst :=
          if upol then ``ProofLib.BV.KernelSat.prop2_0_t
          else ``ProofLib.BV.KernelSat.prop2_0_f
        return mkApp5 (mkConst propConst) wOuter dom1 hc pf1 kBranch
      else if occCount == 1 && hLits.size == 3 && lastOccIdx == 0 then
        let l1 := hLits[1]!; let v1 := l1.natAbs; let (val1, d1) := env[v1]!
        let l2 := hLits[2]!; let v2 := l2.natAbs; let (val2, d2) := env[v2]!
        let dom1 := mkEqBool (Expr.bvar (curDepth - 1 - wirePos[v1]!)) val1
        let dom2 := mkEqBool (Expr.bvar (curDepth - 1 - wirePos[v2]!)) val2
        let propConst :=
          if upol then ``ProofLib.BV.KernelSat.prop3_0_t
          else ``ProofLib.BV.KernelSat.prop3_0_f
        return mkAppN (mkConst propConst)
          #[wOuter, dom1, dom2, hc, Expr.bvar (curDepth - 1 - d1), Expr.bvar (curDepth - 1 - d2), kBranch]
      else if occCount == 1 && hLits.size == 3 && lastOccIdx == 1 then
        let l0 := hLits[0]!; let v0 := l0.natAbs; let (val0, d0) := env[v0]!
        let l2 := hLits[2]!; let v2 := l2.natAbs; let (val2, d2) := env[v2]!
        let dom0 := mkEqBool (Expr.bvar (curDepth - 1 - wirePos[v0]!)) val0
        let dom2 := mkEqBool (Expr.bvar (curDepth - 1 - wirePos[v2]!)) val2
        let propConst :=
          if upol then ``ProofLib.BV.KernelSat.prop3_1_t
          else ``ProofLib.BV.KernelSat.prop3_1_f
        return mkAppN (mkConst propConst)
          #[wOuter, dom0, dom2, hc, Expr.bvar (curDepth - 1 - d0), Expr.bvar (curDepth - 1 - d2), kBranch]
      else
        -- General fallback for clauses of length ≥ 4 with unassigned literal not last.
        let negDom := mkEqBool wOuter (!upol)
        let innerDepth := curDepth + 1
        let mut unitApp := Expr.bvar (innerDepth - 1 - hDepth)
        for l in hLits do
          let v := l.natAbs
          if v == uv then
            unitApp := Expr.app unitApp (Expr.bvar 0)
          else
            let (_, pfDepth) := env[v]!
            unitApp := Expr.app unitApp (Expr.bvar (innerDepth - 1 - pfDepth))
        let hNotBranch := Expr.lam `_ negDom unitApp .default
        let elimConst :=
          if upol then ``ProofLib.BV.KernelSat.elim_false_branch
          else ``ProofLib.BV.KernelSat.elim_true_branch
        return mkApp3 (mkConst elimConst) wOuter hNotBranch kBranch

/-- Build the CPS RUP derivation term for a single LRAT RUP step at outer binder depth `baseDepth`.
    `clauseLits` maps clause ID -> literal array; `clausePos` maps clause ID -> binding depth. -/
private partial def mkRupProof (wirePos : Std.HashMap Nat Nat)
    (clauseLits : Std.HashMap Nat (Array Int)) (clausePos : Std.HashMap Nat Nat)
    (baseDepth : Nat) (newLits : Array Int) (hints : Array Nat) : Except String Expr :=
  wrapAssums 0 baseDepth {}
where
  wrapAssums (i : Nat) (curDepth : Nat) (env : Std.HashMap Nat (Bool × Nat)) :
      Except String Expr := do
    if i < newLits.size then
      let l := newLits[i]!
      let v := l.natAbs
      let negVal := !(l > 0)
      let wPos := wirePos[v]!
      let wBVar := Expr.bvar (curDepth - 1 - wPos)
      let dom := mkEqBool wBVar negVal
      let body ←
        match env[v]? with
        | some (prevVal, prevDepth) =>
          if prevVal == negVal then
            wrapAssums (i + 1) (curDepth + 1) env
          else
            -- Tautological clause (`+v` and `-v` both present): immediate clash!
            let innerDepth := curDepth + 1
            let wInner := Expr.bvar (innerDepth - 1 - wPos)
            let pPrev := Expr.bvar (innerDepth - 1 - prevDepth)
            let pCur := Expr.bvar 0
            if prevVal then
              pure (mkApp3 (mkConst ``ProofLib.BV.KernelSat.clash_tf) wInner pPrev pCur)
            else
              pure (mkApp3 (mkConst ``ProofLib.BV.KernelSat.clash_tf) wInner pCur pPrev)
        | none =>
          wrapAssums (i + 1) (curDepth + 1) (env.insert v (negVal, curDepth))
      return Expr.lam `_ dom body .default
    else
      walkRupHints wirePos clauseLits clausePos hints 0 curDepth env

/-- Assemble the complete linear-size kernel proof term of `False` from the trimmed proof. -/
private def buildKernelProof (nodes : Array AigNode) (fvars : Array FVarId)
    (proofs : Array ProofBind) (hyps : Array HypInfo) (origClauses : Array OrigClause)
    (usedOrigIds : Array Nat) (trimmedSteps : Array LRAT.IntAction) :
    Except String (Expr × Nat × Nat) := do
  let (usedWires, usedPfs) :=
    collectUsedCone nodes fvars proofs origClauses usedOrigIds trimmedSteps hyps
  let numWires := usedWires.size
  let numPfs := usedPfs.size
  let mut wirePos : Std.HashMap Nat Nat := {}
  let mut fvarToDepth : Std.HashMap FVarId Nat := {}
  for idx in [0:numWires] do
    let wid := usedWires[idx]!
    wirePos := wirePos.insert wid idx
    fvarToDepth := fvarToDepth.insert fvars[wid - 1]! idx

  -- Record all bindings in forward order: `(name, type, value, nonDep)`
  let mut bindings : Array (Name × Expr × Expr × Bool) :=
    Array.mkEmpty (numWires + numPfs + usedOrigIds.size + trimmedSteps.size)
  let mut curDepth : Nat := 0

  -- 1. Bind used AIG wires (`let w_k : Bool := rhs`, nonDep := false).
  let boolTy := mkConst ``Bool
  for wid in usedWires do
    let rhs :=
      match nodes[wid - 1]! with
      | .input e => e
      | .and l1 l2 =>
        mkApp2 (mkConst ``Bool.and)
          (mkLitBVar wirePos curDepth l1)
          (mkLitBVar wirePos curDepth l2)
    bindings := bindings.push (Name.mkNum `w wid, boolTy, rhs, false)
    curDepth := curDepth + 1

  -- 2. Bind used shared semantic proofs (`have p_k : ty := val`, nonDep := true).
  for pid in usedPfs do
    let pb := proofs[pid]!
    let ty' := substFVars fvarToDepth curDepth pb.type
    let val' := substFVars fvarToDepth curDepth pb.val
    bindings := bindings.push (Name.mkNum `p pid, ty', val', true)
    fvarToDepth := fvarToDepth.insert pb.fvarId curDepth
    curDepth := curDepth + 1

  -- 3. Bind used original CNF clauses (`have c_id : Clause := ...`, nonDep := true).
  let mut clauseLits : Std.HashMap Nat (Array Int) := {}
  let mut clausePos : Std.HashMap Nat Nat := {}
  for cid in usedOrigIds do
    let oc := origClauses[cid - 1]!
    let cTy := mkClauseType wirePos curDepth oc.lits
    let cVal :=
      match oc.kind with
      | .tseitin gateId cIdx =>
        mkTseitinProof nodes wirePos curDepth gateId cIdx
      | .hypUnit hIdx =>
        let h := hyps[hIdx]!
        let absPf := substFVars fvarToDepth curDepth h.linkPf
        match h.lit with
        | .wire wid true =>
          let wBVar := Expr.bvar (curDepth - 1 - wirePos[wid]!)
          mkApp4 (mkConst ``ProofLib.BV.KernelSat.unit_pos) wBVar h.boolExpr absPf h.hypProof
        | .wire wid false =>
          let wBVar := Expr.bvar (curDepth - 1 - wirePos[wid]!)
          mkApp4 (mkConst ``ProofLib.BV.KernelSat.unit_neg) wBVar h.boolExpr absPf h.hypProof
        | _ => unreachable!
    bindings := bindings.push (Name.mkNum `c cid, cTy, cVal, true)
    clauseLits := clauseLits.insert cid oc.lits
    clausePos := clausePos.insert cid curDepth
    curDepth := curDepth + 1

  -- 4. Bind trimmed LRAT RUP steps (`have r_id : Clause := <CPS RUP>`, nonDep := true).
  let mut emptyDepth? : Option Nat := none
  for step in trimmedSteps do
    match step with
    | .addRup id lits hints =>
      let cTy := mkClauseType wirePos curDepth lits
      let cVal ← mkRupProof wirePos clauseLits clausePos curDepth lits hints
      bindings := bindings.push (Name.mkNum `r id, cTy, cVal, true)
      clauseLits := clauseLits.insert id lits
      clausePos := clausePos.insert id curDepth
      curDepth := curDepth + 1
    | .addEmpty id hints =>
      let cTy := mkConst ``False
      let cVal ← mkRupProof wirePos clauseLits clausePos curDepth #[] hints
      bindings := bindings.push (Name.mkNum `r id, cTy, cVal, true)
      clauseLits := clauseLits.insert id #[]
      clausePos := clausePos.insert id curDepth
      emptyDepth? := some curDepth
      curDepth := curDepth + 1
    | .addRat .. =>
      throw "unexpected RAT step in trimmed LRAT proof"
    | .del _ => pure ()

  let some emptyDepth := emptyDepth?
    | throw "trimmed LRAT proof missing empty clause"
  let mut body := Expr.bvar (curDepth - 1 - emptyDepth)
  -- Wrap all bindings bottom-up in O(N) time!
  for revIdx in [0:bindings.size] do
    let (nm, ty, val, nonDep) := bindings[bindings.size - 1 - revIdx]!
    body := Expr.letE nm ty val body nonDep
  return (body, numWires, numPfs)

/-- Close a `False` goal given normalized hypotheses `hyps : Array (Expr × Expr)`
    where each entry is `(boolExpr, proof : boolExpr = true)`. -/
def solveFalseGoal (g : MVarId) (normHyps : Array (Expr × Expr)) : MetaM Unit := do
  g.withContext do
    let t0 ← IO.monoNanosNow
    let ((hypInfos, immediateFalse?), st) ← (do
      let mut infos : Array HypInfo := Array.mkEmpty normHyps.size
      let mut imm? : Option Expr := none
      for (bExpr, hPf) in normHyps do
        let res ← bitblastBool bExpr
        match res.lit with
        | .const false =>
          imm? := some (mkApp3 (mkConst ``ProofLib.BV.KernelSat.unit_false) bExpr res.pf hPf)
          break
        | .const true => pure ()
        | .wire _ _ =>
          infos := infos.push { boolExpr := bExpr, hypProof := hPf, lit := res.lit, linkPf := res.pf }
      return (infos, imm?)
    ).run {}
    let t1 ← IO.monoNanosNow

    -- Fast path: constant folding already refuted a hypothesis!
    if let some immPf := immediateFalse? then
      let mut wireFVarToId : Std.HashMap FVarId Nat := {}
      for idx in [0:st.fvars.size] do
        wireFVarToId := wireFVarToId.insert st.fvars[idx]! (idx + 1)
      let mut pfFVarToId : Std.HashMap FVarId Nat := {}
      for idx in [0:st.proofs.size] do
        pfFVarToId := pfFVarToId.insert st.proofs[idx]!.fvarId idx
      let (w0, p0, pw0) := collectExprDeps wireFVarToId pfFVarToId immPf {} {} #[]
      let (usedWires, usedPfs) := closeDeps st.nodes st.proofs wireFVarToId pfFVarToId w0 p0 pw0
      let mut wirePos : Std.HashMap Nat Nat := {}
      let mut fvarToDepth : Std.HashMap FVarId Nat := {}
      let mut bindings : Array (Name × Expr × Expr × Bool) :=
        Array.mkEmpty (usedWires.size + usedPfs.size)
      let mut curDepth : Nat := 0
      let boolTy := mkConst ``Bool
      for idx in [0:usedWires.size] do
        let wid := usedWires[idx]!
        wirePos := wirePos.insert wid idx
        fvarToDepth := fvarToDepth.insert st.fvars[wid - 1]! idx
      for wid in usedWires do
        let rhs :=
          match st.nodes[wid - 1]! with
          | .input e => e
          | .and l1 l2 =>
            mkApp2 (mkConst ``Bool.and)
              (mkLitBVar wirePos curDepth l1)
              (mkLitBVar wirePos curDepth l2)
        bindings := bindings.push (Name.mkNum `w wid, boolTy, rhs, false)
        curDepth := curDepth + 1
      for pid in usedPfs do
        let pb := st.proofs[pid]!
        let ty' := substFVars fvarToDepth curDepth pb.type
        let val' := substFVars fvarToDepth curDepth pb.val
        bindings := bindings.push (Name.mkNum `p pid, ty', val', true)
        fvarToDepth := fvarToDepth.insert pb.fvarId curDepth
        curDepth := curDepth + 1
      let mut body := substFVars fvarToDepth curDepth immPf
      for revIdx in [0:bindings.size] do
        let (nm, ty, val, nonDep) := bindings[bindings.size - 1 - revIdx]!
        body := Expr.letE nm ty val body nonDep
      trace[bv_kernel] "const-fold refutation: bitblast={(t1 - t0) / 1000000}ms, wires={usedWires.size}/{st.nodes.size}, pfs={usedPfs.size}/{st.proofs.size}"
      g.assign body
      return

    let origClauses := buildCnf st.nodes hypInfos
    if origClauses.isEmpty then
      throwError "bv_kernel: no bitvector constraints could be extracted (goal may not be bitvector-decidable or is satisfiable)"
    let cnfText := serializeDimacs st.nodes.size origClauses

    let tSat0 ← IO.monoNanosNow
    let actions ← match ← runCadical cnfText false with
      | .ok acts => pure acts
      | .error "SAT" =>
        throwError "bv_kernel: goal is not valid (SAT solver found a counterexample)"
      | .error msg => throwError "bv_kernel: {msg}"

    let (usedOrigIds, trimmedSteps, hasRat) ← IO.ofExcept (trimLratProof origClauses.size actions)
    let (usedOrigIds, trimmedSteps) ←
      if hasRat then
        let actions2 ← match ← runCadical cnfText true with
          | .ok acts => pure acts
          | .error "SAT" =>
            throwError "bv_kernel: goal is not valid (SAT solver found a counterexample)"
          | .error msg => throwError "bv_kernel: {msg}"
        let (uo, ts, hasRat2) ← IO.ofExcept (trimLratProof origClauses.size actions2)
        if hasRat2 then
          throwError "bv_kernel: SAT solver emitted RAT steps even under --plain"
        pure (uo, ts)
      else
        pure (usedOrigIds, trimmedSteps)
    let tSat1 ← IO.monoNanosNow

    let (proof, usedWiresCnt, usedPfsCnt) ← IO.ofExcept <|
      buildKernelProof st.nodes st.fvars st.proofs hypInfos origClauses usedOrigIds trimmedSteps
    let tRec1 ← IO.monoNanosNow
    let mut totalHints : Nat := 0
    for s in trimmedSteps do
      match s with
      | .addRup _ _ hs => totalHints := totalHints + hs.size
      | .addEmpty _ hs => totalHints := totalHints + hs.size
      | _ => pure ()
    trace[bv_kernel] "bitblast={(t1 - t0) / 1000000}ms sat+trim={(tSat1 - tSat0) / 1000000}ms recon={(tRec1 - tSat1) / 1000000}ms | wires={usedWiresCnt}/{st.nodes.size} pfs={usedPfsCnt}/{st.proofs.size} orig={usedOrigIds.size}/{origClauses.size} rup={trimmedSteps.size} hints={totalHints}"
    g.assign proof

/-! ### Preprocessing: Bounded `Fin` Unfolding, Power-of-2 `.toNat` Bridges, & `bvNormalize` -/

private def rawNatSmall? (e : Expr) : Option Nat :=
  match e.rawNatLit? with
  | some n => some n
  | none =>
    match_expr e with
    | OfNat.ofNat _ n _ => n.rawNatLit?
    | _ => none

private def hasBoundedFin (e : Expr) : Bool :=
  (e.find? fun sub =>
    match_expr sub with
    | Fin nExpr =>
      match rawNatSmall? nExpr with
      | some n => n ≤ 16
      | none => false
    | _ => false).isSome

private def hasBitVecToNat (e : Expr) : Bool :=
  (e.find? fun sub => sub.isConstOf ``BitVec.toNat).isSome

private def log2Exact? (n : Nat) : Option Nat :=
  if n == 0 then none
  else
    let k := n.log2
    if (1 <<< k) == n then some k else none

/-- Unfold bounded `∀ i : Fin k, P i` / `∃ i : Fin k, P i` (`k ≤ 16`) in goal & hyps. -/
private def unfoldBoundedFin (g : MVarId) : MetaM MVarId := do
  let needed ← g.withContext do
    if hasBoundedFin (← g.getType) then return true
    for ldecl in ← getLCtx do
      if !ldecl.isImplementationDetail && hasBoundedFin ldecl.type then return true
    return false
  if !needed then return g
  let mut simpTheorems : SimpTheorems := {}
  for nm in #[``Fin.forall_fin_succ, ``Fin.forall_fin_zero,
              ``Fin.exists_fin_succ, ``Fin.exists_fin_zero,
              ``Fin.val_zero, ``Fin.val_succ, ``and_true, ``or_false] do
    simpTheorems ← simpTheorems.addConst nm
  let ctx ← Simp.mkContext (config := { decide := false }) (simpTheorems := #[simpTheorems])
  let lctx ← g.withContext getLCtx
  let mut fvars : Array FVarId := #[]
  for ldecl in lctx do
    if !ldecl.isImplementationDetail && hasBoundedFin ldecl.type then
      fvars := fvars.push ldecl.fvarId
  let (g?, _) ← simpGoal g ctx (fvarIdsToSimp := fvars)
  match g? with
  | none => return g
  | some (_, g') => return g'

/-- Apply general power-of-2 `.toNat` alignment/div/nowrap rewrites when `BitVec.toNat` appears. -/
private def preprocessToNat (g : MVarId) : MetaM MVarId := do
  let needed ← g.withContext do
    if hasBitVecToNat (← g.getType) then return true
    for ldecl in ← getLCtx do
      if !ldecl.isImplementationDetail && hasBitVecToNat ldecl.type then return true
    return false
  if !needed then return g
  let mut g := g
  -- Step 1: Rewrite hypotheses of the form `x.toNat % 2^k = r` into `(x &&& mask) = r#w`.
  let modRewrites ← g.withContext do
    let mut res : Array (FVarId × Expr × Expr) := #[]
    for ldecl in ← getLCtx do
      if ldecl.isImplementationDetail then continue
      let ty ← instantiateMVars ldecl.type
      let_expr Eq _ lhs rhs := ty | continue
      let_expr HMod.hMod _ _ _ _ xToNat mExpr := lhs | continue
      let_expr BitVec.toNat wExpr xExpr := xToNat | continue
      let some w ← getNatLit? wExpr | continue
      let some m ← getNatLit? mExpr | continue
      let some r ← getNatLit? rhs | continue
      let some k := log2Exact? m | continue
      if k ≤ w && r < m then
        let leProp ← mkAppM ``LE.le #[mkNatLitExpr k, mkNatLitExpr w]
        let ltProp ← mkAppM ``LT.lt #[mkNatLitExpr r, mkNatLitExpr m]
        let hk ← mkDecideProof leProp
        let hr ← mkDecideProof ltProp
        let iffPf := mkApp6 (mkConst ``ProofLib.BV.KernelSat.bv_toNat_mod_pow2_eq)
          wExpr (mkNatLitExpr k) (mkNatLitExpr r) xExpr hk hr
        let newPf ← mkAppM ``Iff.mp #[iffPf, Expr.fvar ldecl.fvarId]
        let newTy ← inferType newPf
        res := res.push (ldecl.fvarId, newTy, newPf)
    return res
  for (_, newTy, newPf) in modRewrites do
    let (_, g') ← g.note `_bv_mod newPf newTy
    g := g'

  -- Step 2: For any `h : x.toNat + c < 2^w`, add `h_eq : x.toNat + c = (x + c#w).toNat`
  -- and rewrite occurrences in the goal, then rewrite `(y.toNat / 2^k) * 2^k = ((y >>> k) <<< k).toNat`
  -- and `BitVec.toNat_eq`.
  let addEqs ← g.withContext do
    let mut eqs : Array (Expr × Expr) := #[]
    for ldecl in ← getLCtx do
      if ldecl.isImplementationDetail then continue
      let ty ← instantiateMVars ldecl.type
      let_expr LT.lt _ _ lhs rhs := ty | continue
      let_expr HAdd.hAdd _ _ _ _ xToNat cExpr := lhs | continue
      let_expr BitVec.toNat wExpr xExpr := xToNat | continue
      let some w ← getNatLit? wExpr | continue
      let some _ ← getNatLit? cExpr | continue
      let some bound ← getNatLit? rhs | continue
      if bound == 2 ^ w then
        let pf := mkApp4 (mkConst ``ProofLib.BV.KernelSat.bv_toNat_add_of_lt)
          wExpr xExpr cExpr (Expr.fvar ldecl.fvarId)
        eqs := eqs.push (← inferType pf, pf)
    return eqs
  if !addEqs.isEmpty then
    let mut gCur := g
    let mut eqFVars : Array FVarId := #[]
    for (eqTy, eqPf) in addEqs do
      let (fv, g') ← gCur.note `_bv_add_toNat eqPf eqTy
      gCur := g'
      eqFVars := eqFVars.push fv
    gCur ← gCur.withContext do
      let mut thms : SimpTheorems := {}
      for fv in eqFVars do
        thms ← thms.add (.fvar fv) #[] (Expr.fvar fv)
      let ctx ← Simp.mkContext (config := { decide := false }) (simpTheorems := #[thms])
      match ← simpTarget gCur ctx with
      | (some g', _) => pure g'
      | (none, _) => pure gCur
    -- Now rewrite `(y.toNat / m) * m` for `m = 2^k` in goal if present.
    let divRewrites ← gCur.withContext do
      let tgt ← instantiateMVars (← gCur.getType)
      let ref ← IO.mkRef (#[] : Array (Expr × Expr))
      tgt.forEach fun sub => do
        let_expr HMul.hMul _ _ _ _ divExpr m2Expr := sub | return
        let_expr HDiv.hDiv _ _ _ _ yToNat m1Expr := divExpr | return
        let_expr BitVec.toNat wExpr yExpr := yToNat | return
        let some _ ← getNatLit? wExpr | return
        let some m1 ← getNatLit? m1Expr | return
        let some m2 ← getNatLit? m2Expr | return
        if m1 != m2 then return
        let some k := log2Exact? m1 | return
        let eqProp ← mkEq m1Expr (← mkAppM ``HPow.hPow #[mkNatLitExpr 2, mkNatLitExpr k])
        let hm ← mkDecideProof eqProp
        let pf := mkApp5 (mkConst ``ProofLib.BV.KernelSat.bv_toNat_div_mul_pow2)
          wExpr yExpr m1Expr (mkNatLitExpr k) hm
        let ty ← inferType pf
        ref.modify (·.push (ty, pf))
      ref.get
    if !divRewrites.isEmpty then
      let mut divFVars : Array FVarId := #[]
      for (eqTy, eqPf) in divRewrites do
        let (fv, g') ← gCur.note `_bv_div_toNat eqPf eqTy
        gCur := g'
        divFVars := divFVars.push fv
      gCur ← gCur.withContext do
        let mut thms : SimpTheorems := {}
        for fv in divFVars do
          thms ← thms.add (.fvar fv) #[] (Expr.fvar fv)
        thms ← thms.addConst ``ProofLib.BV.KernelSat.bv_toNat_eq_iff
        let ctx ← Simp.mkContext (config := { decide := false }) (simpTheorems := #[thms])
        match ← simpTarget gCur ctx with
        | (some g', _) => pure g'
        | (none, _) => pure gCur
    g := gCur
  return g

/-- Extract normalized `e = true` hypotheses from `Normalize.bvNormalize` state. -/
private def extractNormHyps (hyps : Array Lean.Meta.Tactic.BVDecide.Normalize.Hyp) :
    MetaM (Array (Expr × Expr)) := do
  let mut out : Array (Expr × Expr) := #[]
  for h in hyps do
    let ty ← instantiateMVars h.type
    match_expr ty with
    | Eq _ lhs rhs =>
      if rhs.isConstOf ``Bool.true then
        out := out.push (lhs, h.value)
    | _ => pure ()
  return out

/-- Main `bv_kernel` entry point on an `MVarId`. -/
def bvKernelGoal (g : MVarId) (useNormalize : Bool := true) : MetaM Unit := do
  -- 1. Introduce all leading binders (unfolding reducible/semireducible definitions like benchmark Props).
  let (_, g) ← g.intros
  -- 2. Bounded `Fin k` quantifier unfolding (`k ≤ 16`) & general power-of-2 `.toNat` bridges.
  let g ← unfoldBoundedFin g
  if ← g.isAssigned then return
  let g ← preprocessToNat g
  if ← g.isAssigned then return
  if useNormalize then
    -- 3. Kernel-checked `bv_normalize` (ZERO `ofReduceBool`, ZERO extra axioms).
    let params ← Grind.mkDefaultParams {}
    let (_, state) ← Grind.GrindM.run (params := params) do
      Lean.Meta.Tactic.BVDecide.Normalize.bvNormalize.run
        (.new (.solve none) {}) (.mvarIdTarget g)
    let goal := state.target.mvarId
    if ← goal.isAssigned then
      return
    let normHyps ← goal.withContext (extractNormHyps state.hypotheses)
    solveFalseGoal goal normHyps
  else
    -- Raw mode (skip `bv_normalize`): apply `falseOrByContra` and collect `e = true` hyps.
    let some g ← g.falseOrByContra | return
    g.withContext do
      let mut normHyps : Array (Expr × Expr) := #[]
      for ldecl in ← getLCtx do
        if ldecl.isImplementationDetail then continue
        let ty ← instantiateMVars ldecl.type
        match_expr ty with
        | Eq _ lhs rhs =>
          if rhs.isConstOf ``Bool.true then
            normHyps := normHyps.push (lhs, Expr.fvar ldecl.fvarId)
        | _ => pure ()
      solveFalseGoal g normHyps

end

end ProofLib.BV.KernelSat.Meta

/-- Kernel-checked bitvector decision tactic using direct proof-term AIG bitblasting
    and trimmed-LRAT CPS reconstruction (zero `Lean.ofReduceBool`, zero reflection axioms). -/
syntax (name := bvKernelTac) "bv_kernel" : tactic

/-- Variant of `bv_kernel` skipping `bv_normalize` (expects `e = true` hypotheses). -/
syntax (name := bvKernelRawTac) "bv_kernel_raw" : tactic

@[tactic bvKernelTac]
public meta def evalBvKernel : Lean.Elab.Tactic.Tactic := fun _ => do
  Lean.Elab.Tactic.liftMetaFinishingTactic fun g =>
    ProofLib.BV.KernelSat.Meta.bvKernelGoal g (useNormalize := true)

@[tactic bvKernelRawTac]
public meta def evalBvKernelRaw : Lean.Elab.Tactic.Tactic := fun _ => do
  Lean.Elab.Tactic.liftMetaFinishingTactic fun g =>
    ProofLib.BV.KernelSat.Meta.bvKernelGoal g (useNormalize := false)

end
