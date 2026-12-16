/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Sep.Array
public import ProofLib.VDec.High.Lens

/-!
# Single-Atom Word Layouts & Store Coalescing (`VDec.High.StoreCoalesce`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides relational word- and byte-level struct layouts (`WordLayout`, `ByteLayout`),
  kernel-fast word-window tabulators (`tabulateWords`, `tabulateOptWords`, `wordsToOptBytes`),
  `O(1)` contiguous and out-of-order `writeOptSlice` / `writeRWRegions` store-coalescing laws
  for scalar and SIMD (`stp x,x`, `str q`, `stp q,q`) initialization, and direct separation-logic
  bridges between `ptsToUninit`, `rwBytesOwn`, `PtsToU64Array`, and `WordLayout` / `ByteLayout`.
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Carbon VDec.Extract

/-! ## Word-Window Tabulators & Byte Conversions -/

/-- Structurally recursive 64-bit word list tabulator (`tabulateWords n f = [f 0, ..., f (n-1)]`). -/
@[expose] def tabulateWords : (n : Nat) → (Nat → BitVec 64) → List (BitVec 64)
  | 0, _ => []
  | n + 1, f => f 0 :: tabulateWords n (fun i => f (i + 1))

/-- Pointwise update on a `Nat → BitVec 64` word table using `Nat.beq` for fast kernel reduction. -/
@[expose] def updWord (f : Nat → BitVec 64) (idx : Nat) (v : BitVec 64) : Nat → BitVec 64 :=
  fun k => if Nat.beq k idx then v else f k

/-- Structurally recursive optional 64-bit word list tabulator for partially initialized buffers. -/
@[expose] def tabulateOptWords : (n : Nat) → (Nat → Option (BitVec 64)) → List (Option (BitVec 64))
  | 0, _ => []
  | n + 1, f => f 0 :: tabulateOptWords n (fun i => f (i + 1))

/-- Pointwise update on a `Nat → Option (BitVec 64)` optional word table. -/
@[expose] def updOptWord (f : Nat → Option (BitVec 64)) (idx : Nat)
    (v : Option (BitVec 64)) : Nat → Option (BitVec 64) :=
  fun k => if Nat.beq k idx then v else f k

/-- Replace the low 32 bits of a 64-bit word with `lo`. -/
@[expose] def setWordLo32 (w : BitVec 64) (lo : BitVec 32) : BitVec 64 :=
  w.extractLsb' 32 32 ++ lo

/-- Replace the high 32 bits of a 64-bit word with `hi`. -/
@[expose] def setWordHi32 (w : BitVec 64) (hi : BitVec 32) : BitVec 64 :=
  hi ++ w.extractLsb' 0 32

/-- Replace little-endian byte `lane` (`0 ≤ lane < 8`) of a 64-bit word with `b`. -/
@[expose] def setWordByte (w : BitVec 64) (lane : Nat) (b : BitVec 8) : BitVec 64 :=
  Arm64.word64OfBytesLE ((Arm64.leBytes64 w).set lane b) 0

/-- Expand an optional 64-bit word list into little-endian optional bytes (`some w` becomes 8
    initialized bytes; `none` becomes 8 uninitialized `none` bytes). -/
@[expose] def wordsToOptBytes (ws : List (Option (BitVec 64))) : List (Option (BitVec 8)) :=
  ws.flatMap fun
    | some w => (Arm64.leBytes64 w).map some
    | none => List.replicate 8 none

/-- Expand a list of 64-bit words into contiguous little-endian bytes. -/
@[expose] def allWordsToBytes (ws : List (BitVec 64)) : List (BitVec 8) :=
  ws.flatMap Arm64.leBytes64

/-! ## Relational Word & Byte Layouts (`WordLayout`, `ByteLayout`) -/

/-- Relational word-level layout descriptor over `PtsToU64Array`.
    Using a relation `wordsRel` (rather than functional equality) absorbs padding and dead niche
    bits without over-constraining callers. -/
structure WordLayout (α : Type) where
  numWords : Nat
  own : BitVec 64 → α → SepProp
  wordsRel : α → List (BitVec 64) → Prop
  of_words : ∀ base v ws, wordsRel v ws → ws.length = numWords →
    PtsToU64Array base .full ws ⊢ own base v

/-- Construct a deterministic `WordLayout` from a total `numWords`-word encoder. -/
@[expose] def WordLayout.ofEncode {α : Type} (numWords : Nat)
    (own : BitVec 64 → α → SepProp)
    (encode : α → List (BitVec 64))
    (_encode_len : ∀ v, (encode v).length = numWords)
    (of_encode : ∀ base v, PtsToU64Array base .full (encode v) ⊢ own base v) :
    WordLayout α where
  numWords := numWords
  own := own
  wordsRel := fun v ws => ws = encode v
  of_words := fun base v _ h _ => h ▸ of_encode base v

/-- Non-vacuity witness for a `WordLayout`: every value `v : α` admits at least one realizing
    `numWords`-word representation satisfying `L.wordsRel`. -/
@[expose] def WordLayout.NonVacuous {α : Type} (L : WordLayout α) : Prop :=
  ∀ v : α, ∃ ws : List (BitVec 64), ws.length = L.numWords ∧ L.wordsRel v ws

/-- Every `WordLayout.ofEncode` built from a total `numWords`-word encoder is non-vacuous. -/
theorem WordLayout.ofEncode_nonVacuous {α : Type} (numWords : Nat)
    (own : BitVec 64 → α → SepProp)
    (encode : α → List (BitVec 64))
    (encode_len : ∀ v, (encode v).length = numWords)
    (of_encode : ∀ base v, PtsToU64Array base .full (encode v) ⊢ own base v) :
    (WordLayout.ofEncode numWords own encode encode_len of_encode).NonVacuous :=
  fun v => ⟨encode v, encode_len v, rfl⟩

/-- Relational byte-level layout descriptor over `ptsTo base .full bs` for arbitrary byte sizes. -/
structure ByteLayout (α : Type) where
  numBytes : Nat
  own : BitVec 64 → α → SepProp
  bytesRel : α → List (BitVec 8) → Prop
  of_bytes : ∀ base v bs, bytesRel v bs → bs.length = numBytes →
    ptsTo base .full bs ⊢ own base v

/-- Construct a deterministic `ByteLayout` from a total `numBytes`-byte encoder. -/
@[expose] def ByteLayout.ofEncode {α : Type} (numBytes : Nat)
    (own : BitVec 64 → α → SepProp)
    (encode : α → List (BitVec 8))
    (_encode_len : ∀ v, (encode v).length = numBytes)
    (of_encode : ∀ base v, ptsTo base .full (encode v) ⊢ own base v) :
    ByteLayout α where
  numBytes := numBytes
  own := own
  bytesRel := fun v bs => bs = encode v
  of_bytes := fun base v _ h _ => h ▸ of_encode base v

/-- Non-vacuity witness for a `ByteLayout`: every value `v : α` admits at least one realizing
    `numBytes`-byte representation satisfying `L.bytesRel`. -/
@[expose] def ByteLayout.NonVacuous {α : Type} (L : ByteLayout α) : Prop :=
  ∀ v : α, ∃ bs : List (BitVec 8), bs.length = L.numBytes ∧ L.bytesRel v bs

/-- Every `ByteLayout.ofEncode` built from a total `numBytes`-byte encoder is non-vacuous. -/
theorem ByteLayout.ofEncode_nonVacuous {α : Type} (numBytes : Nat)
    (own : BitVec 64 → α → SepProp)
    (encode : α → List (BitVec 8))
    (encode_len : ∀ v, (encode v).length = numBytes)
    (of_encode : ∀ base v, ptsTo base .full (encode v) ⊢ own base v) :
    (ByteLayout.ofEncode numBytes own encode encode_len of_encode).NonVacuous :=
  fun v => ⟨encode v, encode_len v, rfl⟩

/-- Promote any `WordLayout α` into a `ByteLayout α` of size `8 * L.numWords`. -/
@[expose] def WordLayout.toByteLayout {α : Type} (L : WordLayout α) : ByteLayout α where
  numBytes := 8 * L.numWords
  own := L.own
  bytesRel := fun v bs =>
    ∃ ws : List (BitVec 64), ws.length = L.numWords ∧ L.wordsRel v ws ∧ bs = allWordsToBytes ws
  of_bytes := fun base v _ ⟨ws, hlen, hrel, hbs⟩ _ => by
    subst hbs
    exact Entails.trans
      (ptsTo_flatMap_entails_PtsToArray (fun w _ => Carbon.Pure.leBytes64_length w))
      (L.of_words base v ws hrel hlen)

/-- View a `StructCodec S` as a `ByteLayout S` for fully-initialized encodings. -/
@[expose] def StructCodec.toByteLayout {S : Type} (c : StructCodec S) : ByteLayout S where
  numBytes := c.size
  own := structOwn c
  bytesRel := fun s bs => c.encode s = bs.map some
  of_bytes := fun base s bs h _ => structOwn_of_ptsTo c base s bs h

/-- Every `StructCodec.ofBytes` yields a non-vacuous `ByteLayout`. -/
theorem StructCodec.ofBytes_toByteLayout_nonVacuous {S : Type} (size : Nat)
    (decode : List (BitVec 8) → Option S) (encode : S → List (BitVec 8))
    (encode_len : ∀ s, (encode s).length = size)
    (decode_encode : ∀ s, decode (encode s) = some s) :
    (StructCodec.ofBytes size decode encode encode_len decode_encode).toByteLayout.NonVacuous :=
  fun s => ⟨encode s, encode_len s, rfl⟩

/-! ## Tabulator & Word/Byte Conversion Lemmas -/

@[simp] theorem tabulateWords_length (n : Nat) (f : Nat → BitVec 64) :
    (tabulateWords n f).length = n := by
  induction n generalizing f with
  | zero => rfl
  | succ n ih => simp [tabulateWords, ih]

theorem tabulateWords_getElem (n : Nat) (f : Nat → BitVec 64) (i : Nat)
    (hi : i < (tabulateWords n f).length) :
    (tabulateWords n f)[i]'hi = f i := by
  induction n generalizing f i with
  | zero => simp [tabulateWords] at hi
  | succ n ih =>
    cases i with
    | zero => rfl
    | succ i =>
      exact ih (fun k => f (k + 1)) i (by
        rw [tabulateWords_length]
        rw [tabulateWords_length] at hi
        omega)

theorem tabulateWords_getD : ∀ (n : Nat) (f : Nat → BitVec 64) (i : Nat),
    i < n → (tabulateWords n f).getD i 0#64 = f i
  | 0, _, _, hi => absurd hi (Nat.not_lt_zero _)
  | _ + 1, _, 0, _ => rfl
  | n + 1, f, i + 1, hi =>
      tabulateWords_getD n (fun k => f (k + 1)) i (Nat.lt_of_succ_lt_succ hi)

