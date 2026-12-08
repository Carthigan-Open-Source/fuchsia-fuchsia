/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.High.Control
public import ProofLib.VDec.Extract.MonadicSound
public import ProofLib.VDec.Transfer.Imperative
import ProofLib.Sep.Tactics
import ProofLib.VDec.IR.Tactics

/-!
# `Nat`-Indexed Counted Loops & Affine IV Transport (`ProofLib.VDec.High.NatLoops`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Eliminates `BitVec 64` induction-variable, stride, and overflow boilerplate for
  counted loops lifted by verified decompilation:
  1. `AffineIvNoWrap` and `BitVec 64 ↔ Nat` arithmetic transport lemmas.
  2. Pure value-level `valForLoop` and first-match search `valFind` with induction, `forRangePure`,
     `List.foldl`, and congruence lemmas.
  3. Direct bridges from `whileFuel` and `whileStepFuel` (pre-tested and post-tested) to
     `forRange` and `valFind` under unit-stride or affine-pointer invariants.
  4. `MProgOk` `Nat`-indexed loop rules (`forRangeM_nat_inv`, `forRangeM_affine_inv`,
     `forRangeM_of_valForLoop`, `forRangeM_frame_ro`).
-/

public section

set_option autoImplicit false

namespace VDec.High

universe u v w

open Carbon VDec.IR VDec.Extract VDec.Transfer

/-! ## 1. Core Definitions -/

/-- Affine induction variable no-wrap guard: guarantees `base + stride * i` never wraps modulo
    `2 ^ 64` for `0 ≤ i ≤ n`, so `ptr ≠ end` and `ptr <u end` exits are both equivalent to
    `i < n`. -/
@[expose] def AffineIvNoWrap (base : BitVec 64) (stride n : Nat) : Prop :=
  base.toNat + stride * n < 2 ^ 64

/-- Pure value-level counted loop `for i in 0..n` over accumulator `α`, passing the in-bounds
    proof `i < n` directly to `step`. -/
@[expose] def valForLoop {α : Type u} (n : Nat) (init : α)
    (step : (i : Nat) → i < n → α → α) : α :=
  Fin.foldl n (fun acc (idx : Fin n) => step idx.val idx.isLt acc) init

/-- First-match value-level search over `0..n`, returning the first `some r` produced by `check`
    or `none` if no index in `0..n` matches. -/
@[expose] def valFind {β : Type u} (n : Nat) (check : (i : Nat) → i < n → Option β) : Option β :=
  valForLoop n none fun i hi acc =>
    match acc with
    | some r => some r
    | none => check i hi


/-! ## 2. `BitVec 64 ↔ Nat` & `AffineIvNoWrap` Arithmetic Transport -/

theorem nat_bv64_toNat_ofNat {i : Nat} (hi : i < 2 ^ 64) :
    (BitVec.ofNat 64 i).toNat = i := by
  rw [BitVec.toNat_ofNat]
  exact Nat.mod_eq_of_lt hi

theorem nat_bv64_ofNat_lt_iff {a b : Nat} (ha : a < 2 ^ 64) (hb : b < 2 ^ 64) :
    BitVec.ofNat 64 a < BitVec.ofNat 64 b ↔ a < b := by
  simp only [BitVec.lt_def, nat_bv64_toNat_ofNat ha, nat_bv64_toNat_ofNat hb]

theorem nat_bv64_ofNat_le_iff {a b : Nat} (ha : a < 2 ^ 64) (hb : b < 2 ^ 64) :
    BitVec.ofNat 64 a ≤ BitVec.ofNat 64 b ↔ a ≤ b := by
  simp only [BitVec.le_def, nat_bv64_toNat_ofNat ha, nat_bv64_toNat_ofNat hb]

theorem nat_bv64_ofNat_eq_iff {a b : Nat} (ha : a < 2 ^ 64) (hb : b < 2 ^ 64) :
    BitVec.ofNat 64 a = BitVec.ofNat 64 b ↔ a = b := by
  refine ⟨fun h => ?_, fun h => by rw [h]⟩
  have hnat := congrArg BitVec.toNat h
  rwa [nat_bv64_toNat_ofNat ha, nat_bv64_toNat_ofNat hb] at hnat

theorem nat_bv64_ofNat_ne_iff {a b : Nat} (ha : a < 2 ^ 64) (hb : b < 2 ^ 64) :
    BitVec.ofNat 64 a ≠ BitVec.ofNat 64 b ↔ a ≠ b := by
  rw [ne_eq, ne_eq, nat_bv64_ofNat_eq_iff ha hb]

theorem nat_bv64_ofNat_add_one (i : Nat) :
    BitVec.ofNat 64 i + 1#64 = BitVec.ofNat 64 (i + 1) := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_add, BitVec.toNat_ofNat]
  rw [Nat.add_mod, Nat.mod_mod, Nat.mod_mod, ← Nat.add_mod]

theorem nat_bv64_mul_stride (i stride : Nat) :
    BitVec.ofNat 64 i * BitVec.ofNat 64 stride = BitVec.ofNat 64 (stride * i) := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_mul, BitVec.toNat_ofNat]
  rw [Nat.mul_mod, Nat.mod_mod, Nat.mod_mod, ← Nat.mul_mod, Nat.mul_comm]

theorem nat_bv64_shl_const (i sh : Nat) :
    BitVec.ofNat 64 i <<< BitVec.ofNat 64 sh = BitVec.ofNat 64 (2 ^ (sh % 2 ^ 64) * i) := by
  apply BitVec.eq_of_toNat_eq
  have hsh : (BitVec.ofNat 64 i <<< BitVec.ofNat 64 sh).toNat =
      ((BitVec.ofNat 64 i).toNat <<< (BitVec.ofNat 64 sh).toNat) % 2 ^ 64 :=
    BitVec.toNat_shiftLeft (x := BitVec.ofNat 64 i) (n := (BitVec.ofNat 64 sh).toNat)
  rw [hsh, BitVec.toNat_ofNat, BitVec.toNat_ofNat, BitVec.toNat_ofNat,
    Nat.shiftLeft_eq, Nat.mul_mod, Nat.mod_mod, ← Nat.mul_mod, Nat.mul_comm]

