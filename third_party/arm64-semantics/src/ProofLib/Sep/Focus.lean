/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Bytes
public import ProofLib.Logic.Hoare
public import ProofLib.Sep.Tactics
public meta import Lean
public meta import ProofLib.Pure.Bytes
public meta import ProofLib.Logic.Hoare
public meta import ProofLib.Sep.Tactics

/-!
# Struct Byte-Slice Zipper & AC Wand Reframing (`ProofLib.Sep.Focus`)

Provides spatial byte-slice focusing/unfocusing combinators (`PtsToZipper`, `PtsToFocusedRest`,
`ptsTo_focus_ro`, `ptsTo_focus_rw`, `ptsTo_focus_slice`) and `O(n log n)` reflection-backed
interactive tactics (`ptsTo_focus`, `ptsTo_unfocus`, `reframe_wand_ac`) over both `Reaches` and
`Entails` goals.
-/

public section

namespace Carbon

/-! ## Pure `readSlice` / `writeSlice` & Pointer-Offset Bridge Lemmas -/

/-- Reading an exact-length byte slice from offset `0` via `readSlice` returns the full list unchanged. -/
theorem focus_readSlice_zero_exact {a : List (BitVec 8)} {len : Nat}
    (h : a.length = len) :
    Carbon.Pure.readSlice a 0 len = a := by
  subst h
  unfold Carbon.Pure.readSlice
  simp

/-- Simplify `readSlice` over an appended byte buffer `a ++ b` when the slice lies wholly inside `a`. -/
theorem focus_readSlice_append_left {a b : List (BitVec 8)} {off len : Nat}
    (h : off + len ≤ a.length) :
    Carbon.Pure.readSlice (a ++ b) off len = Carbon.Pure.readSlice a off len := by
  unfold Carbon.Pure.readSlice
  rw [List.drop_append_of_le_length (by omega),
      List.take_append_of_le_length (by simp; omega)]

/-- Simplify `readSlice` over an appended byte buffer `a ++ b` when the slice starts inside `b`. -/
theorem focus_readSlice_append_right {a b : List (BitVec 8)} {off len : Nat}
    (h : a.length ≤ off) :
    Carbon.Pure.readSlice (a ++ b) off len = Carbon.Pure.readSlice b (off - a.length) len := by
  unfold Carbon.Pure.readSlice
  rw [List.drop_append, List.drop_eq_nil_of_le h, List.nil_append]

/-- Overwriting a byte buffer from offset `0` with an equal-length `patch` via `writeSlice` yields `patch`. -/
theorem writeSlice_zero_exact {a patch : List (BitVec 8)}
    (h : a.length = patch.length) :
    Carbon.Pure.writeSlice a 0 patch = patch := by
  unfold Carbon.Pure.writeSlice
  have hdrop : a.drop (0 + patch.length) = [] := by
    rw [Nat.zero_add, ← h, List.drop_length]
  rw [List.take_zero, List.nil_append, hdrop, List.append_nil]

/-- Push `writeSlice` into the left chunk `a` of `a ++ b` when the written window stays inside `a`. -/
theorem focus_writeSlice_append_left {a b patch : List (BitVec 8)} {off : Nat}
    (h : off + patch.length ≤ a.length) :
    Carbon.Pure.writeSlice (a ++ b) off patch = Carbon.Pure.writeSlice a off patch ++ b := by
  unfold Carbon.Pure.writeSlice
  rw [List.take_append_of_le_length (by omega), List.drop_append_of_le_length h]
  simp only [List.append_assoc]

/-- Push `writeSlice` into the right chunk `b` of `a ++ b` when the write offset is past `a`. -/
theorem focus_writeSlice_append_right {a b patch : List (BitVec 8)} {off : Nat}
    (h : a.length ≤ off) :
    Carbon.Pure.writeSlice (a ++ b) off patch =
      a ++ Carbon.Pure.writeSlice b (off - a.length) patch := by
  unfold Carbon.Pure.writeSlice
  rw [List.take_append, List.take_of_length_le h,
      List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append]
  have hsub : off + patch.length - a.length = off - a.length + patch.length := by omega
  rw [hsub]
  simp only [List.append_assoc]

/-- Writing back the exact slice returned by `readSlice` via `writeSlice` leaves `bs` unchanged. -/
theorem writeSlice_readSlice_self {bs : List (BitVec 8)} {off len : Nat}
    (h : off + len ≤ bs.length) :
    Carbon.Pure.writeSlice bs off (Carbon.Pure.readSlice bs off len) = bs := by
  unfold Carbon.Pure.writeSlice
  rw [Carbon.Pure.readSlice_length h]
  exact (Carbon.Pure.split_slice_three h).symm

/-- Combine two successive `Nat` byte offsets added to a 64-bit base pointer. -/
theorem focus_addr_add_assoc (base : BitVec 64) (a b : Nat) :
    (base + BitVec.ofNat 64 a) + BitVec.ofNat 64 b = base + BitVec.ofNat 64 (a + b) := by
  rw [BitVec.add_assoc, BitVec.ofNat_add]

/-- Rewrite a 64-bit base address as `base + 0` when matching zero-offset byte slices. -/
theorem focus_addr_zero (base : BitVec 64) :
    base = base + BitVec.ofNat 64 0 :=
  (BitVec.add_zero base).symm

/-- Reassociate byte-list concatenation from right-nested `a ++ (b ++ c)` to `(a ++ b) ++ c`. -/
theorem focus_append_assoc_symm (a b c : List (BitVec 8)) :
    a ++ (b ++ c) = (a ++ b) ++ c :=
  (List.append_assoc a b c).symm

/-! ## Spatial Byte-Slice Zipper & Closing Rest Predicates -/

/-- Spatial byte-slice zipper over `[base, base + preBs.length + len + sufBs.length)` focused at
    `[base + off, base + off + len)` holding `midBs`: combines the prefix `preBs` at `base`,
    the focused slice `midBs` at `base + off`, and the suffix `sufBs` at `base + (off + len)`. -/
def PtsToZipper (base : BitVec 64) (dq : Dfrac) (preBs sufBs : List (BitVec 8))
    (off len : Nat) (midBs : List (BitVec 8)) : SepProp :=
  ⌜preBs.length = off ∧ midBs.length = len ∧ preBs.length + midBs.length + sufBs.length ≤ 2 ^ 64⌝ ∗
  ptsTo base dq preBs ∗
  ptsTo (base + BitVec.ofNat 64 off) dq midBs ∗
  ptsTo (base + BitVec.ofNat 64 (off + len)) dq sufBs

/-- Closing spatial rest left behind when focusing `[base + off, base + off + len)` out of
    `ptsTo base dq fullBs`: holds the prefix `[base, base + off)`, the suffix
    `[base + off + len, base + fullBs.length)`, and the slice/address-space bounds needed
    for side-condition-free recombination. -/
def PtsToFocusedRest (base : BitVec 64) (dq : Dfrac) (fullBs : List (BitVec 8))
    (off len : Nat) : SepProp :=
  ⌜off + len ≤ fullBs.length ∧ fullBs.length ≤ 2 ^ 64⌝ ∗
  ptsTo base dq (fullBs.take off) ∗
  ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))

/-- Read-only `.discarded` `PtsToZipper` is persistent (`SepPersistent`). -/
instance instSepPersistentPtsToZipper (base : BitVec 64) (preBs sufBs : List (BitVec 8))
    (off len : Nat) (midBs : List (BitVec 8)) :
    SepPersistent (PtsToZipper base .discarded preBs sufBs off len midBs) := by
  unfold PtsToZipper
  infer_instance

/-- Read-only `.discarded` `PtsToFocusedRest` closing context is persistent (`SepPersistent`). -/
instance instSepPersistentPtsToFocusedRest (base : BitVec 64) (fullBs : List (BitVec 8))
    (off len : Nat) :
    SepPersistent (PtsToFocusedRest base .discarded fullBs off len) := by
  unfold PtsToFocusedRest
  infer_instance

/-- Collapse a spatial byte-slice zipper `PtsToZipper` into a single contiguous `ptsTo` assertion. -/
theorem PtsToZipper_to_ptsTo {base : BitVec 64} {dq : Dfrac} {preBs sufBs : List (BitVec 8)}
    {off len : Nat} {midBs : List (BitVec 8)} :
    PtsToZipper base dq preBs sufBs off len midBs ⊢
      ptsTo base dq (preBs ++ midBs ++ sufBs) := by
  unfold PtsToZipper
  rw [pure_sepConj_left_iff]
  rintro ⟨hpre, hmid, h264⟩
  have h12 : preBs.length + midBs.length ≤ 2 ^ 64 := by omega
  have h123 : (preBs ++ midBs).length + sufBs.length ≤ 2 ^ 64 := by
    rw [List.length_append]
    exact h264
  rw [← sepConj_assoc, ← hpre, ← ptsTo_append h12]
  have hlen12 : (preBs ++ midBs).length = preBs.length + len := by
    rw [List.length_append, hmid]
  rw [← hlen12, ← ptsTo_append h123]
  exact Entails.rfl

/-- Equate a well-sized `PtsToZipper` with the contiguous `ptsTo` over `preBs ++ midBs ++ sufBs`. -/
theorem PtsToZipper_eq_ptsTo {base : BitVec 64} {dq : Dfrac} {preBs sufBs : List (BitVec 8)}
    {off len : Nat} {midBs : List (BitVec 8)}
    (hpre : preBs.length = off) (hmid : midBs.length = len) :
    PtsToZipper base dq preBs sufBs off len midBs =
      ptsTo base dq (preBs ++ midBs ++ sufBs) := by
  apply Entails.antisymm PtsToZipper_to_ptsTo
  have hlen_full : ptsTo base dq (preBs ++ midBs ++ sufBs) ⊢
      ⌜(preBs ++ midBs ++ sufBs).length ≤ 2 ^ 64⌝ :=
    ptsTo_length_le base dq (preBs ++ midBs ++ sufBs)
  refine Entails.trans (assert_pure_left hlen_full) ?_
  rw [pure_sepConj_left_iff]
  intro h264_raw
  have h264 : preBs.length + midBs.length + sufBs.length ≤ 2 ^ 64 := by
    simpa only [List.length_append] using h264_raw
  unfold PtsToZipper
  have hpure : ⌜preBs.length = off ∧ midBs.length = len ∧
      preBs.length + midBs.length + sufBs.length ≤ 2 ^ 64⌝ = (emp : SepProp) := by
    have hprop : (preBs.length = off ∧ midBs.length = len ∧
        preBs.length + midBs.length + sufBs.length ≤ 2 ^ 64) = True :=
      propext ⟨fun _ => trivial, fun _ => ⟨hpre, hmid, h264⟩⟩
    rw [hprop, pure_true]
  rw [hpure, emp_sepConj]
  have h123 : (preBs ++ midBs).length + sufBs.length ≤ 2 ^ 64 := by
    rw [List.length_append]; exact h264
  have h12 : preBs.length + midBs.length ≤ 2 ^ 64 := by omega
  rw [ptsTo_append h123, List.length_append, hpre, hmid, ptsTo_append h12, hpre, sepConj_assoc]
  exact Entails.rfl