theorem tabulateWords_set (n : Nat) (f : Nat → BitVec 64) (i : Nat) (v : BitVec 64) :
    (tabulateWords n f).set i v = tabulateWords n (updWord f i v) := by
  induction n generalizing f i with
  | zero => rfl
  | succ n ih =>
    cases i with
    | zero =>
      simp only [tabulateWords, List.set_cons_zero, updWord, Nat.beq_refl, ↓reduceIte]
      rfl
    | succ i =>
      simp only [tabulateWords, List.set_cons_succ]
      have h0 : updWord f (i + 1) v 0 = f 0 := rfl
      have htl : (fun k => updWord f (i + 1) v (k + 1)) = updWord (fun k => f (k + 1)) i v := rfl
      rw [h0, htl, ih (fun k => f (k + 1)) i]

@[simp] theorem tabulateOptWords_length (n : Nat) (f : Nat → Option (BitVec 64)) :
    (tabulateOptWords n f).length = n := by
  induction n generalizing f with
  | zero => rfl
  | succ n ih => simp [tabulateOptWords, ih]

theorem tabulateOptWords_getElem (n : Nat) (f : Nat → Option (BitVec 64)) (i : Nat)
    (hi : i < (tabulateOptWords n f).length) :
    (tabulateOptWords n f)[i]'hi = f i := by
  induction n generalizing f i with
  | zero => simp [tabulateOptWords] at hi
  | succ n ih =>
    cases i with
    | zero => rfl
    | succ i =>
      exact ih (fun k => f (k + 1)) i (by
        rw [tabulateOptWords_length]
        rw [tabulateOptWords_length] at hi
        omega)

theorem tabulateOptWords_set (n : Nat) (f : Nat → Option (BitVec 64))
    (i : Nat) (v : Option (BitVec 64)) :
    (tabulateOptWords n f).set i v = tabulateOptWords n (updOptWord f i v) := by
  induction n generalizing f i with
  | zero => rfl
  | succ n ih =>
    cases i with
    | zero =>
      simp only [tabulateOptWords, List.set_cons_zero, updOptWord, Nat.beq_refl, ↓reduceIte]
      rfl
    | succ i =>
      simp only [tabulateOptWords, List.set_cons_succ]
      have h0 : updOptWord f (i + 1) v 0 = f 0 := rfl
      have htl :
          (fun k => updOptWord f (i + 1) v (k + 1)) = updOptWord (fun k => f (k + 1)) i v := rfl
      rw [h0, htl, ih (fun k => f (k + 1)) i]

theorem tabulateOptWords_some (n : Nat) (f : Nat → BitVec 64) :
    tabulateOptWords n (fun i => some (f i)) = (tabulateWords n f).map some := by
  induction n generalizing f with
  | zero => rfl
  | succ n ih => simp [tabulateOptWords, tabulateWords, ih]

theorem tabulateOptWords_none (n : Nat) :
    tabulateOptWords n (fun _ => none) = List.replicate n none := by
  induction n with
  | zero => rfl
  | succ n ih => simp [tabulateOptWords, List.replicate_succ, ih]

@[simp] theorem wordsToOptBytes_nil : wordsToOptBytes [] = [] := rfl

@[simp] theorem wordsToOptBytes_cons_some (w : BitVec 64) (ws : List (Option (BitVec 64))) :
    wordsToOptBytes (some w :: ws) = (Arm64.leBytes64 w).map some ++ wordsToOptBytes ws := rfl

@[simp] theorem wordsToOptBytes_cons_none (ws : List (Option (BitVec 64))) :
    wordsToOptBytes (none :: ws) = List.replicate 8 none ++ wordsToOptBytes ws := rfl

theorem wordsToOptBytes_append (ws1 ws2 : List (Option (BitVec 64))) :
    wordsToOptBytes (ws1 ++ ws2) = wordsToOptBytes ws1 ++ wordsToOptBytes ws2 :=
  List.flatMap_append

@[simp] theorem wordsToOptBytes_length (ws : List (Option (BitVec 64))) :
    (wordsToOptBytes ws).length = 8 * ws.length := by
  induction ws with
  | nil => rfl
  | cons x rest ih =>
    cases x with
    | none =>
      simp only [wordsToOptBytes_cons_none, List.length_append, List.length_replicate,
        List.length_cons, ih]
      omega
    | some w =>
      simp only [wordsToOptBytes_cons_some, List.length_append, List.length_map,
        Carbon.Pure.leBytes64_length, List.length_cons, ih]
      omega

@[simp] theorem allWordsToBytes_length (ws : List (BitVec 64)) :
    (allWordsToBytes ws).length = 8 * ws.length := by
  induction ws with
  | nil => rfl
  | cons w rest ih =>
    simp only [allWordsToBytes, List.flatMap_cons, List.length_append,
      Carbon.Pure.leBytes64_length, List.length_cons] at ih ⊢
    omega

theorem wordsToOptBytes_some_eq (ws : List (BitVec 64)) :
    wordsToOptBytes (ws.map some) = (allWordsToBytes ws).map some := by
  induction ws with
  | nil => rfl
  | cons w rest ih =>
    simp [allWordsToBytes, wordsToOptBytes_cons_some, ih]

private theorem replicate_append {α : Type} (m n : Nat) (a : α) :
    List.replicate m a ++ List.replicate n a = List.replicate (m + n) a := by
  induction m with
  | zero => simp
  | succ m ih =>
    rw [List.replicate_succ, List.cons_append, ih, show m + 1 + n = (m + n) + 1 by omega,
      List.replicate_succ]

theorem wordsToOptBytes_replicate_none (n : Nat) :
    wordsToOptBytes (List.replicate n none) = List.replicate (8 * n) none := by
  induction n with
  | zero => rfl
  | succ n ih =>
    rw [List.replicate_succ, wordsToOptBytes_cons_none, ih, replicate_append]
    congr 1
    omega

/-- Non-vacuity is preserved by `WordLayout.toByteLayout`. -/
theorem WordLayout.toByteLayout_nonVacuous {α : Type} {L : WordLayout α}
    (h : L.NonVacuous) : L.toByteLayout.NonVacuous := by
  intro v
  obtain ⟨ws, hlen, hrel⟩ := h v
  refine ⟨allWordsToBytes ws, ?_, ws, hlen, hrel, rfl⟩
  simp [WordLayout.toByteLayout, hlen]

/-! ## Pure Bit-Slice & Zero-Run Byte Lemmas -/

