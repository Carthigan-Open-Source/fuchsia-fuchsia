/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Decode
public import Arm64.Trusted.Object.Reloc
public import ProofLib.Object.Types
public import ProofLib.BV.EvalPure

/-!
# Symbolic Instruction Decode & Relocation Lemmas (`ProofLib.BV.Decode`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, `Init`-only).
- **Purpose**: Symbolic decode (`Arm64.decode`) and pure single-step evaluation
  (`Carbon.evalPureInstr?`) theorems for relocated 32-bit AArch64 instruction words
  (`adrpWord`, `adrWord`, `lo12Word`, `ldrToAddWord`, `branchWord`, `imm19Word`, `tstbr14Word`)
  over symbolic 64-bit addresses `pc`, `target`, and `dest`.
-/

@[expose] public section

namespace Carbon

open Arm64
open Arm64.Obj

/-! ## Core Bit-Routing & Signed/Scaled Immediate Roundtrip Helpers -/

private theorem ite_true {α : Sort _} {c : Prop} [inst : Decidable c] (hc : c) (t e : α) :
    (if c then t else e) = t := by
  cases inst with
  | isTrue _ => rfl
  | isFalse hnc => exact absurd hc hnc

private theorem ite_false {α : Sort _} {c : Prop} [inst : Decidable c] (hc : ¬c) (t e : α) :
    (if c then t else e) = e := by
  cases inst with
  | isTrue hc' => exact absurd hc' hc
  | isFalse _ => rfl

private theorem bv_add_sub_cancel {w : Nat} (a b : BitVec w) : a + (b - a) = b := by
  rw [BitVec.add_comm, BitVec.sub_add_cancel]

private theorem eq_of_getLsbD {w : Nat} {a b : BitVec w}
    (h : ∀ i, i < w → a.getLsbD i = b.getLsbD i) : a = b :=
  BitVec.eq_of_getLsbD_eq h

private theorem extractLsb'_or {w : Nat} (a b : BitVec w) (lo len : Nat) :
    (a ||| b).extractLsb' lo len = a.extractLsb' lo len ||| b.extractLsb' lo len := by
  apply eq_of_getLsbD
  intro i hi
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_or, hi, decide_true, Bool.true_and]

private theorem extractLsb'_and {w : Nat} (a b : BitVec w) (lo len : Nat) :
    (a &&& b).extractLsb' lo len = a.extractLsb' lo len &&& b.extractLsb' lo len := by
  apply eq_of_getLsbD
  intro i hi
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_and, hi, decide_true, Bool.true_and]

private theorem extractLsb'_shiftLeft_zero_of_le {w : Nat} (x : BitVec w) (s lo len : Nat)
    (hle : lo + len ≤ s) :
    (x <<< s).extractLsb' lo len = 0#len := by
  apply eq_of_getLsbD
  intro i hi
  have hlt : lo + i < s := by omega
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_shiftLeft, BitVec.getLsbD_zero,
    hi, hlt, decide_true, Bool.not_true, Bool.and_false, Bool.false_and]

private theorem extractLsb'_shiftLeft_above {w : Nat} (x : BitVec w) (s lo len : Nat)
    (hle : s ≤ lo) (hbound : lo + len ≤ w) :
    (x <<< s).extractLsb' lo len = x.extractLsb' (lo - s) len := by
  apply eq_of_getLsbD
  intro i hi
  have hltw : lo + i < w := by omega
  have hnotlt : ¬(lo + i < s) := by omega
  have hidx : lo + i - s = lo - s + i := by omega
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_shiftLeft,
    hi, hltw, hnotlt, hidx, decide_true, decide_false, Bool.not_false, Bool.true_and]

private theorem extractLsb'_ushiftRight_setWidth32 (d : BitVec 64) (s lo len : Nat)
    (h32 : lo + len ≤ 32) :
    ((d >>> s).setWidth 32).extractLsb' lo len = d.extractLsb' (s + lo) len := by
  apply eq_of_getLsbD
  intro i hi
  have hlt32 : lo + i < 32 := by omega
  have hidx : s + (lo + i) = s + lo + i := by omega
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    hi, hlt32, hidx, decide_true, Bool.true_and]

private theorem extractLsb'_setWidth32 (d : BitVec 64) (lo len : Nat) (h32 : lo + len ≤ 32) :
    (d.setWidth 32).extractLsb' lo len = d.extractLsb' lo len := by
  simpa using extractLsb'_ushiftRight_setWidth32 d 0 lo len h32

private theorem shiftLeft_and_mask_eq_zero {w : Nat} (x m1 m2 : BitVec w) (s : Nat)
    (hzero : (m1 <<< s) &&& m2 = 0#w) :
    ((x &&& m1) <<< s) &&& m2 = 0#w := by
  apply eq_of_getLsbD
  intro i hi
  have hz : ((m1 <<< s) &&& m2).getLsbD i = false := by rw [hzero]; simp
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_zero] at hz ⊢
  cases h1 : decide (i < w) <;> cases h2 : decide (i < s) <;> simp_all

private theorem getLsbD_or_keep {w : BitVec 32} {keep patch : BitVec 32} {i : Nat}
    (hkeep : keep.getLsbD i = true) (hpatch : patch.getLsbD i = false) :
    ((w &&& keep) ||| patch).getLsbD i = w.getLsbD i := by
  simp [hkeep, hpatch]

private theorem getLsbD_shiftLeft_false_of_lt (x : BitVec 32) (s i : Nat) (hlt : i < s) :
    (x <<< s).getLsbD i = false := by
  simp [BitVec.getLsbD_shiftLeft, hlt]

private theorem getLsbD_and_shiftLeft_false (x m : BitVec 32) (s i : Nat)
    (hm : (m <<< s).getLsbD i = false) :
    ((x &&& m) <<< s).getLsbD i = false := by
  simp only [BitVec.getLsbD_shiftLeft, BitVec.getLsbD_and] at hm ⊢
  cases h1 : decide (i < 32) <;> cases h2 : decide (i < s) <;> simp_all

private theorem imm21_concat_eq (d : BitVec 64) (s : Nat) :
    (d.extractLsb' (s + 2) 19 ++ d.extractLsb' s 2 : BitVec 21) = d.extractLsb' s 21 := by
  apply eq_of_getLsbD
  intro i hi
  by_cases h2 : i < 2
  · simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb', hi, h2, decide_true,
      ↓reduceIte, Bool.true_and]
  · have hi19 : i - 2 < 19 := by omega
    have hidx : s + 2 + (i - 2) = s + i := by omega
    simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb', hi, h2, hi19, hidx,
      decide_true, ↓reduceIte, Bool.true_and]

/-! ### Abstract-Width Signed Range Roundtrip (`0` `2^64` expansion) -/

