/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicSound
public import ProofLib.VDec.High.Lens
public import ProofLib.VDec.High.Control
import ProofLib.Sep.Tactics

/-!
# Structured Mutable Imperative Combinators over `MProg` (`VDec.Transfer.Imperative`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides ergonomic typed memory operations (`readFieldM`, `writeFieldM`,
  `readElemM`, `writeElemM`, `readElem8M`/`writeElem8M`, `readElem32M`/`writeElem32M`,
  `readElem64M`/`writeElem64M`), structured imperative control flow (`whileM`, `whilePureCondM`,
  `whileStepM`, `forRangeFromM`, `forRangeM`, `repeatM`), structural algebra (`forRangeFromM_add`,
  `repeatM_add`, `whileStepM_eq_of_rec`), and Hoare-logic rules over `VDec.Extract.MProgOk`
  (`MProgOk.readFieldM`, `MProgOk.writeFieldM`, `readElemM_ok`, `writeElemM_ok`, `MProgOk.ite`,
  `MProgOk.whilePureCondM_inv`, `MProgOk.whileM_inv`, `whileStepM_ok`,
  `MProgOk.forRangeFromM_inv`, `MProgOk.forRangeM_inv`, `MProgOk.repeatM_inv`,
  `MProgOk.call_framed`).
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Carbon VDec.IR VDec.Extract VDec.High

/-! ## Typed Mutable Memory Operations in `MProg` -/

/-- Read a typed scalar field described by `l` at `base + l.off` inside `MProg`. -/
@[expose] def readFieldM {α : Type} (l : FieldLens α) (base : BitVec 64) : MProg α :=
  (MProg.load (base + BitVec.ofNat 64 l.off) l.width).map l.decode

/-- Write a typed scalar field described by `l` at `base + l.off` inside `MProg`. -/
@[expose] def writeFieldM {α : Type} (l : FieldLens α) (base : BitVec 64) (v : α) : MProg Unit :=
  MProg.store (base + BitVec.ofNat 64 l.off) (l.encode v)

/-- Bounds-checked typed read of element `idx` from an inline array described by `arr` at
    `base + arr.baseOff + idx * arr.elemSize` inside `MProg`. -/
@[expose] def readElemM {α : Type} (arr : ArrayLens α) (base : BitVec 64) (idx : Nat) : MProg α :=
  if idx < arr.count then readFieldM (arr.elemAt idx) base else .fail

/-- Bounds-checked typed write of element `idx` into an inline array described by `arr` at
    `base + arr.baseOff + idx * arr.elemSize` inside `MProg`. -/
@[expose] def writeElemM {α : Type} (arr : ArrayLens α) (base : BitVec 64) (idx : Nat) (v : α) :
    MProg Unit :=
  if idx < arr.count then writeFieldM (arr.elemAt idx) base v else .fail

/-- Read an 8-bit element at index `i` from a contiguous buffer rooted at `base`. -/
@[expose] def readElem8M (base : BitVec 64) (i : Nat) : MProg (BitVec 8) :=
  readFieldM (FieldLens.u8 i) base

/-- Write an 8-bit element `v` at index `i` into a contiguous buffer rooted at `base`. -/
@[expose] def writeElem8M (base : BitVec 64) (i : Nat) (v : BitVec 8) : MProg Unit :=
  writeFieldM (FieldLens.u8 i) base v

/-- Read a little-endian 32-bit element at index `i` from a buffer rooted at `base`. -/
@[expose] def readElem32M (base : BitVec 64) (i : Nat) : MProg (BitVec 32) :=
  readFieldM (FieldLens.u32 (4 * i)) base

/-- Write a little-endian 32-bit element `v` at index `i` into a buffer rooted at `base`. -/
@[expose] def writeElem32M (base : BitVec 64) (i : Nat) (v : BitVec 32) : MProg Unit :=
  writeFieldM (FieldLens.u32 (4 * i)) base v

/-- Read a little-endian 64-bit element at index `i` from a buffer rooted at `base`. -/
@[expose] def readElem64M (base : BitVec 64) (i : Nat) : MProg (BitVec 64) :=
  readFieldM (FieldLens.u64 (8 * i)) base

/-- Write a little-endian 64-bit element `v` at index `i` into a buffer rooted at `base`. -/
@[expose] def writeElem64M (base : BitVec 64) (i : Nat) (v : BitVec 64) : MProg Unit :=
  writeFieldM (FieldLens.u64 (8 * i)) base v

/-- Read element `i` from a typed `ByteSlice`. -/
@[expose] def ByteSlice.readM (s : VDec.High.ByteSlice) (i : Nat) : MProg (BitVec 8) :=
  readElem8M s.base i

/-- Write element `i` into a typed `ByteSlice`. -/
@[expose] def ByteSlice.writeM (s : VDec.High.ByteSlice) (i : Nat) (v : BitVec 8) : MProg Unit :=
  writeElem8M s.base i v

/-- Read element `i` from a typed `U32Slice`. -/
@[expose] def U32Slice.readM (s : U32Slice) (i : Nat) : MProg (BitVec 32) :=
  readElem32M s.base i

/-- Write element `i` into a typed `U32Slice`. -/
@[expose] def U32Slice.writeM (s : U32Slice) (i : Nat) (v : BitVec 32) : MProg Unit :=
  writeElem32M s.base i v

/-- Read element `i` from a typed `U64Slice`. -/
@[expose] def U64Slice.readM (s : U64Slice) (i : Nat) : MProg (BitVec 64) :=
  readElem64M s.base i

/-- Write element `i` into a typed `U64Slice`. -/
@[expose] def U64Slice.writeM (s : U64Slice) (i : Nat) (v : BitVec 64) : MProg Unit :=
  writeElem64M s.base i v

theorem readFieldM_eq_readMem {α : Type} (l : FieldLens α) (base : BitVec 64) :
    readFieldM l base =
      .readMem (base + BitVec.ofNat 64 l.off) l.width (fun bs => .ret (l.decode bs)) := rfl

theorem writeFieldM_eq_writeMem {α : Type} (l : FieldLens α) (base : BitVec 64) (v : α) :
    writeFieldM l base v =
      .writeMem (base + BitVec.ofNat 64 l.off) (l.encode v) (.ret ()) := rfl

theorem evalMProgPure_readFieldM {α : Type} (l : FieldLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) :
    evalMProgPure ro (readFieldM l base) rw =
      (readFieldRW l ro rw base).map (fun v => (v, rw)) := by
  simp only [readFieldM, MProg.load, MProg.map, MProg.bind, evalMProgPure, readFieldRW]
  cases readStateMem ro rw (base + BitVec.ofNat 64 l.off) l.width <;> rfl

theorem evalMProgPure_writeFieldM {α : Type} (l : FieldLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) (v : α) :
    evalMProgPure ro (writeFieldM l base v) rw =
      (writeFieldRW l rw base v).map (fun rw' => ((), rw')) := by
  simp only [writeFieldM, MProg.store, evalMProgPure, writeFieldRW]
  cases writeRWRegions rw (base + BitVec.ofNat 64 l.off) (l.encode v) <;> rfl

theorem readElemM_of_lt {α : Type} (arr : ArrayLens α) (base : BitVec 64) {idx : Nat}
    (hidx : idx < arr.count) :
    readElemM arr base idx = readFieldM (arr.elemAt idx) base := by
  simp [readElemM, hidx]

theorem writeElemM_of_lt {α : Type} (arr : ArrayLens α) (base : BitVec 64) {idx : Nat} (v : α)
    (hidx : idx < arr.count) :
    writeElemM arr base idx v = writeFieldM (arr.elemAt idx) base v := by
  simp [writeElemM, hidx]

