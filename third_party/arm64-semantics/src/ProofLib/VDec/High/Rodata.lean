/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ObjUnit
public import ProofLib.VDec.Extract.Bridge
public import ProofLib.VDec.Extract.StateBridge
import ProofLib.Sep.Tactics

/-!
# Static `.rodata` Inlining, Lookup Tables, & `CrateRodata` Bridge (`ProofLib.VDec.High.Rodata`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides:
  1. An `@[irreducible]` persistent `CrateRodata` bundle over `AtomSep`'s `RODataAtomLoaded`, keeping
     `sep_frame` AC search `O(1)` regardless of the number of static `.rodata` atoms, together with
     membership duplication, sublist projection, slice extraction, and `regionsOwn` conversion.
  2. Pure little-endian readers (`roReadU{8,16,32,64}LE`) and indexed table lookup helpers
     (`roTableLookup{8,16,32,64}`) connecting `VDec.Extract.readMemRegions` to typed lookup tables
     in `O(1)` without `N`-arm case splits.
  3. `RodataSliceSpec` and `RodataTablesOk` matching High-IR `.rodata` inlining requirements, with
     `O(1)` scalar/subslice/table extraction and construction from disjoint `ReadRegion` lists.
  4. `R_AARCH64_PREL32` signed 32-bit PC-relative roundtrip lemmas (`prel32_roundtrip`,
     `prel32_roundtrip_tableBase`).
  5. `AtomSep` `AbiCallOk` context adapters discharging static `.rodata` regions directly from a
     persistent `CrateRodata` in `ctx`.
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.Extract

/-! ## 1. `CrateRodata` Bundle & `RODataAtomLoaded` Separation-Logic Bridge -/

/-- Opaque (`@[irreducible]`) persistent read-only ownership over all static `.rodata` atoms
    in `atoms` under placement `pl`. Keeping this definition irreducible prevents `sep_frame`
    and `sep_perm` from flattening `N` individual `RODataAtomLoaded` conjuncts. -/
@[irreducible] def CrateRodata (pl : LinkPlacement) (atoms : List ObjDataAtom) : SepProp :=
  sepBig (atoms.map fun a => RODataAtomLoaded a pl)

/-- `CrateRodata` is persistent because every `RODataAtomLoaded` conjunct is persistent. -/
instance instSepPersistentCrateRodata (pl : LinkPlacement) (atoms : List ObjDataAtom) :
    SepPersistent (CrateRodata pl atoms) := by
  unfold CrateRodata
  apply sepPersistent_sepBig
  intro P hP
  rcases List.mem_map.mp hP with ⟨a, _, rfl⟩
  exact instSepPersistentRODataAtomLoaded a pl

/-- `CrateRodata` carries no `stopAllowed` obligation. -/
instance instSepNoStopCrateRodata (pl : LinkPlacement) (atoms : List ObjDataAtom) :
    SepNoStop (CrateRodata pl atoms) := by
  unfold CrateRodata
  apply sepNoStop_sepBig
  intro P hP
  rcases List.mem_map.mp hP with ⟨a, _, rfl⟩
  exact instSepNoStopRODataAtomLoaded a pl

/-- Empty `CrateRodata` equals `emp`. -/
@[simp] theorem crateRodata_nil (pl : LinkPlacement) :
    CrateRodata pl [] = emp := by
  unfold CrateRodata
  rfl

/-- Cons unfolding of `CrateRodata`. -/
theorem crateRodata_cons (pl : LinkPlacement) (a : ObjDataAtom) (atoms : List ObjDataAtom) :
    CrateRodata pl (a :: atoms) = (RODataAtomLoaded a pl ∗ CrateRodata pl atoms) := by
  unfold CrateRodata
  rfl

/-- Singleton `CrateRodata` equals `RODataAtomLoaded`. -/
@[simp] theorem crateRodata_singleton (pl : LinkPlacement) (a : ObjDataAtom) :
    CrateRodata pl [a] = RODataAtomLoaded a pl := by
  rw [crateRodata_cons, crateRodata_nil, sepConj_emp]

/-- Split or combine `CrateRodata` across list append. -/
theorem crateRodata_append (pl : LinkPlacement) (as₁ as₂ : List ObjDataAtom) :
    CrateRodata pl (as₁ ++ as₂) = (CrateRodata pl as₁ ∗ CrateRodata pl as₂) := by
  unfold CrateRodata
  rw [List.map_append, sepBig_append]

/-- `CrateRodata` is duplicable as an equality. -/
theorem crateRodata_dup (pl : LinkPlacement) (atoms : List ObjDataAtom) :
    CrateRodata pl atoms = (CrateRodata pl atoms ∗ CrateRodata pl atoms) :=
  pers_dup (CrateRodata pl atoms)

/-- Project any single member atom `a ∈ atoms` out of `CrateRodata pl atoms`. -/
theorem crateRodata_mem (pl : LinkPlacement) {atoms : List ObjDataAtom} {a : ObjDataAtom}
    (hmem : a ∈ atoms) :
    CrateRodata pl atoms ⊢ RODataAtomLoaded a pl := by
  induction atoms with
  | nil => cases hmem
  | cons q rest ih =>
    rw [crateRodata_cons]
    rcases List.mem_cons.mp hmem with rfl | htail
    · exact Entails.trans (sepConj_mono_right _ (affine_elim _)) (Entails.of_eq (sepConj_emp _))
    · exact Entails.trans (sepConj_mono (affine_elim _) (ih htail)) (Entails.of_eq (emp_sepConj _))

/-- Duplicate a persistent `RODataAtomLoaded a pl` out of `CrateRodata pl atoms` while keeping
    the full `CrateRodata pl atoms` intact. -/
theorem crateRodata_mem_dup (pl : LinkPlacement) {atoms : List ObjDataAtom} {a : ObjDataAtom}
    (hmem : a ∈ atoms) :
    CrateRodata pl atoms ⊢ (RODataAtomLoaded a pl ∗ CrateRodata pl atoms) :=
  extract_pers (crateRodata_mem pl hmem)

/-- Project any sublist `sub ⊆ atoms` out of `CrateRodata pl atoms` while keeping
    `CrateRodata pl atoms` intact. -/
theorem crateRodata_sub (pl : LinkPlacement) {sub atoms : List ObjDataAtom}
    (hsub : ∀ a ∈ sub, a ∈ atoms) :
    CrateRodata pl atoms ⊢ (CrateRodata pl sub ∗ CrateRodata pl atoms) := by
  induction sub with
  | nil =>
    rw [crateRodata_nil, emp_sepConj]
    exact Entails.rfl
  | cons a rest ih =>
    rw [crateRodata_cons, sepConj_assoc]
    have h1 := crateRodata_mem_dup pl (hsub a (List.mem_cons_self ..))
    have h2 := ih (fun b hb => hsub b (List.mem_cons_of_mem _ hb))
    exact Entails.trans h1 (sepConj_mono_right _ h2)

/-- Extract persistent `.discarded` byte-slice ownership for any relocation-free member atom. -/
theorem crateRodata_entails_ptsTo_discarded (pl : LinkPlacement)
    {atoms : List ObjDataAtom} {a : ObjDataAtom}
    (hmem : a ∈ atoms)
    (hnorel : a.relocs = [] := by rfl)
    (hlen : a.bytes.length = a.size := by decide) :
    CrateRodata pl atoms ⊢ ptsTo (pl.atomAddr a.id) .discarded a.bytes :=
  Entails.trans (crateRodata_mem pl hmem) (roDataAtomLoaded_noRelocs hnorel hlen)

/-- Duplicating form of `crateRodata_entails_ptsTo_discarded` keeping `CrateRodata` intact. -/
theorem crateRodata_entails_ptsTo_discarded_dup (pl : LinkPlacement)
    {atoms : List ObjDataAtom} {a : ObjDataAtom}
    (hmem : a ∈ atoms)
    (hnorel : a.relocs = [] := by rfl)
    (hlen : a.bytes.length = a.size := by decide) :
    CrateRodata pl atoms ⊢
      (ptsTo (pl.atomAddr a.id) .discarded a.bytes ∗ CrateRodata pl atoms) :=
  extract_pers (crateRodata_entails_ptsTo_discarded pl hmem hnorel hlen)

/-- Extract a contiguous persistent subslice `[off, off + len)` of a relocation-free member atom. -/
theorem crateRodata_entails_slice (pl : LinkPlacement)
    {atoms : List ObjDataAtom} {a : ObjDataAtom} {off len : Nat}
    (hmem : a ∈ atoms)
    (hsub : off + len ≤ a.size)
    (hnorel : a.relocs = [] := by rfl)
    (hlen : a.bytes.length = a.size := by decide) :
    CrateRodata pl atoms ⊢
      ptsTo (pl.atomAddr a.id + BitVec.ofNat 64 off) .discarded ((a.bytes.drop off).take len) :=
  Entails.trans (crateRodata_mem pl hmem) (roDataAtomLoaded_extract_slice hsub hnorel hlen)

/-- Duplicating form of `crateRodata_entails_slice` keeping `CrateRodata` intact. -/
theorem crateRodata_entails_slice_dup (pl : LinkPlacement)
    {atoms : List ObjDataAtom} {a : ObjDataAtom} {off len : Nat}
    (hmem : a ∈ atoms)
    (hsub : off + len ≤ a.size)
    (hnorel : a.relocs = [] := by rfl)
    (hlen : a.bytes.length = a.size := by decide) :
    CrateRodata pl atoms ⊢
      (ptsTo (pl.atomAddr a.id + BitVec.ofNat 64 off) .discarded ((a.bytes.drop off).take len) ∗
        CrateRodata pl atoms) :=
  extract_pers (crateRodata_entails_slice pl hmem hsub hnorel hlen)

