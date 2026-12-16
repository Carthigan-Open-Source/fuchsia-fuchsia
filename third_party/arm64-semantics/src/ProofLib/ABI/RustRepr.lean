/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic
public import ProofLib.Core.ObjUnit
public import ProofLib.Specs.Allocator
public import ProofLib.ABI.Sret
public import ProofLib.ABI.RodataReloc
public import ProofLib.Sep.Tactics
public import ProofLib.SymExec.Stepper
public meta import Lean
public meta import ProofLib.Core.ObjUnit
public meta import ProofLib.Sep.Tactics
public meta import ProofLib.SymExec.Stepper

/-!
# Rust ABI Layouts, Niche Representations, Drop Framing, & `.rodata` Jump Tables (`ProofLib.ABI.RustRepr`)

- **Layer / Role**: Untrusted Rust ABI & control-flow proof infrastructure (`ProofLib.ABI`, zero `Iris` imports).
- **Purpose**: Compositional separation-logic representations, niche discrimination lemmas,
  `sret`/`drop_in_place` contracts, and PC-relative `.rodata` jump-table dispatch automation for
  compiled AArch64 Rust binaries:
  1. **Slices (`&[u8]` / `&mut [u8]`)**: `RustSliceOwn` and 16-byte `[ptr, len]` `RustSliceAt` with
     persistence, empty/dangling (`1#64`), split, join, and subslice lemmas.
  2. **Owned `Vec<u8>` & `String` (`24`-byte `[cap, ptr, len]`)**: `RustVecBufOwn`, `RustVecOwn`,
     `RustVecAt`, `RustStringBufOwn`, `RustStringOwn`, and `RustStringAt`, enforcing `0 < ptr.toNat < 2 ^ 63`
     and `cap < 2 ^ 63` so signed pointer niche checks (`cmp ptr, #0; b.le`) and `usize::MAX`
     capacity niche checks (`cmn cap, #1; b.eq`) never misclassify live values.
  3. **Niche `Option<T>` (`NicheOptionOwn`, `NicheOptionPtrAt`, `NicheOptionVecPtrAt`, `NicheOptionVecCapMaxAt`)**:
     In-register and in-memory pointer-zero (`+8`) and capacity-`usize::MAX` (`+0`) niche layouts
     with unified niche-word extraction and branch discrimination lemmas.
  4. **Cascading Signed-Tag `Result<T, E>` (`NicheTagEntry`, `NicheResultAt`, `NicheResultReg`)**:
     Table-driven negative niche tags (`-1`, `-2`, `-3`, ...) at configurable offset `tagOff` or
     in `(x0, x1)` with `extract_tag_u64`, `is_ok_of_tag_not_in_errs`, and `is_err_of_tag_eq`.
  5. **`SretSlotOwn` & `drop_in_place` Framing (`dropInPlaceSpec`, `drop_noop_spec`, `drop_option_vec_spec`)**:
     Connects `AbiSpec.sretUninit` with post-drop `ptsToUninit` reclamation for caller stack freeing.
  6. **PC-Relative `.rodata` Jump Tables (`checkJumpTableTargets`, `step_br_table_in_ctx`, `case_br_table`, `sym_br_table`)**:
     Placement-independent `O(1)` `.rodata` jump-table target validator, `Instr.br` soundness rule,
     and bounded-index case-splitting / stepping tactics.
-/

set_option autoImplicit false

@[expose] public section

/-- Alias `readXReg` for `MachineRegs.readReg64` (`X0..X30`, `SP`, or `XZR`) used in `Instr.br` specs. -/
abbrev Carbon.MachineRegs.readXReg (rb : Carbon.MachineRegs) (rn : Arm64.Reg) : BitVec 64 :=
  rb.readReg64 rn

namespace Carbon.ABI.Rust

open Arm64
open Arm64.Obj
open Arm64.Process
open Carbon
open Carbon.ObjLink

private theorem pure_elim' {φ : Prop} {P : SepProp} (h : φ → (emp ⊢ P)) :
    (⌜φ⌝ : SepProp) ⊢ P :=
  pure_elim h

private theorem sepExists_elim_left {α : Sort _} {Φ : α → SepProp} {Q R : SepProp}
    (h : ∀ x, (Φ x ∗ Q) ⊢ R) :
    ((∃ₛ x, Φ x) ∗ Q) ⊢ R := by
  rw [sepExists_sepConj_left]
  exact sepExists_elim h

/-! ## 0. Canonical User-Pointer & Signed Niche Arithmetic Lemmas -/

/-- Canonical user virtual addresses (`≤ USER_VA_LIMIT = 2 ^ 48`) strictly precede `2 ^ 63`. -/
theorem user_va_lt_two_pow_63 {ptr : BitVec 64} {n : Nat}
    (hva : ptr.toNat + n ≤ USER_VA_LIMIT) :
    ptr.toNat < 2 ^ 63 := by
  have hlim : USER_VA_LIMIT < 2 ^ 63 := by decide
  omega

/-- Any buffer length or capacity fitting within `USER_VA_LIMIT` strictly precedes `2 ^ 63`. -/
theorem len_of_user_va_lt_two_pow_63 {ptr : BitVec 64} {n : Nat}
    (hva : ptr.toNat + n ≤ USER_VA_LIMIT) :
    n < 2 ^ 63 := by
  have hlim : USER_VA_LIMIT < 2 ^ 63 := by decide
  omega

theorem ptr_ne_zero_of_pos {ptr : BitVec 64} (hpos : 0 < ptr.toNat) : ptr ≠ 0#64 := by
  intro h0
  rw [h0] at hpos
  exact Nat.lt_irrefl 0 hpos

