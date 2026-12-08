/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ObjUnit
public import ProofLib.Pure.Bytes

/-!
# Reflective `.rodata` `.abs64` / `.abs32` Relocation Evaluator (`ProofLib.ABI.RodataReloc`)

- **Layer / Role**: Untrusted `.rodata` / `.data.rel.ro` proof automation (`ProofLib.ABI`, zero `Iris` imports).
- **Purpose**: Provides a placement-independent `Bool` validator `checkRODataRelocs` (`O(1)` by
  `decide` on concrete `ObjDataAtom`s) and a clean `@[expose]` byte-list evaluator
  `realizeRODataBytes` for read-only data atoms containing `.abs64` function/data pointers or
  `.abs32` words (such as trait vtables and constant descriptor tables), together with soundness
  and extraction theorems (`realizeRODataBytes_length`, `dataAtomRealizesBytes_eq_realizeRODataBytes`,
  `roDataAtomLoaded_realizes_bytes`, `roDataAtomLoaded_extract_abs64`,
  `roDataAtomLoaded_extract_subslice`).
-/

public section

set_option autoImplicit false

namespace Carbon.ObjLink

open Arm64
open Arm64.Process

/-! ## 1. Placement-Independent Relocation Checker & Byte-Chunk Evaluator -/

/-- Byte width for absolute data relocations supported by `realizeRODataBytes`
    (`8` for `.abs64`, `4` for `.abs32`). -/
@[expose] def absDataRelocWidth : Arm64.Obj.RelocKind → Option Nat
  | .abs64 => some 8
  | .abs32 => some 4
  | _ => none

/-- Verify that `rs` is sorted, non-overlapping starting at `≥ minOff`, bounded by `size`,
    and consists exclusively of `.abs64` or `.abs32` relocations. -/
@[expose] def checkSortedAbsRelocs (size : Nat) : Nat → List RelocSite → Bool
  | _, [] => true
  | minOff, r :: rest =>
    match absDataRelocWidth r.kind with
    | none => false
    | some w =>
      decide (minOff ≤ r.offset) &&
      decide (r.offset + w ≤ size) &&
      checkSortedAbsRelocs size (r.offset + w) rest

/-- Placement-independent check that `atom` has exact initializer length (`atom.bytes.length = atom.size`)
    and sorted, non-overlapping `.abs64`/`.abs32` relocations within `[0, atom.size)`.
    Depends only on `atom`, so `checkRODataRelocs myAtom = true` closes by `decide` even when
    `pl : LinkPlacement` is symbolic. -/
@[expose] def checkRODataRelocs (atom : ObjDataAtom) : Bool :=
  atom.bytes.length == atom.size &&
  checkSortedAbsRelocs atom.size 0 atom.relocs

/-- Relocated little-endian byte chunk emitted by `r` under `pl`. -/
@[expose] def realizeDataRelocChunk (pl : LinkPlacement) (r : RelocSite) : List (BitVec 8) :=
  let t := pl.resolveTarget r.target r.addend
  match r.kind with
  | .abs64 => Arm64.leBytes64 t
  | .abs32 => Arm64.leBytes32 (t.truncate 32)
  | _ => []

/-- Concatenate non-empty byte chunks into a right-associated `++` spine without trailing `[]`,
    so a pure pointer table `[r0, r1]` reduces definitionally to
    `Arm64.leBytes64 (pl.resolveTarget ...) ++ Arm64.leBytes64 (pl.resolveTarget ...)`. -/
@[expose] def concatByteChunks : List (List (BitVec 8)) → List (BitVec 8)
  | [] => []
  | [c] => c
  | c :: rest => c ++ concatByteChunks rest

/-- Build the sequence of non-empty static slices and relocated chunks of `atom` from byte offset `pos`. -/
@[expose] def roDataChunks (atom : ObjDataAtom) (pl : LinkPlacement) :
    Nat → List RelocSite → List (List (BitVec 8))
  | pos, [] =>
    if pos < atom.size then
      [(atom.bytes.drop pos).take (atom.size - pos)]
    else
      []
  | pos, r :: rest =>
    let w := (absDataRelocWidth r.kind).getD 0
    let relChunk := realizeDataRelocChunk pl r
    let tail := relChunk :: roDataChunks atom pl (r.offset + w) rest
    if pos < r.offset then
      (atom.bytes.drop pos).take (r.offset - pos) :: tail
    else
      tail

/-- Reflective byte realization of `atom` under `pl`. -/
@[expose] def realizeRODataBytes (atom : ObjDataAtom) (pl : LinkPlacement) : List (BitVec 8) :=
  concatByteChunks (roDataChunks atom pl 0 atom.relocs)

/-! ## 2. Structural Lemmas on `concatByteChunks`, `checkSortedAbsRelocs`, & `relocSiteAt` -/

