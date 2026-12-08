/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Bytes
public import ProofLib.Pure.Slice
public meta import Lean

/-!
# Verified Segment-Interval Lemmas for `list_solve` (`ProofLib.Solvers.ListSliceLemmas`)

- **Layer / Role**: Untrusted pure list/slice lemma foundation (`ProofLib:Proof`, zero extra
  axioms).
- **Purpose**: Provides the canonical slice segment `sliceSeg xs lo len := (xs.drop lo).take len`
  and its closed, mostly unconditional algebra for composition, coalescing, splitting, length,
  indexing, `replicate`, `map`, `set`, `extract`, `readSlice`/`writeSlice`, and little-endian
  word↔byte-list roundtrips used by the deterministic `list_solve` / `list_norm` tactics.
-/

set_option autoImplicit false

/-- Curated `List.length` normalization simp set used by `list_solve` and `list_norm`.
    Downstream modules may tag custom fixed-width encoders (e.g. `(packFoo x).length = 32`)
    with `@[list_solve_len]` so `list_solve` automatically tracks their lengths. -/
register_simp_attr list_solve_len

/-- Curated element-indexing (`[i]`, `[i]?`, `getD`) normalization simp set used by `list_solve`. -/
register_simp_attr list_solve_elem

public section

namespace Carbon.Solvers

universe u v

/-- Canonical contiguous slice segment `[lo, lo + len)` of `xs`. -/
@[expose] def sliceSeg {α : Type u} (xs : List α) (lo len : Nat) : List α :=
  (xs.drop lo).take len

/-! ## 1. Unconditional `sliceSeg` Algebra -/

theorem sliceSeg_self {α : Type u} (xs : List α) :
    xs = sliceSeg xs 0 xs.length := by
  simp [sliceSeg]

theorem sliceSeg_self_symm {α : Type u} (xs : List α) :
    sliceSeg xs 0 xs.length = xs :=
  (sliceSeg_self xs).symm

theorem sliceSeg_zero_len {α : Type u} (xs : List α) (lo : Nat) :
    sliceSeg xs lo 0 = [] := by
  simp [sliceSeg]

theorem sliceSeg_of_ge {α : Type u} (xs : List α) {lo len : Nat} (h : xs.length ≤ lo) :
    sliceSeg xs lo len = [] := by
  simp [sliceSeg, List.drop_eq_nil_of_le h]

theorem sliceSeg_nil {α : Type u} (lo len : Nat) :
    sliceSeg ([] : List α) lo len = [] := by
  simp [sliceSeg]

theorem sliceSeg_length {α : Type u} (xs : List α) (lo n : Nat) :
    (sliceSeg xs lo n).length = min n (xs.length - lo) := by
  simp [sliceSeg]

theorem sliceSeg_length_of_le {α : Type u} (xs : List α) (lo n : Nat)
    (h : lo + n ≤ xs.length) :
    (sliceSeg xs lo n).length = n := by
  simp only [sliceSeg, List.length_take, List.length_drop]
  omega

theorem sliceSeg_take {α : Type u} (xs : List α) (lo n k : Nat) :
    (sliceSeg xs lo n).take k = sliceSeg xs lo (min n k) := by
  simp only [sliceSeg, List.take_take, Nat.min_comm]

theorem sliceSeg_take_full {α : Type u} (xs : List α) (k : Nat) :
    (sliceSeg xs 0 xs.length).take k = sliceSeg xs 0 k := by
  simp [sliceSeg]

theorem sliceSeg_take_tail {α : Type u} (xs : List α) (lo k : Nat) :
    (sliceSeg xs lo (xs.length - lo)).take k = sliceSeg xs lo k := by
  simp only [sliceSeg]
  have h : (xs.drop lo).take (xs.length - lo) = xs.drop lo :=
    List.take_of_length_le (by simp)
  rw [h]

theorem sliceSeg_drop {α : Type u} (xs : List α) (lo n k : Nat) :
    (sliceSeg xs lo n).drop k = sliceSeg xs (lo + k) (n - k) := by
  simp only [sliceSeg, List.drop_take, List.drop_drop]

