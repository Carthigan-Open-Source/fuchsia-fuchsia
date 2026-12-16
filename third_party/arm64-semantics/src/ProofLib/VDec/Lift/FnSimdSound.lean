/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnAluSound
import ProofLib.VDec.Lift.LeafAluSound

/-!
# Function-Level General Pair Memory & AdvSIMD/NEON Soundness (`VDec.Lift.FnSimdSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - General non-private-slot 64-bit pair load/store soundness:
    `liftFnLdpGen_sound`, `liftFnStpGen_sound`.
  - Caller-saved NEON/AdvSIMD soundness:
    `liftFnLdrSimdGen_sound`, `liftFnInst_ldrSimd_sound`, `liftFnInst_fmovGprVec_sound`,
    `liftFnInst_simdImmShift_sound`, `liftFnInst_simdInsDup_sound`,
    `liftFnInst_simdThreeSame_sound`, `liftFnInst_simdTwoRegMisc_sound`,
    `liftFnInst_simdAcrossLanes_sound`, `liftFnInst_simdPermute_sound`,
    `liftFnInst_simdExt_sound`, `liftFnInst_simdTbl_sound`,
    `liftFnInst_simdThreeDiff_sound`, `liftFnInst_simdDupScalar_sound`,
    `liftFnInst_simdAddpScalar_sound`, `liftFnInst_simdShlScalar_sound`,
    `liftFnInst_simdPmull_sound`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Pure SIMD Equivalence Bridges (`evalDup8b`, `evalUmaxv8b`, `evalSimdMoviImm?`) -/

private theorem bv128_max_comm (a b : BitVec 128) :
    (if BitVec.ult a b then b else a) = (if BitVec.ult b a then a else b) := by
  by_cases h1 : BitVec.ult a b
  · have h2 : ¬BitVec.ult b a := by
      simp only [BitVec.ult_iff_toNat_lt] at h1 ⊢; omega
    simp [h1, h2]
  · by_cases h2 : BitVec.ult b a
    · simp [h1, h2]
    · simp only [BitVec.ult_iff_toNat_lt] at h1 h2
      have heq : a = b := BitVec.eq_of_toNat_eq (by omega)
      simp [heq]

private theorem bv128_max_assoc (a b c : BitVec 128) :
    (if BitVec.ult (if BitVec.ult a b then b else a) c then c
      else (if BitVec.ult a b then b else a)) =
    (if BitVec.ult a (if BitVec.ult b c then c else b) then (if BitVec.ult b c then c else b)
      else a) := by
  simp only [BitVec.ult_iff_toNat_lt]
  by_cases hab : a.toNat < b.toNat <;>
    by_cases hbc : b.toNat < c.toNat <;>
    by_cases hac : a.toNat < c.toNat <;>
    simp only [hab, hbc, hac, ↓reduceIte]
  all_goals
    first
    | rfl
    | omega
    | (apply BitVec.eq_of_toNat_eq; omega)

