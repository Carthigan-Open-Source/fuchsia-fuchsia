/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Protobuf
public import ProofLib.Logic
public import ProofLib.Sep.Tactics
public import ProofLib.ABI.Sret
public import ProofLib.SymExec.Stepper

/-!
# Protobuf / `prost` Slice-Cursor, `BufMut`, & Loop-Invariant Steppers (`ProofLib.Codec.Prost`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Separation-logic representations, spatial splitting/rejoining combinators,
  AAPCS64 `AbiSpec` templates (`FrameX16` / `FrameX30`), and loop invariants matching
  `ProofLib.Pure.Protobuf` (`Carbon.Pure.Protobuf`):
  1. **Read-Slice Cursors & Raw-Wire Windows**:
     - `SliceCursorOwn` (`[curPtr, endPtr)` remaining byte slice),
     - `SliceWindowOwn` (`[basePtr, curPtr) ++ [curPtr, endPtr)` keeping `ptsTo basePtr dq rawWireBytes`
       intact across decoding for downstream MAC / signature verification),
     - `RustSliceRefCellOwn` (`&mut &[u8]` 16-byte `(ptr, len)` cell in memory), `PtrEndCellOwn`
       (`16`-byte `(curPtr, endPtr)` cell), `CursorCellOwn`, and nested sub-slice carving/rejoining
       for length-delimited records (`decodeLenDelim`).
  2. **Write-Buffer Cursors**:
     - `BufMutSliceOwn` (`ptsTo basePtr .full written ∗ ptsToUninit (basePtr + written.length) (cap - written.length)`)
       and `VecBufMutOwn` (`24`-byte header + `BufMutSliceOwn`),
     - `put_byte`, `put_slice`, `put_varint`, `put_key`, `put_len_delim`, and `put_raw_len_delim`
       append combinators.
  3. **`prost::encoding` `AbiSpec` Templates & Loop Invariants**:
     - `VarintLoopPure` & `VarintLoopInv` connecting partial 7-bit LEB128 accumulators
       `(acc, shift, i)` (`i ≤ 10`, `shift = 7 * i`) to `Carbon.Pure.Protobuf.decodeVarint`,
     - `decodeVarintSliceSpec`, `decodeVarintWindowSpec`, `decodeKeySpec`, `skipFieldSpec`,
       `skipFieldWithTagSpec` (`depth ≤ 100`), `encodeVarintBufSpec`, and `encodeVarintVecSpec`
       with `.FrameX16` and `.FrameX30` proofs,
     - `ProtoDecodeLoopInv` for multi-field wire message decoding (out-of-order tags, last-wins
       scalar overwrite, repeated-field list append, and unknown-field skipping while preserving
       `rawWireBytes`).
-/

set_option autoImplicit false

public section

namespace Carbon.Codec.Prost

open Arm64
open Arm64.Process
open Carbon
open Carbon.Pure.Protobuf

/-! ## Pure Prefix / Suffix & Address-Arithmetic Bridge Helpers -/

/-- Recovering the exact consumed prefix `pref` from `(pref ++ rest)` via byte-length difference. -/
theorem take_sub_length_of_append {α : Type _} (pref rest : List α) :
    (pref ++ rest).take ((pref ++ rest).length - rest.length) = pref := by
  have hsub : (pref ++ rest).length - rest.length = pref.length := by simp
  rw [hsub, List.take_left]

/-- Pointer-addition round-trip when `p.toNat + k = q.toNat` within 64-bit bounds. -/
theorem bv64_add_ofNat_eq_of_toNat {p q : BitVec 64} {k : Nat}
    (h : p.toNat + k = q.toNat) :
    p + BitVec.ofNat 64 k = q := by
  apply BitVec.eq_of_toNat_eq
  have hq : q.toNat < 2 ^ 64 := q.isLt
  have hk : k < 2 ^ 64 := by omega
  rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hk]
  exact Nat.mod_eq_of_lt (by omega) |>.trans h

/-- Exact `(p + BitVec.ofNat 64 k).toNat` when `p.toNat + k ≤ USER_VA_LIMIT`. -/
theorem bv64_toNat_add_of_le_userVa {p : BitVec 64} {k : Nat}
    (h : p.toNat + k ≤ USER_VA_LIMIT) :
    (p + BitVec.ofNat 64 k).toNat = p.toNat + k := by
  have hva : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hk : k < 2 ^ 64 := by omega
  rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hk]
  exact Nat.mod_eq_of_lt (by omega)

