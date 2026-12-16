/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.Flags
public import ProofLib.Pure.Align
public meta import Lean

/-!
# Domain Normalizer & Width-Parametric `BitVec` Bridges (`ProofLib.BV.Norm`)

- **Layer / Role**: Untrusted bitvector proof automation (`ProofLib:Proof`, zero extra axioms).
- **Purpose**: Registers the curated `@[bv_norm]` simp extension, width-parametric algebraic and
  arithmetic bridge lemmas (width casts, AArch64 `AddWithCarry` flag reductions, power-of-two
  mask-to-`mod`/`div` identities, disjoint-bits `|||` ↔ `+`, Hacker's Delight identities, and
  widening multiplication no-overflow lemmas), and `MetaM` concrete-mask simprocs that avoid
  unary `Nat` WHNF reduction.
-/

set_option autoImplicit false

/-- Curated `BitVec` normalization simp set for `bv_norm` and `bv_solve`.
    The core lemmas and simprocs in this module are registered into `bv_norm` by
    `ProofLib.BV.BitExt` (since Lean 4 forbids applying a `register_simp_attr` in its
    defining module). Downstream modules importing `ProofLib.BV.Norm` can extend `bv_norm`. -/
register_simp_attr bv_norm

public section

namespace Carbon.BV

/-! ## 1. Width-Cast Normalization (`setWidth` / `zeroExtend` / `truncate` / `signExtend`) -/

/-- Normalize `BitVec.zeroExtend` to `BitVec.setWidth` (width cast / zero-extension). -/
theorem bv_zeroExtend_eq_setWidth {w v : Nat} (x : BitVec w) :
    x.zeroExtend v = x.setWidth v :=
  BitVec.zeroExtend_eq_setWidth

/-- Normalize `BitVec.truncate` to `BitVec.setWidth` (width cast / truncation). -/
theorem bv_truncate_eq_setWidth {w v : Nat} (x : BitVec w) :
    x.truncate v = x.setWidth v :=
  BitVec.truncate_eq_setWidth

/-- Collapse nested `BitVec.setWidth` casts when narrowing or matching width (`u ≤ v`). -/
theorem bv_setWidth_setWidth_of_le {w v u : Nat} (x : BitVec w) (h : u ≤ v) :
    (x.setWidth v).setWidth u = x.setWidth u :=
  BitVec.setWidth_setWidth_of_le x h

/-- Eliminate an identity `BitVec.setWidth` cast to the same width `w`. -/
theorem bv_setWidth_eq {w : Nat} (x : BitVec w) :
    x.setWidth w = x :=
  BitVec.setWidth_eq x

/-- Zero-extending (`setWidth`) to a wider bitvector (`w ≤ v`) preserves `BitVec.toNat`. -/
theorem bv_toNat_setWidth_of_le {w v : Nat} (x : BitVec w) (h : w ≤ v) :
    (x.setWidth v).toNat = x.toNat :=
  BitVec.toNat_setWidth_of_le h

/-- Narrowing `BitVec.ofNat w n` via `setWidth v` (`v ≤ w`) simplifies to `BitVec.ofNat v n`. -/
theorem bv_setWidth_ofNat_of_le {w v : Nat} (n : Nat) (h : v ≤ w) :
    (BitVec.ofNat w n).setWidth v = BitVec.ofNat v n := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_setWidth, BitVec.toNat_ofNat, BitVec.toNat_ofNat]
  exact Nat.mod_mod_of_dvd n (Nat.pow_dvd_pow 2 h)

/-- Distribute `BitVec.setWidth` width cast over bitwise AND (`&&&`). -/
theorem bv_setWidth_and {w v : Nat} (x y : BitVec w) :
    (x &&& y).setWidth v = x.setWidth v &&& y.setWidth v :=
  BitVec.setWidth_and

/-- Distribute `BitVec.setWidth` width cast over bitwise OR (`|||`). -/
theorem bv_setWidth_or {w v : Nat} (x y : BitVec w) :
    (x ||| y).setWidth v = x.setWidth v ||| y.setWidth v :=
  BitVec.setWidth_or

/-- Distribute `BitVec.setWidth` width cast over bitwise XOR (`^^^`). -/
theorem bv_setWidth_xor {w v : Nat} (x y : BitVec w) :
    (x ^^^ y).setWidth v = x.setWidth v ^^^ y.setWidth v :=
  BitVec.setWidth_xor

/-- Sign-extending (`signExtend`) to a wider bitvector (`w ≤ v`) preserves signed `BitVec.toInt`. -/
theorem bv_toInt_signExtend_of_le {w v : Nat} (x : BitVec w) (h : w ≤ v) :
    (x.signExtend v).toInt = x.toInt :=
  BitVec.toInt_signExtend_of_le h

/-! ## 2. AArch64 `AddWithCarry` & Flag Reductions -/

