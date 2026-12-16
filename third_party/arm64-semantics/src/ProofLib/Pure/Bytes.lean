/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Pure.Bytes

/-!
# Pure Little-Endian Byte/Word Encoding and Subslice Algebra (`ProofLib.Pure.Bytes`)

- **Layer / Role**: Untrusted pure proof library (`ProofLib.Pure`, `Init` + `Arm64.Trusted.Pure`
  only).
- **Purpose**: Unifies all trusted little-endian byte/word operations in
  `Arm64.Trusted.Pure.Bytes` (`Arm64.Obj.bytesLE`, `Arm64.Obj.bytesOfWordLE`,
  `Arm64.Obj.wordOfBytesLE`, `Arm64.leBytes16`/`32`/`64`/`128`,
  `Arm64.word16OfBytesLE`/`32`/`64`/`128`, and `Arm64.Process.listGetByte`/`listReadU*LE`),
  establishes exact encode/decode roundtrips and ELF prefix-invariance lemmas, and provides
  byte-buffer subslice combinators (`readSlice`, `writeSlice`).
-/

@[expose] public section

namespace Carbon.Pure

/-! ## Little-Endian Encoding Lengths -/

/-- Length of `n`-byte little-endian encoding `Arm64.Obj.bytesLE n v` is `n`. -/
@[simp] theorem bytesLE_length (n : Nat) (v : BitVec 64) :
    (Arm64.Obj.bytesLE n v).length = n := by
  simp [Arm64.Obj.bytesLE]

/-- Length of 32-bit little-endian word encoding `Arm64.Obj.bytesOfWordLE w` is `4`. -/
@[simp] theorem bytesOfWordLE_length (w : BitVec 32) :
    (Arm64.Obj.bytesOfWordLE w).length = 4 :=
  rfl

/-- Length of 16-bit little-endian byte encoding `Arm64.leBytes16 v` is `2`. -/
@[simp] theorem leBytes16_length (v : BitVec 16) :
    (Arm64.leBytes16 v).length = 2 :=
  rfl

/-- Length of 32-bit little-endian byte encoding `Arm64.leBytes32 v` is `4`. -/
@[simp] theorem leBytes32_length (v : BitVec 32) :
    (Arm64.leBytes32 v).length = 4 :=
  rfl

/-- Length of 64-bit little-endian byte encoding `Arm64.leBytes64 v` is `8`. -/
@[simp] theorem leBytes64_length (v : BitVec 64) :
    (Arm64.leBytes64 v).length = 8 :=
  rfl

/-- Length of 128-bit little-endian byte encoding `Arm64.leBytes128 v` is `16`. -/
@[simp] theorem leBytes128_length (v : BitVec 128) :
    (Arm64.leBytes128 v).length = 16 :=
  rfl

/-! ## Unification of Trusted Little-Endian Definitions -/

private theorem extractLsb'_zeroExtend_of_le {w₁ w₂ : Nat} (v : BitVec w₁) (start len : Nat)
    (h : start + len ≤ w₁) (hw : w₁ ≤ w₂) :
    (v.zeroExtend w₂).extractLsb' start len = v.extractLsb' start len := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_extractLsb', BitVec.zeroExtend_eq_setWidth,
      BitVec.getLsbD_setWidth]
  have hlt : start + i < w₂ := by omega
  simp [hi, hlt]

/-- Unify 16-bit little-endian `Arm64.leBytes16 v` with 2-byte `Arm64.Obj.bytesLE 2 (v.zeroExtend 64)`. -/
theorem leBytes16_eq_bytesLE (v : BitVec 16) :
    Arm64.leBytes16 v = Arm64.Obj.bytesLE 2 (v.zeroExtend 64) := by
  have h0 := extractLsb'_zeroExtend_of_le v 0 8 (by omega) (by omega : 16 ≤ 64)
  have h8 := extractLsb'_zeroExtend_of_le v 8 8 (by omega) (by omega : 16 ≤ 64)
  change [v.extractLsb' 0 8, v.extractLsb' 8 8] =
    [(v.zeroExtend 64).extractLsb' 0 8, (v.zeroExtend 64).extractLsb' 8 8]
  rw [h0, h8]

/-- Unify 32-bit little-endian `Arm64.leBytes32 v` with 4-byte `Arm64.Obj.bytesLE 4 (v.zeroExtend 64)`. -/
theorem leBytes32_eq_bytesLE (v : BitVec 32) :
    Arm64.leBytes32 v = Arm64.Obj.bytesLE 4 (v.zeroExtend 64) := by
  have h0  := extractLsb'_zeroExtend_of_le v 0  8 (by omega) (by omega : 32 ≤ 64)
  have h8  := extractLsb'_zeroExtend_of_le v 8  8 (by omega) (by omega : 32 ≤ 64)
  have h16 := extractLsb'_zeroExtend_of_le v 16 8 (by omega) (by omega : 32 ≤ 64)
  have h24 := extractLsb'_zeroExtend_of_le v 24 8 (by omega) (by omega : 32 ≤ 64)
  change [v.extractLsb' 0 8, v.extractLsb' 8 8, v.extractLsb' 16 8, v.extractLsb' 24 8] =
    [(v.zeroExtend 64).extractLsb' 0 8, (v.zeroExtend 64).extractLsb' 8 8,
     (v.zeroExtend 64).extractLsb' 16 8, (v.zeroExtend 64).extractLsb' 24 8]
  rw [h0, h8, h16, h24]

/-- Unify 64-bit little-endian `Arm64.leBytes64 v` with 8-byte `Arm64.Obj.bytesLE 8 v`. -/
theorem leBytes64_eq_bytesLE (v : BitVec 64) :
    Arm64.leBytes64 v = Arm64.Obj.bytesLE 8 v :=
  rfl

/-- Unify 32-bit little-endian `Arm64.Obj.bytesOfWordLE w` with `Arm64.leBytes32 w`. -/
theorem bytesOfWordLE_eq_leBytes32 (w : BitVec 32) :
    Arm64.Obj.bytesOfWordLE w = Arm64.leBytes32 w :=
  (leBytes32_eq_bytesLE w).symm