private theorem extractLsb'_append_low_8 (hi lo : BitVec 32) (s : Nat) (hs : s + 8 ≤ 32) :
    (hi ++ lo).extractLsb' s 8 = lo.extractLsb' s 8 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i
  by_cases hi8 : i < 8
  · simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append, hi8, decide_true, Bool.true_and]
    have hlt : s + i < 32 := by omega
    simp [hlt]
  · simp [BitVec.getLsbD_extractLsb', hi8]

private theorem extractLsb'_append_high_8 (hi lo : BitVec 32) (s : Nat) (hs : 32 ≤ s) :
    (hi ++ lo).extractLsb' s 8 = hi.extractLsb' (s - 32) 8 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i
  by_cases hi8 : i < 8
  · simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append, hi8, decide_true, Bool.true_and]
    have hge : ¬ (s + i < 32) := by omega
    simp [hge, show s + i - 32 = s - 32 + i by omega]
  · simp [BitVec.getLsbD_extractLsb', hi8]

private theorem extractLsb'_extractLsb'_8 (w : BitVec 64) (s1 s2 : Nat) (hs2 : s2 + 8 ≤ 32) :
    (w.extractLsb' s1 32).extractLsb' s2 8 = w.extractLsb' (s1 + s2) 8 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i
  by_cases hi8 : i < 8
  · have hlt : s2 + i < 32 := by omega
    simp [hi8, hlt, Nat.add_assoc]
  · simp [BitVec.getLsbD_extractLsb', hi8]

/-- Encode a concatenated 64-bit word `hi ++ lo` as `leBytes32 lo ++ leBytes32 hi`. -/
theorem leBytes64_append32 (hi lo : BitVec 32) :
    Arm64.leBytes64 (hi ++ lo) = Arm64.leBytes32 lo ++ Arm64.leBytes32 hi := by
  simp only [Arm64.leBytes64, Arm64.leBytes32, List.cons_append, List.nil_append,
    extractLsb'_append_low_8 hi lo 0 (by omega),
    extractLsb'_append_low_8 hi lo 8 (by omega),
    extractLsb'_append_low_8 hi lo 16 (by omega),
    extractLsb'_append_low_8 hi lo 24 (by omega),
    extractLsb'_append_high_8 hi lo 32 (by omega),
    extractLsb'_append_high_8 hi lo 40 (by omega),
    extractLsb'_append_high_8 hi lo 48 (by omega),
    extractLsb'_append_high_8 hi lo 56 (by omega)]

/-- Split `leBytes64 w` into low and high 32-bit `leBytes32` halves. -/
theorem leBytes64_split32 (w : BitVec 64) :
    Arm64.leBytes64 w =
      Arm64.leBytes32 (w.extractLsb' 0 32) ++ Arm64.leBytes32 (w.extractLsb' 32 32) := by
  simp only [Arm64.leBytes64, Arm64.leBytes32, List.cons_append, List.nil_append,
    extractLsb'_extractLsb'_8 w 0 0 (by omega),
    extractLsb'_extractLsb'_8 w 0 8 (by omega),
    extractLsb'_extractLsb'_8 w 0 16 (by omega),
    extractLsb'_extractLsb'_8 w 0 24 (by omega),
    extractLsb'_extractLsb'_8 w 32 0 (by omega),
    extractLsb'_extractLsb'_8 w 32 8 (by omega),
    extractLsb'_extractLsb'_8 w 32 16 (by omega),
    extractLsb'_extractLsb'_8 w 32 24 (by omega)]

/-- Byte-level encoding of `setWordLo32 w lo`. -/
theorem leBytes64_setWordLo32 (w : BitVec 64) (lo : BitVec 32) :
    Arm64.leBytes64 (setWordLo32 w lo) =
      Arm64.leBytes32 lo ++ Arm64.leBytes32 (w.extractLsb' 32 32) :=
  leBytes64_append32 (w.extractLsb' 32 32) lo

/-- Byte-level encoding of `setWordHi32 w hi`. -/
theorem leBytes64_setWordHi32 (w : BitVec 64) (hi : BitVec 32) :
    Arm64.leBytes64 (setWordHi32 w hi) =
      Arm64.leBytes32 (w.extractLsb' 0 32) ++ Arm64.leBytes32 hi :=
  leBytes64_append32 hi (w.extractLsb' 0 32)

/-- Byte-level encoding of `setWordByte w lane b` equals `(Arm64.leBytes64 w).set lane b`. -/
theorem leBytes64_setWordByte (w : BitVec 64) (lane : Nat) (b : BitVec 8) :
    Arm64.leBytes64 (setWordByte w lane b) = (Arm64.leBytes64 w).set lane b := by
  unfold setWordByte
  have hlen : ((Arm64.leBytes64 w).set lane b).length = 8 := by
    simp [Carbon.Pure.leBytes64_length]
  rw [Carbon.Pure.leBytes64_word64OfBytesLE (by omega)]
  simp [List.take_of_length_le (by omega : ((Arm64.leBytes64 w).set lane b).length ≤ 8)]

@[simp] theorem leBytes16_zero : Arm64.leBytes16 0#16 = List.replicate 2 (0#8) := rfl

@[simp] theorem leBytes32_zero : Arm64.leBytes32 0#32 = List.replicate 4 (0#8) := rfl

@[simp] theorem leBytes64_zero : Arm64.leBytes64 0#64 = List.replicate 8 (0#8) := rfl

@[simp] theorem leBytes128_zero : Arm64.leBytes128 0#128 = List.replicate 16 (0#8) := rfl

/-- Concatenate two adjacent zero-byte runs into a single `List.replicate`. -/
theorem replicate_zero_append (m n : Nat) :
    List.replicate m (0#8) ++ List.replicate n (0#8) = List.replicate (m + n) (0#8) :=
  replicate_append m n 0#8

/-! ## `O(1)` `writeOptSlice` & `writeRWRegions` Store Coalescing Laws -/

/-- Two consecutive adjacent `writeOptSlice` updates coalesce unconditionally into a single
    `writeOptSlice` with concatenated payload `bs1 ++ bs2`. -/
theorem writeOptSlice_coalesce_adjacent
    (obs bs1 bs2 : List (Option (BitVec 8))) (off : Nat) :
    writeOptSlice (writeOptSlice obs off bs1) (off + bs1.length) bs2 =
      writeOptSlice obs off (bs1 ++ bs2) := by
  unfold writeOptSlice
  by_cases hle : off ≤ obs.length
  · have hlen : (obs.take off ++ bs1).length = off + bs1.length := by
      simp [List.length_take_of_le hle]
    have htake :
        (obs.take off ++ bs1 ++ obs.drop (off + bs1.length)).take (off + bs1.length) =
          obs.take off ++ bs1 := by
      rw [List.take_append_of_le_length (by omega), List.take_of_length_le (by omega)]
    have hdrop :
        (obs.take off ++ bs1 ++ obs.drop (off + bs1.length)).drop (off + bs1.length + bs2.length) =
          obs.drop (off + (bs1 ++ bs2).length) := by
      rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append, hlen,
        show off + bs1.length + bs2.length - (off + bs1.length) = bs2.length by omega,
        List.drop_drop, List.length_append, Nat.add_assoc]
    rw [htake, hdrop]
    simp [List.append_assoc]
  · have hlt : obs.length < off := by omega
    have htake0 : obs.take off = obs := List.take_of_length_le (by omega)
    have hdrop0 : obs.drop (off + bs1.length) = [] := List.drop_eq_nil_of_le (by omega)
    have hdrop12 : obs.drop (off + (bs1 ++ bs2).length) = [] :=
      List.drop_eq_nil_of_le (by simp; omega)
    rw [htake0, hdrop0, hdrop12, List.append_nil, List.append_nil]
    have hlen1 : (obs ++ bs1).length ≤ off + bs1.length := by simp; omega
    have hlen2 : (obs ++ bs1).length ≤ off + bs1.length + bs2.length := by omega
    rw [List.take_of_length_le hlen1, List.drop_eq_nil_of_le hlen2, List.append_nil,
      List.append_assoc]

/-- Writing an empty patch at an in-bounds offset leaves `obs` unchanged. -/
theorem writeOptSlice_nil (obs : List (Option (BitVec 8))) (off : Nat) :
    writeOptSlice obs off [] = obs := by
  simp [writeOptSlice]

/-- Two disjoint in-bounds `writeOptSlice` updates commute (for out-of-order store reordering). -/
theorem writeOptSlice_comm_disjoint
    (obs bs1 bs2 : List (Option (BitVec 8))) (off1 off2 : Nat)
    (h1 : off1 + bs1.length ≤ obs.length)
    (h2 : off2 + bs2.length ≤ obs.length)
    (hdisj : off1 + bs1.length ≤ off2 ∨ off2 + bs2.length ≤ off1) :
    writeOptSlice (writeOptSlice obs off1 bs1) off2 bs2 =
      writeOptSlice (writeOptSlice obs off2 bs2) off1 bs1 := by
  have hlen1 : (writeOptSlice obs off1 bs1).length = obs.length := writeOptSlice_length h1
  have hlen2 : (writeOptSlice obs off2 bs2).length = obs.length := writeOptSlice_length h2
  have hlenL : (writeOptSlice (writeOptSlice obs off1 bs1) off2 bs2).length = obs.length := by
    rw [writeOptSlice_length (by omega), hlen1]
  have hlenR : (writeOptSlice (writeOptSlice obs off2 bs2) off1 bs1).length = obs.length := by
    rw [writeOptSlice_length (by omega), hlen2]
  have get_write : ∀ (xs p : List (Option (BitVec 8))) (o k : Nat)
      (hp : o + p.length ≤ xs.length) (hk : k < (writeOptSlice xs o p).length),
      (writeOptSlice xs o p)[k]'hk =
        if hlo : o ≤ k then
          if hhi : k < o + p.length then
            p[k - o]'(by omega)
          else
            xs[k]'(by rw [writeOptSlice_length hp] at hk; exact hk)
        else
          xs[k]'(by rw [writeOptSlice_length hp] at hk; exact hk) := by
    intro xs p o k hp hk
    have htk : (xs.take o).length = o := List.length_take_of_le (by omega)
    simp only [writeOptSlice]
    by_cases hlo : o ≤ k
    · simp only [hlo, ↓reduceDIte]
      by_cases hhi : k < o + p.length
      · simp only [hhi, ↓reduceDIte]
        rw [List.getElem_append_left (by simp [htk]; omega),
          List.getElem_append_right (by omega)]
        simp [htk]
      · simp only [hhi, ↓reduceDIte]
        rw [List.getElem_append_right (by simp [htk]; omega), List.getElem_drop]
        congr 1
        simp [htk]; omega
    · simp only [hlo, ↓reduceDIte]
      rw [List.getElem_append_left (by simp [htk]; omega),
        List.getElem_append_left (by omega), List.getElem_take]
  apply List.ext_getElem (by omega)
  intro k hkL hkR
  rw [get_write _ _ _ _ (by omega) hkL, get_write _ _ _ _ (by omega) hkR]
  by_cases h2lo : off2 ≤ k
  · by_cases h2hi : k < off2 + bs2.length
    · have hnot1 : ¬ (off1 ≤ k ∧ k < off1 + bs1.length) := by omega
      simp only [h2lo, h2hi, ↓reduceDIte]
      by_cases h1lo : off1 ≤ k
      · have h1hi : ¬ (k < off1 + bs1.length) := by omega
        simp only [h1lo, h1hi, ↓reduceDIte]
        rw [get_write _ _ _ _ h2]
        simp [h2lo, h2hi]
      · simp only [h1lo, ↓reduceDIte]
        rw [get_write _ _ _ _ h2]
        simp [h2lo, h2hi]
    · simp only [h2lo, h2hi, ↓reduceDIte]
      rw [get_write _ _ _ _ h1]
      by_cases h1lo : off1 ≤ k
      · by_cases h1hi : k < off1 + bs1.length
        · simp [h1lo, h1hi]
        · simp only [h1lo, h1hi, ↓reduceDIte]
          rw [get_write _ _ _ _ h2]
          simp [h2lo, h2hi]
      · simp only [h1lo, ↓reduceDIte]
        rw [get_write _ _ _ _ h2]
        simp [h2lo, h2hi]
  · simp only [h2lo, ↓reduceDIte]
    rw [get_write _ _ _ _ h1]
    by_cases h1lo : off1 ≤ k
    · by_cases h1hi : k < off1 + bs1.length
      · simp [h1lo, h1hi]
      · simp only [h1lo, h1hi, ↓reduceDIte]
        rw [get_write _ _ _ _ h2]
        simp [h2lo]
    · simp only [h1lo, ↓reduceDIte]
      rw [get_write _ _ _ _ h2]
      simp [h2lo]

private theorem sub_add_ofNat_toNat (a base : BitVec 64) {n : Nat}
    (hnoWrap : (a - base).toNat + n < 2 ^ 64) :
    (a + BitVec.ofNat 64 n - base).toNat = (a - base).toNat + n := by
  have heq : a + BitVec.ofNat 64 n - base = (a - base) + BitVec.ofNat 64 n := by
    apply BitVec.eq_of_toNat_eq
    simp only [BitVec.toNat_add, BitVec.toNat_sub, BitVec.toNat_ofNat]
    omega
  rw [heq, BitVec.toNat_add, BitVec.toNat_ofNat]
  have hn : n < 2 ^ 64 := by omega
  rw [Nat.mod_eq_of_lt hn, Nat.mod_eq_of_lt hnoWrap]

private theorem addr_eq_base_add_sub_toNat (base a : BitVec 64) :
    a = base + BitVec.ofNat 64 (a - base).toNat := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_add, BitVec.toNat_ofNat, BitVec.toNat_sub]
  have ha := a.isLt
  have hb := base.isLt
  omega

/-- Single-region non-wrapping invariant (`base + len ≤ 2^64` and `len < 2^64`). -/
@[expose] def RegionNonWrapping (r : RWRegion) : Prop :=
  r.1.toNat + r.2.length ≤ 2 ^ 64 ∧ r.2.length < 2 ^ 64

/-- Pairwise disjointness and non-wrapping invariant for a list of `RWRegion`s. -/
@[expose] def RegionsDisjoint : List RWRegion → Prop
  | [] => True
  | r :: rest =>
      RegionNonWrapping r ∧
      (∀ r' ∈ rest,
        r.2.length = 0 ∨ r'.2.length = 0 ∨
        r.1.toNat + r.2.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ r.1.toNat) ∧
      RegionsDisjoint rest

private theorem rwBytesOwn_nonWrapping (base : BitVec 64) (obs : List (Option (BitVec 8))) :
    rwBytesOwn base obs ⊢ ⌜RegionNonWrapping (base, obs)⌝ := by
  by_cases hpos : 0 < obs.length
  · refine Entails.trans (rwBytesOwn_va_bound hpos) ?_
    refine pure_elim fun hva => pure_intro ?_
    dsimp only [RegionNonWrapping]
    unfold USER_VA_LIMIT at hva
    exact ⟨by omega, by omega⟩
  · have h0 : obs.length = 0 := by omega
    refine pure_intro ?_
    dsimp only [RegionNonWrapping]
    have hb := base.isLt
    exact ⟨by omega, by omega⟩

private theorem entails_pure_and {P : SepProp} {φ ψ : Prop}
    (h1 : P ⊢ ⌜φ⌝) (h2 : P ⊢ ⌜ψ⌝) : P ⊢ ⌜φ ∧ ψ⌝ :=
  Entails.trans (sepAnd_intro h1 h2) (by
    rw [pers_and_eq_sepConj, pure_sepConj_pure]
    exact Entails.rfl)

private theorem rwBytesOwn_disjoint_rwRegionsOwn
    (r : RWRegion) (rest : List RWRegion) :
    (rwBytesOwn r.1 r.2 ∗ rwRegionsOwn rest) ⊢
      ⌜∀ r' ∈ rest,
        r.2.length = 0 ∨ r'.2.length = 0 ∨
        r.1.toNat + r.2.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ r.1.toNat⌝ := by
  induction rest with
  | nil =>
    exact pure_intro (fun _ h => by simp at h)
  | cons r1 tl ih =>
    have hhead : (rwBytesOwn r.1 r.2 ∗ rwRegionsOwn (r1 :: tl)) ⊢
        ⌜r.2.length = 0 ∨ r1.2.length = 0 ∨
          r.1.toNat + r.2.length ≤ r1.1.toNat ∨ r1.1.toNat + r1.2.length ≤ r.1.toNat⌝ := by
      change (rwBytesOwn r.1 r.2 ∗ (rwBytesOwn r1.1 r1.2 ∗ rwRegionsOwn tl)) ⊢ _
      rw [← sepConj_assoc]
      exact Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_disjoint_rwBytesOwn r.1 r.2 r1.1 r1.2)
    have htail : (rwBytesOwn r.1 r.2 ∗ rwRegionsOwn (r1 :: tl)) ⊢
        ⌜∀ r' ∈ tl,
          r.2.length = 0 ∨ r'.2.length = 0 ∨
          r.1.toNat + r.2.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ r.1.toNat⌝ := by
      change (rwBytesOwn r.1 r.2 ∗ (rwBytesOwn r1.1 r1.2 ∗ rwRegionsOwn tl)) ⊢ _
      rw [sepConj_left_comm]
      exact Entails.trans (sepConj_elim_right _ _) ih
    refine Entails.trans (entails_pure_and hhead htail) ?_
    refine pure_elim fun ⟨h1, h2⟩ => pure_intro ?_
    intro r' hr'
    rcases List.mem_cons.mp hr' with rfl | hmem
    · exact h1
    · exact h2 r' hmem

/-- `rwRegionsOwn rw` automatically entails `RegionsDisjoint rw` (non-wrapping and pairwise
    disjoint). -/
theorem rwRegionsOwn_entails_regionsDisjoint (rw : List RWRegion) :
    rwRegionsOwn rw ⊢ ⌜RegionsDisjoint rw⌝ := by
  induction rw with
  | nil => exact pure_intro trivial
  | cons r rest ih =>
    have hnw : rwRegionsOwn (r :: rest) ⊢ ⌜RegionNonWrapping r⌝ :=
      Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_nonWrapping r.1 r.2)
    have hdj : rwRegionsOwn (r :: rest) ⊢
        ⌜∀ r' ∈ rest,
          r.2.length = 0 ∨ r'.2.length = 0 ∨
          r.1.toNat + r.2.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ r.1.toNat⌝ :=
      rwBytesOwn_disjoint_rwRegionsOwn r rest
    have hrest : rwRegionsOwn (r :: rest) ⊢ ⌜RegionsDisjoint rest⌝ :=
      Entails.trans (sepConj_elim_right _ _) ih
    refine Entails.trans (entails_pure_and hnw (entails_pure_and hdj hrest)) ?_
    refine pure_elim fun ⟨h1, h2, h3⟩ => pure_intro ⟨h1, h2, h3⟩

/-- Coalesce two adjacent `writeRWRegions` writes targeting the head region `(base, obs) :: rest`. -/
theorem writeRWRegions_head_coalesce_adjacent
    (base a : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    (bs1 bs2 : List (BitVec 8))
    (hbnd : (a - base).toNat + bs1.length + bs2.length ≤ obs.length)
    (hnoWrap : (a - base).toNat + bs1.length < 2 ^ 64) :
    (writeRWRegions ((base, obs) :: rest) a bs1).bind
        (fun rw' => writeRWRegions rw' (a + BitVec.ofNat 64 bs1.length) bs2) =
      writeRWRegions ((base, obs) :: rest) a (bs1 ++ bs2) := by
  have hb1 : (a - base).toNat + bs1.length ≤ obs.length := by omega
  have h12 : (a - base).toNat + (bs1 ++ bs2).length ≤ obs.length := by
    simp only [List.length_append]; omega
  have hoff2 : (a + BitVec.ofNat 64 bs1.length - base).toNat = (a - base).toNat + bs1.length :=
    sub_add_ofNat_toNat a base hnoWrap
  have hlen1 : (writeOptSlice obs (a - base).toNat (bs1.map some)).length = obs.length :=
    writeOptSlice_length (by simp only [List.length_map]; exact hb1)
  simp only [writeRWRegions, hb1, h12, decide_true, ↓reduceIte, Option.bind_some, hoff2, hlen1,
    hbnd]
  congr 1
  congr 1
  congr 1
  have hmap1 : (bs1.map some).length = bs1.length := by simp
  rw [← hmap1, writeOptSlice_coalesce_adjacent, List.map_append]

/-- Coalesce two adjacent `writeRWRegions` writes on a single region `[(base, obs)]`, handling both
    in-bounds (`some`) and out-of-bounds (`none`) outcomes identically. -/
theorem writeRWRegions_singleton_coalesce_adjacent
    (base a : BitVec 64) (obs : List (Option (BitVec 8))) (bs1 bs2 : List (BitVec 8))
    (hlen : obs.length < 2 ^ 64) :
    (writeRWRegions [(base, obs)] a bs1).bind
        (fun rw' => writeRWRegions rw' (a + BitVec.ofNat 64 bs1.length) bs2) =
      writeRWRegions [(base, obs)] a (bs1 ++ bs2) := by
  by_cases hb1 : (a - base).toNat + bs1.length ≤ obs.length
  · have hnoWrap : (a - base).toNat + bs1.length < 2 ^ 64 := by omega
    by_cases hb12 : (a - base).toNat + bs1.length + bs2.length ≤ obs.length
    · exact writeRWRegions_head_coalesce_adjacent base a obs [] bs1 bs2 hb12 hnoWrap
    · have hoff2 : (a + BitVec.ofNat 64 bs1.length - base).toNat = (a - base).toNat + bs1.length :=
        sub_add_ofNat_toNat a base hnoWrap
      have hlen1 : (writeOptSlice obs (a - base).toNat (bs1.map some)).length = obs.length :=
        writeOptSlice_length (by simp only [List.length_map]; exact hb1)
      have hnot12 : ¬ ((a - base).toNat + (bs1 ++ bs2).length ≤ obs.length) := by
        simp only [List.length_append]; omega
      simp only [writeRWRegions, hb1, decide_true, ↓reduceIte, Option.bind_some, hoff2, hlen1,
        hb12, hnot12, decide_false, Bool.false_eq_true, Option.map_none]
  · have hnot12 : ¬ ((a - base).toNat + (bs1 ++ bs2).length ≤ obs.length) := by
      simp only [List.length_append]; omega
    simp only [writeRWRegions, hb1, hnot12, decide_false, Bool.false_eq_true, ↓reduceIte,
      Option.map_none, Option.bind_none]

private theorem writeRWRegions_nil_of_exists {rw : List RWRegion} {a : BitVec 64}
    (hex : ∃ r ∈ rw, (a - r.1).toNat ≤ r.2.length) :
    writeRWRegions rw a [] = some rw := by
  induction rw with
  | nil =>
    obtain ⟨_, hm, _⟩ := hex
    simp at hm
  | cons r rest ih =>
    rcases r with ⟨base, obs⟩
    by_cases hfit : (a - base).toNat ≤ obs.length
    · simp only [writeRWRegions, List.length_nil, Nat.add_zero, hfit, decide_true, ↓reduceIte,
        List.map_nil, writeOptSlice_nil]
    · simp only [writeRWRegions, List.length_nil, Nat.add_zero, hfit, decide_false,
        Bool.false_eq_true, ↓reduceIte]
      have hex' : ∃ r' ∈ rest, (a - r'.1).toNat ≤ r'.2.length := by
        obtain ⟨r', hm, hr'⟩ := hex
        rcases List.mem_cons.mp hm with rfl | hmem
        · exact absurd hr' hfit
        · exact ⟨r', hmem, hr'⟩
      rw [ih hex']
      rfl

private theorem writeRWRegions_isSome_exists {rw : List RWRegion} {a : BitVec 64}
    {patch : List (BitVec 8)}
    (h : (writeRWRegions rw a patch).isSome = true) :
    ∃ r ∈ rw, (a - r.1).toNat + patch.length ≤ r.2.length := by
  induction rw with
  | nil => simp [writeRWRegions] at h
  | cons r rest ih =>
    rcases r with ⟨base, obs⟩
    by_cases hfit : (a - base).toNat + patch.length ≤ obs.length
    · exact ⟨(base, obs), List.mem_cons_self, hfit⟩
    · simp only [writeRWRegions, hfit, decide_false, Bool.false_eq_true, ↓reduceIte,
        Option.isSome_map] at h
      obtain ⟨r', hmem, hr'⟩ := ih h
      exact ⟨r', List.mem_cons_of_mem _ hmem, hr'⟩

private theorem writeRWRegions_preserves_mem_bounds {rw rw' : List RWRegion} {a : BitVec 64}
    {patch : List (BitVec 8)}
    (hw : writeRWRegions rw a patch = some rw') :
    ∀ r ∈ rw, ∃ r' ∈ rw', r'.1 = r.1 ∧ r'.2.length = r.2.length := by
  induction rw generalizing rw' with
  | nil => simp [writeRWRegions] at hw
  | cons hd rest ih =>
    rcases hd with ⟨base, obs⟩
    by_cases hfit : (a - base).toNat + patch.length ≤ obs.length
    · simp only [writeRWRegions, hfit, decide_true, ↓reduceIte, Option.some.injEq] at hw
      subst hw
      intro r hr
      rcases List.mem_cons.mp hr with rfl | hmem
      · refine ⟨(base, writeOptSlice obs (a - base).toNat (patch.map some)),
          List.mem_cons_self, rfl, ?_⟩
        exact writeOptSlice_length (by simp; exact hfit)
      · exact ⟨r, List.mem_cons_of_mem _ hmem, rfl, rfl⟩
    · simp only [writeRWRegions, hfit, decide_false, Bool.false_eq_true, ↓reduceIte] at hw
      cases hrest : writeRWRegions rest a patch with
      | none => simp [hrest] at hw
      | some rest' =>
        simp only [hrest, Option.map_some, Option.some.injEq] at hw
        subst hw
        intro r hr
        rcases List.mem_cons.mp hr with rfl | hmem
        · exact ⟨(base, obs), List.mem_cons_self, rfl, rfl⟩
        · obtain ⟨r', hmem', hb, hl⟩ := ih hrest r hmem
          exact ⟨r', List.mem_cons_of_mem _ hmem', hb, hl⟩

private theorem writeRWRegions_coalesce_adjacent_pos
    {rw : List RWRegion} {a : BitVec 64} {bs1 bs2 : List (BitVec 8)}
    (hbs1 : 0 < bs1.length) (hbs2 : 0 < bs2.length)
    (hdisj : RegionsDisjoint rw)
    (hfit : (writeRWRegions rw a (bs1 ++ bs2)).isSome = true) :
    (writeRWRegions rw a bs1).bind
        (fun rw' => writeRWRegions rw' (a + BitVec.ofNat 64 bs1.length) bs2) =
      writeRWRegions rw a (bs1 ++ bs2) := by
  induction rw with
  | nil => simp [writeRWRegions] at hfit
  | cons hd rest ih =>
    rcases hd with ⟨base, obs⟩
    rcases hdisj with ⟨⟨hnwSum, hnwLen⟩, hhdDisj, hrestDisj⟩
    dsimp only at hnwSum hnwLen
    by_cases hhead : (a - base).toNat + (bs1 ++ bs2).length ≤ obs.length
    · have hbnd : (a - base).toNat + bs1.length + bs2.length ≤ obs.length := by
        simp only [List.length_append] at hhead; omega
      have hnoWrap : (a - base).toNat + bs1.length < 2 ^ 64 := by omega
      exact writeRWRegions_head_coalesce_adjacent base a obs rest bs1 bs2 hbnd hnoWrap
    · simp only [writeRWRegions, hhead, decide_false, Bool.false_eq_true, ↓reduceIte,
        Option.isSome_map] at hfit
      obtain ⟨r', hr'Mem, hr'Fit⟩ := writeRWRegions_isSome_exists hfit
      have hr'NW : RegionNonWrapping r' := by
        clear hfit hhead ih hhdDisj
        induction rest with
        | nil => simp at hr'Mem
        | cons x xs ihx =>
          rcases hrestDisj with ⟨hxNW, _, hxsDisj⟩
          rcases List.mem_cons.mp hr'Mem with rfl | hmem
          · exact hxNW
          · exact ihx hxsDisj hmem
      have hmiss1 : ¬ ((a - base).toNat + bs1.length ≤ obs.length) := by
        by_cases hobs0 : obs.length = 0
        · omega
        · have hdisj' := hhdDisj r' hr'Mem
          have hr'Pos : r'.2.length ≠ 0 := by simp at hr'Fit; omega
          have hsep : base.toNat + obs.length ≤ r'.1.toNat ∨
              r'.1.toNat + r'.2.length ≤ base.toNat := by
            rcases hdisj' with h | h | h | h
            · exact absurd h hobs0
            · exact absurd h hr'Pos
            · exact Or.inl h
            · exact Or.inr h
          exact not_in_region_of_disjoint
            (addr_eq_base_add_sub_toNat r'.1 a)
            hbs1
            (by simp only [List.length_append] at hr'Fit; omega)
            hnwSum
            hr'NW.1
            hsep
      have hmiss2 : ¬ ((a + BitVec.ofNat 64 bs1.length - base).toNat + bs2.length ≤ obs.length) := by
        by_cases hobs0 : obs.length = 0
        · omega
        · have hdisj' := hhdDisj r' hr'Mem
          have hr'Pos : r'.2.length ≠ 0 := by simp at hr'Fit; omega
          have hsep : base.toNat + obs.length ≤ r'.1.toNat ∨
              r'.1.toNat + r'.2.length ≤ base.toNat := by
            rcases hdisj' with h | h | h | h
            · exact absurd h hobs0
            · exact absurd h hr'Pos
            · exact Or.inl h
            · exact Or.inr h
          have haddr2 : a + BitVec.ofNat 64 bs1.length =
              r'.1 + BitVec.ofNat 64 ((a - r'.1).toNat + bs1.length) := by
            rw [BitVec.ofNat_add, ← BitVec.add_assoc, ← addr_eq_base_add_sub_toNat r'.1 a]
          exact not_in_region_of_disjoint
            haddr2
            hbs2
            (by simp only [List.length_append] at hr'Fit; omega)
            hnwSum
            hr'NW.1
            hsep
      have hih := ih hrestDisj hfit
      simp only [writeRWRegions, hmiss1, hhead, decide_false, Bool.false_eq_true, ↓reduceIte]
      cases h1 : writeRWRegions rest a bs1 with
      | none =>
        rw [h1] at hih
        simp only [Option.map_none, Option.bind_none] at hih ⊢
        rw [← hih]
        rfl
      | some rest1 =>
        rw [h1] at hih
        simp only [Option.map_some, Option.bind_some, writeRWRegions, hmiss2, decide_false,
          Bool.false_eq_true, ↓reduceIte] at hih ⊢
        rw [hih]

/-- Coalesce two adjacent `writeRWRegions` writes over arbitrary pairwise-disjoint non-wrapping
    regions `rw`, provided the combined write fits inside some region of `rw`. -/
theorem writeRWRegions_coalesce_adjacent
    {rw : List RWRegion} {a : BitVec 64} {bs1 bs2 : List (BitVec 8)}
    (hdisj : RegionsDisjoint rw)
    (hfit : (writeRWRegions rw a (bs1 ++ bs2)).isSome = true) :
    (writeRWRegions rw a bs1).bind
        (fun rw' => writeRWRegions rw' (a + BitVec.ofNat 64 bs1.length) bs2) =
      writeRWRegions rw a (bs1 ++ bs2) := by
  by_cases h1 : bs1.length = 0
  · have hbs1 : bs1 = [] := List.eq_nil_of_length_eq_zero h1
    subst hbs1
    obtain ⟨r, hrMem, hrFit⟩ := writeRWRegions_isSome_exists hfit
    have hnil : writeRWRegions rw a [] = some rw :=
      writeRWRegions_nil_of_exists ⟨r, hrMem, by simp only [List.nil_append] at hrFit; omega⟩
    simp [hnil]
  · by_cases h2 : bs2.length = 0
    · have hbs2 : bs2 = [] := List.eq_nil_of_length_eq_zero h2
      subst hbs2
      simp only [List.append_nil] at hfit ⊢
      obtain ⟨r, hrMem, hrFit⟩ := writeRWRegions_isSome_exists hfit
      have hrNW : RegionNonWrapping r := by
        clear hfit
        induction rw with
        | nil => simp at hrMem
        | cons x xs ih =>
          rcases hdisj with ⟨hxNW, _, hxs⟩
          rcases List.mem_cons.mp hrMem with rfl | hmem
          · exact hxNW
          · exact ih hxs hmem
      cases hw1 : writeRWRegions rw a bs1 with
      | none => simp [hw1] at hfit
      | some rw1 =>
        simp only [Option.bind_some]
        obtain ⟨r', hr'Mem, hr'Base, hr'Len⟩ := writeRWRegions_preserves_mem_bounds hw1 r hrMem
        have hnoWrap : (a - r.1).toNat + bs1.length < 2 ^ 64 := by
          have := hrNW.2; omega
        have hoff2 : (a + BitVec.ofNat 64 bs1.length - r'.1).toNat =
            (a - r.1).toNat + bs1.length := by
          rw [hr'Base]
          exact sub_add_ofNat_toNat a r.1 hnoWrap
        exact writeRWRegions_nil_of_exists ⟨r', hr'Mem, by omega⟩
    · exact writeRWRegions_coalesce_adjacent_pos (by omega) (by omega) hdisj hfit

/-- Coalesce two adjacent zero-run `writeRWRegions` writes over pairwise-disjoint regions `rw`. -/
theorem writeRWRegions_coalesce_zero
    {rw : List RWRegion} {a : BitVec 64} {m n : Nat}
    (hdisj : RegionsDisjoint rw)
    (hfit : (writeRWRegions rw a (List.replicate (m + n) 0#8)).isSome = true) :
    (writeRWRegions rw a (List.replicate m 0#8)).bind
        (fun rw' => writeRWRegions rw' (a + BitVec.ofNat 64 m) (List.replicate n 0#8)) =
      writeRWRegions rw a (List.replicate (m + n) 0#8) := by
  have hrep := replicate_zero_append m n
  have hfit' :
      (writeRWRegions rw a (List.replicate m 0#8 ++ List.replicate n 0#8)).isSome = true := by
    rwa [hrep]
  have h := writeRWRegions_coalesce_adjacent (bs1 := List.replicate m 0#8)
    (bs2 := List.replicate n 0#8) hdisj hfit'
  simpa only [List.length_replicate, hrep] using h

/-- Coalesce two adjacent zero-run `writeRWRegions` writes hitting the head region. -/
theorem writeRWRegions_head_coalesce_zero
    (base a : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion) (m n : Nat)
    (hbnd : (a - base).toNat + m + n ≤ obs.length)
    (hnoWrap : (a - base).toNat + m < 2 ^ 64) :
    (writeRWRegions ((base, obs) :: rest) a (List.replicate m 0#8)).bind
        (fun rw' => writeRWRegions rw' (a + BitVec.ofNat 64 m) (List.replicate n 0#8)) =
      writeRWRegions ((base, obs) :: rest) a (List.replicate (m + n) 0#8) := by
  have h := writeRWRegions_head_coalesce_adjacent base a obs rest
    (List.replicate m 0#8) (List.replicate n 0#8)
    (by simp only [List.length_replicate]; exact hbnd)
    (by simp only [List.length_replicate]; exact hnoWrap)
  simpa only [List.length_replicate, replicate_zero_append] using h

/-- Coalesce two adjacent zero-run `writeRWRegions` writes on a single region `[(base, obs)]`. -/
theorem writeRWRegions_singleton_coalesce_zero
    (base a : BitVec 64) (obs : List (Option (BitVec 8))) (m n : Nat)
    (hlen : obs.length < 2 ^ 64) :
    (writeRWRegions [(base, obs)] a (List.replicate m 0#8)).bind
        (fun rw' => writeRWRegions rw' (a + BitVec.ofNat 64 m) (List.replicate n 0#8)) =
      writeRWRegions [(base, obs)] a (List.replicate (m + n) 0#8) := by
  have h := writeRWRegions_singleton_coalesce_adjacent base a obs
    (List.replicate m 0#8) (List.replicate n 0#8) hlen
  simpa only [List.length_replicate, replicate_zero_append] using h

/-- Commute two disjoint in-bounds `writeRWRegions` writes hitting the head region. -/
theorem writeRWRegions_head_comm_disjoint
    (base a1 a2 : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    (bs1 bs2 : List (BitVec 8))
    (h1 : (a1 - base).toNat + bs1.length ≤ obs.length)
    (h2 : (a2 - base).toNat + bs2.length ≤ obs.length)
    (hdisj : (a1 - base).toNat + bs1.length ≤ (a2 - base).toNat ∨
             (a2 - base).toNat + bs2.length ≤ (a1 - base).toNat) :
    (writeRWRegions ((base, obs) :: rest) a1 bs1).bind
        (fun rw' => writeRWRegions rw' a2 bs2) =
      (writeRWRegions ((base, obs) :: rest) a2 bs2).bind
        (fun rw' => writeRWRegions rw' a1 bs1) := by
  have hlen1 : (writeOptSlice obs (a1 - base).toNat (bs1.map some)).length = obs.length :=
    writeOptSlice_length (by simp; exact h1)
  have hlen2 : (writeOptSlice obs (a2 - base).toNat (bs2.map some)).length = obs.length :=
    writeOptSlice_length (by simp; exact h2)
  simp only [writeRWRegions, h1, h2, decide_true, ↓reduceIte, Option.bind_some, hlen1, hlen2]
  congr 1; congr 1; congr 1
  exact writeOptSlice_comm_disjoint obs (bs1.map some) (bs2.map some)
    (a1 - base).toNat (a2 - base).toNat (by simp; exact h1) (by simp; exact h2) (by simpa using hdisj)

/-- Equal-length overwrite at the same address in the head region keeps only the second write. -/
theorem writeRWRegions_head_overwrite_same
    (base a : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    (bs1 bs2 : List (BitVec 8))
    (hbnd : (a - base).toNat + bs1.length ≤ obs.length)
    (hlen : bs1.length = bs2.length) :
    (writeRWRegions ((base, obs) :: rest) a bs1).bind
        (fun rw' => writeRWRegions rw' a bs2) =
      writeRWRegions ((base, obs) :: rest) a bs2 := by
  have hbnd2 : (a - base).toNat + bs2.length ≤ obs.length := by omega
  have hlen1 : (writeOptSlice obs (a - base).toNat (bs1.map some)).length = obs.length :=
    writeOptSlice_length (by simp; exact hbnd)
  simp only [writeRWRegions, hbnd, hbnd2, decide_true, ↓reduceIte, Option.bind_some, hlen1]
  congr 1; congr 1; congr 1
  exact writeOptSlice_writeOptSlice_same obs (bs1.map some) (bs2.map some)
    (a - base).toNat (by simp; exact hbnd) (by simp [hlen])

/-! ## Out-of-Order & SIMD Word-Window Update Lemmas on `wordsToOptBytes` -/

private theorem list_split_at {α : Type} (xs : List α) (i : Nat) (hi : i < xs.length) :
    xs = xs.take i ++ [xs[i]'hi] ++ xs.drop (i + 1) := by
  have hdrop : xs.drop i = xs[i]'hi :: xs.drop (i + 1) := List.drop_eq_getElem_cons hi
  have h := (List.take_append_drop i xs).symm
  rw [hdrop] at h
  rw [List.append_assoc]
  exact h

private theorem list_set_split {α : Type} (xs : List α) (i : Nat) (v : α) (hi : i < xs.length) :
    xs.set i v = xs.take i ++ [v] ++ xs.drop (i + 1) := by
  have htk : (xs.take i).length = i := List.length_take_of_le (by omega)
  apply List.ext_getElem
  · simp [htk]; omega
  · intro k hk1 hk2
    rw [List.getElem_set]
    by_cases hlt : k < i
    · have hne : i ≠ k := by omega
      simp only [hne, ↓reduceIte]
      rw [List.getElem_append_left (by simp [htk]; omega),
        List.getElem_append_left (by omega), List.getElem_take]
    · by_cases heq : k = i
      · subst heq
        simp only [↓reduceIte]
        rw [List.getElem_append_left (by simp [htk]),
          List.getElem_append_right (by omega)]
        simp [htk]
      · have hne : i ≠ k := by omega
        simp only [hne, ↓reduceIte]
        rw [List.getElem_append_right (by simp [htk]; omega), List.getElem_drop]
        congr 1
        simp [htk]; omega

/-- 64-bit word store (`str x`) at byte offset `8 * idx` inside `wordsToOptBytes ws` updates
    word `idx` in `O(1)` via `ws.set idx (some w)` (even when `ws[idx]` was `none`). -/
theorem writeOptSlice_words_u64 (ws : List (Option (BitVec 64))) (idx : Nat) (w : BitVec 64)
    (hidx : idx < ws.length) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx) ((Arm64.leBytes64 w).map some) =
      wordsToOptBytes (ws.set idx (some w)) := by
  have hws : ws = ws.take idx ++ [ws[idx]'hidx] ++ ws.drop (idx + 1) := list_split_at ws idx hidx
  have hset : ws.set idx (some w) = ws.take idx ++ [some w] ++ ws.drop (idx + 1) :=
    list_set_split ws idx (some w) hidx
  have hpreLen : (wordsToOptBytes (ws.take idx)).length = 8 * idx := by
    rw [wordsToOptBytes_length, List.length_take_of_le (by omega)]
  have hmidLen : (wordsToOptBytes [ws[idx]'hidx]).length = 8 := by
    rw [wordsToOptBytes_length]; rfl
  have hpatchLen : ((Arm64.leBytes64 w).map some).length = 8 := by
    simp [Carbon.Pure.leBytes64_length]
  conv => lhs; rw [hws]
  rw [wordsToOptBytes_append, wordsToOptBytes_append, hset,
    wordsToOptBytes_append, wordsToOptBytes_append]
  unfold writeOptSlice
  have htake :
      (wordsToOptBytes (ws.take idx) ++ wordsToOptBytes [ws[idx]'hidx] ++
        wordsToOptBytes (ws.drop (idx + 1))).take (8 * idx) =
      wordsToOptBytes (ws.take idx) := by
    rw [List.append_assoc, List.take_append_of_le_length (by omega),
      List.take_of_length_le (by omega)]
  have hdrop :
      (wordsToOptBytes (ws.take idx) ++ wordsToOptBytes [ws[idx]'hidx] ++
        wordsToOptBytes (ws.drop (idx + 1))).drop (8 * idx + ((Arm64.leBytes64 w).map some).length) =
      wordsToOptBytes (ws.drop (idx + 1)) := by
    rw [hpatchLen, List.drop_append_of_le_length (by simp [hpreLen, hmidLen])]
    simp [hpreLen, hmidLen]
  rw [htake, hdrop]
  simp [wordsToOptBytes_cons_some]

/-- 16-byte paired 64-bit store (`stp x, x`) at byte offset `8 * idx` inside `wordsToOptBytes ws`
    updates words `idx` and `idx + 1`. -/
theorem writeOptSlice_words_pair64 (ws : List (Option (BitVec 64))) (idx : Nat)
    (w0 w1 : BitVec 64) (hidx : idx + 1 < ws.length) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx)
        ((Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1).map some) =
      wordsToOptBytes ((ws.set idx (some w0)).set (idx + 1) (some w1)) := by
  rw [List.map_append, ← writeOptSlice_coalesce_adjacent]
  rw [writeOptSlice_words_u64 ws idx w0 (by omega)]
  have hlen0 : ((Arm64.leBytes64 w0).map some).length = 8 := by
    simp [Carbon.Pure.leBytes64_length]
  rw [hlen0, show 8 * idx + 8 = 8 * (idx + 1) by omega]
  exact writeOptSlice_words_u64 (ws.set idx (some w0)) (idx + 1) w1 (by simp; omega)

/-- 128-bit SIMD store (`str q`) at byte offset `8 * idx` inside `wordsToOptBytes ws` updates
    words `idx` and `idx + 1`. -/
theorem writeOptSlice_words_u128 (ws : List (Option (BitVec 64))) (idx : Nat) (v : BitVec 128)
    (hidx : idx + 1 < ws.length) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx) ((Arm64.leBytes128 v).map some) =
      wordsToOptBytes
        ((ws.set idx (some (v.extractLsb' 0 64))).set (idx + 1) (some (v.extractLsb' 64 64))) := by
  rw [Carbon.Pure.leBytes128_eq_append_leBytes64]
  exact writeOptSlice_words_pair64 ws idx (v.extractLsb' 0 64) (v.extractLsb' 64 64) hidx

/-- 256-bit SIMD pair store (`stp q, q`) at byte offset `8 * idx` inside `wordsToOptBytes ws`
    updates four consecutive words `idx .. idx + 3`. -/
theorem writeOptSlice_words_u256 (ws : List (Option (BitVec 64))) (idx : Nat)
    (v1 v2 : BitVec 128) (hidx : idx + 3 < ws.length) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx)
        ((Arm64.leBytes128 v1 ++ Arm64.leBytes128 v2).map some) =
      wordsToOptBytes
        ((((ws.set idx (some (v1.extractLsb' 0 64))).set
           (idx + 1) (some (v1.extractLsb' 64 64))).set
           (idx + 2) (some (v2.extractLsb' 0 64))).set
           (idx + 3) (some (v2.extractLsb' 64 64))) := by
  rw [List.map_append, ← writeOptSlice_coalesce_adjacent]
  rw [writeOptSlice_words_u128 ws idx v1 (by omega)]
  have hlen1 : ((Arm64.leBytes128 v1).map some).length = 16 := by
    simp [Carbon.Pure.leBytes128_length]
  rw [hlen1, show 8 * idx + 16 = 8 * (idx + 2) by omega]
  exact writeOptSlice_words_u128 _ (idx + 2) v2 (by simp; omega)

private theorem writeOptSlice_words_subword (ws : List (Option (BitVec 64)))
    (idx subOff : Nat) (old newW : BitVec 64) (patch : List (Option (BitVec 8)))
    (hidx : idx < ws.length) (hold : ws[idx]'hidx = some old)
    (hsub : subOff + patch.length ≤ 8)
    (heq : writeOptSlice ((Arm64.leBytes64 old).map some) subOff patch =
      (Arm64.leBytes64 newW).map some) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx + subOff) patch =
      wordsToOptBytes (ws.set idx (some newW)) := by
  have hws : ws = ws.take idx ++ [some old] ++ ws.drop (idx + 1) := by
    have h := list_split_at ws idx hidx
    rwa [hold] at h
  have hset : ws.set idx (some newW) = ws.take idx ++ [some newW] ++ ws.drop (idx + 1) :=
    list_set_split ws idx (some newW) hidx
  have hpreLen : (wordsToOptBytes (ws.take idx)).length = 8 * idx := by
    rw [wordsToOptBytes_length, List.length_take_of_le (by omega)]
  have hmidLen : ((Arm64.leBytes64 old).map some).length = 8 := by
    simp [Carbon.Pure.leBytes64_length]
  conv => lhs; rw [hws]
  rw [wordsToOptBytes_append, wordsToOptBytes_append, hset,
    wordsToOptBytes_append, wordsToOptBytes_append]
  simp only [wordsToOptBytes_cons_some, wordsToOptBytes_nil, List.append_nil]
  unfold writeOptSlice at heq ⊢
  have htake :
      (wordsToOptBytes (ws.take idx) ++ (Arm64.leBytes64 old).map some ++
        wordsToOptBytes (ws.drop (idx + 1))).take (8 * idx + subOff) =
      wordsToOptBytes (ws.take idx) ++ ((Arm64.leBytes64 old).map some).take subOff := by
    rw [List.append_assoc, List.take_append, hpreLen,
      List.take_of_length_le (by omega),
      show 8 * idx + subOff - 8 * idx = subOff by omega,
      List.take_append_of_le_length (by omega)]
  have hdrop :
      (wordsToOptBytes (ws.take idx) ++ (Arm64.leBytes64 old).map some ++
        wordsToOptBytes (ws.drop (idx + 1))).drop (8 * idx + subOff + patch.length) =
      ((Arm64.leBytes64 old).map some).drop (subOff + patch.length) ++
        wordsToOptBytes (ws.drop (idx + 1)) := by
    rw [List.append_assoc, List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append,
      hpreLen,
      show 8 * idx + subOff + patch.length - 8 * idx = subOff + patch.length by omega,
      List.drop_append]
    have hzero : subOff + patch.length - ((Arm64.leBytes64 old).map some).length = 0 := by omega
    rw [hzero, List.drop_zero]
  rw [htake, hdrop]
  calc
    wordsToOptBytes (ws.take idx) ++ ((Arm64.leBytes64 old).map some).take subOff ++ patch ++
        (((Arm64.leBytes64 old).map some).drop (subOff + patch.length) ++
          wordsToOptBytes (ws.drop (idx + 1)))
      = wordsToOptBytes (ws.take idx) ++
          (((Arm64.leBytes64 old).map some).take subOff ++ patch ++
            ((Arm64.leBytes64 old).map some).drop (subOff + patch.length)) ++
          wordsToOptBytes (ws.drop (idx + 1)) := by
        simp [List.append_assoc]
    _ = wordsToOptBytes (ws.take idx) ++ (Arm64.leBytes64 newW).map some ++
          wordsToOptBytes (ws.drop (idx + 1)) := by
        rw [heq]

/-- Low 32-bit halfword store (`str w, [base, #(8*idx)]`) on an initialized word `ws[idx] = some old`. -/
theorem writeOptSlice_words_u32_lo (ws : List (Option (BitVec 64))) (idx : Nat)
    (old : BitVec 64) (lo : BitVec 32)
    (hidx : idx < ws.length) (hold : ws[idx]'hidx = some old) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx) ((Arm64.leBytes32 lo).map some) =
      wordsToOptBytes (ws.set idx (some (setWordLo32 old lo))) := by
  have h := writeOptSlice_words_subword ws idx 0 old (setWordLo32 old lo)
    ((Arm64.leBytes32 lo).map some) hidx hold (by simp [Carbon.Pure.leBytes32_length]) ?_
  · simpa only [Nat.add_zero] using h
  · rw [leBytes64_split32 old, leBytes64_setWordLo32 old lo, List.map_append, List.map_append]
    unfold writeOptSlice
    have hlen : ((Arm64.leBytes32 (old.extractLsb' 0 32)).map some).length = 4 := by
      simp [Carbon.Pure.leBytes32_length]
    have hlo : ((Arm64.leBytes32 lo).map some).length = 4 := by
      simp [Carbon.Pure.leBytes32_length]
    simp [hlen, hlo]

/-- High 32-bit halfword store (`str w, [base, #(8*idx + 4)]`) on an initialized word `ws[idx] = some old`. -/
theorem writeOptSlice_words_u32_hi (ws : List (Option (BitVec 64))) (idx : Nat)
    (old : BitVec 64) (hi : BitVec 32)
    (hidx : idx < ws.length) (hold : ws[idx]'hidx = some old) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx + 4) ((Arm64.leBytes32 hi).map some) =
      wordsToOptBytes (ws.set idx (some (setWordHi32 old hi))) := by
  refine writeOptSlice_words_subword ws idx 4 old (setWordHi32 old hi)
    ((Arm64.leBytes32 hi).map some) hidx hold (by simp [Carbon.Pure.leBytes32_length]) ?_
  rw [leBytes64_split32 old, leBytes64_setWordHi32 old hi, List.map_append, List.map_append]
  unfold writeOptSlice
  have hlen0 : ((Arm64.leBytes32 (old.extractLsb' 0 32)).map some).length = 4 := by
    simp [Carbon.Pure.leBytes32_length]
  have hlen1 : ((Arm64.leBytes32 (old.extractLsb' 32 32)).map some).length = 4 := by
    simp [Carbon.Pure.leBytes32_length]
  have hhi : ((Arm64.leBytes32 hi).map some).length = 4 := by
    simp [Carbon.Pure.leBytes32_length]
  rw [List.take_append_of_le_length (by omega), List.take_of_length_le (by omega),
    hhi, List.drop_eq_nil_of_le (by simp [hlen0, hlen1]), List.append_nil]

/-- Two adjacent 32-bit stores (`lo` at `8 * idx`, `hi` at `8 * idx + 4`) initialize word `idx`
    to `some (hi ++ lo)` even when `ws[idx]` was previously `none`. -/
theorem writeOptSlice_words_u32_pair (ws : List (Option (BitVec 64))) (idx : Nat)
    (lo hi : BitVec 32) (hidx : idx < ws.length) :
    writeOptSlice
        (writeOptSlice (wordsToOptBytes ws) (8 * idx) ((Arm64.leBytes32 lo).map some))
        (8 * idx + 4) ((Arm64.leBytes32 hi).map some) =
      wordsToOptBytes (ws.set idx (some (hi ++ lo))) := by
  have hloLen : ((Arm64.leBytes32 lo).map some).length = 4 := by
    simp [Carbon.Pure.leBytes32_length]
  rw [← hloLen, writeOptSlice_coalesce_adjacent, ← List.map_append, ← leBytes64_append32 hi lo]
  exact writeOptSlice_words_u64 ws idx (hi ++ lo) hidx

/-- Single-byte store (`strb w, [base, #(8*idx + lane)]`) on an initialized word `ws[idx] = some old`. -/
theorem writeOptSlice_words_u8 (ws : List (Option (BitVec 64))) (idx lane : Nat)
    (old : BitVec 64) (b : BitVec 8)
    (hidx : idx < ws.length) (hlane : lane < 8) (hold : ws[idx]'hidx = some old) :
    writeOptSlice (wordsToOptBytes ws) (8 * idx + lane) [some b] =
      wordsToOptBytes (ws.set idx (some (setWordByte old lane b))) := by
  refine writeOptSlice_words_subword ws idx lane old (setWordByte old lane b)
    [some b] hidx hold (by simp; omega) ?_
  rw [leBytes64_setWordByte old lane b]
  have hsingle : [some b] = ([b] : List (BitVec 8)).map some := rfl
  rw [hsingle, writeSlice_map_some,
    Carbon.Pure.writeSlice_singleton_eq_set (by simp [Carbon.Pure.leBytes64_length]; exact hlane)]

/-- `tabulateOptWords` specialization of `writeOptSlice_words_u64`. -/
theorem writeOptSlice_tabulateOptWords_u64 (n : Nat) (f : Nat → Option (BitVec 64))
    (idx : Nat) (w : BitVec 64) (hidx : idx < n) :
    writeOptSlice (wordsToOptBytes (tabulateOptWords n f)) (8 * idx)
        ((Arm64.leBytes64 w).map some) =
      wordsToOptBytes (tabulateOptWords n (updOptWord f idx (some w))) := by
  rw [writeOptSlice_words_u64 (tabulateOptWords n f) idx w (by simpa using hidx),
    tabulateOptWords_set]

/-- `tabulateOptWords` specialization of `writeOptSlice_words_u128`. -/
theorem writeOptSlice_tabulateOptWords_u128 (n : Nat) (f : Nat → Option (BitVec 64))
    (idx : Nat) (v : BitVec 128) (hidx : idx + 1 < n) :
    writeOptSlice (wordsToOptBytes (tabulateOptWords n f)) (8 * idx)
        ((Arm64.leBytes128 v).map some) =
      wordsToOptBytes (tabulateOptWords n
        (updOptWord (updOptWord f idx (some (v.extractLsb' 0 64)))
          (idx + 1) (some (v.extractLsb' 64 64)))) := by
  rw [writeOptSlice_words_u128 (tabulateOptWords n f) idx v (by simpa using hidx),
    tabulateOptWords_set, tabulateOptWords_set]

/-- `tabulateOptWords` specialization of `writeOptSlice_words_u256`. -/
theorem writeOptSlice_tabulateOptWords_u256 (n : Nat) (f : Nat → Option (BitVec 64))
    (idx : Nat) (v1 v2 : BitVec 128) (hidx : idx + 3 < n) :
    writeOptSlice (wordsToOptBytes (tabulateOptWords n f)) (8 * idx)
        ((Arm64.leBytes128 v1 ++ Arm64.leBytes128 v2).map some) =
      wordsToOptBytes (tabulateOptWords n
        (updOptWord (updOptWord (updOptWord (updOptWord f idx (some (v1.extractLsb' 0 64)))
          (idx + 1) (some (v1.extractLsb' 64 64)))
          (idx + 2) (some (v2.extractLsb' 0 64)))
          (idx + 3) (some (v2.extractLsb' 64 64)))) := by
  rw [writeOptSlice_words_u256 (tabulateOptWords n f) idx v1 v2 (by simpa using hidx),
    tabulateOptWords_set, tabulateOptWords_set, tabulateOptWords_set, tabulateOptWords_set]

/-! ## Separation-Logic Bridges (`ptsToUninit` ↔ `rwBytesOwn` ↔ `PtsToU64Array` / `WordLayout`) -/

/-- Direct entailment from uninitialized `8 * n` bytes to `rwBytesOwn` over `n` uninitialized words. -/
theorem ptsToUninit_entails_wordsToOptBytes_none (base : BitVec 64) (n : Nat) :
    ptsToUninit base (8 * n) ⊢ rwBytesOwn base (wordsToOptBytes (List.replicate n none)) := by
  rw [wordsToOptBytes_replicate_none]
  exact ptsToUninit_to_rwBytesOwn base (8 * n)

/-- Unpack `ptsToUninit base (8 * n)` into a single `rwBytesOwn` word window of `n` `none` slots. -/
theorem ptsToUninit_to_tabulateOptWords (base : BitVec 64) (n : Nat) :
    ptsToUninit base (8 * n) ⊢ |==> rwBytesOwn base (wordsToOptBytes (List.replicate n none)) :=
  Entails.trans (ptsToUninit_entails_wordsToOptBytes_none base n) (bupd_intro _)

/-- Unpack `ptsToUninit base (8 * n)` into `tabulateOptWords n (fun _ => none)`. -/
theorem ptsToUninit_to_tabulateOptWords_fn (base : BitVec 64) (n : Nat) :
    ptsToUninit base (8 * n) ⊢
      |==> rwBytesOwn base (wordsToOptBytes (tabulateOptWords n (fun _ => none))) := by
  rw [tabulateOptWords_none]
  exact ptsToUninit_to_tabulateOptWords base n

/-- Convert a fully initialized `wordsToOptBytes` region into a single-atom `PtsToU64Array`. -/
theorem rwBytesOwn_wordsToOptBytes_entails_ptsToU64Array (base : BitVec 64) (ws : List (BitVec 64)) :
    rwBytesOwn base (wordsToOptBytes (ws.map some)) ⊢ PtsToU64Array base .full ws := by
  rw [wordsToOptBytes_some_eq]
  exact Entails.trans (rwBytesOwn_to_ptsTo base (allWordsToBytes ws))
    (ptsTo_flatMap_entails_PtsToArray (fun w _ => Carbon.Pure.leBytes64_length w))

/-- Convert a `PtsToU64Array` into a fully initialized `wordsToOptBytes` region (given the 64-bit
    byte-length bound `8 * ws.length ≤ 2 ^ 64`). -/
theorem ptsToU64Array_entails_rwBytesOwn_wordsToOptBytes (base : BitVec 64) (ws : List (BitVec 64))
    (h264 : 8 * ws.length ≤ 2 ^ 64) :
    PtsToU64Array base .full ws ⊢ rwBytesOwn base (wordsToOptBytes (ws.map some)) := by
  rw [wordsToOptBytes_some_eq]
  have heq : ptsTo base .full (allWordsToBytes ws) = PtsToU64Array base .full ws :=
    ptsTo_flatMap_eq_PtsToArray (fun w _ => Carbon.Pure.leBytes64_length w) h264
  rw [← heq]
  exact ptsTo_to_rwBytesOwn base (allWordsToBytes ws)

/-- Close a fully initialized `wordsToOptBytes` region directly into `L.own base v` via `WordLayout`. -/
theorem rwBytesOwn_wordsToOptBytes_entails_wordLayout {α : Type}
    (L : WordLayout α) (base : BitVec 64) (v : α) (ws : List (BitVec 64))
    (hrel : L.wordsRel v ws) (hlen : ws.length = L.numWords) :
    rwBytesOwn base (wordsToOptBytes (ws.map some)) ⊢ L.own base v :=
  Entails.trans (rwBytesOwn_wordsToOptBytes_entails_ptsToU64Array base ws)
    (L.of_words base v ws hrel hlen)

/-- Close a fully initialized `tabulateOptWords` window directly into `L.own base v` via `WordLayout`. -/
theorem rwBytesOwn_tabulateWords_entails_wordLayout {α : Type}
    (L : WordLayout α) (base : BitVec 64) (v : α) (f : Nat → BitVec 64)
    (hrel : L.wordsRel v (tabulateWords L.numWords f)) :
    rwBytesOwn base (wordsToOptBytes (tabulateOptWords L.numWords (fun i => some (f i)))) ⊢
      L.own base v := by
  rw [tabulateOptWords_some]
  exact rwBytesOwn_wordsToOptBytes_entails_wordLayout L base v (tabulateWords L.numWords f)
    hrel (tabulateWords_length L.numWords f)

/-- Close a fully initialized `rwBytesOwn` byte slice directly into `L.own base v` via `ByteLayout`. -/
theorem rwBytesOwn_entails_byteLayout {α : Type}
    (L : ByteLayout α) (base : BitVec 64) (v : α) (bs : List (BitVec 8))
    (hrel : L.bytesRel v bs) (hlen : bs.length = L.numBytes) :
    rwBytesOwn base (bs.map some) ⊢ L.own base v :=
  Entails.trans (rwBytesOwn_to_ptsTo base bs) (L.of_bytes base v bs hrel hlen)

/-! ## Single-Region Store-Coalescing Predicate & Tactic (`SingleRegionRw`, `vdec_coalesce`) -/

/-- Predicate asserting that `rw` consists of a single non-wrapping read-write region
    (`rw = [r] ∧ r.2.length < 2 ^ 64`), enabling unconditional adjacent store coalescing
    for both in-bounds (`some`) and out-of-bounds (`none`) outcomes. -/
@[expose] def SingleRegionRw (rw : List RWRegion) : Prop :=
  ∃ r : RWRegion, rw = [r] ∧ r.2.length < 2 ^ 64

/-- Any single `rwBytesOwn base obs` automatically entails `SingleRegionRw [(base, obs)]`. -/
theorem rwBytesOwn_entails_singleRegionRw (base : BitVec 64) (obs : List (Option (BitVec 8))) :
    rwBytesOwn base obs ⊢ ⌜SingleRegionRw [(base, obs)]⌝ := by
  refine Entails.trans (rwBytesOwn_nonWrapping base obs) ?_
  exact pure_elim fun hnw => pure_intro ⟨(base, obs), rfl, hnw.2⟩

/-- `writeRWRegions` preserves `SingleRegionRw`. -/
theorem singleRegionRw_of_writeRWRegions {rw rw' : List RWRegion} {a : BitVec 64}
    {bs : List (BitVec 8)}
    (h : SingleRegionRw rw) (hw : writeRWRegions rw a bs = some rw') :
    SingleRegionRw rw' := by
  rcases h with ⟨⟨base, obs⟩, rfl, hlen⟩
  by_cases hfit : (a - base).toNat + bs.length ≤ obs.length
  · simp only [writeRWRegions, hfit, decide_true, ↓reduceIte, Option.some.injEq] at hw
    subst hw
    refine ⟨(base, writeOptSlice obs (a - base).toNat (bs.map some)), rfl, ?_⟩
    rw [writeOptSlice_length (by simp; exact hfit)]
    exact hlen
  · simp only [writeRWRegions, hfit, decide_false, Bool.false_eq_true, ↓reduceIte,
      Option.map_none, reduceCtorEq] at hw

/-- Step a `SingleRegionRw` proof past a shared `writeRWRegions` prefix. -/
theorem writeRWRegions_bind_congr_single {α : Type}
    {rw : List RWRegion} {a : BitVec 64} {bs : List (BitVec 8)}
    {k1 k2 : List RWRegion → Option α}
    (h : SingleRegionRw rw)
    (hk : ∀ rw', SingleRegionRw rw' → k1 rw' = k2 rw') :
    (writeRWRegions rw a bs).bind k1 = (writeRWRegions rw a bs).bind k2 := by
  cases hw : writeRWRegions rw a bs with
  | none => rfl
  | some rw' => exact hk rw' (singleRegionRw_of_writeRWRegions h hw)

/-- Coalesce two adjacent `writeRWRegions` calls under `SingleRegionRw` with explicit address
    equality `a2 = a + BitVec.ofNat 64 bs1.length`. -/
theorem writeRWRegions_single_coalesce_adjacent_eq
    {rw : List RWRegion} {a a2 : BitVec 64} {bs1 bs2 : List (BitVec 8)}
    (hsingle : SingleRegionRw rw)
    (haddr : a2 = a + BitVec.ofNat 64 bs1.length) :
    (writeRWRegions rw a bs1).bind (fun rw' => writeRWRegions rw' a2 bs2) =
      writeRWRegions rw a (bs1 ++ bs2) := by
  subst haddr
  rcases hsingle with ⟨⟨base, obs⟩, rfl, hlen⟩
  exact writeRWRegions_singleton_coalesce_adjacent base a obs bs1 bs2 hlen

/-- Continuation-passing form of `writeRWRegions_single_coalesce_adjacent_eq` matching right-nested
    `do`-block binds directly. -/
theorem writeRWRegions_bind_coalesce_adjacent_eq {α : Type}
    {rw : List RWRegion} {a a2 : BitVec 64} {bs1 bs2 : List (BitVec 8)}
    {k : List RWRegion → Option α}
    (hsingle : SingleRegionRw rw)
    (haddr : a2 = a + BitVec.ofNat 64 bs1.length) :
    (writeRWRegions rw a bs1).bind
        (fun rw' => (writeRWRegions rw' a2 bs2).bind k) =
      (writeRWRegions rw a (bs1 ++ bs2)).bind k := by
  rw [← Option.bind_assoc, writeRWRegions_single_coalesce_adjacent_eq hsingle haddr]

/-- Normalize a single zero byte `[0#8]` to `List.replicate 1 0#8` for zero-run coalescing. -/
theorem singleton_zero_eq_replicate : ([0#8] : List (BitVec 8)) = List.replicate 1 0#8 := rfl

/-- Coalesce adjacent `writeRWRegions` binds under `SingleRegionRw` in `VDec.High` equivalence
    goals, normalizing zero-byte runs (`leBytes*_zero` / `List.replicate`) and list appends. -/
macro "vdec_coalesce" : tactic => `(tactic| (
  try simp only [
    bind,
    VDec.High.leBytes16_zero,
    VDec.High.leBytes32_zero,
    VDec.High.leBytes64_zero,
    VDec.High.leBytes128_zero,
    VDec.High.singleton_zero_eq_replicate,
    VDec.High.replicate_zero_append,
    Nat.reduceAdd
  ]
  repeat (first
    | (refine Eq.trans ?_ (VDec.High.writeRWRegions_bind_coalesce_adjacent_eq ?_ ?_).symm
       rotate_left 1
       focus assumption
       focus (
         (try simp only [List.length_append, List.length_replicate, List.length_cons, List.length_nil,
           Carbon.Pure.leBytes16_length, Carbon.Pure.leBytes32_length,
           Carbon.Pure.leBytes64_length, Carbon.Pure.leBytes128_length,
           BitVec.add_assoc])
         (try rfl)
         done)
       try simp only [VDec.High.replicate_zero_append, Nat.reduceAdd, List.append_assoc])
    | (refine Eq.trans (VDec.High.writeRWRegions_bind_coalesce_adjacent_eq ?_ ?_) ?_
       focus assumption
       focus (
         (try simp only [List.length_append, List.length_replicate, List.length_cons, List.length_nil,
           Carbon.Pure.leBytes16_length, Carbon.Pure.leBytes32_length,
           Carbon.Pure.leBytes64_length, Carbon.Pure.leBytes128_length,
           BitVec.add_assoc])
         (try rfl)
         done)
       try simp only [VDec.High.replicate_zero_append, Nat.reduceAdd, List.append_assoc])
    | (refine Eq.trans ?_ (VDec.High.writeRWRegions_single_coalesce_adjacent_eq ?_ ?_).symm
       rotate_left 1
       focus assumption
       focus (
         (try simp only [List.length_append, List.length_replicate, List.length_cons, List.length_nil,
           Carbon.Pure.leBytes16_length, Carbon.Pure.leBytes32_length,
           Carbon.Pure.leBytes64_length, Carbon.Pure.leBytes128_length,
           BitVec.add_assoc])
         (try rfl)
         done)
       try simp only [VDec.High.replicate_zero_append, Nat.reduceAdd, List.append_assoc])
    | (refine Eq.trans (VDec.High.writeRWRegions_single_coalesce_adjacent_eq ?_ ?_) ?_
       focus assumption
       focus (
         (try simp only [List.length_append, List.length_replicate, List.length_cons, List.length_nil,
           Carbon.Pure.leBytes16_length, Carbon.Pure.leBytes32_length,
           Carbon.Pure.leBytes64_length, Carbon.Pure.leBytes128_length,
           BitVec.add_assoc])
         (try rfl)
         done)
       try simp only [VDec.High.replicate_zero_append, Nat.reduceAdd, List.append_assoc])
    | (refine VDec.High.writeRWRegions_bind_congr_single ?_ (fun _ _ => ?_)
       focus assumption))
  try simp only [
    VDec.High.replicate_zero_append,
    Nat.reduceAdd,
    List.append_assoc,
    List.nil_append,
    List.append_nil
  ]))

end VDec.High