private theorem getLsbD_false_of_lt_two_pow {w : Nat} (x : BitVec w) {m i : Nat}
    (hlt : x.toNat < 2 ^ m) (hmi : m ≤ i) :
    x.getLsbD i = false := by
  have hpow : 2 ^ m ≤ 2 ^ i := Nat.pow_le_pow_right (by decide) hmi
  have hlt' : x.toNat < 2 ^ i := Nat.lt_of_lt_of_le hlt hpow
  rw [BitVec.getLsbD, Nat.testBit_lt_two_pow hlt']

private theorem toInt_of_msb_false_eq {w : Nat} (d : BitVec w) (hmsb : d.msb = false) :
    d.toInt = (d.toNat : Int) := by
  rw [BitVec.msb_eq_decide] at hmsb
  have hlt : ¬(2 ^ (w - 1) ≤ d.toNat) := of_decide_eq_false hmsb
  by_cases hw : w = 0
  · subst hw
    have hd0 : d.toNat = 0 := by have := d.isLt; omega
    simp [BitVec.toInt, hd0]
  · have hpow : 2 * 2 ^ (w - 1) = 2 ^ w := by
      have hw1 : (w - 1) + 1 = w := by omega
      calc 2 * 2 ^ (w - 1) = 2 ^ (w - 1) * 2 ^ 1 := by omega
        _ = 2 ^ ((w - 1) + 1) := (Nat.pow_add 2 (w - 1) 1).symm
        _ = 2 ^ w := by rw [hw1]
    have h2 : 2 * d.toNat < 2 ^ w := by
      rw [← hpow]
      generalize 2 ^ (w - 1) = H at hlt ⊢
      omega
    unfold BitVec.toInt
    rw [ite_true h2]

private theorem toInt_of_msb_true_eq_not {w : Nat} (d : BitVec w) (hmsb : d.msb = true) :
    d.toInt = -1 - ((~~~d).toNat : Int) := by
  have hw_pos : 0 < w := by
    cases w with
    | zero => cases hmsb
    | succ _ => omega
  rw [BitVec.msb_eq_decide] at hmsb
  have hge : 2 ^ (w - 1) ≤ d.toNat := of_decide_eq_true hmsb
  have hpow : 2 * 2 ^ (w - 1) = 2 ^ w := by
    have hw1 : (w - 1) + 1 = w := by omega
    calc 2 * 2 ^ (w - 1) = 2 ^ (w - 1) * 2 ^ 1 := by omega
      _ = 2 ^ ((w - 1) + 1) := (Nat.pow_add 2 (w - 1) 1).symm
      _ = 2 ^ w := by rw [hw1]
  have hnot2 : ¬(2 * d.toNat < 2 ^ w) := by
    rw [← hpow]
    generalize 2 ^ (w - 1) = H at hge ⊢
    omega
  unfold BitVec.toInt
  rw [ite_false hnot2, BitVec.toNat_not]
  have hdlt : d.toNat < 2 ^ w := d.isLt
  generalize 2 ^ w = N at hdlt ⊢
  omega

private theorem getLsbD_eq_of_toInt_in_range {w : Nat} (d : BitVec w) {m i : Nat}
    (hm : m < w) (hmi : m ≤ i) (hi : i < w)
    (hlo : -((2 ^ m : Nat) : Int) ≤ d.toInt)
    (hhi : d.toInt < ((2 ^ m : Nat) : Int)) :
    d.getLsbD i = d.getLsbD m := by
  cases hmsb : d.msb with
  | false =>
    rw [toInt_of_msb_false_eq d hmsb] at hhi
    have hnat : d.toNat < 2 ^ m := Int.ofNat_lt.mp hhi
    rw [getLsbD_false_of_lt_two_pow d hnat hmi,
        getLsbD_false_of_lt_two_pow d hnat (Nat.le_refl m)]
  | true =>
    rw [toInt_of_msb_true_eq_not d hmsb] at hlo
    have hnot_lt : (~~~d).toNat < 2 ^ m := by
      generalize 2 ^ m = M at hlo ⊢
      omega
    have hbi := getLsbD_false_of_lt_two_pow (~~~d) hnot_lt hmi
    have hbm := getLsbD_false_of_lt_two_pow (~~~d) hnot_lt (Nat.le_refl m)
    simp only [BitVec.getLsbD_not, hi, hm, decide_true, Bool.true_and,
      Bool.not_eq_false'] at hbi hbm
    rw [hbi, hbm]

private theorem signExtend_extractLsb'_shiftLeft_eq (d : BitVec 64) {k s : Nat}
    (hk : 0 < k) (hks : k + s < 64)
    (halign : ∀ j, j < s → d.getLsbD j = false)
    (hlo : -(2 ^ (k + s - 1) : Int) ≤ d.toInt)
    (hhi : d.toInt < (2 ^ (k + s - 1) : Int)) :
    ((d.extractLsb' s k).signExtend 64) <<< s = d := by
  have hcast : ((2 ^ (k + s - 1) : Nat) : Int) = (2 : Int) ^ (k + s - 1) := by simp
  rw [← hcast] at hlo hhi
  apply eq_of_getLsbD
  intro i hi
  by_cases hlt_s : i < s
  · simp only [BitVec.getLsbD_shiftLeft, hi, hlt_s, decide_true, Bool.not_true,
      Bool.and_false, Bool.false_and, halign i hlt_s]
  · have his64 : i - s < 64 := by omega
    simp only [BitVec.getLsbD_shiftLeft, hi, hlt_s, decide_true, decide_false,
      Bool.not_false, Bool.true_and, BitVec.getLsbD_signExtend, his64]
    by_cases hlt_k : i - s < k
    · have hidx : s + (i - s) = i := by omega
      simp only [hlt_k, ↓reduceIte, BitVec.getLsbD_extractLsb', decide_true, Bool.true_and, hidx]
    · have hk1 : k - 1 < k := by omega
      have hidx_m : s + (k - 1) = k + s - 1 := by omega
      have hm_lt : k + s - 1 < 64 := by omega
      have hm_le : k + s - 1 ≤ i := by omega
      have hmsb_ext : (d.extractLsb' s k).msb = d.getLsbD (k + s - 1) := by
        rw [BitVec.msb_eq_getLsbD_last, BitVec.getLsbD_extractLsb']
        simp only [hk1, decide_true, Bool.true_and, hidx_m]
      simp only [hlt_k, ↓reduceIte, hmsb_ext]
      exact (getLsbD_eq_of_toInt_in_range d hm_lt hm_le hi hlo hhi).symm

private theorem align_mod4_getLsbD (d : BitVec 64) (hmod : d.toNat % 4 = 0) :
    ∀ j, j < 2 → d.getLsbD j = false := by
  intro j hj
  rw [BitVec.getLsbD, Nat.testBit]
  match j with
  | 0 =>
    have : d.toNat % 2 = 0 := by omega
    simp [this]
  | 1 =>
    have : (d.toNat / 2) % 2 = 0 := by omega
    have hsh : d.toNat >>> 1 = d.toNat / 2 := Nat.shiftRight_eq_div_pow d.toNat 1
    simp [hsh, this]
  | _ + 2 => omega

private theorem pageOf_sub_getLsbD_lt12 (pc target : BitVec 64) :
    ∀ j, j < 12 → (pageOf target - pageOf pc).getLsbD j = false := by
  have htrunc : ∀ x : BitVec 64, (pageOf x).setWidth 12 = 0#12 := by
    intro x
    apply eq_of_getLsbD
    intro j hj
    have hmask : (0xfffffffffffff000#64).getLsbD j = false := by
      rcases j with _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | j'
      all_goals try rfl
      omega
    simp only [pageOf, BitVec.getLsbD_setWidth, BitVec.getLsbD_and, BitVec.getLsbD_zero,
      hj, decide_true, hmask, Bool.and_false]
  have hsub12 : (pageOf target - pageOf pc).setWidth 12 = 0#12 := by
    have hhom : ∀ a b : BitVec 64, (a - b).setWidth 12 = a.setWidth 12 - b.setWidth 12 := by
      intro a b
      apply BitVec.eq_of_toNat_eq
      simp only [BitVec.toNat_setWidth, BitVec.toNat_sub]
      have hdiv : (2 ^ 64 : Nat) = 4096 * 2 ^ 52 := by decide
      have hb : b.toNat < 4096 * 2 ^ 52 := by
        have := b.isLt; rw [hdiv] at this; exact this
      rw [hdiv]
      generalize 2 ^ 52 = K at hb ⊢
      have hadd : (4096 * K - b.toNat + a.toNat) % 4096 =
          (4096 - b.toNat % 4096 + a.toNat % 4096) % 4096 := by
        have h1 : 4096 * K - b.toNat + a.toNat =
            4096 * (K - 1 - b.toNat / 4096) + (4096 - b.toNat % 4096 + a.toNat) := by omega
        rw [h1, Nat.mul_add_mod]
        have h2 : (4096 - b.toNat % 4096 + a.toNat) % 4096 =
            ((4096 - b.toNat % 4096) % 4096 + a.toNat % 4096) % 4096 := Nat.add_mod _ _ 4096
        have h3 : (4096 - b.toNat % 4096 + a.toNat % 4096) % 4096 =
            ((4096 - b.toNat % 4096) % 4096 + (a.toNat % 4096) % 4096) % 4096 :=
          Nat.add_mod _ _ 4096
        rw [Nat.mod_mod] at h3
        rw [h2, ← h3]
      simpa using hadd
    rw [hhom, htrunc, htrunc]
    rfl
  intro j hj
  have hget : ((pageOf target - pageOf pc).setWidth 12).getLsbD j = false := by
    rw [hsub12]; simp
  simpa only [BitVec.getLsbD_setWidth, hj, decide_true, Bool.true_and] using hget

/-! ### Scaled `:lo12:` Offset Roundtrip -/

theorem lo12_zeroExtend_extractLsb' (target : BitVec 64) :
    ((target.extractLsb' 0 12).zeroExtend 64) = target &&& 0xfff#64 := by
  apply eq_of_getLsbD
  intro i hi
  by_cases h12 : i < 12
  · have hm : (0xfff#64).getLsbD i = true := by
      rcases i with _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | i'
      all_goals try rfl
      omega
    simp only [BitVec.zeroExtend, BitVec.getLsbD_setWidth, BitVec.getLsbD_extractLsb',
      BitVec.getLsbD_and, hi, h12, decide_true, Bool.true_and, Nat.zero_add, hm, Bool.and_true]
  · have hm : (0xfff#64).getLsbD i = false :=
      getLsbD_false_of_lt_two_pow (0xfff#64) (by decide : (0xfff#64).toNat < 2 ^ 12) (by omega)
    simp only [BitVec.zeroExtend, BitVec.getLsbD_setWidth, BitVec.getLsbD_extractLsb',
      BitVec.getLsbD_and, hi, h12, decide_true, decide_false, Bool.false_and,
      hm, Bool.and_false]

private theorem lo12Aligned_getLsbD_false {scale : Nat} {target : BitVec 64}
    (hscale : scale ≤ 4) (hal : scale = 0 ∨ Lo12Aligned scale target) :
    ∀ j, j < scale → target.getLsbD j = false := by
  intro j hj
  rcases hal with rfl | hal'
  · omega
  · unfold Lo12Aligned at hal'
    have hbit : (target &&& lo12AlignMask scale).getLsbD j = false := by
      rw [hal']; simp
    have hmask : (lo12AlignMask scale).getLsbD j = true := by
      match scale, j with
      | 1, 0 => rfl
      | 2, 0 | 2, 1 => rfl
      | 3, 0 | 3, 1 | 3, 2 => rfl
      | 4, 0 | 4, 1 | 4, 2 | 4, 3 => rfl
      | 0, _ => omega
      | 1, _ + 1 => omega
      | 2, _ + 2 => omega
      | 3, _ + 3 => omega
      | 4, _ + 4 => omega
      | _ + 5, _ => omega
    simpa [hmask] using hbit

private theorem lo12_scaled_roundtrip {scale : Nat} {target : BitVec 64}
    (hscale : scale ≤ 4) (hal : scale = 0 ∨ Lo12Aligned scale target) :
    ((((target &&& 0xfff#64).extractLsb' scale 12).zeroExtend 64) <<< scale) =
      target &&& 0xfff#64 := by
  have hlow := lo12Aligned_getLsbD_false hscale hal
  apply eq_of_getLsbD
  intro i hi
  by_cases hlt_s : i < scale
  · have ht : target.getLsbD i = false := hlow i hlt_s
    simp only [BitVec.getLsbD_shiftLeft, BitVec.getLsbD_and, hi, hlt_s, decide_true,
      Bool.not_true, Bool.and_false, Bool.false_and, ht]
  · have his64 : i - scale < 64 := by omega
    simp only [BitVec.getLsbD_shiftLeft, BitVec.zeroExtend, BitVec.getLsbD_setWidth,
      hi, hlt_s, his64, decide_true, decide_false, Bool.not_false, Bool.true_and]
    by_cases hlt12 : i - scale < 12
    · have hidx : scale + (i - scale) = i := by omega
      simp only [BitVec.getLsbD_extractLsb', hlt12, decide_true, Bool.true_and, hidx]
    · have hm : (0xfff#64).getLsbD i = false :=
        getLsbD_false_of_lt_two_pow (0xfff#64) (by decide : (0xfff#64).toNat < 2 ^ 12) (by omega)
      simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_and, hlt12, decide_false,
        Bool.false_and, hm, Bool.and_false]

@[simp]
theorem pageOf_add_lo12Of (x : BitVec 64) : pageOf x + lo12Of x = x := by
  have hdisj : pageOf x &&& lo12Of x = 0#64 := by
    unfold pageOf lo12Of
    rw [BitVec.and_assoc, ← BitVec.and_assoc 0xfffffffffffff000#64 x 0xfff#64,
        BitVec.and_comm 0xfffffffffffff000#64 x, BitVec.and_assoc x,
        show (0xfffffffffffff000#64 &&& 0xfff#64) = 0#64 from rfl,
        BitVec.and_zero, BitVec.and_zero]
  rw [BitVec.add_eq_or_of_and_eq_zero _ _ hdisj]
  apply eq_of_getLsbD
  intro i hi
  by_cases h12 : i < 12
  · have hm1 : (0xfffffffffffff000#64).getLsbD i = false := by
      rcases i with _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | i'
      all_goals try rfl
      omega
    have hm2 : (0xfff#64).getLsbD i = true := by
      rcases i with _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | i'
      all_goals try rfl
      omega
    simp only [pageOf, lo12Of, BitVec.getLsbD_or, BitVec.getLsbD_and, hm1, hm2,
      Bool.and_false, Bool.and_true, Bool.false_or]
  · have hm2 : (0xfff#64).getLsbD i = false :=
      getLsbD_false_of_lt_two_pow (0xfff#64) (by decide : (0xfff#64).toNat < 2 ^ 12) (by omega)
    have hm1 : (0xfffffffffffff000#64).getLsbD i = true := by
      have hnot : 0xfffffffffffff000#64 = ~~~(0xfff#64) := rfl
      rw [hnot, BitVec.getLsbD_not]
      simp only [hi, decide_true, Bool.true_and, hm2, Bool.not_false]
    simp only [pageOf, lo12Of, BitVec.getLsbD_or, BitVec.getLsbD_and, hm1, hm2,
      Bool.and_true, Bool.and_false, Bool.or_false]

/-! ## Header Gate & Bitfield Routing Combinators -/

private theorem and_submask {u M V M' V' : BitVec 32}
    (hu : u &&& M = V) (hsub : M &&& M' = M') (hval : V &&& M' = V') :
    u &&& M' = V' := by
  calc u &&& M' = u &&& (M &&& M') := by rw [hsub]
    _ = (u &&& M) &&& M' := (BitVec.and_assoc u M M').symm
    _ = V &&& M' := by rw [hu]
    _ = V' := hval

private theorem header_of_or_keep {w keep patch hdrMask hdrVal : BitVec 32}
    (hw : w &&& hdrMask = hdrVal)
    (hkeep : keep &&& hdrMask = hdrMask)
    (hpatch : patch &&& hdrMask = 0#32) :
    ((w &&& keep) ||| patch) &&& hdrMask = hdrVal := by
  rw [BitVec.and_or_distrib_right, BitVec.and_assoc, hkeep, hw, hpatch, BitVec.or_zero]

private theorem getLsbD_of_header {u M V : BitVec 32} {i : Nat}
    (hu : u &&& M = V) (hm : M.getLsbD i = true) :
    u.getLsbD i = V.getLsbD i := by
  have h : (u &&& M).getLsbD i = V.getLsbD i := by rw [hu]
  simpa only [BitVec.getLsbD_and, hm, Bool.and_true] using h

private theorem extractLsb'_of_header {u M V : BitVec 32} {lo len : Nat}
    (hu : u &&& M = V) (hm : M.extractLsb' lo len = BitVec.allOnes len) :
    u.extractLsb' lo len = V.extractLsb' lo len := by
  have h : (u &&& M).extractLsb' lo len = V.extractLsb' lo len := by rw [hu]
  rw [extractLsb'_and, hm, BitVec.and_allOnes] at h
  exact h

private theorem extractLsb'_or_keep {w keep patch : BitVec 32} {lo len : Nat}
    (hkeep : keep.extractLsb' lo len = BitVec.allOnes len)
    (hpatch : patch.extractLsb' lo len = 0#len) :
    ((w &&& keep) ||| patch).extractLsb' lo len = w.extractLsb' lo len := by
  rw [extractLsb'_or, extractLsb'_and, hkeep, hpatch, BitVec.and_allOnes, BitVec.or_zero]

private theorem extractLsb'_or_patch {w keep patch : BitVec 32} {lo len : Nat}
    (hkeep : keep.extractLsb' lo len = 0#len) :
    ((w &&& keep) ||| patch).extractLsb' lo len = patch.extractLsb' lo len := by
  rw [extractLsb'_or, extractLsb'_and, hkeep, BitVec.and_zero, BitVec.zero_or]

private theorem extractLsb'_and_shiftLeft_self {x m : BitVec 32} {s len : Nat}
    (hbound : s + len ≤ 32) (hm : m.extractLsb' 0 len = BitVec.allOnes len) :
    ((x &&& m) <<< s).extractLsb' s len = x.extractLsb' 0 len := by
  rw [extractLsb'_shiftLeft_above (x &&& m) s s len (Nat.le_refl s) hbound,
      Nat.sub_self, extractLsb'_and, hm, BitVec.and_allOnes]

private theorem guard_false {u M V M' V' : BitVec 32}
    (hu : u &&& M = V) (hdisj : ((V &&& M') == (V' &&& M)) = false) :
    ¬(((u &&& M') == V') = true) := by
  intro heq
  have h1 : u &&& M' = V' := eq_of_beq heq
  have h2 : V &&& M' = V' &&& M := by
    calc V &&& M' = (u &&& M) &&& M' := by rw [hu]
      _ = u &&& (M &&& M') := BitVec.and_assoc u M M'
      _ = u &&& (M' &&& M) := by rw [BitVec.and_comm M M']
      _ = (u &&& M') &&& M := (BitVec.and_assoc u M' M).symm
      _ = V' &&& M := by rw [h1]
  rw [h2, beq_self_eq_true] at hdisj
  cases hdisj

private theorem guard_eq_false {u M V C : BitVec 32}
    (hu : u &&& M = V) (hdisj : ((C &&& M) == V) = false) :
    ¬((u == C) = true) := by
  intro heq
  have h1 : u = C := eq_of_beq heq
  rw [← h1, hu, beq_self_eq_true] at hdisj
  cases hdisj

private theorem guard_and_false {u M V M' V' : BitVec 32} {b : Bool}
    (hu : u &&& M = V) (hdisj : ((V &&& M') == (V' &&& M)) = false) :
    ¬((((u &&& M') == V') && b) = true) := by
  intro heq
  rw [Bool.and_eq_true] at heq
  exact guard_false hu hdisj heq.1

private theorem guard_true {u M V M' V' : BitVec 32}
    (hu : u &&& M = V) (hsub : M &&& M' = M') (hval : V &&& M' = V') :
    ((u &&& M') == V') = true := by
  rw [and_submask hu hsub hval, beq_self_eq_true]

private theorem ite_guard_false {α : Sort _} {u M V M' V' : BitVec 32} {t e : α}
    (hu : u &&& M = V) (hdisj : ((V &&& M') == (V' &&& M)) = false := by rfl) :
    (if ((u &&& M') == V') = true then t else e) = e :=
  ite_false (guard_false hu hdisj) t e

private theorem ite_guard_eq_false {α : Sort _} {u M V C : BitVec 32} {t e : α}
    (hu : u &&& M = V) (hdisj : ((C &&& M) == V) = false := by rfl) :
    (if (u == C) = true then t else e) = e :=
  ite_false (guard_eq_false hu hdisj) t e

private theorem ite_guard_and_false {α : Sort _} {u M V M' V' : BitVec 32} {b : Bool} {t e : α}
    (hu : u &&& M = V) (hdisj : ((V &&& M') == (V' &&& M)) = false := by rfl) :
    (if (((u &&& M') == V') && b) = true then t else e) = e :=
  ite_false (guard_and_false hu hdisj) t e

private theorem ite_guard_true {α : Sort _} {u M V M' V' : BitVec 32} {t e : α}
    (hu : u &&& M = V)
    (hsub : (M &&& M' == M') = true := by rfl)
    (hval : (V &&& M' == V') = true := by rfl) :
    (if ((u &&& M') == V') = true then t else e) = t :=
  ite_true (guard_true hu (eq_of_beq hsub) (eq_of_beq hval)) t e

/-! ## Private `Arm64.decode` Branch-Entry Lemmas -/

local macro "step_decode_false " hu:ident : tactic =>
  `(tactic|
    first
    | rw [ite_guard_false $hu]
    | rw [ite_guard_eq_false $hu]
    | rw [ite_guard_and_false $hu])

private theorem decode_of_adrHeader {u : BitVec 32}
    (hu : u &&& 0x1f000000#32 = 0x10000000#32) :
    Arm64.decode u =
      let page := u.getLsbD 31
      let imm21 : BitVec 21 := u.extractLsb' 5 19 ++ u.extractLsb' 29 2
      let offset : BitVec 64 :=
        if page then (imm21.signExtend 64) <<< 12 else imm21.signExtend 64
      some (.adr page (Reg.fromZRBits (u.extractLsb' 0 5)) offset) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]

private theorem decode_of_addSubImmHeader {u : BitVec 32}
    (hu : u &&& 0x1f800000#32 = 0x11000000#32) :
    Arm64.decode u =
      let op := AddSubOp.ofBits (u.getLsbD 30) (u.getLsbD 29)
      let rdBits := u.extractLsb' 0 5
      let rd := if op.setsFlags then Reg.fromZRBits rdBits else Reg.fromSPBits rdBits
      some (.addSubImm (RegWidth.ofBool (u.getLsbD 31)) op rd
        (Reg.fromSPBits (u.extractLsb' 5 5)) (u.extractLsb' 10 12) (u.getLsbD 22)) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]

private theorem decode_of_bHeader {u : BitVec 32}
    (hu : u &&& 0x7c000000#32 = 0x14000000#32) :
    Arm64.decode u =
      let offset : BitVec 64 := ((u.extractLsb' 0 26).signExtend 64) <<< 2
      if u.getLsbD 31 then some (.bl offset) else some (.b offset) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]

private theorem decode_of_cbzHeader {u : BitVec 32}
    (hu : u &&& 0x7e000000#32 = 0x34000000#32) :
    Arm64.decode u =
      some (.cbz (RegWidth.ofBool (u.getLsbD 31)) (u.getLsbD 24)
        (Reg.fromZRBits (u.extractLsb' 0 5))
        (((u.extractLsb' 5 19).signExtend 64) <<< 2)) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]

private theorem decode_of_tbzHeader {u : BitVec 32}
    (hu : u &&& 0x7e000000#32 = 0x36000000#32) :
    Arm64.decode u =
      let b5 := u.getLsbD 31
      some (.tbz (if b5 then .W64 else .W32) (u.getLsbD 24)
        (Reg.fromZRBits (u.extractLsb' 0 5))
        ((if b5 then 32 else 0) + (u.extractLsb' 19 5).toNat)
        (((u.extractLsb' 5 14).signExtend 64) <<< 2)) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]

private theorem decode_of_bCondHeader {u : BitVec 32}
    (hu : u &&& 0xff000010#32 = 0x54000000#32) :
    Arm64.decode u =
      some (.bCond (CondCode.ofBits (u.extractLsb' 0 4))
        (((u.extractLsb' 5 19).signExtend 64) <<< 2)) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]

private theorem decode_of_gprLdstUnsignedHeader {u : BitVec 32}
    (hu : u &&& 0x3f000000#32 = 0x39000000#32)
    (hnotPrfm : ¬(((u &&& 0xffc00000#32) == 0xf9800000#32) = true)) :
    Arm64.decode u =
      let sizeBits := (u.extractLsb' 30 2).toNat
      let opc := (u.extractLsb' 22 2).toNat
      let imm12 : BitVec 12 := u.extractLsb' 10 12
      let rn := Reg.fromSPBits (u.extractLsb' 5 5)
      let rt := Reg.fromZRBits (u.extractLsb' 0 5)
      mkLoadStoreInst sizeBits opc rt (.Offset rn ((imm12.zeroExtend 64) <<< sizeBits)) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_false hnotPrfm]
  repeat step_decode_false hu
  rw [ite_guard_true hu]

private theorem decode_of_ldrLitHeader {u : BitVec 32}
    (hu : u &&& 0x3f000000#32 = 0x18000000#32) :
    Arm64.decode u =
      let opc := (u.extractLsb' 30 2).toNat
      let offset : BitVec 64 := ((u.extractLsb' 5 19).signExtend 64) <<< 2
      let rt := Reg.fromZRBits (u.extractLsb' 0 5)
      match opc with
      | 0 => some (.ldrLit .W32 false rt offset)
      | 1 => some (.ldrLit .W64 false rt offset)
      | 2 => some (.ldrLit .W64 true  rt offset)
      | _ => some (.prfmLit (u.extractLsb' 0 5) offset) := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]
  rfl

private theorem decode_of_simdLdstUnsignedHeader {u : BitVec 32}
    (hu : u &&& 0x3f000000#32 = 0x3d000000#32) :
    Arm64.decode u =
      match decodeSimdLoadStoreType (u.extractLsb' 30 2).toNat (u.extractLsb' 22 2).toNat with
      | some (isLoad, sz, scale) =>
        let offset : BitVec 64 := ((u.extractLsb' 10 12).zeroExtend 64) <<< scale
        let addr := AddrMode.Offset (Reg.fromSPBits (u.extractLsb' 5 5)) offset
        if isLoad then some (.ldrSimd sz (u.extractLsb' 0 5) addr)
        else some (.strSimd sz (u.extractLsb' 0 5) addr)
      | none => none := by
  dsimp (config := { iota := false, proj := false }) only [Arm64.decode]
  repeat step_decode_false hu
  rw [ite_guard_true hu]
  rfl

/-! ## 1. `ADRP` and `ADR` Relocations (`adrpWord`, `adrWord`) -/

private def adrPatch (s : Nat) (d : BitVec 64) : BitVec 32 :=
  (((d >>> s).setWidth 32 &&& 0x3#32) <<< 29) |||
  (((d >>> (s + 2)).setWidth 32 &&& 0x7ffff#32) <<< 5)

private theorem adrPatch_and_hdr (s : Nat) (d : BitVec 64) :
    adrPatch s d &&& 0x9f000000#32 = 0#32 := by
  unfold adrPatch
  rw [BitVec.and_or_distrib_right,
      shiftLeft_and_mask_eq_zero _ 0x3#32 0x9f000000#32 29 rfl,
      shiftLeft_and_mask_eq_zero _ 0x7ffff#32 0x9f000000#32 5 rfl,
      BitVec.or_zero]

private theorem adrPatch_rd (w : BitVec 32) (s : Nat) (d : BitVec 64) :
    ((w &&& 0x9f00001f#32) ||| adrPatch s d).extractLsb' 0 5 = w.extractLsb' 0 5 := by
  apply extractLsb'_or_keep rfl
  unfold adrPatch
  rw [extractLsb'_or,
      extractLsb'_shiftLeft_zero_of_le _ 29 0 5 (by decide),
      extractLsb'_shiftLeft_zero_of_le _ 5 0 5 (by decide),
      BitVec.or_zero]

private theorem adrPatch_imm21 (w : BitVec 32) (s : Nat) (d : BitVec 64) :
    let u := (w &&& 0x9f00001f#32) ||| adrPatch s d
    (u.extractLsb' 5 19 ++ u.extractLsb' 29 2 : BitVec 21) = d.extractLsb' s 21 := by
  intro u
  have hlo : u.extractLsb' 29 2 = d.extractLsb' s 2 := by
    dsimp only [u]
    rw [extractLsb'_or_patch rfl]
    unfold adrPatch
    have hp2 : ((((d >>> (s + 2)).setWidth 32 &&& 0x7ffff#32) <<< 5)).extractLsb' 29 2 = 0#2 := by
      rw [extractLsb'_shiftLeft_above _ 5 29 2 (by decide) (by decide),
          extractLsb'_and, show (0x7ffff#32).extractLsb' 24 2 = 0#2 from rfl, BitVec.and_zero]
    rw [extractLsb'_or, hp2, BitVec.or_zero,
        extractLsb'_and_shiftLeft_self (by decide) rfl,
        extractLsb'_ushiftRight_setWidth32 d s 0 2 (by decide), Nat.add_zero]
  have hhi : u.extractLsb' 5 19 = d.extractLsb' (s + 2) 19 := by
    dsimp only [u]
    rw [extractLsb'_or_patch rfl]
    unfold adrPatch
    rw [extractLsb'_or,
        extractLsb'_shiftLeft_zero_of_le _ 29 5 19 (by decide), BitVec.zero_or,
        extractLsb'_and_shiftLeft_self (by decide) rfl,
        extractLsb'_ushiftRight_setWidth32 d (s + 2) 0 19 (by decide), Nat.add_zero]
  rw [hhi, hlo, imm21_concat_eq]

/-- Symbolic decode of a relocated `ADRP` instruction word (`R_AARCH64_ADR_PREL_PG_HI21` /
    `R_AARCH64_ADR_GOT_PAGE` / `R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21`). -/
theorem decode_adrpWord {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0x9f000000#32 = 0x90000000#32)
    (hrange : AdrpInRange pc target) :
    Arm64.decode (adrpWord w pc target) =
      some (.adr true (Reg.fromZRBits (w.extractLsb' 0 5)) (pageOf target - pageOf pc)) := by
  have heq : adrpWord w pc target = (w &&& 0x9f00001f#32) ||| adrPatch 12 (pageOf target - pageOf pc) := rfl
  rw [heq]
  let d := pageOf target - pageOf pc
  let u := (w &&& 0x9f00001f#32) ||| adrPatch 12 d
  have hu9f : u &&& 0x9f000000#32 = 0x90000000#32 :=
    header_of_or_keep hw rfl (adrPatch_and_hdr 12 d)
  have hu1f : u &&& 0x1f000000#32 = 0x10000000#32 := and_submask hu9f rfl rfl
  have hbit31 : u.getLsbD 31 = true := getLsbD_of_header hu9f rfl
  rw [decode_of_adrHeader hu1f]
  dsimp only
  rw [hbit31, adrPatch_rd w 12 d, adrPatch_imm21 w 12 d]
  simp only [↓reduceIte]
  rw [signExtend_extractLsb'_shiftLeft_eq d (by decide) (by decide)
        (pageOf_sub_getLsbD_lt12 pc target) hrange.1 hrange.2]

@[simp]
theorem evalPureInstr?_adrp (pc target : BitVec 64) (rd : Reg) (rb : MachineRegs) :
    evalPureInstr? pc (.adr true rd (pageOf target - pageOf pc)) rb =
      some (pc + 4#64, rb.writeReg64 rd (pageOf target)) := by
  change some (pc + 4#64, rb.writeReg64 rd (pageOf pc + (pageOf target - pageOf pc))) = _
  rw [bv_add_sub_cancel]

theorem decode_adrpWord_eval {w : BitVec 32} {pc target : BitVec 64} (rb : MachineRegs)
    (hw : w &&& 0x9f000000#32 = 0x90000000#32)
    (hrange : AdrpInRange pc target) :
    ∃ inst, Arm64.decode (adrpWord w pc target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (pc + 4#64, rb.writeReg64 (Reg.fromZRBits (w.extractLsb' 0 5)) (pageOf target)) :=
  ⟨_, decode_adrpWord hw hrange, evalPureInstr?_adrp pc target _ rb⟩

/-- Symbolic decode of a relocated `ADR` instruction word (`R_AARCH64_ADR_PREL_LO21`). -/
theorem decode_adrWord {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0x9f000000#32 = 0x10000000#32)
    (hrange : AdrInRange pc target) :
    Arm64.decode (adrWord w pc target) =
      some (.adr false (Reg.fromZRBits (w.extractLsb' 0 5)) (target - pc)) := by
  have heq : adrWord w pc target = (w &&& 0x9f00001f#32) ||| adrPatch 0 (target - pc) := by
    unfold adrWord adrWordOff adrPatch
    rw [BitVec.ushiftRight_zero]
  rw [heq]
  let d := target - pc
  let u := (w &&& 0x9f00001f#32) ||| adrPatch 0 d
  have hu9f : u &&& 0x9f000000#32 = 0x10000000#32 :=
    header_of_or_keep hw rfl (adrPatch_and_hdr 0 d)
  have hu1f : u &&& 0x1f000000#32 = 0x10000000#32 := and_submask hu9f rfl rfl
  have hbit31 : u.getLsbD 31 = false := getLsbD_of_header hu9f rfl
  rw [decode_of_adrHeader hu1f]
  dsimp only
  rw [hbit31, adrPatch_rd w 0 d, adrPatch_imm21 w 0 d]
  simp only [Bool.false_eq_true, ↓reduceIte]
  have hse := signExtend_extractLsb'_shiftLeft_eq d (k := 21) (s := 0)
    (by decide) (by decide) (fun _ hj => by omega) hrange.1 hrange.2
  rw [BitVec.shiftLeft_zero] at hse
  rw [hse]

@[simp]
theorem evalPureInstr?_adr (pc target : BitVec 64) (rd : Reg) (rb : MachineRegs) :
    evalPureInstr? pc (.adr false rd (target - pc)) rb =
      some (pc + 4#64, rb.writeReg64 rd target) := by
  change some (pc + 4#64, rb.writeReg64 rd (pc + (target - pc))) = _
  rw [bv_add_sub_cancel]

theorem decode_adrWord_eval {w : BitVec 32} {pc target : BitVec 64} (rb : MachineRegs)
    (hw : w &&& 0x9f000000#32 = 0x10000000#32)
    (hrange : AdrInRange pc target) :
    ∃ inst, Arm64.decode (adrWord w pc target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (pc + 4#64, rb.writeReg64 (Reg.fromZRBits (w.extractLsb' 0 5)) target) :=
  ⟨_, decode_adrWord hw hrange, evalPureInstr?_adr pc target _ rb⟩

/-! ## 2. `:lo12:` `ADD` and GOT-Relaxed `ldrToAddWord` Relocations -/

private theorem lo12Word_and_hdr {scale : Nat} {w hdr : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = hdr) :
    lo12Word scale w target &&& 0xffc00000#32 = hdr :=
  header_of_or_keep hw rfl (shiftLeft_and_mask_eq_zero _ 0xfff#32 0xffc00000#32 10 rfl)

private theorem lo12Word_extract0_5 (scale : Nat) (w : BitVec 32) (target : BitVec 64) :
    (lo12Word scale w target).extractLsb' 0 5 = w.extractLsb' 0 5 :=
  extractLsb'_or_keep rfl (extractLsb'_shiftLeft_zero_of_le _ 10 0 5 (by decide))

private theorem lo12Word_extract5_5 (scale : Nat) (w : BitVec 32) (target : BitVec 64) :
    (lo12Word scale w target).extractLsb' 5 5 = w.extractLsb' 5 5 :=
  extractLsb'_or_keep rfl (extractLsb'_shiftLeft_zero_of_le _ 10 5 5 (by decide))

private theorem lo12Word_extract10_12 (scale : Nat) (w : BitVec 32) (target : BitVec 64) :
    (lo12Word scale w target).extractLsb' 10 12 = (target &&& 0xfff#64).extractLsb' scale 12 := by
  unfold lo12Word
  rw [extractLsb'_or_patch rfl, extractLsb'_and_shiftLeft_self (by decide) rfl,
      extractLsb'_ushiftRight_setWidth32 _ scale 0 12 (by decide), Nat.add_zero]

/-- Symbolic decode of a 64-bit unshifted `ADD Xd, Xn, #:lo12:target` instruction word
    (`R_AARCH64_ADD_ABS_LO12_NC`). -/
theorem decode_addLo12Word {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x91000000#32) :
    Arm64.decode (lo12Word 0 w target) =
      some (.addSubImm .W64 .ADD
        (Reg.fromSPBits (w.extractLsb' 0 5))
        (Reg.fromSPBits (w.extractLsb' 5 5))
        (target.extractLsb' 0 12) false) := by
  let u := lo12Word 0 w target
  have huf : u &&& 0xffc00000#32 = 0x91000000#32 := lo12Word_and_hdr hw
  have hu1f8 : u &&& 0x1f800000#32 = 0x11000000#32 := and_submask huf rfl rfl
  have hb31 : u.getLsbD 31 = true := getLsbD_of_header huf rfl
  have hb30 : u.getLsbD 30 = false := getLsbD_of_header huf rfl
  have hb29 : u.getLsbD 29 = false := getLsbD_of_header huf rfl
  have hb22 : u.getLsbD 22 = false := getLsbD_of_header huf rfl
  have himm : (target &&& 0xfff#64).extractLsb' 0 12 = target.extractLsb' 0 12 := by
    rw [extractLsb'_and, show (0xfff#64).extractLsb' 0 12 = BitVec.allOnes 12 from rfl,
        BitVec.and_allOnes]
  rw [decode_of_addSubImmHeader hu1f8]
  dsimp only
  rw [hb31, hb30, hb29, hb22,
      lo12Word_extract0_5 0 w target, lo12Word_extract5_5 0 w target,
      lo12Word_extract10_12 0 w target, himm]
  rfl

@[simp]
theorem evalPureInstr?_addLo12 (pc target : BitVec 64) (rd rn : Reg) (rb : MachineRegs) :
    evalPureInstr? pc (.addSubImm .W64 .ADD rd rn (target.extractLsb' 0 12) false) rb =
      some (pc + 4#64, rb.writeReg64 rd (rb.readReg64 rn + (target &&& 0xfff#64))) := by
  change some (pc + 4#64, rb.writeReg64 rd (rb.readReg64 rn + (target.extractLsb' 0 12).zeroExtend 64)) = _
  rw [lo12_zeroExtend_extractLsb']

theorem decode_addLo12Word_eval {w : BitVec 32} {pc target : BitVec 64} (rb : MachineRegs)
    (hw : w &&& 0xffc00000#32 = 0x91000000#32) :
    ∃ inst, Arm64.decode (lo12Word 0 w target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (pc + 4#64, rb.writeReg64 (Reg.fromSPBits (w.extractLsb' 0 5))
          (rb.readReg64 (Reg.fromSPBits (w.extractLsb' 5 5)) + (target &&& 0xfff#64))) :=
  ⟨_, decode_addLo12Word hw, evalPureInstr?_addLo12 pc target _ _ rb⟩

/-- Symbolic decode of a GOT-relaxed `ldrToAddWord` (`LDR Xd, [Xn, :got_lo12:sym]` relaxed to
    `ADD Xd, Xn, #:lo12:target`). -/
theorem decode_ldrToAddLo12Word (w : BitVec 32) (target : BitVec 64) :
    Arm64.decode (lo12Word 0 (ldrToAddWord w) target) =
      some (.addSubImm .W64 .ADD
        (Reg.fromSPBits (w.extractLsb' 0 5))
        (Reg.fromSPBits (w.extractLsb' 5 5))
        (target.extractLsb' 0 12) false) := by
  have hw : ldrToAddWord w &&& 0xffc00000#32 = 0x91000000#32 := by
    unfold ldrToAddWord
    rw [BitVec.and_or_distrib_right, BitVec.and_assoc,
        show (0x3ff#32 &&& 0xffc00000#32) = 0#32 from rfl, BitVec.and_zero, BitVec.or_zero]
    rfl
  have hr0 : (ldrToAddWord w).extractLsb' 0 5 = w.extractLsb' 0 5 := by
    unfold ldrToAddWord
    rw [extractLsb'_or, extractLsb'_and,
        show (0x91000000#32).extractLsb' 0 5 = 0#5 from rfl,
        show (0x3ff#32).extractLsb' 0 5 = BitVec.allOnes 5 from rfl,
        BitVec.and_allOnes, BitVec.zero_or]
  have hr5 : (ldrToAddWord w).extractLsb' 5 5 = w.extractLsb' 5 5 := by
    unfold ldrToAddWord
    rw [extractLsb'_or, extractLsb'_and,
        show (0x91000000#32).extractLsb' 5 5 = 0#5 from rfl,
        show (0x3ff#32).extractLsb' 5 5 = BitVec.allOnes 5 from rfl,
        BitVec.and_allOnes, BitVec.zero_or]
  rw [decode_addLo12Word hw, hr0, hr5]

/-! ## 3. Unconditional Branch Relocations (`B` and `BL` via `branchWord`) -/

private theorem branchWord_decode_core {w hdr : BitVec 32} {pc dest : BitVec 64}
    (hw : w &&& 0xfc000000#32 = hdr)
    (h14 : (hdr &&& 0x7c000000#32) = 0x14000000#32)
    (hrange : BranchInRange pc dest) :
    Arm64.decode (branchWord w pc dest) =
      if hdr.getLsbD 31 then some (.bl (dest - pc)) else some (.b (dest - pc)) := by
  let u := branchWord w pc dest
  have hp : (((dest - pc) >>> 2).setWidth 32 &&& 0x03ffffff#32) &&& 0xfc000000#32 = 0#32 := by
    rw [BitVec.and_assoc, show (0x03ffffff#32 &&& 0xfc000000#32) = 0#32 from rfl, BitVec.and_zero]
  have huf : u &&& 0xfc000000#32 = hdr := header_of_or_keep hw rfl hp
  have hu7c : u &&& 0x7c000000#32 = 0x14000000#32 := and_submask huf rfl h14
  have hb31 : u.getLsbD 31 = hdr.getLsbD 31 := getLsbD_of_header huf rfl
  have himm : u.extractLsb' 0 26 = (dest - pc).extractLsb' 2 26 := by
    dsimp only [u]; unfold branchWord
    rw [extractLsb'_or_patch rfl, extractLsb'_and,
        show (0x03ffffff#32).extractLsb' 0 26 = BitVec.allOnes 26 from rfl,
        BitVec.and_allOnes, extractLsb'_ushiftRight_setWidth32 _ 2 0 26 (by decide), Nat.add_zero]
  rw [decode_of_bHeader hu7c]
  dsimp only
  rw [hb31, himm,
      signExtend_extractLsb'_shiftLeft_eq (dest - pc) (by decide) (by decide)
        (align_mod4_getLsbD (dest - pc) hrange.1) hrange.2.1 hrange.2.2]

/-- Symbolic decode of a relocated `B` instruction word (`R_AARCH64_JUMP26`). -/
theorem decode_branchWord_b {w : BitVec 32} {pc dest : BitVec 64}
    (hw : w &&& 0xfc000000#32 = 0x14000000#32)
    (hrange : BranchInRange pc dest) :
    Arm64.decode (branchWord w pc dest) = some (.b (dest - pc)) :=
  branchWord_decode_core hw rfl hrange

@[simp]
theorem evalPureInstr?_branch_b (pc dest : BitVec 64) (rb : MachineRegs) :
    evalPureInstr? pc (.b (dest - pc)) rb = some (dest, rb) := by
  change some (pc + (dest - pc), rb) = _
  rw [bv_add_sub_cancel]

theorem decode_branchWord_b_eval {w : BitVec 32} {pc dest : BitVec 64} (rb : MachineRegs)
    (hw : w &&& 0xfc000000#32 = 0x14000000#32)
    (hrange : BranchInRange pc dest) :
    ∃ inst, Arm64.decode (branchWord w pc dest) = some inst ∧
      evalPureInstr? pc inst rb = some (dest, rb) :=
  ⟨_, decode_branchWord_b hw hrange, evalPureInstr?_branch_b pc dest rb⟩

/-- Symbolic decode of a relocated `BL` instruction word (`R_AARCH64_CALL26`). -/
theorem decode_branchWord_bl {w : BitVec 32} {pc dest : BitVec 64}
    (hw : w &&& 0xfc000000#32 = 0x94000000#32)
    (hrange : BranchInRange pc dest) :
    Arm64.decode (branchWord w pc dest) = some (.bl (dest - pc)) :=
  branchWord_decode_core hw rfl hrange

@[simp]
theorem evalPureInstr?_branch_bl (pc dest : BitVec 64) (rb : MachineRegs) :
    evalPureInstr? pc (.bl (dest - pc)) rb = some (dest, { rb with x30 := pc + 4#64 }) := by
  change some (pc + (dest - pc), { rb with x30 := pc + 4#64 }) = _
  rw [bv_add_sub_cancel]

theorem decode_branchWord_bl_eval {w : BitVec 32} {pc dest : BitVec 64} (rb : MachineRegs)
    (hw : w &&& 0xfc000000#32 = 0x94000000#32)
    (hrange : BranchInRange pc dest) :
    ∃ inst, Arm64.decode (branchWord w pc dest) = some inst ∧
      evalPureInstr? pc inst rb = some (dest, { rb with x30 := pc + 4#64 }) :=
  ⟨_, decode_branchWord_bl hw hrange, evalPureInstr?_branch_bl pc dest rb⟩

/-! ## 4. Scaled `:lo12:` Unsigned Load/Store Relocations (`lo12Word`) -/

/-- General symbolic decode of any GPR unsigned-offset `:lo12:` load/store instruction word
    (`R_AARCH64_LDST{8,16,32,64}_ABS_LO12_NC`, `R_AARCH64_LD64_GOT_LO12_NC`,
    `R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC`), showing the scaled byte offset equals
    `target &&& 0xfff#64` (`= Arm64.Obj.lo12Of target`). -/
theorem decode_ldstLo12Word {w hdr : BitVec 32} {target : BitVec 64} {scale opc : Nat}
    (hw : w &&& 0xffc00000#32 = hdr)
    (hal : scale = 0 ∨ Lo12Aligned scale target)
    (hscale : (hdr.extractLsb' 30 2).toNat = scale := by rfl)
    (hopc : (hdr.extractLsb' 22 2).toNat = opc := by rfl)
    (h39 : hdr &&& 0x3f000000#32 = 0x39000000#32 := by rfl)
    (hnotPrfm : (hdr == 0xf9800000#32) = false := by rfl) :
    Arm64.decode (lo12Word scale w target) =
      mkLoadStoreInst scale opc
        (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64)) := by
  let u := lo12Word scale w target
  have huf : u &&& 0xffc00000#32 = hdr := lo12Word_and_hdr hw
  have hu39 : u &&& 0x3f000000#32 = 0x39000000#32 := and_submask huf rfl h39
  have huNotPrfm : ¬(((u &&& 0xffc00000#32) == 0xf9800000#32) = true) := by
    rw [huf, hnotPrfm]; decide
  have husize : (u.extractLsb' 30 2).toNat = scale := by
    rw [extractLsb'_of_header huf rfl, hscale]
  have huopc : (u.extractLsb' 22 2).toNat = opc := by
    rw [extractLsb'_of_header huf rfl, hopc]
  have hscale4 : scale ≤ 4 := by
    have hlt4 : (hdr.extractLsb' 30 2).toNat < 4 := (hdr.extractLsb' 30 2).isLt
    omega
  rw [decode_of_gprLdstUnsignedHeader hu39 huNotPrfm]
  dsimp only
  rw [husize, huopc,
      lo12Word_extract0_5 scale w target, lo12Word_extract5_5 scale w target,
      lo12Word_extract10_12 scale w target, lo12_scaled_roundtrip hscale4 hal]

theorem decode_ldstLo12Word_ldr64 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xf9400000#32) (hal : Lo12Aligned 3 target) :
    Arm64.decode (lo12Word 3 w target) =
      some (.ldr .W64 .X64 false (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_str64 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xf9000000#32) (hal : Lo12Aligned 3 target) :
    Arm64.decode (lo12Word 3 w target) =
      some (.str .X64 (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldr32 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xb9400000#32) (hal : Lo12Aligned 2 target) :
    Arm64.decode (lo12Word 2 w target) =
      some (.ldr .W32 .W32 false (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_str32 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xb9000000#32) (hal : Lo12Aligned 2 target) :
    Arm64.decode (lo12Word 2 w target) =
      some (.str .W32 (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrsw {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xb9800000#32) (hal : Lo12Aligned 2 target) :
    Arm64.decode (lo12Word 2 w target) =
      some (.ldr .W64 .W32 true (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrh {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x79400000#32) (hal : Lo12Aligned 1 target) :
    Arm64.decode (lo12Word 1 w target) =
      some (.ldr .W32 .H16 false (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_strh {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x79000000#32) (hal : Lo12Aligned 1 target) :
    Arm64.decode (lo12Word 1 w target) =
      some (.str .H16 (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrsh64 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x79800000#32) (hal : Lo12Aligned 1 target) :
    Arm64.decode (lo12Word 1 w target) =
      some (.ldr .W64 .H16 true (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrsh32 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x79c00000#32) (hal : Lo12Aligned 1 target) :
    Arm64.decode (lo12Word 1 w target) =
      some (.ldr .W32 .H16 true (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrb {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x39400000#32) :
    Arm64.decode (lo12Word 0 w target) =
      some (.ldr .W32 .B8 false (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inl rfl)]; rfl

theorem decode_ldstLo12Word_strb {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x39000000#32) :
    Arm64.decode (lo12Word 0 w target) =
      some (.str .B8 (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inl rfl)]; rfl

theorem decode_ldstLo12Word_ldrsb64 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x39800000#32) :
    Arm64.decode (lo12Word 0 w target) =
      some (.ldr .W64 .B8 true (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inl rfl)]; rfl

theorem decode_ldstLo12Word_ldrsb32 {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x39c00000#32) :
    Arm64.decode (lo12Word 0 w target) =
      some (.ldr .W32 .B8 true (Reg.fromZRBits (w.extractLsb' 0 5))
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_ldstLo12Word hw (.inl rfl)]; rfl

/-- General symbolic decode of any SIMD/FP unsigned-offset `:lo12:` load/store instruction word
    (`R_AARCH64_LDST{8,16,32,64,128}_ABS_LO12_NC`), showing the scaled byte offset equals
    `target &&& 0xfff#64` (`= Arm64.Obj.lo12Of target`). -/
theorem decode_simdLdstLo12Word {w hdr : BitVec 32} {target : BitVec 64}
    {isLoad : Bool} {sz : SimdMemSize} {scale : Nat}
    (hw : w &&& 0xffc00000#32 = hdr)
    (hal : scale = 0 ∨ Lo12Aligned scale target)
    (h3d : hdr &&& 0x3f000000#32 = 0x3d000000#32 := by rfl)
    (htype : decodeSimdLoadStoreType (hdr.extractLsb' 30 2).toNat (hdr.extractLsb' 22 2).toNat =
      some (isLoad, sz, scale) := by rfl) :
    Arm64.decode (lo12Word scale w target) =
      let addr := AddrMode.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64)
      if isLoad then some (.ldrSimd sz (w.extractLsb' 0 5) addr)
      else some (.strSimd sz (w.extractLsb' 0 5) addr) := by
  let u := lo12Word scale w target
  have huf : u &&& 0xffc00000#32 = hdr := lo12Word_and_hdr hw
  have hu3d : u &&& 0x3f000000#32 = 0x3d000000#32 := and_submask huf rfl h3d
  have hsize : (u.extractLsb' 30 2).toNat = (hdr.extractLsb' 30 2).toNat := by
    rw [extractLsb'_of_header huf rfl]
  have hopc : (u.extractLsb' 22 2).toNat = (hdr.extractLsb' 22 2).toNat := by
    rw [extractLsb'_of_header huf rfl]
  have hscale4 : scale ≤ 4 := by
    revert htype
    match (hdr.extractLsb' 30 2).toNat, (hdr.extractLsb' 22 2).toNat with
    | 0, 0 | 0, 1 | 0, 2 | 0, 3 | 1, 0 | 1, 1 | 2, 0 | 2, 1 | 3, 0 | 3, 1 =>
      simp [decodeSimdLoadStoreType]; omega
    | 0, _ + 4 | 1, _ + 2 | 2, _ + 2 | 3, _ + 2 | _ + 4, _ =>
      simp [decodeSimdLoadStoreType]
  rw [decode_of_simdLdstUnsignedHeader hu3d, hsize, hopc, htype]
  dsimp only
  rw [lo12Word_extract0_5 scale w target, lo12Word_extract5_5 scale w target,
      lo12Word_extract10_12 scale w target, lo12_scaled_roundtrip hscale4 hal]

theorem decode_ldstLo12Word_ldrQ {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x3dc00000#32) (hal : Lo12Aligned 4 target) :
    Arm64.decode (lo12Word 4 w target) =
      some (.ldrSimd .Q128 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_strQ {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x3d800000#32) (hal : Lo12Aligned 4 target) :
    Arm64.decode (lo12Word 4 w target) =
      some (.strSimd .Q128 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrD {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xfd400000#32) (hal : Lo12Aligned 3 target) :
    Arm64.decode (lo12Word 3 w target) =
      some (.ldrSimd .D64 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_strD {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xfd000000#32) (hal : Lo12Aligned 3 target) :
    Arm64.decode (lo12Word 3 w target) =
      some (.strSimd .D64 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrS {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xbd400000#32) (hal : Lo12Aligned 2 target) :
    Arm64.decode (lo12Word 2 w target) =
      some (.ldrSimd .S32 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_strS {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0xbd000000#32) (hal : Lo12Aligned 2 target) :
    Arm64.decode (lo12Word 2 w target) =
      some (.strSimd .S32 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrHSimd {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x7d400000#32) (hal : Lo12Aligned 1 target) :
    Arm64.decode (lo12Word 1 w target) =
      some (.ldrSimd .H16 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_strHSimd {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x7d000000#32) (hal : Lo12Aligned 1 target) :
    Arm64.decode (lo12Word 1 w target) =
      some (.strSimd .H16 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inr hal)]; rfl

theorem decode_ldstLo12Word_ldrBSimd {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x3d400000#32) :
    Arm64.decode (lo12Word 0 w target) =
      some (.ldrSimd .B8 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inl rfl)]; rfl

theorem decode_ldstLo12Word_strBSimd {w : BitVec 32} {target : BitVec 64}
    (hw : w &&& 0xffc00000#32 = 0x3d000000#32) :
    Arm64.decode (lo12Word 0 w target) =
      some (.strSimd .B8 (w.extractLsb' 0 5)
        (.Offset (Reg.fromSPBits (w.extractLsb' 5 5)) (target &&& 0xfff#64))) := by
  rw [decode_simdLdstLo12Word hw (.inl rfl)]; rfl

/-! ## 5. 19-Bit PC-Relative Relocations (`B.cond`, `CBZ`/`CBNZ`, `LDR` Literal via `imm19Word`) -/

private theorem imm19Word_and_hdr {w M V : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& M = V)
    (hkeep : (0xff00001f#32 &&& M == M) = true := by rfl) :
    imm19Word w pc target &&& M = V := by
  have hp : ((((target - pc) >>> 2).setWidth 32 &&& 0x7ffff#32) <<< 5) &&& M = 0#32 := by
    have hp0 : ((((target - pc) >>> 2).setWidth 32 &&& 0x7ffff#32) <<< 5) &&& 0xff00001f#32 = 0#32 :=
      shiftLeft_and_mask_eq_zero _ 0x7ffff#32 0xff00001f#32 5 rfl
    rw [← eq_of_beq hkeep, ← BitVec.and_assoc, hp0, BitVec.zero_and]
  exact header_of_or_keep hw (eq_of_beq hkeep) hp

private theorem imm19Word_offset {w : BitVec 32} {pc target : BitVec 64}
    (hrange : Imm19InRange pc target) :
    ((((imm19Word w pc target).extractLsb' 5 19).signExtend 64) <<< 2) = target - pc := by
  have himm : (imm19Word w pc target).extractLsb' 5 19 = (target - pc).extractLsb' 2 19 := by
    unfold imm19Word imm19WordOff
    rw [extractLsb'_or_patch rfl, extractLsb'_and_shiftLeft_self (by decide) rfl,
        extractLsb'_ushiftRight_setWidth32 _ 2 0 19 (by decide), Nat.add_zero]
  rw [himm]
  exact signExtend_extractLsb'_shiftLeft_eq (target - pc) (by decide) (by decide)
    (align_mod4_getLsbD (target - pc) hrange.1) hrange.2.1 hrange.2.2

private theorem imm19Word_getLsbD31 (w : BitVec 32) (pc target : BitVec 64) :
    (imm19Word w pc target).getLsbD 31 = w.getLsbD 31 :=
  getLsbD_or_keep rfl (getLsbD_and_shiftLeft_false _ 0x7ffff#32 5 31 rfl)

private theorem imm19Word_getLsbD24 (w : BitVec 32) (pc target : BitVec 64) :
    (imm19Word w pc target).getLsbD 24 = w.getLsbD 24 :=
  getLsbD_or_keep rfl (getLsbD_and_shiftLeft_false _ 0x7ffff#32 5 24 rfl)

private theorem imm19Word_extract0_5 (w : BitVec 32) (pc target : BitVec 64) :
    (imm19Word w pc target).extractLsb' 0 5 = w.extractLsb' 0 5 :=
  extractLsb'_or_keep rfl (extractLsb'_shiftLeft_zero_of_le _ 5 0 5 (by decide))

private theorem imm19Word_extract0_4 (w : BitVec 32) (pc target : BitVec 64) :
    (imm19Word w pc target).extractLsb' 0 4 = w.extractLsb' 0 4 :=
  extractLsb'_or_keep rfl (extractLsb'_shiftLeft_zero_of_le _ 5 0 4 (by decide))

/-- Symbolic decode of a relocated conditional branch `B.cond` (`R_AARCH64_CONDBR19`). -/
theorem decode_imm19Word_bCond {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0xff000010#32 = 0x54000000#32)
    (hrange : Imm19InRange pc target) :
    Arm64.decode (imm19Word w pc target) =
      some (.bCond (CondCode.ofBits (w.extractLsb' 0 4)) (target - pc)) := by
  rw [decode_of_bCondHeader (imm19Word_and_hdr hw),
      imm19Word_extract0_4 w pc target, imm19Word_offset hrange]

@[simp]
theorem evalPureInstr?_bCond (pc target : BitVec 64) (cond : CondCode) (rb : MachineRegs) :
    evalPureInstr? pc (.bCond cond (target - pc)) rb =
      some (if ConditionHolds cond rb.pstate then target else pc + 4#64, rb) := by
  change some (if ConditionHolds cond rb.pstate then pc + (target - pc) else pc + 4#64, rb) = _
  rw [bv_add_sub_cancel]

theorem decode_imm19Word_bCond_eval {w : BitVec 32} {pc target : BitVec 64} (rb : MachineRegs)
    (hw : w &&& 0xff000010#32 = 0x54000000#32)
    (hrange : Imm19InRange pc target) :
    ∃ inst, Arm64.decode (imm19Word w pc target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (if ConditionHolds (CondCode.ofBits (w.extractLsb' 0 4)) rb.pstate
              then target else pc + 4#64, rb) :=
  ⟨_, decode_imm19Word_bCond hw hrange, evalPureInstr?_bCond pc target _ rb⟩

/-- Symbolic decode of a relocated `CBZ`/`CBNZ` (`W32` or `W64`) instruction word
    (`R_AARCH64_CONDBR19`). -/
theorem decode_imm19Word_cbz {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0x7e000000#32 = 0x34000000#32)
    (hrange : Imm19InRange pc target) :
    Arm64.decode (imm19Word w pc target) =
      some (.cbz (RegWidth.ofBool (w.getLsbD 31)) (w.getLsbD 24)
        (Reg.fromZRBits (w.extractLsb' 0 5)) (target - pc)) := by
  rw [decode_of_cbzHeader (imm19Word_and_hdr hw),
      imm19Word_getLsbD31 w pc target, imm19Word_getLsbD24 w pc target,
      imm19Word_extract0_5 w pc target, imm19Word_offset hrange]

theorem decode_imm19Word_cbz64 {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0xff000000#32 = 0xb4000000#32) (hrange : Imm19InRange pc target) :
    Arm64.decode (imm19Word w pc target) =
      some (.cbz .W64 false (Reg.fromZRBits (w.extractLsb' 0 5)) (target - pc)) := by
  rw [decode_imm19Word_cbz (and_submask hw rfl rfl) hrange,
      getLsbD_of_header hw (i := 31) rfl, getLsbD_of_header hw (i := 24) rfl]; rfl

theorem decode_imm19Word_cbnz64 {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0xff000000#32 = 0xb5000000#32) (hrange : Imm19InRange pc target) :
    Arm64.decode (imm19Word w pc target) =
      some (.cbz .W64 true (Reg.fromZRBits (w.extractLsb' 0 5)) (target - pc)) := by
  rw [decode_imm19Word_cbz (and_submask hw rfl rfl) hrange,
      getLsbD_of_header hw (i := 31) rfl, getLsbD_of_header hw (i := 24) rfl]; rfl

theorem decode_imm19Word_cbz32 {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0xff000000#32 = 0x34000000#32) (hrange : Imm19InRange pc target) :
    Arm64.decode (imm19Word w pc target) =
      some (.cbz .W32 false (Reg.fromZRBits (w.extractLsb' 0 5)) (target - pc)) := by
  rw [decode_imm19Word_cbz (and_submask hw rfl rfl) hrange,
      getLsbD_of_header hw (i := 31) rfl, getLsbD_of_header hw (i := 24) rfl]; rfl

theorem decode_imm19Word_cbnz32 {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0xff000000#32 = 0x35000000#32) (hrange : Imm19InRange pc target) :
    Arm64.decode (imm19Word w pc target) =
      some (.cbz .W32 true (Reg.fromZRBits (w.extractLsb' 0 5)) (target - pc)) := by
  rw [decode_imm19Word_cbz (and_submask hw rfl rfl) hrange,
      getLsbD_of_header hw (i := 31) rfl, getLsbD_of_header hw (i := 24) rfl]; rfl

@[simp]
theorem evalPureInstr?_cbz (pc target : BitVec 64) (rw_ : RegWidth) (isNonZero : Bool)
    (rt : Reg) (rb : MachineRegs) :
    evalPureInstr? pc (.cbz rw_ isNonZero rt (target - pc)) rb =
      let val := rb.readReg rw_ rt
      let cond := if isNonZero then (val == 0#64) != true else val == 0#64
      some (if cond then target else pc + 4#64, rb) := by
  change (let val := rb.readReg rw_ rt
          let cond := if isNonZero then (val == 0#64) != true else val == 0#64
          some (if cond then pc + (target - pc) else pc + 4#64, rb)) = _
  rw [bv_add_sub_cancel]

/-- Symbolic decode of a relocated PC-relative `LDR` literal (`R_AARCH64_LD_PREL_LO19`). -/
theorem decode_imm19Word_ldrLit {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0x3f000000#32 = 0x18000000#32)
    (hrange : Imm19InRange pc target) :
    Arm64.decode (imm19Word w pc target) =
      let rt := Reg.fromZRBits (w.extractLsb' 0 5)
      match (w.extractLsb' 30 2).toNat with
      | 0 => some (.ldrLit .W32 false rt (target - pc))
      | 1 => some (.ldrLit .W64 false rt (target - pc))
      | 2 => some (.ldrLit .W64 true  rt (target - pc))
      | _ => some (.prfmLit (w.extractLsb' 0 5) (target - pc)) := by
  have hopc : (imm19Word w pc target).extractLsb' 30 2 = w.extractLsb' 30 2 := by
    apply extractLsb'_or_keep rfl
    rw [extractLsb'_shiftLeft_above _ 5 30 2 (by decide) (by decide), extractLsb'_and,
        show (0x7ffff#32).extractLsb' 25 2 = 0#2 from rfl, BitVec.and_zero]
  rw [decode_of_ldrLitHeader (imm19Word_and_hdr hw)]
  dsimp only
  rw [hopc, imm19Word_extract0_5 w pc target, imm19Word_offset hrange]
  rfl

/-! ## 6. 14-Bit Test-and-Branch Relocations (`TBZ` and `TBNZ` via `tstbr14Word`) -/

/-- Symbolic decode of a relocated `TBZ`/`TBNZ` instruction word (`R_AARCH64_TSTBR14`). -/
theorem decode_tstbr14Word {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0x7e000000#32 = 0x36000000#32)
    (hrange : TstBr14InRange pc target) :
    Arm64.decode (tstbr14Word w pc target) =
      let b5 := w.getLsbD 31
      some (.tbz (if b5 then .W64 else .W32) (w.getLsbD 24)
        (Reg.fromZRBits (w.extractLsb' 0 5))
        ((if b5 then 32 else 0) + (w.extractLsb' 19 5).toNat)
        (target - pc)) := by
  let u := tstbr14Word w pc target
  have hp : ((((target - pc) >>> 2).setWidth 32 &&& 0x3fff#32) <<< 5) &&& 0x7e000000#32 = 0#32 :=
    shiftLeft_and_mask_eq_zero _ 0x3fff#32 0x7e000000#32 5 rfl
  have hu7e : u &&& 0x7e000000#32 = 0x36000000#32 := header_of_or_keep hw rfl hp
  have hb31 : u.getLsbD 31 = w.getLsbD 31 :=
    getLsbD_or_keep rfl (getLsbD_and_shiftLeft_false _ 0x3fff#32 5 31 rfl)
  have hb24 : u.getLsbD 24 = w.getLsbD 24 :=
    getLsbD_or_keep rfl (getLsbD_and_shiftLeft_false _ 0x3fff#32 5 24 rfl)
  have hb40 : u.extractLsb' 19 5 = w.extractLsb' 19 5 := by
    apply extractLsb'_or_keep rfl
    rw [extractLsb'_shiftLeft_above _ 5 19 5 (by decide) (by decide), extractLsb'_and,
        show (0x3fff#32).extractLsb' 14 5 = 0#5 from rfl, BitVec.and_zero]
  have hrt : u.extractLsb' 0 5 = w.extractLsb' 0 5 :=
    extractLsb'_or_keep rfl (extractLsb'_shiftLeft_zero_of_le _ 5 0 5 (by decide))
  have himm : u.extractLsb' 5 14 = (target - pc).extractLsb' 2 14 := by
    dsimp only [u]; unfold tstbr14Word tstbr14WordOff
    rw [extractLsb'_or_patch rfl, extractLsb'_and_shiftLeft_self (by decide) rfl,
        extractLsb'_ushiftRight_setWidth32 _ 2 0 14 (by decide), Nat.add_zero]
  rw [decode_of_tbzHeader hu7e]
  dsimp only
  rw [hb31, hb24, hb40, hrt, himm,
      signExtend_extractLsb'_shiftLeft_eq (target - pc) (by decide) (by decide)
        (align_mod4_getLsbD (target - pc) hrange.1) hrange.2.1 hrange.2.2]

@[simp]
theorem evalPureInstr?_tbz (pc target : BitVec 64) (rw_ : RegWidth) (isNonZero : Bool)
    (rt : Reg) (bitPos : Nat) (rb : MachineRegs) :
    evalPureInstr? pc (.tbz rw_ isNonZero rt bitPos (target - pc)) rb =
      some (if (rb.readReg64 rt).getLsbD bitPos == isNonZero then target else pc + 4#64, rb) := by
  change some (if (rb.readReg64 rt).getLsbD bitPos == isNonZero
               then pc + (target - pc) else pc + 4#64, rb) = _
  rw [bv_add_sub_cancel]

theorem decode_tstbr14Word_eval {w : BitVec 32} {pc target : BitVec 64} (rb : MachineRegs)
    (hw : w &&& 0x7e000000#32 = 0x36000000#32)
    (hrange : TstBr14InRange pc target) :
    ∃ inst, Arm64.decode (tstbr14Word w pc target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (if (rb.readReg64 (Reg.fromZRBits (w.extractLsb' 0 5))).getLsbD
                  ((if w.getLsbD 31 then 32 else 0) + (w.extractLsb' 19 5).toNat) ==
                 w.getLsbD 24
              then target else pc + 4#64, rb) :=
  ⟨_, decode_tstbr14Word hw hrange, evalPureInstr?_tbz pc target _ _ _ _ rb⟩

theorem decode_tstbr14Word_tbz {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0x7f000000#32 = 0x36000000#32)
    (hrange : TstBr14InRange pc target) :
    Arm64.decode (tstbr14Word w pc target) =
      let b5 := w.getLsbD 31
      some (.tbz (if b5 then .W64 else .W32) false
        (Reg.fromZRBits (w.extractLsb' 0 5))
        ((if b5 then 32 else 0) + (w.extractLsb' 19 5).toNat)
        (target - pc)) := by
  rw [decode_tstbr14Word (and_submask hw rfl rfl) hrange,
      getLsbD_of_header hw (i := 24) rfl]; rfl

theorem decode_tstbr14Word_tbnz {w : BitVec 32} {pc target : BitVec 64}
    (hw : w &&& 0x7f000000#32 = 0x37000000#32)
    (hrange : TstBr14InRange pc target) :
    Arm64.decode (tstbr14Word w pc target) =
      let b5 := w.getLsbD 31
      some (.tbz (if b5 then .W64 else .W32) true
        (Reg.fromZRBits (w.extractLsb' 0 5))
        ((if b5 then 32 else 0) + (w.extractLsb' 19 5).toNat)
        (target - pc)) := by
  rw [decode_tstbr14Word (and_submask hw rfl rfl) hrange,
      getLsbD_of_header hw (i := 24) rfl]; rfl

/-! ## 7. `TLSDESC` -> Local-Exec Relaxation Words (`nopWord`, `tlsdescAdrPage21Word`, `tlsdescLd64Lo12Word`) -/

private theorem decode_of_moveWideHeader {u : BitVec 32}
    (hu : u &&& 0x1f800000#32 = 0x12800000#32) :
    Arm64.decode u =
      let sf := u.getLsbD 31
      let width := RegWidth.ofBool sf
      let opc := (u.extractLsb' 29 2).toNat
      let hwBits := (u.extractLsb' 21 2).toNat
      let imm16 : BitVec 16 := u.extractLsb' 5 16
      let rd := Reg.fromZRBits (u.extractLsb' 0 5)
      if !sf && hwBits >= 2 then
        none
      else
        let hw := hwBits * 16
        match opc with
        | 0 => some (.moveWide width .MOVN rd imm16 hw)
        | 2 => some (.moveWide width .MOVZ rd imm16 hw)
        | 3 => some (.moveWide width .MOVK rd imm16 hw)
        | _ => none := by
  unfold Arm64.decode
  repeat step_decode_false hu
  rw [ite_guard_true hu]; rfl

@[simp]
theorem decode_nopWord : Arm64.decode ObjLink.nopWord = some .nop := rfl

@[simp]
theorem evalPureInstr?_nop (pc : BitVec 64) (rb : MachineRegs) :
    evalPureInstr? pc .nop rb = some (pc + 4#64, rb) := rfl

theorem decode_nopWord_eval (pc : BitVec 64) (rb : MachineRegs) :
    ∃ inst, Arm64.decode ObjLink.nopWord = some inst ∧
      evalPureInstr? pc inst rb = some (pc + 4#64, rb) :=
  ⟨.nop, rfl, rfl⟩

private theorem tlsdescAdrPage21Word_and_hdr (target : BitVec 64) :
    ObjLink.tlsdescAdrPage21Word target &&& 0xffe0001f#32 = 0xd2a00000#32 := by
  unfold ObjLink.tlsdescAdrPage21Word
  rw [BitVec.and_or_distrib_right,
      shiftLeft_and_mask_eq_zero _ 0xffff#32 0xffe0001f#32 5 rfl]
  rfl

private theorem tlsdescAdrPage21Word_extract5_16 (target : BitVec 64) :
    (ObjLink.tlsdescAdrPage21Word target).extractLsb' 5 16 = target.extractLsb' 16 16 := by
  unfold ObjLink.tlsdescAdrPage21Word
  rw [extractLsb'_or]
  have h0 : (0xd2a00000#32).extractLsb' 5 16 = 0#16 := rfl
  rw [h0, BitVec.zero_or, extractLsb'_and_shiftLeft_self (by decide) rfl,
      extractLsb'_ushiftRight_setWidth32 target 16 0 16 (by decide)]

/-- Symbolic decode of a `TLSDESC -> LE` `R_AARCH64_TLSDESC_ADR_PAGE21` relaxed word
    (`MOVZ X0, #:tprel_g1:target, LSL #16`). -/
theorem decode_tlsdescAdrPage21Word (target : BitVec 64) :
    Arm64.decode (ObjLink.tlsdescAdrPage21Word target) =
      some (.moveWide .W64 .MOVZ .x0 (target.extractLsb' 16 16) 16) := by
  have hu := tlsdescAdrPage21Word_and_hdr target
  rw [decode_of_moveWideHeader (and_submask hu rfl rfl),
      getLsbD_of_header hu (i := 31) rfl,
      extractLsb'_of_header hu (lo := 29) (len := 2) rfl,
      extractLsb'_of_header hu (lo := 21) (len := 2) rfl,
      extractLsb'_of_header hu (lo := 0) (len := 5) rfl,
      tlsdescAdrPage21Word_extract5_16 target]
  rfl

private theorem zeroExtend_extractLsb'_16_16_shiftLeft_16 (target : BitVec 64) :
    ((target.extractLsb' 16 16).zeroExtend 64) <<< 16 = target &&& 0xffff0000#64 := by
  have hmask : (0xffff0000#64 : BitVec 64) = ((BitVec.allOnes 16).setWidth 64) <<< 16 := rfl
  dsimp only [BitVec.zeroExtend]
  rw [hmask]
  apply eq_of_getLsbD
  intro i hi
  by_cases hlt16 : i < 16
  · simp only [BitVec.getLsbD_shiftLeft, BitVec.getLsbD_and, hi, hlt16,
      decide_true, Bool.not_true, Bool.and_false, Bool.false_and]
  · have his64 : i - 16 < 64 := by omega
    by_cases hlt32 : i < 32
    · have hi16 : i - 16 < 16 := by omega
      have hidx : 16 + (i - 16) = i := by omega
      simp only [BitVec.getLsbD_shiftLeft, BitVec.getLsbD_setWidth, BitVec.getLsbD_extractLsb',
        BitVec.getLsbD_and, BitVec.getLsbD_allOnes, hi, hlt16, his64, hi16, hidx,
        decide_true, decide_false, Bool.not_false, Bool.true_and, Bool.and_true]
    · have hge16 : ¬(i - 16 < 16) := by omega
      simp only [BitVec.getLsbD_shiftLeft, BitVec.getLsbD_setWidth, BitVec.getLsbD_extractLsb',
        BitVec.getLsbD_and, BitVec.getLsbD_allOnes, hi, hlt16, his64, hge16,
        decide_true, decide_false, Bool.not_false, Bool.true_and, Bool.false_and, Bool.and_false]

@[simp]
theorem evalPureInstr?_tlsdescAdrPage21 (pc target : BitVec 64) (rb : MachineRegs) :
    evalPureInstr? pc (.moveWide .W64 .MOVZ .x0 (target.extractLsb' 16 16) 16) rb =
      some (pc + 4#64, { rb with x0 := target &&& 0xffff0000#64 }) := by
  change some (pc + 4#64, rb.writeReg .W64 .x0 (((target.extractLsb' 16 16).zeroExtend 64) <<< 16)) = _
  rw [zeroExtend_extractLsb'_16_16_shiftLeft_16]
  rfl

theorem decode_tlsdescAdrPage21Word_eval (pc target : BitVec 64) (rb : MachineRegs) :
    ∃ inst, Arm64.decode (ObjLink.tlsdescAdrPage21Word target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (pc + 4#64, { rb with x0 := target &&& 0xffff0000#64 }) :=
  ⟨_, decode_tlsdescAdrPage21Word target, evalPureInstr?_tlsdescAdrPage21 pc target rb⟩

private theorem tlsdescLd64Lo12Word_and_hdr (target : BitVec 64) :
    ObjLink.tlsdescLd64Lo12Word target &&& 0xffe0001f#32 = 0xf2800000#32 := by
  unfold ObjLink.tlsdescLd64Lo12Word
  rw [BitVec.and_or_distrib_right,
      shiftLeft_and_mask_eq_zero _ 0xffff#32 0xffe0001f#32 5 rfl]
  rfl

private theorem tlsdescLd64Lo12Word_extract5_16 (target : BitVec 64) :
    (ObjLink.tlsdescLd64Lo12Word target).extractLsb' 5 16 = target.extractLsb' 0 16 := by
  unfold ObjLink.tlsdescLd64Lo12Word
  rw [extractLsb'_or]
  have h0 : (0xf2800000#32).extractLsb' 5 16 = 0#16 := rfl
  rw [h0, BitVec.zero_or, extractLsb'_and_shiftLeft_self (by decide) rfl,
      extractLsb'_setWidth32 target 0 16 (by decide)]

/-- Symbolic decode of a `TLSDESC -> LE` `R_AARCH64_TLSDESC_LD64_LO12` relaxed word
    (`MOVK X0, #:tprel_g0_nc:target, LSL #0`). -/
theorem decode_tlsdescLd64Lo12Word (target : BitVec 64) :
    Arm64.decode (ObjLink.tlsdescLd64Lo12Word target) =
      some (.moveWide .W64 .MOVK .x0 (target.extractLsb' 0 16) 0) := by
  have hu := tlsdescLd64Lo12Word_and_hdr target
  rw [decode_of_moveWideHeader (and_submask hu rfl rfl),
      getLsbD_of_header hu (i := 31) rfl,
      extractLsb'_of_header hu (lo := 29) (len := 2) rfl,
      extractLsb'_of_header hu (lo := 21) (len := 2) rfl,
      extractLsb'_of_header hu (lo := 0) (len := 5) rfl,
      tlsdescLd64Lo12Word_extract5_16 target]
  rfl

private theorem zeroExtend_extractLsb'_0_16_shiftLeft_0 (target : BitVec 64) :
    ((target.extractLsb' 0 16).zeroExtend 64) <<< 0 = target &&& 0xffff#64 := by
  have hmask : (0xffff#64 : BitVec 64) = (BitVec.allOnes 16).setWidth 64 := rfl
  dsimp only [BitVec.zeroExtend]
  rw [BitVec.shiftLeft_zero, hmask]
  apply eq_of_getLsbD
  intro i hi
  by_cases hlt16 : i < 16
  · simp only [BitVec.getLsbD_setWidth, BitVec.getLsbD_extractLsb', BitVec.getLsbD_and,
      BitVec.getLsbD_allOnes, Nat.zero_add, hi, hlt16, decide_true, Bool.true_and, Bool.and_true]
  · simp only [BitVec.getLsbD_setWidth, BitVec.getLsbD_extractLsb', BitVec.getLsbD_and,
      BitVec.getLsbD_allOnes, hi, hlt16, decide_true, decide_false,
      Bool.false_and, Bool.and_false]

@[simp]
theorem evalPureInstr?_tlsdescLd64Lo12 (pc target : BitVec 64) (rb : MachineRegs) :
    evalPureInstr? pc (.moveWide .W64 .MOVK .x0 (target.extractLsb' 0 16) 0) rb =
      some (pc + 4#64,
        { rb with x0 := (rb.x0 &&& 0xffffffffffff0000#64) ||| (target &&& 0xffff#64) }) := by
  have hclear : (~~~(0xffff#64 <<< 0) : BitVec 64) = 0xffffffffffff0000#64 := rfl
  change some (pc + 4#64,
    rb.writeReg .W64 .x0
      ((rb.x0 &&& ~~~(0xffff#64 <<< 0)) ||| (((target.extractLsb' 0 16).zeroExtend 64) <<< 0))) = _
  rw [hclear, zeroExtend_extractLsb'_0_16_shiftLeft_0]
  rfl

theorem decode_tlsdescLd64Lo12Word_eval (pc target : BitVec 64) (rb : MachineRegs) :
    ∃ inst, Arm64.decode (ObjLink.tlsdescLd64Lo12Word target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (pc + 4#64,
          { rb with x0 := (rb.x0 &&& 0xffffffffffff0000#64) ||| (target &&& 0xffff#64) }) :=
  ⟨_, decode_tlsdescLd64Lo12Word target, evalPureInstr?_tlsdescLd64Lo12 pc target rb⟩

/-- Combining `MOVZ X0, #:tprel_g1:t, LSL #16` followed by `MOVK X0, #:tprel_g0_nc:t`
    yields `t &&& 0xffffffff#64`. -/
@[simp]
theorem tlsdesc_le_combine (t : BitVec 64) :
    ((t &&& 0xffff0000#64) &&& 0xffffffffffff0000#64) ||| (t &&& 0xffff#64) =
      t &&& 0xffffffff#64 := by
  have hm1 : (0xffff0000#64 &&& 0xffffffffffff0000#64 : BitVec 64) = 0xffff0000#64 := rfl
  rw [BitVec.and_assoc, hm1, ← BitVec.and_or_distrib_left]
  rfl

/-- When `t.toNat < 2 ^ 32`, `t &&& 0xffffffff#64 = t`. -/
theorem and_u32Max_of_lt (t : BitVec 64) (ht : t.toNat < 2 ^ 32) :
    t &&& 0xffffffff#64 = t := by
  have hm : (0xffffffff#64 : BitVec 64) = (BitVec.allOnes 32).setWidth 64 := rfl
  rw [hm]
  apply eq_of_getLsbD
  intro i hi
  by_cases h32 : i < 32
  · simp only [BitVec.getLsbD_and, BitVec.getLsbD_setWidth, BitVec.getLsbD_allOnes,
      hi, h32, decide_true, Bool.and_true]
  · have hfalse := getLsbD_false_of_lt_two_pow t ht (by omega : 32 ≤ i)
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_setWidth, BitVec.getLsbD_allOnes,
      hi, h32, hfalse, decide_true, decide_false, Bool.and_false]

/-- Combining `MOVZ` + `MOVK` on a 32-bit TP-relative offset `t < 2 ^ 32` yields `t`. -/
theorem tlsdesc_le_combine_of_lt (t : BitVec 64) (ht : t.toNat < 2 ^ 32) :
    ((t &&& 0xffff0000#64) &&& 0xffffffffffff0000#64) ||| (t &&& 0xffff#64) = t := by
  rw [tlsdesc_le_combine, and_u32Max_of_lt t ht]

/-! ## 8. `TLSIE` -> Local-Exec Relaxation Words (`tlsieMovzWord`, `tlsieMovkWord`) -/

private theorem tlsieMovzWord_and_hdr (w : BitVec 32) (target : BitVec 64) :
    Arm64.Obj.tlsieMovzWord w target &&& 0xffe00000#32 = 0xd2a00000#32 := by
  unfold Arm64.Obj.tlsieMovzWord
  rw [BitVec.and_or_distrib_right, BitVec.and_or_distrib_right,
      BitVec.and_assoc, show (0x1f#32 &&& 0xffe00000#32 : BitVec 32) = 0#32 from rfl,
      BitVec.and_zero, BitVec.or_zero,
      shiftLeft_and_mask_eq_zero _ 0xffff#32 0xffe00000#32 5 rfl,
      BitVec.or_zero]
  rfl

private theorem tlsieMovzWord_extract0_5 (w : BitVec 32) (target : BitVec 64) :
    (Arm64.Obj.tlsieMovzWord w target).extractLsb' 0 5 = w.extractLsb' 0 5 := by
  unfold Arm64.Obj.tlsieMovzWord
  rw [extractLsb'_or, extractLsb'_or,
      show (0xd2a00000#32).extractLsb' 0 5 = 0#5 from rfl, BitVec.zero_or,
      extractLsb'_and, show (0x1f#32).extractLsb' 0 5 = BitVec.allOnes 5 from rfl,
      BitVec.and_allOnes,
      extractLsb'_shiftLeft_zero_of_le _ 5 0 5 (by decide), BitVec.or_zero]

private theorem tlsieMovzWord_extract5_16 (w : BitVec 32) (target : BitVec 64) :
    (Arm64.Obj.tlsieMovzWord w target).extractLsb' 5 16 = target.extractLsb' 16 16 := by
  unfold Arm64.Obj.tlsieMovzWord
  rw [extractLsb'_or, extractLsb'_or,
      show (0xd2a00000#32).extractLsb' 5 16 = 0#16 from rfl, BitVec.zero_or,
      extractLsb'_and, show (0x1f#32).extractLsb' 5 16 = 0#16 from rfl,
      BitVec.and_zero, BitVec.zero_or,
      extractLsb'_and_shiftLeft_self (by decide) rfl,
      extractLsb'_ushiftRight_setWidth32 target 16 0 16 (by decide)]

/-- Symbolic decode of a `TLSIE -> LE` `R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21` relaxed word
    (`MOVZ Xd, #:tprel_g1:target, LSL #16`). -/
theorem decode_tlsieMovzWord (w : BitVec 32) (target : BitVec 64) :
    Arm64.decode (Arm64.Obj.tlsieMovzWord w target) =
      some (.moveWide .W64 .MOVZ (Reg.fromZRBits (w.extractLsb' 0 5))
        (target.extractLsb' 16 16) 16) := by
  have hu := tlsieMovzWord_and_hdr w target
  rw [decode_of_moveWideHeader (and_submask hu rfl rfl),
      getLsbD_of_header hu (i := 31) rfl,
      extractLsb'_of_header hu (lo := 29) (len := 2) rfl,
      extractLsb'_of_header hu (lo := 21) (len := 2) rfl,
      tlsieMovzWord_extract0_5 w target,
      tlsieMovzWord_extract5_16 w target]
  rfl

@[simp]
theorem evalPureInstr?_tlsieMovz (pc target : BitVec 64) (rd : Reg) (rb : MachineRegs) :
    evalPureInstr? pc (.moveWide .W64 .MOVZ rd (target.extractLsb' 16 16) 16) rb =
      some (pc + 4#64, rb.writeReg64 rd (target &&& 0xffff0000#64)) := by
  change some (pc + 4#64, rb.writeReg .W64 rd (((target.extractLsb' 16 16).zeroExtend 64) <<< 16)) = _
  rw [zeroExtend_extractLsb'_16_16_shiftLeft_16]
  rfl

theorem decode_tlsieMovzWord_eval (w : BitVec 32) (pc target : BitVec 64) (rb : MachineRegs) :
    ∃ inst, Arm64.decode (Arm64.Obj.tlsieMovzWord w target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (pc + 4#64, rb.writeReg64 (Reg.fromZRBits (w.extractLsb' 0 5))
          (target &&& 0xffff0000#64)) :=
  ⟨_, decode_tlsieMovzWord w target,
    evalPureInstr?_tlsieMovz pc target (Reg.fromZRBits (w.extractLsb' 0 5)) rb⟩

private theorem tlsieMovkWord_and_hdr (w : BitVec 32) (target : BitVec 64) :
    Arm64.Obj.tlsieMovkWord w target &&& 0xffe00000#32 = 0xf2800000#32 := by
  unfold Arm64.Obj.tlsieMovkWord
  rw [BitVec.and_or_distrib_right, BitVec.and_or_distrib_right,
      BitVec.and_assoc, show (0x1f#32 &&& 0xffe00000#32 : BitVec 32) = 0#32 from rfl,
      BitVec.and_zero, BitVec.or_zero,
      shiftLeft_and_mask_eq_zero _ 0xffff#32 0xffe00000#32 5 rfl,
      BitVec.or_zero]
  rfl

private theorem tlsieMovkWord_extract0_5 (w : BitVec 32) (target : BitVec 64) :
    (Arm64.Obj.tlsieMovkWord w target).extractLsb' 0 5 = w.extractLsb' 0 5 := by
  unfold Arm64.Obj.tlsieMovkWord
  rw [extractLsb'_or, extractLsb'_or,
      show (0xf2800000#32).extractLsb' 0 5 = 0#5 from rfl, BitVec.zero_or,
      extractLsb'_and, show (0x1f#32).extractLsb' 0 5 = BitVec.allOnes 5 from rfl,
      BitVec.and_allOnes,
      extractLsb'_shiftLeft_zero_of_le _ 5 0 5 (by decide), BitVec.or_zero]

private theorem tlsieMovkWord_extract5_16 (w : BitVec 32) (target : BitVec 64) :
    (Arm64.Obj.tlsieMovkWord w target).extractLsb' 5 16 = target.extractLsb' 0 16 := by
  unfold Arm64.Obj.tlsieMovkWord
  rw [extractLsb'_or, extractLsb'_or,
      show (0xf2800000#32).extractLsb' 5 16 = 0#16 from rfl, BitVec.zero_or,
      extractLsb'_and, show (0x1f#32).extractLsb' 5 16 = 0#16 from rfl,
      BitVec.and_zero, BitVec.zero_or,
      extractLsb'_and_shiftLeft_self (by decide) rfl,
      extractLsb'_setWidth32 target 0 16 (by decide)]

/-- Symbolic decode of a `TLSIE -> LE` `R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC` relaxed word
    (`MOVK Xd, #:tprel_g0_nc:target, LSL #0`). -/
theorem decode_tlsieMovkWord (w : BitVec 32) (target : BitVec 64) :
    Arm64.decode (Arm64.Obj.tlsieMovkWord w target) =
      some (.moveWide .W64 .MOVK (Reg.fromZRBits (w.extractLsb' 0 5))
        (target.extractLsb' 0 16) 0) := by
  have hu := tlsieMovkWord_and_hdr w target
  rw [decode_of_moveWideHeader (and_submask hu rfl rfl),
      getLsbD_of_header hu (i := 31) rfl,
      extractLsb'_of_header hu (lo := 29) (len := 2) rfl,
      extractLsb'_of_header hu (lo := 21) (len := 2) rfl,
      tlsieMovkWord_extract0_5 w target,
      tlsieMovkWord_extract5_16 w target]
  rfl

@[simp]
theorem evalPureInstr?_tlsieMovk (pc target : BitVec 64) (rd : Reg) (rb : MachineRegs) :
    evalPureInstr? pc (.moveWide .W64 .MOVK rd (target.extractLsb' 0 16) 0) rb =
      some (pc + 4#64,
        rb.writeReg64 rd ((rb.readReg64 rd &&& 0xffffffffffff0000#64) ||| (target &&& 0xffff#64))) := by
  have hclear : (~~~(0xffff#64 <<< 0) : BitVec 64) = 0xffffffffffff0000#64 := rfl
  change some (pc + 4#64,
    rb.writeReg .W64 rd
      ((rb.readReg .W64 rd &&& ~~~(0xffff#64 <<< 0)) ||| (((target.extractLsb' 0 16).zeroExtend 64) <<< 0))) = _
  rw [hclear, zeroExtend_extractLsb'_0_16_shiftLeft_0]
  rfl

theorem decode_tlsieMovkWord_eval (w : BitVec 32) (pc target : BitVec 64) (rb : MachineRegs) :
    ∃ inst, Arm64.decode (Arm64.Obj.tlsieMovkWord w target) = some inst ∧
      evalPureInstr? pc inst rb =
        some (pc + 4#64, rb.writeReg64 (Reg.fromZRBits (w.extractLsb' 0 5))
          ((rb.readReg64 (Reg.fromZRBits (w.extractLsb' 0 5)) &&& 0xffffffffffff0000#64) |||
            (target &&& 0xffff#64))) :=
  ⟨_, decode_tlsieMovkWord w target,
    evalPureInstr?_tlsieMovk pc target (Reg.fromZRBits (w.extractLsb' 0 5)) rb⟩

end Carbon