theorem readElemM_of_ge {α : Type} (arr : ArrayLens α) (base : BitVec 64) {idx : Nat}
    (hge : arr.count ≤ idx) :
    readElemM arr base idx = .fail := by
  simp [readElemM, Nat.not_lt.mpr hge]

theorem writeElemM_of_ge {α : Type} (arr : ArrayLens α) (base : BitVec 64) {idx : Nat} (v : α)
    (hge : arr.count ≤ idx) :
    writeElemM arr base idx v = .fail := by
  simp [writeElemM, Nat.not_lt.mpr hge]

theorem evalMProgPure_readElemM {α : Type} (arr : ArrayLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) (idx : Nat) :
    evalMProgPure ro (readElemM arr base idx) rw =
      (readElemRW arr ro rw base idx).map (fun v => (v, rw)) := by
  by_cases hidx : idx < arr.count
  · simp only [readElemM_of_lt arr base hidx, readElemRW_of_lt arr ro rw base hidx]
    exact evalMProgPure_readFieldM (arr.elemAt idx) ro rw base
  · have hge := Nat.le_of_not_lt hidx
    simp only [readElemM_of_ge arr base hge, readElemRW_of_ge arr ro rw base hge,
      evalMProgPure, Option.map_none]

theorem evalMProgPure_writeElemM {α : Type} (arr : ArrayLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) (idx : Nat) (v : α) :
    evalMProgPure ro (writeElemM arr base idx v) rw =
      (writeElemRW arr rw base idx v).map (fun rw' => ((), rw')) := by
  by_cases hidx : idx < arr.count
  · simp only [writeElemM_of_lt arr base v hidx, writeElemRW_of_lt arr rw base v hidx]
    exact evalMProgPure_writeFieldM (arr.elemAt idx) ro rw base v
  · have hge := Nat.le_of_not_lt hidx
    simp only [writeElemM_of_ge arr base v hge, writeElemRW_of_ge arr rw base v hge,
      evalMProgPure, Option.map_none]

/-! ## Structured Imperative Control Flow in `MProg` -/

/-- Effectful `while` loop bounded by explicit iteration `fuel`. Evaluates `cond s` at each step;
    returns `.fail` if `fuel` reaches `0` before termination. -/
@[expose] def whileM {σ : Type} (cond : σ → MProg Bool) (body : σ → MProg σ) :
    Nat → σ → MProg σ
  | 0, _ => .fail
  | fuel + 1, s =>
      (cond s).bind fun b =>
        if b then (body s).bind (whileM cond body fuel) else .ret s

/-- `while` loop with a pure boolean guard `cond : σ → Bool` and effectful body `body : σ → MProg σ`,
    bounded by explicit iteration `fuel`. -/
@[expose] def whilePureCondM {σ : Type} (cond : σ → Bool) (body : σ → MProg σ) :
    Nat → σ → MProg σ
  | 0, _ => .fail
  | fuel + 1, s =>
      if cond s then (body s).bind (whilePureCondM cond body fuel) else .ret s

/-- General fuel-bounded monadic structured loop whose effectful iteration `step` returns
    `.cont s'` to continue or `.done r` to exit with `r`. Supports multi-block, multi-exit,
    `break`/`continue`, and nested loops with calls, allocas, and typed lenses. -/
@[expose] def whileStepM {σ ρ : Type} (step : σ → MProg (VDec.High.LoopStep σ ρ)) :
    Nat → σ → MProg ρ
  | 0, _ => .fail
  | fuel + 1, s =>
      (step s).bind fun
        | .cont s' => whileStepM step fuel s'
        | .done r => .ret r

/-- Indexed imperative loop executing `body start`, `body (start + 1)`, ...,
    `body (start + count - 1)` in forward order. -/
@[expose] def forRangeFromM {σ : Type} (start : Nat) :
    Nat → (Nat → σ → MProg σ) → σ → MProg σ
  | 0, _, s => .ret s
  | count + 1, body, s => (body start s).bind (forRangeFromM (start + 1) count body)

/-- Indexed imperative loop executing `body 0`, `body 1`, ..., `body (n - 1)` in forward order. -/
@[expose] def forRangeM {σ : Type} (n : Nat) (body : Nat → σ → MProg σ) (s : σ) : MProg σ :=
  forRangeFromM 0 n body s

/-- Exact `k`-step sequential iteration of an effectful state transformer `step : σ → MProg σ`. -/
@[expose] def repeatM {σ : Type} : Nat → (σ → MProg σ) → σ → MProg σ
  | 0, _, s => .ret s
  | k + 1, step, s => (step s).bind (repeatM k step)

/-! ### Unfolding & Structural Algebra for Imperative Loops -/

@[simp] theorem whileM_zero {σ : Type} (cond : σ → MProg Bool) (body : σ → MProg σ) (s : σ) :
    whileM cond body 0 s = .fail := rfl

@[simp] theorem whileM_succ {σ : Type} (cond : σ → MProg Bool) (body : σ → MProg σ)
    (fuel : Nat) (s : σ) :
    whileM cond body (fuel + 1) s =
      (cond s).bind (fun b => if b then (body s).bind (whileM cond body fuel) else .ret s) := rfl

@[simp] theorem whilePureCondM_zero {σ : Type} (cond : σ → Bool) (body : σ → MProg σ) (s : σ) :
    whilePureCondM cond body 0 s = .fail := rfl

@[simp] theorem whilePureCondM_succ {σ : Type} (cond : σ → Bool) (body : σ → MProg σ)
    (fuel : Nat) (s : σ) :
    whilePureCondM cond body (fuel + 1) s =
      if cond s then (body s).bind (whilePureCondM cond body fuel) else .ret s := rfl

theorem whilePureCondM_eq_whileM {σ : Type} (cond : σ → Bool) (body : σ → MProg σ) :
    ∀ (fuel : Nat) (s : σ),
      whilePureCondM cond body fuel s = whileM (fun t => .ret (cond t)) body fuel s
  | 0, _ => rfl
  | fuel + 1, s => by
      simp only [whilePureCondM, whileM, MProg.ret_bind]
      cases cond s
      · rfl
      · simp only [↓reduceIte]
        congr 1
        funext s'
        exact whilePureCondM_eq_whileM cond body fuel s'

@[simp] theorem forRangeFromM_zero {σ : Type} (start : Nat) (body : Nat → σ → MProg σ) (s : σ) :
    forRangeFromM start 0 body s = .ret s := rfl

@[simp] theorem forRangeFromM_succ {σ : Type} (start count : Nat)
    (body : Nat → σ → MProg σ) (s : σ) :
    forRangeFromM start (count + 1) body s =
      (body start s).bind (forRangeFromM (start + 1) count body) := rfl

@[simp] theorem forRangeM_zero {σ : Type} (body : Nat → σ → MProg σ) (s : σ) :
    forRangeM 0 body s = .ret s := rfl

@[simp] theorem repeatM_zero {σ : Type} (step : σ → MProg σ) (s : σ) :
    repeatM 0 step s = .ret s := rfl

@[simp] theorem repeatM_succ {σ : Type} (k : Nat) (step : σ → MProg σ) (s : σ) :
    repeatM (k + 1) step s = (step s).bind (repeatM k step) := rfl

/-- Shifting the starting index of `forRangeFromM` is equivalent to shifting the body's index. -/
theorem forRangeFromM_shift {σ : Type} (a b : Nat) :
    ∀ (count : Nat) (body : Nat → σ → MProg σ) (s : σ),
      forRangeFromM (a + b) count body s =
        forRangeFromM a count (fun i t => body (i + b) t) s
  | 0, _, _ => rfl
  | count + 1, body, s => by
      simp only [forRangeFromM_succ]
      congr 1
      funext s'
      have h1 : a + b + 1 = (a + 1) + b := by omega
      rw [h1]
      exact forRangeFromM_shift (a + 1) b count body s'

