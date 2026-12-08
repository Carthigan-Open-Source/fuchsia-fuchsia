/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.Flags
public import ProofLib.BV.Solve
public import ProofLib.VDec.IR.BV
public meta import Lean
public meta import ProofLib.BV.BitExt

/-!
# Flag-Fusion & Width-Cast Normalizer (`ProofLib.VDec.High.Fuse`)

Closed `ConditionHolds` fusion lemmas for `Carbon.subPState`, `Carbon.logicalPState`, and
`Carbon.addPState`, together with bit-vector width-cast and algebraic identities common in
decompiled pure Lean functions, the closed `vdec_fuse` / `vdec_fuse_eq` tactics, and the
one-line `vdec_bv_solve_fast` / `vdec_bv_solve` closers wired to `ProofLib.BV.Solve`.

Every lemma in `vdec_fuse` keeps `AddWithCarry`, `subPState`, `addPState`, and `logicalPState`
un-unfolded so rewriting stays linear and predictable.
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Carbon

/-! ## Unconditional & Conditional `ConditionHolds` Fusion -/

theorem fuse_AL (ps : PState) : ConditionHolds .AL ps = true :=
  conditionHolds_AL ps

theorem fuse_NV (ps : PState) : ConditionHolds .NV ps = true :=
  conditionHolds_NV ps

theorem conditionHolds_ite (c : CondCode) (b : Bool) (ps₁ ps₂ : PState) :
    ConditionHolds c (if b then ps₁ else ps₂) =
      if b then ConditionHolds c ps₁ else ConditionHolds c ps₂ := by
  cases b <;> rfl

/-! ## `subPState` (`CMP` / `SUBS`) Fusion -/

theorem fuse_sub_EQ {w : Nat} (a b : BitVec w) :
    ConditionHolds .EQ (subPState a b) = (a == b) :=
  conditionHolds_EQ_subPState a b

theorem fuse_sub_NE {w : Nat} (a b : BitVec w) :
    ConditionHolds .NE (subPState a b) = (a != b) :=
  conditionHolds_NE_subPState a b

theorem fuse_sub_CS {w : Nat} (a b : BitVec w) :
    ConditionHolds .CS (subPState a b) = decide (b ≤ a) :=
  conditionHolds_CS_subPState a b

theorem fuse_sub_CC {w : Nat} (a b : BitVec w) :
    ConditionHolds .CC (subPState a b) = decide (a < b) :=
  conditionHolds_CC_subPState a b

theorem fuse_sub_HI {w : Nat} (a b : BitVec w) :
    ConditionHolds .HI (subPState a b) = decide (b < a) :=
  conditionHolds_HI_subPState a b

theorem fuse_sub_LS {w : Nat} (a b : BitVec w) :
    ConditionHolds .LS (subPState a b) = decide (a ≤ b) :=
  conditionHolds_LS_subPState a b

theorem fuse_sub_MI {w : Nat} (a b : BitVec w) :
    ConditionHolds .MI (subPState a b) = (a - b).msb :=
  conditionHolds_MI_subPState a b

theorem fuse_sub_PL {w : Nat} (a b : BitVec w) :
    ConditionHolds .PL (subPState a b) = !(a - b).msb :=
  conditionHolds_PL_subPState a b