theorem sliceSeg_sliceSeg {α : Type u} (xs : List α) (lo n d m : Nat) :
    sliceSeg (sliceSeg xs lo n) d m = sliceSeg xs (lo + d) (min (n - d) m) := by
  change ((sliceSeg xs lo n).drop d).take m = _
  rw [sliceSeg_drop, sliceSeg_take]

theorem sliceSeg_append_adjacent {α : Type u} (xs : List α) (lo n₁ n₂ : Nat) :
    sliceSeg xs lo n₁ ++ sliceSeg xs (lo + n₁) n₂ = sliceSeg xs lo (n₁ + n₂) := by
  simp only [sliceSeg]
  rw [List.take_add, List.drop_drop]

theorem sliceSeg_append_adjacent_eq {α : Type u} (xs : List α) (lo₁ n₁ lo₂ n₂ : Nat)
    (h : lo₁ + n₁ = lo₂) :
    sliceSeg xs lo₁ n₁ ++ sliceSeg xs lo₂ n₂ = sliceSeg xs lo₁ (n₁ + n₂) := by
  subst h
  exact sliceSeg_append_adjacent xs lo₁ n₁ n₂

theorem sliceSeg_split {α : Type u} (xs : List α) (lo n k : Nat) (hk : k ≤ n) :
    sliceSeg xs lo n = sliceSeg xs lo k ++ sliceSeg xs (lo + k) (n - k) := by
  rw [sliceSeg_append_adjacent]
  have h : k + (n - k) = n := by omega
  rw [h]

theorem sliceSeg_congr {α : Type u} (xs : List α) (lo₁ n₁ lo₂ n₂ : Nat)
    (hlo : lo₁ = lo₂)
    (hn : min n₁ (xs.length - lo₁) = min n₂ (xs.length - lo₂)) :
    sliceSeg xs lo₁ n₁ = sliceSeg xs lo₂ n₂ := by
  subst hlo
  simp only [sliceSeg]
  have h1 : (xs.drop lo₁).take n₁ = (xs.drop lo₁).take (min n₁ (xs.drop lo₁).length) := by
    by_cases hle : n₁ ≤ (xs.drop lo₁).length
    · have hm1 : min n₁ (xs.drop lo₁).length = n₁ := by omega
      rw [hm1]
    · have hm2 : min n₁ (xs.drop lo₁).length = (xs.drop lo₁).length := by omega
      rw [hm2, List.take_of_length_le (by omega), List.take_length]
  have h2 : (xs.drop lo₁).take n₂ = (xs.drop lo₁).take (min n₂ (xs.drop lo₁).length) := by
    by_cases hle : n₂ ≤ (xs.drop lo₁).length
    · have hm1 : min n₂ (xs.drop lo₁).length = n₂ := by omega
      rw [hm1]
    · have hm2 : min n₂ (xs.drop lo₁).length = (xs.drop lo₁).length := by omega
      rw [hm2, List.take_of_length_le (by omega), List.take_length]
  rw [h1, h2]
  simp only [List.length_drop]
  rw [hn]

theorem sliceSeg_eq_nil_of_len_zero {α : Type u} {xs : List α} (h : xs.length = 0) :
    xs = [] :=
  List.eq_nil_of_length_eq_zero h

theorem list_ne_nil_of_len_pos {α : Type u} {xs : List α} (h : 0 < xs.length) :
    xs ≠ [] := by
  intro hnil
  subst hnil
  simp at h

theorem split_decidable (p q : Prop) [Decidable p] (h1 : p → q) (h2 : ¬p → q) : q :=
  if h : p then h1 h else h2 h

/-! ## 2. Bridges from Standard `List` / `Carbon.Pure` Operations to `sliceSeg` -/

theorem take_eq_sliceSeg {α : Type u} (xs : List α) (n : Nat) :
    xs.take n = sliceSeg xs 0 n := by
  simp [sliceSeg]