private theorem concatByteChunks_eq_flatten :
    ∀ cs : List (List (BitVec 8)), concatByteChunks cs = cs.flatten
  | [] => rfl
  | [c] => by simp [concatByteChunks]
  | c :: d :: rest => by
    show c ++ concatByteChunks (d :: rest) = c ++ (d :: rest).flatten
    rw [concatByteChunks_eq_flatten (d :: rest)]

private theorem absDataRelocWidth_pos {k : Arm64.Obj.RelocKind} {w : Nat}
    (h : absDataRelocWidth k = some w) :
    (k = .abs64 ∧ w = 8) ∨ (k = .abs32 ∧ w = 4) := by
  cases k <;> simp [absDataRelocWidth] at h
  · exact Or.inl ⟨rfl, h.symm⟩
  · exact Or.inr ⟨rfl, h.symm⟩

private theorem realizeDataRelocChunk_length (pl : LinkPlacement) {r : RelocSite} {w : Nat}
    (hw : absDataRelocWidth r.kind = some w) :
    (realizeDataRelocChunk pl r).length = w := by
  rcases absDataRelocWidth_pos hw with ⟨hk, rfl⟩ | ⟨hk, rfl⟩
  · simp [realizeDataRelocChunk, hk]
  · simp [realizeDataRelocChunk, hk]

private theorem checkSortedAbsRelocs_all_ge {size : Nat} :
    ∀ {minOff : Nat} {rs : List RelocSite},
      checkSortedAbsRelocs size minOff rs = true →
      ∀ r ∈ rs, minOff ≤ r.offset ∧ ∃ w, absDataRelocWidth r.kind = some w ∧ r.offset + w ≤ size
  | _, [], _, r, hr => nomatch hr
  | minOff, r0 :: rest, h, r, hr => by
    unfold checkSortedAbsRelocs at h
    cases hw : absDataRelocWidth r0.kind with
    | none => rw [hw] at h; cases h
    | some w =>
      rw [hw] at h
      simp only [Bool.and_eq_true, decide_eq_true_eq] at h
      obtain ⟨⟨hmin, hbnd⟩, hrest⟩ := h
      rcases List.mem_cons.mp hr with rfl | hmem
      · exact ⟨hmin, w, hw, hbnd⟩
      · obtain ⟨hge, w', hw', hbnd'⟩ := checkSortedAbsRelocs_all_ge hrest r hmem
        have hw_pos : 0 < w := by
          rcases absDataRelocWidth_pos hw with ⟨_, rfl⟩ | ⟨_, rfl⟩ <;> omega
        exact ⟨by omega, w', hw', hbnd'⟩

private theorem roDataChunks_flatten_length (atom : ObjDataAtom) (pl : LinkPlacement)
    (hatom_len : atom.bytes.length = atom.size) :
    ∀ (pos : Nat) (rs : List RelocSite),
      pos ≤ atom.size →
      checkSortedAbsRelocs atom.size pos rs = true →
      (roDataChunks atom pl pos rs).flatten.length = atom.size - pos
  | pos, [], hle, _ => by
    unfold roDataChunks
    by_cases hlt : pos < atom.size
    · simp [hlt, List.length_take, List.length_drop, hatom_len]
    · simp [hlt]
      omega
  | pos, r :: rest, _, hok => by
    unfold checkSortedAbsRelocs at hok
    cases hw : absDataRelocWidth r.kind with
    | none => rw [hw] at hok; cases hok
    | some w =>
      rw [hw] at hok
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hok
      obtain ⟨⟨hpos_le, hr_bnd⟩, hrest⟩ := hok
      have hw_eq : (absDataRelocWidth r.kind).getD 0 = w := by rw [hw]; rfl
      have hchunk_len := realizeDataRelocChunk_length pl (r := r) hw
      have hih := roDataChunks_flatten_length atom pl hatom_len (r.offset + w) rest hr_bnd hrest
      unfold roDataChunks
      dsimp only
      rw [hw_eq]
      by_cases hlt : pos < r.offset
      · simp only [hlt, ↓reduceIte, List.flatten_cons, List.length_append,
          List.length_take, List.length_drop, hatom_len, hchunk_len, hih]
        omega
      · simp only [hlt, ↓reduceIte, List.flatten_cons, List.length_append, hchunk_len, hih]
        omega

/-- Length of `realizeRODataBytes atom pl` equals `atom.size` whenever `checkRODataRelocs atom = true`. -/
theorem realizeRODataBytes_length {atom : ObjDataAtom} (pl : LinkPlacement)
    (hok : checkRODataRelocs atom = true := by decide) :
    (realizeRODataBytes atom pl).length = atom.size := by
  unfold checkRODataRelocs at hok
  simp only [Bool.and_eq_true, beq_iff_eq] at hok
  unfold realizeRODataBytes
  rw [concatByteChunks_eq_flatten,
      roDataChunks_flatten_length atom pl hok.1 0 atom.relocs (Nat.zero_le _) hok.2,
      Nat.sub_zero]

/-! ## 3. Exact Equivalence with `dataAtomRealizesBytes` & `dataAtomRealizesSlice` -/