/-- Split a contiguous `ptsTo base dq fullBs` into a `PtsToZipper` focused at byte window `[off, off + len)`. -/
theorem PtsToZipper_of_ptsTo {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)}
    {off len : Nat} (hbnd : off + len ≤ fullBs.length) :
    ptsTo base dq fullBs =
      PtsToZipper base dq (fullBs.take off) (fullBs.drop (off + len)) off len
        (Carbon.Pure.readSlice fullBs off len) := by
  have hpre : (fullBs.take off).length = off := by simp; omega
  have hmid : (Carbon.Pure.readSlice fullBs off len).length = len :=
    Carbon.Pure.readSlice_length hbnd
  rw [PtsToZipper_eq_ptsTo hpre hmid, ← Carbon.Pure.split_slice_three hbnd]

/-! ## Core Focus & Unfocus Equations (`ptsTo_focus_eq`, `ptsTo_unfocus_*`) -/

/-- Focus byte slice `[base + off, base + off + len)` out of `ptsTo base dq fullBs` for ANY
    permission `dq : Dfrac` without requiring a separate `fullBs.length ≤ 2 ^ 64` assumption. -/
theorem ptsTo_focus_eq {base addr : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)}
    {off len : Nat} (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + len ≤ fullBs.length) :
    ptsTo base dq fullBs =
      (ptsTo addr dq (Carbon.Pure.readSlice fullBs off len) ∗
       PtsToFocusedRest base dq fullBs off len) := by
  subst haddr
  apply Entails.antisymm
  · refine Entails.trans (assert_pure_left (ptsTo_length_le base dq fullBs)) ?_
    rw [pure_sepConj_left_iff]
    intro h264
    unfold PtsToFocusedRest
    have hpure : ⌜off + len ≤ fullBs.length ∧ fullBs.length ≤ 2 ^ 64⌝ = (emp : SepProp) := by
      have hprop : (off + len ≤ fullBs.length ∧ fullBs.length ≤ 2 ^ 64) = True :=
        propext ⟨fun _ => trivial, fun _ => ⟨hbnd, h264⟩⟩
      rw [hprop, pure_true]
    rw [hpure, emp_sepConj]
    have hsplit := Carbon.Pure.split_slice_three hbnd
    have hpre_len : (fullBs.take off).length = off := by simp; omega
    have hmid_len : (Carbon.Pure.readSlice fullBs off len).length = len :=
      Carbon.Pure.readSlice_length hbnd
    have hsuf_len : (fullBs.drop (off + len)).length = fullBs.length - (off + len) := by simp
    have h123 : (fullBs.take off ++ Carbon.Pure.readSlice fullBs off len).length +
        (fullBs.drop (off + len)).length ≤ 2 ^ 64 := by
      rw [List.length_append, hpre_len, hmid_len, hsuf_len]; omega
    have h12 : (fullBs.take off).length + (Carbon.Pure.readSlice fullBs off len).length ≤ 2 ^ 64 := by
      rw [hpre_len, hmid_len]; omega
    conv => lhs; rw [hsplit]
    rw [ptsTo_append h123, List.length_append, hpre_len, hmid_len, ptsTo_append h12, hpre_len]
    sep_perm
  · unfold PtsToFocusedRest
    rw [← sepConj_assoc,
        sepConj_comm (ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len))
          ⌜off + len ≤ fullBs.length ∧ fullBs.length ≤ 2 ^ 64⌝,
        sepConj_assoc, pure_sepConj_left_iff]
    rintro ⟨_, h264⟩
    have hpre_len : (fullBs.take off).length = off := by simp; omega
    have hmid_len : (Carbon.Pure.readSlice fullBs off len).length = len :=
      Carbon.Pure.readSlice_length hbnd
    have hsuf_len : (fullBs.drop (off + len)).length = fullBs.length - (off + len) := by simp
    have h12 : (fullBs.take off).length + (Carbon.Pure.readSlice fullBs off len).length ≤ 2 ^ 64 := by
      rw [hpre_len, hmid_len]; omega
    have h123 : (fullBs.take off ++ Carbon.Pure.readSlice fullBs off len).length +
        (fullBs.drop (off + len)).length ≤ 2 ^ 64 := by
      rw [List.length_append, hpre_len, hmid_len, hsuf_len]; omega
    have hperm :
        (ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len) ∗
         ptsTo base dq (fullBs.take off) ∗
         ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) =
        ((ptsTo base dq (fullBs.take off) ∗
          ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len)) ∗
         ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) := by
      sep_perm
    have hp1 :
        (ptsTo base dq (fullBs.take off) ∗
         ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len)) =
        ptsTo base dq (fullBs.take off ++ Carbon.Pure.readSlice fullBs off len) := by
      rw [ptsTo_append h12, hpre_len]
    have hp2 :
        (ptsTo base dq (fullBs.take off ++ Carbon.Pure.readSlice fullBs off len) ∗
         ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) =
        ptsTo base dq
          ((fullBs.take off ++ Carbon.Pure.readSlice fullBs off len) ++ fullBs.drop (off + len)) := by
      rw [ptsTo_append h123, List.length_append, hpre_len, hmid_len]
    rw [hperm, hp1, hp2, ← Carbon.Pure.split_slice_three hbnd]
    exact Entails.rfl

/-- Focus byte window `[addr, addr + len)` out of `ptsTo`, rewriting `readSlice fullBs off len` to `sliceBs`. -/
theorem ptsTo_focus_eq_simplified {base addr : BitVec 64} {dq : Dfrac}
    {fullBs sliceBs : List (BitVec 8)} {off len : Nat}
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + len ≤ fullBs.length)
    (hslice : Carbon.Pure.readSlice fullBs off len = sliceBs) :
    ptsTo base dq fullBs =
      (ptsTo addr dq sliceBs ∗ PtsToFocusedRest base dq fullBs off len) := by
  rw [← hslice]
  exact ptsTo_focus_eq haddr hbnd

/-- Recombine a read-only / unmodified focused slice with `PtsToFocusedRest` for ANY `dq : Dfrac`. -/
theorem ptsTo_unfocus_ro {base addr : BitVec 64} {dq : Dfrac}
    {fullBs sliceBs : List (BitVec 8)} {off len : Nat}
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hslice : sliceBs = Carbon.Pure.readSlice fullBs off len) :
    (ptsTo addr dq sliceBs ∗ PtsToFocusedRest base dq fullBs off len) ⊢
      ptsTo base dq fullBs := by
  subst haddr; subst hslice
  unfold PtsToFocusedRest
  rw [← sepConj_assoc,
      sepConj_comm (ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len))
        ⌜off + len ≤ fullBs.length ∧ fullBs.length ≤ 2 ^ 64⌝,
      sepConj_assoc, pure_sepConj_left_iff]
  rintro ⟨hbnd, h264⟩
  have hpre_len : (fullBs.take off).length = off := by simp; omega
  have hmid_len : (Carbon.Pure.readSlice fullBs off len).length = len :=
    Carbon.Pure.readSlice_length hbnd
  have hsuf_len : (fullBs.drop (off + len)).length = fullBs.length - (off + len) := by simp
  have h12 : (fullBs.take off).length + (Carbon.Pure.readSlice fullBs off len).length ≤ 2 ^ 64 := by
    rw [hpre_len, hmid_len]; omega
  have h123 : (fullBs.take off ++ Carbon.Pure.readSlice fullBs off len).length +
      (fullBs.drop (off + len)).length ≤ 2 ^ 64 := by
    rw [List.length_append, hpre_len, hmid_len, hsuf_len]; omega
  have hperm :
      (ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len) ∗
       ptsTo base dq (fullBs.take off) ∗
       ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) =
      ((ptsTo base dq (fullBs.take off) ∗
        ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len)) ∗
       ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) := by
    sep_perm
  have hp1 :
      (ptsTo base dq (fullBs.take off) ∗
       ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off len)) =
      ptsTo base dq (fullBs.take off ++ Carbon.Pure.readSlice fullBs off len) := by
    rw [ptsTo_append h12, hpre_len]
  have hp2 :
      (ptsTo base dq (fullBs.take off ++ Carbon.Pure.readSlice fullBs off len) ∗
       ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) =
      ptsTo base dq
        ((fullBs.take off ++ Carbon.Pure.readSlice fullBs off len) ++ fullBs.drop (off + len)) := by
    rw [ptsTo_append h123, List.length_append, hpre_len, hmid_len]
  rw [hperm, hp1, hp2, ← Carbon.Pure.split_slice_three hbnd]
  exact Entails.rfl

/-- Recombine a modified `patch` (`patch.length = len`) with `PtsToFocusedRest` into
    `ptsTo base dq outBs` where `writeSlice fullBs off patch = outBs`. -/
