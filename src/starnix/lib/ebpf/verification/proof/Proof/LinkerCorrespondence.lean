-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Lean
import Proof.ApiConverterLinkerExec
import Proof.DecodeAndPrescan
import Proof.StateInvariant
import Std.Tactic.BVDecide

set_option linter.unusedTactic false

/-!
# Bytecode Linking Correspondence Proofs (`proof/Proof/LinkerCorrespondence.lean`)

Proves `link_instructions_matches_prog`, establishing that `ebpf_core::program::link_instructions`
produces bytecode decoding to an equal-length `Spec.Program` satisfying `LinkedCodeMatchesProg`
(map descriptor & map-value `lddw` rewrites and struct-field offset/width rewrites while
preserving all other instructions).
-/

namespace StarnixEbpf.LinkerCorrespondence

open Aeneas Aeneas.Std Result
open StarnixEbpf.Assumptions
open StarnixEbpf.Spec
open StarnixEbpf.LoopLemmas
open StarnixEbpf.Proof

private theorem u8_eq_iff_bv (a b : U8) : a = b ↔ a.bv = b.bv := by
  constructor
  · intro h; rw [h]
  · intro h; cases a; cases b; simp_all

@[simp] private theorem u64_mk_bv (v : BitVec 64) : U64.bv ⟨v⟩ = v := rfl
@[simp] private theorem u64_and_bv (a b : U64) : U64.bv (a &&& b) = a.bv &&& b.bv := rfl
@[simp] private theorem u64_or_bv (a b : U64) : U64.bv (a ||| b) = a.bv ||| b.bv := rfl

private theorem do_bind_ok {α β : Type} (x : α) (f : α → Result β) :
    @Bind.bind Result (@Monad.toBind Result instMonadResult) α β (Result.ok x) f = f x :=
  Aeneas.Std.bind_ok x f

private theorem u64_shl_i32_ok (x : U64) (s : I32)
    (hge : s.val ≥ 0) (hlt : s.toNat < 64) :
    (x <<< s : Result U64) = .ok ⟨x.bv <<< s.toNat⟩ := by
  change UScalar.shiftLeft_IScalar x s = _
  simp only [UScalar.shiftLeft_IScalar, hge, ↓reduceIte, UScalar.shiftLeft,
    UScalarTy.numBits, hlt]
  rfl

private theorem u64_shr_i32_ok (x : U64) (s : I32)
    (hge : s.val ≥ 0) (hlt : s.toNat < 64) :
    (x >>> s : Result U64) = .ok ⟨x.bv >>> s.toNat⟩ := by
  change UScalar.shiftRight_IScalar x s = _
  simp only [UScalar.shiftRight_IScalar, hge, ↓reduceIte, UScalar.shiftRight,
    UScalarTy.numBits, hlt]
  rfl

private theorem usize_lt_iff_val (a b : Usize) : (a < b) ↔ a.val < b.val := by
  simp [UScalar.lt_equiv]