private theorem find_offset_eq_none_of_lt :
    ∀ (pref : List RelocSite) (pos k : Nat),
      (∀ r ∈ pref, r.offset < pos) →
      pos ≤ k →
      pref.find? (fun r => r.offset == k) = none
  | [], _, _, _, _ => rfl
  | r :: tl, pos, k, hall, hle => by
    have hr : r.offset < pos := hall r (.head _)
    have hne : (r.offset == k) = false := beq_eq_false_iff_ne.mpr (by omega)
    simp only [List.find?_cons, hne]
    exact find_offset_eq_none_of_lt tl pos k (fun r' hm => hall r' (.tail _ hm)) hle

private theorem find_offset_eq_none_of_gt :
    ∀ (rs : List RelocSite) (minOff k : Nat),
      (∀ r ∈ rs, minOff ≤ r.offset) →
      k < minOff →
      rs.find? (fun r => r.offset == k) = none
  | [], _, _, _, _ => rfl
  | r :: tl, minOff, k, hall, hlt => by
    have hr : minOff ≤ r.offset := hall r (.head _)
    have hne : (r.offset == k) = false := beq_eq_false_iff_ne.mpr (by omega)
    simp only [List.find?_cons, hne]
    exact find_offset_eq_none_of_gt tl minOff k (fun r' hm => hall r' (.tail _ hm)) hlt

private theorem dataAtomRealizesBytes_static_gap
    (atom : ObjDataAtom) (pl : LinkPlacement) (base : BitVec 64) (bs : List (BitVec 8))
    (hatom_len : atom.bytes.length = atom.size)
    (hbs_len : bs.length = atom.size) :
    ∀ (d pos fuel : Nat),
      pos + d ≤ atom.size →
      atom.size - pos ≤ fuel →
      (∀ k, pos ≤ k → k < pos + d → relocSiteAt atom.relocs k = none) →
      dataAtomRealizesBytes atom pl base fuel pos (atom.bytes.drop pos) (bs.drop pos) = true →
      (bs.drop pos).take d = (atom.bytes.drop pos).take d ∧
      dataAtomRealizesBytes atom pl base (fuel - d) (pos + d)
        (atom.bytes.drop (pos + d)) (bs.drop (pos + d)) = true
  | 0, pos, fuel, _, _, _, hloop => by
    simp only [Nat.add_zero, Nat.sub_zero, List.take_zero]
    exact ⟨trivial, hloop⟩
  | d + 1, pos, fuel, hbnd, hfuel, hnone, hloop => by
    obtain ⟨fuel', rfl⟩ : ∃ fuel', fuel = fuel' + 1 := ⟨fuel - 1, by omega⟩
    unfold dataAtomRealizesBytes at hloop
    have hnge : ¬(pos ≥ atom.size) := by omega
    have hrel0 : relocSiteAt atom.relocs pos = none := hnone pos (Nat.le_refl _) (by omega)
    simp only [hnge, ↓reduceIte, hrel0, List.tail_drop, Bool.and_eq_true, beq_iff_eq] at hloop
    obtain ⟨hhead, hnext⟩ := hloop
    have hbs_lt : pos < bs.length := by omega
    have hat_lt : pos < atom.bytes.length := by omega
    have hbs_cons : bs.drop pos = bs[pos] :: bs.drop (pos + 1) := List.drop_eq_getElem_cons hbs_lt
    have hat_cons : atom.bytes.drop pos = atom.bytes[pos] :: atom.bytes.drop (pos + 1) :=
      List.drop_eq_getElem_cons hat_lt
    rw [hbs_cons, hat_cons, List.headD_cons, List.headD_cons] at hhead
    obtain ⟨htake_ih, hrem_ih⟩ :=
      dataAtomRealizesBytes_static_gap atom pl base bs hatom_len hbs_len d (pos + 1) fuel'
        (by omega) (by omega)
        (fun k hk1 hk2 => hnone k (by omega) (by omega))
        hnext
    have htake_full : (bs.drop pos).take (d + 1) = (atom.bytes.drop pos).take (d + 1) := by
      rw [hbs_cons, hat_cons, List.take_succ_cons, List.take_succ_cons, hhead, htake_ih]
    have hpos_eq : pos + 1 + d = pos + (d + 1) := by omega
    have hfuel_eq : fuel' - d = fuel' + 1 - (d + 1) := by omega
    rw [hpos_eq, hfuel_eq] at hrem_ih
    exact ⟨htake_full, hrem_ih⟩

