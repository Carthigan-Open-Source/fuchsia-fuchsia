/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.IR.Syntax

/-!
# `IRProofLib` NEON / 8-Byte SIMD & Bit-Scan Algebra (`VDec.IR.SimdLib`)

- **Layer / Role**: Untrusted proof library (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - Byte-lane extraction (`byteLane64`), 8-bit lane masks (`packMask8`, `expandByteMask`).
  - Exact algebraic characterizations of `evalDup8b`, `evalCmeq8b`, `evalCmltZero8b`, `evalUmaxv8b`,
    and `rbit64`/`clz64` lowest-set-byte-lane extraction for 8-lane SIMD byte scans.
-/

public section

set_option autoImplicit false

namespace VDec.IR

open Arm64

/-- Extract little-endian byte lane `i` (`0 ≤ i < 8`) from a 64-bit word. -/
@[expose] def byteLane64 (w : BitVec 64) (i : Nat) : BitVec 8 :=
  (w >>> (i * 8)).truncate 8

/-- Pack 8 per-lane booleans into an 8-bit lane mask (`bit i = p i`). -/
@[expose] def packMask8 (p : Nat → Bool) : BitVec 8 :=
  (if p 0 then 0x01#8 else 0#8) |||
  (if p 1 then 0x02#8 else 0#8) |||
  (if p 2 then 0x04#8 else 0#8) |||
  (if p 3 then 0x08#8 else 0#8) |||
  (if p 4 then 0x10#8 else 0#8) |||
  (if p 5 then 0x20#8 else 0#8) |||
  (if p 6 then 0x40#8 else 0#8) |||
  (if p 7 then 0x80#8 else 0#8)

/-- Expand an 8-bit lane mask into an 8-byte word where lane `i` is `0xff` iff bit `i` is set. -/
@[expose] def expandByteMask (m : BitVec 8) : BitVec 64 :=
  (if m.getLsbD 0 then 0x00000000000000ff#64 else 0#64) |||
  (if m.getLsbD 1 then 0x000000000000ff00#64 else 0#64) |||
  (if m.getLsbD 2 then 0x0000000000ff0000#64 else 0#64) |||
  (if m.getLsbD 3 then 0x00000000ff000000#64 else 0#64) |||
  (if m.getLsbD 4 then 0x000000ff00000000#64 else 0#64) |||
  (if m.getLsbD 5 then 0x0000ff0000000000#64 else 0#64) |||
  (if m.getLsbD 6 then 0x00ff000000000000#64 else 0#64) |||
  (if m.getLsbD 7 then 0xff00000000000000#64 else 0#64)

/-- Extensionality for `packMask8` on lanes `0..7`. -/
theorem packMask8_congr {p q : Nat → Bool} (h : ∀ i < 8, p i = q i) :
    packMask8 p = packMask8 q := by
  simp only [packMask8, h 0 (by omega), h 1 (by omega), h 2 (by omega), h 3 (by omega),
    h 4 (by omega), h 5 (by omega), h 6 (by omega), h 7 (by omega)]

/-- Bit `i < 8` of `packMask8 p` equals `p i`. -/
theorem packMask8_getLsbD (p : Nat → Bool) {i : Nat} (hi : i < 8) :
    (packMask8 p).getLsbD i = p i := by
  have hbit : ∀ (b : Bool) (c : BitVec 8) (j : Nat),
      (if b then c else 0#8).getLsbD j = (b && c.getLsbD j) := by
    intro b c j; cases b <;> simp
  unfold packMask8
  have hi_cases : i = 0 ∨ i = 1 ∨ i = 2 ∨ i = 3 ∨ i = 4 ∨ i = 5 ∨ i = 6 ∨ i = 7 := by omega
  rcases hi_cases with rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl <;>
    (simp only [BitVec.getLsbD_or, hbit]; simp)

/-- `packMask8 p = 0#8` iff `p i = false` for all `i < 8`. -/
theorem packMask8_eq_zero_iff (p : Nat → Bool) :
    packMask8 p = 0#8 ↔ ∀ i < 8, p i = false := by
  constructor
  · intro h i hi
    have hb := congrArg (fun x => x.getLsbD i) h
    rw [packMask8_getLsbD p hi] at hb
    simpa using hb
  · intro h
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    rw [packMask8_getLsbD p hi, h i hi]; simp

/-- `evalUmaxv8b` on an expanded 8-byte mask: bit 0 of the 32-bit `fmov w, s` result is set iff
    the 8-bit mask is nonzero. -/
theorem evalUmaxv8b_expandByteMask_bit0_iff (m8 : BitVec 8) :
    ((evalUmaxv8b ((expandByteMask m8).zeroExtend 128)).truncate 32).getLsbD 0 = true ↔
      m8 ≠ 0#8 := by
  have h : ∀ b : BitVec 8,
      ((evalUmaxv8b ((expandByteMask b).zeroExtend 128)).truncate 32).getLsbD 0 = (b != 0#8) := by
    decide +kernel
  rw [h m8]; simp

/-- Zero-extended 64-bit variant matching `fmov w, s` followed by `tbnz w, #0` (`.bitOne64`). -/
theorem evalUmaxv8b_expandByteMask_zext64_bit0 (m8 : BitVec 8) :
    (((evalUmaxv8b ((expandByteMask m8).zeroExtend 128)).truncate 32).zeroExtend 64).getLsbD 0 =
      (m8 != 0#8) := by
  have h : ∀ b : BitVec 8,
      (((evalUmaxv8b ((expandByteMask b).zeroExtend 128)).truncate 32).zeroExtend 64).getLsbD 0 =
        (b != 0#8) := by
    decide +kernel
  exact h m8

/-- Sign-extended byte tested at bit 31 via 64-bit `tbz w, #31` (`.bitZero64 ... 31`) equals the
    sign bit (bit 7) of the byte. -/
theorem signExtend32_zext64_getLsbD_31 (b : BitVec 8) :
    ((b.signExtend 32).zeroExtend 64).getLsbD 31 = b.getLsbD 7 := by
  have h : ∀ x : BitVec 8, ((x.signExtend 32).zeroExtend 64).getLsbD 31 = x.getLsbD 7 := by
    decide +kernel
  exact h b

/-- `signExtend32` bit 31 equals byte bit 7. -/
theorem signExtend32_getLsbD_31 (b : BitVec 8) :
    (b.signExtend 32).getLsbD 31 = b.getLsbD 7 := by
  have h : ∀ x : BitVec 8, (x.signExtend 32).getLsbD 31 = x.getLsbD 7 := by decide
  exact h b

/-- For an 8-bit mask `m8`, `(expandByteMask m8 &&& 0x8080808080808080#64) = 0#64 ↔ m8 = 0#8`. -/
theorem expandByteMask_and_msb_eq_zero_iff (m8 : BitVec 8) :
    (expandByteMask m8 &&& 0x8080808080808080#64) = 0#64 ↔ m8 = 0#8 := by
  have h : ∀ b : BitVec 8,
      ((expandByteMask b &&& 0x8080808080808080#64) == 0#64) = (b == 0#8) := by
    decide +kernel
  have hb := h m8
  constructor <;> intro hm
  · have : (m8 == 0#8) = true := by rw [← hb, hm]; rfl
    exact beq_iff_eq.mp this
  · subst hm; exact beq_iff_eq.mp (by rw [hb]; rfl)

/-- `expandByteMask m8 = 0#64 ↔ m8 = 0#8`. -/
theorem expandByteMask_eq_zero_iff (m8 : BitVec 8) :
    expandByteMask m8 = 0#64 ↔ m8 = 0#8 := by
  have h : ∀ b : BitVec 8, (expandByteMask b == 0#64) = (b == 0#8) := by decide +kernel
  have hb := h m8
  constructor <;> intro hm
  · have : (m8 == 0#8) = true := by rw [← hb, hm]; rfl
    exact beq_iff_eq.mp this
  · subst hm; exact beq_iff_eq.mp (by rw [hb]; rfl)

/-! ## Fast Kernel-Reducible `rbit64` / `clz64` Mirrors & Bit-Scan Lemmas -/

private def rbit64Aux (bv : BitVec 64) : List Nat → BitVec 64 → BitVec 64
  | [], acc => acc
  | i :: is, acc =>
      rbit64Aux bv is (if bv.getLsbD i then acc ||| (1#64 <<< (63 - i)) else acc)

private def rbit64Fast (bv : BitVec 64) : BitVec 64 :=
  rbit64Aux bv (List.range' 0 64 1) 0#64

private theorem rbit64Fast_eq_reverseBits (bv : BitVec 64) :
    Arm64.reverseBits bv = rbit64Fast bv := by
  unfold Arm64.reverseBits rbit64Fast
  let body : Nat → BitVec 64 → Id (ForInStep (BitVec 64)) := fun i acc =>
    if bv.getLsbD i = true then
      Pure.pure (ForInStep.yield (acc ||| (BitVec.ofNat 64 1 <<< (64 - 1 - i))))
    else
      Pure.pure (ForInStep.yield acc)
  have hstep : ∀ (is : List Nat) (acc : BitVec 64),
      forIn (m := Id) is acc body = rbit64Aux bv is acc := by
    intro is
    induction is with
    | nil => intro acc; rfl
    | cons i is ih =>
      intro acc
      simp only [List.forIn_cons, body, rbit64Aux]
      by_cases hb : bv.getLsbD i = true
      · simp [hb]; exact ih _
      · simp [hb]; exact ih _
  change Id.run (forIn (m := Id) [0:64] (0 : BitVec 64) body) = rbit64Aux bv (List.range' 0 64 1) 0#64
  rw [Std.Legacy.Range.forIn_eq_forIn_range']
  exact hstep (List.range' 0 64 1) 0#64

private def clz64Loop (bv : BitVec 64) : Nat → Nat
  | 0 => 64
  | k' + 1 => if bv.getLsbD k' then 63 - k' else clz64Loop bv k'

private def clz64Fast (bv : BitVec 64) : Nat :=
  clz64Loop bv 64

private theorem clz64Fast_eq_countLeadingZeros (bv : BitVec 64) :
    Arm64.countLeadingZeros bv = clz64Fast bv := by
  have h : ∀ k, Arm64.countLeadingZeros.loop bv k = clz64Loop bv k := by
    intro k; induction k with
    | zero => rfl
    | succ k ih =>
      simp only [Arm64.countLeadingZeros.loop, clz64Loop]
      split <;> simp [ih]
  exact h 64

/-- Lowest set lane index `(BitVec.ofNat 64 (clz (rbit mask)) >>> 3).toNat` for a non-zero
    full 8-byte mask (`expandByteMask m8`): returns the smallest `lane < 8` with
    `m8.getLsbD lane = true`. -/
theorem rbit_clz_lsr3_expandByteMask_spec (m8 : BitVec 8) (hne : m8 ≠ 0#8) :
    let lane := (BitVec.ofNat 64 (Arm64.countLeadingZeros (Arm64.reverseBits (expandByteMask m8))) >>> 3).toNat
    lane < 8 ∧ m8.getLsbD lane = true ∧ ∀ j < lane, m8.getLsbD j = false := by
  simp only [rbit64Fast_eq_reverseBits, clz64Fast_eq_countLeadingZeros]
  have hall : ∀ b : BitVec 8, b != 0#8 →
      let lane := (BitVec.ofNat 64 (clz64Fast (rbit64Fast (expandByteMask b))) >>> 3).toNat
      decide (lane < 8) && b.getLsbD lane &&
        (List.range lane).all (fun j => !b.getLsbD j) = true := by
    decide +kernel
  have h := hall m8 (bne_iff_ne.mpr hne)
  simp only [Bool.and_eq_true, decide_eq_true_eq, List.all_eq_true, List.mem_range,
    Bool.not_eq_true'] at h
  exact ⟨h.1.1, h.1.2, h.2⟩

/-- Same lowest-set-lane specification for an MSB-filtered 8-byte match mask
    `mask = expandByteMask m8 &&& 0x8080808080808080#64`, plus clearing the lowest set bit
    `((mask - 1#64) &&& mask)` clears exactly bit `lane` of `m8`. -/
theorem rbit_clz_lsr3_msbMask_spec (m8 : BitVec 8) (hne : m8 ≠ 0#8) :
    let mask := expandByteMask m8 &&& 0x8080808080808080#64
    let lane := (BitVec.ofNat 64 (Arm64.countLeadingZeros (Arm64.reverseBits mask)) >>> 3).toNat
    lane < 8 ∧ m8.getLsbD lane = true ∧
      (∀ j < lane, m8.getLsbD j = false) ∧
      ((mask - 1#64) &&& mask) =
        expandByteMask (m8 &&& ~~~(1#8 <<< lane)) &&& 0x8080808080808080#64 := by
  simp only [rbit64Fast_eq_reverseBits, clz64Fast_eq_countLeadingZeros]
  have hall : ∀ b : BitVec 8, b != 0#8 →
      let mask := expandByteMask b &&& 0x8080808080808080#64
      let lane := (BitVec.ofNat 64 (clz64Fast (rbit64Fast mask)) >>> 3).toNat
      decide (lane < 8) && b.getLsbD lane &&
        (List.range lane).all (fun j => !b.getLsbD j) &&
        (((mask - 1#64) &&& mask) ==
          (expandByteMask (b &&& ~~~(1#8 <<< lane)) &&& 0x8080808080808080#64)) = true := by
    decide +kernel
  have h := hall m8 (bne_iff_ne.mpr hne)
  simp only [Bool.and_eq_true, decide_eq_true_eq, List.all_eq_true, List.mem_range,
    Bool.not_eq_true', beq_iff_eq] at h
  exact ⟨h.1.1.1, h.1.1.2, h.1.2, h.2⟩

/-! ## Generic 8-Byte NEON Lane Comparisons (`evalCmeq8b`, `evalCmltZero8b`) -/

private theorem mask0xff128_getLsbD {j : Nat} (hj : j < 128) :
    (0xff#128 : BitVec 128).getLsbD j = decide (j < 8) := by
  have hall : ∀ k : Fin 128, (0xff#128 : BitVec 128).getLsbD k.val = decide (k.val < 8) := by
    decide +kernel
  exact hall ⟨j, hj⟩

private theorem byteLane64_eq_mask_128 (w : BitVec 64) {i : Nat} (hi : i < 8) :
    ((w.zeroExtend 128 >>> (i * 8)) &&& 0xff#128) = (byteLane64 w i).zeroExtend 128 := by
  apply BitVec.eq_of_getLsbD_eq; intro j hj
  unfold byteLane64
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_setWidth,
    mask0xff128_getLsbD hj]
  by_cases hj8 : j < 8
  · have hlt : i * 8 + j < 64 := by omega
    have hlt128 : i * 8 + j < 128 := by omega
    simp [hj, hj8, hlt, hlt128]
  · simp [hj8]

private theorem evalDup8b_lane (b32 : BitVec 32) {i : Nat} (hi : i < 8) :
    ((evalDup8b b32 >>> (i * 8)) &&& 0xff#128) = (b32.truncate 8).zeroExtend 128 := by
  have hall : ∀ (b : BitVec 8) (k : Fin 8),
      ((evalDup8bAux 8 (b.zeroExtend 128) 0#128 >>> (k.val * 8)) &&& 0xff#128) =
        b.zeroExtend 128 := by
    decide +kernel
  exact hall (b32.truncate 8) ⟨i, hi⟩

private theorem zipSimdLanes_false_8_unroll (vn vm : BitVec 128)
    (f : BitVec 128 → BitVec 128 → BitVec 128) :
    Arm64.zipSimdLanes false 8 vn vm f =
      let lane (i : Nat) : BitVec 128 :=
        ((f ((vn >>> (i * 8)) &&& 0xff#128) ((vm >>> (i * 8)) &&& 0xff#128)) &&& 0xff#128) <<< (i * 8)
      lane 0 ||| lane 1 ||| lane 2 ||| lane 3 ||| lane 4 ||| lane 5 ||| lane 6 ||| lane 7 := by
  unfold Arm64.zipSimdLanes
  simp only [Bool.false_eq_true, ↓reduceIte]
  let mask : BitVec 128 := (1#128 <<< 8) - 1#128
  have hmask : mask = 0xff#128 := by decide
  let step (i : Nat) (acc : BitVec 128) : BitVec 128 :=
    acc ||| (((f ((vn >>> (i * 8)) &&& mask) ((vm >>> (i * 8)) &&& mask)) &&& mask) <<< (i * 8))
  let body : Nat → BitVec 128 → Id (ForInStep (BitVec 128)) :=
    fun i acc => Pure.pure (ForInStep.yield (step i acc))
  have hstep : ∀ (i : Nat) (is : List Nat) (acc : BitVec 128),
      forIn (m := Id) (i :: is) acc body = forIn (m := Id) is (step i acc) body := by
    intro i is acc; simp [body]
  change Id.run (forIn (m := Id) [0:8] 0#128 body) = _
  rw [Std.Legacy.Range.forIn_eq_forIn_range']
  change forIn (m := Id) [0, 1, 2, 3, 4, 5, 6, 7] 0#128 body = _
  rw [hstep, hstep, hstep, hstep, hstep, hstep, hstep, hstep]
  change step 7 (step 6 (step 5 (step 4 (step 3 (step 2 (step 1 (step 0 0#128))))))) = _
  simp only [step, hmask, BitVec.zero_or]

private theorem mapSimdLanes_false_8_unroll (vn : BitVec 128)
    (f : BitVec 128 → BitVec 128) :
    Arm64.mapSimdLanes false 8 vn f =
      let lane (i : Nat) : BitVec 128 :=
        ((f ((vn >>> (i * 8)) &&& 0xff#128)) &&& 0xff#128) <<< (i * 8)
      lane 0 ||| lane 1 ||| lane 2 ||| lane 3 ||| lane 4 ||| lane 5 ||| lane 6 ||| lane 7 := by
  unfold Arm64.mapSimdLanes
  simp only [Bool.false_eq_true, ↓reduceIte]
  let mask : BitVec 128 := (1#128 <<< 8) - 1#128
  have hmask : mask = 0xff#128 := by decide
  let step (i : Nat) (acc : BitVec 128) : BitVec 128 :=
    acc ||| (((f ((vn >>> (i * 8)) &&& mask)) &&& mask) <<< (i * 8))
  let body : Nat → BitVec 128 → Id (ForInStep (BitVec 128)) :=
    fun i acc => Pure.pure (ForInStep.yield (step i acc))
  have hstep : ∀ (i : Nat) (is : List Nat) (acc : BitVec 128),
      forIn (m := Id) (i :: is) acc body = forIn (m := Id) is (step i acc) body := by
    intro i is acc; simp [body]
  change Id.run (forIn (m := Id) [0:8] 0#128 body) = _
  rw [Std.Legacy.Range.forIn_eq_forIn_range']
  change forIn (m := Id) [0, 1, 2, 3, 4, 5, 6, 7] 0#128 body = _
  rw [hstep, hstep, hstep, hstep, hstep, hstep, hstep, hstep]
  change step 7 (step 6 (step 5 (step 4 (step 3 (step 2 (step 1 (step 0 0#128))))))) = _
  simp only [step, hmask, BitVec.zero_or]

private theorem expandByteMask_packMask8_zext128 (p : Nat → Bool) :
    (expandByteMask (packMask8 p)).zeroExtend 128 =
      ((if p 0 then 0xff#128 else 0#128) <<< 0) |||
      ((if p 1 then 0xff#128 else 0#128) <<< 8) |||
      ((if p 2 then 0xff#128 else 0#128) <<< 16) |||
      ((if p 3 then 0xff#128 else 0#128) <<< 24) |||
      ((if p 4 then 0xff#128 else 0#128) <<< 32) |||
      ((if p 5 then 0xff#128 else 0#128) <<< 40) |||
      ((if p 6 then 0xff#128 else 0#128) <<< 48) |||
      ((if p 7 then 0xff#128 else 0#128) <<< 56) := by
  unfold expandByteMask
  simp only [packMask8_getLsbD p (by omega : 0 < 8), packMask8_getLsbD p (by omega : 1 < 8),
    packMask8_getLsbD p (by omega : 2 < 8), packMask8_getLsbD p (by omega : 3 < 8),
    packMask8_getLsbD p (by omega : 4 < 8), packMask8_getLsbD p (by omega : 5 < 8),
    packMask8_getLsbD p (by omega : 6 < 8), packMask8_getLsbD p (by omega : 7 < 8)]
  have h : ∀ (b0 b1 b2 b3 b4 b5 b6 b7 : Bool),
      ((if b0 then 0x00000000000000ff#64 else 0#64) |||
       (if b1 then 0x000000000000ff00#64 else 0#64) |||
       (if b2 then 0x0000000000ff0000#64 else 0#64) |||
       (if b3 then 0x00000000ff000000#64 else 0#64) |||
       (if b4 then 0x000000ff00000000#64 else 0#64) |||
       (if b5 then 0x0000ff0000000000#64 else 0#64) |||
       (if b6 then 0x00ff000000000000#64 else 0#64) |||
       (if b7 then 0xff00000000000000#64 else 0#64)).zeroExtend 128 =
      ((if b0 then 0xff#128 else 0#128) <<< 0) |||
      ((if b1 then 0xff#128 else 0#128) <<< 8) |||
      ((if b2 then 0xff#128 else 0#128) <<< 16) |||
      ((if b3 then 0xff#128 else 0#128) <<< 24) |||
      ((if b4 then 0xff#128 else 0#128) <<< 32) |||
      ((if b5 then 0xff#128 else 0#128) <<< 40) |||
      ((if b6 then 0xff#128 else 0#128) <<< 48) |||
      ((if b7 then 0xff#128 else 0#128) <<< 56) := by
    decide +kernel
  exact h (p 0) (p 1) (p 2) (p 3) (p 4) (p 5) (p 6) (p 7)

private theorem zext128_beq_iff (a b : BitVec 8) :
    (a.zeroExtend 128 == b.zeroExtend 128) = (a == b) := by
  by_cases h : a = b
  · subst h; simp
  · have hne : a.zeroExtend 128 ≠ b.zeroExtend 128 := by
      intro heq; apply h; apply BitVec.eq_of_toNat_eq
      have := congrArg BitVec.toNat heq
      simp only [BitVec.toNat_setWidth] at this
      have ha : a.toNat < 2 ^ 128 := Nat.lt_trans a.isLt (by omega)
      have hb : b.toNat < 2 ^ 128 := Nat.lt_trans b.isLt (by omega)
      rwa [Nat.mod_eq_of_lt ha, Nat.mod_eq_of_lt hb] at this
    rw [beq_eq_false_iff_ne.mpr h, beq_eq_false_iff_ne.mpr hne]

private theorem ite_ff_and_ff (b : Bool) :
    ((if b then 0xff#128 else 0#128) &&& 0xff#128) = (if b then 0xff#128 else 0#128) := by
  cases b <;> decide

/-- `CMEQ Vd.8B, Vn.8B, DUP(b32)` produces the expanded byte mask of lanes matching `b32.truncate 8`. -/
theorem evalCmeq8b_dup8b_eq (w : BitVec 64) (b32 : BitVec 32) :
    evalCmeq8b (w.zeroExtend 128) (evalDup8b b32) =
      (expandByteMask (packMask8 (fun i => byteLane64 w i == b32.truncate 8))).zeroExtend 128 := by
  unfold evalCmeq8b
  rw [zipSimdLanes_false_8_unroll, expandByteMask_packMask8_zext128]
  simp only [byteLane64_eq_mask_128 w (by omega : 0 < 8),
    byteLane64_eq_mask_128 w (by omega : 1 < 8), byteLane64_eq_mask_128 w (by omega : 2 < 8),
    byteLane64_eq_mask_128 w (by omega : 3 < 8), byteLane64_eq_mask_128 w (by omega : 4 < 8),
    byteLane64_eq_mask_128 w (by omega : 5 < 8), byteLane64_eq_mask_128 w (by omega : 6 < 8),
    byteLane64_eq_mask_128 w (by omega : 7 < 8),
    evalDup8b_lane b32 (by omega : 0 < 8), evalDup8b_lane b32 (by omega : 1 < 8),
    evalDup8b_lane b32 (by omega : 2 < 8), evalDup8b_lane b32 (by omega : 3 < 8),
    evalDup8b_lane b32 (by omega : 4 < 8), evalDup8b_lane b32 (by omega : 5 < 8),
    evalDup8b_lane b32 (by omega : 6 < 8), evalDup8b_lane b32 (by omega : 7 < 8),
    zext128_beq_iff, ite_ff_and_ff]

/-- `CMEQ Vd.8B, Vn.8B, 0xff..ff` produces the expanded byte mask of `0xff` lanes. -/
theorem evalCmeq8b_allFF_eq (w : BitVec 64) :
    evalCmeq8b (w.zeroExtend 128) 0xffffffffffffffffffffffffffffffff#128 =
      (expandByteMask (packMask8 (fun i => byteLane64 w i == 0xff#8))).zeroExtend 128 := by
  have hall : ∀ i : Fin 8,
      ((0xffffffffffffffffffffffffffffffff#128 : BitVec 128) >>> (i.val * 8)) &&& 0xff#128 =
        (0xff#8).zeroExtend 128 := by decide
  unfold evalCmeq8b
  rw [zipSimdLanes_false_8_unroll, expandByteMask_packMask8_zext128]
  simp only [byteLane64_eq_mask_128 w (by omega : 0 < 8),
    byteLane64_eq_mask_128 w (by omega : 1 < 8), byteLane64_eq_mask_128 w (by omega : 2 < 8),
    byteLane64_eq_mask_128 w (by omega : 3 < 8), byteLane64_eq_mask_128 w (by omega : 4 < 8),
    byteLane64_eq_mask_128 w (by omega : 5 < 8), byteLane64_eq_mask_128 w (by omega : 6 < 8),
    byteLane64_eq_mask_128 w (by omega : 7 < 8),
    hall ⟨0, by omega⟩, hall ⟨1, by omega⟩, hall ⟨2, by omega⟩, hall ⟨3, by omega⟩,
    hall ⟨4, by omega⟩, hall ⟨5, by omega⟩, hall ⟨6, by omega⟩, hall ⟨7, by omega⟩,
    zext128_beq_iff, ite_ff_and_ff]

/-- `CMLT Vd.8B, Vn.8B, #0` produces the expanded byte mask of negative (MSB-set) byte lanes. -/
theorem evalCmltZero8b_eq (w : BitVec 64) :
    evalCmltZero8b (w.zeroExtend 128) =
      (expandByteMask (packMask8 (fun i => (byteLane64 w i).getLsbD 7))).zeroExtend 128 := by
  have hbit7 : ∀ b : BitVec 8, (b.zeroExtend 128).getLsbD 7 = b.getLsbD 7 := by
    intro b; simp
  unfold evalCmltZero8b
  rw [mapSimdLanes_false_8_unroll, expandByteMask_packMask8_zext128]
  simp only [byteLane64_eq_mask_128 w (by omega : 0 < 8),
    byteLane64_eq_mask_128 w (by omega : 1 < 8), byteLane64_eq_mask_128 w (by omega : 2 < 8),
    byteLane64_eq_mask_128 w (by omega : 3 < 8), byteLane64_eq_mask_128 w (by omega : 4 < 8),
    byteLane64_eq_mask_128 w (by omega : 5 < 8), byteLane64_eq_mask_128 w (by omega : 6 < 8),
    byteLane64_eq_mask_128 w (by omega : 7 < 8),
    hbit7, ite_ff_and_ff]

end VDec.IR
