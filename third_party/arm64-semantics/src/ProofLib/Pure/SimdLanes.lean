/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Pure
public import ProofLib.Pure.Bytes

/-!
# Pure 128-Bit SIMD Lane Extraction, Permutes, and Fixed-Point Arithmetic (`ProofLib.Pure.SimdLanes`)

- **Layer / Role**: Untrusted pure proof library (`ProofLib.Pure`, `Init` + `Arm64.Trusted.Pure` +
  `ProofLib.Pure.Bytes` only, enforced by `pure-import-boundary`).
- **Purpose**: Pure `BitVec 128` lane extraction and packing across `8x16`, `16x8`, `32x4`, and
  `64x2` vector geometries, extensionality and little-endian 16-byte memory bridges to
  `Arm64.leBytes128` / `Arm64.word128OfBytesLE`, lane-wise arithmetic/bitwise/shift combinators,
  `ZIP1`/`ZIP2`/`UZP1`/`UZP2`/`TRN1`/`TRN2` permutes, `TBL`/`TBX` byte table lookups, `REV64`
  in-doubleword reversals, `EXT` byte-pair extraction, and signed saturating doubling multiply-high
  (`sqdmulh16`/`sqrdmulh16`, `sqdmulh32`/`sqrdmulh32`) non-saturation theorems for 128-bit SIMD
  lane extraction and fixed-point lane arithmetic.
-/

public section

namespace Carbon.Pure

/-! ## Lane Extraction (`8x16`, `16x8`, `32x4`, `64x2`) -/

/-- Extract 8-bit lane `i` (`0 ≤ i < 16`, or `0#8` when `16 ≤ i`) from a 128-bit SIMD vector. -/
@[expose] def lane8 (v : BitVec 128) (i : Nat) : BitVec 8 :=
  (v >>> (i * 8)).setWidth 8

/-- Extract 16-bit lane `i` (`0 ≤ i < 8`, or `0#16` when `8 ≤ i`) from a 128-bit SIMD vector. -/
@[expose] def lane16 (v : BitVec 128) (i : Nat) : BitVec 16 :=
  (v >>> (i * 16)).setWidth 16

/-- Extract 32-bit lane `i` (`0 ≤ i < 4`, or `0#32` when `4 ≤ i`) from a 128-bit SIMD vector. -/
@[expose] def lane32 (v : BitVec 128) (i : Nat) : BitVec 32 :=
  (v >>> (i * 32)).setWidth 32

/-- Extract 64-bit lane `i` (`0 ≤ i < 2`, or `0#64` when `2 ≤ i`) from a 128-bit SIMD vector. -/
@[expose] def lane64 (v : BitVec 128) (i : Nat) : BitVec 64 :=
  (v >>> (i * 64)).setWidth 64

/-- Extract signed two's-complement 8-bit lane `i` as an `Int` (`[-128, 127]`). -/
@[expose] def sLane8 (v : BitVec 128) (i : Nat) : Int :=
  (lane8 v i).toInt

/-- Extract signed two's-complement 16-bit lane `i` as an `Int` (`[-32768, 32767]`). -/
@[expose] def sLane16 (v : BitVec 128) (i : Nat) : Int :=
  (lane16 v i).toInt

/-- Extract signed two's-complement 32-bit lane `i` as an `Int` (`[-2^31, 2^31 - 1]`). -/
@[expose] def sLane32 (v : BitVec 128) (i : Nat) : Int :=
  (lane32 v i).toInt

/-- Extract signed two's-complement 64-bit lane `i` as an `Int` (`[-2^63, 2^63 - 1]`). -/
@[expose] def sLane64 (v : BitVec 128) (i : Nat) : Int :=
  (lane64 v i).toInt

/-! ### Bit-Level Characterization and Basic Properties of `lane*` -/

theorem getLsbD_lane8 (v : BitVec 128) (i k : Nat) (hk : k < 8) :
    (lane8 v i).getLsbD k = v.getLsbD (i * 8 + k) := by
  simp [lane8, hk]

theorem getLsbD_lane16 (v : BitVec 128) (i k : Nat) (hk : k < 16) :
    (lane16 v i).getLsbD k = v.getLsbD (i * 16 + k) := by
  simp [lane16, hk]

theorem getLsbD_lane32 (v : BitVec 128) (i k : Nat) (hk : k < 32) :
    (lane32 v i).getLsbD k = v.getLsbD (i * 32 + k) := by
  simp [lane32, hk]

theorem getLsbD_lane64 (v : BitVec 128) (i k : Nat) (hk : k < 64) :
    (lane64 v i).getLsbD k = v.getLsbD (i * 64 + k) := by
  simp [lane64, hk]

theorem lane8_eq_extractLsb' (v : BitVec 128) (i : Nat) :
    lane8 v i = v.extractLsb' (i * 8) 8 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane8, hk]

theorem lane16_eq_extractLsb' (v : BitVec 128) (i : Nat) :
    lane16 v i = v.extractLsb' (i * 16) 16 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane16, hk]

theorem lane32_eq_extractLsb' (v : BitVec 128) (i : Nat) :
    lane32 v i = v.extractLsb' (i * 32) 32 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane32, hk]

theorem lane64_eq_extractLsb' (v : BitVec 128) (i : Nat) :
    lane64 v i = v.extractLsb' (i * 64) 64 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane64, hk]

@[simp] theorem lane8_zero (i : Nat) : lane8 0#128 i = 0#8 := by
  simp [lane8]

@[simp] theorem lane16_zero (i : Nat) : lane16 0#128 i = 0#16 := by
  simp [lane16]

@[simp] theorem lane32_zero (i : Nat) : lane32 0#128 i = 0#32 := by
  simp [lane32]

@[simp] theorem lane64_zero (i : Nat) : lane64 0#128 i = 0#64 := by
  simp [lane64]

theorem lane8_of_ge (v : BitVec 128) {i : Nat} (hi : 16 ≤ i) : lane8 v i = 0#8 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane8 v i k hk]
  simp [BitVec.getLsbD_of_ge v (i * 8 + k) (by omega)]

theorem lane16_of_ge (v : BitVec 128) {i : Nat} (hi : 8 ≤ i) : lane16 v i = 0#16 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane16 v i k hk]
  simp [BitVec.getLsbD_of_ge v (i * 16 + k) (by omega)]

theorem lane32_of_ge (v : BitVec 128) {i : Nat} (hi : 4 ≤ i) : lane32 v i = 0#32 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane32 v i k hk]
  simp [BitVec.getLsbD_of_ge v (i * 32 + k) (by omega)]

theorem lane64_of_ge (v : BitVec 128) {i : Nat} (hi : 2 ≤ i) : lane64 v i = 0#64 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane64 v i k hk]
  simp [BitVec.getLsbD_of_ge v (i * 64 + k) (by omega)]

theorem sLane8_bounds (v : BitVec 128) (i : Nat) :
    -128 ≤ sLane8 v i ∧ sLane8 v i < 128 :=
  ⟨BitVec.le_toInt (lane8 v i), BitVec.toInt_lt⟩

theorem sLane16_bounds (v : BitVec 128) (i : Nat) :
    -32768 ≤ sLane16 v i ∧ sLane16 v i < 32768 :=
  ⟨BitVec.le_toInt (lane16 v i), BitVec.toInt_lt⟩

theorem sLane32_bounds (v : BitVec 128) (i : Nat) :
    -2147483648 ≤ sLane32 v i ∧ sLane32 v i < 2147483648 :=
  ⟨BitVec.le_toInt (lane32 v i), BitVec.toInt_lt⟩

theorem sLane64_bounds (v : BitVec 128) (i : Nat) :
    -(2 ^ 63 : Int) ≤ sLane64 v i ∧ sLane64 v i < (2 ^ 63 : Int) :=
  ⟨BitVec.le_toInt (lane64 v i), BitVec.toInt_lt⟩

/-! ### Cross-Width Lane Decomposition -/

