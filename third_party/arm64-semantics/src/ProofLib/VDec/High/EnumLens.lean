/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.High.Lens
public import ProofLib.ABI.RustRepr
public import ProofLib.Sep.Array
import ProofLib.Sep.Tactics

/-!
# Verified Enum / Niche Codecs & Fixed-Size `[T; N]` Array Lenses (`VDec.High.EnumLens`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides:
  1. Verified DWARF5 enum and niche-packed ADT codecs (`CEnumCodec`, `FlagEnumCodec`,
     `SingleWordNicheCodec`, `Packed2NicheCodec`, `TaggedEnumCodec`) with injectivity,
     separation-logic ownership predicates, and bridge theorems to `ProofLib.ABI.RustRepr`
     (`NicheOptionOwn`, `NicheOptionTagAt`, `NicheOptionPtrAt`, `RustSliceOwn`, `RustSliceAt`,
     `NicheResultAt`).
  2. General-stride fixed-length `[T; N]` array field lenses (`ArrayFieldLens`, supporting
     arbitrary positive strides including non-power-of-2 strides such as `24`, `48`, `56`, `103`,
     and `StructArrayLens` for inline `[Struct; N]` arrays) with `VDec.Extract.State` framing laws.
  3. Fractional-permission (`dq : Dfrac`) spatial array predicates (`fixedArrayOwn`,
     `FixedArrayRepr`, `FixedVecRepr`) with clean element splitting, recombination, uninit
     reclamation, and flat-byte realization.
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Carbon Carbon.ABI.Rust VDec.Extract

/-! ## Little-Endian Byte Encoding & Optional-Byte Patch Helpers -/

/-- Little-endian encoding of a `BitVec n` into `byteCount` bytes via `extractLsb'`.
    Agrees definitionally with `[v]`, `Arm64.leBytes16`, `Arm64.leBytes32`, and
    `Arm64.leBytes64` for `1`, `2`, `4`, and `8` bytes respectively. -/
@[expose] def leBytesOfBitVec {n : Nat} (v : BitVec n) (byteCount : Nat) : List (BitVec 8) :=
  (List.range byteCount).map fun i => v.extractLsb' (8 * i) 8

@[simp]
theorem leBytesOfBitVec_length {n : Nat} (v : BitVec n) (byteCount : Nat) :
    (leBytesOfBitVec v byteCount).length = byteCount := by
  simp [leBytesOfBitVec]

theorem leBytesOfBitVec_one (v : BitVec 8) :
    leBytesOfBitVec v 1 = [v] := by
  simp [leBytesOfBitVec]

theorem leBytesOfBitVec_two (v : BitVec 16) :
    leBytesOfBitVec v 2 = Arm64.leBytes16 v := by
  rfl

theorem leBytesOfBitVec_four (v : BitVec 32) :
    leBytesOfBitVec v 4 = Arm64.leBytes32 v := by
  rfl

theorem leBytesOfBitVec_eight (v : BitVec 64) :
    leBytesOfBitVec v 8 = Arm64.leBytes64 v := by
  rfl

/-- Read `size` contiguous bytes at byte offset `off` from an optional-byte buffer, returning
    `none` if out of bounds or if any byte in `[off, off + size)` is uninitialized. -/
@[expose] def readOptBytes (obs : List (Option (BitVec 8))) (off size : Nat) :
    Option (List (BitVec 8)) :=
  if decide (off + size ≤ obs.length) then
    VDec.Extract.readOptBytes (readOptSlice obs off size)
  else
    none

/-- Construct a `FieldPatch` directly from a raw byte list at byte offset `off`. -/
@[expose] def FieldPatch.ofBytes (off : Nat) (bs : List (BitVec 8)) : FieldPatch where
  off := off
  size := bs.length
  bytes := bs
  bytes_len := rfl

@[simp]
theorem FieldPatch.ofBytes_span (off : Nat) (bs : List (BitVec 8)) :
    (FieldPatch.ofBytes off bs).span = ⟨off, bs.length⟩ := rfl

theorem readOptBytes_of_le (obs : List (Option (BitVec 8))) (off size : Nat)
    (h : off + size ≤ obs.length) :
    readOptBytes obs off size = VDec.Extract.readOptBytes (readOptSlice obs off size) := by
  simp [readOptBytes, h]

theorem readOptBytes_writeOptSlice_same (obs : List (Option (BitVec 8)))
    (off : Nat) (bs : List (BitVec 8)) (h : off + bs.length ≤ obs.length) :
    readOptBytes (writeOptSlice obs off (bs.map some)) off bs.length = some bs := by
  have hlen : (writeOptSlice obs off (bs.map some)).length = obs.length := by
    simp only [writeOptSlice, List.length_append, List.length_take, List.length_map,
      List.length_drop]
    omega
  rw [readOptBytes_of_le _ _ _ (by omega)]
  have hr := readOptSlice_writeOptSlice_same obs (bs.map some) off (by simpa using h)
  simp only [List.length_map] at hr
  rw [hr, VDec.Extract.readOptBytes_map_some]

theorem readOptBytes_writeOptSlice_disjoint (obs patch : List (Option (BitVec 8)))
    (wOff rOff rLen : Nat)
    (hw : wOff + patch.length ≤ obs.length)
    (hdisj : wOff + patch.length ≤ rOff ∨ rOff + rLen ≤ wOff) :
    readOptBytes (writeOptSlice obs wOff patch) rOff rLen = readOptBytes obs rOff rLen := by
  have hlen : (writeOptSlice obs wOff patch).length = obs.length := by
    simp only [writeOptSlice, List.length_append, List.length_take, List.length_drop]
    omega
  simp only [readOptBytes, hlen]
  rw [readOptSlice_writeOptSlice_disjoint obs patch wOff rOff rLen hw hdisj]

private theorem add_ofNat_sub_self_toNat (base : BitVec 64) {off : Nat} (hoff : off < 2 ^ 64) :
    (base + BitVec.ofNat 64 off - base).toNat = off := by
  have hsub : base + BitVec.ofNat 64 off - base = BitVec.ofNat 64 off := by bv_omega
  rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff]

