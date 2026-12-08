/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.SepProp

/-!
# Typed Scalar Memory Assertions & Stack-Frame Ownership (`ProofLib.Logic.World`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Builds typed little-endian scalar memory assertions (`ptsToU8`, `ptsToU16`,
  `ptsToU32`, `ptsToU64`, `ptsToU128`), instruction-word code assertions (`codeWordAt`,
  `codeWordsAt`), and downward-growing AAPCS64 stack capacity (`StackBelow`) with propositional
  splitting, prologue allocation, and epilogue deallocation laws on top of `ProofLib.Logic.SepProp`.
-/

public section

namespace Carbon

open Arm64

/-! ## Little-Endian Byte Length & Word Round-Trip Lemmas -/

/-- Little-endian 16-bit byte encoding (`leBytes16`) always has length 2. -/
@[simp] theorem length_leBytes16 (v : BitVec 16) : (leBytes16 v).length = 2 := rfl
/-- Little-endian 32-bit byte encoding (`leBytes32`) always has length 4. -/
@[simp] theorem length_leBytes32 (v : BitVec 32) : (leBytes32 v).length = 4 := rfl
/-- Little-endian 64-bit byte encoding (`leBytes64`) always has length 8. -/
@[simp] theorem length_leBytes64 (v : BitVec 64) : (leBytes64 v).length = 8 := rfl
/-- Little-endian 128-bit byte encoding (`leBytes128`) always has length 16. -/
@[simp] theorem length_leBytes128 (v : BitVec 128) : (leBytes128 v).length = 16 := rfl

/-- Round-trip decoding a 16-bit little-endian halfword (`word16OfBytesLE` after `leBytes16`). -/
@[simp]
theorem word16OfBytesLE_leBytes16 (v : BitVec 16) :
    word16OfBytesLE (leBytes16 v) 0 = v := by
  change v.extractLsb' 8 8 ++ v.extractLsb' 0 8 = v
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  by_cases h8 : i < 8
  · simp [h8]
  · have hlt : i - 8 < 8 := by omega
    have heq : 8 + (i - 8) = i := by omega
    simp [h8, hlt, heq]