private theorem or_shifts_eq_append4 (b0 b1 b2 b3 : BitVec 8) :
    (b0.zeroExtend 32 ||| (b1.zeroExtend 32 <<< 8) |||
      (b2.zeroExtend 32 <<< 16) ||| (b3.zeroExtend 32 <<< 24)) =
      b3 ++ b2 ++ b1 ++ b0 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
             BitVec.getLsbD_setWidth, BitVec.getLsbD_append, hi, decide_true, Bool.true_and]
  by_cases h8 : i < 8
  · have h16 : i < 16 := by omega
    have h24 : i < 24 := by omega
    simp [h8, h16, h24]
  · by_cases h16 : i < 16
    · have h24 : i < 24 := by omega
      have hb0 : b0.getLsbD i = false := BitVec.getLsbD_of_ge b0 i (by omega)
      have hi8_32 : i - 8 < 32 := by omega
      have hi8_8 : i - 8 < 8 := by omega
      simp [h8, h16, h24, hb0, hi8_32, hi8_8]
    · by_cases h24 : i < 24
      · have hb0 : b0.getLsbD i = false := BitVec.getLsbD_of_ge b0 i (by omega)
        have hb1 : b1.getLsbD (i - 8) = false := BitVec.getLsbD_of_ge b1 (i - 8) (by omega)
        have hi8_32 : i - 8 < 32 := by omega
        have hi16_32 : i - 16 < 32 := by omega
        have hn8 : ¬ (i - 8 < 8) := by omega
        have hi16_8 : i - 16 < 8 := by omega
        have hsub16 : i - 8 - 8 = i - 16 := by omega
        simp [h8, h16, h24, hb0, hb1, hi8_32, hi16_32, hn8, hi16_8, hsub16]
      · have hb0 : b0.getLsbD i = false := BitVec.getLsbD_of_ge b0 i (by omega)
        have hb1 : b1.getLsbD (i - 8) = false := BitVec.getLsbD_of_ge b1 (i - 8) (by omega)
        have hb2 : b2.getLsbD (i - 16) = false := BitVec.getLsbD_of_ge b2 (i - 16) (by omega)
        have hi8_32 : i - 8 < 32 := by omega
        have hi16_32 : i - 16 < 32 := by omega
        have hi24_32 : i - 24 < 32 := by omega
        have hn8 : ¬ (i - 8 < 8) := by omega
        have hn16 : ¬ (i - 8 - 8 < 8) := by omega
        have hsub24 : i - 8 - 8 - 8 = i - 24 := by omega
        simp [h8, h16, h24, hb0, hb1, hb2, hi8_32, hi16_32, hi24_32, hn8, hn16, hsub24]