/-- Splitting law for `forRangeFromM`: running `m + n` iterations from `start` equals running `m`
    iterations from `start` followed by `n` iterations from `start + m`. -/
theorem forRangeFromM_add {σ : Type} :
    ∀ (m n start : Nat) (body : Nat → σ → MProg σ) (s : σ),
      forRangeFromM start (m + n) body s =
        (forRangeFromM start m body s).bind (forRangeFromM (start + m) n body)
  | 0, n, start, body, s => by
      simp only [Nat.zero_add, Nat.add_zero, forRangeFromM_zero, MProg.ret_bind]
  | m + 1, n, start, body, s => by
      have h1 : m + 1 + n = (m + n) + 1 := by omega
      rw [h1, forRangeFromM_succ, forRangeFromM_succ, MProg.bind_assoc]
      congr 1
      funext s'
      have h2 : start + (m + 1) = (start + 1) + m := by omega
      rw [h2]
      exact forRangeFromM_add m n (start + 1) body s'

/-- Back-stepping equation for `forRangeFromM`: peeling off the final iteration `start + count`. -/
theorem forRangeFromM_succ_back {σ : Type} (start count : Nat)
    (body : Nat → σ → MProg σ) (s : σ) :
    forRangeFromM start (count + 1) body s =
      (forRangeFromM start count body s).bind (body (start + count)) := by
  rw [forRangeFromM_add count 1 start body s]
  congr 1
  funext s'
  simp only [forRangeFromM_succ]
  have hret : forRangeFromM (start + count + 1) 0 body = MProg.ret := by
    funext x
    rfl
  rw [hret, MProg.bind_ret]

/-- Back-stepping equation for `forRangeM`. -/
theorem forRangeM_succ_back {σ : Type} (n : Nat) (body : Nat → σ → MProg σ) (s : σ) :
    forRangeM (n + 1) body s = (forRangeM n body s).bind (body n) := by
  simpa only [forRangeM, Nat.zero_add] using forRangeFromM_succ_back 0 n body s

/-- Index-independent `forRangeFromM` reduces to `repeatM`. -/
theorem forRangeFromM_const {σ : Type} (step : σ → MProg σ) :
    ∀ (start count : Nat) (s : σ),
      forRangeFromM start count (fun _ t => step t) s = repeatM count step s
  | _, 0, _ => rfl
  | start, count + 1, s => by
      simp only [forRangeFromM_succ, repeatM_succ]
      congr 1
      funext s'
      exact forRangeFromM_const step (start + 1) count s'

/-- Splitting law for `repeatM`. -/
theorem repeatM_add {σ : Type} (m n : Nat) (step : σ → MProg σ) (s : σ) :
    repeatM (m + n) step s = (repeatM m step s).bind (repeatM n step) := by
  have h := forRangeFromM_add m n 0 (fun _ t => step t) s
  rw [forRangeFromM_const, forRangeFromM_const] at h
  have htail : forRangeFromM (0 + m) n (fun _ t => step t) = repeatM n step := by
    funext x
    exact forRangeFromM_const step (0 + m) n x
  rwa [htail] at h

/-- Exact `forRangeM` specialization of `forRangeFromM_add`. -/
theorem forRangeM_add {σ : Type} (m n : Nat) (body : Nat → σ → MProg σ) (s : σ) :
    forRangeM (m + n) body s = (forRangeM m body s).bind (forRangeFromM m n body) := by
  simpa only [forRangeM, Nat.zero_add] using forRangeFromM_add m n 0 body s

@[simp] theorem whileStepM_zero {σ ρ : Type}
    (step : σ → MProg (VDec.High.LoopStep σ ρ)) (s : σ) :
    whileStepM step 0 s = .fail := rfl

@[simp] theorem whileStepM_succ {σ ρ : Type}
    (step : σ → MProg (VDec.High.LoopStep σ ρ)) (fuel : Nat) (s : σ) :
    whileStepM step (fuel + 1) s =
      (step s).bind (fun
        | .cont s' => whileStepM step fuel s'
        | .done r => .ret r) := rfl

/-- Pointwise congruence between two `whileStepM` loops with equal step functions. -/
theorem whileStepM_congr {σ ρ : Type}
    (step₁ step₂ : σ → MProg (VDec.High.LoopStep σ ρ))
    (hstep : ∀ s, step₁ s = step₂ s) :
    ∀ (fuel : Nat) (s : σ),
      whileStepM step₁ fuel s = whileStepM step₂ fuel s
  | 0, _ => rfl
  | fuel + 1, s => by
      simp only [whileStepM_succ, hstep s]
      congr 1
      funext res
      cases res with
      | cont s' => exact whileStepM_congr step₁ step₂ hstep fuel s'
      | done _ => rfl

/-- Express `whilePureCondM` directly as an instance of `whileStepM`. -/
theorem whilePureCondM_eq_whileStepM {σ : Type} (cond : σ → Bool) (body : σ → MProg σ) :
    ∀ (fuel : Nat) (s : σ),
      whilePureCondM cond body fuel s =
        whileStepM (fun t =>
          if cond t then (body t).map VDec.High.LoopStep.cont else .ret (.done t)) fuel s
  | 0, _ => rfl
  | fuel + 1, s => by
      simp only [whilePureCondM_succ, whileStepM_succ]
      cases cond s with
      | false =>
          simp only [Bool.false_eq_true, ↓reduceIte, MProg.ret_bind]
      | true =>
          simp only [↓reduceIte, MProg.map, MProg.bind_assoc, MProg.ret_bind]
          congr 1
          funext s'
          exact whilePureCondM_eq_whileStepM cond body fuel s'

/-- Express `whileM` directly as an instance of `whileStepM`. -/
theorem whileM_eq_whileStepM {σ : Type} (cond : σ → MProg Bool) (body : σ → MProg σ) :
    ∀ (fuel : Nat) (s : σ),
      whileM cond body fuel s =
        whileStepM (fun t =>
          (cond t).bind fun b =>
            if b then (body t).map VDec.High.LoopStep.cont else .ret (.done t)) fuel s
  | 0, _ => rfl
  | fuel + 1, s => by
      simp only [whileM_succ, whileStepM_succ, MProg.bind_assoc]
      congr 1
      funext b
      cases b with
      | false =>
          simp only [Bool.false_eq_true, ↓reduceIte, MProg.ret_bind]
      | true =>
          simp only [↓reduceIte, MProg.map, MProg.bind_assoc, MProg.ret_bind]
          congr 1
          funext s'
          exact whileM_eq_whileStepM cond body fuel s'

/-- Equality bridge connecting any 1-fuel-per-iteration recursive function `f : Nat → σ → MProg ρ`
    satisfying the `LoopStep` step equation to `whileStepM step`. -/
theorem whileStepM_eq_of_rec {σ ρ : Type}
    (f : Nat → σ → MProg ρ)
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (h0 : ∀ s, f 0 s = .fail)
    (hsucc : ∀ fuel s, f (fuel + 1) s =
      (step s).bind (fun
        | .cont s' => f fuel s'
        | .done r => .ret r)) :
    ∀ (fuel : Nat) (s : σ), f fuel s = whileStepM step fuel s
  | 0, s => h0 s
  | fuel + 1, s => by
      rw [hsucc, whileStepM_succ]
      congr 1
      funext res
      cases res with
      | cont s' => exact whileStepM_eq_of_rec f step h0 hsucc fuel s'
      | done _ => rfl

