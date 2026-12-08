/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Pure
public import ProofLib.Pure.Bytes
public import ProofLib.Pure.Slice

/-!
# Pure Protocol Buffers Wire Encoding, LEB128 Varints, and Field Skipping (`ProofLib.Pure.Protobuf`)

- **Layer / Role**: Untrusted pure proof library (`ProofLib.Pure`, `Init` + `Arm64.Trusted.Pure`
  only, enforced by `pure-import-boundary`).
- **Purpose**: Pure theory of Protocol Buffers wire encoding, canonical 1–10 byte unsigned LEB128
  varint serialization (`encodeVarint`), permissive 1–10 byte varint deserialization matching
  standard 64-bit overflow checks (`decodeVarint`), canonicality vs. overlong characterization
  (`IsCanonicalVarint`), field key / tag and length-delimited framing combinators (`encodeKey`,
  `decodeKey`, `encodeLenDelim`, `decodeLenDelim`), and bounded-depth unknown-field skipping
  (`skipField`, `skipFieldWithTag`).
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon.Pure.Protobuf

/-! ## Private Bitvector & Arithmetic Helpers -/

private theorem and_shiftLeft_eq_zero_of_lt {w : Nat} {lo hi : BitVec w} {k : Nat}
    (hlo : lo.toNat < 2 ^ k) :
    lo &&& (hi <<< k) = 0#w := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi_w
  rw [BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_zero]
  by_cases hik : i < k
  · simp [hik]
  · have hpow : 2 ^ k ≤ 2 ^ i := Nat.pow_le_pow_right (by omega) (by omega)
    have hlt : lo.toNat < 2 ^ i := Nat.lt_of_lt_of_le hlo hpow
    have hbit : lo.getLsbD i = false := by
      rw [BitVec.getLsbD, Nat.testBit_lt_two_pow hlt]
    simp [hbit]

private theorem toNat_or_shiftLeft_of_lt {w : Nat} {lo hi : BitVec w} {k : Nat}
    (hlo : lo.toNat < 2 ^ k) (hhi : lo.toNat + hi.toNat * 2 ^ k < 2 ^ w) :
    (lo ||| (hi <<< k)).toNat = lo.toNat + hi.toNat * 2 ^ k := by
  rw [← BitVec.add_eq_or_of_and_eq_zero lo (hi <<< k) (and_shiftLeft_eq_zero_of_lt hlo)]
  rw [BitVec.toNat_add, BitVec.toNat_shiftLeft]
  have hshift_lt : hi.toNat * 2 ^ k < 2 ^ w := by omega
  have hmod1 : (hi.toNat <<< k) % 2 ^ w = hi.toNat * 2 ^ k := by
    rw [Nat.shiftLeft_eq]
    exact Nat.mod_eq_of_lt hshift_lt
  rw [hmod1]
  exact Nat.mod_eq_of_lt hhi

private theorem toNat_and_0x7f (b : BitVec 8) :
    (b &&& 0x7f#8).toNat = b.toNat % 128 := by
  rw [BitVec.toNat_and]
  change b.toNat &&& (2 ^ 7 - 1) = b.toNat % 128
  rw [Nat.and_two_pow_sub_one_eq_mod]

private theorem toNat_and_0x07 (b : BitVec 8) :
    (b &&& 0x07#8).toNat = b.toNat % 8 := by
  rw [BitVec.toNat_and]
  change b.toNat &&& (2 ^ 3 - 1) = b.toNat % 8
  rw [Nat.and_two_pow_sub_one_eq_mod]

private theorem and_0x7f_of_lt_0x80 {b : BitVec 8} (hb : b < 0x80#8) :
    b &&& 0x7f#8 = b := by
  apply BitVec.eq_of_toNat_eq
  rw [toNat_and_0x7f]
  have hlt : b.toNat < 128 := by simpa [BitVec.lt_def] using hb
  omega

private theorem toNat_cont_byte (b : BitVec 8) :
    (((b &&& 0x7f#8) ||| 0x80#8)).toNat = b.toNat % 128 + 128 := by
  have h80 : (0x80#8 : BitVec 8) = 1#8 <<< 7 := rfl
  rw [h80]
  have hlo : (b &&& 0x7f#8).toNat < 2 ^ 7 := by
    rw [toNat_and_0x7f]; omega
  have hsum : (b &&& 0x7f#8).toNat + (1#8 : BitVec 8).toNat * 2 ^ 7 < 2 ^ 8 := by
    rw [toNat_and_0x7f]; change b.toNat % 128 + 1 * 128 < 256; omega
  have h := toNat_or_shiftLeft_of_lt hlo hsum
  rw [toNat_and_0x7f] at h
  simpa using h

/-! ## Wire Types (`WireType`) -/

/-- Protocol Buffers binary wire types (codes `0..5`; wire codes `6` and `7` are invalid). -/
inductive WireType where
  | varint
  | sixtyFourBit
  | lengthDelimited
  | startGroup
  | endGroup
  | thirtyTwoBit
  deriving DecidableEq, Repr, Inhabited

/-- 3-bit wire code (`0#8..5#8`) of a `WireType`. -/
def WireType.toCode : WireType → BitVec 8
  | .varint          => 0#8
  | .sixtyFourBit    => 1#8
  | .lengthDelimited => 2#8
  | .startGroup      => 3#8
  | .endGroup        => 4#8
  | .thirtyTwoBit    => 5#8

/-- `UInt8` wire code (`0..5`) of a `WireType`. -/
def WireType.toUInt8 (wt : WireType) : UInt8 :=
  UInt8.ofBitVec wt.toCode

/-- Parse a `WireType` from the low 3 bits (`b &&& 0x07#8`) of a byte (`0..5` valid; `6, 7`
    yield `none`). -/
def WireType.ofLow3? (b : BitVec 8) : Option WireType :=
  match b &&& 0x07#8 with
  | 0#8 => some .varint
  | 1#8 => some .sixtyFourBit
  | 2#8 => some .lengthDelimited
  | 3#8 => some .startGroup
  | 4#8 => some .endGroup
  | 5#8 => some .thirtyTwoBit
  | _   => none

@[simp] theorem WireType.ofLow3?_toCode (wt : WireType) :
    WireType.ofLow3? wt.toCode = some wt := by
  cases wt <;> rfl

theorem WireType.toCode_lt_6 (wt : WireType) :
    wt.toCode < 6#8 := by
  cases wt <;> decide

theorem WireType.toCode_toNat_lt_6 (wt : WireType) :
    wt.toCode.toNat < 6 := by
  cases wt <;> decide

theorem WireType.toCode_injective {wt₁ wt₂ : WireType} (h : wt₁.toCode = wt₂.toCode) :
    wt₁ = wt₂ := by
  cases wt₁ <;> cases wt₂ <;> cases h <;> rfl

private theorem low3_cases (b : BitVec 8) :
    b &&& 0x07#8 = 0#8 ∨ b &&& 0x07#8 = 1#8 ∨ b &&& 0x07#8 = 2#8 ∨ b &&& 0x07#8 = 3#8 ∨
    b &&& 0x07#8 = 4#8 ∨ b &&& 0x07#8 = 5#8 ∨ b &&& 0x07#8 = 6#8 ∨ b &&& 0x07#8 = 7#8 := by
  have hlt : (b &&& 0x07#8).toNat < 8 := by rw [toNat_and_0x07]; omega
  have heq : ∀ k : Nat, (b &&& 0x07#8).toNat = k → b &&& 0x07#8 = BitVec.ofNat 8 k := by
    intro k hk
    apply BitVec.eq_of_toNat_eq
    rw [hk, BitVec.toNat_ofNat]
    omega
  rcases h : (b &&& 0x07#8).toNat with _ | _ | _ | _ | _ | _ | _ | _ | n
  · exact Or.inl (heq 0 h)
  · exact Or.inr (Or.inl (heq 1 h))
  · exact Or.inr (Or.inr (Or.inl (heq 2 h)))
  · exact Or.inr (Or.inr (Or.inr (Or.inl (heq 3 h))))
  · exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (heq 4 h)))))
  · exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (heq 5 h))))))
  · exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (heq 6 h)))))))
  · exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (heq 7 h)))))))
  · omega

theorem WireType.ofLow3?_eq_some_iff (b : BitVec 8) (wt : WireType) :
    WireType.ofLow3? b = some wt ↔ b &&& 0x07#8 = wt.toCode := by
  unfold WireType.ofLow3?
  rcases low3_cases b with h | h | h | h | h | h | h | h <;> rw [h] <;> cases wt <;> decide

/-! ## Canonical `encodeVarint` & Permissive 1–10 Byte `decodeVarint` -/

/-- Fuel-bounded LEB128 encoder helper (`fuel = 9` covers all 64-bit unsigned integers in 1..10
    bytes by structural recursion). -/