private theorem roDataChunks_flatten_eq_drop
    (atom : ObjDataAtom) (pl : LinkPlacement) (base : BitVec 64) (bs : List (BitVec 8))
    (hatom_len : atom.bytes.length = atom.size)
    (hbs_len : bs.length = atom.size) :
    ∀ (rs pref : List RelocSite) (pos fuel : Nat),
      atom.relocs = pref ++ rs →
      (∀ r ∈ pref, r.offset < pos) →
      pos ≤ atom.size →
      atom.size - pos ≤ fuel →
      checkSortedAbsRelocs atom.size pos rs = true →
      dataAtomRealizesBytes atom pl base fuel pos (atom.bytes.drop pos) (bs.drop pos) = true →
      bs.drop pos = (roDataChunks atom pl pos rs).flatten
  | [], pref, pos, fuel, hsplit, hpref, hpos_le, hfuel, _, hloop => by
    have hnone : ∀ k, pos ≤ k → k < pos + (atom.size - pos) → relocSiteAt atom.relocs k = none := by
      intro k hk1 _
      unfold relocSiteAt
      rw [hsplit, List.append_nil]
      exact find_offset_eq_none_of_lt pref pos k hpref hk1
    obtain ⟨htake, _⟩ :=
      dataAtomRealizesBytes_static_gap atom pl base bs hatom_len hbs_len
        (atom.size - pos) pos fuel (by omega) hfuel hnone hloop
    have hbs_drop_len : (bs.drop pos).length = atom.size - pos := by
      rw [List.length_drop, hbs_len]
    conv at htake => lhs; rw [← hbs_drop_len, List.take_length]
    unfold roDataChunks
    by_cases hlt : pos < atom.size
    · simp only [hlt, ↓reduceIte, List.flatten_cons, List.flatten_nil, List.append_nil]
      exact htake
    · have heq : pos = atom.size := by omega
      subst heq
      simp only [Nat.lt_irrefl, ↓reduceIte, List.flatten_nil, ← hbs_len, List.drop_length]
  | r :: rest, pref, pos, fuel, hsplit, hpref, _, hfuel, hok, hloop => by
    unfold checkSortedAbsRelocs at hok
    cases hw : absDataRelocWidth r.kind with
    | none => rw [hw] at hok; cases hok
    | some w =>
      rw [hw] at hok
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hok
      obtain ⟨⟨hpos_le_r, hr_bnd⟩, hrest_ok⟩ := hok
      have hw_pos : 4 ≤ w := by
        rcases absDataRelocWidth_pos hw with ⟨_, rfl⟩ | ⟨_, rfl⟩ <;> omega
      have hrest_ge : ∀ r' ∈ rest, r.offset + w ≤ r'.offset :=
        fun r' hm => (checkSortedAbsRelocs_all_ge hrest_ok r' hm).1
      have hgap_none :
          ∀ k, pos ≤ k → k < pos + (r.offset - pos) → relocSiteAt atom.relocs k = none := by
        intro k hk1 hk2
        unfold relocSiteAt
        rw [hsplit, List.find?_append, find_offset_eq_none_of_lt pref pos k hpref hk1, Option.none_or]
        exact find_offset_eq_none_of_gt (r :: rest) r.offset k
          (fun r' hm => by
            rcases List.mem_cons.mp hm with rfl | hm'
            · omega
            · have := hrest_ge r' hm'; omega)
          (by omega)
      obtain ⟨hgap_take, hAtR⟩ :=
        dataAtomRealizesBytes_static_gap atom pl base bs hatom_len hbs_len
          (r.offset - pos) pos fuel (by omega) hfuel hgap_none hloop
      have hpos_add : pos + (r.offset - pos) = r.offset := by omega
      rw [hpos_add] at hAtR
      obtain ⟨fuelNext, hfuelAtR⟩ : ∃ fuelNext, fuel - (r.offset - pos) = fuelNext + 1 :=
        ⟨fuel - (r.offset - pos) - 1, by omega⟩
      rw [hfuelAtR] at hAtR
      have hrel_at : relocSiteAt atom.relocs r.offset = some r := by
        unfold relocSiteAt
        rw [hsplit, List.find?_append,
            find_offset_eq_none_of_lt pref pos r.offset hpref hpos_le_r,
            Option.none_or, List.find?_cons]
        simp
      unfold dataAtomRealizesBytes at hAtR
      have hnge_r : ¬(r.offset ≥ atom.size) := by omega
      simp only [hnge_r, ↓reduceIte, hrel_at] at hAtR
      have hrel_step :
          (bs.drop r.offset).take w = realizeDataRelocChunk pl r ∧
          dataAtomRealizesBytes atom pl base fuelNext (r.offset + w)
            (atom.bytes.drop (r.offset + w)) (bs.drop (r.offset + w)) = true := by
        rcases absDataRelocWidth_pos hw with ⟨hk, rfl⟩ | ⟨hk, rfl⟩
        · simp only [hk, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq, List.drop_drop] at hAtR
          simp only [realizeDataRelocChunk, hk]
          exact ⟨hAtR.1.2, hAtR.2⟩
        · simp only [hk, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq, List.drop_drop] at hAtR
          simp only [realizeDataRelocChunk, hk]
          exact ⟨hAtR.1.2, hAtR.2⟩
      obtain ⟨hchunk_take, hAfterR⟩ := hrel_step
      have hpref' : ∀ r' ∈ pref ++ [r], r'.offset < r.offset + w := by
        intro r' hm
        rcases List.mem_append.mp hm with hm1 | hm2
        · have := hpref r' hm1; omega
        · rcases List.mem_singleton.mp hm2 with rfl; omega
      have hih := roDataChunks_flatten_eq_drop atom pl base bs hatom_len hbs_len
        rest (pref ++ [r]) (r.offset + w) fuelNext
        (by rw [List.append_assoc, List.singleton_append]; exact hsplit)
        hpref' hr_bnd (by omega) hrest_ok hAfterR
      have hbs_split_r : bs.drop r.offset =
          (bs.drop r.offset).take w ++ bs.drop (r.offset + w) := by
        conv => lhs; rw [← List.take_append_drop w (bs.drop r.offset), List.drop_drop]
      have hbs_split_pos : bs.drop pos =
          (bs.drop pos).take (r.offset - pos) ++ bs.drop r.offset := by
        conv => lhs; rw [← List.take_append_drop (r.offset - pos) (bs.drop pos),
          List.drop_drop, hpos_add]
      have hw_eq : (absDataRelocWidth r.kind).getD 0 = w := by rw [hw]; rfl
      unfold roDataChunks
      dsimp only
      rw [hw_eq]
      by_cases hlt : pos < r.offset
      · simp only [hlt, ↓reduceIte, List.flatten_cons]
        rw [hbs_split_pos, hbs_split_r, hgap_take, hchunk_take, hih]
      · have heq : pos = r.offset := by omega
        subst heq
        simp only [Nat.lt_irrefl, ↓reduceIte, List.flatten_cons]
        rw [hbs_split_r, hchunk_take, hih]