theorem fuse_sub_GE {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .GE (subPState a b) = b.sle a :=
  conditionHolds_GE_subPState a b

theorem fuse_sub_LT {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .LT (subPState a b) = a.slt b :=
  conditionHolds_LT_subPState a b

theorem fuse_sub_GT {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .GT (subPState a b) = b.slt a :=
  conditionHolds_GT_subPState a b

theorem fuse_sub_LE {w : Nat} [NeZero w] (a b : BitVec w) :
    ConditionHolds .LE (subPState a b) = a.sle b :=
  conditionHolds_LE_subPState a b

theorem fuse_sub_GE_of_pos {w : Nat} (hw : 0 < w) (a b : BitVec w) :
    ConditionHolds .GE (subPState a b) = b.sle a :=
  conditionHolds_GE_sub_of_pos hw a b

theorem fuse_sub_LT_of_pos {w : Nat} (hw : 0 < w) (a b : BitVec w) :
    ConditionHolds .LT (subPState a b) = a.slt b :=
  conditionHolds_LT_sub_of_pos hw a b

theorem fuse_sub_GT_of_pos {w : Nat} (hw : 0 < w) (a b : BitVec w) :
    ConditionHolds .GT (subPState a b) = b.slt a :=
  conditionHolds_GT_sub_of_pos hw a b

theorem fuse_sub_LE_of_pos {w : Nat} (hw : 0 < w) (a b : BitVec w) :
    ConditionHolds .LE (subPState a b) = a.sle b :=
  conditionHolds_LE_sub_of_pos hw a b

theorem fuse_sub_AL {w : Nat} (a b : BitVec w) :
    ConditionHolds .AL (subPState a b) = true :=
  conditionHolds_AL _

theorem fuse_sub_NV {w : Nat} (a b : BitVec w) :
    ConditionHolds .NV (subPState a b) = true :=
  conditionHolds_NV _

/-! ## `logicalPState` (`TST` / `ANDS` / `BICS`) Fusion -/

theorem fuse_logical_EQ {w : Nat} (r : BitVec w) :
    ConditionHolds .EQ (logicalPState r) = (r == 0#w) :=
  conditionHolds_EQ_logicalPState r

theorem fuse_logical_NE {w : Nat} (r : BitVec w) :
    ConditionHolds .NE (logicalPState r) = (r != 0#w) :=
  conditionHolds_NE_logicalPState r

theorem fuse_logical_MI {w : Nat} (r : BitVec w) :
    ConditionHolds .MI (logicalPState r) = r.msb :=
  conditionHolds_MI_logicalPState r

theorem fuse_logical_PL {w : Nat} (r : BitVec w) :
    ConditionHolds .PL (logicalPState r) = !r.msb :=
  conditionHolds_PL_logicalPState r

theorem fuse_logical_CS {w : Nat} (r : BitVec w) :
    ConditionHolds .CS (logicalPState r) = false :=
  conditionHolds_CS_logicalPState r

theorem fuse_logical_CC {w : Nat} (r : BitVec w) :
    ConditionHolds .CC (logicalPState r) = true :=
  conditionHolds_CC_logicalPState r

theorem fuse_logical_VS {w : Nat} (r : BitVec w) :
    ConditionHolds .VS (logicalPState r) = false :=
  conditionHolds_VS_logicalPState r

theorem fuse_logical_VC {w : Nat} (r : BitVec w) :
    ConditionHolds .VC (logicalPState r) = true :=
  conditionHolds_VC_logicalPState r

theorem fuse_logical_HI {w : Nat} (r : BitVec w) :
    ConditionHolds .HI (logicalPState r) = false :=
  conditionHolds_HI_logicalPState r

theorem fuse_logical_LS {w : Nat} (r : BitVec w) :
    ConditionHolds .LS (logicalPState r) = true :=
  conditionHolds_LS_logicalPState r

theorem fuse_logical_GE {w : Nat} (r : BitVec w) :
    ConditionHolds .GE (logicalPState r) = !r.msb :=
  conditionHolds_GE_logicalPState r

theorem fuse_logical_LT {w : Nat} (r : BitVec w) :
    ConditionHolds .LT (logicalPState r) = r.msb :=
  conditionHolds_LT_logicalPState r

/-! ## `addPState` (`CMN` / `ADDS`) Fusion -/

theorem fuse_add_EQ {w : Nat} (a b : BitVec w) :
    ConditionHolds .EQ (addPState a b) = ((a + b) == 0#w) :=
  conditionHolds_EQ_addPState a b

theorem fuse_add_NE {w : Nat} (a b : BitVec w) :
    ConditionHolds .NE (addPState a b) = ((a + b) != 0#w) :=
  conditionHolds_NE_addPState a b

theorem fuse_add_CS {w : Nat} (a b : BitVec w) :
    ConditionHolds .CS (addPState a b) = decide (2 ^ w ≤ a.toNat + b.toNat) :=
  conditionHolds_CS_addPState a b

theorem fuse_add_CC {w : Nat} (a b : BitVec w) :
    ConditionHolds .CC (addPState a b) = decide (a.toNat + b.toNat < 2 ^ w) :=
  conditionHolds_CC_addPState a b

theorem fuse_add_MI {w : Nat} (a b : BitVec w) :
    ConditionHolds .MI (addPState a b) = (a + b).msb :=
  conditionHolds_MI_addPState a b

theorem fuse_add_PL {w : Nat} (a b : BitVec w) :
    ConditionHolds .PL (addPState a b) = !(a + b).msb :=
  conditionHolds_PL_addPState a b

theorem fuse_add_HI {w : Nat} (a b : BitVec w) :
    ConditionHolds .HI (addPState a b) = decide (2 ^ w < a.toNat + b.toNat) := by
  have hc : (addPState a b).c = decide (2 ^ w ≤ a.toNat + b.toNat) :=
    conditionHolds_CS_addPState a b
  have hz : (addPState a b).z = ((a + b) == 0#w) :=
    conditionHolds_EQ_addPState a b
  change ((addPState a b).c && !(addPState a b).z) = decide (2 ^ w < a.toNat + b.toNat)
  rw [hc, hz, Bool.eq_iff_iff]
  have ha := a.isLt
  have hb := b.isLt
  simp only [Bool.and_eq_true, Bool.not_eq_true', beq_eq_false_iff_ne, decide_eq_true_eq]
  constructor
  · rintro ⟨hle, hne⟩
    have hmod : (a.toNat + b.toNat) % 2 ^ w ≠ 0 := by
      intro h0
      apply hne
      apply BitVec.eq_of_toNat_eq
      simpa [BitVec.toNat_add] using h0
    have : a.toNat + b.toNat ≠ 2 ^ w := by
      intro heq; apply hmod; rw [heq, Nat.mod_self]
    omega
  · intro hlt
    refine ⟨by omega, ?_⟩
    intro heq
    have h0 : (a.toNat + b.toNat) % 2 ^ w = 0 := by
      have := congrArg BitVec.toNat heq
      simpa [BitVec.toNat_add] using this
    have hsub : (a.toNat + b.toNat) % 2 ^ w = a.toNat + b.toNat - 2 ^ w := by
      rw [Nat.mod_eq_sub_mod (by omega), Nat.mod_eq_of_lt (by omega)]
    omega

theorem fuse_add_LS {w : Nat} (a b : BitVec w) :
    ConditionHolds .LS (addPState a b) = decide (a.toNat + b.toNat ≤ 2 ^ w) := by
  have hhi := fuse_add_HI a b
  change (!ConditionHolds .HI (addPState a b)) = decide (a.toNat + b.toNat ≤ 2 ^ w)
  rw [hhi, Bool.eq_iff_iff]
  simp only [Bool.not_eq_true', decide_eq_false_iff_not, decide_eq_true_eq]
  omega

/-! ## Width-Cast, Boolean, & Bit-Vector Algebraic Normal Forms -/

theorem zeroExtend_self {w : Nat} (x : BitVec w) : x.zeroExtend w = x :=
  BitVec.eq_of_toNat_eq (by simp only [BitVec.zeroExtend, BitVec.toNat_setWidth, Nat.mod_eq_of_lt x.isLt])

theorem truncate_self {w : Nat} (x : BitVec w) : x.truncate w = x :=
  BitVec.eq_of_toNat_eq (by simp only [BitVec.truncate, BitVec.toNat_setWidth, Nat.mod_eq_of_lt x.isLt])

theorem zeroExtend_zeroExtend_of_le {w₁ w₂ w₃ : Nat} (h : w₁ ≤ w₂) (x : BitVec w₁) :
    (x.zeroExtend w₂).zeroExtend w₃ = x.zeroExtend w₃ :=
  BitVec.eq_of_toNat_eq (by
    have hlt : x.toNat < 2 ^ w₂ := Nat.lt_of_lt_of_le x.isLt (Nat.pow_le_pow_right (by decide) h)
    simp only [BitVec.zeroExtend, BitVec.toNat_setWidth, Nat.mod_eq_of_lt hlt])

theorem truncate_zeroExtend_of_le {w₁ w₂ w₃ : Nat} (h : w₁ ≤ w₂) (x : BitVec w₁) :
    (x.zeroExtend w₂).truncate w₃ = x.zeroExtend w₃ :=
  zeroExtend_zeroExtend_of_le h x

theorem zeroExtend64_zeroExtend32_bv8 (b : BitVec 8) :
    (b.zeroExtend 32).zeroExtend 64 = b.zeroExtend 64 :=
  zeroExtend_zeroExtend_of_le (by decide : 8 ≤ 32) b

theorem zeroExtend64_zeroExtend32_bv16 (b : BitVec 16) :
    (b.zeroExtend 32).zeroExtend 64 = b.zeroExtend 64 :=
  zeroExtend_zeroExtend_of_le (by decide : 16 ≤ 32) b

theorem truncate32_zeroExtend64_bv8 (b : BitVec 8) :
    (b.zeroExtend 64).truncate 32 = b.zeroExtend 32 :=
  truncate_zeroExtend_of_le (by decide : 8 ≤ 64) b

theorem truncate32_zeroExtend64_bv16 (b : BitVec 16) :
    (b.zeroExtend 64).truncate 32 = b.zeroExtend 32 :=
  truncate_zeroExtend_of_le (by decide : 16 ≤ 64) b

theorem truncate8_zeroExtend64 (b : BitVec 8) : (b.zeroExtend 64).truncate 8 = b :=
  (truncate_zeroExtend_of_le (by decide : 8 ≤ 64) b).trans (zeroExtend_self b)

theorem truncate16_zeroExtend64 (b : BitVec 16) : (b.zeroExtend 64).truncate 16 = b :=
  (truncate_zeroExtend_of_le (by decide : 16 ≤ 64) b).trans (zeroExtend_self b)

theorem truncate64_zeroExtend128 (x : BitVec 64) : (x.zeroExtend 128).truncate 64 = x :=
  (truncate_zeroExtend_of_le (by decide : 64 ≤ 128) x).trans (zeroExtend_self x)

/-! ## Rotate (`ROR`) & Extract (`EXTR`) Canonical Normal Forms -/

theorem rotateRight_zero_bv {w : Nat} (x : BitVec w) : BitVec.rotateRight x 0 = x := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp [hi]

theorem rotateRight64_mod (x : BitVec 64) (n : Nat) :
    BitVec.rotateRight x (n % 64) = BitVec.rotateRight x n := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp [hi]

theorem rotateRight32_mod (x : BitVec 32) (n : Nat) :
    BitVec.rotateRight x (n % 32) = BitVec.rotateRight x n := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp [hi]

theorem rotateRight64_ofNat (x : BitVec 64) (k : Nat) :
    BitVec.rotateRight x (BitVec.ofNat 64 k).toNat = BitVec.rotateRight x k := by
  rw [← rotateRight64_mod x (BitVec.ofNat 64 k).toNat, ← rotateRight64_mod x k]
  simp only [BitVec.toNat_ofNat]
  rw [Nat.mod_mod_of_dvd k (by decide : 64 ∣ 2 ^ 64)]

theorem rotateRight32_ofNat (x : BitVec 32) (k : Nat) :
    BitVec.rotateRight x (BitVec.ofNat 32 k).toNat = BitVec.rotateRight x k := by
  rw [← rotateRight32_mod x (BitVec.ofNat 32 k).toNat, ← rotateRight32_mod x k]
  simp only [BitVec.toNat_ofNat]
  rw [Nat.mod_mod_of_dvd k (by decide : 32 ∣ 2 ^ 32)]

theorem extr64_zero (rn rm : BitVec 64) : ((rn ++ rm) >>> 0).truncate 64 = rm := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    BitVec.getLsbD_append, Nat.zero_add, hi, decide_true, Bool.true_and, ↓reduceIte]

theorem extr32_zero (rn rm : BitVec 32) : ((rn ++ rm) >>> 0).truncate 32 = rm := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    BitVec.getLsbD_append, Nat.zero_add, hi, decide_true, Bool.true_and, ↓reduceIte]

theorem extr64_self_eq_rotateRight {x : BitVec 64} {k : Nat} (hk : k < 64) :
    ((x ++ x) >>> k).truncate 64 = BitVec.rotateRight x k := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    BitVec.getLsbD_append, BitVec.getLsbD_rotateRight, hi, decide_true, Bool.true_and,
    Nat.mod_eq_of_lt hk]
  by_cases hlt : k + i < 64
  · have h1 : i < 64 - k := by omega
    simp [hlt, h1]
  · have h1 : ¬ (i < 64 - k) := by omega
    have heq : k + i - 64 = i - (64 - k) := by omega
    simp [hlt, h1, heq]

theorem extr32_self_eq_rotateRight {x : BitVec 32} {k : Nat} (hk : k < 32) :
    ((x ++ x) >>> k).truncate 32 = BitVec.rotateRight x k := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    BitVec.getLsbD_append, BitVec.getLsbD_rotateRight, hi, decide_true, Bool.true_and,
    Nat.mod_eq_of_lt hk]
  by_cases hlt : k + i < 32
  · have h1 : i < 32 - k := by omega
    simp [hlt, h1]
  · have h1 : ¬ (i < 32 - k) := by omega
    have heq : k + i - 32 = i - (32 - k) := by omega
    simp [hlt, h1, heq]

theorem extr64_self_mod (x : BitVec 64) (lsb : Nat) :
    ((x ++ x) >>> (lsb % 64)).truncate 64 = BitVec.rotateRight x lsb :=
  (extr64_self_eq_rotateRight (Nat.mod_lt lsb (by decide))).trans (rotateRight64_mod x lsb)

theorem extr32_self_mod (x : BitVec 32) (lsb : Nat) :
    ((x ++ x) >>> (lsb % 32)).truncate 32 = BitVec.rotateRight x lsb :=
  (extr32_self_eq_rotateRight (Nat.mod_lt lsb (by decide))).trans (rotateRight32_mod x lsb)

/-! ## `Arm64.evalBitfield .BFM` & Shifted-Field Mask Lemmas -/

private theorem bfm_beq_ubfm : (BitfieldOp.BFM == BitfieldOp.UBFM) = false := rfl
private theorem bfm_beq_sbfm : (BitfieldOp.BFM == BitfieldOp.SBFM) = false := rfl

private theorem shiftLeft_one_eq_two_pow (k : Nat) : Nat.shiftLeft 1 k = 2 ^ k := by
  change 1 <<< k = 2 ^ k
  rw [Nat.shiftLeft_eq, Nat.one_mul]

theorem evalBitfield_W64_BFM_ge (dst src : BitVec 64) {immr imms : Nat}
    (h : imms % 64 ≥ immr % 64) :
    Arm64.evalBitfield .W64 .BFM dst src immr imms =
      (dst &&& ~~~(BitVec.ofNat 64 (2 ^ (imms % 64 - immr % 64 + 1) - 1))) |||
        ((src >>> (immr % 64)) &&&
          BitVec.ofNat 64 (2 ^ (imms % 64 - immr % 64 + 1) - 1)) := by
  unfold Arm64.evalBitfield
  simp only [bfm_beq_ubfm, bfm_beq_sbfm, Bool.false_and, Bool.false_eq_true, ↓reduceIte, h,
    shiftLeft_one_eq_two_pow]

theorem evalBitfield_W64_BFM_lt (dst src : BitVec 64) {immr imms : Nat}
    (h : imms % 64 < immr % 64) :
    Arm64.evalBitfield .W64 .BFM dst src immr imms =
      (dst &&& ~~~(BitVec.ofNat 64 (2 ^ (imms % 64 + 1) - 1) <<< (64 - immr % 64))) |||
        ((src &&& BitVec.ofNat 64 (2 ^ (imms % 64 + 1) - 1)) <<< (64 - immr % 64)) := by
  unfold Arm64.evalBitfield
  have hnot : ¬ (imms % 64 ≥ immr % 64) := by omega
  simp only [bfm_beq_ubfm, bfm_beq_sbfm, Bool.false_and, Bool.false_eq_true, ↓reduceIte, hnot,
    shiftLeft_one_eq_two_pow]

theorem evalBitfield_W32_BFM_ge (dst src : BitVec 64) {immr imms : Nat}
    (h : imms % 32 ≥ immr % 32) :
    Arm64.evalBitfield .W32 .BFM dst src immr imms =
      ((((dst.truncate 32).zeroExtend 64 &&&
          ~~~(BitVec.ofNat 64 (2 ^ (imms % 32 - immr % 32 + 1) - 1))) |||
        ((((src.truncate 32).zeroExtend 64) >>> (immr % 32)) &&&
          BitVec.ofNat 64 (2 ^ (imms % 32 - immr % 32 + 1) - 1))).truncate 32).zeroExtend 64 := by
  unfold Arm64.evalBitfield
  simp only [bfm_beq_ubfm, bfm_beq_sbfm, Bool.false_and, Bool.false_eq_true, ↓reduceIte, h,
    shiftLeft_one_eq_two_pow]

theorem evalBitfield_W32_BFM_lt (dst src : BitVec 64) {immr imms : Nat}
    (h : imms % 32 < immr % 32) :
    Arm64.evalBitfield .W32 .BFM dst src immr imms =
      ((((dst.truncate 32).zeroExtend 64 &&&
          ~~~(BitVec.ofNat 64 (2 ^ (imms % 32 + 1) - 1) <<< (32 - immr % 32))) |||
        (((src.truncate 32).zeroExtend 64 &&&
          BitVec.ofNat 64 (2 ^ (imms % 32 + 1) - 1)) <<< (32 - immr % 32))).truncate 32).zeroExtend 64 := by
  unfold Arm64.evalBitfield
  have hnot : ¬ (imms % 32 ≥ immr % 32) := by omega
  simp only [bfm_beq_ubfm, bfm_beq_sbfm, Bool.false_and, Bool.false_eq_true, ↓reduceIte, hnot,
    shiftLeft_one_eq_two_pow]

theorem evalBitfield_W32_BFM_ge_trunc32 (dst src : BitVec 32) {immr imms : Nat}
    (h : imms % 32 ≥ immr % 32) :
    (Arm64.evalBitfield .W32 .BFM (dst.zeroExtend 64) (src.zeroExtend 64) immr imms).truncate 32 =
      (dst &&& ~~~(BitVec.ofNat 32 (2 ^ (imms % 32 - immr % 32 + 1) - 1))) |||
        ((src >>> (immr % 32)) &&&
          BitVec.ofNat 32 (2 ^ (imms % 32 - immr % 32 + 1) - 1)) := by
  rw [evalBitfield_W32_BFM_ge _ _ h, VDec.IR.truncate32_zeroExtend64,
    VDec.IR.truncate32_zeroExtend64, VDec.IR.truncate32_zeroExtend64]
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth,
    BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_not,
    BitVec.getLsbD_ushiftRight, BitVec.getLsbD_ofNat, Nat.testBit_two_pow_sub_one,
    hi, decide_true, Bool.true_and, show i < 64 by omega]
  by_cases hsh : immr % 32 + i < 32
  · simp [hsh, show immr % 32 + i < 64 by omega]
  · have : imms % 32 < 32 := Nat.mod_lt _ (by decide)
    simp [show ¬(i < imms % 32 - immr % 32 + 1) by omega]

theorem evalBitfield_W32_BFM_lt_trunc32 (dst src : BitVec 32) {immr imms : Nat}
    (h : imms % 32 < immr % 32) :
    (Arm64.evalBitfield .W32 .BFM (dst.zeroExtend 64) (src.zeroExtend 64) immr imms).truncate 32 =
      (dst &&& ~~~(BitVec.ofNat 32 (2 ^ (imms % 32 + 1) - 1) <<< (32 - immr % 32))) |||
        ((src &&& BitVec.ofNat 32 (2 ^ (imms % 32 + 1) - 1)) <<< (32 - immr % 32)) := by
  rw [evalBitfield_W32_BFM_lt _ _ h, VDec.IR.truncate32_zeroExtend64,
    VDec.IR.truncate32_zeroExtend64, VDec.IR.truncate32_zeroExtend64]
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth,
    BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_not,
    BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ofNat, Nat.testBit_two_pow_sub_one,
    hi, decide_true, Bool.true_and, show i < 64 by omega]
  by_cases hpos : 32 - immr % 32 ≤ i
  · simp [show ¬(i < 32 - immr % 32) by omega,
      show i - (32 - immr % 32) < 32 by omega, show i - (32 - immr % 32) < 64 by omega]
  · simp [show i < 32 - immr % 32 by omega]

theorem getLsbD_shifted_mask_eq {w len pos i : Nat} (m : BitVec w)
    (hlen : pos + len ≤ w)
    (hm : m = (BitVec.ofNat w (2 ^ len - 1)) <<< pos) :
    m.getLsbD i = (decide (pos ≤ i) && decide (i < pos + len)) := by
  subst hm
  simp only [BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ofNat, Nat.testBit_two_pow_sub_one]
  by_cases h1 : pos ≤ i <;> by_cases h2 : i < pos + len
  · simp [h1, h2, show i < w by omega, show i - pos < w by omega, show i - pos < len by omega]
  · simp [h1, h2, show ¬(i - pos < len) by omega]
  · simp [h1, h2]
  · simp [h1, h2]

theorem getLsbD_not_shifted_mask_eq {w len pos i : Nat} (m : BitVec w)
    (hlen : pos + len ≤ w)
    (hm : m = ~~~((BitVec.ofNat w (2 ^ len - 1)) <<< pos)) :
    m.getLsbD i = (decide (i < w) && !(decide (pos ≤ i) && decide (i < pos + len))) := by
  subst hm
  rw [BitVec.getLsbD_not, getLsbD_shifted_mask_eq _ hlen rfl]

theorem toNat_zeroExtend_of_le {w₁ w₂ : Nat} (h : w₁ ≤ w₂) (x : BitVec w₁) :
    (x.zeroExtend w₂).toNat = x.toNat := by
  simp only [BitVec.zeroExtend, BitVec.toNat_setWidth]
  exact Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le x.isLt (Nat.pow_le_pow_right (by decide) h))

theorem toNat_zeroExtend64_32 (x : BitVec 32) : (x.zeroExtend 64).toNat = x.toNat :=
  toNat_zeroExtend_of_le (by decide) x

theorem toNat_zeroExtend64_16 (x : BitVec 16) : (x.zeroExtend 64).toNat = x.toNat :=
  toNat_zeroExtend_of_le (by decide) x

theorem toNat_zeroExtend64_8 (x : BitVec 8) : (x.zeroExtend 64).toNat = x.toNat :=
  toNat_zeroExtend_of_le (by decide) x

theorem toNat_zeroExtend32_16 (x : BitVec 16) : (x.zeroExtend 32).toNat = x.toNat :=
  toNat_zeroExtend_of_le (by decide) x

theorem toNat_zeroExtend32_8 (x : BitVec 8) : (x.zeroExtend 32).toNat = x.toNat :=
  toNat_zeroExtend_of_le (by decide) x

theorem sub_zero_bv {w : Nat} (x : BitVec w) : x - 0#w = x :=
  BitVec.sub_zero x

theorem add_zero_bv {w : Nat} (x : BitVec w) : x + 0#w = x :=
  BitVec.add_zero x

theorem zero_add_bv {w : Nat} (x : BitVec w) : 0#w + x = x :=
  BitVec.zero_add x

theorem sub_self_bv {w : Nat} (x : BitVec w) : x - x = 0#w :=
  BitVec.sub_self x

theorem or_zero_bv {w : Nat} (x : BitVec w) : x ||| 0#w = x :=
  BitVec.or_zero

theorem zero_or_bv {w : Nat} (x : BitVec w) : 0#w ||| x = x :=
  BitVec.zero_or

theorem or_self_bv {w : Nat} (x : BitVec w) : x ||| x = x :=
  BitVec.or_self

theorem and_zero_bv {w : Nat} (x : BitVec w) : x &&& 0#w = 0#w :=
  BitVec.and_zero

theorem zero_and_bv {w : Nat} (x : BitVec w) : 0#w &&& x = 0#w :=
  BitVec.zero_and

theorem and_self_bv {w : Nat} (x : BitVec w) : x &&& x = x :=
  BitVec.and_self

theorem xor_zero_bv {w : Nat} (x : BitVec w) : x ^^^ 0#w = x :=
  BitVec.xor_zero

theorem zero_xor_bv {w : Nat} (x : BitVec w) : 0#w ^^^ x = x :=
  BitVec.zero_xor

theorem xor_self_bv {w : Nat} (x : BitVec w) : x ^^^ x = 0#w :=
  BitVec.xor_self

theorem not_beq_eq_bne {α : Type} [BEq α] (a b : α) : (!(a == b)) = (a != b) :=
  rfl

theorem not_bne_eq_beq {α : Type} [BEq α] (a b : α) : (!(a != b)) = (a == b) := by
  simp only [bne, Bool.not_not]

theorem decide_ult_eq_blt {w : Nat} (a b : BitVec w) :
    decide (a < b) = a.ult b := by
  simp only [BitVec.ult, BitVec.lt_def]

theorem decide_ule_eq_ble {w : Nat} (a b : BitVec w) :
    decide (a ≤ b) = a.ule b := by
  simp only [BitVec.ule, BitVec.le_def]

theorem beq_zeroExtend_of_le {w₁ w₂ : Nat} (h : w₁ ≤ w₂) (a b : BitVec w₁) :
    (a.zeroExtend w₂ == b.zeroExtend w₂) = (a == b) := by
  have ha : a.toNat < 2 ^ w₂ := Nat.lt_of_lt_of_le a.isLt (Nat.pow_le_pow_right (by decide) h)
  have hb : b.toNat < 2 ^ w₂ := Nat.lt_of_lt_of_le b.isLt (Nat.pow_le_pow_right (by decide) h)
  rw [Bool.eq_iff_iff]
  simp only [beq_iff_eq]
  constructor
  · intro heq
    apply BitVec.eq_of_toNat_eq
    have := congrArg BitVec.toNat heq
    simpa only [BitVec.zeroExtend, BitVec.toNat_setWidth, Nat.mod_eq_of_lt ha,
      Nat.mod_eq_of_lt hb] using this
  · intro heq; rw [heq]

theorem bne_zeroExtend_of_le {w₁ w₂ : Nat} (h : w₁ ≤ w₂) (a b : BitVec w₁) :
    (a.zeroExtend w₂ != b.zeroExtend w₂) = (a != b) := by
  simp only [bne, beq_zeroExtend_of_le h]

end VDec.High

end

public meta section

namespace VDec.High

open Lean Meta Elab Tactic Simp

/-- If `v` is a non-zero contiguous run of `len` 1-bits starting at `pos` inside width `w`
    (`v = (2^len - 1) <<< pos`, `pos + len ≤ w`), return `some (len, pos)`. -/
private def isShiftedFieldMask? (w v : Nat) : Option (Nat × Nat) := Id.run do
  if v == 0 || w == 0 then return none
  let mut pos := 0
  let mut cur := v
  while pos < w && cur % 2 == 0 do
    cur := cur / 2
    pos := pos + 1
  if cur == 0 then return none
  let mut len := 0
  while pos + len < w && cur % 2 == 1 do
    cur := cur / 2
    len := len + 1
  if cur == 0 && len > 0 && pos + len ≤ w then
    return some (len, pos)
  return none

/-- Simproc: rewrite `m.getLsbD i` for concrete shifted bitfield masks `(2^len - 1) <<< pos`
    and their complements `~~~((2^len - 1) <<< pos)` into symbolic range checks on `i`. -/
simproc_decl bvShiftedFieldMaskSimproc (BitVec.getLsbD _ _) := fun e => do
  unless e.isAppOfArity ``BitVec.getLsbD 3 do return .continue
  let m := e.getArg! 1
  let iExpr := e.getArg! 2
  if (← getNatValue? iExpr).isSome then
    return .continue
  let some ⟨w, bv⟩ ← Carbon.BV.evalConcreteBV? m | return .continue
  let wExpr := mkNatLit w
  let v := bv.toNat
  if let some (len, pos) := isShiftedFieldMask? w v then
    let lenExpr := mkNatLit len
    let posExpr := mkNatLit pos
    let sumExpr ← mkAppM ``HAdd.hAdd #[posExpr, lenExpr]
    let hlen ← Carbon.BV.mkKernelDecideProof (← mkAppM ``LE.le #[sumExpr, wExpr])
    let twoPowSubOne ← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, lenExpr], mkNatLit 1]
    let baseMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr twoPowSubOne
    let targetMask ← mkAppM ``HShiftLeft.hShiftLeft #[baseMask, posExpr]
    let hm ← Carbon.BV.mkKernelDecideProof (← mkEq m targetMask)
    let prf := mkAppN (mkConst ``VDec.High.getLsbD_shifted_mask_eq)
      #[wExpr, lenExpr, posExpr, iExpr, m, hlen, hm]
    let d1 ← Carbon.BV.mkDecideExpr (← mkAppM ``LE.le #[posExpr, iExpr])
    let d2 ← Carbon.BV.mkDecideExpr (← mkAppM ``LT.lt #[iExpr, sumExpr])
    let resExpr := mkApp2 (mkConst ``and) d1 d2
    return .done { expr := resExpr, proof? := some prf }
  let full := (1 <<< w) - 1
  if v ≤ full then
    if let some (len, pos) := isShiftedFieldMask? w (full - v) then
      let lenExpr := mkNatLit len
      let posExpr := mkNatLit pos
      let sumExpr ← mkAppM ``HAdd.hAdd #[posExpr, lenExpr]
      let hlen ← Carbon.BV.mkKernelDecideProof (← mkAppM ``LE.le #[sumExpr, wExpr])
      let twoPowSubOne ← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, lenExpr], mkNatLit 1]
      let baseMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr twoPowSubOne
      let shifted ← mkAppM ``HShiftLeft.hShiftLeft #[baseMask, posExpr]
      let targetMask ← mkAppM ``Complement.complement #[shifted]
      let hm ← Carbon.BV.mkKernelDecideProof (← mkEq m targetMask)
      let prf := mkAppN (mkConst ``VDec.High.getLsbD_not_shifted_mask_eq)
        #[wExpr, lenExpr, posExpr, iExpr, m, hlen, hm]
      let dW ← Carbon.BV.mkDecideExpr (← mkAppM ``LT.lt #[iExpr, wExpr])
      let d1 ← Carbon.BV.mkDecideExpr (← mkAppM ``LE.le #[posExpr, iExpr])
      let d2 ← Carbon.BV.mkDecideExpr (← mkAppM ``LT.lt #[iExpr, sumExpr])
      let resExpr := mkApp2 (mkConst ``and) dW (mkApp (mkConst ``not) (mkApp2 (mkConst ``and) d1 d2))
      return .done { expr := resExpr, proof? := some prf }
  return .continue

end VDec.High

end

public section

namespace VDec.High

open Arm64 Carbon

/-! ## Closed Flag-Fusion & Cast-Normalization Tactics -/

/-- Fuse `ConditionHolds` over `subPState` / `logicalPState` / `addPState` and normalize
    width-casts, `EXTR`/`ROR`, and trivial bit-vector algebra without unfolding `AddWithCarry`. -/
macro "vdec_fuse" : tactic => `(tactic| simp (discharger := decide) only [
  fuse_AL, fuse_NV, conditionHolds_ite,
  fuse_sub_EQ, fuse_sub_NE, fuse_sub_CS, fuse_sub_CC, fuse_sub_HI, fuse_sub_LS,
  fuse_sub_MI, fuse_sub_PL, fuse_sub_GE, fuse_sub_LT, fuse_sub_GT, fuse_sub_LE,
  fuse_logical_EQ, fuse_logical_NE, fuse_logical_MI, fuse_logical_PL,
  fuse_logical_CS, fuse_logical_CC, fuse_logical_VS, fuse_logical_VC,
  fuse_logical_HI, fuse_logical_LS, fuse_logical_GE, fuse_logical_LT,
  fuse_add_EQ, fuse_add_NE, fuse_add_CS, fuse_add_CC,
  fuse_add_MI, fuse_add_PL, fuse_add_HI, fuse_add_LS,
  zeroExtend_self, truncate_self,
  VDec.IR.truncate32_zeroExtend64, zeroExtend64_zeroExtend32_bv8, zeroExtend64_zeroExtend32_bv16,
  truncate32_zeroExtend64_bv8, truncate32_zeroExtend64_bv16,
  VDec.IR.truncate8_zeroExtend32, truncate8_zeroExtend64,
  VDec.IR.truncate16_zeroExtend32, truncate16_zeroExtend64, truncate64_zeroExtend128,
  rotateRight_zero_bv, rotateRight64_mod, rotateRight32_mod,
  rotateRight64_ofNat, rotateRight32_ofNat,
  extr64_zero, extr32_zero, extr64_self_mod, extr32_self_mod,
  extr64_self_eq_rotateRight, extr32_self_eq_rotateRight,
  sub_zero_bv, add_zero_bv, zero_add_bv, sub_self_bv,
  or_zero_bv, zero_or_bv, or_self_bv,
  and_zero_bv, zero_and_bv, and_self_bv,
  xor_zero_bv, zero_xor_bv, xor_self_bv,
  evalBitfield_W64_BFM_ge, evalBitfield_W64_BFM_lt,
  not_beq_eq_bne, not_bne_eq_beq,
  Bool.not_not, Bool.not_true, Bool.not_false, ite_true, ite_false])

/-- Fuse `ConditionHolds` and normalize width-casts/`EXTR`/`ROR`/algebra in hypothesis `h`. -/
macro "vdec_fuse" " at " h:ident : tactic => `(tactic| simp (discharger := decide) only [
  fuse_AL, fuse_NV, conditionHolds_ite,
  fuse_sub_EQ, fuse_sub_NE, fuse_sub_CS, fuse_sub_CC, fuse_sub_HI, fuse_sub_LS,
  fuse_sub_MI, fuse_sub_PL, fuse_sub_GE, fuse_sub_LT, fuse_sub_GT, fuse_sub_LE,
  fuse_logical_EQ, fuse_logical_NE, fuse_logical_MI, fuse_logical_PL,
  fuse_logical_CS, fuse_logical_CC, fuse_logical_VS, fuse_logical_VC,
  fuse_logical_HI, fuse_logical_LS, fuse_logical_GE, fuse_logical_LT,
  fuse_add_EQ, fuse_add_NE, fuse_add_CS, fuse_add_CC,
  fuse_add_MI, fuse_add_PL, fuse_add_HI, fuse_add_LS,
  zeroExtend_self, truncate_self,
  VDec.IR.truncate32_zeroExtend64, zeroExtend64_zeroExtend32_bv8, zeroExtend64_zeroExtend32_bv16,
  truncate32_zeroExtend64_bv8, truncate32_zeroExtend64_bv16,
  VDec.IR.truncate8_zeroExtend32, truncate8_zeroExtend64,
  VDec.IR.truncate16_zeroExtend32, truncate16_zeroExtend64, truncate64_zeroExtend128,
  rotateRight_zero_bv, rotateRight64_mod, rotateRight32_mod,
  rotateRight64_ofNat, rotateRight32_ofNat,
  extr64_zero, extr32_zero, extr64_self_mod, extr32_self_mod,
  extr64_self_eq_rotateRight, extr32_self_eq_rotateRight,
  sub_zero_bv, add_zero_bv, zero_add_bv, sub_self_bv,
  or_zero_bv, zero_or_bv, or_self_bv,
  and_zero_bv, zero_and_bv, and_self_bv,
  xor_zero_bv, zero_xor_bv, xor_self_bv,
  evalBitfield_W64_BFM_ge, evalBitfield_W64_BFM_lt,
  not_beq_eq_bne, not_bne_eq_beq,
  Bool.not_not, Bool.not_true, Bool.not_false, ite_true, ite_false] at $h:ident)

/-- Fuse `ConditionHolds` and normalize width-casts/`EXTR`/`ROR`/algebra across the target and all hypotheses. -/
macro "vdec_fuse" " at " "*" : tactic => `(tactic| simp (discharger := decide) only [
  fuse_AL, fuse_NV, conditionHolds_ite,
  fuse_sub_EQ, fuse_sub_NE, fuse_sub_CS, fuse_sub_CC, fuse_sub_HI, fuse_sub_LS,
  fuse_sub_MI, fuse_sub_PL, fuse_sub_GE, fuse_sub_LT, fuse_sub_GT, fuse_sub_LE,
  fuse_logical_EQ, fuse_logical_NE, fuse_logical_MI, fuse_logical_PL,
  fuse_logical_CS, fuse_logical_CC, fuse_logical_VS, fuse_logical_VC,
  fuse_logical_HI, fuse_logical_LS, fuse_logical_GE, fuse_logical_LT,
  fuse_add_EQ, fuse_add_NE, fuse_add_CS, fuse_add_CC,
  fuse_add_MI, fuse_add_PL, fuse_add_HI, fuse_add_LS,
  zeroExtend_self, truncate_self,
  VDec.IR.truncate32_zeroExtend64, zeroExtend64_zeroExtend32_bv8, zeroExtend64_zeroExtend32_bv16,
  truncate32_zeroExtend64_bv8, truncate32_zeroExtend64_bv16,
  VDec.IR.truncate8_zeroExtend32, truncate8_zeroExtend64,
  VDec.IR.truncate16_zeroExtend32, truncate16_zeroExtend64, truncate64_zeroExtend128,
  rotateRight_zero_bv, rotateRight64_mod, rotateRight32_mod,
  rotateRight64_ofNat, rotateRight32_ofNat,
  extr64_zero, extr32_zero, extr64_self_mod, extr32_self_mod,
  extr64_self_eq_rotateRight, extr32_self_eq_rotateRight,
  sub_zero_bv, add_zero_bv, zero_add_bv, sub_self_bv,
  or_zero_bv, zero_or_bv, or_self_bv,
  and_zero_bv, zero_and_bv, and_self_bv,
  xor_zero_bv, zero_xor_bv, xor_self_bv,
  evalBitfield_W64_BFM_ge, evalBitfield_W64_BFM_lt,
  not_beq_eq_bne, not_bne_eq_beq,
  Bool.not_not, Bool.not_true, Bool.not_false, ite_true, ite_false] at *)

/-- Fuse `ConditionHolds` and width-casts, then close simple equality goals. -/
macro "vdec_fuse_eq" : tactic => `(tactic| (try vdec_fuse; all_goals (first | rfl | congr)))

/-- Pure-Lean helper for 2-variable `Arm64.evalBitfield .BFM` goals: unfolds `.BFM` into
    mask-and-insert bitvector ops and discharges via bitwise extensionality with concrete-mask
    and shifted-field mask simprocs (falling back to `bv_solve_fast` for mixed arithmetic/bool). -/
macro "vdec_bfm_solve_fast" : tactic =>
  `(tactic| (
    first
      | simp (discharger := decide) only [
          evalBitfield_W64_BFM_ge, evalBitfield_W64_BFM_lt,
          evalBitfield_W32_BFM_ge_trunc32, evalBitfield_W32_BFM_lt_trunc32] at *
      | simp (discharger := decide) only [
          evalBitfield_W32_BFM_ge, evalBitfield_W32_BFM_lt] at *
    try simp (discharger := decide) only [
      evalBitfield_W32_BFM_ge, evalBitfield_W32_BFM_lt] at *
    try vdec_fuse at *
    first
      | (apply BitVec.eq_of_getLsbD_eq
         intro _bv_i _bv_hi
         try simp only [
           BitVec.zeroExtend_eq_setWidth, BitVec.truncate_eq_setWidth,
           BitVec.getLsbD_and, BitVec.getLsbD_or, BitVec.getLsbD_xor, BitVec.getLsbD_not,
           BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_sshiftRight,
           BitVec.getLsbD_setWidth, BitVec.getLsbD_signExtend, BitVec.getLsbD_extractLsb',
           BitVec.getLsbD_append, BitVec.getLsbD_rotateLeft, BitVec.getLsbD_rotateRight,
           BitVec.getLsbD_replicate, BitVec.getLsbD_allOnes, BitVec.getLsbD_zero,
           BitVec.getLsbD_twoPow, BitVec.getLsbD_ofBool,
           Carbon.BV.bvMaskGetLsbDSimproc, bvShiftedFieldMaskSimproc,
           BitVec.getLsbD_ofNat, Nat.testBit_two_pow_sub_one]
         first | rfl | grind | (simp_all; omega))
      | bv_solve_fast))

/-- Fuse `ConditionHolds` and width-casts across the goal and hypotheses, then discharge the
    remaining bitvector/arithmetic obligation via `bv_solve_fast` (Tiers 0–4, pure Lean,
    never invokes `bv_kernel`), including 2-variable `Arm64.evalBitfield .BFM` identities. -/
macro "vdec_bv_solve_fast" : tactic =>
  `(tactic| (
    try intros
    try vdec_fuse at *
    all_goals (first
      | vdec_bfm_solve_fast
      | bv_solve_fast
      | (simp only [beq_iff_eq, bne_iff_ne, decide_eq_true_eq, decide_eq_false_iff_not,
          BitVec.toNat_eq, BitVec.lt_def, BitVec.le_def,
          toNat_zeroExtend64_32, toNat_zeroExtend64_16, toNat_zeroExtend64_8,
          toNat_zeroExtend32_16, toNat_zeroExtend32_8] at *
         bv_solve_fast)
      | fail "vdec_bv_solve_fast: all pure-Lean kernel tiers (0–4) failed to close the goal")))

/-- Fuse `ConditionHolds` and width-casts across the goal and hypotheses, then discharge the
    remaining bitvector/arithmetic obligation via `bv_solve_fast` first, falling back to full
    `bv_solve` (Tier 5 `bv_kernel`) only if needed (strictly standard kernel axioms). -/
macro "vdec_bv_solve" : tactic =>
  `(tactic| (
    try intros
    try vdec_fuse at *
    all_goals (first
      | vdec_bfm_solve_fast
      | bv_solve_fast
      | (simp only [beq_iff_eq, bne_iff_ne, decide_eq_true_eq, decide_eq_false_iff_not,
          BitVec.toNat_eq, BitVec.lt_def, BitVec.le_def,
          toNat_zeroExtend64_32, toNat_zeroExtend64_16, toNat_zeroExtend64_8,
          toNat_zeroExtend32_16, toNat_zeroExtend32_8] at *
         bv_solve_fast)
      | bv_solve)))

end VDec.High
