/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Sep.Tactics
public import ProofLib.SymExec.Stepper
public import ProofLib.SymExec.InvFrame
public import ProofLib.Pure.SimdLanes
public import ProofLib.BV.SimdEval
public meta import Lean
public meta import ProofLib.Sep.Tactics
public meta import ProofLib.SymExec.Stepper
public meta import ProofLib.SymExec.InvFrame
public meta import ProofLib.BV.SimdEval

/-!
# Chunked Straight-Line Symbolic Execution & AdvSIMD Lane Bridges (`ProofLib.SymExec.BlockChunk`)

- **Layer / Role**: Untrusted proof automation & algebraic SIMD bridge lemmas (`ProofLib:Proof`,
  zero `Iris` or `Model` imports).
- **Purpose**:
  1. **Chunked Straight-Line Execution (`Reaches.cut_at`, `Reaches.chunk_step_regs`,
     `sym_chunk_steps`, `sym_cuts`, `sym_block_chunks`)**:
     Splits long straight-line or unrolled SIMD `Reaches` goals at intermediate code-atom offsets
     `base + off_k` via isolated `have`-cut subgoals with flat `MachineRegs.mk` normalization and
     adaptive `let`-latching of compound SIMD / scalar register expressions. Each chunk's proof
     term is typechecked independently by the Lean kernel without accumulating deep nested `Reaches`
     application spines or exponential butterfly expression trees across multi-thousand-instruction
     unrolled kernels.
  2. **Evaluator-to-`Carbon.Pure` (`SimdLanes`) Bridge Theorems**:
     Connects `evalSimdPermuteVal` (`UZP1`, `TRN1`, `ZIP1`, `UZP2`, `TRN2`, `ZIP2` across `16B`,
     `8H`, `4S`, `2D` and 64-bit `D`-register forms), `evalSimdTblVal` (`TBL` and `TBX` over 1–4
     table registers), and `evalSimdThreeSameExt` / `evalSimdThreeSamePure?` (`SQDMULH` and
     `SQRDMULH` across `8H`/`4H`/`4S`/`2S`) directly to `Carbon.Pure` lane combinators (`lane8`,
     `lane16`, `lane32`, `lane64`, `sLane16`, `sLane32`, `simdZip1_*`, `simdZip2_*`, `simdUzp1_*`,
     `simdUzp2_*`, `simdTrn1_*`, `simdTrn2_*`, `simdTbl1..4`, `simdTbx1..4`, `sqdmulh16`,
     `sqrdmulh16`, `simdSqdmulh16`, `simdSqrdmulh16`).
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64 Arm64.Obj Arm64.Process

/-! ## 1. Composable `Reaches` Cut & Chunk-Step Combinators -/

/-- Split a `Reaches` goal at an intermediate `(midPc, Q)` state so the segment proof `hchunk`
    is kernel-typechecked independently of the continuation `hcont` and final `post`. -/
theorem Reaches.cut_at {onExit : ProcessOutcome → Prop} {pc midPc : BitVec 64}
    {P Q : SepProp} {post : BitVec 64 → SepProp}
    (hchunk : Reaches onExit pc P (fun pc' => ⌜pc' = midPc⌝ ∗ Q))
    (hcont : Reaches onExit midPc Q post) :
    Reaches onExit pc P post :=
  Reaches.bind_at hchunk hcont

/-- Offset-indexed `Reaches` cut splitting `base + off0` at intermediate byte offset `base + offMid`. -/
theorem Reaches.cut_at_off {onExit : ProcessOutcome → Prop}
    (base : BitVec 64) (off0 offMid : Nat)
    {P Q : SepProp} {post : BitVec 64 → SepProp}
    (hchunk : Reaches onExit (base + BitVec.ofNat 64 off0) P
      (fun pc' => ⌜pc' = base + BitVec.ofNat 64 offMid⌝ ∗ Q))
    (hcont : Reaches onExit (base + BitVec.ofNat 64 offMid) Q post) :
    Reaches onExit (base + BitVec.ofNat 64 off0) P post :=
  Reaches.bind_at hchunk hcont

/-- Close the right-hand boundary of an isolated `Reaches` chunk at `(pc, P)`. -/
theorem Reaches.chunk_done (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (P : SepProp) :
    Reaches onExit pc P (fun pc' => ⌜pc' = pc⌝ ∗ P) :=
  Reaches.refl onExit pc P

/-- Close an isolated `Reaches` chunk boundary along propositional equalities `pc = midPc` and `P = Q`. -/
theorem Reaches.chunk_done_eq {onExit : ProcessOutcome → Prop} {pc midPc : BitVec 64}
    {P Q : SepProp} (hpc : pc = midPc) (hPQ : P = Q) :
    Reaches onExit pc P (fun pc' => ⌜pc' = midPc⌝ ∗ Q) :=
  hpc ▸ hPQ ▸ Reaches.refl onExit pc P

/-- Split a `Reaches` goal over `ctx ∗ regsOwn rb0 ∗ R0` at intermediate PC `midPc`, generalizing
    the resulting register bank `rb1` via a fresh variable `rb` + equality `rb = rb1` for the
    continuation `hcont`. -/
theorem Reaches.chunk_step_regs {onExit : ProcessOutcome → Prop} {pc midPc : BitVec 64}
    {ctx R0 R1 : SepProp} {rb0 rb1 : MachineRegs} {post : BitVec 64 → SepProp}
    (hchunk : Reaches onExit pc (ctx ∗ regsOwn rb0 ∗ R0)
      (fun pc' => ⌜pc' = midPc⌝ ∗ (ctx ∗ regsOwn rb1 ∗ R1)))
    (hcont : ∀ rb : MachineRegs, rb = rb1 →
      Reaches onExit midPc (ctx ∗ regsOwn rb ∗ R1) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb0 ∗ R0) post :=
  Reaches.bind_at hchunk (hcont rb1 rfl)

/-- `let`-bound variant of `Reaches.chunk_step_regs` latching `let rb := rb1` across the cut. -/
theorem Reaches.chunk_step_regs_let {onExit : ProcessOutcome → Prop} {pc midPc : BitVec 64}
    {ctx R0 R1 : SepProp} {rb0 rb1 : MachineRegs} {post : BitVec 64 → SepProp}
    (hchunk : Reaches onExit pc (ctx ∗ regsOwn rb0 ∗ R0)
      (fun pc' => ⌜pc' = midPc⌝ ∗ (ctx ∗ regsOwn rb1 ∗ R1)))
    (hcont : let rb := rb1; Reaches onExit midPc (ctx ∗ regsOwn rb ∗ R1) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb0 ∗ R0) post :=
  Reaches.bind_at hchunk hcont

/-- Frame an untouched spatial resource `F` around a chunk cut `(ctx ∗ regsOwn rb0 ∗ R0) → (ctx ∗ regsOwn rb1 ∗ R1)`
    so `F` does not appear inside `hchunk`'s proof term. -/
theorem Reaches.chunk_step_regs_frame {onExit : ProcessOutcome → Prop} {pc midPc : BitVec 64}
    {ctx R0 R1 F : SepProp} {rb0 rb1 : MachineRegs} {post : BitVec 64 → SepProp}
    (hchunk : Reaches onExit pc (ctx ∗ regsOwn rb0 ∗ R0)
      (fun pc' => ⌜pc' = midPc⌝ ∗ (ctx ∗ regsOwn rb1 ∗ R1)))
    (hcont : Reaches onExit midPc ((ctx ∗ regsOwn rb1 ∗ R1) ∗ F) post) :
    Reaches onExit pc ((ctx ∗ regsOwn rb0 ∗ R0) ∗ F) post := by
  have hfr : Reaches onExit pc ((ctx ∗ regsOwn rb0 ∗ R0) ∗ F)
      (fun pc' => ⌜pc' = midPc⌝ ∗ ((ctx ∗ regsOwn rb1 ∗ R1) ∗ F)) := by
    have h0 := Reaches.frame F hchunk
    have hpost : (fun pc' : BitVec 64 => (⌜pc' = midPc⌝ ∗ (ctx ∗ regsOwn rb1 ∗ R1)) ∗ F) =
        (fun pc' : BitVec 64 => ⌜pc' = midPc⌝ ∗ ((ctx ∗ regsOwn rb1 ∗ R1) ∗ F)) := by
      funext pc'
      exact sepConj_assoc _ _ _
    exact hpost ▸ h0
  exact Reaches.bind_at hfr hcont

/-- Execute a pure register-only chunk `ctx ∗ regsOwn rb0 → ctx ∗ regsOwn rb1` while keeping an
    arbitrary spatial heap `R` framed out of the chunk proof term. -/
theorem Reaches.cut_pure_regs {onExit : ProcessOutcome → Prop} {pc midPc : BitVec 64}
    {ctx R : SepProp} {rb0 rb1 : MachineRegs} {post : BitVec 64 → SepProp}
    (hchunk : Reaches onExit pc (ctx ∗ regsOwn rb0)
      (fun pc' => ⌜pc' = midPc⌝ ∗ (ctx ∗ regsOwn rb1)))
    (hcont : Reaches onExit midPc (ctx ∗ regsOwn rb1 ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb0 ∗ R) post := by
  rw [← sepConj_assoc ctx (regsOwn rb0) R]
  have hcont' : Reaches onExit midPc ((ctx ∗ regsOwn rb1) ∗ R) post := by
    rwa [sepConj_assoc ctx (regsOwn rb1) R]
  have hfr : Reaches onExit pc ((ctx ∗ regsOwn rb0) ∗ R)
      (fun pc' => ⌜pc' = midPc⌝ ∗ ((ctx ∗ regsOwn rb1) ∗ R)) := by
    have h0 := Reaches.frame R hchunk
    have hpost : (fun pc' : BitVec 64 => (⌜pc' = midPc⌝ ∗ (ctx ∗ regsOwn rb1)) ∗ R) =
        (fun pc' : BitVec 64 => ⌜pc' = midPc⌝ ∗ ((ctx ∗ regsOwn rb1) ∗ R)) := by
      funext pc'
      exact sepConj_assoc _ _ _
    exact hpost ▸ h0
  exact Reaches.bind_at hfr hcont'

/-! ## 2. AdvSIMD Evaluator-to-`Carbon.Pure` (`SimdLanes`) Bridge Theorems -/

/-! ### 2.1 Internal Bit-Mask, Shift-OR, and `List.range` Fold Helpers -/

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

@[local simp] private theorem range8_eq : List.range 8 = [0, 1, 2, 3, 4, 5, 6, 7] := rfl
@[local simp] private theorem range4_eq : List.range 4 = [0, 1, 2, 3] := rfl
@[local simp] private theorem range2_eq : List.range 2 = [0, 1] := rfl
@[local simp] private theorem range1_eq : List.range 1 = [0] := rfl

