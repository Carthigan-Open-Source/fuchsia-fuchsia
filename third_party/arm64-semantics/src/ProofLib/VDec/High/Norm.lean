/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.High.Fuse

/-!
# Expression & Guard Normalizer (`ProofLib.VDec.High.Norm`)

Deterministic pure-kernel normalization lemmas and the `vdec_norm` tactic backing High-IR
expression and branch-guard normalization:

1. Cast-tower and bit-width collapse (32-bit, 64-bit, and width-parametric)
2. Bit-vector algebraic identities and `allOnes` constant folding
3. `CMN` (`addPState`) equality and signed flag reductions
4. Unsigned range-shift folding (`x - c1 < c2 ↔ c1 ≤ x ∧ x < c1 + c2`, `Prop` and `Bool`)
5. Negation-push and `ite`-boolean roundtrip collapse
6. Bitfield (`UBFM` shift), single-bit mask, and `extractLsb'` normalizers
7. Unified `vdec_norm` tactic (`vdec_norm`, `vdec_norm at h`, `vdec_norm at *`)

Every proof is pure kernel-checked Lean (zero `bv_decide`, zero `native_decide`), and
`vdec_norm` never unfolds `AddWithCarry`, keeping rewriting O(1) per site.
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Carbon

/-! ## 1. Cast-Tower & Bit-Width Collapse -/

/-- `setWidth w` on a `w`-bit vector is the identity. -/
theorem setWidth_self {w : Nat} (x : BitVec w) : x.setWidth w = x :=
  BitVec.setWidth_eq x

/-- Zero-extending `0#w` to `m` bits yields `0#m`. -/
theorem zeroExtend_zero {w m : Nat} : (0#w).zeroExtend m = 0#m := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp [hi]

/-- Sign-extending `0#w` to `m` bits yields `0#m`. -/
theorem signExtend_zero {w m : Nat} : (0#w).signExtend m = 0#m := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_signExtend, hi, decide_true, Bool.true_and,
    BitVec.getLsbD_zero, BitVec.msb_zero, ite_self]

/-- Truncating `0#w` to `m` bits yields `0#m`. -/
theorem truncate_zero {w m : Nat} : (0#w).truncate m = 0#m := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp [hi]

/-- `signExtend w` on a `w`-bit vector is the identity. -/
theorem signExtend_self {w : Nat} (x : BitVec w) : x.signExtend w = x := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp [hi]

/-- Repeating `setWidth m` is idempotent. -/
theorem setWidth_setWidth_same {w m : Nat} (x : BitVec w) :
    (x.setWidth m).setWidth m = x.setWidth m :=
  BitVec.setWidth_setWidth_of_le x (Nat.le_refl m)

/-- Widening `x : BitVec w` to `m ≥ w` preserves all bits, so any outer `setWidth n` collapses. -/
theorem setWidth_setWidth_of_le_left {w m n : Nat} (x : BitVec w) (h : w ≤ m) :
    (x.setWidth m).setWidth n = x.setWidth n := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_setWidth, hi, decide_true, Bool.true_and]
  by_cases hlt : i < w
  · simp [show i < m by omega]
  · simp [BitVec.getLsbD_of_ge x i (by omega)]

/-- Nested `setWidth` collapses whenever either the outer width `n ≤ m` or the inner width `w ≤ m`. -/
theorem setWidth_setWidth_eq {w m n : Nat} (x : BitVec w) (h : n ≤ m ∨ w ≤ m) :
    (x.setWidth m).setWidth n = x.setWidth n := by
  rcases h with hnm | hwm
  · exact BitVec.setWidth_setWidth_of_le x hnm
  · exact setWidth_setWidth_of_le_left x hwm

/-- Logical right shift commutes with widening `setWidth` (`w ≤ m`). -/
theorem setWidth_ushiftRight_of_le {w m : Nat} (x : BitVec w) (k : Nat) (h : w ≤ m) :
    x.setWidth m >>> k = (x >>> k).setWidth m := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_ushiftRight, BitVec.getLsbD_setWidth, hi, decide_true, Bool.true_and]
  by_cases hlt : k + i < w
  · simp [show k + i < m by omega]
  · simp [BitVec.getLsbD_of_ge x (k + i) (by omega)]

/-- Logical right shift commutes with `zeroExtend` (`w ≤ m`). -/
theorem zeroExtend_ushiftRight_of_le {w m : Nat} (x : BitVec w) (k : Nat) (h : w ≤ m) :
    x.zeroExtend m >>> k = (x >>> k).zeroExtend m :=
  setWidth_ushiftRight_of_le x k h

/-- Truncating a 32-to-64 zero-extension recovers the original 32-bit value. -/
theorem truncate_zeroExtend_32_64 (x : BitVec 32) : (x.zeroExtend 64).truncate 32 = x :=
  setWidth_setWidth_eq x (by decide)

/-- Truncating a wider sign-extension to width `m ≤ n` equals `x.signExtend m`. -/
theorem setWidth_signExtend_of_le {w m n : Nat} (x : BitVec w) (hmn : m ≤ n) :
    (x.signExtend n).setWidth m = x.signExtend m := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_setWidth, BitVec.getLsbD_signExtend, hi,
    Nat.lt_of_lt_of_le hi hmn, decide_true, Bool.true_and]

/-- Truncating a 64-bit sign-extension to 32 bits equals sign-extending directly to 32 bits. -/
theorem truncate_signExtend_32_64 {w : Nat} (x : BitVec w) :
    (x.signExtend 64).truncate 32 = x.signExtend 32 :=
  setWidth_signExtend_of_le x (by decide)

/-- Truncating a 32-to-64 sign-extension recovers the original 32-bit value. -/
theorem truncate_signExtend_32_64_bv32 (x : BitVec 32) :
    (x.signExtend 64).truncate 32 = x := by
  rw [truncate_signExtend_32_64, signExtend_self]

/-- Widening a sign-extension (`w₁ ≤ w₂ ≤ w₃`) collapses to a single `signExtend`. -/
theorem signExtend_signExtend_of_le {w₁ w₂ w₃ : Nat} (x : BitVec w₁)
    (h₁ : w₁ ≤ w₂) (_h₂ : w₂ ≤ w₃) :
    (x.signExtend w₂).signExtend w₃ = x.signExtend w₃ := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_signExtend, hi, decide_true, Bool.true_and]
  by_cases hi₂ : i < w₂
  · simp [hi₂]
  · simp only [hi₂, ↓reduceIte, BitVec.msb_eq_getLsbD_last, BitVec.getLsbD_signExtend]
    by_cases hw₂ : w₂ = 0
    · subst hw₂
      have hw₁ : w₁ = 0 := by omega
      subst hw₁
      simp
    · have hlt : w₂ - 1 < w₂ := by omega
      by_cases hlt1 : w₂ - 1 < w₁
      · have heq : w₁ = w₂ := by omega
        subst heq
        simp [hlt, hi₂]
      · have hni : ¬ i < w₁ := by omega
        simp [hlt, hlt1, hni]

/-- Sign-extending a strictly zero-extended value (`w₁ < w₂`) equals `zeroExtend`. -/
theorem signExtend_zeroExtend_of_lt {w₁ w₂ w₃ : Nat} (x : BitVec w₁)
    (h₁ : w₁ < w₂) :
    (x.zeroExtend w₂).signExtend w₃ = x.zeroExtend w₃ := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_signExtend, BitVec.getLsbD_setWidth, hi, decide_true, Bool.true_and]
  by_cases hi₂ : i < w₂
  · simp [hi₂]
  · have hmsb : (x.zeroExtend w₂).msb = false := by
      rw [BitVec.msb_eq_getLsbD_last, BitVec.getLsbD_setWidth]
      simp [BitVec.getLsbD_of_ge x (w₂ - 1) (by omega)]
    simp [hi₂, hmsb, BitVec.getLsbD_of_ge x i (by omega)]

/-- Truncating to 32 bits then zero-extending to 64 bits equals masking with `0xffffffff#64`. -/
theorem zeroExtend_and_mask32 (x : BitVec 64) :
    (x.truncate 32).zeroExtend 64 = x &&& 0xffffffff#64 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and,
    BitVec.getLsbD_ofNat, hi, decide_true, Bool.true_and]
  by_cases h32 : i < 32
  · have htb : (0xffffffff : Nat).testBit i = true := by
      have : (0xffffffff : Nat) = 2 ^ 32 - 1 := by decide
      rw [this, Nat.testBit_two_pow_sub_one]
      exact decide_eq_true h32
    simp [h32, htb]
  · have htb : (0xffffffff : Nat).testBit i = false := by
      apply Nat.testBit_lt_two_pow
      have hpow : 2 ^ 32 ≤ 2 ^ i := Nat.pow_le_pow_right (by omega) (by omega)
      omega
    simp [h32, htb]

/-- Masking a 32-to-64 zero-extended value with `0xffffffff#64` is redundant. -/
theorem zeroExtend64_and_mask32 (x : BitVec 32) :
    x.zeroExtend 64 &&& 0xffffffff#64 = x.zeroExtend 64 := by
  rw [← zeroExtend_and_mask32, truncate_zeroExtend_32_64]

/-- Symmetric form of `zeroExtend64_and_mask32`. -/
theorem mask32_and_zeroExtend64 (x : BitVec 32) :
    0xffffffff#64 &&& x.zeroExtend 64 = x.zeroExtend 64 := by
  rw [BitVec.and_comm, zeroExtend64_and_mask32]

