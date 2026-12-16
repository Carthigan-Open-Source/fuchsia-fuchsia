/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Semantics
public import ProofLib.Pure.SimdLanes
public import ProofLib.BV.EvalPure

/-!
# AdvSIMD Lane Unfolding & Evaluator-to-`Carbon.Pure` Bridges (`ProofLib.BV.SimdEval`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, `Init`-only).
- **Purpose**: Public `List.range`-fold bridges for `Arm64.zipSimdLanes`, `Arm64.mapSimdLanes`,
  and `Arm64.narrowSimdLanes`, lane-wise `simdLaneUInt` / `simdLaneSInt` correspondence lemmas,
  and `@[simp]` rewrite bridges normalizing stepped AdvSIMD vector operations (`XTN`/`XTN2`,
  `SHRN`/`SHRN2`, `USRA`/`SSRA`, `SSHR`, `MUL`/`MLA`/`MLS`, `SQDMULH`/`SQRDMULH`, `BSL`/`BIT`/`BIF`)
  directly into `Carbon.Pure` lane combinators.
-/

set_option autoImplicit false

public section

namespace Carbon

open Arm64

/-! ## 1. Bit-Mask, Shift-OR, and `List.range` Fold Helpers -/

private theorem mask8_getLsbD (m : Nat) :
    (0xff#128).getLsbD m = decide (m < 8) := by
  by_cases hm : m < 128
  · revert hm
    have hfin : ∀ k : Fin 128, (0xff#128).getLsbD k.val = decide (k.val < 8) := by decide
    intro hm
    exact hfin ⟨m, hm⟩
  · rw [BitVec.getLsbD_of_ge _ _ (by omega)]
    simp [show ¬ (m < 8) by omega]

private theorem mask16_getLsbD (m : Nat) :
    (0xffff#128).getLsbD m = decide (m < 16) := by
  by_cases hm : m < 128
  · revert hm
    have hfin : ∀ k : Fin 128, (0xffff#128).getLsbD k.val = decide (k.val < 16) := by decide
    intro hm
    exact hfin ⟨m, hm⟩
  · rw [BitVec.getLsbD_of_ge _ _ (by omega)]
    simp [show ¬ (m < 16) by omega]

private theorem mask32_getLsbD (m : Nat) :
    (0xffffffff#128).getLsbD m = decide (m < 32) := by
  by_cases hm : m < 128
  · revert hm
    have hfin : ∀ k : Fin 128, (0xffffffff#128).getLsbD k.val = decide (k.val < 32) := by decide
    intro hm
    exact hfin ⟨m, hm⟩
  · rw [BitVec.getLsbD_of_ge _ _ (by omega)]
    simp [show ¬ (m < 32) by omega]

private theorem mask64_getLsbD (m : Nat) :
    (0xffffffffffffffff#128).getLsbD m = decide (m < 64) := by
  by_cases hm : m < 128
  · revert hm
    have hfin : ∀ k : Fin 128, (0xffffffffffffffff#128).getLsbD k.val = decide (k.val < 64) := by decide
    intro hm
    exact hfin ⟨m, hm⟩
  · rw [BitVec.getLsbD_of_ge _ _ (by omega)]
    simp [show ¬ (m < 64) by omega]

private theorem mask8_64_getLsbD (m : Nat) :
    (0xff#64).getLsbD m = decide (m < 8) := by
  by_cases hm : m < 64
  · revert hm
    have hfin : ∀ k : Fin 64, (0xff#64).getLsbD k.val = decide (k.val < 8) := by decide
    intro hm
    exact hfin ⟨m, hm⟩
  · rw [BitVec.getLsbD_of_ge _ _ (by omega)]
    simp [show ¬ (m < 8) by omega]

private theorem mask16_64_getLsbD (m : Nat) :
    (0xffff#64).getLsbD m = decide (m < 16) := by
  by_cases hm : m < 64
  · revert hm
    have hfin : ∀ k : Fin 64, (0xffff#64).getLsbD k.val = decide (k.val < 16) := by decide
    intro hm
    exact hfin ⟨m, hm⟩
  · rw [BitVec.getLsbD_of_ge _ _ (by omega)]
    simp [show ¬ (m < 16) by omega]

private theorem mask32_64_getLsbD (m : Nat) :
    (0xffffffff#64).getLsbD m = decide (m < 32) := by
  by_cases hm : m < 64
  · revert hm
    have hfin : ∀ k : Fin 64, (0xffffffff#64).getLsbD k.val = decide (k.val < 32) := by decide
    intro hm
    exact hfin ⟨m, hm⟩
  · rw [BitVec.getLsbD_of_ge _ _ (by omega)]
    simp [show ¬ (m < 32) by omega]

private theorem lane8_orr_and_shift (acc x : BitVec 128) (j : Nat) {i : Nat} (hi : i < 16) :
    Pure.lane8 (acc ||| ((x &&& 0xff#128) <<< (j * 8))) i =
      if i = j then Pure.lane8 acc i ||| x.setWidth 8 else Pure.lane8 acc i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hik : i * 8 + k < 128 := by omega
  rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft]
  simp only [hik, decide_true, Bool.true_and, BitVec.getLsbD_and, mask8_getLsbD]
  by_cases hij : i = j
  · subst hij
    simp only [↓reduceIte]
    rw [BitVec.getLsbD_or, Pure.getLsbD_lane8 acc i k hk, BitVec.getLsbD_setWidth]
    have hge : ¬ (i * 8 + k < i * 8) := by omega
    have hsub : i * 8 + k - i * 8 = k := by omega
    simp [hge, hsub, hk]
  · simp only [hij, ↓reduceIte]
    rw [Pure.getLsbD_lane8 acc i k hk]
    by_cases hlt : i < j
    · have h1 : i * 8 + k < j * 8 := by omega
      simp [h1]
    · have h1 : ¬ (i * 8 + k < j * 8) := by omega
      have h2 : ¬ (i * 8 + k - j * 8 < 8) := by omega
      simp [h1, h2]

private theorem lane16_orr_and_shift (acc x : BitVec 128) (j : Nat) {i : Nat} (hi : i < 8) :
    Pure.lane16 (acc ||| ((x &&& 0xffff#128) <<< (j * 16))) i =
      if i = j then Pure.lane16 acc i ||| x.setWidth 16 else Pure.lane16 acc i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hik : i * 16 + k < 128 := by omega
  rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft]
  simp only [hik, decide_true, Bool.true_and, BitVec.getLsbD_and, mask16_getLsbD]
  by_cases hij : i = j
  · subst hij
    simp only [↓reduceIte]
    rw [BitVec.getLsbD_or, Pure.getLsbD_lane16 acc i k hk, BitVec.getLsbD_setWidth]
    have hge : ¬ (i * 16 + k < i * 16) := by omega
    have hsub : i * 16 + k - i * 16 = k := by omega
    simp [hge, hsub, hk]
  · simp only [hij, ↓reduceIte]
    rw [Pure.getLsbD_lane16 acc i k hk]
    by_cases hlt : i < j
    · have h1 : i * 16 + k < j * 16 := by omega
      simp [h1]
    · have h1 : ¬ (i * 16 + k < j * 16) := by omega
      have h2 : ¬ (i * 16 + k - j * 16 < 16) := by omega
      simp [h1, h2]

private theorem lane32_orr_and_shift (acc x : BitVec 128) (j : Nat) {i : Nat} (hi : i < 4) :
    Pure.lane32 (acc ||| ((x &&& 0xffffffff#128) <<< (j * 32))) i =
      if i = j then Pure.lane32 acc i ||| x.setWidth 32 else Pure.lane32 acc i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hik : i * 32 + k < 128 := by omega
  rw [Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft]
  simp only [hik, decide_true, Bool.true_and, BitVec.getLsbD_and, mask32_getLsbD]
  by_cases hij : i = j
  · subst hij
    simp only [↓reduceIte]
    rw [BitVec.getLsbD_or, Pure.getLsbD_lane32 acc i k hk, BitVec.getLsbD_setWidth]
    have hge : ¬ (i * 32 + k < i * 32) := by omega
    have hsub : i * 32 + k - i * 32 = k := by omega
    simp [hge, hsub, hk]
  · simp only [hij, ↓reduceIte]
    rw [Pure.getLsbD_lane32 acc i k hk]
    by_cases hlt : i < j
    · have h1 : i * 32 + k < j * 32 := by omega
      simp [h1]
    · have h1 : ¬ (i * 32 + k < j * 32) := by omega
      have h2 : ¬ (i * 32 + k - j * 32 < 32) := by omega
      simp [h1, h2]

private theorem lane64_orr_and_shift (acc x : BitVec 128) (j : Nat) {i : Nat} (hi : i < 2) :
    Pure.lane64 (acc ||| ((x &&& 0xffffffffffffffff#128) <<< (j * 64))) i =
      if i = j then Pure.lane64 acc i ||| x.setWidth 64 else Pure.lane64 acc i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hik : i * 64 + k < 128 := by omega
  rw [Pure.getLsbD_lane64 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft]
  simp only [hik, decide_true, Bool.true_and, BitVec.getLsbD_and, mask64_getLsbD]
  by_cases hij : i = j
  · subst hij
    simp only [↓reduceIte]
    rw [BitVec.getLsbD_or, Pure.getLsbD_lane64 acc i k hk, BitVec.getLsbD_setWidth]
    have hge : ¬ (i * 64 + k < i * 64) := by omega
    have hsub : i * 64 + k - i * 64 = k := by omega
    simp [hge, hsub, hk]
  · simp only [hij, ↓reduceIte]
    rw [Pure.getLsbD_lane64 acc i k hk]
    by_cases hlt : i < j
    · have h1 : i * 64 + k < j * 64 := by omega
      simp [h1]
    · have h1 : ¬ (i * 64 + k < j * 64) := by omega
      have h2 : ¬ (i * 64 + k - j * 64 < 64) := by omega
      simp [h1, h2]

/-- Extract 8-bit lane `i` (`i < 16`) from a `List.range n` masked shift-OR fold. -/
theorem lane8_foldl_range (n : Nat) (g : Nat → BitVec 128) {i : Nat} (hi : i < 16) :
    Pure.lane8 ((List.range n).foldl
      (fun acc j => acc ||| (((g j) &&& 0xff#128) <<< (j * 8))) 0#128) i =
      if i < n then (g i).setWidth 8 else 0#8 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil,
        lane8_orr_and_shift _ (g m) m hi, ih]
    by_cases him : i = m
    · subst him; simp
    · by_cases hlt : i < m
      · simp [him, hlt, show i < m + 1 by omega]
      · simp [him, hlt, show ¬ (i < m + 1) by omega]

/-- Extract 16-bit lane `i` (`i < 8`) from a `List.range n` masked shift-OR fold. -/
theorem lane16_foldl_range (n : Nat) (g : Nat → BitVec 128) {i : Nat} (hi : i < 8) :
    Pure.lane16 ((List.range n).foldl
      (fun acc j => acc ||| (((g j) &&& 0xffff#128) <<< (j * 16))) 0#128) i =
      if i < n then (g i).setWidth 16 else 0#16 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil,
        lane16_orr_and_shift _ (g m) m hi, ih]
    by_cases him : i = m
    · subst him; simp
    · by_cases hlt : i < m
      · simp [him, hlt, show i < m + 1 by omega]
      · simp [him, hlt, show ¬ (i < m + 1) by omega]

/-- Extract 32-bit lane `i` (`i < 4`) from a `List.range n` masked shift-OR fold. -/
theorem lane32_foldl_range (n : Nat) (g : Nat → BitVec 128) {i : Nat} (hi : i < 4) :
    Pure.lane32 ((List.range n).foldl
      (fun acc j => acc ||| (((g j) &&& 0xffffffff#128) <<< (j * 32))) 0#128) i =
      if i < n then (g i).setWidth 32 else 0#32 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil,
        lane32_orr_and_shift _ (g m) m hi, ih]
    by_cases him : i = m
    · subst him; simp
    · by_cases hlt : i < m
      · simp [him, hlt, show i < m + 1 by omega]
      · simp [him, hlt, show ¬ (i < m + 1) by omega]

/-- Extract 64-bit lane `i` (`i < 2`) from a `List.range n` masked shift-OR fold. -/
theorem lane64_foldl_range (n : Nat) (g : Nat → BitVec 128) {i : Nat} (hi : i < 2) :
    Pure.lane64 ((List.range n).foldl
      (fun acc j => acc ||| (((g j) &&& 0xffffffffffffffff#128) <<< (j * 64))) 0#128) i =
      if i < n then (g i).setWidth 64 else 0#64 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil,
        lane64_orr_and_shift _ (g m) m hi, ih]
    by_cases him : i = m
    · subst him; simp
    · by_cases hlt : i < m
      · simp [him, hlt, show i < m + 1 by omega]
      · simp [him, hlt, show ¬ (i < m + 1) by omega]

/-! ## 2. Public `zipSimdLanes`, `mapSimdLanes`, and `narrowSimdLanes` Fold Unfoldings -/

/-- Unfold `Arm64.zipSimdLanes true 8` (`16B`) into a `List.range 16` fold. -/
theorem zipSimdLanes_true_8 (vn vm : BitVec 128) (f : BitVec 128 → BitVec 128 → BitVec 128) :
    zipSimdLanes true 8 vn vm f =
      (List.range 16).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 8)) &&& 0xff#128)
                     ((vm >>> (j * 8)) &&& 0xff#128)) &&& 0xff#128) <<< (j * 8))) 0#128 := by
  dsimp only [zipSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.zipSimdLanes false 8` (`8B`) into a `List.range 8` fold. -/
theorem zipSimdLanes_false_8 (vn vm : BitVec 128) (f : BitVec 128 → BitVec 128 → BitVec 128) :
    zipSimdLanes false 8 vn vm f =
      (List.range 8).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 8)) &&& 0xff#128)
                     ((vm >>> (j * 8)) &&& 0xff#128)) &&& 0xff#128) <<< (j * 8))) 0#128 := by
  dsimp only [zipSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.zipSimdLanes true 16` (`8H`) into a `List.range 8` fold. -/
theorem zipSimdLanes_true_16 (vn vm : BitVec 128) (f : BitVec 128 → BitVec 128 → BitVec 128) :
    zipSimdLanes true 16 vn vm f =
      (List.range 8).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 16)) &&& 0xffff#128)
                     ((vm >>> (j * 16)) &&& 0xffff#128)) &&& 0xffff#128) <<< (j * 16))) 0#128 := by
  dsimp only [zipSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.zipSimdLanes false 16` (`4H`) into a `List.range 4` fold. -/
theorem zipSimdLanes_false_16 (vn vm : BitVec 128) (f : BitVec 128 → BitVec 128 → BitVec 128) :
    zipSimdLanes false 16 vn vm f =
      (List.range 4).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 16)) &&& 0xffff#128)
                     ((vm >>> (j * 16)) &&& 0xffff#128)) &&& 0xffff#128) <<< (j * 16))) 0#128 := by
  dsimp only [zipSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.zipSimdLanes true 32` (`4S`) into a `List.range 4` fold. -/
theorem zipSimdLanes_true_32 (vn vm : BitVec 128) (f : BitVec 128 → BitVec 128 → BitVec 128) :
    zipSimdLanes true 32 vn vm f =
      (List.range 4).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 32)) &&& 0xffffffff#128)
                     ((vm >>> (j * 32)) &&& 0xffffffff#128)) &&& 0xffffffff#128) <<< (j * 32))) 0#128 := by
  dsimp only [zipSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.zipSimdLanes false 32` (`2S`) into a `List.range 2` fold. -/
theorem zipSimdLanes_false_32 (vn vm : BitVec 128) (f : BitVec 128 → BitVec 128 → BitVec 128) :
    zipSimdLanes false 32 vn vm f =
      (List.range 2).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 32)) &&& 0xffffffff#128)
                     ((vm >>> (j * 32)) &&& 0xffffffff#128)) &&& 0xffffffff#128) <<< (j * 32))) 0#128 := by
  dsimp only [zipSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.zipSimdLanes true 64` (`2D`) into a `List.range 2` fold. -/
theorem zipSimdLanes_true_64 (vn vm : BitVec 128) (f : BitVec 128 → BitVec 128 → BitVec 128) :
    zipSimdLanes true 64 vn vm f =
      (List.range 2).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 64)) &&& 0xffffffffffffffff#128)
                     ((vm >>> (j * 64)) &&& 0xffffffffffffffff#128)) &&& 0xffffffffffffffff#128) <<< (j * 64))) 0#128 := by
  dsimp only [zipSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.mapSimdLanes true 8` (`16B`) into a `List.range 16` fold. -/
theorem mapSimdLanes_true_8 (vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    mapSimdLanes true 8 vn f =
      (List.range 16).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 8)) &&& 0xff#128)) &&& 0xff#128) <<< (j * 8))) 0#128 := by
  dsimp only [mapSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.mapSimdLanes false 8` (`8B`) into a `List.range 8` fold. -/
theorem mapSimdLanes_false_8 (vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    mapSimdLanes false 8 vn f =
      (List.range 8).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 8)) &&& 0xff#128)) &&& 0xff#128) <<< (j * 8))) 0#128 := by
  dsimp only [mapSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.mapSimdLanes true 16` (`8H`) into a `List.range 8` fold. -/
theorem mapSimdLanes_true_16 (vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    mapSimdLanes true 16 vn f =
      (List.range 8).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 16)) &&& 0xffff#128)) &&& 0xffff#128) <<< (j * 16))) 0#128 := by
  dsimp only [mapSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.mapSimdLanes false 16` (`4H`) into a `List.range 4` fold. -/
theorem mapSimdLanes_false_16 (vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    mapSimdLanes false 16 vn f =
      (List.range 4).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 16)) &&& 0xffff#128)) &&& 0xffff#128) <<< (j * 16))) 0#128 := by
  dsimp only [mapSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.mapSimdLanes true 32` (`4S`) into a `List.range 4` fold. -/
theorem mapSimdLanes_true_32 (vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    mapSimdLanes true 32 vn f =
      (List.range 4).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 32)) &&& 0xffffffff#128)) &&& 0xffffffff#128) <<< (j * 32))) 0#128 := by
  dsimp only [mapSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.mapSimdLanes false 32` (`2S`) into a `List.range 2` fold. -/
theorem mapSimdLanes_false_32 (vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    mapSimdLanes false 32 vn f =
      (List.range 2).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 32)) &&& 0xffffffff#128)) &&& 0xffffffff#128) <<< (j * 32))) 0#128 := by
  dsimp only [mapSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.mapSimdLanes true 64` (`2D`) into a `List.range 2` fold. -/
theorem mapSimdLanes_true_64 (vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    mapSimdLanes true 64 vn f =
      (List.range 2).foldl (fun acc j =>
        acc ||| (((f ((vn >>> (j * 64)) &&& 0xffffffffffffffff#128)) &&& 0xffffffffffffffff#128) <<< (j * 64))) 0#128 := by
  dsimp only [mapSimdLanes]
  simp only [Std.Legacy.Range.forIn_eq_forIn_range']
  rfl

/-- Unfold `Arm64.narrowSimdLanes false 8` (`8H -> 8B` low) into a `List.range 8` fold. -/
theorem narrowSimdLanes_false_8 (vd vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    narrowSimdLanes false 8 vd vn f =
      ((List.range 8).foldl (fun acc e =>
        acc ||| ((((f ((vn >>> (e * 16)) &&& 0xffff#128)).truncate 64) &&& 0xff#64) <<< (e * 8)))
        0#64).zeroExtend 128 := rfl

/-- Unfold `Arm64.narrowSimdLanes true 8` (`8H -> 16B` high) into a `List.range 8` fold. -/
theorem narrowSimdLanes_true_8 (vd vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    narrowSimdLanes true 8 vd vn f =
      ((List.range 8).foldl (fun acc e =>
        acc ||| ((((f ((vn >>> (e * 16)) &&& 0xffff#128)).truncate 64) &&& 0xff#64) <<< (e * 8)))
        0#64) ++ vd.truncate 64 := rfl

/-- Unfold `Arm64.narrowSimdLanes false 16` (`4S -> 4H` low) into a `List.range 4` fold. -/
theorem narrowSimdLanes_false_16 (vd vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    narrowSimdLanes false 16 vd vn f =
      ((List.range 4).foldl (fun acc e =>
        acc ||| ((((f ((vn >>> (e * 32)) &&& 0xffffffff#128)).truncate 64) &&& 0xffff#64) <<< (e * 16)))
        0#64).zeroExtend 128 := rfl

/-- Unfold `Arm64.narrowSimdLanes true 16` (`4S -> 8H` high) into a `List.range 4` fold. -/
theorem narrowSimdLanes_true_16 (vd vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    narrowSimdLanes true 16 vd vn f =
      ((List.range 4).foldl (fun acc e =>
        acc ||| ((((f ((vn >>> (e * 32)) &&& 0xffffffff#128)).truncate 64) &&& 0xffff#64) <<< (e * 16)))
        0#64) ++ vd.truncate 64 := rfl

/-- Unfold `Arm64.narrowSimdLanes false 32` (`2D -> 2S` low) into a `List.range 2` fold. -/
theorem narrowSimdLanes_false_32 (vd vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    narrowSimdLanes false 32 vd vn f =
      ((List.range 2).foldl (fun acc e =>
        acc ||| ((((f ((vn >>> (e * 64)) &&& 0xffffffffffffffff#128)).truncate 64) &&& 0xffffffff#64) <<< (e * 32)))
        0#64).zeroExtend 128 := rfl

/-- Unfold `Arm64.narrowSimdLanes true 32` (`2D -> 4S` high) into a `List.range 2` fold. -/
theorem narrowSimdLanes_true_32 (vd vn : BitVec 128) (f : BitVec 128 → BitVec 128) :
    narrowSimdLanes true 32 vd vn f =
      ((List.range 2).foldl (fun acc e =>
        acc ||| ((((f ((vn >>> (e * 64)) &&& 0xffffffffffffffff#128)).truncate 64) &&& 0xffffffff#64) <<< (e * 32)))
        0#64) ++ vd.truncate 64 := rfl

/-! ## 3. Lane-Value Extraction (`simdLaneUInt` / `simdLaneSInt` / `setWidth`) -/

private theorem mask_shr_8_eq_lane8 (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 8)) &&& 0xff#128) &&& 0xff#128 = (Pure.lane8 v i).zeroExtend 128 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_and, BitVec.getLsbD_and, mask8_getLsbD, BitVec.getLsbD_setWidth]
  simp only [hk, decide_true, Bool.true_and]
  by_cases hk8 : k < 8
  · simp only [hk8, decide_true, Bool.and_true]
    rw [Pure.getLsbD_lane8 v i k hk8, BitVec.getLsbD_ushiftRight]
  · simp only [hk8, decide_false, Bool.and_false]
    rw [BitVec.getLsbD_of_ge _ k (by omega)]

private theorem mask_shr_16_eq_lane16 (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 16)) &&& 0xffff#128) &&& 0xffff#128 = (Pure.lane16 v i).zeroExtend 128 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_and, BitVec.getLsbD_and, mask16_getLsbD, BitVec.getLsbD_setWidth]
  simp only [hk, decide_true, Bool.true_and]
  by_cases hk16 : k < 16
  · simp only [hk16, decide_true, Bool.and_true]
    rw [Pure.getLsbD_lane16 v i k hk16, BitVec.getLsbD_ushiftRight]
  · simp only [hk16, decide_false, Bool.and_false]
    rw [BitVec.getLsbD_of_ge _ k (by omega)]

private theorem mask_shr_32_eq_lane32 (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 32)) &&& 0xffffffff#128) &&& 0xffffffff#128 = (Pure.lane32 v i).zeroExtend 128 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_and, BitVec.getLsbD_and, mask32_getLsbD, BitVec.getLsbD_setWidth]
  simp only [hk, decide_true, Bool.true_and]
  by_cases hk32 : k < 32
  · simp only [hk32, decide_true, Bool.and_true]
    rw [Pure.getLsbD_lane32 v i k hk32, BitVec.getLsbD_ushiftRight]
  · simp only [hk32, decide_false, Bool.and_false]
    rw [BitVec.getLsbD_of_ge _ k (by omega)]

private theorem mask_shr_64_eq_lane64 (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 64)) &&& 0xffffffffffffffff#128) &&& 0xffffffffffffffff#128 =
      (Pure.lane64 v i).zeroExtend 128 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_and, BitVec.getLsbD_and, mask64_getLsbD, BitVec.getLsbD_setWidth]
  simp only [hk, decide_true, Bool.true_and]
  by_cases hk64 : k < 64
  · simp only [hk64, decide_true, Bool.and_true]
    rw [Pure.getLsbD_lane64 v i k hk64, BitVec.getLsbD_ushiftRight]
  · simp only [hk64, decide_false, Bool.and_false]
    rw [BitVec.getLsbD_of_ge _ k (by omega)]

private theorem setWidth8_shr_and (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 8)) &&& 0xff#128).setWidth 8 = Pure.lane8 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask8_getLsbD,
      Pure.getLsbD_lane8 v i k hk, BitVec.getLsbD_ushiftRight]
  simp [hk]

private theorem setWidth16_shr_and (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 16)) &&& 0xffff#128).setWidth 16 = Pure.lane16 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask16_getLsbD,
      Pure.getLsbD_lane16 v i k hk, BitVec.getLsbD_ushiftRight]
  simp [hk]

private theorem setWidth32_shr_and (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 32)) &&& 0xffffffff#128).setWidth 32 = Pure.lane32 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask32_getLsbD,
      Pure.getLsbD_lane32 v i k hk, BitVec.getLsbD_ushiftRight]
  simp [hk]

private theorem setWidth64_shr_and (v : BitVec 128) (i : Nat) :
    ((v >>> (i * 64)) &&& 0xffffffffffffffff#128).setWidth 64 = Pure.lane64 v i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask64_getLsbD,
      Pure.getLsbD_lane64 v i k hk, BitVec.getLsbD_ushiftRight]
  simp [hk]

/-- Unsigned 8-bit `simdLaneUInt` equals `(Pure.lane8 v i).toNat`. -/
theorem simdLaneUInt8_eq_lane8 (v : BitVec 128) (i : Nat) :
    simdLaneUInt 8 ((v >>> (i * 8)) &&& 0xff#128) = ((Pure.lane8 v i).toNat : Int) := by
  dsimp only [simdLaneUInt]
  have hm : ((1#128 <<< 8) - 1#128) = 0xff#128 := by decide
  rw [hm, mask_shr_8_eq_lane8, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt (by have := (Pure.lane8 v i).isLt; omega)]
  rfl

/-- Unsigned 16-bit `simdLaneUInt` equals `(Pure.lane16 v i).toNat`. -/
theorem simdLaneUInt16_eq_lane16 (v : BitVec 128) (i : Nat) :
    simdLaneUInt 16 ((v >>> (i * 16)) &&& 0xffff#128) = ((Pure.lane16 v i).toNat : Int) := by
  dsimp only [simdLaneUInt]
  have hm : ((1#128 <<< 16) - 1#128) = 0xffff#128 := by decide
  rw [hm, mask_shr_16_eq_lane16, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt (by have := (Pure.lane16 v i).isLt; omega)]
  rfl

/-- Unsigned 32-bit `simdLaneUInt` equals `(Pure.lane32 v i).toNat`. -/
theorem simdLaneUInt32_eq_lane32 (v : BitVec 128) (i : Nat) :
    simdLaneUInt 32 ((v >>> (i * 32)) &&& 0xffffffff#128) = ((Pure.lane32 v i).toNat : Int) := by
  dsimp only [simdLaneUInt]
  have hm : ((1#128 <<< 32) - 1#128) = 0xffffffff#128 := by decide
  rw [hm, mask_shr_32_eq_lane32, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt (by have := (Pure.lane32 v i).isLt; omega)]
  rfl

/-- Unsigned 64-bit `simdLaneUInt` equals `(Pure.lane64 v i).toNat`. -/
theorem simdLaneUInt64_eq_lane64 (v : BitVec 128) (i : Nat) :
    simdLaneUInt 64 ((v >>> (i * 64)) &&& 0xffffffffffffffff#128) =
      ((Pure.lane64 v i).toNat : Int) := by
  dsimp only [simdLaneUInt]
  have hm : ((1#128 <<< 64) - 1#128) = 0xffffffffffffffff#128 := by decide
  rw [hm, mask_shr_64_eq_lane64, BitVec.toNat_setWidth,
      Nat.mod_eq_of_lt (by have := (Pure.lane64 v i).isLt; omega)]
  rfl

/-- Signed 8-bit `simdLaneSInt` equals `Pure.sLane8 v i`. -/
theorem simdLaneSInt8_eq_sLane8 (v : BitVec 128) (i : Nat) :
    simdLaneSInt 8 ((v >>> (i * 8)) &&& 0xff#128) = Pure.sLane8 v i := by
  have hbit : ((v >>> (i * 8)) &&& 0xff#128).getLsbD 7 = (Pure.lane8 v i).msb := by
    rw [BitVec.getLsbD_and, mask8_getLsbD, BitVec.msb_eq_getLsbD_last,
        Pure.getLsbD_lane8 v i 7 (by omega), BitVec.getLsbD_ushiftRight]
    simp
  dsimp only [simdLaneSInt, Pure.sLane8]
  rw [simdLaneUInt8_eq_lane8, show 8 - 1 = 7 from rfl, hbit, BitVec.toInt_eq_msb_cond]
  have hlt := (Pure.lane8 v i).isLt
  have h1 : Int.ofNat (1 <<< 8) = 256 := rfl
  rw [h1]
  split <;> omega

/-- Signed 16-bit `simdLaneSInt` equals `Pure.sLane16 v i`. -/
theorem simdLaneSInt16_eq_sLane16 (v : BitVec 128) (i : Nat) :
    simdLaneSInt 16 ((v >>> (i * 16)) &&& 0xffff#128) = Pure.sLane16 v i := by
  have hbit : ((v >>> (i * 16)) &&& 0xffff#128).getLsbD 15 = (Pure.lane16 v i).msb := by
    rw [BitVec.getLsbD_and, mask16_getLsbD, BitVec.msb_eq_getLsbD_last,
        Pure.getLsbD_lane16 v i 15 (by omega), BitVec.getLsbD_ushiftRight]
    simp
  dsimp only [simdLaneSInt, Pure.sLane16]
  rw [simdLaneUInt16_eq_lane16, show 16 - 1 = 15 from rfl, hbit, BitVec.toInt_eq_msb_cond]
  have hlt := (Pure.lane16 v i).isLt
  have h1 : Int.ofNat (1 <<< 16) = 65536 := rfl
  rw [h1]
  split <;> omega

/-- Signed 32-bit `simdLaneSInt` equals `Pure.sLane32 v i`. -/
theorem simdLaneSInt32_eq_sLane32 (v : BitVec 128) (i : Nat) :
    simdLaneSInt 32 ((v >>> (i * 32)) &&& 0xffffffff#128) = Pure.sLane32 v i := by
  have hbit : ((v >>> (i * 32)) &&& 0xffffffff#128).getLsbD 31 = (Pure.lane32 v i).msb := by
    rw [BitVec.getLsbD_and, mask32_getLsbD, BitVec.msb_eq_getLsbD_last,
        Pure.getLsbD_lane32 v i 31 (by omega), BitVec.getLsbD_ushiftRight]
    simp
  dsimp only [simdLaneSInt, Pure.sLane32]
  rw [simdLaneUInt32_eq_lane32, show 32 - 1 = 31 from rfl, hbit, BitVec.toInt_eq_msb_cond]
  have hlt := (Pure.lane32 v i).isLt
  have h1 : Int.ofNat (1 <<< 32) = 4294967296 := rfl
  rw [h1]
  split <;> omega

/-- Signed 64-bit `simdLaneSInt` equals `Pure.sLane64 v i`. -/
theorem simdLaneSInt64_eq_sLane64 (v : BitVec 128) (i : Nat) :
    simdLaneSInt 64 ((v >>> (i * 64)) &&& 0xffffffffffffffff#128) = Pure.sLane64 v i := by
  have hbit : ((v >>> (i * 64)) &&& 0xffffffffffffffff#128).getLsbD 63 = (Pure.lane64 v i).msb := by
    rw [BitVec.getLsbD_and, mask64_getLsbD, BitVec.msb_eq_getLsbD_last,
        Pure.getLsbD_lane64 v i 63 (by omega), BitVec.getLsbD_ushiftRight]
    simp
  dsimp only [simdLaneSInt, Pure.sLane64]
  rw [simdLaneUInt64_eq_lane64, show 64 - 1 = 63 from rfl, hbit, BitVec.toInt_eq_msb_cond]
  have hlt := (Pure.lane64 v i).isLt
  have h1 : Int.ofNat (1 <<< 64) = 18446744073709551616 := rfl
  rw [h1]
  split <;> omega

/-! ## 4. `intToSimdLane` & `aslRShr` Truncation Bridges -/

private theorem setWidth_ofInt_128_le {d : Nat} (hdvd : (2 ^ d : Int) ∣ (2 ^ 128 : Int))
    (_hpos : (0 : Int) < 2 ^ d) (z : Int) :
    (BitVec.ofInt 128 z).setWidth d = BitVec.ofInt d z := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_setWidth, BitVec.toNat_ofInt, BitVec.toNat_ofInt]
  have hpos128 : (0 : Int) < 2 ^ 128 := by decide
  have hnn128 : 0 ≤ z % (2 ^ 128 : Nat) := Int.emod_nonneg z (by omega)
  have hnnd : 0 ≤ z % (2 ^ d : Nat) := Int.emod_nonneg z (by
    have hcast : ((2 ^ d : Nat) : Int) = (2 ^ d : Int) := by simp
    omega)
  have heq : (z % ((2 ^ 128 : Nat) : Int)) % ((2 ^ d : Nat) : Int) = z % ((2 ^ d : Nat) : Int) := by
    have h1 : ((2 ^ 128 : Nat) : Int) = (2 ^ 128 : Int) := by simp
    have h2 : ((2 ^ d : Nat) : Int) = (2 ^ d : Int) := by simp
    rw [h1, h2]
    exact Int.emod_emod_of_dvd z hdvd
  rw [← Int.toNat_of_nonneg hnn128, ← Int.toNat_of_nonneg hnnd] at heq
  exact Int.ofNat.inj (by simpa [Int.natCast_emod] using heq)

private theorem setWidth_intToSimdLane_8 (z : Int) :
    (intToSimdLane 8 z).setWidth 8 = BitVec.ofInt 8 z := by
  dsimp only [intToSimdLane]
  have hm : ((1#128 <<< 8) - 1#128) = 0xff#128 := by decide
  rw [hm]
  have hand : (BitVec.ofInt 128 z &&& 0xff#128).setWidth 8 = (BitVec.ofInt 128 z).setWidth 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask8_getLsbD]
    simp [hk]
  exact hand.trans (setWidth_ofInt_128_le ⟨2 ^ 120, by decide⟩ (by decide) z)

private theorem setWidth_intToSimdLane_16 (z : Int) :
    (intToSimdLane 16 z).setWidth 16 = BitVec.ofInt 16 z := by
  dsimp only [intToSimdLane]
  have hm : ((1#128 <<< 16) - 1#128) = 0xffff#128 := by decide
  rw [hm]
  have hand : (BitVec.ofInt 128 z &&& 0xffff#128).setWidth 16 = (BitVec.ofInt 128 z).setWidth 16 := by
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask16_getLsbD]
    simp [hk]
  exact hand.trans (setWidth_ofInt_128_le ⟨2 ^ 112, by decide⟩ (by decide) z)

private theorem setWidth_intToSimdLane_32 (z : Int) :
    (intToSimdLane 32 z).setWidth 32 = BitVec.ofInt 32 z := by
  dsimp only [intToSimdLane]
  have hm : ((1#128 <<< 32) - 1#128) = 0xffffffff#128 := by decide
  rw [hm]
  have hand : (BitVec.ofInt 128 z &&& 0xffffffff#128).setWidth 32 =
      (BitVec.ofInt 128 z).setWidth 32 := by
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask32_getLsbD]
    simp [hk]
  exact hand.trans (setWidth_ofInt_128_le ⟨2 ^ 96, by decide⟩ (by decide) z)

private theorem setWidth_intToSimdLane_64 (z : Int) :
    (intToSimdLane 64 z).setWidth 64 = BitVec.ofInt 64 z := by
  dsimp only [intToSimdLane]
  have hm : ((1#128 <<< 64) - 1#128) = 0xffffffffffffffff#128 := by decide
  rw [hm]
  have hand : (BitVec.ofInt 128 z &&& 0xffffffffffffffff#128).setWidth 64 =
      (BitVec.ofInt 128 z).setWidth 64 := by
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask64_getLsbD]
    simp [hk]
  exact hand.trans (setWidth_ofInt_128_le ⟨2 ^ 64, by decide⟩ (by decide) z)

private theorem aslRShr_uint_eq {w : Nat} (x : BitVec w) (s : Nat) :
    aslRShr (x.toNat : Int) s false = ((x >>> s).toNat : Int) := by
  dsimp only [aslRShr]
  by_cases hs : s = 0
  · subst hs; simp
  · have hb : (s == 0) = false := beq_false_of_ne hs
    simp only [hb, Bool.false_eq_true, ↓reduceIte]
    have hsh : (1 <<< s : Nat) = 2 ^ s := by rw [Nat.shiftLeft_eq, Nat.one_mul]
    change (x.toNat : Int) / ((1 <<< s : Nat) : Int) = ((x >>> s).toNat : Int)
    rw [hsh, BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
    simp [Int.natCast_ediv]

private theorem ofInt_aslRShr_sint_eq {w : Nat} (x : BitVec w) (s : Nat) :
    BitVec.ofInt w (aslRShr x.toInt s false) = x.sshiftRight s := by
  dsimp only [aslRShr]
  by_cases hs : s = 0
  · subst hs
    simp [BitVec.ofInt_toInt]
  · have hb : (s == 0) = false := beq_false_of_ne hs
    simp only [hb, Bool.false_eq_true, ↓reduceIte]
    have hsh : Int.ofNat (1 <<< s) = (2 ^ s : Int) := by
      rw [Nat.shiftLeft_eq, Nat.one_mul]
      simp
    rw [hsh, ← Pure.toInt_sshiftRight_eq_ediv x s, BitVec.ofInt_toInt]

private theorem ofInt_trunc_ushr {w d : Nat} (x : BitVec w) (s : Nat) :
    BitVec.ofInt d (aslRShr (x.toNat : Int) s false) = (x >>> s).setWidth d := by
  rw [aslRShr_uint_eq]
  change BitVec.ofNat d (x >>> s).toNat = (x >>> s).setWidth d
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_ofNat, BitVec.toNat_setWidth]

/-! ## 5. Narrowing Helpers for 64-Bit Halfwords (`XTN`/`XTN2`, `SHRN`/`SHRN2`) -/

private theorem lane8_64_orr_shift (acc x : BitVec 64) (j : Nat) {i : Nat} (hi : i < 8) :
    ((acc ||| ((x &&& 0xff#64) <<< (j * 8))).zeroExtend 128 |> fun v => Pure.lane8 v i) =
      if i = j then Pure.lane8 (acc.zeroExtend 128) i ||| x.setWidth 8
      else Pure.lane8 (acc.zeroExtend 128) i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hik : i * 8 + k < 64 := by omega
  have hik128 : i * 8 + k < 128 := by omega
  rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_setWidth]
  simp only [hik128, decide_true, Bool.true_and, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
    hik, BitVec.getLsbD_and, mask8_64_getLsbD]
  by_cases hij : i = j
  · subst hij
    simp only [↓reduceIte]
    rw [BitVec.getLsbD_or, Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    have hge : ¬ (i * 8 + k < i * 8) := by omega
    have hsub : i * 8 + k - i * 8 = k := by omega
    simp [hik128, hge, hsub, hk]
  · simp only [hij, ↓reduceIte]
    rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_setWidth]
    simp only [hik128, decide_true, Bool.true_and]
    by_cases hlt : i < j
    · simp [show i * 8 + k < j * 8 by omega]
    · simp [show ¬ (i * 8 + k < j * 8) by omega, show ¬ (i * 8 + k - j * 8 < 8) by omega]

private theorem lane8_foldl64_range (n : Nat) (g : Nat → BitVec 64) {i : Nat} (hi : i < 8) :
    Pure.lane8 (((List.range n).foldl
      (fun acc e => acc ||| (((g e) &&& 0xff#64) <<< (e * 8))) 0#64).zeroExtend 128) i =
      if i < n then (g i).setWidth 8 else 0#8 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil]
    have hstep := lane8_64_orr_shift
      ((List.range m).foldl (fun acc e => acc ||| (((g e) &&& 0xff#64) <<< (e * 8))) 0#64)
      (g m) m hi
    dsimp only at hstep
    rw [hstep, ih]
    by_cases him : i = m
    · subst him; simp
    · by_cases hlt : i < m
      · simp [him, hlt, show i < m + 1 by omega]
      · simp [him, hlt, show ¬ (i < m + 1) by omega]

private theorem lane16_64_orr_shift (acc x : BitVec 64) (j : Nat) {i : Nat} (hi : i < 4) :
    Pure.lane16 ((acc ||| ((x &&& 0xffff#64) <<< (j * 16))).zeroExtend 128) i =
      if i = j then Pure.lane16 (acc.zeroExtend 128) i ||| x.setWidth 16
      else Pure.lane16 (acc.zeroExtend 128) i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hik : i * 16 + k < 64 := by omega
  have hik128 : i * 16 + k < 128 := by omega
  rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_setWidth]
  simp only [hik128, decide_true, Bool.true_and, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
    hik, BitVec.getLsbD_and, mask16_64_getLsbD]
  by_cases hij : i = j
  · subst hij
    simp only [↓reduceIte]
    rw [BitVec.getLsbD_or, Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    have hge : ¬ (i * 16 + k < i * 16) := by omega
    have hsub : i * 16 + k - i * 16 = k := by omega
    simp [hik128, hge, hsub, hk]
  · simp only [hij, ↓reduceIte]
    rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_setWidth]
    simp only [hik128, decide_true, Bool.true_and]
    by_cases hlt : i < j
    · simp [show i * 16 + k < j * 16 by omega]
    · simp [show ¬ (i * 16 + k < j * 16) by omega, show ¬ (i * 16 + k - j * 16 < 16) by omega]

private theorem lane16_foldl64_range (n : Nat) (g : Nat → BitVec 64) {i : Nat} (hi : i < 4) :
    Pure.lane16 (((List.range n).foldl
      (fun acc e => acc ||| (((g e) &&& 0xffff#64) <<< (e * 16))) 0#64).zeroExtend 128) i =
      if i < n then (g i).setWidth 16 else 0#16 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil,
        lane16_64_orr_shift _ (g m) m hi, ih]
    by_cases him : i = m
    · subst him; simp
    · by_cases hlt : i < m
      · simp [him, hlt, show i < m + 1 by omega]
      · simp [him, hlt, show ¬ (i < m + 1) by omega]

private theorem lane32_64_orr_shift (acc x : BitVec 64) (j : Nat) {i : Nat} (hi : i < 2) :
    Pure.lane32 ((acc ||| ((x &&& 0xffffffff#64) <<< (j * 32))).zeroExtend 128) i =
      if i = j then Pure.lane32 (acc.zeroExtend 128) i ||| x.setWidth 32
      else Pure.lane32 (acc.zeroExtend 128) i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  have hik : i * 32 + k < 64 := by omega
  have hik128 : i * 32 + k < 128 := by omega
  rw [Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_setWidth]
  simp only [hik128, decide_true, Bool.true_and, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
    hik, BitVec.getLsbD_and, mask32_64_getLsbD]
  by_cases hij : i = j
  · subst hij
    simp only [↓reduceIte]
    rw [BitVec.getLsbD_or, Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    have hge : ¬ (i * 32 + k < i * 32) := by omega
    have hsub : i * 32 + k - i * 32 = k := by omega
    simp [hik128, hge, hsub, hk]
  · simp only [hij, ↓reduceIte]
    rw [Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_setWidth]
    simp only [hik128, decide_true, Bool.true_and]
    by_cases hlt : i < j
    · simp [show i * 32 + k < j * 32 by omega]
    · simp [show ¬ (i * 32 + k < j * 32) by omega, show ¬ (i * 32 + k - j * 32 < 32) by omega]

private theorem lane32_foldl64_range (n : Nat) (g : Nat → BitVec 64) {i : Nat} (hi : i < 2) :
    Pure.lane32 (((List.range n).foldl
      (fun acc e => acc ||| (((g e) &&& 0xffffffff#64) <<< (e * 32))) 0#64).zeroExtend 128) i =
      if i < n then (g i).setWidth 32 else 0#32 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil,
        lane32_64_orr_shift _ (g m) m hi, ih]
    by_cases him : i = m
    · subst him; simp
    · by_cases hlt : i < m
      · simp [him, hlt, show i < m + 1 by omega]
      · simp [him, hlt, show ¬ (i < m + 1) by omega]

private theorem lane8_zeroExtend64_of_ge (x : BitVec 64) {i : Nat} (hge : 8 ≤ i) (hi : i < 16) :
    Pure.lane8 (x.zeroExtend 128) i = 0#8 := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_setWidth, BitVec.getLsbD_of_ge x _ (by omega)]
  simp

private theorem lane16_zeroExtend64_of_ge (x : BitVec 64) {i : Nat} (hge : 4 ≤ i) (hi : i < 8) :
    Pure.lane16 (x.zeroExtend 128) i = 0#16 := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_setWidth, BitVec.getLsbD_of_ge x _ (by omega)]
  simp

private theorem lane32_zeroExtend64_of_ge (x : BitVec 64) {i : Nat} (hge : 2 ≤ i) (hi : i < 4) :
    Pure.lane32 (x.zeroExtend 128) i = 0#32 := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_setWidth, BitVec.getLsbD_of_ge x _ (by omega)]
  simp

private theorem lane8_append64 (hi64 : BitVec 64) (vd : BitVec 128) {i : Nat} (hi : i < 16) :
    Pure.lane8 (hi64 ++ vd.truncate 64) i =
      if i < 8 then Pure.lane8 vd i else Pure.lane8 (hi64.zeroExtend 128) (i - 8) := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_append]
  by_cases hi8 : i < 8
  · have hlt : i * 8 + k < 64 := by omega
    simp only [hi8, hlt, ↓reduceIte, BitVec.getLsbD_setWidth, decide_true, Bool.true_and]
    exact (Pure.getLsbD_lane8 vd i k hk).symm
  · have hge : ¬ (i * 8 + k < 64) := by omega
    have hsub : i * 8 + k - 64 = (i - 8) * 8 + k := by omega
    have hlt128 : (i - 8) * 8 + k < 128 := by omega
    simp only [hi8, hge, ↓reduceIte, hsub]
    rw [Pure.getLsbD_lane8 _ (i - 8) k hk, BitVec.getLsbD_setWidth]
    simp [hlt128]

private theorem lane16_append64 (hi64 : BitVec 64) (vd : BitVec 128) {i : Nat} (hi : i < 8) :
    Pure.lane16 (hi64 ++ vd.truncate 64) i =
      if i < 4 then Pure.lane16 vd i else Pure.lane16 (hi64.zeroExtend 128) (i - 4) := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_append]
  by_cases hi4 : i < 4
  · have hlt : i * 16 + k < 64 := by omega
    simp only [hi4, hlt, ↓reduceIte, BitVec.getLsbD_setWidth, decide_true, Bool.true_and]
    exact (Pure.getLsbD_lane16 vd i k hk).symm
  · have hge : ¬ (i * 16 + k < 64) := by omega
    have hsub : i * 16 + k - 64 = (i - 4) * 16 + k := by omega
    have hlt128 : (i - 4) * 16 + k < 128 := by omega
    simp only [hi4, hge, ↓reduceIte, hsub]
    rw [Pure.getLsbD_lane16 _ (i - 4) k hk, BitVec.getLsbD_setWidth]
    simp [hlt128]

private theorem lane32_append64 (hi64 : BitVec 64) (vd : BitVec 128) {i : Nat} (hi : i < 4) :
    Pure.lane32 (hi64 ++ vd.truncate 64) i =
      if i < 2 then Pure.lane32 vd i else Pure.lane32 (hi64.zeroExtend 128) (i - 2) := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_append]
  by_cases hi2 : i < 2
  · have hlt : i * 32 + k < 64 := by omega
    simp only [hi2, hlt, ↓reduceIte, BitVec.getLsbD_setWidth, decide_true, Bool.true_and]
    exact (Pure.getLsbD_lane32 vd i k hk).symm
  · have hge : ¬ (i * 32 + k < 64) := by omega
    have hsub : i * 32 + k - 64 = (i - 2) * 32 + k := by omega
    have hlt128 : (i - 2) * 32 + k < 128 := by omega
    simp only [hi2, hge, ↓reduceIte, hsub]
    rw [Pure.getLsbD_lane32 _ (i - 2) k hk, BitVec.getLsbD_setWidth]
    simp [hlt128]

private theorem setWidth8_truncate64 (x : BitVec 128) :
    (x.truncate 64).setWidth 8 = x.setWidth 8 := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
  simp [hk, show k < 64 by omega]

private theorem setWidth16_truncate64 (x : BitVec 128) :
    (x.truncate 64).setWidth 16 = x.setWidth 16 := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
  simp [hk, show k < 64 by omega]

private theorem setWidth32_truncate64 (x : BitVec 128) :
    (x.truncate 64).setWidth 32 = x.setWidth 32 := by
  apply BitVec.eq_of_getLsbD_eq; intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
  simp [hk, show k < 64 by omega]

/-! ## 6. `@[simp]` Bridges: `XTN`/`XTN2` and `SHRN`/`SHRN2` -/

/-- `XTN Vd.8B, Vn.8H` (`narrowSimdLanes false 8`) equals `Pure.simdXtn8 vn`. -/
@[simp] theorem narrowSimdLanes_xtn_8b (vd vn : BitVec 128) :
    narrowSimdLanes false 8 vd vn (fun wide => wide) = Pure.simdXtn8 vn := by
  rw [narrowSimdLanes_false_8]
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [Pure.lane8_simdXtn8 vn hi]
  by_cases hi8 : i < 8
  · rw [lane8_foldl64_range 8 _ hi8]
    simp only [hi8, ↓reduceIte, setWidth8_truncate64]
    rw [← setWidth16_shr_and vn i]
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    simp [hk, show k < 16 by omega]
  · simp [hi8, lane8_zeroExtend64_of_ge _ (by omega) hi]

/-- `XTN2 Vd.16B, Vn.8H` (`narrowSimdLanes true 8`) equals `Pure.simdXtn2_8 vd vn`. -/
@[simp] theorem narrowSimdLanes_xtn2_16b (vd vn : BitVec 128) :
    narrowSimdLanes true 8 vd vn (fun wide => wide) = Pure.simdXtn2_8 vd vn := by
  rw [narrowSimdLanes_true_8]
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [lane8_append64 _ vd hi, Pure.lane8_simdXtn2_8 vd vn hi]
  by_cases hi8 : i < 8
  · simp [hi8]
  · have hlt : i - 8 < 8 := by omega
    simp only [hi8, ↓reduceIte, lane8_foldl64_range 8 _ hlt, hlt, setWidth8_truncate64]
    rw [← setWidth16_shr_and vn (i - 8)]
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    simp [hk, show k < 16 by omega]

/-- `XTN Vd.4H, Vn.4S` (`narrowSimdLanes false 16`) equals `Pure.simdXtn16 vn`. -/
@[simp] theorem narrowSimdLanes_xtn_4h (vd vn : BitVec 128) :
    narrowSimdLanes false 16 vd vn (fun wide => wide) = Pure.simdXtn16 vn := by
  rw [narrowSimdLanes_false_16]
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [Pure.lane16_simdXtn16 vn hi]
  by_cases hi4 : i < 4
  · rw [lane16_foldl64_range 4 _ hi4]
    simp only [hi4, ↓reduceIte, setWidth16_truncate64]
    rw [← setWidth32_shr_and vn i]
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    simp [hk, show k < 32 by omega]
  · simp [hi4, lane16_zeroExtend64_of_ge _ (by omega) hi]

/-- `XTN2 Vd.8H, Vn.4S` (`narrowSimdLanes true 16`) equals `Pure.simdXtn2_16 vd vn`. -/
@[simp] theorem narrowSimdLanes_xtn2_8h (vd vn : BitVec 128) :
    narrowSimdLanes true 16 vd vn (fun wide => wide) = Pure.simdXtn2_16 vd vn := by
  rw [narrowSimdLanes_true_16]
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [lane16_append64 _ vd hi, Pure.lane16_simdXtn2_16 vd vn hi]
  by_cases hi4 : i < 4
  · simp [hi4]
  · have hlt : i - 4 < 4 := by omega
    simp only [hi4, ↓reduceIte, lane16_foldl64_range 4 _ hlt, hlt, setWidth16_truncate64]
    rw [← setWidth32_shr_and vn (i - 4)]
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    simp [hk, show k < 32 by omega]

/-- `XTN Vd.2S, Vn.2D` (`narrowSimdLanes false 32`) equals `Pure.simdXtn32 vn`. -/
@[simp] theorem narrowSimdLanes_xtn_2s (vd vn : BitVec 128) :
    narrowSimdLanes false 32 vd vn (fun wide => wide) = Pure.simdXtn32 vn := by
  rw [narrowSimdLanes_false_32]
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [Pure.lane32_simdXtn32 vn hi]
  by_cases hi2 : i < 2
  · rw [lane32_foldl64_range 2 _ hi2]
    simp only [hi2, ↓reduceIte, setWidth32_truncate64]
    rw [← setWidth64_shr_and vn i]
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    simp [hk, show k < 64 by omega]
  · simp [hi2, lane32_zeroExtend64_of_ge _ (by omega) hi]

/-- `XTN2 Vd.4S, Vn.2D` (`narrowSimdLanes true 32`) equals `Pure.simdXtn2_32 vd vn`. -/
@[simp] theorem narrowSimdLanes_xtn2_4s (vd vn : BitVec 128) :
    narrowSimdLanes true 32 vd vn (fun wide => wide) = Pure.simdXtn2_32 vd vn := by
  rw [narrowSimdLanes_true_32]
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [lane32_append64 _ vd hi, Pure.lane32_simdXtn2_32 vd vn hi]
  by_cases hi2 : i < 2
  · simp [hi2]
  · have hlt : i - 2 < 2 := by omega
    simp only [hi2, ↓reduceIte, lane32_foldl64_range 2 _ hlt, hlt, setWidth32_truncate64]
    rw [← setWidth64_shr_and vn (i - 2)]
    apply BitVec.eq_of_getLsbD_eq; intro k hk
    rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    simp [hk, show k < 64 by omega]

/-- `SHRN Vd.8B, Vn.8H, #s` equals `Pure.simdShrn8 vn s`. -/
@[simp] theorem narrowSimdLanes_shrn_8b (vd vn : BitVec 128) (s : Nat) :
    narrowSimdLanes false 8 vd vn
      (fun wide => intToSimdLane 8 (aslRShr (simdLaneUInt 16 wide) s false)) =
      Pure.simdShrn8 vn s := by
  rw [narrowSimdLanes_false_8]
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [Pure.lane8_simdShrn8 vn s hi]
  by_cases hi8 : i < 8
  · rw [lane8_foldl64_range 8 _ hi8]
    simp only [hi8, ↓reduceIte, setWidth8_truncate64, simdLaneUInt16_eq_lane16,
      setWidth_intToSimdLane_8, ofInt_trunc_ushr]
  · simp [hi8, lane8_zeroExtend64_of_ge _ (by omega) hi]

/-- `SHRN2 Vd.16B, Vn.8H, #s` equals `Pure.simdShrn2_8 vd vn s`. -/
@[simp] theorem narrowSimdLanes_shrn2_16b (vd vn : BitVec 128) (s : Nat) :
    narrowSimdLanes true 8 vd vn
      (fun wide => intToSimdLane 8 (aslRShr (simdLaneUInt 16 wide) s false)) =
      Pure.simdShrn2_8 vd vn s := by
  rw [narrowSimdLanes_true_8]
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [lane8_append64 _ vd hi, Pure.lane8_simdShrn2_8 vd vn s hi]
  by_cases hi8 : i < 8
  · simp [hi8]
  · have hlt : i - 8 < 8 := by omega
    simp only [hi8, ↓reduceIte, lane8_foldl64_range 8 _ hlt, hlt, setWidth8_truncate64,
      simdLaneUInt16_eq_lane16, setWidth_intToSimdLane_8, ofInt_trunc_ushr]

/-- `SHRN Vd.4H, Vn.4S, #s` equals `Pure.simdShrn16 vn s`. -/
@[simp] theorem narrowSimdLanes_shrn_4h (vd vn : BitVec 128) (s : Nat) :
    narrowSimdLanes false 16 vd vn
      (fun wide => intToSimdLane 16 (aslRShr (simdLaneUInt 32 wide) s false)) =
      Pure.simdShrn16 vn s := by
  rw [narrowSimdLanes_false_16]
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [Pure.lane16_simdShrn16 vn s hi]
  by_cases hi4 : i < 4
  · rw [lane16_foldl64_range 4 _ hi4]
    simp only [hi4, ↓reduceIte, setWidth16_truncate64, simdLaneUInt32_eq_lane32,
      setWidth_intToSimdLane_16, ofInt_trunc_ushr]
  · simp [hi4, lane16_zeroExtend64_of_ge _ (by omega) hi]

/-- `SHRN2 Vd.8H, Vn.4S, #s` equals `Pure.simdShrn2_16 vd vn s`. -/
@[simp] theorem narrowSimdLanes_shrn2_8h (vd vn : BitVec 128) (s : Nat) :
    narrowSimdLanes true 16 vd vn
      (fun wide => intToSimdLane 16 (aslRShr (simdLaneUInt 32 wide) s false)) =
      Pure.simdShrn2_16 vd vn s := by
  rw [narrowSimdLanes_true_16]
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [lane16_append64 _ vd hi, Pure.lane16_simdShrn2_16 vd vn s hi]
  by_cases hi4 : i < 4
  · simp [hi4]
  · have hlt : i - 4 < 4 := by omega
    simp only [hi4, ↓reduceIte, lane16_foldl64_range 4 _ hlt, hlt, setWidth16_truncate64,
      simdLaneUInt32_eq_lane32, setWidth_intToSimdLane_16, ofInt_trunc_ushr]

/-- `SHRN Vd.2S, Vn.2D, #s` equals `Pure.simdShrn32 vn s`. -/
@[simp] theorem narrowSimdLanes_shrn_2s (vd vn : BitVec 128) (s : Nat) :
    narrowSimdLanes false 32 vd vn
      (fun wide => intToSimdLane 32 (aslRShr (simdLaneUInt 64 wide) s false)) =
      Pure.simdShrn32 vn s := by
  rw [narrowSimdLanes_false_32]
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [Pure.lane32_simdShrn32 vn s hi]
  by_cases hi2 : i < 2
  · rw [lane32_foldl64_range 2 _ hi2]
    simp only [hi2, ↓reduceIte, setWidth32_truncate64, simdLaneUInt64_eq_lane64,
      setWidth_intToSimdLane_32, ofInt_trunc_ushr]
  · simp [hi2, lane32_zeroExtend64_of_ge _ (by omega) hi]

/-- `SHRN2 Vd.4S, Vn.2D, #s` equals `Pure.simdShrn2_32 vd vn s`. -/
@[simp] theorem narrowSimdLanes_shrn2_4s (vd vn : BitVec 128) (s : Nat) :
    narrowSimdLanes true 32 vd vn
      (fun wide => intToSimdLane 32 (aslRShr (simdLaneUInt 64 wide) s false)) =
      Pure.simdShrn2_32 vd vn s := by
  rw [narrowSimdLanes_true_32]
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [lane32_append64 _ vd hi, Pure.lane32_simdShrn2_32 vd vn s hi]
  by_cases hi2 : i < 2
  · simp [hi2]
  · have hlt : i - 2 < 2 := by omega
    simp only [hi2, ↓reduceIte, lane32_foldl64_range 2 _ hlt, hlt, setWidth32_truncate64,
      simdLaneUInt64_eq_lane64, setWidth_intToSimdLane_32, ofInt_trunc_ushr]

/-! ## 7. `@[simp]` Bridges: `USRA`/`SSRA`, `SSHR`, `MUL`/`MLA`/`MLS` -/

private theorem setWidth_add_le {w d : Nat} (h : d ≤ w) (a b : BitVec w) :
    (a + b).setWidth d = a.setWidth d + b.setWidth d := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_setWidth, BitVec.toNat_add, BitVec.toNat_add,
      BitVec.toNat_setWidth, BitVec.toNat_setWidth,
      Nat.mod_mod_of_dvd _ (Nat.pow_dvd_pow 2 h), Nat.add_mod]

private theorem setWidth_mul_le {w d : Nat} (h : d ≤ w) (a b : BitVec w) :
    (a * b).setWidth d = a.setWidth d * b.setWidth d := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_setWidth, BitVec.toNat_mul, BitVec.toNat_mul,
      BitVec.toNat_setWidth, BitVec.toNat_setWidth,
      Nat.mod_mod_of_dvd _ (Nat.pow_dvd_pow 2 h), Nat.mul_mod]

private theorem setWidth_sub_le {w d : Nat} (h : d ≤ w) (a b : BitVec w) :
    (a - b).setWidth d = a.setWidth d - b.setWidth d := by
  have hd : a.setWidth d = (a - b + b).setWidth d := by rw [BitVec.sub_add_cancel]
  rw [setWidth_add_le h] at hd
  have hcancel : (a - b).setWidth d + b.setWidth d - b.setWidth d = (a - b).setWidth d :=
    BitVec.add_sub_cancel _ _
  rw [← hd] at hcancel
  exact hcancel.symm

/-- `USRA Vd.16B, Vn.16B, #s` equals `Pure.simdUsra8 vd vn s`. -/
@[simp] theorem zipSimdLanes_usra_16b (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 8 vn vd
      (fun lane acc => acc + intToSimdLane 8 (aslRShr (simdLaneUInt 8 lane) s false)) =
      Pure.simdUsra8 vd vn s := by
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [zipSimdLanes_true_8, lane8_foldl_range 16 _ hi, Pure.lane8_simdUsra8 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth8_shr_and, simdLaneUInt8_eq_lane8,
      setWidth_intToSimdLane_8, ofInt_trunc_ushr, BitVec.setWidth_eq]

/-- `USRA Vd.8H, Vn.8H, #s` equals `Pure.simdUsra16 vd vn s`. -/
@[simp] theorem zipSimdLanes_usra_8h (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 16 vn vd
      (fun lane acc => acc + intToSimdLane 16 (aslRShr (simdLaneUInt 16 lane) s false)) =
      Pure.simdUsra16 vd vn s := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdUsra16 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth16_shr_and, simdLaneUInt16_eq_lane16,
      setWidth_intToSimdLane_16, ofInt_trunc_ushr, BitVec.setWidth_eq]

/-- `USRA Vd.4S, Vn.4S, #s` equals `Pure.simdUsra32 vd vn s`. -/
@[simp] theorem zipSimdLanes_usra_4s (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 32 vn vd
      (fun lane acc => acc + intToSimdLane 32 (aslRShr (simdLaneUInt 32 lane) s false)) =
      Pure.simdUsra32 vd vn s := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdUsra32 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth32_shr_and, simdLaneUInt32_eq_lane32,
      setWidth_intToSimdLane_32, ofInt_trunc_ushr, BitVec.setWidth_eq]

/-- `USRA Vd.2D, Vn.2D, #s` equals `Pure.simdUsra64 vd vn s`. -/
@[simp] theorem zipSimdLanes_usra_2d (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 64 vn vd
      (fun lane acc => acc + intToSimdLane 64 (aslRShr (simdLaneUInt 64 lane) s false)) =
      Pure.simdUsra64 vd vn s := by
  apply Pure.eq_of_lane64_eq; intro i hi
  rw [zipSimdLanes_true_64, lane64_foldl_range 2 _ hi, Pure.lane64_simdUsra64 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth64_shr_and, simdLaneUInt64_eq_lane64,
      setWidth_intToSimdLane_64, ofInt_trunc_ushr, BitVec.setWidth_eq]

/-- `SSRA Vd.16B, Vn.16B, #s` equals `Pure.simdSsra8 vd vn s`. -/
@[simp] theorem zipSimdLanes_ssra_16b (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 8 vn vd
      (fun lane acc => acc + intToSimdLane 8 (aslRShr (simdLaneSInt 8 lane) s false)) =
      Pure.simdSsra8 vd vn s := by
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [zipSimdLanes_true_8, lane8_foldl_range 16 _ hi, Pure.lane8_simdSsra8 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth8_shr_and, simdLaneSInt8_eq_sLane8,
      setWidth_intToSimdLane_8, Pure.sLane8, ofInt_aslRShr_sint_eq]

/-- `SSRA Vd.8H, Vn.8H, #s` equals `Pure.simdSsra16 vd vn s`. -/
@[simp] theorem zipSimdLanes_ssra_8h (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 16 vn vd
      (fun lane acc => acc + intToSimdLane 16 (aslRShr (simdLaneSInt 16 lane) s false)) =
      Pure.simdSsra16 vd vn s := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdSsra16 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth16_shr_and, simdLaneSInt16_eq_sLane16,
      setWidth_intToSimdLane_16, Pure.sLane16, ofInt_aslRShr_sint_eq]

/-- `SSRA Vd.4S, Vn.4S, #s` equals `Pure.simdSsra32 vd vn s`. -/
@[simp] theorem zipSimdLanes_ssra_4s (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 32 vn vd
      (fun lane acc => acc + intToSimdLane 32 (aslRShr (simdLaneSInt 32 lane) s false)) =
      Pure.simdSsra32 vd vn s := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdSsra32 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth32_shr_and, simdLaneSInt32_eq_sLane32,
      setWidth_intToSimdLane_32, Pure.sLane32, ofInt_aslRShr_sint_eq]

/-- `SSRA Vd.2D, Vn.2D, #s` equals `Pure.simdSsra64 vd vn s`. -/
@[simp] theorem zipSimdLanes_ssra_2d (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 64 vn vd
      (fun lane acc => acc + intToSimdLane 64 (aslRShr (simdLaneSInt 64 lane) s false)) =
      Pure.simdSsra64 vd vn s := by
  apply Pure.eq_of_lane64_eq; intro i hi
  rw [zipSimdLanes_true_64, lane64_foldl_range 2 _ hi, Pure.lane64_simdSsra64 vd vn s hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth64_shr_and, simdLaneSInt64_eq_sLane64,
      setWidth_intToSimdLane_64, Pure.sLane64, ofInt_aslRShr_sint_eq]

/-- `SSHR Vd.16B, Vn.16B, #s` equals `Pure.simdSshr8 vn s`. -/
@[simp] theorem zipSimdLanes_sshr_16b (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 8 vn vd
      (fun lane _ => intToSimdLane 8 (aslRShr (simdLaneSInt 8 lane) s false)) =
      Pure.simdSshr8 vn s := by
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [zipSimdLanes_true_8, lane8_foldl_range 16 _ hi, Pure.lane8_simdSshr8 vn s hi]
  simp only [hi, ↓reduceIte, simdLaneSInt8_eq_sLane8, setWidth_intToSimdLane_8,
    Pure.sLane8, ofInt_aslRShr_sint_eq]

/-- `SSHR Vd.8H, Vn.8H, #s` equals `Pure.simdSshr16 vn s`. -/
@[simp] theorem zipSimdLanes_sshr_8h (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 16 vn vd
      (fun lane _ => intToSimdLane 16 (aslRShr (simdLaneSInt 16 lane) s false)) =
      Pure.simdSshr16 vn s := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdSshr16 vn s hi]
  simp only [hi, ↓reduceIte, simdLaneSInt16_eq_sLane16, setWidth_intToSimdLane_16,
    Pure.sLane16, ofInt_aslRShr_sint_eq]

/-- `SSHR Vd.4S, Vn.4S, #s` equals `Pure.simdSshr32 vn s`. -/
@[simp] theorem zipSimdLanes_sshr_4s (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 32 vn vd
      (fun lane _ => intToSimdLane 32 (aslRShr (simdLaneSInt 32 lane) s false)) =
      Pure.simdSshr32 vn s := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdSshr32 vn s hi]
  simp only [hi, ↓reduceIte, simdLaneSInt32_eq_sLane32, setWidth_intToSimdLane_32,
    Pure.sLane32, ofInt_aslRShr_sint_eq]

/-- `SSHR Vd.2D, Vn.2D, #s` equals `Pure.simdSshr64 vn s`. -/
@[simp] theorem zipSimdLanes_sshr_2d (vn vd : BitVec 128) (s : Nat) :
    zipSimdLanes true 64 vn vd
      (fun lane _ => intToSimdLane 64 (aslRShr (simdLaneSInt 64 lane) s false)) =
      Pure.simdSshr64 vn s := by
  apply Pure.eq_of_lane64_eq; intro i hi
  rw [zipSimdLanes_true_64, lane64_foldl_range 2 _ hi, Pure.lane64_simdSshr64 vn s hi]
  simp only [hi, ↓reduceIte, simdLaneSInt64_eq_sLane64, setWidth_intToSimdLane_64,
    Pure.sLane64, ofInt_aslRShr_sint_eq]

/-- `MUL Vd.16B, Vn.16B, Vm.16B` equals `Pure.simdMul8 vn vm`. -/
@[simp] theorem zipSimdLanes_mul_16b (vn vm : BitVec 128) :
    zipSimdLanes true 8 vn vm (fun a b => a * b) = Pure.simdMul8 vn vm := by
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [zipSimdLanes_true_8, lane8_foldl_range 16 _ hi, Pure.lane8_simdMul8 vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_mul_le (by omega), setWidth8_shr_and, setWidth8_shr_and]

/-- `MUL Vd.8H, Vn.8H, Vm.8H` equals `Pure.simdMul16 vn vm`. -/
@[simp] theorem zipSimdLanes_mul_8h (vn vm : BitVec 128) :
    zipSimdLanes true 16 vn vm (fun a b => a * b) = Pure.simdMul16 vn vm := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdMul16 vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_mul_le (by omega), setWidth16_shr_and, setWidth16_shr_and]

/-- `MUL Vd.4S, Vn.4S, Vm.4S` equals `Pure.simdMul32 vn vm`. -/
@[simp] theorem zipSimdLanes_mul_4s (vn vm : BitVec 128) :
    zipSimdLanes true 32 vn vm (fun a b => a * b) = Pure.simdMul32 vn vm := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdMul32 vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_mul_le (by omega), setWidth32_shr_and, setWidth32_shr_and]

/-- `MLA Vd.16B, Vn.16B, Vm.16B` (after inner `simdMul8` normalization) equals `Pure.simdMla8 vd vn vm`. -/
@[simp] theorem zipSimdLanes_mla_16b (vd vn vm : BitVec 128) :
    zipSimdLanes true 8 vd (Pure.simdMul8 vn vm) (fun acc p => acc + p) =
      Pure.simdMla8 vd vn vm := by
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [zipSimdLanes_true_8, lane8_foldl_range 16 _ hi, Pure.lane8_simdMla8 vd vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth8_shr_and, setWidth8_shr_and, Pure.lane8_simdMul8 vn vm hi]

/-- `MLA Vd.8H, Vn.8H, Vm.8H` (after inner `simdMul16` normalization) equals `Pure.simdMla16 vd vn vm`. -/
@[simp] theorem zipSimdLanes_mla_8h (vd vn vm : BitVec 128) :
    zipSimdLanes true 16 vd (Pure.simdMul16 vn vm) (fun acc p => acc + p) =
      Pure.simdMla16 vd vn vm := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdMla16 vd vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth16_shr_and, setWidth16_shr_and, Pure.lane16_simdMul16 vn vm hi]

/-- `MLA Vd.4S, Vn.4S, Vm.4S` (after inner `simdMul32` normalization) equals `Pure.simdMla32 vd vn vm`. -/
@[simp] theorem zipSimdLanes_mla_4s (vd vn vm : BitVec 128) :
    zipSimdLanes true 32 vd (Pure.simdMul32 vn vm) (fun acc p => acc + p) =
      Pure.simdMla32 vd vn vm := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdMla32 vd vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_add_le (by omega), setWidth32_shr_and, setWidth32_shr_and, Pure.lane32_simdMul32 vn vm hi]

/-- `MLS Vd.16B, Vn.16B, Vm.16B` (after inner `simdMul8` normalization) equals `Pure.simdMls8 vd vn vm`. -/
@[simp] theorem zipSimdLanes_mls_16b (vd vn vm : BitVec 128) :
    zipSimdLanes true 8 vd (Pure.simdMul8 vn vm) (fun acc p => acc - p) =
      Pure.simdMls8 vd vn vm := by
  apply Pure.eq_of_lane8_eq; intro i hi
  rw [zipSimdLanes_true_8, lane8_foldl_range 16 _ hi, Pure.lane8_simdMls8 vd vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_sub_le (by omega), setWidth8_shr_and, setWidth8_shr_and, Pure.lane8_simdMul8 vn vm hi]

/-- `MLS Vd.8H, Vn.8H, Vm.8H` (after inner `simdMul16` normalization) equals `Pure.simdMls16 vd vn vm`. -/
@[simp] theorem zipSimdLanes_mls_8h (vd vn vm : BitVec 128) :
    zipSimdLanes true 16 vd (Pure.simdMul16 vn vm) (fun acc p => acc - p) =
      Pure.simdMls16 vd vn vm := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdMls16 vd vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_sub_le (by omega), setWidth16_shr_and, setWidth16_shr_and, Pure.lane16_simdMul16 vn vm hi]

/-- `MLS Vd.4S, Vn.4S, Vm.4S` (after inner `simdMul32` normalization) equals `Pure.simdMls32 vd vn vm`. -/
@[simp] theorem zipSimdLanes_mls_4s (vd vn vm : BitVec 128) :
    zipSimdLanes true 32 vd (Pure.simdMul32 vn vm) (fun acc p => acc - p) =
      Pure.simdMls32 vd vn vm := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdMls32 vd vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [setWidth_sub_le (by omega), setWidth32_shr_and, setWidth32_shr_and, Pure.lane32_simdMul32 vn vm hi]

/-! ## 8. `@[simp]` Bridges: `SQDMULH` / `SQRDMULH` (`8H` & `4S`) -/

private theorem setWidth16_aslSignedSat16 (x : Int) :
    (aslSignedSat 16 x).setWidth 16 = Pure.signedSat16 x := by
  dsimp only [aslSignedSat, Pure.signedSat16]
  exact setWidth_intToSimdLane_16 _

private theorem setWidth32_aslSignedSat32 (x : Int) :
    (aslSignedSat 32 x).setWidth 32 = Pure.signedSat32 x := by
  dsimp only [aslSignedSat, Pure.signedSat32]
  exact setWidth_intToSimdLane_32 _

/-- `SQDMULH Vd.8H, Vn.8H, Vm.8H` lane zipper equals `Pure.simdSqdmulh16 vn vm`. -/
@[simp] theorem zipSimdLanes_sqdmulh_8h (vn vm : BitVec 128) :
    zipSimdLanes true 16 vn vm
      (fun a b => aslSignedSat 16 (aslRShr (2 * simdLaneSInt 16 a * simdLaneSInt 16 b) 16 false)) =
      Pure.simdSqdmulh16 vn vm := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdSqdmulh16 vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [simdLaneSInt16_eq_sLane16 vn i, simdLaneSInt16_eq_sLane16 vm i, setWidth16_aslSignedSat16]
  rfl

/-- `SQRDMULH Vd.8H, Vn.8H, Vm.8H` lane zipper equals `Pure.simdSqrdmulh16 vn vm`. -/
@[simp] theorem zipSimdLanes_sqrdmulh_8h (vn vm : BitVec 128) :
    zipSimdLanes true 16 vn vm
      (fun a b => aslSignedSat 16 (aslRShr (2 * simdLaneSInt 16 a * simdLaneSInt 16 b) 16 true)) =
      Pure.simdSqrdmulh16 vn vm := by
  apply Pure.eq_of_lane16_eq; intro i hi
  rw [zipSimdLanes_true_16, lane16_foldl_range 8 _ hi, Pure.lane16_simdSqrdmulh16 vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [simdLaneSInt16_eq_sLane16 vn i, simdLaneSInt16_eq_sLane16 vm i, setWidth16_aslSignedSat16]
  rfl

/-- `SQDMULH Vd.4S, Vn.4S, Vm.4S` lane zipper equals `Pure.simdSqdmulh32 vn vm`. -/
@[simp] theorem zipSimdLanes_sqdmulh_4s (vn vm : BitVec 128) :
    zipSimdLanes true 32 vn vm
      (fun a b => aslSignedSat 32 (aslRShr (2 * simdLaneSInt 32 a * simdLaneSInt 32 b) 32 false)) =
      Pure.simdSqdmulh32 vn vm := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdSqdmulh32 vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [simdLaneSInt32_eq_sLane32 vn i, simdLaneSInt32_eq_sLane32 vm i, setWidth32_aslSignedSat32]
  rfl

/-- `SQRDMULH Vd.4S, Vn.4S, Vm.4S` lane zipper equals `Pure.simdSqrdmulh32 vn vm`. -/
@[simp] theorem zipSimdLanes_sqrdmulh_4s (vn vm : BitVec 128) :
    zipSimdLanes true 32 vn vm
      (fun a b => aslSignedSat 32 (aslRShr (2 * simdLaneSInt 32 a * simdLaneSInt 32 b) 32 true)) =
      Pure.simdSqrdmulh32 vn vm := by
  apply Pure.eq_of_lane32_eq; intro i hi
  rw [zipSimdLanes_true_32, lane32_foldl_range 4 _ hi, Pure.lane32_simdSqrdmulh32 vn vm hi]
  simp only [hi, ↓reduceIte]
  rw [simdLaneSInt32_eq_sLane32 vn i, simdLaneSInt32_eq_sLane32 vm i, setWidth32_aslSignedSat32]
  rfl

/-- `SQDMULH Vd.8H` saturation-flag zipper equals `Pure.sqdmulh16Sat` over `List.range 8`. -/
@[simp] theorem anyZipSimdLane_sqdmulh_8h (vn vm : BitVec 128) :
    anyZipSimdLane true 16 vn vm
      (fun a b => aslSignedSatFlag 16 (aslRShr (2 * simdLaneSInt 16 a * simdLaneSInt 16 b) 16 false)) =
      (List.range 8).any (fun i => Pure.sqdmulh16Sat (Pure.lane16 vn i) (Pure.lane16 vm i)) := by
  change (List.range 8).any (fun i =>
      aslSignedSatFlag 16 (aslRShr
        (2 * simdLaneSInt 16 ((vn >>> (i * 16)) &&& 0xffff#128) *
             simdLaneSInt 16 ((vm >>> (i * 16)) &&& 0xffff#128)) 16 false)) =
    (List.range 8).any (fun i => Pure.sqdmulh16Sat (Pure.lane16 vn i) (Pure.lane16 vm i))
  congr 1; funext i
  rw [simdLaneSInt16_eq_sLane16, simdLaneSInt16_eq_sLane16]
  dsimp only [aslSignedSatFlag, aslRShr, Pure.sqdmulh16Sat, Pure.sLane16]
  simp (config := { decide := true }) only [↓reduceIte]
  let q := (2 * (Pure.lane16 vn i).toInt * (Pure.lane16 vm i).toInt) / 65536
  change (decide (32767 < q) || decide (q < -32768)) = decide (32767 < q ∨ q < -32768)
  by_cases h1 : 32767 < q <;> by_cases h2 : q < -32768 <;> simp [h1, h2]

/-- `SQRDMULH Vd.8H` saturation-flag zipper equals `Pure.sqrdmulh16Sat` over `List.range 8`. -/
@[simp] theorem anyZipSimdLane_sqrdmulh_8h (vn vm : BitVec 128) :
    anyZipSimdLane true 16 vn vm
      (fun a b => aslSignedSatFlag 16 (aslRShr (2 * simdLaneSInt 16 a * simdLaneSInt 16 b) 16 true)) =
      (List.range 8).any (fun i => Pure.sqrdmulh16Sat (Pure.lane16 vn i) (Pure.lane16 vm i)) := by
  change (List.range 8).any (fun i =>
      aslSignedSatFlag 16 (aslRShr
        (2 * simdLaneSInt 16 ((vn >>> (i * 16)) &&& 0xffff#128) *
             simdLaneSInt 16 ((vm >>> (i * 16)) &&& 0xffff#128)) 16 true)) =
    (List.range 8).any (fun i => Pure.sqrdmulh16Sat (Pure.lane16 vn i) (Pure.lane16 vm i))
  congr 1; funext i
  rw [simdLaneSInt16_eq_sLane16, simdLaneSInt16_eq_sLane16]
  dsimp only [aslSignedSatFlag, aslRShr, Pure.sqrdmulh16Sat, Pure.sLane16]
  simp (config := { decide := true }) only [↓reduceIte]
  let q := (2 * (Pure.lane16 vn i).toInt * (Pure.lane16 vm i).toInt + 32768) / 65536
  change (decide (32767 < q) || decide (q < -32768)) = decide (32767 < q ∨ q < -32768)
  by_cases h1 : 32767 < q <;> by_cases h2 : q < -32768 <;> simp [h1, h2]

/-- `SQDMULH Vd.4S` saturation-flag zipper equals `Pure.sqdmulh32Sat` over `List.range 4`. -/
@[simp] theorem anyZipSimdLane_sqdmulh_4s (vn vm : BitVec 128) :
    anyZipSimdLane true 32 vn vm
      (fun a b => aslSignedSatFlag 32 (aslRShr (2 * simdLaneSInt 32 a * simdLaneSInt 32 b) 32 false)) =
      (List.range 4).any (fun i => Pure.sqdmulh32Sat (Pure.lane32 vn i) (Pure.lane32 vm i)) := by
  change (List.range 4).any (fun i =>
      aslSignedSatFlag 32 (aslRShr
        (2 * simdLaneSInt 32 ((vn >>> (i * 32)) &&& 0xffffffff#128) *
             simdLaneSInt 32 ((vm >>> (i * 32)) &&& 0xffffffff#128)) 32 false)) =
    (List.range 4).any (fun i => Pure.sqdmulh32Sat (Pure.lane32 vn i) (Pure.lane32 vm i))
  congr 1; funext i
  rw [simdLaneSInt32_eq_sLane32, simdLaneSInt32_eq_sLane32]
  dsimp only [aslSignedSatFlag, aslRShr, Pure.sqdmulh32Sat, Pure.sLane32]
  simp (config := { decide := true }) only [↓reduceIte]
  let q := (2 * (Pure.lane32 vn i).toInt * (Pure.lane32 vm i).toInt) / 4294967296
  change (decide (2147483647 < q) || decide (q < -2147483648)) =
    decide (2147483647 < q ∨ q < -2147483648)
  by_cases h1 : 2147483647 < q <;> by_cases h2 : q < -2147483648 <;> simp [h1, h2]

/-- `SQRDMULH Vd.4S` saturation-flag zipper equals `Pure.sqrdmulh32Sat` over `List.range 4`. -/
@[simp] theorem anyZipSimdLane_sqrdmulh_4s (vn vm : BitVec 128) :
    anyZipSimdLane true 32 vn vm
      (fun a b => aslSignedSatFlag 32 (aslRShr (2 * simdLaneSInt 32 a * simdLaneSInt 32 b) 32 true)) =
      (List.range 4).any (fun i => Pure.sqrdmulh32Sat (Pure.lane32 vn i) (Pure.lane32 vm i)) := by
  change (List.range 4).any (fun i =>
      aslSignedSatFlag 32 (aslRShr
        (2 * simdLaneSInt 32 ((vn >>> (i * 32)) &&& 0xffffffff#128) *
             simdLaneSInt 32 ((vm >>> (i * 32)) &&& 0xffffffff#128)) 32 true)) =
    (List.range 4).any (fun i => Pure.sqrdmulh32Sat (Pure.lane32 vn i) (Pure.lane32 vm i))
  congr 1; funext i
  rw [simdLaneSInt32_eq_sLane32, simdLaneSInt32_eq_sLane32]
  dsimp only [aslSignedSatFlag, aslRShr, Pure.sqrdmulh32Sat, Pure.sLane32]
  simp (config := { decide := true }) only [↓reduceIte]
  let q := (2 * (Pure.lane32 vn i).toInt * (Pure.lane32 vm i).toInt + 2147483648) / 4294967296
  change (decide (2147483647 < q) || decide (q < -2147483648)) =
    decide (2147483647 < q ∨ q < -2147483648)
  by_cases h1 : 2147483647 < q <;> by_cases h2 : q < -2147483648 <;> simp [h1, h2]

/-- `SQDMULH Vd.8H, Vn.8H, Vm.8H` (`q = true, u = false, size = 1#2, opcode = 22#5`) in
    `Arm64.evalSimdThreeSameExt` equals `Carbon.Pure.simdSqdmulh16 vn vm`. -/
@[simp] theorem evalSimdThreeSameExt_sqdmulh_8h (vd vn vm : BitVec 128) :
    evalSimdThreeSameExt true false 1#2 22#5 vd vn vm = .ok (Pure.simdSqdmulh16 vn vm) := by
  dsimp only [evalSimdThreeSameExt]
  simp (config := { decide := true }) only [↓reduceIte]
  have h16 : (8 <<< (1#2 : BitVec 2).toNat) = 16 := rfl
  rw [h16, zipSimdLanes_sqdmulh_8h]

/-- `SQRDMULH Vd.8H, Vn.8H, Vm.8H` (`q = true, u = true, size = 1#2, opcode = 22#5`) in
    `Arm64.evalSimdThreeSameExt` equals `Carbon.Pure.simdSqrdmulh16 vn vm`. -/
@[simp] theorem evalSimdThreeSameExt_sqrdmulh_8h (vd vn vm : BitVec 128) :
    evalSimdThreeSameExt true true 1#2 22#5 vd vn vm = .ok (Pure.simdSqrdmulh16 vn vm) := by
  dsimp only [evalSimdThreeSameExt]
  simp (config := { decide := true }) only [↓reduceIte]
  have h16 : (8 <<< (1#2 : BitVec 2).toNat) = 16 := rfl
  rw [h16, zipSimdLanes_sqrdmulh_8h]

/-- `SQDMULH Vd.4S, Vn.4S, Vm.4S` (`q = true, u = false, size = 2#2, opcode = 22#5`) in
    `Arm64.evalSimdThreeSameExt` equals `Carbon.Pure.simdSqdmulh32 vn vm`. -/
@[simp] theorem evalSimdThreeSameExt_sqdmulh_4s (vd vn vm : BitVec 128) :
    evalSimdThreeSameExt true false 2#2 22#5 vd vn vm = .ok (Pure.simdSqdmulh32 vn vm) := by
  dsimp only [evalSimdThreeSameExt]
  simp (config := { decide := true }) only [↓reduceIte]
  have h32 : (8 <<< (2#2 : BitVec 2).toNat) = 32 := rfl
  rw [h32, zipSimdLanes_sqdmulh_4s]

/-- `SQRDMULH Vd.4S, Vn.4S, Vm.4S` (`q = true, u = true, size = 2#2, opcode = 22#5`) in
    `Arm64.evalSimdThreeSameExt` equals `Carbon.Pure.simdSqrdmulh32 vn vm`. -/
@[simp] theorem evalSimdThreeSameExt_sqrdmulh_4s (vd vn vm : BitVec 128) :
    evalSimdThreeSameExt true true 2#2 22#5 vd vn vm = .ok (Pure.simdSqrdmulh32 vn vm) := by
  dsimp only [evalSimdThreeSameExt]
  simp (config := { decide := true }) only [↓reduceIte]
  have h32 : (8 <<< (2#2 : BitVec 2).toNat) = 32 := rfl
  rw [h32, zipSimdLanes_sqrdmulh_4s]

/-- Pure instruction-evaluator bridge for `SQDMULH Vd.8H, Vn.8H, Vm.8H`. -/
@[simp] theorem evalSimdThreeSamePure?_sqdmulh_8h
    (pc : BitVec 64) (rm rn rd : VReg) (rb : MachineRegs) :
    evalSimdThreeSamePure? pc true false 1#2 rm 22#5 rn rd rb =
      some (pc + 4#64,
        (rb.writeVReg128 rd (Pure.simdSqdmulh16 (rb.readVReg128 rn) (rb.readVReg128 rm))).orFpsr
          (if (List.range 8).any (fun i =>
              Pure.sqdmulh16Sat (Pure.lane16 (rb.readVReg128 rn) i) (Pure.lane16 (rb.readVReg128 rm) i))
           then fpsrQC else 0#32)) := by
  dsimp only [evalSimdThreeSamePure?, evalSimdThreeSameExtSatFlags]
  simp (config := { decide := true }) only [↓reduceIte]
  have h16 : (8 <<< (1#2 : BitVec 2).toNat) = 16 := rfl
  rw [evalSimdThreeSameExt_sqdmulh_8h, h16, anyZipSimdLane_sqdmulh_8h]
  rfl

/-- Pure instruction-evaluator bridge for `SQRDMULH Vd.8H, Vn.8H, Vm.8H`. -/
@[simp] theorem evalSimdThreeSamePure?_sqrdmulh_8h
    (pc : BitVec 64) (rm rn rd : VReg) (rb : MachineRegs) :
    evalSimdThreeSamePure? pc true true 1#2 rm 22#5 rn rd rb =
      some (pc + 4#64,
        (rb.writeVReg128 rd (Pure.simdSqrdmulh16 (rb.readVReg128 rn) (rb.readVReg128 rm))).orFpsr
          (if (List.range 8).any (fun i =>
              Pure.sqrdmulh16Sat (Pure.lane16 (rb.readVReg128 rn) i) (Pure.lane16 (rb.readVReg128 rm) i))
           then fpsrQC else 0#32)) := by
  dsimp only [evalSimdThreeSamePure?, evalSimdThreeSameExtSatFlags]
  simp (config := { decide := true }) only [↓reduceIte]
  have h16 : (8 <<< (1#2 : BitVec 2).toNat) = 16 := rfl
  rw [evalSimdThreeSameExt_sqrdmulh_8h, h16, anyZipSimdLane_sqrdmulh_8h]
  rfl

/-- Pure instruction-evaluator bridge for `SQDMULH Vd.4S, Vn.4S, Vm.4S`. -/
@[simp] theorem evalSimdThreeSamePure?_sqdmulh_4s
    (pc : BitVec 64) (rm rn rd : VReg) (rb : MachineRegs) :
    evalSimdThreeSamePure? pc true false 2#2 rm 22#5 rn rd rb =
      some (pc + 4#64,
        (rb.writeVReg128 rd (Pure.simdSqdmulh32 (rb.readVReg128 rn) (rb.readVReg128 rm))).orFpsr
          (if (List.range 4).any (fun i =>
              Pure.sqdmulh32Sat (Pure.lane32 (rb.readVReg128 rn) i) (Pure.lane32 (rb.readVReg128 rm) i))
           then fpsrQC else 0#32)) := by
  dsimp only [evalSimdThreeSamePure?, evalSimdThreeSameExtSatFlags]
  simp (config := { decide := true }) only [↓reduceIte]
  have h32 : (8 <<< (2#2 : BitVec 2).toNat) = 32 := rfl
  rw [evalSimdThreeSameExt_sqdmulh_4s, h32, anyZipSimdLane_sqdmulh_4s]
  rfl

/-- Pure instruction-evaluator bridge for `SQRDMULH Vd.4S, Vn.4S, Vm.4S`. -/
@[simp] theorem evalSimdThreeSamePure?_sqrdmulh_4s
    (pc : BitVec 64) (rm rn rd : VReg) (rb : MachineRegs) :
    evalSimdThreeSamePure? pc true true 2#2 rm 22#5 rn rd rb =
      some (pc + 4#64,
        (rb.writeVReg128 rd (Pure.simdSqrdmulh32 (rb.readVReg128 rn) (rb.readVReg128 rm))).orFpsr
          (if (List.range 4).any (fun i =>
              Pure.sqrdmulh32Sat (Pure.lane32 (rb.readVReg128 rn) i) (Pure.lane32 (rb.readVReg128 rm) i))
           then fpsrQC else 0#32)) := by
  dsimp only [evalSimdThreeSamePure?, evalSimdThreeSameExtSatFlags]
  simp (config := { decide := true }) only [↓reduceIte]
  have h32 : (8 <<< (2#2 : BitVec 2).toNat) = 32 := rfl
  rw [evalSimdThreeSameExt_sqrdmulh_4s, h32, anyZipSimdLane_sqrdmulh_4s]
  rfl

namespace Pure
export Carbon (
  lane8_foldl_range lane16_foldl_range lane32_foldl_range lane64_foldl_range
  zipSimdLanes_true_8 zipSimdLanes_false_8 zipSimdLanes_true_16 zipSimdLanes_false_16
  zipSimdLanes_true_32 zipSimdLanes_false_32 zipSimdLanes_true_64
  mapSimdLanes_true_8 mapSimdLanes_false_8 mapSimdLanes_true_16 mapSimdLanes_false_16
  mapSimdLanes_true_32 mapSimdLanes_false_32 mapSimdLanes_true_64
  narrowSimdLanes_false_8 narrowSimdLanes_true_8
  narrowSimdLanes_false_16 narrowSimdLanes_true_16
  narrowSimdLanes_false_32 narrowSimdLanes_true_32
  simdLaneUInt8_eq_lane8 simdLaneUInt16_eq_lane16
  simdLaneUInt32_eq_lane32 simdLaneUInt64_eq_lane64
  simdLaneSInt8_eq_sLane8 simdLaneSInt16_eq_sLane16
  simdLaneSInt32_eq_sLane32 simdLaneSInt64_eq_sLane64
)
end Pure

end Carbon