private theorem bv128_max_zero_left (a : BitVec 128) :
    (if BitVec.ult 0#128 a then a else 0#128) = a := by
  by_cases h : BitVec.ult 0#128 a = true
  · simp [h]
  · simp only [BitVec.ult_iff_toNat_lt, BitVec.toNat_ofNat, Nat.zero_mod] at h
    have ha : a = 0#128 := BitVec.eq_of_toNat_eq (by simp only [BitVec.toNat_ofNat, Nat.zero_mod]; omega)
    simp [ha]

private theorem evalUmaxv8b_eq_simdUmaxvVal (vn : BitVec 128) :
    evalUmaxv8b vn = simdUmaxvVal 8 8 0xff#128 vn := by
  let l (i : Nat) : BitVec 128 := (vn >>> (i * 8)) &&& 0xff#128
  let m (a b : BitVec 128) : BitVec 128 := if BitVec.ult a b then b else a
  have hL : evalUmaxv8b vn =
      m (m (m (m (m (m (m (m 0#128 (l 7)) (l 6)) (l 5)) (l 4)) (l 3)) (l 2)) (l 1)) (l 0) := rfl
  have hR : simdUmaxvVal 8 8 0xff#128 vn =
      m (m (m (m (m (m (m (m 0#128 (l 0)) (l 1)) (l 2)) (l 3)) (l 4)) (l 5)) (l 6)) (l 7) := by
    let body : Nat → BitVec 128 → Id (ForInStep (BitVec 128)) := fun i cur =>
      if cur.ult (vn >>> (i * 8) &&& 0xff#128) = true then
        Pure.pure (ForInStep.yield (vn >>> (i * 8) &&& 0xff#128))
      else
        Pure.pure (ForInStep.yield cur)
    have hstep : ∀ (i : Nat) (is : List Nat) (cur : BitVec 128),
        forIn (m := Id) (i :: is) cur body =
        forIn (m := Id) is (m cur (l i)) body := by
      intro i is cur
      simp only [List.forIn_cons, body, Pure.pure, bind, m, l]
      by_cases h : cur.ult (vn >>> (i * 8) &&& 0xff#128) = true <;> simp [h]
    have hrun : simdUmaxvVal 8 8 0xff#128 vn =
        Id.run (forIn (m := Id) [0, 1, 2, 3, 4, 5, 6, 7] 0#128 body) := by
      simp only [simdUmaxvVal, Std.Legacy.Range.forIn_eq_forIn_range',
        show ([:8] : Std.Legacy.Range).size = 8 from rfl,
        List.range'_succ, List.range'_zero, Id.run, Pure.pure, bind, body]
    rw [hrun, hstep, hstep, hstep, hstep, hstep, hstep, hstep, hstep]
    rfl
  rw [hL, hR]
  have hz : ∀ x, m 0#128 x = x := bv128_max_zero_left
  have hc : ∀ x y, m x y = m y x := bv128_max_comm
  have ha : ∀ x y z, m (m x y) z = m x (m y z) := bv128_max_assoc
  rw [hz, hz]
  calc
    m (m (m (m (m (m (m (l 7) (l 6)) (l 5)) (l 4)) (l 3)) (l 2)) (l 1)) (l 0)
      = m (l 0) (m (m (m (m (m (m (l 7) (l 6)) (l 5)) (l 4)) (l 3)) (l 2)) (l 1)) := hc _ _
    _ = m (l 0) (m (l 1) (m (m (m (m (m (l 7) (l 6)) (l 5)) (l 4)) (l 3)) (l 2))) := by rw [hc _ (l 1)]
    _ = m (m (l 0) (l 1)) (m (l 2) (m (m (m (m (l 7) (l 6)) (l 5)) (l 4)) (l 3))) := by rw [← ha, hc _ (l 2)]
    _ = m (m (m (l 0) (l 1)) (l 2)) (m (l 3) (m (m (m (l 7) (l 6)) (l 5)) (l 4))) := by rw [← ha, hc _ (l 3)]
    _ = m (m (m (m (l 0) (l 1)) (l 2)) (l 3)) (m (l 4) (m (m (l 7) (l 6)) (l 5))) := by rw [← ha, hc _ (l 4)]
    _ = m (m (m (m (m (l 0) (l 1)) (l 2)) (l 3)) (l 4)) (m (l 5) (m (l 7) (l 6))) := by rw [← ha, hc _ (l 5)]
    _ = m (m (m (m (m (m (l 0) (l 1)) (l 2)) (l 3)) (l 4)) (l 5)) (m (l 6) (l 7)) := by rw [← ha, hc (l 7) (l 6)]
    _ = m (m (m (m (m (m (m (l 0) (l 1)) (l 2)) (l 3)) (l 4)) (l 5)) (l 6)) (l 7) := by rw [← ha]

private theorem evalDup8b_eq_mapSimdLanes (v : BitVec 64) :
    evalDup8b (v.truncate 32) =
      mapSimdLanes false 8 0#128 (fun _ => (v.zeroExtend 128) &&& 0xff#128) := by
  have hb_eq : ((v.truncate 32).truncate 8).zeroExtend 128 = (v.zeroExtend 128) &&& 0xff#128 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_and, BitVec.getLsbD_setWidth,
      BitVec.getLsbD_ofNat, hi, decide_true, Bool.true_and]
    by_cases h8 : i < 8
    · have h32 : i < 32 := by omega
      have h64 : i < 64 := by omega
      have hmask : Nat.testBit 255 i = true := by revert i h8; decide
      simp [h8, h32, h64, hmask]
    · have hmask : Nat.testBit 255 i = false := by
        rw [Nat.testBit_eq_decide_div_mod_eq]
        have hdiv : 255 / 2 ^ i = 0 := Nat.div_eq_of_lt (by
          have : 2 ^ 8 ≤ 2 ^ i := Nat.pow_le_pow_right (by decide) (by omega)
          omega)
        simp [hdiv]
      simp [h8, hmask]
  have hmask_idem : ∀ (b : BitVec 8), (b.zeroExtend 128) &&& 0xff#128 = b.zeroExtend 128 := by
    intro b; apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_setWidth, BitVec.getLsbD_ofNat, hi,
      decide_true, Bool.true_and]
    by_cases h8 : i < 8
    · have hmask : Nat.testBit 255 i = true := by revert i h8; decide
      simp [h8, hmask]
    · have hge : b.getLsbD i = false := by
        simp only [BitVec.getLsbD]
        exact Nat.testBit_lt_two_pow
          (Nat.lt_of_lt_of_le b.isLt (Nat.pow_le_pow_right (by decide) (by omega)))
      simp [hge]
  have h_for_byte : ∀ (b : BitVec 8),
      let b128 := b.zeroExtend 128
      evalDup8bAux 8 b128 0#128 =
        ((((((((0#128 ||| (b128 <<< 0)) ||| (b128 <<< 8)) ||| (b128 <<< 16)) |||
          (b128 <<< 24)) ||| (b128 <<< 32)) ||| (b128 <<< 40)) |||
          (b128 <<< 48)) ||| (b128 <<< 56)) := by
    intro b
    dsimp only
    let x (k : Nat) : BitVec 128 := (b.zeroExtend 128) <<< k
    have hL : evalDup8bAux 8 (b.zeroExtend 128) 0#128 =
        (((((((0#128 ||| x 56) ||| x 48) ||| x 40) ||| x 32) ||| x 24) ||| x 16) ||| x 8) ||| x 0 := rfl
    rw [hL]
    simp only [BitVec.zero_or]
    have hc : ∀ (u w : BitVec 128), u ||| w = w ||| u := BitVec.or_comm
    have ha : ∀ (u w z : BitVec 128), (u ||| w) ||| z = u ||| (w ||| z) := BitVec.or_assoc
    calc
      ((((((x 56 ||| x 48) ||| x 40) ||| x 32) ||| x 24) ||| x 16) ||| x 8) ||| x 0
        = x 0 ||| ((((((x 56 ||| x 48) ||| x 40) ||| x 32) ||| x 24) ||| x 16) ||| x 8) := hc _ _
      _ = x 0 ||| (x 8 ||| (((((x 56 ||| x 48) ||| x 40) ||| x 32) ||| x 24) ||| x 16)) := by rw [hc _ (x 8)]
      _ = (x 0 ||| x 8) ||| (x 16 ||| ((((x 56 ||| x 48) ||| x 40) ||| x 32) ||| x 24)) := by rw [← ha, hc _ (x 16)]
      _ = ((x 0 ||| x 8) ||| x 16) ||| (x 24 ||| (((x 56 ||| x 48) ||| x 40) ||| x 32)) := by rw [← ha, hc _ (x 24)]
      _ = (((x 0 ||| x 8) ||| x 16) ||| x 24) ||| (x 32 ||| ((x 56 ||| x 48) ||| x 40)) := by rw [← ha, hc _ (x 32)]
      _ = ((((x 0 ||| x 8) ||| x 16) ||| x 24) ||| x 32) ||| (x 40 ||| (x 56 ||| x 48)) := by rw [← ha, hc _ (x 40)]
      _ = (((((x 0 ||| x 8) ||| x 16) ||| x 24) ||| x 32) ||| x 40) ||| (x 48 ||| x 56) := by rw [← ha, hc (x 56) (x 48)]
      _ = ((((((x 0 ||| x 8) ||| x 16) ||| x 24) ||| x 32) ||| x 40) ||| x 48) ||| x 56 := by rw [← ha]
  unfold evalDup8b
  have hm : mapSimdLanes false 8 0#128 (fun _ => (v.zeroExtend 128) &&& 0xff#128) =
      let e := ((v.zeroExtend 128) &&& 0xff#128) &&& 0xff#128
      ((((((((0#128 ||| (e <<< 0)) ||| (e <<< 8)) ||| (e <<< 16)) |||
        (e <<< 24)) ||| (e <<< 32)) ||| (e <<< 40)) |||
        (e <<< 48)) ||| (e <<< 56)) := by
    simp only [mapSimdLanes, Bool.false_eq_true, ↓reduceIte,
      show (64 / 8 : Nat) = 8 from rfl,
      show ((1#128 <<< 8) - 1#128 : BitVec 128) = 0xff#128 from rfl,
      Std.Legacy.Range.forIn_eq_forIn_range',
      show ([:8] : Std.Legacy.Range).size = 8 from rfl,
      List.range'_succ, List.range'_zero, List.forIn_cons, List.forIn_nil,
      Id.run, Pure.pure, bind]
  rw [hm, ← hb_eq, hmask_idem]
  exact h_for_byte ((v.truncate 32).truncate 8)

private theorem evalSimdMoviImm?_sound {pc : BitVec 64} {q op : Bool} {immh : BitVec 4}
    {immb : BitVec 3} {opc : BitVec 5} {rn rd : VReg} {rb : MachineRegs} {c128 : BitVec 128}
    (h : evalSimdMoviImm? q op immh immb opc rn = some c128) :
    evalSimdImmShiftPure? pc q op immh immb opc rn rd rb =
      some (pc + 4#64, rb.writeVReg128 rd c128) := by
  simp only [evalSimdMoviImm?] at h
  simp only [evalSimdImmShiftPure?]
  by_cases h0 : (immh == 0#4) = true
  · have hne0 : (immh != 0#4) = false := by simp [bne, h0]
    simp only [h0, ↓reduceIte]
    by_cases ho : opc.getLsbD 0 = true
    · simp [hne0, ho] at h
    · have hof : opc.getLsbD 0 = false := Bool.eq_false_iff.mpr ho
      simp only [hne0, hof, Bool.or_self, Bool.false_eq_true, ↓reduceIte] at h ⊢
      by_cases c1 : (!op && opc.extractLsb' 1 4 == 0b1110#4) = true
      · simp only [ite_eq_left_of_eq_true _ _ (eq_true c1)] at h ⊢; cases h; rfl
      · simp only [ite_eq_right_of_eq_false _ _ (eq_false c1)] at h ⊢
        by_cases c2 : (op && opc.extractLsb' 1 4 == 0b1110#4) = true
        · simp only [ite_eq_left_of_eq_true _ _ (eq_true c2)] at h ⊢; cases h; rfl
        · simp only [ite_eq_right_of_eq_false _ _ (eq_false c2)] at h ⊢
          by_cases c3 : (!op && (opc.extractLsb' 1 4 &&& 0b1001#4) == 0b0000#4) = true
          · simp only [ite_eq_left_of_eq_true _ _ (eq_true c3)] at h ⊢; cases h; rfl
          · simp only [ite_eq_right_of_eq_false _ _ (eq_false c3)] at h ⊢
            by_cases c4 : (!op && (opc.extractLsb' 1 4 &&& 0b1101#4) == 0b1000#4) = true
            · simp only [ite_eq_left_of_eq_true _ _ (eq_true c4)] at h ⊢; cases h; rfl
            · simp only [ite_eq_right_of_eq_false _ _ (eq_false c4)] at h ⊢
              by_cases c5 : (!op && ((opc.extractLsb' 1 4 &&& 0b1110#4) == 0b1100#4 || opc.extractLsb' 1 4 == 0b1111#4)) = true
              · simp only [ite_eq_left_of_eq_true _ _ (eq_true c5)] at h
                cases h
                simp only [liftSimdResult?, evalSimdModImmExt, hof, Bool.false_eq_true, ↓reduceIte]
                have hc5' : (!op &&
                    ((opc.extractLsb' 1 4 &&& 0b1001#4) == 0b0000#4 ||
                     (opc.extractLsb' 1 4 &&& 0b1101#4) == 0b1000#4 ||
                     (opc.extractLsb' 1 4 &&& 0b1110#4) == 0b1100#4 ||
                     opc.extractLsb' 1 4 == 0b1110#4 ||
                     opc.extractLsb' 1 4 == 0b1111#4)) = true := by
                  simp only [Bool.and_eq_true, Bool.or_eq_true] at c5 ⊢
                  rcases c5 with ⟨h1, h2 | h2⟩
                  · exact ⟨h1, .inl (.inl (.inr h2))⟩
                  · exact ⟨h1, .inr h2⟩
                simp only [hc5', ↓reduceIte]
              · simp only [ite_eq_right_of_eq_false _ _ (eq_false c5)] at h
                by_cases c6 : (op && ((opc.extractLsb' 1 4 &&& 0b1001#4) == 0b0000#4 ||
                    (opc.extractLsb' 1 4 &&& 0b1101#4) == 0b1000#4 ||
                    (opc.extractLsb' 1 4 &&& 0b1110#4) == 0b1100#4)) = true
                · simp only [ite_eq_left_of_eq_true _ _ (eq_true c6)] at h
                  cases h
                  have hop : op = true := (Bool.and_eq_true _ _ |>.mp c6).1
                  simp only [liftSimdResult?, evalSimdModImmExt, hof, hop, Bool.not_true,
                    Bool.false_and, Bool.false_eq_true, ↓reduceIte]
                  have hc6' : ((opc.extractLsb' 1 4 &&& 0b1001#4) == 0b0000#4 ||
                      (opc.extractLsb' 1 4 &&& 0b1101#4) == 0b1000#4 ||
                      (opc.extractLsb' 1 4 &&& 0b1110#4) == 0b1100#4) = true :=
                    (Bool.and_eq_true _ _ |>.mp c6).2
                  simp only [Bool.true_and, hc6', ↓reduceIte]
                · simp only [ite_eq_right_of_eq_false _ _ (eq_false c6)] at h
                  by_cases c7 : (op && opc.extractLsb' 1 4 == 0b1111#4 && q) = true
                  · simp only [ite_eq_left_of_eq_true _ _ (eq_true c7)] at h
                    cases h
                    simp only [Bool.and_eq_true, beq_iff_eq] at c7
                    obtain ⟨⟨hop, hcm⟩, hq⟩ := c7
                    simp only [liftSimdResult?, evalSimdModImmExt, hof, hop, hcm, hq,
                      Bool.not_true, Bool.false_and, Bool.true_and, Bool.false_eq_true,
                      show ((0b1111#4 &&& 0b1001#4) == 0b0000#4) = false from rfl,
                      show ((0b1111#4 &&& 0b1101#4) == 0b1000#4) = false from rfl,
                      show ((0b1111#4 &&& 0b1110#4) == 0b1100#4) = false from rfl,
                      show ((0b1111#4 &&& 0b1001#4) == 0b0001#4) = false from rfl,
                      show ((0b1111#4 &&& 0b1101#4) == 0b1001#4) = false from rfl,
                      show (0b1111#4 == 0b1110#4) = false from rfl,
                      beq_self_eq_true, Bool.or_self, ↓reduceIte]
                  · simp only [ite_eq_right_of_eq_false _ _ (eq_false c7)] at h; cases h
  · have hne0 : (immh != 0#4) = true := by simp [bne, Bool.eq_false_iff.mpr h0]
    simp [hne0] at h

/-! ## 2. General Non-Private-Slot `ldp` / `stp` Soundness -/

private theorem word64OfBytesLE_append_zero (bs1 bs2 : List (BitVec 8)) (h1 : bs1.length = 8) :
    word64OfBytesLE (bs1 ++ bs2) 0 = word64OfBytesLE bs1 0 := by
  unfold word64OfBytesLE word32OfBytesLE
  have hget : ∀ k, k < 8 → (bs1 ++ bs2).getD k 0#8 = bs1.getD k 0#8 := by
    intro k hk
    simp only [List.getD_eq_getElem?_getD, List.getElem?_append_left (by omega : k < bs1.length)]
  simp only [Nat.zero_add, hget 0 (by decide), hget 1 (by decide), hget 2 (by decide),
    hget 3 (by decide), hget 4 (by decide), hget 5 (by decide), hget 6 (by decide),
    hget 7 (by decide)]

private theorem word64OfBytesLE_append_eight (bs1 bs2 : List (BitVec 8)) (h1 : bs1.length = 8) :
    word64OfBytesLE (bs1 ++ bs2) 8 = word64OfBytesLE bs2 0 := by
  unfold word64OfBytesLE word32OfBytesLE
  have hget : ∀ k, (bs1 ++ bs2).getD (8 + k) 0#8 = bs2.getD k 0#8 := by
    intro k
    simp only [List.getD_eq_getElem?_getD, List.getElem?_append_right (by omega : bs1.length ≤ 8 + k),
      h1, Nat.add_sub_cancel_left]
  change ((((bs1 ++ bs2).getD (8 + 7) 0#8 ++ (bs1 ++ bs2).getD (8 + 6) 0#8) ++
            (bs1 ++ bs2).getD (8 + 5) 0#8) ++ (bs1 ++ bs2).getD (8 + 4) 0#8) ++
         ((((bs1 ++ bs2).getD (8 + 3) 0#8 ++ (bs1 ++ bs2).getD (8 + 2) 0#8) ++
            (bs1 ++ bs2).getD (8 + 1) 0#8) ++ (bs1 ++ bs2).getD (8 + 0) 0#8) =
         (((bs2.getD 7 0#8 ++ bs2.getD 6 0#8) ++ bs2.getD 5 0#8) ++ bs2.getD 4 0#8) ++
         (((bs2.getD 3 0#8 ++ bs2.getD 2 0#8) ++ bs2.getD 1 0#8) ++ bs2.getD 0 0#8)
  rw [hget 7, hget 6, hget 5, hget 4, hget 3, hget 2, hget 1, hget 0]

theorem liftFnLdpGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt1 rt2 : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldp .W64 false rt1 rt2 addr, reloc := .none } = true)
    (hlift : liftFnLdpGen lay st rt1 rt2 addr = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnLdpGen at hlift
  by_cases heq : (rt1 == rt2) = true
  · simp [heq] at hlift
  · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
    cases ha_m : liftFnAddrMode lay st addr with
    | none => simp [ha_m] at hlift
    | some p =>
      rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
      have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
      let loadOp : Op := .loadPair64 (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushPairOp loadOp).2
      have hstep3 : ∃ st3 : FnLiftState,
          wb?.elim (some st2) (fun p =>
            if rt1 == p.1 || rt2 == p.1 then none
            else st2.writeGpr p.1 (.ssa p.2 .i64)) = some st3 ∧
          (do let st4 ← st3.writeGpr rt1 (.ssa st1.nextId .i64)
              st4.writeGpr rt2 (.ssa (st1.nextId + 1) .i64)) = some st' := by
        cases wb? with
        | none => exact ⟨st2, rfl, hlift⟩
        | some wbp =>
          rcases wbp with ⟨wbReg, wbId⟩
          dsimp only [Option.elim]
          by_cases hcl : (rt1 == wbReg || rt2 == wbReg) = true
          · simp [hcl] at hlift
          · simp only [Bool.eq_false_iff.mpr hcl, Bool.false_eq_true, ↓reduceIte] at hlift ⊢
            cases hw : st2.writeGpr wbReg (.ssa wbId .i64) with
            | none => rw [hw] at hlift; cases hlift
            | some st3 => rw [hw] at hlift; exact ⟨st3, rfl, hlift⟩
      rcases hstep3 with ⟨st3, hst3, hlift_b⟩
      have hmeta3 : st3.revOps = st2.revOps ∧ st3.nextId = st2.nextId ∧ st3.slots = st2.slots := by
        cases wb? with
        | none =>
          simp only [Option.elim, Option.some.injEq] at hst3; subst hst3; exact ⟨rfl, rfl, rfl⟩
        | some wbp =>
          rcases wbp with ⟨wbReg, wbId⟩
          dsimp only [Option.elim] at hst3
          by_cases hcl : (rt1 == wbReg || rt2 == wbReg) = true
          · simp [hcl] at hst3
          · simp only [Bool.eq_false_iff.mpr hcl, Bool.false_eq_true, ↓reduceIte] at hst3
            obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hst3
            exact ⟨h1, h2, h3⟩
      cases hw1 : st3.writeGpr rt1 (.ssa st1.nextId .i64) with
      | none => simp [hw1] at hlift_b
      | some st4 =>
        have hlift' : st4.writeGpr rt2 (.ssa (st1.nextId + 1) .i64) = some st' := by
          simpa [hw1] using hlift_b
        obtain ⟨hwr1, hn1, hsl1, _, _⟩ := fnWriteGpr_meta hw1
        obtain ⟨hwr2, hn2, hsl2, _, _⟩ := fnWriteGpr_meta hlift'
        have hdeq : delta = [loadOp] ++ prA.delta :=
          List.append_cancel_right (hrev.symm.trans (by
            rw [hwr2, hwr1, hmeta3.1]; dsimp only [st2, FnLiftState.pushPairOp]; rw [prA.revOps_eq]; rfl))
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env1, hrel1, hpres01, ⟨haddr_lt, haddr_val, hwb_ok⟩, hwp1⟩ :=
          fnPureRun_exec prA prA.revOps_eq hrel hwp
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
        refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
        dsimp only [wpOpStep, loadOp] at hwp1
        rw [haddr_val] at hwp1
        dsimp only [Val.as64] at hwp1
        rcases hwp1 with ⟨dq, bs1, bs2, R, hlen1, hlen2, hent, hwp2⟩
        let v1 := word64OfBytesLE bs1 0
        let v2 := word64OfBytesLE bs2 0
        let env2 := Val.i64 v2 :: Val.i64 v1 :: env1
        have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase :=
          fnStateRel_pushPairOp hrel1 loadOp (.i64 v1) (.i64 v2)
        have hval1 : envGet env2 (toDeBruijn st2.nextId st1.nextId) = .i64 v1 := by
          dsimp only [st2, FnLiftState.pushPairOp]
          rw [envGet_cons_succ _ _ (st1.nextId + 1) st1.nextId (Nat.lt_succ_self _),
              envGet_cons_zero]
        have hval2 : envGet env2 (toDeBruijn st2.nextId (st1.nextId + 1)) = .i64 v2 := by
          dsimp only [st2, FnLiftState.pushPairOp]
          exact envGet_cons_zero _ _ _
        have hst2_n : st2.nextId = st1.nextId + 2 := rfl
        have hrb_wb : ∃ rb1,
            applyAddrWritebackPure rb (evalAddrModePure rb addr).2 = rb1 ∧
            FnStateRel pl lay rb0 st3 env2 rb1 atomBase := by
          cases hwb_e : (evalAddrModePure rb addr).2 with
          | none =>
            cases wb? with
            | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
            | none =>
              simp only [Option.elim, Option.some.injEq] at hst3; subst hst3
              exact ⟨rb, rfl, hrel2⟩
          | some wbp_m =>
            rcases wbp_m with ⟨rn_m, v_wb⟩
            cases wb? with
            | none => rw [hwb_e] at hwb_ok; cases hwb_ok
            | some wbp =>
              rcases wbp with ⟨rn, wbId⟩
              rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
              dsimp only [Option.elim] at hst3
              by_cases hcl : (rt1 == rn || rt2 == rn) = true
              · simp [hcl] at hst3
              · simp only [Bool.eq_false_iff.mpr hcl, Bool.false_eq_true, ↓reduceIte] at hst3
                have hwb_val2 : envGet env2 (toDeBruijn st2.nextId wbId) = .i64 v_wb := by
                  dsimp only [st2, FnLiftState.pushPairOp]
                  rw [envGet_cons_succ _ _ (st1.nextId + 1) wbId (Nat.lt_succ_of_lt hwb_lt),
                      envGet_cons_succ _ _ st1.nextId wbId hwb_lt, hwb_val]
                have hrel_wb := fnWriteGpr_stateRel (v := v_wb) hrel2 hst3
                  (by dsimp only [symValWf]; rw [hst2_n]; omega) hwb_val2
                exact ⟨rb.writeReg64 rn v_wb, rfl, hrel_wb⟩
        obtain ⟨rb1, hwb_eq, hrel3⟩ := hrb_wb
        have hrel4 := fnWriteGpr_stateRel (v := v1) hrel3 hw1
          (by dsimp only [symValWf]; rw [hmeta3.2.1, hst2_n]; omega)
          (by rw [hmeta3.2.1]; exact hval1)
        have hrel' := fnWriteGpr_stateRel (v := v2) hrel4 hlift'
          (by dsimp only [symValWf]; rw [hn1, hmeta3.2.1, hst2_n]; omega)
          (by rw [hn1, hmeta3.2.1]; exact hval2)
        have hpres02 : ∀ id, id < st.nextId →
            envGet env2 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
          intro id hid
          rw [hn2, hn1, hmeta3.2.1]; dsimp only [st2, FnLiftState.pushPairOp]
          have hid1 : id < st1.nextId := Nat.lt_of_lt_of_le hid prA.nextId_le
          rw [envGet_cons_succ _ _ (st1.nextId + 1) id (Nat.lt_succ_of_lt hid1),
              envGet_cons_succ _ _ st1.nextId id hid1]
          exact hpres01 id hid
        have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase := by
          rw [hsl2, hsl1, hmeta3.2.2]; dsimp only [st2, FnLiftState.pushPairOp]; rw [prA.slots_eq]
          exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
        have hsp_ok : checkMemSPAligned (.ldp .W64 false rt1 rt2 addr) rb = true :=
          fnStateRel_checkAddrSPAligned hrel addr
        let ea := (evalAddrModePure rb addr).1
        have hjoin := ptsTo_append (addr := ea) (dq := dq) (bs1 := bs1) (bs2 := bs2)
          (by rw [hlen1, hlen2]; decide)
        rw [hlen1] at hjoin
        have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
            ctx ∗ regsOwn rb ∗ ptsTo ea dq (bs1 ++ bs2) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) := by
          refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
            (sepConj_mono hpriv_mono hent)))) ?_
          rw [hjoin]
          exact Entails.of_eq (by sep_perm)
        have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldp .W64 false rt1 rt2 addr) rb = some (ea, 16) := by
          dsimp only [evalMemReadAddr?, MemWidth.bytes]; rfl
        have hlen16 : (bs1 ++ bs2).length = 16 := by simp [hlen1, hlen2]
        have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.ldp .W64 false rt1 rt2 addr) rb (bs1 ++ bs2) =
            some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
              (rb1.writeReg64 rt1 v1).writeReg64 rt2 v2) := by
          dsimp only [evalMemReadFinish?, decodeMemSizedPure, MemWidth.bytes, MachineRegs.writeReg]
          simp only [Bool.false_eq_true, ↓reduceIte]
          rw [hwb_eq, word64OfBytesLE_append_zero bs1 bs2 hlen1,
              word64OfBytesLE_append_eight bs1 bs2 hlen1, atomOff_add4]
        refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
        refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had hlen16 hfin ?_
        have hpost_rw : ctx ∗ regsOwn ((rb1.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗
            ptsTo ea dq (bs1 ++ bs2) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) ⊢
            ctx ∗ regsOwn ((rb1.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗
            StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗
            (ptsTo ea dq bs1 ∗ ptsTo (ea + 8#64) dq bs2 ∗ R) := by
          rw [hjoin]; exact Entails.of_eq (by sep_perm)
        exact Reaches.conseq hpost_rw (fun _ => Entails.rfl)
          (hcont env2 (ptsTo ea dq bs1 ∗ ptsTo (ea + 8#64) dq bs2 ∗ R) _ hrel' hwp2)

theorem liftFnStpGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt1 rt2 : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stp .W64 rt1 rt2 addr, reloc := .none } = true)
    (hlift : liftFnStpGen lay st rt1 rt2 addr = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnStpGen at hlift
  cases ha_m : liftFnAddrMode lay st addr with
  | none => simp [ha_m] at hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
    cases hr1 : st1.readReg64OrUndef lay rt1 with
    | none => simp [hr1] at hlift
    | some p1 =>
      rcases p1 with ⟨v1Id, st2⟩; simp only [hr1] at hlift
      cases hr2 : st2.readReg64OrUndef lay rt2 with
      | none => simp [hr2] at hlift
      | some p2 =>
        rcases p2 with ⟨v2Id, st3⟩; simp only [hr2] at hlift
        have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
        have pr1 := fnReadReg64OrUndef_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr1
        have pr2 := fnReadReg64OrUndef_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr2
        have pr := (prA.bind pr1).bind pr2
        let storeOp : Op := .storePair64 (toDeBruijn st3.nextId addrId)
          (toDeBruijn st3.nextId v1Id) (toDeBruijn st3.nextId v2Id)
        let st4 := st3.pushEffect storeOp
        have hwb_lift : wb?.elim (some st4) (fun p => st4.writeGpr p.1 (.ssa p.2 .i64)) = some st' := by
          cases wb? <;> exact hlift
        have hmeta : st'.revOps = storeOp :: st3.revOps ∧ st'.nextId = st3.nextId ∧ st'.slots = st3.slots := by
          cases wb? with
          | none =>
            simp only [Option.elim, Option.some.injEq] at hwb_lift; subst hwb_lift; exact ⟨rfl, rfl, rfl⟩
          | some wbp =>
            rcases wbp with ⟨wbReg, wbId⟩
            dsimp only [Option.elim] at hwb_lift
            obtain ⟨h1, h2, h3, _, _⟩ := fnWriteGpr_meta hwb_lift
            exact ⟨h1, h2, h3⟩
        have hdeq : delta = [storeOp] ++ pr.delta :=
          List.append_cancel_right (hrev.symm.trans (by rw [hmeta.1, pr.revOps_eq]; rfl))
        subst hdeq
        rw [List.reverse_append, List.append_assoc] at hwp
        obtain ⟨env3, hrel3, hpres03,
          ⟨⟨env2, ⟨⟨env1, ⟨haddr_lt, haddr_val, hwb_ok⟩, hpres12⟩, ⟨hv1_lt, hv1_val⟩⟩, hpres23⟩, ⟨hv2_lt, hv2_val⟩⟩,
          hwp3⟩ := fnPureRun_exec pr pr.revOps_eq hrel hwp
        have haddr_e3 : envGet env3 (toDeBruijn st3.nextId addrId) = .i64 (evalAddrModePure rb addr).1 := by
          rw [hpres23 addrId (Nat.lt_of_lt_of_le haddr_lt pr1.nextId_le), hpres12 addrId haddr_lt, haddr_val]
        have hv1_e3 : envGet env3 (toDeBruijn st3.nextId v1Id) = .i64 (rb.readReg64 rt1) := by
          rw [hpres23 v1Id hv1_lt, hv1_val]
        dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp3
        refine wpOps_step_reaches4 hwp3 fun P hwp3 => ?_
        dsimp only [wpOpStep, storeOp] at hwp3
        rw [haddr_e3, hv1_e3, hv2_val] at hwp3
        dsimp only [Val.as64] at hwp3
        rcases hwp3 with ⟨R, hbupd, hwp4⟩
        have hrel4 : FnStateRel pl lay rb0 st4 env3 rb atomBase :=
          ⟨hrel3.depth, hrel3.vdepth, hrel3.slots_len, hrel3.len_eq, hrel3.sp_bound, hrel3.sp_align,
           hrel3.sp_eq, hrel3.sp_range, hrel3.sp_off_align, hrel3.d_saved,
           hrel3.gpr_ok, hrel3.vreg_ok, hrel3.slots_wf, hrel3.flags_ok⟩
        have hrb_fin : ∃ rb',
            applyAddrWritebackPure rb (evalAddrModePure rb addr).2 = rb' ∧
            FnStateRel pl lay rb0 st' env3 rb' atomBase := by
          cases hwb_e : (evalAddrModePure rb addr).2 with
          | none =>
            cases wb? with
            | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
            | none =>
              simp only [Option.elim, Option.some.injEq] at hwb_lift; subst hwb_lift
              exact ⟨rb, rfl, hrel4⟩
          | some wbp_m =>
            rcases wbp_m with ⟨rn_m, v_wb⟩
            cases wb? with
            | none => rw [hwb_e] at hwb_ok; cases hwb_ok
            | some wbp =>
              rcases wbp with ⟨rn, wbId⟩
              rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
              dsimp only [Option.elim] at hwb_lift
              have hwb_lt3 : wbId < st3.nextId :=
                Nat.lt_of_lt_of_le (Nat.lt_of_lt_of_le hwb_lt pr1.nextId_le) pr2.nextId_le
              have hwb_e3 : envGet env3 (toDeBruijn st4.nextId wbId) = .i64 v_wb := by
                dsimp only [st4, FnLiftState.pushEffect]
                rw [hpres23 wbId (Nat.lt_of_lt_of_le hwb_lt pr1.nextId_le),
                    hpres12 wbId hwb_lt, hwb_val]
              have hrel_wb := fnWriteGpr_stateRel (v := v_wb) hrel4 hwb_lift
                (by dsimp only [symValWf, st4, FnLiftState.pushEffect]; exact hwb_lt3) hwb_e3
              exact ⟨rb.writeReg64 rn v_wb, rfl, hrel_wb⟩
        obtain ⟨rb', hwb_eq, hrel'⟩ := hrb_fin
        have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
            framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase := by
          rw [hmeta.2.1, hmeta.2.2, pr.slots_eq]
          exact framePrivateOwn_mono_env hpres03 hrel.slots_wf
        let ea := (evalAddrModePure rb addr).1
        have hbupd_full : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
            |==> (ctx ∗ regsOwn rb ∗ ptsToUninit ea 16 ∗
              (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
                framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase ∗ R)) := by
          refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
            (sepConj_mono hpriv_mono hbupd)))) ?_
          refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
            (bupd_frame_l _ _)))) ?_
          refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (bupd_frame_l _ _))) ?_
          refine Entails.trans (sepConj_mono_right _ (bupd_frame_l _ _)) ?_
          refine Entails.trans (bupd_frame_l _ _) (bupd_mono ?_)
          exact Entails.of_eq (by sep_perm)
        refine Reaches.bupd_left hbupd_full ?_
        have hsp_ok : checkMemSPAligned (.stp .W64 rt1 rt2 addr) rb = true :=
          fnStateRel_checkAddrSPAligned hrel addr
        have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
            (.stp .W64 rt1 rt2 addr) rb =
            some (ea, leBytes64 (rb.readReg64 rt1) ++ leBytes64 (rb.readReg64 rt2),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') := by
          dsimp only [evalMemWrite?, encodeMemSizedPure]
          rw [hwb_eq, atomOff_add4]
        refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval (by simp) ?_
        have hsplit := ptsTo_append (addr := ea) (dq := .full)
          (bs1 := leBytes64 (rb.readReg64 rt1)) (bs2 := leBytes64 (rb.readReg64 rt2)) (by simp)
        rw [length_leBytes64] at hsplit
        have hpost_rw : ctx ∗ regsOwn rb' ∗
            ptsTo ea .full (leBytes64 (rb.readReg64 rt1) ++ leBytes64 (rb.readReg64 rt2)) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
              framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase ∗ R) ⊢
            ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            framePrivateOwn pl lay rb0 env3 st'.nextId st'.slots atomBase ∗
            (ptsTo ea .full (leBytes64 (rb.readReg64 rt1)) ∗
              ptsTo (ea + 8#64) .full (leBytes64 (rb.readReg64 rt2)) ∗ R) := by
          rw [hsplit]; exact Entails.of_eq (by sep_perm)
        exact Reaches.conseq hpost_rw (fun _ => Entails.rfl)
          (hcont env3 (ptsTo ea .full (leBytes64 (rb.readReg64 rt1)) ∗
            ptsTo (ea + 8#64) .full (leBytes64 (rb.readReg64 rt2)) ∗ R) rb' hrel' hwp4)

/-! ## 3. SIMD / NEON Instruction Soundness -/

private theorem zeroExtend_64_128 {n : Nat} (hn : n ≤ 64) (x : BitVec n) :
    (x.zeroExtend 64).zeroExtend 128 = x.zeroExtend 128 := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.zeroExtend, BitVec.toNat_setWidth]
  have hlt : x.toNat < 2 ^ 64 := Nat.lt_of_lt_of_le x.isLt (Nat.pow_le_pow_right (by decide) hn)
  rw [Nat.mod_eq_of_lt hlt]

private theorem liftFnLdrSimdGen_finish {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    {st st1 st2 st' : FnLiftState} {wb? : Option (Reg × Nat)} {valId : Nat}
    {opsTail : List Op} {env env1 env2 : List Val} {rb : MachineRegs}
    {dq : Dfrac} {bs : List (BitVec 8)} {P R : SepProp}
    {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldrSimd sz vt addr, reloc := .none } = true)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase)
    (hnext01 : st.nextId ≤ st1.nextId)
    (hnext12 : st1.nextId ≤ st2.nextId)
    (hslots01 : st1.slots = st.slots)
    (hslots12 : st2.slots = st1.slots)
    (hpres01 : ∀ id, id < st.nextId →
      envGet env1 (toDeBruijn st1.nextId id) = envGet env (toDeBruijn st.nextId id))
    (hpres12 : ∀ id, id < st1.nextId →
      envGet env2 (toDeBruijn st2.nextId id) = envGet env1 (toDeBruijn st1.nextId id))
    (hwb_ok : match wb?, (evalAddrModePure rb addr).2 with
      | none, none => True
      | some (r, wbId), some (r', wbVal) =>
          r = r' ∧ r ≠ Reg.sp ∧ wbId < st1.nextId ∧
          envGet env1 (toDeBruijn st1.nextId wbId) = Val.i64 wbVal
      | _, _ => False)
    (hval_lt : valId < st2.nextId)
    (hval_at : envGet env2 (toDeBruijn st2.nextId valId) = .v128 (decodeSimdSizedPure sz bs 0))
    (hwb_tail : (do
        let st3 ← match wb? with
          | none => some st2
          | some (wbReg, wbId) => st2.writeGpr wbReg (.ssa wbId .i64)
        st3.writeVreg vt valId) = some st')
    (hlen : bs.length = sz.bytes)
    (hent : P ⊢ ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R)
    (hwp2 : wpOps callees (allocaBaseOf lay rb0.sp) opsTail env2
      (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R) k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  have hmeta : st'.nextId = st2.nextId ∧ st'.slots = st2.slots := by
    cases wb? with
    | none =>
      dsimp only [bind, Option.bind] at hwb_tail
      obtain ⟨_, h2, h3, _, _, _⟩ := fnWriteVreg_meta hwb_tail
      exact ⟨h2, h3⟩
    | some wbp =>
      rcases wbp with ⟨wbReg, wbId⟩
      dsimp only [bind, Option.bind] at hwb_tail
      cases hw1 : st2.writeGpr wbReg (.ssa wbId .i64) with
      | none => rw [hw1] at hwb_tail; cases hwb_tail
      | some st3 =>
        rw [hw1] at hwb_tail; dsimp only at hwb_tail
        obtain ⟨_, h2, h3, _, _, _⟩ := fnWriteVreg_meta hwb_tail
        obtain ⟨_, h2', h3', _, _⟩ := fnWriteGpr_meta hw1
        exact ⟨h2.trans h2', h3.trans h3'⟩
  have hpres02 : ∀ id, id < st.nextId →
      envGet env2 (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id) := by
    intro id hid
    rw [hmeta.1]
    exact (hpres12 id (Nat.lt_of_lt_of_le hid hnext01)).trans (hpres01 id hid)
  have hrb_fin : ∃ rb',
      evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.ldrSimd sz vt addr) rb bs =
        some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb') ∧
      FnStateRel pl lay rb0 st' env2 rb' atomBase := by
    cases hwb_e : (evalAddrModePure rb addr).2 with
    | none =>
      cases wb? with
      | some _ => rw [hwb_e] at hwb_ok; cases hwb_ok
      | none =>
        dsimp only [bind, Option.bind] at hwb_tail
        have hrel_f := fnWriteVreg_stateRel (val := decodeSimdSizedPure sz bs 0) hrel2 hwb_tail
          hval_lt hval_at
        refine ⟨_, ?_, hrel_f⟩
        dsimp only [evalMemReadFinish?]; rw [hwb_e]
        dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
    | some wbp_m =>
      rcases wbp_m with ⟨rn_m, v_wb⟩
      cases wb? with
      | none => rw [hwb_e] at hwb_ok; cases hwb_ok
      | some wbp =>
        rcases wbp with ⟨rn, wbId⟩
        rw [hwb_e] at hwb_ok; rcases hwb_ok with ⟨rfl, _, hwb_lt, hwb_val⟩
        dsimp only [bind, Option.bind] at hwb_tail
        cases hw1 : st2.writeGpr rn (.ssa wbId .i64) with
        | none => rw [hw1] at hwb_tail; cases hwb_tail
        | some st3 =>
          rw [hw1] at hwb_tail; dsimp only at hwb_tail
          have hwb_val2 : envGet env2 (toDeBruijn st2.nextId wbId) = .i64 v_wb :=
            (hpres12 wbId hwb_lt).trans hwb_val
          have hrel_wb := fnWriteGpr_stateRel (v := v_wb) hrel2 hw1
            (Nat.lt_of_lt_of_le hwb_lt hnext12) hwb_val2
          obtain ⟨_, hst3_n, _, _, _⟩ := fnWriteGpr_meta hw1
          have hrel_f := fnWriteVreg_stateRel (val := decodeSimdSizedPure sz bs 0) hrel_wb hwb_tail
            (by rw [hst3_n]; exact hval_lt) (by rw [hst3_n]; exact hval_at)
          refine ⟨_, ?_, hrel_f⟩
          dsimp only [evalMemReadFinish?]; rw [hwb_e]
          dsimp only [applyAddrWritebackPure]; rw [atomOff_add4]
  obtain ⟨rb', hfin, hrel'⟩ := hrb_fin
  have hpriv_mono : framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ⊢
      framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase := by
    rw [hmeta.2, hslots12, hslots01]
    exact framePrivateOwn_mono_env hpres02 hrel.slots_wf
  have hsp_ok : checkMemSPAligned (.ldrSimd sz vt addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have hpre_rw : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
      ctx ∗ regsOwn rb ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) := by
    refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _
      (sepConj_mono hpriv_mono hent)))) ?_
    exact Entails.of_eq (by sep_perm)
  refine Reaches.conseq hpre_rw (fun _ => Entails.rfl) ?_
  refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok rfl hlen hfin ?_
  refine Reaches.conseq (Entails.of_eq (show
    ctx ∗ regsOwn rb' ∗ ptsTo (evalAddrModePure rb addr).1 dq bs ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ R) =
    ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R)
    by sep_perm)) (fun _ => Entails.rfl) ?_
  exact hcont env2 (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R) rb' hrel' hwp2

private theorem liftFnLdrSimdGen_wb_revOps {st2 st' : FnLiftState}
    {wb? : Option (Reg × Nat)} {vt : VReg} {valId : Nat}
    (h : (do
        let st3 ← match wb? with
          | none => some st2
          | some (wbReg, wbId) => st2.writeGpr wbReg (.ssa wbId .i64)
        st3.writeVreg vt valId) = some st') :
    st'.revOps = st2.revOps := by
  cases wb? with
  | none =>
    dsimp only [bind, Option.bind] at h
    exact (fnWriteVreg_meta h).1
  | some wbp =>
    rcases wbp with ⟨wbReg, wbId⟩
    dsimp only [bind, Option.bind] at h
    cases hw1 : st2.writeGpr wbReg (.ssa wbId .i64) with
    | none => rw [hw1] at h; cases h
    | some st3 =>
      rw [hw1] at h; dsimp only at h
      exact (fnWriteVreg_meta h).1.trans (fnWriteGpr_meta hw1).1

private theorem liftFnLdrSimdGen_sub64 {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {mw : MemWidth} {vt : VReg} {addr : AddrMode}
    {st st1 st' : FnLiftState} {addrId : Nat} {wb? : Option (Reg × Nat)}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldrSimd sz vt addr, reloc := .none } = true)
    (ha_m : liftFnAddrMode lay st addr = some (addrId, wb?, st1))
    (hbytes : mw.bytes = sz.bytes)
    (hdec : ∀ bs, ((decodeLoadVal mw false true bs).as64).zeroExtend 128 = decodeSimdSizedPure sz bs 0)
    (hwb_tail :
      let p1 := st1.pushOp (.load mw false true (toDeBruijn st1.nextId addrId))
      let p2 := p1.2.emit1 .fmovDFrom64 p1.1
      (do
        let st3 ← match wb? with
          | none => some p2.2
          | some (wbReg, wbId) => p2.2.writeGpr wbReg (.ssa wbId .i64)
        st3.writeVreg vt p2.1) = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
  let loadOp : Op := .load mw false true (toDeBruijn st1.nextId addrId)
  let s := (st1.pushOp loadOp).2
  let fmovOp : Op := .pure .fmovDFrom64 [toDeBruijn s.nextId st1.nextId]
  let st2 := (s.emit1 .fmovDFrom64 st1.nextId).2
  have hrev' : st'.revOps = fmovOp :: loadOp :: st1.revOps :=
    liftFnLdrSimdGen_wb_revOps (st2 := st2) hwb_tail
  have hdeq : delta = [fmovOp, loadOp] ++ prA.delta :=
    List.append_cancel_right (hrev.symm.trans (by rw [hrev', prA.revOps_eq]; rfl))
  subst hdeq
  rw [List.reverse_append, List.append_assoc] at hwp
  obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_val, hwb_ok⟩, hwp1⟩ :=
    fnPureRun_exec prA prA.revOps_eq hrel hwp
  dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
  refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
  dsimp only [wpOpStep, loadOp] at hwp1
  rw [haddr_val] at hwp1
  dsimp only [Val.as64] at hwp1
  rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp1b⟩
  let v0 : Val := decodeLoadVal mw false true bs
  have hwp2 : wpOps callees (allocaBaseOf lay rb0.sp) opsTail
      (.v128 (decodeSimdSizedPure sz bs 0) :: v0 :: env1)
      (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R) k := by
    have hstep := wpOps_pure_inv hwp1b
    have hidx0 : toDeBruijn s.nextId st1.nextId = 0 := by
      dsimp only [s, FnLiftState.pushOp, toDeBruijn]; omega
    have hval_eval :
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) .fmovDFrom64
          (envGetList (v0 :: env1) [toDeBruijn s.nextId st1.nextId]) =
        .v128 (decodeSimdSizedPure sz bs 0) := by
      rw [hidx0]
      dsimp only [envGetList, envGet, List.getD, List.getElem?_cons_zero, Option.getD, evalPureOp]
      rw [hdec bs]
    change wpOps callees (allocaBaseOf lay rb0.sp) opsTail
      (evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) .fmovDFrom64
        (envGetList (v0 :: env1) [toDeBruijn s.nextId st1.nextId]) :: v0 :: env1)
      (ptsTo (evalAddrModePure rb addr).1 dq bs ∗ R) k at hstep
    rw [hval_eval] at hstep
    exact hstep
  let env2 : List Val := .v128 (decodeSimdSizedPure sz bs 0) :: v0 :: env1
  have hrel_s : FnStateRel pl lay rb0 s (v0 :: env1) rb atomBase := fnStateRel_pushOp hrel1 loadOp v0
  have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase :=
    fnStateRel_pushOp hrel_s fmovOp (.v128 (decodeSimdSizedPure sz bs 0))
  refine liftFnLdrSimdGen_finish (st1 := st1) (st2 := st2) (wb? := wb?) (valId := st1.nextId + 1)
    hctx hatom_align hchk hrel hrel2 prA.nextId_le
    (by dsimp only [st2, s, FnLiftState.emit1, FnLiftState.pushOp]; omega)
    prA.slots_eq rfl hpres01
    (fun id hid => by
      dsimp only [st2, s, FnLiftState.emit1, FnLiftState.pushOp]
      rw [envGet_cons_succ _ _ (st1.nextId + 1) id (Nat.lt_succ_of_lt hid),
          envGet_cons_succ _ _ st1.nextId id hid])
    (by revert hwb_ok; cases wb? <;> cases (evalAddrModePure rb addr).2 <;> exact id)
    (by dsimp only [st2, s, FnLiftState.emit1, FnLiftState.pushOp]; omega)
    (by dsimp only [st2, s, FnLiftState.emit1, FnLiftState.pushOp]; exact envGet_cons_zero _ _ _)
    hwb_tail (hlen.trans hbytes) hent hwp2 hcont

theorem liftFnLdrSimdGen_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldrSimd sz vt addr, reloc := .none } = true)
    (hlift : liftFnLdrSimdGen lay st sz vt addr = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnLdrSimdGen at hlift
  cases ha_m : liftFnAddrMode lay st addr with
  | none => simp [ha_m] at hlift
  | some p =>
    rcases p with ⟨addrId, wb?, st1⟩; simp only [ha_m, bind, Option.bind] at hlift
    cases sz with
    | Q128 =>
      have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
      let loadOp : Op := .loadQ (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      have hrev' : st'.revOps = loadOp :: st1.revOps :=
        liftFnLdrSimdGen_wb_revOps (st2 := st2) hlift
      have hdeq : delta = [loadOp] ++ prA.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hrev', prA.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_val, hwb_ok⟩, hwp1⟩ :=
        fnPureRun_exec prA prA.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
      refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
      dsimp only [wpOpStep, loadOp] at hwp1
      rw [haddr_val] at hwp1; dsimp only [Val.as64] at hwp1
      rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
      let val128 : BitVec 128 := word128OfBytesLE bs 0
      let env2 := Val.v128 val128 :: env1
      have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase := fnStateRel_pushOp hrel1 loadOp (.v128 val128)
      exact liftFnLdrSimdGen_finish (st1 := st1) (st2 := st2) (wb? := wb?) (valId := st1.nextId)
        hctx hatom_align hchk hrel hrel2 prA.nextId_le (Nat.le_succ _) prA.slots_eq rfl hpres01
        (fun id hid => envGet_cons_succ _ env1 st1.nextId id hid)
        (by revert hwb_ok; cases wb? <;> cases (evalAddrModePure rb addr).2 <;> exact id)
        (Nat.lt_succ_self _) (envGet_cons_zero _ _ _) hlift hlen hent hwp2 hcont
    | D64 =>
      have prA := liftFnAddrMode_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid ha_m
      let loadOp : Op := .loadD (toDeBruijn st1.nextId addrId)
      let st2 := (st1.pushOp loadOp).2
      have hrev' : st'.revOps = loadOp :: st1.revOps :=
        liftFnLdrSimdGen_wb_revOps (st2 := st2) hlift
      have hdeq : delta = [loadOp] ++ prA.delta :=
        List.append_cancel_right (hrev.symm.trans (by rw [hrev', prA.revOps_eq]; rfl))
      subst hdeq
      rw [List.reverse_append, List.append_assoc] at hwp
      obtain ⟨env1, hrel1, hpres01, ⟨_, haddr_val, hwb_ok⟩, hwp1⟩ :=
        fnPureRun_exec prA prA.revOps_eq hrel hwp
      dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp1
      refine wpOps_step_reaches4 hwp1 fun P hwp1 => ?_
      dsimp only [wpOpStep, loadOp] at hwp1
      rw [haddr_val] at hwp1; dsimp only [Val.as64] at hwp1
      rcases hwp1 with ⟨dq, bs, R, hlen, hent, hwp2⟩
      let val128 : BitVec 128 := (word64OfBytesLE bs 0).zeroExtend 128
      let env2 := Val.v128 val128 :: env1
      have hrel2 : FnStateRel pl lay rb0 st2 env2 rb atomBase := fnStateRel_pushOp hrel1 loadOp (.v128 val128)
      exact liftFnLdrSimdGen_finish (st1 := st1) (st2 := st2) (wb? := wb?) (valId := st1.nextId)
        hctx hatom_align hchk hrel hrel2 prA.nextId_le (Nat.le_succ _) prA.slots_eq rfl hpres01
        (fun id hid => envGet_cons_succ _ env1 st1.nextId id hid)
        (by revert hwb_ok; cases wb? <;> cases (evalAddrModePure rb addr).2 <;> exact id)
        (Nat.lt_succ_self _) (envGet_cons_zero _ _ _) hlift hlen hent hwp2 hcont
    | S32 =>
      exact liftFnLdrSimdGen_sub64 (mw := .W32) hvalid hctx hatom_align hchk ha_m rfl
        (fun bs => zeroExtend_64_128 (by decide) (word32OfBytesLE bs 0))
        hlift hrev hrel hwp hcont
    | H16 =>
      exact liftFnLdrSimdGen_sub64 (mw := .H16) hvalid hctx hatom_align hchk ha_m rfl
        (fun bs => zeroExtend_64_128 (by decide) (word16OfBytesLE bs 0))
        hlift hrev hrel hwp hcont
    | B8 =>
      exact liftFnLdrSimdGen_sub64 (mw := .B8) hvalid hctx hatom_align hchk ha_m rfl
        (fun bs => by
          dsimp only [decodeLoadVal, Val.as64, decodeSimdSizedPure]
          rw [show bs.headD 0#8 = bs.getD 0 0#8 by cases bs <;> rfl]
          exact zeroExtend_64_128 (by decide) (bs.getD 0 0#8))
        hlift hrev hrel hwp hcont

theorem liftFnInst_ldrSimd_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldrSimd sz vt addr, reloc := .none } = true)
    (hlift : liftFnLdrSimdGen lay st sz vt addr = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post :=
  liftFnLdrSimdGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont

/-! ## 3. Generic AdvSIMD / NEON Pure Equivalence & Saturation Bridges -/

private theorem fnStateRel_orFpsr {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {st : FnLiftState} {env : List Val} {rb : MachineRegs} {atomBase : BitVec 64}
    {flags : BitVec 32}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase) :
    FnStateRel pl lay rb0 st env (rb.orFpsr flags) atomBase :=
  ⟨hrel.depth, hrel.vdepth, hrel.slots_len, hrel.len_eq, hrel.sp_bound, hrel.sp_align,
   hrel.sp_eq, hrel.sp_range, hrel.sp_off_align, hrel.d_saved, hrel.gpr_ok, hrel.vreg_ok,
   hrel.slots_wf, hrel.flags_ok⟩

private theorem liftSimdSatResult?_ok_exists (pc : BitVec 64) (rb : MachineRegs) (rd : VReg)
    (res : BitVec 128) (satFlags : Option (BitVec 32)) :
    ∃ rb', liftSimdSatResult? pc rb rd (.ok res) satFlags = some (pc + 4#64, rb') ∧
      (∀ {pl lay rb0 st env atomBase},
        FnStateRel pl lay rb0 st env (rb.writeVReg128 rd res) atomBase →
        FnStateRel pl lay rb0 st env rb' atomBase) := by
  cases satFlags with
  | none => exact ⟨rb.writeVReg128 rd res, rfl, fun h => h⟩
  | some flags => exact ⟨(rb.writeVReg128 rd res).orFpsr flags, rfl, fun h => fnStateRel_orFpsr h⟩

private theorem envGetList_map_toDeBruijn_cons (v : Val) (env : List Val) (n : Nat) :
    ∀ (ids : List Nat), (∀ id ∈ ids, id < n) →
      envGetList env (ids.map (toDeBruijn n)) =
        ids.map (fun id => envGet (v :: env) (toDeBruijn (n + 1) id))
  | [], _ => rfl
  | x :: xs, hlt => by
    dsimp only [List.map, envGetList]
    congr 1
    · exact (envGet_cons_succ v env n x (hlt x (by simp))).symm
    · exact envGetList_map_toDeBruijn_cons v env n xs (fun id hid => hlt id (by simp [hid]))

private def fnEmitMany_run {pl : LinkPlacement} (lay : FrameLayout) (callees : CalleeEnv)
    (rb0 : MachineRegs) (st : FnLiftState) (rb : MachineRegs) (op : PureOp) (ids : List Nat) :
    FnPureRun pl lay callees rb0 st (emitMany st op ids).2 rb (fun env' =>
      (emitMany st op ids).1 < (emitMany st op ids).2.nextId ∧
      ∀ (vals : List Val),
        ids.map (fun id => envGet env' (toDeBruijn (emitMany st op ids).2.nextId id)) = vals →
        (∀ id ∈ ids, id < st.nextId) →
        envGet env' (toDeBruijn (emitMany st op ids).2.nextId (emitMany st op ids).1) =
          evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) op vals) where
  delta := [.pure op (ids.map (toDeBruijn st.nextId))]
  revOps_eq := rfl
  nextId_le := Nat.le_succ _
  spOff_eq := rfl
  slots_eq := rfl
  run := fun env P rest k hrel hwp => by
    dsimp only [List.reverse, List.reverseAux, List.cons_append, List.nil_append] at hwp
    have hwp' := wpOps_pure_inv hwp
    refine ⟨_ :: env, fnStateRel_pushOp hrel _ _,
      fun id hlt => envGet_cons_succ _ env st.nextId id hlt,
      ⟨Nat.lt_succ_self _, fun vals hvals hlt => ?_⟩, hwp'⟩
    dsimp only [emitMany, FnLiftState.pushOp] at hvals ⊢
    rw [envGet_cons_zero]
    rw [envGetList_map_toDeBruijn_cons _ env st.nextId ids hlt, hvals]

private theorem bv128_shr64_truncate64_eq_extractLsb' (v : BitVec 128) :
    (v >>> 64).truncate 64 = v.extractLsb' 64 64 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.truncate_eq_setWidth, BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight,
    BitVec.getLsbD_extractLsb', hi, decide_true, Bool.true_and, Nat.add_comm]

private theorem bv128_insertHi64_eq_append (vd : BitVec 128) (hi64 : BitVec 64) :
    (vd &&& 0xffffffffffffffff#128) ||| (hi64.zeroExtend 128 <<< 64) = hi64 ++ vd.truncate 64 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft,
    BitVec.getLsbD_setWidth, BitVec.getLsbD_append, BitVec.truncate_eq_setWidth,
    BitVec.getLsbD_ofNat, hi, decide_true, Bool.true_and]
  by_cases h64 : i < 64
  · have hmask : Nat.testBit 0xffffffffffffffff i = true := by revert i h64; decide
    simp [h64, hmask]
  · have hsub : i - 64 < 64 := by omega
    have hsub128 : i - 64 < 128 := by omega
    have hmask : Nat.testBit 0xffffffffffffffff i = false := by
      rw [Nat.testBit_eq_decide_div_mod_eq]
      have hdiv : 0xffffffffffffffff / 2 ^ i = 0 := Nat.div_eq_of_lt (by
        have : 2 ^ 64 ≤ 2 ^ i := Nat.pow_le_pow_right (by decide) (by omega)
        omega)
      simp [hdiv]
    simp [h64, hsub, hsub128, hmask]

private theorem cmode_rmw_disjoint (cmode : BitVec 4)
    (h : ((cmode &&& 0b1001#4) == 0b0001#4 || (cmode &&& 0b1101#4) == 0b1001#4) = true) :
    (cmode == 0b1110#4) = false ∧
    ((cmode &&& 0b1001#4) == 0b0000#4) = false ∧
    ((cmode &&& 0b1101#4) == 0b1000#4) = false ∧
    ((cmode &&& 0b1110#4) == 0b1100#4) = false ∧
    (cmode == 0b1111#4) = false := by
  revert cmode h; decide

private theorem evalSimdModImmRmw_pure_eq (pc : BitVec 64) (q op : Bool) (immb : BitVec 3)
    (opc : BitVec 5) (rn rd : VReg) (rb : MachineRegs)
    (hval : validSimdModImmRmw opc = true) :
    evalSimdImmShiftPure? pc q op 0#4 immb opc rn rd rb =
      some (pc + 4#64, rb.writeVReg128 rd (evalSimdModImmRmwVal q op immb opc rn (rb.readVReg128 rd))) := by
  unfold validSimdModImmRmw at hval
  simp only [Bool.and_eq_true, Bool.not_eq_true'] at hval
  obtain ⟨ho2, hcm⟩ := hval
  obtain ⟨h1, h2, h3, h4, h5⟩ := cmode_rmw_disjoint (opc.extractLsb' 1 4) hcm
  unfold evalSimdImmShiftPure? evalSimdModImmRmwVal
  simp only [beq_self_eq_true, ↓reduceIte, ho2, Bool.false_eq_true, h1, h2, h3, Bool.and_false,
    liftSimdResult?, evalSimdModImmExt, h4, h5, Bool.or_self]
  cases op <;> simp [hcm]

private theorem evalSimdImmShiftNonZeroExt_ok_of_valid (q op : Bool) (immh : BitVec 4)
    (immb : BitVec 3) (opc : BitVec 5) (vn vd vd0 : BitVec 128)
    (hval : validSimdImmShift q op immh opc = true)
    (hvd : simdImmShiftIsRmw q op opc = true → vd0 = vd)
    (hskip1 : ¬(!op && opc == 0b01010#5 && !(immh.getLsbD 3 && !q)) = true)
    (hskip2 : ¬(op && opc == 0b10100#5 && !immh.getLsbD 3) = true)
    (hskip3 : ¬(op && opc == 0b00000#5 && !(immh.getLsbD 3 && !q)) = true)
    (hskip4 : ¬(op && (opc == 0b01000#5 || opc == 0b01010#5) && !(immh.getLsbD 3 && !q)) = true)
    (hskip5 : ¬((opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5 || opc == 0b00110#5) &&
        !(immh.getLsbD 3 && !q)) = true)
    (hskip6 : ¬(!op && (opc == 0b10000#5 || opc == 0b10001#5) && !immh.getLsbD 3) = true)
    (hskip7 : ¬(!op && opc == 0b10100#5 && !immh.getLsbD 3) = true) :
    ∃ res, evalSimdImmShiftNonZeroExt q op immh immb opc vd vn = .ok res ∧
      evalSimdImmShiftNonZeroExt q op immh immb opc vd0 vn = .ok res := by
  unfold validSimdImmShift at hval
  by_cases h0 : (immh == 0#4) = true
  · simp [h0] at hval
  · simp only [Bool.eq_false_iff.mpr h0, Bool.false_eq_true, ↓reduceIte] at hval
    have h2' : ¬(opc == 0b10100#5 && !immh.getLsbD 3) = true := by
      intro hc; cases op
      · exact hskip7 (by simpa using hc)
      · exact hskip2 (by simpa using hc)
    simp only [Bool.eq_false_iff.mpr hskip1, Bool.eq_false_iff.mpr h2',
      Bool.eq_false_iff.mpr hskip4, Bool.eq_false_iff.mpr hskip5, Bool.false_eq_true, ↓reduceIte] at hval
    unfold evalSimdImmShiftNonZeroExt
    simp only [Bool.eq_false_iff.mpr hskip5, Bool.false_eq_true, ↓reduceIte]
    by_cases c1 : (op && opc == 0b01100#5 && !(immh.getLsbD 3 && !q)) = true
    · simp only [c1, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
    · simp only [Bool.eq_false_iff.mpr c1, Bool.false_eq_true, ↓reduceIte] at hval ⊢
      by_cases c2 : (opc == 0b01110#5 && !(immh.getLsbD 3 && !q)) = true
      · simp only [c2, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
      · simp only [Bool.eq_false_iff.mpr c2, Bool.false_eq_true, ↓reduceIte] at hval ⊢
        by_cases c3 : ((opc == 0b10000#5 || opc == 0b10001#5) && !immh.getLsbD 3) = true
        · simp only [c3, ↓reduceIte]
          cases q with
          | false => exact ⟨_, rfl, rfl⟩
          | true =>
            have hrmw : simdImmShiftIsRmw true op opc = true := by
              unfold simdImmShiftIsRmw
              simp only [Bool.and_eq_true, Bool.or_eq_true] at c3 ⊢
              rcases c3.1 with h | h <;> simp [h]
            rw [hvd hrmw]; exact ⟨_, rfl, rfl⟩
        · simp only [Bool.eq_false_iff.mpr c3, Bool.false_eq_true, ↓reduceIte]
          by_cases c4 : ((opc == 0b10010#5 || opc == 0b10011#5) && !immh.getLsbD 3) = true
          · simp only [c4, ↓reduceIte]
            cases q with
            | false => exact ⟨_, rfl, rfl⟩
            | true =>
              have hrmw : simdImmShiftIsRmw true op opc = true := by
                unfold simdImmShiftIsRmw
                simp only [Bool.and_eq_true, Bool.or_eq_true] at c4 ⊢
                rcases c4.1 with h | h <;> simp [h]
              rw [hvd hrmw]; exact ⟨_, rfl, rfl⟩
          · by_cases hc : ((opc == 0b10000#5 || opc == 0b10001#5 || opc == 0b10010#5 || opc == 0b10011#5) &&
                !immh.getLsbD 3) = true
            · simp only [Bool.and_eq_true, Bool.or_eq_true] at hc c3 c4
              rcases hc with ⟨((h | h) | h) | h, him⟩
              · exact absurd ⟨.inl h, him⟩ c3
              · exact absurd ⟨.inr h, him⟩ c3
              · exact absurd ⟨.inl h, him⟩ c4
              · exact absurd ⟨.inr h, him⟩ c4
            · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at hval

private theorem evalSimdImmShift_pure_eq (pc : BitVec 64) (q op : Bool) (immh : BitVec 4)
    (immb : BitVec 3) (opc : BitVec 5) (rn rd : VReg) (rb : MachineRegs) (vd0 : BitVec 128)
    (hval : validSimdImmShift q op immh opc = true)
    (hvd : simdImmShiftIsRmw q op opc = true → vd0 = rb.readVReg128 rd) :
    ∃ rb', evalSimdImmShiftPure? pc q op immh immb opc rn rd rb = some (pc + 4#64, rb') ∧
      (∀ {pl lay rb0 st env atomBase},
        FnStateRel pl lay rb0 st env
          (rb.writeVReg128 rd (evalSimdImmShiftVal q op immh immb opc (rb.readVReg128 rn) vd0)) atomBase →
        FnStateRel pl lay rb0 st env rb' atomBase) := by
  have hne0 : (immh == 0#4) = false := by
    by_cases h0 : (immh == 0#4) = true
    · simp [validSimdImmShift, h0] at hval
    · exact Bool.eq_false_iff.mpr h0
  unfold evalSimdImmShiftPure? evalSimdImmShiftVal
  simp only [hne0, Bool.false_eq_true, ↓reduceIte]
  by_cases c1 : (!op && opc == 0b01010#5 && !(immh.getLsbD 3 && !q)) = true
  · simp only [c1, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c1, Bool.false_eq_true, ↓reduceIte]
  by_cases c2 : (op && opc == 0b10100#5 && !immh.getLsbD 3) = true
  · simp only [c2, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c2, Bool.false_eq_true, ↓reduceIte]
  by_cases c3 : (op && opc == 0b00000#5 && !(immh.getLsbD 3 && !q)) = true
  · simp only [c3, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c3, Bool.false_eq_true, ↓reduceIte]
  by_cases c4 : (op && (opc == 0b01000#5 || opc == 0b01010#5) && !(immh.getLsbD 3 && !q)) = true
  · simp only [c4, ↓reduceIte]
    have hrmw : simdImmShiftIsRmw q op opc = true := by
      unfold simdImmShiftIsRmw
      simp only [Bool.and_eq_true] at c4; simp [c4.1.1, c4.1.2]
    rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c4, Bool.false_eq_true, ↓reduceIte]
  by_cases c5 : ((opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5 || opc == 0b00110#5) &&
      !(immh.getLsbD 3 && !q)) = true
  · simp only [c5, ↓reduceIte]
    by_cases hacc : (opc == 0b00010#5 || opc == 0b00110#5) = true
    · have hrmw : simdImmShiftIsRmw q op opc = true := by
        unfold simdImmShiftIsRmw; simp [hacc]
      rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
    · simp only [Bool.eq_false_iff.mpr hacc, Bool.false_eq_true, ↓reduceIte]
      exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c5, Bool.false_eq_true, ↓reduceIte]
  by_cases c6 : (!op && (opc == 0b10000#5 || opc == 0b10001#5) && !immh.getLsbD 3) = true
  · simp only [c6, ↓reduceIte]
    cases q with
    | false => exact ⟨_, rfl, fun h => h⟩
    | true =>
      have hrmw : simdImmShiftIsRmw true op opc = true := by
        unfold simdImmShiftIsRmw
        simp only [Bool.and_eq_true, Bool.or_eq_true] at c6 ⊢
        rcases c6.1.2 with h | h <;> simp [h]
      rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c6, Bool.false_eq_true, ↓reduceIte]
  by_cases c7 : (!op && opc == 0b10100#5 && !immh.getLsbD 3) = true
  · simp only [c7, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c7, Bool.false_eq_true, ↓reduceIte]
  obtain ⟨res, hok1, hok2⟩ := evalSimdImmShiftNonZeroExt_ok_of_valid q op immh immb opc
    (rb.readVReg128 rn) (rb.readVReg128 rd) vd0 hval hvd c1 c2 c3 c4 c5 c6 c7
  rw [hok1, hok2]
  exact liftSimdSatResult?_ok_exists pc rb rd res _

private theorem evalSimdThreeSameExt_ok_of_valid (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
    (vn vm vd vd0 : BitVec 128)
    (hval : validSimdThreeSame q u size opc = true)
    (hvd : simdThreeSameIsRmw u size opc = true → vd0 = vd)
    (hskip0 : ¬(opc == 0b00011#5) = true)
    (hskip1 : ¬(opc == 0b10000#5) = true)
    (hskip2 : ¬(opc == 0b10001#5) = true)
    (hskip3 : ¬(opc == 0b00111#5) = true)
    (hskip4 : ¬(opc == 0b00110#5) = true)
    (hskip5 : ¬(opc == 0b01000#5) = true)
    (hskip6 : ¬(!u && opc == 0b10111#5) = true)
    (hskip7 : ¬(opc == 0b10010#5 && size != 0b11#2) = true)
    (hskip8 : ¬(opc == 0b10011#5 && !u && size != 0b11#2) = true)
    (hskip9 : ¬(opc == 0b10011#5 && u && size == 0b00#2) = true) :
    ∃ res, evalSimdThreeSameExt q u size opc vd vn vm = .ok res ∧
      evalSimdThreeSameExt q u size opc vd0 vn vm = .ok res := by
  unfold validSimdThreeSame at hval
  have hbad : (size == 0b11#2 && !q) = false := by
    by_cases hb : (size == 0b11#2 && !q) = true
    · simp [Bool.eq_false_iff.mpr hskip0, hb] at hval
    · exact Bool.eq_false_iff.mpr hb
  simp only [Bool.eq_false_iff.mpr hskip0, hbad, Bool.eq_false_iff.mpr hskip1,
    Bool.eq_false_iff.mpr hskip2, Bool.eq_false_iff.mpr hskip3, Bool.eq_false_iff.mpr hskip4,
    Bool.eq_false_iff.mpr hskip5, Bool.eq_false_iff.mpr hskip6, Bool.eq_false_iff.mpr hskip7,
    Bool.eq_false_iff.mpr hskip8, Bool.eq_false_iff.mpr hskip9, Bool.or_self,
    Bool.false_eq_true, ↓reduceIte] at hval
  unfold evalSimdThreeSameExt
  simp only [Bool.eq_false_iff.mpr hskip0, Bool.false_and, hbad, Bool.not_false,
    Bool.and_true, Bool.true_and, Bool.eq_false_iff.mpr hskip7, Bool.eq_false_iff.mpr hskip8,
    Bool.eq_false_iff.mpr hskip9, Bool.false_eq_true, ↓reduceIte]
  by_cases c1 : ((opc == 0b00000#5 || opc == 0b00010#5 || opc == 0b00100#5) && size != 0b11#2) = true
  · simp only [c1, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c1, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c2 : (opc == 0b00001#5 || opc == 0b00101#5) = true
  · simp only [c2, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c2, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c3 : (opc == 0b01001#5 || opc == 0b01010#5 || opc == 0b01011#5) = true
  · simp only [c3, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c3, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c4 : ((opc == 0b01100#5 || opc == 0b01101#5) && size != 0b11#2) = true
  · simp only [c4, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c4, Bool.false_eq_true, ↓reduceIte]
  by_cases c5 : ((opc == 0b01110#5 || opc == 0b01111#5) && size != 0b11#2) = true
  · simp only [c5, ↓reduceIte]
    by_cases hacc : (opc == 0b01111#5) = true
    · have hrmw : simdThreeSameIsRmw u size opc = true := by
        unfold simdThreeSameIsRmw
        simp only [Bool.and_eq_true] at c5; simp [hacc, c5.2]
      rw [hvd hrmw]; exact ⟨_, rfl, rfl⟩
    · simp only [Bool.eq_false_iff.mpr hacc, Bool.false_eq_true, ↓reduceIte]
      exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c5, Bool.false_eq_true, ↓reduceIte]
  have hc45 : ((opc == 0b01100#5 || opc == 0b01101#5 || opc == 0b01110#5 || opc == 0b01111#5) &&
      size != 0b11#2) = false := by
    by_cases h : ((opc == 0b01100#5 || opc == 0b01101#5 || opc == 0b01110#5 || opc == 0b01111#5) &&
        size != 0b11#2) = true
    · simp only [Bool.and_eq_true, Bool.or_eq_true] at h c4 c5
      rcases h with ⟨((a | a) | a) | a, hs⟩
      · exact absurd ⟨.inl a, hs⟩ c4
      · exact absurd ⟨.inr a, hs⟩ c4
      · exact absurd ⟨.inl a, hs⟩ c5
      · exact absurd ⟨.inr a, hs⟩ c5
    · exact Bool.eq_false_iff.mpr h
  simp only [hc45, Bool.false_eq_true, ↓reduceIte] at hval
  by_cases c6 : ((opc == 0b10100#5 || opc == 0b10101#5) && size != 0b11#2) = true
  · simp only [c6, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c6, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c7 : (opc == 0b10110#5 && (size == 0b01#2 || size == 0b10#2)) = true
  · simp only [c7, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp [c7] at hval

private theorem evalSimdThreeSame_pure_eq (pc : BitVec 64) (q u : Bool) (size : BitVec 2)
    (rm : VReg) (opc : BitVec 5) (rn rd : VReg) (rb : MachineRegs) (vd0 : BitVec 128)
    (hval : validSimdThreeSame q u size opc = true)
    (hvd : simdThreeSameIsRmw u size opc = true → vd0 = rb.readVReg128 rd) :
    ∃ rb', evalSimdThreeSamePure? pc q u size rm opc rn rd rb = some (pc + 4#64, rb') ∧
      (∀ {pl lay rb0 st env atomBase},
        FnStateRel pl lay rb0 st env
          (rb.writeVReg128 rd (evalSimdThreeSameVal q u size opc (rb.readVReg128 rn) (rb.readVReg128 rm) vd0)) atomBase →
        FnStateRel pl lay rb0 st env rb' atomBase) := by
  unfold evalSimdThreeSamePure? evalSimdThreeSameVal
  by_cases c0 : (opc == 0b00011#5) = true
  · simp only [c0, ↓reduceIte]
    cases u with
    | false =>
      have hs : size = 0#2 ∨ size = 1#2 ∨ size = 2#2 ∨ size = 3#2 := by bv_omega
      rcases hs with rfl | rfl | rfl | rfl <;> exact ⟨_, rfl, fun h => h⟩
    | true =>
      have hs : size = 0#2 ∨ size = 1#2 ∨ size = 2#2 ∨ size = 3#2 := by bv_omega
      rcases hs with rfl | rfl | rfl | rfl
      · exact ⟨_, rfl, fun h => h⟩
      · have hrmw : simdThreeSameIsRmw true 1#2 opc = true := by unfold simdThreeSameIsRmw; simp [c0]
        rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
      · have hrmw : simdThreeSameIsRmw true 2#2 opc = true := by unfold simdThreeSameIsRmw; simp [c0]
        rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
      · have hrmw : simdThreeSameIsRmw true 3#2 opc = true := by unfold simdThreeSameIsRmw; simp [c0]
        rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c0, Bool.false_eq_true, ↓reduceIte]
  have hbad : (size == 0b11#2 && !q) = false := by
    by_cases hb : (size == 0b11#2 && !q) = true
    · simp [validSimdThreeSame, Bool.eq_false_iff.mpr c0, hb] at hval
    · exact Bool.eq_false_iff.mpr hb
  simp only [hbad, Bool.false_eq_true, ↓reduceIte]
  by_cases c1 : (opc == 0b10000#5) = true
  · simp only [c1, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c1, Bool.false_eq_true, ↓reduceIte]
  by_cases c2 : (opc == 0b10001#5) = true
  · simp only [c2, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c2, Bool.false_eq_true, ↓reduceIte]
  by_cases c3 : (opc == 0b00111#5) = true
  · simp only [c3, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c3, Bool.false_eq_true, ↓reduceIte]
  by_cases c4 : (opc == 0b00110#5) = true
  · simp only [c4, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c4, Bool.false_eq_true, ↓reduceIte]
  by_cases c5 : (opc == 0b01000#5) = true
  · simp only [c5, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c5, Bool.false_eq_true, ↓reduceIte]
  by_cases c6 : (!u && opc == 0b10111#5) = true
  · simp only [c6, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c6, Bool.false_eq_true, ↓reduceIte]
  by_cases c7 : (opc == 0b10010#5 && size != 0b11#2) = true
  · simp only [c7, ↓reduceIte]
    have hrmw : simdThreeSameIsRmw u size opc = true := by unfold simdThreeSameIsRmw; simp [c7]
    rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c7, Bool.false_eq_true, ↓reduceIte]
  by_cases c8 : (opc == 0b10011#5 && !u && size != 0b11#2) = true
  · simp only [c8, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c8, Bool.false_eq_true, ↓reduceIte]
  by_cases c9 : (opc == 0b10011#5 && u && size == 0b00#2) = true
  · simp only [c9, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr c9, Bool.false_eq_true, ↓reduceIte]
  obtain ⟨res, hok1, hok2⟩ := evalSimdThreeSameExt_ok_of_valid q u size opc
    (rb.readVReg128 rn) (rb.readVReg128 rm) (rb.readVReg128 rd) vd0 hval hvd
    c0 c1 c2 c3 c4 c5 c6 c7 c8 c9
  rw [hok1, hok2]
  exact liftSimdSatResult?_ok_exists pc rb rd res _

private theorem evalSimdTwoRegMiscExt_ok_of_valid (q u : Bool) (size : BitVec 2) (opc : BitVec 5)
    (vn vd vd0 : BitVec 128)
    (hval : validSimdTwoRegMisc q u size opc = true)
    (hvd : simdTwoRegMiscIsRmw q size opc = true → vd0 = vd)
    (hs1 : ¬(!u && opc == 0b00000#5 && size != 0b11#2) = true)
    (hs2 : ¬(u && opc == 0b00000#5 && decide (size.toNat < 2)) = true)
    (hs3 : ¬(!u && opc == 0b01000#5 && !(size == 0b11#2 && !q)) = true)
    (hs4 : ¬(u && opc == 0b01000#5 && !(size == 0b11#2 && !q)) = true)
    (hs5 : ¬(!u && opc == 0b01001#5 && !(size == 0b11#2 && !q)) = true)
    (hs6 : ¬(u && opc == 0b01001#5 && !(size == 0b11#2 && !q)) = true)
    (hs7 : ¬(!u && opc == 0b01010#5 && !(size == 0b11#2 && !q)) = true)
    (hs8 : ¬(u && opc == 0b00101#5 && size == 0b00#2) = true)
    (hs9 : ¬(!u && opc == 0b00101#5 && size == 0b00#2) = true)
    (hs10 : ¬(!u && opc == 0b00001#5 && size == 0b00#2) = true)
    (hs11 : ¬(!u && opc == 0b10010#5 && size != 0b11#2) = true)
    (hs12 : ¬(u && opc == 0b10011#5 && size != 0b11#2) = true) :
    ∃ res, evalSimdTwoRegMiscExt q u size opc vd vn = .ok res ∧
      evalSimdTwoRegMiscExt q u size opc vd0 vn = .ok res := by
  unfold validSimdTwoRegMisc at hval
  have h05 : (opc == 0b00101#5 && size == 0b00#2) = false := by
    by_cases h : (opc == 0b00101#5 && size == 0b00#2) = true
    · cases u
      · exact absurd (by simpa using h) hs9
      · exact absurd (by simpa using h) hs8
    · exact Bool.eq_false_iff.mpr h
  have h08 : (opc == 0b01000#5 && !(size == 0b11#2 && !q)) = false := by
    by_cases h : (opc == 0b01000#5 && !(size == 0b11#2 && !q)) = true
    · cases u
      · exact absurd (by simpa using h) hs3
      · exact absurd (by simpa using h) hs4
    · exact Bool.eq_false_iff.mpr h
  have h09 : (opc == 0b01001#5 && !(size == 0b11#2 && !q)) = false := by
    by_cases h : (opc == 0b01001#5 && !(size == 0b11#2 && !q)) = true
    · cases u
      · exact absurd (by simpa using h) hs5
      · exact absurd (by simpa using h) hs6
    · exact Bool.eq_false_iff.mpr h
  simp only [Bool.eq_false_iff.mpr hs1, Bool.eq_false_iff.mpr hs2, Bool.eq_false_iff.mpr hs10,
    h05, Bool.eq_false_iff.mpr hs7, Bool.eq_false_iff.mpr hs12, Bool.false_eq_true, ↓reduceIte] at hval
  unfold evalSimdTwoRegMiscExt
  simp only [Bool.eq_false_iff.mpr hs10, Bool.eq_false_iff.mpr hs12, Bool.false_eq_true, ↓reduceIte]
  by_cases c1 : ((opc == 0b00010#5 || opc == 0b00110#5) && size != 0b11#2) = true
  · simp only [c1, ↓reduceIte]
    by_cases hacc : (opc == 0b00110#5) = true
    · have hrmw : simdTwoRegMiscIsRmw q size opc = true := by
        unfold simdTwoRegMiscIsRmw; simp only [Bool.and_eq_true] at c1; simp [hacc, c1.2]
      rw [hvd hrmw]; exact ⟨_, rfl, rfl⟩
    · simp only [Bool.eq_false_iff.mpr hacc, Bool.false_eq_true, ↓reduceIte]
      exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c1, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c2 : (opc == 0b00011#5 && !(size == 0b11#2 && !q)) = true
  · simp only [c2, ↓reduceIte]
    have hrmw : simdTwoRegMiscIsRmw q size opc = true := by unfold simdTwoRegMiscIsRmw; rw [c2]; simp
    rw [hvd hrmw]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c2, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c3 : (opc == 0b00100#5 && size != 0b11#2) = true
  · simp only [c3, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c3, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c4 : (u && opc == 0b00101#5 && size == 0b01#2) = true
  · simp only [c4, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c4, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c5 : (opc == 0b00111#5 && !(size == 0b11#2 && !q)) = true
  · simp only [c5, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c5, Bool.false_eq_true, ↓reduceIte]
  by_cases c6 : (opc == 0b01011#5 && !(size == 0b11#2 && !q)) = true
  · simp only [c6, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c6, Bool.false_eq_true, ↓reduceIte]
  have hc56 : ((opc == 0b00111#5 || opc == 0b01000#5 || opc == 0b01001#5 || opc == 0b01011#5) &&
      !(size == 0b11#2 && !q)) = false := by
    by_cases h : ((opc == 0b00111#5 || opc == 0b01000#5 || opc == 0b01001#5 || opc == 0b01011#5) &&
        !(size == 0b11#2 && !q)) = true
    · simp only [Bool.and_eq_true, Bool.or_eq_true] at h
      rcases h with ⟨((a | a) | a) | a, hs⟩
      · exact absurd (by simp [a, hs]) c5
      · exact absurd (by simp [a, hs]) (Bool.eq_false_iff.mp h08)
      · exact absurd (by simp [a, hs]) (Bool.eq_false_iff.mp h09)
      · exact absurd (by simp [a, hs]) c6
    · exact Bool.eq_false_iff.mpr h
  simp only [hc56, Bool.false_eq_true, ↓reduceIte] at hval
  by_cases c7 : (opc == 0b01111#5 && size.getLsbD 1 && !(size == 0b11#2 && !q)) = true
  · simp only [c7, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c7, Bool.false_eq_true, ↓reduceIte] at hval ⊢
  by_cases c8 : (opc == 0b10010#5 && size != 0b11#2) = true
  · simp only [c8, ↓reduceIte]
    cases q with
    | false => exact ⟨_, rfl, rfl⟩
    | true =>
      have hrmw : simdTwoRegMiscIsRmw true size opc = true := by
        unfold simdTwoRegMiscIsRmw; simp only [Bool.and_eq_true] at c8; simp [c8.1, c8.2]
      rw [hvd hrmw]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c8, Bool.false_eq_true, ↓reduceIte]
  by_cases c9 : (opc == 0b10100#5 && size != 0b11#2) = true
  · simp only [c9, ↓reduceIte]
    cases q with
    | false => exact ⟨_, rfl, rfl⟩
    | true =>
      have hrmw : simdTwoRegMiscIsRmw true size opc = true := by
        unfold simdTwoRegMiscIsRmw; simp only [Bool.and_eq_true] at c9; simp [c9.1, c9.2]
      rw [hvd hrmw]; exact ⟨_, rfl, rfl⟩
  simp only [Bool.eq_false_iff.mpr c9, Bool.false_eq_true, ↓reduceIte]
  have hc89 : ((opc == 0b10010#5 || opc == 0b10100#5) && size != 0b11#2) = false := by
    by_cases h : ((opc == 0b10010#5 || opc == 0b10100#5) && size != 0b11#2) = true
    · simp only [Bool.and_eq_true, Bool.or_eq_true] at h
      rcases h with ⟨a | a, hs⟩
      · exact absurd (by simp [a, hs]) c8
      · exact absurd (by simp [a, hs]) c9
    · exact Bool.eq_false_iff.mpr h
  simp only [hc89, Bool.false_eq_true, ↓reduceIte] at hval
  by_cases c10 : (opc == 0b11100#5 && size == 0b10#2) = true
  · simp only [c10, ↓reduceIte]; exact ⟨_, rfl, rfl⟩
  simp [c10] at hval

private theorem evalSimdTwoRegMisc_pure_eq (pc : BitVec 64) (q u : Bool) (size : BitVec 2)
    (opc : BitVec 5) (rn rd : VReg) (rb : MachineRegs) (vd0 : BitVec 128)
    (hval : validSimdTwoRegMisc q u size opc = true)
    (hvd : simdTwoRegMiscIsRmw q size opc = true → vd0 = rb.readVReg128 rd) :
    ∃ rb', evalSimdTwoRegMiscPure? pc q u size opc rn rd rb = some (pc + 4#64, rb') ∧
      (∀ {pl lay rb0 st env atomBase},
        FnStateRel pl lay rb0 st env
          (rb.writeVReg128 rd (evalSimdTwoRegMiscVal q u size opc (rb.readVReg128 rn) vd0)) atomBase →
        FnStateRel pl lay rb0 st env rb' atomBase) := by
  unfold evalSimdTwoRegMiscPure? evalSimdTwoRegMiscVal
  by_cases s1 : (!u && opc == 0b00000#5 && size != 0b11#2) = true
  · simp only [s1, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s1, Bool.false_eq_true, ↓reduceIte]
  by_cases s2 : (u && opc == 0b00000#5 && decide (size.toNat < 2)) = true
  · simp only [s2, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s2, Bool.false_eq_true, ↓reduceIte]
  by_cases s3 : (!u && opc == 0b01000#5 && !(size == 0b11#2 && !q)) = true
  · simp only [s3, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s3, Bool.false_eq_true, ↓reduceIte]
  by_cases s4 : (u && opc == 0b01000#5 && !(size == 0b11#2 && !q)) = true
  · simp only [s4, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s4, Bool.false_eq_true, ↓reduceIte]
  by_cases s5 : (!u && opc == 0b01001#5 && !(size == 0b11#2 && !q)) = true
  · simp only [s5, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s5, Bool.false_eq_true, ↓reduceIte]
  by_cases s6 : (u && opc == 0b01001#5 && !(size == 0b11#2 && !q)) = true
  · simp only [s6, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s6, Bool.false_eq_true, ↓reduceIte]
  by_cases s7 : (!u && opc == 0b01010#5 && !(size == 0b11#2 && !q)) = true
  · simp only [s7, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s7, Bool.false_eq_true, ↓reduceIte]
  by_cases s8 : (u && opc == 0b00101#5 && size == 0b00#2) = true
  · simp only [s8, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s8, Bool.false_eq_true, ↓reduceIte]
  by_cases s9 : (!u && opc == 0b00101#5 && size == 0b00#2) = true
  · simp only [s9, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s9, Bool.false_eq_true, ↓reduceIte]
  by_cases s10 : (!u && opc == 0b00001#5 && size == 0b00#2) = true
  · simp only [s10, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s10, Bool.false_eq_true, ↓reduceIte]
  by_cases s11 : (!u && opc == 0b10010#5 && size != 0b11#2) = true
  · simp only [s11, ↓reduceIte]
    cases q with
    | false => exact ⟨_, rfl, fun h => h⟩
    | true =>
      have hrmw : simdTwoRegMiscIsRmw true size opc = true := by
        unfold simdTwoRegMiscIsRmw; simp only [Bool.and_eq_true] at s11; simp [s11.1.2, s11.2]
      rw [hvd hrmw]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s11, Bool.false_eq_true, ↓reduceIte]
  by_cases s12 : (u && opc == 0b10011#5 && size != 0b11#2) = true
  · simp only [s12, ↓reduceIte]; exact ⟨_, rfl, fun h => h⟩
  simp only [Bool.eq_false_iff.mpr s12, Bool.false_eq_true, ↓reduceIte]
  obtain ⟨res, hok1, hok2⟩ := evalSimdTwoRegMiscExt_ok_of_valid q u size opc
    (rb.readVReg128 rn) (rb.readVReg128 rd) vd0 hval hvd
    s1 s2 s3 s4 s5 s6 s7 s8 s9 s10 s11 s12
  rw [hok1, hok2]
  exact liftSimdSatResult?_ok_exists pc rb rd res _

private theorem acrossLanes_not_fp (u : Bool) (opc : BitVec 5)
    (h : (opc == 0b00011#5 || (!u && opc == 0b11011#5) || opc == 0b01010#5 || opc == 0b11010#5) = true) :
    (opc == 0b01100#5 || opc == 0b11100#5 || opc == 0b01111#5 || opc == 0b11111#5) = false := by
  revert u opc h; decide

private theorem validSimdThreeDiffOp_not_bad (size : BitVec 2) (opcode : BitVec 4)
    (h : validSimdThreeDiffOp size opcode = true) :
    (size == 3#2 || opcode == 9#4 || opcode == 11#4 ||
      opcode == 13#4 || opcode == 14#4 || opcode == 15#4) = false := by
  revert size opcode h; decide

private theorem evalSimdAcrossLanes_pure_eq (pc : BitVec 64) (q u : Bool) (size : BitVec 2)
    (opc : BitVec 5) (rn rd : VReg) (rb : MachineRegs)
    (hval : validSimdAcrossLanes q u size opc = true) :
    evalSimdAcrossLanesPure? pc q u size opc rn rd rb =
      some (pc + 4#64, rb.writeVReg128 rd (evalSimdAcrossLanesVal q u size opc (rb.readVReg128 rn))) := by
  unfold validSimdAcrossLanes at hval
  simp only [Bool.and_eq_true, Bool.not_eq_true', bne_iff_ne] at hval
  obtain ⟨⟨hsz2, hsz3⟩, hopc⟩ := hval
  unfold evalSimdAcrossLanesPure? evalSimdAcrossLanesVal
  by_cases c1 : (u && opc == 0b01010#5 && !(size == 0b10#2 && !q) && size != 0b11#2) = true
  · simp only [c1, ↓reduceIte]; rfl
  simp only [Bool.eq_false_iff.mpr c1, Bool.false_eq_true, ↓reduceIte]
  have hfp := acrossLanes_not_fp u opc hopc
  have hbad : ((size == 0b10#2 && !q) || size == 0b11#2) = false := by
    simp [hsz2, beq_eq_false_iff_ne.mpr hsz3]
  simp only [hfp, hbad, Bool.false_eq_true, ↓reduceIte]
  by_cases c2 : (opc == 0b00011#5 || (!u && opc == 0b11011#5)) = true
  · simp only [c2, ↓reduceIte]
  simp only [Bool.eq_false_iff.mpr c2, Bool.false_eq_true, ↓reduceIte]
  have c3 : (opc == 0b01010#5 || opc == 0b11010#5) = true := by
    simp only [Bool.or_eq_true] at hopc c2 ⊢
    rcases hopc with ((h | h) | h) | h
    · exact absurd (.inl h) c2
    · exact absurd (.inr h) c2
    · exact .inl h
    · exact .inr h
  simp only [c3, ↓reduceIte]

theorem liftFnInst_fmovGprVec_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sf : Bool} {ftype rmode : BitVec 2} {opcode : BitVec 3} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .fmovGprVec sf ftype rmode opcode rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .fmovGprVec sf ftype rmode opcode rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i hc
    simp only [Bool.and_eq_true, beq_iff_eq] at hc
    obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
    cases hr : st.readVreg rn with
    | none => simp [hr] at hlift
    | some vnId =>
      simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
      obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
      have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb .fmov64FromD vnId
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
      have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
      have hrel' := fnWriteGpr_stateRel (v := rb.readVReg64 rn) hrel1 hlift hvr1 (by
        rw [symValDenotes64, hres, hvn_val]; rfl)
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
      dsimp only [evalPureInstr?, evalFmovGprVecPure?]; simp
  · split at hlift
    · rename_i _ hc
      simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
      obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
      cases hr : st.readVreg rn with
      | none => simp [hr] at hlift
      | some vnId =>
        simp only [hr, bind, Option.bind] at hlift
        obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
        obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
        have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb .fmov32FromS vnId
        obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
        have hrel' := fnWriteGpr32_stateRel (w := rb.readVReg32 rn) hrel1 hlift hvr1 (by
          rw [hres, hvn_val]; rfl)
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
        dsimp only [evalPureInstr?, evalFmovGprVecPure?]; simp
    · split at hlift
      · rename_i _ _ hc
        simp only [Bool.and_eq_true, beq_iff_eq] at hc
        obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
        cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
        | none => simp [hr] at hlift
        | some p1 =>
          rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
          obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
          have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .fmovDFrom64 rnId
          have pr := pr1.bind pr2
          obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
          have hrel' := fnWriteVreg_stateRel (val := (rb.readReg64 (Reg.fromZRBits rn)).zeroExtend 128)
            hrel2 hlift hvr2 (by rw [hres, hrnval1])
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
          dsimp only [evalPureInstr?, evalFmovGprVecPure?, MachineRegs.writeVReg64]
          simp
      · split at hlift
        · rename_i _ _ _ hc
          simp only [Bool.and_eq_true, beq_iff_eq] at hc
          obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
          cases hr : st.readVreg rn with
          | none => simp [hr] at hlift
          | some vnId =>
            simp only [hr, bind, Option.bind] at hlift
            obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
            obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
            have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb .fmov64FromHiD vnId
            obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
            have hrel' := fnWriteGpr_stateRel (v := (rb.readVReg128 rn).extractLsb' 64 64) hrel1 hlift hvr1 (by
              rw [symValDenotes64, hres, hvn_val]
              dsimp only [evalPureOp, Val.as128]
              rw [bv128_shr64_truncate64_eq_extractLsb'])
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
            dsimp only [evalPureInstr?, evalFmovGprVecPure?]; simp
        · split at hlift
          · rename_i _ _ _ _ hc
            simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
            obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
            cases hr : st.readReg32 (Reg.fromZRBits rn) with
            | none => simp [hr] at hlift
            | some p1 =>
              rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
              obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
              have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
              have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .fmovSFrom32 rnId
              have pr := pr1.bind pr2
              obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
                fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
              have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
              have hrel' := fnWriteVreg_stateRel (val := (rb.readReg32 (Reg.fromZRBits rn)).zeroExtend 128)
                hrel2 hlift hvr2 (by rw [hres, hrnval1])
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
              dsimp only [evalPureInstr?, evalFmovGprVecPure?, MachineRegs.writeVReg32]
              simp
          · split at hlift
            · rename_i _ _ _ _ _ hc
              simp only [Bool.and_eq_true, beq_iff_eq] at hc
              obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
              cases hv : st.readVreg rd with
              | none => simp [hv] at hlift
              | some vdId =>
                simp only [hv, bind, Option.bind] at hlift
                obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hv
                cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
                | none => simp [hr] at hlift
                | some p1 =>
                  rcases p1 with ⟨rnId, st1⟩; simp only [hr] at hlift
                  obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
                  have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
                  have pr2 := fnEmit2_run (pl := pl) lay callees rb0 st1 rb .fmovHiDFrom64 vdId rnId
                  have pr := pr1.bind pr2
                  obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
                    fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
                  have hvd_lt1 : vdId < st1.nextId := Nat.lt_of_lt_of_le hvd_lt pr1.nextId_le
                  have hvd_val1 : envGet env2 (toDeBruijn (st1.emit2 .fmovHiDFrom64 vdId rnId).2.nextId vdId) =
                      .v128 (rb.readVReg128 rd) := by
                    rw [hpres2 vdId hvd_lt, hvd_val]
                  have hres := hvrval2 _ _ (fun _ => hvd_val1) (fun h => hpres12 rnId h) hvd_lt1 hrn1
                  have hrel' := fnWriteVreg_stateRel
                    (val := rb.readReg64 (Reg.fromZRBits rn) ++ (rb.readVReg128 rd).truncate 64)
                    hrel2 hlift hvr2 (by
                      rw [hres, hrnval1]
                      dsimp only [evalPureOp, Val.as128, Val.as64]
                      rw [bv128_insertHi64_eq_append])
                  refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                    (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
                  dsimp only [evalPureInstr?, evalFmovGprVecPure?]; simp
            · cases hlift

theorem liftFnInst_simdImmShift_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q op : Bool} {immh : BitVec 4} {immb : BitVec 3} {opc : BitVec 5} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdImmShift q op immh immb opc rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdImmShift q op immh immb opc rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i h0
    have himmh : immh = 0#4 := beq_iff_eq.mp h0
    subst himmh
    cases hm : evalSimdMoviImm? q op 0#4 immb opc rn with
    | some c128 =>
      simp only [hm] at hlift
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr := fnEmit0_run (pl := pl) lay callees rb0 st rb (.const128 c128)
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
      have hrel' := fnWriteVreg_stateRel (val := c128) hrel1 hlift hvr1 (by simpa [evalPureOp] using hvrval1)
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
      dsimp only [evalPureInstr?]
      rw [evalSimdMoviImm?_sound hm, atomOff_add4]
    | none =>
      simp only [hm] at hlift
      split at hlift
      · rename_i hrmw
        cases hvd : st.readVreg rd with
        | none => simp [hvd] at hlift
        | some vdId =>
          simp only [hvd, bind, Option.bind] at hlift
          obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hvd
          obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdModImmRmw q op immb opc rn) vdId
          obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hres := hvrval1 _ (fun h => hpres1 vdId h) hvd_lt
          have hrel' := fnWriteVreg_stateRel
            (val := evalSimdModImmRmwVal q op immb opc rn (rb.readVReg128 rd))
            hrel1 hlift hvr1 (by rw [hres, hvd_val])
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
          dsimp only [evalPureInstr?]
          rw [evalSimdModImmRmw_pure_eq _ q op immb opc rn rd rb hrmw, atomOff_add4]
      · cases hlift
  · split at hlift
    · cases hlift
    · rename_i _ hnotv
      have hval : validSimdImmShift q op immh opc = true := by
        cases h : validSimdImmShift q op immh opc <;> simp [h] at hnotv ⊢
      split at hlift
      · rename_i hrmw
        cases hrn : st.readVreg rn with
        | none => simp [hrn] at hlift
        | some vnId =>
          cases hvd : st.readVreg rd with
          | none => simp [hrn, hvd] at hlift
          | some vdId =>
            simp only [hrn, hvd, bind, Option.bind] at hlift
            obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hrn
            obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hvd
            obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
            have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdImmShift q op immh immb opc) vnId vdId
            obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vdId h) hvn_lt hvd_lt
            have hrel_base := fnWriteVreg_stateRel
              (val := evalSimdImmShiftVal q op immh immb opc (rb.readVReg128 rn) (rb.readVReg128 rd))
              hrel1 hlift hvr1 (by rw [hres, hvn_val, hvd_val])
            obtain ⟨rb', heval, hrel_rb'⟩ := evalSimdImmShift_pure_eq
              (pl.atomAddr atom.id + BitVec.ofNat 64 off) q op immh immb opc rn rd rb (rb.readVReg128 rd)
              hval (fun _ => rfl)
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env1 rb' (hrel_rb' hrel_base) (hsl.trans pr.slots_eq)
                (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
            dsimp only [evalPureInstr?]; rw [heval, atomOff_add4]
      · rename_i hnotrmw
        cases hrn : st.readVreg rn with
        | none => simp [hrn] at hlift
        | some vnId =>
          simp only [hrn, bind, Option.bind] at hlift
          obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hrn
          obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdImmShift q op immh immb opc) vnId
          obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
          have hrel_base := fnWriteVreg_stateRel
            (val := evalSimdImmShiftVal q op immh immb opc (rb.readVReg128 rn) 0#128)
            hrel1 hlift hvr1 (by rw [hres, hvn_val])
          obtain ⟨rb', heval, hrel_rb'⟩ := evalSimdImmShift_pure_eq
            (pl.atomAddr atom.id + BitVec.ofNat 64 off) q op immh immb opc rn rd rb 0#128
            hval (fun h => absurd h hnotrmw)
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env1 rb' (hrel_rb' hrel_base) (hsl.trans pr.slots_eq)
              (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
          dsimp only [evalPureInstr?]; rw [heval, atomOff_add4]

theorem liftFnInst_simdInsDup_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q op : Bool} {imm5 : BitVec 5} {imm4 : BitVec 4} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdInsDup q op imm5 imm4 rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdInsDup q op imm5 imm4 rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i hc
    simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
    obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
    cases hr : st.readReg32 (Reg.fromZRBits rn) with
    | none => simp [hr] at hlift
    | some p1 =>
      rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr1 := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
      have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb .dup8b rnId
      have pr := pr1.bind pr2
      obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
      have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
      have hrel' := fnWriteVreg_stateRel (val := evalDup8b (rb.readReg32 (Reg.fromZRBits rn)))
        hrel2 hlift hvr2 (by rw [hres, hrnval1])
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
      dsimp only [evalPureInstr?, evalSimdInsDupPure?]
      rw [atomOff_add4]
      simp only [MachineRegs.readReg32]
      rw [evalDup8b_eq_mapSimdLanes (rb.readReg64 (Reg.fromZRBits rn))]
      rfl
  · split at hlift
    · cases hlift
    · rename_i _ hne0
      have hne0f : (imm5.extractLsb' 0 4 == 0#4) = false := Bool.eq_false_iff.mpr hne0
      split at hlift
      · rename_i hc
        cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
        | none => simp [hr] at hlift
        | some p1 =>
          rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
          obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
          have pr2 := fnEmit1_run (pl := pl) lay callees rb0 st1 rb (.simdInsDup q op imm5 imm4) rnId
          have pr := pr1.bind pr2
          obtain ⟨env2, hrel2, hpres2, ⟨⟨env1, ⟨hrn1, hrnval1⟩, hpres12⟩, ⟨hvr2, hvrval2⟩⟩, hwp2⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hres := hvrval2 _ (fun h => hpres12 rnId h) hrn1
          simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
          obtain ⟨⟨rfl, rfl⟩, hq64⟩ := hc
          have hval_res : envGet env2 (toDeBruijn (st1.emit1 (.simdInsDup q false imm5 1#4) rnId).2.nextId
              (st1.emit1 (.simdInsDup q false imm5 1#4) rnId).1) =
              .v128 (evalSimdInsDupVecVal q false imm5 1#4 ((rb.readReg64 (Reg.fromZRBits rn)).zeroExtend 128) 0#128) := by
            rw [hres, hrnval1]; rfl
          have hrel' := fnWriteVreg_stateRel
            (val := evalSimdInsDupVecVal q false imm5 1#4 ((rb.readReg64 (Reg.fromZRBits rn)).zeroExtend 128) 0#128)
            hrel2 hlift hvr2 hval_res
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env2 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres2 id hid) hwp2)
          have hq64' : ((if (imm5.extractLsb' 0 1) == 1#1 then 8
              else if (imm5.extractLsb' 0 2) == 2#2 then 16
              else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) == 64 && !q) = false := hq64
          dsimp only [evalPureInstr?, evalSimdInsDupPure?, evalSimdInsDupVecVal, simdInsDupEsize]
          rw [atomOff_add4, hne0f, hq64']
          simp
      · split at hlift
        · rename_i _ hc
          cases hr : st.readVreg rn with
          | none => simp [hr] at hlift
          | some vnId =>
            simp only [hr, bind, Option.bind] at hlift
            obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
            obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
            have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdInsDup q op imm5 imm4) vnId
            obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
            simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
            obtain ⟨⟨rfl, rfl⟩, hq64⟩ := hc
            have hval_res : envGet env1 (toDeBruijn (st.emit1 (.simdInsDup q false imm5 0#4) vnId).2.nextId
                (st.emit1 (.simdInsDup q false imm5 0#4) vnId).1) =
                .v128 (evalSimdInsDupVecVal q false imm5 0#4 (rb.readVReg128 rn) 0#128) := by
              rw [hres, hvn_val]; rfl
            have hrel' := fnWriteVreg_stateRel
              (val := evalSimdInsDupVecVal q false imm5 0#4 (rb.readVReg128 rn) 0#128)
              hrel1 hlift hvr1 hval_res
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
            have hq64' : ((if (imm5.extractLsb' 0 1) == 1#1 then 8
                else if (imm5.extractLsb' 0 2) == 2#2 then 16
                else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) == 64 && !q) = false := hq64
            dsimp only [evalPureInstr?, evalSimdInsDupPure?, evalSimdInsDupVecVal, simdInsDupEsize, simdInsDupDstIdx]
            rw [atomOff_add4, hne0f, hq64']
            simp
        · split at hlift
          · rename_i _ _ hc
            simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
            obtain ⟨⟨rfl, rfl⟩, rfl⟩ := hc
            cases hr : st.readReg64 lay (Reg.fromZRBits rn) with
            | none => simp [hr] at hlift
            | some p1 =>
              rcases p1 with ⟨rnId, st1⟩; simp only [hr, bind, Option.bind] at hlift
              cases hv : st1.readVreg rd with
              | none => simp [hv] at hlift
              | some vdId =>
                simp only [hv] at hlift
                obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
                have pr1 := fnReadReg64_run (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hvalid hr
                have pr2 := fnEmit2_run (pl := pl) lay callees rb0 st1 rb (.simdInsDup true false imm5 3#4) rnId vdId
                have hrev2 : st'.revOps = (pr2.delta ++ pr1.delta) ++ st.revOps := by
                  rw [hwr, pr2.revOps_eq, pr1.revOps_eq, List.append_assoc]
                have hdeq : delta = pr2.delta ++ pr1.delta :=
                  List.append_cancel_right (hrev.symm.trans hrev2)
                subst hdeq
                rw [List.reverse_append, List.append_assoc] at hwp
                obtain ⟨env1, hrel1, hpres01, ⟨hrn1, hrnval1⟩, hwp1⟩ :=
                  fnPureRun_exec pr1 pr1.revOps_eq hrel hwp
                obtain ⟨hvd_lt1, hvd_val1⟩ := hrel1.vreg_ok rd vdId hv
                obtain ⟨env2, hrel2, hpres12, ⟨hvr2, hvrval2⟩, hwp2⟩ :=
                  fnPureRun_exec pr2 pr2.revOps_eq hrel1 hwp1
                have hres := hvrval2 _ _ (fun h => hpres12 rnId h) (fun h => hpres12 vdId h) hrn1 hvd_lt1
                have hval_res : envGet env2 (toDeBruijn (st1.emit2 (.simdInsDup true false imm5 3#4) rnId vdId).2.nextId
                    (st1.emit2 (.simdInsDup true false imm5 3#4) rnId vdId).1) =
                    .v128 (evalSimdInsDupVecVal true false imm5 3#4 ((rb.readReg64 (Reg.fromZRBits rn)).zeroExtend 128) (rb.readVReg128 rd)) := by
                  rw [hres, hrnval1, hvd_val1]; rfl
                have hrel' := fnWriteVreg_stateRel
                  (val := evalSimdInsDupVecVal true false imm5 3#4 ((rb.readReg64 (Reg.fromZRBits rn)).zeroExtend 128) (rb.readVReg128 rd))
                  hrel2 hlift hvr2 hval_res
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                  (hcont env2 _ hrel' (hsl.trans (pr2.slots_eq.trans pr1.slots_eq)) (fun id hid => by
                    rw [hn, hpres12 id (Nat.lt_of_lt_of_le hid pr1.nextId_le), hpres01 id hid]) hwp2)
                dsimp only [evalPureInstr?, evalSimdInsDupPure?, evalSimdInsDupVecVal, simdInsDupEsize, simdInsDupDstIdx]
                rw [atomOff_add4, hne0f]
                simp
          · split at hlift
            · rename_i _ _ _ hc
              simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
              obtain ⟨⟨rfl, rfl⟩, hqsz⟩ := hc
              cases hr : st.readVreg rn with
              | none => simp [hr] at hlift
              | some vnId =>
                simp only [hr, bind, Option.bind] at hlift
                obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
                obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdInsDup q false imm5 7#4) vnId
                obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
                  fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
                have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
                have hrel' : FnStateRel pl lay rb0 st' env1
                    (rb.writeReg (if q then .W64 else .W32) (Reg.fromZRBits rd)
                      (evalSimdInsDupGprVal imm5 7#4 (rb.readVReg128 rn))) atomBase := by
                  cases q with
                  | true =>
                    simp only [↓reduceIte] at hlift ⊢
                    exact fnWriteGpr_stateRel (v := evalSimdInsDupGprVal imm5 7#4 (rb.readVReg128 rn))
                      hrel1 hlift hvr1 (by rw [symValDenotes64, hres, hvn_val]; rfl)
                  | false =>
                    simp only [Bool.false_eq_true, ↓reduceIte] at hlift ⊢
                    exact fnWriteGpr32_stateRel (w := (evalSimdInsDupGprVal imm5 7#4 (rb.readVReg128 rn)).truncate 32)
                      hrel1 hlift hvr1 (by rw [hres, hvn_val]; rfl)
                refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                  (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
                have hqsz' : (q && (if (imm5.extractLsb' 0 1) == 1#1 then 8
                    else if (imm5.extractLsb' 0 2) == 2#2 then 16
                    else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) == 64 ||
                    !q && decide ((if (imm5.extractLsb' 0 1) == 1#1 then 8
                    else if (imm5.extractLsb' 0 2) == 2#2 then 16
                    else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) < 64)) = true := hqsz
                dsimp only [evalPureInstr?, evalSimdInsDupPure?, evalSimdInsDupGprVal, simdInsDupEsize, simdInsDupDstIdx]
                rw [atomOff_add4, hne0f, hqsz']
                simp
            · split at hlift
              · rename_i _ _ _ _ hc
                simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
                obtain ⟨⟨rfl, rfl⟩, hqsz⟩ := hc
                cases hr : st.readVreg rn with
                | none => simp [hr] at hlift
                | some vnId =>
                  simp only [hr, bind, Option.bind] at hlift
                  obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
                  obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hlift
                  have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdInsDup q false imm5 5#4) vnId
                  obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
                    fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
                  have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
                  have hrel' : FnStateRel pl lay rb0 st' env1
                      (rb.writeReg (if q then .W64 else .W32) (Reg.fromZRBits rd)
                        (evalSimdInsDupGprVal imm5 5#4 (rb.readVReg128 rn))) atomBase := by
                    cases q with
                    | true =>
                      simp only [↓reduceIte] at hlift ⊢
                      exact fnWriteGpr_stateRel (v := evalSimdInsDupGprVal imm5 5#4 (rb.readVReg128 rn))
                        hrel1 hlift hvr1 (by rw [symValDenotes64, hres, hvn_val]; rfl)
                    | false =>
                      simp only [Bool.false_eq_true, ↓reduceIte] at hlift ⊢
                      exact fnWriteGpr32_stateRel (w := (evalSimdInsDupGprVal imm5 5#4 (rb.readVReg128 rn)).truncate 32)
                        hrel1 hlift hvr1 (by rw [hres, hvn_val]; rfl)
                  refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                    (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
                  have hqsz' : (q && decide ((if (imm5.extractLsb' 0 1) == 1#1 then 8
                      else if (imm5.extractLsb' 0 2) == 2#2 then 16
                      else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) < 64) ||
                      !q && decide ((if (imm5.extractLsb' 0 1) == 1#1 then 8
                      else if (imm5.extractLsb' 0 2) == 2#2 then 16
                      else if (imm5.extractLsb' 0 3) == 4#3 then 32 else 64) < 32)) = true := hqsz
                  dsimp only [evalPureInstr?, evalSimdInsDupPure?, evalSimdInsDupGprVal, simdInsDupEsize, simdInsDupDstIdx]
                  rw [atomOff_add4, hne0f, hqsz']
                  simp
              · split at hlift
                · rename_i _ _ _ _ _ hc
                  simp only [Bool.and_eq_true] at hc
                  obtain ⟨rfl, rfl⟩ := hc
                  cases hr : st.readVreg rn with
                  | none => simp [hr] at hlift
                  | some vnId =>
                    cases hv : st.readVreg rd with
                    | none => simp [hr, hv] at hlift
                    | some vdId =>
                      simp only [hr, hv, bind, Option.bind] at hlift
                      obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
                      obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hv
                      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
                      have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdInsDup true true imm5 imm4) vnId vdId
                      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
                        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
                      have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vdId h) hvn_lt hvd_lt
                      have hval_res : envGet env1 (toDeBruijn (st.emit2 (.simdInsDup true true imm5 imm4) vnId vdId).2.nextId
                          (st.emit2 (.simdInsDup true true imm5 imm4) vnId vdId).1) =
                          .v128 (evalSimdInsDupVecVal true true imm5 imm4 (rb.readVReg128 rn) (rb.readVReg128 rd)) := by
                        rw [hres, hvn_val, hvd_val]; rfl
                      have hrel' := fnWriteVreg_stateRel
                        (val := evalSimdInsDupVecVal true true imm5 imm4 (rb.readVReg128 rn) (rb.readVReg128 rd))
                        hrel1 hlift hvr1 hval_res
                      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                        (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
                      dsimp only [evalPureInstr?, evalSimdInsDupPure?, evalSimdInsDupVecVal, simdInsDupEsize, simdInsDupDstIdx]
                      rw [atomOff_add4]
                      simp [hne0f]
                · cases hlift

theorem liftFnInst_simdThreeSame_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q u : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 5} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdThreeSame q u size rm opcode rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdThreeSame q u size rm opcode rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i hc
    simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
    obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
    cases hr1 : st.readVreg rn with
    | none => simp [hr1] at hlift
    | some vnId =>
      cases hr2 : st.readVreg rm with
      | none => simp [hr1, hr2] at hlift
      | some vmId =>
        simp only [hr1, hr2, bind, Option.bind] at hlift
        obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
        obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
        obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
        have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb .cmeq8b vnId vmId
        obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h) hvn_lt hvm_lt
        have hrel' := fnWriteVreg_stateRel (val := evalCmeq8b (rb.readVReg128 rn) (rb.readVReg128 rm))
          hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val])
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
        dsimp only [evalPureInstr?, evalSimdThreeSamePure?]; rw [atomOff_add4]; rfl
  · split at hlift
    · cases hlift
    · rename_i _ hnotv
      have hval : validSimdThreeSame q u size opcode = true := by
        cases h : validSimdThreeSame q u size opcode <;> simp [h] at hnotv ⊢
      split at hlift
      · cases hr1 : st.readVreg rn with
        | none => simp [hr1] at hlift
        | some vnId =>
          cases hr2 : st.readVreg rm with
          | none => simp [hr1, hr2] at hlift
          | some vmId =>
            cases hr3 : st.readVreg rd with
            | none => simp [hr1, hr2, hr3] at hlift
            | some vdId =>
              simp only [hr1, hr2, hr3, bind, Option.bind] at hlift
              obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
              obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
              obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hr3
              obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
              have pr := fnEmit3_run (pl := pl) lay callees rb0 st rb (.simdThreeSame q u size opcode) vnId vmId vdId
              obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
                fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
              have hres := hvrval1 _ _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h)
                (fun h => hpres1 vdId h) hvn_lt hvm_lt hvd_lt
              have hrel_base := fnWriteVreg_stateRel
                (val := evalSimdThreeSameVal q u size opcode (rb.readVReg128 rn) (rb.readVReg128 rm) (rb.readVReg128 rd))
                hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val, hvd_val])
              obtain ⟨rb', heval, hrel_rb'⟩ := evalSimdThreeSame_pure_eq
                (pl.atomAddr atom.id + BitVec.ofNat 64 off) q u size rm opcode rn rd rb (rb.readVReg128 rd)
                hval (fun _ => rfl)
              refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
                (hcont env1 rb' (hrel_rb' hrel_base) (hsl.trans pr.slots_eq)
                  (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
              dsimp only [evalPureInstr?]; rw [heval, atomOff_add4]
      · rename_i hnotrmw
        cases hr1 : st.readVreg rn with
        | none => simp [hr1] at hlift
        | some vnId =>
          cases hr2 : st.readVreg rm with
          | none => simp [hr1, hr2] at hlift
          | some vmId =>
            simp only [hr1, hr2, bind, Option.bind] at hlift
            obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
            obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
            obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
            have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdThreeSame q u size opcode) vnId vmId
            obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h) hvn_lt hvm_lt
            have hrel_base := fnWriteVreg_stateRel
              (val := evalSimdThreeSameVal q u size opcode (rb.readVReg128 rn) (rb.readVReg128 rm) 0#128)
              hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val])
            obtain ⟨rb', heval, hrel_rb'⟩ := evalSimdThreeSame_pure_eq
              (pl.atomAddr atom.id + BitVec.ofNat 64 off) q u size rm opcode rn rd rb 0#128
              hval (fun h => absurd h hnotrmw)
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env1 rb' (hrel_rb' hrel_base) (hsl.trans pr.slots_eq)
                (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
            dsimp only [evalPureInstr?]; rw [heval, atomOff_add4]

theorem liftFnInst_simdTwoRegMisc_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q u : Bool} {size : BitVec 2} {opcode : BitVec 5} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdTwoRegMisc q u size opcode rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdTwoRegMisc q u size opcode rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i hc
    simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
    obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
    cases hr : st.readVreg rn with
    | none => simp [hr] at hlift
    | some vnId =>
      simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb .cmltZero8b vnId
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
      have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
      have hrel' := fnWriteVreg_stateRel (val := evalCmltZero8b (rb.readVReg128 rn))
        hrel1 hlift hvr1 (by rw [hres, hvn_val])
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
      dsimp only [evalPureInstr?, evalSimdTwoRegMiscPure?]; rw [atomOff_add4]; rfl
  · split at hlift
    · cases hlift
    · rename_i _ hnotv
      have hval : validSimdTwoRegMisc q u size opcode = true := by
        cases h : validSimdTwoRegMisc q u size opcode <;> simp [h] at hnotv ⊢
      split at hlift
      · cases hr1 : st.readVreg rn with
        | none => simp [hr1] at hlift
        | some vnId =>
          cases hr2 : st.readVreg rd with
          | none => simp [hr1, hr2] at hlift
          | some vdId =>
            simp only [hr1, hr2, bind, Option.bind] at hlift
            obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
            obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hr2
            obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
            have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdTwoRegMisc q u size opcode) vnId vdId
            obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vdId h) hvn_lt hvd_lt
            have hrel_base := fnWriteVreg_stateRel
              (val := evalSimdTwoRegMiscVal q u size opcode (rb.readVReg128 rn) (rb.readVReg128 rd))
              hrel1 hlift hvr1 (by rw [hres, hvn_val, hvd_val])
            obtain ⟨rb', heval, hrel_rb'⟩ := evalSimdTwoRegMisc_pure_eq
              (pl.atomAddr atom.id + BitVec.ofNat 64 off) q u size opcode rn rd rb (rb.readVReg128 rd)
              hval (fun _ => rfl)
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env1 rb' (hrel_rb' hrel_base) (hsl.trans pr.slots_eq)
                (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
            dsimp only [evalPureInstr?]; rw [heval, atomOff_add4]
      · rename_i hnotrmw
        cases hr1 : st.readVreg rn with
        | none => simp [hr1] at hlift
        | some vnId =>
          simp only [hr1, bind, Option.bind] at hlift
          obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
          obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdTwoRegMisc q u size opcode) vnId
          obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
          have hrel_base := fnWriteVreg_stateRel
            (val := evalSimdTwoRegMiscVal q u size opcode (rb.readVReg128 rn) 0#128)
            hrel1 hlift hvr1 (by rw [hres, hvn_val])
          obtain ⟨rb', heval, hrel_rb'⟩ := evalSimdTwoRegMisc_pure_eq
            (pl.atomAddr atom.id + BitVec.ofNat 64 off) q u size opcode rn rd rb 0#128
            hval (fun h => absurd h hnotrmw)
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env1 rb' (hrel_rb' hrel_base) (hsl.trans pr.slots_eq)
              (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
          dsimp only [evalPureInstr?]; rw [heval, atomOff_add4]

theorem liftFnInst_simdAcrossLanes_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q u : Bool} {size : BitVec 2} {opcode : BitVec 5} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdAcrossLanes q u size opcode rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdAcrossLanes q u size opcode rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · rename_i hc
    simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hc
    obtain ⟨⟨⟨rfl, rfl⟩, rfl⟩, rfl⟩ := hc
    cases hr : st.readVreg rn with
    | none => simp [hr] at hlift
    | some vnId =>
      simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb .umaxv8b vnId
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
      have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
      have hrel' := fnWriteVreg_stateRel (val := evalUmaxv8b (rb.readVReg128 rn))
        hrel1 hlift hvr1 (by rw [hres, hvn_val])
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
      dsimp only [evalPureInstr?, evalSimdAcrossLanesPure?]
      rw [atomOff_add4, evalUmaxv8b_eq_simdUmaxvVal]; rfl
  · split at hlift
    · cases hlift
    · rename_i _ hnotv
      have hval : validSimdAcrossLanes q u size opcode = true := by
        cases h : validSimdAcrossLanes q u size opcode <;> simp [h] at hnotv ⊢
      cases hr : st.readVreg rn with
      | none => simp [hr] at hlift
      | some vnId =>
        simp only [hr, bind, Option.bind] at hlift
        obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
        obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
        have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdAcrossLanes q u size opcode) vnId
        obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
        have hrel' := fnWriteVreg_stateRel
          (val := evalSimdAcrossLanesVal q u size opcode (rb.readVReg128 rn))
          hrel1 hlift hvr1 (by rw [hres, hvn_val])
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
        dsimp only [evalPureInstr?]
        rw [evalSimdAcrossLanes_pure_eq _ q u size opcode rn rd rb hval, atomOff_add4]

theorem liftFnInst_simdPermute_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 3} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdPermute q size rm opcode rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdPermute q size rm opcode rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · cases hlift
  · rename_i hnotv
    have hval : validSimdPermute q size opcode = true := by
      cases h : validSimdPermute q size opcode <;> simp [h] at hnotv ⊢
    cases hr1 : st.readVreg rn with
    | none => simp [hr1] at hlift
    | some vnId =>
      cases hr2 : st.readVreg rm with
      | none => simp [hr1, hr2] at hlift
      | some vmId =>
        simp only [hr1, hr2, bind, Option.bind] at hlift
        obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
        obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
        obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
        have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdPermute q size opcode) vnId vmId
        obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h) hvn_lt hvm_lt
        have hrel' := fnWriteVreg_stateRel
          (val := VDec.IR.evalSimdPermuteVal q size opcode (rb.readVReg128 rn) (rb.readVReg128 rm))
          hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val])
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
        unfold validSimdPermute at hval
        simp only [Bool.and_eq_true, Bool.not_eq_true'] at hval
        dsimp only [evalPureInstr?, evalSimdPermutePure?]
        rw [atomOff_add4]
        simp [hval.1, hval.2]; rfl

private theorem evalSimdExtPure?_eq (pc : BitVec 64) (q : Bool) (rm : VReg) (imm4 : BitVec 4)
    (rn rd : VReg) (rb : MachineRegs) (hval : (!q && imm4.getLsbD 3) = false) :
    evalSimdExtPure? pc q rm imm4 rn rd rb =
      some (pc + 4#64, rb.writeVReg128 rd (evalSimdExtVal q imm4 (rb.readVReg128 rn) (rb.readVReg128 rm))) := by
  unfold evalSimdExtPure? evalSimdExtVal
  rw [hval]
  cases q <;> rfl

theorem liftFnInst_simdExt_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q : Bool} {rm : VReg} {imm4 : BitVec 4} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdExt q rm imm4 rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdExt q rm imm4 rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · cases hlift
  · rename_i hnotv
    have hval : validSimdExt q imm4 = true := by
      cases h : validSimdExt q imm4 <;> simp [h] at hnotv ⊢
    cases hr1 : st.readVreg rn with
    | none => simp [hr1] at hlift
    | some vnId =>
      cases hr2 : st.readVreg rm with
      | none => simp [hr1, hr2] at hlift
      | some vmId =>
        simp only [hr1, hr2, bind, Option.bind] at hlift
        obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
        obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
        obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
        have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdExt q imm4) vnId vmId
        obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h) hvn_lt hvm_lt
        have hrel' := fnWriteVreg_stateRel
          (val := evalSimdExtVal q imm4 (rb.readVReg128 rn) (rb.readVReg128 rm))
          hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val])
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
        unfold validSimdExt at hval
        simp only [Bool.not_eq_true'] at hval
        dsimp only [evalPureInstr?]
        rw [evalSimdExtPure?_eq _ q rm imm4 rn rd rb hval, atomOff_add4]

theorem liftFnInst_simdTbl_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q : Bool} {rm : VReg} {len : BitVec 2} {isTbx : Bool} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdTbl q rm len isTbx rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdTbl q rm len isTbx rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  have htblStep : ∀ (len' : BitVec 2) (tblIds : List Nat) (tblVals : List Val),
      (∀ id ∈ tblIds, id < st.nextId) →
      tblIds.map (fun id => envGet env (toDeBruijn st.nextId id)) = tblVals →
      (∀ (vmVal vdVal : BitVec 128),
        evalPureOp callees.symAddr (allocaBaseOf lay rb0.sp) (.simdTbl q len' isTbx)
          (if isTbx then tblVals ++ [.v128 vmVal, .v128 vdVal] else tblVals ++ [.v128 vmVal]) =
        .v128 (Carbon.evalSimdTblVal q len' isTbx
          (rb.readVReg128 rn)
          (if len' == 0#2 then 0#128 else rb.readVReg128 (rn + 1#5))
          (if len' == 2#2 || len' == 3#2 then rb.readVReg128 (rn + 2#5) else 0#128)
          (if len' == 3#2 then rb.readVReg128 (rn + 3#5) else 0#128)
          vmVal (if isTbx then vdVal else 0#128))) →
      len' = len →
      (do
        let vmId ← st.readVreg rm
        let argIds ← if isTbx then do
          let vdId ← st.readVreg rd
          some (tblIds ++ [vmId, vdId])
        else
          some (tblIds ++ [vmId])
        let (resId, st1) := emitMany st (.simdTbl q len' isTbx) argIds
        st1.writeVreg rd resId) = some st' →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
    intro len' tblIds tblVals hlt_tbl hval_tbl heq_op hlen_eq hf
    subst hlen_eq
    cases hrm : st.readVreg rm with
    | none => simp [hrm] at hf
    | some vmId =>
      obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hrm
      cases isTbx with
      | false =>
        simp only [hrm, Bool.false_eq_true, ↓reduceIte, bind, Option.bind] at hf
        obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hf
        have pr := fnEmitMany_run (pl := pl) lay callees rb0 st rb (.simdTbl q len' false) (tblIds ++ [vmId])
        obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
          fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
        have hlt_all : ∀ id ∈ tblIds ++ [vmId], id < st.nextId := by
          intro id hid
          simp only [List.mem_append, List.mem_singleton] at hid
          rcases hid with h | rfl
          · exact hlt_tbl id h
          · exact hvm_lt
        have hmap : (tblIds ++ [vmId]).map (fun id =>
            envGet env1 (toDeBruijn (emitMany st (.simdTbl q len' false) (tblIds ++ [vmId])).2.nextId id)) =
            tblVals ++ [.v128 (rb.readVReg128 rm)] := by
          rw [List.map_append, List.map_singleton, hpres1 vmId hvm_lt, hvm_val]
          congr 1
          rw [← hval_tbl]
          exact List.map_congr_left fun id hid => hpres1 id (hlt_tbl id hid)
        have hres := hvrval1 _ hmap hlt_all
        have hres' := hres.trans (by simpa only [Bool.false_eq_true, ↓reduceIte] using heq_op (rb.readVReg128 rm) 0#128)
        have hrel' := fnWriteVreg_stateRel
          (val := Carbon.evalSimdTblVal q len' false
            (rb.readVReg128 rn)
            (if len' == 0#2 then 0#128 else rb.readVReg128 (rn + 1#5))
            (if len' == 2#2 || len' == 3#2 then rb.readVReg128 (rn + 2#5) else 0#128)
            (if len' == 3#2 then rb.readVReg128 (rn + 3#5) else 0#128)
            (rb.readVReg128 rm) 0#128)
          hrel1 hf hvr1 hres'
        refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
          (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
        dsimp only [evalPureInstr?, evalSimdTblPure?]; rw [atomOff_add4]; rfl
      | true =>
        simp only [hrm, ↓reduceIte, bind, Option.bind] at hf
        cases hvd : st.readVreg rd with
        | none => simp [hvd] at hf
        | some vdId =>
          simp only [hvd] at hf
          obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hvd
          obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hf
          have pr := fnEmitMany_run (pl := pl) lay callees rb0 st rb (.simdTbl q len' true) (tblIds ++ [vmId, vdId])
          obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hlt_all : ∀ id ∈ tblIds ++ [vmId, vdId], id < st.nextId := by
            intro id hid
            simp only [List.mem_append, List.mem_cons, List.not_mem_nil, or_false] at hid
            rcases hid with h | rfl | rfl
            · exact hlt_tbl id h
            · exact hvm_lt
            · exact hvd_lt
          have hmap : (tblIds ++ [vmId, vdId]).map (fun id =>
              envGet env1 (toDeBruijn (emitMany st (.simdTbl q len' true) (tblIds ++ [vmId, vdId])).2.nextId id)) =
              tblVals ++ [.v128 (rb.readVReg128 rm), .v128 (rb.readVReg128 rd)] := by
            rw [List.map_append, List.map_cons, List.map_singleton,
                hpres1 vmId hvm_lt, hvm_val, hpres1 vdId hvd_lt, hvd_val]
            congr 1
            rw [← hval_tbl]
            exact List.map_congr_left fun id hid => hpres1 id (hlt_tbl id hid)
          have hres := hvrval1 _ hmap hlt_all
          have hres' := hres.trans (by simpa only [↓reduceIte] using heq_op (rb.readVReg128 rm) (rb.readVReg128 rd))
          have hrel' := fnWriteVreg_stateRel
            (val := Carbon.evalSimdTblVal q len' true
              (rb.readVReg128 rn)
              (if len' == 0#2 then 0#128 else rb.readVReg128 (rn + 1#5))
              (if len' == 2#2 || len' == 3#2 then rb.readVReg128 (rn + 2#5) else 0#128)
              (if len' == 3#2 then rb.readVReg128 (rn + 3#5) else 0#128)
              (rb.readVReg128 rm) (rb.readVReg128 rd))
            hrel1 hf hvr1 hres'
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
          dsimp only [evalPureInstr?, evalSimdTblPure?]; rw [atomOff_add4]; rfl
  have hlen : len = 0#2 ∨ len = 1#2 ∨ len = 2#2 ∨ len = 3#2 := by bv_omega
  rcases hlen with rfl | rfl | rfl | rfl
  · cases h0 : st.readVreg rn with
    | none => simp [h0] at hlift
    | some t0 =>
      simp only [h0, bind, Option.bind] at hlift
      obtain ⟨h0_lt, h0_val⟩ := hrel.vreg_ok rn t0 h0
      exact htblStep 0#2 [t0] [.v128 (rb.readVReg128 rn)]
        (by simp [h0_lt]) (by simp [h0_val])
        (fun vm vd => by cases isTbx <;> rfl) rfl hlift
  · cases h0 : st.readVreg rn with
    | none => simp [h0] at hlift
    | some t0 =>
      cases h1' : st.readVreg (rn + 1#5) with
      | none => simp [h0, h1'] at hlift
      | some t1 =>
        simp only [h0, h1', bind, Option.bind] at hlift
        obtain ⟨h0_lt, h0_val⟩ := hrel.vreg_ok rn t0 h0
        obtain ⟨h1_lt, h1_val⟩ := hrel.vreg_ok (rn + 1#5) t1 h1'
        exact htblStep 1#2 [t0, t1] [.v128 (rb.readVReg128 rn), .v128 (rb.readVReg128 (rn + 1#5))]
          (by simp [h0_lt, h1_lt]) (by simp [h0_val, h1_val])
          (fun vm vd => by cases isTbx <;> rfl) rfl hlift
  · cases h0 : st.readVreg rn with
    | none => simp [h0] at hlift
    | some t0 =>
      cases h1' : st.readVreg (rn + 1#5) with
      | none => simp [h0, h1'] at hlift
      | some t1 =>
        cases h2' : st.readVreg (rn + 2#5) with
        | none => simp [h0, h1', h2'] at hlift
        | some t2 =>
          simp only [h0, h1', h2', bind, Option.bind] at hlift
          obtain ⟨h0_lt, h0_val⟩ := hrel.vreg_ok rn t0 h0
          obtain ⟨h1_lt, h1_val⟩ := hrel.vreg_ok (rn + 1#5) t1 h1'
          obtain ⟨h2_lt, h2_val⟩ := hrel.vreg_ok (rn + 2#5) t2 h2'
          exact htblStep 2#2 [t0, t1, t2]
            [.v128 (rb.readVReg128 rn), .v128 (rb.readVReg128 (rn + 1#5)), .v128 (rb.readVReg128 (rn + 2#5))]
            (by simp [h0_lt, h1_lt, h2_lt]) (by simp [h0_val, h1_val, h2_val])
            (fun vm vd => by cases isTbx <;> rfl) rfl hlift
  · cases h0 : st.readVreg rn with
    | none => simp [h0] at hlift
    | some t0 =>
      cases h1' : st.readVreg (rn + 1#5) with
      | none => simp [h0, h1'] at hlift
      | some t1 =>
        cases h2' : st.readVreg (rn + 2#5) with
        | none => simp [h0, h1', h2'] at hlift
        | some t2 =>
          cases h3' : st.readVreg (rn + 3#5) with
          | none => simp [h0, h1', h2', h3'] at hlift
          | some t3 =>
            simp only [h0, h1', h2', h3', bind, Option.bind] at hlift
            obtain ⟨h0_lt, h0_val⟩ := hrel.vreg_ok rn t0 h0
            obtain ⟨h1_lt, h1_val⟩ := hrel.vreg_ok (rn + 1#5) t1 h1'
            obtain ⟨h2_lt, h2_val⟩ := hrel.vreg_ok (rn + 2#5) t2 h2'
            obtain ⟨h3_lt, h3_val⟩ := hrel.vreg_ok (rn + 3#5) t3 h3'
            exact htblStep 3#2 [t0, t1, t2, t3]
              [.v128 (rb.readVReg128 rn), .v128 (rb.readVReg128 (rn + 1#5)),
               .v128 (rb.readVReg128 (rn + 2#5)), .v128 (rb.readVReg128 (rn + 3#5))]
              (by simp [h0_lt, h1_lt, h2_lt, h3_lt]) (by simp [h0_val, h1_val, h2_val, h3_val])
              (fun vm vd => by cases isTbx <;> rfl) rfl hlift

theorem liftFnInst_simdThreeDiff_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q u : Bool} {size : BitVec 2} {rm : VReg} {opcode : BitVec 4} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdThreeDiff q u size rm opcode rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdThreeDiff q u size rm opcode rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · cases hlift
  · rename_i hnotv
    have hval : validSimdThreeDiffOp size opcode = true := by
      cases h : validSimdThreeDiffOp size opcode <;> simp [h] at hnotv ⊢
    have hbad := validSimdThreeDiffOp_not_bad size opcode hval
    split at hlift
    · rename_i hrmw
      cases hr1 : st.readVreg rn with
      | none => simp [hr1] at hlift
      | some vnId =>
        cases hr2 : st.readVreg rm with
        | none => simp [hr1, hr2] at hlift
        | some vmId =>
          cases hr3 : st.readVreg rd with
          | none => simp [hr1, hr2, hr3] at hlift
          | some vdId =>
            simp only [hr1, hr2, hr3, bind, Option.bind] at hlift
            obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
            obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
            obtain ⟨hvd_lt, hvd_val⟩ := hrel.vreg_ok rd vdId hr3
            obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
            have pr := fnEmit3_run (pl := pl) lay callees rb0 st rb (.simdThreeDiff q u size opcode) vnId vmId vdId
            obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
              fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
            have hres := hvrval1 _ _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h)
              (fun h => hpres1 vdId h) hvn_lt hvm_lt hvd_lt
            have hrel' := fnWriteVreg_stateRel
              (val := evalSimdThreeDiff q u size opcode (rb.readVReg128 rd) (rb.readVReg128 rn) (rb.readVReg128 rm))
              hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val, hvd_val])
            refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
              (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
            unfold simdThreeDiffIsRmw at hrmw
            dsimp only [evalPureInstr?, evalSimdThreeDiffPure?]
            rw [atomOff_add4]; simp [hbad, hrmw]
    · rename_i hnotrmw
      have hrmwf : ((q && (opcode == 4#4 || opcode == 6#4)) ||
          opcode == 5#4 || opcode == 8#4 || opcode == 10#4) = false :=
        Bool.eq_false_iff.mpr hnotrmw
      cases hr1 : st.readVreg rn with
      | none => simp [hr1] at hlift
      | some vnId =>
        cases hr2 : st.readVreg rm with
        | none => simp [hr1, hr2] at hlift
        | some vmId =>
          simp only [hr1, hr2, bind, Option.bind] at hlift
          obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
          obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
          obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
          have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdThreeDiff q u size opcode) vnId vmId
          obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
            fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
          have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h) hvn_lt hvm_lt
          have hrel' := fnWriteVreg_stateRel
            (val := evalSimdThreeDiff q u size opcode 0#128 (rb.readVReg128 rn) (rb.readVReg128 rm))
            hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val])
          refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
            (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
          dsimp only [evalPureInstr?, evalSimdThreeDiffPure?]
          rw [atomOff_add4]; simp [hbad, hrmwf]

theorem liftFnInst_simdDupScalar_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {imm5 : BitVec 5} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdDupScalar imm5 rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdDupScalar imm5 rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  split at hlift
  · cases hlift
  · rename_i hnotv
    have hne : (imm5.extractLsb' 0 4 == 0#4) = false := by
      unfold validSimdDupScalar at hnotv
      cases h : (imm5.extractLsb' 0 4 == 0#4) <;> simp [bne, h] at hnotv ⊢
    cases hr : st.readVreg rn with
    | none => simp [hr] at hlift
    | some vnId =>
      simp only [hr, bind, Option.bind] at hlift
      obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdDupScalar imm5) vnId
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
      have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
      have hrel' := fnWriteVreg_stateRel
        (val := evalSimdDupScalar imm5 (rb.readVReg128 rn))
        hrel1 hlift hvr1 (by rw [hres, hvn_val])
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
      dsimp only [evalPureInstr?, evalSimdDupScalarPure?]
      rw [atomOff_add4]; simp [hne]

theorem liftFnInst_simdAddpScalar_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdAddpScalar rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdAddpScalar rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases hr : st.readVreg rn with
  | none => simp [hr] at hlift
  | some vnId =>
    simp only [hr, bind, Option.bind] at hlift
    obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
    obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
    have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb .simdAddpScalar vnId
    obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
    have hrel' := fnWriteVreg_stateRel
      (val := ((rb.readVReg128 rn).extractLsb' 0 64 + (rb.readVReg128 rn).extractLsb' 64 64).zeroExtend 128)
      hrel1 hlift hvr1 (by rw [hres, hvn_val])
    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
      (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
    dsimp only [evalPureInstr?, evalSimdAddpScalarPure, MachineRegs.writeVReg64]
    rw [atomOff_add4]

theorem liftFnInst_simdShlScalar_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {shift : BitVec 6} {rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdShlScalar shift rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdShlScalar shift rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases hr : st.readVreg rn with
  | none => simp [hr] at hlift
  | some vnId =>
    simp only [hr, bind, Option.bind] at hlift
    obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr
    obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
    have pr := fnEmit1_run (pl := pl) lay callees rb0 st rb (.simdShlScalar shift) vnId
    obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
      fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
    have hres := hvrval1 _ (fun h => hpres1 vnId h) hvn_lt
    have hrel' := fnWriteVreg_stateRel
      (val := ((rb.readVReg64 rn) <<< shift.toNat).zeroExtend 128)
      hrel1 hlift hvr1 (by rw [hres, hvn_val]; rfl)
    refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
      (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
    dsimp only [evalPureInstr?, MachineRegs.writeVReg64]
    rw [atomOff_add4]

theorem liftFnInst_simdPmull_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx F : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {q is64 : Bool} {rm rn rd : VReg}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .simdPmull q is64 rm rn rd, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .simdPmull q is64 rm rn rd, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      st'.slots = st.slots →
      (∀ id, id < st.nextId →
        envGet env' (toDeBruijn st'.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ F ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ F ∗ P) post := by
  obtain ⟨ha, hb, hnone, hdec⟩ := checkFnMachInst_none_spec hchk
  unfold liftFnInst at hlift; dsimp only at hlift
  cases hr1 : st.readVreg rn with
  | none => simp [hr1] at hlift
  | some vnId =>
    cases hr2 : st.readVreg rm with
    | none => simp [hr1, hr2] at hlift
    | some vmId =>
      simp only [hr1, hr2, bind, Option.bind] at hlift
      obtain ⟨hvn_lt, hvn_val⟩ := hrel.vreg_ok rn vnId hr1
      obtain ⟨hvm_lt, hvm_val⟩ := hrel.vreg_ok rm vmId hr2
      obtain ⟨hwr, hn, hsl, _, _, _⟩ := fnWriteVreg_meta hlift
      have pr := fnEmit2_run (pl := pl) lay callees rb0 st rb (.simdPmull q is64) vnId vmId
      obtain ⟨env1, hrel1, hpres1, ⟨hvr1, hvrval1⟩, hwp1⟩ :=
        fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
      have hres := hvrval1 _ _ (fun h => hpres1 vnId h) (fun h => hpres1 vmId h) hvn_lt hvm_lt
      have hrel' := fnWriteVreg_stateRel
        (val := evalPmull q is64 (rb.readVReg128 rn) (rb.readVReg128 rm))
        hrel1 hlift hvr1 (by rw [hres, hvn_val, hvm_val])
      refine step_atom_pure_noReloc hctx ha hb hnone hatom_align hdec ?_
        (hcont env1 _ hrel' (hsl.trans pr.slots_eq) (fun id hid => by rw [hn]; exact hpres1 id hid) hwp1)
      dsimp only [evalPureInstr?, evalSimdPmullPure?]; rw [atomOff_add4]

end VDec.Lift
