/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.Flags

/-!
# Narrow `LowIR` Bit-Vector & Flag Normal Forms (`VDec.IR.BV`)
Focused width-cast, mask, and AArch64 flag normal-form lemmas plus the narrow `ir_bv` tactic.
-/

public section
set_option autoImplicit false
namespace VDec.IR
open Arm64 Carbon

protected theorem truncate32_zeroExtend64 (x : BitVec 32) : (x.zeroExtend 64).truncate 32 = x :=
  BitVec.eq_of_toNat_eq (by
    simp only [BitVec.truncate, BitVec.zeroExtend, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt (Nat.lt_trans x.isLt (by decide : 2 ^ 32 < 2 ^ 64)), Nat.mod_eq_of_lt x.isLt])

theorem zeroExtend64_truncate32_of_lt {x : BitVec 64} (h : x.toNat < 2 ^ 32) :
    (x.truncate 32).zeroExtend 64 = x :=
  BitVec.eq_of_toNat_eq (by
    simp only [BitVec.truncate, BitVec.zeroExtend, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt h, Nat.mod_eq_of_lt x.isLt])

theorem truncate32_ofNat64 (n : Nat) : (BitVec.ofNat 64 n).truncate 32 = BitVec.ofNat 32 n :=
  BitVec.eq_of_toNat_eq (by
    simp only [BitVec.truncate, BitVec.toNat_setWidth, BitVec.toNat_ofNat]
    exact Nat.mod_mod_of_dvd n (by decide))

theorem zeroExtend64_ofNat32 {n : Nat} (h : n < 2 ^ 32) :
    (BitVec.ofNat 32 n).zeroExtend 64 = BitVec.ofNat 64 n :=
  BitVec.eq_of_toNat_eq (by
    simp only [BitVec.zeroExtend, BitVec.toNat_setWidth, BitVec.toNat_ofNat, Nat.mod_eq_of_lt h,
      Nat.mod_eq_of_lt (Nat.lt_trans h (by decide : 2 ^ 32 < 2 ^ 64))])

theorem zeroExtend32_ofNat8 {n : Nat} (h : n < 2 ^ 8) :
    (BitVec.ofNat 8 n).zeroExtend 32 = BitVec.ofNat 32 n :=
  BitVec.eq_of_toNat_eq (by
    simp only [BitVec.zeroExtend, BitVec.toNat_setWidth, BitVec.toNat_ofNat, Nat.mod_eq_of_lt h,
      Nat.mod_eq_of_lt (Nat.lt_trans h (by decide : 2 ^ 8 < 2 ^ 32))])

theorem truncate8_zeroExtend32 (x : BitVec 8) : (x.zeroExtend 32).truncate 8 = x :=
  BitVec.eq_of_toNat_eq (by
    simp only [BitVec.truncate, BitVec.zeroExtend, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt (Nat.lt_trans x.isLt (by decide : 2 ^ 8 < 2 ^ 32)), Nat.mod_eq_of_lt x.isLt])

theorem truncate16_zeroExtend32 (x : BitVec 16) : (x.zeroExtend 32).truncate 16 = x :=
  BitVec.eq_of_toNat_eq (by
    simp only [BitVec.truncate, BitVec.zeroExtend, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt (Nat.lt_trans x.isLt (by decide : 2 ^ 16 < 2 ^ 32)), Nat.mod_eq_of_lt x.isLt])

theorem and_mask_of_lt {w : Nat} {x : BitVec w} {k : Nat} (hk : k < w) (hx : x.toNat < 2 ^ k) :
    x &&& BitVec.ofNat w (2 ^ k - 1) = x := by
  have _ := hk; apply BitVec.eq_of_getLsbD_eq; intro i hi
  rw [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and,
    Nat.testBit_two_pow_sub_one]
  by_cases hik : i < k
  · simp only [decide_eq_true hik, Bool.and_true]
  · have hx0 : x.getLsbD i = false := by
      rw [BitVec.getLsbD, Nat.testBit, Nat.shiftRight_eq_div_pow,
        Nat.div_eq_of_lt (Nat.lt_of_lt_of_le hx (Nat.pow_le_pow_right (by omega) (by omega)))]; rfl
    simp only [hx0, Bool.false_and]

theorem toNat_zeroExtend_eq {w1 w2 : Nat} (hle : w1 ≤ w2) (x : BitVec w1) :
    (x.zeroExtend w2).toNat = x.toNat := by
  simp only [BitVec.zeroExtend, BitVec.toNat_setWidth]
  exact Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le x.isLt (Nat.pow_le_pow_right (by omega) hle))