section AffineArith

variable {base : BitVec 64} {stride n m i : Nat}

theorem AffineIvNoWrap.of_le (h : AffineIvNoWrap base stride n) (hle : m ≤ n) :
    AffineIvNoWrap base stride m := by
  unfold AffineIvNoWrap at h ⊢
  have := Nat.mul_le_mul_left stride hle
  omega

theorem AffineIvNoWrap.of_zero_base (h : stride * n < 2 ^ 64) :
    AffineIvNoWrap 0#64 stride n := by
  unfold AffineIvNoWrap
  simpa using h

theorem AffineIvNoWrap.stride_mul_lt (h : AffineIvNoWrap base stride n) :
    stride * n < 2 ^ 64 := by
  unfold AffineIvNoWrap at h
  omega

theorem AffineIvNoWrap.counter_lt (h : AffineIvNoWrap base stride n) (hs : 0 < stride) :
    n < 2 ^ 64 := by
  have hmul := h.stride_mul_lt
  have hle := Nat.le_mul_of_pos_left n hs
  omega

theorem AffineIvNoWrap.ptr_toNat (h : AffineIvNoWrap base stride n) (hi : i ≤ n) :
    (base + BitVec.ofNat 64 (stride * i)).toNat = base.toNat + stride * i := by
  unfold AffineIvNoWrap at h
  have hmul := Nat.mul_le_mul_left stride hi
  rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega : stride * i < 2 ^ 64)]
  exact Nat.mod_eq_of_lt (by omega)

theorem AffineIvNoWrap.ptr_step (base : BitVec 64) (stride i : Nat) :
    (base + BitVec.ofNat 64 (stride * i)) + BitVec.ofNat 64 stride =
      base + BitVec.ofNat 64 (stride * (i + 1)) := by
  rw [BitVec.add_assoc]
  congr 1
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mul_add, Nat.mul_one]
  rw [Nat.add_mod, Nat.mod_mod, Nat.mod_mod, ← Nat.add_mod]

theorem AffineIvNoWrap.ptr_add_mul (base : BitVec 64) (stride i : Nat) :
    base + BitVec.ofNat 64 i * BitVec.ofNat 64 stride = base + BitVec.ofNat 64 (stride * i) := by
  rw [nat_bv64_mul_stride]

theorem AffineIvNoWrap.ptr_lt_end_iff (h : AffineIvNoWrap base stride n)
    (hs : 0 < stride) (hi : i ≤ n) :
    base + BitVec.ofNat 64 (stride * i) < base + BitVec.ofNat 64 (stride * n) ↔ i < n := by
  simp only [BitVec.lt_def, h.ptr_toNat hi, h.ptr_toNat (Nat.le_refl n)]
  exact ⟨fun hlt => Nat.lt_of_mul_lt_mul_left (by omega : stride * i < stride * n),
    fun hlt => by have := Nat.mul_lt_mul_of_pos_left hlt hs; omega⟩

theorem AffineIvNoWrap.ptr_eq_end_iff (h : AffineIvNoWrap base stride n)
    (hs : 0 < stride) (hi : i ≤ n) :
    base + BitVec.ofNat 64 (stride * i) = base + BitVec.ofNat 64 (stride * n) ↔ i = n := by
  refine ⟨fun heq => ?_, fun heq => by rw [heq]⟩
  have hnat := congrArg BitVec.toNat heq
  rw [h.ptr_toNat hi, h.ptr_toNat (Nat.le_refl n)] at hnat
  exact Nat.eq_of_mul_eq_mul_left hs (by omega)

theorem AffineIvNoWrap.ptr_ne_end_iff (h : AffineIvNoWrap base stride n)
    (hs : 0 < stride) (hi : i ≤ n) :
    base + BitVec.ofNat 64 (stride * i) ≠ base + BitVec.ofNat 64 (stride * n) ↔ i < n := by
  rw [ne_eq, h.ptr_eq_end_iff hs hi]
  omega

theorem AffineIvNoWrap.ptr_step_eq_end_iff (h : AffineIvNoWrap base stride n)
    (hs : 0 < stride) (hi : i < n) :
    (base + BitVec.ofNat 64 (stride * i)) + BitVec.ofNat 64 stride =
      base + BitVec.ofNat 64 (stride * n) ↔ i + 1 = n := by
  rw [AffineIvNoWrap.ptr_step]
  exact h.ptr_eq_end_iff hs hi

theorem AffineIvNoWrap.ptr_step_lt_end_iff (h : AffineIvNoWrap base stride n)
    (hs : 0 < stride) (hi : i < n) :
    (base + BitVec.ofNat 64 (stride * i)) + BitVec.ofNat 64 stride <
      base + BitVec.ofNat 64 (stride * n) ↔ i + 1 < n := by
  rw [AffineIvNoWrap.ptr_step]
  exact h.ptr_lt_end_iff hs hi

theorem AffineIvNoWrap.ptr_step_bne_end_eq_decide (h : AffineIvNoWrap base stride n)
    (hs : 0 < stride) (hi : i < n) :
    (base + BitVec.ofNat 64 (stride * (i + 1)) !=
      base + BitVec.ofNat 64 (stride * n)) = decide (i + 1 < n) := by
  rw [Bool.eq_iff_iff, bne_iff_ne, decide_eq_true_eq]
  exact h.ptr_ne_end_iff hs hi

theorem AffineIvNoWrap.ptr_step_blt_end_eq_decide (h : AffineIvNoWrap base stride n)
    (hs : 0 < stride) (hi : i < n) :
    decide (base + BitVec.ofNat 64 (stride * (i + 1)) <
      base + BitVec.ofNat 64 (stride * n)) = decide (i + 1 < n) := by
  rw [decide_eq_decide]
  exact h.ptr_lt_end_iff hs hi