private theorem whileStepM_eq_of_rec_k_aux {σ ρ : Type}
    (f : Nat → σ → MProg ρ)
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (k : Nat)
    (hsmall : ∀ r, r < k → ∀ s, f r s = .fail)
    (hstep : ∀ fuel s, f (fuel + k) s =
      (step s).bind (fun
        | .cont s' => f fuel s'
        | .done r => .ret r)) :
    ∀ iters r, r < k → ∀ s, f (iters * k + r) s = whileStepM step iters s
  | 0, r, hr, s => by
      simp only [Nat.zero_mul, Nat.zero_add, whileStepM_zero]
      exact hsmall r hr s
  | iters + 1, r, hr, s => by
      have hmul : (iters + 1) * k + r = (iters * k + r) + k := by
        rw [Nat.add_mul, Nat.one_mul, Nat.add_right_comm]
      rw [hmul, hstep, whileStepM_succ]
      congr 1
      funext res
      cases res with
      | cont s' => exact whileStepM_eq_of_rec_k_aux f step k hsmall hstep iters r hr s'
      | done _ => rfl

/-- Equality bridge connecting any `k`-fuel-per-iteration recursive function `f : Nat → σ → MProg ρ`
    (`k > 0`) to `whileStepM step (fuel / k)`. -/
theorem whileStepM_eq_of_rec_k {σ ρ : Type}
    (f : Nat → σ → MProg ρ)
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (k : Nat) (hk : 0 < k)
    (hsmall : ∀ r, r < k → ∀ s, f r s = .fail)
    (hstep : ∀ fuel s, f (fuel + k) s =
      (step s).bind (fun
        | .cont s' => f fuel s'
        | .done r => .ret r))
    (fuel : Nat) (s : σ) :
    f fuel s = whileStepM step (fuel / k) s := by
  have hdiv : (fuel / k) * k + fuel % k = fuel := by
    rw [Nat.mul_comm]; exact Nat.div_add_mod fuel k
  have h := whileStepM_eq_of_rec_k_aux f step k hsmall hstep
    (fuel / k) (fuel % k) (Nat.mod_lt fuel hk) s
  rwa [hdiv] at h

/-- Pure evaluation of `whileStepM` reduces directly to `VDec.High.whileStepFuel`. -/
theorem evalMProgPure_whileStepM {σ ρ : Type}
    (ro : List ReadRegion) (step : σ → MProg (VDec.High.LoopStep σ ρ)) :
    ∀ (fuel : Nat) (s : σ) (rw : List RWRegion),
      evalMProgPure ro (whileStepM step fuel s) rw =
        VDec.High.whileStepFuel
          (fun p : σ × List RWRegion =>
            (evalMProgPure ro (step p.1) p.2).map fun
              | (.cont s', rw') => .cont (s', rw')
              | (.done r, rw') => .done (r, rw'))
          fuel (s, rw)
  | 0, _, _ => rfl
  | fuel + 1, s, rw => by
      rw [whileStepM_succ, evalMProgPure_bind, VDec.High.whileStepFuel_succ]
      cases heval : evalMProgPure ro (step s) rw with
      | none => rfl
      | some res =>
          rcases res with ⟨ls, rw'⟩
          cases ls with
          | done r => rfl
          | cont s' =>
              simp only [Option.map_some, Option.bind_some]
              exact evalMProgPure_whileStepM ro step fuel s' rw'

/-! ## Hoare-Logic Rules over `VDec.Extract.MProgOk` -/

/-! ### Typed Field & Slice Read/Write Rules -/

/-- General `MProgOk` continuation rule for `readFieldM` via `VDec.High.readFieldRW`. -/
theorem MProgOk.readFieldM_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {l : FieldLens α} {base : BitVec 64} {k : α → MProg β}
    {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp} {v : α}
    (hread : readFieldRW l (sepRegionsToMem ro) rw base = some v)
    (hk : MProgOk callees ro tailPost (k v) rw P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.readFieldM l base).bind k) rw P Q tailReclaim := by
  simp only [Transfer.readFieldM, MProg.load, MProg.map, MProg.bind]
  unfold readFieldRW at hread
  cases hmem : readStateMem (sepRegionsToMem ro) rw (base + BitVec.ofNat 64 l.off) l.width with
  | none => simp [hmem] at hread
  | some bs =>
      simp only [hmem, Option.map_some, Option.some.injEq] at hread
      subst hread
      exact MProgOk.readMem hmem hk

/-- Standalone `MProgOk` rule for `readFieldM` via `VDec.High.readFieldRW`. -/
theorem MProgOk.readFieldM {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {l : FieldLens α} {base : BitVec 64}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} {v : α}
    (hread : readFieldRW l (sepRegionsToMem ro) rw base = some v)
    (hpost : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q v rw) :
    MProgOk callees ro tailPost (Transfer.readFieldM l base) rw P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.readFieldM l base)]
  exact MProgOk.readFieldM_bind hread (MProgOk.ret hpost)

/-- Head-region `MProgOk` continuation rule for `readFieldM`. -/
theorem MProgOk.readFieldM_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {l : FieldLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {k : α → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp} {v : α}
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64)
    (hval : readOptField l obs = some v)
    (hk : MProgOk callees ro tailPost (k v) ((base, obs) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.readFieldM l base).bind k) ((base, obs) :: rest) P Q tailReclaim := by
  have hread : readFieldRW l (sepRegionsToMem ro) ((base, obs) :: rest) base = some v := by
    rw [readFieldRW_head l (sepRegionsToMem ro) base obs rest hbnd hoff]
    exact hval
  exact MProgOk.readFieldM_bind hread hk

/-- Head-region standalone `MProgOk` rule for `readFieldM`. -/
theorem MProgOk.readFieldM_head {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {l : FieldLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} {v : α}
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64)
    (hval : readOptField l obs = some v)
    (hpost : rwRegionsOwn ((base, obs) :: rest) ∗ regionsOwn ro ∗ P ⊢ |==>
      Q v ((base, obs) :: rest)) :
    MProgOk callees ro tailPost (Transfer.readFieldM l base) ((base, obs) :: rest) P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.readFieldM l base)]
  exact MProgOk.readFieldM_head_bind hbnd hoff hval (MProgOk.ret hpost)

