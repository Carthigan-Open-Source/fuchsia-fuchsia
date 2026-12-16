/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Pure.Ascii

/-!
# Pure ASCII Range, Case-Mapping, and Lookup-Table Lemmas (`ProofLib.Pure.Ascii`)

- **Layer / Role**: Untrusted pure proof library (`ProofLib.Pure`, `Init` + `Arm64.Trusted.Pure`
  only).
- **Purpose**: Pure ASCII character range-check equivalences (8-bit and 32-bit unsigned wrapping
  subtraction idioms emitted by optimizing compilers), ASCII case conversion (`asciiToUpper`) via
  subtraction and bitmasking (`- 0x20`, `&&& 0xdf`), and 256-entry byte lookup-table indexing
  (`lut256_lookup_eq`).
-/

@[expose] public section

namespace Carbon.Pure

/-! ## Pure ASCII Case Conversion -/

/-- Convert ASCII lowercase `'a'..'z'` (`0x61#8..0x7a#8`) to uppercase `'A'..'Z'`, leaving all
    other bytes unchanged. -/
def asciiToUpper (b : BitVec 8) : BitVec 8 :=
  if 0x61#8 ≤ b ∧ b ≤ 0x7a#8 then b - 0x20#8 else b

theorem asciiToUpper_of_lower {b : BitVec 8} (h : 0x61#8 ≤ b ∧ b ≤ 0x7a#8) :
    asciiToUpper b = b - 0x20#8 := by
  simp [asciiToUpper, h]

theorem asciiToUpper_of_not_lower {b : BitVec 8} (h : ¬ (0x61#8 ≤ b ∧ b ≤ 0x7a#8)) :
    asciiToUpper b = b := by
  simp [asciiToUpper, h]

@[simp] theorem asciiToUpper_idem (b : BitVec 8) :
    asciiToUpper (asciiToUpper b) = asciiToUpper b := by
  unfold asciiToUpper
  by_cases h : 0x61#8 ≤ b ∧ b ≤ 0x7a#8
  · simp only [h]
    have hlt := b.isLt
    have h1 : 97 ≤ b.toNat ∧ b.toNat ≤ 122 := by
      simpa [BitVec.le_def] using h
    have hsub : (b - 0x20#8).toNat = b.toNat - 32 := by
      rw [BitVec.toNat_sub]
      change (256 - 32 + b.toNat) % 256 = b.toNat - 32
      omega
    have hnot : ¬ (0x61#8 ≤ b - 0x20#8 ∧ b - 0x20#8 ≤ 0x7a#8) := by
      simp only [BitVec.le_def, hsub]
      change ¬ (97 ≤ b.toNat - 32 ∧ b.toNat - 32 ≤ 122)
      omega
    simp [hnot]
  · simp [h]

/-! ## Unsigned Subtraction Range-Check Equivalences -/

theorem sub_0x61_ule_0x19_iff_8 (b : BitVec 8) :
    (b - 0x61#8 ≤ 0x19#8) ↔ (0x61#8 ≤ b ∧ b ≤ 0x7a#8) := by
  have hb := b.isLt
  simp only [BitVec.le_def, BitVec.toNat_sub]
  change (256 - 97 + b.toNat) % 256 ≤ 25 ↔ (97 ≤ b.toNat ∧ b.toNat ≤ 122)
  omega

theorem sub_0x61_ult_0x1a_iff_8 (b : BitVec 8) :
    (b - 0x61#8 < 0x1a#8) ↔ (0x61#8 ≤ b ∧ b ≤ 0x7a#8) := by
  have hb := b.isLt
  simp only [BitVec.lt_def, BitVec.le_def, BitVec.toNat_sub]
  change (256 - 97 + b.toNat) % 256 < 26 ↔ (97 ≤ b.toNat ∧ b.toNat ≤ 122)
  omega

theorem sub_0x61_ule_0x19_iff_32 (b : BitVec 8) :
    (b.zeroExtend 32 - 0x61#32 ≤ 0x19#32) ↔ (0x61#8 ≤ b ∧ b ≤ 0x7a#8) := by
  have hb := b.isLt
  simp only [BitVec.le_def, BitVec.toNat_sub, BitVec.zeroExtend_eq_setWidth, BitVec.toNat_setWidth]
  have hmod : b.toNat % 4294967296 = b.toNat := Nat.mod_eq_of_lt (by omega)
  change (4294967296 - 97 + b.toNat % 4294967296) % 4294967296 ≤ 25 ↔
    (97 ≤ b.toNat ∧ b.toNat ≤ 122)
  rw [hmod]
  omega

theorem sub_0x61_ult_0x1a_iff_32 (b : BitVec 8) :
    (b.zeroExtend 32 - 0x61#32 < 0x1a#32) ↔ (0x61#8 ≤ b ∧ b ≤ 0x7a#8) := by
  have hb := b.isLt
  simp only [BitVec.lt_def, BitVec.le_def, BitVec.toNat_sub, BitVec.zeroExtend_eq_setWidth,
             BitVec.toNat_setWidth]
  have hmod : b.toNat % 4294967296 = b.toNat := Nat.mod_eq_of_lt (by omega)
  change (4294967296 - 97 + b.toNat % 4294967296) % 4294967296 < 26 ↔
    (97 ≤ b.toNat ∧ b.toNat ≤ 122)
  rw [hmod]
  omega

/-! ## 32-Bit Truncate / Bitmask Case-Clear Identities -/

@[simp] theorem truncate8_zeroExtend32_sub_0x20 (b : BitVec 8) :
    (b.zeroExtend 32 - 0x20#32).truncate 8 = b - 0x20#8 := by
  apply BitVec.eq_of_toNat_eq
  have hb := b.isLt
  simp only [BitVec.truncate_eq_setWidth,
             BitVec.toNat_setWidth, BitVec.toNat_sub]
  have hmod : b.toNat % 4294967296 = b.toNat := Nat.mod_eq_of_lt (by omega)
  change ((4294967296 - 32 + b.toNat % 4294967296) % 4294967296) % 256 =
    (256 - 32 + b.toNat) % 256
  rw [hmod]
  omega

theorem and_0xdf_eq_sub_0x20_of_lower {b : BitVec 8}
    (h : 0x61#8 ≤ b ∧ b ≤ 0x7a#8) :
    b &&& 0xdf#8 = b - 0x20#8 := by
  have h1 : 97 ≤ b.toNat ∧ b.toNat ≤ 122 := by
    simpa [BitVec.le_def] using h
  have hbit5 : b.getLsbD 5 = true := by
    rw [BitVec.getLsbD_eq_getElem (by omega : 5 < 8)]
    change b.toNat.testBit 5 = true
    rw [Nat.testBit_eq_decide_div_mod_eq]
    change decide ((b.toNat / 32) % 2 = 1) = true
    decide +revert
  have hand_zero : (b &&& 0xdf#8) &&& 0x20#8 = 0#8 := by
    rw [BitVec.and_assoc]
    change b &&& 0#8 = 0#8
    simp
  have hadd : (b &&& 0xdf#8) + 0x20#8 = b := by
    rw [BitVec.add_eq_or_of_and_eq_zero _ _ hand_zero]
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    rw [BitVec.getLsbD_or, BitVec.getLsbD_and]
    match i, hi with
    | 0, _ => simp
    | 1, _ => simp
    | 2, _ => simp
    | 3, _ => simp
    | 4, _ => simp
    | 5, _ => simp [hbit5]
    | 6, _ => simp
    | 7, _ => simp
  calc b &&& 0xdf#8
      = (b &&& 0xdf#8) + 0x20#8 - 0x20#8 := (BitVec.add_sub_cancel _ _).symm
    _ = b - 0x20#8 := by rw [hadd]

theorem truncate8_zeroExtend32_and_0xdf_of_lower {b : BitVec 8}
    (h : 0x61#8 ≤ b ∧ b ≤ 0x7a#8) :
    (b.zeroExtend 32 &&& 0xdf#32).truncate 8 = b - 0x20#8 := by
  have htrunc : (b.zeroExtend 32 &&& 0xdf#32).truncate 8 = b &&& 0xdf#8 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    have hi32 : i < 32 := by omega
    simp only [BitVec.truncate_eq_setWidth,
               BitVec.getLsbD_setWidth, BitVec.getLsbD_and, hi, hi32, decide_true, Bool.true_and]
    congr 1
  rw [htrunc]
  exact and_0xdf_eq_sub_0x20_of_lower h

/-! ## 256-Entry Lookup Table Equivalence -/

theorem lut256_lookup_eq {lut : List (BitVec 8)} {f : BitVec 8 → BitVec 8}
    (hlen : lut.length = 256)
    (htab : ∀ i : Nat, (hi : i < 256) → lut[i]'(by omega) = f (BitVec.ofNat 8 i))
    (b : BitVec 8) :
    lut[b.toNat]'(by have := b.isLt; omega) = f b := by
  have h := htab b.toNat b.isLt
  have hb : BitVec.ofNat 8 b.toNat = b := by
    apply BitVec.eq_of_toNat_eq
    simp
  rwa [hb] at h

end Carbon.Pure
