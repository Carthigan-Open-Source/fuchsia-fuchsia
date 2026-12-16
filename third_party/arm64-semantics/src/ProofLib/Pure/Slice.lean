/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Bytes

/-!
# Pure Byte-Slice Loop-Invariant Combinators (`ProofLib.Pure.Slice`)

- **Layer / Role**: Untrusted pure proof library (`ProofLib.Pure`, `Init` + `Arm64.Trusted.Pure`
  only).
- **Purpose**: Reusable prefix-progress combinators and step/completion lemmas for in-place and
  out-of-place byte-slice loops (`mapPrefix` for elementwise byte transforms, `copyPrefix` for
  `memcpy`-style loops, and `fillPrefix` for `memset`-style loops).
-/

@[expose] public section

namespace Carbon.Pure

/-! ## `mapPrefix`: In-Place Byte-Transform Loop Invariant -/

/-- Prefix invariant for mapping `f` in-place over the first `i` bytes of `bs`. -/
def mapPrefix (f : BitVec 8 → BitVec 8) (i : Nat) (bs : List (BitVec 8)) : List (BitVec 8) :=
  (bs.take i).map f ++ bs.drop i

/-- Base case of in-place byte-transform loop invariant: `mapPrefix f 0 bs = bs`. -/
@[simp] theorem mapPrefix_zero (f : BitVec 8 → BitVec 8) (bs : List (BitVec 8)) :
    mapPrefix f 0 bs = bs := by
  simp [mapPrefix]

/-- In-place byte-transform prefix `mapPrefix f i bs` preserves buffer length `bs.length`. -/
@[simp] theorem mapPrefix_length (f : BitVec 8 → BitVec 8) (i : Nat) (bs : List (BitVec 8)) :
    (mapPrefix f i bs).length = bs.length := by
  simp only [mapPrefix, List.length_append, List.length_map, List.length_take, List.length_drop]
  omega

/-- Post-loop exit lemma: `mapPrefix f i bs = bs.map f` once the loop index reaches `bs.length ≤ i`. -/
theorem mapPrefix_of_ge (f : BitVec 8 → BitVec 8) {i : Nat} {bs : List (BitVec 8)}
    (h : bs.length ≤ i) :
    mapPrefix f i bs = bs.map f := by
  simp [mapPrefix, List.take_of_length_le h, List.drop_eq_nil_of_le h]

/-- Already-processed byte `j < i` of `mapPrefix f i bs` equals `f bs[j]`. -/
theorem mapPrefix_getElem_of_lt (f : BitVec 8 → BitVec 8) {i j : Nat} {bs : List (BitVec 8)}
    (hij : j < i) (hj : j < bs.length) :
    (mapPrefix f i bs)[j]'(by simp [hj]) = f bs[j] := by
  have hlt : j < ((bs.take i).map f).length := by simp; omega
  simp only [mapPrefix]
  rw [List.getElem_append_left hlt]
  simp

/-- Unprocessed tail byte `i ≤ j` of `mapPrefix f i bs` still equals original `bs[j]`. -/
theorem mapPrefix_getElem_of_ge (f : BitVec 8 → BitVec 8) {i j : Nat} {bs : List (BitVec 8)}
    (hij : i ≤ j) (hj : j < bs.length) :
    (mapPrefix f i bs)[j]'(by simp [hj]) = bs[j] := by
  have hlen : ((bs.take i).map f).length = i := by simp; omega
  have hge : ((bs.take i).map f).length ≤ j := by omega
  simp only [mapPrefix]
  rw [List.getElem_append_right hge]
  simp only [List.getElem_drop, hlen]
  congr 1
  omega

