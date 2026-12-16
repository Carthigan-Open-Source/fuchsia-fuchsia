/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Eval

/-!
# Condition Flag Characterizations (`ProofLib.BV.Flags`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, `Init`-only).
- **Purpose**: Width-parametric `AddWithCarry` unifying `Arm64.AddWithCarry32` and
  `Arm64.AddWithCarry64`, symbolic flag carriers (`subPState`, `addPState`, `logicalPState`),
  and `@[simp]` characterizations of `Arm64.ConditionHolds` for `SUBS`/`CMP`, `ADDS`/`CMN`,
  and logical flag-setting instructions (`ANDS`/`TST`/`BICS`).
- **Memory safety**: All proofs operate over abstract width `w : Nat` (`N := 2 ^ w`,
  `H := 2 ^ (w - 1)`) and pure `BitVec` algebra before specializing to `w = 64` and `w = 32`,
  never unfolding concrete `2 ^ 64` bounds in `omega`.
-/

@[expose] public section

namespace Carbon

open Arm64

/-- Width-parametric `AddWithCarry`: returns `(result, PState)` with exact architectural `NZCV`
    flags, generalizing `Arm64.AddWithCarry32` (`w = 32`) and `Arm64.AddWithCarry64` (`w = 64`). -/
def AddWithCarry {w : Nat} (x y : BitVec w) (carryIn : Bool) : BitVec w × PState :=
  let cin : BitVec (w + 1) := if carryIn then 1#(w + 1) else 0#(w + 1)
  let usum : BitVec (w + 1) := cin + (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))
  let ssum : BitVec (w + 1) := cin + (y.signExtend (w + 1) + x.signExtend (w + 1))
  let res : BitVec w := usum.truncate w
  let n := res.msb
  let z := res == 0#w
  let c := usum.msb
  let v := ssum.msb != res.msb
  (res, { n, z, c, v })

/-- Rewrite 32-bit `Arm64.AddWithCarry32` to the width-parametric `AddWithCarry`. -/
theorem AddWithCarry32_eq (x y : BitVec 32) (carryIn : Bool) :
    Arm64.AddWithCarry32 x y carryIn = AddWithCarry x y carryIn := rfl

/-- Rewrite 64-bit `Arm64.AddWithCarry64` to the width-parametric `AddWithCarry`. -/
theorem AddWithCarry64_eq (x y : BitVec 64) (carryIn : Bool) :
    Arm64.AddWithCarry64 x y carryIn = AddWithCarry x y carryIn := rfl

/-- Processor flags produced by `w`-bit subtraction / comparison `x - y` (`SUBS` / `CMP`).
    Kept as an un-unfolded `def` so immediate operands `y` (e.g. `10#64` in `CMP X0, #10`)
    are not bit-inverted by ground `BitVec` simprocs before reaching `ConditionHolds`. -/
def subPState {w : Nat} (x y : BitVec w) : PState :=
  (AddWithCarry x (~~~y) true).2

/-- Processor flags produced by `w`-bit addition `x + y` (`ADDS` / `CMN`). -/
def addPState {w : Nat} (x y : BitVec w) : PState :=
  (AddWithCarry x y false).2

/-- Result value of `w`-bit add-with-carry (`ADC` / `ADCS`): `x + y + c`. -/
def adcVal {w : Nat} (x y : BitVec w) (c : Bool) : BitVec w :=
  (AddWithCarry x y c).1

/-- Processor flags produced by `w`-bit add-with-carry (`ADCS`). -/
def adcPState {w : Nat} (x y : BitVec w) (c : Bool) : PState :=
  (AddWithCarry x y c).2

/-- Result value of `w`-bit subtract-with-carry (`SBC` / `SBCS` / `NGC` / `NGCS`): `x + ~~~y + c`. -/
def sbcVal {w : Nat} (x y : BitVec w) (c : Bool) : BitVec w :=
  (AddWithCarry x (~~~y) c).1

/-- Processor flags produced by `w`-bit subtract-with-carry (`SBCS` / `NGCS`). -/
def sbcPState {w : Nat} (x y : BitVec w) (c : Bool) : PState :=
  (AddWithCarry x (~~~y) c).2