/-- Full `dataAtomRealizesBytes` uniqueness: when `checkRODataRelocs atom = true` and `bs.length = atom.size`,
    `dataAtomRealizesBytes` uniquely determines `bs = realizeRODataBytes atom pl`. -/
theorem dataAtomRealizesBytes_full_eq_realizeRODataBytes
    {atom : ObjDataAtom} {pl : LinkPlacement} {base : BitVec 64} {bs : List (BitVec 8)}
    (hok : checkRODataRelocs atom = true)
    (hlen : bs.length = atom.size)
    (hbytes : dataAtomRealizesBytes atom pl base atom.size 0 atom.bytes bs = true) :
    bs = realizeRODataBytes atom pl := by
  unfold checkRODataRelocs at hok
  simp only [Bool.and_eq_true, beq_iff_eq] at hok
  unfold realizeRODataBytes
  rw [concatByteChunks_eq_flatten]
  have h := roDataChunks_flatten_eq_drop atom pl base bs hok.1 hlen atom.relocs [] 0 atom.size
    rfl (fun _ hm => nomatch hm) (Nat.zero_le _) (Nat.le_refl _) hok.2
    (by simpa only [List.drop_zero] using hbytes)
  simpa only [List.drop_zero] using h

/-- `dataAtomRealizesSlice` uniqueness: when `checkRODataRelocs atom = true`, any `bs` satisfying
    `dataAtomRealizesSlice atom pl bs = true` equals `realizeRODataBytes atom pl`. -/
theorem dataAtomRealizesBytes_eq_realizeRODataBytes
    {atom : ObjDataAtom} {pl : LinkPlacement} {bs : List (BitVec 8)}
    (hok : checkRODataRelocs atom = true)
    (hreal : dataAtomRealizesSlice atom pl bs = true) :
    bs = realizeRODataBytes atom pl := by
  unfold dataAtomRealizesSlice at hreal
  simp only [Bool.and_eq_true, and_assoc, beq_iff_eq] at hreal
  exact dataAtomRealizesBytes_full_eq_realizeRODataBytes hok hreal.1 hreal.2.2.2

/-- Alias of `dataAtomRealizesBytes_eq_realizeRODataBytes` under `dataAtomRealizesSlice` naming. -/
theorem dataAtomRealizesSlice_eq_realizeRODataBytes
    {atom : ObjDataAtom} {pl : LinkPlacement} {bs : List (BitVec 8)}
    (hok : checkRODataRelocs atom = true)
    (hreal : dataAtomRealizesSlice atom pl bs = true) :
    bs = realizeRODataBytes atom pl :=
  dataAtomRealizesBytes_eq_realizeRODataBytes hok hreal

/-! ## 4. Separation-Logic Extraction Theorems for `RODataAtomLoaded` & `RWDataAtomInit` -/

/-- Extract the full realized persistent `ptsTo` byte slice from `RODataAtomLoaded atom pl`. -/
theorem roDataAtomLoaded_realizes_bytes (atom : ObjDataAtom) (pl : LinkPlacement)
    (hok : checkRODataRelocs atom = true := by decide) :
    RODataAtomLoaded atom pl ⊢
      ptsTo (pl.atomAddr atom.id) .discarded (realizeRODataBytes atom pl) := by
  unfold RODataAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  rw [dataAtomRealizesBytes_eq_realizeRODataBytes hok hreal]
  exact Entails.rfl