theorem lane16_eq_append_lane8 (v : BitVec 128) (i : Nat) :
    lane16 v i = lane8 v (2 * i + 1) ++ lane8 v (2 * i) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane16 v i k hk, BitVec.getLsbD_append]
  by_cases hk8 : k < 8
  · simp only [hk8, ↓reduceIte]
    rw [getLsbD_lane8 v (2 * i) k hk8]
    congr 1; omega
  · have hk' : k - 8 < 8 := by omega
    simp only [hk8, ↓reduceIte]
    rw [getLsbD_lane8 v (2 * i + 1) (k - 8) hk']
    congr 1; omega

theorem lane32_eq_append_lane16 (v : BitVec 128) (i : Nat) :
    lane32 v i = lane16 v (2 * i + 1) ++ lane16 v (2 * i) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane32 v i k hk, BitVec.getLsbD_append]
  by_cases hk16 : k < 16
  · simp only [hk16, ↓reduceIte]
    rw [getLsbD_lane16 v (2 * i) k hk16]
    congr 1; omega
  · have hk' : k - 16 < 16 := by omega
    simp only [hk16, ↓reduceIte]
    rw [getLsbD_lane16 v (2 * i + 1) (k - 16) hk']
    congr 1; omega

theorem lane64_eq_append_lane32 (v : BitVec 128) (i : Nat) :
    lane64 v i = lane32 v (2 * i + 1) ++ lane32 v (2 * i) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane64 v i k hk, BitVec.getLsbD_append]
  by_cases hk32 : k < 32
  · simp only [hk32, ↓reduceIte]
    rw [getLsbD_lane32 v (2 * i) k hk32]
    congr 1; omega
  · have hk' : k - 32 < 32 := by omega
    simp only [hk32, ↓reduceIte]
    rw [getLsbD_lane32 v (2 * i + 1) (k - 32) hk']
    congr 1; omega

@[simp] theorem append_lane64 (v : BitVec 128) :
    lane64 v 1 ++ lane64 v 0 = v := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_append]
  by_cases hk64 : k < 64
  · simp only [hk64, ↓reduceIte]
    rw [getLsbD_lane64 v 0 k hk64]
    simp
  · have hk' : k - 64 < 64 := by omega
    simp only [hk64, ↓reduceIte]
    rw [getLsbD_lane64 v 1 (k - 64) hk']
    congr 1; omega

/-! ### Lane Extensionality -/

theorem eq_of_lane8_eq {u v : BitVec 128} (h : ∀ i < 16, lane8 u i = lane8 v i) : u = v := by
  apply BitVec.eq_of_getLsbD_eq
  intro b hb
  have hi : b / 8 < 16 := by omega
  have hk : b % 8 < 8 := by omega
  have hdecomp : (b / 8) * 8 + b % 8 = b := by omega
  have heq := congrArg (fun x => x.getLsbD (b % 8)) (h (b / 8) hi)
  rwa [getLsbD_lane8 u (b / 8) (b % 8) hk, getLsbD_lane8 v (b / 8) (b % 8) hk, hdecomp] at heq

theorem eq_of_lane16_eq {u v : BitVec 128} (h : ∀ i < 8, lane16 u i = lane16 v i) : u = v := by
  apply BitVec.eq_of_getLsbD_eq
  intro b hb
  have hi : b / 16 < 8 := by omega
  have hk : b % 16 < 16 := by omega
  have hdecomp : (b / 16) * 16 + b % 16 = b := by omega
  have heq := congrArg (fun x => x.getLsbD (b % 16)) (h (b / 16) hi)
  rwa [getLsbD_lane16 u (b / 16) (b % 16) hk, getLsbD_lane16 v (b / 16) (b % 16) hk, hdecomp] at heq

theorem eq_of_lane32_eq {u v : BitVec 128} (h : ∀ i < 4, lane32 u i = lane32 v i) : u = v := by
  apply BitVec.eq_of_getLsbD_eq
  intro b hb
  have hi : b / 32 < 4 := by omega
  have hk : b % 32 < 32 := by omega
  have hdecomp : (b / 32) * 32 + b % 32 = b := by omega
  have heq := congrArg (fun x => x.getLsbD (b % 32)) (h (b / 32) hi)
  rwa [getLsbD_lane32 u (b / 32) (b % 32) hk, getLsbD_lane32 v (b / 32) (b % 32) hk, hdecomp] at heq

theorem eq_of_lane64_eq {u v : BitVec 128} (h : ∀ i < 2, lane64 u i = lane64 v i) : u = v := by
  rw [← append_lane64 u, ← append_lane64 v, h 0 (by omega), h 1 (by omega)]

/-! ## Lane Packing (`ofFn*`, `lanes*`, `ofLanes*`) -/

/-- Pack 2 64-bit lanes (`f 0` at LSB, `f 1` at MSB) into a 128-bit SIMD vector. -/
@[expose] def ofFn64 (f : Nat → BitVec 64) : BitVec 128 :=
  f 1 ++ f 0

/-- Pack 4 32-bit lanes (`f 0` at LSB .. `f 3` at MSB) into a 128-bit SIMD vector. -/
@[expose] def ofFn32 (f : Nat → BitVec 32) : BitVec 128 :=
  (f 3 ++ f 2) ++ (f 1 ++ f 0)

/-- Pack 8 16-bit lanes (`f 0` at LSB .. `f 7` at MSB) into a 128-bit SIMD vector. -/
@[expose] def ofFn16 (f : Nat → BitVec 16) : BitVec 128 :=
  ((f 7 ++ f 6) ++ (f 5 ++ f 4)) ++ ((f 3 ++ f 2) ++ (f 1 ++ f 0))

/-- Pack 16 byte lanes (`f 0` at LSB .. `f 15` at MSB) into a 128-bit SIMD vector. -/
@[expose] def ofFn8 (f : Nat → BitVec 8) : BitVec 128 :=
  (((f 15 ++ f 14) ++ (f 13 ++ f 12)) ++ ((f 11 ++ f 10) ++ (f 9 ++ f 8))) ++
  (((f 7 ++ f 6) ++ (f 5 ++ f 4)) ++ ((f 3 ++ f 2) ++ (f 1 ++ f 0)))

/-- Extract all 16 8-bit lanes of `v` in little-endian lane order (`lane8 v 0` .. `lane8 v 15`). -/
@[expose] def lanes8 (v : BitVec 128) : List (BitVec 8) :=
  (List.range 16).map (lane8 v)

/-- Extract all 8 16-bit lanes of `v` in little-endian lane order (`lane16 v 0` .. `lane16 v 7`). -/
@[expose] def lanes16 (v : BitVec 128) : List (BitVec 16) :=
  (List.range 8).map (lane16 v)

/-- Extract all 4 32-bit lanes of `v` in little-endian lane order (`lane32 v 0` .. `lane32 v 3`). -/
@[expose] def lanes32 (v : BitVec 128) : List (BitVec 32) :=
  (List.range 4).map (lane32 v)

/-- Extract both 64-bit lanes of `v` in little-endian lane order (`[lane64 v 0, lane64 v 1]`). -/
@[expose] def lanes64 (v : BitVec 128) : List (BitVec 64) :=
  (List.range 2).map (lane64 v)

/-- Pack up to 16 8-bit lanes from `xs` (zero-padded if `xs.length < 16`) into `BitVec 128`. -/
@[expose] def ofLanes8 (xs : List (BitVec 8)) : BitVec 128 :=
  ofFn8 (fun i => xs.getD i 0#8)

/-- Pack up to 8 16-bit lanes from `xs` (zero-padded if `xs.length < 8`) into `BitVec 128`. -/
@[expose] def ofLanes16 (xs : List (BitVec 16)) : BitVec 128 :=
  ofFn16 (fun i => xs.getD i 0#16)

/-- Pack up to 4 32-bit lanes from `xs` (zero-padded if `xs.length < 4`) into `BitVec 128`. -/
@[expose] def ofLanes32 (xs : List (BitVec 32)) : BitVec 128 :=
  ofFn32 (fun i => xs.getD i 0#32)

/-- Pack up to 2 64-bit lanes from `xs` (zero-padded if `xs.length < 2`) into `BitVec 128`. -/
@[expose] def ofLanes64 (xs : List (BitVec 64)) : BitVec 128 :=
  ofFn64 (fun i => xs.getD i 0#64)

/-- Extract the low `w`-bit half of `hi ++ lo`. -/
theorem append_extract_lo {w : Nat} (hi lo : BitVec w) :
    (hi ++ lo).extractLsb' 0 w = lo := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
  simp [hk]

/-- Extract the high `w`-bit half of `hi ++ lo`. -/
theorem append_extract_hi {w : Nat} (hi lo : BitVec w) :
    (hi ++ lo).extractLsb' w w = hi := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
  have hlt : ¬ (w + k < w) := by omega
  have hsub : w + k - w = k := by omega
  simp [hk, hlt, hsub]

@[simp] theorem lane64_append_zero (hi lo : BitVec 64) :
    lane64 (hi ++ lo) 0 = lo := by
  rw [lane64_eq_extractLsb', Nat.zero_mul, append_extract_lo]

@[simp] theorem lane64_append_one (hi lo : BitVec 64) :
    lane64 (hi ++ lo) 1 = hi := by
  rw [lane64_eq_extractLsb', Nat.one_mul, append_extract_hi]

@[simp] theorem lane64_ofFn64 (f : Nat → BitVec 64) {i : Nat} (hi : i < 2) :
    lane64 (ofFn64 f) i = f i := by
  unfold ofFn64
  match i with
  | 0 => exact lane64_append_zero (f 1) (f 0)
  | 1 => exact lane64_append_one (f 1) (f 0)

@[simp] theorem lane32_ofFn32 (f : Nat → BitVec 32) {i : Nat} (hi : i < 4) :
    lane32 (ofFn32 f) i = f i := by
  have h64 : lane64 (ofFn32 f) (i / 2) = f (2 * (i / 2) + 1) ++ f (2 * (i / 2)) :=
    lane64_ofFn64 (fun j => f (2 * j + 1) ++ f (2 * j)) (by omega)
  rw [lane64_eq_append_lane32] at h64
  by_cases heven : i % 2 = 0
  · have hidx : 2 * (i / 2) = i := by omega
    have hlo := congrArg (fun x => x.extractLsb' 0 32) h64
    rwa [append_extract_lo, append_extract_lo, hidx] at hlo
  · have hidx : 2 * (i / 2) + 1 = i := by omega
    have hhi := congrArg (fun x => x.extractLsb' 32 32) h64
    rwa [append_extract_hi, append_extract_hi, hidx] at hhi

@[simp] theorem lane16_ofFn16 (f : Nat → BitVec 16) {i : Nat} (hi : i < 8) :
    lane16 (ofFn16 f) i = f i := by
  have h32 : lane32 (ofFn16 f) (i / 2) = f (2 * (i / 2) + 1) ++ f (2 * (i / 2)) :=
    lane32_ofFn32 (fun j => f (2 * j + 1) ++ f (2 * j)) (by omega)
  rw [lane32_eq_append_lane16] at h32
  by_cases heven : i % 2 = 0
  · have hidx : 2 * (i / 2) = i := by omega
    have hlo := congrArg (fun x => x.extractLsb' 0 16) h32
    rwa [append_extract_lo, append_extract_lo, hidx] at hlo
  · have hidx : 2 * (i / 2) + 1 = i := by omega
    have hhi := congrArg (fun x => x.extractLsb' 16 16) h32
    rwa [append_extract_hi, append_extract_hi, hidx] at hhi

@[simp] theorem lane8_ofFn8 (f : Nat → BitVec 8) {i : Nat} (hi : i < 16) :
    lane8 (ofFn8 f) i = f i := by
  have h16 : lane16 (ofFn8 f) (i / 2) = f (2 * (i / 2) + 1) ++ f (2 * (i / 2)) :=
    lane16_ofFn16 (fun j => f (2 * j + 1) ++ f (2 * j)) (by omega)
  rw [lane16_eq_append_lane8] at h16
  by_cases heven : i % 2 = 0
  · have hidx : 2 * (i / 2) = i := by omega
    have hlo := congrArg (fun x => x.extractLsb' 0 8) h16
    rwa [append_extract_lo, append_extract_lo, hidx] at hlo
  · have hidx : 2 * (i / 2) + 1 = i := by omega
    have hhi := congrArg (fun x => x.extractLsb' 8 8) h16
    rwa [append_extract_hi, append_extract_hi, hidx] at hhi

@[simp] theorem ofFn8_lane8 (v : BitVec 128) : ofFn8 (lane8 v) = v :=
  eq_of_lane8_eq (fun _ hi => lane8_ofFn8 (lane8 v) hi)

@[simp] theorem ofFn16_lane16 (v : BitVec 128) : ofFn16 (lane16 v) = v :=
  eq_of_lane16_eq (fun _ hi => lane16_ofFn16 (lane16 v) hi)

@[simp] theorem ofFn32_lane32 (v : BitVec 128) : ofFn32 (lane32 v) = v :=
  eq_of_lane32_eq (fun _ hi => lane32_ofFn32 (lane32 v) hi)

@[simp] theorem ofFn64_lane64 (v : BitVec 128) : ofFn64 (lane64 v) = v :=
  eq_of_lane64_eq (fun _ hi => lane64_ofFn64 (lane64 v) hi)

/-! ### `lanes*` / `ofLanes*` Lengths and Roundtrips -/

@[simp] theorem lanes8_length (v : BitVec 128) : (lanes8 v).length = 16 := by
  simp [lanes8]

@[simp] theorem lanes16_length (v : BitVec 128) : (lanes16 v).length = 8 := by
  simp [lanes16]

@[simp] theorem lanes32_length (v : BitVec 128) : (lanes32 v).length = 4 := by
  simp [lanes32]

@[simp] theorem lanes64_length (v : BitVec 128) : (lanes64 v).length = 2 := by
  simp [lanes64]

@[simp] theorem getElem_lanes8 (v : BitVec 128) (i : Nat) (hi : i < (lanes8 v).length) :
    (lanes8 v)[i] = lane8 v i := by
  unfold lanes8 at hi ⊢; simp

@[simp] theorem getElem_lanes16 (v : BitVec 128) (i : Nat) (hi : i < (lanes16 v).length) :
    (lanes16 v)[i] = lane16 v i := by
  unfold lanes16 at hi ⊢; simp

@[simp] theorem getElem_lanes32 (v : BitVec 128) (i : Nat) (hi : i < (lanes32 v).length) :
    (lanes32 v)[i] = lane32 v i := by
  unfold lanes32 at hi ⊢; simp

@[simp] theorem getElem_lanes64 (v : BitVec 128) (i : Nat) (hi : i < (lanes64 v).length) :
    (lanes64 v)[i] = lane64 v i := by
  unfold lanes64 at hi ⊢; simp

@[simp] theorem getD_lanes8 (v : BitVec 128) {i : Nat} (hi : i < 16) :
    (lanes8 v).getD i 0#8 = lane8 v i := by
  rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem (by simp [hi])]
  simp

@[simp] theorem getD_lanes16 (v : BitVec 128) {i : Nat} (hi : i < 8) :
    (lanes16 v).getD i 0#16 = lane16 v i := by
  rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem (by simp [hi])]
  simp

@[simp] theorem getD_lanes32 (v : BitVec 128) {i : Nat} (hi : i < 4) :
    (lanes32 v).getD i 0#32 = lane32 v i := by
  rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem (by simp [hi])]
  simp

@[simp] theorem getD_lanes64 (v : BitVec 128) {i : Nat} (hi : i < 2) :
    (lanes64 v).getD i 0#64 = lane64 v i := by
  rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem (by simp [hi])]
  simp

@[simp] theorem lane8_ofLanes8 (xs : List (BitVec 8)) {i : Nat} (hi : i < 16) :
    lane8 (ofLanes8 xs) i = xs.getD i 0#8 :=
  lane8_ofFn8 (fun k => xs.getD k 0#8) hi

@[simp] theorem lane16_ofLanes16 (xs : List (BitVec 16)) {i : Nat} (hi : i < 8) :
    lane16 (ofLanes16 xs) i = xs.getD i 0#16 :=
  lane16_ofFn16 (fun k => xs.getD k 0#16) hi

@[simp] theorem lane32_ofLanes32 (xs : List (BitVec 32)) {i : Nat} (hi : i < 4) :
    lane32 (ofLanes32 xs) i = xs.getD i 0#32 :=
  lane32_ofFn32 (fun k => xs.getD k 0#32) hi

@[simp] theorem lane64_ofLanes64 (xs : List (BitVec 64)) {i : Nat} (hi : i < 2) :
    lane64 (ofLanes64 xs) i = xs.getD i 0#64 :=
  lane64_ofFn64 (fun k => xs.getD k 0#64) hi

@[simp] theorem ofLanes8_lanes8 (v : BitVec 128) : ofLanes8 (lanes8 v) = v := by
  apply eq_of_lane8_eq
  intro i hi
  simp [hi]

@[simp] theorem ofLanes16_lanes16 (v : BitVec 128) : ofLanes16 (lanes16 v) = v := by
  apply eq_of_lane16_eq
  intro i hi
  simp [hi]

@[simp] theorem ofLanes32_lanes32 (v : BitVec 128) : ofLanes32 (lanes32 v) = v := by
  apply eq_of_lane32_eq
  intro i hi
  simp [hi]

@[simp] theorem ofLanes64_lanes64 (v : BitVec 128) : ofLanes64 (lanes64 v) = v := by
  apply eq_of_lane64_eq
  intro i hi
  simp [hi]

theorem lanes8_ofLanes8 {xs : List (BitVec 8)} (h : xs.length = 16) :
    lanes8 (ofLanes8 xs) = xs := by
  apply List.ext_getElem
  · simp [h]
  · intro i h1 h2
    have hi : i < 16 := by simpa using h1
    simp [lanes8, hi, List.getD_eq_getElem?_getD, h2]

theorem lanes16_ofLanes16 {xs : List (BitVec 16)} (h : xs.length = 8) :
    lanes16 (ofLanes16 xs) = xs := by
  apply List.ext_getElem
  · simp [h]
  · intro i h1 h2
    have hi : i < 8 := by simpa using h1
    simp [lanes16, hi, List.getD_eq_getElem?_getD, h2]

theorem lanes32_ofLanes32 {xs : List (BitVec 32)} (h : xs.length = 4) :
    lanes32 (ofLanes32 xs) = xs := by
  apply List.ext_getElem
  · simp [h]
  · intro i h1 h2
    have hi : i < 4 := by simpa using h1
    simp [lanes32, hi, List.getD_eq_getElem?_getD, h2]

theorem lanes64_ofLanes64 {xs : List (BitVec 64)} (h : xs.length = 2) :
    lanes64 (ofLanes64 xs) = xs := by
  apply List.ext_getElem
  · simp [h]
  · intro i h1 h2
    have hi : i < 2 := by simpa using h1
    simp [lanes64, hi, List.getD_eq_getElem?_getD, h2]

/-! ## Little-Endian 16-Byte Memory Packing Bridges (`leBytes128` / `word128OfBytesLE`) -/

/-- Nested `extractLsb'` collapses to a single `extractLsb'` when `s₂ + l₂ ≤ l₁`. -/
theorem extractLsb'_extractLsb'_of_le {w : Nat} (v : BitVec w) (s₁ l₁ s₂ l₂ : Nat)
    (h : s₂ + l₂ ≤ l₁) :
    (v.extractLsb' s₁ l₁).extractLsb' s₂ l₂ = v.extractLsb' (s₁ + s₂) l₂ := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_extractLsb', BitVec.getLsbD_extractLsb']
  have hk1 : s₂ + k < l₁ := by omega
  have hadd : s₁ + (s₂ + k) = s₁ + s₂ + k := by omega
  simp [hk, hk1, hadd]

/-- Reassociate 4 concatenated bytes into two 16-bit halfwords. -/
theorem append4_bytes_assoc (b3 b2 b1 b0 : BitVec 8) :
    b3 ++ b2 ++ b1 ++ b0 = (b3 ++ b2) ++ (b1 ++ b0) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  repeat rw [BitVec.getLsbD_append]
  by_cases h8 : k < 8
  · have h16 : k < 8 + 8 := by omega
    simp only [h8, h16, ↓reduceIte]
  · by_cases h16 : k < 8 + 8
    · have hk8 : k - 8 < 8 := by omega
      simp only [h8, h16, hk8, ↓reduceIte]
    · by_cases h24 : k < 24
      · have hn8 : ¬ (k - 8 < 8) := by omega
        have hk16 : k - (8 + 8) < 8 := by omega
        have hsub : k - 8 - 8 = k - (8 + 8) := by omega
        simp only [h8, h16, hn8, hk16, ↓reduceIte, hsub]
      · have hn8 : ¬ (k - 8 < 8) := by omega
        have hn88 : ¬ (k - 8 - 8 < 8) := by omega
        have hn16 : ¬ (k - (8 + 8) < 8) := by omega
        have hsub : k - 8 - 8 - 8 = k - (8 + 8) - 8 := by omega
        simp only [h8, h16, hn8, hn88, hn16, ↓reduceIte, hsub]

theorem leBytes128_eq_lanes8 (v : BitVec 128) :
    Arm64.leBytes128 v = lanes8 v := by
  have h0  := extractLsb'_extractLsb'_of_le v 0  64 0  8 (by omega)
  have h8  := extractLsb'_extractLsb'_of_le v 0  64 8  8 (by omega)
  have h16 := extractLsb'_extractLsb'_of_le v 0  64 16 8 (by omega)
  have h24 := extractLsb'_extractLsb'_of_le v 0  64 24 8 (by omega)
  have h32 := extractLsb'_extractLsb'_of_le v 0  64 32 8 (by omega)
  have h40 := extractLsb'_extractLsb'_of_le v 0  64 40 8 (by omega)
  have h48 := extractLsb'_extractLsb'_of_le v 0  64 48 8 (by omega)
  have h56 := extractLsb'_extractLsb'_of_le v 0  64 56 8 (by omega)
  have g0  := extractLsb'_extractLsb'_of_le v 64 64 0  8 (by omega)
  have g8  := extractLsb'_extractLsb'_of_le v 64 64 8  8 (by omega)
  have g16 := extractLsb'_extractLsb'_of_le v 64 64 16 8 (by omega)
  have g24 := extractLsb'_extractLsb'_of_le v 64 64 24 8 (by omega)
  have g32 := extractLsb'_extractLsb'_of_le v 64 64 32 8 (by omega)
  have g40 := extractLsb'_extractLsb'_of_le v 64 64 40 8 (by omega)
  have g48 := extractLsb'_extractLsb'_of_le v 64 64 48 8 (by omega)
  have g56 := extractLsb'_extractLsb'_of_le v 64 64 56 8 (by omega)
  change [_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _] =
    [lane8 v 0, lane8 v 1, lane8 v 2, lane8 v 3, lane8 v 4, lane8 v 5, lane8 v 6, lane8 v 7,
     lane8 v 8, lane8 v 9, lane8 v 10, lane8 v 11, lane8 v 12, lane8 v 13, lane8 v 14, lane8 v 15]
  simp only [h0, h8, h16, h24, h32, h40, h48, h56,
             g0, g8, g16, g24, g32, g40, g48, g56, lane8_eq_extractLsb']

theorem word128OfBytesLE_eq_ofFn8 (bs : List (BitVec 8)) (off : Nat) :
    Arm64.word128OfBytesLE bs off = ofFn8 (fun i => bs.getD (off + i) 0#8) := by
  unfold Arm64.word128OfBytesLE Arm64.word64OfBytesLE Arm64.word32OfBytesLE ofFn8
  simp only [append4_bytes_assoc, Nat.add_zero, Nat.add_assoc]

theorem ofLanes8_eq_word128OfBytesLE (bs : List (BitVec 8)) :
    ofLanes8 bs = Arm64.word128OfBytesLE bs 0 := by
  rw [word128OfBytesLE_eq_ofFn8]
  unfold ofLanes8
  simp only [Nat.zero_add]

@[simp] theorem lane8_word128OfBytesLE (bs : List (BitVec 8)) (off : Nat) {i : Nat} (hi : i < 16) :
    lane8 (Arm64.word128OfBytesLE bs off) i = bs.getD (off + i) 0#8 := by
  rw [word128OfBytesLE_eq_ofFn8, lane8_ofFn8 _ hi]

@[simp] theorem lane16_word128OfBytesLE (bs : List (BitVec 8)) (off : Nat) {i : Nat} (hi : i < 8) :
    lane16 (Arm64.word128OfBytesLE bs off) i = Arm64.word16OfBytesLE bs (off + 2 * i) := by
  rw [lane16_eq_append_lane8,
      lane8_word128OfBytesLE bs off (by omega),
      lane8_word128OfBytesLE bs off (by omega)]
  unfold Arm64.word16OfBytesLE
  have h1 : off + (2 * i + 1) = off + 2 * i + 1 := by omega
  rw [h1]

@[simp] theorem lane32_word128OfBytesLE (bs : List (BitVec 8)) (off : Nat) {i : Nat} (hi : i < 4) :
    lane32 (Arm64.word128OfBytesLE bs off) i = Arm64.word32OfBytesLE bs (off + 4 * i) := by
  rw [lane32_eq_append_lane16,
      lane16_word128OfBytesLE bs off (by omega),
      lane16_word128OfBytesLE bs off (by omega)]
  unfold Arm64.word16OfBytesLE Arm64.word32OfBytesLE
  have h1 : off + 2 * (2 * i + 1) + 1 = off + 4 * i + 3 := by omega
  have h2 : off + 2 * (2 * i + 1) = off + 4 * i + 2 := by omega
  have h3 : off + 2 * (2 * i) + 1 = off + 4 * i + 1 := by omega
  have h4 : off + 2 * (2 * i) = off + 4 * i := by omega
  rw [h1, h2, h3, h4, append4_bytes_assoc]

@[simp] theorem lane64_word128OfBytesLE (bs : List (BitVec 8)) (off : Nat) {i : Nat} (hi : i < 2) :
    lane64 (Arm64.word128OfBytesLE bs off) i = Arm64.word64OfBytesLE bs (off + 8 * i) := by
  rw [lane64_eq_append_lane32,
      lane32_word128OfBytesLE bs off (by omega),
      lane32_word128OfBytesLE bs off (by omega)]
  unfold Arm64.word64OfBytesLE
  have h1 : off + 4 * (2 * i + 1) = off + 8 * i + 4 := by omega
  have h2 : off + 4 * (2 * i) = off + 8 * i := by omega
  rw [h1, h2]

@[simp] theorem getD_leBytes128 (v : BitVec 128) (i : Nat) :
    (Arm64.leBytes128 v).getD i 0#8 = lane8 v i := by
  rw [leBytes128_eq_lanes8]
  by_cases hi : i < 16
  · exact getD_lanes8 v hi
  · rw [lane8_of_ge v (by omega), List.getD_eq_getElem?_getD,
        List.getElem?_eq_none (by simp; omega)]
    rfl

@[simp] theorem word16OfBytesLE_leBytes128 (v : BitVec 128) (i : Nat) :
    Arm64.word16OfBytesLE (Arm64.leBytes128 v) (2 * i) = lane16 v i := by
  unfold Arm64.word16OfBytesLE
  rw [getD_leBytes128, getD_leBytes128, ← lane16_eq_append_lane8]

@[simp] theorem word32OfBytesLE_leBytes128 (v : BitVec 128) (i : Nat) :
    Arm64.word32OfBytesLE (Arm64.leBytes128 v) (4 * i) = lane32 v i := by
  by_cases hi : i < 4
  · have h := lane32_word128OfBytesLE (Arm64.leBytes128 v) 0 hi
    simpa using h.symm
  · unfold Arm64.word32OfBytesLE
    rw [getD_leBytes128, getD_leBytes128, getD_leBytes128, getD_leBytes128,
        lane8_of_ge v (by omega), lane8_of_ge v (by omega),
        lane8_of_ge v (by omega), lane8_of_ge v (by omega),
        lane32_of_ge v (by omega)]
    rfl

@[simp] theorem word64OfBytesLE_leBytes128 (v : BitVec 128) (i : Nat) :
    Arm64.word64OfBytesLE (Arm64.leBytes128 v) (8 * i) = lane64 v i := by
  by_cases hi : i < 2
  · have h := lane64_word128OfBytesLE (Arm64.leBytes128 v) 0 hi
    simpa using h.symm
  · unfold Arm64.word64OfBytesLE
    have hlo : 8 * i = 4 * (2 * i) := by omega
    have hhi : 8 * i + 4 = 4 * (2 * i + 1) := by omega
    rw [hhi, hlo, word32OfBytesLE_leBytes128, word32OfBytesLE_leBytes128,
        lane32_of_ge v (by omega), lane32_of_ge v (by omega),
        lane64_of_ge v (by omega)]
    rfl

/-! ## Lane-Wise Combinators, Broadcast, Bitwise, Arithmetic, and Shifts -/

/-- Broadcast an 8-bit scalar across all 16 lanes (`DUP Vd.16B, Wn` / `MOVI Vd.16B, #imm`). -/
@[expose] def simdDup8 (x : BitVec 8) : BitVec 128 :=
  ofFn8 (fun _ => x)

/-- Broadcast a 16-bit scalar across all 8 lanes (`DUP Vd.8H, Wn` / `MOVI Vd.8H, #imm`). -/
@[expose] def simdDup16 (x : BitVec 16) : BitVec 128 :=
  ofFn16 (fun _ => x)

/-- Broadcast a 32-bit scalar across all 4 lanes (`DUP Vd.4S, Wn` / `MOVI Vd.4S, #imm`). -/
@[expose] def simdDup32 (x : BitVec 32) : BitVec 128 :=
  ofFn32 (fun _ => x)

/-- Broadcast a 64-bit scalar across both lanes (`DUP Vd.2D, Xn` / `MOVI Vd.2D, #imm`). -/
@[expose] def simdDup64 (x : BitVec 64) : BitVec 128 :=
  ofFn64 (fun _ => x)

/-- Unary lane-wise map across `16B` (`8x16`). -/
@[expose] def simdMap1_8 (f : BitVec 8 → BitVec 8) (v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => f (lane8 v i))

/-- Unary lane-wise map across `8H` (`16x8`). -/
@[expose] def simdMap1_16 (f : BitVec 16 → BitVec 16) (v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => f (lane16 v i))

/-- Unary lane-wise map across `4S` (`32x4`). -/
@[expose] def simdMap1_32 (f : BitVec 32 → BitVec 32) (v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => f (lane32 v i))

/-- Unary lane-wise map across `2D` (`64x2`). -/
@[expose] def simdMap1_64 (f : BitVec 64 → BitVec 64) (v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => f (lane64 v i))

/-- Binary lane-wise map across `16B` (`8x16`). -/
@[expose] def simdMap2_8 (f : BitVec 8 → BitVec 8 → BitVec 8) (u v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => f (lane8 u i) (lane8 v i))

/-- Binary lane-wise map across `8H` (`16x8`). -/
@[expose] def simdMap2_16 (f : BitVec 16 → BitVec 16 → BitVec 16) (u v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => f (lane16 u i) (lane16 v i))

/-- Binary lane-wise map across `4S` (`32x4`). -/
@[expose] def simdMap2_32 (f : BitVec 32 → BitVec 32 → BitVec 32) (u v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => f (lane32 u i) (lane32 v i))

/-- Binary lane-wise map across `2D` (`64x2`). -/
@[expose] def simdMap2_64 (f : BitVec 64 → BitVec 64 → BitVec 64) (u v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => f (lane64 u i) (lane64 v i))

@[simp] theorem lane8_simdDup8 (x : BitVec 8) {i : Nat} (hi : i < 16) :
    lane8 (simdDup8 x) i = x :=
  lane8_ofFn8 (fun _ => x) hi

@[simp] theorem lane16_simdDup16 (x : BitVec 16) {i : Nat} (hi : i < 8) :
    lane16 (simdDup16 x) i = x :=
  lane16_ofFn16 (fun _ => x) hi

@[simp] theorem lane32_simdDup32 (x : BitVec 32) {i : Nat} (hi : i < 4) :
    lane32 (simdDup32 x) i = x :=
  lane32_ofFn32 (fun _ => x) hi

@[simp] theorem lane64_simdDup64 (x : BitVec 64) {i : Nat} (hi : i < 2) :
    lane64 (simdDup64 x) i = x :=
  lane64_ofFn64 (fun _ => x) hi

@[simp] theorem sLane8_simdDup8 (x : BitVec 8) {i : Nat} (hi : i < 16) :
    sLane8 (simdDup8 x) i = x.toInt := by
  simp [sLane8, hi]

@[simp] theorem sLane16_simdDup16 (x : BitVec 16) {i : Nat} (hi : i < 8) :
    sLane16 (simdDup16 x) i = x.toInt := by
  simp [sLane16, hi]

@[simp] theorem sLane32_simdDup32 (x : BitVec 32) {i : Nat} (hi : i < 4) :
    sLane32 (simdDup32 x) i = x.toInt := by
  simp [sLane32, hi]

@[simp] theorem sLane64_simdDup64 (x : BitVec 64) {i : Nat} (hi : i < 2) :
    sLane64 (simdDup64 x) i = x.toInt := by
  simp [sLane64, hi]

@[simp] theorem lane8_simdMap1_8 (f : BitVec 8 → BitVec 8) (v : BitVec 128)
    {i : Nat} (hi : i < 16) :
    lane8 (simdMap1_8 f v) i = f (lane8 v i) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_simdMap1_16 (f : BitVec 16 → BitVec 16) (v : BitVec 128)
    {i : Nat} (hi : i < 8) :
    lane16 (simdMap1_16 f v) i = f (lane16 v i) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_simdMap1_32 (f : BitVec 32 → BitVec 32) (v : BitVec 128)
    {i : Nat} (hi : i < 4) :
    lane32 (simdMap1_32 f v) i = f (lane32 v i) :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_simdMap1_64 (f : BitVec 64 → BitVec 64) (v : BitVec 128)
    {i : Nat} (hi : i < 2) :
    lane64 (simdMap1_64 f v) i = f (lane64 v i) :=
  lane64_ofFn64 _ hi

@[simp] theorem lane8_simdMap2_8 (f : BitVec 8 → BitVec 8 → BitVec 8) (u v : BitVec 128)
    {i : Nat} (hi : i < 16) :
    lane8 (simdMap2_8 f u v) i = f (lane8 u i) (lane8 v i) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_simdMap2_16 (f : BitVec 16 → BitVec 16 → BitVec 16) (u v : BitVec 128)
    {i : Nat} (hi : i < 8) :
    lane16 (simdMap2_16 f u v) i = f (lane16 u i) (lane16 v i) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_simdMap2_32 (f : BitVec 32 → BitVec 32 → BitVec 32) (u v : BitVec 128)
    {i : Nat} (hi : i < 4) :
    lane32 (simdMap2_32 f u v) i = f (lane32 u i) (lane32 v i) :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_simdMap2_64 (f : BitVec 64 → BitVec 64 → BitVec 64) (u v : BitVec 128)
    {i : Nat} (hi : i < 2) :
    lane64 (simdMap2_64 f u v) i = f (lane64 u i) (lane64 v i) :=
  lane64_ofFn64 _ hi

/-! ### Bitwise Vector Operations (`AND`, `ORR`, `EOR`, `BIC`, `NOT`) -/

/-- 128-bit vector bitwise `AND` (`AND Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdAnd (u v : BitVec 128) : BitVec 128 := u &&& v

/-- 128-bit vector bitwise `ORR` (`ORR Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdOrr (u v : BitVec 128) : BitVec 128 := u ||| v

/-- 128-bit vector bitwise `EOR` (`EOR Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdEor (u v : BitVec 128) : BitVec 128 := u ^^^ v

/-- 128-bit vector bitwise bit-clear `BIC` (`BIC Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdBic (u v : BitVec 128) : BitVec 128 := u &&& ~~~v

/-- 128-bit vector bitwise `NOT` (`MVN` / `NOT Vd.16B, Vn.16B`). -/
@[expose] def simdNot (v : BitVec 128) : BitVec 128 := ~~~v

@[simp] theorem lane8_and (u v : BitVec 128) (i : Nat) :
    lane8 (u &&& v) i = lane8 u i &&& lane8 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane8, hk]

@[simp] theorem lane16_and (u v : BitVec 128) (i : Nat) :
    lane16 (u &&& v) i = lane16 u i &&& lane16 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane16, hk]

@[simp] theorem lane32_and (u v : BitVec 128) (i : Nat) :
    lane32 (u &&& v) i = lane32 u i &&& lane32 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane32, hk]

@[simp] theorem lane64_and (u v : BitVec 128) (i : Nat) :
    lane64 (u &&& v) i = lane64 u i &&& lane64 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane64, hk]

@[simp] theorem lane8_orr (u v : BitVec 128) (i : Nat) :
    lane8 (u ||| v) i = lane8 u i ||| lane8 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane8, hk]

@[simp] theorem lane16_orr (u v : BitVec 128) (i : Nat) :
    lane16 (u ||| v) i = lane16 u i ||| lane16 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane16, hk]

@[simp] theorem lane32_orr (u v : BitVec 128) (i : Nat) :
    lane32 (u ||| v) i = lane32 u i ||| lane32 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane32, hk]

@[simp] theorem lane64_orr (u v : BitVec 128) (i : Nat) :
    lane64 (u ||| v) i = lane64 u i ||| lane64 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane64, hk]

@[simp] theorem lane8_eor (u v : BitVec 128) (i : Nat) :
    lane8 (u ^^^ v) i = lane8 u i ^^^ lane8 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane8, hk]

@[simp] theorem lane16_eor (u v : BitVec 128) (i : Nat) :
    lane16 (u ^^^ v) i = lane16 u i ^^^ lane16 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane16, hk]

@[simp] theorem lane32_eor (u v : BitVec 128) (i : Nat) :
    lane32 (u ^^^ v) i = lane32 u i ^^^ lane32 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane32, hk]

@[simp] theorem lane64_eor (u v : BitVec 128) (i : Nat) :
    lane64 (u ^^^ v) i = lane64 u i ^^^ lane64 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp [lane64, hk]

@[simp] theorem lane8_not (v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (~~~v) i = ~~~(lane8 v i) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hb : i * 8 + k < 128 := by omega
  simp [lane8, hk, hb]

@[simp] theorem lane16_not (v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (~~~v) i = ~~~(lane16 v i) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hb : i * 16 + k < 128 := by omega
  simp [lane16, hk, hb]

@[simp] theorem lane32_not (v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (~~~v) i = ~~~(lane32 v i) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hb : i * 32 + k < 128 := by omega
  simp [lane32, hk, hb]

@[simp] theorem lane64_not (v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (~~~v) i = ~~~(lane64 v i) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hb : i * 64 + k < 128 := by omega
  simp [lane64, hk, hb]

theorem lane8_bic (u v : BitVec 128) (i : Nat) :
    lane8 (u &&& ~~~v) i = lane8 u i &&& ~~~(lane8 v i) := by
  by_cases hi : i < 16
  · simp [hi]
  · rw [lane8_and, lane8_of_ge u (by omega), lane8_of_ge v (by omega)]
    simp

theorem lane16_bic (u v : BitVec 128) (i : Nat) :
    lane16 (u &&& ~~~v) i = lane16 u i &&& ~~~(lane16 v i) := by
  by_cases hi : i < 8
  · simp [hi]
  · rw [lane16_and, lane16_of_ge u (by omega), lane16_of_ge v (by omega)]
    simp

theorem lane32_bic (u v : BitVec 128) (i : Nat) :
    lane32 (u &&& ~~~v) i = lane32 u i &&& ~~~(lane32 v i) := by
  by_cases hi : i < 4
  · simp [hi]
  · rw [lane32_and, lane32_of_ge u (by omega), lane32_of_ge v (by omega)]
    simp

theorem lane64_bic (u v : BitVec 128) (i : Nat) :
    lane64 (u &&& ~~~v) i = lane64 u i &&& ~~~(lane64 v i) := by
  by_cases hi : i < 2
  · simp [hi]
  · rw [lane64_and, lane64_of_ge u (by omega), lane64_of_ge v (by omega)]
    simp

@[simp] theorem lane8_simdAnd (u v : BitVec 128) (i : Nat) :
    lane8 (simdAnd u v) i = lane8 u i &&& lane8 v i :=
  lane8_and u v i

@[simp] theorem lane16_simdAnd (u v : BitVec 128) (i : Nat) :
    lane16 (simdAnd u v) i = lane16 u i &&& lane16 v i :=
  lane16_and u v i

@[simp] theorem lane32_simdAnd (u v : BitVec 128) (i : Nat) :
    lane32 (simdAnd u v) i = lane32 u i &&& lane32 v i :=
  lane32_and u v i

@[simp] theorem lane64_simdAnd (u v : BitVec 128) (i : Nat) :
    lane64 (simdAnd u v) i = lane64 u i &&& lane64 v i :=
  lane64_and u v i

@[simp] theorem lane8_simdOrr (u v : BitVec 128) (i : Nat) :
    lane8 (simdOrr u v) i = lane8 u i ||| lane8 v i :=
  lane8_orr u v i

@[simp] theorem lane16_simdOrr (u v : BitVec 128) (i : Nat) :
    lane16 (simdOrr u v) i = lane16 u i ||| lane16 v i :=
  lane16_orr u v i

@[simp] theorem lane32_simdOrr (u v : BitVec 128) (i : Nat) :
    lane32 (simdOrr u v) i = lane32 u i ||| lane32 v i :=
  lane32_orr u v i

@[simp] theorem lane64_simdOrr (u v : BitVec 128) (i : Nat) :
    lane64 (simdOrr u v) i = lane64 u i ||| lane64 v i :=
  lane64_orr u v i

@[simp] theorem lane8_simdEor (u v : BitVec 128) (i : Nat) :
    lane8 (simdEor u v) i = lane8 u i ^^^ lane8 v i :=
  lane8_eor u v i

@[simp] theorem lane16_simdEor (u v : BitVec 128) (i : Nat) :
    lane16 (simdEor u v) i = lane16 u i ^^^ lane16 v i :=
  lane16_eor u v i

@[simp] theorem lane32_simdEor (u v : BitVec 128) (i : Nat) :
    lane32 (simdEor u v) i = lane32 u i ^^^ lane32 v i :=
  lane32_eor u v i

@[simp] theorem lane64_simdEor (u v : BitVec 128) (i : Nat) :
    lane64 (simdEor u v) i = lane64 u i ^^^ lane64 v i :=
  lane64_eor u v i

@[simp] theorem lane8_simdBic (u v : BitVec 128) (i : Nat) :
    lane8 (simdBic u v) i = lane8 u i &&& ~~~(lane8 v i) :=
  lane8_bic u v i

@[simp] theorem lane16_simdBic (u v : BitVec 128) (i : Nat) :
    lane16 (simdBic u v) i = lane16 u i &&& ~~~(lane16 v i) :=
  lane16_bic u v i

@[simp] theorem lane32_simdBic (u v : BitVec 128) (i : Nat) :
    lane32 (simdBic u v) i = lane32 u i &&& ~~~(lane32 v i) :=
  lane32_bic u v i

@[simp] theorem lane64_simdBic (u v : BitVec 128) (i : Nat) :
    lane64 (simdBic u v) i = lane64 u i &&& ~~~(lane64 v i) :=
  lane64_bic u v i

@[simp] theorem lane8_simdNot (v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdNot v) i = ~~~(lane8 v i) :=
  lane8_not v hi

@[simp] theorem lane16_simdNot (v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdNot v) i = ~~~(lane16 v i) :=
  lane16_not v hi

@[simp] theorem lane32_simdNot (v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdNot v) i = ~~~(lane32 v i) :=
  lane32_not v hi

@[simp] theorem lane64_simdNot (v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdNot v) i = ~~~(lane64 v i) :=
  lane64_not v hi

/-! ### Lane-Wise Modular Arithmetic (`ADD`, `SUB`, `MUL`) -/

/-- Lane-wise wrapping 8-bit addition (`ADD Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdAdd8 (u v : BitVec 128) : BitVec 128 := simdMap2_8 (· + ·) u v

/-- Lane-wise wrapping 16-bit addition (`ADD Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdAdd16 (u v : BitVec 128) : BitVec 128 := simdMap2_16 (· + ·) u v

/-- Lane-wise wrapping 32-bit addition (`ADD Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdAdd32 (u v : BitVec 128) : BitVec 128 := simdMap2_32 (· + ·) u v

/-- Lane-wise wrapping 64-bit addition (`ADD Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdAdd64 (u v : BitVec 128) : BitVec 128 := simdMap2_64 (· + ·) u v

/-- Lane-wise wrapping 8-bit subtraction (`SUB Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdSub8 (u v : BitVec 128) : BitVec 128 := simdMap2_8 (· - ·) u v

/-- Lane-wise wrapping 16-bit subtraction (`SUB Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdSub16 (u v : BitVec 128) : BitVec 128 := simdMap2_16 (· - ·) u v

/-- Lane-wise wrapping 32-bit subtraction (`SUB Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdSub32 (u v : BitVec 128) : BitVec 128 := simdMap2_32 (· - ·) u v

/-- Lane-wise wrapping 64-bit subtraction (`SUB Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdSub64 (u v : BitVec 128) : BitVec 128 := simdMap2_64 (· - ·) u v

/-- Lane-wise wrapping 8-bit multiplication (`MUL Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdMul8 (u v : BitVec 128) : BitVec 128 := simdMap2_8 (· * ·) u v

/-- Lane-wise wrapping 16-bit multiplication (`MUL Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdMul16 (u v : BitVec 128) : BitVec 128 := simdMap2_16 (· * ·) u v

/-- Lane-wise wrapping 32-bit multiplication (`MUL Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdMul32 (u v : BitVec 128) : BitVec 128 := simdMap2_32 (· * ·) u v

/-- Lane-wise wrapping 64-bit multiplication (`64x2`). -/
@[expose] def simdMul64 (u v : BitVec 128) : BitVec 128 := simdMap2_64 (· * ·) u v

@[simp] theorem lane8_simdAdd8 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdAdd8 u v) i = lane8 u i + lane8 v i :=
  lane8_simdMap2_8 _ u v hi

@[simp] theorem lane16_simdAdd16 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdAdd16 u v) i = lane16 u i + lane16 v i :=
  lane16_simdMap2_16 _ u v hi

@[simp] theorem lane32_simdAdd32 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdAdd32 u v) i = lane32 u i + lane32 v i :=
  lane32_simdMap2_32 _ u v hi

@[simp] theorem lane64_simdAdd64 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdAdd64 u v) i = lane64 u i + lane64 v i :=
  lane64_simdMap2_64 _ u v hi

@[simp] theorem lane8_simdSub8 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdSub8 u v) i = lane8 u i - lane8 v i :=
  lane8_simdMap2_8 _ u v hi

@[simp] theorem lane16_simdSub16 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdSub16 u v) i = lane16 u i - lane16 v i :=
  lane16_simdMap2_16 _ u v hi

@[simp] theorem lane32_simdSub32 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdSub32 u v) i = lane32 u i - lane32 v i :=
  lane32_simdMap2_32 _ u v hi

@[simp] theorem lane64_simdSub64 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdSub64 u v) i = lane64 u i - lane64 v i :=
  lane64_simdMap2_64 _ u v hi

@[simp] theorem lane8_simdMul8 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdMul8 u v) i = lane8 u i * lane8 v i :=
  lane8_simdMap2_8 _ u v hi

@[simp] theorem lane16_simdMul16 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdMul16 u v) i = lane16 u i * lane16 v i :=
  lane16_simdMap2_16 _ u v hi

@[simp] theorem lane32_simdMul32 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdMul32 u v) i = lane32 u i * lane32 v i :=
  lane32_simdMap2_32 _ u v hi

@[simp] theorem lane64_simdMul64 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdMul64 u v) i = lane64 u i * lane64 v i :=
  lane64_simdMap2_64 _ u v hi

/-! ### Lane-Wise Immediate Shifts (`SHL`, `USHR`, `SSHR`) -/

/-- Lane-wise logical shift left on 8-bit lanes (`SHL Vd.16B, Vn.16B, #s`). -/
@[expose] def simdShl8 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_8 (fun x => x <<< s) v

/-- Lane-wise logical shift left on 16-bit lanes (`SHL Vd.8H, Vn.8H, #s`). -/
@[expose] def simdShl16 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_16 (fun x => x <<< s) v

/-- Lane-wise logical shift left on 32-bit lanes (`SHL Vd.4S, Vn.4S, #s`). -/
@[expose] def simdShl32 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_32 (fun x => x <<< s) v

/-- Lane-wise logical shift left on 64-bit lanes (`SHL Vd.2D, Vn.2D, #s`). -/
@[expose] def simdShl64 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_64 (fun x => x <<< s) v

/-- Lane-wise unsigned logical shift right on 8-bit lanes (`USHR Vd.16B, Vn.16B, #s`). -/
@[expose] def simdUshr8 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_8 (fun x => x >>> s) v

/-- Lane-wise unsigned logical shift right on 16-bit lanes (`USHR Vd.8H, Vn.8H, #s`). -/
@[expose] def simdUshr16 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_16 (fun x => x >>> s) v

/-- Lane-wise unsigned logical shift right on 32-bit lanes (`USHR Vd.4S, Vn.4S, #s`). -/
@[expose] def simdUshr32 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_32 (fun x => x >>> s) v

/-- Lane-wise unsigned logical shift right on 64-bit lanes (`USHR Vd.2D, Vn.2D, #s`). -/
@[expose] def simdUshr64 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_64 (fun x => x >>> s) v

/-- Lane-wise signed arithmetic shift right on 8-bit lanes (`SSHR Vd.16B, Vn.16B, #s`). -/
@[expose] def simdSshr8 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_8 (fun x => x.sshiftRight s) v

/-- Lane-wise signed arithmetic shift right on 16-bit lanes (`SSHR Vd.8H, Vn.8H, #s`). -/
@[expose] def simdSshr16 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_16 (fun x => x.sshiftRight s) v

/-- Lane-wise signed arithmetic shift right on 32-bit lanes (`SSHR Vd.4S, Vn.4S, #s`). -/
@[expose] def simdSshr32 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_32 (fun x => x.sshiftRight s) v

/-- Lane-wise signed arithmetic shift right on 64-bit lanes (`SSHR Vd.2D, Vn.2D, #s`). -/
@[expose] def simdSshr64 (v : BitVec 128) (s : Nat) : BitVec 128 :=
  simdMap1_64 (fun x => x.sshiftRight s) v

@[simp] theorem lane8_simdShl8 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdShl8 v s) i = lane8 v i <<< s :=
  lane8_simdMap1_8 _ v hi

@[simp] theorem lane16_simdShl16 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    lane16 (simdShl16 v s) i = lane16 v i <<< s :=
  lane16_simdMap1_16 _ v hi

@[simp] theorem lane32_simdShl32 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    lane32 (simdShl32 v s) i = lane32 v i <<< s :=
  lane32_simdMap1_32 _ v hi

@[simp] theorem lane64_simdShl64 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 2) :
    lane64 (simdShl64 v s) i = lane64 v i <<< s :=
  lane64_simdMap1_64 _ v hi

@[simp] theorem lane8_simdUshr8 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdUshr8 v s) i = lane8 v i >>> s :=
  lane8_simdMap1_8 _ v hi

@[simp] theorem lane16_simdUshr16 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    lane16 (simdUshr16 v s) i = lane16 v i >>> s :=
  lane16_simdMap1_16 _ v hi

@[simp] theorem lane32_simdUshr32 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    lane32 (simdUshr32 v s) i = lane32 v i >>> s :=
  lane32_simdMap1_32 _ v hi

@[simp] theorem lane64_simdUshr64 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 2) :
    lane64 (simdUshr64 v s) i = lane64 v i >>> s :=
  lane64_simdMap1_64 _ v hi

@[simp] theorem lane8_simdSshr8 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdSshr8 v s) i = (lane8 v i).sshiftRight s :=
  lane8_simdMap1_8 _ v hi

@[simp] theorem lane16_simdSshr16 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    lane16 (simdSshr16 v s) i = (lane16 v i).sshiftRight s :=
  lane16_simdMap1_16 _ v hi

@[simp] theorem lane32_simdSshr32 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    lane32 (simdSshr32 v s) i = (lane32 v i).sshiftRight s :=
  lane32_simdMap1_32 _ v hi

@[simp] theorem lane64_simdSshr64 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 2) :
    lane64 (simdSshr64 v s) i = (lane64 v i).sshiftRight s :=
  lane64_simdMap1_64 _ v hi

theorem toInt_sshiftRight_eq_ediv {w : Nat} (x : BitVec w) (s : Nat) :
    (x.sshiftRight s).toInt = x.toInt / (2 ^ s : Int) := by
  rw [BitVec.toInt_sshiftRight, Int.shiftRight_eq_div_pow]
  rfl

@[simp] theorem sLane8_simdSshr8 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    sLane8 (simdSshr8 v s) i = sLane8 v i / (2 ^ s : Int) := by
  simp only [sLane8, lane8_simdSshr8 v s hi, toInt_sshiftRight_eq_ediv]

@[simp] theorem sLane16_simdSshr16 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    sLane16 (simdSshr16 v s) i = sLane16 v i / (2 ^ s : Int) := by
  simp only [sLane16, lane16_simdSshr16 v s hi, toInt_sshiftRight_eq_ediv]

@[simp] theorem sLane32_simdSshr32 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    sLane32 (simdSshr32 v s) i = sLane32 v i / (2 ^ s : Int) := by
  simp only [sLane32, lane32_simdSshr32 v s hi, toInt_sshiftRight_eq_ediv]

@[simp] theorem sLane64_simdSshr64 (v : BitVec 128) (s : Nat) {i : Nat} (hi : i < 2) :
    sLane64 (simdSshr64 v s) i = sLane64 v i / (2 ^ s : Int) := by
  simp only [sLane64, lane64_simdSshr64 v s hi, toInt_sshiftRight_eq_ediv]

/-! ## Vector Permutes (`ZIP1`, `ZIP2`, `UZP1`, `UZP2`, `TRN1`, `TRN2`) -/

/-- Interleave low-half 8-bit lanes (`ZIP1 Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdZip1_8 (u v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => if i % 2 = 0 then lane8 u (i / 2) else lane8 v (i / 2))

/-- Interleave low-half 16-bit lanes (`ZIP1 Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdZip1_16 (u v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => if i % 2 = 0 then lane16 u (i / 2) else lane16 v (i / 2))

/-- Interleave low-half 32-bit lanes (`ZIP1 Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdZip1_32 (u v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => if i % 2 = 0 then lane32 u (i / 2) else lane32 v (i / 2))

/-- Interleave low-half 64-bit lanes (`ZIP1 Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdZip1_64 (u v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => if i % 2 = 0 then lane64 u (i / 2) else lane64 v (i / 2))

/-- Interleave high-half 8-bit lanes (`ZIP2 Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdZip2_8 (u v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => if i % 2 = 0 then lane8 u (8 + i / 2) else lane8 v (8 + i / 2))

/-- Interleave high-half 16-bit lanes (`ZIP2 Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdZip2_16 (u v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => if i % 2 = 0 then lane16 u (4 + i / 2) else lane16 v (4 + i / 2))

/-- Interleave high-half 32-bit lanes (`ZIP2 Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdZip2_32 (u v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => if i % 2 = 0 then lane32 u (2 + i / 2) else lane32 v (2 + i / 2))

/-- Interleave high-half 64-bit lanes (`ZIP2 Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdZip2_64 (u v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => if i % 2 = 0 then lane64 u (1 + i / 2) else lane64 v (1 + i / 2))

/-- Deinterleave even-indexed 8-bit lanes (`UZP1 Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdUzp1_8 (u v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => if i < 8 then lane8 u (2 * i) else lane8 v (2 * (i - 8)))

/-- Deinterleave even-indexed 16-bit lanes (`UZP1 Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdUzp1_16 (u v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => if i < 4 then lane16 u (2 * i) else lane16 v (2 * (i - 4)))

/-- Deinterleave even-indexed 32-bit lanes (`UZP1 Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdUzp1_32 (u v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => if i < 2 then lane32 u (2 * i) else lane32 v (2 * (i - 2)))

/-- Deinterleave even-indexed 64-bit lanes (`UZP1 Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdUzp1_64 (u v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => if i < 1 then lane64 u (2 * i) else lane64 v (2 * (i - 1)))

/-- Deinterleave odd-indexed 8-bit lanes (`UZP2 Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdUzp2_8 (u v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => if i < 8 then lane8 u (2 * i + 1) else lane8 v (2 * (i - 8) + 1))

/-- Deinterleave odd-indexed 16-bit lanes (`UZP2 Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdUzp2_16 (u v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => if i < 4 then lane16 u (2 * i + 1) else lane16 v (2 * (i - 4) + 1))

/-- Deinterleave odd-indexed 32-bit lanes (`UZP2 Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdUzp2_32 (u v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => if i < 2 then lane32 u (2 * i + 1) else lane32 v (2 * (i - 2) + 1))

/-- Deinterleave odd-indexed 64-bit lanes (`UZP2 Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdUzp2_64 (u v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => if i < 1 then lane64 u (2 * i + 1) else lane64 v (2 * (i - 1) + 1))

/-- Transpose even-indexed 8-bit lane pairs (`TRN1 Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdTrn1_8 (u v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => if i % 2 = 0 then lane8 u i else lane8 v (i - 1))

/-- Transpose even-indexed 16-bit lane pairs (`TRN1 Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdTrn1_16 (u v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => if i % 2 = 0 then lane16 u i else lane16 v (i - 1))

/-- Transpose even-indexed 32-bit lane pairs (`TRN1 Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdTrn1_32 (u v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => if i % 2 = 0 then lane32 u i else lane32 v (i - 1))

/-- Transpose even-indexed 64-bit lane pairs (`TRN1 Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdTrn1_64 (u v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => if i % 2 = 0 then lane64 u i else lane64 v (i - 1))

/-- Transpose odd-indexed 8-bit lane pairs (`TRN2 Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdTrn2_8 (u v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => if i % 2 = 0 then lane8 u (i + 1) else lane8 v i)

/-- Transpose odd-indexed 16-bit lane pairs (`TRN2 Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdTrn2_16 (u v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => if i % 2 = 0 then lane16 u (i + 1) else lane16 v i)

/-- Transpose odd-indexed 32-bit lane pairs (`TRN2 Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdTrn2_32 (u v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => if i % 2 = 0 then lane32 u (i + 1) else lane32 v i)

/-- Transpose odd-indexed 64-bit lane pairs (`TRN2 Vd.2D, Vn.2D, Vm.2D`). -/
@[expose] def simdTrn2_64 (u v : BitVec 128) : BitVec 128 :=
  ofFn64 (fun i => if i % 2 = 0 then lane64 u (i + 1) else lane64 v i)

@[simp] theorem lane8_zip1 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdZip1_8 u v) i = if i % 2 = 0 then lane8 u (i / 2) else lane8 v (i / 2) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_zip1 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdZip1_16 u v) i = if i % 2 = 0 then lane16 u (i / 2) else lane16 v (i / 2) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_zip1 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdZip1_32 u v) i = if i % 2 = 0 then lane32 u (i / 2) else lane32 v (i / 2) :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_zip1 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdZip1_64 u v) i = if i % 2 = 0 then lane64 u (i / 2) else lane64 v (i / 2) :=
  lane64_ofFn64 _ hi

@[simp] theorem lane8_zip2 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdZip2_8 u v) i = if i % 2 = 0 then lane8 u (8 + i / 2) else lane8 v (8 + i / 2) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_zip2 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdZip2_16 u v) i = if i % 2 = 0 then lane16 u (4 + i / 2) else lane16 v (4 + i / 2) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_zip2 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdZip2_32 u v) i = if i % 2 = 0 then lane32 u (2 + i / 2) else lane32 v (2 + i / 2) :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_zip2 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdZip2_64 u v) i = if i % 2 = 0 then lane64 u (1 + i / 2) else lane64 v (1 + i / 2) :=
  lane64_ofFn64 _ hi

@[simp] theorem lane8_uzp1 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdUzp1_8 u v) i = if i < 8 then lane8 u (2 * i) else lane8 v (2 * (i - 8)) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_uzp1 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdUzp1_16 u v) i = if i < 4 then lane16 u (2 * i) else lane16 v (2 * (i - 4)) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_uzp1 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdUzp1_32 u v) i = if i < 2 then lane32 u (2 * i) else lane32 v (2 * (i - 2)) :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_uzp1 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdUzp1_64 u v) i = if i < 1 then lane64 u (2 * i) else lane64 v (2 * (i - 1)) :=
  lane64_ofFn64 _ hi

@[simp] theorem lane8_uzp2 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdUzp2_8 u v) i =
      if i < 8 then lane8 u (2 * i + 1) else lane8 v (2 * (i - 8) + 1) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_uzp2 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdUzp2_16 u v) i =
      if i < 4 then lane16 u (2 * i + 1) else lane16 v (2 * (i - 4) + 1) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_uzp2 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdUzp2_32 u v) i =
      if i < 2 then lane32 u (2 * i + 1) else lane32 v (2 * (i - 2) + 1) :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_uzp2 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdUzp2_64 u v) i =
      if i < 1 then lane64 u (2 * i + 1) else lane64 v (2 * (i - 1) + 1) :=
  lane64_ofFn64 _ hi

@[simp] theorem lane8_trn1 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTrn1_8 u v) i = if i % 2 = 0 then lane8 u i else lane8 v (i - 1) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_trn1 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdTrn1_16 u v) i = if i % 2 = 0 then lane16 u i else lane16 v (i - 1) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_trn1 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdTrn1_32 u v) i = if i % 2 = 0 then lane32 u i else lane32 v (i - 1) :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_trn1 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdTrn1_64 u v) i = if i % 2 = 0 then lane64 u i else lane64 v (i - 1) :=
  lane64_ofFn64 _ hi

@[simp] theorem lane8_trn2 (u v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTrn2_8 u v) i = if i % 2 = 0 then lane8 u (i + 1) else lane8 v i :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_trn2 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdTrn2_16 u v) i = if i % 2 = 0 then lane16 u (i + 1) else lane16 v i :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_trn2 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdTrn2_32 u v) i = if i % 2 = 0 then lane32 u (i + 1) else lane32 v i :=
  lane32_ofFn32 _ hi

@[simp] theorem lane64_trn2 (u v : BitVec 128) {i : Nat} (hi : i < 2) :
    lane64 (simdTrn2_64 u v) i = if i % 2 = 0 then lane64 u (i + 1) else lane64 v i :=
  lane64_ofFn64 _ hi

/-! ### `ZIP` / `UZP` Inverse Identities -/

@[simp] theorem simdUzp1_16_zip1_zip2 (u v : BitVec 128) :
    simdUzp1_16 (simdZip1_16 u v) (simdZip2_16 u v) = u := by
  apply eq_of_lane16_eq
  intro i hi
  by_cases h4 : i < 4
  · have h2 : 2 * i < 8 := by omega
    simp [hi, h4, h2]
  · have h2 : 2 * (i - 4) < 8 := by omega
    have hsub : 4 + (i - 4) = i := by omega
    simp [hi, h4, h2, hsub]

@[simp] theorem simdUzp2_16_zip1_zip2 (u v : BitVec 128) :
    simdUzp2_16 (simdZip1_16 u v) (simdZip2_16 u v) = v := by
  apply eq_of_lane16_eq
  intro i hi
  by_cases h4 : i < 4
  · have h2 : 2 * i + 1 < 8 := by omega
    have hdiv : (2 * i + 1) / 2 = i := by omega
    simp [hi, h4, h2, hdiv]
  · have h2 : 2 * (i - 4) + 1 < 8 := by omega
    have hdiv : 4 + (2 * (i - 4) + 1) / 2 = i := by omega
    simp [hi, h4, h2, hdiv]

@[simp] theorem simdZip1_16_uzp1_uzp2 (u v : BitVec 128) :
    simdZip1_16 (simdUzp1_16 u v) (simdUzp2_16 u v) = u := by
  apply eq_of_lane16_eq
  intro i hi
  have hd8 : i / 2 < 8 := by omega
  have hd4 : i / 2 < 4 := by omega
  by_cases hev : i % 2 = 0
  · have hmul : 2 * (i / 2) = i := by omega
    simp [hi, hd8, hd4, hev, hmul]
  · have hmul : 2 * (i / 2) + 1 = i := by omega
    simp [hi, hd8, hd4, hev, hmul]

@[simp] theorem simdZip2_16_uzp1_uzp2 (u v : BitVec 128) :
    simdZip2_16 (simdUzp1_16 u v) (simdUzp2_16 u v) = v := by
  apply eq_of_lane16_eq
  intro i hi
  have hd8 : 4 + i / 2 < 8 := by omega
  have hnd4 : ¬ (4 + i / 2 < 4) := by omega
  have hsub : 4 + i / 2 - 4 = i / 2 := by omega
  by_cases hev : i % 2 = 0
  · have hmul : 2 * (i / 2) = i := by omega
    simp [hi, hd8, hnd4, hsub, hev, hmul]
  · have hmul : 2 * (i / 2) + 1 = i := by omega
    simp [hi, hd8, hnd4, hsub, hev, hmul]

/-! ## Byte Table Lookup (`TBL` / `TBX`), `REV64`, and `EXT` -/

/-- 1-register byte table lookup (`TBL Vd.16B, {Vn.16B}, Vm.16B`); indices `≥ 16` yield `0#8`. -/
@[expose] def simdTbl1 (tbl idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 tbl k else 0#8)

/-- 2-register byte table lookup (`TBL Vd.16B, {Vn.16B, Vn+1.16B}, Vm.16B`); indices `≥ 32` yield `0#8`. -/
@[expose] def simdTbl2 (t0 t1 idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 t0 k
    else if k < 32 then lane8 t1 (k - 16)
    else 0#8)

/-- 3-register byte table lookup (`TBL Vd.16B, {Vn..Vn+2.16B}, Vm.16B`); indices `≥ 48` yield `0#8`. -/
@[expose] def simdTbl3 (t0 t1 t2 idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 t0 k
    else if k < 32 then lane8 t1 (k - 16)
    else if k < 48 then lane8 t2 (k - 32)
    else 0#8)

/-- 4-register byte table lookup (`TBL Vd.16B, {Vn..Vn+3.16B}, Vm.16B`); indices `≥ 64` yield `0#8`. -/
@[expose] def simdTbl4 (t0 t1 t2 t3 idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 t0 k
    else if k < 32 then lane8 t1 (k - 16)
    else if k < 48 then lane8 t2 (k - 32)
    else if k < 64 then lane8 t3 (k - 48)
    else 0#8)

/-- 1-register byte table lookup with destination merge (`TBX Vd.16B, {Vn.16B}, Vm.16B`);
    indices `≥ 16` preserve `lane8 vd i`. -/
@[expose] def simdTbx1 (vd tbl idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 tbl k else lane8 vd i)

/-- 2-register byte table lookup with destination merge (`TBX Vd.16B, {Vn, Vn+1}, Vm.16B`). -/
@[expose] def simdTbx2 (vd t0 t1 idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 t0 k
    else if k < 32 then lane8 t1 (k - 16)
    else lane8 vd i)

/-- 3-register byte table lookup with destination merge (`TBX Vd.16B, {Vn..Vn+2}, Vm.16B`). -/
@[expose] def simdTbx3 (vd t0 t1 t2 idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 t0 k
    else if k < 32 then lane8 t1 (k - 16)
    else if k < 48 then lane8 t2 (k - 32)
    else lane8 vd i)

/-- 4-register byte table lookup with destination merge (`TBX Vd.16B, {Vn..Vn+3}, Vm.16B`). -/
@[expose] def simdTbx4 (vd t0 t1 t2 t3 idx : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i =>
    let k := (lane8 idx i).toNat
    if k < 16 then lane8 t0 k
    else if k < 32 then lane8 t1 (k - 16)
    else if k < 48 then lane8 t2 (k - 32)
    else if k < 64 then lane8 t3 (k - 48)
    else lane8 vd i)

@[simp] theorem lane8_tbl1 (tbl idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbl1 tbl idx) i =
      if (lane8 idx i).toNat < 16 then lane8 tbl (lane8 idx i).toNat else 0#8 :=
  lane8_ofFn8 _ hi

@[simp] theorem lane8_tbl2 (t0 t1 idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbl2 t0 t1 idx) i =
      let k := (lane8 idx i).toNat
      if k < 16 then lane8 t0 k
      else if k < 32 then lane8 t1 (k - 16)
      else 0#8 :=
  lane8_ofFn8 _ hi

@[simp] theorem lane8_tbl3 (t0 t1 t2 idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbl3 t0 t1 t2 idx) i =
      let k := (lane8 idx i).toNat
      if k < 16 then lane8 t0 k
      else if k < 32 then lane8 t1 (k - 16)
      else if k < 48 then lane8 t2 (k - 32)
      else 0#8 :=
  lane8_ofFn8 _ hi

@[simp] theorem lane8_tbl4 (t0 t1 t2 t3 idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbl4 t0 t1 t2 t3 idx) i =
      let k := (lane8 idx i).toNat
      if k < 16 then lane8 t0 k
      else if k < 32 then lane8 t1 (k - 16)
      else if k < 48 then lane8 t2 (k - 32)
      else if k < 64 then lane8 t3 (k - 48)
      else 0#8 :=
  lane8_ofFn8 _ hi

@[simp] theorem lane8_tbx1 (vd tbl idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbx1 vd tbl idx) i =
      if (lane8 idx i).toNat < 16 then lane8 tbl (lane8 idx i).toNat else lane8 vd i :=
  lane8_ofFn8 _ hi

@[simp] theorem lane8_tbx2 (vd t0 t1 idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbx2 vd t0 t1 idx) i =
      let k := (lane8 idx i).toNat
      if k < 16 then lane8 t0 k
      else if k < 32 then lane8 t1 (k - 16)
      else lane8 vd i :=
  lane8_ofFn8 _ hi

@[simp] theorem lane8_tbx3 (vd t0 t1 t2 idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbx3 vd t0 t1 t2 idx) i =
      let k := (lane8 idx i).toNat
      if k < 16 then lane8 t0 k
      else if k < 32 then lane8 t1 (k - 16)
      else if k < 48 then lane8 t2 (k - 32)
      else lane8 vd i :=
  lane8_ofFn8 _ hi

@[simp] theorem lane8_tbx4 (vd t0 t1 t2 t3 idx : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdTbx4 vd t0 t1 t2 t3 idx) i =
      let k := (lane8 idx i).toNat
      if k < 16 then lane8 t0 k
      else if k < 32 then lane8 t1 (k - 16)
      else if k < 48 then lane8 t2 (k - 32)
      else if k < 64 then lane8 t3 (k - 48)
      else lane8 vd i :=
  lane8_ofFn8 _ hi

/-- Reverse 8-bit lanes within each 64-bit doubleword (`REV64 Vd.16B, Vn.16B`). -/
@[expose] def simdRev64_8 (v : BitVec 128) : BitVec 128 :=
  ofFn8 (fun i => lane8 v (if i < 8 then 7 - i else 23 - i))

/-- Reverse 16-bit lanes within each 64-bit doubleword (`REV64 Vd.8H, Vn.8H`). -/
@[expose] def simdRev64_16 (v : BitVec 128) : BitVec 128 :=
  ofFn16 (fun i => lane16 v (if i < 4 then 3 - i else 11 - i))

/-- Reverse 32-bit lanes within each 64-bit doubleword (`REV64 Vd.4S, Vn.4S`). -/
@[expose] def simdRev64_32 (v : BitVec 128) : BitVec 128 :=
  ofFn32 (fun i => lane32 v (if i < 2 then 1 - i else 5 - i))

@[simp] theorem lane8_simdRev64_8 (v : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdRev64_8 v) i = lane8 v (if i < 8 then 7 - i else 23 - i) :=
  lane8_ofFn8 _ hi

@[simp] theorem lane16_simdRev64_16 (v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdRev64_16 v) i = lane16 v (if i < 4 then 3 - i else 11 - i) :=
  lane16_ofFn16 _ hi

@[simp] theorem lane32_simdRev64_32 (v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdRev64_32 v) i = lane32 v (if i < 2 then 1 - i else 5 - i) :=
  lane32_ofFn32 _ hi

@[simp] theorem simdRev64_8_involutive (v : BitVec 128) :
    simdRev64_8 (simdRev64_8 v) = v := by
  apply eq_of_lane8_eq
  intro i hi
  by_cases h8 : i < 8
  · have hsub16 : 7 - i < 16 := by omega
    have hsub8 : 7 - i < 8 := by omega
    have hinv : 7 - (7 - i) = i := by omega
    simp [hi, h8, hsub16, hsub8, hinv]
  · have hsub16 : 23 - i < 16 := by omega
    have hnsub8 : ¬ (23 - i < 8) := by omega
    have hinv : 23 - (23 - i) = i := by omega
    simp [hi, h8, hsub16, hnsub8, hinv]

@[simp] theorem simdRev64_16_involutive (v : BitVec 128) :
    simdRev64_16 (simdRev64_16 v) = v := by
  apply eq_of_lane16_eq
  intro i hi
  by_cases h4 : i < 4
  · have hsub8 : 3 - i < 8 := by omega
    have hsub4 : 3 - i < 4 := by omega
    have hinv : 3 - (3 - i) = i := by omega
    simp [hi, h4, hsub8, hsub4, hinv]
  · have hsub8 : 11 - i < 8 := by omega
    have hnsub4 : ¬ (11 - i < 4) := by omega
    have hinv : 11 - (11 - i) = i := by omega
    simp [hi, h4, hsub8, hnsub4, hinv]

@[simp] theorem simdRev64_32_involutive (v : BitVec 128) :
    simdRev64_32 (simdRev64_32 v) = v := by
  apply eq_of_lane32_eq
  intro i hi
  by_cases h2 : i < 2
  · have hsub4 : 1 - i < 4 := by omega
    have hsub2 : 1 - i < 2 := by omega
    have hinv : 1 - (1 - i) = i := by omega
    simp [hi, h2, hsub4, hsub2, hinv]
  · have hsub4 : 5 - i < 4 := by omega
    have hnsub2 : ¬ (5 - i < 2) := by omega
    have hinv : 5 - (5 - i) = i := by omega
    simp [hi, h2, hsub4, hnsub2, hinv]

/-- Extract a 128-bit window at byte offset `imm` from `v ++ u` (`EXT Vd.16B, Vn.16B, Vm.16B, #imm`). -/
@[expose] def simdExt (u v : BitVec 128) (imm : Nat) : BitVec 128 :=
  ((v ++ u) >>> (imm * 8)).setWidth 128

@[simp] theorem lane8_simdExt (u v : BitVec 128) (imm : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdExt u v imm) i =
      if i + imm < 16 then lane8 u (i + imm) else lane8 v (i + imm - 16) := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [getLsbD_lane8 _ i k hk]
  have hb : i * 8 + k < 128 := by omega
  simp only [simdExt, BitVec.getLsbD_setWidth, hb, decide_true, Bool.true_and,
             BitVec.getLsbD_ushiftRight, BitVec.getLsbD_append]
  by_cases hlt : i + imm < 16
  · have h128 : imm * 8 + (i * 8 + k) < 128 := by omega
    have hidx : imm * 8 + (i * 8 + k) = (i + imm) * 8 + k := by omega
    simp only [hlt, h128, ↓reduceIte]
    rw [hidx, getLsbD_lane8 u (i + imm) k hk]
  · have hn128 : ¬ (imm * 8 + (i * 8 + k) < 128) := by omega
    have hidx : imm * 8 + (i * 8 + k) - 128 = (i + imm - 16) * 8 + k := by omega
    simp only [hlt, hn128, ↓reduceIte]
    rw [hidx, getLsbD_lane8 v (i + imm - 16) k hk]

/-! ## Signed Saturating Doubling Multiply High (`SQDMULH` / `SQRDMULH`) -/

/-- Clamp mathematical integer `x` to signed 16-bit range `[-32768, 32767]` (`ASL SignedSatQ(x, 16)`). -/
@[expose] def signedSat16 (x : Int) : BitVec 16 :=
  BitVec.ofInt 16 (if 32767 < x then 32767 else if x < -32768 then -32768 else x)

/-- Clamp mathematical integer `x` to signed 32-bit range `[-2147483648, 2147483647]` (`ASL SignedSatQ(x, 32)`). -/
@[expose] def signedSat32 (x : Int) : BitVec 32 :=
  BitVec.ofInt 32 (if 2147483647 < x then 2147483647 else if x < -2147483648 then -2147483648 else x)

/-- Scalar 16-bit signed saturating doubling multiply returning high half (`SQDMULH`). -/
@[expose] def sqdmulh16 (a b : BitVec 16) : BitVec 16 :=
  signedSat16 ((2 * a.toInt * b.toInt) / 65536)

/-- Scalar 16-bit signed saturating rounding doubling multiply returning high half (`SQRDMULH`). -/
@[expose] def sqrdmulh16 (a b : BitVec 16) : BitVec 16 :=
  signedSat16 ((2 * a.toInt * b.toInt + 32768) / 65536)

/-- Whether `sqdmulh16 a b` saturates (`FPSR.QC` trigger predicate). -/
@[expose] def sqdmulh16Sat (a b : BitVec 16) : Bool :=
  let q := (2 * a.toInt * b.toInt) / 65536
  decide (32767 < q ∨ q < -32768)

/-- Whether `sqrdmulh16 a b` saturates (`FPSR.QC` trigger predicate). -/
@[expose] def sqrdmulh16Sat (a b : BitVec 16) : Bool :=
  let q := (2 * a.toInt * b.toInt + 32768) / 65536
  decide (32767 < q ∨ q < -32768)

/-- Scalar 32-bit signed saturating doubling multiply returning high half (`SQDMULH`). -/
@[expose] def sqdmulh32 (a b : BitVec 32) : BitVec 32 :=
  signedSat32 ((2 * a.toInt * b.toInt) / 4294967296)

/-- Scalar 32-bit signed saturating rounding doubling multiply returning high half (`SQRDMULH`). -/
@[expose] def sqrdmulh32 (a b : BitVec 32) : BitVec 32 :=
  signedSat32 ((2 * a.toInt * b.toInt + 2147483648) / 4294967296)

/-- Whether `sqdmulh32 a b` saturates (`FPSR.QC` trigger predicate). -/
@[expose] def sqdmulh32Sat (a b : BitVec 32) : Bool :=
  let q := (2 * a.toInt * b.toInt) / 4294967296
  decide (2147483647 < q ∨ q < -2147483648)

/-- Whether `sqrdmulh32 a b` saturates (`FPSR.QC` trigger predicate). -/
@[expose] def sqrdmulh32Sat (a b : BitVec 32) : Bool :=
  let q := (2 * a.toInt * b.toInt + 2147483648) / 4294967296
  decide (2147483647 < q ∨ q < -2147483648)

/-- Vector 16-bit lane-wise `SQDMULH` (`SQDMULH Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdSqdmulh16 (u v : BitVec 128) : BitVec 128 :=
  simdMap2_16 sqdmulh16 u v

/-- Vector 16-bit lane-wise `SQRDMULH` (`SQRDMULH Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdSqrdmulh16 (u v : BitVec 128) : BitVec 128 :=
  simdMap2_16 sqrdmulh16 u v

/-- Vector 32-bit lane-wise `SQDMULH` (`SQDMULH Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdSqdmulh32 (u v : BitVec 128) : BitVec 128 :=
  simdMap2_32 sqdmulh32 u v

/-- Vector 32-bit lane-wise `SQRDMULH` (`SQRDMULH Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdSqrdmulh32 (u v : BitVec 128) : BitVec 128 :=
  simdMap2_32 sqrdmulh32 u v

private theorem signed_mul_bounds {M u v : Int} (hM : 0 < M)
    (hu1 : -M ≤ u) (hu2 : u ≤ M - 1) (hv1 : -M ≤ v) (hv2 : v ≤ M - 1)
    (hnot : ¬(u = -M ∧ v = -M)) :
    -(M * (M - 1)) ≤ u * v ∧ u * v ≤ M * (M - 1) := by
  constructor
  · by_cases hv : 0 ≤ v
    · have h1 : 0 ≤ (u + M) * v := Int.mul_nonneg (by omega) hv
      have h2 : M * v ≤ M * (M - 1) := Int.mul_le_mul_of_nonneg_left hv2 (by omega)
      rw [Int.add_mul] at h1
      omega
    · have h1 : 0 ≤ (M - 1 - u) * (-v) := Int.mul_nonneg (by omega) (by omega)
      have h2 : (M - 1) * (-v) ≤ (M - 1) * M := Int.mul_le_mul_of_nonneg_left (by omega) (by omega)
      have h3 : (M - 1) * M = M * (M - 1) := Int.mul_comm (M - 1) M
      rw [Int.sub_mul, Int.mul_neg, Int.mul_neg] at h1
      rw [Int.mul_neg] at h2
      omega
  · by_cases hv : 0 ≤ v
    · have h1 : 0 ≤ (M - 1 - u) * v := Int.mul_nonneg (by omega) hv
      have h2 : (M - 1) * v ≤ M * (M - 1) := by
        calc (M - 1) * v ≤ (M - 1) * (M - 1) := Int.mul_le_mul_of_nonneg_left hv2 (by omega)
          _ ≤ M * (M - 1) := Int.mul_le_mul_of_nonneg_right (by omega) (by omega)
      rw [Int.sub_mul] at h1
      omega
    · by_cases hu : u = -M
      · have hv_gt : -(M - 1) ≤ v := by omega
        subst hu
        have h2 : M * (-v) ≤ M * (M - 1) := Int.mul_le_mul_of_nonneg_left (by omega) (by omega)
        have h3 : (-M) * v = M * (-v) := by rw [Int.neg_mul, Int.mul_neg]
        omega
      · have h1 : 0 ≤ (u + (M - 1)) * (-v) := Int.mul_nonneg (by omega) (by omega)
        have h2 : (M - 1) * (-v) ≤ (M - 1) * M :=
          Int.mul_le_mul_of_nonneg_left (by omega) (by omega)
        have h3 : (M - 1) * M = M * (M - 1) := Int.mul_comm (M - 1) M
        rw [Int.add_mul, Int.mul_neg, Int.mul_neg] at h1
        rw [Int.mul_neg] at h2
        omega

private theorem sqdmulh16_prod_bounds {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    -1073709056 ≤ a.toInt * b.toInt ∧ a.toInt * b.toInt ≤ 1073709056 := by
  have ha1 : -32768 ≤ a.toInt := BitVec.le_toInt a
  have ha2 : a.toInt < 32768 := BitVec.toInt_lt
  have hb1 : -32768 ≤ b.toInt := BitVec.le_toInt b
  have hb2 : b.toInt < 32768 := BitVec.toInt_lt
  have hm := signed_mul_bounds (M := 32768) (by omega) ha1 (by omega) hb1 (by omega) h
  omega

private theorem sqdmulh32_prod_bounds {a b : BitVec 32}
    (h : ¬(a.toInt = -2147483648 ∧ b.toInt = -2147483648)) :
    -4611686016279904256 ≤ a.toInt * b.toInt ∧ a.toInt * b.toInt ≤ 4611686016279904256 := by
  have ha1 : -2147483648 ≤ a.toInt := BitVec.le_toInt a
  have ha2 : a.toInt < 2147483648 := BitVec.toInt_lt
  have hb1 : -2147483648 ≤ b.toInt := BitVec.le_toInt b
  have hb2 : b.toInt < 2147483648 := BitVec.toInt_lt
  have hm := signed_mul_bounds (M := 2147483648) (by omega) ha1 (by omega) hb1 (by omega) h
  omega

theorem sqdmulh16_comm (a b : BitVec 16) : sqdmulh16 a b = sqdmulh16 b a := by
  unfold sqdmulh16
  have hmul : 2 * a.toInt * b.toInt = 2 * b.toInt * a.toInt := by
    rw [Int.mul_assoc, Int.mul_comm a.toInt b.toInt, ← Int.mul_assoc]
  rw [hmul]

theorem sqrdmulh16_comm (a b : BitVec 16) : sqrdmulh16 a b = sqrdmulh16 b a := by
  unfold sqrdmulh16
  have hmul : 2 * a.toInt * b.toInt = 2 * b.toInt * a.toInt := by
    rw [Int.mul_assoc, Int.mul_comm a.toInt b.toInt, ← Int.mul_assoc]
  rw [hmul]

@[simp] theorem sqdmulh16_zero_right (a : BitVec 16) : sqdmulh16 a 0#16 = 0#16 := by
  simp [sqdmulh16, signedSat16]

@[simp] theorem sqdmulh16_zero_left (b : BitVec 16) : sqdmulh16 0#16 b = 0#16 := by
  simp [sqdmulh16, signedSat16]

@[simp] theorem sqrdmulh16_zero_right (a : BitVec 16) : sqrdmulh16 a 0#16 = 0#16 := by
  simp [sqrdmulh16, signedSat16]

@[simp] theorem sqrdmulh16_zero_left (b : BitVec 16) : sqrdmulh16 0#16 b = 0#16 := by
  simp [sqrdmulh16, signedSat16]

@[simp] theorem sqdmulh16_min_min : sqdmulh16 0x8000#16 0x8000#16 = 0x7fff#16 := by
  decide

@[simp] theorem sqrdmulh16_min_min : sqrdmulh16 0x8000#16 0x8000#16 = 0x7fff#16 := by
  decide

theorem sqdmulh16_toInt_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    (sqdmulh16 a b).toInt = (2 * a.toInt * b.toInt) / 65536 := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh16_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  let q := (2 * a.toInt * b.toInt) / 65536
  change (BitVec.ofInt 16 (if 32767 < q then 32767 else if q < -32768 then -32768 else q)).toInt = q
  have hq_lo : -32768 ≤ q := by omega
  have hq_hi : q ≤ 32767 := by omega
  have hclamp : (if 32767 < q then 32767 else if q < -32768 then -32768 else q) = q := by omega
  rw [hclamp]
  exact BitVec.toInt_ofInt_eq_self (by omega) hq_lo (by omega)

theorem sqdmulh16_toInt_fdiv_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    (sqdmulh16 a b).toInt = (2 * a.toInt * b.toInt).fdiv 65536 := by
  rw [sqdmulh16_toInt_of_not_min h, Int.fdiv_eq_ediv_of_nonneg _ (by omega)]

theorem sqdmulh16_toInt_shiftRight_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    (sqdmulh16 a b).toInt = (2 * a.toInt * b.toInt) >>> 16 := by
  rw [sqdmulh16_toInt_of_not_min h, Int.shiftRight_eq_div_pow]
  rfl

theorem sqdmulh16_of_abs_lt {a b : BitVec 16} (hb : b.toInt.natAbs < 32768) :
    (sqdmulh16 a b).toInt = (2 * a.toInt * b.toInt) / 65536 :=
  sqdmulh16_toInt_of_not_min (by omega)

theorem sqdmulh16_of_abs_lt_left {a b : BitVec 16} (ha : a.toInt.natAbs < 32768) :
    (sqdmulh16 a b).toInt = (2 * a.toInt * b.toInt) / 65536 :=
  sqdmulh16_toInt_of_not_min (by omega)

theorem sqdmulh16_fdiv_of_abs_lt {a b : BitVec 16} (hb : b.toInt.natAbs < 32768) :
    (sqdmulh16 a b).toInt = (2 * a.toInt * b.toInt).fdiv 65536 :=
  sqdmulh16_toInt_fdiv_of_not_min (by omega)

theorem sqrdmulh16_toInt_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    (sqrdmulh16 a b).toInt = (2 * a.toInt * b.toInt + 32768) / 65536 := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh16_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  let q := (2 * a.toInt * b.toInt + 32768) / 65536
  change (BitVec.ofInt 16 (if 32767 < q then 32767 else if q < -32768 then -32768 else q)).toInt = q
  have hq_lo : -32768 ≤ q := by omega
  have hq_hi : q ≤ 32767 := by omega
  have hclamp : (if 32767 < q then 32767 else if q < -32768 then -32768 else q) = q := by omega
  rw [hclamp]
  exact BitVec.toInt_ofInt_eq_self (by omega) hq_lo (by omega)

theorem sqrdmulh16_toInt_fdiv_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    (sqrdmulh16 a b).toInt = (2 * a.toInt * b.toInt + 32768).fdiv 65536 := by
  rw [sqrdmulh16_toInt_of_not_min h, Int.fdiv_eq_ediv_of_nonneg _ (by omega)]

theorem sqrdmulh16_toInt_shiftRight_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    (sqrdmulh16 a b).toInt = (2 * a.toInt * b.toInt + 32768) >>> 16 := by
  rw [sqrdmulh16_toInt_of_not_min h, Int.shiftRight_eq_div_pow]
  rfl

theorem sqrdmulh16_of_abs_lt {a b : BitVec 16} (hb : b.toInt.natAbs < 32768) :
    (sqrdmulh16 a b).toInt = (2 * a.toInt * b.toInt + 32768) / 65536 :=
  sqrdmulh16_toInt_of_not_min (by omega)

theorem sqrdmulh16_of_abs_lt_left {a b : BitVec 16} (ha : a.toInt.natAbs < 32768) :
    (sqrdmulh16 a b).toInt = (2 * a.toInt * b.toInt + 32768) / 65536 :=
  sqrdmulh16_toInt_of_not_min (by omega)

theorem sqrdmulh16_fdiv_of_abs_lt {a b : BitVec 16} (hb : b.toInt.natAbs < 32768) :
    (sqrdmulh16 a b).toInt = (2 * a.toInt * b.toInt + 32768).fdiv 65536 :=
  sqrdmulh16_toInt_fdiv_of_not_min (by omega)

theorem sqdmulh16Sat_eq_false_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    sqdmulh16Sat a b = false := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh16_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  unfold sqdmulh16Sat
  simp only [decide_eq_false_iff_not]
  omega

theorem sqrdmulh16Sat_eq_false_of_not_min {a b : BitVec 16}
    (h : ¬(a.toInt = -32768 ∧ b.toInt = -32768)) :
    sqrdmulh16Sat a b = false := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh16_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  unfold sqrdmulh16Sat
  simp only [decide_eq_false_iff_not]
  omega

theorem sqdmulh16Sat_iff (a b : BitVec 16) :
    sqdmulh16Sat a b = true ↔ a.toInt = -32768 ∧ b.toInt = -32768 := by
  constructor
  · intro hsat
    apply Classical.byContradiction
    intro hnot
    rw [sqdmulh16Sat_eq_false_of_not_min hnot] at hsat
    contradiction
  · intro ⟨ha, hb⟩
    unfold sqdmulh16Sat
    rw [ha, hb]
    decide

theorem sqrdmulh16Sat_iff (a b : BitVec 16) :
    sqrdmulh16Sat a b = true ↔ a.toInt = -32768 ∧ b.toInt = -32768 := by
  constructor
  · intro hsat
    apply Classical.byContradiction
    intro hnot
    rw [sqrdmulh16Sat_eq_false_of_not_min hnot] at hsat
    contradiction
  · intro ⟨ha, hb⟩
    unfold sqrdmulh16Sat
    rw [ha, hb]
    decide

/-! ### 32-Bit `SQDMULH` / `SQRDMULH` Non-Saturation Bridge -/

theorem sqdmulh32_toInt_of_not_min {a b : BitVec 32}
    (h : ¬(a.toInt = -2147483648 ∧ b.toInt = -2147483648)) :
    (sqdmulh32 a b).toInt = (2 * a.toInt * b.toInt) / 4294967296 := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh32_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  let q := (2 * a.toInt * b.toInt) / 4294967296
  change (BitVec.ofInt 32
    (if 2147483647 < q then 2147483647 else if q < -2147483648 then -2147483648 else q)).toInt = q
  have hq_lo : -2147483648 ≤ q := by omega
  have hq_hi : q ≤ 2147483647 := by omega
  have hclamp : (if 2147483647 < q then 2147483647 else if q < -2147483648 then -2147483648 else q) = q := by omega
  rw [hclamp]
  exact BitVec.toInt_ofInt_eq_self (by omega) hq_lo (by omega)

theorem sqdmulh32_of_abs_lt {a b : BitVec 32} (hb : b.toInt.natAbs < 2147483648) :
    (sqdmulh32 a b).toInt = (2 * a.toInt * b.toInt) / 4294967296 :=
  sqdmulh32_toInt_of_not_min (by omega)

theorem sqrdmulh32_toInt_of_not_min {a b : BitVec 32}
    (h : ¬(a.toInt = -2147483648 ∧ b.toInt = -2147483648)) :
    (sqrdmulh32 a b).toInt = (2 * a.toInt * b.toInt + 2147483648) / 4294967296 := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh32_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  let q := (2 * a.toInt * b.toInt + 2147483648) / 4294967296
  change (BitVec.ofInt 32
    (if 2147483647 < q then 2147483647 else if q < -2147483648 then -2147483648 else q)).toInt = q
  have hq_lo : -2147483648 ≤ q := by omega
  have hq_hi : q ≤ 2147483647 := by omega
  have hclamp : (if 2147483647 < q then 2147483647 else if q < -2147483648 then -2147483648 else q) = q := by omega
  rw [hclamp]
  exact BitVec.toInt_ofInt_eq_self (by omega) hq_lo (by omega)

theorem sqrdmulh32_of_abs_lt {a b : BitVec 32} (hb : b.toInt.natAbs < 2147483648) :
    (sqrdmulh32 a b).toInt = (2 * a.toInt * b.toInt + 2147483648) / 4294967296 :=
  sqrdmulh32_toInt_of_not_min (by omega)

theorem sqdmulh32Sat_eq_false_of_not_min {a b : BitVec 32}
    (h : ¬(a.toInt = -2147483648 ∧ b.toInt = -2147483648)) :
    sqdmulh32Sat a b = false := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh32_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  unfold sqdmulh32Sat
  simp only [decide_eq_false_iff_not]
  omega

theorem sqrdmulh32Sat_eq_false_of_not_min {a b : BitVec 32}
    (h : ¬(a.toInt = -2147483648 ∧ b.toInt = -2147483648)) :
    sqrdmulh32Sat a b = false := by
  obtain ⟨hlo_p, hhi_p⟩ := sqdmulh32_prod_bounds h
  have hp : 2 * a.toInt * b.toInt = 2 * (a.toInt * b.toInt) := Int.mul_assoc 2 a.toInt b.toInt
  unfold sqrdmulh32Sat
  simp only [decide_eq_false_iff_not]
  omega

theorem sqdmulh32Sat_iff (a b : BitVec 32) :
    sqdmulh32Sat a b = true ↔ a.toInt = -2147483648 ∧ b.toInt = -2147483648 := by
  constructor
  · intro hsat
    apply Classical.byContradiction
    intro hnot
    rw [sqdmulh32Sat_eq_false_of_not_min hnot] at hsat
    contradiction
  · intro ⟨ha, hb⟩
    unfold sqdmulh32Sat
    rw [ha, hb]
    decide

theorem sqrdmulh32Sat_iff (a b : BitVec 32) :
    sqrdmulh32Sat a b = true ↔ a.toInt = -2147483648 ∧ b.toInt = -2147483648 := by
  constructor
  · intro hsat
    apply Classical.byContradiction
    intro hnot
    rw [sqrdmulh32Sat_eq_false_of_not_min hnot] at hsat
    contradiction
  · intro ⟨ha, hb⟩
    unfold sqrdmulh32Sat
    rw [ha, hb]
    decide

/-! ### Vector `SQDMULH` / `SQRDMULH` Lane Indexing -/

@[simp] theorem lane16_simdSqdmulh16 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdSqdmulh16 u v) i = sqdmulh16 (lane16 u i) (lane16 v i) :=
  lane16_simdMap2_16 _ u v hi

@[simp] theorem lane16_simdSqrdmulh16 (u v : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdSqrdmulh16 u v) i = sqrdmulh16 (lane16 u i) (lane16 v i) :=
  lane16_simdMap2_16 _ u v hi

@[simp] theorem lane32_simdSqdmulh32 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdSqdmulh32 u v) i = sqdmulh32 (lane32 u i) (lane32 v i) :=
  lane32_simdMap2_32 _ u v hi

@[simp] theorem lane32_simdSqrdmulh32 (u v : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdSqrdmulh32 u v) i = sqrdmulh32 (lane32 u i) (lane32 v i) :=
  lane32_simdMap2_32 _ u v hi

theorem sLane16_simdSqdmulh16_of_abs_lt (u v : BitVec 128) {i : Nat} (hi : i < 8)
    (hb : (sLane16 v i).natAbs < 32768) :
    sLane16 (simdSqdmulh16 u v) i = (2 * sLane16 u i * sLane16 v i) / 65536 := by
  simp only [sLane16, lane16_simdSqdmulh16 u v hi]
  exact sqdmulh16_of_abs_lt hb

theorem sLane16_simdSqrdmulh16_of_abs_lt (u v : BitVec 128) {i : Nat} (hi : i < 8)
    (hb : (sLane16 v i).natAbs < 32768) :
    sLane16 (simdSqrdmulh16 u v) i = (2 * sLane16 u i * sLane16 v i + 32768) / 65536 := by
  simp only [sLane16, lane16_simdSqrdmulh16 u v hi]
  exact sqrdmulh16_of_abs_lt hb

theorem sLane32_simdSqdmulh32_of_abs_lt (u v : BitVec 128) {i : Nat} (hi : i < 4)
    (hb : (sLane32 v i).natAbs < 2147483648) :
    sLane32 (simdSqdmulh32 u v) i = (2 * sLane32 u i * sLane32 v i) / 4294967296 := by
  simp only [sLane32, lane32_simdSqdmulh32 u v hi]
  exact sqdmulh32_of_abs_lt hb

theorem sLane32_simdSqrdmulh32_of_abs_lt (u v : BitVec 128) {i : Nat} (hi : i < 4)
    (hb : (sLane32 v i).natAbs < 2147483648) :
    sLane32 (simdSqrdmulh32 u v) i = (2 * sLane32 u i * sLane32 v i + 2147483648) / 4294967296 := by
  simp only [sLane32, lane32_simdSqrdmulh32 u v hi]
  exact sqrdmulh32_of_abs_lt hb

/-! ## Multiply-Accumulate (`MLA` / `MLS`), Shift-Accumulate (`USRA` / `SSRA`),
    Narrowing (`XTN` / `XTN2`, `SHRN` / `SHRN2`), Bitwise Select (`BSL` / `BIT` / `BIF`),
    and 64-Bit Rotation Identities -/

/-- 16-lane 8-bit multiply-accumulate (`MLA Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdMla8 (vd vn vm : BitVec 128) : BitVec 128 :=
  ofFn8 fun i => lane8 vd i + lane8 vn i * lane8 vm i

/-- 8-lane 16-bit multiply-accumulate (`MLA Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdMla16 (vd vn vm : BitVec 128) : BitVec 128 :=
  ofFn16 fun i => lane16 vd i + lane16 vn i * lane16 vm i

/-- 4-lane 32-bit multiply-accumulate (`MLA Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdMla32 (vd vn vm : BitVec 128) : BitVec 128 :=
  ofFn32 fun i => lane32 vd i + lane32 vn i * lane32 vm i

/-- 16-lane 8-bit multiply-subtract (`MLS Vd.16B, Vn.16B, Vm.16B`). -/
@[expose] def simdMls8 (vd vn vm : BitVec 128) : BitVec 128 :=
  ofFn8 fun i => lane8 vd i - lane8 vn i * lane8 vm i

/-- 8-lane 16-bit multiply-subtract (`MLS Vd.8H, Vn.8H, Vm.8H`). -/
@[expose] def simdMls16 (vd vn vm : BitVec 128) : BitVec 128 :=
  ofFn16 fun i => lane16 vd i - lane16 vn i * lane16 vm i

/-- 4-lane 32-bit multiply-subtract (`MLS Vd.4S, Vn.4S, Vm.4S`). -/
@[expose] def simdMls32 (vd vn vm : BitVec 128) : BitVec 128 :=
  ofFn32 fun i => lane32 vd i - lane32 vn i * lane32 vm i

/-- 8-bit lane indexing for `simdMla8`. -/
@[simp] theorem lane8_simdMla8 (vd vn vm : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdMla8 vd vn vm) i = lane8 vd i + lane8 vn i * lane8 vm i :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdMla16`. -/
@[simp] theorem lane16_simdMla16 (vd vn vm : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdMla16 vd vn vm) i = lane16 vd i + lane16 vn i * lane16 vm i :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdMla32`. -/
@[simp] theorem lane32_simdMla32 (vd vn vm : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdMla32 vd vn vm) i = lane32 vd i + lane32 vn i * lane32 vm i :=
  lane32_ofFn32 _ hi

/-- 8-bit lane indexing for `simdMls8`. -/
@[simp] theorem lane8_simdMls8 (vd vn vm : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdMls8 vd vn vm) i = lane8 vd i - lane8 vn i * lane8 vm i :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdMls16`. -/
@[simp] theorem lane16_simdMls16 (vd vn vm : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdMls16 vd vn vm) i = lane16 vd i - lane16 vn i * lane16 vm i :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdMls32`. -/
@[simp] theorem lane32_simdMls32 (vd vn vm : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdMls32 vd vn vm) i = lane32 vd i - lane32 vn i * lane32 vm i :=
  lane32_ofFn32 _ hi

/-- Unsigned right shift and accumulate on 16 8-bit lanes (`USRA Vd.16B, Vn.16B, #s`). -/
@[expose] def simdUsra8 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn8 fun i => lane8 vd i + (lane8 vn i >>> s)

/-- Unsigned right shift and accumulate on 8 16-bit lanes (`USRA Vd.8H, Vn.8H, #s`). -/
@[expose] def simdUsra16 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn16 fun i => lane16 vd i + (lane16 vn i >>> s)

/-- Unsigned right shift and accumulate on 4 32-bit lanes (`USRA Vd.4S, Vn.4S, #s`). -/
@[expose] def simdUsra32 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn32 fun i => lane32 vd i + (lane32 vn i >>> s)

/-- Unsigned right shift and accumulate on 2 64-bit lanes (`USRA Vd.2D, Vn.2D, #s`). -/
@[expose] def simdUsra64 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn64 fun i => lane64 vd i + (lane64 vn i >>> s)

/-- Signed right shift and accumulate on 16 8-bit lanes (`SSRA Vd.16B, Vn.16B, #s`). -/
@[expose] def simdSsra8 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn8 fun i => lane8 vd i + (lane8 vn i).sshiftRight s

/-- Signed right shift and accumulate on 8 16-bit lanes (`SSRA Vd.8H, Vn.8H, #s`). -/
@[expose] def simdSsra16 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn16 fun i => lane16 vd i + (lane16 vn i).sshiftRight s

/-- Signed right shift and accumulate on 4 32-bit lanes (`SSRA Vd.4S, Vn.4S, #s`). -/
@[expose] def simdSsra32 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn32 fun i => lane32 vd i + (lane32 vn i).sshiftRight s

/-- Signed right shift and accumulate on 2 64-bit lanes (`SSRA Vd.2D, Vn.2D, #s`). -/
@[expose] def simdSsra64 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn64 fun i => lane64 vd i + (lane64 vn i).sshiftRight s

/-- 8-bit lane indexing for `simdUsra8`. -/
@[simp] theorem lane8_simdUsra8 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdUsra8 vd vn s) i = lane8 vd i + (lane8 vn i >>> s) :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdUsra16`. -/
@[simp] theorem lane16_simdUsra16 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    lane16 (simdUsra16 vd vn s) i = lane16 vd i + (lane16 vn i >>> s) :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdUsra32`. -/
@[simp] theorem lane32_simdUsra32 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    lane32 (simdUsra32 vd vn s) i = lane32 vd i + (lane32 vn i >>> s) :=
  lane32_ofFn32 _ hi

/-- 64-bit lane indexing for `simdUsra64`. -/
@[simp] theorem lane64_simdUsra64 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 2) :
    lane64 (simdUsra64 vd vn s) i = lane64 vd i + (lane64 vn i >>> s) :=
  lane64_ofFn64 _ hi

/-- 8-bit lane indexing for `simdSsra8`. -/
@[simp] theorem lane8_simdSsra8 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdSsra8 vd vn s) i = lane8 vd i + (lane8 vn i).sshiftRight s :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdSsra16`. -/
@[simp] theorem lane16_simdSsra16 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    lane16 (simdSsra16 vd vn s) i = lane16 vd i + (lane16 vn i).sshiftRight s :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdSsra32`. -/
@[simp] theorem lane32_simdSsra32 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    lane32 (simdSsra32 vd vn s) i = lane32 vd i + (lane32 vn i).sshiftRight s :=
  lane32_ofFn32 _ hi

/-- 64-bit lane indexing for `simdSsra64`. -/
@[simp] theorem lane64_simdSsra64 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 2) :
    lane64 (simdSsra64 vd vn s) i = lane64 vd i + (lane64 vn i).sshiftRight s :=
  lane64_ofFn64 _ hi

/-- Extract narrow 16-bit -> 8-bit low half (`XTN Vd.8B, Vn.8H`, zeroing high 64 bits). -/
@[expose] def simdXtn8 (vn : BitVec 128) : BitVec 128 :=
  ofFn8 fun i => if i < 8 then (lane16 vn i).truncate 8 else 0#8

/-- Extract narrow 32-bit -> 16-bit low half (`XTN Vd.4H, Vn.4S`, zeroing high 64 bits). -/
@[expose] def simdXtn16 (vn : BitVec 128) : BitVec 128 :=
  ofFn16 fun i => if i < 4 then (lane32 vn i).truncate 16 else 0#16

/-- Extract narrow 64-bit -> 32-bit low half (`XTN Vd.2S, Vn.2D`, zeroing high 64 bits). -/
@[expose] def simdXtn32 (vn : BitVec 128) : BitVec 128 :=
  ofFn32 fun i => if i < 2 then (lane64 vn i).truncate 32 else 0#32

/-- Extract narrow 16-bit -> 8-bit high half (`XTN2 Vd.16B, Vn.8H`, keeping low 64 bits of `vd`). -/
@[expose] def simdXtn2_8 (vd vn : BitVec 128) : BitVec 128 :=
  ofFn8 fun i => if i < 8 then lane8 vd i else (lane16 vn (i - 8)).truncate 8

/-- Extract narrow 32-bit -> 16-bit high half (`XTN2 Vd.8H, Vn.4S`, keeping low 64 bits of `vd`). -/
@[expose] def simdXtn2_16 (vd vn : BitVec 128) : BitVec 128 :=
  ofFn16 fun i => if i < 4 then lane16 vd i else (lane32 vn (i - 4)).truncate 16

/-- Extract narrow 64-bit -> 32-bit high half (`XTN2 Vd.4S, Vn.2D`, keeping low 64 bits of `vd`). -/
@[expose] def simdXtn2_32 (vd vn : BitVec 128) : BitVec 128 :=
  ofFn32 fun i => if i < 2 then lane32 vd i else (lane64 vn (i - 2)).truncate 32

/-- 8-bit lane indexing for `simdXtn8`. -/
@[simp] theorem lane8_simdXtn8 (vn : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdXtn8 vn) i = if i < 8 then (lane16 vn i).truncate 8 else 0#8 :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdXtn16`. -/
@[simp] theorem lane16_simdXtn16 (vn : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdXtn16 vn) i = if i < 4 then (lane32 vn i).truncate 16 else 0#16 :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdXtn32`. -/
@[simp] theorem lane32_simdXtn32 (vn : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdXtn32 vn) i = if i < 2 then (lane64 vn i).truncate 32 else 0#32 :=
  lane32_ofFn32 _ hi

/-- 8-bit lane indexing for `simdXtn2_8`. -/
@[simp] theorem lane8_simdXtn2_8 (vd vn : BitVec 128) {i : Nat} (hi : i < 16) :
    lane8 (simdXtn2_8 vd vn) i =
      if i < 8 then lane8 vd i else (lane16 vn (i - 8)).truncate 8 :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdXtn2_16`. -/
@[simp] theorem lane16_simdXtn2_16 (vd vn : BitVec 128) {i : Nat} (hi : i < 8) :
    lane16 (simdXtn2_16 vd vn) i =
      if i < 4 then lane16 vd i else (lane32 vn (i - 4)).truncate 16 :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdXtn2_32`. -/
@[simp] theorem lane32_simdXtn2_32 (vd vn : BitVec 128) {i : Nat} (hi : i < 4) :
    lane32 (simdXtn2_32 vd vn) i =
      if i < 2 then lane32 vd i else (lane64 vn (i - 2)).truncate 32 :=
  lane32_ofFn32 _ hi

/-- Shift right narrow 16-bit -> 8-bit low half (`SHRN Vd.8B, Vn.8H, #s`). -/
@[expose] def simdShrn8 (vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn8 fun i => if i < 8 then (lane16 vn i >>> s).truncate 8 else 0#8

/-- Shift right narrow 32-bit -> 16-bit low half (`SHRN Vd.4H, Vn.4S, #s`). -/
@[expose] def simdShrn16 (vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn16 fun i => if i < 4 then (lane32 vn i >>> s).truncate 16 else 0#16

/-- Shift right narrow 64-bit -> 32-bit low half (`SHRN Vd.2S, Vn.2D, #s`). -/
@[expose] def simdShrn32 (vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn32 fun i => if i < 2 then (lane64 vn i >>> s).truncate 32 else 0#32

/-- Shift right narrow 16-bit -> 8-bit high half (`SHRN2 Vd.16B, Vn.8H, #s`). -/
@[expose] def simdShrn2_8 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn8 fun i => if i < 8 then lane8 vd i else (lane16 vn (i - 8) >>> s).truncate 8

/-- Shift right narrow 32-bit -> 16-bit high half (`SHRN2 Vd.8H, Vn.4S, #s`). -/
@[expose] def simdShrn2_16 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn16 fun i => if i < 4 then lane16 vd i else (lane32 vn (i - 4) >>> s).truncate 16

/-- Shift right narrow 64-bit -> 32-bit high half (`SHRN2 Vd.4S, Vn.2D, #s`). -/
@[expose] def simdShrn2_32 (vd vn : BitVec 128) (s : Nat) : BitVec 128 :=
  ofFn32 fun i => if i < 2 then lane32 vd i else (lane64 vn (i - 2) >>> s).truncate 32

/-- 8-bit lane indexing for `simdShrn8`. -/
@[simp] theorem lane8_simdShrn8 (vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdShrn8 vn s) i = if i < 8 then (lane16 vn i >>> s).truncate 8 else 0#8 :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdShrn16`. -/
@[simp] theorem lane16_simdShrn16 (vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    lane16 (simdShrn16 vn s) i = if i < 4 then (lane32 vn i >>> s).truncate 16 else 0#16 :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdShrn32`. -/
@[simp] theorem lane32_simdShrn32 (vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    lane32 (simdShrn32 vn s) i = if i < 2 then (lane64 vn i >>> s).truncate 32 else 0#32 :=
  lane32_ofFn32 _ hi

/-- 8-bit lane indexing for `simdShrn2_8`. -/
@[simp] theorem lane8_simdShrn2_8 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 16) :
    lane8 (simdShrn2_8 vd vn s) i =
      if i < 8 then lane8 vd i else (lane16 vn (i - 8) >>> s).truncate 8 :=
  lane8_ofFn8 _ hi

/-- 16-bit lane indexing for `simdShrn2_16`. -/
@[simp] theorem lane16_simdShrn2_16 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 8) :
    lane16 (simdShrn2_16 vd vn s) i =
      if i < 4 then lane16 vd i else (lane32 vn (i - 4) >>> s).truncate 16 :=
  lane16_ofFn16 _ hi

/-- 32-bit lane indexing for `simdShrn2_32`. -/
@[simp] theorem lane32_simdShrn2_32 (vd vn : BitVec 128) (s : Nat) {i : Nat} (hi : i < 4) :
    lane32 (simdShrn2_32 vd vn s) i =
      if i < 2 then lane32 vd i else (lane64 vn (i - 2) >>> s).truncate 32 :=
  lane32_ofFn32 _ hi

/-- Bitwise select (`BSL Vd.16B, Vn.16B, Vm.16B`: select `vn` where `vd` is `1`, `vm` where `0`). -/
@[expose] def simdBsl (vd vn vm : BitVec 128) : BitVec 128 :=
  (vn &&& vd) ||| (vm &&& ~~~vd)

/-- Bitwise insert if true (`BIT Vd.16B, Vn.16B, Vm.16B`: select `vn` where `vm` is `1`, `vd` where `0`). -/
@[expose] def simdBit (vd vn vm : BitVec 128) : BitVec 128 :=
  (vn &&& vm) ||| (vd &&& ~~~vm)

/-- Bitwise insert if false (`BIF Vd.16B, Vn.16B, Vm.16B`: select `vn` where `vm` is `0`, `vd` where `1`). -/
@[expose] def simdBif (vd vn vm : BitVec 128) : BitVec 128 :=
  (vn &&& ~~~vm) ||| (vd &&& vm)

/-- XOR-mask form of `BSL` equals `simdBsl`. -/
theorem simdBsl_xor_eq (vd vn vm : BitVec 128) :
    (((vn ^^^ vm) &&& vd) ^^^ vm) = simdBsl vd vn vm := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp only [simdBsl, BitVec.getLsbD_xor, BitVec.getLsbD_and, BitVec.getLsbD_or,
    BitVec.getLsbD_not, hk, decide_true, Bool.true_and]
  cases vn.getLsbD k <;> cases vm.getLsbD k <;> cases vd.getLsbD k <;> rfl

/-- XOR-mask form of `BIT` equals `simdBit`. -/
theorem simdBit_xor_eq (vd vn vm : BitVec 128) :
    (vd ^^^ ((vd ^^^ vn) &&& vm)) = simdBit vd vn vm := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp only [simdBit, BitVec.getLsbD_xor, BitVec.getLsbD_and, BitVec.getLsbD_or,
    BitVec.getLsbD_not, hk, decide_true, Bool.true_and]
  cases vd.getLsbD k <;> cases vn.getLsbD k <;> cases vm.getLsbD k <;> rfl

/-- XOR-mask form of `BIF` equals `simdBif`. -/
theorem simdBif_xor_eq (vd vn vm : BitVec 128) :
    (vd ^^^ ((vd ^^^ vn) &&& ~~~vm)) = simdBif vd vn vm := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp only [simdBif, BitVec.getLsbD_xor, BitVec.getLsbD_and, BitVec.getLsbD_or,
    BitVec.getLsbD_not, hk, decide_true, Bool.true_and]
  cases vd.getLsbD k <;> cases vn.getLsbD k <;> cases vm.getLsbD k <;> rfl

/-- Disjoint shift-add `(x <<< s) + (x >>> (64 - s))` equals `x.rotateLeft s` (`1 ≤ s ≤ 63`),
    bridging the `SHL` + `USRA` 64-bit lane rotation idiom. -/
theorem shl_add_ushr_eq_rotateLeft (x : BitVec 64) (s : Nat) (hs1 : 1 ≤ s) (hs63 : s ≤ 63) :
    (x <<< s) + (x >>> (64 - s)) = x.rotateLeft s := by
  have hor : (x <<< s) + (x >>> (64 - s)) = (x <<< s) ||| (x >>> (64 - s)) := by
    apply BitVec.add_eq_or_of_and_eq_zero
    apply BitVec.eq_of_getLsbD_eq
    intro j hj
    rw [BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ushiftRight]
    simp only [hj, decide_true, Bool.true_and, BitVec.getLsbD_zero]
    by_cases hjs : j < s
    · simp [hjs]
    · have hge : 64 ≤ 64 - s + j := by omega
      rw [BitVec.getLsbD_of_ge x (64 - s + j) hge]
      simp
  rw [hor]
  apply BitVec.eq_of_getLsbD_eq
  intro j hj
  rw [BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ushiftRight,
      BitVec.getLsbD_rotateLeft]
  have hmod : s % 64 = s := Nat.mod_eq_of_lt (by omega)
  simp only [hj, decide_true, Bool.true_and, hmod]
  by_cases hjs : j < s
  · simp [hjs]
  · have hge : 64 ≤ 64 - s + j := by omega
    rw [BitVec.getLsbD_of_ge x (64 - s + j) hge]
    simp [hjs]

/-- `(x + x) + (x >>> 63)` equals `x.rotateLeft 1` (`ADD` + `USRA #63` 1-bit rotation idiom). -/
theorem add_self_add_ushr63_eq_rotateLeft1 (x : BitVec 64) :
    (x + x) + (x >>> 63) = x.rotateLeft 1 := by
  have h2 : x + x = x <<< 1 := by bv_omega
  rw [h2]
  exact shl_add_ushr_eq_rotateLeft x 1 (by decide) (by decide)

end Carbon.Pure