theorem ptsTo_unfocus_write {base addr : BitVec 64} {dq : Dfrac}
    {fullBs patch outBs : List (BitVec 8)} {off len : Nat}
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hlen : patch.length = len)
    (hout : Carbon.Pure.writeSlice fullBs off patch = outBs) :
    (ptsTo addr dq patch ∗ PtsToFocusedRest base dq fullBs off len) ⊢
      ptsTo base dq outBs := by
  subst haddr; subst hout
  unfold PtsToFocusedRest Carbon.Pure.writeSlice
  rw [← sepConj_assoc,
      sepConj_comm (ptsTo (base + BitVec.ofNat 64 off) dq patch)
        ⌜off + len ≤ fullBs.length ∧ fullBs.length ≤ 2 ^ 64⌝,
      sepConj_assoc, pure_sepConj_left_iff]
  rintro ⟨hbnd, h264⟩
  have hpre_len : (fullBs.take off).length = off := by simp; omega
  have hsuf_len : (fullBs.drop (off + len)).length = fullBs.length - (off + len) := by simp
  have h12 : (fullBs.take off).length + patch.length ≤ 2 ^ 64 := by
    rw [hpre_len, hlen]; omega
  have h123 : (fullBs.take off ++ patch).length + (fullBs.drop (off + len)).length ≤ 2 ^ 64 := by
    rw [List.length_append, hpre_len, hlen, hsuf_len]; omega
  have hperm :
      (ptsTo (base + BitVec.ofNat 64 off) dq patch ∗
       ptsTo base dq (fullBs.take off) ∗
       ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) =
      ((ptsTo base dq (fullBs.take off) ∗
        ptsTo (base + BitVec.ofNat 64 off) dq patch) ∗
       ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) := by
    sep_perm
  have hp1 :
      (ptsTo base dq (fullBs.take off) ∗ ptsTo (base + BitVec.ofNat 64 off) dq patch) =
      ptsTo base dq (fullBs.take off ++ patch) := by
    rw [ptsTo_append h12, hpre_len]
  have hp2 :
      (ptsTo base dq (fullBs.take off ++ patch) ∗
       ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) =
      ptsTo base dq ((fullBs.take off ++ patch) ++ fullBs.drop (off + len)) := by
    rw [ptsTo_append h123, List.length_append, hpre_len, hlen]
  rw [hperm, hp1, hp2, hlen]
  exact Entails.rfl

/-! ## Wand-Based Slice Focusing Lemmas (`ptsTo_focus_ro`, `ptsTo_focus_rw`, `ptsTo_focus_slice`) -/

/-- Focus `[addr, addr + len)` for read-only inspection under ANY permission `dq : Dfrac`
    (including `.discarded` and fractional permissions), returning a magic-wand closer back to
    `ptsTo base dq fullBs`. -/
theorem ptsTo_focus_ro {base addr : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)}
    {off len : Nat} (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + len ≤ fullBs.length) :
    ptsTo base dq fullBs ⊢
      ptsTo addr dq (Carbon.Pure.readSlice fullBs off len) ∗
      (ptsTo addr dq (Carbon.Pure.readSlice fullBs off len) -∗ ptsTo base dq fullBs) := by
  conv => lhs; rw [ptsTo_focus_eq haddr hbnd]
  apply sepConj_mono_right
  apply sepImp_intro
  rw [sepConj_comm]
  exact ptsTo_unfocus_ro haddr rfl

/-- Focus `[addr, addr + len)` for exclusive read/write access (`dq = .full`), returning a
    length-indexed magic-wand closer that writes any `len`-byte `patch` into `fullBs`. -/
theorem ptsTo_focus_rw {base addr : BitVec 64} {fullBs : List (BitVec 8)}
    {off len : Nat} (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + len ≤ fullBs.length) :
    ptsTo base .full fullBs ⊢
      ptsTo addr .full (Carbon.Pure.readSlice fullBs off len) ∗
      (∀ₛ patch, ⌜patch.length = len⌝ -∗
        ptsTo addr .full patch -∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs off patch)) := by
  conv => lhs; rw [ptsTo_focus_eq haddr hbnd]
  apply sepConj_mono_right
  apply sepForall_intro
  intro patch
  apply sepImp_intro
  rw [sepConj_comm, pure_sepConj_left_iff]
  intro hlen
  apply sepImp_intro
  rw [sepConj_comm]
  exact ptsTo_unfocus_write haddr hlen rfl

/-- Combined slice focusing lemma parameterized by arbitrary `dq : Dfrac`: yields the focused
    slice at `dq` plus a magic-wand closer updating `fullBs` when `patch.length = len ∧ dq = .full`. -/
theorem ptsTo_focus_slice {base addr : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)}
    {off len : Nat} (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + len ≤ fullBs.length) :
    ptsTo base dq fullBs ⊢
      ptsTo addr dq (Carbon.Pure.readSlice fullBs off len) ∗
      (∀ₛ patch, ⌜patch.length = len ∧ dq = .full⌝ -∗
        ptsTo addr .full patch -∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs off patch)) := by
  conv => lhs; rw [ptsTo_focus_eq haddr hbnd]
  apply sepConj_mono_right
  apply sepForall_intro
  intro patch
  apply sepImp_intro
  rw [sepConj_comm, pure_sepConj_left_iff]
  rintro ⟨hlen, rfl⟩
  apply sepImp_intro
  rw [sepConj_comm]
  exact ptsTo_unfocus_write haddr hlen rfl

/-! ## Magic-Wand Elimination & Monotonicity Helpers (`reframe_wand_ac`) -/

/-- Eliminate a magic wand (`-∗` / `sepImp`) producing a basic update `|==> B` given premise `A`. -/
theorem sepImp_bupd_mp (A B : SepProp) :
    ((A -∗ |==> B) ∗ A) ⊢ |==> B :=
  sepImp_mp A (|==> B)

/-- Eliminate a pure-guarded magic wand (`⌜φ⌝ -∗ A -∗ B` / `sepImp`) given `hφ : φ` and `A`. -/
theorem sepImp_pure_mp {φ : Prop} {A B : SepProp} (hφ : φ) :
    ((⌜φ⌝ -∗ A -∗ B) ∗ A) ⊢ B := by
  have hpure : ((⌜φ⌝ -∗ A -∗ B) ∗ (emp : SepProp)) ⊢ (A -∗ B) := by
    have htrue : (emp : SepProp) = ⌜φ⌝ := by
      have hp : φ = True := propext ⟨fun _ => trivial, fun _ => hφ⟩
      rw [hp, pure_true]
    rw [htrue]
    exact sepImp_mp ⌜φ⌝ (A -∗ B)
  rw [sepConj_emp] at hpure
  exact Entails.trans (sepConj_mono_left A hpure) (sepImp_mp A B)

/-- Eliminate a pure-guarded magic wand (`⌜φ⌝ -∗ A -∗ |==> B`) producing a basic update given `hφ : φ` and `A`. -/
theorem sepImp_pure_bupd_mp {φ : Prop} {A B : SepProp} (hφ : φ) :
    ((⌜φ⌝ -∗ A -∗ |==> B) ∗ A) ⊢ |==> B :=
  sepImp_pure_mp (B := |==> B) hφ

/-- Monotonicity of magic wand (`-∗` / `sepImp`): contravariant in the premise and covariant in the conclusion. -/
theorem focus_sepImp_mono {P1 P2 Q1 Q2 : SepProp} (hP : P2 ⊢ P1) (hQ : Q1 ⊢ Q2) :
    (P1 -∗ Q1) ⊢ (P2 -∗ Q2) := by
  apply sepImp_intro
  exact Entails.trans (sepConj_mono_right (P1 -∗ Q1) hP)
    (Entails.trans (sepImp_mp P1 Q1) hQ)

end Carbon

end

/-! ## `MetaM` Engines & Interactive Tactics (`ptsTo_focus`, `ptsTo_unfocus`, `reframe_wand_ac`) -/

@[expose] public meta section

namespace Carbon.FocusImpl

open Arm64 Lean Meta Elab Tactic

def bv8Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 8)
def bv64Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 64)
def listBv8Ty : Expr := mkApp (mkConst ``List [Level.zero]) bv8Ty

def mkBv64AddExpr (a b : Expr) : MetaM Expr :=
  mkAppM ``HAdd.hAdd #[a, b]

/-- Evaluate a closed `Nat` expression if possible. -/
partial def evalNatClosed? (e : Expr) : MetaM (Option Nat) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if let some n := SepTacImpl.asNatLitVal? c then
    return some n
  if c.isFVar then
    if let some val ← c.fvarId!.getValue? then
      return (← evalNatClosed? val)
  if !c.hasFVar && !c.hasMVar then
    let w ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) (whnf c)
    if let some n := w.rawNatLit? then
      return some n
    if w.isConstOf ``Nat.zero then
      return some 0
  return none