/-- Extract the full realized initial exclusive `ptsTo` byte slice from `RWDataAtomInit atom pl`. -/
theorem rwDataAtomInit_realizes_bytes (atom : ObjDataAtom) (pl : LinkPlacement)
    (hok : checkRODataRelocs atom = true := by decide) :
    RWDataAtomInit atom pl ⊢
      ptsTo (pl.atomAddr atom.id) .full (realizeRODataBytes atom pl) := by
  unfold RWDataAtomInit
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  rw [dataAtomRealizesBytes_eq_realizeRODataBytes hok hreal]
  exact Entails.rfl

/-- Extract an arbitrary subslice `Carbon.Pure.readSlice (realizeRODataBytes atom pl) off len` from
    `RODataAtomLoaded atom pl`. -/
theorem roDataAtomLoaded_extract_subslice (atom : ObjDataAtom) (pl : LinkPlacement)
    (off len : Nat)
    (hok : checkRODataRelocs atom = true := by decide)
    (hbnd : off + len ≤ atom.size := by decide) :
    RODataAtomLoaded atom pl ⊢
      ptsTo (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
        (Carbon.Pure.readSlice (realizeRODataBytes atom pl) off len) := by
  refine Entails.trans (assert_pure_left (roDataAtomLoaded_bounds atom pl)) ?_
  apply pure_sepConj_elim_left
  intro ⟨_, hbound48⟩
  refine Entails.trans (roDataAtomLoaded_realizes_bytes atom pl hok) ?_
  have hlen := realizeRODataBytes_length pl hok
  exact ptsTo_discarded_subslice (by omega) (by omega)

@[simp] theorem LinkPlacement.targetBase_sym (pl : LinkPlacement) (name : String) (isWeak : Bool) :
    pl.targetBase (.sym name isWeak) = pl.symAddr name :=
  rfl

private theorem roDataChunks_flatten_drop_reloc
    (atom : ObjDataAtom) (pl : LinkPlacement)
    (hatom_len : atom.bytes.length = atom.size) :
    ∀ (pos : Nat) (rs : List RelocSite) (off w : Nat) (r : RelocSite),
      checkSortedAbsRelocs atom.size pos rs = true →
      rs.find? (fun r' => r'.offset == off) = some r →
      absDataRelocWidth r.kind = some w →
      off + w ≤ atom.size ∧
      (((roDataChunks atom pl pos rs).flatten).drop (off - pos)).take w =
        realizeDataRelocChunk pl r
  | _, [], _, _, _, _, hfind, _ => nomatch hfind
  | pos, r0 :: rest, off, w, r, hok, hfind, hw => by
    unfold checkSortedAbsRelocs at hok
    cases hw0 : absDataRelocWidth r0.kind with
    | none => rw [hw0] at hok; cases hok
    | some w0 =>
      rw [hw0] at hok
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hok
      obtain ⟨⟨hpos_le, hr0_bnd⟩, hrest_ok⟩ := hok
      have hw0_eq : (absDataRelocWidth r0.kind).getD 0 = w0 := by rw [hw0]; rfl
      have hc0_len : (realizeDataRelocChunk pl r0).length = w0 :=
        realizeDataRelocChunk_length pl hw0
      rw [List.find?_cons] at hfind
      cases hbeq : (r0.offset == off) with
      | true =>
        rw [hbeq] at hfind
        injection hfind with hr_eq
        subst hr_eq
        have hoff_eq : r0.offset = off := beq_iff_eq.mp hbeq
        subst hoff_eq
        rw [hw0] at hw
        injection hw with hw_eq
        subst hw_eq
        refine ⟨hr0_bnd, ?_⟩
        unfold roDataChunks
        dsimp only
        rw [hw0_eq]
        by_cases hlt : pos < r0.offset
        · have hgap_len :
              ((atom.bytes.drop pos).take (r0.offset - pos)).length = r0.offset - pos := by
            rw [List.length_take, List.length_drop, hatom_len]
            omega
          simp only [hlt, ↓reduceIte, List.flatten_cons]
          rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append,
              hgap_len, Nat.sub_self, List.drop_zero,
              List.take_append_of_le_length (by omega), ← hc0_len, List.take_length]
        · have hsub0 : r0.offset - pos = 0 := by omega
          simp only [hlt, ↓reduceIte, List.flatten_cons, hsub0, List.drop_zero]
          rw [List.take_append_of_le_length (by omega), ← hc0_len, List.take_length]
      | false =>
        rw [hbeq] at hfind
        dsimp only at hfind
        have hmem_rest : r ∈ rest := List.mem_of_find?_eq_some hfind
        have hr_eq_off : r.offset = off := by
          have hp := List.find?_some hfind
          exact beq_iff_eq.mp hp
        have hge_next : r0.offset + w0 ≤ off := by
          rw [← hr_eq_off]
          exact (checkSortedAbsRelocs_all_ge hrest_ok r hmem_rest).1
        obtain ⟨hbnd_ih, hslice_ih⟩ :=
          roDataChunks_flatten_drop_reloc atom pl hatom_len (r0.offset + w0) rest off w r
            hrest_ok hfind hw
        refine ⟨hbnd_ih, ?_⟩
        unfold roDataChunks
        dsimp only
        rw [hw0_eq]
        by_cases hlt : pos < r0.offset
        · have hgap_len :
              ((atom.bytes.drop pos).take (r0.offset - pos)).length = r0.offset - pos := by
            rw [List.length_take, List.length_drop, hatom_len]
            omega
          simp only [hlt, ↓reduceIte, List.flatten_cons]
          rw [← List.append_assoc]
          have hpref_len :
              (((atom.bytes.drop pos).take (r0.offset - pos)) ++ realizeDataRelocChunk pl r0).length =
                (r0.offset + w0) - pos := by
            rw [List.length_append, hgap_len, hc0_len]
            omega
          rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append, hpref_len]
          have hsub_eq : off - pos - (r0.offset + w0 - pos) = off - (r0.offset + w0) := by omega
          rw [hsub_eq]
          exact hslice_ih
        · simp only [hlt, ↓reduceIte, List.flatten_cons]
          rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append, hc0_len]
          have hsub_eq : off - pos - w0 = off - (r0.offset + w0) := by omega
          rw [hsub_eq]
          exact hslice_ih

