/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnGenMemSound
import ProofLib.VDec.Lift.LeafAluSound

/-!
# Function-Level Private Stack Slot & Pair Load/Store Soundness (`VDec.Lift.FnFrameMemSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `framePrivateOwn_slot_pair_update`
  - `liftFnInst_private_ldr_sound`, `liftFnInst_private_str_sound`,
    `liftFnInst_stp_sound`, `liftFnInst_ldp_sound`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Private Slot & Pair Address / Framing Lemmas -/

private theorem checkFramePartitionAux_findSlot_ge {frameSize : Nat} :
    ∀ {curOff nextA nextS slotOff w slotId : Nat} {regs : List FrameRegion},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      FrameLayout.findSlotExactAux slotOff w regs = some slotId →
      curOff ≤ slotOff ∧ nextS ≤ slotId
  | _, _, _, _, _, _, [], _, hfind => by simp [FrameLayout.findSlotExactAux] at hfind
  | curOff, nextA, nextS, slotOff, w, slotId, .alloca id off sz :: rest, hchk, hfind => by
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨⟨_, hoff⟩, hpos⟩, hrest⟩ := hchk
      have ⟨h1, h2⟩ := checkFramePartitionAux_findSlot_ge hrest hfind
      exact ⟨by omega, h2⟩
  | curOff, nextA, nextS, slotOff, w, slotId, .pad off sz :: rest, hchk, hfind => by
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨hoff, hpos⟩, hrest⟩ := hchk
      have ⟨h1, h2⟩ := checkFramePartitionAux_findSlot_ge hrest hfind
      exact ⟨by omega, h2⟩
  | curOff, nextA, nextS, slotOff, w, slotId, .slot id off sw :: rest, hchk, hfind => by
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      obtain ⟨⟨⟨⟨hid, hoff⟩, hsw⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      unfold FrameLayout.findSlotExactAux at hfind
      by_cases hhit : (off == slotOff && sw == w) = true
      · simp only [hhit, ↓reduceIte, Option.some.injEq] at hfind
        simp only [Bool.and_eq_true, beq_iff_eq] at hhit
        omega
      · simp only [Bool.eq_false_iff.mpr hhit, Bool.false_eq_true, ↓reduceIte] at hfind
        have ⟨h1, h2⟩ := checkFramePartitionAux_findSlot_ge hrest hfind
        exact ⟨by omega, by omega⟩