/-- Extract a single persistent byte `ptsToU8` outside relocation slots of a member atom. -/
theorem crateRodata_entails_read_byte (pl : LinkPlacement)
    {atoms : List ObjDataAtom} {a : ObjDataAtom} {off : Nat}
    (hmem : a ∈ atoms)
    (hoff : off < a.size)
    (hnone : relocSiteAt a.relocs off = none := by decide)
    (hnot_in : isInsideDataReloc a off = false := by decide) :
    CrateRodata pl atoms ⊢
      ptsToU8 (pl.atomAddr a.id + BitVec.ofNat 64 off) .discarded (a.bytes.getD off 0#8) :=
  Entails.trans (crateRodata_mem pl hmem) (roDataAtomLoaded_read_byte hoff hnone hnot_in)

/-- `regionsOwn` distributes over list append. -/
theorem regionsOwn_append (r1 r2 : List SepRegion) :
    regionsOwn (r1 ++ r2) = (regionsOwn r1 ∗ regionsOwn r2) := by
  induction r1 with
  | nil => simp [regionsOwn]
  | cons r rest ih =>
    rcases r with ⟨base, dq, bs⟩
    simp only [List.cons_append, regionsOwn, ih, sepConj_assoc]

/-- Any `regionsOwn` list whose entries all carry `.discarded` permission is persistent. -/
theorem sepPersistent_regionsOwn_discarded (regs : List SepRegion)
    (hdq : ∀ r ∈ regs, r.2.1 = .discarded) :
    SepPersistent (regionsOwn regs) := by
  induction regs with
  | nil =>
    simp only [regionsOwn]
    infer_instance
  | cons r rest ih =>
    rcases r with ⟨base, dq, bs⟩
    have hdq0 : dq = .discarded := hdq (base, dq, bs) (List.mem_cons_self ..)
    subst hdq0
    haveI : SepPersistent (regionsOwn rest) :=
      ih (fun q hq => hdq q (List.mem_cons_of_mem _ hq))
    simp only [regionsOwn]
    infer_instance

/-- Convert `CrateRodata pl atoms` into `VDec.Extract.regionsOwn` over the `.discarded` byte
    regions of all atoms when every atom is relocation-free and length-matching. -/
theorem crateRodata_to_sepRegions (pl : LinkPlacement) (atoms : List ObjDataAtom)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size) :
    CrateRodata pl atoms ⊢
      regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) := by
  induction atoms with
  | nil =>
    rw [crateRodata_nil]
    simp only [List.map_nil, regionsOwn]
    exact Entails.rfl
  | cons a rest ih =>
    rw [crateRodata_cons]
    simp only [List.map_cons, regionsOwn]
    have h0 : RODataAtomLoaded a pl ⊢ ptsTo (pl.atomAddr a.id) .discarded a.bytes :=
      roDataAtomLoaded_noRelocs
        (hnorel a (List.mem_cons_self ..))
        (hlen a (List.mem_cons_self ..))
    have hrest := ih
      (fun b hb => hnorel b (List.mem_cons_of_mem _ hb))
      (fun b hb => hlen b (List.mem_cons_of_mem _ hb))
    exact sepConj_mono h0 hrest

/-- Duplicating form of `crateRodata_to_sepRegions` keeping `CrateRodata` intact. -/
theorem crateRodata_to_sepRegions_dup (pl : LinkPlacement) (atoms : List ObjDataAtom)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size) :
    CrateRodata pl atoms ⊢
      (regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) ∗
        CrateRodata pl atoms) := by
  haveI : SepPersistent (regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes))) :=
    sepPersistent_regionsOwn_discarded _ (by
      intro r hr
      rcases List.mem_map.mp hr with ⟨a, _, rfl⟩
      rfl)
  exact extract_pers (crateRodata_to_sepRegions pl atoms hnorel hlen)

/-- Projecting `CrateRodata`'s `SepRegion` list to pure `ReadRegion`s drops the `.discarded` tag. -/
@[simp] theorem sepRegionsToMem_crateRodata (pl : LinkPlacement) (atoms : List ObjDataAtom) :
    sepRegionsToMem (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) =
      atoms.map fun a => (pl.atomAddr a.id, a.bytes) := by
  simp [sepRegionsToMem]

/-! ## 2. Pure Little-Endian Readers & Indexed Table Lookups -/