/-- Loop step via `List.set`: writing `f bs[i]` at index `i` advances `mapPrefix f i bs` to `mapPrefix f (i + 1) bs`. -/
theorem mapPrefix_set_step (f : BitVec 8 → BitVec 8) {i : Nat} {bs : List (BitVec 8)}
    (hi : i < bs.length) :
    (mapPrefix f i bs).set i (f bs[i]) = mapPrefix f (i + 1) bs := by
  rw [List.set_eq_take_append_cons_drop]
  have hlen_mp : i < (mapPrefix f i bs).length := by simp [hi]
  simp only [hlen_mp, ↓reduceIte]
  unfold mapPrefix
  have hlen_pref : ((bs.take i).map f).length = i := by simp; omega
  have htake : ((bs.take i).map f ++ bs.drop i).take i = (bs.take i).map f := by
    have ht := List.take_append_length (l₁ := (bs.take i).map f) (l₂ := bs.drop i)
    rwa [hlen_pref] at ht
  have hdrop : ((bs.take i).map f ++ bs.drop i).drop (i + 1) = bs.drop (i + 1) := by
    rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append, List.drop_drop,
        hlen_pref]
    have h1 : i + (i + 1 - i) = i + 1 := by omega
    rw [h1]
  rw [htake, hdrop, ← List.take_append_getElem hi, List.map_append]
  simp [List.append_assoc]

/-- Loop step via `writeSlice`: storing `[f bs[i]]` at offset `i` advances `mapPrefix f i bs` to `mapPrefix f (i + 1) bs`. -/
theorem mapPrefix_writeSlice_step (f : BitVec 8 → BitVec 8) {i : Nat} {bs : List (BitVec 8)}
    (hi : i < bs.length) :
    writeSlice (mapPrefix f i bs) i [f bs[i]] = mapPrefix f (i + 1) bs := by
  rw [writeSlice_singleton_eq_set (by simp [hi]), mapPrefix_set_step f hi]

/-! ## `copyPrefix`: Out-of-Place Copy (`memcpy`) Loop Invariant -/

/-- Prefix invariant after copying the first `i` bytes of `src` into `dst`. -/
def copyPrefix (src dst : List (BitVec 8)) (i : Nat) : List (BitVec 8) :=
  src.take i ++ dst.drop i

/-- Base case of `memcpy` loop invariant: `copyPrefix src dst 0 = dst`. -/
@[simp] theorem copyPrefix_zero (src dst : List (BitVec 8)) :
    copyPrefix src dst 0 = dst := by
  simp [copyPrefix]

/-- `copyPrefix src dst i` preserves destination buffer length `dst.length` when `i ≤ src.length` and `i ≤ dst.length`. -/
theorem copyPrefix_length {src dst : List (BitVec 8)} {i : Nat}
    (hsrc : i ≤ src.length) (hdst : i ≤ dst.length) :
    (copyPrefix src dst i).length = dst.length := by
  simp only [copyPrefix, List.length_append, List.length_take, List.length_drop]
  omega

/-- `memcpy` loop step via `List.set`: copying `src[i]` to index `i` advances `copyPrefix src dst i` to `i + 1`. -/
theorem copyPrefix_set_step {src dst : List (BitVec 8)} {i : Nat}
    (hsrc : i < src.length) (hdst : i < dst.length) :
    (copyPrefix src dst i).set i src[i] = copyPrefix src dst (i + 1) := by
  rw [List.set_eq_take_append_cons_drop]
  have hlen_cp : (copyPrefix src dst i).length = dst.length :=
    copyPrefix_length (by omega) (by omega)
  have hlt_cp : i < (copyPrefix src dst i).length := by omega
  simp only [hlt_cp, ↓reduceIte]
  unfold copyPrefix
  have hlen_pref : (src.take i).length = i := by simp; omega
  have htake : (src.take i ++ dst.drop i).take i = src.take i := by
    have ht := List.take_append_length (l₁ := src.take i) (l₂ := dst.drop i)
    rwa [hlen_pref] at ht
  have hdrop : (src.take i ++ dst.drop i).drop (i + 1) = dst.drop (i + 1) := by
    rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append, List.drop_drop,
        hlen_pref]
    have h1 : i + (i + 1 - i) = i + 1 := by omega
    rw [h1]
  rw [htake, hdrop, ← List.take_append_getElem hsrc, List.append_assoc]
  rfl

/-- `memcpy` loop step via `writeSlice`: storing `[src[i]]` at offset `i` advances `copyPrefix src dst i` to `i + 1`. -/
theorem copyPrefix_writeSlice_step {src dst : List (BitVec 8)} {i : Nat}
    (hsrc : i < src.length) (hdst : i < dst.length) :
    writeSlice (copyPrefix src dst i) i [src[i]] = copyPrefix src dst (i + 1) := by
  have hlen : (copyPrefix src dst i).length = dst.length :=
    copyPrefix_length (by omega) (by omega)
  rw [writeSlice_singleton_eq_set (by omega), copyPrefix_set_step hsrc hdst]