theorem toNat_truncate_of_lt {w1 w2 : Nat} {x : BitVec w1} (h : x.toNat < 2 ^ w2) :
    (x.truncate w2).toNat = x.toNat := by
  simp only [BitVec.truncate, BitVec.toNat_setWidth]; exact Nat.mod_eq_of_lt h

theorem conditionHolds_CC_subPState_toNat {w : Nat} (a b : BitVec w) :
    ConditionHolds .CC (subPState a b) = decide (a.toNat < b.toNat) := by
  simp only [conditionHolds_CC_subPState, BitVec.lt_def]
theorem conditionHolds_CS_subPState_toNat {w : Nat} (a b : BitVec w) :
    ConditionHolds .CS (subPState a b) = decide (b.toNat ≤ a.toNat) := by
  simp only [conditionHolds_CS_subPState, BitVec.le_def]
theorem conditionHolds_HI_subPState_toNat {w : Nat} (a b : BitVec w) :
    ConditionHolds .HI (subPState a b) = decide (b.toNat < a.toNat) := by
  simp only [conditionHolds_HI_subPState, BitVec.lt_def]
theorem conditionHolds_LS_subPState_toNat {w : Nat} (a b : BitVec w) :
    ConditionHolds .LS (subPState a b) = decide (a.toNat ≤ b.toNat) := by
  simp only [conditionHolds_LS_subPState, BitVec.le_def]