private theorem usize_add_one_ok_val {a b : Usize} (h : (a + 1#usize : Result Usize) = .ok b) :
    b.val = a.val + 1 := by
  have h1 : (1#usize).val = 1 := by
    cases System.Platform.numBits_eq <;> simp_all [UScalar.val]
  have heq := UScalar.add_equiv a 1#usize
  rw [h] at heq
  exact heq.2.1.trans (by omega)

-- ============================================================================
-- 5b. Strengthened Linker Theorem: `link_instructions_matches_prog`
-- ============================================================================

theorem link_instructions_loop0_eq
    (v code code' : alloc.vec.Vec ebpf_core.api.EbpfInstruction) (idx : Usize)
    (hinit_eq : code.val = v.val.take idx.val)
    (hinit_le : idx.val ≤ v.val.length)
    (h : ebpf_core.program.link_instructions_loop0 v code idx = .ok code') :
    code'.val = v.val := by
  unfold ebpf_core.program.link_instructions_loop0 at h
  refine loop_ok_induct
    (fun (c, i) => ebpf_core.program.link_instructions_loop0.body v c i)
    (fun (c, i) => c.val = v.val.take i.val ∧ i.val ≤ v.val.length)
    (fun c => c.val = v.val)
    ?_ (code, idx) code' ⟨hinit_eq, hinit_le⟩ h
  rintro ⟨c, i⟩ ⟨heq, hle⟩
  unfold ebpf_core.program.link_instructions_loop0.body
  try dsimp (config := { zetaHave := true }) only at heq hle ⊢
  constructor
  · rintro ⟨c', i'⟩ hbody
    try dsimp (config := { zetaHave := true }) only at hbody
    split at hbody
    · rename_i hlt
      rw [usize_lt_iff_val] at hlt
      have hvlen : v.len.val = v.val.length := rfl
      rw [hvlen] at hlt
      rcases bind_eq_ok hbody with ⟨ei, hei, hbody⟩
      rcases bind_eq_ok hbody with ⟨c1, hpush, hbody⟩
      rcases bind_eq_ok hbody with ⟨i1, hadd, hok⟩
      cases ok_inj hok
      have ha := usize_add_one_ok_val hadd
      obtain ⟨hlt_v, hei_get⟩ := vec_index_usize_ok hei
      have hei_eq : ei = v.val[i.val]'hlt_v := Option.some.inj (hei_get ▸ List.getElem?_eq_getElem hlt_v)
      have hc1_eq : c'.val = c.val ++ [ei] := by
        unfold alloc.vec.Vec.push at hpush
        dsimp only at hpush
        split at hpush
        · have hv : c' = alloc.vec.Vec.from (c.val.concat ei) _ := (ok_inj hpush).symm
          subst hv
          simp [alloc.vec.Vec.from, alloc.vec.Vec.val, List.concat_eq_append]
        · simp at hpush
      dsimp only
      refine ⟨?_, by omega⟩
      rw [hc1_eq, heq, hei_eq, ha, List.take_succ_eq_append_getElem hlt]
    · simp at hbody
  · intro c' hbody
    try dsimp (config := { zetaHave := true }) only at hbody
    split at hbody
    · rcases bind_eq_ok hbody with ⟨_, _, hbody⟩
      rcases bind_eq_ok hbody with ⟨_, _, hbody⟩
      rcases bind_eq_ok hbody with ⟨_, _, hok⟩
      simp at hok
    · rename_i hnlt
      rw [usize_lt_iff_val] at hnlt
      have hvlen : v.len.val = v.val.length := rfl
      rw [hvlen] at hnlt
      cases ok_inj hbody
      have hi_eq : i.val = v.val.length := by omega
      rw [heq, hi_eq, List.take_length]

private theorem decodeVerifiedCodeList_set_single :
    ∀ (raws : List ebpf_core.api.EbpfInstruction) (insns : List Insn)
      (pc : Nat) (raw' : ebpf_core.api.EbpfInstruction) (insn' : Insn),
      decodeVerifiedCodeList raws = some insns →
      (hlt : pc < raws.length) →
      ((raws[pc]'hlt).bv.setWidth 8 == 0x18#8) = false →
      insns[pc]? ≠ some .lddwCont →
      (raw'.bv.setWidth 8 == 0x18#8) = false →
      decodeSingleInsn raw' = some insn' →
      decodeVerifiedCodeList (raws.set pc raw') = some (insns.set pc insn')
  | [], _, pc, _, _, _, hlt, _, _, _, _ => by simp at hlt
  | r1 :: rest, insns, pc, raw', insn', hdec, hlt, hnot18_old, hnot_cont, hnot18_new, hdec_new => by
      unfold decodeVerifiedCodeList at hdec
      dsimp only at hdec
      by_cases h18 : (r1.bv.setWidth 8 == 0x18#8) = true
      · simp only [h18, ↓reduceIte] at hdec
        cases rest with
        | nil => simp at hdec
        | cons r2 tail =>
          dsimp only at hdec
          by_cases hcz : (r2.bv.setWidth 32 != 0#32) = true
          · simp [hcz] at hdec
          · simp only [hcz, Bool.false_eq_true, ↓reduceIte] at hdec
            split at hdec
            · rename_i h_ins decodedTail h_hd h_tl
              cases Option.some.inj hdec
              cases pc with
              | zero =>
                simp only [List.getElem_cons_zero] at hnot18_old
                rw [h18] at hnot18_old; cases hnot18_old
              | succ pc1 =>
                cases pc1 with
                | zero =>
                  exact absurd rfl hnot_cont
                | succ pc2 =>
                  have hlt2 : pc2 < tail.length := by simp at hlt; omega
                  have ih := decodeVerifiedCodeList_set_single tail decodedTail pc2 raw' insn'
                    h_tl hlt2 (by simpa using hnot18_old) (by simpa using hnot_cont)
                    hnot18_new hdec_new
                  simp only [List.set_cons_succ]
                  unfold decodeVerifiedCodeList
                  dsimp only
                  simp only [h18, ↓reduceIte, hcz, Bool.false_eq_true, h_hd, ih]
            · simp at hdec
      · have h18f : (r1.bv.setWidth 8 == 0x18#8) = false := Bool.eq_false_iff.mpr h18
        simp only [h18f, Bool.false_eq_true, ↓reduceIte] at hdec
        cases hs : decodeSingleInsn r1 <;> rw [hs] at hdec
        · simp at hdec
        · cases htl : decodeVerifiedCodeList rest <;> rw [htl] at hdec
          · simp at hdec
          · rename_i h_ins decodedTail
            cases Option.some.inj hdec
            cases pc with
            | zero =>
              simp only [List.set_cons_zero]
              unfold decodeVerifiedCodeList
              dsimp only
              simp only [hnot18_new, Bool.false_eq_true, ↓reduceIte, hdec_new, htl]
            | succ pc1 =>
              have hlt1 : pc1 < rest.length := by simp at hlt; omega
              have ih := decodeVerifiedCodeList_set_single rest decodedTail pc1 raw' insn'
                htl hlt1 (by simpa using hnot18_old) (by simpa using hnot_cont)
                hnot18_new hdec_new
              simp only [List.set_cons_succ]
              unfold decodeVerifiedCodeList
              dsimp only
              simp only [h18f, Bool.false_eq_true, ↓reduceIte, hs, ih]

private theorem decodeVerifiedCodeList_set_lddw_pair :
    ∀ (raws : List ebpf_core.api.EbpfInstruction) (insns : List Insn)
      (pc : Nat) (r1' r2' : ebpf_core.api.EbpfInstruction) (insn' : Insn),
      decodeVerifiedCodeList raws = some insns →
      (hlt1 : pc < raws.length) →
      (hlt2 : pc + 1 < raws.length) →
      ((raws[pc]'hlt1).bv.setWidth 8 == 0x18#8) = true →
      insns[pc]? ≠ some .lddwCont →
      (r1'.bv.setWidth 8 == 0x18#8) = true →
      (r2'.bv.setWidth 32 != 0#32) = false →
      ((r1'.bv >>> 12) &&& 0xF#64).toNat = 0 →
      insn' = .lddwImm (((r1'.bv >>> 8) &&& 0xF#64).toNat)
        (((r1'.bv >>> 32).setWidth 32).zeroExtend 64 |||
          (((r2'.bv >>> 32).setWidth 32).zeroExtend 64 <<< 32)) →
      decodeVerifiedCodeList ((raws.set pc r1').set (pc + 1) r2') =
        some (insns.set pc insn')
  | [], _, pc, _, _, _, _, hlt1, _, _, _, _, _, _, _ => by simp at hlt1
  | r1 :: rest, insns, pc, r1', r2', insn', hdec, hlt1, hlt2, h18_old, hnot_cont,
      h18_new, hcz_new, hsrc0, hinsn' => by
      unfold decodeVerifiedCodeList at hdec
      dsimp only at hdec
      by_cases h18 : (r1.bv.setWidth 8 == 0x18#8) = true
      · simp only [h18, ↓reduceIte] at hdec
        cases rest with
        | nil => simp at hdec
        | cons r2 tail =>
          dsimp only at hdec
          by_cases hcz : (r2.bv.setWidth 32 != 0#32) = true
          · simp [hcz] at hdec
          · simp only [hcz, Bool.false_eq_true, ↓reduceIte] at hdec
            split at hdec
            · rename_i h_ins decodedTail h_hd h_tl
              cases Option.some.inj hdec
              cases pc with
              | zero =>
                simp only [List.set_cons_zero, Nat.zero_add, List.set_cons_succ]
                unfold decodeVerifiedCodeList
                dsimp only
                simp only [h18_new, ↓reduceIte, hcz_new, Bool.false_eq_true, hsrc0,
                  beq_self_eq_true, h_tl, hinsn']
              | succ pc1 =>
                cases pc1 with
                | zero =>
                  exact absurd rfl hnot_cont
                | succ pc2 =>
                  have hlt1' : pc2 < tail.length := by simp at hlt1; omega
                  have hlt2' : pc2 + 1 < tail.length := by simp at hlt2; omega
                  have ih := decodeVerifiedCodeList_set_lddw_pair tail decodedTail pc2
                    r1' r2' insn' h_tl hlt1' hlt2' (by simpa using h18_old)
                    (by simpa using hnot_cont) h18_new hcz_new hsrc0 hinsn'
                  simp only [List.set_cons_succ, Nat.succ_add]
                  unfold decodeVerifiedCodeList
                  dsimp only
                  simp only [h18, ↓reduceIte, hcz, Bool.false_eq_true, h_hd, ih]
            · simp at hdec
      · have h18f : (r1.bv.setWidth 8 == 0x18#8) = false := Bool.eq_false_iff.mpr h18
        simp only [h18f, Bool.false_eq_true, ↓reduceIte] at hdec
        cases hs : decodeSingleInsn r1 <;> rw [hs] at hdec
        · simp at hdec
        · cases htl : decodeVerifiedCodeList rest <;> rw [htl] at hdec
          · simp at hdec
          · rename_i h_ins decodedTail
            cases Option.some.inj hdec
            cases pc with
            | zero =>
              simp only [List.getElem_cons_zero] at h18_old
              exact absurd h18_old h18
            | succ pc1 =>
              have hlt1' : pc1 < rest.length := by simp at hlt1; omega
              have hlt2' : pc1 + 1 < rest.length := by simp at hlt2; omega
              have ih := decodeVerifiedCodeList_set_lddw_pair rest decodedTail pc1
                r1' r2' insn' htl hlt1' hlt2' (by simpa using h18_old)
                (by simpa using hnot_cont) h18_new hcz_new hsrc0 hinsn'
              simp only [List.set_cons_succ, Nat.succ_add]
              unfold decodeVerifiedCodeList
              dsimp only
              simp only [h18f, Bool.false_eq_true, ↓reduceIte, hs, ih]

private theorem ite_eq_some_elim {c : Prop} [Decidable c] {α : Type} {a b : Option α} {x : α}
    (h : (if c then a else b) = some x) : (c ∧ a = some x) ∨ b = some x := by
  by_cases hc : c <;> simp_all

private theorem opt_map_eq_some_elim {α β : Type} {f : α → β} {o : Option α} {y : β}
    (h : o.map f = some y) : ∃ x, y = f x := by
  cases o with
  | none => cases h
  | some x => exact ⟨x, (Option.some.inj h).symm⟩

private def DecodeSingleProps (op : BitVec 8) (insn : Insn) : Prop :=
  insn ≠ .lddwCont ∧
  (∀ d idx, insn ≠ .lddwMap d idx) ∧
  (∀ d idx off, insn ≠ .lddwMapValue d idx off) ∧
  (∀ w d b o, insn = .load w d b o → op = 0x61#8 ∨ op = 0x69#8 ∨ op = 0x71#8 ∨ op = 0x79#8) ∧
  (∀ d b o, insn = .load .u32 d b o → op = 0x61#8) ∧
  (∀ d b o, insn = .load .u64 d b o → op = 0x79#8) ∧
  (∀ w b o s, insn = .store w b o s →
    op = 0x62#8 ∨ op = 0x6a#8 ∨ op = 0x72#8 ∨ op = 0x7a#8 ∨
    op = 0x63#8 ∨ op = 0x6b#8 ∨ op = 0x73#8 ∨ op = 0x7b#8)

private theorem decodeSingleInsn_props_other (op : BitVec 8) (insn : Insn)
    (h1 : insn ≠ .lddwCont) (h2 : ∀ d i, insn ≠ .lddwMap d i)
    (h3 : ∀ d i o, insn ≠ .lddwMapValue d i o)
    (h4 : ∀ w d b o, insn ≠ .load w d b o) (h5 : ∀ w b o s, insn ≠ .store w b o s) :
    DecodeSingleProps op insn :=
  ⟨h1, h2, h3, fun w d b o hc => absurd hc (h4 w d b o),
   fun d b o hc => absurd hc (h4 .u32 d b o), fun d b o hc => absurd hc (h4 .u64 d b o),
   fun w b o s hc => absurd hc (h5 w b o s)⟩

private theorem decodeSingleInsn_props_step {P : Prop} {c : Prop} [Decidable c]
    {a b : Option Insn} {insn : Insn}
    (ha : c → a = some insn → P)
    (hb : b = some insn → P) :
    (if c then a else b) = some insn → P := fun h =>
  (ite_eq_some_elim h).elim (fun ⟨hc, h1⟩ => ha hc h1) hb

private theorem decodeSingleInsn_props (raw : ebpf_core.api.EbpfInstruction) (insn : Insn)
    (h : decodeSingleInsn raw = some insn) : DecodeSingleProps (raw.bv.setWidth 8) insn := by
  unfold decodeSingleInsn at h
  dsimp only at h
  revert h
  repeat (
    refine decodeSingleInsn_props_step ?_ ?_
    on_goal 1 =>
      intro hc h
      first
      | (have h_eq := Option.some.inj h; clear h; subst h_eq;
         first
         | (apply decodeSingleInsn_props_other <;> simp; done)
         | (simp only [beq_iff_eq] at hc; unfold DecodeSingleProps; simp [hc]))
      | (rcases ite_eq_some_elim h with ⟨_, h⟩ | h <;>
          first
          | (cases h; done)
          | (have h_eq := Option.some.inj h; clear h; subst h_eq;
             apply decodeSingleInsn_props_other <;> simp))
      | (rcases opt_map_eq_some_elim h with ⟨_, h_eq⟩; clear h; subst h_eq;
         apply decodeSingleInsn_props_other <;> simp))
  intro h; cases h

private theorem decodeSingleInsn_not_lddwCont (raw : ebpf_core.api.EbpfInstruction) :
    decodeSingleInsn raw ≠ some .lddwCont := fun h =>
  (decodeSingleInsn_props raw .lddwCont h).1 rfl

private theorem decodeVerifiedCodeList_head_ne_lddwCont :
    ∀ (rs : List ebpf_core.api.EbpfInstruction) (is : List Insn),
      decodeVerifiedCodeList rs = some is → 0 < rs.length → is[0]? ≠ some .lddwCont
  | [], _, _, hlen => by simp at hlen
  | a :: b, is, hd, _ => by
      unfold decodeVerifiedCodeList at hd
      dsimp only at hd
      split at hd
      · cases b with
        | nil => simp at hd
        | cons c d =>
          dsimp only at hd
          split at hd
          · simp at hd
          · split at hd
            · rename_i h_ins _ h_hd _
              cases Option.some.inj hd
              intro heq
              simp only [List.getElem?_cons_zero] at heq
              cases Option.some.inj heq
              split_ifs at h_hd <;> cases h_hd
            · simp at hd
      · cases hs : decodeSingleInsn a <;> rw [hs] at hd
        · simp at hd
        · cases htl : decodeVerifiedCodeList b <;> rw [htl] at hd
          · simp at hd
          · cases Option.some.inj hd
            intro hc
            simp only [List.getElem?_cons_zero] at hc
            rw [hc] at hs
            exact decodeSingleInsn_not_lddwCont a hs

private theorem decodeVerifiedCodeList_at_noncont :
    ∀ (raws : List ebpf_core.api.EbpfInstruction) (insns : List Insn) (pc : Nat),
      decodeVerifiedCodeList raws = some insns →
      (hlt : pc < raws.length) →
      insns[pc]? ≠ some .lddwCont →
      (((raws[pc]'hlt).bv.setWidth 8 == 0x18#8) = false ∧
       decodeSingleInsn (raws[pc]'hlt) = insns[pc]? ∧
       (pc + 1 < raws.length → insns[pc + 1]? ≠ some .lddwCont)) ∨
      (((raws[pc]'hlt).bv.setWidth 8 == 0x18#8) = true ∧
       ∃ hlt2 : pc + 1 < raws.length,
         ((raws[pc + 1]'hlt2).bv.setWidth 32 != 0#32) = false ∧
         insns[pc + 1]? = some .lddwCont ∧
         (pc + 2 < raws.length → insns[pc + 2]? ≠ some .lddwCont) ∧
         let w1 := (raws[pc]'hlt).bv
         let w2 := (raws[pc + 1]'hlt2).bv
         let dst := ((w1 >>> 8) &&& 0xF#64).toNat
         let srcReg := ((w1 >>> 12) &&& 0xF#64).toNat
         let imm32 := (w1 >>> 32).setWidth 32
         let nextImm32 := (w2 >>> 32).setWidth 32
         (srcReg = 0 ∧ insns[pc]? = some (.lddwImm dst
           (imm32.zeroExtend 64 ||| ((nextImm32.zeroExtend 64) <<< 32)))) ∨
         (srcReg = 5 ∧ !imm32.msb = true ∧ insns[pc]? = some (.lddwMap dst imm32.toNat)) ∨
         (srcReg = 6 ∧ !imm32.msb = true ∧ !nextImm32.msb = true ∧
           insns[pc]? = some (.lddwMapValue dst imm32.toNat (nextImm32.zeroExtend 64))))
  | [], _, _, _, hlt, _ => by simp at hlt
  | r1 :: rest, insns, pc, hdec, hlt, hnot_cont => by
      unfold decodeVerifiedCodeList at hdec
      dsimp only at hdec
      by_cases h18 : (r1.bv.setWidth 8 == 0x18#8) = true
      · simp only [h18, ↓reduceIte] at hdec
        cases rest with
        | nil => simp at hdec
        | cons r2 tail =>
          dsimp only at hdec
          by_cases hcz : (r2.bv.setWidth 32 != 0#32) = true
          · simp [hcz] at hdec
          · simp only [hcz, Bool.false_eq_true, ↓reduceIte] at hdec
            split at hdec
            · rename_i h_ins decodedTail h_hd h_tl
              cases Option.some.inj hdec
              cases pc with
              | zero =>
                right
                refine ⟨h18, by simp, Bool.eq_false_iff.mpr hcz, rfl,
                  fun h2 => decodeVerifiedCodeList_head_ne_lddwCont tail decodedTail h_tl (by simp at h2; omega), ?_⟩
                dsimp only [List.getElem_cons_zero, List.getElem_cons_succ, List.getElem?_cons_zero]
                by_cases h0 : (((r1.bv >>> 12) &&& 0xF#64).toNat == 0) = true
                · simp only [h0, ↓reduceIte] at h_hd
                  cases Option.some.inj h_hd
                  exact Or.inl ⟨beq_iff_eq.mp h0, rfl⟩
                · simp only [h0, Bool.false_eq_true, ↓reduceIte] at h_hd
                  by_cases h5 : (((r1.bv >>> 12) &&& 0xF#64).toNat == 5) = true
                  · simp only [h5, ↓reduceIte] at h_hd
                    by_cases h5m : (!((r1.bv >>> 32).setWidth 32).msb) = true
                    · simp only [h5m, ↓reduceIte] at h_hd
                      cases Option.some.inj h_hd
                      exact Or.inr (Or.inl ⟨beq_iff_eq.mp h5, h5m, rfl⟩)
                    · simp only [h5m, Bool.false_eq_true, ↓reduceIte] at h_hd; cases h_hd
                  · simp only [h5, Bool.false_eq_true, ↓reduceIte] at h_hd
                    by_cases h6 : (((r1.bv >>> 12) &&& 0xF#64).toNat == 6) = true
                    · simp only [h6, ↓reduceIte] at h_hd
                      by_cases h6m : (!((r1.bv >>> 32).setWidth 32).msb &&
                          !((r2.bv >>> 32).setWidth 32).msb) = true
                      · simp only [h6m, ↓reduceIte] at h_hd
                        cases Option.some.inj h_hd
                        simp only [Bool.and_eq_true] at h6m
                        exact Or.inr (Or.inr ⟨beq_iff_eq.mp h6, h6m.1, h6m.2, rfl⟩)
                      · simp only [h6m, Bool.false_eq_true, ↓reduceIte] at h_hd; cases h_hd
                    · simp only [h6, Bool.false_eq_true, ↓reduceIte] at h_hd; cases h_hd
              | succ pc1 =>
                cases pc1 with
                | zero => exact absurd rfl hnot_cont
                | succ pc2 =>
                  have hlt2 : pc2 < tail.length := by simp at hlt; omega
                  have hrec := decodeVerifiedCodeList_at_noncont tail decodedTail pc2
                    h_tl hlt2 (by simpa using hnot_cont)
                  rcases hrec with ⟨ha, hb, hc⟩ | ⟨ha, hlt2', hb, hc, hd, he⟩
                  · exact Or.inl ⟨ha, hb, fun h => hc (by simp at h; omega)⟩
                  · exact Or.inr ⟨ha, by simp; omega, hb, hc, fun h => hd (by simp at h; omega), he⟩
            · simp at hdec
      · have h18f : (r1.bv.setWidth 8 == 0x18#8) = false := Bool.eq_false_iff.mpr h18
        simp only [h18f, Bool.false_eq_true, ↓reduceIte] at hdec
        cases hs : decodeSingleInsn r1 <;> rw [hs] at hdec
        · simp at hdec
        · cases htl : decodeVerifiedCodeList rest <;> rw [htl] at hdec
          · simp at hdec
          · rename_i h_ins decodedTail
            cases Option.some.inj hdec
            cases pc with
            | zero =>
              left
              refine ⟨h18f, by simpa using hs,
                fun h1 => decodeVerifiedCodeList_head_ne_lddwCont rest decodedTail htl (by simp at h1; omega)⟩
            | succ pc1 =>
              have hlt1 : pc1 < rest.length := by simp at hlt; omega
              have hrec := decodeVerifiedCodeList_at_noncont rest decodedTail pc1
                htl hlt1 (by simpa using hnot_cont)
              rcases hrec with ⟨ha, hb, hc⟩ | ⟨ha, hlt2', hb, hc, hd, he⟩
              · exact Or.inl ⟨ha, hb, fun h => hc (by simp at h; omega)⟩
              · exact Or.inr ⟨ha, by simp; omega, hb, hc, fun h => hd (by simp at h; omega), he⟩

private theorem find_struct_field_target_offset_spec
    (struct_mappings : Slice ebpf_core.program.StructFieldMapping)
    (memId : MemoryId) (fieldOff : Usize) (o : Option Usize)
    (h : ebpf_core.program.find_struct_field_target_offset struct_mappings memId fieldOff = .ok o) :
    o.map (fun u => u.val) = findStructFieldTargetOffset struct_mappings.val memId fieldOff.val := by
  unfold ebpf_core.program.find_struct_field_target_offset
    ebpf_core.program.find_struct_field_target_offset_loop at h
  have h0val : (0#usize : Usize).val = 0 := by
    cases System.Platform.numBits_eq <;> simp_all [UScalar.val]
  refine loop_ok_induct
    (fun i => ebpf_core.program.find_struct_field_target_offset_loop.body
      struct_mappings memId fieldOff i)
    (fun i => i.val ≤ struct_mappings.val.length ∧
      findStructFieldTargetOffset (struct_mappings.val.drop i.val) memId fieldOff.val =
        findStructFieldTargetOffset struct_mappings.val memId fieldOff.val)
    (fun out => out.map (fun u => u.val) =
      findStructFieldTargetOffset struct_mappings.val memId fieldOff.val)
    ?_ 0#usize o ⟨Nat.zero_le _, by simp [h0val]⟩ h
  rintro i ⟨hi_le, hdrop_eq⟩
  unfold ebpf_core.program.find_struct_field_target_offset_loop.body
  constructor
  · intro j hbody
    by_cases hlt : i < Slice.len struct_mappings
    · simp only [hlt, ↓reduceIte] at hbody
      have hi_lt : i.val < struct_mappings.val.length := hlt
      rcases bind_eq_ok hbody with ⟨sfm, hidx, hbody⟩
      obtain ⟨_, hsfm_get⟩ := slice_index_usize_ok hidx
      have hsfm_eq : sfm = struct_mappings.val[i.val]'hi_lt := Option.some.inj (hsfm_get ▸ List.getElem?_eq_getElem hi_lt)
      rw [MemoryId_eq_spec sfm.memory_id memId, bind_ok] at hbody
      have hdrop : struct_mappings.val.drop i.val = sfm :: struct_mappings.val.drop (i.val + 1) := by
        rw [hsfm_eq]; exact List.drop_eq_getElem_cons hi_lt
      by_cases hmid : sfm.memory_id = memId
      · simp only [hmid, decide_true, ↓reduceIte] at hbody
        by_cases hoff : sfm.source_offset = fieldOff
        · simp only [hoff, ↓reduceIte] at hbody; cases ok_inj hbody
        · simp only [hoff, ↓reduceIte] at hbody
          rcases bind_eq_ok hbody with ⟨j1, hadd, hok⟩
          cases ok_inj hok
          have hj_val := usize_add_one_ok_val hadd
          have hne_val : sfm.source_offset.val ≠ fieldOff.val := fun heq =>
            hoff (UScalar.eq_of_val_eq heq)
          refine ⟨by omega, ?_⟩
          rw [← hdrop_eq, hdrop, hj_val]
          simp [findStructFieldTargetOffset, hmid, beq_eq_false_iff_ne.mpr hne_val]
      · simp only [hmid, decide_false, Bool.false_eq_true, ↓reduceIte] at hbody
        rcases bind_eq_ok hbody with ⟨j1, hadd, hok⟩
        cases ok_inj hok
        have hj_val := usize_add_one_ok_val hadd
        refine ⟨by omega, ?_⟩
        rw [← hdrop_eq, hdrop, hj_val]
        simp [findStructFieldTargetOffset, hmid]
    · simp only [hlt, ↓reduceIte] at hbody; cases ok_inj hbody
  · intro out hbody
    by_cases hlt : i < Slice.len struct_mappings
    · simp only [hlt, ↓reduceIte] at hbody
      have hi_lt : i.val < struct_mappings.val.length := hlt
      rcases bind_eq_ok hbody with ⟨sfm, hidx, hbody⟩
      obtain ⟨_, hsfm_get⟩ := slice_index_usize_ok hidx
      have hsfm_eq : sfm = struct_mappings.val[i.val]'hi_lt := Option.some.inj (hsfm_get ▸ List.getElem?_eq_getElem hi_lt)
      rw [MemoryId_eq_spec sfm.memory_id memId, bind_ok] at hbody
      have hdrop : struct_mappings.val.drop i.val = sfm :: struct_mappings.val.drop (i.val + 1) := by
        rw [hsfm_eq]; exact List.drop_eq_getElem_cons hi_lt
      by_cases hmid : sfm.memory_id = memId
      · simp only [hmid, decide_true, ↓reduceIte] at hbody
        by_cases hoff : sfm.source_offset = fieldOff
        · simp only [hoff, ↓reduceIte] at hbody
          cases ok_inj hbody
          rw [← hdrop_eq, hdrop]
          simp [findStructFieldTargetOffset, hmid, hoff]
        · simp only [hoff, ↓reduceIte] at hbody
          rcases bind_eq_ok hbody with ⟨_, _, hok⟩; cases ok_inj hok
      · simp only [hmid, decide_false, Bool.false_eq_true, ↓reduceIte] at hbody
        rcases bind_eq_ok hbody with ⟨_, _, hok⟩; cases ok_inj hok
    · simp only [hlt, ↓reduceIte] at hbody
      cases ok_inj hbody
      have hi_eq : i.val = struct_mappings.val.length := by
        have : ¬ (i.val < struct_mappings.val.length) := hlt; omega
      rw [← hdrop_eq, hi_eq, List.drop_length]
      rfl

private def PreLinkStructInsnMatches
    (sa? : Option ebpf_core.verifier.StructAccess)
    (mappings : List ebpf_core.program.StructFieldMapping) :
    Insn → Insn → Prop
  | .load w dst base off, .load w' dst' base' off' =>
      match sa? with
      | none => w' = w ∧ dst' = dst ∧ base' = base ∧ off' = off
      | some sa =>
          match findStructFieldTargetOffset mappings sa.memory_id sa.field_offset.val with
          | none =>
              sa.is_32_bit_ptr_load = false ∧
              w' = w ∧ dst' = dst ∧ base' = base ∧ off' = off
          | some targetOff =>
              dst' = dst ∧ base' = base ∧
              w' = (if sa.is_32_bit_ptr_load then .u64 else w) ∧
              (sa.is_32_bit_ptr_load = true → w = .u32) ∧
              off'.toInt = off.toInt + ((targetOff : Int) - (sa.field_offset.val : Int))
  | .store w base off src, .store w' base' off' src' =>
      match sa? with
      | none => w' = w ∧ base' = base ∧ off' = off ∧ src' = src
      | some sa =>
          sa.is_32_bit_ptr_load = false ∧
          w' = w ∧ base' = base ∧ src' = src ∧
          match findStructFieldTargetOffset mappings sa.memory_id sa.field_offset.val with
          | none => off' = off
          | some targetOff =>
              off'.toInt = off.toInt + ((targetOff : Int) - (sa.field_offset.val : Int))
  | i₁, i₂ => sa? = none ∧ i₁ = i₂

private theorem PreLinkStructInsnMatches_none_iff
    {mappings : List ebpf_core.program.StructFieldMapping} {a b : Insn} :
    PreLinkStructInsnMatches none mappings a b ↔ a = b := by
  cases a <;> cases b <;> simp [PreLinkStructInsnMatches, eq_comm]

private theorem PreLinkStructInsnMatches_to_Linked {layout : HostLayout}
    {sa? : Option ebpf_core.verifier.StructAccess}
    {mappings : List ebpf_core.program.StructFieldMapping} {a b : Insn}
    (h : PreLinkStructInsnMatches sa? mappings a b)
    (hnotMap : ∀ d idx, b ≠ .lddwMap d idx)
    (hnotMapVal : ∀ d idx off, b ≠ .lddwMapValue d idx off) :
    LinkedInsnMatches layout sa? mappings a b := by
  cases a with
  | lddwMap d idx =>
    rcases h with ⟨_, heq⟩
    exact False.elim (hnotMap d idx heq.symm)
  | lddwMapValue d idx off =>
    rcases h with ⟨_, heq⟩
    exact False.elim (hnotMapVal d idx off heq.symm)
  | load w dst base off =>
    cases b <;> exact h
  | store w base off src =>
    cases b <;> exact h
  | _ =>
    cases b <;> exact h

theorem ebpf_offset_spec (raw : ebpf_core.api.EbpfInstruction) :
    ebpf_core.api.EbpfInstruction.offset raw = .ok ⟨(raw.bv >>> 16).setWidth 16⟩ := by
  unfold ebpf_core.api.EbpfInstruction.offset lift
  have hshr := u64_shr_i32_ok raw 16#i32 (by decide) (by decide)
  have h16 : I32.toNat 16#i32 = 16 := by decide
  rw [h16] at hshr
  rw [hshr]
  simp only [bind_ok]
  rfl

theorem ebpf_set_offset_spec (raw : ebpf_core.api.EbpfInstruction) (off : I16) :
    ∃ raw', ebpf_core.api.EbpfInstruction.set_offset raw off = .ok raw' ∧
      raw'.bv.setWidth 8 = raw.bv.setWidth 8 ∧
      ((raw'.bv >>> 8) &&& 0xF#64) = ((raw.bv >>> 8) &&& 0xF#64) ∧
      ((raw'.bv >>> 12) &&& 0xF#64) = ((raw.bv >>> 12) &&& 0xF#64) ∧
      (raw'.bv >>> 16).setWidth 16 = off.bv ∧
      (raw'.bv >>> 32).setWidth 32 = (raw.bv >>> 32).setWidth 32 := by
  unfold ebpf_core.api.EbpfInstruction.set_offset lift
  simp only [bind_ok]
  have hshl := u64_shl_i32_ok
    (UScalar.cast .U64 (IScalar.hcast .U16 off)) 16#i32 (by decide) (by decide)
  have h16 : I32.toNat 16#i32 = 16 := by decide
  have hcast : U64.bv (UScalar.cast .U64 (IScalar.hcast .U16 off)) = off.bv.setWidth 64 := by
    change BitVec.zeroExtend 64 (BitVec.signExtend 16 off.bv) = BitVec.setWidth 64 off.bv
    generalize off.bv = x; bv_decide
  have hmask : U64.bv (~~~4294901760#u64) = ~~~4294901760#64 := rfl
  rw [h16, hcast] at hshl
  rw [hshl]
  simp only [bind_ok]
  refine ⟨_, rfl, ?_, ?_, ?_, ?_, ?_⟩ <;> {
    change _ = _
    simp only [u64_and_bv, u64_or_bv, u64_mk_bv, hmask]
    generalize raw.bv = rbv
    generalize off.bv = obv16
    bv_decide
  }

theorem ebpf_set_code_spec (raw : ebpf_core.api.EbpfInstruction) (op : U8) :
    ∃ raw', ebpf_core.api.EbpfInstruction.set_code raw op = .ok raw' ∧
      raw'.bv.setWidth 8 = op.bv ∧
      ((raw'.bv >>> 8) &&& 0xF#64) = ((raw.bv >>> 8) &&& 0xF#64) ∧
      ((raw'.bv >>> 12) &&& 0xF#64) = ((raw.bv >>> 12) &&& 0xF#64) ∧
      (raw'.bv >>> 16).setWidth 16 = (raw.bv >>> 16).setWidth 16 ∧
      (raw'.bv >>> 32).setWidth 32 = (raw.bv >>> 32).setWidth 32 := by
  unfold ebpf_core.api.EbpfInstruction.set_code lift
  simp only [bind_ok]
  have hmask : (~~~255#u64 : U64).bv = ~~~255#64 := rfl
  have hcast : (UScalar.cast .U64 op).bv = op.bv.setWidth 64 := rfl
  refine ⟨_, rfl, ?_, ?_, ?_, ?_, ?_⟩ <;> {
    change _ = _
    simp only [u64_and_bv, u64_or_bv, hmask, hcast]
    generalize raw.bv = rbv
    generalize op.bv = opbv
    bv_decide
  }

private theorem decodeSingleInsn_load_rewrite_same
    {raw raw' : ebpf_core.api.EbpfInstruction} {w : DataWidth} {dst base : Nat}
    {off off' : BitVec 16}
    (hdec : decodeSingleInsn raw = some (.load w dst base off))
    (hdst : ((raw'.bv >>> 8) &&& 0xF#64) = ((raw.bv >>> 8) &&& 0xF#64))
    (hsrc : ((raw'.bv >>> 12) &&& 0xF#64) = ((raw.bv >>> 12) &&& 0xF#64))
    (hoff' : (raw'.bv >>> 16).setWidth 16 = off')
    (himm : (raw'.bv >>> 32).setWidth 32 = (raw.bv >>> 32).setWidth 32)
    (hop : raw'.bv.setWidth 8 = raw.bv.setWidth 8) :
    (raw.bv >>> 16).setWidth 16 = off ∧
    (raw'.bv.setWidth 8 == 0x18#8) = false ∧
    decodeSingleInsn raw' = some (.load w dst base off') := by
  have hop_vals := (decodeSingleInsn_props raw (.load w dst base off) hdec).2.2.2.1 w dst base off rfl
  rcases hop_vals with h | h | h | h <;> {
    have h' : raw'.bv.setWidth 8 = _ := hop.trans h
    unfold decodeSingleInsn at hdec ⊢
    simp +decide only [h, h', hdst, hsrc, hoff', himm] at hdec ⊢
    cases Option.some.inj hdec
    exact ⟨rfl, trivial, rfl⟩
  }

private theorem decodeSingleInsn_load_rewrite_widen
    {raw raw' : ebpf_core.api.EbpfInstruction} {dst base : Nat}
    {off off' : BitVec 16}
    (hdec : decodeSingleInsn raw = some (.load .u32 dst base off))
    (hdst : ((raw'.bv >>> 8) &&& 0xF#64) = ((raw.bv >>> 8) &&& 0xF#64))
    (hsrc : ((raw'.bv >>> 12) &&& 0xF#64) = ((raw.bv >>> 12) &&& 0xF#64))
    (hoff' : (raw'.bv >>> 16).setWidth 16 = off')
    (himm : (raw'.bv >>> 32).setWidth 32 = (raw.bv >>> 32).setWidth 32)
    (h61 : raw.bv.setWidth 8 = 0x61#8)
    (h79 : raw'.bv.setWidth 8 = 0x79#8) :
    (raw.bv >>> 16).setWidth 16 = off ∧
    (raw'.bv.setWidth 8 == 0x18#8) = false ∧
    decodeSingleInsn raw' = some (.load .u64 dst base off') := by
  unfold decodeSingleInsn at hdec ⊢
  simp +decide only [h61, h79, hdst, hsrc, hoff', himm] at hdec ⊢
  cases Option.some.inj hdec
  exact ⟨rfl, trivial, rfl⟩

private theorem decodeSingleInsn_store_rewrite
    {raw raw' : ebpf_core.api.EbpfInstruction} {w : DataWidth} {base : Nat}
    {off off' : BitVec 16} {src : Operand}
    (hdec : decodeSingleInsn raw = some (.store w base off src))
    (hdst : ((raw'.bv >>> 8) &&& 0xF#64) = ((raw.bv >>> 8) &&& 0xF#64))
    (hsrc : ((raw'.bv >>> 12) &&& 0xF#64) = ((raw.bv >>> 12) &&& 0xF#64))
    (hoff' : (raw'.bv >>> 16).setWidth 16 = off')
    (himm : (raw'.bv >>> 32).setWidth 32 = (raw.bv >>> 32).setWidth 32)
    (hop : raw'.bv.setWidth 8 = raw.bv.setWidth 8) :
    (raw.bv >>> 16).setWidth 16 = off ∧
    (raw'.bv.setWidth 8 == 0x18#8) = false ∧
    decodeSingleInsn raw' = some (.store w base off' src) := by
  have hop_vals := (decodeSingleInsn_props raw (.store w base off src) hdec).2.2.2.2.2.2 w base off src rfl
  rcases hop_vals with h | h | h | h | h | h | h | h <;> {
    have h' : raw'.bv.setWidth 8 = _ := hop.trans h
    unfold decodeSingleInsn at hdec ⊢
    simp +decide only [h, h', hdst, hsrc, hoff', himm] at hdec ⊢
    cases Option.some.inj hdec
    exact ⟨rfl, trivial, rfl⟩
  }

private theorem opcode_of_load_u32 {raw : ebpf_core.api.EbpfInstruction} {dst base : Nat}
    {off : BitVec 16} (h : decodeSingleInsn raw = some (.load .u32 dst base off)) :
    raw.bv.setWidth 8 = 0x61#8 :=
  (decodeSingleInsn_props raw (.load .u32 dst base off) h).2.2.2.2.1 dst base off rfl

private theorem usize_le_i64_max_of_not_gt (x : Usize)
    (h : ¬ (x > IScalar.hcast .Usize core.num.I64.MAX)) :
    (x.val : Int) ≤ IScalar.max .I64 := by
  have hismax : IScalar.max .I64 = (2 ^ 63 - 1 : Int) := by
    simp [I64.max_eq]
  rw [hismax]
  rcases System.Platform.numBits_eq with h32 | h64
  · have hlt : x.val < 2 ^ 32 :=
      Nat.lt_of_lt_of_eq x.bv.isLt (congrArg (2 ^ ·) h32)
    change (x.val : Int) ≤ 2 ^ 63 - 1
    omega
  · have hle : x.val ≤ (IScalar.hcast .Usize core.num.I64.MAX).val := by
      have hn : ¬ ((IScalar.hcast .Usize core.num.I64.MAX).val < x.val) := h
      omega
    have h64max : core.num.I64.MAX.val = (2 ^ 63 - 1 : Int) := by
      simp [core.num.I64.MAX, I64.rMax]
    have hmax_val : (IScalar.hcast .Usize core.num.I64.MAX).val = 2 ^ 63 - 1 := by
      rw [IScalar.hcast_val_eq, UScalarTy.Usize_numBits_eq, h64, h64max]
      norm_num
    omega

private theorem apply_struct_access_mapping_preserves_prelink
    {sa : ebpf_core.verifier.StructAccess}
    {struct_mappings : Slice ebpf_core.program.StructFieldMapping}
    {code code' : alloc.vec.Vec ebpf_core.api.EbpfInstruction}
    {prog curProg : Program}
    (hdec : decodeVerifiedCode code.val = some curProg)
    (hsize : curProg.size = prog.size)
    (hsa : ∃ hlt : sa.pc.val < prog.size,
      match prog[sa.pc.val]'hlt with
      | .load w _ _ _ => sa.is_32_bit_ptr_load = true → w = .u32
      | .store _ _ _ _ => sa.is_32_bit_ptr_load = false
      | _ => False)
    (hcur_unmod : ∀ (h1 : sa.pc.val < prog.size) (h2 : sa.pc.val < curProg.size),
      curProg[sa.pc.val]'h2 = prog[sa.pc.val]'h1)
    (happly : ebpf_core.program.apply_struct_access_mapping sa struct_mappings code =
      .ok (.Ok (), code')) :
    ∃ curProg',
      decodeVerifiedCode code'.val = some curProg' ∧
      curProg'.size = prog.size ∧
      (∀ (pc : Nat) (h1 : pc < curProg.size) (h2 : pc < curProg'.size),
        pc ≠ sa.pc.val → curProg'[pc]'h2 = curProg[pc]'h1) ∧
      (∀ (h1 : sa.pc.val < prog.size) (h2 : sa.pc.val < curProg'.size),
        PreLinkStructInsnMatches (some sa) struct_mappings.val
          (prog[sa.pc.val]'h1) (curProg'[sa.pc.val]'h2)) := by
  obtain ⟨hlt_p, hsa_body⟩ := hsa
  have hlt_cur_arr : sa.pc.val < curProg.size := hsize ▸ hlt_p
  have hcur_eq_prog := hcur_unmod hlt_p hlt_cur_arr
  unfold ebpf_core.program.apply_struct_access_mapping at happly
  dsimp only at happly
  by_cases hge : sa.pc >= alloc.vec.Vec.len code
  · simp only [hge, ↓reduceIte] at happly; cases (Prod.mk.inj (ok_inj happly)).1
  · simp only [hge, ↓reduceIte] at happly
    rcases bind_eq_ok happly with ⟨o, hfind, happly⟩
    have hfind_eq := find_struct_field_target_offset_spec struct_mappings sa.memory_id sa.field_offset o hfind
    cases o with
    | none =>
      dsimp only at happly
      have hfind_none : findStructFieldTargetOffset struct_mappings.val sa.memory_id sa.field_offset.val = none :=
        hfind_eq.symm
      by_cases h32 : sa.is_32_bit_ptr_load
      · simp only [h32, ↓reduceIte] at happly; cases (Prod.mk.inj (ok_inj happly)).1
      · simp only [h32, Bool.false_eq_true, ↓reduceIte] at happly
        cases (Prod.mk.inj (ok_inj happly)).2
        have h32f : sa.is_32_bit_ptr_load = false := Bool.eq_false_iff.mpr h32
        refine ⟨curProg, hdec, hsize, fun _ _ _ _ => rfl, fun h1 h2 => ?_⟩
        rw [hcur_unmod h1 h2]
        cases hpi : prog[sa.pc.val]'h1 <;> rw [hpi] at hsa_body
        all_goals try exact False.elim hsa_body
        · simp [PreLinkStructInsnMatches, hfind_none, h32f]
        · simp [PreLinkStructInsnMatches, hfind_none, h32f]
    | some target_offset =>
      dsimp only at happly
      have hfind_some : findStructFieldTargetOffset struct_mappings.val sa.memory_id sa.field_offset.val =
          some target_offset.val := hfind_eq.symm
      try simp only [lift, bind_ok] at happly
      by_cases ht_gt : target_offset > IScalar.hcast .Usize core.num.I64.MAX
      · simp only [ht_gt, ↓reduceIte] at happly; cases (Prod.mk.inj (ok_inj happly)).1
      · simp only [ht_gt, ↓reduceIte] at happly
        by_cases hf_gt : sa.field_offset > IScalar.hcast .Usize core.num.I64.MAX
        · simp only [hf_gt, ↓reduceIte] at happly; cases (Prod.mk.inj (ok_inj happly)).1
        · simp only [hf_gt, ↓reduceIte] at happly
          rcases bind_eq_ok happly with ⟨diff_i64, hdiff_sub, happly⟩
          try simp only [lift, bind_ok] at happly
          by_cases hd_lt : diff_i64 < IScalar.cast .I64 core.num.I16.MIN
          · simp only [hd_lt, ↓reduceIte] at happly; cases (Prod.mk.inj (ok_inj happly)).1
          · simp only [hd_lt, ↓reduceIte] at happly
            by_cases hd_gt : diff_i64 > IScalar.cast .I64 core.num.I16.MAX
            · simp only [hd_gt, ↓reduceIte] at happly; cases (Prod.mk.inj (ok_inj happly)).1
            · simp only [hd_gt, ↓reduceIte] at happly
              -- Compute exact integer value of `IScalar.cast .I16 diff_i64`:
              have ht_i64_val : (UScalar.hcast .I64 target_offset).val = (target_offset.val : Int) := by
                have hs := UScalar.hcast_inBounds_spec .I64 target_offset
                  (usize_le_i64_max_of_not_gt target_offset ht_gt)
                simpa [lift, WP.spec_ok] using hs
              have hf_i64_val : (UScalar.hcast .I64 sa.field_offset).val = (sa.field_offset.val : Int) := by
                have hs := UScalar.hcast_inBounds_spec .I64 sa.field_offset
                  (usize_le_i64_max_of_not_gt sa.field_offset hf_gt)
                simpa [lift, WP.spec_ok] using hs
              have hdiff_val : diff_i64.val = (target_offset.val : Int) - (sa.field_offset.val : Int) := by
                have hse := IScalar.sub_equiv (UScalar.hcast .I64 target_offset) (UScalar.hcast .I64 sa.field_offset)
                have hsub : (UScalar.hcast .I64 target_offset - UScalar.hcast .I64 sa.field_offset).match =
                    .ok diff_i64 := by
                  rw [hdiff_sub]; rfl
                rw [hsub] at hse
                rw [hse.2.1, ht_i64_val, hf_i64_val]
              have hmin_i16 : (IScalar.cast .I64 core.num.I16.MIN).val = IScalar.min .I16 := by
                rw [IScalar.val_mod_pow_greater_numBits .I64 core.num.I16.MIN (by decide)]
                simp [core.num.I16.MIN, I16.rMin, I16.min_eq]
              have hmax_i16 : (IScalar.cast .I64 core.num.I16.MAX).val = IScalar.max .I16 := by
                rw [IScalar.val_mod_pow_greater_numBits .I64 core.num.I16.MAX (by decide)]
                simp [core.num.I16.MAX, I16.rMax, I16.max_eq]
              have hdiff_bounds : IScalar.min .I16 ≤ diff_i64.val ∧ diff_i64.val ≤ IScalar.max .I16 := by
                have h1 : ¬ (diff_i64.val < (IScalar.cast .I64 core.num.I16.MIN).val) := hd_lt
                have h2 : ¬ ((IScalar.cast .I64 core.num.I16.MAX).val < diff_i64.val) := hd_gt
                rw [hmin_i16] at h1
                rw [hmax_i16] at h2
                omega
              have hoff_diff_val : (IScalar.cast .I16 diff_i64).val =
                  (target_offset.val : Int) - (sa.field_offset.val : Int) := by
                have hs := IScalar.cast_inBounds_spec .I16 diff_i64 hdiff_bounds
                have hv : (IScalar.cast .I16 diff_i64).val = diff_i64.val := by
                  simpa [lift, WP.spec_ok] using hs
                exact hv.trans hdiff_val
              rcases bind_eq_ok happly with ⟨instruction, hidx, happly⟩
              rcases bind_eq_ok happly with ⟨i7, hi7_off, happly⟩
              have hi7_eq : i7 = ⟨(instruction.bv >>> 16).setWidth 16⟩ :=
                ok_inj (hi7_off.symm.trans (ebpf_offset_spec instruction))
              try simp only [lift, bind_ok] at happly
              cases hchk : I16.checked_add i7 (IScalar.cast .I16 diff_i64) <;>
                rw [hchk] at happly
              · cases (Prod.mk.inj (ok_inj happly)).1
              · rename_i new_offset
                dsimp only at happly
                have hnew_off_toInt : new_offset.bv.toInt =
                    ((instruction.bv >>> 16).setWidth 16).toInt +
                      ((target_offset.val : Int) - (sa.field_offset.val : Int)) := by
                  have hs := core.num.checked_add_IScalar_bv_spec i7 (IScalar.cast .I16 diff_i64)
                  have hchk' : core.num.checked_add_IScalar i7 (IScalar.cast .I16 diff_i64) =
                      some new_offset := hchk
                  rw [hchk'] at hs
                  have hzv := hs.2.2.1
                  rw [hoff_diff_val, hi7_eq] at hzv
                  exact hzv
                obtain ⟨inst1, hset_off, hoff_op, hoff_dst, hoff_src, hoff_off, hoff_imm⟩ :=
                  ebpf_set_offset_spec instruction new_offset
                rw [hset_off] at happly
                simp only [bind_ok] at happly
                obtain ⟨hlt_code, hinst_get⟩ := vec_index_usize_ok hidx
                have hinst_eq : instruction = code.val[sa.pc.val]'hlt_code := Option.some.inj (hinst_get ▸ List.getElem?_eq_getElem hlt_code)
                unfold decodeVerifiedCode at hdec
                cases hdl : decodeVerifiedCodeList code.val <;> rw [hdl] at hdec
                · simp at hdec
                · rename_i curList
                  simp only [Option.map, Option.some.injEq] at hdec
                  subst curProg
                  have hcur_len : curList.length = code.val.length := decodeVerifiedCodeList_length _ _ hdl
                  have hlt_cur : sa.pc.val < curList.length := by
                    simpa [List.size_toArray] using hlt_cur_arr
                  have hcur_eq_p : curList[sa.pc.val]'hlt_cur = prog[sa.pc.val]'hlt_p := by
                    simpa [List.getElem_toArray] using hcur_eq_prog
                  have hnot_cont : curList[sa.pc.val]? ≠ some .lddwCont := by
                    rw [List.getElem?_eq_getElem hlt_cur, hcur_eq_p]
                    intro hc
                    have hceq := Option.some.inj hc
                    rw [hceq] at hsa_body
                    exact hsa_body
                  have hat := decodeVerifiedCodeList_at_noncont code.val curList sa.pc.val
                    hdl hlt_code hnot_cont
                  have hnot18_old : ((code.val[sa.pc.val]'hlt_code).bv.setWidth 8 == 0x18#8) = false := by
                    rcases hat with ⟨h0, _, _⟩ | ⟨_, _, _, _, _, hld⟩
                    · exact h0
                    · rw [List.getElem?_eq_getElem hlt_cur, hcur_eq_p] at hld
                      rcases hld with ⟨_, he⟩ | ⟨_, _, he⟩ | ⟨_, _, _, he⟩ <;> {
                        have hci := Option.some.inj he
                        rw [hci] at hsa_body; exact False.elim hsa_body
                      }
                  have hdec_old : decodeSingleInsn instruction = some (prog[sa.pc.val]'hlt_p) := by
                    rw [hinst_eq, ← hcur_eq_p]
                    rcases hat with ⟨_, hds, _⟩ | ⟨h18, _⟩
                    · rw [List.getElem?_eq_getElem hlt_cur] at hds; exact hds
                    · rw [h18] at hnot18_old; cases hnot18_old
                  cases h32 : sa.is_32_bit_ptr_load
                  · rw [h32] at happly
                    simp only [Bool.false_eq_true, ↓reduceIte, bind_ok] at happly
                    rcases bind_eq_ok happly with ⟨⟨_, back⟩, hmut, happly⟩
                    obtain ⟨_, _, hback_set⟩ := vec_index_mut_usize_ok hmut
                    have hback_set : ∀ u, (back u).val = code.val.set sa.pc.val u := fun u => (hback_set u).1
                    cases (Prod.mk.inj (ok_inj happly)).2
                    cases hpi : prog[sa.pc.val]'hlt_p <;> rw [hpi] at hsa_body hdec_old
                    all_goals try exact False.elim hsa_body
                    · -- `.load w dst base off` with `is_32_bit_ptr_load = false`
                      rename_i w dst base off
                      obtain ⟨hoff_old, hnot18_new, hdec_new⟩ :=
                        decodeSingleInsn_load_rewrite_same hdec_old hoff_dst hoff_src hoff_off hoff_imm
                          hoff_op
                      have hdl' := decodeVerifiedCodeList_set_single code.val curList sa.pc.val
                        inst1 (.load w dst base new_offset.bv) hdl hlt_code hnot18_old hnot_cont
                        hnot18_new hdec_new
                      refine ⟨(curList.set sa.pc.val (.load w dst base new_offset.bv)).toArray,
                        by unfold decodeVerifiedCode; rw [hback_set inst1, hdl']; rfl,
                        by simpa [List.size_toArray] using hsize,
                        fun pc h1 h2 hne => by
                          simp only [List.getElem_toArray]
                          exact List.getElem_set_ne (Ne.symm hne) (by simpa [List.size_toArray] using h2),
                        fun h1 h2 => ?_⟩
                      simp only [List.getElem_toArray, List.getElem_set_self]
                      rw [hpi]
                      simp only [PreLinkStructInsnMatches, hfind_some, h32, Bool.false_eq_true, ↓reduceIte]
                      refine ⟨trivial, trivial, trivial, (fun hc => by cases hc), hoff_old ▸ hnew_off_toInt⟩
                    · -- `.store w base off src` with `is_32_bit_ptr_load = false`
                      rename_i w base off src
                      obtain ⟨hoff_old, hnot18_new, hdec_new⟩ :=
                        decodeSingleInsn_store_rewrite hdec_old hoff_dst hoff_src hoff_off hoff_imm hoff_op
                      have hdl' := decodeVerifiedCodeList_set_single code.val curList sa.pc.val
                        inst1 (.store w base new_offset.bv src) hdl hlt_code hnot18_old hnot_cont
                        hnot18_new hdec_new
                      refine ⟨(curList.set sa.pc.val (.store w base new_offset.bv src)).toArray,
                        by unfold decodeVerifiedCode; rw [hback_set inst1, hdl']; rfl,
                        by simpa [List.size_toArray] using hsize,
                        fun pc h1 h2 hne => by
                          simp only [List.getElem_toArray]
                          exact List.getElem_set_ne (Ne.symm hne) (by simpa [List.size_toArray] using h2),
                        fun h1 h2 => ?_⟩
                      simp only [List.getElem_toArray, List.getElem_set_self]
                      rw [hpi]
                      simp only [PreLinkStructInsnMatches, hfind_some, h32]
                      refine ⟨trivial, trivial, trivial, trivial, hoff_old ▸ hnew_off_toInt⟩
                  · rw [h32] at happly
                    simp only [↓reduceIte] at happly
                    rcases bind_eq_ok happly with ⟨inst2, hdo, happly⟩
                    rcases bind_eq_ok hdo with ⟨op8, hop8, hdo⟩
                    have hop8_bv : op8.bv = inst1.bv.setWidth 8 := by
                      unfold ebpf_core.api.EbpfInstruction.code at hop8
                      cases ok_inj hop8; rfl
                    let newOp : U8 := (op8 &&& ~~~ebpf_core.api.BPF_SIZE_MASK) ||| ebpf_core.api.BPF_DW
                    obtain ⟨inst2', hset_code, hcd_op, hcd_dst, hcd_src, hcd_off, hcd_imm⟩ :=
                      ebpf_set_code_spec inst1 newOp
                    rw [hset_code] at hdo
                    cases ok_inj hdo
                    rcases bind_eq_ok happly with ⟨⟨_, back⟩, hmut, happly⟩
                    obtain ⟨_, _, hback_set⟩ := vec_index_mut_usize_ok hmut
                    have hback_set : ∀ u, (back u).val = code.val.set sa.pc.val u := fun u => (hback_set u).1
                    cases (Prod.mk.inj (ok_inj happly)).2
                    cases hpi : prog[sa.pc.val]'hlt_p <;> rw [hpi] at hsa_body hdec_old
                    all_goals try exact False.elim hsa_body
                    · -- `.load w dst base off` with `is_32_bit_ptr_load = true`
                      rename_i w dst base off
                      have hw32 : w = .u32 := hsa_body h32
                      subst hw32
                      have h61 := opcode_of_load_u32 hdec_old
                      have h79 : inst2.bv.setWidth 8 = 0x79#8 := by
                        rw [hcd_op]
                        change (op8.bv &&& ~~~ebpf_core.api.BPF_SIZE_MASK.bv) ||| ebpf_core.api.BPF_DW.bv = 0x79#8
                        rw [hop8_bv, hoff_op, h61]
                        unfold ebpf_core.api.BPF_SIZE_MASK ebpf_core.api.BPF_B ebpf_core.api.BPF_H
                          ebpf_core.api.BPF_W ebpf_core.api.BPF_DW
                        decide
                      obtain ⟨hoff_old, hnot18_new, hdec_new⟩ :=
                        decodeSingleInsn_load_rewrite_widen hdec_old
                          (hcd_dst.trans hoff_dst) (hcd_src.trans hoff_src)
                          (hcd_off.trans hoff_off) (hcd_imm.trans hoff_imm) h61 h79
                      have hdl' := decodeVerifiedCodeList_set_single code.val curList sa.pc.val
                        inst2 (.load .u64 dst base new_offset.bv) hdl hlt_code hnot18_old hnot_cont
                        hnot18_new hdec_new
                      refine ⟨(curList.set sa.pc.val (.load .u64 dst base new_offset.bv)).toArray,
                        by unfold decodeVerifiedCode; rw [hback_set inst2, hdl']; rfl,
                        by simpa [List.size_toArray] using hsize,
                        fun pc h1 h2 hne => by
                          simp only [List.getElem_toArray]
                          exact List.getElem_set_ne (Ne.symm hne) (by simpa [List.size_toArray] using h2),
                        fun h1 h2 => ?_⟩
                      simp only [List.getElem_toArray, List.getElem_set_self]
                      rw [hpi]
                      simp only [PreLinkStructInsnMatches, hfind_some, h32, ↓reduceIte]
                      refine ⟨trivial, trivial, trivial, (fun _ => trivial), hoff_old ▸ hnew_off_toInt⟩
                    · rw [h32] at hsa_body; cases hsa_body

private theorem find_take_eq_none_of_nodup
    (sas : List ebpf_core.verifier.StructAccess) {idx : Nat}
    (hnodup : (sas.map (fun sa => sa.pc.val)).Nodup)
    (hlt : idx < sas.length) :
    (sas.take idx).find? (fun sa => sa.pc.val == (sas[idx]'hlt).pc.val) = none := by
  rw [List.find?_eq_none]
  intro x hx
  simp only [beq_iff_eq]
  intro heq
  obtain ⟨j, hj_lt, hj_eq⟩ := List.mem_iff_getElem.mp hx
  have hj_lt_idx : j < idx := by
    have := List.length_take_le idx sas
    omega
  have hj_lt_sas : j < sas.length := by omega
  have hj_sas : sas[j]'hj_lt_sas = x := by
    rw [← hj_eq, List.getElem_take]
  have hmap_len : (sas.map (fun sa => sa.pc.val)).length = sas.length := by simp
  have hpw := List.pairwise_iff_getElem.mp hnodup j idx (by omega) (by omega) hj_lt_idx
  simp only [List.getElem_map] at hpw
  rw [hj_sas] at hpw
  exact hpw heq

private theorem find_take_succ_eq
    (sas : List ebpf_core.verifier.StructAccess) {idx : Nat}
    (hnodup : (sas.map (fun sa => sa.pc.val)).Nodup)
    (hlt : idx < sas.length) (pc : Nat) :
    (sas.take (idx + 1)).find? (fun sa => sa.pc.val == pc) =
      if pc = (sas[idx]'hlt).pc.val then some (sas[idx]'hlt)
      else (sas.take idx).find? (fun sa => sa.pc.val == pc) := by
  rw [List.take_succ_eq_append_getElem hlt, List.find?_append]
  by_cases hpc : pc = (sas[idx]'hlt).pc.val
  · subst hpc
    rw [find_take_eq_none_of_nodup sas hnodup hlt]
    simp
  · simp only [hpc, ↓reduceIte]
    have hne : ((sas[idx]'hlt).pc.val == pc) = false := beq_eq_false_iff_ne.mpr (Ne.symm hpc)
    cases h : (sas.take idx).find? (fun sa => sa.pc.val == pc) <;> simp [hne]

private theorem link_instructions_loop1_preserves_prelink
    (v : alloc.vec.Vec ebpf_core.verifier.StructAccess)
    (v1 : alloc.vec.Vec ebpf_core.program.StructFieldMapping)
    (prog : Program)
    (code code' : alloc.vec.Vec ebpf_core.api.EbpfInstruction)
    (sa_idx : Usize)
    (hsa : StructAccessesWellFormed v.val prog)
    (hinit : sa_idx.val ≤ v.val.length ∧
      ∃ curProg, decodeVerifiedCode code.val = some curProg ∧
        curProg.size = prog.size ∧
        ∀ (pc : Nat) (h1 : pc < prog.size) (h2 : pc < curProg.size),
          PreLinkStructInsnMatches
            ((v.val.take sa_idx.val).find? fun sa => sa.pc.val == pc)
            v1.val (prog[pc]'h1) (curProg[pc]'h2))
    (h : ebpf_core.program.link_instructions_loop1 v v1 code none sa_idx = .ok (code', none)) :
    ∃ curProg', decodeVerifiedCode code'.val = some curProg' ∧
      curProg'.size = prog.size ∧
      ∀ (pc : Nat) (h1 : pc < prog.size) (h2 : pc < curProg'.size),
        PreLinkStructInsnMatches
          (v.val.find? fun sa => sa.pc.val == pc)
          v1.val (prog[pc]'h1) (curProg'[pc]'h2) := by
  unfold ebpf_core.program.link_instructions_loop1 at h
  have hinv_res := loop_ok_induct
    (fun (c, e, idx) => ebpf_core.program.link_instructions_loop1.body v v1 c e idx)
    (fun (c, e, idx) => e = none →
      idx.val ≤ v.val.length ∧
      ∃ curProg, decodeVerifiedCode c.val = some curProg ∧
        curProg.size = prog.size ∧
        ∀ (pc : Nat) (h1 : pc < prog.size) (h2 : pc < curProg.size),
          PreLinkStructInsnMatches
            ((v.val.take idx.val).find? fun sa => sa.pc.val == pc)
            v1.val (prog[pc]'h1) (curProg[pc]'h2))
    (fun (c, e) => e = none →
      ∃ curProg, decodeVerifiedCode c.val = some curProg ∧
        curProg.size = prog.size ∧
        ∀ (pc : Nat) (h1 : pc < prog.size) (h2 : pc < curProg.size),
          PreLinkStructInsnMatches
            (v.val.find? fun sa => sa.pc.val == pc)
            v1.val (prog[pc]'h1) (curProg[pc]'h2))
    ?_ (code, none, sa_idx) (code', none) (fun _ => hinit) h
  · exact hinv_res rfl
  · rintro ⟨c, e, idx⟩ hinv
    unfold ebpf_core.program.link_instructions_loop1.body
    dsimp only
    constructor
    · rintro ⟨c1, e1, idx1⟩ hbody
      split at hbody
      · split at hbody
        · rename_i hlt he_none
          have he : e = none := by cases e <;> simp [core.option.Option.is_none] at he_none ⊢
          subst he
          rcases bind_eq_ok hbody with ⟨sa, hsa_idx, hbody⟩
          obtain ⟨hlt_v, hsa_get⟩ := vec_index_usize_ok hsa_idx
          have hsa_eq : sa = v.val[idx.val]'hlt_v := Option.some.inj (hsa_get ▸ List.getElem?_eq_getElem hlt_v)
          rcases bind_eq_ok hbody with ⟨⟨r, c_next⟩, happly, hbody⟩
          cases r with
          | Ok _ =>
            rcases bind_eq_ok hbody with ⟨idx_next, hadd, hok⟩
            cases ok_inj hok
            have hidx_next_val := usize_add_one_ok_val hadd
            intro _
            dsimp only
            obtain ⟨_, curProg, hdec, hsize, hm⟩ := hinv rfl
            have hfind_none : (v.val.take idx.val).find? (fun s => s.pc.val == sa.pc.val) = none := by
              rw [hsa_eq]; exact find_take_eq_none_of_nodup v.val hsa.1 hlt_v
            have hcur_unmod : ∀ (h1 : sa.pc.val < prog.size) (h2 : sa.pc.val < curProg.size),
                curProg[sa.pc.val]'h2 = prog[sa.pc.val]'h1 := by
              intro h1 h2
              have hpre := hm sa.pc.val h1 h2
              rw [hfind_none] at hpre
              exact (PreLinkStructInsnMatches_none_iff.mp hpre).symm
            obtain ⟨curProg', hdec', hsize', hother, hmatch_sa⟩ :=
              apply_struct_access_mapping_preserves_prelink hdec hsize
                (hsa.2 sa (hsa_eq ▸ List.getElem_mem hlt_v)) hcur_unmod happly
            refine ⟨by omega, curProg', hdec', hsize', fun pc h1 h2 => ?_⟩
            rw [hidx_next_val, find_take_succ_eq v.val hsa.1 hlt_v pc]
            by_cases hpc : pc = (v.val[idx.val]'hlt_v).pc.val
            · simp only [hpc, ↓reduceIte]
              have hpc_sa : pc = sa.pc.val := by rw [hsa_eq]; exact hpc
              subst hpc_sa
              have hm' := hmatch_sa h1 h2
              have hderef : v1.deref.val = v1.val := by simp [alloc.vec.Vec.deref]
              rw [hderef] at hm'
              simpa [hsa_eq] using hm'
            · simp only [hpc, ↓reduceIte]
              have hne_sa : pc ≠ sa.pc.val := by rw [hsa_eq]; exact hpc
              have h2' : pc < curProg.size := by omega
              rw [hother pc h2' h2 hne_sa]
              exact hm pc h1 h2'
          | Err err =>
            cases ok_inj hbody
            intro hc; cases hc
        · cases ok_inj hbody
      · cases ok_inj hbody
    · rintro ⟨c1, e1⟩ hbody
      split at hbody
      · split at hbody
        · rcases bind_eq_ok hbody with ⟨_, _, hbody⟩
          rcases bind_eq_ok hbody with ⟨⟨r, _⟩, _, hbody⟩
          cases r with
          | Ok _ => rcases bind_eq_ok hbody with ⟨_, _, hok⟩; cases ok_inj hok
          | Err _ => cases ok_inj hbody
        · cases ok_inj hbody
          intro he
          subst he
          rename_i hnone
          simp [core.option.Option.is_none] at hnone
      · rename_i hnlt
        cases ok_inj hbody
        intro he
        obtain ⟨hle, curProg, hdec, hsize, hm⟩ := hinv he
        have hidx_eq : idx.val = v.val.length := by
          have : ¬ (idx.val < v.val.length) := hnlt
          omega
        refine ⟨curProg, hdec, hsize, fun pc h1 h2 => ?_⟩
        have h := hm pc h1 h2
        rw [hidx_eq, List.take_length] at h
        exact h

theorem ebpf_rewrite_lddw_bits
    (ei next_inst : ebpf_core.api.EbpfInstruction) (val : U64)
    (h18 : (ei.bv.setWidth 8 == 0x18#8) = true)
    (hcz : (next_inst.bv.setWidth 32 != 0#32) = false) :
    ∃ r1' r2' : ebpf_core.api.EbpfInstruction,
      (do
        let i11 ← val >>> 32#i32
        let instruction ← ebpf_core.api.EbpfInstruction.set_src_reg ei 0#u8
        let instruction1 ← ebpf_core.api.EbpfInstruction.set_imm instruction (UScalar.hcast .I32 val)
        let next_instruction1 ← ebpf_core.api.EbpfInstruction.set_imm next_inst (UScalar.hcast .I32 i11)
        ok (instruction1, next_instruction1)) = .ok (r1', r2') ∧
      (r1'.bv.setWidth 8 == 0x18#8) = true ∧
      (r2'.bv.setWidth 32 != 0#32) = false ∧
      ((r1'.bv >>> 12) &&& 0xF#64).toNat = 0 ∧
      ((r1'.bv >>> 8) &&& 0xF#64).toNat = ((ei.bv >>> 8) &&& 0xF#64).toNat ∧
      (((r1'.bv >>> 32).setWidth 32).zeroExtend 64 |||
        (((r2'.bv >>> 32).setWidth 32).zeroExtend 64 <<< 32)) = val.bv := by
  have hshr32 : (val >>> 32#i32 : Result U64) = .ok ⟨val.bv >>> 32⟩ := by
    change UScalar.shiftRight_IScalar val 32#i32 = _
    simp only [UScalar.shiftRight_IScalar, show (32#i32).val ≥ 0 by decide, ↓reduceIte,
      UScalar.shiftRight, UScalarTy.numBits, show (32#i32).toNat < 64 by decide]
    rfl
  have hset_src0 : ebpf_core.api.EbpfInstruction.set_src_reg ei 0#u8 =
      .ok ⟨ei.bv &&& ~~~61440#64⟩ := by
    unfold ebpf_core.api.EbpfInstruction.set_src_reg lift
    have hlt16 : (0#u8 < 16#u8) := by decide
    have hshl12 : (UScalar.cast .U64 0#u8 <<< 12#i32 : Result U64) = .ok 0#u64 := by
      change UScalar.shiftLeft_IScalar _ 12#i32 = _
      simp only [UScalar.shiftLeft_IScalar, show (12#i32).val ≥ 0 by decide, ↓reduceIte,
        UScalar.shiftLeft, UScalarTy.numBits, show (12#i32).toNat < 64 by decide]
      rfl
    simp only [massert, hlt16, ↓reduceIte, bind_ok, hshl12]
    apply congrArg ok
    apply congrArg UScalar.mk
    change (ei.bv &&& ~~~61440#64) ||| 0#64 = ei.bv &&& ~~~61440#64
    generalize ei.bv = ebv; bv_decide
  have hset_imm : ∀ (ins : ebpf_core.api.EbpfInstruction) (imm : I32),
      ebpf_core.api.EbpfInstruction.set_imm ins imm =
        .ok ⟨(ins.bv &&& 4294967295#64) ||| (imm.bv.setWidth 64 <<< 32)⟩ := by
    intro ins imm
    unfold ebpf_core.api.EbpfInstruction.set_imm lift
    simp only [bind_ok]
    have hshl32 : (UScalar.cast .U64 (IScalar.hcast .U32 imm) <<< 32#i32 : Result U64) =
        .ok ⟨imm.bv.setWidth 64 <<< 32⟩ := by
      have hspec := u64_shl_i32_ok
        (UScalar.cast .U64 (IScalar.hcast .U32 imm)) 32#i32 (by decide) (by decide)
      have h32 : I32.toNat 32#i32 = 32 := by decide
      have hcast : U64.bv (UScalar.cast .U64 (IScalar.hcast .U32 imm)) = imm.bv.setWidth 64 := by
        change BitVec.zeroExtend 64 (BitVec.signExtend 32 imm.bv) = BitVec.setWidth 64 imm.bv
        generalize imm.bv = x; bv_decide
      rw [h32, hcast] at hspec
      exact hspec
    rw [hshl32]
    simp only [bind_ok]
    cases ins; rfl
  simp only [hshr32, do_bind_ok, hset_src0, hset_imm]
  refine ⟨_, _, rfl, ?_, ?_, ?_, ?_, ?_⟩
  · have h18' : ei.bv.setWidth 8 = 0x18#8 := beq_iff_eq.mp h18
    apply beq_iff_eq.mpr
    change BitVec.setWidth 8 (((ei.bv &&& ~~~61440#64) &&& 4294967295#64) |||
      ((val.bv.setWidth 32).setWidth 64 <<< 32)) = 0x18#8
    generalize ei.bv = ebv at h18' ⊢
    generalize val.bv = vbv
    revert h18'; bv_decide
  · have hcz' : next_inst.bv.setWidth 32 = 0#32 := by
      by_contra hne
      have : (next_inst.bv.setWidth 32 != 0#32) = true := bne_iff_ne.mpr hne
      rw [this] at hcz; cases hcz
    apply bne_eq_false_iff_eq.mpr
    change BitVec.setWidth 32 ((next_inst.bv &&& 4294967295#64) |||
      (((val.bv >>> 32).setWidth 32).setWidth 64 <<< 32)) = 0#32
    generalize next_inst.bv = nbv at hcz' ⊢
    generalize val.bv = vbv
    revert hcz'; bv_decide
  · have hzero : (((((ei.bv &&& ~~~61440#64) &&& 4294967295#64) |||
        ((val.bv.setWidth 32).setWidth 64 <<< 32)) >>> 12) &&& 0xF#64) = 0#64 := by
      generalize ei.bv = ebv
      generalize val.bv = vbv
      bv_decide
    change ((((((ei.bv &&& ~~~61440#64) &&& 4294967295#64) |||
      ((val.bv.setWidth 32).setWidth 64 <<< 32)) >>> 12) &&& 0xF#64).toNat) = 0
    rw [hzero]; rfl
  · congr 1
    change (((((ei.bv &&& ~~~61440#64) &&& 4294967295#64) |||
      ((val.bv.setWidth 32).setWidth 64 <<< 32)) >>> 8) &&& 0xF#64) = ((ei.bv >>> 8) &&& 0xF#64)
    generalize ei.bv = ebv
    generalize val.bv = vbv
    bv_decide
  · change ((((((ei.bv &&& ~~~61440#64) &&& 4294967295#64) |||
        ((val.bv.setWidth 32).setWidth 64 <<< 32)) >>> 32).setWidth 32).setWidth 64) |||
      ((((((next_inst.bv &&& 4294967295#64) |||
        (((val.bv >>> 32).setWidth 32).setWidth 64 <<< 32)) >>> 32).setWidth 32).setWidth 64) <<< 32) =
      val.bv
    generalize ei.bv = ebv
    generalize next_inst.bv = nbv
    generalize val.bv = vbv
    bv_decide

private theorem i32_nonneg_hcast_usize_val (w : BitVec 32) (hmsb : !w.msb = true) :
    (IScalar.hcast .Usize (⟨w⟩ : I32)).val = w.toNat := by
  have hmsb_f : w.msb = false := by simpa using hmsb
  have hlt31 : w.toNat < 2 ^ 31 := by
    have h1 := BitVec.msb_eq_decide w
    rw [hmsb_f] at h1
    have h2 := of_decide_eq_false h1.symm
    omega
  have htoInt : w.toInt = Int.ofNat w.toNat := by
    rw [BitVec.toInt_eq_toNat_cond, ite_eq_left_of_eq_true _ _ (eq_true (by omega))]; rfl
  change (BitVec.signExtend System.Platform.numBits w).toNat = _
  have hsext_toInt : (BitVec.signExtend System.Platform.numBits w).toInt = Int.ofNat w.toNat := by
    rw [BitVec.toInt_signExtend_of_le (by cases System.Platform.numBits_eq <;> omega), htoInt]
  have hsext_msb : (BitVec.signExtend System.Platform.numBits w).msb = false := by
    rcases System.Platform.numBits_eq with hnb | hnb
    · rw [hnb]; simpa using hmsb_f
    · rw [hnb, BitVec.msb_signExtend]; simp [hmsb_f]
  rw [BitVec.toInt_eq_msb_cond] at hsext_toInt
  simp only [hsext_msb, Bool.false_eq_true, ↓reduceIte] at hsext_toInt
  exact Int.ofNat.inj hsext_toInt

private theorem lddw_link_rewrite_post
    {pc i3 : Usize} {vp : ebpf_core.verifier.VerifiedEbpfProgram}
    (linkage : ebpf_core.program.ProgramLinkageInfo)
    {code code' : alloc.vec.Vec ebpf_core.api.EbpfInstruction}
    {step_out : Usize} {prog : Program} {curList : List Insn} {layout : HostLayout}
    {ei next_inst : ebpf_core.api.EbpfInstruction} {targetAddr : U64}
    (hdl : decodeVerifiedCodeList code.val = some curList)
    (hsize : curList.length = prog.size)
    (hlt_pc : pc.val < code.val.length)
    (hlt_next : pc.val + 1 < code.val.length)
    (hi3_val : i3.val = pc.val + 1)
    (hei_eq : ei = code.val[pc.val]'hlt_pc)
    (h18 : (ei.bv.setWidth 8 == 0x18#8) = true)
    (hcz : (next_inst.bv.setWidth 32 != 0#32) = false)
    (hnot_cont : curList[pc.val]? ≠ some .lddwCont)
    (hcont_elem : curList[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega) = .lddwCont)
    (h2val : (2#usize : Usize).val = 2)
    (hbranch : (do
      let i11 ← targetAddr >>> 32#i32
      let instruction ← ebpf_core.api.EbpfInstruction.set_src_reg ei 0#u8
      let instruction1 ← ebpf_core.api.EbpfInstruction.set_imm instruction (UScalar.hcast .I32 targetAddr)
      let next_instruction1 ← ebpf_core.api.EbpfInstruction.set_imm next_inst (UScalar.hcast .I32 i11)
      let (_, index_mut_back) ← alloc.vec.Vec.index_mut
        (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code pc
      let code1 := index_mut_back instruction1
      let (_, index_mut_back1) ← alloc.vec.Vec.index_mut
        (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code1 i3
      let code2 := index_mut_back1 next_instruction1
      ok ((core.result.Result.Ok 2#usize : core.result.Result Usize ebpf_core.error.LinkError), code2)) =
      .ok (.Ok step_out, code'))
    (hlink_pc : LinkedInsnMatches layout
      (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val)
      linkage.struct_mappings.val
      (prog[pc.val]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega))
      (.lddwImm ((ei.bv >>> 8) &&& 0xF#64).toNat targetAddr.bv))
    (hlink_next : LinkedInsnMatches layout
      (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val + 1)
      linkage.struct_mappings.val
      (prog[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega)) .lddwCont) :
    step_out.val = 2 ∧
    ∃ (curList' : List Insn) (hlen' : curList'.length = curList.length),
      decodeVerifiedCodeList code'.val = some curList' ∧
      (∀ k (hk : k < curList.length), k ≠ pc.val →
        curList'[k]'(by omega) = curList[k]'hk) ∧
      LinkedInsnMatches layout
        (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val)
        linkage.struct_mappings.val
        (prog[pc.val]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega))
        (curList'[pc.val]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega)) ∧
      LinkedInsnMatches layout
        (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val + 1)
        linkage.struct_mappings.val
        (prog[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega))
        (curList'[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega)) := by
  have hlen_cur := decodeVerifiedCodeList_length _ _ hdl
  obtain ⟨r1', r2', hrw, hr1_18, hr2_cz, hr1_src, hr1_dst, hval_bv⟩ :=
    ebpf_rewrite_lddw_bits ei next_inst targetAddr h18 hcz
  have hbranch_rw : (do
      let (instruction1, next_instruction1) ← (do
        let i11 ← targetAddr >>> 32#i32
        let instruction ← ebpf_core.api.EbpfInstruction.set_src_reg ei 0#u8
        let instruction1 ← ebpf_core.api.EbpfInstruction.set_imm instruction (UScalar.hcast .I32 targetAddr)
        let next_instruction1 ← ebpf_core.api.EbpfInstruction.set_imm next_inst (UScalar.hcast .I32 i11)
        ok (instruction1, next_instruction1))
      let (_, index_mut_back) ← alloc.vec.Vec.index_mut
        (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code pc
      let code1 := index_mut_back instruction1
      let (_, index_mut_back1) ← alloc.vec.Vec.index_mut
        (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code1 i3
      let code2 := index_mut_back1 next_instruction1
      ok ((core.result.Result.Ok 2#usize : core.result.Result Usize ebpf_core.error.LinkError), code2)) =
      .ok (.Ok step_out, code') := by
    simpa [bind_assoc, do_bind_ok] using hbranch
  rw [hrw] at hbranch_rw
  simp only [do_bind_ok] at hbranch_rw
  rcases bind_eq_ok hbranch_rw with ⟨⟨_, back1⟩, hmut1, hbranch_rw⟩
  rcases bind_eq_ok hbranch_rw with ⟨⟨_, back2⟩, hmut2, hbranch_rw⟩
  rcases Prod.mk.inj (ok_inj hbranch_rw) with ⟨hstep, hcode'_eq⟩
  cases core.result.Result.Ok.inj hstep
  obtain ⟨_, _, hset1'⟩ := vec_index_mut_usize_ok hmut1
  obtain ⟨_, _, hset2'⟩ := vec_index_mut_usize_ok hmut2
  have hset1 : ∀ u, (back1 u).val = code.val.set pc.val u := fun u => (hset1' u).1
  have hset2 : ∀ u, (back2 u).val = (back1 r1').val.set i3.val u := fun u => (hset2' u).1
  have hcode'_val : code'.val = (code.val.set pc.val r1').set (pc.val + 1) r2' := by
    rw [← hcode'_eq, hset2, hset1, hi3_val]
  let dst := ((ei.bv >>> 8) &&& 0xF#64).toNat
  let insn' := Insn.lddwImm dst targetAddr.bv
  have hdl' := decodeVerifiedCodeList_set_lddw_pair code.val curList pc.val r1' r2' insn'
    hdl hlt_pc hlt_next (hei_eq ▸ h18) hnot_cont hr1_18 hr2_cz hr1_src
    (congrArg₂ Insn.lddwImm hr1_dst.symm hval_bv.symm)
  refine ⟨h2val, curList.set pc.val insn', List.length_set, hcode'_val ▸ hdl', ?_, ?_, ?_⟩
  · intro k hk hne
    exact List.getElem_set_ne (Ne.symm hne) (by simpa using hk)
  · rw [List.getElem_set_self]
    exact hlink_pc
  · rw [List.getElem_set_ne (by omega), hcont_elem]
    exact hlink_next

private theorem lddw_link_branch_spec
    {pc i3 : Usize} {vp : ebpf_core.verifier.VerifiedEbpfProgram}
    {linkage : ebpf_core.program.ProgramLinkageInfo}
    {code code' : alloc.vec.Vec ebpf_core.api.EbpfInstruction}
    {step_out : Usize} {prog : Program} {curList : List Insn} {layout : HostLayout}
    {ei next_inst : ebpf_core.api.EbpfInstruction}
    (hdl : decodeVerifiedCodeList code.val = some curList)
    (hsize : curList.length = prog.size)
    (hlt_pc : pc.val < code.val.length)
    (hlt_next : pc.val + 1 < code.val.length)
    (hi3_val : i3.val = pc.val + 1)
    (hei_eq : ei = code.val[pc.val]'hlt_pc)
    (_hnext_eq : next_inst = code.val[pc.val + 1]'hlt_next)
    (h18 : (ei.bv.setWidth 8 == 0x18#8) = true)
    (hcz : (next_inst.bv.setWidth 32 != 0#32) = false)
    (hnot_cont : curList[pc.val]? ≠ some .lddwCont)
    (hmatch_pc : PreLinkStructInsnMatches
      (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val)
      linkage.struct_mappings.val
      (prog[pc.val]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega))
      (curList[pc.val]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega)))
    (hmatch_next : PreLinkStructInsnMatches
      (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val + 1)
      linkage.struct_mappings.val
      (prog[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega))
      (curList[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega)))
    (hdec_at :
      let w1 := ei.bv
      let w2 := next_inst.bv
      let dst := ((w1 >>> 8) &&& 0xF#64).toNat
      let srcReg := ((w1 >>> 12) &&& 0xF#64).toNat
      let imm32 := (w1 >>> 32).setWidth 32
      let nextImm32 := (w2 >>> 32).setWidth 32
      (srcReg = 0 ∧ curList[pc.val]? = some (.lddwImm dst
        (imm32.zeroExtend 64 ||| ((nextImm32.zeroExtend 64) <<< 32)))) ∨
      (srcReg = 5 ∧ !imm32.msb = true ∧ curList[pc.val]? = some (.lddwMap dst imm32.toNat)) ∨
      (srcReg = 6 ∧ !imm32.msb = true ∧ !nextImm32.msb = true ∧
        curList[pc.val]? = some (.lddwMapValue dst imm32.toNat (nextImm32.zeroExtend 64))))
    (hcont_next : curList[pc.val + 1]? = some .lddwCont)
    (hlayout : LinkageConformsLayout linkage layout)
    (hbranch : (do
      let src_reg ← ebpf_core.api.EbpfInstruction.src_reg ei
      match src_reg with
      | 0#uscalar => ok (core.result.Result.Ok 2#usize, code)
      | 5#uscalar | 6#uscalar =>
        let imm ← ebpf_core.api.EbpfInstruction.imm ei
        if imm < 0#i32 then
          ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
            (ebpf_core.error.MapLinkageError.NegativeMapIndex imm pc)), code)
        else
          let map_index ← lift (IScalar.hcast .Usize imm)
          let i9 := alloc.vec.Vec.len vp.maps
          if map_index >= i9 then
            ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
              (ebpf_core.error.MapLinkageError.InvalidMapIndex map_index)), code)
          else
            let i10 := alloc.vec.Vec.len linkage.maps
            if map_index >= i10 then
              ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
                (ebpf_core.error.MapLinkageError.InvalidMapIndex map_index)), code)
            else
              let schema ← alloc.vec.Vec.index
                (core.slice.index.SliceIndexUsizeSlice ebpf_core.maps.MapSchema) vp.maps map_index
              let map ← alloc.vec.Vec.index
                (core.slice.index.SliceIndexUsizeSlice ebpf_core.program.MapLinkage) linkage.maps map_index
              if src_reg = ebpf_core.api.BPF_PSEUDO_MAP_IDX then
                let i11 ← map.map_addr >>> 32#i32
                let high ← lift (UScalar.hcast .I32 i11)
                let low ← lift (UScalar.hcast .I32 map.map_addr)
                let instruction ← ebpf_core.api.EbpfInstruction.set_src_reg ei 0#u8
                let instruction1 ← ebpf_core.api.EbpfInstruction.set_imm instruction low
                let next_instruction1 ← ebpf_core.api.EbpfInstruction.set_imm next_inst high
                let (_, index_mut_back) ← alloc.vec.Vec.index_mut
                  (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code pc
                let code1 := index_mut_back instruction1
                let (_, index_mut_back1) ← alloc.vec.Vec.index_mut
                  (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code1 i3
                let code2 := index_mut_back1 next_instruction1
                ok (core.result.Result.Ok 2#usize, code2)
              else
                if schema.map_type != ebpf_core.api.BPF_MAP_TYPE_ARRAY then
                  ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
                    (ebpf_core.error.MapLinkageError.MapValueRequiresNonEmptyArray map_index)), code)
                else if schema.max_entries = 0#u32 then
                  ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
                    (ebpf_core.error.MapLinkageError.MapValueRequiresNonEmptyArray map_index)), code)
                else
                  let next_imm ← ebpf_core.api.EbpfInstruction.imm next_inst
                  if next_imm < 0#i32 then
                    ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
                      (ebpf_core.error.MapLinkageError.InvalidMapValueOffset next_imm map_index)), code)
                  else
                    let i11 ← lift (IScalar.hcast .U32 next_imm)
                    if i11 >= schema.value_size then
                      ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
                        (ebpf_core.error.MapLinkageError.InvalidMapValueOffset next_imm map_index)), code)
                    else
                      let offset ← lift (IScalar.hcast .U32 next_imm)
                      match map.data_addr with
                      | none =>
                        ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
                          (ebpf_core.error.MapLinkageError.MissingMapDataAddr map_index)), code)
                      | some base_ptr =>
                        let i12 ← lift (UScalar.cast .U64 offset)
                        let o ← lift (U64.checked_add base_ptr i12)
                        match o with
                        | none =>
                          ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidMapLinkage
                            ebpf_core.error.MapLinkageError.MapValueOffsetOverflow), code)
                        | some addr =>
                          let i13 ← addr >>> 32#i32
                          let high ← lift (UScalar.hcast .I32 i13)
                          let low ← lift (UScalar.hcast .I32 addr)
                          let instruction ← ebpf_core.api.EbpfInstruction.set_src_reg ei 0#u8
                          let instruction1 ← ebpf_core.api.EbpfInstruction.set_imm instruction low
                          let next_instruction1 ← ebpf_core.api.EbpfInstruction.set_imm next_inst high
                          let (_, index_mut_back) ← alloc.vec.Vec.index_mut
                            (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code pc
                          let code1 := index_mut_back instruction1
                          let (_, index_mut_back1) ← alloc.vec.Vec.index_mut
                            (core.slice.index.SliceIndexUsizeSlice ebpf_core.api.EbpfInstruction) code1 i3
                          let code2 := index_mut_back1 next_instruction1
                          ok (core.result.Result.Ok 2#usize, code2)
      | _ =>
        ok (core.result.Result.Err (ebpf_core.error.LinkError.InvalidProgram
          (ebpf_core.error.ProgramLinkError.UnsupportedLddwSrcReg src_reg)), code)) =
      .ok (.Ok step_out, code')) :
    step_out.val = 2 ∧
    ∃ (curList' : List Insn) (hlen' : curList'.length = curList.length),
      decodeVerifiedCodeList code'.val = some curList' ∧
      (∀ k (hk : k < curList.length), k ≠ pc.val →
        curList'[k]'(by omega) = curList[k]'hk) ∧
      LinkedInsnMatches layout
        (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val)
        linkage.struct_mappings.val
        (prog[pc.val]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega))
        (curList'[pc.val]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega)) ∧
      LinkedInsnMatches layout
        (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val + 1)
        linkage.struct_mappings.val
        (prog[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega))
        (curList'[pc.val + 1]'(by have := decodeVerifiedCodeList_length _ _ hdl; omega)) := by
  have hlen_cur := decodeVerifiedCodeList_length _ _ hdl
  have hsrc_ok : ebpf_core.api.EbpfInstruction.src_reg ei =
      .ok (UScalar.cast .U8 (⟨(ei.bv &&& 61440#64) >>> 12⟩ : U64)) := by
    unfold ebpf_core.api.EbpfInstruction.src_reg lift
    simp only [bind_ok]
    have hshr : (ei &&& 61440#u64) >>> 12#i32 = .ok (⟨(ei.bv &&& 61440#64) >>> 12⟩ : U64) := by
      change UScalar.shiftRight_IScalar (ei &&& 61440#u64) 12#i32 = _
      simp only [UScalar.shiftRight_IScalar, show (12#i32).val ≥ 0 by decide, ↓reduceIte,
        UScalar.shiftRight, UScalarTy.numBits, show (12#i32).toNat < 64 by decide]
      apply congrArg ok
      apply congrArg UScalar.mk
      have h12 : (12#i32).toNat = 12 := by decide
      rw [h12]; rfl
    rw [hshr]
    simp only [bind_ok]
  have himm_ok : ∀ (x : ebpf_core.api.EbpfInstruction),
      ebpf_core.api.EbpfInstruction.imm x = .ok ⟨(x.bv >>> 32).setWidth 32⟩ := by
    intro x
    unfold ebpf_core.api.EbpfInstruction.imm lift
    have hshr : (x >>> 32#i32 : Result U64) = .ok ⟨x.bv >>> 32⟩ := by
      change UScalar.shiftRight_IScalar x 32#i32 = _
      simp only [UScalar.shiftRight_IScalar, show (32#i32).val ≥ 0 by decide, ↓reduceIte,
        UScalar.shiftRight, UScalarTy.numBits, show (32#i32).toNat < 64 by decide]
      apply congrArg ok
      apply congrArg UScalar.mk
      have h32 : (32#i32).toNat = 32 := by decide
      rw [h32]; rfl
    rw [hshr]
    simp only [bind_ok]
    rfl
  rcases bind_eq_ok hbranch with ⟨src_reg, hsr_bind, hbranch⟩
  rw [hsrc_ok] at hsr_bind
  cases ok_inj hsr_bind
  have hsrc_bv_eq : ((ei.bv &&& 61440#64) >>> 12) = ((ei.bv >>> 12) &&& 15#64) := by
    generalize ei.bv = ebv; bv_decide
  have hsrc_val : (UScalar.cast .U8 (⟨(ei.bv &&& 61440#64) >>> 12⟩ : U64)).val =
      ((ei.bv >>> 12) &&& 0xF#64).toNat := by
    change (BitVec.setWidth 8 ((ei.bv &&& 61440#64) >>> 12)).toNat = ((ei.bv >>> 12) &&& 0xF#64).toNat
    rw [hsrc_bv_eq, BitVec.toNat_setWidth]
    have hlt256 : ((ei.bv >>> 12) &&& 15#64).toNat < 256 := by
      have h16 : ((ei.bv >>> 12) &&& 15#64).toNat < 16 := by
        have : ((ei.bv >>> 12) &&& 15#64) ≤ 15#64 := by generalize ei.bv = ebv; bv_decide
        rw [BitVec.le_def] at this; simpa using Nat.lt_succ_of_le this
      omega
    exact Nat.mod_eq_of_lt hlt256
  have h2val : (2#usize : Usize).val = 2 := by
    cases System.Platform.numBits_eq with
    | inl h => simp [UScalar.val, UScalarTy.Usize_numBits_eq, h]
    | inr h => simp [UScalar.val, UScalarTy.Usize_numBits_eq, h]
  have hpc_lt_cur : pc.val < curList.length := by omega
  have hpc1_lt_cur : pc.val + 1 < curList.length := by omega
  have hcont_elem : curList[pc.val + 1]'hpc1_lt_cur = .lddwCont := by
    rw [List.getElem?_eq_getElem hpc1_lt_cur] at hcont_next
    exact Option.some.inj hcont_next
  have hnext_sa_prog :
      (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val + 1) = none ∧
      prog[pc.val + 1]'(by omega) = .lddwCont := by
    rw [hcont_elem] at hmatch_next
    cases hp1 : prog[pc.val + 1]'(by omega) <;> rw [hp1] at hmatch_next <;>
      simp only [PreLinkStructInsnMatches] at hmatch_next
    all_goals first
      | exact ⟨hmatch_next.1, rfl⟩
      | exact False.elim (by cases hmatch_next.2)
  rcases hdec_at with ⟨hs0, hcur0⟩ | ⟨hs5, hmsb5, hcur5⟩ | ⟨hs6, hmsb6, hnmsb6, hcur6⟩
  · -- src_reg = 0
    have hsr : UScalar.cast .U8 (⟨(ei.bv &&& 61440#64) >>> 12⟩ : U64) = (0#uscalar : U8) :=
      UScalar.eq_of_val_eq (by rw [hsrc_val, hs0]; rfl)
    rw [hsr] at hbranch
    split at hbranch
    · rcases Prod.mk.inj (ok_inj hbranch) with ⟨hstep, rfl⟩
      cases core.result.Result.Ok.inj hstep
      rw [List.getElem?_eq_getElem hpc_lt_cur] at hcur0
      have hcur_eq := Option.some.inj hcur0
      have hpc_sa_prog :
          (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val) = none ∧
          prog[pc.val]'(by omega) = curList[pc.val]'hpc_lt_cur := by
        rw [hcur_eq] at hmatch_pc ⊢
        cases hp0 : prog[pc.val]'(by omega) <;> rw [hp0] at hmatch_pc <;>
          simp only [PreLinkStructInsnMatches] at hmatch_pc <;> exact hmatch_pc
      refine ⟨h2val, curList, rfl, hdl, fun k hk _ => rfl, ?_, ?_⟩
      · rw [hpc_sa_prog.2, hcur_eq]
        exact ⟨hpc_sa_prog.1, rfl⟩
      · rw [hnext_sa_prog.2, hcont_elem]
        exact ⟨hnext_sa_prog.1, rfl⟩
    · contradiction
    · contradiction
    · cases (Prod.mk.inj (ok_inj hbranch)).1
  · -- src_reg = 5 (`lddwMap`)
    have hsr : UScalar.cast .U8 (⟨(ei.bv &&& 61440#64) >>> 12⟩ : U64) = (5#uscalar : U8) :=
      UScalar.eq_of_val_eq (by rw [hsrc_val, hs5]; rfl)
    rw [hsr] at hbranch
    split at hbranch
    · contradiction
    · rw [himm_ok ei] at hbranch
      simp only [do_bind_ok] at hbranch
      split at hbranch
      · cases (Prod.mk.inj (ok_inj hbranch)).1
      · simp only [lift, do_bind_ok] at hbranch
        split at hbranch
        · cases (Prod.mk.inj (ok_inj hbranch)).1
        · split at hbranch
          · cases (Prod.mk.inj (ok_inj hbranch)).1
          · rcases bind_eq_ok hbranch with ⟨schema, _, hbranch⟩
            rcases bind_eq_ok hbranch with ⟨map, hmap_idx, hbranch⟩
            obtain ⟨hlt_lm, hmap_get⟩ := vec_index_usize_ok hmap_idx
            have hmap_eq : map = linkage.maps.val[(IScalar.hcast .Usize (⟨(ei.bv >>> 32).setWidth 32⟩ : I32)).val]'hlt_lm :=
              Option.some.inj (hmap_get ▸ List.getElem?_eq_getElem hlt_lm)
            have h5eq : ((5#uscalar : U8) = ebpf_core.api.BPF_PSEUDO_MAP_IDX) := by
              unfold ebpf_core.api.BPF_PSEUDO_MAP_IDX; decide
            simp only [h5eq, ↓reduceIte] at hbranch
            rw [List.getElem?_eq_getElem hpc_lt_cur] at hcur5
            have hcur_eq := Option.some.inj hcur5
            have hpc_sa_prog :
                (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val) = none ∧
                prog[pc.val]'(by omega) = curList[pc.val]'hpc_lt_cur := by
              rw [hcur_eq] at hmatch_pc ⊢
              cases hp0 : prog[pc.val]'(by omega) <;> rw [hp0] at hmatch_pc <;>
                simp only [PreLinkStructInsnMatches] at hmatch_pc <;> exact hmatch_pc
            have hmidx_val := i32_nonneg_hcast_usize_val ((ei.bv >>> 32).setWidth 32) hmsb5
            have hmap_addr_eq : map.map_addr.bv = layout.mapAddr ((ei.bv >>> 32).setWidth 32).toNat := by
              have hlc := (hlayout _ hlt_lm).1
              rw [← hmap_eq, hmidx_val] at hlc
              exact hlc
            exact lddw_link_rewrite_post linkage hdl hsize hlt_pc hlt_next hi3_val hei_eq h18 hcz
              hnot_cont hcont_elem h2val (by simpa [bind_assoc, do_bind_ok, lift] using hbranch)
              (by rw [hpc_sa_prog.2, hcur_eq]; exact ⟨hpc_sa_prog.1, rfl, hmap_addr_eq⟩)
              (by rw [hnext_sa_prog.2]; exact ⟨hnext_sa_prog.1, rfl⟩)
    · contradiction
    · cases (Prod.mk.inj (ok_inj hbranch)).1
  · -- src_reg = 6 (`lddwMapValue`)
    have hsr : UScalar.cast .U8 (⟨(ei.bv &&& 61440#64) >>> 12⟩ : U64) = (6#uscalar : U8) :=
      UScalar.eq_of_val_eq (by rw [hsrc_val, hs6]; rfl)
    rw [hsr] at hbranch
    split at hbranch
    · contradiction
    · contradiction
    · rw [himm_ok ei] at hbranch
      simp only [do_bind_ok] at hbranch
      split at hbranch
      · cases (Prod.mk.inj (ok_inj hbranch)).1
      · simp only [lift, do_bind_ok] at hbranch
        split at hbranch
        · cases (Prod.mk.inj (ok_inj hbranch)).1
        · split at hbranch
          · cases (Prod.mk.inj (ok_inj hbranch)).1
          · rcases bind_eq_ok hbranch with ⟨schema, _, hbranch⟩
            rcases bind_eq_ok hbranch with ⟨map, hmap_idx, hbranch⟩
            obtain ⟨hlt_lm, hmap_get⟩ := vec_index_usize_ok hmap_idx
            have hmap_eq : map = linkage.maps.val[(IScalar.hcast .Usize (⟨(ei.bv >>> 32).setWidth 32⟩ : I32)).val]'hlt_lm :=
              Option.some.inj (hmap_get ▸ List.getElem?_eq_getElem hlt_lm)
            have h6ne : ¬ ((6#uscalar : U8) = ebpf_core.api.BPF_PSEUDO_MAP_IDX) := by
              unfold ebpf_core.api.BPF_PSEUDO_MAP_IDX; decide
            simp only [h6ne, ↓reduceIte] at hbranch
            split at hbranch
            · cases (Prod.mk.inj (ok_inj hbranch)).1
            · split at hbranch
              · cases (Prod.mk.inj (ok_inj hbranch)).1
              · rw [himm_ok next_inst] at hbranch
                simp only [do_bind_ok] at hbranch
                split at hbranch
                · cases (Prod.mk.inj (ok_inj hbranch)).1
                · split at hbranch
                  · cases (Prod.mk.inj (ok_inj hbranch)).1
                  · cases hda : map.data_addr <;> rw [hda] at hbranch
                    · cases (Prod.mk.inj (ok_inj hbranch)).1
                    · rename_i base_ptr
                      dsimp only at hbranch
                      let offset : U32 := IScalar.hcast .U32 (⟨(next_inst.bv >>> 32).setWidth 32⟩ : I32)
                      cases hchk : U64.checked_add base_ptr (UScalar.cast .U64 offset) <;>
                        rw [hchk] at hbranch
                      · cases (Prod.mk.inj (ok_inj hbranch)).1
                      · rename_i addr
                        dsimp only at hbranch
                        have haddr_bv : addr.bv = base_ptr.bv + ((next_inst.bv >>> 32).setWidth 32).zeroExtend 64 := by
                          have hs := U64.checked_add_bv_spec base_ptr (UScalar.cast .U64 offset)
                          rw [hchk] at hs
                          have hoff_bv : (UScalar.cast .U64 offset).bv = ((next_inst.bv >>> 32).setWidth 32).zeroExtend 64 := by
                            change BitVec.zeroExtend 64 (BitVec.signExtend 32 ((next_inst.bv >>> 32).setWidth 32)) = _
                            rw [BitVec.signExtend_eq]
                          exact hs.2.2.trans (congrArg (base_ptr.bv + ·) hoff_bv)
                        rw [List.getElem?_eq_getElem hpc_lt_cur] at hcur6
                        have hcur_eq := Option.some.inj hcur6
                        have hpc_sa_prog :
                            (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == pc.val) = none ∧
                            prog[pc.val]'(by omega) = curList[pc.val]'hpc_lt_cur := by
                          rw [hcur_eq] at hmatch_pc ⊢
                          cases hp0 : prog[pc.val]'(by omega) <;> rw [hp0] at hmatch_pc <;>
                            simp only [PreLinkStructInsnMatches] at hmatch_pc <;> exact hmatch_pc
                        have hmidx_val := i32_nonneg_hcast_usize_val ((ei.bv >>> 32).setWidth 32) hmsb6
                        have hbase_eq : base_ptr.bv = layout.mapDataAddr ((ei.bv >>> 32).setWidth 32).toNat := by
                          have hlc := (hlayout _ hlt_lm).2 base_ptr (hmap_eq ▸ hda)
                          rw [hmidx_val] at hlc
                          exact hlc
                        exact lddw_link_rewrite_post linkage hdl hsize hlt_pc hlt_next hi3_val hei_eq h18 hcz
                          hnot_cont hcont_elem h2val (by simpa [bind_assoc, do_bind_ok, lift] using hbranch)
                          (by rw [hpc_sa_prog.2, hcur_eq]; exact ⟨hpc_sa_prog.1, rfl, haddr_bv.trans (congrArg (· + _) hbase_eq)⟩)
                          (by rw [hnext_sa_prog.2]; exact ⟨hnext_sa_prog.1, rfl⟩)
    · cases (Prod.mk.inj (ok_inj hbranch)).1

private theorem link_single_instruction_matches
    {pc step_out : Usize}
    {vp : ebpf_core.verifier.VerifiedEbpfProgram}
    {linkage : ebpf_core.program.ProgramLinkageInfo}
    {has_packet_load_fn : Bool}
    {code code' : alloc.vec.Vec ebpf_core.api.EbpfInstruction}
    {prog : Program} {curList : List Insn} {layout : HostLayout}
    (hdl : decodeVerifiedCodeList code.val = some curList)
    (hsize : curList.length = prog.size)
    (hlt_pc : pc.val < code.val.length)
    (hnot_cont : curList[pc.val]? ≠ some .lddwCont)
    (hbefore : ∀ k (hk1 : k < prog.size) (hk2 : k < curList.length), k < pc.val →
      LinkedInsnMatches layout
        (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == k)
        linkage.struct_mappings.val (prog[k]'hk1) (curList[k]'hk2))
    (hafter : ∀ k (hk1 : k < prog.size) (hk2 : k < curList.length), pc.val ≤ k →
      PreLinkStructInsnMatches
        (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == k)
        linkage.struct_mappings.val (prog[k]'hk1) (curList[k]'hk2))
    (hlayout : LinkageConformsLayout linkage layout)
    (hsingle : ebpf_core.program.link_single_instruction pc vp linkage has_packet_load_fn code =
      .ok (.Ok step_out, code')) :
    pc.val + step_out.val ≤ code.val.length ∧
    ∃ curList',
      decodeVerifiedCodeList code'.val = some curList' ∧
      curList'.length = prog.size ∧
      (pc.val + step_out.val < code'.val.length → curList'[pc.val + step_out.val]? ≠ some .lddwCont) ∧
      (∀ k (hk1 : k < prog.size) (hk2 : k < curList'.length), k < pc.val + step_out.val →
        LinkedInsnMatches layout
          (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == k)
          linkage.struct_mappings.val (prog[k]'hk1) (curList'[k]'hk2)) ∧
      (∀ k (hk1 : k < prog.size) (hk2 : k < curList'.length), pc.val + step_out.val ≤ k →
        PreLinkStructInsnMatches
          (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == k)
          linkage.struct_mappings.val (prog[k]'hk1) (curList'[k]'hk2)) := by
  have hlen_cur := decodeVerifiedCodeList_length _ _ hdl
  have h1val : (1#usize : Usize).val = 1 := by
    cases System.Platform.numBits_eq with
    | inl h => simp [UScalar.val, UScalarTy.Usize_numBits_eq, h]
    | inr h => simp [UScalar.val, UScalarTy.Usize_numBits_eq, h]
  have hlddw_eq : ebpf_core.api.BPF_LDDW = 24#u8 := by
    unfold ebpf_core.api.BPF_LDDW ebpf_core.api.BPF_LD ebpf_core.api.BPF_DW; decide
  unfold ebpf_core.program.link_single_instruction at hsingle
  rcases bind_eq_ok hsingle with ⟨ei, hei_idx, hsingle⟩
  obtain ⟨_, hei_get⟩ := vec_index_usize_ok hei_idx
  have hei_eq : ei = code.val[pc.val]'hlt_pc := Option.some.inj (hei_get ▸ List.getElem?_eq_getElem hlt_pc)
  rcases bind_eq_ok hsingle with ⟨opcode, hop_eq, hsingle⟩
  have hop_bv : opcode.bv = ei.bv.setWidth 8 := by
    unfold ebpf_core.api.EbpfInstruction.code at hop_eq
    cases ok_inj hop_eq; rfl
  have hat := decodeVerifiedCodeList_at_noncont code.val curList pc.val hdl hlt_pc hnot_cont
  have hclose_step1 : ∀ (hnot18 : (ei.bv.setWidth 8 == 0x18#8) = false),
      step_out = 1#usize → code' = code →
      pc.val + step_out.val ≤ code.val.length ∧
      ∃ curList',
        decodeVerifiedCodeList code'.val = some curList' ∧
        curList'.length = prog.size ∧
        (pc.val + step_out.val < code'.val.length → curList'[pc.val + step_out.val]? ≠ some .lddwCont) ∧
        (∀ k (hk1 : k < prog.size) (hk2 : k < curList'.length), k < pc.val + step_out.val →
          LinkedInsnMatches layout
            (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == k)
            linkage.struct_mappings.val (prog[k]'hk1) (curList'[k]'hk2)) ∧
        (∀ k (hk1 : k < prog.size) (hk2 : k < curList'.length), pc.val + step_out.val ≤ k →
          PreLinkStructInsnMatches
            (vp.struct_access_instructions.val.find? fun sa => sa.pc.val == k)
            linkage.struct_mappings.val (prog[k]'hk1) (curList'[k]'hk2)) := by
    intro hnot18 hs_eq hc_eq
    subst hs_eq; subst hc_eq
    rcases hat with ⟨_, hds, hnext_nc⟩ | ⟨h18_c, _⟩
    · rw [List.getElem?_eq_getElem (by omega)] at hds
      have hprops := decodeSingleInsn_props _ _ hds
      have hnot_map : ∀ d idx, curList[pc.val]'(by omega) ≠ .lddwMap d idx := hprops.2.1
      have hnot_mapv : ∀ d idx off, curList[pc.val]'(by omega) ≠ .lddwMapValue d idx off := hprops.2.2.1
      refine ⟨by omega, curList, hdl, hsize, fun hlt1 => hnext_nc (by omega), ?_, ?_⟩
      · intro k hk1 hk2 hlt_k
        by_cases hkeq : k = pc.val
        · subst hkeq
          exact PreLinkStructInsnMatches_to_Linked (hafter pc.val hk1 hk2 (Nat.le_refl _))
            hnot_map hnot_mapv
        · exact hbefore k hk1 hk2 (by omega)
      · intro k hk1 hk2 hge_k
        exact hafter k hk1 hk2 (by omega)
    · rw [← hei_eq] at h18_c; rw [h18_c] at hnot18; cases hnot18
  rw [lift, bind_ok] at hsingle
  by_cases hcall : opcode = (ebpf_core.api.BPF_JMP ||| ebpf_core.api.BPF_CALL)
  · rw [ite_eq_left_of_eq_true _ _ (eq_true hcall)] at hsingle
    rcases bind_eq_ok hsingle with ⟨sr, _, hsingle⟩
    split at hsingle
    · cases (Prod.mk.inj (ok_inj hsingle)).1
    · rcases bind_eq_ok hsingle with ⟨_, _, hsingle⟩
      rw [lift, bind_ok] at hsingle
      rcases bind_eq_ok hsingle with ⟨b, _, hsingle⟩
      cases b <;> simp only [Bool.false_eq_true, ↓reduceIte] at hsingle
      · cases (Prod.mk.inj (ok_inj hsingle)).1
      · rcases Prod.mk.inj (ok_inj hsingle) with ⟨hs, rfl⟩
        cases core.result.Result.Ok.inj hs
        have hnot18 : (ei.bv.setWidth 8 == 0x18#8) = false := by
          rw [← hop_bv, hcall]
          unfold ebpf_core.api.BPF_JMP ebpf_core.api.BPF_CALL; decide
        exact hclose_step1 hnot18 rfl rfl
  · rw [ite_eq_right_of_eq_false _ _ (eq_false hcall), lift, bind_ok] at hsingle
    by_cases hlddw : opcode = ebpf_core.api.BPF_LDDW
    · have hcls : (opcode &&& ebpf_core.api.BPF_CLS_MASK) = ebpf_core.api.BPF_LD := by
        rw [hlddw, hlddw_eq]
        unfold ebpf_core.api.BPF_CLS_MASK ebpf_core.api.BPF_LD ebpf_core.api.BPF_LDX
          ebpf_core.api.BPF_ST ebpf_core.api.BPF_STX ebpf_core.api.BPF_ALU
          ebpf_core.api.BPF_JMP ebpf_core.api.BPF_JMP32 ebpf_core.api.BPF_ALU64; decide
      have hnabs : ¬ ((opcode &&& 224#u8) = ebpf_core.api.BPF_ABS) := by
        rw [hlddw, hlddw_eq]
        unfold ebpf_core.api.BPF_ABS; decide
      have hnind : ¬ ((opcode &&& 224#u8) = ebpf_core.api.BPF_IND) := by
        rw [hlddw, hlddw_eq]
        unfold ebpf_core.api.BPF_IND; decide
      rw [ite_eq_left_of_eq_true _ _ (eq_true hcls), lift, bind_ok] at hsingle
      rw [ite_eq_right_of_eq_false _ _ (eq_false hnabs), bind_ok] at hsingle
      rw [ite_eq_right_of_eq_false _ _ (eq_false hnind)] at hsingle
      rw [ite_eq_left_of_eq_true _ _ (eq_true hlddw)] at hsingle
      rcases bind_eq_ok hsingle with ⟨i3, hi3, hsingle⟩
      have hi3_val := usize_add_one_ok_val hi3
      by_cases hge_i3 : i3 ≥ alloc.vec.Vec.len code
      · rw [ite_eq_left_of_eq_true _ _ (eq_true hge_i3)] at hsingle
        cases (Prod.mk.inj (ok_inj hsingle)).1
      · rw [ite_eq_right_of_eq_false _ _ (eq_false hge_i3)] at hsingle
        rcases bind_eq_ok hsingle with ⟨next_inst, hnext_idx, hsingle⟩
        obtain ⟨hlt_next', hnext_get⟩ := vec_index_usize_ok hnext_idx
        have hnext_eq : next_inst = code.val[i3.val]'hlt_next' := Option.some.inj (hnext_get ▸ List.getElem?_eq_getElem hlt_next')
        have hlt_next : pc.val + 1 < code.val.length := by
          have : ¬ (code.val.length ≤ i3.val) := hge_i3
          omega
        have hnext_eq' : next_inst = code.val[pc.val + 1]'hlt_next := by
          simpa [hi3_val] using hnext_eq
        rcases bind_eq_ok hsingle with ⟨i5, _, hsingle⟩
        by_cases h5ne : (i5 != 0#u8) = true
        · rw [ite_eq_left_of_eq_true _ _ (eq_true h5ne)] at hsingle; cases (Prod.mk.inj (ok_inj hsingle)).1
        · rw [ite_eq_right_of_eq_false _ _ (eq_false h5ne)] at hsingle
          rcases bind_eq_ok hsingle with ⟨i6, _, hsingle⟩
          by_cases h6ne : (i6 != 0#i16) = true
          · rw [ite_eq_left_of_eq_true _ _ (eq_true h6ne)] at hsingle; cases (Prod.mk.inj (ok_inj hsingle)).1
          · rw [ite_eq_right_of_eq_false _ _ (eq_false h6ne)] at hsingle
            rcases bind_eq_ok hsingle with ⟨i7, _, hsingle⟩
            by_cases h7ne : (i7 != 0#u8) = true
            · rw [ite_eq_left_of_eq_true _ _ (eq_true h7ne)] at hsingle; cases (Prod.mk.inj (ok_inj hsingle)).1
            · rw [ite_eq_right_of_eq_false _ _ (eq_false h7ne)] at hsingle
              rcases bind_eq_ok hsingle with ⟨i8, _, hsingle⟩
              by_cases h8ne : (i8 != 0#u8) = true
              · rw [ite_eq_left_of_eq_true _ _ (eq_true h8ne)] at hsingle; cases (Prod.mk.inj (ok_inj hsingle)).1
              · rw [ite_eq_right_of_eq_false _ _ (eq_false h8ne)] at hsingle
                have h18 : (ei.bv.setWidth 8 == 0x18#8) = true := by
                  rw [← hop_bv, hlddw, hlddw_eq]; decide
                rcases hat with ⟨h0, _⟩ | ⟨_, hlt2, hcz, hcont_n, hnc2, hdec_at⟩
                · rw [← hei_eq] at h0; rw [h18] at h0; cases h0
                · obtain ⟨hs2, curList', hlen', hdl', hother, hm_pc, hm_pc1⟩ :=
                    lddw_link_branch_spec hdl hsize hlt_pc hlt_next hi3_val hei_eq hnext_eq' h18
                      (hnext_eq' ▸ hcz) hnot_cont
                      (hafter pc.val (by omega) (by omega) (Nat.le_refl _))
                      (hafter (pc.val + 1) (by omega) (by omega) (by omega))
                      (by simpa [hei_eq, hnext_eq'] using hdec_at)
                      hcont_n hlayout hsingle
                  have hlen_c' := decodeVerifiedCodeList_length _ _ hdl'
                  refine ⟨by omega, curList', hdl', by omega, ?_, ?_, ?_⟩
                  · intro hlt2'
                    rw [hs2, List.getElem?_eq_getElem (by omega), hother (pc.val + 2) (by omega) (by omega),
                      ← List.getElem?_eq_getElem (by omega)]
                    exact hnc2 (by omega)
                  · intro k hk1 hk2 hlt_k
                    by_cases hk0 : k = pc.val
                    · subst hk0; exact hm_pc
                    · by_cases hk1_eq : k = pc.val + 1
                      · subst hk1_eq; exact hm_pc1
                      · rw [hother k (by omega) hk0]
                        exact hbefore k hk1 (by omega) (by omega)
                  · intro k hk1 hk2 hge_k
                    rw [hother k (by omega) (by omega)]
                    exact hafter k hk1 (by omega) (by omega)
    · have hnot18 : (ei.bv.setWidth 8 == 0x18#8) = false := by
        rw [← hop_bv]
        apply beq_eq_false_iff_ne.mpr
        intro hc
        have hlddw_bv : ebpf_core.api.BPF_LDDW.bv = 24#8 := by rw [hlddw_eq]; decide
        exact hlddw ((u8_eq_iff_bv _ _).mpr (hc.trans hlddw_bv.symm))
      by_cases hcls : (opcode &&& ebpf_core.api.BPF_CLS_MASK) = ebpf_core.api.BPF_LD
      · rw [ite_eq_left_of_eq_true _ _ (eq_true hcls), lift, bind_ok] at hsingle
        by_cases habs : (opcode &&& 224#u8) = ebpf_core.api.BPF_ABS
        · rw [ite_eq_left_of_eq_true _ _ (eq_true habs)] at hsingle
          cases has_packet_load_fn <;> simp only [Bool.false_eq_true, ↓reduceIte] at hsingle
          · cases (Prod.mk.inj (ok_inj hsingle)).1
          · rw [ite_eq_right_of_eq_false _ _ (eq_false hlddw)] at hsingle
            rcases Prod.mk.inj (ok_inj hsingle) with ⟨hs, rfl⟩
            cases core.result.Result.Ok.inj hs
            exact hclose_step1 hnot18 rfl rfl
        · rw [ite_eq_right_of_eq_false _ _ (eq_false habs), bind_ok] at hsingle
          by_cases hind : (opcode &&& 224#u8) = ebpf_core.api.BPF_IND
          · rw [ite_eq_left_of_eq_true _ _ (eq_true hind)] at hsingle
            cases has_packet_load_fn <;> simp only [Bool.false_eq_true, ↓reduceIte] at hsingle
            · cases (Prod.mk.inj (ok_inj hsingle)).1
            · rw [ite_eq_right_of_eq_false _ _ (eq_false hlddw)] at hsingle
              rcases Prod.mk.inj (ok_inj hsingle) with ⟨hs, rfl⟩
              cases core.result.Result.Ok.inj hs
              exact hclose_step1 hnot18 rfl rfl
          · rw [ite_eq_right_of_eq_false _ _ (eq_false hind), ite_eq_right_of_eq_false _ _ (eq_false hlddw)] at hsingle
            rcases Prod.mk.inj (ok_inj hsingle) with ⟨hs, rfl⟩
            cases core.result.Result.Ok.inj hs
            exact hclose_step1 hnot18 rfl rfl
      · rw [ite_eq_right_of_eq_false _ _ (eq_false hcls), ite_eq_right_of_eq_false _ _ (eq_false hlddw)] at hsingle
        rcases Prod.mk.inj (ok_inj hsingle) with ⟨hs, rfl⟩
        cases core.result.Result.Ok.inj hs
        exact hclose_step1 hnot18 rfl rfl

private theorem link_instructions_loop2_matches
    (v : alloc.vec.Vec ebpf_core.api.EbpfInstruction)
    (v1 : alloc.vec.Vec ebpf_core.verifier.Type)
    (v2 : alloc.vec.Vec ebpf_core.verifier.StructAccess)
    (v3 : alloc.vec.Vec ebpf_core.maps.MapSchema)
    (v4 : alloc.vec.Vec ebpf_core.program.StructFieldMapping)
    (v5 : alloc.vec.Vec ebpf_core.program.HelperLinkage)
    (v6 : alloc.vec.Vec ebpf_core.program.MapLinkage)
    (o : Option U64) (has_packet_load_fn : Bool)
    (prog : Program) (layout : HostLayout)
    (code code' : alloc.vec.Vec ebpf_core.api.EbpfInstruction) (pc : Usize)
    (hlayout : LinkageConformsLayout
      { struct_mappings := v4, helpers := v5, maps := v6, packet_load_fn_addr := o } layout)
    (hinit : pc.val ≤ code.val.length ∧
      ∃ curList,
        decodeVerifiedCodeList code.val = some curList ∧
        curList.length = prog.size ∧
        (pc.val < code.val.length → curList[pc.val]? ≠ some .lddwCont) ∧
        (∀ k (hk1 : k < prog.size) (hk2 : k < curList.length), k < pc.val →
          LinkedInsnMatches layout
            (v2.val.find? fun sa => sa.pc.val == k) v4.val
            (prog[k]'hk1) (curList[k]'hk2)) ∧
        (∀ k (hk1 : k < prog.size) (hk2 : k < curList.length), pc.val ≤ k →
          PreLinkStructInsnMatches
            (v2.val.find? fun sa => sa.pc.val == k) v4.val
            (prog[k]'hk1) (curList[k]'hk2)))
    (h : ebpf_core.program.link_instructions_loop2 v v1 v2 v3 v4 v5 v6 o has_packet_load_fn
      code none pc = .ok (code', none)) :
    LinkedCodeMatchesProg code'.val prog layout v2.val v4.val := by
  unfold ebpf_core.program.link_instructions_loop2 at h
  have hres := loop_ok_induct
    (fun (c, e, p) => ebpf_core.program.link_instructions_loop2.body
      v v1 v2 v3 v4 v5 v6 o has_packet_load_fn c e p)
    (fun (c, e, p) => e = none →
      p.val ≤ c.val.length ∧
      ∃ curList,
        decodeVerifiedCodeList c.val = some curList ∧
        curList.length = prog.size ∧
        (p.val < c.val.length → curList[p.val]? ≠ some .lddwCont) ∧
        (∀ k (hk1 : k < prog.size) (hk2 : k < curList.length), k < p.val →
          LinkedInsnMatches layout
            (v2.val.find? fun sa => sa.pc.val == k) v4.val
            (prog[k]'hk1) (curList[k]'hk2)) ∧
        (∀ k (hk1 : k < prog.size) (hk2 : k < curList.length), p.val ≤ k →
          PreLinkStructInsnMatches
            (v2.val.find? fun sa => sa.pc.val == k) v4.val
            (prog[k]'hk1) (curList[k]'hk2)))
    (fun (c, e) => e = none → LinkedCodeMatchesProg c.val prog layout v2.val v4.val)
    ?_ (code, none, pc) (code', none) (fun _ => hinit) h
  · exact hres rfl
  · rintro ⟨c, e, p⟩ hinv
    unfold ebpf_core.program.link_instructions_loop2.body
    dsimp only
    constructor
    · rintro ⟨c1, e1, p1⟩ hbody
      split at hbody
      · split at hbody
        · rename_i hlt he_none
          have he : e = none := by cases e <;> simp [core.option.Option.is_none] at he_none ⊢
          subst he
          rcases bind_eq_ok hbody with ⟨⟨r, c_next⟩, hsingle, hbody⟩
          cases r with
          | Ok step_out =>
            rcases bind_eq_ok hbody with ⟨p_next, hadd, hok⟩
            cases ok_inj hok
            intro _
            obtain ⟨_, curList, hdl, hsize, hnc, hbef, haft⟩ := hinv rfl
            have hlt_c : p.val < c.val.length := hlt
            obtain ⟨hstep_le, curList', hdl', hsize', hnc', hbef', haft'⟩ :=
              link_single_instruction_matches hdl hsize hlt_c (hnc hlt_c) hbef haft hlayout hsingle
            have hp_next_val : p1.val = p.val + step_out.val := by
              have ha := UScalar.add_equiv p step_out
              rw [hadd] at ha
              exact ha.2.1
            have hlen_eq : c1.val.length = c.val.length := by
              have h1 := decodeVerifiedCodeList_length _ _ hdl
              have h2 := decodeVerifiedCodeList_length _ _ hdl'
              omega
            dsimp only
            rw [hp_next_val]
            exact ⟨by omega, curList', hdl', hsize', hnc', hbef', haft'⟩
          | Err err =>
            cases ok_inj hbody
            intro hc; cases hc
        · cases ok_inj hbody
      · cases ok_inj hbody
    · rintro ⟨c1, e1⟩ hbody
      split at hbody
      · split at hbody
        · rcases bind_eq_ok hbody with ⟨⟨r, _⟩, _, hbody⟩
          cases r with
          | Ok _ => rcases bind_eq_ok hbody with ⟨_, _, hok⟩; cases ok_inj hok
          | Err _ => cases ok_inj hbody
        · cases ok_inj hbody
          intro he
          subst he
          rename_i hnone
          simp [core.option.Option.is_none] at hnone
      · rename_i hnlt
        cases ok_inj hbody
        intro he
        obtain ⟨hle, curList, hdl, hsize, _, hbef, _⟩ := hinv he
        have hp_eq : p.val = c.val.length := by
          have : ¬ (p.val < c.val.length) := hnlt
          omega
        have hclen := decodeVerifiedCodeList_length _ _ hdl
        refine ⟨curList.toArray, ?_, by simpa [List.size_toArray] using hsize, ?_⟩
        · unfold decodeVerifiedCode; rw [hdl]; rfl
        · intro k h1 h2
          simp only [List.getElem_toArray]
          exact hbef k h1 (by simpa [List.size_toArray] using h2) (by omega)

theorem link_instructions_matches_prog
    (verified : ebpf_core.verifier.VerifiedEbpfProgram)
    (linkage : ebpf_core.program.ProgramLinkageInfo)
    (linkedCode : alloc.vec.Vec ebpf_core.api.EbpfInstruction)
    (prog : Program) (layout : HostLayout)
    (h_dec : decodeVerifiedCode verified.code.val = some prog)
    (h_layout : LinkageConformsLayout linkage layout)
    (h_sa : StructAccessesWellFormed verified.struct_access_instructions.val prog)
    (h_link : ebpf_core.program.link_instructions verified linkage =
      .ok (.Ok linkedCode)) :
    LinkedCodeMatchesProg linkedCode.val prog layout
      verified.struct_access_instructions.val linkage.struct_mappings.val := by
  unfold ebpf_core.program.link_instructions at h_link
  try dsimp (config := { zetaHave := true }) only at h_link
  by_cases hneq : (linkage.maps.len != verified.maps.len) = true
  · simp [hneq] at h_link
  · simp only [hneq] at h_link
    try dsimp only at h_link
    rcases bind_eq_ok h_link with ⟨⟨o, has_pkt⟩, ho_eq, h_link⟩
    have ho_val : o = linkage.packet_load_fn_addr := by
      cases hp : linkage.packet_load_fn_addr <;> rw [hp] at ho_eq <;>
        exact (Prod.mk.inj (ok_inj ho_eq)).1.symm
    rcases bind_eq_ok h_link with ⟨code0, hloop0, h_link⟩
    have hcode0_eq : code0.val = verified.code.val :=
      link_instructions_loop0_eq verified.code (alloc.vec.Vec.new _) code0 0#usize
        (by simp [alloc.vec.Vec.new]) (Nat.zero_le _) hloop0
    rcases bind_eq_ok h_link with ⟨⟨code1, err1⟩, hloop1, h_link⟩
    cases err1 with
    | some _ => simp at h_link
    | none =>
      have h0_val : (0#usize : Usize).val = 0 := by
        cases System.Platform.numBits_eq with
        | inl h => simp [UScalar.val, UScalarTy.Usize_numBits_eq, h]
        | inr h => simp [UScalar.val, UScalarTy.Usize_numBits_eq, h]
      have hpre0 : (0#usize : Usize).val ≤ verified.struct_access_instructions.val.length ∧
          ∃ curProg, decodeVerifiedCode code0.val = some curProg ∧
          curProg.size = prog.size ∧
          ∀ (pc : Nat) (h1 : pc < prog.size) (h2 : pc < curProg.size),
            PreLinkStructInsnMatches
              ((verified.struct_access_instructions.val.take (0#usize : Usize).val).find?
                fun sa => sa.pc.val == pc)
              linkage.struct_mappings.val (prog[pc]'h1) (curProg[pc]'h2) := by
        refine ⟨by rw [h0_val]; exact Nat.zero_le _, prog, hcode0_eq ▸ h_dec, rfl, fun pc h1 _ => ?_⟩
        rw [h0_val, List.take_zero]
        exact PreLinkStructInsnMatches_none_iff.mpr rfl
      obtain ⟨curProg1, hdec1, hsize1, hm1⟩ :=
        link_instructions_loop1_preserves_prelink
          verified.struct_access_instructions linkage.struct_mappings prog code0 code1 0#usize
          h_sa hpre0 hloop1
      rcases bind_eq_ok h_link with ⟨⟨code2, err2⟩, hloop2, h_link⟩
      cases err2 with
      | some _ => simp at h_link
      | none =>
        cases ok_inj h_link
        unfold decodeVerifiedCode at hdec1
        cases hdl1 : decodeVerifiedCodeList code1.val <;> rw [hdl1] at hdec1
        · simp at hdec1
        · rename_i curList1
          simp only [Option.map, Option.some.injEq] at hdec1
          subst curProg1
          have hlayout' : LinkageConformsLayout
              { struct_mappings := linkage.struct_mappings
                helpers := linkage.helpers
                maps := linkage.maps
                packet_load_fn_addr := o } layout := h_layout
          exact link_instructions_loop2_matches
            verified.code verified.args verified.struct_access_instructions verified.maps
            linkage.struct_mappings linkage.helpers linkage.maps o has_pkt
            prog layout code1 linkedCode 0#usize hlayout'
            ⟨by rw [h0_val]; exact Nat.zero_le _, curList1, hdl1,
              by simpa [List.size_toArray] using hsize1,
              by rw [h0_val]; exact decodeVerifiedCodeList_head_ne_lddwCont code1.val curList1 hdl1,
              fun _ _ _ hk => by rw [h0_val] at hk; omega,
              fun k hk1 hk2 _ => by
                have h := hm1 k hk1 (by simpa [List.size_toArray] using hk2)
                simpa [List.getElem_toArray] using h⟩
            hloop2

end StarnixEbpf.LinkerCorrespondence
