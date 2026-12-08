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
# Upward & Downward Indexed Array Combinators (`ProofLib.Sep.Array`)

Provides per-slot address-indexed spatial arrays (`PtsToArrayAt`, `PtsToArray`, `PtsToArrayBelow`,
and scalar specializations `PtsToU64Array`, `PtsToU64ArrayBelow`, `PtsToQ128Array`,
`PtsToQ128ArrayBelow`) whose element focus and update equations require zero pointer-wraparound
side conditions, together with `ptsTo_array_focus` and `ptsTo_array_unfocus` tactics.
-/

public section

namespace Carbon

/-! ## Core Indexed Array & Hole Combinators -/

/-- Spatial array over `xs` whose `(startIdx + k)`-th element lives at `addrOf (startIdx + k)`. -/
@[expose] def PtsToArrayAt {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) : List α → SepProp
  | [] => emp
  | x :: xs =>
      ptsTo (addrOf startIdx) dq (encode x) ∗
      PtsToArrayAt addrOf dq encode (startIdx + 1) xs

/-- Auxiliary spatial array context with relative index `relIdx` removed. -/
@[expose] def PtsToArrayHoleAux {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) : List α → Nat → SepProp
  | [], _ => emp
  | _ :: xs, 0 => PtsToArrayAt addrOf dq encode (startIdx + 1) xs
  | x :: xs, i + 1 =>
      ptsTo (addrOf startIdx) dq (encode x) ∗
      PtsToArrayHoleAux addrOf dq encode (startIdx + 1) xs i

/-- Spatial array hole left behind when focusing relative element `i < xs.length` of
    `PtsToArrayAt addrOf dq encode startIdx xs`. -/
@[expose] def PtsToArrayHole {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) (i : Nat) : SepProp :=
  ⌜i < xs.length⌝ ∗ PtsToArrayHoleAux addrOf dq encode startIdx xs i

/-- Upward-strided spatial array starting at `base`, placing element `i` at
    `base + BitVec.ofNat 64 (stride * i)`. -/
@[expose] def PtsToArray {α : Type} (base : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs : List α) : SepProp :=
  PtsToArrayAt (fun i => base + BitVec.ofNat 64 (stride * i)) dq encode 0 xs

/-- Downward-strided spatial array below `topPtr`, placing element `i` at
    `topPtr - BitVec.ofNat 64 (stride * (i + 1))`. -/
@[expose] def PtsToArrayBelow {α : Type} (topPtr : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs : List α) : SepProp :=
  PtsToArrayAt (fun i => topPtr - BitVec.ofNat 64 (stride * (i + 1))) dq encode 0 xs

/-- Encode a pair of 64-bit little-endian words `(lo, hi)` as 16 bytes. -/
@[expose] def encodeU64Pair (p : BitVec 64 × BitVec 64) : List (BitVec 8) :=
  Arm64.leBytes64 p.1 ++ Arm64.leBytes64 p.2

/-- Upward-indexed array of 64-bit little-endian words (`stride = 8`). -/
abbrev PtsToU64Array (base : BitVec 64) (dq : Dfrac) (xs : List (BitVec 64)) : SepProp :=
  PtsToArray base dq 8 Arm64.leBytes64 xs

/-- Downward-indexed array of 64-bit little-endian words (`stride = 8`) below `topPtr`. -/
abbrev PtsToU64ArrayBelow (topPtr : BitVec 64) (dq : Dfrac)
    (xs : List (BitVec 64)) : SepProp :=
  PtsToArrayBelow topPtr dq 8 Arm64.leBytes64 xs

/-- Upward-indexed array of 128-bit little-endian SIMD/quad words (`stride = 16`). -/
abbrev PtsToQ128Array (base : BitVec 64) (dq : Dfrac)
    (xs : List (BitVec 128)) : SepProp :=
  PtsToArray base dq 16 Arm64.leBytes128 xs

/-- Downward-indexed array of 128-bit little-endian SIMD/quad words (`stride = 16`) below `topPtr`. -/
abbrev PtsToQ128ArrayBelow (topPtr : BitVec 64) (dq : Dfrac)
    (xs : List (BitVec 128)) : SepProp :=
  PtsToArrayBelow topPtr dq 16 Arm64.leBytes128 xs

/-- Upward-indexed array of 16-byte `(BitVec 64 × BitVec 64)` pairs (`stride = 16`). -/
abbrev PtsToU64PairArray (base : BitVec 64) (dq : Dfrac)
    (xs : List (BitVec 64 × BitVec 64)) : SepProp :=
  PtsToArray base dq 16 encodeU64Pair xs

/-- Downward-indexed array of 16-byte `(BitVec 64 × BitVec 64)` pairs (`stride = 16`) below `topPtr`. -/
abbrev PtsToU64PairArrayBelow (topPtr : BitVec 64) (dq : Dfrac)
    (xs : List (BitVec 64 × BitVec 64)) : SepProp :=
  PtsToArrayBelow topPtr dq 16 encodeU64Pair xs

/-- Rewrite `BitVec.ofNat 64 0` to `0#64` for array slot offset normalization. -/
theorem array_bv64_ofNat_zero : BitVec.ofNat 64 0 = 0#64 := rfl

/-- Universe-polymorphic `List` indexing wrapper `xs[i]'hi` used when building `ptsTo_array_focus` proof terms. -/
@[expose] def arrayListGetElem.{u} {α : Type u} (xs : List α) (i : Nat) (hi : i < xs.length) : α :=
  xs[i]'hi

/-- Split a 128-bit little-endian encoding `leBytes128 (q1 ++ q0)` into low/high 64-bit chunks `leBytes64 q0 ++ leBytes64 q1`. -/
theorem array_leBytes128_append64 (q1 q0 : BitVec 64) :
    Arm64.leBytes128 (q1 ++ q0) = Arm64.leBytes64 q0 ++ Arm64.leBytes64 q1 := by
  unfold Arm64.leBytes128
  have hlo : (q1 ++ q0).extractLsb' 0 64 = q0 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
    simp [hi]
  have hhi : (q1 ++ q0).extractLsb' 64 64 = q1 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    rw [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
    have hge : ¬ (64 + i < 64) := by omega
    have hsub : 64 + i - 64 = i := by omega
    simp [hi, hge, hsub]
  rw [hlo, hhi]

/-! ## Persistence Instances (`.discarded`) -/

/-- Read-only `.discarded` `PtsToArrayAt` is persistent (`SepPersistent`). -/
instance instSepPersistentPtsToArrayAt {α : Type} (addrOf : Nat → BitVec 64)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) :
    SepPersistent (PtsToArrayAt addrOf .discarded encode startIdx xs) := by
  induction xs generalizing startIdx with
  | nil =>
    unfold PtsToArrayAt
    infer_instance
  | cons x xs ih =>
    unfold PtsToArrayAt
    have _ := ih (startIdx + 1)
    infer_instance

/-- Read-only `.discarded` `PtsToArrayHoleAux` is persistent (`SepPersistent`). -/
instance instSepPersistentPtsToArrayHoleAux {α : Type} (addrOf : Nat → BitVec 64)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) (i : Nat) :
    SepPersistent (PtsToArrayHoleAux addrOf .discarded encode startIdx xs i) := by
  induction xs generalizing startIdx i with
  | nil =>
    unfold PtsToArrayHoleAux
    infer_instance
  | cons x xs ih =>
    cases i with
    | zero =>
      unfold PtsToArrayHoleAux
      infer_instance
    | succ j =>
      unfold PtsToArrayHoleAux
      have _ := ih (startIdx + 1) j
      infer_instance

/-- Read-only `.discarded` `PtsToArrayHole` is persistent (`SepPersistent`). -/
instance instSepPersistentPtsToArrayHole {α : Type} (addrOf : Nat → BitVec 64)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) (i : Nat) :
    SepPersistent (PtsToArrayHole addrOf .discarded encode startIdx xs i) := by
  unfold PtsToArrayHole
  infer_instance

/-- Read-only `.discarded` upward `PtsToArray` is persistent (`SepPersistent`). -/
instance instSepPersistentPtsToArray {α : Type} (base : BitVec 64) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs : List α) :
    SepPersistent (PtsToArray base .discarded stride encode xs) := by
  unfold PtsToArray
  infer_instance

/-- Read-only `.discarded` downward `PtsToArrayBelow` is persistent (`SepPersistent`). -/
instance instSepPersistentPtsToArrayBelow {α : Type} (topPtr : BitVec 64) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs : List α) :
    SepPersistent (PtsToArrayBelow topPtr .discarded stride encode xs) := by
  unfold PtsToArrayBelow
  infer_instance

/-- `SepNoStop` instance for `PtsToArrayAt`. -/
instance instSepNoStopPtsToArrayAt {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) :
    SepNoStop (PtsToArrayAt addrOf dq encode startIdx xs) := by
  induction xs generalizing startIdx with
  | nil =>
    unfold PtsToArrayAt
    infer_instance
  | cons x xs ih =>
    unfold PtsToArrayAt
    have _ := ih (startIdx + 1)
    infer_instance

/-- `SepNoStop` instance for `PtsToArrayHoleAux`. -/
instance instSepNoStopPtsToArrayHoleAux {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) (i : Nat) :
    SepNoStop (PtsToArrayHoleAux addrOf dq encode startIdx xs i) := by
  induction xs generalizing startIdx i with
  | nil =>
    unfold PtsToArrayHoleAux
    infer_instance
  | cons x xs ih =>
    cases i with
    | zero =>
      unfold PtsToArrayHoleAux
      infer_instance
    | succ j =>
      unfold PtsToArrayHoleAux
      have _ := ih (startIdx + 1) j
      infer_instance