/-- General `MProgOk` continuation rule for `writeFieldM` via `VDec.High.writeFieldRW`. -/
theorem MProgOk.writeFieldM_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {l : FieldLens α} {base : BitVec 64} {v : α} {k : Unit → MProg β}
    {rw rw' : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hwrite : writeFieldRW l rw base v = some rw')
    (hk : MProgOk callees ro tailPost (k ()) rw' P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.writeFieldM l base v).bind k) rw P Q tailReclaim := by
  simp only [Transfer.writeFieldM, MProg.store, MProg.bind]
  exact MProgOk.writeMem hwrite hk

/-- Standalone `MProgOk` rule for `writeFieldM` via `VDec.High.writeFieldRW`. -/
theorem MProgOk.writeFieldM {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {l : FieldLens α} {base : BitVec 64} {v : α}
    {rw rw' : List RWRegion} {P : SepProp} {Q : Unit → List RWRegion → SepProp}
    (hwrite : writeFieldRW l rw base v = some rw')
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ P ⊢ |==> Q () rw') :
    MProgOk callees ro tailPost (Transfer.writeFieldM l base v) rw P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.writeFieldM l base v)]
  exact MProgOk.writeFieldM_bind hwrite (MProgOk.ret hpost)

/-- Head-region `MProgOk` continuation rule for `writeFieldM`. -/
theorem MProgOk.writeFieldM_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {l : FieldLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {v : α} {k : Unit → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64)
    (hk : MProgOk callees ro tailPost (k ()) ((base, writeOptField l obs v) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.writeFieldM l base v).bind k) ((base, obs) :: rest) P Q tailReclaim :=
  MProgOk.writeFieldM_bind (writeFieldRW_head l base obs rest v hbnd hoff) hk

/-- Head-region standalone `MProgOk` rule for `writeFieldM`. -/
theorem MProgOk.writeFieldM_head {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {l : FieldLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {v : α}
    {P : SepProp} {Q : Unit → List RWRegion → SepProp}
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64)
    (hpost : rwRegionsOwn ((base, writeOptField l obs v) :: rest) ∗ regionsOwn ro ∗ P ⊢ |==>
      Q () ((base, writeOptField l obs v) :: rest)) :
    MProgOk callees ro tailPost (Transfer.writeFieldM l base v) ((base, obs) :: rest) P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.writeFieldM l base v)]
  exact MProgOk.writeFieldM_head_bind hbnd hoff (MProgOk.ret hpost)

/-- General `MProgOk` continuation rule for bounds-checked `ArrayLens` reads via `readElemRW`. -/
theorem MProgOk.readElemM_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {arr : ArrayLens α} {base : BitVec 64} {idx : Nat} {k : α → MProg β}
    {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp} {v : α}
    (hread : readElemRW arr (sepRegionsToMem ro) rw base idx = some v)
    (hk : MProgOk callees ro tailPost (k v) rw P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.readElemM arr base idx).bind k) rw P Q tailReclaim := by
  by_cases hidx : idx < arr.count
  · rw [readElemM_of_lt arr base hidx]
    rw [readElemRW_of_lt arr (sepRegionsToMem ro) rw base hidx] at hread
    exact MProgOk.readFieldM_bind hread hk
  · rw [readElemRW_of_ge arr (sepRegionsToMem ro) rw base (Nat.le_of_not_lt hidx)] at hread
    cases hread

/-- Standalone `MProgOk` Hoare rule for bounds-checked `ArrayLens` reads (`readElemM`). -/
theorem readElemM_ok {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {arr : ArrayLens α} {base : BitVec 64} {idx : Nat}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} {v : α}
    (hread : readElemRW arr (sepRegionsToMem ro) rw base idx = some v)
    (hpost : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q v rw) :
    MProgOk callees ro tailPost (Transfer.readElemM arr base idx) rw P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.readElemM arr base idx)]
  exact MProgOk.readElemM_bind hread (MProgOk.ret hpost)

/-- Alias for `readElemM_ok` matching `MProgOk.readFieldM` dot-notation. -/
theorem MProgOk.readElemM {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {arr : ArrayLens α} {base : BitVec 64} {idx : Nat}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} {v : α}
    (hread : readElemRW arr (sepRegionsToMem ro) rw base idx = some v)
    (hpost : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q v rw) :
    MProgOk callees ro tailPost (Transfer.readElemM arr base idx) rw P Q tailReclaim :=
  readElemM_ok hread hpost

/-- Head-region `MProgOk` continuation rule for bounds-checked `ArrayLens` reads. -/
theorem MProgOk.readElemM_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {arr : ArrayLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {idx : Nat} {k : α → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp} {v : α}
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64)
    (hval : readOptElem arr obs idx = some v)
    (hk : MProgOk callees ro tailPost (k v) ((base, obs) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.readElemM arr base idx).bind k)
      ((base, obs) :: rest) P Q tailReclaim := by
  by_cases hidx : idx < arr.count
  · have hwithin := arr.elemAt_within_totalSpan hidx
    rw [readElemM_of_lt arr base hidx]
    simp only [readOptElem, hidx, ↓reduceIte] at hval
    exact MProgOk.readFieldM_head_bind (Nat.le_trans hwithin htotal) (by omega) hval hk
  · simp only [readOptElem, hidx, ↓reduceIte] at hval
    cases hval

/-- Head-region standalone `MProgOk` rule for bounds-checked `ArrayLens` reads. -/
theorem MProgOk.readElemM_head {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {arr : ArrayLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {idx : Nat}
    {P : SepProp} {Q : α → List RWRegion → SepProp} {v : α}
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64)
    (hval : readOptElem arr obs idx = some v)
    (hpost : rwRegionsOwn ((base, obs) :: rest) ∗ regionsOwn ro ∗ P ⊢ |==>
      Q v ((base, obs) :: rest)) :
    MProgOk callees ro tailPost (Transfer.readElemM arr base idx) ((base, obs) :: rest) P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.readElemM arr base idx)]
  exact MProgOk.readElemM_head_bind htotal htotal64 hval (MProgOk.ret hpost)