/-- Processor flags produced by `w`-bit logical flag-setting operations (`ANDS` / `TST` / `BICS`). -/
def logicalPState {w : Nat} (r : BitVec w) : PState :=
  { n := r.msb, z := r == 0#w, c := false, v := false }

/-! ## Unconditional `ConditionHolds` Lemmas -/

/-- Condition code `.AL` (always) holds unconditionally for any `PState`. -/
@[simp]
theorem conditionHolds_AL (ps : PState) : ConditionHolds .AL ps = true := rfl

/-- Condition code `.NV` (always in A64) holds unconditionally for any `PState`. -/
@[simp]
theorem conditionHolds_NV (ps : PState) : ConditionHolds .NV ps = true := rfl

/-! ## Core Abstract-Width Arithmetic & Flag Lemmas -/

private theorem truncate_succ_self {w : Nat} (x : BitVec w) :
    (x.zeroExtend (w + 1)).truncate w = x := by
  change BitVec.setWidth w (BitVec.setWidth (w + 1) x) = x
  rw [BitVec.setWidth_setWidth_of_le x (Nat.le_succ w), BitVec.setWidth_eq]

private theorem truncate_one_succ (w : Nat) :
    (1#(w + 1)).truncate w = 1#w := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth, BitVec.toNat_ofNat, BitVec.toNat_ofNat]
  have hpow : 2 ^ (w + 1) = 2 ^ w * 2 := Nat.pow_succ 2 w
  have hwpos : 0 < 2 ^ w := Nat.two_pow_pos w
  have h1 : 1 < 2 ^ (w + 1) := by
    generalize 2 ^ w = N at hpow hwpos
    omega
  rw [Nat.mod_eq_of_lt h1]

private theorem truncate_zero_succ (w : Nat) :
    (0#(w + 1)).truncate w = 0#w := by
  apply BitVec.eq_of_toNat_eq
  simp

/-- Result value of `AddWithCarry x y false` (`ADD`/`ADDS`) equals bitvector sum `x + y`. -/
@[simp]
theorem AddWithCarry_add_fst {w : Nat} (x y : BitVec w) :
    (AddWithCarry x y false).1 = x + y := by
  dsimp only [AddWithCarry]
  simp only [Bool.false_eq_true, ↓reduceIte]
  change BitVec.setWidth w (0#(w + 1) + (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))) = x + y
  rw [BitVec.setWidth_add _ _ (Nat.le_succ w), BitVec.setWidth_add _ _ (Nat.le_succ w)]
  change (0#(w + 1)).truncate w + ((y.zeroExtend (w + 1)).truncate w + (x.zeroExtend (w + 1)).truncate w) = x + y
  rw [truncate_zero_succ, truncate_succ_self, truncate_succ_self, BitVec.zero_add, BitVec.add_comm]

/-- Result value of 64-bit `Arm64.AddWithCarry64 x y false` (`ADD`/`ADDS`) equals `x + y`. -/
@[simp]
theorem AddWithCarry64_add_fst (x y : BitVec 64) :
    (Arm64.AddWithCarry64 x y false).1 = x + y :=
  AddWithCarry_add_fst x y

/-- Result value of 32-bit `Arm64.AddWithCarry32 x y false` (`ADD`/`ADDS`) equals `x + y`. -/
@[simp]
theorem AddWithCarry32_add_fst (x y : BitVec 32) :
    (Arm64.AddWithCarry32 x y false).1 = x + y :=
  AddWithCarry_add_fst x y

/-- Result value of `AddWithCarry x (~~~y) true` (`SUB`/`SUBS`) equals bitvector difference `x - y`. -/
@[simp]
theorem AddWithCarry_sub_fst {w : Nat} (x y : BitVec w) :
    (AddWithCarry x (~~~y) true).1 = x - y := by
  dsimp only [AddWithCarry]
  simp only [↓reduceIte]
  change BitVec.setWidth w (1#(w + 1) + ((~~~y).zeroExtend (w + 1) + x.zeroExtend (w + 1))) = x - y
  rw [BitVec.setWidth_add _ _ (Nat.le_succ w), BitVec.setWidth_add _ _ (Nat.le_succ w)]
  change (1#(w + 1)).truncate w + (((~~~y).zeroExtend (w + 1)).truncate w + (x.zeroExtend (w + 1)).truncate w) = x - y
  rw [truncate_one_succ, truncate_succ_self, truncate_succ_self]
  rw [← BitVec.add_assoc, BitVec.add_comm 1#w (~~~y), BitVec.add_comm (~~~y + 1#w) x]
  rw [← BitVec.neg_eq_not_add, ← BitVec.sub_eq_add_neg]

/-- Result value of 64-bit `Arm64.AddWithCarry64 x (~~~y) true` (`SUB`/`SUBS`) equals `x - y`. -/
@[simp]
theorem AddWithCarry64_sub_fst (x y : BitVec 64) :
    (Arm64.AddWithCarry64 x (~~~y) true).1 = x - y :=
  AddWithCarry_sub_fst x y

/-- Result value of 32-bit `Arm64.AddWithCarry32 x (~~~y) true` (`SUB`/`SUBS`) equals `x - y`. -/
@[simp]
theorem AddWithCarry32_sub_fst (x y : BitVec 32) :
    (Arm64.AddWithCarry32 x (~~~y) true).1 = x - y :=
  AddWithCarry_sub_fst x y

private theorem sub_beq_zero {w : Nat} (x y : BitVec w) :
    ((x - y) == 0#w) = (x == y) := by
  apply Bool.eq_iff_iff.mpr
  simp only [beq_iff_eq]
  constructor
  · intro h
    have h1 := congrArg (· + y) h
    simpa [BitVec.sub_add_cancel] using h1
  · intro h
    subst h
    exact BitVec.sub_self x

private theorem sub_carry_eq_decide_le {w : Nat} (x y : BitVec w) :
    (AddWithCarry x (~~~y) true).2.c = decide (y ≤ x) := by
  dsimp only [AddWithCarry]
  simp only [↓reduceIte]
  apply Bool.eq_iff_iff.mpr
  rw [BitVec.msb_eq_true_iff_two_mul_ge, decide_eq_true_iff, BitVec.le_def]
  change 2 * (1#(w + 1) + (BitVec.setWidth (w + 1) (~~~y) + BitVec.setWidth (w + 1) x)).toNat ≥ 2 ^ (w + 1) ↔
    y.toNat ≤ x.toNat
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

private theorem add_carry_eq_decide_ge {w : Nat} (x y : BitVec w) :
    (AddWithCarry x y false).2.c = decide (2 ^ w ≤ x.toNat + y.toNat) := by
  dsimp only [AddWithCarry]
  simp only [Bool.false_eq_true, ↓reduceIte, BitVec.zero_add]
  apply Bool.eq_iff_iff.mpr
  rw [BitVec.msb_eq_true_iff_two_mul_ge, decide_eq_true_iff]
  change 2 * (BitVec.setWidth (w + 1) y + BitVec.setWidth (w + 1) x).toNat ≥ 2 ^ (w + 1) ↔
    2 ^ w ≤ x.toNat + y.toNat
  rw [BitVec.toNat_add,
      BitVec.toNat_setWidth_of_le (Nat.le_succ w),
      BitVec.toNat_setWidth_of_le (Nat.le_succ w)]
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  have hpow : 2 ^ (w + 1) = 2 * 2 ^ w := by rw [Nat.pow_succ]; omega
  rw [hpow]
  generalize 2 ^ w = N at hx hy ⊢
  have hmod : (y.toNat + x.toNat) % (2 * N) = x.toNat + y.toNat := by
    rw [Nat.add_comm]
    exact Nat.mod_eq_of_lt (by omega)
  rw [hmod]
  omega

private theorem bool_bne_bne_self (a b : Bool) : (a != (b != a)) = b := by
  cases a <;> cases b <;> rfl

private theorem bool_beq_bne_self (a b : Bool) : (a == (b != a)) = !b := by
  cases a <;> cases b <;> rfl

private theorem sub_ssum_eq_sub_signExtend {w : Nat} (hw : 0 < w) (x y : BitVec w) :
    1#(w + 1) + ((~~~y).signExtend (w + 1) + x.signExtend (w + 1)) =
      x.signExtend (w + 1) - y.signExtend (w + 1) := by
  rw [BitVec.signExtend_not hw]
  rw [← BitVec.add_assoc, BitVec.add_comm 1#(w + 1) (~~~(y.signExtend (w + 1))),
      BitVec.add_comm (~~~(y.signExtend (w + 1)) + 1#(w + 1)) (x.signExtend (w + 1)),
      ← BitVec.neg_eq_not_add, ← BitVec.sub_eq_add_neg]

private theorem sub_ssum_msb_eq_slt {w : Nat} (hw : 0 < w) (x y : BitVec w) :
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
    · rw [hpow]
      generalize 2 ^ (w - 1) = H at hx1 hx2 hy1 hy2 ⊢
      push_cast
      omega
    · rw [hpow]
      generalize 2 ^ (w - 1) = H at hx1 hx2 hy1 hy2 ⊢
      push_cast
      omega
  rw [hbmod]
  omega

/-! ## 1. `SUBS` / `CMP` Flag Characterizations (`AddWithCarry x (~~~y) true`) -/

/-- `ConditionHolds .EQ` on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `x == y`. -/
@[simp]
theorem conditionHolds_EQ_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .EQ (AddWithCarry x (~~~y) true).2 = (x == y) := by
  change ((AddWithCarry x (~~~y) true).1 == 0#w) = (x == y)
  rw [AddWithCarry_sub_fst, sub_beq_zero]

/-- `ConditionHolds .NE` on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `x != y`. -/
@[simp]
theorem conditionHolds_NE_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .NE (AddWithCarry x (~~~y) true).2 = (x != y) := by
  change (!(ConditionHolds .EQ (AddWithCarry x (~~~y) true).2)) = (x != y)
  rw [conditionHolds_EQ_sub, bne]

/-- `ConditionHolds .CS` (unsigned `≥`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `decide (y ≤ x)`. -/
@[simp]
theorem conditionHolds_CS_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .CS (AddWithCarry x (~~~y) true).2 = decide (y ≤ x) :=
  sub_carry_eq_decide_le x y

/-- `ConditionHolds .CC` (unsigned `<`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `decide (x < y)`. -/
@[simp]
theorem conditionHolds_CC_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .CC (AddWithCarry x (~~~y) true).2 = decide (x < y) := by
  change (!(ConditionHolds .CS (AddWithCarry x (~~~y) true).2)) = decide (x < y)
  rw [conditionHolds_CS_sub]
  apply Bool.eq_iff_iff.mpr
  simp only [Bool.not_eq_true', decide_eq_false_iff_not, decide_eq_true_iff,
             BitVec.le_def, BitVec.lt_def]
  omega

/-- `ConditionHolds .HI` (unsigned `>`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `decide (y < x)`. -/
@[simp]
theorem conditionHolds_HI_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .HI (AddWithCarry x (~~~y) true).2 = decide (y < x) := by
  change (ConditionHolds .CS (AddWithCarry x (~~~y) true).2 &&
          ConditionHolds .NE (AddWithCarry x (~~~y) true).2) = decide (y < x)
  rw [conditionHolds_CS_sub, conditionHolds_NE_sub]
  apply Bool.eq_iff_iff.mpr
  simp only [Bool.and_eq_true, decide_eq_true_iff, bne_iff_ne,
             BitVec.le_def, BitVec.lt_def]
  constructor
  · rintro ⟨hle, hne⟩
    have hneNat : x.toNat ≠ y.toNat := fun h => hne (BitVec.eq_of_toNat_eq h)
    omega
  · intro hlt
    exact ⟨Nat.le_of_lt hlt, fun h => by subst h; exact Nat.lt_irrefl _ hlt⟩

/-- `ConditionHolds .LS` (unsigned `≤`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `decide (x ≤ y)`. -/
@[simp]
theorem conditionHolds_LS_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .LS (AddWithCarry x (~~~y) true).2 = decide (x ≤ y) := by
  change (!(ConditionHolds .HI (AddWithCarry x (~~~y) true).2)) = decide (x ≤ y)
  rw [conditionHolds_HI_sub]
  apply Bool.eq_iff_iff.mpr
  simp only [Bool.not_eq_true', decide_eq_false_iff_not, decide_eq_true_iff,
             BitVec.lt_def, BitVec.le_def]
  omega

/-- `ConditionHolds .LT` (signed `<`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.slt x y` for `0 < w`. -/
theorem conditionHolds_LT_sub_of_pos {w : Nat} (hw : 0 < w) (x y : BitVec w) :
    ConditionHolds .LT (AddWithCarry x (~~~y) true).2 = BitVec.slt x y := by
  dsimp only [ConditionHolds, AddWithCarry]
  simp only [↓reduceIte, bool_bne_bne_self]
  exact sub_ssum_msb_eq_slt hw x y

/-- `ConditionHolds .LT` (signed `<`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.slt x y`. -/
@[simp]
theorem conditionHolds_LT_sub {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .LT (AddWithCarry x (~~~y) true).2 = BitVec.slt x y :=
  conditionHolds_LT_sub_of_pos (Nat.pos_of_ne_zero (NeZero.ne w)) x y

/-- `ConditionHolds .GE` (signed `≥`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.sle y x` for `0 < w`. -/
theorem conditionHolds_GE_sub_of_pos {w : Nat} (hw : 0 < w) (x y : BitVec w) :
    ConditionHolds .GE (AddWithCarry x (~~~y) true).2 = BitVec.sle y x := by
  dsimp only [ConditionHolds, AddWithCarry]
  simp only [↓reduceIte, bool_beq_bne_self]
  rw [sub_ssum_msb_eq_slt hw x y, ← BitVec.sle_eq_not_slt]

/-- `ConditionHolds .GE` (signed `≥`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.sle y x`. -/
@[simp]
theorem conditionHolds_GE_sub {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .GE (AddWithCarry x (~~~y) true).2 = BitVec.sle y x :=
  conditionHolds_GE_sub_of_pos (Nat.pos_of_ne_zero (NeZero.ne w)) x y

/-- `ConditionHolds .GT` (signed `>`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.slt y x` for `0 < w`. -/
theorem conditionHolds_GT_sub_of_pos {w : Nat} (hw : 0 < w) (x y : BitVec w) :
    ConditionHolds .GT (AddWithCarry x (~~~y) true).2 = BitVec.slt y x := by
  change (ConditionHolds .NE (AddWithCarry x (~~~y) true).2 &&
          ConditionHolds .GE (AddWithCarry x (~~~y) true).2) = BitVec.slt y x
  rw [conditionHolds_NE_sub, conditionHolds_GE_sub_of_pos hw, BitVec.slt_eq_sle_and_ne]
  apply Bool.eq_iff_iff.mpr
  simp only [Bool.and_eq_true, bne_iff_ne, ne_eq]
  exact ⟨fun ⟨h1, h2⟩ => ⟨h2, Ne.symm h1⟩, fun ⟨h1, h2⟩ => ⟨Ne.symm h2, h1⟩⟩

/-- `ConditionHolds .GT` (signed `>`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.slt y x`. -/
@[simp]
theorem conditionHolds_GT_sub {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .GT (AddWithCarry x (~~~y) true).2 = BitVec.slt y x :=
  conditionHolds_GT_sub_of_pos (Nat.pos_of_ne_zero (NeZero.ne w)) x y

/-- `ConditionHolds .LE` (signed `≤`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.sle x y` for `0 < w`. -/
theorem conditionHolds_LE_sub_of_pos {w : Nat} (hw : 0 < w) (x y : BitVec w) :
    ConditionHolds .LE (AddWithCarry x (~~~y) true).2 = BitVec.sle x y := by
  change (!(ConditionHolds .GT (AddWithCarry x (~~~y) true).2)) = BitVec.sle x y
  rw [conditionHolds_GT_sub_of_pos hw, ← BitVec.sle_eq_not_slt]

/-- `ConditionHolds .LE` (signed `≤`) on subtraction flags (`SUBS`/`CMP`, `AddWithCarry`) equals `BitVec.sle x y`. -/
@[simp]
theorem conditionHolds_LE_sub {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .LE (AddWithCarry x (~~~y) true).2 = BitVec.sle x y :=
  conditionHolds_LE_sub_of_pos (Nat.pos_of_ne_zero (NeZero.ne w)) x y

/-- `ConditionHolds .MI` (negative / N flag) on subtraction flags (`SUBS`/`CMP`) equals `(x - y).msb`. -/
@[simp]
theorem conditionHolds_MI_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .MI (AddWithCarry x (~~~y) true).2 = (x - y).msb := by
  change (AddWithCarry x (~~~y) true).1.msb = (x - y).msb
  rw [AddWithCarry_sub_fst]

/-- `ConditionHolds .PL` (non-negative / `!N`) on subtraction flags (`SUBS`/`CMP`) equals `!(x - y).msb`. -/
@[simp]
theorem conditionHolds_PL_sub {w : Nat} (x y : BitVec w) :
    ConditionHolds .PL (AddWithCarry x (~~~y) true).2 = !(x - y).msb := by
  change (!(ConditionHolds .MI (AddWithCarry x (~~~y) true).2)) = !(x - y).msb
  rw [conditionHolds_MI_sub]

/-! ### `subPState`, 64-bit (`AddWithCarry64`), and 32-bit (`AddWithCarry32`) Specializations -/

/-- `ConditionHolds .EQ` on `subPState x y` (`SUBS`/`CMP`) equals `x == y`. -/
@[simp] theorem conditionHolds_EQ_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .EQ (subPState x y) = (x == y) := conditionHolds_EQ_sub x y
/-- `ConditionHolds .NE` on `subPState x y` (`SUBS`/`CMP`) equals `x != y`. -/
@[simp] theorem conditionHolds_NE_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .NE (subPState x y) = (x != y) := conditionHolds_NE_sub x y
/-- `ConditionHolds .CS` (unsigned `≥`) on `subPState x y` (`SUBS`/`CMP`) equals `decide (y ≤ x)`. -/
@[simp] theorem conditionHolds_CS_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .CS (subPState x y) = decide (y ≤ x) := conditionHolds_CS_sub x y
/-- `ConditionHolds .CC` (unsigned `<`) on `subPState x y` (`SUBS`/`CMP`) equals `decide (x < y)`. -/
@[simp] theorem conditionHolds_CC_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .CC (subPState x y) = decide (x < y) := conditionHolds_CC_sub x y
/-- `ConditionHolds .HI` (unsigned `>`) on `subPState x y` (`SUBS`/`CMP`) equals `decide (y < x)`. -/
@[simp] theorem conditionHolds_HI_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .HI (subPState x y) = decide (y < x) := conditionHolds_HI_sub x y
/-- `ConditionHolds .LS` (unsigned `≤`) on `subPState x y` (`SUBS`/`CMP`) equals `decide (x ≤ y)`. -/
@[simp] theorem conditionHolds_LS_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .LS (subPState x y) = decide (x ≤ y) := conditionHolds_LS_sub x y
/-- `ConditionHolds .GE` (signed `≥`) on `subPState x y` (`SUBS`/`CMP`) equals `BitVec.sle y x`. -/
@[simp] theorem conditionHolds_GE_subPState {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .GE (subPState x y) = BitVec.sle y x := conditionHolds_GE_sub x y
/-- `ConditionHolds .LT` (signed `<`) on `subPState x y` (`SUBS`/`CMP`) equals `BitVec.slt x y`. -/
@[simp] theorem conditionHolds_LT_subPState {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .LT (subPState x y) = BitVec.slt x y := conditionHolds_LT_sub x y
/-- `ConditionHolds .GT` (signed `>`) on `subPState x y` (`SUBS`/`CMP`) equals `BitVec.slt y x`. -/
@[simp] theorem conditionHolds_GT_subPState {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .GT (subPState x y) = BitVec.slt y x := conditionHolds_GT_sub x y
/-- `ConditionHolds .LE` (signed `≤`) on `subPState x y` (`SUBS`/`CMP`) equals `BitVec.sle x y`. -/
@[simp] theorem conditionHolds_LE_subPState {w : Nat} [NeZero w] (x y : BitVec w) :
    ConditionHolds .LE (subPState x y) = BitVec.sle x y := conditionHolds_LE_sub x y
/-- `ConditionHolds .MI` (negative / N flag) on `subPState x y` (`SUBS`/`CMP`) equals `(x - y).msb`. -/
@[simp] theorem conditionHolds_MI_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .MI (subPState x y) = (x - y).msb := conditionHolds_MI_sub x y
/-- `ConditionHolds .PL` (non-negative / `!N`) on `subPState x y` (`SUBS`/`CMP`) equals `!(x - y).msb`. -/
@[simp] theorem conditionHolds_PL_subPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .PL (subPState x y) = !(x - y).msb := conditionHolds_PL_sub x y

/-- `ConditionHolds .EQ` on 64-bit `AddWithCarry64` subtraction flags (`SUBS`/`CMP`) equals `x == y`. -/
@[simp] theorem conditionHolds_EQ_sub64 (x y : BitVec 64) :
    ConditionHolds .EQ (Arm64.AddWithCarry64 x (~~~y) true).2 = (x == y) := conditionHolds_EQ_sub x y
/-- `ConditionHolds .NE` on 64-bit `AddWithCarry64` subtraction flags (`SUBS`/`CMP`) equals `x != y`. -/
@[simp] theorem conditionHolds_NE_sub64 (x y : BitVec 64) :
    ConditionHolds .NE (Arm64.AddWithCarry64 x (~~~y) true).2 = (x != y) := conditionHolds_NE_sub x y
/-- `ConditionHolds .CS` (unsigned `≥`) on 64-bit `AddWithCarry64` subtraction flags equals `decide (y ≤ x)`. -/
@[simp] theorem conditionHolds_CS_sub64 (x y : BitVec 64) :
    ConditionHolds .CS (Arm64.AddWithCarry64 x (~~~y) true).2 = decide (y ≤ x) := conditionHolds_CS_sub x y
/-- `ConditionHolds .CC` (unsigned `<`) on 64-bit `AddWithCarry64` subtraction flags equals `decide (x < y)`. -/
@[simp] theorem conditionHolds_CC_sub64 (x y : BitVec 64) :
    ConditionHolds .CC (Arm64.AddWithCarry64 x (~~~y) true).2 = decide (x < y) := conditionHolds_CC_sub x y
/-- `ConditionHolds .HI` (unsigned `>`) on 64-bit `AddWithCarry64` subtraction flags equals `decide (y < x)`. -/
@[simp] theorem conditionHolds_HI_sub64 (x y : BitVec 64) :
    ConditionHolds .HI (Arm64.AddWithCarry64 x (~~~y) true).2 = decide (y < x) := conditionHolds_HI_sub x y
/-- `ConditionHolds .LS` (unsigned `≤`) on 64-bit `AddWithCarry64` subtraction flags equals `decide (x ≤ y)`. -/
@[simp] theorem conditionHolds_LS_sub64 (x y : BitVec 64) :
    ConditionHolds .LS (Arm64.AddWithCarry64 x (~~~y) true).2 = decide (x ≤ y) := conditionHolds_LS_sub x y
/-- `ConditionHolds .GE` (signed `≥`) on 64-bit `AddWithCarry64` subtraction flags equals `BitVec.sle y x`. -/
@[simp] theorem conditionHolds_GE_sub64 (x y : BitVec 64) :
    ConditionHolds .GE (Arm64.AddWithCarry64 x (~~~y) true).2 = BitVec.sle y x := conditionHolds_GE_sub x y
/-- `ConditionHolds .LT` (signed `<`) on 64-bit `AddWithCarry64` subtraction flags equals `BitVec.slt x y`. -/
@[simp] theorem conditionHolds_LT_sub64 (x y : BitVec 64) :
    ConditionHolds .LT (Arm64.AddWithCarry64 x (~~~y) true).2 = BitVec.slt x y := conditionHolds_LT_sub x y
/-- `ConditionHolds .GT` (signed `>`) on 64-bit `AddWithCarry64` subtraction flags equals `BitVec.slt y x`. -/
@[simp] theorem conditionHolds_GT_sub64 (x y : BitVec 64) :
    ConditionHolds .GT (Arm64.AddWithCarry64 x (~~~y) true).2 = BitVec.slt y x := conditionHolds_GT_sub x y
/-- `ConditionHolds .LE` (signed `≤`) on 64-bit `AddWithCarry64` subtraction flags equals `BitVec.sle x y`. -/
@[simp] theorem conditionHolds_LE_sub64 (x y : BitVec 64) :
    ConditionHolds .LE (Arm64.AddWithCarry64 x (~~~y) true).2 = BitVec.sle x y := conditionHolds_LE_sub x y
/-- `ConditionHolds .MI` (negative) on 64-bit `AddWithCarry64` subtraction flags equals `(x - y).msb`. -/
@[simp] theorem conditionHolds_MI_sub64 (x y : BitVec 64) :
    ConditionHolds .MI (Arm64.AddWithCarry64 x (~~~y) true).2 = (x - y).msb := conditionHolds_MI_sub x y
/-- `ConditionHolds .PL` (non-negative) on 64-bit `AddWithCarry64` subtraction flags equals `!(x - y).msb`. -/
@[simp] theorem conditionHolds_PL_sub64 (x y : BitVec 64) :
    ConditionHolds .PL (Arm64.AddWithCarry64 x (~~~y) true).2 = !(x - y).msb := conditionHolds_PL_sub x y

/-- `ConditionHolds .EQ` on 32-bit `AddWithCarry32` subtraction flags (`SUBS`/`CMP`) equals `x == y`. -/
@[simp] theorem conditionHolds_EQ_sub32 (x y : BitVec 32) :
    ConditionHolds .EQ (Arm64.AddWithCarry32 x (~~~y) true).2 = (x == y) := conditionHolds_EQ_sub x y
/-- `ConditionHolds .NE` on 32-bit `AddWithCarry32` subtraction flags (`SUBS`/`CMP`) equals `x != y`. -/
@[simp] theorem conditionHolds_NE_sub32 (x y : BitVec 32) :
    ConditionHolds .NE (Arm64.AddWithCarry32 x (~~~y) true).2 = (x != y) := conditionHolds_NE_sub x y
/-- `ConditionHolds .CS` (unsigned `≥`) on 32-bit `AddWithCarry32` subtraction flags equals `decide (y ≤ x)`. -/
@[simp] theorem conditionHolds_CS_sub32 (x y : BitVec 32) :
    ConditionHolds .CS (Arm64.AddWithCarry32 x (~~~y) true).2 = decide (y ≤ x) := conditionHolds_CS_sub x y
/-- `ConditionHolds .CC` (unsigned `<`) on 32-bit `AddWithCarry32` subtraction flags equals `decide (x < y)`. -/
@[simp] theorem conditionHolds_CC_sub32 (x y : BitVec 32) :
    ConditionHolds .CC (Arm64.AddWithCarry32 x (~~~y) true).2 = decide (x < y) := conditionHolds_CC_sub x y
/-- `ConditionHolds .HI` (unsigned `>`) on 32-bit `AddWithCarry32` subtraction flags equals `decide (y < x)`. -/
@[simp] theorem conditionHolds_HI_sub32 (x y : BitVec 32) :
    ConditionHolds .HI (Arm64.AddWithCarry32 x (~~~y) true).2 = decide (y < x) := conditionHolds_HI_sub x y
/-- `ConditionHolds .LS` (unsigned `≤`) on 32-bit `AddWithCarry32` subtraction flags equals `decide (x ≤ y)`. -/
@[simp] theorem conditionHolds_LS_sub32 (x y : BitVec 32) :
    ConditionHolds .LS (Arm64.AddWithCarry32 x (~~~y) true).2 = decide (x ≤ y) := conditionHolds_LS_sub x y
/-- `ConditionHolds .GE` (signed `≥`) on 32-bit `AddWithCarry32` subtraction flags equals `BitVec.sle y x`. -/
@[simp] theorem conditionHolds_GE_sub32 (x y : BitVec 32) :
    ConditionHolds .GE (Arm64.AddWithCarry32 x (~~~y) true).2 = BitVec.sle y x := conditionHolds_GE_sub x y
/-- `ConditionHolds .LT` (signed `<`) on 32-bit `AddWithCarry32` subtraction flags equals `BitVec.slt x y`. -/
@[simp] theorem conditionHolds_LT_sub32 (x y : BitVec 32) :
    ConditionHolds .LT (Arm64.AddWithCarry32 x (~~~y) true).2 = BitVec.slt x y := conditionHolds_LT_sub x y
/-- `ConditionHolds .GT` (signed `>`) on 32-bit `AddWithCarry32` subtraction flags equals `BitVec.slt y x`. -/
@[simp] theorem conditionHolds_GT_sub32 (x y : BitVec 32) :
    ConditionHolds .GT (Arm64.AddWithCarry32 x (~~~y) true).2 = BitVec.slt y x := conditionHolds_GT_sub x y
/-- `ConditionHolds .LE` (signed `≤`) on 32-bit `AddWithCarry32` subtraction flags equals `BitVec.sle x y`. -/
@[simp] theorem conditionHolds_LE_sub32 (x y : BitVec 32) :
    ConditionHolds .LE (Arm64.AddWithCarry32 x (~~~y) true).2 = BitVec.sle x y := conditionHolds_LE_sub x y
/-- `ConditionHolds .MI` (negative) on 32-bit `AddWithCarry32` subtraction flags equals `(x - y).msb`. -/
@[simp] theorem conditionHolds_MI_sub32 (x y : BitVec 32) :
    ConditionHolds .MI (Arm64.AddWithCarry32 x (~~~y) true).2 = (x - y).msb := conditionHolds_MI_sub x y
/-- `ConditionHolds .PL` (non-negative) on 32-bit `AddWithCarry32` subtraction flags equals `!(x - y).msb`. -/
@[simp] theorem conditionHolds_PL_sub32 (x y : BitVec 32) :
    ConditionHolds .PL (Arm64.AddWithCarry32 x (~~~y) true).2 = !(x - y).msb := conditionHolds_PL_sub x y

/-! ## 2. `ADDS` / `CMN` Flag Characterizations (`AddWithCarry x y false`) -/

/-- `ConditionHolds .EQ` on addition flags (`ADDS`/`CMN`, `AddWithCarry`) equals `(x + y) == 0#w`. -/
@[simp]
theorem conditionHolds_EQ_add {w : Nat} (x y : BitVec w) :
    ConditionHolds .EQ (AddWithCarry x y false).2 = ((x + y) == 0#w) := by
  change ((AddWithCarry x y false).1 == 0#w) = ((x + y) == 0#w)
  rw [AddWithCarry_add_fst]

/-- `ConditionHolds .NE` on addition flags (`ADDS`/`CMN`, `AddWithCarry`) equals `(x + y) != 0#w`. -/
@[simp]
theorem conditionHolds_NE_add {w : Nat} (x y : BitVec w) :
    ConditionHolds .NE (AddWithCarry x y false).2 = ((x + y) != 0#w) := by
  change (!(ConditionHolds .EQ (AddWithCarry x y false).2)) = ((x + y) != 0#w)
  rw [conditionHolds_EQ_add, bne]

/-- `ConditionHolds .CS` (unsigned carry/overflow) on addition flags (`ADDS`/`CMN`) equals `decide (2 ^ w ≤ x.toNat + y.toNat)`. -/
@[simp]
theorem conditionHolds_CS_add {w : Nat} (x y : BitVec w) :
    ConditionHolds .CS (AddWithCarry x y false).2 = decide (2 ^ w ≤ x.toNat + y.toNat) :=
  add_carry_eq_decide_ge x y

/-- `ConditionHolds .CC` (no unsigned carry) on addition flags (`ADDS`/`CMN`) equals `decide (x.toNat + y.toNat < 2 ^ w)`. -/
@[simp]
theorem conditionHolds_CC_add {w : Nat} (x y : BitVec w) :
    ConditionHolds .CC (AddWithCarry x y false).2 = decide (x.toNat + y.toNat < 2 ^ w) := by
  change (!(ConditionHolds .CS (AddWithCarry x y false).2)) = decide (x.toNat + y.toNat < 2 ^ w)
  rw [conditionHolds_CS_add]
  apply Bool.eq_iff_iff.mpr
  simp only [Bool.not_eq_true', decide_eq_false_iff_not, decide_eq_true_iff]
  generalize 2 ^ w = N
  omega

/-- `ConditionHolds .MI` (negative / N flag) on addition flags (`ADDS`/`CMN`) equals `(x + y).msb`. -/
@[simp]
theorem conditionHolds_MI_add {w : Nat} (x y : BitVec w) :
    ConditionHolds .MI (AddWithCarry x y false).2 = (x + y).msb := by
  change (AddWithCarry x y false).1.msb = (x + y).msb
  rw [AddWithCarry_add_fst]

/-- `ConditionHolds .PL` (non-negative / `!N`) on addition flags (`ADDS`/`CMN`) equals `!(x + y).msb`. -/
@[simp]
theorem conditionHolds_PL_add {w : Nat} (x y : BitVec w) :
    ConditionHolds .PL (AddWithCarry x y false).2 = !(x + y).msb := by
  change (!(ConditionHolds .MI (AddWithCarry x y false).2)) = !(x + y).msb
  rw [conditionHolds_MI_add]

/-- `ConditionHolds .EQ` on `addPState x y` (`ADDS`/`CMN`) equals `(x + y) == 0#w`. -/
@[simp] theorem conditionHolds_EQ_addPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .EQ (addPState x y) = ((x + y) == 0#w) := conditionHolds_EQ_add x y
/-- `ConditionHolds .NE` on `addPState x y` (`ADDS`/`CMN`) equals `(x + y) != 0#w`. -/
@[simp] theorem conditionHolds_NE_addPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .NE (addPState x y) = ((x + y) != 0#w) := conditionHolds_NE_add x y
/-- `ConditionHolds .CS` (unsigned carry/overflow) on `addPState x y` (`ADDS`/`CMN`) equals `decide (2 ^ w ≤ x.toNat + y.toNat)`. -/
@[simp] theorem conditionHolds_CS_addPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .CS (addPState x y) = decide (2 ^ w ≤ x.toNat + y.toNat) := conditionHolds_CS_add x y
/-- `ConditionHolds .CC` (no unsigned carry) on `addPState x y` (`ADDS`/`CMN`) equals `decide (x.toNat + y.toNat < 2 ^ w)`. -/
@[simp] theorem conditionHolds_CC_addPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .CC (addPState x y) = decide (x.toNat + y.toNat < 2 ^ w) := conditionHolds_CC_add x y
/-- `ConditionHolds .MI` (negative / N flag) on `addPState x y` (`ADDS`/`CMN`) equals `(x + y).msb`. -/
@[simp] theorem conditionHolds_MI_addPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .MI (addPState x y) = (x + y).msb := conditionHolds_MI_add x y
/-- `ConditionHolds .PL` (non-negative / `!N`) on `addPState x y` (`ADDS`/`CMN`) equals `!(x + y).msb`. -/
@[simp] theorem conditionHolds_PL_addPState {w : Nat} (x y : BitVec w) :
    ConditionHolds .PL (addPState x y) = !(x + y).msb := conditionHolds_PL_add x y

/-- `ConditionHolds .EQ` on 64-bit `AddWithCarry64` addition flags (`ADDS`/`CMN`) equals `(x + y) == 0#64`. -/
@[simp] theorem conditionHolds_EQ_add64 (x y : BitVec 64) :
    ConditionHolds .EQ (Arm64.AddWithCarry64 x y false).2 = ((x + y) == 0#64) := conditionHolds_EQ_add x y
/-- `ConditionHolds .NE` on 64-bit `AddWithCarry64` addition flags (`ADDS`/`CMN`) equals `(x + y) != 0#64`. -/
@[simp] theorem conditionHolds_NE_add64 (x y : BitVec 64) :
    ConditionHolds .NE (Arm64.AddWithCarry64 x y false).2 = ((x + y) != 0#64) := conditionHolds_NE_add x y
/-- `ConditionHolds .CS` (unsigned carry) on 64-bit `AddWithCarry64` addition flags equals `decide (2 ^ 64 ≤ x.toNat + y.toNat)`. -/
@[simp] theorem conditionHolds_CS_add64 (x y : BitVec 64) :
    ConditionHolds .CS (Arm64.AddWithCarry64 x y false).2 = decide (2 ^ 64 ≤ x.toNat + y.toNat) :=
  conditionHolds_CS_add x y
/-- `ConditionHolds .CC` (no unsigned carry) on 64-bit `AddWithCarry64` addition flags equals `decide (x.toNat + y.toNat < 2 ^ 64)`. -/
@[simp] theorem conditionHolds_CC_add64 (x y : BitVec 64) :
    ConditionHolds .CC (Arm64.AddWithCarry64 x y false).2 = decide (x.toNat + y.toNat < 2 ^ 64) :=
  conditionHolds_CC_add x y
/-- `ConditionHolds .MI` (negative) on 64-bit `AddWithCarry64` addition flags equals `(x + y).msb`. -/
@[simp] theorem conditionHolds_MI_add64 (x y : BitVec 64) :
    ConditionHolds .MI (Arm64.AddWithCarry64 x y false).2 = (x + y).msb := conditionHolds_MI_add x y
/-- `ConditionHolds .PL` (non-negative) on 64-bit `AddWithCarry64` addition flags equals `!(x + y).msb`. -/
@[simp] theorem conditionHolds_PL_add64 (x y : BitVec 64) :
    ConditionHolds .PL (Arm64.AddWithCarry64 x y false).2 = !(x + y).msb := conditionHolds_PL_add x y

/-- `ConditionHolds .EQ` on 32-bit `AddWithCarry32` addition flags (`ADDS`/`CMN`) equals `(x + y) == 0#32`. -/
@[simp] theorem conditionHolds_EQ_add32 (x y : BitVec 32) :
    ConditionHolds .EQ (Arm64.AddWithCarry32 x y false).2 = ((x + y) == 0#32) := conditionHolds_EQ_add x y
/-- `ConditionHolds .NE` on 32-bit `AddWithCarry32` addition flags (`ADDS`/`CMN`) equals `(x + y) != 0#32`. -/
@[simp] theorem conditionHolds_NE_add32 (x y : BitVec 32) :
    ConditionHolds .NE (Arm64.AddWithCarry32 x y false).2 = ((x + y) != 0#32) := conditionHolds_NE_add x y
/-- `ConditionHolds .CS` (unsigned carry) on 32-bit `AddWithCarry32` addition flags equals `decide (2 ^ 32 ≤ x.toNat + y.toNat)`. -/
@[simp] theorem conditionHolds_CS_add32 (x y : BitVec 32) :
    ConditionHolds .CS (Arm64.AddWithCarry32 x y false).2 = decide (2 ^ 32 ≤ x.toNat + y.toNat) :=
  conditionHolds_CS_add x y
/-- `ConditionHolds .CC` (no unsigned carry) on 32-bit `AddWithCarry32` addition flags equals `decide (x.toNat + y.toNat < 2 ^ 32)`. -/
@[simp] theorem conditionHolds_CC_add32 (x y : BitVec 32) :
    ConditionHolds .CC (Arm64.AddWithCarry32 x y false).2 = decide (x.toNat + y.toNat < 2 ^ 32) :=
  conditionHolds_CC_add x y
/-- `ConditionHolds .MI` (negative) on 32-bit `AddWithCarry32` addition flags equals `(x + y).msb`. -/
@[simp] theorem conditionHolds_MI_add32 (x y : BitVec 32) :
    ConditionHolds .MI (Arm64.AddWithCarry32 x y false).2 = (x + y).msb := conditionHolds_MI_add x y
/-- `ConditionHolds .PL` (non-negative) on 32-bit `AddWithCarry32` addition flags equals `!(x + y).msb`. -/
@[simp] theorem conditionHolds_PL_add32 (x y : BitVec 32) :
    ConditionHolds .PL (Arm64.AddWithCarry32 x y false).2 = !(x + y).msb := conditionHolds_PL_add x y

/-! ## 3. Logical Flag Characterizations (`ANDS` / `TST` / `BICS`) -/

/-- `ConditionHolds .EQ` on logical flags (`ANDS`/`TST`/`BICS`) equals `r == 0#w`. -/
@[simp]
theorem conditionHolds_EQ_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .EQ { n := r.msb, z := r == 0#w, c := false, v := false } = (r == 0#w) := rfl

/-- `ConditionHolds .NE` on logical flags (`ANDS`/`TST`/`BICS`) equals `r != 0#w`. -/
@[simp]
theorem conditionHolds_NE_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .NE { n := r.msb, z := r == 0#w, c := false, v := false } = (r != 0#w) := by
  simp [ConditionHolds, bne]

/-- `ConditionHolds .MI` (negative / N flag) on logical flags (`ANDS`/`TST`/`BICS`) equals `r.msb`. -/
@[simp]
theorem conditionHolds_MI_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .MI { n := r.msb, z := r == 0#w, c := false, v := false } = r.msb := rfl

/-- `ConditionHolds .PL` (non-negative / `!N`) on logical flags (`ANDS`/`TST`/`BICS`) equals `!r.msb`. -/
@[simp]
theorem conditionHolds_PL_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .PL { n := r.msb, z := r == 0#w, c := false, v := false } = !r.msb := rfl

/-- `ConditionHolds .CS` on logical flags (`ANDS`/`TST`/`BICS`) is always `false` (C cleared). -/
@[simp]
theorem conditionHolds_CS_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .CS { n := r.msb, z := r == 0#w, c := false, v := false } = false := rfl

/-- `ConditionHolds .CC` on logical flags (`ANDS`/`TST`/`BICS`) is always `true` (C cleared). -/
@[simp]
theorem conditionHolds_CC_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .CC { n := r.msb, z := r == 0#w, c := false, v := false } = true := rfl

/-- `ConditionHolds .VS` on logical flags (`ANDS`/`TST`/`BICS`) is always `false` (V cleared). -/
@[simp]
theorem conditionHolds_VS_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .VS { n := r.msb, z := r == 0#w, c := false, v := false } = false := rfl

/-- `ConditionHolds .VC` on logical flags (`ANDS`/`TST`/`BICS`) is always `true` (V cleared). -/
@[simp]
theorem conditionHolds_VC_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .VC { n := r.msb, z := r == 0#w, c := false, v := false } = true := rfl

/-- `ConditionHolds .HI` on logical flags (`ANDS`/`TST`/`BICS`) is always `false`. -/
@[simp]
theorem conditionHolds_HI_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .HI { n := r.msb, z := r == 0#w, c := false, v := false } = false := rfl

/-- `ConditionHolds .LS` on logical flags (`ANDS`/`TST`/`BICS`) is always `true`. -/
@[simp]
theorem conditionHolds_LS_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .LS { n := r.msb, z := r == 0#w, c := false, v := false } = true := rfl

/-- `ConditionHolds .GE` on logical flags (`ANDS`/`TST`/`BICS`) equals `!r.msb` (since V is cleared). -/
@[simp]
theorem conditionHolds_GE_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .GE { n := r.msb, z := r == 0#w, c := false, v := false } = !r.msb := by
  cases r.msb <;> rfl

/-- `ConditionHolds .LT` on logical flags (`ANDS`/`TST`/`BICS`) equals `r.msb` (since V is cleared). -/
@[simp]
theorem conditionHolds_LT_logical {w : Nat} (r : BitVec w) :
    ConditionHolds .LT { n := r.msb, z := r == 0#w, c := false, v := false } = r.msb := by
  cases r.msb <;> rfl

/-- `ConditionHolds .EQ` on `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `r == 0#w`. -/
@[simp] theorem conditionHolds_EQ_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .EQ (logicalPState r) = (r == 0#w) := rfl
/-- `ConditionHolds .NE` on `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `r != 0#w`. -/
@[simp] theorem conditionHolds_NE_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .NE (logicalPState r) = (r != 0#w) := conditionHolds_NE_logical r
/-- `ConditionHolds .MI` on `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `r.msb`. -/
@[simp] theorem conditionHolds_MI_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .MI (logicalPState r) = r.msb := rfl
/-- `ConditionHolds .PL` on `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `!r.msb`. -/
@[simp] theorem conditionHolds_PL_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .PL (logicalPState r) = !r.msb := rfl
/-- `ConditionHolds .CS` on `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `false`. -/
@[simp] theorem conditionHolds_CS_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .CS (logicalPState r) = false := rfl
/-- `ConditionHolds .CC` on `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `true`. -/
@[simp] theorem conditionHolds_CC_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .CC (logicalPState r) = true := rfl
/-- `ConditionHolds .VS` on `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `false`. -/
@[simp] theorem conditionHolds_VS_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .VS (logicalPState r) = false := rfl
/-- `ConditionHolds .VC` on `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `true`. -/
@[simp] theorem conditionHolds_VC_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .VC (logicalPState r) = true := rfl
/-- `ConditionHolds .HI` on `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `false`. -/
@[simp] theorem conditionHolds_HI_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .HI (logicalPState r) = false := rfl
/-- `ConditionHolds .LS` on `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `true`. -/
@[simp] theorem conditionHolds_LS_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .LS (logicalPState r) = true := rfl
/-- `ConditionHolds .GE` on `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `!r.msb`. -/
@[simp] theorem conditionHolds_GE_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .GE (logicalPState r) = !r.msb := conditionHolds_GE_logical r
/-- `ConditionHolds .LT` on `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `r.msb`. -/
@[simp] theorem conditionHolds_LT_logicalPState {w : Nat} (r : BitVec w) :
    ConditionHolds .LT (logicalPState r) = r.msb := conditionHolds_LT_logical r

/-! ## 4. Sign/Zero-Extension Bit Propagation (`LDRSB` / `LDRB` + `TBNZ` / `TBZ`) -/

private theorem signExtend_getLsbD_of_ge_width {v w : Nat} (x : BitVec (v + 1)) (i : Nat)
    (h : v ≤ i) (hi : i < w) :
    (x.signExtend w).getLsbD i = x.getLsbD v := by
  rw [BitVec.getLsbD_signExtend, decide_eq_true hi, Bool.true_and]
  by_cases hlt : i < v + 1
  · simp only [hlt, ↓reduceIte]
    have heq : i = v := by omega
    rw [heq]
  · simp only [hlt, ↓reduceIte, BitVec.msb_eq_getLsbD_last]
    rfl

@[simp]
theorem signExtend_getLsbD_of_ge {v : Nat} (x : BitVec (v + 1)) (i : Nat)
    (h : v ≤ i) (hi : i < 64) :
    (x.signExtend 64).getLsbD i = x.getLsbD v :=
  signExtend_getLsbD_of_ge_width x i h hi

@[simp]
theorem signExtend32_getLsbD_of_ge {v : Nat} (x : BitVec (v + 1)) (i : Nat)
    (h : v ≤ i) (hi : i < 32) :
    (x.signExtend 32).getLsbD i = x.getLsbD v :=
  signExtend_getLsbD_of_ge_width x i h hi

theorem signExtend64_8_getLsbD_high (b : BitVec 8) (i : Nat)
    (h : (7 ≤ i && i < 64) = true := by decide) :
    (b.signExtend 64).getLsbD i = b.getLsbD 7 := by
  simp only [Bool.and_eq_true, decide_eq_true_eq] at h
  exact signExtend_getLsbD_of_ge_width b i h.1 h.2

theorem signExtend32_8_getLsbD_high (b : BitVec 8) (i : Nat)
    (h : (7 ≤ i && i < 32) = true := by decide) :
    (b.signExtend 32).getLsbD i = b.getLsbD 7 := by
  simp only [Bool.and_eq_true, decide_eq_true_eq] at h
  exact signExtend_getLsbD_of_ge_width b i h.1 h.2

@[simp] theorem signExtend64_8_getLsbD_7 (b : BitVec 8) :
    (b.signExtend 64).getLsbD 7 = b.getLsbD 7 :=
  signExtend_getLsbD_of_ge_width b 7 (by decide) (by decide)

@[simp] theorem signExtend64_8_getLsbD_31 (b : BitVec 8) :
    (b.signExtend 64).getLsbD 31 = b.getLsbD 7 :=
  signExtend_getLsbD_of_ge_width b 31 (by decide) (by decide)

@[simp] theorem signExtend64_8_getLsbD_63 (b : BitVec 8) :
    (b.signExtend 64).getLsbD 63 = b.getLsbD 7 :=
  signExtend_getLsbD_of_ge_width b 63 (by decide) (by decide)

@[simp] theorem signExtend32_8_getLsbD_7 (b : BitVec 8) :
    (b.signExtend 32).getLsbD 7 = b.getLsbD 7 :=
  signExtend_getLsbD_of_ge_width b 7 (by decide) (by decide)

@[simp] theorem signExtend32_8_getLsbD_31 (b : BitVec 8) :
    (b.signExtend 32).getLsbD 31 = b.getLsbD 7 :=
  signExtend_getLsbD_of_ge_width b 31 (by decide) (by decide)

@[simp] theorem signExtend64_16_getLsbD_15 (v : BitVec 16) :
    (v.signExtend 64).getLsbD 15 = v.getLsbD 15 :=
  signExtend_getLsbD_of_ge_width v 15 (by decide) (by decide)

@[simp] theorem signExtend64_16_getLsbD_63 (v : BitVec 16) :
    (v.signExtend 64).getLsbD 63 = v.getLsbD 15 :=
  signExtend_getLsbD_of_ge_width v 63 (by decide) (by decide)

@[simp] theorem signExtend64_32_getLsbD_31 (v : BitVec 32) :
    (v.signExtend 64).getLsbD 31 = v.getLsbD 31 :=
  signExtend_getLsbD_of_ge_width v 31 (by decide) (by decide)

@[simp] theorem signExtend64_32_getLsbD_63 (v : BitVec 32) :
    (v.signExtend 64).getLsbD 63 = v.getLsbD 31 :=
  signExtend_getLsbD_of_ge_width v 63 (by decide) (by decide)

@[simp] theorem zeroExtend64_32_getLsbD_lt (v : BitVec 32) (i : Nat) (h : i < 32) :
    (v.zeroExtend 64).getLsbD i = v.getLsbD i := by
  have hi : i < 64 := by omega
  rw [BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_setWidth, decide_eq_true hi, Bool.true_and]

@[simp] theorem zeroExtend64_8_getLsbD_lt (b : BitVec 8) (i : Nat) (h : i < 8) :
    (b.zeroExtend 64).getLsbD i = b.getLsbD i := by
  have hi : i < 64 := by omega
  rw [BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_setWidth, decide_eq_true hi, Bool.true_and]

@[simp] theorem zeroExtend32_8_getLsbD_lt (b : BitVec 8) (i : Nat) (h : i < 8) :
    (b.zeroExtend 32).getLsbD i = b.getLsbD i := by
  have hi : i < 32 := by omega
  rw [BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_setWidth, decide_eq_true hi, Bool.true_and]

@[simp] theorem zeroExtend64_8_getLsbD_7 (b : BitVec 8) :
    (b.zeroExtend 64).getLsbD 7 = b.getLsbD 7 :=
  zeroExtend64_8_getLsbD_lt b 7 (by decide)

@[simp] theorem zeroExtend32_8_getLsbD_7 (b : BitVec 8) :
    (b.zeroExtend 32).getLsbD 7 = b.getLsbD 7 :=
  zeroExtend32_8_getLsbD_lt b 7 (by decide)

/-! ## 5. Power-of-Two `TST` / `ANDS` Single-Bit Test Lemmas -/

private theorem twoPow_ne_zero {w : Nat} (k : Nat) (hk : k < w) :
    BitVec.twoPow w k ≠ 0#w := by
  intro h0
  have hbit := congrArg (·.getLsbD k) h0
  simp [hk] at hbit

theorem and_twoPow_beq_zero {w : Nat} (x : BitVec w) (k : Nat) (hk : k < w) :
    ((x &&& (1#w <<< k)) == 0#w) = !x.getLsbD k := by
  rw [← BitVec.twoPow_eq w k, BitVec.and_twoPow]
  cases hbit : x.getLsbD k
  · simp
  · simp [beq_eq_false_iff_ne.mpr (twoPow_ne_zero k hk)]

theorem and_twoPow_bne_zero {w : Nat} (x : BitVec w) (k : Nat) (hk : k < w) :
    ((x &&& (1#w <<< k)) != 0#w) = x.getLsbD k := by
  simp only [bne, and_twoPow_beq_zero x k hk, Bool.not_not]

theorem and_mask_sign8_64_beq_zero (b : BitVec 8) :
    (((b.signExtend 64) &&& 0x80#64) == 0#64) = !b.getLsbD 7 := by
  have hmask : (0x80#64 : BitVec 64) = 1#64 <<< 7 := rfl
  rw [hmask, and_twoPow_beq_zero _ 7 (by decide), signExtend64_8_getLsbD_7]

theorem and_mask_sign8_64_bne_zero (b : BitVec 8) :
    (((b.signExtend 64) &&& 0x80#64) != 0#64) = b.getLsbD 7 := by
  simp only [bne, and_mask_sign8_64_beq_zero, Bool.not_not]

theorem and_mask_sign8_32_beq_zero (b : BitVec 8) :
    (((b.signExtend 32) &&& 0x80#32) == 0#32) = !b.getLsbD 7 := by
  have hmask : (0x80#32 : BitVec 32) = 1#32 <<< 7 := rfl
  rw [hmask, and_twoPow_beq_zero _ 7 (by decide), signExtend32_8_getLsbD_7]

theorem and_mask_sign8_32_bne_zero (b : BitVec 8) :
    (((b.signExtend 32) &&& 0x80#32) != 0#32) = b.getLsbD 7 := by
  simp only [bne, and_mask_sign8_32_beq_zero, Bool.not_not]

theorem and_mask_zext8_64_beq_zero (b : BitVec 8) :
    (((b.zeroExtend 64) &&& 0x80#64) == 0#64) = !b.getLsbD 7 := by
  have hmask : (0x80#64 : BitVec 64) = 1#64 <<< 7 := rfl
  rw [hmask, and_twoPow_beq_zero _ 7 (by decide), zeroExtend64_8_getLsbD_7]

theorem and_mask_zext8_64_bne_zero (b : BitVec 8) :
    (((b.zeroExtend 64) &&& 0x80#64) != 0#64) = b.getLsbD 7 := by
  simp only [bne, and_mask_zext8_64_beq_zero, Bool.not_not]

theorem and_mask_zext8_32_beq_zero (b : BitVec 8) :
    (((b.zeroExtend 32) &&& 0x80#32) == 0#32) = !b.getLsbD 7 := by
  have hmask : (0x80#32 : BitVec 32) = 1#32 <<< 7 := rfl
  rw [hmask, and_twoPow_beq_zero _ 7 (by decide), zeroExtend32_8_getLsbD_7]

theorem and_mask_zext8_32_bne_zero (b : BitVec 8) :
    (((b.zeroExtend 32) &&& 0x80#32) != 0#32) = b.getLsbD 7 := by
  simp only [bne, and_mask_zext8_32_beq_zero, Bool.not_not]

theorem and_one64_beq_zero (x : BitVec 64) :
    ((x &&& 1#64) == 0#64) = !x.getLsbD 0 := by
  have hmask : (1#64 : BitVec 64) = 1#64 <<< 0 := rfl
  rw [hmask, and_twoPow_beq_zero x 0 (by decide)]

theorem and_one64_bne_zero (x : BitVec 64) :
    ((x &&& 1#64) != 0#64) = x.getLsbD 0 := by
  simp only [bne, and_one64_beq_zero, Bool.not_not]

theorem and_one32_beq_zero (x : BitVec 32) :
    ((x &&& 1#32) == 0#32) = !x.getLsbD 0 := by
  have hmask : (1#32 : BitVec 32) = 1#32 <<< 0 := rfl
  rw [hmask, and_twoPow_beq_zero x 0 (by decide)]

theorem and_one32_bne_zero (x : BitVec 32) :
    ((x &&& 1#32) != 0#32) = x.getLsbD 0 := by
  simp only [bne, and_one32_beq_zero, Bool.not_not]

/-! ## 6. Negative-Immediate Addition, `BitfieldOp`, & `AddWithCarry` Lemmas -/

theorem bitfieldOp_beq_self (op : Arm64.BitfieldOp) : (op == op) = true := by
  cases op <;> rfl

theorem bv64_add_neg_ofNat (a : BitVec 64) (imm : BitVec 64) (k : Nat)
    (h : (imm + BitVec.ofNat 64 k == 0#64) = true := by decide) :
    a + imm = a - BitVec.ofNat 64 k := by
  have hsum : imm + BitVec.ofNat 64 k = 0#64 := eq_of_beq h
  calc
    a + imm = (a + imm + BitVec.ofNat 64 k) - BitVec.ofNat 64 k :=
      (BitVec.add_sub_cancel (a + imm) (BitVec.ofNat 64 k)).symm
    _ = (a + (imm + BitVec.ofNat 64 k)) - BitVec.ofNat 64 k := by
      rw [BitVec.add_assoc]
    _ = a - BitVec.ofNat 64 k := by
      rw [hsum, BitVec.add_zero]

theorem bv64_add_neg64 (a : BitVec 64) :
    a + 0xffff_ffff_ffff_ffc0#64 = a - 64#64 :=
  bv64_add_neg_ofNat a 0xffff_ffff_ffff_ffc0#64 64

theorem bv64_add_neg48 (a : BitVec 64) :
    a + 0xffff_ffff_ffff_ffd0#64 = a - 48#64 :=
  bv64_add_neg_ofNat a 0xffff_ffff_ffff_ffd0#64 48

theorem bv64_add_neg32 (a : BitVec 64) :
    a + 0xffff_ffff_ffff_ffe0#64 = a - 32#64 :=
  bv64_add_neg_ofNat a 0xffff_ffff_ffff_ffe0#64 32

theorem bv64_add_neg16 (a : BitVec 64) :
    a + 0xffff_ffff_ffff_fff0#64 = a - 16#64 :=
  bv64_add_neg_ofNat a 0xffff_ffff_ffff_fff0#64 16

theorem bv64_add_neg8 (a : BitVec 64) :
    a + 0xffff_ffff_ffff_fff8#64 = a - 8#64 :=
  bv64_add_neg_ofNat a 0xffff_ffff_ffff_fff8#64 8

theorem bv64_add_neg1 (a : BitVec 64) :
    a + 0xffff_ffff_ffff_ffff#64 = a - 1#64 :=
  bv64_add_neg_ofNat a 0xffff_ffff_ffff_ffff#64 1

/-- Result value of 64-bit `Arm64.AddWithCarry64` subtracting `1#64` (`SUB`/`SUBS #1`) equals `a - 1#64`. -/
@[simp] theorem AddWithCarry64_sub_one (a : BitVec 64) :
    (Arm64.AddWithCarry64 a 0xffff_ffff_ffff_fffe#64 true).1 = a - 1#64 := by
  have hnot : (0xffff_ffff_ffff_fffe#64 : BitVec 64) = ~~~1#64 := rfl
  rw [hnot, AddWithCarry64_sub_fst]

/-- Result value of 64-bit `Arm64.AddWithCarry64` adding `-1` (`0xffff_ffff_ffff_ffff#64`) equals `a - 1#64`. -/
@[simp] theorem AddWithCarry64_add_neg1_fst (a : BitVec 64) :
    (Arm64.AddWithCarry64 a 0xffff_ffff_ffff_ffff#64 false).1 = a - 1#64 := by
  rw [AddWithCarry64_add_fst, bv64_add_neg1]

/-! ## 7. `PState` Field Projections & Symbolic `Bool` `ite` Lemmas -/

/-- Negative flag `n` of addition flags `addPState x y` (`ADDS`/`CMN`) equals `(x + y).msb`. -/
@[simp]
theorem addPState_n {w : Nat} (x y : BitVec w) :
    (addPState x y).n = (x + y).msb := by
  have h := congrArg BitVec.msb (AddWithCarry_add_fst x y)
  simpa [addPState, AddWithCarry] using h

/-- Zero flag `z` of addition flags `addPState x y` (`ADDS`/`CMN`) equals `(x + y) == 0#w`. -/
@[simp]
theorem addPState_z {w : Nat} (x y : BitVec w) :
    (addPState x y).z = ((x + y) == 0#w) := by
  have h := congrArg (· == 0#w) (AddWithCarry_add_fst x y)
  simpa [addPState, AddWithCarry] using h

/-- Negative flag `n` of subtraction flags `subPState x y` (`SUBS`/`CMP`) equals `(x - y).msb`. -/
@[simp]
theorem subPState_n {w : Nat} (x y : BitVec w) :
    (subPState x y).n = (x - y).msb := by
  have h := congrArg BitVec.msb (AddWithCarry_sub_fst x y)
  simpa [subPState, AddWithCarry] using h

/-- Zero flag `z` of subtraction flags `subPState x y` (`SUBS`/`CMP`) equals `x == y`. -/
@[simp]
theorem subPState_z {w : Nat} (x y : BitVec w) :
    (subPState x y).z = (x == y) := by
  have h := congrArg (· == 0#w) (AddWithCarry_sub_fst x y)
  have hz : (subPState x y).z = ((x - y) == 0#w) := by
    simpa [subPState, AddWithCarry] using h
  exact hz.trans (sub_beq_zero x y)

/-- Carry flag `c` (not-borrow) of subtraction flags `subPState x y` (`SUBS`/`CMP`) equals `decide (y ≤ x)`. -/
@[simp]
theorem subPState_c {w : Nat} (x y : BitVec w) :
    (subPState x y).c = decide (y ≤ x) :=
  sub_carry_eq_decide_le x y

/-- Negative flag `n` of logical flags `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `r.msb`. -/
@[simp]
theorem logicalPState_n {w : Nat} (r : BitVec w) :
    (logicalPState r).n = r.msb := rfl

/-- Zero flag `z` of logical flags `logicalPState r` (`ANDS`/`TST`/`BICS`) equals `r == 0#w`. -/
@[simp]
theorem logicalPState_z {w : Nat} (r : BitVec w) :
    (logicalPState r).z = (r == 0#w) := rfl

/-- Carry flag `c` of logical flags `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `false`. -/
@[simp]
theorem logicalPState_c {w : Nat} (r : BitVec w) :
    (logicalPState r).c = false := rfl

/-- Overflow flag `v` of logical flags `logicalPState r` (`ANDS`/`TST`/`BICS`) is always `false`. -/
@[simp]
theorem logicalPState_v {w : Nat} (r : BitVec w) :
    (logicalPState r).v = false := rfl

theorem truncate_ite {w1 : Nat} (w2 : Nat) (c : Bool) (a b : BitVec w1) :
    (if c then a else b).truncate w2 = if c then a.truncate w2 else b.truncate w2 := by
  cases c <;> rfl

theorem zeroExtend_ite {w1 : Nat} (w2 : Nat) (c : Bool) (a b : BitVec w1) :
    (if c then a else b).zeroExtend w2 = if c then a.zeroExtend w2 else b.zeroExtend w2 := by
  cases c <;> rfl

theorem signExtend_ite {w1 : Nat} (w2 : Nat) (c : Bool) (a b : BitVec w1) :
    (if c then a else b).signExtend w2 = if c then a.signExtend w2 else b.signExtend w2 := by
  cases c <;> rfl

theorem truncate32_ite_one_zero_64 (c : Prop) [Decidable c] :
    ((if c then (1#64 : BitVec 64) else 0#64)).truncate 32 = if c then 1#32 else 0#32 := by
  split <;> rfl

theorem zeroExtend64_ite_one_zero_32 (c : Prop) [Decidable c] :
    ((if c then (1#32 : BitVec 32) else 0#32)).zeroExtend 64 = if c then 1#64 else 0#64 := by
  split <;> rfl

@[simp]
theorem setWidth32_ite_one_zero_64 (c : Prop) [Decidable c] :
    BitVec.setWidth 32 (if c then (1#64 : BitVec 64) else 0#64) = if c then 1#32 else 0#32 := by
  split <;> rfl

@[simp]
theorem setWidth64_ite_one_zero_32 (c : Prop) [Decidable c] :
    BitVec.setWidth 64 (if c then (1#32 : BitVec 32) else 0#32) = if c then 1#64 else 0#64 := by
  split <;> rfl

@[simp]
theorem beq_zero_ite_one_zero_64 (c : Bool) :
    ((if c then (1#64 : BitVec 64) else 0#64) == 0#64) = !c := by
  cases c <;> rfl

@[simp]
theorem bne_zero_ite_one_zero_64 (c : Bool) :
    ((if c then (1#64 : BitVec 64) else 0#64) != 0#64) = c := by
  cases c <;> rfl

@[simp]
theorem beq_zero_ite_one_zero_32 (c : Bool) :
    ((if c then (1#32 : BitVec 32) else 0#32) == 0#32) = !c := by
  cases c <;> rfl

@[simp]
theorem bne_zero_ite_one_zero_32 (c : Bool) :
    ((if c then (1#32 : BitVec 32) else 0#32) != 0#32) = c := by
  cases c <;> rfl

theorem bv64_add_one_beq_zero_eq_false {x : BitVec 64} (h : x ≠ ~~~0#64) :
    ((x + 1#64) == 0#64) = false := by
  apply Bool.eq_false_iff.mpr
  intro heq
  apply h
  have h1 : x + 1#64 = 0#64 := eq_of_beq heq
  have h2 : x + 1#64 - 1#64 = 0#64 - 1#64 := congrArg (· - 1#64) h1
  rw [BitVec.add_sub_cancel] at h2
  exact h2

/-! ## 8. Carry-Chain Arithmetic Lemmas (`ADC`/`ADCS`/`SBC`/`SBCS`/`NGC`/`NGCS`) -/

/-- Expand add-with-carry value `adcVal x y c` (`ADC`/`ADCS`) to `x + y + (if c then 1#w else 0#w)`. -/
theorem adcVal_eq {w : Nat} (x y : BitVec w) (c : Bool) :
    adcVal x y c = x + y + (if c then 1#w else 0#w) := by
  dsimp only [adcVal, AddWithCarry]
  cases c with
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte, BitVec.add_zero]
    change BitVec.setWidth w (0#(w + 1) + (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))) = x + y
    rw [BitVec.setWidth_add _ _ (Nat.le_succ w), BitVec.setWidth_add _ _ (Nat.le_succ w)]
    change (0#(w + 1)).truncate w + ((y.zeroExtend (w + 1)).truncate w + (x.zeroExtend (w + 1)).truncate w) = x + y
    rw [truncate_zero_succ, truncate_succ_self, truncate_succ_self, BitVec.zero_add, BitVec.add_comm]
  | true =>
    simp only [↓reduceIte]
    change BitVec.setWidth w (1#(w + 1) + (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))) = x + y + 1#w
    rw [BitVec.setWidth_add _ _ (Nat.le_succ w), BitVec.setWidth_add _ _ (Nat.le_succ w)]
    change (1#(w + 1)).truncate w + ((y.zeroExtend (w + 1)).truncate w + (x.zeroExtend (w + 1)).truncate w) = x + y + 1#w
    rw [truncate_one_succ, truncate_succ_self, truncate_succ_self, BitVec.add_comm 1#w (y + x), BitVec.add_comm y x]

/-- Add-with-carry `adcVal x y false` with carry-in `false` simplifies to `x + y`. -/
@[simp]
theorem adcVal_false {w : Nat} (x y : BitVec w) :
    adcVal x y false = x + y := by
  rw [adcVal_eq]; simp

/-- Add-with-carry `adcVal x y true` with carry-in `true` simplifies to `x + y + 1#w`. -/
@[simp]
theorem adcVal_true {w : Nat} (x y : BitVec w) :
    adcVal x y true = x + y + 1#w := by
  rw [adcVal_eq]; simp

/-- Expand subtract-with-carry value `sbcVal x y c` (`SBC`/`SBCS`) to `x - y - (if c then 0#w else 1#w)`. -/
theorem sbcVal_eq {w : Nat} (x y : BitVec w) (c : Bool) :
    sbcVal x y c = x - y - (if c then 0#w else 1#w) := by
  change adcVal x (~~~y) c = _
  rw [adcVal_eq]
  cases c with
  | true =>
    simp only [↓reduceIte, BitVec.sub_zero]
    rw [BitVec.add_assoc, ← BitVec.neg_eq_not_add, ← BitVec.sub_eq_add_neg]
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte, BitVec.add_zero]
    have hnot : ~~~y = -y - 1#w := by
      have h := BitVec.neg_eq_not_add y
      have h2 := congrArg (· - 1#w) h.symm
      simpa [BitVec.add_sub_cancel] using h2
    rw [hnot, BitVec.sub_eq_add_neg (-y) 1#w, BitVec.sub_eq_add_neg x y,
        BitVec.sub_eq_add_neg (x + -y) 1#w, BitVec.add_assoc]

/-- Subtract-with-carry `sbcVal x y true` (no borrow-in) simplifies to `x - y`. -/
@[simp]
theorem sbcVal_true {w : Nat} (x y : BitVec w) :
    sbcVal x y true = x - y := by
  rw [sbcVal_eq]; simp

/-- Subtract-with-carry `sbcVal x y false` (borrow-in) simplifies to `x - y - 1#w`. -/
@[simp]
theorem sbcVal_false {w : Nat} (x y : BitVec w) :
    sbcVal x y false = x - y - 1#w := by
  rw [sbcVal_eq]; simp

/-- Negate-with-carry `sbcVal 0#w y c` (`NGC`/`NGCS`) simplifies to `-y - (if c then 0#w else 1#w)`. -/
@[simp]
theorem sbcVal_zero_left {w : Nat} (y : BitVec w) (c : Bool) :
    sbcVal 0#w y c = -y - (if c then 0#w else 1#w) := by
  rw [sbcVal_eq, BitVec.zero_sub]

private theorem adc_usum_toNat {w : Nat} (x y : BitVec w) (c : Bool) :
    ((if c then 1#(w + 1) else 0#(w + 1)) +
      (y.zeroExtend (w + 1) + x.zeroExtend (w + 1))).toNat =
    x.toNat + y.toNat + c.toNat := by
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  have hpow : 2 ^ (w + 1) = 2 * 2 ^ w := by rw [Nat.pow_succ]; omega
  cases c with
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte, Bool.toNat_false, Nat.add_zero, BitVec.zero_add]
    change (BitVec.setWidth (w + 1) y + BitVec.setWidth (w + 1) x).toNat = x.toNat + y.toNat
    rw [BitVec.toNat_add,
        BitVec.toNat_setWidth_of_le (Nat.le_succ w),
        BitVec.toNat_setWidth_of_le (Nat.le_succ w), hpow]
    generalize 2 ^ w = N at hx hy ⊢
    rw [Nat.add_comm y.toNat x.toNat]
    exact Nat.mod_eq_of_lt (by omega)
  | true =>
    simp only [↓reduceIte, Bool.toNat_true]
    change (1#(w + 1) + (BitVec.setWidth (w + 1) y + BitVec.setWidth (w + 1) x)).toNat = x.toNat + y.toNat + 1
    rw [BitVec.toNat_add, BitVec.toNat_add,
        BitVec.toNat_setWidth_of_le (Nat.le_succ w),
        BitVec.toNat_setWidth_of_le (Nat.le_succ w),
        BitVec.toNat_ofNat, hpow]
    generalize 2 ^ w = N at hx hy ⊢
    have h1 : 1 % (2 * N) = 1 := Nat.mod_eq_of_lt (by omega)
    have hinner : (y.toNat + x.toNat) % (2 * N) = y.toNat + x.toNat := Nat.mod_eq_of_lt (by omega)
    rw [h1, hinner]
    have houter : (1 + (y.toNat + x.toNat)) % (2 * N) = 1 + (y.toNat + x.toNat) := Nat.mod_eq_of_lt (by omega)
    rw [houter]; omega

/-- Carry-out flag `c` of add-with-carry `adcPState x y c` (`ADCS`) equals `decide (2 ^ w ≤ x.toNat + y.toNat + c.toNat)`. -/
theorem adcPState_c {w : Nat} (x y : BitVec w) (c : Bool) :
    (adcPState x y c).c = decide (2 ^ w ≤ x.toNat + y.toNat + c.toNat) := by
  dsimp only [adcPState, AddWithCarry]
  apply Bool.eq_iff_iff.mpr
  rw [BitVec.msb_eq_true_iff_two_mul_ge, decide_eq_true_iff, adc_usum_toNat]
  have hpow : 2 ^ (w + 1) = 2 * 2 ^ w := by rw [Nat.pow_succ]; omega
  rw [hpow]; omega

/-- Carry-out flag `c` of addition `addPState x y` (`ADDS`/`CMN`) equals `decide (2 ^ w ≤ x.toNat + y.toNat)`. -/
theorem addPState_c {w : Nat} (x y : BitVec w) :
    (addPState x y).c = decide (2 ^ w ≤ x.toNat + y.toNat) := by
  simpa [addPState, adcPState] using adcPState_c x y false

/-- Carry-out (not-borrow) flag `c` of subtract-with-carry `sbcPState x y c` (`SBCS`) equals `decide (y.toNat + borrow ≤ x.toNat)`. -/
theorem sbcPState_c {w : Nat} (x y : BitVec w) (c : Bool) :
    (sbcPState x y c).c = decide (y.toNat + (if c then 0 else 1) ≤ x.toNat) := by
  change (adcPState x (~~~y) c).c = _
  rw [adcPState_c, BitVec.toNat_not]
  have hy : y.toNat < 2 ^ w := y.isLt
  apply Bool.eq_iff_iff.mpr
  simp only [decide_eq_true_iff]
  cases c <;> simp only [Bool.toNat_false, Bool.toNat_true, Bool.false_eq_true, ↓reduceIte] <;> omega

/-- `BitVec.toNat` of `adcVal x y c` equals `(x.toNat + y.toNat + c.toNat) % 2 ^ w`. -/
theorem adcVal_toNat_eq {w : Nat} (x y : BitVec w) (c : Bool) :
    (adcVal x y c).toNat = (x.toNat + y.toNat + c.toNat) % 2 ^ w := by
  dsimp only [adcVal, AddWithCarry]
  rw [BitVec.truncate_eq_setWidth, BitVec.toNat_setWidth, adc_usum_toNat]

/-- `BitVec.toNat` of `sbcVal x y c` equals `(2 ^ w + x.toNat - y.toNat - borrow) % 2 ^ w`. -/
theorem sbcVal_toNat_eq {w : Nat} (x y : BitVec w) (c : Bool) :
    (sbcVal x y c).toNat = (2 ^ w + x.toNat - y.toNat - (if c then 0 else 1)) % 2 ^ w := by
  change (adcVal x (~~~y) c).toNat = _
  rw [adcVal_toNat_eq, BitVec.toNat_not]
  have hy : y.toNat < 2 ^ w := y.isLt
  congr 1
  cases c <;> simp only [Bool.toNat_false, Bool.toNat_true, Bool.false_eq_true, ↓reduceIte] <;> omega

/-- Exact `Nat` carry identity for `ADCS`: `adcVal.toNat + 2 ^ w * carryOut = x.toNat + y.toNat + c.toNat`. -/
theorem adc_toNat_carry {w : Nat} (x y : BitVec w) (c : Bool) :
    (adcVal x y c).toNat + 2 ^ w * (adcPState x y c).c.toNat = x.toNat + y.toNat + c.toNat := by
  rw [adcVal_toNat_eq, adcPState_c]
  have hx : x.toNat < 2 ^ w := x.isLt
  have hy : y.toNat < 2 ^ w := y.isLt
  have hc : c.toNat ≤ 1 := by cases c <;> decide
  generalize 2 ^ w = N at hx hy ⊢
  by_cases hge : N ≤ x.toNat + y.toNat + c.toNat
  · simp only [decide_eq_true hge, Bool.toNat_true, Nat.mul_one]
    have hmod : (x.toNat + y.toNat + c.toNat) % N = x.toNat + y.toNat + c.toNat - N := by
      have h1 : x.toNat + y.toNat + c.toNat = (x.toNat + y.toNat + c.toNat - N) + N := by omega
      conv => lhs; rw [h1]
      rw [Nat.add_mod_right]
      exact Nat.mod_eq_of_lt (by omega)
    rw [hmod]; omega
  · simp only [decide_eq_false hge, Bool.toNat_false, Nat.mul_zero, Nat.add_zero]
    exact Nat.mod_eq_of_lt (by omega)

/-- Exact `Nat` carry identity for `ADDS` (`addPState`): `(x + y).toNat + 2 ^ w * carryOut = x.toNat + y.toNat`. -/
theorem add_toNat_carry {w : Nat} (x y : BitVec w) :
    (x + y).toNat + 2 ^ w * (addPState x y).c.toNat = x.toNat + y.toNat := by
  have h := adc_toNat_carry x y false
  simpa [addPState, adcPState] using h

/-- Exact `Nat` borrow identity for `SBCS` (`sbcVal`/`sbcPState`). -/
theorem sbc_toNat_borrow {w : Nat} (x y : BitVec w) (c : Bool) :
    (sbcVal x y c).toNat + y.toNat + (if c then 0 else 1) =
      x.toNat + 2 ^ w * (if (sbcPState x y c).c then 0 else 1) := by
  have h := adc_toNat_carry x (~~~y) c
  change (sbcVal x y c).toNat + 2 ^ w * (sbcPState x y c).c.toNat = x.toNat + (~~~y).toNat + c.toNat at h
  rw [BitVec.toNat_not] at h
  have hy : y.toNat < 2 ^ w := y.isLt
  cases hc : (sbcPState x y c).c <;> cases c <;>
    simp only [hc, Bool.toNat_false, Bool.toNat_true, Bool.false_eq_true, ↓reduceIte,
      Nat.mul_zero, Nat.mul_one] at h ⊢ <;> omega

/-- Exact `Nat` borrow identity for `SUBS` (`subPState`): `(x - y).toNat + y.toNat = x.toNat + 2 ^ w * borrowOut`. -/
theorem sub_toNat_borrow {w : Nat} (x y : BitVec w) :
    (x - y).toNat + y.toNat =
      x.toNat + 2 ^ w * (if (subPState x y).c then 0 else 1) := by
  have h := sbc_toNat_borrow x y true
  simp only [sbcVal_true, ↓reduceIte, Nat.add_zero] at h
  exact h

/-- Two-limb `ADCS` carry-chain identity relating `(r0, r1, c2)` to 2-limb unsigned `Nat` addition. -/
theorem adc2_toNat_carry {w : Nat} (x0 x1 y0 y1 : BitVec w) (c0 : Bool) :
    let r0 := adcVal x0 y0 c0
    let c1 := (adcPState x0 y0 c0).c
    let r1 := adcVal x1 y1 c1
    let c2 := (adcPState x1 y1 c1).c
    r0.toNat + 2 ^ w * r1.toNat + 2 ^ (2 * w) * c2.toNat =
      (x0.toNat + 2 ^ w * x1.toNat) + (y0.toNat + 2 ^ w * y1.toNat) + c0.toNat := by
  dsimp only
  have h0 := adc_toNat_carry x0 y0 c0
  have h1 := adc_toNat_carry x1 y1 (adcPState x0 y0 c0).c
  have hpow : 2 ^ (2 * w) = 2 ^ w * 2 ^ w := by rw [Nat.two_mul, Nat.pow_add]
  rw [hpow]
  have h1' : 2 ^ w * ((adcVal x1 y1 (adcPState x0 y0 c0).c).toNat +
      2 ^ w * (adcPState x1 y1 (adcPState x0 y0 c0).c).c.toNat) =
      2 ^ w * (x1.toNat + y1.toNat + (adcPState x0 y0 c0).c.toNat) :=
    congrArg (2 ^ w * ·) h1
  simp only [Nat.mul_add, ← Nat.mul_assoc] at h1'
  omega

/-- Two-limb `SBCS` borrow-chain identity relating `(r0, r1, c2)` to 2-limb unsigned `Nat` subtraction. -/
theorem sbc2_toNat_borrow {w : Nat} (x0 x1 y0 y1 : BitVec w) (c0 : Bool) :
    let r0 := sbcVal x0 y0 c0
    let c1 := (sbcPState x0 y0 c0).c
    let r1 := sbcVal x1 y1 c1
    let c2 := (sbcPState x1 y1 c1).c
    r0.toNat + 2 ^ w * r1.toNat + (y0.toNat + 2 ^ w * y1.toNat) + (if c0 then 0 else 1) =
      (x0.toNat + 2 ^ w * x1.toNat) + 2 ^ (2 * w) * (if c2 then 0 else 1) := by
  dsimp only
  have h0 := sbc_toNat_borrow x0 y0 c0
  have h1 := sbc_toNat_borrow x1 y1 (sbcPState x0 y0 c0).c
  have hpow : 2 ^ (2 * w) = 2 ^ w * 2 ^ w := by rw [Nat.two_mul, Nat.pow_add]
  rw [hpow]
  have h1' : 2 ^ w * ((sbcVal x1 y1 (sbcPState x0 y0 c0).c).toNat + y1.toNat +
      (if (sbcPState x0 y0 c0).c then 0 else 1)) =
      2 ^ w * (x1.toNat + 2 ^ w * (if (sbcPState x1 y1 (sbcPState x0 y0 c0).c).c then 0 else 1)) :=
    congrArg (2 ^ w * ·) h1
  simp only [Nat.mul_add, ← Nat.mul_assoc] at h1'
  omega

end Carbon