theorem drop_eq_sliceSeg {α : Type u} (xs : List α) (n : Nat) :
    xs.drop n = sliceSeg xs n (xs.length - n) := by
  simp only [sliceSeg]
  exact (List.take_of_length_le (by simp : (xs.drop n).length ≤ xs.length - n)).symm

theorem extract_eq_sliceSeg {α : Type u} (xs : List α) (s e : Nat) :
    xs.extract s e = sliceSeg xs s (e - s) := by
  simp [sliceSeg, List.extract_eq_take_drop]

theorem len_extract_eq {α : Type u} (xs : List α) (s e : Nat) :
    (xs.extract s e).length = min (e - s) (xs.length - s) := by
  rw [extract_eq_sliceSeg, sliceSeg_length]

theorem readSlice_eq_sliceSeg (bs : List (BitVec 8)) (off len : Nat) :
    Carbon.Pure.readSlice bs off len = sliceSeg bs off len :=
  rfl

theorem writeSlice_eq_append (bs : List (BitVec 8)) (off : Nat) (patch : List (BitVec 8)) :
    Carbon.Pure.writeSlice bs off patch =
      bs.take off ++ (patch ++ bs.drop (off + patch.length)) := by
  simp [Carbon.Pure.writeSlice, List.append_assoc]

theorem readSlice_length_uncond (bs : List (BitVec 8)) (off len : Nat) :
    (Carbon.Pure.readSlice bs off len).length = min len (bs.length - off) := by
  simp [Carbon.Pure.readSlice]

theorem writeSlice_length_uncond (bs : List (BitVec 8)) (off : Nat) (patch : List (BitVec 8)) :
    (Carbon.Pure.writeSlice bs off patch).length =
      min off bs.length + patch.length + (bs.length - (off + patch.length)) := by
  simp [Carbon.Pure.writeSlice]; omega

theorem set_eq_slices_of_lt {α : Type u} (xs : List α) {i : Nat} (v : α) (h : i < xs.length) :
    xs.set i v = xs.take i ++ ([v] ++ xs.drop (i + 1)) := by
  rw [List.set_eq_take_append_cons_drop]
  simp [h]

theorem set_eq_self_of_ge {α : Type u} (xs : List α) {i : Nat} (v : α) (h : xs.length ≤ i) :
    xs.set i v = xs :=
  List.set_eq_of_length_le h

theorem cons_eq_singleton_append {α : Type u} (x : α) (xs : List α) :
    x :: xs = [x] ++ xs :=
  rfl

/-! ## 3. Singleton Element ↔ `sliceSeg` & Indexing -/

