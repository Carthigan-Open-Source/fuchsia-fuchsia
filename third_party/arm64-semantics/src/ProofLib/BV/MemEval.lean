/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Bytes
public import ProofLib.BV.EvalPure
public import ProofLib.Logic.Hoare

/-!
# Pure Memory Load/Store Evaluator & Slice Steppers (`ProofLib.BV.MemEval`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` / `Model` imports).
- **Purpose**: Reflection-friendly total pure evaluators (`evalMemReadAddr?`, `evalMemReadFinish?`,
  `evalMemWrite?`, `evalMemAccessBytes?`, and `checkMemSPAligned`) for all AArch64 general-purpose
  and SIMD/FP memory load and store instructions, paired with master soundness theorems
  (`evalMemRead_sound`, `evalMemWrite_sound`) and direct `Reaches` steppers—including in-place
  byte-subslice steppers (`step_evalMemRead_slice_in_ctx`, `step_evalMemWrite_slice_in_ctx`,
  `step_evalMemWrite_uninit_slice_in_ctx`, and prefix/suffix/exact specializations).
-/

public section

namespace Carbon

open Arm64
open Arm64.Process

/-! ## Pure `CheckSPAlignment()` Predicates & 16-Byte Alignment Algebra -/

/-- Pure `CheckSPAlignment()` predicate for base register `r` on `rb : MachineRegs`:
    reduces definitionally to `rb.spAligned` when `r = .sp`, and `true` for all GPRs and `XZR`. -/
@[expose, inline] def checkRegSPAlignedPure (rb : MachineRegs) (r : Reg) : Bool :=
  match r with
  | .sp => rb.spAligned
  | _   => true

/-- Pure `CheckSPAlignment()` predicate for `AddrMode` on `rb : MachineRegs`. -/
@[expose, inline] def checkAddrSPAlignedPure (rb : MachineRegs) (addr : AddrMode) : Bool :=
  checkRegSPAlignedPure rb addr.baseReg

/-- Architectural `CheckSPAlignment()` guard required by a non-atomic memory instruction `inst`
    on `rb : MachineRegs`. Definitionally `true` whenever the base register is not `.sp`, and
    definitionally `rb.spAligned` whenever `.sp` is used as the base register. -/
@[expose] def checkMemSPAligned (inst : Instr) (rb : MachineRegs) : Bool :=
  match inst with
  | .ldr _ _ _ _ addr                   => checkAddrSPAlignedPure rb addr
  | .str _ _ addr                       => checkAddrSPAlignedPure rb addr
  | .ldp _ _ _ _ addr                   => checkAddrSPAlignedPure rb addr
  | .stp _ _ _ addr                     => checkAddrSPAlignedPure rb addr
  | .ldnp _ rn _ _ _                    => checkRegSPAlignedPure rb rn
  | .stnp _ rn _ _ _                    => checkRegSPAlignedPure rb rn
  | .ldrSimd _ _ addr                   => checkAddrSPAlignedPure rb addr
  | .strSimd _ _ addr                   => checkAddrSPAlignedPure rb addr
  | .ldpSimd _ _ _ addr                 => checkAddrSPAlignedPure rb addr
  | .stpSimd _ _ _ addr                 => checkAddrSPAlignedPure rb addr
  | .ldnpSimd _ _ _ rn _                => checkRegSPAlignedPure rb rn
  | .stnpSimd _ _ _ rn _                => checkRegSPAlignedPure rb rn
  | .st1SinglePost _ _ _ _ _ rn _       => checkRegSPAlignedPure rb rn
  | .simdLdSt1Single _ _ _ _ _ _ _ rn _ => checkRegSPAlignedPure rb rn
  | .simdLdSt1Multi _ _ _ _ rn _ _ _    => checkRegSPAlignedPure rb rn
  | .simdLdStMulti _ _ _ _ rn _ _ _     => checkRegSPAlignedPure rb rn
  | .simdLd1r _ _ rn _ _ _              => checkRegSPAlignedPure rb rn
  | .simdLd4r _ _ rn _ _ _              => checkRegSPAlignedPure rb rn
  | .ldarStlr sz _ rn _                 => checkRegSPAlignedPure rb rn && sz.isAligned (rb.readReg64 rn)
  | .ldxr sz _ rn _                     => checkRegSPAlignedPure rb rn && sz.isAligned (rb.readReg64 rn)
  | .ldapr sz rn _                      => checkRegSPAlignedPure rb rn && sz.isAligned (rb.readReg64 rn)
  | .ldapurStlur sz _ rn _ offset       => checkRegSPAlignedPure rb rn && sz.isAligned (rb.readReg64 rn + offset)
  | _                                   => true

@[simp]
theorem checkRegSPAlignedPure_ofState (s : State) (r : Reg) :
    checkRegSPAlignedPure (MachineRegs.ofState s) r = checkRegSPAligned s r := by
  cases r <;> rfl

@[simp]
theorem checkAddrSPAlignedPure_ofState (s : State) (addr : AddrMode) :
    checkAddrSPAlignedPure (MachineRegs.ofState s) addr = checkAddrSPAligned s addr := by
  simp [checkAddrSPAlignedPure, checkAddrSPAligned]