theorem nat_bv64_step_bne_eq_decide {i n : Nat} (hn : n < 2 ^ 64) (hi : i < n) :
    (BitVec.ofNat 64 (i + 1) != BitVec.ofNat 64 n) = decide (i + 1 < n) := by
  rw [Bool.eq_iff_iff, bne_iff_ne, decide_eq_true_eq,
    nat_bv64_ofNat_ne_iff (by omega) hn]
  omega

theorem nat_bv64_step_blt_eq_decide {i n : Nat} (hn : n < 2 ^ 64) (hi : i < n) :
    decide (BitVec.ofNat 64 (i + 1) < BitVec.ofNat 64 n) = decide (i + 1 < n) := by
  rw [decide_eq_decide, nat_bv64_ofNat_lt_iff (by omega) hn]

theorem AffineIvNoWrap.ptr_valid_sub (h : AffineIvNoWrap base stride n) (hi : i < n) :
    (base + BitVec.ofNat 64 (stride * i)).toNat + stride < 2 ^ 64 := by
  rw [h.ptr_toNat (Nat.le_of_lt hi)]
  unfold AffineIvNoWrap at h
  have hmul : stride * (i + 1) ≤ stride * n := Nat.mul_le_mul_left stride hi
  have : stride * (i + 1) = stride * i + stride := Nat.mul_succ stride i
  omega

end AffineArith


/-! ## 3. Pure Value-Level Indexed Loops (`valForLoop`, `valFind`) -/

theorem valForLoop_zero {α : Type u} (init : α) (step : (i : Nat) → i < 0 → α → α) :
    valForLoop 0 init step = init := by
  simp [valForLoop]

theorem valForLoop_succ {α : Type u} (n : Nat) (init : α)
    (step : (i : Nat) → i < n + 1 → α → α) :
    valForLoop (n + 1) init step =
      step n (Nat.lt_succ_self n)
        (valForLoop n init fun i hi a => step i (Nat.lt_succ_of_lt hi) a) := by
  simp only [valForLoop, Fin.foldl_succ_last, Fin.val_last, Fin.val_castSucc]

/-- Direct `Nat` induction principle for `valForLoop`. -/
theorem valForLoop_ind {α : Type u} {n : Nat} {init : α}
    {step : (i : Nat) → i < n → α → α} (Inv : Nat → α → Prop)
    (h0 : Inv 0 init)
    (hstep : ∀ i (hi : i < n) a, Inv i a → Inv (i + 1) (step i hi a)) :
    Inv n (valForLoop n init step) := by
  induction n with
  | zero =>
      rw [valForLoop_zero]
      exact h0
  | succ k ih =>
      rw [valForLoop_succ]
      exact hstep k (Nat.lt_succ_self k) _
        (ih (fun i hi a => hstep i (Nat.lt_succ_of_lt hi) a))

theorem valForLoop_eq_forRangePure {α : Type u} (n : Nat) (init : α) (step : Nat → α → α) :
    valForLoop n init (fun i _ a => step i a) = forRangePure n step init := by
  induction n with
  | zero => simp [valForLoop_zero, forRangePure_zero]
  | succ k ih => rw [valForLoop_succ, forRangePure_succ, ih]