/-- Prove `(len, hLen : bs.length = len)` for byte-list chunk expressions without unfolding words. -/
partial def proveChunkByteLength? (bs : Expr) (fuel : Nat := 32) :
    MetaM (Option (Nat × Expr)) := do
  if fuel == 0 then return none
  let c := (← instantiateMVars bs).cleanupAnnotations
  if c.isAppOfArity ``List.nil 1 then
    return some (0, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit 0))
  if c.isAppOfArity ``List.cons 3 then
    let hd := c.getArg! 1
    let tl := c.getArg! 2
    if let some (tlLen, hTl) ← proveChunkByteLength? tl (fuel - 1) then
      let outLen := tlLen + 1
      let hCons := mkApp3 (mkConst ``List.length_cons [Level.zero]) bv8Ty hd tl
      let fSucc ← withLocalDeclD `n (mkConst ``Nat) fun n => do
        mkLambdaFVars #[n] (← mkAppM ``HAdd.hAdd #[n, mkNatLit 1])
      let hCong ← mkCongrArg fSucc hTl
      let hLit := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit outLen)
      let hEq ← mkEqTrans hCons (← mkEqTrans hCong hLit)
      return some (outLen, hEq)
  if c.isAppOfArity ``Arm64.leBytes16 1 then
    return some (2, mkApp (mkConst ``Carbon.Pure.leBytes16_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes32 1 then
    return some (4, mkApp (mkConst ``Carbon.Pure.leBytes32_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.Obj.bytesOfWordLE 1 then
    return some (4, mkApp (mkConst ``Carbon.Pure.bytesOfWordLE_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes64 1 then
    return some (8, mkApp (mkConst ``Carbon.Pure.leBytes64_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes128 1 then
    return some (16, mkApp (mkConst ``Carbon.Pure.leBytes128_length) (c.getArg! 0))
  if c.isAppOfArity ``List.replicate 3 then
    if let some n ← evalNatClosed? (c.getArg! 1) then
      let hRep := mkApp3 (mkConst ``List.length_replicate [Level.zero]) bv8Ty (mkNatLit n) (c.getArg! 2)
      return some (n, hRep)
  if c.isAppOfArity ``HAppend.hAppend 6 then
    let a := c.getArg! 4
    let b := c.getArg! 5
    if let some (la, ha) ← proveChunkByteLength? a (fuel - 1) then
      if let some (lb, hb) ← proveChunkByteLength? b (fuel - 1) then
        let outLen := la + lb
        let hApp := mkApp3 (mkConst ``List.length_append [Level.zero]) bv8Ty a b
        let fAdd ← withLocalDeclD `x (mkConst ``Nat) fun x =>
          withLocalDeclD `y (mkConst ``Nat) fun y => do
            mkLambdaFVars #[x, y] (← mkAppM ``HAdd.hAdd #[x, y])
        let h1 ← mkCongrArg (fAdd.app (mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty a)) hb
        let fAddR ← withLocalDeclD `x (mkConst ``Nat) fun x => do
          mkLambdaFVars #[x] (← mkAppM ``HAdd.hAdd #[x, mkNatLit lb])
        let h2 ← mkCongrArg fAddR ha
        let hMid ← mkEqTrans h1 h2
        let hLit := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit outLen)
        let hFull ← mkEqTrans hApp (← mkEqTrans hMid hLit)
        return some (outLen, hFull)
  if c.isAppOfArity ``Carbon.Pure.writeSlice 3 then
    let bsSub := c.getArg! 0
    let offSub := c.getArg! 1
    let patchSub := c.getArg! 2
    if let (some (lBs, hBs), some offN, some (lP, _)) :=
        (← proveChunkByteLength? bsSub (fuel - 1),
         ← evalNatClosed? offSub,
         ← proveChunkByteLength? patchSub (fuel - 1)) then
      if offN + lP ≤ lBs then
        let bndTy ← mkAppM ``LE.le #[← mkAppM ``HAdd.hAdd #[offSub,
          mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty patchSub],
          mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty bsSub]
        let mBnd ← mkFreshExprSyntheticOpaqueMVar bndTy
        if (← SepTacImpl.tryCloseSideObligation mBnd.mvarId!).isNone then
          let hWs := mkApp4 (mkConst ``Carbon.Pure.writeSlice_length) bsSub offSub patchSub mBnd
          return some (lBs, ← mkEqTrans hWs hBs)
  if c.isFVar then
    if let some val ← c.fvarId!.getValue? then
      if let some (lVal, hVal) ← proveChunkByteLength? val (fuel - 1) then
        let cLen := mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty c
        let eqTy ← mkEq cLen (mkNatLit lVal)
        return some (lVal, ← mkExpectedTypeHint hVal eqTy)
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        let dty := (← instantiateMVars decl.type).cleanupAnnotations
        if dty.isAppOfArity ``Eq 3 then
          let lhs := (dty.getArg! 1).cleanupAnnotations
          let rhs := (dty.getArg! 2).cleanupAnnotations
          if lhs.isAppOfArity ``List.length 2 && lhs.getArg! 1 == c then
            if let some n ← evalNatClosed? rhs then
              return some (n, decl.toExpr)
  return none

/-- Simplify `Carbon.Pure.readSlice bs off len` across `++` byte-chunk trees, returning
    `(simplifiedSlice, hEq : Carbon.Pure.readSlice bs off len = simplifiedSlice)`. -/