private theorem rwBytesOwn_split_tag64 {slotAddr : BitVec 64} {obs : List (Option (BitVec 8))}
    {tagOff : Nat} {tag : BitVec 64}
    (hbnd : tagOff + 8 ≤ obs.length)
    (htag : readOptSlice obs tagOff 8 = (Arm64.leBytes64 tag).map some) :
    (rwBytesOwn slotAddr obs ⊢
      (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
        (rwBytesOwn slotAddr (obs.take tagOff) ∗
         rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8))))) ∧
    ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
        (rwBytesOwn slotAddr (obs.take tagOff) ∗
         rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8)))) ⊢
      rwBytesOwn slotAddr obs) := by
  have hobs_decomp :
      obs = obs.take tagOff ++ (Arm64.leBytes64 tag).map some ++ obs.drop (tagOff + 8) := by
    have h1 : obs = obs.take tagOff ++ obs.drop tagOff := (List.take_append_drop tagOff obs).symm
    have h2 : obs.drop tagOff = (obs.drop tagOff).take 8 ++ (obs.drop tagOff).drop 8 :=
      (List.take_append_drop 8 (obs.drop tagOff)).symm
    have h3 : (obs.drop tagOff).drop 8 = obs.drop (tagOff + 8) := by
      rw [List.drop_drop, Nat.add_comm]
    have h4 : (obs.drop tagOff).take 8 = (Arm64.leBytes64 tag).map some := htag
    rw [h3, h4] at h2
    rw [h2, ← List.append_assoc] at h1
    exact h1
  have hlen_take : (obs.take tagOff).length = tagOff := List.length_take_of_le (by omega)
  have hlen_mid : ((Arm64.leBytes64 tag).map some).length = 8 := by simp
  have hlen_drop : (obs.drop (tagOff + 8)).length = obs.length - (tagOff + 8) := by simp
  have heq_of_le : obs.length ≤ 2 ^ 64 →
      rwBytesOwn slotAddr obs =
        (rwBytesOwn slotAddr (obs.take tagOff) ∗
         rwBytesOwn (slotAddr + BitVec.ofNat 64 tagOff) ((Arm64.leBytes64 tag).map some) ∗
         rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8))) := by
    intro hle
    have hle1 : (obs.take tagOff ++ (Arm64.leBytes64 tag).map some).length +
        (obs.drop (tagOff + 8)).length ≤ 2 ^ 64 := by
      simp [hlen_take, hlen_mid, hlen_drop]; omega
    have hle2 : (obs.take tagOff).length + ((Arm64.leBytes64 tag).map some).length ≤ 2 ^ 64 := by
      simp [hlen_take, hlen_mid]; omega
    have h1 := rwBytesOwn_append (base := slotAddr)
      (obs1 := obs.take tagOff ++ (Arm64.leBytes64 tag).map some)
      (obs2 := obs.drop (tagOff + 8)) hle1
    have h2 := rwBytesOwn_append (base := slotAddr)
      (obs1 := obs.take tagOff) (obs2 := (Arm64.leBytes64 tag).map some) hle2
    rw [← hobs_decomp] at h1
    rw [h1, h2]
    simp only [List.length_append, hlen_take, hlen_mid]
    sep_perm
  constructor
  · have hlen_pure : rwBytesOwn slotAddr obs ⊢ ⌜obs.length ≤ 2 ^ 64⌝ := by
      unfold rwBytesOwn
      exact pure_sepConj_elim_left fun hle => pure_intro hle
    refine Entails.trans (assert_pure_left hlen_pure) (pure_sepConj_elim_left fun hle => ?_)
    rw [heq_of_le hle]
    refine Entails.trans (sepConj_mono (Entails.refl _)
      (sepConj_mono (rwBytesOwn_to_ptsTo _ _) (Entails.refl _))) ?_
    exact Entails.of_eq (by sep_perm)
  · refine Entails.trans (sepConj_mono (ptsTo_to_rwBytesOwn _ _) (Entails.refl _)) ?_
    have hle_obs : obs.length ≤ 2 ^ 64 →
        (rwBytesOwn (slotAddr + BitVec.ofNat 64 tagOff) ((Arm64.leBytes64 tag).map some) ∗
          (rwBytesOwn slotAddr (obs.take tagOff) ∗
           rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8)))) ⊢
        rwBytesOwn slotAddr obs := by
      intro hle
      rw [heq_of_le hle]
      exact Entails.of_eq (by sep_perm)
    by_cases h1 : tagOff = 0
    · by_cases h2 : obs.length - (tagOff + 8) = 0
      · exact hle_obs (by omega)
      · have hpos : 0 < (obs.drop (tagOff + 8)).length := by omega
        have hva2 := rwBytesOwn_va_bound
          (base := slotAddr + BitVec.ofNat 64 (tagOff + 8))
          (obs := obs.drop (tagOff + 8)) hpos
        have hpure :
            (rwBytesOwn (slotAddr + BitVec.ofNat 64 tagOff) ((Arm64.leBytes64 tag).map some) ∗
              (rwBytesOwn slotAddr (obs.take tagOff) ∗
               rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8)))) ⊢
            ⌜(slotAddr + BitVec.ofNat 64 (tagOff + 8)).toNat + (obs.drop (tagOff + 8)).length ≤
              USER_VA_LIMIT⌝ := by
          refine Entails.trans (sepConj_elim_right _ _) ?_
          exact Entails.trans (sepConj_elim_right _ _) hva2
        refine Entails.trans (assert_pure_left hpure) (pure_sepConj_elim_left fun hv => hle_obs ?_)
        rw [hlen_drop] at hv
        unfold USER_VA_LIMIT at hv
        omega
    · have hpos1 : 0 < (obs.take tagOff).length := by omega
      have hva1 := rwBytesOwn_va_bound (base := slotAddr) (obs := obs.take tagOff) hpos1
      by_cases h2 : obs.length - (tagOff + 8) = 0
      · have hpure :
            (rwBytesOwn (slotAddr + BitVec.ofNat 64 tagOff) ((Arm64.leBytes64 tag).map some) ∗
              (rwBytesOwn slotAddr (obs.take tagOff) ∗
               rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8)))) ⊢
            ⌜slotAddr.toNat + (obs.take tagOff).length ≤ USER_VA_LIMIT⌝ := by
          refine Entails.trans (sepConj_elim_right _ _) ?_
          exact Entails.trans (sepConj_elim_left _ _) hva1
        refine Entails.trans (assert_pure_left hpure) (pure_sepConj_elim_left fun hv => hle_obs ?_)
        rw [hlen_take] at hv
        unfold USER_VA_LIMIT at hv
        omega
      · have hpos2 : 0 < (obs.drop (tagOff + 8)).length := by omega
        have hva2 := rwBytesOwn_va_bound
          (base := slotAddr + BitVec.ofNat 64 (tagOff + 8))
          (obs := obs.drop (tagOff + 8)) hpos2
        have hpure1 :
            (rwBytesOwn (slotAddr + BitVec.ofNat 64 tagOff) ((Arm64.leBytes64 tag).map some) ∗
              (rwBytesOwn slotAddr (obs.take tagOff) ∗
               rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8)))) ⊢
            ⌜slotAddr.toNat + (obs.take tagOff).length ≤ USER_VA_LIMIT⌝ := by
          refine Entails.trans (sepConj_elim_right _ _) ?_
          exact Entails.trans (sepConj_elim_left _ _) hva1
        have hpure2 :
            (rwBytesOwn (slotAddr + BitVec.ofNat 64 tagOff) ((Arm64.leBytes64 tag).map some) ∗
              (rwBytesOwn slotAddr (obs.take tagOff) ∗
               rwBytesOwn (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (obs.drop (tagOff + 8)))) ⊢
            ⌜(slotAddr + BitVec.ofNat 64 (tagOff + 8)).toNat + (obs.drop (tagOff + 8)).length ≤
              USER_VA_LIMIT⌝ := by
          refine Entails.trans (sepConj_elim_right _ _) ?_
          exact Entails.trans (sepConj_elim_right _ _) hva2
        refine Entails.trans (assert_pure_left hpure1) (pure_sepConj_elim_left fun hv1 => ?_)
        refine Entails.trans (assert_pure_left hpure2) (pure_sepConj_elim_left fun hv2 => hle_obs ?_)
        rw [hlen_take] at hv1
        rw [hlen_drop] at hv2
        unfold USER_VA_LIMIT at hv1 hv2
        omega


/-! ## 1. DWARF5 Enum & Niche-Packed ADT Codecs -/

/-! ### `CEnumCodec` -/

/-- Verified codec for a C-style enum with a `tagBits`-bit discriminant at byte offset
    `tagOffset` and byte width `tagSize` inside a `size`-byte representation. -/
structure CEnumCodec (α : Type) (tagBits : Nat) where
  size : Nat
  tagOffset : Nat
  tagSize : Nat
  decode : BitVec tagBits → Option α
  encode : α → BitVec tagBits
  valid : BitVec tagBits → Bool
  decode_encode : ∀ v : α, decode (encode v) = some v

theorem CEnumCodec.encode_inj {α : Type} {tagBits : Nat} (c : CEnumCodec α tagBits)
    {v1 v2 : α} (h : c.encode v1 = c.encode v2) : v1 = v2 := by
  have h1 := c.decode_encode v1
  have h2 := c.decode_encode v2
  rw [h] at h1
  rw [h1] at h2
  exact Option.some.inj h2

/-- Little-endian byte encoding of a `CEnumCodec` discriminant (`c.tagSize` bytes). -/
@[expose] def CEnumCodec.encodeBytes {α : Type} {tagBits : Nat}
    (c : CEnumCodec α tagBits) (v : α) : List (BitVec 8) :=
  leBytesOfBitVec (c.encode v) c.tagSize

@[simp]
theorem CEnumCodec.encodeBytes_length {α : Type} {tagBits : Nat}
    (c : CEnumCodec α tagBits) (v : α) :
    (c.encodeBytes v).length = c.tagSize :=
  leBytesOfBitVec_length (c.encode v) c.tagSize

/-- Separation-logic ownership of a `CEnumCodec` discriminant at `base + c.tagOffset`,
    parametric in fractional permission `dq : Dfrac`. -/
@[expose] def CEnumCodec.own {α : Type} {tagBits : Nat} (c : CEnumCodec α tagBits)
    (base : BitVec 64) (dq : Dfrac) (v : α) : SepProp :=
  ptsTo (base + BitVec.ofNat 64 c.tagOffset) dq (c.encodeBytes v)

/-- Exclusive `c.size`-byte slot ownership for a `CEnumCodec` with uninitialized padding
    around `[tagOffset, tagOffset + tagSize)`. -/
@[expose] def CEnumCodec.ownSlot {α : Type} {tagBits : Nat} (c : CEnumCodec α tagBits)
    (base : BitVec 64) (v : α) : SepProp :=
  ⌜c.tagOffset + c.tagSize ≤ c.size⌝ ∗
  ptsToUninit base c.tagOffset ∗
  c.own base .full v ∗
  ptsToUninit (base + BitVec.ofNat 64 (c.tagOffset + c.tagSize))
    (c.size - (c.tagOffset + c.tagSize))

theorem CEnumCodec.own_of_tagOffset_zero {α : Type} {tagBits : Nat}
    (c : CEnumCodec α tagBits) (h0 : c.tagOffset = 0)
    (base : BitVec 64) (dq : Dfrac) (v : α) :
    c.own base dq v = ptsTo base dq (c.encodeBytes v) := by
  simp [CEnumCodec.own, h0]

theorem CEnumCodec.own_to_ptsToUninit {α : Type} {tagBits : Nat}
    (c : CEnumCodec α tagBits) (base : BitVec 64) (v : α) :
    c.own base .full v ⊢ |==> ptsToUninit (base + BitVec.ofNat 64 c.tagOffset) c.tagSize := by
  simpa [CEnumCodec.own, CEnumCodec.encodeBytes_length] using
    ptsTo_uninit_of_full (base + BitVec.ofNat 64 c.tagOffset) (c.encodeBytes v)

theorem CEnumCodec.ownSlot_to_ptsToUninit {α : Type} {tagBits : Nat}
    (c : CEnumCodec α tagBits) (base : BitVec 64) (v : α) (hsz : c.size ≤ 2 ^ 64) :
    c.ownSlot base v ⊢ |==> ptsToUninit base c.size := by
  unfold CEnumCodec.ownSlot
  refine pure_sepConj_elim_left fun hbnd => ?_
  have h1 : (ptsToUninit base c.tagOffset ∗
      c.own base .full v ∗
      ptsToUninit (base + BitVec.ofNat 64 (c.tagOffset + c.tagSize))
        (c.size - (c.tagOffset + c.tagSize))) ⊢
      |==> (ptsToUninit base c.tagOffset ∗
        ptsToUninit (base + BitVec.ofNat 64 c.tagOffset) c.tagSize ∗
        ptsToUninit (base + BitVec.ofNat 64 (c.tagOffset + c.tagSize))
          (c.size - (c.tagOffset + c.tagSize))) := by
    refine Entails.trans (sepConj_mono (bupd_intro _)
      (sepConj_mono (c.own_to_ptsToUninit base v) (bupd_intro _))) ?_
    refine Entails.trans (sepConj_mono (Entails.refl _) (bupd_sepConj _ _)) ?_
    exact bupd_sepConj _ _
  refine Entails.trans h1 (bupd_mono ?_)
  have hcomb1 := ptsToUninit_add (addr := base) (m := c.tagOffset) (n := c.tagSize) (by omega)
  have hcomb2 := ptsToUninit_add (addr := base) (m := c.tagOffset + c.tagSize)
    (n := c.size - (c.tagOffset + c.tagSize)) (by omega)
  have hadd : c.tagOffset + c.tagSize + (c.size - (c.tagOffset + c.tagSize)) = c.size := by omega
  rw [hadd] at hcomb2
  rw [hcomb2, hcomb1]
  exact Entails.of_eq (by sep_perm)

instance instSepPersistentCEnumCodecOwn {α : Type} {tagBits : Nat}
    (c : CEnumCodec α tagBits) (base : BitVec 64) (v : α) :
    SepPersistent (c.own base .discarded v) := by
  unfold CEnumCodec.own
  infer_instance

instance instSepNoStopCEnumCodecOwn {α : Type} {tagBits : Nat}
    (c : CEnumCodec α tagBits) (base : BitVec 64) (dq : Dfrac) (v : α) :
    SepNoStop (c.own base dq v) := by
  unfold CEnumCodec.own
  infer_instance


/-! ### `FlagEnumCodec` -/

/-- Verified codec for a 2-variant `0`/`1` flag enum with a `tagBits`-bit discriminant. -/
structure FlagEnumCodec (α : Type) (tagBits : Nat) where
  size : Nat
  tagOffset : Nat
  tagSize : Nat
  decode : BitVec tagBits → Option α
  encode : α → BitVec tagBits
  valid : BitVec tagBits → Bool
  decode_encode : ∀ v : α, decode (encode v) = some v

/-- View a `FlagEnumCodec` as a `CEnumCodec`. -/
@[expose] def FlagEnumCodec.toCEnumCodec {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) : CEnumCodec α tagBits where
  size := c.size
  tagOffset := c.tagOffset
  tagSize := c.tagSize
  decode := c.decode
  encode := c.encode
  valid := c.valid
  decode_encode := c.decode_encode

theorem FlagEnumCodec.encode_inj {α : Type} {tagBits : Nat} (c : FlagEnumCodec α tagBits)
    {v1 v2 : α} (h : c.encode v1 = c.encode v2) : v1 = v2 :=
  c.toCEnumCodec.encode_inj h

/-- Little-endian byte encoding of a `FlagEnumCodec` discriminant (`c.tagSize` bytes). -/
@[expose] def FlagEnumCodec.encodeBytes {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) (v : α) : List (BitVec 8) :=
  leBytesOfBitVec (c.encode v) c.tagSize

@[simp]
theorem FlagEnumCodec.encodeBytes_length {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) (v : α) :
    (c.encodeBytes v).length = c.tagSize :=
  leBytesOfBitVec_length (c.encode v) c.tagSize

/-- Separation-logic ownership of a `FlagEnumCodec` discriminant at `base + c.tagOffset`,
    parametric in fractional permission `dq : Dfrac`. -/
@[expose] def FlagEnumCodec.own {α : Type} {tagBits : Nat} (c : FlagEnumCodec α tagBits)
    (base : BitVec 64) (dq : Dfrac) (v : α) : SepProp :=
  ptsTo (base + BitVec.ofNat 64 c.tagOffset) dq (c.encodeBytes v)

theorem FlagEnumCodec.own_eq_cEnum {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) (base : BitVec 64) (dq : Dfrac) (v : α) :
    c.own base dq v = c.toCEnumCodec.own base dq v := rfl

theorem FlagEnumCodec.own_of_tagOffset_zero {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) (h0 : c.tagOffset = 0)
    (base : BitVec 64) (dq : Dfrac) (v : α) :
    c.own base dq v = ptsTo base dq (c.encodeBytes v) :=
  c.toCEnumCodec.own_of_tagOffset_zero h0 base dq v

theorem FlagEnumCodec.own_to_ptsToUninit {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) (base : BitVec 64) (v : α) :
    c.own base .full v ⊢ |==> ptsToUninit (base + BitVec.ofNat 64 c.tagOffset) c.tagSize :=
  c.toCEnumCodec.own_to_ptsToUninit base v

instance instSepPersistentFlagEnumCodecOwn {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) (base : BitVec 64) (v : α) :
    SepPersistent (c.own base .discarded v) := by
  unfold FlagEnumCodec.own
  infer_instance

instance instSepNoStopFlagEnumCodecOwn {α : Type} {tagBits : Nat}
    (c : FlagEnumCodec α tagBits) (base : BitVec 64) (dq : Dfrac) (v : α) :
    SepNoStop (c.own base dq v) := by
  unfold FlagEnumCodec.own
  infer_instance


/-! ### `SingleWordNicheCodec` & `RustRepr` Bridges (`NicheOptionOwn` / `NicheOptionTagAt`) -/

/-- Verified codec for a single-word niche-optimized 2-variant enum (e.g. `Option<&T>`,
    `Option<NonZeroU64>`), encoding the niche variant as `nicheValue` and valid payloads
    verbatim in a `wordBits`-bit word. -/
structure SingleWordNicheCodec (α : Type) (wordBits : Nat) where
  size : Nat
  tagOffset : Nat
  tagSize : Nat
  nicheValue : BitVec wordBits
  decode : BitVec wordBits → α
  encode : α → BitVec wordBits
  valid : α → Bool
  decode_encode : ∀ v : α, valid v = true → decode (encode v) = v

theorem SingleWordNicheCodec.encode_inj {α : Type} {wordBits : Nat}
    (c : SingleWordNicheCodec α wordBits) {v1 v2 : α}
    (hv1 : c.valid v1 = true) (hv2 : c.valid v2 = true)
    (h : c.encode v1 = c.encode v2) : v1 = v2 := by
  have h1 := c.decode_encode v1 hv1
  have h2 := c.decode_encode v2 hv2
  rw [h] at h1
  rw [h1] at h2
  exact h2

/-- Little-endian byte encoding of a `SingleWordNicheCodec` value (`c.size` bytes). -/
@[expose] def SingleWordNicheCodec.encodeBytes {α : Type} {wordBits : Nat}
    (c : SingleWordNicheCodec α wordBits) (v : α) : List (BitVec 8) :=
  leBytesOfBitVec (c.encode v) c.size

@[simp]
theorem SingleWordNicheCodec.encodeBytes_length {α : Type} {wordBits : Nat}
    (c : SingleWordNicheCodec α wordBits) (v : α) :
    (c.encodeBytes v).length = c.size :=
  leBytesOfBitVec_length (c.encode v) c.size

/-- Separation-logic ownership of a `SingleWordNicheCodec` value at `base`, parametric in
    fractional permission `dq : Dfrac` and carrying `c.valid v = true`. -/
@[expose] def SingleWordNicheCodec.own {α : Type} {wordBits : Nat}
    (c : SingleWordNicheCodec α wordBits) (base : BitVec 64) (dq : Dfrac) (v : α) : SepProp :=
  ⌜c.valid v = true⌝ ∗ ptsTo base dq (c.encodeBytes v)

theorem SingleWordNicheCodec.own_to_ptsToUninit {α : Type} {wordBits : Nat}
    (c : SingleWordNicheCodec α wordBits) (base : BitVec 64) (v : α) :
    c.own base .full v ⊢ |==> ptsToUninit base c.size := by
  unfold SingleWordNicheCodec.own
  refine pure_sepConj_elim_left fun _ => ?_
  simpa [SingleWordNicheCodec.encodeBytes_length] using
    ptsTo_uninit_of_full base (c.encodeBytes v)

instance instSepPersistentSingleWordNicheCodecOwn {α : Type} {wordBits : Nat}
    (c : SingleWordNicheCodec α wordBits) (base : BitVec 64) (v : α) :
    SepPersistent (c.own base .discarded v) := by
  unfold SingleWordNicheCodec.own
  infer_instance

instance instSepNoStopSingleWordNicheCodecOwn {α : Type} {wordBits : Nat}
    (c : SingleWordNicheCodec α wordBits) (base : BitVec 64) (dq : Dfrac) (v : α) :
    SepNoStop (c.own base dq v) := by
  unfold SingleWordNicheCodec.own
  infer_instance

/-- Canonical 64-bit `SingleWordNicheCodec` for `Option (BitVec 64)` with `0#64` niche
    (e.g. `Option<&T>` or `Option<NonZeroU64>`). -/
@[expose] def SingleWordNicheCodec.option64 : SingleWordNicheCodec (Option (BitVec 64)) 64 where
  size := 8
  tagOffset := 0
  tagSize := 8
  nicheValue := 0#64
  decode := fun raw => if raw == 0#64 then none else some raw
  encode := fun
    | none => 0#64
    | some w => w
  valid := fun
    | none => true
    | some w => w != 0#64
  decode_encode := fun v hv => by
    cases v with
    | none => simp
    | some w => simp_all

/-- Bridge `SingleWordNicheCodec` to `AtomSep`'s in-register `NicheOptionOwn` when the payload
    satisfies the canonical signed niche invariant `0 < w.toNat ∧ w.toNat < 2 ^ 63`. -/
theorem SingleWordNicheCodec.to_nicheOptionOwn {α : Type}
    (c : SingleWordNicheCodec (Option (BitVec 64)) 64)
    (hnone : c.encode none = 0#64)
    (hsome : ∀ w, c.encode (some w) = w)
    (someRep : BitVec 64 → α → SepProp)
    (opt : Option α) (w : BitVec 64)
    (hw : ∀ x, opt = some x → 0 < w.toNat ∧ w.toNat < 2 ^ 63) :
    (match opt with | none => emp | some x => someRep w x) ⊢
      NicheOptionOwn (c.encode (opt.map fun _ => w)) someRep opt := by
  cases opt with
  | none =>
    simp only [Option.map_none, hnone, NicheOptionOwn]
    exact pure_intro trivial
  | some x =>
    simp only [Option.map_some, hsome, NicheOptionOwn]
    exact pure_sepConj_intro_left (hw x rfl) (Entails.refl _)

/-- Bridge `AtomSep`'s in-register `NicheOptionOwn` to `SingleWordNicheCodec.decode`:
    `None` decodes to `noneVal` with `regVal = 0#64`, while `Some x` has `regVal ≠ 0#64`
    and decodes to `someVal regVal`. -/
theorem SingleWordNicheCodec.of_nicheOptionOwn {α β : Type}
    (c : SingleWordNicheCodec α 64)
    (noneVal : α) (someVal : BitVec 64 → α)
    (hdec_none : c.decode 0#64 = noneVal)
    (hdec_some : ∀ r, r ≠ 0#64 → c.decode r = someVal r)
    (regVal : BitVec 64) (someRep : BitVec 64 → β → SepProp) (opt : Option β) :
    NicheOptionOwn regVal someRep opt ⊢
      ⌜(opt = none → regVal = 0#64 ∧ c.decode regVal = noneVal) ∧
        (∀ x, opt = some x → regVal ≠ 0#64 ∧ c.decode regVal = someVal regVal)⌝ ∗
      NicheOptionOwn regVal someRep opt := by
  cases opt with
  | none =>
    unfold NicheOptionOwn
    refine pure_elim fun hr => ?_
    subst hr
    exact pure_sepConj_intro_left
      ⟨fun _ => ⟨rfl, hdec_none⟩, fun _ h => nomatch h⟩
      (pure_intro rfl)
  | some x =>
    unfold NicheOptionOwn
    refine pure_sepConj_elim_left fun ⟨hpos, hlt⟩ => ?_
    have hne : regVal ≠ 0#64 := ptr_ne_zero_of_pos hpos
    refine pure_sepConj_intro_left
      ⟨(fun h => nomatch h), (fun _ _ => ⟨hne, hdec_some regVal hne⟩)⟩ ?_
    exact pure_sepConj_intro_left ⟨hpos, hlt⟩ (Entails.refl _)

/-- Bridge an 8-byte `SingleWordNicheCodec (Option (BitVec 64)) 64` to `AtomSep`'s in-memory
    `NicheOptionTagAt 8 0 c.nicheValue` (covering `Option<NonZeroU64>` and `Option<&T>`). -/
theorem SingleWordNicheCodec.to_nicheOptionTagAt
    (c : SingleWordNicheCodec (Option (BitVec 64)) 64)
    (hsize : c.size = 8)
    (hnone : c.encode none = c.nicheValue)
    (hsome : ∀ w, c.encode (some w) = w)
    (slotAddr : BitVec 64) (opt : Option (BitVec 64)) :
    c.own slotAddr .full opt ⊢
      NicheOptionTagAt 8 0 c.nicheValue
        (fun a w => ⌜c.valid (some w) = true⌝ ∗ ptsTo a .full (Arm64.leBytes64 w))
        slotAddr opt := by
  cases opt with
  | none =>
    unfold SingleWordNicheCodec.own SingleWordNicheCodec.encodeBytes
      NicheOptionTagAt NicheNoneSlotAt
    rw [hsize, hnone, leBytesOfBitVec_eight]
    refine pure_sepConj_elim_left fun _ => ?_
    simp only [Nat.zero_add, Nat.sub_self, BitVec.add_zero, ptsToUninit_zero, emp_sepConj,
      sepConj_emp]
    exact pure_sepConj_intro_left (by omega) (Entails.refl _)
  | some w =>
    unfold SingleWordNicheCodec.own SingleWordNicheCodec.encodeBytes NicheOptionTagAt
    rw [hsize, hsome w, leBytesOfBitVec_eight]
    exact Entails.refl _

/-- Converse bridge from `AtomSep`'s `NicheOptionTagAt 8 0 c.nicheValue` back into
    `SingleWordNicheCodec.own`. -/
theorem SingleWordNicheCodec.of_nicheOptionTagAt
    (c : SingleWordNicheCodec (Option (BitVec 64)) 64)
    (hsize : c.size = 8)
    (hnone : c.encode none = c.nicheValue)
    (hvalid_none : c.valid none = true)
    (hsome : ∀ w, c.encode (some w) = w)
    (slotAddr : BitVec 64) (opt : Option (BitVec 64)) :
    NicheOptionTagAt 8 0 c.nicheValue
        (fun a w => ⌜c.valid (some w) = true⌝ ∗ ptsTo a .full (Arm64.leBytes64 w))
        slotAddr opt ⊢
      c.own slotAddr .full opt := by
  cases opt with
  | none =>
    unfold SingleWordNicheCodec.own SingleWordNicheCodec.encodeBytes
      NicheOptionTagAt NicheNoneSlotAt
    rw [hsize, hnone, leBytesOfBitVec_eight]
    refine pure_sepConj_elim_left fun _ => ?_
    simp only [Nat.zero_add, Nat.sub_self, BitVec.add_zero, ptsToUninit_zero, emp_sepConj,
      sepConj_emp]
    exact pure_sepConj_intro_left hvalid_none (Entails.refl _)
  | some w =>
    unfold SingleWordNicheCodec.own SingleWordNicheCodec.encodeBytes NicheOptionTagAt
    rw [hsize, hsome w, leBytesOfBitVec_eight]
    exact Entails.refl _


/-! ### `Packed2NicheCodec` & `RustRepr` Bridges (`NicheOptionPtrAt` / `RustSliceOwn`) -/

/-- Verified codec for a 16-byte two-word niche-optimized 2-variant enum (e.g. `Option<&[u8]>`,
    `Option<&str>`), where the niche discriminant of width `tagSize` bytes sits inside `(w0, w1)`
    at byte offset `tagOffset`. -/
structure Packed2NicheCodec (α : Type) where
  size : Nat
  tagOffset : Nat
  tagSize : Nat
  nicheValue : BitVec (min (max tagSize 1) 8 * 8)
  decode : BitVec 64 × BitVec 64 → α
  encode : α → BitVec 64 × BitVec 64
  valid : α → Bool
  decode_encode : ∀ v : α, valid v = true → decode (encode v) = v

theorem Packed2NicheCodec.encode_inj {α : Type} (c : Packed2NicheCodec α)
    {v1 v2 : α} (hv1 : c.valid v1 = true) (hv2 : c.valid v2 = true)
    (h : c.encode v1 = c.encode v2) : v1 = v2 := by
  have h1 := c.decode_encode v1 hv1
  have h2 := c.decode_encode v2 hv2
  rw [h] at h1
  rw [h1] at h2
  exact h2

/-- 16-byte little-endian encoding of a `Packed2NicheCodec` pair `(w0, w1)`. -/
@[expose] def Packed2NicheCodec.encodeBytes {α : Type} (c : Packed2NicheCodec α) (v : α) :
    List (BitVec 8) :=
  let p := c.encode v
  Arm64.leBytes64 p.1 ++ Arm64.leBytes64 p.2

@[simp]
theorem Packed2NicheCodec.encodeBytes_length {α : Type} (c : Packed2NicheCodec α) (v : α) :
    (c.encodeBytes v).length = 16 := by
  simp [Packed2NicheCodec.encodeBytes]

/-- Separation-logic ownership of a 16-byte `Packed2NicheCodec` slot at `base`, parametric in
    fractional permission `dq : Dfrac` and carrying `c.valid v = true`. -/
@[expose] def Packed2NicheCodec.own {α : Type} (c : Packed2NicheCodec α)
    (base : BitVec 64) (dq : Dfrac) (v : α) : SepProp :=
  ⌜c.valid v = true⌝ ∗ ptsTo base dq (c.encodeBytes v)

theorem Packed2NicheCodec.own_split {α : Type} (c : Packed2NicheCodec α)
    (base : BitVec 64) (dq : Dfrac) (v : α) :
    c.own base dq v =
      (⌜c.valid v = true⌝ ∗
        ptsTo base dq (Arm64.leBytes64 (c.encode v).1) ∗
        ptsTo (base + 8#64) dq (Arm64.leBytes64 (c.encode v).2)) := by
  unfold Packed2NicheCodec.own Packed2NicheCodec.encodeBytes
  rw [ptsTo_append (by simp)]
  simp only [Carbon.Pure.leBytes64_length]

theorem Packed2NicheCodec.own_to_ptsToUninit {α : Type} (c : Packed2NicheCodec α)
    (base : BitVec 64) (v : α) :
    c.own base .full v ⊢ |==> ptsToUninit base 16 := by
  unfold Packed2NicheCodec.own
  refine pure_sepConj_elim_left fun _ => ?_
  simpa [Packed2NicheCodec.encodeBytes_length] using
    ptsTo_uninit_of_full base (c.encodeBytes v)

instance instSepPersistentPacked2NicheCodecOwn {α : Type}
    (c : Packed2NicheCodec α) (base : BitVec 64) (v : α) :
    SepPersistent (c.own base .discarded v) := by
  unfold Packed2NicheCodec.own
  infer_instance

instance instSepNoStopPacked2NicheCodecOwn {α : Type}
    (c : Packed2NicheCodec α) (base : BitVec 64) (dq : Dfrac) (v : α) :
    SepNoStop (c.own base dq v) := by
  unfold Packed2NicheCodec.own
  infer_instance

/-- Canonical 16-byte `Packed2NicheCodec` for a fat pointer `Option (BitVec 64 × BitVec 64)`
    using `w0 = 0#64` as the `None` niche (matching `Option<&[u8]>` and `Option<&str>`). -/
@[expose] def Packed2NicheCodec.optionFatPtr :
    Packed2NicheCodec (Option (BitVec 64 × BitVec 64)) where
  size := 16
  tagOffset := 0
  tagSize := 8
  nicheValue := 0#64
  decode := fun (w0, w1) => if w0 == 0#64 then none else some (w0, w1)
  encode := fun
    | none => (0#64, 0#64)
    | some (w0, w1) => (w0, w1)
  valid := fun
    | none => true
    | some (w0, _) => w0 != 0#64
  decode_encode := fun v hv => by
    cases v with
    | none => simp
    | some p =>
      rcases p with ⟨w0, w1⟩
      simp_all

/-- Bridge `Packed2NicheCodec.own` for the `None` variant (`w0 = 0#64`) into `AtomSep`'s
    `NicheOptionPtrAt 16 0 someRep slotAddr none` via basic update (forgetting the second word
    as uninitialized padding). -/
theorem Packed2NicheCodec.to_nicheOptionPtrAt_none {α β : Type}
    (c : Packed2NicheCodec α) (noneVal : α) (someRep : BitVec 64 → β → SepProp)
    (slotAddr : BitVec 64)
    (hnone : (c.encode noneVal).1 = 0#64) :
    c.own slotAddr .full noneVal ⊢
      |==> NicheOptionPtrAt 16 0 someRep slotAddr none := by
  rw [c.own_split]
  refine pure_sepConj_elim_left fun _ => ?_
  rw [hnone]
  unfold NicheOptionPtrAt NicheOptionTagAt NicheNoneSlotAt
  simp only [Nat.zero_add, show (16 - 8 : Nat) = 8 from rfl, BitVec.add_zero, ptsToUninit_zero,
    emp_sepConj]
  have h2 : ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 (c.encode noneVal).2) ⊢
      |==> ptsToUninit (slotAddr + 8#64) 8 := by
    simpa using ptsTo_uninit_of_full (slotAddr + 8#64) (Arm64.leBytes64 (c.encode noneVal).2)
  have h1 : (ptsTo slotAddr .full (Arm64.leBytes64 0#64) ∗
      ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 (c.encode noneVal).2)) ⊢
      |==> (ptsTo slotAddr .full (Arm64.leBytes64 0#64) ∗ ptsToUninit (slotAddr + 8#64) 8) :=
    Entails.trans (sepConj_mono (bupd_intro _) h2) (bupd_sepConj _ _)
  refine Entails.trans h1 (bupd_mono ?_)
  exact pure_sepConj_intro_left (by omega) (Entails.refl _)

/-- Bridge `Packed2NicheCodec.own` paired with `RustSliceOwn` into `AtomSep`'s
    `NicheOptionPtrAt 16 0 (RustSliceAt dq) slotAddr (some bs)` (for `Option<&[u8]>` /
    `Option<&str>`). -/
theorem Packed2NicheCodec.to_nicheOptionPtrAt_rustSlice_some {α : Type}
    (c : Packed2NicheCodec α) (someVal : BitVec 64 → BitVec 64 → α)
    (hsome : ∀ p l, c.encode (someVal p l) = (p, l))
    (dq : Dfrac) (slotAddr ptr : BitVec 64) (bs : List (BitVec 8)) :
    (c.own slotAddr .full (someVal ptr (BitVec.ofNat 64 bs.length)) ∗
      RustSliceOwn dq ptr (BitVec.ofNat 64 bs.length) bs) ⊢
      NicheOptionPtrAt 16 0 (RustSliceAt dq) slotAddr (some bs) := by
  unfold Packed2NicheCodec.own Packed2NicheCodec.encodeBytes NicheOptionPtrAt NicheOptionTagAt
  rw [hsome]
  refine Entails.trans (sepConj_mono (pure_sepConj_elim_left fun _ => Entails.refl _) (Entails.refl _)) ?_
  exact RustSliceAt.intro

/-- Extract a `Packed2NicheCodec.own` fat pointer and `RustSliceOwn` from `AtomSep`'s
    `RustSliceAt dq slotAddr bs slotDq` (and hence from `NicheOptionPtrAt 16 0 (RustSliceAt dq)`
    on the `some` branch). -/
theorem Packed2NicheCodec.of_rustSliceAt {α : Type}
    (c : Packed2NicheCodec α) (someVal : BitVec 64 → BitVec 64 → α)
    (hsome : ∀ p l, c.encode (someVal p l) = (p, l))
    (hvalid : ∀ p l, p ≠ 0#64 → c.valid (someVal p l) = true)
    (dq slotDq : Dfrac) (slotAddr : BitVec 64) (bs : List (BitVec 8)) :
    RustSliceAt dq slotAddr bs slotDq ⊢
      ∃ₛ ptr,
        c.own slotAddr slotDq (someVal ptr (BitVec.ofNat 64 bs.length)) ∗
        RustSliceOwn dq ptr (BitVec.ofNat 64 bs.length) bs := by
  refine RustSliceAt.elim fun ptr => ?_
  have hpure :
      (ptsTo slotAddr slotDq (rustFatPtrBytes ptr (BitVec.ofNat 64 bs.length)) ∗
        RustSliceOwn dq ptr (BitVec.ofNat 64 bs.length) bs) ⊢
      ⌜ptr ≠ 0#64 ∧ 0 < ptr.toNat ∧ ptr.toNat + bs.length ≤ USER_VA_LIMIT ∧
        ptr.toNat < 2 ^ 63 ∧ bs.length = (BitVec.ofNat 64 bs.length).toNat ∧
        (0#64).slt ptr = true ∧ ptr.sle 0#64 = false⌝ :=
    Entails.trans (sepConj_elim_right _ _) RustSliceOwn.pure_facts
  refine Entails.trans (assert_pure_left hpure) (pure_sepConj_elim_left fun hfacts => ?_)
  refine Entails.trans ?_ (sepExists_intro _ ptr)
  unfold Packed2NicheCodec.own Packed2NicheCodec.encodeBytes
  rw [hsome]
  refine sepConj_mono ?_ (Entails.refl _)
  exact pure_sepConj_intro_left (hvalid ptr (BitVec.ofNat 64 bs.length) hfacts.1) (Entails.refl _)

theorem Packed2NicheCodec.of_nicheOptionPtrAt_rustSlice_some {α : Type}
    (c : Packed2NicheCodec α) (someVal : BitVec 64 → BitVec 64 → α)
    (hsome : ∀ p l, c.encode (someVal p l) = (p, l))
    (hvalid : ∀ p l, p ≠ 0#64 → c.valid (someVal p l) = true)
    (dq : Dfrac) (slotAddr : BitVec 64) (bs : List (BitVec 8)) :
    NicheOptionPtrAt 16 0 (RustSliceAt dq) slotAddr (some bs) ⊢
      ∃ₛ ptr,
        c.own slotAddr .full (someVal ptr (BitVec.ofNat 64 bs.length)) ∗
        RustSliceOwn dq ptr (BitVec.ofNat 64 bs.length) bs :=
  c.of_rustSliceAt someVal hsome hvalid dq .full slotAddr bs


/-! ### `TaggedEnumCodec` & `RustRepr` Bridges (`NicheResultAt`) -/

/-- Verified codec for a tagged union (`enum` with discriminant and variant payloads) over
    optional-byte buffers (`List (Option (BitVec 8))`), modeling inactive/padding bytes as
    `none`. -/
structure TaggedEnumCodec (α : Type) (tagBits : Nat) where
  size : Nat
  tagOffset : Nat
  tagSize : Nat
  decode : List (Option (BitVec 8)) → Option α
  encode : α → List (Option (BitVec 8))
  valid : BitVec tagBits → Bool
  decode_encode : ∀ v : α, decode (encode v) = some v

theorem TaggedEnumCodec.encode_inj {α : Type} {tagBits : Nat} (c : TaggedEnumCodec α tagBits)
    {v1 v2 : α} (h : c.encode v1 = c.encode v2) : v1 = v2 := by
  have h1 := c.decode_encode v1
  have h2 := c.decode_encode v2
  rw [h] at h1
  rw [h1] at h2
  exact Option.some.inj h2

/-- Exclusive separation-logic ownership of a `TaggedEnumCodec` value at `base`, backed by
    `VDec.Extract.rwBytesOwn` so uninitialized padding bytes are owned as `ptsToUninit`. -/
@[expose] def TaggedEnumCodec.own {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (base : BitVec 64) (v : α) : SepProp :=
  rwBytesOwn base (c.encode v)

/-- Fractional-permission (`dq : Dfrac`) ownership of a `TaggedEnumCodec` value whose encoded
    bytes are fully initialized (`bs.map some`). -/
@[expose] def TaggedEnumCodec.ownFrac {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (base : BitVec 64) (dq : Dfrac) (v : α) : SepProp :=
  ∃ₛ bs : List (BitVec 8), ⌜c.encode v = bs.map some⌝ ∗ ptsTo base dq bs

/-- Lift a length-uniform `TaggedEnumCodec` into a `StructCodec`. -/
@[expose] def TaggedEnumCodec.toStructCodec {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (hlen : ∀ v, (c.encode v).length = c.size) :
    StructCodec α where
  size := c.size
  decode := c.decode
  encode := c.encode
  encode_len := hlen
  decode_encode := c.decode_encode

theorem TaggedEnumCodec.own_eq_structOwn {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (hlen : ∀ v, (c.encode v).length = c.size)
    (base : BitVec 64) (v : α) :
    c.own base v = structOwn (c.toStructCodec hlen) base v := rfl

theorem TaggedEnumCodec.own_of_ptsTo {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (base : BitVec 64) (v : α)
    (bs : List (BitVec 8)) (h : c.encode v = bs.map some) :
    ptsTo base .full bs ⊢ c.own base v := by
  unfold TaggedEnumCodec.own
  rw [h]
  exact ptsTo_to_rwBytesOwn base bs

theorem TaggedEnumCodec.ptsTo_of_own {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (base : BitVec 64) (v : α)
    (bs : List (BitVec 8)) (h : c.encode v = bs.map some) :
    c.own base v ⊢ ptsTo base .full bs := by
  unfold TaggedEnumCodec.own
  rw [h]
  exact rwBytesOwn_to_ptsTo base bs

theorem TaggedEnumCodec.ownFrac_full_to_own {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (base : BitVec 64) (v : α) :
    c.ownFrac base .full v ⊢ c.own base v := by
  unfold TaggedEnumCodec.ownFrac
  refine sepExists_elim fun bs => pure_sepConj_elim_left fun h => ?_
  exact c.own_of_ptsTo base v bs h

theorem TaggedEnumCodec.own_to_ptsToUninit {α : Type} {tagBits : Nat}
    (c : TaggedEnumCodec α tagBits) (base : BitVec 64) (v : α) :
    c.own base v ⊢ |==> ptsToUninit base (c.encode v).length :=
  rwBytesOwn_to_ptsToUninit base (c.encode v)

/-- Bridge the `Ok` arm of a 64-bit `TaggedEnumCodec (Except E T) 64` into `AtomSep`'s
    `NicheResultAt c.size c.tagOffset (fun a x => c.own a (.ok x)) errEntries slotAddr (.ok v)`. -/
theorem TaggedEnumCodec.to_nicheResultAt_ok {E T : Type}
    (c : TaggedEnumCodec (Except E T) 64)
    (errEntries : List (NicheTagEntry E))
    (slotAddr okTag : BitVec 64) (v : T)
    (hbnd : c.tagOffset + 8 ≤ c.size)
    (hlen : (c.encode (.ok v)).length = c.size)
    (hnodup : (errEntries.map (·.2.1)).Nodup)
    (htag : readOptSlice (c.encode (.ok v)) c.tagOffset 8 = (Arm64.leBytes64 okTag).map some)
    (havoid : okTag ∉ errEntries.map (·.2.1)) :
    c.own slotAddr (.ok v) ⊢
      NicheResultAt c.size c.tagOffset (fun a x => c.own a (.ok x)) errEntries slotAddr (.ok v) := by
  obtain ⟨hsplit, hcombine⟩ := rwBytesOwn_split_tag64 (slotAddr := slotAddr)
    (obs := c.encode (.ok v)) (tagOff := c.tagOffset) (tag := okTag) (by omega) htag
  refine Entails.trans hsplit ?_
  exact NicheResultAt.intro_ok (okRep := fun a x => c.own a (.ok x))
    (errEntries := errEntries) (slotAddr := slotAddr) (tag := okTag)
    hbnd hnodup havoid hcombine

/-- Bridge an `Err` arm of a 64-bit `TaggedEnumCodec (Except E T) 64` into `AtomSep`'s
    `NicheResultAt` at table index `idx`. -/
theorem TaggedEnumCodec.to_nicheResultAt_err {E T : Type}
    (c : TaggedEnumCodec (Except E T) 64)
    (okRep : BitVec 64 → T → SepProp)
    (errEntries : List (NicheTagEntry E))
    (idx : Fin errEntries.length)
    (slotAddr : BitVec 64) (e : E)
    (he : errEntries[idx].1 = e)
    (hbnd : c.tagOffset + 8 ≤ c.size)
    (hlen : (c.encode (.error e)).length = c.size)
    (hnodup : (errEntries.map (·.2.1)).Nodup)
    (htag : readOptSlice (c.encode (.error e)) c.tagOffset 8 =
      (Arm64.leBytes64 errEntries[idx].2.1).map some)
    (hpayload :
      (rwBytesOwn slotAddr ((c.encode (.error e)).take c.tagOffset) ∗
       rwBytesOwn (slotAddr + BitVec.ofNat 64 (c.tagOffset + 8))
         ((c.encode (.error e)).drop (c.tagOffset + 8))) ⊢
      errEntries[idx].2.2 slotAddr) :
    c.own slotAddr (.error e) ⊢
      NicheResultAt c.size c.tagOffset okRep errEntries slotAddr (.error e) := by
  obtain ⟨hsplit, _⟩ := rwBytesOwn_split_tag64 (slotAddr := slotAddr)
    (obs := c.encode (.error e)) (tagOff := c.tagOffset) (tag := errEntries[idx].2.1)
    (by omega) htag
  refine Entails.trans hsplit ?_
  refine Entails.trans (sepConj_mono (Entails.refl _) hpayload) ?_
  rw [← he]
  exact NicheResultAt.intro_err (okRep := okRep) (errEntries := errEntries)
    (slotAddr := slotAddr) idx hbnd hnodup

/-- Specialized `Err` bridge for unit (payload-free) error entries (`nicheErrUnit`) whose
    non-discriminant bytes in `c.encode (.error e)` are uninitialized (`none`). -/
theorem TaggedEnumCodec.to_nicheResultAt_err_unit {E T : Type}
    (c : TaggedEnumCodec (Except E T) 64)
    (okRep : BitVec 64 → T → SepProp)
    (errEntries : List (NicheTagEntry E))
    (idx : Fin errEntries.length)
    (slotAddr : BitVec 64) (e : E) (tagVal : BitVec 64)
    (hentry : errEntries[idx] = nicheErrUnit c.size c.tagOffset e tagVal)
    (hbnd : c.tagOffset + 8 ≤ c.size)
    (hlen : (c.encode (.error e)).length = c.size)
    (hnodup : (errEntries.map (·.2.1)).Nodup)
    (htag : readOptSlice (c.encode (.error e)) c.tagOffset 8 = (Arm64.leBytes64 tagVal).map some)
    (hpre : (c.encode (.error e)).take c.tagOffset = List.replicate c.tagOffset none)
    (hpost : (c.encode (.error e)).drop (c.tagOffset + 8) =
      List.replicate (c.size - (c.tagOffset + 8)) none) :
    c.own slotAddr (.error e) ⊢
      NicheResultAt c.size c.tagOffset okRep errEntries slotAddr (.error e) := by
  refine c.to_nicheResultAt_err okRep errEntries idx slotAddr e
    (by rw [hentry]; rfl) hbnd hlen hnodup (by rw [hentry]; exact htag) ?_
  rw [hentry, hpre, hpost]
  unfold nicheErrUnit uninitAroundTag
  exact sepConj_mono (rwBytesOwn_to_ptsToUninit_exact _ _) (rwBytesOwn_to_ptsToUninit_exact _ _)


/-! ## 2. General-Stride Fixed `[T; N]` Array Lenses (`ArrayFieldLens` & `StructArrayLens`) -/

/-- Bit width (`8`, `16`, `32`, `64`) corresponding to an `Arm64.MemWidth`. -/
@[expose] def MemWidth.wordBits : Arm64.MemWidth → Nat
  | .B8 => 8
  | .H16 => 16
  | .W32 => 32
  | .X64 => 64

@[simp] theorem MemWidth.wordBits_B8 : MemWidth.wordBits .B8 = 8 := rfl
@[simp] theorem MemWidth.wordBits_H16 : MemWidth.wordBits .H16 = 16 := rfl
@[simp] theorem MemWidth.wordBits_W32 : MemWidth.wordBits .W32 = 32 := rfl
@[simp] theorem MemWidth.wordBits_X64 : MemWidth.wordBits .X64 = 64 := rfl

/-- Construct the standard unsigned little-endian `FieldLens` for `w : Arm64.MemWidth` at `off`. -/
@[expose] def FieldLens.ofWidth (w : Arm64.MemWidth) (off : Nat) :
    FieldLens (BitVec (MemWidth.wordBits w)) :=
  match w with
  | .B8 => FieldLens.u8 off
  | .H16 => FieldLens.u16 off
  | .W32 => FieldLens.u32 off
  | .X64 => FieldLens.u64 off

@[simp]
theorem FieldLens.ofWidth_off (w : Arm64.MemWidth) (off : Nat) :
    (FieldLens.ofWidth w off).off = off := by
  cases w <;> rfl

@[simp]
theorem FieldLens.ofWidth_width (w : Arm64.MemWidth) (off : Nat) :
    (FieldLens.ofWidth w off).width = w := by
  cases w <;> rfl

@[simp]
theorem FieldLens.ofWidth_span (w : Arm64.MemWidth) (off : Nat) :
    (FieldLens.ofWidth w off).span = ⟨off, w.bytes⟩ := by
  cases w <;> rfl

/-- Descriptor for a fixed-length `[T; count]` array field at byte offset `baseOff` with general
    byte stride `stride` (supporting non-power-of-2 strides such as `24`, `48`, `56`, `103`).
    `elemWidth` is `some w` for scalar elements of width `1`/`2`/`4`/`8` bytes and `none` for
    aggregate/struct elements. -/
structure ArrayFieldLens where
  baseOff : Nat
  stride : Nat
  count : Nat
  elemWidth : Option Arm64.MemWidth
  deriving DecidableEq, Repr, Inhabited

/-- Byte offset of element `i` inside the enclosing struct or region. -/
@[expose] def ArrayFieldLens.elemOff (afl : ArrayFieldLens) (i : Nat) : Nat :=
  afl.baseOff + i * afl.stride

/-- Total byte span `[baseOff, baseOff + count * stride)` occupied by `afl`. -/
@[expose] def ArrayFieldLens.totalSpan (afl : ArrayFieldLens) : ByteSpan :=
  ⟨afl.baseOff, afl.count * afl.stride⟩

/-- Full strided byte span `[baseOff + i * stride, baseOff + i * stride + stride)` of element `i`. -/
@[expose] def ArrayFieldLens.elemSpan (afl : ArrayFieldLens) (i : Nat) : ByteSpan :=
  ⟨afl.elemOff i, afl.stride⟩

/-- Scalar `FieldLens` for element `i` of an `ArrayFieldLens` with scalar width `w`. -/
@[expose] def ArrayFieldLens.elemFieldLens (afl : ArrayFieldLens) (i : Nat)
    {w : Arm64.MemWidth} (_hw : afl.elemWidth = some w) :
    FieldLens (BitVec (MemWidth.wordBits w)) :=
  FieldLens.ofWidth w (afl.elemOff i)

@[simp]
theorem ArrayFieldLens.elemFieldLens_off (afl : ArrayFieldLens) (i : Nat)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w) :
    (afl.elemFieldLens i hw).off = afl.elemOff i :=
  FieldLens.ofWidth_off w (afl.elemOff i)

@[simp]
theorem ArrayFieldLens.elemFieldLens_width (afl : ArrayFieldLens) (i : Nat)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w) :
    (afl.elemFieldLens i hw).width = w :=
  FieldLens.ofWidth_width w (afl.elemOff i)

@[simp]
theorem ArrayFieldLens.elemFieldLens_span (afl : ArrayFieldLens) (i : Nat)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w) :
    (afl.elemFieldLens i hw).span = ⟨afl.elemOff i, w.bytes⟩ :=
  FieldLens.ofWidth_span w (afl.elemOff i)

theorem ArrayFieldLens.elemSpan_within_totalSpan (afl : ArrayFieldLens) {i : Nat}
    (hi : i < afl.count) :
    (afl.elemSpan i).off + (afl.elemSpan i).size ≤
      afl.totalSpan.off + afl.totalSpan.size := by
  simp only [ArrayFieldLens.elemSpan, ArrayFieldLens.elemOff, ArrayFieldLens.totalSpan]
  have h1 : i + 1 ≤ afl.count := hi
  have h2 : (i + 1) * afl.stride ≤ afl.count * afl.stride := Nat.mul_le_mul_right afl.stride h1
  rw [Nat.add_mul, Nat.one_mul] at h2
  omega

theorem ArrayFieldLens.elemFieldLens_within_totalSpan (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    {i : Nat} (hi : i < afl.count) (hstride : w.bytes ≤ afl.stride) :
    (afl.elemFieldLens i hw).off + (afl.elemFieldLens i hw).width.bytes ≤
      afl.totalSpan.off + afl.totalSpan.size := by
  have h := afl.elemSpan_within_totalSpan hi
  simp only [ArrayFieldLens.elemFieldLens_off, ArrayFieldLens.elemFieldLens_width,
    ArrayFieldLens.elemSpan] at h ⊢
  omega

/-- Any two distinct element slots `i ≠ j` of an `ArrayFieldLens` have disjoint strided spans
    (for any stride, including non-power-of-2 strides). -/
theorem ArrayFieldLens.elemSpan_disjoint (afl : ArrayFieldLens) {i j : Nat} (hne : i ≠ j) :
    (afl.elemSpan i).disjoint (afl.elemSpan j) = true := by
  rw [ByteSpan.disjoint_iff]
  simp only [ArrayFieldLens.elemSpan, ArrayFieldLens.elemOff]
  rcases Nat.lt_or_gt_of_ne hne with hlt | hgt
  · left
    have h1 : (i + 1) * afl.stride ≤ j * afl.stride := Nat.mul_le_mul_right afl.stride hlt
    rw [Nat.add_mul, Nat.one_mul] at h1
    omega
  · right
    have h1 : (j + 1) * afl.stride ≤ i * afl.stride := Nat.mul_le_mul_right afl.stride hgt
    rw [Nat.add_mul, Nat.one_mul] at h1
    omega

/-- Any two distinct scalar element lenses `i ≠ j` are disjoint whenever `w.bytes ≤ afl.stride`. -/
theorem ArrayFieldLens.elemFieldLens_disjoint (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    {i j : Nat} (hne : i ≠ j) (hstride : w.bytes ≤ afl.stride) :
    (afl.elemFieldLens i hw).span.disjoint (afl.elemFieldLens j hw).span = true := by
  have hd := afl.elemSpan_disjoint hne
  rw [ByteSpan.disjoint_iff] at hd ⊢
  simp only [ArrayFieldLens.elemSpan, ArrayFieldLens.elemFieldLens_span] at hd ⊢
  rcases hd with h1 | h2
  · left; omega
  · right; omega

theorem ArrayFieldLens.elemFieldLens_disjoint_of_totalSpan_disjoint (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    {i : Nat} (hi : i < afl.count) (hstride : w.bytes ≤ afl.stride)
    {s : ByteSpan} (hdisj : afl.totalSpan.disjoint s = true) :
    (afl.elemFieldLens i hw).span.disjoint s = true := by
  rw [ByteSpan.disjoint_iff] at hdisj ⊢
  have hwit := afl.elemFieldLens_within_totalSpan hw hi hstride
  simp only [ArrayFieldLens.elemFieldLens_span, ArrayFieldLens.elemFieldLens_off,
    ArrayFieldLens.elemFieldLens_width, ArrayFieldLens.totalSpan, ArrayFieldLens.elemOff] at hwit hdisj ⊢
  rcases hdisj with h1 | h2
  · left; omega
  · right; omega

/-- Bounds-checked multi-region read of scalar element `i` through `ArrayFieldLens`. -/
@[expose] def ArrayFieldLens.readElemRW (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) (i : Nat) :
    Option (BitVec (MemWidth.wordBits w)) :=
  if i < afl.count then readFieldRW (afl.elemFieldLens i hw) ro rw base else none

/-- Bounds-checked multi-region write of scalar element `i` through `ArrayFieldLens`. -/
@[expose] def ArrayFieldLens.writeElemRW (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (rw : List RWRegion) (base : BitVec 64) (i : Nat) (v : BitVec (MemWidth.wordBits w)) :
    Option (List RWRegion) :=
  if i < afl.count then writeFieldRW (afl.elemFieldLens i hw) rw base v else none

theorem ArrayFieldLens.readElemRW_of_lt (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) {i : Nat}
    (hi : i < afl.count) :
    afl.readElemRW hw ro rw base i = readFieldRW (afl.elemFieldLens i hw) ro rw base := by
  simp [ArrayFieldLens.readElemRW, hi]

theorem ArrayFieldLens.writeElemRW_of_lt (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (rw : List RWRegion) (base : BitVec 64) {i : Nat} (v : BitVec (MemWidth.wordBits w))
    (hi : i < afl.count) :
    afl.writeElemRW hw rw base i v = writeFieldRW (afl.elemFieldLens i hw) rw base v := by
  simp [ArrayFieldLens.writeElemRW, hi]

theorem ArrayFieldLens.readElemRW_of_ge (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) {i : Nat}
    (hge : afl.count ≤ i) :
    afl.readElemRW hw ro rw base i = none := by
  simp [ArrayFieldLens.readElemRW, Nat.not_lt.mpr hge]

theorem ArrayFieldLens.writeElemRW_of_ge (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (rw : List RWRegion) (base : BitVec 64) {i : Nat} (v : BitVec (MemWidth.wordBits w))
    (hge : afl.count ≤ i) :
    afl.writeElemRW hw rw base i v = none := by
  simp [ArrayFieldLens.writeElemRW, Nat.not_lt.mpr hge]

/-- Reading scalar element `i` immediately after writing it recovers `some v` for any
    `stride ≥ w.bytes` (including non-power-of-2 strides). -/
theorem ArrayFieldLens.read_write_same (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {i : Nat} (v : BitVec (MemWidth.wordBits w))
    (hi : i < afl.count) (hstride : w.bytes ≤ afl.stride)
    (htotal : afl.totalSpan.off + afl.totalSpan.size ≤ obs.length)
    (htotal64 : afl.totalSpan.off + afl.totalSpan.size < 2 ^ 64) :
    (afl.writeElemRW hw ((base, obs) :: rest) base i v).bind (afl.readElemRW hw ro · base i) =
      some v := by
  have hwit := afl.elemFieldLens_within_totalSpan hw hi hstride
  rw [afl.writeElemRW_of_lt hw _ _ _ hi]
  have hr : (fun rw' => afl.readElemRW hw ro rw' base i) =
      (fun rw' => readFieldRW (afl.elemFieldLens i hw) ro rw' base) :=
    funext fun rw' => afl.readElemRW_of_lt hw ro rw' base hi
  rw [hr]
  exact readFieldRW_writeFieldRW_head_same (afl.elemFieldLens i hw) ro base obs rest v
    (by omega) (by omega)

/-- Writing scalar element `i` preserves reading any distinct element `j ≠ i` for any
    `stride ≥ w.bytes` (including non-power-of-2 strides). -/
theorem ArrayFieldLens.read_write_ne (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {i j : Nat} (v : BitVec (MemWidth.wordBits w))
    (hi : i < afl.count) (hj : j < afl.count) (hne : i ≠ j)
    (hstride : w.bytes ≤ afl.stride)
    (htotal : afl.totalSpan.off + afl.totalSpan.size ≤ obs.length)
    (htotal64 : afl.totalSpan.off + afl.totalSpan.size < 2 ^ 64) :
    (afl.writeElemRW hw ((base, obs) :: rest) base i v).bind (afl.readElemRW hw ro · base j) =
      afl.readElemRW hw ro ((base, obs) :: rest) base j := by
  have hwi := afl.elemFieldLens_within_totalSpan hw hi hstride
  have hwj := afl.elemFieldLens_within_totalSpan hw hj hstride
  rw [afl.writeElemRW_of_lt hw _ _ _ hi, afl.readElemRW_of_lt hw _ _ _ hj]
  have hr : (fun rw' => afl.readElemRW hw ro rw' base j) =
      (fun rw' => readFieldRW (afl.elemFieldLens j hw) ro rw' base) :=
    funext fun rw' => afl.readElemRW_of_lt hw ro rw' base hj
  rw [hr]
  exact readFieldRW_writeFieldRW_head_disjoint
    (afl.elemFieldLens i hw) (afl.elemFieldLens j hw) ro base obs rest v
    (by omega) (by omega) (by omega) (by omega)
    (afl.elemFieldLens_disjoint hw hne hstride)

/-- Writing any scalar field `l` disjoint from `[baseOff, baseOff + count * stride)` preserves
    reading any in-bounds element `i` of `afl`. -/
theorem ArrayFieldLens.read_write_disjoint_field {β : Type} (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w) (l : FieldLens β)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {i : Nat} (v : β)
    (hi : i < afl.count) (hstride : w.bytes ≤ afl.stride)
    (hl : l.off + l.width.bytes ≤ obs.length)
    (hloff : l.off < 2 ^ 64)
    (htotal : afl.totalSpan.off + afl.totalSpan.size ≤ obs.length)
    (htotal64 : afl.totalSpan.off + afl.totalSpan.size < 2 ^ 64)
    (hdisj : afl.totalSpan.disjoint l.span = true) :
    (writeFieldRW l ((base, obs) :: rest) base v).bind (afl.readElemRW hw ro · base i) =
      afl.readElemRW hw ro ((base, obs) :: rest) base i := by
  have hwi := afl.elemFieldLens_within_totalSpan hw hi hstride
  rw [afl.readElemRW_of_lt hw _ _ _ hi]
  have hr : (fun rw' => afl.readElemRW hw ro rw' base i) =
      (fun rw' => readFieldRW (afl.elemFieldLens i hw) ro rw' base) :=
    funext fun rw' => afl.readElemRW_of_lt hw ro rw' base hi
  rw [hr]
  have hd : l.span.disjoint (afl.elemFieldLens i hw).span = true := by
    rw [ByteSpan.disjoint_symm]
    exact afl.elemFieldLens_disjoint_of_totalSpan_disjoint hw hi hstride hdisj
  exact readFieldRW_writeFieldRW_head_disjoint l (afl.elemFieldLens i hw) ro base obs rest v
    hl hloff (by omega) (by omega) hd

/-- Writing an in-bounds scalar element `i` of `afl` preserves reading any scalar field `l`
    disjoint from `[baseOff, baseOff + count * stride)`. -/
theorem ArrayFieldLens.readField_write_disjoint {β : Type} (afl : ArrayFieldLens)
    {w : Arm64.MemWidth} (hw : afl.elemWidth = some w) (l : FieldLens β)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {i : Nat} (v : BitVec (MemWidth.wordBits w))
    (hi : i < afl.count) (hstride : w.bytes ≤ afl.stride)
    (hl : l.off + l.width.bytes ≤ obs.length)
    (hloff : l.off < 2 ^ 64)
    (htotal : afl.totalSpan.off + afl.totalSpan.size ≤ obs.length)
    (htotal64 : afl.totalSpan.off + afl.totalSpan.size < 2 ^ 64)
    (hdisj : afl.totalSpan.disjoint l.span = true) :
    (afl.writeElemRW hw ((base, obs) :: rest) base i v).bind (fun rw' => readFieldRW l ro rw' base) =
      readFieldRW l ro ((base, obs) :: rest) base := by
  have hwi := afl.elemFieldLens_within_totalSpan hw hi hstride
  rw [afl.writeElemRW_of_lt hw _ _ _ hi]
  exact readFieldRW_writeFieldRW_head_disjoint (afl.elemFieldLens i hw) l ro base obs rest v
    (by omega) (by omega) hl hloff
    (afl.elemFieldLens_disjoint_of_totalSpan_disjoint hw hi hstride hdisj)


/-! ### `StructArrayLens` (`[Struct; N]` Inline Struct Arrays) -/

/-- Read `len` optional bytes starting at `addr` from the first matching `RWRegion`. -/
@[expose] def readOptSliceRW (rw : List RWRegion) (addr : BitVec 64) (len : Nat) :
    Option (List (Option (BitVec 8))) :=
  match rw with
  | [] => none
  | (rbase, obs) :: rest =>
    let off := (addr - rbase).toNat
    if decide (off + len ≤ obs.length) then
      some (readOptSlice obs off len)
    else
      readOptSliceRW rest addr len

/-- Overwrite `patch.length` optional bytes starting at `addr` in the first matching `RWRegion`. -/
@[expose] def writeOptSliceRW (rw : List RWRegion) (addr : BitVec 64)
    (patch : List (Option (BitVec 8))) : Option (List RWRegion) :=
  match rw with
  | [] => none
  | (rbase, obs) :: rest =>
    let off := (addr - rbase).toNat
    if decide (off + patch.length ≤ obs.length) then
      some ((rbase, writeOptSlice obs off patch) :: rest)
    else
      (writeOptSliceRW rest addr patch).map ((rbase, obs) :: ·)

/-- Inline fixed-length `[S; count]` struct array lens at byte offset `baseOff` with general
    byte stride `stride` (supporting non-power-of-2 strides such as `24`, `48`, `56`, `103`)
    and element codec `codec : StructCodec S`. -/
structure StructArrayLens (S : Type) where
  baseOff : Nat
  stride : Nat
  count : Nat
  codec : StructCodec S

/-- Byte offset of struct element `i` inside the enclosing struct or region. -/
@[expose] def StructArrayLens.elemOff {S : Type} (sa : StructArrayLens S) (i : Nat) : Nat :=
  sa.baseOff + i * sa.stride

/-- Total byte span `[baseOff, baseOff + count * stride)` occupied by `sa`. -/
@[expose] def StructArrayLens.totalSpan {S : Type} (sa : StructArrayLens S) : ByteSpan :=
  ⟨sa.baseOff, sa.count * sa.stride⟩

/-- Byte span `[baseOff + i * stride, baseOff + i * stride + codec.size)` of struct element `i`. -/
@[expose] def StructArrayLens.elemSpan {S : Type} (sa : StructArrayLens S) (i : Nat) : ByteSpan :=
  ⟨sa.elemOff i, sa.codec.size⟩

/-- Underlying untyped `ArrayFieldLens` descriptor for `sa`. -/
@[expose] def StructArrayLens.toArrayFieldLens {S : Type} (sa : StructArrayLens S) :
    ArrayFieldLens where
  baseOff := sa.baseOff
  stride := sa.stride
  count := sa.count
  elemWidth := none

/-- Bounds-checked multi-region read of struct element `i` at `base + sa.elemOff i`. -/
@[expose] def StructArrayLens.readStructElemRW {S : Type} (sa : StructArrayLens S)
    (rw : List RWRegion) (base : BitVec 64) (i : Nat) : Option S :=
  if i < sa.count then
    (readOptSliceRW rw (base + BitVec.ofNat 64 (sa.elemOff i)) sa.codec.size).bind sa.codec.decode
  else
    none

/-- Bounds-checked multi-region write of struct element `i` at `base + sa.elemOff i`. -/
@[expose] def StructArrayLens.writeStructElemRW {S : Type} (sa : StructArrayLens S)
    (rw : List RWRegion) (base : BitVec 64) (i : Nat) (s : S) : Option (List RWRegion) :=
  if i < sa.count then
    writeOptSliceRW rw (base + BitVec.ofNat 64 (sa.elemOff i)) (sa.codec.encode s)
  else
    none

/-- Top-level alias for `StructArrayLens.readStructElemRW`. -/
abbrev readStructElemRW {S : Type} (sa : StructArrayLens S)
    (rw : List RWRegion) (base : BitVec 64) (i : Nat) : Option S :=
  sa.readStructElemRW rw base i

/-- Top-level alias for `StructArrayLens.writeStructElemRW`. -/
abbrev writeStructElemRW {S : Type} (sa : StructArrayLens S)
    (rw : List RWRegion) (base : BitVec 64) (i : Nat) (s : S) : Option (List RWRegion) :=
  sa.writeStructElemRW rw base i s

theorem StructArrayLens.elemSpan_within_totalSpan {S : Type} (sa : StructArrayLens S)
    {i : Nat} (hi : i < sa.count) (hstride : sa.codec.size ≤ sa.stride) :
    sa.elemOff i + sa.codec.size ≤ sa.totalSpan.off + sa.totalSpan.size := by
  have h := sa.toArrayFieldLens.elemSpan_within_totalSpan hi
  simp only [StructArrayLens.toArrayFieldLens, ArrayFieldLens.elemSpan, ArrayFieldLens.elemOff,
    ArrayFieldLens.totalSpan, StructArrayLens.elemOff, StructArrayLens.totalSpan] at h ⊢
  omega

theorem StructArrayLens.readStructElemRW_head {S : Type} (sa : StructArrayLens S)
    (base : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    {i : Nat} (hi : i < sa.count)
    (hbnd : sa.elemOff i + sa.codec.size ≤ obs.length)
    (hoff : sa.elemOff i < 2 ^ 64) :
    sa.readStructElemRW ((base, obs) :: rest) base i =
      sa.codec.decode (readOptSlice obs (sa.elemOff i) sa.codec.size) := by
  simp only [StructArrayLens.readStructElemRW, hi, ↓reduceIte, readOptSliceRW,
    add_ofNat_sub_self_toNat base hoff, hbnd, decide_true, Option.bind_some]

theorem StructArrayLens.writeStructElemRW_head {S : Type} (sa : StructArrayLens S)
    (base : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    {i : Nat} (s : S) (hi : i < sa.count)
    (hbnd : sa.elemOff i + sa.codec.size ≤ obs.length)
    (hoff : sa.elemOff i < 2 ^ 64) :
    sa.writeStructElemRW ((base, obs) :: rest) base i s =
      some ((base, writeOptSlice obs (sa.elemOff i) (sa.codec.encode s)) :: rest) := by
  simp only [StructArrayLens.writeStructElemRW, hi, ↓reduceIte, writeOptSliceRW,
    add_ofNat_sub_self_toNat base hoff, sa.codec.encode_len s, hbnd, decide_true]

/-- Reading struct element `i` immediately after writing `s` recovers `some s`. -/
theorem StructArrayLens.read_write_same {S : Type} (sa : StructArrayLens S)
    (base : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    {i : Nat} (s : S) (hi : i < sa.count)
    (hstride : sa.codec.size ≤ sa.stride)
    (htotal : sa.totalSpan.off + sa.totalSpan.size ≤ obs.length)
    (htotal64 : sa.totalSpan.off + sa.totalSpan.size < 2 ^ 64) :
    (sa.writeStructElemRW ((base, obs) :: rest) base i s).bind
      (sa.readStructElemRW · base i) = some s := by
  have hwit := sa.elemSpan_within_totalSpan hi hstride
  rw [sa.writeStructElemRW_head base obs rest s hi (by omega) (by omega)]
  simp only [Option.bind_some]
  have hlen : (writeOptSlice obs (sa.elemOff i) (sa.codec.encode s)).length = obs.length := by
    simp only [writeOptSlice, List.length_append, List.length_take, List.length_drop,
      sa.codec.encode_len s]
    omega
  rw [sa.readStructElemRW_head base _ rest hi (by omega) (by omega)]
  have hr := readOptSlice_writeOptSlice_same obs (sa.codec.encode s) (sa.elemOff i)
    (by rw [sa.codec.encode_len s]; omega)
  rw [sa.codec.encode_len s] at hr
  rw [hr, sa.codec.decode_encode s]

/-- Writing struct element `i` preserves reading any distinct struct element `j ≠ i` for any
    `stride ≥ sa.codec.size` (including non-power-of-2 strides). -/
theorem StructArrayLens.read_write_ne {S : Type} (sa : StructArrayLens S)
    (base : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    {i j : Nat} (s : S) (hi : i < sa.count) (hj : j < sa.count) (hne : i ≠ j)
    (hstride : sa.codec.size ≤ sa.stride)
    (htotal : sa.totalSpan.off + sa.totalSpan.size ≤ obs.length)
    (htotal64 : sa.totalSpan.off + sa.totalSpan.size < 2 ^ 64) :
    (sa.writeStructElemRW ((base, obs) :: rest) base i s).bind
      (sa.readStructElemRW · base j) =
      sa.readStructElemRW ((base, obs) :: rest) base j := by
  have hwi := sa.elemSpan_within_totalSpan hi hstride
  have hwj := sa.elemSpan_within_totalSpan hj hstride
  rw [sa.writeStructElemRW_head base obs rest s hi (by omega) (by omega)]
  simp only [Option.bind_some]
  have hlen : (writeOptSlice obs (sa.elemOff i) (sa.codec.encode s)).length = obs.length := by
    simp only [writeOptSlice, List.length_append, List.length_take, List.length_drop,
      sa.codec.encode_len s]
    omega
  rw [sa.readStructElemRW_head base _ rest hj (by omega) (by omega),
      sa.readStructElemRW_head base obs rest hj (by omega) (by omega)]
  have hdisj : sa.elemOff i + (sa.codec.encode s).length ≤ sa.elemOff j ∨
      sa.elemOff j + sa.codec.size ≤ sa.elemOff i := by
    rw [sa.codec.encode_len s]
    have hd := sa.toArrayFieldLens.elemSpan_disjoint hne
    rw [ByteSpan.disjoint_iff] at hd
    simp only [StructArrayLens.toArrayFieldLens, ArrayFieldLens.elemSpan, ArrayFieldLens.elemOff,
      StructArrayLens.elemOff] at hd ⊢
    rcases hd with h1 | h2
    · left; omega
    · right; omega
  rw [readOptSlice_writeOptSlice_disjoint obs (sa.codec.encode s)
    (sa.elemOff i) (sa.elemOff j) sa.codec.size
    (by rw [sa.codec.encode_len s]; omega) hdisj]

/-- Writing a scalar field `l` disjoint from `sa.totalSpan` preserves reading any in-bounds
    struct element `i`. -/
theorem StructArrayLens.read_write_disjoint_field {S β : Type} (sa : StructArrayLens S)
    (l : FieldLens β) (base : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    {i : Nat} (v : β) (hi : i < sa.count)
    (hstride : sa.codec.size ≤ sa.stride)
    (hl : l.off + l.width.bytes ≤ obs.length)
    (hloff : l.off < 2 ^ 64)
    (htotal : sa.totalSpan.off + sa.totalSpan.size ≤ obs.length)
    (htotal64 : sa.totalSpan.off + sa.totalSpan.size < 2 ^ 64)
    (hdisj : sa.totalSpan.disjoint l.span = true) :
    (writeFieldRW l ((base, obs) :: rest) base v).bind (sa.readStructElemRW · base i) =
      sa.readStructElemRW ((base, obs) :: rest) base i := by
  have hwi := sa.elemSpan_within_totalSpan hi hstride
  rw [writeFieldRW_head l base obs rest v hl hloff]
  simp only [Option.bind_some]
  have hlen : (writeOptField l obs v).length = obs.length := writeOptField_length l obs v hl
  rw [sa.readStructElemRW_head base _ rest hi (by omega) (by omega),
      sa.readStructElemRW_head base obs rest hi (by omega) (by omega)]
  unfold writeOptField
  rw [ByteSpan.disjoint_iff] at hdisj
  have hdisj' : l.off + ((l.encode v).map some).length ≤ sa.elemOff i ∨
      sa.elemOff i + sa.codec.size ≤ l.off := by
    simp only [List.length_map, l.encode_len v, StructArrayLens.totalSpan, FieldLens.span,
      StructArrayLens.elemOff] at hdisj hwi ⊢
    rcases hdisj with h1 | h2
    · right; omega
    · left; omega
  rw [readOptSlice_writeOptSlice_disjoint obs ((l.encode v).map some) l.off
    (sa.elemOff i) sa.codec.size (by simp [l.encode_len v, hl]) hdisj']


/-! ## 3. Fractional Spatial Array Representations (`fixedArrayOwn`, `FixedArrayRepr`, `FixedVecRepr`) -/

/-- General-stride spatial array ownership built over `sepBig`, placing element `i` at
    `base + BitVec.ofNat 64 (i * stride)` with element predicate `elemOwn` and fractional
    permission `dq : Dfrac` (uniformly covering `&[T; N]` via `.discarded`/`.own q` and
    `&mut [T; N]` / owned `[T; N]` via `.full`). -/
@[expose] def fixedArrayOwn {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (base : BitVec 64) (dq : Dfrac) (xs : List α) : SepProp :=
  sepBig (xs.zipIdx.map fun p => elemOwn (base + BitVec.ofNat 64 (p.2 * stride)) dq p.1)

/-- Fixed-length `[T; N]` array representation backed by `fixedArrayOwn` (List-indexed),
    parametric in fractional permission `dq : Dfrac`. -/
@[expose] def FixedArrayRepr {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (xs : List α) : SepProp :=
  ⌜xs.length = N⌝ ∗ fixedArrayOwn elemOwn stride base dq xs

/-- Fixed-length `[T; N]` array representation indexed directly by `Vector α N`,
    parametric in fractional permission `dq : Dfrac`. -/
@[expose] def FixedVecRepr {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (v : Vector α N) : SepProp :=
  fixedArrayOwn elemOwn stride base dq v.toList

private theorem zipIdx_eq_map_add {α : Type} :
    ∀ (xs : List α) (k : Nat),
      xs.zipIdx k = (xs.zipIdx 0).map fun p => (p.1, p.2 + k)
  | [], _ => rfl
  | x :: xs, k => by
    simp only [List.zipIdx_cons, List.map_cons, Nat.zero_add]
    congr 1
    rw [zipIdx_eq_map_add xs (k + 1), zipIdx_eq_map_add xs 1, List.map_map]
    refine List.map_congr_left fun p _ => ?_
    simp only [Function.comp_apply, Prod.mk.injEq, true_and]
    omega

@[simp]
theorem fixedArrayOwn_nil {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (base : BitVec 64) (dq : Dfrac) :
    fixedArrayOwn elemOwn stride base dq [] = emp := rfl

theorem fixedArrayOwn_cons {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (base : BitVec 64) (dq : Dfrac) (x : α) (xs : List α) :
    fixedArrayOwn elemOwn stride base dq (x :: xs) =
      (elemOwn base dq x ∗ fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 stride) dq xs) := by
  unfold fixedArrayOwn
  simp only [List.zipIdx_cons, List.map_cons, Nat.zero_mul, BitVec.add_zero, sepBig_cons]
  congr 1
  rw [zipIdx_eq_map_add xs 1, List.map_map]
  refine sepBig_map_congr fun p _ => ?_
  simp only [Function.comp_apply]
  have haddr : base + BitVec.ofNat 64 ((p.2 + 1) * stride) =
      base + BitVec.ofNat 64 stride + BitVec.ofNat 64 (p.2 * stride) := by
    rw [BitVec.add_assoc, ← BitVec.ofNat_add, Nat.add_mul, Nat.one_mul, Nat.add_comm]
  rw [haddr]

theorem fixedArrayOwn_append {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (dq : Dfrac) :
    ∀ (xs ys : List α) (base : BitVec 64),
      fixedArrayOwn elemOwn stride base dq (xs ++ ys) =
        (fixedArrayOwn elemOwn stride base dq xs ∗
         fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 (xs.length * stride)) dq ys)
  | [], ys, base => by
    simp only [List.nil_append, fixedArrayOwn_nil, emp_sepConj, List.length_nil, Nat.zero_mul,
      BitVec.add_zero]
  | x :: xs, ys, base => by
    simp only [List.cons_append, fixedArrayOwn_cons,
      fixedArrayOwn_append elemOwn stride dq xs ys, sepConj_assoc, List.length_cons]
    have haddr : base + BitVec.ofNat 64 stride + BitVec.ofNat 64 (xs.length * stride) =
        base + BitVec.ofNat 64 ((xs.length + 1) * stride) := by
      rw [BitVec.add_assoc, ← BitVec.ofNat_add, Nat.add_mul, Nat.one_mul, Nat.add_comm]
    rw [haddr]

theorem fixedArrayOwn_split_at {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (base : BitVec 64) (dq : Dfrac) (xs : List α)
    (i : Nat) (hi : i ≤ xs.length) :
    fixedArrayOwn elemOwn stride base dq xs =
      (fixedArrayOwn elemOwn stride base dq (xs.take i) ∗
       fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 (i * stride)) dq (xs.drop i)) := by
  have h := fixedArrayOwn_append elemOwn stride dq (xs.take i) (xs.drop i) base
  rw [List.take_append_drop i xs, List.length_take_of_le hi] at h
  exact h

/-- Focus element `i < xs.length` out of `fixedArrayOwn` at `base + BitVec.ofNat 64 (i * stride)`
    without unfolding `SepProp`, yielding the prefix (`xs.take i`) and suffix (`xs.drop (i + 1)`). -/
theorem fixedArrayOwn_get_split {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (base : BitVec 64) (dq : Dfrac) (xs : List α)
    (i : Nat) (hi : i < xs.length) :
    fixedArrayOwn elemOwn stride base dq xs =
      (elemOwn (base + BitVec.ofNat 64 (i * stride)) dq (xs[i]'hi) ∗
       (fixedArrayOwn elemOwn stride base dq (xs.take i) ∗
        fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
          (xs.drop (i + 1)))) := by
  rw [fixedArrayOwn_split_at elemOwn stride base dq xs i (Nat.le_of_lt hi)]
  rw [List.drop_eq_getElem_cons hi, fixedArrayOwn_cons]
  have haddr : base + BitVec.ofNat 64 (i * stride) + BitVec.ofNat 64 stride =
      base + BitVec.ofNat 64 ((i + 1) * stride) := by
    rw [BitVec.add_assoc, ← BitVec.ofNat_add, Nat.add_mul, Nat.one_mul]
  rw [haddr]
  sep_perm

/-- Recombine a focused element `v'` with the prefix (`xs.take i`) and suffix (`xs.drop (i + 1)`)
    into `fixedArrayOwn` over `xs.set i v'`. -/
theorem fixedArrayOwn_set_combine {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (base : BitVec 64) (dq : Dfrac) (xs : List α)
    (i : Nat) (hi : i < xs.length) (v' : α) :
    (elemOwn (base + BitVec.ofNat 64 (i * stride)) dq v' ∗
      (fixedArrayOwn elemOwn stride base dq (xs.take i) ∗
       fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
         (xs.drop (i + 1)))) =
      fixedArrayOwn elemOwn stride base dq (xs.set i v') := by
  have hi' : i < (xs.set i v').length := by simpa using hi
  rw [fixedArrayOwn_get_split elemOwn stride base dq (xs.set i v') i hi']
  have hget : (xs.set i v')[i]'hi' = v' := List.getElem_set_self hi'
  have htake : (xs.set i v').take i = xs.take i := List.take_set_of_le (Nat.le_refl i)
  have hdrop : (xs.set i v').drop (i + 1) = xs.drop (i + 1) := List.drop_set_of_lt (by omega)
  rw [hget, htake, hdrop]

/-- Focus element `i < xs.length` of `fixedArrayOwn` with a universal magic-wand closer
    supporting in-place update (`xs.set i v'`). -/
theorem fixedArrayOwn_focus_wand {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (base : BitVec 64) (dq : Dfrac) (xs : List α)
    (i : Nat) (hi : i < xs.length) :
    fixedArrayOwn elemOwn stride base dq xs ⊢
      elemOwn (base + BitVec.ofNat 64 (i * stride)) dq (xs[i]'hi) ∗
      (∀ₛ v', elemOwn (base + BitVec.ofNat 64 (i * stride)) dq v' -∗
        fixedArrayOwn elemOwn stride base dq (xs.set i v')) := by
  rw [fixedArrayOwn_get_split elemOwn stride base dq xs i hi]
  refine sepConj_mono (Entails.refl _) ?_
  refine sepForall_intro fun v' => sepImp_intro ?_
  rw [sepConj_comm, fixedArrayOwn_set_combine elemOwn stride base dq xs i hi v']
  exact Entails.refl _

/-- Equivalence between `fixedArrayOwn` with byte-encoded `ptsTo` elements and `Carbon.PtsToArray`. -/
theorem fixedArrayOwn_eq_PtsToArray {α : Type} (encode : α → List (BitVec 8))
    (stride : Nat) (dq : Dfrac) :
    ∀ (xs : List α) (base : BitVec 64),
      fixedArrayOwn (fun a d x => ptsTo a d (encode x)) stride base dq xs =
        PtsToArray base dq stride encode xs
  | [], base => by
    simp only [fixedArrayOwn_nil, PtsToArray_nil]
  | x :: xs, base => by
    rw [fixedArrayOwn_cons, PtsToArray_cons,
      fixedArrayOwn_eq_PtsToArray encode stride dq xs (base + BitVec.ofNat 64 stride)]

/-- Reclaim an exclusive `fixedArrayOwn` array into contiguous `ptsToUninit base (xs.length * stride)`
    via `|==>` given per-element uninit reclamation. -/
theorem fixedArrayOwn_to_ptsToUninit {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat)
    (helem : ∀ a x, elemOwn a .full x ⊢ |==> ptsToUninit a stride) :
    ∀ (xs : List α) (base : BitVec 64),
      xs.length * stride ≤ 2 ^ 64 →
      fixedArrayOwn elemOwn stride base .full xs ⊢ |==> ptsToUninit base (xs.length * stride)
  | [], base, _ => by
    simp only [fixedArrayOwn_nil, List.length_nil, Nat.zero_mul, ptsToUninit_zero]
    exact bupd_intro emp
  | x :: xs, base, hsz => by
    simp only [fixedArrayOwn_cons, List.length_cons] at hsz ⊢
    have hmul : (xs.length + 1) * stride = stride + xs.length * stride := by
      rw [Nat.add_mul, Nat.one_mul, Nat.add_comm]
    rw [hmul] at hsz ⊢
    have ih := fixedArrayOwn_to_ptsToUninit elemOwn stride helem xs
      (base + BitVec.ofNat 64 stride) (by omega)
    refine Entails.trans (sepConj_mono (helem base x) ih) ?_
    refine Entails.trans (bupd_sepConj _ _) (bupd_mono ?_)
    rw [ptsToUninit_add hsz]
    exact Entails.refl _

/-- Realize `fixedArrayOwn` from a contiguous flat byte buffer `ptsTo base dq (xs.flatMap encode)`
    for any element encoder of fixed width `stride`. -/
theorem fixedArrayOwn_of_bytes {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (dq : Dfrac) (encode : α → List (BitVec 8)) :
    ∀ (xs : List α) (base : BitVec 64),
      (∀ x ∈ xs, (encode x).length = stride) →
      (∀ a x, x ∈ xs → ptsTo a dq (encode x) ⊢ elemOwn a dq x) →
      ptsTo base dq (xs.flatMap encode) ⊢ fixedArrayOwn elemOwn stride base dq xs
  | [], base, _, _ => by
    simp only [List.flatMap_nil, ptsTo_nil, fixedArrayOwn_nil]
    exact Entails.refl _
  | x :: xs, base, hlen, helem => by
    rw [List.flatMap_cons, fixedArrayOwn_cons]
    have hx_len : (encode x).length = stride := hlen x List.mem_cons_self
    have hsplit : ptsTo base dq (encode x ++ xs.flatMap encode) ⊢
        (ptsTo base dq (encode x) ∗
         ptsTo (base + BitVec.ofNat 64 stride) dq (xs.flatMap encode)) := by
      refine Entails.trans (assert_pure_left (ptsTo_length_le _ _ _))
        (pure_sepConj_elim_left fun hle => ?_)
      rw [List.length_append] at hle
      rw [ptsTo_append hle, hx_len]
      exact Entails.refl _
    refine Entails.trans hsplit ?_
    exact sepConj_mono (helem base x List.mem_cons_self)
      (fixedArrayOwn_of_bytes elemOwn stride dq encode xs (base + BitVec.ofNat 64 stride)
        (fun y hy => hlen y (List.mem_cons_of_mem x hy))
        (fun a y hy => helem a y (List.mem_cons_of_mem x hy)))

/-- Existential flat-byte realization of `fixedArrayOwn`: if every element in `xs` can be
    realized from a `stride`-byte slice, then the whole array can be realized from a single
    contiguous `(xs.length * stride)`-byte `ptsTo` slice. -/
theorem fixedArrayOwn_of_bytes_exists {α : Type} (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (stride : Nat) (dq : Dfrac) :
    ∀ (xs : List α) (base : BitVec 64),
      (∀ a x, x ∈ xs → ∃ bs : List (BitVec 8), bs.length = stride ∧ (ptsTo a dq bs ⊢ elemOwn a dq x)) →
      ∃ bs : List (BitVec 8),
        bs.length = xs.length * stride ∧ (ptsTo base dq bs ⊢ fixedArrayOwn elemOwn stride base dq xs)
  | [], base, _ =>
    ⟨[], by simp, by simp [ptsTo_nil, fixedArrayOwn_nil]; exact Entails.refl _⟩
  | x :: xs, base, h => by
    obtain ⟨bx, hbx_len, hbx⟩ := h base x List.mem_cons_self
    obtain ⟨bxs, hbxs_len, hbxs⟩ :=
      fixedArrayOwn_of_bytes_exists elemOwn stride dq xs (base + BitVec.ofNat 64 stride)
        (fun a y hy => h a y (List.mem_cons_of_mem x hy))
    refine ⟨bx ++ bxs, ?_, ?_⟩
    · simp only [List.length_append, hbx_len, hbxs_len, List.length_cons, Nat.add_mul, Nat.one_mul]
      omega
    · rw [fixedArrayOwn_cons]
      refine Entails.trans (assert_pure_left (ptsTo_length_le _ _ _))
        (pure_sepConj_elim_left fun hle => ?_)
      rw [List.length_append] at hle
      rw [ptsTo_append hle, hbx_len]
      exact sepConj_mono hbx hbxs

instance instSepPersistentFixedArrayOwn {α : Type}
    (elemOwn : BitVec 64 → Dfrac → α → SepProp) (stride : Nat)
    (base : BitVec 64) (dq : Dfrac) (xs : List α)
    [hp : ∀ a x, SepPersistent (elemOwn a dq x)] :
    SepPersistent (fixedArrayOwn elemOwn stride base dq xs) := by
  unfold fixedArrayOwn
  refine sepPersistent_sepBig fun P hP => ?_
  rcases List.mem_map.mp hP with ⟨p, _, rfl⟩
  exact hp _ _

instance instSepNoStopFixedArrayOwn {α : Type}
    (elemOwn : BitVec 64 → Dfrac → α → SepProp) (stride : Nat)
    (base : BitVec 64) (dq : Dfrac) (xs : List α)
    [hn : ∀ a x, SepNoStop (elemOwn a dq x)] :
    SepNoStop (fixedArrayOwn elemOwn stride base dq xs) := by
  unfold fixedArrayOwn
  refine sepNoStop_sepBig fun P hP => ?_
  rcases List.mem_map.mp hP with ⟨p, _, rfl⟩
  exact hn _ _


/-! ### `FixedArrayRepr` & `FixedVecRepr` Lemmas -/

theorem FixedArrayRepr_eq_FixedVecRepr {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (v : Vector α N) :
    FixedArrayRepr N stride elemOwn base dq v.toList =
      FixedVecRepr N stride elemOwn base dq v := by
  unfold FixedArrayRepr FixedVecRepr
  have hlen : v.toList.length = N := v.length_toList
  rw [hlen]
  simp only [eq_self, pure_true, emp_sepConj]

/-- Focus element `i < N` out of `FixedArrayRepr` without a separate `i < xs.length` hypothesis. -/
theorem FixedArrayRepr_get_split {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (xs : List α) (i : Nat) (hi : i < N) :
    FixedArrayRepr N stride elemOwn base dq xs ⊢
      ∃ₛ (hlt : i < xs.length),
        elemOwn (base + BitVec.ofNat 64 (i * stride)) dq (xs[i]'hlt) ∗
        (⌜xs.length = N⌝ ∗
         fixedArrayOwn elemOwn stride base dq (xs.take i) ∗
         fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
           (xs.drop (i + 1))) := by
  unfold FixedArrayRepr
  refine pure_sepConj_elim_left fun hlen => ?_
  have hlt : i < xs.length := hlen ▸ hi
  refine Entails.trans ?_ (sepExists_intro _ hlt)
  rw [fixedArrayOwn_get_split elemOwn stride base dq xs i hlt]
  refine sepConj_mono (Entails.refl _) ?_
  exact pure_sepConj_intro_left hlen (Entails.refl _)

/-- Recombine a focused element `v'` into `FixedArrayRepr` over `xs.set i v'`. -/
theorem FixedArrayRepr_set_combine {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (xs : List α) (i : Nat) (hi : i < N) (v' : α) :
    (elemOwn (base + BitVec.ofNat 64 (i * stride)) dq v' ∗
      (⌜xs.length = N⌝ ∗
       fixedArrayOwn elemOwn stride base dq (xs.take i) ∗
       fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
         (xs.drop (i + 1)))) ⊢
      FixedArrayRepr N stride elemOwn base dq (xs.set i v') := by
  have hpull :
      (elemOwn (base + BitVec.ofNat 64 (i * stride)) dq v' ∗
        (⌜xs.length = N⌝ ∗
         fixedArrayOwn elemOwn stride base dq (xs.take i) ∗
         fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
           (xs.drop (i + 1)))) =
      (⌜xs.length = N⌝ ∗
        (elemOwn (base + BitVec.ofNat 64 (i * stride)) dq v' ∗
         (fixedArrayOwn elemOwn stride base dq (xs.take i) ∗
          fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
            (xs.drop (i + 1))))) := by
    sep_perm
  rw [hpull]
  refine pure_sepConj_elim_left fun hlen => ?_
  have hlt : i < xs.length := hlen ▸ hi
  rw [fixedArrayOwn_set_combine elemOwn stride base dq xs i hlt v']
  unfold FixedArrayRepr
  exact pure_sepConj_intro_left (by simp [hlen]) (Entails.refl _)

theorem FixedArrayRepr_to_ptsToUninit {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (helem : ∀ a x, elemOwn a .full x ⊢ |==> ptsToUninit a stride)
    (base : BitVec 64) (xs : List α) (hsz : N * stride ≤ 2 ^ 64) :
    FixedArrayRepr N stride elemOwn base .full xs ⊢ |==> ptsToUninit base (N * stride) := by
  unfold FixedArrayRepr
  refine pure_sepConj_elim_left fun hlen => ?_
  rw [← hlen]
  exact fixedArrayOwn_to_ptsToUninit elemOwn stride helem xs base (by rw [hlen]; exact hsz)

theorem FixedArrayRepr_of_bytes {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (encode : α → List (BitVec 8)) (xs : List α)
    (hlen : xs.length = N)
    (henc : ∀ x ∈ xs, (encode x).length = stride)
    (helem : ∀ a x, x ∈ xs → ptsTo a dq (encode x) ⊢ elemOwn a dq x) :
    ptsTo base dq (xs.flatMap encode) ⊢ FixedArrayRepr N stride elemOwn base dq xs := by
  unfold FixedArrayRepr
  exact pure_sepConj_intro_left hlen (fixedArrayOwn_of_bytes elemOwn stride dq encode xs base henc helem)

/-- Focus element `i < N` out of `FixedVecRepr` directly at `v[i]'hi`. -/
theorem FixedVecRepr_get_split {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (v : Vector α N) (i : Nat) (hi : i < N) :
    FixedVecRepr N stride elemOwn base dq v =
      (elemOwn (base + BitVec.ofNat 64 (i * stride)) dq (v[i]'hi) ∗
       (fixedArrayOwn elemOwn stride base dq (v.toList.take i) ∗
        fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
          (v.toList.drop (i + 1)))) := by
  unfold FixedVecRepr
  have hlt : i < v.toList.length := by simpa using hi
  rw [fixedArrayOwn_get_split elemOwn stride base dq v.toList i hlt]
  have hget : v.toList[i]'hlt = v[i]'hi := by simp
  rw [hget]

/-- Recombine a focused element `v'` into `FixedVecRepr` over `v.set i v' hi`. -/
theorem FixedVecRepr_set_combine {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (v : Vector α N) (i : Nat) (hi : i < N) (v' : α) :
    (elemOwn (base + BitVec.ofNat 64 (i * stride)) dq v' ∗
      (fixedArrayOwn elemOwn stride base dq (v.toList.take i) ∗
       fixedArrayOwn elemOwn stride (base + BitVec.ofNat 64 ((i + 1) * stride)) dq
         (v.toList.drop (i + 1)))) =
      FixedVecRepr N stride elemOwn base dq (v.set i v' hi) := by
  unfold FixedVecRepr
  have hlt : i < v.toList.length := by simpa using hi
  rw [fixedArrayOwn_set_combine elemOwn stride base dq v.toList i hlt v']
  have hset : (v.set i v' hi).toList = v.toList.set i v' := Vector.toList_set hi
  rw [hset]

theorem FixedVecRepr_to_ptsToUninit {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (helem : ∀ a x, elemOwn a .full x ⊢ |==> ptsToUninit a stride)
    (base : BitVec 64) (v : Vector α N) (hsz : N * stride ≤ 2 ^ 64) :
    FixedVecRepr N stride elemOwn base .full v ⊢ |==> ptsToUninit base (N * stride) := by
  unfold FixedVecRepr
  have hlen : v.toList.length = N := v.length_toList
  simpa [hlen] using fixedArrayOwn_to_ptsToUninit elemOwn stride helem v.toList base
    (by rw [hlen]; exact hsz)

theorem FixedVecRepr_of_bytes {α : Type} (N stride : Nat)
    (elemOwn : BitVec 64 → Dfrac → α → SepProp)
    (base : BitVec 64) (dq : Dfrac) (encode : α → List (BitVec 8)) (v : Vector α N)
    (henc : ∀ x ∈ v.toList, (encode x).length = stride)
    (helem : ∀ a x, x ∈ v.toList → ptsTo a dq (encode x) ⊢ elemOwn a dq x) :
    ptsTo base dq (v.toList.flatMap encode) ⊢ FixedVecRepr N stride elemOwn base dq v :=
  fixedArrayOwn_of_bytes elemOwn stride dq encode v.toList base henc helem

end VDec.High

end

/-! ## Private Smoke Tests (Emitter Compatibility & Non-Power-of-2 Strides) -/

section SmokeTests

private inductive SmokeColor where
  | red
  | green
  | blue
  deriving DecidableEq, Repr, Inhabited

private def SmokeColor.codec : VDec.High.CEnumCodec SmokeColor 8 where
  size := 1
  tagOffset := 0
  tagSize := 1
  decode := fun raw =>
    if raw == 0#8 then some .red else
    if raw == 1#8 then some .green else
    if raw == 2#8 then some .blue else
    none
  encode := fun
    | .red => 0#8
    | .green => 1#8
    | .blue => 2#8
  valid := fun raw => raw == 0#8 || raw == 1#8 || raw == 2#8
  decode_encode := fun v => by
    cases v <;> decide

private inductive SmokeFlag where
  | off
  | on
  deriving DecidableEq, Repr, Inhabited

private def SmokeFlag.codec : VDec.High.FlagEnumCodec SmokeFlag 8 where
  size := 1
  tagOffset := 0
  tagSize := 1
  decode := fun raw => if raw == 0#8 then some .off else if raw == 1#8 then some .on else none
  encode := fun
    | .off => 0#8
    | .on => 1#8
  valid := fun raw => raw == 0#8 || raw == 1#8
  decode_encode := fun v => by
    cases v <;> decide

private inductive SmokeOptNonZero64 where
  | none
  | some (payload : BitVec 64)
  deriving DecidableEq, Repr, Inhabited

private def SmokeOptNonZero64.codec : VDec.High.SingleWordNicheCodec SmokeOptNonZero64 64 where
  size := 8
  tagOffset := 0
  tagSize := 8
  nicheValue := 0#64
  decode := fun raw => if raw == 0#64 then .none else .some raw
  encode := fun
    | .none => 0#64
    | .some payload => payload
  valid := fun
    | .none => true
    | .some payload => payload != 0#64
  decode_encode := fun v hv => by
    cases v with
    | none => simp
    | some payload => simp_all

private inductive SmokeOptStrRef where
  | none
  | some (w0 : BitVec 64) (w1 : BitVec 64)
  deriving DecidableEq, Repr, Inhabited

private def SmokeOptStrRef.codec : VDec.High.Packed2NicheCodec SmokeOptStrRef where
  size := 16
  tagOffset := 0
  tagSize := 8
  nicheValue := 0#64
  decode := fun (w0, w1) => if w0 == 0#64 then .none else .some w0 w1
  encode := fun
    | .none => (0#64, 0#64)
    | .some w0 w1 => (w0, w1)
  valid := fun
    | .none => true
    | .some w0 w1 => w0 != 0#64
  decode_encode := fun v hv => by
    cases v with
    | none => simp
    | some w0 w1 => simp_all

private inductive SmokeResult64_32 where
  | ok (p__0 : BitVec 64)
  | err (p__0 : BitVec 32)
  deriving DecidableEq, Repr, Inhabited

private def SmokeResult64_32.codec : VDec.High.TaggedEnumCodec SmokeResult64_32 32 where
  size := 16
  tagOffset := 0
  tagSize := 4
  decode := fun obs => do
    let tag ← VDec.High.readOptField (VDec.High.FieldLens.u32 0) obs
    if tag == 0#32 then
      do
        let p__0 ← VDec.High.readOptField (VDec.High.FieldLens.u64 8) obs
        some (.ok p__0)
    else
    if tag == 1#32 then
      do
        let p__0 ← VDec.High.readOptField (VDec.High.FieldLens.u32 8) obs
        some (.err p__0)
    else
      none
  encode := fun
    | .ok p__0 =>
      VDec.High.writeOptPatches (List.replicate 16 (none : Option (BitVec 8))) [
        VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 0) 0#32,
        VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u64 8) p__0
      ]
    | .err p__0 =>
      VDec.High.writeOptPatches (List.replicate 16 (none : Option (BitVec 8))) [
        VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 0) 1#32,
        VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 8) p__0
      ]
  valid := fun tag => tag == 0#32 || tag == 1#32
  decode_encode := fun v => by
    cases v with
    | ok p__0 =>
      have hschema : (⟨[⟨0, 4⟩, ⟨8, 8⟩], 16⟩ : VDec.High.StructSchema).isSortedNonOverlapping = true :=
        by decide
      have htag := VDec.High.readOptField_writeOptPatches_at
        (List.replicate 16 (none : Option (BitVec 8)))
        [VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 0) 0#32,
         VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u64 8) p__0]
        ⟨[⟨0, 4⟩, ⟨8, 8⟩], 16⟩ hschema rfl (by simp)
        (VDec.High.FieldLens.u32 0) 0#32 0 (by simp) rfl
      have hpay := VDec.High.readOptField_writeOptPatches_at
        (List.replicate 16 (none : Option (BitVec 8)))
        [VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 0) 0#32,
         VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u64 8) p__0]
        ⟨[⟨0, 4⟩, ⟨8, 8⟩], 16⟩ hschema rfl (by simp)
        (VDec.High.FieldLens.u64 8) p__0 1 (by simp) rfl
      dsimp only
      rw [htag]
      simp only [bind, Option.bind_some, beq_self_eq_true, ↓reduceIte]
      rw [hpay]
      rfl
    | err p__0 =>
      have hschema : (⟨[⟨0, 4⟩, ⟨8, 4⟩], 16⟩ : VDec.High.StructSchema).isSortedNonOverlapping = true :=
        by decide
      have htag := VDec.High.readOptField_writeOptPatches_at
        (List.replicate 16 (none : Option (BitVec 8)))
        [VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 0) 1#32,
         VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 8) p__0]
        ⟨[⟨0, 4⟩, ⟨8, 4⟩], 16⟩ hschema rfl (by simp)
        (VDec.High.FieldLens.u32 0) 1#32 0 (by simp) rfl
      have hpay := VDec.High.readOptField_writeOptPatches_at
        (List.replicate 16 (none : Option (BitVec 8)))
        [VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 0) 1#32,
         VDec.High.FieldPatch.ofLens (VDec.High.FieldLens.u32 8) p__0]
        ⟨[⟨0, 4⟩, ⟨8, 4⟩], 16⟩ hschema rfl (by simp)
        (VDec.High.FieldLens.u32 8) p__0 1 (by simp) rfl
      dsimp only
      rw [htag]
      have hne : ((1#32 == 0#32) : Bool) = false := by decide
      simp only [bind, Option.bind_some, hne, Bool.false_eq_true, ↓reduceIte, beq_self_eq_true]
      rw [hpay]
      rfl

private def smokePacketWordsArrayLens : VDec.High.ArrayFieldLens where
  baseOff := 16
  stride := 4
  count := 8
  elemWidth := some Arm64.MemWidth.W32

private def smokePacketWordsLens : VDec.High.ArrayLens (BitVec 32) :=
  VDec.High.ArrayLens.u32 16 8

private def smokeTableEntriesArrayLens : VDec.High.ArrayFieldLens where
  baseOff := 8
  stride := 24
  count := 4
  elemWidth := none

private def smokeNonPow2ScalarArrayLens : VDec.High.ArrayFieldLens where
  baseOff := 12
  stride := 103
  count := 5
  elemWidth := some Arm64.MemWidth.W32

private theorem smoke_non_pow2_stride_ne (ro : List VDec.Extract.ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List VDec.Extract.RWRegion) (v : BitVec 32)
    (hobs : 12 + 5 * 103 ≤ obs.length) :
    (smokeNonPow2ScalarArrayLens.writeElemRW rfl ((base, obs) :: rest) base 1 v).bind
      (smokeNonPow2ScalarArrayLens.readElemRW rfl ro · base 3) =
      smokeNonPow2ScalarArrayLens.readElemRW rfl ro ((base, obs) :: rest) base 3 :=
  smokeNonPow2ScalarArrayLens.read_write_ne rfl ro base obs rest v
    (by decide) (by decide) (by decide) (by decide) hobs (by decide)

end SmokeTests