/-- Round-trip decoding a 32-bit little-endian word (`word32OfBytesLE` after `leBytes32`). -/
@[simp]
theorem word32OfBytesLE_leBytes32 (v : BitVec 32) :
    word32OfBytesLE (leBytes32 v) 0 = v := by
  change ((v.extractLsb' 24 8 ++ v.extractLsb' 16 8) ++ v.extractLsb' 8 8) ++ v.extractLsb' 0 8 = v
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  by_cases h0 : i < 8
  · simp [h0]
  · by_cases h1 : i - 8 < 8
    · have heq : 8 + (i - 8) = i := by omega
      simp [h0, h1, heq]
    · by_cases h2 : i - 8 - 8 < 8
      · have heq : 16 + (i - 8 - 8) = i := by omega
        simp [h0, h1, h2, heq]
      · have h3 : i - 8 - 8 - 8 < 8 := by omega
        have heq : 24 + (i - 8 - 8 - 8) = i := by omega
        simp [h0, h1, h2, h3, heq]

/-- Split a 64-bit little-endian encoding (`leBytes64`) into low and high 32-bit halves (`leBytes32`). -/
theorem leBytes64_eq_append32 (v : BitVec 64) :
    leBytes64 v = leBytes32 (v.extractLsb' 0 32) ++ leBytes32 (v.extractLsb' 32 32) := by
  unfold leBytes64 leBytes32
  have hex (off1 off2 : Nat) (h : off2 + 8 ≤ 32) :
      (v.extractLsb' off1 32).extractLsb' off2 8 = v.extractLsb' (off1 + off2) 8 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    have hi32 : off2 + i < 32 := by omega
    simp [hi, hi32, Nat.add_assoc]
  rw [hex 0 0 (by omega), hex 0 8 (by omega), hex 0 16 (by omega), hex 0 24 (by omega),
      hex 32 0 (by omega), hex 32 8 (by omega), hex 32 16 (by omega), hex 32 24 (by omega)]
  rfl

/-- Round-trip decoding a 64-bit little-endian doubleword (`word64OfBytesLE` after `leBytes64`). -/
@[simp]
theorem word64OfBytesLE_leBytes64 (v : BitVec 64) :
    word64OfBytesLE (leBytes64 v) 0 = v := by
  have hlo : word32OfBytesLE (leBytes64 v) 0 = word32OfBytesLE (leBytes32 (v.extractLsb' 0 32)) 0 := by
    rw [leBytes64_eq_append32]; rfl
  have hhi : word32OfBytesLE (leBytes64 v) 4 = word32OfBytesLE (leBytes32 (v.extractLsb' 32 32)) 0 := by
    rw [leBytes64_eq_append32]; rfl
  unfold word64OfBytesLE
  rw [Nat.zero_add, hhi, hlo, word32OfBytesLE_leBytes32, word32OfBytesLE_leBytes32]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  by_cases h32 : i < 32
  · simp [h32]
  · have hlt : i - 32 < 32 := by omega
    have heq : 32 + (i - 32) = i := by omega
    simp [h32, hlt, heq]

/-- Round-trip decoding a 128-bit little-endian quadword (`word128OfBytesLE` after `leBytes128`). -/
@[simp]
theorem word128OfBytesLE_leBytes128 (v : BitVec 128) :
    word128OfBytesLE (leBytes128 v) 0 = v := by
  have hlo : word64OfBytesLE (leBytes128 v) 0 = word64OfBytesLE (leBytes64 (v.extractLsb' 0 64)) 0 := rfl
  have hhi : word64OfBytesLE (leBytes128 v) 8 = word64OfBytesLE (leBytes64 (v.extractLsb' 64 64)) 0 := rfl
  unfold word128OfBytesLE
  rw [Nat.zero_add, hhi, hlo, word64OfBytesLE_leBytes64, word64OfBytesLE_leBytes64]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  by_cases h64 : i < 64
  · simp [h64]
  · have hlt : i - 64 < 64 := by omega
    have heq : 64 + (i - 64) = i := by omega
    simp [h64, hlt, heq]

/-! ## Typed Little-Endian Scalar & Code Word Assertions -/

/-- Single initialized byte at `addr`. -/
@[expose] def ptsToU8 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 8) : SepProp :=
  ptsTo addr dq [v]

/-- 16-bit little-endian halfword at `[addr, addr + 2)`. -/
@[expose] def ptsToU16 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 16) : SepProp :=
  ptsTo addr dq (leBytes16 v)

/-- 32-bit little-endian word at `[addr, addr + 4)`. -/
@[expose] def ptsToU32 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 32) : SepProp :=
  ptsTo addr dq (leBytes32 v)

/-- 64-bit little-endian doubleword at `[addr, addr + 8)`. -/
@[expose] def ptsToU64 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 64) : SepProp :=
  ptsTo addr dq (leBytes64 v)

/-- 128-bit little-endian quadword at `[addr, addr + 16)`. -/
@[expose] def ptsToU128 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 128) : SepProp :=
  ptsTo addr dq (leBytes128 v)

/-- Single 32-bit executable instruction word at `pc`. -/
@[expose] def codeWordAt (pc : BitVec 64) (word : BitVec 32) : SepProp :=
  codeAt pc (leBytes32 word)

/-- Contiguous sequence of 32-bit executable instruction words starting at `pc`. -/
@[expose] def codeWordsAt (pc : BitVec 64) : List (BitVec 32) → SepProp
  | [] => emp
  | w :: ws => codeWordAt pc w ∗ codeWordsAt (pc + 4#64) ws

/-- Empty executable instruction word sequence (`codeWordsAt pc []`) simplifies to `emp`. -/
@[simp] theorem codeWordsAt_nil (pc : BitVec 64) : codeWordsAt pc [] = emp := rfl

/-- Unfold `codeWordsAt` on a cons list into the head `codeWordAt` and tail at `pc + 4`. -/
@[simp]
theorem codeWordsAt_cons (pc : BitVec 64) (w : BitVec 32) (ws : List (BitVec 32)) :
    codeWordsAt pc (w :: ws) = (codeWordAt pc w ∗ codeWordsAt (pc + 4#64) ws) := rfl

instance sepPersistent_ptsToU8_discarded (addr : BitVec 64) (v : BitVec 8) :
    SepPersistent (ptsToU8 addr .discarded v) :=
  sepPersistent_ptsTo_discarded addr [v]

instance sepPersistent_ptsToU16_discarded (addr : BitVec 64) (v : BitVec 16) :
    SepPersistent (ptsToU16 addr .discarded v) :=
  sepPersistent_ptsTo_discarded addr (leBytes16 v)

instance sepPersistent_ptsToU32_discarded (addr : BitVec 64) (v : BitVec 32) :
    SepPersistent (ptsToU32 addr .discarded v) :=
  sepPersistent_ptsTo_discarded addr (leBytes32 v)

instance sepPersistent_ptsToU64_discarded (addr : BitVec 64) (v : BitVec 64) :
    SepPersistent (ptsToU64 addr .discarded v) :=
  sepPersistent_ptsTo_discarded addr (leBytes64 v)

instance sepPersistent_ptsToU128_discarded (addr : BitVec 64) (v : BitVec 128) :
    SepPersistent (ptsToU128 addr .discarded v) :=
  sepPersistent_ptsTo_discarded addr (leBytes128 v)

instance sepPersistent_codeWordAt (pc : BitVec 64) (word : BitVec 32) :
    SepPersistent (codeWordAt pc word) :=
  sepPersistent_codeAt pc (leBytes32 word)

instance sepPersistent_codeWordsAt (pc : BitVec 64) (ws : List (BitVec 32)) :
    SepPersistent (codeWordsAt pc ws) := by
  induction ws generalizing pc with
  | nil => exact sepPersistent_emp
  | cons w ws ih =>
    have : SepPersistent (codeWordsAt (pc + 4#64) ws) := ih (pc + 4#64)
    exact sepPersistent_sepConj (codeWordAt pc w) (codeWordsAt (pc + 4#64) ws)

/-- `SepNoStop` instance for `ptsToU8`. -/
instance sepNoStop_ptsToU8 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 8) :
    SepNoStop (ptsToU8 addr dq v) := sepNoStop_ptsTo addr dq [v]

/-- `SepNoStop` instance for `ptsToU16`. -/
instance sepNoStop_ptsToU16 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 16) :
    SepNoStop (ptsToU16 addr dq v) := sepNoStop_ptsTo addr dq (leBytes16 v)

/-- `SepNoStop` instance for `ptsToU32`. -/
instance sepNoStop_ptsToU32 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 32) :
    SepNoStop (ptsToU32 addr dq v) := sepNoStop_ptsTo addr dq (leBytes32 v)

/-- `SepNoStop` instance for `ptsToU64`. -/
instance sepNoStop_ptsToU64 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 64) :
    SepNoStop (ptsToU64 addr dq v) := sepNoStop_ptsTo addr dq (leBytes64 v)

/-- `SepNoStop` instance for `ptsToU128`. -/
instance sepNoStop_ptsToU128 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 128) :
    SepNoStop (ptsToU128 addr dq v) := sepNoStop_ptsTo addr dq (leBytes128 v)

/-- `SepNoStop` instance for `codeWordAt`. -/
instance sepNoStop_codeWordAt (pc : BitVec 64) (word : BitVec 32) :
    SepNoStop (codeWordAt pc word) := sepNoStop_codeAt pc (leBytes32 word)

/-- `SepNoStop` instance for `codeWordsAt`. -/
instance sepNoStop_codeWordsAt (pc : BitVec 64) (ws : List (BitVec 32)) :
    SepNoStop (codeWordsAt pc ws) := by
  induction ws generalizing pc with
  | nil => exact sepNoStop_emp
  | cons w ws ih =>
    have : SepNoStop (codeWordsAt (pc + 4#64) ws) := ih (pc + 4#64)
    exact sepNoStop_sepConj (codeWordAt pc w) (codeWordsAt (pc + 4#64) ws)

/-- Split or combine a 64-bit scalar points-to (`ptsToU64`) into two adjacent 32-bit halves (`ptsToU32`). -/
theorem ptsToU64_split32 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 64) :
    ptsToU64 addr dq v =
      (ptsToU32 addr dq (v.extractLsb' 0 32) ∗ ptsToU32 (addr + 4#64) dq (v.extractLsb' 32 32)) := by
  unfold ptsToU64 ptsToU32
  rw [leBytes64_eq_append32, ptsTo_append (by simp)]
  rfl

/-- Split or combine a 128-bit scalar points-to (`ptsToU128`) into two adjacent 64-bit halves (`ptsToU64`). -/
theorem ptsToU128_split64 (addr : BitVec 64) (dq : Dfrac) (v : BitVec 128) :
    ptsToU128 addr dq v =
      (ptsToU64 addr dq (v.extractLsb' 0 64) ∗ ptsToU64 (addr + 8#64) dq (v.extractLsb' 64 64)) := by
  unfold ptsToU128 ptsToU64 leBytes128
  rw [ptsTo_append (by simp)]
  rfl

/-- Peel a leading 32-bit instruction word (`codeWordAt`) from a byte-level `codeAt` assertion. -/
theorem codeAt_cons_word {pc : BitVec 64} {w : BitVec 32} {rest : List (BitVec 8)}
    (hlen : 4 + rest.length ≤ 2 ^ 64) :
    codeAt pc (leBytes32 w ++ rest) = (codeWordAt pc w ∗ codeAt (pc + 4#64) rest) := by
  unfold codeWordAt
  have hlen' : (leBytes32 w).length + rest.length ≤ 2 ^ 64 := hlen
  rw [codeAt_append hlen']
  rfl

/-! ## Downward-Growing AAPCS64 Stack Ownership (`StackBelow`) -/

/-- Exclusive uninitialized downward-growing stack capacity `[sp - cap, sp)` without 64-bit
    underflow (`cap ≤ sp.toNat`). -/
@[expose] def StackBelow (sp : BitVec 64) (cap : Nat) : SepProp :=
  ⌜cap ≤ sp.toNat⌝ ∗ ptsToUninit (sp - BitVec.ofNat 64 cap) cap

/-- `SepNoStop` instance for `StackBelow`. -/
instance sepNoStop_stackBelow (sp : BitVec 64) (cap : Nat) :
    SepNoStop (StackBelow sp cap) := by
  unfold StackBelow
  infer_instance

private theorem bv_sub_add_cancel_mid {w : Nat} (sp a b : BitVec w) :
    (sp - (a + b)) + a = sp - b := by
  have h1 : ((sp - (a + b)) + a) + b = sp := by
    rw [BitVec.add_assoc, BitVec.sub_add_cancel]
  have h2 := congrArg (· - b) h1
  simpa only [BitVec.add_sub_cancel] using h2

private theorem bv_sub_sub_eq_sub_add {w : Nat} (sp a b : BitVec w) :
    sp - b - a = sp - (a + b) := by
  have h1 : (sp - b - a) + (a + b) = sp := by
    rw [← BitVec.add_assoc, BitVec.sub_add_cancel, BitVec.sub_add_cancel]
  have h2 := congrArg (· - (a + b)) h1
  simpa only [BitVec.add_sub_cancel] using h2

private theorem sub_ofNat_toNat_eq {sp : BitVec 64} {k : Nat} (hk : k ≤ sp.toNat) :
    (sp - BitVec.ofNat 64 k).toNat = sp.toNat - k := by
  have hsp : sp.toNat < 2 ^ 64 := sp.isLt
  have hk_lt : k < 2 ^ 64 := Nat.lt_of_le_of_lt hk hsp
  have hk_mod : (BitVec.ofNat 64 k).toNat = k := Nat.mod_eq_of_lt hk_lt
  rw [BitVec.toNat_sub, hk_mod]
  have heq : 2 ^ 64 - k + sp.toNat = (sp.toNat - k) + 1 * 2 ^ 64 := by omega
  rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]

/-- Zero-byte downward stack capacity (`StackBelow sp 0`) simplifies to `emp`. -/
@[simp]
theorem stackBelow_zero (sp : BitVec 64) : StackBelow sp 0 = emp := by
  unfold StackBelow
  have hle : (0 ≤ sp.toNat) = True := propext ⟨fun _ => trivial, fun _ => Nat.zero_le _⟩
  rw [hle, pure_true, ptsToUninit_zero, emp_sepConj]

/-- Carve out the top `need` bytes `[sp - need, sp)` from `StackBelow sp cap` (`need ≤ cap`),
    leaving the lower unused stack prefix `[sp - cap, sp - need)` as a frameable assertion. -/
theorem stackBelow_split_bottom {sp : BitVec 64} {cap need : Nat} (hle : need ≤ cap) :
    StackBelow sp cap =
      (StackBelow sp need ∗
        (⌜cap ≤ sp.toNat⌝ ∗ ptsToUninit (sp - BitVec.ofNat 64 cap) (cap - need))) := by
  unfold StackBelow
  apply Entails.antisymm
  · refine pure_sepConj_elim_left fun hcap => ?_
    have hneed : need ≤ sp.toNat := Nat.le_trans hle hcap
    have hsum : (cap - need) + need = cap := Nat.sub_add_cancel hle
    have h264 : (cap - need) + need ≤ 2 ^ 64 := by
      have := sp.isLt; omega
    have hbv_sum : BitVec.ofNat 64 (cap - need) + BitVec.ofNat 64 need = BitVec.ofNat 64 cap := by
      rw [← BitVec.ofNat_add, hsum]
    have haddr :
        (sp - BitVec.ofNat 64 cap) + BitVec.ofNat 64 (cap - need) = sp - BitVec.ofNat 64 need := by
      rw [← hbv_sum, bv_sub_add_cancel_mid]
    rw [← hsum, ptsToUninit_add h264]
    simp only [hsum, haddr]
    rw [sepConj_comm (ptsToUninit (sp - BitVec.ofNat 64 cap) (cap - need))]
    refine sepConj_mono (pure_sepConj_intro_left hneed Entails.rfl) ?_
    exact pure_sepConj_intro_left hcap Entails.rfl
  · rw [sepConj_assoc]
    refine pure_sepConj_elim_left fun _ => ?_
    rw [sepConj_left_comm]
    refine pure_sepConj_elim_left fun hcap => ?_
    refine pure_sepConj_intro_left hcap ?_
    have hsum : (cap - need) + need = cap := Nat.sub_add_cancel hle
    have h264 : (cap - need) + need ≤ 2 ^ 64 := by
      have := sp.isLt; omega
    have hbv_sum : BitVec.ofNat 64 (cap - need) + BitVec.ofNat 64 need = BitVec.ofNat 64 cap := by
      rw [← BitVec.ofNat_add, hsum]
    have haddr :
        (sp - BitVec.ofNat 64 cap) + BitVec.ofNat 64 (cap - need) = sp - BitVec.ofNat 64 need := by
      rw [← hbv_sum, bv_sub_add_cancel_mid]
    have hpts :
        ptsToUninit (sp - BitVec.ofNat 64 cap) cap =
          (ptsToUninit (sp - BitVec.ofNat 64 cap) (cap - need) ∗
            ptsToUninit (sp - BitVec.ofNat 64 need) need) := by
      have h1 := ptsToUninit_add (addr := sp - BitVec.ofNat 64 cap) h264
      rwa [hsum, haddr] at h1
    rw [hpts, sepConj_comm]
    exact Entails.rfl

/-- Monotonically shrink `StackBelow` capacity in the affine logic. -/
theorem stackBelow_shrink {sp : BitVec 64} {need cap : Nat} (hle : need ≤ cap) :
    StackBelow sp cap ⊢ StackBelow sp need := by
  rw [stackBelow_split_bottom hle]
  exact sepConj_elim_left _ _

/-- Prologue allocation (`SUB sp, sp, #frame`): splits `StackBelow sp cap` (`frame ≤ cap`) into
    `⌜frame ≤ sp.toNat⌝`, the remaining `StackBelow (sp - frame) (cap - frame)`, and the fresh
    frame `ptsToUninit (sp - frame) frame`. -/
theorem stackBelow_alloc {sp : BitVec 64} {cap frame : Nat} (hle : frame ≤ cap) :
    StackBelow sp cap ⊢
      (⌜frame ≤ sp.toNat⌝ ∗
        StackBelow (sp - BitVec.ofNat 64 frame) (cap - frame) ∗
        ptsToUninit (sp - BitVec.ofNat 64 frame) frame) := by
  unfold StackBelow
  refine pure_sepConj_elim_left fun hcap => ?_
  have hf : frame ≤ sp.toNat := Nat.le_trans hle hcap
  have hrem : cap - frame ≤ (sp - BitVec.ofNat 64 frame).toNat := by
    rw [sub_ofNat_toNat_eq hf]; omega
  have hsum : (cap - frame) + frame = cap := Nat.sub_add_cancel hle
  have h264 : (cap - frame) + frame ≤ 2 ^ 64 := by
    have := sp.isLt; omega
  have hbv_sum : BitVec.ofNat 64 (cap - frame) + BitVec.ofNat 64 frame = BitVec.ofNat 64 cap := by
    rw [← BitVec.ofNat_add, hsum]
  have hbase :
      (sp - BitVec.ofNat 64 frame) - BitVec.ofNat 64 (cap - frame) = sp - BitVec.ofNat 64 cap := by
    rw [bv_sub_sub_eq_sub_add, hbv_sum]
  have haddr :
      (sp - BitVec.ofNat 64 cap) + BitVec.ofNat 64 (cap - frame) = sp - BitVec.ofNat 64 frame := by
    rw [← hbv_sum, bv_sub_add_cancel_mid]
  rw [← hsum, ptsToUninit_add h264]
  simp only [hsum, hbase, haddr]
  refine pure_sepConj_intro_left hf ?_
  exact sepConj_mono_left _ (pure_sepConj_intro_left hrem Entails.rfl)

/-- Epilogue deallocation (`ADD sp, sp, #frame`) over uninitialized frame bytes: propositionally
    reunites `StackBelow (sp - frame) rem` and `ptsToUninit (sp - frame) frame` into
    `StackBelow sp (rem + frame)`. -/
theorem stackBelow_free_uninit {sp : BitVec 64} {rem frame : Nat} (hf : frame ≤ sp.toNat) :
    (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
      ptsToUninit (sp - BitVec.ofNat 64 frame) frame) =
      StackBelow sp (rem + frame) := by
  unfold StackBelow
  have hsp_sub : (sp - BitVec.ofNat 64 frame).toNat = sp.toNat - frame :=
    sub_ofNat_toNat_eq hf
  have hiff : (rem ≤ (sp - BitVec.ofNat 64 frame).toNat) = (rem + frame ≤ sp.toNat) := by
    rw [hsp_sub]
    exact propext ⟨fun h => by omega, fun h => by omega⟩
  rw [sepConj_assoc, hiff]
  apply Entails.antisymm
  · refine pure_sepConj_elim_left fun hcap => ?_
    refine pure_sepConj_intro_left hcap ?_
    have h264 : rem + frame ≤ 2 ^ 64 := by
      have := sp.isLt; omega
    have hbv_sum : BitVec.ofNat 64 rem + BitVec.ofNat 64 frame = BitVec.ofNat 64 (rem + frame) := by
      rw [← BitVec.ofNat_add]
    have hbase :
        (sp - BitVec.ofNat 64 frame) - BitVec.ofNat 64 rem = sp - BitVec.ofNat 64 (rem + frame) := by
      rw [bv_sub_sub_eq_sub_add, hbv_sum]
    have haddr :
        (sp - BitVec.ofNat 64 (rem + frame)) + BitVec.ofNat 64 rem = sp - BitVec.ofNat 64 frame := by
      rw [← hbv_sum, bv_sub_add_cancel_mid]
    rw [ptsToUninit_add h264, hbase, haddr]
    exact Entails.rfl
  · refine pure_sepConj_elim_left fun hcap => ?_
    refine pure_sepConj_intro_left hcap ?_
    have h264 : rem + frame ≤ 2 ^ 64 := by
      have := sp.isLt; omega
    have hbv_sum : BitVec.ofNat 64 rem + BitVec.ofNat 64 frame = BitVec.ofNat 64 (rem + frame) := by
      rw [← BitVec.ofNat_add]
    have hbase :
        (sp - BitVec.ofNat 64 frame) - BitVec.ofNat 64 rem = sp - BitVec.ofNat 64 (rem + frame) := by
      rw [bv_sub_sub_eq_sub_add, hbv_sum]
    have haddr :
        (sp - BitVec.ofNat 64 (rem + frame)) + BitVec.ofNat 64 rem = sp - BitVec.ofNat 64 frame := by
      rw [← hbv_sum, bv_sub_add_cancel_mid]
    rw [ptsToUninit_add h264, hbase, haddr]
    exact Entails.rfl

/-- Epilogue deallocation (`ADD sp, sp, #frame`) over initialized `.full` frame bytes: forgets the
    frame contents via `bupd` (`ptsTo_uninit_of_full`) and reunites `StackBelow sp (rem + frame)`. -/
theorem stackBelow_free {sp : BitVec 64} {rem frame : Nat} {bs : List (BitVec 8)}
    (hlen : bs.length = frame) (hf : frame ≤ sp.toNat) :
    (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
      ptsTo (sp - BitVec.ofNat 64 frame) .full bs) ⊢
      |==> StackBelow sp (rem + frame) := by
  refine Entails.trans
    (Entails.trans
      (sepConj_mono_right _ (ptsTo_uninit_of_full (sp - BitVec.ofNat 64 frame) bs))
      (bupd_frame_l _ _)) ?_
  rw [hlen, stackBelow_free_uninit hf]
  exact Entails.rfl

end Carbon
