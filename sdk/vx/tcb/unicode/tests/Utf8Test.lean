/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Proofs and RFC-3629 test vectors verifying `//sdk/vx/tcb/unicode:utf8`
(`Sdk.Vx.Tcb.Unicode`).
-/
import sdk.vx.tcb.unicode.Utf8

namespace Sdk.Vx.Tcb.Unicode.Tests

open Sdk.Vx.Tcb.Unicode

private def bytesOf (ns : List Nat) : List Byte :=
  ns.map (BitVec.ofNat 8)

/-! ## Validator / Decoder Agreement -/

/-- For every byte sequence `bs`, `decodeUtf8Chars bs` succeeds iff `isValidUtf8 bs = true`. -/
theorem decodeUtf8Chars_isSome_eq_isValidUtf8 (bs : List Byte) :
    (decodeUtf8Chars bs).isSome = isValidUtf8 bs := by
  induction hlen : bs.length using Nat.strongRecOn generalizing bs with
  | _ n ih =>
    cases bs with
    | nil => rfl
    | cons b0 rest =>
      rw [decodeUtf8Chars.eq_def, isValidUtf8.eq_def]
      dsimp only
      by_cases h1 : b0 ≤ 0x7F#8
      · simp only [h1, ↓reduceIte, Option.isSome_map]
        exact ih rest.length (by simp [← hlen]) rest rfl
      simp only [h1, ↓reduceIte]
      by_cases h2 : (0xC2#8 ≤ b0 && b0 ≤ 0xDF#8) = true
      · simp only [h2, ↓reduceIte]
        cases rest with
        | nil => rfl
        | cons b1 rest' =>
          dsimp only
          cases isUtf8Cont b1
          · rfl
          · simp only [↓reduceIte, Bool.true_and, Option.isSome_map]
            exact ih rest'.length (by simp [← hlen]; omega) rest' rfl
      simp only [h2, Bool.false_eq_true, ↓reduceIte]
      by_cases h3 : (b0 == 0xE0#8) = true
      · simp only [h3, ↓reduceIte]
        match rest with
        | b1 :: b2 :: rest' =>
          dsimp only
          cases (0xA0#8 ≤ b1 && b1 ≤ 0xBF#8) <;> cases isUtf8Cont b2
          all_goals try rfl
          simp only [Bool.and_self, ↓reduceIte, Bool.true_and, Option.isSome_map]
          exact ih rest'.length (by simp [← hlen]; omega) rest' rfl
        | [] | [_] => rfl
      simp only [h3, Bool.false_eq_true, ↓reduceIte]
      by_cases h4 : ((0xE1#8 ≤ b0 && b0 ≤ 0xEC#8) || (0xEE#8 ≤ b0 && b0 ≤ 0xEF#8)) = true
      · simp only [h4, ↓reduceIte]
        match rest with
        | b1 :: b2 :: rest' =>
          dsimp only
          cases isUtf8Cont b1 <;> cases isUtf8Cont b2
          all_goals try rfl
          simp only [Bool.and_self, ↓reduceIte, Bool.true_and, Option.isSome_map]
          exact ih rest'.length (by simp [← hlen]; omega) rest' rfl
        | [] | [_] => rfl
      simp only [h4, Bool.false_eq_true, ↓reduceIte]
      by_cases h5 : (b0 == 0xED#8) = true
      · simp only [h5, ↓reduceIte]
        match rest with
        | b1 :: b2 :: rest' =>
          dsimp only
          cases (0x80#8 ≤ b1 && b1 ≤ 0x9F#8) <;> cases isUtf8Cont b2
          all_goals try rfl
          simp only [Bool.and_self, ↓reduceIte, Bool.true_and, Option.isSome_map]
          exact ih rest'.length (by simp [← hlen]; omega) rest' rfl
        | [] | [_] => rfl
      simp only [h5, Bool.false_eq_true, ↓reduceIte]
      by_cases h6 : (b0 == 0xF0#8) = true
      · simp only [h6, ↓reduceIte]
        match rest with
        | b1 :: b2 :: b3 :: rest' =>
          dsimp only
          cases (0x90#8 ≤ b1 && b1 ≤ 0xBF#8) <;> cases isUtf8Cont b2 <;> cases isUtf8Cont b3
          all_goals try rfl
          simp only [Bool.and_self, ↓reduceIte, Bool.true_and, Option.isSome_map]
          exact ih rest'.length (by simp [← hlen]; omega) rest' rfl
        | [] | [_] | [_, _] => rfl
      simp only [h6, Bool.false_eq_true, ↓reduceIte]
      by_cases h7 : (0xF1#8 ≤ b0 && b0 ≤ 0xF3#8) = true
      · simp only [h7, ↓reduceIte]
        match rest with
        | b1 :: b2 :: b3 :: rest' =>
          dsimp only
          cases isUtf8Cont b1 <;> cases isUtf8Cont b2 <;> cases isUtf8Cont b3
          all_goals try rfl
          simp only [Bool.and_self, ↓reduceIte, Bool.true_and, Option.isSome_map]
          exact ih rest'.length (by simp [← hlen]; omega) rest' rfl
        | [] | [_] | [_, _] => rfl
      simp only [h7, Bool.false_eq_true, ↓reduceIte]
      by_cases h8 : (b0 == 0xF4#8) = true
      · simp only [h8, ↓reduceIte]
        match rest with
        | b1 :: b2 :: b3 :: rest' =>
          dsimp only
          cases (0x80#8 ≤ b1 && b1 ≤ 0x8F#8) <;> cases isUtf8Cont b2 <;> cases isUtf8Cont b3
          all_goals try rfl
          simp only [Bool.and_self, ↓reduceIte, Bool.true_and, Option.isSome_map]
          exact ih rest'.length (by simp [← hlen]; omega) rest' rfl
        | [] | [_] | [_, _] => rfl
      simp only [h8, Bool.false_eq_true, ↓reduceIte]
      rfl

/-- For every byte sequence `bs`, `decodeUtf8Bytes bs` succeeds iff `isValidUtf8 bs = true`. -/
theorem decodeUtf8Bytes_isSome_eq_isValidUtf8 (bs : List Byte) :
    (decodeUtf8Bytes bs).isSome = isValidUtf8 bs := by
  simp [decodeUtf8Bytes, decodeUtf8Chars_isSome_eq_isValidUtf8]

/-! ## Agreement With Lean Standard Library Encoder -/

private theorem char_valid_bounds (c : Char) :
    c.toNat < 0xD800 ∨ (0xE000 ≤ c.toNat ∧ c.toNat ≤ 0x10FFFF) := by
  have h : Nat.isValidChar c.val.toNat := c.valid
  unfold Nat.isValidChar at h
  unfold Char.toNat
  omega

private theorem bv8_ofNat_eq {a b : Nat} (h : a % 256 = b % 256) :
    BitVec.ofNat 8 a = BitVec.ofNat 8 b :=
  BitVec.eq_of_toNat_eq (by simpa [BitVec.toNat_ofNat] using h)

private theorem bv8_ofNat_eq_byte {a : Nat} {b : Byte} (h : a % 256 = b.toNat) :
    BitVec.ofNat 8 a = b :=
  BitVec.eq_of_toNat_eq (by simpa [BitVec.toNat_ofNat] using h)

/-- `utf8EncodeCharBytes` matches Lean core's `String.utf8EncodeChar` for every Unicode scalar value. -/
theorem utf8EncodeCharBytes_eq_stdlib (c : Char) :
    utf8EncodeCharBytes c = (String.utf8EncodeChar c).map UInt8.toBitVec := by
  have hv := char_valid_bounds c
  unfold Char.toNat at hv
  unfold utf8EncodeCharBytes String.utf8EncodeChar Char.toNat
  dsimp only
  split
  · rfl
  · split
    · simp only [List.map_cons, List.map_nil, List.cons.injEq, and_true]
      exact ⟨bv8_ofNat_eq (by omega), bv8_ofNat_eq (by omega)⟩
    · split
      · simp only [List.map_cons, List.map_nil, List.cons.injEq, and_true]
        exact ⟨bv8_ofNat_eq (by omega), bv8_ofNat_eq (by omega), bv8_ofNat_eq (by omega)⟩
      · simp only [List.map_cons, List.map_nil, List.cons.injEq, and_true]
        exact ⟨bv8_ofNat_eq (by omega), bv8_ofNat_eq (by omega),
          bv8_ofNat_eq (by omega), bv8_ofNat_eq (by omega)⟩

/-! ## Universal RFC-3629 Encode / Decode Bijection -/

private theorem char_ofNat_toNat_eq (c : Char) (cp : Nat) (h : cp = c.toNat) :
    Char.ofNat cp = c := by
  subst h
  exact Char.ofNat_toNat c

private theorem char_toNat_ofNat_valid {cp : Nat} (h : Nat.isValidChar cp) :
    (Char.ofNat cp).toNat = cp := by
  simp only [Char.ofNat, Char.ofNatAux, h, ↓reduceDIte, Char.toNat]
  rfl

private theorem map_cons_char_eq (o : Option (List Char)) (c : Char) (cp : Nat) (h : cp = c.toNat) :
    o.map (Char.ofNat cp :: ·) = o.map (c :: ·) := by
  rw [char_ofNat_toNat_eq c cp h]

private theorem decode_bytes3_append (c : Char) (b0 b1 b2 : Byte) (rest : List Byte)
    (hv : c.toNat < 0xD800 ∨ (0xE000 ≤ c.toNat ∧ c.toNat ≤ 0x10FFFF))
    (h2 : ¬c.toNat ≤ 0x7FF) (h3 : c.toNat ≤ 0xFFFF)
    (hb0 : b0.toNat = 0xE0 + c.toNat / 4096)
    (hb1 : b1.toNat = 0x80 + (c.toNat / 64) % 64)
    (hb2 : b2.toNat = 0x80 + c.toNat % 64) :
    decodeUtf8Chars (b0 :: b1 :: b2 :: rest) = (decodeUtf8Chars rest).map (c :: ·) := by
  rw [decodeUtf8Chars.eq_def]
  dsimp only
  have g1 : ¬(b0 ≤ 0x7F#8) := by simp only [BitVec.le_def, BitVec.toNat_ofNat]; omega
  have g2 : (0xC2#8 ≤ b0 && b0 ≤ 0xDF#8) = false := by
    simp only [Bool.and_eq_false_iff, decide_eq_false_iff_not, BitVec.le_def, BitVec.toNat_ofNat]
    omega
  have hc1 : isUtf8Cont b1 = true := by
    simp only [isUtf8Cont, BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]
    omega
  have hc2 : isUtf8Cont b2 = true := by
    simp only [isUtf8Cont, BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]
    omega
  have hcp : (b0.toNat % 16) * 4096 + (b1.toNat % 64) * 64 + b2.toNat % 64 = c.toNat := by omega
  simp only [g1, g2, Bool.false_eq_true, ↓reduceIte]
  by_cases g3 : b0 = 0xE0#8
  · have hb0' : b0.toNat = 0xE0 := by simpa using congrArg BitVec.toNat g3
    have hmid : (0xA0#8 ≤ b1 && b1 ≤ 0xBF#8) = true := by
      simp only [BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]; omega
    rw [g3] at hcp ⊢
    simp only [beq_self_eq_true, hmid, hc2, Bool.and_self, ↓reduceIte]
    exact map_cons_char_eq _ c _ hcp
  have g3f : (b0 == 0xE0#8) = false := beq_false_of_ne g3
  simp only [g3f, Bool.false_eq_true, ↓reduceIte]
  by_cases g5 : b0 = 0xED#8
  · have hb0' : b0.toNat = 0xED := by simpa using congrArg BitVec.toNat g5
    have hmid : (0x80#8 ≤ b1 && b1 ≤ 0x9F#8) = true := by
      simp only [BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]; omega
    rw [g5] at hcp ⊢
    have g4f : ((0xE1#8 ≤ 0xED#8 && 0xED#8 ≤ 0xEC#8) || (0xEE#8 ≤ 0xED#8 && 0xED#8 ≤ 0xEF#8)) = false := rfl
    simp only [g4f, beq_self_eq_true, hmid, hc2, Bool.and_self, Bool.false_eq_true, ↓reduceIte]
    exact map_cons_char_eq _ c _ hcp
  have hb0_ne_e0 : b0.toNat ≠ 0xE0 := fun h => g3 (BitVec.eq_of_toNat_eq h)
  have hb0_ne_ed : b0.toNat ≠ 0xED := fun h => g5 (BitVec.eq_of_toNat_eq h)
  have g4 : ((0xE1#8 ≤ b0 && b0 ≤ 0xEC#8) || (0xEE#8 ≤ b0 && b0 ≤ 0xEF#8)) = true := by
    simp only [Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq, BitVec.le_def, BitVec.toNat_ofNat]
    omega
  simp only [g4, hc1, hc2, Bool.and_self, ↓reduceIte]
  exact map_cons_char_eq _ c _ hcp

private theorem decode_bytes4_append (c : Char) (b0 b1 b2 b3 : Byte) (rest : List Byte)
    (hv : c.toNat < 0xD800 ∨ (0xE000 ≤ c.toNat ∧ c.toNat ≤ 0x10FFFF))
    (h3 : ¬c.toNat ≤ 0xFFFF)
    (hb0 : b0.toNat = 0xF0 + c.toNat / 262144)
    (hb1 : b1.toNat = 0x80 + (c.toNat / 4096) % 64)
    (hb2 : b2.toNat = 0x80 + (c.toNat / 64) % 64)
    (hb3 : b3.toNat = 0x80 + c.toNat % 64) :
    decodeUtf8Chars (b0 :: b1 :: b2 :: b3 :: rest) = (decodeUtf8Chars rest).map (c :: ·) := by
  rw [decodeUtf8Chars.eq_def]
  dsimp only
  have g1 : ¬(b0 ≤ 0x7F#8) := by simp only [BitVec.le_def, BitVec.toNat_ofNat]; omega
  have g2 : (0xC2#8 ≤ b0 && b0 ≤ 0xDF#8) = false := by
    simp only [Bool.and_eq_false_iff, decide_eq_false_iff_not, BitVec.le_def, BitVec.toNat_ofNat]
    omega
  have g3 : (b0 == 0xE0#8) = false :=
    beq_false_of_ne (fun h => by have := congrArg BitVec.toNat h; simp at this; omega)
  have g4 : ((0xE1#8 ≤ b0 && b0 ≤ 0xEC#8) || (0xEE#8 ≤ b0 && b0 ≤ 0xEF#8)) = false := by
    simp only [Bool.or_eq_false_iff, Bool.and_eq_false_iff, decide_eq_false_iff_not,
      BitVec.le_def, BitVec.toNat_ofNat]
    omega
  have g5 : (b0 == 0xED#8) = false :=
    beq_false_of_ne (fun h => by have := congrArg BitVec.toNat h; simp at this; omega)
  have hc1 : isUtf8Cont b1 = true := by
    simp only [isUtf8Cont, BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]
    omega
  have hc2 : isUtf8Cont b2 = true := by
    simp only [isUtf8Cont, BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]
    omega
  have hc3 : isUtf8Cont b3 = true := by
    simp only [isUtf8Cont, BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]
    omega
  have hcp : (b0.toNat % 8) * 262144 + (b1.toNat % 64) * 4096 +
      (b2.toNat % 64) * 64 + b3.toNat % 64 = c.toNat := by omega
  simp only [g1, g2, g3, g4, g5, Bool.false_eq_true, ↓reduceIte]
  by_cases g6 : b0 = 0xF0#8
  · have hb0' : b0.toNat = 0xF0 := by simpa using congrArg BitVec.toNat g6
    have hmid : (0x90#8 ≤ b1 && b1 ≤ 0xBF#8) = true := by
      simp only [BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]; omega
    rw [g6] at hcp ⊢
    simp only [beq_self_eq_true, hmid, hc2, hc3, Bool.and_self, ↓reduceIte]
    exact map_cons_char_eq _ c _ hcp
  have g6f : (b0 == 0xF0#8) = false := beq_false_of_ne g6
  simp only [g6f, Bool.false_eq_true, ↓reduceIte]
  by_cases g8 : b0 = 0xF4#8
  · have hb0' : b0.toNat = 0xF4 := by simpa using congrArg BitVec.toNat g8
    have hmid : (0x80#8 ≤ b1 && b1 ≤ 0x8F#8) = true := by
      simp only [BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]; omega
    rw [g8] at hcp ⊢
    have g7f : (0xF1#8 ≤ 0xF4#8 && 0xF4#8 ≤ 0xF3#8) = false := rfl
    simp only [g7f, beq_self_eq_true, hmid, hc2, hc3, Bool.and_self, Bool.false_eq_true, ↓reduceIte]
    exact map_cons_char_eq _ c _ hcp
  have hb0_ne_f0 : b0.toNat ≠ 0xF0 := fun h => g6 (BitVec.eq_of_toNat_eq h)
  have hb0_ne_f4 : b0.toNat ≠ 0xF4 := fun h => g8 (BitVec.eq_of_toNat_eq h)
  have g7 : (0xF1#8 ≤ b0 && b0 ≤ 0xF3#8) = true := by
    simp only [Bool.and_eq_true, decide_eq_true_eq, BitVec.le_def, BitVec.toNat_ofNat]
    omega
  simp only [g7, hc1, hc2, hc3, Bool.and_self, ↓reduceIte]
  exact map_cons_char_eq _ c _ hcp

private theorem decodeUtf8Chars_utf8EncodeCharBytes_append (c : Char) (rest : List Byte) :
    decodeUtf8Chars (utf8EncodeCharBytes c ++ rest) = (decodeUtf8Chars rest).map (c :: ·) := by
  have hv := char_valid_bounds c
  unfold utf8EncodeCharBytes
  dsimp only
  by_cases h1 : c.toNat ≤ 0x7F
  · simp only [h1, ↓reduceIte, List.singleton_append]
    rw [decodeUtf8Chars.eq_def]
    have g1 : BitVec.ofNat 8 c.toNat ≤ 0x7F#8 := by
      simp only [BitVec.le_def, BitVec.toNat_ofNat]; omega
    simp only [g1, ↓reduceIte]
    exact map_cons_char_eq _ c _ (by simp only [BitVec.toNat_ofNat]; omega)
  by_cases h2 : c.toNat ≤ 0x7FF
  · simp only [h1, h2, ↓reduceIte, List.cons_append, List.nil_append]
    rw [decodeUtf8Chars.eq_def]
    have g1 : ¬(BitVec.ofNat 8 (0xC0 + c.toNat / 64) ≤ 0x7F#8) := by
      simp only [BitVec.le_def, BitVec.toNat_ofNat]; omega
    have g2 : (0xC2#8 ≤ BitVec.ofNat 8 (0xC0 + c.toNat / 64) &&
        BitVec.ofNat 8 (0xC0 + c.toNat / 64) ≤ 0xDF#8) = true := by
      simp only [BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]; omega
    have hc1 : isUtf8Cont (BitVec.ofNat 8 (0x80 + c.toNat % 64)) = true := by
      simp only [isUtf8Cont, BitVec.le_def, BitVec.toNat_ofNat, Bool.and_eq_true, decide_eq_true_eq]
      omega
    simp only [g1, g2, hc1, ↓reduceIte]
    exact map_cons_char_eq _ c _ (by simp only [BitVec.toNat_ofNat]; omega)
  by_cases h3 : c.toNat ≤ 0xFFFF
  · simp only [h1, h2, h3, ↓reduceIte, List.cons_append, List.nil_append]
    exact decode_bytes3_append c _ _ _ rest hv h2 h3
      (by simp only [BitVec.toNat_ofNat]; omega)
      (by simp only [BitVec.toNat_ofNat]; omega)
      (by simp only [BitVec.toNat_ofNat]; omega)
  · simp only [h1, h2, h3, ↓reduceIte, List.cons_append, List.nil_append]
    exact decode_bytes4_append c _ _ _ _ rest hv h3
      (by simp only [BitVec.toNat_ofNat]; omega)
      (by simp only [BitVec.toNat_ofNat]; omega)
      (by simp only [BitVec.toNat_ofNat]; omega)
      (by simp only [BitVec.toNat_ofNat]; omega)

/-- Encoding any list of Unicode scalar values and decoding returns the original list. -/
theorem decodeUtf8Chars_flatMap_encode (cs : List Char) :
    decodeUtf8Chars (cs.flatMap utf8EncodeCharBytes) = some cs := by
  induction cs with
  | nil => rfl
  | cons c rest ih =>
    rw [List.flatMap_cons, decodeUtf8Chars_utf8EncodeCharBytes_append, ih]
    rfl

/-- Encoding any Lean `String` with `stringToWireBytes` round-trips through `decodeUtf8Bytes`. -/
theorem decodeUtf8Bytes_stringToWireBytes (s : String) :
    decodeUtf8Bytes (stringToWireBytes s) = some s := by
  simp [decodeUtf8Bytes, stringToWireBytes, decodeUtf8Chars_flatMap_encode]

/-- Every string encoded by `stringToWireBytes` passes `isValidUtf8`. -/
theorem isValidUtf8_stringToWireBytes (s : String) :
    isValidUtf8 (stringToWireBytes s) = true := by
  rw [← decodeUtf8Bytes_isSome_eq_isValidUtf8, decodeUtf8Bytes_stringToWireBytes]
  rfl

private theorem encode_decoded2 (b0 b1 : Byte) (h0 : 0xC2 ≤ b0.toNat ∧ b0.toNat ≤ 0xDF)
    (h1 : 0x80 ≤ b1.toNat ∧ b1.toNat ≤ 0xBF) :
    utf8EncodeCharBytes (Char.ofNat ((b0.toNat % 32) * 64 + b1.toNat % 64)) = [b0, b1] := by
  have hch := char_toNat_ofNat_valid (cp := (b0.toNat % 32) * 64 + b1.toNat % 64) (Or.inl (by omega))
  unfold utf8EncodeCharBytes
  rw [hch]
  have g1 : ¬((b0.toNat % 32) * 64 + b1.toNat % 64 ≤ 0x7F) := by omega
  have g2 : (b0.toNat % 32) * 64 + b1.toNat % 64 ≤ 0x7FF := by omega
  simp only [g1, g2, ↓reduceIte, List.cons.injEq, and_true]
  exact ⟨bv8_ofNat_eq_byte (by omega), bv8_ofNat_eq_byte (by omega)⟩

private theorem encode_decoded3 (b0 b1 b2 : Byte)
    (hrange : (b0.toNat = 0xE0 ∧ 0xA0 ≤ b1.toNat ∧ b1.toNat ≤ 0xBF) ∨
      (((0xE1 ≤ b0.toNat ∧ b0.toNat ≤ 0xEC) ∨ (0xEE ≤ b0.toNat ∧ b0.toNat ≤ 0xEF)) ∧
        0x80 ≤ b1.toNat ∧ b1.toNat ≤ 0xBF) ∨
      (b0.toNat = 0xED ∧ 0x80 ≤ b1.toNat ∧ b1.toNat ≤ 0x9F))
    (h2 : 0x80 ≤ b2.toNat ∧ b2.toNat ≤ 0xBF) :
    utf8EncodeCharBytes
      (Char.ofNat ((b0.toNat % 16) * 4096 + (b1.toNat % 64) * 64 + b2.toNat % 64)) =
      [b0, b1, b2] := by
  have hvalid : Nat.isValidChar ((b0.toNat % 16) * 4096 + (b1.toNat % 64) * 64 + b2.toNat % 64) := by
    unfold Nat.isValidChar; omega
  have hch := char_toNat_ofNat_valid hvalid
  unfold utf8EncodeCharBytes
  rw [hch]
  have g1 : ¬((b0.toNat % 16) * 4096 + (b1.toNat % 64) * 64 + b2.toNat % 64 ≤ 0x7F) := by omega
  have g2 : ¬((b0.toNat % 16) * 4096 + (b1.toNat % 64) * 64 + b2.toNat % 64 ≤ 0x7FF) := by omega
  have g3 : (b0.toNat % 16) * 4096 + (b1.toNat % 64) * 64 + b2.toNat % 64 ≤ 0xFFFF := by omega
  simp only [g1, g2, g3, ↓reduceIte, List.cons.injEq, and_true]
  exact ⟨bv8_ofNat_eq_byte (by omega), bv8_ofNat_eq_byte (by omega), bv8_ofNat_eq_byte (by omega)⟩

private theorem encode_decoded4 (b0 b1 b2 b3 : Byte)
    (hrange : (b0.toNat = 0xF0 ∧ 0x90 ≤ b1.toNat ∧ b1.toNat ≤ 0xBF) ∨
      (0xF1 ≤ b0.toNat ∧ b0.toNat ≤ 0xF3 ∧ 0x80 ≤ b1.toNat ∧ b1.toNat ≤ 0xBF) ∨
      (b0.toNat = 0xF4 ∧ 0x80 ≤ b1.toNat ∧ b1.toNat ≤ 0x8F))
    (h2 : 0x80 ≤ b2.toNat ∧ b2.toNat ≤ 0xBF)
    (h3 : 0x80 ≤ b3.toNat ∧ b3.toNat ≤ 0xBF) :
    utf8EncodeCharBytes
      (Char.ofNat ((b0.toNat % 8) * 262144 + (b1.toNat % 64) * 4096 +
        (b2.toNat % 64) * 64 + b3.toNat % 64)) =
      [b0, b1, b2, b3] := by
  have hvalid : Nat.isValidChar ((b0.toNat % 8) * 262144 + (b1.toNat % 64) * 4096 +
      (b2.toNat % 64) * 64 + b3.toNat % 64) := Or.inr (by omega)
  have hch := char_toNat_ofNat_valid hvalid
  unfold utf8EncodeCharBytes
  rw [hch]
  have g1 : ¬((b0.toNat % 8) * 262144 + (b1.toNat % 64) * 4096 +
      (b2.toNat % 64) * 64 + b3.toNat % 64 ≤ 0x7F) := by omega
  have g2 : ¬((b0.toNat % 8) * 262144 + (b1.toNat % 64) * 4096 +
      (b2.toNat % 64) * 64 + b3.toNat % 64 ≤ 0x7FF) := by omega
  have g3 : ¬((b0.toNat % 8) * 262144 + (b1.toNat % 64) * 4096 +
      (b2.toNat % 64) * 64 + b3.toNat % 64 ≤ 0xFFFF) := by omega
  simp only [g1, g2, g3, ↓reduceIte, List.cons.injEq, and_true]
  exact ⟨bv8_ofNat_eq_byte (by omega), bv8_ofNat_eq_byte (by omega),
    bv8_ofNat_eq_byte (by omega), bv8_ofNat_eq_byte (by omega)⟩

/-- Canonicality: every byte list accepted by `decodeUtf8Chars` is the unique RFC-3629 encoding
    of its decoded scalar values (ruling out overlongs, surrogates, and duplicate encodings). -/
theorem flatMap_encode_of_decodeUtf8Chars (bs : List Byte) (cs : List Char)
    (h : decodeUtf8Chars bs = some cs) :
    cs.flatMap utf8EncodeCharBytes = bs := by
  induction hlen : bs.length using Nat.strongRecOn generalizing bs cs with
  | _ n ih =>
    cases bs with
    | nil =>
      simp only [decodeUtf8Chars, Option.some.injEq] at h
      subst h
      rfl
    | cons b0 rest =>
      rw [decodeUtf8Chars.eq_def] at h
      dsimp only at h
      by_cases h1 : b0 ≤ 0x7F#8
      · simp only [h1, ↓reduceIte, Option.map_eq_some_iff] at h
        rcases h with ⟨cs', hdec, rfl⟩
        rw [List.flatMap_cons, ih rest.length (by simp [← hlen]) rest cs' hdec rfl]
        have hb0 : b0.toNat ≤ 0x7F := by simpa [BitVec.le_def] using h1
        have hch := char_toNat_ofNat_valid (cp := b0.toNat) (Or.inl (by omega))
        unfold utf8EncodeCharBytes
        rw [hch]
        simp only [hb0, ↓reduceIte, List.singleton_append]
        exact congrArg (· :: rest) (bv8_ofNat_eq_byte (Nat.mod_eq_of_lt b0.isLt))
      simp only [h1, ↓reduceIte] at h
      by_cases h2 : (0xC2#8 ≤ b0 && b0 ≤ 0xDF#8) = true
      · simp only [h2, ↓reduceIte] at h
        cases rest with
        | nil => cases h
        | cons b1 rest' =>
          dsimp only at h
          split at h
          · rename_i hc
            simp only [Option.map_eq_some_iff] at h
            rcases h with ⟨cs', hdec, rfl⟩
            rw [List.flatMap_cons, ih rest'.length (by simp [← hlen]; omega) rest' cs' hdec rfl]
            simp only [BitVec.le_def, BitVec.toNat_ofNat, isUtf8Cont, Bool.and_eq_true,
              decide_eq_true_eq] at h2 hc
            rw [encode_decoded2 b0 b1 (by omega) (by omega)]
            rfl
          · cases h
      simp only [h2, Bool.false_eq_true, ↓reduceIte] at h
      by_cases h3 : (b0 == 0xE0#8) = true
      · simp only [h3, ↓reduceIte] at h
        match rest with
        | b1 :: b2 :: rest' =>
          dsimp only at h
          split at h
          · rename_i hc
            simp only [Option.map_eq_some_iff] at h
            rcases h with ⟨cs', hdec, rfl⟩
            rw [List.flatMap_cons, ih rest'.length (by simp [← hlen]; omega) rest' cs' hdec rfl]
            simp only [BitVec.le_def, BitVec.toNat_ofNat, beq_iff_eq, BitVec.toNat_eq, isUtf8Cont,
              Bool.and_eq_true, decide_eq_true_eq] at h3 hc
            rw [encode_decoded3 b0 b1 b2 (Or.inl (by omega)) (by omega)]
            rfl
          · cases h
        | [] | [_] => cases h
      simp only [h3, Bool.false_eq_true, ↓reduceIte] at h
      by_cases h4 : ((0xE1#8 ≤ b0 && b0 ≤ 0xEC#8) || (0xEE#8 ≤ b0 && b0 ≤ 0xEF#8)) = true
      · simp only [h4, ↓reduceIte] at h
        match rest with
        | b1 :: b2 :: rest' =>
          dsimp only at h
          split at h
          · rename_i hc
            simp only [Option.map_eq_some_iff] at h
            rcases h with ⟨cs', hdec, rfl⟩
            rw [List.flatMap_cons, ih rest'.length (by simp [← hlen]; omega) rest' cs' hdec rfl]
            simp only [BitVec.le_def, BitVec.toNat_ofNat, isUtf8Cont, Bool.and_eq_true,
              Bool.or_eq_true, decide_eq_true_eq] at h4 hc
            rw [encode_decoded3 b0 b1 b2 (Or.inr (Or.inl (by omega))) (by omega)]
            rfl
          · cases h
        | [] | [_] => cases h
      simp only [h4, Bool.false_eq_true, ↓reduceIte] at h
      by_cases h5 : (b0 == 0xED#8) = true
      · simp only [h5, ↓reduceIte] at h
        match rest with
        | b1 :: b2 :: rest' =>
          dsimp only at h
          split at h
          · rename_i hc
            simp only [Option.map_eq_some_iff] at h
            rcases h with ⟨cs', hdec, rfl⟩
            rw [List.flatMap_cons, ih rest'.length (by simp [← hlen]; omega) rest' cs' hdec rfl]
            simp only [BitVec.le_def, BitVec.toNat_ofNat, beq_iff_eq, BitVec.toNat_eq, isUtf8Cont,
              Bool.and_eq_true, decide_eq_true_eq] at h5 hc
            rw [encode_decoded3 b0 b1 b2 (Or.inr (Or.inr (by omega))) (by omega)]
            rfl
          · cases h
        | [] | [_] => cases h
      simp only [h5, Bool.false_eq_true, ↓reduceIte] at h
      by_cases h6 : (b0 == 0xF0#8) = true
      · simp only [h6, ↓reduceIte] at h
        match rest with
        | b1 :: b2 :: b3 :: rest' =>
          dsimp only at h
          split at h
          · rename_i hc
            simp only [Option.map_eq_some_iff] at h
            rcases h with ⟨cs', hdec, rfl⟩
            rw [List.flatMap_cons, ih rest'.length (by simp [← hlen]; omega) rest' cs' hdec rfl]
            simp only [BitVec.le_def, BitVec.toNat_ofNat, beq_iff_eq, BitVec.toNat_eq, isUtf8Cont,
              Bool.and_eq_true, decide_eq_true_eq] at h6 hc
            rw [encode_decoded4 b0 b1 b2 b3 (Or.inl (by omega)) (by omega) (by omega)]
            rfl
          · cases h
        | [] | [_] | [_, _] => cases h
      simp only [h6, Bool.false_eq_true, ↓reduceIte] at h
      by_cases h7 : (0xF1#8 ≤ b0 && b0 ≤ 0xF3#8) = true
      · simp only [h7, ↓reduceIte] at h
        match rest with
        | b1 :: b2 :: b3 :: rest' =>
          dsimp only at h
          split at h
          · rename_i hc
            simp only [Option.map_eq_some_iff] at h
            rcases h with ⟨cs', hdec, rfl⟩
            rw [List.flatMap_cons, ih rest'.length (by simp [← hlen]; omega) rest' cs' hdec rfl]
            simp only [BitVec.le_def, BitVec.toNat_ofNat, isUtf8Cont, Bool.and_eq_true,
              decide_eq_true_eq] at h7 hc
            rw [encode_decoded4 b0 b1 b2 b3 (Or.inr (Or.inl (by omega))) (by omega) (by omega)]
            rfl
          · cases h
        | [] | [_] | [_, _] => cases h
      simp only [h7, Bool.false_eq_true, ↓reduceIte] at h
      by_cases h8 : (b0 == 0xF4#8) = true
      · simp only [h8, ↓reduceIte] at h
        match rest with
        | b1 :: b2 :: b3 :: rest' =>
          dsimp only at h
          split at h
          · rename_i hc
            simp only [Option.map_eq_some_iff] at h
            rcases h with ⟨cs', hdec, rfl⟩
            rw [List.flatMap_cons, ih rest'.length (by simp [← hlen]; omega) rest' cs' hdec rfl]
            simp only [BitVec.le_def, BitVec.toNat_ofNat, beq_iff_eq, BitVec.toNat_eq, isUtf8Cont,
              Bool.and_eq_true, decide_eq_true_eq] at h8 hc
            rw [encode_decoded4 b0 b1 b2 b3 (Or.inr (Or.inr (by omega))) (by omega) (by omega)]
            rfl
          · cases h
        | [] | [_] | [_, _] => cases h
      simp only [h8, Bool.false_eq_true, ↓reduceIte] at h
      cases h

/-- `decodeUtf8Bytes` succeeds with `s` iff `bs` is the exact encoding `stringToWireBytes s`. -/
theorem decodeUtf8Bytes_eq_some_iff (bs : List Byte) (s : String) :
    decodeUtf8Bytes bs = some s ↔ bs = stringToWireBytes s := by
  constructor
  · intro h
    simp only [decodeUtf8Bytes, Option.map_eq_some_iff] at h
    rcases h with ⟨cs, hdec, rfl⟩
    simpa [stringToWireBytes] using (flatMap_encode_of_decodeUtf8Chars bs cs hdec).symm
  · rintro rfl
    exact decodeUtf8Bytes_stringToWireBytes s

/-- `isValidUtf8 bs = true` iff `bs` equals `stringToWireBytes s` for some Lean `String`. -/
theorem isValidUtf8_iff_exists_string (bs : List Byte) :
    isValidUtf8 bs = true ↔ ∃ s : String, bs = stringToWireBytes s := by
  rw [← decodeUtf8Bytes_isSome_eq_isValidUtf8, Option.isSome_iff_exists]
  constructor
  · rintro ⟨s, hs⟩
    exact ⟨s, (decodeUtf8Bytes_eq_some_iff bs s).mp hs⟩
  · rintro ⟨s, rfl⟩
    exact ⟨s, decodeUtf8Bytes_stringToWireBytes s⟩

/-! ## Concrete RFC-3629 Vectors -/

theorem utf8_roundtrip_ascii_and_multibyte :
    decodeUtf8Bytes (stringToWireBytes "") = some "" ∧
    decodeUtf8Bytes (stringToWireBytes "fuchsia.io/Directory") = some "fuchsia.io/Directory" ∧
    stringToWireBytes "/svc" = bytesOf [0x2F, 0x73, 0x76, 0x63] ∧
    stringToWireBytes "é" = bytesOf [0xC3, 0xA9] ∧
    decodeUtf8Bytes (stringToWireBytes "é") = some "é" ∧
    stringToWireBytes "€" = bytesOf [0xE2, 0x82, 0xAC] ∧
    decodeUtf8Bytes (stringToWireBytes "€") = some "€" ∧
    stringToWireBytes "🚀" = bytesOf [0xF0, 0x9F, 0x9A, 0x80] ∧
    decodeUtf8Bytes (stringToWireBytes "🚀") = some "🚀" ∧
    stringToWireBytes "\uFEFF" = bytesOf [0xEF, 0xBB, 0xBF] ∧
    decodeUtf8Bytes (stringToWireBytes "aé€🚀") = some "aé€🚀" ∧
    isValidUtf8 (stringToWireBytes "aé€🚀") = true ∧
    isUtf8Cont 0x7F#8 = false ∧ isUtf8Cont 0x80#8 = true ∧
    isUtf8Cont 0xBF#8 = true ∧ isUtf8Cont 0xC0#8 = false := by
  decide +kernel

theorem utf8_scalar_boundaries :
    utf8EncodeCharBytes (Char.ofNat 0x0000) = bytesOf [0x00] ∧
    utf8EncodeCharBytes (Char.ofNat 0x007F) = bytesOf [0x7F] ∧
    utf8EncodeCharBytes (Char.ofNat 0x0080) = bytesOf [0xC2, 0x80] ∧
    utf8EncodeCharBytes (Char.ofNat 0x07FF) = bytesOf [0xDF, 0xBF] ∧
    utf8EncodeCharBytes (Char.ofNat 0x0800) = bytesOf [0xE0, 0xA0, 0x80] ∧
    utf8EncodeCharBytes (Char.ofNat 0xD7FF) = bytesOf [0xED, 0x9F, 0xBF] ∧
    utf8EncodeCharBytes (Char.ofNat 0xE000) = bytesOf [0xEE, 0x80, 0x80] ∧
    utf8EncodeCharBytes (Char.ofNat 0xFFFF) = bytesOf [0xEF, 0xBF, 0xBF] ∧
    utf8EncodeCharBytes (Char.ofNat 0x10000) = bytesOf [0xF0, 0x90, 0x80, 0x80] ∧
    utf8EncodeCharBytes (Char.ofNat 0x10FFFF) = bytesOf [0xF4, 0x8F, 0xBF, 0xBF] ∧
    decodeOptUtf8Bytes none = some none ∧
    decodeOptUtf8Bytes (some (stringToWireBytes "ok")) = some (some "ok") ∧
    decodeOptUtf8Bytes (some (bytesOf [0xED, 0xA0, 0x80])) = none := by
  decide +kernel

theorem utf8_rejects_invalid_sequences :
    -- Overlong encodings.
    isValidUtf8 (bytesOf [0xC0, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xC0, 0xAF]) = false ∧
    isValidUtf8 (bytesOf [0xC1, 0xBF]) = false ∧
    isValidUtf8 (bytesOf [0xE0, 0x80, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xE0, 0x80, 0xAF]) = false ∧
    isValidUtf8 (bytesOf [0xE0, 0x9F, 0xBF]) = false ∧
    isValidUtf8 (bytesOf [0xF0, 0x80, 0x80, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xF0, 0x80, 0x80, 0xAF]) = false ∧
    isValidUtf8 (bytesOf [0xF0, 0x8F, 0xBF, 0xBF]) = false ∧
    -- UTF-16 surrogates (U+D800..U+DFFF).
    isValidUtf8 (bytesOf [0xED, 0xA0, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xED, 0xAD, 0xBF]) = false ∧
    isValidUtf8 (bytesOf [0xED, 0xAE, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xED, 0xAF, 0xBF]) = false ∧
    isValidUtf8 (bytesOf [0xED, 0xB0, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xED, 0xBF, 0xBF]) = false ∧
    -- Code points above U+10FFFF.
    isValidUtf8 (bytesOf [0xF4, 0x90, 0x80, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xF5, 0x80, 0x80, 0x80]) = false ∧
    -- Unexpected continuations, truncations, bad trailing bytes, and invalid lead bytes.
    isValidUtf8 (bytesOf [0x80]) = false ∧
    isValidUtf8 (bytesOf [0xBF]) = false ∧
    isValidUtf8 (bytesOf [0xC2]) = false ∧
    isValidUtf8 (bytesOf [0xC2, 0x7F]) = false ∧
    isValidUtf8 (bytesOf [0xE2, 0x82]) = false ∧
    isValidUtf8 (bytesOf [0xE1, 0x7F, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xE1, 0x80, 0x7F]) = false ∧
    isValidUtf8 (bytesOf [0xF0, 0x9F, 0x9A]) = false ∧
    isValidUtf8 (bytesOf [0xF0, 0x7F, 0x80, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xF0, 0x90, 0x7F, 0x80]) = false ∧
    isValidUtf8 (bytesOf [0xF0, 0x90, 0x80, 0x7F]) = false ∧
    isValidUtf8 (bytesOf [0xFE]) = false ∧
    isValidUtf8 (bytesOf [0xFF]) = false := by
  decide +kernel

end Sdk.Vx.Tcb.Unicode.Tests