@[local simp] private theorem lane8_or (a b : BitVec 128) (i : Nat) :
    Pure.lane8 (a ||| b) i = Pure.lane8 a i ||| Pure.lane8 b i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_or,
    Pure.getLsbD_lane8 a i k hk, Pure.getLsbD_lane8 b i k hk]

@[local simp] private theorem lane16_or (a b : BitVec 128) (i : Nat) :
    Pure.lane16 (a ||| b) i = Pure.lane16 a i ||| Pure.lane16 b i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_or,
    Pure.getLsbD_lane16 a i k hk, Pure.getLsbD_lane16 b i k hk]

@[local simp] private theorem lane32_or (a b : BitVec 128) (i : Nat) :
    Pure.lane32 (a ||| b) i = Pure.lane32 a i ||| Pure.lane32 b i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_or,
    Pure.getLsbD_lane32 a i k hk, Pure.getLsbD_lane32 b i k hk]

@[local simp] private theorem lane64_or (a b : BitVec 128) (i : Nat) :
    Pure.lane64 (a ||| b) i = Pure.lane64 a i ||| Pure.lane64 b i := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane64 _ i k hk, BitVec.getLsbD_or, BitVec.getLsbD_or,
    Pure.getLsbD_lane64 a i k hk, Pure.getLsbD_lane64 b i k hk]