private theorem framePrivateOwnAux_set_lt {pl : LinkPlacement} {frameBase : BitVec 64} {rb0 : MachineRegs}
    {env : List Val} {nextId : Nat} {frameSize : Nat} {slotId : Nat} {optSv' : Option SymVal}
    {slots : List (Option SymVal)} {atomBase : BitVec 64} :
    ∀ {curOff nextA nextS : Nat} {regs : List FrameRegion},
      slotId < nextS →
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      framePrivateOwnAux pl frameBase rb0 env nextId (slots.set slotId optSv') regs atomBase =
        framePrivateOwnAux pl frameBase rb0 env nextId slots regs atomBase
  | _, _, _, [], _, _ => rfl
  | _, _, _, .alloca _ _ _ :: rest, hlt, hchk => by
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      exact framePrivateOwnAux_set_lt (regs := rest) hlt hchk.2
  | _, _, _, .pad _ _ :: rest, hlt, hchk => by
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      dsimp only [framePrivateOwnAux]
      rw [framePrivateOwnAux_set_lt (regs := rest) hlt hchk.2]
  | _, _, _, .slot id _ _ :: rest, hlt, hchk => by
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      obtain ⟨⟨⟨⟨hid, _⟩, _⟩, _⟩, hrest⟩ := hchk
      dsimp only [framePrivateOwnAux]
      rw [List.getElem?_set_ne (by omega), framePrivateOwnAux_set_lt (regs := rest) (by omega) hrest]

private theorem framePrivateOwnAux_slot_pair_update {pl : LinkPlacement} {frameBase : BitVec 64} {rb0 : MachineRegs}
    {env : List Val} {nextId slotId1 slotId2 slotOff : Nat} {atomBase : BitVec 64} :
    ∀ {curOff nextA nextS frameSize : Nat} {regs : List FrameRegion}
      {slots : List (Option SymVal)},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      nextS + (FrameLayout.slotMetaAux regs).length ≤ slots.length →
      FrameLayout.findSlotExactAux slotOff 8 regs = some slotId1 →
      FrameLayout.findSlotExactAux (slotOff + 8) 8 regs = some slotId2 →
      slotId2 = slotId1 + 1 ∧
      ∃ Hole : SepProp,
        (framePrivateOwnAux pl frameBase rb0 env nextId slots regs atomBase =
          (slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 slotOff) 8 ((slots[slotId1]?).join) atomBase ∗
           slotOwn pl rb0 env nextId ((frameBase + BitVec.ofNat 64 slotOff) + 8#64) 8 ((slots[slotId2]?).join) atomBase ∗
           Hole)) ∧
        ∀ (v1' v2' : Option SymVal),
          (slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 slotOff) 8 v1' atomBase ∗
           slotOwn pl rb0 env nextId ((frameBase + BitVec.ofNat 64 slotOff) + 8#64) 8 v2' atomBase ∗
           Hole) =
          framePrivateOwnAux pl frameBase rb0 env nextId ((slots.set slotId1 v1').set slotId2 v2') regs atomBase := by
  intro curOff nextA nextS frameSize regs
  induction regs generalizing curOff nextA nextS with
  | nil => intro _ _ _ hf1 _; simp [FrameLayout.findSlotExactAux] at hf1
  | cons r rest ih =>
    intro slots hchk hlen hf1 hf2
    cases r with
    | alloca _ _ _ =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      exact ih hchk.2 hlen hf1 hf2
    | pad off sz =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      obtain ⟨hseq, Hole, hfo, hup⟩ := ih hchk.2 hlen hf1 hf2
      refine ⟨hseq, ptsToUninit (frameBase + BitVec.ofNat 64 off) sz ∗ Hole, ?_, ?_⟩
      · dsimp only [framePrivateOwnAux]; rw [hfo]; sep_perm
      · intro v1' v2'; dsimp only [framePrivateOwnAux]; rw [← hup v1' v2']; sep_perm
    | slot id off w =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      obtain ⟨⟨⟨⟨hid, hoff⟩, _⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      dsimp only [FrameLayout.slotMetaAux, List.length_cons] at hlen
      unfold FrameLayout.findSlotExactAux at hf1
      by_cases hhit : (off == slotOff && w == 8) = true
      · simp only [hhit, ↓reduceIte, Option.some.injEq] at hf1
        subst hf1
        simp only [Bool.and_eq_true, beq_iff_eq] at hhit
        obtain ⟨rfl, rfl⟩ := hhit
        -- `hf2` cannot match this slot since `off ≠ off + 8`, so it must match the head of `rest`!
        unfold FrameLayout.findSlotExactAux at hf2
        have hne_off : (off == off + 8 && 8 == 8) = false := by
          simp only [Bool.and_eq_false_iff, beq_eq_false_iff_ne]; left; omega
        simp only [hne_off, Bool.false_eq_true, ↓reduceIte] at hf2
        cases rest with
        | nil => simp [FrameLayout.findSlotExactAux] at hf2
        | cons r2 rest2 =>
          cases r2 with
          | alloca _ _ sz2 =>
            unfold checkFramePartitionAux at hrest
            simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hrest
            obtain ⟨⟨⟨_, _⟩, hpos⟩, hrest2⟩ := hrest
            have ⟨hge, _⟩ := checkFramePartitionAux_findSlot_ge hrest2 hf2
            omega
          | pad _ sz2 =>
            unfold checkFramePartitionAux at hrest
            simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hrest
            obtain ⟨⟨_, hpos⟩, hrest2⟩ := hrest
            have ⟨hge, _⟩ := checkFramePartitionAux_findSlot_ge hrest2 hf2
            omega
          | slot id2 off2 w2 =>
            unfold checkFramePartitionAux at hrest
            simp only [Bool.and_eq_true, beq_iff_eq] at hrest
            obtain ⟨⟨⟨⟨hid2, hoff2⟩, hw2⟩, _⟩, hrest2⟩ := hrest
            subst hid2; subst hoff2
            unfold FrameLayout.findSlotExactAux at hf2
            by_cases hhit2 : (off + 8 == off + 8 && w2 == 8) = true
            · simp only [hhit2, ↓reduceIte, Option.some.injEq] at hf2
              subst hf2
              simp only [Bool.and_eq_true, beq_iff_eq] at hhit2
              obtain ⟨_, rfl⟩ := hhit2
              dsimp only [FrameLayout.slotMetaAux, List.length_cons] at hlen
              have haddr8 : frameBase + BitVec.ofNat 64 (off + 8) = (frameBase + BitVec.ofNat 64 off) + 8#64 := by
                rw [BitVec.add_assoc, ← BitVec.ofNat_add]
              refine ⟨rfl, framePrivateOwnAux pl frameBase rb0 env nextId slots rest2 atomBase, ?_, ?_⟩
              · dsimp only [framePrivateOwnAux]; rw [haddr8]
              · intro v1' v2'
                dsimp only [framePrivateOwnAux]
                rw [haddr8]
                rw [framePrivateOwnAux_set_lt (by omega) hrest2,
                    framePrivateOwnAux_set_lt (by omega) hrest2]
                have hlt1 : id < slots.length := by omega
                have hlt2 : id + 1 < slots.length := by omega
                have hget1 : (((slots.set id v1').set (id + 1) v2')[id]?).join = v1' := by
                  rw [List.getElem?_set_ne (by omega)]; simp [hlt1]
                have hget2 : (((slots.set id v1').set (id + 1) v2')[id + 1]?).join = v2' := by
                  simp [hlt2]
                rw [hget1, hget2]
            · simp only [Bool.eq_false_iff.mpr hhit2, Bool.false_eq_true, ↓reduceIte] at hf2
              have hw2_pos : 0 < w2 := by
                simp only [Bool.or_eq_true, beq_iff_eq] at hw2; omega
              have ⟨hge, _⟩ := checkFramePartitionAux_findSlot_ge hrest2 hf2
              omega
      · simp only [Bool.eq_false_iff.mpr hhit, Bool.false_eq_true, ↓reduceIte] at hf1
        have ⟨hge1, hge1s⟩ := checkFramePartitionAux_findSlot_ge hrest hf1
        have hne2 : (off == slotOff + 8 && w == 8) = false := by
          simp only [Bool.and_eq_false_iff, beq_eq_false_iff_ne]; left; omega
        unfold FrameLayout.findSlotExactAux at hf2
        simp only [hne2, Bool.false_eq_true, ↓reduceIte] at hf2
        obtain ⟨hseq, Hole, hfo, hup⟩ := ih (slots := slots) hrest (by omega) hf1 hf2
        refine ⟨hseq, slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 off) w ((slots[id]?).join) atomBase ∗ Hole, ?_, ?_⟩
        · dsimp only [framePrivateOwnAux]; rw [hfo]; sep_perm
        · intro v1' v2'
          dsimp only [framePrivateOwnAux]
          rw [List.getElem?_set_ne (by omega), List.getElem?_set_ne (by omega), ← hup v1' v2']
          sep_perm

theorem framePrivateOwn_slot_pair_update {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {env : List Val} {nextId slotId1 slotId2 slotOff : Nat} {slots : List (Option SymVal)}
    {atomBase : BitVec 64}
    (hvalid : lay.checkValid = true)
    (hlen : slots.length = lay.numSlots)
    (hf1 : lay.findSlotExact slotOff 8 = some slotId1)
    (hf2 : lay.findSlotExact (slotOff + 8) 8 = some slotId2) :
    slotId1 < lay.numSlots ∧ slotId2 < lay.numSlots ∧ slotId2 = slotId1 + 1 ∧
    ∃ Hole : SepProp,
      (framePrivateOwn pl lay rb0 env nextId slots atomBase =
        (slotOwn pl rb0 env nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((slots[slotId1]?).join) atomBase ∗
         slotOwn pl rb0 env nextId (((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) + 8#64) 8 ((slots[slotId2]?).join) atomBase ∗
         Hole)) ∧
      ∀ (v1' v2' : Option SymVal),
        (slotOwn pl rb0 env nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 v1' atomBase ∗
         slotOwn pl rb0 env nextId (((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) + 8#64) 8 v2' atomBase ∗
         Hole) =
        framePrivateOwn pl lay rb0 env nextId ((slots.set slotId1 v1').set slotId2 v2') atomBase := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true] at hvalid
  have hlt1 : slotId1 < lay.numSlots := by
    simpa [FrameLayout.numSlots, FrameLayout.slotMeta] using findSlotExactAux_lt_numSlots hvalid.2 hf1
  have hlt2 : slotId2 < lay.numSlots := by
    simpa [FrameLayout.numSlots, FrameLayout.slotMeta] using findSlotExactAux_lt_numSlots hvalid.2 hf2
  have hlen' : 0 + (FrameLayout.slotMetaAux lay.regions).length ≤ slots.length := by
    simpa [FrameLayout.numSlots, FrameLayout.slotMeta] using Nat.le_of_eq hlen.symm
  obtain ⟨hseq, Hole, hfo, hup⟩ := framePrivateOwnAux_slot_pair_update hvalid.2 hlen' hf1 hf2
  exact ⟨hlt1, hlt2, hseq, Hole, hfo, hup⟩

private theorem bv64_frameBase_add_relInt (sp0 : BitVec 64) (frameSize : Nat)
    (baseOff : Int) (imm : BitVec 64)
    (hnonneg : 0 ≤ Int.ofNat frameSize + (baseOff + imm.toInt)) :
    (sp0 + BitVec.ofInt 64 baseOff) + imm =
      (sp0 - BitVec.ofNat 64 frameSize) +
        BitVec.ofNat 64 (Int.ofNat frameSize + (baseOff + imm.toInt)).toNat := by
  have hrel : BitVec.ofNat 64 (Int.ofNat frameSize + (baseOff + imm.toInt)).toNat =
      BitVec.ofNat 64 frameSize + (BitVec.ofInt 64 baseOff + imm) := by
    rw [← BitVec.ofInt_natCast, Int.toNat_of_nonneg hnonneg,
        BitVec.ofInt_add, BitVec.ofInt_add, Int.ofNat_eq_natCast, BitVec.ofInt_natCast,
        BitVec.ofInt_toInt]
  rw [hrel, ← BitVec.add_assoc, BitVec.sub_add_cancel, BitVec.add_assoc]

private theorem resolveDirectPrivateSlot_spec {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    {rn : Reg} {imm : BitVec 64} {slotId : Nat}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hres : resolveDirectPrivateSlot lay rn st imm 8 = some slotId) :
    ∃ slotOff : Nat,
      lay.findSlotExact slotOff 8 = some slotId ∧
      rb.readReg64 rn + imm = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
  unfold resolveDirectPrivateSlot at hres
  dsimp only at hres
  have hbody : (match st.readRegSym rn with
      | some (.entrySp baseOff) =>
          let effOff : Int := baseOff + imm.toInt
          let relInt : Int := Int.ofNat lay.frameSize + effOff
          if decide (st.spOff ≤ effOff) && decide (0 ≤ relInt) then
            lay.findSlotExact relInt.toNat 8
          else none
      | _ => none) = some slotId := by
    cases rn with
    | sp => exact hres
    | xzr => simp at hres
    | gpr idx =>
      by_cases h29 : (idx == 29#5) = true
      · simp only [h29, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hres; exact hres
      · simp [Bool.eq_false_iff.mpr h29] at hres
  cases hsym : st.readRegSym rn with
  | none => simp [hsym] at hbody
  | some sv =>
    rw [hsym] at hbody
    cases sv with
    | ssa _ _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp at hbody
    | entrySp baseOff =>
      dsimp only at hbody
      split at hbody
      · rename_i hcond
        simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
        obtain ⟨_, hbase⟩ := readRegSym_spec hrel hsym
        dsimp only [symValDenotes64] at hbase
        refine ⟨(Int.ofNat lay.frameSize + (baseOff + imm.toInt)).toNat, hbody, ?_⟩
        rw [hbase]
        exact bv64_frameBase_add_relInt rb0.sp lay.frameSize baseOff imm hcond.2
      · cases hbody

private theorem resolveDirectPrivateSlotPair_spec {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {atomBase : BitVec 64} {st : FnLiftState} {env : List Val} {rb : MachineRegs}
    {rn : Reg} {imm : BitVec 64} {s1 s2 : Nat}
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hres : resolveDirectPrivateSlotPair lay rn st imm = some (s1, s2)) :
    ∃ slotOff : Nat,
      lay.findSlotExact slotOff 8 = some s1 ∧
      lay.findSlotExact (slotOff + 8) 8 = some s2 ∧
      rb.readReg64 rn + imm = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
  unfold resolveDirectPrivateSlotPair at hres
  dsimp only at hres
  have hbody : (match st.readRegSym rn with
      | some (.entrySp baseOff) =>
          let effOff : Int := baseOff + imm.toInt
          let relInt : Int := Int.ofNat lay.frameSize + effOff
          if decide (st.spOff ≤ effOff) && decide (0 ≤ relInt) then
            match lay.findSlotExact relInt.toNat 8, lay.findSlotExact (relInt.toNat + 8) 8 with
            | some a, some b => some (a, b)
            | _, _ => none
          else none
      | _ => none) = some (s1, s2) := by
    cases rn with
    | sp => exact hres
    | xzr => simp at hres
    | gpr idx =>
      by_cases h29 : (idx == 29#5) = true
      · simp only [h29, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hres; exact hres
      · simp [Bool.eq_false_iff.mpr h29] at hres
  cases hsym : st.readRegSym rn with
  | none => simp [hsym] at hbody
  | some sv =>
    rw [hsym] at hbody
    cases sv with
    | ssa _ _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp at hbody
    | entrySp baseOff =>
      dsimp only at hbody
      split at hbody
      · rename_i hcond
        simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
        cases hf1 : lay.findSlotExact (Int.ofNat lay.frameSize + (baseOff + imm.toInt)).toNat 8 with
        | none => rw [hf1] at hbody; cases hbody
        | some id1 =>
          cases hf2 : lay.findSlotExact ((Int.ofNat lay.frameSize + (baseOff + imm.toInt)).toNat + 8) 8 with
          | none => rw [hf1, hf2] at hbody; cases hbody
          | some id2 =>
            rw [hf1, hf2] at hbody
            simp only [Option.some.injEq, Prod.mk.injEq] at hbody
            obtain ⟨rfl, rfl⟩ := hbody
            obtain ⟨_, hbase⟩ := readRegSym_spec hrel hsym
            dsimp only [symValDenotes64] at hbase
            refine ⟨(Int.ofNat lay.frameSize + (baseOff + imm.toInt)).toNat, hf1, hf2, ?_⟩
            rw [hbase]
            exact bv64_frameBase_add_relInt rb0.sp lay.frameSize baseOff imm hcond.2
      · cases hbody

/-! ## 3. Private Slot (`ldr`/`str`/`stp`/`ldp`) & `.call26` Soundness -/

private theorem slotOwn8_some_eq (pl : LinkPlacement) (rb0 : MachineRegs) (env : List Val) (nextId : Nat)
    (addr : BitVec 64) {sv : SymVal} {atomBase : BitVec 64} (hnon32 : ∀ id, sv ≠ .ssa id .i32) :
    slotOwn pl rb0 env nextId addr 8 (some sv) atomBase =
      (∃ₛ v, ⌜symValDenotes64 pl rb0 env nextId sv v atomBase⌝ ∗ ptsTo addr .full (leBytes64 v)) := by
  rw [slotOwn8_some_non32_eq pl rb0 env nextId addr hnon32]; rfl

private theorem ptsTo_to_slotOwn8 {pl : LinkPlacement} {rb0 : MachineRegs} {env : List Val} {nextId : Nat}
    {addr : BitVec 64} {sv : SymVal} {v : BitVec 64} {atomBase : BitVec 64}
    (hnon32 : ∀ id, sv ≠ .ssa id .i32)
    (hden : symValDenotes64 pl rb0 env nextId sv v atomBase) :
    ptsTo addr .full (leBytes64 v) ⊢ slotOwn pl rb0 env nextId addr 8 (some sv) atomBase := by
  rw [slotOwn8_some_eq pl rb0 env nextId addr hnon32]
  exact Entails.trans (assert_pure_left (pure_intro hden))
    (sepExists_intro (fun x => ⌜symValDenotes64 pl rb0 env nextId sv x atomBase⌝ ∗ ptsTo addr .full (leBytes64 x)) v)

private theorem ptsTo32_to_slotOwn8 {pl : LinkPlacement} {rb0 : MachineRegs} {env : List Val} {nextId : Nat}
    {addr : BitVec 64} {id : Nat} {v32 : BitVec 32} {atomBase : BitVec 64}
    (hget : envGet env (toDeBruijn nextId id) = .i32 v32) :
    ptsTo addr .full (leBytes32 v32) ∗ ptsToUninit (addr + 4#64) 4 ⊢
      slotOwn pl rb0 env nextId addr 8 (some (.ssa id .i32)) atomBase := by
  rw [slotOwn8_some_i32_eq]
  exact Entails.trans (assert_pure_left (pure_intro hget))
    (sepExists_intro (fun x => ⌜envGet env (toDeBruijn nextId id) = .i32 x⌝ ∗
      ptsToU32 addr .full x ∗ ptsToUninit (addr + 4#64) 4) v32)

theorem liftFnInst_private_ldr_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt rn : Reg} {imm : BitVec 64} {addr : AddrMode}
    {st st' : FnLiftState} {slotId : Nat} {sv : SymVal}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (haddr_eq : evalAddrModePure rb addr = (rb.readReg64 rn + imm, none))
    (hchk : checkFnMachInst atom off { inst := .ldr .W64 .X64 false rt addr, reloc := .none } = true)
    (hres : resolveDirectPrivateSlot lay rn st imm 8 = some slotId)
    (hslot : (st.slots[slotId]?).join = some sv)
    (hnon32 : ∀ id, sv ≠ .ssa id .i32)
    (hw : st.writeGpr rt sv = some st')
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
  obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hw
  have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
  subst hd
  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
  obtain ⟨_, Hole, hfo, _⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env) (nextId := st.nextId)
    hvalid hrel.slots_len hfind
  rw [hfo, hslot, slotOwn8_some_eq _ _ _ _ _ hnon32]
  -- Unpack `∃ₛ v, ⌜symValDenotes64 ... sv v⌝ ∗ ptsTo ea .full (leBytes64 v)`
  refine Reaches.conseq (Entails.of_eq (show
    ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      ((∃ₛ v, ⌜symValDenotes64 pl rb0 env st.nextId sv v atomBase⌝ ∗
          ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v)) ∗
        Hole) ∗ P =
    (∃ₛ v, ⌜symValDenotes64 pl rb0 env st.nextId sv v atomBase⌝ ∗
      ctx ∗ regsOwn rb ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P))
    by simp only [sepExists_sepConj_left, sepExists_sepConj_right]; congr 1; funext v; sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.exists_left; intro v
  apply Reaches.pure_left; intro hden
  have hwf := hrel.slots_wf slotId sv hslot
  have hrel' := fnWriteGpr_stateRel (v := v) hrel hw hwf hden
  have hsp_ok : checkMemSPAligned (.ldr .W64 .X64 false rt addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldr .W64 .X64 false rt addr) rb =
      some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff, 8) := by
    dsimp only [evalMemReadAddr?]; rw [haddr_eq, hea_eq]
  have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldr .W64 .X64 false rt addr) rb (leBytes64 v) =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rt v) := by
    dsimp only [evalMemReadFinish?]; rw [haddr_eq]
    dsimp only [applyAddrWritebackPure, decodeMemSizedPure, MachineRegs.writeReg]
    rw [word64OfBytesLE_leBytes64, atomOff_add4]
  refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had (length_leBytes64 v) hfin ?_
  have hrepack : ctx ∗ regsOwn (rb.writeReg64 rt v) ∗
      ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn (rb.writeReg64 rt v) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st'.nextId st'.slots atomBase ∗ P := by
    rw [hn, hsl, hfo, hslot]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn (rb.writeReg64 rt v) ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn (rb.writeReg64 rt v) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ (sepConj_mono_left _ ?_))))
    exact ptsTo_to_slotOwn8 hnon32 hden
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P _ hrel' hwp)

theorem liftFnInst_private_ldr_postSp_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt : Reg} {imm : BitVec 64}
    {st st' : FnLiftState} {slotId : Nat} {sv : SymVal}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldr .W64 .X64 false rt (.PostIndex .sp imm), reloc := .none } = true)
    (hres : resolveDirectPrivateSlot lay .sp st 0#64 8 = some slotId)
    (hslot : (st.slots[slotId]?).join = some sv)
    (hnon32 : ∀ id, sv ≠ .ssa id .i32)
    (hlo : -(Int.ofNat lay.frameSize) ≤ st.spOff + imm.toInt)
    (hhi : st.spOff + imm.toInt ≤ 0)
    (hal : (st.spOff + imm.toInt) % 16 = 0)
    (hw : ({ st with spOff := st.spOff + imm.toInt } : FnLiftState).writeGpr rt sv = some st')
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
  obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hw
  have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
  subst hd
  let newOff : Int := st.spOff + imm.toInt
  have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
    dsimp only [newOff]
    rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
  have hrel0 := fnStateRel_setSpOff hrel hsp_new ⟨hlo, hhi⟩ hal
  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
  have hea_sp : rb.sp = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
    simpa [MachineRegs.readReg64, BitVec.add_zero] using hea_eq
  obtain ⟨_, Hole, hfo, _⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env) (nextId := st.nextId)
    hvalid hrel.slots_len hfind
  rw [hfo, hslot, slotOwn8_some_eq _ _ _ _ _ hnon32]
  refine Reaches.conseq (Entails.of_eq (show
    ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      ((∃ₛ v, ⌜symValDenotes64 pl rb0 env st.nextId sv v atomBase⌝ ∗
          ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v)) ∗
        Hole) ∗ P =
    (∃ₛ v, ⌜symValDenotes64 pl rb0 env st.nextId sv v atomBase⌝ ∗
      ctx ∗ regsOwn rb ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P))
    by simp only [sepExists_sepConj_left, sepExists_sepConj_right]; congr 1; funext v; sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.exists_left; intro v
  apply Reaches.pure_left; intro hden
  have hwf := hrel.slots_wf slotId sv hslot
  have hrel' := fnWriteGpr_stateRel (v := v) hrel0 hw hwf hden
  have hsp_ok : checkMemSPAligned (.ldr .W64 .X64 false rt (.PostIndex .sp imm)) rb = true :=
    fnStateRel_checkAddrSPAligned hrel _
  have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldr .W64 .X64 false rt (.PostIndex .sp imm)) rb =
      some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff, 8) := by
    dsimp only [evalMemReadAddr?, evalAddrModePure, MachineRegs.readReg64]; rw [hea_sp]
  have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldr .W64 .X64 false rt (.PostIndex .sp imm)) rb (leBytes64 v) =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), (rb.writeReg64 .sp (rb.sp + imm)).writeReg64 rt v) := by
    dsimp only [evalMemReadFinish?, evalAddrModePure, applyAddrWritebackPure,
      decodeMemSizedPure, MachineRegs.writeReg, MachineRegs.readReg64]
    rw [word64OfBytesLE_leBytes64, atomOff_add4]
  refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had (length_leBytes64 v) hfin ?_
  have hrepack : ctx ∗ regsOwn ((rb.writeReg64 .sp (rb.sp + imm)).writeReg64 rt v) ∗
      ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn ((rb.writeReg64 .sp (rb.sp + imm)).writeReg64 rt v) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st'.nextId st'.slots atomBase ∗ P := by
    rw [hn, hsl, hfo, hslot]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn ((rb.writeReg64 .sp (rb.sp + imm)).writeReg64 rt v) ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn ((rb.writeReg64 .sp (rb.sp + imm)).writeReg64 rt v) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ (sepConj_mono_left _ ?_))))
    exact ptsTo_to_slotOwn8 hnon32 hden
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P _ hrel' hwp)

theorem liftFnInst_private_ldr32_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt rn : Reg} {imm : BitVec 64} {addr : AddrMode}
    {st st' : FnLiftState} {slotId id : Nat}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (haddr_eq : evalAddrModePure rb addr = (rb.readReg64 rn + imm, none))
    (hchk : checkFnMachInst atom off { inst := .ldr .W32 .W32 false rt addr, reloc := .none } = true)
    (hres : resolveDirectPrivateSlot lay rn st imm 8 = some slotId)
    (hslot : (st.slots[slotId]?).join = some (.ssa id .i32))
    (hw : st.writeGpr rt (.ssa id .i32) = some st')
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
  obtain ⟨hwr, hn, hsl, _, _⟩ := fnWriteGpr_meta hw
  have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hwr)
  subst hd
  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
  obtain ⟨_, Hole, hfo, _⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env) (nextId := st.nextId)
    hvalid hrel.slots_len hfind
  let ea := (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff
  rw [hfo, hslot, slotOwn8_some_i32_eq]
  refine Reaches.conseq (Entails.of_eq (show
    ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      ((∃ₛ v32, ⌜envGet env (toDeBruijn st.nextId id) = .i32 v32⌝ ∗
          ptsTo ea .full (leBytes32 v32) ∗ ptsToUninit (ea + 4#64) 4) ∗ Hole) ∗ P =
    (∃ₛ v32, ⌜envGet env (toDeBruijn st.nextId id) = .i32 v32⌝ ∗
      ctx ∗ regsOwn rb ∗ ptsTo ea .full (leBytes32 v32) ∗
        (ptsToUninit (ea + 4#64) 4 ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P))
    by simp only [sepExists_sepConj_left, sepExists_sepConj_right]; congr 1; funext v32; sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.exists_left; intro v32
  apply Reaches.pure_left; intro hget
  have hwf : symValWf st.nextId (.ssa id .i32) := hrel.slots_wf slotId (.ssa id .i32) hslot
  have hden : symValDenotes64 pl rb0 env st.nextId (.ssa id .i32) (v32.zeroExtend 64) :=
    ⟨v32, hget, rfl⟩
  have hrel' := fnWriteGpr_stateRel (v := v32.zeroExtend 64) hrel hw hwf hden
  have hsp_ok : checkMemSPAligned (.ldr .W32 .W32 false rt addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldr .W32 .W32 false rt addr) rb = some (ea, 4) := by
    dsimp only [evalMemReadAddr?, MemWidth.bytes]; rw [haddr_eq, hea_eq]
  have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldr .W32 .W32 false rt addr) rb (leBytes32 v32) =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 rt (v32.zeroExtend 64)) := by
    dsimp only [evalMemReadFinish?]; rw [haddr_eq]
    dsimp only [applyAddrWritebackPure, decodeMemSizedPure, MachineRegs.writeReg, MachineRegs.writeReg32]
    rw [word32OfBytesLE_leBytes32, atomOff_add4]
    have htr : (v32.zeroExtend 64).truncate 32 = v32 := by
      simp [BitVec.truncate_eq_setWidth, BitVec.setWidth_setWidth_of_le _ (by decide : 32 ≤ 64)]
    simp only [Bool.false_eq_true, ↓reduceIte, htr]
  refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had (length_leBytes32 v32) hfin ?_
  have hrepack : ctx ∗ regsOwn (rb.writeReg64 rt (v32.zeroExtend 64)) ∗
      ptsTo ea .full (leBytes32 v32) ∗
      (ptsToUninit (ea + 4#64) 4 ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn (rb.writeReg64 rt (v32.zeroExtend 64)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st'.nextId st'.slots atomBase ∗ P := by
    rw [hn, hsl, hfo, hslot]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn (rb.writeReg64 rt (v32.zeroExtend 64)) ∗
        ptsTo ea .full (leBytes32 v32) ∗
        (ptsToUninit (ea + 4#64) 4 ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn (rb.writeReg64 rt (v32.zeroExtend 64)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        ((ptsTo ea .full (leBytes32 v32) ∗ ptsToUninit (ea + 4#64) 4) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ (sepConj_mono_left _ ?_))))
    exact ptsTo32_to_slotOwn8 hget
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P _ hrel' hwp)

theorem liftFnInst_private_str_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt rn : Reg} {imm : BitVec 64} {addr : AddrMode}
    {st st1 st' : FnLiftState} {slotId : Nat} {sv : SymVal}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (haddr_eq : evalAddrModePure rb addr = (rb.readReg64 rn + imm, none))
    (hchk : checkFnMachInst atom off { inst := .str .X64 rt addr, reloc := .none } = true)
    (hres : resolveDirectPrivateSlot lay rn st imm 8 = some slotId)
    (hsym : readRegSymForSlot64 st rt = some (sv, st1))
    (hset : st1.setLoc (.slot slotId) (some sv) = some st')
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
  obtain ⟨hwr, _, _, _⟩ := fnSetLoc_meta hset
  have pr := readRegSymForSlot64_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hsym
  obtain ⟨env1, hrel1, hpres01, ⟨hnon32, hwf, hden⟩, hwp1⟩ :=
    fnPureRunAt_exec pr (hrev.symm.trans hwr).symm hrel hwp
  have hmono : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P := by
    rw [pr.slots_eq]
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
      (framePrivateOwn_mono_env hpres01 hrel.slots_wf))))
  refine Reaches.conseq hmono (fun _ => Entails.rfl) ?_
  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
  obtain ⟨hlt, Hole, hfo, hup⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env1) (nextId := st1.nextId)
    hvalid hrel1.slots_len hfind
  have hst'_eq : st' = { st1 with slots := st1.slots.set slotId (some sv) } := by
    simp only [FnLiftState.setLoc, hrel1.slots_len, decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at hset
    exact hset.symm
  have hrel' : FnStateRel pl lay rb0 st' env1 rb atomBase := by
    rw [hst'_eq]; exact fnSetSlot_stateRel hrel1 (by rw [hrel1.slots_len]; exact hlt) hwf
  have hbupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P ⊢
      |==> (ctx ∗ regsOwn rb ∗
        ptsToUninit ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
    rw [hfo]
    have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env1 st1.nextId
      ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join)
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (slotOwn pl rb0 env1 st1.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join) atomBase ∗ Hole) ∗ P =
      (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
        slotOwn pl rb0 env1 st1.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join) atomBase
      by sep_perm)) ?_
    refine Entails.trans (sepConj_mono_right _ h1) ?_
    refine Entails.trans (bupd_frame_l _ _) ?_
    exact bupd_mono (Entails.of_eq (by sep_perm))
  refine Reaches.bupd_left hbupd ?_
  have hsp_ok : checkMemSPAligned (.str .X64 rt addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.str .X64 rt addr) rb =
      some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff,
            leBytes64 (rb.readReg64 rt),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb) := by
    dsimp only [evalMemWrite?]; rw [haddr_eq, hea_eq]
    dsimp only [applyAddrWritebackPure, encodeMemSizedPure]; rw [atomOff_add4]
  refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval (length_leBytes64 _) ?_
  have hrepack : ctx ∗ regsOwn rb ∗
      ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn rb ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots atomBase ∗ P := by
    rw [hst'_eq]; dsimp only; rw [← hup (some sv)]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn rb ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ (sepConj_mono_left _ ?_))))
    exact ptsTo_to_slotOwn8 hnon32 hden
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env1 P rb hrel' hwp1)

theorem liftFnInst_private_str_preSp_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt : Reg} {imm : BitVec 64}
    {st st1 st' : FnLiftState} {slotId : Nat} {sv : SymVal}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .str .X64 rt (.PreIndex .sp imm), reloc := .none } = true)
    (hlo : -(Int.ofNat lay.frameSize) ≤ st.spOff + imm.toInt)
    (hhi : st.spOff + imm.toInt ≤ 0)
    (hal : (st.spOff + imm.toInt) % 16 = 0)
    (hres : resolveDirectPrivateSlot lay .sp { st with spOff := st.spOff + imm.toInt } 0#64 8 = some slotId)
    (hsym : readRegSymForSlot64 st rt = some (sv, st1))
    (hset : ({ st1 with spOff := st.spOff + imm.toInt } : FnLiftState).setLoc (.slot slotId) (some sv) = some st')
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
  let newOff : Int := st.spOff + imm.toInt
  have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
    dsimp only [newOff]
    rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
  have hrel0 := fnStateRel_setSpOff hrel hsp_new ⟨hlo, hhi⟩ hal
  obtain ⟨hwr, _, _, _⟩ := fnSetLoc_meta hset
  have pr := readRegSymForSlot64_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hsym
  obtain ⟨env1, hrel1, hpres01, ⟨hnon32, hwf, hden⟩, hwp1⟩ :=
    fnPureRunAt_exec pr (hrev.symm.trans hwr).symm hrel hwp
  have hrel1_sp := fnStateRel_setSpOff hrel1 hsp_new ⟨hlo, hhi⟩ hal
  have hmono : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P := by
    rw [pr.slots_eq]
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
      (framePrivateOwn_mono_env hpres01 hrel.slots_wf))))
  refine Reaches.conseq hmono (fun _ => Entails.rfl) ?_
  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel0 hres
  have hea_eq' : rb.sp + imm = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
    simpa [MachineRegs.writeReg64, MachineRegs.readReg64, BitVec.add_zero] using hea_eq
  obtain ⟨hlt, Hole, hfo, hup⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env1) (nextId := st1.nextId)
    hvalid hrel1.slots_len hfind
  have hst'_eq : st' = { st1 with spOff := newOff, slots := st1.slots.set slotId (some sv) } := by
    simp only [FnLiftState.setLoc, hrel1.slots_len, decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at hset
    exact hset.symm
  have hrel' : FnStateRel pl lay rb0 st' env1 (rb.writeReg64 .sp (rb.sp + imm)) atomBase := by
    rw [hst'_eq]; exact fnSetSlot_stateRel hrel1_sp (by rw [hrel1_sp.slots_len]; exact hlt) hwf
  have hbupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P ⊢
      |==> (ctx ∗ regsOwn rb ∗
        ptsToUninit ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
    rw [hfo]
    have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env1 st1.nextId
      ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join)
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (slotOwn pl rb0 env1 st1.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join) atomBase ∗ Hole) ∗ P =
      (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
        slotOwn pl rb0 env1 st1.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join) atomBase
      by sep_perm)) ?_
    refine Entails.trans (sepConj_mono_right _ h1) ?_
    refine Entails.trans (bupd_frame_l _ _) ?_
    exact bupd_mono (Entails.of_eq (by sep_perm))
  refine Reaches.bupd_left hbupd ?_
  have hsp_ok : checkMemSPAligned (.str .X64 rt (.PreIndex .sp imm)) rb = true :=
    fnStateRel_checkAddrSPAligned hrel _
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.str .X64 rt (.PreIndex .sp imm)) rb =
      some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff,
            leBytes64 (rb.readReg64 rt),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 .sp (rb.sp + imm)) := by
    dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure, encodeMemSizedPure, MachineRegs.readReg64]
    rw [hea_eq', atomOff_add4]
  refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval (length_leBytes64 _) ?_
  have hrepack : ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
      ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots atomBase ∗ P := by
    rw [hst'_eq]; dsimp only; rw [← hup (some sv)]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ (sepConj_mono_left _ ?_))))
    exact ptsTo_to_slotOwn8 hnon32 hden
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env1 P _ hrel' hwp1)

theorem liftFnInst_private_str_postSp_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt : Reg} {imm : BitVec 64}
    {st st1 st' : FnLiftState} {slotId : Nat} {sv : SymVal}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .str .X64 rt (.PostIndex .sp imm), reloc := .none } = true)
    (hlo : -(Int.ofNat lay.frameSize) ≤ st.spOff + imm.toInt)
    (hhi : st.spOff + imm.toInt ≤ 0)
    (hal : (st.spOff + imm.toInt) % 16 = 0)
    (hres : resolveDirectPrivateSlot lay .sp st 0#64 8 = some slotId)
    (hsym : readRegSymForSlot64 st rt = some (sv, st1))
    (hset : ({ st1 with spOff := st.spOff + imm.toInt } : FnLiftState).setLoc (.slot slotId) (some sv) = some st')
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
  let newOff : Int := st.spOff + imm.toInt
  have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
    dsimp only [newOff]
    rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
  obtain ⟨hwr, _, _, _⟩ := fnSetLoc_meta hset
  have pr := readRegSymForSlot64_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hsym
  obtain ⟨env1, hrel1, hpres01, ⟨hnon32, hwf, hden⟩, hwp1⟩ :=
    fnPureRunAt_exec pr (hrev.symm.trans hwr).symm hrel hwp
  have hrel1_sp := fnStateRel_setSpOff hrel1 hsp_new ⟨hlo, hhi⟩ hal
  have hmono : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P := by
    rw [pr.slots_eq]
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
      (framePrivateOwn_mono_env hpres01 hrel.slots_wf))))
  refine Reaches.conseq hmono (fun _ => Entails.rfl) ?_
  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
  have hea_eq' : rb.sp = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
    simpa [MachineRegs.readReg64, BitVec.add_zero] using hea_eq
  obtain ⟨hlt, Hole, hfo, hup⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env1) (nextId := st1.nextId)
    hvalid hrel1.slots_len hfind
  have hst'_eq : st' = { st1 with spOff := newOff, slots := st1.slots.set slotId (some sv) } := by
    simp only [FnLiftState.setLoc, hrel1.slots_len, decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at hset
    exact hset.symm
  have hrel' : FnStateRel pl lay rb0 st' env1 (rb.writeReg64 .sp (rb.sp + imm)) atomBase := by
    rw [hst'_eq]; exact fnSetSlot_stateRel hrel1_sp (by rw [hrel1_sp.slots_len]; exact hlt) hwf
  have hbupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P ⊢
      |==> (ctx ∗ regsOwn rb ∗
        ptsToUninit ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
    rw [hfo]
    have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env1 st1.nextId
      ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join)
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (slotOwn pl rb0 env1 st1.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join) atomBase ∗ Hole) ∗ P =
      (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
        slotOwn pl rb0 env1 st1.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((st1.slots[slotId]?).join) atomBase
      by sep_perm)) ?_
    refine Entails.trans (sepConj_mono_right _ h1) ?_
    refine Entails.trans (bupd_frame_l _ _) ?_
    exact bupd_mono (Entails.of_eq (by sep_perm))
  refine Reaches.bupd_left hbupd ?_
  have hsp_ok : checkMemSPAligned (.str .X64 rt (.PostIndex .sp imm)) rb = true :=
    fnStateRel_checkAddrSPAligned hrel _
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.str .X64 rt (.PostIndex .sp imm)) rb =
      some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff,
            leBytes64 (rb.readReg64 rt),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb.writeReg64 .sp (rb.sp + imm)) := by
    dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure, encodeMemSizedPure, MachineRegs.readReg64]
    rw [hea_eq', atomOff_add4]
  refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval (length_leBytes64 _) ?_
  have hrepack : ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
      ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots atomBase ∗ P := by
    rw [hst'_eq]; dsimp only; rw [← hup (some sv)]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn (rb.writeReg64 .sp (rb.sp + imm)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (rb.readReg64 rt)) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ (sepConj_mono_left _ ?_))))
    exact ptsTo_to_slotOwn8 hnon32 hden
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env1 P _ hrel' hwp1)

theorem liftFnInst_private_str32_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {rt rn : Reg} {imm : BitVec 64} {addr : AddrMode}
    {st st1 st' : FnLiftState} {slotId id : Nat}
    {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (haddr_eq : evalAddrModePure rb addr = (rb.readReg64 rn + imm, none))
    (hchk : checkFnMachInst atom off { inst := .str .W32 rt addr, reloc := .none } = true)
    (hres : resolveDirectPrivateSlot lay rn st imm 8 = some slotId)
    (hr : st.readReg32 rt = some (id, st1))
    (hset : st1.setLoc (.slot slotId) (some (.ssa id .i32)) = some st')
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
  obtain ⟨hwr, _, _, _⟩ := fnSetLoc_meta hset
  have pr := fnReadReg32_run (lay := lay) (pl := pl) (callees := callees) (rb0 := rb0) (rb := rb) hr
  obtain ⟨env1, hrel1, hpres01, ⟨hid, hval⟩, hwp1⟩ :=
    fnPureRun_exec pr (hrev.symm.trans hwr).symm hrel hwp
  have hmono : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P := by
    rw [pr.slots_eq]
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
      (framePrivateOwn_mono_env hpres01 hrel.slots_wf))))
  refine Reaches.conseq hmono (fun _ => Entails.rfl) ?_
  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
  obtain ⟨hlt, Hole, hfo, hup⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env1) (nextId := st1.nextId)
    hvalid hrel1.slots_len hfind
  have hst'_eq : st' = { st1 with slots := st1.slots.set slotId (some (.ssa id .i32)) } := by
    simp only [FnLiftState.setLoc, hrel1.slots_len, decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at hset
    exact hset.symm
  have hrel' : FnStateRel pl lay rb0 st' env1 rb atomBase := by
    rw [hst'_eq]; exact fnSetSlot_stateRel hrel1 (by rw [hrel1.slots_len]; exact hlt) hid
  let ea := (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff
  have hbupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st1.nextId st1.slots atomBase ∗ P ⊢
      |==> (ctx ∗ regsOwn rb ∗ ptsToUninit ea 4 ∗
        (ptsToUninit (ea + 4#64) 4 ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
    rw [hfo]
    have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env1 st1.nextId ea 8 ((st1.slots[slotId]?).join)
    have hsplit : ptsToUninit ea 8 = ptsToUninit ea 4 ∗ ptsToUninit (ea + 4#64) 4 :=
      ptsToUninit_add (addr := ea) (m := 4) (n := 4) (by decide)
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (slotOwn pl rb0 env1 st1.nextId ea 8 ((st1.slots[slotId]?).join) atomBase ∗ Hole) ∗ P =
      (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
        slotOwn pl rb0 env1 st1.nextId ea 8 ((st1.slots[slotId]?).join) atomBase
      by sep_perm)) ?_
    refine Entails.trans (sepConj_mono_right _ h1) ?_
    refine Entails.trans (bupd_frame_l _ _) ?_
    exact bupd_mono (Entails.of_eq (by rw [hsplit]; sep_perm))
  refine Reaches.bupd_left hbupd ?_
  have hsp_ok : checkMemSPAligned (.str .W32 rt addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.str .W32 rt addr) rb =
      some (ea, leBytes32 (rb.readReg32 rt),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rb) := by
    dsimp only [evalMemWrite?]; rw [haddr_eq, hea_eq]
    dsimp only [applyAddrWritebackPure, encodeMemSizedPure, MachineRegs.readReg32]; rw [atomOff_add4]
  refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval (length_leBytes32 _) ?_
  have hrepack : ctx ∗ regsOwn rb ∗
      ptsTo ea .full (leBytes32 (rb.readReg32 rt)) ∗
      (ptsToUninit (ea + 4#64) 4 ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn rb ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env1 st'.nextId st'.slots atomBase ∗ P := by
    rw [hst'_eq]; dsimp only; rw [← hup (some (.ssa id .i32))]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗
        ptsTo ea .full (leBytes32 (rb.readReg32 rt)) ∗
        (ptsToUninit (ea + 4#64) 4 ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn rb ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        ((ptsTo ea .full (leBytes32 (rb.readReg32 rt)) ∗ ptsToUninit (ea + 4#64) 4) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ (sepConj_mono_left _ ?_))))
    exact ptsTo32_to_slotOwn8 hval
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env1 P rb hrel' hwp1)

theorem liftFnInst_stp_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {rt1 rt2 : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stp w rt1 rt2 addr, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .stp w rt1 rt2 addr, reloc := .none } = some st')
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
  have hstp_core : ∀ (stBase : FnLiftState) (env2 : List Val) (rbNext : MachineRegs)
      (slotOff s1 s2 : Nat) (sv1 sv2 : SymVal),
      stBase.slots = st.slots →
      (∀ id, id < st.nextId → envGet env2 (toDeBruijn stBase.nextId id) = envGet env (toDeBruijn st.nextId id)) →
      FnStateRel pl lay rb0 stBase env2 rbNext atomBase →
      lay.findSlotExact slotOff 8 = some s1 →
      lay.findSlotExact (slotOff + 8) 8 = some s2 →
      (∀ id, sv1 ≠ .ssa id .i32) →
      (∀ id, sv2 ≠ .ssa id .i32) →
      symValWf stBase.nextId sv1 →
      symValWf stBase.nextId sv2 →
      symValDenotes64 pl rb0 env2 stBase.nextId sv1 (rb.readReg64 rt1) atomBase →
      symValDenotes64 pl rb0 env2 stBase.nextId sv2 (rb.readReg64 rt2) atomBase →
      (do let st1 ← stBase.setLoc (.slot s1) (some sv1); st1.setLoc (.slot s2) (some sv2)) = some st' →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env2 P k →
      evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.stp .W64 rt1 rt2 addr) rb =
        some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff,
              leBytes64 (rb.readReg64 rt1) ++ leBytes64 (rb.readReg64 rt2),
              pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rbNext) →
      w = .W64 →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
    intro stBase env2 rbNext slotOff s1 s2 sv1 sv2 hslB hpres02 hrelB hf1 hf2
      hnon32_1 hnon32_2 hwf1 hwf2 hden1 hden2 hsets hwp2 heval hw64
    subst hw64
    have hmono : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
        ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 stBase.nextId stBase.slots atomBase ∗ P := by
      rw [hslB]
      exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
        (framePrivateOwn_mono_env hpres02 hrel.slots_wf))))
    refine Reaches.conseq hmono (fun _ => Entails.rfl) ?_
    obtain ⟨hlt1, hlt2, _, Hole, hfo, hup⟩ := framePrivateOwn_slot_pair_update
      (rb0 := rb0) (env := env2) (nextId := stBase.nextId) hvalid hrelB.slots_len hf1 hf2
    have hst'_eq : st' = { stBase with slots := (stBase.slots.set s1 (some sv1)).set s2 (some sv2) } := by
      simp only [bind, Option.bind, FnLiftState.setLoc, hrelB.slots_len,
        decide_eq_true hlt1, ↓reduceIte, List.length_set, decide_eq_true hlt2, Option.some.injEq] at hsets
      exact hsets.symm
    have hrel' : FnStateRel pl lay rb0 st' env2 rbNext atomBase := by
      rw [hst'_eq]
      have h1 := fnSetSlot_stateRel hrelB (by rw [hrelB.slots_len]; exact hlt1) hwf1
      exact fnSetSlot_stateRel h1 (by simp [hrelB.slots_len]; exact hlt2) hwf2
    have hsp_ok : checkMemSPAligned (.stp .W64 rt1 rt2 addr) rb = true :=
      fnStateRel_checkAddrSPAligned hrel addr
    let ea := (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff
    have hbupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 stBase.nextId stBase.slots atomBase ∗ P ⊢
        |==> (ctx ∗ regsOwn rb ∗ ptsToUninit ea 16 ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
      rw [hfo]
      have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env2 stBase.nextId ea 8 ((stBase.slots[s1]?).join)
      have h2 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env2 stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join)
      have h12 : (slotOwn pl rb0 env2 stBase.nextId ea 8 ((stBase.slots[s1]?).join) atomBase ∗
          slotOwn pl rb0 env2 stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join) atomBase) ⊢
          |==> ptsToUninit ea 16 := by
        refine Entails.trans (sepConj_mono h1 h2) ?_
        refine Entails.trans (bupd_sepConj _ _) (bupd_mono ?_)
        have hsum : (8 : Nat) + 8 ≤ 2 ^ 64 := by decide
        have hadd := ptsToUninit_add (addr := ea) (m := 8) (n := 8) hsum
        exact Entails.of_eq hadd.symm
      refine Entails.trans (Entails.of_eq (show
        ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          (slotOwn pl rb0 env2 stBase.nextId ea 8 ((stBase.slots[s1]?).join) atomBase ∗
           slotOwn pl rb0 env2 stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join) atomBase ∗ Hole) ∗ P =
        (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
          (slotOwn pl rb0 env2 stBase.nextId ea 8 ((stBase.slots[s1]?).join) atomBase ∗
           slotOwn pl rb0 env2 stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join) atomBase)
        by sep_perm)) ?_
      refine Entails.trans (sepConj_mono_right _ h12) (Entails.trans (bupd_frame_l _ _) ?_)
      exact bupd_mono (Entails.of_eq (by sep_perm))
    refine Reaches.bupd_left hbupd ?_
    have hlen16 : (leBytes64 (rb.readReg64 rt1) ++ leBytes64 (rb.readReg64 rt2)).length = 16 := by
      simp
    refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval hlen16 ?_
    have hrepack : ctx ∗ regsOwn rbNext ∗
        ptsTo ea .full (leBytes64 (rb.readReg64 rt1) ++ leBytes64 (rb.readReg64 rt2)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
        ctx ∗ regsOwn rbNext ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env2 st'.nextId st'.slots atomBase ∗ P := by
      rw [hst'_eq]; dsimp only; rw [← hup (some sv1) (some sv2)]
      have hsplit := ptsTo_append (addr := ea) (dq := .full)
        (bs1 := leBytes64 (rb.readReg64 rt1)) (bs2 := leBytes64 (rb.readReg64 rt2))
        (by simp)
      rw [hsplit, length_leBytes64]
      refine Entails.trans (Entails.of_eq (show
        ctx ∗ regsOwn rbNext ∗
          (ptsTo ea .full (leBytes64 (rb.readReg64 rt1)) ∗
           ptsTo (ea + 8#64) .full (leBytes64 (rb.readReg64 rt2))) ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
        ctx ∗ regsOwn rbNext ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          (ptsTo ea .full (leBytes64 (rb.readReg64 rt1)) ∗
           ptsTo (ea + 8#64) .full (leBytes64 (rb.readReg64 rt2)) ∗ Hole) ∗ P
        by sep_perm)) ?_
      refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ ?_)))
      exact sepConj_mono (ptsTo_to_slotOwn8 hnon32_1 hden1) (sepConj_mono_left _ (ptsTo_to_slotOwn8 hnon32_2 hden2))
    exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env2 P rbNext hrel' hwp2)
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W32 =>
    cases addr with
    | Offset _ _ | UnscaledOffset _ _ | PreIndex _ _ | PostIndex _ _ =>
      exact liftFnStpGen32_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | _ => simp at hlift
  | W64 =>
    cases addr with
    | Offset rn imm =>
      dsimp only at hlift
      cases hpair : resolveDirectPrivateSlotPair lay rn st imm with
      | none =>
        rw [hpair] at hlift
        exact liftFnStpGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | some sp =>
        rcases sp with ⟨s1, s2⟩; simp only [hpair, bind, Option.bind] at hlift
        cases hsym1 : readRegSymForSlot64 st rt1 with
        | none => simp [hsym1] at hlift
        | some p1 =>
          rcases p1 with ⟨sv1, st1⟩; simp only [hsym1] at hlift
          cases hsym2 : readRegSymForSlot64 st1 rt2 with
          | none => simp [hsym2] at hlift
          | some p2 =>
            rcases p2 with ⟨sv2, st2⟩; simp only [hsym2] at hlift
            have hrev2 : st2.revOps = delta ++ st.revOps := by
              cases hs1 : st2.setLoc (.slot s1) (some sv1) with
              | none => simp [hs1] at hlift
              | some st3 =>
                simp only [hs1] at hlift
                obtain ⟨hr1, _, _, _⟩ := fnSetLoc_meta hs1
                obtain ⟨hr2, _, _, _⟩ := fnSetLoc_meta hlift
                exact (hr2.trans hr1).symm.trans hrev
            have pr1 := readRegSymForSlot64_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hsym1
            have pr2 := readRegSymForSlot64_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hsym2
            have pr12 := pr1.bind pr2
            obtain ⟨env2, hrel2, hpres02,
              ⟨⟨env1, ⟨hnon32_1, hwf1, hden1⟩, hpres12⟩, ⟨hnon32_2, hwf2, hden2⟩⟩, hwp2⟩ :=
              fnPureRunAt_exec pr12 hrev2 hrel hwp
            have hwf1' : symValWf st2.nextId sv1 := symValWf_mono pr2.nextId_le hwf1
            have hden1' : symValDenotes64 pl rb0 env2 st2.nextId sv1 (rb.readReg64 rt1) atomBase :=
              symValDenotes64_mono hpres12 hwf1 hden1
            obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel hpair
            refine hstp_core st2 env2 rb slotOff s1 s2 sv1 sv2 pr12.slots_eq hpres02 hrel2 hf1 hf2
              hnon32_1 hnon32_2 hwf1' hwf2 hden1' hden2 hlift hwp2 ?_ rfl
            dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure, encodeMemSizedPure]
            rw [hea_eq, atomOff_add4]
    | PreIndex rn imm =>
      cases rn with
      | gpr _ | xzr =>
        exact liftFnStpGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | sp =>
        dsimp only at hlift
        let newOff : Int := st.spOff + imm.toInt
        by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
            decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
        · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
          simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
          let st0 : FnLiftState := { st with spOff := newOff }
          have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
            dsimp only [newOff]
            rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
          have hrel0 := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
          cases hpair : resolveDirectPrivateSlotPair lay .sp st0 0#64 with
          | none => simp [st0, newOff, hpair] at hlift
          | some sp =>
            rcases sp with ⟨s1, s2⟩; simp only [st0, newOff, hpair, bind, Option.bind] at hlift
            cases hsym1 : readRegSymForSlot64 st rt1 with
            | none => simp [hsym1] at hlift
            | some p1 =>
              rcases p1 with ⟨sv1, st1⟩; simp only [hsym1] at hlift
              cases hsym2 : readRegSymForSlot64 st1 rt2 with
              | none => simp [hsym2] at hlift
              | some p2 =>
                rcases p2 with ⟨sv2, st2⟩; simp only [hsym2] at hlift
                let st3 : FnLiftState := { st2 with spOff := newOff }
                have hrev2 : st2.revOps = delta ++ st.revOps := by
                  cases hs1 : st3.setLoc (.slot s1) (some sv1) with
                  | none => simp [st3, newOff, hs1] at hlift
                  | some st4 =>
                    simp only [st3, newOff, hs1] at hlift
                    obtain ⟨hr1, _, _, _⟩ := fnSetLoc_meta hs1
                    obtain ⟨hr2, _, _, _⟩ := fnSetLoc_meta hlift
                    exact (hr2.trans hr1).symm.trans hrev
                have pr1 := readRegSymForSlot64_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hsym1
                have pr2 := readRegSymForSlot64_run (pl := pl) (lay := lay) (callees := callees) (rb0 := rb0) (rb := rb) (atomBase := atomBase) hsym2
                have pr12 := pr1.bind pr2
                obtain ⟨env2, hrel2, hpres02,
                  ⟨⟨env1, ⟨hnon32_1, hwf1, hden1⟩, hpres12⟩, ⟨hnon32_2, hwf2, hden2⟩⟩, hwp2⟩ :=
                  fnPureRunAt_exec pr12 hrev2 hrel hwp
                have hwf1' : symValWf st3.nextId sv1 := symValWf_mono pr2.nextId_le hwf1
                have hden1' : symValDenotes64 pl rb0 env2 st3.nextId sv1 (rb.readReg64 rt1) atomBase :=
                  symValDenotes64_mono hpres12 hwf1 hden1
                have hrel3 := fnStateRel_setSpOff hrel2 hsp_new hcond.1 hcond.2
                obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel0 hpair
                have hea_eq' : rb.sp + imm =
                    (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
                  have hsp0 : (rb.writeReg64 .sp (rb.sp + imm)).readReg64 .sp + 0#64 = rb.sp + imm := by
                    simp [MachineRegs.writeReg64, MachineRegs.readReg64]
                  exact hsp0.symm.trans hea_eq
                refine hstp_core st3 env2 (rb.writeReg64 .sp (rb.sp + imm)) slotOff s1 s2 sv1 sv2
                  pr12.slots_eq hpres02 hrel3 hf1 hf2 hnon32_1 hnon32_2 hwf1' hwf2 hden1' hden2 hlift hwp2 ?_ rfl
                dsimp only [evalMemWrite?, evalAddrModePure, applyAddrWritebackPure, encodeMemSizedPure, MachineRegs.readReg64]
                rw [hea_eq', atomOff_add4]
        · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift
          cases hlift
    | UnscaledOffset _ _ | PostIndex _ _ =>
      exact liftFnStpGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
    | RegOffset _ _ _ _ => simp at hlift

theorem liftFnInst_ldp_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {w : RegWidth} {signed : Bool} {rt1 rt2 : Reg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldp w signed rt1 rt2 addr, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .ldp w signed rt1 rt2 addr, reloc := .none } = some st')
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
  have hldp_core : ∀ (stBase : FnLiftState) (rbBase : MachineRegs) (slotOff s1 s2 : Nat) (sv1 sv2 : SymVal),
      stBase.nextId = st.nextId →
      stBase.revOps = st.revOps →
      stBase.slots = st.slots →
      FnStateRel pl lay rb0 stBase env rbBase atomBase →
      lay.findSlotExact slotOff 8 = some s1 →
      lay.findSlotExact (slotOff + 8) 8 = some s2 →
      (st.slots[s1]?).join = some sv1 →
      (st.slots[s2]?).join = some sv2 →
      (∀ id, sv1 ≠ .ssa id .i32) →
      (∀ id, sv2 ≠ .ssa id .i32) →
      (do let st1 ← stBase.writeGpr rt1 sv1; st1.writeGpr rt2 sv2) = some st' →
      (evalAddrModePure rb addr).1 = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff →
      applyAddrWritebackPure rb (evalAddrModePure rb addr).2 = rbBase →
      w = .W64 → signed = false →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
    intro stBase rbBase slotOff s1 s2 sv1 sv2 hnB hrB hslB hrelB hf1 hf2 hsl1 hsl2 hnon32_1 hnon32_2 hws hea hwb hw64 hns
    subst hw64; subst hns
    cases hw1 : stBase.writeGpr rt1 sv1 with
    | none => simp [hw1] at hws
    | some st1 =>
      simp only [hw1, bind, Option.bind] at hws
      obtain ⟨hwr1, hn1, hsl1m, _, _⟩ := fnWriteGpr_meta hw1
      obtain ⟨hwr2, hn2, hsl2m, _, _⟩ := fnWriteGpr_meta hws
      have hd : delta = [] := List.append_cancel_right (hrev.symm.trans (hwr2.trans (hwr1.trans hrB)))
      subst hd
      obtain ⟨_, _, _, Hole, hfo, _⟩ := framePrivateOwn_slot_pair_update
        (rb0 := rb0) (env := env) (nextId := st.nextId) hvalid hrel.slots_len hf1 hf2
      let ea := (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff
      rw [hfo, hsl1, hsl2, slotOwn8_some_eq _ _ _ _ _ hnon32_1, slotOwn8_some_eq _ _ _ _ _ hnon32_2]
      refine Reaches.conseq (Entails.of_eq (show
        ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          ((∃ₛ v1, ⌜symValDenotes64 pl rb0 env st.nextId sv1 v1 atomBase⌝ ∗ ptsTo ea .full (leBytes64 v1)) ∗
           (∃ₛ v2, ⌜symValDenotes64 pl rb0 env st.nextId sv2 v2 atomBase⌝ ∗ ptsTo (ea + 8#64) .full (leBytes64 v2)) ∗
           Hole) ∗ P =
        (∃ₛ v2, ∃ₛ v1, ⌜symValDenotes64 pl rb0 env st.nextId sv1 v1 atomBase⌝ ∗ ⌜symValDenotes64 pl rb0 env st.nextId sv2 v2 atomBase⌝ ∗
          ctx ∗ regsOwn rb ∗ (ptsTo ea .full (leBytes64 v1) ∗ ptsTo (ea + 8#64) .full (leBytes64 v2)) ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P))
        by
          simp only [sepExists_sepConj_left, sepExists_sepConj_right]
          congr 1; funext v2; congr 1; funext v1; sep_perm)) (fun _ => Entails.rfl) ?_
      apply Reaches.exists_left; intro v2
      apply Reaches.exists_left; intro v1
      apply Reaches.pure_left; intro hden1
      apply Reaches.pure_left; intro hden2
      have hwf1 := hrel.slots_wf s1 sv1 hsl1
      have hwf2 := hrel.slots_wf s2 sv2 hsl2
      have hrel1 := fnWriteGpr_stateRel (v := v1) hrelB hw1 (by rw [hnB]; exact hwf1) (by rw [hnB]; exact hden1)
      have hrel2 := fnWriteGpr_stateRel (v := v2) hrel1 hws (by rw [hn1, hnB]; exact hwf2) (by rw [hn1, hnB]; exact hden2)
      have hjoin := ptsTo_append (addr := ea) (dq := .full) (bs1 := leBytes64 v1) (bs2 := leBytes64 v2)
        (by simp)
      rw [length_leBytes64] at hjoin
      refine Reaches.conseq (Entails.of_eq (by rw [← hjoin])) (fun _ => Entails.rfl) ?_
      have hsp_ok : checkMemSPAligned (.ldp .W64 false rt1 rt2 addr) rb = true :=
        fnStateRel_checkAddrSPAligned hrel addr
      have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldp .W64 false rt1 rt2 addr) rb = some (ea, 16) := by
        dsimp only [evalMemReadAddr?, MemWidth.bytes]; rw [hea]; rfl
      have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (.ldp .W64 false rt1 rt2 addr) rb (leBytes64 v1 ++ leBytes64 v2) =
          some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
            (rbBase.writeReg64 rt1 v1).writeReg64 rt2 v2) := by
        change some ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64,
          ((applyAddrWritebackPure rb (evalAddrModePure rb addr).2).writeReg64 rt1
              (word64OfBytesLE (leBytes64 v1 ++ leBytes64 v2) 0)).writeReg64 rt2
            (word64OfBytesLE (leBytes64 v1 ++ leBytes64 v2) 8)) = _
        rw [hwb, word64OfBytesLE_append_leBytes64_zero, word64OfBytesLE_append_leBytes64_eight,
            word64OfBytesLE_leBytes64, atomOff_add4]
      have hlen16 : (leBytes64 v1 ++ leBytes64 v2).length = 16 := by simp
      refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had hlen16 hfin ?_
      have hrepack : ctx ∗ regsOwn ((rbBase.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗
          ptsTo ea .full (leBytes64 v1 ++ leBytes64 v2) ∗
          (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
          ctx ∗ regsOwn ((rbBase.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗
          StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st'.nextId st'.slots atomBase ∗ P := by
        rw [hn2, hn1, hnB, hsl2m, hsl1m, hslB, hfo, hsl1, hsl2, hjoin]
        refine Entails.trans (Entails.of_eq (show
          ctx ∗ regsOwn ((rbBase.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗
            (ptsTo ea .full (leBytes64 v1) ∗ ptsTo (ea + 8#64) .full (leBytes64 v2)) ∗
            (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
          ctx ∗ regsOwn ((rbBase.writeReg64 rt1 v1).writeReg64 rt2 v2) ∗
            StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
            (ptsTo ea .full (leBytes64 v1) ∗ ptsTo (ea + 8#64) .full (leBytes64 v2) ∗ Hole) ∗ P
          by sep_perm)) ?_
        refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ ?_)))
        exact sepConj_mono (ptsTo_to_slotOwn8 hnon32_1 hden1) (sepConj_mono_left _ (ptsTo_to_slotOwn8 hnon32_2 hden2))
      exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P _ hrel2 hwp)
  unfold liftFnInst at hlift; dsimp only at hlift
  cases w with
  | W32 =>
    cases signed with
    | true => simp at hlift
    | false =>
      cases addr with
      | Offset _ _ | UnscaledOffset _ _ | PreIndex _ _ | PostIndex _ _ =>
        exact liftFnLdpGen32_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | _ => simp at hlift
  | W64 =>
    cases signed with
    | true =>
      cases addr with
      | Offset _ _ | UnscaledOffset _ _ | PreIndex _ _ | PostIndex _ _ =>
        exact liftFnLdpGenSW_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | _ => simp at hlift
    | false =>
      cases addr with
      | Offset rn imm =>
        dsimp only at hlift
        by_cases heq : (rt1 == rt2) = true
        · simp [heq] at hlift
        · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
          cases hpair : resolveDirectPrivateSlotPair lay rn st imm with
          | none =>
            rw [hpair] at hlift
            exact liftFnLdpGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
          | some sp =>
            rcases sp with ⟨s1, s2⟩; simp only [hpair, bind, Option.bind] at hlift
            cases hsl1 : readPrivateSlot64 st s1 with
            | none => simp [hsl1] at hlift
            | some sv1 =>
              simp only [hsl1] at hlift
              cases hsl2 : readPrivateSlot64 st s2 with
              | none => simp [hsl2] at hlift
              | some sv2 =>
                simp only [hsl2] at hlift
                obtain ⟨hsl1', hn1⟩ := readPrivateSlot64_spec hsl1
                obtain ⟨hsl2', hn2⟩ := readPrivateSlot64_spec hsl2
                obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel hpair
                exact hldp_core st rb slotOff s1 s2 sv1 sv2 rfl rfl rfl hrel hf1 hf2 hsl1' hsl2' hn1 hn2 hlift
                  (by simpa [evalAddrModePure] using hea_eq) rfl rfl rfl
      | PostIndex rn imm =>
        cases rn with
        | gpr _ | xzr =>
          exact liftFnLdpGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
        | sp =>
          dsimp only at hlift
          by_cases heq : (rt1 == rt2) = true
          · simp [heq] at hlift
          · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
            cases hpair : resolveDirectPrivateSlotPair lay .sp st 0#64 with
            | none => simp [hpair] at hlift
            | some sp =>
              rcases sp with ⟨s1, s2⟩; simp only [hpair, bind, Option.bind] at hlift
              cases hsl1 : readPrivateSlot64 st s1 with
              | none => simp [hsl1] at hlift
              | some sv1 =>
                simp only [hsl1] at hlift
                cases hsl2 : readPrivateSlot64 st s2 with
                | none => simp [hsl2] at hlift
                | some sv2 =>
                  simp only [hsl2] at hlift
                  obtain ⟨hsl1', hn1⟩ := readPrivateSlot64_spec hsl1
                  obtain ⟨hsl2', hn2⟩ := readPrivateSlot64_spec hsl2
                  let newOff : Int := st.spOff + imm.toInt
                  by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
                      decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
                  · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
                    simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
                    let st0 : FnLiftState := { st with spOff := newOff }
                    have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
                      dsimp only [newOff]
                      rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
                    have hrel0 := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
                    obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel hpair
                    exact hldp_core st0 (rb.writeReg64 .sp (rb.sp + imm)) slotOff s1 s2 sv1 sv2
                      rfl rfl rfl hrel0 hf1 hf2 hsl1' hsl2' hn1 hn2 hlift
                      (by simpa [evalAddrModePure, BitVec.add_zero] using hea_eq)
                      (by simp [evalAddrModePure, applyAddrWritebackPure, MachineRegs.readReg64]) rfl rfl
                  · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift
                    cases hlift
      | UnscaledOffset _ _ | PreIndex _ _ =>
        exact liftFnLdpGen_sound hvalid hctx hatom_align hchk hlift hrev hrel hwp hcont
      | RegOffset _ _ _ _ => simp at hlift

/-! ## Private-Slot Callee-Saved SIMD (`d8`–`d15`) Save/Restore Soundness -/

private theorem truncate64_zeroExtend128 (v : BitVec 64) : (v.zeroExtend 128).truncate 64 = v := by
  apply BitVec.eq_of_toNat_eq; simp

theorem liftFnInst_private_ldrSimdD_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {vt : VReg} {addr : AddrMode}
    {st stBase st' : FnLiftState} {slotId slotOff : Nat} {c : SimdCalleeReg}
    {delta opsTail : List Op} {env : List Val} {rb rbBase : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldrSimd .D64 vt addr, reloc := .none } = true)
    (hvt : vt = c.toIdx)
    (hfind : lay.findSlotExact slotOff 8 = some slotId)
    (hslot : (st.slots[slotId]?).join = some (.savedD c))
    (hea : (evalAddrModePure rb addr).1 = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff)
    (hwb : applyAddrWritebackPure rb (evalAddrModePure rb addr).2 = rbBase)
    (hrevB : stBase.revOps = st.revOps)
    (hnB : stBase.nextId = st.nextId)
    (hslB : stBase.slots = st.slots)
    (hst' : st' = stBase.restoreDSaved c)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hrelB : FnStateRel pl lay rb0 stBase env rbBase atomBase)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  subst hvt; subst hst'
  have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hrevB)
  subst hd
  obtain ⟨_, Hole, hfo, _⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env) (nextId := st.nextId)
    hvalid hrel.slots_len hfind
  have hnon32 : ∀ id, SymVal.savedD c ≠ .ssa id .i32 := fun _ h => by cases h
  rw [hfo, hslot, slotOwn8_some_eq _ _ _ _ _ hnon32]
  refine Reaches.conseq (Entails.of_eq (show
    ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      ((∃ₛ v, ⌜symValDenotes64 pl rb0 env st.nextId (.savedD c) v atomBase⌝ ∗
          ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v)) ∗
        Hole) ∗ P =
    (∃ₛ v, ⌜symValDenotes64 pl rb0 env st.nextId (.savedD c) v atomBase⌝ ∗
      ctx ∗ regsOwn rb ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P))
    by simp only [sepExists_sepConj_left, sepExists_sepConj_right]; congr 1; funext v; sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.exists_left; intro v
  apply Reaches.pure_left; intro hden
  have hrel' := fnRestoreDSaved_stateRel (val := v.zeroExtend 128) hrelB
    ((truncate64_zeroExtend128 v).trans hden)
  have hsp_ok : checkMemSPAligned (.ldrSimd .D64 c.toIdx addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldrSimd .D64 c.toIdx addr) rb =
      some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff, 8) := by
    dsimp only [evalMemReadAddr?, SimdMemSize.bytes]; rw [hea]
  have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldrSimd .D64 c.toIdx addr) rb (leBytes64 v) =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
        rbBase.writeVReg128 c.toIdx (v.zeroExtend 128)) := by
    dsimp only [evalMemReadFinish?, decodeSimdSizedPure]
    rw [hwb, word64OfBytesLE_leBytes64, atomOff_add4]
  refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had (length_leBytes64 v) hfin ?_
  have hrepack : ctx ∗ regsOwn (rbBase.writeVReg128 c.toIdx (v.zeroExtend 128)) ∗
      ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn (rbBase.writeVReg128 c.toIdx (v.zeroExtend 128)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env (stBase.restoreDSaved c).nextId (stBase.restoreDSaved c).slots atomBase ∗ P := by
    dsimp only [FnLiftState.restoreDSaved]
    rw [hnB, hslB, hfo, hslot]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn (rbBase.writeVReg128 c.toIdx (v.zeroExtend 128)) ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn (rbBase.writeVReg128 c.toIdx (v.zeroExtend 128)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 v) ∗ Hole) ∗ P
      by sep_perm)) ?_
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
      (sepConj_mono_left _ (ptsTo_to_slotOwn8 hnon32 hden)))))
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P _ hrel' hwp)

theorem liftFnInst_private_strSimdD_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {vt : VReg} {addr : AddrMode}
    {st stBase st' : FnLiftState} {slotId slotOff : Nat} {c : SimdCalleeReg}
    {delta opsTail : List Op} {env : List Val} {rb rbNext : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .strSimd .D64 vt addr, reloc := .none } = true)
    (hof : SimdCalleeReg.ofVReg? vt = some c)
    (hbit : st.dSaved.getLsbD c.bitIdx = true)
    (hfind : lay.findSlotExact slotOff 8 = some slotId)
    (hrevB : stBase.revOps = st.revOps)
    (hnB : stBase.nextId = st.nextId)
    (hslB : stBase.slots = st.slots)
    (hset : stBase.setLoc (.slot slotId) (some (.savedD c)) = some st')
    (hea : (evalAddrModePure rb addr).1 = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff)
    (hwb : applyAddrWritebackPure rb (evalAddrModePure rb addr).2 = rbNext)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hrelB : FnStateRel pl lay rb0 stBase env rbNext atomBase)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  obtain ⟨hwr, _, _, _⟩ := fnSetLoc_meta hset
  have hd : delta = [] := List.append_cancel_right (hrev.symm.trans (hwr.trans hrevB))
  subst hd
  have hvt : vt = c.toIdx := SimdCalleeReg.ofVReg?_eq_some hof
  have hval_eq : (rb.readVReg128 vt).truncate 64 = c.read rb0 := by
    rw [hvt, ← SimdCalleeReg.read_eq_readVReg128]; exact hrel.d_saved c hbit
  obtain ⟨hlt, Hole, hfo, hup⟩ := framePrivateOwn_slot_update (rb0 := rb0) (env := env) (nextId := stBase.nextId)
    hvalid hrelB.slots_len hfind
  have hst'_eq : st' = { stBase with slots := stBase.slots.set slotId (some (.savedD c)) } := by
    simp only [FnLiftState.setLoc, hrelB.slots_len, decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at hset
    exact hset.symm
  have hrel' : FnStateRel pl lay rb0 st' env rbNext atomBase := by
    rw [hst'_eq]; exact fnSetSlot_stateRel hrelB (by rw [hrelB.slots_len]; exact hlt) trivial
  have hbupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
      |==> (ctx ∗ regsOwn rb ∗
        ptsToUninit ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
    rw [← hnB, ← hslB, hfo]
    have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env stBase.nextId
      ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((stBase.slots[slotId]?).join)
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (slotOwn pl rb0 env stBase.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((stBase.slots[slotId]?).join) atomBase ∗ Hole) ∗ P =
      (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
        slotOwn pl rb0 env stBase.nextId ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) 8 ((stBase.slots[slotId]?).join) atomBase
      by sep_perm)) ?_
    refine Entails.trans (sepConj_mono_right _ h1) ?_
    refine Entails.trans (bupd_frame_l _ _) ?_
    exact bupd_mono (Entails.of_eq (by sep_perm))
  refine Reaches.bupd_left hbupd ?_
  have hsp_ok : checkMemSPAligned (.strSimd .D64 vt addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.strSimd .D64 vt addr) rb =
      some ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff,
            leBytes64 (c.read rb0),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rbNext) := by
    dsimp only [evalMemWrite?, encodeSimdSizedPure]
    rw [hea, hwb, hval_eq, atomOff_add4]
  refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval (length_leBytes64 _) ?_
  have hrepack : ctx ∗ regsOwn rbNext ∗
      ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (c.read rb0)) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn rbNext ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st'.nextId st'.slots atomBase ∗ P := by
    rw [hst'_eq]; dsimp only; rw [← hup (some (.savedD c))]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rbNext ∗
        ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (c.read rb0)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn rbNext ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff) .full (leBytes64 (c.read rb0)) ∗ Hole) ∗ P
      by sep_perm)) ?_
    exact sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _
      (sepConj_mono_left _ (ptsTo_to_slotOwn8 (fun _ h => by cases h) rfl)))))
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P rbNext hrel' hwp)

theorem liftFnInst_private_ldpSimdD_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {vt1 vt2 : VReg} {addr : AddrMode}
    {st stBase st' : FnLiftState} {slotOff s1 s2 : Nat} {c1 c2 : SimdCalleeReg}
    {delta opsTail : List Op} {env : List Val} {rb rbBase : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldpSimd .D64 vt1 vt2 addr, reloc := .none } = true)
    (hvt1 : vt1 = c1.toIdx) (hvt2 : vt2 = c2.toIdx)
    (hf1 : lay.findSlotExact slotOff 8 = some s1)
    (hf2 : lay.findSlotExact (slotOff + 8) 8 = some s2)
    (hsl1 : (st.slots[s1]?).join = some (.savedD c1))
    (hsl2 : (st.slots[s2]?).join = some (.savedD c2))
    (hea : (evalAddrModePure rb addr).1 = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff)
    (hwb : applyAddrWritebackPure rb (evalAddrModePure rb addr).2 = rbBase)
    (hrevB : stBase.revOps = st.revOps)
    (hnB : stBase.nextId = st.nextId)
    (hslB : stBase.slots = st.slots)
    (hst' : st' = (stBase.restoreDSaved c1).restoreDSaved c2)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hrelB : FnStateRel pl lay rb0 stBase env rbBase atomBase)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  subst hvt1; subst hvt2; subst hst'
  have hd : delta = [] := List.append_cancel_right (hrev.symm.trans hrevB)
  subst hd
  obtain ⟨_, _, _, Hole, hfo, _⟩ := framePrivateOwn_slot_pair_update
    (rb0 := rb0) (env := env) (nextId := st.nextId) hvalid hrel.slots_len hf1 hf2
  let ea := (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff
  have hnon32_1 : ∀ id, SymVal.savedD c1 ≠ .ssa id .i32 := fun _ h => by cases h
  have hnon32_2 : ∀ id, SymVal.savedD c2 ≠ .ssa id .i32 := fun _ h => by cases h
  rw [hfo, hsl1, hsl2, slotOwn8_some_eq _ _ _ _ _ hnon32_1, slotOwn8_some_eq _ _ _ _ _ hnon32_2]
  refine Reaches.conseq (Entails.of_eq (show
    ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      ((∃ₛ v1, ⌜symValDenotes64 pl rb0 env st.nextId (.savedD c1) v1 atomBase⌝ ∗ ptsTo ea .full (leBytes64 v1)) ∗
       (∃ₛ v2, ⌜symValDenotes64 pl rb0 env st.nextId (.savedD c2) v2 atomBase⌝ ∗ ptsTo (ea + 8#64) .full (leBytes64 v2)) ∗
       Hole) ∗ P =
    (∃ₛ v2, ∃ₛ v1,
      ⌜symValDenotes64 pl rb0 env st.nextId (.savedD c1) v1 atomBase⌝ ∗
      ⌜symValDenotes64 pl rb0 env st.nextId (.savedD c2) v2 atomBase⌝ ∗
      ctx ∗ regsOwn rb ∗ (ptsTo ea .full (leBytes64 v1) ∗ ptsTo (ea + 8#64) .full (leBytes64 v2)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P))
    by
      simp only [sepExists_sepConj_left, sepExists_sepConj_right]
      congr 1; funext v2
      congr 1; funext v1
      sep_perm)) (fun _ => Entails.rfl) ?_
  apply Reaches.exists_left; intro v2
  apply Reaches.exists_left; intro v1
  apply Reaches.pure_left; intro hden1
  apply Reaches.pure_left; intro hden2
  have hrel1 := fnRestoreDSaved_stateRel (val := v1.zeroExtend 128) hrelB
    ((truncate64_zeroExtend128 v1).trans hden1)
  have hrel2 := fnRestoreDSaved_stateRel (val := v2.zeroExtend 128) hrel1
    ((truncate64_zeroExtend128 v2).trans hden2)
  have hjoin := ptsTo_append (addr := ea) (dq := .full) (bs1 := leBytes64 v1) (bs2 := leBytes64 v2) (by simp)
  rw [length_leBytes64] at hjoin
  refine Reaches.conseq (Entails.of_eq (by rw [← hjoin])) (fun _ => Entails.rfl) ?_
  have hsp_ok : checkMemSPAligned (.ldpSimd .D64 c1.toIdx c2.toIdx addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  have had : evalMemReadAddr? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldpSimd .D64 c1.toIdx c2.toIdx addr) rb = some (ea, 16) := by
    dsimp only [evalMemReadAddr?, SimdMemSize.bytes]; rw [hea]
  have hfin : evalMemReadFinish? (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (.ldpSimd .D64 c1.toIdx c2.toIdx addr) rb (leBytes64 v1 ++ leBytes64 v2) =
      some (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4),
        (rbBase.writeVReg128 c1.toIdx (v1.zeroExtend 128)).writeVReg128 c2.toIdx (v2.zeroExtend 128)) := by
    dsimp only [evalMemReadFinish?, decodeSimdSizedPure, SimdMemSize.bytes]
    rw [hwb, word64OfBytesLE_append_leBytes64_zero, word64OfBytesLE_append_leBytes64_eight,
        word64OfBytesLE_leBytes64, atomOff_add4]
  have hlen16 : (leBytes64 v1 ++ leBytes64 v2).length = 16 := by simp
  refine step_fnAtom_ldr_exact hctx hatom_align hchk hsp_ok had hlen16 hfin ?_
  have hrepack : ctx ∗ regsOwn ((rbBase.writeVReg128 c1.toIdx (v1.zeroExtend 128)).writeVReg128 c2.toIdx (v2.zeroExtend 128)) ∗
      ptsTo ea .full (leBytes64 v1 ++ leBytes64 v2) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn ((rbBase.writeVReg128 c1.toIdx (v1.zeroExtend 128)).writeVReg128 c2.toIdx (v2.zeroExtend 128)) ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env ((stBase.restoreDSaved c1).restoreDSaved c2).nextId
        ((stBase.restoreDSaved c1).restoreDSaved c2).slots atomBase ∗ P := by
    dsimp only [FnLiftState.restoreDSaved]
    rw [hnB, hslB, hfo, hsl1, hsl2, hjoin]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn ((rbBase.writeVReg128 c1.toIdx (v1.zeroExtend 128)).writeVReg128 c2.toIdx (v2.zeroExtend 128)) ∗
        (ptsTo ea .full (leBytes64 v1) ∗ ptsTo (ea + 8#64) .full (leBytes64 v2)) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn ((rbBase.writeVReg128 c1.toIdx (v1.zeroExtend 128)).writeVReg128 c2.toIdx (v2.zeroExtend 128)) ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ea .full (leBytes64 v1) ∗ ptsTo (ea + 8#64) .full (leBytes64 v2) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ ?_)))
    exact sepConj_mono (ptsTo_to_slotOwn8 hnon32_1 hden1) (sepConj_mono_left _ (ptsTo_to_slotOwn8 hnon32_2 hden2))
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P _ hrel2 hwp)

theorem liftFnInst_private_stpSimdD_sound {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {vt1 vt2 : VReg} {addr : AddrMode}
    {st stBase st' : FnLiftState} {slotOff s1 s2 : Nat} {c1 c2 : SimdCalleeReg}
    {delta opsTail : List Op} {env : List Val} {rb rbNext : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stpSimd .D64 vt1 vt2 addr, reloc := .none } = true)
    (hof1 : SimdCalleeReg.ofVReg? vt1 = some c1)
    (hof2 : SimdCalleeReg.ofVReg? vt2 = some c2)
    (hbit1 : st.dSaved.getLsbD c1.bitIdx = true)
    (hbit2 : st.dSaved.getLsbD c2.bitIdx = true)
    (hf1 : lay.findSlotExact slotOff 8 = some s1)
    (hf2 : lay.findSlotExact (slotOff + 8) 8 = some s2)
    (hrevB : stBase.revOps = st.revOps)
    (hnB : stBase.nextId = st.nextId)
    (hslB : stBase.slots = st.slots)
    (hsets : (do let st1 ← stBase.setLoc (.slot s1) (some (.savedD c1))
                 st1.setLoc (.slot s2) (some (.savedD c2))) = some st')
    (hea : (evalAddrModePure rb addr).1 = (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff)
    (hwb : applyAddrWritebackPure rb (evalAddrModePure rb addr).2 = rbNext)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hrelB : FnStateRel pl lay rb0 stBase env rbNext atomBase)
    (hrev : st'.revOps = delta ++ st.revOps)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  have hvt1 : vt1 = c1.toIdx := SimdCalleeReg.ofVReg?_eq_some hof1
  have hvt2 : vt2 = c2.toIdx := SimdCalleeReg.ofVReg?_eq_some hof2
  have hval1 : (rb.readVReg128 vt1).truncate 64 = c1.read rb0 := by
    rw [hvt1, ← SimdCalleeReg.read_eq_readVReg128]; exact hrel.d_saved c1 hbit1
  have hval2 : (rb.readVReg128 vt2).truncate 64 = c2.read rb0 := by
    rw [hvt2, ← SimdCalleeReg.read_eq_readVReg128]; exact hrel.d_saved c2 hbit2
  obtain ⟨hlt1, hlt2, _, Hole, hfo, hup⟩ := framePrivateOwn_slot_pair_update
    (rb0 := rb0) (env := env) (nextId := stBase.nextId) hvalid hrelB.slots_len hf1 hf2
  have hst'_eq : st' = { stBase with slots := (stBase.slots.set s1 (some (.savedD c1))).set s2 (some (.savedD c2)) } := by
    simp only [bind, Option.bind, FnLiftState.setLoc, hrelB.slots_len,
      decide_eq_true hlt1, ↓reduceIte, List.length_set, decide_eq_true hlt2, Option.some.injEq] at hsets
    exact hsets.symm
  have hd : delta = [] := by
    have hrev' : st'.revOps = st.revOps := by rw [hst'_eq]; exact hrevB
    exact List.append_cancel_right (hrev.symm.trans hrev')
  subst hd
  have hrel' : FnStateRel pl lay rb0 st' env rbNext atomBase := by
    rw [hst'_eq]
    have h1 := fnSetSlot_stateRel (sv := .savedD c1) hrelB (by rw [hrelB.slots_len]; exact hlt1) trivial
    exact fnSetSlot_stateRel (sv := .savedD c2) h1 (by simp [hrelB.slots_len]; exact hlt2) trivial
  have hsp_ok : checkMemSPAligned (.stpSimd .D64 vt1 vt2 addr) rb = true :=
    fnStateRel_checkAddrSPAligned hrel addr
  let ea := (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff
  have hbupd : ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P ⊢
      |==> (ctx ∗ regsOwn rb ∗ ptsToUninit ea 16 ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) := by
    rw [← hnB, ← hslB, hfo]
    have h1 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env stBase.nextId ea 8 ((stBase.slots[s1]?).join)
    have h2 := slotOwn_to_uninit (atomBase := atomBase) pl rb0 env stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join)
    have h12 : (slotOwn pl rb0 env stBase.nextId ea 8 ((stBase.slots[s1]?).join) atomBase ∗
        slotOwn pl rb0 env stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join) atomBase) ⊢
        |==> ptsToUninit ea 16 := by
      refine Entails.trans (sepConj_mono h1 h2) ?_
      refine Entails.trans (bupd_sepConj _ _) (bupd_mono ?_)
      have hadd := ptsToUninit_add (addr := ea) (m := 8) (n := 8) (by decide)
      exact Entails.of_eq hadd.symm
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (slotOwn pl rb0 env stBase.nextId ea 8 ((stBase.slots[s1]?).join) atomBase ∗
         slotOwn pl rb0 env stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join) atomBase ∗ Hole) ∗ P =
      (ctx ∗ regsOwn rb ∗ (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P)) ∗
        (slotOwn pl rb0 env stBase.nextId ea 8 ((stBase.slots[s1]?).join) atomBase ∗
         slotOwn pl rb0 env stBase.nextId (ea + 8#64) 8 ((stBase.slots[s2]?).join) atomBase)
      by sep_perm)) ?_
    refine Entails.trans (sepConj_mono_right _ h12) ?_
    refine Entails.trans (bupd_frame_l _ _) ?_
    exact bupd_mono (Entails.of_eq (by sep_perm))
  refine Reaches.bupd_left hbupd ?_
  have heval : evalMemWrite? (pl.atomAddr atom.id + BitVec.ofNat 64 off) (.stpSimd .D64 vt1 vt2 addr) rb =
      some (ea, leBytes64 (c1.read rb0) ++ leBytes64 (c2.read rb0),
            pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4), rbNext) := by
    dsimp only [evalMemWrite?, encodeSimdSizedPure]
    rw [hea, hwb, hval1, hval2, atomOff_add4]
  have hlen16 : (leBytes64 (c1.read rb0) ++ leBytes64 (c2.read rb0)).length = 16 := by simp
  refine step_fnAtom_str_uninit hctx hatom_align hchk hsp_ok heval hlen16 ?_
  have hsplit := ptsTo_append (addr := ea) (dq := .full)
    (bs1 := leBytes64 (c1.read rb0)) (bs2 := leBytes64 (c2.read rb0)) (by simp)
  rw [length_leBytes64] at hsplit
  have hrepack : ctx ∗ regsOwn rbNext ∗
      ptsTo ea .full (leBytes64 (c1.read rb0) ++ leBytes64 (c2.read rb0)) ∗
      (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) ⊢
      ctx ∗ regsOwn rbNext ∗
      StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
      framePrivateOwn pl lay rb0 env st'.nextId st'.slots atomBase ∗ P := by
    rw [hst'_eq]; dsimp only; rw [← hup (some (.savedD c1)) (some (.savedD c2)), hsplit]
    refine Entails.trans (Entails.of_eq (show
      ctx ∗ regsOwn rbNext ∗
        (ptsTo ea .full (leBytes64 (c1.read rb0)) ∗ ptsTo (ea + 8#64) .full (leBytes64 (c2.read rb0))) ∗
        (StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗ Hole ∗ P) =
      ctx ∗ regsOwn rbNext ∗
        StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        (ptsTo ea .full (leBytes64 (c1.read rb0)) ∗ ptsTo (ea + 8#64) .full (leBytes64 (c2.read rb0)) ∗ Hole) ∗ P
      by sep_perm)) ?_
    refine sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_left _ ?_)))
    exact sepConj_mono (ptsTo_to_slotOwn8 (fun _ h => by cases h) rfl)
      (sepConj_mono_left _ (ptsTo_to_slotOwn8 (fun _ h => by cases h) rfl))
  exact Reaches.conseq hrepack (fun _ => Entails.rfl) (hcont env P rbNext hrel' hwp)

/-- Dispatch wrapper for `.ldrSimd` (handles private-slot `.D64` `d8`–`d15` restores before general SIMD). -/
theorem liftFnInst_ldrSimd_private_or_gen {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldrSimd sz vt addr, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .ldrSimd sz vt addr, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post)
    (hgen : liftFnLdrSimdGen lay st sz vt addr = some st' →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | B8 | H16 | S32 | Q128 => exact hgen hlift
  | D64 =>
    cases addr with
    | Offset rn imm | UnscaledOffset rn imm =>
      dsimp only at hlift
      cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
      | none => rw [hres] at hlift; exact hgen hlift
      | some slotId =>
        simp only [hres] at hlift
        cases hr : readPrivateSlot64 st slotId with
        | none => simp [hr] at hlift
        | some sv =>
          cases sv with
          | savedD c =>
            simp only [hr] at hlift
            by_cases hvt : (vt == c.toIdx) = true
            · simp only [hvt, ↓reduceIte, Option.some.injEq] at hlift
              obtain ⟨hsl, _⟩ := readPrivateSlot64_spec hr
              obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
              exact liftFnInst_private_ldrSimdD_sound hvalid hctx hatom_align hchk
                (beq_iff_eq.mp hvt) hfind hsl (by simpa [evalAddrModePure] using hea_eq) rfl
                rfl rfl rfl hlift.symm hrel hrel hrev hwp hcont
            · simp only [Bool.eq_false_iff.mpr hvt, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
          | _ => simp [hr] at hlift
    | PostIndex rn imm =>
      cases rn with
      | gpr _ | xzr => exact hgen hlift
      | sp =>
        dsimp only at hlift
        cases hres : resolveDirectPrivateSlot lay .sp st 0#64 8 with
        | none => simp [hres] at hlift
        | some slotId =>
          simp only [hres, bind, Option.bind] at hlift
          cases hr : readPrivateSlot64 st slotId with
          | none => simp [hr] at hlift
          | some sv =>
            cases sv with
            | savedD c =>
              simp only [hr] at hlift
              by_cases hvt : (vt != c.toIdx) = true
              · simp [hvt] at hlift
              · simp only [Bool.eq_false_iff.mpr hvt, Bool.false_eq_true, ↓reduceIte] at hlift
                have hvt_eq : vt = c.toIdx := by
                  have hf : (vt != c.toIdx) = false := Bool.eq_false_iff.mpr hvt
                  simpa [bne_eq_false_iff_eq] using hf
                let newOff : Int := st.spOff + imm.toInt
                by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
                    decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
                · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hlift
                  simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
                  obtain ⟨hsl, _⟩ := readPrivateSlot64_spec hr
                  obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
                  have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
                    dsimp only [newOff]
                    rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
                  have hrelB := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
                  exact liftFnInst_private_ldrSimdD_sound (stBase := { st with spOff := newOff })
                    hvalid hctx hatom_align hchk
                    hvt_eq hfind hsl (by simpa [evalAddrModePure, BitVec.add_zero] using hea_eq)
                    (by simp [evalAddrModePure, applyAddrWritebackPure, MachineRegs.readReg64])
                    rfl rfl rfl (by rw [← hlift]; rfl) hrel hrelB hrev hwp hcont
                · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift; cases hlift
            | _ => simp [hr] at hlift
    | _ => exact hgen hlift

/-- Dispatch wrapper for `.strSimd` (handles private-slot `.D64` `d8`–`d15` saves before general SIMD). -/
theorem liftFnInst_strSimd_private_or_gen {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .strSimd sz vt addr, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .strSimd sz vt addr, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post)
    (hgen : liftFnStrSimdGen lay st sz vt addr = some st' →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | B8 | H16 | S32 | Q128 => exact hgen hlift
  | D64 =>
    cases addr with
    | Offset rn imm | UnscaledOffset rn imm =>
      dsimp only at hlift
      cases hres : resolveDirectPrivateSlot lay rn st imm 8 with
      | none => rw [hres] at hlift; exact hgen hlift
      | some slotId =>
        simp only [hres] at hlift
        cases hof : SimdCalleeReg.ofVReg? vt with
        | none => simp [hof] at hlift
        | some c =>
          simp only [hof] at hlift
          by_cases hbit : st.dSaved.getLsbD c.bitIdx = true
          · simp only [hbit, ↓reduceIte] at hlift
            obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel hres
            exact liftFnInst_private_strSimdD_sound hvalid hctx hatom_align hchk
              hof hbit hfind rfl rfl rfl hlift (by simpa [evalAddrModePure] using hea_eq) rfl
              hrel hrel hrev hwp hcont
          · simp only [Bool.eq_false_iff.mpr hbit, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | PreIndex rn imm =>
      cases rn with
      | gpr _ | xzr => exact hgen hlift
      | sp =>
        dsimp only at hlift
        let newOff : Int := st.spOff + imm.toInt
        by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
            decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
        · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
          simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
          let st0 : FnLiftState := { st with spOff := newOff }
          cases hres : resolveDirectPrivateSlot lay .sp st0 0#64 8 with
          | none => simp [st0, newOff, hres] at hlift
          | some slotId =>
            simp only [st0, newOff, hres, bind, Option.bind] at hlift
            cases hof : SimdCalleeReg.ofVReg? vt with
            | none => simp [hof] at hlift
            | some c =>
              simp only [hof] at hlift
              by_cases hbit : st.dSaved.getLsbD c.bitIdx = true
              · simp only [hbit, ↓reduceIte] at hlift
                have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
                  dsimp only [newOff]
                  rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
                have hrel0 := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
                obtain ⟨slotOff, hfind, hea_eq⟩ := resolveDirectPrivateSlot_spec hrel0 hres
                have hea : (evalAddrModePure rb (.PreIndex .sp imm)).1 =
                    (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
                  simpa [evalAddrModePure, MachineRegs.readReg64, MachineRegs.writeReg64, BitVec.add_zero] using hea_eq
                exact liftFnInst_private_strSimdD_sound (stBase := st0) hvalid hctx hatom_align hchk
                  hof hbit hfind rfl rfl rfl hlift hea
                  (by simp [evalAddrModePure, applyAddrWritebackPure, MachineRegs.readReg64])
                  hrel hrel0 hrev hwp hcont
              · simp only [Bool.eq_false_iff.mpr hbit, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
        · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift; cases hlift
    | _ => exact hgen hlift

/-- Dispatch wrapper for `.ldpSimd` (handles private-slot `.D64` `d8`–`d15` pair restores before general SIMD). -/
theorem liftFnInst_ldpSimd_private_or_gen {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .ldpSimd sz vt1 vt2 addr, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .ldpSimd sz vt1 vt2 addr, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post)
    (hgen : liftFnLdpSimdGen lay st sz vt1 vt2 addr = some st' →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | B8 | H16 | S32 | Q128 => exact hgen hlift
  | D64 =>
    cases addr with
    | Offset rn imm =>
      dsimp only at hlift
      by_cases heq : (vt1 == vt2) = true
      · simp [heq] at hlift
      · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
        cases hpair : resolveDirectPrivateSlotPair lay rn st imm with
        | none => rw [hpair] at hlift; exact hgen hlift
        | some sp =>
          rcases sp with ⟨s1, s2⟩; simp only [hpair] at hlift
          cases hr1 : readPrivateSlot64 st s1 with
          | none => simp [hr1] at hlift
          | some sv1 =>
            cases sv1 with
            | savedD c1 =>
              cases hr2 : readPrivateSlot64 st s2 with
              | none => simp [hr1, hr2] at hlift
              | some sv2 =>
                cases sv2 with
                | savedD c2 =>
                  simp only [hr1, hr2] at hlift
                  by_cases hvt : (vt1 == c1.toIdx && vt2 == c2.toIdx) = true
                  · simp only [hvt, ↓reduceIte, Option.some.injEq] at hlift
                    simp only [Bool.and_eq_true, beq_iff_eq] at hvt
                    obtain ⟨hsl1, _⟩ := readPrivateSlot64_spec hr1
                    obtain ⟨hsl2, _⟩ := readPrivateSlot64_spec hr2
                    obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel hpair
                    exact liftFnInst_private_ldpSimdD_sound hvalid hctx hatom_align hchk
                      hvt.1 hvt.2 hf1 hf2 hsl1 hsl2 (by simpa [evalAddrModePure] using hea_eq) rfl
                      rfl rfl rfl hlift.symm hrel hrel hrev hwp hcont
                  · simp only [Bool.eq_false_iff.mpr hvt, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
                | _ => simp [hr1, hr2] at hlift
            | _ => simp [hr1] at hlift
    | PostIndex rn imm =>
      cases rn with
      | gpr _ | xzr => exact hgen hlift
      | sp =>
        dsimp only at hlift
        by_cases heq : (vt1 == vt2) = true
        · simp [heq] at hlift
        · simp only [Bool.eq_false_iff.mpr heq, Bool.false_eq_true, ↓reduceIte] at hlift
          cases hpair : resolveDirectPrivateSlotPair lay .sp st 0#64 with
          | none => simp [hpair] at hlift
          | some sp =>
            rcases sp with ⟨s1, s2⟩; simp only [hpair, bind, Option.bind] at hlift
            cases hr1 : readPrivateSlot64 st s1 with
            | none => simp [hr1] at hlift
            | some sv1 =>
              cases sv1 with
              | savedD c1 =>
                cases hr2 : readPrivateSlot64 st s2 with
                | none => simp [hr1, hr2] at hlift
                | some sv2 =>
                  cases sv2 with
                  | savedD c2 =>
                    simp only [hr1, hr2] at hlift
                    by_cases hvt : (vt1 == c1.toIdx && vt2 == c2.toIdx) = true
                    · simp only [hvt, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
                      simp only [Bool.and_eq_true, beq_iff_eq] at hvt
                      let newOff : Int := st.spOff + imm.toInt
                      by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
                          decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
                      · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hlift
                        simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
                        obtain ⟨hsl1, _⟩ := readPrivateSlot64_spec hr1
                        obtain ⟨hsl2, _⟩ := readPrivateSlot64_spec hr2
                        obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel hpair
                        have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
                          dsimp only [newOff]
                          rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
                        have hrelB := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
                        exact liftFnInst_private_ldpSimdD_sound (stBase := { st with spOff := newOff })
                          hvalid hctx hatom_align hchk
                          hvt.1 hvt.2 hf1 hf2 hsl1 hsl2 (by simpa [evalAddrModePure, BitVec.add_zero] using hea_eq)
                          (by simp [evalAddrModePure, applyAddrWritebackPure, MachineRegs.readReg64])
                          rfl rfl rfl (by rw [← hlift]; rfl) hrel hrelB hrev hwp hcont
                      · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift; cases hlift
                    · simp only [Bool.eq_false_iff.mpr hvt, Bool.not_false, ↓reduceIte] at hlift; cases hlift
                  | _ => simp [hr1, hr2] at hlift
              | _ => simp [hr1] at hlift
    | _ => exact hgen hlift

/-- Dispatch wrapper for `.stpSimd` (handles private-slot `.D64` `d8`–`d15` pair saves before general SIMD). -/
theorem liftFnInst_stpSimd_private_or_gen {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx] {atom : CodeAtom}
    {lay : FrameLayout} {callees : CalleeEnv} {rb0 : MachineRegs} {atomBase : BitVec 64}
    {off : Nat} {sz : SimdMemSize} {vt1 vt2 : VReg} {addr : AddrMode}
    {st st' : FnLiftState} {delta opsTail : List Op} {env : List Val} {rb : MachineRegs}
    {P : SepProp} {post : BitVec 64 → SepProp} {k : List Val → SepProp → Prop}
    (hvalid : lay.checkValid = true)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hatom_align : Nat.max atom.align 4 % 4 = 0)
    (hchk : checkFnMachInst atom off { inst := .stpSimd sz vt1 vt2 addr, reloc := .none } = true)
    (hlift : liftFnInst lay st { inst := .stpSimd sz vt1 vt2 addr, reloc := .none } = some st')
    (hrev : st'.revOps = delta ++ st.revOps)
    (hrel : FnStateRel pl lay rb0 st env rb atomBase)
    (hwp : wpOps callees (allocaBaseOf lay rb0.sp) (delta.reverse ++ opsTail) env P k)
    (hcont : ∀ env' P' rb', FnStateRel pl lay rb0 st' env' rb' atomBase →
      wpOps callees (allocaBaseOf lay rb0.sp) opsTail env' P' k →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 (off + 4))
        (ctx ∗ regsOwn rb' ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env' st'.nextId st'.slots atomBase ∗ P') post)
    (hgen : liftFnStpSimdGen lay st sz vt1 vt2 addr = some st' →
      Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
          framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.maxCalleeStack ∗
        framePrivateOwn pl lay rb0 env st.nextId st.slots atomBase ∗ P) post := by
  unfold liftFnInst at hlift; dsimp only at hlift
  cases sz with
  | B8 | H16 | S32 | Q128 => exact hgen hlift
  | D64 =>
    cases addr with
    | Offset rn imm =>
      dsimp only at hlift
      cases hpair : resolveDirectPrivateSlotPair lay rn st imm with
      | none => rw [hpair] at hlift; exact hgen hlift
      | some sp =>
        rcases sp with ⟨s1, s2⟩; simp only [hpair] at hlift
        cases hof1 : SimdCalleeReg.ofVReg? vt1 with
        | none => simp [hof1] at hlift
        | some c1 =>
          cases hof2 : SimdCalleeReg.ofVReg? vt2 with
          | none => simp [hof1, hof2] at hlift
          | some c2 =>
            simp only [hof1, hof2] at hlift
            by_cases hbits : (st.dSaved.getLsbD c1.bitIdx && st.dSaved.getLsbD c2.bitIdx) = true
            · simp only [hbits, ↓reduceIte] at hlift
              simp only [Bool.and_eq_true] at hbits
              obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel hpair
              exact liftFnInst_private_stpSimdD_sound hvalid hctx hatom_align hchk
                hof1 hof2 hbits.1 hbits.2 hf1 hf2 rfl rfl rfl hlift
                (by simpa [evalAddrModePure] using hea_eq) rfl hrel hrel hrev hwp hcont
            · simp only [Bool.eq_false_iff.mpr hbits, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
    | PreIndex rn imm =>
      cases rn with
      | gpr _ | xzr => exact hgen hlift
      | sp =>
        dsimp only at hlift
        let newOff : Int := st.spOff + imm.toInt
        by_cases hcond : (decide (-(Int.ofNat lay.frameSize) ≤ newOff) &&
            decide (newOff ≤ 0) && (newOff % 16 == 0)) = true
        · simp only [newOff, hcond, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
          simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcond
          let st0 : FnLiftState := { st with spOff := newOff }
          cases hpair : resolveDirectPrivateSlotPair lay .sp st0 0#64 with
          | none => simp [st0, newOff, hpair] at hlift
          | some sp =>
            rcases sp with ⟨s1, s2⟩; simp only [st0, newOff, hpair, bind, Option.bind] at hlift
            cases hof1 : SimdCalleeReg.ofVReg? vt1 with
            | none => simp [hof1] at hlift
            | some c1 =>
              cases hof2 : SimdCalleeReg.ofVReg? vt2 with
              | none => simp [hof1, hof2] at hlift
              | some c2 =>
                simp only [hof1, hof2] at hlift
                by_cases hbits : (st.dSaved.getLsbD c1.bitIdx && st.dSaved.getLsbD c2.bitIdx) = true
                · simp only [hbits, ↓reduceIte] at hlift
                  simp only [Bool.and_eq_true] at hbits
                  have hsp_new : rb.sp + imm = rb0.sp + BitVec.ofInt 64 newOff := by
                    dsimp only [newOff]
                    rw [hrel.sp_eq, BitVec.add_assoc, BitVec.ofInt_add, BitVec.ofInt_toInt]
                  have hrel0 := fnStateRel_setSpOff hrel hsp_new hcond.1 hcond.2
                  obtain ⟨slotOff, hf1, hf2, hea_eq⟩ := resolveDirectPrivateSlotPair_spec hrel0 hpair
                  have hea : (evalAddrModePure rb (.PreIndex .sp imm)).1 =
                      (rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff := by
                    simpa [evalAddrModePure, MachineRegs.readReg64, MachineRegs.writeReg64, BitVec.add_zero] using hea_eq
                  exact liftFnInst_private_stpSimdD_sound (stBase := st0) hvalid hctx hatom_align hchk
                    hof1 hof2 hbits.1 hbits.2 hf1 hf2 rfl rfl rfl hlift hea
                    (by simp [evalAddrModePure, applyAddrWritebackPure, MachineRegs.readReg64])
                    hrel hrel0 hrev hwp hcont
                · simp only [Bool.eq_false_iff.mpr hbits, Bool.false_eq_true, ↓reduceIte] at hlift; cases hlift
        · simp only [newOff, Bool.eq_false_iff.mpr hcond, Bool.not_false, ↓reduceIte] at hlift; cases hlift
    | _ => exact hgen hlift

end VDec.Lift