partial def simplifyReadSliceMeta (bs : Expr) (off len : Nat) (fuel : Nat := 32) :
    MetaM (Expr × Expr) := do
  let raw := mkApp3 (mkConst ``Carbon.Pure.readSlice) bs (mkNatLit off) (mkNatLit len)
  if fuel == 0 then
    return (raw, mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty raw)
  if len == 0 then
    let nilE := mkApp (mkConst ``List.nil [Level.zero]) bv8Ty
    let eqTy ← mkEq raw nilE
    let h0 ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty nilE) eqTy
    return (nilE, h0)
  let c := (← instantiateMVars bs).cleanupAnnotations
  if off == 0 then
    if let some (lBs, hLen) ← proveChunkByteLength? c 16 then
      if lBs == len then
        let hExact := mkApp3 (mkConst ``focus_readSlice_zero_exact) c (mkNatLit len) hLen
        return (c, hExact)
  if c.isAppOfArity ``HAppend.hAppend 6 then
    let a := c.getArg! 4
    let b := c.getArg! 5
    if let some (la, ha) ← proveChunkByteLength? a 16 then
      if off + len ≤ la then
        let hLeLit ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit (off + len), mkNatLit la])
        let pPred ← withLocalDeclD `k (mkConst ``Nat) fun k => do
          mkLambdaFVars #[k] (← mkAppM ``LE.le #[mkNatLit (off + len), k])
        let hBnd ← mkEqMP (← mkCongrArg pPred (← mkEqSymm ha)) hLeLit
        let hLeft := mkApp5 (mkConst ``focus_readSlice_append_left)
          a b (mkNatLit off) (mkNatLit len) hBnd
        let (subSlice, hSub) ← simplifyReadSliceMeta a off len (fuel - 1)
        return (subSlice, ← mkEqTrans hLeft hSub)
      else if la ≤ off then
        let hLeLit ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit la, mkNatLit off])
        let pPred ← withLocalDeclD `k (mkConst ``Nat) fun k => do
          mkLambdaFVars #[k] (← mkAppM ``LE.le #[k, mkNatLit off])
        let hBnd ← mkEqMP (← mkCongrArg pPred (← mkEqSymm ha)) hLeLit
        let hRight := mkApp5 (mkConst ``focus_readSlice_append_right)
          a b (mkNatLit off) (mkNatLit len) hBnd
        let remOff := off - la
        let fSub ← withLocalDeclD `k (mkConst ``Nat) fun k => do
          mkLambdaFVars #[k] (← mkAppM ``HSub.hSub #[mkNatLit off, k])
        let hSubOff ← mkEqTrans (← mkCongrArg fSub ha)
          (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit remOff))
        let fSlice ← withLocalDeclD `o (mkConst ``Nat) fun o => do
          mkLambdaFVars #[o] (mkApp3 (mkConst ``Carbon.Pure.readSlice) b o (mkNatLit len))
        let hRightNorm ← mkEqTrans hRight (← mkCongrArg fSlice hSubOff)
        let (subSlice, hSub) ← simplifyReadSliceMeta b remOff len (fuel - 1)
        return (subSlice, ← mkEqTrans hRightNorm hSub)
      else
        let bc := b.cleanupAnnotations
        if bc.isAppOfArity ``HAppend.hAppend 6 then
          let b1 := bc.getArg! 4
          let b2 := bc.getArg! 5
          if (← proveChunkByteLength? b1 16).isSome then
            let reBs ← mkAppM ``HAppend.hAppend #[← mkAppM ``HAppend.hAppend #[a, b1], b2]
            let hAssoc := mkApp3 (mkConst ``focus_append_assoc_symm) a b1 b2
            let fRs ← withLocalDeclD `xs listBv8Ty fun xs => do
              mkLambdaFVars #[xs]
                (mkApp3 (mkConst ``Carbon.Pure.readSlice) xs (mkNatLit off) (mkNatLit len))
            let hStep1 ← mkCongrArg fRs hAssoc
            let (subSlice, hSub) ← simplifyReadSliceMeta reBs off len (fuel - 1)
            return (subSlice, ← mkEqTrans hStep1 hSub)
  return (raw, mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty raw)

/-- Simplify `Carbon.Pure.writeSlice bs off patch` across `++` byte-chunk trees when
    `hPatchLen : patch.length = patchLen`, returning `(outBs, hEq)`. -/
partial def simplifyWriteSliceMeta (bs : Expr) (off : Nat) (patch : Expr)
    (patchLen : Nat) (hPatchLen : Expr) (fuel : Nat := 32) : MetaM (Expr × Expr) := do
  let raw := mkApp3 (mkConst ``Carbon.Pure.writeSlice) bs (mkNatLit off) patch
  if fuel == 0 then
    return (raw, mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty raw)
  let c := (← instantiateMVars bs).cleanupAnnotations
  if off == 0 then
    if let some (lBs, hLenBs) ← proveChunkByteLength? c 16 then
      if lBs == patchLen then
        let hEqLen ← mkEqTrans hLenBs (← mkEqSymm hPatchLen)
        let hEx := mkApp3 (mkConst ``writeSlice_zero_exact) c patch hEqLen
        return (patch, hEx)
  if c.isAppOfArity ``HAppend.hAppend 6 then
    let a := c.getArg! 4
    let b := c.getArg! 5
    if let some (la, ha) ← proveChunkByteLength? a 16 then
      if off + patchLen ≤ la then
        let hLeLit ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit (off + patchLen), mkNatLit la])
        let fAddL ← withLocalDeclD `p (mkConst ``Nat) fun p => do
          mkLambdaFVars #[p] (← mkAppM ``HAdd.hAdd #[mkNatLit off, p])
        let hAddEq ← mkCongrArg fAddL hPatchLen
        let pLe ← withLocalDeclD `lhs (mkConst ``Nat) fun lhs =>
          withLocalDeclD `rhs (mkConst ``Nat) fun rhs => do
            mkLambdaFVars #[lhs, rhs] (← mkAppM ``LE.le #[lhs, rhs])
        let hCong1 ← mkCongrArg (pLe.app (mkNatLit (off + patchLen))) (← mkEqSymm ha)
        let hLe1 ← mkEqMP hCong1 hLeLit
        let pLeL ← withLocalDeclD `lhs (mkConst ``Nat) fun lhs => do
          mkLambdaFVars #[lhs]
            (← mkAppM ``LE.le #[lhs, mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty a])
        let hBnd ← mkEqMP (← mkCongrArg pLeL (← mkEqSymm hAddEq)) hLe1
        let hLeft := mkApp5 (mkConst ``focus_writeSlice_append_left)
          a b patch (mkNatLit off) hBnd
        let (aOut, hSub) ← simplifyWriteSliceMeta a off patch patchLen hPatchLen (fuel - 1)
        let outBs ← mkAppM ``HAppend.hAppend #[aOut, b]
        let fAppL ← withLocalDeclD `xs listBv8Ty fun xs => do
          mkLambdaFVars #[xs] (← mkAppM ``HAppend.hAppend #[xs, b])
        return (outBs, ← mkEqTrans hLeft (← mkCongrArg fAppL hSub))
      else if la ≤ off then
        let hLeLit ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit la, mkNatLit off])
        let pPred ← withLocalDeclD `k (mkConst ``Nat) fun k => do
          mkLambdaFVars #[k] (← mkAppM ``LE.le #[k, mkNatLit off])
        let hBnd ← mkEqMP (← mkCongrArg pPred (← mkEqSymm ha)) hLeLit
        let hRight := mkApp5 (mkConst ``focus_writeSlice_append_right)
          a b patch (mkNatLit off) hBnd
        let remOff := off - la
        let fSub ← withLocalDeclD `k (mkConst ``Nat) fun k => do
          mkLambdaFVars #[k] (← mkAppM ``HSub.hSub #[mkNatLit off, k])
        let hSubOff ← mkEqTrans (← mkCongrArg fSub ha)
          (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit remOff))
        let fWs ← withLocalDeclD `o (mkConst ``Nat) fun o => do
          mkLambdaFVars #[o] (mkApp3 (mkConst ``Carbon.Pure.writeSlice) b o patch)
        let (bOut, hSub) ← simplifyWriteSliceMeta b remOff patch patchLen hPatchLen (fuel - 1)
        let hWsEq ← mkEqTrans (← mkCongrArg fWs hSubOff) hSub
        let outBs ← mkAppM ``HAppend.hAppend #[a, bOut]
        let fAppR ← withLocalDeclD `ys listBv8Ty fun ys => do
          mkLambdaFVars #[ys] (← mkAppM ``HAppend.hAppend #[a, ys])
        return (outBs, ← mkEqTrans hRight (← mkCongrArg fAppR hWsEq))
      else
        let bc := b.cleanupAnnotations
        if bc.isAppOfArity ``HAppend.hAppend 6 then
          let b1 := bc.getArg! 4
          let b2 := bc.getArg! 5
          if (← proveChunkByteLength? b1 16).isSome then
            let reBs ← mkAppM ``HAppend.hAppend #[← mkAppM ``HAppend.hAppend #[a, b1], b2]
            let hAssoc := mkApp3 (mkConst ``focus_append_assoc_symm) a b1 b2
            let fWs ← withLocalDeclD `xs listBv8Ty fun xs => do
              mkLambdaFVars #[xs]
                (mkApp3 (mkConst ``Carbon.Pure.writeSlice) xs (mkNatLit off) patch)
            let hStep1 ← mkCongrArg fWs hAssoc
            let (outBs, hSub) ← simplifyWriteSliceMeta reBs off patch patchLen hPatchLen (fuel - 1)
            return (outBs, ← mkEqTrans hStep1 hSub)
  return (raw, mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty raw)

/-- Extract spatial precondition `P` from `Reaches onExit pc P post`, `Entails P Q`, or `P = Q`. -/
def getGoalSpatialPre? (goalTy : Expr) : Option Expr :=
  let c := goalTy.cleanupAnnotations
  if c.isAppOfArity ``Reaches 4 then
    some (c.getArg! 2)
  else if c.isAppOfArity ``Entails 2 then
    some (c.getArg! 0)
  else if c.isAppOfArity ``Eq 3 && (c.getArg! 0).cleanupAnnotations.isConstOf ``SepProp then
    some (c.getArg! 1)
  else
    none

/-- Prove `addr = base + BitVec.ofNat 64 offExpr` cleanly without `bv_decide`. -/
def proveAddrEqBaseAddOff? (addr base offExpr : Expr) : MetaM (Option Expr) := do
  let rhs ← mkBv64AddExpr base (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) offExpr)
  let eqTy ← mkEq addr rhs
  if let some 0 ← evalNatClosed? offExpr then
    let sZ ← saveState
    if (← isDefEq addr base) then
      let h0 := mkApp (mkConst ``focus_addr_zero) base
      if (← isDefEq (← inferType h0) eqTy) then
        return some h0
    restoreState sZ
  let s0 ← saveState
  if (← isDefEq addr rhs) then
    return some (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty addr)
  restoreState s0
  -- Decompose `addr` relative to `base`: `decomposeRelOffset? base addr` returns `(offE, isZero, h)`
  if let some (decOff, isZero, hDec) ← SepTacImpl.decomposeRelOffset? base addr then
    if isZero then
      if (← evalNatClosed? offExpr) == some 0 then
        let hSym ← mkEqSymm hDec
        let h0 := mkApp (mkConst ``focus_addr_zero) base
        let hComb ← mkEqTrans hSym h0
        if (← isDefEq (← inferType hComb) eqTy) then
          return some hComb
    else
      let sD ← saveState
      if (← isDefEq decOff offExpr) then
        let hSym ← mkEqSymm hDec
        if (← isDefEq (← inferType hSym) eqTy) then
          return some hSym
      restoreState sD
  let m ← mkFreshExprSyntheticOpaqueMVar eqTy
  let simpNames := #[``BitVec.add_assoc, ``BitVec.add_zero, ``BitVec.zero_add,
    ``BitVec.ofNat_add, ``Nat.add_zero, ``Nat.zero_add]
  let mut thms : SimpTheorems := {}
  for nm in simpNames do
    thms ← thms.addConst nm
  let ctx ← Simp.mkContext (config := { decide := true, arith := true })
    (simpTheorems := #[thms])
  let s1 ← saveState
  try
    let (res?, _) ← simpGoal m.mvarId! ctx
    match res? with
    | none => return some (← instantiateMVars m)
    | some (_, g') =>
      if (← SepTacImpl.tryCloseSideObligation g').isNone then
        return some (← instantiateMVars m)
      restoreState s1
  catch _ =>
    restoreState s1
  let m2 ← mkFreshExprSyntheticOpaqueMVar eqTy
  if (← SepTacImpl.tryCloseSideObligation m2.mvarId!).isNone then
    return some (← instantiateMVars m2)
  return none

def mkFocusBoundProofOrMVar (fullBs offExpr lenExpr : Expr) :
    MetaM (Expr × Option MVarId) := do
  let addOffLen ← mkAppM ``HAdd.hAdd #[offExpr, lenExpr]
  let bndTy ← mkAppM ``LE.le #[addOffLen,
    mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty fullBs]
  if let (some offN, some lenN, some (lBs, hLen)) :=
      (← evalNatClosed? offExpr, ← evalNatClosed? lenExpr, ← proveChunkByteLength? fullBs 24) then
    if offN + lenN ≤ lBs then
      let hLeLit ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit (offN + lenN), mkNatLit lBs])
      let pPred ← withLocalDeclD `k (mkConst ``Nat) fun k => do
        mkLambdaFVars #[k] (← mkAppM ``LE.le #[addOffLen, k])
      let hLeNorm ← mkExpectedTypeHint hLeLit (← mkAppM ``LE.le #[addOffLen, mkNatLit lBs])
      let hBnd ← mkEqMP (← mkCongrArg pPred (← mkEqSymm hLen)) hLeNorm
      return (hBnd, none)
  let mBnd ← mkFreshExprSyntheticOpaqueMVar bndTy `hbnd
  let rem? ← SepTacImpl.tryCloseSideObligation mBnd.mvarId!
  let rem? ← match rem? with
    | none => Pure.pure none
    | some sg =>
      if (← Carbon.SpatialPlanner.tryCloseSpatialArithGoal sg) then
        Pure.pure none
      else
        Pure.pure (some sg)
  return (← instantiateMVars mBnd, rem?)

/-- Core implementation of `ptsTo_focus base off len` (3-arg mode). -/
def ptsToFocus3Core (mvarId : MVarId) (baseUser offExpr lenExpr : Expr) :
    MetaM (List MVarId) := do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "ptsTo_focus: expected a `Reaches`, `Entails` (`⊢`), or `SepProp` equality goal"
    let flat ← flattenSepConj preExpr
    let mut hit? : Option (Expr × Expr × Expr × Nat) := none
    for atom in flat.atoms do
      if hit?.isNone then
        if let some (candBase, dq, fullBs) := SepTacImpl.asPtsTo? atom then
          if (← SepTacImpl.matchSubexprControlled candBase baseUser) then
            hit? := some (candBase, dq, fullBs, 0)
    if hit?.isNone then
      for atom in flat.atoms do
        if hit?.isNone then
          if let some (candBase, dq, fullBs) := SepTacImpl.asPtsTo? atom then
            if let some (decOff, isZero, _) ← SepTacImpl.decomposeRelOffset? candBase baseUser then
              if isZero then
                hit? := some (candBase, dq, fullBs, 0)
              else if let some extraN ← evalNatClosed? decOff then
                hit? := some (candBase, dq, fullBs, extraN)
    let some (baseAtom, dq, fullBs, extraOff) := hit?
      | throwError "ptsTo_focus: could not find `ptsTo {baseUser} _ _` in spatial precondition"
    let effOffExpr ←
      if extraOff == 0 then Pure.pure offExpr
      else if let some oN ← evalNatClosed? offExpr then Pure.pure (mkNatLit (extraOff + oN))
      else mkAppM ``HAdd.hAdd #[mkNatLit extraOff, offExpr]
    let offNat? ← evalNatClosed? effOffExpr
    let lenNat? ← evalNatClosed? lenExpr
    let (addrExpr, hAddr) ← (do
      if offNat? == some 0 then
        return (baseAtom, mkApp (mkConst ``focus_addr_zero) baseAtom)
      else
        let a ← mkBv64AddExpr baseAtom (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) effOffExpr)
        return (a, mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty a))
    let (hBnd, sideGoal?) ← mkFocusBoundProofOrMVar fullBs effOffExpr lenExpr
    let (sliceBs, hSlice) ←
      match offNat?, lenNat? with
      | some oN, some lN => simplifyReadSliceMeta fullBs oN lN
      | _, _ =>
        let raw := mkApp3 (mkConst ``Carbon.Pure.readSlice) fullBs effOffExpr lenExpr
        Pure.pure (raw, mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty raw)
    let rulePrf := mkAppN (mkConst ``ptsTo_focus_eq_simplified)
      #[baseAtom, addrExpr, dq, fullBs, sliceBs, effOffExpr, lenExpr, hAddr, hBnd, hSlice]
    let goals ← sepRwStepCore mvarId rulePrf
    match sideGoal? with
    | some sg => return goals ++ [sg]
    | none => return goals

/-- Core implementation of `ptsTo_focus addr len` (2-arg mode matching `addr = base + off`). -/
def ptsToFocus2Core (mvarId : MVarId) (addrUser lenExpr : Expr) :
    MetaM (List MVarId) := do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "ptsTo_focus: expected a `Reaches`, `Entails` (`⊢`), or `SepProp` equality goal"
    let flat ← flattenSepConj preExpr
    let lenNat? ← evalNatClosed? lenExpr
    let mut hit? : Option (Expr × Expr × Expr × Expr × Option Nat × Expr) := none
    for atom in flat.atoms do
      if hit?.isNone then
        if let some (candBase, dq, fullBs) := SepTacImpl.asPtsTo? atom then
          if let some (decOff, isZero, hDec) ← SepTacImpl.decomposeRelOffset? candBase addrUser then
            let (offE, offN?, hAddr) ←
              if isZero then
                let hSym ← mkEqSymm hDec
                let h0 := mkApp (mkConst ``focus_addr_zero) candBase
                Pure.pure (mkNatLit 0, some 0, ← mkEqTrans hSym h0)
              else
                let oN? ← evalNatClosed? decOff
                Pure.pure (decOff, oN?, ← mkEqSymm hDec)
            let okStatic ←
              match offN?, lenNat?, (← proveChunkByteLength? fullBs 24) with
              | some oN, some lN, some (lBs, _) => Pure.pure (decide (oN + lN ≤ lBs))
              | _, _, _ => Pure.pure true
            if okStatic then
              hit? := some (candBase, dq, fullBs, offE, offN?, hAddr)
    if hit?.isNone && Carbon.SpatialPlanner.proofLib.sep.useSpatialPlanner.get (← getOptions) then
      let mut lhsChunks : Array Carbon.SpatialPlanner.SpatialChunk := #[]
      let mut slotAtoms : Array (Expr × Expr × Expr) := #[]
      for atom in flat.atoms do
        if let some (candBase, dq, fullBs) := SepTacImpl.asPtsTo? atom then
          if !candBase.hasExprMVar then
            let idx := slotAtoms.size
            slotAtoms := slotAtoms.push (candBase, dq, fullBs)
            lhsChunks := lhsChunks.push {
              slot := idx
              base := candBase
              len := SepTacImpl.mkByteListLen fullBs
              kind := .ptsTo
              fracTag := "full"
            }
      if !lhsChunks.isEmpty && !addrUser.hasExprMVar && !lenExpr.hasExprMVar then
        let tgtChunk : Carbon.SpatialPlanner.SpatialChunk := {
          slot := 0
          base := addrUser
          len := lenExpr
          kind := .ptsTo
          fracTag := "full"
        }
        let plans ← Carbon.SpatialPlanner.planSpatialChunks lhsChunks #[tgtChunk]
        for plan in plans do
          if hit?.isNone && plan.srcSlots.size == 1 then
            let sIdx := plan.srcSlots[0]!
            if sIdx < slotAtoms.size then
              let (candBase, dq, fullBs) := slotAtoms[sIdx]!
              if let some (offE, offN?, isZeroOff, hRel) ←
                  Carbon.SpatialPlanner.resolvePlanOffset? candBase addrUser plan then
                let hAddr ←
                  if isZeroOff then
                    let hSym ← mkEqSymm hRel
                    let h0 := mkApp (mkConst ``focus_addr_zero) candBase
                    mkEqTrans hSym h0
                  else
                    mkEqSymm hRel
                hit? := some (candBase, dq, fullBs, offE, offN?, hAddr)
    let some (baseAtom, dq, fullBs, offExpr, offNat?, hAddr) := hit?
      | throwError "ptsTo_focus: could not find `ptsTo base _ _` matching address `{addrUser}`"
    let (hBnd, sideGoal?) ← mkFocusBoundProofOrMVar fullBs offExpr lenExpr
    let (sliceBs, hSlice) ←
      match offNat?, lenNat? with
      | some oN, some lN => simplifyReadSliceMeta fullBs oN lN
      | _, _ =>
        let raw := mkApp3 (mkConst ``Carbon.Pure.readSlice) fullBs offExpr lenExpr
        Pure.pure (raw, mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty raw)
    let rulePrf := mkAppN (mkConst ``ptsTo_focus_eq_simplified)
      #[baseAtom, addrUser, dq, fullBs, sliceBs, offExpr, lenExpr, hAddr, hBnd, hSlice]
    let goals ← sepRwStepCore mvarId rulePrf
    match sideGoal? with
    | some sg => return goals ++ [sg]
    | none => return goals

/-- Core implementation of `ptsTo_unfocus [base]`. -/
def ptsToUnfocusCore (mvarId : MVarId) (baseFilter? : Option Expr) :
    MetaM (List MVarId) := do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    if goalTy.isAppOfArity ``Eq 3 && (goalTy.getArg! 0).cleanupAnnotations.isConstOf ``SepProp then
      throwError "ptsTo_unfocus: requires a `Reaches` or `Entails` (`⊢`) goal"
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "ptsTo_unfocus: expected a `Reaches` or `Entails` (`⊢`) goal"
    let flat ← flattenSepConj preExpr
    let mut restHit? : Option (Nat × Expr × Expr × Expr × Expr × Expr) := none
    for i in [0 : flat.atoms.size] do
      if restHit?.isNone then
        let c := flat.atoms[i]!.cleanupAnnotations
        if c.isAppOfArity ``PtsToFocusedRest 5 then
          let b := c.getArg! 0
          let ok ← match baseFilter? with
            | none => Pure.pure true
            | some bf => SepTacImpl.matchSubexprControlled b bf
          if ok then
            restHit? := some (i, b, c.getArg! 1, c.getArg! 2, c.getArg! 3, c.getArg! 4)
    let some (restIdx, baseAtom, dq, fullBs, offExpr, lenExpr) := restHit?
      | throwError "ptsTo_unfocus: no matching `PtsToFocusedRest` found in spatial precondition"
    let mut sliceHit? : Option (Expr × Expr × Expr) := none
    for j in [0 : flat.atoms.size] do
      if j != restIdx && sliceHit?.isNone then
        if let some (candAddr, dqCand, patchBs) := SepTacImpl.asPtsTo? flat.atoms[j]! then
          if (← SepTacImpl.matchSubexprControlled dqCand dq) then
            if let some hAddr ← proveAddrEqBaseAddOff? candAddr baseAtom offExpr then
              sliceHit? := some (candAddr, patchBs, hAddr)
    let some (sliceAddr, patchBs, hAddr) := sliceHit?
      | throwError "ptsTo_unfocus: no focused `ptsTo` slice found at `{baseAtom} + {offExpr}` with matching permission"
    let offNat? ← evalNatClosed? offExpr
    let lenNat? ← evalNatClosed? lenExpr
    let rawRead := mkApp3 (mkConst ``Carbon.Pure.readSlice) fullBs offExpr lenExpr
    let mut roSlicePrf? : Option Expr := none
    if patchBs == rawRead then
      roSlicePrf? := some (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty rawRead)
    else if let (some oN, some lN) := (offNat?, lenNat?) then
      let (simpRead, hSimpRead) ← simplifyReadSliceMeta fullBs oN lN
      let s0 ← saveState
      if (← isDefEq patchBs simpRead) then
        roSlicePrf? := some (← mkEqSymm hSimpRead)
      else
        restoreState s0
    if roSlicePrf?.isNone then
      let s1 ← saveState
      if (← withReducibleAndInstances <| isDefEq patchBs rawRead) then
        roSlicePrf? := some (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty patchBs)
      else
        restoreState s1
    if let some hSliceEq := roSlicePrf? then
      let prf := mkAppN (mkConst ``ptsTo_unfocus_ro)
        #[baseAtom, sliceAddr, dq, fullBs, patchBs, offExpr, lenExpr, hAddr, hSliceEq]
      return (← sepRwStepCore mvarId prf)
    -- Write/update path: prove `patchBs.length = lenExpr` and simplify `writeSlice`
    let (hLen, patchLenNat?, lenSideGoals) ← (do
      if let (some (pLen, hPLen), some lN) := (← proveChunkByteLength? patchBs 24, lenNat?) then
        if pLen == lN then
          let eqTy ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty patchBs) lenExpr
          return (← mkExpectedTypeHint hPLen eqTy, some lN, ([] : List MVarId))
      let lenTy ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty patchBs) lenExpr
      let mLen ← mkFreshExprSyntheticOpaqueMVar lenTy `hlen
      let sg? ← SepTacImpl.tryCloseSideObligation mLen.mvarId!
      return (← instantiateMVars mLen, lenNat?, sg?.toList))
    let (outBs, hOut) ←
      match offNat?, patchLenNat? with
      | some oN, some lN => simplifyWriteSliceMeta fullBs oN patchBs lN hLen
      | _, _ =>
        let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice) fullBs offExpr patchBs
        Pure.pure (rawWs, mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty rawWs)
    let prf := mkAppN (mkConst ``ptsTo_unfocus_write)
      #[baseAtom, sliceAddr, dq, fullBs, patchBs, outBs, offExpr, lenExpr, hAddr, hLen, hOut]
    let goals ← sepRwStepCore mvarId prf
    return goals ++ lenSideGoals