/-- `SepNoStop` instance for `PtsToArrayHole`. -/
instance instSepNoStopPtsToArrayHole {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) (i : Nat) :
    SepNoStop (PtsToArrayHole addrOf dq encode startIdx xs i) := by
  unfold PtsToArrayHole
  infer_instance

/-- `SepNoStop` instance for `PtsToArray`. -/
instance instSepNoStopPtsToArray {α : Type} (base : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs : List α) :
    SepNoStop (PtsToArray base dq stride encode xs) := by
  unfold PtsToArray
  infer_instance

/-- `SepNoStop` instance for `PtsToArrayBelow`. -/
instance instSepNoStopPtsToArrayBelow {α : Type} (topPtr : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs : List α) :
    SepNoStop (PtsToArrayBelow topPtr dq stride encode xs) := by
  unfold PtsToArrayBelow
  infer_instance

/-! ## Zero-Wraparound Focus, Unfocus, and Update Equations (`PtsToArrayAt`) -/

/-- Address-function extensionality for `PtsToArrayAt`: equal slot addresses over `k < xs.length` give equal `SepProp`s. -/
theorem PtsToArrayAt_ext_addr {α : Type} {f g : Nat → BitVec 64} {dq : Dfrac}
    {encode : α → List (BitVec 8)} {s1 s2 : Nat} {xs : List α}
    (hfg : ∀ k, k < xs.length → f (s1 + k) = g (s2 + k)) :
    PtsToArrayAt f dq encode s1 xs = PtsToArrayAt g dq encode s2 xs := by
  induction xs generalizing s1 s2 with
  | nil => rfl
  | cons x xs ih =>
    simp only [PtsToArrayAt]
    have h0 : f s1 = g s2 := by
      simpa only [Nat.add_zero] using hfg 0 (Nat.zero_lt_succ _)
    have hrest : PtsToArrayAt f dq encode (s1 + 1) xs =
        PtsToArrayAt g dq encode (s2 + 1) xs := by
      apply ih
      intro k hk
      have hidx1 : (s1 + 1) + k = s1 + (k + 1) := by omega
      have hidx2 : (s2 + 1) + k = s2 + (k + 1) := by omega
      rw [hidx1, hidx2]
      exact hfg (k + 1) (Nat.succ_lt_succ hk)
    rw [h0, hrest]