theorem valForLoop_eq_list_foldl {α : Type u} {β : Type v}
    (xs : List β) (init : α) (f : α → β → α) :
    valForLoop xs.length init (fun i hi a => f a (xs[i]'hi)) = xs.foldl f init := by
  have hgen : ∀ k (hk : k ≤ xs.length),
      valForLoop k init (fun i hi a => f a (xs[i]'(Nat.lt_of_lt_of_le hi hk))) =
        (xs.take k).foldl f init := by
    intro k
    induction k with
    | zero =>
        intro _
        simp [valForLoop_zero]
    | succ k' ih =>
        intro hk
        rw [valForLoop_succ, ih (Nat.le_of_lt hk),
          List.take_succ_eq_append_getElem (by omega : k' < xs.length), List.foldl_append]
        rfl
  simpa [List.take_length] using hgen xs.length (Nat.le_refl _)

theorem valForLoop_congr {α : Type u} {n : Nat} {init : α}
    {step₁ step₂ : (i : Nat) → i < n → α → α}
    (h : ∀ i (hi : i < n) a, step₁ i hi a = step₂ i hi a) :
    valForLoop n init step₁ = valForLoop n init step₂ := by
  induction n with
  | zero => simp [valForLoop_zero]
  | succ k ih =>
      rw [valForLoop_succ, valForLoop_succ,
        ih (fun i hi a => h i (Nat.lt_succ_of_lt hi) a),
        h k (Nat.lt_succ_self k)]

theorem valFind_zero {β : Type u} (check : (i : Nat) → i < 0 → Option β) :
    valFind 0 check = none := by
  simp [valFind, valForLoop_zero]

theorem valFind_succ {β : Type u} (n : Nat) (check : (i : Nat) → i < n + 1 → Option β) :
    valFind (n + 1) check =
      match valFind n (fun i hi => check i (Nat.lt_succ_of_lt hi)) with
      | some r => some r
      | none => check n (Nat.lt_succ_self n) := by
  simp only [valFind, valForLoop_succ]

theorem valFind_succ_front {β : Type u} (n : Nat) (check : (i : Nat) → i < n + 1 → Option β) :
    valFind (n + 1) check =
      match check 0 (Nat.zero_lt_succ n) with
      | some r => some r
      | none => valFind n (fun i hi => check (i + 1) (Nat.succ_lt_succ hi)) := by
  induction n with
  | zero =>
      rw [valFind_succ, valFind_zero]
      cases check 0 (Nat.zero_lt_succ 0) <;> rfl
  | succ k ih =>
      rw [valFind_succ, ih (fun i hi => check i (Nat.lt_succ_of_lt hi))]
      cases h0 : check 0 (Nat.zero_lt_succ (k + 1)) with
      | some r => rfl
      | none =>
          rw [valFind_succ]

theorem valFind_eq_none_iff {β : Type u} {n : Nat}
    {check : (i : Nat) → i < n → Option β} :
    valFind n check = none ↔ ∀ i (hi : i < n), check i hi = none := by
  refine ⟨fun hnone => ?_, fun hall => ?_⟩
  · have h :=
      (valForLoop_ind (n := n) (init := none)
        (step := fun i hi acc => match acc with | some v => some v | none => check i hi)
        (fun k acc => acc = none → ∀ j (hj : j < k) (hjn : j < n), check j hjn = none)
        (fun _ _ hj => absurd hj (Nat.not_lt_zero _))
        (fun i hi acc ih hacc j hj hjn => by
          cases acc with
          | some _ => cases hacc
          | none =>
              by_cases heq : j = i
              · subst heq
                exact hacc
              · exact ih rfl j (by omega) hjn)) hnone
    exact fun i hi => h i hi hi
  · exact valForLoop_ind (fun _ acc => acc = none) rfl fun i hi _ hacc => by
      subst hacc
      exact hall i hi

theorem valFind_eq_some_of_first {β : Type u} {n : Nat}
    {check : (i : Nat) → i < n → Option β} {idx : Nat} {r : β}
    (hidx : idx < n)
    (hmatch : check idx hidx = some r)
    (hprev : ∀ j (hj : j < idx), check j (Nat.lt_trans hj hidx) = none) :
    valFind n check = some r :=
  (valForLoop_ind (n := n) (init := none)
    (step := fun i hi acc => match acc with | some v => some v | none => check i hi)
    (fun k acc => (k ≤ idx → acc = none) ∧ (idx < k → acc = some r))
    ⟨fun _ => rfl, fun h => absurd h (Nat.not_lt_zero _)⟩
    (fun i hi acc ⟨hlo, hhi⟩ =>
      ⟨fun hle => by
         rw [hlo (by omega)]
         exact hprev i (by omega),
       fun hgt => by
         by_cases hlt : idx < i
         · rw [hhi hlt]
         · have heq : i = idx := by omega
           subst heq
           rw [hlo (Nat.le_refl i)]
           exact hmatch⟩)).2 hidx

theorem valFind_eq_some_iff {β : Type u} {n : Nat}
    {check : (i : Nat) → i < n → Option β} {r : β} :
    valFind n check = some r ↔
      ∃ (idx : Nat) (hidx : idx < n),
        check idx hidx = some r ∧
        ∀ j (hj : j < idx), check j (Nat.lt_trans hj hidx) = none := by
  refine ⟨fun hsome => ?_, fun ⟨idx, hidx, hmatch, hprev⟩ =>
    valFind_eq_some_of_first hidx hmatch hprev⟩
  induction n with
  | zero =>
      rw [valFind_zero] at hsome
      cases hsome
  | succ k ih =>
      rw [valFind_succ] at hsome
      cases hprev : valFind k (fun i hi => check i (Nat.lt_succ_of_lt hi)) with
      | some r' =>
          rw [hprev] at hsome
          cases hsome
          obtain ⟨idx, hidx, hmatch, hlo⟩ := ih hprev
          exact ⟨idx, Nat.lt_succ_of_lt hidx, hmatch, hlo⟩
      | none =>
          rw [hprev] at hsome
          have hall := valFind_eq_none_iff.mp hprev
          exact ⟨k, Nat.lt_succ_self k, hsome, fun j hj => hall j hj⟩

theorem valFind_congr {β : Type u} {n : Nat}
    {check₁ check₂ : (i : Nat) → i < n → Option β}
    (h : ∀ i (hi : i < n), check₁ i hi = check₂ i hi) :
    valFind n check₁ = valFind n check₂ := by
  apply valForLoop_congr
  intro i hi acc
  cases acc with
  | some _ => rfl
  | none => exact h i hi


/-! ## 4. Direct `whileFuel` / `whileStepFuel` ↔ `forRange` / `valFind` Bridges -/

private theorem whileFuel_eq_forRange_aux {σ : Type u} {α : Type v}
    (cond : σ → Bool) (body : σ → Option σ)
    (mkState : Nat → α → σ) (step : Nat → α → Option α) (n : Nat)
    (hcond_lt : ∀ i a, i < n → cond (mkState i a) = true)
    (hcond_end : ∀ a, cond (mkState n a) = false)
    (hbody : ∀ i a, i < n → body (mkState i a) = (step i a).map (mkState (i + 1))) :
    ∀ rem i a fuel, i + rem = n → rem + 1 ≤ fuel →
      whileFuel cond body fuel (mkState i a) =
        (forRange rem (fun k t => step (i + k) t) a).map (mkState n)
  | 0, i, a, fuel, hsum, hfuel => by
      have hi : i = n := by omega
      subst hi
      cases fuel with
      | zero => omega
      | succ fuel' =>
          rw [whileFuel_succ_false (hcond_end a), forRange_zero]
          rfl
  | rem + 1, i, a, fuel, hsum, hfuel => by
      cases fuel with
      | zero => omega
      | succ fuel' =>
          have hlt : i < n := by omega
          rw [whileFuel_succ_true (hcond_lt i a hlt), hbody i a hlt, forRange_shift]
          cases hst : step i a with
          | none => rfl
          | some a' =>
              simp only [Option.map_some, Option.bind_some]
              have hih := whileFuel_eq_forRange_aux cond body mkState step n
                hcond_lt hcond_end hbody rem (i + 1) a' fuel' (by omega) (by omega)
              simpa [Nat.add_assoc] using hih

/-- Core bridge connecting a counted `whileFuel` loop to `forRange n`. -/
theorem whileFuel_eq_forRange {σ : Type u} {α : Type v}
    {cond : σ → Bool} {body : σ → Option σ}
    {mkState : Nat → α → σ} {step : Nat → α → Option α}
    {n : Nat} {init : α} {fuel : Nat}
    (hcond_lt : ∀ i a, i < n → cond (mkState i a) = true)
    (hcond_end : ∀ a, cond (mkState n a) = false)
    (hbody : ∀ i a, i < n → body (mkState i a) = (step i a).map (mkState (i + 1)))
    (hfuel : n + 1 ≤ fuel) :
    whileFuel cond body fuel (mkState 0 init) = (forRange n step init).map (mkState n) := by
  have h := whileFuel_eq_forRange_aux cond body mkState step n hcond_lt hcond_end hbody
    n 0 init fuel (Nat.zero_add n) hfuel
  simpa [Nat.zero_add] using h

/-- Bridge a unit-stride `0..n` `BitVec 64` `whileFuel` loop (`n < 2 ^ 64`) directly to
    `forRange n`. -/
theorem whileFuel_eq_forRange_nat {σ : Type u} {α : Type v}
    {cond : σ → Bool} {body : σ → Option σ}
    {mkState : Nat → α → σ} {step : Nat → α → Option α}
    {n : Nat} {init : α} {fuel : Nat}
    (hn : n < 2 ^ 64)
    (hcond_lt : ∀ i a, i < n → cond (mkState i a) = true)
    (hcond_end : ∀ a, cond (mkState n a) = false)
    (hbody : ∀ i a, i < n → body (mkState i a) = (step i a).map (mkState (i + 1)))
    (hfuel : n + 1 ≤ fuel) :
    whileFuel cond body fuel (mkState 0 init) = (forRange n step init).map (mkState n) := by
  let _ := hn
  exact whileFuel_eq_forRange hcond_lt hcond_end hbody hfuel

/-- Bridge a constant-stride affine `whileFuel` loop under `AffineIvNoWrap base stride n`
    directly to `forRange n`. -/
theorem whileFuel_eq_forRange_affine {σ : Type u} {α : Type v}
    {cond : σ → Bool} {body : σ → Option σ}
    {mkState : Nat → α → σ} {step : Nat → α → Option α}
    {base : BitVec 64} {stride n : Nat} {init : α} {fuel : Nat}
    (hwrap : AffineIvNoWrap base stride n)
    (hstride : 0 < stride)
    (hcond_lt : ∀ i a, i < n → cond (mkState i a) = true)
    (hcond_end : ∀ a, cond (mkState n a) = false)
    (hbody : ∀ i a, i < n → body (mkState i a) = (step i a).map (mkState (i + 1)))
    (hfuel : n + 1 ≤ fuel) :
    whileFuel cond body fuel (mkState 0 init) = (forRange n step init).map (mkState n) := by
  let _ := hwrap
  let _ := hstride
  exact whileFuel_eq_forRange hcond_lt hcond_end hbody hfuel

/-- Core bridge for post-tested (`Bool × σ`) counted loops when `0 < n`: the body executes on
    entry and clears the continuation flag on iteration `n - 1`. -/
theorem whileFuel_post_eq_forRange {σ : Type u} {α : Type v}
    {body : Bool × σ → Option (Bool × σ)}
    {mkState : Nat → α → σ} {step : Nat → α → Option α}
    {n : Nat} {init : α} {fuel : Nat}
    (hpos : 0 < n)
    (hbody : ∀ i a, i < n →
      body (true, mkState i a) =
        (step i a).map (fun a' => (decide (i + 1 < n), mkState (i + 1) a')))
    (hfuel : n + 1 ≤ fuel) :
    (whileFuel (fun st => st.1) body fuel (true, mkState 0 init)).map Prod.snd =
      (forRange n step init).map (mkState n) := by
  have h := whileFuel_eq_forRange
    (cond := fun st : Bool × σ => st.1)
    (body := body)
    (mkState := fun i a => (decide (i < n), mkState i a))
    (step := step) (n := n) (init := init) (fuel := fuel)
    (fun i _ hi => by simp [hi])
    (fun _ => by simp)
    (fun i a hi => by simpa [hi] using hbody i a hi)
    hfuel
  have h0 : decide (0 < n) = true := by simp [hpos]
  rw [h0] at h
  have hmap := congrArg (Option.map Prod.snd) h
  rw [Option.map_map] at hmap
  simpa [Function.comp_def] using hmap

/-- Post-tested (`SelfLoop`) unit-stride `0..n` `whileFuel` bridge (`0 < n`, `n < 2 ^ 64`). -/
theorem whileFuel_post_eq_forRange_nat {σ : Type u} {α : Type v}
    {body : Bool × σ → Option (Bool × σ)}
    {mkState : Nat → α → σ} {step : Nat → α → Option α}
    {n : Nat} {init : α} {fuel : Nat}
    (hn : n < 2 ^ 64)
    (hpos : 0 < n)
    (hbody : ∀ i a, i < n →
      body (true, mkState i a) =
        (step i a).map (fun a' => (decide (i + 1 < n), mkState (i + 1) a')))
    (hfuel : n + 1 ≤ fuel) :
    (whileFuel (fun st => st.1) body fuel (true, mkState 0 init)).map Prod.snd =
      (forRange n step init).map (mkState n) := by
  let _ := hn
  exact whileFuel_post_eq_forRange hpos hbody hfuel

/-- Post-tested (`SelfLoop`) affine-stride `whileFuel` bridge under `AffineIvNoWrap`. -/
theorem whileFuel_post_eq_forRange_affine {σ : Type u} {α : Type v}
    {body : Bool × σ → Option (Bool × σ)}
    {mkState : Nat → α → σ} {step : Nat → α → Option α}
    {base : BitVec 64} {stride n : Nat} {init : α} {fuel : Nat}
    (hwrap : AffineIvNoWrap base stride n)
    (hstride : 0 < stride)
    (hpos : 0 < n)
    (hbody : ∀ i a, i < n →
      body (true, mkState i a) =
        (step i a).map (fun a' => (decide (i + 1 < n), mkState (i + 1) a')))
    (hfuel : n + 1 ≤ fuel) :
    (whileFuel (fun st => st.1) body fuel (true, mkState 0 init)).map Prod.snd =
      (forRange n step init).map (mkState n) := by
  let _ := hwrap
  let _ := hstride
  exact whileFuel_post_eq_forRange hpos hbody hfuel

private theorem whileStepFuel_eq_forRange_aux {σ : Type u} {ρ : Type v} {α : Type w}
    (loopStep : σ → Option (LoopStep σ ρ))
    (mkState : Nat → α → σ) (step : Nat → α → Option α) (mkDone : α → ρ) (n : Nat)
    (hstep_lt : ∀ i a, i < n →
      loopStep (mkState i a) = (step i a).map (fun a' => .cont (mkState (i + 1) a')))
    (hstep_end : ∀ a, loopStep (mkState n a) = some (.done (mkDone a))) :
    ∀ rem i a fuel, i + rem = n → rem + 1 ≤ fuel →
      whileStepFuel loopStep fuel (mkState i a) =
        (forRange rem (fun k t => step (i + k) t) a).map mkDone
  | 0, i, a, fuel, hsum, hfuel => by
      have hi : i = n := by omega
      subst hi
      cases fuel with
      | zero => omega
      | succ fuel' =>
          rw [whileStepFuel_succ, hstep_end a, forRange_zero]
          rfl
  | rem + 1, i, a, fuel, hsum, hfuel => by
      cases fuel with
      | zero => omega
      | succ fuel' =>
          have hlt : i < n := by omega
          rw [whileStepFuel_succ, hstep_lt i a hlt, forRange_shift]
          cases hst : step i a with
          | none => rfl
          | some a' =>
              simp only [Option.map_some, Option.bind_some]
              have hih := whileStepFuel_eq_forRange_aux loopStep mkState step mkDone n
                hstep_lt hstep_end rem (i + 1) a' fuel' (by omega) (by omega)
              simpa [Nat.add_assoc] using hih

/-- Core bridge connecting a counted `whileStepFuel` loop to `forRange n`. -/
theorem whileStepFuel_eq_forRange {σ : Type u} {ρ : Type v} {α : Type w}
    {loopStep : σ → Option (LoopStep σ ρ)}
    {mkState : Nat → α → σ} {step : Nat → α → Option α} {mkDone : α → ρ}
    {n : Nat} {init : α} {fuel : Nat}
    (hstep_lt : ∀ i a, i < n →
      loopStep (mkState i a) = (step i a).map (fun a' => .cont (mkState (i + 1) a')))
    (hstep_end : ∀ a, loopStep (mkState n a) = some (.done (mkDone a)))
    (hfuel : n + 1 ≤ fuel) :
    whileStepFuel loopStep fuel (mkState 0 init) = (forRange n step init).map mkDone := by
  have h := whileStepFuel_eq_forRange_aux loopStep mkState step mkDone n hstep_lt hstep_end
    n 0 init fuel (Nat.zero_add n) hfuel
  simpa [Nat.zero_add] using h

/-- Bridge a unit-stride `0..n` `whileStepFuel` loop (`n < 2 ^ 64`) directly to `forRange n`. -/
theorem whileStepFuel_eq_forRange_nat {σ : Type u} {ρ : Type v} {α : Type w}
    {loopStep : σ → Option (LoopStep σ ρ)}
    {mkState : Nat → α → σ} {step : Nat → α → Option α} {mkDone : α → ρ}
    {n : Nat} {init : α} {fuel : Nat}
    (hn : n < 2 ^ 64)
    (hstep_lt : ∀ i a, i < n →
      loopStep (mkState i a) = (step i a).map (fun a' => .cont (mkState (i + 1) a')))
    (hstep_end : ∀ a, loopStep (mkState n a) = some (.done (mkDone a)))
    (hfuel : n + 1 ≤ fuel) :
    whileStepFuel loopStep fuel (mkState 0 init) = (forRange n step init).map mkDone := by
  let _ := hn
  exact whileStepFuel_eq_forRange hstep_lt hstep_end hfuel