/-- Try eliminating a single wand atom `wandAtom` in `P` against the remaining spatial atoms. -/
partial def tryElimWandAtomInGoal? (mvarId : MVarId) (wandAtom : Expr) :
    MetaM (Option (List MVarId)) := do
  let c := (← instantiateMVars wandAtom).cleanupAnnotations
  if c.isAppOfArity ``sepImp 2 then
    let lhs1 := (c.getArg! 0).cleanupAnnotations
    let rhs1 := (c.getArg! 1).cleanupAnnotations
    if lhs1.isAppOfArity ``pure 1 && rhs1.isAppOfArity ``sepImp 2 then
      let phi := lhs1.getArg! 0
      let aPat := rhs1.getArg! 0
      let bRaw := (rhs1.getArg! 1).cleanupAnnotations
      let s ← saveState
      try
        let mPhi ← mkFreshExprSyntheticOpaqueMVar phi `hwand_pure
        let prf :=
          if bRaw.isAppOfArity ``bupd 1 then
            mkApp4 (mkConst ``sepImp_pure_bupd_mp) phi aPat (bRaw.getArg! 0) mPhi
          else
            mkApp4 (mkConst ``sepImp_pure_mp) phi aPat bRaw mPhi
        let gs ← sepRwStepCore mvarId prf
        let sg? ← SepTacImpl.tryCloseSideObligation mPhi.mvarId!
        return some (gs ++ sg?.toList)
      catch _ =>
        restoreState s
    let s2 ← saveState
    try
      let prf :=
        if rhs1.isAppOfArity ``bupd 1 then
          mkApp2 (mkConst ``sepImp_bupd_mp) lhs1 (rhs1.getArg! 0)
        else
          mkApp2 (mkConst ``sepImp_mp) lhs1 rhs1
      let gs ← sepRwStepCore mvarId prf
      return some gs
    catch _ =>
      restoreState s2
  if c.isAppOfArity ``sepForall 2 then
    let domTy := c.getArg! 0
    let bodyFn := c.getArg! 1
    let s ← saveState
    try
      let uLvl ← getLevel domTy
      let xMVar ← mkFreshExprMVar domTy
      let instWand := (bodyFn.beta #[xMVar]).cleanupAnnotations
      let hElim1 := mkApp3 (mkConst ``sepForall_elim [uLvl]) domTy bodyFn xMVar
      if instWand.isAppOfArity ``sepImp 2 then
        let w1 := (instWand.getArg! 0).cleanupAnnotations
        let w2 := (instWand.getArg! 1).cleanupAnnotations
        if w1.isAppOfArity ``pure 1 && w2.isAppOfArity ``sepImp 2 then
          let phi := w1.getArg! 0
          let aX := w2.getArg! 0
          let bX := (w2.getArg! 1).cleanupAnnotations
          let mPhi ← mkFreshExprSyntheticOpaqueMVar phi `hwand_pure
          let step2 :=
            if bX.isAppOfArity ``bupd 1 then
              mkApp4 (mkConst ``sepImp_pure_bupd_mp) phi aX (bX.getArg! 0) mPhi
            else
              mkApp4 (mkConst ``sepImp_pure_mp) phi aX bX mPhi
          let hFrame1 ← mkAppM ``sepConj_mono_left #[aX, hElim1]
          let srcComb := mkApp2 (mkConst ``sepConj) c aX
          let midComb := mkApp2 (mkConst ``sepConj) instWand aX
          let hComb := mkApp5 (mkConst ``Entails.trans) srcComb midComb bX hFrame1 step2
          let gs ← sepRwStepCore mvarId hComb
          let sg? ← SepTacImpl.tryCloseSideObligation mPhi.mvarId!
          return some (gs ++ sg?.toList)
        else
          let aX := w1
          let bX := w2
          let step2 :=
            if bX.isAppOfArity ``bupd 1 then
              mkApp2 (mkConst ``sepImp_bupd_mp) aX (bX.getArg! 0)
            else
              mkApp2 (mkConst ``sepImp_mp) aX bX
          let hFrame1 ← mkAppM ``sepConj_mono_left #[aX, hElim1]
          let srcComb := mkApp2 (mkConst ``sepConj) c aX
          let midComb := mkApp2 (mkConst ``sepConj) instWand aX
          let hComb := mkApp5 (mkConst ``Entails.trans) srcComb midComb bX hFrame1 step2
          let gs ← sepRwStepCore mvarId hComb
          return some gs
      restoreState s
    catch _ =>
      restoreState s
  return none

