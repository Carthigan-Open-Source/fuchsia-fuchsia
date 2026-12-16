/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic
public import ProofLib.Core.ObjUnit
public import ProofLib.Process.ElfInit
public import ProofLib.Pure.Bytes
public meta import Lean

/-!
# Kernel-Speed ELF64 Loader, `ByteTree` / `SliceTree` Carver, & `AtomId` Lookup (`ProofLib.Process.FastElf`)

- **Layer / Role**: Untrusted whole-binary static linking infrastructure (`ProofLib.Process`,
  kernel-checked definitions and soundness theorems).
- **Purpose & Key Exports**:
  1. Call-by-value WHNF guards (`withNat`, `withList`) and bounded-depth strided list primitives
     (`fastDrop`, `fastLen`, `fastLenAndDrop`, `fastTake`, `fastBytesEq`, `fastGet?`) preventing
     `O(N²)` nested `List.drop` / `HAdd.hAdd` thunks and deep C++ kernel recursion on multi-hundred-KB
     static ELF64 images.
  2. Balanced `ByteTree` (`ByteTree.extractSlice`, `ByteTree.extractSlice_eq_drop_take`) for
     `O(log N + len)` indexed byte-slice extraction.
  3. Symbol-table-free ELF64 descriptor parser and checker (`FastSegDesc`, `FastElfDesc`,
     `fastCheckElfDesc`, `fastCheckElfParse`, `ElfImage.exists_parse_of_fastCheckDesc`,
     `ElfImage.exists_parse_of_fastCheck`, `parse_ok_of_fastCheckElfDesc`) slicing `.symtab` once
     and walking symbol entries linearly in `O(|symtab|)` without allocating `String` names.
  4. Single-pass `O(|seg|)` batch subslice verifiers (`checkSortedSubslices`,
     `checkSegDescSubslices`, and balanced `SliceTree` / `checkSliceTree`) extracting all placed
     slices across `PT_LOAD` segments in one monotonic cursor pass.
  5. `AtomId`-indexed membership and property lookup (`findById`, `forall_of_findById`,
     `mem_of_findById`, `AtomIdTree`) avoiding `CodeAtom.bytes` / `ObjDataAtom.bytes` unfolding,
     together with WHNF-guarded `O(|atom|)` `ObjLink` slice checkers.
-/

public noncomputable section

set_option autoImplicit false

namespace Carbon.Process

open Arm64 Arm64.Process Carbon.ObjLink

/-! ## 1. Call-by-Value WHNF Guards & Bounded-Depth List Primitives -/

/-- Force `n` to a ground `Nat` literal in kernel WHNF (`Nat.casesOn (n + 1)`) before invoking `k`,
    preventing call-by-name duplication of unevaluated arithmetic thunks. Definitionally `k n`. -/
@[expose] def withNat {α : Type} (n : Nat) (k : Nat → α) : α :=
  match n + 1 with
  | 0 => k 0
  | m + 1 => k m

@[simp] theorem withNat_eq {α : Type} (n : Nat) (k : Nat → α) : withNat n k = k n := rfl

/-- Force `xs` to head-normal form (`[]` or `x :: xs'`) once before invoking `k`, preventing
    call-by-name duplication of `List.drop` / `fastDrop` thunks across multiple reads in `k`. -/
@[expose] def withList {α β : Type} : List α → (List α → β) → β
  | [], k => k []
  | x :: xs, k => k (x :: xs)

@[simp] theorem withList_eq {α β : Type} (xs : List α) (k : List α → β) :
    withList xs k = k xs := by
  cases xs <;> rfl

/-- Close a boolean equality goal definitionally equal to `true = true` by assigning
    `@Eq.refl Bool true` directly, deferring boolean reduction to Lean's parallel C++ kernel
    without redundant single-threaded `Meta.isDefEq` evaluation. -/
syntax (name := exactReflTrueTac) "exact_refl_true" : tactic

@[tactic exactReflTrueTac]
meta def evalExactReflTrue : Lean.Elab.Tactic.Tactic := fun _ => do
  let g ← Lean.Elab.Tactic.getMainGoal
  g.assign (Lean.mkApp2 (Lean.mkConst ``Eq.refl [Lean.Level.one])
    (Lean.mkConst ``Bool) (Lean.mkConst ``Bool.true))
  Lean.Elab.Tactic.replaceMainGoal []

/-- Drop up to 4 elements directly via primitive `List.rec` (`0` `_sparseCasesOn` terms, `0`
    `List.cons` allocations, `0` `Nat` counters, symbolic WHNF depth `1`). -/
@[expose] def drop4Raw {α : Type} (xs : List α) : List α :=
  @List.rec α (fun _ => List α) [] (fun _ x1 _ =>
  @List.rec α (fun _ => List α) [] (fun _ x2 _ =>
  @List.rec α (fun _ => List α) [] (fun _ x3 _ =>
  @List.rec α (fun _ => List α) [] (fun _ x4 _ => x4)
  x3) x2) x1) xs

private theorem drop4Raw_eq_drop {α : Type} (xs : List α) :
    drop4Raw xs = xs.drop 4 := by
  rcases xs with _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, xs⟩⟩⟩⟩ <;> rfl

/-- Sequence `step` twice while forcing the midpoint to WHNF first via `List.rec` so C++ kernel
    stack depth is `log₂(K)` on both concrete and symbolic lists. -/
@[expose] def pairStep {α : Type} (step : List α → List α) (xs : List α) : List α :=
  @List.rec α (fun _ => List α) [] (fun h t _ => step (h :: t)) (step xs)

private theorem pairStep_eq {α : Type} {step : List α → List α} {k : Nat}
    (hstep : ∀ ys : List α, step ys = ys.drop k) (xs : List α) :
    pairStep step xs = xs.drop (2 * k) := by
  unfold pairStep
  rw [hstep xs]
  cases hd : xs.drop k with
  | nil =>
    have h : (xs.drop k).drop k = [] := by simp [hd]
    rw [List.drop_drop, show k + k = 2 * k by omega] at h
    exact h.symm
  | cons h t =>
    dsimp only
    rw [hstep (h :: t), ← hd, List.drop_drop]
    congr 1; omega

@[expose] def drop8StepRaw  {α : Type} (xs : List α) : List α := pairStep drop4Raw xs
@[expose] def drop16Raw     {α : Type} (xs : List α) : List α := pairStep drop8StepRaw xs
@[expose] def drop32Raw     {α : Type} (xs : List α) : List α := pairStep drop16Raw xs
@[expose] def drop64Raw     {α : Type} (xs : List α) : List α := pairStep drop32Raw xs
@[expose] def drop128Raw    {α : Type} (xs : List α) : List α := pairStep drop64Raw xs
@[expose] def drop256Raw    {α : Type} (xs : List α) : List α := pairStep drop128Raw xs
@[expose] def drop512Raw    {α : Type} (xs : List α) : List α := pairStep drop256Raw xs
@[expose] def drop1024Raw   {α : Type} (xs : List α) : List α := pairStep drop512Raw xs
@[expose] def drop2048Raw   {α : Type} (xs : List α) : List α := pairStep drop1024Raw xs
@[expose] def drop4096Raw   {α : Type} (xs : List α) : List α := pairStep drop2048Raw xs
@[expose] def drop8192Raw   {α : Type} (xs : List α) : List α := pairStep drop4096Raw xs
@[expose] def drop16384Raw  {α : Type} (xs : List α) : List α := pairStep drop8192Raw xs
@[expose] def drop32768Raw  {α : Type} (xs : List α) : List α := pairStep drop16384Raw xs
@[expose] def drop65536Raw  {α : Type} (xs : List α) : List α := pairStep drop32768Raw xs

private theorem drop8StepRaw_eq  {α : Type} (xs : List α) : drop8StepRaw xs  = xs.drop 8     := pairStep_eq drop4Raw_eq_drop xs
private theorem drop16Raw_eq_drop {α : Type} (xs : List α) : drop16Raw xs     = xs.drop 16    := pairStep_eq drop8StepRaw_eq xs
private theorem drop32Raw_eq     {α : Type} (xs : List α) : drop32Raw xs     = xs.drop 32    := pairStep_eq drop16Raw_eq_drop xs
theorem drop64Raw_eq             {α : Type} (xs : List α) : drop64Raw xs     = xs.drop 64    := pairStep_eq drop32Raw_eq xs
private theorem drop128Raw_eq    {α : Type} (xs : List α) : drop128Raw xs    = xs.drop 128   := pairStep_eq drop64Raw_eq xs
private theorem drop256Raw_eq    {α : Type} (xs : List α) : drop256Raw xs    = xs.drop 256   := pairStep_eq drop128Raw_eq xs
private theorem drop512Raw_eq    {α : Type} (xs : List α) : drop512Raw xs    = xs.drop 512   := pairStep_eq drop256Raw_eq xs
private theorem drop1024Raw_eq   {α : Type} (xs : List α) : drop1024Raw xs   = xs.drop 1024  := pairStep_eq drop512Raw_eq xs
private theorem drop2048Raw_eq   {α : Type} (xs : List α) : drop2048Raw xs   = xs.drop 2048  := pairStep_eq drop1024Raw_eq xs
private theorem drop4096Raw_eq   {α : Type} (xs : List α) : drop4096Raw xs   = xs.drop 4096  := pairStep_eq drop2048Raw_eq xs
private theorem drop8192Raw_eq   {α : Type} (xs : List α) : drop8192Raw xs   = xs.drop 8192  := pairStep_eq drop4096Raw_eq xs
private theorem drop16384Raw_eq  {α : Type} (xs : List α) : drop16384Raw xs  = xs.drop 16384 := pairStep_eq drop8192Raw_eq xs
private theorem drop32768Raw_eq  {α : Type} (xs : List α) : drop32768Raw xs  = xs.drop 32768 := pairStep_eq drop16384Raw_eq xs
private theorem drop65536Raw_eq  {α : Type} (xs : List α) : drop65536Raw xs  = xs.drop 65536 := pairStep_eq drop32768Raw_eq xs

/-- Apply `step` `q` times via primitive `Nat.rec` (`0` `Nat.brecOn`), forcing each intermediate
    list to WHNF. -/
@[expose] def iterDropRaw {α : Type} (step : List α → List α) :
    Nat → List α → List α :=
  @Nat.rec (fun _ => List α → List α)
    (fun xs => xs)
    (fun _ ih xs => @List.rec α (fun _ => List α) [] (fun h t _ => ih (h :: t)) (step xs))

private theorem iterDropRaw_eq {α : Type} {step : List α → List α} {k : Nat}
    (hstep : ∀ ys : List α, step ys = ys.drop k) :
    ∀ (q : Nat) (xs : List α), iterDropRaw step q xs = xs.drop (q * k)
  | 0, xs => by change xs = xs.drop (0 * k); simp
  | q + 1, xs => by
    change @List.rec α (fun _ => List α) [] (fun h t _ => iterDropRaw step q (h :: t)) (step xs) =
      xs.drop ((q + 1) * k)
    rw [hstep xs]
    cases hd : xs.drop k with
    | nil =>
      have h : (xs.drop k).drop (q * k) = [] := by simp [hd]
      rw [List.drop_drop, show k + q * k = (q + 1) * k by rw [Nat.succ_mul, Nat.add_comm]] at h
      exact h.symm
    | cons h t =>
      dsimp only
      rw [iterDropRaw_eq hstep q (h :: t), ← hd, List.drop_drop]
      congr 1
      rw [Nat.succ_mul, Nat.add_comm]

/-- Bounded-depth strided list drop (`fastDrop n xs = xs.drop n`, default `maxRecDepth` on
    multi-MiB lists). -/
@[expose] def fastDrop {α : Type} (n : Nat) (xs : List α) : List α :=
  let xs0 := iterDropRaw drop65536Raw (n / 65536) xs
  let r0  := n % 65536
  let xs1 := iterDropRaw drop16384Raw (r0 / 16384) xs0
  let r1  := r0 % 16384
  let xs2 := iterDropRaw drop4096Raw (r1 / 4096) xs1
  let r2  := r1 % 4096
  let xs3 := iterDropRaw drop1024Raw (r2 / 1024) xs2
  let r3  := r2 % 1024
  let xs4 := iterDropRaw drop256Raw (r3 / 256) xs3
  let r4  := r3 % 256
  let xs5 := iterDropRaw drop64Raw (r4 / 64) xs4
  let r5  := r4 % 64
  let xs6 := iterDropRaw drop16Raw (r5 / 16) xs5
  List.drop (r5 % 16) xs6

theorem fastDrop_eq_drop {α : Type} (n : Nat) (xs : List α) :
    fastDrop n xs = xs.drop n := by
  simp only [fastDrop, iterDropRaw_eq drop65536Raw_eq, iterDropRaw_eq drop16384Raw_eq,
    iterDropRaw_eq drop4096Raw_eq, iterDropRaw_eq drop1024Raw_eq,
    iterDropRaw_eq drop256Raw_eq, iterDropRaw_eq drop64Raw_eq,
    iterDropRaw_eq drop16Raw_eq_drop, List.drop_drop]
  congr 1; omega

@[expose] def countBlocks {α : Type} (step : List α → List α) (k : Nat) :
    Nat → Nat → List α → Nat × List α :=
  @Nat.rec (fun _ => Nat → List α → Nat × List α)
    (fun acc xs => (acc, xs))
    (fun _ ih acc xs =>
      @List.rec α (fun _ => Nat × List α)
        (acc, xs)
        (fun h t _ => withNat (acc + k) fun acc' => ih acc' (h :: t))
        (step xs))

private theorem countBlocks_inv {α : Type} {step : List α → List α} {k : Nat}
    (hstep : ∀ ys : List α, step ys = ys.drop k) :
    ∀ (fuel acc : Nat) (xs : List α),
      (countBlocks step k fuel acc xs).1 + (countBlocks step k fuel acc xs).2.length =
        acc + xs.length
  | 0, acc, xs => rfl
  | fuel + 1, acc, xs => by
    change (@List.rec α (fun _ => Nat × List α) (acc, xs)
      (fun h t _ => withNat (acc + k) fun acc' => countBlocks step k fuel acc' (h :: t))
      (step xs)).1 +
      (@List.rec α (fun _ => Nat × List α) (acc, xs)
      (fun h t _ => withNat (acc + k) fun acc' => countBlocks step k fuel acc' (h :: t))
      (step xs)).2.length = acc + xs.length
    rw [hstep xs]
    cases hd : xs.drop k with
    | nil => rfl
    | cons h t =>
      simp only [withNat_eq, countBlocks_inv hstep fuel (acc + k) (h :: t)]
      have hlen : (xs.drop k).length = xs.length - k := List.length_drop
      rw [hd, List.length_cons] at hlen
      rw [List.length_cons]
      omega

/-- Bounded-depth block-strided list length (`fastLen xs = xs.length`, default `maxRecDepth` up to
    `16 MiB`). -/
@[expose] def fastLen {α : Type} (xs : List α) : Nat :=
  let (a0, r0) := countBlocks drop65536Raw 65536 256 0 xs
  let (a1, r1) := countBlocks drop4096Raw  4096  16  a0 r0
  let (a2, r2) := countBlocks drop256Raw   256   16  a1 r1
  let (a3, r3) := countBlocks drop16Raw    16    16  a2 r2
  a3 + r3.length

theorem fastLen_eq_length {α : Type} (xs : List α) : fastLen xs = xs.length := by
  unfold fastLen
  have h0 := countBlocks_inv (α := α) drop65536Raw_eq 256 0 xs
  cases hc0 : countBlocks drop65536Raw 65536 256 0 xs with | mk a0 r0 =>
  rw [hc0] at h0
  dsimp only at h0 ⊢
  have h1 := countBlocks_inv (α := α) drop4096Raw_eq 16 a0 r0
  cases hc1 : countBlocks drop4096Raw 4096 16 a0 r0 with | mk a1 r1 =>
  rw [hc1] at h1
  dsimp only at h1 ⊢
  have h2 := countBlocks_inv (α := α) drop256Raw_eq 16 a1 r1
  cases hc2 : countBlocks drop256Raw 256 16 a1 r1 with | mk a2 r2 =>
  rw [hc2] at h2
  dsimp only at h2 ⊢
  have h3 := countBlocks_inv (α := α) drop16Raw_eq_drop 16 a2 r2
  cases hc3 : countBlocks drop16Raw 16 16 a2 r2 with | mk a3 r3 =>
  rw [hc3] at h3
  dsimp only at h3 ⊢
  omega

/-- Compute `(bytes.length, bytes.drop off)` in a single pass whenever `off < bytes.length`. -/
@[expose] noncomputable def fastLenAndDrop {α : Type} (off : Nat) (bytes : List α) :
    Nat × List α :=
  withList (fastDrop off bytes) fun tail =>
  match tail with
  | [] => (fastLen bytes, [])
  | b :: bs => (off + (fastLen bs + 1), b :: bs)

theorem fastLenAndDrop_eq {α : Type} (off : Nat) (bytes : List α) :
    fastLenAndDrop off bytes = (bytes.length, bytes.drop off) := by
  unfold fastLenAndDrop
  rw [withList_eq, fastDrop_eq_drop]
  cases hd : bytes.drop off with
  | nil => dsimp only; rw [fastLen_eq_length]
  | cons b bs =>
    dsimp only
    rw [fastLen_eq_length]
    have hlen : (bytes.drop off).length = bytes.length - off := List.length_drop
    rw [hd, List.length_cons] at hlen
    exact Prod.ext (by omega) rfl

/-! ### Monomorphic `BitVec 8` Closed-Lambda Kernel Primitives (`has_loose_bvars() == false`) -/

local macro "peel4B%" x:term:max body:term:max : term =>
  `(@List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x1 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x2 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x3 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x4 _ => $body x4)
    x3) x2) x1) $x)

local macro "peel8B%" x:term:max body:term:max : term =>
  `(@List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x1 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x2 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x3 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x4 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x5 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x6 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x7 _ =>
    @List.rec (BitVec 8) (fun _ => List (BitVec 8)) (@List.nil (BitVec 8)) (fun _ x8 _ => $body x8)
    x7) x6) x5) x4) x3) x2) x1) $x)

private theorem peel8B_cont_eq (k : List (BitVec 8) → List (BitVec 8)) (hk : k [] = [])
    (xs : List (BitVec 8)) :
    (peel8B% xs k) = k (xs.drop 8) := by
  rcases xs with _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _⟩⟩⟩⟩⟩⟩⟩⟩ <;>
    first | rfl | exact hk.symm

@[expose] def drop4B (xs : List (BitVec 8)) : List (BitVec 8) :=
  peel4B% xs (fun y4 => y4)

@[expose] def drop8B (xs : List (BitVec 8)) : List (BitVec 8) :=
  peel8B% xs (fun y8 => y8)

@[expose] def drop32B (xs : List (BitVec 8)) : List (BitVec 8) :=
  peel8B% xs (fun y8 => peel8B% y8 (fun y16 => peel8B% y16 (fun y24 => peel8B% y24 (fun y32 => y32))))

@[expose] def seqB (step : List (BitVec 8) → List (BitVec 8))
    (xs : List (BitVec 8)) : List (BitVec 8) :=
  @List.rec (BitVec 8) (fun _ => List (BitVec 8)) [] (fun h t _ => step (h :: t)) (step xs)

@[expose] def drop16B (xs : List (BitVec 8)) : List (BitVec 8) := seqB drop8B xs

@[expose] def drop24B (xs : List (BitVec 8)) : List (BitVec 8) :=
  @List.rec (BitVec 8) (fun _ => List (BitVec 8)) [] (fun h t _ => drop8B (h :: t)) (drop16B xs)

@[expose] def d64B   (xs : List (BitVec 8)) : List (BitVec 8) := seqB drop32B xs
@[expose] def d128B  (xs : List (BitVec 8)) : List (BitVec 8) := seqB d64B xs
@[expose] def d256B  (xs : List (BitVec 8)) : List (BitVec 8) := seqB d128B xs
@[expose] def d512B  (xs : List (BitVec 8)) : List (BitVec 8) := seqB d256B xs
@[expose] def d1024B (xs : List (BitVec 8)) : List (BitVec 8) := seqB d512B xs
@[expose] def d2048B (xs : List (BitVec 8)) : List (BitVec 8) := seqB d1024B xs
@[expose] def d4096B (xs : List (BitVec 8)) : List (BitVec 8) := seqB d2048B xs
@[expose] def d8192B (xs : List (BitVec 8)) : List (BitVec 8) := seqB d4096B xs
@[expose] def d16384B (xs : List (BitVec 8)) : List (BitVec 8) := seqB d8192B xs
@[expose] def d32768B (xs : List (BitVec 8)) : List (BitVec 8) := seqB d16384B xs
@[expose] def d65536B (xs : List (BitVec 8)) : List (BitVec 8) := seqB d32768B xs

theorem drop4B_eq_drop (xs : List (BitVec 8)) : drop4B xs = xs.drop 4 := by
  rcases xs with _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _⟩⟩⟩⟩ <;> rfl

theorem drop8B_eq_drop (xs : List (BitVec 8)) : drop8B xs = xs.drop 8 := by
  rcases xs with _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _⟩⟩⟩⟩⟩⟩⟩⟩ <;> rfl

private theorem drop32B_eq_drop (xs : List (BitVec 8)) : drop32B xs = xs.drop 32 := by
  unfold drop32B
  rw [peel8B_cont_eq _ rfl, peel8B_cont_eq _ rfl, peel8B_cont_eq _ rfl, peel8B_cont_eq _ rfl]
  simp only [List.drop_drop]

theorem drop16B_eq_drop (xs : List (BitVec 8)) : drop16B xs = xs.drop 16 :=
  pairStep_eq (α := BitVec 8) drop8B_eq_drop xs

theorem drop24B_eq_drop (xs : List (BitVec 8)) : drop24B xs = xs.drop 24 := by
  unfold drop24B
  rw [drop16B_eq_drop xs]
  cases hd : xs.drop 16 with
  | nil =>
    have h : (xs.drop 16).drop 8 = [] := by simp [hd]
    rw [List.drop_drop] at h
    exact h.symm
  | cons h t =>
    dsimp only
    rw [drop8B_eq_drop, ← hd, List.drop_drop]

theorem d64B_eq            (xs : List (BitVec 8)) : d64B xs    = xs.drop 64    := pairStep_eq drop32B_eq_drop xs
private theorem d128B_eq   (xs : List (BitVec 8)) : d128B xs   = xs.drop 128   := pairStep_eq d64B_eq xs
private theorem d256B_eq   (xs : List (BitVec 8)) : d256B xs   = xs.drop 256   := pairStep_eq d128B_eq xs
private theorem d512B_eq   (xs : List (BitVec 8)) : d512B xs   = xs.drop 512   := pairStep_eq d256B_eq xs
private theorem d1024B_eq  (xs : List (BitVec 8)) : d1024B xs  = xs.drop 1024  := pairStep_eq d512B_eq xs
private theorem d2048B_eq  (xs : List (BitVec 8)) : d2048B xs  = xs.drop 2048  := pairStep_eq d1024B_eq xs
private theorem d4096B_eq  (xs : List (BitVec 8)) : d4096B xs  = xs.drop 4096  := pairStep_eq d2048B_eq xs
private theorem d8192B_eq  (xs : List (BitVec 8)) : d8192B xs  = xs.drop 8192  := pairStep_eq d4096B_eq xs
private theorem d16384B_eq (xs : List (BitVec 8)) : d16384B xs = xs.drop 16384 := pairStep_eq d8192B_eq xs
private theorem d32768B_eq (xs : List (BitVec 8)) : d32768B xs = xs.drop 32768 := pairStep_eq d16384B_eq xs
private theorem d65536B_eq (xs : List (BitVec 8)) : d65536B xs = xs.drop 65536 := pairStep_eq d32768B_eq xs

@[expose] def drop1IterB : Nat → List (BitVec 8) → List (BitVec 8) :=
  @Nat.rec (fun _ => List (BitVec 8) → List (BitVec 8))
    (fun xs => xs)
    (fun _ ih xs => @List.rec (BitVec 8) (fun _ => List (BitVec 8)) [] (fun _ t _ => ih t) xs)

private theorem drop1IterB_eq : ∀ (r : Nat) (xs : List (BitVec 8)),
    drop1IterB r xs = xs.drop r
  | 0, _ => rfl
  | _ + 1, [] => rfl
  | r + 1, _ :: t => drop1IterB_eq r t

/-- Monomorphic `BitVec 8` strided drop (`fastDropBytes n xs = xs.drop n`) with closed inner
    `List.rec` lambdas (`0` `instantiate_rev` allocations per byte in kernel WHNF). -/
@[expose] def fastDropBytes (n : Nat) (xs : List (BitVec 8)) : List (BitVec 8) :=
  let xs0 := iterDropRaw d65536B (n / 65536) xs
  let r0  := n % 65536
  let xs1 := iterDropRaw d4096B (r0 / 4096) xs0
  let r1  := r0 % 4096
  let xs2 := iterDropRaw d256B (r1 / 256) xs1
  let r2  := r1 % 256
  let xs3 := iterDropRaw drop32B (r2 / 32) xs2
  drop1IterB (r2 % 32) xs3

theorem fastDropBytes_eq_drop (n : Nat) (xs : List (BitVec 8)) :
    fastDropBytes n xs = xs.drop n := by
  simp only [fastDropBytes, iterDropRaw_eq d65536B_eq, iterDropRaw_eq d4096B_eq,
    iterDropRaw_eq d256B_eq, iterDropRaw_eq drop32B_eq_drop, drop1IterB_eq, List.drop_drop]
  congr 1; omega

/-- Monomorphic `BitVec 8` block-strided length (`fastLenBytes xs = xs.length`). -/
@[expose] def fastLenBytes (xs : List (BitVec 8)) : Nat :=
  let (a0, r0) := countBlocks d65536B 65536 256 0 xs
  let (a1, r1) := countBlocks d4096B  4096  16  a0 r0
  let (a2, r2) := countBlocks d256B   256   16  a1 r1
  let (a3, r3) := countBlocks drop32B 32    8   a2 r2
  a3 + r3.length

theorem fastLenBytes_eq_length (xs : List (BitVec 8)) : fastLenBytes xs = xs.length := by
  unfold fastLenBytes
  have h0 := countBlocks_inv (α := BitVec 8) d65536B_eq 256 0 xs
  cases hc0 : countBlocks d65536B 65536 256 0 xs with | mk a0 r0 =>
  rw [hc0] at h0; dsimp only at h0 ⊢
  have h1 := countBlocks_inv (α := BitVec 8) d4096B_eq 16 a0 r0
  cases hc1 : countBlocks d4096B 4096 16 a0 r0 with | mk a1 r1 =>
  rw [hc1] at h1; dsimp only at h1 ⊢
  have h2 := countBlocks_inv (α := BitVec 8) d256B_eq 16 a1 r1
  cases hc2 : countBlocks d256B 256 16 a1 r1 with | mk a2 r2 =>
  rw [hc2] at h2; dsimp only at h2 ⊢
  have h3 := countBlocks_inv (α := BitVec 8) drop32B_eq_drop 8 a2 r2
  cases hc3 : countBlocks drop32B 32 8 a2 r2 with | mk a3 r3 =>
  rw [hc3] at h3; dsimp only at h3 ⊢
  omega

/-- Monomorphic `BitVec 8` single-pass `(bytes.length, bytes.drop off)` helper. -/
@[expose] def fastLenAndDropBytes (off : Nat) (bytes : List (BitVec 8)) :
    Nat × List (BitVec 8) :=
  @List.rec (BitVec 8) (fun _ => Nat × List (BitVec 8))
    (fastLenBytes bytes, [])
    (fun b bs _ => (off + (fastLenBytes bs + 1), b :: bs))
    (fastDropBytes off bytes)

theorem fastLenAndDropBytes_eq (off : Nat) (bytes : List (BitVec 8)) :
    fastLenAndDropBytes off bytes = (bytes.length, bytes.drop off) := by
  unfold fastLenAndDropBytes
  rw [fastDropBytes_eq_drop]
  cases hd : bytes.drop off with
  | nil => dsimp only; rw [fastLenBytes_eq_length]
  | cons b bs =>
    dsimp only
    rw [fastLenBytes_eq_length]
    have hlen : (bytes.drop off).length = bytes.length - off := List.length_drop
    rw [hd, List.length_cons] at hlen
    exact Prod.ext (by omega) rfl

/-- Tail-recursive prefix accumulator (`O(1)` kernel stack depth). -/
@[expose] def fastTakeAux {α : Type} : Nat → List α → List α → List α
  | 0, _, acc => acc.reverse
  | _ + 1, [], acc => acc.reverse
  | n + 1, x :: xs, acc => fastTakeAux n xs (x :: acc)

/-- Tail-recursive prefix take (`fastTake n xs = xs.take n`). -/
@[expose] def fastTake {α : Type} (n : Nat) (xs : List α) : List α :=
  fastTakeAux n xs []

private theorem fastTakeAux_eq {α : Type} : ∀ (n : Nat) (xs acc : List α),
    fastTakeAux n xs acc = acc.reverse ++ xs.take n
  | 0, _, acc => by simp [fastTakeAux]
  | _ + 1, [], acc => by simp [fastTakeAux]
  | n + 1, x :: xs, acc => by
    simp [fastTakeAux, fastTakeAux_eq n xs (x :: acc), List.append_assoc]

theorem fastTake_eq_take {α : Type} (n : Nat) (xs : List α) :
    fastTake n xs = xs.take n := by
  simp [fastTake, fastTakeAux_eq]

/-- Tail-recursive byte-list equality check using primitive C++ `Nat.beq` in kernel WHNF. -/
@[expose] def fastBytesEq : List (BitVec 8) → List (BitVec 8) → Bool
  | [], [] => true
  | x :: xs, y :: ys =>
    bif Nat.beq x.toFin.val y.toFin.val then fastBytesEq xs ys else false
  | _, _ => false

theorem fastBytesEq_iff : ∀ {xs ys : List (BitVec 8)},
    fastBytesEq xs ys = true ↔ xs = ys
  | [], [] => by simp [fastBytesEq]
  | [], _ :: _ => by simp [fastBytesEq]
  | _ :: _, [] => by simp [fastBytesEq]
  | x :: xs, y :: ys => by
    unfold fastBytesEq
    cases hxy : Nat.beq x.toFin.val y.toFin.val
    · have hne : x ≠ y := fun h => by
        subst h
        rw [Nat.beq_refl] at hxy
        cases hxy
      rw [Bool.cond_false]
      simp [hne]
    · have heq : x = y := BitVec.eq_of_toFin_eq (Fin.ext (Nat.eq_of_beq_eq_true hxy))
      subst heq
      rw [Bool.cond_true]
      simp [fastBytesEq_iff]

/-- Tail-recursive list index lookup (`fastGet? xs i = xs[i]?`). -/
@[expose] def fastGet? {α : Type} : List α → Nat → Option α
  | [], _ => none
  | x :: _, 0 => some x
  | _ :: xs, n + 1 => fastGet? xs n

theorem fastGet?_eq_getElem? {α : Type} : ∀ (xs : List α) (i : Nat),
    fastGet? xs i = xs[i]?
  | [], _ => rfl
  | _ :: _, 0 => rfl
  | _ :: xs, n + 1 => fastGet?_eq_getElem? xs n

theorem fastGet?_mem {α : Type} : ∀ {xs : List α} {idx : Nat} {x : α},
    fastGet? xs idx = some x → x ∈ xs
  | [], _, _, h => by cases h
  | y :: _, 0, _, h => by
    cases h
    exact List.Mem.head _
  | _ :: ys, n + 1, _, h => List.Mem.tail _ (fastGet?_mem h)

/-! ## 2. Balanced `ByteTree` for `O(log N + len)` Segment & File Slice Extraction -/

/-- Balanced binary tree of byte chunks cached with `(leftSize, totalSize)` at internal nodes for
    `O(log N + len)` random-access slice extraction. -/
inductive ByteTree where
  | leaf (bytes : List (BitVec 8))
  | node (leftSize totalSize : Nat) (left right : ByteTree)
  deriving Repr, Inhabited

/-- Cached byte count of `t`. -/
@[expose] def ByteTree.size : ByteTree → Nat
  | .leaf bs => bs.length
  | .node _ tot _ _ => tot

/-- Concatenated flat byte list represented by `t`. -/
@[expose] def ByteTree.toList : ByteTree → List (BitVec 8)
  | .leaf bs => bs
  | .node _ _ l r => l.toList ++ r.toList

/-- Structural size-caching invariant on `ByteTree`. -/
@[expose] def ByteTree.WF : ByteTree → Prop
  | .leaf _ => True
  | .node lsz tot l r => l.WF ∧ r.WF ∧ lsz = l.size ∧ tot = lsz + r.size

theorem ByteTree.toList_length : ∀ {t : ByteTree}, t.WF → t.toList.length = t.size
  | .leaf _, _ => rfl
  | .node _ _ _ _, ⟨hl, hr, rfl, rfl⟩ => by
    simp [ByteTree.toList, ByteTree.size, ByteTree.toList_length hl, ByteTree.toList_length hr]

/-- Extract bytes `[off, off + len)` from `t` in `O(depth(t) + len)` steps. -/
@[expose] noncomputable def ByteTree.extractSlice : ByteTree → Nat → Nat → List (BitVec 8)
  | _, _, 0 => []
  | .leaf bs, off, len => fastTake len (fastDrop off bs)
  | .node lsz tot l r, off, len =>
    if off ≥ tot then []
    else if off + len ≤ lsz then
      l.extractSlice off len
    else if lsz ≤ off then
      withNat (off - lsz) fun roff =>
      r.extractSlice roff len
    else
      withNat (lsz - off) fun llen =>
      withNat (len - llen) fun rlen =>
      l.extractSlice off llen ++ r.extractSlice 0 rlen

theorem ByteTree.extractSlice_eq_drop_take :
    ∀ {t : ByteTree}, t.WF → ∀ (off len : Nat),
      t.extractSlice off len = (t.toList.drop off).take len
  | .leaf bs, _, off, 0 => by simp [ByteTree.extractSlice]
  | .leaf bs, _, off, len + 1 => by
    simp [ByteTree.extractSlice, ByteTree.toList, fastTake_eq_take, fastDrop_eq_drop]
  | .node lsz tot l r, ⟨hl, hr, hlsz, htot⟩, off, 0 => by
    simp [ByteTree.extractSlice]
  | .node lsz tot l r, ⟨hl, hr, hlsz, htot⟩, off, len + 1 => by
    have hllen : l.toList.length = lsz := (ByteTree.toList_length hl).trans hlsz.symm
    have hrlen : r.toList.length = r.size := ByteTree.toList_length hr
    simp only [ByteTree.extractSlice, ByteTree.toList, withNat_eq]
    by_cases hge : off ≥ tot
    · simp only [hge, ↓reduceIte]
      rw [List.drop_eq_nil_of_le (by rw [List.length_append, hllen, hrlen]; omega), List.take_nil]
    · simp only [hge, ↓reduceIte]
      by_cases hleft : off + (len + 1) ≤ lsz
      · simp only [hleft, ↓reduceIte, ByteTree.extractSlice_eq_drop_take hl off (len + 1)]
        rw [List.drop_append_of_le_length (by omega),
            List.take_append_of_le_length (by rw [List.length_drop, hllen]; omega)]
      · simp only [hleft, ↓reduceIte]
        by_cases hright : lsz ≤ off
        · simp only [hright, ↓reduceIte,
            ByteTree.extractSlice_eq_drop_take hr (off - lsz) (len + 1)]
          have hdl : l.toList.drop off = [] := List.drop_eq_nil_of_le (by omega)
          rw [List.drop_append, hdl, List.nil_append, hllen]
        · simp only [hright, ↓reduceIte,
            ByteTree.extractSlice_eq_drop_take hl off (lsz - off),
            ByteTree.extractSlice_eq_drop_take hr 0 (len + 1 - (lsz - off)), List.drop_zero]
          have hdl_len : (l.toList.drop off).length = lsz - off := by
            rw [List.length_drop, hllen]
          have htake_self : (l.toList.drop off).take (lsz - off) = l.toList.drop off :=
            List.take_of_length_le (by omega)
          have htake_full : (l.toList.drop off).take (len + 1) = l.toList.drop off :=
            List.take_of_length_le (by omega)
          rw [List.drop_append_of_le_length (by omega), htake_self,
              List.take_append, hdl_len, htake_full]

/-- Read byte at `off` from `t` (`0` when out of range), matching `listGetByte`. -/
@[expose] noncomputable def ByteTree.getByte (t : ByteTree) (off : Nat) : Nat :=
  listGetByte (t.extractSlice off 1) 0

/-- Read little-endian `u16` at `off` from `t`, matching `listReadU16LE`. -/
@[expose] noncomputable def ByteTree.readU16LE (t : ByteTree) (off : Nat) : Nat :=
  listReadU16LE (t.extractSlice off 2) 0

/-- Read little-endian `u32` at `off` from `t`, matching `listReadU32LE`. -/
@[expose] noncomputable def ByteTree.readU32LE (t : ByteTree) (off : Nat) : Nat :=
  listReadU32LE (t.extractSlice off 4) 0

/-- Read little-endian `u64` at `off` from `t`, matching `listReadU64LE`. -/
@[expose] noncomputable def ByteTree.readU64LE (t : ByteTree) (off : Nat) : Nat :=
  listReadU64LE (t.extractSlice off 8) 0

/-! ## 3. Symbol-Table-Free `FastElfDesc` & Single-Slice `O(|symtab|)` `fastCheckElfDesc` -/

/-- Compact scalar descriptor of a page-aligned `PT_LOAD` region emitted by `ElfImage.parse`. -/
structure FastSegDesc where
  start      : BitVec 64
  perm       : Perm
  regionSize : Nat
  fileStart  : Nat
  fileLen    : Nat
  padLen     : Nat
  nonAnonLen : Nat
  deriving DecidableEq, Repr

/-- Realize the segment byte slice of `d` from `bytes` using lazy `drop` / `take` / `replicate`
    matching `Arm64.Process.parseProgramHeader`. -/
@[expose] def FastSegDesc.toBytes (bytes : List (BitVec 8)) (d : FastSegDesc) : List (BitVec 8) :=
  if d.fileLen == 0 then
    List.replicate d.padLen 0#8
  else
    let fileBytes := (bytes.drop d.fileStart).take d.fileLen
    if d.padLen == 0 then fileBytes else fileBytes ++ List.replicate d.padLen 0#8

/-- Realize `d` as a `Snapshot.Region` over `bytes`. -/
@[expose] def FastSegDesc.toRegion (bytes : List (BitVec 8)) (d : FastSegDesc) : Snapshot.Region :=
  { start      := d.start
    perm       := d.perm
    bytes      := d.toBytes bytes
    nonAnonLen := d.nonAnonLen }

/-- Scalar invariant guaranteeing `(d.toBytes bytes).length = d.regionSize`. -/
def FastSegDesc.ValidFor (fileSize : Nat) (d : FastSegDesc) : Prop :=
  d.fileStart + d.fileLen ≤ fileSize ∧ d.fileLen + d.padLen = d.regionSize

theorem FastSegDesc.toBytes_length {bytes : List (BitVec 8)} {d : FastSegDesc}
    (hv : d.ValidFor bytes.length) :
    (d.toBytes bytes).length = d.regionSize := by
  rcases hv with ⟨hfile, hsum⟩
  unfold FastSegDesc.toBytes
  by_cases hfl : (d.fileLen == 0) = true
  · have hfl0 : d.fileLen = 0 := beq_iff_eq.mp hfl
    simp [hfl0] at hsum ⊢
    exact hsum
  · simp only [hfl, Bool.false_eq_true, ↓reduceIte]
    have htake_len : ((bytes.drop d.fileStart).take d.fileLen).length = d.fileLen := by
      rw [List.length_take, List.length_drop]
      omega
    by_cases hpad : (d.padLen == 0) = true
    · simp [hpad, htake_len]
      have hpad0 : d.padLen = 0 := beq_iff_eq.mp hpad
      omega
    · simp [hpad, List.length_append, htake_len, List.length_replicate, hsum]

/-- Compact scalar descriptor of a parsed `ElfImage` (with `symbols := []`). -/
structure FastElfDesc where
  entry     : BitVec 64
  phdrVaddr : BitVec 64
  phent     : Nat := 56
  phnum     : Nat
  segments  : List FastSegDesc
  brkStart  : BitVec 64
  deriving DecidableEq, Repr

/-- Realize `desc` as an `ElfImage` (with `symbols := []`) over `bytes`. -/
@[expose] def FastElfDesc.toElfImage (desc : FastElfDesc) (bytes : List (BitVec 8)) : ElfImage :=
  { entry     := desc.entry
    phdrVaddr := desc.phdrVaddr
    phent     := desc.phent
    phnum     := desc.phnum
    segments  := desc.segments.map (FastSegDesc.toRegion bytes)
    brkStart  := desc.brkStart
    symbols   := [] }

/-- Insert a `FastSegDesc` ordered by ascending `start.toNat`, mirroring `insertRegionSorted`. -/
@[expose] def insertSegDescSorted (d : FastSegDesc) : List FastSegDesc → List FastSegDesc
  | [] => [d]
  | q :: qs =>
    if d.start.toNat ≤ q.start.toNat then d :: q :: qs
    else q :: insertSegDescSorted d qs

private theorem insertSegDescSorted_map (bytes : List (BitVec 8)) (d : FastSegDesc) :
    ∀ (ds : List FastSegDesc),
      (insertSegDescSorted d ds).map (FastSegDesc.toRegion bytes) =
        insertRegionSorted (d.toRegion bytes) (ds.map (FastSegDesc.toRegion bytes))
  | [] => rfl
  | q :: qs => by
    simp only [insertSegDescSorted, List.map_cons, insertRegionSorted]
    by_cases h : d.start.toNat ≤ q.start.toNat
    · simp [h, FastSegDesc.toRegion]
    · simp [h, FastSegDesc.toRegion, insertSegDescSorted_map bytes d qs]

private theorem insertSegDescSorted_valid {fileSize : Nat} {d : FastSegDesc}
    (hd : d.ValidFor fileSize) :
    ∀ {ds : List FastSegDesc},
      (∀ x ∈ ds, x.ValidFor fileSize) →
      ∀ r ∈ insertSegDescSorted d ds, r.ValidFor fileSize
  | [], _ => by
    intro r hr
    rcases List.mem_singleton.mp hr with rfl
    exact hd
  | q0 :: qs, hds => by
    intro r hr
    simp only [insertSegDescSorted] at hr
    by_cases hle : d.start.toNat ≤ q0.start.toNat
    · simp only [hle, ↓reduceIte, List.mem_cons] at hr
      rcases hr with rfl | rfl | hmem
      · exact hd
      · exact hds r List.mem_cons_self
      · exact hds r (List.mem_cons_of_mem _ hmem)
    · simp only [hle, ↓reduceIte, List.mem_cons] at hr
      rcases hr with rfl | hmem
      · exact hds r List.mem_cons_self
      · exact insertSegDescSorted_valid hd (fun x hx => hds x (List.mem_cons_of_mem _ hx)) r hmem

/-- `O(1)` descriptor mirror of `regionAlignedValid` (never calls `List.length`). -/
@[expose] def fastRegionAlignedValidDesc (d : FastSegDesc) : Bool :=
  let len := d.regionSize
  d.start.toNat ≥ Obj.pageSize &&
  d.start.toNat % Obj.pageSize == 0 &&
  len > 0 &&
  len % Obj.pageSize == 0 &&
  d.start.toNat + len ≤ 2 ^ 48 &&
  !(d.perm.w && d.perm.x) &&
  (d.perm.r || d.perm.w || d.perm.x)

@[expose] def fastRegionsDisjointDesc : List FastSegDesc → Bool
  | [] => true
  | [d] => fastRegionAlignedValidDesc d
  | d1 :: d2 :: rest =>
    fastRegionAlignedValidDesc d1 &&
    d1.start.toNat + d1.regionSize ≤ d2.start.toNat &&
    fastRegionsDisjointDesc (d2 :: rest)

@[expose] def fastEntryInExecDesc (entry : BitVec 64) (segs : List FastSegDesc) : Bool :=
  entry.toNat % 4 == 0 &&
  segs.any fun d =>
    d.perm.x &&
    d.start.toNat ≤ entry.toNat &&
    entry.toNat + 4 ≤ d.start.toNat + d.regionSize

/-- `O(|segments|)` descriptor mirror of `ElfImage.WellFormed`. -/
@[expose] def fastWellFormedDesc (desc : FastElfDesc) : Bool :=
  !desc.segments.isEmpty &&
  desc.phent == 56 &&
  fastRegionsDisjointDesc desc.segments &&
  fastEntryInExecDesc desc.entry desc.segments &&
  desc.brkStart.toNat % Obj.pageSize == 0 &&
  desc.segments.all (fun d => d.start.toNat + d.regionSize ≤ desc.brkStart.toNat)

private theorem fastRegionAlignedValidDesc_eq {bytes : List (BitVec 8)} {d : FastSegDesc}
    (hv : d.ValidFor bytes.length) :
    fastRegionAlignedValidDesc d = regionAlignedValid (d.toRegion bytes) := by
  unfold fastRegionAlignedValidDesc regionAlignedValid FastSegDesc.toRegion
  dsimp only
  rw [FastSegDesc.toBytes_length hv]

private theorem fastRegionsDisjointDesc_eq {bytes : List (BitVec 8)} :
    ∀ {ds : List FastSegDesc},
      (∀ d ∈ ds, d.ValidFor bytes.length) →
      fastRegionsDisjointDesc ds = regionsDisjointAndAligned (ds.map (FastSegDesc.toRegion bytes))
  | [], _ => rfl
  | [d], hds => fastRegionAlignedValidDesc_eq (hds d List.mem_cons_self)
  | d1 :: d2 :: rest, hds => by
    have hd1 : d1.ValidFor bytes.length := hds d1 List.mem_cons_self
    have htail : ∀ d ∈ d2 :: rest, d.ValidFor bytes.length :=
      fun d hd => hds d (List.mem_cons_of_mem _ hd)
    simp only [fastRegionsDisjointDesc, List.map_cons, regionsDisjointAndAligned,
      fastRegionAlignedValidDesc_eq hd1, FastSegDesc.toBytes_length hd1,
      fastRegionsDisjointDesc_eq htail, FastSegDesc.toRegion]

private theorem fastEntryAnyDesc_eq {bytes : List (BitVec 8)} (entry : BitVec 64) :
    ∀ {ds : List FastSegDesc},
      (∀ d ∈ ds, d.ValidFor bytes.length) →
      (ds.any fun d =>
        d.perm.x && decide (d.start.toNat ≤ entry.toNat) &&
          decide (entry.toNat + 4 ≤ d.start.toNat + d.regionSize)) =
      ((ds.map (FastSegDesc.toRegion bytes)).any fun r =>
        r.perm.x && decide (r.start.toNat ≤ entry.toNat) &&
          decide (entry.toNat + 4 ≤ r.start.toNat + r.bytes.length))
  | [], _ => rfl
  | d :: ds, hds => by
    have hd : d.ValidFor bytes.length := hds d List.mem_cons_self
    have htail : ∀ x ∈ ds, x.ValidFor bytes.length := fun x hx => hds x (List.mem_cons_of_mem _ hx)
    simp only [List.map_cons, List.any_cons, FastSegDesc.toRegion,
      FastSegDesc.toBytes_length hd, fastEntryAnyDesc_eq entry htail]

private theorem fastEntryInExecDesc_eq {bytes : List (BitVec 8)} (entry : BitVec 64)
    {ds : List FastSegDesc} (hds : ∀ d ∈ ds, d.ValidFor bytes.length) :
    fastEntryInExecDesc entry ds = entryInExecRegion entry (ds.map (FastSegDesc.toRegion bytes)) := by
  unfold fastEntryInExecDesc entryInExecRegion
  rw [fastEntryAnyDesc_eq entry hds]

private theorem fastAllBrkDesc_eq {bytes : List (BitVec 8)} (brkStart : BitVec 64) :
    ∀ {ds : List FastSegDesc},
      (∀ d ∈ ds, d.ValidFor bytes.length) →
      (ds.all fun d => decide (d.start.toNat + d.regionSize ≤ brkStart.toNat)) =
        ((ds.map (FastSegDesc.toRegion bytes)).all fun r =>
          decide (r.start.toNat + r.bytes.length ≤ brkStart.toNat))
  | [], _ => rfl
  | d :: ds, hds => by
    have hd : d.ValidFor bytes.length := hds d List.mem_cons_self
    have htail : ∀ x ∈ ds, x.ValidFor bytes.length := fun x hx => hds x (List.mem_cons_of_mem _ hx)
    simp only [List.map_cons, List.all_cons, FastSegDesc.toRegion,
      FastSegDesc.toBytes_length hd, fastAllBrkDesc_eq brkStart htail]

theorem fastWellFormedDesc_eq {bytes : List (BitVec 8)} {desc : FastElfDesc}
    (hv : ∀ d ∈ desc.segments, d.ValidFor bytes.length) :
    fastWellFormedDesc desc = (desc.toElfImage bytes).WellFormed := by
  unfold fastWellFormedDesc ElfImage.WellFormed FastElfDesc.toElfImage
  have hempty : desc.segments.isEmpty = (desc.segments.map (FastSegDesc.toRegion bytes)).isEmpty := by
    cases desc.segments <;> rfl
  simp only [hempty, fastRegionsDisjointDesc_eq hv, fastEntryInExecDesc_eq desc.entry hv,
    fastAllBrkDesc_eq desc.brkStart hv]

/-- Parse and validate a single 56-byte program header into a scalar `FastSegDesc` without slicing
    `bytes`. -/
@[expose] def fastParseProgramHeader (fileSize : Nat) (ph : List (BitVec 8))
    (ePhoff ePhBytes : Nat) (accSegs : List FastSegDesc) (accPhdrVaddr : BitVec 64)
    (accMaxEnd : Nat) : Option (List FastSegDesc × BitVec 64 × Nat) :=
  withNat (listReadU32LE ph 0) fun pType =>
  withNat (listReadU32LE ph 4) fun pFlags =>
  withNat (listReadU64LE ph 8) fun pOffset =>
  withNat (listReadU64LE ph 16) fun pVaddr =>
  withNat (listReadU64LE ph 32) fun pFilesz =>
  withNat (listReadU64LE ph 40) fun pMemsz =>
  if pType == 0 then
    some (accSegs, accPhdrVaddr, accMaxEnd)
  else if pType == 2 then
    none
  else if pType == 3 then
    none
  else if pType == 6 then
    some (accSegs, BitVec.ofNat 64 pVaddr, accMaxEnd)
  else if pType == 0x6474e551 then
    if (pFlags &&& 1) != 0 then none else some (accSegs, accPhdrVaddr, accMaxEnd)
  else if pType == 4 || pType == 7 || pType == 0x6474e550 || pType == 0x6474e552 ||
          pType == 0x6474e553 || pType == 0x70000002 then
    some (accSegs, accPhdrVaddr, accMaxEnd)
  else if pType == 1 then
    if pMemsz == 0 then
      some (accSegs, accPhdrVaddr, accMaxEnd)
    else if pOffset + pFilesz > fileSize then none
    else if pFilesz > pMemsz then none
    else if pVaddr < Obj.pageSize then none
    else if pVaddr % Obj.pageSize != pOffset % Obj.pageSize then none
    else
      let perm : Perm :=
        { r := (pFlags &&& 4) != 0
          w := (pFlags &&& 2) != 0
          x := (pFlags &&& 1) != 0 }
      if perm.w && perm.x then none
      else if !(perm.r || perm.w || perm.x) then none
      else if pFilesz < pMemsz && !perm.w then none
      else
        withNat (Process.pageAlignDown pVaddr) fun pageStart =>
        withNat (pVaddr - pageStart) fun lead =>
        withNat (Process.pageAlignUp (pVaddr + pMemsz)) fun pageEnd =>
        if pageEnd > 2 ^ 48 then none
        else
          withNat (pageEnd - pageStart) fun regionSize =>
          let (fileStart, fileLen, padLen) :=
            if pFilesz == pMemsz then
              let fs := pOffset - lead
              let avail := Nat.min regionSize (fileSize - fs)
              (fs, avail, regionSize - avail)
            else if pFilesz > 0 then
              let fs := pOffset - lead
              let fl := (pOffset + pFilesz) - fs
              (fs, fl, pageEnd - (pVaddr + pFilesz))
            else
              (0, 0, regionSize)
          let nonAnonLen := if pFilesz > 0 then Process.pageAlignUp (pVaddr + pFilesz) - pageStart else 0
          let seg : FastSegDesc :=
            { start      := BitVec.ofNat 64 pageStart
              perm       := perm
              regionSize := regionSize
              fileStart  := fileStart
              fileLen    := fileLen
              padLen     := padLen
              nonAnonLen := nonAnonLen }
          let fileMapStart := if pOffset ≥ lead && pFilesz > 0 then pOffset - lead else pOffset
          let fileMapEnd   := pOffset + pFilesz
          let phdrVaddr' :=
            if accPhdrVaddr != 0#64 then accPhdrVaddr
            else if fileMapStart ≤ ePhoff && ePhoff + ePhBytes ≤ fileMapEnd then
              BitVec.ofNat 64 (pageStart + (ePhoff - fileMapStart) +
                (if fileMapStart == pOffset then lead else 0))
            else 0#64
          some (insertSegDescSorted seg accSegs, phdrVaddr', Nat.max accMaxEnd pageEnd)
  else
    none

private theorem fastParseProgramHeader_sound {bytes ph : List (BitVec 8)}
    {fileSize ePhoff ePhBytes : Nat}
    {accSegs accSegs' : List FastSegDesc} {accPhdr phdr' : BitVec 64} {accMax max' : Nat}
    (hfs : fileSize = bytes.length)
    (hacc : ∀ d ∈ accSegs, d.ValidFor fileSize)
    (h : fastParseProgramHeader fileSize ph ePhoff ePhBytes accSegs accPhdr accMax =
      some (accSegs', phdr', max')) :
    (∀ d ∈ accSegs', d.ValidFor fileSize) ∧
    parseProgramHeader bytes fileSize ph ePhoff ePhBytes
      (accSegs.map (FastSegDesc.toRegion bytes)) accPhdr accMax =
      .ok (accSegs'.map (FastSegDesc.toRegion bytes), phdr', max') := by
  unfold fastParseProgramHeader at h
  simp only [withNat_eq] at h
  unfold parseProgramHeader
  generalize listReadU32LE ph 0 = pType at h ⊢
  generalize listReadU32LE ph 4 = pFlags at h ⊢
  generalize listReadU64LE ph 8 = pOffset at h ⊢
  generalize listReadU64LE ph 16 = pVaddr at h ⊢
  generalize listReadU64LE ph 32 = pFilesz at h ⊢
  generalize listReadU64LE ph 40 = pMemsz at h ⊢
  by_cases ht0 : (pType == 0) = true
  · simp only [ht0, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
    rcases h with ⟨rfl, rfl, rfl⟩
    simp only [ht0, ↓reduceIte]
    exact ⟨hacc, rfl⟩
  · simp only [ht0, Bool.false_eq_true, ↓reduceIte] at h ⊢
    by_cases ht2 : (pType == 2) = true
    · simp only [ht2, ↓reduceIte] at h; nomatch h
    · simp only [ht2, Bool.false_eq_true, ↓reduceIte] at h ⊢
      by_cases ht3 : (pType == 3) = true
      · simp only [ht3, ↓reduceIte] at h; nomatch h
      · simp only [ht3, Bool.false_eq_true, ↓reduceIte] at h ⊢
        by_cases ht6 : (pType == 6) = true
        · simp only [ht6, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
          rcases h with ⟨rfl, rfl, rfl⟩
          simp only [ht6, ↓reduceIte]
          exact ⟨hacc, rfl⟩
        · simp only [ht6, Bool.false_eq_true, ↓reduceIte] at h ⊢
          by_cases htStack : (pType == 0x6474e551) = true
          · simp only [htStack, ↓reduceIte] at h ⊢
            by_cases hpf : ((pFlags &&& 1) != 0) = true
            · simp only [hpf, ↓reduceIte] at h; nomatch h
            · simp only [hpf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              rcases h with ⟨rfl, rfl, rfl⟩
              simp only [hpf, Bool.false_eq_true, ↓reduceIte]
              exact ⟨hacc, rfl⟩
          · simp only [htStack, Bool.false_eq_true, ↓reduceIte] at h ⊢
            by_cases htOther : (pType == 4 || pType == 7 || pType == 0x6474e550 ||
                pType == 0x6474e552 || pType == 0x6474e553 || pType == 0x70000002) = true
            · simp only [htOther, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
              rcases h with ⟨rfl, rfl, rfl⟩
              simp only [htOther, ↓reduceIte]
              exact ⟨hacc, rfl⟩
            · simp only [htOther, Bool.false_eq_true, ↓reduceIte] at h ⊢
              by_cases ht1 : (pType == 1) = true
              · simp only [ht1, ↓reduceIte] at h ⊢
                by_cases hmz0 : (pMemsz == 0) = true
                · simp only [hmz0, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at h
                  rcases h with ⟨rfl, rfl, rfl⟩
                  simp only [hmz0, ↓reduceIte]
                  exact ⟨hacc, rfl⟩
                · simp only [hmz0, Bool.false_eq_true, ↓reduceIte] at h ⊢
                  by_cases hc1 : pOffset + pFilesz > fileSize
                  · simp only [hc1, ↓reduceIte] at h; nomatch h
                  · simp only [hc1, ↓reduceIte, Bind.bind, Except.bind, Pure.pure, Except.pure] at h ⊢
                    by_cases hc2 : pFilesz > pMemsz
                    · simp only [hc2, ↓reduceIte] at h; nomatch h
                    · simp only [hc2, ↓reduceIte] at h ⊢
                      by_cases hc3 : pVaddr < Obj.pageSize
                      · simp only [hc3, ↓reduceIte] at h; nomatch h
                      · simp only [hc3, ↓reduceIte] at h ⊢
                        by_cases hc4 : (pVaddr % Obj.pageSize != pOffset % Obj.pageSize) = true
                        · simp only [hc4, ↓reduceIte] at h; nomatch h
                        · simp only [hc4, Bool.false_eq_true, ↓reduceIte] at h ⊢
                          by_cases hc5 : (((pFlags &&& 2) != 0) && ((pFlags &&& 1) != 0)) = true
                          · simp only [hc5, ↓reduceIte] at h; nomatch h
                          · simp only [hc5, Bool.false_eq_true, ↓reduceIte] at h ⊢
                            by_cases hc6 : (!(((pFlags &&& 4) != 0) || ((pFlags &&& 2) != 0) ||
                                ((pFlags &&& 1) != 0))) = true
                            · simp only [hc6, ↓reduceIte] at h; nomatch h
                            · simp only [hc6, Bool.false_eq_true, ↓reduceIte] at h ⊢
                              by_cases hc7 : (decide (pFilesz < pMemsz) && !((pFlags &&& 2) != 0)) = true
                              · simp only [hc7, ↓reduceIte] at h; nomatch h
                              · simp only [hc7, Bool.false_eq_true, ↓reduceIte] at h ⊢
                                generalize hps_def : Process.pageAlignDown pVaddr = pageStart at h ⊢
                                generalize hlead_def : pVaddr - pageStart = lead at h ⊢
                                generalize hpe_def : Process.pageAlignUp (pVaddr + pMemsz) = pageEnd at h ⊢
                                by_cases hc8 : pageEnd > 2 ^ 48
                                · simp only [hc8, ↓reduceIte] at h; nomatch h
                                · simp only [hc8, ↓reduceIte,
                                    Option.some.injEq, Prod.mk.injEq] at h ⊢
                                  rcases h with ⟨hsegs, hphdr, hmax⟩
                                  subst hsegs hphdr hmax
                                  let perm : Perm :=
                                    { r := (pFlags &&& 4) != 0
                                      w := (pFlags &&& 2) != 0
                                      x := (pFlags &&& 1) != 0 }
                                  have hmz_pos : 0 < pMemsz := by
                                    simp only [beq_iff_eq] at hmz0
                                    omega
                                  have hpage_sz : Obj.pageSize = 4096 := rfl
                                  have hcong : pVaddr % 4096 = pOffset % 4096 := by
                                    have hc4' : ¬(pVaddr % Obj.pageSize != pOffset % Obj.pageSize) = true := hc4
                                    rw [hpage_sz] at hc4'
                                    simp only [bne_iff_ne, ne_eq, Classical.not_not] at hc4'
                                    exact hc4'
                                  have hps_eq : pageStart = (pVaddr / 4096) * 4096 := by
                                    rw [← hps_def]; unfold Process.pageAlignDown; rw [hpage_sz]
                                  have hps_le : pageStart ≤ pVaddr := by omega
                                  have hpe_ge : pVaddr + pMemsz ≤ pageEnd := by
                                    rw [← hpe_def]; unfold Process.pageAlignUp; rw [hpage_sz]; omega
                                  have hlead_le : lead ≤ pOffset := by omega
                                  let regionSize := pageEnd - pageStart
                                  have hrs_pos : 0 < regionSize := by dsimp only [regionSize]; omega
                                  let tup :=
                                    if pFilesz == pMemsz then
                                      let fs := pOffset - lead
                                      let avail := Nat.min regionSize (fileSize - fs)
                                      (fs, avail, regionSize - avail)
                                    else if pFilesz > 0 then
                                      let fs := pOffset - lead
                                      let fl := (pOffset + pFilesz) - fs
                                      (fs, fl, pageEnd - (pVaddr + pFilesz))
                                    else
                                      (0, 0, regionSize)
                                  let seg : FastSegDesc :=
                                    { start      := BitVec.ofNat 64 pageStart
                                      perm       := perm
                                      regionSize := regionSize
                                      fileStart  := tup.1
                                      fileLen    := tup.2.1
                                      padLen     := tup.2.2
                                      nonAnonLen := if pFilesz > 0 then Process.pageAlignUp (pVaddr + pFilesz) - pageStart else 0 }
                                  have hseg_valid_and_bytes :
                                      seg.ValidFor fileSize ∧
                                      seg.toBytes bytes =
                                        (if pFilesz == pMemsz then
                                          let fileStart := pOffset - lead
                                          let avail := Nat.min regionSize (fileSize - fileStart)
                                          let fileBytes := (bytes.drop fileStart).take avail
                                          let padLen := regionSize - avail
                                          if padLen == 0 then fileBytes else fileBytes ++ List.replicate padLen 0#8
                                        else if pFilesz > 0 then
                                          let fileStart := pOffset - lead
                                          let fileLen := (pOffset + pFilesz) - fileStart
                                          let fileBytes := (bytes.drop fileStart).take fileLen
                                          let tailLen := pageEnd - (pVaddr + pFilesz)
                                          if tailLen == 0 then fileBytes else fileBytes ++ List.replicate tailLen 0#8
                                        else
                                          List.replicate regionSize 0#8) := by
                                    by_cases hfm : (pFilesz == pMemsz) = true
                                    · have hfm_eq : pFilesz = pMemsz := beq_iff_eq.mp hfm
                                      have havail_pos : 0 < Nat.min regionSize (fileSize - (pOffset - lead)) := by
                                        dsimp only [regionSize]; rw [Nat.min_eq_min]; omega
                                      have havail_nz : (Nat.min regionSize (fileSize - (pOffset - lead)) == 0) = false := by
                                        rw [beq_eq_false_iff_ne]; omega
                                      refine ⟨⟨by dsimp [FastSegDesc.ValidFor, seg, tup, regionSize]; simp only [hfm, ↓reduceIte, Nat.min_eq_min]; omega,
                                               by dsimp [FastSegDesc.ValidFor, seg, tup, regionSize]; simp only [hfm, ↓reduceIte, Nat.min_eq_min]; omega⟩, ?_⟩
                                      dsimp only [seg, tup, FastSegDesc.toBytes]
                                      simp [hfm, havail_nz]
                                    · by_cases hfp : pFilesz > 0
                                      · have hfl_nz : (((pOffset + pFilesz) - (pOffset - lead)) == 0) = false := by
                                          rw [beq_eq_false_iff_ne]; omega
                                        refine ⟨⟨by dsimp [FastSegDesc.ValidFor, seg, tup]; simp [hfm, hfp]; omega,
                                                 by dsimp [FastSegDesc.ValidFor, seg, tup, regionSize] at *; simp [hfm, hfp]; omega⟩, ?_⟩
                                        dsimp only [seg, tup, FastSegDesc.toBytes]
                                        simp [hfm, hfp, hfl_nz]
                                      · refine ⟨⟨by dsimp [FastSegDesc.ValidFor, seg, tup]; simp [hfm, hfp],
                                                 by dsimp [FastSegDesc.ValidFor, seg, tup]; simp [hfm, hfp]⟩, ?_⟩
                                        dsimp only [seg, tup, FastSegDesc.toBytes]
                                        simp [hfm, hfp]
                                  refine ⟨insertSegDescSorted_valid hseg_valid_and_bytes.1 hacc, ?_⟩
                                  rw [insertSegDescSorted_map]
                                  congr 3
                                  unfold FastSegDesc.toRegion
                                  rw [hseg_valid_and_bytes.2]
              · simp [ht1] at h

/-- Tail-recursively parse `ePhnum` 56-byte program headers into `FastSegDesc` records. -/
@[expose] noncomputable def fastParseProgramHeaders (fileSize ePhoff ePhBytes : Nat) :
    Nat → List (BitVec 8) → List FastSegDesc → BitVec 64 → Nat →
    Option (List FastSegDesc × BitVec 64 × Nat)
  | 0, _, segs, phdr, mx => some (segs, phdr, mx)
  | n + 1, phTable, segs, phdr, mx =>
    match fastParseProgramHeader fileSize phTable ePhoff ePhBytes segs phdr mx with
    | none => none
    | some (segs', phdr', mx') =>
      withList (fastDropBytes 56 phTable) fun nextPh =>
      fastParseProgramHeaders fileSize ePhoff ePhBytes n nextPh segs' phdr' mx'

private theorem fastParseProgramHeaders_sound {bytes : List (BitVec 8)}
    {fileSize ePhoff ePhBytes : Nat} (hfs : fileSize = bytes.length) :
    ∀ (n : Nat) (phTable : List (BitVec 8)) (segs segs' : List FastSegDesc)
      (phdr phdr' : BitVec 64) (mx max' : Nat),
      (∀ d ∈ segs, d.ValidFor fileSize) →
      fastParseProgramHeaders fileSize ePhoff ePhBytes n phTable segs phdr mx =
        some (segs', phdr', max') →
      (∀ d ∈ segs', d.ValidFor fileSize) ∧
      parseProgramHeaders bytes fileSize ePhoff ePhBytes n phTable
        (segs.map (FastSegDesc.toRegion bytes)) phdr mx =
        .ok (segs'.map (FastSegDesc.toRegion bytes), phdr', max')
  | 0, _, segs, segs', phdr, phdr', mx, max', hacc, h => by
    simp only [fastParseProgramHeaders, Option.some.injEq, Prod.mk.injEq] at h
    rcases h with ⟨rfl, rfl, rfl⟩
    exact ⟨hacc, rfl⟩
  | n + 1, phTable, segs, segs', phdr, phdr', mx, max', hacc, h => by
    simp only [fastParseProgramHeaders] at h
    cases hstep : fastParseProgramHeader fileSize phTable ePhoff ePhBytes segs phdr mx with
    | none => simp [hstep] at h
    | some res =>
      rcases res with ⟨segs1, phdr1, mx1⟩
      simp only [hstep, withList_eq] at h
      rcases fastParseProgramHeader_sound hfs hacc hstep with ⟨hacc1, hok1⟩
      rw [fastDropBytes_eq_drop] at h
      rcases fastParseProgramHeaders_sound hfs n (phTable.drop 56) segs1 segs' phdr1 phdr' mx1 max'
        hacc1 h with ⟨hacc', hok'⟩
      refine ⟨hacc', ?_⟩
      simp only [parseProgramHeaders, hok1, Bind.bind, Except.bind]
      exact hok'

/-- Drop up to 8 elements directly via primitive `List.rec`. -/
@[expose] def drop8Raw {α : Type} (xs : List α) : List α :=
  drop8StepRaw xs

private theorem drop8Raw_eq_drop {α : Type} (xs : List α) : drop8Raw xs = xs.drop 8 :=
  drop8StepRaw_eq xs

/-- Drop up to 24 elements (one ELF64 `Elf64_Sym` entry) while forcing the 16-byte midpoint. -/
@[expose] def drop24Raw {α : Type} (xs : List α) : List α :=
  @List.rec α (fun _ => List α) [] (fun h t _ => drop8StepRaw (h :: t)) (drop16Raw xs)

private theorem drop24Raw_eq_drop {α : Type} (xs : List α) : drop24Raw xs = xs.drop 24 := by
  unfold drop24Raw
  rw [drop16Raw_eq_drop xs]
  cases hd : xs.drop 16 with
  | nil =>
    have h : (xs.drop 16).drop 8 = [] := by simp [hd]
    rw [List.drop_drop] at h
    exact h.symm
  | cons h t =>
    dsimp only
    rw [drop8StepRaw_eq, ← hd, List.drop_drop]

private theorem readStrtabCString_isSome_of_last_zero :
    ∀ (rem : Nat) (bs : List (BitVec 8)) (acc : List Char),
      0 < rem →
      (bs.drop (rem - 1)).head? = some 0#8 →
      ∃ s : String, readStrtabCString rem bs acc = some s
  | 0, _, _, hpos, _ => by omega
  | 1, bs, acc, _, hlast => by
    cases bs with
    | nil => simp at hlast
    | cons b bs' =>
      simp only [Nat.sub_self, List.drop_zero, List.head?_cons, Option.some.injEq] at hlast
      subst hlast
      exact ⟨String.ofList acc.reverse, by simp [readStrtabCString]⟩
  | k + 2, bs, acc, _, hlast => by
    cases bs with
    | nil => simp at hlast
    | cons b bs' =>
      simp only [readStrtabCString]
      by_cases hb0 : (b == 0#8) = true
      · exact ⟨String.ofList acc.reverse, by simp [hb0]⟩
      · simp only [hb0, Bool.false_eq_true, ↓reduceIte]
        have hlast' : (bs'.drop k).head? = some 0#8 := by
          simpa [Nat.add_sub_cancel] using hlast
        exact readStrtabCString_isSome_of_last_zero (k + 1) bs' (Char.ofNat b.toNat :: acc)
          (by omega) (by simpa using hlast')

@[expose] def drop2B (xs : List (BitVec 8)) : List (BitVec 8) :=
  @List.rec (BitVec 8) (fun _ => List (BitVec 8)) [] (fun _ x1 _ =>
  @List.rec (BitVec 8) (fun _ => List (BitVec 8)) [] (fun _ x2 _ => x2) x1) xs

@[expose] def drop3B (xs : List (BitVec 8)) : List (BitVec 8) :=
  @List.rec (BitVec 8) (fun _ => List (BitVec 8)) [] (fun _ x1 _ => drop2B x1) xs

private theorem drop2B_eq_drop (xs : List (BitVec 8)) : drop2B xs = xs.drop 2 := by
  rcases xs with _ | ⟨_, _ | ⟨_, _⟩⟩ <;> rfl

private theorem drop3B_eq_drop (xs : List (BitVec 8)) : drop3B xs = xs.drop 3 := by
  rcases xs with _ | ⟨_, _ | ⟨_, _ | ⟨_, _⟩⟩⟩ <;> rfl

@[expose] def appBytesBool (f : List (BitVec 8) → Bool) (xs : List (BitVec 8)) : Bool :=
  @List.rec (BitVec 8) (fun _ => Bool) (f []) (fun h t _ => f (h :: t)) xs

@[simp] private theorem appBytesBool_eq (f : List (BitVec 8) → Bool) (xs : List (BitVec 8)) :
    appBytesBool f xs = f xs := by
  cases xs <;> rfl

private theorem nat_beq_eq_beq (a b : Nat) : Nat.beq a b = (a == b) := by
  cases h : Nat.beq a b
  · symm; rw [beq_eq_false_iff_ne]; intro heq; subst heq; rw [Nat.beq_refl] at h; cases h
  · symm; rw [beq_iff_eq]; exact Nat.eq_of_beq_eq_true h

@[expose] def headU16NonZeroB (s6 : List (BitVec 8)) : Bool :=
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b6 s7 _ =>
    @List.rec (BitVec 8) (fun _ => Bool) (!Nat.beq b6.toFin.val 0) (fun b7 _ _ =>
      !Nat.beq (b6.toFin.val ||| (b7.toFin.val <<< 8)) 0)
    s7) s6

private theorem headU16NonZeroB_drop6 (sym : List (BitVec 8)) :
    headU16NonZeroB (sym.drop 6) = (listReadU16LE sym 6 != 0) := by
  unfold headU16NonZeroB listReadU16LE
  rcases sym.drop 6 with _ | ⟨b6, _ | ⟨b7, _⟩⟩
  · rfl
  · change (!Nat.beq b6.toFin.val 0) = (!(b6.toNat == 0))
    rw [← nat_beq_eq_beq]; rfl
  · change (!Nat.beq (b6.toFin.val ||| (b7.toFin.val <<< 8)) 0) =
      (!((b6.toNat ||| (b7.toNat <<< 8)) == 0))
    rw [← nat_beq_eq_beq]; rfl

@[expose] def headU32B (xs : List (BitVec 8)) : Nat :=
  @List.rec (BitVec 8) (fun _ => Nat) (0 ||| (0 <<< 16)) (fun b0 r1 _ =>
  @List.rec (BitVec 8) (fun _ => Nat) (b0.toFin.val ||| (0 <<< 16)) (fun b1 r2 _ =>
  @List.rec (BitVec 8) (fun _ => Nat)
    ((b0.toFin.val ||| (b1.toFin.val <<< 8)) ||| (0 <<< 16)) (fun b2 r3 _ =>
  @List.rec (BitVec 8) (fun _ => Nat)
    ((b0.toFin.val ||| (b1.toFin.val <<< 8)) ||| (b2.toFin.val <<< 16))
    (fun b3 _ _ =>
      b0.toFin.val ||| (b1.toFin.val <<< 8) ||| (b2.toFin.val <<< 16) ||| (b3.toFin.val <<< 24))
  r3) r2) r1) xs

private theorem headU32B_eq (xs : List (BitVec 8)) : headU32B xs = listReadU32LE xs 0 := by
  unfold headU32B listReadU32LE listReadU16LE
  rcases xs with _ | ⟨b0, _ | ⟨b1, _ | ⟨b2, _ | ⟨b3, _⟩⟩⟩⟩ <;> rfl

@[expose] def fastSymStepB (strSize : Nat) (ih : List (BitVec 8) → Bool)
    (sym : List (BitVec 8)) : Bool :=
  @List.rec (BitVec 8) (fun _ => Bool)
    (ih [])
    (fun b4 s5 _ =>
      @Bool.rec (fun _ => Bool)
        (appBytesBool ih (drop16B (drop3B s5)))
        (@List.rec (BitVec 8) (fun _ => Bool)
          (ih [])
          (fun _ s6 _ =>
            @Bool.rec (fun _ => Bool)
              (appBytesBool ih (drop16B (drop2B s6)))
              (withNat (headU32B sym) fun stName =>
                @Bool.rec (fun _ => Bool)
                  false
                  (appBytesBool ih (drop16B (drop2B s6)))
                  (Nat.beq stName 0 || Nat.blt stName strSize))
              (headU16NonZeroB s6))
          s5)
        (Nat.beq (b4.toFin.val &&& 0xf) 2))
    (drop4B sym)

private theorem fastSymStepB_eq (strSize : Nat) (ih : List (BitVec 8) → Bool)
    (sym : List (BitVec 8)) :
    fastSymStepB strSize ih sym =
      if (listGetByte sym 4 &&& 0xf) == 2 && listReadU16LE sym 6 != 0 then
        if listReadU32LE sym 0 == 0 then ih (sym.drop 24)
        else if listReadU32LE sym 0 ≥ strSize then false
        else ih (sym.drop 24)
      else
        ih (sym.drop 24) := by
  unfold fastSymStepB
  rw [drop4B_eq_drop]
  cases hd4 : sym.drop 4 with
  | nil =>
    have hd24 : sym.drop 24 = [] := by
      have h : (sym.drop 4).drop 20 = sym.drop 24 := by rw [List.drop_drop]
      rw [hd4] at h; exact h.symm
    have hgb : listGetByte sym 4 = 0 := by simp [listGetByte, hd4]
    simp [hgb, hd24]
  | cons b4 s5 =>
    dsimp only
    have hgb : listGetByte sym 4 = b4.toFin.val := by unfold listGetByte; rw [hd4]; rfl
    have hd24_s5 : s5.drop 19 = sym.drop 24 := by
      have h : (sym.drop 4).drop 20 = sym.drop 24 := by rw [List.drop_drop]
      rw [hd4] at h; exact h
    cases hb4 : Nat.beq (b4.toFin.val &&& 0xf) 2
    · have hb4' : ((listGetByte sym 4 &&& 0xf) == 2) = false := by
        rw [hgb, ← nat_beq_eq_beq, hb4]
      simp [hb4', drop16B_eq_drop, drop3B_eq_drop, List.drop_drop, hd24_s5]
    · dsimp only
      have hb4' : ((listGetByte sym 4 &&& 0xf) == 2) = true := by
        rw [hgb, ← nat_beq_eq_beq, hb4]
      cases hs5 : s5 with
      | nil =>
        subst hs5
        have hd6 : sym.drop 6 = [] := by
          have h : (sym.drop 4).drop 2 = sym.drop 6 := by rw [List.drop_drop]
          rw [hd4] at h; exact h.symm
        have hu16 : (listReadU16LE sym 6 != 0) = false := by simp [listReadU16LE, hd6]
        simp [hb4', hu16, ← hd24_s5]
      | cons _ s6 =>
        subst hs5
        dsimp only
        have hd6 : s6 = sym.drop 6 := by
          have h : (sym.drop 4).drop 2 = sym.drop 6 := by rw [List.drop_drop]
          rw [hd4] at h; exact h
        have hd24_s6 : drop16B (drop2B s6) = sym.drop 24 := by
          rw [drop16B_eq_drop, drop2B_eq_drop, List.drop_drop]
          exact hd24_s5
        rw [appBytesBool_eq, hd24_s6, withNat_eq, headU32B_eq,
            hd6, headU16NonZeroB_drop6]
        cases hu16 : (listReadU16LE sym 6 != 0)
        · simp [hb4']
        · simp only [hb4', Bool.and_self, ↓reduceIte]
          generalize listReadU32LE sym 0 = stName
          by_cases hn0 : (stName == 0) = true
          · have hb0 : Nat.beq stName 0 = true := by rwa [nat_beq_eq_beq]
            simp [hn0, hb0]
          · have hb0 : Nat.beq stName 0 = false :=
              Bool.eq_false_iff.mpr (by rwa [nat_beq_eq_beq])
            simp only [hn0, hb0, Bool.false_or, Bool.false_eq_true, ↓reduceIte]
            by_cases hge : stName ≥ strSize
            · have hblt : Nat.blt stName strSize = false := by
                change Nat.ble (stName + 1) strSize = false
                cases hb : Nat.ble (stName + 1) strSize
                · rfl
                · exact absurd (Nat.le_of_ble_eq_true hb) (by omega)
              simp [hge, hblt]
            · have hblt : Nat.blt stName strSize = true :=
                Nat.ble_eq_true_of_le (by omega)
              simp [hge, hblt]

/-- Walk `numEntries` 24-byte `SHT_SYMTAB` entries linearly in `O(|symtab|)` over a pre-sliced
    `.symtab` byte list via `Nat.rec` + single-pass `List.rec` peeling, verifying `st_name < strSize`
    without `List.drop` thunks, `_sparseCasesOn`, or `String` allocations. -/
@[expose] noncomputable def fastCheckSymtabEntries (strSize : Nat) : Nat → List (BitVec 8) → Bool :=
  @Nat.rec (fun _ => List (BitVec 8) → Bool)
    (fun _ => true)
    (fun _ ih sym => fastSymStepB strSize ih sym)

private theorem fastCheckSymtabEntries_sound {strtab : List (BitVec 8)} {strSize : Nat}
    (hstr : (strSize == 0 || (strtab.drop (strSize - 1)).head? == some 0#8) = true) :
    ∀ (n : Nat) (sym : List (BitVec 8)) (acc : List (String × BitVec 64)),
      fastCheckSymtabEntries strSize n sym = true →
      ∃ syms : List (String × BitVec 64),
        parseSymtabEntries strtab strSize n sym acc = .ok syms
  | 0, _, acc, _ => ⟨acc.reverse, rfl⟩
  | n + 1, sym, acc, h => by
    change fastSymStepB strSize (fastCheckSymtabEntries strSize n) sym = true at h
    rw [fastSymStepB_eq] at h
    simp only [parseSymtabEntries]
    by_cases hfunc : ((listGetByte sym 4 &&& 0xf) == 2 && listReadU16LE sym 6 != 0) = true
    · simp only [hfunc, ↓reduceIte] at h ⊢
      generalize listReadU32LE sym 0 = stName at h ⊢
      by_cases hname0 : (stName == 0) = true
      · simp only [hname0, ↓reduceIte] at h ⊢
        exact fastCheckSymtabEntries_sound hstr n (sym.drop 24) acc h
      · simp only [hname0, Bool.false_eq_true, ↓reduceIte] at h ⊢
        by_cases hge : stName ≥ strSize
        · simp [hge] at h
        · simp only [hge, ↓reduceIte] at h ⊢
          have hlt : stName < strSize := by omega
          have hsz_nz : (strSize == 0) = false := by rw [beq_eq_false_iff_ne]; omega
          have hlast0 : (strtab.drop (strSize - 1)).head? = some 0#8 := by
            simp only [hsz_nz, Bool.false_or, beq_iff_eq] at hstr
            exact hstr
          have hdrop_eq : ((strtab.drop stName).drop ((strSize - stName) - 1)).head? = some 0#8 := by
            rw [List.drop_drop, show stName + (strSize - stName - 1) = strSize - 1 by omega]
            exact hlast0
          rcases readStrtabCString_isSome_of_last_zero (strSize - stName) (strtab.drop stName) []
            (by omega) hdrop_eq with ⟨name, hread⟩
          rw [hread]
          exact fastCheckSymtabEntries_sound hstr n (sym.drop 24)
            ((name, BitVec.ofNat 64 (listReadU64LE sym 8)) :: acc) h
    · simp only [hfunc, Bool.false_eq_true, ↓reduceIte] at h ⊢
      exact fastCheckSymtabEntries_sound hstr n (sym.drop 24) acc h

/-- Tail-recursively scan `eShnum` 64-byte section headers in `shTable` for `SHT_SYMTAB`. -/
@[expose] noncomputable def fastFindSymtabShdr : Nat → List (BitVec 8) → Option (Nat × Nat × Nat × Nat × Nat)
  | 0, _ => none
  | n + 1, sh =>
    if listReadU32LE sh 4 == 2 then
      withNat (listReadU64LE sh 24) fun shOffset =>
      withNat (listReadU64LE sh 32) fun shSize =>
      withNat (listReadU32LE sh 40) fun shLink =>
      withNat (listReadU32LE sh 44) fun shInfo =>
      withNat (listReadU64LE sh 56) fun shEntsize =>
      some (shOffset, shSize, shLink, shInfo, shEntsize)
    else
      withList (d64B sh) fun nextSh =>
      fastFindSymtabShdr n nextSh

private theorem fastFindSymtabShdr_eq :
    ∀ (n : Nat) (sh : List (BitVec 8)),
      fastFindSymtabShdr n sh = findSymtabShdr n sh
  | 0, _ => rfl
  | n + 1, sh => by
    simp only [fastFindSymtabShdr, findSymtabShdr, withNat_eq, withList_eq, d64B_eq]
    by_cases h : (listReadU32LE sh 4 == 2) = true
    · simp [h]
    · simp [h, fastFindSymtabShdr_eq n (sh.drop 64)]

/-- Drop directly to `shOffset + shInfo * 24` (skipping all local symbols with zero `List.cons`
    allocations) and validate both `.strtab`'s trailing NUL byte and all global `STT_FUNC` entries
    in one linear `O(|global_symtab|)` pass. -/
@[expose] noncomputable def fastCheckSymAndStrSlice (bytes : List (BitVec 8))
    (strOffset strSize shOffset _shSize shInfo numGlobal : Nat) : Bool :=
  withNat (shOffset + shInfo * 24) fun globalStart =>
  withList (fastDropBytes globalStart bytes) fun globalSyms =>
  if strSize == 0 then
    fastCheckSymtabEntries 0 numGlobal globalSyms
  else
    withNat (strOffset + (strSize - 1)) fun strLast =>
    let strNullOk :=
      if globalStart ≤ strLast then
        (fastDropBytes (strLast - globalStart) globalSyms).head? == some 0#8
      else
        (fastDropBytes strLast bytes).head? == some 0#8
    strNullOk && fastCheckSymtabEntries strSize numGlobal globalSyms

private theorem fastCheckSymAndStrSlice_eq (bytes : List (BitVec 8))
    (strOffset strSize shOffset shSize shInfo : Nat) :
    fastCheckSymAndStrSlice bytes strOffset strSize shOffset shSize shInfo (shSize / 24 - shInfo) =
      ((strSize == 0 || (bytes.drop (strOffset + (strSize - 1))).head? == some 0#8) &&
       fastCheckSymtabEntries strSize (shSize / 24 - shInfo) (bytes.drop (shOffset + shInfo * 24))) := by
  unfold fastCheckSymAndStrSlice
  simp only [withNat_eq, withList_eq, fastDropBytes_eq_drop]
  by_cases h0 : strSize = 0
  · subst h0
    simp
  · have h0b : (strSize == 0) = false := beq_eq_false_iff_ne.mpr h0
    simp only [h0b, Bool.false_eq_true, ↓reduceIte, Bool.false_or]
    by_cases hle : shOffset + shInfo * 24 ≤ strOffset + (strSize - 1)
    · simp only [hle, ↓reduceIte, List.drop_drop,
        show shOffset + shInfo * 24 + (strOffset + (strSize - 1) - (shOffset + shInfo * 24)) =
          strOffset + (strSize - 1) by omega]
    · simp only [hle, ↓reduceIte]

/-- Check `SHT_SYMTAB` / `SHT_STRTAB` using a pre-dropped `shTable = bytes.drop eShoff`. -/
@[expose] noncomputable def fastCheckSymtabWithSh (bytes shTable : List (BitVec 8))
    (fileSize eShoff eShentsize eShnum : Nat) : Bool :=
  if eShnum == 0 then
    true
  else if eShentsize != 64 then
    false
  else
    withNat (eShnum * 64) fun eShBytes =>
    if eShoff + eShBytes > fileSize then
      false
    else
      match fastFindSymtabShdr eShnum shTable with
      | none => true
      | some (shOffset, shSize, shLink, shInfo, shEntsize) =>
        if shEntsize != 24 then false
        else if shOffset + shSize > fileSize then false
        else if shSize % 24 != 0 then false
        else
          withNat (shSize / 24) fun totalEntries =>
          if shInfo > totalEntries then false
          else if shLink ≥ eShnum then false
          else
            withList (fastDropBytes (shLink * 64) shTable) fun strSh =>
            withNat (listReadU32LE strSh 4) fun strType =>
            withNat (listReadU64LE strSh 24) fun strOffset =>
            withNat (listReadU64LE strSh 32) fun strSize =>
            if strType != 3 then false
            else if strOffset + strSize > fileSize then false
            else
              withNat (totalEntries - shInfo) fun numGlobal =>
              fastCheckSymAndStrSlice bytes strOffset strSize shOffset shSize shInfo numGlobal

private theorem fastCheckSymtabWithSh_sound {bytes : List (BitVec 8)}
    {fileSize eShoff eShentsize eShnum : Nat}
    (h : fastCheckSymtabWithSh bytes (bytes.drop eShoff) fileSize eShoff eShentsize eShnum = true) :
    ∃ syms : List (String × BitVec 64),
      parseSymtab bytes fileSize eShoff eShentsize eShnum = .ok syms := by
  unfold fastCheckSymtabWithSh at h
  simp only [withNat_eq, withList_eq, fastFindSymtabShdr_eq] at h
  unfold parseSymtab
  dsimp only at h ⊢
  by_cases hsh0 : (eShnum == 0) = true
  · exact ⟨[], by simp [hsh0, Pure.pure, Except.pure]⟩
  · simp only [hsh0, Bool.false_eq_true, ↓reduceIte] at h ⊢
    by_cases hshent : (eShentsize != 64) = true
    · simp [hshent] at h
    · simp only [hshent, Bool.false_eq_true, ↓reduceIte, Bind.bind, Except.bind,
        Pure.pure, Except.pure] at h ⊢
      by_cases hshb : eShoff + eShnum * 64 > fileSize
      · simp [hshb] at h
      · simp only [hshb, ↓reduceIte, fastDropBytes_eq_drop] at h ⊢
        cases hfind : findSymtabShdr eShnum (bytes.drop eShoff) with
        | none => exact ⟨[], rfl⟩
        | some info =>
          rcases info with ⟨shOffset, shSize, shLink, shInfo, shEntsize⟩
          simp only [hfind] at h ⊢
          by_cases hent : (shEntsize != 24) = true
          · simp [hent] at h
          · simp only [hent, Bool.false_eq_true, ↓reduceIte] at h ⊢
            by_cases hsz : shOffset + shSize > fileSize
            · simp [hsz] at h
            · simp only [hsz, ↓reduceIte] at h ⊢
              by_cases hmod : (shSize % 24 != 0) = true
              · simp [hmod] at h
              · simp only [hmod, Bool.false_eq_true, ↓reduceIte] at h ⊢
                by_cases hinfo : shInfo > shSize / 24
                · simp [hinfo] at h
                · simp only [hinfo, ↓reduceIte] at h ⊢
                  by_cases hlink : shLink ≥ eShnum
                  · simp [hlink] at h
                  · simp only [hlink, ↓reduceIte] at h ⊢
                    generalize (bytes.drop eShoff).drop (shLink * 64) = strSh at h ⊢
                    generalize listReadU32LE strSh 4 = strType at h ⊢
                    generalize listReadU64LE strSh 24 = strOffset at h ⊢
                    generalize listReadU64LE strSh 32 = strSize at h ⊢
                    by_cases hstype : (strType != 3) = true
                    · simp [hstype] at h
                    · simp only [hstype, Bool.false_eq_true, ↓reduceIte] at h ⊢
                      by_cases hsfile : strOffset + strSize > fileSize
                      · simp [hsfile] at h
                      · simp only [hsfile, ↓reduceIte] at h ⊢
                        rw [fastCheckSymAndStrSlice_eq bytes strOffset strSize shOffset shSize shInfo,
                            Bool.and_eq_true] at h
                        rcases h with ⟨hb, hentries⟩
                        have hstr : (strSize == 0 ||
                            ((bytes.drop strOffset).drop (strSize - 1)).head? == some 0#8) = true := by
                          rw [List.drop_drop]
                          exact hb
                        exact fastCheckSymtabEntries_sound hstr (shSize / 24 - shInfo)
                          (bytes.drop (shOffset + shInfo * 24)) [] hentries

/-- Parse and validate `bytes` into a scalar `FastElfDesc` without slicing `PT_LOAD` segment bytes
    or allocating `.symtab` `String`s. -/
@[expose] noncomputable def fastParseDesc (bytes : List (BitVec 8)) : Option FastElfDesc :=
  withNat (listReadU64LE bytes 40) fun eShoff =>
  match fastLenAndDropBytes eShoff bytes with
  | (fileSize0, shTable0) =>
  withNat fileSize0 fun fileSize =>
  withList shTable0 fun shTable =>
  if fileSize < 64 then none
  else if listGetByte bytes 0 != 0x7f || listGetByte bytes 1 != 0x45 ||
          listGetByte bytes 2 != 0x4c || listGetByte bytes 3 != 0x46 then none
  else if listGetByte bytes 4 != 2 then none
  else if listGetByte bytes 5 != 1 then none
  else if listGetByte bytes 6 != 1 then none
  else
    withNat (listReadU16LE bytes 16) fun eType =>
    withNat (listReadU16LE bytes 18) fun eMachine =>
    withNat (listReadU64LE bytes 24) fun eEntry =>
    withNat (listReadU64LE bytes 32) fun ePhoff =>
    withNat (listReadU16LE bytes 54) fun ePhentsize =>
    withNat (listReadU16LE bytes 56) fun ePhnum =>
    withNat (listReadU16LE bytes 58) fun eShentsize =>
    withNat (listReadU16LE bytes 60) fun eShnum =>
    if eType != 2 then none
    else if eMachine != 183 then none
    else if ePhentsize != 56 then none
    else if ePhnum == 0 then none
    else
      withNat (ePhnum * 56) fun ePhBytes =>
      if ePhoff + ePhBytes > fileSize then none
      else
        withList (fastDropBytes ePhoff bytes) fun phTable =>
        match fastParseProgramHeaders fileSize ePhoff ePhBytes ePhnum
                phTable [] 0#64 0 with
        | none => none
        | some (segs, phdrVaddr, maxEnd) =>
          if !fastCheckSymtabWithSh bytes shTable fileSize eShoff eShentsize eShnum then none
          else
            let desc : FastElfDesc :=
              { entry     := BitVec.ofNat 64 eEntry
                phdrVaddr := phdrVaddr
                phent     := 56
                phnum     := ePhnum
                segments  := segs
                brkStart  := BitVec.ofNat 64 maxEnd }
            if !fastWellFormedDesc desc then none
            else some desc

private theorem fastParseDesc_sound {bytes : List (BitVec 8)} {desc : FastElfDesc}
    (h : fastParseDesc bytes = some desc) :
    (∀ d ∈ desc.segments, d.ValidFor bytes.length) ∧
    (desc.toElfImage bytes).WellFormed = true ∧
    ∃ syms : List (String × BitVec 64),
      ElfImage.parse bytes = .ok { desc.toElfImage bytes with symbols := syms } := by
  unfold fastParseDesc at h
  simp only [withNat_eq, withList_eq, fastLenAndDropBytes_eq] at h
  unfold ElfImage.parse
  dsimp only at h ⊢
  generalize hfs_def : bytes.length = fileSize at h ⊢
  by_cases hc1 : fileSize < 64
  · simp [hc1] at h
  · simp only [hc1, ↓reduceIte, Bind.bind, Except.bind, Pure.pure, Except.pure] at h ⊢
    by_cases hc2 : (listGetByte bytes 0 != 0x7f || listGetByte bytes 1 != 0x45 ||
        listGetByte bytes 2 != 0x4c || listGetByte bytes 3 != 0x46) = true
    · simp [hc2] at h
    · simp only [hc2, Bool.false_eq_true, ↓reduceIte] at h ⊢
      by_cases hc3 : (listGetByte bytes 4 != 2) = true
      · simp [hc3] at h
      · simp only [hc3, Bool.false_eq_true, ↓reduceIte] at h ⊢
        by_cases hc4 : (listGetByte bytes 5 != 1) = true
        · simp [hc4] at h
        · simp only [hc4, Bool.false_eq_true, ↓reduceIte] at h ⊢
          by_cases hc5 : (listGetByte bytes 6 != 1) = true
          · simp [hc5] at h
          · simp only [hc5, Bool.false_eq_true, ↓reduceIte] at h ⊢
            by_cases hc6 : (listReadU16LE bytes 16 != 2) = true
            · simp [hc6] at h
            · simp only [hc6, Bool.false_eq_true, ↓reduceIte] at h ⊢
              by_cases hc7 : (listReadU16LE bytes 18 != 183) = true
              · simp [hc7] at h
              · simp only [hc7, Bool.false_eq_true, ↓reduceIte] at h ⊢
                by_cases hc8 : (listReadU16LE bytes 54 != 56) = true
                · simp [hc8] at h
                · simp only [hc8, Bool.false_eq_true, ↓reduceIte] at h ⊢
                  by_cases hc9 : (listReadU16LE bytes 56 == 0) = true
                  · simp [hc9] at h
                  · simp only [hc9, Bool.false_eq_true, ↓reduceIte] at h ⊢
                    by_cases hc10 : listReadU64LE bytes 32 + listReadU16LE bytes 56 * 56 > fileSize
                    · simp [hc10] at h
                    · simp only [hc10, ↓reduceIte, fastDropBytes_eq_drop] at h ⊢
                      cases hph : fastParseProgramHeaders fileSize (listReadU64LE bytes 32)
                          (listReadU16LE bytes 56 * 56) (listReadU16LE bytes 56)
                          (bytes.drop (listReadU64LE bytes 32)) [] 0#64 0 with
                      | none => simp [hph] at h
                      | some phRes =>
                        rcases phRes with ⟨segs, phdrVaddr, maxEnd⟩
                        simp only [hph] at h
                        have ⟨hsegs_valid, hph_ok⟩ := fastParseProgramHeaders_sound (bytes := bytes) hfs_def.symm
                          (listReadU16LE bytes 56) (bytes.drop (listReadU64LE bytes 32))
                          [] segs 0#64 phdrVaddr 0 maxEnd (fun _ hd => nomatch hd) hph
                        change parseProgramHeaders bytes fileSize _ _ _ _ [] 0#64 0 = _ at hph_ok
                        rw [hph_ok]
                        simp only []
                        by_cases hsym_neg : (!fastCheckSymtabWithSh bytes
                            (bytes.drop (listReadU64LE bytes 40)) fileSize
                            (listReadU64LE bytes 40) (listReadU16LE bytes 58)
                            (listReadU16LE bytes 60)) = true
                        · simp [hsym_neg] at h
                        · simp only [hsym_neg, Bool.false_eq_true, ↓reduceIte] at h
                          have hsym : fastCheckSymtabWithSh bytes
                              (bytes.drop (listReadU64LE bytes 40)) fileSize
                              (listReadU64LE bytes 40) (listReadU16LE bytes 58)
                              (listReadU16LE bytes 60) = true := by
                            cases hb : fastCheckSymtabWithSh bytes
                              (bytes.drop (listReadU64LE bytes 40)) fileSize
                              (listReadU64LE bytes 40) (listReadU16LE bytes 58)
                              (listReadU16LE bytes 60)
                            · simp [hb] at hsym_neg
                            · rfl
                          rcases fastCheckSymtabWithSh_sound hsym with ⟨syms, hsym_ok⟩
                          change parseSymtab bytes fileSize _ _ _ = .ok syms at hsym_ok
                          rw [hsym_ok]
                          dsimp only [Bind.bind, Except.bind]
                          generalize hcand :
                            ({ entry     := BitVec.ofNat 64 (listReadU64LE bytes 24)
                               phdrVaddr := phdrVaddr
                               phent     := 56
                               phnum     := listReadU16LE bytes 56
                               segments  := segs
                               brkStart  := BitVec.ofNat 64 maxEnd } : FastElfDesc) = cand at h
                          by_cases hwf_neg : (!fastWellFormedDesc cand) = true
                          · simp only [hwf_neg, ↓reduceIte] at h; nomatch h
                          · simp only [hwf_neg, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h
                            subst h hcand hfs_def
                            have hwf_desc : fastWellFormedDesc
                                { entry     := BitVec.ofNat 64 (listReadU64LE bytes 24)
                                  phdrVaddr := phdrVaddr
                                  phent     := 56
                                  phnum     := listReadU16LE bytes 56
                                  segments  := segs
                                  brkStart  := BitVec.ofNat 64 maxEnd } = true := by
                              cases hb : fastWellFormedDesc
                                { entry     := BitVec.ofNat 64 (listReadU64LE bytes 24)
                                  phdrVaddr := phdrVaddr
                                  phent     := 56
                                  phnum     := listReadU16LE bytes 56
                                  segments  := segs
                                  brkStart  := BitVec.ofNat 64 maxEnd }
                              · simp [hb] at hwf_neg
                              · rfl
                            let cand0 : FastElfDesc :=
                              { entry     := BitVec.ofNat 64 (listReadU64LE bytes 24)
                                phdrVaddr := phdrVaddr
                                phent     := 56
                                phnum     := listReadU16LE bytes 56
                                segments  := segs
                                brkStart  := BitVec.ofNat 64 maxEnd }
                            have hwf_base : (cand0.toElfImage bytes).WellFormed = true := by
                              rw [← fastWellFormedDesc_eq hsegs_valid]
                              exact hwf_desc
                            have hwf_img : ({ cand0.toElfImage bytes with symbols := syms }).WellFormed = true :=
                              hwf_base
                            refine ⟨hsegs_valid, hwf_base, syms, ?_⟩
                            change (if !({ cand0.toElfImage bytes with symbols := syms }).WellFormed
                                    then _ else _) = _
                            simp only [hwf_img, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
                            rfl

/-- Kernel-exposed field-wise equality on `FastSegDesc` (avoids module-private derived `decEq`). -/
@[expose] def FastSegDesc.beq (a b : FastSegDesc) : Bool :=
  a.start == b.start && a.perm == b.perm && a.regionSize == b.regionSize &&
  a.fileStart == b.fileStart && a.fileLen == b.fileLen &&
  a.padLen == b.padLen && a.nonAnonLen == b.nonAnonLen

private theorem FastSegDesc.beq_eq {a b : FastSegDesc} (h : FastSegDesc.beq a b = true) : a = b := by
  cases a; cases b
  simp only [FastSegDesc.beq, Bool.and_eq_true, beq_iff_eq] at h
  rcases h with ⟨⟨⟨⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩, rfl⟩, rfl⟩, rfl⟩
  rfl

/-- Kernel-exposed list equality on `List FastSegDesc`. -/
@[expose] def fastSegListEq : List FastSegDesc → List FastSegDesc → Bool
  | [], [] => true
  | a :: as, b :: bs => FastSegDesc.beq a b && fastSegListEq as bs
  | _, _ => false

private theorem fastSegListEq_eq :
    ∀ {as bs : List FastSegDesc}, fastSegListEq as bs = true → as = bs
  | [], [], _ => rfl
  | [], _ :: _, h => by simp [fastSegListEq] at h
  | _ :: _, [], h => by simp [fastSegListEq] at h
  | a :: as, b :: bs, h => by
    simp only [fastSegListEq, Bool.and_eq_true] at h
    rw [FastSegDesc.beq_eq h.1, fastSegListEq_eq h.2]

/-- Kernel-exposed field-wise equality on `FastElfDesc`. -/
@[expose] def FastElfDesc.beq (a b : FastElfDesc) : Bool :=
  a.entry == b.entry && a.phdrVaddr == b.phdrVaddr && a.phent == b.phent &&
  a.phnum == b.phnum && a.brkStart == b.brkStart && fastSegListEq a.segments b.segments

private theorem FastElfDesc.beq_eq {a b : FastElfDesc} (h : FastElfDesc.beq a b = true) : a = b := by
  cases a; cases b
  simp only [FastElfDesc.beq, Bool.and_eq_true, beq_iff_eq] at h
  rcases h with ⟨⟨⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩, rfl⟩, hs⟩
  rw [fastSegListEq_eq hs]

/-- Zero-segment-scan scalar ELF64 parse checker against a `FastElfDesc`. -/
@[expose] noncomputable def fastCheckElfDesc (bytes : List (BitVec 8)) (desc : FastElfDesc) : Bool :=
  match fastParseDesc bytes with
  | none => false
  | some d => FastElfDesc.beq d desc

private theorem fastCheckElfDesc_sound {bytes : List (BitVec 8)} {desc : FastElfDesc}
    (h : fastCheckElfDesc bytes desc = true) : fastParseDesc bytes = some desc := by
  unfold fastCheckElfDesc at h
  cases hp : fastParseDesc bytes with
  | none => simp [hp] at h
  | some d =>
    simp only [hp] at h
    rw [FastElfDesc.beq_eq h]

theorem _root_.Arm64.Process.ElfImage.exists_parse_of_fastCheckDesc
    {bytes : List (BitVec 8)} {desc : FastElfDesc}
    (h : fastCheckElfDesc bytes desc = true) :
    ∃ syms : List (String × BitVec 64),
      ElfImage.parse bytes = .ok { desc.toElfImage bytes with symbols := syms } :=
  (fastParseDesc_sound (fastCheckElfDesc_sound h)).2.2

/-- Every segment descriptor in `desc.segments` satisfies `d.ValidFor bytes.length` once
    `fastCheckElfDesc bytes desc = true`. -/
theorem FastSegDesc.validFor_of_fastCheckDesc
    {bytes : List (BitVec 8)} {desc : FastElfDesc}
    (hp : fastCheckElfDesc bytes desc = true)
    {d : FastSegDesc} (hmem : d ∈ desc.segments) :
    d.ValidFor bytes.length :=
  (fastParseDesc_sound (fastCheckElfDesc_sound hp)).1 d hmem

/-- Indexed variant of `FastSegDesc.validFor_of_fastCheckDesc`. -/
theorem FastSegDesc.validFor_of_fastCheckDesc_get?
    {bytes : List (BitVec 8)} {desc : FastElfDesc} {segIdx : Nat} {d : FastSegDesc}
    (hp : fastCheckElfDesc bytes desc = true)
    (hseg : fastGet? desc.segments segIdx = some d) :
    d.ValidFor bytes.length :=
  FastSegDesc.validFor_of_fastCheckDesc hp (fastGet?_mem hseg)

/-- Tail-recursively compare a list of `Snapshot.Region`s against `FastSegDesc`s over `bytes`. -/
@[expose] def fastSegmentsMatch (bytes : List (BitVec 8)) :
    List Snapshot.Region → List FastSegDesc → Bool
  | [], [] => true
  | r :: rs, d :: ds =>
    if r.start == d.start && r.perm == d.perm && r.nonAnonLen == d.nonAnonLen &&
       fastBytesEq r.bytes (d.toBytes bytes) then
      fastSegmentsMatch bytes rs ds
    else
      false
  | _, _ => false

private theorem fastSegmentsMatch_sound {bytes : List (BitVec 8)} :
    ∀ {rs : List Snapshot.Region} {ds : List FastSegDesc},
      fastSegmentsMatch bytes rs ds = true →
      ds.map (FastSegDesc.toRegion bytes) = rs
  | [], [], _ => rfl
  | [], _ :: _, h => by simp [fastSegmentsMatch] at h
  | _ :: _, [], h => by simp [fastSegmentsMatch] at h
  | r :: rs, d :: ds, h => by
    simp only [fastSegmentsMatch] at h
    split at h
    · next hcond =>
      simp only [Bool.and_eq_true, beq_iff_eq] at hcond
      rcases hcond with ⟨⟨⟨hstart, hperm⟩, hna⟩, hbytes⟩
      have hb : r.bytes = d.toBytes bytes := fastBytesEq_iff.mp hbytes
      have hr : FastSegDesc.toRegion bytes d = r := by
        cases r
        simp only [FastSegDesc.toRegion] at *
        subst hstart hperm hna hb
        rfl
      simp [hr, fastSegmentsMatch_sound h]
    · cases h

/-- Tail-recursive boolean checker verifying that `ElfImage.parse bytes` succeeds and equals
    `{ imgBase with symbols := syms }` for some `.symtab` list `syms`, without allocating symbol
    strings. -/
@[expose] noncomputable def fastCheckElfParse (bytes : List (BitVec 8)) (imgBase : ElfImage) : Bool :=
  match fastParseDesc bytes with
  | none => false
  | some desc =>
    imgBase.entry == desc.entry &&
    imgBase.phdrVaddr == desc.phdrVaddr &&
    imgBase.phent == desc.phent &&
    imgBase.phnum == desc.phnum &&
    imgBase.brkStart == desc.brkStart &&
    fastSegmentsMatch bytes imgBase.segments desc.segments

theorem fastCheckElfParse_of_fastCheckDesc
    {bytes : List (BitVec 8)} {desc : FastElfDesc}
    (h : fastCheckElfDesc bytes desc = true) :
    fastCheckElfParse bytes (desc.toElfImage bytes) = true := by
  have hp := fastCheckElfDesc_sound h
  unfold fastCheckElfParse
  rw [hp]
  have hseg : ∀ ds : List FastSegDesc,
      fastSegmentsMatch bytes (ds.map (FastSegDesc.toRegion bytes)) ds = true := by
    intro ds
    induction ds with
    | nil => rfl
    | cons d rest ih =>
      simp [fastSegmentsMatch, FastSegDesc.toRegion, fastBytesEq_iff, ih]
  simp [FastElfDesc.toElfImage, hseg]

theorem _root_.Arm64.Process.ElfImage.exists_parse_of_fastCheck
    {bytes : List (BitVec 8)} {imgBase : ElfImage}
    (h : fastCheckElfParse bytes imgBase = true) :
    ∃ syms : List (String × BitVec 64),
      ElfImage.parse bytes = .ok { imgBase with symbols := syms } := by
  unfold fastCheckElfParse at h
  cases hp : fastParseDesc bytes with
  | none => simp [hp] at h
  | some desc =>
    simp only [hp, Bool.and_eq_true, beq_iff_eq] at h
    rcases h with ⟨⟨⟨⟨⟨he, hph⟩, hphent⟩, hphnum⟩, hbrk⟩, hsegs⟩
    have hmap := fastSegmentsMatch_sound hsegs
    rcases (fastParseDesc_sound hp).2.2 with ⟨syms, hparse⟩
    refine ⟨syms, ?_⟩
    cases imgBase
    simp only [FastElfDesc.toElfImage] at *
    subst he hph hphent hphnum hbrk hmap
    exact hparse

/-- Direct summary bridge for static carving: `fastCheckElfDesc` yields a well-formed `ElfImage`
    with the descriptor's exact scalar header fields and `brkStart ≤ bound`. -/
theorem parse_ok_of_fastCheckElfDesc
    {bytes : List (BitVec 8)} {desc : FastElfDesc} {bound : Nat}
    (hcheck : fastCheckElfDesc bytes desc = true)
    (hbrk : decide (desc.brkStart.toNat ≤ bound) = true) :
    ∃ img,
      ElfImage.parse bytes = .ok img ∧
      img.WellFormed = true ∧
      img.entry = desc.entry ∧
      img.phdrVaddr = desc.phdrVaddr ∧
      img.phent = desc.phent ∧
      img.phnum = desc.phnum ∧
      img.brkStart.toNat ≤ bound := by
  have hp := fastCheckElfDesc_sound hcheck
  rcases fastParseDesc_sound hp with ⟨_, hwf, syms, hparse⟩
  refine ⟨{ desc.toElfImage bytes with symbols := syms }, hparse, hwf,
    rfl, rfl, rfl, rfl, of_decide_eq_true hbrk⟩

/-- Bridge `fastBytesEq hdr (fastTake n bytes) = true` to `hdr = List.take n bytes`. -/
theorem hdr_eq_of_fastBytesEq {hdr bytes : List (BitVec 8)} {n : Nat}
    (h : fastBytesEq hdr (fastTake n bytes) = true) :
    hdr = List.take n bytes := by
  rw [fastBytesEq_iff, fastTake_eq_take] at h
  exact h

/-! ## 4. Single-Pass `O(|seg|)` Subslice Checkers (`checkSortedSubslices`, `SliceTree`) -/

/-- Right-nested separating conjunction of a list of `SepProp` assertions. -/
@[expose] def sepList : List Carbon.SepProp → Carbon.SepProp
  | [] => Carbon.emp
  | P :: Ps => P ∗ sepList Ps

@[simp] theorem sepList_nil : sepList [] = Carbon.emp := rfl

@[simp] theorem sepList_cons (P : Carbon.SepProp) (Ps : List Carbon.SepProp) :
    sepList (P :: Ps) = (P ∗ sepList Ps) := rfl

theorem sepList_append : ∀ (xs ys : List Carbon.SepProp),
    sepList (xs ++ ys) = (sepList xs ∗ sepList ys)
  | [], ys => by simp [Carbon.emp_sepConj]
  | P :: Ps, ys => by simp [sepList_append Ps ys, Carbon.sepConj_assoc]

/-- Advance `k` bytes in `rem` using `fastDropBytes` + primitive `Nat.rec` / `List.rec`
    (`O(log k)` stack depth, zero `Nat.brecOn`, zero `_sparseCasesOn`), returning `none` if
    `rem.length < k`. -/
@[expose] def skipBytes (k : Nat) (rem : List (BitVec 8)) : Option (List (BitVec 8)) :=
  @Nat.rec (fun _ => Option (List (BitVec 8)))
    (some rem)
    (fun m _ =>
      @List.rec (BitVec 8) (fun _ => Option (List (BitVec 8)))
        none
        (fun _ xs _ => some xs)
        (fastDropBytes m rem))
    k

private theorem skipBytes_eq (k : Nat) (rem : List (BitVec 8)) :
    skipBytes k rem = if k ≤ rem.length then some (rem.drop k) else none := by
  cases k with
  | zero =>
    change some rem = if 0 ≤ rem.length then some (rem.drop 0) else none
    simp
  | succ m =>
    change @List.rec (BitVec 8) (fun _ => Option (List (BitVec 8))) none (fun _ xs _ => some xs)
        (fastDropBytes m rem) =
      if m + 1 ≤ rem.length then some (rem.drop (m + 1)) else none
    rw [fastDropBytes_eq_drop]
    have hlen : (rem.drop m).length = rem.length - m := List.length_drop
    cases hd : rem.drop m with
    | nil =>
      rw [hd, List.length_nil] at hlen
      have hnot : ¬(m + 1 ≤ rem.length) := by omega
      simp [hnot]
    | cons _ xs =>
      rw [hd, List.length_cons] at hlen
      have hle : m + 1 ≤ rem.length := by omega
      have hdrop1 : rem.drop (m + 1) = xs := by
        rw [← List.drop_drop, hd]
        rfl
      simp [hle, hdrop1]

private theorem skipBytes_sound (k : Nat) {rem rem1 : List (BitVec 8)}
    (h : skipBytes k rem = some rem1) :
    ∃ pfx : List (BitVec 8), pfx.length = k ∧ rem = pfx ++ rem1 := by
  rw [skipBytes_eq] at h
  by_cases hle : k ≤ rem.length
  · simp only [hle, ↓reduceIte, Option.some.injEq] at h
    subst h
    exact ⟨rem.take k, List.length_take_of_le hle, (List.take_append_drop k rem).symm⟩
  · simp [hle] at h

/-- Tail-recursively verify that `slice` is a prefix of `rem`, accumulating `pos + slice.length`
    and returning `some (endPos, remAfterSlice)` in a single pass. -/
@[expose] def matchPrefixAt :
    Nat → List (BitVec 8) → List (BitVec 8) → Option (Nat × List (BitVec 8))
  | pos, [], xs => some (pos, xs)
  | _, _ :: _, [] => none
  | pos, b :: bs, x :: xs =>
    if b == x then withNat (pos + 1) fun pos' => matchPrefixAt pos' bs xs else none

private theorem matchPrefixAt_of_prefix :
    ∀ (slice : List (BitVec 8)) (pos : Nat) (rem' : List (BitVec 8)),
      matchPrefixAt pos slice (slice ++ rem') = some (pos + slice.length, rem')
  | [], pos, rem' => by simp [matchPrefixAt]
  | b :: bs, pos, rem' => by
    simp only [List.cons_append, matchPrefixAt, beq_self_eq_true, ↓reduceIte, withNat_eq,
      matchPrefixAt_of_prefix bs (pos + 1) rem', List.length_cons]
    congr 1
    exact Prod.ext (by omega) rfl

private theorem matchPrefixAt_sound :
    ∀ (slice : List (BitVec 8)) {pos : Nat} {rem rem' : List (BitVec 8)} {endPos : Nat},
      matchPrefixAt pos slice rem = some (endPos, rem') →
      endPos = pos + slice.length ∧ rem = slice ++ rem'
  | [], _, _, _, _, h => by
    simp only [matchPrefixAt, Option.some.injEq, Prod.mk.injEq] at h
    rcases h with ⟨rfl, rfl⟩
    simp
  | _ :: _, _, [], _, _, h => by cases h
  | b :: bs, pos, x :: xs, _, _, h => by
    simp only [matchPrefixAt, withNat_eq] at h
    by_cases hbx : (b == x) = true
    · simp only [hbx, ↓reduceIte] at h
      have heq : b = x := beq_iff_eq.mp hbx
      subst heq
      rcases matchPrefixAt_sound bs h with ⟨hend, hs⟩
      rw [hs]
      exact ⟨by simp [hend]; omega, rfl⟩
    · simp [hbx] at h

/-- Cursor scan from byte offset `pos` with remaining segment tail `rem`. -/
@[expose] noncomputable def scanSubslices :
    Nat → List (BitVec 8) → List (Nat × List (BitVec 8)) → Bool
  | _, _, [] => true
  | pos, rem, (off, slice) :: rest =>
    if pos ≤ off then
      withNat (off - pos) fun gap =>
      match skipBytes gap rem with
      | none => false
      | some rem1 =>
        match matchPrefixAt off slice rem1 with
        | none => false
        | some (endPos, rem2) => scanSubslices endPos rem2 rest
    else
      false

/-- Single-pass `O(|segBytes|)` batch subslice checker over `segBytes`.
    Walks `segBytes` at most once (halting early once `items` is exhausted), verifying
    non-overlapping sorted order, segment bounds, and `(segBytes.drop off).take slice.length = slice`
    for every `(off, slice) ∈ items`. -/
@[expose] noncomputable def checkSortedSubslices (segBytes : List (BitVec 8))
    (items : List (Nat × List (BitVec 8))) : Bool :=
  scanSubslices 0 segBytes items

private theorem scanSubslices_mem_sound {segBytes : List (BitVec 8)} :
    ∀ (items : List (Nat × List (BitVec 8))) {pos : Nat},
      pos ≤ segBytes.length →
      scanSubslices pos (segBytes.drop pos) items = true →
      ∀ {off : Nat} {slice : List (BitVec 8)},
        (off, slice) ∈ items →
        off + slice.length ≤ segBytes.length ∧ (segBytes.drop off).take slice.length = slice
  | [], _, _, _, _, _, hmem => nomatch hmem
  | (off0, slice0) :: rest, pos, hpos, hscan, _, _, hmem => by
    simp only [scanSubslices, withNat_eq] at hscan
    by_cases hle : pos ≤ off0
    · simp only [hle, ↓reduceIte] at hscan
      cases hskip : skipBytes (off0 - pos) (segBytes.drop pos) with
      | none => simp [hskip] at hscan
      | some rem1 =>
        simp only [hskip] at hscan
        rcases skipBytes_sound (off0 - pos) hskip with ⟨pfx, hpfx_len, hpfx_eq⟩
        have hrem1_eq : rem1 = segBytes.drop off0 := by
          have hdrop_pfx : (segBytes.drop pos).drop (off0 - pos) = rem1 := by
            rw [hpfx_eq, ← hpfx_len, List.drop_left]
          rw [← hdrop_pfx, List.drop_drop, show pos + (off0 - pos) = off0 by omega]
        cases hmatch : matchPrefixAt off0 slice0 rem1 with
        | none => simp [hmatch] at hscan
        | some pair =>
          rcases pair with ⟨endPos, rem2⟩
          simp only [hmatch] at hscan
          rcases matchPrefixAt_sound slice0 hmatch with ⟨hend, hslice_eq⟩
          have hoff0_bnd : off0 + slice0.length ≤ segBytes.length := by
            have h1 : (segBytes.drop off0).length = segBytes.length - off0 := List.length_drop
            have h2 : pfx.length + rem1.length = (segBytes.drop pos).length := by
              rw [← List.length_append, ← hpfx_eq]
            have h3 : (segBytes.drop pos).length = segBytes.length - pos := List.length_drop
            have h4 : slice0.length + rem2.length = rem1.length := by
              rw [← List.length_append, ← hslice_eq]
            omega
          have hslice0_take : (segBytes.drop off0).take slice0.length = slice0 := by
            rw [← hrem1_eq, hslice_eq, List.take_left]
          have hrem2_eq : rem2 = segBytes.drop endPos := by
            have hdrop_s : rem1.drop slice0.length = rem2 := by
              rw [hslice_eq, List.drop_left]
            rw [← hdrop_s, hrem1_eq, List.drop_drop, ← hend]
          rcases List.mem_cons.mp hmem with hhead | htail
          · cases hhead
            exact ⟨hoff0_bnd, hslice0_take⟩
          · rw [hrem2_eq] at hscan
            exact scanSubslices_mem_sound rest (by omega) hscan htail
    · simp [hle] at hscan

/-- Core membership soundness of `checkSortedSubslices`. -/
theorem checkSortedSubslices_mem_sound {segBytes : List (BitVec 8)}
    {items : List (Nat × List (BitVec 8))}
    (h : checkSortedSubslices segBytes items = true)
    {off : Nat} {slice : List (BitVec 8)}
    (hmem : (off, slice) ∈ items) :
    off + slice.length ≤ segBytes.length ∧ (segBytes.drop off).take slice.length = slice :=
  scanSubslices_mem_sound items (Nat.zero_le _) (by simpa [checkSortedSubslices] using h) hmem

/-- Indexed soundness of `checkSortedSubslices` via `fastGet?`. -/
theorem checkSortedSubslices_get?_sound {segBytes : List (BitVec 8)}
    {items : List (Nat × List (BitVec 8))} {idx off : Nat} {slice : List (BitVec 8)}
    (h : checkSortedSubslices segBytes items = true)
    (hget : fastGet? items idx = some (off, slice)) :
    off + slice.length ≤ segBytes.length ∧ (segBytes.drop off).take slice.length = slice :=
  checkSortedSubslices_mem_sound h (fastGet?_mem hget)

/-- Unconditional `take ++ replicate` representation of `FastSegDesc.toBytes`. -/
theorem FastSegDesc.toBytes_eq_append (bytes : List (BitVec 8)) (d : FastSegDesc) :
    d.toBytes bytes = (bytes.drop d.fileStart).take d.fileLen ++ List.replicate d.padLen 0#8 := by
  unfold FastSegDesc.toBytes
  by_cases hfl : (d.fileLen == 0) = true
  · have hfl0 : d.fileLen = 0 := beq_iff_eq.mp hfl
    simp [hfl0]
  · simp only [hfl, Bool.false_eq_true, ↓reduceIte]
    by_cases hpad : (d.padLen == 0) = true
    · have hpad0 : d.padLen = 0 := beq_iff_eq.mp hpad
      simp [hpad0]
    · simp [hpad]

private theorem scanSubslices_cons_of_slice {segBytes : List (BitVec 8)}
    {pos off : Nat} {slice : List (BitVec 8)} {rest : List (Nat × List (BitVec 8))}
    (hle : pos ≤ off)
    (hbnd : off + slice.length ≤ segBytes.length)
    (htake : (segBytes.drop off).take slice.length = slice)
    (hrest : scanSubslices (off + slice.length) (segBytes.drop (off + slice.length)) rest = true) :
    scanSubslices pos (segBytes.drop pos) ((off, slice) :: rest) = true := by
  have hgap_le : off - pos ≤ (segBytes.drop pos).length := by
    rw [List.length_drop]; omega
  have hrem1 : (segBytes.drop pos).drop (off - pos) = segBytes.drop off := by
    rw [List.drop_drop, show pos + (off - pos) = off by omega]
  have hrem_split : segBytes.drop off = slice ++ segBytes.drop (off + slice.length) := by
    have htd := List.take_append_drop slice.length (segBytes.drop off)
    rw [htake, List.drop_drop] at htd
    exact htd.symm
  unfold scanSubslices
  simp only [hle, ↓reduceIte, withNat_eq, skipBytes_eq, hgap_le]
  rw [hrem1, hrem_split, matchPrefixAt_of_prefix]
  exact hrest

/-- Match `slice` starting at segment offset `pos` against `fileRem` for offsets `< fileLen` and
    `0#8` zero-padding for offsets `≥ fileLen`. -/
@[expose] def matchSegSliceAt (fileLen : Nat) :
    Nat → List (BitVec 8) → List (BitVec 8) → Option (Nat × List (BitVec 8))
  | pos, fileRem, [] => some (pos, fileRem)
  | pos, fileRem, b :: bs =>
    if pos < fileLen then
      match fileRem with
      | [] => none
      | x :: xs =>
        if b == x then
          withNat (pos + 1) fun pos' => matchSegSliceAt fileLen pos' xs bs
        else
          none
    else
      if b == 0#8 then
        withNat (pos + 1) fun pos' => matchSegSliceAt fileLen pos' fileRem bs
      else
        none

/-- Cursor scan for `checkSegDescSubslices`. -/
@[expose] noncomputable def scanSegDescSubslices (fileLen regionSize : Nat) :
    Nat → List (BitVec 8) → List (Nat × List (BitVec 8)) → Bool
  | _, _, [] => true
  | pos, fileRem, (off, slice) :: rest =>
    if pos ≤ off then
      withNat (min off fileLen - min pos fileLen) fun fileGap =>
      match skipBytes fileGap fileRem with
      | none => false
      | some fileRem1 =>
        match matchSegSliceAt fileLen off fileRem1 slice with
        | none => false
        | some (endPos, fileRem2) =>
          if endPos ≤ regionSize then
            scanSegDescSubslices fileLen regionSize endPos fileRem2 rest
          else
            false
    else
      false

/-- Single-pass batch subslice checker directly over raw ELF `bytes` and a `FastSegDesc` `d`
    (never materializes `d.toBytes bytes` in the kernel). -/
@[expose] noncomputable def checkSegDescSubslices (bytes : List (BitVec 8)) (d : FastSegDesc)
    (items : List (Nat × List (BitVec 8))) : Bool :=
  if items.isEmpty then
    true
  else if d.fileLen == 0 then
    scanSegDescSubslices 0 d.regionSize 0 [] items
  else
    withList (fastDrop d.fileStart bytes) fun fileStartBytes =>
    scanSegDescSubslices d.fileLen d.regionSize 0 fileStartBytes items

private theorem matchSegSliceAt_endPos (fileLen : Nat) :
    ∀ (slice : List (BitVec 8)) {pos endPos : Nat} {fileRem fileRem' : List (BitVec 8)},
      matchSegSliceAt fileLen pos fileRem slice = some (endPos, fileRem') →
      endPos = pos + slice.length
  | [], _, _, _, _, h => by
    simp only [matchSegSliceAt, Option.some.injEq, Prod.mk.injEq] at h
    rcases h with ⟨rfl, _⟩; simp
  | b :: bs, pos, _, fileRem, _, h => by
    simp only [matchSegSliceAt, withNat_eq] at h
    by_cases hlt : pos < fileLen
    · simp only [hlt, ↓reduceIte] at h
      cases fileRem with
      | nil => simp at h
      | cons x xs =>
        simp only at h
        by_cases hbx : (b == x) = true
        · simp only [hbx, ↓reduceIte] at h
          have ih := matchSegSliceAt_endPos fileLen bs h
          simp [ih]; omega
        · simp [hbx] at h
    · simp only [hlt, ↓reduceIte] at h
      by_cases hb0 : (b == 0#8) = true
      · simp only [hb0, ↓reduceIte] at h
        have ih := matchSegSliceAt_endPos fileLen bs h
        simp [ih]; omega
      · simp [hb0] at h

private theorem seg_drop_cons_of_lt {bytes : List (BitVec 8)}
    {fileStart fileLen padLen pos : Nat} {x : BitVec 8} {xs : List (BitVec 8)}
    (hfile : fileStart + fileLen ≤ bytes.length)
    (hlt : pos < fileLen)
    (hrem : bytes.drop (fileStart + pos) = x :: xs) :
    ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop pos =
      x :: ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop (pos + 1) := by
  have hflen : ((bytes.drop fileStart).take fileLen).length = fileLen :=
    List.length_take_of_le (by rw [List.length_drop]; omega)
  have h1 := List.drop_append_of_le_length (l₁ := (bytes.drop fileStart).take fileLen)
    (l₂ := List.replicate padLen 0#8) (i := pos) (by omega)
  have h2 := List.drop_append_of_le_length (l₁ := (bytes.drop fileStart).take fileLen)
    (l₂ := List.replicate padLen 0#8) (i := pos + 1) (by omega)
  have hxs : bytes.drop (fileStart + (pos + 1)) = xs := by
    have hd : (bytes.drop (fileStart + pos)).drop 1 = xs := by rw [hrem]; rfl
    rwa [List.drop_drop, show fileStart + pos + 1 = fileStart + (pos + 1) by omega] at hd
  have ht1 : ((bytes.drop fileStart).take fileLen).drop pos =
      x :: xs.take (fileLen - (pos + 1)) := by
    rw [List.drop_take, List.drop_drop, hrem,
      show fileLen - pos = (fileLen - (pos + 1)) + 1 by omega, List.take_succ_cons]
  have ht2 : ((bytes.drop fileStart).take fileLen).drop (pos + 1) =
      xs.take (fileLen - (pos + 1)) := by
    rw [List.drop_take, List.drop_drop, hxs]
  rw [h1, h2, ht1, ht2, List.cons_append]

private theorem seg_drop_cons_of_ge {bytes : List (BitVec 8)}
    {fileStart fileLen padLen pos : Nat}
    (hfile : fileStart + fileLen ≤ bytes.length)
    (hge : fileLen ≤ pos)
    (hlt : pos < fileLen + padLen) :
    ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop pos =
      0#8 :: ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop (pos + 1) := by
  have hflen : ((bytes.drop fileStart).take fileLen).length = fileLen :=
    List.length_take_of_le (by rw [List.length_drop]; omega)
  have hd1 : ((bytes.drop fileStart).take fileLen).drop pos = [] :=
    List.drop_eq_nil_of_le (by omega)
  have hd2 : ((bytes.drop fileStart).take fileLen).drop (pos + 1) = [] :=
    List.drop_eq_nil_of_le (by omega)
  have hs1 : ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop pos =
      List.replicate (padLen - (pos - fileLen)) 0#8 := by
    rw [List.drop_append, hd1, List.nil_append, hflen, List.drop_replicate]
  have hs2 : ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop (pos + 1) =
      List.replicate (padLen - ((pos + 1) - fileLen)) 0#8 := by
    rw [List.drop_append, hd2, List.nil_append, hflen, List.drop_replicate]
  rw [hs1, hs2,
    show padLen - (pos - fileLen) = (padLen - ((pos + 1) - fileLen)) + 1 by omega,
    List.replicate_succ]

private theorem matchSegSliceAt_sound {bytes : List (BitVec 8)}
    {fileStart fileLen padLen : Nat}
    (hfile : fileStart + fileLen ≤ bytes.length) :
    ∀ (slice : List (BitVec 8)) {pos endPos : Nat} {fileRem fileRem' : List (BitVec 8)},
      (0 < fileLen → fileRem = bytes.drop (fileStart + min pos fileLen)) →
      matchSegSliceAt fileLen pos fileRem slice = some (endPos, fileRem') →
      endPos ≤ fileLen + padLen →
      (0 < fileLen → fileRem' = bytes.drop (fileStart + min endPos fileLen)) ∧
      (((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop pos).take slice.length = slice
  | [], _, _, _, _, hinv, hmatch, _ => by
    simp only [matchSegSliceAt, Option.some.injEq, Prod.mk.injEq] at hmatch
    rcases hmatch with ⟨rfl, rfl⟩
    exact ⟨hinv, by simp⟩
  | b :: bs, pos, endPos, fileRem, fileRem', hinv, hmatch, hend_le => by
    have hend_eq := matchSegSliceAt_endPos fileLen (b :: bs) hmatch
    simp only [List.length_cons] at hend_eq
    simp only [matchSegSliceAt, withNat_eq] at hmatch
    by_cases hlt : pos < fileLen
    · simp only [hlt, ↓reduceIte] at hmatch
      have hfl_pos : 0 < fileLen := by omega
      have hrem_eq : fileRem = bytes.drop (fileStart + pos) := by
        rw [hinv hfl_pos, Nat.min_eq_left (Nat.le_of_lt hlt)]
      cases hfr : fileRem with
      | nil => simp [hfr] at hmatch
      | cons x xs =>
        simp only [hfr] at hmatch
        by_cases hbx : (b == x) = true
        · simp only [hbx, ↓reduceIte] at hmatch
          have hbx_eq : b = x := beq_iff_eq.mp hbx
          subst hbx_eq
          have hdrop_pos : bytes.drop (fileStart + pos) = b :: xs := hrem_eq.symm.trans hfr
          have hxs_inv : 0 < fileLen → xs = bytes.drop (fileStart + min (pos + 1) fileLen) := by
            intro _
            have hd : (bytes.drop (fileStart + pos)).drop 1 = xs := by rw [hdrop_pos]; rfl
            rw [List.drop_drop, show fileStart + pos + 1 = fileStart + (pos + 1) by omega] at hd
            rw [Nat.min_eq_left (by omega)]
            exact hd.symm
          rcases matchSegSliceAt_sound hfile bs hxs_inv hmatch hend_le with ⟨hinv', htake'⟩
          refine ⟨hinv', ?_⟩
          rw [seg_drop_cons_of_lt hfile hlt hdrop_pos, List.length_cons, List.take_succ_cons, htake']
        · simp [hbx] at hmatch
    · simp only [hlt, ↓reduceIte] at hmatch
      by_cases hb0 : (b == 0#8) = true
      · simp only [hb0, ↓reduceIte] at hmatch
        have hb0_eq : b = 0#8 := beq_iff_eq.mp hb0
        subst hb0_eq
        have hge : fileLen ≤ pos := by omega
        have hlt_tot : pos < fileLen + padLen := by omega
        have hinv_next : 0 < fileLen → fileRem = bytes.drop (fileStart + min (pos + 1) fileLen) := by
          intro hfl_pos
          rw [hinv hfl_pos, Nat.min_eq_right hge, Nat.min_eq_right (by omega)]
        rcases matchSegSliceAt_sound hfile bs hinv_next hmatch hend_le with ⟨hinv', htake'⟩
        refine ⟨hinv', ?_⟩
        rw [seg_drop_cons_of_ge hfile hge hlt_tot, List.length_cons, List.take_succ_cons, htake']
      · simp [hb0] at hmatch

private theorem scanSegDescSubslices_sound {bytes : List (BitVec 8)}
    {fileStart fileLen padLen regionSize : Nat}
    (hfile : fileStart + fileLen ≤ bytes.length)
    (hsum : fileLen + padLen = regionSize) :
    ∀ (items : List (Nat × List (BitVec 8))) {pos : Nat} {fileRem : List (BitVec 8)},
      (0 < fileLen → fileRem = bytes.drop (fileStart + min pos fileLen)) →
      scanSegDescSubslices fileLen regionSize pos fileRem items = true →
      scanSubslices pos
        (((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).drop pos)
        items = true
  | [], _, _, _, _ => rfl
  | (off, slice) :: rest, pos, fileRem, hinv, hscan => by
    simp only [scanSegDescSubslices, withNat_eq] at hscan
    by_cases hle : pos ≤ off
    · simp only [hle, ↓reduceIte] at hscan
      cases hskip : skipBytes (min off fileLen - min pos fileLen) fileRem with
      | none => simp [hskip] at hscan
      | some fileRem1 =>
        simp only [hskip] at hscan
        rcases skipBytes_sound (min off fileLen - min pos fileLen) hskip with ⟨pfx, hpfx_len, hpfx_eq⟩
        have hinv1 : 0 < fileLen → fileRem1 = bytes.drop (fileStart + min off fileLen) := by
          intro hfl_pos
          have hdrop : fileRem.drop (min off fileLen - min pos fileLen) = fileRem1 := by
            rw [hpfx_eq, ← hpfx_len, List.drop_left]
          rw [hinv hfl_pos, List.drop_drop, show fileStart + min pos fileLen +
            (min off fileLen - min pos fileLen) = fileStart + min off fileLen by omega] at hdrop
          exact hdrop.symm
        cases hmatch : matchSegSliceAt fileLen off fileRem1 slice with
        | none => simp [hmatch] at hscan
        | some pair =>
          rcases pair with ⟨endPos, fileRem2⟩
          simp only [hmatch] at hscan
          by_cases hend : endPos ≤ regionSize
          · simp only [hend, ↓reduceIte] at hscan
            have hend_eq := matchSegSliceAt_endPos fileLen slice hmatch
            have hend_pad : endPos ≤ fileLen + padLen := by omega
            rcases matchSegSliceAt_sound hfile slice hinv1 hmatch hend_pad with ⟨hinv2, htake⟩
            have hseg_len : ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).length =
                regionSize := by
              rw [List.length_append, List.length_take_of_le (by rw [List.length_drop]; omega),
                List.length_replicate, hsum]
            have hbnd : off + slice.length ≤
                ((bytes.drop fileStart).take fileLen ++ List.replicate padLen 0#8).length := by
              omega
            have ih := scanSegDescSubslices_sound hfile hsum rest hinv2 hscan
            rw [hend_eq] at ih
            exact scanSubslices_cons_of_slice hle hbnd htake ih
          · simp [hend] at hscan
    · simp [hle] at hscan

/-- Bridge theorem: `checkSegDescSubslices bytes d items = true` implies
    `checkSortedSubslices (d.toBytes bytes) items = true` without forcing `d.toBytes bytes` in the
    kernel. -/
theorem checkSortedSubslices_of_checkSegDescSubslices
    {bytes : List (BitVec 8)} {d : FastSegDesc} {items : List (Nat × List (BitVec 8))}
    (hv : d.ValidFor bytes.length)
    (h : checkSegDescSubslices bytes d items = true) :
    checkSortedSubslices (d.toBytes bytes) items = true := by
  rcases hv with ⟨hfile, hsum⟩
  unfold checkSortedSubslices
  rw [FastSegDesc.toBytes_eq_append]
  unfold checkSegDescSubslices at h
  cases items with
  | nil => rfl
  | cons hd tl =>
    simp only [List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte, withList_eq, fastDrop_eq_drop] at h
    by_cases hfl : (d.fileLen == 0) = true
    · simp only [hfl, ↓reduceIte] at h
      have hfl0 : d.fileLen = 0 := beq_iff_eq.mp hfl
      have hinv : 0 < 0 → ([] : List (BitVec 8)) = bytes.drop (d.fileStart + min 0 0) :=
        fun h0 => nomatch h0
      have hs := scanSegDescSubslices_sound (bytes := bytes) (fileStart := d.fileStart)
        (fileLen := 0) (padLen := d.padLen) (regionSize := d.regionSize)
        (by omega) (by omega) (hd :: tl) hinv h
      simpa [hfl0] using hs
    · simp only [hfl, Bool.false_eq_true, ↓reduceIte] at h
      have hinv : 0 < d.fileLen →
          bytes.drop d.fileStart = bytes.drop (d.fileStart + min 0 d.fileLen) := by
        intro _; simp
      exact scanSegDescSubslices_sound hfile hsum (hd :: tl) hinv h

/-- Extract a persistent executable subslice `codeAt (segStart + off) slice` from
    `codeAt segStart segBytes` via `checkSortedSubslices`. -/
theorem codeAt_of_checkSortedSubslices_mem {segStart : BitVec 64}
    {segBytes : List (BitVec 8)} {items : List (Nat × List (BitVec 8))}
    (h : checkSortedSubslices segBytes items = true)
    (hbound : segBytes.length ≤ 2 ^ 64)
    {off : Nat} {slice : List (BitVec 8)}
    (hmem : (off, slice) ∈ items) :
    Carbon.codeAt segStart segBytes ⊢ Carbon.codeAt (segStart + BitVec.ofNat 64 off) slice := by
  rcases checkSortedSubslices_mem_sound h hmem with ⟨hbnd, htake⟩
  rw [← htake]
  exact Carbon.ObjLink.codeAt_subslice hbnd hbound

/-- Indexed variant of `codeAt_of_checkSortedSubslices_mem`. -/
theorem codeAt_of_checkSortedSubslices_get? {segStart : BitVec 64}
    {segBytes : List (BitVec 8)} {items : List (Nat × List (BitVec 8))}
    {idx off : Nat} {slice : List (BitVec 8)}
    (h : checkSortedSubslices segBytes items = true)
    (hbound : segBytes.length ≤ 2 ^ 64)
    (hget : fastGet? items idx = some (off, slice)) :
    Carbon.codeAt segStart segBytes ⊢ Carbon.codeAt (segStart + BitVec.ofNat 64 off) slice :=
  codeAt_of_checkSortedSubslices_mem h hbound (fastGet?_mem hget)

/-- Extract a persistent read-only subslice `ptsTo (segStart + off) .discarded slice` from
    `ptsTo segStart .discarded segBytes` via `checkSortedSubslices`. -/
theorem ptsTo_discarded_of_checkSortedSubslices_mem {segStart : BitVec 64}
    {segBytes : List (BitVec 8)} {items : List (Nat × List (BitVec 8))}
    (h : checkSortedSubslices segBytes items = true)
    (hbound : segBytes.length ≤ 2 ^ 64)
    {off : Nat} {slice : List (BitVec 8)}
    (hmem : (off, slice) ∈ items) :
    Carbon.ptsTo segStart .discarded segBytes ⊢
      Carbon.ptsTo (segStart + BitVec.ofNat 64 off) .discarded slice := by
  rcases checkSortedSubslices_mem_sound h hmem with ⟨hbnd, htake⟩
  rw [← htake]
  exact Carbon.ObjLink.ptsTo_discarded_subslice hbnd hbound

/-- Indexed variant of `ptsTo_discarded_of_checkSortedSubslices_mem`. -/
theorem ptsTo_discarded_of_checkSortedSubslices_get? {segStart : BitVec 64}
    {segBytes : List (BitVec 8)} {items : List (Nat × List (BitVec 8))}
    {idx off : Nat} {slice : List (BitVec 8)}
    (h : checkSortedSubslices segBytes items = true)
    (hbound : segBytes.length ≤ 2 ^ 64)
    (hget : fastGet? items idx = some (off, slice)) :
    Carbon.ptsTo segStart .discarded segBytes ⊢
      Carbon.ptsTo (segStart + BitVec.ofNat 64 off) .discarded slice :=
  ptsTo_discarded_of_checkSortedSubslices_mem h hbound (fastGet?_mem hget)

private theorem scanSubslices_ptsTo_carve_sound (segStart : BitVec 64) (dq : Carbon.Dfrac) :
    ∀ (items : List (Nat × List (BitVec 8))) (pos : Nat) (rem : List (BitVec 8)),
      rem.length ≤ 2 ^ 64 →
      scanSubslices pos rem items = true →
      Carbon.ptsTo (segStart + BitVec.ofNat 64 pos) dq rem ⊢
        sepList (items.map fun (off, slice) => Carbon.ptsTo (segStart + BitVec.ofNat 64 off) dq slice)
  | [], _, _, _, _ => Carbon.affine_elim _
  | (off, slice) :: rest, pos, rem, hrem_bnd, hscan => by
    simp only [scanSubslices, withNat_eq] at hscan
    by_cases hle : pos ≤ off
    · simp only [hle, ↓reduceIte] at hscan
      cases hskip : skipBytes (off - pos) rem with
      | none => simp [hskip] at hscan
      | some rem1 =>
        simp only [hskip] at hscan
        rcases skipBytes_sound (off - pos) hskip with ⟨pfx, hpfx_len, rfl⟩
        cases hmatch : matchPrefixAt off slice rem1 with
        | none => simp [hmatch] at hscan
        | some pair =>
          rcases pair with ⟨endPos, rem2⟩
          simp only [hmatch] at hscan
          rcases matchPrefixAt_sound slice hmatch with ⟨rfl, rfl⟩
          have hpfx_bnd : pfx.length + (slice ++ rem2).length ≤ 2 ^ 64 := by
            simpa [List.length_append] using hrem_bnd
          have hsl_bnd : slice.length + rem2.length ≤ 2 ^ 64 := by
            simp only [List.length_append] at hrem_bnd; omega
          have hrem2_bnd : rem2.length ≤ 2 ^ 64 := by omega
          have hstep1 :
              Carbon.ptsTo (segStart + BitVec.ofNat 64 pos) dq (pfx ++ (slice ++ rem2)) ⊢
                Carbon.ptsTo (segStart + BitVec.ofNat 64 off) dq (slice ++ rem2) := by
            rw [Carbon.ptsTo_append hpfx_bnd, hpfx_len, BitVec.add_assoc, ← BitVec.ofNat_add,
              show pos + (off - pos) = off by omega]
            exact Carbon.sepConj_elim_right _ _
          have hstep2 :
              Carbon.ptsTo (segStart + BitVec.ofNat 64 off) dq (slice ++ rem2) =
                (Carbon.ptsTo (segStart + BitVec.ofNat 64 off) dq slice ∗
                 Carbon.ptsTo (segStart + BitVec.ofNat 64 (off + slice.length)) dq rem2) := by
            rw [Carbon.ptsTo_append hsl_bnd, BitVec.add_assoc, ← BitVec.ofNat_add]
          refine Carbon.Entails.trans hstep1 ?_
          rw [hstep2]
          exact Carbon.sepConj_mono_right _
            (scanSubslices_ptsTo_carve_sound segStart dq rest (off + slice.length) rem2 hrem2_bnd hscan)
    · simp [hle] at hscan

/-- Carve arbitrarily many sorted, non-overlapping sub-slices out of `ptsTo segStart .full segBytes`
    in a single linear scan, dropping unmentioned padding gaps via affine elimination. -/
theorem ptsTo_full_carve_of_checkSortedSubslices {segStart : BitVec 64}
    {segBytes : List (BitVec 8)} {items : List (Nat × List (BitVec 8))}
    (h : checkSortedSubslices segBytes items = true)
    (hbound : segBytes.length ≤ 2 ^ 64) :
    Carbon.ptsTo segStart .full segBytes ⊢
      sepList (items.map fun (off, slice) =>
        Carbon.ptsTo (segStart + BitVec.ofNat 64 off) .full slice) := by
  have h0 := scanSubslices_ptsTo_carve_sound segStart .full items 0 segBytes hbound h
  simpa [BitVec.add_zero] using h0

/-- Balanced binary tree of monotonic `(fileOff, len, slice)` witnesses for single-pass `O(|seg|)`
    verification combined with `O(log N)` proof projection (`AllSlicesMatch`). -/
inductive SliceTree where
  | empty
  | leaf (off len : Nat) (slice : List (BitVec 8))
  | node (left right : SliceTree)
  deriving Repr, Inhabited

/-- Step result for block-strided byte-prefix matching (`fail`, `done rem`, or `more slice' rem'`). -/
inductive MatchStepRes where
  | fail
  | done (rem : List (BitVec 8))
  | more (slice' rem' : List (BitVec 8))

/-- Closed primitive `List.rec` + `Bool.rec` byte-prefix matcher returning the remaining tail after
    `slice` (`0` `.defnInfo` unfoldings per byte, `0` `.match_1` constants, `0` loose type bvars in
    kernel WHNF). Used as the specification baseline and tail fallback beyond `64 MiB`. -/
@[expose] def fastMatchBytesRaw : List (BitVec 8) → List (BitVec 8) → Option (List (BitVec 8)) :=
  @List.rec (BitVec 8) (fun _ => List (BitVec 8) → Option (List (BitVec 8)))
    (fun rem => some rem)
    (fun a _ ih rem =>
      @List.rec (BitVec 8) (fun _ => Option (List (BitVec 8)))
        none
        (fun b r' _ =>
          @Bool.rec (fun _ => Option (List (BitVec 8)))
            none
            (ih r')
            (Nat.beq a.toFin.val b.toFin.val))
        rem)

private theorem fastMatchBytesRaw_sound :
    ∀ (slice : List (BitVec 8)) {rem rem' : List (BitVec 8)},
      fastMatchBytesRaw slice rem = some rem' → rem = slice ++ rem'
  | [], _, _, h => Option.some.inj h
  | _ :: _, [], _, h => by cases h
  | a :: bs, b :: r', _, h => by
    change @Bool.rec (fun _ => Option (List (BitVec 8))) none (fastMatchBytesRaw bs r')
        (Nat.beq a.toFin.val b.toFin.val) = some _ at h
    cases hbx : Nat.beq a.toFin.val b.toFin.val
    · rw [hbx] at h; cases h
    · rw [hbx] at h
      have heq : a = b := BitVec.eq_of_toFin_eq (Fin.ext (Nat.eq_of_beq_eq_true hbx))
      subst heq
      rw [fastMatchBytesRaw_sound bs h]; rfl

private theorem fastMatchBytesRaw_of_prefix :
    ∀ (slice rem' : List (BitVec 8)),
      fastMatchBytesRaw slice (slice ++ rem') = some rem'
  | [], _ => rfl
  | a :: bs, rem' => by
    change @Bool.rec (fun _ => Option (List (BitVec 8))) none (fastMatchBytesRaw bs (bs ++ rem'))
        (Nat.beq a.toFin.val a.toFin.val) = some rem'
    rw [Nat.beq_refl]
    exact fastMatchBytesRaw_of_prefix bs rem'

local macro "matchStep1B%" s:term:max r:term:max k:term:max : term =>
  `(@List.rec (BitVec 8) (fun _ => MatchStepRes)
      (MatchStepRes.done $r)
      (fun a s' _ =>
        @List.rec (BitVec 8) (fun _ => MatchStepRes)
          MatchStepRes.fail
          (fun b r' _ =>
            @Bool.rec (fun _ => MatchStepRes)
              MatchStepRes.fail
              ($k s' r')
              (Nat.beq a.toFin.val b.toFin.val))
          $r)
      $s)

/-- Unrolled 16-byte primitive matcher aligned with `IncludeBytes.cons16` chunks. -/
@[expose] def match16B (s r : List (BitVec 8)) : MatchStepRes :=
  matchStep1B% s r (fun s1 r1 =>
  matchStep1B% s1 r1 (fun s2 r2 =>
  matchStep1B% s2 r2 (fun s3 r3 =>
  matchStep1B% s3 r3 (fun s4 r4 =>
  matchStep1B% s4 r4 (fun s5 r5 =>
  matchStep1B% s5 r5 (fun s6 r6 =>
  matchStep1B% s6 r6 (fun s7 r7 =>
  matchStep1B% s7 r7 (fun s8 r8 =>
  matchStep1B% s8 r8 (fun s9 r9 =>
  matchStep1B% s9 r9 (fun s10 r10 =>
  matchStep1B% s10 r10 (fun s11 r11 =>
  matchStep1B% s11 r11 (fun s12 r12 =>
  matchStep1B% s12 r12 (fun s13 r13 =>
  matchStep1B% s13 r13 (fun s14 r14 =>
  matchStep1B% s14 r14 (fun s15 r15 =>
  matchStep1B% s15 r15 (fun s16 r16 => MatchStepRes.more s16 r16))))))))))))))))

/-- Sequence `step` twice while forcing the midpoint to WHNF via `MatchStepRes.rec`, doubling block
    stride with `+1` C++ kernel recursion depth. -/
@[expose] def pairMatch (step : List (BitVec 8) → List (BitVec 8) → MatchStepRes)
    (s r : List (BitVec 8)) : MatchStepRes :=
  @MatchStepRes.rec (fun _ => MatchStepRes)
    MatchStepRes.fail
    (fun rem => MatchStepRes.done rem)
    (fun s' r' => step s' r')
    (step s r)

@[expose] def match32B     (s r : List (BitVec 8)) : MatchStepRes := pairMatch match16B s r
@[expose] def match64B     (s r : List (BitVec 8)) : MatchStepRes := pairMatch match32B s r
@[expose] def match128B    (s r : List (BitVec 8)) : MatchStepRes := pairMatch match64B s r
@[expose] def match256B    (s r : List (BitVec 8)) : MatchStepRes := pairMatch match128B s r
@[expose] def match512B    (s r : List (BitVec 8)) : MatchStepRes := pairMatch match256B s r
@[expose] def match1024B   (s r : List (BitVec 8)) : MatchStepRes := pairMatch match512B s r
@[expose] def match2048B   (s r : List (BitVec 8)) : MatchStepRes := pairMatch match1024B s r
@[expose] def match4096B   (s r : List (BitVec 8)) : MatchStepRes := pairMatch match2048B s r
@[expose] def match8192B   (s r : List (BitVec 8)) : MatchStepRes := pairMatch match4096B s r
@[expose] def match16384B  (s r : List (BitVec 8)) : MatchStepRes := pairMatch match8192B s r
@[expose] def match32768B  (s r : List (BitVec 8)) : MatchStepRes := pairMatch match16384B s r
@[expose] def match65536B  (s r : List (BitVec 8)) : MatchStepRes := pairMatch match32768B s r
@[expose] def match131072B (s r : List (BitVec 8)) : MatchStepRes := pairMatch match65536B s r
@[expose] def match262144B (s r : List (BitVec 8)) : MatchStepRes := pairMatch match131072B s r

/-- Iterate a block matcher up to `n` times via primitive `Nat.rec`, forcing each block boundary to
    WHNF so large slices up to `n * blockSize` verify at bounded kernel recursion depth. -/
@[expose] def iterMatch (step : List (BitVec 8) → List (BitVec 8) → MatchStepRes) :
    Nat → List (BitVec 8) → List (BitVec 8) → MatchStepRes :=
  @Nat.rec (fun _ => List (BitVec 8) → List (BitVec 8) → MatchStepRes)
    (fun s r => MatchStepRes.more s r)
    (fun _ ih s r =>
      @MatchStepRes.rec (fun _ => MatchStepRes)
        MatchStepRes.fail
        (fun rem => MatchStepRes.done rem)
        (fun s' r' => ih s' r')
        (step s r))

/-- Bounded-depth block-strided byte-prefix matcher (`O(log N)` C++ kernel stack depth up to
    `64 MiB`, tiered `64 B` / `4 KiB` / `64 KiB` / `256 KiB × 256` so small slices stay shallow). -/
@[expose] def fastMatchBytes (slice rem : List (BitVec 8)) : Option (List (BitVec 8)) :=
  @MatchStepRes.rec (fun _ => Option (List (BitVec 8)))
    none
    (fun rem' => some rem')
    (fun s' r' => fastMatchBytesRaw s' r')
    (@MatchStepRes.rec (fun _ => MatchStepRes)
      MatchStepRes.fail
      (fun rem' => MatchStepRes.done rem')
      (fun s1 r1 =>
        @MatchStepRes.rec (fun _ => MatchStepRes)
          MatchStepRes.fail
          (fun rem' => MatchStepRes.done rem')
          (fun s2 r2 =>
            @MatchStepRes.rec (fun _ => MatchStepRes)
              MatchStepRes.fail
              (fun rem' => MatchStepRes.done rem')
              (fun s3 r3 => iterMatch match262144B 256 s3 r3)
              (match65536B s2 r2))
          (match4096B s1 r1))
      (match64B slice rem))

private def finishMatch : MatchStepRes → Option (List (BitVec 8))
  | .fail => none
  | .done rem => some rem
  | .more s' r' => fastMatchBytesRaw s' r'

private theorem matchStep1B_finish
    {k : List (BitVec 8) → List (BitVec 8) → MatchStepRes}
    (hk : ∀ s' r', finishMatch (k s' r') = fastMatchBytesRaw s' r')
    (s r : List (BitVec 8)) :
    finishMatch (matchStep1B% s r k) = fastMatchBytesRaw s r := by
  cases s with
  | nil => rfl
  | cons a s' =>
    cases r with
    | nil => rfl
    | cons b r' =>
      change finishMatch (@Bool.rec (fun _ => MatchStepRes) MatchStepRes.fail (k s' r')
          (Nat.beq a.toFin.val b.toFin.val)) =
        @Bool.rec (fun _ => Option (List (BitVec 8))) none (fastMatchBytesRaw s' r')
          (Nat.beq a.toFin.val b.toFin.val)
      cases Nat.beq a.toFin.val b.toFin.val
      · rfl
      · exact hk s' r'

private theorem match16B_finish (s r : List (BitVec 8)) :
    finishMatch (match16B s r) = fastMatchBytesRaw s r := by
  unfold match16B
  repeat apply matchStep1B_finish; intro _ _
  rfl

private theorem pairMatch_finish
    {step : List (BitVec 8) → List (BitVec 8) → MatchStepRes}
    (hstep : ∀ s r, finishMatch (step s r) = fastMatchBytesRaw s r)
    (s r : List (BitVec 8)) :
    finishMatch (pairMatch step s r) = fastMatchBytesRaw s r := by
  unfold pairMatch
  have h1 := hstep s r
  cases hs : step s r with
  | fail => simpa [hs, finishMatch] using h1
  | done rem => simpa [hs, finishMatch] using h1
  | more s' r' =>
    rw [hs] at h1
    exact (hstep s' r').trans h1

private theorem match32B_finish     (s r : List (BitVec 8)) : finishMatch (match32B s r)     = fastMatchBytesRaw s r := pairMatch_finish match16B_finish s r
private theorem match64B_finish     (s r : List (BitVec 8)) : finishMatch (match64B s r)     = fastMatchBytesRaw s r := pairMatch_finish match32B_finish s r
private theorem match128B_finish    (s r : List (BitVec 8)) : finishMatch (match128B s r)    = fastMatchBytesRaw s r := pairMatch_finish match64B_finish s r
private theorem match256B_finish    (s r : List (BitVec 8)) : finishMatch (match256B s r)    = fastMatchBytesRaw s r := pairMatch_finish match128B_finish s r
private theorem match512B_finish    (s r : List (BitVec 8)) : finishMatch (match512B s r)    = fastMatchBytesRaw s r := pairMatch_finish match256B_finish s r
private theorem match1024B_finish   (s r : List (BitVec 8)) : finishMatch (match1024B s r)   = fastMatchBytesRaw s r := pairMatch_finish match512B_finish s r
private theorem match2048B_finish   (s r : List (BitVec 8)) : finishMatch (match2048B s r)   = fastMatchBytesRaw s r := pairMatch_finish match1024B_finish s r
private theorem match4096B_finish   (s r : List (BitVec 8)) : finishMatch (match4096B s r)   = fastMatchBytesRaw s r := pairMatch_finish match2048B_finish s r
private theorem match8192B_finish   (s r : List (BitVec 8)) : finishMatch (match8192B s r)   = fastMatchBytesRaw s r := pairMatch_finish match4096B_finish s r
private theorem match16384B_finish  (s r : List (BitVec 8)) : finishMatch (match16384B s r)  = fastMatchBytesRaw s r := pairMatch_finish match8192B_finish s r
private theorem match32768B_finish  (s r : List (BitVec 8)) : finishMatch (match32768B s r)  = fastMatchBytesRaw s r := pairMatch_finish match16384B_finish s r
private theorem match65536B_finish  (s r : List (BitVec 8)) : finishMatch (match65536B s r)  = fastMatchBytesRaw s r := pairMatch_finish match32768B_finish s r
private theorem match131072B_finish (s r : List (BitVec 8)) : finishMatch (match131072B s r) = fastMatchBytesRaw s r := pairMatch_finish match65536B_finish s r
private theorem match262144B_finish (s r : List (BitVec 8)) : finishMatch (match262144B s r) = fastMatchBytesRaw s r := pairMatch_finish match131072B_finish s r

private theorem iterMatch_finish
    {step : List (BitVec 8) → List (BitVec 8) → MatchStepRes}
    (hstep : ∀ s r, finishMatch (step s r) = fastMatchBytesRaw s r) :
    ∀ (n : Nat) (s r : List (BitVec 8)),
      finishMatch (iterMatch step n s r) = fastMatchBytesRaw s r
  | 0, _, _ => rfl
  | n + 1, s, r => by
    change finishMatch (@MatchStepRes.rec (fun _ => MatchStepRes)
      MatchStepRes.fail (fun rem => MatchStepRes.done rem)
      (fun s' r' => iterMatch step n s' r') (step s r)) = fastMatchBytesRaw s r
    have h1 := hstep s r
    cases hs : step s r with
    | fail => simpa [hs, finishMatch] using h1
    | done rem => simpa [hs, finishMatch] using h1
    | more s' r' =>
      rw [hs] at h1
      exact (iterMatch_finish hstep n s' r').trans h1

private theorem fastMatchBytes_eq_raw (slice rem : List (BitVec 8)) :
    fastMatchBytes slice rem = fastMatchBytesRaw slice rem := by
  unfold fastMatchBytes
  have h0 := match64B_finish slice rem
  cases hm0 : match64B slice rem with
  | fail => simpa [hm0, finishMatch] using h0
  | done r0 => simpa [hm0, finishMatch] using h0
  | more s1 r1 =>
    simp only [hm0, finishMatch] at h0 ⊢
    rw [← h0]
    have h1 := match4096B_finish s1 r1
    cases hm1 : match4096B s1 r1 with
    | fail => simpa [hm1, finishMatch] using h1
    | done r2 => simpa [hm1, finishMatch] using h1
    | more s2 r2 =>
      simp only [hm1, finishMatch] at h1 ⊢
      rw [← h1]
      have h2 := match65536B_finish s2 r2
      cases hm2 : match65536B s2 r2 with
      | fail => simpa [hm2, finishMatch] using h2
      | done r3 => simpa [hm2, finishMatch] using h2
      | more s3 r3 =>
        simp only [hm2, finishMatch] at h2 ⊢
        rw [← h2]
        have h3 := iterMatch_finish match262144B_finish 256 s3 r3
        cases hm3 : iterMatch match262144B 256 s3 r3 with
        | fail => simpa [hm3, finishMatch] using h3
        | done r4 => simpa [hm3, finishMatch] using h3
        | more s4 r4 => simpa [hm3, finishMatch] using h3

theorem fastMatchBytes_sound :
    ∀ (slice : List (BitVec 8)) {rem rem' : List (BitVec 8)},
      fastMatchBytes slice rem = some rem' → rem = slice ++ rem' := by
  intro slice rem rem' h
  rw [fastMatchBytes_eq_raw] at h
  exact fastMatchBytesRaw_sound slice h

theorem fastMatchBytes_of_prefix :
    ∀ (slice rem' : List (BitVec 8)),
      fastMatchBytes slice (slice ++ rem') = some rem' := by
  intro slice rem'
  rw [fastMatchBytes_eq_raw]
  exact fastMatchBytesRaw_of_prefix slice rem'

theorem fastMatchBytes_isSome_eq_beq {slice rem : List (BitVec 8)}
    (hlen : slice.length = rem.length) :
    (fastMatchBytes slice rem).isSome = (slice == rem) := by
  cases hm : fastMatchBytes slice rem with
  | none =>
    symm
    change (slice == rem) = false
    rw [beq_eq_false_iff_ne]
    intro heq
    subst heq
    have h := fastMatchBytes_of_prefix slice []
    rw [List.append_nil] at h
    rw [h] at hm
    cases hm
  | some rem' =>
    have hp := fastMatchBytes_sound slice hm
    have hl : rem.length = slice.length + rem'.length := by rw [hp, List.length_append]
    have hr0 : rem'.length = 0 := by omega
    have hnil : rem' = [] := List.eq_nil_of_length_eq_zero hr0
    subst hnil
    rw [List.append_nil] at hp
    subst hp
    simp

/-- Continuation-passing single-pass cursor scan over `SliceTree` compiled directly to
    `SliceTree.rec` + `Bool.rec` + `Option.rec` (`0` intermediate `Option (Nat × List _)` heap
    allocations, `O(log N)` balanced recursion depth). -/
@[expose] def scanSliceTreeCPS :
    SliceTree → Nat → List (BitVec 8) → (Nat → List (BitVec 8) → Bool) → Bool :=
  @SliceTree.rec (fun _ => Nat → List (BitVec 8) → (Nat → List (BitVec 8) → Bool) → Bool)
    (fun pos rem k => k pos rem)
    (fun off len slice pos rem k =>
      @Bool.rec (fun _ => Bool) false
        (withNat (off - pos) fun gap =>
          @Option.rec (List (BitVec 8)) (fun _ => Bool) false
            (fun rem1 =>
              @Bool.rec (fun _ => Bool) false
                (@Option.rec (List (BitVec 8)) (fun _ => Bool) false
                  (fun rem2 => withNat (off + len) fun endPos => k endPos rem2)
                  (fastMatchBytes slice rem1))
                (Nat.beq (fastLenBytes slice) len))
            (skipBytes gap rem))
        (Nat.ble pos off))
    (fun _ _ ihl ihr pos rem k =>
      ihl pos rem (fun pos1 rem1 => ihr pos1 rem1 k))

/-- Single-pass `O(|PT_LOAD|)` boolean checker for a monotonic `SliceTree`. -/
@[expose] def checkSliceTree (bytes : List (BitVec 8)) (t : SliceTree) : Bool :=
  scanSliceTreeCPS t 0 bytes (fun _ _ => true)

/-- Tree-structured conjunction of `(slice.length = len ∧ slice = (bytes.drop off).take len)`
    allowing `O(depth)` `And.left` / `And.right` projections with zero unfolding of `bytes` or
    `slice`. -/
@[expose] def AllSlicesMatch (bytes : List (BitVec 8)) : SliceTree → Prop
  | .empty => True
  | .leaf off len slice => slice.length = len ∧ slice = (bytes.drop off).take len
  | .node l r => AllSlicesMatch bytes l ∧ AllSlicesMatch bytes r

private theorem scanSliceTreeCPS_sound {bytes : List (BitVec 8)} :
    ∀ (t : SliceTree) {pos : Nat} {k : Nat → List (BitVec 8) → Bool},
      pos ≤ bytes.length →
      scanSliceTreeCPS t pos (bytes.drop pos) k = true →
      ∃ endPos : Nat, endPos ≤ bytes.length ∧
        AllSlicesMatch bytes t ∧
        k endPos (bytes.drop endPos) = true
  | .empty, pos, _, hpos, hscan => ⟨pos, hpos, trivial, hscan⟩
  | .leaf off len slice, pos, k, hpos, hscan => by
    change @Bool.rec (fun _ => Bool) false _ (Nat.ble pos off) = true at hscan
    cases hble : Nat.ble pos off
    · rw [hble] at hscan; cases hscan
    · rw [hble] at hscan
      dsimp only [withNat_eq] at hscan
      have hle : pos ≤ off := Nat.le_of_ble_eq_true hble
      cases hskip : skipBytes (off - pos) (bytes.drop pos) with
      | none => rw [hskip] at hscan; cases hscan
      | some rem1 =>
        rw [hskip] at hscan
        dsimp only at hscan
        rcases skipBytes_sound (off - pos) hskip with ⟨pfx, hpfx_len, hpfx_eq⟩
        have hrem1_eq : rem1 = bytes.drop off := by
          have hd : (bytes.drop pos).drop (off - pos) = rem1 := by
            rw [hpfx_eq, ← hpfx_len, List.drop_left]
          rw [← hd, List.drop_drop, show pos + (off - pos) = off by omega]
        cases hlen_b : Nat.beq (fastLenBytes slice) len
        · rw [hlen_b] at hscan; cases hscan
        · rw [hlen_b] at hscan
          dsimp only at hscan
          have hslen : slice.length = len := by
            rw [← fastLenBytes_eq_length]
            exact Nat.eq_of_beq_eq_true hlen_b
          cases hmatch : fastMatchBytes slice rem1 with
          | none => rw [hmatch] at hscan; cases hscan
          | some rm =>
            rw [hmatch] at hscan
            dsimp only [withNat_eq] at hscan
            have hslice_eq := fastMatchBytes_sound slice hmatch
            have hep_bnd : off + len ≤ bytes.length := by
              have h1 : pfx.length + rem1.length = (bytes.drop pos).length := by
                rw [← List.length_append, ← hpfx_eq]
              have h2 : (bytes.drop pos).length = bytes.length - pos := List.length_drop
              have h3 : slice.length + rm.length = rem1.length := by
                rw [← List.length_append, ← hslice_eq]
              omega
            have hrm_eq : rm = bytes.drop (off + len) := by
              have hd : rem1.drop slice.length = rm := by rw [hslice_eq, List.drop_left]
              rw [← hd, hrem1_eq, List.drop_drop, hslen]
            have htake : slice = (bytes.drop off).take len := by
              rw [← hrem1_eq, hslice_eq, ← hslen, List.take_left]
            rw [hrm_eq] at hscan
            exact ⟨off + len, hep_bnd, ⟨hslen, htake⟩, hscan⟩
  | .node l r, _, _, hpos, hscan => by
    change scanSliceTreeCPS l _ _ _ = true at hscan
    rcases scanSliceTreeCPS_sound l hpos hscan with ⟨pos1, hpos1, hml, hr⟩
    rcases scanSliceTreeCPS_sound r hpos1 hr with ⟨endPos, hend, hmr, hk⟩
    exact ⟨endPos, hend, ⟨hml, hmr⟩, hk⟩

/-- Soundness of `checkSliceTree`: a single kernel-evaluated `Eq.refl true` proof yields
    `AllSlicesMatch bytes t` across every leaf in `t`. -/
theorem checkSliceTree_sound {bytes : List (BitVec 8)} {t : SliceTree}
    (h : checkSliceTree bytes t = true) :
    AllSlicesMatch bytes t := by
  unfold checkSliceTree at h
  rcases scanSliceTreeCPS_sound t (Nat.zero_le _) (by simpa using h) with ⟨_, _, hm, _⟩
  exact hm

end Carbon.Process

/-! ## 5. `AtomId`-Indexed Lookup (`findById`, `forall_of_findById`, `AtomIdTree`) -/

namespace Carbon.ObjLink

open Carbon.Process (withNat withNat_eq withList withList_eq
  fastLen fastLen_eq_length fastLenBytes fastLenBytes_eq_length
  fastDrop fastDrop_eq_drop fastDropBytes fastDropBytes_eq_drop
  d64B d64B_eq drop4B drop4B_eq_drop drop8B drop8B_eq_drop
  fastMatchBytes fastMatchBytes_sound fastMatchBytes_of_prefix fastMatchBytes_isSome_eq_beq)

/-- Look up the first element of `sup` sharing `idOf x` (`O(|sup|)` `AtomId` comparisons, zero
    `.bytes` unfolding). -/
@[expose] def findById {α : Type} (idOf : α → AtomId) (sup : List α) (x : α) : Option α :=
  sup.find? (fun y => idOf y == idOf x)

/-- Discharge `∀ x ∈ sub, P x` from `∀ x ∈ sup, P x` by checking `sub.map some = sub.map (findById idOf sup)`
    (which reduces to constant-name `rfl` without unfolding `CodeAtom.bytes` or `ObjDataAtom.bytes`). -/
theorem forall_of_findById {α : Type} {P : α → Prop}
    (idOf : α → AtomId) {sub sup : List α} (hsup : ∀ x ∈ sup, P x)
    (heq : sub.map some = sub.map (findById idOf sup)) :
    ∀ x ∈ sub, P x := by
  induction sub with
  | nil => intro _ h; nomatch h
  | cons a as ih =>
    simp only [List.map_cons, List.cons.injEq] at heq
    intro x hx
    cases hx with
    | head => exact hsup a (List.mem_of_find?_eq_some heq.1.symm)
    | tail _ h => exact ih heq.2 x h

/-- Single-element membership witness via `findById` (`some x = findById idOf sup x` closes by `rfl`). -/
theorem mem_of_findById {α : Type} (idOf : α → AtomId) {x : α} {sup : List α}
    (heq : some x = findById idOf sup x) :
    x ∈ sup :=
  List.mem_of_find?_eq_some heq.symm

/-- Kernel-exposed `Nat` comparison using `Nat.beq` / `Nat.ble` primitives (avoids opaque `Ord`
    instances under Lean's `module` system). -/
@[expose] def fastNatCmp (a b : Nat) : Ordering :=
  bif Nat.beq a b then .eq else bif Nat.ble a b then .lt else .gt

/-- Kernel-exposed `(idx, unit.utf8ByteSize)` key comparison on `AtomId`. -/
@[expose] def AtomId.keyCmp (aIdx aLen bIdx bLen : Nat) : Ordering :=
  match fastNatCmp aIdx bIdx with
  | .eq => fastNatCmp aLen bLen
  | ord => ord

/-- Binary search tree keyed by `(id.idx, id.unit.utf8ByteSize)` with an association bucket for
    same-length unit names, enabling `O(log N)` kernel-reducible `rfl` lookup under `module`
    without unfolding `Ord String` or atom byte payloads. -/
inductive AtomIdTree (α : Type) where
  | empty
  | node (idx ulen : Nat) (bucket : List (String × α)) (left right : AtomIdTree α)
  deriving Repr, Inhabited

@[expose] def bucketFind? {α : Type} (u : String) : List (String × α) → Option α
  | [] => none
  | (k, v) :: rest => bif k == u then some v else bucketFind? u rest

@[expose] def bucketInsert {α : Type} (u : String) (v : α) :
    List (String × α) → List (String × α)
  | [] => [(u, v)]
  | (k, hv) :: rest => bif k == u then (k, hv) :: rest else (k, hv) :: bucketInsert u v rest

@[expose] def BucketAll {α : Type} (P : α → Prop) : List (String × α) → Prop
  | [] => True
  | (_, v) :: rest => P v ∧ BucketAll P rest

private theorem bucketFind?_sound {α : Type} {P : α → Prop} {u : String} :
    ∀ {b : List (String × α)} {x : α}, BucketAll P b → bucketFind? u b = some x → P x
  | [], _, _, h => by cases h
  | (k, v) :: rest, x, ⟨hp, hrest⟩, h => by
    simp only [bucketFind?] at h
    cases hk : (k == u) <;> simp only [hk, Bool.cond_true, Bool.cond_false] at h
    · exact bucketFind?_sound hrest h
    · cases h; exact hp

private theorem bucketAll_insert {α : Type} {P : α → Prop} {u : String} {v : α} (hv : P v) :
    ∀ {b : List (String × α)}, BucketAll P b → BucketAll P (bucketInsert u v b)
  | [], _ => ⟨hv, trivial⟩
  | (k, w) :: rest, ⟨hw, hrest⟩ => by
    simp only [bucketInsert]
    cases (k == u) <;> exact ⟨hw, by first | exact hrest | exact bucketAll_insert hv hrest⟩

/-- Look up `q` in `t` in `O(depth(t))` kernel-reducible `Nat` + `String.beq` steps. -/
@[expose] def AtomIdTree.find? {α : Type} : AtomIdTree α → AtomId → Option α
  | .empty, _ => none
  | .node idx ulen b l r, q =>
    match AtomId.keyCmp q.idx q.unit.utf8ByteSize idx ulen with
    | .lt => l.find? q
    | .eq => bucketFind? q.unit b
    | .gt => r.find? q

/-- Insert `(k, v)` into `t` (`O(depth(t))`; first occurrence wins, matching `List.find?`). -/
@[expose] def AtomIdTree.insert {α : Type} (k : AtomId) (v : α) : AtomIdTree α → AtomIdTree α
  | .empty => .node k.idx k.unit.utf8ByteSize [(k.unit, v)] .empty .empty
  | .node idx ulen b l r =>
    match AtomId.keyCmp k.idx k.unit.utf8ByteSize idx ulen with
    | .lt => .node idx ulen b (l.insert k v) r
    | .eq => .node idx ulen (bucketInsert k.unit v b) l r
    | .gt => .node idx ulen b l (r.insert k v)

/-- Build an `AtomIdTree` from `xs` keyed by `idOf`. -/
@[expose] def AtomIdTree.ofList {α : Type} (idOf : α → AtomId) (xs : List α) : AtomIdTree α :=
  xs.foldl (fun t x => t.insert (idOf x) x) .empty

/-- Predicate holding at every value stored in `t`. -/
@[expose] def AtomIdTree.All {α : Type} (P : α → Prop) : AtomIdTree α → Prop
  | .empty => True
  | .node _ _ b l r => BucketAll P b ∧ l.All P ∧ r.All P

theorem AtomIdTree.find?_sound {α : Type} {P : α → Prop} :
    ∀ {t : AtomIdTree α} {q : AtomId} {x : α},
      t.All P → t.find? q = some x → P x
  | .empty, _, _, _, h => by cases h
  | .node idx ulen b l r, q, x, ⟨hb, hl, hr⟩, h => by
    simp only [AtomIdTree.find?] at h
    cases hcmp : AtomId.keyCmp q.idx q.unit.utf8ByteSize idx ulen <;> simp only [hcmp] at h
    · exact AtomIdTree.find?_sound hl h
    · exact bucketFind?_sound hb h
    · exact AtomIdTree.find?_sound hr h

private theorem AtomIdTree.all_insert {α : Type} {P : α → Prop} {k : AtomId} {v : α}
    (hv : P v) :
    ∀ {t : AtomIdTree α}, t.All P → (t.insert k v).All P
  | .empty, _ => ⟨⟨hv, trivial⟩, trivial, trivial⟩
  | .node idx ulen b l r, ⟨hb, hl, hr⟩ => by
    simp only [AtomIdTree.insert]
    cases AtomId.keyCmp k.idx k.unit.utf8ByteSize idx ulen with
    | lt => exact ⟨hb, AtomIdTree.all_insert hv hl, hr⟩
    | eq => exact ⟨bucketAll_insert hv hb, hl, hr⟩
    | gt => exact ⟨hb, hl, AtomIdTree.all_insert hv hr⟩

private theorem AtomIdTree.all_foldl_insert {α : Type} {P : α → Prop} (idOf : α → AtomId) :
    ∀ (xs : List α) {t : AtomIdTree α},
      t.All P → (∀ x ∈ xs, P x) →
      (xs.foldl (fun acc x => acc.insert (idOf x) x) t).All P
  | [], _, ht, _ => ht
  | x :: xs, _, ht, hxs =>
    AtomIdTree.all_foldl_insert idOf xs
      (AtomIdTree.all_insert (hxs x List.mem_cons_self) ht)
      (fun y hy => hxs y (List.mem_cons_of_mem _ hy))

theorem AtomIdTree.all_of_forall_mem {α : Type} {P : α → Prop} (idOf : α → AtomId)
    {sup : List α} (hsup : ∀ x ∈ sup, P x) :
    (AtomIdTree.ofList idOf sup).All P :=
  AtomIdTree.all_foldl_insert idOf sup trivial hsup

/-- `O((|sup| + |sub|) log |sup|)` variant of `forall_of_findById` backed by `AtomIdTree`. -/
theorem forall_of_atomIdTree {α : Type} {P : α → Prop}
    (idOf : α → AtomId) {sub : List α} {t : AtomIdTree α}
    (ht : t.All P)
    (heq : sub.map some = sub.map (fun x => t.find? (idOf x))) :
    ∀ x ∈ sub, P x := by
  induction sub with
  | nil => intro _ h; nomatch h
  | cons a as ih =>
    simp only [List.map_cons, List.cons.injEq] at heq
    intro x hx
    cases hx with
    | head => exact AtomIdTree.find?_sound ht heq.1.symm
    | tail _ h => exact ih heq.2 x h

/-! ## 6. WHNF-Guarded `O(|atom|)` Streaming `ObjLink` Slice Checkers -/

/-- Extract the leading 4 bytes of `xs` as a little-endian 32-bit word via direct `List.rec`
    (`0` `_sparseCasesOn_1` constants). -/
@[expose] def headWord4 (xs : List (BitVec 8)) : BitVec 32 :=
  @List.rec (BitVec 8) (fun _ => BitVec 32) (0#8 ++ 0#8 ++ 0#8 ++ 0#8) (fun b0 r1 _ =>
  @List.rec (BitVec 8) (fun _ => BitVec 32) (0#8 ++ 0#8 ++ 0#8 ++ b0) (fun b1 r2 _ =>
  @List.rec (BitVec 8) (fun _ => BitVec 32) (0#8 ++ 0#8 ++ b1 ++ b0) (fun b2 r3 _ =>
  @List.rec (BitVec 8) (fun _ => BitVec 32) (0#8 ++ b2 ++ b1 ++ b0) (fun b3 _ _ =>
    b3 ++ b2 ++ b1 ++ b0)
  r3) r2) r1) xs

/-- Drop up to 1 element via `List.rec` (`drop1 xs = xs.tail`). -/
@[expose] def drop1 {α : Type} (xs : List α) : List α :=
  @List.rec α (fun _ => List α) [] (fun _ t _ => t) xs

/-- Monomorphic `BitVec 8` 1-byte drop (`drop1B xs = xs.tail`). -/
@[expose] def drop1B : List (BitVec 8) → List (BitVec 8) :=
  @List.rec (BitVec 8) (fun _ => List (BitVec 8)) [] (fun _ t _ => t)

/-- Drop up to 4 elements via `List.rec` (`drop4 xs = xs.drop 4`, `0` `_sparseCasesOn_1`). -/
@[expose] def drop4 {α : Type} (xs : List α) : List α :=
  @List.rec α (fun _ => List α) [] (fun _ r1 _ =>
  @List.rec α (fun _ => List α) [] (fun _ r2 _ =>
  @List.rec α (fun _ => List α) [] (fun _ r3 _ =>
  @List.rec α (fun _ => List α) [] (fun _ r4 _ => r4)
  r3) r2) r1) xs

/-- Drop up to 8 elements (`drop8 xs = xs.drop 8`). -/
@[expose] def drop8 {α : Type} (xs : List α) : List α := drop4 (drop4 xs)

private theorem drop1_eq_tail {α : Type} (xs : List α) : drop1 xs = xs.tail := by
  cases xs <;> rfl

private theorem drop1B_eq_tail (xs : List (BitVec 8)) : drop1B xs = xs.tail := by
  cases xs <;> rfl

private theorem drop4_eq_drop {α : Type} (xs : List α) : drop4 xs = xs.drop 4 := by
  rcases xs with _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | ⟨_, _⟩⟩⟩⟩ <;> rfl

private theorem drop8_eq_drop {α : Type} (xs : List α) : drop8 xs = xs.drop 8 := by
  simp [drop8, drop4_eq_drop, List.drop_drop]

private theorem getD_drop_eq_zero (xs : List (BitVec 8)) (off k : Nat) :
    xs.getD (off + k) 0#8 = (xs.drop off).getD k 0#8 := by
  simp [List.getD_eq_getElem?_getD, List.getElem?_drop]

private theorem word32OfBytesLE_eq_drop_zero (xs : List (BitVec 8)) (off : Nat) :
    Arm64.word32OfBytesLE xs off = Arm64.word32OfBytesLE (xs.drop off) 0 := by
  simp only [Arm64.word32OfBytesLE]
  have h0 : xs.getD off 0#8 = (xs.drop off).getD 0 0#8 := by
    simp [List.getD_eq_getElem?_getD, List.getElem?_drop]
  rw [h0, getD_drop_eq_zero xs off 1, getD_drop_eq_zero xs off 2, getD_drop_eq_zero xs off 3]

private theorem headWord4_eq_word32_zero (xs : List (BitVec 8)) :
    headWord4 xs = Arm64.word32OfBytesLE xs 0 := by
  rcases xs with _ | ⟨b0, _ | ⟨b1, _ | ⟨b2, _ | ⟨b3, tail⟩⟩⟩⟩ <;> rfl

private theorem headWord4_drop (xs : List (BitVec 8)) (off : Nat) :
    headWord4 (xs.drop off) = Arm64.word32OfBytesLE xs off := by
  rw [headWord4_eq_word32_zero, ← word32OfBytesLE_eq_drop_zero]

/-- Check whether `relocs` is sorted in non-decreasing byte-offset order (`0` `.match_1`). -/
@[expose] def relocsNonDec : List RelocSite → Bool :=
  @List.rec RelocSite (fun _ => Bool) true
    (fun r1 rest ih =>
      @List.rec RelocSite (fun _ => Bool) true
        (fun r2 _ _ =>
          @Bool.rec (fun _ => Bool) false ih (Nat.ble r1.offset r2.offset))
        rest)

/-- Step result for block-strided non-decreasing relocation-offset verification. -/
inductive RelocsNonDecRes where
  | fail
  | done
  | more (prevOff : Nat) (rest : List RelocSite)

@[expose] def relocsNonDecFromRaw : List RelocSite → Nat → Bool :=
  @List.rec RelocSite (fun _ => Nat → Bool) (fun _ => true)
    (fun r _ ih prevOff =>
      withNat r.offset fun roff =>
      @Bool.rec (fun _ => Bool) false (ih roff) (Nat.ble prevOff roff))

@[expose] def relocsNonDecStep1 (prevOff : Nat) (cur : List RelocSite) : RelocsNonDecRes :=
  @List.rec RelocSite (fun _ => RelocsNonDecRes)
    RelocsNonDecRes.done
    (fun r rest _ =>
      withNat r.offset fun roff =>
      @Bool.rec (fun _ => RelocsNonDecRes)
        RelocsNonDecRes.fail
        (RelocsNonDecRes.more roff rest)
        (Nat.ble prevOff roff))
    cur

@[expose] def pairRelocsNonDec (step : Nat → List RelocSite → RelocsNonDecRes)
    (prevOff : Nat) (cur : List RelocSite) : RelocsNonDecRes :=
  @RelocsNonDecRes.rec (fun _ => RelocsNonDecRes)
    RelocsNonDecRes.fail
    RelocsNonDecRes.done
    (fun prev' rest => step prev' rest)
    (step prevOff cur)

@[expose] def relocsNonDec2     (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDecStep1 p c
@[expose] def relocsNonDec4     (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec2 p c
@[expose] def relocsNonDec8     (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec4 p c
@[expose] def relocsNonDec16    (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec8 p c
@[expose] def relocsNonDec32    (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec16 p c
@[expose] def relocsNonDec64    (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec32 p c
@[expose] def relocsNonDec128   (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec64 p c
@[expose] def relocsNonDec256   (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec128 p c
@[expose] def relocsNonDec512   (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec256 p c
@[expose] def relocsNonDec1024  (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec512 p c
@[expose] def relocsNonDec2048  (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec1024 p c
@[expose] def relocsNonDec4096  (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec2048 p c
@[expose] def relocsNonDec8192  (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec4096 p c
@[expose] def relocsNonDec16384 (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec8192 p c
@[expose] def relocsNonDec32768 (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec16384 p c
@[expose] def relocsNonDec65536 (p : Nat) (c : List RelocSite) : RelocsNonDecRes := pairRelocsNonDec relocsNonDec32768 p c

@[expose] def iterRelocsNonDec (step : Nat → List RelocSite → RelocsNonDecRes) :
    Nat → Nat → List RelocSite → RelocsNonDecRes :=
  @Nat.rec (fun _ => Nat → List RelocSite → RelocsNonDecRes)
    (fun prevOff cur => RelocsNonDecRes.more prevOff cur)
    (fun _ ih prevOff cur =>
      @RelocsNonDecRes.rec (fun _ => RelocsNonDecRes)
        RelocsNonDecRes.fail
        RelocsNonDecRes.done
        (fun prev' rest => ih prev' rest)
        (step prevOff cur))

/-- Bounded-depth block-strided mirror of `relocsNonDec` (`O(log |relocs|)` C++ kernel stack
    depth up to 16M relocations). -/
@[expose] def fastRelocsNonDec (rs : List RelocSite) : Bool :=
  @RelocsNonDecRes.rec (fun _ => Bool) false true
    (fun prev' rest => relocsNonDecFromRaw rest prev')
    (@RelocsNonDecRes.rec (fun _ => RelocsNonDecRes) RelocsNonDecRes.fail RelocsNonDecRes.done
      (fun p1 r1 =>
        @RelocsNonDecRes.rec (fun _ => RelocsNonDecRes) RelocsNonDecRes.fail RelocsNonDecRes.done
          (fun p2 r2 =>
            @RelocsNonDecRes.rec (fun _ => RelocsNonDecRes) RelocsNonDecRes.fail RelocsNonDecRes.done
              (fun p3 r3 => iterRelocsNonDec relocsNonDec65536 256 p3 r3)
              (relocsNonDec4096 p2 r2))
          (relocsNonDec256 p1 r1))
      (relocsNonDec16 0 rs))

private def finishRelocsNonDec (res : RelocsNonDecRes) : Bool :=
  @RelocsNonDecRes.rec (fun _ => Bool) false true
    (fun prevOff rest => relocsNonDecFromRaw rest prevOff) res

private theorem relocsNonDecStep1_finish (prevOff : Nat) (cur : List RelocSite) :
    finishRelocsNonDec (relocsNonDecStep1 prevOff cur) = relocsNonDecFromRaw cur prevOff := by
  cases cur with
  | nil => rfl
  | cons r rest =>
    change finishRelocsNonDec (withNat r.offset fun roff =>
        @Bool.rec (fun _ => RelocsNonDecRes) RelocsNonDecRes.fail (RelocsNonDecRes.more roff rest)
          (Nat.ble prevOff roff)) =
      withNat r.offset (fun roff =>
        @Bool.rec (fun _ => Bool) false (relocsNonDecFromRaw rest roff) (Nat.ble prevOff roff))
    simp only [withNat_eq]
    cases Nat.ble prevOff r.offset <;> rfl

private theorem pairRelocsNonDec_finish {step : Nat → List RelocSite → RelocsNonDecRes}
    (hstep : ∀ p c, finishRelocsNonDec (step p c) = relocsNonDecFromRaw c p)
    (p : Nat) (c : List RelocSite) :
    finishRelocsNonDec (pairRelocsNonDec step p c) = relocsNonDecFromRaw c p := by
  unfold pairRelocsNonDec
  have h1 := hstep p c
  cases hs : step p c with
  | fail => simpa [hs, finishRelocsNonDec] using h1
  | done => simpa [hs, finishRelocsNonDec] using h1
  | more p' r' =>
    rw [hs] at h1
    exact (hstep p' r').trans h1

private theorem relocsNonDec2_finish     (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec2 p c)     = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDecStep1_finish p c
private theorem relocsNonDec4_finish     (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec4 p c)     = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec2_finish p c
private theorem relocsNonDec8_finish     (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec8 p c)     = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec4_finish p c
private theorem relocsNonDec16_finish    (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec16 p c)    = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec8_finish p c
private theorem relocsNonDec32_finish    (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec32 p c)    = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec16_finish p c
private theorem relocsNonDec64_finish    (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec64 p c)    = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec32_finish p c
private theorem relocsNonDec128_finish   (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec128 p c)   = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec64_finish p c
private theorem relocsNonDec256_finish   (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec256 p c)   = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec128_finish p c
private theorem relocsNonDec512_finish   (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec512 p c)   = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec256_finish p c
private theorem relocsNonDec1024_finish  (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec1024 p c)  = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec512_finish p c
private theorem relocsNonDec2048_finish  (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec2048 p c)  = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec1024_finish p c
private theorem relocsNonDec4096_finish  (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec4096 p c)  = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec2048_finish p c
private theorem relocsNonDec8192_finish  (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec8192 p c)  = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec4096_finish p c
private theorem relocsNonDec16384_finish (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec16384 p c) = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec8192_finish p c
private theorem relocsNonDec32768_finish (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec32768 p c) = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec16384_finish p c
private theorem relocsNonDec65536_finish (p : Nat) (c : List RelocSite) : finishRelocsNonDec (relocsNonDec65536 p c) = relocsNonDecFromRaw c p := pairRelocsNonDec_finish relocsNonDec32768_finish p c

private theorem iterRelocsNonDec_finish {step : Nat → List RelocSite → RelocsNonDecRes}
    (hstep : ∀ p c, finishRelocsNonDec (step p c) = relocsNonDecFromRaw c p) :
    ∀ (n p : Nat) (c : List RelocSite),
      finishRelocsNonDec (iterRelocsNonDec step n p c) = relocsNonDecFromRaw c p
  | 0, _, _ => rfl
  | n + 1, p, c => by
    change finishRelocsNonDec (@RelocsNonDecRes.rec (fun _ => RelocsNonDecRes)
      RelocsNonDecRes.fail RelocsNonDecRes.done
      (fun p' r' => iterRelocsNonDec step n p' r') (step p c)) = relocsNonDecFromRaw c p
    have h1 := hstep p c
    cases hs : step p c with
    | fail => simpa [hs, finishRelocsNonDec] using h1
    | done => simpa [hs, finishRelocsNonDec] using h1
    | more p' r' =>
      rw [hs] at h1
      exact (iterRelocsNonDec_finish hstep n p' r').trans h1

private theorem relocsNonDecFromRaw_eq_relocsNonDec :
    ∀ (r : RelocSite) (rs : List RelocSite),
      relocsNonDecFromRaw rs r.offset = relocsNonDec (r :: rs)
  | _, [] => rfl
  | r1, r2 :: rs => by
    change withNat r2.offset (fun roff =>
        @Bool.rec (fun _ => Bool) false (relocsNonDecFromRaw rs roff) (Nat.ble r1.offset roff)) =
      @Bool.rec (fun _ => Bool) false (relocsNonDec (r2 :: rs)) (Nat.ble r1.offset r2.offset)
    rw [withNat_eq, relocsNonDecFromRaw_eq_relocsNonDec r2 rs]

private theorem relocsNonDecFromRaw_zero_eq (rs : List RelocSite) :
    relocsNonDecFromRaw rs 0 = relocsNonDec rs := by
  cases rs with
  | nil => rfl
  | cons r rest =>
    change withNat r.offset (fun roff =>
        @Bool.rec (fun _ => Bool) false (relocsNonDecFromRaw rest roff) (Nat.ble 0 roff)) =
      relocsNonDec (r :: rest)
    rw [withNat_eq, Nat.ble_eq_true_of_le (Nat.zero_le _)]
    exact relocsNonDecFromRaw_eq_relocsNonDec r rest

private theorem fastRelocsNonDec_eq (rs : List RelocSite) :
    fastRelocsNonDec rs = relocsNonDec rs := by
  rw [← relocsNonDecFromRaw_zero_eq]
  change finishRelocsNonDec _ = _
  have h1 := relocsNonDec16_finish 0 rs
  cases hs1 : relocsNonDec16 0 rs with
  | fail => simpa [hs1, finishRelocsNonDec] using h1
  | done => simpa [hs1, finishRelocsNonDec] using h1
  | more p1 r1 =>
    rw [hs1] at h1
    dsimp only
    have h2 := relocsNonDec256_finish p1 r1
    cases hs2 : relocsNonDec256 p1 r1 with
    | fail => simpa [hs2, finishRelocsNonDec] using h2.trans h1
    | done => simpa [hs2, finishRelocsNonDec] using h2.trans h1
    | more p2 r2 =>
      rw [hs2] at h2
      dsimp only
      have h3 := relocsNonDec4096_finish p2 r2
      cases hs3 : relocsNonDec4096 p2 r2 with
      | fail => simpa [hs3, finishRelocsNonDec] using h3.trans (h2.trans h1)
      | done => simpa [hs3, finishRelocsNonDec] using h3.trans (h2.trans h1)
      | more p3 r3 =>
        rw [hs3] at h3
        dsimp only
        exact (iterRelocsNonDec_finish relocsNonDec65536_finish 256 p3 r3).trans
          (h3.trans (h2.trans h1))

/-- Drop leading relocations with `r.offset < minOff` (`0` `.match_1`). -/
@[expose] def dropRelocsBefore (minOff : Nat) : List RelocSite → List RelocSite :=
  @List.rec RelocSite (fun _ => List RelocSite) []
    (fun r rs ih =>
      @Bool.rec (fun _ => List RelocSite) (r :: rs) ih (Nat.blt r.offset minOff))

/-- `O(1)` head relocation lookup at `off` on a `dropRelocsBefore off`-trimmed list. -/
@[expose] def headRelocAt (off : Nat) : List RelocSite → Option RelocSite :=
  @List.rec RelocSite (fun _ => Option RelocSite) none
    (fun r _ _ =>
      @Bool.rec (fun _ => Option RelocSite) none (some r) (Nat.beq r.offset off))

private theorem relocsNonDec_tail :
    ∀ {r : RelocSite} {rs : List RelocSite}, relocsNonDec (r :: rs) = true → relocsNonDec rs = true
  | _, [], _ => rfl
  | r1, r2 :: _, h => by
    change @Bool.rec (fun _ => Bool) false (relocsNonDec (r2 :: _))
        (Nat.ble r1.offset r2.offset) = true at h
    cases hle : Nat.ble r1.offset r2.offset
    · rw [hle] at h; cases h
    · rw [hle] at h; exact h

private theorem relocSiteAt_eq_none_of_lt_head :
    ∀ {r : RelocSite} {rs : List RelocSite} {off : Nat},
      relocsNonDec (r :: rs) = true → off < r.offset → relocSiteAt (r :: rs) off = none
  | r, [], off, _, hlt => by
    simp only [relocSiteAt, List.find?_cons, List.find?_nil]
    have hne : (r.offset == off) = false := beq_eq_false_iff_ne.mpr (by omega)
    rw [hne]
  | r1, r2 :: rs, off, hnd, hlt => by
    change @Bool.rec (fun _ => Bool) false (relocsNonDec (r2 :: rs))
        (Nat.ble r1.offset r2.offset) = true at hnd
    cases hle : Nat.ble r1.offset r2.offset
    · rw [hle] at hnd; cases hnd
    · rw [hle] at hnd
      have h12 : r1.offset ≤ r2.offset := Nat.le_of_ble_eq_true hle
      have hne : (r1.offset == off) = false := beq_eq_false_iff_ne.mpr (by omega)
      simp only [relocSiteAt, List.find?_cons, hne]
      exact relocSiteAt_eq_none_of_lt_head hnd (by omega)

private theorem nat_lt_of_blt_eq_true {a b : Nat} (h : Nat.blt a b = true) : a < b :=
  Nat.le_of_ble_eq_true h

private theorem nat_blt_eq_true_of_lt {a b : Nat} (h : a < b) : Nat.blt a b = true :=
  Nat.ble_eq_true_of_le h

private theorem relocSiteAt_dropRelocsBefore {minOff q : Nat} (hq : minOff ≤ q) :
    ∀ (rs : List RelocSite), relocSiteAt (dropRelocsBefore minOff rs) q = relocSiteAt rs q
  | [] => rfl
  | r :: rs => by
    change relocSiteAt (@Bool.rec (fun _ => List RelocSite) (r :: rs)
        (dropRelocsBefore minOff rs) (Nat.blt r.offset minOff)) q = relocSiteAt (r :: rs) q
    cases hlt : Nat.blt r.offset minOff
    · rfl
    · have hrlt : r.offset < minOff := nat_lt_of_blt_eq_true hlt
      have hne : (r.offset == q) = false := beq_eq_false_iff_ne.mpr (by omega)
      simp only [relocSiteAt, List.find?_cons, hne]
      exact relocSiteAt_dropRelocsBefore hq rs

private theorem dropRelocsBefore_idem_le {a b : Nat} (hab : a ≤ b) :
    ∀ (rs : List RelocSite),
      dropRelocsBefore b (dropRelocsBefore a rs) = dropRelocsBefore b rs
  | [] => rfl
  | r :: rs => by
    change dropRelocsBefore b (@Bool.rec (fun _ => List RelocSite) (r :: rs)
        (dropRelocsBefore a rs) (Nat.blt r.offset a)) = _
    cases ha : Nat.blt r.offset a
    · rfl
    · have hra : r.offset < a := nat_lt_of_blt_eq_true ha
      have hb : Nat.blt r.offset b = true := nat_blt_eq_true_of_lt (by omega)
      rw [dropRelocsBefore_idem_le hab rs]
      change _ = @Bool.rec (fun _ => List RelocSite) (r :: rs)
        (dropRelocsBefore b rs) (Nat.blt r.offset b)
      rw [hb]

private theorem relocsNonDec_dropRelocsBefore (minOff : Nat) :
    ∀ {rs : List RelocSite}, relocsNonDec rs = true → relocsNonDec (dropRelocsBefore minOff rs) = true
  | [], _ => rfl
  | r :: rs, h => by
    change relocsNonDec (@Bool.rec (fun _ => List RelocSite) (r :: rs)
        (dropRelocsBefore minOff rs) (Nat.blt r.offset minOff)) = true
    cases Nat.blt r.offset minOff
    · exact h
    · exact relocsNonDec_dropRelocsBefore minOff (relocsNonDec_tail h)

private theorem head_ge_of_dropRelocsBefore {minOff : Nat} :
    ∀ {rs : List RelocSite} {r : RelocSite} {rest : List RelocSite},
      dropRelocsBefore minOff rs = r :: rest → minOff ≤ r.offset
  | [], _, _, h => by cases h
  | r0 :: rs0, r, rest, h => by
    change @Bool.rec (fun _ => List RelocSite) (r0 :: rs0)
        (dropRelocsBefore minOff rs0) (Nat.blt r0.offset minOff) = r :: rest at h
    cases hlt : Nat.blt r0.offset minOff
    · rw [hlt] at h
      injection h with hr _
      subst hr
      exact Nat.not_lt.mp (fun hc => by
        rw [nat_blt_eq_true_of_lt hc] at hlt; cases hlt)
    · rw [hlt] at h
      exact head_ge_of_dropRelocsBefore h

private theorem headRelocAt_dropRelocsBefore_eq {off : Nat} {rs : List RelocSite}
    (hnd : relocsNonDec rs = true) :
    headRelocAt off (dropRelocsBefore off rs) = relocSiteAt rs off := by
  rw [← relocSiteAt_dropRelocsBefore (Nat.le_refl off) rs]
  have hnd' := relocsNonDec_dropRelocsBefore off hnd
  cases hd : dropRelocsBefore off rs with
  | nil => rfl
  | cons r rest =>
    rw [hd] at hnd'
    have hge := head_ge_of_dropRelocsBefore hd
    change @Bool.rec (fun _ => Option RelocSite) none (some r) (Nat.beq r.offset off) =
      relocSiteAt (r :: rest) off
    cases hbeq : Nat.beq r.offset off
    · have hne : r.offset ≠ off := fun heq => by subst heq; rw [Nat.beq_refl] at hbeq; cases hbeq
      exact (relocSiteAt_eq_none_of_lt_head hnd' (by omega)).symm
    · have heq : r.offset = off := Nat.eq_of_beq_eq_true hbeq
      simp [relocSiteAt, heq]

private theorem bv8_nat_beq_eq (a b : BitVec 8) :
    Nat.beq a.toFin.val b.toFin.val = (a == b) := by
  cases h : Nat.beq a.toFin.val b.toFin.val
  · symm; rw [beq_eq_false_iff_ne]; intro heq; subst heq; rw [Nat.beq_refl] at h; cases h
  · symm; rw [beq_iff_eq]; exact BitVec.eq_of_toFin_eq (Fin.ext (Nat.eq_of_beq_eq_true h))

private theorem bv32_nat_beq_eq (a b : BitVec 32) :
    Nat.beq a.toFin.val b.toFin.val = (a == b) := by
  cases h : Nat.beq a.toFin.val b.toFin.val
  · symm; rw [beq_eq_false_iff_ne]; intro heq; subst heq; rw [Nat.beq_refl] at h; cases h
  · symm; rw [beq_iff_eq]; exact BitVec.eq_of_toFin_eq (Fin.ext (Nat.eq_of_beq_eq_true h))

/-- `O(1)` mirror of `relaxableAdrpAddAt` given pre-looked-up `(r1Opt, r2Opt)` and `(w0, w1)`. -/
@[expose] def fastRelaxableAdrpAddOpt (r1Opt r2Opt : Option RelocSite) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  @Option.rec RelocSite (fun _ => Option (BitVec 32 × RelocSite)) none
    (fun r1 =>
      if r1.kind != .adrpHi21 then none
      else
        @Option.rec RelocSite (fun _ => Option (BitVec 32 × RelocSite)) none
          (fun r2 =>
            let rd := w0 &&& 0x1f#32
            if r2.kind == .addLo12 &&
               r1.target == r2.target &&
               r1.addend == r2.addend &&
               isAdrpWord w0 &&
               isAdrpWord (0x90000000#32 ||| rd) &&
               isAddImm64Word w1 &&
               rd == (w1 &&& 0x1f#32) &&
               rd == ((w1 >>> 5) &&& 0x1f#32) &&
               rd != 0x1f#32 then
              some (rd, r1)
            else
              none)
          r2Opt)
    r1Opt

private theorem fastRelaxableAdrpAddOpt_eq (atom : CodeAtom) (off : Nat)
    {r1Opt r2Opt : Option RelocSite}
    (hr1 : r1Opt = relocSiteAt atom.relocs off)
    (hr2 : r2Opt = relocSiteAt atom.relocs (off + 4)) :
    fastRelaxableAdrpAddOpt r1Opt r2Opt
      (headWord4 (atom.bytes.drop off)) (headWord4 (atom.bytes.drop (off + 4))) =
      relaxableAdrpAddAt atom off := by
  subst hr1; subst hr2
  unfold fastRelaxableAdrpAddOpt relaxableAdrpAddAt
  rw [headWord4_drop, headWord4_drop]
  cases relocSiteAt atom.relocs off with
  | none => rfl
  | some r1 =>
    dsimp only
    by_cases hk : (r1.kind != .adrpHi21) = true
    · simp [hk]
    · simp only [hk, Bool.false_eq_true, ↓reduceIte]
      cases relocSiteAt atom.relocs (off + 4) <;> rfl

/-- `O(1)` mirror of `relaxableGotPairAt` given pre-looked-up `(r1Opt, r2Opt)` and `(w0, w1)`. -/
@[expose] def fastRelaxableGotPairOpt (r1Opt r2Opt : Option RelocSite) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  @Option.rec RelocSite (fun _ => Option (BitVec 32 × RelocSite)) none
    (fun r1 =>
      if r1.kind != .adrGotPage || r1.addend != 0 then none
      else
        @Option.rec RelocSite (fun _ => Option (BitVec 32 × RelocSite)) none
          (fun r2 =>
            let rd := w0 &&& 0x1f#32
            if r2.kind == .ld64GotLo12Nc &&
               r1.target == r2.target &&
               r2.addend == 0 &&
               isAdrpWord w0 &&
               Arm64.Obj.isLdr64UnsignedWord w1 &&
               rd == (w1 &&& 0x1f#32) &&
               rd == ((w1 >>> 5) &&& 0x1f#32) &&
               rd != 0x1f#32 then
              some (rd, r1)
            else
              none)
          r2Opt)
    r1Opt

private theorem fastRelaxableGotPairOpt_eq (atom : CodeAtom) (off : Nat)
    {r1Opt r2Opt : Option RelocSite}
    (hr1 : r1Opt = relocSiteAt atom.relocs off)
    (hr2 : r2Opt = relocSiteAt atom.relocs (off + 4)) :
    fastRelaxableGotPairOpt r1Opt r2Opt
      (headWord4 (atom.bytes.drop off)) (headWord4 (atom.bytes.drop (off + 4))) =
      relaxableGotPairAt atom off := by
  subst hr1; subst hr2
  unfold fastRelaxableGotPairOpt relaxableGotPairAt
  rw [headWord4_drop, headWord4_drop]
  cases relocSiteAt atom.relocs off with
  | none => rfl
  | some r1 =>
    dsimp only
    by_cases hk : (r1.kind != .adrGotPage || r1.addend != 0) = true
    · simp [hk]
    · simp only [hk, Bool.false_eq_true, ↓reduceIte]
      cases relocSiteAt atom.relocs (off + 4) <;> rfl

@[expose] def fastRelaxableAdrpAddAt (relocs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  fastRelaxableAdrpAddOpt (relocSiteAt relocs off) (relocSiteAt relocs (off + 4)) w0 w1

@[expose] def fastRelaxableGotPairAt (relocs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  fastRelaxableGotPairOpt (relocSiteAt relocs off) (relocSiteAt relocs (off + 4)) w0 w1

/-- `O(1)` mirror of `relaxableTlsIePairAt` given pre-looked-up `(r1Opt, r2Opt)` and `(w0, w1)`. -/
@[expose] def fastRelaxableTlsIePairOpt (r1Opt r2Opt : Option RelocSite) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  @Option.rec RelocSite (fun _ => Option (BitVec 32 × RelocSite)) none
    (fun r1 =>
      if r1.kind != .tlsieAdrGottprelPage21 || r1.addend != 0 then none
      else
        @Option.rec RelocSite (fun _ => Option (BitVec 32 × RelocSite)) none
          (fun r2 =>
            let rd := w0 &&& 0x1f#32
            if r2.kind == .tlsieLd64GottprelLo12Nc &&
               r1.target == r2.target &&
               r2.addend == 0 &&
               isAdrpWord w0 &&
               Arm64.Obj.isLdr64UnsignedWord w1 &&
               rd == (w1 &&& 0x1f#32) &&
               rd == ((w1 >>> 5) &&& 0x1f#32) &&
               rd != 0x1f#32 then
              some (rd, r1)
            else
              none)
          r2Opt)
    r1Opt

private theorem fastRelaxableTlsIePairOpt_eq (atom : CodeAtom) (off : Nat)
    {r1Opt r2Opt : Option RelocSite}
    (hr1 : r1Opt = relocSiteAt atom.relocs off)
    (hr2 : r2Opt = relocSiteAt atom.relocs (off + 4)) :
    fastRelaxableTlsIePairOpt r1Opt r2Opt
      (headWord4 (atom.bytes.drop off)) (headWord4 (atom.bytes.drop (off + 4))) =
      relaxableTlsIePairAt atom off := by
  subst hr1; subst hr2
  unfold fastRelaxableTlsIePairOpt relaxableTlsIePairAt
  rw [headWord4_drop, headWord4_drop]
  cases relocSiteAt atom.relocs off with
  | none => rfl
  | some r1 =>
    dsimp only
    by_cases hk : (r1.kind != .tlsieAdrGottprelPage21 || r1.addend != 0) = true
    · simp [hk]
    · simp only [hk, Bool.false_eq_true, ↓reduceIte]
      cases relocSiteAt atom.relocs (off + 4) <;> rfl

@[expose] def fastRelaxableTlsIePairAt (relocs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  fastRelaxableTlsIePairOpt (relocSiteAt relocs off) (relocSiteAt relocs (off + 4)) w0 w1

private theorem word32_zero_beq_eq_take4_beq {cs es : List (BitVec 8)}
    (hcs : 4 ≤ cs.length) (hes : 4 ≤ es.length) :
    (Arm64.word32OfBytesLE es 0 == Arm64.word32OfBytesLE cs 0) =
      (es.take 4 == cs.take 4) := by
  have h1 : Arm64.leBytes32 (Arm64.word32OfBytesLE cs 0) = cs.take 4 := by
    simpa using Carbon.Pure.leBytes32_word32OfBytesLE (xs := cs) (off := 0) hcs
  have h2 : Arm64.leBytes32 (Arm64.word32OfBytesLE es 0) = es.take 4 := by
    simpa using Carbon.Pure.leBytes32_word32OfBytesLE (xs := es) (off := 0) hes
  cases hw : (Arm64.word32OfBytesLE es 0 == Arm64.word32OfBytesLE cs 0)
  · symm; rw [beq_eq_false_iff_ne]; intro ht
    have hweq : Arm64.word32OfBytesLE es 0 = Arm64.word32OfBytesLE cs 0 := by
      have h := congrArg (fun bs => Arm64.word32OfBytesLE bs 0) ht
      rw [← h2, ← h1, Carbon.Pure.word32OfBytesLE_leBytes32,
          Carbon.Pure.word32OfBytesLE_leBytes32] at h
      exact h
    rw [beq_eq_false_iff_ne] at hw; exact hw hweq
  · symm; rw [beq_iff_eq]
    rw [beq_iff_eq] at hw
    rw [← h2, ← h1, hw]

private theorem list_beq_split4 {cs es : List (BitVec 8)}
    (hcs : 4 ≤ cs.length) (hes : 4 ≤ es.length) :
    ((es.take 4 == cs.take 4) && (es.drop 4 == cs.drop 4)) = (es == cs) := by
  rcases cs with _ | ⟨c0, _ | ⟨c1, _ | ⟨c2, _ | ⟨c3, cs4⟩⟩⟩⟩ <;> try (simp at hcs; done)
  rcases es with _ | ⟨e0, _ | ⟨e1, _ | ⟨e2, _ | ⟨e3, es4⟩⟩⟩⟩ <;> try (simp at hes; done)
  change ((e0 == c0 && (e1 == c1 && (e2 == c2 && (e3 == c3 && true)))) && (es4 == cs4)) =
    (e0 == c0 && (e1 == c1 && (e2 == c2 && (e3 == c3 && (es4 == cs4)))))
  cases (e0 == c0) <;> cases (e1 == c1) <;> cases (e2 == c2) <;>
    cases (e3 == c3) <;> cases (es4 == cs4) <;> rfl

/-- Peel and compare 4 unrelocated bytes of `cs` and `es` via closed `List.rec` + `Bool.rec`
    without constructing `BitVec 32` words or scanning `relocs`. -/
@[expose] def matchWord4AndCont (cs es : List (BitVec 8))
    (k : List (BitVec 8) → List (BitVec 8) → Bool) : Bool :=
  @List.rec (BitVec 8) (fun _ => Bool) false (fun c0 r1 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun c1 r2 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun c2 r3 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun c3 cs4 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun e0 s1 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun e1 s2 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun e2 s3 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun e3 es4 _ =>
    @Bool.rec (fun _ => Bool) false
      (@Bool.rec (fun _ => Bool) false
        (@Bool.rec (fun _ => Bool) false
          (@Bool.rec (fun _ => Bool) false
            (k cs4 es4)
            (Nat.beq e3.toFin.val c3.toFin.val))
          (Nat.beq e2.toFin.val c2.toFin.val))
        (Nat.beq e1.toFin.val c1.toFin.val))
      (Nat.beq e0.toFin.val c0.toFin.val))
  s3) s2) s1) es)
  r3) r2) r1) cs

private theorem matchWord4AndCont_eq {cs es : List (BitVec 8)}
    (k : List (BitVec 8) → List (BitVec 8) → Bool)
    (hcs : 4 ≤ cs.length) (hes : 4 ≤ es.length) :
    matchWord4AndCont cs es k =
      ((Arm64.word32OfBytesLE es 0 == Arm64.word32OfBytesLE cs 0) && k (cs.drop 4) (es.drop 4)) := by
  rw [word32_zero_beq_eq_take4_beq hcs hes]
  rcases cs with _ | ⟨c0, _ | ⟨c1, _ | ⟨c2, _ | ⟨c3, cs4⟩⟩⟩⟩ <;> try (simp at hcs; done)
  rcases es with _ | ⟨e0, _ | ⟨e1, _ | ⟨e2, _ | ⟨e3, es4⟩⟩⟩⟩ <;> try (simp at hes; done)
  change @Bool.rec (fun _ => Bool) false
      (@Bool.rec (fun _ => Bool) false
        (@Bool.rec (fun _ => Bool) false
          (@Bool.rec (fun _ => Bool) false (k cs4 es4)
            (Nat.beq e3.toFin.val c3.toFin.val))
          (Nat.beq e2.toFin.val c2.toFin.val))
        (Nat.beq e1.toFin.val c1.toFin.val))
      (Nat.beq e0.toFin.val c0.toFin.val) =
    ((e0 == c0 && (e1 == c1 && (e2 == c2 && (e3 == c3 && true)))) && k cs4 es4)
  rw [bv8_nat_beq_eq, bv8_nat_beq_eq, bv8_nat_beq_eq, bv8_nat_beq_eq]
  cases (e0 == c0) <;> cases (e1 == c1) <;> cases (e2 == c2) <;> cases (e3 == c3) <;> rfl

private theorem codeAtomRealizesWords_no_relocs (atom : CodeAtom) (pl : LinkPlacement)
    (base : BitVec 64) :
    ∀ (n off : Nat) (cs es : List (BitVec 8)),
      (∀ m, off ≤ m → relocSiteAt atom.relocs m = none) →
      cs.length = 4 * n →
      es.length = 4 * n →
      codeAtomRealizesWords atom pl base n off cs es = (es == cs)
  | 0, _, cs, es, _, hcs, hes => by
    rw [List.eq_nil_of_length_eq_zero hcs, List.eq_nil_of_length_eq_zero hes]; rfl
  | 1, off, cs, es, hnone, hcs, hes => by
    simp only [codeAtomRealizesWords, hnone off (Nat.le_refl off)]
    rw [word32_zero_beq_eq_take4_beq (by omega) (by omega),
        List.take_of_length_le (by omega), List.take_of_length_le (by omega)]
  | k' + 2, off, cs, es, hnone, hcs, hes => by
    have hn0 : relocSiteAt atom.relocs off = none := hnone off (Nat.le_refl off)
    have hra : relaxableAdrpAddAt atom off = none := by unfold relaxableAdrpAddAt; rw [hn0]
    have hrg : relaxableGotPairAt atom off = none := by unfold relaxableGotPairAt; rw [hn0]
    have hrt : relaxableTlsIePairAt atom off = none := by unfold relaxableTlsIePairAt; rw [hn0]
    simp only [codeAtomRealizesWords, hra, hrg, hrt, hn0]
    rw [word32_zero_beq_eq_take4_beq (by omega) (by omega)]
    have ih := codeAtomRealizesWords_no_relocs atom pl base (k' + 1) (off + 4)
      (cs.drop 4) (es.drop 4)
      (fun m hm => hnone m (by omega))
      (by rw [List.length_drop]; omega)
      (by rw [List.length_drop]; omega)
    rw [ih, list_beq_split4 (by omega) (by omega)]

@[expose] def withBV64 {α : Type} (x : BitVec 64) (k : BitVec 64 → α) : α :=
  withNat x.toNat fun v => k (BitVec.ofNat 64 v)

@[simp] private theorem withBV64_eq {α : Type} (x : BitVec 64) (k : BitVec 64 → α) :
    withBV64 x k = k x := by
  simp [withBV64]

@[expose] def withBV32 {α : Type} (x : BitVec 32) (k : BitVec 32 → α) : α :=
  withNat x.toNat fun v => k (BitVec.ofNat 32 v)

@[simp] private theorem withBV32_eq {α : Type} (x : BitVec 32) (k : BitVec 32 → α) :
    withBV32 x k = k x := by
  simp [withBV32]

@[expose] def fastSingleRelocRealizesWord (atomId : AtomId) (pl : LinkPlacement)
    (pc : BitVec 64) (off : Nat) (w0 wElf : BitVec 32) (r : RelocSite) : Bool :=
  match r.kind with
  | .call26 | .jump26 =>
    if pl.isUndefWeakTarget r.target then
      wElf == Arm64.Obj.branchWord w0 pc (pc + 4#64) || wElf == nopWord
    else
      withBV64 ((pl.veneerAt atomId off).getD (pl.resolveTarget r.target r.addend)) fun dest =>
      branchInRangeBV pc dest && wElf == Arm64.Obj.branchWord w0 pc dest
  | .adrpHi21 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    adrpInRangeBV pc t && wElf == Arm64.Obj.adrpWord w0 pc t
  | .adrpHi21Nc =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    wElf == Arm64.Obj.adrpWord w0 pc t
  | .addLo12 | .ldst8Lo12 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    wElf == Arm64.Obj.lo12Word 0 w0 t
  | .ldst16Lo12 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    lo12AlignedBV 1 t && wElf == Arm64.Obj.lo12Word 1 w0 t
  | .ldst32Lo12 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    lo12AlignedBV 2 t && wElf == Arm64.Obj.lo12Word 2 w0 t
  | .ldst64Lo12 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    lo12AlignedBV 3 t && wElf == Arm64.Obj.lo12Word 3 w0 t
  | .ldst128Lo12 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    lo12AlignedBV 4 t && wElf == Arm64.Obj.lo12Word 4 w0 t
  | .condbr19 | .ldPrelLo19 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    imm19InRangeBV pc t && wElf == Arm64.Obj.imm19Word w0 pc t
  | .tstbr14 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    tstbr14InRangeBV pc t && wElf == Arm64.Obj.tstbr14Word w0 pc t
  | .adrPrelLo21 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    adrInRangeBV pc t && wElf == Arm64.Obj.adrWord w0 pc t
  | .prel32 =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    prel32InRangeBV pc t && wElf == (t - pc).setWidth 32
  | .adrGotPage =>
    withBV64 (pl.gotSlot r.target) fun g =>
    adrpInRangeBV pc g && wElf == Arm64.Obj.adrpWord w0 pc g
  | .ld64GotLo12Nc =>
    withBV64 (pl.gotSlot r.target) fun g =>
    lo12AlignedBV 3 g && wElf == Arm64.Obj.lo12Word 3 w0 g
  | .tlsieAdrGottprelPage21 =>
    withBV64 (pl.gotSlot r.target) fun g =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    (g != 0#64 && adrpInRangeBV pc g && wElf == Arm64.Obj.adrpWord w0 pc g) ||
      (tlsIeInRangeBV t && wElf == Arm64.Obj.tlsieMovzWord w0 t)
  | .tlsieLd64GottprelLo12Nc =>
    withBV64 (pl.gotSlot r.target) fun g =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    (g != 0#64 && lo12AlignedBV 3 g && wElf == Arm64.Obj.lo12Word 3 w0 g) ||
      (tlsIeInRangeBV t && wElf == Arm64.Obj.tlsieMovkWord w0 t)
  | .abs64 | .abs32 =>
    false
  | other =>
    withBV64 (pl.resolveTarget r.target r.addend) fun t =>
    wElf == patchRelocWord other w0 pc t

private theorem fastSingleRelocRealizesWord_eq (atomId : AtomId) (pl : LinkPlacement)
    (pc : BitVec 64) (off : Nat) (w0 wElf : BitVec 32) (r : RelocSite) :
    fastSingleRelocRealizesWord atomId pl pc off w0 wElf r =
      singleRelocRealizesWord atomId pl pc off w0 wElf r := by
  unfold fastSingleRelocRealizesWord singleRelocRealizesWord
  cases r.kind <;> simp only [withBV64_eq]

@[expose] def stepRelocPair (atomId : AtomId) (pl : LinkPlacement) (pc : BitVec 64) (off : Nat)
    (w0 wElf0 w1 wElf1 : BitVec 32) (r1Opt r2Opt : Option RelocSite)
    (on8 : Unit → Bool) (on4 : Unit → Bool) : Bool :=
  @Option.rec (BitVec 32 × RelocSite) (fun _ => Bool)
    (@Option.rec (BitVec 32 × RelocSite) (fun _ => Bool)
      (@Option.rec (BitVec 32 × RelocSite) (fun _ => Bool)
        (let wordOk :=
           @Option.rec RelocSite (fun _ => Bool)
             (Nat.beq wElf0.toFin.val w0.toFin.val)
             (fun r => fastSingleRelocRealizesWord atomId pl pc off w0 wElf0 r)
             r1Opt
         @Bool.rec (fun _ => Bool) false (on4 ()) wordOk)
        (fun p =>
          let r1 := p.2
          let unrelaxedTlsIe :=
            withBV64 (pl.gotSlot r1.target) fun g =>
            g != 0#64 &&
            adrpInRangeBV pc g &&
            lo12AlignedBV 3 g &&
            wElf0 == Arm64.Obj.adrpWord w0 pc g &&
            wElf1 == Arm64.Obj.lo12Word 3 w1 g
          let relaxedTlsIe :=
            withBV64 (pl.targetBase r1.target) fun s =>
            tlsIeInRangeBV s &&
            wElf0 == Arm64.Obj.tlsieMovzWord w0 s &&
            wElf1 == Arm64.Obj.tlsieMovkWord w1 s
          @Bool.rec (fun _ => Bool) false (on8 ()) (unrelaxedTlsIe || relaxedTlsIe))
        (fastRelaxableTlsIePairOpt r1Opt r2Opt w0 w1))
      (fun p =>
        let rd := p.1
        let r1 := p.2
        let unrelaxedGot :=
          withBV64 (pl.gotSlot r1.target) fun g =>
          adrpInRangeBV pc g &&
          lo12AlignedBV 3 g &&
          wElf0 == Arm64.Obj.adrpWord w0 pc g &&
          wElf1 == Arm64.Obj.lo12Word 3 w1 g
        let relaxedGot :=
          withBV64 (pl.targetBase r1.target) fun s =>
          (adrpInRangeBV pc s &&
            wElf0 == Arm64.Obj.adrpWord w0 pc s &&
            wElf1 == Arm64.Obj.lo12Word 0 (Arm64.Obj.ldrToAddWord w1) s) ||
          (adrInRangeBV (pc + 4#64) s &&
            wElf0 == nopWord &&
            wElf1 == Arm64.Obj.adrWord (adrTemplate rd) (pc + 4#64) s)
        @Bool.rec (fun _ => Bool) false (on8 ()) (unrelaxedGot || relaxedGot))
      (fastRelaxableGotPairOpt r1Opt r2Opt w0 w1))
    (fun p =>
      let rd := p.1
      let r1 := p.2
      withBV64 (pl.resolveTarget r1.target r1.addend) fun t =>
      let unrelaxed :=
        adrpInRangeBV pc t &&
        wElf0 == Arm64.Obj.adrpWord w0 pc t &&
        wElf1 == Arm64.Obj.lo12Word 0 w1 t
      let relaxed :=
        adrInRangeBV (pc + 4#64) t &&
        wElf0 == nopWord &&
        wElf1 == Arm64.Obj.adrWord (adrTemplate rd) (pc + 4#64) t
      @Bool.rec (fun _ => Bool) false (on8 ()) (unrelaxed || relaxed))
    (fastRelaxableAdrpAddOpt r1Opt r2Opt w0 w1)

private theorem bool_rec_false_eq_and (c b : Bool) :
    @Bool.rec (fun _ => Bool) false b c = (c && b) := by
  cases c <;> rfl

private theorem stepRelocPair_eq (atom : CodeAtom) (pl : LinkPlacement) (base : BitVec 64)
    (slice : List (BitVec 8)) (k' off : Nat)
    {r1Opt r2Opt : Option RelocSite} {on8 on4 : Unit → Bool}
    (hr1 : r1Opt = relocSiteAt atom.relocs off)
    (hr2 : r2Opt = relocSiteAt atom.relocs (off + 4))
    (h8 : on8 () = codeAtomRealizesWords atom pl base k' (off + 8)
      (atom.bytes.drop (off + 8)) (slice.drop (off + 8)))
    (h4 : on4 () = codeAtomRealizesWords atom pl base (k' + 1) (off + 4)
      (atom.bytes.drop (off + 4)) (slice.drop (off + 4))) :
    stepRelocPair atom.id pl (base + BitVec.ofNat 64 off) off
      (headWord4 (atom.bytes.drop off)) (headWord4 (slice.drop off))
      (headWord4 (atom.bytes.drop (off + 4))) (headWord4 (slice.drop (off + 4)))
      r1Opt r2Opt on8 on4 =
    codeAtomRealizesWords atom pl base (k' + 2) off (atom.bytes.drop off) (slice.drop off) := by
  unfold stepRelocPair codeAtomRealizesWords
  have hd4a : (atom.bytes.drop off).drop 4 = atom.bytes.drop (off + 4) := by
    rw [List.drop_drop, Nat.add_comm]
  have hd4s : (slice.drop off).drop 4 = slice.drop (off + 4) := by
    rw [List.drop_drop, Nat.add_comm]
  have hd8a' : (atom.bytes.drop off).drop 8 = atom.bytes.drop (off + 8) := by
    rw [List.drop_drop, Nat.add_comm]
  have hd8s' : (slice.drop off).drop 8 = slice.drop (off + 8) := by
    rw [List.drop_drop, Nat.add_comm]
  have hw1a : headWord4 (atom.bytes.drop (off + 4)) =
      Arm64.word32OfBytesLE (atom.bytes.drop off) 4 := by rw [← hd4a, headWord4_drop]
  have hw1s : headWord4 (slice.drop (off + 4)) =
      Arm64.word32OfBytesLE (slice.drop off) 4 := by rw [← hd4s, headWord4_drop]
  rw [fastRelaxableAdrpAddOpt_eq atom off hr1 hr2, fastRelaxableGotPairOpt_eq atom off hr1 hr2,
      fastRelaxableTlsIePairOpt_eq atom off hr1 hr2,
      hd8a', hd8s', hd4a, hd4s, hw1a, hw1s, h8, h4]
  simp only [headWord4_eq_word32_zero, hr1, withBV64_eq, fastSingleRelocRealizesWord_eq]
  cases relaxableAdrpAddAt atom off with
  | some p => cases p; exact bool_rec_false_eq_and _ _
  | none =>
    cases relaxableGotPairAt atom off with
    | some p =>
      cases p
      dsimp only
      rw [← Bool.or_assoc]
      exact bool_rec_false_eq_and _ _
    | none =>
      cases relaxableTlsIePairAt atom off with
      | some p => cases p; exact bool_rec_false_eq_and _ _
      | none =>
        cases relocSiteAt atom.relocs off with
        | none => dsimp only; rw [bv32_nat_beq_eq]; exact bool_rec_false_eq_and _ _
        | some r => exact bool_rec_false_eq_and _ _

@[expose] def fastCodeWordsLoopStep (atomId : AtomId) (relocs : List RelocSite)
    (pl : LinkPlacement) (base : BitVec 64)
    (ih : Nat → Nat → List (BitVec 8) → List (BitVec 8) → Bool)
    (wordsRem off : Nat) (cs es : List (BitVec 8)) : Bool :=
  @Nat.rec (fun _ => Bool) true
    (fun m _ =>
      @Nat.rec (fun _ => Bool)
        (withBV64 (base + BitVec.ofNat 64 off) fun pc =>
         withBV32 (headWord4 cs) fun w0 =>
         withBV32 (headWord4 es) fun wElf0 =>
         @Option.rec RelocSite (fun _ => Bool)
           (Nat.beq wElf0.toFin.val w0.toFin.val)
           (fun r => fastSingleRelocRealizesWord atomId pl pc off w0 wElf0 r)
           (relocSiteAt relocs off))
        (fun k' _ =>
          withBV64 (base + BitVec.ofNat 64 off) fun pc =>
          withList (drop4B cs) fun cs4 =>
          withList (drop4B es) fun es4 =>
          withNat (off + 4) fun off4 =>
          withBV32 (headWord4 cs) fun w0 =>
          withBV32 (headWord4 es) fun wElf0 =>
          withBV32 (headWord4 cs4) fun w1 =>
          withBV32 (headWord4 es4) fun wElf1 =>
          stepRelocPair atomId pl pc off w0 wElf0 w1 wElf1
            (relocSiteAt relocs off) (relocSiteAt relocs off4)
            (fun () =>
              withList (drop4B cs4) fun cs8 =>
              withList (drop4B es4) fun es8 =>
              withNat (off + 8) fun off8 =>
              ih k' off8 cs8 es8)
            (fun () => ih (k' + 1) off4 cs4 es4))
        m)
    wordsRem

/-- Streaming fallback mirror of `codeAtomRealizesWords` compiled directly to `Nat.rec` on `fuel`. -/
@[expose] def fastCodeWordsLoop (atomId : AtomId) (relocs : List RelocSite)
    (pl : LinkPlacement) (base : BitVec 64) :
    Nat → Nat → Nat → List (BitVec 8) → List (BitVec 8) → Bool :=
  @Nat.rec (fun _ => Nat → Nat → List (BitVec 8) → List (BitVec 8) → Bool)
    (fun wordsRem _ _ _ => Nat.beq wordsRem 0)
    (fun _ ih => fastCodeWordsLoopStep atomId relocs pl base ih)

private theorem fastCodeWordsLoop_eq (atom : CodeAtom) (pl : LinkPlacement) (base : BitVec 64)
    (slice : List (BitVec 8)) :
    ∀ (fuel wordsRem off : Nat),
      wordsRem ≤ fuel →
      fastCodeWordsLoop atom.id atom.relocs pl base fuel wordsRem off
        (atom.bytes.drop off) (slice.drop off) =
      codeAtomRealizesWords atom pl base wordsRem off (atom.bytes.drop off) (slice.drop off)
  | 0, wordsRem, _, hle => by
    have hw : wordsRem = 0 := by omega
    subst hw; rfl
  | _ + 1, 0, _, _ => rfl
  | fuel + 1, 1, off, _ => by
    change fastCodeWordsLoopStep atom.id atom.relocs pl base
      (fastCodeWordsLoop atom.id atom.relocs pl base fuel) 1 off
      (atom.bytes.drop off) (slice.drop off) = _
    unfold fastCodeWordsLoopStep
    simp only [withBV64_eq, withBV32_eq, fastSingleRelocRealizesWord_eq,
      codeAtomRealizesWords, headWord4_eq_word32_zero, bv32_nat_beq_eq]
    cases relocSiteAt atom.relocs off <;> rfl
  | fuel + 1, k' + 2, off, hle => by
    change fastCodeWordsLoopStep atom.id atom.relocs pl base
      (fastCodeWordsLoop atom.id atom.relocs pl base fuel) (k' + 2) off
      (atom.bytes.drop off) (slice.drop off) = _
    unfold fastCodeWordsLoopStep
    dsimp only
    simp only [withBV64_eq, withBV32_eq, withList_eq, withNat_eq, drop4B_eq_drop]
    have hd4a : (atom.bytes.drop off).drop 4 = atom.bytes.drop (off + 4) := by
      rw [List.drop_drop, Nat.add_comm]
    have hd4s : (slice.drop off).drop 4 = slice.drop (off + 4) := by
      rw [List.drop_drop, Nat.add_comm]
    have hd8a : (atom.bytes.drop (off + 4)).drop 4 = atom.bytes.drop (off + 8) := by
      rw [List.drop_drop, Nat.add_assoc]
    have hd8s : (slice.drop (off + 4)).drop 4 = slice.drop (off + 8) := by
      rw [List.drop_drop, Nat.add_assoc]
    rw [hd4a, hd4s]
    refine stepRelocPair_eq atom pl base slice k' off rfl rfl ?_ ?_
    · rw [hd8a, hd8s]
      exact fastCodeWordsLoop_eq atom pl base slice fuel k' (off + 8) (by omega)
    · exact fastCodeWordsLoop_eq atom pl base slice fuel (k' + 1) (off + 4) (by omega)

@[expose] def fastCodeWordsSortedStep (atomId : AtomId) (pl : LinkPlacement) (base : BitVec 64)
    (ih : Nat → Nat → List RelocSite → List (BitVec 8) → List (BitVec 8) → Bool)
    (wordsRem off : Nat) (cur : List RelocSite) (cs es : List (BitVec 8)) : Bool :=
  @Nat.rec (fun _ => Bool) true
    (fun m _ =>
      @List.rec RelocSite (fun _ => Bool)
        (fastMatchBytes es cs).isSome
        (fun r _ _ =>
          @Bool.rec (fun _ => Bool)
            (withNat (off + 4) fun off4 =>
              matchWord4AndCont cs es (fun cs4 es4 =>
                ih m off4 (dropRelocsBefore off4 cur) cs4 es4))
            (@Nat.rec (fun _ => Bool)
              (withBV64 (base + BitVec.ofNat 64 off) fun pc =>
               withBV32 (headWord4 cs) fun w0 =>
               withBV32 (headWord4 es) fun wElf0 =>
               fastSingleRelocRealizesWord atomId pl pc off w0 wElf0 r)
              (fun k' _ =>
                withBV64 (base + BitVec.ofNat 64 off) fun pc =>
                withList (drop4B cs) fun cs4 =>
                withList (drop4B es) fun es4 =>
                withNat (off + 4) fun off4 =>
                withBV32 (headWord4 cs) fun w0 =>
                withBV32 (headWord4 es) fun wElf0 =>
                withBV32 (headWord4 cs4) fun w1 =>
                withBV32 (headWord4 es4) fun wElf1 =>
                let cur4 := dropRelocsBefore off4 cur
                stepRelocPair atomId pl pc off w0 wElf0 w1 wElf1
                  (some r) (headRelocAt off4 cur4)
                  (fun () =>
                    withList (drop4B cs4) fun cs8 =>
                    withList (drop4B es4) fun es8 =>
                    withNat (off + 8) fun off8 =>
                    ih k' off8 (dropRelocsBefore off8 cur4) cs8 es8)
                  (fun () => ih (k' + 1) off4 cur4 cs4 es4))
              m)
            (Nat.beq r.offset off))
        cur)
    wordsRem

/-- Sorted-relocation `O(|atom| + |relocs|)` code-word realization loop compiled directly to
    `Nat.rec` + `List.rec` + `Bool.rec` (`0` `Nat.brecOn`, `0` `.match_1`). -/
@[expose] def fastCodeWordsSorted (atomId : AtomId) (pl : LinkPlacement) (base : BitVec 64) :
    Nat → Nat → Nat → List RelocSite → List (BitVec 8) → List (BitVec 8) → Bool :=
  @Nat.rec (fun _ => Nat → Nat → List RelocSite → List (BitVec 8) → List (BitVec 8) → Bool)
    (fun wordsRem _ _ _ _ => Nat.beq wordsRem 0)
    (fun _ ih => fastCodeWordsSortedStep atomId pl base ih)

private theorem fastCodeWordsSorted_eq (atom : CodeAtom) (pl : LinkPlacement) (base : BitVec 64)
    (slice : List (BitVec 8)) (hnd : relocsNonDec atom.relocs = true) :
    ∀ (fuel wordsRem off : Nat),
      wordsRem ≤ fuel →
      (atom.bytes.drop off).length = 4 * wordsRem →
      (slice.drop off).length = 4 * wordsRem →
      fastCodeWordsSorted atom.id pl base fuel wordsRem off
        (dropRelocsBefore off atom.relocs) (atom.bytes.drop off) (slice.drop off) =
      codeAtomRealizesWords atom pl base wordsRem off (atom.bytes.drop off) (slice.drop off)
  | 0, wordsRem, _, hle, _, _ => by
    have hw : wordsRem = 0 := by omega
    subst hw; rfl
  | _ + 1, 0, _, _, _, _ => rfl
  | fuel + 1, m + 1, off, hle, hca, hcs => by
    change fastCodeWordsSortedStep atom.id pl base
      (fastCodeWordsSorted atom.id pl base fuel) (m + 1) off
      (dropRelocsBefore off atom.relocs) (atom.bytes.drop off) (slice.drop off) = _
    unfold fastCodeWordsSortedStep
    dsimp only
    have hhead := headRelocAt_dropRelocsBefore_eq (off := off) hnd
    cases hd : dropRelocsBefore off atom.relocs with
    | nil =>
      dsimp only
      rw [fastMatchBytes_isSome_eq_beq (by omega)]
      refine (codeAtomRealizesWords_no_relocs atom pl base (m + 1) off _ _ ?_ hca hcs).symm
      intro q hq
      rw [← relocSiteAt_dropRelocsBefore hq atom.relocs, hd]; rfl
    | cons r rest =>
      rw [hd] at hhead
      have hd4a : (atom.bytes.drop off).drop 4 = atom.bytes.drop (off + 4) := by
        rw [List.drop_drop, Nat.add_comm]
      have hd4s : (slice.drop off).drop 4 = slice.drop (off + 4) := by
        rw [List.drop_drop, Nat.add_comm]
      have hcur4 : dropRelocsBefore (off + 4) (r :: rest) =
          dropRelocsBefore (off + 4) atom.relocs := by
        rw [← hd, dropRelocsBefore_idem_le (by omega)]
      dsimp only
      cases hbeq : Nat.beq r.offset off
      · change @Bool.rec (fun _ => Option RelocSite) none (some r) (Nat.beq r.offset off) =
            relocSiteAt atom.relocs off at hhead
        rw [hbeq] at hhead
        have hn0 : relocSiteAt atom.relocs off = none := hhead.symm
        dsimp only
        rw [withNat_eq, matchWord4AndCont_eq _ (by omega) (by omega), hcur4, hd4a, hd4s]
        rw [fastCodeWordsSorted_eq atom pl base slice hnd fuel m (off + 4) (by omega)
          (by rw [← hd4a, List.length_drop]; omega)
          (by rw [← hd4s, List.length_drop]; omega)]
        cases m with
        | zero => simp [codeAtomRealizesWords, hn0]
        | succ k' =>
          have hra : relaxableAdrpAddAt atom off = none := by unfold relaxableAdrpAddAt; rw [hn0]
          have hrg : relaxableGotPairAt atom off = none := by unfold relaxableGotPairAt; rw [hn0]
          have hrt : relaxableTlsIePairAt atom off = none := by unfold relaxableTlsIePairAt; rw [hn0]
          simp [codeAtomRealizesWords, hra, hrg, hrt, hn0, hd4a, hd4s]
      · change @Bool.rec (fun _ => Option RelocSite) none (some r) (Nat.beq r.offset off) =
            relocSiteAt atom.relocs off at hhead
        rw [hbeq] at hhead
        have hr0 : relocSiteAt atom.relocs off = some r := hhead.symm
        cases m with
        | zero =>
          dsimp only
          simp only [withBV64_eq, withBV32_eq, fastSingleRelocRealizesWord_eq]
          unfold codeAtomRealizesWords
          rw [hr0, headWord4_eq_word32_zero, headWord4_eq_word32_zero]
          rfl
        | succ k' =>
          dsimp only
          simp only [withBV64_eq, withBV32_eq, withList_eq, withNat_eq, drop4B_eq_drop, hd4a, hd4s, hcur4]
          have hd8a : (atom.bytes.drop (off + 4)).drop 4 = atom.bytes.drop (off + 8) := by
            rw [List.drop_drop, Nat.add_assoc]
          have hd8s : (slice.drop (off + 4)).drop 4 = slice.drop (off + 8) := by
            rw [List.drop_drop, Nat.add_assoc]
          have hcur8 : dropRelocsBefore (off + 8) (dropRelocsBefore (off + 4) atom.relocs) =
              dropRelocsBefore (off + 8) atom.relocs :=
            dropRelocsBefore_idem_le (by omega) _
          refine stepRelocPair_eq atom pl base slice k' off hr0.symm
            (headRelocAt_dropRelocsBefore_eq hnd) ?_ ?_
          · rw [hd8a, hd8s, hcur8]
            exact fastCodeWordsSorted_eq atom pl base slice hnd fuel k' (off + 8) (by omega)
              (by rw [← hd8a, ← hd4a, List.length_drop, List.length_drop]; omega)
              (by rw [← hd8s, ← hd4s, List.length_drop, List.length_drop]; omega)
          · exact fastCodeWordsSorted_eq atom pl base slice hnd fuel (k' + 1) (off + 4) (by omega)
              (by rw [← hd4a, List.length_drop]; omega)
              (by rw [← hd4s, List.length_drop]; omega)

@[expose] def fastCodeAtomRealizesSliceWithBaseAndLen (base : BitVec 64) (cLen : Nat)
    (atom : CodeAtom) (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  withNat (fastLenBytes slice) fun sLen =>
  withNat (cLen / 4) fun nWords =>
  let align := Nat.max atom.align 4
  cLen % 4 == 0 &&
  sLen == cLen &&
  base.toNat % align == 0 &&
  decide (base.toNat + cLen ≤ 2 ^ 48) &&
  atom.relocs.all (fun r => r.offset % 4 == 0 && decide (r.offset + 4 ≤ cLen)) &&
  (bif relocsNonDec atom.relocs then
     fastCodeWordsSorted atom.id pl base nWords nWords 0
       (dropRelocsBefore 0 atom.relocs) atom.bytes slice
   else
     fastCodeWordsLoop atom.id atom.relocs pl base nWords nWords 0 atom.bytes slice)

/-- `O(|atom| + |relocs|)` WHNF-guarded mirror of `codeAtomRealizesSlice`. -/
@[expose] def fastCodeAtomRealizesSlice (atom : CodeAtom) (pl : LinkPlacement)
    (slice : List (BitVec 8)) : Bool :=
  withNat (fastLenBytes atom.bytes) fun cLen =>
  withBV64 (pl.atomAddr atom.id) fun base =>
  fastCodeAtomRealizesSliceWithBaseAndLen base cLen atom pl slice

theorem fastCodeAtomRealizesSlice_eq (atom : CodeAtom) (pl : LinkPlacement)
    (slice : List (BitVec 8)) :
    fastCodeAtomRealizesSlice atom pl slice = codeAtomRealizesSlice atom pl slice := by
  unfold fastCodeAtomRealizesSlice fastCodeAtomRealizesSliceWithBaseAndLen codeAtomRealizesSlice
  simp only [withNat_eq, withBV64_eq, fastLenBytes_eq_length]
  cases hc : (atom.bytes.length % 4 == 0)
  · simp [Bool.false_and]
  · cases hs : (slice.length == atom.bytes.length)
    · simp [Bool.false_and]
    · have hmod : atom.bytes.length % 4 = 0 := beq_iff_eq.mp hc
      have hslen : slice.length = atom.bytes.length := beq_iff_eq.mp hs
      cases hnd : relocsNonDec atom.relocs
      · simp only [Bool.cond_false]
        have h := fastCodeWordsLoop_eq atom pl (pl.atomAddr atom.id) slice
          (atom.bytes.length / 4) (atom.bytes.length / 4) 0 (Nat.le_refl _)
        simp only [List.drop_zero] at h
        rw [h]
      · simp only [Bool.cond_true]
        have h := fastCodeWordsSorted_eq atom pl (pl.atomAddr atom.id) slice hnd
          (atom.bytes.length / 4) (atom.bytes.length / 4) 0 (Nat.le_refl _)
          (by simp; omega) (by simp; omega)
        simp only [List.drop_zero] at h
        rw [h]

theorem fastCodeAtomRealizesSlice_sound {atom : CodeAtom} {pl : LinkPlacement}
    {slice : List (BitVec 8)}
    (h : fastCodeAtomRealizesSlice atom pl slice = true) :
    codeAtomRealizesSlice atom pl slice = true := by
  rwa [← fastCodeAtomRealizesSlice_eq]

/-- Bounded-depth mirror of `elf64HeaderOk` using `fastLenBytes`. -/
@[expose] def fastElf64HeaderOk (hdrBytes : List (BitVec 8)) (ePhnum : Nat) : Bool :=
  withNat (fastLenBytes hdrBytes) fun hLen =>
  decide (hLen ≥ 64 + 56 * ePhnum) &&
  decide (ePhnum > 0) &&
  Arm64.Process.listGetByte hdrBytes 0 == 0x7f &&
  Arm64.Process.listGetByte hdrBytes 1 == 0x45 &&
  Arm64.Process.listGetByte hdrBytes 2 == 0x4c &&
  Arm64.Process.listGetByte hdrBytes 3 == 0x46 &&
  Arm64.Process.listGetByte hdrBytes 4 == 2 &&
  Arm64.Process.listGetByte hdrBytes 5 == 1 &&
  Arm64.Process.listReadU16LE hdrBytes 16 == 2 &&
  Arm64.Process.listReadU16LE hdrBytes 18 == 183 &&
  Arm64.Process.listReadU64LE hdrBytes 32 == 64 &&
  Arm64.Process.listReadU16LE hdrBytes 54 == 56 &&
  Arm64.Process.listReadU16LE hdrBytes 56 == ePhnum

private theorem fastElf64HeaderOk_eq (hdrBytes : List (BitVec 8)) (ePhnum : Nat) :
    fastElf64HeaderOk hdrBytes ePhnum = elf64HeaderOk hdrBytes ePhnum := by
  unfold fastElf64HeaderOk elf64HeaderOk
  simp only [withNat_eq, fastLenBytes_eq_length]

/-- WHNF-guarded mirror of `anyProgramHeader` compiled via `Nat.rec`. -/
@[expose] def fastAnyProgramHeaderStep (p : List (BitVec 8) → Bool)
    (ih : List (BitVec 8) → Bool) (phTable : List (BitVec 8)) : Bool :=
  p phTable ||
    withList (fastDropBytes 56 phTable) fun nextPh =>
    ih nextPh

@[expose] def fastAnyProgramHeader (p : List (BitVec 8) → Bool) :
    Nat → List (BitVec 8) → Bool :=
  @Nat.rec (fun _ => List (BitVec 8) → Bool)
    (fun _ => false)
    (fun _ ih => fastAnyProgramHeaderStep p ih)

private theorem fastAnyProgramHeader_eq (p : List (BitVec 8) → Bool) :
    ∀ (n : Nat) (phTable : List (BitVec 8)),
      fastAnyProgramHeader p n phTable = anyProgramHeader p n phTable
  | 0, _ => rfl
  | n + 1, phTable => by
    change fastAnyProgramHeaderStep p (fastAnyProgramHeader p n) phTable =
      anyProgramHeader p (n + 1) phTable
    unfold fastAnyProgramHeaderStep anyProgramHeader
    rw [withList_eq, fastDropBytes_eq_drop, fastAnyProgramHeader_eq p n]

/-- WHNF-guarded mirror of `phdrMapsFileSlice`. -/
@[expose] def fastPhdrMapsFileSlice (hdrBytes : List (BitVec 8))
    (ePhnum fileOff : Nat) (vaddr : BitVec 64) (len wantFlags forbidFlags : Nat) : Bool :=
  fastElf64HeaderOk hdrBytes ePhnum &&
  withList (d64B hdrBytes) fun ph0 =>
  fastAnyProgramHeader (phdrEntryMapsFileSlice fileOff vaddr len wantFlags forbidFlags)
    ePhnum ph0

theorem fastPhdrMapsFileSlice_eq (hdrBytes : List (BitVec 8))
    (ePhnum fileOff : Nat) (vaddr : BitVec 64) (len wantFlags forbidFlags : Nat) :
    fastPhdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len wantFlags forbidFlags =
      phdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len wantFlags forbidFlags := by
  unfold fastPhdrMapsFileSlice phdrMapsFileSlice
  simp only [fastElf64HeaderOk_eq, withList_eq, d64B_eq, fastAnyProgramHeader_eq]

theorem fastPhdrMapsFileSlice_sound {hdrBytes : List (BitVec 8)}
    {ePhnum fileOff : Nat} {vaddr : BitVec 64} {len wantFlags forbidFlags : Nat}
    (h : fastPhdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len wantFlags forbidFlags = true) :
    phdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len wantFlags forbidFlags = true := by
  rwa [← fastPhdrMapsFileSlice_eq]

/-- `O(|atom| + |relocs|)` WHNF-guarded mirror of `checkPhdrSliceCodeAtom`. -/
@[expose] def fastCheckPhdrSliceCodeAtom (hdrBytes : List (BitVec 8)) (fileOff : Nat)
    (atom : CodeAtom) (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  withNat (Arm64.Process.listReadU16LE hdrBytes 56) fun ePhnum =>
  withNat (fastLenBytes atom.bytes) fun cLen =>
  withBV64 (pl.atomAddr atom.id) fun base =>
  let noVeneers := !atom.relocs.any (fun r =>
    (r.kind == .call26 || r.kind == .jump26) &&
    (pl.veneerAt atom.id r.offset).isSome &&
    !pl.isUndefWeakTarget r.target)
  noVeneers &&
  fastPhdrMapsFileSlice hdrBytes ePhnum fileOff base cLen 5 2 &&
  fastCodeAtomRealizesSliceWithBaseAndLen base cLen atom pl slice

theorem fastCheckPhdrSliceCodeAtom_sound {hdrBytes : List (BitVec 8)} {fileOff : Nat}
    {atom : CodeAtom} {pl : LinkPlacement} {slice : List (BitVec 8)}
    (h : fastCheckPhdrSliceCodeAtom hdrBytes fileOff atom pl slice = true) :
    checkPhdrSliceCodeAtom hdrBytes fileOff atom pl slice = true := by
  have hnv :
      (!atom.relocs.any (fun r =>
        (r.kind == .call26 || r.kind == .jump26) &&
        (pl.veneerAt atom.id r.offset).isSome &&
        !pl.isUndefWeakTarget r.target)) =
      (!atom.relocs.any (fun r =>
        (r.kind == .call26 || r.kind == .jump26) &&
        !pl.isUndefWeakTarget r.target &&
        (pl.veneerAt atom.id r.offset).isSome)) := by
    congr 2
    funext r
    simp only [Bool.and_assoc]
    rw [Bool.and_comm (pl.veneerAt atom.id r.offset).isSome]
  have h1 : fastCheckPhdrSliceCodeAtom hdrBytes fileOff atom pl slice =
      (let ePhnum := Arm64.Process.listReadU16LE hdrBytes 56
       let noVeneers := !atom.relocs.any (fun r =>
         (r.kind == .call26 || r.kind == .jump26) &&
         !pl.isUndefWeakTarget r.target &&
         (pl.veneerAt atom.id r.offset).isSome)
       noVeneers &&
       fastPhdrMapsFileSlice hdrBytes ePhnum fileOff (pl.atomAddr atom.id) atom.bytes.length 5 2 &&
       fastCodeAtomRealizesSlice atom pl slice) := by
    unfold fastCheckPhdrSliceCodeAtom fastCodeAtomRealizesSlice
    simp only [withNat_eq, withBV64_eq, fastLenBytes_eq_length, hnv]
  rw [h1] at h
  unfold checkPhdrSliceCodeAtom
  simp only [fastPhdrMapsFileSlice_eq, fastCodeAtomRealizesSlice_eq] at h
  exact h

private theorem dataAtomRealizesBytes_no_relocs_from (atom : ObjDataAtom) (pl : LinkPlacement)
    (base : BitVec 64) :
    ∀ (n fuel off : Nat) (ar sr : List (BitVec 8)),
      off + n = atom.size →
      n ≤ fuel →
      ar.length = n →
      sr.length = n →
      (∀ q, off ≤ q → q < atom.size → relocSiteAt atom.relocs q = none) →
      dataAtomRealizesBytes atom pl base fuel off ar sr = (sr == ar)
  | 0, fuel, off, ar, sr, hoff, _, har, hsr, _ => by
    rw [List.eq_nil_of_length_eq_zero har, List.eq_nil_of_length_eq_zero hsr]
    cases fuel with
    | zero => unfold dataAtomRealizesBytes; simp; omega
    | succ f => unfold dataAtomRealizesBytes; simp; omega
  | n + 1, 0, _, _, _, _, hfuel, _, _, _ => by omega
  | n + 1, fuel + 1, off, ar, sr, hoff, hfuel, har, hsr, hnone => by
    rcases ar with _ | ⟨a, as⟩
    · simp at har
    · rcases sr with _ | ⟨s, ss⟩
      · simp at hsr
      · have hnotge : ¬(off ≥ atom.size) := by omega
        have hn0 : relocSiteAt atom.relocs off = none := hnone off (Nat.le_refl off) (by omega)
        simp only [dataAtomRealizesBytes, hnotge, ↓reduceIte, hn0, List.headD_cons, List.tail_cons]
        rw [dataAtomRealizesBytes_no_relocs_from atom pl base n fuel (off + 1) as ss
          (by omega) (by omega) (by simp at har; exact har) (by simp at hsr; exact hsr)
          (fun q hq1 hq2 => hnone q (by omega) hq2)]
        rfl

/-- Step result for bounded-depth exact-`n` byte-prefix matching between `atomRest` and `sliceRest`. -/
inductive MatchNRes where
  | fail
  | ok (ar sr : List (BitVec 8))

local macro "matchN1B%" a:term:max r:term:max k:term:max : term =>
  `(@List.rec (BitVec 8) (fun _ => MatchNRes)
      MatchNRes.fail
      (fun x a' _ =>
        @List.rec (BitVec 8) (fun _ => MatchNRes)
          MatchNRes.fail
          (fun y r' _ =>
            @Bool.rec (fun _ => MatchNRes)
              MatchNRes.fail
              ($k a' r')
              (Nat.beq y.toFin.val x.toFin.val))
          $r)
      $a)

/-- Exact-`n` byte-prefix matcher compiled directly to `Nat.rec` + `List.rec` + `Bool.rec`. -/
@[expose] def matchN1Iter : Nat → List (BitVec 8) → List (BitVec 8) → MatchNRes :=
  @Nat.rec (fun _ => List (BitVec 8) → List (BitVec 8) → MatchNRes)
    (fun a r => MatchNRes.ok a r)
    (fun _ ih a r => matchN1B% a r ih)

/-- Unrolled 8-byte exact matcher for literal runs between data relocations. -/
@[expose] def matchN8B (a r : List (BitVec 8)) : MatchNRes :=
  matchN1B% a r (fun a1 r1 =>
  matchN1B% a1 r1 (fun a2 r2 =>
  matchN1B% a2 r2 (fun a3 r3 =>
  matchN1B% a3 r3 (fun a4 r4 =>
  matchN1B% a4 r4 (fun a5 r5 =>
  matchN1B% a5 r5 (fun a6 r6 =>
  matchN1B% a6 r6 (fun a7 r7 =>
  matchN1B% a7 r7 (fun a8 r8 => MatchNRes.ok a8 r8))))))))

/-- Sequence an exact-length matcher twice while forcing the midpoint to WHNF via `MatchNRes.rec`. -/
@[expose] def pairMatchN (step : List (BitVec 8) → List (BitVec 8) → MatchNRes)
    (a r : List (BitVec 8)) : MatchNRes :=
  @MatchNRes.rec (fun _ => MatchNRes)
    MatchNRes.fail
    (fun a' r' => step a' r')
    (step a r)

@[expose] def matchN16B    (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN8B a r
@[expose] def matchN32B    (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN16B a r
@[expose] def matchN64B    (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN32B a r
@[expose] def matchN128B   (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN64B a r
@[expose] def matchN256B   (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN128B a r
@[expose] def matchN512B   (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN256B a r
@[expose] def matchN1024B  (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN512B a r
@[expose] def matchN2048B  (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN1024B a r
@[expose] def matchN4096B  (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN2048B a r
@[expose] def matchN8192B  (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN4096B a r
@[expose] def matchN16384B (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN8192B a r
@[expose] def matchN32768B (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN16384B a r
@[expose] def matchN65536B (a r : List (BitVec 8)) : MatchNRes := pairMatchN matchN32768B a r

/-- Iterate an exact-length matcher `m` times via `Nat.rec`, forcing each block boundary to WHNF. -/
@[expose] def iterMatchN (step : List (BitVec 8) → List (BitVec 8) → MatchNRes) :
    Nat → List (BitVec 8) → List (BitVec 8) → MatchNRes :=
  @Nat.rec (fun _ => List (BitVec 8) → List (BitVec 8) → MatchNRes)
    (fun a r => MatchNRes.ok a r)
    (fun _ ih a r =>
      @MatchNRes.rec (fun _ => MatchNRes)
        MatchNRes.fail
        (fun a' r' => ih a' r')
        (step a r))

/-- Bounded-depth exact-`n` byte matcher with zero-division fast paths for `n = 0`, `n = 8`, and
    `n < 32`, and block-strided `O(log n)` depth (`64 KiB` / `4 KiB` / `256 B` / `32 B` / `1 B`)
    for longer literal runs between data relocations. -/
@[expose] def fastMatchN (n : Nat) (a r : List (BitVec 8)) : MatchNRes :=
  @Bool.rec (fun _ => MatchNRes)
    (@MatchNRes.rec (fun _ => MatchNRes) MatchNRes.fail
      (fun a0 r0 =>
        withNat (n % 65536) fun rem0 =>
        @MatchNRes.rec (fun _ => MatchNRes) MatchNRes.fail
          (fun a1 r1 =>
            withNat (rem0 % 4096) fun rem1 =>
            @MatchNRes.rec (fun _ => MatchNRes) MatchNRes.fail
              (fun a2 r2 =>
                withNat (rem1 % 256) fun rem2 =>
                @MatchNRes.rec (fun _ => MatchNRes) MatchNRes.fail
                  (fun a3 r3 => matchN1Iter (rem2 % 32) a3 r3)
                  (iterMatchN matchN32B (rem2 / 32) a2 r2))
              (iterMatchN matchN256B (rem1 / 256) a1 r1))
          (iterMatchN matchN4096B (rem0 / 4096) a0 r0))
      (iterMatchN matchN65536B (n / 65536) a r))
    (@Bool.rec (fun _ => MatchNRes)
      (@Bool.rec (fun _ => MatchNRes)
        (matchN1Iter n a r)
        (matchN8B a r)
        (Nat.beq n 8))
      (MatchNRes.ok a r)
      (Nat.beq n 0))
    (Nat.blt n 32)

private def bindMatchN (res : MatchNRes) (k : List (BitVec 8) → List (BitVec 8) → MatchNRes) :
    MatchNRes :=
  @MatchNRes.rec (fun _ => MatchNRes) MatchNRes.fail k res

private theorem matchN1Iter_add :
    ∀ (m n : Nat) (a r : List (BitVec 8)),
      bindMatchN (matchN1Iter m a r) (matchN1Iter n) = matchN1Iter (m + n) a r
  | 0, _, _, _ => by rw [Nat.zero_add]; rfl
  | m + 1, n, [], _ => by
    rw [show m + 1 + n = (m + n) + 1 by omega]; rfl
  | m + 1, n, _ :: _, [] => by
    rw [show m + 1 + n = (m + n) + 1 by omega]; rfl
  | m + 1, n, x :: a', y :: r' => by
    rw [show m + 1 + n = (m + n) + 1 by omega]
    change bindMatchN (@Bool.rec (fun _ => MatchNRes) MatchNRes.fail (matchN1Iter m a' r')
        (Nat.beq y.toFin.val x.toFin.val)) (matchN1Iter n) =
      @Bool.rec (fun _ => MatchNRes) MatchNRes.fail (matchN1Iter (m + n) a' r')
        (Nat.beq y.toFin.val x.toFin.val)
    cases Nat.beq y.toFin.val x.toFin.val
    · rfl
    · exact matchN1Iter_add m n a' r'

private theorem matchN1B_eq_succ {k : List (BitVec 8) → List (BitVec 8) → MatchNRes} {n : Nat}
    (hk : ∀ a r, k a r = matchN1Iter n a r) (a r : List (BitVec 8)) :
    matchN1B% a r k = matchN1Iter (n + 1) a r := by
  cases a with
  | nil => rfl
  | cons x a' =>
    cases r with
    | nil => rfl
    | cons y r' =>
      change @Bool.rec (fun _ => MatchNRes) MatchNRes.fail (k a' r')
          (Nat.beq y.toFin.val x.toFin.val) =
        @Bool.rec (fun _ => MatchNRes) MatchNRes.fail (matchN1Iter n a' r')
          (Nat.beq y.toFin.val x.toFin.val)
      cases Nat.beq y.toFin.val x.toFin.val
      · rfl
      · exact hk a' r'

private theorem matchN8B_eq (a r : List (BitVec 8)) : matchN8B a r = matchN1Iter 8 a r := by
  unfold matchN8B
  repeat apply matchN1B_eq_succ; intro _ _
  rfl

private theorem pairMatchN_eq {step : List (BitVec 8) → List (BitVec 8) → MatchNRes} {k : Nat}
    (hstep : ∀ a r, step a r = matchN1Iter k a r) (a r : List (BitVec 8)) :
    pairMatchN step a r = matchN1Iter (2 * k) a r := by
  change bindMatchN (step a r) step = matchN1Iter (2 * k) a r
  have hfun : step = matchN1Iter k := funext fun x => funext (hstep x)
  rw [hfun, matchN1Iter_add, show k + k = 2 * k by omega]

private theorem matchN16B_eq    (a r : List (BitVec 8)) : matchN16B a r    = matchN1Iter 16 a r    := pairMatchN_eq matchN8B_eq a r
private theorem matchN32B_eq    (a r : List (BitVec 8)) : matchN32B a r    = matchN1Iter 32 a r    := pairMatchN_eq matchN16B_eq a r
private theorem matchN64B_eq    (a r : List (BitVec 8)) : matchN64B a r    = matchN1Iter 64 a r    := pairMatchN_eq matchN32B_eq a r
private theorem matchN128B_eq   (a r : List (BitVec 8)) : matchN128B a r   = matchN1Iter 128 a r   := pairMatchN_eq matchN64B_eq a r
private theorem matchN256B_eq   (a r : List (BitVec 8)) : matchN256B a r   = matchN1Iter 256 a r   := pairMatchN_eq matchN128B_eq a r
private theorem matchN512B_eq   (a r : List (BitVec 8)) : matchN512B a r   = matchN1Iter 512 a r   := pairMatchN_eq matchN256B_eq a r
private theorem matchN1024B_eq  (a r : List (BitVec 8)) : matchN1024B a r  = matchN1Iter 1024 a r  := pairMatchN_eq matchN512B_eq a r
private theorem matchN2048B_eq  (a r : List (BitVec 8)) : matchN2048B a r  = matchN1Iter 2048 a r  := pairMatchN_eq matchN1024B_eq a r
private theorem matchN4096B_eq  (a r : List (BitVec 8)) : matchN4096B a r  = matchN1Iter 4096 a r  := pairMatchN_eq matchN2048B_eq a r
private theorem matchN8192B_eq  (a r : List (BitVec 8)) : matchN8192B a r  = matchN1Iter 8192 a r  := pairMatchN_eq matchN4096B_eq a r
private theorem matchN16384B_eq (a r : List (BitVec 8)) : matchN16384B a r = matchN1Iter 16384 a r := pairMatchN_eq matchN8192B_eq a r
private theorem matchN32768B_eq (a r : List (BitVec 8)) : matchN32768B a r = matchN1Iter 32768 a r := pairMatchN_eq matchN16384B_eq a r
private theorem matchN65536B_eq (a r : List (BitVec 8)) : matchN65536B a r = matchN1Iter 65536 a r := pairMatchN_eq matchN32768B_eq a r

private theorem iterMatchN_eq {step : List (BitVec 8) → List (BitVec 8) → MatchNRes} {k : Nat}
    (hstep : ∀ a r, step a r = matchN1Iter k a r) :
    ∀ (m : Nat) (a r : List (BitVec 8)), iterMatchN step m a r = matchN1Iter (m * k) a r
  | 0, _, _ => by rw [Nat.zero_mul]; rfl
  | m + 1, a, r => by
    change bindMatchN (step a r) (iterMatchN step m) = matchN1Iter ((m + 1) * k) a r
    have hfun : iterMatchN step m = matchN1Iter (m * k) :=
      funext fun x => funext (iterMatchN_eq hstep m x)
    rw [hstep a r, hfun, matchN1Iter_add, Nat.add_mul, Nat.one_mul, Nat.add_comm]

private theorem bindMatchN_eq_rec (res : MatchNRes)
    (k : List (BitVec 8) → List (BitVec 8) → MatchNRes) :
    @MatchNRes.rec (fun _ => MatchNRes) MatchNRes.fail k res = bindMatchN res k := rfl

private theorem fastMatchN_eq (n : Nat) (a r : List (BitVec 8)) :
    fastMatchN n a r = matchN1Iter n a r := by
  unfold fastMatchN
  cases Nat.blt n 32
  · dsimp only
    simp only [withNat_eq, iterMatchN_eq matchN32B_eq, iterMatchN_eq matchN256B_eq,
      iterMatchN_eq matchN4096B_eq, iterMatchN_eq matchN65536B_eq,
      bindMatchN_eq_rec, matchN1Iter_add]
    congr 1; omega
  · dsimp only
    cases h0 : Nat.beq n 0
    · dsimp only
      cases h8 : Nat.beq n 8
      · rfl
      · have hn : n = 8 := Nat.eq_of_beq_eq_true h8
        subst hn; exact matchN8B_eq a r
    · have hn : n = 0 := Nat.eq_of_beq_eq_true h0
      subst hn; rfl

private theorem dataAtomRealizesBytes_matchN1Iter (atom : ObjDataAtom) (pl : LinkPlacement)
    (base : BitVec 64) :
    ∀ (n fuel off : Nat) (ar sr : List (BitVec 8))
      (k : List (BitVec 8) → List (BitVec 8) → Bool),
      off + n ≤ atom.size →
      n ≤ fuel →
      n ≤ ar.length →
      n ≤ sr.length →
      (∀ q, off ≤ q → q < off + n → relocSiteAt atom.relocs q = none) →
      k (ar.drop n) (sr.drop n) =
        dataAtomRealizesBytes atom pl base (fuel - n) (off + n) (ar.drop n) (sr.drop n) →
      @MatchNRes.rec (fun _ => Bool) false k (matchN1Iter n ar sr) =
        dataAtomRealizesBytes atom pl base fuel off ar sr
  | 0, fuel, off, ar, sr, k, _, _, _, _, _, hk => by
    change k ar sr = dataAtomRealizesBytes atom pl base fuel off ar sr
    simpa using hk
  | n + 1, 0, _, _, _, _, _, hfuel, _, _, _, _ => by omega
  | n + 1, fuel + 1, off, ar, sr, k, hoff, hfuel, har, hsr, hnone, hk => by
    rcases ar with _ | ⟨a, as⟩
    · simp at har
    · rcases sr with _ | ⟨s, ss⟩
      · simp at hsr
      · have hnotge : ¬(off ≥ atom.size) := by omega
        have hn0 : relocSiteAt atom.relocs off = none := hnone off (Nat.le_refl off) (by omega)
        simp only [dataAtomRealizesBytes, hnotge, ↓reduceIte, hn0, List.headD_cons, List.tail_cons]
        change @MatchNRes.rec (fun _ => Bool) false k
            (@Bool.rec (fun _ => MatchNRes) MatchNRes.fail (matchN1Iter n as ss)
              (Nat.beq s.toFin.val a.toFin.val)) = _
        rw [← bv8_nat_beq_eq s a]
        cases hbeq : Nat.beq s.toFin.val a.toFin.val
        · rfl
        · dsimp only
          refine dataAtomRealizesBytes_matchN1Iter atom pl base n fuel (off + 1) as ss k
            (by omega) (by omega) (by simp at har; omega) (by simp at hsr; omega)
            (fun q hq1 hq2 => hnone q (by omega) (by omega)) ?_
          simpa [Nat.add_assoc, Nat.add_comm 1 n, Nat.succ_sub_succ] using hk

/-- Peel 4 bytes from `sr`, verify they equal `Arm64.leBytes32 w` via a single `Nat.beq`,
    and pass the remaining tail `sr4` to `k`. -/
@[expose] def matchLE32AndCont (wVal : Nat) (sr : List (BitVec 8))
    (k : List (BitVec 8) → Bool) : Bool :=
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b0 r1 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b1 r2 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b2 r3 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b3 sr4 _ =>
    @Bool.rec (fun _ => Bool) false (k sr4)
      (Nat.beq
        (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * b3.toFin.val)))
        wVal))
  r3) r2) r1) sr

/-- Peel 8 bytes from `sr`, verify they equal `Arm64.leBytes64 w` via a single `Nat.beq`,
    and pass the remaining tail `sr8` to `k`. -/
@[expose] def matchLE64AndCont (wVal : Nat) (sr : List (BitVec 8))
    (k : List (BitVec 8) → Bool) : Bool :=
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b0 r1 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b1 r2 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b2 r3 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b3 r4 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b4 r5 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b5 r6 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b6 r7 _ =>
  @List.rec (BitVec 8) (fun _ => Bool) false (fun b7 sr8 _ =>
    @Bool.rec (fun _ => Bool) false (k sr8)
      (Nat.beq
        (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * (b3.toFin.val +
         256 * (b4.toFin.val + 256 * (b5.toFin.val + 256 * (b6.toFin.val + 256 * b7.toFin.val)))))))
        wVal))
  r7) r6) r5) r4) r3) r2) r1) sr

private theorem matchLE32AndCont_eq (w : BitVec 32) (sr : List (BitVec 8))
    (k : List (BitVec 8) → Bool) :
    matchLE32AndCont w.toFin.val sr k =
      ((sr.take 4 == Arm64.leBytes32 w) && k (sr.drop 4)) := by
  rcases sr with _ | ⟨b0, _ | ⟨b1, _ | ⟨b2, _ | ⟨b3, sr4⟩⟩⟩⟩
  · rfl
  · simp [matchLE32AndCont, Arm64.leBytes32]
  · simp [matchLE32AndCont, Arm64.leBytes32]
  · simp [matchLE32AndCont, Arm64.leBytes32]
  · change @Bool.rec (fun _ => Bool) false (k sr4)
        (Nat.beq (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * b3.toFin.val)))
          w.toFin.val) =
      (([b0, b1, b2, b3] == Arm64.leBytes32 w) && k sr4)
    have hEq :
        Nat.beq (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * b3.toFin.val)))
          w.toFin.val =
        ([b0, b1, b2, b3] == Arm64.leBytes32 w) := by
      rw [Bool.eq_iff_iff]
      simp only [Nat.beq_eq, beq_iff_eq, Arm64.leBytes32, List.cons.injEq, and_true,
        BitVec.val_toFin, BitVec.toNat_eq, BitVec.extractLsb', BitVec.toNat_ofNat,
        Nat.shiftRight_eq_div_pow]
      have h0 := b0.isLt; have h1 := b1.isLt; have h2 := b2.isLt; have h3 := b3.isLt
      have hw := w.isLt
      omega
    rw [hEq]
    exact bool_rec_false_eq_and _ _

private theorem matchLE64AndCont_eq (w : BitVec 64) (sr : List (BitVec 8))
    (k : List (BitVec 8) → Bool) :
    matchLE64AndCont w.toFin.val sr k =
      ((sr.take 8 == Arm64.leBytes64 w) && k (sr.drop 8)) := by
  rcases sr with
    _ | ⟨b0, _ | ⟨b1, _ | ⟨b2, _ | ⟨b3, _ | ⟨b4, _ | ⟨b5, _ | ⟨b6, _ | ⟨b7, sr8⟩⟩⟩⟩⟩⟩⟩⟩
  · rfl
  · simp [matchLE64AndCont, Arm64.leBytes64]
  · simp [matchLE64AndCont, Arm64.leBytes64]
  · simp [matchLE64AndCont, Arm64.leBytes64]
  · simp [matchLE64AndCont, Arm64.leBytes64]
  · simp [matchLE64AndCont, Arm64.leBytes64]
  · simp [matchLE64AndCont, Arm64.leBytes64]
  · simp [matchLE64AndCont, Arm64.leBytes64]
  · change @Bool.rec (fun _ => Bool) false (k sr8)
        (Nat.beq
          (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * (b3.toFin.val +
           256 * (b4.toFin.val + 256 * (b5.toFin.val + 256 * (b6.toFin.val + 256 * b7.toFin.val)))))))
          w.toFin.val) =
      (([b0, b1, b2, b3, b4, b5, b6, b7] == Arm64.leBytes64 w) && k sr8)
    have hEq :
        Nat.beq
          (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * (b3.toFin.val +
           256 * (b4.toFin.val + 256 * (b5.toFin.val + 256 * (b6.toFin.val + 256 * b7.toFin.val)))))))
          w.toFin.val =
        ([b0, b1, b2, b3, b4, b5, b6, b7] == Arm64.leBytes64 w) := by
      rw [Bool.eq_iff_iff]
      simp only [Nat.beq_eq, beq_iff_eq, Arm64.leBytes64, List.cons.injEq, and_true,
        BitVec.val_toFin, BitVec.toNat_eq, BitVec.extractLsb', BitVec.toNat_ofNat,
        Nat.shiftRight_eq_div_pow]
      have h0 := b0.isLt; have h1 := b1.isLt; have h2 := b2.isLt; have h3 := b3.isLt
      have h4 := b4.isLt; have h5 := b5.isLt; have h6 := b6.isLt; have h7 := b7.isLt
      have hw := w.isLt
      omega
    rw [hEq]
    exact bool_rec_false_eq_and _ _

/-- Specification baseline and tail fallback beyond 16M relocations for sorted-relocation
    `O(|atom| + |relocs|)` data-byte verification. -/
@[expose] def fastDataBytesSortedRaw (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64) :
    List RelocSite → Nat → List (BitVec 8) → List (BitVec 8) → Bool :=
  @List.rec RelocSite (fun _ => Nat → List (BitVec 8) → List (BitVec 8) → Bool)
    (fun _ ar sr => (fastMatchBytes sr ar).isSome)
    (fun r _ ih off ar sr =>
      withNat r.offset fun roff =>
      @Bool.rec (fun _ => Bool)
        (@Bool.rec (fun _ => Bool)
          (withNat (roff - off) fun gap =>
           @MatchNRes.rec (fun _ => Bool) false
             (fun ar' sr' =>
               match r.kind with
               | .abs64 =>
                 @Bool.rec (fun _ => Bool) false
                   (withNat (pl.resolveTarget r.target r.addend).toFin.val fun tv =>
                    matchLE64AndCont tv sr' fun sr8 =>
                    withList (drop8B ar') fun ar8 =>
                    withNat (roff + 8) fun off8 =>
                    ih off8 ar8 sr8)
                   (Nat.ble (roff + 8) atomSize)
               | .abs32 =>
                 @Bool.rec (fun _ => Bool) false
                   (withNat ((pl.resolveTarget r.target r.addend).toFin.val % 4294967296) fun tv =>
                    matchLE32AndCont tv sr' fun sr4 =>
                    withList (drop4B ar') fun ar4 =>
                    withNat (roff + 4) fun off4 =>
                    ih off4 ar4 sr4)
                   (Nat.ble (roff + 4) atomSize)
               | .prel32 =>
                 @Bool.rec (fun _ => Bool) false
                   (withBV64 (pl.resolveTarget r.target r.addend) fun t =>
                    withBV64 (base + BitVec.ofNat 64 roff) fun pc =>
                    @Bool.rec (fun _ => Bool) false
                      (withNat ((t - pc).setWidth 32).toFin.val fun tv =>
                       matchLE32AndCont tv sr' fun sr4 =>
                       withList (drop4B ar') fun ar4 =>
                       withNat (roff + 4) fun off4 =>
                       ih off4 ar4 sr4)
                      (prel32InRangeBV pc t))
                   (Nat.ble (roff + 4) atomSize)
               | _ => false)
             (fastMatchN gap ar sr))
          ((fastMatchBytes sr ar).isSome)
          (Nat.ble atomSize roff))
        (ih off ar sr)
        (Nat.blt roff off))

private theorem fastDataBytesSortedRaw_eq (atom : ObjDataAtom) (pl : LinkPlacement) (base : BitVec 64) :
    ∀ (cur : List RelocSite) (fuel off : Nat) (ar sr : List (BitVec 8)),
      relocsNonDec cur = true →
      (∀ q, off ≤ q → relocSiteAt cur q = relocSiteAt atom.relocs q) →
      off ≤ atom.size →
      atom.size - off ≤ fuel →
      ar.length = atom.size - off →
      sr.length = atom.size - off →
      fastDataBytesSortedRaw atom.size pl base cur off ar sr =
        dataAtomRealizesBytes atom pl base fuel off ar sr
  | [], fuel, off, ar, sr, _, hcur, hoff, hfuel, har, hsr => by
    change (fastMatchBytes sr ar).isSome = dataAtomRealizesBytes atom pl base fuel off ar sr
    rw [fastMatchBytes_isSome_eq_beq (by omega),
        dataAtomRealizesBytes_no_relocs_from atom pl base (atom.size - off) fuel off ar sr
          (by omega) hfuel har hsr (fun q hq _ => (hcur q hq).symm)]
  | r :: rest, fuel, off, ar, sr, hnd, hcur, hoff, hfuel, har, hsr => by
    have hnd_rest : relocsNonDec rest = true := relocsNonDec_tail hnd
    change withNat r.offset (fun roff =>
      @Bool.rec (fun _ => Bool)
        (@Bool.rec (fun _ => Bool)
          (withNat (roff - off) fun gap =>
           @MatchNRes.rec (fun _ => Bool) false
             (fun ar' sr' =>
               match r.kind with
               | .abs64 =>
                 @Bool.rec (fun _ => Bool) false
                   (withNat (pl.resolveTarget r.target r.addend).toFin.val fun tv =>
                    matchLE64AndCont tv sr' fun sr8 =>
                    withList (drop8B ar') fun ar8 =>
                    withNat (roff + 8) fun off8 =>
                    fastDataBytesSortedRaw atom.size pl base rest off8 ar8 sr8)
                   (Nat.ble (roff + 8) atom.size)
               | .abs32 =>
                 @Bool.rec (fun _ => Bool) false
                   (withNat ((pl.resolveTarget r.target r.addend).toFin.val % 4294967296) fun tv =>
                    matchLE32AndCont tv sr' fun sr4 =>
                    withList (drop4B ar') fun ar4 =>
                    withNat (roff + 4) fun off4 =>
                    fastDataBytesSortedRaw atom.size pl base rest off4 ar4 sr4)
                   (Nat.ble (roff + 4) atom.size)
               | .prel32 =>
                 @Bool.rec (fun _ => Bool) false
                   (withBV64 (pl.resolveTarget r.target r.addend) fun t =>
                    withBV64 (base + BitVec.ofNat 64 roff) fun pc =>
                    @Bool.rec (fun _ => Bool) false
                      (withNat ((t - pc).setWidth 32).toFin.val fun tv =>
                       matchLE32AndCont tv sr' fun sr4 =>
                       withList (drop4B ar') fun ar4 =>
                       withNat (roff + 4) fun off4 =>
                       fastDataBytesSortedRaw atom.size pl base rest off4 ar4 sr4)
                      (prel32InRangeBV pc t))
                   (Nat.ble (roff + 4) atom.size)
               | _ => false)
             (fastMatchN gap ar sr))
          ((fastMatchBytes sr ar).isSome)
          (Nat.ble atom.size roff))
        (fastDataBytesSortedRaw atom.size pl base rest off ar sr)
        (Nat.blt roff off)) = _
    rw [withNat_eq]
    cases hlt : Nat.blt r.offset off
    · dsimp only
      have hge_off : off ≤ r.offset := Nat.not_lt.mp fun hc => by
        rw [nat_blt_eq_true_of_lt hc] at hlt; cases hlt
      cases hge_sz : Nat.ble atom.size r.offset
      · dsimp only
        have hlt_sz : r.offset < atom.size := Nat.lt_of_not_le fun hc => by
          rw [Nat.ble_eq_true_of_le hc] at hge_sz; cases hge_sz
        rw [withNat_eq, fastMatchN_eq]
        refine dataAtomRealizesBytes_matchN1Iter atom pl base (r.offset - off) fuel off ar sr _
          (by omega) (by omega) (by omega) (by omega) ?_ ?_
        · intro q hq1 hq2
          rw [← hcur q hq1]
          exact relocSiteAt_eq_none_of_lt_head hnd (by omega)
        · have hsub : off + (r.offset - off) = r.offset := by omega
          rw [hsub]
          have hfuel_pos : 1 ≤ fuel - (r.offset - off) := by omega
          obtain ⟨fuel', hfuel'⟩ : ∃ fuel', fuel - (r.offset - off) = fuel' + 1 :=
            ⟨fuel - (r.offset - off) - 1, by omega⟩
          rw [hfuel']
          have hnotge : ¬(r.offset ≥ atom.size) := by omega
          have hreloc : relocSiteAt atom.relocs r.offset = some r := by
            rw [← hcur r.offset hge_off]
            simp [relocSiteAt]
          simp only [dataAtomRealizesBytes, hnotge, ↓reduceIte, hreloc]
          have hrest_cur : ∀ q, r.offset < q → relocSiteAt rest q = relocSiteAt atom.relocs q := by
            intro q hq
            have hne : (r.offset == q) = false := beq_eq_false_iff_ne.mpr (by omega)
            have hq' := hcur q (by omega)
            simp only [relocSiteAt, List.find?_cons, hne] at hq'
            exact hq'
          cases hk : r.kind <;> dsimp only
          all_goals
            try rfl
          · -- prel32
            cases hle4 : Nat.ble (r.offset + 4) atom.size
            · have hnot4 : ¬(r.offset + 4 ≤ atom.size) := fun hc => by
                rw [Nat.ble_eq_true_of_le hc] at hle4; cases hle4
              simp [hnot4]
            · have h4 : r.offset + 4 ≤ atom.size := Nat.le_of_ble_eq_true hle4
              simp only [h4, decide_true, Bool.true_and, withBV64_eq, withNat_eq, withList_eq,
                drop4B_eq_drop]
              cases prel32InRangeBV (base + BitVec.ofNat 64 r.offset)
                  (pl.resolveTarget r.target r.addend)
              · rfl
              · dsimp only
                rw [matchLE32AndCont_eq, Bool.true_and]
                congr 1
                exact fastDataBytesSortedRaw_eq atom pl base rest fuel' (r.offset + 4) _ _ hnd_rest
                  (fun q hq => hrest_cur q (by omega)) (by omega) (by omega)
                  (by simp [List.length_drop]; omega) (by simp [List.length_drop]; omega)
          · -- abs64
            cases hle8 : Nat.ble (r.offset + 8) atom.size
            · have hnot8 : ¬(r.offset + 8 ≤ atom.size) := fun hc => by
                rw [Nat.ble_eq_true_of_le hc] at hle8; cases hle8
              simp [hnot8]
            · have h8 : r.offset + 8 ≤ atom.size := Nat.le_of_ble_eq_true hle8
              simp only [h8, decide_true, Bool.true_and, withNat_eq, withList_eq, drop8B_eq_drop]
              rw [matchLE64AndCont_eq]
              congr 1
              exact fastDataBytesSortedRaw_eq atom pl base rest fuel' (r.offset + 8) _ _ hnd_rest
                (fun q hq => hrest_cur q (by omega)) (by omega) (by omega)
                (by simp [List.length_drop]; omega) (by simp [List.length_drop]; omega)
          · -- abs32
            cases hle4 : Nat.ble (r.offset + 4) atom.size
            · have hnot4 : ¬(r.offset + 4 ≤ atom.size) := fun hc => by
                rw [Nat.ble_eq_true_of_le hc] at hle4; cases hle4
              simp [hnot4]
            · have h4 : r.offset + 4 ≤ atom.size := Nat.le_of_ble_eq_true hle4
              have hmod : (pl.resolveTarget r.target r.addend).toFin.val % 4294967296 =
                  ((pl.resolveTarget r.target r.addend).setWidth 32).toFin.val := by
                simp [BitVec.val_toFin]
              simp only [h4, decide_true, Bool.true_and, withNat_eq, withList_eq, drop4B_eq_drop,
                hmod]
              rw [matchLE32AndCont_eq]
              congr 1
              exact fastDataBytesSortedRaw_eq atom pl base rest fuel' (r.offset + 4) _ _ hnd_rest
                (fun q hq => hrest_cur q (by omega)) (by omega) (by omega)
                (by simp [List.length_drop]; omega) (by simp [List.length_drop]; omega)
      · dsimp only
        have hsz_le : atom.size ≤ r.offset := Nat.le_of_ble_eq_true hge_sz
        rw [fastMatchBytes_isSome_eq_beq (by omega),
            dataAtomRealizesBytes_no_relocs_from atom pl base (atom.size - off) fuel off ar sr
              (by omega) hfuel har hsr ?_]
        intro q hq1 hq2
        rw [← hcur q hq1]
        exact relocSiteAt_eq_none_of_lt_head hnd (by omega)
    · dsimp only
      have hrlt : r.offset < off := nat_lt_of_blt_eq_true hlt
      refine fastDataBytesSortedRaw_eq atom pl base rest fuel off ar sr hnd_rest ?_ hoff hfuel har hsr
      intro q hq
      have hne : (r.offset == q) = false := beq_eq_false_iff_ne.mpr (by omega)
      have hq' := hcur q hq
      simp only [relocSiteAt, List.find?_cons, hne] at hq'
      exact hq'

/-- Step result for block-strided sorted-relocation data verification (`O(log |relocs|)` kernel
    stack depth). -/
inductive DataRelocRes where
  | fail
  | done
  | more (cur : List RelocSite) (off : Nat) (ar sr : List (BitVec 8))

@[expose] def matchLE32AndContRes (wVal : Nat) (sr : List (BitVec 8))
    (k : List (BitVec 8) → DataRelocRes) : DataRelocRes :=
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b0 r1 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b1 r2 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b2 r3 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b3 sr4 _ =>
    @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail (k sr4)
      (Nat.beq
        (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * b3.toFin.val)))
        wVal))
  r3) r2) r1) sr

@[expose] def matchLE64AndContRes (wVal : Nat) (sr : List (BitVec 8))
    (k : List (BitVec 8) → DataRelocRes) : DataRelocRes :=
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b0 r1 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b1 r2 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b2 r3 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b3 r4 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b4 r5 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b5 r6 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b6 r7 _ =>
  @List.rec (BitVec 8) (fun _ => DataRelocRes) DataRelocRes.fail (fun b7 sr8 _ =>
    @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail (k sr8)
      (Nat.beq
        (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * (b3.toFin.val +
         256 * (b4.toFin.val + 256 * (b5.toFin.val + 256 * (b6.toFin.val + 256 * b7.toFin.val)))))))
        wVal))
  r7) r6) r5) r4) r3) r2) r1) sr

@[expose] def fastDataRelocStep1 (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64)
    (cur : List RelocSite) (off : Nat) (ar sr : List (BitVec 8)) : DataRelocRes :=
  @List.rec RelocSite (fun _ => DataRelocRes)
    (@Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail DataRelocRes.done
      (fastMatchBytes sr ar).isSome)
    (fun r rest _ =>
      withNat r.offset fun roff =>
      @Bool.rec (fun _ => DataRelocRes)
        (@Bool.rec (fun _ => DataRelocRes)
          (withNat (roff - off) fun gap =>
           @MatchNRes.rec (fun _ => DataRelocRes) DataRelocRes.fail
             (fun ar' sr' =>
               match r.kind with
               | .abs64 =>
                 @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                   (withNat (pl.resolveTarget r.target r.addend).toFin.val fun tv =>
                    matchLE64AndContRes tv sr' fun sr8 =>
                    withList (drop8B ar') fun ar8 =>
                    withNat (roff + 8) fun off8 =>
                    DataRelocRes.more rest off8 ar8 sr8)
                   (Nat.ble (roff + 8) atomSize)
               | .abs32 =>
                 @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                   (withNat ((pl.resolveTarget r.target r.addend).toFin.val % 4294967296) fun tv =>
                    matchLE32AndContRes tv sr' fun sr4 =>
                    withList (drop4B ar') fun ar4 =>
                    withNat (roff + 4) fun off4 =>
                    DataRelocRes.more rest off4 ar4 sr4)
                   (Nat.ble (roff + 4) atomSize)
               | .prel32 =>
                 @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                   (withBV64 (pl.resolveTarget r.target r.addend) fun t =>
                    withBV64 (base + BitVec.ofNat 64 roff) fun pc =>
                    @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                      (withNat ((t - pc).setWidth 32).toFin.val fun tv =>
                       matchLE32AndContRes tv sr' fun sr4 =>
                       withList (drop4B ar') fun ar4 =>
                       withNat (roff + 4) fun off4 =>
                       DataRelocRes.more rest off4 ar4 sr4)
                      (prel32InRangeBV pc t))
                   (Nat.ble (roff + 4) atomSize)
               | _ => DataRelocRes.fail)
             (fastMatchN gap ar sr))
          (@Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail DataRelocRes.done
            (fastMatchBytes sr ar).isSome)
          (Nat.ble atomSize roff))
        (DataRelocRes.more rest off ar sr)
        (Nat.blt roff off))
    cur

@[expose] def pairDataReloc
    (step : List RelocSite → Nat → List (BitVec 8) → List (BitVec 8) → DataRelocRes)
    (cur : List RelocSite) (off : Nat) (ar sr : List (BitVec 8)) : DataRelocRes :=
  @DataRelocRes.rec (fun _ => DataRelocRes)
    DataRelocRes.fail
    DataRelocRes.done
    (fun cur' off' ar' sr' => step cur' off' ar' sr')
    (step cur off ar sr)

@[expose] def dataReloc2     (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (fastDataRelocStep1 a p b) c o ar sr
@[expose] def dataReloc4     (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc2 a p b) c o ar sr
@[expose] def dataReloc8     (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc4 a p b) c o ar sr
@[expose] def dataReloc16    (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc8 a p b) c o ar sr
@[expose] def dataReloc32    (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc16 a p b) c o ar sr
@[expose] def dataReloc64    (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc32 a p b) c o ar sr
@[expose] def dataReloc128   (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc64 a p b) c o ar sr
@[expose] def dataReloc256   (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc128 a p b) c o ar sr
@[expose] def dataReloc512   (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc256 a p b) c o ar sr
@[expose] def dataReloc1024  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc512 a p b) c o ar sr
@[expose] def dataReloc2048  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc1024 a p b) c o ar sr
@[expose] def dataReloc4096  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc2048 a p b) c o ar sr
@[expose] def dataReloc8192  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc4096 a p b) c o ar sr
@[expose] def dataReloc16384 (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc8192 a p b) c o ar sr
@[expose] def dataReloc32768 (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc16384 a p b) c o ar sr
@[expose] def dataReloc65536 (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : DataRelocRes := pairDataReloc (dataReloc32768 a p b) c o ar sr

@[expose] def iterDataReloc
    (step : List RelocSite → Nat → List (BitVec 8) → List (BitVec 8) → DataRelocRes) :
    Nat → List RelocSite → Nat → List (BitVec 8) → List (BitVec 8) → DataRelocRes :=
  @Nat.rec (fun _ => List RelocSite → Nat → List (BitVec 8) → List (BitVec 8) → DataRelocRes)
    (fun cur off ar sr => DataRelocRes.more cur off ar sr)
    (fun _ ih cur off ar sr =>
      @DataRelocRes.rec (fun _ => DataRelocRes)
        DataRelocRes.fail
        DataRelocRes.done
        (fun cur' off' ar' sr' => ih cur' off' ar' sr')
        (step cur off ar sr))

/-- Bounded-depth block-strided `O(|atom| + |relocs|)` sorted-relocation data-byte verifier
    (`O(log |relocs| + log |atom|)` C++ kernel stack depth up to 16M relocations, tiered
    `16 / 256 / 4096 / 65536 × 256` so small relocation tables stay shallow). -/
@[expose] def fastDataBytesSorted (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64)
    (relocs : List RelocSite) (off : Nat) (ar sr : List (BitVec 8)) : Bool :=
  @DataRelocRes.rec (fun _ => Bool) false true
    (fun cur' off' ar' sr' => fastDataBytesSortedRaw atomSize pl base cur' off' ar' sr')
    (@DataRelocRes.rec (fun _ => DataRelocRes) DataRelocRes.fail DataRelocRes.done
      (fun cur1 off1 ar1 sr1 =>
        @DataRelocRes.rec (fun _ => DataRelocRes) DataRelocRes.fail DataRelocRes.done
          (fun cur2 off2 ar2 sr2 =>
            @DataRelocRes.rec (fun _ => DataRelocRes) DataRelocRes.fail DataRelocRes.done
              (fun cur3 off3 ar3 sr3 =>
                iterDataReloc (dataReloc65536 atomSize pl base) 256 cur3 off3 ar3 sr3)
              (dataReloc4096 atomSize pl base cur2 off2 ar2 sr2))
          (dataReloc256 atomSize pl base cur1 off1 ar1 sr1))
      (dataReloc16 atomSize pl base relocs off ar sr))

private def finishDataReloc (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64)
    (res : DataRelocRes) : Bool :=
  @DataRelocRes.rec (fun _ => Bool) false true
    (fun cur off ar sr => fastDataBytesSortedRaw atomSize pl base cur off ar sr) res

private theorem mapFail_matchLE32 (f : DataRelocRes → Bool) (hf : f DataRelocRes.fail = false)
    (wVal : Nat) (sr : List (BitVec 8)) (k : List (BitVec 8) → DataRelocRes) :
    f (matchLE32AndContRes wVal sr k) = matchLE32AndCont wVal sr (fun sr4 => f (k sr4)) := by
  rcases sr with _ | ⟨b0, _ | ⟨b1, _ | ⟨b2, _ | ⟨b3, sr4⟩⟩⟩⟩
  · exact hf
  · exact hf
  · exact hf
  · exact hf
  · unfold matchLE32AndContRes matchLE32AndCont
    dsimp only
    cases Nat.beq (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * b3.toFin.val))) wVal
    · exact hf
    · rfl

private theorem mapFail_matchLE64 (f : DataRelocRes → Bool) (hf : f DataRelocRes.fail = false)
    (wVal : Nat) (sr : List (BitVec 8)) (k : List (BitVec 8) → DataRelocRes) :
    f (matchLE64AndContRes wVal sr k) = matchLE64AndCont wVal sr (fun sr8 => f (k sr8)) := by
  rcases sr with
    _ | ⟨b0, _ | ⟨b1, _ | ⟨b2, _ | ⟨b3, _ | ⟨b4, _ | ⟨b5, _ | ⟨b6, _ | ⟨b7, sr8⟩⟩⟩⟩⟩⟩⟩⟩
  · exact hf
  · exact hf
  · exact hf
  · exact hf
  · exact hf
  · exact hf
  · exact hf
  · exact hf
  · unfold matchLE64AndContRes matchLE64AndCont
    dsimp only
    cases Nat.beq
      (b0.toFin.val + 256 * (b1.toFin.val + 256 * (b2.toFin.val + 256 * (b3.toFin.val +
       256 * (b4.toFin.val + 256 * (b5.toFin.val + 256 * (b6.toFin.val + 256 * b7.toFin.val)))))))
      wVal
    · exact hf
    · rfl

private theorem mapRes_bool (f : DataRelocRes → Bool) (a b : DataRelocRes) (c : Bool) :
    f (@Bool.rec (fun _ => DataRelocRes) a b c) = @Bool.rec (fun _ => Bool) (f a) (f b) c := by
  cases c <;> rfl

private theorem mapRes_matchN (f : DataRelocRes → Bool) (hf : f DataRelocRes.fail = false)
    (k : List (BitVec 8) → List (BitVec 8) → DataRelocRes) (m : MatchNRes) :
    f (@MatchNRes.rec (fun _ => DataRelocRes) DataRelocRes.fail k m) =
      @MatchNRes.rec (fun _ => Bool) false (fun a r => f (k a r)) m := by
  cases m with
  | fail => exact hf
  | ok _ _ => rfl

private theorem fastDataRelocStep1_finish (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64)
    (cur : List RelocSite) (off : Nat) (ar sr : List (BitVec 8)) :
    finishDataReloc atomSize pl base (fastDataRelocStep1 atomSize pl base cur off ar sr) =
      fastDataBytesSortedRaw atomSize pl base cur off ar sr := by
  let f := finishDataReloc atomSize pl base
  have hf_fail : f DataRelocRes.fail = false := rfl
  have hf_done : f DataRelocRes.done = true := rfl
  cases cur with
  | nil =>
    change f (@Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail DataRelocRes.done
      (fastMatchBytes sr ar).isSome) = (fastMatchBytes sr ar).isSome
    rw [mapRes_bool f, hf_fail, hf_done]
    cases (fastMatchBytes sr ar).isSome <;> rfl
  | cons r rest =>
    change f (withNat r.offset fun roff =>
      @Bool.rec (fun _ => DataRelocRes)
        (@Bool.rec (fun _ => DataRelocRes)
          (withNat (roff - off) fun gap =>
           @MatchNRes.rec (fun _ => DataRelocRes) DataRelocRes.fail
             (fun ar' sr' =>
               match r.kind with
               | .abs64 =>
                 @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                   (withNat (pl.resolveTarget r.target r.addend).toFin.val fun tv =>
                    matchLE64AndContRes tv sr' fun sr8 =>
                    withList (drop8B ar') fun ar8 =>
                    withNat (roff + 8) fun off8 =>
                    DataRelocRes.more rest off8 ar8 sr8)
                   (Nat.ble (roff + 8) atomSize)
               | .abs32 =>
                 @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                   (withNat ((pl.resolveTarget r.target r.addend).toFin.val % 4294967296) fun tv =>
                    matchLE32AndContRes tv sr' fun sr4 =>
                    withList (drop4B ar') fun ar4 =>
                    withNat (roff + 4) fun off4 =>
                    DataRelocRes.more rest off4 ar4 sr4)
                   (Nat.ble (roff + 4) atomSize)
               | .prel32 =>
                 @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                   (withBV64 (pl.resolveTarget r.target r.addend) fun t =>
                    withBV64 (base + BitVec.ofNat 64 roff) fun pc =>
                    @Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail
                      (withNat ((t - pc).setWidth 32).toFin.val fun tv =>
                       matchLE32AndContRes tv sr' fun sr4 =>
                       withList (drop4B ar') fun ar4 =>
                       withNat (roff + 4) fun off4 =>
                       DataRelocRes.more rest off4 ar4 sr4)
                      (prel32InRangeBV pc t))
                   (Nat.ble (roff + 4) atomSize)
               | _ => DataRelocRes.fail)
             (fastMatchN gap ar sr))
          (@Bool.rec (fun _ => DataRelocRes) DataRelocRes.fail DataRelocRes.done
            (fastMatchBytes sr ar).isSome)
          (Nat.ble atomSize roff))
        (DataRelocRes.more rest off ar sr)
        (Nat.blt roff off)) =
      withNat r.offset (fun roff =>
        @Bool.rec (fun _ => Bool)
          (@Bool.rec (fun _ => Bool)
            (withNat (roff - off) fun gap =>
             @MatchNRes.rec (fun _ => Bool) false
               (fun ar' sr' =>
                 match r.kind with
                 | .abs64 =>
                   @Bool.rec (fun _ => Bool) false
                     (withNat (pl.resolveTarget r.target r.addend).toFin.val fun tv =>
                      matchLE64AndCont tv sr' fun sr8 =>
                      withList (drop8B ar') fun ar8 =>
                      withNat (roff + 8) fun off8 =>
                      f (DataRelocRes.more rest off8 ar8 sr8))
                     (Nat.ble (roff + 8) atomSize)
                 | .abs32 =>
                   @Bool.rec (fun _ => Bool) false
                     (withNat ((pl.resolveTarget r.target r.addend).toFin.val % 4294967296) fun tv =>
                      matchLE32AndCont tv sr' fun sr4 =>
                      withList (drop4B ar') fun ar4 =>
                      withNat (roff + 4) fun off4 =>
                      f (DataRelocRes.more rest off4 ar4 sr4))
                     (Nat.ble (roff + 4) atomSize)
                 | .prel32 =>
                   @Bool.rec (fun _ => Bool) false
                     (withBV64 (pl.resolveTarget r.target r.addend) fun t =>
                      withBV64 (base + BitVec.ofNat 64 roff) fun pc =>
                      @Bool.rec (fun _ => Bool) false
                        (withNat ((t - pc).setWidth 32).toFin.val fun tv =>
                         matchLE32AndCont tv sr' fun sr4 =>
                         withList (drop4B ar') fun ar4 =>
                         withNat (roff + 4) fun off4 =>
                         f (DataRelocRes.more rest off4 ar4 sr4))
                        (prel32InRangeBV pc t))
                     (Nat.ble (roff + 4) atomSize)
                 | _ => false)
               (fastMatchN gap ar sr))
            ((fastMatchBytes sr ar).isSome)
            (Nat.ble atomSize roff))
          (f (DataRelocRes.more rest off ar sr))
          (Nat.blt roff off))
    rw [withNat_eq, withNat_eq, mapRes_bool f]
    congr 1
    rw [mapRes_bool f]
    congr 1
    · rw [mapRes_matchN f hf_fail]
      congr 1
      funext ar' sr'
      cases r.kind <;> dsimp only
      all_goals try exact hf_fail
      · -- prel32
        rw [mapRes_bool f, hf_fail]
        congr 1
        simp only [withBV64_eq]
        rw [mapRes_bool f, hf_fail]
        congr 1
        simp only [withNat_eq]
        rw [mapFail_matchLE32 f hf_fail]
        congr 1; funext sr4
        simp only [withList_eq]
      · -- abs64
        rw [mapRes_bool f, hf_fail]
        congr 1
        simp only [withNat_eq]
        rw [mapFail_matchLE64 f hf_fail]
        congr 1; funext sr8
        simp only [withList_eq]
      · -- abs32
        rw [mapRes_bool f, hf_fail]
        congr 1
        simp only [withNat_eq]
        rw [mapFail_matchLE32 f hf_fail]
        congr 1; funext sr4
        simp only [withList_eq]
    · rw [mapRes_bool f, hf_fail, hf_done]
      cases (fastMatchBytes sr ar).isSome <;> rfl

private theorem pairDataReloc_finish {atomSize : Nat} {pl : LinkPlacement} {base : BitVec 64}
    {step : List RelocSite → Nat → List (BitVec 8) → List (BitVec 8) → DataRelocRes}
    (hstep : ∀ c o ar sr, finishDataReloc atomSize pl base (step c o ar sr) =
      fastDataBytesSortedRaw atomSize pl base c o ar sr)
    (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) :
    finishDataReloc atomSize pl base (pairDataReloc step c o ar sr) =
      fastDataBytesSortedRaw atomSize pl base c o ar sr := by
  unfold pairDataReloc
  have h1 := hstep c o ar sr
  cases hs : step c o ar sr with
  | fail => simpa [hs, finishDataReloc] using h1
  | done => simpa [hs, finishDataReloc] using h1
  | more c' o' ar' sr' =>
    rw [hs] at h1
    exact (hstep c' o' ar' sr').trans h1

private theorem dataReloc2_finish     (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc2 a p b c o ar sr)     = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (fastDataRelocStep1_finish a p b) c o ar sr
private theorem dataReloc4_finish     (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc4 a p b c o ar sr)     = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc2_finish a p b) c o ar sr
private theorem dataReloc8_finish     (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc8 a p b c o ar sr)     = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc4_finish a p b) c o ar sr
private theorem dataReloc16_finish    (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc16 a p b c o ar sr)    = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc8_finish a p b) c o ar sr
private theorem dataReloc32_finish    (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc32 a p b c o ar sr)    = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc16_finish a p b) c o ar sr
private theorem dataReloc64_finish    (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc64 a p b c o ar sr)    = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc32_finish a p b) c o ar sr
private theorem dataReloc128_finish   (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc128 a p b c o ar sr)   = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc64_finish a p b) c o ar sr
private theorem dataReloc256_finish   (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc256 a p b c o ar sr)   = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc128_finish a p b) c o ar sr
private theorem dataReloc512_finish   (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc512 a p b c o ar sr)   = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc256_finish a p b) c o ar sr
private theorem dataReloc1024_finish  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc1024 a p b c o ar sr)  = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc512_finish a p b) c o ar sr
private theorem dataReloc2048_finish  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc2048 a p b c o ar sr)  = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc1024_finish a p b) c o ar sr
private theorem dataReloc4096_finish  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc4096 a p b c o ar sr)  = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc2048_finish a p b) c o ar sr
private theorem dataReloc8192_finish  (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc8192 a p b c o ar sr)  = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc4096_finish a p b) c o ar sr
private theorem dataReloc16384_finish (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc16384 a p b c o ar sr) = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc8192_finish a p b) c o ar sr
private theorem dataReloc32768_finish (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc32768 a p b c o ar sr) = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc16384_finish a p b) c o ar sr
private theorem dataReloc65536_finish (a : Nat) (p : LinkPlacement) (b : BitVec 64) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)) : finishDataReloc a p b (dataReloc65536 a p b c o ar sr) = fastDataBytesSortedRaw a p b c o ar sr := pairDataReloc_finish (dataReloc32768_finish a p b) c o ar sr

private theorem iterDataReloc_finish {atomSize : Nat} {pl : LinkPlacement} {base : BitVec 64}
    {step : List RelocSite → Nat → List (BitVec 8) → List (BitVec 8) → DataRelocRes}
    (hstep : ∀ c o ar sr, finishDataReloc atomSize pl base (step c o ar sr) =
      fastDataBytesSortedRaw atomSize pl base c o ar sr) :
    ∀ (n : Nat) (c : List RelocSite) (o : Nat) (ar sr : List (BitVec 8)),
      finishDataReloc atomSize pl base (iterDataReloc step n c o ar sr) =
        fastDataBytesSortedRaw atomSize pl base c o ar sr
  | 0, _, _, _, _ => rfl
  | n + 1, c, o, ar, sr => by
    change finishDataReloc atomSize pl base (@DataRelocRes.rec (fun _ => DataRelocRes)
      DataRelocRes.fail DataRelocRes.done
      (fun c' o' ar' sr' => iterDataReloc step n c' o' ar' sr') (step c o ar sr)) =
      fastDataBytesSortedRaw atomSize pl base c o ar sr
    have h1 := hstep c o ar sr
    cases hs : step c o ar sr with
    | fail => simpa [hs, finishDataReloc] using h1
    | done => simpa [hs, finishDataReloc] using h1
    | more c' o' ar' sr' =>
      rw [hs] at h1
      exact (iterDataReloc_finish hstep n c' o' ar' sr').trans h1

private theorem fastDataBytesSorted_eq_raw (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64)
    (relocs : List RelocSite) (off : Nat) (ar sr : List (BitVec 8)) :
    fastDataBytesSorted atomSize pl base relocs off ar sr =
      fastDataBytesSortedRaw atomSize pl base relocs off ar sr := by
  change finishDataReloc atomSize pl base _ = _
  have h1 := dataReloc16_finish atomSize pl base relocs off ar sr
  cases hs1 : dataReloc16 atomSize pl base relocs off ar sr with
  | fail => simpa [hs1, finishDataReloc] using h1
  | done => simpa [hs1, finishDataReloc] using h1
  | more c1 o1 ar1 sr1 =>
    rw [hs1] at h1
    dsimp only
    have h2 := dataReloc256_finish atomSize pl base c1 o1 ar1 sr1
    cases hs2 : dataReloc256 atomSize pl base c1 o1 ar1 sr1 with
    | fail => simpa [hs2, finishDataReloc] using h2.trans h1
    | done => simpa [hs2, finishDataReloc] using h2.trans h1
    | more c2 o2 ar2 sr2 =>
      rw [hs2] at h2
      dsimp only
      have h3 := dataReloc4096_finish atomSize pl base c2 o2 ar2 sr2
      cases hs3 : dataReloc4096 atomSize pl base c2 o2 ar2 sr2 with
      | fail => simpa [hs3, finishDataReloc] using h3.trans (h2.trans h1)
      | done => simpa [hs3, finishDataReloc] using h3.trans (h2.trans h1)
      | more c3 o3 ar3 sr3 =>
        rw [hs3] at h3
        dsimp only
        exact (iterDataReloc_finish (dataReloc65536_finish atomSize pl base) 256 c3 o3 ar3 sr3).trans
          (h3.trans (h2.trans h1))

private theorem fastDataBytesSorted_eq (atom : ObjDataAtom) (pl : LinkPlacement) (base : BitVec 64)
    (cur : List RelocSite) (fuel off : Nat) (ar sr : List (BitVec 8))
    (hnd : relocsNonDec cur = true)
    (hcur : ∀ q, off ≤ q → relocSiteAt cur q = relocSiteAt atom.relocs q)
    (hoff : off ≤ atom.size) (hfuel : atom.size - off ≤ fuel)
    (har : ar.length = atom.size - off) (hsr : sr.length = atom.size - off) :
    fastDataBytesSorted atom.size pl base cur off ar sr =
      dataAtomRealizesBytes atom pl base fuel off ar sr := by
  rw [fastDataBytesSorted_eq_raw]
  exact fastDataBytesSortedRaw_eq atom pl base cur fuel off ar sr hnd hcur hoff hfuel har hsr

@[expose] def fastDataBytesLoopStep (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64)
    (ih : Nat → List RelocSite → List (BitVec 8) → List (BitVec 8) → Bool)
    (off : Nat) (cur : List RelocSite) (atomRest sliceRest : List (BitVec 8)) : Bool :=
  @Bool.rec (fun _ => Bool)
    (withList (dropRelocsBefore off cur) fun cur' =>
     @Option.rec RelocSite (fun _ => Bool)
       (sliceRest.headD 0#8 == atomRest.headD 0#8 &&
         withList (drop1B atomRest) fun ar1 =>
         withList (drop1B sliceRest) fun sr1 =>
         withNat (off + 1) fun off1 =>
         ih off1 cur' ar1 sr1)
       (fun r =>
         match r.kind with
         | .abs64 =>
           withBV64 (pl.resolveTarget r.target r.addend) fun t =>
           decide (off + 8 ≤ atomSize) &&
           sliceRest.take 8 == Arm64.leBytes64 t &&
           withList (drop8B atomRest) fun ar8 =>
           withList (drop8B sliceRest) fun sr8 =>
           withNat (off + 8) fun off8 =>
           ih off8 cur' ar8 sr8
         | .abs32 =>
           withBV64 (pl.resolveTarget r.target r.addend) fun t =>
           decide (off + 4 ≤ atomSize) &&
           sliceRest.take 4 == Arm64.leBytes32 (t.setWidth 32) &&
           withList (drop4B atomRest) fun ar4 =>
           withList (drop4B sliceRest) fun sr4 =>
           withNat (off + 4) fun off4 =>
           ih off4 cur' ar4 sr4
         | .prel32 =>
           withBV64 (pl.resolveTarget r.target r.addend) fun t =>
           withBV64 (base + BitVec.ofNat 64 off) fun pc =>
           decide (off + 4 ≤ atomSize) &&
           prel32InRangeBV pc t &&
           sliceRest.take 4 == Arm64.leBytes32 ((t - pc).setWidth 32) &&
           withList (drop4B atomRest) fun ar4 =>
           withList (drop4B sliceRest) fun sr4 =>
           withNat (off + 4) fun off4 =>
           ih off4 cur' ar4 sr4
         | _ => false)
       (relocSiteAt cur' off))
    true
    (Nat.ble atomSize off)

/-- Streaming `O(|atom|)` mirror of `dataAtomRealizesBytes` compiled directly to `Nat.rec` on
    `fuel` (`0` `Nat.brecOn`) and trimming passed relocations via `dropRelocsBefore`. -/
@[expose] def fastDataBytesLoop (atomSize : Nat) (pl : LinkPlacement) (base : BitVec 64) :
    Nat → Nat → List RelocSite → List (BitVec 8) → List (BitVec 8) → Bool :=
  @Nat.rec (fun _ => Nat → List RelocSite → List (BitVec 8) → List (BitVec 8) → Bool)
    (fun off _ _ _ => Nat.ble atomSize off)
    (fun _ ih => fastDataBytesLoopStep atomSize pl base ih)

private theorem fastDataBytesLoop_eq (atom : ObjDataAtom) (pl : LinkPlacement) (base : BitVec 64) :
    ∀ (fuel off : Nat) (cur : List RelocSite) (atomRest sliceRest : List (BitVec 8)),
      (∀ q, off ≤ q → relocSiteAt cur q = relocSiteAt atom.relocs q) →
      fastDataBytesLoop atom.size pl base fuel off cur atomRest sliceRest =
        dataAtomRealizesBytes atom pl base fuel off atomRest sliceRest
  | 0, off, _, _, _, _ => by
    change Nat.ble atom.size off = decide (off ≥ atom.size)
    cases h : Nat.ble atom.size off
    · symm; rw [decide_eq_false_iff_not]; intro hge
      rw [Nat.ble_eq_true_of_le hge] at h; cases h
    · symm; rw [decide_eq_true_eq]; exact Nat.le_of_ble_eq_true h
  | fuel + 1, off, cur, atomRest, sliceRest, hcur => by
    change fastDataBytesLoopStep atom.size pl base
      (fastDataBytesLoop atom.size pl base fuel) off cur atomRest sliceRest = _
    unfold fastDataBytesLoopStep dataAtomRealizesBytes
    by_cases hge : off ≥ atom.size
    · rw [Nat.ble_eq_true_of_le hge]
      simp [hge]
    · have hble : Nat.ble atom.size off = false := by
        cases hb : Nat.ble atom.size off
        · rfl
        · exact absurd (Nat.le_of_ble_eq_true hb) hge
      rw [hble]
      simp only [hge, ↓reduceIte, withList_eq]
      have hcur' : ∀ q, off ≤ q →
          relocSiteAt (dropRelocsBefore off cur) q = relocSiteAt atom.relocs q := by
        intro q hq
        rw [relocSiteAt_dropRelocsBefore hq cur, hcur q hq]
      rw [hcur' off (Nat.le_refl off)]
      cases relocSiteAt atom.relocs off with
      | none =>
        dsimp only
        simp only [withNat_eq, drop1B_eq_tail]
        rw [fastDataBytesLoop_eq atom pl base fuel (off + 1) _ _ _
          (fun q hq => hcur' q (by omega))]
      | some r =>
        dsimp only
        cases r.kind <;>
          simp only [withBV64_eq, withNat_eq, drop8B_eq_drop, drop4B_eq_drop] <;>
          try rfl
        all_goals
          rw [fastDataBytesLoop_eq atom pl base fuel _ _ _ _ (fun q hq => hcur' q (by omega))]

@[expose] def fastDataAtomRealizesSliceWithBase (base : BitVec 64) (atom : ObjDataAtom)
    (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  withNat (fastLenBytes slice) fun sLen =>
  let align := Nat.max atom.align 1
  sLen == atom.size &&
  base.toNat % align == 0 &&
  decide (base.toNat + atom.size ≤ 2 ^ 48) &&
  (bif Nat.beq (fastLenBytes atom.bytes) atom.size && fastRelocsNonDec atom.relocs then
     fastDataBytesSorted atom.size pl base atom.relocs 0 atom.bytes slice
   else
     fastDataBytesLoop atom.size pl base atom.size 0 atom.relocs atom.bytes slice)

/-- `O(|atom| + |relocs|)` WHNF-guarded mirror of `dataAtomRealizesSlice` with a sorted-relocation
    `fastDataBytesSorted` fast path (including bounded-depth `fastMatchN` / `fastMatchBytes`
    literal runs) for `.rodata` / `.data` atoms. -/
@[expose] def fastDataAtomRealizesSlice (atom : ObjDataAtom) (pl : LinkPlacement)
    (slice : List (BitVec 8)) : Bool :=
  withBV64 (pl.atomAddr atom.id) fun base =>
  fastDataAtomRealizesSliceWithBase base atom pl slice

theorem fastDataAtomRealizesSlice_eq (atom : ObjDataAtom) (pl : LinkPlacement)
    (slice : List (BitVec 8)) :
    fastDataAtomRealizesSlice atom pl slice = dataAtomRealizesSlice atom pl slice := by
  unfold fastDataAtomRealizesSlice fastDataAtomRealizesSliceWithBase dataAtomRealizesSlice
  simp only [withBV64_eq, withNat_eq, fastLenBytes_eq_length, fastRelocsNonDec_eq]
  cases hs : (slice.length == atom.size)
  · simp [Bool.false_and]
  · have hslen : slice.length = atom.size := beq_iff_eq.mp hs
    cases hf : (Nat.beq atom.bytes.length atom.size && relocsNonDec atom.relocs)
    · simp only [Bool.cond_false]
      rw [fastDataBytesLoop_eq atom pl (pl.atomAddr atom.id) atom.size 0 atom.relocs
        atom.bytes slice (fun _ _ => rfl)]
    · simp only [Bool.cond_true]
      rw [Bool.and_eq_true] at hf
      have halen : atom.bytes.length = atom.size := Nat.eq_of_beq_eq_true hf.1
      rw [fastDataBytesSorted_eq atom pl (pl.atomAddr atom.id) atom.relocs atom.size 0
        atom.bytes slice hf.2 (fun _ _ => rfl) (Nat.zero_le _) (by omega)
        (by omega) (by omega)]

theorem fastDataAtomRealizesSlice_sound {atom : ObjDataAtom} {pl : LinkPlacement}
    {slice : List (BitVec 8)}
    (h : fastDataAtomRealizesSlice atom pl slice = true) :
    dataAtomRealizesSlice atom pl slice = true := by
  rwa [← fastDataAtomRealizesSlice_eq]

/-- `O(|atom|)` WHNF-guarded mirror of `checkPhdrSliceRODataAtom`. -/
@[expose] def fastCheckPhdrSliceRODataAtom (hdrBytes : List (BitVec 8))
    (fileOff : Nat) (atom : ObjDataAtom) (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  withNat (Arm64.Process.listReadU16LE hdrBytes 56) fun ePhnum =>
  withBV64 (pl.atomAddr atom.id) fun base =>
  atom.kind.isReadOnly &&
  fastPhdrMapsFileSlice hdrBytes ePhnum fileOff base atom.size 4 2 &&
  fastDataAtomRealizesSliceWithBase base atom pl slice

theorem fastCheckPhdrSliceRODataAtom_sound {hdrBytes : List (BitVec 8)} {fileOff : Nat}
    {atom : ObjDataAtom} {pl : LinkPlacement} {slice : List (BitVec 8)}
    (h : fastCheckPhdrSliceRODataAtom hdrBytes fileOff atom pl slice = true) :
    checkPhdrSliceRODataAtom hdrBytes fileOff atom pl slice = true := by
  have h1 : fastCheckPhdrSliceRODataAtom hdrBytes fileOff atom pl slice =
      (let ePhnum := Arm64.Process.listReadU16LE hdrBytes 56
       atom.kind.isReadOnly &&
       fastPhdrMapsFileSlice hdrBytes ePhnum fileOff (pl.atomAddr atom.id) atom.size 4 2 &&
       fastDataAtomRealizesSlice atom pl slice) := by
    unfold fastCheckPhdrSliceRODataAtom fastDataAtomRealizesSlice
    simp only [withNat_eq, withBV64_eq]
  rw [h1] at h
  unfold checkPhdrSliceRODataAtom
  simp only [fastPhdrMapsFileSlice_eq, fastDataAtomRealizesSlice_eq] at h
  exact h

/-- `O(ePhnum)` WHNF-guarded mirror of `checkPhdrBssDataAtom`. -/
@[expose] def fastCheckPhdrBssDataAtom (hdrBytes : List (BitVec 8))
    (atom : ObjDataAtom) (pl : LinkPlacement) : Bool :=
  withNat (Arm64.Process.listReadU16LE hdrBytes 56) fun ePhnum =>
  withBV64 (pl.atomAddr atom.id) fun base =>
  let align := Nat.max atom.align 1
  atom.kind == .bss &&
  base.toNat % align == 0 &&
  decide (base.toNat + atom.size ≤ 2 ^ 48) &&
  fastElf64HeaderOk hdrBytes ePhnum &&
  withList (d64B hdrBytes) fun ph0 =>
  fastAnyProgramHeader (phdrEntryMapsBssRange base atom.size) ePhnum ph0

theorem fastCheckPhdrBssDataAtom_sound {hdrBytes : List (BitVec 8)}
    {atom : ObjDataAtom} {pl : LinkPlacement}
    (h : fastCheckPhdrBssDataAtom hdrBytes atom pl = true) :
    checkPhdrBssDataAtom hdrBytes atom pl = true := by
  unfold fastCheckPhdrBssDataAtom at h
  unfold checkPhdrBssDataAtom
  simp only [withNat_eq, withBV64_eq, withList_eq, d64B_eq,
    fastElf64HeaderOk_eq, fastAnyProgramHeader_eq] at h
  exact h

/-! ### Pre-Parsed `PT_LOAD` Witness Checkers (`O(1)` Header Validation Per Module) -/

/-- Pre-parsed `PT_LOAD` program header entry (`p_type == 1`), used so per-atom placement
    theorems check segment bounds against 2–4 `Nat` records instead of re-scanning `hdrBytes`. -/
structure ParsedPtLoad where
  pFlags : Nat
  pOffset : Nat
  pVaddr : Nat
  pFilesz : Nat
  pMemsz : Nat
  deriving DecidableEq, Repr

/-- Extract all `PT_LOAD` (`p_type == 1`) program headers from `n` 56-byte entries in `phTable`. -/
@[expose] def parsePtLoads : Nat → List (BitVec 8) → List ParsedPtLoad
  | 0, _ => []
  | n + 1, ph =>
    withList (fastDropBytes 56 ph) fun nextPh =>
    let rest := parsePtLoads n nextPh
    bif (Arm64.Process.listReadU32LE ph 0 == 1) then
      { pFlags := Arm64.Process.listReadU32LE ph 4
        pOffset := Arm64.Process.listReadU64LE ph 8
        pVaddr := Arm64.Process.listReadU64LE ph 16
        pFilesz := Arm64.Process.listReadU64LE ph 32
        pMemsz := Arm64.Process.listReadU64LE ph 40 } :: rest
    else
      rest

@[expose] def parsedEntryMapsFileSlice (fileOff : Nat) (vaddr : BitVec 64)
    (len wantFlags forbidFlags : Nat) (seg : ParsedPtLoad) : Bool :=
  (seg.pFlags &&& wantFlags) == wantFlags &&
  (seg.pFlags &&& forbidFlags) == 0 &&
  decide (seg.pMemsz > 0) &&
  decide (seg.pVaddr ≤ vaddr.toNat) &&
  decide ((vaddr.toNat - seg.pVaddr) + len ≤ seg.pFilesz) &&
  decide (seg.pFilesz ≤ seg.pMemsz) &&
  fileOff == seg.pOffset + (vaddr.toNat - seg.pVaddr)

@[expose] def parsedEntryMapsBssRange (vaddr : BitVec 64) (len : Nat)
    (seg : ParsedPtLoad) : Bool :=
  (seg.pFlags &&& 6) == 6 &&
  (seg.pFlags &&& 1) == 0 &&
  decide (seg.pMemsz > 0) &&
  decide (seg.pFilesz ≤ seg.pMemsz) &&
  decide (seg.pVaddr + seg.pFilesz ≤ vaddr.toNat) &&
  decide ((vaddr.toNat - seg.pVaddr) + len ≤ seg.pMemsz)

private theorem parsePtLoads_any_mapsFileSlice (fileOff : Nat) (vaddr : BitVec 64)
    (len wantFlags forbidFlags : Nat) :
    ∀ (n : Nat) (ph : List (BitVec 8)),
      (parsePtLoads n ph).any
        (parsedEntryMapsFileSlice fileOff vaddr len wantFlags forbidFlags) =
      anyProgramHeader
        (phdrEntryMapsFileSlice fileOff vaddr len wantFlags forbidFlags) n ph
  | 0, _ => rfl
  | n + 1, ph => by
    simp only [parsePtLoads, anyProgramHeader, withList_eq, fastDropBytes_eq_drop]
    have ih :=
      parsePtLoads_any_mapsFileSlice fileOff vaddr len wantFlags forbidFlags n (ph.drop 56)
    dsimp only [phdrEntryMapsFileSlice]
    cases h : (Arm64.Process.listReadU32LE ph 0 == 1)
    · simp only [Bool.cond_false, Bool.false_and, Bool.false_or, ih]
    · simp only [Bool.cond_true, List.any_cons, parsedEntryMapsFileSlice, Bool.true_and, ih]

private theorem parsePtLoads_any_mapsBssRange (vaddr : BitVec 64) (len : Nat) :
    ∀ (n : Nat) (ph : List (BitVec 8)),
      (parsePtLoads n ph).any (parsedEntryMapsBssRange vaddr len) =
      anyProgramHeader (phdrEntryMapsBssRange vaddr len) n ph
  | 0, _ => rfl
  | n + 1, ph => by
    simp only [parsePtLoads, anyProgramHeader, withList_eq, fastDropBytes_eq_drop]
    have ih := parsePtLoads_any_mapsBssRange vaddr len n (ph.drop 56)
    dsimp only [phdrEntryMapsBssRange]
    cases h : (Arm64.Process.listReadU32LE ph 0 == 1)
    · simp only [Bool.cond_false, Bool.false_and, Bool.false_or, ih]
    · simp only [Bool.cond_true, List.any_cons, parsedEntryMapsBssRange, Bool.true_and, ih]

/-- Validated ELF64 header and pre-parsed `PT_LOAD` table witness for `hdrBytes`. -/
structure ParsedPhdrValid (hdrBytes : List (BitVec 8)) (ePhnum : Nat)
    (loads : List ParsedPtLoad) : Prop where
  hdr_ok : elf64HeaderOk hdrBytes ePhnum = true
  phnum_eq : Arm64.Process.listReadU16LE hdrBytes 56 = ePhnum
  loads_eq : parsePtLoads ePhnum (hdrBytes.drop 64) = loads

@[expose] def parsedPtLoadEq (a b : ParsedPtLoad) : Bool :=
  Nat.beq a.pFlags b.pFlags &&
  Nat.beq a.pOffset b.pOffset &&
  Nat.beq a.pVaddr b.pVaddr &&
  Nat.beq a.pFilesz b.pFilesz &&
  Nat.beq a.pMemsz b.pMemsz

@[expose] def parsedPtLoadsEq : List ParsedPtLoad → List ParsedPtLoad → Bool
  | [], [] => true
  | a :: as, b :: bs => parsedPtLoadEq a b && parsedPtLoadsEq as bs
  | _, _ => false

private theorem parsedPtLoadEq_eq_true {a b : ParsedPtLoad}
    (h : parsedPtLoadEq a b = true) : a = b := by
  cases a; cases b
  unfold parsedPtLoadEq at h
  simp only [Bool.and_eq_true] at h
  congr 1
  · exact Nat.eq_of_beq_eq_true h.1.1.1.1
  · exact Nat.eq_of_beq_eq_true h.1.1.1.2
  · exact Nat.eq_of_beq_eq_true h.1.1.2
  · exact Nat.eq_of_beq_eq_true h.1.2
  · exact Nat.eq_of_beq_eq_true h.2

private theorem parsedPtLoadsEq_eq_true :
    ∀ {xs ys : List ParsedPtLoad}, parsedPtLoadsEq xs ys = true → xs = ys
  | [], [], _ => rfl
  | _ :: _, [], h => by cases h
  | [], _ :: _, h => by cases h
  | a :: as, b :: bs, h => by
    simp only [parsedPtLoadsEq, Bool.and_eq_true] at h
    rw [parsedPtLoadEq_eq_true h.1, parsedPtLoadsEq_eq_true h.2]

@[expose] def fastCheckParsedPhdrValid (hdrBytes : List (BitVec 8)) (ePhnum : Nat)
    (loads : List ParsedPtLoad) : Bool :=
  fastElf64HeaderOk hdrBytes ePhnum &&
  Arm64.Process.listReadU16LE hdrBytes 56 == ePhnum &&
  withList (d64B hdrBytes) fun ph0 =>
  parsedPtLoadsEq (parsePtLoads ePhnum ph0) loads

theorem fastParsedPhdrValid_sound {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {loads : List ParsedPtLoad}
    (h : fastCheckParsedPhdrValid hdrBytes ePhnum loads = true) :
    ParsedPhdrValid hdrBytes ePhnum loads := by
  unfold fastCheckParsedPhdrValid at h
  simp only [withList_eq, d64B_eq, fastElf64HeaderOk_eq, Bool.and_eq_true, beq_iff_eq] at h
  exact ⟨h.1.1, h.1.2, parsedPtLoadsEq_eq_true h.2⟩

@[expose] def fastPhdrMapsWithLoads (loads : List ParsedPtLoad)
    (fileOff : Nat) (vaddr : BitVec 64) (len wantFlags forbidFlags : Nat) : Bool :=
  withBV64 vaddr fun v =>
  loads.any (parsedEntryMapsFileSlice fileOff v len wantFlags forbidFlags)

theorem fastPhdrMapsWithLoads_eq {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {loads : List ParsedPtLoad} (hv : ParsedPhdrValid hdrBytes ePhnum loads)
    (fileOff : Nat) (vaddr : BitVec 64) (len wantFlags forbidFlags : Nat) :
    fastPhdrMapsWithLoads loads fileOff vaddr len wantFlags forbidFlags =
      phdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len wantFlags forbidFlags := by
  unfold fastPhdrMapsWithLoads phdrMapsFileSlice
  rw [withBV64_eq, hv.hdr_ok, Bool.true_and, ← hv.loads_eq, parsePtLoads_any_mapsFileSlice]

theorem fastPhdrMapsWithLoads_sound {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {loads : List ParsedPtLoad} (hv : ParsedPhdrValid hdrBytes ePhnum loads)
    {fileOff : Nat} {vaddr : BitVec 64} {len wantFlags forbidFlags : Nat}
    (h : fastPhdrMapsWithLoads loads fileOff vaddr len wantFlags forbidFlags = true) :
    phdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len wantFlags forbidFlags = true := by
  rwa [← fastPhdrMapsWithLoads_eq hv]

@[expose] def fastCheckCodeAtomWithLoads (loads : List ParsedPtLoad) (fileOff : Nat)
    (atom : CodeAtom) (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  withNat (fastLenBytes atom.bytes) fun cLen =>
  withBV64 (pl.atomAddr atom.id) fun base =>
  let noVeneers := !atom.relocs.any (fun r =>
    (r.kind == .call26 || r.kind == .jump26) &&
    (pl.veneerAt atom.id r.offset).isSome &&
    !pl.isUndefWeakTarget r.target)
  noVeneers &&
  loads.any (parsedEntryMapsFileSlice fileOff base cLen 5 2) &&
  fastCodeAtomRealizesSliceWithBaseAndLen base cLen atom pl slice

theorem fastCheckCodeAtomWithLoads_sound {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {loads : List ParsedPtLoad} (hv : ParsedPhdrValid hdrBytes ePhnum loads)
    {fileOff : Nat} {atom : CodeAtom} {pl : LinkPlacement} {slice : List (BitVec 8)}
    (h : fastCheckCodeAtomWithLoads loads fileOff atom pl slice = true) :
    checkPhdrSliceCodeAtom hdrBytes fileOff atom pl slice = true := by
  have hnv :
      (!atom.relocs.any (fun r =>
        (r.kind == .call26 || r.kind == .jump26) &&
        (pl.veneerAt atom.id r.offset).isSome &&
        !pl.isUndefWeakTarget r.target)) =
      (!atom.relocs.any (fun r =>
        (r.kind == .call26 || r.kind == .jump26) &&
        !pl.isUndefWeakTarget r.target &&
        (pl.veneerAt atom.id r.offset).isSome)) := by
    congr 2
    funext r
    simp only [Bool.and_assoc]
    rw [Bool.and_comm (pl.veneerAt atom.id r.offset).isSome]
  have h1 : fastCheckCodeAtomWithLoads loads fileOff atom pl slice =
      (let noVeneers := !atom.relocs.any (fun r =>
         (r.kind == .call26 || r.kind == .jump26) &&
         !pl.isUndefWeakTarget r.target &&
         (pl.veneerAt atom.id r.offset).isSome)
       noVeneers &&
       fastPhdrMapsWithLoads loads fileOff (pl.atomAddr atom.id) atom.bytes.length 5 2 &&
       fastCodeAtomRealizesSlice atom pl slice) := by
    unfold fastCheckCodeAtomWithLoads fastPhdrMapsWithLoads fastCodeAtomRealizesSlice
    simp only [withNat_eq, withBV64_eq, fastLenBytes_eq_length, hnv]
  rw [h1] at h
  unfold checkPhdrSliceCodeAtom
  dsimp only
  rw [hv.phnum_eq]
  simp only [fastPhdrMapsWithLoads_eq hv, fastCodeAtomRealizesSlice_eq] at h
  exact h

@[expose] def fastCheckRODataAtomWithLoads (loads : List ParsedPtLoad)
    (fileOff : Nat) (atom : ObjDataAtom) (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  withBV64 (pl.atomAddr atom.id) fun base =>
  atom.kind.isReadOnly &&
  loads.any (parsedEntryMapsFileSlice fileOff base atom.size 4 2) &&
  fastDataAtomRealizesSliceWithBase base atom pl slice

theorem fastCheckRODataAtomWithLoads_sound {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {loads : List ParsedPtLoad} (hv : ParsedPhdrValid hdrBytes ePhnum loads)
    {fileOff : Nat} {atom : ObjDataAtom} {pl : LinkPlacement} {slice : List (BitVec 8)}
    (h : fastCheckRODataAtomWithLoads loads fileOff atom pl slice = true) :
    checkPhdrSliceRODataAtom hdrBytes fileOff atom pl slice = true := by
  have h1 : fastCheckRODataAtomWithLoads loads fileOff atom pl slice =
      (atom.kind.isReadOnly &&
       fastPhdrMapsWithLoads loads fileOff (pl.atomAddr atom.id) atom.size 4 2 &&
       fastDataAtomRealizesSlice atom pl slice) := by
    unfold fastCheckRODataAtomWithLoads fastPhdrMapsWithLoads fastDataAtomRealizesSlice
    simp only [withBV64_eq]
  rw [h1] at h
  unfold checkPhdrSliceRODataAtom
  dsimp only
  rw [hv.phnum_eq]
  simp only [fastPhdrMapsWithLoads_eq hv, fastDataAtomRealizesSlice_eq] at h
  exact h

@[expose] def fastCheckBssAtomWithLoads (loads : List ParsedPtLoad)
    (atom : ObjDataAtom) (pl : LinkPlacement) : Bool :=
  withBV64 (pl.atomAddr atom.id) fun base =>
  let align := Nat.max atom.align 1
  atom.kind == .bss &&
  base.toNat % align == 0 &&
  decide (base.toNat + atom.size ≤ 2 ^ 48) &&
  loads.any (parsedEntryMapsBssRange base atom.size)

theorem fastCheckBssAtomWithLoads_sound {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {loads : List ParsedPtLoad} (hv : ParsedPhdrValid hdrBytes ePhnum loads)
    {atom : ObjDataAtom} {pl : LinkPlacement}
    (h : fastCheckBssAtomWithLoads loads atom pl = true) :
    checkPhdrBssDataAtom hdrBytes atom pl = true := by
  unfold fastCheckBssAtomWithLoads at h
  simp only [withBV64_eq] at h
  unfold checkPhdrBssDataAtom
  dsimp only
  rw [hv.phnum_eq, hv.hdr_ok, Bool.and_true, ← parsePtLoads_any_mapsBssRange, hv.loads_eq]
  exact h

end Carbon.ObjLink

end
