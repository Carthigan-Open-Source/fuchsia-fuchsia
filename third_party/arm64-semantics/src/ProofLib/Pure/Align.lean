/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Pure.Align

/-!
# Pure Page, `:lo12:`, and Alignment Algebra (`ProofLib.Pure.Align`)

- **Layer / Role**: Untrusted pure proof library (`ProofLib.Pure`, `Init` + `Arm64.Trusted.Pure`
  only).
- **Purpose**: Algebraic decomposition, idempotence, bounds, and scaled `:lo12:` shift/zeroExtend
  roundtrip lemmas for `Arm64.Obj.{pageSize, pageOf, lo12Of}` together with `Nat` alignment bounds
  and modularity for `Arm64.Process.{pageAlignDown, pageAlignUp, alignUp16}`.
-/

@[expose] public section

namespace Carbon.Pure

/-! ## Page and `:lo12:` Bitvector Algebra -/

/-- 4 KiB page base `pageOf x` and `:lo12:` page offset `lo12Of x` have disjoint bits (`&&& = 0`). -/
theorem pageOf_and_lo12Of (x : BitVec 64) :
    Arm64.Obj.pageOf x &&& Arm64.Obj.lo12Of x = 0#64 := by
  unfold Arm64.Obj.pageOf Arm64.Obj.lo12Of
  calc (x &&& 0xfffffffffffff000#64) &&& (x &&& 0xfff#64)
      = x &&& (0xfffffffffffff000#64 &&& (x &&& 0xfff#64)) := by rw [BitVec.and_assoc]
    _ = x &&& ((x &&& 0xfff#64) &&& 0xfffffffffffff000#64) := by rw [BitVec.and_comm 0xfffffffffffff000#64]
    _ = x &&& (x &&& (0xfff#64 &&& 0xfffffffffffff000#64)) := by rw [BitVec.and_assoc]
    _ = x &&& (x &&& 0#64) := rfl
    _ = 0#64 := by simp

/-- Bitwise OR of 4 KiB page base `pageOf x` and `:lo12:` offset `lo12Of x` reconstructs address `x`. -/
theorem pageOf_or_lo12Of (x : BitVec 64) :
    Arm64.Obj.pageOf x ||| Arm64.Obj.lo12Of x = x := by
  unfold Arm64.Obj.pageOf Arm64.Obj.lo12Of
  rw [← BitVec.and_or_distrib_left]
  change x &&& BitVec.allOnes 64 = x
  exact BitVec.and_allOnes

/-- `ADRP` + `:lo12:` address reconstruction: `pageOf x + lo12Of x = x`. -/
@[simp] theorem pageOf_add_lo12Of (x : BitVec 64) :
    Arm64.Obj.pageOf x + Arm64.Obj.lo12Of x = x := by
  rw [BitVec.add_eq_or_of_and_eq_zero _ _ (pageOf_and_lo12Of x)]
  exact pageOf_or_lo12Of x

/-- Commuted `ADRP` + `:lo12:` address reconstruction: `lo12Of x + pageOf x = x`. -/
@[simp] theorem lo12Of_add_pageOf (x : BitVec 64) :
    Arm64.Obj.lo12Of x + Arm64.Obj.pageOf x = x := by
  rw [BitVec.add_comm, pageOf_add_lo12Of]

/-- Unsigned `:lo12:` page offset `(lo12Of x).toNat` is strictly less than `4096`. -/
theorem lo12Of_toNat_lt (x : BitVec 64) :
    (Arm64.Obj.lo12Of x).toNat < 4096 := by
  unfold Arm64.Obj.lo12Of
  rw [BitVec.toNat_and]
  exact Nat.and_lt_two_pow x.toNat (by decide : (0xfff#64).toNat < 2 ^ 12)

/-- Unsigned `:lo12:` page offset `(lo12Of x).toNat` is strictly less than `Arm64.Obj.pageSize` (`4096`). -/
theorem lo12Of_toNat_lt_pageSize (x : BitVec 64) :
    (Arm64.Obj.lo12Of x).toNat < Arm64.Obj.pageSize :=
  lo12Of_toNat_lt x

/-- A page-aligned address `pageOf x` has zero `:lo12:` offset (`lo12Of (pageOf x) = 0`). -/
@[simp] theorem lo12Of_pageOf (x : BitVec 64) :
    Arm64.Obj.lo12Of (Arm64.Obj.pageOf x) = 0#64 := by
  unfold Arm64.Obj.lo12Of Arm64.Obj.pageOf
  rw [BitVec.and_assoc]
  change x &&& 0#64 = 0#64
  simp

/-- The page base of a `:lo12:` offset is zero (`pageOf (lo12Of x) = 0`). -/
@[simp] theorem pageOf_lo12Of (x : BitVec 64) :
    Arm64.Obj.pageOf (Arm64.Obj.lo12Of x) = 0#64 := by
  unfold Arm64.Obj.lo12Of Arm64.Obj.pageOf
  rw [BitVec.and_assoc]
  change x &&& 0#64 = 0#64
  simp

/-- 4 KiB page alignment `pageOf` is idempotent (`pageOf (pageOf x) = pageOf x`). -/
@[simp] theorem pageOf_idem (x : BitVec 64) :
    Arm64.Obj.pageOf (Arm64.Obj.pageOf x) = Arm64.Obj.pageOf x := by
  unfold Arm64.Obj.pageOf
  rw [BitVec.and_assoc]
  rfl

/-- Low-12-bit offset extraction `lo12Of` is idempotent (`lo12Of (lo12Of x) = lo12Of x`). -/
@[simp] theorem lo12Of_idem (x : BitVec 64) :
    Arm64.Obj.lo12Of (Arm64.Obj.lo12Of x) = Arm64.Obj.lo12Of x := by
  unfold Arm64.Obj.lo12Of
  rw [BitVec.and_assoc]
  rfl

/-! ## Scaled `:lo12:` Shift and 32-to-64 Zero-Extend Roundtrips -/

private theorem getLsbD_0xfff_32 (i : Nat) :
    (0xfff#32).getLsbD i = decide (i < 12) := by
  have heq : (0xfff#32 : BitVec 32) = (BitVec.allOnes 12).setWidth 32 := rfl
  rw [heq, BitVec.getLsbD_setWidth, BitVec.getLsbD_allOnes]
  by_cases h12 : i < 12
  · have h32 : i < 32 := by omega
    simp [h12, h32]
  · simp [h12]

private theorem getLsbD_0xfff_64 (i : Nat) :
    (0xfff#64).getLsbD i = decide (i < 12) := by
  have heq : (0xfff#64 : BitVec 64) = (BitVec.allOnes 12).setWidth 64 := rfl
  rw [heq, BitVec.getLsbD_setWidth, BitVec.getLsbD_allOnes]
  by_cases h12 : i < 12
  · have h64 : i < 64 := by omega
    simp [h12, h64]
  · simp [h12]

/-- Truncating a 64-bit value to 32 bits, masking with `0xfff`, and zero-extending back to 64 bits equals `z &&& 0xfff#64`. -/
@[simp] theorem zeroExtend64_and_0xfff32_setWidth32 (z : BitVec 64) :
    (z.setWidth 32 &&& 0xfff#32).zeroExtend 64 = z &&& 0xfff#64 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  rw [BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and,
      BitVec.getLsbD_setWidth, BitVec.getLsbD_and, getLsbD_0xfff_32, getLsbD_0xfff_64]
  by_cases h12 : i < 12
  · have h32 : i < 32 := by omega
    simp [hi, h12, h32]
  · simp [hi, h12]

/-- Redundant `:lo12:` mask after right-shifting a 12-bit offset: `((x &&& 0xfff) >>> scale) &&& 0xfff = (x &&& 0xfff) >>> scale`. -/
@[simp] theorem and_0xfff_ushiftRight_and_0xfff (x : BitVec 64) (scale : Nat) :
    ((x &&& 0xfff#64) >>> scale) &&& 0xfff#64 = (x &&& 0xfff#64) >>> scale := by
  apply BitVec.eq_of_getLsbD_eq
  intro i _hi
  rw [BitVec.getLsbD_and, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_and, getLsbD_0xfff_64,
      getLsbD_0xfff_64]
  by_cases h12 : i < 12
  · simp [h12]
  · have hsum : ¬ (scale + i < 12) := by omega
    simp [h12, hsum]

/-- Shifting right then left by `scale` clears the low `scale` alignment bits: `(y >>> scale) <<< scale = y &&& (allOnes <<< scale)`. -/
theorem ushiftRight_shiftLeft_eq_and_allOnes (y : BitVec 64) (scale : Nat) :
    (y >>> scale) <<< scale = y &&& (BitVec.allOnes 64 <<< scale) := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  rw [BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_and,
      BitVec.getLsbD_shiftLeft, BitVec.getLsbD_allOnes]
  by_cases hs : i < scale
  · simp [hi, hs]
  · have hsub : scale + (i - scale) = i := by omega
    have hsub_lt : i - scale < 64 := by omega
    simp [hi, hs, hsub, hsub_lt]

private theorem eq_and_not_of_and_eq_zero {x mask : BitVec 64} (h : x &&& mask = 0#64) :
    x &&& ~~~mask = x := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  have hbit : (x &&& mask).getLsbD i = false := by rw [h]; simp
  rw [BitVec.getLsbD_and] at hbit ⊢
  rw [BitVec.getLsbD_not]
  simp only [hi, decide_true, Bool.true_and]
  cases hx : x.getLsbD i <;> cases hm : mask.getLsbD i <;> simp_all

/-- Unscaled (1-byte, `scale = 0`) `:lo12:` relocation shift roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale0_roundtrip (x : BitVec 64) :
    ((x &&& 0xfff#64) >>> 0) <<< 0 = Arm64.Obj.lo12Of x := by
  rw [ushiftRight_shiftLeft_eq_and_allOnes]
  change (x &&& 0xfff#64) &&& BitVec.allOnes 64 = Arm64.Obj.lo12Of x
  rw [BitVec.and_allOnes]
  rfl

/-- 2-byte aligned (`scale = 1`, `LDRH`/`STRH`) `:lo12:` shift roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale1_roundtrip {x : BitVec 64} (h : x &&& 1#64 = 0#64) :
    ((x &&& 0xfff#64) >>> 1) <<< 1 = Arm64.Obj.lo12Of x := by
  rw [ushiftRight_shiftLeft_eq_and_allOnes]
  have hm : (BitVec.allOnes 64 <<< 1) = ~~~(1#64) := rfl
  rw [hm, BitVec.and_assoc, BitVec.and_comm 0xfff#64, ← BitVec.and_assoc,
      eq_and_not_of_and_eq_zero h]
  rfl

/-- 4-byte aligned (`scale = 2`, 32-bit `LDR`/`STR`) `:lo12:` shift roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale2_roundtrip {x : BitVec 64} (h : x &&& 3#64 = 0#64) :
    ((x &&& 0xfff#64) >>> 2) <<< 2 = Arm64.Obj.lo12Of x := by
  rw [ushiftRight_shiftLeft_eq_and_allOnes]
  have hm : (BitVec.allOnes 64 <<< 2) = ~~~(3#64) := rfl
  rw [hm, BitVec.and_assoc, BitVec.and_comm 0xfff#64, ← BitVec.and_assoc,
      eq_and_not_of_and_eq_zero h]
  rfl

/-- 8-byte aligned (`scale = 3`, 64-bit `LDR`/`STR`) `:lo12:` shift roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale3_roundtrip {x : BitVec 64} (h : x &&& 7#64 = 0#64) :
    ((x &&& 0xfff#64) >>> 3) <<< 3 = Arm64.Obj.lo12Of x := by
  rw [ushiftRight_shiftLeft_eq_and_allOnes]
  have hm : (BitVec.allOnes 64 <<< 3) = ~~~(7#64) := rfl
  rw [hm, BitVec.and_assoc, BitVec.and_comm 0xfff#64, ← BitVec.and_assoc,
      eq_and_not_of_and_eq_zero h]
  rfl

/-- 16-byte aligned (`scale = 4`, 128-bit `LDR Q`/`STR Q`) `:lo12:` shift roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale4_roundtrip {x : BitVec 64} (h : x &&& 15#64 = 0#64) :
    ((x &&& 0xfff#64) >>> 4) <<< 4 = Arm64.Obj.lo12Of x := by
  rw [ushiftRight_shiftLeft_eq_and_allOnes]
  have hm : (BitVec.allOnes 64 <<< 4) = ~~~(15#64) := rfl
  rw [hm, BitVec.and_assoc, BitVec.and_comm 0xfff#64, ← BitVec.and_assoc,
      eq_and_not_of_and_eq_zero h]
  rfl

/-- Unscaled (`scale = 0`) `:lo12:` 32-bit immediate encoding and zero-extend roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale0_zeroExtend32_roundtrip (x : BitVec 64) :
    (((x &&& 0xfff#64) >>> 0).setWidth 32 &&& 0xfff#32).zeroExtend 64 <<< 0 =
      Arm64.Obj.lo12Of x := by
  rw [zeroExtend64_and_0xfff32_setWidth32, and_0xfff_ushiftRight_and_0xfff]
  exact lo12_scale0_roundtrip x

/-- 2-byte aligned (`scale = 1`) `:lo12:` 32-bit immediate encoding and zero-extend roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale1_zeroExtend32_roundtrip {x : BitVec 64} (h : x &&& 1#64 = 0#64) :
    (((x &&& 0xfff#64) >>> 1).setWidth 32 &&& 0xfff#32).zeroExtend 64 <<< 1 =
      Arm64.Obj.lo12Of x := by
  rw [zeroExtend64_and_0xfff32_setWidth32, and_0xfff_ushiftRight_and_0xfff]
  exact lo12_scale1_roundtrip h

/-- 4-byte aligned (`scale = 2`) `:lo12:` 32-bit immediate encoding and zero-extend roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale2_zeroExtend32_roundtrip {x : BitVec 64} (h : x &&& 3#64 = 0#64) :
    (((x &&& 0xfff#64) >>> 2).setWidth 32 &&& 0xfff#32).zeroExtend 64 <<< 2 =
      Arm64.Obj.lo12Of x := by
  rw [zeroExtend64_and_0xfff32_setWidth32, and_0xfff_ushiftRight_and_0xfff]
  exact lo12_scale2_roundtrip h

/-- 8-byte aligned (`scale = 3`) `:lo12:` 32-bit immediate encoding and zero-extend roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale3_zeroExtend32_roundtrip {x : BitVec 64} (h : x &&& 7#64 = 0#64) :
    (((x &&& 0xfff#64) >>> 3).setWidth 32 &&& 0xfff#32).zeroExtend 64 <<< 3 =
      Arm64.Obj.lo12Of x := by
  rw [zeroExtend64_and_0xfff32_setWidth32, and_0xfff_ushiftRight_and_0xfff]
  exact lo12_scale3_roundtrip h

/-- 16-byte aligned (`scale = 4`) `:lo12:` 32-bit immediate encoding and zero-extend roundtrip recovers `Arm64.Obj.lo12Of x`. -/
theorem lo12_scale4_zeroExtend32_roundtrip {x : BitVec 64} (h : x &&& 15#64 = 0#64) :
    (((x &&& 0xfff#64) >>> 4).setWidth 32 &&& 0xfff#32).zeroExtend 64 <<< 4 =
      Arm64.Obj.lo12Of x := by
  rw [zeroExtend64_and_0xfff32_setWidth32, and_0xfff_ushiftRight_and_0xfff]
  exact lo12_scale4_roundtrip h

/-! ## `Nat` Alignment Helpers -/

/-- Rounding down to a 4 KiB page boundary never exceeds `n`: `pageAlignDown n ≤ n`. -/
theorem pageAlignDown_le (n : Nat) :
    Arm64.Process.pageAlignDown n ≤ n := by
  unfold Arm64.Process.pageAlignDown Arm64.Obj.pageSize
  exact Nat.div_mul_le_self n 4096

/-- `pageAlignDown n` is a multiple of the 4 KiB page size (`pageAlignDown n % 4096 = 0`). -/
@[simp] theorem pageAlignDown_mod (n : Nat) :
    Arm64.Process.pageAlignDown n % 4096 = 0 := by
  unfold Arm64.Process.pageAlignDown Arm64.Obj.pageSize
  exact Nat.mul_mod_left (n / 4096) 4096

/-- Rounding up to a 4 KiB page boundary is at least `n`: `n ≤ pageAlignUp n`. -/
theorem le_pageAlignUp (n : Nat) :
    n ≤ Arm64.Process.pageAlignUp n := by
  unfold Arm64.Process.pageAlignUp Arm64.Obj.pageSize
  omega

/-- `pageAlignUp n` is a multiple of the 4 KiB page size (`pageAlignUp n % 4096 = 0`). -/
@[simp] theorem pageAlignUp_mod (n : Nat) :
    Arm64.Process.pageAlignUp n % 4096 = 0 := by
  unfold Arm64.Process.pageAlignUp Arm64.Obj.pageSize
  exact Nat.mul_mod_left ((n + 4095) / 4096) 4096

/-- Rounding up to 16-byte stack/ABI alignment is at least `n`: `n ≤ alignUp16 n`. -/
theorem le_alignUp16 (n : Nat) :
    n ≤ Arm64.Process.alignUp16 n := by
  unfold Arm64.Process.alignUp16
  omega

/-- `alignUp16 n` is 16-byte aligned (`alignUp16 n % 16 = 0`). -/
@[simp] theorem alignUp16_mod (n : Nat) :
    Arm64.Process.alignUp16 n % 16 = 0 := by
  unfold Arm64.Process.alignUp16
  exact Nat.mul_mod_left ((n + 15) / 16) 16

end Carbon.Pure