theorem sliceSeg_one_eq_getElem {α : Type u} (xs : List α) {lo : Nat} (h : lo < xs.length) :
    sliceSeg xs lo 1 = [xs[lo]'h] := by
  apply List.ext_getElem
  · simp [sliceSeg]; omega
  · intro i hi1 _hi2
    simp only [sliceSeg, List.length_take, List.length_drop] at hi1
    have hi0 : i = 0 := by omega
    subst hi0
    simp [sliceSeg]

theorem getElem_eq_sliceSeg_one {α : Type u} (xs : List α) {lo : Nat} (h : lo < xs.length) :
    [xs[lo]'h] = sliceSeg xs lo 1 :=
  (sliceSeg_one_eq_getElem xs h).symm

theorem getD_eq_sliceSeg_one {α : Type u} (xs : List α) (lo : Nat) (d : α) (h : lo < xs.length) :
    [xs.getD lo d] = sliceSeg xs lo 1 := by
  have hget : xs.getD lo d = xs[lo]'h := by
    simp [List.getD_eq_getElem?_getD, h]
  rw [hget]
  exact getElem_eq_sliceSeg_one xs h

theorem map_getElem_eq_sliceSeg_one {α : Type u} {β : Type v} (f : α → β)
    (xs : List α) {lo : Nat} (h : lo < xs.length) :
    [f (xs[lo]'h)] = sliceSeg (xs.map f) lo 1 := by
  have hm : lo < (xs.map f).length := by simp [h]
  have hget : (xs.map f)[lo]'hm = f (xs[lo]'h) := by simp
  rw [← hget]
  exact getElem_eq_sliceSeg_one (xs.map f) hm

theorem map_getD_eq_sliceSeg_one {α : Type u} {β : Type v} (f : α → β)
    (xs : List α) (lo : Nat) (d : α) (h : lo < xs.length) :
    [f (xs.getD lo d)] = sliceSeg (xs.map f) lo 1 := by
  have hget : xs.getD lo d = xs[lo]'h := by
    simp [List.getD_eq_getElem?_getD, h]
  rw [hget]
  exact map_getElem_eq_sliceSeg_one f xs h

theorem sliceSeg_getElem {α : Type u} (xs : List α) {lo n i : Nat}
    (hi : i < (sliceSeg xs lo n).length) :
    (sliceSeg xs lo n)[i]'hi = xs[lo + i]'(by rw [sliceSeg_length] at hi; omega) := by
  simp [sliceSeg]

theorem sliceSeg_getElem? {α : Type u} (xs : List α) (lo n i : Nat) :
    (sliceSeg xs lo n)[i]? = if i < n then xs[lo + i]? else none := by
  simp only [sliceSeg, List.getElem?_take, List.getElem?_drop]

theorem sliceSeg_getElem?_of_lt {α : Type u} (xs : List α) (lo n i : Nat) (h : i < n) :
    (sliceSeg xs lo n)[i]? = xs[lo + i]? := by
  simp [sliceSeg_getElem?, h]

theorem sliceSeg_getElem?_of_ge {α : Type u} (xs : List α) (lo n i : Nat) (h : n ≤ i) :
    (sliceSeg xs lo n)[i]? = none := by
  have hnot : ¬ (i < n) := by omega
  simp [sliceSeg_getElem?, hnot]

theorem sliceSeg_getD_of_lt {α : Type u} (xs : List α) (lo n i : Nat) (d : α) (h : i < n) :
    (sliceSeg xs lo n).getD i d = xs.getD (lo + i) d := by
  simp [List.getD_eq_getElem?_getD, sliceSeg_getElem?_of_lt xs lo n i h]

theorem sliceSeg_getD_of_ge {α : Type u} (xs : List α) (lo n i : Nat) (d : α) (h : n ≤ i) :
    (sliceSeg xs lo n).getD i d = d := by
  simp [List.getD_eq_getElem?_getD, sliceSeg_getElem?_of_ge xs lo n i h]

/-! ## 4. `replicate` & `map` Algebra -/

theorem singleton_eq_replicate {α : Type u} (v : α) :
    [v] = List.replicate 1 v :=
  rfl

theorem replicate_append_replicate {α : Type u} (a b : Nat) (v : α) :
    List.replicate a v ++ List.replicate b v = List.replicate (a + b) v := by
  induction a with
  | zero => simp
  | succ a ih =>
    rw [List.replicate_succ, List.cons_append, ih, Nat.succ_add, List.replicate_succ]

theorem replicate_split {α : Type u} (n k : Nat) (v : α) (hk : k ≤ n) :
    List.replicate n v = List.replicate k v ++ List.replicate (n - k) v := by
  rw [replicate_append_replicate]
  have h : k + (n - k) = n := by omega
  rw [h]

theorem replicate_take {α : Type u} (n k : Nat) (v : α) :
    (List.replicate n v).take k = List.replicate (min k n) v :=
  List.take_replicate

theorem replicate_drop {α : Type u} (n k : Nat) (v : α) :
    (List.replicate n v).drop k = List.replicate (n - k) v :=
  List.drop_replicate

theorem replicate_congr {α : Type u} {a b : Nat} {v₁ v₂ : α} (hn : a = b) (hv : v₁ = v₂) :
    List.replicate a v₁ = List.replicate b v₂ := by
  subst hn; subst hv; rfl

theorem map_sliceSeg {α : Type u} {β : Type v} (f : α → β) (xs : List α) (lo len : Nat) :
    (sliceSeg xs lo len).map f = sliceSeg (xs.map f) lo len := by
  simp [sliceSeg, List.map_take, List.map_drop]

theorem map_replicate {α : Type u} {β : Type v} (f : α → β) (n : Nat) (v : α) :
    (List.replicate n v).map f = List.replicate n (f v) :=
  List.map_replicate

/-! ## 5. Append Slicing & Concatenation Helpers -/

theorem take_append_of_le {α : Type u} (a b : List α) {k : Nat} (h : k ≤ a.length) :
    (a ++ b).take k = a.take k :=
  List.take_append_of_le_length h

theorem take_append_of_ge {α : Type u} (a b : List α) {k : Nat} (h : a.length ≤ k) :
    (a ++ b).take k = a ++ b.take (k - a.length) := by
  rw [List.take_append, List.take_of_length_le h]

theorem drop_append_of_le {α : Type u} (a b : List α) {k : Nat} (h : k ≤ a.length) :
    (a ++ b).drop k = a.drop k ++ b :=
  List.drop_append_of_le_length h

theorem drop_append_of_ge {α : Type u} (a b : List α) {k : Nat} (h : a.length ≤ k) :
    (a ++ b).drop k = b.drop (k - a.length) := by
  rw [List.drop_append, List.drop_eq_nil_of_le h, List.nil_append]

theorem append_congr {α : Type u} {a₁ a₂ b₁ b₂ : List α} (ha : a₁ = a₂) (hb : b₁ = b₂) :
    a₁ ++ b₁ = a₂ ++ b₂ := by
  subst ha; subst hb; rfl

theorem append_assoc_symm {α : Type u} (a b c : List α) :
    a ++ (b ++ c) = (a ++ b) ++ c :=
  (List.append_assoc a b c).symm

theorem append_assoc_eq {α : Type u} (a b c : List α) :
    (a ++ b) ++ c = a ++ (b ++ c) :=
  List.append_assoc a b c

theorem nil_append_eq {α : Type u} (xs : List α) :
    [] ++ xs = xs :=
  List.nil_append xs

theorem append_nil_eq {α : Type u} (xs : List α) :
    xs ++ [] = xs :=
  List.append_nil xs

theorem len_append_eq {α : Type u} (a b : List α) :
    (a ++ b).length = a.length + b.length :=
  List.length_append

theorem len_replicate_eq {α : Type u} (n : Nat) (v : α) :
    (List.replicate n v).length = n :=
  List.length_replicate

theorem take_nil_eq {α : Type u} (k : Nat) :
    (([] : List α).take k) = [] :=
  List.take_nil

theorem take_zero_eq {α : Type u} (xs : List α) :
    xs.take 0 = [] :=
  List.take_zero

theorem drop_nil_eq {α : Type u} (k : Nat) :
    (([] : List α).drop k) = [] :=
  List.drop_nil

theorem drop_zero_eq {α : Type u} (xs : List α) :
    xs.drop 0 = xs :=
  List.drop_zero

theorem map_nil_eq {α : Type u} {β : Type v} (f : α → β) :
    (([] : List α).map f) = [] :=
  List.map_nil

theorem map_append_eq {α : Type u} {β : Type v} (f : α → β) (a b : List α) :
    (a ++ b).map f = a.map f ++ b.map f :=
  List.map_append

theorem getElem?_nil_eq {α : Type u} (i : Nat) :
    ([] : List α)[i]? = none :=
  List.getElem?_nil

theorem getD_nil_eq {α : Type u} (i : Nat) (d : α) :
    ([] : List α).getD i d = d :=
  List.getD_nil

theorem getElem_eq_of_list_eq {α : Type u} {xs ys : List α} (h : xs = ys) {i : Nat}
    (hx : i < xs.length) :
    xs[i]'hx = ys[i]'(h ▸ hx) := by
  subst h; rfl

theorem getElem_idx_congr {α : Type u} (xs : List α) {i j : Nat}
    (hi : i < xs.length) (hj : j < xs.length) (heq : i = j) :
    xs[i]'hi = xs[j]'hj := by
  subst heq; rfl

theorem getElem?_append_left_eq {α : Type u} (a b : List α) (i : Nat) (h : i < a.length) :
    (a ++ b)[i]? = a[i]? :=
  List.getElem?_append_left h

theorem getElem?_append_right_eq {α : Type u} (a b : List α) (i : Nat) (h : a.length ≤ i) :
    (a ++ b)[i]? = b[i - a.length]? :=
  List.getElem?_append_right h

theorem getD_append_left_eq {α : Type u} (a b : List α) (i : Nat) (d : α) (h : i < a.length) :
    (a ++ b).getD i d = a.getD i d := by
  simp [List.getD_eq_getElem?_getD, List.getElem?_append_left h]

theorem getD_append_right_eq {α : Type u} (a b : List α) (i : Nat) (d : α) (h : a.length ≤ i) :
    (a ++ b).getD i d = b.getD (i - a.length) d := by
  simp [List.getD_eq_getElem?_getD, List.getElem?_append_right h]

theorem getElem?_replicate_of_lt {α : Type u} (n : Nat) (v : α) (i : Nat) (h : i < n) :
    (List.replicate n v)[i]? = some v := by
  simp [h]

theorem getElem?_replicate_of_ge {α : Type u} (n : Nat) (v : α) (i : Nat) (h : n ≤ i) :
    (List.replicate n v)[i]? = none := by
  have hnot : ¬ (i < n) := by omega
  simp [hnot]

theorem getD_replicate_of_lt {α : Type u} (n : Nat) (v d : α) (i : Nat) (h : i < n) :
    (List.replicate n v).getD i d = v := by
  simp [List.getD_eq_getElem?_getD, h]

theorem getD_replicate_of_ge {α : Type u} (n : Nat) (v d : α) (i : Nat) (h : n ≤ i) :
    (List.replicate n v).getD i d = d := by
  have hnot : ¬ (i < n) := by omega
  simp [List.getD_eq_getElem?_getD, hnot]

/-! ## 6. Little-Endian Word ↔ Byte-List Bridges -/

theorem leBytes16_word16OfBytesLE_seg {xs : List (BitVec 8)} {off : Nat}
    (h : off + 2 ≤ xs.length) :
    Arm64.leBytes16 (Arm64.word16OfBytesLE xs off) = sliceSeg xs off 2 :=
  Carbon.Pure.leBytes16_word16OfBytesLE h

theorem leBytes32_word32OfBytesLE_seg {xs : List (BitVec 8)} {off : Nat}
    (h : off + 4 ≤ xs.length) :
    Arm64.leBytes32 (Arm64.word32OfBytesLE xs off) = sliceSeg xs off 4 :=
  Carbon.Pure.leBytes32_word32OfBytesLE h

theorem leBytes64_word64OfBytesLE_seg {xs : List (BitVec 8)} {off : Nat}
    (h : off + 8 ≤ xs.length) :
    Arm64.leBytes64 (Arm64.word64OfBytesLE xs off) = sliceSeg xs off 8 :=
  Carbon.Pure.leBytes64_word64OfBytesLE h

theorem leBytes128_word128OfBytesLE_seg {xs : List (BitVec 8)} {off : Nat}
    (h : off + 16 ≤ xs.length) :
    Arm64.leBytes128 (Arm64.word128OfBytesLE xs off) = sliceSeg xs off 16 :=
  Carbon.Pure.leBytes128_word128OfBytesLE h

theorem bytesOfWordLE_wordOfBytesLE_seg {xs : List (BitVec 8)} {off : Nat}
    (h : off + 4 ≤ xs.length) :
    Arm64.Obj.bytesOfWordLE (Arm64.Obj.wordOfBytesLE xs off) = sliceSeg xs off 4 :=
  Carbon.Pure.bytesOfWordLE_wordOfBytesLE h

end Carbon.Solvers