/-- Truncating `x &&& 0xffffffff#64` to 32 bits drops the redundant mask. -/
theorem truncate32_and_mask32 (x : BitVec 64) :
    (x &&& 0xffffffff#64).truncate 32 = x.truncate 32 := by
  rw [← zeroExtend_and_mask32, truncate_zeroExtend_32_64]

/-- Symmetric form of `truncate32_and_mask32`. -/
theorem truncate32_mask32_and (x : BitVec 64) :
    (0xffffffff#64 &&& x).truncate 32 = x.truncate 32 := by
  rw [BitVec.and_comm, truncate32_and_mask32]

private theorem toNat_ofNat_eq_of_lt {w m : Nat} (c : Nat) (hwm : w ≤ m) (hc : c < 2 ^ w) :
    (BitVec.ofNat m c).toNat = (BitVec.ofNat w c).toNat := by
  simp only [BitVec.toNat_ofNat]
  rw [Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hc (Nat.pow_le_pow_right (by omega) hwm)),
      Nat.mod_eq_of_lt hc]

/-- Narrowing `==` between `x.zeroExtend m` and a literal `c < 2^w` (`w ≤ m`). -/
theorem zeroExtend_beq_ofNat_of_lt {w m : Nat} (x : BitVec w) (c : Nat)
    (hwm : w ≤ m) (hc : c < 2 ^ w) :
    (x.zeroExtend m == BitVec.ofNat m c) = (x == BitVec.ofNat w c) := by
  rw [Bool.eq_iff_iff]
  simp only [beq_iff_eq, BitVec.toNat_eq, toNat_zeroExtend_of_le hwm,
    toNat_ofNat_eq_of_lt c hwm hc]

/-- Narrowing `==` between `x.zeroExtend 64` and a 32-bit-range literal `c < 2^32`. -/
theorem zeroExtend_eq_ofNat_iff (x : BitVec 32) (c : Nat) (hc : c < 2 ^ 32) :
    (x.zeroExtend 64 == BitVec.ofNat 64 c) = (x == BitVec.ofNat 32 c) :=
  zeroExtend_beq_ofNat_of_lt x c (by decide) hc

/-- Propositional equality version of `zeroExtend_eq_ofNat_iff`. -/
theorem zeroExtend_eq_ofNat_prop_iff (x : BitVec 32) (c : Nat) (hc : c < 2 ^ 32) :
    (x.zeroExtend 64 = BitVec.ofNat 64 c) ↔ (x = BitVec.ofNat 32 c) := by
  have h := zeroExtend_eq_ofNat_iff x c hc
  rw [Bool.eq_iff_iff, beq_iff_eq, beq_iff_eq] at h
  exact h

/-- Narrowing `!=` between `x.zeroExtend 64` and a 32-bit-range literal `c < 2^32`. -/
theorem zeroExtend_bne_ofNat_eq (x : BitVec 32) (c : Nat) (hc : c < 2 ^ 32) :
    (x.zeroExtend 64 != BitVec.ofNat 64 c) = (x != BitVec.ofNat 32 c) := by
  simp only [bne, zeroExtend_eq_ofNat_iff x c hc]

/-- Narrowing unsigned `<` between `x.zeroExtend m` and a literal `c < 2^w` (`w ≤ m`). -/
theorem zeroExtend_lt_ofNat_iff {w m : Nat} (x : BitVec w) (c : Nat)
    (hwm : w ≤ m) (hc : c < 2 ^ w) :
    (x.zeroExtend m < BitVec.ofNat m c) ↔ (x < BitVec.ofNat w c) := by
  simp only [BitVec.lt_def, toNat_zeroExtend_of_le hwm, toNat_ofNat_eq_of_lt c hwm hc]

/-- Narrowing unsigned `≤` between `x.zeroExtend m` and a literal `c < 2^w` (`w ≤ m`). -/
theorem zeroExtend_le_ofNat_iff {w m : Nat} (x : BitVec w) (c : Nat)
    (hwm : w ≤ m) (hc : c < 2 ^ w) :
    (x.zeroExtend m ≤ BitVec.ofNat m c) ↔ (x ≤ BitVec.ofNat w c) := by
  simp only [BitVec.le_def, toNat_zeroExtend_of_le hwm, toNat_ofNat_eq_of_lt c hwm hc]

/-- Narrowing unsigned `<` between two `zeroExtend`s of the same width (`w ≤ m`). -/
theorem zeroExtend_lt_zeroExtend_iff {w m : Nat} (x y : BitVec w) (hwm : w ≤ m) :
    (x.zeroExtend m < y.zeroExtend m) ↔ (x < y) := by
  simp only [BitVec.lt_def, toNat_zeroExtend_of_le hwm]

/-- Narrowing unsigned `≤` between two `zeroExtend`s of the same width (`w ≤ m`). -/
theorem zeroExtend_le_zeroExtend_iff {w m : Nat} (x y : BitVec w) (hwm : w ≤ m) :
    (x.zeroExtend m ≤ y.zeroExtend m) ↔ (x ≤ y) := by
  simp only [BitVec.le_def, toNat_zeroExtend_of_le hwm]

/-- Signed `<` on sign-extended bitvectors is preserved when `w ≤ m`. -/
theorem slt_signExtend_signExtend {w m : Nat} (x y : BitVec w) (hwm : w ≤ m) :
    (x.signExtend m).slt (y.signExtend m) = x.slt y := by
  simp only [BitVec.slt_eq_decide, BitVec.toInt_signExtend_of_le hwm]

/-- Signed `≤` on sign-extended bitvectors is preserved when `w ≤ m`. -/
theorem sle_signExtend_signExtend {w m : Nat} (x y : BitVec w) (hwm : w ≤ m) :
    (x.signExtend m).sle (y.signExtend m) = x.sle y := by
  simp only [BitVec.sle_eq_decide, BitVec.toInt_signExtend_of_le hwm]

private theorem pow32_dvd_pow64 : 2 ^ 32 ∣ 2 ^ 64 := by
  exact Nat.pow_dvd_pow 2 (by decide : 32 ≤ 64)

private theorem nat_sub_pow64_mod32 {n : Nat} (hn : n < 2 ^ 64) :
    (2 ^ 64 - n) % 2 ^ 32 = (2 ^ 32 - n % 2 ^ 32) % 2 ^ 32 := by
  have hq : n = 2 ^ 32 * (n / 2 ^ 32) + n % 2 ^ 32 := (Nat.div_add_mod n (2 ^ 32)).symm
  have hmod : n % 2 ^ 32 < 2 ^ 32 := Nat.mod_lt n (by decide)
  have hdiv : n / 2 ^ 32 < 2 ^ 32 := by
    have : 2 ^ 32 * (n / 2 ^ 32) < 2 ^ 32 * 2 ^ 32 := by
      have h64 : 2 ^ 64 = 2 ^ 32 * 2 ^ 32 := by decide
      omega
    exact Nat.lt_of_mul_lt_mul_left this
  have hsplit : 2 ^ 64 - n = (2 ^ 32 - n % 2 ^ 32) + 2 ^ 32 * (2 ^ 32 - 1 - n / 2 ^ 32) := by
    have h64 : 2 ^ 64 = 2 ^ 32 * 2 ^ 32 := by decide
    have hmul : 2 ^ 32 * (2 ^ 32 - 1 - n / 2 ^ 32) + 2 ^ 32 * (n / 2 ^ 32) + 2 ^ 32 = 2 ^ 64 := by
      rw [← Nat.mul_add, show 2 ^ 32 - 1 - n / 2 ^ 32 + n / 2 ^ 32 = 2 ^ 32 - 1 by omega]
    omega
  rw [hsplit, Nat.add_mul_mod_self_left]

/-- Truncating `a.zeroExtend 64 + b` to 32 bits distributes cleanly. -/
theorem trunc32_add_zext64 (a : BitVec 32) (b : BitVec 64) :
    (a.zeroExtend 64 + b).truncate 32 = a + b.truncate 32 := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth, BitVec.toNat_add]
  rw [Nat.mod_mod_of_dvd _ pow32_dvd_pow64, Nat.add_mod,
      Nat.mod_mod_of_dvd _ pow32_dvd_pow64, Nat.mod_eq_of_lt a.isLt]

/-- Symmetric form of `trunc32_add_zext64`. -/
theorem trunc32_add_zext64_right (b : BitVec 64) (a : BitVec 32) :
    (b + a.zeroExtend 64).truncate 32 = b.truncate 32 + a := by
  rw [BitVec.add_comm, trunc32_add_zext64, BitVec.add_comm]

/-- Truncating `a.zeroExtend 64 - b` to 32 bits distributes cleanly. -/
theorem trunc32_sub_zext64 (a : BitVec 32) (b : BitVec 64) :
    (a.zeroExtend 64 - b).truncate 32 = a - b.truncate 32 := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth, BitVec.toNat_sub]
  rw [Nat.mod_mod_of_dvd _ pow32_dvd_pow64, Nat.add_mod,
      nat_sub_pow64_mod32 b.isLt, Nat.mod_mod_of_dvd _ pow32_dvd_pow64,
      Nat.mod_eq_of_lt a.isLt, Nat.mod_add_mod]

/-- Symmetric form of `trunc32_sub_zext64`. -/
theorem trunc32_sub_zext64_right (b : BitVec 64) (a : BitVec 32) :
    (b - a.zeroExtend 64).truncate 32 = b.truncate 32 - a := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth, BitVec.toNat_sub]
  have ha64 : a.toNat % 2 ^ 64 = a.toNat :=
    Nat.mod_eq_of_lt (Nat.lt_trans a.isLt (by decide : 2 ^ 32 < 2 ^ 64))
  have haLt64 : a.toNat < 2 ^ 64 := Nat.lt_trans a.isLt (by decide : 2 ^ 32 < 2 ^ 64)
  rw [ha64, Nat.mod_mod_of_dvd _ pow32_dvd_pow64, Nat.add_mod,
      nat_sub_pow64_mod32 haLt64, Nat.mod_eq_of_lt a.isLt, Nat.mod_add_mod]

/-- Truncating `-a.zeroExtend 64` to 32 bits equals `-a`. -/
theorem trunc32_neg_zext64 (a : BitVec 32) :
    (-a.zeroExtend 64).truncate 32 = -a := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth, BitVec.toNat_neg]
  have ha64 : a.toNat % 2 ^ 64 = a.toNat :=
    Nat.mod_eq_of_lt (Nat.lt_trans a.isLt (by decide : 2 ^ 32 < 2 ^ 64))
  have haLt64 : a.toNat < 2 ^ 64 := Nat.lt_trans a.isLt (by decide : 2 ^ 32 < 2 ^ 64)
  rw [ha64, Nat.mod_mod_of_dvd _ pow32_dvd_pow64, nat_sub_pow64_mod32 haLt64,
      Nat.mod_eq_of_lt a.isLt]

/-- Left shift commutes with 64-to-32 truncation. -/
theorem trunc32_shl64 (x : BitVec 64) (n : Nat) :
    (x <<< n).truncate 32 = x.truncate 32 <<< n := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_shiftLeft,
    hi, decide_true, Bool.true_and]
  by_cases hni : i < n
  · simp [hni]
  · have hlt : i - n < 32 := by omega
    have hi64 : i < 64 := by omega
    simp [hni, hlt, hi64]


/-! ## 2. Algebraic Identity & Constant Folding Lemmas -/

theorem bv_add_zero {w : Nat} (x : BitVec w) : x + 0#w = x := BitVec.add_zero x
theorem bv_zero_add {w : Nat} (x : BitVec w) : 0#w + x = x := BitVec.zero_add x

theorem bv_ofInt_ofNat {w : Nat} (n : Nat) : BitVec.ofInt w (Int.ofNat n) = BitVec.ofNat w n :=
  BitVec.ofInt_ofNat w n

theorem bv_ofInt_zero {w : Nat} : BitVec.ofInt w 0 = 0#w := rfl

theorem bv_zeroExtend_ofNat {w m : Nat} (n : Nat) :
    (BitVec.ofNat w n).zeroExtend m = BitVec.ofNat m (n % 2 ^ w) := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_setWidth, BitVec.toNat_ofNat]

theorem bv_add_ofNat_assoc {w : Nat} (x : BitVec w) (a b : Nat) :
    (x + BitVec.ofNat w a) + BitVec.ofNat w b = x + BitVec.ofNat w (a + b) := by
  rw [BitVec.add_assoc, ← BitVec.ofNat_add]

theorem bv_add_ofNat_comm_assoc {w : Nat} (x : BitVec w) (a b : Nat) :
    BitVec.ofNat w a + (x + BitVec.ofNat w b) = x + BitVec.ofNat w (b + a) := by
  rw [BitVec.add_comm, BitVec.add_assoc, ← BitVec.ofNat_add]

theorem bv_add_ofInt_add_ofNat {w : Nat} (x : BitVec w) (a : Int) (b : Nat) :
    (x + BitVec.ofInt w a) + BitVec.ofNat w b = x + (BitVec.ofInt w a + BitVec.ofNat w b) :=
  BitVec.add_assoc x (BitVec.ofInt w a) (BitVec.ofNat w b)

theorem bv_add_ofNat_add_ofInt {w : Nat} (x : BitVec w) (a : Nat) (b : Int) :
    BitVec.ofNat w a + (x + BitVec.ofInt w b) = x + (BitVec.ofInt w b + BitVec.ofNat w a) := by
  rw [BitVec.add_comm, BitVec.add_assoc]
theorem bv_sub_zero {w : Nat} (x : BitVec w) : x - 0#w = x := BitVec.sub_zero x
theorem bv_sub_self {w : Nat} (x : BitVec w) : x - x = 0#w := BitVec.sub_self x
theorem bv_or_zero {w : Nat} (x : BitVec w) : x ||| 0#w = x := BitVec.or_zero
theorem bv_zero_or {w : Nat} (x : BitVec w) : 0#w ||| x = x := BitVec.zero_or
theorem bv_xor_zero {w : Nat} (x : BitVec w) : x ^^^ 0#w = x := BitVec.xor_zero
theorem bv_zero_xor {w : Nat} (x : BitVec w) : 0#w ^^^ x = x := BitVec.zero_xor
theorem bv_xor_self {w : Nat} (x : BitVec w) : x ^^^ x = 0#w := BitVec.xor_self
theorem bv_and_zero {w : Nat} (x : BitVec w) : x &&& 0#w = 0#w := BitVec.and_zero
theorem bv_zero_and {w : Nat} (x : BitVec w) : 0#w &&& x = 0#w := BitVec.zero_and
theorem bv_and_allOnes {w : Nat} (x : BitVec w) : x &&& BitVec.allOnes w = x := BitVec.and_allOnes
theorem bv_allOnes_and {w : Nat} (x : BitVec w) : BitVec.allOnes w &&& x = x := BitVec.allOnes_and
theorem bv_or_allOnes {w : Nat} (x : BitVec w) : x ||| BitVec.allOnes w = BitVec.allOnes w :=
  BitVec.or_allOnes
