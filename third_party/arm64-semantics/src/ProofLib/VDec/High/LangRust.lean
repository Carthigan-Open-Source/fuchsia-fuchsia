/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.High.Lens

/-!
# Rust Language Kit over `ProofLib.VDec.{Extract,High}` (`VDec.High.LangRust`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Compositional combinators for Rust ABI and codegen patterns lifted by
  `arm64-decompile`:
  1. **`RustSlice` (`&[u8]`) & `RustMutSlice` (`&mut [u8]`)**:
     - Fat-pointer `(ptr, len)` views bridging to `ReadRegion`, `SepRegion`, `RWRegion`, and
       `ptsTo`.
     - Bounds-check auto-collapse (`boundsCheck_collapse`, `checkedReadByte_collapse`): collapses
       cold-panic `if len ≤ idx then none else ...` guards (emitted from `Term.unreachable`
       bounds-check panic blocks) and memory reads directly into `bytes[i]`.
  2. **`RustSliceIter` (`(cur, end)` & `(cur, rem)` slice iterators ↔ `Nat` index `i ≤ len`)**:
     - Pointer-to-index transport lemmas (`cur_eq_end_iff`, `cur_ne_end_iff`, `next_cur`,
       `next_rem`, `readCur`) and a one-call `List.foldl` lifting theorem (`foldl_of_rem_loop`)
       for post-increment slice loops.
  3. **`RustResult` / `x8` `sret` `24B` `StructCodec` / `Option` / `?` (`tryBind`)**:
     - Verified 24-byte `x8` `sret` `StructCodec` (`rustResult24Codec`) for
       `Result<(BitVec 64, BitVec 64), BitVec 64>`, direct `sret24_writeOk_collapse` /
       `sret24_writeErr_collapse` RW-region lemmas, 2-register `Option` decoder
       (`decodeOption2Reg`), and `?` early-exit combinator laws (`RustResult.tryBind`).
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Carbon VDec.Extract

/-! ## 1. `RustSlice` (`&[u8]`), `RustMutSlice` (`&mut [u8]`), & Bounds-Check Auto-Collapse -/

/-- A read-only Rust byte slice `&[u8]` represented by its base pointer `ptr` and logical contents
    `bytes`. Its ABI length register is `s.len = BitVec.ofNat 64 s.bytes.length`. -/
structure RustSlice where
  ptr : BitVec 64
  bytes : List (BitVec 8)
  deriving DecidableEq, Repr, Inhabited

/-- ABI length word (`usize`) of a `RustSlice`. -/
@[expose] def RustSlice.len (s : RustSlice) : BitVec 64 :=
  BitVec.ofNat 64 s.bytes.length

/-- In-bounds predicate for a `Nat` index into `s`. -/
@[expose] def RustSlice.inBounds (s : RustSlice) (i : Nat) : Prop :=
  i < s.bytes.length

/-- Address of byte `i` within `s`. -/
@[expose] def RustSlice.elemAddr (s : RustSlice) (i : Nat) : BitVec 64 :=
  s.ptr + BitVec.ofNat 64 i

/-- Read-only VDec memory region backing `s`. -/
@[expose] def RustSlice.toReadRegion (s : RustSlice) : ReadRegion :=
  (s.ptr, s.bytes)

/-- Separation-logic read-only region backing `s` at fraction `dq`. -/
@[expose] def RustSlice.toSepRegion (s : RustSlice) (dq : Dfrac) : SepRegion :=
  (s.ptr, dq, s.bytes)

/-- Separation-logic ownership predicate for `&[u8]`. -/
@[expose] def RustSlice.own (s : RustSlice) (dq : Dfrac) : SepProp :=
  ptsTo s.ptr dq s.bytes

/-- A mutable Rust byte slice `&mut [u8]` backed by an initialized `RWRegion`. -/
structure RustMutSlice where
  ptr : BitVec 64
  bytes : List (BitVec 8)
  deriving DecidableEq, Repr, Inhabited

@[expose] def RustMutSlice.len (s : RustMutSlice) : BitVec 64 :=
  BitVec.ofNat 64 s.bytes.length

@[expose] def RustMutSlice.toRWRegion (s : RustMutSlice) : RWRegion :=
  RWRegion.init s.ptr s.bytes

@[expose] def RustMutSlice.own (s : RustMutSlice) : SepProp :=
  ptsTo s.ptr .full s.bytes