private theorem PtsToArrayAt_focus_aux {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) (i : Nat)
    (hi : i < xs.length) :
    PtsToArrayAt addrOf dq encode startIdx xs =
      (ptsTo (addrOf (startIdx + i)) dq (encode (xs[i]'hi)) ∗
       PtsToArrayHoleAux addrOf dq encode startIdx xs i) := by
  induction xs generalizing startIdx i with
  | nil => cases hi
  | cons x xs ih =>
    cases i with
    | zero =>
      simp only [PtsToArrayAt, PtsToArrayHoleAux, Nat.add_zero, List.getElem_cons_zero]
    | succ j =>
      have hj : j < xs.length := Nat.lt_of_succ_lt_succ hi
      simp only [PtsToArrayAt, PtsToArrayHoleAux, List.getElem_cons_succ]
      rw [ih (startIdx + 1) j hj]
      have hidx : (startIdx + 1) + j = startIdx + (j + 1) := by omega
      rw [hidx, ← sepConj_assoc,
          sepConj_comm (ptsTo (addrOf startIdx) dq (encode x))
            (ptsTo (addrOf (startIdx + (j + 1))) dq (encode (xs[j]'hj))),
          sepConj_assoc]

/-- Updating the omitted element `i` via `xs.set i v` leaves the array hole `PtsToArrayHoleAux` unchanged. -/
theorem PtsToArrayHoleAux_set {α : Type} (addrOf : Nat → BitVec 64) (dq : Dfrac)
    (encode : α → List (BitVec 8)) (startIdx : Nat) (xs : List α) (i : Nat) (v : α) :
    PtsToArrayHoleAux addrOf dq encode startIdx (xs.set i v) i =
      PtsToArrayHoleAux addrOf dq encode startIdx xs i := by
  induction xs generalizing startIdx i with
  | nil => simp [PtsToArrayHoleAux]
  | cons x xs ih =>
    cases i with
    | zero => simp [PtsToArrayHoleAux]
    | succ j =>
      simp only [List.set_cons_succ, PtsToArrayHoleAux]
      rw [ih (startIdx + 1) j]

/-- Focus element `i < xs.length` out of `PtsToArrayAt` as `ptsTo (addrOf (startIdx + i))` plus `PtsToArrayHole`. -/
theorem PtsToArrayAt_focus_eq {α : Type} {addrOf : Nat → BitVec 64} {dq : Dfrac}
    {encode : α → List (BitVec 8)} {startIdx : Nat} {xs : List α} {i : Nat}
    (hi : i < xs.length) :
    PtsToArrayAt addrOf dq encode startIdx xs =
      (ptsTo (addrOf (startIdx + i)) dq (encode (xs[i]'hi)) ∗
       PtsToArrayHole addrOf dq encode startIdx xs i) := by
  unfold PtsToArrayHole
  have hpure : ⌜i < xs.length⌝ = (emp : SepProp) := by
    have hp : (i < xs.length) = True := propext ⟨fun _ => trivial, fun _ => hi⟩
    rw [hp, pure_true]
  rw [hpure, emp_sepConj]
  exact PtsToArrayAt_focus_aux addrOf dq encode startIdx xs i hi

/-- Unfocus an unmodified element back into `PtsToArrayHole` to restore `PtsToArrayAt` for any `dq : Dfrac`. -/
theorem PtsToArrayHole_unfocus_ro {α : Type} {addrOf : Nat → BitVec 64} {dq : Dfrac}
    {encode : α → List (BitVec 8)} {startIdx : Nat} {xs : List α} {i : Nat}
    {addr : BitVec 64} {bs : List (BitVec 8)}
    (haddr : addr = addrOf (startIdx + i))
    (hbs : ∀ (hi : i < xs.length), bs = encode (xs[i]'hi)) :
    (ptsTo addr dq bs ∗ PtsToArrayHole addrOf dq encode startIdx xs i) ⊢
      PtsToArrayAt addrOf dq encode startIdx xs := by
  subst haddr
  unfold PtsToArrayHole
  rw [← sepConj_assoc,
      sepConj_comm (ptsTo (addrOf (startIdx + i)) dq bs) ⌜i < xs.length⌝,
      sepConj_assoc, pure_sepConj_left_iff]
  intro hi
  rw [hbs hi, ← PtsToArrayAt_focus_aux addrOf dq encode startIdx xs i hi]
  exact Entails.rfl

/-- Unfocus a modified element `v` into `PtsToArrayHole` to obtain `PtsToArrayAt` over `xs.set i v`. -/
theorem PtsToArrayHole_unfocus_set {α : Type} {addrOf : Nat → BitVec 64} {dq : Dfrac}
    {encode : α → List (BitVec 8)} {startIdx : Nat} {xs : List α} {i : Nat} {v : α}
    {addr : BitVec 64} {bs : List (BitVec 8)}
    (haddr : addr = addrOf (startIdx + i))
    (hbs : bs = encode v) :
    (ptsTo addr dq bs ∗ PtsToArrayHole addrOf dq encode startIdx xs i) ⊢
      PtsToArrayAt addrOf dq encode startIdx (xs.set i v) := by
  subst haddr; subst hbs
  unfold PtsToArrayHole
  rw [← sepConj_assoc,
      sepConj_comm (ptsTo (addrOf (startIdx + i)) dq (encode v)) ⌜i < xs.length⌝,
      sepConj_assoc, pure_sepConj_left_iff]
  intro hi
  have hi' : i < (xs.set i v).length := by simp [hi]
  rw [PtsToArrayAt_focus_aux addrOf dq encode startIdx (xs.set i v) i hi']
  rw [PtsToArrayHoleAux_set, List.getElem_set_self]
  exact Entails.rfl

/-! ## Upward `PtsToArray` Focus, Unfocus, Structural, & Bridge Lemmas -/

/-- Empty upward spatial array `PtsToArray base dq stride encode []` equals `emp`. -/
@[simp]
theorem PtsToArray_nil {α : Type} (base : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) :
    PtsToArray base dq stride encode [] = emp := rfl

/-- Singleton upward spatial array `PtsToArray base dq stride encode [x]` equals `ptsTo base dq (encode x)`. -/
theorem PtsToArray_singleton {α : Type} (base : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (x : α) :
    PtsToArray base dq stride encode [x] = ptsTo base dq (encode x) := by
  simp [PtsToArray, PtsToArrayAt]

/-- Peel the leading element `x` off upward spatial array `PtsToArray base dq stride encode (x :: xs)`. -/
theorem PtsToArray_cons {α : Type} (base : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (x : α) (xs : List α) :
    PtsToArray base dq stride encode (x :: xs) =
      (ptsTo base dq (encode x) ∗
       PtsToArray (base + BitVec.ofNat 64 stride) dq stride encode xs) := by
  unfold PtsToArray
  simp only [PtsToArrayAt, Nat.mul_zero, BitVec.add_zero]
  congr 1
  have hshift : ∀ n (ys : List α),
      PtsToArrayAt (fun i => base + BitVec.ofNat 64 (stride * i)) dq encode (n + 1) ys =
        PtsToArrayAt (fun i => (base + BitVec.ofNat 64 stride) + BitVec.ofNat 64 (stride * i))
          dq encode n ys := by
    intro n ys
    apply PtsToArrayAt_ext_addr
    intro k _
    have hm : stride * ((n + 1) + k) = stride + stride * (n + k) := by
      rw [show (n + 1) + k = 1 + (n + k) by omega, Nat.mul_add, Nat.mul_one]
    rw [hm, BitVec.ofNat_add, ← BitVec.add_assoc]
  exact hshift 0 xs

/-- Split upward spatial array `PtsToArray` over `xs ++ ys` at `base + stride * xs.length`. -/
theorem PtsToArray_append {α : Type} (base : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs ys : List α) :
    PtsToArray base dq stride encode (xs ++ ys) =
      (PtsToArray base dq stride encode xs ∗
       PtsToArray (base + BitVec.ofNat 64 (stride * xs.length)) dq stride encode ys) := by
  induction xs generalizing base with
  | nil =>
    simp [PtsToArray_nil]
  | cons x xs ih =>
    rw [List.cons_append, PtsToArray_cons, PtsToArray_cons, ih, sepConj_assoc]
    have hm : stride * (xs.length + 1) = stride + stride * xs.length := by
      rw [Nat.mul_add, Nat.mul_one, Nat.add_comm]
    rw [List.length_cons, hm, BitVec.ofNat_add, ← BitVec.add_assoc]

/-- Focus element `i` out of upward `PtsToArray` at `addr = base + stride * i` plus `PtsToArrayHole`. -/
theorem PtsToArray_focus_eq {α : Type} {base addr : BitVec 64} {dq : Dfrac} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α} {i : Nat}
    (hi : i < xs.length)
    (haddr : addr = base + BitVec.ofNat 64 (stride * i)) :
    PtsToArray base dq stride encode xs =
      (ptsTo addr dq (encode (xs[i]'hi)) ∗
       PtsToArrayHole (fun j => base + BitVec.ofNat 64 (stride * j)) dq encode 0 xs i) := by
  subst haddr
  unfold PtsToArray
  simpa only [Nat.zero_add] using
    PtsToArrayAt_focus_eq (addrOf := fun j => base + BitVec.ofNat 64 (stride * j))
      (dq := dq) (encode := encode) (startIdx := 0) hi

/-- Focus element `i` out of upward `PtsToArray` with simplified byte list `bs = encode xs[i]`. -/
theorem PtsToArray_focus_eq_bs {α : Type} {base addr : BitVec 64} {dq : Dfrac} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α} {i : Nat} {bs : List (BitVec 8)}
    (hi : i < xs.length)
    (haddr : addr = base + BitVec.ofNat 64 (stride * i))
    (hbs : bs = encode (xs[i]'hi)) :
    PtsToArray base dq stride encode xs =
      (ptsTo addr dq bs ∗
       PtsToArrayHole (fun j => base + BitVec.ofNat 64 (stride * j)) dq encode 0 xs i) := by
  subst hbs
  exact PtsToArray_focus_eq hi haddr

/-- Unfocus an unmodified element back into upward `PtsToArrayHole` to restore `PtsToArray`. -/
theorem PtsToArray_unfocus_ro {α : Type} {base addr : BitVec 64} {dq : Dfrac} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α} {i : Nat} {bs : List (BitVec 8)}
    (haddr : addr = base + BitVec.ofNat 64 (stride * i))
    (hbs : ∀ (hi : i < xs.length), bs = encode (xs[i]'hi)) :
    (ptsTo addr dq bs ∗
     PtsToArrayHole (fun j => base + BitVec.ofNat 64 (stride * j)) dq encode 0 xs i) ⊢
      PtsToArray base dq stride encode xs := by
  unfold PtsToArray
  exact PtsToArrayHole_unfocus_ro (startIdx := 0) (by simpa only [Nat.zero_add] using haddr) hbs

/-- Unfocus a modified element `v` into upward `PtsToArrayHole` to obtain `PtsToArray` over `xs.set i v`. -/
theorem PtsToArray_unfocus_set {α : Type} {base addr : BitVec 64} {dq : Dfrac} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α} {i : Nat} {v : α} {bs : List (BitVec 8)}
    (haddr : addr = base + BitVec.ofNat 64 (stride * i))
    (hbs : bs = encode v) :
    (ptsTo addr dq bs ∗
     PtsToArrayHole (fun j => base + BitVec.ofNat 64 (stride * j)) dq encode 0 xs i) ⊢
      PtsToArray base dq stride encode (xs.set i v) := by
  unfold PtsToArray
  exact PtsToArrayHole_unfocus_set (startIdx := 0) (by simpa only [Nat.zero_add] using haddr) hbs

/-- Focus element `i` of upward `PtsToArray` for read-only access with a magic-wand (`-∗`) closer back to `xs`. -/
theorem PtsToArray_focus_ro {α : Type} {base addr : BitVec 64} {dq : Dfrac} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α} {i : Nat}
    (hi : i < xs.length)
    (haddr : addr = base + BitVec.ofNat 64 (stride * i)) :
    PtsToArray base dq stride encode xs ⊢
      ptsTo addr dq (encode (xs[i]'hi)) ∗
      (ptsTo addr dq (encode (xs[i]'hi)) -∗ PtsToArray base dq stride encode xs) := by
  conv => lhs; rw [PtsToArray_focus_eq hi haddr]
  apply sepConj_mono_right
  apply sepImp_intro
  rw [sepConj_comm]
  exact PtsToArray_unfocus_ro haddr (fun _ => rfl)

/-- Focus element `i` of upward `PtsToArray` for read/write update with a universal magic-wand (`∀ₛ v, ... -∗`) closer. -/
theorem PtsToArray_focus_rw {α : Type} {base addr : BitVec 64} {dq : Dfrac} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α} {i : Nat}
    (hi : i < xs.length)
    (haddr : addr = base + BitVec.ofNat 64 (stride * i)) :
    PtsToArray base dq stride encode xs ⊢
      ptsTo addr dq (encode (xs[i]'hi)) ∗
      (∀ₛ v, ptsTo addr dq (encode v) -∗ PtsToArray base dq stride encode (xs.set i v)) := by
  conv => lhs; rw [PtsToArray_focus_eq hi haddr]
  apply sepConj_mono_right
  apply sepForall_intro
  intro v
  apply sepImp_intro
  rw [sepConj_comm]
  exact PtsToArray_unfocus_set haddr rfl

private theorem flatMap_encode_length {α : Type} {stride : Nat} {encode : α → List (BitVec 8)}
    {xs : List α} (henc : ∀ x ∈ xs, (encode x).length = stride) :
    (xs.flatMap encode).length = stride * xs.length := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    simp only [List.flatMap_cons, List.length_append, List.length_cons]
    rw [henc x List.mem_cons_self, ih (fun y hy => henc y (List.mem_cons_of_mem x hy)),
        Nat.mul_add, Nat.mul_one, Nat.add_comm]

/-- Equate contiguous `ptsTo base dq (xs.flatMap encode)` with upward `PtsToArray` for fixed-stride encodings. -/
theorem ptsTo_flatMap_eq_PtsToArray {α : Type} {base : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α}
    (henc : ∀ x ∈ xs, (encode x).length = stride)
    (h264 : stride * xs.length ≤ 2 ^ 64) :
    ptsTo base dq (xs.flatMap encode) = PtsToArray base dq stride encode xs := by
  induction xs generalizing base with
  | nil =>
    simp [PtsToArray_nil]
  | cons x xs ih =>
    simp only [List.flatMap_cons]
    have hx : (encode x).length = stride := henc x List.mem_cons_self
    have hrest : ∀ y ∈ xs, (encode y).length = stride :=
      fun y hy => henc y (List.mem_cons_of_mem x hy)
    have hlen_rest : (xs.flatMap encode).length = stride * xs.length :=
      flatMap_encode_length hrest
    have hsum : (encode x).length + (xs.flatMap encode).length ≤ 2 ^ 64 := by
      rw [hx, hlen_rest]
      simp only [List.length_cons, Nat.mul_add, Nat.mul_one] at h264
      omega
    have hsub : stride * xs.length ≤ 2 ^ 64 := by
      simp only [List.length_cons, Nat.mul_add, Nat.mul_one] at h264
      omega
    rw [ptsTo_append hsum, hx, ih hrest hsub, PtsToArray_cons]

/-- Convert contiguous `ptsTo base dq (xs.flatMap encode)` to upward `PtsToArray` without an explicit `2 ^ 64` bound. -/
theorem ptsTo_flatMap_entails_PtsToArray {α : Type} {base : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α}
    (henc : ∀ x ∈ xs, (encode x).length = stride) :
    ptsTo base dq (xs.flatMap encode) ⊢ PtsToArray base dq stride encode xs := by
  refine Entails.trans (assert_pure_left (ptsTo_length_le base dq (xs.flatMap encode))) ?_
  rw [pure_sepConj_left_iff]
  intro hlen
  rw [flatMap_encode_length henc] at hlen
  rw [ptsTo_flatMap_eq_PtsToArray henc hlen]
  exact Entails.rfl

/-- Reclaim an exclusive fixed-stride upward `PtsToArray` as uninitialized memory `ptsToUninit` via `|==>`. -/
theorem PtsToArray_to_ptsToUninit {α : Type} {base : BitVec 64} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α}
    (henc : ∀ x ∈ xs, (encode x).length = stride)
    (h264 : stride * xs.length ≤ 2 ^ 64) :
    PtsToArray base .full stride encode xs ⊢ |==> ptsToUninit base (stride * xs.length) := by
  rw [← ptsTo_flatMap_eq_PtsToArray henc h264, ← flatMap_encode_length henc]
  exact ptsTo_uninit_of_full base (xs.flatMap encode)

/-! ## Downward `PtsToArrayBelow` Canonicalization, Focus, Unfocus, & Bridge Lemmas -/

/-- Canonicalize downward array pointer addition `topPtr + (0 - n)` to `topPtr - n`. -/
theorem arrayBelow_addr_add_neg (topPtr : BitVec 64) (n : Nat) :
    topPtr + (BitVec.ofNat 64 0 - BitVec.ofNat 64 n) = topPtr - BitVec.ofNat 64 n := by
  have h0 : BitVec.ofNat 64 0 - BitVec.ofNat 64 n = -BitVec.ofNat 64 n := by
    simp
  rw [h0, BitVec.sub_eq_add_neg]

/-- Step a downward-strided pointer `(topPtr - stride * i) - stride` to `topPtr - stride * (i + 1)`. -/
theorem arrayBelow_addr_step (topPtr : BitVec 64) (stride i : Nat) :
    (topPtr - BitVec.ofNat 64 (stride * i)) - BitVec.ofNat 64 stride =
      topPtr - BitVec.ofNat 64 (stride * (i + 1)) := by
  have hm : stride * (i + 1) = stride * i + stride := by
    rw [Nat.mul_add, Nat.mul_one]
  rw [hm, BitVec.ofNat_add]
  have h1 : ((topPtr - BitVec.ofNat 64 (stride * i) - BitVec.ofNat 64 stride) +
      (BitVec.ofNat 64 (stride * i) + BitVec.ofNat 64 stride)) = topPtr := by
    rw [BitVec.add_comm (BitVec.ofNat 64 (stride * i)) (BitVec.ofNat 64 stride),
        ← BitVec.add_assoc, BitVec.sub_add_cancel, BitVec.sub_add_cancel]
  have h2 := congrArg (· - (BitVec.ofNat 64 (stride * i) + BitVec.ofNat 64 stride)) h1
  simpa only [BitVec.add_sub_cancel] using h2

/-- Step a downward-strided pointer upward by one stride: `(topPtr - stride * (i + 1)) + stride = topPtr - stride * i`. -/
theorem arrayBelow_addr_add_stride (topPtr : BitVec 64) (stride i : Nat) :
    (topPtr - BitVec.ofNat 64 (stride * (i + 1))) + BitVec.ofNat 64 stride =
      topPtr - BitVec.ofNat 64 (stride * i) := by
  rw [← arrayBelow_addr_step, BitVec.sub_add_cancel]

private theorem bv64_ofNat_shl_eq_mul_pow2 (i k : Nat) (hk : k < 64) :
    (BitVec.ofNat 64 i <<< k) = BitVec.ofNat 64 ((2 ^ k) * i) := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_shiftLeft, BitVec.toNat_ofNat, BitVec.toNat_ofNat, Nat.shiftLeft_eq]
  have hmod : (i % 2 ^ 64 * 2 ^ k) % 2 ^ 64 = (i * 2 ^ k) % 2 ^ 64 := by
    rw [Nat.mod_mul_mod]
  have _ := hk
  rw [hmod, Nat.mul_comm]

/-- Canonicalize a 16-byte-strided downward pointer `(topPtr - (i <<< 4)) - 16` to `topPtr - 16 * (i + 1)`. -/
theorem arrayBelow_addr_shl4_step (topPtr : BitVec 64) (i : Nat) :
    (topPtr - (BitVec.ofNat 64 i <<< 4)) - 16#64 =
      topPtr - BitVec.ofNat 64 (16 * (i + 1)) := by
  rw [bv64_ofNat_shl_eq_mul_pow2 i 4 (by omega)]
  exact arrayBelow_addr_step topPtr 16 i

/-- Canonicalize an 8-byte-strided downward pointer `(topPtr - (i <<< 3)) - 8` to `topPtr - 8 * (i + 1)`. -/
theorem arrayBelow_addr_shl3_step (topPtr : BitVec 64) (i : Nat) :
    (topPtr - (BitVec.ofNat 64 i <<< 3)) - 8#64 =
      topPtr - BitVec.ofNat 64 (8 * (i + 1)) := by
  rw [bv64_ofNat_shl_eq_mul_pow2 i 3 (by omega)]
  exact arrayBelow_addr_step topPtr 8 i

/-- Empty downward spatial array `PtsToArrayBelow topPtr dq stride encode []` equals `emp`. -/
@[simp]
theorem PtsToArrayBelow_nil {α : Type} (topPtr : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) :
    PtsToArrayBelow topPtr dq stride encode [] = emp := rfl

/-- Singleton downward spatial array `PtsToArrayBelow topPtr dq stride encode [x]` lives at `topPtr - stride`. -/
theorem PtsToArrayBelow_singleton {α : Type} (topPtr : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (x : α) :
    PtsToArrayBelow topPtr dq stride encode [x] =
      ptsTo (topPtr - BitVec.ofNat 64 stride) dq (encode x) := by
  simp [PtsToArrayBelow, PtsToArrayAt]

/-- Peel the highest element `x` at `topPtr - stride` off downward spatial array `PtsToArrayBelow`. -/
theorem PtsToArrayBelow_cons {α : Type} (topPtr : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (x : α) (xs : List α) :
    PtsToArrayBelow topPtr dq stride encode (x :: xs) =
      (ptsTo (topPtr - BitVec.ofNat 64 stride) dq (encode x) ∗
       PtsToArrayBelow (topPtr - BitVec.ofNat 64 stride) dq stride encode xs) := by
  unfold PtsToArrayBelow
  simp only [PtsToArrayAt, Nat.zero_add, Nat.mul_one]
  congr 1
  have hshift : ∀ n (ys : List α),
      PtsToArrayAt (fun i => topPtr - BitVec.ofNat 64 (stride * (i + 1))) dq encode (n + 1) ys =
        PtsToArrayAt
          (fun i => (topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * (i + 1)))
          dq encode n ys := by
    intro n ys
    apply PtsToArrayAt_ext_addr
    intro k _
    have hstep := arrayBelow_addr_step topPtr stride ((n + k) + 1)
    have h1 : stride * ((n + k) + 1) = stride + stride * ((n + k) + 1) - stride := by omega
    let _ := h1
    have hsub : (topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * (n + k + 1)) =
        topPtr - BitVec.ofNat 64 (stride * ((n + 1) + k + 1)) := by
      have hm : stride * ((n + 1) + k + 1) = stride + stride * (n + k + 1) := by
        rw [show (n + 1) + k + 1 = 1 + (n + k + 1) by omega, Nat.mul_add, Nat.mul_one]
      rw [hm, BitVec.ofNat_add]
      have hc : (((topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * (n + k + 1))) +
          (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * (n + k + 1)))) = topPtr := by
        rw [BitVec.add_comm (BitVec.ofNat 64 stride),
            ← BitVec.add_assoc, BitVec.sub_add_cancel, BitVec.sub_add_cancel]
      have hc2 := congrArg (· - (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * (n + k + 1)))) hc
      simpa only [BitVec.add_sub_cancel] using hc2
    exact hsub.symm
  exact hshift 0 xs

/-- Split downward spatial array `PtsToArrayBelow` over `xs ++ ys` at `topPtr - stride * xs.length`. -/
theorem PtsToArrayBelow_append {α : Type} (topPtr : BitVec 64) (dq : Dfrac) (stride : Nat)
    (encode : α → List (BitVec 8)) (xs ys : List α) :
    PtsToArrayBelow topPtr dq stride encode (xs ++ ys) =
      (PtsToArrayBelow topPtr dq stride encode xs ∗
       PtsToArrayBelow (topPtr - BitVec.ofNat 64 (stride * xs.length)) dq stride encode ys) := by
  induction xs generalizing topPtr with
  | nil =>
    simp [PtsToArrayBelow_nil]
  | cons x xs ih =>
    rw [List.cons_append, PtsToArrayBelow_cons, PtsToArrayBelow_cons, ih, sepConj_assoc]
    have haddr : (topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * xs.length) =
        topPtr - BitVec.ofNat 64 (stride * (xs.length + 1)) := by
      have hm : stride * (xs.length + 1) = stride + stride * xs.length := by
        rw [Nat.mul_add, Nat.mul_one, Nat.add_comm]
      rw [hm, BitVec.ofNat_add]
      have hc : (((topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * xs.length)) +
          (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * xs.length))) = topPtr := by
        rw [BitVec.add_comm (BitVec.ofNat 64 stride),
            ← BitVec.add_assoc, BitVec.sub_add_cancel, BitVec.sub_add_cancel]
      have hc2 := congrArg (· - (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * xs.length))) hc
      simpa only [BitVec.add_sub_cancel] using hc2
    rw [List.length_cons, haddr]

/-- Focus element `i` out of downward `PtsToArrayBelow` at `topPtr - stride * (i + 1)` plus `PtsToArrayHole`. -/
theorem PtsToArrayBelow_focus_eq {α : Type} {topPtr addr : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α} {i : Nat}
    (hi : i < xs.length)
    (haddr : addr = topPtr - BitVec.ofNat 64 (stride * (i + 1))) :
    PtsToArrayBelow topPtr dq stride encode xs =
      (ptsTo addr dq (encode (xs[i]'hi)) ∗
       PtsToArrayHole (fun j => topPtr - BitVec.ofNat 64 (stride * (j + 1))) dq encode 0 xs i) := by
  subst haddr
  unfold PtsToArrayBelow
  simpa only [Nat.zero_add] using
    PtsToArrayAt_focus_eq (addrOf := fun j => topPtr - BitVec.ofNat 64 (stride * (j + 1)))
      (dq := dq) (encode := encode) (startIdx := 0) hi

/-- Focus element `i` out of downward `PtsToArrayBelow` with simplified byte list `bs = encode xs[i]`. -/
theorem PtsToArrayBelow_focus_eq_bs {α : Type} {topPtr addr : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α} {i : Nat} {bs : List (BitVec 8)}
    (hi : i < xs.length)
    (haddr : addr = topPtr - BitVec.ofNat 64 (stride * (i + 1)))
    (hbs : bs = encode (xs[i]'hi)) :
    PtsToArrayBelow topPtr dq stride encode xs =
      (ptsTo addr dq bs ∗
       PtsToArrayHole (fun j => topPtr - BitVec.ofNat 64 (stride * (j + 1))) dq encode 0 xs i) := by
  subst hbs
  exact PtsToArrayBelow_focus_eq hi haddr

/-- Unfocus an unmodified element back into downward `PtsToArrayHole` to restore `PtsToArrayBelow`. -/
theorem PtsToArrayBelow_unfocus_ro {α : Type} {topPtr addr : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α} {i : Nat}
    {bs : List (BitVec 8)}
    (haddr : addr = topPtr - BitVec.ofNat 64 (stride * (i + 1)))
    (hbs : ∀ (hi : i < xs.length), bs = encode (xs[i]'hi)) :
    (ptsTo addr dq bs ∗
     PtsToArrayHole (fun j => topPtr - BitVec.ofNat 64 (stride * (j + 1))) dq encode 0 xs i) ⊢
      PtsToArrayBelow topPtr dq stride encode xs := by
  unfold PtsToArrayBelow
  exact PtsToArrayHole_unfocus_ro (startIdx := 0) (by simpa only [Nat.zero_add] using haddr) hbs

/-- Unfocus a modified element `v` into downward `PtsToArrayHole` to obtain `PtsToArrayBelow` over `xs.set i v`. -/
theorem PtsToArrayBelow_unfocus_set {α : Type} {topPtr addr : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α} {i : Nat} {v : α}
    {bs : List (BitVec 8)}
    (haddr : addr = topPtr - BitVec.ofNat 64 (stride * (i + 1)))
    (hbs : bs = encode v) :
    (ptsTo addr dq bs ∗
     PtsToArrayHole (fun j => topPtr - BitVec.ofNat 64 (stride * (j + 1))) dq encode 0 xs i) ⊢
      PtsToArrayBelow topPtr dq stride encode (xs.set i v) := by
  unfold PtsToArrayBelow
  exact PtsToArrayHole_unfocus_set (startIdx := 0) (by simpa only [Nat.zero_add] using haddr) hbs

/-- Focus element `i` of downward `PtsToArrayBelow` for read-only access with a magic-wand (`-∗`) closer. -/
theorem PtsToArrayBelow_focus_ro {α : Type} {topPtr addr : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α} {i : Nat}
    (hi : i < xs.length)
    (haddr : addr = topPtr - BitVec.ofNat 64 (stride * (i + 1))) :
    PtsToArrayBelow topPtr dq stride encode xs ⊢
      ptsTo addr dq (encode (xs[i]'hi)) ∗
      (ptsTo addr dq (encode (xs[i]'hi)) -∗ PtsToArrayBelow topPtr dq stride encode xs) := by
  conv => lhs; rw [PtsToArrayBelow_focus_eq hi haddr]
  apply sepConj_mono_right
  apply sepImp_intro
  rw [sepConj_comm]
  exact PtsToArrayBelow_unfocus_ro haddr (fun _ => rfl)

/-- Focus element `i` of downward `PtsToArrayBelow` for read/write update with a universal magic-wand (`∀ₛ v, ... -∗`) closer. -/
theorem PtsToArrayBelow_focus_rw {α : Type} {topPtr addr : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α} {i : Nat}
    (hi : i < xs.length)
    (haddr : addr = topPtr - BitVec.ofNat 64 (stride * (i + 1))) :
    PtsToArrayBelow topPtr dq stride encode xs ⊢
      ptsTo addr dq (encode (xs[i]'hi)) ∗
      (∀ₛ v, ptsTo addr dq (encode v) -∗
        PtsToArrayBelow topPtr dq stride encode (xs.set i v)) := by
  conv => lhs; rw [PtsToArrayBelow_focus_eq hi haddr]
  apply sepConj_mono_right
  apply sepForall_intro
  intro v
  apply sepImp_intro
  rw [sepConj_comm]
  exact PtsToArrayBelow_unfocus_set haddr rfl

/-- Equate contiguous `ptsTo` over reversed `xs.reverse.flatMap encode` below `topPtr` with downward `PtsToArrayBelow`. -/
theorem ptsTo_flatMap_reverse_eq_PtsToArrayBelow {α : Type} {topPtr : BitVec 64} {dq : Dfrac}
    {stride : Nat} {encode : α → List (BitVec 8)} {xs : List α}
    (henc : ∀ x ∈ xs, (encode x).length = stride)
    (h264 : stride * xs.length ≤ 2 ^ 64) :
    ptsTo (topPtr - BitVec.ofNat 64 (stride * xs.length)) dq (xs.reverse.flatMap encode) =
      PtsToArrayBelow topPtr dq stride encode xs := by
  induction xs generalizing topPtr with
  | nil =>
    simp [PtsToArrayBelow_nil]
  | cons x xs ih =>
    simp only [List.reverse_cons, List.flatMap_append, List.flatMap_singleton, List.length_cons]
    have hx : (encode x).length = stride := henc x List.mem_cons_self
    have hrest : ∀ y ∈ xs, (encode y).length = stride :=
      fun y hy => henc y (List.mem_cons_of_mem x hy)
    have hrev_mem : ∀ y ∈ xs.reverse, (encode y).length = stride := by
      intro y hy; exact hrest y (List.mem_reverse.mp hy)
    have hlen_rev : (xs.reverse.flatMap encode).length = stride * xs.length := by
      rw [flatMap_encode_length hrev_mem, List.length_reverse]
    have hsum : (xs.reverse.flatMap encode).length + (encode x).length ≤ 2 ^ 64 := by
      rw [hlen_rev, hx]
      simp only [List.length_cons, Nat.mul_add, Nat.mul_one] at h264
      omega
    have hsub : stride * xs.length ≤ 2 ^ 64 := by
      simp only [List.length_cons, Nat.mul_add, Nat.mul_one] at h264
      omega
    rw [ptsTo_append hsum, hlen_rev]
    have htop_last :
        (topPtr - BitVec.ofNat 64 (stride * (xs.length + 1))) + BitVec.ofNat 64 (stride * xs.length) =
          topPtr - BitVec.ofNat 64 stride := by
      have hm : stride * (xs.length + 1) = stride + stride * xs.length := by
        rw [Nat.mul_add, Nat.mul_one, Nat.add_comm]
      rw [hm, BitVec.ofNat_add]
      have hc : (((topPtr - (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * xs.length))) +
          BitVec.ofNat 64 (stride * xs.length)) + BitVec.ofNat 64 stride) = topPtr := by
        rw [BitVec.add_assoc, BitVec.add_comm (BitVec.ofNat 64 (stride * xs.length)),
            BitVec.sub_add_cancel]
      have hc2 := congrArg (· - BitVec.ofNat 64 stride) hc
      simpa only [BitVec.add_sub_cancel] using hc2
    have htop_init :
        topPtr - BitVec.ofNat 64 (stride * (xs.length + 1)) =
          (topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * xs.length) := by
      have hm2 : stride * (xs.length + 1) = stride + stride * xs.length := by
        rw [Nat.mul_add, Nat.mul_one, Nat.add_comm]
      rw [hm2, BitVec.ofNat_add]
      have hc : (((topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * xs.length)) +
          (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * xs.length))) = topPtr := by
        rw [BitVec.add_comm (BitVec.ofNat 64 stride),
            ← BitVec.add_assoc, BitVec.sub_add_cancel, BitVec.sub_add_cancel]
      have hc2 := congrArg (· - (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * xs.length))) hc
      have hc3 : (topPtr - BitVec.ofNat 64 stride) - BitVec.ofNat 64 (stride * xs.length) =
          topPtr - (BitVec.ofNat 64 stride + BitVec.ofNat 64 (stride * xs.length)) := by
        simpa only [BitVec.add_sub_cancel] using hc2
      exact hc3.symm
    rw [htop_last, htop_init, ih (topPtr := topPtr - BitVec.ofNat 64 stride) hrest hsub,
        sepConj_comm, PtsToArrayBelow_cons]

/-- Reclaim an exclusive fixed-stride downward `PtsToArrayBelow` as uninitialized memory `ptsToUninit` via `|==>`. -/
theorem PtsToArrayBelow_to_ptsToUninit {α : Type} {topPtr : BitVec 64} {stride : Nat}
    {encode : α → List (BitVec 8)} {xs : List α}
    (henc : ∀ x ∈ xs, (encode x).length = stride)
    (h264 : stride * xs.length ≤ 2 ^ 64) :
    PtsToArrayBelow topPtr .full stride encode xs ⊢
      |==> ptsToUninit (topPtr - BitVec.ofNat 64 (stride * xs.length)) (stride * xs.length) := by
  have hrev : ∀ x ∈ xs.reverse, (encode x).length = stride :=
    fun x hx => henc x (List.mem_reverse.mp hx)
  have hlen : (xs.reverse.flatMap encode).length = stride * xs.length := by
    rw [flatMap_encode_length hrev, List.length_reverse]
  rw [← ptsTo_flatMap_reverse_eq_PtsToArrayBelow henc h264, ← hlen]
  exact ptsTo_uninit_of_full _ _

end Carbon

end

/-! ## `MetaM` Engines & Interactive Tactics (`ptsTo_array_focus`, `ptsTo_array_unfocus`) -/

@[expose] public meta section

namespace Carbon.ArrayTacImpl

open Arm64 Lean Meta Elab Tactic

def bv64Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 64)
def bv8Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 8)
def listBv8Ty : Expr := mkApp (mkConst ``List [Level.zero]) bv8Ty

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

inductive ArrayAtomView where
  | upward (elemTy base dq stride encode xs : Expr)
  | downward (elemTy topPtr dq stride encode xs : Expr)
  | generic (elemTy addrOf dq encode startIdx xs : Expr)

/-- Parse `PtsToArray`, `PtsToArrayBelow`, `PtsToArrayAt`, or scalar `@[expose] abbrev` wrappers. -/
partial def asPtsToArrayView? (e : Expr) : MetaM (Option ArrayAtomView) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if c.isAppOfArity ``PtsToArray 6 then
    return some (.upward (c.getArg! 0) (c.getArg! 1) (c.getArg! 2)
      (c.getArg! 3) (c.getArg! 4) (c.getArg! 5))
  if c.isAppOfArity ``PtsToArrayBelow 6 then
    return some (.downward (c.getArg! 0) (c.getArg! 1) (c.getArg! 2)
      (c.getArg! 3) (c.getArg! 4) (c.getArg! 5))
  if c.isAppOfArity ``PtsToArrayAt 6 then
    return some (.generic (c.getArg! 0) (c.getArg! 1) (c.getArg! 2)
      (c.getArg! 3) (c.getArg! 4) (c.getArg! 5))
  if let some nm := c.getAppFn.constName? then
    if nm == ``PtsToU64Array || nm == ``PtsToU64ArrayBelow ||
       nm == ``PtsToQ128Array || nm == ``PtsToQ128ArrayBelow ||
       nm == ``PtsToU64PairArray || nm == ``PtsToU64PairArrayBelow then
      if let some u ← unfoldDefinition? c then
        return (← asPtsToArrayView? u)
  return none

/-- Compute clean slot address `(slotAddr, hAddr)` for upward/downward arrays when constants fold. -/
def mkUpwardSlotAddr (base stride idxExpr : Expr) : MetaM (Expr × Expr) := do
  let rawOff ← mkAppM ``HMul.hMul #[stride, idxExpr]
  let rawAddr ← mkAppM ``HAdd.hAdd #[base, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) rawOff]
  if let (some sN, some iN) := (← evalNatClosed? stride, ← evalNatClosed? idxExpr) then
    let prodN := sN * iN
    if prodN == 0 then
      let hZero : Expr ← do
        let eqTy ← mkEq base rawAddr
        let m ← mkFreshExprSyntheticOpaqueMVar eqTy
        let simpNames := #[``Nat.mul_zero, ``Nat.zero_mul, ``array_bv64_ofNat_zero, ``BitVec.add_zero]
        let mut thms : SimpTheorems := {}
        for nm in simpNames do thms ← thms.addConst nm
        let ctx ← Simp.mkContext (config := { decide := true }) (simpTheorems := #[thms])
        let (res?, _) ← simpGoal m.mvarId! ctx
        match res? with
        | none => Pure.pure (← instantiateMVars m)
        | some _ => Pure.pure (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty rawAddr)
      if (← isDefEq (← inferType hZero) (← mkEq base rawAddr)) then
        return (base, hZero)
    else
      let cleanAddr ← mkAppM ``HAdd.hAdd
        #[base, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit prodN)]
      let hRefl := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty cleanAddr
      return (cleanAddr, hRefl)
  return (rawAddr, mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty rawAddr)

def mkDownwardSlotAddr (topPtr stride idxExpr : Expr) : MetaM (Expr × Expr) := do
  let idxPlus1 ← mkAppM ``HAdd.hAdd #[idxExpr, mkNatLit 1]
  let rawOff ← mkAppM ``HMul.hMul #[stride, idxPlus1]
  let rawAddr ← mkAppM ``HSub.hSub #[topPtr, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) rawOff]
  if let (some sN, some iN) := (← evalNatClosed? stride, ← evalNatClosed? idxExpr) then
    let prodN := sN * (iN + 1)
    let cleanAddr ← mkAppM ``HSub.hSub
      #[topPtr, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit prodN)]
    let hRefl := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty cleanAddr
    return (cleanAddr, hRefl)
  return (rawAddr, mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty rawAddr)

/-- Prove `candAddr = targetAddr` across affine `BitVec 64` forms (`top - (i <<< 4) - 16`, etc.). -/
def proveSlotAddrEq? (candAddr targetAddr : Expr) : MetaM (Option Expr) := do
  let s0 ← saveState
  if (← isDefEq candAddr targetAddr) then
    return some (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty candAddr)
  restoreState s0
  let eqTy ← mkEq candAddr targetAddr
  let m ← mkFreshExprSyntheticOpaqueMVar eqTy
  let simpNames := #[
    ``arrayBelow_addr_add_neg, ``arrayBelow_addr_step, ``arrayBelow_addr_add_stride,
    ``arrayBelow_addr_shl4_step, ``arrayBelow_addr_shl3_step,
    ``BitVec.add_zero, ``BitVec.zero_add, ``BitVec.sub_zero,
    ``BitVec.add_assoc, ``BitVec.ofNat_add, ``array_bv64_ofNat_zero,
    ``Nat.zero_add, ``Nat.add_zero, ``Nat.mul_zero, ``Nat.zero_mul, ``Nat.mul_one, ``Nat.one_mul
  ]
  let mut thms : SimpTheorems := {}
  for nm in simpNames do
    thms ← thms.addConst nm
  let ctx ← Simp.mkContext (config := { decide := true, arith := true }) (simpTheorems := #[thms])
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

/-- Extract concrete `k`-th element if `xs` is a syntactic `List.cons` spine of length `> k`. -/
partial def extractConcreteListElem? (xs : Expr) (k : Nat) : Option Expr :=
  let c := xs.cleanupAnnotations
  if c.isAppOfArity ``List.cons 3 then
    if k == 0 then some (c.getArg! 1)
    else extractConcreteListElem? (c.getArg! 2) (k - 1)
  else
    none

/-- Core implementation of `ptsTo_array_focus i [base]`. -/
def ptsToArrayFocusCore (mvarId : MVarId) (idxExpr : Expr) (baseFilter? : Option Expr) :
    MetaM (List MVarId) := do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "ptsTo_array_focus: expected a `Reaches`, `Entails` (`⊢`), or `SepProp` equality goal"
    let flat ← flattenSepConj preExpr
    let mut hit? : Option ArrayAtomView := none
    for atom in flat.atoms do
      if hit?.isNone then
        if let some v ← asPtsToArrayView? atom then
          let ok ← match baseFilter?, v with
            | none, _ => Pure.pure true
            | some bf, .upward _ b _ _ _ _ => SepTacImpl.matchSubexprControlled b bf
            | some bf, .downward _ t _ _ _ _ => SepTacImpl.matchSubexprControlled t bf
            | some bf, .generic _ af _ _ _ _ => SepTacImpl.matchSubexprControlled af bf
          if ok then
            hit? := some v
    let some view := hit?
      | throwError "ptsTo_array_focus: no matching `PtsToArray` / `PtsToArrayBelow` / `PtsToArrayAt` found in spatial precondition"
    match view with
    | .upward elemTy base dq stride encode xs =>
      let uLvl ← getDecLevel elemTy
      let lenExpr := mkApp2 (mkConst ``List.length [uLvl]) elemTy xs
      let hiTy ← mkAppM ``LT.lt #[idxExpr, lenExpr]
      let mHi ← mkFreshExprSyntheticOpaqueMVar hiTy `hi
      let sg? ← SepTacImpl.tryCloseSideObligation mHi.mvarId!
      let hiPrf ← instantiateMVars mHi
      let (slotAddr, hAddr) ← mkUpwardSlotAddr base stride idxExpr
      let prf ← do
        if let some k ← evalNatClosed? idxExpr then
          if let some elemK := extractConcreteListElem? xs k then
            let bsK := encode.app elemK
            let getElemE := mkApp4 (mkConst ``arrayListGetElem [uLvl]) elemTy xs idxExpr hiPrf
            let eqTy ← mkEq bsK (encode.app getElemE)
            let hBs ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty bsK) eqTy
            Pure.pure (mkAppN (mkConst ``PtsToArray_focus_eq_bs)
              #[elemTy, base, slotAddr, dq, stride, encode, xs, idxExpr, bsK, hiPrf, hAddr, hBs])
          else
            Pure.pure (mkAppN (mkConst ``PtsToArray_focus_eq)
              #[elemTy, base, slotAddr, dq, stride, encode, xs, idxExpr, hiPrf, hAddr])
        else
          Pure.pure (mkAppN (mkConst ``PtsToArray_focus_eq)
            #[elemTy, base, slotAddr, dq, stride, encode, xs, idxExpr, hiPrf, hAddr])
      let gs ← sepRwStepCore mvarId prf
      return gs ++ sg?.toList
    | .downward elemTy topPtr dq stride encode xs =>
      let uLvl ← getDecLevel elemTy
      let lenExpr := mkApp2 (mkConst ``List.length [uLvl]) elemTy xs
      let hiTy ← mkAppM ``LT.lt #[idxExpr, lenExpr]
      let mHi ← mkFreshExprSyntheticOpaqueMVar hiTy `hi
      let sg? ← SepTacImpl.tryCloseSideObligation mHi.mvarId!
      let hiPrf ← instantiateMVars mHi
      let (slotAddr, hAddr) ← mkDownwardSlotAddr topPtr stride idxExpr
      let prf ← do
        if let some k ← evalNatClosed? idxExpr then
          if let some elemK := extractConcreteListElem? xs k then
            let bsK := encode.app elemK
            let getElemE := mkApp4 (mkConst ``arrayListGetElem [uLvl]) elemTy xs idxExpr hiPrf
            let eqTy ← mkEq bsK (encode.app getElemE)
            let hBs ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty bsK) eqTy
            Pure.pure (mkAppN (mkConst ``PtsToArrayBelow_focus_eq_bs)
              #[elemTy, topPtr, slotAddr, dq, stride, encode, xs, idxExpr, bsK, hiPrf, hAddr, hBs])
          else
            Pure.pure (mkAppN (mkConst ``PtsToArrayBelow_focus_eq)
              #[elemTy, topPtr, slotAddr, dq, stride, encode, xs, idxExpr, hiPrf, hAddr])
        else
          Pure.pure (mkAppN (mkConst ``PtsToArrayBelow_focus_eq)
            #[elemTy, topPtr, slotAddr, dq, stride, encode, xs, idxExpr, hiPrf, hAddr])
      let gs ← sepRwStepCore mvarId prf
      return gs ++ sg?.toList
    | .generic elemTy addrOf dq encode startIdx xs =>
      let uLvl ← getDecLevel elemTy
      let lenExpr := mkApp2 (mkConst ``List.length [uLvl]) elemTy xs
      let hiTy ← mkAppM ``LT.lt #[idxExpr, lenExpr]
      let mHi ← mkFreshExprSyntheticOpaqueMVar hiTy `hi
      let sg? ← SepTacImpl.tryCloseSideObligation mHi.mvarId!
      let hiPrf ← instantiateMVars mHi
      let prf := mkAppN (mkConst ``PtsToArrayAt_focus_eq)
        #[elemTy, addrOf, dq, encode, startIdx, xs, idxExpr, hiPrf]
      let gs ← sepRwStepCore mvarId prf
      return gs ++ sg?.toList

/-- Recognize `addrOf` lambda shapes produced by `PtsToArray` vs `PtsToArrayBelow`. -/
inductive HoleKind where
  | upward (base stride : Expr)
  | downward (topPtr stride : Expr)
  | generic

def classifyHoleAddrOf (addrOf startIdx : Expr) : MetaM HoleKind := do
  if (← evalNatClosed? startIdx) != some 0 then
    return .generic
  let c := (← instantiateMVars addrOf).cleanupAnnotations
  let .lam _ _ body _ := c | return .generic
  let bc := body.cleanupAnnotations
  -- Upward: `fun j => base + BitVec.ofNat 64 (stride * j)`
  if bc.isAppOfArity ``HAdd.hAdd 6 then
    let base := bc.getArg! 4
    let rhs := (bc.getArg! 5).cleanupAnnotations
    if !base.hasLooseBVars && rhs.isAppOfArity ``BitVec.ofNat 2 then
      let mulE := (rhs.getArg! 1).cleanupAnnotations
      if mulE.isAppOfArity ``HMul.hMul 6 then
        let stride := mulE.getArg! 4
        let idxBv := (mulE.getArg! 5).cleanupAnnotations
        if !stride.hasLooseBVars && idxBv == .bvar 0 then
          return .upward base stride
  -- Downward: `fun j => topPtr - BitVec.ofNat 64 (stride * (j + 1))`
  if bc.isAppOfArity ``HSub.hSub 6 then
    let topPtr := bc.getArg! 4
    let rhs := (bc.getArg! 5).cleanupAnnotations
    if !topPtr.hasLooseBVars && rhs.isAppOfArity ``BitVec.ofNat 2 then
      let mulE := (rhs.getArg! 1).cleanupAnnotations
      if mulE.isAppOfArity ``HMul.hMul 6 then
        let stride := mulE.getArg! 4
        let addE := (mulE.getArg! 5).cleanupAnnotations
        if !stride.hasLooseBVars && addE.isAppOfArity ``HAdd.hAdd 6 then
          if (addE.getArg! 4).cleanupAnnotations == .bvar 0 &&
             SepTacImpl.asNatLitVal? (addE.getArg! 5) == some 1 then
            return .downward topPtr stride
  return .generic

/-- Try solving `encode ?v = patchBs` cleanly (handling `leBytes64`, `leBytes128`, `encodeU64Pair`,
    and general `isDefEq`). -/
def solveEncodedValue? (elemTy encode patchBs : Expr) :
    MetaM (Option (Expr × Expr)) := do
  let vMVar ← mkFreshExprMVar elemTy
  let encApp := (encode.app vMVar).cleanupAnnotations
  let s0 ← saveState
  if (← isDefEq encApp patchBs) then
    let vInst ← instantiateMVars vMVar
    if !vInst.hasExprMVar then
      let eqTy ← mkEq patchBs (encode.app vInst)
      let hRefl ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty patchBs) eqTy
      return some (vInst, hRefl)
  restoreState s0
  -- Specialize `encodeU64Pair (lo, hi) = leBytes64 lo ++ leBytes64 hi`
  let pc := patchBs.cleanupAnnotations
  if encode.cleanupAnnotations.isConstOf ``encodeU64Pair &&
     pc.isAppOfArity ``HAppend.hAppend 6 then
    let a := (pc.getArg! 4).cleanupAnnotations
    let b := (pc.getArg! 5).cleanupAnnotations
    if a.isAppOfArity ``Arm64.leBytes64 1 && b.isAppOfArity ``Arm64.leBytes64 1 then
      let pairVal ← mkAppM ``Prod.mk #[a.getArg! 0, b.getArg! 0]
      if (← isDefEq (← inferType pairVal) elemTy) then
        let eqTy ← mkEq patchBs (encode.app pairVal)
        let hRefl ← mkExpectedTypeHint
          (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty patchBs) eqTy
        return some (pairVal, hRefl)
  -- Specialize `Arm64.leBytes128 (hi ++ lo) = Arm64.leBytes64 lo ++ Arm64.leBytes64 hi`
  if encode.cleanupAnnotations.isConstOf ``Arm64.leBytes128 &&
     pc.isAppOfArity ``HAppend.hAppend 6 then
    let a := (pc.getArg! 4).cleanupAnnotations
    let b := (pc.getArg! 5).cleanupAnnotations
    if a.isAppOfArity ``Arm64.leBytes64 1 && b.isAppOfArity ``Arm64.leBytes64 1 then
      let lo := a.getArg! 0
      let hi := b.getArg! 0
      let qVal ← mkAppM ``HAppend.hAppend #[hi, lo]
      let hEqSymm ← mkEqSymm (mkApp2 (mkConst ``array_leBytes128_append64) hi lo)
      return some (qVal, hEqSymm)
  return none

/-- Core implementation of `ptsTo_array_unfocus [base]`. -/
def ptsToArrayUnfocusCore (mvarId : MVarId) (baseFilter? : Option Expr) :
    MetaM (List MVarId) := do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "ptsTo_array_unfocus: expected a `Reaches` or `Entails` (`⊢`) goal"
    let flat ← flattenSepConj preExpr
    -- Find `PtsToArrayHole elemTy addrOf dq encode startIdx xs idxExpr`
    let mut holeHit? : Option (Nat × Expr × Expr × Expr × Expr × Expr × Expr × Expr × HoleKind) := none
    for i in [0 : flat.atoms.size] do
      if holeHit?.isNone then
        let c := flat.atoms[i]!.cleanupAnnotations
        if c.isAppOfArity ``PtsToArrayHole 7 then
          let elemTy := c.getArg! 0
          let addrOf := c.getArg! 1
          let dq := c.getArg! 2
          let encode := c.getArg! 3
          let startIdx := c.getArg! 4
          let xs := c.getArg! 5
          let idxExpr := c.getArg! 6
          let hk ← classifyHoleAddrOf addrOf startIdx
          let ok ← match baseFilter?, hk with
            | none, _ => Pure.pure true
            | some bf, .upward b _ => SepTacImpl.matchSubexprControlled b bf
            | some bf, .downward t _ => SepTacImpl.matchSubexprControlled t bf
            | some bf, .generic => SepTacImpl.matchSubexprControlled addrOf bf
          if ok then
            holeHit? := some (i, elemTy, addrOf, dq, encode, startIdx, xs, idxExpr, hk)
    let some (holeIdx, elemTy, addrOf, dq, encode, startIdx, xs, idxExpr, hk) := holeHit?
      | throwError "ptsTo_array_unfocus: no matching `PtsToArrayHole` found in spatial precondition"
    let expectedAddr ← match hk with
      | .upward base stride =>
        mkAppM ``HAdd.hAdd #[base, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64)
          (← mkAppM ``HMul.hMul #[stride, idxExpr])]
      | .downward topPtr stride =>
        mkAppM ``HSub.hSub #[topPtr, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64)
          (← mkAppM ``HMul.hMul #[stride, ← mkAppM ``HAdd.hAdd #[idxExpr, mkNatLit 1]])]
      | .generic =>
        Pure.pure (addrOf.beta #[← mkAppM ``HAdd.hAdd #[startIdx, idxExpr]])
    -- Find matching `ptsTo candAddr dqCand patchBs`
    let mut ptsHit? : Option (Expr × Expr × Expr) := none
    for j in [0 : flat.atoms.size] do
      if j != holeIdx && ptsHit?.isNone then
        if let some (candAddr, dqCand, patchBs) := SepTacImpl.asPtsTo? flat.atoms[j]! then
          if (← SepTacImpl.matchSubexprControlled dqCand dq) then
            if let some hAddr ← proveSlotAddrEq? candAddr expectedAddr then
              ptsHit? := some (candAddr, patchBs, hAddr)
    let some (slotAddr, patchBs, hAddr) := ptsHit?
      | throwError "ptsTo_array_unfocus: no `ptsTo` atom found at `{expectedAddr}` matching array hole"
    -- Check if `patchBs` is unchanged (`∀ hi : idx < xs.length, patchBs = encode (xs[idx]'hi)`)
    let uLvl ← getDecLevel elemTy
    let lenExpr := mkApp2 (mkConst ``List.length [uLvl]) elemTy xs
    let hiTy ← mkAppM ``LT.lt #[idxExpr, lenExpr]
    let roLam? ← withLocalDeclD `hi hiTy fun hiVar => do
      let getElemExpr := mkApp4 (mkConst ``arrayListGetElem [uLvl]) elemTy xs idxExpr hiVar
      let origBs := encode.app getElemExpr
      let s ← saveState
      if (← isDefEq patchBs origBs) then
        let eqTy ← mkEq patchBs origBs
        let hEq ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty patchBs) eqTy
        return some (← mkLambdaFVars #[hiVar] hEq)
      restoreState s
      return none
    if let some hBsRo := roLam? then
      let prf := match hk with
        | .upward base stride =>
          mkAppN (mkConst ``PtsToArray_unfocus_ro)
            #[elemTy, base, slotAddr, dq, stride, encode, xs, idxExpr, patchBs, hAddr, hBsRo]
        | .downward topPtr stride =>
          mkAppN (mkConst ``PtsToArrayBelow_unfocus_ro)
            #[elemTy, topPtr, slotAddr, dq, stride, encode, xs, idxExpr, patchBs, hAddr, hBsRo]
        | .generic =>
          mkAppN (mkConst ``PtsToArrayHole_unfocus_ro)
            #[elemTy, addrOf, dq, encode, startIdx, xs, idxExpr, slotAddr, patchBs, hAddr, hBsRo]
      return (← sepRwStepCore mvarId prf)
    -- Update path: solve `patchBs = encode v`
    let some (vVal, hBsSet) ← solveEncodedValue? elemTy encode patchBs
      | throwError "ptsTo_array_unfocus: could not match slot bytes `{patchBs}` as `{encode} v`"
    let prf := match hk with
      | .upward base stride =>
        mkAppN (mkConst ``PtsToArray_unfocus_set)
          #[elemTy, base, slotAddr, dq, stride, encode, xs, idxExpr, vVal, patchBs, hAddr, hBsSet]
      | .downward topPtr stride =>
        mkAppN (mkConst ``PtsToArrayBelow_unfocus_set)
          #[elemTy, topPtr, slotAddr, dq, stride, encode, xs, idxExpr, vVal, patchBs, hAddr, hBsSet]
      | .generic =>
        mkAppN (mkConst ``PtsToArrayHole_unfocus_set)
          #[elemTy, addrOf, dq, encode, startIdx, xs, idxExpr, vVal, slotAddr, patchBs, hAddr, hBsSet]
    sepRwStepCore mvarId prf

end Carbon.ArrayTacImpl

namespace Carbon

open Lean Elab Tactic

/-- `ptsTo_array_focus <i> [<baseOrTop>]` focuses element `i : Nat` out of a structured strided
    array predicate (`PtsToArray`, `PtsToU64Array`, `PtsToU32Array`, `PtsToQ128Array`,
    `PtsToU64PairArray`, `PtsToArrayBelow`, `PtsTo*ArrayBelow`, or `PtsToArrayAt`) in a `Reaches`
    or `⊢` precondition, producing `ptsTo slotAddr dq (encode xs[i]) ∗ PtsToArrayHole ... xs i`.
    Discharges `i < xs.length` automatically when available in context, or opens a bound subgoal;
    optional `<baseOrTop>` disambiguates when multiple arrays are present.

    **Pitfall:** Requires a `PtsToArray` / `PtsTo*Array` / `PtsToArrayBelow` / `PtsToArrayAt`
    atom — it does **not** work on raw `ptsTo addr dq bytes` byte slices (use `ptsTo_focus` and
    `ptsTo_unfocus` for raw `ptsTo` byte windows). -/
syntax (name := ptsToArrayFocusTac) "ptsTo_array_focus " colGt term:max (ppSpace colGt term:max)? : tactic

/-- `ptsTo_array_unfocus [<baseOrTop>]` folds a focused element `ptsTo` (or `ptsToU*`) and its
    matching `PtsToArrayHole` back into `PtsToArray` / `PtsToArrayBelow` / `PtsToArrayAt`,
    restoring `xs` when unchanged or updating to `xs.set i v'` by inverting standard element
    encoders (`leBytes64`, `leBytes128`, `encodeU64Pair`, etc.).

    **Pitfall:** Pairs only with `ptsTo_array_focus` (`PtsToArrayHole`); to close a raw byte-slice
    zipper (`PtsToFocusedRest`) opened by `ptsTo_focus`, use `ptsTo_unfocus` instead. -/
syntax (name := ptsToArrayUnfocusTac) "ptsTo_array_unfocus" (ppSpace colGt term:max)? : tactic

@[tactic ptsToArrayFocusTac]
def evalPtsToArrayFocus : Tactic := fun stx => do
  match stx with
  | `(tactic| ptsTo_array_focus $iStx) =>
    withMainContext do
      let idxE ← elabTermEnsuringType iStx (mkConst ``Nat)
      let gs ← ArrayTacImpl.ptsToArrayFocusCore (← getMainGoal) idxE none
      replaceMainGoal gs
  | `(tactic| ptsTo_array_focus $iStx $baseStx) =>
    withMainContext do
      let idxE ← elabTermEnsuringType iStx (mkConst ``Nat)
      let baseE ← elabTerm baseStx none
      let gs ← ArrayTacImpl.ptsToArrayFocusCore (← getMainGoal) idxE (some baseE)
      replaceMainGoal gs
  | _ => throwUnsupportedSyntax

@[tactic ptsToArrayUnfocusTac]
def evalPtsToArrayUnfocus : Tactic := fun stx => do
  match stx with
  | `(tactic| ptsTo_array_unfocus) =>
    withMainContext do
      let gs ← ArrayTacImpl.ptsToArrayUnfocusCore (← getMainGoal) none
      replaceMainGoal gs
  | `(tactic| ptsTo_array_unfocus $baseStx) =>
    withMainContext do
      let baseE ← elabTerm baseStx none
      let gs ← ArrayTacImpl.ptsToArrayUnfocusCore (← getMainGoal) (some baseE)
      replaceMainGoal gs
  | _ => throwUnsupportedSyntax

end Carbon

end

/-! ## Self-Contained Smoke Tests (`private`) -/

section SmokeTests

open Carbon

private theorem test_upward_array_focus_unfocus_ro (base : BitVec 64) (dq : Dfrac)
    (xs : List (BitVec 64)) (i : Nat) (hi : i < xs.length) (frame : SepProp) :
    (frame ∗ PtsToU64Array base dq xs) ⊢ (PtsToU64Array base dq xs ∗ frame) := by
  ptsTo_array_focus i base
  ptsTo_array_unfocus base
  sep_perm

private theorem test_downward_array_focus_update (topPtr : BitVec 64)
    (xs : List (BitVec 64 × BitVec 64)) (i : Nat) (hi : i < xs.length)
    (newPair : BitVec 64 × BitVec 64) (frame : SepProp) :
    (frame ∗ PtsToU64PairArrayBelow topPtr .full xs ∗
     (ptsTo (topPtr - BitVec.ofNat 64 (16 * (i + 1))) .full (encodeU64Pair (xs[i]'hi)) -∗
      ptsTo (topPtr - BitVec.ofNat 64 (16 * (i + 1))) .full
        (Arm64.leBytes64 newPair.1 ++ Arm64.leBytes64 newPair.2))) ⊢
    (PtsToU64PairArrayBelow topPtr .full (xs.set i newPair) ∗ frame) := by
  ptsTo_array_focus i topPtr
  sep_apply (sepImp_mp
    (ptsTo (topPtr - BitVec.ofNat 64 (16 * (i + 1))) .full (encodeU64Pair (xs[i]'hi)))
    (ptsTo (topPtr - BitVec.ofNat 64 (16 * (i + 1))) .full
      (Arm64.leBytes64 newPair.1 ++ Arm64.leBytes64 newPair.2)))
  ptsTo_array_unfocus topPtr
  sep_perm

private theorem test_downward_array_reaches (onExit : Arm64.Process.ProcessOutcome → Prop)
    (pc topPtr : BitVec 64) (w0 w1 w2 wNew : BitVec 64) (post : BitVec 64 → SepProp)
    (h : Reaches onExit pc (PtsToU64ArrayBelow topPtr .full [w0, wNew, w2]) post) :
    Reaches onExit pc
      ((ptsTo (topPtr - 16#64) .full (Arm64.leBytes64 w1) -∗ ptsToU64 (topPtr - 16#64) .full wNew) ∗
       PtsToU64ArrayBelow topPtr .full [w0, w1, w2]) post := by
  ptsTo_array_focus 1 topPtr
  sep_apply (sepImp_mp
    (ptsTo (topPtr - 16#64) .full (Arm64.leBytes64 w1))
    (ptsToU64 (topPtr - 16#64) .full wNew))
  ptsTo_array_unfocus topPtr
  refine Reaches.mono_pre ?_ h
  dsimp only [List.set]
  sep_perm

end SmokeTests