/-- Post-loop `memcpy` exit lemma: copying all `src.length` bytes into equal-length `dst` yields `src`. -/
theorem copyPrefix_full {src dst : List (BitVec 8)} (h : src.length = dst.length) :
    copyPrefix src dst src.length = src := by
  unfold copyPrefix
  rw [List.take_length, h, List.drop_length, List.append_nil]

/-! ## `fillPrefix`: Constant-Byte Fill (`memset`) Loop Invariant -/

/-- Prefix invariant after filling the first `i` bytes of `dst` with constant byte `b`. -/
def fillPrefix (b : BitVec 8) (i : Nat) (dst : List (BitVec 8)) : List (BitVec 8) :=
  List.replicate (min i dst.length) b ++ dst.drop i

/-- Base case of `memset` loop invariant: `fillPrefix b 0 dst = dst`. -/
@[simp] theorem fillPrefix_zero (b : BitVec 8) (dst : List (BitVec 8)) :
    fillPrefix b 0 dst = dst := by
  simp [fillPrefix]

/-- Constant-byte fill prefix `fillPrefix b i dst` preserves destination buffer length `dst.length`. -/
@[simp] theorem fillPrefix_length (b : BitVec 8) (i : Nat) (dst : List (BitVec 8)) :
    (fillPrefix b i dst).length = dst.length := by
  simp only [fillPrefix, List.length_append, List.length_replicate, List.length_drop]
  omega

/-- `memset` loop step via `List.set`: writing byte `b` at index `i` advances `fillPrefix b i dst` to `i + 1`. -/
theorem fillPrefix_set_step (b : BitVec 8) {i : Nat} {dst : List (BitVec 8)}
    (hi : i < dst.length) :
    (fillPrefix b i dst).set i b = fillPrefix b (i + 1) dst := by
  rw [List.set_eq_take_append_cons_drop]
  have hlt_fp : i < (fillPrefix b i dst).length := by simp [hi]
  simp only [hlt_fp, ↓reduceIte]
  unfold fillPrefix
  have hmin1 : min i dst.length = i := by omega
  have hmin2 : min (i + 1) dst.length = i + 1 := by omega
  rw [hmin1, hmin2]
  have hlen_pref : (List.replicate i b).length = i := List.length_replicate
  have htake : (List.replicate i b ++ dst.drop i).take i = List.replicate i b := by
    have ht := List.take_append_length (l₁ := List.replicate i b) (l₂ := dst.drop i)
    rwa [hlen_pref] at ht
  have hdrop : (List.replicate i b ++ dst.drop i).drop (i + 1) = dst.drop (i + 1) := by
    rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append, List.drop_drop,
        hlen_pref]
    have h1 : i + (i + 1 - i) = i + 1 := by omega
    rw [h1]
  rw [htake, hdrop, List.replicate_succ', List.append_assoc]
  rfl

/-- `memset` loop step via `writeSlice`: storing `[b]` at offset `i` advances `fillPrefix b i dst` to `i + 1`. -/
theorem fillPrefix_writeSlice_step (b : BitVec 8) {i : Nat} {dst : List (BitVec 8)}
    (hi : i < dst.length) :
    writeSlice (fillPrefix b i dst) i [b] = fillPrefix b (i + 1) dst := by
  rw [writeSlice_singleton_eq_set (by simp [hi]), fillPrefix_set_step b hi]

/-- Post-loop `memset` exit lemma: `fillPrefix b i dst = List.replicate dst.length b` once `dst.length ≤ i`. -/
theorem fillPrefix_of_ge (b : BitVec 8) {i : Nat} {dst : List (BitVec 8)}
    (h : dst.length ≤ i) :
    fillPrefix b i dst = List.replicate dst.length b := by
  unfold fillPrefix
  have hmin : min i dst.length = dst.length := by omega
  rw [hmin, List.drop_eq_nil_of_le h, List.append_nil]

/-- Full-buffer `memset` exit lemma: `fillPrefix b dst.length dst = List.replicate dst.length b`. -/
theorem fillPrefix_full (b : BitVec 8) (dst : List (BitVec 8)) :
    fillPrefix b dst.length dst = List.replicate dst.length b :=
  fillPrefix_of_ge b (Nat.le_refl dst.length)

end Carbon.Pure