@[expose] def RustMutSlice.set (s : RustMutSlice) (i : Nat) (b : BitVec 8) : RustMutSlice :=
  { s with bytes := s.bytes.set i b }

private theorem add_sub_self_toNat (base : BitVec 64) {i : Nat} (hi : i < 2 ^ 64) :
    (base + BitVec.ofNat 64 i - base).toNat = i := by
  have hsub : base + BitVec.ofNat 64 i - base = BitVec.ofNat 64 i := by bv_omega
  rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hi]

private theorem readSlice_one (bs : List (BitVec 8)) {i : Nat} (hi : i < bs.length) :
    Carbon.Pure.readSlice bs i 1 = [bs[i]'hi] := by
  unfold Carbon.Pure.readSlice
  have h1 : bs.drop i = bs[i]'hi :: bs.drop (i + 1) := List.drop_eq_getElem_cons hi
  rw [h1]
  rfl

/-- Reading byte `i` from the head `RustSlice` region recovers `some [s.bytes[i]]`. -/
theorem RustSlice.readByte_head (s : RustSlice) (rest : List ReadRegion) {i : Nat}
    (hi : s.inBounds i) (hlen : s.bytes.length < 2 ^ 64) :
    readMemRegions (s.toReadRegion :: rest) (s.elemAddr i) .B8 = some [s.bytes[i]'hi] := by
  unfold readMemRegions RustSlice.toReadRegion RustSlice.elemAddr
  have hoff : (s.ptr + BitVec.ofNat 64 i - s.ptr).toNat = i :=
    add_sub_self_toNat s.ptr (by unfold RustSlice.inBounds at hi; omega)
  simp only [hoff, Arm64.MemWidth.bytes]
  have hle : i + 1 ≤ s.bytes.length := hi
  simp only [decide_eq_true hle, ↓reduceIte, readSlice_one s.bytes hi]

/-- Reading byte `idx.toNat` (given raw `BitVec 64` index `idx`) from `s.toReadRegion :: rest`. -/
theorem RustSlice.readByte_bv_head (s : RustSlice) (rest : List ReadRegion) {idx : BitVec 64}
    (hi : idx.toNat < s.bytes.length) :
    readMemRegions (s.toReadRegion :: rest) (s.ptr + idx) .B8 = some [s.bytes[idx.toNat]'hi] := by
  unfold readMemRegions RustSlice.toReadRegion
  have hsub : s.ptr + idx - s.ptr = idx := by bv_omega
  simp only [hsub, Arm64.MemWidth.bytes]
  have hle : idx.toNat + 1 ≤ s.bytes.length := hi
  simp only [decide_eq_true hle, ↓reduceIte, readSlice_one s.bytes hi]

/-- Reading byte `idx` via `readStateMem` when the RW regions miss `s.ptr + idx` (e.g. a disjoint
    `sret` buffer) collapses directly to `some [s.bytes[idx.toNat]]`. -/
theorem RustSlice.readByte_state_miss (s : RustSlice) (roRest : List ReadRegion)
    (rw : List RWRegion) {idx : BitVec 64}
    (hi : idx.toNat < s.bytes.length)
    (hmiss : readRWRegions rw (s.ptr + idx) .B8 = .miss) :
    readStateMem (s.toReadRegion :: roRest) rw (s.ptr + idx) .B8 = some [s.bytes[idx.toNat]'hi] := by
  unfold readStateMem
  rw [hmiss]
  exact s.readByte_bv_head roRest hi

/-- Bounds-check auto-collapse for `Term.unreachable` cold panic guards (`if s.len ≤ idx then none
    else k`): when `idx.toNat < s.bytes.length < 2^64`, the panic branch vanishes immediately. -/
theorem RustSlice.boundsCheck_collapse {α : Type} (s : RustSlice) {idx : BitVec 64}
    (hi : idx.toNat < s.bytes.length) (hlen : s.bytes.length < 2 ^ 64)
    (k : Option α) :
    (if s.len ≤ idx then (none : Option α) else k) = k := by
  have hnot : ¬ (s.len ≤ idx) := by
    unfold RustSlice.len
    rw [BitVec.le_def, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlen]
    omega
  simp [hnot]

/-- Combined bounds-check + byte-read auto-collapse: collapses a Rust cold-panic guard followed by
    `readMemRegions` directly into `f s.bytes[idx.toNat]`. -/
theorem RustSlice.checkedReadByte_collapse {α : Type} (s : RustSlice) (rest : List ReadRegion)
    {idx : BitVec 64} (hi : idx.toNat < s.bytes.length) (hlen : s.bytes.length < 2 ^ 64)
    (f : BitVec 8 → Option α) :
    (if s.len ≤ idx then (none : Option α) else
      (readMemRegions (s.toReadRegion :: rest) (s.ptr + idx) .B8).bind
        (fun bs => f (bs.headD 0#8))) = f (s.bytes[idx.toNat]'hi) := by
  rw [s.boundsCheck_collapse hi hlen, s.readByte_bv_head rest hi]
  rfl

/-- Bounds-checked write collapse on a head `RustMutSlice` RW region. -/
theorem RustMutSlice.writeByte_head (s : RustMutSlice) (rest : List RWRegion)
    {i : Nat} (hi : i < s.bytes.length) (hlen : s.bytes.length < 2 ^ 64) (b : BitVec 8) :
    writeRWRegions (s.toRWRegion :: rest) (s.ptr + BitVec.ofNat 64 i) [b] =
      some ((s.set i b).toRWRegion :: rest) := by
  unfold writeRWRegions RustMutSlice.toRWRegion RWRegion.init RustMutSlice.set
  have hoff : (s.ptr + BitVec.ofNat 64 i - s.ptr).toNat = i :=
    add_sub_self_toNat s.ptr (by omega)
  simp only [hoff, List.length_singleton, List.length_map]
  have hle : i + 1 ≤ s.bytes.length := hi
  simp only [decide_eq_true hle, ↓reduceIte]
  congr 1; congr 1; congr 1
  unfold writeOptSlice
  simp only [List.map_cons, List.map_nil, List.length_cons, List.length_nil]
  rw [← List.map_take, ← List.map_drop]
  change (s.bytes.take i).map some ++ [b].map some ++ (s.bytes.drop (i + 1)).map some =
    (s.bytes.set i b).map some
  rw [← List.map_append, ← List.map_append]
  congr 1
  have hset : s.bytes.set i b = s.bytes.take i ++ [b] ++ s.bytes.drop (i + 1) := by
    apply List.ext_getElem
    · simp; omega
    · intro k hk1 _
      rw [List.getElem_set]
      by_cases hki : k = i
      · subst hki
        have ht : (s.bytes.take k).length = k := List.length_take_of_le (by omega)
        simp only [↓reduceIte, List.append_assoc]
        rw [List.getElem_append_right (by omega)]
        simp [ht]
      · simp only [Ne.symm hki, ↓reduceIte, List.append_assoc]
        by_cases hlt : k < i
        · rw [List.getElem_append_left (by rw [List.length_take_of_le (by omega)]; exact hlt)]
          exact List.getElem_take.symm
        · have hk : k < s.bytes.length := by simpa using hk1
          have ht : (s.bytes.take i).length = i := List.length_take_of_le (by omega)
          rw [List.getElem_append_right (by omega)]
          change s.bytes[k]'hk =
            (b :: s.bytes.drop (i + 1))[k - (s.bytes.take i).length]'(by simp [ht]; omega)
          have hsub : k - (s.bytes.take i).length = (k - i - 1) + 1 := by omega
          simp only [hsub, List.getElem_cons_succ, List.getElem_drop]
          congr 1; omega
  exact hset.symm

/-! ## 2. `RustSliceIter` (`(cur, end)` & `(cur, rem)` Pointer Iterators ↔ `Nat` Index) -/

/-- Cursor position `idx ≤ slice.bytes.length` inside a `RustSlice`, connecting Rust's
    `(cur, end)` / `(cur, rem)` pointer-pair loop representations to `Nat` slice indexing. -/
structure RustSliceIter where
  slice : RustSlice
  idx : Nat
  hidx : idx ≤ slice.bytes.length
  hlen : slice.bytes.length < 2 ^ 64

@[expose] def RustSliceIter.cur (it : RustSliceIter) : BitVec 64 :=
  it.slice.ptr + BitVec.ofNat 64 it.idx

@[expose] def RustSliceIter.endPtr (it : RustSliceIter) : BitVec 64 :=
  it.slice.ptr + BitVec.ofNat 64 it.slice.bytes.length

@[expose] def RustSliceIter.rem (it : RustSliceIter) : BitVec 64 :=
  BitVec.ofNat 64 (it.slice.bytes.length - it.idx)

@[expose] def RustSliceIter.advance (it : RustSliceIter) (hlt : it.idx < it.slice.bytes.length) :
    RustSliceIter where
  slice := it.slice
  idx := it.idx + 1
  hidx := hlt
  hlen := it.hlen

theorem RustSliceIter.cur_eq_end_iff (it : RustSliceIter) :
    (it.cur == it.endPtr) = decide (it.idx = it.slice.bytes.length) := by
  unfold RustSliceIter.cur RustSliceIter.endPtr
  have h1 : it.idx < 2 ^ 64 := Nat.lt_of_le_of_lt it.hidx it.hlen
  by_cases h : it.idx = it.slice.bytes.length
  · simp [h]
  · simp only [decide_eq_false h]
    rw [beq_eq_false_iff_ne]
    intro heq
    have hsub : BitVec.ofNat 64 it.idx = BitVec.ofNat 64 it.slice.bytes.length := by bv_omega
    have hnat := congrArg BitVec.toNat hsub
    simp only [BitVec.toNat_ofNat, Nat.mod_eq_of_lt h1, Nat.mod_eq_of_lt it.hlen] at hnat
    exact h hnat

theorem RustSliceIter.cur_ne_end_iff (it : RustSliceIter) :
    (it.cur != it.endPtr) = decide (it.idx < it.slice.bytes.length) := by
  unfold bne
  rw [it.cur_eq_end_iff]
  have hle := it.hidx
  by_cases h : it.idx = it.slice.bytes.length
  · simp [h]
  · have hlt : it.idx < it.slice.bytes.length := by omega
    simp [h, hlt]

theorem RustSliceIter.next_cur (it : RustSliceIter) (hlt : it.idx < it.slice.bytes.length) :
    it.cur + 1#64 = (it.advance hlt).cur := by
  unfold RustSliceIter.cur RustSliceIter.advance
  bv_omega

theorem RustSliceIter.next_rem (it : RustSliceIter) (hlt : it.idx < it.slice.bytes.length) :
    it.rem - 1#64 = (it.advance hlt).rem := by
  unfold RustSliceIter.rem RustSliceIter.advance
  have h1 : it.slice.bytes.length - it.idx = (it.slice.bytes.length - (it.idx + 1)) + 1 := by omega
  rw [h1]
  bv_omega

theorem RustSliceIter.readCur (it : RustSliceIter) (rest : List ReadRegion)
    (hlt : it.idx < it.slice.bytes.length) :
    readMemRegions (it.slice.toReadRegion :: rest) it.cur .B8 =
      some [it.slice.bytes[it.idx]'hlt] :=
  it.slice.readByte_head rest hlt it.hlen

/-- General `(cur, rem)` post-increment slice iterator lifting lemma: lifts any fuel-indexed
    `do { let bs ← readMemRegions mem cur .B8; let acc' := step acc (bs.headD 0#8);
    if rem != 1#64 then loop (cur+1) (rem-1) acc' else some acc' }` loop over `s.toReadRegion :: rest`
    directly to `List.foldl step init (s.bytes.drop i)`. -/
theorem RustSliceIter.foldl_of_rem_loop {α : Type}
    (s : RustSlice) (rest : List ReadRegion)
    (step : α → BitVec 8 → α)
    (loop : Nat → BitVec 64 → BitVec 64 → α → Option α)
    (hstep : ∀ fuel cur rem acc,
      loop (fuel + 1) cur rem acc = do
        let bs ← readMemRegions (s.toReadRegion :: rest) cur .B8
        let acc' := step acc (bs.headD 0#8)
        if rem != 1#64 then
          loop fuel (cur + 1#64) (rem - 1#64) acc'
        else
          some acc')
    (hlen : s.bytes.length < 2 ^ 64)
    {k : Nat} {i : Nat} (hi : i + k = s.bytes.length) (hk : 0 < k)
    (fuel : Nat) (hfuel : k ≤ fuel) (acc : α) :
    loop fuel (s.ptr + BitVec.ofNat 64 i) (BitVec.ofNat 64 k) acc =
      some ((s.bytes.drop i).foldl step acc) := by
  induction k generalizing i fuel acc with
  | zero => omega
  | succ k ih =>
    cases fuel with
    | zero => omega
    | succ fuel =>
      rw [hstep]
      have hlt : i < s.bytes.length := by omega
      have hread : readMemRegions (s.toReadRegion :: rest) (s.ptr + BitVec.ofNat 64 i) .B8 =
          some [s.bytes[i]'hlt] := s.readByte_head rest hlt hlen
      rw [hread]
      dsimp only [Bind.bind, Option.bind, List.headD]
      have hdrop : s.bytes.drop i = s.bytes[i]'hlt :: s.bytes.drop (i + 1) :=
        List.drop_eq_getElem_cons hlt
      rw [hdrop, List.foldl_cons]
      cases k with
      | zero =>
        have hdropEnd : s.bytes.drop (i + 1) = [] := List.drop_eq_nil_of_le (by omega)
        simp [hdropEnd]
      | succ k' =>
        have hne : (BitVec.ofNat 64 (k' + 1 + 1) != 1#64) = true := by
          rw [bne_iff_ne]
          intro heq
          have hn := congrArg BitVec.toNat heq
          have hlt64 : k' + 1 + 1 < 2 ^ 64 := by omega
          simp only [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt64] at hn
          omega
        simp only [hne, ↓reduceIte]
        have hcur : s.ptr + BitVec.ofNat 64 i + 1#64 = s.ptr + BitVec.ofNat 64 (i + 1) := by bv_omega
        have hrem : BitVec.ofNat 64 (k' + 1 + 1) - 1#64 = BitVec.ofNat 64 (k' + 1) := by bv_omega
        rw [hcur, hrem]
        exact ih (i := i + 1) (by omega) (by omega) fuel (by omega) (step acc (s.bytes[i]'hlt))

/-! ## 3. `RustResult` / `x8` `sret` Codec / `Option` / `?` (`tryBind`) -/

/-- Pure Rust `Result<T, E>` model. -/
inductive RustResult (T E : Type) where
  | ok (val : T)
  | err (err : E)
  deriving DecidableEq, Repr

/-- Rust `?` early-exit propagation combinator. -/
@[expose] def RustResult.tryBind {A B E : Type} (r : RustResult A E) (f : A → RustResult B E) :
    RustResult B E :=
  match r with
  | .ok a => f a
  | .err e => .err e

@[simp] theorem RustResult.tryBind_ok {A B E : Type} (a : A) (f : A → RustResult B E) :
    (RustResult.ok a).tryBind f = f a := rfl

@[simp] theorem RustResult.tryBind_err {A B E : Type} (e : E) (f : A → RustResult B E) :
    (RustResult.err e).tryBind f = .err e := rfl

/-- Pure decoder for Rust 2-register `Option<u64>` returns `(x0 = tag, x1 = val)`:
    `tag == 0` is `none`, `tag == 1` is `some val`. -/
@[expose] def decodeOption2Reg (tag val : BitVec 64) : Option (BitVec 64) :=
  if tag == 0#64 then none else some val

/-- 24-byte AAPCS64 `x8` `sret` layout for `Result<(u64, u64), u64>` emitted by `rustc`:
    - `Ok((a, b))` → `[le64 0, le64 a, le64 b]` (24 initialized bytes)
    - `Err(e)`     → `[le64 1, le64 e, none×8]` (16 initialized bytes + 8 uninit padding bytes). -/
@[expose] def encodeResult24 (r : RustResult (BitVec 64 × BitVec 64) (BitVec 64)) :
    List (Option (BitVec 8)) :=
  match r with
  | .ok (a, b) =>
      (Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a ++ Arm64.leBytes64 b).map some
  | .err e =>
      (Arm64.leBytes64 1#64 ++ Arm64.leBytes64 e).map some ++ List.replicate 8 none

@[expose] def decodeResult24 (obs : List (Option (BitVec 8))) :
    Option (RustResult (BitVec 64 × BitVec 64) (BitVec 64)) := do
  let tag ← readOptField (FieldLens.u64 0) obs
  let p0 ← readOptField (FieldLens.u64 8) obs
  if tag == 0#64 then
    let p1 ← readOptField (FieldLens.u64 16) obs
    some (.ok (p0, p1))
  else if tag == 1#64 then
    some (.err p0)
  else
    none

theorem encodeResult24_length (r : RustResult (BitVec 64 × BitVec 64) (BitVec 64)) :
    (encodeResult24 r).length = 24 := by
  cases r with
  | ok p =>
    rcases p with ⟨a, b⟩
    simp [encodeResult24, Carbon.Pure.leBytes64_length]
  | err e =>
    simp [encodeResult24, Carbon.Pure.leBytes64_length]

/-- Verified `StructCodec` for 24-byte `x8` `sret` `Result<(u64, u64), u64>`. -/
@[expose] def rustResult24Codec :
    StructCodec (RustResult (BitVec 64 × BitVec 64) (BitVec 64)) where
  size := 24
  decode := decodeResult24
  encode := encodeResult24
  encode_len := encodeResult24_length
  decode_encode := fun r => by
    cases r with
    | ok p =>
      rcases p with ⟨a, b⟩
      unfold decodeResult24 encodeResult24
      have hlen : (Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a ++ Arm64.leBytes64 b).length = 24 := by
        simp [Carbon.Pure.leBytes64_length]
      have h0 : readOptField (FieldLens.u64 0)
          ((Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a ++ Arm64.leBytes64 b).map some) = some 0#64 := by
        rw [readOptField_map_some _ _ (by dsimp [FieldLens.u64, Arm64.MemWidth.bytes]; omega)]
        dsimp [FieldLens.u64, Arm64.MemWidth.bytes, Carbon.Pure.readSlice]
        rw [List.drop_zero, List.append_assoc,
          List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
          List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length]),
          Carbon.Pure.word64OfBytesLE_leBytes64]
      have h8 : readOptField (FieldLens.u64 8)
          ((Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a ++ Arm64.leBytes64 b).map some) = some a := by
        rw [readOptField_map_some _ _ (by dsimp [FieldLens.u64, Arm64.MemWidth.bytes]; omega)]
        dsimp [FieldLens.u64, Arm64.MemWidth.bytes, Carbon.Pure.readSlice]
        rw [List.append_assoc, List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length])]
        have hdrop : (Arm64.leBytes64 0#64).drop 8 = [] :=
          List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length])
        rw [hdrop, List.nil_append,
          List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
          List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length]),
          Carbon.Pure.word64OfBytesLE_leBytes64]
      have h16 : readOptField (FieldLens.u64 16)
          ((Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a ++ Arm64.leBytes64 b).map some) = some b := by
        rw [readOptField_map_some _ _ (by dsimp [FieldLens.u64, Arm64.MemWidth.bytes]; omega)]
        dsimp [FieldLens.u64, Arm64.MemWidth.bytes, Carbon.Pure.readSlice]
        have hd : (Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a ++ Arm64.leBytes64 b).drop 16 =
            Arm64.leBytes64 b := by
          rw [List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length])]
          have h16e : (Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a).drop 16 = [] :=
            List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length])
          rw [h16e, List.nil_append]
        rw [hd, List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length]),
          Carbon.Pure.word64OfBytesLE_leBytes64]
      dsimp only [Bind.bind, Option.bind]
      rw [h0]; dsimp only [Option.bind]
      rw [h8]; dsimp only [Option.bind]
      rw [show (0#64 == 0#64) = true from rfl]
      simp only [↓reduceIte, h16]
    | err e =>
      unfold decodeResult24 encodeResult24
      have hlen16 : ((Arm64.leBytes64 1#64 ++ Arm64.leBytes64 e).map some).length = 16 := by
        simp [Carbon.Pure.leBytes64_length]
      have hlen24 :
          ((Arm64.leBytes64 1#64 ++ Arm64.leBytes64 e).map some ++ List.replicate 8 none).length = 24 := by
        simp [Carbon.Pure.leBytes64_length]
      have h0 : readOptField (FieldLens.u64 0)
          ((Arm64.leBytes64 1#64 ++ Arm64.leBytes64 e).map some ++ List.replicate 8 none) = some 1#64 := by
        rw [readOptField_of_le _ _ (by rw [hlen24]; decide)]
        dsimp [readOptSlice, FieldLens.u64, Arm64.MemWidth.bytes]
        rw [List.drop_zero, List.take_append_of_le_length (by omega), ← List.map_take,
          List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
          List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length]),
          readOptBytes_map_some]
        simp [Carbon.Pure.word64OfBytesLE_leBytes64]
      have h8 : readOptField (FieldLens.u64 8)
          ((Arm64.leBytes64 1#64 ++ Arm64.leBytes64 e).map some ++ List.replicate 8 none) = some e := by
        rw [readOptField_of_le _ _ (by rw [hlen24]; decide)]
        dsimp [readOptSlice, FieldLens.u64, Arm64.MemWidth.bytes]
        rw [List.drop_append_of_le_length (by omega)]
        have hd8 : ((Arm64.leBytes64 1#64 ++ Arm64.leBytes64 e).map some).drop 8 =
            (Arm64.leBytes64 e).map some := by
          rw [← List.map_drop, List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length])]
          have h8e : (Arm64.leBytes64 1#64).drop 8 = [] :=
            List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length])
          rw [h8e, List.nil_append]
        rw [hd8, List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
          List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length]),
          readOptBytes_map_some]
        simp [Carbon.Pure.word64OfBytesLE_leBytes64]
      dsimp only [Bind.bind, Option.bind]
      rw [h0]; dsimp only [Option.bind]
      rw [h8]; rfl

/-- Collapse `str b, [sret + 16]` followed by `stp 0, a, [sret]` into `rustResult24Codec.encode (.ok (a, b))`. -/
theorem sret24_writeOk_collapse (sret : BitVec 64) (rest : List RWRegion) (a b : BitVec 64) :
    (do
      let rw ← writeRWRegions (RWRegion.uninit sret 24 :: rest) (sret + 0x10#64) (Arm64.leBytes64 b)
      writeRWRegions rw sret (Arm64.leBytes64 0#64 ++ Arm64.leBytes64 a)) =
    some ((sret, rustResult24Codec.encode (.ok (a, b))) :: rest) := by
  unfold writeRWRegions RWRegion.uninit writeOptSlice rustResult24Codec encodeResult24
  have h16 : (sret + 0x10#64 - sret).toNat = 16 := by bv_omega
  have h0 : (sret - sret).toNat = 0 := by bv_omega
  simp only [h16, Carbon.Pure.leBytes64_length, List.length_replicate,
    show decide (16 + 8 ≤ 24) = true from rfl, ↓reduceIte, Bind.bind, Option.bind,
    List.length_append, List.length_take, List.length_drop, List.length_map]
  simp only [h0, List.take_zero, List.nil_append, List.take_replicate, List.drop_replicate,
    show min 16 24 = 16 from rfl, show 24 - (16 + 8) = 0 from rfl, List.replicate_zero,
    List.append_nil, show decide (0 + (8 + 8) ≤ 16 + 8 + 0) = true from rfl, ↓reduceIte]
  have hd : (List.replicate 16 (none : Option (BitVec 8)) ++ (Arm64.leBytes64 b).map some).drop
      (0 + (8 + 8)) = (Arm64.leBytes64 b).map some := by
    rw [List.drop_append_of_le_length (by simp)]
    simp
  rw [hd, List.map_append, List.map_append, List.map_append]

/-- Collapse `stp 1, e, [sret]` into `rustResult24Codec.encode (.err e)`. -/
theorem sret24_writeErr_collapse (sret : BitVec 64) (rest : List RWRegion) (e : BitVec 64) :
    writeRWRegions (RWRegion.uninit sret 24 :: rest) sret
      (Arm64.leBytes64 1#64 ++ Arm64.leBytes64 e) =
    some ((sret, rustResult24Codec.encode (.err e)) :: rest) := by
  unfold writeRWRegions RWRegion.uninit writeOptSlice rustResult24Codec encodeResult24
  have h0 : (sret - sret).toNat = 0 := by bv_omega
  simp only [h0, List.length_append, List.length_map, Carbon.Pure.leBytes64_length,
    List.length_replicate, show decide (0 + (8 + 8) ≤ 24) = true from rfl, ↓reduceIte,
    List.take_zero, List.nil_append, List.drop_replicate,
    show 24 - (0 + (8 + 8)) = 8 from rfl]

/-- Disjointness helper: an `sret` 24-byte region misses any address `addr` with
    `24 ≤ (addr - sret).toNat`. -/
theorem sret24_read_miss (sret addr : BitVec 64)
    (hdisj : 24 ≤ (addr - sret).toNat) :
    readRWRegions [RWRegion.uninit sret 24] addr .B8 = .miss := by
  unfold readRWRegions RWRegion.uninit
  have hnot : ¬ ((addr - sret).toNat + Arm64.MemWidth.B8.bytes ≤
      (List.replicate 24 (none : Option (BitVec 8))).length) := by
    simp only [Arm64.MemWidth.bytes, List.length_replicate]
    omega
  simp only [decide_eq_false hnot]
  rfl

end VDec.High