theorem bv_allOnes_or {w : Nat} (x : BitVec w) : BitVec.allOnes w ||| x = BitVec.allOnes w :=
  BitVec.allOnes_or
theorem bv_mul_one {w : Nat} (x : BitVec w) : x * 1#w = x := BitVec.mul_one x
theorem bv_one_mul {w : Nat} (x : BitVec w) : 1#w * x = x := BitVec.one_mul x
theorem bv_mul_zero {w : Nat} (x : BitVec w) : x * 0#w = 0#w := BitVec.mul_zero
theorem bv_zero_mul {w : Nat} (x : BitVec w) : 0#w * x = 0#w := BitVec.zero_mul
theorem bv_shl_zero {w : Nat} (x : BitVec w) : x <<< (0 : Nat) = x := BitVec.shiftLeft_zero x
theorem bv_ushr_zero {w : Nat} (x : BitVec w) : x >>> (0 : Nat) = x := BitVec.ushiftRight_zero x
theorem bv_not_not {w : Nat} (x : BitVec w) : ~~~(~~~x) = x := BitVec.not_not

theorem bv32_and_allOnes (x : BitVec 32) : x &&& 0xffffffff#32 = x := by
  change x &&& BitVec.allOnes 32 = x; exact BitVec.and_allOnes

theorem bv32_allOnes_and (x : BitVec 32) : 0xffffffff#32 &&& x = x := by
  change BitVec.allOnes 32 &&& x = x; exact BitVec.allOnes_and

theorem bv64_and_allOnes (x : BitVec 64) : x &&& 0xffffffffffffffff#64 = x := by
  change x &&& BitVec.allOnes 64 = x; exact BitVec.and_allOnes

theorem bv64_allOnes_and (x : BitVec 64) : 0xffffffffffffffff#64 &&& x = x := by
  change BitVec.allOnes 64 &&& x = x; exact BitVec.allOnes_and