@[local simp] private theorem lane8_getSimdLane (v : BitVec 128) (src i : Nat) :
    Pure.lane8 (getSimdLane v 8 src) i = if i = 0 then Pure.lane8 v src else 0#8 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane8 _ i k hk]
  change (((v >>> (src * 8)) &&& 0xff#128)).getLsbD (i * 8 + k) = _
  rw [BitVec.getLsbD_and, mask8_getLsbD]
  by_cases hi0 : i = 0
  · subst hi0
    simp only [↓reduceIte]
    rw [Pure.getLsbD_lane8 v src k hk]
    simp [hk, BitVec.getLsbD_ushiftRight]
  · simp only [hi0, ↓reduceIte]
    have hge : ¬ (i * 8 + k < 8) := by omega
    simp [hge]

@[local simp] private theorem lane8_getSimdLane_shl (v : BitVec 128) (src sh i : Nat)
    (hsh : sh % 8 = 0) :
    Pure.lane8 (getSimdLane v 8 src <<< sh) i =
      if i < 16 ∧ i * 8 = sh then Pure.lane8 v src else 0#8 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_shiftLeft]
  change ((decide (i * 8 + k < 128) && !decide (i * 8 + k < sh)) &&
    (((v >>> (src * 8)) &&& 0xff#128)).getLsbD (i * 8 + k - sh)) = _
  rw [BitVec.getLsbD_and, mask8_getLsbD]
  by_cases hcond : i < 16 ∧ i * 8 = sh
  · rcases hcond with ⟨hi16, heq⟩
    subst heq
    have hik : i * 8 + k < 128 := by omega
    have hlt : ¬ (i * 8 + k < i * 8) := by omega
    have hsub : i * 8 + k - i * 8 = k := by omega
    simp only [hi16, and_self, ↓reduceIte, hik, hlt, hsub, hk,
      decide_true, decide_false, Bool.not_false, Bool.true_and, Bool.and_true]
    rw [Pure.getLsbD_lane8 v src k hk, BitVec.getLsbD_ushiftRight]
  · simp only [hcond, ↓reduceIte]
    by_cases hi16 : i < 16
    · have hne : i * 8 ≠ sh := fun h => hcond ⟨hi16, h⟩
      by_cases hlt : i * 8 < sh
      · have h1 : i * 8 + k < sh := by omega
        simp [h1]
      · have h1 : ¬ (i * 8 + k - sh < 8) := by omega
        simp [h1]
    · have hik : ¬ (i * 8 + k < 128) := by omega
      simp [hik]

@[local simp] private theorem lane16_getSimdLane (v : BitVec 128) (src i : Nat) :
    Pure.lane16 (getSimdLane v 16 src) i = if i = 0 then Pure.lane16 v src else 0#16 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane16 _ i k hk]
  change (((v >>> (src * 16)) &&& 0xffff#128)).getLsbD (i * 16 + k) = _
  rw [BitVec.getLsbD_and, mask16_getLsbD]
  by_cases hi0 : i = 0
  · subst hi0
    simp only [↓reduceIte]
    rw [Pure.getLsbD_lane16 v src k hk]
    simp [hk, BitVec.getLsbD_ushiftRight]
  · simp only [hi0, ↓reduceIte]
    have hge : ¬ (i * 16 + k < 16) := by omega
    simp [hge]

@[local simp] private theorem lane16_getSimdLane_shl (v : BitVec 128) (src sh i : Nat)
    (hsh : sh % 16 = 0) :
    Pure.lane16 (getSimdLane v 16 src <<< sh) i =
      if i < 8 ∧ i * 16 = sh then Pure.lane16 v src else 0#16 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_shiftLeft]
  change ((decide (i * 16 + k < 128) && !decide (i * 16 + k < sh)) &&
    (((v >>> (src * 16)) &&& 0xffff#128)).getLsbD (i * 16 + k - sh)) = _
  rw [BitVec.getLsbD_and, mask16_getLsbD]
  by_cases hcond : i < 8 ∧ i * 16 = sh
  · rcases hcond with ⟨hi8, heq⟩
    subst heq
    have hik : i * 16 + k < 128 := by omega
    have hlt : ¬ (i * 16 + k < i * 16) := by omega
    have hsub : i * 16 + k - i * 16 = k := by omega
    simp only [hi8, and_self, ↓reduceIte, hik, hlt, hsub, hk,
      decide_true, decide_false, Bool.not_false, Bool.true_and, Bool.and_true]
    rw [Pure.getLsbD_lane16 v src k hk, BitVec.getLsbD_ushiftRight]
  · simp only [hcond, ↓reduceIte]
    by_cases hi8 : i < 8
    · have hne : i * 16 ≠ sh := fun h => hcond ⟨hi8, h⟩
      by_cases hlt : i * 16 < sh
      · have h1 : i * 16 + k < sh := by omega
        simp [h1]
      · have h1 : ¬ (i * 16 + k - sh < 16) := by omega
        simp [h1]
    · have hik : ¬ (i * 16 + k < 128) := by omega
      simp [hik]

@[local simp] private theorem lane32_getSimdLane (v : BitVec 128) (src i : Nat) :
    Pure.lane32 (getSimdLane v 32 src) i = if i = 0 then Pure.lane32 v src else 0#32 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane32 _ i k hk]
  change (((v >>> (src * 32)) &&& 0xffffffff#128)).getLsbD (i * 32 + k) = _
  rw [BitVec.getLsbD_and, mask32_getLsbD]
  by_cases hi0 : i = 0
  · subst hi0
    simp only [↓reduceIte]
    rw [Pure.getLsbD_lane32 v src k hk]
    simp [hk, BitVec.getLsbD_ushiftRight]
  · simp only [hi0, ↓reduceIte]
    have hge : ¬ (i * 32 + k < 32) := by omega
    simp [hge]

@[local simp] private theorem lane32_getSimdLane_shl (v : BitVec 128) (src sh i : Nat)
    (hsh : sh % 32 = 0) :
    Pure.lane32 (getSimdLane v 32 src <<< sh) i =
      if i < 4 ∧ i * 32 = sh then Pure.lane32 v src else 0#32 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane32 _ i k hk, BitVec.getLsbD_shiftLeft]
  change ((decide (i * 32 + k < 128) && !decide (i * 32 + k < sh)) &&
    (((v >>> (src * 32)) &&& 0xffffffff#128)).getLsbD (i * 32 + k - sh)) = _
  rw [BitVec.getLsbD_and, mask32_getLsbD]
  by_cases hcond : i < 4 ∧ i * 32 = sh
  · rcases hcond with ⟨hi4, heq⟩
    subst heq
    have hik : i * 32 + k < 128 := by omega
    have hlt : ¬ (i * 32 + k < i * 32) := by omega
    have hsub : i * 32 + k - i * 32 = k := by omega
    simp only [hi4, and_self, ↓reduceIte, hik, hlt, hsub, hk,
      decide_true, decide_false, Bool.not_false, Bool.true_and, Bool.and_true]
    rw [Pure.getLsbD_lane32 v src k hk, BitVec.getLsbD_ushiftRight]
  · simp only [hcond, ↓reduceIte]
    by_cases hi4 : i < 4
    · have hne : i * 32 ≠ sh := fun h => hcond ⟨hi4, h⟩
      by_cases hlt : i * 32 < sh
      · have h1 : i * 32 + k < sh := by omega
        simp [h1]
      · have h1 : ¬ (i * 32 + k - sh < 32) := by omega
        simp [h1]
    · have hik : ¬ (i * 32 + k < 128) := by omega
      simp [hik]

@[local simp] private theorem lane64_getSimdLane (v : BitVec 128) (src i : Nat) :
    Pure.lane64 (getSimdLane v 64 src) i = if i = 0 then Pure.lane64 v src else 0#64 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane64 _ i k hk]
  change (((v >>> (src * 64)) &&& 0xffffffffffffffff#128)).getLsbD (i * 64 + k) = _
  rw [BitVec.getLsbD_and, mask64_getLsbD]
  by_cases hi0 : i = 0
  · subst hi0
    simp only [↓reduceIte]
    rw [Pure.getLsbD_lane64 v src k hk]
    simp [hk, BitVec.getLsbD_ushiftRight]
  · simp only [hi0, ↓reduceIte]
    have hge : ¬ (i * 64 + k < 64) := by omega
    simp [hge]

@[local simp] private theorem lane64_getSimdLane_shl (v : BitVec 128) (src sh i : Nat)
    (hsh : sh % 64 = 0) :
    Pure.lane64 (getSimdLane v 64 src <<< sh) i =
      if i < 2 ∧ i * 64 = sh then Pure.lane64 v src else 0#64 := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [Pure.getLsbD_lane64 _ i k hk, BitVec.getLsbD_shiftLeft]
  change ((decide (i * 64 + k < 128) && !decide (i * 64 + k < sh)) &&
    (((v >>> (src * 64)) &&& 0xffffffffffffffff#128)).getLsbD (i * 64 + k - sh)) = _
  rw [BitVec.getLsbD_and, mask64_getLsbD]
  by_cases hcond : i < 2 ∧ i * 64 = sh
  · rcases hcond with ⟨hi2, heq⟩
    subst heq
    have hik : i * 64 + k < 128 := by omega
    have hlt : ¬ (i * 64 + k < i * 64) := by omega
    have hsub : i * 64 + k - i * 64 = k := by omega
    simp only [hi2, and_self, ↓reduceIte, hik, hlt, hsub, hk,
      decide_true, decide_false, Bool.not_false, Bool.true_and, Bool.and_true]
    rw [Pure.getLsbD_lane64 v src k hk, BitVec.getLsbD_ushiftRight]
  · simp only [hcond, ↓reduceIte]
    by_cases hi2 : i < 2
    · have hne : i * 64 ≠ sh := fun h => hcond ⟨hi2, h⟩
      by_cases hlt : i * 64 < sh
      · have h1 : i * 64 + k < sh := by omega
        simp [h1]
      · have h1 : ¬ (i * 64 + k - sh < 64) := by omega
        simp [h1]
    · have hik : ¬ (i * 64 + k < 128) := by omega
      simp [hik]

private theorem lane8_foldl_range_masked (n : Nat) (g : Nat → BitVec 128)
    (hg : ∀ j < n, g j &&& 0xff#128 = g j) {i : Nat} (hi : i < 16) :
    Pure.lane8 ((List.range n).foldl (fun acc j => acc ||| (g j <<< (j * 8))) 0#128) i =
      if i < n then (g i).setWidth 8 else 0#8 := by
  induction n with
  | zero => simp
  | succ m ih =>
    rw [List.range_succ, List.foldl_append, List.foldl_cons, List.foldl_nil]
    have hgm : g m &&& 0xff#128 = g m := hg m (by omega)
    rw [← hgm, lane8_orr_and_shift _ (g m) m hi, ih (fun j hj => hg j (by omega))]
    by_cases him : i = m
    · subst him
      simp
    · by_cases hlt : i < m
      · have hlt' : i < m + 1 := by omega
        simp [him, hlt, hlt']
      · have hlt' : ¬ (i < m + 1) := by omega
        simp [him, hlt, hlt']

/-! ### 2.2 Vector Permute (`evalSimdPermuteVal` ↔ `Carbon.Pure.simd{Uzp,Trn,Zip}*`) -/

local macro "prove_permute_16b" : tactic =>
  `(tactic| (
    apply Pure.eq_of_lane8_eq
    intro i hi
    unfold evalSimdPermuteVal
    rcases i with _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | i
    all_goals first | omega | simp (config := { decide := true })))

local macro "prove_permute_8h" : tactic =>
  `(tactic| (
    apply Pure.eq_of_lane16_eq
    intro i hi
    unfold evalSimdPermuteVal
    rcases i with _ | _ | _ | _ | _ | _ | _ | _ | i
    all_goals first | omega | simp (config := { decide := true })))

local macro "prove_permute_4s" : tactic =>
  `(tactic| (
    apply Pure.eq_of_lane32_eq
    intro i hi
    unfold evalSimdPermuteVal
    rcases i with _ | _ | _ | _ | i
    all_goals first | omega | simp (config := { decide := true })))

local macro "prove_permute_2d" : tactic =>
  `(tactic| (
    apply Pure.eq_of_lane64_eq
    intro i hi
    unfold evalSimdPermuteVal
    rcases i with _ | _ | i
    all_goals first | omega | simp (config := { decide := true })))

-- 16B (`size = 0#2`, `Q = true`)
@[simp] theorem evalSimdPermuteVal_uzp1_16b (vn vm : BitVec 128) :
    evalSimdPermuteVal true 0#2 1#3 vn vm = Pure.simdUzp1_8 vn vm := by prove_permute_16b

@[simp] theorem evalSimdPermuteVal_trn1_16b (vn vm : BitVec 128) :
    evalSimdPermuteVal true 0#2 2#3 vn vm = Pure.simdTrn1_8 vn vm := by prove_permute_16b

@[simp] theorem evalSimdPermuteVal_zip1_16b (vn vm : BitVec 128) :
    evalSimdPermuteVal true 0#2 3#3 vn vm = Pure.simdZip1_8 vn vm := by prove_permute_16b

@[simp] theorem evalSimdPermuteVal_uzp2_16b (vn vm : BitVec 128) :
    evalSimdPermuteVal true 0#2 5#3 vn vm = Pure.simdUzp2_8 vn vm := by prove_permute_16b

@[simp] theorem evalSimdPermuteVal_trn2_16b (vn vm : BitVec 128) :
    evalSimdPermuteVal true 0#2 6#3 vn vm = Pure.simdTrn2_8 vn vm := by prove_permute_16b

@[simp] theorem evalSimdPermuteVal_zip2_16b (vn vm : BitVec 128) :
    evalSimdPermuteVal true 0#2 7#3 vn vm = Pure.simdZip2_8 vn vm := by prove_permute_16b

-- 8H (`size = 1#2`, `Q = true`)
@[simp] theorem evalSimdPermuteVal_uzp1_8h (vn vm : BitVec 128) :
    evalSimdPermuteVal true 1#2 1#3 vn vm = Pure.simdUzp1_16 vn vm := by prove_permute_8h

@[simp] theorem evalSimdPermuteVal_trn1_8h (vn vm : BitVec 128) :
    evalSimdPermuteVal true 1#2 2#3 vn vm = Pure.simdTrn1_16 vn vm := by prove_permute_8h

@[simp] theorem evalSimdPermuteVal_zip1_8h (vn vm : BitVec 128) :
    evalSimdPermuteVal true 1#2 3#3 vn vm = Pure.simdZip1_16 vn vm := by prove_permute_8h

@[simp] theorem evalSimdPermuteVal_uzp2_8h (vn vm : BitVec 128) :
    evalSimdPermuteVal true 1#2 5#3 vn vm = Pure.simdUzp2_16 vn vm := by prove_permute_8h

@[simp] theorem evalSimdPermuteVal_trn2_8h (vn vm : BitVec 128) :
    evalSimdPermuteVal true 1#2 6#3 vn vm = Pure.simdTrn2_16 vn vm := by prove_permute_8h

@[simp] theorem evalSimdPermuteVal_zip2_8h (vn vm : BitVec 128) :
    evalSimdPermuteVal true 1#2 7#3 vn vm = Pure.simdZip2_16 vn vm := by prove_permute_8h

-- 4S (`size = 2#2`, `Q = true`)
@[simp] theorem evalSimdPermuteVal_uzp1_4s (vn vm : BitVec 128) :
    evalSimdPermuteVal true 2#2 1#3 vn vm = Pure.simdUzp1_32 vn vm := by prove_permute_4s

@[simp] theorem evalSimdPermuteVal_trn1_4s (vn vm : BitVec 128) :
    evalSimdPermuteVal true 2#2 2#3 vn vm = Pure.simdTrn1_32 vn vm := by prove_permute_4s

@[simp] theorem evalSimdPermuteVal_zip1_4s (vn vm : BitVec 128) :
    evalSimdPermuteVal true 2#2 3#3 vn vm = Pure.simdZip1_32 vn vm := by prove_permute_4s

@[simp] theorem evalSimdPermuteVal_uzp2_4s (vn vm : BitVec 128) :
    evalSimdPermuteVal true 2#2 5#3 vn vm = Pure.simdUzp2_32 vn vm := by prove_permute_4s

@[simp] theorem evalSimdPermuteVal_trn2_4s (vn vm : BitVec 128) :
    evalSimdPermuteVal true 2#2 6#3 vn vm = Pure.simdTrn2_32 vn vm := by prove_permute_4s

@[simp] theorem evalSimdPermuteVal_zip2_4s (vn vm : BitVec 128) :
    evalSimdPermuteVal true 2#2 7#3 vn vm = Pure.simdZip2_32 vn vm := by prove_permute_4s

-- 2D (`size = 3#2`, `Q = true`)
@[simp] theorem evalSimdPermuteVal_uzp1_2d (vn vm : BitVec 128) :
    evalSimdPermuteVal true 3#2 1#3 vn vm = Pure.simdUzp1_64 vn vm := by prove_permute_2d

@[simp] theorem evalSimdPermuteVal_trn1_2d (vn vm : BitVec 128) :
    evalSimdPermuteVal true 3#2 2#3 vn vm = Pure.simdTrn1_64 vn vm := by prove_permute_2d

@[simp] theorem evalSimdPermuteVal_zip1_2d (vn vm : BitVec 128) :
    evalSimdPermuteVal true 3#2 3#3 vn vm = Pure.simdZip1_64 vn vm := by prove_permute_2d

@[simp] theorem evalSimdPermuteVal_uzp2_2d (vn vm : BitVec 128) :
    evalSimdPermuteVal true 3#2 5#3 vn vm = Pure.simdUzp2_64 vn vm := by prove_permute_2d

@[simp] theorem evalSimdPermuteVal_trn2_2d (vn vm : BitVec 128) :
    evalSimdPermuteVal true 3#2 6#3 vn vm = Pure.simdTrn2_64 vn vm := by prove_permute_2d

@[simp] theorem evalSimdPermuteVal_zip2_2d (vn vm : BitVec 128) :
    evalSimdPermuteVal true 3#2 7#3 vn vm = Pure.simdZip2_64 vn vm := by prove_permute_2d

-- 64-bit `D`-register (`Q = false`: `ZIP1` / `TRN1` / `TRN2` low-half bridges)
@[simp] theorem evalSimdPermuteVal_zip1_8b (vn vm : BitVec 128) :
    evalSimdPermuteVal false 0#2 3#3 vn vm =
      (Pure.lane64 (Pure.simdZip1_8 vn vm) 0).zeroExtend 128 := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  have h : Pure.lane8 ((Pure.lane64 (Pure.simdZip1_8 vn vm) 0).zeroExtend 128) i =
      if i < 8 then Pure.lane8 (Pure.simdZip1_8 vn vm) i else 0#8 := by
    apply BitVec.eq_of_getLsbD_eq
    intro k hk
    rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_setWidth]
    have hik : i * 8 + k < 128 := by omega
    simp only [hik, decide_true, Bool.true_and]
    by_cases hi8 : i < 8
    · have hik64 : i * 8 + k < 64 := by omega
      simp only [hi8, ↓reduceIte]
      rw [Pure.getLsbD_lane64 _ 0 (i * 8 + k) hik64, Pure.getLsbD_lane8 _ i k hk]
      simp
    · have hik64 : 64 ≤ i * 8 + k := by omega
      simp only [hi8, ↓reduceIte]
      rw [BitVec.getLsbD_of_ge _ _ hik64]
      simp
  rw [h]
  unfold evalSimdPermuteVal
  rcases i with _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | _ | i
  all_goals first | omega | simp (config := { decide := true })

@[simp] theorem evalSimdPermuteVal_zip1_4h (vn vm : BitVec 128) :
    evalSimdPermuteVal false 1#2 3#3 vn vm =
      (Pure.lane64 (Pure.simdZip1_16 vn vm) 0).zeroExtend 128 := by
  apply Pure.eq_of_lane16_eq
  intro i hi
  have h : Pure.lane16 ((Pure.lane64 (Pure.simdZip1_16 vn vm) 0).zeroExtend 128) i =
      if i < 4 then Pure.lane16 (Pure.simdZip1_16 vn vm) i else 0#16 := by
    apply BitVec.eq_of_getLsbD_eq
    intro k hk
    rw [Pure.getLsbD_lane16 _ i k hk, BitVec.getLsbD_setWidth]
    have hik : i * 16 + k < 128 := by omega
    simp only [hik, decide_true, Bool.true_and]
    by_cases hi4 : i < 4
    · have hik64 : i * 16 + k < 64 := by omega
      simp only [hi4, ↓reduceIte]
      rw [Pure.getLsbD_lane64 _ 0 (i * 16 + k) hik64, Pure.getLsbD_lane16 _ i k hk]
      simp
    · have hik64 : 64 ≤ i * 16 + k := by omega
      simp only [hi4, ↓reduceIte]
      rw [BitVec.getLsbD_of_ge _ _ hik64]
      simp
  rw [h]
  unfold evalSimdPermuteVal
  rcases i with _ | _ | _ | _ | _ | _ | _ | _ | i
  all_goals first | omega | simp (config := { decide := true })

/-! ### 2.3 Byte Table Lookup (`evalSimdTblVal` ↔ `Carbon.Pure.simdTbl{1..4}` / `simdTbx{1..4}`) -/

private theorem toNat_shr_and_ff_eq_lane8 (v : BitVec 128) (i : Nat) :
    (((v >>> (i * 8)) &&& 0xff#128)).toNat = (Pure.lane8 v i).toNat := by
  have heq : (v >>> (i * 8)) &&& 0xff#128 = (Pure.lane8 v i).zeroExtend 128 := by
    apply BitVec.eq_of_getLsbD_eq
    intro k hk
    rw [BitVec.getLsbD_and, mask8_getLsbD, BitVec.getLsbD_setWidth]
    simp only [hk, decide_true, Bool.true_and]
    by_cases hk8 : k < 8
    · simp only [hk8, decide_true, Bool.and_true]
      rw [Pure.getLsbD_lane8 v i k hk8, BitVec.getLsbD_ushiftRight]
    · simp only [hk8, decide_false, Bool.and_false]
      rw [BitVec.getLsbD_of_ge _ k (by omega)]
  rw [heq, BitVec.toNat_setWidth, Nat.mod_eq_of_lt (by have := (Pure.lane8 v i).isLt; omega)]

private theorem setWidth8_shr_and_ff (v : BitVec 128) (m : Nat) :
    (((v >>> (m * 8)) &&& 0xff#128)).setWidth 8 = Pure.lane8 v m := by
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, mask8_getLsbD, Pure.getLsbD_lane8 v m k hk]
  simp [hk]

/-- General byte-lane extraction for `evalSimdTblVal` across 1–4 table registers (`len : BitVec 2`),
    both `16B` (`q = true`) and `8B` (`q = false`), and both `TBL` (`isTbx = false`) and `TBX`
    (`isTbx = true`). -/
theorem lane8_evalSimdTblVal (q : Bool) (len : BitVec 2) (isTbx : Bool)
    (t0 t1 t2 t3 idxV vd : BitVec 128) {i : Nat} (hi : i < 16) :
    Pure.lane8 (evalSimdTblVal q len isTbx t0 t1 t2 t3 idxV vd) i =
      if i < (if q then 16 else 8) then
        let k := (Pure.lane8 idxV i).toNat
        if k < 16 * (len.toNat + 1) then
          Pure.lane8 (match k / 16 with | 0 => t0 | 1 => t1 | 2 => t2 | _ => t3) (k % 16)
        else if isTbx then
          Pure.lane8 vd i
        else
          0#8
      else
        0#8 := by
  dsimp only [evalSimdTblVal]
  rw [lane8_foldl_range_masked (if q then 16 else 8) _ ?_ hi]
  · by_cases hlt : i < (if q then 16 else 8)
    · simp only [hlt, ↓reduceIte, toNat_shr_and_ff_eq_lane8]
      split
      · exact setWidth8_shr_and_ff _ _
      · split
        · exact setWidth8_shr_and_ff _ _
        · rfl
    · simp [hlt]
  · intro j _
    split
    · exact BitVec.and_assoc _ _ _ |>.trans (by simp)
    · split
      · exact BitVec.and_assoc _ _ _ |>.trans (by simp)
      · rfl

@[simp] theorem evalSimdTblVal_tbl1 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 0#2 false t0 t1 t2 t3 idxV vd = Pure.simdTbl1 t0 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 0#2 false t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbl1 t0 idxV hi]
  simp only [hi, ↓reduceIte, BitVec.toNat_ofNat, Nat.zero_mod, Nat.zero_add, Nat.mul_one]
  split
  · next hk =>
    have hdiv : (Pure.lane8 idxV i).toNat / 16 = 0 := by omega
    have hmod : (Pure.lane8 idxV i).toNat % 16 = (Pure.lane8 idxV i).toNat := by omega
    simp [hdiv, hmod]
  · rfl

@[simp] theorem evalSimdTblVal_tbl2 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 1#2 false t0 t1 t2 t3 idxV vd = Pure.simdTbl2 t0 t1 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 1#2 false t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbl2 t0 t1 idxV hi]
  simp only [hi, ↓reduceIte]
  have hlen : (1#2 : BitVec 2).toNat = 1 := rfl
  rw [hlen]
  generalize (Pure.lane8 idxV i).toNat = k
  by_cases h16 : k < 16
  · have h32 : k < 16 * (1 + 1) := by omega
    have hd : k / 16 = 0 := by omega
    have hm : k % 16 = k := by omega
    simp [h16, h32, hd, hm]
  · by_cases h32 : k < 32
    · have hd : k / 16 = 1 := by omega
      have hm : k % 16 = k - 16 := by omega
      simp [h16, h32, hd, hm]
    · simp [h16, h32]

@[simp] theorem evalSimdTblVal_tbl3 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 2#2 false t0 t1 t2 t3 idxV vd = Pure.simdTbl3 t0 t1 t2 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 2#2 false t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbl3 t0 t1 t2 idxV hi]
  simp only [hi, ↓reduceIte]
  have hlen : (2#2 : BitVec 2).toNat = 2 := rfl
  rw [hlen]
  generalize (Pure.lane8 idxV i).toNat = k
  by_cases h16 : k < 16
  · have hb : k < 16 * (2 + 1) := by omega
    have hd : k / 16 = 0 := by omega
    have hm : k % 16 = k := by omega
    simp [h16, hb, hd, hm]
  · by_cases h32 : k < 32
    · have hb : k < 16 * (2 + 1) := by omega
      have hd : k / 16 = 1 := by omega
      have hm : k % 16 = k - 16 := by omega
      simp [h16, h32, hb, hd, hm]
    · by_cases h48 : k < 48
      · have hd : k / 16 = 2 := by omega
        have hm : k % 16 = k - 32 := by omega
        simp [h16, h32, h48, hd, hm]
      · simp [h16, h32, h48]

@[simp] theorem evalSimdTblVal_tbl4 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 3#2 false t0 t1 t2 t3 idxV vd = Pure.simdTbl4 t0 t1 t2 t3 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 3#2 false t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbl4 t0 t1 t2 t3 idxV hi]
  simp only [hi, ↓reduceIte]
  have hlen : (3#2 : BitVec 2).toNat = 3 := rfl
  rw [hlen]
  generalize (Pure.lane8 idxV i).toNat = k
  by_cases h16 : k < 16
  · have hb : k < 16 * (3 + 1) := by omega
    have hd : k / 16 = 0 := by omega
    have hm : k % 16 = k := by omega
    simp [h16, hb, hd, hm]
  · by_cases h32 : k < 32
    · have hb : k < 16 * (3 + 1) := by omega
      have hd : k / 16 = 1 := by omega
      have hm : k % 16 = k - 16 := by omega
      simp [h16, h32, hb, hd, hm]
    · by_cases h48 : k < 48
      · have hb : k < 16 * (3 + 1) := by omega
        have hd : k / 16 = 2 := by omega
        have hm : k % 16 = k - 32 := by omega
        simp [h16, h32, h48, hb, hd, hm]
      · by_cases h64 : k < 64
        · have hd : k / 16 = 3 := by omega
          have hm : k % 16 = k - 48 := by omega
          simp [h16, h32, h48, h64, hd, hm]
        · simp [h16, h32, h48, h64]

@[simp] theorem evalSimdTblVal_tbx1 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 0#2 true t0 t1 t2 t3 idxV vd = Pure.simdTbx1 vd t0 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 0#2 true t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbx1 vd t0 idxV hi]
  simp only [hi, ↓reduceIte, BitVec.toNat_ofNat, Nat.zero_mod, Nat.zero_add, Nat.mul_one]
  split
  · next hk =>
    have hdiv : (Pure.lane8 idxV i).toNat / 16 = 0 := by omega
    have hmod : (Pure.lane8 idxV i).toNat % 16 = (Pure.lane8 idxV i).toNat := by omega
    simp [hdiv, hmod]
  · rfl

@[simp] theorem evalSimdTblVal_tbx2 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 1#2 true t0 t1 t2 t3 idxV vd = Pure.simdTbx2 vd t0 t1 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 1#2 true t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbx2 vd t0 t1 idxV hi]
  simp only [hi, ↓reduceIte]
  have hlen : (1#2 : BitVec 2).toNat = 1 := rfl
  rw [hlen]
  generalize (Pure.lane8 idxV i).toNat = k
  by_cases h16 : k < 16
  · have hb : k < 16 * (1 + 1) := by omega
    have hd : k / 16 = 0 := by omega
    have hm : k % 16 = k := by omega
    simp [h16, hb, hd, hm]
  · by_cases h32 : k < 32
    · have hd : k / 16 = 1 := by omega
      have hm : k % 16 = k - 16 := by omega
      simp [h16, h32, hd, hm]
    · simp [h16, h32]

@[simp] theorem evalSimdTblVal_tbx3 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 2#2 true t0 t1 t2 t3 idxV vd = Pure.simdTbx3 vd t0 t1 t2 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 2#2 true t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbx3 vd t0 t1 t2 idxV hi]
  simp only [hi, ↓reduceIte]
  have hlen : (2#2 : BitVec 2).toNat = 2 := rfl
  rw [hlen]
  generalize (Pure.lane8 idxV i).toNat = k
  by_cases h16 : k < 16
  · have hb : k < 16 * (2 + 1) := by omega
    have hd : k / 16 = 0 := by omega
    have hm : k % 16 = k := by omega
    simp [h16, hb, hd, hm]
  · by_cases h32 : k < 32
    · have hb : k < 16 * (2 + 1) := by omega
      have hd : k / 16 = 1 := by omega
      have hm : k % 16 = k - 16 := by omega
      simp [h16, h32, hb, hd, hm]
    · by_cases h48 : k < 48
      · have hd : k / 16 = 2 := by omega
        have hm : k % 16 = k - 32 := by omega
        simp [h16, h32, h48, hd, hm]
      · simp [h16, h32, h48]

@[simp] theorem evalSimdTblVal_tbx4 (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal true 3#2 true t0 t1 t2 t3 idxV vd = Pure.simdTbx4 vd t0 t1 t2 t3 idxV := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal true 3#2 true t0 t1 t2 t3 idxV vd hi, Pure.lane8_tbx4 vd t0 t1 t2 t3 idxV hi]
  simp only [hi, ↓reduceIte]
  have hlen : (3#2 : BitVec 2).toNat = 3 := rfl
  rw [hlen]
  generalize (Pure.lane8 idxV i).toNat = k
  by_cases h16 : k < 16
  · have hb : k < 16 * (3 + 1) := by omega
    have hd : k / 16 = 0 := by omega
    have hm : k % 16 = k := by omega
    simp [h16, hb, hd, hm]
  · by_cases h32 : k < 32
    · have hb : k < 16 * (3 + 1) := by omega
      have hd : k / 16 = 1 := by omega
      have hm : k % 16 = k - 16 := by omega
      simp [h16, h32, hb, hd, hm]
    · by_cases h48 : k < 48
      · have hb : k < 16 * (3 + 1) := by omega
        have hd : k / 16 = 2 := by omega
        have hm : k % 16 = k - 32 := by omega
        simp [h16, h32, h48, hb, hd, hm]
      · by_cases h64 : k < 64
        · have hd : k / 16 = 3 := by omega
          have hm : k % 16 = k - 48 := by omega
          simp [h16, h32, h48, h64, hd, hm]
        · simp [h16, h32, h48, h64]

/-- 64-bit `8B` `evalSimdTblVal false` equals the low 64-bit half of `evalSimdTblVal true`,
    zero-extended to 128 bits. -/
@[simp] theorem evalSimdTblVal_false_eq (len : BitVec 2) (isTbx : Bool)
    (t0 t1 t2 t3 idxV vd : BitVec 128) :
    evalSimdTblVal false len isTbx t0 t1 t2 t3 idxV vd =
      (Pure.lane64 (evalSimdTblVal true len isTbx t0 t1 t2 t3 idxV vd) 0).zeroExtend 128 := by
  apply Pure.eq_of_lane8_eq
  intro i hi
  rw [lane8_evalSimdTblVal false len isTbx t0 t1 t2 t3 idxV vd hi]
  have hrhs : Pure.lane8 ((Pure.lane64 (evalSimdTblVal true len isTbx t0 t1 t2 t3 idxV vd) 0).zeroExtend 128) i =
      if i < 8 then Pure.lane8 (evalSimdTblVal true len isTbx t0 t1 t2 t3 idxV vd) i else 0#8 := by
    apply BitVec.eq_of_getLsbD_eq
    intro k hk
    rw [Pure.getLsbD_lane8 _ i k hk, BitVec.getLsbD_setWidth]
    have hik : i * 8 + k < 128 := by omega
    simp only [hik, decide_true, Bool.true_and]
    by_cases hi8 : i < 8
    · have hik64 : i * 8 + k < 64 := by omega
      simp only [hi8, ↓reduceIte]
      rw [Pure.getLsbD_lane64 _ 0 (i * 8 + k) hik64, Pure.getLsbD_lane8 _ i k hk]
      simp
    · have hik64 : 64 ≤ i * 8 + k := by omega
      simp [hi8, BitVec.getLsbD_of_ge _ _ hik64]
  rw [hrhs]
  by_cases hi8 : i < 8
  · rw [lane8_evalSimdTblVal true len isTbx t0 t1 t2 t3 idxV vd hi]
    simp [hi, hi8]
  · simp [hi8]

/-! ### 2.4 Signed Saturating Doubling Multiply-High (`SQDMULH` / `SQRDMULH`) Bridges -/

/-- Signed 16-bit lane extraction for `simdSqdmulh16`. -/
@[simp] theorem sLane16_simdSqdmulh16 (vn vm : BitVec 128) {i : Nat} (hi : i < 8) :
    Pure.sLane16 (Pure.simdSqdmulh16 vn vm) i =
      (Pure.sqdmulh16 (Pure.lane16 vn i) (Pure.lane16 vm i)).toInt := by
  simp [Pure.sLane16, hi]

/-- Signed 16-bit lane extraction for `simdSqrdmulh16`. -/
@[simp] theorem sLane16_simdSqrdmulh16 (vn vm : BitVec 128) {i : Nat} (hi : i < 8) :
    Pure.sLane16 (Pure.simdSqrdmulh16 vn vm) i =
      (Pure.sqrdmulh16 (Pure.lane16 vn i) (Pure.lane16 vm i)).toInt := by
  simp [Pure.sLane16, hi]

/-- Signed 32-bit lane extraction for `simdSqdmulh32`. -/
@[simp] theorem sLane32_simdSqdmulh32 (vn vm : BitVec 128) {i : Nat} (hi : i < 4) :
    Pure.sLane32 (Pure.simdSqdmulh32 vn vm) i =
      (Pure.sqdmulh32 (Pure.lane32 vn i) (Pure.lane32 vm i)).toInt := by
  simp [Pure.sLane32, hi]

/-- Signed 32-bit lane extraction for `simdSqrdmulh32`. -/
@[simp] theorem sLane32_simdSqrdmulh32 (vn vm : BitVec 128) {i : Nat} (hi : i < 4) :
    Pure.sLane32 (Pure.simdSqrdmulh32 vn vm) i =
      (Pure.sqrdmulh32 (Pure.lane32 vn i) (Pure.lane32 vm i)).toInt := by
  simp [Pure.sLane32, hi]

/-- Under non-simultaneous-`-32768` bounds (`|a| < 32768 ∨ |b| < 32768`), `sLane16` of `8H`
    `SQDMULH` equals exact fixed-point division `(2 * a * b) / 65536`. -/
theorem sLane16_simdSqdmulh16_of_abs_lt_either (vn vm : BitVec 128) {i : Nat} (hi : i < 8)
    (h : (Pure.sLane16 vn i).natAbs < 32768 ∨ (Pure.sLane16 vm i).natAbs < 32768) :
    Pure.sLane16 (Pure.simdSqdmulh16 vn vm) i =
      (2 * Pure.sLane16 vn i * Pure.sLane16 vm i) / 65536 := by
  rw [sLane16_simdSqdmulh16 vn vm hi]
  apply Pure.sqdmulh16_toInt_of_not_min
  rcases h with ha | hb
  · simp only [Pure.sLane16] at ha; omega
  · simp only [Pure.sLane16] at hb; omega

/-- Under non-simultaneous-`-32768` bounds (`|a| < 32768 ∨ |b| < 32768`), `sLane16` of `8H`
    `SQRDMULH` equals exact rounded fixed-point division `(2 * a * b + 32768) / 65536`. -/
theorem sLane16_simdSqrdmulh16_of_abs_lt_either (vn vm : BitVec 128) {i : Nat} (hi : i < 8)
    (h : (Pure.sLane16 vn i).natAbs < 32768 ∨ (Pure.sLane16 vm i).natAbs < 32768) :
    Pure.sLane16 (Pure.simdSqrdmulh16 vn vm) i =
      (2 * Pure.sLane16 vn i * Pure.sLane16 vm i + 32768) / 65536 := by
  rw [sLane16_simdSqrdmulh16 vn vm hi]
  apply Pure.sqrdmulh16_toInt_of_not_min
  rcases h with ha | hb
  · simp only [Pure.sLane16] at ha; omega
  · simp only [Pure.sLane16] at hb; omega

/-- Under non-simultaneous-`-2^31` bounds (`|a| < 2^31 ∨ |b| < 2^31`), `sLane32` of `4S`
    `SQDMULH` equals exact fixed-point division `(2 * a * b) / 4294967296`. -/
theorem sLane32_simdSqdmulh32_of_abs_lt_either (vn vm : BitVec 128) {i : Nat} (hi : i < 4)
    (h : (Pure.sLane32 vn i).natAbs < 2147483648 ∨ (Pure.sLane32 vm i).natAbs < 2147483648) :
    Pure.sLane32 (Pure.simdSqdmulh32 vn vm) i =
      (2 * Pure.sLane32 vn i * Pure.sLane32 vm i) / 4294967296 := by
  rw [sLane32_simdSqdmulh32 vn vm hi]
  apply Pure.sqdmulh32_toInt_of_not_min
  rcases h with ha | hb
  · simp only [Pure.sLane32] at ha; omega
  · simp only [Pure.sLane32] at hb; omega

/-- Under non-simultaneous-`-2^31` bounds (`|a| < 2^31 ∨ |b| < 2^31`), `sLane32` of `4S`
    `SQRDMULH` equals exact rounded fixed-point division `(2 * a * b + 2147483648) / 4294967296`. -/
theorem sLane32_simdSqrdmulh32_of_abs_lt_either (vn vm : BitVec 128) {i : Nat} (hi : i < 4)
    (h : (Pure.sLane32 vn i).natAbs < 2147483648 ∨ (Pure.sLane32 vm i).natAbs < 2147483648) :
    Pure.sLane32 (Pure.simdSqrdmulh32 vn vm) i =
      (2 * Pure.sLane32 vn i * Pure.sLane32 vm i + 2147483648) / 4294967296 := by
  rw [sLane32_simdSqrdmulh32 vn vm hi]
  apply Pure.sqrdmulh32_toInt_of_not_min
  rcases h with ha | hb
  · simp only [Pure.sLane32] at ha; omega
  · simp only [Pure.sLane32] at hb; omega

end Carbon

end

/-! ## 3. `MetaM` Chunked Symbolic Execution Engine & Interactive Tactics -/

@[expose] public meta section

namespace Carbon

open Lean Meta Elab Tactic
open Arm64 Arm64.Obj Arm64.Process

namespace BlockChunkImpl

/-- Register `let`-latching policy across chunk boundaries:
    - `.auto`: binds non-ground, non-pointer register expressions whose bounded tree size exceeds
      `48` nodes, preventing exponential tree blowup on multi-round SIMD butterfly kernels while
      leaving small straight-line expressions transparent to plain `simp`.
    - `.always`: binds every modified compound non-pointer register expression at chunk boundaries.
    - `.never`: keeps `MachineRegs.mk` normalized without introducing local `let` register bindings. -/
inductive LatchMode where
  | auto
  | always
  | never
  deriving DecidableEq, Inhabited

/-- Bounded `O(limit)` AST node counter: returns `(remaining, exceeded)` without traversing
    beyond `limit + 1` nodes even on deeply shared expression DAGs. -/
partial def countNodesBounded (e : Expr) (fuel : Nat) : Nat × Bool :=
  if fuel == 0 then
    (0, true)
  else
    match e.cleanupAnnotations with
    | .app f a =>
      let (f1, ex1) := countNodesBounded f (fuel - 1)
      if ex1 then (0, true) else countNodesBounded a f1
    | .lam _ d b _ | .forallE _ d b _ =>
      let (f1, ex1) := countNodesBounded d (fuel - 1)
      if ex1 then (0, true) else countNodesBounded b f1
    | .letE _ t v b _ =>
      let (f1, ex1) := countNodesBounded t (fuel - 1)
      if ex1 then (0, true)
      else
        let (f2, ex2) := countNodesBounded v f1
        if ex2 then (0, true) else countNodesBounded b f2
    | .proj _ _ s =>
      countNodesBounded s (fuel - 1)
    | _ =>
      (fuel - 1, false)

/-- Check in `O(limit)` time whether `e`'s syntax tree strictly exceeds `limit` nodes. -/
@[inline] def exprNodesGt (e : Expr) (limit : Nat) : Bool :=
  (countNodesBounded e limit).2

/-- True if `e` is already an atomic variable or direct 1-projection register slot (`rb.x0` or
    `rb.simd.v0`), which never benefits from an extra `let` alias. -/
def isAtomicOrRegProj (e : Expr) : Bool :=
  let c := e.cleanupAnnotations
  if c.isFVar then
    true
  else if c.getAppNumArgs == 1 then
    if let some fnNm := c.getAppFn.constName? then
      let a0 := (c.getArg! 0).cleanupAnnotations
      if SymExecImpl.machineRegsProjNames.contains fnNm && a0.isFVar then
        true
      else if SymExecImpl.simdRegsProjNames.contains fnNm &&
              a0.isAppOfArity ``MachineRegs.simd 1 &&
              (a0.getArg! 0).cleanupAnnotations.isFVar then
        true
      else
        false
    else
      false
  else
    false

/-- Check whether a 64-bit GPR expression looks like an `addr ± offset` pointer expression,
    which should remain inline so memory load/store offset resolution sees `base ± off`. -/
def isLikelyPointerExpr (e : Expr) : Bool :=
  (SymExecImpl.asBv64Add? e).isSome || (SymExecImpl.asBv64Sub? e).isSome ||
  e.cleanupAnnotations.isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 ||
  e.cleanupAnnotations.isAppOfArity ``ObjLink.LinkPlacement.symAddr 2

/-- Selectively introduce local `let` bindings for compound register fields inside `regsOwn`
    at a chunk boundary according to `mode`. -/
def latchGoalRegsIfNeeded (mvarId0 : MVarId) (mode : LatchMode) : MetaM MVarId := do
  if mode == .never then
    return mvarId0
  let threshold := match mode with
    | .always => 2
    | .auto   => 256
    | .never  => 1000000
  let mut curGoal := mvarId0
  -- Inspect current `regsOwn` in `curGoal`
  let latchCandidates ← curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    unless gTy.isAppOfArity ``Reaches 4 do
      return (#[] : Array (Bool × Nat × Name × Expr × Expr))
    let P := gTy.getArg! 2
    let some (_, rbExpr) := InvFrameImpl.replaceFirstRegsOwnInSep? P P
      | return #[]
    let (f34, sv32) := SymExecImpl.extractMachineRegsFields rbExpr
    let mut cands : Array (Bool × Nat × Name × Expr × Expr) := #[]
    -- Check non-pointer scratch GPRs `x0..x29` (never `x30` or `sp`)
    for i in [0 : 30] do
      let v := f34[i]!
      if v.hasFVar && !v.hasMVar && !isAtomicOrRegProj v && !isLikelyPointerExpr v &&
         exprNodesGt v threshold then
        cands := cands.push (false, i, Name.mkSimple s!"x{i}_chunk", SymExecImpl.bv64Type, v)
    -- Check 128-bit SIMD registers `v0..v31`
    for j in [0 : 32] do
      let v := sv32[j]!
      if v.hasFVar && !v.hasMVar && !isAtomicOrRegProj v && exprNodesGt v threshold then
        cands := cands.push (true, j, Name.mkSimple s!"v{j}_chunk", SymExecImpl.bv128Type, v)
    return cands
  if latchCandidates.isEmpty then
    return curGoal
  let mut newGprFVars : Array (Nat × FVarId) := #[]
  let mut newSimdFVars : Array (Nat × FVarId) := #[]
  for (isSimd, idx, baseNm, valTy, valExpr) in latchCandidates do
    let (gIntro, fid) ← curGoal.withContext do
      let freshNm ← InvFrameImpl.freshUserName baseNm
      let gDef ← curGoal.define freshNm valTy valExpr
      let (fid, gIntro) ← gDef.intro1P
      Pure.pure (gIntro, fid)
    curGoal := gIntro
    if isSimd then
      newSimdFVars := newSimdFVars.push (idx, fid)
    else
      newGprFVars := newGprFVars.push (idx, fid)
  curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    let P := gTy.getArg! 2
    let some (_, oldRb) := InvFrameImpl.replaceFirstRegsOwnInSep? P P
      | return curGoal
    let (f34Init, sv32Init) := SymExecImpl.extractMachineRegsFields oldRb
    let mut f34 := f34Init
    let mut sv32 := sv32Init
    for (idx, fid) in newGprFVars do
      f34 := f34.set! idx (mkFVar fid)
    for (idx, fid) in newSimdFVars do
      sv32 := sv32.set! idx (mkFVar fid)
    let rbNew := SymExecImpl.mkMachineRegsMk f34 (SymExecImpl.mkSimdRegsMk sv32)
    let (PNew, _) := (InvFrameImpl.replaceFirstRegsOwnInSep? P rbNew).getD (P, oldRb)
    let newGoalTy := mkApp4 (mkConst ``Reaches) (gTy.getArg! 0) (gTy.getArg! 1) PNew (gTy.getArg! 3)
    curGoal.replaceTargetDefEq newGoalTy

/-- Fallback single-instruction stepper for extended `.simdThreeSame` pure instructions
    (such as `SQDMULH` / `SQRDMULH`) when `SymExecImpl.symStepCore` leaves `evalSimdThreeSameExt`
    folded. -/
def tryStepExtSimdPure? (mvarId : MVarId) : MetaM (Option MVarId) := do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do return none
    let onExit := goalTy.getArg! 0
    let pcOrig := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let some (plExpr, atomIdExpr, curOff, hPcEq?) ← SymExecImpl.parseAtomPc? pcOrig
      | return none
    if curOff % 4 != 0 then return none
    let flat ← flattenSepConj P
    let some (atomExpr, ctx0, hCode0, _, ctxIdxs0) ←
      (try some <$> SymExecImpl.resolveCodeAtomAndCtx flat.atoms plExpr atomIdExpr none
       catch _ => Pure.pure none)
      | return none
    let relocW ← whnf (mkApp2 (mkConst ``ObjLink.relocSiteAt)
      (mkApp (mkConst ``ObjLink.CodeAtom.relocs) atomExpr) (mkNatLit curOff))
    unless relocW.isAppOfArity ``Option.none 1 do return none
    let w0 := mkApp2 (mkConst ``Arm64.word32OfBytesLE)
      (mkApp (mkConst ``ObjLink.CodeAtom.bytes) atomExpr) (mkNatLit curOff)
    let some wBv ← SymExecImpl.evalClosedBitVecNat? 32 w0
      | return none
    let wLit := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wBv.toNat)
    let decW ← whnf (mkApp (mkConst ``Arm64.decode) wLit)
    unless decW.isAppOfArity ``Option.some 2 do return none
    let instExpr ← SymExecImpl.preReduceConcreteRegs (decW.getArg! 1)
    let instC := instExpr.cleanupAnnotations
    unless instC.isAppOfArity ``Arm64.Instr.simdThreeSame 7 do return none
    let hDec ← mkExpectedTypeHint
      (mkApp2 (mkConst ``Eq.refl [Level.one])
        (mkApp (mkConst ``Option [Level.zero]) (mkConst ``Arm64.Instr))
        (mkApp2 (mkConst ``Option.some [Level.zero]) (mkConst ``Arm64.Instr) instExpr))
      (← mkEq (mkApp (mkConst ``Arm64.decode) w0)
        (mkApp2 (mkConst ``Option.some [Level.zero]) (mkConst ``Arm64.Instr) instExpr))
    let (regsIdx, rbExpr) ← SymExecImpl.findRegsOwnInAtoms flat.atoms ctxIdxs0
    let atomIdCanon := mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr
    let baseExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) plExpr atomIdCanon
    let targetPc ← mkAppM ``HAdd.hAdd #[baseExpr, SymExecImpl.mkBv64OfNat curOff]
    -- Build simp context including our `SQDMULH`/`SQRDMULH` evaluator bridges
    let env ← getEnv
    let mut thms : SimpTheorems := {}
    for nm in SymExecImpl.evalUnfoldDecls do
      if nm != ``evalSimdThreeSamePure? && env.contains nm then
        thms := thms.addDeclToUnfoldCore nm
    for nm in SymExecImpl.evalRewriteLemmas ++ #[
      ``evalSimdThreeSamePure?_sqdmulh_8h,
      ``evalSimdThreeSamePure?_sqrdmulh_8h
    ] do
      if env.contains nm then
        thms ← thms.addConst nm
    let sCtx ← Simp.mkContext
      { zetaDelta := false, proj := true, iota := true, beta := true, zeta := true, decide := false }
      #[thms] {}
    let lhs := mkApp3 (mkConst ``evalPureInstr?) targetPc instExpr rbExpr
    let (out, hEval) ← SymExecImpl.runSimpWith lhs sCtx
    let outC := out.cleanupAnnotations
    unless outC.isAppOfArity ``Option.some 2 do return none
    let (arrGoal, _) ← SymExecImpl.rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
      #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
    let contGoal ← SymExecImpl.applyStepLemma arrGoal ``ObjLink.step_atom_pure_noReloc
      #[(`hctx, hCode0), (`hdec, hDec), (`heval, hEval)]
    let contNorm ← SymExecImpl.finishStepCont contGoal baseExpr curOff (normPcAndRegs := true)
    return some contNorm

/-- Step one straight-line instruction, using `SymExecImpl.symStepCore` with fallback to
    `tryStepExtSimdPure?` on extended `.simdThreeSame` instructions. -/
def stepSingleChunkInstr (mvarId : MVarId) : MetaM MVarId := do
  let saved ← saveState
  try
    SymExecImpl.symStepCore mvarId (isAutoLoop := true)
  catch err =>
    restoreState saved
    if let some g' ← tryStepExtSimdPure? mvarId then
      return g'
    throw err

/-- Check whether `goal`'s current PC matches `initBaseExpr + stopOff`. -/
def isGoalAtAtomStopOff (goal : MVarId) (initBaseExpr : Expr) (stopOff : Nat) : MetaM Bool :=
  goal.withContext do
    let gTy := (← instantiateMVars (← goal.getType)).cleanupAnnotations
    if gTy.isAppOfArity ``Reaches 4 then
      if let some (curPl, curAtomId, curOff, _) ← SymExecImpl.parseAtomPc? (gTy.getArg! 1) then
        let curBase := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) curPl curAtomId
        let sameAtom ← SymExecImpl.isDefEqAddrRoot curBase initBaseExpr
        return (sameAtom && curOff == stopOff)
    return false

/-- Execute up to `maxSteps` straight-line instructions inside an isolated `Reaches` subgoal
    `(pc0, P0) ⇝ (pcEnd, PEnd)` and discharge the cut via `(fun _h => Reaches.cut_at _h ?next) prf`,
    returning `(nextGoal, stepsDone, reachedStopOff, lastErr?)`. -/
def runIsolatedChunkCut (mvarId0 : MVarId) (initBaseExpr : Expr)
    (stopOff? : Option Nat) (maxSteps : Nat) (latchMode : LatchMode) :
    MetaM (MVarId × Nat × Bool × Option Exception) := do
  let curGoal ← SymExecImpl.normGoalRegsInPlace mvarId0 (etaBareFVar := false)
  if let some stopOff := stopOff? then
    if (← isGoalAtAtomStopOff curGoal initBaseExpr stopOff) then
      return (curGoal, 0, true, none)

  curGoal.withContext do
    let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_chunk_steps: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let onExit := goalTy.getArg! 0
    let pc0 := goalTy.getArg! 1
    let P0 := goalTy.getArg! 2
    let post := goalTy.getArg! 3

    let mPcNext ← mkFreshExprMVar SymExecImpl.bv64Type
    let mPNext ← mkFreshExprMVar (mkConst ``SepProp)
    let midPost := Expr.lam `pc' SymExecImpl.bv64Type
      (mkApp2 (mkConst ``sepConj)
        (mkApp (mkConst ``Carbon.pure)
          (mkApp3 (mkConst ``Eq [Level.one]) SymExecImpl.bv64Type (.bvar 0) mPcNext))
        mPNext)
      .default
    let rawChunkTy := mkApp4 (mkConst ``Reaches) onExit pc0 P0 midPost
    let savedBeforeChunk ← saveState
    let mChunk ← mkFreshExprSyntheticOpaqueMVar rawChunkTy

    let mut subGoal := mChunk.mvarId!
    let mut stepsDone := 0
    let mut reachedStop := false
    let mut lastErr? : Option Exception := none

    while stepsDone < maxSteps do
      if let some stopOff := stopOff? then
        if (← isGoalAtAtomStopOff subGoal initBaseExpr stopOff) then
          reachedStop := true
          break
      let savedStep ← saveState
      try
        subGoal ← stepSingleChunkInstr subGoal
        stepsDone := stepsDone + 1
      catch err =>
        restoreState savedStep
        lastErr? := some err
        break

    if stepsDone == 0 then
      restoreState savedBeforeChunk
      return (curGoal, 0, false, lastErr?)

    -- Cleanly normalize `regsOwn` and right-associate the spatial precondition at chunk end
    subGoal ← SymExecImpl.finishStepCont subGoal (SymExecImpl.mkBv64OfNat 0) 0
      (normPcAndRegs := false) (reassocPre := true)
    subGoal ← SymExecImpl.normGoalRegsInPlace subGoal (etaBareFVar := false)

    if let some stopOff := stopOff? then
      if (← isGoalAtAtomStopOff subGoal initBaseExpr stopOff) then
        reachedStop := true

    let (pcEnd, PEnd) ← subGoal.withContext do
      let endTy := (← instantiateMVars (← subGoal.getType)).cleanupAnnotations
      let pcE := endTy.getArg! 1
      let pE := endTy.getArg! 2
      unless (← isDefEq mPcNext pcE) && (← isDefEq mPNext pE) do
        throwError "sym_chunk_steps: internal error unifying chunk boundary state"
      subGoal.assign (mkApp3 (mkConst ``Reaches.refl) onExit pcE pE)
      Pure.pure (← instantiateMVars pcE, ← instantiateMVars pE)

    let chunkPrf ← instantiateMVars mChunk
    let chunkTy ← instantiateMVars rawChunkTy
    -- When `chunkPrf` is mvar-free and spans multiple instructions (`stepsDone >= 4`), lift it to
    -- a module-private auxiliary `#THM` declaration so external kernel replay checks each chunk
    -- independently at stack depth 0 and never re-traverses or zeta-expands inside chunk bodies.
    let chunkTerm ←
      if stepsDone >= 4 && !chunkPrf.hasExprMVar && !chunkTy.hasExprMVar then
        try
          Lean.withExporting (isExporting := false) do
            Lean.Meta.mkAuxTheorem chunkTy chunkPrf (zetaDelta := false)
        catch _ =>
          Pure.pure chunkPrf
      else
        Pure.pure chunkPrf
    let nextGoalTy := mkApp4 (mkConst ``Reaches) onExit pcEnd PEnd post
    let mNext ← mkFreshExprSyntheticOpaqueMVar nextGoalTy
    let cutBody := mkAppN (mkConst ``Reaches.cut_at)
      #[onExit, pc0, pcEnd, P0, PEnd, post, .bvar 0, mNext]
    let cutLam := Expr.lam `_hChunk chunkTy cutBody .default
    curGoal.assign (mkApp cutLam chunkTerm)

    let latchedNext ← latchGoalRegsIfNeeded mNext.mvarId! latchMode
    return (latchedNext, stepsDone, reachedStop, lastErr?)

/-- Execute a straight-line or unrolled SIMD `Reaches` block in isolated kernel-checked chunks of
    at most `chunkSize` instructions (`default := 64`), up to `maxChunks` chunks (`default := 256`),
    optionally stopping at code-atom byte offset `stopOff?`. -/
def symChunkStepsCore (mvarId0 : MVarId) (chunkSize : Nat := 64) (maxChunks : Nat := 256)
    (stopOff? : Option Nat := none) (latchMode : LatchMode := .auto) : MetaM MVarId :=
  SymExecImpl.withStepperRecDepth <| SymExecImpl.withDeepSliceMode do
    if chunkSize == 0 then
      throwError "sym_chunk_steps: expected positive `chunk` size, got 0"
    if maxChunks == 0 then
      throwError "sym_chunk_steps: expected positive `maxChunks` bound, got 0"
    let mut curGoal ← SymExecImpl.normGoalRegsInPlace mvarId0 (etaBareFVar := false)
    let initBaseExpr ← curGoal.withContext do
      let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      unless goalTy.isAppOfArity ``Reaches 4 do
        throwError "sym_chunk_steps: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
      let pcOrig := goalTy.getArg! 1
      let some (initPl, initAtomId, _, _) ← SymExecImpl.parseAtomPc? pcOrig
        | throwError "sym_chunk_steps: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
      Pure.pure (mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) initPl initAtomId)

    let mut chunksDone := 0
    let mut totalSteps := 0
    let mut lastErr? : Option Exception := none

    while chunksDone < maxChunks do
      if let some stopOff := stopOff? then
        if (← isGoalAtAtomStopOff curGoal initBaseExpr stopOff) then
          break
      -- Check if PC already left the atom (e.g. after `RET` stepped to `rb0.x30`)
      let stillOnAtom ← curGoal.withContext do
        let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
        if gTy.isAppOfArity ``Reaches 4 then
          Pure.pure (← SymExecImpl.parseAtomPc? (gTy.getArg! 1)).isSome
        else
          Pure.pure false
      if !stillOnAtom && totalSteps > 0 then
        break

      let (nextGoal, stepsInChunk, reachedStop, err?) ←
        runIsolatedChunkCut curGoal initBaseExpr stopOff? chunkSize latchMode
      curGoal := nextGoal
      if err?.isSome then
        lastErr? := err?
      if stepsInChunk == 0 then
        if stopOff?.isNone && totalSteps == 0 then
          if let some err := lastErr? then
            throw err
        break
      totalSteps := totalSteps + stepsInChunk
      chunksDone := chunksDone + 1
      if reachedStop || stepsInChunk < chunkSize then
        break

    if let some stopOff := stopOff? then
      unless (← isGoalAtAtomStopOff curGoal initBaseExpr stopOff) do
        curGoal.withContext do
          let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
          let endPc := gTy.getArg! 1
          let atMsg ←
            if let some (_, _, curOff, _) ← SymExecImpl.parseAtomPc? endPc then
              Pure.pure m!"offset {SymExecImpl.fmtHexOff curOff}"
            else
              Pure.pure m!"PC `{endPc}`"
          match lastErr? with
          | some err =>
            throwError "sym_chunk_steps: stopped early at {atMsg} before reaching {SymExecImpl.fmtHexOff stopOff}: {err.toMessageData}"
          | none =>
            throwError "sym_chunk_steps: reached chunk limit ({maxChunks} × {chunkSize} steps) at {atMsg} before reaching {SymExecImpl.fmtHexOff stopOff}"

    return curGoal

/-- Cut a `Reaches` goal along an explicit strictly-increasing list of 4-byte-aligned code-atom
    byte offsets `[off_1, off_2, ...]`, discharging each segment `[off_i, off_{i+1})` as an
    isolated kernel-typechecked `have` lemma. -/
def symCutsCore (tacName : String) (mvarId0 : MVarId) (cutOffsets : Array Nat)
    (latchMode : LatchMode := .auto) : MetaM MVarId :=
  SymExecImpl.withStepperRecDepth <| SymExecImpl.withDeepSliceMode do
    if cutOffsets.isEmpty then
      throwError "{tacName}: expected at least one target byte offset in `[...]`"
    let mut curGoal ← SymExecImpl.normGoalRegsInPlace mvarId0 (etaBareFVar := false)
    let (initBaseExpr, startOff, atomLen?) ← curGoal.withContext do
      let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      unless goalTy.isAppOfArity ``Reaches 4 do
        throwError "{tacName}: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
      let pcOrig := goalTy.getArg! 1
      let P := goalTy.getArg! 2
      let some (initPl, initAtomId, off0, _) ← SymExecImpl.parseAtomPc? pcOrig
        | throwError "{tacName}: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
      let flat ← flattenSepConj P
      let len? ←
        if let some (atomE, _, _, _, _) ←
            (try some <$> SymExecImpl.resolveCodeAtomAndCtx flat.atoms initPl initAtomId none
             catch _ => Pure.pure none) then
          let bytesE := mkApp (mkConst ``ObjLink.CodeAtom.bytes) atomE
          SymExecImpl.evalClosedNat? (mkApp2 (mkConst ``List.length [Level.zero]) SymExecImpl.bv8Type bytesE)
        else
          Pure.pure none
      Pure.pure (mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) initPl initAtomId, off0, len?)

    -- Validate all offsets upfront before executing
    let mut prevOff := startOff
    for off in cutOffsets do
      if off % 4 != 0 then
        throwError "{tacName}: target offset {SymExecImpl.fmtHexOff off} is not 4-byte aligned"
      if off ≤ prevOff then
        throwError "{tacName}: target offset {SymExecImpl.fmtHexOff off} must be strictly greater than current offset {SymExecImpl.fmtHexOff prevOff}"
      if let some aLen := atomLen? then
        if off > aLen then
          throwError "{tacName}: target offset {SymExecImpl.fmtHexOff off} exceeds atom byte length ({SymExecImpl.fmtHexOff aLen})"
      prevOff := off

    -- Discharge each segment `[curOff, off)` via isolated sub-chunks of up to 64 instructions
    let mut curStart := startOff
    for off in cutOffsets do
      let segSpan := (off - curStart) / 4
      let segMaxChunks := Nat.max 4 (segSpan / 64 + 4)
      let mut segChunks := 0
      let mut segLastErr? : Option Exception := none
      while !(← isGoalAtAtomStopOff curGoal initBaseExpr off) && segChunks < segMaxChunks do
        let (nextGoal, stepsInChunk, reached, err?) ←
          runIsolatedChunkCut curGoal initBaseExpr (some off) 64 latchMode
        curGoal := nextGoal
        if err?.isSome then
          segLastErr? := err?
        segChunks := segChunks + 1
        if reached || stepsInChunk == 0 then
          break
      unless (← isGoalAtAtomStopOff curGoal initBaseExpr off) do
        curGoal.withContext do
          let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
          let endPc := gTy.getArg! 1
          let atMsg ←
            if let some (_, _, curOff, _) ← SymExecImpl.parseAtomPc? endPc then
              Pure.pure m!"offset {SymExecImpl.fmtHexOff curOff}"
            else
              Pure.pure m!"PC `{endPc}`"
          match segLastErr? with
          | some err =>
            throwError "{tacName}: stopped early at {atMsg} before reaching cut {SymExecImpl.fmtHexOff off}: {err.toMessageData}"
          | none =>
            throwError "{tacName}: failed to reach cut {SymExecImpl.fmtHexOff off} (stopped at {atMsg})"
      curStart := off

    return curGoal

end BlockChunkImpl

/-! ### 3.2 Interactive Tactic Syntax & Elaborators -/

/-- Key-value option inside `sym_chunk_steps (...)`: `chunk := n`, `maxChunks := m`, or `latch := mode`
    (parsed as `ident := term` so zero global parser keywords are registered). -/
declare_syntax_cat symChunkKV
syntax ident " := " term : symChunkKV

namespace BlockChunkImpl

def parseLatchTerm (stx : Term) : TacticM LatchMode := do
  match stx with
  | `($id:ident) =>
    match id.getId.toString with
    | "auto"   => return .auto
    | "true"   => return .always
    | "always" => return .always
    | "false"  => return .never
    | "never"  => return .never
    | s => throwErrorAt stx "unknown `latch` mode `{s}`: expected `true`, `false`, or `auto`"
  | _ => throwErrorAt stx "invalid `latch` option `{stx}`: expected `true`, `false`, or `auto`"

def parseNatTerm (optName : String) (stx : Term) : TacticM Nat := do
  match stx with
  | `($n:num) => return n.getNat
  | _ => throwErrorAt stx "invalid `{optName}` option `{stx}`: expected natural number literal"

def parseSymChunkKVs (kvs : Array (TSyntax `symChunkKV)) :
    TacticM (Nat × Nat × LatchMode) := do
  let mut chunkOpt : Nat := 64
  let mut maxOpt : Nat := 256
  let mut latchOpt : LatchMode := .auto
  for kv in kvs do
    match kv with
    | `(symChunkKV| $k:ident := $v:term) =>
      match k.getId.toString with
      | "chunk" => chunkOpt ← parseNatTerm "chunk" v
      | "maxChunks" => maxOpt ← parseNatTerm "maxChunks" v
      | "latch" => latchOpt ← parseLatchTerm v
      | s => throwErrorAt k "unknown `sym_chunk_steps` option `{s}`: expected `chunk`, `maxChunks`, or `latch`"
    | _ => throwUnsupportedSyntax
  return (chunkOpt, maxOpt, latchOpt)

end BlockChunkImpl

/-- `sym_chunk_steps` steps a straight-line or unrolled SIMD/crypto `Reaches` block in isolated
    kernel-checked `Reaches.cut_at` chunks (`default := 64` instructions per chunk, `maxChunks := 256`),
    normalizing `MachineRegs.mk` and adaptively `let`-latching large register expressions at chunk
    boundaries (`latch := auto | true | false`; supports `EvalPureSimdExt` permute/table/AES/SHA ops):
    - `sym_chunk_steps`
    - `sym_chunk_steps 32` / `sym_chunk_steps 32 to 0x80`
    - `sym_chunk_steps (chunk := 16)` / `sym_chunk_steps (chunk := 16, maxChunks := 8, latch := true)`
    - `sym_chunk_steps to 0x80` / `sym_chunk_steps (chunk := 16) to 0x80`

    **Pitfall:** When `to <off>` is given, `<off>` must be 4-byte aligned (`off % 4 = 0`) and
    strictly greater than the current atom byte offset (`curOff < off`). -/
syntax (name := symChunkStepsTac)
  "sym_chunk_steps" (" (" symChunkKV,* ")")? (ppSpace colGt &"to" ppSpace colGt num)? : tactic

/-- Shorthand `sym_chunk_steps <n> [to <off>]` for `sym_chunk_steps (chunk := <n>) [to <off>]`
    (`<off>` must be 4-byte aligned and strictly greater than the current atom byte offset). -/
syntax (name := symChunkStepsNumTac)
  "sym_chunk_steps" ppSpace colGt num (ppSpace colGt &"to" ppSpace colGt num)? : tactic

@[tactic symChunkStepsTac]
def evalSymChunkSteps : Tactic := fun stx => withRef stx <| withMainContext do
  let (kvs, stopOff?) ← match stx with
    | `(tactic| sym_chunk_steps ( $[$ks:symChunkKV],* ) to $off:num) =>
      Pure.pure (ks, some off.getNat)
    | `(tactic| sym_chunk_steps ( $[$ks:symChunkKV],* )) =>
      Pure.pure (ks, none)
    | `(tactic| sym_chunk_steps to $off:num) =>
      Pure.pure (#[], some off.getNat)
    | `(tactic| sym_chunk_steps) =>
      Pure.pure (#[], none)
    | _ => throwUnsupportedSyntax
  let (chunkSize, maxChunks, latchMode) ← BlockChunkImpl.parseSymChunkKVs kvs
  let g ← getMainGoal
  let g' ← BlockChunkImpl.symChunkStepsCore g chunkSize maxChunks stopOff? latchMode
  replaceMainGoal [g']

@[tactic symChunkStepsNumTac]
def evalSymChunkStepsNum : Tactic := fun stx => withRef stx <| withMainContext do
  let (n, stopOff?) ← match stx with
    | `(tactic| sym_chunk_steps $n:num to $off:num) =>
      Pure.pure (n.getNat, some off.getNat)
    | `(tactic| sym_chunk_steps $n:num) =>
      Pure.pure (n.getNat, none)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← BlockChunkImpl.symChunkStepsCore g n 256 stopOff? .auto
  replaceMainGoal [g']

/-- `sym_cuts [off1, off2, ...] [(latch := auto|true|false)]` cuts an `AbiCallOk` or `Reaches` goal
    along an explicit list of code-atom byte offsets, discharging each straight-line segment
    `[off_i, off_{i+1})` as an isolated kernel-checked `Reaches.cut_at_off` sub-derivation.

    **Pitfall:** Offsets `[off1, off2, ...]` **must be strictly monotonically increasing
    (`curOff < off1 < off2 < ...`) and 4-byte aligned (`off_i % 4 = 0`)** relative to
    `pl.atomAddr atom.id`. -/
syntax (name := symCutsTac)
  "sym_cuts" ppSpace colGt "[" num,* "]" (" (" ident " := " term ")")? : tactic

/-- `sym_block_chunks [off1, off2, ...] [(latch := auto|true|false)]` is an alias for `sym_cuts`:
    every offset must be 4-byte aligned (`off_i % 4 = 0`) and strictly monotonically increasing
    (`curOff < off1 < off2 < ...`). -/
syntax (name := symBlockChunksTac)
  "sym_block_chunks" ppSpace colGt "[" num,* "]" (" (" ident " := " term ")")? : tactic

@[tactic symCutsTac]
def evalSymCuts : Tactic := fun stx => withRef stx <| withMainContext do
  let (offs, kv?) ← match stx with
    | `(tactic| sym_cuts [ $[$ns:num],* ] ($k:ident := $v:term)) => Pure.pure (ns, some (k, v))
    | `(tactic| sym_cuts [ $[$ns:num],* ]) => Pure.pure (ns, none)
    | _ => throwUnsupportedSyntax
  let latchMode ← match kv? with
    | some (k, v) =>
      if k.getId.toString == "latch" then BlockChunkImpl.parseLatchTerm v
      else throwErrorAt k "unknown `sym_cuts` option `{k.getId}`: expected `latch`"
    | none => Pure.pure .auto
  let g ← getMainGoal
  let g' ← BlockChunkImpl.symCutsCore "sym_cuts" g (offs.map (·.getNat)) latchMode
  replaceMainGoal [g']

@[tactic symBlockChunksTac]
def evalSymBlockChunks : Tactic := fun stx => withRef stx <| withMainContext do
  let (offs, kv?) ← match stx with
    | `(tactic| sym_block_chunks [ $[$ns:num],* ] ($k:ident := $v:term)) => Pure.pure (ns, some (k, v))
    | `(tactic| sym_block_chunks [ $[$ns:num],* ]) => Pure.pure (ns, none)
    | _ => throwUnsupportedSyntax
  let latchMode ← match kv? with
    | some (k, v) =>
      if k.getId.toString == "latch" then BlockChunkImpl.parseLatchTerm v
      else throwErrorAt k "unknown `sym_block_chunks` option `{k.getId}`: expected `latch`"
    | none => Pure.pure .auto
  let g ← getMainGoal
  let g' ← BlockChunkImpl.symCutsCore "sym_block_chunks" g (offs.map (·.getNat)) latchMode
  replaceMainGoal [g']

end Carbon

end