/-- Unify 32-bit little-endian word decoding `Arm64.Obj.wordOfBytesLE` with `Arm64.word32OfBytesLE`. -/
theorem wordOfBytesLE_eq_word32OfBytesLE (xs : List (BitVec 8)) (off : Nat) :
    Arm64.Obj.wordOfBytesLE xs off = Arm64.word32OfBytesLE xs off :=
  or_shifts_eq_append4
    (xs.getD off 0#8)
    (xs.getD (off + 1) 0#8)
    (xs.getD (off + 2) 0#8)
    (xs.getD (off + 3) 0#8)

/-! ## Exact Encode/Decode Roundtrips -/

private theorem append_extractLsb'_halves {k : Nat} (v : BitVec (k + k)) :
    v.extractLsb' k k ++ v.extractLsb' 0 k = v := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  rw [BitVec.getLsbD_append]
  by_cases hk : i < k
  · simp [hk]
  · have hsub_lt : i - k < k := by omega
    have hadd : k + (i - k) = i := by omega
    simp [hk, hsub_lt, hadd]

private theorem extractLsb'_extractLsb' {w : Nat} (v : BitVec w) (s₁ l₁ s₂ l₂ : Nat)
    (h : s₂ + l₂ ≤ l₁) :
    (v.extractLsb' s₁ l₁).extractLsb' s₂ l₂ = v.extractLsb' (s₁ + s₂) l₂ := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_extractLsb', BitVec.getLsbD_extractLsb']
  have hl₁ : s₂ + i < l₁ := by omega
  have hassoc : s₁ + (s₂ + i) = s₁ + s₂ + i := by omega
  simp [hi, hl₁, hassoc]

private theorem extractLsb'_append_low {m n : Nat} (hi : BitVec m) (lo : BitVec n) :
    (hi ++ lo).extractLsb' 0 n = lo := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hlt
  simp [BitVec.getLsbD_append, hlt]

private theorem extractLsb'_append_high {m n : Nat} (hi : BitVec m) (lo : BitVec n) :
    (hi ++ lo).extractLsb' n m = hi := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hlt
  have hge : ¬ (n + i < n) := by omega
  have hsub : n + i - n = i := by omega
  simp [BitVec.getLsbD_append, hlt, hge, hsub]

/-- Decode-after-encode roundtrip for 16-bit little-endian words (`word16OfBytesLE (leBytes16 v) 0 = v`). -/
@[simp] theorem word16OfBytesLE_leBytes16 (v : BitVec 16) :
    Arm64.word16OfBytesLE (Arm64.leBytes16 v) 0 = v := by
  change v.extractLsb' 8 8 ++ v.extractLsb' 0 8 = v
  exact append_extractLsb'_halves (k := 8) v

/-- Decode-after-encode roundtrip for 32-bit little-endian words (`word32OfBytesLE (leBytes32 v) 0 = v`). -/
@[simp] theorem word32OfBytesLE_leBytes32 (v : BitVec 32) :
    Arm64.word32OfBytesLE (Arm64.leBytes32 v) 0 = v := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  unfold Arm64.word32OfBytesLE Arm64.leBytes32
  simp only [List.getD_cons_zero, List.getD_cons_succ, BitVec.getLsbD_append,
             BitVec.getLsbD_extractLsb']
  by_cases h8 : i < 8
  · simp [h8]
  · by_cases h16 : i < 16
    · have hlt : i - 8 < 8 := by omega
      have hadd : 8 + (i - 8) = i := by omega
      simp [h8, hlt, hadd]
    · by_cases h24 : i < 24
      · have hn8 : ¬ (i - 8 < 8) := by omega
        have hlt : i - 8 - 8 < 8 := by omega
        have hadd : 16 + (i - 8 - 8) = i := by omega
        simp [h8, hn8, hlt, hadd]
      · have hn8 : ¬ (i - 8 < 8) := by omega
        have hn16 : ¬ (i - 8 - 8 < 8) := by omega
        have hlt : i - 8 - 8 - 8 < 8 := by omega
        have hadd : 24 + (i - 8 - 8 - 8) = i := by omega
        simp [h8, hn8, hn16, hlt, hadd]

/-- Decode-after-encode roundtrip for 32-bit little-endian instruction words (`wordOfBytesLE (bytesOfWordLE w) 0 = w`). -/
@[simp] theorem wordOfBytesLE_bytesOfWordLE (w : BitVec 32) :
    Arm64.Obj.wordOfBytesLE (Arm64.Obj.bytesOfWordLE w) 0 = w := by
  rw [wordOfBytesLE_eq_word32OfBytesLE, bytesOfWordLE_eq_leBytes32]
  exact word32OfBytesLE_leBytes32 w

private theorem leBytes64_eq_append_leBytes32 (v : BitVec 64) :
    Arm64.leBytes64 v =
      Arm64.leBytes32 (v.extractLsb' 0 32) ++ Arm64.leBytes32 (v.extractLsb' 32 32) := by
  unfold Arm64.leBytes64 Arm64.leBytes32
  simp only [List.cons_append, List.nil_append]
  rw [extractLsb'_extractLsb' v 0  32 0  8 (by omega),
      extractLsb'_extractLsb' v 0  32 8  8 (by omega),
      extractLsb'_extractLsb' v 0  32 16 8 (by omega),
      extractLsb'_extractLsb' v 0  32 24 8 (by omega),
      extractLsb'_extractLsb' v 32 32 0  8 (by omega),
      extractLsb'_extractLsb' v 32 32 8  8 (by omega),
      extractLsb'_extractLsb' v 32 32 16 8 (by omega),
      extractLsb'_extractLsb' v 32 32 24 8 (by omega)]

private theorem getD_append_left {α : Type} {xs ys : List α} {i : Nat} (d : α)
    (hi : i < xs.length) :
    (xs ++ ys).getD i d = xs.getD i d := by
  simp [List.getD_eq_getElem?_getD, List.getElem?_append_left hi]

private theorem getD_append_right {α : Type} {xs ys : List α} {i : Nat} (d : α)
    (hi : xs.length ≤ i) :
    (xs ++ ys).getD i d = ys.getD (i - xs.length) d := by
  simp [List.getD_eq_getElem?_getD, List.getElem?_append_right hi]

private theorem word32OfBytesLE_append_zero {xs ys : List (BitVec 8)} (h : 4 ≤ xs.length) :
    Arm64.word32OfBytesLE (xs ++ ys) 0 = Arm64.word32OfBytesLE xs 0 := by
  unfold Arm64.word32OfBytesLE
  rw [getD_append_left 0#8 (by omega),
      getD_append_left 0#8 (by omega),
      getD_append_left 0#8 (by omega),
      getD_append_left 0#8 (by omega)]

private theorem word32OfBytesLE_append_right (xs ys : List (BitVec 8)) (k : Nat) :
    Arm64.word32OfBytesLE (xs ++ ys) (xs.length + k) = Arm64.word32OfBytesLE ys k := by
  unfold Arm64.word32OfBytesLE
  rw [getD_append_right 0#8 (by omega),
      getD_append_right 0#8 (by omega),
      getD_append_right 0#8 (by omega),
      getD_append_right 0#8 (by omega)]
  have h0 : xs.length + k - xs.length = k := by omega
  have h1 : xs.length + k + 1 - xs.length = k + 1 := by omega
  have h2 : xs.length + k + 2 - xs.length = k + 2 := by omega
  have h3 : xs.length + k + 3 - xs.length = k + 3 := by omega
  rw [h0, h1, h2, h3]

/-- Decode-after-encode roundtrip for 64-bit little-endian words (`word64OfBytesLE (leBytes64 v) 0 = v`). -/
@[simp] theorem word64OfBytesLE_leBytes64 (v : BitVec 64) :
    Arm64.word64OfBytesLE (Arm64.leBytes64 v) 0 = v := by
  unfold Arm64.word64OfBytesLE
  rw [leBytes64_eq_append_leBytes32 v]
  have hlen : (Arm64.leBytes32 (v.extractLsb' 0 32)).length = 4 := rfl
  have h4 : (0 + 4 : Nat) = (Arm64.leBytes32 (v.extractLsb' 0 32)).length + 0 := by omega
  rw [h4, word32OfBytesLE_append_right,
      word32OfBytesLE_append_zero (by omega),
      word32OfBytesLE_leBytes32, word32OfBytesLE_leBytes32]
  exact append_extractLsb'_halves (k := 32) v

private theorem word64OfBytesLE_append_zero {xs ys : List (BitVec 8)} (h : 8 ≤ xs.length) :
    Arm64.word64OfBytesLE (xs ++ ys) 0 = Arm64.word64OfBytesLE xs 0 := by
  unfold Arm64.word64OfBytesLE Arm64.word32OfBytesLE
  rw [getD_append_left 0#8 (by omega), getD_append_left 0#8 (by omega),
      getD_append_left 0#8 (by omega), getD_append_left 0#8 (by omega),
      getD_append_left 0#8 (by omega), getD_append_left 0#8 (by omega),
      getD_append_left 0#8 (by omega), getD_append_left 0#8 (by omega)]

private theorem word64OfBytesLE_append_right (xs ys : List (BitVec 8)) (k : Nat) :
    Arm64.word64OfBytesLE (xs ++ ys) (xs.length + k) = Arm64.word64OfBytesLE ys k := by
  unfold Arm64.word64OfBytesLE
  have h4 : xs.length + k + 4 = xs.length + (k + 4) := by omega
  rw [h4, word32OfBytesLE_append_right, word32OfBytesLE_append_right]

/-- Decode-after-encode roundtrip for 128-bit little-endian words (`word128OfBytesLE (leBytes128 v) 0 = v`). -/
@[simp] theorem word128OfBytesLE_leBytes128 (v : BitVec 128) :
    Arm64.word128OfBytesLE (Arm64.leBytes128 v) 0 = v := by
  unfold Arm64.word128OfBytesLE Arm64.leBytes128
  have hlen : (Arm64.leBytes64 (v.extractLsb' 0 64)).length = 8 := rfl
  have h8 : (0 + 8 : Nat) = (Arm64.leBytes64 (v.extractLsb' 0 64)).length + 0 := by omega
  rw [h8, word64OfBytesLE_append_right,
      word64OfBytesLE_append_zero (by omega),
      word64OfBytesLE_leBytes64, word64OfBytesLE_leBytes64]
  exact append_extractLsb'_halves (k := 64) v

/-! ### Reverse Roundtrips (`leBytes* (word*OfBytesLE xs off)`) -/

private theorem leBytes16_bytes (b1 b0 : BitVec 8) :
    Arm64.leBytes16 (b1 ++ b0) = [b0, b1] := by
  unfold Arm64.leBytes16
  rw [extractLsb'_append_low, extractLsb'_append_high]

private theorem leBytes32_bytes (b3 b2 b1 b0 : BitVec 8) :
    Arm64.leBytes32 (b3 ++ b2 ++ b1 ++ b0) = [b0, b1, b2, b3] := by
  unfold Arm64.leBytes32
  have h0 : (b3 ++ b2 ++ b1 ++ b0).extractLsb' 0 8 = b0 :=
    extractLsb'_append_low (b3 ++ b2 ++ b1) b0
  have htop24 : (b3 ++ b2 ++ b1 ++ b0).extractLsb' 8 24 = b3 ++ b2 ++ b1 :=
    extractLsb'_append_high (b3 ++ b2 ++ b1) b0
  have h8 : (b3 ++ b2 ++ b1 ++ b0).extractLsb' 8 8 = b1 := by
    rw [← extractLsb'_extractLsb' (b3 ++ b2 ++ b1 ++ b0) 8 24 0 8 (by omega), htop24]
    exact extractLsb'_append_low (b3 ++ b2) b1
  have htop16 : (b3 ++ b2 ++ b1).extractLsb' 8 16 = b3 ++ b2 :=
    extractLsb'_append_high (b3 ++ b2) b1
  have h16 : (b3 ++ b2 ++ b1 ++ b0).extractLsb' 16 8 = b2 := by
    change (b3 ++ b2 ++ b1 ++ b0).extractLsb' (8 + 8) 8 = b2
    rw [← extractLsb'_extractLsb' (b3 ++ b2 ++ b1 ++ b0) 8 24 8 8 (by omega), htop24,
        ← extractLsb'_extractLsb' (b3 ++ b2 ++ b1) 8 16 0 8 (by omega), htop16]
    exact extractLsb'_append_low b3 b2
  have h24 : (b3 ++ b2 ++ b1 ++ b0).extractLsb' 24 8 = b3 := by
    change (b3 ++ b2 ++ b1 ++ b0).extractLsb' (8 + 16) 8 = b3
    rw [← extractLsb'_extractLsb' (b3 ++ b2 ++ b1 ++ b0) 8 24 16 8 (by omega), htop24]
    change (b3 ++ b2 ++ b1).extractLsb' (8 + 8) 8 = b3
    rw [← extractLsb'_extractLsb' (b3 ++ b2 ++ b1) 8 16 8 8 (by omega), htop16]
    exact extractLsb'_append_high b3 b2
  rw [h0, h8, h16, h24]

private theorem leBytes64_append32 (w1 w0 : BitVec 32) :
    Arm64.leBytes64 (w1 ++ w0) = Arm64.leBytes32 w0 ++ Arm64.leBytes32 w1 := by
  rw [leBytes64_eq_append_leBytes32 (w1 ++ w0),
      extractLsb'_append_low w1 w0,
      extractLsb'_append_high w1 w0]

private theorem leBytes128_append64 (q1 q0 : BitVec 64) :
    Arm64.leBytes128 (q1 ++ q0) = Arm64.leBytes64 q0 ++ Arm64.leBytes64 q1 := by
  unfold Arm64.leBytes128
  rw [extractLsb'_append_low q1 q0, extractLsb'_append_high q1 q0]

private theorem drop_take_one {α : Type} {xs : List α} {off : Nat} (d : α)
    (h : off + 1 ≤ xs.length) :
    (xs.drop off).take 1 = [xs.getD off d] := by
  have hget : xs.getD off d = xs[off]'(by omega) := by
    simp [List.getD_eq_getElem?_getD, show off < xs.length by omega]
  rw [hget]
  apply List.ext_getElem
  · simp; omega
  · intro i hi1 _hi2
    simp only [List.length_take, List.length_drop] at hi1
    have hi0 : i = 0 := by omega
    subst hi0
    simp

/-- Encode-after-decode roundtrip: re-encoding a decoded 16-bit little-endian word recovers the 2-byte slice `(xs.drop off).take 2`. -/
theorem leBytes16_word16OfBytesLE {xs : List (BitVec 8)} {off : Nat}
    (h : off + 2 ≤ xs.length) :
    Arm64.leBytes16 (Arm64.word16OfBytesLE xs off) = (xs.drop off).take 2 := by
  unfold Arm64.word16OfBytesLE
  rw [leBytes16_bytes]
  have h2 : (xs.drop off).take (1 + 1) =
      (xs.drop off).take 1 ++ ((xs.drop off).drop 1).take 1 := List.take_add
  rw [List.drop_drop] at h2
  rw [h2, drop_take_one 0#8 (by omega), drop_take_one 0#8 (by omega)]
  rfl

/-- Encode-after-decode roundtrip: re-encoding a decoded 32-bit little-endian word recovers the 4-byte slice `(xs.drop off).take 4`. -/
theorem leBytes32_word32OfBytesLE {xs : List (BitVec 8)} {off : Nat}
    (h : off + 4 ≤ xs.length) :
    Arm64.leBytes32 (Arm64.word32OfBytesLE xs off) = (xs.drop off).take 4 := by
  unfold Arm64.word32OfBytesLE
  rw [leBytes32_bytes]
  have h4 : (xs.drop off).take (2 + 2) =
      (xs.drop off).take 2 ++ ((xs.drop off).drop 2).take 2 := List.take_add
  rw [List.drop_drop] at h4
  have hlo := leBytes16_word16OfBytesLE (xs := xs) (off := off) (by omega)
  have hhi := leBytes16_word16OfBytesLE (xs := xs) (off := off + 2) (by omega)
  unfold Arm64.word16OfBytesLE at hlo hhi
  rw [leBytes16_bytes] at hlo hhi
  rw [h4, ← hlo, ← hhi]
  have h2 : off + 2 + 1 = off + 3 := by omega
  rw [h2]
  rfl

/-- Encode-after-decode roundtrip for `Arm64.Obj.bytesOfWordLE ∘ wordOfBytesLE` recovering `(xs.drop off).take 4`. -/
theorem bytesOfWordLE_wordOfBytesLE {xs : List (BitVec 8)} {off : Nat}
    (h : off + 4 ≤ xs.length) :
    Arm64.Obj.bytesOfWordLE (Arm64.Obj.wordOfBytesLE xs off) = (xs.drop off).take 4 := by
  rw [bytesOfWordLE_eq_leBytes32, wordOfBytesLE_eq_word32OfBytesLE]
  exact leBytes32_word32OfBytesLE h

/-- Encode-after-decode roundtrip: re-encoding a decoded 64-bit little-endian word recovers the 8-byte slice `(xs.drop off).take 8`. -/
theorem leBytes64_word64OfBytesLE {xs : List (BitVec 8)} {off : Nat}
    (h : off + 8 ≤ xs.length) :
    Arm64.leBytes64 (Arm64.word64OfBytesLE xs off) = (xs.drop off).take 8 := by
  unfold Arm64.word64OfBytesLE
  rw [leBytes64_append32,
      leBytes32_word32OfBytesLE (by omega),
      leBytes32_word32OfBytesLE (by omega),
      ← List.drop_drop, ← List.take_add]

/-- Encode-after-decode roundtrip: re-encoding a decoded 128-bit little-endian word recovers the 16-byte slice `(xs.drop off).take 16`. -/
theorem leBytes128_word128OfBytesLE {xs : List (BitVec 8)} {off : Nat}
    (h : off + 16 ≤ xs.length) :
    Arm64.leBytes128 (Arm64.word128OfBytesLE xs off) = (xs.drop off).take 16 := by
  unfold Arm64.word128OfBytesLE
  rw [leBytes128_append64,
      leBytes64_word64OfBytesLE (by omega),
      leBytes64_word64OfBytesLE (by omega),
      ← List.drop_drop, ← List.take_add]

/-! ## Prefix-Invariance for ELF Header Parsing -/

/-- Prefix invariance of `listGetByte`: reading a byte at `off` from `bs.take n` agrees with `bs` when `off + 1 ≤ n`. -/
theorem listGetByte_take (bs : List (BitVec 8)) {off n : Nat} (h : off + 1 ≤ n) :
    Arm64.Process.listGetByte (bs.take n) off = Arm64.Process.listGetByte bs off := by
  unfold Arm64.Process.listGetByte
  rw [List.drop_take]
  obtain ⟨k, hk⟩ : ∃ k, n - off = k + 1 := ⟨n - off - 1, by omega⟩
  rw [hk]
  cases bs.drop off with
  | nil => rfl
  | cons b0 rest => rfl

/-- Prefix invariance of little-endian `listReadU16LE` on `bs.take n` when `off + 2 ≤ n`. -/
theorem listReadU16LE_take (bs : List (BitVec 8)) {off n : Nat} (h : off + 2 ≤ n) :
    Arm64.Process.listReadU16LE (bs.take n) off = Arm64.Process.listReadU16LE bs off := by
  unfold Arm64.Process.listReadU16LE
  rw [List.drop_take]
  obtain ⟨k, hk⟩ : ∃ k, n - off = k + 2 := ⟨n - off - 2, by omega⟩
  rw [hk]
  match bs.drop off with
  | [] => rfl
  | [_] => rfl
  | _ :: _ :: _ => rfl

/-- Prefix invariance of little-endian `listReadU32LE` on `bs.take n` when `off + 4 ≤ n`. -/
theorem listReadU32LE_take (bs : List (BitVec 8)) {off n : Nat} (h : off + 4 ≤ n) :
    Arm64.Process.listReadU32LE (bs.take n) off = Arm64.Process.listReadU32LE bs off := by
  unfold Arm64.Process.listReadU32LE
  have h16_lo := listReadU16LE_take bs (off := off) (n := n) (by omega)
  have h16_hi := listReadU16LE_take bs (off := off + 2) (n := n) (by omega)
  rw [List.drop_take]
  obtain ⟨k, hk⟩ : ∃ k, n - off = k + 4 := ⟨n - off - 4, by omega⟩
  rw [hk]
  match bs.drop off with
  | [] => simp [h16_lo, h16_hi]
  | [_] => simp [h16_lo, h16_hi]
  | [_, _] => simp [h16_lo, h16_hi]
  | [_, _, _] => simp [h16_lo, h16_hi]
  | _ :: _ :: _ :: _ :: _ => rfl

/-- Prefix invariance of little-endian `listReadU64LE` on `bs.take n` when `off + 8 ≤ n`. -/
theorem listReadU64LE_take (bs : List (BitVec 8)) {off n : Nat} (h : off + 8 ≤ n) :
    Arm64.Process.listReadU64LE (bs.take n) off = Arm64.Process.listReadU64LE bs off := by
  unfold Arm64.Process.listReadU64LE
  have h32_lo := listReadU32LE_take bs (off := off) (n := n) (by omega)
  have h32_hi := listReadU32LE_take bs (off := off + 4) (n := n) (by omega)
  rw [List.drop_take]
  obtain ⟨k, hk⟩ : ∃ k, n - off = k + 8 := ⟨n - off - 8, by omega⟩
  rw [hk]
  match bs.drop off with
  | [] => simp [h32_lo, h32_hi]
  | [_] => simp [h32_lo, h32_hi]
  | [_, _] => simp [h32_lo, h32_hi]
  | [_, _, _] => simp [h32_lo, h32_hi]
  | [_, _, _, _] => simp [h32_lo, h32_hi]
  | [_, _, _, _, _] => simp [h32_lo, h32_hi]
  | [_, _, _, _, _, _] => simp [h32_lo, h32_hi]
  | [_, _, _, _, _, _, _] => simp [h32_lo, h32_hi]
  | _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ => rfl

/-! ## Byte-Buffer Subslice Read/Write Combinators -/

/-- Extract the `len`-byte subslice of `bs` starting at byte offset `off`. -/
def readSlice (bs : List (BitVec 8)) (off len : Nat) : List (BitVec 8) :=
  (bs.drop off).take len

/-- Overwrite `bs` at byte offset `off` with `patch`. -/
def writeSlice (bs : List (BitVec 8)) (off : Nat) (patch : List (BitVec 8)) : List (BitVec 8) :=
  bs.take off ++ patch ++ bs.drop (off + patch.length)

/-- Byte length of an in-bounds `readSlice bs off len` is `len`. -/
theorem readSlice_length {bs : List (BitVec 8)} {off len : Nat}
    (h : off + len ≤ bs.length) :
    (readSlice bs off len).length = len := by
  simp only [readSlice, List.length_take, List.length_drop]
  omega

/-- An in-bounds `writeSlice bs off patch` preserves the total byte buffer length `bs.length`. -/
theorem writeSlice_length {bs : List (BitVec 8)} {off : Nat} {patch : List (BitVec 8)}
    (h : off + patch.length ≤ bs.length) :
    (writeSlice bs off patch).length = bs.length := by
  simp only [writeSlice, List.length_append, List.length_take, List.length_drop]
  omega

/-- Read-after-write at the same slice: `readSlice (writeSlice bs off patch) off patch.length = patch`. -/
theorem readSlice_writeSlice_same {bs : List (BitVec 8)} {off : Nat} {patch : List (BitVec 8)}
    (h : off + patch.length ≤ bs.length) :
    readSlice (writeSlice bs off patch) off patch.length = patch := by
  unfold readSlice writeSlice
  rw [List.append_assoc]
  have hlen : (bs.take off).length = off := by simp; omega
  have hdrop := List.drop_append_length (l₁ := bs.take off)
    (l₂ := patch ++ bs.drop (off + patch.length))
  rw [hlen] at hdrop
  rw [hdrop, List.take_append_length]

/-- Read-after-write frame law: `readSlice` is unaffected by a disjoint `writeSlice`. -/
theorem readSlice_writeSlice_disjoint {bs : List (BitVec 8)}
    {wOff : Nat} {patch : List (BitVec 8)} {rOff rLen : Nat}
    (hw : wOff + patch.length ≤ bs.length)
    (hdisj : rOff + rLen ≤ wOff ∨ wOff + patch.length ≤ rOff) :
    readSlice (writeSlice bs wOff patch) rOff rLen = readSlice bs rOff rLen := by
  unfold readSlice writeSlice
  rcases hdisj with hleft | hright
  · rw [List.append_assoc]
    have htake_len : (bs.take wOff).length = wOff := by simp; omega
    have hdrop_le : rOff ≤ (bs.take wOff).length := by omega
    rw [List.drop_append_of_le_length hdrop_le]
    have hrem_len : rLen ≤ ((bs.take wOff).drop rOff).length := by simp; omega
    rw [List.take_append_of_le_length hrem_len, List.drop_take, List.take_take]
    have hmin : min rLen (wOff - rOff) = rLen := by omega
    rw [hmin]
  · have hpref_len : (bs.take wOff ++ patch).length = wOff + patch.length := by
      simp; omega
    have hle : (bs.take wOff ++ patch).length ≤ rOff := by omega
    rw [List.drop_append, show rOff - (bs.take wOff ++ patch).length =
          rOff - (wOff + patch.length) by omega]
    have hdrop_zero : (bs.take wOff ++ patch).drop rOff = [] :=
      List.drop_eq_nil_of_le hle
    rw [hdrop_zero, List.nil_append, List.drop_drop]
    have hadd : wOff + patch.length + (rOff - (wOff + patch.length)) = rOff := by omega
    rw [hadd]

/-- Write-after-write overwrite law: two equal-length `writeSlice`s at the same offset collapse to the second. -/
theorem writeSlice_writeSlice_same {bs : List (BitVec 8)} {off : Nat}
    {patch₁ patch₂ : List (BitVec 8)}
    (hw : off + patch₁.length ≤ bs.length)
    (hlen : patch₁.length = patch₂.length) :
    writeSlice (writeSlice bs off patch₁) off patch₂ = writeSlice bs off patch₂ := by
  unfold writeSlice
  have htake_len : (bs.take off).length = off := by simp; omega
  have htake : (bs.take off ++ patch₁ ++ bs.drop (off + patch₁.length)).take off = bs.take off := by
    rw [List.append_assoc]
    have ht := List.take_append_length (l₁ := bs.take off)
      (l₂ := patch₁ ++ bs.drop (off + patch₁.length))
    rwa [htake_len] at ht
  have hpref_len : (bs.take off ++ patch₁).length = off + patch₂.length := by
    simp; omega
  have hdrop :
      (bs.take off ++ patch₁ ++ bs.drop (off + patch₁.length)).drop (off + patch₂.length) =
        bs.drop (off + patch₂.length) := by
    have hd := List.drop_append_length (l₁ := bs.take off ++ patch₁)
      (l₂ := bs.drop (off + patch₁.length))
    rw [hpref_len] at hd
    rw [hd, hlen]
  rw [htake, hdrop]

/-- Writing a single byte `[b]` at an in-bounds offset via `writeSlice` equals `bs.set off b`. -/
theorem writeSlice_singleton_eq_set {bs : List (BitVec 8)} {off : Nat} {b : BitVec 8}
    (h : off < bs.length) :
    writeSlice bs off [b] = bs.set off b := by
  unfold writeSlice
  rw [List.set_eq_take_append_cons_drop]
  simp [h, List.append_assoc]

/-- Split byte buffer `bs` into three pieces around `[off, off + len)`: prefix, `readSlice bs off len`, and suffix. -/
theorem split_slice_three {bs : List (BitVec 8)} {off len : Nat}
    (h : off + len ≤ bs.length) :
    bs = bs.take off ++ readSlice bs off len ++ bs.drop (off + len) := by
  have _ := h
  unfold readSlice
  rw [List.append_assoc]
  have hdrop : bs.drop (off + len) = (bs.drop off).drop len := by
    rw [List.drop_drop]
  rw [hdrop, List.take_append_drop, List.take_append_drop]

/-! ### Multi-Chunk `++` Decomposition for `readSlice` and `writeSlice` -/

/-- Simplify `readSlice (a ++ b) off len` to `readSlice a off len` when the slice lies wholly inside `a`. -/
theorem readSlice_append_left {a b : List (BitVec 8)} {off len : Nat}
    (h : off + len ≤ a.length) :
    readSlice (a ++ b) off len = readSlice a off len := by
  unfold readSlice
  rw [List.drop_append_of_le_length (by omega),
      List.take_append_of_le_length (by simp; omega)]

/-- Simplify `readSlice (a ++ b) off len` to `readSlice b (off - a.length) len` when `off` lies in `b`. -/
theorem readSlice_append_right {a b : List (BitVec 8)} {off len : Nat}
    (h : a.length ≤ off) :
    readSlice (a ++ b) off len = readSlice b (off - a.length) len := by
  unfold readSlice
  rw [List.drop_append, List.drop_eq_nil_of_le h, List.nil_append]

/-- Decompose `readSlice (a ++ b) off len` across the boundary between `a` and `b`. -/
theorem readSlice_append_span {a b : List (BitVec 8)} {off len : Nat}
    (h1 : off ≤ a.length) (h2 : a.length ≤ off + len) :
    readSlice (a ++ b) off len = a.drop off ++ b.take (off + len - a.length) := by
  unfold readSlice
  rw [List.drop_append_of_le_length h1, List.take_append,
      List.take_of_length_le (by simp; omega)]
  have hsub : len - (a.drop off).length = off + len - a.length := by simp; omega
  rw [hsub]

/-- Reading `a.length` bytes from offset `0` via `readSlice a 0 len` returns `a`. -/
theorem readSlice_zero_exact {a : List (BitVec 8)} {len : Nat}
    (h : a.length = len) :
    readSlice a 0 len = a := by
  subst h
  unfold readSlice
  simp

/-- Reading the leading `a.length + b.length` bytes of `a ++ (b ++ c)` via `readSlice` yields `a ++ b`. -/
theorem readSlice_zero_append_two {a b c : List (BitVec 8)} {len : Nat}
    (h : a.length + b.length = len) :
    readSlice (a ++ (b ++ c)) 0 len = a ++ b := by
  rw [← List.append_assoc, readSlice_append_left (by simp; omega)]
  exact readSlice_zero_exact (by simp [h])

/-- Push `writeSlice` into the left chunk `a` of `a ++ b` when the written window lies inside `a`. -/
theorem writeSlice_append_left {a b patch : List (BitVec 8)} {off : Nat}
    (h : off + patch.length ≤ a.length) :
    writeSlice (a ++ b) off patch = writeSlice a off patch ++ b := by
  unfold writeSlice
  rw [List.take_append_of_le_length (by omega),
      List.drop_append_of_le_length h]
  simp only [List.append_assoc]

/-- Push `writeSlice` into the right chunk `b` of `a ++ b` when `off` lies at or past `a.length`. -/
theorem writeSlice_append_right {a b patch : List (BitVec 8)} {off : Nat}
    (h : a.length ≤ off) :
    writeSlice (a ++ b) off patch = a ++ writeSlice b (off - a.length) patch := by
  unfold writeSlice
  rw [List.take_append, List.take_of_length_le h,
      List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append]
  have hsub : off + patch.length - a.length = off - a.length + patch.length := by omega
  rw [hsub]
  simp only [List.append_assoc]

/-- Overwriting the leading two chunks `a ++ b` of `a ++ (b ++ c)` via `writeSlice` yields `patch ++ c`. -/
theorem writeSlice_zero_append_two {a b c patch : List (BitVec 8)}
    (h : a.length + b.length = patch.length) :
    writeSlice (a ++ (b ++ c)) 0 patch = patch ++ c := by
  unfold writeSlice
  rw [← List.append_assoc]
  have hlen : (a ++ b).length = patch.length := by simp [h]
  simp only [List.take_zero, List.nil_append, Nat.zero_add, ← hlen, List.drop_append_length]

/-! ### Subslice Composition, Congruence, and Little-Endian Roundtrip Algebra -/

theorem readSlice_split (bs : List (BitVec 8)) (off len k : Nat) (hk : k ≤ len) :
    readSlice bs off len = readSlice bs off k ++ readSlice bs (off + k) (len - k) := by
  unfold readSlice
  have hadd := List.take_add (l := bs.drop off) (i := k) (j := len - k)
  rw [List.drop_drop, show k + (len - k) = len by omega] at hadd
  exact hadd

theorem readSlice_readSlice (bs : List (BitVec 8)) (off1 len1 off2 len2 : Nat)
    (h : off2 + len2 ≤ len1) :
    readSlice (readSlice bs off1 len1) off2 len2 = readSlice bs (off1 + off2) len2 := by
  unfold readSlice
  rw [List.drop_take, List.drop_drop, List.take_take]
  rw [Nat.min_eq_left (by omega)]

theorem readSlice_writeSlice_sub (bs patch : List (BitVec 8)) (wOff rOff rLen : Nat)
    (hlo : wOff ≤ rOff)
    (hhi : rOff + rLen ≤ wOff + patch.length)
    (hfit : wOff + patch.length ≤ bs.length) :
    readSlice (writeSlice bs wOff patch) rOff rLen = readSlice patch (rOff - wOff) rLen := by
  have hsame := readSlice_writeSlice_same (bs := bs) (off := wOff) (patch := patch) hfit
  have hsub := readSlice_readSlice (writeSlice bs wOff patch) wOff patch.length (rOff - wOff) rLen
    (by omega)
  rw [hsame] at hsub
  have hoff : wOff + (rOff - wOff) = rOff := by omega
  rw [hoff] at hsub
  exact hsub.symm

theorem readSlice_full (bs : List (BitVec 8)) :
    readSlice bs 0 bs.length = bs :=
  readSlice_zero_exact rfl

theorem readSlice_zero_len (bs : List (BitVec 8)) (off : Nat) :
    readSlice bs off 0 = [] := by
  simp [readSlice]

theorem readSlice_eq_drop_take (bs : List (BitVec 8)) (off len : Nat) :
    readSlice bs off len = (bs.drop off).take len :=
  rfl

theorem drop_take_eq_readSlice (bs : List (BitVec 8)) (off len : Nat) :
    (bs.drop off).take len = readSlice bs off len :=
  rfl

theorem take_eq_readSlice (bs : List (BitVec 8)) (n : Nat) :
    bs.take n = readSlice bs 0 n :=
  rfl

theorem drop_eq_readSlice (bs : List (BitVec 8)) (n : Nat) :
    bs.drop n = readSlice bs n (bs.length - n) := by
  unfold readSlice
  rw [List.take_of_length_le (by simp)]

theorem readSlice_append_split (a b : List (BitVec 8)) (off len : Nat)
    (h1 : off ≤ a.length) (h2 : a.length ≤ off + len) :
    readSlice (a ++ b) off len =
      readSlice a off (a.length - off) ++ readSlice b 0 (off + len - a.length) := by
  rw [readSlice_append_span h1 h2, drop_eq_readSlice, take_eq_readSlice]

theorem writeSlice_of_readSlice (bs : List (BitVec 8)) (off len : Nat)
    (h : off + len ≤ bs.length) :
    writeSlice bs off (readSlice bs off len) = bs := by
  unfold writeSlice
  rw [readSlice_length h]
  exact (split_slice_three h).symm

theorem writeSlice_writeSlice_adjacent (bs p1 p2 : List (BitVec 8)) (off : Nat)
    (h : off + p1.length + p2.length ≤ bs.length) :
    writeSlice (writeSlice bs off p1) (off + p1.length) p2 = writeSlice bs off (p1 ++ p2) := by
  unfold writeSlice
  have hpref_len : (bs.take off ++ p1).length = off + p1.length := by
    simp only [List.length_append, List.length_take]
    omega
  have htake : (bs.take off ++ p1 ++ bs.drop (off + p1.length)).take (off + p1.length) =
      bs.take off ++ p1 := by
    have ht := List.take_append_length (l₁ := bs.take off ++ p1)
      (l₂ := bs.drop (off + p1.length))
    rwa [hpref_len] at ht
  have hdrop : (bs.take off ++ p1 ++ bs.drop (off + p1.length)).drop
      (off + p1.length + p2.length) = bs.drop (off + (p1 ++ p2).length) := by
    rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append, List.drop_drop]
    have hidx : off + p1.length + (off + p1.length + p2.length - (bs.take off ++ p1).length) =
        off + (p1 ++ p2).length := by
      rw [hpref_len, List.length_append]
      omega
    rw [hidx]
  rw [htake, hdrop]
  simp only [List.append_assoc]

private theorem writeSlice_writeSlice_comm_of_le (bs p1 p2 : List (BitVec 8)) (off1 off2 : Nat)
    (h2 : off2 + p2.length ≤ bs.length)
    (hle : off1 + p1.length ≤ off2) :
    writeSlice (writeSlice bs off1 p1) off2 p2 =
      writeSlice (writeSlice bs off2 p2) off1 p1 := by
  have ha_len : (bs.take off2).length = off2 := by
    simp only [List.length_take]
    omega
  have hlhs : writeSlice (writeSlice (bs.take off2 ++ bs.drop off2) off1 p1) off2 p2 =
      writeSlice (bs.take off2) off1 p1 ++ writeSlice (bs.drop off2) 0 p2 := by
    rw [writeSlice_append_left (by omega),
        writeSlice_append_right (by rw [writeSlice_length (by omega)]; omega)]
    have hsub : off2 - (writeSlice (bs.take off2) off1 p1).length = 0 := by
      rw [writeSlice_length (by omega)]; omega
    rw [hsub]
  have hrhs : writeSlice (writeSlice (bs.take off2 ++ bs.drop off2) off2 p2) off1 p1 =
      writeSlice (bs.take off2) off1 p1 ++ writeSlice (bs.drop off2) 0 p2 := by
    rw [writeSlice_append_right (by omega),
        writeSlice_append_left (by omega)]
    have hsub : off2 - (bs.take off2).length = 0 := by omega
    rw [hsub]
  rw [List.take_append_drop] at hlhs hrhs
  rw [hlhs, hrhs]

theorem writeSlice_writeSlice_comm (bs p1 p2 : List (BitVec 8)) (off1 off2 : Nat)
    (h1 : off1 + p1.length ≤ bs.length)
    (h2 : off2 + p2.length ≤ bs.length)
    (hdisj : off1 + p1.length ≤ off2 ∨ off2 + p2.length ≤ off1) :
    writeSlice (writeSlice bs off1 p1) off2 p2 =
      writeSlice (writeSlice bs off2 p2) off1 p1 := by
  rcases hdisj with hle | hge
  · exact writeSlice_writeSlice_comm_of_le bs p1 p2 off1 off2 h2 hle
  · exact (writeSlice_writeSlice_comm_of_le bs p2 p1 off2 off1 h1 hge).symm

theorem readSlice_congr {bs1 bs2 : List (BitVec 8)} {o1 o2 l1 l2 : Nat}
    (hb : bs1 = bs2) (ho : o1 = o2) (hl : l1 = l2) :
    readSlice bs1 o1 l1 = readSlice bs2 o2 l2 := by
  subst hb; subst ho; subst hl; rfl

theorem writeSlice_congr {bs1 bs2 p1 p2 : List (BitVec 8)} {o1 o2 : Nat}
    (hb : bs1 = bs2) (ho : o1 = o2) (hp : p1 = p2) :
    writeSlice bs1 o1 p1 = writeSlice bs2 o2 p2 := by
  subst hb; subst ho; subst hp; rfl

theorem leBytes16_word16OfBytesLE_eq_readSlice {bs : List (BitVec 8)} {off : Nat}
    (h : off + 2 ≤ bs.length) :
    Arm64.leBytes16 (Arm64.word16OfBytesLE bs off) = readSlice bs off 2 :=
  leBytes16_word16OfBytesLE h

theorem leBytes32_word32OfBytesLE_eq_readSlice {bs : List (BitVec 8)} {off : Nat}
    (h : off + 4 ≤ bs.length) :
    Arm64.leBytes32 (Arm64.word32OfBytesLE bs off) = readSlice bs off 4 :=
  leBytes32_word32OfBytesLE h

theorem leBytes64_word64OfBytesLE_eq_readSlice {bs : List (BitVec 8)} {off : Nat}
    (h : off + 8 ≤ bs.length) :
    Arm64.leBytes64 (Arm64.word64OfBytesLE bs off) = readSlice bs off 8 :=
  leBytes64_word64OfBytesLE h

theorem leBytes128_word128OfBytesLE_eq_readSlice {bs : List (BitVec 8)} {off : Nat}
    (h : off + 16 ≤ bs.length) :
    Arm64.leBytes128 (Arm64.word128OfBytesLE bs off) = readSlice bs off 16 :=
  leBytes128_word128OfBytesLE h

/-! ## 128-Bit / Paired 64-Bit Little-Endian Bridge (`LDP`/`STP` vs `LDR Q`/`STR Q`) -/

/-- Split 128-bit little-endian encoding `Arm64.leBytes128 v` into low and high 64-bit `Arm64.leBytes64` halves (`LDP`/`STP` vs `LDR Q`/`STR Q`). -/
theorem leBytes128_eq_append_leBytes64 (v : BitVec 128) :
    Arm64.leBytes128 v =
      Arm64.leBytes64 (v.extractLsb' 0 64) ++ Arm64.leBytes64 (v.extractLsb' 64 64) :=
  rfl

/-- Encode concatenated `(hi ++ lo : BitVec 128)` as `Arm64.leBytes64 lo ++ Arm64.leBytes64 hi` in little-endian order. -/
theorem leBytes128_append (hi lo : BitVec 64) :
    Arm64.leBytes128 (hi ++ lo) = Arm64.leBytes64 lo ++ Arm64.leBytes64 hi :=
  leBytes128_append64 hi lo

/-- Decode two adjacent 64-bit little-endian words `leBytes64 lo ++ leBytes64 hi` as 128-bit `hi ++ lo`. -/
@[simp] theorem word128OfBytesLE_leBytes64_pair_exact (lo hi : BitVec 64) :
    Arm64.word128OfBytesLE (Arm64.leBytes64 lo ++ Arm64.leBytes64 hi) 0 = hi ++ lo := by
  rw [← leBytes128_append64 hi lo, word128OfBytesLE_leBytes128]

/-- Decode a 128-bit little-endian word from right-associated `leBytes64 lo ++ (leBytes64 hi ++ rest)` at offset `0`. -/
@[simp] theorem word128OfBytesLE_leBytes64_pair_assoc (lo hi : BitVec 64) (rest : List (BitVec 8)) :
    Arm64.word128OfBytesLE (Arm64.leBytes64 lo ++ (Arm64.leBytes64 hi ++ rest)) 0 = hi ++ lo := by
  unfold Arm64.word128OfBytesLE
  have hlen_lo : (Arm64.leBytes64 lo).length = 8 := rfl
  have hlen_hi : (Arm64.leBytes64 hi).length = 8 := rfl
  have h8 : (0 + 8 : Nat) = (Arm64.leBytes64 lo).length + 0 := by omega
  rw [h8, word64OfBytesLE_append_right,
      word64OfBytesLE_append_zero (by omega),
      word64OfBytesLE_append_zero (by omega),
      word64OfBytesLE_leBytes64, word64OfBytesLE_leBytes64]

/-- Decode a 128-bit little-endian word from left-associated `leBytes64 lo ++ leBytes64 hi ++ rest` at offset `0`. -/
theorem word128OfBytesLE_leBytes64_pair (lo hi : BitVec 64) (rest : List (BitVec 8)) :
    Arm64.word128OfBytesLE (Arm64.leBytes64 lo ++ Arm64.leBytes64 hi ++ rest) 0 = hi ++ lo := by
  rw [List.append_assoc, word128OfBytesLE_leBytes64_pair_assoc]

/-- Decode the low 64-bit half of `Arm64.leBytes128 v` at offset `0`. -/
@[simp] theorem word64OfBytesLE_leBytes128_lo (v : BitVec 128) :
    Arm64.word64OfBytesLE (Arm64.leBytes128 v) 0 = v.extractLsb' 0 64 := by
  unfold Arm64.leBytes128
  have hlen : (Arm64.leBytes64 (v.extractLsb' 0 64)).length = 8 := rfl
  rw [word64OfBytesLE_append_zero (by omega), word64OfBytesLE_leBytes64]

/-- Decode the high 64-bit half of `Arm64.leBytes128 v` at offset `8`. -/
@[simp] theorem word64OfBytesLE_leBytes128_hi (v : BitVec 128) :
    Arm64.word64OfBytesLE (Arm64.leBytes128 v) 8 = v.extractLsb' 64 64 := by
  unfold Arm64.leBytes128
  change Arm64.word64OfBytesLE
      (Arm64.leBytes64 (v.extractLsb' 0 64) ++ Arm64.leBytes64 (v.extractLsb' 64 64))
      ((Arm64.leBytes64 (v.extractLsb' 0 64)).length + 0) = v.extractLsb' 64 64
  rw [word64OfBytesLE_append_right, word64OfBytesLE_leBytes64]

/-- Decode the low 64-bit half of `Arm64.leBytes128 v ++ rest` at offset `0`. -/
@[simp] theorem word64OfBytesLE_leBytes128_append_lo (v : BitVec 128) (rest : List (BitVec 8)) :
    Arm64.word64OfBytesLE (Arm64.leBytes128 v ++ rest) 0 = v.extractLsb' 0 64 := by
  unfold Arm64.leBytes128
  rw [List.append_assoc]
  have hlen : (Arm64.leBytes64 (v.extractLsb' 0 64)).length = 8 := rfl
  rw [word64OfBytesLE_append_zero (by omega), word64OfBytesLE_leBytes64]

/-- Decode the high 64-bit half of `Arm64.leBytes128 v ++ rest` at offset `8`. -/
@[simp] theorem word64OfBytesLE_leBytes128_append_hi (v : BitVec 128) (rest : List (BitVec 8)) :
    Arm64.word64OfBytesLE (Arm64.leBytes128 v ++ rest) 8 = v.extractLsb' 64 64 := by
  unfold Arm64.leBytes128
  rw [List.append_assoc]
  have hlen_hi : (Arm64.leBytes64 (v.extractLsb' 64 64)).length = 8 := rfl
  change Arm64.word64OfBytesLE
      (Arm64.leBytes64 (v.extractLsb' 0 64) ++ (Arm64.leBytes64 (v.extractLsb' 64 64) ++ rest))
      ((Arm64.leBytes64 (v.extractLsb' 0 64)).length + 0) = v.extractLsb' 64 64
  rw [word64OfBytesLE_append_right, word64OfBytesLE_append_zero (by omega),
      word64OfBytesLE_leBytes64]

end Carbon.Pure