/-- Prove `(∀ₛ x..., P1 -∗ Q1) ⊢ (∀ₛ x..., P2 -∗ Q2)` by AC-permuting wand premises & conclusions
    via `SepTacImpl.proveSepPermEntails` (`O(n log n)`, never `ac_rfl`). -/
partial def tryProveWandPermGoal? (mvarId : MVarId) (fuel : Nat := 8) :
    MetaM Bool := do
  if fuel == 0 then return false
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Entails 2 do return false
    let lhs := (goalTy.getArg! 0).cleanupAnnotations
    let rhs := (goalTy.getArg! 1).cleanupAnnotations
    if lhs.isAppOfArity ``sepForall 2 && rhs.isAppOfArity ``sepForall 2 then
      let domL := lhs.getArg! 0
      let domR := rhs.getArg! 0
      let s ← saveState
      if (← isDefEq domL domR) then
        let fnL := lhs.getArg! 1
        let fnR := rhs.getArg! 1
        let nm := match fnR with | .lam n _ _ _ => n | _ => `x
        let subOk ← withLocalDeclD nm domL fun x => do
          let bodyL := fnL.beta #[x]
          let bodyR := fnR.beta #[x]
          let mSub ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) bodyL bodyR)
          if (← tryProveWandPermGoal? mSub.mvarId! (fuel - 1)) then
            let hLam ← mkLambdaFVars #[x] (← instantiateMVars mSub)
            let uLvl ← getLevel domL
            mvarId.assign (mkApp4 (mkConst ``sepForall_mono [uLvl]) domL fnL fnR hLam)
            return true
          return false
        if subOk then return true
      restoreState s
    if lhs.isAppOfArity ``sepImp 2 && rhs.isAppOfArity ``sepImp 2 then
      let p1 := lhs.getArg! 0
      let q1 := lhs.getArg! 1
      let p2 := rhs.getArg! 0
      let q2 := rhs.getArg! 1
      let s ← saveState
      if let some hP ← SepTacImpl.proveSepPermEntails p2 p1 then
        let hQ? : Option Expr ← (do
          if (← isDefEq q1 q2) then
            return some (mkApp (mkConst ``Entails.rfl) q1)
          let mQ ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) q1 q2)
          if (← tryProveWandPermGoal? mQ.mvarId! (fuel - 1)) then
            return some (← instantiateMVars mQ)
          SepTacImpl.proveSepPermEntails q1 q2)
        if let some hQ := hQ? then
          mvarId.assign (mkApp6 (mkConst ``focus_sepImp_mono) p1 p2 q1 q2 hP hQ)
          return true
      restoreState s
    return false

/-- Core implementation of `reframe_wand_ac [hwand]`. -/
def reframeWandAcCore (mvarId : MVarId) (hWand? : Option Expr) :
    MetaM (List MVarId) := do
  mvarId.withContext do
    if let some hWand := hWand? then
      let sDirect ← saveState
      let hTy ← inferType hWand
      let (xs, bis, conclRaw) ← forallMetaTelescopeReducing hTy
      let applied := mkAppN hWand xs
      let concl := (← instantiateMVars conclRaw).cleanupAnnotations
      let resolveXs : MetaM (List MVarId) := do
        let mut sgs : Array MVarId := #[]
        for i in [0 : xs.size] do
          let xm := xs[i]!.mvarId!
          if !(← xm.isAssigned) then
            let xTy ← instantiateMVars (← xm.getType)
            if bis[i]!.isInstImplicit then
              if let some inst ← synthInstance? xTy then xm.assign inst
              else throwError "reframe_wand_ac: failed to synthesize instance {xTy}"
            else if (← isProp xTy) then
              if let some sg ← SepTacImpl.tryCloseSideObligation xm then
                sgs := sgs.push sg
        return sgs.toList
      if concl.isAppOfArity ``Entails 2 then
        let wSrc := (concl.getArg! 0).cleanupAnnotations
        let wRhs := (concl.getArg! 1).cleanupAnnotations
        if wRhs.isAppOfArity ``sepImp 2 then
          let aPat := wRhs.getArg! 0
          let bPat := (wRhs.getArg! 1).cleanupAnnotations
          try
            let stepMp :=
              if bPat.isAppOfArity ``bupd 1 then
                mkApp2 (mkConst ``sepImp_bupd_mp) aPat (bPat.getArg! 0)
              else
                mkApp2 (mkConst ``sepImp_mp) aPat bPat
            let hComb ←
              if wSrc.isConstOf ``emp then
                let hL ← mkAppM ``sepConj_mono_left #[aPat, applied]
                let empConj := mkApp2 (mkConst ``sepConj) wSrc aPat
                let hEqSym ← mkEqSymm (mkApp (mkConst ``emp_sepConj) aPat)
                let hEmp := mkApp3 (mkConst ``Entails.of_eq) aPat empConj hEqSym
                let mid := mkApp2 (mkConst ``sepConj) wRhs aPat
                Pure.pure (mkApp5 (mkConst ``Entails.trans) aPat mid bPat
                  (mkApp5 (mkConst ``Entails.trans) aPat empConj mid hEmp hL) stepMp)
              else
                let hL ← mkAppM ``sepConj_mono_left #[aPat, applied]
                let src := mkApp2 (mkConst ``sepConj) wSrc aPat
                let mid := mkApp2 (mkConst ``sepConj) wRhs aPat
                Pure.pure (mkApp5 (mkConst ``Entails.trans) src mid bPat hL stepMp)
            let gs ← sepRwStepCore mvarId hComb
            let sgs ← resolveXs
            return gs ++ sgs
          catch _ =>
            Pure.pure ()
      restoreState sDirect
      let gs ← sepRwStepCore mvarId hWand
      return gs

    let permOk ← tryProveWandPermGoal? mvarId
    if permOk then
      return []

    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "reframe_wand_ac: expected a `Reaches` or `Entails` (`⊢`) goal"
    let flat ← flattenSepConj preExpr
    -- Pass 1: eliminate concrete `(A -∗ B)` wands before wildcard `(∀ₛ x, ...)` closing wands.
    for atom in flat.atoms do
      if atom.cleanupAnnotations.isAppOfArity ``sepImp 2 then
        if let some gs ← tryElimWandAtomInGoal? mvarId atom then
          return gs
    -- Pass 2: eliminate quantified `(∀ₛ x, ...)` wands.
    for atom in flat.atoms do
      if !atom.cleanupAnnotations.isAppOfArity ``sepImp 2 then
        if let some gs ← tryElimWandAtomInGoal? mvarId atom then
          return gs
    throwError "reframe_wand_ac: no matching magic wand (`-∗` or `∀ₛ ..., -∗`) with satisfied spatial premise found in precondition"

end Carbon.FocusImpl

namespace Carbon

open Lean Elab Tactic

/-- `ptsTo_focus <base> <off> <len>` carves a `<len>`-byte window (`off, len : Nat`) out of a raw
    `ptsTo <base> dq fullBs` atom in a `Reaches` or `⊢` precondition, replacing it with
    `ptsTo (<base> + BitVec.ofNat 64 <off>) dq sliceBs ∗ PtsToFocusedRest <base> dq fullBs <off> <len>`
    and simplifying `Carbon.Pure.readSlice` across `++` byte-chunk spines. Pair with `ptsTo_unfocus`.

    - For strided element arrays (`PtsToArray`, `PtsToU64Array`, `PtsToArrayBelow`), use
      `ptsTo_array_focus` / `ptsTo_array_unfocus` instead.
    - Keep large multi-field struct byte packers `@[irreducible]` with `@[simp]` `.length`,
      `readSlice`, and `writeSlice` lemmas to avoid WHNF blowups during focusing. -/
syntax (name := ptsToFocus3Tac) "ptsTo_focus " colGt term:max ppSpace colGt term:max ppSpace colGt term:max : tactic

/-- `ptsTo_focus <addr> <len>` auto-detects the enclosing `ptsTo base dq fullBs` atom in the
    spatial precondition matching `<addr> = base + off`, carves `<len>` bytes at `<addr>`, and
    leaves `PtsToFocusedRest base dq fullBs off <len>` for `ptsTo_unfocus`. -/
syntax (name := ptsToFocus2Tac) "ptsTo_focus " colGt term:max ppSpace colGt term:max : tactic

/-- `ptsTo_unfocus [<base>]` recombines a focused `ptsTo` (or `ptsToU*`) slice with its matching
    `PtsToFocusedRest` token, restoring `ptsTo base dq fullBs` when unchanged (for any `dq`) or
    simplifying `Carbon.Pure.writeSlice` across `++` byte chunks when modified. Optional `<base>`
    disambiguates when multiple `PtsToFocusedRest` zippers are open. -/
syntax (name := ptsToUnfocusTac) "ptsTo_unfocus" (ppSpace colGt term:max)? : tactic

/-- `reframe_wand_ac [<wandTerm>]` eliminates a magic wand (`A -∗ B` or `∀ₛ ..., A -∗ B`) from the
    spatial precondition or from `<wandTerm>` by cancelling `A` up to `∗` AC permutation and
    replacing it with `B` (or proves wand equivalence under `∀ₛ` / `-∗`). -/
syntax (name := reframeWandAcTac) "reframe_wand_ac" (ppSpace colGt term:max)? : tactic

@[tactic ptsToFocus3Tac]
def evalPtsToFocus3 : Tactic := fun stx => do
  match stx with
  | `(tactic| ptsTo_focus $baseStx $offStx $lenStx) =>
    withMainContext do
      let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
      let baseE ← elabTermEnsuringType baseStx bv64
      let offE ← elabTermEnsuringType offStx (mkConst ``Nat)
      let lenE ← elabTermEnsuringType lenStx (mkConst ``Nat)
      let gs ← FocusImpl.ptsToFocus3Core (← getMainGoal) baseE offE lenE
      replaceMainGoal gs
  | _ => throwUnsupportedSyntax