private theorem sub_ssum_eq_sub_signExtend {w : Nat} (hw : 0 < w) (x y : BitVec w) :
    1#(w + 1) + ((~~~y).signExtend (w + 1) + x.signExtend (w + 1)) =
      x.signExtend (w + 1) - y.signExtend (w + 1) := by
  rw [BitVec.signExtend_not hw]
  rw [← BitVec.add_assoc, BitVec.add_comm 1#(w + 1) (~~~(y.signExtend (w + 1))),
      BitVec.add_comm (~~~(y.signExtend (w + 1)) + 1#(w + 1)) (x.signExtend (w + 1)),
      ← BitVec.neg_eq_not_add, ← BitVec.sub_eq_add_neg]

/-- Signed `AddWithCarry` subtraction MSB (`signExtend`) reduces to signed less-than `BitVec.slt x y`. -/
theorem addWithCarry_signExtend_not_msb {w : Nat} (x y : BitVec w) (hw : 0 < w) :
    (1#(w + 1) + ((~~~y).signExtend (w + 1) + x.signExtend (w + 1))).msb = BitVec.slt x y := by
  rw [sub_ssum_eq_sub_signExtend hw x y, BitVec.msb_eq_toInt, BitVec.slt_eq_decide]
  congr 1
  apply propext
  rw [BitVec.toInt_sub,
      BitVec.toInt_signExtend_of_le (Nat.le_succ w),
      BitVec.toInt_signExtend_of_le (Nat.le_succ w)]
  have hcast : ((2 ^ (w - 1) : Nat) : Int) = (2 : Int) ^ (w - 1) := by simp
  have hx1 : -((2 ^ (w - 1) : Nat) : Int) ≤ x.toInt := by rw [hcast]; exact BitVec.le_toInt x
  have hx2 : x.toInt < ((2 ^ (w - 1) : Nat) : Int) := by rw [hcast]; exact BitVec.toInt_lt
  have hy1 : -((2 ^ (w - 1) : Nat) : Int) ≤ y.toInt := by rw [hcast]; exact BitVec.le_toInt y
  have hy2 : y.toInt < ((2 ^ (w - 1) : Nat) : Int) := by rw [hcast]; exact BitVec.toInt_lt
  have hpow : 2 ^ (w + 1) = 4 * 2 ^ (w - 1) := by
    have hw1 : w = (w - 1) + 1 := by omega
    conv => lhs; rw [hw1]
    rw [Nat.pow_succ, Nat.pow_succ]
    omega
  have hbmod : (x.toInt - y.toInt).bmod (2 ^ (w + 1)) = x.toInt - y.toInt := by
    apply Int.bmod_eq_of_le_mul_two
    · rw [hpow]; generalize 2 ^ (w - 1) = H at hx1 hx2 hy1 hy2 ⊢; push_cast; omega
    · rw [hpow]; generalize 2 ^ (w - 1) = H at hx1 hx2 hy1 hy2 ⊢; push_cast; omega
  rw [hbmod]
  omega

/-- Commuted signed `AddWithCarry` subtraction MSB (`signExtend`) reduces to `BitVec.slt x y`. -/
theorem addWithCarry_signExtend_not_msb_comm {w : Nat} (x y : BitVec w) (hw : 0 < w) :
    (1#(w + 1) + (x.signExtend (w + 1) + (~~~y).signExtend (w + 1))).msb = BitVec.slt x y := by
  rw [BitVec.add_comm (x.signExtend (w + 1))]
  exact addWithCarry_signExtend_not_msb x y hw

/-- Unsigned `AddWithCarry` subtraction carry-out MSB (`setWidth`) reduces to `decide (y ≤ x)`. -/
theorem addWithCarry_setWidth_not_msb {w : Nat} (x y : BitVec w) :
    (1#(w + 1) + ((~~~y).setWidth (w + 1) + x.setWidth (w + 1))).msb = decide (y ≤ x) := by
  apply Bool.eq_iff_iff.mpr
  rw [BitVec.msb_eq_true_iff_two_mul_ge, decide_eq_true_iff, BitVec.le_def]
  rw [BitVec.toNat_add, BitVec.toNat_add,
      BitVec.toNat_setWidth_of_le (Nat.le_succ w),
      BitVec.toNat_setWidth_of_le (Nat.le_succ w),
      BitVec.toNat_not, BitVec.toNat_ofNat]
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  have hpow : 2 ^ (w + 1) = 2 * 2 ^ w := by rw [Nat.pow_succ]; omega
  rw [hpow]
  generalize 2 ^ w = N at hx hy ⊢
  have h1 : 1 % (2 * N) = 1 := Nat.mod_eq_of_lt (by omega)
  have hinner : (N - 1 - y.toNat + x.toNat) % (2 * N) = N - 1 - y.toNat + x.toNat :=
    Nat.mod_eq_of_lt (by omega)
  rw [h1, hinner]
  have houter : (1 + (N - 1 - y.toNat + x.toNat)) % (2 * N) = N - y.toNat + x.toNat := by
    have hsum : 1 + (N - 1 - y.toNat + x.toNat) = N - y.toNat + x.toNat := by omega
    rw [hsum]
    exact Nat.mod_eq_of_lt (by omega)
  rw [houter]
  omega

/-- Commuted unsigned `AddWithCarry` subtraction carry-out MSB (`setWidth`) reduces to `decide (y ≤ x)`. -/
theorem addWithCarry_setWidth_not_msb_comm {w : Nat} (x y : BitVec w) :
    (1#(w + 1) + (x.setWidth (w + 1) + (~~~y).setWidth (w + 1))).msb = decide (y ≤ x) := by
  rw [BitVec.add_comm (x.setWidth (w + 1))]
  exact addWithCarry_setWidth_not_msb x y

/-- Unsigned `AddWithCarry` subtraction carry-out MSB (`zeroExtend`) reduces to `decide (y ≤ x)`. -/
theorem addWithCarry_zeroExtend_not_msb {w : Nat} (x y : BitVec w) :
    (1#(w + 1) + ((~~~y).zeroExtend (w + 1) + x.zeroExtend (w + 1))).msb = decide (y ≤ x) := by
  simpa only [BitVec.zeroExtend_eq_setWidth] using addWithCarry_setWidth_not_msb x y

/-! ## 3. Width-Parametric Hacker's Delight & Disjoint-Bits Identities -/

private theorem nat_xor_add_two_mul_and (a b : Nat) :
    (a ^^^ b) + 2 * (a &&& b) = a + b := by
  induction a using Nat.strongRecOn generalizing b with
  | ind a ih =>
    by_cases ha : a = 0
    · subst ha; simp
    · have hdiv_lt : a / 2 < a := Nat.div_lt_self (Nat.pos_of_ne_zero ha) (by decide)
      have hrec := ih (a / 2) hdiv_lt (b / 2)
      have hxor_bit_lt : (a % 2 ^^^ b % 2) < 2 := by
        rcases Nat.mod_two_eq_zero_or_one a with ha2 | ha2 <;>
        rcases Nat.mod_two_eq_zero_or_one b with hb2 | hb2 <;>
        simp [ha2, hb2]
      have hand_bit_lt : (a % 2 &&& b % 2) < 2 := by
        rcases Nat.mod_two_eq_zero_or_one a with ha2 | ha2 <;>
        rcases Nat.mod_two_eq_zero_or_one b with hb2 | hb2 <;>
        simp [ha2, hb2]
      have hxor : a ^^^ b = 2 * ((a / 2) ^^^ (b / 2)) + ((a % 2) ^^^ (b % 2)) := by
        apply Nat.eq_of_testBit_eq
        intro i
        cases i with
        | zero =>
          rw [Nat.testBit_xor, Nat.testBit_zero, Nat.testBit_zero, Nat.testBit_zero]
          have hmod : (2 * (a / 2 ^^^ b / 2) + (a % 2 ^^^ b % 2)) % 2 = (a % 2 ^^^ b % 2) := by
            omega
          rw [hmod]
          rcases Nat.mod_two_eq_zero_or_one a with ha2 | ha2 <;>
          rcases Nat.mod_two_eq_zero_or_one b with hb2 | hb2 <;>
          simp [ha2, hb2]
        | succ k =>
          have hdiv2 : (2 * (a / 2 ^^^ b / 2) + (a % 2 ^^^ b % 2)) / 2 = a / 2 ^^^ b / 2 := by
            omega
          rw [Nat.testBit_xor, Nat.testBit_succ, Nat.testBit_succ, Nat.testBit_succ, hdiv2,
              Nat.testBit_xor]
      have hand : a &&& b = 2 * ((a / 2) &&& (b / 2)) + ((a % 2) &&& (b % 2)) := by
        apply Nat.eq_of_testBit_eq
        intro i
        cases i with
        | zero =>
          rw [Nat.testBit_and, Nat.testBit_zero, Nat.testBit_zero, Nat.testBit_zero]
          have hmod : (2 * (a / 2 &&& b / 2) + (a % 2 &&& b % 2)) % 2 = (a % 2 &&& b % 2) := by
            omega
          rw [hmod]
          rcases Nat.mod_two_eq_zero_or_one a with ha2 | ha2 <;>
          rcases Nat.mod_two_eq_zero_or_one b with hb2 | hb2 <;>
          simp [ha2, hb2]
        | succ k =>
          have hdiv2 : (2 * (a / 2 &&& b / 2) + (a % 2 &&& b % 2)) / 2 = a / 2 &&& b / 2 := by
            omega
          rw [Nat.testBit_and, Nat.testBit_succ, Nat.testBit_succ, Nat.testBit_succ, hdiv2,
              Nat.testBit_and]
      have hlow : (a % 2 ^^^ b % 2) + 2 * (a % 2 &&& b % 2) = a % 2 + b % 2 := by
        rcases Nat.mod_two_eq_zero_or_one a with ha2 | ha2 <;>
        rcases Nat.mod_two_eq_zero_or_one b with hb2 | hb2 <;>
        simp [ha2, hb2]
      omega

/-- Hacker's Delight carry-save identity: `(x ^^^ y) + ((x &&& y) <<< 1) = x + y`. -/
theorem xor_add_and_shl {w : Nat} (x y : BitVec w) :
    (x ^^^ y) + ((x &&& y) <<< 1) = x + y := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_add, BitVec.toNat_add, BitVec.toNat_xor,
      BitVec.toNat_shiftLeft, BitVec.toNat_and, Nat.shiftLeft_eq, Nat.pow_one]
  rw [Nat.add_mod_mod]
  have h := nat_xor_add_two_mul_and x.toNat y.toNat
  have hcomm : (x.toNat &&& y.toNat) * 2 = 2 * (x.toNat &&& y.toNat) := Nat.mul_comm _ 2
  rw [hcomm, h]

/-- Rewrite disjoint bitwise OR (`x &&& y = 0`) as bitvector addition `x + y`. -/
theorem or_eq_add_of_and_eq_zero {w : Nat} {x y : BitVec w} (h : x &&& y = 0#w) :
    x ||| y = x + y := by
  have hxor : x ||| y = x ^^^ y := by
    apply BitVec.eq_of_getLsbD_eq
    intro i _
    have hbit : (x &&& y).getLsbD i = false := by rw [h]; exact BitVec.getLsbD_zero
    rw [BitVec.getLsbD_and] at hbit
    rw [BitVec.getLsbD_or, BitVec.getLsbD_xor]
    cases hx : x.getLsbD i <;> cases hy : y.getLsbD i <;> simp_all
  have hshl : (x &&& y) <<< 1 = 0#w := by rw [h]; simp
  rw [hxor, ← xor_add_and_shl x y, hshl, BitVec.add_zero]

/-- Rewrite bitvector addition of disjoint bitmasks (`x &&& y = 0`) as bitwise OR `x ||| y`. -/
theorem add_eq_or_of_and_eq_zero {w : Nat} {x y : BitVec w} (h : x &&& y = 0#w) :
    x + y = x ||| y :=
  (or_eq_add_of_and_eq_zero h).symm

/-- `BitVec.toNat` of a disjoint bitwise OR equals `x.toNat + y.toNat` when it does not wrap. -/
theorem toNat_or_eq_add_of_and_eq_zero {w : Nat} {x y : BitVec w}
    (h : x &&& y = 0#w) (hlt : x.toNat + y.toNat < 2 ^ w) :
    (x ||| y).toNat = x.toNat + y.toNat := by
  rw [or_eq_add_of_and_eq_zero h, BitVec.toNat_add, Nat.mod_eq_of_lt hlt]

/-- Bitwise AND plus bitwise OR equals bitvector addition: `(x &&& y) + (x ||| y) = x + y`. -/
theorem and_add_or {w : Nat} (x y : BitVec w) :
    (x &&& y) + (x ||| y) = x + y := by
  have hdisj : (x ^^^ y) &&& (x &&& y) = 0#w := by
    apply BitVec.eq_of_getLsbD_eq
    intro i _
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_xor, BitVec.getLsbD_zero]
    cases x.getLsbD i <;> cases y.getLsbD i <;> rfl
  have hor : x ||| y = (x ^^^ y) ||| (x &&& y) := by
    apply BitVec.eq_of_getLsbD_eq
    intro i _
    simp only [BitVec.getLsbD_or, BitVec.getLsbD_xor, BitVec.getLsbD_and]
    cases x.getLsbD i <;> cases y.getLsbD i <;> rfl
  have hshl : (x &&& y) + (x &&& y) = (x &&& y) <<< 1 := by
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_add, BitVec.toNat_shiftLeft, Nat.shiftLeft_eq, Nat.pow_one]
    congr 1; omega
  rw [hor, or_eq_add_of_and_eq_zero hdisj, BitVec.add_comm (x &&& y),
      BitVec.add_assoc, hshl, xor_add_and_shl]

/-- Bitwise OR plus bitwise AND equals bitvector addition: `(x ||| y) + (x &&& y) = x + y`. -/
theorem or_add_and {w : Nat} (x y : BitVec w) :
    (x ||| y) + (x &&& y) = x + y := by
  rw [BitVec.add_comm, and_add_or]

/-- Recombine a bitvector split by complementary bitmasks: `(x &&& ~~~m) + (x &&& m) = x`. -/
theorem and_not_mask_add_and_mask {w : Nat} (x m : BitVec w) :
    (x &&& ~~~m) + (x &&& m) = x := by
  have hdisj : (x &&& ~~~m) &&& (x &&& m) = 0#w := by
    apply BitVec.eq_of_getLsbD_eq
    intro i _
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_not, BitVec.getLsbD_zero]
    cases x.getLsbD i <;> cases m.getLsbD i <;> simp
  rw [add_eq_or_of_and_eq_zero hdisj]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_not, hi, decide_true,
    Bool.true_and]
  cases x.getLsbD i <;> cases m.getLsbD i <;> rfl

/-- Recombine a bitvector split by complementary bitmasks: `(x &&& m) + (x &&& ~~~m) = x`. -/
theorem and_mask_add_and_not_mask {w : Nat} (x m : BitVec w) :
    (x &&& m) + (x &&& ~~~m) = x := by
  rw [BitVec.add_comm, and_not_mask_add_and_mask]

/-- Recombine `(x &&& m₁) + (x &&& m₂) = x` given complementary bitmasks `m₁ = ~~~m₂`. -/
theorem and_add_and_of_complement {w : Nat} (x m₁ m₂ : BitVec w) (h : m₁ = ~~~m₂) :
    (x &&& m₁) + (x &&& m₂) = x := by
  rw [h, and_not_mask_add_and_mask]

/-! ## 4. Power-of-Two Mask ↔ `mod` / `div` / Bit-Test / Disjointness Bridges -/

/-- Masking low `k` bits with `2 ^ k - 1` computes `x.toNat % 2 ^ k` (bitmask to modulo). -/
theorem toNat_and_two_pow_sub_one {w k : Nat} (x : BitVec w) (hk : k ≤ w) :
    (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = x.toNat % 2 ^ k := by
  rw [BitVec.toNat_and, BitVec.toNat_ofNat]
  have hlt : 2 ^ k - 1 < 2 ^ w := by
    have hpow : 2 ^ k ≤ 2 ^ w := Nat.pow_le_pow_right (by decide) hk
    have hpos : 0 < 2 ^ k := Nat.two_pow_pos k
    omega
  rw [Nat.mod_eq_of_lt hlt, Nat.and_two_pow_sub_one_eq_mod]

/-- Masking on the right with `m = 2 ^ k - 1` computes `x.toNat % 2 ^ k`. -/
theorem toNat_and_two_pow_sub_one_eq {w k : Nat} (x m : BitVec w) (hk : k ≤ w)
    (hm : m = BitVec.ofNat w (2 ^ k - 1)) :
    (x &&& m).toNat = x.toNat % 2 ^ k := by
  rw [hm, toNat_and_two_pow_sub_one x hk]

/-- Masking on the left with `m = 2 ^ k - 1` computes `x.toNat % 2 ^ k`. -/
theorem toNat_two_pow_sub_one_and_eq {w k : Nat} (m x : BitVec w) (hk : k ≤ w)
    (hm : m = BitVec.ofNat w (2 ^ k - 1)) :
    (m &&& x).toNat = x.toNat % 2 ^ k := by
  rw [BitVec.and_comm, toNat_and_two_pow_sub_one_eq x m hk hm]

/-- Clearing low `k` bits with `~~~(2 ^ k - 1)` aligns down to `(x.toNat / 2 ^ k) * 2 ^ k`. -/
theorem toNat_and_not_two_pow_sub_one {w k : Nat} (x : BitVec w) (hk : k ≤ w) :
    (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat = (x.toNat / 2 ^ k) * 2 ^ k := by
  have hsum : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))) + (x &&& BitVec.ofNat w (2 ^ k - 1)) = x :=
    and_not_mask_add_and_mask x (BitVec.ofNat w (2 ^ k - 1))
  have hlt : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat +
      (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat < 2 ^ w := by
    have hdisj_nat : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat +
        (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = x.toNat := by
      have h1 : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat &&&
          (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = 0 := by
        rw [← BitVec.toNat_and]
        have hz : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))) &&&
            (x &&& BitVec.ofNat w (2 ^ k - 1)) = 0#w := by
          apply BitVec.eq_of_getLsbD_eq
          intro i _
          simp only [BitVec.getLsbD_and, BitVec.getLsbD_not, BitVec.getLsbD_zero]
          cases x.getLsbD i <;> cases (BitVec.ofNat w (2 ^ k - 1)).getLsbD i <;> simp
        rw [hz]; rfl
      have h2 := nat_xor_add_two_mul_and
        (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat
        (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat
      rw [h1, Nat.mul_zero, Nat.add_zero] at h2
      rw [← h2, ← BitVec.toNat_xor]
      congr 1
      apply BitVec.eq_of_getLsbD_eq
      intro i hi
      simp only [BitVec.getLsbD_xor, BitVec.getLsbD_and, BitVec.getLsbD_not, hi, decide_true,
        Bool.true_and]
      cases x.getLsbD i <;> cases (BitVec.ofNat w (2 ^ k - 1)).getLsbD i <;> rfl
    rw [hdisj_nat]; exact x.isLt
  have hnat := congrArg BitVec.toNat hsum
  rw [BitVec.toNat_add, Nat.mod_eq_of_lt hlt, toNat_and_two_pow_sub_one x hk] at hnat
  have hdiv := Nat.div_add_mod x.toNat (2 ^ k)
  rw [Nat.mul_comm] at hdiv
  omega

/-- Clearing low `k` bits on the right with `m = ~~~(2 ^ k - 1)` aligns down to `(x.toNat / 2 ^ k) * 2 ^ k`. -/
theorem toNat_and_not_two_pow_sub_one_eq {w k : Nat} (x m : BitVec w) (hk : k ≤ w)
    (hm : m = ~~~(BitVec.ofNat w (2 ^ k - 1))) :
    (x &&& m).toNat = (x.toNat / 2 ^ k) * 2 ^ k := by
  rw [hm, toNat_and_not_two_pow_sub_one x hk]

/-- Clearing low `k` bits on the left with `m = ~~~(2 ^ k - 1)` aligns down to `(x.toNat / 2 ^ k) * 2 ^ k`. -/
theorem toNat_not_two_pow_sub_one_and_eq {w k : Nat} (m x : BitVec w) (hk : k ≤ w)
    (hm : m = ~~~(BitVec.ofNat w (2 ^ k - 1))) :
    (m &&& x).toNat = (x.toNat / 2 ^ k) * 2 ^ k := by
  rw [BitVec.and_comm, toNat_and_not_two_pow_sub_one_eq x m hk hm]

/-- Testing a single power-of-two bitmask `x &&& 2 ^ k != 0` equals `x.getLsbD k`. -/
theorem bne_zero_and_two_pow {w k : Nat} (x : BitVec w) (hk : k < w) :
    (x &&& BitVec.ofNat w (2 ^ k) != 0#w) = x.getLsbD k := by
  apply Bool.eq_iff_iff.mpr
  rw [bne_iff_ne]
  constructor
  · intro hne
    cases hf : x.getLsbD k
    · exfalso
      apply hne
      apply BitVec.eq_of_getLsbD_eq
      intro i hi
      simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, Nat.zero_testBit, hi, decide_true,
        Bool.true_and, Nat.testBit_two_pow]
      by_cases hik : k = i
      · subst hik; simp [hf]
      · simp [hik]
    · rfl
  · intro htrue heq
    have hbit := congrArg (fun v => v.getLsbD k) heq
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, Nat.zero_testBit, hk, decide_true,
      Bool.true_and, Nat.testBit_two_pow, htrue] at hbit
    exact Bool.noConfusion hbit

/-- Testing `x &&& m != 0` for a single-bit mask `m = 2 ^ k` equals `x.getLsbD k`. -/
theorem bne_zero_and_two_pow_eq {w k : Nat} (x m : BitVec w) (hk : k < w)
    (hm : m = BitVec.ofNat w (2 ^ k)) :
    (x &&& m != 0#w) = x.getLsbD k := by
  rw [hm, bne_zero_and_two_pow x hk]

/-- Testing `m &&& x != 0` for a single-bit mask `m = 2 ^ k` equals `x.getLsbD k`. -/
theorem bne_zero_two_pow_and_eq {w k : Nat} (m x : BitVec w) (hk : k < w)
    (hm : m = BitVec.ofNat w (2 ^ k)) :
    (m &&& x != 0#w) = x.getLsbD k := by
  rw [BitVec.and_comm, bne_zero_and_two_pow_eq x m hk hm]

/-- Testing a single power-of-two bitmask `x &&& 2 ^ k == 0` equals `!x.getLsbD k`. -/
theorem beq_zero_and_two_pow {w k : Nat} (x : BitVec w) (hk : k < w) :
    (x &&& BitVec.ofNat w (2 ^ k) == 0#w) = !x.getLsbD k := by
  have h := bne_zero_and_two_pow x hk
  simp only [bne] at h
  cases hx : (x &&& BitVec.ofNat w (2 ^ k) == 0#w) <;> simp_all

/-- Testing `x &&& m == 0` for a single-bit mask `m = 2 ^ k` equals `!x.getLsbD k`. -/
theorem beq_zero_and_two_pow_eq {w k : Nat} (x m : BitVec w) (hk : k < w)
    (hm : m = BitVec.ofNat w (2 ^ k)) :
    (x &&& m == 0#w) = !x.getLsbD k := by
  rw [hm, beq_zero_and_two_pow x hk]

/-- Testing `m &&& x == 0` for a single-bit mask `m = 2 ^ k` equals `!x.getLsbD k`. -/
theorem beq_zero_two_pow_and_eq {w k : Nat} (m x : BitVec w) (hk : k < w)
    (hm : m = BitVec.ofNat w (2 ^ k)) :
    (m &&& x == 0#w) = !x.getLsbD k := by
  rw [BitVec.and_comm, beq_zero_and_two_pow_eq x m hk hm]

/-- Bitmask `x &&& 2 ^ k` vanishes when bit `k` is clear (`(x.toNat / 2 ^ k) % 2 = 0`). -/
theorem and_two_pow_eq_zero_of_div_mod {w k : Nat} {x m : BitVec w} (hk : k < w)
    (hm : m = BitVec.ofNat w (2 ^ k)) (h : (x.toNat / 2 ^ k) % 2 = 0) :
    x &&& m = 0#w := by
  rw [hm]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, hi, decide_true,
    Bool.true_and, Nat.testBit_two_pow]
  by_cases hik : k = i
  · subst hik
    have htb : x.getLsbD k = false := by
      rw [BitVec.getLsbD_eq_getElem hk, BitVec.getElem_eq_testBit_toNat,
          Nat.testBit_eq_decide_div_mod_eq]
      simp [h]
    simp [htb]
  · simp [hik]

/-- Bitwise AND vanishes when `x` is `2 ^ k`-aligned (`x.toNat % 2 ^ k = 0`) and `m.toNat < 2 ^ k`. -/
theorem and_eq_zero_of_mod_two_pow {w k : Nat} {x m : BitVec w}
    (hdiv : x.toNat % 2 ^ k = 0) (hm : m.toNat < 2 ^ k) :
    x &&& m = 0#w := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_zero]
  by_cases hik : i < k
  · have hxb : x.getLsbD i = false := by
      rw [BitVec.getLsbD_eq_getElem hi, BitVec.getElem_eq_testBit_toNat]
      have hmod : (x.toNat % 2 ^ k).testBit i = x.toNat.testBit i := by
        rw [Nat.testBit_mod_two_pow, decide_eq_true hik, Bool.true_and]
      rw [← hmod, hdiv]
      exact Nat.zero_testBit i
    simp [hxb]
  · have hmb : m.getLsbD i = false := by
      rw [BitVec.getLsbD_eq_getElem hi, BitVec.getElem_eq_testBit_toNat]
      apply Nat.testBit_lt_two_pow
      exact Nat.lt_of_lt_of_le hm (Nat.pow_le_pow_right (by decide) (by omega))
    simp [hmb]

/-- Bitwise AND with a left-shifted value `y <<< k` vanishes when `x.toNat < 2 ^ k` (shift disjointness). -/
theorem and_shiftLeft_eq_zero_of_lt {w k : Nat} {x y : BitVec w} (hx : x.toNat < 2 ^ k) :
    x &&& (y <<< k) = 0#w := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_zero, hi, decide_true,
    Bool.true_and]
  by_cases hik : i < k
  · simp [hik]
  · have hxb : x.getLsbD i = false := by
      rw [BitVec.getLsbD_eq_getElem hi, BitVec.getElem_eq_testBit_toNat]
      apply Nat.testBit_lt_two_pow
      exact Nat.lt_of_lt_of_le hx (Nat.pow_le_pow_right (by decide) (by omega))
    simp [hxb]

/-- Bitwise AND of a left-shifted value `x <<< k` with `y` vanishes when `y.toNat < 2 ^ k`. -/
theorem shiftLeft_and_eq_zero_of_lt {w k : Nat} {x y : BitVec w} (hy : y.toNat < 2 ^ k) :
    (x <<< k) &&& y = 0#w := by
  rw [BitVec.and_comm]
  exact and_shiftLeft_eq_zero_of_lt hy

/-- Bitwise AND of `BitVec.ofNat w a` with `y <<< k` vanishes when `a < 2 ^ k`. -/
theorem ofNat_and_shiftLeft_eq_zero {w a k : Nat} {y : BitVec w} (ha : a < 2 ^ k) :
    BitVec.ofNat w a &&& (y <<< k) = 0#w := by
  apply and_shiftLeft_eq_zero_of_lt
  rw [BitVec.toNat_ofNat]
  exact Nat.lt_of_le_of_lt (Nat.mod_le a (2 ^ w)) ha

/-! ## 5. Widening Multiplication & `Nat` Div/Mod Bridges -/

/-- Widening unsigned multiplication (`setWidth v`, `2 * w ≤ v`) does not overflow `BitVec.toNat`. -/
theorem toNat_mul_setWidth_of_le {w v : Nat} (x y : BitVec w) (h : 2 * w ≤ v) :
    (x.setWidth v * y.setWidth v).toNat = x.toNat * y.toNat := by
  rw [BitVec.toNat_mul,
      BitVec.toNat_setWidth_of_le (by omega),
      BitVec.toNat_setWidth_of_le (by omega)]
  apply Nat.mod_eq_of_lt
  have h1 : x.toNat * y.toNat < 2 ^ w * 2 ^ w := Nat.mul_lt_mul_of_lt_of_lt x.isLt y.isLt
  have h2 : 2 ^ w * 2 ^ w = 2 ^ (2 * w) := by
    rw [← Nat.pow_add]; congr 1; omega
  have h3 : 2 ^ (2 * w) ≤ 2 ^ v := Nat.pow_le_pow_right (by decide) h
  omega

/-- Double-width unsigned multiplication (`setWidth (2 * w)`) equals exact `Nat` product `x.toNat * y.toNat`. -/
theorem toNat_mul_setWidth_double {w : Nat} (x y : BitVec w) :
    (x.setWidth (2 * w) * y.setWidth (2 * w)).toNat = x.toNat * y.toNat :=
  toNat_mul_setWidth_of_le x y (Nat.le_refl _)

/-- High-half unsigned multiply (`UMULH` / widening product shifted right by `w`) equals `x.toNat * y.toNat / 2 ^ w`. -/
theorem toNat_umulh_of_le {w v : Nat} (x y : BitVec w) (h : 2 * w ≤ v) :
    (((x.setWidth v * y.setWidth v) >>> w).setWidth w).toNat = x.toNat * y.toNat / 2 ^ w := by
  rw [BitVec.toNat_setWidth, BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow,
      toNat_mul_setWidth_of_le x y h]
  apply Nat.mod_eq_of_lt
  rw [Nat.div_lt_iff_lt_mul (Nat.two_pow_pos w)]
  exact Nat.mul_lt_mul_of_lt_of_lt x.isLt y.isLt

/-- Commute `Nat` division and modulo: `(x / a) % b = (x % (a * b)) / a`. -/
theorem nat_div_mod_eq_mod_div (x a b : Nat) :
    (x / a) % b = (x % (a * b)) / a := by
  by_cases ha : a = 0
  · subst ha; simp
  · by_cases hb : b = 0
    · subst hb; simp
    · have haPos : 0 < a := Nat.pos_of_ne_zero ha
      have hbPos : 0 < b := Nat.pos_of_ne_zero hb
      have h1 := Nat.div_add_mod x (a * b)
      have hrew : x = a * (b * (x / (a * b))) + x % (a * b) := by
        have hassoc : a * b * (x / (a * b)) = a * (b * (x / (a * b))) := Nat.mul_assoc a b _
        omega
      have hdiv : x / a = b * (x / (a * b)) + (x % (a * b)) / a := by
        conv => lhs; rw [hrew]
        rw [Nat.mul_add_div haPos]
      have hlt : (x % (a * b)) / a < b := by
        rw [Nat.div_lt_iff_lt_mul haPos]
        exact Nat.lt_of_lt_of_eq (Nat.mod_lt x (Nat.mul_pos haPos hbPos)) (Nat.mul_comm a b)
      rw [hdiv, Nat.mul_add_mod, Nat.mod_eq_of_lt hlt]

end Carbon.BV

end

/-! ## 6. `MetaM` Concrete-Mask & Complement Simprocs -/

public meta section

namespace Carbon.BV

open Lean Meta Simp

/-- Construct a kernel-checked proof of a decidable ground proposition via `of_decide_eq_true rfl`
    (zero `ofReduceBool`, standard axioms only). -/
def mkKernelDecideProof (prop : Expr) : MetaM Expr := do
  let inst ← synthInstance (mkApp (mkConst ``Decidable) prop)
  let decApp := mkApp2 (mkConst ``decide) prop inst
  let eqTy ← mkEq decApp (mkConst ``Bool.true)
  let eqPrf ← mkExpectedTypeHint (← mkEqRefl (mkConst ``Bool.true)) eqTy
  return mkApp3 (mkConst ``of_decide_eq_true) prop inst eqPrf

/-- Construct `decide prop` with its synthesized `Decidable` instance attached. -/
def mkDecideExpr (prop : Expr) : MetaM Expr := do
  let inst ← synthInstance (mkApp (mkConst ``Decidable) prop)
  return mkApp2 (mkConst ``decide) prop inst

/-- Evaluate a concrete `BitVec` literal expression, including unary `~~~` over literals,
    without invoking full WHNF reduction on symbolic subterms. -/
partial def evalConcreteBV? (e : Expr) : MetaM (Option (Sigma BitVec)) := do
  if let some v ← getBitVecValue? e then
    return some v
  if e.isAppOfArity ``Complement.complement 3 then
    if let some ⟨w, bv⟩ ← evalConcreteBV? e.appArg! then
      return some ⟨w, ~~~bv⟩
  if e.isAppOfArity ``BitVec.not 2 then
    if let some ⟨w, bv⟩ ← evalConcreteBV? e.appArg! then
      return some ⟨w, ~~~bv⟩
  return none

/-- If `n = 2^k - 1` for `k ≤ w`, return `some k`. -/
def isPow2SubOne? (w n : Nat) : Option Nat :=
  let m := n + 1
  if m > 0 && (m &&& n) == 0 then
    let k := m.log2
    if k ≤ w && (1 <<< k) - 1 == n then some k else none
  else none

/-- If `n = (2^w - 1) ^^^ (2^k - 1)` (i.e. `~~~(2^k - 1)` in `BitVec w`) for `k ≤ w`,
    return `some k`. -/
def isNotPow2SubOne? (w n : Nat) : Option Nat :=
  let full := (1 <<< w) - 1
  if n ≤ full then
    isPow2SubOne? w (full - n)
  else none

/-- If `n = 2^k` for `k < w`, return `some k`. -/
def isSingleBit? (w n : Nat) : Option Nat :=
  if n > 0 && (n &&& (n - 1)) == 0 then
    let k := n.log2
    if k < w && (1 <<< k) == n then some k else none
  else none

/-- Match a `BitVec` bitwise-AND expression `a &&& b` (either `HAnd.hAnd` or `BitVec.and`). -/
def matchBvAnd? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HAnd.hAnd 6 then
    some (e.getArg! 4, e.getArg! 5)
  else if e.isAppOfArity ``BitVec.and 3 then
    some (e.getArg! 1, e.getArg! 2)
  else none

/-- Match a `BitVec` addition expression `a + b` (either `HAdd.hAdd` or `BitVec.add`). -/
def matchBvAdd? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HAdd.hAdd 6 then
    some (e.getArg! 4, e.getArg! 5)
  else if e.isAppOfArity ``BitVec.add 3 then
    some (e.getArg! 1, e.getArg! 2)
  else none

/-- Helper: rewrite `(x &&& mask).toNat` when `mask` is concrete `2^k - 1` or `~~~(2^k - 1)`. -/
private def reduceMaskToNat (w : Nat) (x mask : Expr) (maskVal : Nat) (maskOnRight : Bool) :
    MetaM (Option Simp.Step) := do
  let wExpr := mkNatLit w
  if let some k := isPow2SubOne? w maskVal then
    let kExpr := mkNatLit k
    let hk ← mkKernelDecideProof (← mkAppM ``LE.le #[kExpr, wExpr])
    let twoPowSubOne ← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr], mkNatLit 1]
    let targetMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr twoPowSubOne
    let hm ← mkKernelDecideProof (← mkEq mask targetMask)
    let thm := if maskOnRight then ``toNat_and_two_pow_sub_one_eq else ``toNat_two_pow_sub_one_and_eq
    let args := if maskOnRight then #[wExpr, kExpr, x, mask, hk, hm] else #[wExpr, kExpr, mask, x, hk, hm]
    let prf := mkAppN (mkConst thm) args
    let xToNat := mkApp2 (mkConst ``BitVec.toNat) wExpr x
    let powExpr ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
    let resExpr ← mkAppM ``HMod.hMod #[xToNat, powExpr]
    return some (.visit { expr := resExpr, proof? := some prf })
  if let some k := isNotPow2SubOne? w maskVal then
    let kExpr := mkNatLit k
    let hk ← mkKernelDecideProof (← mkAppM ``LE.le #[kExpr, wExpr])
    let twoPowSubOne ← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr], mkNatLit 1]
    let innerMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr twoPowSubOne
    let targetMask ← mkAppM ``Complement.complement #[innerMask]
    let hm ← mkKernelDecideProof (← mkEq mask targetMask)
    let thm := if maskOnRight then ``toNat_and_not_two_pow_sub_one_eq else ``toNat_not_two_pow_sub_one_and_eq
    let args := if maskOnRight then #[wExpr, kExpr, x, mask, hk, hm] else #[wExpr, kExpr, mask, x, hk, hm]
    let prf := mkAppN (mkConst thm) args
    let xToNat := mkApp2 (mkConst ``BitVec.toNat) wExpr x
    let powExpr ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
    let divExpr ← mkAppM ``HDiv.hDiv #[xToNat, powExpr]
    let resExpr ← mkAppM ``HMul.hMul #[divExpr, powExpr]
    return some (.visit { expr := resExpr, proof? := some prf })
  return none

/-- Simproc: rewrite `(x &&& mask).toNat` to `x.toNat % 2^k` or `(x.toNat / 2^k) * 2^k`
    for concrete power-of-two / alignment masks. -/
simproc_decl bvMaskToNatSimproc (BitVec.toNat _) := fun e => do
  unless e.isAppOfArity ``BitVec.toNat 2 do return .continue
  let arg := e.appArg!
  let some (lhs, rhs) := matchBvAnd? arg | return .continue
  if let some ⟨w, bv⟩ ← evalConcreteBV? rhs then
    if let some step ← reduceMaskToNat w lhs rhs bv.toNat true then
      return step
  if let some ⟨w, bv⟩ ← evalConcreteBV? lhs then
    if let some step ← reduceMaskToNat w rhs lhs bv.toNat false then
      return step
  return .continue

/-- Simproc: rewrite `(x &&& m₁) + (x &&& m₂)` to `x` when `m₁` and `m₂` are concrete
    bitwise complements. -/
simproc_decl bvComplementAddSimproc (_ + _) := fun e => do
  let some (lhs, rhs) := matchBvAdd? e | return .continue
  let some (x1, m1) := matchBvAnd? lhs | return .continue
  let some (x2, m2) := matchBvAnd? rhs | return .continue
  let some ⟨w1, bv1⟩ ← evalConcreteBV? m1 | return .continue
  let some ⟨w2, bv2⟩ ← evalConcreteBV? m2 | return .continue
  unless w1 == w2 do return .continue
  let full := (1 <<< w1) - 1
  unless bv1.toNat + bv2.toNat == full && (bv1.toNat &&& bv2.toNat) == 0 do return .continue
  unless (← isDefEq x1 x2) do return .continue
  let wExpr := mkNatLit w1
  let compM2 ← mkAppM ``Complement.complement #[m2]
  let hcomp ← mkKernelDecideProof (← mkEq m1 compM2)
  let prf := mkAppN (mkConst ``and_add_and_of_complement) #[wExpr, x1, m1, m2, hcomp]
  return .visit { expr := x1, proof? := some prf }

/-- Helper for single-bit test simprocs `(x &&& 2^k != 0#w)` and `(x &&& 2^k == 0#w)`. -/
private def reduceSingleBitTest (lhs rhs : Expr) (isBne : Bool) : MetaM (Option Simp.Step) := do
  let some ⟨w0, bv0⟩ ← evalConcreteBV? rhs | return none
  unless bv0.toNat == 0 do return none
  let some (a, b) := matchBvAnd? lhs | return none
  let handle := fun (w : Nat) (x mask : Expr) (maskVal : Nat) (maskOnRight : Bool) => do
    unless w == w0 do return none
    let some k := isSingleBit? w maskVal | return none
    let wExpr := mkNatLit w
    let kExpr := mkNatLit k
    let hk ← mkKernelDecideProof (← mkAppM ``LT.lt #[kExpr, wExpr])
    let powExpr ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
    let targetMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr powExpr
    let hm ← mkKernelDecideProof (← mkEq mask targetMask)
    let thm := match isBne, maskOnRight with
      | true, true => ``bne_zero_and_two_pow_eq
      | true, false => ``bne_zero_two_pow_and_eq
      | false, true => ``beq_zero_and_two_pow_eq
      | false, false => ``beq_zero_two_pow_and_eq
    let args := if maskOnRight then #[wExpr, kExpr, x, mask, hk, hm] else #[wExpr, kExpr, mask, x, hk, hm]
    let prf := mkAppN (mkConst thm) args
    let bitExpr := mkApp3 (mkConst ``BitVec.getLsbD) wExpr x kExpr
    let resExpr := if isBne then bitExpr else mkApp (mkConst ``Bool.not) bitExpr
    return some (.visit { expr := resExpr, proof? := some prf })
  if let some ⟨w, bv⟩ ← evalConcreteBV? b then
    if let some step ← handle w a b bv.toNat true then return some step
  if let some ⟨w, bv⟩ ← evalConcreteBV? a then
    if let some step ← handle w b a bv.toNat false then return some step
  return none

/-- Simproc: rewrite `(x &&& mask != 0#w)` to `x.getLsbD k` when `mask = 2^k` (`k < w`). -/
simproc_decl bvSingleBitBneSimproc (_ != _) := fun e => do
  unless e.isAppOfArity ``bne 4 do return .continue
  let some step ← reduceSingleBitTest (e.getArg! 2) (e.getArg! 3) true | return .continue
  return step

/-- Simproc: rewrite `(x &&& mask == 0#w)` to `!x.getLsbD k` when `mask = 2^k` (`k < w`). -/
simproc_decl bvSingleBitBeqSimproc (_ == _) := fun e => do
  unless e.isAppOfArity ``BEq.beq 4 do return .continue
  let some step ← reduceSingleBitTest (e.getArg! 2) (e.getArg! 3) false | return .continue
  return step

/-- Simproc: fold `(lit#w).toNat` on concrete `BitVec` literals (including `OfNat.ofNat` and
    `~~~lit`) to a concrete `Nat` literal via kernel-checked `decide`. -/
simproc_decl bvToNatLitSimproc (BitVec.toNat _) := fun e => do
  unless e.isAppOfArity ``BitVec.toNat 2 do return .continue
  let some ⟨_, bv⟩ ← evalConcreteBV? e.appArg! | return .continue
  let resExpr := mkNatLit bv.toNat
  let prf ← mkKernelDecideProof (← mkEq e resExpr)
  return .done { expr := resExpr, proof? := some prf }

/-- Match `~~~y` (`Complement.complement` or `BitVec.not`). -/
private def matchBvNot? (e : Expr) : Option Expr :=
  if e.isAppOfArity ``Complement.complement 3 then some e.appArg!
  else if e.isAppOfArity ``BitVec.not 2 then some e.appArg!
  else none

/-- Match `x.signExtend v`. -/
private def matchSignExtend? (e : Expr) : Option (Expr × Expr × Expr) :=
  if e.isAppOfArity ``BitVec.signExtend 3 then
    some (e.getArg! 0, e.getArg! 1, e.getArg! 2)
  else none

/-- Match `x.setWidth v` or `x.zeroExtend v` or `x.truncate v`, returning `(wExpr, vExpr, x)`. -/
private def matchSetWidth? (e : Expr) : Option (Expr × Expr × Expr) :=
  if e.isAppOfArity ``BitVec.setWidth 3 then
    some (e.getArg! 0, e.getArg! 1, e.getArg! 2)
  else if e.isAppOfArity ``BitVec.zeroExtend 3 then
    some (e.getArg! 0, e.getArg! 1, e.getArg! 2)
  else if e.isAppOfArity ``BitVec.truncate 3 then
    some (e.getArg! 0, e.getArg! 1, e.getArg! 2)
  else none

/-- Match `a * b` (`HMul.hMul` or `BitVec.mul`). -/
private def matchBvMul? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HMul.hMul 6 then some (e.getArg! 4, e.getArg! 5)
  else if e.isAppOfArity ``BitVec.mul 3 then some (e.getArg! 1, e.getArg! 2)
  else none

/-- Match `a >>> k` (`HShiftRight.hShiftRight` or `BitVec.ushiftRight`). -/
private def matchBvUShiftRight? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HShiftRight.hShiftRight 6 then some (e.getArg! 4, e.getArg! 5)
  else if e.isAppOfArity ``BitVec.ushiftRight 3 then some (e.getArg! 1, e.getArg! 2)
  else none

/-- Simproc: rewrite `(1#(w+1) + ((~~~y).signExtend (w+1) + x.signExtend (w+1))).msb` to
    `BitVec.slt x y` and the `setWidth`/`zeroExtend` variant to `decide (y ≤ x)` for any
    concrete width `w` (bypassing simp discrimination-tree mismatch between `65` and `64 + 1`). -/
simproc_decl bvAddWithCarryMsbSimproc (BitVec.msb _) := fun e => do
  unless e.isAppOfArity ``BitVec.msb 2 do return .continue
  let some (cin, inner) := matchBvAdd? e.appArg! | return .continue
  let some ⟨v, cinBv⟩ ← evalConcreteBV? cin | return .continue
  unless cinBv.toNat == 1 && v ≥ 1 do return .continue
  let some (a, b) := matchBvAdd? inner | return .continue
  -- Case 1: signed `signExtend` (`slt`)
  if let some (waE, vaE, aArg) := matchSignExtend? a then
    if let some (wbE, vbE, bArg) := matchSignExtend? b then
      let some wa ← getNatValue? waE | return .continue
      let some wb ← getNatValue? wbE | return .continue
      let some va ← getNatValue? vaE | return .continue
      let some vb ← getNatValue? vbE | return .continue
      if wa == wb && va == v && vb == v && v == wa + 1 && wa > 0 then
        let wExpr := mkNatLit wa
        let hw ← mkKernelDecideProof (← mkAppM ``LT.lt #[mkNatLit 0, wExpr])
        if let some y := matchBvNot? aArg then
          let x := bArg
          let resExpr := mkApp3 (mkConst ``BitVec.slt) wExpr x y
          let prf := mkAppN (mkConst ``addWithCarry_signExtend_not_msb) #[wExpr, x, y, hw]
          let prf ← mkExpectedTypeHint prf (← mkEq e resExpr)
          return .done { expr := resExpr, proof? := some prf }
        if let some y := matchBvNot? bArg then
          let x := aArg
          let resExpr := mkApp3 (mkConst ``BitVec.slt) wExpr x y
          let prf := mkAppN (mkConst ``addWithCarry_signExtend_not_msb_comm) #[wExpr, x, y, hw]
          let prf ← mkExpectedTypeHint prf (← mkEq e resExpr)
          return .done { expr := resExpr, proof? := some prf }
  -- Case 2: unsigned `setWidth` / `zeroExtend` (`decide (y ≤ x)`)
  if let some (waE, vaE, aArg) := matchSetWidth? a then
    if let some (wbE, vbE, bArg) := matchSetWidth? b then
      let some wa ← getNatValue? waE | return .continue
      let some wb ← getNatValue? wbE | return .continue
      let some va ← getNatValue? vaE | return .continue
      let some vb ← getNatValue? vbE | return .continue
      if wa == wb && va == v && vb == v && v == wa + 1 then
        let wExpr := mkNatLit wa
        if let some y := matchBvNot? aArg then
          let x := bArg
          let leProp ← mkAppM ``LE.le #[y, x]
          let resExpr ← mkDecideExpr leProp
          let prf := mkAppN (mkConst ``addWithCarry_setWidth_not_msb) #[wExpr, x, y]
          let prf ← mkExpectedTypeHint prf (← mkEq e resExpr)
          return .done { expr := resExpr, proof? := some prf }
        if let some y := matchBvNot? bArg then
          let x := aArg
          let leProp ← mkAppM ``LE.le #[y, x]
          let resExpr ← mkDecideExpr leProp
          let prf := mkAppN (mkConst ``addWithCarry_setWidth_not_msb_comm) #[wExpr, x, y]
          let prf ← mkExpectedTypeHint prf (← mkEq e resExpr)
          return .done { expr := resExpr, proof? := some prf }
  return .continue

/-- Simproc: rewrite `(((x.setWidth v * y.setWidth v) >>> w).setWidth w).toNat` (high multiply)
    to `x.toNat * y.toNat / 2 ^ w` when `2 * w ≤ v`. -/
simproc_decl bvUmulhToNatSimproc (BitVec.toNat _) := fun e => do
  unless e.isAppOfArity ``BitVec.toNat 2 do return .continue
  let some (_, wOutE, inner) := matchSetWidth? e.appArg! | return .continue
  let some (mulExpr, shE) := matchBvUShiftRight? inner | return .continue
  let some (lhs, rhs) := matchBvMul? mulExpr | return .continue
  let some (wxE, vxE, x) := matchSetWidth? lhs | return .continue
  let some (wyE, vyE, y) := matchSetWidth? rhs | return .continue
  let some wOut ← getNatValue? wOutE | return .continue
  let some sh ← getNatValue? shE | return .continue
  let some wx ← getNatValue? wxE | return .continue
  let some wy ← getNatValue? wyE | return .continue
  let some vx ← getNatValue? vxE | return .continue
  let some vy ← getNatValue? vyE | return .continue
  unless wOut == wx && wx == wy && sh == wx && vx == vy && 2 * wx ≤ vx do
    return .continue
  let wExpr := mkNatLit wx
  let vExpr := mkNatLit vx
  let hLe ← mkKernelDecideProof (← mkAppM ``LE.le #[← mkAppM ``HMul.hMul #[mkNatLit 2, wExpr], vExpr])
  let xNat := mkApp2 (mkConst ``BitVec.toNat) wExpr x
  let yNat := mkApp2 (mkConst ``BitVec.toNat) wExpr y
  let mulNat ← mkAppM ``HMul.hMul #[xNat, yNat]
  let powNat ← mkAppM ``HPow.hPow #[mkNatLit 2, wExpr]
  let resExpr ← mkAppM ``HDiv.hDiv #[mulNat, powNat]
  let prf := mkAppN (mkConst ``toNat_umulh_of_le) #[wExpr, vExpr, x, y, hLe]
  let prf ← mkExpectedTypeHint prf (← mkEq e resExpr)
  return .done { expr := resExpr, proof? := some prf }

end Carbon.BV

end