theorem ptr_pos_of_ne_zero {ptr : BitVec 64} (hne : ptr ≠ 0#64) : 0 < ptr.toNat := by
  by_cases h0 : ptr.toNat = 0
  · exfalso
    apply hne
    exact BitVec.eq_of_toNat_eq h0
  · omega

theorem ptr_msb_eq_false {ptr : BitVec 64} (hlt : ptr.toNat < 2 ^ 63) : ptr.msb = false := by
  rw [BitVec.msb_eq_decide]
  have hpow : (2 ^ (64 - 1) : Nat) = 2 ^ 63 := rfl
  rw [hpow, decide_eq_false_iff_not]
  omega

theorem ptr_getLsbD_63_eq_false {ptr : BitVec 64} (hlt : ptr.toNat < 2 ^ 63) :
    ptr.getLsbD 63 = false := by
  have h := ptr_msb_eq_false hlt
  rwa [BitVec.msb_eq_getLsbD_last] at h

theorem ptr_toInt_eq_toNat {ptr : BitVec 64} (hlt : ptr.toNat < 2 ^ 63) :
    ptr.toInt = (ptr.toNat : Int) :=
  BitVec.toInt_eq_toNat_of_msb (ptr_msb_eq_false hlt)

/-- **Critical signed niche invariant**: any non-null pointer with `ptr.toNat < 2 ^ 63` (including
    all canonical user pointers `≤ USER_VA_LIMIT` and dangling alignments such as `1#64`) is
    strictly positive as a signed 64-bit integer (`(0#64).slt ptr = true`), so `rustc`'s
    `cmp ptr, #0; b.le none_branch` never misclassifies a live pointer as `None`. -/
theorem ptr_sgt_zero {ptr : BitVec 64} (hpos : 0 < ptr.toNat) (hlt : ptr.toNat < 2 ^ 63) :
    (0#64).slt ptr = true := by
  rw [BitVec.slt_eq_decide, decide_eq_true_iff, ptr_toInt_eq_toNat hlt]
  have hz : (0#64).toInt = 0 := rfl
  rw [hz]
  omega

theorem ptr_sle_zero_eq_false {ptr : BitVec 64} (hpos : 0 < ptr.toNat) (hlt : ptr.toNat < 2 ^ 63) :
    ptr.sle 0#64 = false := by
  rw [BitVec.sle_eq_decide, decide_eq_false_iff_not, ptr_toInt_eq_toNat hlt]
  have hz : (0#64).toInt = 0 := rfl
  rw [hz]
  omega

theorem ptr_slt_zero_eq_false {ptr : BitVec 64} (hlt : ptr.toNat < 2 ^ 63) :
    ptr.slt 0#64 = false := by
  rw [BitVec.slt_zero_eq_msb]
  exact ptr_msb_eq_false hlt

theorem ptr_slt_one_eq_false {ptr : BitVec 64} (hpos : 0 < ptr.toNat) (hlt : ptr.toNat < 2 ^ 63) :
    ptr.slt 1#64 = false := by
  rw [BitVec.slt_eq_decide, decide_eq_false_iff_not, ptr_toInt_eq_toNat hlt]
  have h1 : (1#64).toInt = 1 := rfl
  rw [h1]
  omega

theorem ptr_sge_one {ptr : BitVec 64} (hpos : 0 < ptr.toNat) (hlt : ptr.toNat < 2 ^ 63) :
    (1#64).sle ptr = true := by
  rw [BitVec.sle_eq_decide, decide_eq_true_iff, ptr_toInt_eq_toNat hlt]
  have h1 : (1#64).toInt = 1 := rfl
  rw [h1]
  omega

/-- Any `Vec` / `String` capacity `< 2 ^ 63` (`isize::MAX + 1`) avoids `usize::MAX`
    (`0xffff_ffff_ffff_ffff#64`), enabling the `cap == usize::MAX` niche. -/
theorem cap_word_ne_usize_max {cap : Nat} (hcap : cap < 2 ^ 63) :
    BitVec.ofNat 64 cap ≠ 0xffff_ffff_ffff_ffff#64 := by
  intro heq
  have hto := congrArg BitVec.toNat heq
  have h64 : (2 ^ 63 : Nat) < 2 ^ 64 := by decide
  rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)] at hto
  have hmax : (0xffff_ffff_ffff_ffff#64).toNat = 2 ^ 64 - 1 := by decide
  rw [hmax] at hto
  omega

/-- Discharges `cmn xCap, #1; b.eq none_branch` (`(capWord + 1#64) == 0#64`) as `false` when `cap < 2 ^ 63`. -/
theorem cap_word_add_one_ne_zero {cap : Nat} (hcap : cap < 2 ^ 63) :
    ((BitVec.ofNat 64 cap + 1#64) == 0#64) = false := by
  rw [beq_eq_false_iff_ne]
  intro heq
  have hmax : BitVec.ofNat 64 cap = 0xffff_ffff_ffff_ffff#64 := by
    calc
      BitVec.ofNat 64 cap = (BitVec.ofNat 64 cap + 1#64) - 1#64 :=
        (BitVec.add_sub_cancel _ 1#64).symm
      _ = 0#64 - 1#64 := by rw [heq]
      _ = 0xffff_ffff_ffff_ffff#64 := rfl
  exact cap_word_ne_usize_max hcap hmax

theorem cap_word_beq_zero_iff {cap : Nat} (hcap : cap < 2 ^ 63) :
    (BitVec.ofNat 64 cap == 0#64) = decide (cap = 0) := by
  have h64 : (2 ^ 63 : Nat) < 2 ^ 64 := by decide
  apply Bool.eq_iff_iff.mpr
  simp only [beq_iff_eq, decide_eq_true_eq]
  constructor
  · intro h
    have hto := congrArg BitVec.toNat h
    rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)] at hto
    exact hto
  · intro h
    subst h
    rfl

/-! ## 1. `RustSliceOwn` & `RustSliceAt` (`&[u8]` / `&mut [u8]`) -/

/-- 16-byte little-endian layout `[ptr : u64, len : u64]` of a Rust slice fat pointer in memory. -/
def rustFatPtrBytes (ptr len : BitVec 64) : List (BitVec 8) :=
  Arm64.leBytes64 ptr ++ Arm64.leBytes64 len

@[simp]
theorem rustFatPtrBytes_length (ptr len : BitVec 64) :
    (rustFatPtrBytes ptr len).length = 16 := rfl

/-- In-register Rust byte-slice ownership (`&[u8]` for `dq = .discarded` / `.own q`,
    `&mut [u8]` for `dq = .full`) over fat-pointer pair `(ptr, len)`:
    `ptr` is non-null (`ptr ≠ 0#64`), `[ptr, ptr + bs.length)` fits in user VA
    (`ptr.toNat + bs.length ≤ USER_VA_LIMIT`), `bs.length = len.toNat`, and `ptsTo ptr dq bs`. -/
def RustSliceOwn (dq : Dfrac) (ptr len : BitVec 64) (bs : List (BitVec 8)) : SepProp :=
  ⌜ptr ≠ 0#64 ∧ ptr.toNat + bs.length ≤ USER_VA_LIMIT ∧ bs.length = len.toNat⌝ ∗
  ptsTo ptr dq bs

/-- In-memory 16-byte `[ptr, len]` Rust byte-slice fat-pointer slot at `slotAddr`. -/
def RustSliceAt (dq : Dfrac) (slotAddr : BitVec 64) (bs : List (BitVec 8))
    (slotDq : Dfrac := .full) : SepProp :=
  ∃ₛ ptr,
    ptsTo slotAddr slotDq (rustFatPtrBytes ptr (BitVec.ofNat 64 bs.length)) ∗
    RustSliceOwn dq ptr (BitVec.ofNat 64 bs.length) bs

instance instSepPersistentRustSliceOwnDiscarded (ptr len : BitVec 64) (bs : List (BitVec 8)) :
    SepPersistent (RustSliceOwn .discarded ptr len bs) := by
  unfold RustSliceOwn
  infer_instance

instance instSepPersistentRustSliceAtDiscarded (slotAddr : BitVec 64) (bs : List (BitVec 8)) :
    SepPersistent (RustSliceAt .discarded slotAddr bs .discarded) := by
  unfold RustSliceAt
  infer_instance

/-- `SepNoStop` instance for `RustSliceOwn`. -/
instance instSepNoStopRustSliceOwn (dq : Dfrac) (ptr len : BitVec 64) (bs : List (BitVec 8)) :
    SepNoStop (RustSliceOwn dq ptr len bs) := by
  unfold RustSliceOwn
  infer_instance

/-- `SepNoStop` instance for `RustSliceAt`. -/
instance instSepNoStopRustSliceAt (dq : Dfrac) (slotAddr : BitVec 64) (bs : List (BitVec 8))
    (slotDq : Dfrac) :
    SepNoStop (RustSliceAt dq slotAddr bs slotDq) := by
  unfold RustSliceAt
  infer_instance

theorem RustSliceOwn.pure_facts {dq : Dfrac} {ptr len : BitVec 64} {bs : List (BitVec 8)} :
    RustSliceOwn dq ptr len bs ⊢
      ⌜ptr ≠ 0#64 ∧ 0 < ptr.toNat ∧ ptr.toNat + bs.length ≤ USER_VA_LIMIT ∧
        ptr.toNat < 2 ^ 63 ∧ bs.length = len.toNat ∧
        (0#64).slt ptr = true ∧ ptr.sle 0#64 = false⌝ := by
  unfold RustSliceOwn
  apply pure_sepConj_elim_left
  rintro ⟨hne, hva, hlen⟩
  have hpos := ptr_pos_of_ne_zero hne
  have hlt := user_va_lt_two_pow_63 hva
  exact Entails.trans (Entails.of_eq (by simp [emp_sepConj] : ptsTo ptr dq bs = (emp ∗ ptsTo ptr dq bs)))
    (Entails.trans (sepConj_elim_left _ _)
      (pure_intro ⟨hne, hpos, hva, hlt, hlen, ptr_sgt_zero hpos hlt, ptr_sle_zero_eq_false hpos hlt⟩))

/-- Empty slice at any canonical non-null pointer (`e.g. ptr = 1#64` for `&[][..]`). -/
theorem RustSliceOwn.empty_intro {ptr : BitVec 64} (dq : Dfrac)
    (hne : ptr ≠ 0#64) (hva : ptr.toNat ≤ USER_VA_LIMIT) :
    emp ⊢ RustSliceOwn dq ptr 0#64 [] := by
  unfold RustSliceOwn
  rw [ptsTo_nil]
  exact pure_sepConj_intro_left ⟨hne, by simpa using hva, rfl⟩ Entails.rfl

@[simp]
theorem RustSliceOwn.dangling_one_eq (dq : Dfrac) :
    RustSliceOwn dq 1#64 0#64 [] = emp := by
  unfold RustSliceOwn
  have htrue : (1#64 ≠ 0#64 ∧ (1#64).toNat + ([] : List (BitVec 8)).length ≤ USER_VA_LIMIT ∧
      ([] : List (BitVec 8)).length = (0#64).toNat) := by
    refine ⟨by decide, ?_, rfl⟩
    decide
  rw [ptsTo_nil, eq_true htrue, pure_true, emp_sepConj]

/-- Split `RustSliceOwn` at byte index `k ≤ bs.length` (`split_at` / subslice prefix + suffix). -/
theorem RustSliceOwn.split {dq : Dfrac} {ptr len : BitVec 64} {bs : List (BitVec 8)}
    (k : Nat) (hk : k ≤ bs.length) :
    RustSliceOwn dq ptr len bs ⊢
      (RustSliceOwn dq ptr (BitVec.ofNat 64 k) (bs.take k) ∗
        RustSliceOwn dq (ptr + BitVec.ofNat 64 k) (BitVec.ofNat 64 (bs.length - k)) (bs.drop k)) := by
  unfold RustSliceOwn
  apply pure_sepConj_elim_left
  rintro ⟨hne, hva, _hlen⟩
  have hpos := ptr_pos_of_ne_zero hne
  have hlim64 : USER_VA_LIMIT < 2 ^ 64 := by decide
  have hlen_take : (bs.take k).length = k := List.length_take_of_le hk
  have hlen_drop : (bs.drop k).length = bs.length - k := List.length_drop
  have hsum64 : (bs.take k).length + (bs.drop k).length ≤ 2 ^ 64 := by omega
  have hbs_eq : bs = bs.take k ++ bs.drop k := (List.take_append_drop k bs).symm
  conv => lhs; rw [hbs_eq, ptsTo_append hsum64, hlen_take]
  have hptr2_toNat : (ptr + BitVec.ofNat 64 k).toNat = ptr.toNat + k := by
    rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega),
        Nat.mod_eq_of_lt (by omega)]
  have hne2 : ptr + BitVec.ofNat 64 k ≠ 0#64 :=
    ptr_ne_zero_of_pos (by omega)
  have hp1 : ptr ≠ 0#64 ∧ ptr.toNat + (bs.take k).length ≤ USER_VA_LIMIT ∧
      (bs.take k).length = (BitVec.ofNat 64 k).toNat := by
    rw [hlen_take, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    exact ⟨hne, by omega, rfl⟩
  have hp2 : ptr + BitVec.ofNat 64 k ≠ 0#64 ∧
      (ptr + BitVec.ofNat 64 k).toNat + (bs.drop k).length ≤ USER_VA_LIMIT ∧
      (bs.drop k).length = (BitVec.ofNat 64 (bs.length - k)).toNat := by
    rw [hptr2_toNat, hlen_drop, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    exact ⟨hne2, by omega, rfl⟩
  exact sepConj_mono
    (pure_sepConj_intro_left hp1 Entails.rfl)
    (pure_sepConj_intro_left hp2 Entails.rfl)

/-- Join two adjacent `RustSliceOwn` halves back into a single contiguous slice. -/
theorem RustSliceOwn.join {dq : Dfrac} {ptr len1 len2 : BitVec 64} {bs1 bs2 : List (BitVec 8)} :
    (RustSliceOwn dq ptr len1 bs1 ∗ RustSliceOwn dq (ptr + len1) len2 bs2) ⊢
      RustSliceOwn dq ptr (len1 + len2) (bs1 ++ bs2) := by
  unfold RustSliceOwn
  rw [sepConj_assoc]
  apply pure_sepConj_elim_left
  rintro ⟨hne1, hva1, hlen1⟩
  rw [sepConj_left_comm]
  apply pure_sepConj_elim_left
  rintro ⟨_hne2, hva2, hlen2⟩
  have hlim64 : USER_VA_LIMIT < 2 ^ 64 := by decide
  have hlen1_eq : BitVec.ofNat 64 bs1.length = len1 := by
    rw [hlen1, BitVec.ofNat_toNat, BitVec.setWidth_eq]
  have hptr2_toNat : (ptr + len1).toNat = ptr.toNat + len1.toNat := by
    rw [BitVec.toNat_add, Nat.mod_eq_of_lt (by omega)]
  have hsum_va : ptr.toNat + (bs1 ++ bs2).length ≤ USER_VA_LIMIT := by
    rw [List.length_append]
    omega
  have hlen_sum : (bs1 ++ bs2).length = (len1 + len2).toNat := by
    rw [List.length_append, BitVec.toNat_add, Nat.mod_eq_of_lt (by omega)]
    omega
  have hpts : ptsTo ptr dq bs1 ∗ ptsTo (ptr + len1) dq bs2 = ptsTo ptr dq (bs1 ++ bs2) := by
    rw [← hlen1_eq, ← ptsTo_append (by rw [List.length_append] at hsum_va; omega)]
  rw [hpts]
  exact pure_sepConj_intro_left ⟨hne1, hsum_va, hlen_sum⟩ Entails.rfl

/-- Extract an arbitrary read-only subslice `&bs[off .. off + subLen]` from a `.discarded` `RustSliceOwn`. -/
theorem RustSliceOwn.subslice_discarded {ptr len : BitVec 64} {bs : List (BitVec 8)}
    (off subLen : Nat) (hsub : off + subLen ≤ bs.length) :
    RustSliceOwn .discarded ptr len bs ⊢
      RustSliceOwn .discarded (ptr + BitVec.ofNat 64 off) (BitVec.ofNat 64 subLen)
        ((bs.drop off).take subLen) := by
  refine Entails.trans (RustSliceOwn.split off (by omega)) ?_
  refine Entails.trans (sepConj_elim_right _ _) ?_
  refine Entails.trans (RustSliceOwn.split subLen (by rw [List.length_drop]; omega)) ?_
  exact sepConj_elim_left _ _

theorem RustSliceAt.intro {dq slotDq : Dfrac} {slotAddr ptr : BitVec 64} {bs : List (BitVec 8)} :
    (ptsTo slotAddr slotDq (rustFatPtrBytes ptr (BitVec.ofNat 64 bs.length)) ∗
      RustSliceOwn dq ptr (BitVec.ofNat 64 bs.length) bs) ⊢
      RustSliceAt dq slotAddr bs slotDq :=
  sepExists_intro
    (fun p => ptsTo slotAddr slotDq (rustFatPtrBytes p (BitVec.ofNat 64 bs.length)) ∗
      RustSliceOwn dq p (BitVec.ofNat 64 bs.length) bs)
    ptr

theorem RustSliceAt.elim {dq slotDq : Dfrac} {slotAddr : BitVec 64} {bs : List (BitVec 8)}
    {Q : SepProp}
    (h : ∀ ptr,
      (ptsTo slotAddr slotDq (rustFatPtrBytes ptr (BitVec.ofNat 64 bs.length)) ∗
        RustSliceOwn dq ptr (BitVec.ofNat 64 bs.length) bs) ⊢ Q) :
    RustSliceAt dq slotAddr bs slotDq ⊢ Q :=
  sepExists_elim h

/-! ## 2. `RustVecOwn` & `RustStringOwn` (`24`-Byte `[cap, ptr, len]` Layout) -/

/-- 24-byte Rust 1.98.1 `Vec<u8>` / `String` struct byte representation `[cap : u64, ptr : u64, len : u64]`. -/
def rustVecBytes (cap : Nat) (ptr : BitVec 64) (len : Nat) : List (BitVec 8) :=
  Arm64.leBytes64 (BitVec.ofNat 64 cap) ++ Arm64.leBytes64 ptr ++
    Arm64.leBytes64 (BitVec.ofNat 64 len)

@[simp]
theorem rustVecBytes_length (cap : Nat) (ptr : BitVec 64) (len : Nat) :
    (rustVecBytes cap ptr len).length = 24 := rfl

/-- Heap-buffer ownership for a Rust `Vec<u8>` with capacity `cap`, pointer `ptr`, and logical
    bytes `bs`, parameterized over allocator deallocation token `block : BitVec 64 → Nat → SepProp`:
    - `cap = 0`: `bs = []`, `ptr ≠ 0#64`, and `ptr.toNat < 2 ^ 63` (zero heap ownership, e.g. `ptr = 1#64`),
    - `0 < cap`: `bs.length ≤ cap`, `0 < ptr.toNat`, `ptr.toNat + cap ≤ USER_VA_LIMIT`,
      `ptr.toNat < 2 ^ 63`, `cap < 2 ^ 63`, initialized prefix `ptsTo ptr .full bs`, uninitialized
      tail `ptsToUninit (ptr + bs.length) (cap - bs.length)`, and allocator token `block ptr cap`. -/
def RustVecBufOwn (block : BitVec 64 → Nat → SepProp) (cap : Nat) (ptr : BitVec 64)
    (bs : List (BitVec 8)) : SepProp :=
  if cap = 0 then
    ⌜bs = [] ∧ ptr ≠ 0#64 ∧ ptr.toNat < 2 ^ 63⌝
  else
    ⌜bs.length ≤ cap ∧ 0 < ptr.toNat ∧ ptr.toNat + cap ≤ USER_VA_LIMIT ∧
      ptr.toNat < 2 ^ 63 ∧ cap < 2 ^ 63⌝ ∗
    ptsTo ptr .full bs ∗
    ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗
    block ptr cap

/-- Register-level `Vec<u8>` ownership `(capWord, ptr, lenWord)`. -/
def RustVecOwn (block : BitVec 64 → Nat → SepProp)
    (capWord ptr lenWord : BitVec 64) (bs : List (BitVec 8)) (cap : Nat) : SepProp :=
  ⌜capWord = BitVec.ofNat 64 cap ∧ lenWord = BitVec.ofNat 64 bs.length⌝ ∗
  RustVecBufOwn block cap ptr bs

/-- In-memory `24`-byte `[cap, ptr, len]` `Vec<u8>` at `slotAddr` with exposed `ptr`. -/
def RustVecAtPtr (block : BitVec 64 → Nat → SepProp) (slotAddr : BitVec 64)
    (cap : Nat) (ptr : BitVec 64) (bs : List (BitVec 8)) : SepProp :=
  ptsTo slotAddr .full (rustVecBytes cap ptr bs.length) ∗
  RustVecBufOwn block cap ptr bs

/-- In-memory `24`-byte `[cap, ptr, len]` `Vec<u8>` at `slotAddr`. -/
def RustVecAt (block : BitVec 64 → Nat → SepProp) (slotAddr : BitVec 64)
    (bs : List (BitVec 8)) (cap : Nat) : SepProp :=
  ∃ₛ ptr, RustVecAtPtr block slotAddr cap ptr bs

/-- Existential-capacity `Vec<u8>` at `slotAddr` when callers only track the logical byte list `bs`. -/
def RustVecAnyCapAt (block : BitVec 64 → Nat → SepProp) (slotAddr : BitVec 64)
    (bs : List (BitVec 8)) : SepProp :=
  ∃ₛ cap, RustVecAt block slotAddr bs cap

@[simp]
theorem RustVecBufOwn.zero_eq (block : BitVec 64 → Nat → SepProp)
    (ptr : BitVec 64) (bs : List (BitVec 8)) :
    RustVecBufOwn block 0 ptr bs = ⌜bs = [] ∧ ptr ≠ 0#64 ∧ ptr.toNat < 2 ^ 63⌝ := rfl

theorem RustVecBufOwn.pos_eq {block : BitVec 64 → Nat → SepProp}
    {cap : Nat} (hpos : 0 < cap) (ptr : BitVec 64) (bs : List (BitVec 8)) :
    RustVecBufOwn block cap ptr bs =
      (⌜bs.length ≤ cap ∧ 0 < ptr.toNat ∧ ptr.toNat + cap ≤ USER_VA_LIMIT ∧
        ptr.toNat < 2 ^ 63 ∧ cap < 2 ^ 63⌝ ∗
      ptsTo ptr .full bs ∗
      ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗
      block ptr cap) := by
  unfold RustVecBufOwn
  have hne : cap ≠ 0 := by omega
  simp [hne]

/-- `Vec::new()` empty dangling buffer (`cap = 0`, `ptr = 1#64`, `bs = []`). -/
theorem RustVecBufOwn.new_dangling (block : BitVec 64 → Nat → SepProp) :
    emp ⊢ RustVecBufOwn block 0 1#64 [] := by
  rw [RustVecBufOwn.zero_eq]
  exact pure_intro ⟨rfl, by decide, by decide⟩

/-- Construct `RustVecBufOwn` for a freshly allocated buffer (`0 < cap`, `bs = []`) from
    `ptsToUninit ptr cap ∗ block ptr cap`, automatically deriving `ptr.toNat < 2 ^ 63` and `cap < 2 ^ 63`
    from `ptr.toNat + cap ≤ USER_VA_LIMIT`. -/
theorem RustVecBufOwn.of_alloc (block : BitVec 64 → Nat → SepProp)
    {cap : Nat} {ptr : BitVec 64}
    (hcap : 0 < cap) (hne : ptr ≠ 0#64) (hva : ptr.toNat + cap ≤ USER_VA_LIMIT) :
    (ptsToUninit ptr cap ∗ block ptr cap) ⊢ RustVecBufOwn block cap ptr [] := by
  rw [RustVecBufOwn.pos_eq hcap]
  simp only [List.length_nil, BitVec.add_zero, Nat.sub_zero, ptsTo_nil, emp_sepConj]
  exact pure_sepConj_intro_left
    ⟨by omega, ptr_pos_of_ne_zero hne, hva,
      user_va_lt_two_pow_63 hva, len_of_user_va_lt_two_pow_63 hva⟩
    Entails.rfl

/-- Extract all signed pointer and capacity niche invariants directly from `RustVecBufOwn`,
    regardless of whether `cap = 0` or `0 < cap`. -/
theorem RustVecBufOwn.pure_facts {block : BitVec 64 → Nat → SepProp}
    {cap : Nat} {ptr : BitVec 64} {bs : List (BitVec 8)} :
    RustVecBufOwn block cap ptr bs ⊢
      ⌜bs.length ≤ cap ∧ ptr ≠ 0#64 ∧ 0 < ptr.toNat ∧ ptr.toNat < 2 ^ 63 ∧
        cap < 2 ^ 63 ∧ (0#64).slt ptr = true ∧ ptr.sle 0#64 = false ∧
        ptr.slt 1#64 = false ∧ BitVec.ofNat 64 cap ≠ 0xffff_ffff_ffff_ffff#64⌝ := by
  by_cases h0 : cap = 0
  · subst h0
    rw [RustVecBufOwn.zero_eq]
    apply pure_elim'
    rintro ⟨rfl, hne, hlt⟩
    have hpos := ptr_pos_of_ne_zero hne
    have hc63 : (0 : Nat) < 2 ^ 63 := by decide
    exact pure_intro ⟨Nat.le_refl 0, hne, hpos, hlt, hc63,
      ptr_sgt_zero hpos hlt, ptr_sle_zero_eq_false hpos hlt,
      ptr_slt_one_eq_false hpos hlt, cap_word_ne_usize_max hc63⟩
  · have hcap : 0 < cap := by omega
    rw [RustVecBufOwn.pos_eq hcap]
    apply pure_sepConj_elim_left
    rintro ⟨hle, hpos, _hva, hlt, hc63⟩
    have hne := ptr_ne_zero_of_pos hpos
    refine Entails.trans (Entails.of_eq (emp_sepConj _).symm) ?_
    exact Entails.trans (sepConj_elim_left _ _)
      (pure_intro ⟨hle, hne, hpos, hlt, hc63,
        ptr_sgt_zero hpos hlt, ptr_sle_zero_eq_false hpos hlt,
        ptr_slt_one_eq_false hpos hlt, cap_word_ne_usize_max hc63⟩)

/-- Reclaim a live `RustVecBufOwn` with `0 < cap` back into `ptsToUninit ptr cap ∗ block ptr cap`
    via basic update `|==>` prior to calling `__rust_dealloc` / `free`. -/
theorem RustVecBufOwn.reclaim_uninit {block : BitVec 64 → Nat → SepProp}
    {cap : Nat} {ptr : BitVec 64} {bs : List (BitVec 8)} (hcap : 0 < cap) :
    RustVecBufOwn block cap ptr bs ⊢
      |==> (⌜ptr ≠ 0#64 ∧ 0 < ptr.toNat ∧ ptr.toNat < 2 ^ 63 ∧ cap < 2 ^ 63⌝ ∗
        ptsToUninit ptr cap ∗ block ptr cap) := by
  rw [RustVecBufOwn.pos_eq hcap]
  apply pure_sepConj_elim_left
  rintro ⟨hle, hpos, _hva, hlt, hc63⟩
  have hc64 : cap ≤ 2 ^ 64 := by
    have h63 : (2 ^ 63 : Nat) ≤ 2 ^ 64 := by decide
    omega
  have h1 :
      (ptsTo ptr .full bs ∗
        (ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗ block ptr cap)) ⊢
      |==> (ptsToUninit ptr bs.length ∗
        (ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗ block ptr cap)) :=
    Entails.trans
      (sepConj_mono_left _ (ptsTo_uninit_of_full ptr bs))
      (bupd_frame_r (ptsToUninit ptr bs.length) _)
  refine Entails.trans h1 (bupd_mono ?_)
  rw [← sepConj_assoc]
  have hadd_le : bs.length + (cap - bs.length) ≤ 2 ^ 64 := by omega
  rw [← ptsToUninit_add hadd_le]
  have heq : bs.length + (cap - bs.length) = cap := by omega
  rw [heq]
  exact pure_sepConj_intro_left ⟨ptr_ne_zero_of_pos hpos, hpos, hlt, hc63⟩ Entails.rfl

/-- Borrow `&mut [u8]` (`RustSliceOwn .full`) from `RustVecBufOwn` with a magic wand restoring
    `RustVecBufOwn` after in-place mutation of `bs'` (`bs'.length = bs.length`). -/
theorem RustVecBufOwn.borrow_slice_mut {block : BitVec 64 → Nat → SepProp}
    {cap : Nat} {ptr : BitVec 64} {bs : List (BitVec 8)}
    (hva0 : cap = 0 → ptr.toNat ≤ USER_VA_LIMIT) :
    RustVecBufOwn block cap ptr bs ⊢
      (RustSliceOwn .full ptr (BitVec.ofNat 64 bs.length) bs ∗
        ∀ₛ bs',
          (⌜bs'.length = bs.length⌝ ∗ RustSliceOwn .full ptr (BitVec.ofNat 64 bs.length) bs') -∗
            RustVecBufOwn block cap ptr bs') := by
  by_cases h0 : cap = 0
  · subst h0
    rw [RustVecBufOwn.zero_eq]
    apply pure_elim'
    rintro ⟨rfl, hne, hlt⟩
    have hsl : emp ⊢ RustSliceOwn .full ptr 0#64 [] :=
      RustSliceOwn.empty_intro .full hne (hva0 rfl)
    refine Entails.trans (Entails.of_eq (sepConj_emp emp).symm) (sepConj_mono hsl ?_)
    apply sepForall_intro
    intro bs'
    apply sepImp_intro
    rw [emp_sepConj]
    apply pure_sepConj_elim_left
    intro hlen'
    have hbs' : bs' = [] := List.eq_nil_of_length_eq_zero hlen'
    subst hbs'
    unfold RustSliceOwn
    rw [ptsTo_nil, sepConj_emp]
    apply pure_elim'
    intro _
    exact pure_intro ⟨rfl, hne, hlt⟩
  · have hcap : 0 < cap := by omega
    rw [RustVecBufOwn.pos_eq hcap]
    apply pure_sepConj_elim_left
    rintro ⟨hle, hpos, hva, hlt, hc63⟩
    have hlim64 : USER_VA_LIMIT < 2 ^ 64 := by decide
    have hlen_mod : bs.length = (BitVec.ofNat 64 bs.length).toNat := by
      rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hne := ptr_ne_zero_of_pos hpos
    unfold RustSliceOwn
    refine sepConj_mono
      (pure_sepConj_intro_left ⟨hne, by omega, hlen_mod⟩ Entails.rfl)
      ?_
    apply sepForall_intro
    intro bs'
    apply sepImp_intro
    rw [RustVecBufOwn.pos_eq hcap]
    rw [sepConj_left_comm (ptsToUninit _ _ ∗ block ptr cap)]
    apply pure_sepConj_elim_left
    intro hlen_eq
    rw [sepConj_left_comm (ptsToUninit _ _ ∗ block ptr cap)]
    apply pure_sepConj_elim_left
    intro _hsl_pure
    rw [hlen_eq]
    have hperm :
        ((ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗ block ptr cap) ∗
          ptsTo ptr .full bs') =
        (ptsTo ptr .full bs' ∗
          ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗
          block ptr cap) := by ac_rfl
    rw [hperm]
    exact pure_sepConj_intro_left ⟨by omega, hpos, hva, hlt, hc63⟩ Entails.rfl

/-- UTF-8 validity of a raw `List (BitVec 8)` byte list via Lean's `ByteArray.IsValidUTF8`. -/
def IsValidUtf8Bytes (bs : List (BitVec 8)) : Prop :=
  (ByteArray.mk (bs.map UInt8.ofBitVec).toArray).IsValidUTF8

/-- UTF-8 byte list of a Lean `String`. -/
def stringUtf8Bytes (s : String) : List (BitVec 8) :=
  s.toByteArray.data.toList.map UInt8.toBitVec

theorem isValidUtf8Bytes_nil : IsValidUtf8Bytes [] :=
  ByteArray.isValidUTF8_empty

theorem isValidUtf8Bytes_stringUtf8Bytes (s : String) :
    IsValidUtf8Bytes (stringUtf8Bytes s) := by
  unfold IsValidUtf8Bytes stringUtf8Bytes
  have hmap : (s.toByteArray.data.toList.map UInt8.toBitVec).map UInt8.ofBitVec = s.toByteArray.data.toList := by
    rw [List.map_map]
    have hid : (UInt8.ofBitVec ∘ UInt8.toBitVec) = id := by
      funext b; cases b; rfl
    rw [hid, List.map_id]
  rw [hmap, Array.toArray_toList]
  have hba : ByteArray.mk s.toByteArray.data = s.toByteArray := by
    cases s.toByteArray
    rfl
  rw [hba]
  exact s.isValidUTF8

/-- Generic byte-invariant refinement of `RustVecBufOwn` (e.g. UTF-8, ASCII, fixed header). -/
def RustRefinedVecBufOwn (inv : List (BitVec 8) → Prop)
    (block : BitVec 64 → Nat → SepProp) (cap : Nat) (ptr : BitVec 64)
    (bs : List (BitVec 8)) : SepProp :=
  ⌜inv bs⌝ ∗ RustVecBufOwn block cap ptr bs

/-- Generic byte-invariant refinement of `RustVecAt`. -/
def RustRefinedVecAt (inv : List (BitVec 8) → Prop)
    (block : BitVec 64 → Nat → SepProp) (slotAddr : BitVec 64)
    (bs : List (BitVec 8)) (cap : Nat) : SepProp :=
  ⌜inv bs⌝ ∗ RustVecAt block slotAddr bs cap

/-- Heap-buffer ownership for a Rust `String` (`Vec<u8>` + `IsValidUtf8Bytes bs`). -/
def RustStringBufOwn (block : BitVec 64 → Nat → SepProp) (cap : Nat) (ptr : BitVec 64)
    (bs : List (BitVec 8)) : SepProp :=
  RustRefinedVecBufOwn IsValidUtf8Bytes block cap ptr bs

/-- Register-level `String` ownership `(capWord, ptr, lenWord)`. -/
def RustStringOwn (block : BitVec 64 → Nat → SepProp)
    (capWord ptr lenWord : BitVec 64) (bs : List (BitVec 8)) (cap : Nat) : SepProp :=
  ⌜IsValidUtf8Bytes bs⌝ ∗ RustVecOwn block capWord ptr lenWord bs cap

/-- In-memory `24`-byte `[cap, ptr, len]` `String` at `slotAddr`. -/
def RustStringAt (block : BitVec 64 → Nat → SepProp) (slotAddr : BitVec 64)
    (bs : List (BitVec 8)) (cap : Nat) : SepProp :=
  RustRefinedVecAt IsValidUtf8Bytes block slotAddr bs cap

theorem RustStringBufOwn.to_vec {block : BitVec 64 → Nat → SepProp}
    {cap : Nat} {ptr : BitVec 64} {bs : List (BitVec 8)} :
    RustStringBufOwn block cap ptr bs ⊢ RustVecBufOwn block cap ptr bs :=
  pure_sepConj_elim_left fun _ => Entails.rfl

theorem RustStringAt.to_vec {block : BitVec 64 → Nat → SepProp}
    {slotAddr : BitVec 64} {bs : List (BitVec 8)} {cap : Nat} :
    RustStringAt block slotAddr bs cap ⊢ RustVecAt block slotAddr bs cap :=
  pure_sepConj_elim_left fun _ => Entails.rfl

theorem RustStringBufOwn.new_dangling (block : BitVec 64 → Nat → SepProp) :
    emp ⊢ RustStringBufOwn block 0 1#64 [] :=
  pure_sepConj_intro_left isValidUtf8Bytes_nil (RustVecBufOwn.new_dangling block)

/-! ## 3. `NicheOptionOwn`, `NicheOptionPtrAt`, `NicheOptionVecPtrAt`, & `NicheOptionVecCapMaxAt` -/

/-- `totalSize`-byte slot holding a 64-bit `noneTag` discriminant at `slotAddr + nicheOff` and
    uninitialized padding on `[0, nicheOff)` and `[nicheOff + 8, totalSize)`. -/
def NicheNoneSlotAt (totalSize nicheOff : Nat) (noneTag : BitVec 64)
    (slotAddr : BitVec 64) : SepProp :=
  ⌜nicheOff + 8 ≤ totalSize⌝ ∗
  ptsToUninit slotAddr nicheOff ∗
  ptsTo (slotAddr + BitVec.ofNat 64 nicheOff) .full (Arm64.leBytes64 noneTag) ∗
  ptsToUninit (slotAddr + BitVec.ofNat 64 (nicheOff + 8)) (totalSize - (nicheOff + 8))

/-- Reclaim a `NicheNoneSlotAt` back into a contiguous `ptsToUninit slotAddr totalSize`. -/
theorem NicheNoneSlotAt.reclaim_uninit {totalSize nicheOff : Nat} {noneTag : BitVec 64}
    {slotAddr : BitVec 64} (htotal : totalSize ≤ 2 ^ 64) :
    NicheNoneSlotAt totalSize nicheOff noneTag slotAddr ⊢
      |==> ptsToUninit slotAddr totalSize := by
  unfold NicheNoneSlotAt
  apply pure_sepConj_elim_left
  intro hbnd
  have h1 :
      (ptsTo (slotAddr + BitVec.ofNat 64 nicheOff) .full (Arm64.leBytes64 noneTag) ∗
        ptsToUninit (slotAddr + BitVec.ofNat 64 (nicheOff + 8)) (totalSize - (nicheOff + 8))) ⊢
      |==> (ptsToUninit (slotAddr + BitVec.ofNat 64 nicheOff) 8 ∗
        ptsToUninit (slotAddr + BitVec.ofNat 64 (nicheOff + 8)) (totalSize - (nicheOff + 8))) :=
    Entails.trans
      (sepConj_mono_left _ (ptsTo_uninit_of_full _ (Arm64.leBytes64 noneTag)))
      (bupd_frame_r _ _)
  have h2 :
      (ptsToUninit slotAddr nicheOff ∗
        (ptsTo (slotAddr + BitVec.ofNat 64 nicheOff) .full (Arm64.leBytes64 noneTag) ∗
          ptsToUninit (slotAddr + BitVec.ofNat 64 (nicheOff + 8)) (totalSize - (nicheOff + 8)))) ⊢
      |==> (ptsToUninit slotAddr nicheOff ∗
        ptsToUninit (slotAddr + BitVec.ofNat 64 nicheOff) 8 ∗
        ptsToUninit (slotAddr + BitVec.ofNat 64 (nicheOff + 8)) (totalSize - (nicheOff + 8))) :=
    Entails.trans (sepConj_mono_right _ h1) (bupd_frame_l _ _)
  refine Entails.trans h2 (bupd_mono ?_)
  rw [← sepConj_assoc, ← ptsToUninit_add (by omega : nicheOff + 8 ≤ 2 ^ 64),
      ← ptsToUninit_add (by omega : (nicheOff + 8) + (totalSize - (nicheOff + 8)) ≤ 2 ^ 64)]
  have heq : (nicheOff + 8) + (totalSize - (nicheOff + 8)) = totalSize := by omega
  rw [heq]
  exact Entails.rfl

/-- In-register single-word `Option<T>` using `0#64` for `None` and `0 < regVal.toNat < 2 ^ 63`
    for `Some x` (supporting both unsigned `cbz` and signed `cmp regVal, #0; b.le` niche checks). -/
def NicheOptionOwn {α : Type} (regVal : BitVec 64)
    (someRep : BitVec 64 → α → SepProp) : Option α → SepProp
  | none => ⌜regVal = 0#64⌝
  | some x => ⌜0 < regVal.toNat ∧ regVal.toNat < 2 ^ 63⌝ ∗ someRep regVal x

theorem NicheOptionOwn.is_none_of_sle_zero {α : Type} {regVal : BitVec 64}
    {someRep : BitVec 64 → α → SepProp} {opt : Option α}
    (hsle : regVal.sle 0#64 = true) :
    NicheOptionOwn regVal someRep opt ⊢ ⌜opt = none ∧ regVal = 0#64⌝ := by
  cases opt with
  | none =>
    unfold NicheOptionOwn
    apply pure_elim'
    intro h0
    exact pure_intro ⟨rfl, h0⟩
  | some x =>
    unfold NicheOptionOwn
    apply pure_sepConj_elim_left
    rintro ⟨hpos, hlt⟩
    have hf := ptr_sle_zero_eq_false hpos hlt
    rw [hf] at hsle
    cases hsle

theorem NicheOptionOwn.is_some_of_sgt_zero {α : Type} {regVal : BitVec 64}
    {someRep : BitVec 64 → α → SepProp} {opt : Option α}
    (hsgt : (0#64).slt regVal = true) :
    NicheOptionOwn regVal someRep opt ⊢ ∃ₛ x, ⌜opt = some x⌝ ∗ someRep regVal x := by
  cases opt with
  | none =>
    unfold NicheOptionOwn
    apply pure_elim'
    intro h0
    rw [h0] at hsgt
    cases hsgt
  | some x =>
    unfold NicheOptionOwn
    apply pure_sepConj_elim_left
    intro _
    exact Entails.trans
      (pure_sepConj_intro_left rfl Entails.rfl)
      (sepExists_intro (fun y => ⌜some x = some y⌝ ∗ someRep regVal y) x)

/-- Generic in-memory 64-bit niche `Option<T>` at `slotAddr` with `noneTag` at `slotAddr + nicheOff`. -/
def NicheOptionTagAt {α : Type} (totalSize nicheOff : Nat) (noneTag : BitVec 64)
    (someRep : BitVec 64 → α → SepProp)
    (slotAddr : BitVec 64) : Option α → SepProp
  | none => NicheNoneSlotAt totalSize nicheOff noneTag slotAddr
  | some x => someRep slotAddr x

/-- In-memory `Option<T>` using non-null pointer niche (`0#64` for `None` at `slotAddr + nicheOff`). -/
def NicheOptionPtrAt {α : Type} (totalSize nicheOff : Nat)
    (someRep : BitVec 64 → α → SepProp)
    (slotAddr : BitVec 64) (opt : Option α) : SepProp :=
  NicheOptionTagAt totalSize nicheOff 0#64 someRep slotAddr opt

@[simp]
theorem NicheOptionPtrAt_none {α : Type} (totalSize nicheOff : Nat)
    (someRep : BitVec 64 → α → SepProp) (slotAddr : BitVec 64) :
    NicheOptionPtrAt totalSize nicheOff someRep slotAddr none =
      NicheNoneSlotAt totalSize nicheOff 0#64 slotAddr := rfl

@[simp]
theorem NicheOptionPtrAt_some {α : Type} (totalSize nicheOff : Nat)
    (someRep : BitVec 64 → α → SepProp) (slotAddr : BitVec 64) (x : α) :
    NicheOptionPtrAt totalSize nicheOff someRep slotAddr (some x) =
      someRep slotAddr x := rfl

/-- Split `ptsTo slotAddr .full (rustVecBytes cap ptr len)` into its three 8-byte fields
    `[cap @ +0, ptr @ +8, len @ +16]`. -/
theorem ptsTo_rustVecBytes_split (slotAddr : BitVec 64) (cap : Nat) (ptr : BitVec 64) (len : Nat) :
    ptsTo slotAddr .full (rustVecBytes cap ptr len) =
      (ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
        ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
        ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 len))) := by
  unfold rustVecBytes
  have h1 : (Arm64.leBytes64 (BitVec.ofNat 64 cap) ++ Arm64.leBytes64 ptr).length +
      (Arm64.leBytes64 (BitVec.ofNat 64 len)).length ≤ 2 ^ 64 := by
    simp only [List.length_append, length_leBytes64]; decide
  have h2 : (Arm64.leBytes64 (BitVec.ofNat 64 cap)).length +
      (Arm64.leBytes64 ptr).length ≤ 2 ^ 64 := by
    simp only [length_leBytes64]; decide
  rw [ptsTo_append h1, ptsTo_append h2]
  change (ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
      ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr)) ∗
      ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 len)) = _
  rw [sepConj_assoc]

/-- Reclaim a `24`-byte `RustVecAtPtr` struct slot (after its heap buffer has been freed or when
    `cap = 0`) into `ptsToUninit slotAddr 24`. -/
theorem rustVecSlot_reclaim_uninit (slotAddr : BitVec 64) (cap : Nat) (ptr : BitVec 64) (len : Nat) :
    ptsTo slotAddr .full (rustVecBytes cap ptr len) ⊢ |==> ptsToUninit slotAddr 24 :=
  ptsTo_uninit_of_full slotAddr (rustVecBytes cap ptr len)

/-- `Option<Vec<u8>>` (`24` bytes) using `ptr == 0#64` at offset `+8` for `None`. -/
def NicheOptionVecPtrAt (block : BitVec 64 → Nat → SepProp)
    (slotAddr : BitVec 64) (opt : Option (List (BitVec 8))) : SepProp :=
  NicheOptionPtrAt 24 8 (RustVecAnyCapAt block) slotAddr opt

/-- Remainder of `NicheOptionVecPtrAt` after focusing the 8-byte `ptrWord` at `slotAddr + 8#64`. -/
def NicheOptionVecPtrRest (block : BitVec 64 → Nat → SepProp)
    (slotAddr : BitVec 64) (opt : Option (List (BitVec 8))) (ptrWord : BitVec 64) : SepProp :=
  match opt with
  | none =>
    ⌜ptrWord = 0#64⌝ ∗
    ptsToUninit slotAddr 8 ∗
    ptsToUninit (slotAddr + 16#64) 8
  | some bs =>
    ∃ₛ cap,
      ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
      ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
      RustVecBufOwn block cap ptrWord bs

/-- Unified extraction of the 64-bit `ptrWord` at `slotAddr + 8#64` from `NicheOptionVecPtrAt`
    prior to branching on `opt`. -/
theorem NicheOptionVecPtrAt.extract_ptr_word {block : BitVec 64 → Nat → SepProp}
    {slotAddr : BitVec 64} {opt : Option (List (BitVec 8))} :
    NicheOptionVecPtrAt block slotAddr opt ⊢
      ∃ₛ ptrWord,
        ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptrWord) ∗
        NicheOptionVecPtrRest block slotAddr opt ptrWord := by
  cases opt with
  | none =>
    change NicheNoneSlotAt 24 8 0#64 slotAddr ⊢ _
    unfold NicheNoneSlotAt NicheOptionVecPtrRest
    apply pure_sepConj_elim_left
    intro _hbnd
    change (ptsToUninit slotAddr 8 ∗
      ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 0#64) ∗
      ptsToUninit (slotAddr + 16#64) 8) ⊢ _
    refine Entails.trans ?_
      (sepExists_intro
        (fun pw => ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 pw) ∗
          (⌜pw = 0#64⌝ ∗ ptsToUninit slotAddr 8 ∗ ptsToUninit (slotAddr + 16#64) 8))
        0#64)
    rw [sepConj_left_comm (ptsToUninit slotAddr 8)]
    exact sepConj_mono_right _ (pure_sepConj_intro_left rfl Entails.rfl)
  | some bs =>
    change RustVecAnyCapAt block slotAddr bs ⊢ _
    unfold RustVecAnyCapAt RustVecAt RustVecAtPtr NicheOptionVecPtrRest
    apply sepExists_elim
    intro cap
    apply sepExists_elim
    intro ptr
    rw [ptsTo_rustVecBytes_split]
    refine Entails.trans ?_
      (sepExists_intro
        (fun pw => ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 pw) ∗
          ∃ₛ c,
            ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 c)) ∗
            ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
            RustVecBufOwn block c pw bs)
        ptr)
    have hperm :
        ((ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
          ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length))) ∗
          RustVecBufOwn block cap ptr bs) =
        (ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
          ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block cap ptr bs) := by ac_rfl
    rw [hperm]
    exact sepConj_mono_right _
      (sepExists_intro
        (fun c => ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 c)) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block c ptr bs)
        cap)

/-- **Signed `cmp ptr, #0; b.le none_branch` discrimination (`None` branch)**:
    when `ptrWord.sle 0#64 = true`, `opt` MUST be `none`, reassembling `NicheNoneSlotAt 24 8 0#64 slotAddr`. -/
theorem NicheOptionVecPtrAt.is_none_of_sle_zero {block : BitVec 64 → Nat → SepProp}
    {slotAddr ptrWord : BitVec 64} {opt : Option (List (BitVec 8))}
    (hsle : ptrWord.sle 0#64 = true) :
    (ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptrWord) ∗
      NicheOptionVecPtrRest block slotAddr opt ptrWord) ⊢
      (⌜opt = none ∧ ptrWord = 0#64⌝ ∗ NicheNoneSlotAt 24 8 0#64 slotAddr) := by
  cases opt with
  | none =>
    unfold NicheOptionVecPtrRest NicheNoneSlotAt
    rw [sepConj_left_comm _ ⌜ptrWord = 0#64⌝]
    apply pure_sepConj_elim_left
    rintro rfl
    have hbnd : 8 + 8 ≤ 24 := by decide
    refine pure_sepConj_intro_left ⟨rfl, rfl⟩ ?_
    refine pure_sepConj_intro_left hbnd ?_
    change (ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 0#64) ∗
        ptsToUninit slotAddr 8 ∗ ptsToUninit (slotAddr + 16#64) 8) ⊢
      (ptsToUninit slotAddr 8 ∗
        ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 0#64) ∗
        ptsToUninit (slotAddr + 16#64) 8)
    rw [sepConj_left_comm]
    exact Entails.rfl
  | some bs =>
    unfold NicheOptionVecPtrRest
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro cap
    have hpure :
        ((ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block cap ptrWord bs) ∗
          ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptrWord)) ⊢ ⌜False⌝ := by
      refine Entails.trans (sepConj_elim_left _ _) ?_
      refine Entails.trans (sepConj_elim_right _ _) ?_
      refine Entails.trans (sepConj_elim_right _ _) ?_
      refine Entails.trans RustVecBufOwn.pure_facts ?_
      apply pure_elim'
      intro hfacts
      have hf := hfacts.2.2.2.2.2.2.1
      rw [hf] at hsle
      cases hsle
    exact Entails.trans hpure (pure_elim' False.elim)

/-- **Signed `cmp ptr, #0; b.le none_branch` fallthrough (`Some` branch)**:
    when `ptrWord.sle 0#64 = false` (equivalently `(0#64).slt ptrWord = true`), `opt` MUST be `some bs`,
    reassembling `RustVecAtPtr block slotAddr cap ptrWord bs`. -/
theorem NicheOptionVecPtrAt.is_some_of_sle_zero_false {block : BitVec 64 → Nat → SepProp}
    {slotAddr ptrWord : BitVec 64} {opt : Option (List (BitVec 8))}
    (hnsle : ptrWord.sle 0#64 = false) :
    (ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptrWord) ∗
      NicheOptionVecPtrRest block slotAddr opt ptrWord) ⊢
      ∃ₛ bs cap, ⌜opt = some bs⌝ ∗ RustVecAtPtr block slotAddr cap ptrWord bs := by
  cases opt with
  | none =>
    unfold NicheOptionVecPtrRest
    rw [sepConj_left_comm _ ⌜ptrWord = 0#64⌝]
    apply pure_sepConj_elim_left
    rintro rfl
    have ht : (0#64).sle 0#64 = true := rfl
    rw [ht] at hnsle
    cases hnsle
  | some bs =>
    unfold NicheOptionVecPtrRest
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro cap
    refine Entails.trans ?_
      (sepExists_intro
        (fun b => ∃ₛ c, ⌜some bs = some b⌝ ∗ RustVecAtPtr block slotAddr c ptrWord b) bs)
    refine Entails.trans ?_
      (sepExists_intro
        (fun c => ⌜some bs = some bs⌝ ∗ RustVecAtPtr block slotAddr c ptrWord bs) cap)
    refine pure_sepConj_intro_left rfl ?_
    unfold RustVecAtPtr
    rw [ptsTo_rustVecBytes_split]
    have hperm :
        ((ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block cap ptrWord bs) ∗
          ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptrWord)) =
        ((ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
          ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptrWord) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length))) ∗
          RustVecBufOwn block cap ptrWord bs) := by ac_rfl
    exact Entails.of_eq hperm

theorem NicheOptionVecPtrAt.is_some_of_sgt_zero {block : BitVec 64 → Nat → SepProp}
    {slotAddr ptrWord : BitVec 64} {opt : Option (List (BitVec 8))}
    (hsgt : (0#64).slt ptrWord = true) :
    (ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptrWord) ∗
      NicheOptionVecPtrRest block slotAddr opt ptrWord) ⊢
      ∃ₛ bs cap, ⌜opt = some bs⌝ ∗ RustVecAtPtr block slotAddr cap ptrWord bs := by
  have hnsle : ptrWord.sle 0#64 = false := by
    rw [BitVec.slt_eq_decide, decide_eq_true_iff] at hsgt
    rw [BitVec.sle_eq_decide, decide_eq_false_iff_not]
    omega
  exact NicheOptionVecPtrAt.is_some_of_sle_zero_false hnsle

/-- `Option<Vec<u8>>` (`24` bytes) using `cap == 0xffff_ffff_ffff_ffff#64` (`usize::MAX`) at
    offset `+0` for `None`. -/
def NicheOptionVecCapMaxAt (block : BitVec 64 → Nat → SepProp)
    (slotAddr : BitVec 64) (opt : Option (List (BitVec 8))) : SepProp :=
  NicheOptionTagAt 24 0 0xffff_ffff_ffff_ffff#64 (RustVecAnyCapAt block) slotAddr opt

/-- Remainder of `NicheOptionVecCapMaxAt` after focusing the 8-byte `capWord` at `slotAddr`. -/
def NicheOptionVecCapMaxRest (block : BitVec 64 → Nat → SepProp)
    (slotAddr : BitVec 64) (opt : Option (List (BitVec 8))) (capWord : BitVec 64) : SepProp :=
  match opt with
  | none =>
    ⌜capWord = 0xffff_ffff_ffff_ffff#64⌝ ∗
    ptsToUninit (slotAddr + 8#64) 16
  | some bs =>
    ∃ₛ cap ptr,
      ⌜capWord = BitVec.ofNat 64 cap⌝ ∗
      ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
      ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
      RustVecBufOwn block cap ptr bs

/-- Unified extraction of `capWord` at `slotAddr` from `NicheOptionVecCapMaxAt`. -/
theorem NicheOptionVecCapMaxAt.extract_cap_word {block : BitVec 64 → Nat → SepProp}
    {slotAddr : BitVec 64} {opt : Option (List (BitVec 8))} :
    NicheOptionVecCapMaxAt block slotAddr opt ⊢
      ∃ₛ capWord,
        ptsTo slotAddr .full (Arm64.leBytes64 capWord) ∗
        NicheOptionVecCapMaxRest block slotAddr opt capWord := by
  cases opt with
  | none =>
    change NicheNoneSlotAt 24 0 0xffff_ffff_ffff_ffff#64 slotAddr ⊢ _
    unfold NicheNoneSlotAt NicheOptionVecCapMaxRest
    apply pure_sepConj_elim_left
    intro _hbnd
    rw [ptsToUninit_zero, emp_sepConj, BitVec.add_zero]
    change (ptsTo slotAddr .full (Arm64.leBytes64 0xffff_ffff_ffff_ffff#64) ∗
        ptsToUninit (slotAddr + 8#64) 16) ⊢ _
    refine Entails.trans ?_
      (sepExists_intro
        (fun cw => ptsTo slotAddr .full (Arm64.leBytes64 cw) ∗
          (⌜cw = 0xffff_ffff_ffff_ffff#64⌝ ∗ ptsToUninit (slotAddr + 8#64) 16))
        0xffff_ffff_ffff_ffff#64)
    exact sepConj_mono_right _ (pure_sepConj_intro_left rfl Entails.rfl)
  | some bs =>
    change RustVecAnyCapAt block slotAddr bs ⊢ _
    unfold RustVecAnyCapAt RustVecAt RustVecAtPtr NicheOptionVecCapMaxRest
    apply sepExists_elim
    intro cap
    apply sepExists_elim
    intro ptr
    rw [ptsTo_rustVecBytes_split, sepConj_assoc, sepConj_assoc]
    refine Entails.trans ?_
      (sepExists_intro
        (fun cw => ptsTo slotAddr .full (Arm64.leBytes64 cw) ∗
          ∃ₛ c p,
            ⌜cw = BitVec.ofNat 64 c⌝ ∗
            ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 p) ∗
            ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
            RustVecBufOwn block c p bs)
        (BitVec.ofNat 64 cap))
    refine sepConj_mono_right _ ?_
    refine Entails.trans ?_
      (sepExists_intro
        (fun c => ∃ₛ p,
          ⌜BitVec.ofNat 64 cap = BitVec.ofNat 64 c⌝ ∗
          ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 p) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block c p bs)
        cap)
    refine Entails.trans ?_
      (sepExists_intro
        (fun p =>
          ⌜BitVec.ofNat 64 cap = BitVec.ofNat 64 cap⌝ ∗
          ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 p) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block cap p bs)
        ptr)
    exact pure_sepConj_intro_left rfl Entails.rfl

/-- **`cmn cap, #1; b.eq none_branch` discrimination (`None` branch)**:
    when `(capWord + 1#64) == 0#64` holds, `opt` MUST be `none`. -/
theorem NicheOptionVecCapMaxAt.is_none_of_cmn_one_eq {block : BitVec 64 → Nat → SepProp}
    {slotAddr capWord : BitVec 64} {opt : Option (List (BitVec 8))}
    (hcmn : ((capWord + 1#64) == 0#64) = true) :
    (ptsTo slotAddr .full (Arm64.leBytes64 capWord) ∗
      NicheOptionVecCapMaxRest block slotAddr opt capWord) ⊢
      (⌜opt = none ∧ capWord = 0xffff_ffff_ffff_ffff#64⌝ ∗
        NicheNoneSlotAt 24 0 0xffff_ffff_ffff_ffff#64 slotAddr) := by
  cases opt with
  | none =>
    unfold NicheOptionVecCapMaxRest NicheNoneSlotAt
    rw [sepConj_left_comm _ ⌜capWord = 0xffff_ffff_ffff_ffff#64⌝]
    apply pure_sepConj_elim_left
    rintro rfl
    rw [ptsToUninit_zero, emp_sepConj, BitVec.add_zero]
    have hbnd : 0 + 8 ≤ 24 := by decide
    exact pure_sepConj_intro_left ⟨rfl, rfl⟩
      (pure_sepConj_intro_left hbnd Entails.rfl)
  | some bs =>
    unfold NicheOptionVecCapMaxRest
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro cap
    apply sepExists_elim_left
    intro ptr
    rw [sepConj_assoc]
    apply pure_sepConj_elim_left
    rintro rfl
    have hpure :
        ((ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block cap ptr bs) ∗
          ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap))) ⊢ ⌜False⌝ := by
      refine Entails.trans (sepConj_elim_left _ _) ?_
      refine Entails.trans (sepConj_elim_right _ _) ?_
      refine Entails.trans (sepConj_elim_right _ _) ?_
      refine Entails.trans RustVecBufOwn.pure_facts ?_
      apply pure_elim'
      intro hfacts
      have hf := cap_word_add_one_ne_zero hfacts.2.2.2.2.1
      rw [hf] at hcmn
      cases hcmn
    exact Entails.trans hpure (pure_elim' False.elim)

/-- **`cmn cap, #1; b.eq none_branch` fallthrough (`Some` branch)**:
    when `((capWord + 1#64) == 0#64) = false`, `opt` MUST be `some bs`. -/
theorem NicheOptionVecCapMaxAt.is_some_of_cmn_one_ne {block : BitVec 64 → Nat → SepProp}
    {slotAddr capWord : BitVec 64} {opt : Option (List (BitVec 8))}
    (hncmn : ((capWord + 1#64) == 0#64) = false) :
    (ptsTo slotAddr .full (Arm64.leBytes64 capWord) ∗
      NicheOptionVecCapMaxRest block slotAddr opt capWord) ⊢
      ∃ₛ bs cap ptr,
        ⌜opt = some bs ∧ capWord = BitVec.ofNat 64 cap⌝ ∗
        RustVecAtPtr block slotAddr cap ptr bs := by
  cases opt with
  | none =>
    unfold NicheOptionVecCapMaxRest
    rw [sepConj_left_comm _ ⌜capWord = 0xffff_ffff_ffff_ffff#64⌝]
    apply pure_sepConj_elim_left
    rintro rfl
    have ht : ((0xffff_ffff_ffff_ffff#64 + 1#64) == 0#64) = true := rfl
    rw [ht] at hncmn
    cases hncmn
  | some bs =>
    unfold NicheOptionVecCapMaxRest
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro cap
    apply sepExists_elim_left
    intro ptr
    rw [sepConj_assoc]
    apply pure_sepConj_elim_left
    intro hcw
    refine Entails.trans ?_
      (sepExists_intro
        (fun b => ∃ₛ c p,
          ⌜some bs = some b ∧ capWord = BitVec.ofNat 64 c⌝ ∗
          RustVecAtPtr block slotAddr c p b) bs)
    refine Entails.trans ?_
      (sepExists_intro
        (fun c => ∃ₛ p,
          ⌜some bs = some bs ∧ capWord = BitVec.ofNat 64 c⌝ ∗
          RustVecAtPtr block slotAddr c p bs) cap)
    refine Entails.trans ?_
      (sepExists_intro
        (fun p =>
          ⌜some bs = some bs ∧ capWord = BitVec.ofNat 64 cap⌝ ∗
          RustVecAtPtr block slotAddr cap p bs) ptr)
    refine pure_sepConj_intro_left ⟨rfl, hcw⟩ ?_
    unfold RustVecAtPtr
    subst hcw
    rw [ptsTo_rustVecBytes_split]
    have hperm :
        ((ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
          RustVecBufOwn block cap ptr bs) ∗
          ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap))) =
        ((ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
          ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
          ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length))) ∗
          RustVecBufOwn block cap ptr bs) := by ac_rfl
    exact Entails.of_eq hperm

/-! ## 4. Table-Driven Cascading Signed-Tag `NicheResultAt` & `NicheResultReg` -/

/-- Negative niche tag `-k` in 64-bit two's complement (`negNicheTag 1 = 0xffff_ffff_ffff_ffff#64`,
    `negNicheTag 2 = 0xffff_ffff_ffff_fffe#64`, `negNicheTag 3 = 0xffff_ffff_ffff_fffd#64`, ...). -/
def negNicheTag (k : Nat) : BitVec 64 :=
  0#64 - BitVec.ofNat 64 k

/-- `CMN xTag, #k; B.EQ` (`(tag + k) == 0#64`) tests `tag == negNicheTag k`. -/
theorem cmn_eq_iff_eq_negNicheTag (tag : BitVec 64) (k : Nat) :
    ((tag + BitVec.ofNat 64 k) == 0#64) = (tag == negNicheTag k) := by
  apply Bool.eq_iff_iff.mpr
  simp only [beq_iff_eq, negNicheTag]
  constructor
  · intro h
    calc
      tag = (tag + BitVec.ofNat 64 k) - BitVec.ofNat 64 k :=
        (BitVec.add_sub_cancel tag (BitVec.ofNat 64 k)).symm
      _ = 0#64 - BitVec.ofNat 64 k := by rw [h]
  · intro h
    subst h
    exact BitVec.sub_add_cancel 0#64 (BitVec.ofNat 64 k)

/-- Every negative niche tag `-k` (`1 ≤ k ≤ 2 ^ 63`) has sign bit `msb = true`. -/
theorem negNicheTag_msb {k : Nat} (hk1 : 1 ≤ k) (hk2 : k ≤ 2 ^ 63) :
    (negNicheTag k).msb = true := by
  unfold negNicheTag
  have h64 : (2 ^ 63 : Nat) < 2 ^ 64 := by decide
  rw [BitVec.msb_eq_decide, BitVec.toNat_sub, BitVec.toNat_ofNat, BitVec.toNat_ofNat]
  have hmodk : k % 2 ^ 64 = k := Nat.mod_eq_of_lt (by omega)
  have hpow : (2 ^ (64 - 1) : Nat) = 2 ^ 63 := rfl
  rw [hmodk, hpow, decide_eq_true_iff]
  have hsub : (2 ^ 64 - k + 0 % 2 ^ 64) % 2 ^ 64 = 2 ^ 64 - k := by
    have hz : 0 % 2 ^ 64 = 0 := rfl
    rw [hz, Nat.add_zero, Nat.mod_eq_of_lt (by omega)]
  rw [hsub]
  omega

/-- Any pointer or capacity with `val.toNat < 2 ^ 63` automatically avoids all negative niche tags
    `negNicheTag k` (`1 ≤ k ≤ 2 ^ 63`). -/
theorem val_ne_negNicheTag_of_lt_two_pow_63 {val : BitVec 64} {k : Nat}
    (hlt : val.toNat < 2 ^ 63) (hk1 : 1 ≤ k) (hk2 : k ≤ 2 ^ 63) :
    val ≠ negNicheTag k := by
  intro heq
  have hm1 := ptr_msb_eq_false hlt
  have hm2 := negNicheTag_msb hk1 hk2
  rw [heq, hm2] at hm1
  cases hm1

/-- Table entry `(errVal, nicheTagVal, payloadAtSlot)` for `NicheResultAt` / `NicheResultReg`. -/
abbrev NicheTagEntry (E : Type) : Type :=
  E × BitVec 64 × (BitVec 64 → SepProp)

/-- Uninitialized padding around an 8-byte discriminant at `tagOff` inside a `totalSize`-byte slot. -/
def uninitAroundTag (totalSize tagOff : Nat) (slotAddr : BitVec 64) : SepProp :=
  ptsToUninit slotAddr tagOff ∗
  ptsToUninit (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (totalSize - (tagOff + 8))

/-- Unit (payload-free) error variant entry storing `tagVal` at `slotAddr + tagOff` with
    uninitialized padding on the remaining bytes of `totalSize`. -/
def nicheErrUnit {E : Type} (totalSize tagOff : Nat) (e : E) (tagVal : BitVec 64) :
    NicheTagEntry E :=
  (e, tagVal, uninitAroundTag totalSize tagOff)

/-- Reclaim a `ptsTo (slotAddr + tagOff) .full (leBytes64 tag) ∗ uninitAroundTag totalSize tagOff slotAddr`
    error slot back into `ptsToUninit slotAddr totalSize`. -/
theorem uninitAroundTag_reclaim_uninit {totalSize tagOff : Nat} {tag slotAddr : BitVec 64}
    (hbnd : tagOff + 8 ≤ totalSize) (htotal : totalSize ≤ 2 ^ 64) :
    (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
      uninitAroundTag totalSize tagOff slotAddr) ⊢
      |==> ptsToUninit slotAddr totalSize := by
  refine Entails.trans ?_
    (NicheNoneSlotAt.reclaim_uninit (nicheOff := tagOff) (noneTag := tag) htotal)
  unfold NicheNoneSlotAt uninitAroundTag
  refine pure_sepConj_intro_left hbnd ?_
  have hperm :
      (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
        (ptsToUninit slotAddr tagOff ∗
          ptsToUninit (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (totalSize - (tagOff + 8)))) =
      (ptsToUninit slotAddr tagOff ∗
        ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
        ptsToUninit (slotAddr + BitVec.ofNat 64 (tagOff + 8)) (totalSize - (tagOff + 8))) := by ac_rfl
  exact Entails.of_eq hperm

/-- Table-driven niche `Result<T, E>` in a `totalSize`-byte slot at `slotAddr` with 64-bit
    discriminant/niche at `slotAddr + tagOff`:
    - `res = .ok v`: `okRep slotAddr v`, witnessed to expose a 64-bit `tag` at `slotAddr + tagOff`
      avoiding all error tags `errEntries.map (·.2.1)`, with pairwise distinct error tags,
    - `res = .error e`: an entry `(e, tagVal, errPayload)` in `errEntries` (with pairwise distinct
      error tags) storing `tagVal` at `slotAddr + tagOff` plus `errPayload slotAddr`. -/
def NicheResultAt {E T : Type} (totalSize tagOff : Nat)
    (okRep : BitVec 64 → T → SepProp)
    (errEntries : List (NicheTagEntry E))
    (slotAddr : BitVec 64) : Except E T → SepProp
  | .ok v =>
    ∃ₛ tag rest,
      ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
        tag ∉ errEntries.map (·.2.1)⌝ ∗
      ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
      rest ∗
      ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ rest) -∗
        okRep slotAddr v)
  | .error e =>
    ∃ₛ (idx : Fin errEntries.length),
      let entry := errEntries[idx]
      ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧ entry.1 = e⌝ ∗
      ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 entry.2.1) ∗
      entry.2.2 slotAddr

/-- Remainder of `NicheResultAt` after focusing the 64-bit `tag` word at `slotAddr + tagOff`. -/
def NicheResultRest {E T : Type} (totalSize tagOff : Nat)
    (okRep : BitVec 64 → T → SepProp)
    (errEntries : List (NicheTagEntry E))
    (slotAddr : BitVec 64) (res : Except E T) (tag : BitVec 64) : SepProp :=
  match res with
  | .ok v =>
    ∃ₛ rest,
      ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
        tag ∉ errEntries.map (·.2.1)⌝ ∗
      rest ∗
      ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ rest) -∗
        okRep slotAddr v)
  | .error e =>
    ∃ₛ (idx : Fin errEntries.length),
      let entry := errEntries[idx]
      ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
        entry.1 = e ∧ entry.2.1 = tag⌝ ∗
      entry.2.2 slotAddr

/-- Construct `NicheResultAt ... (.ok v)` from a decomposition of `okRep slotAddr v` exposing
    its 64-bit word `tag` at `slotAddr + tagOff` avoiding all error tags. -/
theorem NicheResultAt.intro_ok {E T : Type} {totalSize tagOff : Nat}
    {okRep : BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {slotAddr tag : BitVec 64} {rest : SepProp} {v : T}
    (hbnd : tagOff + 8 ≤ totalSize)
    (hnodup : (errEntries.map (·.2.1)).Nodup)
    (havoid : tag ∉ errEntries.map (·.2.1))
    (hpack : (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ rest) ⊢
      okRep slotAddr v) :
    (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ rest) ⊢
      NicheResultAt totalSize tagOff okRep errEntries slotAddr (.ok v) := by
  unfold NicheResultAt
  refine Entails.trans ?_
    (sepExists_intro
      (fun t => ∃ₛ r,
        ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
          t ∉ errEntries.map (·.2.1)⌝ ∗
        ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 t) ∗
        r ∗
        ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 t) ∗ r) -∗
          okRep slotAddr v))
      tag)
  refine Entails.trans ?_
    (sepExists_intro
      (fun r =>
        ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
          tag ∉ errEntries.map (·.2.1)⌝ ∗
        ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
        r ∗
        ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ r) -∗
          okRep slotAddr v))
      rest)
  refine pure_sepConj_intro_left ⟨hbnd, hnodup, havoid⟩ ?_
  rw [← sepConj_assoc]
  refine Entails.trans (Entails.of_eq (sepConj_emp _).symm) ?_
  refine sepConj_mono_right _ ?_
  apply sepImp_intro
  rw [emp_sepConj]
  exact hpack

/-- Specialized `NicheResultAt.intro_ok` for `Result<Vec<u8>, E>` (`totalSize = 24`, `tagOff = 8`),
    automatically proving `ptr ∉ errTags` whenever all error tags are `0#64` or negative (`msb = true`). -/
theorem NicheResultAt.intro_ok_vec_ptr {E : Type}
    {block : BitVec 64 → Nat → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {slotAddr : BitVec 64} {bs : List (BitVec 8)} {cap : Nat}
    (hnodup : (errEntries.map (·.2.1)).Nodup)
    (herrs_nonpos : ∀ t ∈ errEntries.map (·.2.1), t = 0#64 ∨ t.msb = true) :
    RustVecAt block slotAddr bs cap ⊢
      NicheResultAt 24 8 (RustVecAnyCapAt block) errEntries slotAddr (.ok bs) := by
  unfold RustVecAt RustVecAtPtr
  apply sepExists_elim
  intro ptr
  refine Entails.trans
    (sepConj_mono_right _ (assert_pure_left RustVecBufOwn.pure_facts)) ?_
  rw [sepConj_left_comm _ ⌜_⌝]
  apply pure_sepConj_elim_left
  intro hfacts
  have hne0 : ptr ≠ 0#64 := hfacts.2.1
  have hlt63 : ptr.toNat < 2 ^ 63 := hfacts.2.2.2.1
  have havoid : ptr ∉ errEntries.map (·.2.1) := by
    intro hmem
    rcases herrs_nonpos ptr hmem with rfl | hmsb
    · exact hne0 rfl
    · rw [ptr_msb_eq_false hlt63] at hmsb
      cases hmsb
  rw [ptsTo_rustVecBytes_split]
  let rest := ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
    ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length)) ∗
    RustVecBufOwn block cap ptr bs
  have hperm :
      ((ptsTo slotAddr .full (Arm64.leBytes64 (BitVec.ofNat 64 cap)) ∗
        ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗
        ptsTo (slotAddr + 16#64) .full (Arm64.leBytes64 (BitVec.ofNat 64 bs.length))) ∗
        RustVecBufOwn block cap ptr bs) =
      (ptsTo (slotAddr + 8#64) .full (Arm64.leBytes64 ptr) ∗ rest) := by
    dsimp only [rest]; ac_rfl
  rw [hperm]
  refine NicheResultAt.intro_ok (by decide) hnodup havoid ?_
  rw [← hperm]
  unfold RustVecAnyCapAt RustVecAt RustVecAtPtr
  rw [← ptsTo_rustVecBytes_split]
  exact Entails.trans
    (sepExists_intro (fun p => ptsTo slotAddr .full (rustVecBytes cap p bs.length) ∗
      RustVecBufOwn block cap p bs) ptr)
    (sepExists_intro (fun c => ∃ₛ p, ptsTo slotAddr .full (rustVecBytes c p bs.length) ∗
      RustVecBufOwn block c p bs) cap)

/-- Construct `NicheResultAt ... (.error e)` from entry `idx` in `errEntries`. -/
theorem NicheResultAt.intro_err {E T : Type} {totalSize tagOff : Nat}
    {okRep : BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {slotAddr : BitVec 64} (idx : Fin errEntries.length)
    (hbnd : tagOff + 8 ≤ totalSize)
    (hnodup : (errEntries.map (·.2.1)).Nodup) :
    (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 errEntries[idx].2.1) ∗
      errEntries[idx].2.2 slotAddr) ⊢
      NicheResultAt totalSize tagOff okRep errEntries slotAddr (.error errEntries[idx].1) := by
  unfold NicheResultAt
  refine Entails.trans ?_
    (sepExists_intro
      (fun i : Fin errEntries.length =>
        let entry := errEntries[i]
        ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
          entry.1 = errEntries[idx].1⌝ ∗
        ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 entry.2.1) ∗
        entry.2.2 slotAddr)
      idx)
  exact pure_sepConj_intro_left ⟨hbnd, hnodup, rfl⟩ Entails.rfl

/-- Extract the 64-bit discriminant/niche word `tag` at `slotAddr + tagOff` from `NicheResultAt`
    so `?`-propagation code can load `ldr xTag, [slotAddr, #tagOff]` before branching on `res`. -/
theorem extract_tag_u64 {E T : Type} {totalSize tagOff : Nat}
    {okRep : BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {slotAddr : BitVec 64} {res : Except E T} :
    NicheResultAt totalSize tagOff okRep errEntries slotAddr res ⊢
      ∃ₛ tag,
        ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
        NicheResultRest totalSize tagOff okRep errEntries slotAddr res tag := by
  cases res with
  | ok v =>
    unfold NicheResultAt NicheResultRest
    apply sepExists_elim
    intro tag
    apply sepExists_elim
    intro rest
    apply pure_sepConj_elim_left
    intro hpure
    refine Entails.trans ?_
      (sepExists_intro
        (fun t =>
          ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 t) ∗
          ∃ₛ r,
            ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
              t ∉ errEntries.map (·.2.1)⌝ ∗
            r ∗
            ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 t) ∗ r) -∗
              okRep slotAddr v))
        tag)
    refine sepConj_mono_right _ ?_
    exact Entails.trans
      (pure_sepConj_intro_left hpure Entails.rfl)
      (sepExists_intro
        (fun r =>
          ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
            tag ∉ errEntries.map (·.2.1)⌝ ∗
          r ∗
          ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ r) -∗
            okRep slotAddr v))
        rest)
  | error e =>
    unfold NicheResultAt NicheResultRest
    apply sepExists_elim
    intro idx
    apply pure_sepConj_elim_left
    rintro ⟨hbnd, hnodup, he⟩
    refine Entails.trans ?_
      (sepExists_intro
        (fun t =>
          ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 t) ∗
          ∃ₛ (i : Fin errEntries.length),
            let entry := errEntries[i]
            ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
              entry.1 = e ∧ entry.2.1 = t⌝ ∗
            entry.2.2 slotAddr)
        errEntries[idx].2.1)
    refine sepConj_mono_right _ ?_
    exact Entails.trans
      (pure_sepConj_intro_left ⟨hbnd, hnodup, he, rfl⟩ Entails.rfl)
      (sepExists_intro
        (fun i : Fin errEntries.length =>
          let entry := errEntries[i]
          ⌜tagOff + 8 ≤ totalSize ∧ (errEntries.map (·.2.1)).Nodup ∧
            entry.1 = e ∧ entry.2.1 = errEntries[idx].2.1⌝ ∗
          entry.2.2 slotAddr)
        idx)

/-- **`?`-operator `Ok` dispatch**: once branch checks establish `tag ∉ errEntries.map (·.2.1)`
    (e.g. `tag.msb = false` when all error tags are negative `-1, -2, -3`, or cascading `cmn`
    inequalities), reassemble `okRep slotAddr v` and learn `res = .ok v`. -/
theorem is_ok_of_tag_not_in_errs {E T : Type} {totalSize tagOff : Nat}
    {okRep : BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {slotAddr tag : BitVec 64} {res : Except E T}
    (hnot_err : tag ∉ errEntries.map (·.2.1)) :
    (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
      NicheResultRest totalSize tagOff okRep errEntries slotAddr res tag) ⊢
      ∃ₛ v, ⌜res = .ok v⌝ ∗ okRep slotAddr v := by
  cases res with
  | ok v =>
    unfold NicheResultRest
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro rest
    rw [sepConj_assoc]
    apply pure_sepConj_elim_left
    intro _hpure
    have hperm :
        ((rest ∗
          ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ rest) -∗
            okRep slotAddr v)) ∗
          ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag)) =
        ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ rest) ∗
          ((ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗ rest) -∗
            okRep slotAddr v)) := by ac_rfl
    rw [hperm]
    refine Entails.trans (sepImp_mp_symm _ (okRep slotAddr v)) ?_
    exact Entails.trans
      (pure_sepConj_intro_left rfl Entails.rfl)
      (sepExists_intro (fun u => ⌜Except.ok v = Except.ok u⌝ ∗ okRep slotAddr u) v)
  | error e =>
    dsimp only [NicheResultRest]
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro idx
    rw [sepConj_assoc]
    apply pure_sepConj_elim_left
    rintro ⟨_hbnd, _hnodup, _he, htag_eq⟩
    exfalso
    apply hnot_err
    rw [← htag_eq]
    exact List.mem_map.mpr ⟨errEntries[idx], List.getElem_mem idx.isLt, rfl⟩

private theorem nodup_map_fin_eq {α β : Type} :
    ∀ {xs : List α} {f : α → β},
      (xs.map f).Nodup → ∀ (i j : Fin xs.length), f xs[i] = f xs[j] → i = j
  | [], _, _, i, _, _ => Fin.elim0 i
  | _ :: _, _, _, ⟨0, _⟩, ⟨0, _⟩, _ => rfl
  | _ :: rest, f, hnodup, ⟨0, _⟩, ⟨j + 1, hj⟩, heq => by
    cases hnodup with
    | cons hnotmem _ =>
      have hj' : j < rest.length := Nat.lt_of_succ_lt_succ hj
      have hmem : f (rest[j]'hj') ∈ rest.map f :=
        List.mem_map.mpr ⟨rest[j]'hj', List.getElem_mem hj', rfl⟩
      exact absurd heq (hnotmem (f (rest[j]'hj')) hmem)
  | _ :: rest, f, hnodup, ⟨i + 1, hi⟩, ⟨0, _⟩, heq => by
    cases hnodup with
    | cons hnotmem _ =>
      have hi' : i < rest.length := Nat.lt_of_succ_lt_succ hi
      have hmem : f (rest[i]'hi') ∈ rest.map f :=
        List.mem_map.mpr ⟨rest[i]'hi', List.getElem_mem hi', rfl⟩
      exact absurd heq.symm (hnotmem (f (rest[i]'hi')) hmem)
  | _ :: rest, f, hnodup, ⟨i + 1, hi⟩, ⟨j + 1, hj⟩, heq => by
    cases hnodup with
    | cons _ htail =>
      have hi' : i < rest.length := Nat.lt_of_succ_lt_succ hi
      have hj' : j < rest.length := Nat.lt_of_succ_lt_succ hj
      have hij : (⟨i, hi'⟩ : Fin rest.length) = ⟨j, hj'⟩ :=
        nodup_map_fin_eq htail ⟨i, hi'⟩ ⟨j, hj'⟩ heq
      have hval : i = j := congrArg Fin.val hij
      exact Fin.ext (congrArg Nat.succ hval)

/-- **`?`-operator `Err` dispatch**: when `tag = errEntries[idx].2.1`, pairwise distinctness of
    error tags forces `res = .error errEntries[idx].1` and yields `errEntries[idx].2.2 slotAddr`. -/
theorem is_err_of_tag_eq {E T : Type} {totalSize tagOff : Nat}
    {okRep : BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {slotAddr tag : BitVec 64} {res : Except E T}
    (idx : Fin errEntries.length)
    (htag : tag = errEntries[idx].2.1) :
    (ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 tag) ∗
      NicheResultRest totalSize tagOff okRep errEntries slotAddr res tag) ⊢
      (⌜res = .error errEntries[idx].1⌝ ∗
        ptsTo (slotAddr + BitVec.ofNat 64 tagOff) .full (Arm64.leBytes64 errEntries[idx].2.1) ∗
        errEntries[idx].2.2 slotAddr) := by
  cases res with
  | ok v =>
    unfold NicheResultRest
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro rest
    rw [sepConj_assoc]
    apply pure_sepConj_elim_left
    rintro ⟨_hbnd, _hnodup, havoid⟩
    exfalso
    apply havoid
    rw [htag]
    exact List.mem_map.mpr ⟨errEntries[idx], List.getElem_mem idx.isLt, rfl⟩
  | error e =>
    dsimp only [NicheResultRest]
    rw [sepConj_comm]
    apply sepExists_elim_left
    intro idx'
    rw [sepConj_assoc]
    apply pure_sepConj_elim_left
    rintro ⟨_hbnd, hnodup, he, htag'⟩
    have hidx_eq : idx' = idx :=
      nodup_map_fin_eq hnodup idx' idx (htag'.trans htag)
    subst hidx_eq
    subst htag
    subst he
    rw [sepConj_comm]
    exact pure_sepConj_intro_left rfl Entails.rfl

/-- Which register of an AAPCS64 `(x0, x1)` pair carries the niche discriminant. -/
inductive RegPairSlot where
  | x0
  | x1
  deriving DecidableEq, Repr

/-- Select the niche discriminant word from `(x0, x1)` according to `s`. -/
def RegPairSlot.getTag (s : RegPairSlot) (x0 x1 : BitVec 64) : BitVec 64 :=
  match s with
  | .x0 => x0
  | .x1 => x1

/-- Select the payload word opposite the niche discriminant from `(x0, x1)` according to `s`. -/
def RegPairSlot.getOther (s : RegPairSlot) (x0 x1 : BitVec 64) : BitVec 64 :=
  match s with
  | .x0 => x1
  | .x1 => x0

/-- Register-returned 2-word `Result<T, E>` in `(x0, x1)` with niche discriminant in `tagSlot`
    (`default := .x0`, e.g. `Result<&[u8], E>` where `x0 = ptr` or negative error tag). -/
def NicheResultReg {E T : Type}
    (okRegRep : BitVec 64 → BitVec 64 → T → SepProp)
    (errEntries : List (NicheTagEntry E))
    (x0 x1 : BitVec 64) (res : Except E T)
    (tagSlot : RegPairSlot := .x0) : SepProp :=
  let tag := tagSlot.getTag x0 x1
  let other := tagSlot.getOther x0 x1
  match res with
  | .ok v =>
    ⌜(errEntries.map (·.2.1)).Nodup ∧ tag ∉ errEntries.map (·.2.1)⌝ ∗
    okRegRep x0 x1 v
  | .error e =>
    ∃ₛ (idx : Fin errEntries.length),
      let entry := errEntries[idx]
      ⌜(errEntries.map (·.2.1)).Nodup ∧ entry.1 = e ∧ entry.2.1 = tag⌝ ∗
      entry.2.2 other

theorem NicheResultReg.intro_ok {E T : Type}
    {okRegRep : BitVec 64 → BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {x0 x1 : BitVec 64} {v : T} {tagSlot : RegPairSlot}
    (hnodup : (errEntries.map (·.2.1)).Nodup)
    (havoid : tagSlot.getTag x0 x1 ∉ errEntries.map (·.2.1)) :
    okRegRep x0 x1 v ⊢ NicheResultReg okRegRep errEntries x0 x1 (.ok v) tagSlot :=
  pure_sepConj_intro_left ⟨hnodup, havoid⟩ Entails.rfl

theorem NicheResultReg.intro_err {E T : Type}
    {okRegRep : BitVec 64 → BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {x0 x1 : BitVec 64} {tagSlot : RegPairSlot}
    (idx : Fin errEntries.length)
    (hnodup : (errEntries.map (·.2.1)).Nodup)
    (htag : errEntries[idx].2.1 = tagSlot.getTag x0 x1) :
    errEntries[idx].2.2 (tagSlot.getOther x0 x1) ⊢
      NicheResultReg okRegRep errEntries x0 x1 (.error errEntries[idx].1) tagSlot := by
  unfold NicheResultReg
  exact Entails.trans
    (pure_sepConj_intro_left ⟨hnodup, rfl, htag⟩ Entails.rfl)
    (sepExists_intro
      (fun i : Fin errEntries.length =>
        let entry := errEntries[i]
        ⌜(errEntries.map (·.2.1)).Nodup ∧ entry.1 = errEntries[idx].1 ∧
          entry.2.1 = tagSlot.getTag x0 x1⌝ ∗
        entry.2.2 (tagSlot.getOther x0 x1))
      idx)

theorem NicheResultReg.is_ok_of_tag_not_in_errs {E T : Type}
    {okRegRep : BitVec 64 → BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {x0 x1 : BitVec 64} {res : Except E T} {tagSlot : RegPairSlot}
    (hnot_err : tagSlot.getTag x0 x1 ∉ errEntries.map (·.2.1)) :
    NicheResultReg okRegRep errEntries x0 x1 res tagSlot ⊢
      ∃ₛ v, ⌜res = .ok v⌝ ∗ okRegRep x0 x1 v := by
  cases res with
  | ok v =>
    unfold NicheResultReg
    apply pure_sepConj_elim_left
    intro _
    exact Entails.trans
      (pure_sepConj_intro_left rfl Entails.rfl)
      (sepExists_intro (fun u => ⌜Except.ok v = Except.ok u⌝ ∗ okRegRep x0 x1 u) v)
  | error e =>
    unfold NicheResultReg
    apply sepExists_elim
    intro idx
    apply pure_sepConj_elim_left
    rintro ⟨_, _, htag⟩
    exfalso
    apply hnot_err
    rw [← htag]
    exact List.mem_map.mpr ⟨errEntries[idx], List.getElem_mem idx.isLt, rfl⟩

theorem NicheResultReg.is_err_of_tag_eq {E T : Type}
    {okRegRep : BitVec 64 → BitVec 64 → T → SepProp}
    {errEntries : List (NicheTagEntry E)}
    {x0 x1 : BitVec 64} {res : Except E T} {tagSlot : RegPairSlot}
    (idx : Fin errEntries.length)
    (htag : tagSlot.getTag x0 x1 = errEntries[idx].2.1) :
    NicheResultReg okRegRep errEntries x0 x1 res tagSlot ⊢
      (⌜res = .error errEntries[idx].1⌝ ∗ errEntries[idx].2.2 (tagSlot.getOther x0 x1)) := by
  cases res with
  | ok v =>
    unfold NicheResultReg
    apply pure_sepConj_elim_left
    rintro ⟨_, havoid⟩
    exfalso
    apply havoid
    rw [htag]
    exact List.mem_map.mpr ⟨errEntries[idx], List.getElem_mem idx.isLt, rfl⟩
  | error e =>
    unfold NicheResultReg
    apply sepExists_elim
    intro idx'
    apply pure_sepConj_elim_left
    rintro ⟨hnodup, he, htag'⟩
    have hidx_eq : idx' = idx :=
      nodup_map_fin_eq hnodup idx' idx (htag'.trans htag)
    subst hidx_eq
    subst he
    exact pure_sepConj_intro_left rfl Entails.rfl

/-! ## 5. `SretSlotOwn` (`SretOwn`) & Generic `drop_in_place` Framing Helpers -/

/-- Ownership of a `size`-byte indirect-result (`sret`) or stack-local Rust slot at `addr`:
    `none` is `ptsToUninit addr size` (before initialization or after `drop_in_place`),
    `some x` is `rep addr x`. -/
def SretSlotOwn {α : Type} (addr : BitVec 64) (size : Nat)
    (rep : BitVec 64 → α → SepProp) : Option α → SepProp
  | none => ptsToUninit addr size
  | some x => rep addr x

/-- Alias for `SretSlotOwn`: ownership of an optional indirect-result (`sret`) or stack-local Rust slot at `addr`. -/
abbrev SretOwn := @SretSlotOwn

@[simp]
theorem SretSlotOwn_none {α : Type} (addr : BitVec 64) (size : Nat)
    (rep : BitVec 64 → α → SepProp) :
    SretSlotOwn addr size rep none = ptsToUninit addr size := rfl

@[simp]
theorem SretSlotOwn_some {α : Type} (addr : BitVec 64) (size : Nat)
    (rep : BitVec 64 → α → SepProp) (x : α) :
    SretSlotOwn addr size rep (some x) = rep addr x := rfl

/-- Typed `sret` `AbiSpec` built directly on `Carbon.AbiSpec.sretUninit`: consumes
    `SretSlotOwn rb.x8 outSize rep none` (`ptsToUninit rb.x8 outSize`) and establishes
    `SretSlotOwn rb.x8 outSize rep (some (outVal rb rb')) ∗ extraPost rb rb'`. -/
def sretSlotSpec {α : Type} (stackNeed outSize : Nat)
    (argPre : MachineRegs → SepProp)
    (rep : BitVec 64 → α → SepProp)
    (outVal : MachineRegs → MachineRegs → α)
    (extraPost : MachineRegs → MachineRegs → SepProp := fun _ _ => emp)
    (frame : SepProp := emp) : AbiSpec :=
  Carbon.AbiSpec.sretUninit stackNeed outSize argPre
    (fun sretAddr rb rb' => SretSlotOwn sretAddr outSize rep (some (outVal rb rb')) ∗ extraPost rb rb')
    frame

theorem sretSlotSpec_frameX16 {α : Type} {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {rep : BitVec 64 → α → SepProp}
    {outVal : MachineRegs → MachineRegs → α}
    {extraPost : MachineRegs → MachineRegs → SepProp}
    {frame : SepProp}
    (hpre : ∀ rb v, argPre { rb with x16 := v } = argPre rb := by intro _ _; rfl)
    (hout : ∀ rb rb' v, outVal { rb with x16 := v } rb' = outVal rb rb' := by intro _ _ _; rfl)
    (hextra : ∀ rb rb' v, extraPost { rb with x16 := v } rb' = extraPost rb rb' :=
      by intro _ _ _; rfl) :
    (sretSlotSpec stackNeed outSize argPre rep outVal extraPost frame).FrameX16 :=
  Carbon.AbiSpec.sretUninit_frameX16 hpre fun rb rb' v => by
    rw [hout rb rb' v, hextra rb rb' v]

theorem sretSlotSpec_frameX30 {α : Type} {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {rep : BitVec 64 → α → SepProp}
    {outVal : MachineRegs → MachineRegs → α}
    {extraPost : MachineRegs → MachineRegs → SepProp}
    {frame : SepProp}
    (hpre : ∀ rb v, argPre { rb with x30 := v } = argPre rb := by intro _ _; rfl)
    (hout : ∀ rb rb' v, outVal { rb with x30 := v } rb' = outVal rb rb' := by intro _ _ _; rfl)
    (hextra : ∀ rb rb' v, extraPost { rb with x30 := v } rb' = extraPost rb rb' :=
      by intro _ _ _; rfl) :
    (sretSlotSpec stackNeed outSize argPre rep outVal extraPost frame).FrameX30 :=
  Carbon.AbiSpec.sretUninit_frameX30 hpre fun rb rb' v => by
    rw [hout rb rb' v, hextra rb rb' v]

/-- Generic AAPCS64 contract for `core::ptr::drop_in_place<T>` (`x0 = slotAddr`):
    consumes `liveRep rb.x0 ∗ heapPre` and returns `ptsToUninit rb.x0 size ∗ heapPost`
    (`= SretSlotOwn rb.x0 size rep none ∗ heapPost`), allowing caller stack slots to reunite
    immediately with `StackBelow` via `sym_stack_free` / `Reaches.free_stack_frame_uninit`. -/
def dropInPlaceSpec (size : Nat) (liveRep : BitVec 64 → SepProp)
    (heapPre heapPost : SepProp) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre       := fun rb => liveRep rb.x0 ∗ heapPre
  post      := fun rb _rb' => ptsToUninit rb.x0 size ∗ heapPost

theorem dropInPlaceSpec_frameX16 (size : Nat) (liveRep : BitVec 64 → SepProp)
    (heapPre heapPost : SepProp) (stackNeed : Nat := 0) :
    (dropInPlaceSpec size liveRep heapPre heapPost stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem dropInPlaceSpec_frameX30 (size : Nat) (liveRep : BitVec 64 → SepProp)
    (heapPre heapPost : SepProp) (stackNeed : Nat := 0) :
    (dropInPlaceSpec size liveRep heapPre heapPost stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- Specialized `dropInPlaceSpec` for trivial no-drop types (`heapPre = emp`, `heapPost = emp`). -/
def drop_noop_spec (size : Nat) (liveRep : BitVec 64 → SepProp) (stackNeed : Nat := 0) : AbiSpec :=
  dropInPlaceSpec size liveRep emp emp stackNeed

theorem drop_noop_spec_frameX16 (size : Nat) (liveRep : BitVec 64 → SepProp)
    (stackNeed : Nat := 0) :
    (drop_noop_spec size liveRep stackNeed).FrameX16 :=
  dropInPlaceSpec_frameX16 size liveRep emp emp stackNeed

theorem drop_noop_spec_frameX30 (size : Nat) (liveRep : BitVec 64 → SepProp)
    (stackNeed : Nat := 0) :
    (drop_noop_spec size liveRep stackNeed).FrameX30 :=
  dropInPlaceSpec_frameX30 size liveRep emp emp stackNeed

/-- Verify a 1-instruction `RET` (`0xd65f03c0#32`) `drop_in_place` stub against `drop_noop_spec`
    whenever `liveRep addr ⊢ |==> ptsToUninit addr size`. -/
theorem drop_noop_ret_ok {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement}
    {size : Nat} {liveRep : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hbnd : 4 ≤ atom.bytes.length := by decide)
    (hnorel : relocSiteAt atom.relocs 0 = none := by decide)
    (halign : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes 0) = some (.ret Reg.lr) := by decide)
    (hreclaim : ∀ addr, liveRep addr ⊢ |==> ptsToUninit addr size) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx (drop_noop_spec size liveRep 0) := by
  apply AbiCallOk.of_exact_stack
  intro rb _hsp
  dsimp only [drop_noop_spec, dropInPlaceSpec]
  rw [eq_atomAddr_add_zero (pl.atomAddr atom.id)]
  refine step_atom_pure_noReloc hctx (by decide) hbnd hnorel halign hdec rfl ?_
  refine Reaches.ret (Q := fun _ => StackBelow rb.sp 0 ∗ (ptsToUninit rb.x0 size ∗ emp))
    rfl (CalleeSavedPreserved.refl rb) ?_
  rw [sepConj_emp, sepConj_emp]
  refine Entails.trans (sepConj_elim_right ctx _) ?_
  have hperm :
      (regsOwn rb ∗ StackBelow rb.sp 0 ∗ ptsToUninit rb.x0 size) =
      ((regsOwn rb ∗ StackBelow rb.sp 0) ∗ ptsToUninit rb.x0 size) := by ac_rfl
  have hperm0 :
      (regsOwn rb ∗ StackBelow rb.sp 0 ∗ liveRep rb.x0) =
      ((regsOwn rb ∗ StackBelow rb.sp 0) ∗ liveRep rb.x0) := by ac_rfl
  rw [hperm0, hperm]
  exact Entails.trans
    (sepConj_mono_right (regsOwn rb ∗ StackBelow rb.sp 0) (hreclaim rb.x0))
    (bupd_frame_l (regsOwn rb ∗ StackBelow rb.sp 0) (ptsToUninit rb.x0 size))

/-- Ready-to-use `drop_in_place<Option<Vec<u8>>>` `AbiSpec` over `NicheOptionVecPtrAt`. -/
def drop_option_vec_spec (heapInv : SepProp)
    (block : BitVec 64 → Nat → SepProp)
    (opt : Option (List (BitVec 8))) (stackNeed : Nat := 0) : AbiSpec :=
  dropInPlaceSpec 24 (fun addr => NicheOptionVecPtrAt block addr opt) heapInv heapInv stackNeed

theorem drop_option_vec_spec_frameX16 (heapInv : SepProp)
    (block : BitVec 64 → Nat → SepProp)
    (opt : Option (List (BitVec 8))) (stackNeed : Nat := 0) :
    (drop_option_vec_spec heapInv block opt stackNeed).FrameX16 :=
  dropInPlaceSpec_frameX16 24 (fun addr => NicheOptionVecPtrAt block addr opt) heapInv heapInv stackNeed

theorem drop_option_vec_spec_frameX30 (heapInv : SepProp)
    (block : BitVec 64 → Nat → SepProp)
    (opt : Option (List (BitVec 8))) (stackNeed : Nat := 0) :
    (drop_option_vec_spec heapInv block opt stackNeed).FrameX30 :=
  dropInPlaceSpec_frameX30 24 (fun addr => NicheOptionVecPtrAt block addr opt) heapInv heapInv stackNeed

/-! ## 6. PC-Relative `.rodata` Jump-Table Dispatch (`checkJumpTableTargets`, `step_br_table_in_ctx`, `sym_br_table`) -/

/-- Decode the `idx`-th jump-table entry (`entryBytes ∈ {1, 2, 4}`) from `tableAtom.bytes` at
    `tableOff + entryBytes * idx` as a 64-bit word (`signExtend 64` when `signed = true`,
    `zeroExtend 64` when `signed = false`). -/
def readJumpTableEntry (tableAtom : ObjDataAtom) (tableOff entryBytes : Nat)
    (signed : Bool) (idx : Nat) : Option (BitVec 64) :=
  let pos := tableOff + entryBytes * idx
  if pos + entryBytes ≤ tableAtom.bytes.length then
    match entryBytes with
    | 1 =>
      let b := tableAtom.bytes.getD pos 0#8
      some (if signed then b.signExtend 64 else b.zeroExtend 64)
    | 2 =>
      let h := Arm64.word16OfBytesLE tableAtom.bytes pos
      some (if signed then h.signExtend 64 else h.zeroExtend 64)
    | 4 =>
      let w := Arm64.word32OfBytesLE tableAtom.bytes pos
      some (if signed then w.signExtend 64 else w.zeroExtend 64)
    | _ => none
  else
    none

/-- Verify in `O(|tableAtom.relocs|)` (`O(1)` when `relocs = []`) that no data relocation in
    `tableAtom` overlaps `[off, off + len)`. -/
def checkRangeNoDataReloc (tableAtom : ObjDataAtom) (off len : Nat) : Bool :=
  tableAtom.relocs.all fun r =>
    let w := match r.kind with
      | .abs64 => 8
      | .abs32 => 4
      | _      => 8
    decide (r.offset + w ≤ off ∨ off + len ≤ r.offset)

/-- Validate each expected intra-atom target offset in `expectedOffs` from index `idx`. -/
def checkJumpTableEntries (codeLen : Nat) (tableAtom : ObjDataAtom)
    (tableOff entryBytes : Nat) (signed : Bool) (anchorOff : Nat) :
    Nat → List Nat → Bool
  | _, [] => true
  | idx, targetOff :: rest =>
    (targetOff % 4 == 0) &&
    decide (targetOff + 4 ≤ codeLen) &&
    (match readJumpTableEntry tableAtom tableOff entryBytes signed idx with
     | some entryVal =>
       ((BitVec.ofNat 64 anchorOff + (entryVal <<< 2)) == BitVec.ofNat 64 targetOff) &&
       checkJumpTableEntries codeLen tableAtom tableOff entryBytes signed anchorOff (idx + 1) rest
     | none => false)

/-- Placement-independent `.rodata` jump-table validator (`O(1)` by `decide` on concrete atoms):
    checks `entryBytes ∈ {1, 2, 4}`, `tableAtom` bounds and relocation-freedom across the table
    slice, 4-byte alignment and in-bounds `[0, codeAtom.bytes.length - 4]` of every target offset
    in `expectedOffs`, and `(BitVec.ofNat 64 anchorOff + (entryVal <<< 2)) = BitVec.ofNat 64 expectedOffs[idx]`
    for every `idx < expectedOffs.length`. -/
def checkJumpTableTargets (codeAtom : CodeAtom) (tableAtom : ObjDataAtom)
    (tableOff entryBytes : Nat) (signed : Bool) (anchorOff : Nat)
    (expectedOffs : List Nat) : Bool :=
  (entryBytes == 1 || entryBytes == 2 || entryBytes == 4) &&
  (tableAtom.bytes.length == tableAtom.size) &&
  decide (tableOff + entryBytes * expectedOffs.length ≤ tableAtom.size) &&
  checkRangeNoDataReloc tableAtom tableOff (entryBytes * expectedOffs.length) &&
  (anchorOff % 4 == 0) &&
  decide (anchorOff ≤ codeAtom.bytes.length) &&
  checkJumpTableEntries codeAtom.bytes.length tableAtom tableOff entryBytes signed anchorOff 0 expectedOffs

private theorem checkJumpTableEntries_get {codeLen : Nat} {tableAtom : ObjDataAtom}
    {tableOff entryBytes anchorOff : Nat} {signed : Bool} :
    ∀ {startIdx k : Nat} {offs : List Nat} (hk : k < offs.length),
      checkJumpTableEntries codeLen tableAtom tableOff entryBytes signed anchorOff startIdx offs = true →
      ∃ entryVal,
        readJumpTableEntry tableAtom tableOff entryBytes signed (startIdx + k) = some entryVal ∧
        (offs[k]'hk) % 4 = 0 ∧
        (offs[k]'hk) + 4 ≤ codeLen ∧
        BitVec.ofNat 64 anchorOff + (entryVal <<< 2) = BitVec.ofNat 64 (offs[k]'hk)
  | _, _, [], hk, _ => nomatch hk
  | startIdx, 0, targetOff :: rest, _hk, hok => by
    unfold checkJumpTableEntries at hok
    simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hok
    obtain ⟨⟨halign, hbnd⟩, hmatch⟩ := hok
    cases he : readJumpTableEntry tableAtom tableOff entryBytes signed startIdx with
    | none => rw [he] at hmatch; cases hmatch
    | some entryVal =>
      rw [he] at hmatch
      simp only [Bool.and_eq_true, beq_iff_eq] at hmatch
      rw [Nat.add_zero]
      exact ⟨entryVal, rfl, halign, hbnd, hmatch.1⟩
  | startIdx, k + 1, targetOff :: rest, hk, hok => by
    unfold checkJumpTableEntries at hok
    simp only [Bool.and_eq_true] at hok
    obtain ⟨_, hmatch⟩ := hok
    cases he : readJumpTableEntry tableAtom tableOff entryBytes signed startIdx with
    | none => rw [he] at hmatch; cases hmatch
    | some entryVal =>
      rw [he] at hmatch
      simp only [Bool.and_eq_true] at hmatch
      have hk' : k < rest.length := Nat.lt_of_succ_lt_succ hk
      have hih := checkJumpTableEntries_get hk' hmatch.2
      have hadd : startIdx + 1 + k = startIdx + (k + 1) := by omega
      rw [hadd] at hih
      exact hih

/-- Extract the validated entry value, instruction alignment/bounds, and placement-independent
    target address equation for index `idx < expectedOffs.length`. -/
theorem checkJumpTableTargets_entry {codeAtom : CodeAtom} {tableAtom : ObjDataAtom}
    {tableOff entryBytes anchorOff idx : Nat} {signed : Bool} {expectedOffs : List Nat}
    (htable : checkJumpTableTargets codeAtom tableAtom tableOff entryBytes signed anchorOff expectedOffs = true)
    (hidx : idx < expectedOffs.length) :
    ∃ entryVal,
      readJumpTableEntry tableAtom tableOff entryBytes signed idx = some entryVal ∧
      (expectedOffs[idx]'hidx) % 4 = 0 ∧
      (expectedOffs[idx]'hidx) + 4 ≤ codeAtom.bytes.length ∧
      (∀ pl : LinkPlacement,
        (pl.atomAddr codeAtom.id + BitVec.ofNat 64 anchorOff) + (entryVal <<< 2) =
          pl.atomAddr codeAtom.id + BitVec.ofNat 64 (expectedOffs[idx]'hidx)) := by
  unfold checkJumpTableTargets at htable
  simp only [Bool.and_eq_true] at htable
  obtain ⟨_, hentries⟩ := htable
  obtain ⟨entryVal, hread, halign, hbnd, hbv⟩ := checkJumpTableEntries_get hidx hentries
  rw [Nat.zero_add] at hread
  refine ⟨entryVal, hread, halign, hbnd, fun pl => ?_⟩
  rw [BitVec.add_assoc, hbv]

/-- **PC-relative `.rodata` jump-table `Instr.br` step rule (`step_br_table_in_ctx`)**:
    steps `Instr.br rn` at `pc = pl.atomAddr codeAtom.id + brOff` when
    `rb.readXReg rn = (pl.atomAddr codeAtom.id + anchorOff) + (entryVal <<< 2)` and
    `idx < expectedOffs.length`, reducing the `Reaches` goal cleanly to
    `Reaches onExit (pl.atomAddr codeAtom.id + BitVec.ofNat 64 expectedOffs[idx]) (ctx ∗ regsOwn rb ∗ R) post`. -/
theorem step_br_table_in_ctx {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {codeAtom : CodeAtom} {tableAtom : ObjDataAtom} {pl : LinkPlacement}
    {brOff tableOff entryBytes anchorOff idx : Nat} {signed : Bool}
    {expectedOffs : List Nat}
    {rb : MachineRegs} {entryVal : BitVec 64}
    {post : BitVec 64 → SepProp}
    (rn : Reg)
    (hcode : ctx ⊢ CodeAtomLoaded codeAtom pl)
    (htable : checkJumpTableTargets codeAtom tableAtom tableOff entryBytes signed anchorOff expectedOffs = true := by decide)
    (hbr_align : brOff % 4 = 0 := by decide)
    (hbr_bound : brOff + 4 ≤ codeAtom.bytes.length := by decide)
    (hbr_norel : relocSiteAt codeAtom.relocs brOff = none := by decide)
    (halign_atom : Nat.max codeAtom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE codeAtom.bytes brOff) = some (.br rn) := by decide)
    (hidx : idx < expectedOffs.length)
    (hentry : readJumpTableEntry tableAtom tableOff entryBytes signed idx = some entryVal)
    (hrn : rb.readXReg rn = (pl.atomAddr codeAtom.id + BitVec.ofNat 64 anchorOff) + (entryVal <<< 2))
    (hcont : Reaches onExit
      (pl.atomAddr codeAtom.id + BitVec.ofNat 64 (expectedOffs[idx]'hidx))
      (ctx ∗ regsOwn rb ∗ R) post) :
    Reaches onExit (pl.atomAddr codeAtom.id + BitVec.ofNat 64 brOff)
      (ctx ∗ regsOwn rb ∗ R) post := by
  obtain ⟨entryVal', hread', _, _, htarget⟩ := checkJumpTableTargets_entry htable hidx
  rw [hentry] at hread'
  injection hread' with heq_ev
  subst heq_ev
  have heval : evalPureInstr? (pl.atomAddr codeAtom.id + BitVec.ofNat 64 brOff) (.br rn) rb =
      some (pl.atomAddr codeAtom.id + BitVec.ofNat 64 (expectedOffs[idx]'hidx), rb) := by
    change some (rb.readReg64 rn, rb) = _
    change some (rb.readXReg rn, rb) = _
    rw [hrn, htarget pl]
  exact step_atom_pure_noReloc hcode hbr_align hbr_bound hbr_norel halign_atom hdec heval hcont

/-- Split a bounded 64-bit jump-table index `idxWord.toNat < n` into `0#64` vs successor cases. -/
theorem bv64_lt_succ_iff {x : BitVec 64} {n : Nat} (hn : n < 2 ^ 64) :
    x.toNat < n + 1 ↔ x.toNat < n ∨ x = BitVec.ofNat 64 n := by
  constructor
  · intro hlt
    by_cases h : x.toNat < n
    · exact Or.inl h
    · right
      have heq : x.toNat = n := by omega
      apply BitVec.eq_of_toNat_eq
      rw [heq, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hn]
  · rintro (h | rfl)
    · omega
    · rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hn]
      omega

theorem bv64_lt_zero_false {x : BitVec 64} (h : x.toNat < 0) : False :=
  Nat.not_lt_zero x.toNat h

theorem canon_atomAddr_add_add (base c1 c2 : BitVec 64) (off : Nat)
    (h : ((c1 + c2) == BitVec.ofNat 64 off) = true) :
    (base + c1) + c2 = base + BitVec.ofNat 64 off := by
  have hc : c1 + c2 = BitVec.ofNat 64 off := eq_of_beq h
  rw [BitVec.add_assoc, hc]

theorem canon_atomAddr_add_sub (base c1 c2 : BitVec 64) (off : Nat)
    (h : ((c1 - c2) == BitVec.ofNat 64 off) = true) :
    (base + c1) - c2 = base + BitVec.ofNat 64 off := by
  have hc : c1 - c2 = BitVec.ofNat 64 off := eq_of_beq h
  have hsub : (base + c1) - c2 = base + (c1 - c2) := by
    rw [BitVec.sub_eq_add_neg, BitVec.sub_eq_add_neg, BitVec.add_assoc]
  rw [hsub, hc]

section JumpTableTactics

open Lean Meta Elab Tactic

/-- Canonicalize nested `(pl.atomAddr id + c1) ± c2` PC expressions produced by `ADR + ADD + BR`
    into `pl.atomAddr id + BitVec.ofNat 64 targetOff` so subsequent `sym_step` calls match. -/
meta def canonNestedAtomPc (g : MVarId) : TacticM MVarId := g.withContext do
  let goalTy ← instantiateMVars (← g.getType)
  if !goalTy.isAppOfArity ``Reaches 4 then
    return g
  let pcExpr := (goalTy.getArg! 1).cleanupAnnotations
  if let some (lhsRaw, c2Raw) := Carbon.SepTacImpl.asBv64Add? pcExpr then
    let lhs := lhsRaw.cleanupAnnotations
    if let some (baseRaw, c1Raw) := Carbon.SepTacImpl.asBv64Add? lhs then
      if (baseRaw.cleanupAnnotations).isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 then
        if let some v1 ← Carbon.SymExecImpl.evalClosedBitVecNat? 64 c1Raw then
          if let some v2 ← Carbon.SymExecImpl.evalClosedBitVecNat? 64 c2Raw then
            let off := (v1 + v2).toNat
            let hBool := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true)
            let hEq := mkApp5 (mkConst ``canon_atomAddr_add_add) baseRaw c1Raw c2Raw (mkNatLit off) hBool
            let r ← g.rewrite goalTy hEq
            return (← g.replaceTargetEq r.eNew r.eqProof)
  if pcExpr.isAppOfArity ``HSub.hSub 6 then
    let lhs := (pcExpr.getArg! 4).cleanupAnnotations
    let c2Raw := pcExpr.getArg! 5
    if let some (baseRaw, c1Raw) := Carbon.SepTacImpl.asBv64Add? lhs then
      if (baseRaw.cleanupAnnotations).isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 then
        if let some v1 ← Carbon.SymExecImpl.evalClosedBitVecNat? 64 c1Raw then
          if let some v2 ← Carbon.SymExecImpl.evalClosedBitVecNat? 64 c2Raw then
            let off := (v1 - v2).toNat
            let hBool := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true)
            let hEq := mkApp5 (mkConst ``canon_atomAddr_add_sub) baseRaw c1Raw c2Raw (mkNatLit off) hBool
            let r ← g.rewrite goalTy hEq
            return (← g.replaceTargetEq r.eNew r.eqProof)
  return g

/-- Recursively split `hlt : x.toNat < n` into `n` ordered subgoals `x = 0#64 .. (n - 1)#64`. -/
meta partial def splitBv64BoundGoals (g : MVarId) (xExpr hLtExpr : Expr) (n : Nat) :
    TacticM (List MVarId) := g.withContext do
  if n == 0 then
    let gTy ← g.getType
    let pf ← mkFalseElim gTy (mkApp2 (mkConst ``bv64_lt_zero_false) xExpr hLtExpr)
    g.assign pf
    return []
  else
    let k := n - 1
    let pow64 : Nat := 18446744073709551616
    unless k < pow64 do
      throwError "case_br_table: bound {n} exceeds 2 ^ 64"
    let hkProof ← mkDecideProof
      (← mkAppM ``LT.lt #[mkNatLit k, mkNatLit pow64])
    let hOr := mkApp4 (mkConst ``Iff.mp)
      (← mkAppM ``LT.lt #[← mkAppM ``BitVec.toNat #[xExpr], mkNatLit n])
      (← mkAppM ``Or #[
        ← mkAppM ``LT.lt #[← mkAppM ``BitVec.toNat #[xExpr], mkNatLit k],
        ← mkEq xExpr (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit k))])
      (mkApp3 (mkConst ``bv64_lt_succ_iff) xExpr (mkNatLit k) hkProof)
      hLtExpr
    let gTy ← g.getType
    let ltKTy ← mkAppM ``LT.lt #[← mkAppM ``BitVec.toNat #[xExpr], mkNatLit k]
    let eqKTy ← mkEq xExpr (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit k))
    let mLeft ← mkFreshExprSyntheticOpaqueMVar (← mkArrow ltKTy gTy)
    let mRight ← mkFreshExprSyntheticOpaqueMVar (← mkArrow eqKTy gTy)
    g.assign (← mkAppOptM ``Or.elim #[ltKTy, eqKTy, gTy, hOr, mLeft, mRight])
    let (fLt, gLeft) ← mLeft.mvarId!.intro `_hlt_sub
    let prefixGoals ← splitBv64BoundGoals gLeft xExpr (mkFVar fLt) k
    let (fEq, gRight0) ← mRight.mvarId!.intro `hidx_eq
    let gRight ← (do
      if xExpr.isFVar then
        try subst gRight0 fEq catch _ => Pure.pure gRight0
      else
        let r ← gRight0.rewrite (← gRight0.getType) (mkFVar fEq)
        let gR ← gRight0.replaceTargetEq r.eNew r.eqProof
        Pure.pure gR)
    return prefixGoals ++ [gRight]

/-- Step instructions in `g` up to and including the first `Instr.br` (`BR xTarget`) instruction
    (bounded by `maxSteps` to guarantee termination). -/
meta def stepUntilAfterBr (g0 : MVarId) (maxSteps : Nat := 16) : TacticM MVarId := do
  let mut g := g0
  for _ in [0 : maxSteps] do
    let isAtBr ← g.withContext do
      let goalTy ← instantiateMVars (← g.getType)
      if !goalTy.isAppOfArity ``Reaches 4 then
        return false
      let pcExpr := goalTy.getArg! 1
      let P := goalTy.getArg! 2
      let flat ← Carbon.flattenSepConj P
      if let some (_, atomIdExpr, curOff, _) ← Carbon.SymExecImpl.parseAtomPc? pcExpr then
        let mut foundAtom? : Option Expr := none
        for a in flat.atoms do
          if let some ca ← Carbon.SymExecImpl.findCodeAtomInExpr? a atomIdExpr then
            foundAtom? := some ca
            break
        if foundAtom?.isNone then
          for decl in (← getLCtx) do
            if !decl.isImplementationDetail then
              if let some ca ← Carbon.SymExecImpl.findCodeAtomInExpr? decl.type atomIdExpr then
                foundAtom? := some ca
                break
        if let some atomExpr := foundAtom? then
          let bytesExpr := mkApp (mkConst ``ObjLink.CodeAtom.bytes) atomExpr
          let w0 := mkApp2 (mkConst ``Arm64.word32OfBytesLE) bytesExpr (mkNatLit curOff)
          let decW ← whnf (mkApp (mkConst ``Arm64.decode) w0)
          if decW.isAppOfArity ``Option.some 2 then
            let inst := (decW.getArg! 1).cleanupAnnotations
            return inst.isAppOfArity ``Arm64.Instr.br 1
        return false
      else
        return false
    g ← Carbon.SymExecImpl.symStepCore g
    if isAtBr then
      return (← canonNestedAtomPc g)
  throwError "sym_br_table: did not reach an `Instr.br` (`BR`) instruction within {maxSteps} steps"

/-- `case_br_table <idx> <hLt>` splits a bounded 64-bit jump-table index `<idx> : BitVec 64`
    using `<hLt> : <idx>.toNat < N` (where `N` reduces to a closed `Nat` literal) into `N` ordered
    subgoals with `<idx> = 0#64`, `<idx> = 1#64`, ..., `<idx> = (N - 1)#64` substituted in place.

    If `<hLt>` is in `BitVec.ult <idx> (N#64) = true` form from `sym_branch`, convert it to
    `<idx>.toNat < N` first (e.g. via `BitVec.ult_iff_toNat_lt` / `omega`). -/
syntax (name := caseBrTableTac) "case_br_table" ppSpace colGt term:max ppSpace colGt term:max : tactic

/-- Tactic elaborator for `case_br_table`. -/
@[tactic caseBrTableTac]
meta def evalCaseBrTable : Tactic := fun stx => withRef stx <| withMainContext do
  let `(tactic| case_br_table $xStx $hStx) := stx
    | throwUnsupportedSyntax
  let g ← getMainGoal
  let bv64Ty := mkApp (mkConst ``BitVec) (mkNatLit 64)
  let xExpr ← elabTermEnsuringType xStx bv64Ty
  let hExpr ← elabTerm hStx none
  let hTyRaw := (← instantiateMVars (← inferType hExpr)).cleanupAnnotations
  let hTy ← if hTyRaw.isAppOfArity ``LT.lt 4 then Pure.pure hTyRaw else whnf hTyRaw
  unless hTy.isAppOfArity ``LT.lt 4 do
    throwError "case_br_table: expected `{hStx}` to have type `<idx>.toNat < <N>`, got:\n  {hTyRaw}"
  let nExpr := hTy.getArg! 3
  let some n ← Carbon.SymExecImpl.evalClosedNat? nExpr
    | throwError "case_br_table: upper bound `{nExpr}` is not a closed `Nat` literal"
  let gs ← splitBv64BoundGoals g xExpr hExpr n
  replaceMainGoal gs

/-- `sym_br_table` steps a `Reaches` goal through a PC-relative `.rodata` jump-table dispatch
    (`ADRP` + `ADD :lo12:` + `LDRB`/`LDRSB`/`LDRH`/`LDRSH`/`LDRSW` + `ADR` + `ADD ..., lsl #2` + `BR`)
    when the table index is already concrete, canonicalizing the post-`BR` PC to
    `pl.atomAddr codeAtom.id + armOff#64`. Requires `CodeAtomLoaded codeAtom pl` and the jump
    table's `RODataAtomLoaded tableAtom pl` in the spatial precondition. -/
syntax (name := symBrTableUnitTac) "sym_br_table" : tactic

/-- `sym_br_table <idx> <hLt>` splits `<hLt> : <idx>.toNat < N` (`N` a closed `Nat` literal) into
    `N` ordered arm subgoals (`0 .. N - 1`) and steps each arm through the `.rodata` table load,
    PC-relative target calculation, and `BR` instruction to `pl.atomAddr codeAtom.id + armOff#64`.
    Requires both `CodeAtomLoaded codeAtom pl` and `RODataAtomLoaded tableAtom pl` in the spatial
    precondition. -/
syntax (name := symBrTableBoundTac) "sym_br_table" ppSpace colGt term:max ppSpace colGt term:max : tactic

/-- Tactic elaborator for `sym_br_table`. -/
@[tactic symBrTableUnitTac, tactic symBrTableBoundTac]
meta def evalSymBrTable : Tactic := fun stx => withRef stx <| withMainContext do
  match stx with
  | `(tactic| sym_br_table $xStx $hStx) =>
    let g ← getMainGoal
    let bv64Ty := mkApp (mkConst ``BitVec) (mkNatLit 64)
    let xExpr ← elabTermEnsuringType xStx bv64Ty
    let hExpr ← elabTerm hStx none
    let hTyRaw := (← instantiateMVars (← inferType hExpr)).cleanupAnnotations
    let hTy ← if hTyRaw.isAppOfArity ``LT.lt 4 then Pure.pure hTyRaw else whnf hTyRaw
    unless hTy.isAppOfArity ``LT.lt 4 do
      throwError "sym_br_table: expected `{hStx}` to have type `<idx>.toNat < <N>`, got:\n  {hTyRaw}"
    let nExpr := hTy.getArg! 3
    let some n ← Carbon.SymExecImpl.evalClosedNat? nExpr
      | throwError "sym_br_table: upper bound `{nExpr}` is not a closed `Nat` literal"
    let caseGoals ← splitBv64BoundGoals g xExpr hExpr n
    let mut outGoals : List MVarId := []
    for cg in caseGoals do
      let stepped ← stepUntilAfterBr cg
      outGoals := outGoals ++ [stepped]
    replaceMainGoal outGoals
  | `(tactic| sym_br_table) =>
    let g ← getMainGoal
    let g' ← stepUntilAfterBr g
    replaceMainGoal [g']
  | _ => throwUnsupportedSyntax

end JumpTableTactics

end Carbon.ABI.Rust

end