/-- Bounds-checked 8-bit reader over a `.rodata` byte list. -/
@[expose] def roReadU8LE (bs : List (BitVec 8)) (off : Nat) : Option (BitVec 8) :=
  if off + 1 ≤ bs.length then some (bs.getD off 0#8) else none

/-- Bounds-checked 16-bit little-endian reader over a `.rodata` byte list. -/
@[expose] def roReadU16LE (bs : List (BitVec 8)) (off : Nat) : Option (BitVec 16) :=
  if off + 2 ≤ bs.length then some (Arm64.word16OfBytesLE bs off) else none

/-- Bounds-checked 32-bit little-endian reader over a `.rodata` byte list. -/
@[expose] def roReadU32LE (bs : List (BitVec 8)) (off : Nat) : Option (BitVec 32) :=
  if off + 4 ≤ bs.length then some (Arm64.word32OfBytesLE bs off) else none

/-- Bounds-checked 64-bit little-endian reader over a `.rodata` byte list. -/
@[expose] def roReadU64LE (bs : List (BitVec 8)) (off : Nat) : Option (BitVec 64) :=
  if off + 8 ≤ bs.length then some (Arm64.word64OfBytesLE bs off) else none

theorem roReadU8LE_eq_some {bs : List (BitVec 8)} {off : Nat} (h : off + 1 ≤ bs.length) :
    roReadU8LE bs off = some (bs.getD off 0#8) := by
  simp [roReadU8LE, h]

theorem roReadU16LE_eq_some {bs : List (BitVec 8)} {off : Nat} (h : off + 2 ≤ bs.length) :
    roReadU16LE bs off = some (Arm64.word16OfBytesLE bs off) := by
  simp [roReadU16LE, h]

theorem roReadU32LE_eq_some {bs : List (BitVec 8)} {off : Nat} (h : off + 4 ≤ bs.length) :
    roReadU32LE bs off = some (Arm64.word32OfBytesLE bs off) := by
  simp [roReadU32LE, h]

theorem roReadU64LE_eq_some {bs : List (BitVec 8)} {off : Nat} (h : off + 8 ≤ bs.length) :
    roReadU64LE bs off = some (Arm64.word64OfBytesLE bs off) := by
  simp [roReadU64LE, h]

/-- Indexed 8-bit `.rodata` lookup table access (matches `rodata_inline.rs`). -/
@[expose] def roTableLookup8 (tbl : List (BitVec 8)) (idx : BitVec 64) : Option (BitVec 8) :=
  tbl[idx.toNat]?

/-- Indexed 16-bit `.rodata` lookup table access (matches `rodata_inline.rs`). -/
@[expose] def roTableLookup16 (tbl : List (BitVec 16)) (idx : BitVec 64) : Option (BitVec 16) :=
  tbl[idx.toNat]?

/-- Indexed 32-bit `.rodata` lookup table access (matches `rodata_inline.rs`). -/
@[expose] def roTableLookup32 (tbl : List (BitVec 32)) (idx : BitVec 64) : Option (BitVec 32) :=
  tbl[idx.toNat]?

/-- Indexed 64-bit `.rodata` lookup table access (matches `rodata_inline.rs`). -/
@[expose] def roTableLookup64 (tbl : List (BitVec 64)) (idx : BitVec 64) : Option (BitVec 64) :=
  tbl[idx.toNat]?

theorem roTableLookup8_eq_some {tbl : List (BitVec 8)} {idx : BitVec 64}
    (hlt : idx.toNat < tbl.length) :
    roTableLookup8 tbl idx = some (tbl[idx.toNat]'hlt) := by
  simp [roTableLookup8, hlt]

theorem roTableLookup16_eq_some {tbl : List (BitVec 16)} {idx : BitVec 64}
    (hlt : idx.toNat < tbl.length) :
    roTableLookup16 tbl idx = some (tbl[idx.toNat]'hlt) := by
  simp [roTableLookup16, hlt]

theorem roTableLookup32_eq_some {tbl : List (BitVec 32)} {idx : BitVec 64}
    (hlt : idx.toNat < tbl.length) :
    roTableLookup32 tbl idx = some (tbl[idx.toNat]'hlt) := by
  simp [roTableLookup32, hlt]

theorem roTableLookup64_eq_some {tbl : List (BitVec 64)} {idx : BitVec 64}
    (hlt : idx.toNat < tbl.length) :
    roTableLookup64 tbl idx = some (tbl[idx.toNat]'hlt) := by
  simp [roTableLookup64, hlt]

theorem roTableLookup8_eq_none {tbl : List (BitVec 8)} {idx : BitVec 64}
    (hge : tbl.length ≤ idx.toNat) :
    roTableLookup8 tbl idx = none := by
  simp [roTableLookup8, hge]

theorem roTableLookup16_eq_none {tbl : List (BitVec 16)} {idx : BitVec 64}
    (hge : tbl.length ≤ idx.toNat) :
    roTableLookup16 tbl idx = none := by
  simp [roTableLookup16, hge]

theorem roTableLookup32_eq_none {tbl : List (BitVec 32)} {idx : BitVec 64}
    (hge : tbl.length ≤ idx.toNat) :
    roTableLookup32 tbl idx = none := by
  simp [roTableLookup32, hge]

theorem roTableLookup64_eq_none {tbl : List (BitVec 64)} {idx : BitVec 64}
    (hge : tbl.length ≤ idx.toNat) :
    roTableLookup64 tbl idx = none := by
  simp [roTableLookup64, hge]

private theorem flatMap_length_const {α β : Type} {f : α → List β} {k : Nat}
    (hf : ∀ x, (f x).length = k) :
    ∀ xs : List α, (xs.flatMap f).length = k * xs.length
  | [] => by simp
  | x :: rest => by
    simp only [List.flatMap_cons, List.length_append, hf x, flatMap_length_const hf rest,
      List.length_cons]
    rw [Nat.mul_add, Nat.mul_one, Nat.add_comm]

private theorem flatMap_drop_take_const {α β : Type} {f : α → List β} {k : Nat}
    (hf : ∀ x, (f x).length = k) :
    ∀ (xs : List α) (i : Nat) (hi : i < xs.length),
      ((xs.flatMap f).drop (k * i)).take k = f (xs[i]'hi)
  | [], _, hi => by simp at hi
  | x :: rest, 0, _ => by
    simp only [Nat.mul_zero, List.drop_zero, List.flatMap_cons, List.getElem_cons_zero]
    rw [List.take_left' (hf x)]
  | x :: rest, i + 1, hi => by
    simp only [List.flatMap_cons, List.getElem_cons_succ]
    have hmul : k * (i + 1) = k + k * i := by rw [Nat.mul_add, Nat.mul_one, Nat.add_comm]
    rw [hmul, ← List.drop_drop, List.drop_left' (hf x)]
    exact flatMap_drop_take_const hf rest i (by simp at hi; omega)

private theorem drop_take_one_eq_singleton {α : Type} (xs : List α) {i : Nat}
    (hi : i < xs.length) :
    (xs.drop i).take 1 = [xs[i]'hi] := by
  induction xs generalizing i with
  | nil => simp at hi
  | cons x rest ih =>
    cases i with
    | zero => simp
    | succ k =>
      simp only [List.drop_succ_cons, List.getElem_cons_succ]
      exact ih (by simp at hi; omega)

private theorem leBytes16_len (v : BitVec 16) : (Arm64.leBytes16 v).length = 2 := rfl
private theorem leBytes32_len (v : BitVec 32) : (Arm64.leBytes32 v).length = 4 := rfl
private theorem leBytes64_len (v : BitVec 64) : (Arm64.leBytes64 v).length = 8 := rfl

/-- Connect a 1-byte `readMemRegions` subslice of `tbl` directly to `roTableLookup8` in `O(1)`. -/
theorem roTableLookup8_of_bytes {ro : List ReadRegion} {addr : BitVec 64}
    {tbl : List (BitVec 8)} {idx : BitVec 64}
    (hlt : idx.toNat < tbl.length)
    (hread : readMemRegions ro addr .B8 = some ((tbl.drop idx.toNat).take 1)) :
    (readMemRegions ro addr .B8).map (fun slice => slice.headD 0#8) = roTableLookup8 tbl idx := by
  rw [hread, drop_take_one_eq_singleton tbl hlt, roTableLookup8_eq_some hlt]
  rfl

/-- Connect a 2-byte `readMemRegions` subslice of `tbl.flatMap Arm64.leBytes16` directly to
    `roTableLookup16` in `O(1)`. -/
theorem roTableLookup16_of_bytes {ro : List ReadRegion} {addr : BitVec 64}
    {tbl : List (BitVec 16)} {bs : List (BitVec 8)} {idx : BitVec 64}
    (hbytes : bs = tbl.flatMap Arm64.leBytes16)
    (hlt : idx.toNat < tbl.length)
    (hread : readMemRegions ro addr .H16 = some ((bs.drop (2 * idx.toNat)).take 2)) :
    (readMemRegions ro addr .H16).map (fun slice => Arm64.word16OfBytesLE slice 0) =
      roTableLookup16 tbl idx := by
  rw [hread, hbytes, flatMap_drop_take_const leBytes16_len tbl idx.toNat hlt,
    roTableLookup16_eq_some hlt]
  simp only [Option.map_some, Carbon.Pure.word16OfBytesLE_leBytes16]

/-- Connect a 4-byte `readMemRegions` subslice of `tbl.flatMap Arm64.leBytes32` directly to
    `roTableLookup32` in `O(1)`. -/
theorem roTableLookup32_of_bytes {ro : List ReadRegion} {addr : BitVec 64}
    {tbl : List (BitVec 32)} {bs : List (BitVec 8)} {idx : BitVec 64}
    (hbytes : bs = tbl.flatMap Arm64.leBytes32)
    (hlt : idx.toNat < tbl.length)
    (hread : readMemRegions ro addr .W32 = some ((bs.drop (4 * idx.toNat)).take 4)) :
    (readMemRegions ro addr .W32).map (fun slice => Arm64.word32OfBytesLE slice 0) =
      roTableLookup32 tbl idx := by
  rw [hread, hbytes, flatMap_drop_take_const leBytes32_len tbl idx.toNat hlt,
    roTableLookup32_eq_some hlt]
  simp only [Option.map_some, Carbon.Pure.word32OfBytesLE_leBytes32]

/-- Connect an 8-byte `readMemRegions` subslice of `tbl.flatMap Arm64.leBytes64` directly to
    `roTableLookup64` in `O(1)`. -/
theorem roTableLookup64_of_bytes {ro : List ReadRegion} {addr : BitVec 64}
    {tbl : List (BitVec 64)} {bs : List (BitVec 8)} {idx : BitVec 64}
    (hbytes : bs = tbl.flatMap Arm64.leBytes64)
    (hlt : idx.toNat < tbl.length)
    (hread : readMemRegions ro addr .X64 = some ((bs.drop (8 * idx.toNat)).take 8)) :
    (readMemRegions ro addr .X64).map (fun slice => Arm64.word64OfBytesLE slice 0) =
      roTableLookup64 tbl idx := by
  rw [hread, hbytes, flatMap_drop_take_const leBytes64_len tbl idx.toNat hlt,
    roTableLookup64_eq_some hlt]
  simp only [Option.map_some, Carbon.Pure.word64OfBytesLE_leBytes64]

/-! ## 3. `RodataSliceSpec` & `RodataTablesOk` -/

/-- Specification of one contiguous immutable `.rodata` byte slice anchored at
    `symAddr symId + BitVec.ofInt 64 byteOffset` (matches `rodata_inline.rs`). -/
structure RodataSliceSpec where
  symId : Nat
  byteOffset : Int
  bytes : List (BitVec 8)
  deriving DecidableEq, Repr, Inhabited

/-- Single-slice `.rodata` read invariant: every in-bounds `MemWidth` read at
    `symAddr s.symId + BitVec.ofInt 64 s.byteOffset + BitVec.ofNat 64 off` via
    `VDec.Extract.readMemRegions ro` returns the exact subslice `(s.bytes.drop off).take w.bytes`. -/
@[expose] def RodataSliceOk (symAddr : Nat → BitVec 64) (ro : List ReadRegion)
    (s : RodataSliceSpec) : Prop :=
  ∀ (off : Nat) (w : MemWidth),
    off + w.bytes ≤ s.bytes.length →
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + BitVec.ofNat 64 off) w =
      some ((s.bytes.drop off).take w.bytes)

/-- Multi-slice `.rodata` invariant emitted alongside inlined scalar constants and lookup tables:
    every `s ∈ specs` satisfies `RodataSliceOk symAddr ro s`. -/
@[expose] def RodataTablesOk (symAddr : Nat → BitVec 64) (ro : List ReadRegion)
    (specs : List RodataSliceSpec) : Prop :=
  ∀ s ∈ specs, RodataSliceOk symAddr ro s

theorem rodataTablesOk_nil (symAddr : Nat → BitVec 64) (ro : List ReadRegion) :
    RodataTablesOk symAddr ro [] :=
  fun _ h => nomatch h

theorem rodataTablesOk_cons {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {s : RodataSliceSpec} {rest : List RodataSliceSpec} :
    RodataTablesOk symAddr ro (s :: rest) ↔
      (RodataSliceOk symAddr ro s ∧ RodataTablesOk symAddr ro rest) := by
  constructor
  · intro h
    exact ⟨h s (List.mem_cons_self ..), fun t ht => h t (List.mem_cons_of_mem _ ht)⟩
  · rintro ⟨hs, hrest⟩ t ht
    rcases List.mem_cons.mp ht with rfl | htail
    · exact hs
    · exact hrest t htail

theorem rodataTablesOk_append {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs₁ specs₂ : List RodataSliceSpec} :
    RodataTablesOk symAddr ro (specs₁ ++ specs₂) ↔
      (RodataTablesOk symAddr ro specs₁ ∧ RodataTablesOk symAddr ro specs₂) := by
  constructor
  · intro h
    exact ⟨fun s hs => h s (List.mem_append_left _ hs),
           fun s hs => h s (List.mem_append_right _ hs)⟩
  · rintro ⟨h1, h2⟩ s hs
    rcases List.mem_append.mp hs with h | h
    · exact h1 s h
    · exact h2 s h

theorem rodataTablesOk_sub {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs' specs : List RodataSliceSpec}
    (hsub : ∀ s ∈ specs', s ∈ specs) (h : RodataTablesOk symAddr ro specs) :
    RodataTablesOk symAddr ro specs' :=
  fun s hs => h s (hsub s hs)

theorem bv64_ofInt_zero : BitVec.ofInt 64 0 = 0#64 := rfl

theorem bv64_add_zero (x : BitVec 64) : x + 0#64 = x := BitVec.add_zero x

theorem bv64_shl_1_eq_mul_2 (x : BitVec 64) : x <<< 1 = x * 2#64 := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_shiftLeft, BitVec.toNat_mul, BitVec.toNat_ofNat]
  rw [Nat.shiftLeft_eq]

theorem bv64_shl_2_eq_mul_4 (x : BitVec 64) : x <<< 2 = x * 4#64 := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_shiftLeft, BitVec.toNat_mul, BitVec.toNat_ofNat]
  rw [Nat.shiftLeft_eq]

theorem bv64_shl_3_eq_mul_8 (x : BitVec 64) : x <<< 3 = x * 8#64 := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_shiftLeft, BitVec.toNat_mul, BitVec.toNat_ofNat]
  rw [Nat.shiftLeft_eq]

private theorem bv64_ofNat_toNat (x : BitVec 64) : BitVec.ofNat 64 x.toNat = x := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_ofNat]
  exact Nat.mod_eq_of_lt x.isLt

private theorem bv64_ofNat_mul (k : Nat) (x : BitVec 64) :
    BitVec.ofNat 64 (k * x.toNat) = x * BitVec.ofNat 64 k := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_ofNat, BitVec.toNat_mul]
  rw [Nat.mul_comm x.toNat (k % 2 ^ 64), Nat.mod_mul_mod]

/-- `O(1)` subslice extraction from `RodataTablesOk`. -/
theorem rodataTablesOk_readMemRegions_subslice {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec} {off : Nat} {w : MemWidth}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hoff : off + w.bytes ≤ s.bytes.length) :
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + BitVec.ofNat 64 off) w =
      some ((s.bytes.drop off).take w.bytes) :=
  hro s hmem off w hoff

/-- `O(1)` prefix extraction from `RodataTablesOk` at offset `0`. -/
theorem rodataTablesOk_readMemRegions_scalar_prefix {symAddr : Nat → BitVec 64}
    {ro : List ReadRegion} {specs : List RodataSliceSpec} {s : RodataSliceSpec} {w : MemWidth}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hle : w.bytes ≤ s.bytes.length) :
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset) w =
      some (s.bytes.take w.bytes) := by
  have h := hro s hmem 0 w (by omega)
  have h0 : BitVec.ofNat 64 0 = 0#64 := rfl
  rw [h0, BitVec.add_zero, List.drop_zero] at h
  exact h

/-- `O(1)` exact scalar extraction from `RodataTablesOk` when `s.bytes.length = w.bytes`. -/
theorem rodataTablesOk_readMemRegions_scalar {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec} {w : MemWidth}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hlen : s.bytes.length = w.bytes) :
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset) w = some s.bytes := by
  have h := rodataTablesOk_readMemRegions_scalar_prefix (w := w) hro hmem (by omega)
  rwa [List.take_of_length_le (by omega)] at h

/-- `O(1)` raw byte-slice extraction for an indexed 8-bit lookup table. -/
theorem rodataTablesOk_readMemRegions_table8 {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 8)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx) .B8 =
      some [tbl[idx.toNat]'hlt] := by
  have hsub := rodataTablesOk_readMemRegions_subslice hro hmem (off := idx.toNat) (w := .B8)
    (by simp [hbytes]; omega)
  rw [bv64_ofNat_toNat, hbytes, drop_take_one_eq_singleton tbl hlt] at hsub
  exact hsub

/-- `O(1)` raw byte-slice extraction for an indexed 16-bit lookup table (`idx * 2#64`). -/
theorem rodataTablesOk_readMemRegions_table16 {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 16)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes16)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx * 2#64) .H16 =
      some (Arm64.leBytes16 (tbl[idx.toNat]'hlt)) := by
  have hlen : s.bytes.length = 2 * tbl.length := by
    rw [hbytes, flatMap_length_const leBytes16_len]
  have hsub := rodataTablesOk_readMemRegions_subslice hro hmem (off := 2 * idx.toNat) (w := .H16)
    (by simp [hlen]; omega)
  rw [bv64_ofNat_mul 2 idx, hbytes, flatMap_drop_take_const leBytes16_len tbl idx.toNat hlt] at hsub
  exact hsub

/-- `O(1)` raw byte-slice extraction for an indexed 32-bit lookup table (`idx * 4#64`). -/
theorem rodataTablesOk_readMemRegions_table32 {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 32)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes32)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx * 4#64) .W32 =
      some (Arm64.leBytes32 (tbl[idx.toNat]'hlt)) := by
  have hlen : s.bytes.length = 4 * tbl.length := by
    rw [hbytes, flatMap_length_const leBytes32_len]
  have hsub := rodataTablesOk_readMemRegions_subslice hro hmem (off := 4 * idx.toNat) (w := .W32)
    (by simp [hlen]; omega)
  rw [bv64_ofNat_mul 4 idx, hbytes, flatMap_drop_take_const leBytes32_len tbl idx.toNat hlt] at hsub
  exact hsub

/-- `O(1)` raw byte-slice extraction for an indexed 64-bit lookup table (`idx * 8#64`). -/
theorem rodataTablesOk_readMemRegions_table64 {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 64)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes64)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx * 8#64) .X64 =
      some (Arm64.leBytes64 (tbl[idx.toNat]'hlt)) := by
  have hlen : s.bytes.length = 8 * tbl.length := by
    rw [hbytes, flatMap_length_const leBytes64_len]
  have hsub := rodataTablesOk_readMemRegions_subslice hro hmem (off := 8 * idx.toNat) (w := .X64)
    (by simp [hlen]; omega)
  rw [bv64_ofNat_mul 8 idx, hbytes, flatMap_drop_take_const leBytes64_len tbl idx.toNat hlt] at hsub
  exact hsub

/-- Connect an indexed 8-bit `readMemRegions` lookup directly to `roTableLookup8` in `O(1)`. -/
theorem rodataTablesOk_readU8_table {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 8)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl)
    (hlt : idx.toNat < tbl.length) :
    (readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx) .B8).map
      (fun slice => slice.headD 0#8) = roTableLookup8 tbl idx := by
  rw [rodataTablesOk_readMemRegions_table8 hro hmem hbytes hlt, roTableLookup8_eq_some hlt]
  rfl

/-- Connect an indexed 16-bit `readMemRegions` lookup (`idx * 2#64`) directly to
    `roTableLookup16` in `O(1)`. -/
theorem rodataTablesOk_readU16_table {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 16)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes16)
    (hlt : idx.toNat < tbl.length) :
    (readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx * 2#64) .H16).map
      (fun slice => Arm64.word16OfBytesLE slice 0) = roTableLookup16 tbl idx := by
  rw [rodataTablesOk_readMemRegions_table16 hro hmem hbytes hlt, roTableLookup16_eq_some hlt]
  simp only [Option.map_some, Carbon.Pure.word16OfBytesLE_leBytes16]

/-- Shift-indexed (`idx <<< 1`) corollary of `rodataTablesOk_readU16_table`. -/
theorem rodataTablesOk_readU16_table_shl {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 16)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes16)
    (hlt : idx.toNat < tbl.length) :
    (readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + (idx <<< 1)) .H16).map
      (fun slice => Arm64.word16OfBytesLE slice 0) = roTableLookup16 tbl idx := by
  rw [bv64_shl_1_eq_mul_2]
  exact rodataTablesOk_readU16_table hro hmem hbytes hlt

/-- Connect an indexed 32-bit `readMemRegions` lookup (`idx * 4#64`) directly to
    `roTableLookup32` in `O(1)`. -/
theorem rodataTablesOk_readU32_table {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 32)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes32)
    (hlt : idx.toNat < tbl.length) :
    (readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx * 4#64) .W32).map
      (fun slice => Arm64.word32OfBytesLE slice 0) = roTableLookup32 tbl idx := by
  rw [rodataTablesOk_readMemRegions_table32 hro hmem hbytes hlt, roTableLookup32_eq_some hlt]
  simp only [Option.map_some, Carbon.Pure.word32OfBytesLE_leBytes32]

/-- Shift-indexed (`idx <<< 2`) corollary of `rodataTablesOk_readU32_table`. -/
theorem rodataTablesOk_readU32_table_shl {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 32)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes32)
    (hlt : idx.toNat < tbl.length) :
    (readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + (idx <<< 2)) .W32).map
      (fun slice => Arm64.word32OfBytesLE slice 0) = roTableLookup32 tbl idx := by
  rw [bv64_shl_2_eq_mul_4]
  exact rodataTablesOk_readU32_table hro hmem hbytes hlt

/-- Connect an indexed 64-bit `readMemRegions` lookup (`idx * 8#64`) directly to
    `roTableLookup64` in `O(1)`. -/
theorem rodataTablesOk_readU64_table {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 64)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes64)
    (hlt : idx.toNat < tbl.length) :
    (readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + idx * 8#64) .X64).map
      (fun slice => Arm64.word64OfBytesLE slice 0) = roTableLookup64 tbl idx := by
  rw [rodataTablesOk_readMemRegions_table64 hro hmem hbytes hlt, roTableLookup64_eq_some hlt]
  simp only [Option.map_some, Carbon.Pure.word64OfBytesLE_leBytes64]

/-- Shift-indexed (`idx <<< 3`) corollary of `rodataTablesOk_readU64_table`. -/
theorem rodataTablesOk_readU64_table_shl {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec} {s : RodataSliceSpec}
    {tbl : List (BitVec 64)} {idx : BitVec 64}
    (hro : RodataTablesOk symAddr ro specs)
    (hmem : s ∈ specs)
    (hbytes : s.bytes = tbl.flatMap Arm64.leBytes64)
    (hlt : idx.toNat < tbl.length) :
    (readMemRegions ro (symAddr s.symId + BitVec.ofInt 64 s.byteOffset + (idx <<< 3)) .X64).map
      (fun slice => Arm64.word64OfBytesLE slice 0) = roTableLookup64 tbl idx := by
  rw [bv64_shl_3_eq_mul_8]
  exact rodataTablesOk_readU64_table hro hmem hbytes hlt

private theorem drop_take_of_take_eq {α : Type} {bs pref : List α} {off k : Nat}
    (hpref : bs.take pref.length = pref) (hoff : off + k ≤ pref.length) :
    (bs.drop off).take k = (pref.drop off).take k := by
  have h1 : (pref.drop off).take k = ((bs.take pref.length).drop off).take k := by rw [hpref]
  rw [h1, List.drop_take, List.take_take, Nat.min_eq_left (by omega)]

/-- `O(1)` indexed scalar extraction from `RodataTablesOk` at spec index `i`. -/
theorem rodataTablesOk_readScalar_at {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (w : MemWidth)
    (hi : i < specs.length := by decide)
    (hle : w.bytes ≤ (specs[i]'hi).bytes.length := by decide) :
    readMemRegions ro (symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset) w =
      some ((specs[i]'hi).bytes.take w.bytes) :=
  rodataTablesOk_readMemRegions_scalar_prefix hro (List.getElem_mem hi) hle

/-- Address-rewriting variant of `rodataTablesOk_readScalar_at` for folded constant offsets. -/
theorem rodataTablesOk_readScalar_at_addr {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (w : MemWidth) (addr : BitVec 64)
    (hi : i < specs.length := by decide)
    (hle : w.bytes ≤ (specs[i]'hi).bytes.length := by decide)
    (haddr : addr = symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset) :
    readMemRegions ro addr w = some ((specs[i]'hi).bytes.take w.bytes) := by
  rw [haddr]
  exact rodataTablesOk_readScalar_at hro i w hi hle

/-- `O(1)` indexed 8-bit table extraction from `RodataTablesOk` at spec index `i` (prefix-tolerant). -/
theorem rodataTablesOk_readTable8_at {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 8)) (idx : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take tbl.length = tbl := by decide)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + idx) .B8 =
      some [tbl[idx.toNat]'hlt] := by
  have hlen : tbl.length ≤ (specs[i]'hi).bytes.length := by
    have := congrArg List.length hbytes
    simp only [List.length_take] at this
    omega
  have hsub := rodataTablesOk_readMemRegions_subslice hro (List.getElem_mem hi)
    (off := idx.toNat) (w := .B8) (by simp; omega)
  rw [bv64_ofNat_toNat] at hsub
  rw [hsub]
  congr 1
  rw [drop_take_of_take_eq hbytes (by simp; omega)]
  exact drop_take_one_eq_singleton tbl hlt

/-- `O(1)` indexed 16-bit shift-scaled (`idx <<< 1`) table extraction at spec index `i`. -/
theorem rodataTablesOk_readTable16_shl_at {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 16)) (idx : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take (2 * tbl.length) = tbl.flatMap Arm64.leBytes16 := by decide)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + (idx <<< 1)) .H16 =
      some (Arm64.leBytes16 (tbl[idx.toNat]'hlt)) := by
  have hfl : (tbl.flatMap Arm64.leBytes16).length = 2 * tbl.length :=
    flatMap_length_const leBytes16_len tbl
  have hlen : 2 * tbl.length ≤ (specs[i]'hi).bytes.length := by
    have := congrArg List.length hbytes
    simp only [List.length_take, hfl] at this
    omega
  have hsub := rodataTablesOk_readMemRegions_subslice hro (List.getElem_mem hi)
    (off := 2 * idx.toNat) (w := .H16) (by simp [MemWidth.bytes]; omega)
  rw [bv64_ofNat_mul 2 idx, ← bv64_shl_1_eq_mul_2] at hsub
  rw [hsub]
  congr 1
  have hpref : (specs[i]'hi).bytes.take (tbl.flatMap Arm64.leBytes16).length =
      tbl.flatMap Arm64.leBytes16 := by rwa [hfl]
  rw [drop_take_of_take_eq hpref (by simp [MemWidth.bytes, hfl]; omega)]
  exact flatMap_drop_take_const leBytes16_len tbl idx.toNat hlt

/-- `O(1)` indexed 32-bit shift-scaled (`idx <<< 2`) table extraction at spec index `i`. -/
theorem rodataTablesOk_readTable32_shl_at {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 32)) (idx : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take (4 * tbl.length) = tbl.flatMap Arm64.leBytes32 := by decide)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + (idx <<< 2)) .W32 =
      some (Arm64.leBytes32 (tbl[idx.toNat]'hlt)) := by
  have hfl : (tbl.flatMap Arm64.leBytes32).length = 4 * tbl.length :=
    flatMap_length_const leBytes32_len tbl
  have hlen : 4 * tbl.length ≤ (specs[i]'hi).bytes.length := by
    have := congrArg List.length hbytes
    simp only [List.length_take, hfl] at this
    omega
  have hsub := rodataTablesOk_readMemRegions_subslice hro (List.getElem_mem hi)
    (off := 4 * idx.toNat) (w := .W32) (by simp [MemWidth.bytes]; omega)
  rw [bv64_ofNat_mul 4 idx, ← bv64_shl_2_eq_mul_4] at hsub
  rw [hsub]
  congr 1
  have hpref : (specs[i]'hi).bytes.take (tbl.flatMap Arm64.leBytes32).length =
      tbl.flatMap Arm64.leBytes32 := by rwa [hfl]
  rw [drop_take_of_take_eq hpref (by simp [MemWidth.bytes, hfl]; omega)]
  exact flatMap_drop_take_const leBytes32_len tbl idx.toNat hlt

/-- `O(1)` indexed 64-bit shift-scaled (`idx <<< 3`) table extraction at spec index `i`. -/
theorem rodataTablesOk_readTable64_shl_at {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 64)) (idx : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take (8 * tbl.length) = tbl.flatMap Arm64.leBytes64 := by decide)
    (hlt : idx.toNat < tbl.length) :
    readMemRegions ro (symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + (idx <<< 3)) .X64 =
      some (Arm64.leBytes64 (tbl[idx.toNat]'hlt)) := by
  have hfl : (tbl.flatMap Arm64.leBytes64).length = 8 * tbl.length :=
    flatMap_length_const leBytes64_len tbl
  have hlen : 8 * tbl.length ≤ (specs[i]'hi).bytes.length := by
    have := congrArg List.length hbytes
    simp only [List.length_take, hfl] at this
    omega
  have hsub := rodataTablesOk_readMemRegions_subslice hro (List.getElem_mem hi)
    (off := 8 * idx.toNat) (w := .X64) (by simp [MemWidth.bytes]; omega)
  rw [bv64_ofNat_mul 8 idx, ← bv64_shl_3_eq_mul_8] at hsub
  rw [hsub]
  congr 1
  have hpref : (specs[i]'hi).bytes.take (tbl.flatMap Arm64.leBytes64).length =
      tbl.flatMap Arm64.leBytes64 := by rwa [hfl]
  rw [drop_take_of_take_eq hpref (by simp [MemWidth.bytes, hfl]; omega)]
  exact flatMap_drop_take_const leBytes64_len tbl idx.toNat hlt

/-- Address-rewriting variant of `rodataTablesOk_readTable8_at`. -/
theorem rodataTablesOk_readTable8_at_addr {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 8)) (idx addr : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take tbl.length = tbl := by decide)
    (hlt : idx.toNat < tbl.length)
    (haddr : addr = symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + idx) :
    readMemRegions ro addr .B8 = some [tbl[idx.toNat]'hlt] := by
  rw [haddr]
  exact rodataTablesOk_readTable8_at hro i tbl idx hi hbytes hlt

/-- Address-rewriting variant of `rodataTablesOk_readTable16_shl_at`. -/
theorem rodataTablesOk_readTable16_shl_at_addr {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 16)) (idx addr : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take (2 * tbl.length) = tbl.flatMap Arm64.leBytes16 := by decide)
    (hlt : idx.toNat < tbl.length)
    (haddr : addr = symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + (idx <<< 1)) :
    readMemRegions ro addr .H16 = some (Arm64.leBytes16 (tbl[idx.toNat]'hlt)) := by
  rw [haddr]
  exact rodataTablesOk_readTable16_shl_at hro i tbl idx hi hbytes hlt

/-- Address-rewriting variant of `rodataTablesOk_readTable32_shl_at`. -/
theorem rodataTablesOk_readTable32_shl_at_addr {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 32)) (idx addr : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take (4 * tbl.length) = tbl.flatMap Arm64.leBytes32 := by decide)
    (hlt : idx.toNat < tbl.length)
    (haddr : addr = symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + (idx <<< 2)) :
    readMemRegions ro addr .W32 = some (Arm64.leBytes32 (tbl[idx.toNat]'hlt)) := by
  rw [haddr]
  exact rodataTablesOk_readTable32_shl_at hro i tbl idx hi hbytes hlt

/-- Address-rewriting variant of `rodataTablesOk_readTable64_shl_at`. -/
theorem rodataTablesOk_readTable64_shl_at_addr {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hro : RodataTablesOk symAddr ro specs)
    (i : Nat) (tbl : List (BitVec 64)) (idx addr : BitVec 64)
    (hi : i < specs.length := by decide)
    (hbytes : (specs[i]'hi).bytes.take (8 * tbl.length) = tbl.flatMap Arm64.leBytes64 := by decide)
    (hlt : idx.toNat < tbl.length)
    (haddr : addr = symAddr (specs[i]'hi).symId + BitVec.ofInt 64 (specs[i]'hi).byteOffset + (idx <<< 3)) :
    readMemRegions ro addr .X64 = some (Arm64.leBytes64 (tbl[idx.toNat]'hlt)) := by
  rw [haddr]
  exact rodataTablesOk_readTable64_shl_at hro i tbl idx hi hbytes hlt

/-- Static upper bound for bit-masked 64-bit table indices (`x &&& mask`). -/
theorem rodata_idx_and_lt {x mask : BitVec 64} {n : Nat} (hm : mask.toNat < n) :
    (x &&& mask).toNat < n := by
  have hle : (x &&& mask).toNat ≤ mask.toNat := by
    rw [BitVec.toNat_and]
    exact Nat.and_le_right
  omega

/-- Static upper bound for commutative bit-masked 64-bit table indices (`mask &&& x`). -/
theorem rodata_idx_and_left_lt {mask x : BitVec 64} {n : Nat} (hm : mask.toNat < n) :
    (mask &&& x).toNat < n := by
  have hle : (mask &&& x).toNat ≤ mask.toNat := by
    rw [BitVec.toNat_and]
    exact Nat.and_le_left
  omega

/-- Static upper bound for zero-extended narrow indices (`BitVec k → BitVec 64`). -/
theorem rodata_idx_zeroExtend_lt {k : Nat} {x : BitVec k} {n : Nat} (hk : 2 ^ k ≤ n) :
    (x.zeroExtend 64).toNat < n := by
  have hlt : (x.zeroExtend 64).toNat < 2 ^ k := by
    rw [BitVec.zeroExtend_eq_setWidth, BitVec.toNat_setWidth]
    exact Nat.lt_of_le_of_lt (Nat.mod_le _ _) x.isLt
  omega

/-- Static upper bound for right-shifted 64-bit indices (`x >>> s`). -/
theorem rodata_idx_ushr_lt {x : BitVec 64} {s n : Nat} (hs : s ≤ 64) (hb : 2 ^ (64 - s) ≤ n) :
    (x >>> s).toNat < n := by
  rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
  have hlt : x.toNat < 2 ^ 64 := x.isLt
  have hmul : 2 ^ 64 = 2 ^ (64 - s) * 2 ^ s := by
    rw [← Nat.pow_add, Nat.sub_add_cancel hs]
  rw [hmul] at hlt
  have hdiv : x.toNat / 2 ^ s < 2 ^ (64 - s) := Nat.div_lt_of_lt_mul (by rwa [Nat.mul_comm])
  omega

/-- Non-wrapping pairwise disjointness for a list of pure `ReadRegion`s. -/
@[expose] def ReadRegionsDisjoint (ro : List ReadRegion) : Prop :=
  (∀ r ∈ ro, r.1.toNat + r.2.length ≤ 2 ^ 64) ∧
  ro.Pairwise (fun r1 r2 =>
    r1.1.toNat + r1.2.length ≤ r2.1.toNat ∨ r2.1.toNat + r2.2.length ≤ r1.1.toNat)

/-- Any successful `readMemRegions` on a prefix `ro1` is preserved when appending extra regions
    `ro2` on the right. -/
theorem readMemRegions_append_left {ro1 ro2 : List ReadRegion} {addr : BitVec 64}
    {w : MemWidth} {bs : List (BitVec 8)}
    (h : readMemRegions ro1 addr w = some bs) :
    readMemRegions (ro1 ++ ro2) addr w = some bs := by
  induction ro1 with
  | nil => simp [readMemRegions] at h
  | cons r rest ih =>
    rcases r with ⟨base, bytes⟩
    simp only [List.cons_append, readMemRegions] at h ⊢
    by_cases hfit : (addr - base).toNat + w.bytes ≤ bytes.length
    · simp only [decide_eq_true hfit, ↓reduceIte] at h ⊢
      exact h
    · simp only [decide_eq_false hfit, Bool.false_eq_true, ↓reduceIte] at h ⊢
      exact ih h

/-- Appending extra read-only regions on the right preserves `RodataTablesOk` with no
    disjointness obligation between the static prefix and dynamic suffix. -/
theorem rodataTablesOk_append_regions_right {symAddr : Nat → BitVec 64}
    {ro1 ro2 : List ReadRegion} {specs : List RodataSliceSpec}
    (h : RodataTablesOk symAddr ro1 specs) :
    RodataTablesOk symAddr (ro1 ++ ro2) specs :=
  fun s hs off w hoff => readMemRegions_append_left (h s hs off w hoff)

private theorem memWidth_bytes_pos (w : MemWidth) : 0 < w.bytes := by
  cases w <;> decide

private theorem disjoint_region_not_hit {b1 b2 : BitVec 64} {bs1 bs2 : List (BitVec 8)}
    {off : Nat} {w : MemWidth}
    (hno1 : b1.toNat + bs1.length ≤ 2 ^ 64)
    (hno2 : b2.toNat + bs2.length ≤ 2 ^ 64)
    (hdisj : b1.toNat + bs1.length ≤ b2.toNat ∨ b2.toNat + bs2.length ≤ b1.toNat)
    (hoff : off + w.bytes ≤ bs2.length) :
    ¬ ((b2 + BitVec.ofNat 64 off - b1).toNat + w.bytes ≤ bs1.length) := by
  have hw : 0 < w.bytes := memWidth_bytes_pos w
  have hlt1 : b1.toNat < 2 ^ 64 := b1.isLt
  have hlt2 : b2.toNat < 2 ^ 64 := b2.isLt
  have haddr_lt : b2.toNat + off < 2 ^ 64 := by omega
  have haddr_toNat : (b2 + BitVec.ofNat 64 off).toNat = b2.toNat + off := by
    simp only [BitVec.toNat_add, BitVec.toNat_ofNat]
    have hoff_lt : off < 2 ^ 64 := by omega
    rw [Nat.mod_eq_of_lt hoff_lt, Nat.mod_eq_of_lt haddr_lt]
  have hsub : (b2 + BitVec.ofNat 64 off - b1).toNat =
      (2 ^ 64 - b1.toNat + (b2.toNat + off)) % 2 ^ 64 := by
    rw [BitVec.toNat_sub, haddr_toNat]
  rw [hsub]
  rcases hdisj with hle | hge
  · have hmod : (2 ^ 64 - b1.toNat + (b2.toNat + off)) % 2 ^ 64 =
        b2.toNat + off - b1.toNat := by
      have heq : 2 ^ 64 - b1.toNat + (b2.toNat + off) = 2 ^ 64 + (b2.toNat + off - b1.toNat) := by
        omega
      rw [heq, Nat.add_mod_left, Nat.mod_eq_of_lt (by omega)]
    rw [hmod]
    omega
  · have hmod : (2 ^ 64 - b1.toNat + (b2.toNat + off)) % 2 ^ 64 =
        2 ^ 64 - b1.toNat + (b2.toNat + off) :=
      Nat.mod_eq_of_lt (by omega)
    rw [hmod]
    omega

/-- Reading an in-bounds slice of any member region `(base, bs) ∈ ro` from a pairwise-disjoint
    region list returns `some ((bs.drop off).take w.bytes)`. -/
theorem readMemRegions_of_mem_disjoint {ro : List ReadRegion} {base : BitVec 64}
    {bs : List (BitVec 8)} {off : Nat} {w : MemWidth}
    (hdisj : ReadRegionsDisjoint ro)
    (hmem : (base, bs) ∈ ro)
    (hoff : off + w.bytes ≤ bs.length) :
    readMemRegions ro (base + BitVec.ofNat 64 off) w = some ((bs.drop off).take w.bytes) := by
  induction ro with
  | nil => cases hmem
  | cons r rest ih =>
    rcases hdisj with ⟨hno, hpw⟩
    rcases r with ⟨b1, bs1⟩
    cases hpw with
    | cons hhead htail =>
      have hno1 : b1.toNat + bs1.length ≤ 2 ^ 64 := hno (b1, bs1) (List.mem_cons_self ..)
      have hnoRest : ∀ q ∈ rest, q.1.toNat + q.2.length ≤ 2 ^ 64 :=
        fun q hq => hno q (List.mem_cons_of_mem _ hq)
      rcases List.mem_cons.mp hmem with heq | hmemRest
      · cases heq
        have hw : 0 < w.bytes := memWidth_bytes_pos w
        have hoff_lt : off < 2 ^ 64 := by omega
        have hdiff : (base + BitVec.ofNat 64 off - base).toNat = off := by
          have hcancel : base + BitVec.ofNat 64 off - base = BitVec.ofNat 64 off := by
            rw [BitVec.add_comm, BitVec.add_sub_cancel]
          rw [hcancel, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff_lt]
        simp only [readMemRegions, hdiff, decide_eq_true hoff, ↓reduceIte, Carbon.Pure.readSlice]
      · have hno2 : base.toNat + bs.length ≤ 2 ^ 64 := hnoRest (base, bs) hmemRest
        have hnot : ¬ ((base + BitVec.ofNat 64 off - b1).toNat + w.bytes ≤ bs1.length) :=
          disjoint_region_not_hit hno1 hno2 (hhead (base, bs) hmemRest) hoff
        simp only [readMemRegions, decide_eq_false hnot, Bool.false_eq_true, ↓reduceIte]
        exact ih ⟨hnoRest, htail⟩ hmemRest

private theorem drop_take_subslice {α : Type} (bs : List α) (relOff len off k : Nat)
    (h : off + k ≤ len) :
    (((bs.drop relOff).take len).drop off).take k = (bs.drop (relOff + off)).take k := by
  rw [List.drop_take, List.drop_drop, List.take_take]
  have hmin : min k (len - off) = k := Nat.min_eq_left (by omega)
  rw [hmin]

/-- Build `RodataTablesOk` from any pairwise-disjoint `ReadRegion` list covering every slice spec. -/
theorem rodataTablesOk_of_mem_readRegions {symAddr : Nat → BitVec 64} {ro : List ReadRegion}
    {specs : List RodataSliceSpec}
    (hdisj : ReadRegionsDisjoint ro)
    (hcover : ∀ s ∈ specs, ∃ r ∈ ro, ∃ relOff : Nat,
      symAddr s.symId + BitVec.ofInt 64 s.byteOffset = r.1 + BitVec.ofNat 64 relOff ∧
      relOff + s.bytes.length ≤ r.2.length ∧
      (r.2.drop relOff).take s.bytes.length = s.bytes) :
    RodataTablesOk symAddr ro specs := by
  intro s hs off w hoff
  obtain ⟨⟨base, bs⟩, hmem, relOff, haddr, hlen, hslice⟩ := hcover s hs
  dsimp only at haddr hlen hslice
  have haddr' :
      symAddr s.symId + BitVec.ofInt 64 s.byteOffset + BitVec.ofNat 64 off =
        base + BitVec.ofNat 64 (relOff + off) := by
    rw [haddr, BitVec.add_assoc, ← BitVec.ofNat_add]
  rw [haddr']
  have hread := readMemRegions_of_mem_disjoint hdisj hmem (off := relOff + off) (w := w)
    (by omega)
  rw [hread, ← hslice, drop_take_subslice bs relOff s.bytes.length off w.bytes hoff]

/-- Build `RodataTablesOk` directly from the `ReadRegion` list projected from `CrateRodata`
    (`atoms.map (fun a => (pl.atomAddr a.id, a.bytes))`). -/
theorem rodataTablesOk_of_readRegions (pl : LinkPlacement) (atoms : List ObjDataAtom)
    {symAddr : Nat → BitVec 64} {specs : List RodataSliceSpec}
    (hdisj : ReadRegionsDisjoint (atoms.map fun a => (pl.atomAddr a.id, a.bytes)))
    (hcover : ∀ s ∈ specs, ∃ a ∈ atoms, ∃ relOff : Nat,
      symAddr s.symId + BitVec.ofInt 64 s.byteOffset = pl.atomAddr a.id + BitVec.ofNat 64 relOff ∧
      relOff + s.bytes.length ≤ a.bytes.length ∧
      (a.bytes.drop relOff).take s.bytes.length = s.bytes) :
    RodataTablesOk symAddr (atoms.map fun a => (pl.atomAddr a.id, a.bytes)) specs := by
  apply rodataTablesOk_of_mem_readRegions hdisj
  intro s hs
  obtain ⟨a, ha, relOff, haddr, hlen, hslice⟩ := hcover s hs
  exact ⟨(pl.atomAddr a.id, a.bytes), List.mem_map.mpr ⟨a, ha, rfl⟩, relOff, haddr, hlen, hslice⟩

/-! ## 4. `R_AARCH64_PREL32` Jump/Lookup-Table Roundtrip -/

/-- Exact `R_AARCH64_PREL32` roundtrip: whenever `target - place ∈ [-2^31, 2^31)`, sign-extending
    the truncated 32-bit displacement back to 64 bits and adding to `place` recovers `target`. -/
theorem prel32_roundtrip {place target : BitVec 64}
    (h : Arm64.Obj.Prel32InRange place target) :
    place + ((target - place).truncate 32).signExtend 64 = target := by
  unfold Arm64.Obj.Prel32InRange at h
  have hsext : ((target - place).truncate 32).signExtend 64 = target - place := by
    apply BitVec.eq_of_toInt_eq
    have h1 : (((target - place).truncate 32).signExtend 64).toInt =
        ((target - place).truncate 32).toInt := by
      simp [BitVec.toInt_signExtend]
    rw [h1]
    have hlo : -(2 ^ 31 : Int) ≤ (target - place).toInt := h.1
    have hhi : (target - place).toInt < (2 ^ 31 : Int) := h.2
    have htoInt := BitVec.toInt_eq_toNat_cond (target - place)
    rw [BitVec.truncate_eq_setWidth, BitVec.toInt_setWidth]
    simp only [Int.bmod]
    split at htoInt <;> omega
  rw [hsext, BitVec.add_comm, BitVec.sub_add_cancel]

/-- Computable-predicate (`prel32InRangeBV`) form of `prel32_roundtrip`. -/
theorem prel32_roundtrip_of_bv {place target : BitVec 64}
    (h : prel32InRangeBV place target = true) :
    place + ((target - place).truncate 32).signExtend 64 = target :=
  prel32_roundtrip ((prel32InRangeBV_iff place target).mp h)

private theorem bv64_add_sub_add_right (a b c : BitVec 64) : (a + c) - (b + c) = a - b := by
  apply BitVec.eq_of_toNat_eq
  have ha := a.isLt
  have hb := b.isLt
  have hc := c.isLt
  simp only [BitVec.toNat_sub, BitVec.toNat_add]
  omega

/-- Specialization of `prel32_roundtrip` for relative lookup/jump tables where slot `base + off`
    stores an `R_AARCH64_PREL32` relocation targeting `tgt + off` so the 32-bit displacement is
    relative to `base`. -/
theorem prel32_roundtrip_tableBase {base tgt : BitVec 64} {off : Nat}
    (h : Arm64.Obj.Prel32InRange (base + BitVec.ofNat 64 off) (tgt + BitVec.ofNat 64 off)) :
    base + (((tgt + BitVec.ofNat 64 off) - (base + BitVec.ofNat 64 off)).truncate 32).signExtend 64 =
      tgt := by
  have hdiff : (tgt + BitVec.ofNat 64 off) - (base + BitVec.ofNat 64 off) = tgt - base :=
    bv64_add_sub_add_right tgt base (BitVec.ofNat 64 off)
  have hrng : Arm64.Obj.Prel32InRange base tgt := by
    unfold Arm64.Obj.Prel32InRange at h ⊢
    rwa [hdiff] at h
  rw [hdiff]
  exact prel32_roundtrip hrng

/-- Computable-predicate (`prel32InRangeBV`) form of `prel32_roundtrip_tableBase`. -/
theorem prel32_roundtrip_tableBase_of_bv {base tgt : BitVec 64} {off : Nat}
    (h : prel32InRangeBV (base + BitVec.ofNat 64 off) (tgt + BitVec.ofNat 64 off) = true) :
    base + (((tgt + BitVec.ofNat 64 off) - (base + BitVec.ofNat 64 off)).truncate 32).signExtend 64 =
      tgt :=
  prel32_roundtrip_tableBase ((prel32InRangeBV_iff _ _).mp h)

/-- Signed-addend (`BitVec.ofInt 64 addend`) form of `prel32_roundtrip_tableBase`. -/
theorem prel32_roundtrip_tableBase_int {base tgt : BitVec 64} {addend : Int}
    (h : Arm64.Obj.Prel32InRange (base + BitVec.ofInt 64 addend) (tgt + BitVec.ofInt 64 addend)) :
    base +
      (((tgt + BitVec.ofInt 64 addend) - (base + BitVec.ofInt 64 addend)).truncate 32).signExtend 64 =
      tgt := by
  have hdiff : (tgt + BitVec.ofInt 64 addend) - (base + BitVec.ofInt 64 addend) = tgt - base :=
    bv64_add_sub_add_right tgt base (BitVec.ofInt 64 addend)
  have hrng : Arm64.Obj.Prel32InRange base tgt := by
    unfold Arm64.Obj.Prel32InRange at h ⊢
    rwa [hdiff] at h
  rw [hdiff]
  exact prel32_roundtrip hrng

/-! ## 5. `AtomSep` `AbiCallOk` Context Adapters -/

/-- Discharge a framed `CrateRodata` region bundle directly from persistent `ctx ⊢ CrateRodata pl atoms`,
    leaving `CrateRodata` completely out of the campaign-facing `AbiSpec`. -/
theorem abiCallOk_with_crateRodata
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {pl : LinkPlacement} {atoms : List ObjDataAtom} {spec : AbiSpec}
    (hro : ctx ⊢ CrateRodata pl atoms)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size)
    (hok : AbiCallOk onExit entry ctx
      (spec.frame (regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes))))) :
    AbiCallOk onExit entry ctx spec := by
  intro rb cap hsp hcap
  have hregs : ctx ⊢ regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) :=
    Entails.trans hro (crateRodata_to_sepRegions pl atoms hnorel hlen)
  have hpre :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ⊢
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
          (spec.pre rb ∗
            regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)))) := by
    have hdup : ctx ⊢
        (ctx ∗ regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes))) :=
      Entails.trans (Entails.of_eq (pers_dup ctx)) (sepConj_mono_right ctx hregs)
    exact Entails.trans (sepConj_mono_left _ hdup) (Entails.of_eq (by sep_perm))
  have hpost : ∀ pc',
      (⌜pc' = rb.x30⌝ ∗ ∃ₛ rb', ⌜CalleeSavedPreserved rb rb'⌝ ∗
        regsOwn rb' ∗ StackBelow rb.sp cap ∗
        (spec.post rb rb' ∗
          regionsOwn (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)))) ⊢
      (⌜pc' = rb.x30⌝ ∗ ∃ₛ rb', ⌜CalleeSavedPreserved rb rb'⌝ ∗
        regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
    intro pc'
    refine sepConj_mono_right _ (sepExists_mono fun rb' => sepConj_mono_right _ ?_)
    refine sepConj_mono_right _ (sepConj_mono_right _ ?_)
    exact Entails.trans (sepConj_mono_right _ (affine_elim _)) (Entails.of_eq (sepConj_emp _))
  exact Reaches.conseq hpre hpost (hok rb cap hsp hcap)

/-- Pure `AbiCallOk` adapter: prepends `CrateRodata`'s `.discarded` regions to `extraRo rb` and
    discharges them from persistent `ctx ⊢ CrateRodata pl atoms`. -/
theorem abiCallOk_pure_with_crateRodata
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {pl : LinkPlacement} {atoms : List ObjDataAtom}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec}
    (hro : ctx ⊢ CrateRodata pl atoms)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (extraRo rb))
    (hpost : ∀ rb rb', ⌜rb'.x0 = retFn rb⌝ ∗ regionsOwn (extraRo rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (pureAbiSpec stackNeed preP
        (fun rb => (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) ++ extraRo rb)
        retFn)) :
    AbiCallOk onExit entry ctx target := by
  refine abiCallOk_with_crateRodata hro hnorel hlen ?_
  refine AbiCallOk.conseq hneed (fun rb => ?_) (fun rb rb' => ?_) hok
  · simp only [AbiSpec.frame, pureAbiSpec, regionsOwn_append]
    exact Entails.trans (sepConj_mono_left _ (hpre rb)) (Entails.of_eq (by sep_perm))
  · simp only [AbiSpec.frame, pureAbiSpec, regionsOwn_append]
    exact Entails.trans (Entails.of_eq (by sep_perm)) (sepConj_mono_left _ (hpost rb rb'))

/-- Pure `.rodata`-only `AbiCallOk` adapter (`extraRo = []`). -/
theorem abiCallOk_pure_rodata_only
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {pl : LinkPlacement} {atoms : List ObjDataAtom}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec}
    (hro : ctx ⊢ CrateRodata pl atoms)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝)
    (hpost : ∀ rb rb', ⌜rb'.x0 = retFn rb⌝ ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (pureAbiSpec stackNeed preP
        (fun _ => atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes))
        retFn)) :
    AbiCallOk onExit entry ctx target := by
  refine abiCallOk_pure_with_crateRodata (preP := preP) (extraRo := fun _ => []) (retFn := retFn)
    hro hnorel hlen hneed (fun rb => ?_) (fun rb rb' => ?_) ?_
  · simp only [regionsOwn, sepConj_emp]
    exact hpre rb
  · simp only [regionsOwn, sepConj_emp]
    exact hpost rb rb'
  · simpa only [List.append_nil] using hok

/-- Pure 2-register relational `AbiCallOk` adapter discharging `CrateRodata` from `ctx`. -/
theorem abiCallOk_purePairRel_with_crateRodata
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {pl : LinkPlacement} {atoms : List ObjDataAtom}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {target : AbiSpec}
    (hro : ctx ⊢ CrateRodata pl atoms)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (extraRo rb))
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ regionsOwn (extraRo rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (purePairRelAbiSpec stackNeed preP
        (fun rb => (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) ++ extraRo rb)
        retRel)) :
    AbiCallOk onExit entry ctx target := by
  refine abiCallOk_with_crateRodata hro hnorel hlen ?_
  refine AbiCallOk.conseq hneed (fun rb => ?_) (fun rb rb' => ?_) hok
  · simp only [AbiSpec.frame, purePairRelAbiSpec, regionsOwn_append]
    exact Entails.trans (sepConj_mono_left _ (hpre rb)) (Entails.of_eq (by sep_perm))
  · simp only [AbiSpec.frame, purePairRelAbiSpec, regionsOwn_append]
    exact Entails.trans (Entails.of_eq (by sep_perm)) (sepConj_mono_left _ (hpost rb rb'))

/-- State-passing (`retCount = 1`) `AbiCallOk` adapter discharging `CrateRodata` from `ctx`. -/
theorem abiCallOk_state_with_crateRodata
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {pl : LinkPlacement} {atoms : List ObjDataAtom}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {rwIn rwOut : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec}
    (hro : ctx ⊢ CrateRodata pl atoms)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (extraRo rb))
    (hpost : ∀ rb rb',
      ⌜rb'.x0 = retFn rb⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (extraRo rb) ⊢
        target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateAbiSpec stackNeed preP
        (fun rb => (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) ++ extraRo rb)
        rwIn retFn rwOut)) :
    AbiCallOk onExit entry ctx target := by
  refine abiCallOk_with_crateRodata hro hnorel hlen ?_
  refine AbiCallOk.conseq hneed (fun rb => ?_) (fun rb rb' => ?_) hok
  · simp only [AbiSpec.frame, stateAbiSpec, regionsOwn_append]
    exact Entails.trans (sepConj_mono_left _ (hpre rb)) (Entails.of_eq (by sep_perm))
  · simp only [AbiSpec.frame, stateAbiSpec, regionsOwn_append]
    exact Entails.trans (Entails.of_eq (by sep_perm)) (sepConj_mono_left _ (hpost rb rb'))

/-- State-passing void (`retCount = 0`) `AbiCallOk` adapter discharging `CrateRodata` from `ctx`. -/
theorem abiCallOk_stateVoid_with_crateRodata
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {pl : LinkPlacement} {atoms : List ObjDataAtom}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {rwIn rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hro : ctx ⊢ CrateRodata pl atoms)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (extraRo rb))
    (hpost : ∀ rb rb', rwRegionsOwn (rwOut rb) ∗ regionsOwn (extraRo rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP
        (fun rb => (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) ++ extraRo rb)
        rwIn rwOut)) :
    AbiCallOk onExit entry ctx target := by
  refine abiCallOk_with_crateRodata hro hnorel hlen ?_
  refine AbiCallOk.conseq hneed (fun rb => ?_) (fun rb rb' => ?_) hok
  · simp only [AbiSpec.frame, stateVoidAbiSpec, regionsOwn_append]
    exact Entails.trans (sepConj_mono_left _ (hpre rb)) (Entails.of_eq (by sep_perm))
  · simp only [AbiSpec.frame, stateVoidAbiSpec, regionsOwn_append]
    exact Entails.trans (Entails.of_eq (by sep_perm)) (sepConj_mono_left _ (hpost rb rb'))

/-- State-passing 2-register relational `AbiCallOk` adapter discharging `CrateRodata` from `ctx`. -/
theorem abiCallOk_statePairRel_with_crateRodata
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {pl : LinkPlacement} {atoms : List ObjDataAtom}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {rwIn rwOut : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {target : AbiSpec}
    (hro : ctx ⊢ CrateRodata pl atoms)
    (hnorel : ∀ a ∈ atoms, a.relocs = [])
    (hlen : ∀ a ∈ atoms, a.bytes.length = a.size)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (extraRo rb))
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (extraRo rb) ⊢
        target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP
        (fun rb => (atoms.map fun a => (pl.atomAddr a.id, .discarded, a.bytes)) ++ extraRo rb)
        rwIn retRel rwOut)) :
    AbiCallOk onExit entry ctx target := by
  refine abiCallOk_with_crateRodata hro hnorel hlen ?_
  refine AbiCallOk.conseq hneed (fun rb => ?_) (fun rb rb' => ?_) hok
  · simp only [AbiSpec.frame, statePairRelAbiSpec, regionsOwn_append]
    exact Entails.trans (sepConj_mono_left _ (hpre rb)) (Entails.of_eq (by sep_perm))
  · simp only [AbiSpec.frame, statePairRelAbiSpec, regionsOwn_append]
    exact Entails.trans (Entails.of_eq (by sep_perm)) (sepConj_mono_left _ (hpost rb rb'))

/-! ## 6. `.rodata` Simplification Tactic (`vdec_rodata`) -/

/-- Normalize `.rodata` offset arithmetic, table-stride shifts, and little-endian byte roundtrips
    in `VDec.High` equivalence goals without unfolding `CrateRodata`. -/
macro "vdec_rodata" : tactic => `(tactic| (
  simp only [
    VDec.High.bv64_ofInt_zero,
    VDec.High.bv64_add_zero,
    VDec.High.bv64_shl_1_eq_mul_2,
    VDec.High.bv64_shl_2_eq_mul_4,
    VDec.High.bv64_shl_3_eq_mul_8,
    List.headD_cons,
    Carbon.Pure.word16OfBytesLE_leBytes16,
    Carbon.Pure.word32OfBytesLE_leBytes32,
    Carbon.Pure.word64OfBytesLE_leBytes64,
    bind,
    Option.map_some,
    Option.bind_some
  ]))

end VDec.High