theorem bv32_add_allOnes_eq_sub_one (x : BitVec 32) : x + 0xffffffff#32 = x - 1#32 := by
  change x + (-1#32) = x - 1#32; exact BitVec.add_neg_eq_sub

theorem bv32_allOnes_add_eq_sub_one (x : BitVec 32) : 0xffffffff#32 + x = x - 1#32 := by
  rw [BitVec.add_comm, bv32_add_allOnes_eq_sub_one]

theorem bv32_sub_allOnes_eq_add_one (x : BitVec 32) : x - 0xffffffff#32 = x + 1#32 := by
  change x - (-1#32) = x + 1#32; exact BitVec.sub_neg

theorem bv64_add_allOnes_eq_sub_one (x : BitVec 64) : x + 0xffffffffffffffff#64 = x - 1#64 := by
  change x + (-1#64) = x - 1#64; exact BitVec.add_neg_eq_sub

theorem bv64_allOnes_add_eq_sub_one (x : BitVec 64) : 0xffffffffffffffff#64 + x = x - 1#64 := by
  rw [BitVec.add_comm, bv64_add_allOnes_eq_sub_one]

theorem bv64_sub_allOnes_eq_add_one (x : BitVec 64) : x - 0xffffffffffffffff#64 = x + 1#64 := by
  change x - (-1#64) = x + 1#64; exact BitVec.sub_neg


/-! ## 3. `CMN` (`addPState`) Equality & Signed Flag Normalization -/

/-- `(x + c = 0#w) ↔ (x = -c)` (canonicalizes `CMN` equality guards). -/
theorem add_eq_zero_iff_eq_neg {w : Nat} (x c : BitVec w) :
    (x + c = 0#w) ↔ (x = -c) := by
  constructor
  · intro h
    calc x = (x + c) - c := by rw [BitVec.add_sub_cancel]
      _ = 0#w - c := by rw [h]
      _ = -c := BitVec.zero_sub c
  · intro h
    rw [h, BitVec.add_comm, BitVec.add_neg_eq_sub, BitVec.sub_self]

/-- `(x + c ≠ 0#w) ↔ (x ≠ -c)`. -/
theorem add_ne_zero_iff_ne_neg {w : Nat} (x c : BitVec w) :
    (x + c ≠ 0#w) ↔ (x ≠ -c) :=
  not_congr (add_eq_zero_iff_eq_neg x c)

/-- Boolean `==` form of `add_eq_zero_iff_eq_neg`. -/
theorem add_beq_zero_eq {w : Nat} (x c : BitVec w) :
    (x + c == 0#w) = (x == -c) := by
  rw [Bool.eq_iff_iff]; simp only [beq_iff_eq]; exact add_eq_zero_iff_eq_neg x c

/-- Boolean `!=` form of `add_ne_zero_iff_ne_neg`. -/
theorem add_bne_zero_eq {w : Nat} (x c : BitVec w) :
    (x + c != 0#w) = (x != -c) := by
  simp only [bne, add_beq_zero_eq]

/-- General add-constant equality cancellation: `(x + c = k) ↔ (x = k - c)`. -/
theorem add_eq_iff_eq_sub {w : Nat} (x c k : BitVec w) :
    (x + c = k) ↔ (x = k - c) := by
  constructor
  · intro h; rw [← h, BitVec.add_sub_cancel]
  · intro h; rw [h, BitVec.sub_add_cancel]

/-- General sub-constant equality cancellation: `(x - c = k) ↔ (x = k + c)`. -/
theorem sub_eq_iff_eq_add {w : Nat} (x c k : BitVec w) :
    (x - c = k) ↔ (x = k + c) := by
  constructor
  · intro h; rw [← h, BitVec.sub_add_cancel]
  · intro h; rw [h, BitVec.add_sub_cancel]

/-- Boolean `==` form of `add_eq_iff_eq_sub`. -/
theorem add_beq_eq_sub {w : Nat} (x c k : BitVec w) :
    (x + c == k) = (x == k - c) := by
  rw [Bool.eq_iff_iff]; simp only [beq_iff_eq]; exact add_eq_iff_eq_sub x c k

/-- Boolean `!=` form of `add_eq_iff_eq_sub`. -/
theorem add_bne_eq_sub {w : Nat} (x c k : BitVec w) :
    (x + c != k) = (x != k - c) := by
  simp only [bne, add_beq_eq_sub]

/-- Boolean `==` form of `sub_eq_iff_eq_add`. -/
theorem sub_beq_eq_add {w : Nat} (x c k : BitVec w) :
    (x - c == k) = (x == k + c) := by
  rw [Bool.eq_iff_iff]; simp only [beq_iff_eq]; exact sub_eq_iff_eq_add x c k

/-- Boolean `!=` form of `sub_eq_iff_eq_add`. -/
theorem sub_bne_eq_add {w : Nat} (x c k : BitVec w) :
    (x - c != k) = (x != k + c) := by
  simp only [bne, sub_beq_eq_add]

private theorem natCast_two_pow_eq {w : Nat} (hw : 0 < w) :
    ((2 ^ w : Nat) : Int) = 2 * (2 : Int) ^ (w - 1) := by
  cases w with
  | zero => omega
  | succ k => simp [Nat.pow_succ, Int.mul_comm]

private theorem natCast_two_pow_succ (w : Nat) :
    ((2 ^ (w + 1) : Nat) : Int) = 2 * ((2 ^ w : Nat) : Int) := by
  simp [Nat.pow_succ, Int.mul_comm]

private theorem toInt_intMin_eq {w : Nat} [NeZero w] :
    (BitVec.intMin w).toInt = -(2 : Int) ^ (w - 1) := by
  have hw : 0 < w := Nat.pos_of_ne_zero (NeZero.ne w)
  rw [BitVec.toInt_intMin]
  have hlt : 2 ^ (w - 1) < 2 ^ w := Nat.pow_lt_pow_right (by decide) (by omega)
  rw [Nat.mod_eq_of_lt hlt]
  simp

private theorem addPState_ssum_toInt {w : Nat} [NeZero w] (a b : BitVec w) :
    (b.signExtend (w + 1) + a.signExtend (w + 1)).toInt = b.toInt + a.toInt := by
  have hw : 0 < w := Nat.pos_of_ne_zero (NeZero.ne w)
  have hba := BitVec.toInt_signExtend_of_le (x := b) (Nat.le_succ w)
  have haa := BitVec.toInt_signExtend_of_le (x := a) (Nat.le_succ w)
  have hblo := b.le_toInt; have hbhi := b.toInt_lt
  have halo := a.le_toInt; have hahi := a.toInt_lt
  have hpow := natCast_two_pow_eq hw
  have hpow1 := natCast_two_pow_succ w
  rw [BitVec.toInt_add, hba, haa]
  exact Int.bmod_eq_of_le (by omega) (by omega)

private theorem addPState_ssum_msb {w : Nat} [NeZero w] (a b : BitVec w) :
    (b.signExtend (w + 1) + a.signExtend (w + 1)).msb = decide (b.toInt + a.toInt < 0) := by
  rw [BitVec.msb_eq_toInt, addPState_ssum_toInt]

private theorem addPState_res_eq {w : Nat} (a b : BitVec w) :
    (0#(w + 1) + (b.zeroExtend (w + 1) + a.zeroExtend (w + 1))).truncate w = a + b := by
  simpa [AddWithCarry] using (Carbon.AddWithCarry_add_fst a b)

private theorem toInt_neg_of_ne_intMin {w : Nat} [NeZero w] {b : BitVec w}
    (hb : b ≠ BitVec.intMin w) : (-b).toInt = -b.toInt := by
  have hw : 0 < w := Nat.pos_of_ne_zero (NeZero.ne w)
  have hblo := b.le_toInt; have hbhi := b.toInt_lt
  have hne : b.toInt ≠ -(2 : Int) ^ (w - 1) := by
    intro heq
    apply hb
    apply BitVec.eq_of_toInt_eq
    rw [heq, toInt_intMin_eq]
  have hpow := natCast_two_pow_eq hw
  rw [BitVec.toInt_neg]
  exact Int.bmod_eq_of_le (by omega) (by omega)

/-- Signed `GE` (`N == V`) on `addPState a b` (`ADDS` / `CMN`), including the `b = intMin` corner. -/
theorem fuse_add_GE {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .GE (addPState a b) = ((b != BitVec.intMin w) && (-b).sle a) := by
  have key : ∀ x y : Bool, (x == (y != x)) = !y := by decide
  have hge : ConditionHolds .GE (addPState a b) =
      !(b.signExtend (w + 1) + a.signExtend (w + 1)).msb := by
    dsimp only [ConditionHolds, addPState, AddWithCarry]
    simp only [Bool.false_eq_true, ↓reduceIte, BitVec.zero_add]
    exact key _ _
  rw [hge, addPState_ssum_msb, Bool.eq_iff_iff]
  simp only [Bool.not_eq_true', decide_eq_false_iff_not, Int.not_lt, Bool.and_eq_true,
    bne_iff_ne, BitVec.sle_eq_decide, decide_eq_true_eq]
  by_cases hb : b = BitVec.intMin w
  · subst hb
    have ha := a.toInt_lt
    rw [toInt_intMin_eq]
    simp only [ne_eq, not_true_eq_false, false_and, iff_false]
    omega
  · rw [toInt_neg_of_ne_intMin hb]
    constructor
    · intro h; exact ⟨hb, by omega⟩
    · intro ⟨_, h⟩; omega

/-- Signed `LT` (`N != V`) on `addPState a b` (`ADDS` / `CMN`). -/
theorem fuse_add_LT {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .LT (addPState a b) = ((b == BitVec.intMin w) || a.slt (-b)) := by
  have hlt : ConditionHolds .LT (addPState a b) = !ConditionHolds .GE (addPState a b) := by
    dsimp only [ConditionHolds]
    cases (addPState a b).n <;> cases (addPState a b).v <;> rfl
  rw [hlt, fuse_add_GE, Bool.not_and, not_bne_eq_beq]
  congr 1
  rw [Bool.eq_iff_iff]
  simp only [Bool.not_eq_true', BitVec.sle_eq_decide, BitVec.slt_eq_decide,
    decide_eq_false_iff_not, decide_eq_true_eq]
  omega

/-- Signed `GT` (`!Z && N == V`) on `addPState a b` (`ADDS` / `CMN`). -/
theorem fuse_add_GT {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .GT (addPState a b) = ((b != BitVec.intMin w) && (-b).slt a) := by
  have hgt : ConditionHolds .GT (addPState a b) =
      (!ConditionHolds .EQ (addPState a b) && ConditionHolds .GE (addPState a b)) := rfl
  rw [hgt, fuse_add_EQ, fuse_add_GE, add_beq_zero_eq, Bool.eq_iff_iff]
  simp only [Bool.and_eq_true, Bool.not_eq_true', beq_eq_false_iff_ne, bne_iff_ne,
    BitVec.sle_eq_decide, BitVec.slt_eq_decide, decide_eq_true_eq]
  have hinj : a ≠ -b ↔ a.toInt ≠ (-b).toInt :=
    not_congr ⟨fun h => by rw [h], BitVec.eq_of_toInt_eq⟩
  rw [hinj]
  constructor
  · intro ⟨hne, hbm, hle⟩; exact ⟨hbm, by omega⟩
  · intro ⟨hbm, hlt⟩; exact ⟨by omega, hbm, by omega⟩

/-- Signed `LE` (`Z || N != V`) on `addPState a b` (`ADDS` / `CMN`). -/
theorem fuse_add_LE {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .LE (addPState a b) = ((b == BitVec.intMin w) || a.sle (-b)) := by
  have hle : ConditionHolds .LE (addPState a b) = !ConditionHolds .GT (addPState a b) := rfl
  rw [hle, fuse_add_GT, Bool.not_and, not_bne_eq_beq]
  congr 1
  rw [Bool.eq_iff_iff]
  simp only [Bool.not_eq_true', BitVec.slt_eq_decide, BitVec.sle_eq_decide,
    decide_eq_false_iff_not, decide_eq_true_eq]
  omega

/-- Signed overflow `VS` (`V`) on `addPState a b` (`ADDS` / `CMN`). -/
theorem fuse_add_VS {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .VS (addPState a b) = BitVec.saddOverflow a b := by
  have hvs : ConditionHolds .VS (addPState a b) =
      ((b.signExtend (w + 1) + a.signExtend (w + 1)).msb != (a + b).msb) := by
    have hres := addPState_res_eq a b
    dsimp only [ConditionHolds, addPState, AddWithCarry]
    simp only [Bool.false_eq_true, ↓reduceIte, BitVec.zero_add] at hres ⊢
    rw [hres]
  rw [hvs, addPState_ssum_msb, BitVec.saddOverflow_eq]
  have hw : 0 < w := Nat.pos_of_ne_zero (NeZero.ne w)
  have hpow := natCast_two_pow_eq hw
  have halo := a.le_toInt; have hahi := a.toInt_lt
  have hblo := b.le_toInt; have hbhi := b.toInt_lt
  have hamsb := BitVec.msb_eq_toInt (x := a)
  have hbmsb := BitVec.msb_eq_toInt (x := b)
  cases ha : a.msb <;> cases hb : b.msb
  · have ha0 : 0 ≤ a.toInt := by rw [ha] at hamsb; simp at hamsb; omega
    have hb0 : 0 ≤ b.toInt := by rw [hb] at hbmsb; simp at hbmsb; omega
    have hsum : ¬ (b.toInt + a.toInt < 0) := by omega
    simp [hsum]
  · have ha0 : 0 ≤ a.toInt := by rw [ha] at hamsb; simp at hamsb; omega
    have hb0 : b.toInt < 0 := by rw [hb] at hbmsb; simp at hbmsb; omega
    have hres : (a + b).toInt = a.toInt + b.toInt := by
      rw [BitVec.toInt_add]
      exact Int.bmod_eq_of_le (by omega) (by omega)
    have hmsb : (a + b).msb = decide (b.toInt + a.toInt < 0) := by
      rw [BitVec.msb_eq_toInt, hres, Int.add_comm]
    simp [hmsb]
  · have ha0 : a.toInt < 0 := by rw [ha] at hamsb; simp at hamsb; omega
    have hb0 : 0 ≤ b.toInt := by rw [hb] at hbmsb; simp at hbmsb; omega
    have hres : (a + b).toInt = a.toInt + b.toInt := by
      rw [BitVec.toInt_add]
      exact Int.bmod_eq_of_le (by omega) (by omega)
    have hmsb : (a + b).msb = decide (b.toInt + a.toInt < 0) := by
      rw [BitVec.msb_eq_toInt, hres, Int.add_comm]
    simp [hmsb]
  · have ha0 : a.toInt < 0 := by rw [ha] at hamsb; simp at hamsb; omega
    have hb0 : b.toInt < 0 := by rw [hb] at hbmsb; simp at hbmsb; omega
    have hsum : b.toInt + a.toInt < 0 := by omega
    simp [hsum]

/-- No signed overflow `VC` (`!V`) on `addPState a b` (`ADDS` / `CMN`). -/
theorem fuse_add_VC {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .VC (addPState a b) = !BitVec.saddOverflow a b := by
  have hvc : ConditionHolds .VC (addPState a b) = !ConditionHolds .VS (addPState a b) := rfl
  rw [hvc, fuse_add_VS]


/-! ## 4. `-O2` `InstCombine` Unsigned Range-Shift Lemmas -/

/-- Non-wrapping unsigned range-shift (`<`): `(x - c1 < c2) ↔ (c1 ≤ x ∧ x < c1 + c2)`. -/
theorem sub_ult_iff_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (x - c1 < c2) ↔ (c1 ≤ x ∧ x < c1 + c2) := by
  have hx := x.isLt
  simp only [BitVec.lt_def, BitVec.le_def, BitVec.toNat_sub, BitVec.toNat_add]
  rw [Nat.mod_eq_of_lt h]
  by_cases hle : c1.toNat ≤ x.toNat
  · have hsub : (2 ^ w - c1.toNat + x.toNat) % 2 ^ w = x.toNat - c1.toNat := by
      have : 2 ^ w - c1.toNat + x.toNat = (x.toNat - c1.toNat) + 2 ^ w := by omega
      rw [this, Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]
    rw [hsub]; omega
  · have hsub : (2 ^ w - c1.toNat + x.toNat) % 2 ^ w = 2 ^ w - c1.toNat + x.toNat :=
      Nat.mod_eq_of_lt (by omega)
    rw [hsub]; omega

/-- Non-wrapping unsigned range-shift (`≤`): `(x - c1 ≤ c2) ↔ (c1 ≤ x ∧ x ≤ c1 + c2)`. -/
theorem sub_ule_iff_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (x - c1 ≤ c2) ↔ (c1 ≤ x ∧ x ≤ c1 + c2) := by
  have hx := x.isLt
  simp only [BitVec.le_def, BitVec.toNat_sub, BitVec.toNat_add]
  rw [Nat.mod_eq_of_lt h]
  by_cases hle : c1.toNat ≤ x.toNat
  · have hsub : (2 ^ w - c1.toNat + x.toNat) % 2 ^ w = x.toNat - c1.toNat := by
      have : 2 ^ w - c1.toNat + x.toNat = (x.toNat - c1.toNat) + 2 ^ w := by omega
      rw [this, Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]
    rw [hsub]; omega
  · have hsub : (2 ^ w - c1.toNat + x.toNat) % 2 ^ w = 2 ^ w - c1.toNat + x.toNat :=
      Nat.mod_eq_of_lt (by omega)
    rw [hsub]; omega

/-- Additive-negation unsigned range-shift (`<`): `(x + (-c1) < c2) ↔ (c1 ≤ x ∧ x < c1 + c2)`. -/
theorem add_neg_ult_iff_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (x + (-c1) < c2) ↔ (c1 ≤ x ∧ x < c1 + c2) := by
  rw [← BitVec.sub_eq_add_neg]
  exact sub_ult_iff_range x c1 c2 h

/-- Additive-negation unsigned range-shift (`≤`): `(x + (-c1) ≤ c2) ↔ (c1 ≤ x ∧ x ≤ c1 + c2)`. -/
theorem add_neg_ule_iff_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (x + (-c1) ≤ c2) ↔ (c1 ≤ x ∧ x ≤ c1 + c2) := by
  rw [← BitVec.sub_eq_add_neg]
  exact sub_ule_iff_range x c1 c2 h

/-- Wrap-around addition form (`x + k < c2`) for `-O2` `add x, x, #-c1; cmp x, #c2`. -/
theorem add_ult_iff_range {w : Nat} (x k c2 : BitVec w) (h : (-k).toNat + c2.toNat < 2 ^ w) :
    (x + k < c2) ↔ (-k ≤ x ∧ x < -k + c2) := by
  rw [show x + k = x - (-k) from BitVec.sub_neg.symm]
  exact sub_ult_iff_range x (-k) c2 h

/-- Wrap-around addition form (`x + k ≤ c2`). -/
theorem add_ule_iff_range {w : Nat} (x k c2 : BitVec w) (h : (-k).toNat + c2.toNat < 2 ^ w) :
    (x + k ≤ c2) ↔ (-k ≤ x ∧ x ≤ -k + c2) := by
  rw [show x + k = x - (-k) from BitVec.sub_neg.symm]
  exact sub_ule_iff_range x (-k) c2 h

/-- Concrete-literal wrap-around addition form (`x + k#w < c2#w`), emitting reduced `BitVec.ofNat`
    bounds so `vdec_norm` folds the range without unfolding unrelated `-c` literals elsewhere. -/
theorem add_ofNat_ult_iff_range {w : Nat} (x : BitVec w) (k c2 : Nat)
    (_hk : 0 < k % 2 ^ w) (h : (2 ^ w - k % 2 ^ w) + c2 % 2 ^ w < 2 ^ w) :
    (x + BitVec.ofNat w k < BitVec.ofNat w c2) ↔
      (BitVec.ofNat w (2 ^ w - k % 2 ^ w) ≤ x ∧
        x < BitVec.ofNat w ((2 ^ w - k % 2 ^ w) + c2 % 2 ^ w)) := by
  have hneg : -(BitVec.ofNat w k) = BitVec.ofNat w (2 ^ w - k % 2 ^ w) := by
    apply BitVec.eq_of_toNat_eq
    simp only [BitVec.toNat_neg, BitVec.toNat_ofNat]
  have hsum : -(BitVec.ofNat w k) + BitVec.ofNat w c2 =
      BitVec.ofNat w ((2 ^ w - k % 2 ^ w) + c2 % 2 ^ w) := by
    rw [hneg]
    apply BitVec.eq_of_toNat_eq
    simp only [BitVec.toNat_add, BitVec.toNat_ofNat]
    rw [Nat.mod_eq_of_lt (by omega : 2 ^ w - k % 2 ^ w < 2 ^ w)]
  have hlt : (-(BitVec.ofNat w k)).toNat + (BitVec.ofNat w c2).toNat < 2 ^ w := by
    rw [hneg]
    simp only [BitVec.toNat_ofNat]
    rw [Nat.mod_eq_of_lt (by omega : 2 ^ w - k % 2 ^ w < 2 ^ w)]
    exact h
  have hr := add_ult_iff_range x (BitVec.ofNat w k) (BitVec.ofNat w c2) hlt
  rw [hsum, hneg] at hr
  exact hr

/-- Concrete-literal wrap-around addition form (`x + k#w ≤ c2#w`). -/
theorem add_ofNat_ule_iff_range {w : Nat} (x : BitVec w) (k c2 : Nat)
    (_hk : 0 < k % 2 ^ w) (h : (2 ^ w - k % 2 ^ w) + c2 % 2 ^ w < 2 ^ w) :
    (x + BitVec.ofNat w k ≤ BitVec.ofNat w c2) ↔
      (BitVec.ofNat w (2 ^ w - k % 2 ^ w) ≤ x ∧
        x ≤ BitVec.ofNat w ((2 ^ w - k % 2 ^ w) + c2 % 2 ^ w)) := by
  have hneg : -(BitVec.ofNat w k) = BitVec.ofNat w (2 ^ w - k % 2 ^ w) := by
    apply BitVec.eq_of_toNat_eq
    simp only [BitVec.toNat_neg, BitVec.toNat_ofNat]
  have hsum : -(BitVec.ofNat w k) + BitVec.ofNat w c2 =
      BitVec.ofNat w ((2 ^ w - k % 2 ^ w) + c2 % 2 ^ w) := by
    rw [hneg]
    apply BitVec.eq_of_toNat_eq
    simp only [BitVec.toNat_add, BitVec.toNat_ofNat]
    rw [Nat.mod_eq_of_lt (by omega : 2 ^ w - k % 2 ^ w < 2 ^ w)]
  have hlt : (-(BitVec.ofNat w k)).toNat + (BitVec.ofNat w c2).toNat < 2 ^ w := by
    rw [hneg]
    simp only [BitVec.toNat_ofNat]
    rw [Nat.mod_eq_of_lt (by omega : 2 ^ w - k % 2 ^ w < 2 ^ w)]
    exact h
  have hr := add_ule_iff_range x (BitVec.ofNat w k) (BitVec.ofNat w c2) hlt
  rw [hsum, hneg] at hr
  exact hr

/-- Dual unsigned range-shift (`c2 ≤ x - c1 ↔ x < c1 ∨ c1 + c2 ≤ x`). -/
theorem ule_sub_iff_outside {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (c2 ≤ x - c1) ↔ (x < c1 ∨ c1 + c2 ≤ x) := by
  have h1 := sub_ult_iff_range x c1 c2 h
  simp only [BitVec.le_def, BitVec.lt_def] at h1 ⊢
  omega

/-- Dual unsigned range-shift (`c2 < x - c1 ↔ x < c1 ∨ c1 + c2 < x`). -/
theorem ult_sub_iff_outside {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (c2 < x - c1) ↔ (x < c1 ∨ c1 + c2 < x) := by
  have h1 := sub_ule_iff_range x c1 c2 h
  simp only [BitVec.le_def, BitVec.lt_def] at h1 ⊢
  omega

/-- `Bool` (`decide`) form of `sub_ult_iff_range` for `if` / `whileFuel` guards. -/
theorem decide_sub_ult_eq_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    decide (x - c1 < c2) = (decide (c1 ≤ x) && decide (x < c1 + c2)) := by
  rw [Bool.eq_iff_iff]
  simp only [decide_eq_true_eq, Bool.and_eq_true]
  exact sub_ult_iff_range x c1 c2 h

/-- `Bool` (`decide`) form of `sub_ule_iff_range` for `if` / `whileFuel` guards. -/
theorem decide_sub_ule_eq_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    decide (x - c1 ≤ c2) = (decide (c1 ≤ x) && decide (x ≤ c1 + c2)) := by
  rw [Bool.eq_iff_iff]
  simp only [decide_eq_true_eq, Bool.and_eq_true]
  exact sub_ule_iff_range x c1 c2 h

/-- `Bool` (`decide`) form of `add_neg_ult_iff_range`. -/
theorem decide_add_neg_ult_eq_range {w : Nat} (x c1 c2 : BitVec w)
    (h : c1.toNat + c2.toNat < 2 ^ w) :
    decide (x + (-c1) < c2) = (decide (c1 ≤ x) && decide (x < c1 + c2)) := by
  rw [← BitVec.sub_eq_add_neg]
  exact decide_sub_ult_eq_range x c1 c2 h

/-- `Bool` (`decide`) form of `add_neg_ule_iff_range`. -/
theorem decide_add_neg_ule_eq_range {w : Nat} (x c1 c2 : BitVec w)
    (h : c1.toNat + c2.toNat < 2 ^ w) :
    decide (x + (-c1) ≤ c2) = (decide (c1 ≤ x) && decide (x ≤ c1 + c2)) := by
  rw [← BitVec.sub_eq_add_neg]
  exact decide_sub_ule_eq_range x c1 c2 h

/-- `BitVec.ult` form of `sub_ult_iff_range`. -/
theorem ult_sub_eq_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (x - c1).ult c2 = (c1.ule x && x.ult (c1 + c2)) := by
  rw [← decide_ult_eq_blt, ← decide_ule_eq_ble, ← decide_ult_eq_blt]
  exact decide_sub_ult_eq_range x c1 c2 h

/-- `BitVec.ule` form of `sub_ule_iff_range`. -/
theorem ule_sub_eq_range {w : Nat} (x c1 c2 : BitVec w) (h : c1.toNat + c2.toNat < 2 ^ w) :
    (x - c1).ule c2 = (c1.ule x && x.ule (c1 + c2)) := by
  rw [← decide_ule_eq_ble, ← decide_ule_eq_ble, ← decide_ule_eq_ble]
  exact decide_sub_ule_eq_range x c1 c2 h

/-- Concrete 32-bit `sub_ult_iff_range`. -/
theorem sub_ult_iff_range32 (x c1 c2 : BitVec 32) (h : c1.toNat + c2.toNat < 2 ^ 32) :
    (x - c1 < c2) ↔ (c1 ≤ x ∧ x < c1 + c2) :=
  sub_ult_iff_range x c1 c2 h

/-- Concrete 64-bit `sub_ult_iff_range`. -/
theorem sub_ult_iff_range64 (x c1 c2 : BitVec 64) (h : c1.toNat + c2.toNat < 2 ^ 64) :
    (x - c1 < c2) ↔ (c1 ≤ x ∧ x < c1 + c2) :=
  sub_ult_iff_range x c1 c2 h

/-- Concrete 32-bit `sub_ule_iff_range`. -/
theorem sub_ule_iff_range32 (x c1 c2 : BitVec 32) (h : c1.toNat + c2.toNat < 2 ^ 32) :
    (x - c1 ≤ c2) ↔ (c1 ≤ x ∧ x ≤ c1 + c2) :=
  sub_ule_iff_range x c1 c2 h

/-- Concrete 64-bit `sub_ule_iff_range`. -/
theorem sub_ule_iff_range64 (x c1 c2 : BitVec 64) (h : c1.toNat + c2.toNat < 2 ^ 64) :
    (x - c1 ≤ c2) ↔ (c1 ≤ x ∧ x ≤ c1 + c2) :=
  sub_ule_iff_range x c1 c2 h


/-! ## 5. Negation-Push & `ite`-Bool Roundtrip Lemmas -/

theorem not_lt_iff_le {w : Nat} (a b : BitVec w) : (¬ a < b) ↔ b ≤ a := by
  simp only [BitVec.lt_def, BitVec.le_def]; omega

theorem not_le_iff_lt {w : Nat} (a b : BitVec w) : (¬ a ≤ b) ↔ b < a := by
  simp only [BitVec.lt_def, BitVec.le_def]; omega

theorem not_decide_lt_eq_decide_le {w : Nat} (a b : BitVec w) :
    (!decide (a < b)) = decide (b ≤ a) := by
  rw [Bool.eq_iff_iff]; simp only [Bool.not_eq_true', decide_eq_false_iff_not, decide_eq_true_eq]
  exact not_lt_iff_le a b

theorem not_decide_le_eq_decide_lt {w : Nat} (a b : BitVec w) :
    (!decide (a ≤ b)) = decide (b < a) := by
  rw [Bool.eq_iff_iff]; simp only [Bool.not_eq_true', decide_eq_false_iff_not, decide_eq_true_eq]
  exact not_le_iff_lt a b

theorem not_ult_eq_ule {w : Nat} (a b : BitVec w) : (!a.ult b) = b.ule a := by
  rw [← decide_ult_eq_blt, ← decide_ule_eq_ble]
  exact not_decide_lt_eq_decide_le a b

theorem not_ule_eq_ult {w : Nat} (a b : BitVec w) : (!a.ule b) = b.ult a := by
  rw [← decide_ule_eq_ble, ← decide_ult_eq_blt]
  exact not_decide_le_eq_decide_lt a b

theorem not_slt_eq_sle {w : Nat} (a b : BitVec w) : (!a.slt b) = b.sle a := by
  rw [Bool.eq_iff_iff]
  simp only [Bool.not_eq_true', BitVec.slt_eq_decide, BitVec.sle_eq_decide,
    decide_eq_false_iff_not, decide_eq_true_eq]
  omega

theorem not_sle_eq_slt {w : Nat} (a b : BitVec w) : (!a.sle b) = b.slt a := by
  rw [Bool.eq_iff_iff]
  simp only [Bool.not_eq_true', BitVec.slt_eq_decide, BitVec.sle_eq_decide,
    decide_eq_false_iff_not, decide_eq_true_eq]
  omega

/-- `((if p then 1#w else 0#w) ≠ 0#w) ↔ p`. -/
theorem ite_one_zero_ne_zero_iff {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 1#w else 0#w) ≠ 0#w) ↔ p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 1#w else 0#w) = 0#w) ↔ ¬ p`. -/
theorem ite_one_zero_eq_zero_iff {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 1#w else 0#w) = 0#w) ↔ ¬ p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 1#w else 0#w) = 1#w) ↔ p`. -/
theorem ite_one_zero_eq_one_iff {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 1#w else 0#w) = 1#w) ↔ p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 0#w else 1#w) ≠ 0#w) ↔ ¬ p`. -/
theorem ite_zero_one_ne_zero_iff {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 0#w else 1#w) ≠ 0#w) ↔ ¬ p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 0#w else 1#w) = 0#w) ↔ p`. -/
theorem ite_zero_one_eq_zero_iff {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 0#w else 1#w) = 0#w) ↔ p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 0#w else 1#w) = 1#w) ↔ ¬ p`. -/
theorem ite_zero_one_eq_one_iff {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 0#w else 1#w) = 1#w) ↔ ¬ p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 1#w else 0#w) != 0#w) = decide p`. -/
theorem ite_one_zero_bne_zero_eq {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 1#w else 0#w) != 0#w) = decide p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 1#w else 0#w) == 0#w) = !decide p`. -/
theorem ite_one_zero_beq_zero_eq {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 1#w else 0#w) == 0#w) = !decide p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 1#w else 0#w) == 1#w) = decide p`. -/
theorem ite_one_zero_beq_one_eq {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 1#w else 0#w) == 1#w) = decide p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 0#w else 1#w) != 0#w) = !decide p`. -/
theorem ite_zero_one_bne_zero_eq {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 0#w else 1#w) != 0#w) = !decide p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `((if p then 0#w else 1#w) == 0#w) = decide p`. -/
theorem ite_zero_one_beq_zero_eq {w : Nat} [NeZero w] (p : Prop) [Decidable p] :
    ((if p then 0#w else 1#w) == 0#w) = decide p := by
  by_cases hp : p <;> simp [hp, NeZero.ne w]

/-- `Bool`-condition form: `((if c then 1#w else 0#w) != 0#w) = c`. -/
theorem ite_bool_one_zero_bne_zero {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 1#w else 0#w) != 0#w) = c := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition form: `((if c then 1#w else 0#w) == 0#w) = !c`. -/
theorem ite_bool_one_zero_beq_zero {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 1#w else 0#w) == 0#w) = !c := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition form: `((if c then 1#w else 0#w) == 1#w) = c`. -/
theorem ite_bool_one_zero_beq_one {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 1#w else 0#w) == 1#w) = c := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition form: `((if c then 0#w else 1#w) != 0#w) = !c`. -/
theorem ite_bool_zero_one_bne_zero {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 0#w else 1#w) != 0#w) = !c := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition form: `((if c then 0#w else 1#w) == 0#w) = c`. -/
theorem ite_bool_zero_one_beq_zero {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 0#w else 1#w) == 0#w) = c := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition form: `((if c then 0#w else 1#w) == 1#w) = !c`. -/
theorem ite_bool_zero_one_beq_one {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 0#w else 1#w) == 1#w) = !c := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition `Prop` form: `((if c then 1#w else 0#w) ≠ 0#w) ↔ c = true`. -/
theorem ite_bool_one_zero_ne_zero_iff {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 1#w else 0#w) ≠ 0#w) ↔ c = true := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition `Prop` form: `((if c then 1#w else 0#w) = 0#w) ↔ c = false`. -/
theorem ite_bool_one_zero_eq_zero_iff {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 1#w else 0#w) = 0#w) ↔ c = false := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition `Prop` form: `((if c then 1#w else 0#w) = 1#w) ↔ c = true`. -/
theorem ite_bool_one_zero_eq_one_iff {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 1#w else 0#w) = 1#w) ↔ c = true := by
  cases c <;> simp [NeZero.ne w]

/-- `Bool`-condition `Prop` form: `((if c then 0#w else 1#w) ≠ 0#w) ↔ c = false`. -/
theorem ite_bool_zero_one_ne_zero_iff {w : Nat} [NeZero w] (c : Bool) :
    ((if c then 0#w else 1#w) ≠ 0#w) ↔ c = false := by
  cases c <;> simp [NeZero.ne w]

/-- Push `zeroExtend` into a `1#w`/`0#w` conditional. -/
theorem ite_one_zero_zeroExtend {w m : Nat} [NeZero w] (p : Prop) [Decidable p] :
    (if p then 1#w else 0#w).zeroExtend m = if p then 1#m else 0#m := by
  by_cases hp : p <;> simp only [hp, ↓reduceIte]
  · apply BitVec.eq_of_toNat_eq
    have hw : 0 < w := Nat.pos_of_ne_zero (NeZero.ne w)
    have hpow : 1 < 2 ^ w := Nat.one_lt_two_pow (by omega)
    simp only [BitVec.toNat_setWidth, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hpow]
  · apply BitVec.eq_of_toNat_eq
    simp

/-- Push `truncate` into a `1#w`/`0#w` conditional. -/
theorem ite_one_zero_truncate {w m : Nat} [NeZero w] (p : Prop) [Decidable p] :
    (if p then 1#w else 0#w).truncate m = if p then 1#m else 0#m :=
  ite_one_zero_zeroExtend p

/-- Push `ConditionHolds` through a `Prop`-guarded `if` (e.g. `ccmp`). -/
theorem condHolds_ite_prop (cc : CondCode) (p : Prop) [Decidable p] (ps₁ ps₂ : PState) :
    ConditionHolds cc (if p then ps₁ else ps₂) =
      if p then ConditionHolds cc ps₁ else ConditionHolds cc ps₂ := by
  split <;> rfl

/-- Evaluate `ConditionHolds` on a literal `PState` constructor. -/
theorem condHolds_pstate_mk (cc : CondCode) (n z c v : Bool) :
    ConditionHolds cc { n := n, z := z, c := c, v := v } =
      match cc with
      | .EQ => z | .NE => !z | .CS => c | .CC => !c
      | .MI => n | .PL => !n | .VS => v | .VC => !v
      | .HI => c && !z | .LS => !(c && !z)
      | .GE => (n == v) | .LT => (n != v)
      | .GT => !z && (n == v) | .LE => z || (n != v)
      | .AL | .NV => true := by
  cases cc <;> try rfl
  · cases z <;> cases n <;> cases v <;> rfl

/-- Evaluate `ConditionHolds` on the all-zero processor state `{}`. -/
theorem condHolds_pstate_zero (cc : CondCode) :
    ConditionHolds cc {} =
      match cc with
      | .EQ | .CS | .MI | .VS | .HI | .LT | .LE => false
      | .NE | .CC | .PL | .VC | .LS | .GE | .GT | .AL | .NV => true := by
  cases cc <;> rfl

/-- Collapse `decide (b = true)` back to `b`. -/
theorem decide_bool_eq_true (b : Bool) : decide (b = true) = b := by
  cases b <;> rfl

/-- Congruence on `if` guards modulo `p ↔ q`, independent of `Decidable` instances. -/
theorem ite_eq_ite_of_iff.{u} {α : Sort u} {p q : Prop} [Decidable p] [Decidable q] {a b : α}
    (h : p ↔ q) : (if p then a else b) = (if q then a else b) := by
  by_cases hp : p
  · simp [hp, h.mp hp]
  · simp [hp, mt h.mpr hp]

/-- Proof-irrelevant `ite` equality across distinct `Decidable` instances on the same `Prop`. -/
theorem ite_same_dec.{u} {α : Sort u} (p : Prop) [d₁ : Decidable p] [d₂ : Decidable p] (a b : α) :
    (@ite α p d₁ a b = @ite α p d₂ a b) = True := by
  apply propext
  exact ⟨fun _ => trivial, fun _ => by by_cases hp : p <;> simp [hp]⟩


/-! ## 6. Bitfield & Shift Normalizers -/

private theorem and1_eq_zero_iff_lsb {w : Nat} [NeZero w] (x : BitVec w) :
    (x &&& 1#w = 0#w) ↔ x.getLsbD 0 = false := by
  have hw : 0 < w := Nat.pos_of_ne_zero (NeZero.ne w)
  constructor
  · intro h
    have hbit := congrArg (fun b : BitVec w => b.getLsbD 0) h
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, hw,
      decide_true, Bool.true_and] at hbit
    simpa using hbit
  · intro h0
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, hi,
      decide_true, Bool.true_and]
    cases i with
    | zero => simp [h0]
    | succ k =>
      have htb : (1 : Nat).testBit (k + 1) = false := by
        apply Nat.testBit_lt_two_pow
        exact Nat.one_lt_two_pow (by omega)
      simp [htb]

/-- `(w &&& 1#32 = 0#32) ↔ w.getLsbD 0 = false` (matches `tbz`/`tbnz #0`). -/
theorem and1_eq_zero_iff_lsb32 (w : BitVec 32) :
    (w &&& 1#32 = 0#32) ↔ w.getLsbD 0 = false :=
  and1_eq_zero_iff_lsb w

/-- `(x &&& 1#64 = 0#64) ↔ x.getLsbD 0 = false` (matches `tbz`/`tbnz #0`). -/
theorem and1_eq_zero_iff_lsb64 (x : BitVec 64) :
    (x &&& 1#64 = 0#64) ↔ x.getLsbD 0 = false :=
  and1_eq_zero_iff_lsb x

/-- Boolean `==` form of `and1_eq_zero_iff_lsb32`. -/
theorem and1_beq_zero_eq_lsb32 (w : BitVec 32) :
    (w &&& 1#32 == 0#32) = !w.getLsbD 0 := by
  rw [Bool.eq_iff_iff]; simp only [beq_iff_eq, Bool.not_eq_true']
  exact and1_eq_zero_iff_lsb32 w

/-- Boolean `!=` form of `and1_eq_zero_iff_lsb32`. -/
theorem and1_bne_zero_eq_lsb32 (w : BitVec 32) :
    (w &&& 1#32 != 0#32) = w.getLsbD 0 := by
  simp only [bne, and1_beq_zero_eq_lsb32, Bool.not_not]

/-- Boolean `==` form of `and1_eq_zero_iff_lsb64`. -/
theorem and1_beq_zero_eq_lsb64 (x : BitVec 64) :
    (x &&& 1#64 == 0#64) = !x.getLsbD 0 := by
  rw [Bool.eq_iff_iff]; simp only [beq_iff_eq, Bool.not_eq_true']
  exact and1_eq_zero_iff_lsb64 x

/-- Boolean `!=` form of `and1_eq_zero_iff_lsb64`. -/
theorem and1_bne_zero_eq_lsb64 (x : BitVec 64) :
    (x &&& 1#64 != 0#64) = x.getLsbD 0 := by
  simp only [bne, and1_beq_zero_eq_lsb64, Bool.not_not]

/-- `getLsbD 0` on a `1#w`/`0#w` boolean conditional collapses directly to `c`. -/
theorem getLsbD_zero_ite_bool_one_zero {w : Nat} [NeZero w] (c : Bool) :
    (if c then 1#w else 0#w).getLsbD 0 = c := by
  have hw : 0 < w := Nat.pos_of_ne_zero (NeZero.ne w)
  cases c <;> simp [hw]

/-- Unconditional pure-kernel equivalence `x.extractLsb' s n = (x >>> s).truncate n`. -/
theorem extractLsb'_eq_truncate_ushiftRight {w : Nat} (x : BitVec w) (s n : Nat) :
    x.extractLsb' s n = (x >>> s).truncate n := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_extractLsb', BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth,
    BitVec.getLsbD_ushiftRight, hi, decide_true, Bool.true_and]

private theorem bitfieldOp_beq_ubfm : (BitfieldOp.UBFM == BitfieldOp.UBFM) = true := rfl
private theorem bitfieldOp_beq_ubfm_sbfm : (BitfieldOp.UBFM == BitfieldOp.SBFM) = false := rfl

/-- Symbolic 32-bit `UBFM` (`LSL`) reduction. -/
theorem evalBitfield_w32_ubfm_lsl (dst src : BitVec 64) (immr imms : Nat)
    (h1 : immr < 32) (h2 : imms + 1 = immr) :
    Arm64.evalBitfield .W32 .UBFM dst src immr imms =
      ((src.truncate 32) <<< (32 - immr)).zeroExtend 64 := by
  unfold Arm64.evalBitfield
  have hmod1 : immr % 32 = immr := Nat.mod_eq_of_lt h1
  have hmod2 : imms % 32 = imms := Nat.mod_eq_of_lt (by omega)
  have hne : immr ≠ 32 := by omega
  have hgt : imms < immr := by omega
  simp only [hmod1, hmod2, h2, hne, hgt, bitfieldOp_beq_ubfm, bitfieldOp_beq_ubfm_sbfm,
    Bool.true_and, Bool.false_and, Bool.false_eq_true, beq_iff_eq, ↓reduceIte, decide_true]
  rw [trunc32_shl64, truncate_zeroExtend_32_64]

/-- Symbolic 32-bit `UBFM` (`LSR`) reduction. -/
theorem evalBitfield_w32_ubfm_lsr (dst src : BitVec 64) (immr : Nat) (h1 : immr < 32) :
    Arm64.evalBitfield .W32 .UBFM dst src immr 31 =
      ((src.truncate 32) >>> immr).zeroExtend 64 := by
  unfold Arm64.evalBitfield
  have hmod1 : immr % 32 = immr := Nat.mod_eq_of_lt h1
  simp only [hmod1, bitfieldOp_beq_ubfm, Bool.true_and, beq_iff_eq, ↓reduceIte]
  rw [zeroExtend_ushiftRight_of_le (src.truncate 32) immr (by decide), truncate_zeroExtend_32_64]

/-- Symbolic 64-bit `UBFM` (`LSL`) reduction. -/
theorem evalBitfield_w64_ubfm_lsl (dst src : BitVec 64) (immr imms : Nat)
    (h1 : immr < 64) (h2 : imms + 1 = immr) :
    Arm64.evalBitfield .W64 .UBFM dst src immr imms = src <<< (64 - immr) := by
  unfold Arm64.evalBitfield
  have hmod1 : immr % 64 = immr := Nat.mod_eq_of_lt h1
  have hmod2 : imms % 64 = imms := Nat.mod_eq_of_lt (by omega)
  have hne : immr ≠ 64 := by omega
  have hgt : imms < immr := by omega
  simp only [hmod1, hmod2, h2, hne, hgt, bitfieldOp_beq_ubfm, bitfieldOp_beq_ubfm_sbfm,
    Bool.true_and, Bool.false_and, Bool.false_eq_true, beq_iff_eq, ↓reduceIte, decide_true]

/-- Symbolic 64-bit `UBFM` (`LSR`) reduction. -/
theorem evalBitfield_w64_ubfm_lsr (dst src : BitVec 64) (immr : Nat) (h1 : immr < 64) :
    Arm64.evalBitfield .W64 .UBFM dst src immr 63 = src >>> immr := by
  unfold Arm64.evalBitfield
  have hmod1 : immr % 64 = immr := Nat.mod_eq_of_lt h1
  simp only [hmod1, bitfieldOp_beq_ubfm, Bool.true_and, beq_iff_eq, ↓reduceIte]

private theorem bitfieldOp_beq_sbfm_ubfm : (BitfieldOp.SBFM == BitfieldOp.UBFM) = false := rfl
private theorem bitfieldOp_beq_sbfm : (BitfieldOp.SBFM == BitfieldOp.SBFM) = true := rfl

private theorem testBit_two_pow_sub_one (n i : Nat) :
    (Nat.shiftLeft 1 n - 1).testBit i = decide (i < n) := by
  have hsh : Nat.shiftLeft 1 n = 2 ^ n := by
    change 1 <<< n = 2 ^ n
    rw [Nat.shiftLeft_eq, Nat.one_mul]
  rw [hsh]
  exact Nat.testBit_two_pow_sub_one n i

private theorem evalBitfield_w64_sbfm_zero (dst src : BitVec 64) (imms : Nat)
    (h1 : imms + 1 < 64) :
    Arm64.evalBitfield .W64 .SBFM dst src 0 imms = (src.truncate (imms + 1)).signExtend 64 := by
  unfold Arm64.evalBitfield
  have hmod : imms % 64 = imms := Nat.mod_eq_of_lt (by omega)
  have hne : imms + 1 ≠ 64 := by omega
  simp only [hmod, hne, Nat.zero_mod, Nat.sub_zero, Nat.zero_le,
    bitfieldOp_beq_sbfm_ubfm, bitfieldOp_beq_sbfm,
    Bool.false_and, Bool.true_and, Bool.false_eq_true, beq_iff_eq, ↓reduceIte,
    BitVec.ushiftRight_zero]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_not,
    BitVec.getLsbD_ofNat, hi, decide_true, Bool.true_and, testBit_two_pow_sub_one,
    BitVec.getLsbD_signExtend, BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth,
    BitVec.msb_eq_getLsbD_last, Nat.add_sub_cancel]
  by_cases hlt : i < imms + 1
  · simp [hlt]
  · have himms : imms < imms + 1 := by omega
    cases hsign : src.getLsbD imms
    · simp [hlt, himms]
    · have hff : (0xffffffffffffffff#64).getLsbD i = true := by
        have hEq : (0xffffffffffffffff#64 : BitVec 64) = BitVec.allOnes 64 := rfl
        rw [hEq, BitVec.getLsbD_allOnes]
        exact decide_eq_true hi
      simp [hlt, himms, hff]

private theorem evalBitfield_w32_sbfm_zero (dst src : BitVec 64) (imms : Nat)
    (h1 : imms + 1 < 32) :
    Arm64.evalBitfield .W32 .SBFM dst src 0 imms =
      ((src.truncate (imms + 1)).signExtend 32).zeroExtend 64 := by
  unfold Arm64.evalBitfield
  have hmod : imms % 32 = imms := Nat.mod_eq_of_lt (by omega)
  have hne : imms + 1 ≠ 32 := by omega
  simp only [hmod, hne, Nat.zero_mod, Nat.sub_zero, Nat.zero_le,
    bitfieldOp_beq_sbfm_ubfm, bitfieldOp_beq_sbfm,
    Bool.false_and, Bool.true_and, Bool.false_eq_true, beq_iff_eq, ↓reduceIte,
    BitVec.ushiftRight_zero]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  have himms32 : imms < 32 := by omega
  have himms64 : imms < 64 := by omega
  have himms1 : imms < imms + 1 := by omega
  simp only [BitVec.truncate_eq_setWidth,
    BitVec.getLsbD_setWidth, BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_not,
    BitVec.getLsbD_ofNat, BitVec.getLsbD_signExtend, BitVec.msb_eq_getLsbD_last,
    Nat.add_sub_cancel, hi, decide_true, Bool.true_and, himms32, himms64, himms1,
    testBit_two_pow_sub_one]
  by_cases hi32 : i < 32
  · simp only [hi32, decide_true, Bool.true_and]
    by_cases hlt : i < imms + 1
    · simp [hlt]
    · cases hsign : src.getLsbD imms
      · simp [hlt]
      · have hff : (0xffffffffffffffff#64).getLsbD i = true := by
          have hEq : (0xffffffffffffffff#64 : BitVec 64) = BitVec.allOnes 64 := rfl
          rw [hEq, BitVec.getLsbD_allOnes]
          exact decide_eq_true hi
        simp [hlt, hff]
  · simp [hi32]

/-- Symbolic 64-bit `SBFM` (`SXTW`) reduction. -/
theorem evalBitfield_w64_sbfm_sxtw (dst src : BitVec 64) :
    Arm64.evalBitfield .W64 .SBFM dst src 0 31 = (src.truncate 32).signExtend 64 :=
  evalBitfield_w64_sbfm_zero dst src 31 (by decide)

/-- Symbolic 64-bit `SBFM` (`SXTB`) reduction. -/
theorem evalBitfield_w64_sbfm_sxtb (dst src : BitVec 64) :
    Arm64.evalBitfield .W64 .SBFM dst src 0 7 = (src.truncate 8).signExtend 64 :=
  evalBitfield_w64_sbfm_zero dst src 7 (by decide)

/-- Symbolic 64-bit `SBFM` (`SXTH`) reduction. -/
theorem evalBitfield_w64_sbfm_sxth (dst src : BitVec 64) :
    Arm64.evalBitfield .W64 .SBFM dst src 0 15 = (src.truncate 16).signExtend 64 :=
  evalBitfield_w64_sbfm_zero dst src 15 (by decide)

/-- Symbolic 32-bit `SBFM` (`SXTB`) reduction. -/
theorem evalBitfield_w32_sbfm_sxtb (dst src : BitVec 64) :
    Arm64.evalBitfield .W32 .SBFM dst src 0 7 = ((src.truncate 8).signExtend 32).zeroExtend 64 :=
  evalBitfield_w32_sbfm_zero dst src 7 (by decide)

/-- Symbolic 32-bit `SBFM` (`SXTH`) reduction. -/
theorem evalBitfield_w32_sbfm_sxth (dst src : BitVec 64) :
    Arm64.evalBitfield .W32 .SBFM dst src 0 15 = ((src.truncate 16).signExtend 32).zeroExtend 64 :=
  evalBitfield_w32_sbfm_zero dst src 15 (by decide)


/-! ## 7. Unified `vdec_norm` Tactic -/

/-- Deterministically normalize `ConditionHolds`, cast towers, algebraic identities, `CMN`
    equalities, `-O2` unsigned range-shifts, negation-push, `ite`-bool roundtrips, and `UBFM`
    shifts in the goal without unfolding `AddWithCarry`. -/
macro "vdec_norm" : tactic => `(tactic| (
  try vdec_fuse
  try simp only [
    fuse_add_GE, fuse_add_LT, fuse_add_GT, fuse_add_LE, fuse_add_VS, fuse_add_VC,
    condHolds_ite_prop, condHolds_pstate_mk, condHolds_pstate_zero,
    setWidth_self, signExtend_self, setWidth_setWidth_same,
    zeroExtend_zero, signExtend_zero, truncate_zero,
    truncate_zeroExtend_32_64, truncate_signExtend_32_64, truncate_signExtend_32_64_bv32,
    zeroExtend64_and_mask32, mask32_and_zeroExtend64,
    truncate32_and_mask32, truncate32_mask32_and,
    trunc32_add_zext64, trunc32_add_zext64_right,
    trunc32_sub_zext64, trunc32_sub_zext64_right,
    trunc32_neg_zext64, trunc32_shl64,
    bv_add_zero, bv_zero_add, bv_sub_zero, bv_sub_self,
    bv_ofInt_zero, bv_ofInt_ofNat, BitVec.ofInt_ofNat, BitVec.reduceSetWidth,
    bv_zeroExtend_ofNat, Nat.reducePow, Nat.reduceMod, BitVec.reduceOfNat,
    bv_add_ofNat_assoc, bv_add_ofNat_comm_assoc,
    bv_add_ofInt_add_ofNat, bv_add_ofNat_add_ofInt,
    bv_or_zero, bv_zero_or, bv_xor_zero, bv_zero_xor, bv_xor_self,
    bv_and_zero, bv_zero_and, bv_and_allOnes, bv_allOnes_and,
    bv_or_allOnes, bv_allOnes_or, bv_mul_one, bv_one_mul, bv_mul_zero, bv_zero_mul,
    bv_shl_zero, bv_ushr_zero, bv_not_not,
    bv32_and_allOnes, bv32_allOnes_and, bv64_and_allOnes, bv64_allOnes_and,
    bv32_add_allOnes_eq_sub_one, bv32_allOnes_add_eq_sub_one, bv32_sub_allOnes_eq_add_one,
    bv64_add_allOnes_eq_sub_one, bv64_allOnes_add_eq_sub_one, bv64_sub_allOnes_eq_add_one,
    add_eq_zero_iff_eq_neg, add_ne_zero_iff_ne_neg,
    add_beq_zero_eq, add_bne_zero_eq,
    not_lt_iff_le, not_le_iff_lt,
    not_decide_lt_eq_decide_le, not_decide_le_eq_decide_lt,
    not_ult_eq_ule, not_ule_eq_ult,
    not_slt_eq_sle, not_sle_eq_slt,
    not_beq_eq_bne, not_bne_eq_beq,
    ite_bool_one_zero_bne_zero, ite_bool_one_zero_beq_zero, ite_bool_one_zero_beq_one,
    ite_bool_zero_one_bne_zero, ite_bool_zero_one_beq_zero, ite_bool_zero_one_beq_one,
    ite_bool_one_zero_ne_zero_iff, ite_bool_one_zero_eq_zero_iff,
    ite_bool_one_zero_eq_one_iff, ite_bool_zero_one_ne_zero_iff,
    ite_one_zero_ne_zero_iff, ite_one_zero_eq_zero_iff, ite_one_zero_eq_one_iff,
    ite_zero_one_ne_zero_iff, ite_zero_one_eq_zero_iff, ite_zero_one_eq_one_iff,
    ite_one_zero_bne_zero_eq, ite_one_zero_beq_zero_eq, ite_one_zero_beq_one_eq,
    ite_zero_one_bne_zero_eq, ite_zero_one_beq_zero_eq,
    ite_one_zero_zeroExtend, ite_one_zero_truncate,
    and1_eq_zero_iff_lsb32, and1_eq_zero_iff_lsb64,
    and1_beq_zero_eq_lsb32, and1_bne_zero_eq_lsb32,
    and1_beq_zero_eq_lsb64, and1_bne_zero_eq_lsb64,
    getLsbD_zero_ite_bool_one_zero, decide_bool_eq_true,
    Bool.not_and, Bool.not_or, Bool.not_not, Bool.not_true, Bool.not_false,
    Decidable.not_not, not_true_eq_false, not_false_eq_true, ite_true, ite_false, ite_self,
    evalBitfield_w64_sbfm_sxtw, evalBitfield_w64_sbfm_sxtb, evalBitfield_w64_sbfm_sxth,
    evalBitfield_w32_sbfm_sxtb, evalBitfield_w32_sbfm_sxth]
  try vdec_fuse
  try simp (discharger := first | assumption | decide) only [
    sub_ult_iff_range, sub_ule_iff_range,
    add_neg_ult_iff_range, add_neg_ule_iff_range,
    add_ofNat_ult_iff_range, add_ofNat_ule_iff_range,
    ule_sub_iff_outside, ult_sub_iff_outside,
    decide_sub_ult_eq_range, decide_sub_ule_eq_range,
    decide_add_neg_ult_eq_range, decide_add_neg_ule_eq_range,
    ult_sub_eq_range, ule_sub_eq_range,
    evalBitfield_w32_ubfm_lsl, evalBitfield_w32_ubfm_lsr,
    evalBitfield_w64_ubfm_lsl, evalBitfield_w64_ubfm_lsr]
  try simp only [
    Nat.reducePow, Nat.reduceMod, Nat.reduceSub, Nat.reduceAdd, BitVec.reduceOfNat,
    BitVec.reduceOfInt,
    BitVec.reduceOr, BitVec.reduceAnd,
    bv_add_zero, bv_zero_add]))

/-- Run `vdec_norm` on hypothesis `h`. -/
macro "vdec_norm" " at " h:ident : tactic => `(tactic| (
  try vdec_fuse at $h:ident
  try simp only [
    fuse_add_GE, fuse_add_LT, fuse_add_GT, fuse_add_LE, fuse_add_VS, fuse_add_VC,
    condHolds_ite_prop, condHolds_pstate_mk, condHolds_pstate_zero,
    setWidth_self, signExtend_self, setWidth_setWidth_same,
    zeroExtend_zero, signExtend_zero, truncate_zero,
    truncate_zeroExtend_32_64, truncate_signExtend_32_64, truncate_signExtend_32_64_bv32,
    zeroExtend64_and_mask32, mask32_and_zeroExtend64,
    truncate32_and_mask32, truncate32_mask32_and,
    trunc32_add_zext64, trunc32_add_zext64_right,
    trunc32_sub_zext64, trunc32_sub_zext64_right,
    trunc32_neg_zext64, trunc32_shl64,
    bv_add_zero, bv_zero_add, bv_sub_zero, bv_sub_self,
    bv_ofInt_zero, bv_ofInt_ofNat, BitVec.ofInt_ofNat, BitVec.reduceSetWidth,
    bv_zeroExtend_ofNat, Nat.reducePow, Nat.reduceMod, BitVec.reduceOfNat,
    bv_add_ofNat_assoc, bv_add_ofNat_comm_assoc,
    bv_add_ofInt_add_ofNat, bv_add_ofNat_add_ofInt,
    bv_or_zero, bv_zero_or, bv_xor_zero, bv_zero_xor, bv_xor_self,
    bv_and_zero, bv_zero_and, bv_and_allOnes, bv_allOnes_and,
    bv_or_allOnes, bv_allOnes_or, bv_mul_one, bv_one_mul, bv_mul_zero, bv_zero_mul,
    bv_shl_zero, bv_ushr_zero, bv_not_not,
    bv32_and_allOnes, bv32_allOnes_and, bv64_and_allOnes, bv64_allOnes_and,
    bv32_add_allOnes_eq_sub_one, bv32_allOnes_add_eq_sub_one, bv32_sub_allOnes_eq_add_one,
    bv64_add_allOnes_eq_sub_one, bv64_allOnes_add_eq_sub_one, bv64_sub_allOnes_eq_add_one,
    add_eq_zero_iff_eq_neg, add_ne_zero_iff_ne_neg,
    add_beq_zero_eq, add_bne_zero_eq,
    not_lt_iff_le, not_le_iff_lt,
    not_decide_lt_eq_decide_le, not_decide_le_eq_decide_lt,
    not_ult_eq_ule, not_ule_eq_ult,
    not_slt_eq_sle, not_sle_eq_slt,
    not_beq_eq_bne, not_bne_eq_beq,
    ite_bool_one_zero_bne_zero, ite_bool_one_zero_beq_zero, ite_bool_one_zero_beq_one,
    ite_bool_zero_one_bne_zero, ite_bool_zero_one_beq_zero, ite_bool_zero_one_beq_one,
    ite_bool_one_zero_ne_zero_iff, ite_bool_one_zero_eq_zero_iff,
    ite_bool_one_zero_eq_one_iff, ite_bool_zero_one_ne_zero_iff,
    ite_one_zero_ne_zero_iff, ite_one_zero_eq_zero_iff, ite_one_zero_eq_one_iff,
    ite_zero_one_ne_zero_iff, ite_zero_one_eq_zero_iff, ite_zero_one_eq_one_iff,
    ite_one_zero_bne_zero_eq, ite_one_zero_beq_zero_eq, ite_one_zero_beq_one_eq,
    ite_zero_one_bne_zero_eq, ite_zero_one_beq_zero_eq,
    ite_one_zero_zeroExtend, ite_one_zero_truncate,
    and1_eq_zero_iff_lsb32, and1_eq_zero_iff_lsb64,
    and1_beq_zero_eq_lsb32, and1_bne_zero_eq_lsb32,
    and1_beq_zero_eq_lsb64, and1_bne_zero_eq_lsb64,
    getLsbD_zero_ite_bool_one_zero, decide_bool_eq_true,
    Bool.not_and, Bool.not_or, Bool.not_not, Bool.not_true, Bool.not_false,
    Decidable.not_not, not_true_eq_false, not_false_eq_true, ite_true, ite_false, ite_self,
    evalBitfield_w64_sbfm_sxtw, evalBitfield_w64_sbfm_sxtb, evalBitfield_w64_sbfm_sxth,
    evalBitfield_w32_sbfm_sxtb, evalBitfield_w32_sbfm_sxth] at $h:ident
  try vdec_fuse at $h:ident
  try simp (discharger := first | assumption | decide) only [
    sub_ult_iff_range, sub_ule_iff_range,
    add_neg_ult_iff_range, add_neg_ule_iff_range,
    add_ofNat_ult_iff_range, add_ofNat_ule_iff_range,
    ule_sub_iff_outside, ult_sub_iff_outside,
    decide_sub_ult_eq_range, decide_sub_ule_eq_range,
    decide_add_neg_ult_eq_range, decide_add_neg_ule_eq_range,
    ult_sub_eq_range, ule_sub_eq_range,
    evalBitfield_w32_ubfm_lsl, evalBitfield_w32_ubfm_lsr,
    evalBitfield_w64_ubfm_lsl, evalBitfield_w64_ubfm_lsr] at $h:ident
  try simp only [
    Nat.reducePow, Nat.reduceMod, Nat.reduceSub, Nat.reduceAdd, BitVec.reduceOfNat,
    BitVec.reduceOfInt,
    BitVec.reduceOr, BitVec.reduceAnd,
    bv_add_zero, bv_zero_add] at $h:ident))

/-- Run `vdec_norm` across the goal and all hypotheses. -/
macro "vdec_norm" " at " "*" : tactic => `(tactic| (
  try vdec_fuse at *
  try simp only [
    fuse_add_GE, fuse_add_LT, fuse_add_GT, fuse_add_LE, fuse_add_VS, fuse_add_VC,
    condHolds_ite_prop, condHolds_pstate_mk, condHolds_pstate_zero,
    setWidth_self, signExtend_self, setWidth_setWidth_same,
    zeroExtend_zero, signExtend_zero, truncate_zero,
    truncate_zeroExtend_32_64, truncate_signExtend_32_64, truncate_signExtend_32_64_bv32,
    zeroExtend64_and_mask32, mask32_and_zeroExtend64,
    truncate32_and_mask32, truncate32_mask32_and,
    trunc32_add_zext64, trunc32_add_zext64_right,
    trunc32_sub_zext64, trunc32_sub_zext64_right,
    trunc32_neg_zext64, trunc32_shl64,
    bv_add_zero, bv_zero_add, bv_sub_zero, bv_sub_self,
    bv_ofInt_zero, bv_ofInt_ofNat, BitVec.ofInt_ofNat, BitVec.reduceSetWidth,
    bv_zeroExtend_ofNat, Nat.reducePow, Nat.reduceMod, BitVec.reduceOfNat,
    bv_add_ofNat_assoc, bv_add_ofNat_comm_assoc,
    bv_add_ofInt_add_ofNat, bv_add_ofNat_add_ofInt,
    bv_or_zero, bv_zero_or, bv_xor_zero, bv_zero_xor, bv_xor_self,
    bv_and_zero, bv_zero_and, bv_and_allOnes, bv_allOnes_and,
    bv_or_allOnes, bv_allOnes_or, bv_mul_one, bv_one_mul, bv_mul_zero, bv_zero_mul,
    bv_shl_zero, bv_ushr_zero, bv_not_not,
    bv32_and_allOnes, bv32_allOnes_and, bv64_and_allOnes, bv64_allOnes_and,
    bv32_add_allOnes_eq_sub_one, bv32_allOnes_add_eq_sub_one, bv32_sub_allOnes_eq_add_one,
    bv64_add_allOnes_eq_sub_one, bv64_allOnes_add_eq_sub_one, bv64_sub_allOnes_eq_add_one,
    add_eq_zero_iff_eq_neg, add_ne_zero_iff_ne_neg,
    add_beq_zero_eq, add_bne_zero_eq,
    not_lt_iff_le, not_le_iff_lt,
    not_decide_lt_eq_decide_le, not_decide_le_eq_decide_lt,
    not_ult_eq_ule, not_ule_eq_ult,
    not_slt_eq_sle, not_sle_eq_slt,
    not_beq_eq_bne, not_bne_eq_beq,
    ite_bool_one_zero_bne_zero, ite_bool_one_zero_beq_zero, ite_bool_one_zero_beq_one,
    ite_bool_zero_one_bne_zero, ite_bool_zero_one_beq_zero, ite_bool_zero_one_beq_one,
    ite_bool_one_zero_ne_zero_iff, ite_bool_one_zero_eq_zero_iff,
    ite_bool_one_zero_eq_one_iff, ite_bool_zero_one_ne_zero_iff,
    ite_one_zero_ne_zero_iff, ite_one_zero_eq_zero_iff, ite_one_zero_eq_one_iff,
    ite_zero_one_ne_zero_iff, ite_zero_one_eq_zero_iff, ite_zero_one_eq_one_iff,
    ite_one_zero_bne_zero_eq, ite_one_zero_beq_zero_eq, ite_one_zero_beq_one_eq,
    ite_zero_one_bne_zero_eq, ite_zero_one_beq_zero_eq,
    ite_one_zero_zeroExtend, ite_one_zero_truncate,
    and1_eq_zero_iff_lsb32, and1_eq_zero_iff_lsb64,
    and1_beq_zero_eq_lsb32, and1_bne_zero_eq_lsb32,
    and1_beq_zero_eq_lsb64, and1_bne_zero_eq_lsb64,
    getLsbD_zero_ite_bool_one_zero, decide_bool_eq_true,
    Bool.not_and, Bool.not_or, Bool.not_not, Bool.not_true, Bool.not_false,
    Decidable.not_not, not_true_eq_false, not_false_eq_true, ite_true, ite_false, ite_self,
    evalBitfield_w64_sbfm_sxtw, evalBitfield_w64_sbfm_sxtb, evalBitfield_w64_sbfm_sxth,
    evalBitfield_w32_sbfm_sxtb, evalBitfield_w32_sbfm_sxth] at *
  try vdec_fuse at *
  try simp (discharger := first | assumption | decide) only [
    sub_ult_iff_range, sub_ule_iff_range,
    add_neg_ult_iff_range, add_neg_ule_iff_range,
    add_ofNat_ult_iff_range, add_ofNat_ule_iff_range,
    ule_sub_iff_outside, ult_sub_iff_outside,
    decide_sub_ult_eq_range, decide_sub_ule_eq_range,
    decide_add_neg_ult_eq_range, decide_add_neg_ule_eq_range,
    ult_sub_eq_range, ule_sub_eq_range,
    evalBitfield_w32_ubfm_lsl, evalBitfield_w32_ubfm_lsr,
    evalBitfield_w64_ubfm_lsl, evalBitfield_w64_ubfm_lsr] at *
  try simp only [
    Nat.reducePow, Nat.reduceMod, Nat.reduceSub, Nat.reduceAdd, BitVec.reduceOfNat,
    BitVec.reduceOfInt,
    BitVec.reduceOr, BitVec.reduceAnd,
    bv_add_zero, bv_zero_add] at *))

/-- Unfold generated `*HighBlk*` definitions while zeta-reducing non-dependent `have` bindings
    (`zetaHave := true`) so subsequent `rw [readStateMem_...]` / `mprog_*` steps see concrete
    pointer arithmetic instead of opaque local `have` variables. -/
syntax "vdec_step_blk" (" [" Lean.Parser.Tactic.simpLemma,* "]")? (" at " ident)? : tactic

macro_rules
  | `(tactic| vdec_step_blk) =>
      `(tactic| dsimp (config := { zetaHave := true }) only [])
  | `(tactic| vdec_step_blk [$ls,*]) =>
      `(tactic| dsimp (config := { zetaHave := true }) only [$ls,*])
  | `(tactic| vdec_step_blk at $h:ident) =>
      `(tactic| dsimp (config := { zetaHave := true }) only [] at $h:ident)
  | `(tactic| vdec_step_blk [$ls,*] at $h:ident) =>
      `(tactic| dsimp (config := { zetaHave := true }) only [$ls,*] at $h:ident)


/-! ## Sanity Checks -/

private example (a : BitVec 32) (b : BitVec 64) :
    ((a.zeroExtend 64 + b) &&& 0xffffffff#64).truncate 32 = a + b.truncate 32 := by
  vdec_norm

private example (x c : BitVec 32) :
    ConditionHolds .NE (addPState x c) = (x != -c) := by
  vdec_norm

private example (x : BitVec 32) :
    (x - 0x30#32 < 10#32) ↔ (0x30#32 ≤ x ∧ x < 0x30#32 + 10#32) := by
  vdec_norm

private example (a b : BitVec 64) :
    ((if !(a.slt b) then 1#32 else 0#32) != 0#32) = b.sle a := by
  vdec_norm

private example (x : BitVec 32) (h : ¬ (x - 0x30#32 < 10#32)) :
    x < 0x30#32 ∨ 0x30#32 + 10#32 ≤ x := by
  vdec_norm at h
  exact h

private example (x : BitVec 32) (h : x + 0xffffffff#32 = 0#32) :
    x - 1#32 = 0#32 := by
  vdec_norm at *
  exact h

private example (x : BitVec 64) :
    (x + BitVec.ofInt 64 4) + 18446744073709551612#64 = x := by
  vdec_norm

end VDec.High