/-- Deterministic consumed-prefix decomposition for `decodeVarint bs = some (v, rest)`. -/
theorem decodeVarint_consumed_split {bs rest : List (BitVec 8)} {v : BitVec 64}
    (h : decodeVarint bs = some (v, rest)) :
    let n := bs.length - rest.length
    bs = bs.take n ++ rest ∧
      (bs.take n).length = n ∧
      1 ≤ n ∧
      n ≤ 10 ∧
      ∀ rest', decodeVarint (bs.take n ++ rest') = some (v, rest') := by
  rcases decodeVarint_eq_some_consumed h with ⟨c, rfl, hlo, hhi, hall⟩
  dsimp only
  have htake : (c ++ rest).take ((c ++ rest).length - rest.length) = c :=
    take_sub_length_of_append c rest
  have hn : (c ++ rest).length - rest.length = c.length := by simp
  rw [htake, hn]
  exact ⟨rfl, rfl, hlo, hhi, hall⟩

/-- Deterministic consumed-prefix decomposition for `decodeKey bs = some (tag, wt, rest)`. -/
theorem decodeKey_consumed_split {bs rest : List (BitVec 8)} {tag : UInt32} {wt : WireType}
    (h : decodeKey bs = some (tag, wt, rest)) :
    let n := bs.length - rest.length
    bs = bs.take n ++ rest ∧
      (bs.take n).length = n ∧
      1 ≤ n ∧
      n ≤ 10 ∧
      ValidTag tag := by
  have hvalid : ValidTag tag := decodeKey_validTag h
  have hbounds := decodeKey_length_bounds h
  unfold decodeKey at h
  cases hvar : decodeVarint bs with
  | none => simp [hvar] at h
  | some p =>
      rcases p with ⟨val, rest'⟩
      simp only [hvar] at h
      split at h
      · split at h
        · simp at h
        · cases hwt : WireType.ofLow3? (val.setWidth 8) <;> simp [hwt] at h
          rcases h with ⟨_, _, rfl⟩
          have hv := decodeVarint_consumed_split hvar
          dsimp only at hv ⊢
          exact ⟨hv.1, hv.2.1, by omega, hbounds.2, hvalid⟩
      · simp at h

/-- Decomposition of `decodeLenDelim bs = some (payload, rest)` into length-prefix bytes,
    `payload`, and `rest`. -/
theorem decodeLenDelim_consumed_split {bs payload rest : List (BitVec 8)}
    (h : decodeLenDelim bs = some (payload, rest)) :
    ∃ (lenVal : BitVec 64) (lenBytes : List (BitVec 8)),
      decodeVarint bs = some (lenVal, payload ++ rest) ∧
      bs = lenBytes ++ payload ++ rest ∧
      lenVal.toNat = payload.length ∧
      1 ≤ lenBytes.length ∧
      lenBytes.length ≤ 10 := by
  have h' := h
  unfold decodeLenDelim at h'
  rcases hvar : decodeVarint bs with _ | ⟨lenVal, afterLen⟩
  · simp [hvar] at h'
  · simp only [hvar] at h'
    by_cases hle : lenVal.toNat ≤ afterLen.length
    · simp only [hle, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h'
      rcases h' with ⟨hpay, hrest⟩
      have hafter : afterLen = payload ++ rest := by
        rw [← hpay, ← hrest, List.take_append_drop]
      have hplen : lenVal.toNat = payload.length := by
        rw [← hpay, List.length_take, Nat.min_eq_left hle]
      have hvar' : decodeVarint bs = some (lenVal, payload ++ rest) := by
        rw [hvar, hafter]
      rcases decodeVarint_prefix hvar' with ⟨lenBytes, hbs, hlo, hhi⟩
      exact ⟨lenVal, lenBytes, by simp [hafter],
        by simpa [List.append_assoc] using hbs, hplen, hlo, hhi⟩
    · simp [hle] at h'

private theorem skipGroupLoop_suffix
    {step : UInt32 → WireType → List (BitVec 8) → Option (List (BitVec 8))}
    (hstep : ∀ t w s r, step t w s = some r → ∃ c, s = c ++ r)
    (expectedTag : Option UInt32) (fuel : Nat) {bs rest : List (BitVec 8)}
    (h : skipGroupLoop step expectedTag fuel bs = some rest) :
    ∃ c, bs = c ++ rest := by
  induction fuel generalizing bs with
  | zero => simp [skipGroupLoop] at h
  | succ f ih =>
      unfold skipGroupLoop at h
      rcases hk : decodeKey bs with _ | ⟨innerTag, innerWt, rest₁⟩
      · simp [hk] at h
      · have hk_split := decodeKey_consumed_split hk
        have hbs₁ : bs = bs.take (bs.length - rest₁.length) ++ rest₁ := hk_split.1
        simp only [hk] at h
        have hother :
            ∀ wt',
              (match step innerTag wt' rest₁ with
                | none => none
                | some rest₂ => skipGroupLoop step expectedTag f rest₂) = some rest →
              ∃ c, bs = c ++ rest := by
          intro wt' hst
          rcases hs : step innerTag wt' rest₁ with _ | rest₂
          · simp [hs] at hst
          · simp only [hs] at hst
            rcases hstep innerTag wt' rest₁ rest₂ hs with ⟨c₂, hrest₁⟩
            rcases ih hst with ⟨c₃, hrest₂⟩
            refine ⟨bs.take (bs.length - rest₁.length) ++ c₂ ++ c₃, ?_⟩
            rw [hbs₁, hrest₁, hrest₂]
            simp [List.append_assoc]
        cases innerWt with
        | varint => exact hother .varint h
        | sixtyFourBit => exact hother .sixtyFourBit h
        | lengthDelimited => exact hother .lengthDelimited h
        | startGroup => exact hother .startGroup h
        | thirtyTwoBit => exact hother .thirtyTwoBit h
        | endGroup =>
            cases expectedTag with
            | none =>
                simp only [Option.some.injEq] at h
                subst h
                exact ⟨_, hbs₁⟩
            | some outerTag =>
                by_cases heq : (innerTag == outerTag) = true
                · simp only [heq, ↓reduceIte, Option.some.injEq] at h
                  subst h
                  exact ⟨_, hbs₁⟩
                · simp [heq] at h

private theorem skipFieldCore_suffix (expectedTag : Option UInt32) (wt : WireType)
    (depth : Nat) {bs rest : List (BitVec 8)}
    (h : skipFieldCore expectedTag wt depth bs = some rest) :
    ∃ c, bs = c ++ rest := by
  induction depth generalizing expectedTag wt bs rest with
  | zero => simp [skipFieldCore] at h
  | succ d ih =>
      unfold skipFieldCore at h
      cases wt with
      | varint =>
          cases hv : decodeVarint bs with
          | none => simp [hv] at h
          | some p =>
              simp only [hv, Option.some.injEq] at h
              subst h
              rcases decodeVarint_prefix hv with ⟨c, hbs, _, _⟩
              exact ⟨c, hbs⟩
      | sixtyFourBit =>
          by_cases h8 : 8 ≤ bs.length
          · simp only [h8, ↓reduceIte, Option.some.injEq] at h
            subst h
            exact ⟨bs.take 8, (List.take_append_drop 8 bs).symm⟩
          · simp [h8] at h
      | lengthDelimited =>
          cases hl : decodeLenDelim bs with
          | none => simp [hl] at h
          | some p =>
              simp only [hl, Option.some.injEq] at h
              subst h
              rcases decodeLenDelim_consumed_split hl with ⟨_, lenBytes, _, hbs, _, _, _⟩
              exact ⟨lenBytes ++ p.1, by simpa [List.append_assoc] using hbs⟩
      | startGroup =>
          exact skipGroupLoop_suffix (fun t w _s _r hs => ih (some t) w hs) expectedTag bs.length h
      | endGroup =>
          simp at h
      | thirtyTwoBit =>
          by_cases h4 : 4 ≤ bs.length
          · simp only [h4, ↓reduceIte, Option.some.injEq] at h
            subst h
            exact ⟨bs.take 4, (List.take_append_drop 4 bs).symm⟩
          · simp [h4] at h

/-- Deterministic consumed-prefix decomposition for `skipField wt depth bs = some rest`. -/
theorem skipField_consumed_split {wt : WireType} {depth : Nat} {bs rest : List (BitVec 8)}
    (h : skipField wt depth bs = some rest) :
    let n := bs.length - rest.length
    bs = bs.take n ++ rest ∧ (bs.take n).length = n ∧ 1 ≤ n := by
  have hlt : rest.length < bs.length := skipField_length_lt h
  rcases skipFieldCore_suffix none wt depth h with ⟨c, rfl⟩
  dsimp only
  have htake := take_sub_length_of_append c rest
  have hn : (c ++ rest).length - rest.length = c.length := by simp
  rw [htake, hn]
  exact ⟨rfl, rfl, by simp at hlt; omega⟩

/-- Deterministic consumed-prefix decomposition for `skipFieldWithTag wt tag depth bs = some rest`. -/
theorem skipFieldWithTag_consumed_split {wt : WireType} {tag : UInt32} {depth : Nat}
    {bs rest : List (BitVec 8)}
    (h : skipFieldWithTag wt tag depth bs = some rest) :
    let n := bs.length - rest.length
    bs = bs.take n ++ rest ∧ (bs.take n).length = n ∧ 1 ≤ n := by
  have hlt : rest.length < bs.length := skipFieldWithTag_length_lt h
  rcases skipFieldCore_suffix (some tag) wt depth h with ⟨c, rfl⟩
  dsimp only
  have htake := take_sub_length_of_append c rest
  have hn : (c ++ rest).length - rest.length = c.length := by simp
  rw [htake, hn]
  exact ⟨rfl, rfl, by simp at hlt; omega⟩

/-! ## 1. Read-Slice Cursor (`SliceCursorOwn`), Window (`SliceWindowOwn`), & Memory Cursor Cells -/

/-- Remaining byte-slice cursor `[curPtr, endPtr)` holding fractional/persistent ownership `dq`
    of `rem` within the 48-bit Linux user VA space (`endPtr.toNat ≤ USER_VA_LIMIT`). -/
@[expose] def SliceCursorOwn (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) : SepProp :=
  ⌜curPtr.toNat + rem.length = endPtr.toNat ∧ endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
    ptsTo curPtr dq rem

instance sepPersistent_sliceCursorOwn_discarded (curPtr endPtr : BitVec 64)
    (rem : List (BitVec 8)) :
    SepPersistent (SliceCursorOwn curPtr endPtr .discarded rem) := by
  unfold SliceCursorOwn
  infer_instance

/-- Full-buffer prefix+remaining window `[basePtr, curPtr) ++ [curPtr, endPtr)` keeping
    `ptsTo basePtr dq (consumed ++ rem)` intact as a single byte slice so callers can hash or
    verify a MAC / signature over the exact wire bytes after decoding. -/
@[expose] def SliceWindowOwn (basePtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (consumed rem : List (BitVec 8)) : SepProp :=
  ⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
    curPtr.toNat + rem.length = endPtr.toNat ∧
    endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
    ptsTo basePtr dq (consumed ++ rem)

instance sepPersistent_sliceWindowOwn_discarded (basePtr curPtr endPtr : BitVec 64)
    (consumed rem : List (BitVec 8)) :
    SepPersistent (SliceWindowOwn basePtr curPtr endPtr .discarded consumed rem) := by
  unfold SliceWindowOwn
  infer_instance

/-- Memory layout of a 16-byte mutable byte-slice cursor cell in memory:
    - `.ptrLen`: Rust `&mut &[u8]` fat reference `(curPtr, rem.length)` (`16` bytes LE), as
      mutated by `prost::encoding::decode_varint(buf: &mut &[u8])`.
    - `.ptrEnd`: Iterator-style `[curPtr, endPtr)` pair `(curPtr, endPtr)` (`16` bytes LE). -/
inductive CursorCellLayout where
  | ptrLen
  | ptrEnd
  deriving DecidableEq, Repr, Inhabited

/-- Memory-backed Rust `&mut &[u8]` fat-pointer cell `(curPtr, rem.length)` at `cellAddr` paired
    with `SliceCursorOwn curPtr endPtr dq rem`. -/
@[expose] def RustSliceRefCellOwn (cellAddr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) : SepProp :=
  ptsTo cellAddr .full (Arm64.leBytes64 curPtr ++ Arm64.leBytes64 (BitVec.ofNat 64 rem.length)) ∗
    SliceCursorOwn curPtr endPtr dq rem

/-- Memory-backed `[curPtr, endPtr)` pointer-pair cell at `cellAddr` paired with
    `SliceCursorOwn curPtr endPtr dq rem`. -/
@[expose] def PtrEndCellOwn (cellAddr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) : SepProp :=
  ptsTo cellAddr .full (Arm64.leBytes64 curPtr ++ Arm64.leBytes64 endPtr) ∗
    SliceCursorOwn curPtr endPtr dq rem

/-- Default `&mut &[u8]` (`[ptr, len]`) cursor cell ownership (`RustSliceRefCellOwn`). -/
@[expose] def CursorCellOwn (cellAddr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) : SepProp :=
  RustSliceRefCellOwn cellAddr curPtr endPtr dq rem

/-- Layout-parameterized 16-byte cursor cell ownership (`.ptrLen` vs. `.ptrEnd`). -/
@[expose] def CursorCellByLayout (layout : CursorCellLayout)
    (cellAddr curPtr endPtr : BitVec 64) (dq : Dfrac) (rem : List (BitVec 8)) : SepProp :=
  match layout with
  | .ptrLen => RustSliceRefCellOwn cellAddr curPtr endPtr dq rem
  | .ptrEnd => PtrEndCellOwn cellAddr curPtr endPtr dq rem

/-- Pure pointer-equality characterization of cursor exhaustion (`curPtr = endPtr ↔ rem = []`). -/
theorem cursor_ptr_eq_end_iff {curPtr endPtr : BitVec 64} {rem : List (BitVec 8)}
    (hinv : curPtr.toNat + rem.length = endPtr.toNat) :
    curPtr = endPtr ↔ rem = [] := by
  constructor
  · intro heq
    subst heq
    cases rem with
    | nil => rfl
    | cons _ _ => simp at hinv
  · intro hnil
    subst hnil
    simp only [List.length_nil, Nat.add_zero] at hinv
    exact BitVec.eq_of_toNat_eq hinv

/-- Extract `curPtr = endPtr ↔ rem = []` from `SliceCursorOwn`. -/
theorem SliceCursorOwn.empty_iff (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) :
    SliceCursorOwn curPtr endPtr dq rem ⊢
      (⌜curPtr = endPtr ↔ rem = []⌝ ∗ SliceCursorOwn curPtr endPtr dq rem) := by
  unfold SliceCursorOwn
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨hinv, hva⟩
  exact pure_sepConj_intro_left (cursor_ptr_eq_end_iff hinv)
    (pure_sepConj_intro_left ⟨hinv, hva⟩ Entails.rfl)

@[simp]
theorem SliceCursorOwn.nil_eq (curPtr endPtr : BitVec 64) (dq : Dfrac) :
    SliceCursorOwn curPtr endPtr dq [] =
      ⌜curPtr = endPtr ∧ endPtr.toNat ≤ USER_VA_LIMIT⌝ := by
  unfold SliceCursorOwn
  rw [ptsTo_nil, sepConj_emp]
  apply Entails.antisymm
  · exact pure_elim fun ⟨hinv, hva⟩ =>
      pure_intro ⟨BitVec.eq_of_toNat_eq (by simpa using hinv), hva⟩
  · exact pure_elim fun ⟨heq, hva⟩ => by
      subst heq
      exact pure_intro ⟨by simp, hva⟩

/-- Propositional equality splitting `SliceCursorOwn` across `pref ++ rest`. -/
theorem SliceCursorOwn.advance_eq (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (pref rest : List (BitVec 8)) :
    SliceCursorOwn curPtr endPtr dq (pref ++ rest) =
      (⌜curPtr.toNat + pref.length ≤ endPtr.toNat⌝ ∗
        ptsTo curPtr dq pref ∗
        SliceCursorOwn (curPtr + BitVec.ofNat 64 pref.length) endPtr dq rest) := by
  unfold SliceCursorOwn
  have hva_bound : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  apply Entails.antisymm
  · apply pure_sepConj_elim_left
    intro h
    rcases h with ⟨hinv, hva⟩
    simp only [List.length_append] at hinv
    have hle_end : curPtr.toNat + pref.length ≤ endPtr.toNat := by omega
    have hsplit_len : pref.length + rest.length ≤ 2 ^ 64 := by omega
    have hmid_toNat :
        (curPtr + BitVec.ofNat 64 pref.length).toNat = curPtr.toNat + pref.length :=
      bv64_toNat_add_of_le_userVa (by omega)
    rw [ptsTo_append hsplit_len]
    refine pure_sepConj_intro_left hle_end ?_
    exact sepConj_mono_right (ptsTo curPtr dq pref)
      (pure_sepConj_intro_left ⟨by omega, hva⟩ Entails.rfl)
  · apply pure_sepConj_elim_left
    intro hle_end
    have hcomm :
        (ptsTo curPtr dq pref ∗
          (⌜(curPtr + BitVec.ofNat 64 pref.length).toNat + rest.length = endPtr.toNat ∧
              endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
            ptsTo (curPtr + BitVec.ofNat 64 pref.length) dq rest)) =
        (⌜(curPtr + BitVec.ofNat 64 pref.length).toNat + rest.length = endPtr.toNat ∧
            endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          (ptsTo curPtr dq pref ∗
            ptsTo (curPtr + BitVec.ofNat 64 pref.length) dq rest)) := by
      ac_rfl
    rw [hcomm]
    apply pure_sepConj_elim_left
    intro h
    rcases h with ⟨hinv_rest, hva⟩
    have hmid_toNat :
        (curPtr + BitVec.ofNat 64 pref.length).toNat = curPtr.toNat + pref.length :=
      bv64_toNat_add_of_le_userVa (by omega)
    have hsplit_len : pref.length + rest.length ≤ 2 ^ 64 := by omega
    rw [← ptsTo_append hsplit_len]
    exact pure_sepConj_intro_left ⟨by simp [List.length_append]; omega, hva⟩ Entails.rfl

/-- Advance `SliceCursorOwn` across `rem = pref ++ rest`, separating `ptsTo curPtr dq pref` from
    `SliceCursorOwn (curPtr + BitVec.ofNat 64 pref.length) endPtr dq rest`. -/
theorem SliceCursorOwn.advance {curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rem pref rest : List (BitVec 8)} (hrem : rem = pref ++ rest) :
    SliceCursorOwn curPtr endPtr dq rem ⊢
      (⌜curPtr.toNat + pref.length ≤ endPtr.toNat⌝ ∗
        ptsTo curPtr dq pref ∗
        SliceCursorOwn (curPtr + BitVec.ofNat 64 pref.length) endPtr dq rest) := by
  subst hrem
  exact Entails.of_eq (SliceCursorOwn.advance_eq curPtr endPtr dq pref rest)

/-- Rejoin a separated prefix `ptsTo curPtr dq pref` with `SliceCursorOwn (curPtr + pref.length) endPtr dq rest`. -/
theorem SliceCursorOwn.rejoin {curPtr endPtr : BitVec 64} {dq : Dfrac}
    (pref rest : List (BitVec 8)) :
    (⌜curPtr.toNat + pref.length ≤ endPtr.toNat⌝ ∗
      ptsTo curPtr dq pref ∗
      SliceCursorOwn (curPtr + BitVec.ofNat 64 pref.length) endPtr dq rest) ⊢
      SliceCursorOwn curPtr endPtr dq (pref ++ rest) :=
  Entails.of_eq (SliceCursorOwn.advance_eq curPtr endPtr dq pref rest).symm

/-- Extract the head byte `ptsTo curPtr dq [b]` and strict bound `curPtr < endPtr` when
    `rem = b :: rest`. -/
theorem SliceCursorOwn.peek_byte {curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rem : List (BitVec 8)} {b : BitVec 8} {rest : List (BitVec 8)}
    (hrem : rem = b :: rest) :
    SliceCursorOwn curPtr endPtr dq rem ⊢
      (⌜curPtr < endPtr ∧ curPtr.toNat + 1 ≤ endPtr.toNat⌝ ∗
        ptsTo curPtr dq [b] ∗
        SliceCursorOwn (curPtr + 1#64) endPtr dq rest) := by
  subst hrem
  have hadv := SliceCursorOwn.advance (curPtr := curPtr) (endPtr := endPtr) (dq := dq)
    (rem := b :: rest) (pref := [b]) (rest := rest) rfl
  refine Entails.trans hadv ?_
  apply pure_sepConj_elim_left
  intro hle
  simp only [List.length_singleton] at hle
  have hlt : curPtr < endPtr := by
    rw [BitVec.lt_def]
    omega
  exact pure_sepConj_intro_left ⟨hlt, hle⟩ Entails.rfl

/-- Put back a peeked head byte `ptsTo curPtr dq [b]` into `SliceCursorOwn curPtr endPtr dq (b :: rest)`. -/
theorem SliceCursorOwn.unpeek_byte {curPtr endPtr : BitVec 64} {dq : Dfrac}
    (b : BitVec 8) (rest : List (BitVec 8)) :
    (⌜curPtr.toNat + 1 ≤ endPtr.toNat⌝ ∗
      ptsTo curPtr dq [b] ∗
      SliceCursorOwn (curPtr + 1#64) endPtr dq rest) ⊢
      SliceCursorOwn curPtr endPtr dq (b :: rest) :=
  SliceCursorOwn.rejoin [b] rest

/-- Propositional equality between `SliceWindowOwn basePtr basePtr endPtr dq [] buf` and
    `SliceCursorOwn basePtr endPtr dq buf`. -/
theorem SliceWindowOwn.init_eq (basePtr endPtr : BitVec 64) (dq : Dfrac)
    (buf : List (BitVec 8)) :
    SliceWindowOwn basePtr basePtr endPtr dq [] buf =
      SliceCursorOwn basePtr endPtr dq buf := by
  unfold SliceWindowOwn SliceCursorOwn
  simp

/-- Initialize a raw-wire window `SliceWindowOwn` at the start of `buf` (`consumed = []`). -/
theorem SliceWindowOwn.init (basePtr endPtr : BitVec 64) (dq : Dfrac)
    (buf : List (BitVec 8)) :
    SliceCursorOwn basePtr endPtr dq buf ⊢
      SliceWindowOwn basePtr basePtr endPtr dq [] buf :=
  Entails.of_eq (SliceWindowOwn.init_eq basePtr endPtr dq buf).symm

/-- Split `SliceWindowOwn` into its consumed prefix `ptsTo basePtr dq consumed` and active
    `SliceCursorOwn curPtr endPtr dq rem`. -/
theorem SliceWindowOwn.split_cursor (basePtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (consumed rem : List (BitVec 8)) :
    SliceWindowOwn basePtr curPtr endPtr dq consumed rem =
      (⌜basePtr.toNat + consumed.length = curPtr.toNat⌝ ∗
        ptsTo basePtr dq consumed ∗
        SliceCursorOwn curPtr endPtr dq rem) := by
  unfold SliceWindowOwn SliceCursorOwn
  have hva_bound : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  apply Entails.antisymm
  · apply pure_sepConj_elim_left
    intro h
    rcases h with ⟨hbase, hcur, hva⟩
    have hsplit : consumed.length + rem.length ≤ 2 ^ 64 := by omega
    have hptr : basePtr + BitVec.ofNat 64 consumed.length = curPtr :=
      bv64_add_ofNat_eq_of_toNat hbase
    rw [ptsTo_append hsplit, hptr]
    refine pure_sepConj_intro_left hbase ?_
    exact sepConj_mono_right (ptsTo basePtr dq consumed)
      (pure_sepConj_intro_left ⟨hcur, hva⟩ Entails.rfl)
  · apply pure_sepConj_elim_left
    intro hbase
    have hcomm :
        (ptsTo basePtr dq consumed ∗
          (⌜curPtr.toNat + rem.length = endPtr.toNat ∧ endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
            ptsTo curPtr dq rem)) =
        (⌜curPtr.toNat + rem.length = endPtr.toNat ∧ endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          (ptsTo basePtr dq consumed ∗ ptsTo curPtr dq rem)) := by
      ac_rfl
    rw [hcomm]
    apply pure_sepConj_elim_left
    intro h
    rcases h with ⟨hcur, hva⟩
    have hsplit : consumed.length + rem.length ≤ 2 ^ 64 := by omega
    have hptr : basePtr + BitVec.ofNat 64 consumed.length = curPtr :=
      bv64_add_ofNat_eq_of_toNat hbase
    have hpts_eq :
        (ptsTo basePtr dq consumed ∗ ptsTo curPtr dq rem) =
          ptsTo basePtr dq (consumed ++ rem) := by
      rw [← hptr, ← ptsTo_append hsplit]
    rw [hpts_eq]
    exact pure_sepConj_intro_left ⟨hbase, hcur, hva⟩ Entails.rfl

/-- Recombine `ptsTo basePtr dq consumed` and `SliceCursorOwn curPtr endPtr dq rem` back into
    `SliceWindowOwn basePtr curPtr endPtr dq consumed rem`. -/
theorem SliceWindowOwn.join_cursor (basePtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (consumed rem : List (BitVec 8)) :
    (⌜basePtr.toNat + consumed.length = curPtr.toNat⌝ ∗
      ptsTo basePtr dq consumed ∗
      SliceCursorOwn curPtr endPtr dq rem) ⊢
      SliceWindowOwn basePtr curPtr endPtr dq consumed rem :=
  Entails.of_eq (SliceWindowOwn.split_cursor basePtr curPtr endPtr dq consumed rem).symm

/-- Rejoin `ptsTo basePtr dq consumed`, newly consumed `ptsTo curPtr dq taken`, and remaining
    `SliceCursorOwn (curPtr + taken.length) endPtr dq rest` into `SliceWindowOwn`. -/
theorem SliceWindowOwn.rejoin_step {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {consumed rem taken rest : List (BitVec 8)}
    (hbase : basePtr.toNat + consumed.length = curPtr.toNat)
    (hcur : curPtr.toNat + rem.length = endPtr.toNat)
    (hva : endPtr.toNat ≤ USER_VA_LIMIT)
    (hrem : rem = taken ++ rest) :
    (ptsTo basePtr dq consumed ∗
      ptsTo curPtr dq taken ∗
      SliceCursorOwn (curPtr + BitVec.ofNat 64 taken.length) endPtr dq rest) ⊢
      SliceWindowOwn basePtr (curPtr + BitVec.ofNat 64 taken.length) endPtr dq
        (consumed ++ taken) rest := by
  subst hrem
  simp only [List.length_append] at hcur
  have hva_bound : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have h1 : taken.length + rest.length ≤ 2 ^ 64 := by omega
  have h2 : consumed.length + (taken.length + rest.length) ≤ 2 ^ 64 := by omega
  have hptr : basePtr + BitVec.ofNat 64 consumed.length = curPtr :=
    bv64_add_ofNat_eq_of_toNat hbase
  have hnext :
      (curPtr + BitVec.ofNat 64 taken.length).toNat = curPtr.toNat + taken.length :=
    bv64_toNat_add_of_le_userVa (by omega)
  unfold SliceCursorOwn SliceWindowOwn
  refine Entails.trans
    (sepConj_mono_right (ptsTo basePtr dq consumed)
      (sepConj_mono_right (ptsTo curPtr dq taken) (sepConj_elim_right _ _))) ?_
  have hpts_merge :
      (ptsTo basePtr dq consumed ∗
        (ptsTo curPtr dq taken ∗ ptsTo (curPtr + BitVec.ofNat 64 taken.length) dq rest)) =
        ptsTo basePtr dq ((consumed ++ taken) ++ rest) := by
    rw [← ptsTo_append h1, ← hptr, ← ptsTo_append (by simp [List.length_append]; omega),
        ← List.append_assoc]
  rw [hpts_merge]
  exact pure_sepConj_intro_left ⟨by simp [List.length_append]; omega, by omega, hva⟩ Entails.rfl

/-- Advance `SliceWindowOwn` across `rem = taken ++ rest`, growing `consumed` to
    `consumed ++ taken` while preserving `(consumed ++ taken) ++ rest = consumed ++ rem`
    and the underlying `ptsTo basePtr dq fullWireBytes` assertion. -/
theorem SliceWindowOwn.advance {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {consumed rem taken rest : List (BitVec 8)} (hrem : rem = taken ++ rest) :
    SliceWindowOwn basePtr curPtr endPtr dq consumed rem ⊢
      (⌜(consumed ++ taken) ++ rest = consumed ++ rem ∧
          curPtr.toNat + taken.length ≤ endPtr.toNat⌝ ∗
        SliceWindowOwn basePtr (curPtr + BitVec.ofNat 64 taken.length) endPtr dq
          (consumed ++ taken) rest) := by
  subst hrem
  unfold SliceWindowOwn
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨hbase, hcur, hva⟩
  simp only [List.length_append] at hcur
  have hle : curPtr.toNat + taken.length ≤ endPtr.toNat := by omega
  have hnext_toNat :
      (curPtr + BitVec.ofNat 64 taken.length).toNat = curPtr.toNat + taken.length :=
    bv64_toNat_add_of_le_userVa (by omega)
  have hassoc : (consumed ++ taken) ++ rest = consumed ++ (taken ++ rest) :=
    List.append_assoc consumed taken rest
  refine pure_sepConj_intro_left ⟨hassoc, hle⟩ ?_
  rw [hassoc]
  exact pure_sepConj_intro_left ⟨by simp [List.length_append]; omega, by omega, hva⟩ Entails.rfl

/-- Recover the intact full-buffer `ptsTo basePtr dq fullWireBytes` from `SliceWindowOwn` at any
    cursor position (`fullWireBytes = consumed ++ rem`). -/
theorem SliceWindowOwn.finish {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {consumed rem fullWireBytes : List (BitVec 8)}
    (hfull : fullWireBytes = consumed ++ rem) :
    SliceWindowOwn basePtr curPtr endPtr dq consumed rem ⊢
      (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
          curPtr.toNat + rem.length = endPtr.toNat ∧
          basePtr.toNat + fullWireBytes.length = endPtr.toNat ∧
          endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
        ptsTo basePtr dq fullWireBytes) := by
  subst hfull
  unfold SliceWindowOwn
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨hbase, hcur, hva⟩
  exact pure_sepConj_intro_left
    ⟨hbase, hcur, by simp [List.length_append]; omega, hva⟩ Entails.rfl

/-- Recover `ptsTo basePtr dq fullWireBytes` when `SliceWindowOwn` reaches `endPtr` (`rem = []`). -/
theorem SliceWindowOwn.finish_eof (basePtr endPtr : BitVec 64) (dq : Dfrac)
    (fullWireBytes : List (BitVec 8)) :
    SliceWindowOwn basePtr endPtr endPtr dq fullWireBytes [] ⊢
      (⌜basePtr.toNat + fullWireBytes.length = endPtr.toNat ∧
          endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
        ptsTo basePtr dq fullWireBytes) := by
  unfold SliceWindowOwn
  rw [List.append_nil]
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨hbase, _, hva⟩
  exact pure_sepConj_intro_left ⟨hbase, hva⟩ Entails.rfl

/-! ### Sub-Slice Carving & Rejoining for Length-Delimited Records (`decodeLenDelim`) -/

/-- Carve a bounded sub-cursor `[curPtr, curPtr + fieldLen)` for nested length-delimited record
    decoding alongside the outer tail cursor `[curPtr + fieldLen, endPtr)`. -/
theorem SliceCursorOwn.carve_subslice {curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rem payload outerRest : List (BitVec 8)} {fieldLen : Nat}
    (hrem : rem = payload ++ outerRest) (hlen : payload.length = fieldLen) :
    SliceCursorOwn curPtr endPtr dq rem ⊢
      (SliceCursorOwn curPtr (curPtr + BitVec.ofNat 64 fieldLen) dq payload ∗
        SliceCursorOwn (curPtr + BitVec.ofNat 64 fieldLen) endPtr dq outerRest) := by
  subst hrem; subst hlen
  refine Entails.trans (SliceCursorOwn.advance rfl) ?_
  apply pure_sepConj_elim_left
  intro hle
  unfold SliceCursorOwn
  have hcomm :
      (ptsTo curPtr dq payload ∗
        (⌜(curPtr + BitVec.ofNat 64 payload.length).toNat + outerRest.length = endPtr.toNat ∧
            endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          ptsTo (curPtr + BitVec.ofNat 64 payload.length) dq outerRest)) =
      (⌜(curPtr + BitVec.ofNat 64 payload.length).toNat + outerRest.length = endPtr.toNat ∧
          endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
        (ptsTo curPtr dq payload ∗
          ptsTo (curPtr + BitVec.ofNat 64 payload.length) dq outerRest)) := by
    ac_rfl
  rw [hcomm]
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨htail, hva⟩
  have hmid :
      (curPtr + BitVec.ofNat 64 payload.length).toNat = curPtr.toNat + payload.length :=
    bv64_toNat_add_of_le_userVa (by omega)
  have hsub_va : (curPtr + BitVec.ofNat 64 payload.length).toNat ≤ USER_VA_LIMIT := by omega
  exact sepConj_mono
    (pure_sepConj_intro_left ⟨hmid.symm, hsub_va⟩ Entails.rfl)
    (pure_sepConj_intro_left ⟨htail, hva⟩ Entails.rfl)

/-- Rejoin a nested sub-cursor `[curPtr, curPtr + payload.length)` with the outer tail cursor
    `[curPtr + payload.length, endPtr)`. -/
theorem SliceCursorOwn.rejoin_subslice {curPtr endPtr : BitVec 64} {dq : Dfrac}
    (payload outerRest : List (BitVec 8)) :
    (SliceCursorOwn curPtr (curPtr + BitVec.ofNat 64 payload.length) dq payload ∗
      SliceCursorOwn (curPtr + BitVec.ofNat 64 payload.length) endPtr dq outerRest) ⊢
      SliceCursorOwn curPtr endPtr dq (payload ++ outerRest) := by
  have hdrop_left :
      SliceCursorOwn curPtr (curPtr + BitVec.ofNat 64 payload.length) dq payload ⊢
        (⌜curPtr.toNat + payload.length = (curPtr + BitVec.ofNat 64 payload.length).toNat⌝ ∗
          ptsTo curPtr dq payload) := by
    unfold SliceCursorOwn
    apply pure_sepConj_elim_left
    intro h
    exact pure_sepConj_intro_left h.1 Entails.rfl
  refine Entails.trans (sepConj_mono_left _ hdrop_left) ?_
  rw [sepConj_assoc]
  apply pure_sepConj_elim_left
  intro hmid
  unfold SliceCursorOwn
  have hc :
      (ptsTo curPtr dq payload ∗
        (⌜(curPtr + BitVec.ofNat 64 payload.length).toNat + outerRest.length = endPtr.toNat ∧
            endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          ptsTo (curPtr + BitVec.ofNat 64 payload.length) dq outerRest)) =
      (⌜(curPtr + BitVec.ofNat 64 payload.length).toNat + outerRest.length = endPtr.toNat ∧
          endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
        (ptsTo curPtr dq payload ∗
          ptsTo (curPtr + BitVec.ofNat 64 payload.length) dq outerRest)) := by
    ac_rfl
  rw [hc]
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨htail, hva⟩
  have hva_bound : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hsplit : payload.length + outerRest.length ≤ 2 ^ 64 := by omega
  rw [← ptsTo_append hsplit]
  exact pure_sepConj_intro_left ⟨by simp [List.length_append]; omega, hva⟩ Entails.rfl

/-- Carve a nested `SliceWindowOwn` over `[curPtr, curPtr + fieldLen)` from an outer
    `SliceWindowOwn`, preserving `ptsTo basePtr dq consumed` and outer tail `[curPtr + fieldLen, endPtr)`. -/
theorem SliceWindowOwn.carve_subslice {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {consumed rem payload outerRest : List (BitVec 8)} {fieldLen : Nat}
    (hrem : rem = payload ++ outerRest) (hlen : payload.length = fieldLen) :
    SliceWindowOwn basePtr curPtr endPtr dq consumed rem ⊢
      (⌜basePtr.toNat + consumed.length = curPtr.toNat⌝ ∗
        ptsTo basePtr dq consumed ∗
        SliceWindowOwn curPtr curPtr (curPtr + BitVec.ofNat 64 fieldLen) dq [] payload ∗
        SliceCursorOwn (curPtr + BitVec.ofNat 64 fieldLen) endPtr dq outerRest) := by
  rw [SliceWindowOwn.split_cursor]
  apply pure_sepConj_elim_left
  intro hbase
  refine pure_sepConj_intro_left hbase ?_
  refine sepConj_mono_right (ptsTo basePtr dq consumed) ?_
  rw [SliceWindowOwn.init_eq]
  exact SliceCursorOwn.carve_subslice hrem hlen

/-- Rejoin a completed (or partially advanced) nested `SliceWindowOwn` over `[curPtr, curPtr + payload.length)`
    with `ptsTo basePtr dq consumed` and outer tail `SliceCursorOwn (curPtr + payload.length) endPtr dq outerRest`
    into `SliceWindowOwn basePtr (curPtr + payload.length) endPtr dq (consumed ++ payload) outerRest`. -/
theorem SliceWindowOwn.rejoin_subslice {basePtr curPtr innerCur endPtr : BitVec 64} {dq : Dfrac}
    {consumed innerConsumed innerRem payload outerRest : List (BitVec 8)}
    (hpay : innerConsumed ++ innerRem = payload) :
    (⌜basePtr.toNat + consumed.length = curPtr.toNat⌝ ∗
      ptsTo basePtr dq consumed ∗
      SliceWindowOwn curPtr innerCur (curPtr + BitVec.ofNat 64 payload.length)
        dq innerConsumed innerRem ∗
      SliceCursorOwn (curPtr + BitVec.ofNat 64 payload.length) endPtr dq outerRest) ⊢
      SliceWindowOwn basePtr (curPtr + BitVec.ofNat 64 payload.length) endPtr dq
        (consumed ++ payload) outerRest := by
  have hwin_to_cur :
      SliceWindowOwn curPtr innerCur (curPtr + BitVec.ofNat 64 payload.length)
        dq innerConsumed innerRem ⊢
      SliceCursorOwn curPtr (curPtr + BitVec.ofNat 64 payload.length) dq payload := by
    unfold SliceWindowOwn SliceCursorOwn
    subst hpay
    apply pure_sepConj_elim_left
    intro h
    rcases h with ⟨h1, h2, hva⟩
    exact pure_sepConj_intro_left ⟨by simp [List.length_append]; omega, hva⟩ Entails.rfl
  apply pure_sepConj_elim_left
  intro hbase
  have step1 :
      (ptsTo basePtr dq consumed ∗
        (SliceWindowOwn curPtr innerCur (curPtr + BitVec.ofNat 64 payload.length)
          dq innerConsumed innerRem ∗
        SliceCursorOwn (curPtr + BitVec.ofNat 64 payload.length) endPtr dq outerRest)) ⊢
      (ptsTo basePtr dq consumed ∗
        SliceCursorOwn curPtr endPtr dq (payload ++ outerRest)) := by
    refine sepConj_mono_right (ptsTo basePtr dq consumed) ?_
    exact Entails.trans (sepConj_mono_left _ hwin_to_cur)
      (SliceCursorOwn.rejoin_subslice payload outerRest)
  have hjoin :
      (ptsTo basePtr dq consumed ∗
        SliceCursorOwn curPtr endPtr dq (payload ++ outerRest)) ⊢
      SliceWindowOwn basePtr curPtr endPtr dq consumed (payload ++ outerRest) := by
    refine Entails.trans ?_
      (SliceWindowOwn.join_cursor basePtr curPtr endPtr dq consumed (payload ++ outerRest))
    exact pure_sepConj_intro_left hbase Entails.rfl
  refine Entails.trans step1 (Entails.trans hjoin ?_)
  refine Entails.trans (SliceWindowOwn.advance rfl) ?_
  exact pure_sepConj_elim_left fun _ => Entails.rfl

/-- Split `RustSliceRefCellOwn` into paired `ptsToU64` fields (`curPtr` at `+0`, `rem.length` at `+8`). -/
theorem RustSliceRefCellOwn.split_u64 (cellAddr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) :
    RustSliceRefCellOwn cellAddr curPtr endPtr dq rem =
      (ptsToU64 cellAddr .full curPtr ∗
        ptsToU64 (cellAddr + 8#64) .full (BitVec.ofNat 64 rem.length) ∗
        SliceCursorOwn curPtr endPtr dq rem) := by
  unfold RustSliceRefCellOwn ptsToU64
  have h16 : (Arm64.leBytes64 curPtr).length +
      (Arm64.leBytes64 (BitVec.ofNat 64 rem.length)).length ≤ 2 ^ 64 := by simp
  rw [ptsTo_append h16, length_leBytes64]
  ac_rfl

/-- Split `PtrEndCellOwn` into paired `ptsToU64` fields (`curPtr` at `+0`, `endPtr` at `+8`). -/
theorem PtrEndCellOwn.split_u64 (cellAddr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) :
    PtrEndCellOwn cellAddr curPtr endPtr dq rem =
      (ptsToU64 cellAddr .full curPtr ∗
        ptsToU64 (cellAddr + 8#64) .full endPtr ∗
        SliceCursorOwn curPtr endPtr dq rem) := by
  unfold PtrEndCellOwn ptsToU64
  have h16 : (Arm64.leBytes64 curPtr).length + (Arm64.leBytes64 endPtr).length ≤ 2 ^ 64 := by simp
  rw [ptsTo_append h16, length_leBytes64]
  ac_rfl

/-! ## 2. Write-Buffer Cursor (`BufMutSliceOwn`) & `Vec<u8>` Output Buffer (`VecBufMutOwn`) -/

/-- Mutable output byte-buffer cursor over `[basePtr, basePtr + cap)` with `written` bytes
    initialized and `cap - written.length` uninitialized spare capacity. -/
@[expose] def BufMutSliceOwn (basePtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) : SepProp :=
  ⌜written.length ≤ cap ∧ basePtr.toNat + cap ≤ USER_VA_LIMIT⌝ ∗
    ptsTo basePtr .full written ∗
    ptsToUninit (basePtr + BitVec.ofNat 64 written.length) (cap - written.length)

/-- Tagged length-delimited field wire encoding: canonical key `encodeKey tag .lengthDelimited`
    followed by `encodeLenDelim payload` (`encodeVarint payload.length ++ payload`). -/
@[expose] def encodeTaggedLenDelim (tag : UInt32) (payload : List (BitVec 8)) :
    List (BitVec 8) :=
  encodeKey tag .lengthDelimited ++ encodeLenDelim payload

/-- Initialize `BufMutSliceOwn basePtr [] cap` from an uninitialized buffer `ptsToUninit basePtr cap`. -/
theorem BufMutSliceOwn.init {basePtr : BitVec 64} {cap : Nat}
    (hva : basePtr.toNat + cap ≤ USER_VA_LIMIT) :
    ptsToUninit basePtr cap ⊢ BufMutSliceOwn basePtr [] cap := by
  unfold BufMutSliceOwn
  simp only [List.length_nil, Nat.zero_le, true_and, ptsTo_nil, emp_sepConj,
    BitVec.add_zero, Nat.sub_zero]
  exact pure_sepConj_intro_left hva Entails.rfl

/-- Unpack `BufMutSliceOwn` into `ptsTo basePtr .full written`, spare `ptsToUninit`, and bounds. -/
theorem BufMutSliceOwn.finish (basePtr : BitVec 64) (written : List (BitVec 8)) (cap : Nat) :
    BufMutSliceOwn basePtr written cap ⊢
      (⌜written.length ≤ cap ∧ basePtr.toNat + cap ≤ USER_VA_LIMIT⌝ ∗
        ptsTo basePtr .full written ∗
        ptsToUninit (basePtr + BitVec.ofNat 64 written.length) (cap - written.length)) :=
  Entails.rfl

/-- Commit a newly written `chunk` at `basePtr + written.length` into `BufMutSliceOwn`. -/
theorem BufMutSliceOwn.commit_slice {basePtr : BitVec 64} {written chunk : List (BitVec 8)}
    {cap : Nat}
    (hcap : written.length + chunk.length ≤ cap)
    (hva : basePtr.toNat + cap ≤ USER_VA_LIMIT) :
    (ptsTo basePtr .full written ∗
      ptsTo (basePtr + BitVec.ofNat 64 written.length) .full chunk ∗
      ptsToUninit (basePtr + BitVec.ofNat 64 (written.length + chunk.length))
        (cap - (written.length + chunk.length))) ⊢
      BufMutSliceOwn basePtr (written ++ chunk) cap := by
  unfold BufMutSliceOwn
  have hva_bound : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hsplit : written.length + chunk.length ≤ 2 ^ 64 := by omega
  rw [← sepConj_assoc, ← ptsTo_append hsplit]
  simp only [List.length_append]
  exact pure_sepConj_intro_left ⟨hcap, hva⟩ Entails.rfl

/-- Carve `chunk.length` uninitialized bytes at `basePtr + written.length` with a closing wand
    producing `BufMutSliceOwn basePtr (written ++ chunk) cap` and exact remaining capacity
    `cap - (written.length + chunk.length)`. -/
theorem BufMutSliceOwn.put_slice {basePtr : BitVec 64} {written : List (BitVec 8)} {cap : Nat}
    (chunk : List (BitVec 8)) (hcap : written.length + chunk.length ≤ cap) :
    BufMutSliceOwn basePtr written cap ⊢
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) chunk.length ∗
        (ptsTo (basePtr + BitVec.ofNat 64 written.length) .full chunk -∗
          (⌜(written ++ chunk).length = written.length + chunk.length ∧
              cap - (written ++ chunk).length = cap - (written.length + chunk.length)⌝ ∗
            BufMutSliceOwn basePtr (written ++ chunk) cap))) := by
  unfold BufMutSliceOwn
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨_, hva⟩
  have hva_bound : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hrem_eq : cap - written.length = chunk.length + (cap - (written.length + chunk.length)) := by
    omega
  have hrem_bound : chunk.length + (cap - (written.length + chunk.length)) ≤ 2 ^ 64 := by omega
  rw [hrem_eq, ptsToUninit_add hrem_bound, bv64_add_ofNat_add]
  have hcomm :
      (ptsTo basePtr .full written ∗
        (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) chunk.length ∗
          ptsToUninit (basePtr + BitVec.ofNat 64 (written.length + chunk.length))
            (cap - (written.length + chunk.length)))) =
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) chunk.length ∗
        (ptsTo basePtr .full written ∗
          ptsToUninit (basePtr + BitVec.ofNat 64 (written.length + chunk.length))
            (cap - (written.length + chunk.length)))) := by
    ac_rfl
  rw [hcomm]
  refine sepConj_mono_right _ ?_
  apply sepImp_intro
  have hcomm2 :
      ((ptsTo basePtr .full written ∗
          ptsToUninit (basePtr + BitVec.ofNat 64 (written.length + chunk.length))
            (cap - (written.length + chunk.length))) ∗
        ptsTo (basePtr + BitVec.ofNat 64 written.length) .full chunk) =
      (ptsTo basePtr .full written ∗
        ptsTo (basePtr + BitVec.ofNat 64 written.length) .full chunk ∗
        ptsToUninit (basePtr + BitVec.ofNat 64 (written.length + chunk.length))
          (cap - (written.length + chunk.length))) := by
    ac_rfl
  rw [hcomm2]
  have hlen : (written ++ chunk).length = written.length + chunk.length := List.length_append
  refine pure_sepConj_intro_left ⟨hlen, congrArg (cap - ·) hlen⟩ ?_
  exact BufMutSliceOwn.commit_slice hcap hva

/-- Append a single byte `b` (`written ++ [b]`, remaining capacity `cap - (written.length + 1)`). -/
theorem BufMutSliceOwn.put_byte {basePtr : BitVec 64} {written : List (BitVec 8)} {cap : Nat}
    (b : BitVec 8) (hcap : written.length + 1 ≤ cap) :
    BufMutSliceOwn basePtr written cap ⊢
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) 1 ∗
        (ptsTo (basePtr + BitVec.ofNat 64 written.length) .full [b] -∗
          (⌜(written ++ [b]).length = written.length + 1 ∧
              cap - (written ++ [b]).length = cap - (written.length + 1)⌝ ∗
            BufMutSliceOwn basePtr (written ++ [b]) cap))) :=
  BufMutSliceOwn.put_slice [b] hcap

/-- Append a canonical LEB128 varint `encodeVarint v` (`written ++ encodeVarint v`, remaining
    capacity `cap - (written.length + (encodeVarint v).length)`). -/
theorem BufMutSliceOwn.put_varint {basePtr : BitVec 64} {written : List (BitVec 8)} {cap : Nat}
    (v : BitVec 64) (hcap : written.length + (encodeVarint v).length ≤ cap) :
    BufMutSliceOwn basePtr written cap ⊢
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) (encodeVarint v).length ∗
        (ptsTo (basePtr + BitVec.ofNat 64 written.length) .full (encodeVarint v) -∗
          (⌜(written ++ encodeVarint v).length = written.length + (encodeVarint v).length ∧
              cap - (written ++ encodeVarint v).length =
                cap - (written.length + (encodeVarint v).length)⌝ ∗
            BufMutSliceOwn basePtr (written ++ encodeVarint v) cap))) :=
  BufMutSliceOwn.put_slice (encodeVarint v) hcap

/-- Variant of `BufMutSliceOwn.put_varint` requiring only worst-case 10-byte spare capacity
    (`written.length + 10 ≤ cap`). -/
theorem BufMutSliceOwn.put_varint_of_spare10 {basePtr : BitVec 64} {written : List (BitVec 8)}
    {cap : Nat} (v : BitVec 64) (hcap10 : written.length + 10 ≤ cap) :
    BufMutSliceOwn basePtr written cap ⊢
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) (encodeVarint v).length ∗
        (ptsTo (basePtr + BitVec.ofNat 64 written.length) .full (encodeVarint v) -∗
          (⌜(written ++ encodeVarint v).length = written.length + (encodeVarint v).length ∧
              cap - (written ++ encodeVarint v).length =
                cap - (written.length + (encodeVarint v).length)⌝ ∗
            BufMutSliceOwn basePtr (written ++ encodeVarint v) cap))) := by
  have h10 := encodeVarint_length_le_10 v
  exact BufMutSliceOwn.put_varint v (by omega)

/-- Append a Protocol Buffers field key `encodeKey tag wt` (`written ++ encodeKey tag wt`,
    remaining capacity `cap - (written.length + (encodeKey tag wt).length)`). -/
theorem BufMutSliceOwn.put_key {basePtr : BitVec 64} {written : List (BitVec 8)} {cap : Nat}
    (tag : UInt32) (wt : WireType)
    (hcap : written.length + (encodeKey tag wt).length ≤ cap) :
    BufMutSliceOwn basePtr written cap ⊢
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) (encodeKey tag wt).length ∗
        (ptsTo (basePtr + BitVec.ofNat 64 written.length) .full (encodeKey tag wt) -∗
          (⌜(written ++ encodeKey tag wt).length = written.length + (encodeKey tag wt).length ∧
              cap - (written ++ encodeKey tag wt).length =
                cap - (written.length + (encodeKey tag wt).length)⌝ ∗
            BufMutSliceOwn basePtr (written ++ encodeKey tag wt) cap))) :=
  BufMutSliceOwn.put_slice (encodeKey tag wt) hcap

/-- Append a tagged length-delimited field `encodeTaggedLenDelim tag payload`
    (`written ++ encodeKey tag .lengthDelimited ++ encodeLenDelim payload`). -/
theorem BufMutSliceOwn.put_len_delim {basePtr : BitVec 64} {written : List (BitVec 8)} {cap : Nat}
    (tag : UInt32) (payload : List (BitVec 8))
    (hcap : written.length + (encodeTaggedLenDelim tag payload).length ≤ cap) :
    BufMutSliceOwn basePtr written cap ⊢
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length)
          (encodeTaggedLenDelim tag payload).length ∗
        (ptsTo (basePtr + BitVec.ofNat 64 written.length) .full
            (encodeTaggedLenDelim tag payload) -∗
          (⌜(written ++ encodeTaggedLenDelim tag payload).length =
                written.length + (encodeTaggedLenDelim tag payload).length ∧
              cap - (written ++ encodeTaggedLenDelim tag payload).length =
                cap - (written.length + (encodeTaggedLenDelim tag payload).length)⌝ ∗
            BufMutSliceOwn basePtr (written ++ encodeTaggedLenDelim tag payload) cap))) :=
  BufMutSliceOwn.put_slice (encodeTaggedLenDelim tag payload) hcap

/-- Append an untagged length-delimited payload `encodeLenDelim payload`
    (`written ++ encodeLenDelim payload`). -/
theorem BufMutSliceOwn.put_raw_len_delim {basePtr : BitVec 64} {written : List (BitVec 8)}
    {cap : Nat} (payload : List (BitVec 8))
    (hcap : written.length + (encodeLenDelim payload).length ≤ cap) :
    BufMutSliceOwn basePtr written cap ⊢
      (ptsToUninit (basePtr + BitVec.ofNat 64 written.length) (encodeLenDelim payload).length ∗
        (ptsTo (basePtr + BitVec.ofNat 64 written.length) .full (encodeLenDelim payload) -∗
          (⌜(written ++ encodeLenDelim payload).length =
                written.length + (encodeLenDelim payload).length ∧
              cap - (written ++ encodeLenDelim payload).length =
                cap - (written.length + (encodeLenDelim payload).length)⌝ ∗
            BufMutSliceOwn basePtr (written ++ encodeLenDelim payload) cap))) :=
  BufMutSliceOwn.put_slice (encodeLenDelim payload) hcap

/-- 24-byte `Vec<u8>` header layout in memory:
    - `.rustCapPtrLen`: `rustc` `alloc::vec::Vec<u8>` (`cap` at `+0`, `ptr` at `+8`, `len` at `+16`).
    - `.cPtrLenCap`: `repr(C)` buffer header (`ptr` at `+0`, `len` at `+8`, `cap` at `+16`). -/
inductive VecHeaderLayout where
  | rustCapPtrLen
  | cPtrLenCap
  deriving DecidableEq, Repr, Inhabited

/-- 24-byte `Vec<u8>` header scalar fields at `vecAddr`. -/
@[expose] def VecHeaderOwn (layout : VecHeaderLayout) (vecAddr dataPtr : BitVec 64)
    (len cap : Nat) : SepProp :=
  match layout with
  | .rustCapPtrLen =>
      ptsToU64 vecAddr .full (BitVec.ofNat 64 cap) ∗
      ptsToU64 (vecAddr + 8#64) .full dataPtr ∗
      ptsToU64 (vecAddr + 16#64) .full (BitVec.ofNat 64 len)
  | .cPtrLenCap =>
      ptsToU64 vecAddr .full dataPtr ∗
      ptsToU64 (vecAddr + 8#64) .full (BitVec.ofNat 64 len) ∗
      ptsToU64 (vecAddr + 16#64) .full (BitVec.ofNat 64 cap)

/-- Pre-reserved `Vec<u8>` output buffer (`VecHeaderOwn` + `BufMutSliceOwn`). -/
@[expose] def VecBufMutOwn (vecAddr dataPtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) (layout : VecHeaderLayout := .rustCapPtrLen) : SepProp :=
  ⌜vecAddr.toNat + 24 ≤ USER_VA_LIMIT⌝ ∗
    VecHeaderOwn layout vecAddr dataPtr written.length cap ∗
    BufMutSliceOwn dataPtr written cap

/-! ## 3. `VarintLoopInv`, `prost::encoding` `AbiSpec` Templates, & `ProtoDecodeLoopInv` -/

/-! ### 3.1 LEB128 Partial-Accumulator Loop Invariant (`VarintLoopPure` / `VarintLoopInv`) -/

/-- Pure loop invariant relating a partial 7-bit LEB128 accumulator `(acc, shift, i)` across
    `i` consumed bytes (`i ≤ 10`, `shift = 7 * i`, `rem₀ = taken ++ rem`, `taken.length = i`) to
    `Carbon.Pure.Protobuf.decodeVarint rem₀`. -/
@[expose] def VarintLoopPure (rem₀ taken rem : List (BitVec 8))
    (i shift : Nat) (acc : BitVec 64) : Prop :=
  i ≤ 10 ∧
  shift = 7 * i ∧
  taken.length = i ∧
  rem₀ = taken ++ rem ∧
  (if i < 10 then
     decodeVarint rem₀ = decodeVarintLoop (9 - i) shift acc rem
   else
     decodeVarint rem₀ = none)

/-- Spatial LEB128 decoder loop invariant pairing `VarintLoopPure` with `SliceWindowOwn` so raw
    wire bytes `prevConsumed ++ rem₀` stay intact across multi-byte varint loops. -/
@[expose] def VarintLoopInv (basePtr startPtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (prevConsumed rem₀ taken rem : List (BitVec 8))
    (i shift : Nat) (acc : BitVec 64) : SepProp :=
  ⌜startPtr.toNat = basePtr.toNat + prevConsumed.length ∧
    curPtr = startPtr + BitVec.ofNat 64 i ∧
    VarintLoopPure rem₀ taken rem i shift acc⌝ ∗
    SliceWindowOwn basePtr curPtr endPtr dq (prevConsumed ++ taken) rem

/-- Initialize `VarintLoopPure` before reading byte `0` (`i = 0`, `shift = 0`, `acc = 0#64`). -/
theorem VarintLoopPure.init (rem₀ : List (BitVec 8)) :
    VarintLoopPure rem₀ [] rem₀ 0 0 0#64 :=
  ⟨by omega, rfl, rfl, rfl, rfl⟩

/-- Unexpected end-of-slice (`rem = []`) at any `i ≤ 10` implies `decodeVarint rem₀ = none`. -/
theorem VarintLoopPure.eof {rem₀ taken : List (BitVec 8)} {i shift : Nat} {acc : BitVec 64}
    (hinv : VarintLoopPure rem₀ taken [] i shift acc) :
    decodeVarint rem₀ = none := by
  rcases hinv with ⟨hi, _, _, _, heq⟩
  by_cases hlt : i < 10
  · simp only [hlt, ↓reduceIte] at heq
    rw [heq]
    cases h9 : 9 - i <;> rfl
  · simp only [hlt, ↓reduceIte] at heq
    exact heq

/-- Terminating byte `b < 0x80#8` at index `i < 9` completes `decodeVarint rem₀` with
    `acc ||| ((b &&& 0x7f#8).setWidth 64 <<< shift)`. -/
theorem VarintLoopPure.step_done_lt9 {rem₀ taken rest : List (BitVec 8)} {b : BitVec 8}
    {i shift : Nat} {acc : BitVec 64}
    (hinv : VarintLoopPure rem₀ taken (b :: rest) i shift acc)
    (hi : i < 9) (hb : b < 0x80#8) :
    decodeVarint rem₀ =
      some (acc ||| ((b &&& 0x7f#8).setWidth 64 <<< shift), rest) ∧
    rem₀ = (taken ++ [b]) ++ rest ∧
    (taken ++ [b]).length = i + 1 := by
  rcases hinv with ⟨_, _, hlen, hrem₀, heq⟩
  have hlt10 : i < 10 := by omega
  simp only [hlt10, ↓reduceIte] at heq
  obtain ⟨f, hf⟩ : ∃ f, 9 - i = f + 1 := ⟨8 - i, by omega⟩
  rw [hf] at heq
  simp only [decodeVarintLoop, hb, ↓reduceIte] at heq
  exact ⟨heq, by simpa [List.append_assoc] using hrem₀, by simp [hlen]⟩

/-- Continuation byte `¬ (b < 0x80#8)` at index `i < 9` advances `VarintLoopPure` to
    `(i + 1, shift + 7, acc ||| ((b &&& 0x7f#8).setWidth 64 <<< shift))`. -/
theorem VarintLoopPure.step_cont_lt9 {rem₀ taken rest : List (BitVec 8)} {b : BitVec 8}
    {i shift : Nat} {acc : BitVec 64}
    (hinv : VarintLoopPure rem₀ taken (b :: rest) i shift acc)
    (hi : i < 9) (hb : ¬ (b < 0x80#8)) :
    VarintLoopPure rem₀ (taken ++ [b]) rest (i + 1) (shift + 7)
      (acc ||| ((b &&& 0x7f#8).setWidth 64 <<< shift)) := by
  rcases hinv with ⟨_, hsh, hlen, hrem₀, heq⟩
  have hlt10 : i < 10 := by omega
  have hlt10' : i + 1 < 10 := by omega
  simp only [hlt10, ↓reduceIte] at heq
  obtain ⟨f, hf⟩ : ∃ f, 9 - i = f + 1 := ⟨8 - i, by omega⟩
  have hf' : 9 - (i + 1) = f := by omega
  refine ⟨by omega, by omega, by simp [hlen], by simpa [List.append_assoc] using hrem₀, ?_⟩
  simp only [hlt10', ↓reduceIte, hf']
  rw [heq, hf]
  simp [decodeVarintLoop, hb]

/-- Valid 10th byte (`i = 9`, `shift = 63`, `b < 0x02#8`) completes `decodeVarint rem₀`. -/
theorem VarintLoopPure.step_done_9 {rem₀ taken rest : List (BitVec 8)} {b : BitVec 8}
    {shift : Nat} {acc : BitVec 64}
    (hinv : VarintLoopPure rem₀ taken (b :: rest) 9 shift acc)
    (hb : b < 0x02#8) :
    decodeVarint rem₀ =
      some (acc ||| ((b &&& 0x7f#8).setWidth 64 <<< 63), rest) ∧
    acc ||| ((b &&& 0x7f#8).setWidth 64 <<< 63) = acc ||| (b.setWidth 64 <<< 63) ∧
    rem₀ = (taken ++ [b]) ++ rest ∧
    (taken ++ [b]).length = 10 := by
  rcases hinv with ⟨_, hsh, hlen, hrem₀, heq⟩
  subst hsh
  simp only [show (9 : Nat) < 10 by omega, ↓reduceIte, show 9 - 9 = 0 by rfl,
    decodeVarintLoop, hb] at heq
  have hand : b &&& 0x7f#8 = b := by
    have hlt2 : b.toNat < 2 := by simpa [BitVec.lt_def] using hb
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_and]
    change Nat.land b.toNat 127 = b.toNat
    have hb01 : b.toNat = 0 ∨ b.toNat = 1 := by omega
    rcases hb01 with h0 | h1
    · simp [h0]
    · simp [h1]
  exact ⟨heq, by rw [hand], by simpa [List.append_assoc] using hrem₀, by simp [hlen]⟩

/-- Overflowing 10th byte (`i = 9`, `¬ (b < 0x02#8)`) yields `decodeVarint rem₀ = none`. -/
theorem VarintLoopPure.step_err_9 {rem₀ taken rest : List (BitVec 8)} {b : BitVec 8}
    {shift : Nat} {acc : BitVec 64}
    (hinv : VarintLoopPure rem₀ taken (b :: rest) 9 shift acc)
    (hb : ¬ (b < 0x02#8)) :
    decodeVarint rem₀ = none := by
  rcases hinv with ⟨_, hsh, _, _, heq⟩
  subst hsh
  simp only [show (9 : Nat) < 10 by omega, ↓reduceIte, show 9 - 9 = 0 by rfl,
    decodeVarintLoop, hb] at heq
  exact heq

/-- Uniform 10-iteration continuation step at `i = 9` when `¬ (b < 0x80#8)`: transitions to
    `i = 10`, where `VarintLoopPure` records `decodeVarint rem₀ = none`. -/
theorem VarintLoopPure.step_cont_9 {rem₀ taken rest : List (BitVec 8)} {b : BitVec 8}
    {shift : Nat} {acc : BitVec 64}
    (hinv : VarintLoopPure rem₀ taken (b :: rest) 9 shift acc)
    (hb : ¬ (b < 0x80#8)) :
    VarintLoopPure rem₀ (taken ++ [b]) rest 10 (shift + 7)
      (acc ||| ((b &&& 0x7f#8).setWidth 64 <<< shift)) := by
  have hnb2 : ¬ (b < 0x02#8) := by
    intro hlt
    apply hb
    rw [BitVec.lt_def] at hlt ⊢
    change b.toNat < 2 at hlt
    change b.toNat < 128
    omega
  have herr := VarintLoopPure.step_err_9 hinv hnb2
  rcases hinv with ⟨_, hsh, hlen, hrem₀, _⟩
  refine ⟨by omega, by omega, by simp [hlen], by simpa [List.append_assoc] using hrem₀, ?_⟩
  simp [herr]

/-- Initialize `VarintLoopInv` from `SliceWindowOwn` at `curPtr = startPtr`. -/
theorem VarintLoopInv.init {basePtr startPtr endPtr : BitVec 64} {dq : Dfrac}
    {prevConsumed rem₀ : List (BitVec 8)} :
    SliceWindowOwn basePtr startPtr endPtr dq prevConsumed rem₀ ⊢
      VarintLoopInv basePtr startPtr startPtr endPtr dq prevConsumed rem₀ [] rem₀ 0 0 0#64 := by
  unfold VarintLoopInv SliceWindowOwn
  apply pure_sepConj_elim_left
  intro h
  rcases h with ⟨hbase, hcur, hva⟩
  rw [List.append_nil]
  refine pure_sepConj_intro_left ⟨hbase.symm, by simp, VarintLoopPure.init rem₀⟩ ?_
  exact pure_sepConj_intro_left ⟨hbase, hcur, hva⟩ Entails.rfl

/-! ### 3.2 Standard `prost::encoding` Function `AbiSpec` Templates (`FrameX16` / `FrameX30`) -/

/-- AAPCS64 `AbiSpec` for `prost::encoding::decode_varint(buf: &mut &[u8]) -> Result<u64, DecodeError>`:
    - Entry: `rb.x0` points to a 16-byte `&mut &[u8]` slice cell `RustSliceRefCellOwn rb.x0 curPtr endPtr dq rem`.
    - Return (`Option.casesOn` on `decodeVarint rem` for direct `iota` reduction in `sym_call`):
      - `some (val, rest)` (1-byte `< 0x80` fast path and 2..10 byte LEB128 continuation):
        `rb'.x0 = 0#64 ∧ rb'.x1 = val`, separating consumed prefix `ptsTo curPtr dq (rem.take n)`
        (`n = rem.length - rest.length`) from updated `RustSliceRefCellOwn rb.x0 (curPtr + n) endPtr dq rest`.
      - `none` (empty slice, truncated varint, or 10th-byte overflow):
        `rb'.x0 = 1#64` and `rem = errTaken ++ errRest` with `ptsTo curPtr dq errTaken` and
        `RustSliceRefCellOwn rb.x0 (curPtr + errTaken.length) endPtr dq errRest` (no spatial bytes lost). -/
@[expose] def decodeVarintSliceSpec (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => RustSliceRefCellOwn rb.x0 curPtr endPtr dq rem
  post := fun rb rb' =>
    (decodeVarint rem).casesOn
      (⌜rb'.x0 = 1#64⌝ ∗
        ∃ₛ (errTaken errRest : List (BitVec 8)),
          ⌜rem = errTaken ++ errRest⌝ ∗
          ptsTo curPtr dq errTaken ∗
          RustSliceRefCellOwn rb.x0 (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest)
      (fun res =>
        let n := rem.length - res.2.length
        ⌜rb'.x0 = 0#64 ∧ rb'.x1 = res.1⌝ ∗
          ptsTo curPtr dq (rem.take n) ∗
          RustSliceRefCellOwn rb.x0 (curPtr + BitVec.ofNat 64 n) endPtr dq res.2)

theorem decodeVarintSliceSpec_frameX16 (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) (stackNeed : Nat := 0) :
    (decodeVarintSliceSpec curPtr endPtr dq rem stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem decodeVarintSliceSpec_frameX30 (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) (stackNeed : Nat := 0) :
    (decodeVarintSliceSpec curPtr endPtr dq rem stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- Window-preserving `AbiSpec` companion for `decode_varint(&mut &[u8])` operating directly over
    `SliceWindowOwn basePtr curPtr endPtr dq consumed rem` so `ptsTo basePtr dq rawWireBytes`
    remains intact across both `Ok` and `Err` outcomes. -/
@[expose] def decodeVarintWindowSpec (basePtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (consumed rem : List (BitVec 8)) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ptsTo rb.x0 .full (Arm64.leBytes64 curPtr ++ Arm64.leBytes64 (BitVec.ofNat 64 rem.length)) ∗
      SliceWindowOwn basePtr curPtr endPtr dq consumed rem
  post := fun rb rb' =>
    (decodeVarint rem).casesOn
      (⌜rb'.x0 = 1#64⌝ ∗
        ∃ₛ (errTaken errRest : List (BitVec 8)),
          ⌜rem = errTaken ++ errRest⌝ ∗
          ptsTo rb.x0 .full
            (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 errTaken.length) ++
              Arm64.leBytes64 (BitVec.ofNat 64 errRest.length)) ∗
          SliceWindowOwn basePtr (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq
            (consumed ++ errTaken) errRest)
      (fun res =>
        let n := rem.length - res.2.length
        ⌜rb'.x0 = 0#64 ∧ rb'.x1 = res.1⌝ ∗
          ptsTo rb.x0 .full
            (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 n) ++
              Arm64.leBytes64 (BitVec.ofNat 64 res.2.length)) ∗
          SliceWindowOwn basePtr (curPtr + BitVec.ofNat 64 n) endPtr dq
            (consumed ++ rem.take n) res.2)

theorem decodeVarintWindowSpec_frameX16 (basePtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (consumed rem : List (BitVec 8)) (stackNeed : Nat := 0) :
    (decodeVarintWindowSpec basePtr curPtr endPtr dq consumed rem stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem decodeVarintWindowSpec_frameX30 (basePtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (consumed rem : List (BitVec 8)) (stackNeed : Nat := 0) :
    (decodeVarintWindowSpec basePtr curPtr endPtr dq consumed rem stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- Lift any `AbiCallOk` proof of `decodeVarintSliceSpec` to `decodeVarintWindowSpec`, preserving
    the caller's `SliceWindowOwn` prefix `consumed` automatically. -/
theorem decodeVarintWindow_of_slice {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {consumed rem : List (BitVec 8)} {stackNeed : Nat}
    (hok : AbiCallOk onExit entry ctx (decodeVarintSliceSpec curPtr endPtr dq rem stackNeed)) :
    AbiCallOk onExit entry ctx
      (decodeVarintWindowSpec basePtr curPtr endPtr dq consumed rem stackNeed) := by
  let R : SepProp :=
    ⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
      curPtr.toNat + rem.length = endPtr.toNat ∧
      endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
      ptsTo basePtr dq consumed
  have hframed := AbiCallOk.frame R hok
  refine AbiCallOk.conseq
    (spec := (decodeVarintSliceSpec curPtr endPtr dq rem stackNeed).frame R)
    (Nat.le_refl _) ?_ ?_ hframed
  · intro rb
    dsimp only [decodeVarintWindowSpec, AbiSpec.frame, decodeVarintSliceSpec, RustSliceRefCellOwn, R]
    have hwin :
        SliceWindowOwn basePtr curPtr endPtr dq consumed rem ⊢
          (SliceCursorOwn curPtr endPtr dq rem ∗
            (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
                curPtr.toNat + rem.length = endPtr.toNat ∧
                endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
              ptsTo basePtr dq consumed)) := by
      have hextr :
          SliceWindowOwn basePtr curPtr endPtr dq consumed rem ⊢
            (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
                curPtr.toNat + rem.length = endPtr.toNat ∧
                endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
              SliceWindowOwn basePtr curPtr endPtr dq consumed rem) := by
        unfold SliceWindowOwn
        apply pure_sepConj_elim_left
        intro hp
        exact pure_sepConj_intro_left hp (pure_sepConj_intro_left hp Entails.rfl)
      refine Entails.trans hextr ?_
      rw [SliceWindowOwn.split_cursor]
      apply pure_sepConj_elim_left
      intro hp
      apply pure_sepConj_elim_left
      intro _
      refine Entails.trans ?_
        (sepConj_mono_right _ (pure_sepConj_intro_left hp Entails.rfl))
      exact Entails.of_eq (sepConj_comm _ _)
    refine Entails.trans (sepConj_mono_right _ hwin) ?_
    exact Entails.of_eq (by ac_rfl)
  · intro rb rb'
    dsimp only [decodeVarintWindowSpec, AbiSpec.frame, decodeVarintSliceSpec, RustSliceRefCellOwn, R]
    rcases hdec : decodeVarint rem with _ | ⟨val, rest⟩
    · dsimp only
      have hc1 :
          ((⌜rb'.x0 = 1#64⌝ ∗
            ∃ₛ (errTaken errRest : List (BitVec 8)),
              ⌜rem = errTaken ++ errRest⌝ ∗
              ptsTo curPtr dq errTaken ∗
              (ptsTo rb.x0 .full
                  (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 errTaken.length) ++
                    Arm64.leBytes64 (BitVec.ofNat 64 errRest.length)) ∗
                SliceCursorOwn (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest)) ∗
            (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
                curPtr.toNat + rem.length = endPtr.toNat ∧
                endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
              ptsTo basePtr dq consumed)) =
          (⌜rb'.x0 = 1#64⌝ ∗
            (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
                curPtr.toNat + rem.length = endPtr.toNat ∧
                endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
              ((∃ₛ (errTaken errRest : List (BitVec 8)),
                  ⌜rem = errTaken ++ errRest⌝ ∗
                  ptsTo curPtr dq errTaken ∗
                  (ptsTo rb.x0 .full
                      (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 errTaken.length) ++
                        Arm64.leBytes64 (BitVec.ofNat 64 errRest.length)) ∗
                    SliceCursorOwn (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest)) ∗
                ptsTo basePtr dq consumed))) := by
        ac_rfl
      rw [hc1]
      apply pure_sepConj_elim_left; intro hx0
      apply pure_sepConj_elim_left; rintro ⟨hbase, hcur, hva⟩
      refine pure_sepConj_intro_left hx0 ?_
      rw [sepExists_sepConj_left]
      apply sepExists_elim; intro errTaken
      rw [sepExists_sepConj_left]
      apply sepExists_elim; intro errRest
      refine Entails.trans ?_ (sepExists_intro _ errTaken)
      refine Entails.trans ?_ (sepExists_intro _ errRest)
      have hc2 :
          ((⌜rem = errTaken ++ errRest⌝ ∗
              ptsTo curPtr dq errTaken ∗
              (ptsTo rb.x0 .full
                  (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 errTaken.length) ++
                    Arm64.leBytes64 (BitVec.ofNat 64 errRest.length)) ∗
                SliceCursorOwn (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest)) ∗
            ptsTo basePtr dq consumed) =
          (⌜rem = errTaken ++ errRest⌝ ∗
            (ptsTo rb.x0 .full
                (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 errTaken.length) ++
                  Arm64.leBytes64 (BitVec.ofNat 64 errRest.length)) ∗
              (ptsTo basePtr dq consumed ∗
                ptsTo curPtr dq errTaken ∗
                SliceCursorOwn (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest))) := by
        ac_rfl
      rw [hc2]
      apply pure_sepConj_elim_left; intro hrem_eq
      refine pure_sepConj_intro_left hrem_eq ?_
      exact sepConj_mono_right _ (SliceWindowOwn.rejoin_step hbase hcur hva hrem_eq)
    · dsimp only
      have hsplit := decodeVarint_consumed_split hdec
      dsimp only at hsplit
      have hc1 :
          ((⌜rb'.x0 = 0#64 ∧ rb'.x1 = val⌝ ∗
              ptsTo curPtr dq (rem.take (rem.length - rest.length)) ∗
              (ptsTo rb.x0 .full
                  (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 (rem.length - rest.length)) ++
                    Arm64.leBytes64 (BitVec.ofNat 64 rest.length)) ∗
                SliceCursorOwn (curPtr + BitVec.ofNat 64 (rem.length - rest.length))
                  endPtr dq rest)) ∗
            (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
                curPtr.toNat + rem.length = endPtr.toNat ∧
                endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
              ptsTo basePtr dq consumed)) =
          (⌜rb'.x0 = 0#64 ∧ rb'.x1 = val⌝ ∗
            (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
                curPtr.toNat + rem.length = endPtr.toNat ∧
                endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
              (ptsTo rb.x0 .full
                  (Arm64.leBytes64 (curPtr + BitVec.ofNat 64 (rem.length - rest.length)) ++
                    Arm64.leBytes64 (BitVec.ofNat 64 rest.length)) ∗
                (ptsTo basePtr dq consumed ∗
                  ptsTo curPtr dq (rem.take (rem.length - rest.length)) ∗
                  SliceCursorOwn (curPtr + BitVec.ofNat 64 (rem.length - rest.length))
                    endPtr dq rest)))) := by
        ac_rfl
      rw [hc1]
      apply pure_sepConj_elim_left; intro hregs
      apply pure_sepConj_elim_left; rintro ⟨hbase, hcur, hva⟩
      refine pure_sepConj_intro_left hregs ?_
      refine sepConj_mono_right _ ?_
      have hjoin := SliceWindowOwn.rejoin_step (dq := dq) hbase hcur hva hsplit.1
      rwa [hsplit.2.1] at hjoin

/-- Register return convention for `prost::encoding::decode_key(&mut &[u8])`:
    - `.resultTagWtPacked`: 16-byte `Result<(u32, WireType), DecodeError>` in `(x0, x1)` where
      `x0 = 0#64` (`Ok`), `x1[0..32] = tag`, `x1[32..40] = wt.toCode`; `x0 = 1#64` on `Err`.
    - `.resultRawKeyU64`: `x0 = 0#64` (`Ok`), `x1 = (tag << 3) | wt.toCode`; `x0 = 1#64` on `Err`. -/
inductive KeyReturnAbi where
  | resultTagWtPacked
  | resultRawKeyU64
  deriving DecidableEq, Repr, Inhabited

/-- Register postcondition for a successful `decode_key` return under `abi`. -/
@[expose] def KeyOkRegs (abi : KeyReturnAbi) (rb' : MachineRegs)
    (tag : UInt32) (wt : WireType) : Prop :=
  match abi with
  | .resultTagWtPacked =>
      rb'.x0 = 0#64 ∧
      rb'.x1.extractLsb' 0 32 = tag.toBitVec ∧
      rb'.x1.extractLsb' 32 8 = wt.toCode
  | .resultRawKeyU64 =>
      rb'.x0 = 0#64 ∧
      rb'.x1 = (tag.toBitVec.setWidth 64 <<< 3) ||| wt.toCode.setWidth 64

/-- AAPCS64 `AbiSpec` for `prost::encoding::decode_key(buf: &mut &[u8]) -> Result<(u32, WireType), DecodeError>`. -/
@[expose] def decodeKeySpec (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) (stackNeed : Nat := 0)
    (abi : KeyReturnAbi := .resultTagWtPacked) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => RustSliceRefCellOwn rb.x0 curPtr endPtr dq rem
  post := fun rb rb' =>
    (decodeKey rem).casesOn
      (⌜rb'.x0 = 1#64⌝ ∗
        ∃ₛ (errTaken errRest : List (BitVec 8)),
          ⌜rem = errTaken ++ errRest⌝ ∗
          ptsTo curPtr dq errTaken ∗
          RustSliceRefCellOwn rb.x0 (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest)
      (fun res =>
        let tag := res.1
        let wt := res.2.1
        let rest := res.2.2
        let n := rem.length - rest.length
        ⌜KeyOkRegs abi rb' tag wt⌝ ∗
          ptsTo curPtr dq (rem.take n) ∗
          RustSliceRefCellOwn rb.x0 (curPtr + BitVec.ofNat 64 n) endPtr dq rest)

theorem decodeKeySpec_frameX16 (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) (stackNeed : Nat := 0)
    (abi : KeyReturnAbi := .resultTagWtPacked) :
    (decodeKeySpec curPtr endPtr dq rem stackNeed abi).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem decodeKeySpec_frameX30 (curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rem : List (BitVec 8)) (stackNeed : Nat := 0)
    (abi : KeyReturnAbi := .resultTagWtPacked) :
    (decodeKeySpec curPtr endPtr dq rem stackNeed abi).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- AAPCS64 `AbiSpec` for bounded-depth field skipping (`Carbon.Pure.Protobuf.skipField wt depth rem`)
    explicitly parameterized by recursion budget `depth : Nat` (`depth ≤ recursionLimit`, i.e.
    `depth ≤ 100`, matching `prost`'s `RECURSION_LIMIT = 100` countdown):
    - `x0` low byte = `wt.toCode`, `x1` = `&mut &[u8]` cursor cell, `x2` = `depth`.
    - Returns `x0 = 0#64` on `Ok(())` and `x0 ≠ 0#64` on `Err(DecodeError)`. -/
@[expose] def skipFieldSpec (wt : WireType) (depth : Nat)
    (curPtr endPtr : BitVec 64) (dq : Dfrac) (rem : List (BitVec 8))
    (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜depth ≤ recursionLimit ∧
      rb.x0.setWidth 8 = wt.toCode ∧
      rb.x2 = BitVec.ofNat 64 depth⌝ ∗
      RustSliceRefCellOwn rb.x1 curPtr endPtr dq rem
  post := fun rb rb' =>
    (skipField wt depth rem).casesOn
      (⌜rb'.x0 ≠ 0#64⌝ ∗
        ∃ₛ (errTaken errRest : List (BitVec 8)),
          ⌜rem = errTaken ++ errRest⌝ ∗
          ptsTo curPtr dq errTaken ∗
          RustSliceRefCellOwn rb.x1 (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest)
      (fun rest =>
        let n := rem.length - rest.length
        ⌜rb'.x0 = 0#64⌝ ∗
          ptsTo curPtr dq (rem.take n) ∗
          RustSliceRefCellOwn rb.x1 (curPtr + BitVec.ofNat 64 n) endPtr dq rest)

theorem skipFieldSpec_frameX16 (wt : WireType) (depth : Nat)
    (curPtr endPtr : BitVec 64) (dq : Dfrac) (rem : List (BitVec 8))
    (stackNeed : Nat := 0) :
    (skipFieldSpec wt depth curPtr endPtr dq rem stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem skipFieldSpec_frameX30 (wt : WireType) (depth : Nat)
    (curPtr endPtr : BitVec 64) (dq : Dfrac) (rem : List (BitVec 8))
    (stackNeed : Nat := 0) :
    (skipFieldSpec wt depth curPtr endPtr dq rem stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- AAPCS64 `AbiSpec` for `prost::encoding::skip_field(wt, tag, buf, ctx)` matching
    `Carbon.Pure.Protobuf.skipFieldWithTag wt tag depth rem` (`depth ≤ 100`):
    - `x0` low byte = `wt.toCode`, `x1` low 32 bits = `tag`, `x2` = `&mut &[u8]` cell,
      `x3` low 32 bits = `depth`. -/
@[expose] def skipFieldWithTagSpec (wt : WireType) (tag : UInt32) (depth : Nat)
    (curPtr endPtr : BitVec 64) (dq : Dfrac) (rem : List (BitVec 8))
    (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜depth ≤ recursionLimit ∧
      rb.x0.setWidth 8 = wt.toCode ∧
      rb.x1.setWidth 32 = tag.toBitVec ∧
      rb.x3.setWidth 32 = BitVec.ofNat 32 depth⌝ ∗
      RustSliceRefCellOwn rb.x2 curPtr endPtr dq rem
  post := fun rb rb' =>
    (skipFieldWithTag wt tag depth rem).casesOn
      (⌜rb'.x0 ≠ 0#64⌝ ∗
        ∃ₛ (errTaken errRest : List (BitVec 8)),
          ⌜rem = errTaken ++ errRest⌝ ∗
          ptsTo curPtr dq errTaken ∗
          RustSliceRefCellOwn rb.x2 (curPtr + BitVec.ofNat 64 errTaken.length) endPtr dq errRest)
      (fun rest =>
        let n := rem.length - rest.length
        ⌜rb'.x0 = 0#64⌝ ∗
          ptsTo curPtr dq (rem.take n) ∗
          RustSliceRefCellOwn rb.x2 (curPtr + BitVec.ofNat 64 n) endPtr dq rest)

theorem skipFieldWithTagSpec_frameX16 (wt : WireType) (tag : UInt32) (depth : Nat)
    (curPtr endPtr : BitVec 64) (dq : Dfrac) (rem : List (BitVec 8))
    (stackNeed : Nat := 0) :
    (skipFieldWithTagSpec wt tag depth curPtr endPtr dq rem stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem skipFieldWithTagSpec_frameX30 (wt : WireType) (tag : UInt32) (depth : Nat)
    (curPtr endPtr : BitVec 64) (dq : Dfrac) (rem : List (BitVec 8))
    (stackNeed : Nat := 0) :
    (skipFieldWithTagSpec wt tag depth curPtr endPtr dq rem stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- AAPCS64 `AbiSpec` for encoding a canonical LEB128 varint `rb.x0` into a `BufMutSliceOwn`
    at write cursor `rb.x1 = basePtr + written.length`, returning the advanced write pointer in `rb'.x0`
    and `BufMutSliceOwn basePtr (written ++ encodeVarint rb.x0) cap`. -/
@[expose] def encodeVarintBufSpec (basePtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜rb.x1 = basePtr + BitVec.ofNat 64 written.length ∧
      written.length + (encodeVarint rb.x0).length ≤ cap⌝ ∗
      BufMutSliceOwn basePtr written cap
  post := fun rb rb' =>
    ⌜rb'.x0 = basePtr + BitVec.ofNat 64 (written.length + (encodeVarint rb.x0).length)⌝ ∗
      BufMutSliceOwn basePtr (written ++ encodeVarint rb.x0) cap

theorem encodeVarintBufSpec_frameX16 (basePtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) (stackNeed : Nat := 0) :
    (encodeVarintBufSpec basePtr written cap stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem encodeVarintBufSpec_frameX30 (basePtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) (stackNeed : Nat := 0) :
    (encodeVarintBufSpec basePtr written cap stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- AAPCS64 `AbiSpec` for `encode_varint(val: u64, buf: &mut Vec<u8>)` over a pre-reserved
    `VecBufMutOwn rb.x1 dataPtr written cap layout`. -/
@[expose] def encodeVarintVecSpec (dataPtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) (layout : VecHeaderLayout := .rustCapPtrLen)
    (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜written.length + (encodeVarint rb.x0).length ≤ cap⌝ ∗
      VecBufMutOwn rb.x1 dataPtr written cap layout
  post := fun rb _rb' =>
    VecBufMutOwn rb.x1 dataPtr (written ++ encodeVarint rb.x0) cap layout

theorem encodeVarintVecSpec_frameX16 (dataPtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) (layout : VecHeaderLayout := .rustCapPtrLen)
    (stackNeed : Nat := 0) :
    (encodeVarintVecSpec dataPtr written cap layout stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem encodeVarintVecSpec_frameX30 (dataPtr : BitVec 64) (written : List (BitVec 8))
    (cap : Nat) (layout : VecHeaderLayout := .rustCapPtrLen)
    (stackNeed : Nat := 0) :
    (encodeVarintVecSpec dataPtr written cap layout stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-! ### 3.3 Multi-Field Message Decoding Loop Invariant (`ProtoDecodeLoopInv`) -/

/-- Well-formedness condition on a per-field wire handler `stepField`: decoding or skipping a
    field value never increases the remaining byte slice length. -/
@[expose] def FieldStepNonIncreasing {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))) : Prop :=
  ∀ st tag wt bs st' rest, stepField st tag wt bs = some (st', rest) → rest.length ≤ bs.length

/-- Last-wins scalar field handler: decodes a field value via `decVal` and overwrites the field
    in `st` via `setField`. -/
@[expose] def scalarLastWinsStep {S α : Type}
    (decVal : List (BitVec 8) → Option (α × List (BitVec 8)))
    (setField : S → α → S) (st : S) (bs : List (BitVec 8)) :
    Option (S × List (BitVec 8)) :=
  (decVal bs).map fun p => (setField st p.1, p.2)

/-- Repeated-field list-append handler: decodes an element via `decElem` and appends it to the end
    of `getList st` (`getList st ++ [elem]`). -/
@[expose] def repeatedAppendStep {S α : Type}
    (decElem : List (BitVec 8) → Option (α × List (BitVec 8)))
    (getList : S → List α) (setList : S → List α → S)
    (st : S) (bs : List (BitVec 8)) : Option (S × List (BitVec 8)) :=
  (decElem bs).map fun p => (setList st (getList st ++ [p.1]), p.2)

/-- Unknown-field skip handler (`prost::encoding::skip_field` at recursion budget `depth`),
    leaving message state `st` unchanged. -/
@[expose] def unknownSkipStep {S : Type} (depth : Nat) (st : S) (tag : UInt32) (wt : WireType)
    (bs : List (BitVec 8)) : Option (S × List (BitVec 8)) :=
  (skipFieldWithTag wt tag depth bs).map fun rest => (st, rest)

/-- Fuel-bounded multi-field `prost::Message::merge` loop. Because `decodeKey` consumes at least
    1 byte on every iteration, `fuel = bs.length` suffices for any `FieldStepNonIncreasing` handler. -/
@[expose] def protoDecodeLoop {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))) :
    Nat → S → List (BitVec 8) → Option S
  | _, st, [] => some st
  | 0, _, _ :: _ => none
  | fuel + 1, st, bs =>
      match decodeKey bs with
      | none => none
      | some (tag, wt, rest₁) =>
          match stepField st tag wt rest₁ with
          | none => none
          | some (st', rest₂) => protoDecodeLoop stepField fuel st' rest₂

/-- Pure multi-field Protocol Buffers message decoder starting from initial state `init` (e.g.
    `Default::default()`) over `rawWireBytes`. -/
@[expose] def protoDecodeMessage {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8)))
    (init : S) (rawWireBytes : List (BitVec 8)) : Option S :=
  protoDecodeLoop stepField rawWireBytes.length init rawWireBytes

@[simp]
theorem protoDecodeMessage_nil {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8)))
    (st : S) :
    protoDecodeMessage stepField st [] = some st := rfl

theorem protoDecodeLoop_fuel_irrel {S : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    (hstep : FieldStepNonIncreasing stepField)
    (f₁ f₂ : Nat) (st : S) (bs : List (BitVec 8))
    (hf₁ : bs.length ≤ f₁) (hf₂ : bs.length ≤ f₂) :
    protoDecodeLoop stepField f₁ st bs = protoDecodeLoop stepField f₂ st bs := by
  induction f₁ generalizing f₂ st bs with
  | zero =>
      cases bs with
      | nil => cases f₂ <;> rfl
      | cons _ _ => simp at hf₁
  | succ n₁ ih =>
      cases bs with
      | nil => cases f₂ <;> rfl
      | cons b tail =>
          cases f₂ with
          | zero => simp at hf₂
          | succ n₂ =>
              simp only [protoDecodeLoop]
              rcases hk : decodeKey (b :: tail) with _ | ⟨tag, wt, rest₁⟩
              · rfl
              · have hk_lt : rest₁.length < (b :: tail).length := decodeKey_length_lt hk
                dsimp only
                rcases hs : stepField st tag wt rest₁ with _ | ⟨st', rest₂⟩
                · rfl
                · have hs_le := hstep st tag wt rest₁ st' rest₂ hs
                  exact ih n₂ st' rest₂ (by omega) (by omega)

/-- Fuel-free one-field unfolding equation for `protoDecodeMessage`. -/
theorem protoDecodeMessage_step_some {S : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    (hstep : FieldStepNonIncreasing stepField)
    {st st' : S} {bs rest₁ rest₂ : List (BitVec 8)} {tag : UInt32} {wt : WireType}
    (hk : decodeKey bs = some (tag, wt, rest₁))
    (hs : stepField st tag wt rest₁ = some (st', rest₂)) :
    protoDecodeMessage stepField st bs = protoDecodeMessage stepField st' rest₂ := by
  have hk_lt : rest₁.length < bs.length := decodeKey_length_lt hk
  have hs_le : rest₂.length ≤ rest₁.length := hstep st tag wt rest₁ st' rest₂ hs
  cases bs with
  | nil => simp at hk
  | cons b tail =>
      unfold protoDecodeMessage
      simp only [List.length_cons, protoDecodeLoop, hk, hs]
      exact protoDecodeLoop_fuel_irrel hstep tail.length rest₂.length st' rest₂
        (by simp at hk_lt; omega) (Nat.le_refl _)

theorem protoDecodeMessage_step_key_none {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8)))
    (st : S) {bs : List (BitVec 8)} (hne : bs ≠ []) (hk : decodeKey bs = none) :
    protoDecodeMessage stepField st bs = none := by
  cases bs with
  | nil => exact absurd rfl hne
  | cons b tail =>
      unfold protoDecodeMessage
      simp [protoDecodeLoop, hk]

theorem protoDecodeMessage_step_field_none {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8)))
    (st : S) {bs rest₁ : List (BitVec 8)} {tag : UInt32} {wt : WireType}
    (hk : decodeKey bs = some (tag, wt, rest₁))
    (hs : stepField st tag wt rest₁ = none) :
    protoDecodeMessage stepField st bs = none := by
  cases bs with
  | nil => simp at hk
  | cons b tail =>
      unfold protoDecodeMessage
      simp [protoDecodeLoop, hk, hs]

/-- Multi-field message decoding loop invariant:
    - Couples the in-memory partially decoded struct assertion `stateOwn curState` with
      `SliceWindowOwn basePtr curPtr endPtr dq consumed rem`,
    - Tracks `rawWireBytes = consumed ++ rem` and the exact pure loop continuation equation
      `protoDecodeMessage stepField initState rawWireBytes = protoDecodeMessage stepField curState rem`,
    - Supports out-of-order tags, last-wins scalar overwrite, repeated-field list append, and
      unknown-field skipping while preserving `ptsTo basePtr dq rawWireBytes` for downstream
      MAC / signature verification. -/
@[expose] def ProtoDecodeLoopInv {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8)))
    (stateOwn : S → SepProp)
    (basePtr curPtr endPtr : BitVec 64) (dq : Dfrac)
    (rawWireBytes consumed rem : List (BitVec 8))
    (initState curState : S) : SepProp :=
  ⌜rawWireBytes = consumed ++ rem ∧
    protoDecodeMessage stepField initState rawWireBytes =
      protoDecodeMessage stepField curState rem⌝ ∗
    stateOwn curState ∗
    SliceWindowOwn basePtr curPtr endPtr dq consumed rem

/-- Enter `ProtoDecodeLoopInv` at the beginning of a wire message (`consumed = []`, `rem = rawWireBytes`). -/
theorem ProtoDecodeLoopInv.init {S : Type}
    (stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8)))
    (stateOwn : S → SepProp)
    (basePtr endPtr : BitVec 64) (dq : Dfrac)
    (rawWireBytes : List (BitVec 8)) (initState : S) :
    (stateOwn initState ∗ SliceCursorOwn basePtr endPtr dq rawWireBytes) ⊢
      ProtoDecodeLoopInv stepField stateOwn basePtr basePtr endPtr dq
        rawWireBytes [] rawWireBytes initState initState := by
  unfold ProtoDecodeLoopInv
  rw [SliceWindowOwn.init_eq]
  exact pure_sepConj_intro_left ⟨rfl, rfl⟩ Entails.rfl

/-- Advance `ProtoDecodeLoopInv` across one decoded field of arbitrary (possibly out-of-order) tag
    `tag` consuming `taken` wire bytes (`rem = taken ++ rest₂`), updating `stateOwn curState` to
    `stateOwn nextState` while preserving `rawWireBytes`. -/
theorem ProtoDecodeLoopInv.step_field {S : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    (hstep : FieldStepNonIncreasing stepField)
    {stateOwn : S → SepProp}
    {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rawWireBytes consumed rem rest₁ taken rest₂ : List (BitVec 8)}
    {initState curState nextState : S} {tag : UInt32} {wt : WireType}
    (hrem : rem = taken ++ rest₂)
    (hk : decodeKey rem = some (tag, wt, rest₁))
    (hs : stepField curState tag wt rest₁ = some (nextState, rest₂)) :
    (ProtoDecodeLoopInv stepField stateOwn basePtr curPtr endPtr dq
        rawWireBytes consumed rem initState curState ∗
      (stateOwn curState -∗ stateOwn nextState)) ⊢
      ProtoDecodeLoopInv stepField stateOwn basePtr (curPtr + BitVec.ofNat 64 taken.length)
        endPtr dq rawWireBytes (consumed ++ taken) rest₂ initState nextState := by
  unfold ProtoDecodeLoopInv
  have hc :
      ((⌜rawWireBytes = consumed ++ rem ∧
            protoDecodeMessage stepField initState rawWireBytes =
              protoDecodeMessage stepField curState rem⌝ ∗
          stateOwn curState ∗
          SliceWindowOwn basePtr curPtr endPtr dq consumed rem) ∗
        (stateOwn curState -∗ stateOwn nextState)) =
      (⌜rawWireBytes = consumed ++ rem ∧
          protoDecodeMessage stepField initState rawWireBytes =
            protoDecodeMessage stepField curState rem⌝ ∗
        (((stateOwn curState -∗ stateOwn nextState) ∗ stateOwn curState) ∗
          SliceWindowOwn basePtr curPtr endPtr dq consumed rem)) := by
    ac_rfl
  rw [hc]
  apply pure_sepConj_elim_left
  rintro ⟨hraw, hloop⟩
  have hnext_loop :
      protoDecodeMessage stepField initState rawWireBytes =
        protoDecodeMessage stepField nextState rest₂ :=
    hloop.trans (protoDecodeMessage_step_some hstep hk hs)
  have hraw' : rawWireBytes = (consumed ++ taken) ++ rest₂ := by
    rw [hraw, hrem, List.append_assoc]
  have hst :
      ((stateOwn curState -∗ stateOwn nextState) ∗ stateOwn curState) ⊢ stateOwn nextState :=
    sepImp_mp (stateOwn curState) (stateOwn nextState)
  have hwin :
      SliceWindowOwn basePtr curPtr endPtr dq consumed rem ⊢
        SliceWindowOwn basePtr (curPtr + BitVec.ofNat 64 taken.length) endPtr dq
          (consumed ++ taken) rest₂ :=
    Entails.trans (SliceWindowOwn.advance hrem) (pure_sepConj_elim_left fun _ => Entails.rfl)
  exact pure_sepConj_intro_left ⟨hraw', hnext_loop⟩ (sepConj_mono hst hwin)

/-- Last-wins scalar field transition for `ProtoDecodeLoopInv`: overwrites a scalar field via
    `setField curState val` (regardless of whether `tag` appeared earlier in the wire stream). -/
theorem ProtoDecodeLoopInv.step_scalar_last_wins {S α : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    (hstep : FieldStepNonIncreasing stepField)
    {stateOwn : S → SepProp}
    {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rawWireBytes consumed rem rest₁ taken rest₂ : List (BitVec 8)}
    {initState curState : S} {tag : UInt32} {wt : WireType}
    (setField : S → α → S) (val : α)
    (hrem : rem = taken ++ rest₂)
    (hk : decodeKey rem = some (tag, wt, rest₁))
    (hs : stepField curState tag wt rest₁ = some (setField curState val, rest₂)) :
    (ProtoDecodeLoopInv stepField stateOwn basePtr curPtr endPtr dq
        rawWireBytes consumed rem initState curState ∗
      (stateOwn curState -∗ stateOwn (setField curState val))) ⊢
      ProtoDecodeLoopInv stepField stateOwn basePtr (curPtr + BitVec.ofNat 64 taken.length)
        endPtr dq rawWireBytes (consumed ++ taken) rest₂ initState (setField curState val) :=
  ProtoDecodeLoopInv.step_field hstep hrem hk hs

/-- Repeated-field append transition for `ProtoDecodeLoopInv`: appends `elem` to `getList curState`
    (`getList curState ++ [elem]`) in wire arrival order. -/
theorem ProtoDecodeLoopInv.step_repeated_append {S α : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    (hstep : FieldStepNonIncreasing stepField)
    {stateOwn : S → SepProp}
    {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rawWireBytes consumed rem rest₁ taken rest₂ : List (BitVec 8)}
    {initState curState : S} {tag : UInt32} {wt : WireType}
    (getList : S → List α) (setList : S → List α → S) (elem : α)
    (hrem : rem = taken ++ rest₂)
    (hk : decodeKey rem = some (tag, wt, rest₁))
    (hs : stepField curState tag wt rest₁ =
      some (setList curState (getList curState ++ [elem]), rest₂)) :
    (ProtoDecodeLoopInv stepField stateOwn basePtr curPtr endPtr dq
        rawWireBytes consumed rem initState curState ∗
      (stateOwn curState -∗ stateOwn (setList curState (getList curState ++ [elem])))) ⊢
      ProtoDecodeLoopInv stepField stateOwn basePtr (curPtr + BitVec.ofNat 64 taken.length)
        endPtr dq rawWireBytes (consumed ++ taken) rest₂
        initState (setList curState (getList curState ++ [elem])) :=
  ProtoDecodeLoopInv.step_field hstep hrem hk hs

/-- Unknown-field skip transition for `ProtoDecodeLoopInv`: leaves `stateOwn curState` completely
    untouched while advancing `SliceWindowOwn` across the unknown key and skipped payload bytes. -/
theorem ProtoDecodeLoopInv.step_skip_unknown {S : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    (hstep : FieldStepNonIncreasing stepField)
    {stateOwn : S → SepProp}
    {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rawWireBytes consumed rem rest₁ taken rest₂ : List (BitVec 8)}
    {initState curState : S} {tag : UInt32} {wt : WireType}
    (hrem : rem = taken ++ rest₂)
    (hk : decodeKey rem = some (tag, wt, rest₁))
    (hs : stepField curState tag wt rest₁ = some (curState, rest₂)) :
    ProtoDecodeLoopInv stepField stateOwn basePtr curPtr endPtr dq
      rawWireBytes consumed rem initState curState ⊢
      ProtoDecodeLoopInv stepField stateOwn basePtr (curPtr + BitVec.ofNat 64 taken.length)
        endPtr dq rawWireBytes (consumed ++ taken) rest₂ initState curState := by
  refine Entails.trans (Entails.of_eq (sepConj_emp _).symm) ?_
  refine Entails.trans
    (sepConj_mono_right _ (sepImp_refl (stateOwn curState)))
    (ProtoDecodeLoopInv.step_field hstep hrem hk hs)

/-- Complete `ProtoDecodeLoopInv` when `curPtr = endPtr`: proves `rem = []`,
    `protoDecodeMessage stepField initState rawWireBytes = some curState`, and recovers the
    intact `ptsTo basePtr dq rawWireBytes` slice for downstream MAC / signature verification. -/
theorem ProtoDecodeLoopInv.finish_ok {S : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    {stateOwn : S → SepProp}
    {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rawWireBytes consumed rem : List (BitVec 8)}
    {initState curState : S}
    (heof : curPtr = endPtr) :
    ProtoDecodeLoopInv stepField stateOwn basePtr curPtr endPtr dq
      rawWireBytes consumed rem initState curState ⊢
      (⌜rem = [] ∧
          rawWireBytes = consumed ∧
          protoDecodeMessage stepField initState rawWireBytes = some curState ∧
          basePtr.toNat + rawWireBytes.length = endPtr.toNat ∧
          endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
        stateOwn curState ∗
        ptsTo basePtr dq rawWireBytes) := by
  subst heof
  unfold ProtoDecodeLoopInv SliceWindowOwn
  have hc :
      (⌜rawWireBytes = consumed ++ rem ∧
            protoDecodeMessage stepField initState rawWireBytes =
              protoDecodeMessage stepField curState rem⌝ ∗
          stateOwn curState ∗
        (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
            curPtr.toNat + rem.length = curPtr.toNat ∧
            curPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          ptsTo basePtr dq (consumed ++ rem))) =
      (⌜rawWireBytes = consumed ++ rem ∧
          protoDecodeMessage stepField initState rawWireBytes =
            protoDecodeMessage stepField curState rem⌝ ∗
        (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
            curPtr.toNat + rem.length = curPtr.toNat ∧
            curPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          (stateOwn curState ∗ ptsTo basePtr dq (consumed ++ rem)))) := by
    ac_rfl
  rw [hc]
  apply pure_sepConj_elim_left; rintro ⟨hraw, hloop⟩
  apply pure_sepConj_elim_left; rintro ⟨hbase, hcur, hva⟩
  have hnil : rem = [] := (cursor_ptr_eq_end_iff hcur).mp rfl
  subst hnil
  rw [List.append_nil] at hraw ⊢
  subst hraw
  simp only [protoDecodeMessage_nil] at hloop
  exact pure_sepConj_intro_left ⟨rfl, rfl, hloop, hbase, hva⟩ Entails.rfl

/-- Exit `ProtoDecodeLoopInv` on a malformed field key (`rem ≠ []`, `decodeKey rem = none`),
    establishing `protoDecodeMessage stepField initState rawWireBytes = none` while still
    recovering the intact `ptsTo basePtr dq rawWireBytes` slice. -/
theorem ProtoDecodeLoopInv.finish_err_key {S : Type}
    {stepField : S → UInt32 → WireType → List (BitVec 8) → Option (S × List (BitVec 8))}
    {stateOwn : S → SepProp}
    {basePtr curPtr endPtr : BitVec 64} {dq : Dfrac}
    {rawWireBytes consumed rem : List (BitVec 8)}
    {initState curState : S}
    (hne : curPtr ≠ endPtr)
    (hk : decodeKey rem = none) :
    ProtoDecodeLoopInv stepField stateOwn basePtr curPtr endPtr dq
      rawWireBytes consumed rem initState curState ⊢
      (⌜protoDecodeMessage stepField initState rawWireBytes = none ∧
          basePtr.toNat + rawWireBytes.length = endPtr.toNat ∧
          endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
        stateOwn curState ∗
        ptsTo basePtr dq rawWireBytes) := by
  unfold ProtoDecodeLoopInv SliceWindowOwn
  have hc :
      (⌜rawWireBytes = consumed ++ rem ∧
            protoDecodeMessage stepField initState rawWireBytes =
              protoDecodeMessage stepField curState rem⌝ ∗
          stateOwn curState ∗
        (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
            curPtr.toNat + rem.length = endPtr.toNat ∧
            endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          ptsTo basePtr dq (consumed ++ rem))) =
      (⌜rawWireBytes = consumed ++ rem ∧
          protoDecodeMessage stepField initState rawWireBytes =
            protoDecodeMessage stepField curState rem⌝ ∗
        (⌜basePtr.toNat + consumed.length = curPtr.toNat ∧
            curPtr.toNat + rem.length = endPtr.toNat ∧
            endPtr.toNat ≤ USER_VA_LIMIT⌝ ∗
          (stateOwn curState ∗ ptsTo basePtr dq (consumed ++ rem)))) := by
    ac_rfl
  rw [hc]
  apply pure_sepConj_elim_left; rintro ⟨hraw, hloop⟩
  apply pure_sepConj_elim_left; rintro ⟨hbase, hcur, hva⟩
  have hrem_ne : rem ≠ [] := fun hnil => hne ((cursor_ptr_eq_end_iff hcur).mpr hnil)
  have herr : protoDecodeMessage stepField curState rem = none :=
    protoDecodeMessage_step_key_none stepField curState hrem_ne hk
  rw [← hraw]
  exact pure_sepConj_intro_left
    ⟨hloop.trans herr, by simp [hraw, List.length_append]; omega, hva⟩ Entails.rfl

end Carbon.Codec.Prost

end