private theorem and_15_toNat_eq_mod16 (x : BitVec 64) :
    (x &&& 0b1111#64).toNat = x.toNat % 16 := by
  have heq : x &&& 0b1111#64 = (x.setWidth 4).setWidth 64 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    have hmask : (0b1111#64 : BitVec 64).getLsbD i = decide (i < 4) := by
      have h15 : (0b1111#64 : BitVec 64) = (BitVec.allOnes 4).setWidth 64 := rfl
      rw [h15, BitVec.getLsbD_setWidth, BitVec.getLsbD_allOnes]
      by_cases h4 : i < 4 <;> simp [h4, hi]
    rw [BitVec.getLsbD_and, hmask, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    by_cases h4 : i < 4 <;> simp [h4, hi]
  rw [heq, BitVec.toNat_setWidth, BitVec.toNat_setWidth]
  omega

/-- Bitmask 16-byte alignment check `(x &&& 0b1111#64) == 0#64` iff `x.toNat % 16 = 0`. -/
theorem bv64_aligned16_iff_mod16 (x : BitVec 64) :
    ((x &&& 0b1111#64) == 0#64) = true ↔ x.toNat % 16 = 0 := by
  rw [beq_iff_eq]
  constructor
  · intro h
    have ht := congrArg BitVec.toNat h
    rw [and_15_toNat_eq_mod16] at ht
    exact ht
  · intro h
    apply BitVec.eq_of_toNat_eq
    rw [and_15_toNat_eq_mod16]
    exact h

/-- `rb.spAligned = true` iff `rb.sp.toNat % 16 = 0`. -/
theorem spAligned_iff_mod16 (rb : MachineRegs) :
    rb.spAligned = true ↔ rb.sp.toNat % 16 = 0 :=
  bv64_aligned16_iff_mod16 rb.sp

theorem spAligned_of_mod16 {rb : MachineRegs} (h : rb.sp.toNat % 16 = 0) :
    rb.spAligned = true :=
  (spAligned_iff_mod16 rb).mpr h

theorem mod16_of_spAligned {rb : MachineRegs} (h : rb.spAligned = true) :
    rb.sp.toNat % 16 = 0 :=
  (spAligned_iff_mod16 rb).mp h

theorem bv64_aligned16_add {x y : BitVec 64}
    (hx : ((x &&& 0b1111#64) == 0#64) = true)
    (hy : ((y &&& 0b1111#64) == 0#64) = true) :
    (((x + y) &&& 0b1111#64) == 0#64) = true := by
  rw [bv64_aligned16_iff_mod16] at hx hy ⊢
  rw [BitVec.toNat_add]
  omega

theorem bv64_aligned16_sub {x y : BitVec 64}
    (hx : ((x &&& 0b1111#64) == 0#64) = true)
    (hy : ((y &&& 0b1111#64) == 0#64) = true) :
    (((x - y) &&& 0b1111#64) == 0#64) = true := by
  rw [bv64_aligned16_iff_mod16] at hx hy ⊢
  rw [BitVec.toNat_sub]
  have hy_lt : y.toNat < 2 ^ 64 := y.isLt
  omega

theorem mod16_add_aligned {x y : BitVec 64}
    (hx : x.toNat % 16 = 0)
    (hy : ((y &&& 0b1111#64) == 0#64) = true) :
    (x + y).toNat % 16 = 0 :=
  (bv64_aligned16_iff_mod16 (x + y)).mp
    (bv64_aligned16_add ((bv64_aligned16_iff_mod16 x).mpr hx) hy)

theorem mod16_sub_aligned {x y : BitVec 64}
    (hx : x.toNat % 16 = 0)
    (hy : ((y &&& 0b1111#64) == 0#64) = true) :
    (x - y).toNat % 16 = 0 :=
  (bv64_aligned16_iff_mod16 (x - y)).mp
    (bv64_aligned16_sub ((bv64_aligned16_iff_mod16 x).mpr hx) hy)

private theorem and_allOnes_toNat_eq_mod (x : BitVec 64) {k : Nat} (hk : k ≤ 64) :
    (x &&& ((BitVec.allOnes k).setWidth 64)).toNat = x.toNat % 2 ^ k := by
  have heq : x &&& ((BitVec.allOnes k).setWidth 64) = (x.setWidth k).setWidth 64 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    rw [BitVec.getLsbD_and, BitVec.getLsbD_setWidth, BitVec.getLsbD_allOnes,
        BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    by_cases hlt : i < k <;> simp [hlt, hi]
  have hlt_mod : x.toNat % 2 ^ k < 2 ^ 64 :=
    Nat.lt_of_lt_of_le (Nat.mod_lt x.toNat (Nat.two_pow_pos k))
      (Nat.pow_le_pow_right (by decide) hk)
  rw [heq, BitVec.toNat_setWidth, BitVec.toNat_setWidth, Nat.mod_eq_of_lt hlt_mod]

/-- Natural alignment check `sz.isAligned ea = true` iff `ea.toNat % sz.bytes = 0`. -/
theorem memWidth_isAligned_iff_mod (sz : MemWidth) (ea : BitVec 64) :
    sz.isAligned ea = true ↔ ea.toNat % sz.bytes = 0 := by
  cases sz with
  | B8 => simp [MemWidth.isAligned, MemWidth.bytes, Nat.mod_one]
  | H16 =>
    simp only [MemWidth.isAligned, MemWidth.bytes, beq_iff_eq]
    have hm : (0b1#64 : BitVec 64) = (BitVec.allOnes 1).setWidth 64 := rfl
    rw [hm]
    constructor
    · intro h
      have ht := congrArg BitVec.toNat h
      rw [and_allOnes_toNat_eq_mod ea (k := 1) (by decide)] at ht
      exact ht
    · intro h
      apply BitVec.eq_of_toNat_eq
      rw [and_allOnes_toNat_eq_mod ea (k := 1) (by decide)]
      exact h
  | W32 =>
    simp only [MemWidth.isAligned, MemWidth.bytes, beq_iff_eq]
    have hm : (0b11#64 : BitVec 64) = (BitVec.allOnes 2).setWidth 64 := rfl
    rw [hm]
    constructor
    · intro h
      have ht := congrArg BitVec.toNat h
      rw [and_allOnes_toNat_eq_mod ea (k := 2) (by decide)] at ht
      exact ht
    · intro h
      apply BitVec.eq_of_toNat_eq
      rw [and_allOnes_toNat_eq_mod ea (k := 2) (by decide)]
      exact h
  | X64 =>
    simp only [MemWidth.isAligned, MemWidth.bytes, beq_iff_eq]
    have hm : (0b111#64 : BitVec 64) = (BitVec.allOnes 3).setWidth 64 := rfl
    rw [hm]
    constructor
    · intro h
      have ht := congrArg BitVec.toNat h
      rw [and_allOnes_toNat_eq_mod ea (k := 3) (by decide)] at ht
      exact ht
    · intro h
      apply BitVec.eq_of_toNat_eq
      rw [and_allOnes_toNat_eq_mod ea (k := 3) (by decide)]
      exact h

theorem memWidth_isAligned_of_mod (sz : MemWidth) (ea : BitVec 64)
    (h : ea.toNat % sz.bytes = 0) : sz.isAligned ea = true :=
  (memWidth_isAligned_iff_mod sz ea).mpr h

theorem memWidth_isAligned_of_mod16 (sz : MemWidth) (ea : BitVec 64)
    (h : ea.toNat % 16 = 0) : sz.isAligned ea = true := by
  apply memWidth_isAligned_of_mod
  cases sz <;> simp only [MemWidth.bytes] <;> omega

theorem memWidth_isAligned_of_pow2_mod (sz : MemWidth) (ea : BitVec 64) {p : Nat}
    (hle : sz.bytes ≤ 2 ^ p) (hp : ea.toNat % 2 ^ p = 0) : sz.isAligned ea = true := by
  apply memWidth_isAligned_of_mod
  cases sz <;> simp only [MemWidth.bytes] at hle ⊢
  · omega
  · have hdvd : 2 ∣ 2 ^ p := by
      cases p with
      | zero => omega
      | succ p' => exact ⟨2 ^ p', by rw [Nat.pow_succ]; omega⟩
    exact Nat.dvd_iff_mod_eq_zero.mp (Nat.dvd_trans hdvd (Nat.dvd_iff_mod_eq_zero.mpr hp))
  · have hdvd : 4 ∣ 2 ^ p := by
      rcases p with _ | _ | p'
      · omega
      · omega
      · exact ⟨2 ^ p', by rw [Nat.pow_succ, Nat.pow_succ]; omega⟩
    exact Nat.dvd_iff_mod_eq_zero.mp (Nat.dvd_trans hdvd (Nat.dvd_iff_mod_eq_zero.mpr hp))
  · have hdvd : 8 ∣ 2 ^ p := by
      rcases p with _ | _ | _ | p'
      · omega
      · omega
      · omega
      · exact ⟨2 ^ p', by rw [Nat.pow_succ, Nat.pow_succ, Nat.pow_succ]; omega⟩
    exact Nat.dvd_iff_mod_eq_zero.mp (Nat.dvd_trans hdvd (Nat.dvd_iff_mod_eq_zero.mpr hp))

theorem memWidth_isAligned_add {sz : MemWidth} {base off : BitVec 64}
    (hb : sz.isAligned base = true) (ho : sz.isAligned off = true) :
    sz.isAligned (base + off) = true := by
  have hb' := (memWidth_isAligned_iff_mod sz base).mp hb
  have ho' := (memWidth_isAligned_iff_mod sz off).mp ho
  apply memWidth_isAligned_of_mod
  rw [BitVec.toNat_add]
  cases sz <;> simp only [MemWidth.bytes] at hb' ho' ⊢ <;> omega

theorem memWidth_isAligned_sub {sz : MemWidth} {base off : BitVec 64}
    (hb : sz.isAligned base = true) (ho : sz.isAligned off = true) :
    sz.isAligned (base - off) = true := by
  have hb' := (memWidth_isAligned_iff_mod sz base).mp hb
  have ho' := (memWidth_isAligned_iff_mod sz off).mp ho
  apply memWidth_isAligned_of_mod
  rw [BitVec.toNat_sub]
  have hoff_lt := off.isLt
  cases sz <;> simp only [MemWidth.bytes] at hb' ho' ⊢ <;> omega

/-! ## Pure Addressing & Sized Byte Decode/Encode Combinators -/

/-- Pure counterpart of `Arm64.evalAddrMode` over `MachineRegs`: computes `(effAddr, writeback?)`. -/
@[expose] def evalAddrModePure (rb : MachineRegs) (addr : AddrMode) :
    BitVec 64 × Option (Reg × BitVec 64) :=
  match addr with
  | .Offset base off =>
    (rb.readReg64 base + off, none)
  | .UnscaledOffset base off =>
    (rb.readReg64 base + off, none)
  | .PreIndex base off =>
    let ea := rb.readReg64 base + off
    (ea, some (base, ea))
  | .PostIndex base off =>
    let baseVal := rb.readReg64 base
    (baseVal, some (base, baseVal + off))
  | .RegOffset base index ext amount =>
    let baseVal := rb.readReg64 base
    let idxVal := extendVal .W64 (rb.readReg64 index) ext amount
    (baseVal + idxVal, none)

@[simp]
theorem evalAddrModePure_ofState (s : State) (addr : AddrMode) :
    evalAddrModePure (MachineRegs.ofState s) addr = evalAddrMode s addr := by
  cases addr <;> simp [evalAddrModePure, evalAddrMode]

/-- Apply optional `.PreIndex` / `.PostIndex` base-register writeback onto `rb : MachineRegs`. -/
@[expose, inline] def applyAddrWritebackPure (rb : MachineRegs)
    (wb : Option (Reg × BitVec 64)) : MachineRegs :=
  match wb with
  | some (base, newBase) => rb.writeReg64 base newBase
  | none => rb

@[simp]
theorem applyToState_applyAddrWritebackPure (rb : MachineRegs) (s : State)
    (wb : Option (Reg × BitVec 64)) :
    (applyAddrWritebackPure rb wb).applyToState s =
      match wb with
      | some (base, newBase) => (rb.applyToState s).writeReg64 base newBase
      | none => rb.applyToState s := by
  cases wb with
  | none => rfl
  | some p => cases p; simp [applyAddrWritebackPure]

/-- Decode `sz` little-endian bytes from `bs` at byte offset `off`, zero-extended or sign-extended
    to 64 bits (matching `Arm64.Mem.readSized`). -/
@[expose] def decodeMemSizedPure (sz : MemWidth) (signed : Bool)
    (bs : List (BitVec 8)) (off : Nat) : BitVec 64 :=
  match sz with
  | .B8  =>
    let b := bs.getD off 0#8
    if signed then b.signExtend 64 else b.zeroExtend 64
  | .H16 =>
    let h := word16OfBytesLE bs off
    if signed then h.signExtend 64 else h.zeroExtend 64
  | .W32 =>
    let w := word32OfBytesLE bs off
    if signed then w.signExtend 64 else w.zeroExtend 64
  | .X64 =>
    word64OfBytesLE bs off

/-- Encode a 64-bit register value into `sz` little-endian bytes (matching `Mem.writeSized`). -/
@[expose] def encodeMemSizedPure (sz : MemWidth) (val : BitVec 64) : List (BitVec 8) :=
  match sz with
  | .B8  => [val.truncate 8]
  | .H16 => leBytes16 (val.truncate 16)
  | .W32 => leBytes32 (val.truncate 32)
  | .X64 => leBytes64 val

/-- Decode `sz` little-endian bytes from `bs` at byte offset `off`, zero-extended to 128 bits
    (matching `Arm64.Mem.readSimdSized`). -/
@[expose] def decodeSimdSizedPure (sz : SimdMemSize)
    (bs : List (BitVec 8)) (off : Nat) : BitVec 128 :=
  match sz with
  | .B8   => (bs.getD off 0#8).zeroExtend 128
  | .H16  => (word16OfBytesLE bs off).zeroExtend 128
  | .S32  => (word32OfBytesLE bs off).zeroExtend 128
  | .D64  => (word64OfBytesLE bs off).zeroExtend 128
  | .Q128 => word128OfBytesLE bs off

/-- Encode a 128-bit SIMD register value into `sz` little-endian bytes
    (matching `Arm64.Mem.writeSimdSized`). -/
@[expose] def encodeSimdSizedPure (sz : SimdMemSize) (val : BitVec 128) : List (BitVec 8) :=
  match sz with
  | .B8   => [val.truncate 8]
  | .H16  => leBytes16 (val.truncate 16)
  | .S32  => leBytes32 (val.truncate 32)
  | .D64  => leBytes64 (val.truncate 64)
  | .Q128 => leBytes128 val

@[simp]
theorem length_encodeMemSizedPure (sz : MemWidth) (val : BitVec 64) :
    (encodeMemSizedPure sz val).length = sz.bytes := by
  cases sz <;> simp [encodeMemSizedPure]

@[simp]
theorem length_encodeSimdSizedPure (sz : SimdMemSize) (val : BitVec 128) :
    (encodeSimdSizedPure sz val).length = sz.bytes := by
  cases sz <;> simp [encodeSimdSizedPure]

/-- Element `MemWidth` of an AdvSIMD `LD1`/`ST1` single-structure transfer. -/
@[expose] def simdLdSt1SingleWidth (opcode : BitVec 3) (size : BitVec 2) : MemWidth :=
  let opcHi := opcode.extractLsb' 1 2
  if opcHi == 0#2 then .B8
  else if opcHi == 1#2 then .H16
  else if size.extractLsb' 0 1 == 0#1 then .W32
  else .X64

/-- Pure register-file update for AdvSIMD `LD1` multiple-structure loads (`simdLoadRegs`). -/
@[expose] def simdLoadRegsPure (sz : SimdMemSize) (bs : List (BitVec 8)) :
    Nat → Nat → BitVec 5 → MachineRegs → MachineRegs
  | 0, _, _, rb => rb
  | k + 1, off, vt, rb =>
    simdLoadRegsPure sz bs k (off + sz.bytes) (vt + 1#5)
      (rb.writeVReg128 vt (decodeSimdSizedPure sz bs off))

/-- Contiguous little-endian byte list produced by `simdStoreRegs`. -/
@[expose] def simdStoreRegsBytes (sz : SimdMemSize) (rd : BitVec 5 → BitVec 128) :
    Nat → BitVec 5 → List (BitVec 8)
  | 0, _ => []
  | k + 1, vt => encodeSimdSizedPure sz (rd vt) ++ simdStoreRegsBytes sz rd k (vt + 1#5)

@[simp]
theorem length_simdStoreRegsBytes (sz : SimdMemSize) (rd : BitVec 5 → BitVec 128) :
    ∀ (k : Nat) (vt : BitVec 5), (simdStoreRegsBytes sz rd k vt).length = k * sz.bytes
  | 0, _ => by simp [simdStoreRegsBytes]
  | k + 1, vt => by
    simp [simdStoreRegsBytes, length_simdStoreRegsBytes sz rd k (vt + 1#5), Nat.add_mul]
    omega

/-- Pure byte payload and post-index byte increment for `Instr.st1SinglePost`. -/
@[expose] def st1SinglePostPayload (q : Bool) (opcode : BitVec 3) (sBit : Bool) (size : BitVec 2)
    (v : BitVec 128) : List (BitVec 8) × BitVec 64 :=
  let opcHi := opcode.extractLsb' 1 2
  let sNat := if sBit then 1 else 0
  let qNat := if q then 1 else 0
  if opcHi == 0#2 then
    let idx := (qNat <<< 3) ||| (sNat <<< 2) ||| size.toNat
    ([(v >>> (idx * 8)).truncate 8], 1#64)
  else if opcHi == 1#2 then
    let idx := (qNat <<< 2) ||| (sNat <<< 1) ||| (size.extractLsb' 1 1).toNat
    (leBytes16 ((v >>> (idx * 16)).truncate 16), 2#64)
  else if (size.extractLsb' 0 1) == 0#1 then
    let idx := (qNat <<< 1) ||| sNat
    (leBytes32 ((v >>> (idx * 32)).truncate 32), 4#64)
  else
    let idx := qNat
    (leBytes64 ((v >>> (idx * 64)).truncate 64), 8#64)

/-! ### Pair-Slice Little-Endian Round-Trip `@[simp]` Lemmas -/

private theorem getD_append_left_lt {α : Type} {xs ys : List α} {i : Nat} (d : α)
    (hi : i < xs.length) :
    (xs ++ ys).getD i d = xs.getD i d := by
  simp [List.getD, List.getElem?_append_left hi]

private theorem getD_append_right_ge {α : Type} {xs ys : List α} {i : Nat} (d : α)
    (hi : xs.length ≤ i) :
    (xs ++ ys).getD i d = ys.getD (i - xs.length) d := by
  simp [List.getD, List.getElem?_append_right hi]

@[simp]
theorem word16OfBytesLE_append_leBytes16_zero (v1 : BitVec 16) (rest : List (BitVec 8)) :
    word16OfBytesLE (leBytes16 v1 ++ rest) 0 = v1 := by
  have hlen : (leBytes16 v1).length = 2 := length_leBytes16 v1
  simp only [word16OfBytesLE, Nat.zero_add]
  rw [getD_append_left_lt 0#8 (by omega), getD_append_left_lt 0#8 (by omega)]
  exact word16OfBytesLE_leBytes16 v1

@[simp]
theorem word16OfBytesLE_append_leBytes16_two (v1 : BitVec 16) (rest : List (BitVec 8)) :
    word16OfBytesLE (leBytes16 v1 ++ rest) 2 = word16OfBytesLE rest 0 := by
  have hlen : (leBytes16 v1).length = 2 := length_leBytes16 v1
  simp only [word16OfBytesLE]
  rw [getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega)]
  simp [hlen]

@[simp]
theorem word32OfBytesLE_append_leBytes32_zero (v1 : BitVec 32) (rest : List (BitVec 8)) :
    word32OfBytesLE (leBytes32 v1 ++ rest) 0 = v1 := by
  have hlen : (leBytes32 v1).length = 4 := length_leBytes32 v1
  simp only [word32OfBytesLE, Nat.zero_add]
  rw [getD_append_left_lt 0#8 (by omega), getD_append_left_lt 0#8 (by omega),
      getD_append_left_lt 0#8 (by omega), getD_append_left_lt 0#8 (by omega)]
  exact word32OfBytesLE_leBytes32 v1

@[simp]
theorem word32OfBytesLE_append_leBytes32_four (v1 : BitVec 32) (rest : List (BitVec 8)) :
    word32OfBytesLE (leBytes32 v1 ++ rest) 4 = word32OfBytesLE rest 0 := by
  have hlen : (leBytes32 v1).length = 4 := length_leBytes32 v1
  simp only [word32OfBytesLE]
  rw [getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega),
      getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega)]
  simp [hlen]

@[simp]
theorem word64OfBytesLE_append_leBytes64_zero (v1 : BitVec 64) (rest : List (BitVec 8)) :
    word64OfBytesLE (leBytes64 v1 ++ rest) 0 = v1 := by
  have hlen : (leBytes64 v1).length = 8 := length_leBytes64 v1
  have h0 : word32OfBytesLE (leBytes64 v1 ++ rest) 0 = word32OfBytesLE (leBytes64 v1) 0 := by
    simp only [word32OfBytesLE, Nat.zero_add]
    rw [getD_append_left_lt 0#8 (by omega), getD_append_left_lt 0#8 (by omega),
        getD_append_left_lt 0#8 (by omega), getD_append_left_lt 0#8 (by omega)]
  have h4 : word32OfBytesLE (leBytes64 v1 ++ rest) 4 = word32OfBytesLE (leBytes64 v1) 4 := by
    simp only [word32OfBytesLE]
    rw [getD_append_left_lt 0#8 (by omega), getD_append_left_lt 0#8 (by omega),
        getD_append_left_lt 0#8 (by omega), getD_append_left_lt 0#8 (by omega)]
  simp only [word64OfBytesLE, Nat.zero_add, h0, h4]
  exact word64OfBytesLE_leBytes64 v1

@[simp]
theorem word64OfBytesLE_append_leBytes64_eight (v1 : BitVec 64) (rest : List (BitVec 8)) :
    word64OfBytesLE (leBytes64 v1 ++ rest) 8 = word64OfBytesLE rest 0 := by
  have hlen : (leBytes64 v1).length = 8 := length_leBytes64 v1
  have h8 : word32OfBytesLE (leBytes64 v1 ++ rest) 8 = word32OfBytesLE rest 0 := by
    simp only [word32OfBytesLE]
    rw [getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega),
        getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega)]
    simp [hlen]
  have h12 : word32OfBytesLE (leBytes64 v1 ++ rest) 12 = word32OfBytesLE rest 4 := by
    simp only [word32OfBytesLE]
    rw [getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega),
        getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega)]
    simp [hlen]
  simp only [word64OfBytesLE, Nat.zero_add]
  rw [h12, h8]

@[simp]
theorem word128OfBytesLE_append_leBytes128_zero (v1 : BitVec 128) (rest : List (BitVec 8)) :
    word128OfBytesLE (leBytes128 v1 ++ rest) 0 = v1 := by
  simp only [leBytes128, List.append_assoc, word128OfBytesLE, Nat.zero_add]
  rw [word64OfBytesLE_append_leBytes64_eight, word64OfBytesLE_append_leBytes64_zero,
      word64OfBytesLE_append_leBytes64_zero]
  simpa [leBytes128, word128OfBytesLE] using word128OfBytesLE_leBytes128 v1

@[simp]
theorem word128OfBytesLE_append_leBytes128_sixteen (v1 : BitVec 128) (rest : List (BitVec 8)) :
    word128OfBytesLE (leBytes128 v1 ++ rest) 16 = word128OfBytesLE rest 0 := by
  have hlen : (leBytes128 v1).length = 16 := length_leBytes128 v1
  have hword32 (k : Nat) :
      word32OfBytesLE (leBytes128 v1 ++ rest) (16 + k) = word32OfBytesLE rest k := by
    simp only [word32OfBytesLE]
    rw [getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega),
        getD_append_right_ge 0#8 (by omega), getD_append_right_ge 0#8 (by omega)]
    have h0 : 16 + k - (leBytes128 v1).length = k := by omega
    have h1 : 16 + k + 1 - (leBytes128 v1).length = k + 1 := by omega
    have h2 : 16 + k + 2 - (leBytes128 v1).length = k + 2 := by omega
    have h3 : 16 + k + 3 - (leBytes128 v1).length = k + 3 := by omega
    rw [h0, h1, h2, h3]
  simp only [word128OfBytesLE, word64OfBytesLE, Nat.zero_add]
  have a0 : word32OfBytesLE (leBytes128 v1 ++ rest) 16 = word32OfBytesLE rest 0 := by
    simpa using hword32 0
  have a4 : word32OfBytesLE (leBytes128 v1 ++ rest) 20 = word32OfBytesLE rest 4 := hword32 4
  have a8 : word32OfBytesLE (leBytes128 v1 ++ rest) 24 = word32OfBytesLE rest 8 := hword32 8
  have a12 : word32OfBytesLE (leBytes128 v1 ++ rest) 28 = word32OfBytesLE rest 12 := hword32 12
  rw [a12, a8, a4, a0]

/-! ## Total Pure Memory Read & Write Evaluators -/

/-- Phase 1 of pure memory load evaluation: given `(pc, inst, rb)`, returns `some (effAddr, width)`
    when `inst` is a pure AArch64 memory load instruction (`LDR*`, `LDUR*`, `LDP`, `LDPSW`, `LDNP`,
    literal `LDR`/`LDRSW`, SIMD/FP `LDR`/`LDUR`/`LDP`/`LDNP`/literal, and AdvSIMD `LD1`/`LD1R`/
    `LD2`–`LD4`), or `none` otherwise.

    Does not inspect `rb.spAligned` so `evalMemReadAddr?` reduces via `rfl`/`whnf` even when
    `rb.sp` is symbolic; `checkMemSPAligned inst rb = true` is checked alongside it. -/
@[expose] def evalMemReadAddr? (pc : BitVec 64) (inst : Instr) (rb : MachineRegs) :
    Option (BitVec 64 × Nat) :=
  match inst with
  | .ldr _w sz _signed _rt addr =>
    let (ea, _) := evalAddrModePure rb addr
    some (ea, sz.bytes)
  | .ldrLit w signed _rt offset =>
    let sz : MemWidth := if signed then .W32 else (w : MemWidth)
    some (pc + offset, sz.bytes)
  | .ldp w signed _rt1 _rt2 addr =>
    let (ea, _) := evalAddrModePure rb addr
    let sz : MemWidth := if signed then .W32 else match w with | .W32 => .W32 | .W64 => .X64
    some (ea, sz.bytes + sz.bytes)
  | .ldnp sz rn _rt _rt2 offset =>
    let msz : MemWidth := match sz with | .X64 => .X64 | _ => .W32
    some (rb.readReg64 rn + offset, msz.bytes + msz.bytes)
  | .ldrSimd sz _vt addr =>
    let (ea, _) := evalAddrModePure rb addr
    some (ea, sz.bytes)
  | .ldrSimdLit sz _vt offset =>
    some (pc + offset, sz.bytes)
  | .ldpSimd sz _vt1 _vt2 addr =>
    let (ea, _) := evalAddrModePure rb addr
    some (ea, sz.bytes + sz.bytes)
  | .ldnpSimd sz _vt1 _vt2 rn offset =>
    some (rb.readReg64 rn + offset, sz.bytes + sz.bytes)
  | .simdLdSt1Single true _q _postIdx _rm opcode sBit size rn _vt =>
    if !validSimdLdSt1Single opcode sBit size then none
    else
      let msz := simdLdSt1SingleWidth opcode size
      some (rb.readReg64 rn, msz.bytes)
  | .simdLdSt1Multi true q _size nregs rn _postIdx _rm _vt =>
    let sz := SimdMemSize.ofQ q
    some (rb.readReg64 rn, nregs * sz.bytes)
  | .simdLdStMulti true q size selem rn _postIdx _rm _vt =>
    if (size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4) then none
    else
      let sz := SimdMemSize.ofQ q
      some (rb.readReg64 rn, selem * sz.bytes)
  | .simdLd1r _q size rn _postIdx _rm _vt =>
    let msz := MemWidth.ofBits size
    some (rb.readReg64 rn, msz.bytes)
  | .simdLd4r _q size rn _postIdx _rm _vt =>
    let msz := MemWidth.ofBits size
    some (rb.readReg64 rn, 4 * msz.bytes)
  | .ldarStlr sz true rn _rt =>
    some (rb.readReg64 rn, sz.bytes)
  | .ldxr sz _acq rn _rt =>
    some (rb.readReg64 rn, sz.bytes)
  | .ldapr sz rn _rt =>
    some (rb.readReg64 rn, sz.bytes)
  | .ldapurStlur sz opc rn _rt offset =>
    if opc == 0#2 then none
    else some (rb.readReg64 rn + offset, sz.bytes)
  | _ => none

/-- Phase 2 of pure memory load evaluation: given the `width`-byte slice `bs` read at `effAddr`,
    computes `some (nextPc, rb')` (including any `.PreIndex` / `.PostIndex` base-register
    writeback) purely from `(pc, inst, rb, bs)`. -/
@[expose] def evalMemReadFinish? (pc : BitVec 64) (inst : Instr) (rb : MachineRegs)
    (bs : List (BitVec 8)) : Option (BitVec 64 × MachineRegs) :=
  match inst with
  | .ldr w sz signed rt addr =>
    let (_, wb) := evalAddrModePure rb addr
    let val := decodeMemSizedPure sz signed bs 0
    let rb1 := applyAddrWritebackPure rb wb
    some (pc + 4#64, rb1.writeReg w rt val)
  | .ldrLit w signed rt _offset =>
    let sz : MemWidth := if signed then .W32 else (w : MemWidth)
    let val := decodeMemSizedPure sz signed bs 0
    some (pc + 4#64, rb.writeReg w rt val)
  | .ldp w signed rt1 rt2 addr =>
    let (_, wb) := evalAddrModePure rb addr
    let sz : MemWidth := if signed then .W32 else match w with | .W32 => .W32 | .W64 => .X64
    let outW : Width := if signed then .W64 else w
    let v1 := decodeMemSizedPure sz signed bs 0
    let v2 := decodeMemSizedPure sz signed bs sz.bytes
    let rb1 := applyAddrWritebackPure rb wb
    let rb2 := rb1.writeReg outW rt1 v1
    some (pc + 4#64, rb2.writeReg outW rt2 v2)
  | .ldnp sz _rn rt rt2 _offset =>
    let w : Width := match sz with | .X64 => .W64 | _ => .W32
    let msz : MemWidth := match w with | .W32 => .W32 | .W64 => .X64
    let v1 := decodeMemSizedPure msz false bs 0
    let v2 := decodeMemSizedPure msz false bs msz.bytes
    let rb1 := rb.writeReg w rt v1
    some (pc + 4#64, rb1.writeReg w rt2 v2)
  | .ldrSimd sz vt addr =>
    let (_, wb) := evalAddrModePure rb addr
    let val := decodeSimdSizedPure sz bs 0
    let rb1 := applyAddrWritebackPure rb wb
    some (pc + 4#64, rb1.writeVReg128 vt val)
  | .ldrSimdLit sz vt _offset =>
    let val := decodeSimdSizedPure sz bs 0
    some (pc + 4#64, rb.writeVReg128 vt val)
  | .ldpSimd sz vt1 vt2 addr =>
    let (_, wb) := evalAddrModePure rb addr
    let v1 := decodeSimdSizedPure sz bs 0
    let v2 := decodeSimdSizedPure sz bs sz.bytes
    let rb1 := applyAddrWritebackPure rb wb
    let rb2 := rb1.writeVReg128 vt1 v1
    some (pc + 4#64, rb2.writeVReg128 vt2 v2)
  | .ldnpSimd sz vt1 vt2 _rn _offset =>
    let v1 := decodeSimdSizedPure sz bs 0
    let v2 := decodeSimdSizedPure sz bs sz.bytes
    let rb1 := rb.writeVReg128 vt1 v1
    some (pc + 4#64, rb1.writeVReg128 vt2 v2)
  | .simdLdSt1Single true q postIdx rm opcode sBit size rn vt =>
    if !validSimdLdSt1Single opcode sBit size then none
    else
      let msz := simdLdSt1SingleWidth opcode size
      let idx := simdLdSt1SingleLaneIdx q opcode sBit size
      let ea := rb.readReg64 rn
      let inc := if rm == 31#5 then BitVec.ofNat 64 msz.bytes else rb.readReg64 (Reg.fromZRBits rm)
      let elem := (decodeMemSizedPure msz false bs 0).zeroExtend 128
      let v' := setSimdLane (rb.readVReg128 vt) (msz.bytes * 8) idx elem
      let rb1 := rb.writeVReg128 vt v'
      some (pc + 4#64, if postIdx then rb1.writeReg64 rn (ea + inc) else rb1)
  | .simdLdSt1Multi true q _size nregs rn postIdx rm vt =>
    let sz := SimdMemSize.ofQ q
    let ea := rb.readReg64 rn
    let total := nregs * sz.bytes
    let rb1 := simdLoadRegsPure sz bs nregs 0 vt rb
    let rb2 :=
      if postIdx then
        let inc := if rm == 31#5 then BitVec.ofNat 64 total else rb.readReg64 (Reg.fromZRBits rm)
        rb1.writeReg64 rn (ea + inc)
      else rb1
    some (pc + 4#64, rb2)
  | .simdLdStMulti true q size selem rn postIdx rm vt =>
    if (size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4) then none
    else
      let sz := SimdMemSize.ofQ q
      let ea := rb.readReg64 rn
      let total := selem * sz.bytes
      let c0 := decodeSimdSizedPure sz bs 0
      let c1 := decodeSimdSizedPure sz bs sz.bytes
      let c2 := if selem >= 3 then decodeSimdSizedPure sz bs (sz.bytes + sz.bytes) else 0#128
      let c3 :=
        if selem >= 4 then decodeSimdSizedPure sz bs (sz.bytes + sz.bytes + sz.bytes) else 0#128
      let rb1 := (rb.writeVReg128 vt (simdDeinterleaveReg q size selem 0 c0 c1 c2 c3)).writeVReg128
        (vt + 1#5) (simdDeinterleaveReg q size selem 1 c0 c1 c2 c3)
      let rb2 := if selem >= 3 then
        rb1.writeVReg128 (vt + 2#5) (simdDeinterleaveReg q size selem 2 c0 c1 c2 c3)
      else rb1
      let rb3 := if selem >= 4 then
        rb2.writeVReg128 (vt + 3#5) (simdDeinterleaveReg q size selem 3 c0 c1 c2 c3)
      else rb2
      let rb4 :=
        if postIdx then
          let inc := if rm == 31#5 then BitVec.ofNat 64 total else rb.readReg64 (Reg.fromZRBits rm)
          rb3.writeReg64 rn (ea + inc)
        else rb3
      some (pc + 4#64, rb4)
  | .simdLd1r q size rn postIdx rm vt =>
    let msz := MemWidth.ofBits size
    let ea := rb.readReg64 rn
    let elem := (decodeMemSizedPure msz false bs 0).zeroExtend 128
    let res := mapSimdLanes q (msz.bytes * 8) 0#128 (fun _ => elem)
    let rb1 := rb.writeVReg128 vt res
    let rb2 :=
      if postIdx then
        let inc := if rm == 31#5 then BitVec.ofNat 64 msz.bytes else rb.readReg64 (Reg.fromZRBits rm)
        rb1.writeReg64 rn (ea + inc)
      else rb1
    some (pc + 4#64, rb2)
  | .simdLd4r q size rn postIdx rm vt =>
    let msz := MemWidth.ofBits size
    let total := 4 * msz.bytes
    let ea := rb.readReg64 rn
    let e0 := replicateSimdElem q msz (decodeMemSizedPure msz false bs 0)
    let e1 := replicateSimdElem q msz (decodeMemSizedPure msz false bs msz.bytes)
    let e2 := replicateSimdElem q msz (decodeMemSizedPure msz false bs (msz.bytes + msz.bytes))
    let e3 := replicateSimdElem q msz (decodeMemSizedPure msz false bs (msz.bytes + msz.bytes + msz.bytes))
    let rb1 := (((rb.writeVReg128 vt e0).writeVReg128 (vt + 1#5) e1).writeVReg128
      (vt + 2#5) e2).writeVReg128 (vt + 3#5) e3
    let rb2 :=
      if postIdx then
        let inc := if rm == 31#5 then BitVec.ofNat 64 total else rb.readReg64 (Reg.fromZRBits rm)
        rb1.writeReg64 rn (ea + inc)
      else rb1
    some (pc + 4#64, rb2)
  | .ldarStlr sz true _rn rt =>
    let w : Width := match sz with | .X64 => .W64 | _ => .W32
    some (pc + 4#64, rb.writeReg w rt (decodeMemSizedPure sz false bs 0))
  | .ldxr sz _acq _rn rt =>
    let w : Width := match sz with | .X64 => .W64 | _ => .W32
    some (pc + 4#64, rb.writeReg w rt (decodeMemSizedPure sz false bs 0))
  | .ldapr sz _rn rt =>
    let w : Width := match sz with | .X64 => .W64 | _ => .W32
    some (pc + 4#64, rb.writeReg w rt (decodeMemSizedPure sz false bs 0))
  | .ldapurStlur sz opc _rn rt _offset =>
    if opc == 0#2 then none
    else if opc == 1#2 then
      let w : Width := match sz with | .X64 => .W64 | _ => .W32
      some (pc + 4#64, rb.writeReg w rt (decodeMemSizedPure sz false bs 0))
    else if opc == 2#2 then
      some (pc + 4#64, rb.writeReg .W64 rt (decodeMemSizedPure sz true bs 0))
    else
      some (pc + 4#64, rb.writeReg .W32 rt (decodeMemSizedPure sz true bs 0))
  | _ => none

/-- Pure memory store evaluator: given `(pc, inst, rb)`, returns `some (effAddr, newBs, nextPc, rb')`
    for all AArch64 general-purpose and SIMD/FP store instructions (`STR*`, `STUR*`, `STP`, `STNP`,
    SIMD/FP `STR`/`STUR`/`STP`/`STNP`, AdvSIMD `ST1`/`ST2`–`ST4`, and `DC ZVA`), or `none`
    otherwise. -/
@[expose] def evalMemWrite? (pc : BitVec 64) (inst : Instr) (rb : MachineRegs) :
    Option (BitVec 64 × List (BitVec 8) × BitVec 64 × MachineRegs) :=
  match inst with
  | .str sz rt addr =>
    let (ea, wb) := evalAddrModePure rb addr
    let newBs := encodeMemSizedPure sz (rb.readReg64 rt)
    some (ea, newBs, pc + 4#64, applyAddrWritebackPure rb wb)
  | .stp w rt1 rt2 addr =>
    let (ea, wb) := evalAddrModePure rb addr
    let sz : MemWidth := match w with | .W32 => .W32 | .W64 => .X64
    let newBs := encodeMemSizedPure sz (rb.readReg64 rt1) ++ encodeMemSizedPure sz (rb.readReg64 rt2)
    some (ea, newBs, pc + 4#64, applyAddrWritebackPure rb wb)
  | .stnp sz rn rt rt2 offset =>
    let msz : MemWidth := match sz with | .X64 => .X64 | _ => .W32
    let ea := rb.readReg64 rn + offset
    let newBs := encodeMemSizedPure msz (rb.readReg64 rt) ++ encodeMemSizedPure msz (rb.readReg64 rt2)
    some (ea, newBs, pc + 4#64, rb)
  | .strSimd sz vt addr =>
    let (ea, wb) := evalAddrModePure rb addr
    let newBs := encodeSimdSizedPure sz (rb.readVReg128 vt)
    some (ea, newBs, pc + 4#64, applyAddrWritebackPure rb wb)
  | .stpSimd sz vt1 vt2 addr =>
    let (ea, wb) := evalAddrModePure rb addr
    let newBs :=
      encodeSimdSizedPure sz (rb.readVReg128 vt1) ++ encodeSimdSizedPure sz (rb.readVReg128 vt2)
    some (ea, newBs, pc + 4#64, applyAddrWritebackPure rb wb)
  | .stnpSimd sz vt1 vt2 rn offset =>
    let ea := rb.readReg64 rn + offset
    let newBs :=
      encodeSimdSizedPure sz (rb.readVReg128 vt1) ++ encodeSimdSizedPure sz (rb.readVReg128 vt2)
    some (ea, newBs, pc + 4#64, rb)
  | .st1SinglePost q rm opcode sBit size rn vt =>
    if !validSimdLdSt1Single opcode sBit size then none
    else
      let ea := rb.readReg64 rn
      let (newBs, stepBytes) := st1SinglePostPayload q opcode sBit size (rb.readVReg128 vt)
      let inc := if rm == 31#5 then stepBytes else rb.readReg64 (Reg.fromZRBits rm)
      some (ea, newBs, pc + 4#64, rb.writeReg64 rn (ea + inc))
  | .simdLdSt1Single false q postIdx rm opcode sBit size rn vt =>
    if !validSimdLdSt1Single opcode sBit size then none
    else
      let msz := simdLdSt1SingleWidth opcode size
      let idx := simdLdSt1SingleLaneIdx q opcode sBit size
      let ea := rb.readReg64 rn
      let inc := if rm == 31#5 then BitVec.ofNat 64 msz.bytes else rb.readReg64 (Reg.fromZRBits rm)
      let lane := (getSimdLane (rb.readVReg128 vt) (msz.bytes * 8) idx).truncate 64
      let newBs := encodeMemSizedPure msz lane
      let rb' := if postIdx then rb.writeReg64 rn (ea + inc) else rb
      some (ea, newBs, pc + 4#64, rb')
  | .simdLdSt1Multi false q _size nregs rn postIdx rm vt =>
    let sz := SimdMemSize.ofQ q
    let ea := rb.readReg64 rn
    let total := nregs * sz.bytes
    let newBs := simdStoreRegsBytes sz rb.readVReg128 nregs vt
    let rb' :=
      if postIdx then
        let inc := if rm == 31#5 then BitVec.ofNat 64 total else rb.readReg64 (Reg.fromZRBits rm)
        rb.writeReg64 rn (ea + inc)
      else rb
    some (ea, newBs, pc + 4#64, rb')
  | .simdLdStMulti false q size selem rn postIdx rm vt =>
    if (size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4) then none
    else
      let sz := SimdMemSize.ofQ q
      let ea := rb.readReg64 rn
      let total := selem * sz.bytes
      let newBs :=
        simdStoreRegsBytes sz (simdInterleaveChunk q size selem vt rb.readVReg128) selem vt
      let rb' :=
        if postIdx then
          let inc := if rm == 31#5 then BitVec.ofNat 64 total else rb.readReg64 (Reg.fromZRBits rm)
          rb.writeReg64 rn (ea + inc)
        else rb
      some (ea, newBs, pc + 4#64, rb')
  | .dcZva rt =>
    let ea := rb.readReg64 rt &&& ~~~63#64
    let newBs := simdStoreRegsBytes .Q128 (fun _ => 0#128) 4 0#5
    some (ea, newBs, pc + 4#64, rb)
  | .ldarStlr sz false rn rt =>
    let ea := rb.readReg64 rn
    let newBs := encodeMemSizedPure sz (rb.readReg64 rt)
    some (ea, newBs, pc + 4#64, rb)
  | .ldapurStlur sz opc rn rt offset =>
    if opc == 0#2 then
      let ea := rb.readReg64 rn + offset
      let newBs := encodeMemSizedPure sz (rb.readReg64 rt)
      some (ea, newBs, pc + 4#64, rb)
    else none
  | _ => none

/-- Unified classifier returning `some (isWrite, effAddr, byteCount)` for any memory instruction
    handled by `evalMemReadAddr?` (`isWrite = false`) or `evalMemWrite?` (`isWrite = true`). -/
@[expose] def evalMemAccessBytes? (pc : BitVec 64) (inst : Instr) (rb : MachineRegs) :
    Option (Bool × BitVec 64 × Nat) :=
  match evalMemReadAddr? pc inst rb with
  | some (ea, width) => some (false, ea, width)
  | none =>
    match evalMemWrite? pc inst rb with
    | some (ea, newBs, _, _) => some (true, ea, newBs.length)
    | none => none

/-! ## Memory Permission & Byte Read/Write Equivalence Lemmas -/

private theorem bv_add_ofNat_succ (addr : BitVec 64) (k : Nat) :
    addr + 1#64 + BitVec.ofNat 64 k = addr + BitVec.ofNat 64 (k + 1) := by
  apply BitVec.eq_of_toNat_eq
  simp [BitVec.toNat_add, BitVec.toNat_ofNat]
  omega

private theorem bv_add_ofNat_add (addr : BitVec 64) (a b : Nat) :
    addr + BitVec.ofNat 64 a + BitVec.ofNat 64 b = addr + BitVec.ofNat 64 (a + b) := by
  apply BitVec.eq_of_toNat_eq
  simp [BitVec.toNat_add, BitVec.toNat_ofNat]
  omega

private theorem allPerm_add (m : Memory) (p : Option Perm → Bool) (addr : BitVec 64) :
    ∀ (n1 n2 : Nat),
      m.allPerm p addr (n1 + n2) =
        (m.allPerm p addr n1 && m.allPerm p (addr + BitVec.ofNat 64 n1) n2)
  | 0, n2 => by simp [Mem.allPerm]
  | n1 + 1, n2 => by
    rw [Nat.succ_add]
    simp only [Mem.allPerm]
    rw [allPerm_add m p (addr + 1#64) n1 n2, bv_add_ofNat_succ, Bool.and_assoc]

private theorem allMetaReadable_add (m : Memory) (addr : BitVec 64) :
    ∀ (n1 n2 : Nat),
      m.allMetaReadable addr (n1 + n2) =
        (m.allMetaReadable addr n1 && m.allMetaReadable (addr + BitVec.ofNat 64 n1) n2)
  | 0, n2 => by simp [Mem.allMetaReadable]
  | n1 + 1, n2 => by
    rw [Nat.succ_add]
    simp only [Mem.allMetaReadable]
    rw [allMetaReadable_add m (addr + 1#64) n1 n2, bv_add_ofNat_succ, Bool.and_assoc]

private theorem canRead_add (m : Memory) (addr : BitVec 64) (n1 n2 : Nat) :
    m.canRead addr (n1 + n2) =
      (m.canRead addr n1 && m.canRead (addr + BitVec.ofNat 64 n1) n2) := by
  simp only [Mem.canRead, allPerm_add, allMetaReadable_add]
  cases m.allPerm (·.r) addr n1 <;>
  cases m.allPerm (·.r) (addr + BitVec.ofNat 64 n1) n2 <;>
  cases m.allMetaReadable addr n1 <;>
  cases m.allMetaReadable (addr + BitVec.ofNat 64 n1) n2 <;> rfl

private theorem canWrite_add (m : Memory) (addr : BitVec 64) (n1 n2 : Nat) :
    m.canWrite addr (n1 + n2) =
      (m.canWrite addr n1 && m.canWrite (addr + BitVec.ofNat 64 n1) n2) := by
  simp only [Mem.canWrite, allPerm_add]

private theorem list_getD_eq_getElem {α : Type} (xs : List α) (d : α) (i : Nat) (hi : i < xs.length) :
    xs.getD i d = xs[i]'hi := by
  simp [List.getD, hi]

private theorem mem_read8_at (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 1 ≤ bs.length) :
    m.read8 (ea + BitVec.ofNat 64 off) = bs.getD off 0#8 := by
  rw [hread8 off (by omega), list_getD_eq_getElem bs 0#8 off (by omega)]

private theorem mem_read16_at (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 2 ≤ bs.length) :
    m.read16 (ea + BitVec.ofNat 64 off) = word16OfBytesLE bs off := by
  simp only [Mem.read16, word16OfBytesLE]
  have h0 : ea + BitVec.ofNat 64 off + 0#64 = ea + BitVec.ofNat 64 off := BitVec.add_zero _
  have h1 : ea + BitVec.ofNat 64 off + 1#64 = ea + BitVec.ofNat 64 (off + 1) :=
    bv_add_ofNat_add ea off 1
  rw [h0, h1, mem_read8_at m ea bs hread8 (by omega), mem_read8_at m ea bs hread8 (by omega)]

private theorem mem_read32_at (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 4 ≤ bs.length) :
    m.read32 (ea + BitVec.ofNat 64 off) = word32OfBytesLE bs off := by
  simp only [Mem.read32, word32OfBytesLE]
  have h0 : ea + BitVec.ofNat 64 off + 0#64 = ea + BitVec.ofNat 64 off := BitVec.add_zero _
  have h1 : ea + BitVec.ofNat 64 off + 1#64 = ea + BitVec.ofNat 64 (off + 1) :=
    bv_add_ofNat_add ea off 1
  have h2 : ea + BitVec.ofNat 64 off + 2#64 = ea + BitVec.ofNat 64 (off + 2) :=
    bv_add_ofNat_add ea off 2
  have h3 : ea + BitVec.ofNat 64 off + 3#64 = ea + BitVec.ofNat 64 (off + 3) :=
    bv_add_ofNat_add ea off 3
  rw [h0, h1, h2, h3,
      mem_read8_at m ea bs hread8 (by omega), mem_read8_at m ea bs hread8 (by omega),
      mem_read8_at m ea bs hread8 (by omega), mem_read8_at m ea bs hread8 (by omega)]

private theorem append32_4x8_eq (hi32 : BitVec 32) (b3 b2 b1 b0 : BitVec 8) :
    (hi32 ++ b3 ++ b2 ++ b1 ++ b0 : BitVec 64) =
      (hi32 ++ (b3 ++ b2 ++ b1 ++ b0 : BitVec 32)) := by
  apply BitVec.eq_of_getLsbD_eq
  intro i _hi
  simp only [BitVec.getLsbD_append]
  by_cases h32 : i < 32
  · simp only [show i - 8 - 8 - 8 < 8 by omega, h32, ↓reduceIte]
  · simp only [show ¬(i < 8) by omega,
               show ¬(i - 8 < 8) by omega,
               show ¬(i - 8 - 8 < 8) by omega,
               show ¬(i - 8 - 8 - 8 < 8) by omega,
               h32, ↓reduceIte]
    exact congrArg hi32.getLsbD (by omega)

private theorem append8_eq_append32x2 (b7 b6 b5 b4 b3 b2 b1 b0 : BitVec 8) :
    (b7 ++ b6 ++ b5 ++ b4 ++ b3 ++ b2 ++ b1 ++ b0 : BitVec 64) =
      ((b7 ++ b6 ++ b5 ++ b4 : BitVec 32) ++ (b3 ++ b2 ++ b1 ++ b0 : BitVec 32)) :=
  append32_4x8_eq (b7 ++ b6 ++ b5 ++ b4) b3 b2 b1 b0

private theorem mem_read64_at (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 8 ≤ bs.length) :
    m.read64 (ea + BitVec.ofNat 64 off) = word64OfBytesLE bs off := by
  simp only [Mem.read64, append8_eq_append32x2, word64OfBytesLE, word32OfBytesLE]
  have h0 : ea + BitVec.ofNat 64 off + 0#64 = ea + BitVec.ofNat 64 off := BitVec.add_zero _
  have h1 : ea + BitVec.ofNat 64 off + 1#64 = ea + BitVec.ofNat 64 (off + 1) := bv_add_ofNat_add ea off 1
  have h2 : ea + BitVec.ofNat 64 off + 2#64 = ea + BitVec.ofNat 64 (off + 2) := bv_add_ofNat_add ea off 2
  have h3 : ea + BitVec.ofNat 64 off + 3#64 = ea + BitVec.ofNat 64 (off + 3) := bv_add_ofNat_add ea off 3
  have h4 : ea + BitVec.ofNat 64 off + 4#64 = ea + BitVec.ofNat 64 (off + 4) := bv_add_ofNat_add ea off 4
  have h5 : ea + BitVec.ofNat 64 off + 5#64 = ea + BitVec.ofNat 64 (off + 4 + 1) := bv_add_ofNat_add ea off 5
  have h6 : ea + BitVec.ofNat 64 off + 6#64 = ea + BitVec.ofNat 64 (off + 4 + 2) := bv_add_ofNat_add ea off 6
  have h7 : ea + BitVec.ofNat 64 off + 7#64 = ea + BitVec.ofNat 64 (off + 4 + 3) := bv_add_ofNat_add ea off 7
  rw [h0, h1, h2, h3, h4, h5, h6, h7,
      mem_read8_at m ea bs hread8 (by omega), mem_read8_at m ea bs hread8 (by omega),
      mem_read8_at m ea bs hread8 (by omega), mem_read8_at m ea bs hread8 (by omega),
      mem_read8_at m ea bs hread8 (by omega), mem_read8_at m ea bs hread8 (by omega),
      mem_read8_at m ea bs hread8 (by omega), mem_read8_at m ea bs hread8 (by omega)]

private theorem mem_read128_at (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 16 ≤ bs.length) :
    m.read128 (ea + BitVec.ofNat 64 off) = word128OfBytesLE bs off := by
  simp only [Mem.read128, word128OfBytesLE]
  have h8 : ea + BitVec.ofNat 64 off + 8#64 = ea + BitVec.ofNat 64 (off + 8) :=
    bv_add_ofNat_add ea off 8
  rw [h8, mem_read64_at m ea bs hread8 (by omega), mem_read64_at m ea bs hread8 (by omega)]

private theorem mem_readSized_at (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    (sz : MemWidth) (signed : Bool) {off : Nat} (hoff : off + sz.bytes ≤ bs.length) :
    m.readSized sz signed (ea + BitVec.ofNat 64 off) = decodeMemSizedPure sz signed bs off := by
  cases sz <;> simp only [MemWidth.bytes] at hoff
  · simp [Mem.readSized, decodeMemSizedPure, mem_read8_at m ea bs hread8 hoff]
  · simp [Mem.readSized, decodeMemSizedPure, mem_read16_at m ea bs hread8 hoff]
  · simp [Mem.readSized, decodeMemSizedPure, mem_read32_at m ea bs hread8 hoff]
  · simp [Mem.readSized, decodeMemSizedPure, mem_read64_at m ea bs hread8 hoff]

theorem mem_readSized_zero (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    (sz : MemWidth) (signed : Bool) (hoff : sz.bytes ≤ bs.length) :
    m.readSized sz signed ea = decodeMemSizedPure sz signed bs 0 := by
  simpa using mem_readSized_at m ea bs hread8 sz signed (off := 0) (by omega)

private theorem mem_readSimdSized_at (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    (sz : SimdMemSize) {off : Nat} (hoff : off + sz.bytes ≤ bs.length) :
    m.readSimdSized sz (ea + BitVec.ofNat 64 off) = decodeSimdSizedPure sz bs off := by
  cases sz <;> simp only [SimdMemSize.bytes] at hoff
  · simp [Mem.readSimdSized, decodeSimdSizedPure, mem_read8_at m ea bs hread8 hoff]
  · simp [Mem.readSimdSized, decodeSimdSizedPure, mem_read16_at m ea bs hread8 hoff]
  · simp [Mem.readSimdSized, decodeSimdSizedPure, mem_read32_at m ea bs hread8 hoff]
  · simp [Mem.readSimdSized, decodeSimdSizedPure, mem_read64_at m ea bs hread8 hoff]
  · simp [Mem.readSimdSized, decodeSimdSizedPure, mem_read128_at m ea bs hread8 hoff]

private theorem mem_readSimdSized_zero (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    (sz : SimdMemSize) (hoff : sz.bytes ≤ bs.length) :
    m.readSimdSized sz ea = decodeSimdSizedPure sz bs 0 := by
  simpa using mem_readSimdSized_at m ea bs hread8 sz (off := 0) (by omega)

theorem mem_writeSized_eq_writeBytes (m : Memory) (addr : BitVec 64)
    (sz : MemWidth) (val : BitVec 64) :
    m.writeSized sz addr val = m.writeBytes addr (encodeMemSizedPure sz val) := by
  cases sz with
  | B8  => rfl
  | H16 => exact mem_write16_eq_writeBytes m addr (val.truncate 16)
  | W32 => exact mem_write32_eq_writeBytes m addr (val.truncate 32)
  | X64 => exact mem_write64_eq_writeBytes m addr val

private theorem mem_writeSimdSized_eq_writeBytes (m : Memory) (addr : BitVec 64)
    (sz : SimdMemSize) (val : BitVec 128) :
    m.writeSimdSized sz addr val = m.writeBytes addr (encodeSimdSizedPure sz val) := by
  cases sz with
  | B8   => rfl
  | H16  => exact mem_write16_eq_writeBytes m addr (val.truncate 16)
  | S32  => exact mem_write32_eq_writeBytes m addr (val.truncate 32)
  | D64  => exact mem_write64_eq_writeBytes m addr (val.truncate 64)
  | Q128 => exact mem_write128_eq_writeBytes m addr val

private theorem simdLoadRegs_eq_pure (sz : SimdMemSize) (m : Memory) (ea : BitVec 64)
    (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi) :
    ∀ (k off : Nat) (vt : BitVec 5) (rb : MachineRegs) (s : State),
      s.mem = m →
      off + k * sz.bytes ≤ bs.length →
      simdLoadRegs sz m k vt (ea + BitVec.ofNat 64 off) (rb.applyToState s) =
        (simdLoadRegsPure sz bs k off vt rb).applyToState s
  | 0, _, _, _, _, _, _ => rfl
  | k + 1, off, vt, rb, s, hmem, hbnd => by
    have hfirst : off + sz.bytes ≤ bs.length := by
      rw [Nat.add_mul, Nat.one_mul] at hbnd; omega
    have hrest : (off + sz.bytes) + k * sz.bytes ≤ bs.length := by
      rw [Nat.add_mul, Nat.one_mul] at hbnd; omega
    simp only [simdLoadRegs, simdLoadRegsPure]
    rw [mem_readSimdSized_at m ea bs hread8 sz hfirst,
        ← MachineRegs.applyToState_writeVReg128,
        bv_add_ofNat_add ea off sz.bytes]
    exact simdLoadRegs_eq_pure sz m ea bs hread8 k (off + sz.bytes) (vt + 1#5)
      (rb.writeVReg128 vt (decodeSimdSizedPure sz bs off)) s hmem hrest

private theorem simdStoreRegs_eq_writeBytes (sz : SimdMemSize) (rd : BitVec 5 → BitVec 128) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (m : Memory),
      simdStoreRegs sz rd k vt ea m = m.writeBytes ea (simdStoreRegsBytes sz rd k vt)
  | 0, _, _, _ => rfl
  | k + 1, vt, ea, m => by
    simp only [simdStoreRegs, simdStoreRegsBytes]
    rw [mem_writeSimdSized_eq_writeBytes, simdStoreRegs_eq_writeBytes sz rd k]
    have hlen : BitVec.ofNat 64 sz.bytes = BitVec.ofNat 64 (encodeSimdSizedPure sz (rd vt)).length :=
      congrArg (BitVec.ofNat 64) (length_encodeSimdSizedPure sz (rd vt)).symm
    rw [hlen, mem_writeBytes_append]

/-! ## Per-Instruction Soundness Lemmas -/

@[simp] private theorem advancePC_eq_setPC' (s : State) : s.advancePC = s.setPC (s.pc + 4#64) := rfl
@[simp] private theorem pc_setMem (s : State) (m : Memory) : (s.setMem m).pc = s.pc := rfl
@[simp] private theorem pc_writeReg64 (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg64 r v).pc = s.pc := by
  cases r <;> simp [CpuState.writeReg64]
@[simp] private theorem pc_writeReg (s : State) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.writeReg w r v).pc = s.pc := by
  cases w <;> simp [CpuState.writeReg]
@[simp] private theorem pc_writeVReg128 (s : State) (vt : VReg) (v : BitVec 128) :
    (s.writeVReg128 vt v).pc = s.pc := rfl

private theorem state_eq_applyToState_ofState (s : State) :
    s = (MachineRegs.ofState s).applyToState s :=
  (MachineRegs.applyToState_ofState s).symm

private theorem setMem_eq_applyToState_ofState (s : State) (m : Memory) :
    s.setMem m = (MachineRegs.ofState s).applyToState (s.setMem m) := by
  have h := (MachineRegs.applyToState_ofState (s.setMem m)).symm
  simpa using h

private theorem execLdr_read_eq {pc : BitVec 64} {s : State}
    {w : Width} {sz : MemWidth} {signed : Bool} {rt : Reg} {addr : AddrMode}
    {bs : List (BitVec 8)}
    (hpc : s.pc = pc)
    (hsp : checkAddrSPAlignedPure (MachineRegs.ofState s) addr = true)
    (hlen : bs.length = sz.bytes)
    (hcan : s.mem.canRead (evalAddrModePure (MachineRegs.ofState s) addr).1 bs.length = true)
    (hread8 : ∀ (i : Nat) (hi : i < bs.length),
      s.mem.read8 ((evalAddrModePure (MachineRegs.ofState s) addr).1 + BitVec.ofNat 64 i) =
        bs[i]'hi) :
    execLdr w sz signed rt addr s =
      (((applyAddrWritebackPure (MachineRegs.ofState s)
          (evalAddrModePure (MachineRegs.ofState s) addr).2).writeReg w rt
            (decodeMemSizedPure sz signed bs 0)).applyToState s).setPC (pc + 4#64) := by
  have hsp' : checkAddrSPAligned s addr = true := by simpa using hsp
  have hcan' : s.mem.canRead (evalAddrMode s addr).1 sz.bytes = true := by
    simpa [hlen] using hcan
  have hread_eq :
      s.mem.readSized sz signed (evalAddrMode s addr).1 = decodeMemSizedPure sz signed bs 0 := by
    rw [← evalAddrModePure_ofState]
    exact mem_readSized_zero s.mem _ bs hread8 sz signed (by omega)
  simp only [execLdr, hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
             hcan', hread_eq, MachineRegs.applyToState_writeReg,
             applyToState_applyAddrWritebackPure, MachineRegs.applyToState_ofState,
             evalAddrModePure_ofState]
  cases hc : (evalAddrMode s addr).2 with
  | none => simp [hpc]
  | some p => cases p; simp [hpc]

private theorem execLdrLit_read_eq {pc : BitVec 64} {s : State}
    {w : Width} {sz : MemWidth} {signed : Bool} {rt : Reg} {offset : BitVec 64}
    {bs : List (BitVec 8)}
    (hpc : s.pc = pc)
    (hlen : bs.length = sz.bytes)
    (hcan : s.mem.canRead (pc + offset) bs.length = true)
    (hread8 : ∀ (i : Nat) (hi : i < bs.length),
      s.mem.read8 ((pc + offset) + BitVec.ofNat 64 i) = bs[i]'hi) :
    execLdrLit w sz signed rt offset s =
      (((MachineRegs.ofState s).writeReg w rt
          (decodeMemSizedPure sz signed bs 0)).applyToState s).setPC (pc + 4#64) := by
  have hcan' : s.mem.canRead (pc + offset) sz.bytes = true := by simpa [hlen] using hcan
  have hread_eq : s.mem.readSized sz signed (pc + offset) = decodeMemSizedPure sz signed bs 0 :=
    mem_readSized_zero s.mem (pc + offset) bs hread8 sz signed (by omega)
  simp only [execLdrLit, hpc, hcan', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
             hread_eq, MachineRegs.applyToState_writeReg, MachineRegs.applyToState_ofState,
             advancePC_eq_setPC', pc_writeReg]

@[simp] private theorem pc_applyToState (rb : MachineRegs) (s : State) :
    (rb.applyToState s).pc = s.pc := rfl

private def ldpMemWidth (w : Width) (signed : Bool) : MemWidth :=
  if signed then .W32 else match w with | .W32 => .W32 | .W64 => .X64

private theorem execLdp_read_eq {pc : BitVec 64} {s : State}
    {w : Width} {signed : Bool} {rt1 rt2 : Reg} {addr : AddrMode} {bs : List (BitVec 8)}
    (hpc : s.pc = pc)
    (hsp : checkAddrSPAlignedPure (MachineRegs.ofState s) addr = true)
    (hlen : bs.length = (ldpMemWidth w signed).bytes + (ldpMemWidth w signed).bytes)
    (hcan : s.mem.canRead (evalAddrModePure (MachineRegs.ofState s) addr).1 bs.length = true)
    (hread8 : ∀ (i : Nat) (hi : i < bs.length),
      s.mem.read8 ((evalAddrModePure (MachineRegs.ofState s) addr).1 + BitVec.ofNat 64 i) =
        bs[i]'hi) :
    execLdp w signed rt1 rt2 addr s =
      ((((applyAddrWritebackPure (MachineRegs.ofState s)
            (evalAddrModePure (MachineRegs.ofState s) addr).2).writeReg
              (if signed then .W64 else w) rt1
              (decodeMemSizedPure (ldpMemWidth w signed) signed bs 0)).writeReg
          (if signed then .W64 else w) rt2
          (decodeMemSizedPure (ldpMemWidth w signed) signed bs
            (ldpMemWidth w signed).bytes)).applyToState
        s).setPC (pc + 4#64) := by
  have hsp' : checkAddrSPAligned s addr = true := by simpa using hsp
  cases signed <;> cases w
  · have hlen' : bs.length = 4 + 4 := hlen
    dsimp only [ldpMemWidth, MemWidth.bytes]
    have hcan2 :
        (s.mem.canRead (evalAddrMode s addr).1 4 &&
         s.mem.canRead ((evalAddrMode s addr).1 + 4#64) 4) = true := by
      rw [← canRead_add s.mem (evalAddrMode s addr).1 4 4, ← evalAddrModePure_ofState, ← hlen']
      exact hcan
    have hv1 : s.mem.readSized .W32 false (evalAddrMode s addr).1 = decodeMemSizedPure .W32 false bs 0 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_zero s.mem _ bs hread8 .W32 false (by dsimp [MemWidth.bytes]; omega)
    have hv2 : s.mem.readSized .W32 false ((evalAddrMode s addr).1 + 4#64) =
        decodeMemSizedPure .W32 false bs 4 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_at s.mem _ bs hread8 .W32 false (off := 4) (by dsimp [MemWidth.bytes]; omega)
    dsimp only [execLdp, MemWidth.bytes]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hv1, hv2,
               MachineRegs.applyToState_writeReg, applyToState_applyAddrWritebackPure,
               MachineRegs.applyToState_ofState, evalAddrModePure_ofState]
    cases (evalAddrMode s addr).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]
  · have hlen' : bs.length = 8 + 8 := hlen
    dsimp only [ldpMemWidth, MemWidth.bytes]
    have hcan2 :
        (s.mem.canRead (evalAddrMode s addr).1 8 &&
         s.mem.canRead ((evalAddrMode s addr).1 + 8#64) 8) = true := by
      rw [← canRead_add s.mem (evalAddrMode s addr).1 8 8, ← evalAddrModePure_ofState, ← hlen']
      exact hcan
    have hv1 : s.mem.readSized .X64 false (evalAddrMode s addr).1 = decodeMemSizedPure .X64 false bs 0 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_zero s.mem _ bs hread8 .X64 false (by dsimp [MemWidth.bytes]; omega)
    have hv2 : s.mem.readSized .X64 false ((evalAddrMode s addr).1 + 8#64) =
        decodeMemSizedPure .X64 false bs 8 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_at s.mem _ bs hread8 .X64 false (off := 8) (by dsimp [MemWidth.bytes]; omega)
    dsimp only [execLdp, MemWidth.bytes]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hv1, hv2,
               MachineRegs.applyToState_writeReg, applyToState_applyAddrWritebackPure,
               MachineRegs.applyToState_ofState, evalAddrModePure_ofState]
    cases (evalAddrMode s addr).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]
  · have hlen' : bs.length = 4 + 4 := hlen
    dsimp only [ldpMemWidth, MemWidth.bytes]
    have hcan2 :
        (s.mem.canRead (evalAddrMode s addr).1 4 &&
         s.mem.canRead ((evalAddrMode s addr).1 + 4#64) 4) = true := by
      rw [← canRead_add s.mem (evalAddrMode s addr).1 4 4, ← evalAddrModePure_ofState, ← hlen']
      exact hcan
    have hv1 : s.mem.readSized .W32 true (evalAddrMode s addr).1 = decodeMemSizedPure .W32 true bs 0 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_zero s.mem _ bs hread8 .W32 true (by dsimp [MemWidth.bytes]; omega)
    have hv2 : s.mem.readSized .W32 true ((evalAddrMode s addr).1 + 4#64) =
        decodeMemSizedPure .W32 true bs 4 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_at s.mem _ bs hread8 .W32 true (off := 4) (by dsimp [MemWidth.bytes]; omega)
    dsimp only [execLdp, MemWidth.bytes]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hv1, hv2,
               MachineRegs.applyToState_writeReg, applyToState_applyAddrWritebackPure,
               MachineRegs.applyToState_ofState, evalAddrModePure_ofState]
    cases (evalAddrMode s addr).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]
  · have hlen' : bs.length = 4 + 4 := hlen
    dsimp only [ldpMemWidth, MemWidth.bytes]
    have hcan2 :
        (s.mem.canRead (evalAddrMode s addr).1 4 &&
         s.mem.canRead ((evalAddrMode s addr).1 + 4#64) 4) = true := by
      rw [← canRead_add s.mem (evalAddrMode s addr).1 4 4, ← evalAddrModePure_ofState, ← hlen']
      exact hcan
    have hv1 : s.mem.readSized .W32 true (evalAddrMode s addr).1 = decodeMemSizedPure .W32 true bs 0 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_zero s.mem _ bs hread8 .W32 true (by dsimp [MemWidth.bytes]; omega)
    have hv2 : s.mem.readSized .W32 true ((evalAddrMode s addr).1 + 4#64) =
        decodeMemSizedPure .W32 true bs 4 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSized_at s.mem _ bs hread8 .W32 true (off := 4) (by dsimp [MemWidth.bytes]; omega)
    dsimp only [execLdp, MemWidth.bytes]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hv1, hv2,
               MachineRegs.applyToState_writeReg, applyToState_applyAddrWritebackPure,
               MachineRegs.applyToState_ofState, evalAddrModePure_ofState]
    cases (evalAddrMode s addr).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]

/-- Exact state-equality theorem for any load handled by `evalMemReadAddr?` + `evalMemReadFinish?`. -/
theorem evalMemRead_evalInst_eq {prog : Program} {pc nextPc addr : BitVec 64}
    {inst : Instr} {rb rb' : MachineRegs} {width : Nat} {bs : List (BitVec 8)}
    {s : State}
    (hpc : s.pc = pc)
    (hrb : MachineRegs.ofState s = rb)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? pc inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? pc inst rb bs = some (nextPc, rb'))
    (hcan : s.mem.canRead addr bs.length = true)
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) :
    prog.evalInst inst s = (rb'.applyToState s).setPC nextPc := by
  subst hrb
  dsimp only [evalMemReadAddr?] at had
  split at had
  · rename_i w sz signed rt addrMode
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    exact execLdr_read_eq hpc hsp hlen hcan hread8
  · rename_i w signed rt offset
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    exact execLdrLit_read_eq hpc hlen hcan hread8
  · rename_i w signed rt1 rt2 addrMode
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    exact execLdp_read_eq hpc hsp hlen hcan hread8
  · rename_i sz rn rt rt2 offset
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    cases sz
    · exact execLdp_read_eq (w := .W32) (signed := false) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hlen hcan hread8
    · exact execLdp_read_eq (w := .W32) (signed := false) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hlen hcan hread8
    · exact execLdp_read_eq (w := .W32) (signed := false) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hlen hcan hread8
    · exact execLdp_read_eq (w := .W64) (signed := false) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hlen hcan hread8
  · rename_i sz vt addrMode
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    have hsp' : checkAddrSPAligned s addrMode = true := by simpa [checkMemSPAligned] using hsp
    have hcan' : s.mem.canRead (evalAddrMode s addrMode).1 sz.bytes = true := by
      simpa [hlen] using hcan
    have hv : s.mem.readSimdSized sz (evalAddrMode s addrMode).1 = decodeSimdSizedPure sz bs 0 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSimdSized_zero s.mem _ bs hread8 sz (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
               hcan', hv, MachineRegs.applyToState_writeVReg128,
               applyToState_applyAddrWritebackPure, MachineRegs.applyToState_ofState,
               evalAddrModePure_ofState]
    cases (evalAddrMode s addrMode).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]
  · rename_i sz vt offset
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    have hcan' : s.mem.canRead (pc + offset) sz.bytes = true := by simpa [hlen] using hcan
    have hv : s.mem.readSimdSized sz (pc + offset) = decodeSimdSizedPure sz bs 0 :=
      mem_readSimdSized_zero s.mem _ bs hread8 sz (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hpc, hcan', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hv,
               MachineRegs.applyToState_writeVReg128, MachineRegs.applyToState_ofState,
               advancePC_eq_setPC', pc_writeVReg128]
  · rename_i sz vt1 vt2 addrMode
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    have hsp' : checkAddrSPAligned s addrMode = true := by simpa [checkMemSPAligned] using hsp
    have hcan2 :
        (s.mem.canRead (evalAddrMode s addrMode).1 sz.bytes &&
         s.mem.canRead ((evalAddrMode s addrMode).1 + BitVec.ofNat 64 sz.bytes) sz.bytes) = true := by
      rw [← canRead_add, ← evalAddrModePure_ofState]
      simpa [hlen] using hcan
    have hv1 : s.mem.readSimdSized sz (evalAddrMode s addrMode).1 = decodeSimdSizedPure sz bs 0 := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSimdSized_zero s.mem _ bs hread8 sz (by omega)
    have hv2 :
        s.mem.readSimdSized sz ((evalAddrMode s addrMode).1 + BitVec.ofNat 64 sz.bytes) =
          decodeSimdSizedPure sz bs sz.bytes := by
      rw [← evalAddrModePure_ofState]
      exact mem_readSimdSized_at s.mem _ bs hread8 sz (by omega)
    cases sz <;> (
      dsimp only [CpuProgram.evalInst, execInstWithSvc, SimdMemSize.bytes] at hcan2 hv2 ⊢
      simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hv1, hv2,
                 MachineRegs.applyToState_writeVReg128,
                 applyToState_applyAddrWritebackPure, MachineRegs.applyToState_ofState,
                 evalAddrModePure_ofState]
      cases (evalAddrMode s addrMode).2 with
      | none => simp [hpc]
      | some p => cases p; simp [hpc])
  · rename_i sz vt1 vt2 rn offset
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    rw [MachineRegs.readReg64_ofState] at hcan hread8
    have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
    have hcan2 :
        (s.mem.canRead (s.readReg64 rn + offset) sz.bytes &&
         s.mem.canRead (s.readReg64 rn + offset + BitVec.ofNat 64 sz.bytes) sz.bytes) = true := by
      rw [← canRead_add]; simpa [hlen] using hcan
    have hv1 : s.mem.readSimdSized sz (s.readReg64 rn + offset) = decodeSimdSizedPure sz bs 0 :=
      mem_readSimdSized_zero s.mem _ bs hread8 sz (by omega)
    have hv2 :
        s.mem.readSimdSized sz (s.readReg64 rn + offset + BitVec.ofNat 64 sz.bytes) =
          decodeSimdSizedPure sz bs sz.bytes :=
      mem_readSimdSized_at s.mem _ bs hread8 sz (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hv1, hv2,
               MachineRegs.applyToState_writeVReg128, MachineRegs.applyToState_ofState,
               advancePC_eq_setPC', pc_writeVReg128, hpc]
  · rename_i q postIdx rm opcode sBit size rn vt
    cases hval : validSimdLdSt1Single opcode sBit size
    · simp [hval] at had
    · simp only [hval, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at had
      injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
      dsimp only [evalMemReadFinish?] at hfin
      simp only [hval, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hfin
      injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
      rw [MachineRegs.readReg64_ofState] at hcan hread8
      have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
      have hcan' : s.mem.canRead (s.readReg64 rn) (simdLdSt1SingleWidth opcode size).bytes = true := by
        simpa [hlen] using hcan
      have hv :
          s.mem.readSized (simdLdSt1SingleWidth opcode size) false (s.readReg64 rn) =
            decodeMemSizedPure (simdLdSt1SingleWidth opcode size) false bs 0 :=
        mem_readSized_zero s.mem _ bs hread8 (simdLdSt1SingleWidth opcode size) false (by omega)
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      change (if !validSimdLdSt1Single opcode sBit size then _
              else if !checkRegSPAligned s rn then _
              else
                let msz := simdLdSt1SingleWidth opcode size
                if !(s.mem.canRead (s.readReg64 rn) msz.bytes) then
                  s.setStatus (.Exception "permission fault")
                else
                  let elem := (s.mem.readSized msz false (s.readReg64 rn)).zeroExtend 128
                  let v' := setSimdLane (s.readVReg128 vt) (msz.bytes * 8)
                    (simdLdSt1SingleLaneIdx q opcode sBit size) elem
                  let s1 := s.writeVReg128 vt v'
                  let inc := if rm == 31#5 then BitVec.ofNat 64 msz.bytes else s.readReg64 (Reg.fromZRBits rm)
                  if postIdx then (s1.writeReg64 rn (s.readReg64 rn + inc)).advancePC else s1.advancePC) = _
      dsimp only
      simp only [hval, hsp', hcan', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hv]
      cases postIdx <;>
        simp only [↓reduceIte, Bool.false_eq_true,
                   MachineRegs.applyToState_writeReg64, MachineRegs.applyToState_writeVReg128,
                   MachineRegs.applyToState_ofState, MachineRegs.readReg64_ofState,
                   MachineRegs.readVReg128_ofState, advancePC_eq_setPC',
                   pc_writeReg64, pc_writeVReg128, hpc]
  · rename_i q _size nregs rn postIdx rm vt
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    rw [MachineRegs.readReg64_ofState] at hcan hread8
    have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
    have hcan' : s.mem.canRead (s.readReg64 rn) (nregs * (SimdMemSize.ofQ q).bytes) = true := by
      simpa [hlen] using hcan
    have hload :
        simdLoadRegs (SimdMemSize.ofQ q) s.mem nregs vt (s.readReg64 rn) s =
          (simdLoadRegsPure (SimdMemSize.ofQ q) bs nregs 0 vt (MachineRegs.ofState s)).applyToState s := by
      conv => lhs; arg 6; rw [state_eq_applyToState_ofState s]
      simpa using simdLoadRegs_eq_pure (SimdMemSize.ofQ q) s.mem (s.readReg64 rn) bs hread8
        nregs 0 vt (MachineRegs.ofState s) s rfl (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan', hload]
    cases postIdx <;>
      simp only [↓reduceIte, Bool.false_eq_true,
                 MachineRegs.applyToState_writeReg64, MachineRegs.readReg64_ofState,
                 advancePC_eq_setPC', pc_writeReg64, pc_applyToState, hpc]
  · rename_i q size selem rn postIdx rm vt
    cases hbad : ((size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4))
    · simp only [hbad, Bool.false_eq_true, ↓reduceIte] at had
      injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
      dsimp only [evalMemReadFinish?] at hfin
      simp only [hbad, Bool.false_eq_true, ↓reduceIte] at hfin
      injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
      rw [MachineRegs.readReg64_ofState] at hcan hread8
      have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
      have hselem : selem = 2 ∨ selem = 3 ∨ selem = 4 := by
        revert hbad
        simp only [Bool.or_eq_false_iff, Bool.not_eq_false', Bool.or_eq_true, beq_iff_eq]
        rintro ⟨_, (h2 | h3) | h4⟩
        · exact Or.inl h2
        · exact Or.inr (Or.inl h3)
        · exact Or.inr (Or.inr h4)
      have hcan' : s.mem.canRead (s.readReg64 rn) (selem * (SimdMemSize.ofQ q).bytes) = true := by
        simpa [hlen] using hcan
      have hc0 :
          s.mem.readSimdSized (SimdMemSize.ofQ q) (s.readReg64 rn) =
            decodeSimdSizedPure (SimdMemSize.ofQ q) bs 0 := by
        rcases hselem with rfl | rfl | rfl <;>
          exact mem_readSimdSized_zero s.mem _ bs hread8 (SimdMemSize.ofQ q) (by omega)
      have hc1 :
          s.mem.readSimdSized (SimdMemSize.ofQ q)
              (s.readReg64 rn + BitVec.ofNat 64 (SimdMemSize.ofQ q).bytes) =
            decodeSimdSizedPure (SimdMemSize.ofQ q) bs (SimdMemSize.ofQ q).bytes := by
        rcases hselem with rfl | rfl | rfl <;>
          exact mem_readSimdSized_at s.mem _ bs hread8 (SimdMemSize.ofQ q) (by omega)
      have hc2 :
          (if selem >= 3 then
             s.mem.readSimdSized (SimdMemSize.ofQ q)
               (s.readReg64 rn + BitVec.ofNat 64 (SimdMemSize.ofQ q).bytes +
                BitVec.ofNat 64 (SimdMemSize.ofQ q).bytes)
           else 0#128) =
          (if selem >= 3 then
             decodeSimdSizedPure (SimdMemSize.ofQ q) bs
               ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)
           else 0#128) := by
        rcases hselem with rfl | rfl | rfl
        · rfl
        · simp only [bv_add_ofNat_add]
          exact mem_readSimdSized_at s.mem _ bs hread8 (SimdMemSize.ofQ q) (by omega)
        · simp only [bv_add_ofNat_add]
          exact mem_readSimdSized_at s.mem _ bs hread8 (SimdMemSize.ofQ q) (by omega)
      have hc3 :
          (if selem >= 4 then
             s.mem.readSimdSized (SimdMemSize.ofQ q)
               (s.readReg64 rn + BitVec.ofNat 64 (SimdMemSize.ofQ q).bytes +
                BitVec.ofNat 64 (SimdMemSize.ofQ q).bytes +
                BitVec.ofNat 64 (SimdMemSize.ofQ q).bytes)
           else 0#128) =
          (if selem >= 4 then
             decodeSimdSizedPure (SimdMemSize.ofQ q) bs
               ((SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes + (SimdMemSize.ofQ q).bytes)
           else 0#128) := by
        rcases hselem with rfl | rfl | rfl
        · rfl
        · rfl
        · simp only [bv_add_ofNat_add]
          exact mem_readSimdSized_at s.mem _ bs hread8 (SimdMemSize.ofQ q) (by omega)
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hbad, hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan',
                 hc0, hc1, hc2, hc3]
      rcases hselem with rfl | rfl | rfl <;> cases postIdx <;>
        simp only [↓reduceIte, Bool.false_eq_true,
                   (by decide : ¬(2 ≥ 3)), (by decide : ¬(2 ≥ 4)),
                   (by decide : 3 ≥ 3), (by decide : ¬(3 ≥ 4)),
                   (by decide : 4 ≥ 3), (by decide : 4 ≥ 4),
                   MachineRegs.applyToState_writeReg64, MachineRegs.applyToState_writeVReg128,
                   MachineRegs.applyToState_ofState, MachineRegs.readReg64_ofState,
                   advancePC_eq_setPC', pc_writeReg64, pc_writeVReg128, hpc]
    · simp only [hbad, ↓reduceIte] at had; cases had
  · rename_i q size rn postIdx rm vt
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    rw [MachineRegs.readReg64_ofState] at hcan hread8
    have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
    have hcan' : s.mem.canRead (s.readReg64 rn) (MemWidth.ofBits size).bytes = true := by
      simpa [hlen] using hcan
    have hv : s.mem.readSized (MemWidth.ofBits size) false (s.readReg64 rn) =
        decodeMemSizedPure (MemWidth.ofBits size) false bs 0 :=
      mem_readSized_zero s.mem _ bs hread8 (MemWidth.ofBits size) false (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan', hv]
    cases postIdx <;>
      simp only [↓reduceIte, Bool.false_eq_true,
                 MachineRegs.applyToState_writeReg64, MachineRegs.applyToState_writeVReg128,
                 MachineRegs.applyToState_ofState, MachineRegs.readReg64_ofState,
                 advancePC_eq_setPC', pc_writeReg64, pc_writeVReg128, hpc]
  · rename_i q size rn postIdx rm vt
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    generalize MemWidth.ofBits size = msz at hlen hfin ⊢
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    rw [MachineRegs.readReg64_ofState] at hcan hread8
    have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
    have hcan' : s.mem.canRead (s.readReg64 rn) (4 * msz.bytes) = true := by
      simpa [hlen] using hcan
    have hpos : 1 ≤ msz.bytes := by cases msz <;> decide
    have hstep2 : BitVec.ofNat 64 msz.bytes + BitVec.ofNat 64 msz.bytes =
        BitVec.ofNat 64 (msz.bytes + msz.bytes) := by
      cases msz <;> rfl
    have hstep3 : BitVec.ofNat 64 msz.bytes + BitVec.ofNat 64 msz.bytes + BitVec.ofNat 64 msz.bytes =
        BitVec.ofNat 64 (msz.bytes + msz.bytes + msz.bytes) := by
      cases msz <;> rfl
    have hv0 : s.mem.readSized msz false (s.readReg64 rn + 0#64) =
        decodeMemSizedPure msz false bs 0 := by
      rw [BitVec.add_zero]
      exact mem_readSized_zero s.mem _ bs hread8 msz false (by omega)
    have hv1 : s.mem.readSized msz false (s.readReg64 rn + BitVec.ofNat 64 msz.bytes) =
        decodeMemSizedPure msz false bs msz.bytes :=
      mem_readSized_at s.mem _ bs hread8 msz false (by omega)
    have hv2 : s.mem.readSized msz false
        (s.readReg64 rn + (BitVec.ofNat 64 msz.bytes + BitVec.ofNat 64 msz.bytes)) =
        decodeMemSizedPure msz false bs (msz.bytes + msz.bytes) := by
      rw [hstep2]
      exact mem_readSized_at s.mem _ bs hread8 msz false (by omega)
    have hv3 : s.mem.readSized msz false
        (s.readReg64 rn + (BitVec.ofNat 64 msz.bytes + BitVec.ofNat 64 msz.bytes + BitVec.ofNat 64 msz.bytes)) =
        decodeMemSizedPure msz false bs (msz.bytes + msz.bytes + msz.bytes) := by
      rw [hstep3]
      exact mem_readSized_at s.mem _ bs hread8 msz false (by omega)
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    change (if !s.mem.canRead (s.readReg64 rn) (4 * msz.bytes) then _ else _) = _
    simp only [hcan', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hv0, hv1, hv2, hv3]
    cases postIdx <;>
      simp only [↓reduceIte, Bool.false_eq_true,
                 MachineRegs.applyToState_writeReg64, MachineRegs.applyToState_writeVReg128,
                 MachineRegs.applyToState_ofState, MachineRegs.readReg64_ofState,
                 advancePC_eq_setPC', pc_writeReg64, pc_writeVReg128, hpc]
  · rename_i sz rn rt
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    rw [MachineRegs.readReg64_ofState] at hcan hread8
    have hsp_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn) = true := by
      simpa [checkMemSPAligned, Bool.and_eq_true] using hsp
    have hcan' : s.mem.canRead (s.readReg64 rn) sz.bytes = true := by simpa [hlen] using hcan
    have hv : s.mem.readSized sz false (s.readReg64 rn) = decodeMemSizedPure sz false bs 0 :=
      mem_readSized_zero s.mem _ bs hread8 sz false (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp_pair.1, hsp_pair.2, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan', hv,
               MachineRegs.applyToState_writeReg, MachineRegs.applyToState_ofState,
               advancePC_eq_setPC', pc_writeReg, hpc]; rfl
  · rename_i sz acq rn rt
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    rw [MachineRegs.readReg64_ofState] at hcan hread8
    have hsp_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn) = true := by
      simpa [checkMemSPAligned, Bool.and_eq_true] using hsp
    have hcan' : s.mem.canRead (s.readReg64 rn) sz.bytes = true := by simpa [hlen] using hcan
    have hv : s.mem.readSized sz false (s.readReg64 rn) = decodeMemSizedPure sz false bs 0 :=
      mem_readSized_zero s.mem _ bs hread8 sz false (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp_pair.1, hsp_pair.2, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan', hv,
               MachineRegs.applyToState_writeReg, MachineRegs.applyToState_ofState,
               advancePC_eq_setPC', pc_writeReg, hpc]; rfl
  · rename_i sz rn rt
    injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    dsimp only [evalMemReadFinish?] at hfin
    injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
    rw [MachineRegs.readReg64_ofState] at hcan hread8
    have hsp_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn) = true := by
      simpa [checkMemSPAligned, Bool.and_eq_true] using hsp
    have hcan' : s.mem.canRead (s.readReg64 rn) sz.bytes = true := by simpa [hlen] using hcan
    have hv : s.mem.readSized sz false (s.readReg64 rn) = decodeMemSizedPure sz false bs 0 :=
      mem_readSized_zero s.mem _ bs hread8 sz false (by omega)
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp_pair.1, hsp_pair.2, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan', hv,
               MachineRegs.applyToState_writeReg, MachineRegs.applyToState_ofState,
               advancePC_eq_setPC', pc_writeReg, hpc]; rfl
  · rename_i sz opc rn rt offset
    cases hopc0 : (opc == 0#2)
    · simp only [hopc0, Bool.false_eq_true, ↓reduceIte] at had
      injection had with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
      dsimp only [evalMemReadFinish?] at hfin
      simp only [hopc0, Bool.false_eq_true, ↓reduceIte] at hfin
      rw [MachineRegs.readReg64_ofState] at hcan hread8
      have hsp_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn + offset) = true := by
        simpa [checkMemSPAligned, Bool.and_eq_true] using hsp
      have hcan' : s.mem.canRead (s.readReg64 rn + offset) sz.bytes = true := by
        simpa [hlen] using hcan
      have hvF : s.mem.readSized sz false (s.readReg64 rn + offset) = decodeMemSizedPure sz false bs 0 :=
        mem_readSized_zero s.mem _ bs hread8 sz false (by omega)
      have hvT : s.mem.readSized sz true (s.readReg64 rn + offset) = decodeMemSizedPure sz true bs 0 :=
        mem_readSized_zero s.mem _ bs hread8 sz true (by omega)
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hsp_pair.1, hsp_pair.2, hopc0, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan']
      cases hopc1 : (opc == 1#2) <;> cases hopc2 : (opc == 2#2) <;> (
        simp only [hopc1, hopc2, Bool.false_eq_true, ↓reduceIte] at hfin ⊢
        injection hfin with hp; rcases Prod.mk.inj hp with ⟨rfl, rfl⟩
        simp only [hvF, hvT, MachineRegs.applyToState_writeReg,
                   MachineRegs.applyToState_ofState,
                   advancePC_eq_setPC', pc_writeReg, hpc]
        try rfl)
    · simp only [hopc0, ↓reduceIte] at had; cases had
  · cases had

/-- Master soundness theorem for `evalMemReadAddr?` + `evalMemReadFinish?`, matching the `heval`
    premise of `Reaches.step_mem_read` and `Reaches.step_mem_read_in_ctx`. -/
theorem evalMemRead_sound {prog : Program} {pc nextPc addr : BitVec 64}
    {inst : Instr} {rb rb' : MachineRegs} {width : Nat} {bs : List (BitVec 8)}
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? pc inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? pc inst rb bs = some (nextPc, rb')) :
    ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canRead addr bs.length = true →
      s.mem.readBytes addr bs.length = bs →
      (∀ (i : Nat) (hi : i < bs.length), s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) →
      let s' := prog.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails := by
  intro s hrun hpc hrb hcan _hbytes hread8
  have heq := evalMemRead_evalInst_eq (prog := prog) hpc hrb hsp had hlen hfin hcan hread8
  dsimp only
  rw [heq]
  exact ⟨hrun, rfl, MachineRegs.ofState_applyToState _ _,
    rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

private theorem execStr_write_eq {pc : BitVec 64} {s : State}
    {sz : MemWidth} {rt : Reg} {addr : AddrMode}
    (hpc : s.pc = pc)
    (hsp : checkAddrSPAlignedPure (MachineRegs.ofState s) addr = true)
    (hcan : s.mem.canWrite (evalAddrModePure (MachineRegs.ofState s) addr).1
      (encodeMemSizedPure sz ((MachineRegs.ofState s).readReg64 rt)).length = true) :
    execStr sz rt addr s =
      ((applyAddrWritebackPure (MachineRegs.ofState s)
          (evalAddrModePure (MachineRegs.ofState s) addr).2).applyToState
        (s.setMem (s.mem.writeBytes (evalAddrModePure (MachineRegs.ofState s) addr).1
          (encodeMemSizedPure sz ((MachineRegs.ofState s).readReg64 rt))))).setPC (pc + 4#64) := by
  have hsp' : checkAddrSPAligned s addr = true := by simpa using hsp
  have hcan' : s.mem.canWrite (evalAddrMode s addr).1 sz.bytes = true := by simpa using hcan
  simp only [execStr, hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan',
             mem_writeSized_eq_writeBytes, MachineRegs.readReg64_ofState,
             evalAddrModePure_ofState, applyToState_applyAddrWritebackPure]
  rw [← setMem_eq_applyToState_ofState]
  cases (evalAddrMode s addr).2 with
  | none => simp [hpc]
  | some p => cases p; simp [hpc]

private def stpMemWidth (w : Width) : MemWidth :=
  match w with | .W32 => .W32 | .W64 => .X64

private theorem execStp_write_eq {pc : BitVec 64} {s : State}
    {w : Width} {rt1 rt2 : Reg} {addr : AddrMode}
    (hpc : s.pc = pc)
    (hsp : checkAddrSPAlignedPure (MachineRegs.ofState s) addr = true)
    (hcan : s.mem.canWrite (evalAddrModePure (MachineRegs.ofState s) addr).1
      (encodeMemSizedPure (stpMemWidth w) ((MachineRegs.ofState s).readReg64 rt1) ++
       encodeMemSizedPure (stpMemWidth w) ((MachineRegs.ofState s).readReg64 rt2)).length = true) :
    execStp w rt1 rt2 addr s =
      ((applyAddrWritebackPure (MachineRegs.ofState s)
          (evalAddrModePure (MachineRegs.ofState s) addr).2).applyToState
        (s.setMem (s.mem.writeBytes (evalAddrModePure (MachineRegs.ofState s) addr).1
          (encodeMemSizedPure (stpMemWidth w) ((MachineRegs.ofState s).readReg64 rt1) ++
           encodeMemSizedPure (stpMemWidth w) ((MachineRegs.ofState s).readReg64 rt2))))).setPC
      (pc + 4#64) := by
  have hsp' : checkAddrSPAligned s addr = true := by simpa using hsp
  cases w
  · dsimp only [stpMemWidth] at hcan ⊢
    have hcan2 :
        (s.mem.canWrite (evalAddrMode s addr).1 4 &&
         s.mem.canWrite ((evalAddrMode s addr).1 + 4#64) 4) = true := by
      have hlen_enc :
          (encodeMemSizedPure .W32 ((MachineRegs.ofState s).readReg64 rt1) ++
           encodeMemSizedPure .W32 ((MachineRegs.ofState s).readReg64 rt2)).length = 4 + 4 := by
        simp [MemWidth.bytes]
      rw [← canWrite_add s.mem (evalAddrMode s addr).1 4 4, ← evalAddrModePure_ofState]
      rwa [hlen_enc] at hcan
    have hmem :
        (s.mem.writeSized .W32 (evalAddrMode s addr).1 (s.readReg64 rt1)).writeSized .W32
          ((evalAddrMode s addr).1 + 4#64) (s.readReg64 rt2) =
        s.mem.writeBytes (evalAddrMode s addr).1
          (encodeMemSizedPure .W32 (s.readReg64 rt1) ++ encodeMemSizedPure .W32 (s.readReg64 rt2)) := by
      rw [mem_writeSized_eq_writeBytes, mem_writeSized_eq_writeBytes]
      have hlen : (4#64 : BitVec 64) = BitVec.ofNat 64 (encodeMemSizedPure .W32 (s.readReg64 rt1)).length := by
        simp [MemWidth.bytes]
      rw [hlen, mem_writeBytes_append]
    dsimp only [execStp, MemWidth.bytes]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hmem,
               MachineRegs.readReg64_ofState, evalAddrModePure_ofState,
               applyToState_applyAddrWritebackPure]
    rw [← setMem_eq_applyToState_ofState]
    cases (evalAddrMode s addr).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]
  · dsimp only [stpMemWidth] at hcan ⊢
    have hcan2 :
        (s.mem.canWrite (evalAddrMode s addr).1 8 &&
         s.mem.canWrite ((evalAddrMode s addr).1 + 8#64) 8) = true := by
      have hlen_enc :
          (encodeMemSizedPure .X64 ((MachineRegs.ofState s).readReg64 rt1) ++
           encodeMemSizedPure .X64 ((MachineRegs.ofState s).readReg64 rt2)).length = 8 + 8 := by
        simp [MemWidth.bytes]
      rw [← canWrite_add s.mem (evalAddrMode s addr).1 8 8, ← evalAddrModePure_ofState]
      rwa [hlen_enc] at hcan
    have hmem :
        (s.mem.writeSized .X64 (evalAddrMode s addr).1 (s.readReg64 rt1)).writeSized .X64
          ((evalAddrMode s addr).1 + 8#64) (s.readReg64 rt2) =
        s.mem.writeBytes (evalAddrMode s addr).1
          (encodeMemSizedPure .X64 (s.readReg64 rt1) ++ encodeMemSizedPure .X64 (s.readReg64 rt2)) := by
      rw [mem_writeSized_eq_writeBytes, mem_writeSized_eq_writeBytes]
      have hlen : (8#64 : BitVec 64) = BitVec.ofNat 64 (encodeMemSizedPure .X64 (s.readReg64 rt1)).length := by
        simp [MemWidth.bytes]
      rw [hlen, mem_writeBytes_append]
    dsimp only [execStp, MemWidth.bytes]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hmem,
               MachineRegs.readReg64_ofState, evalAddrModePure_ofState,
               applyToState_applyAddrWritebackPure]
    rw [← setMem_eq_applyToState_ofState]
    cases (evalAddrMode s addr).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]

/-- Exact state-equality theorem for any store handled by `evalMemWrite?`. -/
theorem evalMemWrite_evalInst_eq {prog : Program} {pc nextPc addr : BitVec 64}
    {inst : Instr} {rb rb' : MachineRegs} {newBs : List (BitVec 8)}
    {s : State}
    (hpc : s.pc = pc)
    (hrb : MachineRegs.ofState s = rb)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (hcan : s.mem.canWrite addr newBs.length = true) :
    prog.evalInst inst s =
      (rb'.applyToState (s.setMem (s.mem.writeBytes addr newBs))).setPC nextPc := by
  subst hrb
  dsimp only [evalMemWrite?] at heval
  split at heval
  · rename_i sz rt addrMode
    injection heval with hp; rcases hp with ⟨⟩
    exact execStr_write_eq hpc hsp hcan
  · rename_i w rt1 rt2 addrMode
    injection heval with hp; rcases hp with ⟨⟩
    exact execStp_write_eq hpc hsp hcan
  · rename_i sz rn rt rt2 offset
    injection heval with hp; rcases hp with ⟨⟩
    cases sz
    · exact execStp_write_eq (w := .W32) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hcan
    · exact execStp_write_eq (w := .W32) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hcan
    · exact execStp_write_eq (w := .W32) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hcan
    · exact execStp_write_eq (w := .W64) (rt1 := rt) (rt2 := rt2)
        (addr := .Offset rn offset) hpc hsp hcan
  · rename_i sz vt addrMode
    injection heval with hp; rcases hp with ⟨⟩
    have hsp' : checkAddrSPAligned s addrMode = true := by simpa [checkMemSPAligned] using hsp
    have hcan' : s.mem.canWrite (evalAddrMode s addrMode).1 sz.bytes = true := by simpa using hcan
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
               hcan', mem_writeSimdSized_eq_writeBytes, MachineRegs.readVReg128_ofState,
               evalAddrModePure_ofState, applyToState_applyAddrWritebackPure]
    rw [← setMem_eq_applyToState_ofState]
    cases (evalAddrMode s addrMode).2 with
    | none => simp [hpc]
    | some p => cases p; simp [hpc]
  · rename_i sz vt1 vt2 addrMode
    injection heval with hp; rcases hp with ⟨⟩
    have hsp' : checkAddrSPAligned s addrMode = true := by simpa [checkMemSPAligned] using hsp
    have hcan2 :
        (s.mem.canWrite (evalAddrMode s addrMode).1 sz.bytes &&
         s.mem.canWrite ((evalAddrMode s addrMode).1 + BitVec.ofNat 64 sz.bytes) sz.bytes) = true := by
      rw [← canWrite_add, ← evalAddrModePure_ofState]
      simpa using hcan
    have hmem :
        (s.mem.writeSimdSized sz (evalAddrMode s addrMode).1 (s.readVReg128 vt1)).writeSimdSized sz
          ((evalAddrMode s addrMode).1 + BitVec.ofNat 64 sz.bytes) (s.readVReg128 vt2) =
        s.mem.writeBytes (evalAddrMode s addrMode).1
          (encodeSimdSizedPure sz (s.readVReg128 vt1) ++
           encodeSimdSizedPure sz (s.readVReg128 vt2)) := by
      rw [mem_writeSimdSized_eq_writeBytes, mem_writeSimdSized_eq_writeBytes]
      have hlen :
          BitVec.ofNat 64 sz.bytes =
            BitVec.ofNat 64 (encodeSimdSizedPure sz (s.readVReg128 vt1)).length :=
        congrArg (BitVec.ofNat 64) (length_encodeSimdSizedPure sz _).symm
      rw [hlen, mem_writeBytes_append]
    cases sz <;> (
      dsimp only [CpuProgram.evalInst, execInstWithSvc, SimdMemSize.bytes] at hcan2 hmem ⊢
      simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan2, hmem,
                 MachineRegs.readVReg128_ofState,
                 evalAddrModePure_ofState, applyToState_applyAddrWritebackPure]
      rw [← setMem_eq_applyToState_ofState]
      cases (evalAddrMode s addrMode).2 with
      | none => simp [hpc]
      | some p => cases p; simp [hpc])
  · rename_i sz vt1 vt2 rn offset
    injection heval with hp; rcases hp with ⟨⟩
    rw [MachineRegs.readReg64_ofState] at hcan
    have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
    have hcan2 :
        (s.mem.canWrite (s.readReg64 rn + offset) sz.bytes &&
         s.mem.canWrite (s.readReg64 rn + offset + BitVec.ofNat 64 sz.bytes) sz.bytes) = true := by
      rw [← canWrite_add]; simpa using hcan
    have hmem :
        (s.mem.writeSimdSized sz (s.readReg64 rn + offset) (s.readVReg128 vt1)).writeSimdSized sz
          (s.readReg64 rn + offset + BitVec.ofNat 64 sz.bytes) (s.readVReg128 vt2) =
        s.mem.writeBytes (s.readReg64 rn + offset)
          (encodeSimdSizedPure sz (s.readVReg128 vt1) ++
           encodeSimdSizedPure sz (s.readVReg128 vt2)) := by
      rw [mem_writeSimdSized_eq_writeBytes, mem_writeSimdSized_eq_writeBytes]
      have hlen :
          BitVec.ofNat 64 sz.bytes =
            BitVec.ofNat 64 (encodeSimdSizedPure sz (s.readVReg128 vt1)).length :=
        congrArg (BitVec.ofNat 64) (length_encodeSimdSizedPure sz _).symm
      rw [hlen, mem_writeBytes_append]
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
               hcan2, hmem, MachineRegs.readVReg128_ofState, MachineRegs.readReg64_ofState]
    rw [← setMem_eq_applyToState_ofState]
    simp [hpc]
  · rename_i q rm opcode sBit size rn vt
    cases hval : validSimdLdSt1Single opcode sBit size
    · simp [hval] at heval
    · simp only [hval, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at heval
      injection heval with hp; rcases hp with ⟨⟩
      rw [MachineRegs.readReg64_ofState, MachineRegs.readVReg128_ofState] at hcan
      have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
      have hval_st1 :
          ((opcode == 0b000#3) ||
           (opcode == 0b010#3 && (size.extractLsb' 0 1) == 0#1) ||
           (opcode == 0b100#3 && (size == 0b00#2 || (size == 0b01#2 && !sBit)))) = true :=
        hval
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hval_st1, hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
                 MachineRegs.readReg64_ofState, MachineRegs.readVReg128_ofState]
      by_cases h0 : opcode.extractLsb' 1 2 == 0#2
      · have hcan' : s.mem.canWrite (s.readReg64 rn) 1 = true := by
          simpa [st1SinglePostPayload, h0] using hcan
        dsimp only [st1SinglePostPayload]
        simp only [h0, ↓reduceIte, hcan', Bool.not_true, Bool.false_eq_true,
                   MachineRegs.applyToState_writeReg64]
        rw [← setMem_eq_applyToState_ofState]
        simp only [Mem.writeBytes, advancePC_eq_setPC', pc_writeReg64, pc_setMem, hpc]
      · by_cases h1 : opcode.extractLsb' 1 2 == 1#2
        · have hcan' : s.mem.canWrite (s.readReg64 rn) 2 = true := by
            simpa [st1SinglePostPayload, h0, h1] using hcan
          dsimp only [st1SinglePostPayload]
          simp only [h0, h1, Bool.false_eq_true, ↓reduceIte, hcan', Bool.not_true,
                     mem_write16_eq_writeBytes, MachineRegs.applyToState_writeReg64]
          rw [← setMem_eq_applyToState_ofState]
          simp only [advancePC_eq_setPC', pc_writeReg64, pc_setMem, hpc]
        · by_cases hs0 : (size.extractLsb' 0 1) == 0#1
          · have hcan' : s.mem.canWrite (s.readReg64 rn) 4 = true := by
              simpa [st1SinglePostPayload, h0, h1, hs0] using hcan
            dsimp only [st1SinglePostPayload]
            simp only [h0, h1, hs0, Bool.false_eq_true, ↓reduceIte, hcan', Bool.not_true,
                       mem_write32_eq_writeBytes, MachineRegs.applyToState_writeReg64]
            rw [← setMem_eq_applyToState_ofState]
            simp only [advancePC_eq_setPC', pc_writeReg64, pc_setMem, hpc]
          · have hcan' : s.mem.canWrite (s.readReg64 rn) 8 = true := by
              simpa [st1SinglePostPayload, h0, h1, hs0] using hcan
            dsimp only [st1SinglePostPayload]
            simp only [h0, h1, hs0, Bool.false_eq_true, ↓reduceIte, hcan', Bool.not_true,
                       mem_write64_eq_writeBytes, MachineRegs.applyToState_writeReg64]
            rw [← setMem_eq_applyToState_ofState]
            simp only [advancePC_eq_setPC', pc_writeReg64, pc_setMem, hpc]
  · rename_i q postIdx rm opcode sBit size rn vt
    cases hval : validSimdLdSt1Single opcode sBit size
    · simp [hval] at heval
    · simp only [hval, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at heval
      injection heval with hp; rcases hp with ⟨⟩
      rw [MachineRegs.readReg64_ofState] at hcan
      have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
      have hcan' : s.mem.canWrite (s.readReg64 rn) (simdLdSt1SingleWidth opcode size).bytes = true := by
        simpa using hcan
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      change (if !validSimdLdSt1Single opcode sBit size then _
              else if !checkRegSPAligned s rn then _
              else
                let msz := simdLdSt1SingleWidth opcode size
                if !(s.mem.canWrite (s.readReg64 rn) msz.bytes) then
                  s.setStatus (.Exception "permission fault")
                else
                  let lane := (getSimdLane (s.readVReg128 vt) (msz.bytes * 8)
                    (simdLdSt1SingleLaneIdx q opcode sBit size)).truncate 64
                  let s1 := s.setMem (s.mem.writeSized msz (s.readReg64 rn) lane)
                  let inc := if rm == 31#5 then BitVec.ofNat 64 msz.bytes else s.readReg64 (Reg.fromZRBits rm)
                  if postIdx then (s1.writeReg64 rn (s.readReg64 rn + inc)).advancePC else s1.advancePC) = _
      dsimp only
      simp only [hval, hsp', hcan', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
                 mem_writeSized_eq_writeBytes, MachineRegs.readReg64_ofState,
                 MachineRegs.readVReg128_ofState]
      cases postIdx <;> (
        simp only [↓reduceIte, Bool.false_eq_true, MachineRegs.applyToState_writeReg64]
        rw [← setMem_eq_applyToState_ofState]
        simp only [advancePC_eq_setPC', pc_writeReg64, pc_setMem, hpc])
  · rename_i q _size nregs rn postIdx rm vt
    injection heval with hp; rcases hp with ⟨⟩
    rw [MachineRegs.readReg64_ofState] at hcan
    have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
    have hrd : (MachineRegs.ofState s).readVReg128 = s.readVReg128 := by
      funext idx; exact MachineRegs.readVReg128_ofState s idx
    have hcan' : s.mem.canWrite (s.readReg64 rn) (nregs * (SimdMemSize.ofQ q).bytes) = true := by
      simpa using hcan
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan',
               simdStoreRegs_eq_writeBytes, hrd, MachineRegs.readReg64_ofState]
    cases postIdx <;> (
      simp only [↓reduceIte, Bool.false_eq_true, MachineRegs.applyToState_writeReg64]
      rw [← setMem_eq_applyToState_ofState]
      simp only [advancePC_eq_setPC', pc_writeReg64, pc_setMem, hpc])
  · rename_i q size selem rn postIdx rm vt
    cases hbad : ((size == 3#2 && !q) || !(selem == 2 || selem == 3 || selem == 4))
    · simp only [hbad, Bool.false_eq_true, ↓reduceIte] at heval
      injection heval with hp; rcases hp with ⟨⟩
      rw [MachineRegs.readReg64_ofState] at hcan
      have hsp' : checkRegSPAligned s rn = true := by simpa [checkMemSPAligned] using hsp
      have hrd : (MachineRegs.ofState s).readVReg128 = s.readVReg128 := by
        funext idx; exact MachineRegs.readVReg128_ofState s idx
      have hcan' : s.mem.canWrite (s.readReg64 rn) (selem * (SimdMemSize.ofQ q).bytes) = true := by
        simpa using hcan
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hbad, hsp', Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan',
                 simdStoreRegs_eq_writeBytes, hrd, MachineRegs.readReg64_ofState]
      cases postIdx <;> (
        simp only [↓reduceIte, Bool.false_eq_true, MachineRegs.applyToState_writeReg64]
        rw [← setMem_eq_applyToState_ofState]
        simp only [advancePC_eq_setPC', pc_writeReg64, pc_setMem, hpc])
    · simp only [hbad, ↓reduceIte] at heval; cases heval
  · rename_i rt
    injection heval with hp; rcases hp with ⟨⟩
    rw [MachineRegs.readReg64_ofState] at hcan
    have hcan' : s.mem.canWrite (s.readReg64 rt &&& ~~~63#64) 64 = true := by simpa using hcan
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hcan', Bool.not_true, Bool.false_eq_true, ↓reduceIte,
               simdStoreRegs_eq_writeBytes, MachineRegs.readReg64_ofState]
    rw [← setMem_eq_applyToState_ofState]
    simp only [advancePC_eq_setPC', pc_setMem, hpc]
  · rename_i sz rn rt
    injection heval with hp; rcases hp with ⟨⟩
    rw [MachineRegs.readReg64_ofState] at hcan
    have hsp_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn) = true := by
      simpa [checkMemSPAligned, Bool.and_eq_true] using hsp
    have hcan' : s.mem.canWrite (s.readReg64 rn) sz.bytes = true := by
      simpa [length_encodeMemSizedPure] using hcan
    dsimp only [CpuProgram.evalInst, execInstWithSvc]
    simp only [hsp_pair.1, hsp_pair.2, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan',
               mem_writeSized_eq_writeBytes, MachineRegs.readReg64_ofState]
    rw [← setMem_eq_applyToState_ofState]
    simp only [advancePC_eq_setPC', pc_setMem, hpc]
  · rename_i sz opc rn rt offset
    cases hopc0 : (opc == 0#2)
    · simp only [hopc0, Bool.false_eq_true, ↓reduceIte] at heval; cases heval
    · simp only [hopc0, ↓reduceIte] at heval
      injection heval with hp; rcases hp with ⟨⟩
      rw [MachineRegs.readReg64_ofState] at hcan
      have hsp_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn + offset) = true := by
        simpa [checkMemSPAligned, Bool.and_eq_true] using hsp
      have hcan' : s.mem.canWrite (s.readReg64 rn + offset) sz.bytes = true := by
        simpa [length_encodeMemSizedPure] using hcan
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hsp_pair.1, hsp_pair.2, hopc0, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcan',
                 mem_writeSized_eq_writeBytes, MachineRegs.readReg64_ofState]
      rw [← setMem_eq_applyToState_ofState]
      simp only [advancePC_eq_setPC', pc_setMem, hpc]
  · cases heval

/-- Master soundness theorem for `evalMemWrite?`, matching the `heval` premise of
    `Reaches.step_mem_write_uninit`, `Reaches.step_mem_write_ptsTo`,
    `Reaches.step_mem_write_uninit_in_ctx`, and `Reaches.step_mem_write_ptsTo_in_ctx`. -/
theorem evalMemWrite_sound {prog : Program} {pc nextPc addr : BitVec 64}
    {inst : Instr} {rb rb' : MachineRegs} {newBs : List (BitVec 8)}
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb')) :
    ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canWrite addr newBs.length = true →
      let s' := prog.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem.writeBytes addr newBs ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails := by
  intro s hrun hpc hrb hcan
  have heq := evalMemWrite_evalInst_eq (prog := prog) hpc hrb hsp heval hcan
  dsimp only
  rw [heq]
  exact ⟨hrun, rfl, MachineRegs.ofState_applyToState _ _,
    rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-! ## Spatial Slice Splitting & Recombining Algebra -/

/-- Three-way decomposition of `ptsTo base dq fullBs` around `[off, off + width)`. -/
theorem ptsTo_split_slice {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)}
    {off width : Nat}
    (hbnd : off + width ≤ fullBs.length)
    (hlen64 : fullBs.length ≤ 2 ^ 64) :
    ptsTo base dq fullBs =
      (ptsTo base dq (fullBs.take off) ∗
       ptsTo (base + BitVec.ofNat 64 off) dq (Carbon.Pure.readSlice fullBs off width) ∗
       ptsTo (base + BitVec.ofNat 64 (off + width)) dq (fullBs.drop (off + width))) := by
  have hsplit := Carbon.Pure.split_slice_three hbnd
  have htake_len : (fullBs.take off).length = off := List.length_take_of_le (by omega)
  have hmid_len : (Carbon.Pure.readSlice fullBs off width).length = width :=
    Carbon.Pure.readSlice_length hbnd
  have hsuf_len : (fullBs.drop (off + width)).length = fullBs.length - (off + width) :=
    List.length_drop
  have h12_len : (fullBs.take off ++ Carbon.Pure.readSlice fullBs off width).length = off + width := by
    simp [htake_len, hmid_len]
  conv => lhs; rw [hsplit]
  rw [ptsTo_append (by rw [h12_len, hsuf_len]; omega),
      ptsTo_append (by rw [htake_len, hmid_len]; omega)]
  rw [htake_len, h12_len, sepConj_assoc]

/-- Recombine three adjacent `ptsTo` chunks after overwriting `[off, off + newBs.length)` with
    `newBs` into `ptsTo base dq (Carbon.Pure.writeSlice fullBs off newBs)`. -/
theorem ptsTo_writeSlice_recombine {base : BitVec 64} {dq : Dfrac}
    {fullBs newBs : List (BitVec 8)} {off : Nat}
    (hbnd : off + newBs.length ≤ fullBs.length)
    (hlen64 : fullBs.length ≤ 2 ^ 64) :
    (ptsTo base dq (fullBs.take off) ∗
     ptsTo (base + BitVec.ofNat 64 off) dq newBs ∗
     ptsTo (base + BitVec.ofNat 64 (off + newBs.length)) dq (fullBs.drop (off + newBs.length))) =
      ptsTo base dq (Carbon.Pure.writeSlice fullBs off newBs) := by
  have htake_len : (fullBs.take off).length = off := List.length_take_of_le (by omega)
  have hsuf_len : (fullBs.drop (off + newBs.length)).length = fullBs.length - (off + newBs.length) :=
    List.length_drop
  have h12_len : (fullBs.take off ++ newBs).length = off + newBs.length := by
    simp [htake_len]
  symm
  simp only [Carbon.Pure.writeSlice]
  rw [ptsTo_append (by rw [h12_len, hsuf_len]; omega),
      ptsTo_append (by rw [htake_len]; omega)]
  rw [htake_len, h12_len, sepConj_assoc]

/-- Three-way decomposition of `ptsToUninit base totalLen` around `[off, off + width)`. -/
theorem ptsToUninit_split_three {base : BitVec 64} {totalLen off width : Nat}
    (hbnd : off + width ≤ totalLen)
    (hlen64 : totalLen ≤ 2 ^ 64) :
    ptsToUninit base totalLen =
      (ptsToUninit base off ∗
       ptsToUninit (base + BitVec.ofNat 64 off) width ∗
       ptsToUninit (base + BitVec.ofNat 64 (off + width)) (totalLen - (off + width))) := by
  have htot : totalLen = (off + width) + (totalLen - (off + width)) := by omega
  conv => lhs; rw [htot]
  rw [ptsToUninit_add (by omega), ptsToUninit_add (by omega), sepConj_assoc]

/-! ## Direct `Reaches` Step Rules & Subslice-at-Offset Wrappers -/

namespace Reaches

/-- Primitive `Reaches` memory load step driven by `evalMemReadAddr?` + `evalMemReadFinish?`. -/
theorem step_evalMemRead {onExit : ProcessOutcome → Prop} {pc nextPc addr : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? pc inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? pc inst rb bs = some (nextPc, rb')) :
    Reaches onExit pc
      (codeAt pc (leBytes32 word) ∗ regsOwn rb ∗ ptsTo addr dq bs)
      (fun pc' => ⌜pc' = nextPc⌝ ∗ regsOwn rb' ∗ ptsTo addr dq bs) :=
  step_mem_read halign hdec (evalMemRead_sound hsp had hlen hfin)

/-- Primitive `Reaches` memory store step into `ptsToUninit` driven by `evalMemWrite?`. -/
theorem step_evalMemWrite_uninit {onExit : ProcessOutcome → Prop} {pc nextPc addr : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {newBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb')) :
    Reaches onExit pc
      (codeAt pc (leBytes32 word) ∗ regsOwn rb ∗ ptsToUninit addr newBs.length)
      (fun pc' => ⌜pc' = nextPc⌝ ∗ regsOwn rb' ∗ ptsTo addr .full newBs) :=
  step_mem_write_uninit halign hdec (evalMemWrite_sound hsp heval)

/-- Primitive `Reaches` memory store step overwriting `ptsTo addr .full oldBs` driven by
    `evalMemWrite?`. -/
theorem step_evalMemWrite_ptsTo {onExit : ProcessOutcome → Prop} {pc nextPc addr : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {oldBs newBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (hlen : oldBs.length = newBs.length) :
    Reaches onExit pc
      (codeAt pc (leBytes32 word) ∗ regsOwn rb ∗ ptsTo addr .full oldBs)
      (fun pc' => ⌜pc' = nextPc⌝ ∗ regsOwn rb' ∗ ptsTo addr .full newBs) :=
  step_mem_write_ptsTo halign hdec hlen (evalMemWrite_sound hsp heval)

/-- Exact-match memory load step over `ptsTo addr dq bs` in persistent code context `ctx`. -/
theorem step_evalMemRead_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? pc inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? pc inst rb bs = some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post :=
  step_mem_read_in_ctx hcode halign hdec (evalMemRead_sound hsp had hlen hfin) hcont

/-- Exact-match memory store step overwriting `ptsTo addr .full oldBs` in persistent code
    context `ctx`. -/
theorem step_evalMemWrite_ptsTo_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {oldBs newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (hlen : oldBs.length = newBs.length)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post :=
  step_mem_write_ptsTo_in_ctx hcode halign hdec hlen (evalMemWrite_sound hsp heval) hcont

/-- Exact-match memory store step into `ptsToUninit addr newBs.length` in persistent code
    context `ctx`. -/
theorem step_evalMemWrite_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) post :=
  step_mem_write_uninit_in_ctx hcode halign hdec (evalMemWrite_sound hsp heval) hcont

private theorem extract_ptsTo_length_le {ctx R : SepProp} {rb : MachineRegs}
    {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)} :
    (ctx ∗ regsOwn rb ∗ ptsTo base dq bs ∗ R) ⊢ ⌜bs.length ≤ 2 ^ 64⌝ :=
  Entails.trans (sepConj_elim_right _ _)
    (Entails.trans (sepConj_elim_right _ _)
      (Entails.trans (sepConj_elim_left _ _) (ptsTo_length_le base dq bs)))

private theorem extract_ptsToUninit_length_le {ctx R : SepProp} {rb : MachineRegs}
    {base : BitVec 64} {len : Nat} :
    (ctx ∗ regsOwn rb ∗ ptsToUninit base len ∗ R) ⊢ ⌜len ≤ 2 ^ 64⌝ :=
  Entails.trans (sepConj_elim_right _ _)
    (Entails.trans (sepConj_elim_right _ _)
      (Entails.trans (sepConj_elim_left _ _) (ptsToUninit_length_le base len)))

/-- Subslice-at-offset memory load step: reads `bs := Carbon.Pure.readSlice fullBs off width` at
    `addr = base + BitVec.ofNat 64 off` (`off + width ≤ fullBs.length`) from `ptsTo base dq fullBs`
    **without** modifying or leaving `ptsTo base dq fullBs` split in the continuation `hcont`. -/
theorem step_evalMemRead_slice_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)}
    {off width : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? pc inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + width ≤ fullBs.length)
    (hfin : evalMemReadFinish? pc inst rb (Carbon.Pure.readSlice fullBs off width) =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base dq fullBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base dq fullBs ∗ R) post := by
  refine assert_pure extract_ptsTo_length_le fun hlen64 => ?_
  subst haddr
  let preBs := fullBs.take off
  let midBs := Carbon.Pure.readSlice fullBs off width
  let sufBs := fullBs.drop (off + width)
  have hsplit := ptsTo_split_slice (base := base) (dq := dq) hbnd hlen64
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ ptsTo base dq fullBs ∗ R) =
        (ctx ∗ regsOwn rb ∗ ptsTo (base + BitVec.ofNat 64 off) dq midBs ∗
          (ptsTo base dq preBs ∗ ptsTo (base + BitVec.ofNat 64 (off + width)) dq sufBs ∗ R)) := by
    rw [hsplit]; dsimp only [preBs, midBs, sufBs]; ac_rfl
  have hpost_eq :
      (ctx ∗ regsOwn rb' ∗ ptsTo (base + BitVec.ofNat 64 off) dq midBs ∗
        (ptsTo base dq preBs ∗ ptsTo (base + BitVec.ofNat 64 (off + width)) dq sufBs ∗ R)) =
        (ctx ∗ regsOwn rb' ∗ ptsTo base dq fullBs ∗ R) := by
    rw [hsplit]; dsimp only [preBs, midBs, sufBs]; ac_rfl
  rw [hpre_eq]
  refine step_evalMemRead_in_ctx hcode halign hdec hsp had
    (Carbon.Pure.readSlice_length hbnd) hfin ?_
  rw [hpost_eq]
  exact hcont

/-- Subslice-at-offset memory store step: overwrites `[off, off + newBs.length)` inside
    `ptsTo base .full fullBs` (`addr = base + BitVec.ofNat 64 off`, `off + newBs.length ≤ fullBs.length`),
    updating the buffer in-place to `ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs)`. -/
theorem step_evalMemWrite_slice_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {fullBs newBs : List (BitVec 8)}
    {off : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + newBs.length ≤ fullBs.length)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) ∗ R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post := by
  refine assert_pure extract_ptsTo_length_le fun hlen64 => ?_
  subst haddr
  let preBs := fullBs.take off
  let midBs := Carbon.Pure.readSlice fullBs off newBs.length
  let sufBs := fullBs.drop (off + newBs.length)
  have hsplit := ptsTo_split_slice (base := base) (dq := .full) hbnd hlen64
  have hrecomb := ptsTo_writeSlice_recombine (base := base) (dq := .full) hbnd hlen64
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) =
        (ctx ∗ regsOwn rb ∗ ptsTo (base + BitVec.ofNat 64 off) .full midBs ∗
          (ptsTo base .full preBs ∗
            ptsTo (base + BitVec.ofNat 64 (off + newBs.length)) .full sufBs ∗ R)) := by
    rw [hsplit]; dsimp only [preBs, midBs, sufBs]; ac_rfl
  have hpost_eq :
      (ctx ∗ regsOwn rb' ∗ ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗
        (ptsTo base .full preBs ∗
          ptsTo (base + BitVec.ofNat 64 (off + newBs.length)) .full sufBs ∗ R)) =
        (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) ∗ R) := by
    rw [← hrecomb]; dsimp only [preBs, sufBs]; ac_rfl
  rw [hpre_eq]
  refine step_evalMemWrite_ptsTo_in_ctx hcode halign hdec hsp heval
    (Carbon.Pure.readSlice_length hbnd) ?_
  rw [hpost_eq]
  exact hcont

/-- Subslice-at-offset memory store step into uninitialized memory `ptsToUninit base totalLen`
    (`addr = base + BitVec.ofNat 64 off`, `off + newBs.length ≤ totalLen`), splitting it into
    lower `ptsToUninit base off`, initialized `ptsTo addr .full newBs`, and upper
    `ptsToUninit (base + BitVec.ofNat 64 (off + newBs.length)) (totalLen - (off + newBs.length))`. -/
theorem step_evalMemWrite_uninit_slice_in_ctx {onExit : ProcessOutcome → Prop}
    {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {newBs : List (BitVec 8)}
    {totalLen off : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsToUninit base off ∗
        ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (off + newBs.length))
          (totalLen - (off + newBs.length)) ∗
        R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post := by
  refine assert_pure extract_ptsToUninit_length_le fun hlen64 => ?_
  subst haddr
  have hsplit := ptsToUninit_split_three (base := base) hbnd hlen64
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) =
        (ctx ∗ regsOwn rb ∗ ptsToUninit (base + BitVec.ofNat 64 off) newBs.length ∗
          (ptsToUninit base off ∗
            ptsToUninit (base + BitVec.ofNat 64 (off + newBs.length))
              (totalLen - (off + newBs.length)) ∗ R)) := by
    rw [hsplit]; ac_rfl
  have hpost_eq :
      (ctx ∗ regsOwn rb' ∗ ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗
        (ptsToUninit base off ∗
          ptsToUninit (base + BitVec.ofNat 64 (off + newBs.length))
            (totalLen - (off + newBs.length)) ∗ R)) =
        (ctx ∗ regsOwn rb' ∗
          ptsToUninit base off ∗
          ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗
          ptsToUninit (base + BitVec.ofNat 64 (off + newBs.length))
            (totalLen - (off + newBs.length)) ∗
          R) := by
    ac_rfl
  rw [hpre_eq]
  refine step_evalMemWrite_uninit_in_ctx hcode halign hdec hsp heval ?_
  rw [hpost_eq]
  exact hcont

/-- Fast-path `off = 0` specialization of `step_evalMemWrite_uninit_slice_in_ctx` (`addr = base`,
    `newBs.length ≤ totalLen`): avoids leaving a zero-length `ptsToUninit base 0` prefix. -/
theorem step_evalMemWrite_uninit_prefix_in_ctx {onExit : ProcessOutcome → Prop}
    {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {newBs : List (BitVec 8)}
    {totalLen : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hbnd : newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsTo base .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 newBs.length) (totalLen - newBs.length) ∗
        R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post := by
  subst haddr
  refine step_evalMemWrite_uninit_slice_in_ctx (off := 0) hcode halign hdec hsp heval
    (BitVec.add_zero _).symm (by omega) ?_
  simpa [BitVec.add_zero] using hcont

/-- Fast-path `off + newBs.length = totalLen` specialization of
    `step_evalMemWrite_uninit_slice_in_ctx`: avoids leaving a zero-length upper `ptsToUninit`. -/
theorem step_evalMemWrite_uninit_suffix_in_ctx {onExit : ProcessOutcome → Prop}
    {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {newBs : List (BitVec 8)}
    {totalLen off : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + newBs.length = totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsToUninit base off ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post := by
  refine step_evalMemWrite_uninit_slice_in_ctx hcode halign hdec hsp heval haddr (by omega) ?_
  simpa [hbnd] using hcont

/-- Fast-path exact-full specialization (`addr = base`, `newBs.length = totalLen`) of
    `step_evalMemWrite_uninit_slice_in_ctx`: initializes the entire `ptsToUninit base totalLen`
    to `ptsTo base .full newBs` with zero leftover `ptsToUninit` fragments. -/
theorem step_evalMemWrite_uninit_exact_in_ctx {onExit : ProcessOutcome → Prop}
    {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {newBs : List (BitVec 8)}
    {totalLen : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hlen : newBs.length = totalLen)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post := by
  subst haddr; subst hlen
  exact step_evalMemWrite_uninit_in_ctx hcode halign hdec hsp heval hcont

/-- Exact-match memory load step over `ptsTo base dq bs` with an explicit address equality
    `haddr : addr = base` (symmetric with `step_evalMemWrite_uninit_exact_in_ctx`). -/
theorem step_evalMemRead_exact_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? pc inst rb = some (addr, width))
    (haddr : addr = base)
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? pc inst rb bs = some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base dq bs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base dq bs ∗ R) post := by
  subst haddr
  exact step_evalMemRead_in_ctx hcode halign hdec hsp had hlen hfin hcont

/-- Exact-match memory store step overwriting `ptsTo base .full oldBs` with an explicit address
    equality `haddr : addr = base` (symmetric with `step_evalMemWrite_uninit_exact_in_ctx`). -/
theorem step_evalMemWrite_ptsTo_exact_in_ctx {onExit : ProcessOutcome → Prop}
    {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {oldBs newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hlen : oldBs.length = newBs.length)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base .full oldBs ∗ R) post := by
  subst haddr
  exact step_evalMemWrite_ptsTo_in_ctx hcode halign hdec hsp heval hlen hcont

/-- Subslice-at-`BitVec 64`-offset memory load step: reads
    `bs := Carbon.Pure.readSlice fullBs offBv.toNat width` at `addr = base + offBv`
    (`offBv.toNat + width ≤ fullBs.length`) from `ptsTo base dq fullBs` without leaving
    `ptsTo base dq fullBs` split in the continuation `hcont`. -/
theorem step_evalMemRead_bvSlice_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr offBv : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)}
    {width : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? pc inst rb = some (addr, width))
    (haddr : addr = base + offBv)
    (hbnd : offBv.toNat + width ≤ fullBs.length)
    (hfin : evalMemReadFinish? pc inst rb (Carbon.Pure.readSlice fullBs offBv.toNat width) =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base dq fullBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base dq fullBs ∗ R) post :=
  step_evalMemRead_slice_in_ctx hcode halign hdec hsp had
    (by rw [BitVec.ofNat_toNat]; exact haddr) hbnd hfin hcont

/-- Subslice-at-`BitVec 64`-offset memory store step: overwrites
    `[offBv.toNat, offBv.toNat + newBs.length)` inside `ptsTo base .full fullBs`
    (`addr = base + offBv`, `offBv.toNat + newBs.length ≤ fullBs.length`), updating the buffer
    in-place to `ptsTo base .full (Carbon.Pure.writeSlice fullBs offBv.toNat newBs)`. -/
theorem step_evalMemWrite_bvSlice_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr offBv : BitVec 64} {fullBs newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + offBv)
    (hbnd : offBv.toNat + newBs.length ≤ fullBs.length)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs offBv.toNat newBs) ∗ R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post :=
  step_evalMemWrite_slice_in_ctx hcode halign hdec hsp heval
    (by rw [BitVec.ofNat_toNat]; exact haddr) hbnd hcont

/-- Subslice-at-`BitVec 64`-offset memory store step into uninitialized memory
    `ptsToUninit base totalLen` (`addr = base + offBv`, `offBv.toNat + newBs.length ≤ totalLen`),
    splitting it into lower `ptsToUninit base offBv.toNat`, initialized `ptsTo addr .full newBs`,
    and upper `ptsToUninit (base + BitVec.ofNat 64 (offBv.toNat + newBs.length))
    (totalLen - (offBv.toNat + newBs.length))`. -/
theorem step_evalMemWrite_uninit_bvSlice_in_ctx {onExit : ProcessOutcome → Prop}
    {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr offBv : BitVec 64} {newBs : List (BitVec 8)}
    {totalLen : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? pc inst rb = some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + offBv)
    (hbnd : offBv.toNat + newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsToUninit base offBv.toNat ∗
        ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offBv.toNat + newBs.length))
          (totalLen - (offBv.toNat + newBs.length)) ∗
        R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  step_evalMemWrite_uninit_slice_in_ctx hcode halign hdec hsp heval
    (by rw [BitVec.ofNat_toNat]; exact haddr) hbnd hcont

end Reaches

end Carbon
