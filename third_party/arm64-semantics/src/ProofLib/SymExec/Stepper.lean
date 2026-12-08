/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ObjUnit
public import ProofLib.BV.MemEval
public import ProofLib.BV.SimdEval
public import ProofLib.BV.Atomics
public import ProofLib.ABI.RodataReloc
public import ProofLib.Sep.Tactics
public import ProofLib.Sep.StackFrame
public import ProofLib.SymExec.FnRegistry
public meta import Lean
public meta import ProofLib.Core.ObjUnit
public meta import ProofLib.BV.MemEval
public meta import ProofLib.BV.SimdEval
public meta import ProofLib.BV.Atomics
public meta import ProofLib.ABI.RodataReloc
public meta import ProofLib.Sep.Tactics
public meta import ProofLib.Sep.StackFrame
public meta import ProofLib.SymExec.FnRegistry

/-!
# Relocation-Native Symbolic Execution Engine & Tactics (`ProofLib.SymExec.Stepper`)

- **Layer / Role**: Untrusted proof automation (`ProofLib:Proof`, zero `Iris` or `Model` imports).
- **Purpose**: Provides:
  1. Kernel bridge lemmas for `CodeAtomLoaded` relocation-free and `:lo12:` / `.jump26` relocated
     memory, system-register (`TPIDR_EL0`), and `SVC #0` syscall execution, PC/pointer offset
     canonicalization, stack-frame allocation/deallocation (`Reaches.alloc_stack_frame`,
     `Reaches.free_stack_frame`, `Reaches.free_stack_frame_uninit`), and subroutine return
     (`Reaches.ret`).
  2. An `O(1)` `MachineRegs.mk`-normalizing `MetaM` symbolic execution engine (`normMachineRegs`)
     paired with reflected spatial framing (`ProofLib.Sep.Tactics`) and interactive tactics:
     `sym_step`, `sym_steps`, `sym_block`, `sym_branch`, `sym_call`, `sym_jump`,
     `sym_stack_alloc`, `sym_stack_free`, and `sym_ret`.
-/

@[expose] public section

namespace Carbon

open Arm64 Arm64.Obj Arm64.Process

/-! ## 1. PC, Pointer Offset, & Register-Width Canonicalization Lemmas -/

@[simp]
theorem atomAddr_add_zero (base : BitVec 64) : base + BitVec.ofNat 64 0 = base :=
  BitVec.add_zero base

theorem eq_atomAddr_add_zero (base : BitVec 64) : base = base + BitVec.ofNat 64 0 :=
  (BitVec.add_zero base).symm

@[simp]
theorem atomAddr_add_off_add (base : BitVec 64) (off k : Nat) :
    (base + BitVec.ofNat 64 off) + BitVec.ofNat 64 k = base + BitVec.ofNat 64 (off + k) := by
  rw [BitVec.add_assoc, ← BitVec.ofNat_add]

@[simp]
theorem atomAddr_add_off_add4 (base : BitVec 64) (off : Nat) :
    (base + BitVec.ofNat 64 off) + 4#64 = base + BitVec.ofNat 64 (off + 4) :=
  atomAddr_add_off_add base off 4

@[simp]
theorem atomAddr_add_off_add8 (base : BitVec 64) (off : Nat) :
    (base + BitVec.ofNat 64 off) + 8#64 = base + BitVec.ofNat 64 (off + 8) :=
  atomAddr_add_off_add base off 8

/-- Canonicalize any intra-atom forward or backward branch target `(base + off) + imm` to
    `base + off'` over symbolic `base = pl.atomAddr atom.id`. -/
theorem atomAddr_add_off_signed (base : BitVec 64) (off : Nat) (imm : BitVec 64) (off' : Nat)
    (h : (BitVec.ofNat 64 off + imm == BitVec.ofNat 64 off') = true := by decide) :
    (base + BitVec.ofNat 64 off) + imm = base + BitVec.ofNat 64 off' := by
  rw [BitVec.add_assoc, beq_iff_eq.mp h]

theorem root_off_self (r : BitVec 64) : r = r + 0#64 :=
  (BitVec.add_zero r).symm

theorem root_off_add {p r k a : BitVec 64} (hp : p = r + k) :
    p + a = r + (k + a) := by
  rw [hp, BitVec.add_assoc]

theorem root_off_sub {p r k a : BitVec 64} (hp : p = r + k) :
    p - a = r + (k - a) := by
  rw [hp, BitVec.sub_eq_add_neg, BitVec.sub_eq_add_neg, BitVec.add_assoc]

/-- Witness `ea = baseBuf + BitVec.ofNat 64 off` from affine decompositions around a common
    symbolic root `root`. -/
theorem addr_of_root_offsets {root ea baseBuf kEa kBase : BitVec 64} {off : Nat}
    (hea : ea = root + kEa)
    (hbase : baseBuf = root + kBase)
    (hoff : (kEa - kBase == BitVec.ofNat 64 off) = true := by decide) :
    ea = baseBuf + BitVec.ofNat 64 off := by
  have hk : kBase + BitVec.ofNat 64 off = kEa := by
    rw [← beq_iff_eq.mp hoff, BitVec.add_comm kBase _, BitVec.sub_add_cancel]
  rw [hea, hbase, BitVec.add_assoc, hk]

theorem addr_eq_of_root_offsets {root ea baseBuf kEa kBase : BitVec 64}
    (hea : ea = root + kEa)
    (hbase : baseBuf = root + kBase)
    (heq : (kEa == kBase) = true := by decide) :
    ea = baseBuf := by
  rw [hea, hbase, beq_iff_eq.mp heq]

theorem bv64_eq_add_sub_toNat (ea base : BitVec 64) :
    ea = base + BitVec.ofNat 64 (ea - base).toNat := by
  rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]

theorem bv64_eq_add_sym_comm (base delta : BitVec 64) :
    delta + base = base + BitVec.ofNat 64 delta.toNat := by
  rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm]

theorem slice_bound_sym_of_length_eq (bs : List (BitVec 8)) (bsLen off width : Nat)
    (hlen : bs.length = bsLen) (hle : off + width ≤ bsLen) :
    off + width ≤ bs.length := by
  rw [hlen]; exact hle

theorem slice_bound_write_of_length_eq (fullBs newBs : List (BitVec 8))
    (fullLen newLen off : Nat)
    (hfull : fullBs.length = fullLen) (hnew : newBs.length = newLen)
    (hle : off + newLen ≤ fullLen) :
    off + newBs.length ≤ fullBs.length := by
  rw [hfull, hnew]; exact hle

theorem slice_bound_write_sym_full (fullBs newBs : List (BitVec 8))
    (newLen off : Nat)
    (hnew : newBs.length = newLen)
    (hle : off + newLen ≤ fullBs.length) :
    off + newBs.length ≤ fullBs.length := by
  rw [hnew]; exact hle

@[simp]
theorem pageOf_add_lo12Mask (t : BitVec 64) :
    Arm64.Obj.pageOf t + (t &&& 0xfff#64) = t :=
  Carbon.pageOf_add_lo12Of t

@[simp]
theorem pageOf_add_andOp_lo12 (t : BitVec 64) :
    Arm64.Obj.pageOf t + AndOp.and t 0xfff#64 = t :=
  Carbon.pageOf_add_lo12Of t

@[simp]
theorem pageOf_add_bvAnd_lo12 (t : BitVec 64) :
    Arm64.Obj.pageOf t + BitVec.and t 0xfff#64 = t :=
  Carbon.pageOf_add_lo12Of t

@[simp]
theorem bvAdd_pageOf_lo12Mask (t : BitVec 64) :
    BitVec.add (Arm64.Obj.pageOf t) (t &&& 0xfff#64) = t :=
  Carbon.pageOf_add_lo12Of t

@[simp]
theorem bvAdd_pageOf_andOp_lo12 (t : BitVec 64) :
    BitVec.add (Arm64.Obj.pageOf t) (AndOp.and t 0xfff#64) = t :=
  Carbon.pageOf_add_lo12Of t

@[simp]
theorem bv_sub_add_cancel {w : Nat} (x y : BitVec w) :
    BitVec.add (BitVec.sub x y) y = x :=
  BitVec.sub_add_cancel x y

@[simp]
theorem bv_sub_hadd_cancel {w : Nat} (x y : BitVec w) :
    BitVec.sub x y + y = x :=
  BitVec.sub_add_cancel x y

@[simp]
theorem hsub_bv_add_cancel {w : Nat} (x y : BitVec w) :
    BitVec.add (x - y) y = x :=
  BitVec.sub_add_cancel x y

@[simp]
theorem bv_add_sub_cancel {w : Nat} (x y : BitVec w) :
    BitVec.sub (BitVec.add x y) y = x :=
  BitVec.add_sub_cancel x y

@[simp]
theorem bv_add_zero {w : Nat} (x : BitVec w) :
    BitVec.add x (BitVec.ofNat w 0) = x :=
  BitVec.add_zero x

@[simp]
theorem bv_sub_zero {w : Nat} (x : BitVec w) :
    BitVec.sub x (BitVec.ofNat w 0) = x :=
  BitVec.sub_zero x

@[simp]
theorem bv_shiftLeft_zero {w : Nat} (x : BitVec w) : x <<< (0 : Nat) = x := by
  ext i hi; simp

@[simp]
theorem bv_shiftLeft_zero' {w : Nat} (x : BitVec w) : BitVec.shiftLeft x 0 = x :=
  bv_shiftLeft_zero x

@[simp]
theorem bv_ushiftRight_zero {w : Nat} (x : BitVec w) : x >>> (0 : Nat) = x := by
  ext i hi; simp

@[simp]
theorem bv_ushiftRight_zero' {w : Nat} (x : BitVec w) : BitVec.ushiftRight x 0 = x :=
  bv_ushiftRight_zero x

@[simp]
theorem bv_sshiftRight_zero {w : Nat} (x : BitVec w) : x.sshiftRight 0 = x := by
  ext i hi; simp [BitVec.sshiftRight]

@[simp]
theorem bv_rotateRight_zero {w : Nat} (x : BitVec w) : x.rotateRight 0 = x := by
  ext i hi; simp [hi]

@[simp]
theorem shift64_zero (x : BitVec 64) (op : Arm64.ShiftType) :
    Arm64.shift64 x op 0 = x := by
  cases op <;> simp [Arm64.shift64]

@[simp]
theorem shift32_zero (x : BitVec 32) (op : Arm64.ShiftType) :
    Arm64.shift32 x op 0 = x := by
  cases op <;> simp [Arm64.shift32]

@[simp]
theorem resolveTarget_zero (pl : ObjLink.LinkPlacement) (tgt : ObjLink.TargetRef) :
    pl.resolveTarget tgt 0 = pl.targetBase tgt := by
  simp [ObjLink.LinkPlacement.resolveTarget]

theorem resolveTarget_eq (pl : ObjLink.LinkPlacement) (tgt : ObjLink.TargetRef) (addend : Int) :
    pl.resolveTarget tgt addend = pl.targetBase tgt + BitVec.ofInt 64 addend := rfl

theorem targetBase_atom (pl : ObjLink.LinkPlacement) (id : ObjLink.AtomId) (secOff : Nat) :
    pl.targetBase (.atom id secOff) = pl.atomAddr id + BitVec.ofNat 64 secOff := rfl

@[simp]
theorem targetBase_sym (pl : ObjLink.LinkPlacement) (name : String) (weak : Bool) :
    pl.targetBase (.sym name weak) = pl.symAddr name := rfl

@[simp]
theorem truncate32_zeroExtend64 (v : BitVec 32) : (v.zeroExtend 64).truncate 32 = v := by
  apply BitVec.eq_of_toNat_eq
  simp

@[simp]
theorem truncate64_zeroExtend128 (v : BitVec 64) : (v.zeroExtend 128).truncate 64 = v := by
  apply BitVec.eq_of_toNat_eq
  simp

@[simp]
theorem truncate32_zeroExtend128 (v : BitVec 32) : (v.zeroExtend 128).truncate 32 = v := by
  apply BitVec.eq_of_toNat_eq
  simp

@[simp]
theorem truncate32_zeroExtend64_8 (b : BitVec 8) :
    (b.zeroExtend 64).truncate 32 = b.zeroExtend 32 := by
  apply BitVec.eq_of_toNat_eq
  simp

@[simp]
theorem truncate32_zeroExtend64_16 (v : BitVec 16) :
    (v.zeroExtend 64).truncate 32 = v.zeroExtend 32 := by
  apply BitVec.eq_of_toNat_eq
  simp

@[simp]
theorem zeroExtend64_zeroExtend32_8 (b : BitVec 8) :
    (b.zeroExtend 32).zeroExtend 64 = b.zeroExtend 64 := by
  apply BitVec.eq_of_toNat_eq
  simp

@[simp]
theorem zeroExtend64_zeroExtend32_16 (v : BitVec 16) :
    (v.zeroExtend 32).zeroExtend 64 = v.zeroExtend 64 := by
  apply BitVec.eq_of_toNat_eq
  simp

@[simp]
theorem truncate32_signExtend64_8 (b : BitVec 8) :
    (b.signExtend 64).truncate 32 = b.signExtend 32 := by
  ext i hi
  have hi64 : i < 64 := Nat.lt_trans hi (by decide)
  simp [BitVec.truncate, BitVec.getElem_setWidth, BitVec.getElem_signExtend, hi64]

@[simp]
theorem truncate32_signExtend64_16 (v : BitVec 16) :
    (v.signExtend 64).truncate 32 = v.signExtend 32 := by
  ext i hi
  have hi64 : i < 64 := Nat.lt_trans hi (by decide)
  simp [BitVec.truncate, BitVec.getElem_setWidth, BitVec.getElem_signExtend, hi64]

@[simp]
theorem signExtend64_zeroExtend32_8 (b : BitVec 8) :
    (b.zeroExtend 32).signExtend 64 = b.zeroExtend 64 := by
  have hmsb : (b.zeroExtend 32).msb = false := by
    rw [BitVec.msb_eq_getLsbD_last]
    simp
  ext i hi
  rw [BitVec.getElem_signExtend, hmsb]
  by_cases h32 : i < 32
  · simp [h32]
  · have hge : 8 ≤ i := by omega
    simp [h32, hge]

@[simp]
theorem signExtend64_zeroExtend32_16 (v : BitVec 16) :
    (v.zeroExtend 32).signExtend 64 = v.zeroExtend 64 := by
  have hmsb : (v.zeroExtend 32).msb = false := by
    rw [BitVec.msb_eq_getLsbD_last]
    simp
  ext i hi
  rw [BitVec.getElem_signExtend, hmsb]
  by_cases h32 : i < 32
  · simp [h32]
  · have hge : 16 ≤ i := by omega
    simp [h32, hge]

@[simp]
theorem signExtend64_8_getLsbD_0 (b : BitVec 8) :
    (b.signExtend 64).getLsbD 0 = b.getLsbD 0 := by
  rw [BitVec.getLsbD_signExtend]; rfl

@[simp]
theorem signExtend32_8_getLsbD_0 (b : BitVec 8) :
    (b.signExtend 32).getLsbD 0 = b.getLsbD 0 := by
  rw [BitVec.getLsbD_signExtend]; rfl

@[simp]
theorem zeroExtend64_8_getLsbD_0 (b : BitVec 8) :
    (b.zeroExtend 64).getLsbD 0 = b.getLsbD 0 :=
  zeroExtend64_8_getLsbD_lt b 0 (by decide)

@[simp]
theorem zeroExtend32_8_getLsbD_0 (b : BitVec 8) :
    (b.zeroExtend 32).getLsbD 0 = b.getLsbD 0 :=
  zeroExtend32_8_getLsbD_lt b 0 (by decide)

@[simp]
theorem zeroExtend64_32_getLsbD_0 (v : BitVec 32) :
    (v.zeroExtend 64).getLsbD 0 = v.getLsbD 0 :=
  zeroExtend64_32_getLsbD_lt v 0 (by decide)

@[simp]
theorem zeroExtend64_32_getLsbD_7 (v : BitVec 32) :
    (v.zeroExtend 64).getLsbD 7 = v.getLsbD 7 :=
  zeroExtend64_32_getLsbD_lt v 7 (by decide)

@[simp]
theorem zeroExtend64_32_getLsbD_31 (v : BitVec 32) :
    (v.zeroExtend 64).getLsbD 31 = v.getLsbD 31 :=
  zeroExtend64_32_getLsbD_lt v 31 (by decide)

@[simp]
theorem signExtend64_8_msb (b : BitVec 8) :
    (b.signExtend 64).msb = b.getLsbD 7 := by
  rw [BitVec.msb_eq_getLsbD_last]
  exact signExtend64_8_getLsbD_63 b

@[simp]
theorem signExtend32_8_msb (b : BitVec 8) :
    (b.signExtend 32).msb = b.getLsbD 7 := by
  rw [BitVec.msb_eq_getLsbD_last]
  exact signExtend32_8_getLsbD_31 b

theorem bool_beq_true (x : Bool) : (x == true) = x := by
  cases x <;> rfl

theorem bool_beq_false (x : Bool) : (x == false) = !x := by
  cases x <;> rfl

theorem bool_eq_false_of_not_eq_true {b : Bool} (h : ¬ (b = true)) : b = false := by
  cases b with
  | false => rfl
  | true => exact False.elim (h rfl)

theorem bool_eq_true_of_not_eq_false {b : Bool} (h : ¬ (b = false)) : b = true := by
  cases b with
  | false => exact False.elim (h rfl)
  | true => rfl

theorem bool_eq_false_of_ne_true {b : Bool} (h : b ≠ true) : b = false :=
  bool_eq_false_of_not_eq_true h

theorem bool_eq_true_of_ne_false {b : Bool} (h : b ≠ false) : b = true :=
  bool_eq_true_of_not_eq_false h

theorem bool_eq_false_of_bnot_eq_true {b : Bool} (h : (!b) = true) : b = false := by
  cases b <;> cases h <;> rfl

theorem bool_eq_true_of_bnot_eq_false {b : Bool} (h : (!b) = false) : b = true := by
  cases b <;> cases h <;> rfl

theorem and_bit0_beq_zero_64 (x : BitVec 64) :
    ((x &&& 1#64) == 0#64) = !x.getLsbD 0 :=
  and_one64_beq_zero x

theorem and_bit0_bne_zero_64 (x : BitVec 64) :
    ((x &&& 1#64) != 0#64) = x.getLsbD 0 :=
  and_one64_bne_zero x

theorem and_bit0_beq_zero_32 (x : BitVec 32) :
    ((x &&& 1#32) == 0#32) = !x.getLsbD 0 :=
  and_one32_beq_zero x

theorem and_bit0_bne_zero_32 (x : BitVec 32) :
    ((x &&& 1#32) != 0#32) = x.getLsbD 0 :=
  and_one32_bne_zero x

theorem signExtend8_and_0x80_beq_zero_64 (b : BitVec 8) :
    (((b.signExtend 64) &&& 0x80#64) == 0#64) = !b.getLsbD 7 :=
  and_mask_sign8_64_beq_zero b

theorem signExtend8_and_0x80_bne_zero_64 (b : BitVec 8) :
    (((b.signExtend 64) &&& 0x80#64) != 0#64) = b.getLsbD 7 :=
  and_mask_sign8_64_bne_zero b

theorem signExtend8_and_0x80_beq_zero_32 (b : BitVec 8) :
    (((b.signExtend 32) &&& 0x80#32) == 0#32) = !b.getLsbD 7 :=
  and_mask_sign8_32_beq_zero b

theorem signExtend8_and_0x80_bne_zero_32 (b : BitVec 8) :
    (((b.signExtend 32) &&& 0x80#32) != 0#32) = b.getLsbD 7 :=
  and_mask_sign8_32_bne_zero b

theorem zeroExtend8_and_0x80_beq_zero_64 (b : BitVec 8) :
    (((b.zeroExtend 64) &&& 0x80#64) == 0#64) = !b.getLsbD 7 :=
  and_mask_zext8_64_beq_zero b

theorem zeroExtend8_and_0x80_bne_zero_64 (b : BitVec 8) :
    (((b.zeroExtend 64) &&& 0x80#64) != 0#64) = b.getLsbD 7 :=
  and_mask_zext8_64_bne_zero b

theorem zeroExtend8_and_0x80_beq_zero_32 (b : BitVec 8) :
    (((b.zeroExtend 32) &&& 0x80#32) == 0#32) = !b.getLsbD 7 :=
  and_mask_zext8_32_beq_zero b

theorem zeroExtend8_and_0x80_bne_zero_32 (b : BitVec 8) :
    (((b.zeroExtend 32) &&& 0x80#32) != 0#32) = b.getLsbD 7 :=
  and_mask_zext8_32_bne_zero b

theorem truncate32_and_0x80_rep (x : BitVec 64) :
    (x &&& 0x8000000080#64).truncate 32 = x.truncate 32 &&& 0x80#32 := by
  rw [BitVec.truncate_eq_setWidth, BitVec.truncate_eq_setWidth, BitVec.setWidth_and]
  rfl

theorem truncate32_and_0x80_lit (x : BitVec 64) :
    (x &&& 0x80#64).truncate 32 = x.truncate 32 &&& 0x80#32 := by
  rw [BitVec.truncate_eq_setWidth, BitVec.truncate_eq_setWidth, BitVec.setWidth_and]
  rfl

theorem truncate32_and_0x1_rep (x : BitVec 64) :
    (x &&& 0x100000001#64).truncate 32 = x.truncate 32 &&& 1#32 := by
  rw [BitVec.truncate_eq_setWidth, BitVec.truncate_eq_setWidth, BitVec.setWidth_and]
  rfl

theorem truncate32_and_0x1_lit (x : BitVec 64) :
    (x &&& 1#64).truncate 32 = x.truncate 32 &&& 1#32 := by
  rw [BitVec.truncate_eq_setWidth, BitVec.truncate_eq_setWidth, BitVec.setWidth_and]
  rfl

@[simp]
theorem zeroExtend64_and_mask8_8 (b : BitVec 8) :
    b.zeroExtend 64 &&& 0xff#64 = b.zeroExtend 64 := by
  have hm : ∀ k : Fin 64, (0xff#64)[k.val]'k.isLt = decide (k.val < 8) := by decide
  ext i hi
  have h1 : (0xff#64)[i] = decide (i < 8) := hm ⟨i, hi⟩
  simp only [BitVec.zeroExtend, BitVec.getElem_and, BitVec.getElem_setWidth, h1]
  by_cases hlt : i < 8
  · simp [hlt]
  · have hge : 8 ≤ i := by omega
    simp [hlt, hge]

@[simp]
theorem zeroExtend64_and_mask16_8 (b : BitVec 8) :
    b.zeroExtend 64 &&& 0xffff#64 = b.zeroExtend 64 := by
  have hm : ∀ k : Fin 64, (0xffff#64)[k.val]'k.isLt = decide (k.val < 16) := by decide
  ext i hi
  have h1 : (0xffff#64)[i] = decide (i < 16) := hm ⟨i, hi⟩
  simp only [BitVec.zeroExtend, BitVec.getElem_and, BitVec.getElem_setWidth, h1]
  by_cases hlt : i < 16
  · simp [hlt]
  · have hge : 8 ≤ i := by omega
    simp [hlt, hge]

@[simp]
theorem zeroExtend64_and_mask32_8 (b : BitVec 8) :
    b.zeroExtend 64 &&& 0xffffffff#64 = b.zeroExtend 64 := by
  have hm : ∀ k : Fin 64, (0xffffffff#64)[k.val]'k.isLt = decide (k.val < 32) := by decide
  ext i hi
  have h1 : (0xffffffff#64)[i] = decide (i < 32) := hm ⟨i, hi⟩
  simp only [BitVec.zeroExtend, BitVec.getElem_and, BitVec.getElem_setWidth, h1]
  by_cases hlt : i < 32
  · simp [hlt]
  · have hge : 8 ≤ i := by omega
    simp [hlt, hge]

@[simp]
theorem zeroExtend64_and_mask16_16 (v : BitVec 16) :
    v.zeroExtend 64 &&& 0xffff#64 = v.zeroExtend 64 := by
  have hm : ∀ k : Fin 64, (0xffff#64)[k.val]'k.isLt = decide (k.val < 16) := by decide
  ext i hi
  have h1 : (0xffff#64)[i] = decide (i < 16) := hm ⟨i, hi⟩
  simp only [BitVec.zeroExtend, BitVec.getElem_and, BitVec.getElem_setWidth, h1]
  by_cases hlt : i < 16
  · simp [hlt]
  · have hge : 16 ≤ i := by omega
    simp [hlt, hge]

@[simp]
theorem zeroExtend64_and_mask32_16 (v : BitVec 16) :
    v.zeroExtend 64 &&& 0xffffffff#64 = v.zeroExtend 64 := by
  have hm : ∀ k : Fin 64, (0xffffffff#64)[k.val]'k.isLt = decide (k.val < 32) := by decide
  ext i hi
  have h1 : (0xffffffff#64)[i] = decide (i < 32) := hm ⟨i, hi⟩
  simp only [BitVec.zeroExtend, BitVec.getElem_and, BitVec.getElem_setWidth, h1]
  by_cases hlt : i < 32
  · simp [hlt]
  · have hge : 16 ≤ i := by omega
    simp [hlt, hge]

@[simp]
theorem bv_zero_or {w : Nat} (x : BitVec w) : (0#w ||| x) = x :=
  BitVec.zero_or

@[simp]
theorem bv_or_zero {w : Nat} (x : BitVec w) : (x ||| 0#w) = x :=
  BitVec.or_zero

@[simp]
theorem bv_or_fn_zero_left {w : Nat} (x : BitVec w) : BitVec.or 0#w x = x :=
  BitVec.zero_or

@[simp]
theorem bv_or_fn_zero_right {w : Nat} (x : BitVec w) : BitVec.or x 0#w = x :=
  BitVec.or_zero

@[simp]
theorem cons_getD_zero {α : Type} (x d : α) (xs : List α) :
    (x :: xs).getD 0 d = x := rfl

@[simp]
theorem cons_getElem?_zero_getD {α : Type} (x d : α) (xs : List α) :
    (x :: xs)[0]?.getD d = x := rfl

@[simp]
theorem sbfm64_sxtw (src : BitVec 64) :
    (src &&& 0xffffffff#64) |||
      ((if src.getLsbD 31 = true then 0xffffffffffffffff#64 else 0#64) &&&
        0xffffffff00000000#64) =
      (src.truncate 32).signExtend 64 := by
  have hm1 : ∀ k : Fin 64, (0xffffffff#64)[k.val]'k.isLt = decide (k.val < 32) := by decide
  have hm2 : ∀ k : Fin 64, (0xffffffff00000000#64)[k.val]'k.isLt = !decide (k.val < 32) := by decide
  have hmAll : ∀ k : Fin 64, (0xffffffffffffffff#64)[k.val]'k.isLt = true := by decide
  ext i hi
  have h1 : (0xffffffff#64)[i] = decide (i < 32) := hm1 ⟨i, hi⟩
  have h2 : (0xffffffff00000000#64)[i] = !decide (i < 32) := hm2 ⟨i, hi⟩
  have hall : (0xffffffffffffffff#64)[i] = true := hmAll ⟨i, hi⟩
  have h31eq : src.getLsbD 31 = src[31] := by simp
  have hmsb : (src.setWidth 32).msb = src[31] := by
    rw [BitVec.msb_eq_getLsbD_last, BitVec.getLsbD_setWidth]; simp
  rw [h31eq]
  simp only [BitVec.truncate, BitVec.getElem_or, BitVec.getElem_and,
    BitVec.getElem_signExtend, hmsb, h1, h2]
  by_cases h31 : src[31] = true <;> by_cases hlt : i < 32
  · simp [h31, hlt, hi]
  · simp [h31, hlt, hall]
  · simp [h31, hlt, hi]
  · simp [h31, hlt]

@[simp]
theorem sbfm64_sxth (src : BitVec 64) :
    (src &&& 0xffff#64) |||
      ((if src.getLsbD 15 = true then 0xffffffffffffffff#64 else 0#64) &&&
        0xffffffffffff0000#64) =
      (src.truncate 16).signExtend 64 := by
  have hm1 : ∀ k : Fin 64, (0xffff#64)[k.val]'k.isLt = decide (k.val < 16) := by decide
  have hm2 : ∀ k : Fin 64, (0xffffffffffff0000#64)[k.val]'k.isLt = !decide (k.val < 16) := by decide
  have hmAll : ∀ k : Fin 64, (0xffffffffffffffff#64)[k.val]'k.isLt = true := by decide
  ext i hi
  have h1 : (0xffff#64)[i] = decide (i < 16) := hm1 ⟨i, hi⟩
  have h2 : (0xffffffffffff0000#64)[i] = !decide (i < 16) := hm2 ⟨i, hi⟩
  have hall : (0xffffffffffffffff#64)[i] = true := hmAll ⟨i, hi⟩
  have h15eq : src.getLsbD 15 = src[15] := by simp
  have hmsb : (src.setWidth 16).msb = src[15] := by
    rw [BitVec.msb_eq_getLsbD_last, BitVec.getLsbD_setWidth]; simp
  rw [h15eq]
  simp only [BitVec.truncate, BitVec.getElem_or, BitVec.getElem_and,
    BitVec.getElem_signExtend, hmsb, h1, h2]
  by_cases h15 : src[15] = true <;> by_cases hlt : i < 16
  · simp [h15, hlt, hi]
  · simp [h15, hlt, hall]
  · simp [h15, hlt, hi]
  · simp [h15, hlt]

@[simp]
theorem sbfm64_sxtb (src : BitVec 64) :
    (src &&& 0xff#64) |||
      ((if src.getLsbD 7 = true then 0xffffffffffffffff#64 else 0#64) &&&
        0xffffffffffffff00#64) =
      (src.truncate 8).signExtend 64 := by
  have hm1 : ∀ k : Fin 64, (0xff#64)[k.val]'k.isLt = decide (k.val < 8) := by decide
  have hm2 : ∀ k : Fin 64, (0xffffffffffffff00#64)[k.val]'k.isLt = !decide (k.val < 8) := by decide
  have hmAll : ∀ k : Fin 64, (0xffffffffffffffff#64)[k.val]'k.isLt = true := by decide
  ext i hi
  have h1 : (0xff#64)[i] = decide (i < 8) := hm1 ⟨i, hi⟩
  have h2 : (0xffffffffffffff00#64)[i] = !decide (i < 8) := hm2 ⟨i, hi⟩
  have hall : (0xffffffffffffffff#64)[i] = true := hmAll ⟨i, hi⟩
  have h7eq : src.getLsbD 7 = src[7] := by simp
  have hmsb : (src.setWidth 8).msb = src[7] := by
    rw [BitVec.msb_eq_getLsbD_last, BitVec.getLsbD_setWidth]; simp
  rw [h7eq]
  simp only [BitVec.truncate, BitVec.getElem_or, BitVec.getElem_and,
    BitVec.getElem_signExtend, hmsb, h1, h2]
  by_cases h7 : src[7] = true <;> by_cases hlt : i < 8
  · simp [h7, hlt, hi]
  · simp [h7, hlt, hall]
  · simp [h7, hlt, hi]
  · simp [h7, hlt]

theorem bv64_add_negImm_eq_sub (base imm : BitVec 64) (k : Nat)
    (h : (imm + BitVec.ofNat 64 k == 0#64) = true) :
    base + imm = base - BitVec.ofNat 64 k := by
  have heq : imm + BitVec.ofNat 64 k = 0#64 := beq_iff_eq.mp h
  have himm : imm = -(BitVec.ofNat 64 k) := by
    calc imm = (imm + BitVec.ofNat 64 k) - BitVec.ofNat 64 k := (BitVec.add_sub_cancel _ _).symm
    _ = 0#64 - BitVec.ofNat 64 k := by rw [heq]
    _ = -(BitVec.ofNat 64 k) := BitVec.zero_sub _
  rw [himm, BitVec.sub_eq_add_neg]

theorem MachineRegs.eta_eq (rb : MachineRegs) :
    rb = MachineRegs.mk
      rb.x0 rb.x1 rb.x2 rb.x3 rb.x4 rb.x5 rb.x6 rb.x7
      rb.x8 rb.x9 rb.x10 rb.x11 rb.x12 rb.x13 rb.x14 rb.x15
      rb.x16 rb.x17 rb.x18 rb.x19 rb.x20 rb.x21 rb.x22 rb.x23
      rb.x24 rb.x25 rb.x26 rb.x27 rb.x28 rb.x29 rb.x30
      rb.sp rb.pstate rb.fpsr rb.simd := rfl

theorem SimdRegs.eta_eq (sr : SimdRegs) :
    sr = SimdRegs.mk
      sr.v0 sr.v1 sr.v2 sr.v3 sr.v4 sr.v5 sr.v6 sr.v7
      sr.v8 sr.v9 sr.v10 sr.v11 sr.v12 sr.v13 sr.v14 sr.v15
      sr.v16 sr.v17 sr.v18 sr.v19 sr.v20 sr.v21 sr.v22 sr.v23
      sr.v24 sr.v25 sr.v26 sr.v27 sr.v28 sr.v29 sr.v30 sr.v31 := rfl

/-! ## 2. Subslice & Zero-Initialized Buffer Simplification Lemmas -/

@[simp]
theorem readSlice_zero_cons_one (b : BitVec 8) (rest : List (BitVec 8)) :
    Carbon.Pure.readSlice (b :: rest) 0 1 = [b] := rfl

@[simp]
theorem readSlice_zero_leBytes16 (v : BitVec 16) :
    Carbon.Pure.readSlice (Arm64.leBytes16 v) 0 2 = Arm64.leBytes16 v := rfl

@[simp]
theorem readSlice_zero_leBytes16_append (v : BitVec 16) (rest : List (BitVec 8)) :
    Carbon.Pure.readSlice (Arm64.leBytes16 v ++ rest) 0 2 = Arm64.leBytes16 v := by
  unfold Carbon.Pure.readSlice Arm64.leBytes16
  rfl

@[simp]
theorem readSlice_zero_leBytes32 (v : BitVec 32) :
    Carbon.Pure.readSlice (Arm64.leBytes32 v) 0 4 = Arm64.leBytes32 v := rfl

@[simp]
theorem readSlice_zero_leBytes32_append (v : BitVec 32) (rest : List (BitVec 8)) :
    Carbon.Pure.readSlice (Arm64.leBytes32 v ++ rest) 0 4 = Arm64.leBytes32 v := by
  unfold Carbon.Pure.readSlice Arm64.leBytes32
  rfl

@[simp]
theorem readSlice_zero_leBytes64 (v : BitVec 64) :
    Carbon.Pure.readSlice (Arm64.leBytes64 v) 0 8 = Arm64.leBytes64 v := rfl

@[simp]
theorem readSlice_zero_leBytes64_append (v : BitVec 64) (rest : List (BitVec 8)) :
    Carbon.Pure.readSlice (Arm64.leBytes64 v ++ rest) 0 8 = Arm64.leBytes64 v := by
  unfold Carbon.Pure.readSlice Arm64.leBytes64
  rfl

@[simp]
theorem readSlice_zero_leBytes128 (v : BitVec 128) :
    Carbon.Pure.readSlice (Arm64.leBytes128 v) 0 16 = Arm64.leBytes128 v := by
  unfold Carbon.Pure.readSlice Arm64.leBytes128 Arm64.leBytes64
  rfl

@[simp]
theorem readSlice_zero_leBytes128_append (v : BitVec 128) (rest : List (BitVec 8)) :
    Carbon.Pure.readSlice (Arm64.leBytes128 v ++ rest) 0 16 = Arm64.leBytes128 v := by
  unfold Carbon.Pure.readSlice Arm64.leBytes128 Arm64.leBytes64
  rfl

theorem readSlice_append_right_of_le {chunk rest : List (BitVec 8)} {L off len : Nat}
    (hL : chunk.length = L) (hle : L ≤ off := by decide) :
    Carbon.Pure.readSlice (chunk ++ rest) off len =
      Carbon.Pure.readSlice rest (off - L) len := by
  subst hL
  unfold Carbon.Pure.readSlice
  rw [List.drop_append, List.drop_eq_nil_of_le hle, List.nil_append]

theorem readSlice_cons_of_pos (b : BitVec 8) (rest : List (BitVec 8)) (off len : Nat)
    (h : 1 ≤ off := by decide) :
    Carbon.Pure.readSlice (b :: rest) off len =
      Carbon.Pure.readSlice rest (off - 1) len := by
  match off, h with
  | _ + 1, _ =>
    unfold Carbon.Pure.readSlice
    simp

theorem writeSlice_zero_exact {old patch : List (BitVec 8)} (h : old.length = patch.length) :
    Carbon.Pure.writeSlice old 0 patch = patch := by
  unfold Carbon.Pure.writeSlice
  simp [List.drop_eq_nil_of_le (Nat.le_of_eq h)]

theorem writeSlice_append_left_exact {chunk rest patch : List (BitVec 8)}
    (h : chunk.length = patch.length) :
    Carbon.Pure.writeSlice (chunk ++ rest) 0 patch = patch ++ rest := by
  unfold Carbon.Pure.writeSlice
  rw [List.take_zero, List.nil_append, Nat.zero_add, ← h, List.drop_left]

theorem writeSlice_append_right_of_le {chunk rest patch : List (BitVec 8)} {L off : Nat}
    (hL : chunk.length = L) (hle : L ≤ off := by decide) :
    Carbon.Pure.writeSlice (chunk ++ rest) off patch =
      chunk ++ Carbon.Pure.writeSlice rest (off - L) patch := by
  subst hL
  unfold Carbon.Pure.writeSlice
  have htake : (chunk ++ rest).take off = chunk ++ rest.take (off - chunk.length) := by
    rw [List.take_append, List.take_of_length_le hle]
  have hdrop : (chunk ++ rest).drop (off + patch.length) =
      rest.drop ((off - chunk.length) + patch.length) := by
    rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append]
    congr 1
    omega
  simp only [htake, hdrop, List.append_assoc]

theorem readSlice_zero_full {bs : List (BitVec 8)} {w : Nat} (h : bs.length = w) :
    Carbon.Pure.readSlice bs 0 w = bs := by
  subst h
  unfold Carbon.Pure.readSlice
  simp

theorem readSlice_append_left_of_le {chunk rest : List (BitVec 8)} {L off len : Nat}
    (hL : chunk.length = L) (hle : off + len ≤ L := by decide) :
    Carbon.Pure.readSlice (chunk ++ rest) off len = Carbon.Pure.readSlice chunk off len := by
  subst hL
  unfold Carbon.Pure.readSlice
  rw [List.drop_append]
  have hlen : len ≤ (chunk.drop off).length := by simp; omega
  rw [List.take_append_of_le_length hlen]

theorem readSlice_append_span_of_le {chunk rest : List (BitVec 8)} {L off len : Nat}
    (hL : chunk.length = L) (h1 : off ≤ L := by decide) (h2 : L ≤ off + len := by decide) :
    Carbon.Pure.readSlice (chunk ++ rest) off len =
      Carbon.Pure.readSlice chunk off (L - off) ++
        Carbon.Pure.readSlice rest 0 (off + len - L) := by
  subst hL
  unfold Carbon.Pure.readSlice
  rw [List.drop_zero, List.drop_append, Nat.sub_eq_zero_of_le h1, List.drop_zero, List.take_append]
  have hdl : (chunk.drop off).length = chunk.length - off := List.length_drop
  have htake1 : (chunk.drop off).take len = (chunk.drop off).take (chunk.length - off) := by
    rw [List.take_of_length_le (by omega), List.take_of_length_le (by omega)]
  rw [htake1, hdl]
  have hsub : len - (chunk.length - off) = off + len - chunk.length := by omega
  rw [hsub]

theorem writeSlice_append_left_of_le {chunk rest patch : List (BitVec 8)} {L P off : Nat}
    (hL : chunk.length = L) (hP : patch.length = P) (hle : off + P ≤ L := by decide) :
    Carbon.Pure.writeSlice (chunk ++ rest) off patch =
      Carbon.Pure.writeSlice chunk off patch ++ rest := by
  subst hL hP
  unfold Carbon.Pure.writeSlice
  have htake : (chunk ++ rest).take off = chunk.take off :=
    List.take_append_of_le_length (by omega)
  have hdrop : (chunk ++ rest).drop (off + patch.length) =
      chunk.drop (off + patch.length) ++ rest := by
    rw [List.drop_append, Nat.sub_eq_zero_of_le hle, List.drop_zero]
  simp only [htake, hdrop, List.append_assoc]

theorem writeSlice_append_span_of_le {chunk rest patch : List (BitVec 8)} {L P off : Nat}
    (hL : chunk.length = L) (hP : patch.length = P)
    (h1 : off < L := by decide) (h2 : L < off + P := by decide) :
    Carbon.Pure.writeSlice (chunk ++ rest) off patch =
      Carbon.Pure.writeSlice chunk off (Carbon.Pure.readSlice patch 0 (L - off)) ++
        Carbon.Pure.writeSlice rest 0 (Carbon.Pure.readSlice patch (L - off) (off + P - L)) := by
  subst hL hP
  unfold Carbon.Pure.writeSlice Carbon.Pure.readSlice
  have htakeL : (chunk ++ rest).take off = chunk.take off :=
    List.take_append_of_le_length (by omega)
  have hdropL : (chunk ++ rest).drop (off + patch.length) =
      rest.drop (off + patch.length - chunk.length) := by
    rw [List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append]
  have hp1_len : (patch.take (chunk.length - off)).length = chunk.length - off :=
    List.length_take_of_le (by omega)
  have hc_drop : chunk.drop (off + (patch.take (chunk.length - off)).length) = [] := by
    rw [hp1_len]; exact List.drop_eq_nil_of_le (by omega)
  have hp2_eq : (patch.drop (chunk.length - off)).take (off + patch.length - chunk.length) =
      patch.drop (chunk.length - off) :=
    List.take_of_length_le (by simp; omega)
  have hp2_len : (patch.drop (chunk.length - off)).length = off + patch.length - chunk.length := by
    simp; omega
  simp only [List.drop_zero, List.take_zero, List.nil_append, Nat.zero_add,
    htakeL, hdropL, hc_drop, List.append_nil, hp2_eq, hp2_len, List.append_assoc]
  rw [← List.append_assoc (patch.take (chunk.length - off)), List.take_append_drop]

@[simp]
theorem readSlice_zero_leBytes128_eight (v : BitVec 128) :
    Carbon.Pure.readSlice (Arm64.leBytes128 v) 0 8 = Arm64.leBytes64 (v.extractLsb' 0 64) := by
  unfold Arm64.leBytes128
  exact readSlice_zero_leBytes64_append _ _

@[simp]
theorem readSlice_eight_leBytes128_eight (v : BitVec 128) :
    Carbon.Pure.readSlice (Arm64.leBytes128 v) 8 8 = Arm64.leBytes64 (v.extractLsb' 64 64) := by
  unfold Arm64.leBytes128 Carbon.Pure.readSlice Arm64.leBytes64
  rfl

@[simp]
theorem word16OfBytesLE_append_assoc (xs ys zs : List (BitVec 8)) (off : Nat) :
    Arm64.word16OfBytesLE ((xs ++ ys) ++ zs) off = Arm64.word16OfBytesLE (xs ++ (ys ++ zs)) off := by
  rw [List.append_assoc]

@[simp]
theorem word32OfBytesLE_append_assoc (xs ys zs : List (BitVec 8)) (off : Nat) :
    Arm64.word32OfBytesLE ((xs ++ ys) ++ zs) off = Arm64.word32OfBytesLE (xs ++ (ys ++ zs)) off := by
  rw [List.append_assoc]

@[simp]
theorem word64OfBytesLE_append_assoc (xs ys zs : List (BitVec 8)) (off : Nat) :
    Arm64.word64OfBytesLE ((xs ++ ys) ++ zs) off = Arm64.word64OfBytesLE (xs ++ (ys ++ zs)) off := by
  rw [List.append_assoc]

@[simp]
theorem word128OfBytesLE_append_assoc (xs ys zs : List (BitVec 8)) (off : Nat) :
    Arm64.word128OfBytesLE ((xs ++ ys) ++ zs) off = Arm64.word128OfBytesLE (xs ++ (ys ++ zs)) off := by
  rw [List.append_assoc]

@[simp]
theorem word128OfBytesLE_leBytes64_append_leBytes64 (a b : BitVec 64) :
    Arm64.word128OfBytesLE (Arm64.leBytes64 a ++ Arm64.leBytes64 b) 0 = b ++ a := by
  simp [Arm64.word128OfBytesLE]

@[simp]
theorem word128OfBytesLE_leBytes64_append_leBytes64_append (a b : BitVec 64)
    (rest : List (BitVec 8)) :
    Arm64.word128OfBytesLE (Arm64.leBytes64 a ++ (Arm64.leBytes64 b ++ rest)) 0 = b ++ a := by
  simp [Arm64.word128OfBytesLE]

@[simp]
theorem getD_replicate_zero (n off : Nat) :
    (List.replicate n (0#8)).getD off 0#8 = 0#8 := by
  by_cases h : off < n
  · simp [List.getD, h]
  · simp [List.getD, h]

@[simp]
theorem getElem?_replicate_zero_getD (n off : Nat) :
    (List.replicate n 0#8)[off]?.getD 0#8 = 0#8 := by
  by_cases h : off < n <;> simp [h]

@[simp]
theorem word16OfBytesLE_replicate_zero (n off : Nat) :
    Arm64.word16OfBytesLE (List.replicate n 0#8) off = 0#16 := by
  simp [Arm64.word16OfBytesLE]

@[simp]
theorem word32OfBytesLE_replicate_zero (n off : Nat) :
    Arm64.word32OfBytesLE (List.replicate n 0#8) off = 0#32 := by
  simp [Arm64.word32OfBytesLE]

@[simp]
theorem word64OfBytesLE_replicate_zero (n off : Nat) :
    Arm64.word64OfBytesLE (List.replicate n 0#8) off = 0#64 := by
  simp [Arm64.word64OfBytesLE]

@[simp]
theorem word128OfBytesLE_replicate_zero (n off : Nat) :
    Arm64.word128OfBytesLE (List.replicate n 0#8) off = 0#128 := by
  simp [Arm64.word128OfBytesLE]

@[simp]
theorem readSlice_replicate_zero (n off len : Nat) :
    Carbon.Pure.readSlice (List.replicate n 0#8) off len =
      List.replicate (min len (n - off)) 0#8 := by
  simp [Carbon.Pure.readSlice]

/-! ## 3. `Reaches` Congruence, Stack Frame, & Return Combinators -/

theorem Reaches.congr_pc {onExit : ProcessOutcome → Prop} {pc1 pc2 : BitVec 64}
    {P : SepProp} {post : BitVec 64 → SepProp}
    (hpc : pc1 = pc2) (h : Reaches onExit pc2 P post) :
    Reaches onExit pc1 P post :=
  hpc ▸ h

theorem Reaches.congr_pc_regs_ctx {onExit : ProcessOutcome → Prop} {pc1 pc2 : BitVec 64}
    {ctx R : SepProp} {rb1 rb2 : MachineRegs} {post : BitVec 64 → SepProp}
    (hpc : pc1 = pc2) (hrb : rb1 = rb2)
    (h : Reaches onExit pc2 (ctx ∗ regsOwn rb2 ∗ R) post) :
    Reaches onExit pc1 (ctx ∗ regsOwn rb1 ∗ R) post := by
  rw [hpc, hrb]
  exact h

theorem Reaches.congr_pc_regs {onExit : ProcessOutcome → Prop} {pc1 pc2 : BitVec 64}
    {R : SepProp} {rb1 rb2 : MachineRegs} {post : BitVec 64 → SepProp}
    (hpc : pc1 = pc2) (hrb : rb1 = rb2)
    (h : Reaches onExit pc2 (regsOwn rb2 ∗ R) post) :
    Reaches onExit pc1 (regsOwn rb1 ∗ R) post := by
  rw [hpc, hrb]
  exact h

/-- Allocate a `frame`-byte stack frame from `StackBelow sp cap` (`frame ≤ cap`), introducing
    `hsp_bound : frame ≤ sp.toNat` and splitting off `ptsToUninit (sp - BitVec.ofNat 64 frame) frame`. -/
theorem Reaches.alloc_stack_frame {onExit : ProcessOutcome → Prop} {pc sp : BitVec 64}
    {cap frame : Nat} {R : SepProp} {post : BitVec 64 → SepProp}
    (hle : frame ≤ cap)
    (hcont : frame ≤ sp.toNat →
      Reaches onExit pc
        (StackBelow (sp - BitVec.ofNat 64 frame) (cap - frame) ∗
          ptsToUninit (sp - BitVec.ofNat 64 frame) frame ∗ R)
        post) :
    Reaches onExit pc (StackBelow sp cap ∗ R) post := by
  have halloc :
      (StackBelow sp cap ∗ R) ⊢
        (⌜frame ≤ sp.toNat⌝ ∗
          StackBelow (sp - BitVec.ofNat 64 frame) (cap - frame) ∗
          ptsToUninit (sp - BitVec.ofNat 64 frame) frame ∗ R) := by
    refine Entails.trans (sepConj_mono_left R (stackBelow_alloc hle)) ?_
    simp only [sepConj_assoc]
    exact Entails.rfl
  refine Reaches.mono_pre halloc ?_
  refine Reaches.assert_pure (sepConj_elim_left _ _) fun hsp_bound => ?_
  exact Reaches.mono_pre (sepConj_elim_right _ _) (hcont hsp_bound)

/-- Reunite an initialized `frame`-byte stack frame `ptsTo (sp - frame) .full bs` with
    `StackBelow (sp - frame) rem` back into `StackBelow sp (rem + frame)`. -/
theorem Reaches.free_stack_frame {onExit : ProcessOutcome → Prop} {pc sp : BitVec 64}
    {rem frame : Nat} {bs : List (BitVec 8)} {R : SepProp} {post : BitVec 64 → SepProp}
    (hlen : bs.length = frame)
    (hf : frame ≤ sp.toNat)
    (hcont : Reaches onExit pc (StackBelow sp (rem + frame) ∗ R) post) :
    Reaches onExit pc
      (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
        ptsTo (sp - BitVec.ofNat 64 frame) .full bs ∗ R)
      post := by
  have hpre :
      (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
        ptsTo (sp - BitVec.ofNat 64 frame) .full bs ∗ R) =
        ((StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
          ptsTo (sp - BitVec.ofNat 64 frame) .full bs) ∗ R) := by
    ac_rfl
  rw [hpre]
  exact Reaches.bupd_left
    (Entails.trans (sepConj_mono_left R (stackBelow_free hlen hf)) (bupd_frame_r _ R))
    hcont

/-- Variant of `Reaches.free_stack_frame` normalizing `rem + frame = capOut` (e.g.
    `cap - frame + frame = cap` when `frame ≤ cap`). -/
theorem Reaches.free_stack_frame_eq {onExit : ProcessOutcome → Prop} {pc sp : BitVec 64}
    {rem frame capOut : Nat} {bs : List (BitVec 8)} {R : SepProp} {post : BitVec 64 → SepProp}
    (hlen : bs.length = frame)
    (hf : frame ≤ sp.toNat)
    (hcap : rem + frame = capOut)
    (hcont : Reaches onExit pc (StackBelow sp capOut ∗ R) post) :
    Reaches onExit pc
      (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
        ptsTo (sp - BitVec.ofNat 64 frame) .full bs ∗ R)
      post := by
  subst hcap
  exact Reaches.free_stack_frame hlen hf hcont

/-- Reunite an uninitialized `frame`-byte stack frame `ptsToUninit (sp - frame) frame` with
    `StackBelow (sp - frame) rem` back into `StackBelow sp (rem + frame)`. -/
theorem Reaches.free_stack_frame_uninit {onExit : ProcessOutcome → Prop} {pc sp : BitVec 64}
    {rem frame : Nat} {R : SepProp} {post : BitVec 64 → SepProp}
    (hf : frame ≤ sp.toNat)
    (hcont : Reaches onExit pc (StackBelow sp (rem + frame) ∗ R) post) :
    Reaches onExit pc
      (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
        ptsToUninit (sp - BitVec.ofNat 64 frame) frame ∗ R)
      post := by
  have hpre :
      (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
        ptsToUninit (sp - BitVec.ofNat 64 frame) frame ∗ R) =
        (StackBelow sp (rem + frame) ∗ R) := by
    rw [← sepConj_assoc, stackBelow_free_uninit hf]
  rw [hpre]
  exact hcont

/-- Variant of `Reaches.free_stack_frame_uninit` normalizing `rem + frame = capOut`. -/
theorem Reaches.free_stack_frame_uninit_eq {onExit : ProcessOutcome → Prop} {pc sp : BitVec 64}
    {rem frame capOut : Nat} {R : SepProp} {post : BitVec 64 → SepProp}
    (hf : frame ≤ sp.toNat)
    (hcap : rem + frame = capOut)
    (hcont : Reaches onExit pc (StackBelow sp capOut ∗ R) post) :
    Reaches onExit pc
      (StackBelow (sp - BitVec.ofNat 64 frame) rem ∗
        ptsToUninit (sp - BitVec.ofNat 64 frame) frame ∗ R)
      post := by
  subst hcap
  exact Reaches.free_stack_frame_uninit hf hcont

theorem ptsToUninit_merge_step {base : BitVec 64} {m n : Nat} (h : m + n ≤ 2 ^ 64) :
    (ptsToUninit base m ∗ ptsToUninit (base + BitVec.ofNat 64 m) n) =
      ptsToUninit base (m + n) :=
  (ptsToUninit_add h).symm

/-- Flavor-parameterized return rule closing an `AbiCallOk`-shaped return goal at
    `pc = targetPc` (`rb0.x30`) by instantiating the postcondition register witness `rb' := rb`
    and framing `P ⊢ |==> (regsOwn rb ∗ Q rb)`. -/
theorem Reaches.retFor {onExit : ProcessOutcome → Prop} {pc targetPc : BitVec 64}
    {flavor : AbiFlavor} {rb0 rb : MachineRegs} {P : SepProp} {Q : MachineRegs → SepProp}
    (hpc : pc = targetPc)
    (hcs : CalleeSavedPreservedFor flavor rb0 rb)
    (hframe : P ⊢ |==> (regsOwn rb ∗ Q rb)) :
    Reaches onExit pc P
      (fun pc' => ⌜pc' = targetPc⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') := by
  subst hpc
  refine Reaches.bupd_left hframe ?_
  refine Reaches.mono_post ?_ (Reaches.refl onExit pc (regsOwn rb ∗ Q rb))
  intro pc'
  refine sepConj_mono_right _ ?_
  refine Entails.trans ?_
    (sepExists_intro (fun rb' => ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') rb)
  exact Entails.trans (assert_pure_left (pure_intro hcs)) Entails.rfl

/-- Close a standard AAPCS64 (`.sysv`) `AbiCallOk`-shaped return goal at `pc = targetPc`
    (`rb0.x30`) by instantiating the postcondition register witness `rb' := rb` and framing
    `P ⊢ |==> (regsOwn rb ∗ Q rb)`. -/
theorem Reaches.ret {onExit : ProcessOutcome → Prop} {pc targetPc : BitVec 64}
    {rb0 rb : MachineRegs} {P : SepProp} {Q : MachineRegs → SepProp}
    (hpc : pc = targetPc)
    (hcs : CalleeSavedPreserved rb0 rb)
    (hframe : P ⊢ |==> (regsOwn rb ∗ Q rb)) :
    Reaches onExit pc P
      (fun pc' => ⌜pc' = targetPc⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreserved rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') :=
  Reaches.retFor (flavor := .sysv) hpc hcs hframe

/-- Case-split `(P ∨ₛ Q) ∗ R` at the front of a `Reaches` precondition. -/
theorem Reaches.or_sep_left {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P Q R : SepProp} {post : BitVec 64 → SepProp}
    (hp : Reaches onExit pc (P ∗ R) post) (hq : Reaches onExit pc (Q ∗ R) post) :
    Reaches onExit pc ((P ∨ₛ Q) ∗ R) post := by
  rw [sepOr_sepConj_left]
  exact Reaches.or_left hp hq

/-- Run `decide` with `maxRecDepth` raised to at least `65536` so `CodeAtom` byte-length,
    relocation-absence, and word-decoding autoparams work on `>128`-byte atoms without
    per-file `set_option maxRecDepth`. -/
syntax (name := atomDecideTac) "atom_decide" : tactic

@[tactic atomDecideTac]
meta def evalAtomDecide : Lean.Elab.Tactic.Tactic := fun _ =>
  Lean.withOptions (fun o => Lean.maxRecDepth.set o (Nat.max (Lean.maxRecDepth.get o) 65536)) do
    Lean.Elab.Tactic.evalTactic (← `(tactic| decide))

/-! ## 4. Atom-Level `noReloc` Memory, System-Register, & Syscall Steppers -/

private theorem with_atom_word_noReloc {onExit : ProcessOutcome → Prop}
    {ctx Q : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0)
    (hoff_bound : off + 4 ≤ atom.bytes.length)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none)
    (halign_atom : Nat.max atom.align 4 % 4 = 0)
    (hk :
      (ctx ⊢ codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (Arm64.leBytes32 (Arm64.word32OfBytesLE atom.bytes off))) →
      (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ Q) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ Q) post := by
  have hw := Entails.trans hctx (codeAtomLoaded_word_noReloc hoff_align hoff_bound hnone halign_atom)
  have hpure : (ctx ∗ Q) ⊢ ⌜(pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ :=
    Entails.trans (sepConj_elim_left ctx Q) (Entails.trans hw (sepConj_elim_left _ _))
  have hcode := Entails.trans hw (sepConj_elim_right _ _)
  exact Reaches.assert_pure hpure (hk hcode)

/-- Exact-match memory load at a non-relocated `CodeAtom` offset. -/
theorem step_atom_memRead_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb bs =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemRead_in_ctx hcode halign hdec hsp had hlen hfin hcont

/-- Subslice-at-offset memory load at a non-relocated `CodeAtom` offset. -/
theorem step_atom_memRead_slice_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {dq : Dfrac} {fullBs : List (BitVec 8)} {offSlice width : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + width ≤ fullBs.length)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb
      (Carbon.Pure.readSlice fullBs offSlice width) = some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base dq fullBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base dq fullBs ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemRead_slice_in_ctx hcode halign hdec hsp had haddr hbnd hfin hcont

/-- Exact-match memory store overwriting `ptsTo addr .full oldBs` at a non-relocated offset. -/
theorem step_atom_memWrite_ptsTo_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hlen : oldBs.length = newBs.length)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemWrite_ptsTo_in_ctx hcode halign hdec hsp heval hlen hcont

/-- Exact-match memory store initializing `ptsToUninit addr newBs.length` at a non-relocated offset. -/
theorem step_atom_memWrite_uninit_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_in_ctx hcode halign hdec hsp heval hcont

/-- Subslice-at-offset memory store updating `ptsTo base .full fullBs` in-place via `writeSlice`. -/
theorem step_atom_memWrite_slice_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {fullBs newBs : List (BitVec 8)} {offSlice : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ fullBs.length)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemWrite_slice_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Interior subslice store into `ptsToUninit base totalLen` (`0 < offSlice`, `offSlice + len < totalLen`). -/
theorem step_atom_memWrite_uninit_slice_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsToUninit base offSlice ∗
        ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offSlice + newBs.length))
          (totalLen - (offSlice + newBs.length)) ∗
        R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_slice_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Prefix (`offSlice = 0`) store into `ptsToUninit base totalLen`. -/
theorem step_atom_memWrite_uninit_prefix_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hbnd : newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsTo base .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 newBs.length) (totalLen - newBs.length) ∗
        R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_prefix_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Suffix (`offSlice + newBs.length = totalLen`) store into `ptsToUninit base totalLen`. -/
theorem step_atom_memWrite_uninit_suffix_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length = totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsToUninit base offSlice ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_suffix_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Exact full-buffer (`addr = base`, `newBs.length = totalLen`) store into `ptsToUninit base totalLen`. -/
theorem step_atom_memWrite_uninit_exact_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hlen : newBs.length = totalLen)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_exact_in_ctx hcode halign hdec hsp heval haddr hlen hcont

/-- Exact-match atomic RMW (`CAS*`, `SWP*`, `LD<op>*`) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_memRmw_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)} {width : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (hlen : oldBs.length = width)
    (hfin : evalMemRmwFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb oldBs =
      some (newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemRmw_in_ctx hcode halign hdec hal had hlen hfin hcont

/-- Subslice-at-offset atomic RMW (`CAS*`, `SWP*`, `LD<op>*`) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_memRmw_slice_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {fullBs newBs : List (BitVec 8)} {offSlice width : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some inst)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + width ≤ fullBs.length)
    (hfin : evalMemRmwFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb
      (Carbon.Pure.readSlice fullBs offSlice width) = some (newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_evalMemRmw_slice_in_ctx hcode halign hdec hal had haddr hbnd hfin hcont

/-- Exact-match `STXR*` / `STLXR*` step at a non-relocated `CodeAtom` offset over `ptsTo ea .full oldBs`
    and `exclFuel k`, producing `[ok, fail]` continuation obligations. -/
theorem step_atom_stxr_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {ea : BitVec 64} {oldBs newBs : List (BitVec 8)} {k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (hlen_old : oldBs.length = sz.bytes)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo ea .full newBs ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsTo ea .full oldBs ∗ exclFuel (k - 1) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo ea .full oldBs ∗ exclFuel k ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_stxr_in_ctx hcode halign hdec hal hea hlen_old hnew hcont_ok hcont_fail

/-- Subslice-at-offset `STXR*` / `STLXR*` step at a non-relocated `CodeAtom` offset over
    `ptsTo base .full fullBs` and `exclFuel k`. -/
theorem step_atom_stxr_slice_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {base ea : BitVec 64} {fullBs newBs : List (BitVec 8)} {offSlice k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (haddr : ea = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + sz.bytes ≤ fullBs.length)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
        ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
        ptsTo base .full fullBs ∗ exclFuel (k - 1) ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ exclFuel k ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_stxr_slice_in_ctx hcode halign hdec hal hea haddr hbnd hnew hcont_ok hcont_fail

/-- Exact-match `STXR*` / `STLXR*` step at a non-relocated `CodeAtom` offset over
    `ptsToUninit ea sz.bytes` and `exclFuel k`. -/
theorem step_atom_stxr_uninit_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {ea : BitVec 64} {newBs : List (BitVec 8)} {k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo ea .full newBs ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsToUninit ea sz.bytes ∗ exclFuel (k - 1) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit ea sz.bytes ∗ exclFuel k ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_stxr_uninit_in_ctx hcode halign hdec hal hea hnew hcont_ok hcont_fail

/-- Subslice-at-offset `STXR*` / `STLXR*` step at a non-relocated `CodeAtom` offset over
    `ptsToUninit base totalLen` and `exclFuel k`. -/
theorem step_atom_stxr_uninit_slice_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {base ea : BitVec 64} {newBs : List (BitVec 8)} {totalLen offSlice k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (haddr : ea = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + sz.bytes ≤ totalLen)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
        ptsToUninit base offSlice ∗
        ptsTo ea .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offSlice + sz.bytes))
          (totalLen - (offSlice + sz.bytes)) ∗
        exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
        ptsToUninit base totalLen ∗ exclFuel (k - 1) ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ exclFuel k ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_stxr_uninit_slice_in_ctx hcode halign hdec hal hea haddr hbnd hnew
      hcont_ok hcont_fail

/-- Step `MRS Xt, TPIDR_EL0` at a non-relocated `CodeAtom` offset. -/
theorem step_atom_mrs_tpidr_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rt : Reg} {rb : MachineRegs} {dq : Dfrac} {tp : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some (.sysReg true 0x5e82#15 rt))
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 rt tp) ∗ tpidrOwn dq tp ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ tpidrOwn dq tp ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_mrs_tpidr_in_ctx hcode halign hdec hcont

/-- Step `MSR TPIDR_EL0, Xt` at a non-relocated `CodeAtom` offset. -/
theorem step_atom_msr_tpidr_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rt : Reg} {rb : MachineRegs} {oldTp : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some (.sysReg false 0x5e82#15 rt))
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn rb ∗ tpidrOwn .full (rb.readReg64 rt) ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ tpidrOwn .full oldTp ∗ R) post :=
  with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign =>
    Reaches.step_msr_tpidr_in_ctx hcode halign hdec hcont

private theorem reaches_bind_code_in_ctx {onExit : ProcessOutcome → Prop}
    {pc nextPc : BitVec 64} {ctx A B R : SepProp} [SepPersistent ctx]
    {w : BitVec 32} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (Arm64.leBytes32 w))
    (hstep : Reaches onExit pc (codeAt pc (Arm64.leBytes32 w) ∗ A) (fun pc' => ⌜pc' = nextPc⌝ ∗ B))
    (hcont : Reaches onExit nextPc (ctx ∗ B ∗ R) post) :
    Reaches onExit pc (ctx ∗ A ∗ R) post := by
  have hpre : (ctx ∗ A ∗ R) ⊢ ((codeAt pc (Arm64.leBytes32 w) ∗ A) ∗ (ctx ∗ R)) := by
    have hdup : ctx ⊢ (codeAt pc (Arm64.leBytes32 w) ∗ ctx) :=
      Entails.trans (Entails.of_eq (pers_dup ctx)) (sepConj_mono_left ctx hcode)
    refine Entails.trans (sepConj_mono_left (A ∗ R) hdup) ?_
    exact Entails.of_eq (by ac_rfl)
  refine Reaches.mono_pre hpre ?_
  have hfr := Reaches.frame (ctx ∗ R) hstep
  have hmid :
      (fun pc' => (⌜pc' = nextPc⌝ ∗ B) ∗ (ctx ∗ R)) =
        (fun pc' => ⌜pc' = nextPc⌝ ∗ (ctx ∗ B ∗ R)) := by
    funext pc'
    ac_rfl
  rw [hmid] at hfr
  exact Reaches.bind_at hfr hcont

/-- Step `SVC #0` `SYS_read` (`fd = 0` stdin into `ptsToUninit rb.x1 rb.x2.toNat`) at a
    non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_read_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {rem : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_READ)
    (hfd : rb.x0.truncate 32 = 0#32)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let chunk := rem.take rb.x2.toNat
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗
          regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
          ptsTo rb.x1 .full chunk ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗
          stdinStream (rem.drop rb.x2.toNat) ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x1 rb.x2.toNat ∗ stdinStream rem ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x1 rb.x2.toNat ∗ stdinStream rem ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x1 rb.x2.toNat ∗ stdinStream rem) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode (Reaches.step_sys_read_stdin halign hnr hfd hmax hzero) ?_
  dsimp only at hcont
  have hassoc_post :
      (ctx ∗
        (regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take rb.x2.toNat).length } ∗
          ptsTo rb.x1 .full (rem.take rb.x2.toNat) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take rb.x2.toNat).length)
            (rb.x2.toNat - (rem.take rb.x2.toNat).length) ∗
          stdinStream (rem.drop rb.x2.toNat)) ∗ R) =
        (ctx ∗
          regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take rb.x2.toNat).length } ∗
          ptsTo rb.x1 .full (rem.take rb.x2.toNat) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take rb.x2.toNat).length)
            (rb.x2.toNat - (rem.take rb.x2.toNat).length) ∗
          stdinStream (rem.drop rb.x2.toNat) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_read` (`fd = 0` stdin overwriting `ptsTo rb.x1 .full oldBs`) at a
    non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_read_ptsTo_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {oldBs rem : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_READ)
    (hfd : rb.x0.truncate 32 = 0#32)
    (hlen : oldBs.length = rb.x2.toNat)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let chunk := rem.take rb.x2.toNat
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗
          regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
          ptsTo rb.x1 .full chunk ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗
          stdinStream (rem.drop rb.x2.toNat) ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 .full oldBs ∗ stdinStream rem ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 .full oldBs ∗ stdinStream rem ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 .full oldBs ∗ stdinStream rem) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode
    (Reaches.step_sys_read_stdin_ptsTo halign hnr hfd hlen hmax hzero) ?_
  dsimp only at hcont
  have hassoc_post :
      (ctx ∗
        (regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take rb.x2.toNat).length } ∗
          ptsTo rb.x1 .full (rem.take rb.x2.toNat) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take rb.x2.toNat).length)
            (rb.x2.toNat - (rem.take rb.x2.toNat).length) ∗
          stdinStream (rem.drop rb.x2.toNat)) ∗ R) =
        (ctx ∗
          regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take rb.x2.toNat).length } ∗
          ptsTo rb.x1 .full (rem.take rb.x2.toNat) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take rb.x2.toNat).length)
            (rb.x2.toNat - (rem.take rb.x2.toNat).length) ∗
          stdinStream (rem.drop rb.x2.toNat) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_write` (`fd = 1` stdout) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_write_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {dq : Dfrac} {bs outBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 1#32)
    (hlen : rb.x2.toNat = bs.length)
    (hmax : bs.length ≤ MAX_RW_COUNT := by omega)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn { rb with x0 := rb.x2 } ∗ ptsTo rb.x1 dq bs ∗
        stdoutStream (outBytes ++ bs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stdoutStream outBytes ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stdoutStream outBytes ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stdoutStream outBytes) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode
    (Reaches.step_sys_write_stdout halign hnr hfd hlen hmax hzero) ?_
  have hassoc_post :
      (ctx ∗ (regsOwn { rb with x0 := rb.x2 } ∗ ptsTo rb.x1 dq bs ∗
        stdoutStream (outBytes ++ bs)) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := rb.x2 } ∗ ptsTo rb.x1 dq bs ∗
          stdoutStream (outBytes ++ bs) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_write` (`fd = 2` stderr) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_write_stderr_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {dq : Dfrac} {bs errBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 2#32)
    (hlen : rb.x2.toNat = bs.length)
    (hmax : bs.length ≤ MAX_RW_COUNT := by omega)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn { rb with x0 := rb.x2 } ∗ ptsTo rb.x1 dq bs ∗
        stderrStream (errBytes ++ bs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stderrStream errBytes ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stderrStream errBytes ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stderrStream errBytes) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode
    (Reaches.step_sys_write_stderr halign hnr hfd hlen hmax hzero) ?_
  have hassoc_post :
      (ctx ∗ (regsOwn { rb with x0 := rb.x2 } ∗ ptsTo rb.x1 dq bs ∗
        stderrStream (errBytes ++ bs)) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := rb.x2 } ∗ ptsTo rb.x1 dq bs ∗
          stderrStream (errBytes ++ bs) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_read` (`fd = 0` stdin, clamped to `MAX_RW_COUNT`, into
    `ptsToUninit rb.x1 rb.x2.toNat`) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_read_clamped_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {rem : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_READ)
    (hfd : rb.x0.truncate 32 = 0#32)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let n := min rb.x2.toNat MAX_RW_COUNT
      let chunk := rem.take n
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
          ptsTo rb.x1 .full chunk ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗
          stdinStream (rem.drop n) ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x1 rb.x2.toNat ∗ stdinStream rem ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x1 rb.x2.toNat ∗ stdinStream rem ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x1 rb.x2.toNat ∗ stdinStream rem) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode
    (Reaches.step_sys_read_stdin_clamped halign hnr hfd hzero) ?_
  dsimp only at hcont
  have hassoc_post :
      (ctx ∗
        (regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length } ∗
          ptsTo rb.x1 .full (rem.take (min rb.x2.toNat MAX_RW_COUNT)) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length)
            (rb.x2.toNat - (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length) ∗
          stdinStream (rem.drop (min rb.x2.toNat MAX_RW_COUNT))) ∗ R) =
        (ctx ∗
          regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length } ∗
          ptsTo rb.x1 .full (rem.take (min rb.x2.toNat MAX_RW_COUNT)) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length)
            (rb.x2.toNat - (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length) ∗
          stdinStream (rem.drop (min rb.x2.toNat MAX_RW_COUNT)) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_read` (`fd = 0` stdin, clamped to `MAX_RW_COUNT`, overwriting
    `ptsTo rb.x1 .full oldBs`) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_read_clamped_ptsTo_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {oldBs rem : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_READ)
    (hfd : rb.x0.truncate 32 = 0#32)
    (hlen : oldBs.length = rb.x2.toNat)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let n := min rb.x2.toNat MAX_RW_COUNT
      let chunk := rem.take n
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
          ptsTo rb.x1 .full chunk ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗
          stdinStream (rem.drop n) ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 .full oldBs ∗ stdinStream rem ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 .full oldBs ∗ stdinStream rem ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 .full oldBs ∗ stdinStream rem) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode
    (Reaches.step_sys_read_stdin_clamped_ptsTo halign hnr hfd hlen hzero) ?_
  dsimp only at hcont
  have hassoc_post :
      (ctx ∗
        (regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length } ∗
          ptsTo rb.x1 .full (rem.take (min rb.x2.toNat MAX_RW_COUNT)) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length)
            (rb.x2.toNat - (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length) ∗
          stdinStream (rem.drop (min rb.x2.toNat MAX_RW_COUNT))) ∗ R) =
        (ctx ∗
          regsOwn { rb with x0 := BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length } ∗
          ptsTo rb.x1 .full (rem.take (min rb.x2.toNat MAX_RW_COUNT)) ∗
          ptsToUninit (rb.x1 + BitVec.ofNat 64 (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length)
            (rb.x2.toNat - (rem.take (min rb.x2.toNat MAX_RW_COUNT)).length) ∗
          stdinStream (rem.drop (min rb.x2.toNat MAX_RW_COUNT)) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_write` (`fd = 1` stdout, clamped to `MAX_RW_COUNT`) at a non-relocated
    `CodeAtom` offset. -/
theorem step_atom_svc_write_clamped_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {dq : Dfrac} {bs outBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 1#32)
    (hlen : rb.x2.toNat = bs.length)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let n := min bs.length MAX_RW_COUNT
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 n } ∗ ptsTo rb.x1 dq bs ∗
          stdoutStream (outBytes ++ bs.take n) ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stdoutStream outBytes ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stdoutStream outBytes ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stdoutStream outBytes) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode
    (Reaches.step_sys_write_stdout_clamped halign hnr hfd hlen hzero) ?_
  dsimp only at hcont
  have hassoc_post :
      (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 (min bs.length MAX_RW_COUNT) } ∗
        ptsTo rb.x1 dq bs ∗
        stdoutStream (outBytes ++ bs.take (min bs.length MAX_RW_COUNT))) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 (min bs.length MAX_RW_COUNT) } ∗
          ptsTo rb.x1 dq bs ∗
          stdoutStream (outBytes ++ bs.take (min bs.length MAX_RW_COUNT)) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_write` (`fd = 2` stderr, clamped to `MAX_RW_COUNT`) at a non-relocated
    `CodeAtom` offset. -/
theorem step_atom_svc_write_stderr_clamped_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {dq : Dfrac} {bs errBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 2#32)
    (hlen : rb.x2.toNat = bs.length)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let n := min bs.length MAX_RW_COUNT
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 n } ∗ ptsTo rb.x1 dq bs ∗
          stderrStream (errBytes ++ bs.take n) ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stderrStream errBytes ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hassoc_pre :
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stderrStream errBytes ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 dq bs ∗ stderrStream errBytes) ∗ R) := by ac_rfl
  rw [hassoc_pre]
  refine reaches_bind_code_in_ctx hcode
    (Reaches.step_sys_write_stderr_clamped halign hnr hfd hlen hzero) ?_
  dsimp only at hcont
  have hassoc_post :
      (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 (min bs.length MAX_RW_COUNT) } ∗
        ptsTo rb.x1 dq bs ∗
        stderrStream (errBytes ++ bs.take (min bs.length MAX_RW_COUNT))) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 (min bs.length MAX_RW_COUNT) } ∗
          ptsTo rb.x1 dq bs ∗
          stderrStream (errBytes ++ bs.take (min bs.length MAX_RW_COUNT)) ∗ R) := by ac_rfl
  rw [hassoc_post]
  exact hcont

/-- Step `SVC #0` `SYS_exit` (`x8 = SYS_EXIT`) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_exit_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {outBytes errBytes : List (BitVec 8)}
    {dq : Dfrac} {entries : FsPath → Option FsEntry}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_EXIT)
    (hexit : ∀ fs : FsState, fs.entries = entries →
      onExit { exitCode := rb.x0, signal := none, stdout := outBytes, stderr := errBytes, fs := fs }) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R)
      post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hpre :
      (ctx ∗ regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R) ⊢
        (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 svc0InstrWord) ∗
          regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries) := by
    refine sepConj_mono hcode ?_
    have hassoc :
        (regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R) =
          ((regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries) ∗ R) := by
      ac_rfl
    rw [hassoc]
    exact sepConj_elim_left _ R
  exact Reaches.mono_pre hpre (Reaches.step_sys_exit post halign (.inl hnr) hexit)

/-- Step `SVC #0` `SYS_exit_group` (`x8 = SYS_EXIT_GROUP`) at a non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_exit_group_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {outBytes errBytes : List (BitVec 8)}
    {dq : Dfrac} {entries : FsPath → Option FsEntry}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_EXIT_GROUP)
    (hexit : ∀ fs : FsState, fs.entries = entries →
      onExit { exitCode := rb.x0, signal := none, stdout := outBytes, stderr := errBytes, fs := fs }) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R)
      post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  have hpre :
      (ctx ∗ regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R) ⊢
        (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 svc0InstrWord) ∗
          regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries) := by
    refine sepConj_mono hcode ?_
    have hassoc :
        (regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R) =
          ((regsOwn rb ∗ stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries) ∗ R) := by
      ac_rfl
    rw [hassoc]
    exact sepConj_elim_left _ R
  exact Reaches.mono_pre hpre (Reaches.step_sys_exit post halign (.inr hnr) hexit)

/-- Step `SVC #0` `SYS_set_tid_address` (`x8 = SYS_SET_TID_ADDRESS`, setting `x0 := SIM_TID`) at a
    non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_set_tid_address_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_SET_TID_ADDRESS)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn { rb with x0 := SIM_TID } ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  exact reaches_bind_code_in_ctx hcode (Reaches.step_sys_tid halign (.inl hnr)) hcont

/-! ## 5. Relocated `.jump26`, Tail-Call Consequence, & `:lo12:` Memory Steppers -/

private theorem with_atom_singleReloc {onExit : ProcessOutcome → Prop}
    {ctx Q : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off : Nat} {r : ObjLink.RelocSite} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hnot_pair : isStandaloneRelocOffset atom off = true)
    (halign_atom : Nat.max atom.align 4 % 4 = 0)
    (hk : ∀ wElf : BitVec 32,
      ObjLink.SingleRelocProp atom.id pl (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
        (Arm64.word32OfBytesLE atom.bytes off) wElf r →
      (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        ((codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ∗ Q)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ Q) post := by
  let pc := pl.atomAddr atom.id + BitVec.ofNat 64 off
  let w0 := Arm64.word32OfBytesLE atom.bytes off
  have hsingle := Entails.trans hctx (codeAtomLoaded_word_singleReloc hrel hnot_pair halign_atom)
  have hdup : (ctx ∗ Q) ⊢
      (((∃ₛ wElf, ⌜ObjLink.SingleRelocProp atom.id pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
          codeAt pc (Arm64.leBytes32 wElf)) ∗ ctx) ∗ Q) := by
    refine Entails.trans (sepConj_mono_left Q (Entails.of_eq (pers_dup ctx))) ?_
    exact sepConj_mono_left Q (sepConj_mono_left ctx hsingle)
  refine Reaches.mono_pre hdup ?_
  rw [sepExists_sepConj_left, sepExists_sepConj_left]
  refine Reaches.exists_left fun wElf => ?_
  have hpure :
      (((⌜ObjLink.SingleRelocProp atom.id pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
          codeAt pc (Arm64.leBytes32 wElf)) ∗ ctx) ∗ Q) ⊢
        ⌜ObjLink.SingleRelocProp atom.id pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ :=
    Entails.trans (sepConj_elim_left _ Q)
      (Entails.trans (sepConj_elim_left _ ctx) (sepConj_elim_left _ _))
  refine Reaches.assert_pure hpure fun ⟨hprop, halign⟩ => ?_
  have hdrop_pure :
      (((⌜ObjLink.SingleRelocProp atom.id pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
          codeAt pc (Arm64.leBytes32 wElf)) ∗ ctx) ∗ Q) ⊢
        ((codeAt pc (Arm64.leBytes32 wElf) ∗ ctx) ∗ Q) :=
    sepConj_mono_left Q (sepConj_mono_left ctx (sepConj_elim_right _ _))
  exact Reaches.mono_pre hdrop_pure (hk wElf hprop halign)

/-- General unconditional relocated `.jump26` (`B target`) stepper for arbitrary `post`
    (e.g. non-returning `_start → _start_c → __libc_start_main` startup jumps or intra-unit jumps). -/
theorem step_atom_jump26 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off : Nat} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (Arm64.word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit (pl.callTarget atom.id off r.target) (ctx ∗ regsOwn rb ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atom.id pl
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
      (Arm64.word32OfBytesLE atom.bytes off) wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, hkind, hndef, Bool.false_eq_true, ↓reduceIte,
    hadd, resolveTarget_zero, Bool.and_eq_true, ObjLink.branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  change Arm64.Obj.BranchInRange _ (pl.callTarget atom.id off r.target) at hrange
  change wElf = Arm64.Obj.branchWord _ _ (pl.callTarget atom.id off r.target) at hwElf
  rcases decode_branchWord_b_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  rw [← hwElf] at hdec
  have hcode :
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ⊢
        codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) :=
    sepConj_elim_left _ ctx
  refine Reaches.step_pure_in_ctx hcode halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a `TLSDESC -> LE` `NOP`-relaxed single-word relocation (`.tlsdescAddLo12` or `.tlsdescCall`),
    advancing `pc` to `pc + 4#64` with `rb` unchanged. -/
theorem step_atom_tlsdesc_nop {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off : Nat} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : (r.kind == .tlsdescAddLo12 || r.kind == .tlsdescCall) = true := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn rb ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  simp only [Bool.or_eq_true, beq_iff_eq] at hkind
  rcases hkind with hkind | hkind
  · have hstand : isStandaloneRelocOffset atom off = true :=
      isStandaloneRelocOffset_of_kind hrel
        (by rw [hkind]; decide) (by rw [hkind]; decide)
        (by rw [hkind]; decide) (by rw [hkind]; decide)
        (by rw [hkind]; decide) (by rw [hkind]; decide)
    refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
    have hsr : ObjLink.singleRelocRealizesWord atom.id pl
        (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
        (Arm64.word32OfBytesLE atom.bytes off) wElf r = true :=
      (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
    simp only [ObjLink.singleRelocRealizesWord, ObjLink.patchRelocWord, hkind, beq_iff_eq] at hsr
    rcases decode_nopWord_eval (pl.atomAddr atom.id + BitVec.ofNat 64 off) rb with ⟨inst, hdec, heval⟩
    rw [← hsr] at hdec
    have hcode :
        (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ⊢
          codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) :=
      sepConj_elim_left _ ctx
    refine Reaches.step_pure_in_ctx hcode halign hdec heval ?_
    exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont
  · have hstand : isStandaloneRelocOffset atom off = true :=
      isStandaloneRelocOffset_of_kind hrel
        (by rw [hkind]; decide) (by rw [hkind]; decide)
        (by rw [hkind]; decide) (by rw [hkind]; decide)
        (by rw [hkind]; decide) (by rw [hkind]; decide)
    refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
    have hsr : ObjLink.singleRelocRealizesWord atom.id pl
        (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
        (Arm64.word32OfBytesLE atom.bytes off) wElf r = true :=
      (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
    simp only [ObjLink.singleRelocRealizesWord, ObjLink.patchRelocWord, hkind, beq_iff_eq] at hsr
    rcases decode_nopWord_eval (pl.atomAddr atom.id + BitVec.ofNat 64 off) rb with ⟨inst, hdec, heval⟩
    rw [← hsr] at hdec
    have hcode :
        (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ⊢
          codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) :=
      sepConj_elim_left _ ctx
    refine Reaches.step_pure_in_ctx hcode halign hdec heval ?_
    exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a `TLSDESC -> LE` `R_AARCH64_TLSDESC_ADR_PAGE21` single-word relocation
    (`MOVZ X0, #:tprel_g1:target, LSL #16`), setting `x0 := target &&& 0xffff0000#64`. -/
theorem step_atom_tlsdescAdrPage21 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off : Nat} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .tlsdescAdrPage21 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn { rb with x0 := pl.resolveTarget r.target r.addend &&& 0xffff0000#64 } ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atom.id pl
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
      (Arm64.word32OfBytesLE atom.bytes off) wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, ObjLink.patchRelocWord, hkind, beq_iff_eq] at hsr
  rcases decode_tlsdescAdrPage21Word_eval (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hsr] at hdec
  have hcode :
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ⊢
        codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) :=
    sepConj_elim_left _ ctx
  refine Reaches.step_pure_in_ctx hcode halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a `TLSDESC -> LE` `R_AARCH64_TLSDESC_LD64_LO12` single-word relocation
    (`MOVK X0, #:tprel_g0_nc:target, LSL #0`), updating
    `x0 := (rb.x0 &&& 0xffffffffffff0000#64) ||| (target &&& 0xffff#64)`. -/
theorem step_atom_tlsdescLd64Lo12 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off : Nat} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .tlsdescLd64Lo12 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn
        { rb with x0 := (rb.x0 &&& 0xffffffffffff0000#64) |||
            (pl.resolveTarget r.target r.addend &&& 0xffff#64) } ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atom.id pl
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
      (Arm64.word32OfBytesLE atom.bytes off) wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, ObjLink.patchRelocWord, hkind, beq_iff_eq] at hsr
  rcases decode_tlsdescLd64Lo12Word_eval (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hsr] at hdec
  have hcode :
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ⊢
        codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) :=
    sepConj_elim_left _ ctx
  refine Reaches.step_pure_in_ctx hcode halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

private theorem and_xffff0000_eq_of_lt (t : BitVec 64) (ht : t.toNat < 2 ^ 32) :
    t &&& 0xffff0000#64 = t &&& 0xffffffffffff0000#64 := by
  have hm : (0xffffffff#64 &&& 0xffff0000#64 : BitVec 64) =
      0xffffffff#64 &&& 0xffffffffffff0000#64 := rfl
  calc t &&& 0xffff0000#64
      = (t &&& 0xffffffff#64) &&& 0xffff0000#64 := by rw [Carbon.and_u32Max_of_lt t ht]
    _ = t &&& (0xffffffff#64 &&& 0xffff0000#64) := BitVec.and_assoc _ _ _
    _ = t &&& (0xffffffff#64 &&& 0xffffffffffff0000#64) := by rw [hm]
    _ = (t &&& 0xffffffff#64) &&& 0xffffffffffff0000#64 := (BitVec.and_assoc _ _ _).symm
    _ = t &&& 0xffffffffffff0000#64 := by rw [Carbon.and_u32Max_of_lt t ht]

/-- Combining a split `TLSIE -> LE` `MOVZ Xd, #:tprel_g1:t, LSL #16` (`t &&& 0xffffffffffff0000#64`)
    followed by `MOVK Xd, #:tprel_g0_nc:t` yields `t`. -/
@[simp]
theorem tlsie_le_combine (t : BitVec 64) :
    ((t &&& 0xffffffffffff0000#64) &&& 0xffffffffffff0000#64) ||| (t &&& 0xffff#64) = t := by
  have hm1 : (0xffffffffffff0000#64 &&& 0xffffffffffff0000#64 : BitVec 64) =
      0xffffffffffff0000#64 := rfl
  have hm2 : (0xffffffffffff0000#64 ||| 0xffff#64 : BitVec 64) = BitVec.allOnes 64 := rfl
  rw [BitVec.and_assoc, hm1, ← BitVec.and_or_distrib_left, hm2, BitVec.and_allOnes]

@[simp]
theorem tlsie_le_combine_andOp (t : BitVec 64) :
    OrOp.or (AndOp.and (AndOp.and t 0xffffffffffff0000#64) 0xffffffffffff0000#64)
      (AndOp.and t 0xffff#64) = t :=
  tlsie_le_combine t

@[simp]
theorem tlsie_le_combine_bvAnd (t : BitVec 64) :
    BitVec.or (BitVec.and (BitVec.and t 0xffffffffffff0000#64) 0xffffffffffff0000#64)
      (BitVec.and t 0xffff#64) = t :=
  tlsie_le_combine t

/-- Step a standalone `TLSIE -> LE` `R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21` relocation
    (`pl.gotSlot r.target = 0#64`, `MOVZ Xd, #:tprel_g1:target, LSL #16`), setting
    `Xd := target &&& 0xffffffffffff0000#64`. -/
theorem step_atom_tlsieAdrGottprelPage21 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off : Nat} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hgot0 : pl.gotSlot r.target = 0#64)
    (hkind : r.kind = .tlsieAdrGottprelPage21 := by decide)
    (hstand : isStandaloneRelocOffset atom off = true := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((Arm64.word32OfBytesLE atom.bytes off).extractLsb' 0 5))
          (pl.resolveTarget r.target r.addend &&& 0xffffffffffff0000#64)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atom.id pl
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
      (Arm64.word32OfBytesLE atom.bytes off) wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, hkind, hgot0, bne_self_eq_false,
    Bool.false_and, Bool.false_or, Bool.and_eq_true, ObjLink.tlsIeInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨htls, hwElf⟩
  rcases decode_tlsieMovzWord_eval (Arm64.word32OfBytesLE atom.bytes off)
      (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hwElf] at hdec
  rw [and_xffff0000_eq_of_lt _ htls] at heval
  refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a standalone `TLSIE -> LE` `R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC` relocation
    (`pl.gotSlot r.target = 0#64`, `MOVK Xd, #:tprel_g0_nc:target, LSL #0`). -/
theorem step_atom_tlsieLd64GottprelLo12Nc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off : Nat} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hgot0 : pl.gotSlot r.target = 0#64)
    (hkind : r.kind = .tlsieLd64GottprelLo12Nc := by decide)
    (hstand : isStandaloneRelocOffset atom off = true := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((Arm64.word32OfBytesLE atom.bytes off).extractLsb' 0 5))
          ((rb.readReg64 (Reg.fromZRBits ((Arm64.word32OfBytesLE atom.bytes off).extractLsb' 0 5)) &&&
              0xffffffffffff0000#64) |||
            (pl.resolveTarget r.target r.addend &&& 0xffff#64))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atom.id pl
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
      (Arm64.word32OfBytesLE atom.bytes off) wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, hkind, hgot0, bne_self_eq_false,
    Bool.false_and, Bool.false_or, Bool.and_eq_true, ObjLink.tlsIeInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨_, hwElf⟩
  rcases decode_tlsieMovkWord_eval (Arm64.word32OfBytesLE atom.bytes off)
      (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hwElf] at hdec
  refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Frame- and consequence-aware tail-call `.jump26` rule allowing `rb` to differ from entry `rb0`
    on caller-saved registers while preserving `CalleeSavedPreserved rb0 rb`, `rb.x30 = rb0.x30`,
    and framing caller resources `R`. -/
theorem step_atom_tail_jump26_conseq_for {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat} {r : ObjLink.RelocSite}
    {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (Arm64.word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreservedFor flavor rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec flavor)
    (hpost : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') := by
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by ac_rfl
  rw [hpre_eq]
  have htail :=
    Reaches.frame R (step_atom_tail_jump26 hctx hrel hkind hadd hndef hw0 halign_atom hsp hcap hok)
  refine Reaches.mono_post ?_ htail
  intro pc'
  rw [hx30_eq, sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hassoc :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)) := by
    ac_rfl
  rw [hassoc]
  exact pure_sepConj_elim_left fun hcs' =>
    pure_sepConj_intro_left (CalleeSavedPreservedFor.trans hcs0 hcs')
      (sepConj_mono_right _ (hpost rb' hcs'))

/-- Standard SysV specialization of `step_atom_tail_jump26_conseq_for` so manual `{ x20_eq := ... }`
    structure-literal `CalleeSavedPreserved` arguments elaborate directly. -/
theorem step_atom_tail_jump26_conseq {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat} {r : ObjLink.RelocSite}
    {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (Arm64.word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreserved rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec)
    (hpost : ∀ rb', CalleeSavedPreserved rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreserved rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') :=
  step_atom_tail_jump26_conseq_for (flavor := .sysv) hctx hrel hkind hadd hndef hw0 halign_atom
    hx30_eq hcs0 hsp hcap hok hpost

/-- Frame- and consequence-aware tail-call `.jump26` rule (arbitrary `r.addend`, flavor-parametric). -/
theorem step_atom_tail_jump26_addend_conseq_for {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat} {r : ObjLink.RelocSite}
    {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (Arm64.word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreservedFor flavor rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec flavor)
    (hpost : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') := by
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by ac_rfl
  rw [hpre_eq]
  have htail :=
    Reaches.frame R (ObjLink.tail_atom_jump26_addend hctx hrel hkind hndef hw0 halign_atom hsp hcap hok)
  refine Reaches.mono_post ?_ htail
  intro pc'
  rw [hx30_eq, sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hassoc :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)) := by
    ac_rfl
  rw [hassoc]
  exact pure_sepConj_elim_left fun hcs' =>
    pure_sepConj_intro_left (CalleeSavedPreservedFor.trans hcs0 hcs')
      (sepConj_mono_right _ (hpost rb' hcs'))

/-- Standard SysV specialization of `step_atom_tail_jump26_addend_conseq_for`. -/
theorem step_atom_tail_jump26_addend_conseq {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat} {r : ObjLink.RelocSite}
    {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (Arm64.word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreserved rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec)
    (hpost : ∀ rb', CalleeSavedPreserved rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreserved rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') :=
  step_atom_tail_jump26_addend_conseq_for (flavor := .sysv) hctx hrel hkind hndef hw0 halign_atom
    hx30_eq hcs0 hsp hcap hok hpost

/-- Frame- and consequence-aware indirect tail-call `BR Xn` rule allowing `rb` to differ from
    entry `rb0` on caller-saved registers while preserving `CalleeSavedPreserved rb0 rb`,
    `rb.x30 = rb0.x30`, and framing caller resources `R`. -/
theorem step_atom_tail_br_conseq {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat} {rn : Reg}
    {entry : BitVec 64} {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hdec : Arm64.decode (Arm64.word32OfBytesLE atom.bytes off) = some (.br rn) := by atom_decide)
    (htarget : rb.readReg64 rn = entry)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreservedFor flavor rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hpost : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') := by
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by ac_rfl
  rw [hpre_eq]
  have htail :=
    Reaches.frame R (ObjLink.step_atom_tail_br hctx hoff_align hoff_bound hnone halign_atom
      hdec htarget hsp hcap hok)
  refine Reaches.mono_post ?_ htail
  intro pc'
  rw [hx30_eq, sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hassoc :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)) := by
    ac_rfl
  rw [hassoc]
  exact pure_sepConj_elim_left fun hcs' =>
    pure_sepConj_intro_left (CalleeSavedPreservedFor.trans hcs0 hcs')
      (sepConj_mono_right _ (hpost rb' hcs'))

/-- Scale (`0..4`) of an unsigned-offset `:lo12:` memory load/store relocation kind. -/
def lo12RelocScale? : Arm64.Obj.RelocKind → Option Nat
  | .ldst8Lo12   => some 0
  | .ldst16Lo12  => some 1
  | .ldst32Lo12  => some 2
  | .ldst64Lo12  => some 3
  | .ldst128Lo12 => some 4
  | _            => none

/-- Computable symbolic instruction decoder for any GPR or SIMD `:lo12:` load/store template word
    `w0` at scale `scale` (`0..4`) targeting `target` (never branching on `target`, so it reduces
    by `rfl` on concrete `(scale, w0)` even when `target` is completely symbolic). -/
def decodeLo12MemWord? (scale : Nat) (w0 : BitVec 32) (target : BitVec 64) :
    Option Arm64.Instr :=
  let hdr := w0 &&& 0xffc00000#32
  let addr := Arm64.AddrMode.Offset
    (Arm64.Reg.fromSPBits (w0.extractLsb' 5 5)) (target &&& 0xfff#64)
  if hdr &&& 0x3f000000#32 == 0x39000000#32 then
    if (hdr.extractLsb' 30 2).toNat == scale && !(hdr == 0xf9800000#32) then
      Arm64.mkLoadStoreInst scale (hdr.extractLsb' 22 2).toNat
        (Arm64.Reg.fromZRBits (w0.extractLsb' 0 5)) addr
    else none
  else if hdr &&& 0x3f000000#32 == 0x3d000000#32 then
    match Arm64.decodeSimdLoadStoreType
        (hdr.extractLsb' 30 2).toNat (hdr.extractLsb' 22 2).toNat with
    | some (isLoad, sz, sc) =>
      if sc == scale then
        if isLoad then some (.ldrSimd sz (w0.extractLsb' 0 5) addr)
        else some (.strSimd sz (w0.extractLsb' 0 5) addr)
      else none
    | none => none
  else none

theorem decode_lo12MemWord_of_decodeLo12MemWord? {scale : Nat} {w0 : BitVec 32} {target : BitVec 64}
    {inst : Arm64.Instr}
    (hdec : decodeLo12MemWord? scale w0 target = some inst)
    (hal : scale = 0 ∨ Arm64.Obj.Lo12Aligned scale target) :
    Arm64.decode (Arm64.Obj.lo12Word scale w0 target) = some inst := by
  unfold decodeLo12MemWord? at hdec
  dsimp only at hdec
  by_cases h39 : ((w0 &&& 0xffc00000#32) &&& 0x3f000000#32 == 0x39000000#32) = true
  · simp only [h39, ↓reduceIte] at hdec
    by_cases hcond :
        (((w0 &&& 0xffc00000#32).extractLsb' 30 2).toNat == scale &&
          !((w0 &&& 0xffc00000#32) == 0xf9800000#32)) = true
    · simp only [hcond, ↓reduceIte] at hdec
      simp only [Bool.and_eq_true, beq_iff_eq, Bool.not_eq_true'] at hcond
      rw [decode_ldstLo12Word (hdr := w0 &&& 0xffc00000#32) rfl hal hcond.1 rfl
            (beq_iff_eq.mp h39) hcond.2]
      exact hdec
    · simp only [hcond, Bool.false_eq_true, ↓reduceIte] at hdec
      cases hdec
  · simp only [h39, Bool.false_eq_true, ↓reduceIte] at hdec
    by_cases h3d : ((w0 &&& 0xffc00000#32) &&& 0x3f000000#32 == 0x3d000000#32) = true
    · simp only [h3d, ↓reduceIte] at hdec
      cases hty : Arm64.decodeSimdLoadStoreType
          ((w0 &&& 0xffc00000#32).extractLsb' 30 2).toNat
          ((w0 &&& 0xffc00000#32).extractLsb' 22 2).toNat with
      | none =>
        rw [hty] at hdec
        cases hdec
      | some triple =>
        rcases triple with ⟨isLoad, sz, sc⟩
        rw [hty] at hdec
        dsimp only at hdec
        by_cases hsc : (sc == scale) = true
        · simp only [hsc, ↓reduceIte] at hdec
          have hsc_eq : sc = scale := beq_iff_eq.mp hsc
          subst hsc_eq
          rw [decode_simdLdstLo12Word (hdr := w0 &&& 0xffc00000#32) rfl hal
                (beq_iff_eq.mp h3d) hty]
          exact hdec
        · simp only [hsc, Bool.false_eq_true, ↓reduceIte] at hdec
          cases hdec
    · simp only [h3d, Bool.false_eq_true, ↓reduceIte] at hdec
      cases hdec

private theorem singleRelocProp_lo12 {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {pc : BitVec 64} {off scale : Nat} {w0 wElf : BitVec 32} {r : ObjLink.RelocSite}
    (hscale : lo12RelocScale? r.kind = some scale)
    (hprop : ObjLink.SingleRelocProp atomId pl pc off w0 wElf r) :
    (scale = 0 ∨ Arm64.Obj.Lo12Aligned scale (pl.resolveTarget r.target r.addend)) ∧
      wElf = Arm64.Obj.lo12Word scale w0 (pl.resolveTarget r.target r.addend) := by
  have hsr : ObjLink.singleRelocRealizesWord atomId pl pc off w0 wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  cases hk : r.kind <;> rw [hk] at hscale <;> simp [lo12RelocScale?] at hscale
  all_goals
    subst hscale
    simp only [ObjLink.singleRelocRealizesWord, hk, Bool.and_eq_true,
      ObjLink.lo12AlignedBV_iff, beq_iff_eq] at hsr
  · exact ⟨.inl rfl, hsr⟩
  · exact ⟨.inr hsr.1, hsr.2⟩
  · exact ⟨.inr hsr.1, hsr.2⟩
  · exact ⟨.inr hsr.1, hsr.2⟩
  · exact ⟨.inr hsr.1, hsr.2⟩

private theorem with_atom_ldstLo12 {onExit : ProcessOutcome → Prop}
    {ctx Q : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite} {inst : Arm64.Instr}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale)
    (halign_atom : Nat.max atom.align 4 % 4 = 0)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst)
    (hk : ∀ wElf : BitVec 32,
      ((codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ⊢
        codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf)) →
      (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 →
      Arm64.decode wElf = some inst →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        ((codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ∗ Q)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ Q) post := by
  have hstand : isStandaloneRelocOffset atom off = true := by
    refine isStandaloneRelocOffset_of_kind hrel ?_ ?_ ?_ ?_ ?_ ?_ <;>
      (intro hc; rw [hc] at hscale; cases hscale)
  refine with_atom_singleReloc hctx hrel hstand halign_atom fun wElf hprop halign => ?_
  rcases singleRelocProp_lo12 hscale hprop with ⟨hal, hwElf⟩
  have hdecElf : Arm64.decode wElf = some inst := by
    rw [hwElf]
    exact decode_lo12MemWord_of_decodeLo12MemWord? hdec hal
  exact hk wElf (sepConj_elim_left _ ctx) halign hdecElf

/-- Exact-match memory load at a `:lo12:` relocated `CodeAtom` offset
    (`.ldst8Lo12` .. `.ldst128Lo12`). -/
theorem step_atom_ldstLo12_memRead {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb bs =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemRead_in_ctx hcode halign hdecElf hsp had hlen hfin
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Subslice-at-offset memory load at a `:lo12:` relocated `CodeAtom` offset. -/
theorem step_atom_ldstLo12_memRead_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {dq : Dfrac} {fullBs : List (BitVec 8)} {offSlice width : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + width ≤ fullBs.length)
    (hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb
      (Carbon.Pure.readSlice fullBs offSlice width) = some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base dq fullBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base dq fullBs ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemRead_slice_in_ctx hcode halign hdecElf hsp had haddr hbnd hfin
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Exact-match memory store overwriting `ptsTo addr .full oldBs` at a `:lo12:` relocated offset. -/
theorem step_atom_ldstLo12_memWrite_ptsTo {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hlen : oldBs.length = newBs.length)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_ptsTo_in_ctx hcode halign hdecElf hsp heval hlen
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Exact-match memory store initializing `ptsToUninit addr newBs.length` at a `:lo12:` offset. -/
theorem step_atom_ldstLo12_memWrite_uninit {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_in_ctx hcode halign hdecElf hsp heval
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Subslice-at-offset memory store updating `ptsTo base .full fullBs` at a `:lo12:` offset. -/
theorem step_atom_ldstLo12_memWrite_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {fullBs newBs : List (BitVec 8)} {offSlice : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ fullBs.length)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_slice_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Interior subslice store into `ptsToUninit base totalLen` at a `:lo12:` offset. -/
theorem step_atom_ldstLo12_memWrite_uninit_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsToUninit base offSlice ∗
        ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offSlice + newBs.length))
          (totalLen - (offSlice + newBs.length)) ∗
        R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_slice_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Prefix (`offSlice = 0`) store into `ptsToUninit base totalLen` at a `:lo12:` offset. -/
theorem step_atom_ldstLo12_memWrite_uninit_prefix {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hbnd : newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsTo base .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 newBs.length) (totalLen - newBs.length) ∗
        R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_prefix_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Suffix (`offSlice + newBs.length = totalLen`) store into `ptsToUninit base totalLen` at a `:lo12:` offset. -/
theorem step_atom_ldstLo12_memWrite_uninit_suffix {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length = totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsToUninit base offSlice ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_suffix_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Exact full-buffer (`addr = base`, `newBs.length = totalLen`) store into `ptsToUninit base totalLen`
    at a `:lo12:` offset. -/
theorem step_atom_ldstLo12_memWrite_uninit_exact {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : ObjLink.relocSiteAt atom.relocs off = some r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : decodeLo12MemWord? scale (Arm64.word32OfBytesLE atom.bytes off)
      (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hlen : newBs.length = totalLen)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_atom_ldstLo12 hctx hrel hscale halign_atom hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_exact_in_ctx hcode halign hdecElf hsp heval haddr hlen
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

-- Extra Part 1 Bool/BitVec branch condition canonicalization @[simp] lemmas
@[simp]
theorem beq_bne_true {α : Type} [BEq α] (a b : α) :
    ((a == b) != true) = (a != b) := by
  simp only [bne]
  cases (a == b) <;> rfl

@[simp]
theorem zeroExtend64_beq_zero (v : BitVec 32) :
    (v.zeroExtend 64 == 0#64) = (v == 0#32) := by
  apply Bool.eq_iff_iff.mpr
  simp only [beq_iff_eq]
  constructor
  · intro h
    have htr := congrArg (fun x : BitVec 64 => x.truncate 32) h
    simpa [truncate32_zeroExtend64] using htr
  · intro h
    subst h
    rfl

@[simp]
theorem zeroExtend64_bne_zero (v : BitVec 32) :
    (v.zeroExtend 64 != 0#64) = (v != 0#32) := by
  simp [bne, zeroExtend64_beq_zero]

theorem slice_bound_of_length_eq {bs : List (BitVec 8)} {L bound : Nat}
    (hL : bs.length = L) (hle : bound ≤ L := by decide) :
    bound ≤ bs.length :=
  hL ▸ hle

theorem Reaches.with_ctx_ptsTo_discarded {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx] {rb : MachineRegs}
    {base : BitVec 64} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hpts : ctx ⊢ ptsTo base .discarded bs)
    (h : Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base .discarded bs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post := by
  refine Reaches.mono_pre ?_ h
  rw [pers_dup_left ctx]
  refine Entails.trans (sepConj_mono Entails.rfl (sepConj_mono hpts Entails.rfl)) ?_
  exact Entails.of_eq (by ac_rfl)

theorem Reaches.with_ro_ptsTo_discarded {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx ro R : SepProp} [SepPersistent ro] {rb : MachineRegs}
    {base : BitVec 64} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hpts : ro ⊢ ptsTo base .discarded bs)
    (h : Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base .discarded bs ∗ ro ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ro ∗ R) post := by
  refine Reaches.mono_pre ?_ h
  have hro : (ro ∗ R) ⊢ (ptsTo base .discarded bs ∗ ro ∗ R) :=
    Entails.trans (Entails.of_eq (pers_dup_left ro R)) (sepConj_mono hpts Entails.rfl)
  exact sepConj_mono Entails.rfl (sepConj_mono Entails.rfl hro)

theorem Reaches.drop_discarded_after_regs {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb' : MachineRegs} {base : BitVec 64} {bs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (h : Reaches onExit pc (ctx ∗ regsOwn rb' ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb' ∗ ptsTo base .discarded bs ∗ R) post := by
  refine Reaches.mono_pre ?_ h
  refine sepConj_mono Entails.rfl (sepConj_mono Entails.rfl ?_)
  exact Entails.trans (sepConj_mono (affine_elim _) Entails.rfl) (Entails.of_eq (emp_sepConj R))

theorem Reaches.congr_ptsTo_after_regs {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb' : MachineRegs} {base : BitVec 64} {dq : Dfrac}
    {bs1 bs2 : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hbs : bs1 = bs2)
    (h : Reaches onExit pc (ctx ∗ regsOwn rb' ∗ ptsTo base dq bs2 ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb' ∗ ptsTo base dq bs1 ∗ R) post := by
  cases hbs; exact h

theorem Reaches.congr_atom_after_regs {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb' : MachineRegs} {A1 A2 : SepProp}
    {post : BitVec 64 → SepProp}
    (ha : A1 = A2)
    (h : Reaches onExit pc (ctx ∗ regsOwn rb' ∗ A2 ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb' ∗ A1 ∗ R) post := by
  cases ha; exact h

theorem Reaches.join_ptsTo_pair_after_regs {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb : MachineRegs}
    {A1 A2 : SepProp} {addr1 addr2 : BitVec 64} {dq : Dfrac}
    {bs1 bs2 : List (BitVec 8)} {len1 len2 : Nat}
    {post : BitVec 64 → SepProp}
    (ha1 : A1 = ptsTo addr1 dq bs1)
    (ha2 : A2 = ptsTo addr2 dq bs2)
    (hL1 : bs1.length = len1)
    (hL2 : bs2.length = len2)
    (hadj : addr2 = addr1 + BitVec.ofNat 64 len1)
    (hbnd : decide (len1 + len2 ≤ 2 ^ 64) = true)
    (h : Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo addr1 dq (bs1 ++ bs2) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ A1 ∗ A2 ∗ R) post := by
  subst ha1 ha2 hL1 hL2 hadj
  have happ : (ptsTo addr1 dq bs1 ∗ ptsTo (addr1 + BitVec.ofNat 64 bs1.length) dq bs2) =
      ptsTo addr1 dq (bs1 ++ bs2) := (ptsTo_append (of_decide_eq_true hbnd)).symm
  have hpre : (ctx ∗ regsOwn rb ∗ ptsTo addr1 dq bs1 ∗
      ptsTo (addr1 + BitVec.ofNat 64 bs1.length) dq bs2 ∗ R) =
      (ctx ∗ regsOwn rb ∗ ptsTo addr1 dq (bs1 ++ bs2) ∗ R) := by
    rw [← sepConj_assoc (ptsTo addr1 dq bs1), happ]
  rw [hpre]
  exact h

theorem Reaches.split_ptsTo_pair_after_regs {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb' : MachineRegs}
    {A1 A2 : SepProp} {addr1 addr2 : BitVec 64} {dq : Dfrac}
    {bs1 bs2 : List (BitVec 8)} {len1 len2 : Nat}
    {post : BitVec 64 → SepProp}
    (ha1 : A1 = ptsTo addr1 dq bs1)
    (ha2 : A2 = ptsTo addr2 dq bs2)
    (hL1 : bs1.length = len1)
    (hL2 : bs2.length = len2)
    (hadj : addr2 = addr1 + BitVec.ofNat 64 len1)
    (hbnd : decide (len1 + len2 ≤ 2 ^ 64) = true)
    (h : Reaches onExit pc (ctx ∗ regsOwn rb' ∗ A1 ∗ A2 ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb' ∗ ptsTo addr1 dq (bs1 ++ bs2) ∗ R) post := by
  subst ha1 ha2 hL1 hL2 hadj
  have happ : ptsTo addr1 dq (bs1 ++ bs2) =
      (ptsTo addr1 dq bs1 ∗ ptsTo (addr1 + BitVec.ofNat 64 bs1.length) dq bs2) :=
    ptsTo_append (of_decide_eq_true hbnd)
  have hpre : (ctx ∗ regsOwn rb' ∗ ptsTo addr1 dq (bs1 ++ bs2) ∗ R) =
      (ctx ∗ regsOwn rb' ∗ ptsTo addr1 dq bs1 ∗
        ptsTo (addr1 + BitVec.ofNat 64 bs1.length) dq bs2 ∗ R) := by
    rw [happ, sepConj_assoc (ptsTo addr1 dq bs1)]
  rw [hpre]
  exact h

theorem Reaches.with_ptsTo_length_le {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : SepProp} {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hp : P ⊢ ptsTo base dq bs)
    (hk : bs.length ≤ 2 ^ 64 → Reaches onExit pc P post) :
    Reaches onExit pc P post :=
  Reaches.assert_pure (Entails.trans hp (ptsTo_length_le base dq bs)) hk

theorem Reaches.with_ptsToUninit_length_le {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : SepProp} {base : BitVec 64} {cap : Nat}
    {post : BitVec 64 → SepProp}
    (hp : P ⊢ ptsToUninit base cap)
    (hk : cap ≤ 2 ^ 64 → Reaches onExit pc P post) :
    Reaches onExit pc P post :=
  Reaches.assert_pure (Entails.trans hp (ptsToUninit_length_le base cap)) hk

theorem Reaches.with_pure_from_pre {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : SepProp} {φ : Prop} {post : BitVec 64 → SepProp}
    (hφ : P ⊢ ⌜φ⌝)
    (hk : φ → Reaches onExit pc P post) :
    Reaches onExit pc P post :=
  Reaches.assert_pure hφ hk

theorem extract_ptsTo_len64_of_pull {P A Frame : SepProp} {base : BitVec 64} {dq : Dfrac}
    {bs : List (BitVec 8)} (hP : P ⊢ (A ∗ Frame)) (heq : A = ptsTo base dq bs) :
    P ⊢ ⌜bs.length ≤ 2 ^ 64⌝ := by
  subst heq
  exact Entails.trans hP (Entails.trans (sepConj_elim_left _ _) (ptsTo_length_le base dq bs))

theorem extract_ptsToUninit_len64_of_pull {P A Frame : SepProp} {base : BitVec 64} {cap : Nat}
    (hP : P ⊢ (A ∗ Frame)) (heq : A = ptsToUninit base cap) :
    P ⊢ ⌜cap ≤ 2 ^ 64⌝ := by
  subst heq
  exact Entails.trans hP (Entails.trans (sepConj_elim_left _ _) (ptsToUninit_length_le base cap))

theorem ptsTo_remerge_prefix_addr_eq {base addrR sufAddr : BitVec 64} {dq : Dfrac}
    {bs newMid outBs : List (BitVec 8)} {len : Nat}
    (hbnd : len ≤ bs.length) (h64 : bs.length ≤ 2 ^ 64)
    (haddr : base = addrR)
    (hsuf : base + BitVec.ofNat 64 len = sufAddr)
    (hlen : newMid.length = len)
    (hout : newMid ++ bs.drop len = outBs) :
    (ptsTo addrR dq newMid ∗ ptsTo sufAddr dq (bs.drop len)) = ptsTo base dq outBs := by
  subst haddr
  exact ptsTo_remerge_prefix_eq hbnd h64 hsuf hlen hout

theorem ptsTo_remerge_mid_suf_eq {base addrR sufAddr : BitVec 64} {dq : Dfrac}
    {bs newMid outBs : List (BitVec 8)} {off len sufOff : Nat}
    (hbnd : sufOff ≤ bs.length) (h64 : bs.length ≤ 2 ^ 64)
    (hsufOff : off + len = sufOff)
    (haddr : base + BitVec.ofNat 64 off = addrR)
    (hsuf : base + BitVec.ofNat 64 sufOff = sufAddr)
    (hlen : newMid.length = len)
    (hout : bs.take off ++ newMid ++ bs.drop sufOff = outBs) :
    (ptsTo base dq (bs.take off) ∗ ptsTo addrR dq newMid ∗
      ptsTo sufAddr dq (bs.drop sufOff)) = ptsTo base dq outBs := by
  subst hsufOff
  exact ptsTo_remerge_mid_eq hbnd h64 haddr hsuf hlen hout

theorem remerge_unchanged_prefix {bs newMid : List (BitVec 8)} {len : Nat}
    (hmid : newMid = bs.take len) :
    newMid ++ bs.drop len = bs := by
  rw [hmid]; exact List.take_append_drop len bs

theorem remerge_unchanged_suffix {bs newMid : List (BitVec 8)} {off : Nat}
    (hmid : newMid = bs.drop off) :
    bs.take off ++ newMid = bs := by
  rw [hmid]; exact List.take_append_drop off bs

theorem remerge_unchanged_mid {bs newMid : List (BitVec 8)} {off len sufOff : Nat}
    (hsufOff : off + len = sufOff)
    (hmid : newMid = (bs.drop off).take len) :
    bs.take off ++ newMid ++ bs.drop sufOff = bs := by
  subst hsufOff; rw [hmid]; exact take_append_drop_take_append_drop bs off len

theorem entails_add_from_pers {P C Q Frame : SepProp} [SepPersistent C]
    (hpull : P = (C ∗ Frame)) (hC : C ⊢ Q) :
    P ⊢ (Q ∗ P) := by
  calc P
    _ = (C ∗ Frame) := hpull
    _ = (C ∗ C ∗ Frame) := pers_dup_left C Frame
    _ = (C ∗ P) := by rw [← hpull]
    _ ⊢ (Q ∗ P) := sepConj_mono_left P hC

theorem Reaches.norm_uninit_prefix_cont {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb' : MachineRegs} {base : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen newLen remLen : Nat} {post : BitVec 64 → SepProp}
    (hnew : newBs.length = newLen)
    (hrem : totalLen - newLen = remLen := by decide)
    (h : Reaches onExit pc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 newLen) remLen ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 newBs.length) (totalLen - newBs.length) ∗ R) post := by
  cases hnew; cases hrem; exact h

theorem Reaches.norm_uninit_slice_cont {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb' : MachineRegs} {base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice endOff remLen : Nat} {post : BitVec 64 → SepProp}
    (hend : offSlice + newBs.length = endOff)
    (hrem : totalLen - endOff = remLen := by decide)
    (h : Reaches onExit pc
      (ctx ∗ regsOwn rb' ∗ ptsToUninit base offSlice ∗ ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 endOff) remLen ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb' ∗ ptsToUninit base offSlice ∗ ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offSlice + newBs.length))
          (totalLen - (offSlice + newBs.length)) ∗ R) post := by
  cases hend; cases hrem; exact h

theorem Reaches.uninit_of_ptsTo_head {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {addr addr0 : BitVec 64} {bs : List (BitVec 8)} {len : Nat}
    {R : SepProp} {post : BitVec 64 → SepProp}
    (haddr : addr = addr0) (hlen : bs.length = len)
    (h : Reaches onExit pc (ptsToUninit addr0 len ∗ R) post) :
    Reaches onExit pc (ptsTo addr .full bs ∗ R) post := by
  subst haddr hlen
  refine Reaches.bupd_left ?_ h
  exact Entails.trans (sepConj_mono (ptsTo_uninit_of_full addr bs) Entails.rfl)
    (bupd_frame_r (ptsToUninit addr bs.length) R)

theorem Reaches.merge_uninit_head {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {base nextAddr : BitVec 64} {m n sum : Nat}
    {R : SepProp} {post : BitVec 64 → SepProp}
    (hnext : nextAddr = base + BitVec.ofNat 64 m)
    (hsum : m + n = sum := by decide)
    (hbnd : sum ≤ 2 ^ 64 := by decide)
    (h : Reaches onExit pc (ptsToUninit base sum ∗ R) post) :
    Reaches onExit pc (ptsToUninit base m ∗ ptsToUninit nextAddr n ∗ R) post := by
  subst hnext hsum
  have hm : (ptsToUninit base m ∗ ptsToUninit (base + BitVec.ofNat 64 m) n) =
      ptsToUninit base (m + n) := (ptsToUninit_add hbnd).symm
  rw [← sepConj_assoc, hm]
  exact h

/-- Step `SVC #0` `rt_sigprocmask(..., NULL, NULL, 8)` at a non-relocated `CodeAtom` offset. -/
theorem step_atom_svc_rt_sigprocmask_null_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {off : Nat}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by atom_decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by atom_decide)
    (hnone : ObjLink.relocSiteAt atom.relocs off = none := by atom_decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by atom_decide)
    (hw0 : Arm64.word32OfBytesLE atom.bytes off = svc0InstrWord := by atom_decide)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hset : rb.x1 = 0#64)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_atom_word_noReloc hctx hoff_align hoff_bound hnone halign_atom fun hcode halign => ?_
  rw [hw0] at hcode
  exact reaches_bind_code_in_ctx hcode (Reaches.step_sys_rt_sigprocmask_null halign hnr hset hold hsz) hcont

/-- Deallocate or normalize a leading spatial piece `P` via `P ⊢ |==> ptsToUninit addr rawLen`. -/
theorem Reaches.uninit_of_bupd_head {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : SepProp} {addr addr0 : BitVec 64} {rawLen len : Nat}
    {R : SepProp} {post : BitVec 64 → SepProp}
    (hbupd : P ⊢ |==> ptsToUninit addr rawLen)
    (haddr : addr = addr0) (hlen : rawLen = len)
    (h : Reaches onExit pc (ptsToUninit addr0 len ∗ R) post) :
    Reaches onExit pc (P ∗ R) post := by
  subst haddr hlen
  exact Reaches.bupd_left
    (Entails.trans (sepConj_mono hbupd Entails.rfl) (bupd_frame_r (ptsToUninit addr rawLen) R)) h

/-- Drop a zero-byte `ptsToUninit addr 0` piece at the head of a `Reaches` precondition. -/
theorem Reaches.drop_uninit_zero_head {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {addr : BitVec 64} {zeroExpr : Nat} {R : SepProp} {post : BitVec 64 → SepProp}
    (hz : zeroExpr = 0)
    (h : Reaches onExit pc R post) :
    Reaches onExit pc (ptsToUninit addr zeroExpr ∗ R) post := by
  subst hz
  simpa only [ptsToUninit_zero, emp_sepConj] using h

/-- Combine two nested stack-pointer bounds `n1 ≤ sp.toNat` and `n2 ≤ (sp - n1).toNat`. -/
theorem sp_bound_of_nested_sub {sp : BitVec 64} {n1 n2 sum : Nat}
    (h1 : n1 ≤ sp.toNat) (h2 : n2 ≤ (sp - BitVec.ofNat 64 n1).toNat)
    (hbnd : decide (n1 < 2 ^ 64) = true) (hsum : n1 + n2 = sum) :
    sum ≤ sp.toNat := by
  subst hsum
  have hn1 : (BitVec.ofNat 64 n1).toNat = n1 := by
    rw [BitVec.toNat_ofNat]
    exact Nat.mod_eq_of_lt (of_decide_eq_true hbnd)
  have hle : BitVec.ofNat 64 n1 ≤ sp := BitVec.le_def.mpr (by omega)
  have hsub : (sp - BitVec.ofNat 64 n1).toNat = sp.toNat - n1 := by
    rw [BitVec.toNat_sub_of_le hle, hn1]
  omega

/-- Compute `(writeSlice bs off patch).length = nFull` from known piece lengths and a decidable bound. -/
theorem length_writeSlice_of_eq {bs patch : List (BitVec 8)} {off nFull nPatch : Nat}
    (hfull : bs.length = nFull) (hpatch : patch.length = nPatch)
    (hbnd : decide (off + nPatch ≤ nFull) = true) :
    (Carbon.Pure.writeSlice bs off patch).length = nFull := by
  have hb : off + patch.length ≤ bs.length := by
    have h0 := of_decide_eq_true hbnd
    omega
  exact (Carbon.Pure.writeSlice_length hb).trans hfull

/-- Compute `(readSlice bs off len).length = nLen` from known piece lengths and a decidable bound. -/
theorem length_readSlice_of_eq {bs : List (BitVec 8)} {off len nFull nLen : Nat}
    (hfull : bs.length = nFull) (hlen : len = nLen)
    (hbnd : decide (off + nLen ≤ nFull) = true) :
    (Carbon.Pure.readSlice bs off len).length = nLen := by
  have hb : off + len ≤ bs.length := by
    have h0 := of_decide_eq_true hbnd
    omega
  exact (Carbon.Pure.readSlice_length hb).trans hlen

/-- Compute `(bs.take len).length = outLen` from known list and slice lengths. -/
theorem length_take_of_eq {bs : List (BitVec 8)} {len nFull nLen outLen : Nat}
    (hfull : bs.length = nFull) (hlen : len = nLen)
    (hout : Nat.min nLen nFull = outLen) :
    (bs.take len).length = outLen := by
  subst hfull hlen hout
  exact List.length_take

/-- Compute `(bs.drop off).length = outLen` from known list and offset lengths. -/
theorem length_drop_of_eq {bs : List (BitVec 8)} {off nFull nOff outLen : Nat}
    (hfull : bs.length = nFull) (hoff : off = nOff)
    (hout : nFull - nOff = outLen) :
    (bs.drop off).length = outLen := by
  subst hfull hoff hout
  exact List.length_drop

/-- Exact-match memory load from `ctx ⊢ ObjLink.CodeWordAt atomId pl off w0`. -/
theorem step_word_memRead {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb bs =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemRead_in_ctx hcode halign hdec hsp had hlen hfin hcont

/-- Subslice-at-offset memory load from `ctx ⊢ ObjLink.CodeWordAt atomId pl off w0`. -/
theorem step_word_memRead_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {dq : Dfrac} {fullBs : List (BitVec 8)} {offSlice width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + width ≤ fullBs.length)
    (hfin : evalMemReadFinish? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb
      (Carbon.Pure.readSlice fullBs offSlice width) = some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base dq fullBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base dq fullBs ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemRead_slice_in_ctx hcode halign hdec hsp had haddr hbnd hfin hcont

/-- Exact-match memory store overwriting `ptsTo` from `ctx ⊢ ObjLink.CodeWordAt atomId pl off w0`. -/
theorem step_word_memWrite_ptsTo {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hlen : oldBs.length = newBs.length)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemWrite_ptsTo_in_ctx hcode halign hdec hsp heval hlen hcont

/-- Exact-match memory store into `ptsToUninit` from `ctx ⊢ ObjLink.CodeWordAt atomId pl off w0`. -/
theorem step_word_memWrite_uninit {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {newBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_in_ctx hcode halign hdec hsp heval hcont

/-- Subslice-at-offset memory store updating `ptsTo` via `writeSlice` from `CodeWordAt`. -/
theorem step_word_memWrite_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {fullBs newBs : List (BitVec 8)} {offSlice : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ fullBs.length)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemWrite_slice_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Interior subslice store into `ptsToUninit base totalLen` from `CodeWordAt`. -/
theorem step_word_memWrite_uninit_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsToUninit base offSlice ∗
        ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offSlice + newBs.length))
          (totalLen - (offSlice + newBs.length)) ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_slice_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Prefix (`offSlice = 0`) store into `ptsToUninit base totalLen` from `CodeWordAt`. -/
theorem step_word_memWrite_uninit_prefix {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hbnd : newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 newBs.length) (totalLen - newBs.length) ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_prefix_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Suffix (`offSlice + newBs.length = totalLen`) store into `ptsToUninit` from `CodeWordAt`. -/
theorem step_word_memWrite_uninit_suffix {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length = totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsToUninit base offSlice ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_suffix_in_ctx hcode halign hdec hsp heval haddr hbnd hcont

/-- Exact full-buffer store into `ptsToUninit` from `CodeWordAt`. -/
theorem step_word_memWrite_uninit_exact {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hlen : newBs.length = totalLen)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemWrite_uninit_exact_in_ctx hcode halign hdec hsp heval haddr hlen hcont

/-- Exact-match atomic RMW from `CodeWordAt`. -/
theorem step_word_memRmw {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)} {width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (hlen : oldBs.length = width)
    (hfin : evalMemRmwFinish? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb oldBs =
      some (newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemRmw_in_ctx hcode halign hdec hal had hlen hfin hcont

/-- Subslice-at-offset atomic RMW from `CodeWordAt`. -/
theorem step_word_memRmw_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {fullBs newBs : List (BitVec 8)} {offSlice width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + width ≤ fullBs.length)
    (hfin : evalMemRmwFinish? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb
      (Carbon.Pure.readSlice fullBs offSlice width) = some (newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_evalMemRmw_slice_in_ctx hcode halign hdec hal had haddr hbnd hfin hcont

/-- Exact-match `STXR*` / `STLXR*` step over `ptsTo` from `CodeWordAt`. -/
theorem step_word_stxr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {ea : BitVec 64} {oldBs newBs : List (BitVec 8)} {k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (hlen_old : oldBs.length = sz.bytes)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo ea .full newBs ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsTo ea .full oldBs ∗ exclFuel (k - 1) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo ea .full oldBs ∗ exclFuel k ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_stxr_in_ctx hcode halign hdec hal hea hlen_old hnew hcont_ok hcont_fail

/-- Subslice-at-offset `STXR*` / `STLXR*` step over `ptsTo` from `CodeWordAt`. -/
theorem step_word_stxr_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {base ea : BitVec 64} {fullBs newBs : List (BitVec 8)} {offSlice k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (haddr : ea = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + sz.bytes ≤ fullBs.length)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
        ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
        ptsTo base .full fullBs ∗ exclFuel (k - 1) ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ exclFuel k ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_stxr_slice_in_ctx hcode halign hdec hal hea haddr hbnd hnew hcont_ok hcont_fail

/-- Exact-match `STXR*` / `STLXR*` step over `ptsToUninit` from `CodeWordAt`. -/
theorem step_word_stxr_uninit {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {ea : BitVec 64} {newBs : List (BitVec 8)} {k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo ea .full newBs ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsToUninit ea sz.bytes ∗ exclFuel (k - 1) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit ea sz.bytes ∗ exclFuel k ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_stxr_uninit_in_ctx hcode halign hdec hal hea hnew hcont_ok hcont_fail

/-- Subslice-at-offset `STXR*` / `STLXR*` step over `ptsToUninit` from `CodeWordAt`. -/
theorem step_word_stxr_uninit_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {base ea : BitVec 64} {newBs : List (BitVec 8)} {totalLen offSlice k : Nat}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (haddr : ea = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + sz.bytes ≤ totalLen)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
        ptsToUninit base offSlice ∗ ptsTo ea .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offSlice + sz.bytes))
          (totalLen - (offSlice + sz.bytes)) ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
        ptsToUninit base totalLen ∗ exclFuel (k - 1) ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ exclFuel k ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_stxr_uninit_slice_in_ctx hcode halign hdec hal hea haddr hbnd hnew
      hcont_ok hcont_fail

/-- Step `MRS Xt, TPIDR_EL0` from `CodeWordAt`. -/
theorem step_word_mrs_tpidr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {rt : Reg} {rb : MachineRegs} {dq : Dfrac} {tp : BitVec 64} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.sysReg true 0x5e82#15 rt))
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 rt tp) ∗ tpidrOwn dq tp ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ tpidrOwn dq tp ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_mrs_tpidr_in_ctx hcode halign hdec hcont

/-- Step `MSR TPIDR_EL0, Xt` from `CodeWordAt`. -/
theorem step_word_msr_tpidr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {rt : Reg} {rb : MachineRegs} {oldTp : BitVec 64} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.sysReg false 0x5e82#15 rt))
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn rb ∗ tpidrOwn .full (rb.readReg64 rt) ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ tpidrOwn .full oldTp ∗ R) post :=
  ObjLink.with_codeWordAt hctx fun hcode halign =>
    Reaches.step_msr_tpidr_in_ctx hcode halign hdec hcont

/-- Frame- and consequence-aware indirect tail-call `BR Xn` rule from `CodeWordAt`. -/
theorem step_word_tail_br_conseq {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat} {w0 : BitVec 32} {rn : Reg}
    {entry : BitVec 64} {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.br rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreservedFor flavor rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hpost : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') := by
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by ac_rfl
  rw [hpre_eq]
  have htail := Reaches.frame R (ObjLink.step_word_tail_br hctx hdec htarget hsp hcap hok)
  refine Reaches.mono_post ?_ htail
  intro pc'
  rw [hx30_eq, sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hassoc :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)) := by
    ac_rfl
  rw [hassoc]
  exact pure_sepConj_elim_left fun hcs' =>
    pure_sepConj_intro_left (CalleeSavedPreservedFor.trans hcs0 hcs')
      (sepConj_mono_right _ (hpost rb' hcs'))

/-- General unconditional relocated `.jump26` (`B target`) stepper from `CodeSingleRelocAt`. -/
theorem step_singleReloc_jump26 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (hcont : Reaches onExit (pl.callTarget atomId off r.target) (ctx ∗ regsOwn rb ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine ObjLink.with_codeSingleRelocAt hctx fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atomId pl
      (pl.atomAddr atomId + BitVec.ofNat 64 off) off w0 wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, hkind, hndef, Bool.false_eq_true, ↓reduceIte,
    hadd, resolveTarget_zero, Bool.and_eq_true, ObjLink.branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  change Arm64.Obj.BranchInRange _ (pl.callTarget atomId off r.target) at hrange
  change wElf = Arm64.Obj.branchWord _ _ (pl.callTarget atomId off r.target) at hwElf
  rcases decode_branchWord_b_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  rw [← hwElf] at hdec
  refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a `TLSDESC -> LE` `NOP`-relaxed single-word relocation from `CodeSingleRelocAt`. -/
theorem step_singleReloc_tlsdesc_nop {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hkind : (r.kind == .tlsdescAddLo12 || r.kind == .tlsdescCall) = true := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn rb ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  simp only [Bool.or_eq_true, beq_iff_eq] at hkind
  refine ObjLink.with_codeSingleRelocAt hctx fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atomId pl
      (pl.atomAddr atomId + BitVec.ofNat 64 off) off w0 wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  rcases hkind with hkind | hkind <;>
    simp only [ObjLink.singleRelocRealizesWord, ObjLink.patchRelocWord, hkind, beq_iff_eq] at hsr <;>
    (rcases decode_nopWord_eval (pl.atomAddr atomId + BitVec.ofNat 64 off) rb with ⟨inst, hdec, heval⟩
     rw [← hsr] at hdec
     refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
     exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Step a `TLSDESC -> LE` `R_AARCH64_TLSDESC_ADR_PAGE21` relocation from `CodeSingleRelocAt`. -/
theorem step_singleReloc_tlsdescAdrPage21 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .tlsdescAdrPage21 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn { rb with x0 := pl.resolveTarget r.target r.addend &&& 0xffff0000#64 } ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine ObjLink.with_codeSingleRelocAt hctx fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atomId pl
      (pl.atomAddr atomId + BitVec.ofNat 64 off) off w0 wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, ObjLink.patchRelocWord, hkind, beq_iff_eq] at hsr
  rcases decode_tlsdescAdrPage21Word_eval (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hsr] at hdec
  refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a `TLSDESC -> LE` `R_AARCH64_TLSDESC_LD64_LO12` relocation from `CodeSingleRelocAt`. -/
theorem step_singleReloc_tlsdescLd64Lo12 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .tlsdescLd64Lo12 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn
        { rb with x0 := (rb.x0 &&& 0xffffffffffff0000#64) |||
            (pl.resolveTarget r.target r.addend &&& 0xffff#64) } ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine ObjLink.with_codeSingleRelocAt hctx fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atomId pl
      (pl.atomAddr atomId + BitVec.ofNat 64 off) off w0 wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, ObjLink.patchRelocWord, hkind, beq_iff_eq] at hsr
  rcases decode_tlsdescLd64Lo12Word_eval (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hsr] at hdec
  refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a standalone `TLSIE -> LE` `R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21` relocation from
    `CodeSingleRelocAt` when `pl.gotSlot r.target = 0#64`. -/
theorem step_singleReloc_tlsieAdrGottprelPage21 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hgot0 : pl.gotSlot r.target = 0#64)
    (hkind : r.kind = .tlsieAdrGottprelPage21 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (w0.extractLsb' 0 5))
          (pl.resolveTarget r.target r.addend &&& 0xffffffffffff0000#64)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine ObjLink.with_codeSingleRelocAt hctx fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atomId pl
      (pl.atomAddr atomId + BitVec.ofNat 64 off) off w0 wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, hkind, hgot0, bne_self_eq_false,
    Bool.false_and, Bool.false_or, Bool.and_eq_true, ObjLink.tlsIeInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨htls, hwElf⟩
  rcases decode_tlsieMovzWord_eval w0 (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hwElf] at hdec
  rw [and_xffff0000_eq_of_lt _ htls] at heval
  refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Step a standalone `TLSIE -> LE` `R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC` relocation from
    `CodeSingleRelocAt` when `pl.gotSlot r.target = 0#64`. -/
theorem step_singleReloc_tlsieLd64GottprelLo12Nc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hgot0 : pl.gotSlot r.target = 0#64)
    (hkind : r.kind = .tlsieLd64GottprelLo12Nc := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (w0.extractLsb' 0 5))
          ((rb.readReg64 (Reg.fromZRBits (w0.extractLsb' 0 5)) &&& 0xffffffffffff0000#64) |||
            (pl.resolveTarget r.target r.addend &&& 0xffff#64))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine ObjLink.with_codeSingleRelocAt hctx fun wElf hprop halign => ?_
  have hsr : ObjLink.singleRelocRealizesWord atomId pl
      (pl.atomAddr atomId + BitVec.ofNat 64 off) off w0 wElf r = true :=
    (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, hkind, hgot0, bne_self_eq_false,
    Bool.false_and, Bool.false_or, Bool.and_eq_true, ObjLink.tlsIeInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨_, hwElf⟩
  rcases decode_tlsieMovkWord_eval w0 (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend) rb with ⟨inst, hdec, heval⟩
  rw [← hwElf] at hdec
  refine Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval ?_
  exact Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont

/-- Frame- and consequence-aware tail-call `.jump26` rule from `CodeSingleRelocAt`. -/
theorem step_singleReloc_tail_jump26_conseq {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat}
    {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreservedFor flavor rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atomId off r.target) ctx spec flavor)
    (hpost : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') := by
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by ac_rfl
  rw [hpre_eq]
  have htail :=
    Reaches.frame R (ObjLink.step_singleReloc_tail_jump26 hctx hkind hadd hndef hw0 hsp hcap hok)
  refine Reaches.mono_post ?_ htail
  intro pc'
  rw [hx30_eq, sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hassoc :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)) := by
    ac_rfl
  rw [hassoc]
  exact pure_sepConj_elim_left fun hcs' =>
    pure_sepConj_intro_left (CalleeSavedPreservedFor.trans hcs0 hcs')
      (sepConj_mono_right _ (hpost rb' hcs'))

/-- Frame- and consequence-aware tail-call `.jump26` rule (arbitrary `r.addend`) from `CodeSingleRelocAt`. -/
theorem step_singleReloc_tail_jump26_addend_conseq {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement} {off : Nat}
    {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {rb0 rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {Q : MachineRegs → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .jump26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (hx30_eq : rb.x30 = rb0.x30)
    (hcs0 : CalleeSavedPreservedFor flavor rb0 rb)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atomId off r.target r.addend) ctx spec flavor)
    (hpost : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R) ⊢ Q rb') :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      (fun pc' => ⌜pc' = rb0.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb') := by
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by ac_rfl
  rw [hpre_eq]
  have htail :=
    Reaches.frame R (ObjLink.tail_singleReloc_jump26_addend hctx hkind hndef hw0 hsp hcap hok)
  refine Reaches.mono_post ?_ htail
  intro pc'
  rw [hx30_eq, sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hassoc :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ (StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)) := by
    ac_rfl
  rw [hassoc]
  exact pure_sepConj_elim_left fun hcs' =>
    pure_sepConj_intro_left (CalleeSavedPreservedFor.trans hcs0 hcs')
      (sepConj_mono_right _ (hpost rb' hcs'))

private theorem with_singleReloc_ldstLo12 {onExit : ProcessOutcome → Prop}
    {ctx Q : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite} {inst : Arm64.Instr}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst)
    (hk : ∀ wElf : BitVec 32,
      ((codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ⊢
        codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf)) →
      (pl.atomAddr atomId + BitVec.ofNat 64 off).toNat % 4 = 0 →
      Arm64.decode wElf = some inst →
      Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
        ((codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off) (Arm64.leBytes32 wElf) ∗ ctx) ∗ Q)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ Q) post := by
  refine ObjLink.with_codeSingleRelocAt hctx fun wElf hprop halign => ?_
  rcases singleRelocProp_lo12 hscale hprop with ⟨hal, hwElf⟩
  have hdecElf : Arm64.decode wElf = some inst := by
    rw [hwElf]
    exact decode_lo12MemWord_of_decodeLo12MemWord? hdec hal
  exact hk wElf (sepConj_elim_left _ ctx) halign hdecElf

/-- Exact-match `:lo12:` memory load from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memRead {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {dq : Dfrac} {bs : List (BitVec 8)} {width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (hlen : bs.length = width)
    (hfin : evalMemReadFinish? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb bs =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemRead_in_ctx hcode halign hdecElf hsp had hlen hfin
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Subslice-at-offset `:lo12:` memory load from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memRead_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {dq : Dfrac} {fullBs : List (BitVec 8)} {offSlice width : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (had : evalMemReadAddr? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + width ≤ fullBs.length)
    (hfin : evalMemReadFinish? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb
      (Carbon.Pure.readSlice fullBs offSlice width) = some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base dq fullBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base dq fullBs ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemRead_slice_in_ctx hcode halign hdecElf hsp had haddr hbnd hfin
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Exact-match `:lo12:` memory store overwriting `ptsTo` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memWrite_ptsTo {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {oldBs newBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hlen : oldBs.length = newBs.length)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_ptsTo_in_ctx hcode halign hdecElf hsp heval hlen
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Exact-match `:lo12:` memory store into `ptsToUninit` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memWrite_uninit {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc addr : BitVec 64}
    {newBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_in_ctx hcode halign hdecElf hsp heval
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Subslice-at-offset `:lo12:` memory store updating `ptsTo` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memWrite_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {fullBs newBs : List (BitVec 8)} {offSlice : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ fullBs.length)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs offSlice newBs) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_slice_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Interior subslice `:lo12:` store into `ptsToUninit base totalLen` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memWrite_uninit_slice {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗
        ptsToUninit base offSlice ∗ ptsTo addr .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (offSlice + newBs.length))
          (totalLen - (offSlice + newBs.length)) ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_slice_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Prefix `:lo12:` store into `ptsToUninit base totalLen` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memWrite_uninit_prefix {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hbnd : newBs.length ≤ totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 newBs.length) (totalLen - newBs.length) ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_prefix_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Suffix `:lo12:` store into `ptsToUninit base totalLen` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memWrite_uninit_suffix {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen offSlice : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base + BitVec.ofNat 64 offSlice)
    (hbnd : offSlice + newBs.length = totalLen)
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsToUninit base offSlice ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_suffix_in_ctx hcode halign hdecElf hsp heval haddr hbnd
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

/-- Exact full-buffer `:lo12:` store into `ptsToUninit` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_ldstLo12_memWrite_uninit_exact {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : ObjLink.AtomId} {pl : ObjLink.LinkPlacement}
    {off scale : Nat} {w0 : BitVec 32} {r : ObjLink.RelocSite}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc base addr : BitVec 64}
    {newBs : List (BitVec 8)} {totalLen : Nat} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ ObjLink.CodeSingleRelocAt atomId pl off w0 r)
    (hscale : lo12RelocScale? r.kind = some scale := by rfl)
    (hdec : decodeLo12MemWord? scale w0 (pl.resolveTarget r.target r.addend) = some inst := by rfl)
    (hsp : checkMemSPAligned inst rb = true)
    (heval : evalMemWrite? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (addr, newBs, nextPc, rb'))
    (haddr : addr = base)
    (hlen : newBs.length = totalLen)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo base .full newBs ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ R) post :=
  with_singleReloc_ldstLo12 hctx hscale hdec fun _ hcode halign hdecElf =>
    Reaches.step_evalMemWrite_uninit_exact_in_ctx hcode halign hdecElf hsp heval haddr hlen
      (Reaches.mono_pre (sepConj_mono_left _ (sepConj_elim_right _ ctx)) hcont)

theorem and_eq_true_intro {a b : Bool} (ha : a = true) (hb : b = true) :
    (a && b) = true := by
  rw [ha, hb]; rfl

theorem length_ite_eq {c : Prop} [Decidable c] {a b : List (BitVec 8)} {n : Nat}
    (ha : a.length = n) (hb : b.length = n) :
    (if c then a else b).length = n := by
  split <;> assumption

private theorem and_63_toNat_eq_mod64 (x : BitVec 64) :
    (x &&& 0x3f#64).toNat = x.toNat % 64 := by
  have heq : x &&& 0x3f#64 = (x.setWidth 6).setWidth 64 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    have hmask : (0x3f#64 : BitVec 64).getLsbD i = decide (i < 6) := by
      have h63 : (0x3f#64 : BitVec 64) = (BitVec.allOnes 6).setWidth 64 := rfl
      rw [h63, BitVec.getLsbD_setWidth, BitVec.getLsbD_allOnes]
      by_cases h6 : i < 6 <;> simp [h6, hi]
    rw [BitVec.getLsbD_and, hmask, BitVec.getLsbD_setWidth, BitVec.getLsbD_setWidth]
    by_cases h6 : i < 6 <;> simp [h6, hi]
  rw [heq, BitVec.toNat_setWidth, BitVec.toNat_setWidth]
  omega

theorem bv64_and_not63_of_mod64 {x : BitVec 64} (h : x.toNat % 64 = 0) :
    x &&& 0xffffffffffffffc0#64 = x := by
  have hlo : x &&& 0x3f#64 = 0#64 := by
    apply BitVec.eq_of_toNat_eq
    rw [and_63_toNat_eq_mod64]
    exact h
  have hsplit : (x &&& 0xffffffffffffffc0#64) ||| (x &&& 0x3f#64) = x := by
    rw [← BitVec.and_or_distrib_left]
    have hall : (0xffffffffffffffc0#64 ||| 0x3f#64 : BitVec 64) = BitVec.allOnes 64 := rfl
    rw [hall, BitVec.and_allOnes]
  rw [hlo, BitVec.or_zero] at hsplit
  exact hsplit

theorem ite_bool_eq_true_of_true (α : Type) (b : Bool) (hdec : Decidable (b = true))
    (t f : α) (hb : b = true) :
    @ite α (b = true) hdec t f = t := by
  cases hdec with
  | isFalse hne => exact False.elim (hne hb)
  | isTrue _ => rfl

theorem ite_bool_eq_true_of_false (α : Type) (b : Bool) (hdec : Decidable (b = true))
    (t f : α) (hb : b = false) :
    @ite α (b = true) hdec t f = f := by
  cases hdec with
  | isFalse _ => rfl
  | isTrue h => rw [hb] at h; exact Bool.noConfusion h

@[simp]
theorem bv64_and_allOnes_lit (x : BitVec 64) : x &&& 0xffffffffffffffff#64 = x :=
  BitVec.and_allOnes

@[simp]
theorem zeroExtend64_and_mask32_32 (v : BitVec 32) :
    v.zeroExtend 64 &&& 0xffffffff#64 = v.zeroExtend 64 := by
  have hm : ∀ k : Fin 64, (0xffffffff#64)[k.val]'k.isLt = decide (k.val < 32) := by decide
  ext i hi
  have h1 : (0xffffffff#64)[i] = decide (i < 32) := hm ⟨i, hi⟩
  simp only [BitVec.zeroExtend, BitVec.getElem_and, BitVec.getElem_setWidth, h1]
  by_cases hlt : i < 32
  · simp [hlt]
  · have hge : 32 ≤ i := by omega
    simp [hlt, hge]

@[simp]
theorem truncate32_and_mask32 (x : BitVec 64) :
    BitVec.truncate 32 (x &&& 0xffffffff#64) = BitVec.truncate 32 x := by
  rw [BitVec.truncate_eq_setWidth, BitVec.setWidth_and]
  exact BitVec.and_allOnes

theorem memWidth_isAligned_mul_left {sz : MemWidth} {x y : BitVec 64}
    (hx : sz.isAligned x = true) :
    sz.isAligned (x * y) = true := by
  have hx' := Nat.dvd_iff_mod_eq_zero.mpr ((memWidth_isAligned_iff_mod sz x).mp hx)
  have hdvd : sz.bytes ∣ 2 ^ 64 := by cases sz <;> decide
  apply memWidth_isAligned_of_mod
  rw [BitVec.toNat_mul]
  exact Nat.dvd_iff_mod_eq_zero.mp
    ((Nat.dvd_mod_iff hdvd).mpr (Nat.dvd_mul_right_of_dvd hx' y.toNat))

theorem memWidth_isAligned_mul_right {sz : MemWidth} {x y : BitVec 64}
    (hy : sz.isAligned y = true) :
    sz.isAligned (x * y) = true := by
  rw [BitVec.mul_comm]
  exact memWidth_isAligned_mul_left hy

theorem memWidth_isAligned_ofNat_add {sz : MemWidth} {a b : Nat}
    (ha : sz.isAligned (BitVec.ofNat 64 a) = true)
    (hb : sz.isAligned (BitVec.ofNat 64 b) = true) :
    sz.isAligned (BitVec.ofNat 64 (a + b)) = true := by
  rw [BitVec.ofNat_add]
  exact memWidth_isAligned_add ha hb

theorem memWidth_isAligned_ofNat_mul_left {sz : MemWidth} {m n : Nat}
    (hm : sz.isAligned (BitVec.ofNat 64 m) = true) :
    sz.isAligned (BitVec.ofNat 64 (m * n)) = true := by
  rw [BitVec.ofNat_mul]
  exact memWidth_isAligned_mul_left hm

theorem memWidth_isAligned_ofNat_mul_right {sz : MemWidth} {m n : Nat}
    (hn : sz.isAligned (BitVec.ofNat 64 n) = true) :
    sz.isAligned (BitVec.ofNat 64 (m * n)) = true := by
  rw [BitVec.ofNat_mul]
  exact memWidth_isAligned_mul_right hn

theorem memWidth_isAligned_shiftLeft_nat {sz : MemWidth} {x : BitVec 64} {s : Nat}
    (hs : sz.isAligned (1#64 <<< s) = true) :
    sz.isAligned (x <<< s) = true := by
  have hs' := Nat.dvd_iff_mod_eq_zero.mpr ((memWidth_isAligned_iff_mod sz (1#64 <<< s)).mp hs)
  have hdvd : sz.bytes ∣ 2 ^ 64 := by cases sz <;> decide
  rw [BitVec.toNat_shiftLeft, Nat.shiftLeft_eq] at hs'
  have hs_pow : sz.bytes ∣ 2 ^ s := by
    rw [show (1#64).toNat = 1 from rfl, Nat.one_mul] at hs'
    exact (Nat.dvd_mod_iff hdvd).mp hs'
  apply memWidth_isAligned_of_mod
  rw [BitVec.toNat_shiftLeft, Nat.shiftLeft_eq]
  exact Nat.dvd_iff_mod_eq_zero.mp
    ((Nat.dvd_mod_iff hdvd).mpr (Nat.dvd_mul_left_of_dvd hs_pow x.toNat))

theorem memWidth_isAligned_shiftLeft_bv {sz : MemWidth} {x s : BitVec 64}
    (hs : sz.isAligned (1#64 <<< s.toNat) = true) :
    sz.isAligned (x <<< s) = true := by
  rw [BitVec.shiftLeft_eq']
  exact memWidth_isAligned_shiftLeft_nat hs

end Carbon

end

/-!
### Ground `BitVec` `simproc`s for `DataProc1` Bit-Manipulation Helpers

Evaluates `Arm64.countLeadingZeros`, `Arm64.countLeadingSigns`, `Arm64.rev16_64`,
`Arm64.rev32_64`, and `Arm64.rev64` on concrete `BitVec` literals (`n ≤ 128`) with isolated
ground equality proofs so `CLZ`/`CLS`/`REV*` instructions fold during symbolic execution without
unfolding bit-loops on symbolic operands.
-/
public section

namespace Carbon

open Lean Meta Simp

/-- Reduce `Arm64.countLeadingZeros` on concrete `BitVec n` literals (`n ≤ 128`). -/
simproc reduceCountLeadingZeros (Arm64.countLeadingZeros _) := fun e => do
  unless e.isAppOfArity ``Arm64.countLeadingZeros 2 do return .continue
  let some ⟨n, bv⟩ ← getBitVecValue? e.appArg! | return .continue
  unless n ≤ 128 do return .continue
  let resExpr := mkNatLit (Arm64.countLeadingZeros bv)
  let prf ← mkExpectedTypeHint (← mkEqRefl resExpr) (← mkEq e resExpr)
  return .done { expr := resExpr, proof? := some prf }

/-- Reduce `Arm64.countLeadingSigns` on concrete `BitVec n` literals (`n ≤ 128`). -/
simproc reduceCountLeadingSigns (Arm64.countLeadingSigns _) := fun e => do
  unless e.isAppOfArity ``Arm64.countLeadingSigns 2 do return .continue
  let some ⟨n, bv⟩ ← getBitVecValue? e.appArg! | return .continue
  unless n ≤ 128 do return .continue
  let resExpr := mkNatLit (Arm64.countLeadingSigns bv)
  let prf ← mkExpectedTypeHint (← mkEqRefl resExpr) (← mkEq e resExpr)
  return .done { expr := resExpr, proof? := some prf }

/-- Reduce `Arm64.rev16_64` on concrete `BitVec 64` literals. -/
simproc reduceRev16_64 (Arm64.rev16_64 _) := fun e => do
  unless e.isAppOfArity ``Arm64.rev16_64 1 do return .continue
  let some ⟨64, bv⟩ ← getBitVecValue? e.appArg! | return .continue
  let resExpr := toExpr (Arm64.rev16_64 bv)
  let prf ← mkExpectedTypeHint (← mkEqRefl resExpr) (← mkEq e resExpr)
  return .done { expr := resExpr, proof? := some prf }

/-- Reduce `Arm64.rev32_64` on concrete `BitVec 64` literals. -/
simproc reduceRev32_64 (Arm64.rev32_64 _) := fun e => do
  unless e.isAppOfArity ``Arm64.rev32_64 1 do return .continue
  let some ⟨64, bv⟩ ← getBitVecValue? e.appArg! | return .continue
  let resExpr := toExpr (Arm64.rev32_64 bv)
  let prf ← mkExpectedTypeHint (← mkEqRefl resExpr) (← mkEq e resExpr)
  return .done { expr := resExpr, proof? := some prf }

/-- Reduce `Arm64.rev64` on concrete `BitVec 64` literals. -/
simproc reduceRev64 (Arm64.rev64 _) := fun e => do
  unless e.isAppOfArity ``Arm64.rev64 1 do return .continue
  let some ⟨64, bv⟩ ← getBitVecValue? e.appArg! | return .continue
  let resExpr := toExpr (Arm64.rev64 bv)
  let prf ← mkExpectedTypeHint (← mkEqRefl resExpr) (← mkEq e resExpr)
  return .done { expr := resExpr, proof? := some prf }

theorem evalCondSelectPure_csel (pc : BitVec 64) (w : Arm64.Width) (rd rn rm : Arm64.Reg)
    (cond : Arm64.CondCode) (rb : MachineRegs) :
    evalCondSelectPure pc w .CSEL rd rn rm cond rb =
      (pc + 4#64, rb.writeReg w rd
        (if Arm64.ConditionHolds cond rb.pstate then rb.readReg w rn else rb.readReg w rm)) :=
  rfl

theorem evalCondSelectPure_csinc (pc : BitVec 64) (w : Arm64.Width) (rd rn rm : Arm64.Reg)
    (cond : Arm64.CondCode) (rb : MachineRegs) :
    evalCondSelectPure pc w .CSINC rd rn rm cond rb =
      (pc + 4#64, rb.writeReg w rd
        (if Arm64.ConditionHolds cond rb.pstate then rb.readReg w rn else rb.readReg w rm + 1#64)) :=
  rfl

theorem evalCondSelectPure_csneg (pc : BitVec 64) (w : Arm64.Width) (rd rn rm : Arm64.Reg)
    (cond : Arm64.CondCode) (rb : MachineRegs) :
    evalCondSelectPure pc w .CSNEG rd rn rm cond rb =
      (pc + 4#64, rb.writeReg w rd
        (if Arm64.ConditionHolds cond rb.pstate then rb.readReg w rn else 0#64 - rb.readReg w rm)) :=
  rfl

theorem evalCondSelectPure_csinv_gpr (pc : BitVec 64) (w : Arm64.Width) (rd rn : Arm64.Reg)
    (idx : BitVec 5) (cond : Arm64.CondCode) (rb : MachineRegs) :
    evalCondSelectPure pc w .CSINV rd rn (.gpr idx) cond rb =
      (pc + 4#64, rb.writeReg w rd
        (if Arm64.ConditionHolds cond rb.pstate then rb.readReg w rn
         else ~~~(rb.readReg w (.gpr idx)))) :=
  rfl

theorem evalCondSelectPure_csinv_sp (pc : BitVec 64) (w : Arm64.Width) (rd rn : Arm64.Reg)
    (cond : Arm64.CondCode) (rb : MachineRegs) :
    evalCondSelectPure pc w .CSINV rd rn .sp cond rb =
      (pc + 4#64, rb.writeReg w rd
        (if Arm64.ConditionHolds cond rb.pstate then rb.readReg w rn
         else ~~~(rb.readReg w .sp))) :=
  rfl

theorem evalCondSelectPure_csinv_xzr (pc : BitVec 64) (w : Arm64.Width) (rd rn : Arm64.Reg)
    (cond : Arm64.CondCode) (rb : MachineRegs) :
    evalCondSelectPure pc w .CSINV rd rn .xzr cond rb =
      (pc + 4#64, rb.writeReg w rd
        (if Arm64.ConditionHolds cond rb.pstate then rb.readReg w rn
         else 0xffffffffffffffff#64)) := by
  have hz : rb.readReg w .xzr = 0#64 := by cases w <;> rfl
  dsimp only [evalCondSelectPure]
  rw [hz]
  rfl

end Carbon

end

/-!
## Part 2: `MetaM` Symbolic Execution Engine & Interactive Tactics
-/

@[expose] public meta section

register_option carbon.stepper.symReadSlice : Bool := {
  defValue := false
  descr := "Allow `sym_steps` / `sym_block` auto-loops to apply symbolic-offset sub-slice reads from `ptsTo` / `RODataAtomLoaded` (explicit `sym_step` and `sym_steps!` / `sym_block!` always enable them)."
}

register_option carbon.stepper.symWriteSlice : Bool := {
  defValue := false
  descr := "Allow sym_step / sym_block to apply symbolic-offset writeSlice updates on stores when exact/constant-offset lookup misses."
}

register_option carbon.stepper.autoStepSymCcmp : Bool := {
  defValue := false
  descr := "Allow `sym_steps` / `sym_block` auto-loops to step through symbolic-flag `CCMP`/`CCMN` instructions (explicit `sym_step` and `sym_steps!` / `sym_block!` always step them)."
}

register_option carbon.stepper.stopOnIntraBl : Bool := {
  defValue := false
  descr := "Stop `sym_steps` / `sym_block` before un-relocated intra-atom `BL` instructions so the caller can dispatch via `sym_call`."
}

namespace Carbon

open Lean Meta Elab Tactic
open Arm64 Arm64.Obj Arm64.Process

namespace SymExecImpl

/-! ### 2.1 Curated `SimpTheorems` Sets (Zero Kernel Unfolding Blowup) -/

/-- Pure instruction-evaluator, register-accessor, and width-helper declarations unfolded during
    template evaluation. Deliberately excludes `BitVec` arithmetic (`+`, `-`, `&&&`), `subPState`,
    `addPState`, `logicalPState`, `ConditionHolds`, `leBytes*`, and `word*OfBytesLE`. -/
def evalUnfoldDecls : Array Name := #[
  ``SimdRegs.read, ``SimdRegs.write,
  ``MachineRegs.readGpr, ``MachineRegs.writeGpr,
  ``MachineRegs.readReg64, ``MachineRegs.writeReg64,
  ``MachineRegs.readReg32, ``MachineRegs.writeReg32,
  ``MachineRegs.readReg, ``MachineRegs.writeReg,
  ``MachineRegs.readVReg128, ``MachineRegs.writeVReg128,
  ``MachineRegs.readVReg64, ``MachineRegs.writeVReg64,
  ``MachineRegs.readVReg32, ``MachineRegs.writeVReg32,
  ``MachineRegs.setPState, ``MachineRegs.setFpsr, ``MachineRegs.orFpsr,
  ``evalAddSubNoCarry, ``evalLogicalPure, ``applyOptPState,
  ``evalAdrPure, ``evalAddSubImmPure, ``evalLogicalImmPure, ``evalMoveWidePure,
  ``evalBitfieldPure, ``evalExtrPure, ``evalLogicalShiftPure, ``evalAddSubShiftPure,
  ``evalAddSubExtPure, ``evalAddSubCarryPure,
  ``evalDataProc1Pure, ``evalDataProc2Pure, ``evalDataProc3Pure, ``evalCrc32Pure,
  ``liftSimdResult?, ``liftSimdSatResult?, ``evalFmovGprVecPure?, ``evalFpImmPure?,
  ``evalSimdImmShiftPure?, ``evalSimdInsDupPure?, ``evalSimdThreeSamePure?,
  `Carbon.evalSimdTwoRegMiscPure?, `Carbon.evalSimdAcrossLanesPure?,
  ``Arm64.evalSimdModImmExt,
  ``Arm64.evalSimdImmShiftNonZeroExt, ``Arm64.evalSimdImmShiftNonZeroExtSatFlags,
  ``Arm64.evalSimdThreeSameExt, ``Arm64.evalSimdThreeSameExtSatFlags,
  ``Arm64.evalSimdTwoRegMiscExt, ``Arm64.evalSimdTwoRegMiscExtSatFlags,
  ``evalSimdExtPure?, ``evalSimdDupScalarPure?, ``evalSimdAddpScalarPure,
  `Carbon.evalSimdPermutePure?, `Carbon.evalSimdThreeDiffPure?,
  `Carbon.evalSimdTblPure?, `Carbon.evalSimdPmullPure?,
  `Carbon.evalFpComparePure?, `Carbon.evalAesPure?,
  `Carbon.evalCryptoSha2RegPure?, `Carbon.evalCryptoSha3RegPure?,
  `Carbon.evalCryptoSha512Reg2Pure?, `Carbon.evalCryptoSha512Reg3Pure?,
  `Carbon.evalCryptoSha3FourRegPure?, `Carbon.evalCryptoXarPure?,
  `Carbon.evalSimdFabdScalarPure?, `Carbon.evalSimdIntToFpScalarPure?,
  `Carbon.evalSimdFpToIntScalarPure?, `Carbon.evalSimdFmulElem2sPure?,
  `Carbon.evalSimdFaddpScalarPure?,
  ``Carbon.evalFpDataProc1Pure?, ``Carbon.evalFpDataProc2Pure?,
  ``Carbon.evalFpCondComparePure?, ``Carbon.evalFpCondSelectPure?,
  ``Carbon.evalFpDataProc3Pure?, ``Carbon.evalFpFixedConvPure?,
  ``Carbon.evalFmovGprVecConvPure?, ``Arm64.CondCode.ofBits,
  ``evalPureInstr?,
  ``checkRegSPAlignedPure, ``checkAddrSPAlignedPure, ``checkMemSPAligned, ``checkAtomicAligned,
  ``evalAddrModePure, ``applyAddrWritebackPure,
  ``decodeMemSizedPure, ``encodeMemSizedPure,
  ``decodeSimdSizedPure, ``encodeSimdSizedPure,
  ``simdLdSt1SingleWidth, ``simdLoadRegsPure, ``simdStoreRegsBytes, ``st1SinglePostPayload,
  ``evalMemReadAddr?, ``evalMemReadFinish?, ``evalMemWrite?,
  ``evalMemRmwAddr?, ``casExpectedPure, ``evalMemRmwFinish?, ``evalStxrBytes,
  ``lo12RelocScale?, ``decodeLo12MemWord?,
  ``Arm64.Reg.fromZRBits, ``Arm64.Reg.fromSPBits, ``Arm64.Reg.lr,
  ``Arm64.AddrMode.baseReg, ``Arm64.RegWidth.toBool, ``Arm64.RegWidth.ofBool, ``Arm64.RegWidth.bits,
  ``Arm64.MemWidth.bytes, ``Arm64.MemWidth.ofBits,
  ``Arm64.SimdMemSize.bytes, ``Arm64.SimdMemSize.ofQ,
  ``Arm64.shiftVal, ``Arm64.shift64, ``Arm64.shift32, ``Arm64.extendVal, ``Arm64.evalBitfield,
  ``Arm64.evalAtomicOp,
  ``Arm64.mkLoadStoreInst, ``Arm64.decodeSimdLoadStoreType,
  ``Arm64.validSimdLdSt1Single, ``Arm64.simdLdSt1SingleLaneIdx,
  ``Option.getD, ``Prod.fst, ``Prod.snd
]

/-- Conditional/boolean simp lemmas used during template evaluation. -/
def evalRewriteLemmas : Array Name := #[
  ``Carbon.evalCondComparePure_unpack,
  ``Carbon.evalCondSelectPure_csel, ``Carbon.evalCondSelectPure_csinc,
  ``Carbon.evalCondSelectPure_csneg, ``Carbon.evalCondSelectPure_csinv_gpr,
  ``Carbon.evalCondSelectPure_csinv_sp, ``Carbon.evalCondSelectPure_csinv_xzr,
  ``ite_true, ``ite_false, ``dite_true, ``dite_false,
  ``eq_self, ``ge_iff_le, ``Nat.shiftLeft_eq,
  ``Bool.false_eq_true, ``Bool.true_eq_false,
  ``Bool.and_true, ``Bool.and_false, ``Bool.true_and, ``Bool.false_and,
  ``Bool.or_true, ``Bool.or_false, ``Bool.true_or, ``Bool.false_or,
  ``Bool.not_true, ``Bool.not_false, ``beq_self_eq_true, ``bne_self_eq_false,
  ``bv_shiftLeft_zero, ``bv_shiftLeft_zero', ``bv_ushiftRight_zero, ``bv_ushiftRight_zero',
  ``bv_sshiftRight_zero, ``bv_rotateRight_zero, ``shift64_zero, ``shift32_zero,
  ``bv_zero_or, ``bv_or_zero, ``bv_or_fn_zero_left, ``bv_or_fn_zero_right,
  ``sbfm64_sxtw, ``sbfm64_sxth, ``sbfm64_sxtb,
  ``signExtend64_8_getLsbD_0, ``signExtend64_8_getLsbD_7,
  ``signExtend64_8_getLsbD_31, ``signExtend64_8_getLsbD_63,
  ``signExtend32_8_getLsbD_0, ``signExtend32_8_getLsbD_7, ``signExtend32_8_getLsbD_31,
  ``zeroExtend64_8_getLsbD_0, ``zeroExtend64_8_getLsbD_7,
  ``zeroExtend32_8_getLsbD_0, ``zeroExtend32_8_getLsbD_7,
  ``zeroExtend64_32_getLsbD_0, ``zeroExtend64_32_getLsbD_7, ``zeroExtend64_32_getLsbD_31,
  ``signExtend64_8_msb, ``signExtend32_8_msb,
  ``cons_getD_zero, ``cons_getElem?_zero_getD,
  ``Carbon.evalSimdThreeSameExt_sqdmulh_8h, ``Carbon.evalSimdThreeSameExt_sqrdmulh_8h,
  ``Carbon.evalSimdThreeSameExt_sqdmulh_4s, ``Carbon.evalSimdThreeSameExt_sqrdmulh_4s,
  ``Carbon.anyZipSimdLane_sqdmulh_8h, ``Carbon.anyZipSimdLane_sqrdmulh_8h,
  ``Carbon.anyZipSimdLane_sqdmulh_4s, ``Carbon.anyZipSimdLane_sqrdmulh_4s
]

/-- Algebraic `@[simp]` lemmas used ONLY on modified register fields, branch conditions,
    effective addresses, and read/write byte slices. -/
def valSimpLemmas : Array Name := #[
  ``ite_true, ``ite_false, ``dite_true, ``dite_false,
  ``eq_self, ``ge_iff_le, ``Nat.shiftLeft_eq,
  ``Bool.false_eq_true, ``Bool.true_eq_false,
  ``Bool.and_true, ``Bool.and_false, ``Bool.true_and, ``Bool.false_and,
  ``Bool.or_true, ``Bool.or_false, ``Bool.true_or, ``Bool.false_or,
  ``Bool.not_true, ``Bool.not_false, ``Bool.not_not, ``beq_self_eq_true, ``bne_self_eq_false,
  ``bool_beq_true, ``bool_beq_false,
  ``beq_bne_true, ``zeroExtend64_beq_zero, ``zeroExtend64_bne_zero,
  ``atomAddr_add_zero, ``atomAddr_add_off_add, ``atomAddr_add_off_add4, ``atomAddr_add_off_add8,
  ``pageOf_add_lo12Mask, ``pageOf_add_andOp_lo12, ``pageOf_add_bvAnd_lo12,
  ``bvAdd_pageOf_lo12Mask, ``bvAdd_pageOf_andOp_lo12, ``Carbon.pageOf_add_lo12Of,
  ``Carbon.tlsdesc_le_combine, ``tlsie_le_combine, ``tlsie_le_combine_andOp,
  ``tlsie_le_combine_bvAnd, ``Carbon.length_evalStxrBytes,
  ``resolveTarget_zero, ``ObjLink.LinkPlacement.resolveTarget_zero,
  ``ObjLink.LinkPlacement.targetBase_atom_zero, ``targetBase_sym,
  ``ObjLink.LinkPlacement.callTarget_of_veneerAt_none,
  ``ObjLink.LinkPlacement.callTarget_of_veneerAt_some,
  ``ObjLink.LinkPlacement.callTargetAddend_zero,
  ``ObjLink.LinkPlacement.callTargetAddend_noVeneer,
  ``ObjLink.LinkPlacement.callTargetAddend_veneer,
  ``BitVec.add_zero, ``BitVec.zero_add, ``BitVec.sub_zero, ``BitVec.sub_self,
  ``BitVec.sub_add_cancel, ``BitVec.add_sub_cancel,
  ``bv_sub_add_cancel, ``bv_sub_hadd_cancel, ``hsub_bv_add_cancel, ``bv_add_sub_cancel,
  ``bv_add_zero, ``bv_sub_zero,
  ``bv_zero_or, ``bv_or_zero, ``bv_or_fn_zero_left, ``bv_or_fn_zero_right,
  ``bv_shiftLeft_zero, ``bv_shiftLeft_zero', ``bv_ushiftRight_zero, ``bv_ushiftRight_zero',
  ``bv_sshiftRight_zero, ``bv_rotateRight_zero, ``shift64_zero, ``shift32_zero,
  ``truncate32_zeroExtend64, ``truncate64_zeroExtend128, ``truncate32_zeroExtend128,
  ``truncate32_zeroExtend64_8, ``truncate32_zeroExtend64_16,
  ``zeroExtend64_zeroExtend32_8, ``zeroExtend64_zeroExtend32_16,
  ``truncate32_signExtend64_8, ``truncate32_signExtend64_16,
  ``signExtend64_zeroExtend32_8, ``signExtend64_zeroExtend32_16,
  ``signExtend64_8_getLsbD_0, ``signExtend64_8_getLsbD_7,
  ``signExtend64_8_getLsbD_31, ``signExtend64_8_getLsbD_63,
  ``signExtend32_8_getLsbD_0, ``signExtend32_8_getLsbD_7, ``signExtend32_8_getLsbD_31,
  ``zeroExtend64_8_getLsbD_0, ``zeroExtend64_8_getLsbD_7,
  ``zeroExtend32_8_getLsbD_0, ``zeroExtend32_8_getLsbD_7,
  ``zeroExtend64_32_getLsbD_0, ``zeroExtend64_32_getLsbD_7, ``zeroExtend64_32_getLsbD_31,
  ``signExtend64_8_msb, ``signExtend32_8_msb,
  ``and_bit0_beq_zero_64, ``and_bit0_bne_zero_64,
  ``and_bit0_beq_zero_32, ``and_bit0_bne_zero_32,
  ``signExtend8_and_0x80_beq_zero_64, ``signExtend8_and_0x80_bne_zero_64,
  ``signExtend8_and_0x80_beq_zero_32, ``signExtend8_and_0x80_bne_zero_32,
  ``zeroExtend8_and_0x80_beq_zero_64, ``zeroExtend8_and_0x80_bne_zero_64,
  ``zeroExtend8_and_0x80_beq_zero_32, ``zeroExtend8_and_0x80_bne_zero_32,
  ``truncate32_and_0x80_rep, ``truncate32_and_0x80_lit,
  ``truncate32_and_0x1_rep, ``truncate32_and_0x1_lit,
  ``zeroExtend64_and_mask8_8, ``zeroExtend64_and_mask16_8, ``zeroExtend64_and_mask32_8,
  ``zeroExtend64_and_mask16_16, ``zeroExtend64_and_mask32_16, ``zeroExtend64_and_mask32_32,
  ``bv64_and_allOnes_lit, ``truncate32_and_mask32,
  ``sbfm64_sxtw, ``sbfm64_sxth, ``sbfm64_sxtb,
  ``cons_getD_zero, ``cons_getElem?_zero_getD, ``readSlice_zero_cons_one,
  ``Carbon.word16OfBytesLE_leBytes16, ``Carbon.word32OfBytesLE_leBytes32,
  ``Carbon.word64OfBytesLE_leBytes64, ``Carbon.word128OfBytesLE_leBytes128,
  ``Carbon.length_leBytes16, ``Carbon.length_leBytes32,
  ``Carbon.length_leBytes64, ``Carbon.length_leBytes128,
  ``word16OfBytesLE_append_assoc, ``word32OfBytesLE_append_assoc,
  ``word64OfBytesLE_append_assoc, ``word128OfBytesLE_append_assoc,
  ``word16OfBytesLE_append_leBytes16_zero, ``word16OfBytesLE_append_leBytes16_two,
  ``word32OfBytesLE_append_leBytes32_zero, ``word32OfBytesLE_append_leBytes32_four,
  ``word64OfBytesLE_append_leBytes64_zero, ``word64OfBytesLE_append_leBytes64_eight,
  ``word128OfBytesLE_append_leBytes128_zero, ``word128OfBytesLE_append_leBytes128_sixteen,
  ``word128OfBytesLE_leBytes64_append_leBytes64, ``word128OfBytesLE_leBytes64_append_leBytes64_append,
  ``readSlice_zero_leBytes16, ``readSlice_zero_leBytes16_append,
  ``readSlice_zero_leBytes32, ``readSlice_zero_leBytes32_append,
  ``readSlice_zero_leBytes64, ``readSlice_zero_leBytes64_append,
  ``readSlice_zero_leBytes128, ``readSlice_zero_leBytes128_append,
  ``readSlice_zero_leBytes128_eight, ``readSlice_eight_leBytes128_eight,
  ``getD_replicate_zero, ``getElem?_replicate_zero_getD,
  ``word16OfBytesLE_replicate_zero, ``word32OfBytesLE_replicate_zero,
  ``word64OfBytesLE_replicate_zero, ``word128OfBytesLE_replicate_zero,
  ``readSlice_replicate_zero,
  ``List.length_cons, ``List.length_nil, ``List.length_append, ``List.length_replicate,
  ``List.nil_append, ``List.append_nil,
  ``conditionHolds_AL, ``conditionHolds_NV,
  ``conditionHolds_EQ_subPState, ``conditionHolds_NE_subPState,
  ``conditionHolds_CS_subPState, ``conditionHolds_CC_subPState,
  ``conditionHolds_HI_subPState, ``conditionHolds_LS_subPState,
  ``conditionHolds_GE_subPState, ``conditionHolds_LT_subPState,
  ``conditionHolds_GT_subPState, ``conditionHolds_LE_subPState,
  ``conditionHolds_MI_subPState, ``conditionHolds_PL_subPState,
  ``conditionHolds_EQ_addPState, ``conditionHolds_NE_addPState,
  ``conditionHolds_CS_addPState, ``conditionHolds_CC_addPState,
  ``conditionHolds_MI_addPState, ``conditionHolds_PL_addPState,
  ``conditionHolds_EQ_logicalPState, ``conditionHolds_NE_logicalPState,
  ``conditionHolds_MI_logicalPState, ``conditionHolds_PL_logicalPState,
  ``conditionHolds_CS_logicalPState, ``conditionHolds_CC_logicalPState,
  ``conditionHolds_VS_logicalPState, ``conditionHolds_VC_logicalPState,
  ``conditionHolds_HI_logicalPState, ``conditionHolds_LS_logicalPState,
  ``conditionHolds_GE_logicalPState, ``conditionHolds_LT_logicalPState,
  ``addPState_n, ``addPState_z, ``subPState_n, ``subPState_z, ``subPState_c,
  ``logicalPState_n, ``logicalPState_z, ``logicalPState_c, ``logicalPState_v,
  ``truncate32_ite_one_zero_64, ``zeroExtend64_ite_one_zero_32,
  ``setWidth32_ite_one_zero_64, ``setWidth64_ite_one_zero_32,
  ``beq_zero_ite_one_zero_64, ``bne_zero_ite_one_zero_64,
  ``beq_zero_ite_one_zero_32, ``bne_zero_ite_one_zero_32,
  ``bv64_add_one_beq_zero_eq_false,
  ``Carbon.narrowSimdLanes_xtn_8b, ``Carbon.narrowSimdLanes_xtn2_16b,
  ``Carbon.narrowSimdLanes_xtn_4h, ``Carbon.narrowSimdLanes_xtn2_8h,
  ``Carbon.narrowSimdLanes_xtn_2s, ``Carbon.narrowSimdLanes_xtn2_4s,
  ``Carbon.narrowSimdLanes_shrn_8b, ``Carbon.narrowSimdLanes_shrn2_16b,
  ``Carbon.narrowSimdLanes_shrn_4h, ``Carbon.narrowSimdLanes_shrn2_8h,
  ``Carbon.narrowSimdLanes_shrn_2s, ``Carbon.narrowSimdLanes_shrn2_4s,
  ``Carbon.zipSimdLanes_usra_16b, ``Carbon.zipSimdLanes_usra_8h,
  ``Carbon.zipSimdLanes_usra_4s, ``Carbon.zipSimdLanes_usra_2d,
  ``Carbon.zipSimdLanes_ssra_16b, ``Carbon.zipSimdLanes_ssra_8h,
  ``Carbon.zipSimdLanes_ssra_4s, ``Carbon.zipSimdLanes_ssra_2d,
  ``Carbon.zipSimdLanes_sshr_16b, ``Carbon.zipSimdLanes_sshr_8h,
  ``Carbon.zipSimdLanes_sshr_4s, ``Carbon.zipSimdLanes_sshr_2d,
  ``Carbon.zipSimdLanes_mul_16b, ``Carbon.zipSimdLanes_mul_8h, ``Carbon.zipSimdLanes_mul_4s,
  ``Carbon.zipSimdLanes_mla_16b, ``Carbon.zipSimdLanes_mla_8h, ``Carbon.zipSimdLanes_mla_4s,
  ``Carbon.zipSimdLanes_mls_16b, ``Carbon.zipSimdLanes_mls_8h, ``Carbon.zipSimdLanes_mls_4s,
  ``Carbon.zipSimdLanes_sqdmulh_8h, ``Carbon.zipSimdLanes_sqrdmulh_8h,
  ``Carbon.zipSimdLanes_sqdmulh_4s, ``Carbon.zipSimdLanes_sqrdmulh_4s,
  ``Carbon.anyZipSimdLane_sqdmulh_8h, ``Carbon.anyZipSimdLane_sqrdmulh_8h,
  ``Carbon.anyZipSimdLane_sqdmulh_4s, ``Carbon.anyZipSimdLane_sqrdmulh_4s
]

@[inline] def isDeepSliceMode : MetaM Bool := do
  return (← getOptions).getBool `carbon.stepper.deepSlice false

@[inline] def withDeepSliceMode {α : Type} (k : MetaM α) : MetaM α :=
  withOptions (fun o => o.setBool `carbon.stepper.deepSlice true) k

def buildEvalSimpCtx : MetaM Simp.Context := do
  let env ← getEnv
  let deep ← isDeepSliceMode
  let mut thms : SimpTheorems := {}
  for nm in evalUnfoldDecls do
    if env.contains nm then
      thms := thms.addDeclToUnfoldCore nm
  for nm in evalRewriteLemmas do
    if env.contains nm then
      thms ← thms.addConst nm
  if deep then
    for nm in #[``decide_true, ``decide_false, ``Carbon.bitfieldOp_beq_self] do
      if env.contains nm then
        thms ← thms.addConst nm
  let cfg : Simp.Config := {
    zetaDelta := false
    proj := true
    iota := true
    beta := true
    zeta := true
    decide := false
  }
  Simp.mkContext cfg #[thms] {}

/-- Incorporate local `Bool` equalities/negations (`h : c = true`, `h : c = false`,
    `h : ¬ (c = true)`, `h : c ≠ true`, etc.) and `LinkPlacement.veneerAt` equalities into `thms`. -/
def addLocalBoolAndVeneerHyps (thms0 : SimpTheorems) : MetaM (SimpTheorems × Bool) := do
  let mut thms := thms0
  let mut hasVeneerEq := false
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      let ty := (← instantiateMVars decl.type).cleanupAnnotations
      if ty.isAppOfArity ``Eq 3 then
        let eqTy := (ty.getArg! 0).cleanupAnnotations
        let lhs := (ty.getArg! 1).cleanupAnnotations
        let rhs := (ty.getArg! 2).cleanupAnnotations
        if eqTy.isConstOf ``Bool &&
           (rhs.isConstOf ``Bool.true || rhs.isConstOf ``Bool.false || !lhs.isFVar) &&
           !rhs.containsFVar decl.fvarId then
          try thms ← thms.add (.fvar decl.fvarId) #[] decl.toExpr catch _ => Pure.pure ()
          if lhs.isAppOfArity ``not 1 then
            let inner := lhs.getArg! 0
            if rhs.isConstOf ``Bool.true then
              let prf := mkApp2 (mkConst ``bool_eq_false_of_bnot_eq_true) inner decl.toExpr
              try thms ← thms.add (.other (Name.num `_lctx_bt decl.index)) #[] prf catch _ => Pure.pure ()
            else if rhs.isConstOf ``Bool.false then
              let prf := mkApp2 (mkConst ``bool_eq_true_of_bnot_eq_false) inner decl.toExpr
              try thms ← thms.add (.other (Name.num `_lctx_bf decl.index)) #[] prf catch _ => Pure.pure ()
        else if lhs.isAppOfArity ``ObjLink.LinkPlacement.veneerAt 3 then
          hasVeneerEq := true
          try thms ← thms.add (.fvar decl.fvarId) #[] decl.toExpr catch _ => Pure.pure ()
      else if ty.isAppOfArity ``Not 1 then
        let inner := (ty.getArg! 0).cleanupAnnotations
        if inner.isAppOfArity ``Eq 3 && (inner.getArg! 0).cleanupAnnotations.isConstOf ``Bool then
          let lhs := (inner.getArg! 1).cleanupAnnotations
          let rhs := (inner.getArg! 2).cleanupAnnotations
          if rhs.isConstOf ``Bool.true && !lhs.containsFVar decl.fvarId then
            let prf := mkApp2 (mkConst ``bool_eq_false_of_not_eq_true) lhs decl.toExpr
            try thms ← thms.add (.other (Name.num `_lctx_nt decl.index)) #[] prf catch _ => Pure.pure ()
            if lhs.isAppOfArity ``not 1 then
              let prf2 := mkApp2 (mkConst ``bool_eq_true_of_bnot_eq_false) (lhs.getArg! 0) prf
              try thms ← thms.add (.other (Name.num `_lctx_nt2 decl.index)) #[] prf2 catch _ => Pure.pure ()
          else if rhs.isConstOf ``Bool.false && !lhs.containsFVar decl.fvarId then
            let prf := mkApp2 (mkConst ``bool_eq_true_of_not_eq_false) lhs decl.toExpr
            try thms ← thms.add (.other (Name.num `_lctx_nf decl.index)) #[] prf catch _ => Pure.pure ()
            if lhs.isAppOfArity ``not 1 then
              let prf2 := mkApp2 (mkConst ``bool_eq_false_of_bnot_eq_true) (lhs.getArg! 0) prf
              try thms ← thms.add (.other (Name.num `_lctx_nf2 decl.index)) #[] prf2 catch _ => Pure.pure ()
      else if ty.isAppOfArity ``Ne 3 && (ty.getArg! 0).cleanupAnnotations.isConstOf ``Bool then
        let lhs := (ty.getArg! 1).cleanupAnnotations
        let rhs := (ty.getArg! 2).cleanupAnnotations
        if rhs.isConstOf ``Bool.true && !lhs.containsFVar decl.fvarId then
          let prf := mkApp2 (mkConst ``bool_eq_false_of_ne_true) lhs decl.toExpr
          try thms ← thms.add (.other (Name.num `_lctx_net decl.index)) #[] prf catch _ => Pure.pure ()
        else if rhs.isConstOf ``Bool.false && !lhs.containsFVar decl.fvarId then
          let prf := mkApp2 (mkConst ``bool_eq_true_of_ne_false) lhs decl.toExpr
          try thms ← thms.add (.other (Name.num `_lctx_nef decl.index)) #[] prf catch _ => Pure.pure ()
  return (thms, hasVeneerEq)

/-- Build the per-goal algebraic value-simplification context, incorporating local `Bool`
    equalities/negations and `LinkPlacement` equality hypotheses. -/
def buildValSimpCtx (unfoldCondHolds : Bool := false) : MetaM Simp.Context := do
  let env ← getEnv
  let deep ← isDeepSliceMode
  let mut thms : SimpTheorems := {}
  if unfoldCondHolds && env.contains ``Arm64.ConditionHolds then
    thms := thms.addDeclToUnfoldCore ``Arm64.ConditionHolds
  for nm in valSimpLemmas do
    if env.contains nm then
      thms ← thms.addConst nm
  if deep then
    for nm in #[``decide_true, ``decide_false, ``Carbon.bitfieldOp_beq_self] do
      if env.contains nm then
        thms ← thms.addConst nm
  let (thms', hasVeneerEq) ← addLocalBoolAndVeneerHyps thms
  thms := thms'
  if hasVeneerEq then
    for nm in #[``ObjLink.LinkPlacement.callTarget, ``ObjLink.LinkPlacement.callTargetAddend, ``Option.getD] do
      if env.contains nm then
        thms := thms.addDeclToUnfoldCore nm
  let cfg : Simp.Config := {
    zetaDelta := false
    proj := true
    iota := true
    beta := true
    zeta := true
    decide := false
  }
  Simp.mkContext cfg #[thms] {}

/-- Run `Lean.Meta.simp` with default ground simprocs (`Nat`/`BitVec` literal folding) and return
    `(e', hEq : e = e')`. -/
def runSimpWith (e : Expr) (ctx : Simp.Context) : MetaM (Expr × Expr) := do
  let simprocs ← Simp.getSimprocs
  let (res, _) ← Lean.Meta.simp e ctx #[simprocs]
  let prf ← res.getProof
  return (res.expr, prf)

/-- Run `Lean.Meta.simp` and return `(res.expr, res.proof?)` (`none` iff `Simp` used purely
    definitional reductions with zero simproc/lemma proof terms, so `Eq.refl` is exact). -/
def runSimpWithDefEqOpt (e : Expr) (ctx : Simp.Context) : MetaM (Expr × Option Expr) := do
  let simprocs ← Simp.getSimprocs
  let (res, _) ← Lean.Meta.simp e ctx #[simprocs]
  return (res.expr, res.proof?)

/-- Canonicalize closed 64-bit two's-complement negative offsets `base + (2^64 - k)#64`
    (`1 ≤ k ≤ 65536`, e.g. from pre/post-indexed `STP`/`LDP`/`STR`/`LDR` writebacks)
    into `base - k#64` so `sym_stack_free` and `BitVec.sub_add_cancel` match directly. -/
partial def canonNegAddBv64 (e : Expr) : MetaM (Expr × Option Expr) := do
  if let some (lhs, rhs) := SepTacImpl.asBv64Add? e then
    let (lhs', hLhs?) ← canonNegAddBv64 lhs
    let (rhs', hRhs?) ← canonNegAddBv64 rhs
    let mut curExpr := e
    let mut curPrf? : Option Expr := none
    if hLhs?.isSome || hRhs?.isSome then
      let addFn := e.cleanupAnnotations.appFn!.appFn!
      let rebuilt := mkApp2 addFn lhs' rhs'
      let h1 ← match hLhs? with
        | some hl => mkCongrArg addFn hl
        | none => mkEqRefl (mkApp addFn lhs)
      let h2 ← match hRhs? with
        | some hr => mkCongr h1 hr
        | none => mkCongrFun h1 rhs
      curExpr := rebuilt
      curPrf? := some h2
    if (SepTacImpl.asBv64OfNatArg? lhs').isNone then
      if let some nE := SepTacImpl.asBv64OfNatArg? rhs' then
        if let some immVal := SepTacImpl.asNatLitVal? nE then
          if immVal >= 2 ^ 64 - 65536 && immVal < 2 ^ 64 then
            let k := 2 ^ 64 - immVal
            let kNat := mkNatLit k
            let kBv := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) kNat
            let outExpr ← mkAppM ``HSub.hSub #[lhs', kBv]
            let zeroCheck ← mkEq
              (← mkAppM ``BEq.beq #[← mkAppM ``HAdd.hAdd #[rhs', kBv],
                mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit 0)])
              (mkConst ``Bool.true)
            let hZero ← mkExpectedTypeHint
              (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true))
              zeroCheck
            let hNeg ← mkExpectedTypeHint
              (mkApp4 (mkConst ``bv64_add_negImm_eq_sub) lhs' rhs' kNat hZero)
              (← mkEq curExpr outExpr)
            let hTotal ← match curPrf? with
              | none => Pure.pure hNeg
              | some hp => mkEqTrans hp hNeg
            return (outExpr, some hTotal)
    return (curExpr, curPrf?)
  match e with
  | .app f a =>
    if !f.hasFVar && !a.hasFVar && !f.hasMVar && !a.hasMVar then
      return (e, none)
    let (f', hf?) ← canonNegAddBv64 f
    let (a', ha?) ← canonNegAddBv64 a
    match hf?, ha? with
    | none, none => return (e, none)
    | some hf, none => return (.app f' a, some (← mkCongrFun hf a))
    | none, some ha => return (.app f a', some (← mkCongrArg f ha))
    | some hf, some ha => return (.app f' a', some (← mkCongr hf ha))
  | _ => return (e, none)

def hasNegBv64ImmSubterm (e : Expr) : Bool :=
  (e.find? fun sub =>
    match SepTacImpl.asBv64OfNatArg? sub with
    | some nE =>
      match SepTacImpl.asNatLitVal? nE with
      | some v => v >= 2 ^ 64 - 65536 && v < 2 ^ 64
      | none => false
    | none => false).isSome

/-- Simplify a single scalar/value expression (`BitVec`, `Bool`, `PState`, `List (BitVec 8)`). -/
def simpValExpr (e : Expr) : MetaM (Expr × Expr) := do
  let hasConcretePState := (e.find? fun sub => sub.isConstOf ``Arm64.PState.mk).isSome
  let ctx ← buildValSimpCtx (unfoldCondHolds := hasConcretePState)
  let (e1, h1) ← runSimpWith e ctx
  if !hasNegBv64ImmSubterm e1 then
    return (e1, h1)
  let (e2, h2?) ← canonNegAddBv64 e1
  match h2? with
  | none => return (e1, h1)
  | some h2 =>
    let h12 ← mkEqTrans h1 h2
    let (e3, h3) ← runSimpWith e2 ctx
    return (e3, ← mkEqTrans h12 h3)

/-! ### 2.2 `O(1)` Flat `MachineRegs.mk` & `SimdRegs.mk` Constructor Normalization -/

def machineRegsProjNames : Array Name := #[
  ``MachineRegs.x0,  ``MachineRegs.x1,  ``MachineRegs.x2,  ``MachineRegs.x3,
  ``MachineRegs.x4,  ``MachineRegs.x5,  ``MachineRegs.x6,  ``MachineRegs.x7,
  ``MachineRegs.x8,  ``MachineRegs.x9,  ``MachineRegs.x10, ``MachineRegs.x11,
  ``MachineRegs.x12, ``MachineRegs.x13, ``MachineRegs.x14, ``MachineRegs.x15,
  ``MachineRegs.x16, ``MachineRegs.x17, ``MachineRegs.x18, ``MachineRegs.x19,
  ``MachineRegs.x20, ``MachineRegs.x21, ``MachineRegs.x22, ``MachineRegs.x23,
  ``MachineRegs.x24, ``MachineRegs.x25, ``MachineRegs.x26, ``MachineRegs.x27,
  ``MachineRegs.x28, ``MachineRegs.x29, ``MachineRegs.x30,
  ``MachineRegs.sp,  ``MachineRegs.pstate, ``MachineRegs.fpsr
]

def simdRegsProjNames : Array Name := #[
  ``SimdRegs.v0,  ``SimdRegs.v1,  ``SimdRegs.v2,  ``SimdRegs.v3,
  ``SimdRegs.v4,  ``SimdRegs.v5,  ``SimdRegs.v6,  ``SimdRegs.v7,
  ``SimdRegs.v8,  ``SimdRegs.v9,  ``SimdRegs.v10, ``SimdRegs.v11,
  ``SimdRegs.v12, ``SimdRegs.v13, ``SimdRegs.v14, ``SimdRegs.v15,
  ``SimdRegs.v16, ``SimdRegs.v17, ``SimdRegs.v18, ``SimdRegs.v19,
  ``SimdRegs.v20, ``SimdRegs.v21, ``SimdRegs.v22, ``SimdRegs.v23,
  ``SimdRegs.v24, ``SimdRegs.v25, ``SimdRegs.v26, ``SimdRegs.v27,
  ``SimdRegs.v28, ``SimdRegs.v29, ``SimdRegs.v30, ``SimdRegs.v31
]

def bv64Type : Expr := mkApp (mkConst ``BitVec) (mkNatLit 64)
def bv32Type : Expr := mkApp (mkConst ``BitVec) (mkNatLit 32)
def bv128Type : Expr := mkApp (mkConst ``BitVec) (mkNatLit 128)
def pstateType : Expr := mkConst ``Arm64.PState

def mkSimdRegsMk (sv : Array Expr) : Expr :=
  mkAppN (mkConst ``SimdRegs.mk) sv

def mkMachineRegsMk (fields34 : Array Expr) (simdExpr : Expr) : Expr :=
  mkApp (mkAppN (mkConst ``MachineRegs.mk) fields34) simdExpr

/-- Decompose `srExpr : SimdRegs` into its 32 `BitVec 128` fields (`O(1)` if already `SimdRegs.mk`,
    or 32 projection terms otherwise; in both cases `SimdRegs.mk sv = srExpr` is `rfl` by structure eta). -/
def extractSimdFields (srExpr : Expr) : Array Expr :=
  let c := srExpr.cleanupAnnotations
  if c.isAppOfArity ``SimdRegs.mk 32 then
    c.getAppArgs
  else
    simdRegsProjNames.map fun nm => mkApp (mkConst nm) srExpr

/-- Decompose `rbExpr : MachineRegs` into `(fields34, simdFields32)` (`O(1)` if already `MachineRegs.mk`).
    By Lean 4 kernel structure eta, `MachineRegs.mk fields34 (SimdRegs.mk simdFields32)` is
    judgmentally equal (`Eq.refl`) to `rbExpr` without unfolding any field expression. -/
def extractMachineRegsFields (rbExpr : Expr) : Array Expr × Array Expr :=
  let c := rbExpr.cleanupAnnotations
  if c.isAppOfArity ``MachineRegs.mk 35 then
    let args := c.getAppArgs
    (args.extract 0 34, extractSimdFields args[34]!)
  else
    let f34 := machineRegsProjNames.map fun nm => mkApp (mkConst nm) rbExpr
    let sr := mkApp (mkConst ``MachineRegs.simd) rbExpr
    (f34, extractSimdFields sr)

def getMachineRegsSp (a34 : Array Expr) (rbExpr : Expr) : Expr :=
  if h : 31 < a34.size then a34[31] else mkApp (mkConst ``MachineRegs.sp) rbExpr

def getMachineRegsX30 (a34 : Array Expr) (rbExpr : Expr) : Expr :=
  if h : 30 < a34.size then a34[30] else mkApp (mkConst ``MachineRegs.x30) rbExpr

/-- Peel known `MachineRegs` update wrappers (`writeReg64`, `writeReg`, `setPState`, etc.) to find
    the underlying base `MachineRegs` subexpression. -/
partial def peelBaseMachineRegs (e : Expr) : Expr :=
  let c := e.cleanupAnnotations
  let fn := c.getAppFn
  if let some nm := fn.constName? then
    let args := c.getAppArgs
    if (nm == ``MachineRegs.writeReg64 || nm == ``MachineRegs.writeReg32 ||
        nm == ``MachineRegs.writeGpr || nm == ``MachineRegs.writeVReg128 ||
        nm == ``MachineRegs.writeVReg64 || nm == ``MachineRegs.writeVReg32) && args.size == 3 then
      peelBaseMachineRegs args[0]!
    else if nm == ``MachineRegs.writeReg && args.size == 4 then
      peelBaseMachineRegs args[0]!
    else if (nm == ``MachineRegs.setPState || nm == ``MachineRegs.setFpsr ||
             nm == ``MachineRegs.orFpsr || nm == ``applyOptPState ||
             nm == ``applyAddrWritebackPure) && args.size == 2 then
      peelBaseMachineRegs args[0]!
    else
      e
  else
    e

/-- Introduce 66 fresh local template `fvar`s (`r0..r33` + `v0..v31`) representing an arbitrary
    flat `MachineRegs.mk` bank so evaluator `Simp` runs in `O(1)` per untouched register. -/
def withTemplateMachineRegs {α : Type} [Inhabited α] (k : Array Expr → Expr → MetaM α) : MetaM α := do
  let mut declSpecs : Array (Name × (Array Expr → MetaM Expr)) := #[]
  for i in [0 : 31] do
    let nm := Name.mkSimple s!"_rx{i}"
    declSpecs := declSpecs.push (nm, fun _ => Pure.pure bv64Type)
  declSpecs := declSpecs.push (`_rsp, fun _ => Pure.pure bv64Type)
  declSpecs := declSpecs.push (`_rpstate, fun _ => Pure.pure pstateType)
  declSpecs := declSpecs.push (`_rfpsr, fun _ => Pure.pure bv32Type)
  for j in [0 : 32] do
    let nm := Name.mkSimple s!"_rv{j}"
    declSpecs := declSpecs.push (nm, fun _ => Pure.pure bv128Type)
  withLocalDeclsD declSpecs fun xs => do
    let f34 := xs.extract 0 34
    let sv32 := xs.extract 34 66
    let tmplRb := mkMachineRegsMk f34 (mkSimdRegsMk sv32)
    k xs tmplRb

/-- Fold congruence proofs across `fn arg_0 ... arg_{n-1}` touching ONLY indices where `argEqs[i]` is `some`. -/
def mkSparseCongr (fn : Expr) (origArgs : Array Expr)
    (updates : Array (Option (Expr × Expr))) : MetaM (Expr × Option Expr) := do
  let mut curL := fn
  let mut curR := fn
  let mut curEq? : Option Expr := none
  for i in [0 : origArgs.size] do
    let aOrig := origArgs[i]!
    match curEq?, updates[i]! with
    | none, none =>
      curL := mkApp curL aOrig
      curR := mkApp curR aOrig
    | none, some (aNew, hArg) =>
      let hStep ← mkCongrArg curL hArg
      curL := mkApp curL aOrig
      curR := mkApp curR aNew
      curEq? := some hStep
    | some hFn, none =>
      let hStep ← mkCongrFun hFn aOrig
      curL := mkApp curL aOrig
      curR := mkApp curR aOrig
      curEq? := some hStep
    | some hFn, some (aNew, hArg) =>
      let hStep ← mkCongr hFn hArg
      curL := mkApp curL aOrig
      curR := mkApp curR aNew
      curEq? := some hStep
  return (curR, curEq?)

def simdRegsCongrNames : Array Name := #[
  ``SimdRegs.congr_v0,  ``SimdRegs.congr_v1,  ``SimdRegs.congr_v2,  ``SimdRegs.congr_v3,
  ``SimdRegs.congr_v4,  ``SimdRegs.congr_v5,  ``SimdRegs.congr_v6,  ``SimdRegs.congr_v7,
  ``SimdRegs.congr_v8,  ``SimdRegs.congr_v9,  ``SimdRegs.congr_v10, ``SimdRegs.congr_v11,
  ``SimdRegs.congr_v12, ``SimdRegs.congr_v13, ``SimdRegs.congr_v14, ``SimdRegs.congr_v15,
  ``SimdRegs.congr_v16, ``SimdRegs.congr_v17, ``SimdRegs.congr_v18, ``SimdRegs.congr_v19,
  ``SimdRegs.congr_v20, ``SimdRegs.congr_v21, ``SimdRegs.congr_v22, ``SimdRegs.congr_v23,
  ``SimdRegs.congr_v24, ``SimdRegs.congr_v25, ``SimdRegs.congr_v26, ``SimdRegs.congr_v27,
  ``SimdRegs.congr_v28, ``SimdRegs.congr_v29, ``SimdRegs.congr_v30, ``SimdRegs.congr_v31
]

def machineRegsCongrNames : Array Name := #[
  ``MachineRegs.congr_x0,  ``MachineRegs.congr_x1,  ``MachineRegs.congr_x2,  ``MachineRegs.congr_x3,
  ``MachineRegs.congr_x4,  ``MachineRegs.congr_x5,  ``MachineRegs.congr_x6,  ``MachineRegs.congr_x7,
  ``MachineRegs.congr_x8,  ``MachineRegs.congr_x9,  ``MachineRegs.congr_x10, ``MachineRegs.congr_x11,
  ``MachineRegs.congr_x12, ``MachineRegs.congr_x13, ``MachineRegs.congr_x14, ``MachineRegs.congr_x15,
  ``MachineRegs.congr_x16, ``MachineRegs.congr_x17, ``MachineRegs.congr_x18, ``MachineRegs.congr_x19,
  ``MachineRegs.congr_x20, ``MachineRegs.congr_x21, ``MachineRegs.congr_x22, ``MachineRegs.congr_x23,
  ``MachineRegs.congr_x24, ``MachineRegs.congr_x25, ``MachineRegs.congr_x26, ``MachineRegs.congr_x27,
  ``MachineRegs.congr_x28, ``MachineRegs.congr_x29, ``MachineRegs.congr_x30,
  ``MachineRegs.congr_sp,  ``MachineRegs.congr_pstate, ``MachineRegs.congr_fpsr,
  ``MachineRegs.congr_simd
]

def machineRegsFieldType (idx : Nat) : Expr :=
  if idx < 32 then bv64Type
  else if idx == 32 then pstateType
  else if idx == 33 then bv32Type
  else mkConst ``SimdRegs

/-- Given `rbMid = MachineRegs.mk m34 (SimdRegs.mk sm32)` instantiated from template evaluation
    (where `changedMask66[k] = true` iff field `k` differed from template variable `xs[k]`),
    run `simpValExpr` ONLY on changed fields and build a flat `congr_*` / `mk_congr` proof. -/
def simpChangedRegsFields (m34 : Array Expr) (sm32 : Array Expr)
    (changed66 : Array Bool) : MetaM (Expr × Option Expr) := do
  let mut simdChg : Array (Nat × Expr × Expr) := #[]
  let mut simdUpdates : Array (Option (Expr × Expr)) := Array.mkEmpty 32
  for j in [0 : 32] do
    if changed66[34 + j]! then
      let (v', hv) ← simpValExpr sm32[j]!
      if v' == sm32[j]! then
        simdUpdates := simdUpdates.push none
      else
        simdChg := simdChg.push (j, v', hv)
        simdUpdates := simdUpdates.push (some (v', hv))
    else
      simdUpdates := simdUpdates.push none
  let (simdNorm, hSimd?) :=
    if simdChg.isEmpty then
      (mkSimdRegsMk sm32, none)
    else if simdChg.size == 1 then
      let (j, v', hv) := simdChg[0]!
      (mkSimdRegsMk (sm32.set! j v'),
       some (mkAppN (mkConst simdRegsCongrNames[j]!) (sm32 ++ #[v', hv])))
    else Id.run do
      let mut smNew : Array Expr := Array.mkEmpty 32
      let mut smPrfs : Array Expr := Array.mkEmpty 32
      for j in [0 : 32] do
        match simdUpdates[j]! with
        | none =>
          smNew := smNew.push sm32[j]!
          smPrfs := smPrfs.push (mkApp2 (mkConst ``Eq.refl [Level.one]) bv128Type sm32[j]!)
        | some (v', hv) =>
          smNew := smNew.push v'
          smPrfs := smPrfs.push hv
      (mkSimdRegsMk smNew, some (mkAppN (mkConst ``SimdRegs.mk_congr) (sm32 ++ smNew ++ smPrfs)))
  let mut regChg : Array (Nat × Expr × Expr) := #[]
  let mut regUpdates : Array (Option (Expr × Expr)) := Array.mkEmpty 35
  for i in [0 : 34] do
    if changed66[i]! then
      let (f', hf) ← simpValExpr m34[i]!
      if f' == m34[i]! then
        regUpdates := regUpdates.push none
      else
        regChg := regChg.push (i, f', hf)
        regUpdates := regUpdates.push (some (f', hf))
    else
      regUpdates := regUpdates.push none
  match hSimd? with
  | none => regUpdates := regUpdates.push none
  | some hs =>
    regChg := regChg.push (34, simdNorm, hs)
    regUpdates := regUpdates.push (some (simdNorm, hs))
  let orig35 := m34.push (mkSimdRegsMk sm32)
  if regChg.isEmpty then
    return (mkMachineRegsMk m34 simdNorm, none)
  else if regChg.size == 1 then
    let (idx, f', hf) := regChg[0]!
    let new35 := orig35.set! idx f'
    return (mkMachineRegsMk (new35.extract 0 34) new35[34]!,
      some (mkAppN (mkConst machineRegsCongrNames[idx]!) (orig35 ++ #[f', hf])))
  else
    let mut new35 : Array Expr := Array.mkEmpty 35
    let mut prfs35 : Array Expr := Array.mkEmpty 35
    for i in [0 : 35] do
      match regUpdates[i]! with
      | none =>
        new35 := new35.push orig35[i]!
        prfs35 := prfs35.push (mkApp2 (mkConst ``Eq.refl [Level.one]) (machineRegsFieldType i) orig35[i]!)
      | some (f', hf) =>
        new35 := new35.push f'
        prfs35 := prfs35.push hf
    return (mkMachineRegsMk (new35.extract 0 34) new35[34]!,
      some (mkAppN (mkConst ``MachineRegs.mk_congr) (orig35 ++ new35 ++ prfs35)))

/-- Pure fast pass reducing `MachineRegs` and `SimdRegs` projections applied directly to
    `MachineRegs.mk` / `SimdRegs.mk` constructors in `O(1)`. -/
partial def reduceCtorRegProjs (e : Expr) : Expr :=
  match e with
  | .mdata m inner =>
    let inner' := reduceCtorRegProjs inner
    if inner' == inner then e else .mdata m inner'
  | .proj tn idx s =>
    let s' := reduceCtorRegProjs s
    let sc := s'.cleanupAnnotations
    if tn == ``MachineRegs && sc.isAppOfArity ``MachineRegs.mk 35 && idx < 35 then
      sc.getAppArgs[idx]!
    else if tn == ``SimdRegs && sc.isAppOfArity ``SimdRegs.mk 32 && idx < 32 then
      sc.getAppArgs[idx]!
    else if s' == s then e else .proj tn idx s'
  | .app f a =>
    let f' := reduceCtorRegProjs f
    let a' := reduceCtorRegProjs a
    let e' := if f' == f && a' == a then e else .app f' a'
    let ec := e'.cleanupAnnotations
    if ec.getAppNumArgs == 1 then
      if let some fnNm := ec.getAppFn.constName? then
        let arg0 := (ec.getArg! 0).cleanupAnnotations
        if arg0.isAppOfArity ``MachineRegs.mk 35 then
          if fnNm == ``MachineRegs.simd then
            arg0.getAppArgs[34]!
          else match machineRegsProjNames.findIdx? (· == fnNm) with
            | some idx => arg0.getAppArgs[idx]!
            | none => e'
        else if arg0.isAppOfArity ``SimdRegs.mk 32 then
          match simdRegsProjNames.findIdx? (· == fnNm) with
          | some idx => arg0.getAppArgs[idx]!
          | none => e'
        else e'
      else e'
    else e'
  | .lam nm d b bi =>
    let d' := reduceCtorRegProjs d
    let b' := reduceCtorRegProjs b
    if d' == d && b' == b then e else .lam nm d' b' bi
  | .forallE nm d b bi =>
    let d' := reduceCtorRegProjs d
    let b' := reduceCtorRegProjs b
    if d' == d && b' == b then e else .forallE nm d' b' bi
  | _ => e

/-- Monadic extension of `reduceCtorRegProjs` that also unfolds local `let`-bound `fvar`s and
    reducible (`@[expose] abbrev`) register bank definitions under projections. -/
partial def reduceCtorRegProjsM (e : Expr) : MetaM Expr := do
  let unfoldRegStructArg? (arg0 : Expr) (ctorNm : Name) (arity : Nat) : MetaM (Option Expr) := do
    let c := arg0.cleanupAnnotations
    if c.isAppOfArity ctorNm arity then
      return some c
    if c.isFVar then
      if let some val ← c.fvarId!.getValue? then
        let v' ← reduceCtorRegProjsM val
        if v'.cleanupAnnotations.isAppOfArity ctorNm arity then
          return some v'.cleanupAnnotations
        let vw ← withReducible (whnf v')
        if vw.cleanupAnnotations.isAppOfArity ctorNm arity then
          return some vw.cleanupAnnotations
      return none
    if !c.isMVar && !c.hasLooseBVars then
      let w ← withReducible (whnf c)
      if w.cleanupAnnotations.isAppOfArity ctorNm arity then
        return some w.cleanupAnnotations
    return none
  match e with
  | .mdata m inner =>
    let inner' ← reduceCtorRegProjsM inner
    return if inner' == inner then e else .mdata m inner'
  | .proj tn idx s =>
    let s' ← reduceCtorRegProjsM s
    if tn == ``MachineRegs && idx < 35 then
      if let some mkE ← unfoldRegStructArg? s' ``MachineRegs.mk 35 then
        return (← reduceCtorRegProjsM mkE.getAppArgs[idx]!)
    if tn == ``SimdRegs && idx < 32 then
      if let some mkE ← unfoldRegStructArg? s' ``SimdRegs.mk 32 then
        return (← reduceCtorRegProjsM mkE.getAppArgs[idx]!)
    return if s' == s then e else .proj tn idx s'
  | .app f a =>
    let f' ← reduceCtorRegProjsM f
    let a' ← reduceCtorRegProjsM a
    let e' := if f' == f && a' == a then e else .app f' a'
    let ec := e'.cleanupAnnotations
    if ec.getAppNumArgs == 1 then
      if let some fnNm := ec.getAppFn.constName? then
        let arg0 := ec.getArg! 0
        if fnNm == ``MachineRegs.simd then
          if let some mkE ← unfoldRegStructArg? arg0 ``MachineRegs.mk 35 then
            return (← reduceCtorRegProjsM mkE.getAppArgs[34]!)
        else if let some idx := machineRegsProjNames.findIdx? (· == fnNm) then
          if let some mkE ← unfoldRegStructArg? arg0 ``MachineRegs.mk 35 then
            return (← reduceCtorRegProjsM mkE.getAppArgs[idx]!)
        else if let some idx := simdRegsProjNames.findIdx? (· == fnNm) then
          if let some mkE ← unfoldRegStructArg? arg0 ``SimdRegs.mk 32 then
            return (← reduceCtorRegProjsM mkE.getAppArgs[idx]!)
    return e'
  | .lam nm d b bi =>
    let d' ← reduceCtorRegProjsM d
    let b' ← reduceCtorRegProjsM b
    return if d' == d && b' == b then e else .lam nm d' b' bi
  | .forallE nm d b bi =>
    let d' ← reduceCtorRegProjsM d
    let b' ← reduceCtorRegProjsM b
    return if d' == d && b' == b then e else .forallE nm d' b' bi
  | _ => return e

/-- Construct an explicit syntactic equality `baseRb = MachineRegs.mk a34 (SimdRegs.mk sv32)`
    using definitional structure eta (`Eq.refl`), unfolding local `let` / reducible `abbrev`
    register definitions and reducing nested constructor projections when needed. -/
def mkMachineRegsEtaProof (baseRb : Expr) : MetaM (Array Expr × Array Expr × Expr × Option Expr) := do
  let c0 := baseRb.cleanupAnnotations
  let c ←
    if c0.isAppOfArity ``MachineRegs.mk 35 then
      Pure.pure c0
    else if c0.isFVar then
      match (← c0.fvarId!.getValue?) with
      | some val =>
        let vw ← withReducible (whnf val)
        Pure.pure (if vw.cleanupAnnotations.isAppOfArity ``MachineRegs.mk 35 then vw.cleanupAnnotations else val.cleanupAnnotations)
      | none => Pure.pure c0
    else if !c0.isMVar && !c0.hasLooseBVars then
      let w ← withReducible (whnf c0)
      Pure.pure (if w.cleanupAnnotations.isAppOfArity ``MachineRegs.mk 35 then w.cleanupAnnotations else c0)
    else
      Pure.pure c0
  if c.isAppOfArity ``MachineRegs.mk 35 then
    let args := c.getAppArgs
    let a34Raw := args.extract 0 34
    let a34 ← a34Raw.mapM reduceCtorRegProjsM
    let sr0 := args[34]!.cleanupAnnotations
    let sr ←
      if sr0.isAppOfArity ``SimdRegs.mk 32 then Pure.pure sr0
      else reduceCtorRegProjsM sr0
    if sr.cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
      let sv32Raw := sr.cleanupAnnotations.getAppArgs
      let sv32 ← sv32Raw.mapM reduceCtorRegProjsM
      if c == c0 && a34 == a34Raw && sr == sr0 && sv32 == sv32Raw then
        return (a34, sv32, c0, none)
      let mkRb := mkMachineRegsMk a34 (mkSimdRegsMk sv32)
      let hEq ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``MachineRegs) mkRb)
        (← mkEq baseRb mkRb)
      return (a34, sv32, mkRb, some hEq)
    else
      let sv32 ← (extractSimdFields sr).mapM reduceCtorRegProjsM
      let mkRb := mkMachineRegsMk a34 (mkSimdRegsMk sv32)
      let hEq ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``MachineRegs) mkRb)
        (← mkEq baseRb mkRb)
      return (a34, sv32, mkRb, some hEq)
  else
    let (a34Raw, sv32Raw) := extractMachineRegsFields c
    let a34 ← a34Raw.mapM reduceCtorRegProjsM
    let sv32 ← sv32Raw.mapM reduceCtorRegProjsM
    let mkRb := mkMachineRegsMk a34 (mkSimdRegsMk sv32)
    let hEta ← mkExpectedTypeHint
      (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``MachineRegs) mkRb)
      (← mkEq baseRb mkRb)
    return (a34, sv32, mkRb, some hEta)

/-- Expand local `let`-bound `fvar`s (`zetaDelta`) and `let` expressions inside `e`. -/
partial def expandLocalLets (e : Expr) : MetaM Expr := do
  let e ← instantiateMVars e
  if !e.hasFVar && !e.isLet then
    return e
  match e with
  | .fvar fid =>
    match (← fid.getValue?) with
    | some val => expandLocalLets val
    | none => return e
  | .app f a =>
    return mkApp (← expandLocalLets f) (← expandLocalLets a)
  | .proj nm idx s =>
    return mkProj nm idx (← expandLocalLets s)
  | .letE _ _ val body _ =>
    expandLocalLets (body.instantiate1 val)
  | .mdata _ b =>
    expandLocalLets b
  | _ => return e

/-- Extract a concrete `Nat` from a `Nat` expression via `whnf` (only when free of fvars/mvars). -/
def evalClosedNat? (e : Expr) : MetaM (Option Nat) := do
  let e ← instantiateMVars e
  if e.hasFVar || e.hasMVar then
    return none
  let w ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) (whnf e)
  if let some n := w.rawNatLit? then
    return some n
  if w.isConstOf ``Nat.zero then
    return some 0
  return none

/-- Extract a concrete `BitVec w` value from a closed `BitVec w` expression. -/
def evalClosedBitVecNat? (wBits : Nat) (e : Expr) : MetaM (Option (BitVec wBits)) := do
  let e ← instantiateMVars e
  if e.hasFVar || e.hasMVar then
    return none
  let toNatExpr := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit wBits) e
  let nw ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536))
    (whnf toNatExpr)
  if let some n := nw.rawNatLit? then
    return some (BitVec.ofNat wBits n)
  if nw.isConstOf ``Nat.zero then
    return some (BitVec.ofNat wBits 0)
  return none

def mkBv64OfNat (n : Nat) : Expr :=
  mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit n)

/-- Deep-reduce closed ground `Nat`, `BitVec`, and inductive-constructor subterms (`Instr`, `Reg`,
    `Width`, `AddrMode`, `Cond`, `Bool`, etc.) inside `e` into clean literals/constructors while
    leaving symbolic subterms (`hasFVar` / `hasMVar`), `Prop`s, and `MachineRegs` untouched. -/
partial def preReduceConcreteRegs (e : Expr) : MetaM Expr := do
  let c := e.cleanupAnnotations
  if !c.hasFVar && !c.hasMVar then
    let ty := (← inferType c).cleanupAnnotations
    if ty.isSort || (← isProp c) || ty.isConstOf ``MachineRegs || ty.isConstOf ``SimdRegs ||
       ty.isConstOf ``ObjLink.AtomId then
      return e
    if ty.isConstOf ``Nat then
      if let some n ← evalClosedNat? c then
        return mkNatLit n
    if ty.isConstOf ``String then
      if let .lit (.strVal s) := (← whnf c).cleanupAnnotations then
        return mkStrLit s
    if ty.isAppOfArity ``BitVec 1 then
      if let some wBits ← evalClosedNat? (ty.getArg! 0) then
        if let some bv ← evalClosedBitVecNat? wBits c then
          return mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit wBits) (mkNatLit bv.toNat)
    let env ← getEnv
    let w ← whnf c
    if let some cName := w.getAppFn.constName? then
      if let some (.ctorInfo ci) := env.find? cName then
        let args := w.getAppArgs
        let mut newArgs : Array Expr := Array.mkEmpty args.size
        for k in [0 : args.size] do
          if k < ci.numParams then
            newArgs := newArgs.push args[k]!
          else
            newArgs := newArgs.push (← preReduceConcreteRegs args[k]!)
        return mkAppN w.getAppFn newArgs
  match c with
  | .app f a =>
    let f' ← preReduceConcreteRegs f
    let a' ← preReduceConcreteRegs a
    if f' == f && a' == a then return e else return mkApp f' a'
  | _ => return e

/-- Replace syntactic occurrences of `target` with `replacement` inside `e`, returning
    `(eReplaced, foundAny)`. -/
partial def replaceSubexprExact (e target replacement : Expr) : Expr × Bool :=
  let c := e.cleanupAnnotations
  if c == target then
    (replacement, true)
  else
    match e with
    | .app f a =>
      let (f', bf) := replaceSubexprExact f target replacement
      let (a', ba) := replaceSubexprExact a target replacement
      if bf || ba then (mkApp f' a', true) else (e, false)
    | _ => (e, false)

/-- Chain two optional equality proofs (`none` = reflexivity). -/
def chainOptEq (lhs : Expr) (ty : Expr) (u : Level)
    (h1? h2? : Option Expr) : MetaM Expr := do
  match h1?, h2? with
  | none, none => return mkApp2 (mkConst ``Eq.refl [u]) ty lhs
  | some h1, none => return h1
  | none, some h2 => return h2
  | some h1, some h2 => mkEqTrans h1 h2

/-- Normalize any `rbRaw : MachineRegs` expression (`writeReg64`, `writeReg32`, `writeVReg128`,
    `{ rb with ... }`, or bare `rb`) to a flat `MachineRegs.mk ... (SimdRegs.mk ...)` term in
    `O(1)` per untouched register, returning `(rbNorm, hEq : rbRaw = rbNorm)`. -/
def normMachineRegsCore (rbRaw : Expr) (simpFields : Bool := false) : MetaM (Expr × Expr) := do
  let rbRaw ← instantiateMVars rbRaw
  let baseRb := peelBaseMachineRegs rbRaw
  let (a34, sv32, mkBase, hEta?) ← mkMachineRegsEtaProof baseRb
  if rbRaw.cleanupAnnotations == baseRb.cleanupAnnotations then
    if simpFields then
      let mut chg : Array Bool := Array.mkEmpty 66
      for i in [0 : 34] do
        let fi := a34[i]!.cleanupAnnotations
        let isPlainProj := fi.getAppNumArgs == 1 && fi.getAppFn.constName? == some machineRegsProjNames[i]! &&
          (fi.getArg! 0).cleanupAnnotations.isFVar
        chg := chg.push (!isPlainProj)
      for j in [0 : 32] do
        let vj := sv32[j]!.cleanupAnnotations
        let isPlainVProj := vj.getAppNumArgs == 1 && vj.getAppFn.constName? == some simdRegsProjNames[j]!
        chg := chg.push (!isPlainVProj)
      if chg.any id then
        let (rbNorm, hStep3?) ← simpChangedRegsFields a34 sv32 chg
        let prf ← chainOptEq rbRaw (mkConst ``MachineRegs) Level.one hEta? hStep3?
        return (rbNorm, prf)
    let prf ← chainOptEq rbRaw (mkConst ``MachineRegs) Level.one hEta? none
    return (mkBase, prf)
  -- Step 1: rewrite `baseRb → mkBase` inside `rbRaw` if `hEta?` was needed
  let (rbWithMk, hStep1?) ← match hEta? with
    | none => Pure.pure (rbRaw, none)
    | some hEta =>
      withLocalDeclD `_rbase (mkConst ``MachineRegs) fun z => do
        let (bodyZ, _) := replaceSubexprExact rbRaw baseRb z
        let fnLam ← mkLambdaFVars #[z] bodyZ
        let hCongr ← mkCongrArg fnLam hEta
        return (bodyZ.replaceFVar z mkBase, some hCongr)
  -- Step 2: evaluate over 66 fresh template fvars so untouched fields cost `O(1)`
  let evalCtx ← buildEvalSimpCtx
  let actuals66 := a34 ++ sv32
  let (rbMid, hStep2, changed66) ← withTemplateMachineRegs fun xs tmplRb => do
    let (tmplExpr0, _) := replaceSubexprExact rbWithMk mkBase tmplRb
    let tmplExpr ← preReduceConcreteRegs tmplExpr0
    -- `preReduceConcreteRegs` only reduces closed `Reg.from*Bits` terms (judgmentally equal!)
    let (tmplOut, hTmplSimp?) ← runSimpWithDefEqOpt tmplExpr evalCtx
    let outC := tmplOut.cleanupAnnotations
    if outC.isAppOfArity ``MachineRegs.mk 35 then
      let outArgs := outC.getAppArgs
      let srOut := outArgs[34]!.cleanupAnnotations
      if srOut.isAppOfArity ``SimdRegs.mk 32 then
        let srArgs := srOut.getAppArgs
        let mut chg : Array Bool := Array.mkEmpty 66
        for i in [0 : 34] do
          chg := chg.push (outArgs[i]! != xs[i]!)
        for j in [0 : 32] do
          chg := chg.push (srArgs[j]! != xs[34 + j]!)
        let instOut := outC.replaceFVars xs actuals66
        let instPrf ← match hTmplSimp? with
          | none =>
            mkExpectedTypeHint
              (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``MachineRegs) instOut)
              (← mkEq rbWithMk instOut)
          | some hTmplSimp =>
            Pure.pure (mkAppN (← mkLambdaFVars xs hTmplSimp) actuals66)
        return (instOut, instPrf, chg)
    -- Fallback if some symbolic register index prevented full constructor reduction
    let instOut := tmplOut.replaceFVars xs actuals66
    let instPrf ← match hTmplSimp? with
      | none =>
        mkExpectedTypeHint
          (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``MachineRegs) instOut)
          (← mkEq rbWithMk instOut)
      | some hTmplSimp =>
        Pure.pure (mkAppN (← mkLambdaFVars xs hTmplSimp) actuals66)
    return (instOut, instPrf, Array.replicate 66 false)
  let midC := rbMid.cleanupAnnotations
  let (rbNorm, hStep3?) ←
    if midC.isAppOfArity ``MachineRegs.mk 35 && (midC.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
      let mArgs := midC.getAppArgs
      simpChangedRegsFields (mArgs.extract 0 34) (mArgs[34]!.cleanupAnnotations.getAppArgs) changed66
    else
      Pure.pure (rbMid, none)
  let h12 ← chainOptEq rbRaw (mkConst ``MachineRegs) Level.one hStep1? (some hStep2)
  let hFinal ← chainOptEq rbRaw (mkConst ``MachineRegs) Level.one (some h12) hStep3?
  return (rbNorm, hFinal)

/-! ### 2.3 PC Offset Canonicalization & Pointer Root Decomposition -/

/-- Match `x + y` on `BitVec 64` across `HAdd.hAdd`, `Add.add`, and `BitVec.add`. -/
def asBv64Add? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``HAdd.hAdd 6 then
    some (c.getArg! 4, c.getArg! 5)
  else if c.isAppOfArity ``Add.add 4 then
    some (c.getArg! 2, c.getArg! 3)
  else if c.isAppOfArity ``BitVec.add 3 then
    some (c.getArg! 1, c.getArg! 2)
  else
    none

/-- Match `x - y` on `BitVec 64` across `HSub.hSub`, `Sub.sub`, and `BitVec.sub`. -/
def asBv64Sub? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``HSub.hSub 6 then
    some (c.getArg! 4, c.getArg! 5)
  else if c.isAppOfArity ``Sub.sub 4 then
    some (c.getArg! 2, c.getArg! 3)
  else if c.isAppOfArity ``BitVec.sub 3 then
    some (c.getArg! 1, c.getArg! 2)
  else
    none

/-- Match `x * y` on `BitVec 64` across `HMul.hMul`, `Mul.mul`, and `BitVec.mul`. -/
def asBv64Mul? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``HMul.hMul 6 then
    some (c.getArg! 4, c.getArg! 5)
  else if c.isAppOfArity ``Mul.mul 4 then
    some (c.getArg! 2, c.getArg! 3)
  else if c.isAppOfArity ``BitVec.mul 3 then
    some (c.getArg! 1, c.getArg! 2)
  else
    none

/-- Match `a + b` on `Nat` across `HAdd.hAdd`, `Add.add`, and `Nat.add`. -/
def asNatAddBin? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``HAdd.hAdd 6 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    some (c.getArg! 4, c.getArg! 5)
  else if c.isAppOfArity ``Add.add 4 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    some (c.getArg! 2, c.getArg! 3)
  else if c.isAppOfArity ``Nat.add 2 then
    some (c.getArg! 0, c.getArg! 1)
  else
    none

/-- Match `m * n` on `Nat` across `HMul.hMul`, `Mul.mul`, and `Nat.mul`. -/
def asNatMulBin? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``HMul.hMul 6 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    some (c.getArg! 4, c.getArg! 5)
  else if c.isAppOfArity ``Mul.mul 4 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    some (c.getArg! 2, c.getArg! 3)
  else if c.isAppOfArity ``Nat.mul 2 then
    some (c.getArg! 0, c.getArg! 1)
  else
    none

/-- Canonicalize `pc` into `(baseExpr, off, offExpr, hPcEq?)` where `baseExpr = pl.atomAddr atomId`
    and `pc = baseExpr + BitVec.ofNat 64 off`. Handles both `pl.atomAddr id + BitVec.ofNat 64 off`,
    `pl.atomAddr id + 0x10#64`, and bare `pl.atomAddr id` (via `eq_atomAddr_add_zero`). -/
def parseAtomPc? (pcExpr : Expr) : MetaM (Option (Expr × Expr × Nat × Option Expr)) := do
  let pc := (← instantiateMVars pcExpr).cleanupAnnotations
  if pc.isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 then
    let pl := pc.getArg! 0
    let atomId := pc.getArg! 1
    let hEq := mkApp (mkConst ``eq_atomAddr_add_zero) pc
    return some (pl, atomId, 0, some hEq)
  if let some (lhsRaw, rhsRaw) := asBv64Add? pc then
    let lhs := lhsRaw.cleanupAnnotations
    let rhs := rhsRaw.cleanupAnnotations
    if lhs.isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 then
      let pl := lhs.getArg! 0
      let atomId := lhs.getArg! 1
      if let some bvOff ← evalClosedBitVecNat? 64 rhs then
        let off := bvOff.toNat
        let canonRhs := mkBv64OfNat off
        let targetPc ← mkAppM ``HAdd.hAdd #[lhs, canonRhs]
        if pc == targetPc then
          return some (pl, atomId, off, none)
        else
          let hRefl ← mkExpectedTypeHint
            (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Type targetPc)
            (← mkEq pc targetPc)
          return some (pl, atomId, off, some hRefl)
  return none

/-- Try canonicalizing `(baseExpr + BitVec.ofNat 64 curOff) + imm` to `baseExpr + BitVec.ofNat 64 off'`. -/
def tryCanonSignedAtomPc? (baseExpr : Expr) (curOff : Nat) (npc : Expr) :
    MetaM (Option (Expr × Expr)) := do
  let npc := npc.cleanupAnnotations
  if let some (lhsRaw, rhsRaw) := asBv64Add? npc then
    let lhs := lhsRaw.cleanupAnnotations
    let rhs := rhsRaw.cleanupAnnotations
    let curPc ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat curOff]
    let lhsMatches :=
      lhs == curPc ||
      (match asBv64Add? lhs with
       | some (b, o) => b.cleanupAnnotations == baseExpr.cleanupAnnotations && o.cleanupAnnotations == mkBv64OfNat curOff
       | none => false)
    if lhsMatches then
      if let some immBv ← evalClosedBitVecNat? 64 rhs then
        let targetBv : BitVec 64 := BitVec.ofNat 64 curOff + immBv
        let off' := targetBv.toNat
        if off' < 2 ^ 32 then
          let nextCanon ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat off']
          let boolTrue := mkConst ``Bool.true
          let hBool := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) boolTrue
          let hRaw := mkApp5 (mkConst ``atomAddr_add_off_signed)
            baseExpr (mkNatLit curOff) rhs (mkNatLit off') hBool
          let hPrf ← mkExpectedTypeHint hRaw (← mkEq npc nextCanon)
          return some (nextCanon, hPrf)
  return none

/-- Canonicalize `nextPcRaw` relative to `base = pl.atomAddr atom.id` and `curOff`, returning
    `(nextPcNorm, hNextPcEq : nextPcRaw = nextPcNorm)`. -/
def normNextPc (baseExpr : Expr) (curOff : Nat) (nextPcRaw : Expr) : MetaM (Expr × Expr) := do
  let npc := (← instantiateMVars nextPcRaw).cleanupAnnotations
  if let some res ← tryCanonSignedAtomPc? baseExpr curOff npc then
    return res
  let (mid, hMid) ← simpValExpr npc
  if let some (canon, hCanon) ← tryCanonSignedAtomPc? baseExpr curOff mid then
    let hJoined ← mkEqTrans hMid hCanon
    return (canon, hJoined)
  return (mid, hMid)

/-! ### 2.4 Affine Pointer Offset Matcher (`root + k`) & SP Alignment Solver -/

/-- Decompose a `BitVec 64` address `p` into `(root, k, h : p = root + k)` where `k` is a ground
    `BitVec 64` constant expression (`0#64`, `k1 + c`, `k1 - c`, etc.). -/
partial def decomposeRootOffset (p : Expr) (depth : Nat := 8) : MetaM (Expr × Expr × Expr) := do
  let p ← instantiateMVars p
  let c := p.cleanupAnnotations
  if depth == 0 then
    return (p, mkBv64OfNat 0, mkApp (mkConst ``root_off_self) p)
  -- `p1 + a` where `a` is closed `BitVec 64`
  if let some (p1, a) := asBv64Add? c then
    if !a.hasFVar && !a.hasMVar then
      if (← evalClosedBitVecNat? 64 a).isSome then
        let (r, k1, hp1) ← decomposeRootOffset p1 (depth - 1)
        let kOut ← mkAppM ``HAdd.hAdd #[k1, a]
        let rawPrf := mkApp5 (mkConst ``root_off_add) p1 r k1 a hp1
        let prf ← mkExpectedTypeHint rawPrf (← mkEq p (← mkAppM ``HAdd.hAdd #[r, kOut]))
        return (r, kOut, prf)
  -- `p1 - a` where `a` is closed `BitVec 64`
  if let some (p1, a) := asBv64Sub? c then
    if !a.hasFVar && !a.hasMVar then
      if (← evalClosedBitVecNat? 64 a).isSome then
        let (r, k1, hp1) ← decomposeRootOffset p1 (depth - 1)
        let kOut ← mkAppM ``HSub.hSub #[k1, a]
        let rawPrf := mkApp5 (mkConst ``root_off_sub) p1 r k1 a hp1
        let prf ← mkExpectedTypeHint rawPrf (← mkEq p (← mkAppM ``HAdd.hAdd #[r, kOut]))
        return (r, kOut, prf)
  -- `pl.resolveTarget tgt addend` → `pl.targetBase tgt + BitVec.ofInt 64 addend`
  if c.isAppOfArity ``ObjLink.LinkPlacement.resolveTarget 3 then
    let pl := c.getArg! 0
    let tgt := c.getArg! 1
    let addend := c.getArg! 2
    if !addend.hasFVar && !addend.hasMVar then
      let hRes := mkApp3 (mkConst ``resolveTarget_eq) pl tgt addend
      let rhs := (← inferType hRes).getArg! 2
      let (r, k, hRhs) ← decomposeRootOffset rhs (depth - 1)
      let prf ← mkEqTrans hRes hRhs
      return (r, k, prf)
  -- `pl.targetBase (.atom id secOff)` → `pl.atomAddr id + BitVec.ofNat 64 secOff`
  if c.isAppOfArity ``ObjLink.LinkPlacement.targetBase 2 then
    let pl := c.getArg! 0
    let tgt := (c.getArg! 1).cleanupAnnotations
    if tgt.isAppOfArity ``ObjLink.TargetRef.atom 2 then
      let id := tgt.getArg! 0
      let secOff := tgt.getArg! 1
      if !secOff.hasFVar && !secOff.hasMVar then
        let hTb := mkApp3 (mkConst ``targetBase_atom) pl id secOff
        let rhs := (← inferType hTb).getArg! 2
        let (r, k, hRhs) ← decomposeRootOffset rhs (depth - 1)
        let prf ← mkEqTrans hTb hRhs
        return (r, k, prf)
    if tgt.isAppOfArity ``ObjLink.TargetRef.sym 2 then
      let nm := tgt.getArg! 0
      let ver := tgt.getArg! 1
      let hTb := mkApp3 (mkConst ``targetBase_sym) pl nm ver
      let rhs := (← inferType hTb).getArg! 2
      let (r, k, hRhs) ← decomposeRootOffset rhs (depth - 1)
      let prf ← mkEqTrans hTb hRhs
      return (r, k, prf)
  -- Follow non-cyclic local `BitVec 64` equalities `h : p = rhs` (e.g. `hbuf : buf = sp - 32#64`
  -- or `hsym : pl.symAddr "__libc" = pl.atomAddr libcAtom.id`)
  if depth > 1 then
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        let ty := (← instantiateMVars decl.type).cleanupAnnotations
        if ty.isAppOfArity ``Eq 3 && (ty.getArg! 0).cleanupAnnotations == bv64Type then
          let lhs := (ty.getArg! 1).cleanupAnnotations
          let rhs := (ty.getArg! 2).cleanupAnnotations
          if lhs == c && !rhs.containsFVar decl.fvarId && rhs != c then
            let (r, k, hRhs) ← decomposeRootOffset rhs (depth - 1)
            let prf ← mkEqTrans decl.toExpr hRhs
            return (r, k, prf)
  return (p, mkBv64OfNat 0, mkApp (mkConst ``root_off_self) p)

/-- Compare two non-mvar address roots under reducible transparency, plus `O(1)` `AtomId` /
    `String` / `TargetRef` comparison when both are `LinkPlacement.{atomAddr,symAddr,gotSlot}`
    on the same placement (never unfolding general `BitVec 64` arithmetic). -/
def isDefEqAddrRoot (a b : Expr) : MetaM Bool := do
  let ca := a.cleanupAnnotations
  let cb := b.cleanupAnnotations
  if ca == cb then return true
  if ca.hasMVar || cb.hasMVar then return false
  if ← withReducibleAndInstances <| isDefEq ca cb then return true
  if (ca.isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 &&
      cb.isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2) ||
     (ca.isAppOfArity ``ObjLink.LinkPlacement.symAddr 2 &&
      cb.isAppOfArity ``ObjLink.LinkPlacement.symAddr 2) ||
     (ca.isAppOfArity ``ObjLink.LinkPlacement.gotSlot 2 &&
      cb.isAppOfArity ``ObjLink.LinkPlacement.gotSlot 2) then
    if ← withReducibleAndInstances <| isDefEq (ca.getArg! 0) (cb.getArg! 0) then
      return (← isDefEq (ca.getArg! 1) (cb.getArg! 1))
  return false

/-- Match `ea` against buffer base `baseBuf`, returning
    `some (offSlice, hExact? : Option (ea = baseBuf), hSlice : ea = baseBuf + BitVec.ofNat 64 offSlice)`. -/
def matchAddrOffset? (eaExpr baseExpr : Expr) :
    MetaM (Option (Nat × Option Expr × Expr)) := do
  let ea ← instantiateMVars eaExpr
  let base ← instantiateMVars baseExpr
  if ea.cleanupAnnotations == base.cleanupAnnotations then
    let hExact := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Type ea
    let hSlice := mkApp (mkConst ``eq_atomAddr_add_zero) ea
    return some (0, some hExact, hSlice)
  let (rEa, kEa, hEa) ← decomposeRootOffset ea
  let (rBase, kBase, hBase) ← decomposeRootOffset base
  let sameRoot ← isDefEqAddrRoot rEa rBase
  unless sameRoot do
    return none
  -- Adapt `hBase : base = rBase + kBase` to `rEa` if judgmentally equal
  let hBase' ←
    if rEa.cleanupAnnotations == rBase.cleanupAnnotations then
      Pure.pure hBase
    else
      mkExpectedTypeHint hBase (← mkEq base (← mkAppM ``HAdd.hAdd #[rEa, kBase]))
  let diffExpr ← mkAppM ``HSub.hSub #[kEa, kBase]
  let some diffBv ← evalClosedBitVecNat? 64 diffExpr
    | return none
  let offSlice := diffBv.toNat
  if offSlice >= 2 ^ 48 then
    return none
  let boolTrue := mkConst ``Bool.true
  let hBool := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) boolTrue
  let hSlice := mkAppN (mkConst ``addr_of_root_offsets)
    #[rEa, ea, base, kEa, kBase, mkNatLit offSlice, hEa, hBase', hBool]
  if offSlice == 0 then
    let hExact := mkAppN (mkConst ``addr_eq_of_root_offsets)
      #[rEa, ea, base, kEa, kBase, hEa, hBase', hBool]
    return some (0, some hExact, hSlice)
  else
    return some (offSlice, none, hSlice)

/-- Prove `sp.toNat % 16 = 0` from local hypotheses, `mod16_sub_aligned`, `mod16_add_aligned`,
    or `SepTacImpl.tryOmegaMeta`. -/
partial def proveSpMod16Zero? (spExpr : Expr) (depth : Nat := 6) : MetaM (Option Expr) := do
  let sp ← instantiateMVars spExpr
  let spToNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) sp
  let modLhs ← mkAppM ``HMod.hMod #[spToNat, mkNatLit 16]
  let goalProp ← mkEq modLhs (mkNatLit 0)
  -- Check local hypotheses directly first
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      let ty := (← instantiateMVars decl.type).cleanupAnnotations
      if ty == goalProp then
        return some decl.toExpr
      if !ty.hasMVar && (← withReducibleAndInstances <| isDefEq ty goalProp) then
        return some decl.toExpr
  if depth > 0 then
    let c := sp.cleanupAnnotations
    let boolTrue := mkConst ``Bool.true
    let hBoolTrue := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) boolTrue
    if let some (x, y) := asBv64Sub? c then
      if let some yBv ← evalClosedBitVecNat? 64 y then
        if yBv.toNat % 16 == 0 then
          if let some hx ← proveSpMod16Zero? x (depth - 1) then
            let raw := mkApp4 (mkConst ``mod16_sub_aligned) x y hx hBoolTrue
            return some (← mkExpectedTypeHint raw goalProp)
    if let some (x, y) := asBv64Add? c then
      if let some yBv ← evalClosedBitVecNat? 64 y then
        if yBv.toNat % 16 == 0 then
          if let some hx ← proveSpMod16Zero? x (depth - 1) then
            let raw := mkApp4 (mkConst ``mod16_add_aligned) x y hx hBoolTrue
            return some (← mkExpectedTypeHint raw goalProp)
    if c.isFVar then
      for decl in (← getLCtx) do
        if !decl.isImplementationDetail then
          let ty := (← instantiateMVars decl.type).cleanupAnnotations
          if ty.isAppOfArity ``Eq 3 then
            let lhs := (ty.getArg! 1).cleanupAnnotations
            let rhs := (ty.getArg! 2).cleanupAnnotations
            if lhs == c && !rhs.containsFVar c.fvarId! && rhs != c then
              if ← withReducibleAndInstances <| isDefEq (ty.getArg! 0) bv64Type then
                if let some hRhs ← proveSpMod16Zero? rhs (depth - 1) then
                  let fnMod ← withLocalDeclD `_sp bv64Type fun z => do
                    let zNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) z
                    let zMod ← mkAppM ``HMod.hMod #[zNat, mkNatLit 16]
                    mkLambdaFVars #[z] (← mkEq zMod (mkNatLit 0))
                  let raw ← mkEqMP (← mkCongrArg fnMod (← mkEqSymm decl.toExpr)) hRhs
                  return some (← mkExpectedTypeHint raw goalProp)
            else if rhs == c && !lhs.containsFVar c.fvarId! && lhs != c then
              if ← withReducibleAndInstances <| isDefEq (ty.getArg! 0) bv64Type then
                if let some hLhs ← proveSpMod16Zero? lhs (depth - 1) then
                  let fnMod ← withLocalDeclD `_sp bv64Type fun z => do
                    let zNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) z
                    let zMod ← mkAppM ``HMod.hMod #[zNat, mkNatLit 16]
                    mkLambdaFVars #[z] (← mkEq zMod (mkNatLit 0))
                  let raw ← mkEqMP (← mkCongrArg fnMod decl.toExpr) hLhs
                  return some (← mkExpectedTypeHint raw goalProp)
  -- Fallback to `tryOmegaMeta` on a fresh obligation mvar
  let m ← mkFreshExprMVar goalProp
  if (← SepTacImpl.tryOmegaMeta m.mvarId!) then
    return some (← instantiateMVars m)
  return none

/-! ### 2.5 Byte-List Length, Arithmetic Bounds, & Slice Simplification -/

def bv8Type : Expr := mkApp (mkConst ``BitVec) (mkNatLit 8)
def byteListType : Expr := mkApp (mkConst ``List [Level.zero]) bv8Type

/-- Compute the concrete byte length `L` and proof `bs.length = L` when statically known
    (`leBytes*`, `List.cons`, `List.nil`, `List.append`, `List.replicate`, `encodeMemSizedPure`,
    or local hypothesis `h : bs.length = L`). -/
partial def proveByteListLength? (bsExpr : Expr) : MetaM (Option (Nat × Expr)) := do
  let bs ← instantiateMVars bsExpr
  let c := bs.cleanupAnnotations
  let lenExpr := mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bs
  -- Fast closed check first
  if !c.hasFVar && !c.hasMVar then
    if let some n ← evalClosedNat? lenExpr then
      let prf := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit n)
      return some (n, prf)
  if c.isAppOfArity ``Arm64.leBytes16 1 then
    return some (2, mkApp (mkConst ``Carbon.length_leBytes16) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes32 1 then
    return some (4, mkApp (mkConst ``Carbon.length_leBytes32) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes64 1 then
    return some (8, mkApp (mkConst ``Carbon.length_leBytes64) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes128 1 then
    return some (16, mkApp (mkConst ``Carbon.length_leBytes128) (c.getArg! 0))
  if c.isAppOfArity ``List.nil 1 then
    return some (0, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit 0))
  if c.isAppOfArity ``List.cons 3 then
    let tl := c.getArg! 2
    if let some (nTl, _) ← proveByteListLength? tl then
      let (outE, prf) ← simpValExpr lenExpr
      if let some nOut ← evalClosedNat? outE then
        let _ := nTl
        return some (nOut, prf)
  if c.isAppOfArity ``List.replicate 3 then
    if let some n ← evalClosedNat? (c.getArg! 1) then
      let (_, prf) ← simpValExpr lenExpr
      return some (n, prf)
  if c.isAppOfArity ``List.append 3 || c.isAppOfArity ``HAppend.hAppend 6 then
    let args := c.getAppArgs
    let xs := args[args.size - 2]!
    let ys := args[args.size - 1]!
    if let (some (nx, _), some (ny, _)) := (← proveByteListLength? xs, ← proveByteListLength? ys) then
      let (outE, prf) ← simpValExpr lenExpr
      if let some nOut ← evalClosedNat? outE then
        let _ := nx + ny
        return some (nOut, prf)
  if c.isAppOfArity ``ite 5 then
    let cProp := c.getArg! 1
    let cDec := c.getArg! 2
    let tBr := c.getArg! 3
    let fBr := c.getArg! 4
    if let (some (nt, ht), some (nf, hf)) := (← proveByteListLength? tBr, ← proveByteListLength? fBr) then
      if nt == nf then
        let prf := mkAppN (mkConst ``length_ite_eq) #[cProp, cDec, tBr, fBr, mkNatLit nt, ht, hf]
        return some (nt, prf)
  -- Local hypotheses `h : bs.length = L` or `h : L = bs.length`
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      let ty := (← instantiateMVars decl.type).cleanupAnnotations
      if ty.isAppOfArity ``Eq 3 && (ty.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
        let l := (ty.getArg! 1).cleanupAnnotations
        let r := (ty.getArg! 2).cleanupAnnotations
        if l == lenExpr then
          if let some n ← evalClosedNat? r then
            return some (n, decl.toExpr)
        if r == lenExpr then
          if let some n ← evalClosedNat? l then
            let hSymm ← mkEqSymm decl.toExpr
            return some (n, hSymm)
  -- Fallback: simplify `bs.length` with `simpValExpr`
  let (outE, prf) ← simpValExpr lenExpr
  if let some n ← evalClosedNat? outE then
    return some (n, prf)
  return none

/-- Extended byte-list length prover used exclusively by `sym_stack_free` (`writeSlice`,
    `readSlice`, `List.take`, `List.drop`, symbolic `append` + local `Eq`, `@[expose]` defs). -/
partial def proveStackByteListLength? (bsExpr : Expr) (depth : Nat := 32) :
    MetaM (Option (Nat × Expr)) := do
  let bs ← instantiateMVars bsExpr
  let c := bs.cleanupAnnotations
  let lenExpr := mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bs
  if !c.hasMVar then
    if let some n ← evalClosedNat? lenExpr then
      let rawPrf := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit n)
      let prf ← mkExpectedTypeHint rawPrf (← mkEq lenExpr (mkNatLit n))
      return some (n, prf)
  if depth > 0 && c.isFVar then
    if let some val ← c.fvarId!.getValue? then
      if let some (n, hVal) ← proveStackByteListLength? val (depth - 1) then
        let prf ← mkExpectedTypeHint hVal (← mkEq lenExpr (mkNatLit n))
        return some (n, prf)
  if c.isAppOfArity ``Arm64.leBytes16 1 then
    return some (2, mkApp (mkConst ``Carbon.length_leBytes16) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes32 1 then
    return some (4, mkApp (mkConst ``Carbon.length_leBytes32) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes64 1 then
    return some (8, mkApp (mkConst ``Carbon.length_leBytes64) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes128 1 then
    return some (16, mkApp (mkConst ``Carbon.length_leBytes128) (c.getArg! 0))
  if c.isAppOfArity ``Carbon.Pure.writeSlice 3 && depth > 0 then
    let fullBs := c.getArg! 0
    let offE := c.getArg! 1
    let patchBs := c.getArg! 2
    if let (some (nFull, hFull), some (nPatch, hPatch)) :=
        (← proveStackByteListLength? fullBs (depth - 1), ← proveStackByteListLength? patchBs (depth - 1)) then
      if let some offNat ← evalClosedNat? offE then
        if offNat + nPatch ≤ nFull then
          let bndProp ← mkAppM ``LE.le #[← mkAppM ``HAdd.hAdd #[offE, mkNatLit nPatch], mkNatLit nFull]
          let decInst ← synthInstance (mkApp (mkConst ``Decidable) bndProp)
          let decExpr := mkApp2 (mkConst ``decide) bndProp decInst
          let hDec ← mkExpectedTypeHint
            (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true))
            (← mkEq decExpr (mkConst ``Bool.true))
          let prf := mkAppN (mkConst ``length_writeSlice_of_eq)
            #[fullBs, patchBs, offE, mkNatLit nFull, mkNatLit nPatch, hFull, hPatch, hDec]
          return some (nFull, prf)
      let symBndProp ← mkAppM ``LE.le
        #[← mkAppM ``HAdd.hAdd #[offE, mkApp2 (mkConst ``List.length [Level.zero]) bv8Type patchBs],
          mkApp2 (mkConst ``List.length [Level.zero]) bv8Type fullBs]
      let mBnd ← mkFreshExprMVar symBndProp
      if (← SepTacImpl.tryOmegaMeta mBnd.mvarId!) then
        let hWs := mkApp4 (mkConst ``Carbon.Pure.writeSlice_length) fullBs offE patchBs (← instantiateMVars mBnd)
        return some (nFull, ← mkEqTrans hWs hFull)
  if c.isAppOfArity ``Carbon.Pure.readSlice 3 && depth > 0 then
    let fullBs := c.getArg! 0
    let offE := c.getArg! 1
    let rLenE := c.getArg! 2
    if let (some (nFull, hFull), some rLenNat) :=
        (← proveStackByteListLength? fullBs (depth - 1), ← evalClosedNat? rLenE) then
      let hRLen ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit rLenNat))
        (← mkEq rLenE (mkNatLit rLenNat))
      if let some offNat ← evalClosedNat? offE then
        if offNat + rLenNat ≤ nFull then
          let bndProp ← mkAppM ``LE.le #[← mkAppM ``HAdd.hAdd #[offE, mkNatLit rLenNat], mkNatLit nFull]
          let decInst ← synthInstance (mkApp (mkConst ``Decidable) bndProp)
          let hDec ← mkExpectedTypeHint
            (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true))
            (← mkEq (mkApp2 (mkConst ``decide) bndProp decInst) (mkConst ``Bool.true))
          let prf := mkAppN (mkConst ``length_readSlice_of_eq)
            #[fullBs, offE, rLenE, mkNatLit nFull, mkNatLit rLenNat, hFull, hRLen, hDec]
          return some (rLenNat, prf)
  if c.isAppOfArity ``List.take 3 && depth > 0 then
    let tLenE := c.getArg! 1
    let fullBs := c.getArg! 2
    if let (some (nFull, hFull), some nTake) :=
        (← proveStackByteListLength? fullBs (depth - 1), ← evalClosedNat? tLenE) then
      let outLen := Nat.min nTake nFull
      let hTLen ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit nTake))
        (← mkEq tLenE (mkNatLit nTake))
      let hMin := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit outLen)
      let prf := mkAppN (mkConst ``length_take_of_eq)
        #[fullBs, tLenE, mkNatLit nFull, mkNatLit nTake, mkNatLit outLen, hFull, hTLen, hMin]
      return some (outLen, prf)
  if c.isAppOfArity ``List.drop 3 && depth > 0 then
    let dOffE := c.getArg! 1
    let fullBs := c.getArg! 2
    if let (some (nFull, hFull), some nDrop) :=
        (← proveStackByteListLength? fullBs (depth - 1), ← evalClosedNat? dOffE) then
      let outLen := nFull - nDrop
      let hDOff ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit nDrop))
        (← mkEq dOffE (mkNatLit nDrop))
      let hSub := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit outLen)
      let prf := mkAppN (mkConst ``length_drop_of_eq)
        #[fullBs, dOffE, mkNatLit nFull, mkNatLit nDrop, mkNatLit outLen, hFull, hDOff, hSub]
      return some (outLen, prf)
  if c.isAppOfArity ``List.nil 1 then
    return some (0, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit 0))
  if c.isAppOfArity ``List.cons 3 && depth > 0 then
    let tl := c.getArg! 2
    if let some (nTl, _) ← proveStackByteListLength? tl (depth - 1) then
      let (outE, prf) ← simpValExpr lenExpr
      if let some nOut ← evalClosedNat? outE then
        let _ := nTl
        return some (nOut, ← mkExpectedTypeHint prf (← mkEq lenExpr (mkNatLit nOut)))
  if c.isAppOfArity ``List.replicate 3 then
    if let some n ← evalClosedNat? (c.getArg! 1) then
      let (_, prf) ← simpValExpr lenExpr
      return some (n, ← mkExpectedTypeHint prf (← mkEq lenExpr (mkNatLit n)))
  if (c.isAppOfArity ``List.append 3 || c.isAppOfArity ``HAppend.hAppend 6) && depth > 0 then
    let args := c.getAppArgs
    let xs := args[args.size - 2]!
    let ys := args[args.size - 1]!
    if let (some (nx, hx), some (ny, hy)) :=
        (← proveStackByteListLength? xs (depth - 1), ← proveStackByteListLength? ys (depth - 1)) then
      let outLen := nx + ny
      let hApp := mkApp3 (mkConst ``List.length_append [Level.zero]) bv8Type xs ys
      let hAddFn ← withLocalDeclD `_a (mkConst ``Nat) fun za =>
        withLocalDeclD `_b (mkConst ``Nat) fun zb => do
          mkLambdaFVars #[za, zb] (← mkAppM ``HAdd.hAdd #[za, zb])
      let hCongr ← mkCongr (← mkCongrArg hAddFn hx) hy
      let hLit := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit outLen)
      return some (outLen, ← mkEqTrans hApp (← mkEqTrans hCongr hLit))
  if c.isAppOfArity ``ite 5 && depth > 0 then
    let cProp := c.getArg! 1
    let cDec := c.getArg! 2
    let tBr := c.getArg! 3
    let fBr := c.getArg! 4
    if let (some (nt, ht), some (nf, hf)) :=
        (← proveStackByteListLength? tBr (depth - 1), ← proveStackByteListLength? fBr (depth - 1)) then
      if nt == nf then
        let prf := mkAppN (mkConst ``length_ite_eq) #[cProp, cDec, tBr, fBr, mkNatLit nt, ht, hf]
        return some (nt, prf)
  -- Local hypotheses `h : bs.length = L` or `h : L = bs.length`
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      let ty := (← instantiateMVars decl.type).cleanupAnnotations
      if ty.isAppOfArity ``Eq 3 && (ty.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
        let l := (ty.getArg! 1).cleanupAnnotations
        let r := (ty.getArg! 2).cleanupAnnotations
        if l == lenExpr then
          if let some n ← evalClosedNat? r then
            let prf ← mkExpectedTypeHint decl.toExpr (← mkEq lenExpr (mkNatLit n))
            return some (n, prf)
        if r == lenExpr then
          if let some n ← evalClosedNat? l then
            let hSymm ← mkEqSymm decl.toExpr
            let prf ← mkExpectedTypeHint hSymm (← mkEq lenExpr (mkNatLit n))
            return some (n, prf)
  -- Unfold `@[expose]` byte-list definitions (e.g. `CalleeSavedBytes [x19, x20]`)
  if depth > 0 && !c.hasMVar && !c.isFVar then
    if let some u ← unfoldDefinition? c then
      if let some (n, hU) ← proveStackByteListLength? u (depth - 1) then
        let prf ← mkExpectedTypeHint hU (← mkEq lenExpr (mkNatLit n))
        return some (n, prf)
  -- Fallback: simplify `bs.length` with `simpValExpr`
  let (outE, prf) ← simpValExpr lenExpr
  if let some n ← evalClosedNat? outE then
    let prf' ← mkExpectedTypeHint prf (← mkEq lenExpr (mkNatLit n))
    return some (n, prf')
  return none

/-- Locate an `ite`/`dite` subterm in `e` whose condition and `Decidable` instance contain no
    loose bound variables or unassigned expression metavariables. -/
partial def findFirstClosedIteCond? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if (c.isAppOfArity ``ite 5 || c.isAppOfArity ``dite 5) &&
     !(c.getArg! 1).hasLooseBVars && !(c.getArg! 2).hasLooseBVars &&
     !(c.getArg! 1).hasExprMVar && !(c.getArg! 2).hasExprMVar then
    some (c.getArg! 1, c.getArg! 2)
  else
    match c with
    | .app f a =>
      match findFirstClosedIteCond? f with
      | some res => some res
      | none => findFirstClosedIteCond? a
    | .proj _ _ s => findFirstClosedIteCond? s
    | _ => none

/-- Simplify `ite`/`dite` occurrences of `cond` in `g` using `hEq : cond = True` (`isPos = true`)
    or `hEq : cond = False` (`isPos = false`) without invoking global `[simp]` sets. -/
def simpIteCondOnGoal (g : MVarId) (hEq : Expr) (isPos : Bool) : MetaM (Option MVarId) := do
  let mut thms : SimpTheorems := {}
  thms ← thms.add (.other `_ite_cond) #[] hEq
  if isPos then
    thms ← thms.addConst ``ite_cond_eq_true
    thms ← thms.addConst ``dite_cond_eq_true
  else
    thms ← thms.addConst ``ite_cond_eq_false
    thms ← thms.addConst ``dite_cond_eq_false
  let congrThms ← Lean.Meta.getSimpCongrTheorems
  let ctx ← Lean.Meta.Simp.mkContext { decide := false } #[thms] congrThms
  let (res?, _) ← simpGoal g ctx (simprocs := #[])
  match res? with
  | none => return none
  | some (_, g') => return some g'

/-- Prove a pure `Nat` or `BitVec`-bound goal `g` by splitting `And` first, solving atomic leaves
    via `tryClosePureBasic` / `tryOmegaMeta`, case-splitting `ite`/`dite` subterms (depth ≤ 2),
    and running `tryCloseSideObligation` or closed `BitVec` unfolding only per atomic leaf. -/
partial def proveNatConjOrLeaf? (g : MVarId) (conjDepth iteDepth : Nat)
    (afterBvSimp : Bool := false) : MetaM Bool := do
  let gTy := (← g.withContext do instantiateMVars (← g.getType)).cleanupAnnotations
  if conjDepth > 0 && gTy.isAppOfArity ``And 2 then
    let sConj ← saveState
    let p := gTy.getArg! 0
    let q := gTy.getArg! 1
    let m1 ← g.withContext do mkFreshExprMVar p
    let m2 ← g.withContext do mkFreshExprMVar q
    if (← proveNatConjOrLeaf? m1.mvarId! (conjDepth - 1) iteDepth afterBvSimp) &&
       (← proveNatConjOrLeaf? m2.mvarId! (conjDepth - 1) iteDepth afterBvSimp) then
      g.assign (mkApp4 (mkConst ``And.intro) p q (← instantiateMVars m1) (← instantiateMVars m2))
      return true
    restoreState sConj
    return false
  if (← SepTacImpl.tryClosePureBasic g) then
    return true
  if (← SepTacImpl.tryOmegaMeta g) then
    return true
  if (← trySplitIteGoal? g iteDepth afterBvSimp) then
    return true
  if afterBvSimp then
    return false
  let sSide ← saveState
  match (← SepTacImpl.tryCloseSideObligation g) with
  | none => return true
  | some gAfter =>
    if (← trySplitIteGoal? gAfter iteDepth false) then
      return true
    restoreState sSide
  g.withContext do
    let prop ← instantiateMVars (← g.getType)
    if prop.hasExprMVar || (prop.find? fun s => s.isConstOf ``BitVec).isNone then
      return false
    let s ← saveState
    try
      let env ← getEnv
      let mut simpThms ← Lean.Meta.getSimpTheorems
      simpThms ← simpThms.addConst ``Nat.max_eq_max
      simpThms ← simpThms.addConst ``Nat.min_eq_min
      if env.contains ``BitVec.lt_def then
        simpThms ← simpThms.addConst ``BitVec.lt_def
      if env.contains ``BitVec.le_def then
        simpThms ← simpThms.addConst ``BitVec.le_def
      let mut unfolded : Array Name := #[]
      for cNm in prop.getUsedConstants do
        if !unfolded.contains cNm then
          if let some (.defnInfo di) := env.find? cNm then
            if di.type.cleanupAnnotations.isAppOfArity ``BitVec 1 then
              simpThms ← simpThms.addDeclToUnfold cNm
              unfolded := unfolded.push cNm
      let congrThms ← Lean.Meta.getSimpCongrTheorems
      let simprocs ← Lean.Meta.Simp.getSimprocs
      let ctx ← Lean.Meta.Simp.mkContext {} #[simpThms] congrThms
      let (res?, _) ← simpGoal g ctx (simprocs := #[simprocs])
      let closed ← match res? with
        | none => Pure.pure true
        | some (_, g') =>
          if (← g'.getType) == prop then Pure.pure false
          else proveNatConjOrLeaf? g' 12 iteDepth true
      if closed then
        return true
      restoreState s
      return false
    catch _ =>
      restoreState s
      return false
where
  trySplitIteGoal? (gIte : MVarId) (d : Nat) (afterBv : Bool) : MetaM Bool := do
    match d with
    | 0 => return false
    | d' + 1 =>
      gIte.withContext do
        let ty ← instantiateMVars (← gIte.getType)
        if ty.hasExprMVar || (ty.find? fun s => s.isConstOf ``ite || s.isConstOf ``dite).isNone then
          return false
        let some (cond, decInst) := findFirstClosedIteCond? ty
          | return false
        let s ← saveState
        try
          let mPos ← mkFreshExprSyntheticOpaqueMVar (← mkArrow cond ty)
          let (fvPos, gPos0) ← mPos.mvarId!.intro `_hc
          let posOk ← gPos0.withContext do
            let hEqTrue := mkApp2 (mkConst ``eq_true) cond (mkFVar fvPos)
            match (← simpIteCondOnGoal gPos0 hEqTrue true) with
            | none => Pure.pure true
            | some gPos1 =>
              if (← gPos1.getType) == ty then Pure.pure false
              else proveNatConjOrLeaf? gPos1 12 d' afterBv
          if !posOk then
            restoreState s
            return false
          let mNeg ← mkFreshExprSyntheticOpaqueMVar (← mkArrow (mkNot cond) ty)
          let (fvNeg, gNeg0) ← mNeg.mvarId!.intro `_hnc
          let negOk ← gNeg0.withContext do
            let hEqFalse := mkApp2 (mkConst ``eq_false) cond (mkFVar fvNeg)
            match (← simpIteCondOnGoal gNeg0 hEqFalse false) with
            | none => Pure.pure true
            | some gNeg1 =>
              if (← gNeg1.getType) == ty then Pure.pure false
              else proveNatConjOrLeaf? gNeg1 12 d' afterBv
          if !negOk then
            restoreState s
            return false
          gIte.assign (mkAppN (mkConst ``Decidable.byCases [Level.zero])
            #[cond, ty, decInst, ← instantiateMVars mPos, ← instantiateMVars mNeg])
          return true
        catch _ =>
          restoreState s
          return false

/-- Prove a pure `Nat` or `BitVec`-bound proposition (`a ≤ b`, `a = b`, `bv < threshold`,
    conditional `ite`/`dite` bounds, etc.) via per-conjunct `rfl`/`omega`/`simp` + `ite` split. -/
def proveNatSideProp? (propExpr : Expr) : MetaM (Option Expr) := do
  let prop ← instantiateMVars propExpr
  let m ← mkFreshExprMVar prop
  if (← proveNatConjOrLeaf? m.mvarId! 24 2) then
    return some (← instantiateMVars m)
  return none

/-- Construct a `decide` proof of `prop` only when `decide prop` definitionally reduces to `true`
    in `MetaM`, rolling back and returning `none` when `prop` is false or lacks `Decidable`. -/
def mkCheckedDecideProof? (prop : Expr) : MetaM (Option Expr) := do
  let s ← saveState
  try
    let d ← mkDecide prop
    if (← isDefEq d (mkConst ``Bool.true)) then
      return some (← mkDecideProof prop)
    restoreState s
    return none
  catch _ =>
    restoreState s
    return none

/-- Prove `sz.isAligned ea = true` via closed `decide`, `.B8`, local hypotheses,
    `proveSpMod16Zero?`, `proveNatSideProp?` (`ea.toNat % sz.bytes = 0`), or `±` / `*` / `<<<` decomposition. -/
partial def proveMemWidthAligned? (szExpr eaExpr : Expr) (depth : Nat := 6) : MetaM (Option Expr) := do
  let sz ← instantiateMVars szExpr
  let ea ← instantiateMVars eaExpr
  let boolTrue := mkConst ``Bool.true
  let goalProp ← mkEq (mkApp2 (mkConst ``Arm64.MemWidth.isAligned) sz ea) boolTrue
  if !sz.hasFVar && !sz.hasMVar && !ea.hasFVar && !ea.hasMVar then
    if let some prf ← mkCheckedDecideProof? goalProp then
      return some prf
  if (← whnf sz).isConstOf ``Arm64.MemWidth.B8 then
    return some (← mkExpectedTypeHint
      (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) boolTrue) goalProp)
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      let ty := (← instantiateMVars decl.type).cleanupAnnotations
      if ty == goalProp then
        return some decl.toExpr
      if !ty.hasMVar && (← withReducibleAndInstances <| isDefEq ty goalProp) then
        return some decl.toExpr
  if let some hMod16 ← proveSpMod16Zero? ea then
    let raw := mkApp3 (mkConst ``memWidth_isAligned_of_mod16) sz ea hMod16
    return some (← mkExpectedTypeHint raw goalProp)
  let szBytesRaw := mkApp (mkConst ``Arm64.MemWidth.bytes) sz
  let szBytesClean ← match (← evalClosedNat? szBytesRaw) with
    | some b => Pure.pure (mkNatLit b)
    | none => Pure.pure szBytesRaw
  let eaToNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) ea
  let modGoalClean ← mkEq (← mkAppM ``HMod.hMod #[eaToNat, szBytesClean]) (mkNatLit 0)
  if let some hMod0 ← proveNatSideProp? modGoalClean then
    let modGoalRaw ← mkEq (← mkAppM ``HMod.hMod #[eaToNat, szBytesRaw]) (mkNatLit 0)
    let hMod ← mkExpectedTypeHint hMod0 modGoalRaw
    let raw := mkApp3 (mkConst ``memWidth_isAligned_of_mod) sz ea hMod
    return some (← mkExpectedTypeHint raw goalProp)
  if depth > 0 then
    let c := ea.cleanupAnnotations
    if let some (x, y) := asBv64Add? c then
      if let (some hx, some hy) :=
          (← proveMemWidthAligned? sz x (depth - 1), ← proveMemWidthAligned? sz y (depth - 1)) then
        let raw := mkApp5 (mkConst ``memWidth_isAligned_add) sz x y hx hy
        return some (← mkExpectedTypeHint raw goalProp)
    if let some (x, y) := asBv64Sub? c then
      if let (some hx, some hy) :=
          (← proveMemWidthAligned? sz x (depth - 1), ← proveMemWidthAligned? sz y (depth - 1)) then
        let raw := mkApp5 (mkConst ``memWidth_isAligned_sub) sz x y hx hy
        return some (← mkExpectedTypeHint raw goalProp)
    if let some (x, y) := asBv64Mul? c then
      if let some hx ← proveMemWidthAligned? sz x (depth - 1) then
        let raw := mkApp4 (mkConst ``memWidth_isAligned_mul_left) sz x y hx
        return some (← mkExpectedTypeHint raw goalProp)
      if let some hy ← proveMemWidthAligned? sz y (depth - 1) then
        let raw := mkApp4 (mkConst ``memWidth_isAligned_mul_right) sz x y hy
        return some (← mkExpectedTypeHint raw goalProp)
    if c.isAppOfArity ``HShiftLeft.hShiftLeft 6 then
      let rhsTy := (c.getArg! 1).cleanupAnnotations
      let x := c.getArg! 4
      let s := c.getArg! 5
      let oneBv := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit 1)
      if rhsTy.isConstOf ``Nat then
        let oneSh ← mkAppM ``HShiftLeft.hShiftLeft #[oneBv, s]
        if let some hs ← proveMemWidthAligned? sz oneSh (depth - 1) then
          let raw := mkApp4 (mkConst ``memWidth_isAligned_shiftLeft_nat) sz x s hs
          return some (← mkExpectedTypeHint raw goalProp)
      else if rhsTy.isAppOfArity ``BitVec 1 then
        let sNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) s
        let oneSh ← mkAppM ``HShiftLeft.hShiftLeft #[oneBv, sNat]
        if let some hs ← proveMemWidthAligned? sz oneSh (depth - 1) then
          let raw := mkApp4 (mkConst ``memWidth_isAligned_shiftLeft_bv) sz x s hs
          return some (← mkExpectedTypeHint raw goalProp)
    if c.isAppOfArity ``BitVec.shiftLeft 3 then
      let x := c.getArg! 1
      let s := c.getArg! 2
      let oneBv := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit 1)
      let oneSh ← mkAppM ``HShiftLeft.hShiftLeft #[oneBv, s]
      if let some hs ← proveMemWidthAligned? sz oneSh (depth - 1) then
        let raw := mkApp4 (mkConst ``memWidth_isAligned_shiftLeft_nat) sz x s hs
        return some (← mkExpectedTypeHint raw goalProp)
    if c.isAppOfArity ``BitVec.ofNat 2 then
      let nExpr := (c.getArg! 1).cleanupAnnotations
      if let some (a, b) := asNatAddBin? nExpr then
        let bvA := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) a
        let bvB := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) b
        if let (some ha, some hb) :=
            (← proveMemWidthAligned? sz bvA (depth - 1), ← proveMemWidthAligned? sz bvB (depth - 1)) then
          let raw := mkApp5 (mkConst ``memWidth_isAligned_ofNat_add) sz a b ha hb
          return some (← mkExpectedTypeHint raw goalProp)
      if let some (m, n) := asNatMulBin? nExpr then
        let bvM := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) m
        if let some hm ← proveMemWidthAligned? sz bvM (depth - 1) then
          let raw := mkApp4 (mkConst ``memWidth_isAligned_ofNat_mul_left) sz m n hm
          return some (← mkExpectedTypeHint raw goalProp)
        let bvN := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) n
        if let some hn ← proveMemWidthAligned? sz bvN (depth - 1) then
          let raw := mkApp4 (mkConst ``memWidth_isAligned_ofNat_mul_right) sz m n hn
          return some (← mkExpectedTypeHint raw goalProp)
  return none

partial def proveAlignedBoolAux? (bExpr : Expr) : MetaM (Option Expr) := do
  let bc := bExpr.cleanupAnnotations
  let boolTrue := mkConst ``Bool.true
  if bc.isConstOf ``Bool.true then
    return some (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) boolTrue)
  if bc.isAppOfArity ``and 2 then
    let b1 := bc.getArg! 0
    let b2 := bc.getArg! 1
    if let (some h1, some h2) := (← proveAlignedBoolAux? b1, ← proveAlignedBoolAux? b2) then
      return some (mkApp4 (mkConst ``and_eq_true_intro) b1 b2 h1 h2)
  if bc.isAppOfArity ``MachineRegs.spAligned 1 then
    let rbArg := bc.getArg! 0
    let (a34, _) := extractMachineRegsFields rbArg
    let spExpr := getMachineRegsSp a34 rbArg
    if let some hMod16 ← proveSpMod16Zero? spExpr then
      return some (mkApp2 (mkConst ``spAligned_of_mod16) rbArg hMod16)
  if bc.isAppOfArity ``Arm64.MemWidth.isAligned 2 then
    let sz := bc.getArg! 0
    let ea := bc.getArg! 1
    let (eaNorm, hEaNorm) ← simpValExpr ea
    if let some hAl ← proveMemWidthAligned? sz eaNorm then
      if eaNorm == ea then
        return some hAl
      let hCongr ← mkCongrArg (mkApp (mkConst ``Arm64.MemWidth.isAligned) sz) hEaNorm
      return some (← mkEqTrans hCongr hAl)
  if !bc.hasFVar && !bc.hasMVar then
    if let some prf ← mkCheckedDecideProof? (← mkEq bExpr boolTrue) then
      return some prf
  return none

/-- Discharge `fnName inst rb = true` (for `checkMemSPAligned` or `checkAtomicAligned`) in `O(1)`
    per untouched register using template evaluation + `proveAlignedBoolAux?`. -/
def proveAlignedBoolCheck (fnName : Name) (instExpr rbExpr : Expr) : MetaM Expr := do
  let (a34, sv32, _, hEta?) ← mkMachineRegsEtaProof rbExpr
  let actuals66 := a34 ++ sv32
  let evalCtx ← buildEvalSimpCtx
  let (lamOut, lamPrf) ← withTemplateMachineRegs fun xs tmplRb => do
    let lhs := mkApp2 (mkConst fnName) instExpr tmplRb
    let (out, hSimp) ← runSimpWith lhs evalCtx
    return (← mkLambdaFVars xs out, ← mkLambdaFVars xs hSimp)
  let remBool := lamOut.beta actuals66
  let hMid0 := mkAppN lamPrf actuals66
  let hMid ← match hEta? with
    | none => Pure.pure hMid0
    | some hEta =>
      let hLhs ← mkCongrArg (mkApp (mkConst fnName) instExpr) hEta
      mkEqTrans hLhs hMid0
  if let some hRem ← proveAlignedBoolAux? remBool then
    return (← mkEqTrans hMid hRem)
  throwError "sym_step: could not prove alignment condition `{remBool} = true` for `{instExpr}`"

def proveCheckMemSPAligned (instExpr rbExpr : Expr) : MetaM Expr :=
  proveAlignedBoolCheck ``checkMemSPAligned instExpr rbExpr

def proveCheckAtomicAligned (instExpr rbExpr : Expr) : MetaM Expr :=
  proveAlignedBoolCheck ``checkAtomicAligned instExpr rbExpr

/-- Simplify `Carbon.Pure.readSlice fullBs offSlice width` across `++` chunks before decoding
    register values, returning `(sliceClean, hEq : readSlice fullBs offSlice width = sliceClean)`. -/
partial def simplifyReadSlice (fullBs : Expr) (offSlice width : Nat) : MetaM (Expr × Expr) := do
  let raw := mkApp3 (mkConst ``Carbon.Pure.readSlice) fullBs (mkNatLit offSlice) (mkNatLit width)
  let deep ← isDeepSliceMode
  if deep && offSlice == 0 then
    if let some (lenFull, hLenFull) ← proveByteListLength? fullBs then
      if lenFull == width then
        let hStep := mkApp3 (mkConst ``readSlice_zero_full) fullBs (mkNatLit width) hLenFull
        return (fullBs, hStep)
  let c := fullBs.cleanupAnnotations
  if c.isAppOfArity ``List.cons 3 && offSlice >= 1 then
    let b := c.getArg! 1
    let rest := c.getArg! 2
    let hLe ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit 1, mkNatLit offSlice])
    let hStep := mkApp5 (mkConst ``readSlice_cons_of_pos)
      b rest (mkNatLit offSlice) (mkNatLit width) hLe
    let (restClean, hRest) ← simplifyReadSlice rest (offSlice - 1) width
    return (restClean, ← mkEqTrans hStep hRest)
  if c.isAppOfArity ``HAppend.hAppend 6 || c.isAppOfArity ``List.append 3 then
    let args := c.getAppArgs
    let chunk := args[args.size - 2]!
    let rest := args[args.size - 1]!
    if let some (lenChunk, hLenChunk) ← proveByteListLength? chunk then
      if deep && offSlice + width ≤ lenChunk then
        let hLe ← mkDecideProof
          (← mkAppM ``LE.le #[← mkAppM ``HAdd.hAdd #[mkNatLit offSlice, mkNatLit width], mkNatLit lenChunk])
        let hStep := mkAppN (mkConst ``readSlice_append_left_of_le)
          #[chunk, rest, mkNatLit lenChunk, mkNatLit offSlice, mkNatLit width, hLenChunk, hLe]
        let (chunkClean, hChunk) ← simplifyReadSlice chunk offSlice width
        let hJoined ← mkEqTrans hStep hChunk
        return (chunkClean, hJoined)
      if lenChunk > 0 && lenChunk ≤ offSlice then
        let hLe ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit lenChunk, mkNatLit offSlice])
        let hStep := mkAppN (mkConst ``readSlice_append_right_of_le)
          #[chunk, rest, mkNatLit lenChunk, mkNatLit offSlice, mkNatLit width, hLenChunk, hLe]
        let (restClean, hRest) ← simplifyReadSlice rest (offSlice - lenChunk) width
        let hJoined ← mkEqTrans hStep hRest
        return (restClean, hJoined)
      if deep && offSlice < lenChunk && lenChunk < offSlice + width then
        let leftW := lenChunk - offSlice
        let rightW := offSlice + width - lenChunk
        let h1 ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit offSlice, mkNatLit lenChunk])
        let h2 ← mkDecideProof
          (← mkAppM ``LE.le #[mkNatLit lenChunk, ← mkAppM ``HAdd.hAdd #[mkNatLit offSlice, mkNatLit width]])
        let hStep := mkAppN (mkConst ``readSlice_append_span_of_le)
          #[chunk, rest, mkNatLit lenChunk, mkNatLit offSlice, mkNatLit width, hLenChunk, h1, h2]
        let (leftClean, hLeft) ← simplifyReadSlice chunk offSlice leftW
        let (rightClean, hRight) ← simplifyReadSlice rest 0 rightW
        let outExpr ← mkAppM ``HAppend.hAppend #[leftClean, rightClean]
        let rhsStep := (← inferType hStep).getArg! 2
        let rhsArgs := rhsStep.cleanupAnnotations.getAppArgs
        let appendHead := mkAppN rhsStep.cleanupAnnotations.getAppFn (rhsArgs.extract 0 (rhsArgs.size - 2))
        let rawL := rhsArgs[rhsArgs.size - 2]!
        let rawR := rhsArgs[rhsArgs.size - 1]!
        let hLAdapt ← mkExpectedTypeHint hLeft (← mkEq rawL leftClean)
        let hRAdapt ← mkExpectedTypeHint hRight (← mkEq rawR rightClean)
        let hCongr ← mkCongr (← mkCongrArg appendHead hLAdapt) hRAdapt
        let hJoined ← mkEqTrans hStep hCongr
        return (outExpr, hJoined)
  simpValExpr raw

/-- Simplify `Carbon.Pure.writeSlice fullBs offSlice newBs` across `++` chunks so multi-field
    stack/struct stores stay flat `leBytes64 v0 ++ leBytes64 v1` rather than nested `writeSlice`s. -/
partial def simplifyWriteSlice (fullBs : Expr) (offSlice : Nat) (newBs : Expr) (newLen : Nat) :
    MetaM (Expr × Expr) := do
  let raw := mkApp3 (mkConst ``Carbon.Pure.writeSlice) fullBs (mkNatLit offSlice) newBs
  let deep ← isDeepSliceMode
  if offSlice == 0 then
    if let some (lenFull, hLenFull) ← proveByteListLength? fullBs then
      if lenFull == newLen then
        if let some (_, hLenNew) ← proveByteListLength? newBs then
          let hEqLen ← mkEqTrans hLenFull (← mkEqSymm hLenNew)
          let hStep := mkApp3 (mkConst ``writeSlice_zero_exact) fullBs newBs hEqLen
          return (newBs, hStep)
  let c := fullBs.cleanupAnnotations
  if c.isAppOfArity ``HAppend.hAppend 6 || c.isAppOfArity ``List.append 3 then
    let args := c.getAppArgs
    let chunk := args[args.size - 2]!
    let rest := args[args.size - 1]!
    if let some (lenChunk, hLenChunk) ← proveByteListLength? chunk then
      if offSlice == 0 && lenChunk == newLen then
        if let some (_, hLenNew) ← proveByteListLength? newBs then
          let hEqLen ← mkEqTrans hLenChunk (← mkEqSymm hLenNew)
          let hStep := mkApp4 (mkConst ``writeSlice_append_left_exact) chunk rest newBs hEqLen
          let outExpr ← mkAppM ``HAppend.hAppend #[newBs, rest]
          return (outExpr, hStep)
      if deep && offSlice + newLen ≤ lenChunk then
        if let some (_, hLenNew) ← proveByteListLength? newBs then
          let hLe ← mkDecideProof
            (← mkAppM ``LE.le #[← mkAppM ``HAdd.hAdd #[mkNatLit offSlice, mkNatLit newLen], mkNatLit lenChunk])
          let hStep := mkAppN (mkConst ``writeSlice_append_left_of_le)
            #[chunk, rest, newBs, mkNatLit lenChunk, mkNatLit newLen, mkNatLit offSlice,
              hLenChunk, hLenNew, hLe]
          let (chunkClean, hChunk) ← simplifyWriteSlice chunk offSlice newBs newLen
          let appendRestFn ← withLocalDeclD `_ws byteListType fun z => do
            mkLambdaFVars #[z] (← mkAppM ``HAppend.hAppend #[z, rest])
          let hCongr ← mkCongrArg appendRestFn hChunk
          let hJoined ← mkEqTrans hStep hCongr
          let outExpr ← mkAppM ``HAppend.hAppend #[chunkClean, rest]
          return (outExpr, hJoined)
      if lenChunk > 0 && lenChunk ≤ offSlice then
        let hLe ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit lenChunk, mkNatLit offSlice])
        let hStep := mkAppN (mkConst ``writeSlice_append_right_of_le)
          #[chunk, rest, newBs, mkNatLit lenChunk, mkNatLit offSlice, hLenChunk, hLe]
        let (restClean, hRest) ← simplifyWriteSlice rest (offSlice - lenChunk) newBs newLen
        let appendChunkFn ← withLocalDeclD `_ws byteListType fun z => do
          mkLambdaFVars #[z] (← mkAppM ``HAppend.hAppend #[chunk, z])
        let hCongr ← mkCongrArg appendChunkFn hRest
        let hJoined ← mkEqTrans hStep hCongr
        let outExpr ← mkAppM ``HAppend.hAppend #[chunk, restClean]
        return (outExpr, hJoined)
      if deep && offSlice < lenChunk && lenChunk < offSlice + newLen then
        if let some (_, hLenNew) ← proveByteListLength? newBs then
          let leftLen := lenChunk - offSlice
          let rightLen := offSlice + newLen - lenChunk
          let h1 ← mkDecideProof (← mkAppM ``LT.lt #[mkNatLit offSlice, mkNatLit lenChunk])
          let h2 ← mkDecideProof
            (← mkAppM ``LT.lt #[mkNatLit lenChunk, ← mkAppM ``HAdd.hAdd #[mkNatLit offSlice, mkNatLit newLen]])
          let hStep := mkAppN (mkConst ``writeSlice_append_span_of_le)
            #[chunk, rest, newBs, mkNatLit lenChunk, mkNatLit newLen, mkNatLit offSlice,
              hLenChunk, hLenNew, h1, h2]
          let (pLeftClean, hPLeft) ← simplifyReadSlice newBs 0 leftLen
          let (pRightClean, hPRight) ← simplifyReadSlice newBs leftLen rightLen
          let rhsStep := (← inferType hStep).getArg! 2
          let rhsArgs := rhsStep.cleanupAnnotations.getAppArgs
          let appendHead := mkAppN rhsStep.cleanupAnnotations.getAppFn (rhsArgs.extract 0 (rhsArgs.size - 2))
          let rawWsL := rhsArgs[rhsArgs.size - 2]!
          let rawWsR := rhsArgs[rhsArgs.size - 1]!
          let rawPatchL := rawWsL.cleanupAnnotations.getArg! 2
          let rawPatchR := rawWsR.cleanupAnnotations.getArg! 2
          let hPLAdapt ← mkExpectedTypeHint hPLeft (← mkEq rawPatchL pLeftClean)
          let hPRAdapt ← mkExpectedTypeHint hPRight (← mkEq rawPatchR pRightClean)
          let hWsL1 ← mkCongrArg (mkApp2 (mkConst ``Carbon.Pure.writeSlice) chunk (mkNatLit offSlice)) hPLAdapt
          let hWsR1 ← mkCongrArg (mkApp2 (mkConst ``Carbon.Pure.writeSlice) rest (mkNatLit 0)) hPRAdapt
          let (leftClean, hWsL2) ← simplifyWriteSlice chunk offSlice pLeftClean leftLen
          let (rightClean, hWsR2) ← simplifyWriteSlice rest 0 pRightClean rightLen
          let hLeftTot ← mkEqTrans hWsL1 hWsL2
          let hRightTot ← mkEqTrans hWsR1 hWsR2
          let hCongr ← mkCongr (← mkCongrArg appendHead hLeftTot) hRightTot
          let hJoined ← mkEqTrans hStep hCongr
          let outExpr ← mkAppM ``HAppend.hAppend #[leftClean, rightClean]
          return (outExpr, hJoined)
  return (raw, mkApp2 (mkConst ``Eq.refl [Level.one]) byteListType raw)

/-! ### 2.6 Template-Abstracted Instruction Evaluators (`Pure`, `MemRead`, `MemWrite`) -/

inductive PureEvalOutcome where
  | notPure
  | symbolicBranch (condClean : Expr) (rawCond : Expr) (hCondEq : Expr)
  | ok (nextPc : Expr) (rbNorm : Expr) (hEval : Expr)

def prodBv64RegsType : Expr :=
  mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs)

def optProdBv64RegsType : Expr :=
  mkApp (mkConst ``Option [Level.zero]) prodBv64RegsType

def mkSomePairBv64Regs (pc rb : Expr) : Expr :=
  mkApp2 (mkConst ``Option.some [Level.zero]) prodBv64RegsType
    (mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs) pc rb)

/-- Evaluate `evalPureInstr? pc inst rb` in `O(1)` per untouched register, normalizing `nextPc`
    and `rb'` and detecting unresolved symbolic conditional branches. -/
def evalPureStepMeta (baseExpr pcExpr instExpr rbExpr : Expr) (curOff : Nat) :
    MetaM PureEvalOutcome := do
  let (a34, sv32, mkRb, hEta?) ← mkMachineRegsEtaProof rbExpr
  let actuals66 := a34 ++ sv32
  let allActuals := #[pcExpr] ++ actuals66
  let rbForMid := if hEta?.isSome then mkRb else rbExpr
  let evalCtx ← buildEvalSimpCtx
  -- Stage 1: evaluate over `_rpc` + 66 register fvars
  let tmplRes? ← withLocalDeclD `_rpc bv64Type fun pcVar =>
    withTemplateMachineRegs fun xs tmplRb => do
      let lhs := mkApp3 (mkConst ``evalPureInstr?) pcVar instExpr tmplRb
      let (out, hSimp?) ← runSimpWithDefEqOpt lhs evalCtx
      let outC := out.cleanupAnnotations
      if outC.isAppOfArity ``Option.none 1 then
        return none
      if outC.isAppOfArity ``Option.some 2 then
        let pair := (outC.getArg! 1).cleanupAnnotations
        if pair.isAppOfArity ``Prod.mk 4 then
          let tPc := pair.getArg! 2
          let tRb := pair.getArg! 3
          let tRbC := tRb.cleanupAnnotations
          let mut chg : Array Bool := Array.replicate 66 false
          if tRbC.isAppOfArity ``MachineRegs.mk 35 &&
             (tRbC.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
            let rArgs := tRbC.getAppArgs
            let sArgs := (rArgs[34]!.cleanupAnnotations).getAppArgs
            chg := Array.mkEmpty 66
            for i in [0 : 34] do chg := chg.push (rArgs[i]! != xs[i]!)
            for j in [0 : 32] do chg := chg.push (sArgs[j]! != xs[34 + j]!)
          let allVars := #[pcVar] ++ xs
          let pcMid := tPc.replaceFVars allVars allActuals
          let rbMid := tRbC.replaceFVars allVars allActuals
          let lamPrf? ← hSimp?.mapM (mkLambdaFVars allVars)
          return some (pcMid, rbMid, lamPrf?, chg)
      return none
  let some (pcMid, rbMid, lamPrf?, changed66) := tmplRes?
    | return .notPure
  let hMid0 ← match lamPrf? with
    | some lamPrf => Pure.pure (mkAppN lamPrf allActuals)
    | none =>
      let rhsInst := mkSomePairBv64Regs pcMid rbMid
      let lhsInst := mkApp3 (mkConst ``evalPureInstr?) pcExpr instExpr rbForMid
      mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) optProdBv64RegsType rhsInst)
        (← mkEq lhsInst rhsInst)
  let hMid ← match hEta? with
    | none => Pure.pure hMid0
    | some hEta =>
      let hLhs ← mkCongrArg (mkApp2 (mkConst ``evalPureInstr?) pcExpr instExpr) hEta
      mkEqTrans hLhs hMid0
  -- Stage 2: check if `pcMid` is a conditional branch `ite (rawCond = true) taken fall`
  let mut pcForNorm := pcMid
  let mut hPreNorm? : Option Expr := none
  let pcMidC := pcMid.cleanupAnnotations
  if pcMidC.isAppOfArity ``ite 5 then
    let propCond := (pcMidC.getArg! 1).cleanupAnnotations
    -- Extract boolean condition `rawCond` from `rawCond = true`
    if propCond.isAppOfArity ``Eq 3 &&
       (propCond.getArg! 0).cleanupAnnotations.isConstOf ``Bool &&
       (propCond.getArg! 2).cleanupAnnotations.isConstOf ``Bool.true then
      let rawCond := propCond.getArg! 1
      let (condClean, hCondEq) ← simpValExpr rawCond
      let condC := condClean.cleanupAnnotations
      if condC.isConstOf ``Bool.true then
        pcForNorm := pcMidC.getArg! 3
        hPreNorm? := some (mkApp6 (mkConst ``ite_bool_eq_true_of_true)
          (pcMidC.getArg! 0) rawCond (pcMidC.getArg! 2) (pcMidC.getArg! 3) (pcMidC.getArg! 4) hCondEq)
      else if condC.isConstOf ``Bool.false then
        pcForNorm := pcMidC.getArg! 4
        hPreNorm? := some (mkApp6 (mkConst ``ite_bool_eq_true_of_false)
          (pcMidC.getArg! 0) rawCond (pcMidC.getArg! 2) (pcMidC.getArg! 3) (pcMidC.getArg! 4) hCondEq)
      else if !condC.hasFVar && !condC.hasMVar then
        let condW ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) do
          whnf condC
        if condW.isConstOf ``Bool.true then
          let hDef ← mkExpectedTypeHint
            (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true))
            (← mkEq condClean (mkConst ``Bool.true))
          let hTrue ← mkEqTrans hCondEq hDef
          pcForNorm := pcMidC.getArg! 3
          hPreNorm? := some (mkApp6 (mkConst ``ite_bool_eq_true_of_true)
            (pcMidC.getArg! 0) rawCond (pcMidC.getArg! 2) (pcMidC.getArg! 3) (pcMidC.getArg! 4) hTrue)
        else if condW.isConstOf ``Bool.false then
          let hDef ← mkExpectedTypeHint
            (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.false))
            (← mkEq condClean (mkConst ``Bool.false))
          let hFalse ← mkEqTrans hCondEq hDef
          pcForNorm := pcMidC.getArg! 4
          hPreNorm? := some (mkApp6 (mkConst ``ite_bool_eq_true_of_false)
            (pcMidC.getArg! 0) rawCond (pcMidC.getArg! 2) (pcMidC.getArg! 3) (pcMidC.getArg! 4) hFalse)
        else
          return .symbolicBranch condClean rawCond hCondEq
      else
        return .symbolicBranch condClean rawCond hCondEq
  let (pcNorm, hPcNorm0) ← normNextPc baseExpr curOff pcForNorm
  let hPcNorm ← match hPreNorm? with
    | none => Pure.pure hPcNorm0
    | some hPre => mkEqTrans hPre hPcNorm0
  -- Double check if `pcNorm` still contains top-level `ite`
  if pcNorm.cleanupAnnotations.isAppOfArity ``ite 5 then
    let propCond := (pcNorm.cleanupAnnotations.getArg! 1).cleanupAnnotations
    let rawCond := if propCond.isAppOfArity ``Eq 3 then propCond.getArg! 1 else propCond
    let (condClean, hCondEq) ← simpValExpr rawCond
    return .symbolicBranch condClean rawCond hCondEq
  let rbMidC := rbMid.cleanupAnnotations
  let (rbNorm, hRbNorm?) ←
    if rbMidC.isAppOfArity ``MachineRegs.mk 35 &&
       (rbMidC.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
      let mArgs := rbMidC.getAppArgs
      simpChangedRegsFields (mArgs.extract 0 34) (mArgs[34]!.cleanupAnnotations.getAppArgs) changed66
    else
      let (rn, hn) ← normMachineRegsCore rbMid
      Pure.pure (rn, some hn)
  -- Combine `hPcNorm : pcMid = pcNorm` and `hRbNorm? : rbMid = rbNorm` into `some (pcMid, rbMid) = some (pcNorm, rbNorm)`
  let mut pairUpdates : Array (Option (Expr × Expr)) := #[]
  if pcNorm == pcMid then
    pairUpdates := pairUpdates.push none
  else
    pairUpdates := pairUpdates.push (some (pcNorm, hPcNorm))
  pairUpdates := pairUpdates.push (hRbNorm?.map fun h => (rbNorm, h))
  let (_, hPair?) ← mkSparseCongr
    (mkApp2 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs))
    #[pcMid, rbMid] pairUpdates
  let hEvalFinal ← match hPair? with
    | none => Pure.pure hMid
    | some hPair =>
      let hSome ← mkCongrArg (mkApp (mkConst ``Option.some [Level.zero]) prodBv64RegsType) hPair
      mkEqTrans hMid hSome
  return .ok pcNorm rbNorm hEvalFinal

/-- Evaluate `evalMemReadAddr? pc inst rb` in `O(1)` per untouched register, returning
    `some (eaNorm, widthNat, hAd : evalMemReadAddr? pc inst rb = some (eaNorm, widthNat))`. -/
def evalMemReadAddrMeta? (pcExpr instExpr rbExpr : Expr) :
    MetaM (Option (Expr × Nat × Expr)) := do
  let (a34, sv32, mkRb, hEta?) ← mkMachineRegsEtaProof rbExpr
  let actuals66 := a34 ++ sv32
  let allActuals := #[pcExpr] ++ actuals66
  let rbForMid := if hEta?.isSome then mkRb else rbExpr
  let evalCtx ← buildEvalSimpCtx
  let tmplRes? ← withLocalDeclD `_rpc bv64Type fun pcVar =>
    withTemplateMachineRegs fun xs tmplRb => do
      let lhs := mkApp3 (mkConst ``evalMemReadAddr?) pcVar instExpr tmplRb
      let (out, hSimp?) ← runSimpWithDefEqOpt lhs evalCtx
      let outC := out.cleanupAnnotations
      if outC.isAppOfArity ``Option.some 2 then
        let pair := (outC.getArg! 1).cleanupAnnotations
        if pair.isAppOfArity ``Prod.mk 4 then
          let tEa := pair.getArg! 2
          let tW := pair.getArg! 3
          if let some wNat ← evalClosedNat? tW then
            let allVars := #[pcVar] ++ xs
            let eaMid := tEa.replaceFVars allVars allActuals
            let lamPrf? ← hSimp?.mapM (mkLambdaFVars allVars)
            return some (eaMid, wNat, lamPrf?)
      return none
  let some (eaMid, wNat, lamPrf?) := tmplRes?
    | return none
  let prodTy := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) bv64Type (mkConst ``Nat)
  let hMid0 ← match lamPrf? with
    | some lamPrf => Pure.pure (mkAppN lamPrf allActuals)
    | none =>
      let optTy := mkApp (mkConst ``Option [Level.zero]) prodTy
      let rhsInst := mkApp2 (mkConst ``Option.some [Level.zero]) prodTy
        (mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``Nat) eaMid (mkNatLit wNat))
      let lhsInst := mkApp3 (mkConst ``evalMemReadAddr?) pcExpr instExpr rbForMid
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optTy rhsInst) (← mkEq lhsInst rhsInst)
  let hMid ← match hEta? with
    | none => Pure.pure hMid0
    | some hEta =>
      let hLhs ← mkCongrArg (mkApp2 (mkConst ``evalMemReadAddr?) pcExpr instExpr) hEta
      mkEqTrans hLhs hMid0
  let (eaNorm, hEaNorm) ← simpValExpr eaMid
  if eaNorm == eaMid then
    return some (eaNorm, wNat, hMid)
  let wLit := mkNatLit wNat
  let fnExpr ← withLocalDeclD `_ea bv64Type fun z => do
    let p := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``Nat) z wLit
    mkLambdaFVars #[z] (mkApp2 (mkConst ``Option.some [Level.zero]) prodTy p)
  let hRhs ← mkCongrArg fnExpr hEaNorm
  let hFinal ← mkEqTrans hMid hRhs
  return some (eaNorm, wNat, hFinal)

/-- Evaluate `evalMemReadFinish? pc inst rb sliceRaw` in `O(1)` per untouched register,
    simplifying `sliceRaw` via `hSliceEq? : Option (sliceRaw = sliceClean)` first! -/
def evalMemReadFinishMeta (baseExpr pcExpr instExpr rbExpr sliceRaw sliceClean : Expr)
    (hSliceEq? : Option Expr) (curOff : Nat) : MetaM (Expr × Expr × Expr) := do
  let (a34, sv32, mkRb, hEta?) ← mkMachineRegsEtaProof rbExpr
  let actuals66 := a34 ++ sv32
  let allActuals := #[pcExpr, sliceClean] ++ actuals66
  let rbForMid := if hEta?.isSome then mkRb else rbExpr
  let evalCtx ← buildEvalSimpCtx
  let tmplRes? ← withLocalDeclD `_rpc bv64Type fun pcVar =>
    withLocalDeclD `_rbs byteListType fun bsVar =>
      withTemplateMachineRegs fun xs tmplRb => do
        let lhs := mkApp4 (mkConst ``evalMemReadFinish?) pcVar instExpr tmplRb bsVar
        let (out, hSimp?) ← runSimpWithDefEqOpt lhs evalCtx
        let outC := out.cleanupAnnotations
        if outC.isAppOfArity ``Option.some 2 then
          let pair := (outC.getArg! 1).cleanupAnnotations
          if pair.isAppOfArity ``Prod.mk 4 then
            let tPc := pair.getArg! 2
            let tRb := (pair.getArg! 3).cleanupAnnotations
            let mut chg : Array Bool := Array.replicate 66 false
            if tRb.isAppOfArity ``MachineRegs.mk 35 &&
               (tRb.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
              let rArgs := tRb.getAppArgs
              let sArgs := (rArgs[34]!.cleanupAnnotations).getAppArgs
              chg := Array.mkEmpty 66
              for i in [0 : 34] do chg := chg.push (rArgs[i]! != xs[i]!)
              for j in [0 : 32] do chg := chg.push (sArgs[j]! != xs[34 + j]!)
            let allVars := #[pcVar, bsVar] ++ xs
            let pcMid := tPc.replaceFVars allVars allActuals
            let rbMid := tRb.replaceFVars allVars allActuals
            let lamPrf? ← hSimp?.mapM (mkLambdaFVars allVars)
            return some (pcMid, rbMid, lamPrf?, chg)
        return none
  let some (pcMid, rbMid, lamPrf?, changed66) := tmplRes?
    | throwError "sym_step: evalMemReadFinish? failed to reduce on {instExpr}"
  let hMid0 ← match lamPrf? with
    | some lamPrf => Pure.pure (mkAppN lamPrf allActuals)
    | none =>
      let rhsInst := mkSomePairBv64Regs pcMid rbMid
      let lhsInst := mkApp4 (mkConst ``evalMemReadFinish?) pcExpr instExpr rbForMid sliceClean
      mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) optProdBv64RegsType rhsInst)
        (← mkEq lhsInst rhsInst)
  -- Pre-transport `rbExpr → mkRb` and `sliceRaw → sliceClean` if needed
  let mut hMid := hMid0
  if let some hEta := hEta? then
    let fnRb ← withLocalDeclD `_r (mkConst ``MachineRegs) fun z =>
      mkLambdaFVars #[z] (mkApp4 (mkConst ``evalMemReadFinish?) pcExpr instExpr z sliceClean)
    let hRbEq ← mkCongrArg fnRb hEta
    hMid ← mkEqTrans hRbEq hMid
  if let some hSl := hSliceEq? then
    if sliceRaw != sliceClean then
      let hSlEq ← mkCongrArg (mkApp3 (mkConst ``evalMemReadFinish?) pcExpr instExpr rbExpr) hSl
      hMid ← mkEqTrans hSlEq hMid
  let (pcNorm, hPcNorm) ← normNextPc baseExpr curOff pcMid
  let rbMidC := rbMid.cleanupAnnotations
  let (rbNorm, hRbNorm?) ←
    if rbMidC.isAppOfArity ``MachineRegs.mk 35 &&
       (rbMidC.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
      let mArgs := rbMidC.getAppArgs
      simpChangedRegsFields (mArgs.extract 0 34) (mArgs[34]!.cleanupAnnotations.getAppArgs) changed66
    else
      let (rn, hn) ← normMachineRegsCore rbMid
      Pure.pure (rn, some hn)
  let mut pairUpdates : Array (Option (Expr × Expr)) := #[]
  pairUpdates := pairUpdates.push (if pcNorm == pcMid then none else some (pcNorm, hPcNorm))
  pairUpdates := pairUpdates.push (hRbNorm?.map fun h => (rbNorm, h))
  let (_, hPair?) ← mkSparseCongr
    (mkApp2 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs))
    #[pcMid, rbMid] pairUpdates
  let hFinal ← match hPair? with
    | none => Pure.pure hMid
    | some hPair =>
      let hSome ← mkCongrArg (mkApp (mkConst ``Option.some [Level.zero]) prodBv64RegsType) hPair
      mkEqTrans hMid hSome
  return (pcNorm, rbNorm, hFinal)

/-- Evaluate `evalMemWrite? pc inst rb` in `O(1)` per untouched register, returning
    `some (eaNorm, newBsNorm, newBsLen, nextPcNorm, rbNorm, hWriteEq)`. -/
def evalMemWriteMeta? (baseExpr pcExpr instExpr rbExpr : Expr) (curOff : Nat) :
    MetaM (Option (Expr × Expr × Nat × Expr × Expr × Expr)) := do
  let (a34, sv32, mkRb, hEta?) ← mkMachineRegsEtaProof rbExpr
  let actuals66 := a34 ++ sv32
  let allActuals := #[pcExpr] ++ actuals66
  let rbForMid := if hEta?.isSome then mkRb else rbExpr
  let evalCtx ← buildEvalSimpCtx
  -- `evalMemWrite?` returns `Option (BitVec 64 × List (BitVec 8) × BitVec 64 × MachineRegs)`
  -- Recall right-nested tuple: `Prod.mk ea (Prod.mk newBs (Prod.mk nextPc rb'))`
  let tmplRes? ← withLocalDeclD `_rpc bv64Type fun pcVar =>
    withTemplateMachineRegs fun xs tmplRb => do
      let lhs := mkApp3 (mkConst ``evalMemWrite?) pcVar instExpr tmplRb
      let (out, hSimp?) ← runSimpWithDefEqOpt lhs evalCtx
      let outC := out.cleanupAnnotations
      if outC.isAppOfArity ``Option.some 2 then
        let p1 := (outC.getArg! 1).cleanupAnnotations
        if p1.isAppOfArity ``Prod.mk 4 then
          let tEa := p1.getArg! 2
          let p2 := (p1.getArg! 3).cleanupAnnotations
          if p2.isAppOfArity ``Prod.mk 4 then
            let tBs := p2.getArg! 2
            let p3 := (p2.getArg! 3).cleanupAnnotations
            if p3.isAppOfArity ``Prod.mk 4 then
              let tPc := p3.getArg! 2
              let tRb := (p3.getArg! 3).cleanupAnnotations
              let mut chg : Array Bool := Array.replicate 66 false
              if tRb.isAppOfArity ``MachineRegs.mk 35 &&
                 (tRb.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
                let rArgs := tRb.getAppArgs
                let sArgs := (rArgs[34]!.cleanupAnnotations).getAppArgs
                chg := Array.mkEmpty 66
                for i in [0 : 34] do chg := chg.push (rArgs[i]! != xs[i]!)
                for j in [0 : 32] do chg := chg.push (sArgs[j]! != xs[34 + j]!)
              let allVars := #[pcVar] ++ xs
              let eaMid := tEa.replaceFVars allVars allActuals
              let bsMid := tBs.replaceFVars allVars allActuals
              let pcMid := tPc.replaceFVars allVars allActuals
              let rbMid := tRb.replaceFVars allVars allActuals
              let lamPrf? ← hSimp?.mapM (mkLambdaFVars allVars)
              return some (eaMid, bsMid, pcMid, rbMid, lamPrf?, chg)
      return none
  let some (eaMid, bsMid, pcMid, rbMid, lamPrf?, changed66) := tmplRes?
    | return none
  let t3Ty := prodBv64RegsType
  let t2Ty := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) byteListType t3Ty
  let t1Ty := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) bv64Type t2Ty
  let hMid0 ← match lamPrf? with
    | some lamPrf => Pure.pure (mkAppN lamPrf allActuals)
    | none =>
      let optTy := mkApp (mkConst ``Option [Level.zero]) t1Ty
      let p3R := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs) pcMid rbMid
      let p2R := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) byteListType t3Ty bsMid p3R
      let p1R := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type t2Ty eaMid p2R
      let rhsInst := mkApp2 (mkConst ``Option.some [Level.zero]) t1Ty p1R
      let lhsInst := mkApp3 (mkConst ``evalMemWrite?) pcExpr instExpr rbForMid
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optTy rhsInst) (← mkEq lhsInst rhsInst)
  let hMid ← match hEta? with
    | none => Pure.pure hMid0
    | some hEta =>
      let hLhs ← mkCongrArg (mkApp2 (mkConst ``evalMemWrite?) pcExpr instExpr) hEta
      mkEqTrans hLhs hMid0
  let (eaNorm0, hEaNorm0) ← simpValExpr eaMid
  let (eaNorm, hEaNorm) ← (do
    let c := eaNorm0.cleanupAnnotations
    let xm? : Option (Expr × Expr) :=
      if c.isAppOfArity ``HAnd.hAnd 6 then some (c.getArg! 4, c.getArg! 5)
      else if c.isAppOfArity ``BitVec.and 3 then some (c.getArg! 1, c.getArg! 2)
      else none
    if let some (x, mask) := xm? then
      if let some maskBv ← evalClosedBitVecNat? 64 mask then
        if maskBv == 0xffffffffffffffc0#64 then
          let xToNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) x
          let mod64Prop ← mkEq (← mkAppM ``HMod.hMod #[xToNat, mkNatLit 64]) (mkNatLit 0)
          if let some hMod64 ← proveNatSideProp? mod64Prop then
            let hStep ← mkExpectedTypeHint (mkApp2 (mkConst ``bv64_and_not63_of_mod64) x hMod64)
              (← mkEq eaNorm0 x)
            return (x, ← mkEqTrans hEaNorm0 hStep)
    return (eaNorm0, hEaNorm0))
  let (bsNorm, hBsNorm) ← simpValExpr bsMid
  let some (bsLen, _) ← proveByteListLength? bsNorm
    | throwError "sym_step: could not determine static byte length of store payload {bsNorm}"
  let (pcNorm, hPcNorm) ← normNextPc baseExpr curOff pcMid
  let rbMidC := rbMid.cleanupAnnotations
  let (rbNorm, hRbNorm?) ←
    if rbMidC.isAppOfArity ``MachineRegs.mk 35 &&
       (rbMidC.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
      let mArgs := rbMidC.getAppArgs
      simpChangedRegsFields (mArgs.extract 0 34) (mArgs[34]!.cleanupAnnotations.getAppArgs) changed66
    else
      let (rn, hn) ← normMachineRegsCore rbMid
      Pure.pure (rn, some hn)
  -- Build nested tuple congruence `some (eaMid, bsMid, pcMid, rbMid) = some (eaNorm, bsNorm, pcNorm, rbNorm)`
  let t3Ty := prodBv64RegsType
  let t2Ty := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) byteListType t3Ty
  let t1Ty := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) bv64Type t2Ty
  let (p3Out, h3?) ← mkSparseCongr
    (mkApp2 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs))
    #[pcMid, rbMid]
    #[if pcNorm == pcMid then none else some (pcNorm, hPcNorm),
      hRbNorm?.map fun h => (rbNorm, h)]
  let p3Mid := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs) pcMid rbMid
  let (p2Out, h2?) ← mkSparseCongr
    (mkApp2 (mkConst ``Prod.mk [Level.zero, Level.zero]) byteListType t3Ty)
    #[bsMid, p3Mid]
    #[if bsNorm == bsMid then none else some (bsNorm, hBsNorm),
      h3?.map fun h => (p3Out, h)]
  let p2Mid := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) byteListType t3Ty bsMid p3Mid
  let (_, h1?) ← mkSparseCongr
    (mkApp2 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type t2Ty)
    #[eaMid, p2Mid]
    #[if eaNorm == eaMid then none else some (eaNorm, hEaNorm),
      h2?.map fun h => (p2Out, h)]
  let hFinal ← match h1? with
    | none => Pure.pure hMid
    | some h1 =>
      let hSome ← mkCongrArg (mkApp (mkConst ``Option.some [Level.zero]) t1Ty) h1
      mkEqTrans hMid hSome
  return some (eaNorm, bsNorm, bsLen, pcNorm, rbNorm, hFinal)

/-- Evaluate `evalMemRmwAddr? inst rb` in `O(1)` per untouched register, returning
    `some (eaNorm, widthNat, hAd : evalMemRmwAddr? inst rb = some (eaNorm, widthNat))`. -/
def evalMemRmwAddrMeta? (instExpr rbExpr : Expr) :
    MetaM (Option (Expr × Nat × Expr)) := do
  let (a34, sv32, mkRb, hEta?) ← mkMachineRegsEtaProof rbExpr
  let actuals66 := a34 ++ sv32
  let rbForMid := if hEta?.isSome then mkRb else rbExpr
  let evalCtx ← buildEvalSimpCtx
  let tmplRes? ← withTemplateMachineRegs fun xs tmplRb => do
    let lhs := mkApp2 (mkConst ``evalMemRmwAddr?) instExpr tmplRb
    let (out, hSimp?) ← runSimpWithDefEqOpt lhs evalCtx
    let outC := out.cleanupAnnotations
    if outC.isAppOfArity ``Option.some 2 then
      let pair := (outC.getArg! 1).cleanupAnnotations
      if pair.isAppOfArity ``Prod.mk 4 then
        let tEa := pair.getArg! 2
        let tW := pair.getArg! 3
        if let some wNat ← evalClosedNat? tW then
          let eaMid := tEa.replaceFVars xs actuals66
          let lamPrf? ← hSimp?.mapM (mkLambdaFVars xs)
          return some (eaMid, wNat, lamPrf?)
    return none
  let some (eaMid, wNat, lamPrf?) := tmplRes?
    | return none
  let prodTy := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) bv64Type (mkConst ``Nat)
  let hMid0 ← match lamPrf? with
    | some lamPrf => Pure.pure (mkAppN lamPrf actuals66)
    | none =>
      let optTy := mkApp (mkConst ``Option [Level.zero]) prodTy
      let rhsInst := mkApp2 (mkConst ``Option.some [Level.zero]) prodTy
        (mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``Nat) eaMid (mkNatLit wNat))
      let lhsInst := mkApp2 (mkConst ``evalMemRmwAddr?) instExpr rbForMid
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optTy rhsInst) (← mkEq lhsInst rhsInst)
  let hMid ← match hEta? with
    | none => Pure.pure hMid0
    | some hEta =>
      let hLhs ← mkCongrArg (mkApp (mkConst ``evalMemRmwAddr?) instExpr) hEta
      mkEqTrans hLhs hMid0
  let (eaNorm, hEaNorm) ← simpValExpr eaMid
  if eaNorm == eaMid then
    return some (eaNorm, wNat, hMid)
  let wLit := mkNatLit wNat
  let fnExpr ← withLocalDeclD `_ea bv64Type fun z => do
    let p := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``Nat) z wLit
    mkLambdaFVars #[z] (mkApp2 (mkConst ``Option.some [Level.zero]) prodTy p)
  let hRhs ← mkCongrArg fnExpr hEaNorm
  let hFinal ← mkEqTrans hMid hRhs
  return some (eaNorm, wNat, hFinal)

/-- Evaluate `evalMemRmwFinish? pc inst rb sliceRaw` in `O(1)` per untouched register, returning
    `(newBsNorm, nextPcNorm, rbNorm, hFin)`. -/
def evalMemRmwFinishMeta (baseExpr pcExpr instExpr rbExpr sliceRaw sliceClean : Expr)
    (hSliceEq? : Option Expr) (curOff : Nat) : MetaM (Expr × Expr × Expr × Expr) := do
  let (a34, sv32, mkRb, hEta?) ← mkMachineRegsEtaProof rbExpr
  let actuals66 := a34 ++ sv32
  let allActuals := #[pcExpr, sliceClean] ++ actuals66
  let rbForMid := if hEta?.isSome then mkRb else rbExpr
  let evalCtx ← buildEvalSimpCtx
  let tmplRes? ← withLocalDeclD `_rpc bv64Type fun pcVar =>
    withLocalDeclD `_rbs byteListType fun bsVar =>
      withTemplateMachineRegs fun xs tmplRb => do
        let lhs := mkApp4 (mkConst ``evalMemRmwFinish?) pcVar instExpr tmplRb bsVar
        let (out, hSimp?) ← runSimpWithDefEqOpt lhs evalCtx
        let outC := out.cleanupAnnotations
        if outC.isAppOfArity ``Option.some 2 then
          let p2 := (outC.getArg! 1).cleanupAnnotations
          if p2.isAppOfArity ``Prod.mk 4 then
            let tBs := p2.getArg! 2
            let p3 := (p2.getArg! 3).cleanupAnnotations
            if p3.isAppOfArity ``Prod.mk 4 then
              let tPc := p3.getArg! 2
              let tRb := (p3.getArg! 3).cleanupAnnotations
              let mut chg : Array Bool := Array.replicate 66 false
              if tRb.isAppOfArity ``MachineRegs.mk 35 &&
                 (tRb.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
                let rArgs := tRb.getAppArgs
                let sArgs := (rArgs[34]!.cleanupAnnotations).getAppArgs
                chg := Array.mkEmpty 66
                for i in [0 : 34] do chg := chg.push (rArgs[i]! != xs[i]!)
                for j in [0 : 32] do chg := chg.push (sArgs[j]! != xs[34 + j]!)
              let allVars := #[pcVar, bsVar] ++ xs
              let bsMid := tBs.replaceFVars allVars allActuals
              let pcMid := tPc.replaceFVars allVars allActuals
              let rbMid := tRb.replaceFVars allVars allActuals
              let lamPrf? ← hSimp?.mapM (mkLambdaFVars allVars)
              return some (bsMid, pcMid, rbMid, lamPrf?, chg)
        return none
  let some (bsMid, pcMid, rbMid, lamPrf?, changed66) := tmplRes?
    | throwError "sym_step: evalMemRmwFinish? failed to reduce on {instExpr}"
  let t3Ty := prodBv64RegsType
  let t2Ty := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) byteListType t3Ty
  let hMid0 ← match lamPrf? with
    | some lamPrf => Pure.pure (mkAppN lamPrf allActuals)
    | none =>
      let optTy := mkApp (mkConst ``Option [Level.zero]) t2Ty
      let p3R := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs) pcMid rbMid
      let p2R := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) byteListType t3Ty bsMid p3R
      let rhsInst := mkApp2 (mkConst ``Option.some [Level.zero]) t2Ty p2R
      let lhsInst := mkApp4 (mkConst ``evalMemRmwFinish?) pcExpr instExpr rbForMid sliceClean
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optTy rhsInst) (← mkEq lhsInst rhsInst)
  let mut hMid := hMid0
  if let some hEta := hEta? then
    let fnRb ← withLocalDeclD `_r (mkConst ``MachineRegs) fun z =>
      mkLambdaFVars #[z] (mkApp4 (mkConst ``evalMemRmwFinish?) pcExpr instExpr z sliceClean)
    let hRbEq ← mkCongrArg fnRb hEta
    hMid ← mkEqTrans hRbEq hMid
  if let some hSl := hSliceEq? then
    if sliceRaw != sliceClean then
      let hSlEq ← mkCongrArg (mkApp3 (mkConst ``evalMemRmwFinish?) pcExpr instExpr rbExpr) hSl
      hMid ← mkEqTrans hSlEq hMid
  let (bsNorm, hBsNorm) ← simpValExpr bsMid
  let (pcNorm, hPcNorm) ← normNextPc baseExpr curOff pcMid
  let rbMidC := rbMid.cleanupAnnotations
  let (rbNorm, hRbNorm?) ←
    if rbMidC.isAppOfArity ``MachineRegs.mk 35 &&
       (rbMidC.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32 then
      let mArgs := rbMidC.getAppArgs
      simpChangedRegsFields (mArgs.extract 0 34) (mArgs[34]!.cleanupAnnotations.getAppArgs) changed66
    else
      let (rn, hn) ← normMachineRegsCore rbMid
      Pure.pure (rn, some hn)
  let t3Ty := prodBv64RegsType
  let t2Ty := mkApp2 (mkConst ``Prod [Level.zero, Level.zero]) byteListType t3Ty
  let (p3Out, h3?) ← mkSparseCongr
    (mkApp2 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs))
    #[pcMid, rbMid]
    #[if pcNorm == pcMid then none else some (pcNorm, hPcNorm),
      hRbNorm?.map fun h => (rbNorm, h)]
  let p3Mid := mkApp4 (mkConst ``Prod.mk [Level.zero, Level.zero]) bv64Type (mkConst ``MachineRegs) pcMid rbMid
  let (_, h2?) ← mkSparseCongr
    (mkApp2 (mkConst ``Prod.mk [Level.zero, Level.zero]) byteListType t3Ty)
    #[bsMid, p3Mid]
    #[if bsNorm == bsMid then none else some (bsNorm, hBsNorm),
      h3?.map fun h => (p3Out, h)]
  let hFinal ← match h2? with
    | none => Pure.pure hMid
    | some h2 =>
      let hSome ← mkCongrArg (mkApp (mkConst ``Option.some [Level.zero]) t2Ty) h2
      mkEqTrans hMid hSome
  return (bsNorm, pcNorm, rbNorm, hFinal)

/-! ### 2.7 Persistent Context Synthesis, Spatial Precondition Arrangement, & Step Application -/

/-- View `ptsTo`, `@[expose]` scalar `ptsToU*`, or `BssDataAtomInit` as `(addr, dq, bytesExpr)`. -/
def asPtsToOrBss? (e : Expr) : Option (Expr × Expr × Expr) :=
  if let some res := SepTacImpl.asPtsTo? e then
    some res
  else
    let c := e.cleanupAnnotations
    if c.isAppOfArity ``ObjLink.BssDataAtomInit 2 || c.isAppOfArity ``BssDataAtomInit 2 then
      let atom := c.getArg! 0
      let pl := c.getArg! 1
      let addr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) pl
        (mkApp (mkConst ``ObjLink.ObjDataAtom.id) atom)
      let sz := mkApp (mkConst ``ObjLink.ObjDataAtom.size) atom
      let zero8 := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 8) (mkNatLit 0)
      let bs := mkApp3 (mkConst ``List.replicate [Level.zero]) bv8Type sz zero8
      some (addr, mkConst ``Dfrac.full, bs)
    else
      none

/-- Recursively extract `ctx ⊢ targetAtom` from a proof `prf : ty` (splitting `And`). -/
partial def extractEntailsFromHyp? (prf ty ctx targetAtom : Expr) : MetaM (Option Expr) := do
  let tyC := (← instantiateMVars ty).cleanupAnnotations
  if tyC.isAppOfArity ``Entails 2 then
    let lhs := tyC.getArg! 0
    let rhs := tyC.getArg! 1
    if (← SepTacImpl.matchAtomsNoMVar lhs ctx) && (← SepTacImpl.matchAtomsNoMVar rhs targetAtom) then
      return some prf
  if tyC.isAppOfArity ``And 2 then
    let a := tyC.getArg! 0
    let b := tyC.getArg! 1
    if let some pL ← extractEntailsFromHyp? (mkApp3 (mkConst ``And.left) a b prf) a ctx targetAtom then
      return some pL
    if let some pR ← extractEntailsFromHyp? (mkApp3 (mkConst ``And.right) a b prf) b ctx targetAtom then
      return some pR
  return none

/-- Check whether `atomExpr.id` matches `atomIdExpr`. -/
def codeAtomMatchesId (atomExpr atomIdExpr : Expr) : MetaM Bool := do
  let idProj := mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr
  if idProj.cleanupAnnotations == atomIdExpr.cleanupAnnotations then
    return true
  if !atomExpr.hasMVar && !atomIdExpr.hasMVar then
    let w1 ← whnf idProj
    let w2 ← whnf atomIdExpr
    if w1 == w2 then
      return true
    return (← withReducibleAndInstances <| isDefEq w1 w2)
  return false

/-- Scan an expression (`SepProp` or `Prop`) for `CodeAtomLoaded atom pl'` matching `atomIdExpr`. -/
partial def findCodeAtomInExpr? (e atomIdExpr : Expr) (depth : Nat := 3) : MetaM (Option Expr) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if c.isAppOfArity ``ObjLink.CodeAtomLoaded 2 || c.isAppOfArity ``CodeAtomLoaded 2 then
    let a := c.getArg! 0
    if (← codeAtomMatchesId a atomIdExpr) then
      return some a
  if c.isAppOfArity ``sepConj 2 || c.isAppOfArity ``And 2 || c.isAppOfArity ``Entails 2 then
    if let some a ← findCodeAtomInExpr? (c.getArg! 0) atomIdExpr depth then
      return some a
    if let some a ← findCodeAtomInExpr? (c.getArg! 1) atomIdExpr depth then
      return some a
  if c.isAppOfArity ``Eq 3 && (c.getArg! 0).cleanupAnnotations.isConstOf ``SepProp then
    if let some a ← findCodeAtomInExpr? (c.getArg! 2) atomIdExpr depth then
      return some a
  if depth > 0 && c.isFVar then
    if let some letVal ← c.fvarId!.getValue? then
      if let some a ← findCodeAtomInExpr? letVal atomIdExpr (depth - 1) then
        return some a
  if depth > 0 && SepTacImpl.atomFamily? c == none && !c.hasMVar && !c.isFVar then
    let ty ← inferType c
    if ty.cleanupAnnotations.isConstOf ``SepProp then
      if let some u ← unfoldDefinition? c then
        return (← findCodeAtomInExpr? u atomIdExpr (depth - 1))
  return none

/-- Scan `e` for `CodeAtomRangeLoaded atom pl' startE endE` matching `atomIdExpr`. -/
partial def collectCodeAtomRangesInExpr (e atomIdExpr : Expr)
    (acc0 : Array (Expr × Nat × Nat × Expr × Expr) := #[]) (depth : Nat := 3) :
    MetaM (Array (Expr × Nat × Nat × Expr × Expr)) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if c.isAppOfArity ``ObjLink.CodeAtomRangeLoaded 4 || c.isAppOfArity ``CodeAtomRangeLoaded 4 then
    let a := c.getArg! 0
    let sE := c.getArg! 2
    let eE := c.getArg! 3
    if (← codeAtomMatchesId a atomIdExpr) then
      if let (some sNat, some eNat) := (← evalClosedNat? sE, ← evalClosedNat? eE) then
        if acc0.any (fun (a', s', e', _, _) => s' == sNat && e' == eNat && a' == a) then
          return acc0
        return acc0.push (a, sNat, eNat, sE, eE)
  if c.isAppOfArity ``sepConj 2 || c.isAppOfArity ``And 2 || c.isAppOfArity ``Entails 2 then
    let acc1 ← collectCodeAtomRangesInExpr (c.getArg! 0) atomIdExpr acc0 depth
    return (← collectCodeAtomRangesInExpr (c.getArg! 1) atomIdExpr acc1 depth)
  if c.isAppOfArity ``Eq 3 && (c.getArg! 0).cleanupAnnotations.isConstOf ``SepProp then
    return (← collectCodeAtomRangesInExpr (c.getArg! 2) atomIdExpr acc0 depth)
  if depth > 0 && c.isFVar then
    if let some letVal ← c.fvarId!.getValue? then
      return (← collectCodeAtomRangesInExpr letVal atomIdExpr acc0 (depth - 1))
  if depth > 0 && SepTacImpl.atomFamily? c == none && !c.hasMVar && !c.isFVar then
    let ty ← inferType c
    if ty.cleanupAnnotations.isConstOf ``SepProp then
      if let some u ← unfoldDefinition? c then
        return (← collectCodeAtomRangesInExpr u atomIdExpr acc0 (depth - 1))
  return acc0

/-- Synthesize `SepPersistent atom`, transparently handling local `let`-bound `ctx` definitions. -/
def synthSepPersistent? (atom : Expr) : MetaM (Option Expr) := do
  if let some inst ← isSepPersistent atom then
    return some inst
  let expanded ← expandLocalLets atom
  if expanded != atom then
    if let some inst ← isSepPersistent expanded then
      return some (← mkExpectedTypeHint inst (mkApp (mkConst ``SepPersistent) atom))
  return none

/-- Synthesize `instTy`, falling back to `synthSepPersistent?` when `instTy = SepPersistent P`
    contains local `let`-bound definitions. -/
def synthInstOrSepPers (instTy : Expr) : MetaM Expr := do
  if let some inst ← synthInstance? instTy then
    return inst
  let c := (← instantiateMVars instTy).cleanupAnnotations
  if c.isAppOfArity ``SepPersistent 1 then
    if let some inst ← synthSepPersistent? (c.getArg! 0) then
      return inst
  synthInstance instTy

/-- Prove `ctx ⊢ targetAtom` directly, from local hypotheses, `proveSepPermEntails`, persistent
    `sepConj` splitting, `CodeAtomLoaded` → `CodeAtomRangeLoaded` carving, or `@[expose]` unfolding. -/
partial def proveCtxEntails? (ctx targetAtom : Expr) (depth : Nat := 3) : MetaM (Option Expr) := do
  let ctx ← instantiateMVars ctx
  let targetAtom ← instantiateMVars targetAtom
  if (← SepTacImpl.matchAtomsNoMVar ctx targetAtom) then
    return some (mkApp (mkConst ``Entails.rfl) targetAtom)
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      if let some p ← extractEntailsFromHyp? decl.toExpr decl.type ctx targetAtom then
        return some p
      if depth > 0 then
        let tyC := (← instantiateMVars decl.type).cleanupAnnotations
        if tyC.isAppOfArity ``Eq 3 && (tyC.getArg! 0).cleanupAnnotations.isConstOf ``SepProp then
          let l := tyC.getArg! 1
          let r := tyC.getArg! 2
          if l.cleanupAnnotations == ctx.cleanupAnnotations && !r.containsFVar decl.fvarId then
            if let some pR ← proveCtxEntails? r targetAtom (depth - 1) then
              let hImp := mkApp3 (mkConst ``Entails.of_eq) ctx r decl.toExpr
              return some (mkApp5 (mkConst ``Entails.trans) ctx r targetAtom hImp pR)
  if let some p ← SepTacImpl.proveSepPermEntails ctx targetAtom then
    return some p
  if depth > 0 && ctx.cleanupAnnotations.isFVar then
    if let some letVal ← ctx.cleanupAnnotations.fvarId!.getValue? then
      if let some pU ← proveCtxEntails? letVal targetAtom (depth - 1) then
        return some (← mkExpectedTypeHint pU (mkApp2 (mkConst ``Entails) ctx targetAtom))
  if depth > 0 && SepTacImpl.atomFamily? ctx == none && !ctx.hasMVar then
    if let some unfolded ← unfoldDefinition? ctx then
      if let some pU ← proveCtxEntails? unfolded targetAtom (depth - 1) then
        return some (← mkExpectedTypeHint pU (mkApp2 (mkConst ``Entails) ctx targetAtom))
  let tgtC := targetAtom.cleanupAnnotations
  if depth > 0 && tgtC.isAppOfArity ``sepConj 2 then
    if let some persInst ← synthSepPersistent? ctx then
      let tA := tgtC.getArg! 0
      let tB := tgtC.getArg! 1
      if let (some pA, some pB) :=
          (← proveCtxEntails? ctx tA (depth - 1), ← proveCtxEntails? ctx tB (depth - 1)) then
        let ctx2 := mkApp2 (mkConst ``sepConj) ctx ctx
        let hDup := mkApp3 (mkConst ``Entails.of_eq) ctx ctx2
          (mkApp2 (mkConst ``pers_dup) ctx persInst)
        let hMono := mkApp6 (mkConst ``sepConj_mono) ctx tA ctx tB pA pB
        return some (mkApp5 (mkConst ``Entails.trans) ctx ctx2 targetAtom hDup hMono)
  if depth > 0 &&
     (tgtC.isAppOfArity ``ObjLink.CodeAtomRangeLoaded 4 || tgtC.isAppOfArity ``CodeAtomRangeLoaded 4) then
    let subAtom := tgtC.getArg! 0
    let pl := tgtC.getArg! 1
    let sE := tgtC.getArg! 2
    let eE := tgtC.getArg! 3
    let subId := mkApp (mkConst ``ObjLink.CodeAtom.id) subAtom
    let proveBoolEqTrue? := fun (bExpr : Expr) => do
      let bExp ← expandLocalLets bExpr
      if !bExp.hasFVar && !bExp.hasMVar then
        let w ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) (whnf bExp)
        if w.isConstOf ``Bool.true then
          let h ← mkExpectedTypeHint
            (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true))
            (← mkEq bExpr (mkConst ``Bool.true))
          return some h
      return none
    if let some parentAtom ← findCodeAtomInExpr? ctx subId then
      let fullProp := mkApp2 (mkConst ``ObjLink.CodeAtomLoaded) parentAtom pl
      if let some hFull ← proveCtxEntails? ctx fullProp (depth - 1) then
        let sameAtom ←
          if parentAtom.cleanupAnnotations == subAtom.cleanupAnnotations then Pure.pure true
          else if !parentAtom.hasMVar && !subAtom.hasMVar then
            withReducibleAndInstances <| isDefEq parentAtom subAtom
          else Pure.pure false
        if sameAtom then
          if let some hValid ← proveBoolEqTrue? (mkApp3 (mkConst ``ObjLink.validCodeSubrange) subAtom sE eE) then
            let hCarve := mkApp5 (mkConst ``ObjLink.CodeAtomLoaded.rangeLoaded) subAtom pl sE eE hValid
            return some (mkApp5 (mkConst ``Entails.trans) ctx fullProp targetAtom hFull hCarve)
        if let some hSlice ← proveBoolEqTrue?
            (mkApp4 (mkConst ``ObjLink.validSlicedSubAtom) parentAtom subAtom sE eE) then
          let hCarve := mkApp6 (mkConst ``ObjLink.CodeAtomLoaded.sliceRangeLoaded)
            parentAtom subAtom pl sE eE hSlice
          return some (mkApp5 (mkConst ``Entails.trans) ctx fullProp targetAtom hFull hCarve)
    if let (some s, some e) := (← evalClosedNat? sE, ← evalClosedNat? eE) then
      let ranges ← collectCodeAtomRangesInExpr ctx subId
      for (pRange, s0, e0, s0E, e0E) in ranges do
        if s0 ≤ s && e ≤ e0 && !(s0 == s && e0 == e && pRange == subAtom) then
          let srcProp := mkApp4 (mkConst ``ObjLink.CodeAtomRangeLoaded) pRange pl s0E e0E
          if let some hSrc ← proveCtxEntails? ctx srcProp (depth - 1) then
            if s0 == s && e0 == e then
              if let some hSlice ← proveBoolEqTrue?
                  (mkApp4 (mkConst ``ObjLink.validSlicedSubAtom) pRange subAtom sE eE) then
                let hSub := mkApp6 (mkConst ``ObjLink.CodeAtomRangeLoaded.of_slicedSubAtom)
                  pRange subAtom pl sE eE hSlice
                return some (mkApp5 (mkConst ``Entails.trans) ctx srcProp targetAtom hSrc hSub)
  return none

/-- Select a persistent `ctx` atom/conjunction from `flatAtoms` entailing `codeProp` and `extraReq?`. -/
def trySynthCtxForCodeProp? (flatAtoms : Array Expr) (codeProp : Expr)
    (extraReq? : Option Expr := none) :
    MetaM (Option (Expr × Expr × Option Expr × Array Nat)) := do
  for i in [0 : flatAtoms.size] do
    let cand := flatAtoms[i]!
    if (← synthSepPersistent? cand).isSome then
      if let some hCode ← proveCtxEntails? cand codeProp then
        match extraReq? with
        | none => return some (cand, hCode, none, #[i])
        | some req =>
          if let some hExtra ← proveCtxEntails? cand req then
            return some (cand, hCode, some hExtra, #[i])
  if let some req := extraReq? then
    let mut codeIdx? : Option (Nat × Expr × Expr) := none
    let mut extraIdx? : Option (Nat × Expr × Expr) := none
    for i in [0 : flatAtoms.size] do
      let cand := flatAtoms[i]!
      if (← synthSepPersistent? cand).isSome then
        if codeIdx?.isNone then
          if let some hc ← proveCtxEntails? cand codeProp then
            codeIdx? := some (i, cand, hc)
        if extraIdx?.isNone then
          if let some he ← proveCtxEntails? cand req then
            extraIdx? := some (i, cand, he)
    if let (some (i1, c1, hc1), some (i2, c2, he2)) := (codeIdx?, extraIdx?) then
      let ctxConj := mkApp2 (mkConst ``sepConj) c1 c2
      let hCode := mkApp5 (mkConst ``Entails.trans) ctxConj c1 codeProp
        (mkApp2 (mkConst ``sepConj_elim_left) c1 c2) hc1
      let hExtra := mkApp5 (mkConst ``Entails.trans) ctxConj c2 req
        (mkApp2 (mkConst ``sepConj_elim_right) c1 c2) he2
      let idxs := if i1 == i2 then #[i1] else #[i1, i2]
      return some (ctxConj, hCode, some hExtra, idxs)
  return none

/-- Locate the `CodeAtom` for `(plExpr, atomIdExpr)` in `flatAtoms` or local hypotheses, and select
    a persistent `ctx` atom/conjunction from `flatAtoms` entailing `CodeAtomLoaded`. -/
def resolveCodeAtomAndCtx (flatAtoms : Array Expr) (plExpr atomIdExpr : Expr)
    (extraReq? : Option Expr := none) :
    MetaM (Expr × Expr × Expr × Option Expr × Array Nat) := do
  let mut foundAtom? : Option Expr := none
  for a in flatAtoms do
    if let some ca ← findCodeAtomInExpr? a atomIdExpr then
      foundAtom? := some ca
      break
  if foundAtom?.isNone then
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        if let some ca ← findCodeAtomInExpr? decl.type atomIdExpr then
          foundAtom? := some ca
          break
        if let some lval := decl.value? then
          if let some ca ← findCodeAtomInExpr? lval atomIdExpr then
            foundAtom? := some ca
            break
  let some atomExpr := foundAtom?
    | throwError "sym_step: could not find `CodeAtomLoaded <atom> {plExpr}` for atom id `{atomIdExpr}` in goal or context"
  let codeProp := mkApp2 (mkConst ``CodeAtomLoaded) atomExpr plExpr
  if let some (ctx, hCode, hExtra?, idxs) ← trySynthCtxForCodeProp? flatAtoms codeProp extraReq? then
    return (atomExpr, ctx, hCode, hExtra?, idxs)
  throwError "sym_step: could not synthesize persistent context entailing `{codeProp}`{if let some r := extraReq? then m!" and `{r}`" else m!""}"

/-- Locate `regsOwn rb` in `flatAtoms` (skipping `usedIdxs`), returning `(idx, rbExpr)`. -/
def findRegsOwnInAtoms (flatAtoms : Array Expr) (usedIdxs : Array Nat) :
    MetaM (Nat × Expr) := do
  for i in [0 : flatAtoms.size] do
    if !usedIdxs.contains i then
      let c := flatAtoms[i]!.cleanupAnnotations
      if c.isAppOfArity ``regsOwn 1 then
        return (i, c.getArg! 0)
  throwError "sym_step: no `regsOwn <rb>` found in spatial precondition"

/-- Build right-associated `sepConj` chain `p_0 ∗ p_1 ∗ ... ∗ frameExpr`. -/
def mkRightSepChain (front : Array Expr) (frameExpr : Expr) : Expr := Id.run do
  let mut acc := frameExpr
  let mut i := front.size
  while i > 0 do
    i := i - 1
    acc := mkApp2 (mkConst ``sepConj) front[i]! acc
  return acc

/-- Rearrange the goal `Reaches onExit pc P post` to `Reaches onExit targetPc targetPre post`
    where `targetPre = front_0 ∗ ... ∗ front_{k-1} ∗ R` and `R` is the unflattened residual of
    `flatP.atoms` excluding `consumedIdxs`. -/
def rearrangeReachesGoal (mvarId : MVarId) (onExit pcOrig targetPc : Expr)
    (hPcEq? : Option Expr) (P post : Expr)
    (front : Array Expr) (flatAtoms : Array Expr) (consumedIdxs : Array Nat) :
    MetaM (MVarId × Expr) := do
  let mut remAtoms : Array Expr := #[]
  for i in [0 : flatAtoms.size] do
    if !consumedIdxs.contains i then
      remAtoms := remAtoms.push flatAtoms[i]!
  let (frameExpr, _) := unflattenSepBig remAtoms
  let targetPre := mkRightSepChain front frameExpr
  let mut curGoal := mvarId
  if let some hPc := hPcEq? then
    let mPc ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc P post)
    curGoal.assign (mkAppN (mkConst ``Reaches.congr_pc) #[onExit, pcOrig, targetPc, P, post, hPc, mPc])
    curGoal := mPc.mvarId!
  if !P.hasExprMVar && !targetPre.hasExprMVar && P.cleanupAnnotations == targetPre.cleanupAnnotations then
    return (curGoal, frameExpr)
  let some hEntails ← SepTacImpl.proveSepPermEntails P targetPre
    | throwError "sym_step: internal spatial permutation failed:\n  from: {P}\n  to:   {targetPre}"
  let mPre ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc targetPre post)
  curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit targetPc P targetPre post hEntails mPre)
  return (mPre.mvarId!, frameExpr)

/-- Extract binder names from a nested `forallE` type up to `n` binders. -/
def getForallBinderNames (ty : Expr) (n : Nat) : Array Name := Id.run do
  let mut cur := ty
  let mut names : Array Name := Array.mkEmpty n
  for _ in [0 : n] do
    match cur with
    | .forallE nm _ body _ =>
      names := names.push nm
      cur := body
    | _ => break
  return names

/-- Try closing a ground/decidable or arithmetic side-condition `prop` (`Eq.refl`, `mkDecideProof`,
    or `proveNatSideProp?`). -/
partial def closeStepSideProp (bName : Name) (prop : Expr) : MetaM Expr := do
  let p := (← instantiateMVars prop).cleanupAnnotations
  if p.isConstOf ``True then
    return mkConst ``True.intro
  if p.isAppOfArity ``And 2 && !p.hasMVar then
    let a := p.getArg! 0
    let b := p.getArg! 1
    let ha ← closeStepSideProp bName a
    let hb ← closeStepSideProp bName b
    return mkApp4 (mkConst ``And.intro) a b ha hb
  -- 1. Try `Eq.refl` on definitional equalities (`off % 4 = 0`, `isUndefWeakTarget ... = false`,
  --    `decodeLo12MemWord? ... = some inst`, `relocSiteAt ... = none`, `r.kind = ...`)
  if p.isAppOfArity ``Eq 3 && !p.hasMVar then
    let eqTy := p.getArg! 0
    let lhs := p.getArg! 1
    let rhs := p.getArg! 2
    if !p.hasFVar then
      if (← withTransparency .all <| isDefEq lhs rhs) then
        let u ← getLevel eqTy
        return mkApp2 (mkConst ``Eq.refl [u]) eqTy rhs
    else
      if lhs == rhs || (← withReducibleAndInstances <| isDefEq lhs rhs) then
        let u ← getLevel eqTy
        return mkApp2 (mkConst ``Eq.refl [u]) eqTy rhs
      for decl in (← getLCtx) do
        if !decl.isImplementationDetail then
          let dty := (← instantiateMVars decl.type).cleanupAnnotations
          if dty == p then
            return decl.toExpr
          if dty.isAppOfArity ``Eq 3 &&
             (dty.getArg! 1).cleanupAnnotations == rhs.cleanupAnnotations &&
             (dty.getArg! 2).cleanupAnnotations == lhs.cleanupAnnotations then
            return (← mkEqSymm decl.toExpr)
      let eqTyClean := eqTy.cleanupAnnotations
      let isSymBv := eqTyClean.isAppOfArity ``BitVec 1
      if isSymBv then
        let lhsU ← SepTacImpl.unfoldUserBitVecDefs lhs
        let rhsU ← SepTacImpl.unfoldUserBitVecDefs rhs
        if (lhsU != lhs || rhsU != rhs) &&
           (lhsU == rhsU || (← withReducibleAndInstances <| isDefEq lhsU rhsU)) then
          let u ← getLevel eqTy
          return mkApp2 (mkConst ``Eq.refl [u]) eqTy rhs
        if eqTyClean == bv64Type then
          if let some (0, some hExact, _) ← matchAddrOffset? lhs rhs then
            return hExact
      else if eqTyClean.isConstOf ``Nat then
        if (← SepTacImpl.isDefEqOpenSafe lhs rhs) then
          let u ← getLevel eqTy
          return mkApp2 (mkConst ``Eq.refl [u]) eqTy rhs
      else if !eqTyClean.isAppOfArity ``List 1 then
        let wl ← whnf lhs
        let wr ← whnf rhs
        if wl == wr || (← withReducibleAndInstances <| isDefEq wl wr) || (← isDefEq wl wr) then
          let u ← getLevel eqTy
          return mkApp2 (mkConst ``Eq.refl [u]) eqTy rhs
  -- 2. Try `mkCheckedDecideProof?` on closed `Decidable` obligations (`off + 4 ≤ len`, `rn ≠ .sp`, etc.)
  if !p.hasFVar && !p.hasMVar then
    if let some prf ← mkCheckedDecideProof? p then
      return prf
  -- 3. Try arithmetic / local hypothesis solver (`hbnd`, `hlen`, etc.)
  if let some prf ← proveNatSideProp? p then
    return prf
  throwError "sym_step: failed to discharge side obligation `{bName} : {p}`"

/-- Concrete bounds `[startOff, endOff)` and original expressions for a `CodeAtomRangeLoaded` witness. -/
structure CodeRangeInfo where
  startOff : Nat
  endOff : Nat
  startExpr : Expr
  endExpr : Expr
  deriving Inhabited

/-- Resolve either `CodeAtomLoaded atom pl` (`range? = none`) or a covering
    `CodeAtomRangeLoaded atom pl startOff endOff` (`startOff ≤ curOff ∧ curOff + minBytes ≤ endOff`). -/
def resolveCodeAtomOrRangeAndCtx (flatAtoms : Array Expr) (plExpr atomIdExpr : Expr)
    (curOff : Nat) (minBytes : Nat := 4) (extraReq? : Option Expr := none) :
    MetaM (Expr × Expr × Expr × Option Expr × Array Nat × Option CodeRangeInfo) := do
  -- 1. Prefer full `CodeAtomLoaded` when available (preserves 100% of existing behavior)
  let sFull ← saveState
  if let some (atomExpr, ctx, hCode, hExtra?, idxs) ←
      (try some <$> resolveCodeAtomAndCtx flatAtoms plExpr atomIdExpr extraReq?
       catch _ => do restoreState sFull; Pure.pure none) then
    return (atomExpr, ctx, hCode, hExtra?, idxs, none)
  -- 2. Scan `flatAtoms` and local context for `CodeAtomRangeLoaded` matching `atomIdExpr`
  let mut ranges : Array (Expr × Nat × Nat × Expr × Expr) := #[]
  for a in flatAtoms do
    ranges ← collectCodeAtomRangesInExpr a atomIdExpr ranges
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      ranges ← collectCodeAtomRangesInExpr decl.type atomIdExpr ranges
      if let some lval := decl.value? then
        ranges ← collectCodeAtomRangesInExpr lval atomIdExpr ranges
  let mut covering : Array (Expr × Nat × Nat × Expr × Expr) := #[]
  let mut nonCovering : Array (Expr × Nat × Nat × Expr × Expr) := #[]
  for entry in ranges do
    let (_, sNat, eNat, _, _) := entry
    if sNat ≤ curOff && curOff + minBytes ≤ eNat then
      covering := covering.push entry
    else
      nonCovering := nonCovering.push entry
  -- Prefer candidates that also cover an 8-byte relocation pair (`curOff + 8 ≤ eNat`)
  let coveringSorted := covering.qsort fun (_, _, e1, _, _) (_, _, e2, _, _) =>
    decide (curOff + 8 ≤ e1) && !decide (curOff + 8 ≤ e2)
  for (atomExpr, sNat, eNat, sE, eE) in coveringSorted do
    let rangeProp := mkApp4 (mkConst ``ObjLink.CodeAtomRangeLoaded) atomExpr plExpr sE eE
    if let some (ctx, hCode, hExtra?, idxs) ← trySynthCtxForCodeProp? flatAtoms rangeProp extraReq? then
      return (atomExpr, ctx, hCode, hExtra?, idxs,
        some { startOff := sNat, endOff := eNat, startExpr := sE, endExpr := eE })
  if covering.isEmpty && !nonCovering.isEmpty then
    let (_, s0, e0, _, _) := nonCovering[0]!
    throwError "sym_step: offset {curOff} (need [{curOff}, {curOff + minBytes})) is outside loaded range [{s0}, {e0}) for atom `{atomIdExpr}`"
  if !covering.isEmpty then
    let (a0, _, _, sE0, eE0) := covering[0]!
    let rp0 := mkApp4 (mkConst ``ObjLink.CodeAtomRangeLoaded) a0 plExpr sE0 eE0
    throwError "sym_step: could not synthesize persistent context entailing `{rp0}`{if let some r := extraReq? then m!" and `{r}`" else m!""}"
  throwError "sym_step: could not find `CodeAtomLoaded <atom> {plExpr}` or covering `CodeAtomRangeLoaded` for atom id `{atomIdExpr}` in goal or context"

/-- Expression for the 32-bit instruction word at `curOff` (`word32OfBytesLE` or `wordAtRange`). -/
def mkWordExprForCode (atomExpr : Expr) (curOff : Nat) (range? : Option CodeRangeInfo) : Expr :=
  match range? with
  | none =>
    mkApp2 (mkConst ``Arm64.word32OfBytesLE)
      (mkApp (mkConst ``ObjLink.CodeAtom.bytes) atomExpr) (mkNatLit curOff)
  | some rg =>
    mkApp4 (mkConst ``ObjLink.CodeAtom.wordAtRange)
      atomExpr rg.startExpr rg.endExpr (mkNatLit curOff)

def fastEvalBv8? (e : Expr) : MetaM (Option (BitVec 8)) := do
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``BitVec.ofNat 2 || c.isAppOfArity ``OfNat.ofNat 3 then
    if let some n := (c.getArg! 1).cleanupAnnotations.rawNatLit? then
      return some (BitVec.ofNat 8 n)
  evalClosedBitVecNat? 8 c

partial def extractClosedByteList? (e0 : Expr) : MetaM (Option (Array (BitVec 8))) := do
  let mut cur := e0
  let mut out : Array (BitVec 8) := #[]
  let mut fuel := 262144
  while fuel > 0 do
    fuel := fuel - 1
    let c := cur.cleanupAnnotations
    if c.isAppOfArity ``List.nil 1 then
      return some out
    else if c.isAppOfArity ``List.cons 3 then
      let some b ← fastEvalBv8? (c.getArg! 1)
        | return none
      out := out.push b
      cur := c.getArg! 2
    else
      let w ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) (whnf c)
      if w == c then
        return none
      cur := w
  return none

partial def extractSortedRelocSet? (e0 : Expr) : MetaM (Option (Std.HashSet Nat)) := do
  let mut cur := e0
  let mut prev := 0
  let mut out : Std.HashSet Nat := {}
  let mut fuel := 65536
  while fuel > 0 do
    fuel := fuel - 1
    let c := cur.cleanupAnnotations
    if c.isAppOfArity ``List.nil 1 then
      return some out
    else if c.isAppOfArity ``List.cons 3 then
      let rC := (c.getArg! 1).cleanupAnnotations
      let offE := if rC.isAppOfArity ``ObjLink.RelocSite.mk 4 then rC.getArg! 0
        else mkApp (mkConst ``ObjLink.RelocSite.offset) rC
      let some rOff ← evalClosedNat? offE
        | return none
      if rOff < prev then
        return none
      prev := rOff
      out := out.insert rOff
      cur := c.getArg! 2
    else
      let w ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) (whnf c)
      if w == c then
        return none
      cur := w
  return none

partial def buildBalancedWordTreeExpr (words : Array (Option (BitVec 32)))
    (lo span : Nat) : Expr :=
  if span == 0 then
    mkConst ``ObjLink.CodeWordTree.empty
  else if span == 1 then
    match words[lo]! with
    | none =>
      mkApp (mkConst ``ObjLink.CodeWordTree.leaf)
        (mkApp (mkConst ``Option.none [Level.zero]) bv32Type)
    | some w =>
      let wE := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit w.toNat)
      mkApp (mkConst ``ObjLink.CodeWordTree.leaf)
        (mkApp2 (mkConst ``Option.some [Level.zero]) bv32Type wE)
  else
    let half := span / 2
    let el := buildBalancedWordTreeExpr words lo half
    let er := buildBalancedWordTreeExpr words (lo + half) (span - half)
    mkApp3 (mkConst ``ObjLink.CodeWordTree.branch) (mkNatLit half) el er

def getAtomWordTreeData? (atomExpr : Expr) :
    MetaM (Option (Name × Array (Option (BitVec 32)) × Expr × Nat)) := do
  let .const atomNm [] := atomExpr.cleanupAnnotations
    | return none
  if let some cached? := (← Carbon.atomWordTreeDataCache.get).get? atomNm then
    return cached?.map fun (ws, te, nw) => (atomNm, ws, te, nw)
  let computed? ← (try
    let some align ← evalClosedNat? (mkApp (mkConst ``ObjLink.CodeAtom.align) atomExpr)
      | return none
    if Nat.max align 4 % 4 != 0 then
      return none
    let some bytesArr ← extractClosedByteList? (mkApp (mkConst ``ObjLink.CodeAtom.bytes) atomExpr)
      | return none
    let nWords := bytesArr.size / 4
    if nWords < 8 then
      return none
    let some relocSet ← extractSortedRelocSet? (mkApp (mkConst ``ObjLink.CodeAtom.relocs) atomExpr)
      | return none
    let mut words : Array (Option (BitVec 32)) := Array.mkEmpty nWords
    for k in [0 : nWords] do
      let off := 4 * k
      if relocSet.contains off then
        words := words.push none
      else
        let wNat := (bytesArr[off + 3]!.toNat <<< 24) ||| (bytesArr[off + 2]!.toNat <<< 16) |||
          (bytesArr[off + 1]!.toNat <<< 8) ||| bytesArr[off]!.toNat
        words := words.push (some (BitVec.ofNat 32 wNat))
    let tExpr := buildBalancedWordTreeExpr words 0 nWords
    Pure.pure (some (words, tExpr, nWords))
  catch _ => Pure.pure none)
  Carbon.atomWordTreeDataCache.modify (·.insert atomNm computed?)
  return computed?.map fun (ws, te, nw) => (atomNm, ws, te, nw)

def lookupCodeWordFromTree? (ctx atomExpr plExpr hCode : Expr) (curOff : Nat) :
    MetaM (Option (BitVec 32 × Expr × Expr)) := do
  if curOff % 4 != 0 then
    return none
  let some (atomNm, words, tExpr, nWords) ← getAtomWordTreeData? atomExpr
    | return none
  let idx := curOff / 4
  let some (some wBv) := words[idx]?
    | return none
  try
    Lean.withExporting (isExporting := false) do
      let env ← getEnv
      let cands := (← Carbon.atomWordTreeDeclCache.get).getD atomNm #[]
      let (defNm, okNm) ← match cands.find? fun (dn, on) => env.contains dn && env.contains on with
        | some pair => Pure.pure pair
        | none =>
          let dn ← mkAuxDeclName `_wtree
          let on ← mkAuxDeclName `_wtree_ok
          addDecl (.defnDecl (Lean.mkDefinitionValEx dn []
            (mkConst ``ObjLink.CodeWordTree) tExpr (.regular 0) .safe [dn]))
          let validCall := mkApp3 (mkConst ``ObjLink.CodeWordTree.Valid)
            (mkConst dn) atomExpr (mkNatLit nWords)
          let okTy := mkApp3 (mkConst ``Eq [Level.one])
            (mkConst ``Bool) validCall (mkConst ``Bool.true)
          let okPrf := mkApp2 (mkConst ``Eq.refl [Level.one])
            (mkConst ``Bool) (mkConst ``Bool.true)
          addDecl (.thmDecl { name := on, levelParams := [], type := okTy, value := okPrf })
          Carbon.atomWordTreeDeclCache.modify fun m => m.insert atomNm ((m.getD atomNm #[]).push (dn, on))
          Pure.pure (dn, on)
      let treeConst := mkConst defNm
      let treeOkConst := mkConst okNm
      let wLit := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wBv.toNat)
      let offLit := mkNatLit curOff
      let modExpr ← mkAppM ``HMod.hMod #[offLit, mkNatLit 4]
      let hAlign ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit 0))
        (← mkEq modExpr (mkNatLit 0))
      let divExpr ← mkAppM ``HDiv.hDiv #[offLit, mkNatLit 4]
      let lkpExpr := mkApp2 (mkConst ``ObjLink.CodeWordTree.lookup) treeConst divExpr
      let optBv32 := mkApp (mkConst ``Option [Level.zero]) bv32Type
      let someW := mkApp2 (mkConst ``Option.some [Level.zero]) bv32Type wLit
      let hLookup ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) optBv32 someW)
        (← mkEq lkpExpr someW)
      let hStep := mkAppN (mkConst ``ObjLink.CodeWordTree.codeWordAt_of_lookup)
        #[atomExpr, plExpr, treeConst, mkNatLit nWords, offLit, wLit, treeOkConst, hAlign, hLookup]
      let codeLoadedProp := mkApp2 (mkConst ``ObjLink.CodeAtomLoaded) atomExpr plExpr
      let atomIdCanon := mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr
      let wordProp := mkApp4 (mkConst ``ObjLink.CodeWordAt) atomIdCanon plExpr offLit wLit
      let hWord := mkApp5 (mkConst ``Entails.trans) ctx codeLoadedProp wordProp hCode hStep
      return some (wBv, wLit, hWord)
  catch _ =>
    return none

/-- Derive `ctx ⊢ ObjLink.CodeWordAt atom.id pl curOff (atom.wordAtRange s e curOff)` from `hRange`. -/
def mkCodeWordAtFromRange (ctx atomExpr plExpr hRange : Expr) (rg : CodeRangeInfo)
    (curOff : Nat) : MetaM Expr := do
  let offLit := mkNatLit curOff
  let hstart ← closeStepSideProp `hstart (← mkAppM ``LE.le #[rg.startExpr, offLit])
  let hoff_align ← closeStepSideProp `hoff_align
    (← mkEq (← mkAppM ``HMod.hMod #[offLit, mkNatLit 4]) (mkNatLit 0))
  let hoff_bound ← closeStepSideProp `hoff_bound
    (← mkAppM ``LE.le #[← mkAppM ``HAdd.hAdd #[offLit, mkNatLit 4], rg.endExpr])
  let optRelTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``ObjLink.RelocSite)
  let hnone ← closeStepSideProp `hnone
    (← mkEq (mkApp2 (mkConst ``ObjLink.relocSiteAt)
      (mkApp (mkConst ``ObjLink.CodeAtom.relocs) atomExpr) offLit)
      (mkApp (mkConst ``Option.none [Level.zero]) (mkConst ``ObjLink.RelocSite)))
  let _ := optRelTy
  let alignExpr := mkApp2 (mkConst ``Nat.max)
    (mkApp (mkConst ``ObjLink.CodeAtom.align) atomExpr) (mkNatLit 4)
  let halign_atom ← closeStepSideProp `halign_atom
    (← mkEq (← mkAppM ``HMod.hMod #[alignExpr, mkNatLit 4]) (mkNatLit 0))
  let hStep := mkAppN (mkConst ``ObjLink.codeAtomRangeLoaded_word_noReloc)
    #[atomExpr, plExpr, rg.startExpr, rg.endExpr, offLit,
      hstart, hoff_align, hoff_bound, hnone, halign_atom]
  let rangeProp := mkApp4 (mkConst ``ObjLink.CodeAtomRangeLoaded) atomExpr plExpr rg.startExpr rg.endExpr
  let wordProp := (← inferType hStep).getArg! 1
  return mkApp5 (mkConst ``Entails.trans) ctx rangeProp wordProp hRange hStep

/-- Derive `ctx ⊢ ObjLink.CodeSingleRelocAt atom.id pl curOff (atom.wordAtRange s e curOff) r` from `hRange`. -/
def mkCodeSingleRelocFromRange (ctx atomExpr plExpr rExpr hRel hRange : Expr) (rg : CodeRangeInfo)
    (curOff : Nat) : MetaM Expr := do
  let offLit := mkNatLit curOff
  let hstart ← closeStepSideProp `hstart (← mkAppM ``LE.le #[rg.startExpr, offLit])
  let hlt_end ← closeStepSideProp `hlt_end (← mkAppM ``LT.lt #[offLit, rg.endExpr])
  let hstand ← closeStepSideProp `hstand
    (← mkEq (mkApp4 (mkConst ``ObjLink.isStandaloneRelocOffsetRange)
      atomExpr rg.startExpr rg.endExpr offLit) (mkConst ``Bool.true))
  let alignExpr := mkApp2 (mkConst ``Nat.max)
    (mkApp (mkConst ``ObjLink.CodeAtom.align) atomExpr) (mkNatLit 4)
  let halign_atom ← closeStepSideProp `halign_atom
    (← mkEq (← mkAppM ``HMod.hMod #[alignExpr, mkNatLit 4]) (mkNatLit 0))
  let hStep := mkAppN (mkConst ``ObjLink.codeAtomRangeLoaded_word_singleReloc)
    #[atomExpr, plExpr, rg.startExpr, rg.endExpr, offLit, rExpr,
      hstart, hlt_end, hRel, hstand, halign_atom]
  let rangeProp := mkApp4 (mkConst ``ObjLink.CodeAtomRangeLoaded) atomExpr plExpr rg.startExpr rg.endExpr
  let singleProp := (← inferType hStep).getArg! 1
  return mkApp5 (mkConst ``Entails.trans) ctx rangeProp singleProp hRange hStep

/-- Apply a named `step_atom_*` theorem to an already-arranged `Reaches` goal `mvarId`, matching
    explicit proof arguments by binder name and returning the continuation `hcont` `MVarId`. -/
def applyStepLemma (mvarId : MVarId) (thmName : Name)
    (namedArgs : Array (Name × Expr)) : MetaM MVarId := do
  mvarId.withContext do
    let info ← getConstInfo thmName
    let us ← mkFreshLevelMVarsFor info
    let cExpr := mkConst thmName us
    let thmType := info.instantiateTypeLevelParams us
    let (xs, bis, concl) ← forallMetaTelescope thmType
    let bNames := getForallBinderNames thmType xs.size
    -- First bind explicitly named proof hypotheses that do not depend on `R`/`post`
    let goalType ← instantiateMVars (← mvarId.getType)
    unless (← isDefEq concl goalType) do
      throwError "sym_step: `{thmName}` conclusion did not match arranged goal:\n  concl: {← instantiateMVars concl}\n  goal:  {goalType}"
    for (nm, val) in namedArgs do
      for k in [0 : bNames.size] do
        if bNames[k]! == nm && !(← xs[k]!.mvarId!.isAssigned) then
          let xTy ← instantiateMVars (← xs[k]!.mvarId!.getType)
          let valTy ← instantiateMVars (← inferType val)
          unless (← isDefEq xTy valTy) do
            throwError "sym_step: `{thmName}` argument `{nm}` type mismatch:\n  expected: {xTy}\n  got:      {valTy}"
          xs[k]!.mvarId!.assign val
          break
    let mut contMVar? : Option MVarId := none
    for k in [0 : xs.size] do
      let xm := xs[k]!.mvarId!
      if !(← xm.isAssigned) then
        let bn := if k < bNames.size then bNames[k]! else Name.anonymous
        if bn == `hcont then
          xm.setKind .syntheticOpaque
          contMVar? := some xm
        else if bis[k]!.isInstImplicit then
          let instTy ← instantiateMVars (← xm.getType)
          let instVal ← synthInstOrSepPers instTy
          xm.assign instVal
        else
          let argTy ← instantiateMVars (← xm.getType)
          if (← isProp argTy) then
            let prf ← closeStepSideProp bn argTy
            xm.assign prf
          else
            throwError "sym_step: `{thmName}` left unresolved non-Prop parameter `{bn} : {argTy}`"
    mvarId.assign (← instantiateMVars (mkAppN cExpr xs))
    let some contGoal := contMVar?
      | throwError "sym_step: `{thmName}` has no `hcont` continuation goal"
    return contGoal

/-- Apply a two-branch `step_atom_stxr_*` theorem to an arranged `Reaches` goal `mvarId`, returning
    `(okGoal, failGoal)` for `hcont_ok` and `hcont_fail`. -/
def applyStepLemmaTwoCont (mvarId : MVarId) (thmName : Name)
    (namedArgs : Array (Name × Expr)) : MetaM (MVarId × MVarId) := do
  mvarId.withContext do
    let info ← getConstInfo thmName
    let us ← mkFreshLevelMVarsFor info
    let cExpr := mkConst thmName us
    let thmType := info.instantiateTypeLevelParams us
    let (xs, bis, concl) ← forallMetaTelescope thmType
    let bNames := getForallBinderNames thmType xs.size
    let goalType ← instantiateMVars (← mvarId.getType)
    unless (← isDefEq concl goalType) do
      throwError "sym_stxr: `{thmName}` conclusion did not match arranged goal:\n  concl: {← instantiateMVars concl}\n  goal:  {goalType}"
    for (nm, val) in namedArgs do
      for k in [0 : bNames.size] do
        if bNames[k]! == nm && !(← xs[k]!.mvarId!.isAssigned) then
          let xTy ← instantiateMVars (← xs[k]!.mvarId!.getType)
          let valTy ← instantiateMVars (← inferType val)
          unless (← isDefEq xTy valTy) do
            throwError "sym_stxr: `{thmName}` argument `{nm}` type mismatch:\n  expected: {xTy}\n  got:      {valTy}"
          xs[k]!.mvarId!.assign val
          break
    let mut okMVar? : Option MVarId := none
    let mut failMVar? : Option MVarId := none
    for k in [0 : xs.size] do
      let xm := xs[k]!.mvarId!
      if !(← xm.isAssigned) then
        let bn := if k < bNames.size then bNames[k]! else Name.anonymous
        if bn == `hcont_ok then
          xm.setKind .syntheticOpaque
          okMVar? := some xm
        else if bn == `hcont_fail then
          xm.setKind .syntheticOpaque
          failMVar? := some xm
        else if bis[k]!.isInstImplicit then
          let instTy ← instantiateMVars (← xm.getType)
          let instVal ← synthInstOrSepPers instTy
          xm.assign instVal
        else
          let argTy ← instantiateMVars (← xm.getType)
          if (← isProp argTy) then
            let prf ← closeStepSideProp bn argTy
            xm.assign prf
          else
            throwError "sym_stxr: `{thmName}` left unresolved non-Prop parameter `{bn} : {argTy}`"
    mvarId.assign (← instantiateMVars (mkAppN cExpr xs))
    let (some okGoal, some failGoal) := (okMVar?, failMVar?)
      | throwError "sym_stxr: `{thmName}` missing `hcont_ok` or `hcont_fail`"
    return (okGoal, failGoal)

/-- Normalize `(nextPc, rb')` in a continuation goal `Reaches onExit pcRaw (ctx ∗ regsOwn rbRaw ∗ R) post`,
    and optionally flatten/re-associate the spatial precondition when `reassocPre = true`. -/
def finishStepCont (contGoal : MVarId) (baseExpr : Expr) (curOff : Nat)
    (normPcAndRegs : Bool := true) (reassocPre : Bool := false) : MetaM MVarId := do
  contGoal.withContext do
    let mut curGoal := contGoal
    if normPcAndRegs then
      let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      if goalTy.isAppOfArity ``Reaches 4 then
        let onExit := goalTy.getArg! 0
        let pcRaw := goalTy.getArg! 1
        let preRaw := (goalTy.getArg! 2).cleanupAnnotations
        let post := goalTy.getArg! 3
        if preRaw.isAppOfArity ``sepConj 2 then
          let ctx := preRaw.getArg! 0
          let rest1 := (preRaw.getArg! 1).cleanupAnnotations
          if rest1.isAppOfArity ``sepConj 2 && (rest1.getArg! 0).cleanupAnnotations.isAppOfArity ``regsOwn 1 then
            let rbRaw := (rest1.getArg! 0).cleanupAnnotations.getArg! 0
            let rTail := rest1.getArg! 1
            let (pcNorm, hPc) ← normNextPc baseExpr curOff pcRaw
            let (rbNorm, hRb) ← normMachineRegsCore rbRaw
            if pcNorm != pcRaw || rbNorm != rbRaw then
              let newPre := mkApp2 (mkConst ``sepConj) ctx
                (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm) rTail)
              let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcNorm newPre post)
              curGoal.assign (mkAppN (mkConst ``Reaches.congr_pc_regs_ctx)
                #[onExit, pcRaw, pcNorm, ctx, rTail, rbRaw, rbNorm, post, hPc, hRb, mNext])
              curGoal := mNext.mvarId!
    if reassocPre then
      let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      if goalTy.isAppOfArity ``Reaches 4 then
        let onExit := goalTy.getArg! 0
        let pc := goalTy.getArg! 1
        let pre := goalTy.getArg! 2
        let post := goalTy.getArg! 3
        let flat ← flattenSepConj pre
        let (cleanPre, hUn) := unflattenSepBig flat.atoms
        if cleanPre != pre then
          let hFlatEq ← mkEqTrans flat.eqProof hUn
          let hImp := mkApp3 (mkConst ``Entails.of_eq) pre cleanPre hFlatEq
          let mClean ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc cleanPre post)
          curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc pre cleanPre post hImp mClean)
          curGoal := mClean.mvarId!
    return curGoal


/-! ### 2.8 Unified Memory Load/Store Stepper (`noReloc` & `:lo12:`) -/

/-- Collect all `(roAtom, pl)` pairs from `RODataAtomLoaded roAtom pl` occurrences in `e`. -/
partial def collectRoDataAtoms (e : Expr) (acc : Array (Expr × Expr) := #[]) (depth : Nat := 3) :
    MetaM (Array (Expr × Expr)) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if c.isAppOfArity ``ObjLink.RODataAtomLoaded 2 || c.isAppOfArity ``RODataAtomLoaded 2 then
    return acc.push (c.getArg! 0, c.getArg! 1)
  if c.isAppOfArity ``sepConj 2 || c.isAppOfArity ``And 2 || c.isAppOfArity ``Entails 2 then
    let acc ← collectRoDataAtoms (c.getArg! 0) acc depth
    return (← collectRoDataAtoms (c.getArg! 1) acc depth)
  if c.isAppOfArity ``Eq 3 && (c.getArg! 0).cleanupAnnotations.isConstOf ``SepProp then
    return (← collectRoDataAtoms (c.getArg! 2) acc depth)
  if depth > 0 && c.isFVar then
    if let some letVal ← c.fvarId!.getValue? then
      return (← collectRoDataAtoms letVal acc (depth - 1))
  if depth > 0 && SepTacImpl.atomFamily? c == none && !c.hasMVar && !c.isFVar then
    let ty ← inferType c
    if ty.cleanupAnnotations.isConstOf ``SepProp then
      if let some u ← unfoldDefinition? c then
        return (← collectRoDataAtoms u acc (depth - 1))
  return acc

/-- Prove a `BitVec 64` linear additive equality `lhs = rhs` via `BitVec.eq_of_toNat_eq`,
    bounded `BitVec.toNat_{add,sub,ofNat,neg}` simplification, and `omega`. -/
def proveBv64AddrEq? (goalEq : Expr) : MetaM (Option Expr) :=
  SepTacImpl.withCappedHeartbeats? 15000 do
    let g := goalEq.cleanupAnnotations
    unless g.isAppOfArity ``Eq 3 do
      return none
    let lhs := g.getArg! 1
    let rhs := g.getArg! 2
    let lhsNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) lhs
    let rhsNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) rhs
    let natGoal ← mkEq lhsNat rhsNat
    let mNat ← mkFreshExprMVar natGoal
    let env ← getEnv
    let mut thms : SimpTheorems := {}
    for nm in #[
      ``BitVec.toNat_add, ``BitVec.toNat_sub, ``BitVec.toNat_ofNat, ``BitVec.toNat_neg,
      ``Nat.add_mod, ``Nat.mod_mod, ``Nat.mod_add_mod, ``Nat.add_mod_mod
    ] do
      if env.contains nm then
        thms ← thms.addConst nm
    let cfg : Simp.Config := {
      zetaDelta := false
      proj := true
      iota := true
      beta := true
      zeta := true
      decide := false
    }
    let ctx ← Simp.mkContext cfg #[thms] (← getSimpCongrTheorems)
    let simprocs ← Simp.getSimprocs
    let (res?, _) ← simpGoal mNat.mvarId! ctx (simprocs := #[simprocs])
    let closed ← match res? with
      | none => Pure.pure true
      | some (_, g') => SepTacImpl.tryOmegaMeta g'
    if closed then
      let hNat ← instantiateMVars mNat
      return some (mkApp4 (mkConst ``BitVec.eq_of_toNat_eq) (mkNatLit 64) lhs rhs hNat)
    return none

/-- Flatten nested `BitVec 64` additions/subtractions into `(constOffset, signedSymTerms)`. -/
partial def collectBv64AffineTerms (e : Expr) (pos : Bool := true) (depth : Nat := 8) :
    MetaM (BitVec 64 × Array (Bool × Expr)) := do
  let c := e.cleanupAnnotations
  if !c.hasFVar && !c.hasMVar then
    if let some v ← evalClosedBitVecNat? 64 c then
      return (if pos then v else 0#64 - v, #[])
  if depth == 0 then
    return (0#64, #[(pos, c)])
  if let some (a, b) := asBv64Add? c then
    let (ca, ta) ← collectBv64AffineTerms a pos (depth - 1)
    let (cb, tb) ← collectBv64AffineTerms b pos (depth - 1)
    return (ca + cb, ta ++ tb)
  if let some (a, b) := asBv64Sub? c then
    let (ca, ta) ← collectBv64AffineTerms a pos (depth - 1)
    let (cb, tb) ← collectBv64AffineTerms b (!pos) (depth - 1)
    return (ca + cb, ta ++ tb)
  return (0#64, #[(pos, c)])

/-- Fallback symbolic address offset matcher returning
    `some (offNatExpr, hAddr : eaNorm = bufAddr + BitVec.ofNat 64 offNatExpr)`.
    Runs ONLY after constant-offset `matchAddrOffset?` misses on every candidate. -/
def matchSymAddrOffset? (eaNorm bufAddr : Expr) : MetaM (Option (Expr × Expr)) := do
  let eaNorm ← instantiateMVars eaNorm
  let bufAddr ← instantiateMVars bufAddr
  if eaNorm.hasMVar || bufAddr.hasMVar then
    return none
  let wrapHint (offNatE hProof : Expr) : MetaM (Option (Expr × Expr)) := do
    let rhs ← mkAppM ``HAdd.hAdd #[bufAddr, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) offNatE]
    let goalTy ← mkEq eaNorm rhs
    let prfTy ← inferType hProof
    let hProof' ←
      if prfTy == goalTy then Pure.pure hProof
      else mkExpectedTypeHint hProof goalTy
    return some (offNatE, hProof')
  -- (a) Expand local `let`s and retry constant `matchAddrOffset?`
  let eaExp ← expandLocalLets eaNorm
  let bufExp ← expandLocalLets bufAddr
  if eaExp != eaNorm || bufExp != bufAddr then
    if let some (offNat, _, hSlice) ← matchAddrOffset? eaExp bufExp then
      return (← wrapHint (mkNatLit offNat) hSlice)
  -- (b) Fast `O(1)` relative offset decomposition (`base + off`, `base + (idx <<< k)`, etc.)
  if let some (offNatE, isZero, hRel) ← SepTacImpl.decomposeRelOffset? bufExp eaExp then
    let hAddr ←
      if isZero then
        mkEqTrans (← mkEqSymm hRel) (mkApp (mkConst ``eq_atomAddr_add_zero) bufExp)
      else
        mkEqSymm hRel
    return (← wrapHint offNatE hAddr)
  -- Commutative top-level `delta + bufExp`
  if let some (lhs, rhs) := asBv64Add? eaExp then
    if rhs.cleanupAnnotations == bufExp.cleanupAnnotations ||
       (← isDefEqAddrRoot rhs bufExp) then
      if let some kArg := SepTacImpl.asBv64OfNatArg? lhs then
        let hComm := mkApp3 (mkConst ``BitVec.add_comm) (mkNatLit 64) lhs rhs
        return (← wrapHint kArg hComm)
      else
        let offNatE := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) lhs
        let hComm := mkApp2 (mkConst ``bv64_eq_add_sym_comm) rhs lhs
        return (← wrapHint offNatE hComm)
  -- (c) Common-root affine cancellation (`(root + c1) + delta` vs `root + c2`, etc.)
  let (cEa, tEa) ← collectBv64AffineTerms eaExp true
  let (cBuf, tBuf) ← collectBv64AffineTerms bufExp true
  if !tBuf.isEmpty then
    let mut usedEa : Array Bool := Array.replicate tEa.size false
    let mut allBufMatched := true
    for (sgnB, termB) in tBuf do
      let mut foundIdx? : Option Nat := none
      for k in [0 : tEa.size] do
        if !usedEa[k]! && tEa[k]!.1 == sgnB then
          let termE := tEa[k]!.2
          if termB == termE || (← isDefEqAddrRoot termB termE) then
            foundIdx? := some k
            break
      match foundIdx? with
      | some k => usedEa := usedEa.set! k true
      | none =>
        allBufMatched := false
        break
    if allBufMatched then
      let cDiff : BitVec 64 := cEa - cBuf
      let mut remSyms : Array (Bool × Expr) := #[]
      for k in [0 : tEa.size] do
        if !usedEa[k]! then
          remSyms := remSyms.push tEa[k]!
      let offNatE? : Option Expr ← do
        if remSyms.isEmpty then
          if cDiff.toNat < 2 ^ 48 then Pure.pure (some (mkNatLit cDiff.toNat))
          else Pure.pure none
        else if remSyms.all (·.1) then
          let toNatTerm (s : Expr) : Expr :=
            match SepTacImpl.asBv64OfNatArg? s with
            | some kArg => kArg
            | none => mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) s
          let mut natSum := toNatTerm remSyms[0]!.2
          for j in [1 : remSyms.size] do
            natSum ← mkAppM ``HAdd.hAdd #[natSum, toNatTerm remSyms[j]!.2]
          if cDiff == 0#64 then
            Pure.pure (some natSum)
          else if cDiff.toNat < 2 ^ 48 then
            Pure.pure (some (← mkAppM ``HAdd.hAdd #[natSum, mkNatLit cDiff.toNat]))
          else
            let mut bvSum := remSyms[0]!.2
            for j in [1 : remSyms.size] do
              bvSum ← mkAppM ``HAdd.hAdd #[bvSum, remSyms[j]!.2]
            let negC := (0#64 - cDiff).toNat
            let bvAdj ←
              if negC < 2 ^ 48 then mkAppM ``HSub.hSub #[bvSum, mkBv64OfNat negC]
              else mkAppM ``HAdd.hAdd #[bvSum, mkBv64OfNat cDiff.toNat]
            Pure.pure (some (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) bvAdj))
        else
          let mut bvDiff : Expr ←
            if remSyms[0]!.1 then Pure.pure remSyms[0]!.2
            else mkAppM ``HSub.hSub #[mkBv64OfNat 0, remSyms[0]!.2]
          for j in [1 : remSyms.size] do
            if remSyms[j]!.1 then
              bvDiff ← mkAppM ``HAdd.hAdd #[bvDiff, remSyms[j]!.2]
            else
              bvDiff ← mkAppM ``HSub.hSub #[bvDiff, remSyms[j]!.2]
          let bvAdj ←
            if cDiff == 0#64 then Pure.pure bvDiff
            else if cDiff.toNat < 2 ^ 48 then mkAppM ``HAdd.hAdd #[bvDiff, mkBv64OfNat cDiff.toNat]
            else mkAppM ``HSub.hSub #[bvDiff, mkBv64OfNat (0#64 - cDiff).toNat]
          Pure.pure (some (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) bvAdj))
      if let some offNatE := offNatE? then
        let rhsExp ← mkAppM ``HAdd.hAdd #[bufExp, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) offNatE]
        let goalEq ← mkEq eaExp rhsExp
        if let some hEq ← proveBv64AddrEq? goalEq then
          return (← wrapHint offNatE hEq)
  return none

/-- Last-resort difference-based offset matcher using `ea = buf + BitVec.ofNat 64 (ea - buf).toNat`,
    gated by fvar/context relevance and only accepted by callers when the bounds check succeeds. -/
def matchSymAddrFallbackDiff? (eaNorm bufAddr : Expr) : MetaM (Option (Expr × Expr)) := do
  let eaNorm ← instantiateMVars eaNorm
  let bufAddr ← instantiateMVars bufAddr
  if eaNorm.hasMVar || bufAddr.hasMVar then
    return none
  let (_, stEa) ← (eaNorm.collectFVars).run {}
  let (_, stBuf) ← (bufAddr.collectFVars).run {}
  let sharesFVar := stBuf.fvarIds.any fun fv => stEa.fvarSet.contains fv
  let mut inLCtx := false
  if !sharesFVar then
    let bufC := bufAddr.cleanupAnnotations
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        let ty ← instantiateMVars decl.type
        if (ty.find? fun sub => sub.cleanupAnnotations == bufC).isSome then
          inLCtx := true
          break
  unless sharesFVar || inLCtx do
    return none
  let diffRaw ← mkAppM ``HSub.hSub #[eaNorm, bufAddr]
  let (diffClean, hDiff) ← simpValExpr diffRaw
  let offNatE := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) diffClean
  let hBase := mkApp2 (mkConst ``bv64_eq_add_sub_toNat) eaNorm bufAddr
  if diffClean == diffRaw then
    return some (offNatE, hBase)
  let fnDiff ← withLocalDeclD `_d bv64Type fun z => do
    let zNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) z
    mkLambdaFVars #[z] (← mkAppM ``HAdd.hAdd #[bufAddr, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) zNat])
  let hCongr ← mkCongrArg fnDiff hDiff
  return some (offNatE, ← mkEqTrans hBase hCongr)

/-- Prove symbolic slice bound `offNatE + widthNat ≤ fullBs.length` (or `offNatE + newBs.length ≤ fullBs.length`
    for stores) under a bounded heartbeat cap. -/
def proveSymSliceBound? (fullBs offNatE : Expr) (widthNat : Nat)
    (newBsAndLen? : Option (Expr × Expr)) : MetaM (Option Expr) :=
  SepTacImpl.withCappedHeartbeats? 15000 do
    let lhsWidth ← mkAppM ``HAdd.hAdd #[offNatE, mkNatLit widthNat]
    let lenInfo? ← proveByteListLength? fullBs
    match newBsAndLen? with
    | none =>
      if let some (bsLen, hLen) := lenInfo? then
        let p ← mkAppM ``LE.le #[lhsWidth, mkNatLit bsLen]
        if let some hLe ← proveNatSideProp? p then
          return some (mkApp6 (mkConst ``slice_bound_sym_of_length_eq)
            fullBs (mkNatLit bsLen) offNatE (mkNatLit widthNat) hLen hLe)
      let p ← mkAppM ``LE.le #[lhsWidth, mkApp2 (mkConst ``List.length [Level.zero]) bv8Type fullBs]
      proveNatSideProp? p
    | some (newBs, hNewLen) =>
      if let some (fullLen, hFull) := lenInfo? then
        let p ← mkAppM ``LE.le #[lhsWidth, mkNatLit fullLen]
        if let some hLe ← proveNatSideProp? p then
          return some (mkAppN (mkConst ``slice_bound_write_of_length_eq)
            #[fullBs, newBs, mkNatLit fullLen, mkNatLit widthNat, offNatE, hFull, hNewLen, hLe])
      let p ← mkAppM ``LE.le #[lhsWidth, mkApp2 (mkConst ``List.length [Level.zero]) bv8Type fullBs]
      if let some hLe ← proveNatSideProp? p then
        return some (mkAppN (mkConst ``slice_bound_write_sym_full)
          #[fullBs, newBs, mkNatLit widthNat, offNatE, hNewLen, hLe])
      return none

/-- Derive `(bsExpr, hPts : ctx ⊢ ptsTo baseAddr .discarded bsExpr)` from `RODataAtomLoaded roAtom pl`. -/
def deriveRoDataPtsTo? (ctx roAtom pl baseAddr : Expr) : MetaM (Option (Expr × Expr)) := do
  let roProp := mkApp2 (mkConst ``ObjLink.RODataAtomLoaded) roAtom pl
  let some hRo ← proveCtxEntails? ctx roProp | return none
  let relocsExpr := mkApp (mkConst ``ObjLink.ObjDataAtom.relocs) roAtom
  let nilReloc := mkApp (mkConst ``List.nil [Level.zero]) (mkConst ``ObjLink.RelocSite)
  if !roAtom.hasMVar && (← withTransparency .all <| isDefEq relocsExpr nilReloc) then
    let hNoRel := mkApp2 (mkConst ``Eq.refl [Level.one])
      (mkApp (mkConst ``List [Level.zero]) (mkConst ``ObjLink.RelocSite)) nilReloc
    let bsExpr := mkApp (mkConst ``ObjLink.ObjDataAtom.bytes) roAtom
    let szExpr := mkApp (mkConst ``ObjLink.ObjDataAtom.size) roAtom
    let lenEqProp ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bsExpr) szExpr
    if let some hLen ← (try some <$> closeStepSideProp `hlen lenEqProp catch _ => Pure.pure none) then
      let hImp := mkApp4 (mkConst ``ObjLink.roDataAtomLoaded_noRelocs) roAtom pl hNoRel hLen
      let ptsProp := mkApp3 (mkConst ``ptsTo) baseAddr (mkConst ``Dfrac.discarded) bsExpr
      let hPts := mkApp5 (mkConst ``Entails.trans) ctx roProp ptsProp hRo hImp
      return some (bsExpr, hPts)
  else if !roAtom.hasMVar then
    let checkProp ← mkEq (mkApp (mkConst ``ObjLink.checkRODataRelocs) roAtom) (mkConst ``Bool.true)
    if let some hOk ← mkCheckedDecideProof? checkProp then
      let rawBs := mkApp2 (mkConst ``ObjLink.realizeRODataBytes) roAtom pl
      let mut roThms : SimpTheorems := {}
      if let some atomConst := roAtom.getAppFn.constName? then
        roThms ← roThms.addDeclToUnfold atomConst
      for decl in #[
        ``ObjLink.realizeRODataBytes, ``ObjLink.roDataChunks,
        ``ObjLink.concatByteChunks, ``ObjLink.realizeDataRelocChunk,
        ``ObjLink.absDataRelocWidth, ``Option.getD
      ] do
        roThms ← roThms.addDeclToUnfold decl
      let env ← getEnv
      for lem in #[
        ``ite_true, ``ite_false, ``dite_true, ``dite_false,
        `List.take_zero, `List.take_succ_cons, `List.take_cons_succ, `List.take_nil,
        `List.drop_zero, `List.drop_succ_cons, `List.drop_nil,
        ``List.cons_append, ``List.nil_append, ``List.append_nil,
        ``List.replicate_zero, ``List.replicate_succ,
        ``Nat.sub_zero, ``Nat.succ_sub_succ_eq_sub,
        ``resolveTarget_zero, ``resolveTarget_eq, ``targetBase_sym, ``targetBase_atom
      ] do
        if env.contains lem then
          roThms ← roThms.addConst lem
      let roCtx ← Simp.mkContext
        (config := { decide := true, zeta := true, beta := true, iota := true, proj := true })
        (simpTheorems := #[roThms])
        (congrTheorems := (← getSimpCongrTheorems))
      let simprocs ← Simp.getSimprocs
      let (simpRes, _) ← Meta.simp rawBs roCtx #[simprocs]
      let bsExpr := simpRes.expr
      let hImpRaw := mkApp3 (mkConst ``ObjLink.roDataAtomLoaded_realizes_bytes) roAtom pl hOk
      let (ptsProp, hImp) ← match simpRes.proof? with
        | none =>
          let p := mkApp3 (mkConst ``ptsTo) baseAddr (mkConst ``Dfrac.discarded) bsExpr
          let h ← mkExpectedTypeHint hImpRaw (mkApp2 (mkConst ``Entails) roProp p)
          Pure.pure (p, h)
        | some hBsEq =>
          let p := mkApp3 (mkConst ``ptsTo) baseAddr (mkConst ``Dfrac.discarded) bsExpr
          let fn := Expr.lam `_bs (mkApp (mkConst ``List [Level.zero]) bv8Type)
            (mkApp2 (mkConst ``Entails) roProp
              (mkApp3 (mkConst ``ptsTo) baseAddr (mkConst ``Dfrac.discarded) (.bvar 0)))
            .default
          let hEqEnt ← mkCongrArg fn hBsEq
          let h ← mkEqMP hEqEnt hImpRaw
          Pure.pure (p, h)
      let hPts := mkApp5 (mkConst ``Entails.trans) ctx roProp ptsProp hRo hImp
      return some (bsExpr, hPts)
  return none

/-- Try deriving `ctx ⊢ ptsTo base .discarded bs` from a relocation-free `RODataAtomLoaded`
    entailed by `ctx` whose address matches `eaNorm`. -/
def tryFindCtxRoPtsTo? (ctx eaNorm : Expr) :
    MetaM (Option (Expr × Expr × Nat × Option Expr × Expr × Expr)) := do
  let mut cands ← collectRoDataAtoms ctx
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      cands ← collectRoDataAtoms decl.type cands
  for (roAtom, pl) in cands do
    let baseAddr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) pl
      (mkApp (mkConst ``ObjLink.ObjDataAtom.id) roAtom)
    if let some (offSlice, hExact?, hSlice) ← matchAddrOffset? eaNorm baseAddr then
      if let some (bsExpr, hPts) ← deriveRoDataPtsTo? ctx roAtom pl baseAddr then
        return some (baseAddr, bsExpr, offSlice, hExact?, hSlice, hPts)
  return none

/-- Symbolic-offset fallback counterpart to `tryFindCtxRoPtsTo?`: accepts a candidate `RODataAtomLoaded`
    only when both symbolic offset matching and `offNatE + widthNat ≤ bsExpr.length` succeed. -/
def tryFindCtxRoPtsToSym? (ctx eaNorm : Expr) (widthNat : Nat) (useDiffFallback : Bool) :
    MetaM (Option (Expr × Expr × Expr × Expr × Expr × Expr)) := do
  let mut cands ← collectRoDataAtoms ctx
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      cands ← collectRoDataAtoms decl.type cands
  for (roAtom, pl) in cands do
    let baseAddr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) pl
      (mkApp (mkConst ``ObjLink.ObjDataAtom.id) roAtom)
    let matched? ←
      if useDiffFallback then matchSymAddrFallbackDiff? eaNorm baseAddr
      else matchSymAddrOffset? eaNorm baseAddr
    if let some (offNatE, hSlice) := matched? then
      if let some (bsExpr, hPts) ← deriveRoDataPtsTo? ctx roAtom pl baseAddr then
        if let some hBnd ← proveSymSliceBound? bsExpr offNatE widthNat none then
          return some (baseAddr, bsExpr, offNatE, hSlice, hBnd, hPts)
  return none

/-- Prove `offSlice + width ≤ bs.length` rapidly when `bs.length = L` is statically known,
    falling back to `closeStepSideProp`. -/
def proveSliceBound (bsExpr : Expr) (boundNat : Nat) : MetaM Expr := do
  if let some (bsLen, hLen) ← proveByteListLength? bsExpr then
    if boundNat ≤ bsLen then
      let hLe ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit boundNat, mkNatLit bsLen])
      return mkApp5 (mkConst ``slice_bound_of_length_eq)
        bsExpr (mkNatLit bsLen) (mkNatLit boundNat) hLen hLe
  let bndProp ← mkAppM ``LE.le #[mkNatLit boundNat,
    mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bsExpr]
  closeStepSideProp `hbnd bndProp

def isNonPtsToAtom (e : Expr) : Bool :=
  match e.cleanupAnnotations.getAppFn.constName? with
  | some nm =>
    nm == ``ObjLink.CodeAtomLoaded || nm == ``ObjLink.CodeAtomRangeLoaded ||
    nm == ``ObjLink.RODataAtomLoaded ||
    nm == ``ObjLink.GotSlotFrozen || nm == ``ObjLink.VeneerLoaded
  | none => false

def isPtsToUAtom (e : Expr) : Bool :=
  let c := e.cleanupAnnotations
  c.isAppOfArity ``ptsToU8 3 || c.isAppOfArity ``ptsToU16 3 ||
  c.isAppOfArity ``ptsToU32 3 || c.isAppOfArity ``ptsToU64 3 ||
  c.isAppOfArity ``ptsToU128 3

def mkPtsToUFromBytes? (cand addr dq newBs : Expr) : Option Expr :=
  let headNm? := cand.cleanupAnnotations.getAppFn.constName?
  let bc := newBs.cleanupAnnotations
  match headNm? with
  | some nm =>
    if nm == ``ptsToU8 && bc.isAppOfArity ``List.cons 3 &&
       (bc.getArg! 2).cleanupAnnotations.isAppOfArity ``List.nil 1 then
      some (mkApp3 (mkConst ``ptsToU8) addr dq (bc.getArg! 1))
    else if nm == ``ptsToU16 && bc.isAppOfArity ``Arm64.leBytes16 1 then
      some (mkApp3 (mkConst ``ptsToU16) addr dq (bc.getArg! 0))
    else if nm == ``ptsToU32 && bc.isAppOfArity ``Arm64.leBytes32 1 then
      some (mkApp3 (mkConst ``ptsToU32) addr dq (bc.getArg! 0))
    else if nm == ``ptsToU64 && bc.isAppOfArity ``Arm64.leBytes64 1 then
      some (mkApp3 (mkConst ``ptsToU64) addr dq (bc.getArg! 0))
    else if nm == ``ptsToU128 && bc.isAppOfArity ``Arm64.leBytes128 1 then
      some (mkApp3 (mkConst ``ptsToU128) addr dq (bc.getArg! 0))
    else
      none
  | none => none

/-- Re-fold `ptsTo` after `regsOwn` back to a judgmentally equal `ptsToU*` wrapper. -/
def refoldAtomAfterRegs (contGoal : MVarId) (targetAtom : Expr) : MetaM MVarId := do
  contGoal.withContext do
    let gTy := (← instantiateMVars (← contGoal.getType)).cleanupAnnotations
    unless gTy.isAppOfArity ``Reaches 4 do return contGoal
    let onExit := gTy.getArg! 0
    let pcN := gTy.getArg! 1
    let pre := (gTy.getArg! 2).cleanupAnnotations
    let post := gTy.getArg! 3
    unless pre.isAppOfArity ``sepConj 2 do return contGoal
    let ctx := pre.getArg! 0
    let r1 := (pre.getArg! 1).cleanupAnnotations
    unless r1.isAppOfArity ``sepConj 2 do return contGoal
    let regsAtom := r1.getArg! 0
    unless regsAtom.cleanupAnnotations.isAppOfArity ``regsOwn 1 do return contGoal
    let rbN := regsAtom.cleanupAnnotations.getArg! 0
    let r2 := (r1.getArg! 1).cleanupAnnotations
    unless r2.isAppOfArity ``sepConj 2 do return contGoal
    let rawAtom := r2.getArg! 0
    let frameExpr := r2.getArg! 1
    if rawAtom == targetAtom then return contGoal
    let targetBody ← match (← unfoldDefinition? targetAtom) with
      | some u => Pure.pure u
      | none => Pure.pure targetAtom
    unless rawAtom.cleanupAnnotations == targetBody.cleanupAnnotations ||
           (← withReducibleAndInstances <| isDefEq rawAtom targetBody) do
      return contGoal
    let hRefl ← mkExpectedTypeHint
      (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) targetAtom)
      (← mkEq rawAtom targetAtom)
    let newPre := mkApp2 (mkConst ``sepConj) ctx
      (mkApp2 (mkConst ``sepConj) regsAtom (mkApp2 (mkConst ``sepConj) targetAtom frameExpr))
    let mNew ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcN newPre post)
    contGoal.assign (mkAppN (mkConst ``Reaches.congr_atom_after_regs)
      #[onExit, pcN, ctx, frameExpr, rbN, rawAtom, targetAtom, post, hRefl, mNew])
    return mNew.mvarId!

/-- Adjacent pair `(cand1, cand2)` of `ptsTo` / `ptsToU*` spatial atoms covering `[addr1, addr1 + len1 + len2)`. -/
structure AdjacentPtsToPair where
  idx1 : Nat
  idx2 : Nat
  cand1 : Expr
  cand2 : Expr
  addr1 : Expr
  addr2 : Expr
  dq : Expr
  bs1 : Expr
  bs2 : Expr
  len1 : Nat
  len2 : Nat
  hL1 : Expr
  hL2 : Expr
  hAdj : Expr
  offSlice : Nat
  hExact? : Option Expr
  hSlice : Expr

/-- Search `flatAtoms` for two distinct adjacent `ptsTo` / `ptsToU*` atoms whose combined span
    `[addr1, addr1 + len1 + len2)` covers `[eaNorm, eaNorm + accessLen)`. -/
def findAdjacentPtsToPair? (flatAtoms : Array Expr) (ctxIdxs : Array Nat) (regsIdx : Nat)
    (eaNorm : Expr) (accessLen : Nat) (requireFull : Bool) :
    MetaM (Option AdjacentPtsToPair) := do
  for i in [0 : flatAtoms.size] do
    if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
      let cand1 := flatAtoms[i]!
      if let some (addr1, dq1, bs1) := SepTacImpl.asPtsTo? cand1 then
        let dq1Ok ← if requireFull then SepTacImpl.isFullDfrac dq1 else Pure.pure true
        if dq1Ok then
          if let some (offSlice, hExact?, hSlice) ← matchAddrOffset? eaNorm addr1 then
            if let some (len1, hL1) ← proveByteListLength? bs1 then
              if len1 > 0 then
                for j in [0 : flatAtoms.size] do
                  if j != i && !ctxIdxs.contains j && j != regsIdx && !isNonPtsToAtom flatAtoms[j]! then
                    let cand2 := flatAtoms[j]!
                    if let some (addr2, dq2, bs2) := SepTacImpl.asPtsTo? cand2 then
                      let dq2Ok ←
                        if requireFull then
                          SepTacImpl.isFullDfrac dq2
                        else if dq1.cleanupAnnotations == dq2.cleanupAnnotations then
                          Pure.pure true
                        else if !dq1.hasMVar && !dq2.hasMVar then
                          withReducibleAndInstances <| isDefEq dq1 dq2
                        else
                          Pure.pure false
                      if dq2Ok then
                        if let some (len2, hL2) ← proveByteListLength? bs2 then
                          if len2 > 0 && offSlice + accessLen ≤ len1 + len2 &&
                             len1 + len2 ≤ 2 ^ 64 then
                            if let some (offAdj, _, hAdj) ← matchAddrOffset? addr2 addr1 then
                              if offAdj == len1 then
                                let dq := if requireFull then mkConst ``Dfrac.full else dq1
                                return some {
                                  idx1 := i, idx2 := j, cand1, cand2, addr1, addr2, dq,
                                  bs1, bs2, len1, len2, hL1, hL2, hAdj, offSlice, hExact?, hSlice
                                }
  return none

/-- Join `cand1 ∗ cand2` after `regsOwn rbExpr` into `ptsTo addr1 dq (bs1 ++ bs2)`. -/
def joinPtsToPairGoal (arrGoal : MVarId) (onExit targetPc ctx frameExpr rbExpr post : Expr)
    (pair : AdjacentPtsToPair) : MetaM (MVarId × Expr) := do
  let joinedBs ← mkAppM ``HAppend.hAppend #[pair.bs1, pair.bs2]
  let pts1 := mkApp3 (mkConst ``ptsTo) pair.addr1 pair.dq pair.bs1
  let pts2 := mkApp3 (mkConst ``ptsTo) pair.addr2 pair.dq pair.bs2
  let ha1 ← mkExpectedTypeHint
    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) pts1)
    (← mkEq pair.cand1 pts1)
  let ha2 ← mkExpectedTypeHint
    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) pts2)
    (← mkEq pair.cand2 pts2)
  let hbnd := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true)
  let joinedPts := mkApp3 (mkConst ``ptsTo) pair.addr1 pair.dq joinedBs
  let joinedPre := mkApp2 (mkConst ``sepConj) ctx
    (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbExpr)
      (mkApp2 (mkConst ``sepConj) joinedPts frameExpr))
  let mJoined ← mkFreshExprSyntheticOpaqueMVar
    (mkApp4 (mkConst ``Reaches) onExit targetPc joinedPre post)
  arrGoal.assign (mkAppN (mkConst ``Reaches.join_ptsTo_pair_after_regs)
    #[onExit, targetPc, ctx, frameExpr, rbExpr, pair.cand1, pair.cand2,
      pair.addr1, pair.addr2, pair.dq, pair.bs1, pair.bs2,
      mkNatLit pair.len1, mkNatLit pair.len2, post,
      ha1, ha2, pair.hL1, pair.hL2, pair.hAdj, hbnd, mJoined])
  return (mJoined.mvarId!, joinedBs)

/-- Split `ptsTo addr1 dq (bs1 ++ bs2)` after `regsOwn rbN` back into `atom1 ∗ atom2`. -/
def splitPtsToPairGoal (contGoal : MVarId)
    (onExit pcN ctx frameExpr rbN post : Expr)
    (addr1 addr2 dq atom1 atom2 bs1 bs2 : Expr)
    (len1 len2 : Nat) (hL1 hL2 hAdj : Expr) : MetaM MVarId := do
  let pts1 := mkApp3 (mkConst ``ptsTo) addr1 dq bs1
  let pts2 := mkApp3 (mkConst ``ptsTo) addr2 dq bs2
  let ha1 ← mkExpectedTypeHint
    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) pts1)
    (← mkEq atom1 pts1)
  let ha2 ← mkExpectedTypeHint
    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) pts2)
    (← mkEq atom2 pts2)
  let hbnd := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true)
  let splitPre := mkRightSepChain #[ctx, mkApp (mkConst ``regsOwn) rbN, atom1, atom2] frameExpr
  let mSplit ← mkFreshExprSyntheticOpaqueMVar
    (mkApp4 (mkConst ``Reaches) onExit pcN splitPre post)
  contGoal.assign (mkAppN (mkConst ``Reaches.split_ptsTo_pair_after_regs)
    #[onExit, pcN, ctx, frameExpr, rbN, atom1, atom2,
      addr1, addr2, dq, bs1, bs2,
      mkNatLit len1, mkNatLit len2, post,
      ha1, ha2, hL1, hL2, hAdj, hbnd, mSplit])
  return mSplit.mvarId!

/-- Pre-prove all adjacency and `Dfrac` equalities for coalescing `k ≥ 2` `ptsTo` chunks
    `(cand, addr, dq, bs)`, returning `(mergedBs, stepProofs)` where each step proof is
    `(ha1, ha2, hdq, hadj)` for `reaches_coalesce_ptsTo_pair_after_regs`. -/
def prepareReachesPtsToCoalesce?
    (chunks : Array (Expr × Expr × Expr × Expr)) :
    MetaM (Option (Expr × Array (Expr × Expr × Expr × Expr × Expr × Expr))) := do
  if chunks.size < 2 then return none
  let (cand0, addr0, dq0, bs0) := chunks[0]!
  let mut curAtom := cand0
  let mut curBs := bs0
  let mut steps : Array (Expr × Expr × Expr × Expr × Expr × Expr) := #[]
  for k in [1 : chunks.size] do
    let (candK, addrK, dqK, bsK) := chunks[k]!
    let ptsCur := mkApp3 (mkConst ``ptsTo) addr0 dq0 curBs
    let ptsK := mkApp3 (mkConst ``ptsTo) addrK dqK bsK
    let sStep ← saveState
    let ha1? ← try
      Pure.pure (some (← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) ptsCur) (← mkEq curAtom ptsCur)))
    catch _ => restoreState sStep; Pure.pure none
    let some ha1 := ha1? | return none
    let ha2? ← try
      Pure.pure (some (← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) ptsK) (← mkEq candK ptsK)))
    catch _ => restoreState sStep; Pure.pure none
    let some ha2 := ha2? | return none
    let hdq? ← (do
      let sDq ← saveState
      if (← withReducibleAndInstances <| isDefEq dqK dq0) then
        return some (← mkExpectedTypeHint
          (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Dfrac) dq0) (← mkEq dqK dq0))
      restoreState sDq
      return none)
    let some hdq := hdq? | return none
    let adjProp := Carbon.SpatialPlanner.mkBv64EqExpr
      (Carbon.SpatialPlanner.mkBv64AddExpr addr0
        (Carbon.SpatialPlanner.mkBv64OfNatExpr (Carbon.SpatialPlanner.mkByteListLenExpr curBs)))
      addrK
    let some hadj ← Carbon.SpatialPlanner.proveSpatialBvProp? adjProp | return none
    steps := steps.push (curAtom, curBs, ha1, ha2, hdq, hadj)
    curBs ← mkAppM ``HAppend.hAppend #[curBs, bsK]
    curAtom := mkApp3 (mkConst ``ptsTo) addr0 dq0 curBs
  return some (curBs, steps)

/-- Apply `reaches_coalesce_ptsTo_pair_after_regs` iteratively to merge `cands[0..k)` right after
    `regsOwn rbExpr` into a single `ptsTo addr0 dq0 mergedBs`. -/
def applyReachesPtsToCoalesce (arrGoal : MVarId)
    (onExit targetPc ctx frameExpr rbExpr post : Expr)
    (chunks : Array (Expr × Expr × Expr × Expr))
    (steps : Array (Expr × Expr × Expr × Expr × Expr × Expr)) : MetaM MVarId := do
  let (_, addr0, dq0, _) := chunks[0]!
  let cands := chunks.map (·.1)
  let mut curGoal := arrGoal
  for idx in [0 : steps.size] do
    let k := idx + 1
    let (candK, addrK, dqK, bsK) := chunks[k]!
    let (curAtom, curBs, ha1, ha2, hdq, hadj) := steps[idx]!
    let nextBs ← mkAppM ``HAppend.hAppend #[curBs, bsK]
    let nextPts := mkApp3 (mkConst ``ptsTo) addr0 dq0 nextBs
    let tailR := mkRightSepChain (cands.extract (k + 1) cands.size) frameExpr
    let nextPre := mkApp2 (mkConst ``sepConj) ctx
      (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbExpr)
        (mkApp2 (mkConst ``sepConj) nextPts tailR))
    let mNext ← mkFreshExprSyntheticOpaqueMVar
      (mkApp4 (mkConst ``Reaches) onExit targetPc nextPre post)
    curGoal.assign (mkAppN (mkConst ``reaches_coalesce_ptsTo_pair_after_regs)
      #[onExit, targetPc, ctx, tailR, rbExpr, curAtom, candK,
        addr0, addrK, dq0, dqK, curBs, bsK, post, ha1, ha2, hdq, hadj, mNext])
    curGoal := mNext.mvarId!
  return curGoal

/-- Step a decoded load or store instruction (`isLo12 = false` for `noReloc`, `isLo12 = true` for
    `:lo12:` relocated loads/stores), updating spatial resources and normalizing `(nextPc, rb')`. -/
def stepMemInstrCore (mvarId : MVarId)
    (onExit pcOrig targetPc : Expr) (hPcEq? : Option Expr) (P post : Expr)
    (baseExpr atomExpr ctx _hCode : Expr) (ctxIdxs : Array Nat)
    (flatAtoms : Array Expr) (regsIdx : Nat) (rbExpr : Expr)
    (curOff : Nat) (isLo12 : Bool)
    (instExpr : Expr) (baseStepArgs : Array (Name × Expr))
    (isRange : Bool := false) (isAutoLoop : Bool := false) : MetaM MVarId := do
  let _ := atomExpr
  let thmReadExact :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memRead else ``step_atom_ldstLo12_memRead)
    else (if isRange then ``step_word_memRead else ``step_atom_memRead_noReloc)
  let thmReadSlice :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memRead_slice else ``step_atom_ldstLo12_memRead_slice)
    else (if isRange then ``step_word_memRead_slice else ``step_atom_memRead_slice_noReloc)
  let thmWritePtsTo :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memWrite_ptsTo else ``step_atom_ldstLo12_memWrite_ptsTo)
    else (if isRange then ``step_word_memWrite_ptsTo else ``step_atom_memWrite_ptsTo_noReloc)
  let thmWriteSlice :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memWrite_slice else ``step_atom_ldstLo12_memWrite_slice)
    else (if isRange then ``step_word_memWrite_slice else ``step_atom_memWrite_slice_noReloc)
  let thmWriteUninitExact :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memWrite_uninit_exact else ``step_atom_ldstLo12_memWrite_uninit_exact)
    else (if isRange then ``step_word_memWrite_uninit_exact else ``step_atom_memWrite_uninit_exact_noReloc)
  let thmWriteUninitPrefix :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memWrite_uninit_prefix else ``step_atom_ldstLo12_memWrite_uninit_prefix)
    else (if isRange then ``step_word_memWrite_uninit_prefix else ``step_atom_memWrite_uninit_prefix_noReloc)
  let thmWriteUninitSuffix :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memWrite_uninit_suffix else ``step_atom_ldstLo12_memWrite_uninit_suffix)
    else (if isRange then ``step_word_memWrite_uninit_suffix else ``step_atom_memWrite_uninit_suffix_noReloc)
  let thmWriteUninitSlice :=
    if isLo12 then (if isRange then ``step_singleReloc_ldstLo12_memWrite_uninit_slice else ``step_atom_ldstLo12_memWrite_uninit_slice)
    else (if isRange then ``step_word_memWrite_uninit_slice else ``step_atom_memWrite_uninit_slice_noReloc)
  let thmRmwExact := if isRange then ``step_word_memRmw else ``step_atom_memRmw_noReloc
  let thmRmwSlice := if isRange then ``step_word_memRmw_slice else ``step_atom_memRmw_slice_noReloc
  -- Case A: Memory Load (`evalMemReadAddr?`)
  if let some (eaNorm, widthNat, hAd) ← evalMemReadAddrMeta? targetPc instExpr rbExpr then
    let hSp ← proveCheckMemSPAligned instExpr rbExpr
    -- 1. Search spatial `flatAtoms` for matching `ptsTo` / `ptsToU*` / `BssDataAtomInit`
    for i in [0 : flatAtoms.size] do
      if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
        let cand := flatAtoms[i]!
        if let some (bufAddr, _dqExpr, bsExpr) := asPtsToOrBss? cand then
          if let some (offSlice, hExact?, hSlice) ← matchAddrOffset? eaNorm bufAddr then
            let lenInfo? ← proveByteListLength? bsExpr
            let canRead ←
              match lenInfo? with
              | some (bsLen, _) => Pure.pure (decide (offSlice + widthNat ≤ bsLen))
              | none =>
                let p ← mkAppM ``LE.le #[mkNatLit (offSlice + widthNat),
                  mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bsExpr]
                Pure.pure (← proveNatSideProp? p).isSome
            if canRead then
              let consumed := ctxIdxs ++ #[regsIdx, i]
              let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
              -- Exact read when `offSlice = 0`, `eaNorm` matches `bufAddr`, and `bsLen == widthNat`
              if let some (bsLen, hLen) := lenInfo? then
                let sameAddr ←
                  if eaNorm == bufAddr then Pure.pure true
                  else if hExact?.isSome then isDefEqAddrRoot eaNorm bufAddr
                  else Pure.pure false
                if offSlice == 0 && sameAddr && bsLen == widthNat then
                  let (_pcN, _rbN, hFin) ←
                    evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr bsExpr bsExpr none curOff
                  let thm := thmReadExact
                  let args := baseStepArgs ++
                    #[(`hsp, hSp), (`had, hAd), (`hlen, hLen), (`hfin, hFin)]
                  let mut contGoal ← applyStepLemma arrGoal thm args
                  if isPtsToUAtom cand then
                    contGoal ← refoldAtomAfterRegs contGoal cand
                  return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := false))
              -- Subslice read
              let hBnd ← proveSliceBound bsExpr (offSlice + widthNat)
              let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
                bsExpr (mkNatLit offSlice) (mkNatLit widthNat)
              let (sliceClean, hSliceEq) ← simplifyReadSlice bsExpr offSlice widthNat
              let (_pcN, _rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
                rawSlice sliceClean (some hSliceEq) curOff
              let thm := thmReadSlice
              let args := baseStepArgs ++
                #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
              let mut contGoal ← applyStepLemma arrGoal thm args
              if isPtsToUAtom cand then
                contGoal ← refoldAtomAfterRegs contGoal cand
              return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := false))
    -- 1b. Fallback: pair of adjacent `ptsTo` / `ptsToU*` atoms covering `[eaNorm, eaNorm + widthNat)`
    if let some pair ← findAdjacentPtsToPair? flatAtoms ctxIdxs regsIdx eaNorm widthNat false then
      let consumed := ctxIdxs ++ #[regsIdx, pair.idx1, pair.idx2]
      let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
        #[ctx, mkApp (mkConst ``regsOwn) rbExpr, pair.cand1, pair.cand2] flatAtoms consumed
      let (joinedGoal, joinedBs) ←
        joinPtsToPairGoal arrGoal onExit targetPc ctx frameExpr rbExpr post pair
      let (pcN, rbN, contJoined) ← (do
        if pair.offSlice == 0 && eaNorm == pair.addr1 && pair.len1 + pair.len2 == widthNat then
          if let some (_, hJoinedLen) ← proveByteListLength? joinedBs then
            let (pcN, rbN, hFin) ←
              evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr joinedBs joinedBs none curOff
            let thm := thmReadExact
            let args := baseStepArgs ++
              #[(`hsp, hSp), (`had, hAd), (`hlen, hJoinedLen), (`hfin, hFin)]
            let cg ← applyStepLemma joinedGoal thm args
            return (pcN, rbN, cg)
        let hBnd ← proveSliceBound joinedBs (pair.offSlice + widthNat)
        let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
          joinedBs (mkNatLit pair.offSlice) (mkNatLit widthNat)
        let (sliceClean, hSliceEq) ← simplifyReadSlice joinedBs pair.offSlice widthNat
        let (pcN, rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
          rawSlice sliceClean (some hSliceEq) curOff
        let thm := thmReadSlice
        let args := baseStepArgs ++
          #[(`hsp, hSp), (`had, hAd), (`haddr, pair.hSlice), (`hbnd, hBnd), (`hfin, hFin)]
        let cg ← applyStepLemma joinedGoal thm args
        return (pcN, rbN, cg))
      let splitGoal ← splitPtsToPairGoal contJoined onExit pcN ctx frameExpr rbN post
        pair.addr1 pair.addr2 pair.dq pair.cand1 pair.cand2 pair.bs1 pair.bs2
        pair.len1 pair.len2 pair.hL1 pair.hL2 pair.hAdj
      return (← finishStepCont splitGoal baseExpr curOff (normPcAndRegs := false))
    -- 2. Fallback: persistent read from `RODataAtomLoaded` inside `ctx`
    if let some (bufAddr, bsExpr, offSlice, _, hSlice, hCtxPts) ← tryFindCtxRoPtsTo? ctx eaNorm then
      let hBnd ← proveSliceBound bsExpr (offSlice + widthNat)
      let consumed := ctxIdxs ++ #[regsIdx]
      let (arrGoal0, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
        #[ctx, mkApp (mkConst ``regsOwn) rbExpr] flatAtoms consumed
      let discPts := mkApp3 (mkConst ``ptsTo) bufAddr (mkConst ``Dfrac.discarded) bsExpr
      let ctxPersInst ← synthInstOrSepPers (mkApp (mkConst ``SepPersistent) ctx)
      let midPre := mkApp2 (mkConst ``sepConj) ctx
        (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbExpr)
          (mkApp2 (mkConst ``sepConj) discPts frameExpr))
      let mWithPts ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc midPre post)
      arrGoal0.assign (mkAppN (mkConst ``Reaches.with_ctx_ptsTo_discarded)
        #[onExit, targetPc, ctx, frameExpr, ctxPersInst, rbExpr, bufAddr, bsExpr, post, hCtxPts, mWithPts])
      let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
        bsExpr (mkNatLit offSlice) (mkNatLit widthNat)
      let (sliceClean, hSliceEq) ← simplifyReadSlice bsExpr offSlice widthNat
      let (pcN, rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
        rawSlice sliceClean (some hSliceEq) curOff
      let thm := thmReadSlice
      let args := baseStepArgs ++
        #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
      let contWithPts ← applyStepLemma mWithPts.mvarId! thm args
      let cleanContPre := mkApp2 (mkConst ``sepConj) ctx
        (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbN) frameExpr)
      let mDrop ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcN cleanContPre post)
      contWithPts.assign (mkApp9 (mkConst ``Reaches.drop_discarded_after_regs)
        onExit pcN ctx frameExpr rbN bufAddr bsExpr post mDrop)
      return mDrop.mvarId!
    -- 2b. Fallback: persistent `RODataAtomLoaded` atom in `flatAtoms` outside `ctxIdxs`
    for j in [0 : flatAtoms.size] do
      if !ctxIdxs.contains j && j != regsIdx then
        let roCand := flatAtoms[j]!
        if let some roPersInst ← synthSepPersistent? roCand then
          if let some (bufAddr, bsExpr, offSlice, _, hSlice, hRoPts) ← tryFindCtxRoPtsTo? roCand eaNorm then
            let hBnd ← proveSliceBound bsExpr (offSlice + widthNat)
            let consumed := ctxIdxs ++ #[regsIdx, j]
            let (arrGoal0, frameOuter) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
              #[ctx, mkApp (mkConst ``regsOwn) rbExpr, roCand] flatAtoms consumed
            let frameWithRo := mkApp2 (mkConst ``sepConj) roCand frameOuter
            let discPts := mkApp3 (mkConst ``ptsTo) bufAddr (mkConst ``Dfrac.discarded) bsExpr
            let midPre := mkApp2 (mkConst ``sepConj) ctx
              (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbExpr)
                (mkApp2 (mkConst ``sepConj) discPts frameWithRo))
            let mWithPts ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc midPre post)
            arrGoal0.assign (mkAppN (mkConst ``Reaches.with_ro_ptsTo_discarded)
              #[onExit, targetPc, ctx, roCand, frameOuter, roPersInst, rbExpr, bufAddr, bsExpr, post, hRoPts, mWithPts])
            let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
              bsExpr (mkNatLit offSlice) (mkNatLit widthNat)
            let (sliceClean, hSliceEq) ← simplifyReadSlice bsExpr offSlice widthNat
            let (pcN, rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
              rawSlice sliceClean (some hSliceEq) curOff
            let thm := thmReadSlice
            let args := baseStepArgs ++
              #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
            let contWithPts ← applyStepLemma mWithPts.mvarId! thm args
            let cleanContPre := mkApp2 (mkConst ``sepConj) ctx
              (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbN) frameWithRo)
            let mDrop ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcN cleanContPre post)
            contWithPts.assign (mkApp9 (mkConst ``Reaches.drop_discarded_after_regs)
              onExit pcN ctx frameWithRo rbN bufAddr bsExpr post mDrop)
            return mDrop.mvarId!
    -- 3. Fallback: symbolic-offset subslice read from `ptsTo` / `ptsToU*` / `BssDataAtomInit`
    --    or persistent `RODataAtomLoaded` (structured Tiers a-c only; always enabled for explicit
    --    `sym_step` and for closed `let`-expanded offsets, and enabled in `sym_steps`/`sym_block`
    --    via `sym_steps!`/`sym_block!` or `carbon.stepper.symReadSlice`)
    let allowSymRead := !isAutoLoop || (← getOptions).getBool `carbon.stepper.symReadSlice false
    for useDiffFallback in #[false] do
      for i in [0 : flatAtoms.size] do
        if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
          let cand := flatAtoms[i]!
          if let some (bufAddr, _dqExpr, bsExpr) := asPtsToOrBss? cand then
            let matched? ←
              if useDiffFallback then matchSymAddrFallbackDiff? eaNorm bufAddr
              else matchSymAddrOffset? eaNorm bufAddr
            if let some (offNatE, hSlice) := matched? then
              let offLit? ← evalClosedNat? offNatE
              if allowSymRead || offLit?.isSome then
                if let some hBnd ← proveSymSliceBound? bsExpr offNatE widthNat none then
                  let consumed := ctxIdxs ++ #[regsIdx, i]
                  let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                    #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                  let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
                    bsExpr offNatE (mkNatLit widthNat)
                  let (sliceClean, hSliceEq?) ←
                    match offLit? with
                    | some offLit =>
                      let (sc, hs) ← simplifyReadSlice bsExpr offLit widthNat
                      Pure.pure (sc, some hs)
                    | none => Pure.pure (rawSlice, none)
                  let (_pcN, _rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
                    rawSlice sliceClean hSliceEq? curOff
                  let args := baseStepArgs ++
                    #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
                  let mut contGoal ← applyStepLemma arrGoal thmReadSlice args
                  if isPtsToUAtom cand then
                    contGoal ← refoldAtomAfterRegs contGoal cand
                  return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := false))
      if allowSymRead then
        if let some (bufAddr, bsExpr, offNatE, hSlice, hBnd, hCtxPts) ←
            tryFindCtxRoPtsToSym? ctx eaNorm widthNat useDiffFallback then
          let consumed := ctxIdxs ++ #[regsIdx]
          let (arrGoal0, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
            #[ctx, mkApp (mkConst ``regsOwn) rbExpr] flatAtoms consumed
          let discPts := mkApp3 (mkConst ``ptsTo) bufAddr (mkConst ``Dfrac.discarded) bsExpr
          let ctxPersInst ← synthInstOrSepPers (mkApp (mkConst ``SepPersistent) ctx)
          let midPre := mkApp2 (mkConst ``sepConj) ctx
            (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbExpr)
              (mkApp2 (mkConst ``sepConj) discPts frameExpr))
          let mWithPts ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc midPre post)
          arrGoal0.assign (mkAppN (mkConst ``Reaches.with_ctx_ptsTo_discarded)
            #[onExit, targetPc, ctx, frameExpr, ctxPersInst, rbExpr, bufAddr, bsExpr, post, hCtxPts, mWithPts])
          let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
            bsExpr offNatE (mkNatLit widthNat)
          let (sliceClean, hSliceEq?) ←
            match (← evalClosedNat? offNatE) with
            | some offLit =>
              let (sc, hs) ← simplifyReadSlice bsExpr offLit widthNat
              Pure.pure (sc, some hs)
            | none => Pure.pure (rawSlice, none)
          let (pcN, rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
            rawSlice sliceClean hSliceEq? curOff
          let args := baseStepArgs ++
            #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
          let contWithPts ← applyStepLemma mWithPts.mvarId! thmReadSlice args
          let cleanContPre := mkApp2 (mkConst ``sepConj) ctx
            (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbN) frameExpr)
          let mDrop ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcN cleanContPre post)
          contWithPts.assign (mkApp9 (mkConst ``Reaches.drop_discarded_after_regs)
            onExit pcN ctx frameExpr rbN bufAddr bsExpr post mDrop)
          return mDrop.mvarId!
        for j in [0 : flatAtoms.size] do
          if !ctxIdxs.contains j && j != regsIdx then
            let roCand := flatAtoms[j]!
            if let some roPersInst ← synthSepPersistent? roCand then
              if let some (bufAddr, bsExpr, offNatE, hSlice, hBnd, hRoPts) ←
                  tryFindCtxRoPtsToSym? roCand eaNorm widthNat useDiffFallback then
                let consumed := ctxIdxs ++ #[regsIdx, j]
                let (arrGoal0, frameOuter) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                  #[ctx, mkApp (mkConst ``regsOwn) rbExpr, roCand] flatAtoms consumed
                let frameWithRo := mkApp2 (mkConst ``sepConj) roCand frameOuter
                let discPts := mkApp3 (mkConst ``ptsTo) bufAddr (mkConst ``Dfrac.discarded) bsExpr
                let midPre := mkApp2 (mkConst ``sepConj) ctx
                  (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbExpr)
                    (mkApp2 (mkConst ``sepConj) discPts frameWithRo))
                let mWithPts ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc midPre post)
                arrGoal0.assign (mkAppN (mkConst ``Reaches.with_ro_ptsTo_discarded)
                  #[onExit, targetPc, ctx, roCand, frameOuter, roPersInst, rbExpr, bufAddr, bsExpr, post, hRoPts, mWithPts])
                let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
                  bsExpr offNatE (mkNatLit widthNat)
                let (sliceClean, hSliceEq?) ←
                  match (← evalClosedNat? offNatE) with
                  | some offLit =>
                    let (sc, hs) ← simplifyReadSlice bsExpr offLit widthNat
                    Pure.pure (sc, some hs)
                  | none => Pure.pure (rawSlice, none)
                let (pcN, rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
                  rawSlice sliceClean hSliceEq? curOff
                let args := baseStepArgs ++
                  #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
                let contWithPts ← applyStepLemma mWithPts.mvarId! thmReadSlice args
                let cleanContPre := mkApp2 (mkConst ``sepConj) ctx
                  (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbN) frameWithRo)
                let mDrop ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcN cleanContPre post)
                contWithPts.assign (mkApp9 (mkConst ``Reaches.drop_discarded_after_regs)
                  onExit pcN ctx frameWithRo rbN bufAddr bsExpr post mDrop)
                return mDrop.mvarId!
    -- 4. Fallback: Rust spatial-carving & multi-chunk coalescing planner (`bv-smt --plan-spatial`)
    if Carbon.SpatialPlanner.proofLib.sep.useSpatialPlanner.get (← getOptions) && !eaNorm.hasExprMVar then
      let customTags ← IO.mkRef (#[] : Array (Expr × String))
      let mut lhsChunks : Array Carbon.SpatialPlanner.SpatialChunk := #[]
      let mut seenTags : Array String := #[]
      for i in [0 : flatAtoms.size] do
        if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
          if let some (bufAddr, dqExpr, bsExpr) := asPtsToOrBss? flatAtoms[i]! then
            if !bufAddr.hasExprMVar then
              let fTag ← Carbon.SpatialPlanner.assignFracTag dqExpr customTags
              if !seenTags.contains fTag then
                seenTags := seenTags.push fTag
              lhsChunks := lhsChunks.push {
                slot := i
                base := bufAddr
                len := Carbon.SpatialPlanner.mkByteListLenExpr bsExpr
                kind := .ptsTo
                fracTag := fTag
              }
      if !lhsChunks.isEmpty then
        let mut tgtChunks : Array Carbon.SpatialPlanner.SpatialChunk := #[]
        for tIdx in [0 : seenTags.size] do
          tgtChunks := tgtChunks.push {
            slot := tIdx
            base := eaNorm
            len := mkNatLit widthNat
            kind := .ptsTo
            fracTag := seenTags[tIdx]!
          }
        let plans ← Carbon.SpatialPlanner.planSpatialChunks lhsChunks tgtChunks
        for plan in plans do
          if !plan.srcSlots.isEmpty then
            let mut chunks : Array (Expr × Expr × Expr × Expr) := #[]
            let mut validSlots := true
            let mut seenS : Array Nat := #[]
            for sIdx in plan.srcSlots do
              if sIdx ≥ flatAtoms.size || seenS.contains sIdx then
                validSlots := false
              else
                seenS := seenS.push sIdx
                match asPtsToOrBss? flatAtoms[sIdx]! with
                | some (a, d, b) => chunks := chunks.push (flatAtoms[sIdx]!, a, d, b)
                | none => validSlots := false
            if validSlots then
              if chunks.size == 1 then
                let (cand, bufAddr, _dq, bsExpr) := chunks[0]!
                if let some (offNatE, offLit?, isZeroOff, hRel) ←
                    Carbon.SpatialPlanner.resolvePlanOffset? bufAddr eaNorm plan then
                  let hSlice? ←
                    if isZeroOff then
                      Carbon.SpatialPlanner.proveSpatialBvProp?
                        (Carbon.SpatialPlanner.mkBv64EqExpr eaNorm
                          (Carbon.SpatialPlanner.mkBv64AddExpr bufAddr
                            (Carbon.SpatialPlanner.mkBv64OfNatExpr (mkNatLit 0))))
                    else
                      Pure.pure (some (← mkEqSymm hRel))
                  if let some hSlice := hSlice? then
                    let bndProp := Carbon.SpatialPlanner.mkNatLeExpr
                      (Carbon.SpatialPlanner.mkNatAddExpr offNatE (mkNatLit widthNat))
                      (Carbon.SpatialPlanner.mkByteListLenExpr bsExpr)
                    if let some hBnd ← Carbon.SpatialPlanner.proveSpatialBvProp? bndProp then
                      let consumed := ctxIdxs ++ #[regsIdx, plan.srcSlots[0]!]
                      let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                        #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                      let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
                        bsExpr offNatE (mkNatLit widthNat)
                      let (sliceClean, hSliceEq?) ←
                        match offLit? with
                        | some offLit =>
                          let (sc, hs) ← simplifyReadSlice bsExpr offLit widthNat
                          Pure.pure (sc, some hs)
                        | none => Pure.pure (rawSlice, none)
                      let (_pcN, _rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
                        rawSlice sliceClean hSliceEq? curOff
                      let args := baseStepArgs ++
                        #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
                      let mut contGoal ← applyStepLemma arrGoal thmReadSlice args
                      if isPtsToUAtom cand then
                        contGoal ← refoldAtomAfterRegs contGoal cand
                      return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := false))
              else
                if let some (mergedBs, coalSteps) ← prepareReachesPtsToCoalesce? chunks then
                  let (_, addr0, _, _) := chunks[0]!
                  if let some (offNatE, offLit?, isZeroOff, hRel) ←
                      Carbon.SpatialPlanner.resolvePlanOffset? addr0 eaNorm plan then
                    let hSlice? ←
                      if isZeroOff then
                        Carbon.SpatialPlanner.proveSpatialBvProp?
                          (Carbon.SpatialPlanner.mkBv64EqExpr eaNorm
                            (Carbon.SpatialPlanner.mkBv64AddExpr addr0
                              (Carbon.SpatialPlanner.mkBv64OfNatExpr (mkNatLit 0))))
                      else
                        Pure.pure (some (← mkEqSymm hRel))
                    if let some hSlice := hSlice? then
                      let bndProp := Carbon.SpatialPlanner.mkNatLeExpr
                        (Carbon.SpatialPlanner.mkNatAddExpr offNatE (mkNatLit widthNat))
                        (Carbon.SpatialPlanner.mkByteListLenExpr mergedBs)
                      if let some hBnd ← Carbon.SpatialPlanner.proveSpatialBvProp? bndProp then
                        let consumed := ctxIdxs ++ #[regsIdx] ++ plan.srcSlots
                        let frontAtoms := #[ctx, mkApp (mkConst ``regsOwn) rbExpr] ++ chunks.map (·.1)
                        let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                          frontAtoms flatAtoms consumed
                        let joinedGoal ← applyReachesPtsToCoalesce arrGoal onExit targetPc ctx frameExpr rbExpr post
                          chunks coalSteps
                        let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
                          mergedBs offNatE (mkNatLit widthNat)
                        let (sliceClean, hSliceEq?) ←
                          match offLit? with
                          | some offLit =>
                            let (sc, hs) ← simplifyReadSlice mergedBs offLit widthNat
                            Pure.pure (sc, some hs)
                          | none => Pure.pure (rawSlice, none)
                        let (_pcN, _rbN, hFin) ← evalMemReadFinishMeta baseExpr targetPc instExpr rbExpr
                          rawSlice sliceClean hSliceEq? curOff
                        let args := baseStepArgs ++
                          #[(`hsp, hSp), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
                        let contGoal ← applyStepLemma joinedGoal thmReadSlice args
                        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := false))
    throwError "sym_step: no readable `ptsTo` / `RODataAtomLoaded` found covering address `{eaNorm}` ({widthNat} bytes)"

  -- Case B: Memory Store (`evalMemWrite?`)
  if let some (eaNorm, newBsNorm, newBsLen, nextPcNorm, rbNorm, hWrite) ←
      evalMemWriteMeta? baseExpr targetPc instExpr rbExpr curOff then
    let hSp ← proveCheckMemSPAligned instExpr rbExpr
    let (_, hNewLen) ← (do
      match (← proveByteListLength? newBsNorm) with
      | some p => Pure.pure p
      | none => throwError "sym_step: internal missing byte length proof for {newBsNorm}")
    for i in [0 : flatAtoms.size] do
      if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
        let cand := flatAtoms[i]!
        -- Subcase B1: Exclusive `ptsTo` / `ptsToU*` / `BssDataAtomInit`
        if let some (bufAddr, dqExpr, oldBsExpr) := asPtsToOrBss? cand then
          if (← SepTacImpl.isFullDfrac dqExpr) then
            if let some (offSlice, hExact?, hSlice) ← matchAddrOffset? eaNorm bufAddr then
              let oldLenInfo? ← proveByteListLength? oldBsExpr
              let canWrite ←
                match oldLenInfo? with
                | some (oldLen, _) => Pure.pure (decide (offSlice + newBsLen ≤ oldLen))
                | none =>
                  let p ← mkAppM ``LE.le #[mkNatLit (offSlice + newBsLen),
                    mkApp2 (mkConst ``List.length [Level.zero]) bv8Type oldBsExpr]
                  Pure.pure (← proveNatSideProp? p).isSome
              if canWrite then
                let consumed := ctxIdxs ++ #[regsIdx, i]
                let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                  #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                if let some (oldLen, hOldLen) := oldLenInfo? then
                  let sameAddr ←
                    if eaNorm == bufAddr then Pure.pure true
                    else if hExact?.isSome then isDefEqAddrRoot eaNorm bufAddr
                    else Pure.pure false
                  if offSlice == 0 && sameAddr && oldLen == newBsLen then
                    let hLenEq ← mkEqTrans hOldLen (← mkEqSymm hNewLen)
                    let thm := thmWritePtsTo
                    let args := baseStepArgs ++
                      #[(`hsp, hSp), (`heval, hWrite), (`hlen, hLenEq)]
                    let mut contGoal ← applyStepLemma arrGoal thm args
                    if let some uAtom := mkPtsToUFromBytes? cand bufAddr (mkConst ``Dfrac.full) newBsNorm then
                      contGoal ← refoldAtomAfterRegs contGoal uAtom
                    return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := false))
                -- Subslice `ptsTo` store
                let hBnd ← proveSliceBound oldBsExpr (offSlice + newBsLen)
                let thm := thmWriteSlice
                let args := baseStepArgs ++
                  #[(`hsp, hSp), (`heval, hWrite), (`haddr, hSlice), (`hbnd, hBnd)]
                let contGoal ← applyStepLemma arrGoal thm args
                let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
                  oldBsExpr (mkNatLit offSlice) newBsNorm
                let (cleanWs, hWsEq) ← simplifyWriteSlice oldBsExpr offSlice newBsNorm newBsLen
                if cleanWs != rawWs then
                  let fullDq := mkConst ``Dfrac.full
                  let cleanPre := mkApp2 (mkConst ``sepConj) ctx
                    (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm)
                      (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) bufAddr fullDq cleanWs) frameExpr))
                  let mClean ← mkFreshExprSyntheticOpaqueMVar
                    (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
                  contGoal.assign (mkAppN (mkConst ``Reaches.congr_ptsTo_after_regs)
                    #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, bufAddr, fullDq, rawWs, cleanWs, post, hWsEq, mClean])
                  let mut outGoal := mClean.mvarId!
                  if offSlice == 0 && cleanWs == newBsNorm then
                    if let some uAtom := mkPtsToUFromBytes? cand bufAddr fullDq newBsNorm then
                      outGoal ← refoldAtomAfterRegs outGoal uAtom
                  return outGoal
                return contGoal
        -- Subcase B2: `ptsToUninit bufAddr totalLenExpr`
        let candC := cand.cleanupAnnotations
        if candC.isAppOfArity ``ptsToUninit 2 then
          let bufAddr := candC.getArg! 0
          let totalLenExpr := candC.getArg! 1
          if let some (offSlice, hExact?, hSlice) ← matchAddrOffset? eaNorm bufAddr then
            if let some totalLen ← evalClosedNat? totalLenExpr then
              if offSlice + newBsLen ≤ totalLen then
                let consumed := ctxIdxs ++ #[regsIdx, i]
                let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                  #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                -- B2a: Exact full-buffer store (`offSlice = 0`, `newBsLen = totalLen`)
                if offSlice == 0 && newBsLen == totalLen then
                  let some hExact := hExact?
                    | throwError "sym_step: internal missing exact address proof"
                  let thm := thmWriteUninitExact
                  let args := baseStepArgs ++
                    #[(`hsp, hSp), (`heval, hWrite), (`haddr, hExact), (`hlen, hNewLen)]
                  return (← applyStepLemma arrGoal thm args)
                -- B2b: Prefix store (`offSlice = 0`, `newBsLen < totalLen`)
                if offSlice == 0 then
                  let some hExact := hExact?
                    | throwError "sym_step: internal missing exact address proof"
                  let hBnd ← closeStepSideProp `hbnd
                    (← mkAppM ``LE.le #[mkApp2 (mkConst ``List.length [Level.zero]) bv8Type newBsNorm, totalLenExpr])
                  let thm := thmWriteUninitPrefix
                  let args := baseStepArgs ++
                    #[(`hsp, hSp), (`heval, hWrite), (`haddr, hExact), (`hbnd, hBnd)]
                  let contRaw ← applyStepLemma arrGoal thm args
                  let remLen := totalLen - newBsLen
                  let hRem ← mkDecideProof (← mkEq
                    (← mkAppM ``HSub.hSub #[totalLenExpr, mkNatLit newBsLen])
                    (mkNatLit remLen))
                  let remUninit := mkApp2 (mkConst ``ptsToUninit)
                    (← mkAppM ``HAdd.hAdd #[bufAddr, mkBv64OfNat newBsLen]) (mkNatLit remLen)
                  let cleanPre := mkApp2 (mkConst ``sepConj) ctx
                    (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm)
                      (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) bufAddr (mkConst ``Dfrac.full) newBsNorm)
                        (mkApp2 (mkConst ``sepConj) remUninit frameExpr)))
                  let mClean ← mkFreshExprSyntheticOpaqueMVar
                    (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
                  contRaw.assign (mkAppN (mkConst ``Reaches.norm_uninit_prefix_cont)
                    #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, bufAddr, newBsNorm,
                      totalLenExpr, mkNatLit newBsLen, mkNatLit remLen, post, hNewLen, hRem, mClean])
                  return mClean.mvarId!
                -- B2c: Suffix store (`offSlice + newBsLen = totalLen`)
                if offSlice + newBsLen == totalLen then
                  let addLhs ← mkAppM ``HAdd.hAdd
                    #[mkNatLit offSlice, mkApp2 (mkConst ``List.length [Level.zero]) bv8Type newBsNorm]
                  let hBnd ← closeStepSideProp `hbnd (← mkEq addLhs totalLenExpr)
                  let thm := thmWriteUninitSuffix
                  let args := baseStepArgs ++
                    #[(`hsp, hSp), (`heval, hWrite), (`haddr, hSlice), (`hbnd, hBnd)]
                  return (← applyStepLemma arrGoal thm args)
                -- B2d: Interior slice store (`0 < offSlice`, `offSlice + newBsLen < totalLen`)
                let endOff := offSlice + newBsLen
                let remLen := totalLen - endOff
                let addLhs ← mkAppM ``HAdd.hAdd
                  #[mkNatLit offSlice, mkApp2 (mkConst ``List.length [Level.zero]) bv8Type newBsNorm]
                let hBnd ← closeStepSideProp `hbnd (← mkAppM ``LE.le #[addLhs, totalLenExpr])
                let thm := thmWriteUninitSlice
                let args := baseStepArgs ++
                  #[(`hsp, hSp), (`heval, hWrite), (`haddr, hSlice), (`hbnd, hBnd)]
                let contRaw ← applyStepLemma arrGoal thm args
                let hEnd ← closeStepSideProp `hend (← mkEq addLhs (mkNatLit endOff))
                let hRem ← mkDecideProof (← mkEq
                  (← mkAppM ``HSub.hSub #[totalLenExpr, mkNatLit endOff]) (mkNatLit remLen))
                let uLeft := mkApp2 (mkConst ``ptsToUninit) bufAddr (mkNatLit offSlice)
                let pMid := mkApp3 (mkConst ``ptsTo) eaNorm (mkConst ``Dfrac.full) newBsNorm
                let uRight := mkApp2 (mkConst ``ptsToUninit)
                  (← mkAppM ``HAdd.hAdd #[bufAddr, mkBv64OfNat endOff]) (mkNatLit remLen)
                let cleanPre := mkRightSepChain #[ctx, mkApp (mkConst ``regsOwn) rbNorm, uLeft, pMid, uRight] frameExpr
                let mClean ← mkFreshExprSyntheticOpaqueMVar
                  (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
                contRaw.assign (mkAppN (mkConst ``Reaches.norm_uninit_slice_cont)
                  #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, bufAddr, eaNorm, newBsNorm,
                    totalLenExpr, mkNatLit offSlice, mkNatLit endOff, mkNatLit remLen, post,
                    hEnd, hRem, mClean])
                return mClean.mvarId!
            else
              -- Symbolic `totalLenExpr`: check if `offSlice = 0` and `newBs.length = totalLenExpr`
              if offSlice == 0 then
                if let some hExact := hExact? then
                  let lenEqProp ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8Type newBsNorm) totalLenExpr
                  if let some hLenEq ← proveNatSideProp? lenEqProp then
                    let consumed := ctxIdxs ++ #[regsIdx, i]
                    let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                      #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                    let thm := thmWriteUninitExact
                    let args := baseStepArgs ++
                      #[(`hsp, hSp), (`heval, hWrite), (`haddr, hExact), (`hlen, hLenEq)]
                    return (← applyStepLemma arrGoal thm args)
    -- Fallback: pair of adjacent writable `ptsTo .full` / `ptsToU* .full` atoms
    if let some pair ← findAdjacentPtsToPair? flatAtoms ctxIdxs regsIdx eaNorm newBsLen true then
      let consumed := ctxIdxs ++ #[regsIdx, pair.idx1, pair.idx2]
      let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
        #[ctx, mkApp (mkConst ``regsOwn) rbExpr, pair.cand1, pair.cand2] flatAtoms consumed
      let (joinedGoal, joinedBs) ←
        joinPtsToPairGoal arrGoal onExit targetPc ctx frameExpr rbExpr post pair
      let fullDq := mkConst ``Dfrac.full
      let (finalGoal, finalBs) ← (do
        if pair.offSlice == 0 && eaNorm == pair.addr1 && pair.len1 + pair.len2 == newBsLen then
          if let some (_, hJoinedLen) ← proveByteListLength? joinedBs then
            let hLenEq ← mkEqTrans hJoinedLen (← mkEqSymm hNewLen)
            let thm := thmWritePtsTo
            let args := baseStepArgs ++
              #[(`hsp, hSp), (`heval, hWrite), (`hlen, hLenEq)]
            let cg ← applyStepLemma joinedGoal thm args
            return (cg, newBsNorm)
        let hBnd ← proveSliceBound joinedBs (pair.offSlice + newBsLen)
        let thm := thmWriteSlice
        let args := baseStepArgs ++
          #[(`hsp, hSp), (`heval, hWrite), (`haddr, pair.hSlice), (`hbnd, hBnd)]
        let cg ← applyStepLemma joinedGoal thm args
        let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
          joinedBs (mkNatLit pair.offSlice) newBsNorm
        let (cleanWs, hWsEq) ← simplifyWriteSlice joinedBs pair.offSlice newBsNorm newBsLen
        if cleanWs != rawWs then
          let cleanPre := mkApp2 (mkConst ``sepConj) ctx
            (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm)
              (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) pair.addr1 fullDq cleanWs) frameExpr))
          let mClean ← mkFreshExprSyntheticOpaqueMVar
            (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
          cg.assign (mkAppN (mkConst ``Reaches.congr_ptsTo_after_regs)
            #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, pair.addr1, fullDq, rawWs, cleanWs, post, hWsEq, mClean])
          return (mClean.mvarId!, cleanWs)
        return (cg, rawWs))
      let fc := finalBs.cleanupAnnotations
      if fc.isAppOfArity ``HAppend.hAppend 6 || fc.isAppOfArity ``List.append 3 then
        let fArgs := fc.getAppArgs
        let newBs1 := fArgs[fArgs.size - 2]!
        let newBs2 := fArgs[fArgs.size - 1]!
        if let some (nLen1, hNL1) ← proveByteListLength? newBs1 then
          if let some (nLen2, hNL2) ← proveByteListLength? newBs2 then
            if nLen1 == pair.len1 && nLen2 == pair.len2 then
              let atom1 := (mkPtsToUFromBytes? pair.cand1 pair.addr1 fullDq newBs1).getD
                (mkApp3 (mkConst ``ptsTo) pair.addr1 fullDq newBs1)
              let atom2 := (mkPtsToUFromBytes? pair.cand2 pair.addr2 fullDq newBs2).getD
                (mkApp3 (mkConst ``ptsTo) pair.addr2 fullDq newBs2)
              let splitGoal ← splitPtsToPairGoal finalGoal onExit nextPcNorm ctx frameExpr rbNorm post
                pair.addr1 pair.addr2 fullDq atom1 atom2 newBs1 newBs2
                pair.len1 pair.len2 hNL1 hNL2 pair.hAdj
              return (← finishStepCont splitGoal baseExpr curOff (normPcAndRegs := false))
      return (← finishStepCont finalGoal baseExpr curOff (normPcAndRegs := false))
    -- Fallback 3: symbolic-offset `writeSlice` store (enabled for closed `let`-expanded offsets,
    -- and for genuinely symbolic offsets when `carbon.stepper.symWriteSlice` is true; structured
    -- Tiers a-c only)
    let allowSymWrite := carbon.stepper.symWriteSlice.get (← getOptions)
    let mut foundSymWriteBlocked := false
    for useDiffFallback in #[false] do
      if useDiffFallback && !allowSymWrite then
        continue
      for i in [0 : flatAtoms.size] do
        if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
          let cand := flatAtoms[i]!
          if let some (bufAddr, dqExpr, oldBsExpr) := asPtsToOrBss? cand then
            if (← SepTacImpl.isFullDfrac dqExpr) then
              let matched? ←
                if useDiffFallback then matchSymAddrFallbackDiff? eaNorm bufAddr
                else matchSymAddrOffset? eaNorm bufAddr
              if let some (offNatE, hSlice) := matched? then
                if let some hBnd ← proveSymSliceBound? oldBsExpr offNatE newBsLen (some (newBsNorm, hNewLen)) then
                  let offLit? ← evalClosedNat? offNatE
                  if allowSymWrite || offLit?.isSome then
                    let consumed := ctxIdxs ++ #[regsIdx, i]
                    let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                      #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                    let args := baseStepArgs ++
                      #[(`hsp, hSp), (`heval, hWrite), (`haddr, hSlice), (`hbnd, hBnd)]
                    let contGoal ← applyStepLemma arrGoal thmWriteSlice args
                    if let some offLit := offLit? then
                      let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
                        oldBsExpr offNatE newBsNorm
                      let (cleanWs, hWsEq) ← simplifyWriteSlice oldBsExpr offLit newBsNorm newBsLen
                      if cleanWs != rawWs then
                        let fullDq := mkConst ``Dfrac.full
                        let cleanPre := mkApp2 (mkConst ``sepConj) ctx
                          (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm)
                            (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) bufAddr fullDq cleanWs) frameExpr))
                        let mClean ← mkFreshExprSyntheticOpaqueMVar
                          (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
                        contGoal.assign (mkAppN (mkConst ``Reaches.congr_ptsTo_after_regs)
                          #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, bufAddr, fullDq, rawWs, cleanWs, post, hWsEq, mClean])
                        let mut outGoal := mClean.mvarId!
                        if offLit == 0 && cleanWs == newBsNorm then
                          if let some uAtom := mkPtsToUFromBytes? cand bufAddr fullDq newBsNorm then
                            outGoal ← refoldAtomAfterRegs outGoal uAtom
                        return outGoal
                    return contGoal
                  else
                    foundSymWriteBlocked := true
    -- Fallback 4: Rust spatial-carving & multi-chunk coalescing planner (`bv-smt --plan-spatial`)
    if Carbon.SpatialPlanner.proofLib.sep.useSpatialPlanner.get (← getOptions) && !eaNorm.hasExprMVar then
      let mut lhsChunks : Array Carbon.SpatialPlanner.SpatialChunk := #[]
      for i in [0 : flatAtoms.size] do
        if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
          if let some (bufAddr, dqExpr, oldBsExpr) := asPtsToOrBss? flatAtoms[i]! then
            if !bufAddr.hasExprMVar && (← SepTacImpl.isFullDfrac dqExpr) then
              lhsChunks := lhsChunks.push {
                slot := i
                base := bufAddr
                len := Carbon.SpatialPlanner.mkByteListLenExpr oldBsExpr
                kind := .ptsTo
                fracTag := "full"
              }
      if !lhsChunks.isEmpty then
        let tgtChunk : Carbon.SpatialPlanner.SpatialChunk := {
          slot := 0
          base := eaNorm
          len := mkNatLit newBsLen
          kind := .ptsTo
          fracTag := "full"
        }
        let plans ← Carbon.SpatialPlanner.planSpatialChunks lhsChunks #[tgtChunk]
        for plan in plans do
          if !plan.srcSlots.isEmpty then
            let mut chunks : Array (Expr × Expr × Expr × Expr) := #[]
            let mut validSlots := true
            let mut seenS : Array Nat := #[]
            for sIdx in plan.srcSlots do
              if sIdx ≥ flatAtoms.size || seenS.contains sIdx then
                validSlots := false
              else
                seenS := seenS.push sIdx
                match asPtsToOrBss? flatAtoms[sIdx]! with
                | some (a, d, b) =>
                  if (← SepTacImpl.isFullDfrac d) then
                    chunks := chunks.push (flatAtoms[sIdx]!, a, mkConst ``Dfrac.full, b)
                  else validSlots := false
                | none => validSlots := false
            if validSlots then
              if chunks.size == 1 then
                let (cand, bufAddr, _, oldBsExpr) := chunks[0]!
                if let some (offNatE, offLit?, isZeroOff, hRel) ←
                    Carbon.SpatialPlanner.resolvePlanOffset? bufAddr eaNorm plan then
                  let hSlice? ←
                    if isZeroOff then
                      Carbon.SpatialPlanner.proveSpatialBvProp?
                        (Carbon.SpatialPlanner.mkBv64EqExpr eaNorm
                          (Carbon.SpatialPlanner.mkBv64AddExpr bufAddr
                            (Carbon.SpatialPlanner.mkBv64OfNatExpr (mkNatLit 0))))
                    else
                      Pure.pure (some (← mkEqSymm hRel))
                  if let some hSlice := hSlice? then
                    let bndProp := Carbon.SpatialPlanner.mkNatLeExpr
                      (Carbon.SpatialPlanner.mkNatAddExpr offNatE
                        (Carbon.SpatialPlanner.mkByteListLenExpr newBsNorm))
                      (Carbon.SpatialPlanner.mkByteListLenExpr oldBsExpr)
                    if let some hBnd ← Carbon.SpatialPlanner.proveSpatialBvProp? bndProp then
                      if allowSymWrite || offLit?.isSome then
                        let consumed := ctxIdxs ++ #[regsIdx, plan.srcSlots[0]!]
                        let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                          #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                        let args := baseStepArgs ++
                          #[(`hsp, hSp), (`heval, hWrite), (`haddr, hSlice), (`hbnd, hBnd)]
                        let contGoal ← applyStepLemma arrGoal thmWriteSlice args
                        if let some offLit := offLit? then
                          let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
                            oldBsExpr offNatE newBsNorm
                          let (cleanWs, hWsEq) ← simplifyWriteSlice oldBsExpr offLit newBsNorm newBsLen
                          if cleanWs != rawWs then
                            let fullDq := mkConst ``Dfrac.full
                            let cleanPre := mkApp2 (mkConst ``sepConj) ctx
                              (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm)
                                (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) bufAddr fullDq cleanWs) frameExpr))
                            let mClean ← mkFreshExprSyntheticOpaqueMVar
                              (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
                            contGoal.assign (mkAppN (mkConst ``Reaches.congr_ptsTo_after_regs)
                              #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, bufAddr, fullDq, rawWs, cleanWs, post, hWsEq, mClean])
                            let mut outGoal := mClean.mvarId!
                            if offLit == 0 && cleanWs == newBsNorm then
                              if let some uAtom := mkPtsToUFromBytes? cand bufAddr fullDq newBsNorm then
                                outGoal ← refoldAtomAfterRegs outGoal uAtom
                            return outGoal
                        return contGoal
                      else
                        foundSymWriteBlocked := true
              else
                if let some (mergedBs, coalSteps) ← prepareReachesPtsToCoalesce? chunks then
                  let (_, addr0, _, _) := chunks[0]!
                  if let some (offNatE, offLit?, isZeroOff, hRel) ←
                      Carbon.SpatialPlanner.resolvePlanOffset? addr0 eaNorm plan then
                    let hSlice? ←
                      if isZeroOff then
                        Carbon.SpatialPlanner.proveSpatialBvProp?
                          (Carbon.SpatialPlanner.mkBv64EqExpr eaNorm
                            (Carbon.SpatialPlanner.mkBv64AddExpr addr0
                              (Carbon.SpatialPlanner.mkBv64OfNatExpr (mkNatLit 0))))
                      else
                        Pure.pure (some (← mkEqSymm hRel))
                    if let some hSlice := hSlice? then
                      let bndProp := Carbon.SpatialPlanner.mkNatLeExpr
                        (Carbon.SpatialPlanner.mkNatAddExpr offNatE
                          (Carbon.SpatialPlanner.mkByteListLenExpr newBsNorm))
                        (Carbon.SpatialPlanner.mkByteListLenExpr mergedBs)
                      if let some hBnd ← Carbon.SpatialPlanner.proveSpatialBvProp? bndProp then
                        if allowSymWrite || offLit?.isSome then
                          let consumed := ctxIdxs ++ #[regsIdx] ++ plan.srcSlots
                          let frontAtoms := #[ctx, mkApp (mkConst ``regsOwn) rbExpr] ++ chunks.map (·.1)
                          let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                            frontAtoms flatAtoms consumed
                          let joinedGoal ← applyReachesPtsToCoalesce arrGoal onExit targetPc ctx frameExpr rbExpr post
                            chunks coalSteps
                          let args := baseStepArgs ++
                            #[(`hsp, hSp), (`heval, hWrite), (`haddr, hSlice), (`hbnd, hBnd)]
                          let contGoal ← applyStepLemma joinedGoal thmWriteSlice args
                          if let some offLit := offLit? then
                            let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
                              mergedBs offNatE newBsNorm
                            let (cleanWs, hWsEq) ← simplifyWriteSlice mergedBs offLit newBsNorm newBsLen
                            if cleanWs != rawWs then
                              let fullDq := mkConst ``Dfrac.full
                              let cleanPre := mkApp2 (mkConst ``sepConj) ctx
                                (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm)
                                  (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) addr0 fullDq cleanWs) frameExpr))
                              let mClean ← mkFreshExprSyntheticOpaqueMVar
                                (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
                              contGoal.assign (mkAppN (mkConst ``Reaches.congr_ptsTo_after_regs)
                                #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, addr0, fullDq, rawWs, cleanWs, post, hWsEq, mClean])
                              return mClean.mvarId!
                          return contGoal
                        else
                          foundSymWriteBlocked := true
    if foundSymWriteBlocked then
      throwError "sym_step: no writable `ptsTo .full` or `ptsToUninit` found covering address `{eaNorm}` ({newBsLen} bytes) (symbolic-offset `ptsTo .full` matched; enable `set_option carbon.stepper.symWriteSlice true` to apply `writeSlice`)"
    throwError "sym_step: no writable `ptsTo .full` or `ptsToUninit` found covering address `{eaNorm}` ({newBsLen} bytes)"

  -- Case C: Atomic Read-Modify-Write (`CAS*`, `SWP*`, `LD<op>*`, non-relocated)
  if !isLo12 then
    if let some (eaNorm, widthNat, hAd) ← evalMemRmwAddrMeta? instExpr rbExpr then
      let hAl ← proveCheckAtomicAligned instExpr rbExpr
      for i in [0 : flatAtoms.size] do
        if !ctxIdxs.contains i && i != regsIdx && !isNonPtsToAtom flatAtoms[i]! then
          let cand := flatAtoms[i]!
          if let some (bufAddr, dqExpr, oldBsExpr) := asPtsToOrBss? cand then
            if (← SepTacImpl.isFullDfrac dqExpr) then
              if let some (offSlice, hExact?, hSlice) ← matchAddrOffset? eaNorm bufAddr then
                let oldLenInfo? ← proveByteListLength? oldBsExpr
                let canRmw ←
                  match oldLenInfo? with
                  | some (oldLen, _) => Pure.pure (decide (offSlice + widthNat ≤ oldLen))
                  | none =>
                    let p ← mkAppM ``LE.le #[mkNatLit (offSlice + widthNat),
                      mkApp2 (mkConst ``List.length [Level.zero]) bv8Type oldBsExpr]
                    Pure.pure (← proveNatSideProp? p).isSome
                if canRmw then
                  let consumed := ctxIdxs ++ #[regsIdx, i]
                  let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                    #[ctx, mkApp (mkConst ``regsOwn) rbExpr, cand] flatAtoms consumed
                  if let some (oldLen, hOldLen) := oldLenInfo? then
                    let sameAddr ←
                      if eaNorm == bufAddr then Pure.pure true
                      else if hExact?.isSome then isDefEqAddrRoot eaNorm bufAddr
                      else Pure.pure false
                    if offSlice == 0 && sameAddr && oldLen == widthNat then
                      let (newBsNorm, _pcN, _rbN, hFin) ←
                        evalMemRmwFinishMeta baseExpr targetPc instExpr rbExpr oldBsExpr oldBsExpr none curOff
                      let args := baseStepArgs ++
                        #[(`hal, hAl), (`had, hAd), (`hlen, hOldLen), (`hfin, hFin)]
                      let mut contGoal ← applyStepLemma arrGoal thmRmwExact args
                      if let some uAtom := mkPtsToUFromBytes? cand bufAddr (mkConst ``Dfrac.full) newBsNorm then
                        contGoal ← refoldAtomAfterRegs contGoal uAtom
                      return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := false))
                  -- Subslice `ptsTo` atomic RMW
                  let hBnd ← proveSliceBound oldBsExpr (offSlice + widthNat)
                  let rawSlice := mkApp3 (mkConst ``Carbon.Pure.readSlice)
                    oldBsExpr (mkNatLit offSlice) (mkNatLit widthNat)
                  let (sliceClean, hSliceEq) ← simplifyReadSlice oldBsExpr offSlice widthNat
                  let (newBsNorm, nextPcNorm, rbNorm, hFin) ← evalMemRmwFinishMeta baseExpr targetPc instExpr rbExpr
                    rawSlice sliceClean (some hSliceEq) curOff
                  let args := baseStepArgs ++
                    #[(`hal, hAl), (`had, hAd), (`haddr, hSlice), (`hbnd, hBnd), (`hfin, hFin)]
                  let contGoal ← applyStepLemma arrGoal thmRmwSlice args
                  let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
                    oldBsExpr (mkNatLit offSlice) newBsNorm
                  let (cleanWs, hWsEq) ← simplifyWriteSlice oldBsExpr offSlice newBsNorm widthNat
                  if cleanWs != rawWs then
                    let fullDq := mkConst ``Dfrac.full
                    let cleanPre := mkApp2 (mkConst ``sepConj) ctx
                      (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbNorm)
                        (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) bufAddr fullDq cleanWs) frameExpr))
                    let mClean ← mkFreshExprSyntheticOpaqueMVar
                      (mkApp4 (mkConst ``Reaches) onExit nextPcNorm cleanPre post)
                    contGoal.assign (mkAppN (mkConst ``Reaches.congr_ptsTo_after_regs)
                      #[onExit, nextPcNorm, ctx, frameExpr, rbNorm, bufAddr, fullDq, rawWs, cleanWs, post, hWsEq, mClean])
                    return mClean.mvarId!
                  return contGoal
      throwError "sym_step: no writable `ptsTo .full` found covering atomic RMW address `{eaNorm}` ({widthNat} bytes)"
  throwError "sym_step: unsupported memory/system instruction `{instExpr}` at offset {curOff}"

  throwError "sym_step: unsupported or faulting instruction `{instExpr}` at offset {curOff}"

/-! ### 2.9 Core Single-Step Engine (`symStepCore`), Multi-Step (`symStepsCore`), `symBranchCore`, & `symJumpCore` -/

/-- Detect whether `post` is an `AbiCallOk`-shaped subroutine return postcondition
    `fun pc' => ⌜pc' = ...⌝ ∗ ∃ₛ rb', ⌜CalleeSavedPreserved[For ...] ...⌝ ∗ ...`. -/
def isAbiReturnPost (post : Expr) : Bool :=
  (post.find? fun sub =>
    sub.isConstOf ``CalleeSavedPreserved || sub.isConstOf ``CalleeSavedPreservedFor).isSome

/-- Execute a single relocated `.jump26` unconditional jump, simplifying `pl.callTarget`. -/
def execAtomJump26 (mvarId : MVarId)
    (onExit pcOrig targetPc : Expr) (hPcEq? : Option Expr) (P post : Expr)
    (ctx hCode : Expr) (ctxIdxs : Array Nat)
    (flatAtoms : Array Expr) (regsIdx : Nat) (rbExpr : Expr)
    (hRel : Expr) (isRange : Bool := false) : MetaM MVarId := do
  let consumed := ctxIdxs ++ #[regsIdx]
  let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
    #[ctx, mkApp (mkConst ``regsOwn) rbExpr] flatAtoms consumed
  let contGoal ←
    if isRange then
      applyStepLemma arrGoal ``step_singleReloc_jump26 #[(`hctx, hCode)]
    else
      applyStepLemma arrGoal ``step_atom_jump26 #[(`hctx, hCode), (`hrel, hRel)]
  contGoal.withContext do
    let mut curGoal := contGoal
    let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    if goalTy.isAppOfArity ``Reaches 4 then
      let callTgt := goalTy.getArg! 1
      let pre := goalTy.getArg! 2
      let (tgtClean, hTgt) ← simpValExpr callTgt
      if tgtClean != callTgt then
        let mClean ← mkFreshExprSyntheticOpaqueMVar
          (mkApp4 (mkConst ``Reaches) onExit tgtClean pre post)
        curGoal.assign (mkAppN (mkConst ``Reaches.congr_pc)
          #[onExit, callTgt, tgtClean, pre, post, hTgt, mClean])
        curGoal := mClean.mvarId!
    finishStepCont curGoal (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true)

/-- Run `act` with `maxRecDepth` raised to at least `65536` so stepping `>200`-byte `CodeAtom`s
    never requires per-theorem `set_option maxRecDepth`. -/
def withStepperRecDepth {α : Type} (act : MetaM α) : MetaM α :=
  withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) act

/-- Normalize `regsOwn rb` in-place inside a `Reaches onExit pc P post` goal to a flat
    `MachineRegs.mk ... (SimdRegs.mk ...)` term. When `etaBareFVar = false`, plain local free
    variables `(rb0 : MachineRegs)` without a `let` body are left untouched. -/
def normGoalRegsInPlace (mvarId : MVarId) (etaBareFVar : Bool := false) : MetaM MVarId :=
  withStepperRecDepth do
    mvarId.withContext do
      let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
      unless goalTy.isAppOfArity ``Reaches 4 do
        if etaBareFVar then
          throwError "norm_regs: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
        return mvarId
      let onExit := goalTy.getArg! 0
      let pc := goalTy.getArg! 1
      let P := goalTy.getArg! 2
      let post := goalTy.getArg! 3
      let flat ← flattenSepConj P
      let mut found? : Option (Nat × Expr) := none
      for i in [0 : flat.atoms.size] do
        let c := flat.atoms[i]!.cleanupAnnotations
        if c.isAppOfArity ``regsOwn 1 then
          found? := some (i, c.getArg! 0)
          break
      let some (regsIdx, rbExpr) := found?
        | if etaBareFVar then
            throwError "norm_regs: no `regsOwn <rb>` found in spatial precondition"
          return mvarId
      let rbc := rbExpr.cleanupAnnotations
      if !etaBareFVar && rbc.isFVar then
        if (← rbc.fvarId!.getValue?).isNone then
          return mvarId
      if rbc.isMVar then
        return mvarId
      let (rbNorm, hRbEq) ← normMachineRegsCore rbExpr (simpFields := etaBareFVar)
      if rbNorm == rbExpr then
        return mvarId
      let newAtoms := flat.atoms.set! regsIdx (mkApp (mkConst ``regsOwn) rbNorm)
      let (newPre, _) := unflattenSepBig newAtoms
      -- Build congruence proof `P = newPre` by replacing atom `regsIdx`
      let mut updates : Array (Option (Expr × Expr)) := Array.replicate flat.atoms.size none
      let hRegsEq ← mkCongrArg (mkConst ``regsOwn) hRbEq
      updates := updates.set! regsIdx (some (mkApp (mkConst ``regsOwn) rbNorm, hRegsEq))
      -- Prove `P ⊢ newPre` via `proveSepPermEntails` after rewriting `regsOwn rbExpr → regsOwn rbNorm`
      let oldFlatPre := (unflattenSepBig flat.atoms).1
      let hOldEq ← mkEqTrans flat.eqProof (unflattenSepBig flat.atoms).2
      let fnPre ← withLocalDeclD `_r (mkConst ``SepProp) fun z => do
        let zAtoms := flat.atoms.set! regsIdx z
        mkLambdaFVars #[z] (unflattenSepBig zAtoms).1
      let hStepEq ← mkCongrArg fnPre hRegsEq
      let hFullEq ← mkEqTrans hOldEq hStepEq
      let hImp := mkApp3 (mkConst ``Entails.of_eq) P newPre hFullEq
      let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc newPre post)
      mvarId.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc P newPre post hImp mNext)
      let _ := updates
      let _ := oldFlatPre
      return mNext.mvarId!

/-- Step ONE logical instruction (or 2-word `adrpAdd` / `gotPair` relocation pair) at `pc`. -/
def symStepCore (mvarId : MVarId) (isAutoLoop : Bool := false) : MetaM MVarId :=
  withStepperRecDepth do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_step: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let onExit := goalTy.getArg! 0
    let pcOrig := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let some (plExpr, atomIdExpr, curOff, hPcEq?) ← parseAtomPc? pcOrig
      | throwError "sym_step: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
    if curOff % 4 != 0 then
      throwError "sym_step: unaligned byte offset {curOff} in `{pcOrig}`"
    let flat ← flattenSepConj P
    let (atomExpr, ctx0, hCode0, _, ctxIdxs0, range0?) ←
      resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 4 none
    let atomIdCanon := mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr
    let baseExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) plExpr atomIdCanon
    let targetPc ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat curOff]
    let bytesExpr := mkApp (mkConst ``ObjLink.CodeAtom.bytes) atomExpr

    -- 1. Check `lookupCodeWordFromTree?` first on non-relocated full-atom steps (`O(log K)` in
    --    both `MetaM` and the kernel, bypassing linear `relocSiteAt` and `word32OfBytesLE` scans!)
    let treeWord? ←
      if range0?.isNone && curOff % 4 == 0 then
        lookupCodeWordFromTree? ctx0 atomExpr plExpr hCode0 curOff
      else
        Pure.pure none
    let relocW ←
      if treeWord?.isSome then
        Pure.pure (mkApp (mkConst ``Option.none [Level.zero]) (mkConst ``ObjLink.RelocSite))
      else
        whnf (mkApp2 (mkConst ``ObjLink.relocSiteAt)
          (mkApp (mkConst ``ObjLink.CodeAtom.relocs) atomExpr) (mkNatLit curOff))
    if relocW.isAppOfArity ``Option.some 2 then
      let rExpr := relocW.getArg! 1
      let optRelTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``ObjLink.RelocSite)
      let hRel := mkApp2 (mkConst ``Eq.refl [Level.one]) optRelTy relocW
      let rKind ← whnf (mkApp (mkConst ``ObjLink.RelocSite.kind) rExpr)
      if rKind.isConstOf ``Arm64.Obj.RelocKind.adrpHi21 then
        let adrpAddExpr := match range0? with
          | none => mkApp2 (mkConst ``ObjLink.relaxableAdrpAddAt) atomExpr (mkNatLit curOff)
          | some rg => mkApp4 (mkConst ``ObjLink.relaxableAdrpAddAtRange)
              atomExpr rg.startExpr rg.endExpr (mkNatLit curOff)
        let adrpAddW ← whnf adrpAddExpr
        if adrpAddW.isAppOfArity ``Option.some 2 then
          let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
          let hPair := mkApp2 (mkConst ``Eq.refl [Level.one])
            (← inferType adrpAddW) adrpAddW
          let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
            #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
          let pairThm := if range0?.isSome then ``ObjLink.step_range_adrpAdd else ``ObjLink.step_atom_adrpAdd
          let contGoal ← applyStepLemma arrGoal pairThm #[(`hctx, hCode0), (`hpair, hPair)]
          return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let sThm := if range0?.isSome then ``ObjLink.step_range_single_adrp else ``ObjLink.step_atom_single_adrp
        let contGoal ← applyStepLemma arrGoal sThm #[(`hrel, hRel), (`hctx, hCode0)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.adrGotPage then
        let gotPairExpr := match range0? with
          | none => mkApp2 (mkConst ``ObjLink.relaxableGotPairAt) atomExpr (mkNatLit curOff)
          | some rg => mkApp4 (mkConst ``ObjLink.relaxableGotPairAtRange)
              atomExpr rg.startExpr rg.endExpr (mkNatLit curOff)
        let gotPairW ← whnf gotPairExpr
        if gotPairW.isAppOfArity ``Option.some 2 then
          let pairVal ← whnf (gotPairW.getArg! 1)
          let r1Expr := if pairVal.isAppOfArity ``Prod.mk 4 then pairVal.getArg! 3
            else mkProj ``Prod 1 pairVal
          let r1Target ← preReduceConcreteRegs (← whnf (mkApp (mkConst ``ObjLink.RelocSite.target) r1Expr))
          let gotReq := mkApp2 (mkConst ``ObjLink.GotSlotFrozen) plExpr r1Target
          let (atomG, ctxG, hCodeG, hGot?, ctxIdxsG, rangeG?) ←
            resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 8 (some gotReq)
          let some hGot := hGot?
            | throwError "sym_step: internal missing GotSlotFrozen proof"
          let gotPairExprG := match rangeG? with
            | none => mkApp2 (mkConst ``ObjLink.relaxableGotPairAt) atomG (mkNatLit curOff)
            | some rg => mkApp4 (mkConst ``ObjLink.relaxableGotPairAtRange)
                atomG rg.startExpr rg.endExpr (mkNatLit curOff)
          let gotPairWG ← whnf gotPairExprG
          let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxsG
          let hPair := mkApp2 (mkConst ``Eq.refl [Level.one])
            (← inferType gotPairWG) gotPairWG
          let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
            #[ctxG, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxsG ++ #[regsIdx])
          let gpThm := if rangeG?.isSome then ``ObjLink.step_range_gotPair else ``ObjLink.step_atom_gotPair
          let contGoal ← applyStepLemma arrGoal gpThm
            #[(`hpair, hPair), (`hctx, hCodeG), (`hgot, hGot)]
          return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let sThm := if range0?.isSome then ``ObjLink.step_range_single_adrpGot else ``ObjLink.step_atom_single_adrpGot
        let contGoal ← applyStepLemma arrGoal sThm #[(`hrel, hRel), (`hctx, hCode0)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.tlsieAdrGottprelPage21 then
        let tlsPairExpr := match range0? with
          | none => mkApp2 (mkConst ``ObjLink.relaxableTlsIePairAt) atomExpr (mkNatLit curOff)
          | some rg => mkApp4 (mkConst ``ObjLink.relaxableTlsIePairAtRange)
              atomExpr rg.startExpr rg.endExpr (mkNatLit curOff)
        let tlsPairW ← whnf tlsPairExpr
        if tlsPairW.isAppOfArity ``Option.some 2 then
          let pairVal ← whnf (tlsPairW.getArg! 1)
          let r1Expr := if pairVal.isAppOfArity ``Prod.mk 4 then pairVal.getArg! 3
            else mkProj ``Prod 1 pairVal
          let r1Target ← preReduceConcreteRegs (← whnf (mkApp (mkConst ``ObjLink.RelocSite.target) r1Expr))
          let gotReq := mkApp2 (mkConst ``ObjLink.GotSlotFrozen) plExpr r1Target
          let gotSlotExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.gotSlot) plExpr r1Target
          let zero64 := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit 0)
          let eqZeroProp ← mkEq gotSlotExpr zero64
          let sGot ← saveState
          let gotRes? ←
            (try some <$> resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 8 (some gotReq)
             catch _ => do restoreState sGot; Pure.pure none)
          let (atomT, ctxT, hCodeT, hGotOr, ctxIdxsT, rangeT?) ←
            match gotRes? with
            | some (atomG, ctxG, hCodeG, some hGot, ctxIdxsG, rangeG?) => do
              let gotEntailsProp ← inferType hGot
              let hOr := mkApp3 (mkConst ``Or.inr) eqZeroProp gotEntailsProp hGot
              Pure.pure (atomG, ctxG, hCodeG, hOr, ctxIdxsG, rangeG?)
            | _ => do
              let (atomG, ctxG, hCodeG, _, ctxIdxsG, rangeG?) ←
                resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 8 none
              let hGot0 ←
                if (← withReducibleAndInstances <| isDefEq gotSlotExpr zero64) then
                  mkEqRefl zero64
                else
                  closeStepSideProp `hgot0 eqZeroProp
              let gotEntailsFull := mkApp2 (mkConst ``Entails) ctxG gotReq
              let hOr := mkApp3 (mkConst ``Or.inl) eqZeroProp gotEntailsFull hGot0
              Pure.pure (atomG, ctxG, hCodeG, hOr, ctxIdxsG, rangeG?)
          let tlsPairExprG := match rangeT? with
            | none => mkApp2 (mkConst ``ObjLink.relaxableTlsIePairAt) atomT (mkNatLit curOff)
            | some rg => mkApp4 (mkConst ``ObjLink.relaxableTlsIePairAtRange)
                atomT rg.startExpr rg.endExpr (mkNatLit curOff)
          let tlsPairWG ← whnf tlsPairExprG
          let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxsT
          let hPair := mkApp2 (mkConst ``Eq.refl [Level.one])
            (← inferType tlsPairWG) tlsPairWG
          let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
            #[ctxT, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxsT ++ #[regsIdx])
          let tpThm := if rangeT?.isSome then ``ObjLink.step_range_tlsIePair else ``ObjLink.step_atom_tlsIePair
          let contGoal ← applyStepLemma arrGoal tpThm
            #[(`hctx, hCodeT), (`hpair, hPair), (`hgot, hGotOr)]
          return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
        let rTarget ← preReduceConcreteRegs (← whnf (mkApp (mkConst ``ObjLink.RelocSite.target) rExpr))
        let gotSlotExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.gotSlot) plExpr rTarget
        let zero64 := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit 0)
        let eqZeroProp ← mkEq gotSlotExpr zero64
        let hGot0 ←
          if (← withReducibleAndInstances <| isDefEq gotSlotExpr zero64) then
            mkEqRefl zero64
          else
            closeStepSideProp `hgot0 eqZeroProp
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let contGoal ← match range0? with
          | none =>
            applyStepLemma arrGoal ``step_atom_tlsieAdrGottprelPage21
              #[(`hrel, hRel), (`hctx, hCode0), (`hgot0, hGot0)]
          | some rg => do
            let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr rExpr hRel hCode0 rg curOff
            applyStepLemma arrGoal ``step_singleReloc_tlsieAdrGottprelPage21
              #[(`hctx, hSingle), (`hgot0, hGot0)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.tlsieLd64GottprelLo12Nc then
        let rTarget ← preReduceConcreteRegs (← whnf (mkApp (mkConst ``ObjLink.RelocSite.target) rExpr))
        let gotSlotExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.gotSlot) plExpr rTarget
        let zero64 := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit 0)
        let eqZeroProp ← mkEq gotSlotExpr zero64
        let hGot0 ←
          if (← withReducibleAndInstances <| isDefEq gotSlotExpr zero64) then
            mkEqRefl zero64
          else
            closeStepSideProp `hgot0 eqZeroProp
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let contGoal ← match range0? with
          | none =>
            applyStepLemma arrGoal ``step_atom_tlsieLd64GottprelLo12Nc
              #[(`hrel, hRel), (`hctx, hCode0), (`hgot0, hGot0)]
          | some rg => do
            let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr rExpr hRel hCode0 rg curOff
            applyStepLemma arrGoal ``step_singleReloc_tlsieLd64GottprelLo12Nc
              #[(`hctx, hSingle), (`hgot0, hGot0)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.addLo12 then
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let sThm := if range0?.isSome then ``ObjLink.step_range_single_addLo12 else ``ObjLink.step_atom_single_addLo12
        let contGoal ← applyStepLemma arrGoal sThm #[(`hrel, hRel), (`hctx, hCode0)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.tlsdescAddLo12 ||
         rKind.isConstOf ``Arm64.Obj.RelocKind.tlsdescCall then
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let contGoal ← match range0? with
          | none => applyStepLemma arrGoal ``step_atom_tlsdesc_nop #[(`hrel, hRel), (`hctx, hCode0)]
          | some rg => do
            let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr rExpr hRel hCode0 rg curOff
            applyStepLemma arrGoal ``step_singleReloc_tlsdesc_nop #[(`hctx, hSingle)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.tlsdescAdrPage21 then
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let contGoal ← match range0? with
          | none => applyStepLemma arrGoal ``step_atom_tlsdescAdrPage21 #[(`hrel, hRel), (`hctx, hCode0)]
          | some rg => do
            let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr rExpr hRel hCode0 rg curOff
            applyStepLemma arrGoal ``step_singleReloc_tlsdescAdrPage21 #[(`hctx, hSingle)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.tlsdescLd64Lo12 then
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
        let contGoal ← match range0? with
          | none => applyStepLemma arrGoal ``step_atom_tlsdescLd64Lo12 #[(`hrel, hRel), (`hctx, hCode0)]
          | some rg => do
            let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr rExpr hRel hCode0 rg curOff
            applyStepLemma arrGoal ``step_singleReloc_tlsdescLd64Lo12 #[(`hctx, hSingle)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
      if rKind.isConstOf ``Arm64.Obj.RelocKind.ld64GotLo12Nc then
        let rTarget ← preReduceConcreteRegs (← whnf (mkApp (mkConst ``ObjLink.RelocSite.target) rExpr))
        let gotReq := mkApp2 (mkConst ``ObjLink.GotSlotFrozen) plExpr rTarget
        let (atomG, ctxG, hCodeG, hGot?, ctxIdxsG, rangeG?) ←
          resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 4 (some gotReq)
        let some hGot := hGot?
          | throwError "sym_step: internal missing GotSlotFrozen proof"
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxsG
        let w0 := mkWordExprForCode atomG curOff rangeG?
        let rnBits := mkApp4 (mkConst ``BitVec.extractLsb') (mkNatLit 32) (mkNatLit 5) (mkNatLit 5) w0
        let rnReg := mkApp (mkConst ``Arm64.Reg.fromSPBits) rnBits
        let lhsBaseReg := mkApp2 (mkConst ``MachineRegs.readReg64) rbExpr rnReg
        let rhsBaseReg := mkApp (mkConst ``Arm64.Obj.pageOf)
          (mkApp2 (mkConst ``ObjLink.LinkPlacement.gotSlot) plExpr rTarget)
        let evalCtx ← buildEvalSimpCtx
        let (lhsRed, hLhsRed) ← runSimpWith (← preReduceConcreteRegs lhsBaseReg) evalCtx
        let (lhsVal, hLhsVal) ← simpValExpr lhsRed
        let hLhsTot ← mkEqTrans hLhsRed hLhsVal
        let (rhsVal, hRhsVal) ← simpValExpr rhsBaseReg
        let hBaseReg ←
          if lhsVal == rhsVal || (← withReducibleAndInstances <| isDefEq lhsVal rhsVal) then
            mkEqTrans hLhsTot (← mkEqSymm hRhsVal)
          else
            closeStepSideProp `hbase_reg (← mkEq lhsBaseReg rhsBaseReg)
        let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
          #[ctxG, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxsG ++ #[regsIdx])
        let glThm := if rangeG?.isSome then ``ObjLink.step_range_single_gotLdr else ``ObjLink.step_atom_single_gotLdr
        let contGoal ← applyStepLemma arrGoal glThm
          #[(`hrel, hRel), (`hctx, hCodeG), (`hgot, hGot), (`hbase_reg, hBaseReg)]
        return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))

      -- `:lo12:` relocated memory loads/stores (`.ldst8Lo12` .. `.ldst128Lo12`)
      let scaleOptW ← whnf (mkApp (mkConst ``lo12RelocScale?) rKind)
      if scaleOptW.isAppOfArity ``Option.some 2 then
        if let some scaleNat ← evalClosedNat? (scaleOptW.getArg! 1) then
          let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
          let optNatTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``Nat)
          let hScale := mkApp2 (mkConst ``Eq.refl [Level.one]) optNatTy
            (mkApp2 (mkConst ``Option.some [Level.zero]) (mkConst ``Nat) (mkNatLit scaleNat))
          let w0 := mkWordExprForCode atomExpr curOff range0?
          let (wLit, hwEq?) ← match (← evalClosedBitVecNat? 32 w0) with
            | some wBv =>
              let wl := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wBv.toNat)
              let hw ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) bv32Type wl) (← mkEq w0 wl)
              Pure.pure (wl, some hw)
            | none => Pure.pure (w0, none)
          let rTgt ← preReduceConcreteRegs (← whnf (mkApp (mkConst ``ObjLink.RelocSite.target) rExpr))
          let rAdd ← whnf (mkApp (mkConst ``ObjLink.RelocSite.addend) rExpr)
          let tgtAddr := mkApp3 (mkConst ``ObjLink.LinkPlacement.resolveTarget) plExpr rTgt rAdd
          let decLitCall := mkApp3 (mkConst ``decodeLo12MemWord?) (mkNatLit scaleNat) wLit tgtAddr
          let decW ← whnf decLitCall
          unless decW.isAppOfArity ``Option.some 2 do
            throwError "sym_step: `decodeLo12MemWord?` failed at offset {curOff} (scale {scaleNat})"
          let instClean ← preReduceConcreteRegs (decW.getArg! 1)
          let optInstTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``Arm64.Instr)
          let someInst := mkApp2 (mkConst ``Option.some [Level.zero]) (mkConst ``Arm64.Instr) instClean
          let hDecLit ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optInstTy someInst)
            (← mkEq decLitCall someInst)
          let hDec ← match hwEq? with
            | none => Pure.pure hDecLit
            | some hw =>
              let fnW ← withLocalDeclD `_w bv32Type fun z =>
                mkLambdaFVars #[z] (mkApp3 (mkConst ``decodeLo12MemWord?) (mkNatLit scaleNat) z tgtAddr)
              mkEqTrans (← mkCongrArg fnW hw) hDecLit
          match range0? with
          | none =>
            return (← stepMemInstrCore mvarId onExit pcOrig targetPc hPcEq? P post
              baseExpr atomExpr ctx0 hCode0 ctxIdxs0 flat.atoms regsIdx rbExpr curOff true
              instClean #[(`hrel, hRel), (`hctx, hCode0), (`hscale, hScale), (`hdec, hDec)] false isAutoLoop)
          | some rg =>
            let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr rExpr hRel hCode0 rg curOff
            return (← stepMemInstrCore mvarId onExit pcOrig targetPc hPcEq? P post
              baseExpr atomExpr ctx0 hSingle ctxIdxs0 flat.atoms regsIdx rbExpr curOff true
              instClean #[(`hctx, hSingle), (`hscale, hScale), (`hdec, hDec)] true isAutoLoop)

      if rKind.isConstOf ``Arm64.Obj.RelocKind.jump26 then
        if isAutoLoop && isAbiReturnPost post then
          throwError "sym_step: tail-call jump26 relocation at offset {curOff}; use sym_call or sym_jump"
        let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
        match range0? with
        | none =>
          return (← execAtomJump26 mvarId onExit pcOrig targetPc hPcEq? P post
            ctx0 hCode0 ctxIdxs0 flat.atoms regsIdx rbExpr hRel false)
        | some rg =>
          let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr rExpr hRel hCode0 rg curOff
          return (← execAtomJump26 mvarId onExit pcOrig targetPc hPcEq? P post
            ctx0 hSingle ctxIdxs0 flat.atoms regsIdx rbExpr hRel true)

      if rKind.isConstOf ``Arm64.Obj.RelocKind.call26 then
        throwError "sym_step: call26 relocation at offset {curOff}; use sym_call"

      throwError "sym_step: unsupported relocation `{rKind}` at offset {curOff}"

    -- 4. Non-relocated instruction (`relocSiteAt atom.relocs curOff = none`)
    let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
    let (wLit, hwEq?) ← match treeWord? with
      | some (wVal, wl, _) =>
        if (wVal &&& 0xffe0001f#32) == 0xd4000001#32 then
          throwError "sym_step: SVC syscall at offset {curOff}; apply `step_atom_svc_*_noReloc`"
        Pure.pure (wl, none)
      | none =>
        let w0 := mkWordExprForCode atomExpr curOff range0?
        match (← evalClosedBitVecNat? 32 w0) with
        | some wVal =>
          if wVal == 0#32 && range0?.isNone then
            if let some atomLen ← evalClosedNat? (mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bytesExpr) then
              if curOff + 4 > atomLen then
                throwError "sym_step: offset {curOff} is past end of atom `{atomIdExpr}` ({atomLen} bytes)"
          if (wVal &&& 0xffe0001f#32) == 0xd4000001#32 then
            throwError "sym_step: SVC syscall at offset {curOff}; apply `step_atom_svc_*_noReloc`"
          let wl := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wVal.toNat)
          let hw ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) bv32Type wl) (← mkEq w0 wl)
          Pure.pure (wl, some hw)
        | none => Pure.pure (w0, none)
    let getWordProof? : MetaM (Option Expr) := match treeWord?, range0? with
      | some (_, _, hTW), _ => Pure.pure (some hTW)
      | none, some rg => some <$> mkCodeWordAtFromRange ctx0 atomExpr plExpr hCode0 rg curOff
      | none, none => Pure.pure none
    let decLitCall := mkApp (mkConst ``Arm64.decode) wLit
    let decW ← whnf decLitCall
    unless decW.isAppOfArity ``Option.some 2 do
      throwError "sym_step: failed to decode instruction word at offset {curOff} in `{atomIdExpr}`"
    let instExpr ← preReduceConcreteRegs (decW.getArg! 1)
    let optInstTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``Arm64.Instr)
    let someInst := mkApp2 (mkConst ``Option.some [Level.zero]) (mkConst ``Arm64.Instr) instExpr
    let hDecLit ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optInstTy someInst)
      (← mkEq decLitCall someInst)
    let hDec ← match hwEq? with
      | none => Pure.pure hDecLit
      | some hw => mkEqTrans (← mkCongrArg (mkConst ``Arm64.decode) hw) hDecLit
    let instC := instExpr.cleanupAnnotations

    -- Check `MRS` / `MSR` `TPIDR_EL0` (`0x5e82#15`)
    if instC.isAppOfArity ``Arm64.Instr.sysReg 3 then
      let isRead := instC.getArg! 0
      let sysreg := instC.getArg! 1
      let rt := instC.getArg! 2
      if let some srBv ← evalClosedBitVecNat? 15 sysreg then
        if srBv == 0x5e82#15 then
          let isReadW ← whnf isRead
          if isReadW.isConstOf ``Bool.true then
            for i in [0 : flat.atoms.size] do
              if !ctxIdxs0.contains i && i != regsIdx then
                let cand := flat.atoms[i]!.cleanupAnnotations
                if cand.isAppOfArity ``tpidrOwn 2 then
                  let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                    #[ctx0, mkApp (mkConst ``regsOwn) rbExpr, cand] flat.atoms (ctxIdxs0 ++ #[regsIdx, i])
                  let contGoal ← match (← getWordProof?) with
                    | none =>
                      applyStepLemma arrGoal ``step_atom_mrs_tpidr_noReloc
                        #[(`hctx, hCode0), (`hdec, hDec)]
                    | some hWord =>
                      applyStepLemma arrGoal ``step_word_mrs_tpidr
                        #[(`hctx, hWord), (`hdec, hDec)]
                  return (← finishStepCont contGoal baseExpr curOff (normPcAndRegs := true))
            throwError "sym_step: `MRS TPIDR_EL0` at offset {curOff} requires `tpidrOwn dq tp` in spatial precondition"
          else
            for i in [0 : flat.atoms.size] do
              if !ctxIdxs0.contains i && i != regsIdx then
                let cand := flat.atoms[i]!.cleanupAnnotations
                if cand.isAppOfArity ``tpidrOwn 2 && (← SepTacImpl.isFullDfrac (cand.getArg! 0)) then
                  let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                    #[ctx0, mkApp (mkConst ``regsOwn) rbExpr, cand] flat.atoms (ctxIdxs0 ++ #[regsIdx, i])
                  let contRaw ← match (← getWordProof?) with
                    | none =>
                      applyStepLemma arrGoal ``step_atom_msr_tpidr_noReloc
                        #[(`hctx, hCode0), (`hdec, hDec)]
                    | some hWord =>
                      applyStepLemma arrGoal ``step_word_msr_tpidr
                        #[(`hctx, hWord), (`hdec, hDec)]
                  let contNorm ← finishStepCont contRaw baseExpr curOff (normPcAndRegs := true)
                  -- Also normalize `rb.readReg64 rt` inside `tpidrOwn .full (rb.readReg64 rt)`
                  let rawTp := mkApp2 (mkConst ``MachineRegs.readReg64) rbExpr rt
                  let evalCtx ← buildEvalSimpCtx
                  let (tpMid, hTp1) ← runSimpWith rawTp evalCtx
                  let (tpClean, hTp2) ← simpValExpr tpMid
                  if tpClean != rawTp then
                    let hTpEq ← mkEqTrans hTp1 hTp2
                    let nextPcCanon ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat (curOff + 4)]
                    let hTpProp ← withLocalDeclD `_tp bv64Type fun z => do
                      let preZ := mkApp2 (mkConst ``sepConj) ctx0
                        (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) rbExpr)
                          (mkApp2 (mkConst ``sepConj)
                            (mkApp2 (mkConst ``tpidrOwn) (mkConst ``Dfrac.full) z) frameExpr))
                      mkCongrArg (← mkLambdaFVars #[z] preZ) hTpEq
                    let lhsPre := (← inferType hTpProp).getArg! 1
                    let rhsPre := (← inferType hTpProp).getArg! 2
                    let mClean ← mkFreshExprSyntheticOpaqueMVar
                      (mkApp4 (mkConst ``Reaches) onExit nextPcCanon rhsPre post)
                    let hImp := mkApp3 (mkConst ``Entails.of_eq) lhsPre rhsPre hTpProp
                    contNorm.assign (mkApp7 (mkConst ``Reaches.mono_pre)
                      onExit nextPcCanon lhsPre rhsPre post hImp mClean)
                    return mClean.mvarId!
                  return contNorm
            throwError "sym_step: `MSR TPIDR_EL0` at offset {curOff} requires `tpidrOwn .full oldTp` in spatial precondition"

    if instC.isAppOfArity ``Arm64.Instr.stxr 5 then
      throwError "sym_step: exclusive store at offset {curOff}; use sym_stxr"

    if isAutoLoop && instC.isAppOfArity ``Arm64.Instr.blr 1 then
      throwError "sym_step: indirect call `blr` at offset {curOff}; use sym_call"

    if isAutoLoop && instC.isAppOfArity ``Arm64.Instr.bl 1 &&
        (← getOptions).getBool `carbon.stepper.stopOnIntraBl false then
      throwError "sym_step: direct intra-atom call `bl` at offset {curOff}; use sym_call or sym_step"

    if isAutoLoop &&
        (instC.isAppOfArity ``Arm64.Instr.condCompareImm 6 ||
         instC.isAppOfArity ``Arm64.Instr.condCompareReg 6) &&
        !(← getOptions).getBool `carbon.stepper.autoStepSymCcmp false then
      throwError "sym_step: conditional compare at offset {curOff}; use sym_step, sym_steps!, sym_block!, or set_option carbon.stepper.autoStepSymCcmp true"

    -- Pure / branch instruction (`evalPureInstr?`)
    match (← evalPureStepMeta baseExpr targetPc instExpr rbExpr curOff) with
    | .symbolicBranch condClean _ _ =>
      throwError "symbolic branch condition `{condClean}` at offset {curOff}; use sym_branch"
    | .ok nextPcNorm _rbNorm hEval =>
      if isAutoLoop && instC.isAppOfArity ``Arm64.Instr.br 1 && isAbiReturnPost post &&
          (nextPcNorm.find? (· == baseExpr)).isNone then
        throwError "sym_step: indirect tail jump `br` at offset {curOff}; use sym_call or sym_step"
      let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
        #[ctx0, mkApp (mkConst ``regsOwn) rbExpr] flat.atoms (ctxIdxs0 ++ #[regsIdx])
      let contGoal ← match (← getWordProof?) with
        | none =>
          applyStepLemma arrGoal ``ObjLink.step_atom_pure_noReloc
            #[(`hctx, hCode0), (`hdec, hDec), (`heval, hEval)]
        | some hWord =>
          applyStepLemma arrGoal ``ObjLink.step_word_pure
            #[(`hword, hWord), (`hdec, hDec), (`heval, hEval)]
      return contGoal
    | .notPure =>
      match (← getWordProof?) with
      | none =>
        return (← stepMemInstrCore mvarId onExit pcOrig targetPc hPcEq? P post
          baseExpr atomExpr ctx0 hCode0 ctxIdxs0 flat.atoms regsIdx rbExpr curOff false
          instExpr #[(`hctx, hCode0), (`hdec, hDec)] false isAutoLoop)
      | some hWord =>
        return (← stepMemInstrCore mvarId onExit pcOrig targetPc hPcEq? P post
          baseExpr atomExpr ctx0 hWord ctxIdxs0 flat.atoms regsIdx rbExpr curOff false
          instExpr #[(`hctx, hWord), (`hdec, hDec)] true isAutoLoop)

/-- Run up to `maxSteps` (`default := 100`) straight-line symbolic steps, stopping cleanly when a
    symbolic branch, `.call26`, `SVC`, `RET` destination, or unknown state is reached. -/
def symStepsCore (mvarId : MVarId) (maxSteps : Nat := 100) : MetaM MVarId :=
  withStepperRecDepth do
  let mut curGoal ← normGoalRegsInPlace mvarId (etaBareFVar := false)
  let mut stepsDone := 0
  while stepsDone < maxSteps do
    let saved ← saveState
    try
      curGoal ← symStepCore curGoal (isAutoLoop := maxSteps > 1)
      stepsDone := stepsDone + 1
    catch err =>
      restoreState saved
      if stepsDone == 0 then
        throw err
      break
  -- Cleanly right-associate the spatial precondition at the end of a block
  curGoal ← finishStepCont curGoal (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true)
  return curGoal

/-- Format a code-atom byte offset as a hex literal string `0x...`. -/
def fmtHexOff (n : Nat) : String :=
  "0x" ++ String.ofList (Nat.toDigits 16 n)

/-- Step a basic block (or linear/intra-atom range until `stopOff? = some stopOff`) up to
    `maxSteps` (`default := 200`), normalizing `regsOwn` upfront and right-associating the
    spatial precondition at the end. When `stopOff? = some stopOff` is given and execution
    stops before reaching `stopOff` on the initial atom, throws a diagnostic error naming the
    stopping offset and reason. -/
def symBlockCore (mvarId : MVarId) (stopOff? : Option Nat := none) (maxSteps : Nat := 200) :
    MetaM MVarId :=
  withStepperRecDepth <| withDeepSliceMode do
  let mut curGoal ← normGoalRegsInPlace mvarId (etaBareFVar := false)
  let initBaseExpr ← curGoal.withContext do
    let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_block: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let pcOrig := goalTy.getArg! 1
    let some (initPl, initAtomId, _, _) ← parseAtomPc? pcOrig
      | throwError "sym_block: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
    Pure.pure (mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) initPl initAtomId)
  let mut stepsDone := 0
  let mut lastErr? : Option Exception := none
  while stepsDone < maxSteps do
    if let some stopOff := stopOff? then
      let stopHere ← curGoal.withContext do
        let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
        if gTy.isAppOfArity ``Reaches 4 then
          if let some (curPl, curAtomId, curOff, _) ← parseAtomPc? (gTy.getArg! 1) then
            let curBase := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) curPl curAtomId
            let sameAtom ← isDefEqAddrRoot curBase initBaseExpr
            Pure.pure (sameAtom && curOff == stopOff)
          else
            Pure.pure false
        else
          Pure.pure true
      if stopHere then
        break
    let saved ← saveState
    try
      curGoal ← symStepCore curGoal (isAutoLoop := maxSteps > 1)
      stepsDone := stepsDone + 1
    catch err =>
      restoreState saved
      lastErr? := some err
      if stopOff?.isNone && stepsDone == 0 then
        throw err
      break
  curGoal ← finishStepCont curGoal (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true)
  if let some stopOff := stopOff? then
    curGoal.withContext do
      let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      if gTy.isAppOfArity ``Reaches 4 then
        let endPc := gTy.getArg! 1
        let reached ←
          if let some (curPl, curAtomId, curOff, _) ← parseAtomPc? endPc then
            let curBase := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) curPl curAtomId
            let sameAtom ← isDefEqAddrRoot curBase initBaseExpr
            Pure.pure (sameAtom && curOff == stopOff)
          else
            Pure.pure false
        unless reached do
          let atMsg ←
            if let some (_, _, curOff, _) ← parseAtomPc? endPc then
              Pure.pure m!"offset {fmtHexOff curOff}"
            else
              Pure.pure m!"PC `{endPc}`"
          match lastErr? with
          | some err =>
            throwError "sym_block: stopped early at {atMsg} before reaching {fmtHexOff stopOff}: {err.toMessageData}"
          | none =>
            throwError "sym_block: reached step limit ({maxSteps}) at {atMsg} before reaching {fmtHexOff stopOff}"
  return curGoal

/-- Split a symbolic conditional branch at `pc` into `true` (taken) and `false` (fallthrough)
    subgoals, introducing `hypName` (`default := `hbr`) and stepping the branch in BOTH subgoals. -/
def symBranchCore (mvarId0 : MVarId) (hypName : Name := `hbr) : MetaM (List MVarId) :=
  withStepperRecDepth do
  let mvarId ← normGoalRegsInPlace mvarId0 (etaBareFVar := false)
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_branch: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let onExit := goalTy.getArg! 0
    let pcOrig := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let some (plExpr, atomIdExpr, curOff, _) ← parseAtomPc? pcOrig
      | throwError "sym_branch: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
    let flat ← flattenSepConj P
    let (atomExpr, _, _, _, ctxIdxs0, range0?) ←
      resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 4 none
    let (_, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
    let baseExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) plExpr
      (mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr)
    let targetPc ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat curOff]
    let treeBv? ←
      if range0?.isNone && curOff % 4 == 0 then
        if let some (_, ws, _, _) ← getAtomWordTreeData? atomExpr then
          Pure.pure (ws[curOff / 4]?.join)
        else Pure.pure none
      else Pure.pure none
    let wDecode ← match treeBv? with
      | some wBv => Pure.pure (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wBv.toNat))
      | none =>
        let w0 := mkWordExprForCode atomExpr curOff range0?
        match (← evalClosedBitVecNat? 32 w0) with
        | some wBv => Pure.pure (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wBv.toNat))
        | none => Pure.pure w0
    let decW ← whnf (mkApp (mkConst ``Arm64.decode) wDecode)
    unless decW.isAppOfArity ``Option.some 2 do
      throwError "sym_branch: failed to decode branch word at offset {curOff}"
    let instExpr ← preReduceConcreteRegs (decW.getArg! 1)
    match (← evalPureStepMeta baseExpr targetPc instExpr rbExpr curOff) with
    | .symbolicBranch condClean _ _ =>
      let trueProp ← mkEq condClean (mkConst ``Bool.true)
      let falseProp ← mkEq condClean (mkConst ``Bool.false)
      let mTrue ← mkFreshExprSyntheticOpaqueMVar (mkForall hypName .default trueProp goalTy)
      let mFalse ← mkFreshExprSyntheticOpaqueMVar (mkForall hypName .default falseProp goalTy)
      mvarId.assign (mkApp7 (mkConst ``Reaches.branch_bool)
        condClean onExit pcOrig P post mTrue mFalse)
      let (_, gTrue0) ← mTrue.mvarId!.intro hypName
      let (_, gFalse0) ← mFalse.mvarId!.intro hypName
      let gTrue ← symStepCore gTrue0
      let gFalse ← symStepCore gFalse0
      return [gTrue, gFalse]
    | .ok _ _ _ =>
      -- Branch condition already simplified to a constant Bool; just step it!
      let g ← symStepCore mvarId
      return [g]
    | .notPure =>
      throwError "sym_branch: instruction `{instExpr}` at offset {curOff} is not a branch"

/-- Step an `STXR*` / `STLXR*` exclusive-store instruction at `pc` against `ptsTo`/`ptsToUninit`
    and `exclFuel k`, producing `[okGoal, failGoal]` (with `hkName : 0 < k` introduced in `failGoal`). -/
def symStxrCore (mvarId0 : MVarId) (hkName : Name := `hk) : MetaM (List MVarId) :=
  withStepperRecDepth do
  let mvarId ← normGoalRegsInPlace mvarId0 (etaBareFVar := false)
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_stxr: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let onExit := goalTy.getArg! 0
    let pcOrig := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let some (plExpr, atomIdExpr, curOff, hPcEq?) ← parseAtomPc? pcOrig
      | throwError "sym_stxr: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
    let flat ← flattenSepConj P
    let (atomExpr, ctx0, hCode0, _, ctxIdxs0, range0?) ←
      resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 4 none
    let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
    let baseExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) plExpr
      (mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr)
    let targetPc ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat curOff]
    let treeWordStxr? ←
      if range0?.isNone && curOff % 4 == 0 then
        lookupCodeWordFromTree? ctx0 atomExpr plExpr hCode0 curOff
      else
        Pure.pure none
    let (wLit, hwEq?) ← match treeWordStxr? with
      | some (_, wl, _) => Pure.pure (wl, none)
      | none =>
        let w0 := mkWordExprForCode atomExpr curOff range0?
        match (← evalClosedBitVecNat? 32 w0) with
        | some wVal =>
          let wl := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wVal.toNat)
          let hw ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) bv32Type wl) (← mkEq w0 wl)
          Pure.pure (wl, some hw)
        | none => Pure.pure (w0, none)
    let stxrWordProof? ← match treeWordStxr?, range0? with
      | some (_, _, hTW), _ => Pure.pure (some hTW)
      | none, some rg => some <$> mkCodeWordAtFromRange ctx0 atomExpr plExpr hCode0 rg curOff
      | none, none => Pure.pure none
    let decLitCall := mkApp (mkConst ``Arm64.decode) wLit
    let decW ← whnf decLitCall
    unless decW.isAppOfArity ``Option.some 2 do
      throwError "sym_stxr: failed to decode instruction word at offset {curOff}"
    let instExpr ← preReduceConcreteRegs (decW.getArg! 1)
    let optInstTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``Arm64.Instr)
    let someInst := mkApp2 (mkConst ``Option.some [Level.zero]) (mkConst ``Arm64.Instr) instExpr
    let hDecLit ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optInstTy someInst)
      (← mkEq decLitCall someInst)
    let hDec ← match hwEq? with
      | none => Pure.pure hDecLit
      | some hw => mkEqTrans (← mkCongrArg (mkConst ``Arm64.decode) hw) hDecLit
    let instC := instExpr.cleanupAnnotations
    unless instC.isAppOfArity ``Arm64.Instr.stxr 5 do
      throwError "sym_stxr: instruction `{instExpr}` at offset {curOff} is not `STXR*` / `STLXR*`"
    let sz := instC.getArg! 0
    let rn := instC.getArg! 3
    let rt := instC.getArg! 4
    let some szBytesNat ← evalClosedNat? (mkApp (mkConst ``Arm64.MemWidth.bytes) sz)
      | throwError "sym_stxr: could not determine concrete width of `{sz}`"
    let hAl ← proveCheckAtomicAligned instExpr rbExpr
    -- Evaluate `ea := rb.readReg64 rn` and `newBs := evalStxrBytes sz rt rb` via `O(1)` template
    let (a34, sv32, _, hEta?) ← mkMachineRegsEtaProof rbExpr
    let actuals66 := a34 ++ sv32
    let evalCtx ← buildEvalSimpCtx
    let (lamEa, lamEaPrf, lamNew, lamNewPrf) ← withTemplateMachineRegs fun xs tmplRb => do
      let (eaOut, hEaS) ← runSimpWith (mkApp2 (mkConst ``MachineRegs.readReg64) tmplRb rn) evalCtx
      let (newOut, hNewS) ← runSimpWith (mkApp3 (mkConst ``evalStxrBytes) sz rt tmplRb) evalCtx
      return (← mkLambdaFVars xs eaOut, ← mkLambdaFVars xs hEaS,
              ← mkLambdaFVars xs newOut, ← mkLambdaFVars xs hNewS)
    let eaMid := lamEa.beta actuals66
    let hEaMid0 := mkAppN lamEaPrf actuals66
    let hEaMid ← match hEta? with
      | none => Pure.pure hEaMid0
      | some hEta =>
        let fnRn ← withLocalDeclD `_r (mkConst ``MachineRegs) fun z =>
          mkLambdaFVars #[z] (mkApp2 (mkConst ``MachineRegs.readReg64) z rn)
        mkEqTrans (← mkCongrArg fnRn hEta) hEaMid0
    let (eaNorm, hEaNorm) ← simpValExpr eaMid
    let hEa ← if eaNorm == eaMid then Pure.pure hEaMid else mkEqTrans hEaMid hEaNorm
    let newMid := lamNew.beta actuals66
    let hNewMid0 := mkAppN lamNewPrf actuals66
    let hNewMid ← match hEta? with
      | none => Pure.pure hNewMid0
      | some hEta => mkEqTrans (← mkCongrArg (mkApp2 (mkConst ``evalStxrBytes) sz rt) hEta) hNewMid0
    let (newBsNorm, hNewNorm) ← simpValExpr newMid
    let hNew ← if newBsNorm == newMid then Pure.pure hNewMid else mkEqTrans hNewMid hNewNorm
    -- Locate `exclFuel k` in `flat.atoms`
    let mut exclFound? : Option (Nat × Expr) := none
    for j in [0 : flat.atoms.size] do
      if !ctxIdxs0.contains j && j != regsIdx then
        let c := flat.atoms[j]!.cleanupAnnotations
        if c.isAppOfArity ``exclFuel 1 then
          exclFound? := some (j, flat.atoms[j]!)
          break
    let some (exclIdx, exclAtom) := exclFound?
      | throwError "sym_stxr: requires `exclFuel k` in spatial precondition (apply `Reaches.intro_exclFuel` first)"
    let hCtxForStxr := stxrWordProof?.getD hCode0
    let isWordStxr := stxrWordProof?.isSome
    let thmStxrExact := if isWordStxr then ``step_word_stxr else ``step_atom_stxr_noReloc
    let thmStxrSlice := if isWordStxr then ``step_word_stxr_slice else ``step_atom_stxr_slice_noReloc
    let thmStxrUninitExact := if isWordStxr then ``step_word_stxr_uninit else ``step_atom_stxr_uninit_noReloc
    let thmStxrUninitSlice := if isWordStxr then ``step_word_stxr_uninit_slice else ``step_atom_stxr_uninit_slice_noReloc
    let baseArgs : Array (Name × Expr) :=
      #[(`hctx, hCtxForStxr), (`hdec, hDec), (`hal, hAl), (`hea, hEa), (`hnew, hNew)]
    for i in [0 : flat.atoms.size] do
      if !ctxIdxs0.contains i && i != regsIdx && i != exclIdx && !isNonPtsToAtom flat.atoms[i]! then
        let cand := flat.atoms[i]!
        -- S1: `ptsTo` / `ptsToU*` / `BssDataAtomInit`
        if let some (bufAddr, dqExpr, oldBsExpr) := asPtsToOrBss? cand then
          if (← SepTacImpl.isFullDfrac dqExpr) then
            if let some (offSlice, hExact?, hSlice) ← matchAddrOffset? eaNorm bufAddr then
              let oldLenInfo? ← proveByteListLength? oldBsExpr
              let canWrite ←
                match oldLenInfo? with
                | some (oldLen, _) => Pure.pure (decide (offSlice + szBytesNat ≤ oldLen))
                | none =>
                  let p ← mkAppM ``LE.le #[mkNatLit (offSlice + szBytesNat),
                    mkApp2 (mkConst ``List.length [Level.zero]) bv8Type oldBsExpr]
                  Pure.pure (← proveNatSideProp? p).isSome
              if canWrite then
                let consumed := ctxIdxs0 ++ #[regsIdx, i, exclIdx]
                let (arrGoal, frameExpr) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                  #[ctx0, mkApp (mkConst ``regsOwn) rbExpr, cand, exclAtom] flat.atoms consumed
                if let some (oldLen, hOldLen) := oldLenInfo? then
                  let sameAddr ←
                    if eaNorm == bufAddr then Pure.pure true
                    else if hExact?.isSome then isDefEqAddrRoot eaNorm bufAddr
                    else Pure.pure false
                  if offSlice == 0 && sameAddr && oldLen == szBytesNat then
                    let (okG0, failG0) ← applyStepLemmaTwoCont arrGoal thmStxrExact
                      (baseArgs ++ #[(`hlen_old, hOldLen)])
                    let mut okG ← finishStepCont okG0 baseExpr curOff (normPcAndRegs := true) (reassocPre := true)
                    if let some uAtom := mkPtsToUFromBytes? cand bufAddr (mkConst ``Dfrac.full) newBsNorm then
                      okG ← refoldAtomAfterRegs okG uAtom
                    let (_, failG1) ← failG0.intro hkName
                    let mut failG ← finishStepCont failG1 baseExpr curOff (normPcAndRegs := true) (reassocPre := true)
                    if isPtsToUAtom cand then
                      failG ← refoldAtomAfterRegs failG cand
                    return [okG, failG]
                let hBnd ← proveSliceBound oldBsExpr (offSlice + szBytesNat)
                let (okG0, failG0) ← applyStepLemmaTwoCont arrGoal thmStxrSlice
                  (baseArgs ++ #[(`haddr, hSlice), (`hbnd, hBnd)])
                let okG1 ← finishStepCont okG0 baseExpr curOff (normPcAndRegs := true) (reassocPre := false)
                -- Simplify `writeSlice` in `okG1` if possible
                let rawWs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
                  oldBsExpr (mkNatLit offSlice) newBsNorm
                let (cleanWs, hWsEq) ← simplifyWriteSlice oldBsExpr offSlice newBsNorm szBytesNat
                let mut okG := okG1
                if cleanWs != rawWs then
                  let okTy := (← instantiateMVars (← okG1.getType)).cleanupAnnotations
                  let okPc := okTy.getArg! 1
                  let okPre := (okTy.getArg! 2).cleanupAnnotations
                  let okRest := (okPre.getArg! 1).cleanupAnnotations
                  let okRb := (okRest.getArg! 0).cleanupAnnotations.getArg! 0
                  let tailWithExcl := mkApp2 (mkConst ``sepConj) exclAtom frameExpr
                  let fullDq := mkConst ``Dfrac.full
                  let cleanPre := mkApp2 (mkConst ``sepConj) ctx0
                    (mkApp2 (mkConst ``sepConj) (mkApp (mkConst ``regsOwn) okRb)
                      (mkApp2 (mkConst ``sepConj) (mkApp3 (mkConst ``ptsTo) bufAddr fullDq cleanWs) tailWithExcl))
                  let mClean ← mkFreshExprSyntheticOpaqueMVar
                    (mkApp4 (mkConst ``Reaches) onExit okPc cleanPre post)
                  okG1.assign (mkAppN (mkConst ``Reaches.congr_ptsTo_after_regs)
                    #[onExit, okPc, ctx0, tailWithExcl, okRb, bufAddr, fullDq, rawWs, cleanWs, post, hWsEq, mClean])
                  okG := mClean.mvarId!
                okG ← finishStepCont okG baseExpr curOff (normPcAndRegs := false) (reassocPre := true)
                let (_, failG1) ← failG0.intro hkName
                let failG ← finishStepCont failG1 baseExpr curOff (normPcAndRegs := true) (reassocPre := true)
                return [okG, failG]
        -- S2: `ptsToUninit bufAddr totalLenExpr`
        let candC := cand.cleanupAnnotations
        if candC.isAppOfArity ``ptsToUninit 2 then
          let bufAddr := candC.getArg! 0
          let totalLenExpr := candC.getArg! 1
          if let some (offSlice, _, hSlice) ← matchAddrOffset? eaNorm bufAddr then
            if let some totalLen ← evalClosedNat? totalLenExpr then
              if offSlice + szBytesNat ≤ totalLen then
                let consumed := ctxIdxs0 ++ #[regsIdx, i, exclIdx]
                let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pcOrig targetPc hPcEq? P post
                  #[ctx0, mkApp (mkConst ``regsOwn) rbExpr, cand, exclAtom] flat.atoms consumed
                if offSlice == 0 && szBytesNat == totalLen && eaNorm == bufAddr &&
                   totalLenExpr == mkNatLit szBytesNat then
                  let (okG0, failG0) ← applyStepLemmaTwoCont arrGoal thmStxrUninitExact baseArgs
                  let okG ← finishStepCont okG0 baseExpr curOff (normPcAndRegs := true) (reassocPre := true)
                  let (_, failG1) ← failG0.intro hkName
                  let failG ← finishStepCont failG1 baseExpr curOff (normPcAndRegs := true) (reassocPre := true)
                  return [okG, failG]
                let hBnd ← closeStepSideProp `hbnd
                  (← mkAppM ``LE.le #[← mkAppM ``HAdd.hAdd #[mkNatLit offSlice,
                    mkApp (mkConst ``Arm64.MemWidth.bytes) sz], totalLenExpr])
                let (okG0, failG0) ← applyStepLemmaTwoCont arrGoal thmStxrUninitSlice
                  (baseArgs ++ #[(`haddr, hSlice), (`hbnd, hBnd)])
                let okG ← finishStepCont okG0 baseExpr curOff (normPcAndRegs := true) (reassocPre := true)
                let (_, failG1) ← failG0.intro hkName
                let failG ← finishStepCont failG1 baseExpr curOff (normPcAndRegs := true) (reassocPre := true)
                return [okG, failG]
    throwError "sym_stxr: no writable `ptsTo .full` or `ptsToUninit` found covering `{eaNorm}` ({szBytesNat} bytes)"

/-- Explicitly step a relocated `.jump26` unconditional `B` instruction (`step_atom_jump26`). -/
def symJumpCore (mvarId : MVarId) : MetaM MVarId :=
  withStepperRecDepth do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_jump: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let onExit := goalTy.getArg! 0
    let pcOrig := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let some (plExpr, atomIdExpr, curOff, hPcEq?) ← parseAtomPc? pcOrig
      | throwError "sym_jump: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
    let flat ← flattenSepConj P
    let (atomExpr, ctx0, hCode0, _, ctxIdxs0, range0?) ←
      resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 4 none
    let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms ctxIdxs0
    let baseExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) plExpr
      (mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr)
    let targetPc ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat curOff]
    let relocExpr := mkApp2 (mkConst ``ObjLink.relocSiteAt)
      (mkApp (mkConst ``ObjLink.CodeAtom.relocs) atomExpr) (mkNatLit curOff)
    let relocW ← whnf relocExpr
    unless relocW.isAppOfArity ``Option.some 2 do
      throwError "sym_jump: no `.jump26` relocation at offset {curOff}"
    let optRelTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``ObjLink.RelocSite)
    let hRel := mkApp2 (mkConst ``Eq.refl [Level.one]) optRelTy relocW
    match range0? with
    | some rg =>
      let hSingle ← mkCodeSingleRelocFromRange ctx0 atomExpr plExpr (relocW.getArg! 1) hRel hCode0 rg curOff
      execAtomJump26 mvarId onExit pcOrig targetPc hPcEq? P post
        ctx0 hSingle ctxIdxs0 flat.atoms regsIdx rbExpr hRel (isRange := true)
    | none =>
      execAtomJump26 mvarId onExit pcOrig targetPc hPcEq? P post
        ctx0 hCode0 ctxIdxs0 flat.atoms regsIdx rbExpr hRel (isRange := false)

/-! ### 2.10 `CalleeSavedPreserved` Prover, `sym_call`, `sym_stack_alloc`, `sym_stack_free`, & `sym_ret` -/

def calleeSavedFieldNames : Array Name := #[
  ``CalleeSavedPreserved.x19_eq, ``CalleeSavedPreserved.x20_eq,
  ``CalleeSavedPreserved.x21_eq, ``CalleeSavedPreserved.x22_eq,
  ``CalleeSavedPreserved.x23_eq, ``CalleeSavedPreserved.x24_eq,
  ``CalleeSavedPreserved.x25_eq, ``CalleeSavedPreserved.x26_eq,
  ``CalleeSavedPreserved.x27_eq, ``CalleeSavedPreserved.x28_eq,
  ``CalleeSavedPreserved.x29_eq, ``CalleeSavedPreserved.sp_eq,
  ``CalleeSavedPreserved.d8_eq,  ``CalleeSavedPreserved.d9_eq,
  ``CalleeSavedPreserved.d10_eq, ``CalleeSavedPreserved.d11_eq,
  ``CalleeSavedPreserved.d12_eq, ``CalleeSavedPreserved.d13_eq,
  ``CalleeSavedPreserved.d14_eq, ``CalleeSavedPreserved.d15_eq
]

/-- Reduce constructor-applied (and local-`let` / reducible `abbrev`) register projections in `e`,
    returning `(e', some hEq)` when `e' != e`. -/
def reduceCtorRegProjsWithProof (e : Expr) : MetaM (Expr × Option Expr) := do
  let e' ← reduceCtorRegProjsM e
  if e' == e then
    return (e, none)
  else
    let ty ← inferType e
    let u ← getLevel ty
    let eqTy ← mkEq e e'
    let prf ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [u]) ty e') eqTy
    return (e', some prf)

def calleeSavedGprSpecs : Array (Nat × Name) := #[
  (19, ``CalleeSavedPreserved.x19_eq), (20, ``CalleeSavedPreserved.x20_eq),
  (21, ``CalleeSavedPreserved.x21_eq), (22, ``CalleeSavedPreserved.x22_eq),
  (23, ``CalleeSavedPreserved.x23_eq), (24, ``CalleeSavedPreserved.x24_eq),
  (25, ``CalleeSavedPreserved.x25_eq), (26, ``CalleeSavedPreserved.x26_eq),
  (27, ``CalleeSavedPreserved.x27_eq), (28, ``CalleeSavedPreserved.x28_eq),
  (29, ``CalleeSavedPreserved.x29_eq), (31, ``CalleeSavedPreserved.sp_eq)
]

/-- Inspect a postcondition body (under `fun pc' => ...`) for an `AbiCallOk` callee-saved
    predicate (`CalleeSavedPreservedFor flavor rb0 rb'`, expanded `.fixedX18` conjunction
    `CalleeSavedPreserved rb0 rb' ∧ rb'.x18 = rb0.x18`, or bare `CalleeSavedPreserved rb0 rb'`),
    returning `(flavorExpr, rb0Expr)`. -/
def extractCalleeSavedTarget? (postBody : Expr) : Option (Expr × Expr) :=
  match postBody.find? (fun sub => sub.isAppOfArity ``CalleeSavedPreservedFor 3) with
  | some sub => some (sub.getArg! 0, sub.getArg! 1)
  | none =>
    match postBody.find? (fun sub =>
        sub.isAppOfArity ``And 2 &&
        (sub.getArg! 0).cleanupAnnotations.isAppOfArity ``CalleeSavedPreserved 2 &&
        (sub.getArg! 1).cleanupAnnotations.isAppOfArity ``Eq 3 &&
        (((sub.getArg! 1).cleanupAnnotations.getArg! 1).cleanupAnnotations.isAppOfArity ``MachineRegs.x18 1 ||
         ((sub.getArg! 1).cleanupAnnotations.getArg! 2).cleanupAnnotations.isAppOfArity ``MachineRegs.x18 1)) with
    | some sub =>
      let lhs := (sub.getArg! 0).cleanupAnnotations
      some (mkConst ``AbiFlavor.fixedX18, lhs.getArg! 0)
    | none =>
      match postBody.find? (fun sub => sub.isAppOfArity ``CalleeSavedPreserved 2) with
      | some sub => some (mkConst ``AbiFlavor.sysv, sub.getArg! 0)
      | none => none

/-- Normalize a post-call `rbRet` register bank using `hcs : CalleeSavedPreserved[For flavor] rbPre rbRet`,
    substituting `x19..x29`, `sp`, and (under `.fixedX18`) `x18` back to `rbPre`'s constructor-reduced
    values in `O(1)`. -/
def normCalleeReturnRegs (rbPre rbRet hcsExpr : Expr) : MetaM (Expr × Expr) := do
  let hcsTy := (← instantiateMVars (← inferType hcsExpr)).cleanupAnnotations
  let (hcsCore, hx18Opt?) : Expr × Option Expr ← do
    if hcsTy.isAppOfArity ``CalleeSavedPreservedFor 3 then
      let fl := hcsTy.getArg! 0
      let flW ← withReducible (whnf fl)
      if flW.isConstOf ``AbiFlavor.fixedX18 then
        Pure.pure
          (mkApp4 (mkConst ``CalleeSavedPreservedFor.toSysv) fl rbPre rbRet hcsExpr,
           some (mkApp3 (mkConst ``CalleeSavedPreservedFor.x18_eq) rbPre rbRet hcsExpr))
      else if flW.isConstOf ``AbiFlavor.sysv then
        Pure.pure (hcsExpr, none)
      else
        Pure.pure (mkApp4 (mkConst ``CalleeSavedPreservedFor.toSysv) fl rbPre rbRet hcsExpr, none)
    else if hcsTy.isAppOfArity ``And 2 &&
        (hcsTy.getArg! 0).cleanupAnnotations.isAppOfArity ``CalleeSavedPreserved 2 &&
        (hcsTy.getArg! 1).cleanupAnnotations.isAppOfArity ``Eq 3 then
      Pure.pure
        (mkApp3 (mkConst ``And.left) (hcsTy.getArg! 0) (hcsTy.getArg! 1) hcsExpr,
         some (mkApp3 (mkConst ``And.right) (hcsTy.getArg! 0) (hcsTy.getArg! 1) hcsExpr))
    else
      Pure.pure (hcsExpr, none)
  let (ret34, retSv32, _, hRetEta?) ← mkMachineRegsEtaProof rbRet
  let mut updates35 : Array (Option (Expr × Expr)) := Array.replicate 35 none
  if let some hx18Raw := hx18Opt? then
    let preProj18 := mkApp (mkConst machineRegsProjNames[18]!) rbPre
    let (preVal18, hRed18?) ← reduceCtorRegProjsWithProof preProj18
    let hField18 ← match hRed18? with
      | none => Pure.pure hx18Raw
      | some hR => mkEqTrans hx18Raw hR
    updates35 := updates35.set! 18 (some (preVal18, hField18))
  for (idx, eqName) in calleeSavedGprSpecs do
    let rawPrf := mkApp3 (mkConst eqName) rbPre rbRet hcsCore
    let preProj := mkApp (mkConst machineRegsProjNames[idx]!) rbPre
    let (preVal, hRed?) ← reduceCtorRegProjsWithProof preProj
    let hField ← match hRed? with
      | none => Pure.pure rawPrf
      | some hR => mkEqTrans rawPrf hR
    updates35 := updates35.set! idx (some (preVal, hField))
  let orig35 := ret34.push (mkSimdRegsMk retSv32)
  let (rbRetNorm, hCongr?) ← mkSparseCongr (mkConst ``MachineRegs.mk) orig35 updates35
  let hEq ← chainOptEq rbRet (mkConst ``MachineRegs) Level.one hRetEta? hCongr?
  return (rbRetNorm, hEq)

/-- Prove `CalleeSavedPreserved preRb postRb`, automatically chaining across local
    `CalleeSavedPreserved` / `CalleeSavedPreservedFor` hypotheses from intermediate `sym_call`s
    and simplifying stack reloads. -/
def proveCalleeSavedPreserved (preRb postRb : Expr) : MetaM Expr := do
  let preRb ← instantiateMVars preRb
  let postRb ← instantiateMVars postRb
  if preRb.cleanupAnnotations == postRb.cleanupAnnotations then
    return mkApp (mkConst ``CalleeSavedPreserved.refl) preRb
  let mut csEntries : Array (Expr × Expr × Expr) := #[]
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      let ty := (← instantiateMVars decl.type).cleanupAnnotations
      if ty.isAppOfArity ``CalleeSavedPreserved 2 then
        let a := ty.getArg! 0
        let b := ty.getArg! 1
        if a == preRb && b == postRb then
          return decl.toExpr
        csEntries := csEntries.push (a, b, decl.toExpr)
      else if ty.isAppOfArity ``CalleeSavedPreservedFor 3 then
        let fl := ty.getArg! 0
        let a := ty.getArg! 1
        let b := ty.getArg! 2
        let corePrf := mkApp4 (mkConst ``CalleeSavedPreservedFor.toSysv) fl a b decl.toExpr
        if a == preRb && b == postRb then
          return corePrf
        csEntries := csEntries.push (a, b, corePrf)
      else if ty.isAppOfArity ``And 2 &&
          (ty.getArg! 0).cleanupAnnotations.isAppOfArity ``CalleeSavedPreserved 2 then
        let lhs := (ty.getArg! 0).cleanupAnnotations
        let a := lhs.getArg! 0
        let b := lhs.getArg! 1
        let corePrf := mkApp3 (mkConst ``And.left) (ty.getArg! 0) (ty.getArg! 1) decl.toExpr
        if a == preRb && b == postRb then
          return corePrf
        csEntries := csEntries.push (a, b, corePrf)
  -- Extract constructor-reduced rewrite rules `(lhsC, rhsC, prf : lhsC = rhsC)` newest-to-oldest
  let mut csRewrites : Array (Expr × Expr × Expr) := #[]
  let mut rIdx := csEntries.size
  while rIdx > 0 do
    rIdx := rIdx - 1
    let (a, b, hCore) := csEntries[rIdx]!
    if a != b then
      for fnm in calleeSavedFieldNames do
        let rawPrf := mkApp3 (mkConst fnm) a b hCore
        let rawTy := (← inferType rawPrf).cleanupAnnotations
        let rawLhs := rawTy.getArg! 1
        let rawRhs := rawTy.getArg! 2
        let (lhsC, hLC?) ← reduceCtorRegProjsWithProof rawLhs
        let (rhsC, hRC?) ← reduceCtorRegProjsWithProof rawRhs
        if lhsC != rhsC then
          let p1 ← match hLC? with
            | none => Pure.pure rawPrf
            | some hLC => mkEqTrans (← mkEqSymm hLC) rawPrf
          let cleanPrf ← match hRC? with
            | none => Pure.pure p1
            | some hRC => mkEqTrans p1 hRC
          csRewrites := csRewrites.push (lhsC, rhsC, cleanPrf)
  let rewriteAlongCs := fun (startExpr : Expr) => do
    let mut cur := startExpr
    let mut prf? : Option Expr := none
    for (rwL, rwR, rwPrf) in csRewrites do
      if cur == rwL then
        cur := rwR
        prf? ← match prf? with
          | none => Pure.pure (some rwPrf)
          | some p => some <$> mkEqTrans p rwPrf
    Pure.pure (cur, prf?)
  let mkCsSimpCtx : MetaM Simp.Context := do
    let env ← getEnv
    let mut thms : SimpTheorems := {}
    for nm in valSimpLemmas do
      if env.contains nm then
        thms ← thms.addConst nm
    for k in [0 : csRewrites.size] do
      let (_, _, rwPrf) := csRewrites[k]!
      try thms ← thms.add (.other (Name.mkNum `_cs_rw k)) #[] rwPrf catch _ => Pure.pure ()
    Simp.mkContext
      { zetaDelta := false, proj := true, iota := true, beta := true, zeta := true, decide := false }
      #[thms] {}
  let mut simpCtx? : Option Simp.Context := none
  let mkInfo ← getConstInfo ``CalleeSavedPreserved.mk
  let (xs, _, _) ← forallMetaTelescope mkInfo.type
  -- `xs[0] = pre`, `xs[1] = post`, `xs[2..21]` = 20 equality fields
  xs[0]!.mvarId!.assign preRb
  xs[1]!.mvarId!.assign postRb
  for k in [2 : xs.size] do
    let eqProp := (← instantiateMVars (← xs[k]!.mvarId!.getType)).cleanupAnnotations
    let eqTy := eqProp.getArg! 0
    let u ← getLevel eqTy
    let lhs := eqProp.getArg! 1
    let rhs := eqProp.getArg! 2
    if lhs == rhs then
      xs[k]!.mvarId!.assign (mkApp2 (mkConst ``Eq.refl [u]) eqTy lhs)
    else
      let (lRed, hL0?) ← reduceCtorRegProjsWithProof lhs
      let (rRed, hR0?) ← reduceCtorRegProjsWithProof rhs
      let (lCur, hLCs?) ← rewriteAlongCs lRed
      let (rCur, hRCs?) ← rewriteAlongCs rRed
      let hLPre? ← match hL0?, hLCs? with
        | none, none => Pure.pure none
        | some h1, none => Pure.pure (some h1)
        | none, some h2 => Pure.pure (some h2)
        | some h1, some h2 => some <$> mkEqTrans h1 h2
      let hRPre? ← match hR0?, hRCs? with
        | none, none => Pure.pure none
        | some h1, none => Pure.pure (some h1)
        | none, some h2 => Pure.pure (some h2)
        | some h1, some h2 => some <$> mkEqTrans h1 h2
      if lCur == rCur then
        let hL ← chainOptEq lhs eqTy u hLPre? none
        let prf ← match hRPre? with
          | none => Pure.pure hL
          | some hR => mkEqTrans hL (← mkEqSymm hR)
        xs[k]!.mvarId!.assign prf
      else
        let sc ← match simpCtx? with
          | some c => Pure.pure c
          | none =>
            let c ← mkCsSimpCtx
            simpCtx? := some c
            Pure.pure c
        let (lClean, hLS) ← runSimpWith lCur sc
        let (rClean, hRS) ← runSimpWith rCur sc
        if lClean == rClean || (← withReducibleAndInstances <| isDefEq lClean rClean) then
          let hLFull ← chainOptEq lhs eqTy u hLPre? (some hLS)
          let hRFull ← chainOptEq rhs eqTy u hRPre? (some hRS)
          let hJoined ← mkEqTrans hLFull (← mkEqSymm hRFull)
          xs[k]!.mvarId!.assign hJoined
        else
          let prf ← closeStepSideProp calleeSavedFieldNames[k - 2]! eqProp
          xs[k]!.mvarId!.assign prf
  return (← instantiateMVars (mkAppN (mkConst ``CalleeSavedPreserved.mk) xs))

/-- Prove `CalleeSavedPreservedFor flavor preRb postRb`:
    - Under `.sysv`, delegates directly to `proveCalleeSavedPreserved`.
    - Under `.fixedX18`, proves core `CalleeSavedPreserved` plus `postRb.x18 = preRb.x18`,
      discharging untouched `x18` directly by `rfl` with zero overhead and chaining across
      local `.fixedX18` hypotheses when needed. -/
def proveCalleeSavedPreservedFor (flavor preRb postRb : Expr) : MetaM Expr := do
  let flavor ← instantiateMVars flavor
  let preRb ← instantiateMVars preRb
  let postRb ← instantiateMVars postRb
  let flavorW ← withReducible (whnf flavor)
  if flavorW.isConstOf ``AbiFlavor.sysv then
    return (← proveCalleeSavedPreserved preRb postRb)
  if preRb.cleanupAnnotations == postRb.cleanupAnnotations then
    return mkApp2 (mkConst ``CalleeSavedPreservedFor.refl) flavor preRb
  for decl in (← getLCtx) do
    if !decl.isImplementationDetail then
      let ty := (← instantiateMVars decl.type).cleanupAnnotations
      if ty.isAppOfArity ``CalleeSavedPreservedFor 3 then
        if (← withReducible (isDefEq (ty.getArg! 0) flavor)) &&
           ty.getArg! 1 == preRb && ty.getArg! 2 == postRb then
          return decl.toExpr
  if flavorW.isConstOf ``AbiFlavor.fixedX18 then
    let hcs ← proveCalleeSavedPreserved preRb postRb
    let lhs := mkApp (mkConst ``MachineRegs.x18) postRb
    let rhs := mkApp (mkConst ``MachineRegs.x18) preRb
    let eqProp ← mkEq lhs rhs
    let hx18 : Expr ← do
      if lhs == rhs then
        Pure.pure (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Type lhs)
      else
        let (lRed, hL0?) ← reduceCtorRegProjsWithProof lhs
        let (rRed, hR0?) ← reduceCtorRegProjsWithProof rhs
        if lRed == rRed then
          let hL ← chainOptEq lhs bv64Type Level.one hL0? none
          match hR0? with
          | none => Pure.pure hL
          | some hR => mkEqTrans hL (← mkEqSymm hR)
        else
          -- Harvest local `x18` equalities from `.fixedX18` hypotheses and chain them.
          let mut x18Rws : Array (Expr × Expr × Expr) := #[]
          for decl in (← getLCtx) do
            if !decl.isImplementationDetail then
              let dty := (← instantiateMVars decl.type).cleanupAnnotations
              let rawX18? : Option Expr ← do
                if dty.isAppOfArity ``CalleeSavedPreservedFor 3 then
                  let fl := dty.getArg! 0
                  if (← withReducible (whnf fl)).isConstOf ``AbiFlavor.fixedX18 then
                    Pure.pure (some (mkApp3 (mkConst ``CalleeSavedPreservedFor.x18_eq)
                      (dty.getArg! 1) (dty.getArg! 2) decl.toExpr))
                  else Pure.pure none
                else if dty.isAppOfArity ``AbiLoopPreservedFor 3 then
                  let fl := dty.getArg! 0
                  if (← withReducible (whnf fl)).isConstOf ``AbiFlavor.fixedX18 then
                    Pure.pure (some (mkApp3 (mkConst ``AbiLoopPreservedFor.x18_eq)
                      (dty.getArg! 1) (dty.getArg! 2) decl.toExpr))
                  else Pure.pure none
                else if dty.isAppOfArity ``And 2 &&
                    (dty.getArg! 1).cleanupAnnotations.isAppOfArity ``Eq 3 then
                  let rhsAnd := (dty.getArg! 1).cleanupAnnotations
                  if (rhsAnd.getArg! 1).cleanupAnnotations.isAppOfArity ``MachineRegs.x18 1 then
                    Pure.pure (some (mkApp3 (mkConst ``And.right) (dty.getArg! 0) (dty.getArg! 1) decl.toExpr))
                  else Pure.pure none
                else
                  Pure.pure none
              if let some rawPrf := rawX18? then
                let rTy := (← inferType rawPrf).cleanupAnnotations
                let (lc, hlc?) ← reduceCtorRegProjsWithProof (rTy.getArg! 1)
                let (rc, hrc?) ← reduceCtorRegProjsWithProof (rTy.getArg! 2)
                if lc != rc then
                  let p1 ← match hlc? with
                    | none => Pure.pure rawPrf
                    | some h => mkEqTrans (← mkEqSymm h) rawPrf
                  let p2 ← match hrc? with
                    | none => Pure.pure p1
                    | some h => mkEqTrans p1 h
                  x18Rws := x18Rws.push (lc, rc, p2)
          let mut lCur := lRed
          let mut hLCs? : Option Expr := none
          let mut i := x18Rws.size
          while i > 0 do
            i := i - 1
            let (rwL, rwR, rwP) := x18Rws[i]!
            if lCur == rwL then
              lCur := rwR
              hLCs? ← match hLCs? with
                | none => Pure.pure (some rwP)
                | some p => some <$> mkEqTrans p rwP
          let mut rCur := rRed
          let mut hRCs? : Option Expr := none
          let mut j := x18Rws.size
          while j > 0 do
            j := j - 1
            let (rwL, rwR, rwP) := x18Rws[j]!
            if rCur == rwL then
              rCur := rwR
              hRCs? ← match hRCs? with
                | none => Pure.pure (some rwP)
                | some p => some <$> mkEqTrans p rwP
          if lCur == rCur then
            let hLPre? ← match hL0?, hLCs? with
              | none, none => Pure.pure none
              | some h1, none => Pure.pure (some h1)
              | none, some h2 => Pure.pure (some h2)
              | some h1, some h2 => some <$> mkEqTrans h1 h2
            let hRPre? ← match hR0?, hRCs? with
              | none, none => Pure.pure none
              | some h1, none => Pure.pure (some h1)
              | none, some h2 => Pure.pure (some h2)
              | some h1, some h2 => some <$> mkEqTrans h1 h2
            let hL ← chainOptEq lhs bv64Type Level.one hLPre? none
            match hRPre? with
            | none => Pure.pure hL
            | some hR => mkEqTrans hL (← mkEqSymm hR)
          else
            closeStepSideProp `x18_eq eqProp
    return mkApp4 (mkConst ``CalleeSavedPreservedFor.of_fixedX18) preRb postRb hcs hx18
  throwError "proveCalleeSavedPreservedFor: cannot prove `CalleeSavedPreservedFor {flavor} {preRb} {postRb}`"

/-- Open outer `∀` binders of `prf : ty` without unfolding `AbiCallOk`. -/
partial def openUntilAbiCallOk (prf ty : Expr) (holes : Array MVarId := #[]) :
    MetaM (Option (Expr × Expr × Array MVarId)) := do
  let tyC := (← instantiateMVars ty).cleanupAnnotations
  if tyC.isAppOfArity ``AbiCallOk 5 then
    return some (prf, tyC, holes)
  match tyC with
  | .forallE nm dom body bi =>
    let kind := if bi.isInstImplicit then MetavarKind.synthetic else MetavarKind.natural
    let m ← mkFreshExprMVar dom (kind := kind) (userName := nm)
    if bi.isInstImplicit then
      if let some iv ← synthInstance? dom then
        m.mvarId!.assign iv
      openUntilAbiCallOk (mkApp prf m) (body.instantiate1 m) holes
    else
      openUntilAbiCallOk (mkApp prf m) (body.instantiate1 m) (holes.push m.mvarId!)
  | _ =>
    let tyW ← withReducible (whnf tyC)
    if tyW != tyC then
      openUntilAbiCallOk prf tyW holes
    else
      return none

/-- Check whether constant `nm` in `env` is a non-constructor definition returning `AbiSpec`. -/
def isAbiSpecDefConst (nm : Name) : MetaM (Option (Array Name)) := do
  if nm == ``AbiSpec.mk then
    return none
  let env ← getEnv
  let some cinfo := env.find? nm
    | return none
  unless cinfo.isDefinition && cinfo.hasValue do
    return none
  let isSpec ← forallTelescope cinfo.type fun _ body => do
    let bc := body.cleanupAnnotations
    if bc.isConstOf ``AbiSpec then
      return true
    let bw ← withReducible (whnf bc)
    return bw.cleanupAnnotations.isConstOf ``AbiSpec
  if !isSpec then
    return none
  let deps := match cinfo.value? with
    | some v => v.getUsedConstants
    | none => #[]
  return some deps

/-- Build a simp context that unfolds `AbiSpec` projections and all `AbiSpec`-returning constants/
    combinators referenced in `specExpr` (including nested wrappers like `AbiSpec.withSretUninit`),
    plus pure register/evaluator helpers, local `Bool`/`veneerAt` hypotheses, and `valSimpLemmas`,
    without unfolding `SepProp` atoms or `MachineRegs` projections on free variables. -/
def buildAbiSpecSimpCtx (specExpr : Expr) : MetaM Simp.Context := do
  let env ← getEnv
  let mut thms : SimpTheorems := {}
  for nm in #[``AbiSpec.stackNeed, ``AbiSpec.pre, ``AbiSpec.post, ``AbiSpec.frame] do
    if env.contains nm then
      thms := thms.addDeclToUnfoldCore nm
  let specInst ← instantiateMVars specExpr
  let mut frontier : Array Name := specInst.getUsedConstants
  let mut visited : Array Name := #[]
  for _ in [0 : 4] do
    if frontier.isEmpty then break
    let mut nextFrontier : Array Name := #[]
    for nm in frontier do
      if !visited.contains nm then
        visited := visited.push nm
        if let some deps ← isAbiSpecDefConst nm then
          thms := thms.addDeclToUnfoldCore nm
          for d in deps do
            if !visited.contains d && !nextFrontier.contains d then
              nextFrontier := nextFrontier.push d
    frontier := nextFrontier
  for nm in evalUnfoldDecls do
    if env.contains nm then
      thms := thms.addDeclToUnfoldCore nm
  for nm in valSimpLemmas do
    if env.contains nm then
      thms ← thms.addConst nm
  let (thms', hasVeneerEq) ← addLocalBoolAndVeneerHyps thms
  thms := thms'
  if hasVeneerEq then
    for nm in #[``ObjLink.LinkPlacement.callTarget, ``ObjLink.LinkPlacement.callTargetAddend, ``Option.getD] do
      if env.contains nm then
        thms := thms.addDeclToUnfoldCore nm
  Simp.mkContext
    { zetaDelta := false, proj := false, iota := true, beta := true, zeta := true,
      zetaHave := true, letToHave := false, decide := false }
    #[thms] {}

/-- Safely project field `idx` from `s` without unfolding semireducible definitions on open
    free/meta variables or named `CodeAtom` / `ObjDataAtom` constants: closed non-atom `s` may
    use `.default` `whnf`, while open `s` only unfolds local `let`-bound `fvar`s and
    `@[reducible]` / instance definitions. -/
partial def safeAbiProjectField? (tn : Name) (s : Expr) (idx : Nat) : MetaM (Option Expr) := do
  let c := s.cleanupAnnotations
  if c.hasLooseBVars then
    return none
  if let some v ← Lean.Meta.projectCore? c idx then
    return some v
  if tn == ``ObjLink.CodeAtom || tn == ``ObjLink.ObjDataAtom then
    return none
  if c.isFVar then
    if let some val ← c.fvarId!.getValue? then
      return (← safeAbiProjectField? tn val idx)
    return none
  if !c.hasFVar && !c.hasMVar then
    return (← Lean.Meta.project? c idx)
  withReducibleAndInstances (Lean.Meta.project? c idx)

/-- Reduce constructor-headed, reducible, local-`let`, and closed structure projections (both
    `.proj` nodes and unfoldable non-class projection functions) in `e`, plus any exposed
    head-betas, without ever running `.default`-transparency `whnf` on open recursive model calls. -/
partial def reduceSafeAbiProjsM (e : Expr) : MetaM Expr := do
  match e with
  | .mdata m inner =>
    let inner' ← reduceSafeAbiProjsM inner
    return if inner' == inner then e else .mdata m inner'
  | .proj tn idx s =>
    let s' ← reduceSafeAbiProjsM s
    if let some v ← safeAbiProjectField? tn s' idx then
      return (← reduceSafeAbiProjsM v)
    return if s' == s then e else .proj tn idx s'
  | .app f a =>
    let f' ← reduceSafeAbiProjsM f
    let a' ← reduceSafeAbiProjsM a
    let e0 := if f' == f && a' == a then e else .app f' a'
    let e1 := if f'.cleanupAnnotations.isLambda then e0.headBeta else e0
    if e1 != e0 then
      return (← reduceSafeAbiProjsM e1)
    let ec := e1.cleanupAnnotations
    if let some fnNm := ec.getAppFn.constName? then
      if let some projInfo ← getProjectionFnInfo? fnNm then
        if !projInfo.fromClass && ec.getAppNumArgs > projInfo.numParams then
          if (← unfoldDefinition? ec).isSome then
            let args := ec.getAppArgs
            let major := args[projInfo.numParams]!
            let structNm := projInfo.ctorName.getPrefix
            if let some fieldVal ← safeAbiProjectField? structNm major projInfo.i then
              let rest := args.extract (projInfo.numParams + 1) args.size
              let rebuilt := (mkAppN fieldVal rest).headBeta
              return (← reduceSafeAbiProjsM rebuilt)
    return e1
  | .lam nm d b bi =>
    let d' ← reduceSafeAbiProjsM d
    withLocalDecl nm bi d' fun fv => do
      let bInst := b.instantiate1 fv
      let b' ← reduceSafeAbiProjsM bInst
      if d' == d && b' == bInst then
        return e
      return .lam nm d' (b'.abstract #[fv]) bi
  | .forallE nm d b bi =>
    let d' ← reduceSafeAbiProjsM d
    withLocalDecl nm bi d' fun fv => do
      let bInst := b.instantiate1 fv
      let b' ← reduceSafeAbiProjsM bInst
      if d' == d && b' == bInst then
        return e
      return .forallE nm d' (b'.abstract #[fv]) bi
  | .letE nm ty val body nondep =>
    let ty' ← reduceSafeAbiProjsM ty
    let val' ← reduceSafeAbiProjsM val
    withLetDecl nm ty' val' (nondep := nondep) fun fv => do
      let bInst := body.instantiate1 fv
      let b' ← reduceSafeAbiProjsM bInst
      if ty' == ty && val' == val && b' == bInst then
        return e
      return .letE nm ty' val' (b'.abstract #[fv]) nondep
  | _ => return e

def reduceSafeAbiProjsWithProof (e : Expr) : MetaM (Expr × Option Expr) := do
  let e' ← reduceSafeAbiProjsM e
  if e' == e then
    return (e, none)
  let ty ← inferType e
  let u ← getLevel ty
  let eqTy ← mkEq e e'
  let prf ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [u]) ty e') eqTy
  return (e', some prf)

/-- Simplify an `AbiSpec` expression (`pre`, `post`, `stackNeed`, or return postcondition), reducing
    constructor, reducible, and closed projections across combinator layers without unfolding
    semireducible pure model calls on open variables. -/
def simpAbiSpecExpr (e : Expr) (sCtx : Simp.Context) : MetaM (Expr × Expr) := do
  let (mutCur, mutPrf) ← runSimpWith e sCtx
  let mut cur := mutCur
  let mut prf := mutPrf
  for _ in [0 : 4] do
    let (nextProj, hProj?) ← reduceSafeAbiProjsWithProof cur
    match hProj? with
    | none => break
    | some hProj =>
      prf ← mkEqTrans prf hProj
      let (nextSimp, hSimp) ← runSimpWith nextProj sCtx
      prf ← mkEqTrans prf hSimp
      cur := nextSimp
  return (cur, prf)

/-- Try proving `spec.FrameX16` (`isX16 = true`) or `spec.FrameX30` (`isX16 = false`). -/
def tryProveFrameReg? (specExpr : Expr) (isX16 : Bool) : MetaM (Option Expr) := do
  let saved ← saveState
  try
    let regIdx := if isX16 then 16 else 30
    let sCtx ← buildAbiSpecSimpCtx specExpr
    -- Part 1: `∀ rb v, spec.pre { rb with xK := v } = spec.pre rb`
    let hPre ← withLocalDeclD `_rb (mkConst ``MachineRegs) fun rbVar =>
      withLocalDeclD `_v bv64Type fun vVar => do
        let (_, _, mkBase, _) ← mkMachineRegsEtaProof rbVar
        let mut modArgs := mkBase.getAppArgs
        modArgs := modArgs.set! regIdx vVar
        let rbUpd := mkAppN (mkConst ``MachineRegs.mk) modArgs
        let lhs := mkApp2 (mkConst ``AbiSpec.pre) specExpr rbUpd
        let rhs := mkApp2 (mkConst ``AbiSpec.pre) specExpr rbVar
        let (lOut, hL) ← simpAbiSpecExpr lhs sCtx
        let (rOut, hR) ← simpAbiSpecExpr rhs sCtx
        unless lOut == rOut || (← isDefEq lOut rOut) do
          throwError "not frame-invariant in pre"
        let hEq ← mkEqTrans hL (← mkEqSymm hR)
        mkLambdaFVars #[rbVar, vVar] hEq
    -- Part 2: `∀ rb rb' v, spec.post { rb with xK := v } rb' = spec.post rb rb'`
    let hPost ← withLocalDeclD `_rb (mkConst ``MachineRegs) fun rbVar =>
      withLocalDeclD `_rb2 (mkConst ``MachineRegs) fun rb2Var =>
        withLocalDeclD `_v bv64Type fun vVar => do
          let (_, _, mkBase, _) ← mkMachineRegsEtaProof rbVar
          let mut modArgs := mkBase.getAppArgs
          modArgs := modArgs.set! regIdx vVar
          let rbUpd := mkAppN (mkConst ``MachineRegs.mk) modArgs
          let lhs := mkApp3 (mkConst ``AbiSpec.post) specExpr rbUpd rb2Var
          let rhs := mkApp3 (mkConst ``AbiSpec.post) specExpr rbVar rb2Var
          let (lOut, hL) ← simpAbiSpecExpr lhs sCtx
          let (rOut, hR) ← simpAbiSpecExpr rhs sCtx
          unless lOut == rOut || (← isDefEq lOut rOut) do
            throwError "not frame-invariant in post"
          let hEq ← mkEqTrans hL (← mkEqSymm hR)
          mkLambdaFVars #[rbVar, rb2Var, vVar] hEq
    let propPre ← inferType hPre
    let propPost ← inferType hPost
    return some (mkApp4 (mkConst ``And.intro) propPre propPost hPre hPost)
  catch _ =>
    restoreState saved
    return none

/-- Extract a concrete `String` from a Lean `String` literal expression via `whnf`. -/
def evalClosedString? (e : Expr) : MetaM (Option String) := do
  let e ← instantiateMVars e
  if let .lit (.strVal s) := e.cleanupAnnotations then
    return some s
  if !e.hasFVar && !e.hasMVar then
    let w ← whnf e
    if let .lit (.strVal s) := w.cleanupAnnotations then
      return some s
  return none

/-- Adapt `hok0 : AbiCallOk onExit0 entry0 ctx0 spec flavor` to `AbiCallOk onExit callTgt ctxFull spec flavor`
    (lifting across `AbiCallOk.mono_ctx` and `VeneerLoaded` when needed). -/
def adaptAbiCallOk? (hok0 onExit callTgt ctxFull onExit0 entry0 ctx0 spec flavor : Expr) :
    MetaM (Option Expr) := do
  let saved ← saveState
  try
    unless (← isDefEq onExit0 onExit) do
      restoreState saved
      return none
    -- 1. Pre-unify `entry0` with `callTgt` first so address parameters (`?base`, `?pl`) are
    --    instantiated before checking `ctxFull ⊢ ctx0` on raw `@[fn_spec]` theorems.
    let mut hokCur := hok0
    let mut entry0Inst ← instantiateMVars entry0
    if entry0Inst.cleanupAnnotations.isMVar then
      let _ ← isDefEq entry0Inst callTgt
      entry0Inst ← instantiateMVars entry0Inst
      hokCur ← instantiateMVars hokCur
    let (callSimp0, hCallSimp0) ← simpValExpr callTgt
    let (callSimp, hCallSimp) ← do
      let cs := callSimp0.cleanupAnnotations
      if cs.isAppOfArity ``ObjLink.LinkPlacement.resolveTarget 3 then
        let plR := cs.getArg! 0
        let tgtR := cs.getArg! 1
        let addR := cs.getArg! 2
        if !addR.hasFVar && !addR.hasMVar then
          let hRes := mkApp3 (mkConst ``resolveTarget_eq) plR tgtR addR
          let rhs1 := (← inferType hRes).getArg! 2
          let (rhs2, hSimp2) ← simpValExpr rhs1
          let hTot ← mkEqTrans hCallSimp0 (← mkEqTrans hRes hSimp2)
          let (rRoot, kOff, hDec) ← decomposeRootOffset rhs2
          if let some kBv ← evalClosedBitVecNat? 64 kOff then
            let kNat := kBv.toNat
            let addLam ← withLocalDeclD `_k bv64Type fun z => do
              mkLambdaFVars #[z] (← mkAppM ``HAdd.hAdd #[rRoot, z])
            if kNat == 0 then
              let hK0 ← mkExpectedTypeHint
                (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Type (mkBv64OfNat 0))
                (← mkEq kOff (mkBv64OfNat 0))
              let hAdd0 ← mkCongrArg addLam hK0
              let hFold ← mkEqTrans hDec (← mkEqTrans hAdd0 (mkApp (mkConst ``atomAddr_add_zero) rRoot))
              Pure.pure (rRoot, ← mkEqTrans hTot hFold)
            else
              let folded ← mkAppM ``HAdd.hAdd #[rRoot, mkBv64OfNat kNat]
              let hKK ← mkExpectedTypeHint
                (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Type (mkBv64OfNat kNat))
                (← mkEq kOff (mkBv64OfNat kNat))
              let hAddK ← mkCongrArg addLam hKK
              let hFold ← mkEqTrans hDec hAddK
              Pure.pure (folded, ← mkEqTrans hTot hFold)
          else
            Pure.pure (rhs2, hTot)
        else
          Pure.pure (callSimp0, hCallSimp0)
      else
        Pure.pure (callSimp0, hCallSimp0)
    let (entrySimp0, hEntrySimp0) ← simpValExpr entry0Inst
    let mut entrySimp := entrySimp0
    let mut hEntrySimp := hEntrySimp0
    if entrySimp.hasMVar then
      if (← withReducibleAndInstances <| isDefEq entrySimp callSimp) ||
         (← SepTacImpl.matchBv64AddrDefEq entrySimp callSimp true) then
        entry0Inst ← instantiateMVars entry0Inst
        entrySimp ← instantiateMVars entrySimp
        hEntrySimp ← instantiateMVars hEntrySimp
        hokCur ← instantiateMVars hokCur
    -- 2. Context lift `ctxFull ⊢ ctx0`
    let ctx0Inst ← instantiateMVars ctx0
    if ctx0Inst.cleanupAnnotations.isMVar then
      let _ ← isDefEq ctx0Inst ctxFull
    else if ctx0Inst.cleanupAnnotations != ctxFull.cleanupAnnotations then
      let some hSubCtx ← proveCtxEntails? ctxFull ctx0Inst
        | do restoreState saved; return none
      hokCur := mkApp8 (mkConst ``AbiCallOk.mono_ctx)
        onExit entry0Inst ctx0Inst ctxFull spec flavor hSubCtx hokCur
    -- 3. Entry / `callTarget` / veneer lift
    if entry0Inst.cleanupAnnotations == callTgt.cleanupAnnotations then
      return some (← instantiateMVars hokCur)
    if let some (0, some hMidEq, _) ← matchAddrOffset? entrySimp callSimp then
      let hEntryEqCall ← mkEqTrans hEntrySimp (← mkEqTrans hMidEq (← mkEqSymm hCallSimp))
      let specI ← instantiateMVars spec
      if entry0Inst.cleanupAnnotations == callTgt.cleanupAnnotations then
        return some hokCur
      let fnTy ← withLocalDeclD `_ent bv64Type fun z =>
        mkLambdaFVars #[z] (mkApp5 (mkConst ``AbiCallOk) onExit z ctxFull specI flavor)
      let hPropEq ← mkCongrArg fnTy hEntryEqCall
      return some (← mkEqMP hPropEq hokCur)
    -- Check `VeneerLoaded callSimp entry0Inst` in `ctxFull`
    let venProp := mkApp2 (mkConst ``ObjLink.VeneerLoaded) callSimp entry0Inst
    if let some hVenSimp ← proveCtxEntails? ctxFull venProp then
      let hVen ←
        if callSimp == callTgt then Pure.pure hVenSimp
        else
          let fnVen ← withLocalDeclD `_va bv64Type fun z =>
            mkLambdaFVars #[z]
              (mkApp2 (mkConst ``Entails) ctxFull (mkApp2 (mkConst ``ObjLink.VeneerLoaded) z entry0Inst))
          let hVenEq ← mkCongrArg fnVen (← mkEqSymm hCallSimp)
          mkEqMP hVenEq hVenSimp
      let some hx16 ← tryProveFrameReg? spec true
        | do restoreState saved; return none
      let ctxPers ← synthInstOrSepPers (mkApp (mkConst ``SepPersistent) ctxFull)
      -- Try `veneerLoaded_abiCallOk` first (closed `callTgt % 4 = 0`), then `_of_targetAlign`
      let alignVenProp ← mkEq (← mkAppM ``HMod.hMod
        #[mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) callTgt, mkNatLit 4]) (mkNatLit 0)
      if let some hVenAlign ← (try some <$> closeStepSideProp `halign alignVenProp catch _ => Pure.pure none) then
        return some (mkAppN (mkConst ``ObjLink.veneerLoaded_abiCallOk)
          #[onExit, callTgt, entry0Inst, ctxFull, ctxPers, spec, flavor, hVen, hx16, hokCur, hVenAlign])
      let alignTgtProp ← mkEq (← mkAppM ``HMod.hMod
        #[mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) entry0Inst, mkNatLit 4]) (mkNatLit 0)
      if let some hTgtAlign ← (try some <$> closeStepSideProp `htarget_align alignTgtProp catch _ => Pure.pure none) then
        return some (mkAppN (mkConst ``ObjLink.veneerLoaded_abiCallOk_of_targetAlign)
          #[onExit, callTgt, entry0Inst, ctxFull, ctxPers, spec, flavor, hVen, hx16, hTgtAlign, hokCur])
    restoreState saved
    return none
  catch _ =>
    restoreState saved
    return none

/-- Split a flattened `SepProp` atom array into `(pureProps, spatialAtoms)`. -/
def splitPureAndSpatialAtoms (atoms : Array Expr) : Array Expr × Array Expr := Id.run do
  let mut pures : Array Expr := #[]
  let mut spats : Array Expr := #[]
  for a in atoms do
    let c := a.cleanupAnnotations
    if c.isAppOfArity ``Carbon.pure 1 || c.isAppOfArity ``pure 1 then
      pures := pures.push (c.getArg! 0)
    else
      spats := spats.push a
  return (pures, spats)

def isPureSepAtom (a : Expr) : Bool :=
  let c := a.cleanupAnnotations
  c.isAppOfArity ``Carbon.pure 1 || c.isAppOfArity ``pure 1

partial def splitConjPropsAux (p : Expr) (acc : Array Expr) : Array Expr :=
  let c := p.cleanupAnnotations
  if c.isAppOfArity ``And 2 then
    splitConjPropsAux (c.getArg! 1) (splitConjPropsAux (c.getArg! 0) acc)
  else
    acc.push p

def splitConjProps (props : Array Expr) : Array Expr := Id.run do
  let mut out : Array Expr := #[]
  for p in props do
    out := splitConjPropsAux p out
  return out

def normNatLenExpr (lenExpr : Expr) : MetaM Expr := do
  let (s1, _) ← simpValExpr lenExpr
  let c := s1.cleanupAnnotations
  if c.isAppOfArity ``BitVec.toNat 2 && SepTacImpl.asNatLitVal? (c.getArg! 0) == some 64 then
    let bvArg := (c.getArg! 1).cleanupAnnotations
    if let some nArg := SepTacImpl.asBv64OfNatArg? bvArg then
      if (← proveNatSideProp? (SepTacImpl.mkNatEqExpr s1 nArg)).isSome then
        return nArg
    if let some (lhsBv, rhsBv) := asBv64Sub? bvArg then
      let candA := (SepTacImpl.asBv64OfNatArg? lhsBv).getD
        (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) lhsBv)
      let candB := (SepTacImpl.asBv64OfNatArg? rhsBv).getD
        (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) rhsBv)
      let (subCand, _) := SepTacImpl.mkNatSubFold candA candB
      if (← proveNatSideProp? (SepTacImpl.mkNatEqExpr s1 subCand)).isSome then
        return subCand
  return s1

def inferMVarSliceLen? (bsExpr : Expr) (flatPures : Array Expr) : MetaM (Option Expr) := do
  let bsExpr := (← instantiateMVars bsExpr).cleanupAnnotations
  if !SepTacImpl.isBareMVar bsExpr then
    return none
  let isBsLen (e : Expr) : MetaM Bool := do
    let ec := (← instantiateMVars e).cleanupAnnotations
    return ec.isAppOfArity ``List.length 2 &&
      (← instantiateMVars (ec.getArg! 1)).cleanupAnnotations == bsExpr
  let isBvBsLen (e : Expr) : MetaM Bool := do
    if let some k := SepTacImpl.asBv64OfNatArg? (← instantiateMVars e) then
      isBsLen k
    else
      Pure.pure false
  for p0 in flatPures do
    let p := (← instantiateMVars p0).cleanupAnnotations
    if p.isAppOfArity ``Eq 3 then
      let eqTy := (p.getArg! 0).cleanupAnnotations
      let lhs := p.getArg! 1
      let rhs := p.getArg! 2
      if eqTy.isConstOf ``Nat then
        if (← isBsLen lhs) && !(← instantiateMVars rhs).hasMVar then
          return some (← normNatLenExpr rhs)
        if (← isBsLen rhs) && !(← instantiateMVars lhs).hasMVar then
          return some (← normNatLenExpr lhs)
      else if eqTy == bv64Type then
        if (← isBvBsLen lhs) && !(← instantiateMVars rhs).hasMVar then
          let raw := (SepTacImpl.asBv64OfNatArg? rhs).getD
            (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) rhs)
          return some (← normNatLenExpr raw)
        if (← isBvBsLen rhs) && !(← instantiateMVars lhs).hasMVar then
          let raw := (SepTacImpl.asBv64OfNatArg? lhs).getD
            (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) lhs)
          return some (← normNatLenExpr raw)
  return none

def decomposeCallRelOffset? (baseL addrR : Expr) : MetaM (Option (Expr × Bool × Expr)) := do
  if let some res ← SepTacImpl.decomposeRelOffset? baseL addrR then
    return some res
  let baseL ← instantiateMVars baseL
  let addrR ← instantiateMVars addrR
  if SepTacImpl.isBareMVar baseL || SepTacImpl.isBareMVar addrR ||
     baseL.hasMVar || addrR.hasMVar then
    return none
  if (← isDefEqAddrRoot addrR baseL) then
    let h ← mkExpectedTypeHint (mkApp (mkConst ``bv64_rfl) baseL) (← mkEq baseL addrR)
    return some (mkNatLit 0, true, h)
  if let some (lhs, rhs) := SepTacImpl.asBv64Add? addrR then
    if !lhs.hasMVar && (← isDefEqAddrRoot lhs baseL) then
      let hb ← mkExpectedTypeHint (mkApp (mkConst ``bv64_rfl) baseL) (← mkEq baseL lhs)
      let (off, hOff) :=
        if let some kArg := SepTacImpl.asBv64OfNatArg? rhs then
          (kArg, mkApp6 (mkConst ``bv64_add_ofNat_congr) baseL lhs addrR kArg hb
            (mkApp (mkConst ``bv64_rfl) addrR))
        else
          (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) rhs,
           mkApp4 (mkConst ``bv64_add_ofNat_toNat) baseL lhs rhs hb)
      if SepTacImpl.asNatLitVal? off == some 0 then
        return some (mkNatLit 0, true, mkApp3 (mkConst ``bv64_eq_add_zero) baseL addrR hOff)
      else
        return some (off, false, hOff)
  return none

inductive CarvedPtsToKind where
  | prefixSlice (len sufAddr hsuf : Expr)
  | suffixSlice (off : Expr)
  | midSlice (off len sufOff sufAddr hsufOff hsuf : Expr)
  deriving Inhabited

structure CarvedPtsToInfo where
  baseL : Expr
  addrR : Expr
  dqL : Expr
  fullBs : Expr
  kind : CarvedPtsToKind
  hAddrEq : Expr
  hBnd : Expr
  heqP : Expr
  deriving Inhabited

def tryCarveCallPtsToFromAtom? (p q : Expr) (reqLen? : Option Expr) (isLin : Bool) :
    MetaM (Option (Expr × Array Expr × Expr × Option CarvedPtsToInfo)) := do
  let some (baseL, dqL0, fullBs) := SepTacImpl.asPtsTo? p | return none
  let some (addrR0, dqR0, bsR0) := SepTacImpl.asPtsTo? q | return none
  let sTop ← saveState
  let dqLInst ← instantiateMVars dqL0
  let dqRInst ← instantiateMVars dqR0
  let dqOk ←
    if !SepTacImpl.isBareMVar dqLInst && SepTacImpl.isBareMVar dqRInst then
      isDefEq dqLInst dqRInst
    else
      SepTacImpl.matchSubexprControlled dqLInst dqRInst
  unless dqOk do
    restoreState sTop
    return none
  let dqL ← instantiateMVars dqL0
  let addrR ← instantiateMVars addrR0
  let bsR ← instantiateMVars bsR0
  let some (offExpr, offIsZero, hAddrEq) ← decomposeCallRelOffset? baseL addrR | do
    restoreState sTop
    return none
  let ptsL := mkApp3 (mkConst ``ptsTo) baseL dqL fullBs
  let heqP ← mkExpectedTypeHint (mkApp (mkConst ``sepProp_rfl) ptsL) (← mkEq p ptsL)
  let hdq := mkApp (mkConst ``dfrac_rfl) dqL
  let fullLen := SepTacImpl.mkByteListLen fullBs
  let mut carved? : Option (Expr × Array Expr × Expr × CarvedPtsToKind × Expr) := none
  if offIsZero then
    let candLens :=
      if SepTacImpl.isBareMVar bsR then
        match reqLen? with | some rl => #[rl] | none => #[]
      else SepTacImpl.candidateSliceLengths q bsR
    for lenExpr in candLens do
      if carved?.isNone then
        if (← proveNatSideProp? (SepTacImpl.mkNatEqExpr lenExpr fullLen)).isNone then
          if let some hle ← proveNatSideProp? (SepTacImpl.mkNatLeExpr lenExpr fullLen) then
            let takeBs := SepTacImpl.mkByteListTake lenExpr fullBs
            let hbs? ←
              if SepTacImpl.isBareMVar bsR then
                if (← isDefEq bsR takeBs) then
                  Pure.pure (some (mkApp (mkConst ``byteList_rfl) takeBs))
                else Pure.pure none
              else proveNatSideProp? (SepTacImpl.mkByteListEqExpr takeBs bsR)
            if let some hbs := hbs? then
              let bsRI ← instantiateMVars bsR
              let (sufAddr, hsuf) := SepTacImpl.mkSufAddrProof baseL lenExpr
              let r1 := mkApp3 (mkConst ``ptsTo) sufAddr dqL (SepTacImpl.mkByteListDrop lenExpr fullBs)
              let prf := mkAppN (mkConst ``ptsTo_carve_prefix)
                #[baseL, addrR, sufAddr, dqL, dqL, fullBs, bsRI, lenExpr, p, heqP, hAddrEq, hdq, hsuf, hle, hbs]
              carved? := some (bsRI, #[r1], prf, .prefixSlice lenExpr sufAddr hsuf, hle)
  else
    -- 1. Try suffix slice `[off, fullBs.length)`
    if SepTacImpl.isBareMVar bsR then
      let wantSuf ← match reqLen? with
        | none => Pure.pure true
        | some rl => Pure.pure (← proveNatSideProp?
            (SepTacImpl.mkNatEqExpr (SepTacImpl.mkNatAddExpr offExpr rl) fullLen)).isSome
      if wantSuf then
        if let some hle ← proveNatSideProp? (SepTacImpl.mkNatLeExpr offExpr fullLen) then
          let dropBs := SepTacImpl.mkByteListDrop offExpr fullBs
          if (← isDefEq bsR dropBs) then
            let hbs := mkApp (mkConst ``byteList_rfl) dropBs
            let r1 := mkApp3 (mkConst ``ptsTo) baseL dqL (SepTacImpl.mkByteListTake offExpr fullBs)
            let prf := mkAppN (mkConst ``ptsTo_carve_suffix)
              #[baseL, addrR, dqL, dqL, fullBs, dropBs, offExpr, p, heqP, hAddrEq, hdq, hle, hbs]
            carved? := some (dropBs, #[r1], prf, .suffixSlice offExpr, hle)
    else if let some hle ← proveNatSideProp? (SepTacImpl.mkNatLeExpr offExpr fullLen) then
      if let some hbs ← proveNatSideProp? (SepTacImpl.mkByteListEqExpr (SepTacImpl.mkByteListDrop offExpr fullBs) bsR) then
        let r1 := mkApp3 (mkConst ``ptsTo) baseL dqL (SepTacImpl.mkByteListTake offExpr fullBs)
        let prf := mkAppN (mkConst ``ptsTo_carve_suffix)
          #[baseL, addrR, dqL, dqL, fullBs, bsR, offExpr, p, heqP, hAddrEq, hdq, hle, hbs]
        carved? := some (bsR, #[r1], prf, .suffixSlice offExpr, hle)
      else
        for lenExpr in SepTacImpl.candidateSliceLengths q bsR do
          if carved?.isNone then
            if let some heqEnd ← proveNatSideProp?
                (SepTacImpl.mkNatEqExpr (SepTacImpl.mkNatAddExpr offExpr lenExpr) fullLen) then
              let sliceBs := SepTacImpl.mkByteListTake lenExpr (SepTacImpl.mkByteListDrop offExpr fullBs)
              if let some hbs0 ← proveNatSideProp? (SepTacImpl.mkByteListEqExpr sliceBs bsR) then
                let hbs := mkApp7 (mkConst ``drop_eq_drop_take_of_eq [Level.zero])
                  bv8Type fullBs bsR offExpr lenExpr heqEnd hbs0
                let r1 := mkApp3 (mkConst ``ptsTo) baseL dqL (SepTacImpl.mkByteListTake offExpr fullBs)
                let prf := mkAppN (mkConst ``ptsTo_carve_suffix)
                  #[baseL, addrR, dqL, dqL, fullBs, bsR, offExpr, p, heqP, hAddrEq, hdq, hle, hbs]
                carved? := some (bsR, #[r1], prf, .suffixSlice offExpr, hle)

    -- 2. Try middle slice `[off, off + len)`
    if carved?.isNone then
      let candLens :=
        if SepTacImpl.isBareMVar bsR then
          match reqLen? with | some rl => #[rl] | none => #[]
        else SepTacImpl.candidateSliceLengths q bsR
      for lenExpr in candLens do
        if carved?.isNone then
          let (sufOff, hsufOff) := SepTacImpl.mkNatAddFold offExpr lenExpr
          if let some hle ← proveNatSideProp? (SepTacImpl.mkNatLeExpr sufOff fullLen) then
            let midBs := SepTacImpl.mkByteListTake lenExpr (SepTacImpl.mkByteListDrop offExpr fullBs)
            let hbs? ←
              if SepTacImpl.isBareMVar bsR then
                if (← isDefEq bsR midBs) then
                  Pure.pure (some (mkApp (mkConst ``byteList_rfl) midBs))
                else Pure.pure none
              else proveNatSideProp? (SepTacImpl.mkByteListEqExpr midBs bsR)
            if let some hbs := hbs? then
              let bsRI ← instantiateMVars bsR
              let (sufAddr, hsuf) := SepTacImpl.mkSufAddrProof baseL sufOff
              let r1 := mkApp3 (mkConst ``ptsTo) baseL dqL (SepTacImpl.mkByteListTake offExpr fullBs)
              let r2 := mkApp3 (mkConst ``ptsTo) sufAddr dqL (SepTacImpl.mkByteListDrop sufOff fullBs)
              let prf := mkAppN (mkConst ``ptsTo_carve_mid)
                #[baseL, addrR, sufAddr, dqL, dqL, fullBs, bsRI, offExpr, lenExpr, sufOff, p,
                  heqP, hAddrEq, hdq, hsufOff, hsuf, hle, hbs]
              carved? := some (bsRI, #[r1, r2], prf,
                .midSlice offExpr lenExpr sufOff sufAddr hsufOff hsuf, hle)
  let some (bsRI, leftovers0, plainPrf, kind, hBnd) := carved? | do
    restoreState sTop
    return none
  let qInst ← instantiateMVars q
  let midRaw := mkApp3 (mkConst ``ptsTo) addrR dqL bsRI
  let heqQ ← mkExpectedTypeHint (mkApp (mkConst ``sepProp_rfl) midRaw) (← mkEq midRaw qInst)
  if isLin then
    let matchedPrf :=
      if leftovers0.size == 1 then
        mkApp6 (mkConst ``carve_match_head_1) p midRaw qInst leftovers0[0]! plainPrf heqQ
      else
        mkApp7 (mkConst ``carve_match_head_2)
          p midRaw qInst leftovers0[0]! leftovers0[1]! plainPrf heqQ
    return some (qInst, leftovers0, matchedPrf,
      some { baseL, addrR, dqL, fullBs, kind, hAddrEq, hBnd, heqP })
  else
    let singlePrf :=
      if leftovers0.size == 1 then
        let m1 := mkApp6 (mkConst ``carve_match_head_1) p midRaw qInst leftovers0[0]! plainPrf heqQ
        mkApp4 (mkConst ``carve_drop_rem_1) p qInst leftovers0[0]! m1
      else
        let m2 := mkApp7 (mkConst ``carve_match_head_2)
          p midRaw qInst leftovers0[0]! leftovers0[1]! plainPrf heqQ
        mkApp5 (mkConst ``carve_drop_rem_2) p qInst leftovers0[0]! leftovers0[1]! m2
    return some (qInst, #[], singlePrf, none)

def applyEqStepOnTail (tail aPat bPat rulePrf : Expr) : MetaM (Option (Expr × Expr)) := do
  let s ← saveState
  try
    let pull ← pullAtomsToFront tail aPat false
    let frameExprI ← instantiateMVars pull.frameExpr
    let pullPrfI ← instantiateMVars pull.eqProof
    let newFlat ← flattenSepConj (mkApp2 (mkConst ``sepConj) bPat frameExprI)
    let (dstExpr, hUn) := unflattenSepBig newFlat.atoms
    let newBig := mkApp (mkConst ``sepBig) newFlat.listExpr
    let hStep := mkApp10 (mkConst ``rw_eq_step)
      tail aPat bPat frameExprI newBig dstExpr pullPrfI rulePrf newFlat.eqProof hUn
    return some (dstExpr, hStep)
  catch _ =>
    restoreState s
    return none

def remergePostCallTail (tail0 : Expr) (carvedPtsTo : Array (CarvedPtsToInfo × FVarId))
    (didCarveUninit : Bool) : MetaM (Expr × Option Expr) := do
  let mut tailCur := tail0
  let mut hEq? : Option Expr := none
  let chainTailEq (hPrev? : Option Expr) (hStep : Expr) : MetaM (Option Expr) := do
    match hPrev? with
    | none => Pure.pure (some hStep)
    | some hp => some <$> mkEqTrans hp hStep
  let mut rIdx := carvedPtsTo.size
  while rIdx > 0 do
    rIdx := rIdx - 1
    let (rec, h64Fv) := carvedPtsTo[rIdx]!
    let h64Expr := mkFVar h64Fv
    let flatT ← flattenSepConj tailCur
    let mut midFound? : Option Expr := none
    for cand in flatT.atoms do
      if midFound?.isNone then
        if let some (cAddr, cDq, cBs) := SepTacImpl.asPtsTo? cand then
          if !cAddr.hasMVar && !cDq.hasMVar then
            let s ← saveState
            let okDq ← SepTacImpl.matchSubexprControlled cDq rec.dqL
            restoreState s
            if okDq then
              if let some (_, true, _) ← decomposeCallRelOffset? rec.addrR cAddr then
                midFound? := some cBs
    if let some newMid := midFound? then
      match rec.kind with
      | .prefixSlice lenExpr sufAddr hsuf =>
        if let some hlen ← proveNatSideProp?
            (SepTacImpl.mkNatEqExpr (SepTacImpl.mkByteListLen newMid) lenExpr) then
          let (outBs, hout) ←
            if let some hmid ← proveNatSideProp?
                (SepTacImpl.mkByteListEqExpr newMid (SepTacImpl.mkByteListTake lenExpr rec.fullBs)) then
              Pure.pure (rec.fullBs,
                mkApp4 (mkConst ``remerge_unchanged_prefix) rec.fullBs newMid lenExpr hmid)
            else
              simpValExpr (← mkAppM ``HAppend.hAppend
                #[newMid, SepTacImpl.mkByteListDrop lenExpr rec.fullBs])
          let aPat := mkApp2 (mkConst ``sepConj)
            (mkApp3 (mkConst ``ptsTo) rec.addrR rec.dqL newMid)
            (mkApp3 (mkConst ``ptsTo) sufAddr rec.dqL (SepTacImpl.mkByteListDrop lenExpr rec.fullBs))
          let bPat := mkApp3 (mkConst ``ptsTo) rec.baseL rec.dqL outBs
          let rulePrf := mkAppN (mkConst ``ptsTo_remerge_prefix_addr_eq)
            #[rec.baseL, rec.addrR, sufAddr, rec.dqL, rec.fullBs, newMid, outBs, lenExpr,
              rec.hBnd, h64Expr, rec.hAddrEq, hsuf, hlen, hout]
          if let some (nextT, hStep) ← applyEqStepOnTail tailCur aPat bPat rulePrf then
            hEq? ← chainTailEq hEq? hStep
            tailCur := nextT
      | .suffixSlice offExpr =>
        let remLen := SepTacImpl.mkNatSubExpr (SepTacImpl.mkByteListLen rec.fullBs) offExpr
        if let some hlen ← proveNatSideProp?
            (SepTacImpl.mkNatEqExpr (SepTacImpl.mkByteListLen newMid) remLen) then
          let (outBs, hout) ←
            if let some hmid ← proveNatSideProp?
                (SepTacImpl.mkByteListEqExpr newMid (SepTacImpl.mkByteListDrop offExpr rec.fullBs)) then
              Pure.pure (rec.fullBs,
                mkApp4 (mkConst ``remerge_unchanged_suffix) rec.fullBs newMid offExpr hmid)
            else
              simpValExpr (← mkAppM ``HAppend.hAppend
                #[SepTacImpl.mkByteListTake offExpr rec.fullBs, newMid])
          let aPat := mkApp2 (mkConst ``sepConj)
            (mkApp3 (mkConst ``ptsTo) rec.baseL rec.dqL (SepTacImpl.mkByteListTake offExpr rec.fullBs))
            (mkApp3 (mkConst ``ptsTo) rec.addrR rec.dqL newMid)
          let bPat := mkApp3 (mkConst ``ptsTo) rec.baseL rec.dqL outBs
          let rulePrf := mkAppN (mkConst ``ptsTo_remerge_suffix_eq)
            #[rec.baseL, rec.addrR, rec.dqL, rec.fullBs, newMid, outBs, offExpr,
              rec.hBnd, h64Expr, rec.hAddrEq, hlen, hout]
          if let some (nextT, hStep) ← applyEqStepOnTail tailCur aPat bPat rulePrf then
            hEq? ← chainTailEq hEq? hStep
            tailCur := nextT
      | .midSlice offExpr lenExpr sufOff sufAddr hsufOff hsuf =>
        if let some hlen ← proveNatSideProp?
            (SepTacImpl.mkNatEqExpr (SepTacImpl.mkByteListLen newMid) lenExpr) then
          let origMid := SepTacImpl.mkByteListTake lenExpr (SepTacImpl.mkByteListDrop offExpr rec.fullBs)
          let (outBs, hout) ←
            if let some hmid ← proveNatSideProp? (SepTacImpl.mkByteListEqExpr newMid origMid) then
              Pure.pure (rec.fullBs,
                mkApp7 (mkConst ``remerge_unchanged_mid)
                  rec.fullBs newMid offExpr lenExpr sufOff hsufOff hmid)
            else
              let pfx := SepTacImpl.mkByteListTake offExpr rec.fullBs
              let sfx := SepTacImpl.mkByteListDrop sufOff rec.fullBs
              simpValExpr (← mkAppM ``HAppend.hAppend #[← mkAppM ``HAppend.hAppend #[pfx, newMid], sfx])
          let aPat := mkApp2 (mkConst ``sepConj)
            (mkApp3 (mkConst ``ptsTo) rec.baseL rec.dqL (SepTacImpl.mkByteListTake offExpr rec.fullBs))
            (mkApp2 (mkConst ``sepConj)
              (mkApp3 (mkConst ``ptsTo) rec.addrR rec.dqL newMid)
              (mkApp3 (mkConst ``ptsTo) sufAddr rec.dqL (SepTacImpl.mkByteListDrop sufOff rec.fullBs)))
          let bPat := mkApp3 (mkConst ``ptsTo) rec.baseL rec.dqL outBs
          let rulePrf := mkAppN (mkConst ``ptsTo_remerge_mid_suf_eq)
            #[rec.baseL, rec.addrR, sufAddr, rec.dqL, rec.fullBs, newMid, outBs, offExpr, lenExpr,
              sufOff, rec.hBnd, h64Expr, hsufOff, rec.hAddrEq, hsuf, hlen, hout]
          if let some (nextT, hStep) ← applyEqStepOnTail tailCur aPat bPat rulePrf then
            hEq? ← chainTailEq hEq? hStep
            tailCur := nextT
  if didCarveUninit then
    let mut iter := 0
    let mut progress := true
    while progress && iter < 8 do
      iter := iter + 1
      progress := false
      let flatU ← flattenSepConj tailCur
      for i in [0 : flatU.atoms.size] do
        if !progress then
          let ci := flatU.atoms[i]!.cleanupAnnotations
          if ci.isAppOfArity ``ptsToUninit 2 then
            let a1 := ci.getArg! 0
            let m := ci.getArg! 1
            for j in [0 : flatU.atoms.size] do
              if !progress && i != j then
                let cj := flatU.atoms[j]!.cleanupAnnotations
                if cj.isAppOfArity ``ptsToUninit 2 then
                  let a2 := cj.getArg! 0
                  let n := cj.getArg! 1
                  if let some (off, false, hAddr) ← decomposeCallRelOffset? a1 a2 then
                    if let some hmEq ← proveNatSideProp? (SepTacImpl.mkNatEqExpr m off) then
                      let (outCap, hSum) := SepTacImpl.mkNatAddFold m n
                      if let some h64Sum ← proveNatSideProp?
                          (SepTacImpl.mkNatLeExpr outCap (mkNatLit (2 ^ 64))) then
                        let hAddrM ←
                          if off == m then Pure.pure hAddr
                          else
                            let fnOff ← withLocalDeclD `_off (mkConst ``Nat) fun z => do
                              mkLambdaFVars #[z]
                                (← mkEq (SepTacImpl.mkBv64AddExpr a1 (SepTacImpl.mkBv64OfNat z)) a2)
                            mkEqMP (← mkCongrArg fnOff (← mkEqSymm hmEq)) hAddr
                        let aPat := mkApp2 (mkConst ``sepConj) flatU.atoms[i]! flatU.atoms[j]!
                        let bPat := mkApp2 (mkConst ``ptsToUninit) a1 outCap
                        let rulePrf := mkApp8 (mkConst ``ptsToUninit_remerge_eq)
                          a1 a2 m n outCap h64Sum hAddrM hSum
                        if let some (nextT, hStep) ← applyEqStepOnTail tailCur aPat bPat rulePrf then
                          hEq? ← chainTailEq hEq? hStep
                          tailCur := nextT
                          progress := true
  return (tailCur, hEq?)

structure CallPreMatchResult where
  frameExpr : Expr
  curP : Expr
  hCurPEntails : Expr
  carvedPtsTo : Array (CarvedPtsToInfo × Expr)
  uninitExtract64s : Array Expr
  tempPersAtoms : Array Expr
  deriving Inhabited

def matchAndCarveCallSpatialPre (P ctxFull : Expr) (persAtoms linPoolAtoms : Array Expr)
    (purePreReqs spatPreAtoms : Array Expr) : MetaM CallPreMatchResult := do
  let flatPures := splitConjProps purePreReqs
  let mut curLinAtoms := linPoolAtoms
  let mut curP := P
  let mut hCurPEntails := mkApp (mkConst ``Entails.rfl) P
  let mut carvedPtsTo : Array (CarvedPtsToInfo × Expr) := #[]
  let mut uninitExtract64s : Array Expr := #[]
  let mut tempPersAtoms : Array Expr := #[]
  for q0 in spatPreAtoms do
    let q ← instantiateMVars q0
    let qc := q.cleanupAnnotations
    let isTrivial := qc.isConstOf ``emp ||
      (qc.isAppOfArity ``Carbon.pure 1 && (qc.getArg! 0).cleanupAnnotations.isConstOf ``True)
    if !isTrivial then
      let ptsReqLen? ←
        match SepTacImpl.asPtsTo? q with
        | some (_, _, subBs) =>
          if SepTacImpl.isBareMVar subBs then inferMVarSliceLen? subBs flatPures
          else Pure.pure none
        | none => Pure.pure none
      let allowsWholeMatch (candAtom : Expr) : MetaM Bool := do
        if let some reqLen := ptsReqLen? then
          if let some (_, _, fullBs) := SepTacImpl.asPtsTo? candAtom then
            return (← proveNatSideProp?
              (SepTacImpl.mkNatEqExpr reqLen (SepTacImpl.mkByteListLen fullBs))).isSome
        return true
      let mut matched := false
      -- 1. Linear exact match, then structured mvar unification
      for i in [0 : curLinAtoms.size] do
        if !matched then
          if (← allowsWholeMatch curLinAtoms[i]!) then
            if (← SepTacImpl.matchAtomsNoMVar curLinAtoms[i]! q) then
              curLinAtoms := curLinAtoms.eraseIdx! i
              matched := true
              break
      if !matched then
        for i in [0 : curLinAtoms.size] do
          if !matched then
            if (← allowsWholeMatch curLinAtoms[i]!) then
              if (← SepTacImpl.tryUnifyStructuredAtoms curLinAtoms[i]! q) then
                curLinAtoms := curLinAtoms.eraseIdx! i
                matched := true
                break
      -- 2. Persistent exact match / structured mvar unification (duplicated, leaving `curLinAtoms` untouched)
      if !matched then
        for i in [0 : persAtoms.size] do
          if !matched then
            if (← allowsWholeMatch persAtoms[i]!) then
              if (← SepTacImpl.matchAtomsNoMVar persAtoms[i]! q) then
                matched := true
                break
      if !matched then
        for i in [0 : persAtoms.size] do
          if !matched then
            if (← allowsWholeMatch persAtoms[i]!) then
              if (← SepTacImpl.tryUnifyStructuredAtoms persAtoms[i]! q) then
                matched := true
                break
      -- 3. Sub-slice carving (`ptsTo`, persistent `ptsTo` / `RODataAtomLoaded`, `ptsToUninit`)
      if !matched && (SepTacImpl.asPtsTo? q).isSome then
        for i in [0 : curLinAtoms.size] do
          if !matched then
            if let some (qInst, leftovers, hCarve, some info) ←
                tryCarveCallPtsToFromAtom? curLinAtoms[i]! q ptsReqLen? true then
              let pAtom := curLinAtoms[i]!
              let outBundle :=
                if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) qInst leftovers[0]!
                else mkApp2 (mkConst ``sepConj) qInst
                  (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
              let pull ← pullAtomsToFront curP pAtom false
              let pulledConj := mkApp2 (mkConst ``sepConj) pAtom pull.frameExpr
              let hToPull := mkApp5 (mkConst ``Entails.trans) P curP pulledConj hCurPEntails
                (mkApp3 (mkConst ``Entails.of_eq) curP pulledConj pull.eqProof)
              let hExt64 := mkApp8 (mkConst ``extract_ptsTo_len64_of_pull)
                P pAtom pull.frameExpr info.baseL info.dqL info.fullBs hToPull info.heqP
              let newFlat ← flattenSepConj (mkApp2 (mkConst ``sepConj) outBundle pull.frameExpr)
              let (nextP, hUn) := unflattenSepBig newFlat.atoms
              let newBig := mkApp (mkConst ``sepBig) newFlat.listExpr
              let hStep := mkApp10 (mkConst ``rw_entails_step)
                curP pAtom outBundle pull.frameExpr newBig nextP
                pull.eqProof hCarve newFlat.eqProof hUn
              hCurPEntails := mkApp5 (mkConst ``Entails.trans) P curP nextP hCurPEntails hStep
              curP := nextP
              curLinAtoms := (curLinAtoms.extract 0 i) ++ leftovers ++
                (curLinAtoms.extract (i + 1) curLinAtoms.size)
              carvedPtsTo := carvedPtsTo.push (info, hExt64)
              matched := true
              break

        if !matched then
          for i in [0 : persAtoms.size] do
            if !matched then
              if let some (qInst, _, hCarve, _) ←
                  tryCarveCallPtsToFromAtom? persAtoms[i]! q ptsReqLen? false then
                let pAtom := persAtoms[i]!
                let pull ← pullAtomsToFront curP pAtom false
                let persInst ← synthInstOrSepPers (mkApp (mkConst ``SepPersistent) pAtom)
                let nextP := mkApp2 (mkConst ``sepConj) qInst curP
                let hStep := mkApp7 (mkConst ``entails_add_from_pers)
                  curP pAtom qInst pull.frameExpr persInst pull.eqProof hCarve
                hCurPEntails := mkApp5 (mkConst ``Entails.trans) P curP nextP hCurPEntails hStep
                curP := nextP
                tempPersAtoms := tempPersAtoms.push qInst
                matched := true
                break
        if !matched then
          let (qAddr, _, _) := (SepTacImpl.asPtsTo? q).get!
          let roCands ← collectRoDataAtoms ctxFull
          for (roAtom, pl) in roCands do
            if !matched && !roAtom.hasMVar then
              let baseAddr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) pl
                (mkApp (mkConst ``ObjLink.ObjDataAtom.id) roAtom)
              let addrCouldMatch ←
                if !qAddr.hasMVar && !baseAddr.hasMVar then
                  Option.isSome <$> matchAddrOffset? qAddr baseAddr
                else
                  Pure.pure true
              if addrCouldMatch then
                let relocsExpr := mkApp (mkConst ``ObjLink.ObjDataAtom.relocs) roAtom
                let nilReloc := mkApp (mkConst ``List.nil [Level.zero]) (mkConst ``ObjLink.RelocSite)
                if (← withTransparency .all <| isDefEq relocsExpr nilReloc) then
                  let bsExpr := mkApp (mkConst ``ObjLink.ObjDataAtom.bytes) roAtom
                  let ptsAtom := mkApp3 (mkConst ``ptsTo) baseAddr (mkConst ``Dfrac.discarded) bsExpr
                  let sRo ← saveState
                  let qMatch? ← (do
                    if (← allowsWholeMatch ptsAtom) then
                      let s ← saveState
                      if (← SepTacImpl.tryUnifyStructuredAtoms ptsAtom q) then
                        let qI ← instantiateMVars q
                        let heqQ ← mkExpectedTypeHint (mkApp (mkConst ``sepProp_rfl) ptsAtom)
                          (← mkEq ptsAtom qI)
                        return some (qI, mkApp3 (mkConst ``Entails.of_eq) ptsAtom qI heqQ)
                      restoreState s
                    if let some (qI, _, hCarve, _) ←
                        tryCarveCallPtsToFromAtom? ptsAtom q ptsReqLen? false then
                      return some (qI, hCarve)
                    return none)
                  if let some (qInst, hPtsToQ) := qMatch? then
                    let szExpr := mkApp (mkConst ``ObjLink.ObjDataAtom.size) roAtom
                    let lenEqProp ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bsExpr) szExpr
                    let roProp := mkApp2 (mkConst ``ObjLink.RODataAtomLoaded) roAtom pl
                    if let some hLen ← (try some <$> closeStepSideProp `hlen lenEqProp catch _ => Pure.pure none) then
                      if let some hRo ← proveCtxEntails? ctxFull roProp then
                        let hNoRel := mkApp2 (mkConst ``Eq.refl [Level.one])
                          (mkApp (mkConst ``List [Level.zero]) (mkConst ``ObjLink.RelocSite)) nilReloc
                        let hImpRo := mkApp4 (mkConst ``ObjLink.roDataAtomLoaded_noRelocs) roAtom pl hNoRel hLen
                        let hCtxToPts := mkApp5 (mkConst ``Entails.trans) ctxFull roProp ptsAtom hRo hImpRo
                        let hCtxToQ := mkApp5 (mkConst ``Entails.trans) ctxFull ptsAtom qInst hCtxToPts hPtsToQ
                        let pull ← pullAtomsToFront curP ctxFull false
                        let persInst ← synthInstOrSepPers (mkApp (mkConst ``SepPersistent) ctxFull)
                        let nextP := mkApp2 (mkConst ``sepConj) qInst curP
                        let hStep := mkApp7 (mkConst ``entails_add_from_pers)
                          curP ctxFull qInst pull.frameExpr persInst pull.eqProof hCtxToQ
                        hCurPEntails := mkApp5 (mkConst ``Entails.trans) P curP nextP hCurPEntails hStep
                        curP := nextP
                        tempPersAtoms := tempPersAtoms.push qInst
                        matched := true
                        break
                    restoreState sRo
      if !matched && qc.isAppOfArity ``ptsToUninit 2 then
        for i in [0 : curLinAtoms.size] do
          if !matched then
            let pAtom := curLinAtoms[i]!
            let pc := pAtom.cleanupAnnotations
            if pc.isAppOfArity ``ptsToUninit 2 then
              if let some (qInst, leftovers, hCarve, _) ←
                  SepTacImpl.tryCarvePtsToUninitAtom? false pAtom q then
                let baseL := pc.getArg! 0
                let capL := pc.getArg! 1
                let outBundle :=
                  if leftovers.isEmpty then qInst
                  else if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) qInst leftovers[0]!
                  else mkApp2 (mkConst ``sepConj) qInst
                    (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
                let pull ← pullAtomsToFront curP pAtom false
                let pulledConj := mkApp2 (mkConst ``sepConj) pAtom pull.frameExpr
                let hToPull := mkApp5 (mkConst ``Entails.trans) P curP pulledConj hCurPEntails
                  (mkApp3 (mkConst ``Entails.of_eq) curP pulledConj pull.eqProof)
                let uExpr := mkApp2 (mkConst ``ptsToUninit) baseL capL
                let heqU ← mkExpectedTypeHint (mkApp (mkConst ``sepProp_rfl) uExpr) (← mkEq pAtom uExpr)
                let hExt64 := mkApp7 (mkConst ``extract_ptsToUninit_len64_of_pull)
                  P pAtom pull.frameExpr baseL capL hToPull heqU
                let newFlat ← flattenSepConj (mkApp2 (mkConst ``sepConj) outBundle pull.frameExpr)
                let (nextP, hUn) := unflattenSepBig newFlat.atoms
                let newBig := mkApp (mkConst ``sepBig) newFlat.listExpr
                let hStep := mkApp10 (mkConst ``rw_entails_step)
                  curP pAtom outBundle pull.frameExpr newBig nextP
                  pull.eqProof hCarve newFlat.eqProof hUn
                hCurPEntails := mkApp5 (mkConst ``Entails.trans) P curP nextP hCurPEntails hStep
                curP := nextP
                curLinAtoms := (curLinAtoms.extract 0 i) ++ leftovers ++
                  (curLinAtoms.extract (i + 1) curLinAtoms.size)
                if !leftovers.isEmpty then
                  uninitExtract64s := uninitExtract64s.push hExt64
                matched := true
                break
      -- 4. Fallback: Rust spatial-carving & multi-chunk coalescing planner (`bv-smt --plan-spatial`)
      if !matched && Carbon.SpatialPlanner.proofLib.sep.useSpatialPlanner.get (← getOptions) then
        let customTags ← IO.mkRef (#[] : Array (Expr × String))
        let tgtInfo? ← (do
          if let some (addrR, dqR, bsR) := SepTacImpl.asPtsTo? q then
            if !addrR.hasExprMVar then
              let lenR? :=
                if SepTacImpl.isBareMVar bsR then ptsReqLen?
                else some ((SepTacImpl.candidateSliceLengths q bsR).getD 0 (SepTacImpl.mkByteListLen bsR))
              if let some lenR := lenR? then
                if !lenR.hasExprMVar then
                  let fTag ← Carbon.SpatialPlanner.assignFracTag dqR customTags
                  return some (true, addrR, dqR, bsR, lenR, fTag)
          else if qc.isAppOfArity ``ptsToUninit 2 then
            let addrR := qc.getArg! 0
            let lenR := qc.getArg! 1
            if !addrR.hasExprMVar && !lenR.hasExprMVar then
              return some (false, addrR, mkConst ``Dfrac.full, mkConst ``emp, lenR, "full")
          return none)
        if let some (isPtsTarget, addrR, dqR, bsR, lenR, tgtTag) := tgtInfo? then
          let mut lhsChunks : Array Carbon.SpatialPlanner.SpatialChunk := #[]
          for i in [0 : curLinAtoms.size] do
            let a := curLinAtoms[i]!
            if isPtsTarget then
              if let some (baseL, dqL, bsL) := SepTacImpl.asPtsTo? a then
                if !baseL.hasExprMVar then
                  let fTag ← Carbon.SpatialPlanner.assignFracTag dqL customTags
                  lhsChunks := lhsChunks.push {
                    slot := i
                    base := baseL
                    len := Carbon.SpatialPlanner.mkByteListLenExpr bsL
                    kind := .ptsTo
                    fracTag := fTag
                  }
            else
              let ac := a.cleanupAnnotations
              if ac.isAppOfArity ``ptsToUninit 2 then
                let baseL := ac.getArg! 0
                let capL := ac.getArg! 1
                if !baseL.hasExprMVar && !capL.hasExprMVar then
                  lhsChunks := lhsChunks.push {
                    slot := i
                    base := baseL
                    len := capL
                    kind := .ptsToUninit
                    fracTag := "full"
                  }
          if !lhsChunks.isEmpty then
            let tgtChunk : Carbon.SpatialPlanner.SpatialChunk := {
              slot := 0
              base := addrR
              len := lenR
              kind := if isPtsTarget then .ptsTo else .ptsToUninit
              fracTag := tgtTag
            }
            let plans ← Carbon.SpatialPlanner.planSpatialChunks lhsChunks #[tgtChunk]
            for plan in plans do
              if !matched && !plan.srcSlots.isEmpty then
                let mut valid := true
                let mut seen : Array Nat := #[]
                for sIdx in plan.srcSlots do
                  if sIdx ≥ curLinAtoms.size || seen.contains sIdx then valid := false
                  seen := seen.push sIdx
                if valid then
                  let carved? ←
                    if isPtsTarget then
                      let mut chunks : Array (Expr × Expr × Expr × Expr) := #[]
                      let mut ok := true
                      for sIdx in plan.srcSlots do
                        match SepTacImpl.asPtsTo? curLinAtoms[sIdx]! with
                        | some (bL, dL, bsL) => chunks := chunks.push (curLinAtoms[sIdx]!, bL, dL, bsL)
                        | none => ok := false
                      if ok then
                        if let some (pChain, base0, dq0, mergedBs, hCoal) ←
                            Carbon.SpatialPlanner.coalescePtsToChain? chunks then
                          let cLens :=
                            if SepTacImpl.isBareMVar bsR then
                              match ptsReqLen? with | some rl => #[rl] | none => #[]
                            else SepTacImpl.candidateSliceLengths q bsR
                          if let some (qInst, leftovers, hCarve) ←
                              Carbon.SpatialPlanner.carvePtsToWithPlan? false
                                pChain base0 dq0 mergedBs hCoal q addrR dqR bsR cLens plan ptsReqLen? then
                            Pure.pure (some (pChain, qInst, leftovers, hCarve))
                          else Pure.pure none
                        else Pure.pure none
                      else Pure.pure none
                    else
                      let mut chunks : Array (Expr × Expr × Expr) := #[]
                      let mut ok := true
                      for sIdx in plan.srcSlots do
                        let ac := curLinAtoms[sIdx]!.cleanupAnnotations
                        if ac.isAppOfArity ``ptsToUninit 2 then
                          chunks := chunks.push (curLinAtoms[sIdx]!, ac.getArg! 0, ac.getArg! 1)
                        else ok := false
                      if ok then
                        if let some (pChain, base0, totalLen, hCoal) ←
                            Carbon.SpatialPlanner.coalescePtsToUninitChain? chunks then
                          if let some (qInst, leftovers, hCarve) ←
                              Carbon.SpatialPlanner.carvePtsToUninitWithPlan? false
                                pChain base0 totalLen hCoal q addrR lenR plan then
                            Pure.pure (some (pChain, qInst, leftovers, hCarve))
                          else Pure.pure none
                        else Pure.pure none
                      else Pure.pure none
                  if let some (pChain, qInst, leftovers, hCarve) := carved? then
                    let outBundle :=
                      if leftovers.isEmpty then qInst
                      else if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) qInst leftovers[0]!
                      else mkApp2 (mkConst ``sepConj) qInst
                        (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
                    let pull ← pullAtomsToFront curP pChain false
                    let newFlat ← flattenSepConj (mkApp2 (mkConst ``sepConj) outBundle pull.frameExpr)
                    let (nextP, hUn) := unflattenSepBig newFlat.atoms
                    let newBig := mkApp (mkConst ``sepBig) newFlat.listExpr
                    let hStep := mkApp10 (mkConst ``rw_entails_step)
                      curP pChain outBundle pull.frameExpr newBig nextP
                      pull.eqProof hCarve newFlat.eqProof hUn
                    hCurPEntails := mkApp5 (mkConst ``Entails.trans) P curP nextP hCurPEntails hStep
                    curP := nextP
                    let mut nextLin : Array Expr := #[]
                    for idxLin in [0 : curLinAtoms.size] do
                      if !plan.srcSlots.contains idxLin then
                        nextLin := nextLin.push curLinAtoms[idxLin]!
                    curLinAtoms := nextLin ++ leftovers
                    matched := true
      unless matched do
        let env ← getEnv
        let exposeHint : MessageData :=
          if qc.isAppOfArity ``AbiSpec.pre 2 then
            match (qc.getArg! 0).cleanupAnnotations.getAppFn with
            | .const specFn _ =>
              match env.find? specFn with
              | some ci =>
                if !ci.hasValue then
                  m!"\n  (hint: `{specFn}` has no exported body in this `module`; mark `def {specFn}` with `@[expose]` so `sym_call` can unfold `.pre`/`.post`/`.stackNeed`)"
                else m!""
              | none => m!""
            | _ => m!""
          else m!""
        throwError "sym_call: spatial precondition `{q}` not found in `{P}`{exposeHint}"
  let (frameExpr, _) := unflattenSepBig curLinAtoms
  return { frameExpr, curP, hCurPEntails, carvedPtsTo, uninitExtract64s, tempPersAtoms }

/-- Kind of call or tail-call instruction dispatched by `symCallCore`. -/
inductive CallSiteKind where
  | relocCall26 (nonZeroAddend : Bool)
  | relocJump26 (nonZeroAddend : Bool)
  | directBl
  | indirectBlr
  | indirectBr
  deriving BEq, Inhabited

/-- Step a relocated `.call26` (`BL`), tail-call `.jump26` (`B`), non-relocated intra-atom `BL`,
    or indirect `BLR`/`BR` using an explicit `hok` term or a `@[fn_spec "sym"]` contract from
    `FnRegistry` / local context. -/
def symCallCore (mvarId : MVarId) (explicitHok? : Option (Expr × List MVarId) := none) :
    MetaM (List MVarId) :=
  withStepperRecDepth do
  let mvarId ← normGoalRegsInPlace mvarId (etaBareFVar := false)
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_call: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let onExit := goalTy.getArg! 0
    let pcOrig := goalTy.getArg! 1
    let P0 := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let some (plExpr, atomIdExpr, curOff, hPcEq?) ← parseAtomPc? pcOrig
      | throwError "sym_call: PC `{pcOrig}` is not at a `pl.atomAddr <id> [+ <off>]` code offset"
    let flat ← flattenSepConj P0
    let (atomExpr, _, _, _, _, range0?) ←
      resolveCodeAtomOrRangeAndCtx flat.atoms plExpr atomIdExpr curOff 4 none
    let atomIdCanon := mkApp (mkConst ``ObjLink.CodeAtom.id) atomExpr
    let baseExpr := mkApp2 (mkConst ``ObjLink.LinkPlacement.atomAddr) plExpr atomIdCanon
    let targetPc ← mkAppM ``HAdd.hAdd #[baseExpr, mkBv64OfNat curOff]

    -- Build `ctxFull` from ALL persistent atoms in `flat.atoms`
    let mut persAtoms : Array Expr := #[]
    let mut persIdxs : Array Nat := #[]
    for i in [0 : flat.atoms.size] do
      let a := flat.atoms[i]!
      if a.cleanupAnnotations.isAppOfArity ``Carbon.pure 1 || a.cleanupAnnotations.isAppOfArity ``pure 1 then
        Pure.pure ()
      else if (← synthSepPersistent? a).isSome then
        persAtoms := persAtoms.push a
        persIdxs := persIdxs.push i
    let (ctxFull, _) := unflattenSepBig persAtoms
    let codeProp := match range0? with
      | some rg => mkApp4 (mkConst ``ObjLink.CodeAtomRangeLoaded) atomExpr plExpr rg.startExpr rg.endExpr
      | none => mkApp2 (mkConst ``ObjLink.CodeAtomLoaded) atomExpr plExpr
    let some hCodeFull ← proveCtxEntails? ctxFull codeProp
      | throwError "sym_call: could not derive `{codeProp}` from persistent context `{ctxFull}`"

    -- Locate `regsOwn rb` and `StackBelow rb.sp cap`
    let (regsIdx, rbExpr) ← findRegsOwnInAtoms flat.atoms persIdxs
    let (a34, _) := extractMachineRegsFields rbExpr
    let rbSp := getMachineRegsSp a34 rbExpr
    let mut sbFound? : Option (Nat × Expr × Expr × Option Expr) := none
    for i in [0 : flat.atoms.size] do
      if !persIdxs.contains i && i != regsIdx then
        let c := flat.atoms[i]!.cleanupAnnotations
        if c.isAppOfArity ``StackBelow 2 then
          let spCand := c.getArg! 0
          let capCand := c.getArg! 1
          if let some (0, some hExact, _) ← matchAddrOffset? spCand rbSp then
            let hEqKeep? ←
              if spCand.cleanupAnnotations == rbSp.cleanupAnnotations ||
                 (← withReducibleAndInstances <| isDefEq spCand rbSp) then
                Pure.pure none
              else
                Pure.pure (some hExact)
            sbFound? := some (i, spCand, capCand, hEqKeep?)
            break
    if sbFound?.isNone then
      for i in [0 : flat.atoms.size] do
        if !persIdxs.contains i && i != regsIdx then
          let c := flat.atoms[i]!.cleanupAnnotations
          if c.isAppOfArity ``StackBelow 2 then
            let spCand := c.getArg! 0
            let capCand := c.getArg! 1
            if !spCand.hasMVar && !rbSp.hasMVar then
              let sEq ← saveState
              let hSpEq? ←
                try
                  let eqProp ← mkEq spCand rbSp
                  let prf ← closeStepSideProp `hsp_eq eqProp
                  Pure.pure (some (← instantiateMVars prf))
                catch _ =>
                  restoreState sEq
                  Pure.pure none
              if let some hSpEq := hSpEq? then
                sbFound? := some (i, spCand, capCand, some hSpEq)
                break
    let some (sbIdx, spCand, capExpr, hSpEq?) := sbFound?
      | throwError "sym_call: could not find `StackBelow {rbSp} <cap>` in spatial precondition"
    let (P, hSbStep?) ← match hSpEq? with
      | none => Pure.pure (P0, (none : Option Expr))
      | some hSpEq =>
        let sbAtom := flat.atoms[sbIdx]!
        let sbTgt := mkApp2 (mkConst ``StackBelow) rbSp capExpr
        let fnSb ← withLocalDeclD `_sp bv64Type fun z =>
          mkLambdaFVars #[z] (mkApp2 (mkConst ``StackBelow) z capExpr)
        let hSbEq0 ← mkCongrArg fnSb hSpEq
        let hSbEq ← mkExpectedTypeHint hSbEq0 (← mkEq sbAtom sbTgt)
        let hSbImp := mkApp3 (mkConst ``Entails.of_eq) sbAtom sbTgt hSbEq
        let pull ← pullAtomsToFront P0 sbAtom false
        let newFlat ← flattenSepConj (mkApp2 (mkConst ``sepConj) sbTgt pull.frameExpr)
        let (nextP, hUn) := unflattenSepBig newFlat.atoms
        let newBig := mkApp (mkConst ``sepBig) newFlat.listExpr
        let hStep := mkApp10 (mkConst ``rw_entails_step)
          P0 sbAtom sbTgt pull.frameExpr newBig nextP
          pull.eqProof hSbImp newFlat.eqProof hUn
        Pure.pure (nextP, some hStep)
    let mut linPoolAtoms : Array Expr := #[]
    for i in [0 : flat.atoms.size] do
      if !persIdxs.contains i && i != regsIdx && i != sbIdx then
        linPoolAtoms := linPoolAtoms.push flat.atoms[i]!
    let hSpAlign? ← do
      if let some h ← proveSpMod16Zero? rbSp then
        Pure.pure (some h)
      else if let some hSpEq := hSpEq? then
        if let some hCand ← proveSpMod16Zero? spCand then
          let fnAlign ← withLocalDeclD `_sp bv64Type fun z => do
            let zNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) z
            let zMod ← mkAppM ``HMod.hMod #[zNat, mkNatLit 16]
            mkLambdaFVars #[z] (← mkEq zMod (mkNatLit 0))
          let rbNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) rbSp
          let rbMod ← mkAppM ``HMod.hMod #[rbNat, mkNatLit 16]
          let rbGoal ← mkEq rbMod (mkNatLit 0)
          let prf ← mkEqMP (← mkCongrArg fnAlign hSpEq) hCand
          Pure.pure (some (← mkExpectedTypeHint prf rbGoal))
        else
          Pure.pure none
      else
        Pure.pure none
    let some hSpAlign := hSpAlign?
      | throwError "sym_call: could not prove 16-byte SP alignment (`{rbSp}.toNat % 16 = 0`)"

    -- Resolve call site: relocated `.call26`/`.jump26` OR non-relocated indirect `blr`/`br`
    let treeWordCall? ←
      if range0?.isNone && curOff % 4 == 0 then
        lookupCodeWordFromTree? ctxFull atomExpr plExpr hCodeFull curOff
      else
        Pure.pure none
    let relocW ←
      if treeWordCall?.isSome then
        Pure.pure (mkApp (mkConst ``Option.none [Level.zero]) (mkConst ``ObjLink.RelocSite))
      else
        whnf (mkApp2 (mkConst ``ObjLink.relocSiteAt)
          (mkApp (mkConst ``ObjLink.CodeAtom.relocs) atomExpr) (mkNatLit curOff))
    let (callKind, callTgt, targetDesc, symHint?, hRel?, hDec?, hTargetEq?) ←
      if relocW.isAppOfArity ``Option.some 2 then
        let rExpr := relocW.getArg! 1
        let optRelTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``ObjLink.RelocSite)
        let hRel := mkApp2 (mkConst ``Eq.refl [Level.one]) optRelTy relocW
        let rKind ← whnf (mkApp (mkConst ``ObjLink.RelocSite.kind) rExpr)
        let isC26 := rKind.isConstOf ``Arm64.Obj.RelocKind.call26
        let isJ26 := rKind.isConstOf ``Arm64.Obj.RelocKind.jump26
        unless isC26 || isJ26 do
          throwError "sym_call: expected `.call26` or `.jump26` at offset {curOff}, got `{rKind}`"
        let rTarget ← whnf (mkApp (mkConst ``ObjLink.RelocSite.target) rExpr)
        let rAddend ← whnf (mkApp (mkConst ``ObjLink.RelocSite.addend) rExpr)
        let isZeroAddend ← (do
          let zeroInt := mkApp (mkConst ``Int.ofNat) (mkNatLit 0)
          if rAddend.cleanupAnnotations == zeroInt then
            return true
          if !rAddend.hasFVar && !rAddend.hasMVar then
            if ← isDefEq rAddend zeroInt then
              return true
          return false)
        let nonZeroAddend := !isZeroAddend
        let cTgt :=
          if isZeroAddend then
            mkApp4 (mkConst ``ObjLink.LinkPlacement.callTarget)
              plExpr atomIdCanon (mkNatLit curOff) rTarget
          else
            mkApp5 (mkConst ``ObjLink.LinkPlacement.callTargetAddend)
              plExpr atomIdCanon (mkNatLit curOff) rTarget rAddend
        let sHint? ←
          if isZeroAddend && rTarget.isAppOfArity ``ObjLink.TargetRef.sym 2 then
            evalClosedString? (rTarget.getArg! 0)
          else
            Pure.pure none
        let kind : CallSiteKind :=
          if isC26 then .relocCall26 nonZeroAddend else .relocJump26 nonZeroAddend
        Pure.pure (kind, cTgt, rTarget, sHint?, some hRel, (none : Option Expr), (none : Option Expr))
      else
        let (wLit, hwEq?) ← match treeWordCall? with
          | some (_, wl, _) => Pure.pure (wl, none)
          | none =>
            let w0 := mkWordExprForCode atomExpr curOff range0?
            match (← evalClosedBitVecNat? 32 w0) with
            | some wVal =>
              let wl := mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wVal.toNat)
              let hw ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) bv32Type wl) (← mkEq w0 wl)
              Pure.pure (wl, some hw)
            | none => Pure.pure (w0, none)
        let decLitCall := mkApp (mkConst ``Arm64.decode) wLit
        let decW ← whnf decLitCall
        unless decW.isAppOfArity ``Option.some 2 do
          throwError "sym_call: no `.call26`/`.jump26` relocation and failed to decode instruction at offset {curOff}"
        let instExpr ← preReduceConcreteRegs (decW.getArg! 1)
        let optInstTy := mkApp (mkConst ``Option [Level.zero]) (mkConst ``Arm64.Instr)
        let someInst := mkApp2 (mkConst ``Option.some [Level.zero]) (mkConst ``Arm64.Instr) instExpr
        let hDecLit ← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) optInstTy someInst)
          (← mkEq decLitCall someInst)
        let hDec ← match hwEq? with
          | none => Pure.pure hDecLit
          | some hw => mkEqTrans (← mkCongrArg (mkConst ``Arm64.decode) hw) hDecLit
        let instC := instExpr.cleanupAnnotations
        let isBlr := instC.isAppOfArity ``Arm64.Instr.blr 1
        let isBr := instC.isAppOfArity ``Arm64.Instr.br 1
        let isBl := instC.isAppOfArity ``Arm64.Instr.bl 1
        unless isBlr || isBr || isBl do
          throwError "sym_call: expected `.call26`/`.jump26` relocation or indirect `blr`/`br` at offset {curOff}, got `{instExpr}`"
        if isBl then
          let imm := instC.getArg! 0
          let rawTgt ← mkAppM ``HAdd.hAdd #[targetPc, imm]
          let (midTgt, hMid) ← normNextPc baseExpr curOff rawTgt
          let (cleanTgt, hTgtEq) ← (do
            let mc := midTgt.cleanupAnnotations
            if let some (b, o) := asBv64Add? mc then
              if b.cleanupAnnotations == baseExpr.cleanupAnnotations &&
                 o.cleanupAnnotations == mkBv64OfNat 0 then
                let hZ := mkApp (mkConst ``atomAddr_add_zero) baseExpr
                return (baseExpr, ← mkEqTrans hMid hZ)
            return (midTgt, hMid))
          Pure.pure (.directBl, cleanTgt, cleanTgt, (none : Option String),
            (none : Option Expr), some hDec, some hTgtEq)
        else
          let rn := instC.getArg! 0
          let rawTgt := mkApp2 (mkConst ``MachineRegs.readReg64) rbExpr rn
          let evalCtx ← buildEvalSimpCtx
          let (midTgt, hMid) ← runSimpWith (← preReduceConcreteRegs rawTgt) evalCtx
          let (cleanTgt, hClean) ← simpValExpr midTgt
          let hTgtEq ← mkEqTrans hMid hClean
          let cleanC := cleanTgt.cleanupAnnotations
          let sHint? ←
            if cleanC.isAppOfArity ``ObjLink.LinkPlacement.symAddr 2 then
              evalClosedString? (cleanC.getArg! 1)
            else
              Pure.pure none
          let kind : CallSiteKind := if isBlr then .indirectBlr else .indirectBr
          Pure.pure (kind, cleanTgt, cleanTgt, sHint?, (none : Option Expr), some hDec, some hTgtEq)
    let isCall26 : Bool := match callKind with
      | .relocCall26 _ | .directBl | .indirectBlr => true
      | .relocJump26 _ | .indirectBr => false

    -- Gather candidate contract theorems / hypotheses
    let mut candSources : Array (MetaM (Expr × Expr × Array MVarId)) := #[]
    match explicitHok? with
    | some (hokE, holes0) =>
      candSources := candSources.push do
        let ty ← inferType hokE
        let some (prf, okTy, holes1) ← openUntilAbiCallOk hokE ty holes0.toArray
          | throwError "sym_call: explicit contract `{hokE}` does not conclude `AbiCallOk ...` (got `{ty}`)"
        return (prf, okTy, holes1)
    | none =>
      -- 1. Local context `AbiCallOk` hypotheses
      for decl in (← getLCtx) do
        if !decl.isImplementationDetail then
          let dExpr := decl.toExpr
          let dTy := decl.type
          if (dTy.find? fun sub => sub.isConstOf ``AbiCallOk).isSome then
            candSources := candSources.push do
              let some res ← openUntilAbiCallOk dExpr dTy
                | throwError "not AbiCallOk"
              return res
      -- 2. `@[fn_spec "sym"]` registry entries
      let env ← getEnv
      match symHint? with
      | some symStr =>
        let names := lookupFnSpecs env symStr
        let mut idx := names.size
        while idx > 0 do
          idx := idx - 1
          let nm := names[idx]!
          candSources := candSources.push do
            let info ← getConstInfo nm
            let us ← mkFreshLevelMVarsFor info
            let c := mkConst nm us
            let some res ← openUntilAbiCallOk c (info.instantiateTypeLevelParams us)
              | throwError "not AbiCallOk"
            return res
      | none =>
        for (_, names) in allFnSpecsSorted env do
          for nm in names do
            candSources := candSources.push do
              let info ← getConstInfo nm
              let us ← mkFreshLevelMVarsFor info
              let c := mkConst nm us
              let some res ← openUntilAbiCallOk c (info.instantiateTypeLevelParams us)
                | throwError "not AbiCallOk"
              return res

    if candSources.isEmpty then
      throwError "sym_call: no `@[fn_spec]` or local `AbiCallOk` contract found for target `{targetDesc}` at offset {curOff}"

    -- Try each candidate until one adapts and matches the spatial precondition
    let mut lastErr? : Option MessageData := none
    for mkCand in candSources do
      let saved ← saveState
      try
        let (hokRaw, okTy, holes) ← mkCand
        let onExit0 := okTy.getArg! 0
        let entry0 := okTy.getArg! 1
        let ctx0 := okTy.getArg! 2
        let spec := okTy.getArg! 3
        let flavor := okTy.getArg! 4
        let some hokAdapted ← adaptAbiCallOk? hokRaw onExit callTgt ctxFull onExit0 entry0 ctx0 spec flavor
          | do
            if explicitHok?.isSome || candSources.size == 1 then
              let (callSimpD, _) ← simpValExpr callTgt
              let ctx0D ← instantiateMVars ctx0
              let hint : MessageData ←
                if callSimpD.cleanupAnnotations.isAppOfArity ``ObjLink.LinkPlacement.callTarget 4 ||
                   callSimpD.cleanupAnnotations.isAppOfArity ``ObjLink.LinkPlacement.callTargetAddend 5 then
                  Pure.pure m!" (call target `{callSimpD}` did not reduce; check `pl.veneerAt ... {curOff} = none` in scope)"
                else if !ctx0D.cleanupAnnotations.isMVar && (← proveCtxEntails? ctxFull ctx0D).isNone then
                  Pure.pure m!" (caller persistent context `{ctxFull}` did not entail `{ctx0D}`)"
                else
                  Pure.pure m!" (call target `{callSimpD}` did not match contract entry `{entry0}`)"
              throwError "target/context mismatch for `{okTy}`{hint}"
            else
              throwError "target/context mismatch for `{okTy}`"
        let sCtx ← buildAbiSpecSimpCtx spec
        let nextPc4 ← mkAppM ``HAdd.hAdd #[targetPc, mkBv64OfNat 4]
        let hx30? ← if isCall26 then tryProveFrameReg? spec false else Pure.pure none
        let rbForSpec ←
          if isCall26 && hx30?.isNone then
            let (_, _, mkBase, _) ← mkMachineRegsEtaProof rbExpr
            let mut mArgs := mkBase.getAppArgs
            mArgs := mArgs.set! 30 nextPc4
            Pure.pure (mkAppN (mkConst ``MachineRegs.mk) mArgs)
          else
            Pure.pure rbExpr
        let preApp := mkApp2 (mkConst ``AbiSpec.pre) spec rbForSpec
        let (preSimplified, _) ← simpAbiSpecExpr preApp sCtx
        let flatPre ← flattenSepConj preSimplified
        let (purePreReqs, spatPreAtoms) := splitPureAndSpatialAtoms flatPre.atoms
        let matchedPre ← matchAndCarveCallSpatialPre P ctxFull persAtoms linPoolAtoms
          purePreReqs spatPreAtoms
        let frameExpr := matchedPre.frameExpr
        -- Instantiate `spec` after unifying/carving `spatPreAtoms` against `P`!
        let specInst ← instantiateMVars spec
        let sCtxInst ← buildAbiSpecSimpCtx specInst
        let rawSpecPre := mkApp2 (mkConst ``AbiSpec.pre) specInst rbForSpec
        let (cleanSpecPre, hSpecPreEq) ← simpAbiSpecExpr rawSpecPre sCtxInst
        let targetArrangedPre := mkRightSepChain
          #[ctxFull, mkApp (mkConst ``regsOwn) rbExpr,
            mkApp2 (mkConst ``StackBelow) rbSp capExpr,
            rawSpecPre]
          frameExpr
        let cleanArrangedPre := mkRightSepChain
          #[ctxFull, mkApp (mkConst ``regsOwn) rbExpr,
            mkApp2 (mkConst ``StackBelow) rbSp capExpr,
            cleanSpecPre]
          frameExpr
        -- Prove `matchedPre.curP ⊢ cleanArrangedPre` using `sepCancelCore`, then chain from `P`
        let entailsCleanMVar ← mkFreshExprSyntheticOpaqueMVar
          (mkApp2 (mkConst ``Entails) matchedPre.curP cleanArrangedPre)
        let remEntailsGoals ← sepCancelCore entailsCleanMVar.mvarId!
        for eg in remEntailsGoals do
          let egTy ← instantiateMVars (← eg.getType)
          let prf ← closeStepSideProp `hpre egTy
          eg.assign prf
        let hCurToClean ← instantiateMVars entailsCleanMVar
        let hPreClean :=
          if matchedPre.curP == P then hCurToClean
          else mkApp5 (mkConst ``Entails.trans) P matchedPre.curP cleanArrangedPre
            matchedPre.hCurPEntails hCurToClean
        let hPreEntails ←
          if cleanSpecPre == rawSpecPre then
            Pure.pure hPreClean
          else
            let fnArr ← withLocalDeclD `_sp (mkConst ``SepProp) fun z =>
              mkLambdaFVars #[z] (mkRightSepChain
                #[ctxFull, mkApp (mkConst ``regsOwn) rbExpr,
                  mkApp2 (mkConst ``StackBelow) rbSp capExpr, z]
                frameExpr)
            let hArrEq ← mkCongrArg fnArr (← mkEqSymm hSpecPreEq)
            let hImpArr := mkApp3 (mkConst ``Entails.of_eq) cleanArrangedPre targetArrangedPre hArrEq
            Pure.pure (mkApp5 (mkConst ``Entails.trans) P cleanArrangedPre targetArrangedPre hPreClean hImpArr)
        -- Discharge `hcap : spec.stackNeed ≤ capExpr` via `needOut`
        let rawNeed := mkApp (mkConst ``AbiSpec.stackNeed) specInst
        let (needOut, hNeedEq) ← simpAbiSpecExpr rawNeed sCtxInst
        let hCapOut ← closeStepSideProp `hcap (← mkAppM ``LE.le #[needOut, capExpr])
        let hCap ←
          if needOut == rawNeed then
            Pure.pure hCapOut
          else
            let fnLe ← withLocalDeclD `_sn (mkConst ``Nat) fun z => do
              mkLambdaFVars #[z] (← mkAppM ``LE.le #[z, capExpr])
            mkEqMP (← mkCongrArg fnLe (← mkEqSymm hNeedEq)) hCapOut
        -- Discharge any remaining unassigned `Prop` holes from `hok`
        let mut extraUserGoals : List MVarId := []
        for h in holes do
          if !(← h.isAssigned) then
            let hTy ← instantiateMVars (← h.getType)
            if (← isProp hTy) then
              try
                let prf ← closeStepSideProp `hhole hTy
                h.assign prf
              catch _ =>
                extraUserGoals := extraUserGoals ++ [h]
            else
              throwError "unresolved non-Prop call parameter `{hTy}`"
        let hokFinal ← instantiateMVars hokAdapted

        -- Arrange `mvarId` to `Reaches onExit targetPc targetArrangedPre post`
        let mut curGoal := mvarId
        if let some hPc := hPcEq? then
          let mPc ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc P0 post)
          curGoal.assign (mkAppN (mkConst ``Reaches.congr_pc) #[onExit, pcOrig, targetPc, P0, post, hPc, mPc])
          curGoal := mPc.mvarId!
        if let some hSbStep := hSbStep? then
          let mSb ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit targetPc P post)
          curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit targetPc P0 P post hSbStep mSb)
          curGoal := mSb.mvarId!
        let mut carvedPtsToFVars : Array (CarvedPtsToInfo × FVarId) := #[]
        let mut allH64FVars : Array FVarId := #[]
        if isCall26 then
          for (info, hExt64) in matchedPre.carvedPtsTo do
            let phiProp := SepTacImpl.mkNatLeExpr
              (SepTacImpl.mkByteListLen info.fullBs) (mkNatLit (2 ^ 64))
            let (fv, gNext) ← curGoal.withContext do
              let impTy ← mkArrow phiProp (mkApp4 (mkConst ``Reaches) onExit targetPc P post)
              let mImp ← mkFreshExprSyntheticOpaqueMVar impTy
              curGoal.assign (mkApp7 (mkConst ``Reaches.with_pure_from_pre)
                onExit targetPc P phiProp post hExt64 mImp)
              mImp.mvarId!.intro `_hslice64
            carvedPtsToFVars := carvedPtsToFVars.push (info, fv)
            allH64FVars := allH64FVars.push fv
            curGoal := gNext
          for hExt64 in matchedPre.uninitExtract64s do
            let extTy := (← inferType hExt64).cleanupAnnotations
            let phiProp := (extTy.getArg! 1).cleanupAnnotations.getArg! 0
            let (fv, gNext) ← curGoal.withContext do
              let impTy ← mkArrow phiProp (mkApp4 (mkConst ``Reaches) onExit targetPc P post)
              let mImp ← mkFreshExprSyntheticOpaqueMVar impTy
              curGoal.assign (mkApp7 (mkConst ``Reaches.with_pure_from_pre)
                onExit targetPc P phiProp post hExt64 mImp)
              mImp.mvarId!.intro `_hslice64
            allH64FVars := allH64FVars.push fv
            curGoal := gNext
        let mArr ← curGoal.withContext do
          let m ← mkFreshExprSyntheticOpaqueMVar
            (mkApp4 (mkConst ``Reaches) onExit targetPc targetArrangedPre post)
          curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre)
            onExit targetPc P targetArrangedPre post hPreEntails m)
          Pure.pure m

        if isCall26 then
          let contGoal ← match range0?, callKind, hx30? with
            | none, .relocCall26 false, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              applyStepLemma mArr.mvarId! ``ObjLink.step_atom_call26_frameX30
                #[(`hx30, hx30Inst), (`hctx, hCodeFull), (`hrel, hRel?.get!),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | none, .relocCall26 false, none =>
              applyStepLemma mArr.mvarId! ``ObjLink.step_atom_call26
                #[(`hctx, hCodeFull), (`hrel, hRel?.get!),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | none, .relocCall26 true, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              applyStepLemma mArr.mvarId! ``ObjLink.step_atom_call26_addend_frameX30
                #[(`hx30, hx30Inst), (`hctx, hCodeFull), (`hrel, hRel?.get!),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | none, .relocCall26 true, none =>
              applyStepLemma mArr.mvarId! ``ObjLink.step_atom_call26_addend
                #[(`hctx, hCodeFull), (`hrel, hRel?.get!),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | none, .directBl, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              match treeWordCall? with
              | some (_, _, hTW) =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_word_bl_frameX30
                  #[(`hx30, hx30Inst), (`hword, hTW), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
              | none =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_atom_bl_noReloc_frameX30
                  #[(`hx30, hx30Inst), (`hctx, hCodeFull), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | none, .directBl, none =>
              match treeWordCall? with
              | some (_, _, hTW) =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_word_bl
                  #[(`hword, hTW), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
              | none =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_atom_bl_noReloc
                  #[(`hctx, hCodeFull), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | none, .indirectBlr, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              match treeWordCall? with
              | some (_, _, hTW) =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_word_blr_frameX30
                  #[(`hx30, hx30Inst), (`hword, hTW), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
              | none =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_atom_blr_frameX30
                  #[(`hx30, hx30Inst), (`hctx, hCodeFull), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | none, .indirectBlr, none =>
              match treeWordCall? with
              | some (_, _, hTW) =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_word_blr
                  #[(`hword, hTW), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
              | none =>
                applyStepLemma mArr.mvarId! ``ObjLink.step_atom_blr
                  #[(`hctx, hCodeFull), (`hdec, hDec?.get!),
                    (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .relocCall26 false, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              let hSingle ← mkCodeSingleRelocFromRange ctxFull atomExpr plExpr
                (relocW.getArg! 1) (hRel?.get!) hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_singleReloc_call26_frameX30
                #[(`hx30, hx30Inst), (`hsingle, hSingle),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .relocCall26 false, none =>
              let hSingle ← mkCodeSingleRelocFromRange ctxFull atomExpr plExpr
                (relocW.getArg! 1) (hRel?.get!) hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_singleReloc_call26
                #[(`hsingle, hSingle),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .relocCall26 true, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              let hSingle ← mkCodeSingleRelocFromRange ctxFull atomExpr plExpr
                (relocW.getArg! 1) (hRel?.get!) hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_singleReloc_call26_addend_frameX30
                #[(`hx30, hx30Inst), (`hsingle, hSingle),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .relocCall26 true, none =>
              let hSingle ← mkCodeSingleRelocFromRange ctxFull atomExpr plExpr
                (relocW.getArg! 1) (hRel?.get!) hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_singleReloc_call26_addend
                #[(`hsingle, hSingle),
                  (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .directBl, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              let hWord ← mkCodeWordAtFromRange ctxFull atomExpr plExpr hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_word_bl_frameX30
                #[(`hx30, hx30Inst), (`hword, hWord), (`hdec, hDec?.get!),
                  (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .directBl, none =>
              let hWord ← mkCodeWordAtFromRange ctxFull atomExpr plExpr hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_word_bl
                #[(`hword, hWord), (`hdec, hDec?.get!),
                  (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .indirectBlr, some hx30 =>
              let hx30Inst ← instantiateMVars hx30
              let hWord ← mkCodeWordAtFromRange ctxFull atomExpr plExpr hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_word_blr_frameX30
                #[(`hx30, hx30Inst), (`hword, hWord), (`hdec, hDec?.get!),
                  (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | some rg, .indirectBlr, none =>
              let hWord ← mkCodeWordAtFromRange ctxFull atomExpr plExpr hCodeFull rg curOff
              applyStepLemma mArr.mvarId! ``ObjLink.step_word_blr
                #[(`hword, hWord), (`hdec, hDec?.get!),
                  (`htarget, hTargetEq?.get!), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokFinal)]
            | _, _, _ => throwError "sym_call: internal unexpected tail-call kind in call branch"
          let (rbRetFVar, cont1) ← contGoal.intro `rb_ret
          let (hcsFVar, cont2) ← cont1.intro `hcs
          let mainGoal ← cont2.withContext do
            let rbRet := mkFVar rbRetFVar
            let hcsExpr := mkFVar hcsFVar
            let hcsTy := (← instantiateMVars (← inferType hcsExpr)).cleanupAnnotations
            let hcsPre :=
              if hcsTy.isAppOfArity ``CalleeSavedPreservedFor 3 then
                hcsTy.getArg! 1
              else if hcsTy.isAppOfArity ``And 2 &&
                  (hcsTy.getArg! 0).cleanupAnnotations.isAppOfArity ``CalleeSavedPreserved 2 then
                (hcsTy.getArg! 0).cleanupAnnotations.getArg! 0
              else
                hcsTy.getArg! 0
            let (rbRetNorm, hRbRetEq) ← normCalleeReturnRegs hcsPre rbRet hcsExpr
            -- Normalize `regsOwn rbRet → regsOwn rbRetNorm`, simplify `spec.post`, and canonicalize `pc`
            let gTy := (← instantiateMVars (← cont2.getType)).cleanupAnnotations
            let pcRaw := gTy.getArg! 1
            let preCont := gTy.getArg! 2
            let (pcCanon, hPcCanon) ← normNextPc baseExpr curOff pcRaw
            let c0 := preCont.cleanupAnnotations.getArg! 0
            let r1 := (preCont.cleanupAnnotations.getArg! 1).cleanupAnnotations
            let r2 := (r1.getArg! 1).cleanupAnnotations
            let sbAtom := r2.getArg! 0
            let (sbClean, hSbEq?) ← reduceCtorRegProjsWithProof sbAtom
            let r3 := (r2.getArg! 1).cleanupAnnotations
            let postCallRaw := r3.getArg! 0
            let rFrame := r3.getArg! 1
            let postFn := postCallRaw.cleanupAnnotations.appFn!
            let postMid := mkApp postFn rbRetNorm
            let hPost1 ← mkCongrArg postFn hRbRetEq
            let (postCallClean, hPost2) ← simpAbiSpecExpr postMid sCtxInst
            let hPostFull ← mkEqTrans hPost1 hPost2
            let hRegsEq ← mkCongrArg (mkConst ``regsOwn) hRbRetEq
            let mut gCur := cont2
            if pcCanon != pcRaw then
              let mP ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcCanon preCont post)
              gCur.assign (mkAppN (mkConst ``Reaches.congr_pc) #[onExit, pcRaw, pcCanon, preCont, post, hPcCanon, mP])
              gCur := mP.mvarId!
            let newPre := mkRightSepChain
              #[c0, mkApp (mkConst ``regsOwn) rbRetNorm, sbClean, postCallClean]
              rFrame
            let fnR3 ← withLocalDeclD `_spost (mkConst ``SepProp) fun z =>
              mkLambdaFVars #[z] (mkApp2 (mkConst ``sepConj) z rFrame)
            let hR3 ← mkCongrArg fnR3 hPostFull
            let hR2 ← match hSbEq? with
              | none => mkCongrArg (mkApp (mkConst ``sepConj) sbAtom) hR3
              | some hSb => mkCongr (← mkCongrArg (mkConst ``sepConj) hSb) hR3
            let hR1 ← mkCongr (← mkCongrArg (mkConst ``sepConj) hRegsEq) hR2
            let hPreEq ← mkCongrArg (mkApp (mkConst ``sepConj) c0) hR1
            let hImp := mkApp3 (mkConst ``Entails.of_eq) preCont newPre hPreEq
            let mS ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pcCanon newPre post)
            gCur.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pcCanon preCont newPre post hImp mS)
            gCur := mS.mvarId!
            -- Deduplicate persistent post-call atoms already in `persAtoms` and re-merge carved slices
            let flatPost ← flattenSepConj postCallClean
            let mut keptPost : Array Expr := #[]
            let mut droppedAny := false
            let knownPers := persAtoms ++ matchedPre.tempPersAtoms
            for pa in flatPost.atoms do
              if !isPureSepAtom pa && (← synthSepPersistent? pa).isSome &&
                 (← knownPers.anyM (SepTacImpl.matchAtomsNoMVar · pa)) then
                droppedAny := true
              else
                keptPost := keptPost.push pa
            let (postDedup, hDedupImp?) ←
              if droppedAny then
                let (pd, _) := unflattenSepBig keptPost
                Pure.pure (pd, ← SepTacImpl.proveSepPermEntails postCallClean pd)
              else
                Pure.pure (postCallClean, none)
            let tail0 := mkApp2 (mkConst ``sepConj) postDedup rFrame
            let (tailMerged, hTailEq?) ←
              remergePostCallTail tail0 carvedPtsToFVars (!matchedPre.uninitExtract64s.isEmpty)
            if hDedupImp?.isSome || hTailEq?.isSome then
              let rawTail := mkApp2 (mkConst ``sepConj) postCallClean rFrame
              let hTailImp? : Option Expr := match hDedupImp?, hTailEq? with
                | some hd, none =>
                  some (mkApp4 (mkConst ``sepConj_mono_left) postCallClean postDedup rFrame hd)
                | none, some heq =>
                  some (mkApp3 (mkConst ``Entails.of_eq) rawTail tailMerged heq)
                | some hd, some heq =>
                  let h1 := mkApp4 (mkConst ``sepConj_mono_left) postCallClean postDedup rFrame hd
                  let h2 := mkApp3 (mkConst ``Entails.of_eq) tail0 tailMerged heq
                  some (mkApp5 (mkConst ``Entails.trans) rawTail tail0 tailMerged h1 h2)
                | none, none => none
              if let some hTailImp := hTailImp? then
                let regsAtm := mkApp (mkConst ``regsOwn) rbRetNorm
                let s1 := mkApp4 (mkConst ``sepConj_mono_right) sbClean rawTail tailMerged hTailImp
                let s2 := mkApp4 (mkConst ``sepConj_mono_right) regsAtm
                  (mkApp2 (mkConst ``sepConj) sbClean rawTail)
                  (mkApp2 (mkConst ``sepConj) sbClean tailMerged) s1
                let hFullImp := mkApp4 (mkConst ``sepConj_mono_right) c0
                  (mkApp2 (mkConst ``sepConj) regsAtm (mkApp2 (mkConst ``sepConj) sbClean rawTail))
                  (mkApp2 (mkConst ``sepConj) regsAtm (mkApp2 (mkConst ``sepConj) sbClean tailMerged)) s2
                let mergedPre := mkRightSepChain #[c0, regsAtm, sbClean] tailMerged
                let mM ← mkFreshExprSyntheticOpaqueMVar
                  (mkApp4 (mkConst ``Reaches) onExit pcCanon mergedPre post)
                gCur.assign (mkApp7 (mkConst ``Reaches.mono_pre)
                  onExit pcCanon newPre mergedPre post hFullImp mM)
                gCur := mM.mvarId!
            if !allH64FVars.isEmpty then
              gCur ← gCur.tryClearMany allH64FVars
            finishStepCont gCur baseExpr curOff (normPcAndRegs := false) (reassocPre := true)
          return (mainGoal :: extraUserGoals)
        else
          -- Tail-call `.jump26` or indirect `BR`: apply `step_atom_tail_{jump26,br}_conseq`
          let postLam ← withReducible (whnf post)
          let .lam _ _ postBody _ := postLam
            | throwError "sym_call: tail-call requires `AbiCallOk` postcondition lambda"
          let some (postFlavorExpr, rb0Expr) := extractCalleeSavedTarget? postBody
            | throwError "sym_call: tail-call postcondition lacks `CalleeSavedPreserved[For ...]`"
          let hCs0 ← proveCalleeSavedPreservedFor postFlavorExpr rb0Expr rbExpr
          -- If the caller postcondition expects `.sysv` and the callee contract has `.fixedX18`,
          -- forget `x18` preservation via `AbiCallOk.toSysv`.
          let hokTail ← do
            let pfW ← withReducible (whnf postFlavorExpr)
            let cfW ← withReducible (whnf flavor)
            if pfW.isConstOf ``AbiFlavor.sysv && !cfW.isConstOf ``AbiFlavor.sysv then
              let hokFinalTy := (← instantiateMVars (← inferType hokFinal)).cleanupAnnotations
              Pure.pure (mkApp6 (mkConst ``AbiCallOk.toSysv)
                (hokFinalTy.getArg! 0) (hokFinalTy.getArg! 1) (hokFinalTy.getArg! 2)
                (hokFinalTy.getArg! 3) (hokFinalTy.getArg! 4) hokFinal)
            else
              Pure.pure hokFinal
          let x30EqProp ← mkEq (getMachineRegsX30 a34 rbExpr) (mkApp (mkConst ``MachineRegs.x30) rb0Expr)
          let hX30Eq ← closeStepSideProp `hx30_eq x30EqProp
          let (tailLemma, tailArgs) ← match range0?, callKind with
            | none, .indirectBr =>
              match treeWordCall? with
              | some (_, _, hTW) =>
                Pure.pure (``step_word_tail_br_conseq,
                  #[(`hctx, hTW), (`hdec, hDec?.get!), (`htarget, hTargetEq?.get!),
                    (`hx30_eq, hX30Eq), (`hcs0, hCs0), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokTail)])
              | none =>
                Pure.pure (``step_atom_tail_br_conseq,
                  #[(`hctx, hCodeFull), (`hdec, hDec?.get!), (`htarget, hTargetEq?.get!),
                    (`hx30_eq, hX30Eq), (`hcs0, hCs0), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokTail)])
            | none, .relocJump26 false =>
              Pure.pure (``step_atom_tail_jump26_conseq_for,
                #[(`hctx, hCodeFull), (`hrel, hRel?.get!),
                  (`hx30_eq, hX30Eq), (`hcs0, hCs0), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokTail)])
            | none, .relocJump26 true =>
              Pure.pure (``step_atom_tail_jump26_addend_conseq_for,
                #[(`hctx, hCodeFull), (`hrel, hRel?.get!),
                  (`hx30_eq, hX30Eq), (`hcs0, hCs0), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokTail)])
            | some rg, .indirectBr =>
              let hWord ← mkCodeWordAtFromRange ctxFull atomExpr plExpr hCodeFull rg curOff
              Pure.pure (``step_word_tail_br_conseq,
                #[(`hctx, hWord), (`hdec, hDec?.get!), (`htarget, hTargetEq?.get!),
                  (`hx30_eq, hX30Eq), (`hcs0, hCs0), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokTail)])
            | some rg, .relocJump26 false =>
              let hSingle ← mkCodeSingleRelocFromRange ctxFull atomExpr plExpr
                (relocW.getArg! 1) (hRel?.get!) hCodeFull rg curOff
              Pure.pure (``step_singleReloc_tail_jump26_conseq,
                #[(`hctx, hSingle),
                  (`hx30_eq, hX30Eq), (`hcs0, hCs0), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokTail)])
            | some rg, .relocJump26 true =>
              let hSingle ← mkCodeSingleRelocFromRange ctxFull atomExpr plExpr
                (relocW.getArg! 1) (hRel?.get!) hCodeFull rg curOff
              Pure.pure (``step_singleReloc_tail_jump26_addend_conseq,
                #[(`hctx, hSingle),
                  (`hx30_eq, hX30Eq), (`hcs0, hCs0), (`hsp, hSpAlign), (`hcap, hCap), (`hok, hokTail)])
            | _, _ => throwError "sym_call: internal unexpected call kind in tail-call branch"
          let tInfo ← getConstInfo tailLemma
          let tUs ← mkFreshLevelMVarsFor tInfo
          let tConst := mkConst tailLemma tUs
          let tTy := tInfo.instantiateTypeLevelParams tUs
          let (txs, tbis, tConcl) ← forallMetaTelescope tTy
          let tbNames := getForallBinderNames tTy txs.size
          -- Pin `flavor` before unifying `tConcl` so `CalleeSavedPreservedFor .sysv` reduces
          -- cleanly when the caller goal spells `CalleeSavedPreserved` directly.
          for k in [0 : tbNames.size] do
            if tbNames[k]! == `flavor && !(← txs[k]!.mvarId!.isAssigned) then
              txs[k]!.mvarId!.assign postFlavorExpr
              break
          unless (← isDefEq tConcl (← mArr.mvarId!.getType)) do
            throwError "tail-call conclusion mismatch"
          for (nm, val) in tailArgs do
            for k in [0 : tbNames.size] do
              if tbNames[k]! == nm && !(← txs[k]!.mvarId!.isAssigned) then
                let xTy ← instantiateMVars (← txs[k]!.mvarId!.getType)
                let valTy ← instantiateMVars (← inferType val)
                let _ ← isDefEq xTy valTy
                txs[k]!.mvarId!.assign val
                break
          let mut postGoal? : Option MVarId := none
          for k in [0 : txs.size] do
            let xm := txs[k]!.mvarId!
            if !(← xm.isAssigned) then
              let bn := if k < tbNames.size then tbNames[k]! else Name.anonymous
              if bn == `hpost then
                xm.setKind .syntheticOpaque
                postGoal? := some xm
              else if tbis[k]!.isInstImplicit then
                xm.assign (← synthInstOrSepPers (← instantiateMVars (← xm.getType)))
              else
                xm.assign (← closeStepSideProp bn (← instantiateMVars (← xm.getType)))
          mArr.mvarId!.assign (← instantiateMVars (mkAppN tConst txs))
          let some pGoal0 := postGoal?
            | throwError "internal missing hpost goal"
          let (rbRetFVar, pGoal1) ← pGoal0.intro `rb_ret
          let (hcsFVar, pGoal2) ← pGoal1.intro `hcs
          let remPostGoals ← pGoal2.withContext do
            let rbRet := mkFVar rbRetFVar
            let hcsExpr := mkFVar hcsFVar
            let (rbRetNorm, hRbRetEq) ← normCalleeReturnRegs rbExpr rbRet hcsExpr
            let pgTy := (← instantiateMVars (← pGoal2.getType)).cleanupAnnotations
            let lhsEnt := pgTy.getArg! 0
            let rhsEnt := pgTy.getArg! 1
            let rec hasUnprojectedVar (e : Expr) : Bool :=
              match e with
              | .fvar fid => fid == rbRetFVar
              | .proj ``MachineRegs _ s =>
                match s.cleanupAnnotations with
                | .fvar fid => if fid == rbRetFVar then false else hasUnprojectedVar s
                | _ => hasUnprojectedVar s
              | .proj _ _ s => hasUnprojectedVar s
              | .mdata _ b => hasUnprojectedVar b
              | .app fn arg =>
                let isRegProj :=
                  match fn.cleanupAnnotations.getAppFn.constName?, arg.cleanupAnnotations with
                  | some n, .fvar fid => fid == rbRetFVar && n.getPrefix == ``MachineRegs
                  | _, _ => false
                if isRegProj then false else hasUnprojectedVar fn || hasUnprojectedVar arg
              | .lam _ ty body _ => hasUnprojectedVar ty || hasUnprojectedVar body
              | .forallE _ ty body _ => hasUnprojectedVar ty || hasUnprojectedVar body
              | .letE _ ty val body _ =>
                hasUnprojectedVar ty || hasUnprojectedVar val || hasUnprojectedVar body
              | _ => false
            let (lhsBase, hLhsBase) ← simpAbiSpecExpr lhsEnt sCtxInst
            let (lhsSimp, hLhsS) ←
              if hasUnprojectedVar lhsBase then
                Pure.pure (lhsBase, hLhsBase)
              else
                let lhsAbs ← kabstract lhsBase rbRet
                let lhsMid := lhsAbs.instantiate1 rbRetNorm
                let hLhs0 ← mkCongrArg (mkLambda `_r .default (mkConst ``MachineRegs) lhsAbs) hRbRetEq
                let (lhsSimp1, hLhs1) ← simpAbiSpecExpr lhsMid sCtxInst
                Pure.pure (lhsSimp1, ← mkEqTrans hLhsBase (← mkEqTrans hLhs0 hLhs1))
            let (rhsBase, hRhsBase) ← simpAbiSpecExpr rhsEnt (← buildAbiSpecSimpCtx rhsEnt)
            let (rhsSimp, hRhsS) ←
              if hasUnprojectedVar rhsBase then
                Pure.pure (rhsBase, hRhsBase)
              else
                let rhsAbs ← kabstract rhsBase rbRet
                let rhsMid := rhsAbs.instantiate1 rbRetNorm
                let hRhs0 ← mkCongrArg (mkLambda `_r .default (mkConst ``MachineRegs) rhsAbs) hRbRetEq
                let sCtxRhs ← buildAbiSpecSimpCtx rhsMid
                let (rhsSimp1, hRhs1) ← simpAbiSpecExpr rhsMid sCtxRhs
                Pure.pure (rhsSimp1, ← mkEqTrans hRhsBase (← mkEqTrans hRhs0 hRhs1))
            let mut gEnt := pGoal2
            if lhsSimp != lhsEnt || rhsSimp != rhsEnt then
              let mEnt ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) lhsSimp rhsSimp)
              let hLImp := mkApp3 (mkConst ``Entails.of_eq) lhsEnt lhsSimp hLhsS
              let hRImp := mkApp3 (mkConst ``Entails.of_eq) rhsSimp rhsEnt (← mkEqSymm hRhsS)
              gEnt.assign (mkApp5 (mkConst ``Entails.trans) lhsEnt lhsSimp rhsEnt hLImp
                (mkApp5 (mkConst ``Entails.trans) lhsSimp rhsSimp rhsEnt mEnt hRImp))
              gEnt := mEnt.mvarId!
            let rawRem ← sepCancelCore gEnt
            let mut openRem : List MVarId := []
            for rg in rawRem do
              if !(← rg.isAssigned) then
                let rgTy ← instantiateMVars (← rg.getType)
                if (← isProp rgTy) && !rgTy.isAppOfArity ``Entails 2 then
                  try rg.assign (← closeStepSideProp `hpost rgTy)
                  catch _ => openRem := openRem ++ [rg]
                else
                  openRem := openRem ++ [rg]
            Pure.pure openRem
          return (remPostGoals ++ extraUserGoals)
      catch err =>
        lastErr? := some err.toMessageData
        restoreState saved
    throwError "sym_call: failed to apply contract for `{targetDesc}` at offset {curOff}: {lastErr?.getD m!"unknown error"}"

/-- Allocate `frameTerm` stack bytes from `StackBelow sp cap`, introducing `hsp_bound : frame ≤ sp.toNat`
    and producing `StackBelow (sp - frame) (cap - frame) ∗ ptsToUninit (sp - frame) frame`. -/
def symStackAllocCore (mvarId : MVarId) (frameExpr : Expr) : MetaM MVarId :=
  withStepperRecDepth do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_stack_alloc: expected `Reaches onExit pc P post` goal"
    let onExit := goalTy.getArg! 0
    let pc := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let flat ← flattenSepConj P
    let mut sbFound? : Option (Nat × Expr × Expr) := none
    for i in [0 : flat.atoms.size] do
      let c := flat.atoms[i]!.cleanupAnnotations
      if c.isAppOfArity ``StackBelow 2 then
        sbFound? := some (i, c.getArg! 0, c.getArg! 1)
        break
    let some (sbIdx, spExpr, capExpr) := sbFound?
      | throwError "sym_stack_alloc: no `StackBelow <sp> <cap>` found in spatial precondition"
    let hLe ← closeStepSideProp `hle (← mkAppM ``LE.le #[frameExpr, capExpr])
    let (arrGoal, frameR) ← rearrangeReachesGoal mvarId onExit pc pc none P post
      #[mkApp2 (mkConst ``StackBelow) spExpr capExpr] flat.atoms #[sbIdx]
    let contGoal ← applyStepLemma arrGoal ``Reaches.alloc_stack_frame #[(`hle, hLe)]
    let (_, cont1) ← contGoal.intro `hsp_bound
    -- Simplify `capExpr - frameExpr` to a literal `Nat` when both are closed, and re-associate `P`
    cont1.withContext do
      let mut gCur := cont1
      if let (some capNat, some frNat) := (← evalClosedNat? capExpr, ← evalClosedNat? frameExpr) then
        if frNat ≤ capNat then
          let remLit := mkNatLit (capNat - frNat)
          let lowSp ← mkAppM ``HSub.hSub #[spExpr, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) frameExpr]
          let rawSub ← mkAppM ``HSub.hSub #[capExpr, frameExpr]
          if rawSub != remLit then
            let newPre := mkRightSepChain
              #[mkApp2 (mkConst ``StackBelow) lowSp remLit,
                mkApp2 (mkConst ``ptsToUninit) lowSp frameExpr]
              frameR
            let oldPre := (← instantiateMVars (← gCur.getType)).cleanupAnnotations.getArg! 2
            let hReflEq := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) newPre
            let hImp := mkApp3 (mkConst ``Entails.of_eq) oldPre newPre hReflEq
            let mClean ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc newPre post)
            gCur.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc oldPre newPre post hImp mClean)
            gCur := mClean.mvarId!
      finishStepCont gCur (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true)

/-- Kind of stack-frame spatial piece collected by `symStackFreeCore`. -/
inductive StackFreePieceKind where
  | ptsTo (bs hLen : Expr)
  | bupd (rawLenE hBupd hLen : Expr)
  | uninit
  deriving Inhabited

/-- Match `addr` against `canonBase` via `matchAddrOffset?`, falling back to `expandLocalLets`
    when `addr` contains local `let`-bound aliases. -/
def matchAddrOffsetExpand? (addr canonBase : Expr) :
    MetaM (Option (Nat × Option Expr × Expr)) := do
  if let some res ← matchAddrOffset? addr canonBase then
    return some res
  let addrExp ← expandLocalLets addr
  if addrExp == addr then
    return none
  let some (off, hEx?, hSl) ← matchAddrOffset? addrExp canonBase
    | return none
  let hEx'? ← match hEx? with
    | none => Pure.pure none
    | some hx => some <$> mkExpectedTypeHint hx (← mkEq addr canonBase)
  let hSl' ← mkExpectedTypeHint hSl
    (← mkEq addr (← mkAppM ``HAdd.hAdd #[canonBase, mkBv64OfNat off]))
  return some (off, hEx'?, hSl')

/-- Recursively unfold `@[expose]` stack-frame bundles (up to `depth`) whose body contains stack
    pieces within `[canonLowSp, canonLowSp + frameNat]`, preserving exact `sepConj` tree defEq. -/
partial def expandStackBundlesRec (cand canonLowSp : Expr) (frameNat : Nat) (depth : Nat)
    (insideBundle : Bool := false) : MetaM (Expr × Bool) := do
  if depth == 0 then
    return (cand, false)
  let cc := cand.cleanupAnnotations
  if cc.isAppOfArity ``sepConj 2 then
    let a := cc.getArg! 0
    let b := cc.getArg! 1
    let (a', ca) ← expandStackBundlesRec a canonLowSp frameNat (depth - 1) insideBundle
    let (b', cb) ← expandStackBundlesRec b canonLowSp frameNat (depth - 1) insideBundle
    if ca || cb then
      return (mkApp2 (mkConst ``sepConj) a' b', true)
    return (cand, false)
  let isPrim :=
    cc.isAppOfArity ``StackBelow 2 || cc.isAppOfArity ``regsOwn 1 ||
    cc.isAppOfArity ``ptsToUninit 2 || cc.isAppOfArity ``CalleeSavedAt 2 ||
    (SepTacImpl.asPtsTo? cand).isSome || isPureSepAtom cand || cc.isConstOf ``emp
  if !isPrim && !cc.hasMVar then
    if let some u ← unfoldDefinition? cc then
      let uc := u.cleanupAnnotations
      if insideBundle && uc.isConstOf ``emp then
        if (← isDefEq cand u) then
          return (u, true)
      let (uExp, _) ← expandStackBundlesRec u canonLowSp frameNat (depth - 1) true
      let uFlat ← flattenSepConj uExp
      let mut hasStackSub := false
      for sub in uFlat.atoms do
        if let some (pA, _, _) := SepTacImpl.asPtsTo? sub then
          if let some (off, _, _) ← matchAddrOffsetExpand? pA canonLowSp then
            if off ≤ frameNat then hasStackSub := true
        else if sub.cleanupAnnotations.isAppOfArity ``ptsToUninit 2 then
          if let some (off, _, _) ← matchAddrOffsetExpand? (sub.cleanupAnnotations.getArg! 0) canonLowSp then
            if off ≤ frameNat then hasStackSub := true
        else if sub.cleanupAnnotations.isAppOfArity ``CalleeSavedAt 2 then
          if let some (off, _, _) ← matchAddrOffsetExpand? (sub.cleanupAnnotations.getArg! 0) canonLowSp then
            if off ≤ frameNat then hasStackSub := true
      if hasStackSub && (← isDefEq cand uExp) then
        return (uExp, true)
  return (cand, false)

/-- Reunite a `frame`-byte stack frame (`ptsTo`, `ptsToU*`, `ptsToUninit`, `CalleeSavedAt`,
    `bupd`-degradable predicates, `@[expose]` frame bundles, and zero-length `ptsToUninit`
    leftovers covering `[origSp - frame, origSp)`) with `StackBelow (origSp - frame) rem` back into
    `StackBelow origSp capOut`. -/
partial def symStackFreeCore (mvarId0 : MVarId) (allowAutoJoin : Bool := true) : MetaM MVarId :=
  withStepperRecDepth do
  mvarId0.withContext do
    let goalTy0 := (← instantiateMVars (← mvarId0.getType)).cleanupAnnotations
    unless goalTy0.isAppOfArity ``Reaches 4 do
      throwError "sym_stack_free: expected `Reaches onExit pc P post` goal"
    let onExit := goalTy0.getArg! 0
    let pc := goalTy0.getArg! 1
    let P0 := goalTy0.getArg! 2
    let post := goalTy0.getArg! 3
    let flat0 ← flattenSepConj P0
    -- Find `StackBelow lowSp remExpr` where `lowSp = origSp - frameBv` (unfolding local `let`s)
    let mut sbInfo0? : Option (Expr × Expr × Nat × Expr) := none
    for i in [0 : flat0.atoms.size] do
      let c := flat0.atoms[i]!.cleanupAnnotations
      if c.isAppOfArity ``StackBelow 2 then
        let rawLowSp := (c.getArg! 0).cleanupAnnotations
        let lowSpRed ← reduceCtorRegProjsM rawLowSp
        let lowSp := (← expandLocalLets lowSpRed).cleanupAnnotations
        let remExpr := c.getArg! 1
        if let some (origSp, subRhs) := asBv64Sub? lowSp then
          if let some frBv ← evalClosedBitVecNat? 64 subRhs then
            let frNat := frBv.toNat
            if frNat > 0 && frNat < 2 ^ 32 then
              sbInfo0? := some (origSp, rawLowSp, frNat, remExpr)
              break
    let some (origSp, lowSp, frameNat, remExpr) := sbInfo0?
      | throwError "sym_stack_free: no `StackBelow (<sp> - <frame>) <rem>` found in spatial precondition"
    let frameExpr := mkNatLit frameNat
    let canonLowSp ← mkAppM ``HSub.hSub #[origSp, mkBv64OfNat frameNat]

    -- Pre-pass: recursively unfold `@[expose]` `SepProp` stack bundles (up to depth 8)
    -- whose body contains pieces inside `[canonLowSp, canonLowSp + frameNat]`
    let mut mvarId := mvarId0
    let mut P := P0
    let mut unfoldedTopAtoms : Array Expr := #[]
    let mut unfoldedBundle := false
    for i in [0 : flat0.atoms.size] do
      let cand := flat0.atoms[i]!
      let (uExp, didUnfold) ← expandStackBundlesRec cand canonLowSp frameNat 8 false
      if didUnfold then
        unfoldedBundle := true
        unfoldedTopAtoms := unfoldedTopAtoms.push uExp
      else
        unfoldedTopAtoms := unfoldedTopAtoms.push cand
    if unfoldedBundle then
      -- `unfoldedTopAtoms` preserves the exact top-level `sepConj` tree of `flat0.atoms`
      -- while replacing each `@[expose]` bundle `cand` by its kernel-defEq unfolding `uExp`;
      -- `flattenSepConj PExp` on the next line then flattens inner `∗` atoms via `sepConj_assoc`.
      let (PExp, _) := unflattenSepBig unfoldedTopAtoms
      let hP0ToExp := mkApp3 (mkConst ``Entails.of_eq) P0 PExp
        (← mkEqTrans flat0.eqProof (unflattenSepBig flat0.atoms).2)
      let mExp ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc PExp post)
      mvarId.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc P0 PExp post hP0ToExp mExp)
      mvarId := mExp.mvarId!
      P := PExp

    let flat ← flattenSepConj P
    let mut sbIdx? : Option Nat := none
    for i in [0 : flat.atoms.size] do
      let c := flat.atoms[i]!.cleanupAnnotations
      if c.isAppOfArity ``StackBelow 2 && (c.getArg! 0).cleanupAnnotations == lowSp then
        sbIdx? := some i
        break
    let some sbIdx := sbIdx?
      | throwError "sym_stack_free: internal lost `StackBelow` atom"

    -- Determine `capOut` and `hCap : remExpr + frameNat = capOut`
    let addCapExpr ← mkAppM ``HAdd.hAdd #[remExpr, frameExpr]
    let (_capOut, hCap) ← (do
      let remC := remExpr.cleanupAnnotations
      if remC.isAppOfArity ``HSub.hSub 6 then
        let capOrig := remC.getArg! 4
        let subK := remC.getArg! 5
        if (← evalClosedNat? subK) == some frameNat then
          let eqProp ← mkEq addCapExpr capOrig
          if let some hEq ← proveNatSideProp? eqProp then
            return (capOrig, hEq)
      if let some nOut ← evalClosedNat? addCapExpr then
        let outLit := mkNatLit nOut
        let hEq := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) outLit
        return (outLit, hEq)
      let hRefl := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) addCapExpr
      return (addCapExpr, hRefl))

    let spToNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) origSp
    let hfGoalProp ← mkAppM ``LE.le #[frameExpr, spToNat]
    let hFrameBound ← (do
      try
        closeStepSideProp `hf hfGoalProp
      catch err =>
        -- Nested `sym_stack_alloc` fallback: combine `h1 : n1 ≤ origSp.toNat` and
        -- `h2 : n2 ≤ (origSp - BitVec.ofNat 64 n1).toNat` when `n1 + n2 = frameNat`
        let mut nestedPrf? : Option Expr := none
        for d1 in (← getLCtx) do
          if nestedPrf?.isNone && !d1.isImplementationDetail then
            let t1 := (← instantiateMVars d1.type).cleanupAnnotations
            if t1.isAppOfArity ``LE.le 4 && (t1.getArg! 3).cleanupAnnotations == spToNat then
              if let some n1 ← evalClosedNat? (t1.getArg! 2) then
                if n1 < frameNat then
                  let n2 := frameNat - n1
                  let midSp ← mkAppM ``HSub.hSub #[origSp, mkBv64OfNat n1]
                  let midToNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) midSp
                  let h2Prop ← mkAppM ``LE.le #[mkNatLit n2, midToNat]
                  if let some h2 ← proveNatSideProp? h2Prop then
                    let hbnd ← mkDecideProof (← mkAppM ``LT.lt #[mkNatLit n1, mkNatLit (2 ^ 64)])
                    let hsum := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) frameExpr
                    nestedPrf? := some (mkAppN (mkConst ``sp_bound_of_nested_sub)
                      #[origSp, mkNatLit n1, mkNatLit n2, frameExpr, d1.toExpr, h2, hbnd, hsum])
        match nestedPrf? with
        | some prf => Pure.pure prf
        | none => throw err)

    -- Helper: search local context for `h : cand ⊢ |==> ptsToUninit rawAddr rawLenE`
    let findLocalBupdUninit? := fun (cand : Expr) => do
      for decl in (← getLCtx) do
        if !decl.isImplementationDetail then
          let ty := (← instantiateMVars decl.type).cleanupAnnotations
          if ty.isAppOfArity ``Entails 2 then
            let lhs := ty.getArg! 0
            let rhs := (ty.getArg! 1).cleanupAnnotations
            if rhs.isAppOfArity ``bupd 1 then
              let inner := (rhs.getArg! 0).cleanupAnnotations
              if inner.isAppOfArity ``ptsToUninit 2 then
                if (← SepTacImpl.matchAtomsNoMVar lhs cand) then
                  return some (inner.getArg! 0, inner.getArg! 1, decl.toExpr)
      Pure.pure none

    -- Collect all spatial frame pieces in `[lowSp, lowSp + frameNat)` plus zero-byte `ptsToUninit`s
    let mut zeroUninits : Array (Nat × Expr × Expr) := #[]
    let mut pieces : Array (Nat × Nat × Nat × StackFreePieceKind × Expr × Expr) := #[]
    -- Pieces at known offsets whose byte length did not reduce statically (`(off, idx, isUninit, bsOrLenE, addr, hSl)`)
    let mut unresolvedPieces : Array (Nat × Nat × Bool × Expr × Expr × Expr) := #[]
    for i in [0 : flat.atoms.size] do
      if i != sbIdx then
        let cand := flat.atoms[i]!
        if let some (pAddr, dq, bs) := SepTacImpl.asPtsTo? cand then
          if (← SepTacImpl.isFullDfrac dq) then
            if let some (off, _, hSl) ← matchAddrOffsetExpand? pAddr canonLowSp then
              if off < frameNat then
                let lenRes? ← (do
                  if let some p ← proveStackByteListLength? bs then
                    return some p
                  let bsExp ← expandLocalLets bs
                  if bsExp != bs then
                    if let some (n, hExp) ← proveStackByteListLength? bsExp then
                      let lenE := mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bs
                      return some (n, ← mkExpectedTypeHint hExp (← mkEq lenE (mkNatLit n)))
                  return none)
                match lenRes? with
                | some (bLen, hBLen) =>
                  if off + bLen ≤ frameNat && bLen > 0 then
                    pieces := pieces.push (off, bLen, i, .ptsTo bs hBLen, pAddr, hSl)
                | none =>
                  unresolvedPieces := unresolvedPieces.push (off, i, false, bs, pAddr, hSl)
        else
          let cc := cand.cleanupAnnotations
          if cc.isAppOfArity ``ptsToUninit 2 then
            let uAddr := cc.getArg! 0
            let uLenE := cc.getArg! 1
            if let some (off, _, hSl) ← matchAddrOffsetExpand? uAddr canonLowSp then
              if let some uLen ← evalClosedNat? uLenE then
                if uLen == 0 && off ≤ frameNat then
                  let hz ← mkExpectedTypeHint
                    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit 0))
                    (← mkEq uLenE (mkNatLit 0))
                  zeroUninits := zeroUninits.push (i, uAddr, hz)
                else if off < frameNat && off + uLen ≤ frameNat && uLen > 0 then
                  pieces := pieces.push (off, uLen, i, .uninit, uAddr, hSl)
              else
                let uLenExp ← expandLocalLets uLenE
                let (uLenSimp, hSimp) ← simpValExpr uLenExp
                if let some uLen ← evalClosedNat? uLenSimp then
                  let hEq ← mkExpectedTypeHint hSimp (← mkEq uLenE (mkNatLit uLen))
                  if uLen == 0 && off ≤ frameNat then
                    zeroUninits := zeroUninits.push (i, uAddr, hEq)
                  else if off < frameNat && off + uLen ≤ frameNat && uLen > 0 then
                    let hBupd := mkApp (mkConst ``bupd_intro) cand
                    pieces := pieces.push (off, uLen, i, .bupd uLenE hBupd hEq, uAddr, hSl)
                else if off ≤ frameNat then
                  unresolvedPieces := unresolvedPieces.push (off, i, true, uLenE, uAddr, hSl)
          else if cc.isAppOfArity ``CalleeSavedAt 2 then
            let cAddr := cc.getArg! 0
            let cVals := cc.getArg! 1
            if let some (off, _, hSl) ← matchAddrOffsetExpand? cAddr canonLowSp then
              if off < frameNat then
                let csBytes := mkApp (mkConst ``CalleeSavedBytes) cVals
                if let some (cLen, hCLen) ← proveStackByteListLength? csBytes then
                  if off + cLen ≤ frameNat && cLen > 0 then
                    let hBupd := mkApp4 (mkConst ``stackFrame_calleeSaved_to_uninit_len)
                      cAddr cVals (mkNatLit cLen) hCLen
                    let hLenRefl := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit cLen)
                    pieces := pieces.push (off, cLen, i, .bupd (mkNatLit cLen) hBupd hLenRefl, cAddr, hSl)
          else if let some (bAddr, bLenE, hBupd) ← findLocalBupdUninit? cand then
            if let some (off, _, hSl) ← matchAddrOffsetExpand? bAddr canonLowSp then
              if let some bLen ← evalClosedNat? bLenE then
                if off < frameNat && off + bLen ≤ frameNat && bLen > 0 then
                  let hBLen ← mkExpectedTypeHint
                    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit bLen))
                    (← mkEq bLenE (mkNatLit bLen))
                  pieces := pieces.push (off, bLen, i, .bupd bLenE hBupd hBLen, bAddr, hSl)

    -- Fallback length check for pieces whose length was not statically closed:
    -- test against `0` (for `ptsToUninit`) or the exact remaining gap to the next piece / `frameNat`.
    if !unresolvedPieces.isEmpty then
      for (off, idxU, isUninit, bsOrLenE, addrU, hSlU) in unresolvedPieces do
        let mut resolved := false
        if isUninit && off ≤ frameNat then
          if let some hz ← SepTacImpl.withCappedHeartbeats? 15000 (do
              let eq0 ← mkEq bsOrLenE (mkNatLit 0)
              proveNatSideProp? eq0) then
            zeroUninits := zeroUninits.push (idxU, addrU, hz)
            resolved := true
        if !resolved && off < frameNat then
          let mut nextOff := frameNat
          for (pOff, _, _, _, _, _) in pieces do
            if pOff > off && pOff < nextOff then
              nextOff := pOff
          for (uOff, _, _, _, _, _) in unresolvedPieces do
            if uOff > off && uOff < nextOff then
              nextOff := uOff
          let candLen := nextOff - off
          if candLen > 0 then
            let lenLhs :=
              if isUninit then bsOrLenE
              else mkApp2 (mkConst ``List.length [Level.zero]) bv8Type bsOrLenE
            if let some hEq ← SepTacImpl.withCappedHeartbeats? 15000 (do
                let eqP ← mkEq lenLhs (mkNatLit candLen)
                proveNatSideProp? eqP) then
              if isUninit then
                let hBupd := mkApp (mkConst ``bupd_intro) flat.atoms[idxU]!
                pieces := pieces.push (off, candLen, idxU, .bupd bsOrLenE hBupd hEq, addrU, hSlU)
              else
                pieces := pieces.push (off, candLen, idxU, .ptsTo bsOrLenE hEq, addrU, hSlU)

    let sorted := pieces.qsort (fun a b => a.1 < b.1)
    -- Verify exact partition `0 .. frameNat`
    let mut expectedOff := 0
    let mut gapErr? : Option (Nat × Nat) := none
    for (off, len, _, _, _, _) in sorted do
      if off != expectedOff then
        gapErr? := some (expectedOff, off)
        break
      expectedOff := expectedOff + len
    if gapErr?.isSome || expectedOff != frameNat then
      if allowAutoJoin then
        let savedJoin ← saveState
        try
          let gs ← StackFrameImpl.stackFrameJoinCore mvarId (some canonLowSp)
          if gs.length == 1 then
            return (← symStackFreeCore gs.head! (allowAutoJoin := false))
          restoreState savedJoin
        catch _ =>
          restoreState savedJoin
      match gapErr? with
      | some (expOff, nextPieceOff) =>
        let spansStr := ", ".intercalate
          (sorted.toList.map fun (off, len, _, _, _, _) => s!"({off}, {len})")
        throwError "sym_stack_free: gap or overlap at offset {expOff} in {frameNat}-byte stack frame (next piece at {nextPieceOff}; collected spans: [{spansStr}])"
      | none =>
        throwError "sym_stack_free: collected {expectedOff} of {frameNat} bytes for stack frame at `{canonLowSp}`"

    -- Fast path 1: single `ptsTo`/`ptsToUninit` piece with no zero-byte leftovers
    if sorted.size == 1 && zeroUninits.isEmpty then
      let (_, _, pIdx, kind, pAddr, _) := sorted[0]!
      if lowSp == canonLowSp && pAddr.cleanupAnnotations == canonLowSp.cleanupAnnotations then
        match kind with
        | .ptsTo _ hLen =>
          let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pc pc none P post
            #[flat.atoms[sbIdx]!, flat.atoms[pIdx]!] flat.atoms #[sbIdx, pIdx]
          let contGoal ← applyStepLemma arrGoal ``Reaches.free_stack_frame_eq
            #[(`hlen, hLen), (`hf, hFrameBound), (`hcap, hCap)]
          return (← finishStepCont contGoal (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true))
        | .uninit =>
          let (arrGoal, _) ← rearrangeReachesGoal mvarId onExit pc pc none P post
            #[flat.atoms[sbIdx]!, flat.atoms[pIdx]!] flat.atoms #[sbIdx, pIdx]
          let contGoal ← applyStepLemma arrGoal ``Reaches.free_stack_frame_uninit_eq
            #[(`hf, hFrameBound), (`hcap, hCap)]
          return (← finishStepCont contGoal (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true))
        | .bupd _ _ _ => Pure.pure ()

    -- General multi-piece / `bupd` / zero-`ptsToUninit` / non-canonical address path:
    -- Arrange `(zero_0 ∗ ... ∗ piece_0 ∗ ... ∗ piece_{k-1} ∗ StackBelow canonLowSp remExpr ∗ R)`,
    -- drop any zero-byte `ptsToUninit`s, convert each piece to `ptsToUninit`, and coalesce!
    let mut frontAtoms : Array Expr := #[]
    let mut consumed : Array Nat := #[sbIdx]
    for (zIdx, _, _) in zeroUninits do
      frontAtoms := frontAtoms.push flat.atoms[zIdx]!
      consumed := consumed.push zIdx
    for (_, _, pIdx, _, _, _) in sorted do
      frontAtoms := frontAtoms.push flat.atoms[pIdx]!
      consumed := consumed.push pIdx
    let sbCanonAtom := mkApp2 (mkConst ``StackBelow) canonLowSp remExpr
    frontAtoms := frontAtoms.push sbCanonAtom
    let mut remFrameAtoms : Array Expr := #[]
    for i in [0 : flat.atoms.size] do
      if !consumed.contains i then
        remFrameAtoms := remFrameAtoms.push flat.atoms[i]!
    let (frameR, _) := unflattenSepBig remFrameAtoms
    let tailWithSb := mkApp2 (mkConst ``sepConj) sbCanonAtom frameR

    let (arr0, _) ← rearrangeReachesGoal mvarId onExit pc pc none P post
      frontAtoms flat.atoms consumed

    -- Drop leading zero-byte `ptsToUninit` atoms
    let mut curGoal := arr0
    let mut pieceAtoms : Array Expr := #[]
    for (_, _, pIdx, _, _, _) in sorted do
      pieceAtoms := pieceAtoms.push flat.atoms[pIdx]!
    for zStep in [0 : zeroUninits.size] do
      let (zIdx, zAddr, hz) := zeroUninits[zStep]!
      let zLenE := flat.atoms[zIdx]!.cleanupAnnotations.getArg! 1
      let mut remZ : Array Expr := #[]
      for j in [zStep + 1 : zeroUninits.size] do
        remZ := remZ.push flat.atoms[zeroUninits[j]!.1]!
      let restZ := mkRightSepChain (remZ ++ pieceAtoms) tailWithSb
      let mZ ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc restZ post)
      curGoal.assign (mkAppN (mkConst ``Reaches.drop_uninit_zero_head)
        #[onExit, pc, zAddr, zLenE, restZ, post, hz, mZ])
      curGoal := mZ.mvarId!

    -- Helper to compute canonical piece address `canonLowSp + BitVec.ofNat 64 off` (or `canonLowSp` when `off = 0`)
    let mkPieceUninit := fun (off len : Nat) => do
      let a ← if off == 0 then Pure.pure canonLowSp else mkAppM ``HAdd.hAdd #[canonLowSp, mkBv64OfNat off]
      Pure.pure (a, mkApp2 (mkConst ``ptsToUninit) a (mkNatLit len))

    -- Convert piece 0 to `ptsToUninit canonLowSp len_0` if needed
    let mut uninitTailAtoms : Array Expr := #[]
    for idxP in [1 : sorted.size] do
      uninitTailAtoms := uninitTailAtoms.push flat.atoms[sorted[idxP]!.2.2.1]!
    let restAfter0 := mkRightSepChain uninitTailAtoms tailWithSb

    let (_, len0, pIdx0, kind0, pAddr0, hSl0) := sorted[0]!
    let hAddr0 ←
      if pAddr0.cleanupAnnotations == canonLowSp.cleanupAnnotations then
        Pure.pure (mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Type canonLowSp)
      else
        mkEqTrans hSl0 (mkApp (mkConst ``atomAddr_add_zero) canonLowSp)
    match kind0 with
    | .ptsTo bs0 hLen0 =>
      let u0 := mkApp2 (mkConst ``ptsToUninit) canonLowSp (mkNatLit len0)
      let nextPre := mkApp2 (mkConst ``sepConj) u0 restAfter0
      let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc nextPre post)
      curGoal.assign (mkAppN (mkConst ``Reaches.uninit_of_ptsTo_head)
        #[onExit, pc, pAddr0, canonLowSp, bs0, mkNatLit len0, restAfter0, post, hAddr0, hLen0, mNext])
      curGoal := mNext.mvarId!
    | .bupd rawLen0 hBupd0 hLen0 =>
      let u0 := mkApp2 (mkConst ``ptsToUninit) canonLowSp (mkNatLit len0)
      let nextPre := mkApp2 (mkConst ``sepConj) u0 restAfter0
      let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc nextPre post)
      curGoal.assign (mkAppN (mkConst ``Reaches.uninit_of_bupd_head)
        #[onExit, pc, flat.atoms[pIdx0]!, pAddr0, canonLowSp, rawLen0, mkNatLit len0,
          restAfter0, post, hBupd0, hAddr0, hLen0, mNext])
      curGoal := mNext.mvarId!
    | .uninit =>
      if pAddr0.cleanupAnnotations != canonLowSp.cleanupAnnotations then
        let u0 := mkApp2 (mkConst ``ptsToUninit) canonLowSp (mkNatLit len0)
        let nextPre := mkApp2 (mkConst ``sepConj) u0 restAfter0
        let curPre := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations.getArg! 2
        let fnU ← withLocalDeclD `_ua bv64Type fun z =>
          mkLambdaFVars #[z] (mkApp2 (mkConst ``sepConj) (mkApp2 (mkConst ``ptsToUninit) z (mkNatLit len0)) restAfter0)
        let hPreEq ← mkCongrArg fnU hAddr0
        let hImp := mkApp3 (mkConst ``Entails.of_eq) curPre nextPre hPreEq
        let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc nextPre post)
        curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc curPre nextPre post hImp mNext)
        curGoal := mNext.mvarId!

    -- Merge pieces `1 .. sorted.size - 1` into `ptsToUninit canonLowSp accLen`
    let mut accLen := len0
    for idxP in [1 : sorted.size] do
      let (offK, lenK, pIdxK, kindK, pAddrK, hSlK) := sorted[idxP]!
      let origAtomK := flat.atoms[pIdxK]!
      let mut remAfterK : Array Expr := #[]
      for j in [idxP + 1 : sorted.size] do
        remAfterK := remAfterK.push flat.atoms[sorted[j]!.2.2.1]!
      let tailAfterK := mkRightSepChain remAfterK tailWithSb
      let uAcc := mkApp2 (mkConst ``ptsToUninit) canonLowSp (mkNatLit accLen)
      let (canonAddrK, uK) ← mkPieceUninit offK lenK
      let convertedToCanon ← match kindK with
        | .ptsTo bsK hLenK =>
          let curPre := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations.getArg! 2
          let swappedPre := mkApp2 (mkConst ``sepConj) origAtomK (mkApp2 (mkConst ``sepConj) uAcc tailAfterK)
          let some hSwap1 ← SepTacImpl.proveSepPermEntails curPre swappedPre
            | throwError "sym_stack_free: internal swap1 failed"
          let mSw1 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc swappedPre post)
          curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc curPre swappedPre post hSwap1 mSw1)
          let convPre := mkApp2 (mkConst ``sepConj) uK (mkApp2 (mkConst ``sepConj) uAcc tailAfterK)
          let mConv ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc convPre post)
          mSw1.mvarId!.assign (mkAppN (mkConst ``Reaches.uninit_of_ptsTo_head)
            #[onExit, pc, pAddrK, canonAddrK, bsK, mkNatLit lenK,
              mkApp2 (mkConst ``sepConj) uAcc tailAfterK, post, hSlK, hLenK, mConv])
          let unswappedPre := mkApp2 (mkConst ``sepConj) uAcc (mkApp2 (mkConst ``sepConj) uK tailAfterK)
          let some hSwap2 ← SepTacImpl.proveSepPermEntails convPre unswappedPre
            | throwError "sym_stack_free: internal swap2 failed"
          let mSw2 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc unswappedPre post)
          mConv.mvarId!.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc convPre unswappedPre post hSwap2 mSw2)
          curGoal := mSw2.mvarId!
          Pure.pure true
        | .bupd rawLenK hBupdK hLenK =>
          let curPre := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations.getArg! 2
          let swappedPre := mkApp2 (mkConst ``sepConj) origAtomK (mkApp2 (mkConst ``sepConj) uAcc tailAfterK)
          let some hSwap1 ← SepTacImpl.proveSepPermEntails curPre swappedPre
            | throwError "sym_stack_free: internal swap1 failed"
          let mSw1 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc swappedPre post)
          curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc curPre swappedPre post hSwap1 mSw1)
          let convPre := mkApp2 (mkConst ``sepConj) uK (mkApp2 (mkConst ``sepConj) uAcc tailAfterK)
          let mConv ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc convPre post)
          mSw1.mvarId!.assign (mkAppN (mkConst ``Reaches.uninit_of_bupd_head)
            #[onExit, pc, origAtomK, pAddrK, canonAddrK, rawLenK, mkNatLit lenK,
              mkApp2 (mkConst ``sepConj) uAcc tailAfterK, post, hBupdK, hSlK, hLenK, mConv])
          let unswappedPre := mkApp2 (mkConst ``sepConj) uAcc (mkApp2 (mkConst ``sepConj) uK tailAfterK)
          let some hSwap2 ← SepTacImpl.proveSepPermEntails convPre unswappedPre
            | throwError "sym_stack_free: internal swap2 failed"
          let mSw2 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc unswappedPre post)
          mConv.mvarId!.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc convPre unswappedPre post hSwap2 mSw2)
          curGoal := mSw2.mvarId!
          Pure.pure true
        | .uninit =>
          Pure.pure false
      let newSum := accLen + lenK
      let hSum ← mkDecideProof (← mkEq (← mkAppM ``HAdd.hAdd #[mkNatLit accLen, mkNatLit lenK]) (mkNatLit newSum))
      let hBnd64 ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit newSum, mkNatLit (2 ^ 64)])
      let mergedPre := mkApp2 (mkConst ``sepConj)
        (mkApp2 (mkConst ``ptsToUninit) canonLowSp (mkNatLit newSum)) tailAfterK
      let addrNextActual := if convertedToCanon then canonAddrK else pAddrK
      let hNextEq := if convertedToCanon then
        mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Type canonAddrK
      else
        hSlK
      let mMerged ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc mergedPre post)
      curGoal.assign (mkAppN (mkConst ``Reaches.merge_uninit_head)
        #[onExit, pc, canonLowSp, addrNextActual, mkNatLit accLen, mkNatLit lenK, mkNatLit newSum,
          tailAfterK, post, hNextEq, hSum, hBnd64, mMerged])
      curGoal := mMerged.mvarId!
      accLen := newSum

    -- Now `curGoal` has `(ptsToUninit canonLowSp frameNat ∗ StackBelow canonLowSp remExpr ∗ frameR)`!
    -- Swap the first two atoms and apply `Reaches.free_stack_frame_uninit_eq`!
    let preMerged := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations.getArg! 2
    let readyPre := mkApp2 (mkConst ``sepConj) sbCanonAtom
      (mkApp2 (mkConst ``sepConj) (mkApp2 (mkConst ``ptsToUninit) canonLowSp frameExpr) frameR)
    let some hReady ← SepTacImpl.proveSepPermEntails preMerged readyPre
      | throwError "sym_stack_free: internal final permutation failed"
    let mReady ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc readyPre post)
    curGoal.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc preMerged readyPre post hReady mReady)
    let contGoal ← applyStepLemma mReady.mvarId! ``Reaches.free_stack_frame_uninit_eq
      #[(`hf, hFrameBound), (`hcap, hCap)]
    finishStepCont contGoal (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true)

/-- Close a subroutine return goal (`Reaches.ret` + `CalleeSavedPreserved` + `sep_frame`),
    automatically stepping `RET` first if `pc` is still at the `RET` instruction in `CodeAtomLoaded`. -/
def symRetCore (mvarId : MVarId) : MetaM (List MVarId) :=
  withStepperRecDepth do
  let mut curGoal ← normGoalRegsInPlace mvarId (etaBareFVar := false)
  -- If `pc` is still at a `RET` instruction inside `CodeAtomLoaded`, step `RET` first!
  curGoal ← curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    if gTy.isAppOfArity ``Reaches 4 then
      let pc0 := gTy.getArg! 1
      let P0 := gTy.getArg! 2
      if let some (plE, atomIdE, curOff, _) ← parseAtomPc? pc0 then
        let flat0 ← flattenSepConj P0
        if let some (atomE, _, _, _, _, range0?) ←
            (try some <$> resolveCodeAtomOrRangeAndCtx flat0.atoms plE atomIdE curOff 4 none catch _ => Pure.pure none) then
          let w0 := mkWordExprForCode atomE curOff range0?
          let wDecode ← match (← evalClosedBitVecNat? 32 w0) with
            | some wBv => Pure.pure (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wBv.toNat))
            | none => Pure.pure w0
          let decW ← whnf (mkApp (mkConst ``Arm64.decode) wDecode)
          if decW.isAppOfArity ``Option.some 2 &&
             (decW.getArg! 1).cleanupAnnotations.isAppOfArity ``Arm64.Instr.ret 1 then
            return (← symStepCore curGoal)
    return curGoal

  curGoal.withContext do
    let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_ret: expected `Reaches onExit pc P post` goal, got:\n  {goalTy}"
    let onExit := goalTy.getArg! 0
    let pc := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let flat ← flattenSepConj P
    let (_, rbExpr) ← findRegsOwnInAtoms flat.atoms #[]

    -- Inspect `post`: `fun pc' => ⌜pc' = targetPc⌝ ∗ ∃ₛ rb', ⌜CalleeSavedPreserved[For fl] rb0 rb'⌝ ∗ regsOwn rb' ∗ Q rb'`
    let postLam ← withReducible (whnf post)
    let .lam _ _ postBody _ := postLam
      | throwError "sym_ret: expected postcondition lambda `fun pc' => ...`, got `{post}`"
    let some (flavorExpr, rb0Expr) := extractCalleeSavedTarget? postBody
      | throwError "sym_ret: postcondition does not match `AbiCallOk` shape (`CalleeSavedPreserved[For ...] rb0 rb'`)"

    -- Extract `targetPc` and `Q : MachineRegs → SepProp` by unifying with `Reaches.retFor`'s conclusion
    let retInfo ← getConstInfo ``Reaches.retFor
    let retUs ← mkFreshLevelMVarsFor retInfo
    let retConst := mkConst ``Reaches.retFor retUs
    let retTy := retInfo.instantiateTypeLevelParams retUs
    let (rxs, _, rConcl) ← forallMetaTelescope retTy
    -- `rxs`: `{onExit}`, `{pc}`, `{targetPc}`, `{flavor}`, `{rb0}`, `{rb}`, `{P}`, `{Q}`, `(hpc)`, `(hcs)`, `(hframe)`
    rxs[0]!.mvarId!.assign onExit
    rxs[1]!.mvarId!.assign pc
    rxs[3]!.mvarId!.assign flavorExpr
    rxs[4]!.mvarId!.assign rb0Expr
    rxs[5]!.mvarId!.assign rbExpr
    rxs[6]!.mvarId!.assign P
    unless (← isDefEq rConcl goalTy) do
      throwError "sym_ret: goal does not match `Reaches.ret` shape:\n  {goalTy}"
    let hpcProp ← instantiateMVars (← rxs[8]!.mvarId!.getType)
    let hpcPrf ← closeStepSideProp `hpc hpcProp
    rxs[8]!.mvarId!.assign hpcPrf
    let hcsPrf ← proveCalleeSavedPreservedFor flavorExpr rb0Expr rbExpr
    rxs[9]!.mvarId!.assign hcsPrf
    let frameGoal := rxs[10]!.mvarId!
    frameGoal.setKind .syntheticOpaque
    curGoal.assign (← instantiateMVars (mkAppN retConst rxs))

    -- Simplify `Q rbExpr` on the RHS of `frameGoal : P ⊢ |==> (regsOwn rbExpr ∗ Q rbExpr)`
    frameGoal.withContext do
      let fgTy := (← instantiateMVars (← frameGoal.getType)).cleanupAnnotations
      -- `Entails P (bupd rhsSep)`
      let bupdRhs := (fgTy.getArg! 1).cleanupAnnotations
      let innerRhs := bupdRhs.getArg! 0
      let sCtx ← buildAbiSpecSimpCtx innerRhs
      let (rhsClean, hRhsEq) ← simpAbiSpecExpr innerRhs sCtx
      let mut gFrame := frameGoal
      if rhsClean != innerRhs then
        let mClean ← mkFreshExprSyntheticOpaqueMVar
          (mkApp2 (mkConst ``Entails) P (mkApp (mkConst ``bupd) rhsClean))
        gFrame.assign (mkApp5 (mkConst ``entails_bupd_rhs_eq)
          P innerRhs rhsClean hRhsEq mClean)
        gFrame := mClean.mvarId!
      sepFrameCore gFrame

/-- Recursively locate the outermost `A ∨ₛ B` (`sepOr`) inside `e : SepProp` (penetrating `sepConj`,
    `sepExists`, and exposed `AbiSpec` projections/combinators) and return `(e', hImp : e' ⊢ e)`
    selecting `A` (`isLeft = true`) or `B` (`isLeft = false`). -/
partial def selectSepOrInSepProp (isLeft : Bool) (e : Expr) (allowSimp : Bool := true) :
    MetaM (Option (Expr × Expr)) := do
  let ec := (← instantiateMVars e).cleanupAnnotations
  if ec.isAppOfArity ``sepOr 2 then
    let a := ec.getArg! 0
    let b := ec.getArg! 1
    if isLeft then
      return some (a, mkApp2 (mkConst ``sepOr_intro_left) a b)
    else
      return some (b, mkApp2 (mkConst ``sepOr_intro_right) a b)
  if ec.isAppOfArity ``sepConj 2 then
    let p := ec.getArg! 0
    let q := ec.getArg! 1
    if let some (p', hp) ← selectSepOrInSepProp isLeft p allowSimp then
      return some (mkApp2 (mkConst ``sepConj) p' q,
        mkApp4 (mkConst ``sepConj_mono_left) p' p q hp)
    if let some (q', hq) ← selectSepOrInSepProp isLeft q allowSimp then
      return some (mkApp2 (mkConst ``sepConj) p q',
        mkApp4 (mkConst ``sepConj_mono_right) p q' q hq)
    return none
  if ec.isAppOfArity ``sepExists 2 then
    let u := ec.getAppFn.constLevels![0]!
    let dom := ec.getArg! 0
    let fn := ec.getArg! 1
    let nm := match fn.cleanupAnnotations with | .lam n _ _ _ => n | _ => `_x
    return (← withLocalDeclD nm dom fun x => do
      let body := fn.beta #[x]
      let some (body', hBody) ← selectSepOrInSepProp isLeft body allowSimp
        | return none
      let fn' ← mkLambdaFVars #[x] body'
      let hAll ← mkLambdaFVars #[x] hBody
      return some (mkApp2 (mkConst ``sepExists [u]) dom fn',
        mkApp4 (mkConst ``sepExists_mono [u]) dom fn' fn hAll))
  if allowSimp then
    let sCtx ← buildAbiSpecSimpCtx ec
    let (eSimp, hSimp) ← simpAbiSpecExpr ec sCtx
    if eSimp != ec then
      if let some (e', h') ← selectSepOrInSepProp isLeft eSimp false then
        let hBack := mkApp3 (mkConst ``Entails.of_eq) eSimp ec (← mkEqSymm hSimp)
        return some (e', mkApp5 (mkConst ``Entails.trans) e' eSimp ec h' hBack)
  return none

/-- Select the left (`isLeft = true`) or right (`isLeft = false`) branch of `∨ₛ` inside the
    postcondition of a `Reaches onExit pc P post` goal. -/
def symOrPostCore (mvarId : MVarId) (isLeft : Bool) : MetaM MVarId :=
  withStepperRecDepth do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_or_{if isLeft then "left" else "right"}: expected `Reaches onExit pc P post` goal"
    let onExit := goalTy.getArg! 0
    let pc := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    let postLam ← withReducible (whnf post)
    let pcName := match postLam with | .lam n _ _ _ => n | _ => `pc'
    let res? ← withLocalDeclD pcName bv64Type fun pcVar => do
      let body := postLam.beta #[pcVar]
      let some (body', hImp) ← selectSepOrInSepProp isLeft body true
        | return none
      let post' ← mkLambdaFVars #[pcVar] body'
      let hMono ← mkLambdaFVars #[pcVar] hImp
      return some (post', hMono)
    let some (post', hMono) := res?
      | throwError "sym_or_{if isLeft then "left" else "right"}: no `∨ₛ` (`sepOr`) found in `Reaches` postcondition `{post}`"
    let mSub ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc P post')
    mvarId.assign (mkApp7 (mkConst ``Reaches.mono_post) onExit pc P post post' hMono mSub)
    return mSub.mvarId!

/-- Case-split the first `A ∨ₛ B` atom in the spatial precondition `P` of `Reaches onExit pc P post`. -/
def symSplitOrPreCore (mvarId : MVarId) : MetaM (List MVarId) :=
  withStepperRecDepth do
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      throwError "sym_split_or: expected `Reaches onExit pc P post` goal"
    let onExit := goalTy.getArg! 0
    let pc := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3
    if P.cleanupAnnotations.isAppOfArity ``sepOr 2 then
      let a := P.cleanupAnnotations.getArg! 0
      let b := P.cleanupAnnotations.getArg! 1
      let m1 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc a post)
      let m2 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc b post)
      mvarId.assign (← mkAppM ``Reaches.or_left #[m1, m2])
      return [m1.mvarId!, m2.mvarId!]
    let flat ← flattenSepConj P
    let mut found? : Option Expr := none
    for atom in flat.atoms do
      if atom.cleanupAnnotations.isAppOfArity ``sepOr 2 then
        found? := some atom
        break
    let some orAtom := found?
      | throwError "sym_split_or: no `∨ₛ` (`sepOr`) atom found in spatial precondition `{P}`"
    let a := orAtom.cleanupAnnotations.getArg! 0
    let b := orAtom.cleanupAnnotations.getArg! 1
    let pull ← pullAtomsToFront P orAtom false
    let R := pull.frameExpr
    let pulledP := mkApp2 (mkConst ``sepConj) (mkApp2 (mkConst ``sepOr) a b) R
    let p1 := mkApp2 (mkConst ``sepConj) a R
    let p2 := mkApp2 (mkConst ``sepConj) b R
    let m1 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc p1 post)
    let m2 ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc p2 post)
    let hOr := mkApp8 (mkConst ``Reaches.or_sep_left) onExit pc a b R post m1 m2
    let hImp := mkApp3 (mkConst ``Entails.of_eq) P pulledP pull.eqProof
    mvarId.assign (mkApp7 (mkConst ``Reaches.mono_pre) onExit pc P pulledP post hImp hOr)
    let g1 ← finishStepCont m1.mvarId! (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true)
    let g2 ← finishStepCont m2.mvarId! (mkBv64OfNat 0) 0 (normPcAndRegs := false) (reassocPre := true)
    return [g1, g2]

end SymExecImpl

/-! ### 2.11 Public `MetaM` Exports & Interactive Tactic Syntax -/

/-- Normalize a `MachineRegs` expression (`writeReg64`, `writeReg32`, `setPState`, `{ rb with ... }`,
    or bare `rb`) in `O(1)` per untouched register into a flat `MachineRegs.mk ... (SimdRegs.mk ...)`
    constructor term, returning `(rbNorm, hEq : rb = rbNorm)`. -/
abbrev normMachineRegs (rb : Lean.Expr) : Lean.MetaM (Lean.Expr × Lean.Expr) :=
  SymExecImpl.normMachineRegsCore rb

/-- `norm_regs` normalizes `regsOwn rb` in-place inside a `Reaches` goal to a flat 36-field
    `MachineRegs.mk ... (SimdRegs.mk ...)` term (expanding `{ rb with ... }`, `writeReg*`,
    reducible `abbrev`s, and bare `MachineRegs` variables).

    - **`MachineRegs` field layout:** NZCV flags are at `rb.pstate` (not `.nzcv`), SIMD registers
      are at `rb.simd.v0 .. rb.simd.v31` (not `rb.v0`), and `pc` is an external parameter of
      `Reaches onExit pc P post` (not a field of `MachineRegs`).
    - Prefer `norm_regs`, `sym_bind_regs`, or `sym_latch_regs` over manual `cases rb` / `rcases rb`. -/
syntax (name := normRegsTac) "norm_regs" : tactic

@[tactic normRegsTac]
def evalNormRegs : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let g' ← SymExecImpl.withStepperRecDepth <| SymExecImpl.withDeepSliceMode <|
    SymExecImpl.normGoalRegsInPlace g (etaBareFVar := true)
  replaceMainGoal [g']

/-- `sym_step` steps one logical instruction (or 2-word `adrpAdd` / `gotPair` relocation pair) at
    `pc` inside a `Reaches onExit pc P post` goal, updating spatial resources and normalizing
    `MachineRegs` to `MachineRegs.mk` (also splits `STXR*`/`STLXR*` with `exclFuel k` into
    `[ok, fail]` subgoals like `sym_stxr`).

    - **Pitfalls:** Requires a `Reaches` goal (not a `SepProp` `⊢` entailment), 16-byte SP alignment
      `(hsp : rb.sp.toNat % 16 = 0)` for SP-relative accesses, and split stack slots (`stack_frame split`)
      before non-canonical writes into `ptsToUninit`. Stops on calls (`sym_call`), symbolic branches
      (`sym_branch`), or `RET` (`sym_ret`).
    - **Never** run bare `dsimp only` (without `[...]`) on a `Reaches` goal (it unfolds
      `CodeAtomLoaded` byte lists); write `dsimp only []` or `dsimp only [mySpec]`. -/
syntax (name := symStepTac) "sym_step" : tactic

@[tactic symStepTac]
def evalSymStep : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let saved ← saveState
  try
    let g' ← SymExecImpl.symStepCore g
    replaceMainGoal [g']
  catch err =>
    let msg ← err.toMessageData.toString
    if (msg.splitOn "use sym_stxr").length > 1 then
      restoreState saved
      let gs ← SymExecImpl.symStxrCore g `hk
      replaceMainGoal gs
    else
      throw err

/-- `sym_stxr [<hId>]` steps an `STXR*` / `STLXR*` exclusive-store instruction at `pc` against
    writable `ptsTo ... .full` or `ptsToUninit` and `exclFuel k`, splitting into `[ok, fail]`
    subgoals and introducing `<hId> : 0 < k` (`default := hk`) in the spurious-failure subgoal. -/
syntax (name := symStxrTac) "sym_stxr" (ppSpace colGt ident)? : tactic

@[tactic symStxrTac]
def evalSymStxr : Tactic := fun stx => withRef stx <| withMainContext do
  let hName ← match stx with
    | `(tactic| sym_stxr $id:ident) => Pure.pure id.getId
    | `(tactic| sym_stxr) => Pure.pure `hk
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let gs ← SymExecImpl.symStxrCore g hName
  replaceMainGoal gs

/-- `sym_steps [<n>]` steps up to `<n>` (`default := 100`) straight-line instructions, stopping
    cleanly at unresolved conditional branches (`sym_branch`), `.call26`/`.jump26`/`BLR`/`BR` calls
    (`sym_call`), `SVC`, or `RET` (`sym_ret`). For long unrolled arithmetic/SIMD blocks (`> 64`
    instructions), prefer `sym_chunk_steps` or `sym_cuts` to prevent expression-DAG blowup. -/
syntax (name := symStepsTac) "sym_steps" (ppSpace colGt num)? : tactic

/-- `sym_steps to <off> [<maxN>]` steps straight-line instructions (`default max := 200`) until
    `pc` reaches atom byte offset `pl.atomAddr atom.id + <off>`, or stops earlier at a symbolic
    branch, call, `SVC`, or `RET`. -/
syntax (name := symStepsToTac) "sym_steps" ppSpace colGt &"to" ppSpace colGt num (ppSpace colGt num)? : tactic

@[tactic symStepsTac]
def evalSymSteps : Tactic := fun stx => withRef stx <| withMainContext do
  let maxN ← match stx with
    | `(tactic| sym_steps $n:num) => Pure.pure n.getNat
    | `(tactic| sym_steps) => Pure.pure 100
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← SymExecImpl.symStepsCore g maxN
  replaceMainGoal [g']

@[tactic symStepsToTac]
def evalSymStepsTo : Tactic := fun stx => withRef stx <| withMainContext do
  let (stopOff, maxN) ← match stx with
    | `(tactic| sym_steps to $off:num $n:num) => Pure.pure (off.getNat, n.getNat)
    | `(tactic| sym_steps to $off:num) => Pure.pure (off.getNat, 200)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← SymExecImpl.symBlockCore g (some stopOff) maxN
  replaceMainGoal [g']

/-- `sym_steps! [<n>]` runs `sym_steps` with `carbon.stepper.autoStepSymCcmp := true` and
    `carbon.stepper.symReadSlice := true`, stepping straight through symbolic-flag `CCMP`/`CCMN`
    instructions and symbolic-offset `ptsTo`/`RODataAtomLoaded` sub-slice reads. -/
syntax (name := symStepsBangTac) "sym_steps!" (ppSpace colGt num)? : tactic

/-- `sym_steps! to <off> [<maxN>]` runs `sym_steps to <off>` with
    `carbon.stepper.autoStepSymCcmp := true` and `carbon.stepper.symReadSlice := true`. -/
syntax (name := symStepsBangToTac) "sym_steps!" ppSpace colGt &"to" ppSpace colGt num (ppSpace colGt num)? : tactic

@[tactic symStepsBangTac]
def evalSymStepsBang : Tactic := fun stx => withRef stx <| withMainContext do
  let maxN ← match stx with
    | `(tactic| sym_steps! $n:num) => Pure.pure n.getNat
    | `(tactic| sym_steps!) => Pure.pure 100
    | _ => throwUnsupportedSyntax
  withOptions (fun opts =>
    (opts.setBool `carbon.stepper.autoStepSymCcmp true).setBool `carbon.stepper.symReadSlice true) do
    let g ← getMainGoal
    let g' ← SymExecImpl.symStepsCore g maxN
    replaceMainGoal [g']

@[tactic symStepsBangToTac]
def evalSymStepsBangTo : Tactic := fun stx => withRef stx <| withMainContext do
  let (stopOff, maxN) ← match stx with
    | `(tactic| sym_steps! to $off:num $n:num) => Pure.pure (off.getNat, n.getNat)
    | `(tactic| sym_steps! to $off:num) => Pure.pure (off.getNat, 200)
    | _ => throwUnsupportedSyntax
  withOptions (fun opts =>
    (opts.setBool `carbon.stepper.autoStepSymCcmp true).setBool `carbon.stepper.symReadSlice true) do
    let g ← getMainGoal
    let g' ← SymExecImpl.symBlockCore g (some stopOff) maxN
    replaceMainGoal [g']

/-- `sym_block [<n>]` normalizes `regsOwn` upfront and steps a basic block (`default max := 200`)
    through pure ops, memory loads/stores (including `.rodata` `.abs64` pointer loads from
    `RODataAtomLoaded` and adjacent `LDP`/`STP` pairs), and deterministic intra-atom jumps,
    stopping cleanly at symbolic branches (`sym_branch`), `.call26`/`.jump26`/`BLR`/`BR` calls
    (`sym_call`), `SVC`, or `RET` (`sym_ret`). -/
syntax (name := symBlockTac) "sym_block" (ppSpace colGt num)? : tactic

/-- `sym_block to <off> [<maxN>]` runs `sym_block` (`default max := 200`) stopping as soon as
    `pc` reaches atom byte offset `pl.atomAddr atom.id + <off>` (or earlier at a branch/call/`RET`). -/
syntax (name := symBlockToTac) "sym_block" ppSpace colGt &"to" ppSpace colGt num (ppSpace colGt num)? : tactic

/-- `sym_block! [<n>]` runs `sym_block` with `carbon.stepper.autoStepSymCcmp := true` and
    `carbon.stepper.symReadSlice := true`. -/
syntax (name := symBlockBangTac) "sym_block!" (ppSpace colGt num)? : tactic

/-- `sym_block! to <off> [<maxN>]` runs `sym_block to <off>` with
    `carbon.stepper.autoStepSymCcmp := true` and `carbon.stepper.symReadSlice := true`. -/
syntax (name := symBlockBangToTac) "sym_block!" ppSpace colGt &"to" ppSpace colGt num (ppSpace colGt num)? : tactic

@[tactic symBlockTac]
def evalSymBlock : Tactic := fun stx => withRef stx <| withMainContext do
  let maxN ← match stx with
    | `(tactic| sym_block $n:num) => Pure.pure n.getNat
    | `(tactic| sym_block) => Pure.pure 200
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← SymExecImpl.symBlockCore g none maxN
  replaceMainGoal [g']

@[tactic symBlockToTac]
def evalSymBlockTo : Tactic := fun stx => withRef stx <| withMainContext do
  let (stopOff, maxN) ← match stx with
    | `(tactic| sym_block to $off:num $n:num) => Pure.pure (off.getNat, n.getNat)
    | `(tactic| sym_block to $off:num) => Pure.pure (off.getNat, 200)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← SymExecImpl.symBlockCore g (some stopOff) maxN
  replaceMainGoal [g']

@[tactic symBlockBangTac]
def evalSymBlockBang : Tactic := fun stx => withRef stx <| withMainContext do
  let maxN ← match stx with
    | `(tactic| sym_block! $n:num) => Pure.pure n.getNat
    | `(tactic| sym_block!) => Pure.pure 200
    | _ => throwUnsupportedSyntax
  withOptions (fun opts =>
    (opts.setBool `carbon.stepper.autoStepSymCcmp true).setBool `carbon.stepper.symReadSlice true) do
    let g ← getMainGoal
    let g' ← SymExecImpl.symBlockCore g none maxN
    replaceMainGoal [g']

@[tactic symBlockBangToTac]
def evalSymBlockBangTo : Tactic := fun stx => withRef stx <| withMainContext do
  let (stopOff, maxN) ← match stx with
    | `(tactic| sym_block! to $off:num $n:num) => Pure.pure (off.getNat, n.getNat)
    | `(tactic| sym_block! to $off:num) => Pure.pure (off.getNat, 200)
    | _ => throwUnsupportedSyntax
  withOptions (fun opts =>
    (opts.setBool `carbon.stepper.autoStepSymCcmp true).setBool `carbon.stepper.symReadSlice true) do
    let g ← getMainGoal
    let g' ← SymExecImpl.symBlockCore g (some stopOff) maxN
    replaceMainGoal [g']

/-- `sym_branch [<hCond>]` steps a conditional branch (`B.cond`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`) at
    `pc`, binding `<hCond>` (`default := hbr`):

    1. **Silent dead-arm pruning:** When the branch condition simplifies to ground `true` or `false`,
       `sym_branch` silently prunes the unreachable arm and leaves **only 1 goal** (no `<hCond>` bound).
    2. **Two subgoals when symbolic:** Produces `[taken, fallthrough]` (`= true` first, `= false` second).
    3. **`BEq` (`==`) vs `Eq` (`=`):** On `CBZ` / `CBNZ` / `B.EQ` / `B.NE`, `<hCond>` has boolean
       form `(rb.x1 == 0#64) = true` / `= false` (or `!= 0#64`), **not** propositional `rb.x1 = 0#64` —
       convert via `beq_iff_eq` / `bne_iff_ne` (e.g. `simp only [beq_iff_eq, bne_iff_ne] at hbr`). -/
syntax (name := symBranchTac) "sym_branch" (ppSpace colGt ident)? : tactic

@[tactic symBranchTac]
def evalSymBranch : Tactic := fun stx => withRef stx <| withMainContext do
  let hName ← match stx with
    | `(tactic| sym_branch $id:ident) => Pure.pure id.getId
    | `(tactic| sym_branch) => Pure.pure `hbr
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let gs ← SymExecImpl.symBranchCore g hName
  replaceMainGoal gs

/-- `sym_call [<calleeThm>]` steps a subroutine call or tail call at `pc` using `<calleeThm> :
    ... → AbiCallOk ...` or by looking up a matching `AbiCallOk` in local hypotheses / `@[fn_spec]`:

    - **Supported call forms:** Direct relocated `.call26` (`BL`) and `.jump26` (`B` tail-call),
      indirect `BLR Rn` (both `@[fn_spec]` `.rodata` `.abs64` vtable function pointers and
      existential `fnPtr` callbacks), and indirect tail-call `BR Rn`.
    - **Veneers & weak targets:** Every relocated `.call26` / `.jump26` requires
      `pl.veneerAt atom.id 0xXX = none` in scope (unless using an explicit veneer contract);
      non-weak `isUndefWeakTarget` obligations on concrete symbols discharge automatically by `rfl`.
    - **Common pitfalls:** (1) Check `pc` is on the call instruction (not stopped 1 instruction
      early on an unsplit `LDR`/`STR`); (2) cross-module `AbiSpec` `def`s under `public section`
      must carry `@[expose]`; (3) split caller `ptsToUninit` via `stack_frame split` before passing
      AAPCS64 `x8` `sret` (`AbiSpec.sretBytes`) or stack out-pointer buffers. -/
syntax (name := symCallTac) "sym_call" (ppSpace colGt term)? : tactic

@[tactic symCallTac]
def evalSymCall : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let explicit? ← match stx with
    | `(tactic| sym_call $t:term) =>
      let (e, holes) ← elabTermWithHoles t none `sym_call (allowNaturalHoles := true)
      Pure.pure (some (e, holes))
    | `(tactic| sym_call) => Pure.pure none
    | _ => throwUnsupportedSyntax
  let gs ← SymExecImpl.symCallCore g explicit?
  replaceMainGoal gs

/-- `sym_jump` steps an unconditional relocated `.jump26` (`B target`) instruction (`step_atom_jump26`)
    to `pl.callTarget atom.id off target` without consuming an `AbiCallOk` contract (use `sym_call`
    when discharging a `.jump26` tail call directly against a callee `AbiCallOk` spec). -/
syntax (name := symJumpTac) "sym_jump" : tactic

@[tactic symJumpTac]
def evalSymJump : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let g' ← SymExecImpl.symJumpCore g
  replaceMainGoal [g']

/-- `sym_stack_alloc <n>` carves `<n> : Nat` downward stack bytes from `StackBelow sp cap` (`n ≤ cap`),
    introducing `hsp_bound : n ≤ sp.toNat` and `ptsToUninit (sp - n) n` (with `StackBelow (sp - n) (cap - n)`).
    Follow with `stack_frame split` if local slots are passed as AAPCS64 `x8` `sret` or stack out-pointers. -/
syntax (name := symStackAllocTac) "sym_stack_alloc" ppSpace colGt term : tactic

@[tactic symStackAllocTac]
def evalSymStackAlloc : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let nExpr ← match stx with
    | `(tactic| sym_stack_alloc $t:term) => elabTermEnsuringType t (Lean.mkConst ``Nat)
    | _ => throwUnsupportedSyntax
  let g' ← SymExecImpl.symStackAllocCore g nExpr
  replaceMainGoal [g']

/-- `sym_stack_free` reunites a contiguous `[sp - frame, sp)` stack frame (`ptsTo ... .full`,
    `ptsToUninit`, or contiguous multi-slot mix; run `stack_frame join` first if `CalleeSavedAt`
    or `ptsToU*` spill slots remain) with `StackBelow (sp - frame) rem` into `StackBelow sp (rem + frame)`. -/
syntax (name := symStackFreeTac) "sym_stack_free" : tactic

@[tactic symStackFreeTac]
def evalSymStackFree : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let g' ← SymExecImpl.symStackFreeCore g
  replaceMainGoal [g']

/-- `sym_ret` steps `RET` (if `pc` is still at `RET`) and closes an `AbiCallOk`-shaped return goal
    (`Reaches.ret`), discharging `pc = rb0.x30` and `CalleeSavedPreserved rb0 rb'` (`x19..x29, sp, d8..d15`)
    and framing the spatial postcondition via `sep_frame`.

    - **Pitfall (`post` transparency):** `sym_ret` inspects `post` via `withReducible whnf`. If
      `post` is wrapped in a `semireducible` helper `def` (or an unexposed cross-module `AbiSpec`),
      mark it `@[expose]` / `@[reducible]`, unfold it (`dsimp only [myPost]`), or use
      `sym_pack_post unfold [myPost]`.
    - **Stack & `x30`:** Free local stack frames with `sym_stack_free` first; note `x30` (`LR`) is
      **not** in `CalleeSavedPreserved` (thread `rb.x30 = rb0.x30` or spilled `x30` across cuts/loops). -/
syntax (name := symRetTac) "sym_ret" : tactic

@[tactic symRetTac]
def evalSymRet : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let gs ← SymExecImpl.symRetCore g
  replaceMainGoal gs

/-- `sym_ret!` runs `sym_ret` with `carbon.sep.autoCloseResiduals := true`, additionally
    auto-closing residual `BitVec`/byte-slice equalities and matching same-head spatial
    postcondition atoms via bounded congruence. -/
syntax (name := symRetBangTac) "sym_ret!" : tactic

@[tactic symRetBangTac]
def evalSymRetBang : Tactic := fun stx => withRef stx <| withMainContext do
  withOptions (fun opts => opts.setBool `carbon.sep.autoCloseResiduals true) do
    let g ← getMainGoal
    let gs ← SymExecImpl.symRetCore g
    replaceMainGoal gs

/-- `sym_or_left` selects the left branch `A` of the outermost `A ∨ₛ B` inside the current
    `Reaches` postcondition (penetrating `∗`, `∃ₛ`, and `@[expose]` `AbiSpec` combinators).
    **Pitfall:** `post` is opened via `withReducible whnf`; mark custom postcondition `def`
    wrappers `@[expose]` / `@[reducible]` or unfold them (`dsimp only [myPost]`) first. -/
syntax (name := symOrLeftTac) "sym_or_left" : tactic

@[tactic symOrLeftTac]
def evalSymOrLeft : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let g' ← SymExecImpl.symOrPostCore g true
  replaceMainGoal [g']

/-- `sym_or_right` selects the right branch `B` of the outermost `A ∨ₛ B` inside the current
    `Reaches` postcondition (penetrating `∗`, `∃ₛ`, and `@[expose]` `AbiSpec` combinators).
    **Pitfall:** `post` is opened via `withReducible whnf`; mark custom postcondition `def`
    wrappers `@[expose]` / `@[reducible]` or unfold them (`dsimp only [myPost]`) first. -/
syntax (name := symOrRightTac) "sym_or_right" : tactic

@[tactic symOrRightTac]
def evalSymOrRight : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let g' ← SymExecImpl.symOrPostCore g false
  replaceMainGoal [g']

/-- `sym_split_or` case-splits the first `A ∨ₛ B` atom in the spatial precondition of the current
    `Reaches` goal into two `Reaches` subgoals (`A` and `B`). If `A ∨ₛ B` is hidden inside a
    `semireducible` helper `def`, unfold that definition in the precondition first (`sym_open_inv`). -/
syntax (name := symSplitOrTac) "sym_split_or" : tactic

@[tactic symSplitOrTac]
def evalSymSplitOr : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let gs ← SymExecImpl.symSplitOrPreCore g
  replaceMainGoal gs

end Carbon

end