@[tactic ptsToFocus2Tac]
def evalPtsToFocus2 : Tactic := fun stx => do
  match stx with
  | `(tactic| ptsTo_focus $addrStx $lenStx) =>
    withMainContext do
      let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
      let addrE ← elabTermEnsuringType addrStx bv64
      let lenE ← elabTermEnsuringType lenStx (mkConst ``Nat)
      let gs ← FocusImpl.ptsToFocus2Core (← getMainGoal) addrE lenE
      replaceMainGoal gs
  | _ => throwUnsupportedSyntax

@[tactic ptsToUnfocusTac]
def evalPtsToUnfocus : Tactic := fun stx => do
  match stx with
  | `(tactic| ptsTo_unfocus) =>
    withMainContext do
      let gs ← FocusImpl.ptsToUnfocusCore (← getMainGoal) none
      replaceMainGoal gs
  | `(tactic| ptsTo_unfocus $baseStx) =>
    withMainContext do
      let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
      let baseE ← elabTermEnsuringType baseStx bv64
      let gs ← FocusImpl.ptsToUnfocusCore (← getMainGoal) (some baseE)
      replaceMainGoal gs
  | _ => throwUnsupportedSyntax

@[tactic reframeWandAcTac]
def evalReframeWandAc : Tactic := fun stx => do
  match stx with
  | `(tactic| reframe_wand_ac) =>
    withMainContext do
      let gs ← FocusImpl.reframeWandAcCore (← getMainGoal) none
      replaceMainGoal gs
  | `(tactic| reframe_wand_ac $hStx) =>
    withMainContext do
      let (hE, holes) ← elabTermWithHoles hStx none `reframe_wand_ac (allowNaturalHoles := true)
      let gs ← FocusImpl.reframeWandAcCore (← getMainGoal) (some hE)
      let mut extra : List MVarId := []
      for h in holes do
        if !(← h.isAssigned) then
          if let some sg ← SepTacImpl.tryCloseSideObligation h then
            extra := extra ++ [sg]
      replaceMainGoal (gs ++ extra)
  | _ => throwUnsupportedSyntax

end Carbon

end

/-! ## Self-Contained Smoke Tests (`private`) -/

section SmokeTests

open Carbon

private theorem test_focus_unfocus_ro_discarded (base : BitVec 64)
    (w0 w1 w2 : BitVec 64) (frame : SepProp) :
    (frame ∗ ptsTo base .discarded
      (Arm64.leBytes64 w0 ++ (Arm64.leBytes64 w1 ++ Arm64.leBytes64 w2))) ⊢
    (ptsTo base .discarded
      (Arm64.leBytes64 w0 ++ (Arm64.leBytes64 w1 ++ Arm64.leBytes64 w2)) ∗ frame) := by
  ptsTo_focus base 8 8
  ptsTo_unfocus base
  sep_perm

private theorem test_focus_unfocus_rw_chunk_entails (base : BitVec 64)
    (w0 w1 w1' w2 : BitVec 64) (frame : SepProp) :
    (frame ∗ ptsTo base .full
      (Arm64.leBytes64 w0 ++ (Arm64.leBytes64 w1 ++ Arm64.leBytes64 w2))) ⊢
    ((ptsTo (base + 8#64) .full (Arm64.leBytes64 w1) -∗
      ptsTo (base + 8#64) .full (Arm64.leBytes64 w1')) -∗
     (ptsTo base .full
      (Arm64.leBytes64 w0 ++ (Arm64.leBytes64 w1' ++ Arm64.leBytes64 w2)) ∗ frame)) := by
  apply sepImp_intro
  ptsTo_focus (base + 8#64) 8
  reframe_wand_ac
  ptsTo_unfocus
  sep_perm

private theorem test_focus_reaches_goal (onExit : Arm64.Process.ProcessOutcome → Prop)
    (pc base : BitVec 64) (w0 w1 : BitVec 64) (frame : SepProp) (post : BitVec 64 → SepProp)
    (h : Reaches onExit pc
      (ptsTo (base + 8#64) .full (Arm64.leBytes64 w1) ∗
       PtsToFocusedRest base .full (Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1) 8 8 ∗
       frame) post) :
    Reaches onExit pc
      (frame ∗ ptsTo base .full (Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1)) post := by
  ptsTo_focus base 8 8
  refine Reaches.mono_pre ?_ h
  sep_perm

private theorem test_reframe_wand_ac_forall (base : BitVec 64) (w0 w1 w1' : BitVec 64)
    (P Q : SepProp) :
    (P ∗ ptsTo base .full (Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1) ∗
     (ptsTo (base + 8#64) .full (Arm64.leBytes64 w1) -∗
      ptsToU64 (base + 8#64) .full w1' ∗ Q)) ⊢
    (P ∗ Q ∗ ptsTo base .full (Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1')) := by
  reframe_wand_ac (ptsTo_focus_rw (addr := base + 8#64) (off := 8) (len := 8) rfl)
  have hread : Carbon.Pure.readSlice (Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1) 8 8 =
      Arm64.leBytes64 w1 := by
    rw [focus_readSlice_append_right (off := 8) (Nat.le_of_eq (Carbon.Pure.leBytes64_length w0)),
        Carbon.Pure.leBytes64_length]
    exact focus_readSlice_zero_exact (Carbon.Pure.leBytes64_length w1)
  rw [hread]
  reframe_wand_ac
  reframe_wand_ac
  have hws : Carbon.Pure.writeSlice (Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1) 8
      (Arm64.leBytes64 w1') = Arm64.leBytes64 w0 ++ Arm64.leBytes64 w1' := by
    rw [focus_writeSlice_append_right (off := 8) (Nat.le_of_eq (Carbon.Pure.leBytes64_length w0)),
        Carbon.Pure.leBytes64_length]
    rw [writeSlice_zero_exact (by simp [Carbon.Pure.leBytes64_length])]
  rw [hws]
  sep_perm

private theorem test_reframe_wand_ac_under_forall (A B C : BitVec 64 → SepProp) :
    (∀ₛ x, (A x ∗ B x) -∗ C x) ⊢ (∀ₛ x, (B x ∗ A x) -∗ C x) := by
  reframe_wand_ac

end SmokeTests