/-- General `MProgOk` continuation rule for bounds-checked `ArrayLens` writes via `writeElemRW`. -/
theorem MProgOk.writeElemM_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {arr : ArrayLens α} {base : BitVec 64} {idx : Nat} {v : α} {k : Unit → MProg β}
    {rw rw' : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hwrite : writeElemRW arr rw base idx v = some rw')
    (hk : MProgOk callees ro tailPost (k ()) rw' P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.writeElemM arr base idx v).bind k) rw P Q tailReclaim := by
  by_cases hidx : idx < arr.count
  · rw [writeElemM_of_lt arr base v hidx]
    rw [writeElemRW_of_lt arr rw base v hidx] at hwrite
    exact MProgOk.writeFieldM_bind hwrite hk
  · rw [writeElemRW_of_ge arr rw base v (Nat.le_of_not_lt hidx)] at hwrite
    cases hwrite

/-- Standalone `MProgOk` Hoare rule for bounds-checked `ArrayLens` writes (`writeElemM`). -/
theorem writeElemM_ok {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {arr : ArrayLens α} {base : BitVec 64} {idx : Nat} {v : α}
    {rw rw' : List RWRegion} {P : SepProp} {Q : Unit → List RWRegion → SepProp}
    (hwrite : writeElemRW arr rw base idx v = some rw')
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ P ⊢ |==> Q () rw') :
    MProgOk callees ro tailPost (Transfer.writeElemM arr base idx v) rw P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.writeElemM arr base idx v)]
  exact MProgOk.writeElemM_bind hwrite (MProgOk.ret hpost)

/-- Alias for `writeElemM_ok` matching `MProgOk.writeFieldM` dot-notation. -/
theorem MProgOk.writeElemM {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {arr : ArrayLens α} {base : BitVec 64} {idx : Nat} {v : α}
    {rw rw' : List RWRegion} {P : SepProp} {Q : Unit → List RWRegion → SepProp}
    (hwrite : writeElemRW arr rw base idx v = some rw')
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ P ⊢ |==> Q () rw') :
    MProgOk callees ro tailPost (Transfer.writeElemM arr base idx v) rw P Q tailReclaim :=
  writeElemM_ok hwrite hpost

/-- Head-region `MProgOk` continuation rule for bounds-checked `ArrayLens` writes. -/
theorem MProgOk.writeElemM_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {arr : ArrayLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {idx : Nat} {v : α} {k : Unit → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hidx : idx < arr.count)
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64)
    (hk : MProgOk callees ro tailPost (k ())
      ((base, writeOptField (arr.elemAt idx) obs v) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((Transfer.writeElemM arr base idx v).bind k)
      ((base, obs) :: rest) P Q tailReclaim := by
  have hwithin := arr.elemAt_within_totalSpan hidx
  rw [writeElemM_of_lt arr base v hidx]
  exact MProgOk.writeFieldM_head_bind (Nat.le_trans hwithin htotal) (by omega) hk

/-- Head-region standalone `MProgOk` rule for bounds-checked `ArrayLens` writes. -/
theorem MProgOk.writeElemM_head {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {arr : ArrayLens α} {base : BitVec 64} {obs : List (Option (BitVec 8))}
    {rest : List RWRegion} {idx : Nat} {v : α}
    {P : SepProp} {Q : Unit → List RWRegion → SepProp}
    (hidx : idx < arr.count)
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64)
    (hpost : rwRegionsOwn ((base, writeOptField (arr.elemAt idx) obs v) :: rest) ∗
      regionsOwn ro ∗ P ⊢ |==>
      Q () ((base, writeOptField (arr.elemAt idx) obs v) :: rest)) :
    MProgOk callees ro tailPost (Transfer.writeElemM arr base idx v) ((base, obs) :: rest) P Q tailReclaim := by
  rw [← MProg.bind_ret (Transfer.writeElemM arr base idx v)]
  exact MProgOk.writeElemM_head_bind hidx htotal htotal64 (MProgOk.ret hpost)

/-- Head-region continuation rule for `readElem8M`. -/
theorem MProgOk.readElem8M_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rest : List RWRegion}
    {i : Nat} {v : BitVec 8} {k : BitVec 8 → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hi : i + 1 ≤ obs.length) (hoff : i < 2 ^ 64)
    (hval : readElem8 obs i = some v)
    (hk : MProgOk callees ro tailPost (k v) ((base, obs) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((readElem8M base i).bind k) ((base, obs) :: rest) P Q tailReclaim :=
  MProgOk.readFieldM_head_bind (l := FieldLens.u8 i) hi hoff hval hk

/-- Head-region continuation rule for `writeElem8M`. -/
theorem MProgOk.writeElem8M_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rest : List RWRegion}
    {i : Nat} {v : BitVec 8} {k : Unit → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hi : i + 1 ≤ obs.length) (hoff : i < 2 ^ 64)
    (hk : MProgOk callees ro tailPost (k ()) ((base, writeElem8 obs i v) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((writeElem8M base i v).bind k) ((base, obs) :: rest) P Q tailReclaim :=
  MProgOk.writeFieldM_head_bind (l := FieldLens.u8 i) hi hoff hk

/-- Head-region continuation rule for `readElem32M`. -/
theorem MProgOk.readElem32M_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rest : List RWRegion}
    {i : Nat} {v : BitVec 32} {k : BitVec 32 → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hi : 4 * i + 4 ≤ obs.length) (hoff : 4 * i < 2 ^ 64)
    (hval : readElem32 obs i = some v)
    (hk : MProgOk callees ro tailPost (k v) ((base, obs) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((readElem32M base i).bind k) ((base, obs) :: rest) P Q tailReclaim :=
  MProgOk.readFieldM_head_bind (l := FieldLens.u32 (4 * i)) hi hoff hval hk

/-- Head-region continuation rule for `writeElem32M`. -/
theorem MProgOk.writeElem32M_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rest : List RWRegion}
    {i : Nat} {v : BitVec 32} {k : Unit → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hi : 4 * i + 4 ≤ obs.length) (hoff : 4 * i < 2 ^ 64)
    (hk : MProgOk callees ro tailPost (k ()) ((base, writeElem32 obs i v) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((writeElem32M base i v).bind k) ((base, obs) :: rest) P Q tailReclaim :=
  MProgOk.writeFieldM_head_bind (l := FieldLens.u32 (4 * i)) hi hoff hk

/-- Head-region continuation rule for `readElem64M`. -/
theorem MProgOk.readElem64M_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rest : List RWRegion}
    {i : Nat} {v : BitVec 64} {k : BitVec 64 → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hi : 8 * i + 8 ≤ obs.length) (hoff : 8 * i < 2 ^ 64)
    (hval : readElem64 obs i = some v)
    (hk : MProgOk callees ro tailPost (k v) ((base, obs) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((readElem64M base i).bind k) ((base, obs) :: rest) P Q tailReclaim :=
  MProgOk.readFieldM_head_bind (l := FieldLens.u64 (8 * i)) hi hoff hval hk

/-- Head-region continuation rule for `writeElem64M`. -/
theorem MProgOk.writeElem64M_head_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {base : BitVec 64} {obs : List (Option (BitVec 8))} {rest : List RWRegion}
    {i : Nat} {v : BitVec 64} {k : Unit → MProg β}
    {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hi : 8 * i + 8 ≤ obs.length) (hoff : 8 * i < 2 ^ 64)
    (hk : MProgOk callees ro tailPost (k ()) ((base, writeElem64 obs i v) :: rest) P Q tailReclaim) :
    MProgOk callees ro tailPost ((writeElem64M base i v).bind k) ((base, obs) :: rest) P Q tailReclaim :=
  MProgOk.writeFieldM_head_bind (l := FieldLens.u64 (8 * i)) hi hoff hk

/-! ### Branching & Loop Hoare Rules -/

/-- Boolean branching rule for `MProgOk`. -/
theorem MProgOk.ite {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {c : Bool} {p1 p2 : MProg α} {rw : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (ht : c = true → MProgOk callees ro tailPost p1 rw P Q tailReclaim)
    (hf : c = false → MProgOk callees ro tailPost p2 rw P Q tailReclaim) :
    MProgOk callees ro tailPost (if c then p1 else p2) rw P Q tailReclaim := by
  cases hc : c
  · simpa only [Bool.false_eq_true, ↓reduceIte] using hf hc
  · simpa only [↓reduceIte] using ht hc

/-- Decidable `Prop` branching rule for `MProgOk`. -/
theorem MProgOk.ite_prop {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {c : Prop} [Decidable c] {p1 p2 : MProg α} {rw : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (ht : c → MProgOk callees ro tailPost p1 rw P Q tailReclaim)
    (hf : ¬ c → MProgOk callees ro tailPost p2 rw P Q tailReclaim) :
    MProgOk callees ro tailPost (if c then p1 else p2) rw P Q tailReclaim := by
  by_cases hc : c
  · simpa only [hc, ↓reduceIte] using ht hc
  · simpa only [hc, ↓reduceIte] using hf hc

/-- Inductive invariant + decreasing measure rule for `whilePureCondM` (zero manual fuel induction).
    Requires `m s < fuel` on entry and proves the postcondition holds with `cond s' = false`. -/
theorem MProgOk.whilePureCondM_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ : Type}
    (cond : σ → Bool) (body : σ → MProg σ)
    (Inv : σ → List RWRegion → SepProp) (m : σ → Nat)
    (hstep : ∀ s rw, cond s = true →
      MProgOk callees ro tailPost (body s) rw (Inv s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ ⌜m s' < m s⌝ ∗ Inv s' rw') tailReclaim) :
    ∀ {fuel : Nat} {s : σ} {rw : List RWRegion},
      m s < fuel →
      MProgOk callees ro tailPost (whilePureCondM cond body fuel s) rw (Inv s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ ⌜cond s' = false⌝ ∗ Inv s' rw') tailReclaim
  | 0, s, _, hfuel => by omega
  | fuel + 1, s, rw, hfuel => by
      simp only [whilePureCondM_succ]
      apply MProgOk.ite
      · intro hcond
        refine MProgOk.bind (hstep s rw hcond) ?_
        intro s' rw'
        apply MProgOk.pure_left
        intro hlt
        exact MProgOk.whilePureCondM_inv cond body Inv m hstep (by omega)
      · intro hcond
        apply MProgOk.ret
        have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ Inv s rw ⊢
            rwRegionsOwn rw ∗ regionsOwn ro ∗ ⌜cond s = false⌝ ∗ Inv s rw := by
          refine sepConj_mono Entails.rfl (sepConj_mono Entails.rfl ?_)
          exact pure_sepConj_intro_left hcond Entails.rfl
        exact Entails.trans h1 (bupd_intro _)

/-- Postcondition-weakened variant of `MProgOk.whilePureCondM_inv`. -/
theorem MProgOk.whilePureCondM_inv_post {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ : Type}
    (cond : σ → Bool) (body : σ → MProg σ)
    (Inv : σ → List RWRegion → SepProp) (m : σ → Nat)
    {Q : σ → List RWRegion → SepProp}
    (hstep : ∀ s rw, cond s = true →
      MProgOk callees ro tailPost (body s) rw (Inv s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ ⌜m s' < m s⌝ ∗ Inv s' rw') tailReclaim)
    (hpost : ∀ s' rw', cond s' = false →
      rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv s' rw' ⊢ |==> Q s' rw')
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : m s < fuel) :
    MProgOk callees ro tailPost (whilePureCondM cond body fuel s) rw (Inv s rw) Q tailReclaim := by
  refine MProgOk.conseq Entails.rfl ?_ (fun _ => Entails.rfl)
    (MProgOk.whilePureCondM_inv cond body Inv m hstep hfuel)
  intro s' rw'
  have h1 : rwRegionsOwn rw' ∗ regionsOwn ro ∗ ⌜cond s' = false⌝ ∗ Inv s' rw' ⊢
      ⌜cond s' = false⌝ ∗ (rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv s' rw') := by sep_perm
  exact Entails.trans h1 (pure_sepConj_elim_left (fun hc => hpost s' rw' hc))

/-- Inductive invariant + decreasing measure rule for effectful-condition `whileM`. -/
theorem MProgOk.whileM_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ : Type}
    (cond : σ → MProg Bool) (body : σ → MProg σ)
    (Inv : σ → List RWRegion → SepProp)
    (InvPostCond : Bool → σ → List RWRegion → SepProp)
    (m : σ → Nat)
    (hcond : ∀ s rw,
      MProgOk callees ro tailPost (cond s) rw (Inv s rw)
        (fun b rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ InvPostCond b s rw') tailReclaim)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (body s) rw (InvPostCond true s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ ⌜m s' < m s⌝ ∗ Inv s' rw') tailReclaim) :
    ∀ {fuel : Nat} {s : σ} {rw : List RWRegion},
      m s < fuel →
      MProgOk callees ro tailPost (whileM cond body fuel s) rw (Inv s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ InvPostCond false s' rw') tailReclaim
  | 0, s, _, hfuel => by omega
  | fuel + 1, s, rw, hfuel => by
      simp only [whileM_succ]
      refine MProgOk.bind (hcond s rw) ?_
      intro b rw1
      cases b
      · simp only [Bool.false_eq_true, ↓reduceIte]
        exact MProgOk.ret (bupd_intro _)
      · simp only [↓reduceIte]
        refine MProgOk.bind (hstep s rw1) ?_
        intro s' rw2
        apply MProgOk.pure_left
        intro hlt
        exact MProgOk.whileM_inv cond body Inv InvPostCond m hcond hstep (by omega)

/-- General Hoare invariant + decreasing measure rule for `whileStepM` allowing the measure
    `meas` to depend on both pure loop state `σ` and mutable read-write regions `rw` (supporting
    multi-block, multi-exit, nested monadic loops with calls, allocas, and field/array lenses). -/
theorem whileStepM_ok_rw {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ ρ : Type}
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → List RWRegion → Nat)
    (Post : ρ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' rw' < meas s rw⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim) :
    ∀ {fuel : Nat} {s : σ} {rw : List RWRegion},
      meas s rw < fuel →
      MProgOk callees ro tailPost (whileStepM step fuel s) rw (Inv s rw)
        (fun r rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post r rw') tailReclaim
  | 0, s, rw, hfuel => by omega
  | fuel + 1, s, rw, hfuel => by
      simp only [whileStepM_succ]
      refine MProgOk.bind (hstep s rw) ?_
      intro res rw'
      cases res with
      | cont s' =>
          apply MProgOk.pure_left
          intro hlt
          exact whileStepM_ok_rw step Inv meas Post hstep (by omega)
      | done r =>
          exact MProgOk.ret (bupd_intro _)

/-- General Hoare invariant + decreasing measure rule for `whileStepM` (zero manual fuel
    induction). Supports multi-block, multi-exit, `break`/`continue`, and nested monadic loops
    with calls, allocas, `readFieldM`/`writeFieldM`, and `readElemM`/`writeElemM`. -/
theorem whileStepM_ok {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ ρ : Type}
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → Nat)
    (Post : ρ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' < meas s⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim)
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : meas s < fuel) :
    MProgOk callees ro tailPost (whileStepM step fuel s) rw (Inv s rw)
      (fun r rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post r rw') tailReclaim :=
  whileStepM_ok_rw step Inv (fun t _ => meas t) Post hstep hfuel

/-- Postcondition-weakened variant of `whileStepM_ok`. -/
theorem whileStepM_ok_post {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ ρ : Type}
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → Nat)
    (Post : ρ → List RWRegion → SepProp)
    {Q : ρ → List RWRegion → SepProp}
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' < meas s⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim)
    (hpost : ∀ r rw', rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post r rw' ⊢ |==> Q r rw')
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : meas s < fuel) :
    MProgOk callees ro tailPost (whileStepM step fuel s) rw (Inv s rw) Q tailReclaim :=
  MProgOk.conseq Entails.rfl hpost (fun _ => Entails.rfl)
    (whileStepM_ok step Inv meas Post hstep hfuel)

/-- Alias for `whileStepM_ok` matching `MProgOk.whilePureCondM_inv` / `MProgOk.whileM_inv`. -/
theorem MProgOk.whileStepM_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ ρ : Type}
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → Nat)
    (Post : ρ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step s) rw (Inv s rw)
        (fun res rw' =>
          rwRegionsOwn rw' ∗ regionsOwn ro ∗
            match res with
            | .cont s' => ⌜meas s' < meas s⌝ ∗ Inv s' rw'
            | .done r => Post r rw') tailReclaim)
    {fuel : Nat} {s : σ} {rw : List RWRegion}
    (hfuel : meas s < fuel) :
    MProgOk callees ro tailPost (whileStepM step fuel s) rw (Inv s rw)
      (fun r rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Post r rw') tailReclaim :=
  whileStepM_ok step Inv meas Post hstep hfuel

/-- Indexed loop Hoare invariant rule for `forRangeFromM`. -/
theorem MProgOk.forRangeFromM_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ : Type}
    (start count : Nat) (body : Nat → σ → MProg σ)
    (Inv : Nat → σ → List RWRegion → SepProp)
    (hstep : ∀ i s rw, start ≤ i → i < start + count →
      MProgOk callees ro tailPost (body i s) rw (Inv i s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (i + 1) s' rw') tailReclaim) :
    ∀ {s : σ} {rw : List RWRegion},
      MProgOk callees ro tailPost (forRangeFromM start count body s) rw (Inv start s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (start + count) s' rw') tailReclaim := by
  induction count generalizing start with
  | zero =>
      intro s rw
      simp only [forRangeFromM_zero, Nat.add_zero]
      exact MProgOk.ret (bupd_intro _)
  | succ count ih =>
      intro s rw
      simp only [forRangeFromM_succ]
      refine MProgOk.bind (hstep start s rw (Nat.le_refl _) (by omega)) ?_
      intro s' rw'
      have hsub : ∀ i t rw0, start + 1 ≤ i → i < (start + 1) + count →
          MProgOk callees ro tailPost (body i t) rw0 (Inv i t rw0)
            (fun s'' rw'' => rwRegionsOwn rw'' ∗ regionsOwn ro ∗ Inv (i + 1) s'' rw'') tailReclaim :=
        fun i t rw0 hlo hhi => hstep i t rw0 (by omega) (by omega)
      have hgoal := ih (start + 1) hsub (s := s') (rw := rw')
      have heq : (start + 1) + count = start + (count + 1) := by omega
      rwa [heq] at hgoal

/-- Indexed loop Hoare invariant rule for `forRangeM`. -/
theorem MProgOk.forRangeM_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ : Type}
    (n : Nat) (body : Nat → σ → MProg σ)
    (Inv : Nat → σ → List RWRegion → SepProp)
    (hstep : ∀ i s rw, i < n →
      MProgOk callees ro tailPost (body i s) rw (Inv i s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (i + 1) s' rw') tailReclaim)
    {s : σ} {rw : List RWRegion} :
    MProgOk callees ro tailPost (forRangeM n body s) rw (Inv 0 s rw)
      (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv n s' rw') tailReclaim := by
  have h := MProgOk.forRangeFromM_inv 0 n body Inv (fun i t rw0 _ hhi => hstep i t rw0 (by omega))
    (s := s) (rw := rw)
  simpa only [forRangeM, Nat.zero_add] using h

/-- Step-indexed loop Hoare invariant rule for `repeatM`. -/
theorem MProgOk.repeatM_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ : Type}
    (k : Nat) (step : σ → MProg σ)
    (Inv : Nat → σ → List RWRegion → SepProp)
    (hstep : ∀ i s rw, i < k →
      MProgOk callees ro tailPost (step s) rw (Inv i s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (i + 1) s' rw') tailReclaim)
    {s : σ} {rw : List RWRegion} :
    MProgOk callees ro tailPost (repeatM k step s) rw (Inv 0 s rw)
      (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv k s' rw') tailReclaim := by
  rw [← forRangeFromM_const step 0 k s]
  exact MProgOk.forRangeM_inv k (fun _ t => step t) Inv hstep

/-- Step-independent Hoare invariant rule for `repeatM`. -/
theorem MProgOk.repeatM_inv_const {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ : Type}
    (k : Nat) (step : σ → MProg σ)
    (Inv : σ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOk callees ro tailPost (step s) rw (Inv s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv s' rw') tailReclaim)
    {s : σ} {rw : List RWRegion} :
    MProgOk callees ro tailPost (repeatM k step s) rw (Inv s rw)
      (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv s' rw') tailReclaim :=
  MProgOk.repeatM_inv k step (fun _ t rw0 => Inv t rw0) (fun _ t rw0 _ => hstep t rw0)

/-! ### Framed Call Rules -/

/-- Ergonomic direct-call rule when the callee touches only a prefix `rwSub` of the read-write
    regions `rwSub ++ rwKeep` and a sub-frame `PSub` of `PSub ∗ PKeep`, automatically framing
    `rwKeep`, `regionsOwn ro`, and `PKeep` across the call. -/
theorem MProgOk.call_framed {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {rwSub rwKeep : List RWRegion} {PSub PKeep : SepProp}
    {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {RSub : SepProp}
    {rwSubOut : List Val → List RWRegion} {PSubOut : List Val → SepProp}
    (hcall : callees.hasCall sym spec)
    (hpre : rwRegionsOwn rwSub ∗ PSub ⊢ |==> (spec.pre args ∗ RSub))
    (hpost : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      spec.post args rv ∗ RSub ⊢ |==> (rwRegionsOwn (rwSubOut rv) ∗ PSubOut rv))
    (hk : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      MProgOk callees ro tailPost (k rv) (rwSubOut rv ++ rwKeep) (PSubOut rv ∗ PKeep) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args rc k) (rwSub ++ rwKeep) (PSub ∗ PKeep) Q tailReclaim := by
  refine MProgOk.call hcall
    (R := RSub ∗ rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep)
    (rwOf := fun rv => rwSubOut rv ++ rwKeep)
    (pOf := fun rv => PSubOut rv ∗ PKeep) ?_ ?_ hk
  · rw [rwRegionsOwn_append]
    have h1 : (rwRegionsOwn rwSub ∗ rwRegionsOwn rwKeep) ∗ regionsOwn ro ∗ (PSub ∗ PKeep) ⊢
        (rwRegionsOwn rwSub ∗ PSub) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) := by sep_perm
    have h2 : (rwRegionsOwn rwSub ∗ PSub) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) ⊢
        (|==> (spec.pre args ∗ RSub)) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) :=
      sepConj_mono hpre Entails.rfl
    have h3 : (|==> (spec.pre args ∗ RSub)) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) ⊢
        |==> ((spec.pre args ∗ RSub) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep)) :=
      bupd_frame_r _ _
    have h4 : (spec.pre args ∗ RSub) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) ⊢
        spec.pre args ∗ (RSub ∗ rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) := by sep_perm
    exact Entails.trans h1 (Entails.trans h2 (Entails.trans h3 (bupd_mono h4)))
  · intro rv hlen hi64
    rw [rwRegionsOwn_append]
    have h1 : spec.post args rv ∗ (RSub ∗ rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) ⊢
        (spec.post args rv ∗ RSub) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) := by sep_perm
    have h2 : (spec.post args rv ∗ RSub) ∗ (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) ⊢
        (|==> (rwRegionsOwn (rwSubOut rv) ∗ PSubOut rv)) ∗
          (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) :=
      sepConj_mono (hpost rv hlen hi64) Entails.rfl
    have h3 : (|==> (rwRegionsOwn (rwSubOut rv) ∗ PSubOut rv)) ∗
          (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) ⊢
        |==> ((rwRegionsOwn (rwSubOut rv) ∗ PSubOut rv) ∗
          (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep)) :=
      bupd_frame_r _ _
    have h4 : (rwRegionsOwn (rwSubOut rv) ∗ PSubOut rv) ∗
          (rwRegionsOwn rwKeep ∗ regionsOwn ro ∗ PKeep) ⊢
        (rwRegionsOwn (rwSubOut rv) ∗ rwRegionsOwn rwKeep) ∗ regionsOwn ro ∗
          (PSubOut rv ∗ PKeep) := by sep_perm
    exact Entails.trans h1 (Entails.trans h2 (Entails.trans h3 (bupd_mono h4)))

/-- Direct-call rule when the callee does not touch any `rw` or `ro` regions, only a sub-frame
    `PSub` of `PSub ∗ PKeep`. -/
theorem MProgOk.call_frame_rw {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {rw : List RWRegion} {PSub PKeep : SepProp}
    {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {RSub : SepProp} {PSubOut : List Val → SepProp}
    (hcall : callees.hasCall sym spec)
    (hpre : PSub ⊢ |==> (spec.pre args ∗ RSub))
    (hpost : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      spec.post args rv ∗ RSub ⊢ |==> PSubOut rv)
    (hk : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      MProgOk callees ro tailPost (k rv) rw (PSubOut rv ∗ PKeep) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args rc k) rw (PSub ∗ PKeep) Q tailReclaim := by
  have h := MProgOk.call_framed (tailReclaim := tailReclaim)
    (rwSub := []) (rwKeep := rw) (rwSubOut := fun _ => [])
    (PSub := PSub) (PKeep := PKeep) (PSubOut := PSubOut) (RSub := RSub)
    hcall
    (by
      simp only [rwRegionsOwn, emp_sepConj]
      exact hpre)
    (fun rv hlen hi64 => by
      simp only [rwRegionsOwn, emp_sepConj]
      exact hpost rv hlen hi64)
    (fun rv hlen hi64 => by
      simpa only [List.nil_append] using hk rv hlen hi64)
  simpa only [List.nil_append] using h

end VDec.Transfer