/-- Pure subslice lookup for a relocated entry `r` in `realizeRODataBytes atom pl`. -/
theorem realizeRODataBytes_readSlice_reloc {atom : ObjDataAtom} (pl : LinkPlacement)
    {off w : Nat} {r : RelocSite}
    (hok : checkRODataRelocs atom = true)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hw : absDataRelocWidth r.kind = some w) :
    off + w ≤ atom.size ∧
    Carbon.Pure.readSlice (realizeRODataBytes atom pl) off w = realizeDataRelocChunk pl r := by
  unfold checkRODataRelocs at hok
  simp only [Bool.and_eq_true, beq_iff_eq] at hok
  unfold realizeRODataBytes Carbon.Pure.readSlice
  rw [concatByteChunks_eq_flatten]
  simpa only [Nat.sub_zero] using
    roDataChunks_flatten_drop_reloc atom pl hok.1 0 atom.relocs off w r hok.2 hrel hw

/-- Extract a single `.abs64` relocated pointer `ptsToU64 (base + off) .discarded (pl.resolveTarget tgt addend)`
    directly from `RODataAtomLoaded atom pl`, discharging all static checks by `decide`. -/
theorem roDataAtomLoaded_extract_abs64 (atom : ObjDataAtom) (pl : LinkPlacement)
    (off : Nat) (tgt : TargetRef) (addend : Int)
    (hok : checkRODataRelocs atom = true := by decide)
    (hrel : relocSiteAt atom.relocs off =
      some { offset := off, kind := .abs64, target := tgt, addend := addend } := by decide) :
    RODataAtomLoaded atom pl ⊢
      ptsToU64 (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
        (pl.resolveTarget tgt addend) := by
  obtain ⟨hbnd, hsl⟩ := realizeRODataBytes_readSlice_reloc pl hok hrel (w := 8) rfl
  unfold ptsToU64
  change RODataAtomLoaded atom pl ⊢
    ptsTo (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
      (realizeDataRelocChunk pl { offset := off, kind := .abs64, target := tgt, addend := addend })
  rw [← hsl]
  exact roDataAtomLoaded_extract_subslice atom pl off 8 hok hbnd

/-- Zero-addend symbol specialization of `roDataAtomLoaded_extract_abs64`, yielding
    `ptsToU64 (base + off) .discarded (pl.symAddr sym)` directly. -/
theorem roDataAtomLoaded_extract_sym_abs64 (atom : ObjDataAtom) (pl : LinkPlacement)
    (off : Nat) (sym : String) (isWeak : Bool := false)
    (hok : checkRODataRelocs atom = true := by decide)
    (hrel : relocSiteAt atom.relocs off =
      some { offset := off, kind := .abs64, target := .sym sym isWeak, addend := 0 } := by decide) :
    RODataAtomLoaded atom pl ⊢
      ptsToU64 (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
        (pl.symAddr sym) := by
  have h := roDataAtomLoaded_extract_abs64 atom pl off (.sym sym isWeak) 0 hok hrel
  rwa [LinkPlacement.resolveTarget_zero, LinkPlacement.targetBase_sym] at h

/-- Extract a single `.abs32` relocated word `ptsToU32 (base + off) .discarded ((pl.resolveTarget tgt addend).truncate 32)`
    directly from `RODataAtomLoaded atom pl`, discharging all static checks by `decide`. -/
theorem roDataAtomLoaded_extract_abs32 (atom : ObjDataAtom) (pl : LinkPlacement)
    (off : Nat) (tgt : TargetRef) (addend : Int)
    (hok : checkRODataRelocs atom = true := by decide)
    (hrel : relocSiteAt atom.relocs off =
      some { offset := off, kind := .abs32, target := tgt, addend := addend } := by decide) :
    RODataAtomLoaded atom pl ⊢
      ptsToU32 (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
        ((pl.resolveTarget tgt addend).truncate 32) := by
  obtain ⟨hbnd, hsl⟩ := realizeRODataBytes_readSlice_reloc pl hok hrel (w := 4) rfl
  unfold ptsToU32
  change RODataAtomLoaded atom pl ⊢
    ptsTo (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
      (realizeDataRelocChunk pl { offset := off, kind := .abs32, target := tgt, addend := addend })
  rw [← hsl]
  exact roDataAtomLoaded_extract_subslice atom pl off 4 hok hbnd

/-! ## 5. Self-Contained Unit Tests (`private`) -/

private def testPurePtrTableAtom : ObjDataAtom :=
  { id := { unit := "widget.o", idx := 0 }
    kind := .dataRelRo
    align := 8
    size := 16
    bytes := List.replicate 16 0#8
    relocs := [
      { offset := 0, kind := .abs64, target := .sym "widget_drop" false, addend := 0 },
      { offset := 8, kind := .abs64, target := .sym "widget_clone" false, addend := 0 }
    ] }

private theorem testPurePtrTable_defeq (pl : LinkPlacement) :
    realizeRODataBytes testPurePtrTableAtom pl =
      Arm64.leBytes64 (pl.resolveTarget (.sym "widget_drop" false) 0) ++
      Arm64.leBytes64 (pl.resolveTarget (.sym "widget_clone" false) 0) :=
  rfl

private def testVtableAtom : ObjDataAtom :=
  { id := { unit := "widget.o", idx := 1 }
    kind := .dataRelRo
    align := 8
    size := 24
    bytes := [0x18#8, 0x00#8, 0x00#8, 0x00#8, 0x08#8, 0x00#8, 0x00#8, 0x00#8] ++
             List.replicate 16 0#8
    relocs := [
      { offset := 8,  kind := .abs64, target := .sym "widget_drop" false, addend := 0 },
      { offset := 16, kind := .abs64, target := .sym "widget_fmt" false, addend := 0 }
    ] }

private theorem testVtable_realizes_bytes (pl : LinkPlacement) :
    RODataAtomLoaded testVtableAtom pl ⊢
      ptsTo (pl.atomAddr testVtableAtom.id) .discarded
        ([0x18#8, 0x00#8, 0x00#8, 0x00#8, 0x08#8, 0x00#8, 0x00#8, 0x00#8] ++
         Arm64.leBytes64 (pl.resolveTarget (.sym "widget_drop" false) 0) ++
         Arm64.leBytes64 (pl.resolveTarget (.sym "widget_fmt" false) 0)) :=
  roDataAtomLoaded_realizes_bytes testVtableAtom pl

private theorem testVtable_extract_drop_fn (pl : LinkPlacement) :
    RODataAtomLoaded testVtableAtom pl ⊢
      ptsToU64 (pl.atomAddr testVtableAtom.id + 8#64) .discarded
        (pl.symAddr "widget_drop") := by
  simpa using roDataAtomLoaded_extract_abs64 testVtableAtom pl 8 (.sym "widget_drop" false) 0

private theorem testVtable_extract_fmt_fn (pl : LinkPlacement) :
    RODataAtomLoaded testVtableAtom pl ⊢
      ptsToU64 (pl.atomAddr testVtableAtom.id + 16#64) .discarded
        (pl.symAddr "widget_fmt") :=
  roDataAtomLoaded_extract_sym_abs64 testVtableAtom pl 16 "widget_fmt"

private theorem testVtable_extract_header (pl : LinkPlacement) :
    RODataAtomLoaded testVtableAtom pl ⊢
      ptsTo (pl.atomAddr testVtableAtom.id + 0#64) .discarded
        [0x18#8, 0x00#8, 0x00#8, 0x00#8, 0x08#8, 0x00#8, 0x00#8, 0x00#8] :=
  roDataAtomLoaded_extract_subslice testVtableAtom pl 0 8

end Carbon.ObjLink

namespace Carbon

export ObjLink (
  absDataRelocWidth
  checkSortedAbsRelocs
  checkRODataRelocs
  realizeDataRelocChunk
  concatByteChunks
  roDataChunks
  realizeRODataBytes
  realizeRODataBytes_length
  realizeRODataBytes_readSlice_reloc
  dataAtomRealizesBytes_full_eq_realizeRODataBytes
  dataAtomRealizesBytes_eq_realizeRODataBytes
  dataAtomRealizesSlice_eq_realizeRODataBytes
  roDataAtomLoaded_realizes_bytes
  rwDataAtomInit_realizes_bytes
  roDataAtomLoaded_extract_subslice
  roDataAtomLoaded_extract_abs64
  roDataAtomLoaded_extract_sym_abs64
  roDataAtomLoaded_extract_abs32
)

end Carbon

end
