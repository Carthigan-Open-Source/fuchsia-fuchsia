/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Decode
public import ProofLib.Object.Types
public import ProofLib.VDec.IR.Syntax

/-!
# Layer 1b Machine CFG & Computable `CodeAtom` Matcher (`VDec.Lift.MachCFG`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**:
  - Represents a decoded function CFG (`MachCFG`) as basic blocks positioned at 4-byte-aligned
    offsets inside a `Carbon.ObjLink.CodeAtom`.
  - Provides a fast, purely structural, `decide +kernel`-friendly checker `checkMachAtom` that
    verifies every instruction word decodes via trusted `Arm64.decode` to the exact `MachBlock`
    instruction with zero relocations (see `VDec.Lift.FnCFG` for relocated calls and addressing).
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Carbon Carbon.ObjLink

/-- A basic block of decoded non-relocated AArch64 instructions at byte offset `startOff` in a
    `CodeAtom`: straight-line `insts` followed by a single control-flow terminator `term`. -/
structure MachBlock where
  startOff : Nat
  insts : List Instr
  term : Instr
  deriving DecidableEq, BEq, Repr

/-- Decoded machine-level CFG for a single function `CodeAtom`. -/
structure MachCFG where
  entry : Nat := 0
  blocks : List MachBlock
  deriving DecidableEq, BEq, Repr

/-- Check that `atom` has a non-relocated instruction at `off` decoding via `Arm64.decode` to `inst`. -/
@[expose] def checkMachInst (atom : CodeAtom) (off : Nat) (inst : Instr) : Bool :=
  decide (off % 4 = 0) &&
  decide (off + 4 ≤ atom.bytes.length) &&
  (relocSiteAt atom.relocs off).isNone &&
  (Arm64.decode (word32OfBytesLE atom.bytes off) == some inst)

/-- Check a straight-line list of instructions starting at byte offset `off`. -/
@[expose] def checkMachInsts (atom : CodeAtom) : Nat → List Instr → Bool
  | _, [] => true
  | off, i :: rest => checkMachInst atom off i && checkMachInsts atom (off + 4) rest

/-- Check a single `MachBlock` (`insts` + `term`) against `atom`. -/
@[expose] def checkMachBlock (atom : CodeAtom) (b : MachBlock) : Bool :=
  checkMachInsts atom b.startOff b.insts &&
  checkMachInst atom (b.startOff + 4 * b.insts.length) b.term

/-- Check all blocks of `m : MachCFG` against `atom` (plus atom 4-byte alignment). -/
@[expose] def checkMachBlocks (atom : CodeAtom) : List MachBlock → Bool
  | [] => true
  | b :: rest => checkMachBlock atom b && checkMachBlocks atom rest

/-- Complete Layer-1b checker: certifies every instruction in `m` matches `atom.bytes` under
    trusted `Arm64.decode` with zero relocations. -/
@[expose] def checkMachAtom (atom : CodeAtom) (m : MachCFG) : Bool :=
  decide (Nat.max atom.align 4 % 4 = 0) &&
  checkMachBlocks atom m.blocks

/-! ## Soundness Extraction Lemmas for `checkMachAtom` -/

theorem checkMachInst_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    (h : checkMachInst atom off inst = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst := by
  unfold checkMachInst at h
  simp only [Bool.and_eq_true, decide_eq_true_eq, Option.isNone_iff_eq_none, beq_iff_eq] at h
  exact ⟨h.1.1.1, h.1.1.2, h.1.2, h.2⟩

theorem checkMachBlocks_getElem? {atom : CodeAtom} :
    ∀ {bs : List MachBlock} {bid : Nat} {b : MachBlock},
      checkMachBlocks atom bs = true →
      bs[bid]? = some b →
      checkMachBlock atom b = true
  | [], _, _, _, hget => by simp at hget
  | b0 :: rest, 0, b, hchk, hget => by
      simp only [List.getElem?_cons_zero, Option.some.injEq] at hget
      subst hget
      unfold checkMachBlocks at hchk
      exact (Bool.and_eq_true _ _ |>.mp hchk).1
  | _ :: rest, bid + 1, b, hchk, hget => by
      unfold checkMachBlocks at hchk
      exact checkMachBlocks_getElem? (Bool.and_eq_true _ _ |>.mp hchk).2 hget

theorem checkMachAtom_block {atom : CodeAtom} {m : MachCFG} {bid : Nat} {b : MachBlock}
    (h : checkMachAtom atom m = true) (hb : m.blocks[bid]? = some b) :
    Nat.max atom.align 4 % 4 = 0 ∧ checkMachBlock atom b = true := by
  unfold checkMachAtom at h
  simp only [Bool.and_eq_true, decide_eq_true_eq] at h
  exact ⟨h.1, checkMachBlocks_getElem? h.2 hb⟩

/-- Find the `BlockId` in `blocks` whose `startOff` equals `targetOff`. -/
@[expose] def findBlockByOffAux (targetOff : Nat) : Nat → List MachBlock → Option Nat
  | _, [] => none
  | idx, b :: rest =>
      if b.startOff == targetOff then some idx else findBlockByOffAux targetOff (idx + 1) rest

/-- Find the `BlockId` in `m` whose `startOff` equals `targetOff`. -/
@[expose] def MachCFG.findBlockByOff (m : MachCFG) (targetOff : Nat) : Option Nat :=
  findBlockByOffAux targetOff 0 m.blocks

theorem findBlockByOffAux_spec (targetOff : Nat) :
    ∀ (idx : Nat) (bs : List MachBlock) (res : Nat),
      findBlockByOffAux targetOff idx bs = some res →
      ∃ k, res = idx + k ∧ ∃ b, bs[k]? = some b ∧ b.startOff = targetOff
  | _, [], _, h => by simp [findBlockByOffAux] at h
  | idx, b :: rest, res, h => by
      unfold findBlockByOffAux at h
      by_cases heq : (b.startOff == targetOff) = true
      · rw [heq] at h
        simp only [↓reduceIte, Option.some.injEq] at h
        exact ⟨0, by omega, b, rfl, beq_iff_eq.mp heq⟩
      · have hne : (b.startOff == targetOff) = false := Bool.eq_false_iff.mpr heq
        rw [hne] at h
        simp only [Bool.false_eq_true, ↓reduceIte] at h
        obtain ⟨k, hres, b', hget, hoff⟩ := findBlockByOffAux_spec targetOff (idx + 1) rest res h
        exact ⟨k + 1, by omega, b', hget, hoff⟩

theorem MachCFG.findBlockByOff_spec {m : MachCFG} {targetOff bid : Nat}
    (h : m.findBlockByOff targetOff = some bid) :
    ∃ b, m.blocks[bid]? = some b ∧ b.startOff = targetOff := by
  obtain ⟨k, hbid, b, hget, hoff⟩ := findBlockByOffAux_spec targetOff 0 m.blocks bid h
  have : bid = k := by omega
  subst this
  exact ⟨b, hget, hoff⟩

end VDec.Lift