/-- Bridge an affine-stride `whileStepFuel` loop under `AffineIvNoWrap` directly to
    `forRange n`. -/
theorem whileStepFuel_eq_forRange_affine {σ : Type u} {ρ : Type v} {α : Type w}
    {loopStep : σ → Option (LoopStep σ ρ)}
    {mkState : Nat → α → σ} {step : Nat → α → Option α} {mkDone : α → ρ}
    {base : BitVec 64} {stride n : Nat} {init : α} {fuel : Nat}
    (hwrap : AffineIvNoWrap base stride n)
    (hstride : 0 < stride)
    (hstep_lt : ∀ i a, i < n →
      loopStep (mkState i a) = (step i a).map (fun a' => .cont (mkState (i + 1) a')))
    (hstep_end : ∀ a, loopStep (mkState n a) = some (.done (mkDone a)))
    (hfuel : n + 1 ≤ fuel) :
    whileStepFuel loopStep fuel (mkState 0 init) = (forRange n step init).map mkDone := by
  let _ := hwrap
  let _ := hstride
  exact whileStepFuel_eq_forRange hstep_lt hstep_end hfuel

private theorem whileStepFuel_eq_valFind_aux {σ : Type u} {ρ : Type v}
    (loopStep : σ → Option (LoopStep σ ρ))
    (mkState : Nat → σ) (n : Nat)
    (check : (i : Nat) → i < n → Option ρ) (defaultRet : ρ)
    (hstep_lt : ∀ i (hi : i < n),
      loopStep (mkState i) =
        some (match check i hi with | some r => .done r | none => .cont (mkState (i + 1))))
    (hstep_end : loopStep (mkState n) = some (.done defaultRet)) :
    ∀ rem i fuel (hsum : i + rem = n), rem + 1 ≤ fuel →
      whileStepFuel loopStep fuel (mkState i) =
        some ((valFind rem (fun k hk => check (i + k) (by omega))).getD defaultRet)
  | 0, i, fuel, hsum, hfuel => by
      have hi : i = n := by omega
      subst hi
      cases fuel with
      | zero => omega
      | succ fuel' =>
          rw [whileStepFuel_succ, hstep_end, valFind_zero]
          rfl
  | rem + 1, i, fuel, hsum, hfuel => by
      cases fuel with
      | zero => omega
      | succ fuel' =>
          have hlt : i < n := by omega
          rw [whileStepFuel_succ, hstep_lt i hlt, valFind_succ_front]
          have h0eq : check (i + 0) (by omega) = check i hlt := by
            congr 1
          rw [h0eq]
          cases hchk : check i hlt with
          | some r => rfl
          | none =>
              simp only [Option.bind_some]
              rw [whileStepFuel_eq_valFind_aux loopStep mkState n check defaultRet
                hstep_lt hstep_end rem (i + 1) fuel' (by omega) (by omega)]
              congr 2
              apply valFind_congr
              intro k hk
              congr 1
              omega

/-- Core bridge connecting an early-exit counted `whileStepFuel` search loop to `valFind n`. -/
theorem whileStepFuel_eq_valFind {σ : Type u} {ρ : Type v}
    {loopStep : σ → Option (LoopStep σ ρ)}
    {mkState : Nat → σ} {n : Nat}
    {check : (i : Nat) → i < n → Option ρ} {defaultRet : ρ} {fuel : Nat}
    (hstep_lt : ∀ i (hi : i < n),
      loopStep (mkState i) =
        some (match check i hi with | some r => .done r | none => .cont (mkState (i + 1))))
    (hstep_end : loopStep (mkState n) = some (.done defaultRet))
    (hfuel : n + 1 ≤ fuel) :
    whileStepFuel loopStep fuel (mkState 0) = some ((valFind n check).getD defaultRet) := by
  have h := whileStepFuel_eq_valFind_aux loopStep mkState n check defaultRet hstep_lt hstep_end
    n 0 fuel (Nat.zero_add n) hfuel
  rw [h]
  congr 2
  apply valFind_congr
  intro k hk
  congr 1
  exact Nat.zero_add k

/-- Bridge an early-exit unit-stride `0..n` counted search loop (`n < 2 ^ 64`) directly to
    `valFind n`. -/
theorem whileStepFuel_eq_valFind_nat {σ : Type u} {ρ : Type v}
    {loopStep : σ → Option (LoopStep σ ρ)}
    {mkState : Nat → σ} {n : Nat}
    {check : (i : Nat) → i < n → Option ρ} {defaultRet : ρ} {fuel : Nat}
    (hn : n < 2 ^ 64)
    (hstep_lt : ∀ i (hi : i < n),
      loopStep (mkState i) =
        some (match check i hi with | some r => .done r | none => .cont (mkState (i + 1))))
    (hstep_end : loopStep (mkState n) = some (.done defaultRet))
    (hfuel : n + 1 ≤ fuel) :
    whileStepFuel loopStep fuel (mkState 0) = some ((valFind n check).getD defaultRet) := by
  let _ := hn
  exact whileStepFuel_eq_valFind hstep_lt hstep_end hfuel

/-- Bridge an early-exit affine-stride counted search loop under `AffineIvNoWrap` directly to
    `valFind n`. -/
theorem whileStepFuel_eq_valFind_affine {σ : Type u} {ρ : Type v}
    {loopStep : σ → Option (LoopStep σ ρ)}
    {mkState : Nat → σ} {base : BitVec 64} {stride n : Nat}
    {check : (i : Nat) → i < n → Option ρ} {defaultRet : ρ} {fuel : Nat}
    (hwrap : AffineIvNoWrap base stride n)
    (hstride : 0 < stride)
    (hstep_lt : ∀ i (hi : i < n),
      loopStep (mkState i) =
        some (match check i hi with | some r => .done r | none => .cont (mkState (i + 1))))
    (hstep_end : loopStep (mkState n) = some (.done defaultRet))
    (hfuel : n + 1 ≤ fuel) :
    whileStepFuel loopStep fuel (mkState 0) = some ((valFind n check).getD defaultRet) := by
  let _ := hwrap
  let _ := hstride
  exact whileStepFuel_eq_valFind hstep_lt hstep_end hfuel


/-! ## 5. `MProgOk` `Nat`-Indexed Loop Rules & RO-Frame Hoisting -/

/-- `Nat`-indexed `MProgOk` loop rule for `forRangeM` with automatic `BitVec.ofNat 64` transport
    for every iteration `i < n < 2 ^ 64`. -/
theorem MProgOk.forRangeM_nat_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {σ : Type}
    (n : Nat) (hn : n < 2 ^ 64)
    (body : Nat → σ → MProg σ)
    (Inv : Nat → σ → List RWRegion → SepProp)
    (hstep : ∀ (i : Nat) (s : σ) (rw : List RWRegion),
      i < n →
      (BitVec.ofNat 64 i).toNat = i →
      BitVec.ofNat 64 i < BitVec.ofNat 64 n →
      BitVec.ofNat 64 i + 1#64 = BitVec.ofNat 64 (i + 1) →
      MProgOk callees ro tailPost (body i s) rw (Inv i s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (i + 1) s' rw'))
    {s : σ} {rw : List RWRegion} :
    MProgOk callees ro tailPost (forRangeM n body s) rw (Inv 0 s rw)
      (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv n s' rw') := by
  refine VDec.Transfer.MProgOk.forRangeM_inv n body Inv ?_
  intro i s' rw' hi
  have hi64 : i < 2 ^ 64 := Nat.lt_trans hi hn
  exact hstep i s' rw' hi
    (nat_bv64_toNat_ofNat hi64)
    ((nat_bv64_ofNat_lt_iff hi64 hn).mpr hi)
    (nat_bv64_ofNat_add_one i)

/-- Affine-IV `MProgOk` loop rule for `forRangeM` under `AffineIvNoWrap base stride n`,
    providing exact `toNat`, `<`, `≠`, stride-step, and no-wrap facts at each iteration. -/
theorem MProgOk.forRangeM_affine_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {σ : Type}
    (base : BitVec 64) (stride n : Nat)
    (hwrap : AffineIvNoWrap base stride n)
    (hstride : 0 < stride)
    (body : Nat → σ → MProg σ)
    (Inv : Nat → σ → List RWRegion → SepProp)
    (hstep : ∀ (i : Nat) (s : σ) (rw : List RWRegion),
      i < n →
      let ptr := base + BitVec.ofNat 64 (stride * i)
      let endPtr := base + BitVec.ofNat 64 (stride * n)
      ptr.toNat = base.toNat + stride * i →
      ptr < endPtr →
      ptr ≠ endPtr →
      ptr + BitVec.ofNat 64 stride = base + BitVec.ofNat 64 (stride * (i + 1)) →
      ptr.toNat + stride < 2 ^ 64 →
      MProgOk callees ro tailPost (body i s) rw (Inv i s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (i + 1) s' rw'))
    {s : σ} {rw : List RWRegion} :
    MProgOk callees ro tailPost (forRangeM n body s) rw (Inv 0 s rw)
      (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv n s' rw') := by
  refine VDec.Transfer.MProgOk.forRangeM_inv n body Inv ?_
  intro i s' rw' hi
  have hle : i ≤ n := Nat.le_of_lt hi
  exact hstep i s' rw' hi
    (hwrap.ptr_toNat hle)
    ((hwrap.ptr_lt_end_iff hstride hle).mpr hi)
    ((hwrap.ptr_ne_end_iff hstride hle).mpr hi)
    (AffineIvNoWrap.ptr_step base stride i)
    (hwrap.ptr_valid_sub hi)

/-- Pure functional body lift for `forRangeM`: when every iteration `body i s` leaves `rw` and
    `P` unchanged and returns `step i hi s`, the entire loop reduces directly to
    `valForLoop n init step`. -/
theorem MProgOk.forRangeM_of_valForLoop {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {σ : Type}
    (n : Nat) (init : σ)
    (step : (i : Nat) → i < n → σ → σ)
    (body : Nat → σ → MProg σ)
    {rw : List RWRegion} {P : SepProp}
    {Q : σ → List RWRegion → SepProp}
    (hstep : ∀ i (hi : i < n) (s : σ),
      MProgOk callees ro tailPost (body i s) rw P
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ ⌜s' = step i hi s ∧ rw' = rw⌝ ∗ P))
    (hpost : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q (valForLoop n init step) rw) :
    MProgOk callees ro tailPost (forRangeM n body init) rw P Q := by
  let Inv : Nat → σ → List RWRegion → SepProp :=
    fun k s' rw' =>
      ⌜rw' = rw ∧
        ∀ (hk : k ≤ n),
          s' = valForLoop k init (fun i hi => step i (Nat.lt_of_lt_of_le hi hk))⌝ ∗ P
  have hloop :
      MProgOk callees ro tailPost (forRangeM n body init) rw (Inv 0 init rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv n s' rw') := by
    refine VDec.Transfer.MProgOk.forRangeM_inv n body Inv ?_
    intro i s' rw' hi
    apply MProgOk.pure_left
    rintro ⟨hrw, hs'⟩
    subst hrw
    refine MProgOk.conseq Entails.rfl (fun s'' rw'' => ?_) (fun _ => Entails.rfl) (hstep i hi s')
    refine Entails.trans ?_ (bupd_intro _)
    refine sepConj_mono Entails.rfl (sepConj_mono Entails.rfl ?_)
    apply sepPure_elim
    rintro ⟨hs'', hrw''⟩
    subst hs''
    subst hrw''
    have hnext : ∀ (hk : i + 1 ≤ n),
        step i hi s' =
          valForLoop (i + 1) init (fun j hj => step j (Nat.lt_of_lt_of_le hj hk)) := by
      intro hk
      rw [valForLoop_succ, ← hs' (Nat.le_of_lt hi)]
    exact sepPure_intro ⟨rfl, hnext⟩ Entails.rfl
  refine MProgOk.conseq ?_ (fun s' rw' => ?_) (fun _ => Entails.rfl) hloop
  · exact sepPure_intro ⟨rfl, fun _ => by rw [valForLoop_zero]⟩ Entails.rfl
  · dsimp only [Inv]
    refine Entails.trans
      (by sep_perm :
        rwRegionsOwn rw' ∗ regionsOwn ro ∗
          (⌜rw' = rw ∧
            ∀ (hk : n ≤ n),
              s' = valForLoop n init (fun i hi => step i (Nat.lt_of_lt_of_le hi hk))⌝ ∗ P) ⊢
          ⌜rw' = rw ∧
            ∀ (hk : n ≤ n),
              s' = valForLoop n init (fun i hi => step i (Nat.lt_of_lt_of_le hi hk))⌝ ∗
            (rwRegionsOwn rw' ∗ regionsOwn ro ∗ P)) ?_
    apply sepPure_elim
    rintro ⟨hrw, hs'⟩
    subst hrw
    have heq : s' = valForLoop n init step := hs' (Nat.le_refl n)
    subst heq
    exact hpost

/-- Hoist an untouched read-only frame `F_ro` outside a `forRangeM` loop invariant via
    `MProgOk.frame`, keeping `Inv` and the per-iteration obligation `hstep` focused purely on the
    loop-local state. -/
theorem MProgOk.forRangeM_frame_ro {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {σ : Type}
    (n : Nat) (body : Nat → σ → MProg σ)
    (F_ro : SepProp)
    (Inv : Nat → σ → List RWRegion → SepProp)
    (hstep : ∀ i s rw, i < n →
      MProgOk callees ro tailPost (body i s) rw (Inv i s rw)
        (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (i + 1) s' rw'))
    {s : σ} {rw : List RWRegion} :
    MProgOk callees ro (fun rv => tailPost rv ∗ F_ro)
      (forRangeM n body s) rw (Inv 0 s rw ∗ F_ro)
      (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv n s' rw' ∗ F_ro) := by
  have hframed := MProgOk.frame F_ro
    (VDec.Transfer.MProgOk.forRangeM_inv n body Inv hstep (s := s) (rw := rw))
  refine MProgOk.conseq Entails.rfl (fun s' rw' => ?_) (fun _ => Entails.rfl) hframed
  exact Entails.trans (by sep_perm) (bupd_intro _)

end VDec.High