def encodeVarintAux : Nat → BitVec 64 → List (BitVec 8)
  | 0, v => [v.setWidth 8]
  | fuel + 1, v =>
      if v < 0x80#64 then
        [v.setWidth 8]
      else
        ((v.setWidth 8 &&& 0x7f#8) ||| 0x80#8) :: encodeVarintAux fuel (v >>> 7)

/-- Canonical minimal-length 1..10 byte unsigned LEB128 encoding of `v : BitVec 64`. -/
def encodeVarint (v : BitVec 64) : List (BitVec 8) :=
  encodeVarintAux 9 v

/-- Imperative 1..10 byte LEB128 decoder loop (`i = 0..9` via `fuel = 9 - i`, `shift = 7 * i`):
    - At bytes `0..8` (`fuel = 8..0` + 1), accumulates `(b &&& 0x7f).setWidth 64 <<< shift` and
      returns `some (acc', rest)` as soon as `b < 0x80#8`.
    - At the 10th byte (`fuel = 0`, `shift = 63`), requires `b < 0x02#8` (`b ≤ 1#8`) so bit 63 does
      not overflow 64 bits; returns `none` if `b ≥ 0x02#8` or input ends prematurely. -/
def decodeVarintLoop : Nat → Nat → BitVec 64 → List (BitVec 8) →
    Option (BitVec 64 × List (BitVec 8))
  | _, _, _, [] => none
  | 0, shift, acc, b :: rest =>
      if b < 0x02#8 then
        some (acc ||| ((b &&& 0x7f#8).setWidth 64 <<< shift), rest)
      else
        none
  | fuel + 1, shift, acc, b :: rest =>
      let acc' := acc ||| ((b &&& 0x7f#8).setWidth 64 <<< shift)
      if b < 0x80#8 then
        some (acc', rest)
      else
        decodeVarintLoop fuel (shift + 7) acc' rest

/-- Permissive 1..10 byte unsigned LEB128 varint decoder accepting canonical encodings and
    overlong zero-padded encodings up to 10 bytes whose 10th byte satisfies `b < 0x02#8`. -/
def decodeVarint (bs : List (BitVec 8)) : Option (BitVec 64 × List (BitVec 8)) :=
  decodeVarintLoop 9 0 0#64 bs

/-- Structural right-nested characterization of `decodeVarintLoop` (eliminates `shift`/`acc` for
    inductive proofs while remaining definitionally simple). -/
def decodeVarintAux : Nat → List (BitVec 8) → Option (BitVec 64 × List (BitVec 8))
  | _, [] => none
  | 0, b :: rest =>
      if b < 0x02#8 then
        some (b.setWidth 64, rest)
      else
        none
  | fuel + 1, b :: rest =>
      if b < 0x80#8 then
        some (b.setWidth 64, rest)
      else
        match decodeVarintAux fuel rest with
        | none => none
        | some (hi, rest') => some ((b &&& 0x7f#8).setWidth 64 ||| (hi <<< 7), rest')

theorem decodeVarintLoop_eq_aux (fuel shift : Nat) (acc : BitVec 64) (bs : List (BitVec 8)) :
    decodeVarintLoop fuel shift acc bs =
      (decodeVarintAux fuel bs).map
        (fun (p : BitVec 64 × List (BitVec 8)) => (acc ||| (p.1 <<< shift), p.2)) := by
  induction fuel generalizing shift acc bs with
  | zero =>
    cases bs with
    | nil => rfl
    | cons b rest =>
      unfold decodeVarintLoop decodeVarintAux
      by_cases hb : b < 0x02#8
      · have hb80 : b < 0x80#8 := by
          have : b.toNat < 2 := by simpa [BitVec.lt_def] using hb
          simpa [BitVec.lt_def] using (by omega : b.toNat < 128)
        simp [hb, and_0x7f_of_lt_0x80 hb80]
      · simp [hb]
  | succ k ih =>
    cases bs with
    | nil => rfl
    | cons b rest =>
      unfold decodeVarintLoop decodeVarintAux
      by_cases hb : b < 0x80#8
      · simp [hb, and_0x7f_of_lt_0x80 hb]
      · simp only [hb, ↓reduceIte, ih]
        cases hdec : decodeVarintAux k rest with
        | none => rfl
        | some p =>
          rcases p with ⟨hi, rest'⟩
          simp only [Option.map_some, Option.some.injEq, Prod.mk.injEq, and_true]
          rw [BitVec.shiftLeft_or_distrib, ← BitVec.shiftLeft_add, Nat.add_comm 7 shift,
              BitVec.or_assoc]

theorem decodeVarint_eq_aux (bs : List (BitVec 8)) :
    decodeVarint bs = decodeVarintAux 9 bs := by
  rw [decodeVarint, decodeVarintLoop_eq_aux]
  cases decodeVarintAux 9 bs with
  | none => rfl
  | some p => simp

@[simp] theorem decodeVarint_nil : decodeVarint [] = none := rfl

/-- Fast-path 1-byte characterization (`b.toNat < 128`): a leading byte with MSB clear decodes
    immediately in 1 byte to `(b.setWidth 64, rest)`. -/
theorem decodeVarint_cons_of_lt_128 {b : BitVec 8} (hb : b.toNat < 128) (rest : List (BitVec 8)) :
    decodeVarint (b :: rest) = some (b.setWidth 64, rest) := by
  have hb80 : b < 0x80#8 := by simpa [BitVec.lt_def] using hb
  rw [decodeVarint_eq_aux]
  unfold decodeVarintAux
  simp [hb80]

theorem decodeVarint_cons_of_lt_0x80 {b : BitVec 8} (hb : b < 0x80#8) (rest : List (BitVec 8)) :
    decodeVarint (b :: rest) = some (b.setWidth 64, rest) :=
  decodeVarint_cons_of_lt_128 (by simpa [BitVec.lt_def] using hb) rest

theorem encodeVarint_of_lt_0x80 {v : BitVec 64} (hv : v < 0x80#64) :
    encodeVarint v = [v.setWidth 8] := by
  unfold encodeVarint encodeVarintAux
  simp [hv]

private theorem encodeVarintAux_fuel_irrel (k : Nat) (v : BitVec 64)
    (hv : v.toNat < 2 ^ (7 * (k + 1))) :
    encodeVarintAux k v = encodeVarintAux (k + 1) v := by
  induction k generalizing v with
  | zero =>
    have hv80 : v < 0x80#64 := by
      have : v.toNat < 128 := by simpa using hv
      simpa [BitVec.lt_def] using this
    unfold encodeVarintAux
    simp [hv80]
  | succ k ih =>
    unfold encodeVarintAux
    by_cases hv80 : v < 0x80#64
    · simp [hv80]
    · simp only [hv80, ↓reduceIte, List.cons.injEq, true_and]
      apply ih
      rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
      have hpow : 2 ^ (7 * (k + 1 + 1)) = 2 ^ (7 * (k + 1)) * 128 := by
        rw [show 7 * (k + 1 + 1) = 7 * (k + 1) + 7 by omega, Nat.pow_add]
      rw [hpow] at hv
      change v.toNat / 128 < 2 ^ (7 * (k + 1))
      omega

/-- Fuel-free one-step unfolding equation for `encodeVarint`. -/
theorem encodeVarint_unfold (v : BitVec 64) :
    encodeVarint v =
      if v < 0x80#64 then
        [v.setWidth 8]
      else
        ((v.setWidth 8 &&& 0x7f#8) ||| 0x80#8) :: encodeVarint (v >>> 7) := by
  rw [encodeVarint, show (9 : Nat) = 8 + 1 from rfl, encodeVarintAux]
  by_cases hv80 : v < 0x80#64
  · simp [hv80]
  · simp only [hv80, ↓reduceIte, List.cons.injEq, true_and]
    rw [encodeVarint]
    apply encodeVarintAux_fuel_irrel 8 (v >>> 7)
    rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
    have hvlt := v.isLt
    change v.toNat / 128 < 2 ^ 63
    omega

private theorem encodeVarintAux_length_bounds (k : Nat) (v : BitVec 64) :
    1 ≤ (encodeVarintAux k v).length ∧ (encodeVarintAux k v).length ≤ k + 1 := by
  induction k generalizing v with
  | zero => simp [encodeVarintAux]
  | succ k ih =>
    unfold encodeVarintAux
    by_cases hv : v < 0x80#64
    · simp [hv]
    · have ⟨h1, h2⟩ := ih (v >>> 7)
      simp only [hv, ↓reduceIte, List.length_cons]
      omega

theorem encodeVarint_length_pos (v : BitVec 64) :
    1 ≤ (encodeVarint v).length :=
  (encodeVarintAux_length_bounds 9 v).1

theorem encodeVarint_length_le_10 (v : BitVec 64) :
    (encodeVarint v).length ≤ 10 :=
  (encodeVarintAux_length_bounds 9 v).2

theorem encodeVarint_length_bounds (v : BitVec 64) :
    1 ≤ (encodeVarint v).length ∧ (encodeVarint v).length ≤ 10 :=
  encodeVarintAux_length_bounds 9 v

@[simp] theorem encodeVarint_ne_nil (v : BitVec 64) :
    encodeVarint v ≠ [] := by
  have h := encodeVarint_length_pos v
  intro hnil
  simp [hnil] at h

/-! ## Canonical Round-Trip & Prefix-Freeness -/

private theorem decodeVarintAux_encodeVarintAux_append (k : Nat) (v : BitVec 64)
    (rest : List (BitVec 8)) (hv : v.toNat < 2 ^ (7 * k + 1)) :
    decodeVarintAux k (encodeVarintAux k v ++ rest) = some (v, rest) := by
  induction k generalizing v with
  | zero =>
    have hv2 : v.toNat < 2 := by simpa using hv
    have hb2 : v.setWidth 8 < 0x02#8 := by
      rw [BitVec.lt_def, BitVec.toNat_setWidth]
      change v.toNat % 256 < 2
      omega
    have hext : (v.setWidth 8).setWidth 64 = v := by
      apply BitVec.eq_of_toNat_eq
      rw [BitVec.toNat_setWidth, BitVec.toNat_setWidth]
      omega
    simp [encodeVarintAux, decodeVarintAux, hb2, hext]
  | succ k ih =>
    unfold encodeVarintAux
    by_cases hv80 : v < 0x80#64
    · have hv128 : v.toNat < 128 := by simpa [BitVec.lt_def] using hv80
      have hb80 : v.setWidth 8 < 0x80#8 := by
        rw [BitVec.lt_def, BitVec.toNat_setWidth]
        change v.toNat % 256 < 128
        omega
      have hext : (v.setWidth 8).setWidth 64 = v := by
        apply BitVec.eq_of_toNat_eq
        rw [BitVec.toNat_setWidth, BitVec.toNat_setWidth]
        omega
      simp [hv80, decodeVarintAux, hb80, hext]
    · simp only [hv80, ↓reduceIte, List.cons_append]
      let b : BitVec 8 := (v.setWidth 8 &&& 0x7f#8) ||| 0x80#8
      have hb_not_lt : ¬ (b < 0x80#8) := by
        rw [BitVec.lt_def]
        have hc := toNat_cont_byte (v.setWidth 8)
        have h7f : (v.setWidth 8 &&& 0x7f#8) &&& 0x7f#8 = v.setWidth 8 &&& 0x7f#8 := by
          rw [BitVec.and_assoc]; rfl
        have hb_tonat : b.toNat = (v.setWidth 8).toNat % 128 + 128 := by
          simpa [b, h7f] using hc
        change ¬ (b.toNat < 128)
        omega
      have hv_shr : (v >>> 7).toNat < 2 ^ (7 * k + 1) := by
        rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
        have hpow : 2 ^ (7 * (k + 1) + 1) = 2 ^ (7 * k + 1) * 128 := by
          rw [show 7 * (k + 1) + 1 = (7 * k + 1) + 7 by omega, Nat.pow_add]
        rw [hpow] at hv
        change v.toNat / 128 < 2 ^ (7 * k + 1)
        omega
      unfold decodeVarintAux
      simp only [show ((v.setWidth 8 &&& 0x7f#8) ||| 0x80#8) = b from rfl, hb_not_lt, ↓reduceIte,
        ih (v >>> 7) hv_shr, Option.some.injEq, Prod.mk.injEq, and_true]
      apply BitVec.eq_of_toNat_eq
      have hb7f : (b &&& 0x7f#8).toNat = v.toNat % 128 := by
        rw [toNat_and_0x7f]
        have hc := toNat_cont_byte (v.setWidth 8)
        have h7f : (v.setWidth 8 &&& 0x7f#8) &&& 0x7f#8 = v.setWidth 8 &&& 0x7f#8 := by
          rw [BitVec.and_assoc]; rfl
        have hb_tonat : b.toNat = (v.setWidth 8).toNat % 128 + 128 := by
          simpa [b, h7f] using hc
        rw [hb_tonat, BitVec.toNat_setWidth]
        omega
      have hlo : ((b &&& 0x7f#8).setWidth 64).toNat < 2 ^ 7 := by
        rw [BitVec.toNat_setWidth, hb7f]
        omega
      have hvlt := v.isLt
      have hsum : ((b &&& 0x7f#8).setWidth 64).toNat + (v >>> 7).toNat * 2 ^ 7 < 2 ^ 64 := by
        rw [BitVec.toNat_setWidth, hb7f, BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
        change (v.toNat % 128) % 2 ^ 64 + (v.toNat / 128) * 128 < 2 ^ 64
        omega
      rw [toNat_or_shiftLeft_of_lt hlo hsum, BitVec.toNat_setWidth, hb7f,
          BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
      change (v.toNat % 128) % 2 ^ 64 + (v.toNat / 128) * 128 = v.toNat
      omega

/-- Canonical round-trip with arbitrary trailing bytes: `decodeVarint` recovers `(v, rest)` from
    `encodeVarint v ++ rest`. -/
@[simp] theorem decodeVarint_encodeVarint_append (v : BitVec 64) (rest : List (BitVec 8)) :
    decodeVarint (encodeVarint v ++ rest) = some (v, rest) := by
  rw [decodeVarint_eq_aux, encodeVarint]
  exact decodeVarintAux_encodeVarintAux_append 9 v rest v.isLt

@[simp] theorem decodeVarint_encodeVarint (v : BitVec 64) :
    decodeVarint (encodeVarint v) = some (v, []) := by
  simpa using decodeVarint_encodeVarint_append v []

/-- Prefix-freeness (self-delimiting property) of canonical `encodeVarint`. -/
theorem encodeVarint_prefix_injective {v₁ v₂ : BitVec 64} {r₁ r₂ : List (BitVec 8)}
    (h : encodeVarint v₁ ++ r₁ = encodeVarint v₂ ++ r₂) :
    v₁ = v₂ ∧ r₁ = r₂ := by
  have hdec := congrArg decodeVarint h
  rw [decodeVarint_encodeVarint_append, decodeVarint_encodeVarint_append] at hdec
  injection hdec with hp
  exact Prod.mk.inj hp

theorem encodeVarint_injective {v₁ v₂ : BitVec 64}
    (h : encodeVarint v₁ = encodeVarint v₂) :
    v₁ = v₂ :=
  (encodeVarint_prefix_injective (r₁ := []) (r₂ := []) (by simpa using h)).1

/-! ## Decreasing Length & Consumed-Prefix Decomposition -/

private theorem decodeVarintAux_consumed {k : Nat} {bs rest : List (BitVec 8)} {v : BitVec 64}
    (hk : k ≤ 9) (h : decodeVarintAux k bs = some (v, rest)) :
    ∃ consumed,
      bs = consumed ++ rest ∧
      1 ≤ consumed.length ∧
      consumed.length ≤ k + 1 ∧
      v.toNat < 2 ^ (7 * k + 1) ∧
      ∀ rest', decodeVarintAux k (consumed ++ rest') = some (v, rest') := by
  induction k generalizing bs v with
  | zero =>
    cases bs with
    | nil => simp [decodeVarintAux] at h
    | cons b tail =>
      unfold decodeVarintAux at h
      by_cases hb : b < 0x02#8
      · simp only [hb, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
        rcases h with ⟨ rfl, rfl ⟩
        refine ⟨[b], rfl, by simp, by simp, ?_, ?_⟩
        · have hb2 : b.toNat < 2 := by simpa [BitVec.lt_def] using hb
          rw [BitVec.toNat_setWidth]
          omega
        · intro rest'
          simp [decodeVarintAux, hb]
      · simp [hb] at h
  | succ k ih =>
    cases bs with
    | nil => simp [decodeVarintAux] at h
    | cons b tail =>
      unfold decodeVarintAux at h
      by_cases hb : b < 0x80#8
      · simp only [hb, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
        rcases h with ⟨ rfl, rfl ⟩
        refine ⟨[b], rfl, by simp, by simp, ?_, ?_⟩
        · have hb128 : b.toNat < 128 := by simpa [BitVec.lt_def] using hb
          have hpow : 128 ≤ 2 ^ (7 * (k + 1) + 1) := by
            change 2 ^ 7 ≤ 2 ^ (7 * (k + 1) + 1)
            exact Nat.pow_le_pow_right (by decide) (by omega)
          have hmod : (b.setWidth 64).toNat = b.toNat := by
            rw [BitVec.toNat_setWidth]
            change b.toNat % 2 ^ 64 = b.toNat
            omega
          rw [hmod]
          exact Nat.lt_of_lt_of_le hb128 hpow
        · intro rest'
          simp [decodeVarintAux, hb]
      · simp only [hb, ↓reduceIte] at h
        cases hsub : decodeVarintAux k tail with
        | none => simp [hsub] at h
        | some p =>
          rcases p with ⟨hi, rest'⟩
          simp only [hsub, Option.some.injEq, Prod.mk.injEq] at h
          rcases h with ⟨ rfl, rfl ⟩
          obtain ⟨c, htail, hc1, hc2, hhi_lt, hreplay⟩ := ih (by omega) hsub
          refine ⟨b :: c, by simp [htail], by simp, by simp; omega, ?_, ?_⟩
          · have hlo : ((b &&& 0x7f#8).setWidth 64).toNat < 2 ^ 7 := by
              rw [BitVec.toNat_setWidth, toNat_and_0x7f]
              omega
            have hpow_hi : 2 ^ (7 * (k + 1) + 1) = 2 ^ (7 * k + 1) * 128 := by
              rw [show 7 * (k + 1) + 1 = (7 * k + 1) + 7 by omega, Nat.pow_add]
            have hle64 : 2 ^ (7 * (k + 1) + 1) ≤ 2 ^ 64 :=
              Nat.pow_le_pow_right (by omega) (by omega)
            have hsum : ((b &&& 0x7f#8).setWidth 64).toNat + hi.toNat * 2 ^ 7 < 2 ^ (7 * (k + 1) + 1) := by
              change ((b &&& 0x7f#8).setWidth 64).toNat + hi.toNat * 128 < 2 ^ (7 * (k + 1) + 1)
              omega
            rw [toNat_or_shiftLeft_of_lt hlo (Nat.lt_of_lt_of_le hsum hle64)]
            exact hsum
          · intro rest₂
            simp [decodeVarintAux, hb, hreplay rest₂]

/-- Prefix decomposition of a successful `decodeVarint` call: `bs` splits into `consumed ++ rest`
    with `1 ≤ consumed.length ≤ 10`, and `consumed` decodes to `v` independently of any suffix. -/
theorem decodeVarint_eq_some_consumed {bs rest : List (BitVec 8)} {v : BitVec 64}
    (h : decodeVarint bs = some (v, rest)) :
    ∃ consumed,
      bs = consumed ++ rest ∧
      1 ≤ consumed.length ∧
      consumed.length ≤ 10 ∧
      ∀ rest', decodeVarint (consumed ++ rest') = some (v, rest') := by
  rw [decodeVarint_eq_aux] at h
  obtain ⟨c, hbs, h1, h2, _, hrep⟩ := decodeVarintAux_consumed (by omega) h
  refine ⟨c, hbs, h1, h2, fun rest' => ?_⟩
  rw [decodeVarint_eq_aux]
  exact hrep rest'

/-- Prefix decomposition of `decodeVarint` (`1 ≤ consumed.length ≤ 10`). -/
theorem decodeVarint_prefix {bs rest : List (BitVec 8)} {v : BitVec 64}
    (h : decodeVarint bs = some (v, rest)) :
    ∃ consumed, bs = consumed ++ rest ∧ 1 ≤ consumed.length ∧ consumed.length ≤ 10 := by
  obtain ⟨c, hbs, h1, h2, _⟩ := decodeVarint_eq_some_consumed h
  exact ⟨c, hbs, h1, h2⟩

/-- Decreasing-length and 10-byte bound for `decodeVarint`. -/
theorem decodeVarint_length_bounds {bs rest : List (BitVec 8)} {v : BitVec 64}
    (h : decodeVarint bs = some (v, rest)) :
    rest.length < bs.length ∧ bs.length - rest.length ≤ 10 := by
  obtain ⟨c, rfl, h1, h2⟩ := decodeVarint_prefix h
  simp only [List.length_append]
  omega

theorem decodeVarint_length_lt {bs rest : List (BitVec 8)} {v : BitVec 64}
    (h : decodeVarint bs = some (v, rest)) :
    rest.length < bs.length :=
  (decodeVarint_length_bounds h).1

/-! ## Canonicality Predicate (`IsCanonicalVarint`) vs. Overlong Encodings -/

/-- `consumed` is the canonical minimal-length LEB128 encoding of `v`: `decodeVarint` decodes
    `consumed` completely to `v` and either `consumed` is 1 byte long or its terminating byte is
    non-zero (ruling out trailing zero-value continuation groups). -/
def IsCanonicalVarint (consumed : List (BitVec 8)) (v : BitVec 64) : Prop :=
  decodeVarint consumed = some (v, []) ∧
    (consumed.length = 1 ∨ consumed.getLast? ≠ some 0#8)

private theorem encodeVarintAux_last_nonzero (k : Nat) (v : BitVec 64)
    (hv : v.toNat < 2 ^ (7 * k + 1)) :
    (encodeVarintAux k v).length = 1 ∨ (encodeVarintAux k v).getLast? ≠ some 0#8 := by
  induction k generalizing v with
  | zero =>
    left; rfl
  | succ k ih =>
    unfold encodeVarintAux
    by_cases hv80 : v < 0x80#64
    · left; simp [hv80]
    · right
      simp only [hv80, ↓reduceIte]
      have hv128 : 128 ≤ v.toNat := by
        have : ¬ v.toNat < 128 := by simpa [BitVec.lt_def] using hv80
        omega
      have hv_shr_pos : 0 < (v >>> 7).toNat := by
        rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
        change 0 < v.toNat / 128
        omega
      have hv_shr_lt : (v >>> 7).toNat < 2 ^ (7 * k + 1) := by
        rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
        have hpow : 2 ^ (7 * (k + 1) + 1) = 2 ^ (7 * k + 1) * 128 := by
          rw [show 7 * (k + 1) + 1 = (7 * k + 1) + 7 by omega, Nat.pow_add]
        rw [hpow] at hv
        change v.toNat / 128 < 2 ^ (7 * k + 1)
        omega
      rcases htail : encodeVarintAux k (v >>> 7) with _ | ⟨c0, cs⟩
      · have hpos := (encodeVarintAux_length_bounds k (v >>> 7)).1
        simp [htail] at hpos
      · rw [List.getLast?_cons_cons]
        rcases ih (v >>> 7) hv_shr_lt with hlen1 | hlast
        · rw [htail] at hlen1
          have hcs : cs = [] := by
            cases cs with
            | nil => rfl
            | cons _ _ => simp at hlen1
          subst hcs
          simp only [List.getLast?_singleton, ne_eq, Option.some.injEq]
          -- Single byte `encodeVarintAux k (v >>> 7) = [c0]` has `c0 = (v >>> 7).setWidth 8`
          have hc0 : c0 = (v >>> 7).setWidth 8 := by
            cases k with
            | zero =>
              simp [encodeVarintAux] at htail
              exact htail.symm
            | succ k' =>
              unfold encodeVarintAux at htail
              by_cases hlt : (v >>> 7) < 0x80#64
              · simp [hlt] at htail
                exact htail.symm
              · simp only [hlt, ↓reduceIte, List.cons.injEq] at htail
                have hpos' := (encodeVarintAux_length_bounds k' ((v >>> 7) >>> 7)).1
                rw [htail.2] at hpos'
                simp at hpos'
          have hlt256 : (v >>> 7).toNat < 256 := by
            cases k with
            | zero =>
              have : (v >>> 7).toNat < 2 := by simpa using hv_shr_lt
              omega
            | succ k' =>
              unfold encodeVarintAux at htail
              by_cases hlt : (v >>> 7) < 0x80#64
              · have : (v >>> 7).toNat < 128 := by simpa [BitVec.lt_def] using hlt
                omega
              · simp only [hlt, ↓reduceIte, List.cons.injEq] at htail
                have hpos' := (encodeVarintAux_length_bounds k' ((v >>> 7) >>> 7)).1
                rw [htail.2] at hpos'
                simp at hpos'
          intro hzero
          have htonat := congrArg BitVec.toNat (hc0.symm.trans hzero)
          rw [BitVec.toNat_setWidth] at htonat
          change (v >>> 7).toNat % 256 = 0 at htonat
          omega
        · rwa [htail] at hlast

theorem isCanonicalVarint_encodeVarint (v : BitVec 64) :
    IsCanonicalVarint (encodeVarint v) v :=
  ⟨decodeVarint_encodeVarint v, encodeVarintAux_last_nonzero 9 v v.isLt⟩

private theorem decodeVarintAux_canonical_of_last {k : Nat} {consumed rest : List (BitVec 8)}
    {v : BitVec 64} (hk : k ≤ 9)
    (h : decodeVarintAux k (consumed ++ rest) = some (v, rest))
    (hcanon : consumed.length = 1 ∨ consumed.getLast? ≠ some 0#8) :
    consumed = encodeVarintAux k v := by
  induction k generalizing consumed v with
  | zero =>
    obtain ⟨c, heq, hc1, _, _, _⟩ := decodeVarintAux_consumed hk h
    have hc_eq : consumed = c := List.append_cancel_right heq
    subst hc_eq
    cases consumed with
    | nil => simp at hc1
    | cons b cs =>
      simp only [List.cons_append, decodeVarintAux] at h
      by_cases hb : b < 0x02#8
      · simp only [hb, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
        rcases h with ⟨ rfl, hrest ⟩
        have hcs : cs = [] :=
          List.append_cancel_right (as := cs) (bs := rest) (cs := []) (by simpa using hrest)
        subst hcs
        have hb2 : b.toNat < 2 := by simpa [BitVec.lt_def] using hb
        have hset : (b.setWidth 64).setWidth 8 = b := by
          apply BitVec.eq_of_toNat_eq
          rw [BitVec.toNat_setWidth, BitVec.toNat_setWidth]
          omega
        simp [encodeVarintAux, hset]
      · simp [hb] at h
  | succ k ih =>
    obtain ⟨c, heq, hc1, _, _, _⟩ := decodeVarintAux_consumed hk h
    have hc_eq : consumed = c := List.append_cancel_right heq
    subst hc_eq
    cases consumed with
    | nil => simp at hc1
    | cons b cs =>
      simp only [List.cons_append] at h
      unfold decodeVarintAux at h
      by_cases hb : b < 0x80#8
      · simp only [hb, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
        rcases h with ⟨ rfl, hrest ⟩
        have hcs : cs = [] :=
          List.append_cancel_right (as := cs) (bs := rest) (cs := []) (by simpa using hrest)
        subst hcs
        have hb128 : b.toNat < 128 := by simpa [BitVec.lt_def] using hb
        have hv80 : b.setWidth 64 < 0x80#64 := by
          rw [BitVec.lt_def, BitVec.toNat_setWidth]
          change b.toNat % 2 ^ 64 < 128
          omega
        have hset : (b.setWidth 64).setWidth 8 = b := by
          apply BitVec.eq_of_toNat_eq
          rw [BitVec.toNat_setWidth, BitVec.toNat_setWidth]
          omega
        simp [encodeVarintAux, hv80, hset]
      · simp only [hb, ↓reduceIte] at h
        cases hsub : decodeVarintAux k (cs ++ rest) with
        | none => simp [hsub] at h
        | some p =>
          rcases p with ⟨hi, rest'⟩
          simp only [hsub, Option.some.injEq, Prod.mk.injEq] at h
          rcases h with ⟨ rfl, rfl ⟩
          obtain ⟨c', hc'_eq, hc'1, _, hhi_lt, _⟩ := decodeVarintAux_consumed (by omega) hsub
          have hcs_eq : cs = c' := List.append_cancel_right hc'_eq
          subst hcs_eq
          have hlen_gt1 : (b :: cs).length ≠ 1 := by
            rw [List.length_cons]; omega
          have hlast_ne : (b :: cs).getLast? ≠ some 0#8 := by
            rcases hcanon with h1 | h2
            · exact absurd h1 hlen_gt1
            · exact h2
          have hcs_ne : cs ≠ [] := by
            intro hnil; simp [hnil] at hc'1
          have hcs_last_ne : cs.getLast? ≠ some 0#8 := by
            rcases cs with _ | ⟨c0, cs'⟩
            · exact absurd rfl hcs_ne
            · rwa [List.getLast?_cons_cons] at hlast_ne
          have hcs_enc : cs = encodeVarintAux k hi :=
            ih (by omega) hsub (Or.inr hcs_last_ne)
          have hhi_nonzero : hi ≠ 0#64 := by
            intro hhi0
            subst hhi0
            have henc0 : encodeVarintAux k 0#64 = [0#8] := by
              cases k <;> simp [encodeVarintAux]
            rw [hcs_enc, henc0] at hcs_last_ne
            exact hcs_last_ne rfl
          have hlo : ((b &&& 0x7f#8).setWidth 64).toNat < 2 ^ 7 := by
            rw [BitVec.toNat_setWidth, toNat_and_0x7f]; omega
          have hv_tonat :
              (((b &&& 0x7f#8).setWidth 64 ||| (hi <<< 7))).toNat =
                b.toNat % 128 + hi.toNat * 128 := by
            have hpow_hi : 2 ^ (7 * (k + 1) + 1) = 2 ^ (7 * k + 1) * 128 := by
              rw [show 7 * (k + 1) + 1 = (7 * k + 1) + 7 by omega, Nat.pow_add]
            have hle64 : 2 ^ (7 * (k + 1) + 1) ≤ 2 ^ 64 :=
              Nat.pow_le_pow_right (by omega) (by omega)
            have hsum : ((b &&& 0x7f#8).setWidth 64).toNat + hi.toNat * 2 ^ 7 < 2 ^ 64 := by
              rw [BitVec.toNat_setWidth, toNat_and_0x7f]
              change (b.toNat % 128) % 2 ^ 64 + hi.toNat * 128 < 2 ^ 64
              omega
            rw [toNat_or_shiftLeft_of_lt hlo hsum, BitVec.toNat_setWidth, toNat_and_0x7f]
            change (b.toNat % 128) % 2 ^ 64 + hi.toNat * 128 = b.toNat % 128 + hi.toNat * 128
            omega
          have hhi_pos : 0 < hi.toNat := by
            cases Nat.eq_zero_or_pos hi.toNat with
            | inl h0 =>
              exfalso
              apply hhi_nonzero
              apply BitVec.eq_of_toNat_eq
              simpa using h0
            | inr hpos => exact hpos
          let v := (b &&& 0x7f#8).setWidth 64 ||| (hi <<< 7)
          have hv_not_lt : ¬ (v < 0x80#64) := by
            rw [BitVec.lt_def]
            change ¬ (v.toNat < 128)
            rw [hv_tonat]
            omega
          have hv_shr : v >>> 7 = hi := by
            apply BitVec.eq_of_toNat_eq
            rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
            change v.toNat / 128 = hi.toNat
            rw [hv_tonat]
            omega
          have hb_rec : ((v.setWidth 8 &&& 0x7f#8) ||| 0x80#8) = b := by
            apply BitVec.eq_of_toNat_eq
            rw [toNat_cont_byte, BitVec.toNat_setWidth]
            change ((v.toNat % 256) % 128) + 128 = b.toNat
            rw [hv_tonat]
            have hb_ge : 128 ≤ b.toNat := by
              have : ¬ b.toNat < 128 := by simpa [BitVec.lt_def] using hb
              omega
            have hb_lt := b.isLt
            omega
          rw [show (b &&& 0x7f#8).setWidth 64 ||| (hi <<< 7) = v from rfl]
          unfold encodeVarintAux
          simp [hv_not_lt, hv_shr, hb_rec, hcs_enc]

private theorem decodeVarintAux_canonical_iff {k : Nat} {consumed rest : List (BitVec 8)}
    {v : BitVec 64} (hk : k ≤ 9)
    (h : decodeVarintAux k (consumed ++ rest) = some (v, rest)) :
    consumed = encodeVarintAux k v ↔
      (consumed.length = 1 ∨ consumed.getLast? ≠ some 0#8) := by
  constructor
  · rintro rfl
    obtain ⟨_, _, _, _, hv_lt, _⟩ := decodeVarintAux_consumed hk h
    exact encodeVarintAux_last_nonzero k v hv_lt
  · exact decodeVarintAux_canonical_of_last hk h

/-- Exact canonicality characterization under `decodeVarint (consumed ++ rest) = some (v, rest)`:
    `consumed = encodeVarint v` iff either `consumed` is 1 byte long or its last byte is non-zero. -/
theorem decodeVarint_canonical_iff {consumed rest : List (BitVec 8)} {v : BitVec 64}
    (h : decodeVarint (consumed ++ rest) = some (v, rest)) :
    consumed = encodeVarint v ↔
      (consumed.length = 1 ∨ consumed.getLast? ≠ some 0#8) := by
  rw [decodeVarint_eq_aux] at h
  exact decodeVarintAux_canonical_iff (by omega) h

/-- Equivalence between `IsCanonicalVarint consumed v` and `consumed = encodeVarint v`. -/
theorem isCanonicalVarint_iff_eq_encodeVarint (consumed : List (BitVec 8)) (v : BitVec 64) :
    IsCanonicalVarint consumed v ↔ consumed = encodeVarint v := by
  constructor
  · rintro ⟨hdec, hcanon⟩
    have hdec' : decodeVarint (consumed ++ []) = some (v, []) := by simpa using hdec
    exact (decodeVarint_canonical_iff hdec').2 hcanon
  · rintro rfl
    exact isCanonicalVarint_encodeVarint v

/-- Overlong varint encodings (`1 < consumed.length` with trailing byte `0#8`) are never equal to
    the canonical `encodeVarint v`. -/
theorem decodeVarint_overlong_ne_encodeVarint {consumed rest : List (BitVec 8)} {v : BitVec 64}
    (h : decodeVarint (consumed ++ rest) = some (v, rest))
    (hlen : 1 < consumed.length) (hlast : consumed.getLast? = some 0#8) :
    consumed ≠ encodeVarint v := by
  rw [ne_eq, decodeVarint_canonical_iff h]
  rintro (h1 | hne)
  · omega
  · exact hne hlast

/-! ## Field Key / Tag & Length-Delimited Combinators -/

/-- Minimum valid Protocol Buffers field tag (`1`). -/
def minTag : UInt32 := 1

/-- Maximum valid Protocol Buffers field tag (`2 ^ 29 - 1 = 536,870,911`). -/
def maxTag : UInt32 := 0x1fffffff

/-- Valid Protocol Buffers field tag range (`1 ≤ tag.toNat < 2 ^ 29`). -/
def ValidTag (tag : UInt32) : Prop :=
  1 ≤ tag.toNat ∧ tag.toNat < 2 ^ 29

/-- Encode a Protocol Buffers field key `(tag << 3) | wire_type` as a canonical varint. -/
def encodeKey (tag : UInt32) (wt : WireType) : List (BitVec 8) :=
  encodeVarint ((tag.toBitVec.setWidth 64 <<< 3) ||| wt.toCode.setWidth 64)

/-- Decode a Protocol Buffers field key `(tag, wire_type)` from `bs`, enforcing:
    1. Key varint fits in `u32` (`val >>> 32 == 0#64`),
    2. Field number `tag = (val.setWidth 32 >>> 3)` is non-zero (`tag ≠ 0`), and
    3. Low 3 bits of `val` form a valid `WireType` (`0..5`). -/
def decodeKey (bs : List (BitVec 8)) : Option (UInt32 × WireType × List (BitVec 8)) :=
  match decodeVarint bs with
  | none => none
  | some (val, rest) =>
      if val >>> 32 == 0#64 then
        let tag : UInt32 := UInt32.ofBitVec (val.setWidth 32 >>> 3)
        if tag == 0 then
          none
        else
          match WireType.ofLow3? (val.setWidth 8) with
          | none => none
          | some wt => some (tag, wt, rest)
      else
        none

@[simp] theorem decodeKey_nil : decodeKey [] = none := rfl

/-- Round-trip of `encodeKey` and `decodeKey` for any valid field tag (`1 ≤ tag < 2 ^ 29`). -/
theorem decodeKey_encodeKey_append {tag : UInt32} (wt : WireType) (rest : List (BitVec 8))
    (hmin : 1 ≤ tag.toNat) (hmax : tag.toNat < 2 ^ 29) :
    decodeKey (encodeKey tag wt ++ rest) = some (tag, wt, rest) := by
  unfold decodeKey encodeKey
  rw [decodeVarint_encodeVarint_append]
  let val : BitVec 64 := (tag.toBitVec.setWidth 64 <<< 3) ||| wt.toCode.setWidth 64
  have hwt_lt : wt.toCode.toNat < 6 := wt.toCode_toNat_lt_6
  have hval_tonat : val.toNat = wt.toCode.toNat + tag.toNat * 8 := by
    have hcomm : val = wt.toCode.setWidth 64 ||| (tag.toBitVec.setWidth 64 <<< 3) :=
      BitVec.or_comm _ _
    rw [hcomm]
    have hlo : (wt.toCode.setWidth 64).toNat < 2 ^ 3 := by
      rw [BitVec.toNat_setWidth]; omega
    have hsum : (wt.toCode.setWidth 64).toNat + (tag.toBitVec.setWidth 64).toNat * 2 ^ 3 < 2 ^ 64 := by
      rw [BitVec.toNat_setWidth, BitVec.toNat_setWidth, UInt32.toNat_toBitVec]
      omega
    rw [toNat_or_shiftLeft_of_lt hlo hsum, BitVec.toNat_setWidth, BitVec.toNat_setWidth,
        UInt32.toNat_toBitVec]
    omega
  have hval_lt32 : val.toNat < 2 ^ 32 := by omega
  have hhi0 : (val >>> 32 == 0#64) = true := by
    rw [beq_iff_eq]
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
    change val.toNat / 2 ^ 32 = 0
    omega
  have htag_rec : UInt32.ofBitVec (val.setWidth 32 >>> 3) = tag := by
    rw [← UInt32.ofBitVec_toBitVec tag]
    congr 1
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow, BitVec.toNat_setWidth,
        UInt32.toNat_toBitVec]
    change (val.toNat % 2 ^ 32) / 8 = tag.toNat
    omega
  have htag_ne0 : (tag == 0) = false := by
    rw [beq_eq_false_iff_ne]
    intro h0
    have : tag.toNat = 0 := by simpa using congrArg UInt32.toNat h0
    omega
  have hwt_rec : WireType.ofLow3? (val.setWidth 8) = some wt := by
    rw [WireType.ofLow3?_eq_some_iff]
    apply BitVec.eq_of_toNat_eq
    rw [toNat_and_0x07, BitVec.toNat_setWidth]
    change (val.toNat % 256) % 8 = wt.toCode.toNat
    omega
  dsimp only [show ((tag.toBitVec.setWidth 64 <<< 3) ||| wt.toCode.setWidth 64) = val from rfl]
  rw [hhi0, htag_rec, htag_ne0, hwt_rec]
  rfl

theorem decodeKey_encodeKey {tag : UInt32} (wt : WireType)
    (hmin : 1 ≤ tag.toNat) (hmax : tag.toNat < 2 ^ 29) :
    decodeKey (encodeKey tag wt) = some (tag, wt, []) := by
  simpa using decodeKey_encodeKey_append wt [] hmin hmax

theorem encodeKey_prefix_injective {tag₁ tag₂ : UInt32} {wt₁ wt₂ : WireType}
    {r₁ r₂ : List (BitVec 8)}
    (hmin₁ : 1 ≤ tag₁.toNat) (hmax₁ : tag₁.toNat < 2 ^ 29)
    (hmin₂ : 1 ≤ tag₂.toNat) (hmax₂ : tag₂.toNat < 2 ^ 29)
    (h : encodeKey tag₁ wt₁ ++ r₁ = encodeKey tag₂ wt₂ ++ r₂) :
    tag₁ = tag₂ ∧ wt₁ = wt₂ ∧ r₁ = r₂ := by
  have hdec := congrArg decodeKey h
  rw [decodeKey_encodeKey_append wt₁ r₁ hmin₁ hmax₁,
      decodeKey_encodeKey_append wt₂ r₂ hmin₂ hmax₂] at hdec
  injection hdec with hp
  rcases Prod.mk.inj hp with ⟨rfl, hp2⟩
  rcases Prod.mk.inj hp2 with ⟨rfl, rfl⟩
  exact ⟨rfl, rfl, rfl⟩

theorem decodeKey_length_bounds {bs rest : List (BitVec 8)} {tag : UInt32} {wt : WireType}
    (h : decodeKey bs = some (tag, wt, rest)) :
    rest.length < bs.length ∧ bs.length - rest.length ≤ 10 := by
  unfold decodeKey at h
  cases hdec : decodeVarint bs with
  | none => rw [hdec] at h; cases h
  | some p =>
    rcases p with ⟨val, rest'⟩
    rw [hdec] at h
    dsimp only at h
    split at h
    · split at h
      · cases h
      · cases hwt : WireType.ofLow3? (val.setWidth 8) with
        | none => rw [hwt] at h; cases h
        | some wt' =>
          rw [hwt] at h
          injection h with hp
          rcases Prod.mk.inj hp with ⟨_, hp2⟩
          rcases Prod.mk.inj hp2 with ⟨_, rfl⟩
          exact decodeVarint_length_bounds hdec
    · cases h

theorem decodeKey_length_lt {bs rest : List (BitVec 8)} {tag : UInt32} {wt : WireType}
    (h : decodeKey bs = some (tag, wt, rest)) :
    rest.length < bs.length :=
  (decodeKey_length_bounds h).1

theorem decodeKey_validTag {bs rest : List (BitVec 8)} {tag : UInt32} {wt : WireType}
    (h : decodeKey bs = some (tag, wt, rest)) :
    ValidTag tag := by
  unfold decodeKey at h
  cases hdec : decodeVarint bs with
  | none => rw [hdec] at h; cases h
  | some p =>
    rcases p with ⟨val, rest'⟩
    rw [hdec] at h
    dsimp only at h
    split at h
    · rename_i hhi
      split at h
      · cases h
      · rename_i htag0
        cases hwt : WireType.ofLow3? (val.setWidth 8) with
        | none => rw [hwt] at h; cases h
        | some wt' =>
          rw [hwt] at h
          injection h with hp
          rcases Prod.mk.inj hp with ⟨rfl, _⟩
          let t : UInt32 := UInt32.ofBitVec (val.setWidth 32 >>> 3)
          have hne0 : t ≠ 0 := by
            intro h0
            apply htag0
            exact beq_iff_eq.mpr h0
          have hpos : 1 ≤ t.toNat := by
            cases Nat.eq_zero_or_pos t.toNat with
            | inl ht0 =>
              exfalso
              apply hne0
              have hbv : t.toBitVec = 0#32 := by
                apply BitVec.eq_of_toNat_eq
                simpa [UInt32.toNat_toBitVec] using ht0
              rw [← UInt32.ofBitVec_toBitVec t, hbv]
              rfl
            | inr hpos => exact hpos
          have hmax : t.toNat < 2 ^ 29 := by
            change (val.setWidth 32 >>> 3).toNat < 2 ^ 29
            rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
            have hlt32 := (val.setWidth 32).isLt
            change (val.setWidth 32).toNat / 8 < 2 ^ 29
            omega
          exact ⟨hpos, hmax⟩
    · cases h

/-- Length-delimited payload encoding: canonical varint byte-length prefix followed by `payload`. -/
def encodeLenDelim (payload : List (BitVec 8)) : List (BitVec 8) :=
  encodeVarint (BitVec.ofNat 64 payload.length) ++ payload

/-- Length-delimited payload decoding: decodes varint `len` and splits off `len.toNat` bytes if
    available. -/
def decodeLenDelim (bs : List (BitVec 8)) :
    Option (List (BitVec 8) × List (BitVec 8)) :=
  match decodeVarint bs with
  | none => none
  | some (len, rest) =>
      if len.toNat ≤ rest.length then
        some (rest.take len.toNat, rest.drop len.toNat)
      else
        none

@[simp] theorem decodeLenDelim_nil : decodeLenDelim [] = none := rfl

/-- Round-trip of `encodeLenDelim` and `decodeLenDelim` whenever `payload.length < 2 ^ 64`. -/
theorem decodeLenDelim_encodeLenDelim_append {payload : List (BitVec 8)} (rest : List (BitVec 8))
    (hlen : payload.length < 2 ^ 64) :
    decodeLenDelim (encodeLenDelim payload ++ rest) = some (payload, rest) := by
  unfold decodeLenDelim encodeLenDelim
  rw [List.append_assoc, decodeVarint_encodeVarint_append]
  have htonat : (BitVec.ofNat 64 payload.length).toNat = payload.length := by
    rw [BitVec.toNat_ofNat]
    exact Nat.mod_eq_of_lt hlen
  simp [htonat]

theorem decodeLenDelim_encodeLenDelim {payload : List (BitVec 8)}
    (hlen : payload.length < 2 ^ 64) :
    decodeLenDelim (encodeLenDelim payload) = some (payload, []) := by
  simpa using decodeLenDelim_encodeLenDelim_append [] hlen

theorem encodeLenDelim_prefix_injective {p₁ p₂ r₁ r₂ : List (BitVec 8)}
    (h₁ : p₁.length < 2 ^ 64) (h₂ : p₂.length < 2 ^ 64)
    (h : encodeLenDelim p₁ ++ r₁ = encodeLenDelim p₂ ++ r₂) :
    p₁ = p₂ ∧ r₁ = r₂ := by
  have hdec := congrArg decodeLenDelim h
  rw [decodeLenDelim_encodeLenDelim_append r₁ h₁,
      decodeLenDelim_encodeLenDelim_append r₂ h₂] at hdec
  injection hdec with hp
  exact Prod.mk.inj hp

theorem decodeLenDelim_length_lt {bs payload rest : List (BitVec 8)}
    (h : decodeLenDelim bs = some (payload, rest)) :
    rest.length < bs.length ∧ payload.length + rest.length < bs.length := by
  unfold decodeLenDelim at h
  cases hdec : decodeVarint bs with
  | none => simp [hdec] at h
  | some p =>
    rcases p with ⟨len, rest₀⟩
    simp only [hdec] at h
    by_cases hle : len.toNat ≤ rest₀.length
    · simp only [hle, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
      rcases h with ⟨rfl, rfl⟩
      have hlt₀ := decodeVarint_length_lt hdec
      simp only [List.length_take, List.length_drop]
      omega
    · simp [hle] at h

/-! ## Bounded-Depth Unknown-Field Skipping (`skipField`) -/

/-- Default recursion budget (`100`) used for nested group/message skipping. -/
def recursionLimit : Nat := 100

/-- Fuel-bounded inner loop for skipping a `.startGroup` body using a nested-field skipper `step`.
    `fuel = bs.length` always suffices because every `decodeKey` step consumes at least one byte
    and nested `step` calls never increase buffer length. -/
def skipGroupLoop
    (step : UInt32 → WireType → List (BitVec 8) → Option (List (BitVec 8)))
    (expectedTag : Option UInt32) :
    Nat → List (BitVec 8) → Option (List (BitVec 8))
  | 0, _ => none
  | fuel + 1, bs =>
      match decodeKey bs with
      | none => none
      | some (innerTag, innerWt, rest₁) =>
          match innerWt with
          | .endGroup =>
              match expectedTag with
              | some tag => if innerTag == tag then some rest₁ else none
              | none => some rest₁
          | _ =>
              match step innerTag innerWt rest₁ with
              | none => none
              | some rest₂ => skipGroupLoop step expectedTag fuel rest₂

/-- Core bounded-depth field skipper parameterized by an optional outer group tag (`some tag` when
    the caller decoded `(tag, .startGroup)` and requires matching `(tag, .endGroup)`; `none` when
    invoked without an outer tag via `skipField`). -/
def skipFieldCore :
    Option UInt32 → WireType → Nat → List (BitVec 8) → Option (List (BitVec 8))
  | _, _, 0, _ => none
  | expectedTag, wt, depth + 1, bs =>
      match wt with
      | .varint =>
          match decodeVarint bs with
          | some (_, rest) => some rest
          | none => none
      | .sixtyFourBit =>
          if 8 ≤ bs.length then some (bs.drop 8) else none
      | .lengthDelimited =>
          match decodeLenDelim bs with
          | some (_, rest) => some rest
          | none => none
      | .startGroup =>
          skipGroupLoop (fun innerTag innerWt s => skipFieldCore (some innerTag) innerWt depth s)
            expectedTag bs.length bs
      | .endGroup => none
      | .thirtyTwoBit =>
          if 4 ≤ bs.length then some (bs.drop 4) else none

/-- Skip one encoded field value of wire type `wt` within recursion budget `depth` (`depth = 0`
    returns `none`; `.endGroup` at top level returns `none`). -/
def skipField (wt : WireType) (depth : Nat) (bs : List (BitVec 8)) :
    Option (List (BitVec 8)) :=
  skipFieldCore none wt depth bs

/-- Tag-checked unknown-field skipper: identical to `skipField` on `.varint`, `.sixtyFourBit`,
    `.lengthDelimited`, `.thirtyTwoBit`, and `.endGroup`, and on `.startGroup` additionally enforces
    that the closing `.endGroup` carries `innerTag == tag`. -/
def skipFieldWithTag (wt : WireType) (tag : UInt32) (depth : Nat)
    (bs : List (BitVec 8)) : Option (List (BitVec 8)) :=
  skipFieldCore (some tag) wt depth bs

@[simp] theorem skipField_zero (wt : WireType) (bs : List (BitVec 8)) :
    skipField wt 0 bs = none := rfl

@[simp] theorem skipFieldWithTag_zero (wt : WireType) (tag : UInt32) (bs : List (BitVec 8)) :
    skipFieldWithTag wt tag 0 bs = none := rfl

@[simp] theorem skipField_endGroup (depth : Nat) (bs : List (BitVec 8)) :
    skipField .endGroup depth bs = none := by
  cases depth <;> rfl

@[simp] theorem skipFieldWithTag_endGroup (tag : UInt32) (depth : Nat) (bs : List (BitVec 8)) :
    skipFieldWithTag .endGroup tag depth bs = none := by
  cases depth <;> rfl

theorem skipFieldWithTag_eq_skipField_of_ne_startGroup {wt : WireType} (h : wt ≠ .startGroup)
    (tag : UInt32) (depth : Nat) (bs : List (BitVec 8)) :
    skipFieldWithTag wt tag depth bs = skipField wt depth bs := by
  cases depth with
  | zero => rfl
  | succ d =>
    cases wt <;> first | rfl | exact absurd rfl h

private theorem skipGroupLoop_length_lt
    {step : UInt32 → WireType → List (BitVec 8) → Option (List (BitVec 8))}
    (hstep : ∀ t w s r, step t w s = some r → r.length ≤ s.length)
    (expectedTag : Option UInt32) (fuel : Nat) {bs rest : List (BitVec 8)}
    (h : skipGroupLoop step expectedTag fuel bs = some rest) :
    rest.length < bs.length := by
  induction fuel generalizing bs with
  | zero => simp [skipGroupLoop] at h
  | succ f ih =>
    unfold skipGroupLoop at h
    cases hkey : decodeKey bs with
    | none => rw [hkey] at h; cases h
    | some p =>
      rcases p with ⟨innerTag, innerWt, rest₁⟩
      have hlt₁ := decodeKey_length_lt hkey
      rw [hkey] at h
      dsimp only at h
      split at h
      · cases expectedTag with
        | none =>
          injection h with hEq
          subst hEq
          exact hlt₁
        | some tag =>
          by_cases htag : innerTag == tag
          · simp only [htag, ↓reduceIte, Option.some.injEq] at h
            subst h
            exact hlt₁
          · simp [htag] at h
      · cases hst : step innerTag innerWt rest₁ with
        | none => rw [hst] at h; cases h
        | some rest₂ =>
          rw [hst] at h
          dsimp only at h
          have hle₂ := hstep innerTag innerWt rest₁ rest₂ hst
          have hlt₃ := ih h
          omega

private theorem skipFieldCore_length_lt (expectedTag : Option UInt32) (wt : WireType)
    (depth : Nat) {bs rest : List (BitVec 8)}
    (h : skipFieldCore expectedTag wt depth bs = some rest) :
    rest.length < bs.length := by
  induction depth generalizing expectedTag wt bs rest with
  | zero => simp [skipFieldCore] at h
  | succ d ih =>
    unfold skipFieldCore at h
    cases wt with
    | varint =>
      cases hdec : decodeVarint bs with
      | none => simp [hdec] at h
      | some p =>
        simp only [hdec, Option.some.injEq] at h
        subst h
        exact decodeVarint_length_lt hdec
    | sixtyFourBit =>
      by_cases h8 : 8 ≤ bs.length
      · simp only [h8, ↓reduceIte, Option.some.injEq] at h
        subst h
        simp; omega
      · simp [h8] at h
    | lengthDelimited =>
      cases hdec : decodeLenDelim bs with
      | none => simp [hdec] at h
      | some p =>
        simp only [hdec, Option.some.injEq] at h
        subst h
        exact (decodeLenDelim_length_lt hdec).1
    | startGroup =>
      exact skipGroupLoop_length_lt
        (fun t w s r hr => Nat.le_of_lt (ih (some t) w hr))
        expectedTag bs.length h
    | endGroup =>
      simp at h
    | thirtyTwoBit =>
      by_cases h4 : 4 ≤ bs.length
      · simp only [h4, ↓reduceIte, Option.some.injEq] at h
        subst h
        simp; omega
      · simp [h4] at h

/-- `skipField` strictly decreases input byte length whenever it succeeds. -/
theorem skipField_length_lt {wt : WireType} {depth : Nat} {bs rest : List (BitVec 8)}
    (h : skipField wt depth bs = some rest) :
    rest.length < bs.length :=
  skipFieldCore_length_lt none wt depth h

/-- `skipField` never increases input byte length (`rest.length ≤ bs.length`). -/
theorem skipField_length_le {wt : WireType} {depth : Nat} {bs rest : List (BitVec 8)}
    (h : skipField wt depth bs = some rest) :
    rest.length ≤ bs.length :=
  Nat.le_of_lt (skipField_length_lt h)

theorem skipFieldWithTag_length_lt {wt : WireType} {tag : UInt32} {depth : Nat}
    {bs rest : List (BitVec 8)}
    (h : skipFieldWithTag wt tag depth bs = some rest) :
    rest.length < bs.length :=
  skipFieldCore_length_lt (some tag) wt depth h

theorem skipFieldWithTag_length_le {wt : WireType} {tag : UInt32} {depth : Nat}
    {bs rest : List (BitVec 8)}
    (h : skipFieldWithTag wt tag depth bs = some rest) :
    rest.length ≤ bs.length :=
  Nat.le_of_lt (skipFieldWithTag_length_lt h)

private theorem skipGroupLoop_fuel_irrel
    {step : UInt32 → WireType → List (BitVec 8) → Option (List (BitVec 8))}
    (hstep : ∀ t w s r, step t w s = some r → r.length ≤ s.length)
    (expectedTag : Option UInt32) (f₁ f₂ : Nat) (bs : List (BitVec 8))
    (hf₁ : bs.length ≤ f₁) (hf₂ : bs.length ≤ f₂) :
    skipGroupLoop step expectedTag f₁ bs = skipGroupLoop step expectedTag f₂ bs := by
  induction f₁ generalizing f₂ bs with
  | zero =>
    have hbs : bs = [] := List.eq_nil_of_length_eq_zero (by omega)
    subst hbs
    cases f₂ <;> rfl
  | succ f₁ ih =>
    cases bs with
    | nil =>
      cases f₂ <;> rfl
    | cons b tail =>
      cases f₂ with
      | zero => simp at hf₂
      | succ f₂ =>
        unfold skipGroupLoop
        cases hkey : decodeKey (b :: tail) with
        | none => rfl
        | some p =>
          rcases p with ⟨innerTag, innerWt, rest₁⟩
          have hlt₁ := decodeKey_length_lt hkey
          dsimp only
          split
          · rfl
          · cases hst : step innerTag innerWt rest₁ with
            | none => rfl
            | some rest₂ =>
              have hle₂ := hstep innerTag innerWt rest₁ rest₂ hst
              exact ih f₂ rest₂ (by simp at hf₁ hlt₁; omega) (by simp at hf₂ hlt₁; omega)

/-- Fuel-free one-step unfolding equation for `.startGroup` skipping in `skipFieldWithTag`. -/
theorem skipFieldWithTag_startGroup_unfold (tag : UInt32) (d : Nat) (bs : List (BitVec 8)) :
    skipFieldWithTag .startGroup tag (d + 1) bs =
      match decodeKey bs with
      | none => none
      | some (innerTag, innerWt, rest₁) =>
          match innerWt with
          | .endGroup => if innerTag == tag then some rest₁ else none
          | _ =>
              match skipFieldWithTag innerWt innerTag d rest₁ with
              | none => none
              | some rest₂ => skipFieldWithTag .startGroup tag (d + 1) rest₂ := by
  cases bs with
  | nil => rfl
  | cons b tail =>
    change skipGroupLoop (fun innerTag innerWt s => skipFieldWithTag innerWt innerTag d s)
        (some tag) (tail.length + 1) (b :: tail) = _
    unfold skipGroupLoop
    cases hkey : decodeKey (b :: tail) with
    | none => rfl
    | some p =>
      rcases p with ⟨innerTag, innerWt, rest₁⟩
      have hlt₁ := decodeKey_length_lt hkey
      dsimp only
      split
      · rfl
      · cases hst : skipFieldWithTag innerWt innerTag d rest₁ with
        | none => rfl
        | some rest₂ =>
          have hle₂ := skipFieldWithTag_length_le hst
          exact skipGroupLoop_fuel_irrel
            (fun t w s r hr => skipFieldWithTag_length_le hr)
            (some tag) tail.length rest₂.length rest₂
            (by simp at hlt₁; omega) (Nat.le_refl _)

/-! ## `skipField` Round-Trip Lemmas on Encoded Fields -/

/-- `skipField .varint` skips a canonical varint at any positive recursion depth. -/
theorem skipField_encodeVarint_append {depth : Nat} (v : BitVec 64) (rest : List (BitVec 8))
    (hdepth : 0 < depth) :
    skipField .varint depth (encodeVarint v ++ rest) = some rest := by
  rcases Nat.exists_eq_succ_of_ne_zero (by omega : depth ≠ 0) with ⟨d, rfl⟩
  simp [skipField, skipFieldCore, decodeVarint_encodeVarint_append]

/-- `skipField .sixtyFourBit` skips any 8-byte fixed field at any positive recursion depth. -/
theorem skipField_sixtyFourBit_append {depth : Nat} {fixed : List (BitVec 8)}
    (rest : List (BitVec 8)) (hdepth : 0 < depth) (hlen : fixed.length = 8) :
    skipField .sixtyFourBit depth (fixed ++ rest) = some rest := by
  rcases Nat.exists_eq_succ_of_ne_zero (by omega : depth ≠ 0) with ⟨d, rfl⟩
  simp [skipField, skipFieldCore, ← hlen]

/-- `skipField .sixtyFourBit` skips `Arm64.leBytes64 v` at any positive recursion depth. -/
theorem skipField_encodeFixed64_append {depth : Nat} (v : BitVec 64) (rest : List (BitVec 8))
    (hdepth : 0 < depth) :
    skipField .sixtyFourBit depth (Arm64.leBytes64 v ++ rest) = some rest :=
  skipField_sixtyFourBit_append rest hdepth (Carbon.Pure.leBytes64_length v)

/-- `skipField .thirtyTwoBit` skips any 4-byte fixed field at any positive recursion depth. -/
theorem skipField_thirtyTwoBit_append {depth : Nat} {fixed : List (BitVec 8)}
    (rest : List (BitVec 8)) (hdepth : 0 < depth) (hlen : fixed.length = 4) :
    skipField .thirtyTwoBit depth (fixed ++ rest) = some rest := by
  rcases Nat.exists_eq_succ_of_ne_zero (by omega : depth ≠ 0) with ⟨d, rfl⟩
  simp [skipField, skipFieldCore, ← hlen]

/-- `skipField .thirtyTwoBit` skips `Arm64.leBytes32 v` at any positive recursion depth. -/
theorem skipField_encodeFixed32_append {depth : Nat} (v : BitVec 32) (rest : List (BitVec 8))
    (hdepth : 0 < depth) :
    skipField .thirtyTwoBit depth (Arm64.leBytes32 v ++ rest) = some rest :=
  skipField_thirtyTwoBit_append rest hdepth (Carbon.Pure.leBytes32_length v)

/-- `skipField .lengthDelimited` skips `encodeLenDelim payload` at any positive recursion depth
    whenever `payload.length < 2 ^ 64`. -/
theorem skipField_encodeLenDelim_append {depth : Nat} {payload : List (BitVec 8)}
    (rest : List (BitVec 8)) (hdepth : 0 < depth) (hlen : payload.length < 2 ^ 64) :
    skipField .lengthDelimited depth (encodeLenDelim payload ++ rest) = some rest := by
  rcases Nat.exists_eq_succ_of_ne_zero (by omega : depth ≠ 0) with ⟨d, rfl⟩
  simp [skipField, skipFieldCore, decodeLenDelim_encodeLenDelim_append rest hlen]

/-- `skipFieldWithTag .startGroup` skips an empty group closed by matching `encodeKey tag .endGroup`
    at any positive recursion depth. -/
theorem skipFieldWithTag_emptyGroup_append {depth : Nat} {tag : UInt32} (rest : List (BitVec 8))
    (hdepth : 0 < depth) (hmin : 1 ≤ tag.toNat) (hmax : tag.toNat < 2 ^ 29) :
    skipFieldWithTag .startGroup tag depth (encodeKey tag .endGroup ++ rest) = some rest := by
  rcases Nat.exists_eq_succ_of_ne_zero (by omega : depth ≠ 0) with ⟨d, rfl⟩
  rw [skipFieldWithTag_startGroup_unfold, decodeKey_encodeKey_append .endGroup rest hmin hmax]
  simp

end Carbon.Pure.Protobuf