theorem conditionHolds_EQ_logicalPState_decide {w : Nat} (r : BitVec w) :
    ConditionHolds .EQ (logicalPState r) = decide (r = 0#w) := by
  rw [conditionHolds_EQ_logicalPState, Bool.eq_iff_iff]; simp only [beq_iff_eq, decide_eq_true_eq]
theorem conditionHolds_NE_logicalPState_decide {w : Nat} (r : BitVec w) :
    ConditionHolds .NE (logicalPState r) = decide (r ≠ 0#w) := by
  rw [conditionHolds_NE_logicalPState, Bool.eq_iff_iff]; simp only [bne_iff_ne, decide_eq_true_eq]
theorem subPState_c_eq_decide {w : Nat} (a b : BitVec w) :
    (subPState a b).c = decide (b.toNat ≤ a.toNat) := conditionHolds_CS_subPState_toNat a b

/-- Signed `LE` on `subPState (a.zeroExtend 32) b` for an 8-bit `a` and non-negative 32-bit `b`
    reduces directly to `decide (a.toNat ≤ b.toNat)`. -/
theorem conditionHolds_LE_subPState_zeroExtend32_u8 (a : BitVec 8) (b : BitVec 32)
    (hb : b.toNat < 2 ^ 31 := by decide) :
    ConditionHolds .LE (subPState (a.zeroExtend 32) b) = decide (a.toNat ≤ b.toNat) := by
  rw [conditionHolds_LE_subPState, BitVec.sle_eq_decide]
  have ha : (a.zeroExtend 32).toNat = a.toNat := toNat_zeroExtend_eq (by decide) a
  have ha_int : (a.zeroExtend 32).toInt = Int.ofNat a.toNat := by
    rw [BitVec.toInt_eq_toNat_cond, ha, ite_eq_left (by have := a.isLt; omega)]; rfl
  have hb_int : b.toInt = Int.ofNat b.toNat := by
    rw [BitVec.toInt_eq_toNat_cond, ite_eq_left (by omega)]; rfl
  rw [ha_int, hb_int]; simp

/-- Signed `LE` on `subPState b (a.zeroExtend 32)` for non-negative 32-bit `b` and 8-bit `a`. -/
theorem conditionHolds_LE_subPState_u8_right (b : BitVec 32) (a : BitVec 8)
    (hb : b.toNat < 2 ^ 31 := by decide) :
    ConditionHolds .LE (subPState b (a.zeroExtend 32)) = decide (b.toNat ≤ a.toNat) := by
  rw [conditionHolds_LE_subPState, BitVec.sle_eq_decide]
  have ha : (a.zeroExtend 32).toNat = a.toNat := toNat_zeroExtend_eq (by decide) a
  have ha_int : (a.zeroExtend 32).toInt = Int.ofNat a.toNat := by
    rw [BitVec.toInt_eq_toNat_cond, ha, ite_eq_left (by have := a.isLt; omega)]; rfl
  have hb_int : b.toInt = Int.ofNat b.toNat := by
    rw [BitVec.toInt_eq_toNat_cond, ite_eq_left (by omega)]; rfl
  rw [ha_int, hb_int]; simp

/-- Signed `LE` on `subPState` of two 8-bit values zero-extended to 32 bits. -/
theorem conditionHolds_LE_subPState_zeroExtend32_u8_u8 (a b : BitVec 8) :
    ConditionHolds .LE (subPState (a.zeroExtend 32) (b.zeroExtend 32)) =
      decide (a.toNat ≤ b.toNat) := by
  have hb : (b.zeroExtend 32).toNat < 2 ^ 31 := by
    rw [toNat_zeroExtend_eq (by decide) b]; have := b.isLt; omega
  rw [conditionHolds_LE_subPState_zeroExtend32_u8 a (b.zeroExtend 32) hb,
    toNat_zeroExtend_eq (by decide) b]

/-- 64-bit `SBFM` (`SXTW`, `immr = 0, imms = 31`) reduces to `(src.truncate 32).signExtend 64`. -/
theorem evalBitfield_w64_sbfm_sxtw (dst src : BitVec 64) :
    Arm64.evalBitfield .W64 .SBFM dst src 0 31 = (src.truncate 32).signExtend 64 := by
  unfold Arm64.evalBitfield
  simp only [show (31 : Nat) % 64 = 31 from rfl, show (31 : Nat) + 1 ≠ 64 by decide,
    Nat.zero_mod, Nat.sub_zero, Nat.zero_le,
    show (Arm64.BitfieldOp.SBFM == Arm64.BitfieldOp.UBFM) = false from rfl,
    show (Arm64.BitfieldOp.SBFM == Arm64.BitfieldOp.SBFM) = true from rfl,
    Bool.false_and, Bool.true_and, Bool.false_eq_true, beq_iff_eq, ↓reduceIte,
    BitVec.ushiftRight_zero]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_not,
    BitVec.getLsbD_ofNat, hi, decide_true, Bool.true_and,
    BitVec.getLsbD_signExtend, BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth,
    BitVec.msb_eq_getLsbD_last]
  have hmask : (Nat.shiftLeft 1 (31 + 1) - 1).testBit i = decide (i < 32) := by
    have hEq : Nat.shiftLeft 1 (31 + 1) - 1 = 2 ^ 32 - 1 := by decide
    rw [hEq, Nat.testBit_two_pow_sub_one]
  rw [hmask]
  by_cases hlt : i < 32
  · simp [hlt]
  · cases hsign : src.getLsbD 31
    · simp [hlt]
    · have hff : (18446744073709551615#64).getLsbD i = true := by
        have hEq : (18446744073709551615#64 : BitVec 64) = BitVec.allOnes 64 := rfl
        rw [hEq, BitVec.getLsbD_allOnes]
        exact decide_eq_true hi
      simp [hlt, hff]

/-- Normalize `LowIR` width casts, bitmasks, and flags via a closed `simp only` list. -/
macro "ir_bv" : tactic => `(tactic| simp (discharger := first | assumption | decide) only [
  VDec.IR.truncate32_zeroExtend64, zeroExtend64_truncate32_of_lt, truncate32_ofNat64, zeroExtend64_ofNat32,
  zeroExtend32_ofNat8, truncate8_zeroExtend32, truncate16_zeroExtend32, and_mask_of_lt,
  toNat_zeroExtend_eq, toNat_truncate_of_lt, conditionHolds_CC_subPState_toNat,
  conditionHolds_CS_subPState_toNat, conditionHolds_HI_subPState_toNat,
  conditionHolds_LS_subPState_toNat, conditionHolds_EQ_logicalPState_decide,
  conditionHolds_NE_logicalPState_decide, subPState_c_eq_decide,
  conditionHolds_LE_subPState_zeroExtend32_u8_u8,
  conditionHolds_LE_subPState_zeroExtend32_u8,
  conditionHolds_LE_subPState_u8_right,
  VDec.IR.evalBitfield_w64_sbfm_sxtw])
/-- Normalize `LowIR` width casts, bitmasks, and flags in hypothesis `h`. -/
macro "ir_bv" "at" h:ident : tactic => `(tactic| simp (discharger := first | assumption | decide) only [
  VDec.IR.truncate32_zeroExtend64, zeroExtend64_truncate32_of_lt, truncate32_ofNat64, zeroExtend64_ofNat32,
  zeroExtend32_ofNat8, truncate8_zeroExtend32, truncate16_zeroExtend32, and_mask_of_lt,
  toNat_zeroExtend_eq, toNat_truncate_of_lt, conditionHolds_CC_subPState_toNat,
  conditionHolds_CS_subPState_toNat, conditionHolds_HI_subPState_toNat,
  conditionHolds_LS_subPState_toNat, conditionHolds_EQ_logicalPState_decide,
  conditionHolds_NE_logicalPState_decide, subPState_c_eq_decide,
  conditionHolds_LE_subPState_zeroExtend32_u8_u8,
  conditionHolds_LE_subPState_zeroExtend32_u8,
  conditionHolds_LE_subPState_u8_right,
  VDec.IR.evalBitfield_w64_sbfm_sxtw] at $h:ident)
end VDec.IR
