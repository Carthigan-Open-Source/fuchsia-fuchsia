/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnLift

/-!
# Linear Byte-Chunk & Per-Block `decide +kernel` Certificate Composer (`VDec.Lift.FnCert`)

- **Layer / Role**: Untrusted proof infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**:
  - Replaces `O(N^2)` global `word32OfBytesLE atom.bytes off` list-index scans in `checkFnMachAtom`
    with a single `O(N)` linear pass matching `atom.bytes` against per-block byte chunks plus
    independent `O(|block|)` per-block decode (`checkFnMachBlockBytes`) and lift
    (`liftFnBlockFast`) certificates composed via `List.Forall₂`.
  - Produces the exact same `checkFnDecompiled atom m hints fn = true` certificate consumed by
    `VDec.Lift.liftFnAtom_sound`, requiring zero changes to downstream proofs.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Carbon Carbon.ObjLink VDec.IR

/-- Pointwise relation over two equal-length lists (zero-overhead `List.Forall₂` replacement). -/
inductive ListForall2 {α β : Type _} (R : α → β → Prop) : List α → List β → Prop where
  | nil : ListForall2 R [] []
  | cons {a : α} {b : β} {xs : List α} {ys : List β} :
      R a b → ListForall2 R xs ys → ListForall2 R (a :: xs) (b :: ys)

theorem ListForall2.append {α β : Type _} {R : α → β → Prop}
    {xs1 xs2 : List α} {ys1 ys2 : List β}
    (h1 : ListForall2 R xs1 ys1) (h2 : ListForall2 R xs2 ys2) :
    ListForall2 R (xs1 ++ xs2) (ys1 ++ ys2) := by
  induction h1 with
  | nil => exact h2
  | cons ha _ ih => exact .cons ha ih

/-! ## 1. Linear Byte-Chunk Matching -/

/-- Match `pre` as a prefix of `xs` in one linear pass, returning the remaining suffix. -/
@[expose] def matchBytesPrefix : List (BitVec 8) → List (BitVec 8) → Option (List (BitVec 8))
  | rest, [] => some rest
  | b :: rest, c :: cs => if b == c then matchBytesPrefix rest cs else none
  | [], _ :: _ => none

/-- Match `xs` in one linear pass against `(gap_i, blkBytes_i)` chunks followed by `tail`. -/
@[expose] def eqBytesGapped :
    List (BitVec 8) → List (List (BitVec 8) × List (BitVec 8)) → List (BitVec 8) → Bool
  | rest, [], tail => rest == tail
  | rest, (gap, bs) :: chs, tail =>
      match matchBytesPrefix rest gap with
      | some rest1 =>
          match matchBytesPrefix rest1 bs with
          | some rest2 => eqBytesGapped rest2 chs tail
          | none => false
      | none => false

/-- Check that cumulative byte offsets of `(gap_i, blkBytes_i)` chunks match every block's `startOff`. -/
@[expose] def chunksMatchStartOffs :
    Nat → List (List (BitVec 8) × List (BitVec 8)) → List FnMachBlock → Bool
  | _, [], [] => true
  | off, (gap, bs) :: chs, b :: blks =>
      let blkOff := off + gap.length
      (b.startOff == blkOff) && chunksMatchStartOffs (blkOff + bs.length) chs blks
  | _, _, _ => false

theorem matchBytesPrefix_eq : ∀ {xs pre rest : List (BitVec 8)},
    matchBytesPrefix xs pre = some rest → xs = pre ++ rest
  | rest, [], _, h => by simp [matchBytesPrefix] at h; subst h; rfl
  | [], _ :: _, _, h => by simp [matchBytesPrefix] at h
  | b :: xs, c :: cs, rest, h => by
      unfold matchBytesPrefix at h
      by_cases heq : (b == c) = true
      · simp only [heq, ↓reduceIte] at h
        have hbc : b = c := beq_iff_eq.mp heq
        subst hbc
        rw [matchBytesPrefix_eq h]; rfl
      · have hf : (b == c) = false := Bool.eq_false_iff.mpr heq
        simp only [hf, Bool.false_eq_true, ↓reduceIte] at h
        cases h

theorem eqBytesGapped_eq : ∀ {xs tail : List (BitVec 8)}
    {chunks : List (List (BitVec 8) × List (BitVec 8))},
    eqBytesGapped xs chunks tail = true →
    xs = (chunks.flatMap fun p => p.1 ++ p.2) ++ tail
  | xs, tail, [], h => by
      unfold eqBytesGapped at h
      simpa using beq_iff_eq.mp h
  | xs, tail, (gap, bs) :: chs, h => by
      unfold eqBytesGapped at h
      cases h1 : matchBytesPrefix xs gap with
      | none => simp [h1] at h
      | some rest1 =>
          simp only [h1] at h
          cases h2 : matchBytesPrefix rest1 bs with
          | none => simp [h2] at h
          | some rest2 =>
              simp only [h2] at h
              rw [matchBytesPrefix_eq h1, matchBytesPrefix_eq h2, eqBytesGapped_eq h]
              simp [List.append_assoc]

/-! ## 2. Per-Block `O(1)`-Per-Instruction Byte-Slice Checker -/

/-- Assemble a 32-bit little-endian instruction word directly from 4 consecutive bytes. -/
@[expose] def word32Of4Bytes (b0 b1 b2 b3 : BitVec 8) : BitVec 32 :=
  b3 ++ b2 ++ b1 ++ b0

theorem word32OfBytesLE_append_cons4 (pre : List (BitVec 8)) (b0 b1 b2 b3 : BitVec 8)
    (post : List (BitVec 8)) :
    word32OfBytesLE (pre ++ b0 :: b1 :: b2 :: b3 :: post) pre.length = word32Of4Bytes b0 b1 b2 b3 := by
  simp only [word32OfBytesLE, word32Of4Bytes, List.getD_eq_getElem?_getD,
    List.getElem?_append_right (Nat.le_refl _),
    List.getElem?_append_right (by omega : pre.length ≤ pre.length + 1),
    List.getElem?_append_right (by omega : pre.length ≤ pre.length + 2),
    List.getElem?_append_right (by omega : pre.length ≤ pre.length + 3)]
  have h0 : pre.length - pre.length = 0 := Nat.sub_self _
  have h1 : pre.length + 1 - pre.length = 1 := by omega
  have h2 : pre.length + 2 - pre.length = 2 := by omega
  have h3 : pre.length + 3 - pre.length = 3 := by omega
  rw [h0, h1, h2, h3]
  rfl

/-- Check one 4-byte `FnMachInst` against its pre-fetched 32-bit instruction word `w` at byte offset `off`. -/
@[expose] def checkFnMachInstWord (relocs : List RelocSite) (off : Nat) (w : BitVec 32)
    (mi : FnMachInst) : Bool :=
  if !(decide (off % 4 = 0)) then false
  else
    match mi.reloc with
    | .none =>
        (relocSiteAt relocs off).isNone && (Arm64.decode w == some mi.inst)
    | .call26 _ target argCount retCount _ addend | .call26Sret _ target argCount retCount _ addend =>
        match relocSiteAt relocs off with
        | some r =>
            (r.kind == .call26) &&
            (r.addend == addend) &&
            validCallAddend target addend &&
            (r.target == target) &&
            ((w &&& 0xfc000000#32) == 0x94000000#32) &&
            decide (argCount ≤ 8) &&
            decide (retCount ≤ 2)
        | none => false
    | .jump26 _ target argCount addend | .jump26Sret _ target argCount addend =>
        match relocSiteAt relocs off with
        | some r =>
            (r.kind == .jump26) &&
            (r.addend == addend) &&
            validCallAddend target addend &&
            (r.target == target) &&
            ((w &&& 0xfc000000#32) == 0x14000000#32) &&
            decide (argCount ≤ 8)
        | none => false
    | .adrpAdd _ _ _ _ | .gotPair _ _ _ | .stackProbeLoop _ _ _ => false
    | .adrpPage _ target addend rd =>
        match relocSiteAt relocs off with
        | some r =>
            (r.kind == .adrpHi21) &&
            (r.target == target) &&
            (r.addend == addend) &&
            notRelaxableAdrpAt relocs off r &&
            ((w &&& 0x9f000000#32) == 0x90000000#32) &&
            (Reg.fromZRBits (w.extractLsb' 0 5) == rd) &&
            (rd != .xzr) &&
            (w.extractLsb' 0 5 != 31#5)
        | none => false
    | .addLo12 _ target addend rd rn =>
        match relocSiteAt relocs off with
        | some r =>
            (r.kind == .addLo12) &&
            (r.target == target) &&
            (r.addend == addend) &&
            notRelaxableAddLo12At relocs off r &&
            ((w &&& 0xffc00000#32) == 0x91000000#32) &&
            (Reg.fromSPBits (w.extractLsb' 0 5) == rd) &&
            (Reg.fromSPBits (w.extractLsb' 5 5) == rn) &&
            (rd != .sp) &&
            (rn != .sp)
        | none => false
    | .adrGotPage _ target rd =>
        match relocSiteAt relocs off with
        | some r =>
            (r.kind == .adrGotPage) &&
            (r.target == target) &&
            (r.addend == 0) &&
            notRelaxableAdrGotAt relocs off r &&
            ((w &&& 0x9f000000#32) == 0x90000000#32) &&
            (Reg.fromZRBits (w.extractLsb' 0 5) == rd) &&
            (rd != .xzr) &&
            (w.extractLsb' 0 5 != 31#5)
        | none => false
    | .ld64GotLo12 _ target rt rn =>
        match relocSiteAt relocs off with
        | some r =>
            (r.kind == .ld64GotLo12Nc) &&
            (r.target == target) &&
            (r.addend == 0) &&
            notRelaxableGotLdrAt relocs off r &&
            ((w &&& 0xffc00000#32) == 0xf9400000#32) &&
            (Reg.fromZRBits (w.extractLsb' 0 5) == rt) &&
            (Reg.fromSPBits (w.extractLsb' 5 5) == rn) &&
            (rt != .xzr) &&
            (rn != .sp) &&
            (w.extractLsb' 0 5 != 31#5) &&
            (w.extractLsb' 5 5 != 31#5)
        | none => false
    | .ldstLo12 _ target addend kind =>
        match isLdstLo12Kind kind, Carbon.lo12RelocScale? kind, relocSiteAt relocs off with
        | true, some scale, some r =>
            (r.kind == kind) &&
            (r.target == target) &&
            (r.addend == addend) &&
            (Arm64.decode w == some mi.inst) &&
            (Carbon.decodeLo12MemWord? scale w 0#64 == some mi.inst)
        | _, _, _ => false
    | .blr argCount retCount _ =>
        (relocSiteAt relocs off).isNone &&
        (Arm64.decode w == some mi.inst) &&
        decide (argCount ≤ 8) &&
        decide (retCount ≤ 2)
    | .tailBr argCount =>
        (relocSiteAt relocs off).isNone &&
        (Arm64.decode w == some mi.inst) &&
        decide (argCount ≤ 8)
    | .adrAnchor anchorOff =>
        (relocSiteAt relocs off).isNone &&
        (Arm64.decode w == some mi.inst) &&
        match mi.inst with
        | .adr false rd imm =>
            (BitVec.ofNat 64 off + imm == BitVec.ofNat 64 anchorOff) &&
            (rd != .sp) &&
            (rd != .xzr)
        | _ => false
    | .jumpTable cases =>
        (relocSiteAt relocs off).isNone &&
        (Arm64.decode w == some mi.inst) &&
        (match mi.inst with
         | .br rn => (rn != .sp) && (rn != .xzr)
         | _ => false) &&
        !cases.isEmpty
    | .selfCall _ argCount retCount _ _ =>
        (relocSiteAt relocs off).isNone &&
        (Arm64.decode w == some mi.inst) &&
        decide (argCount ≤ 8) &&
        decide (retCount ≤ 2) &&
        match mi.inst with
        | .bl imm => BitVec.ofNat 64 off + imm == 0#64
        | _ => false
    | .selfTailCall _ argCount _ =>
        (relocSiteAt relocs off).isNone &&
        (Arm64.decode w == some mi.inst) &&
        decide (argCount ≤ 8) &&
        match mi.inst with
        | .b imm => BitVec.ofNat 64 off + imm == 0#64
        | _ => false

/-- Check one 8-byte `.adrpAdd` or `.gotPair` `FnMachInst` against its two pre-fetched 32-bit words `(w0, w1)` at `off`. -/
@[expose] def checkFnMachInstWords2 (relocs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32)
    (mi : FnMachInst) : Bool :=
  if !(decide (off % 4 = 0)) then false
  else
    match mi.reloc with
    | .adrpAdd _ target addend rd =>
        match relaxableAdrpAddWords relocs off w0 w1 with
        | some (rdBits, r) =>
            (Reg.fromZRBits (rdBits.setWidth 5) == rd) &&
            (r.target == target) &&
            (r.addend == addend)
        | none => false
    | .gotPair _ target rd =>
        match relaxableGotPairWords relocs off w0 w1 with
        | some (rdBits, r) =>
            (Reg.fromZRBits (rdBits.setWidth 5) == rd) &&
            (r.target == target) &&
            (rd != .xzr)
        | none => false
    | _ => false

/-- Check one 16-byte `.stackProbeLoop` `FnMachInst` against its four pre-fetched 32-bit words
    `(w0, w1, w2, w3)` at `off`. -/
@[expose] def checkFnMachInstWords4 (relocs : List RelocSite) (off : Nat)
    (w0 w1 w2 w3 : BitVec 32) (mi : FnMachInst) : Bool :=
  if !(decide (off % 4 = 0)) then false
  else
    match mi.reloc with
    | .stackProbeLoop limReg stepPages strBeforeCmp =>
        (relocSiteAt relocs off).isNone &&
        (relocSiteAt relocs (off + 4)).isNone &&
        (relocSiteAt relocs (off + 8)).isNone &&
        (relocSiteAt relocs (off + 12)).isNone &&
        checkStackProbeWords limReg stepPages strBeforeCmp w0 w1 w2 w3
    | _ => false

/-- Linear single-pass checker of a byte slice against a list of `FnMachInst`s. -/
@[expose] def checkFnMachBytes (relocs : List RelocSite) :
    Nat → List (BitVec 8) → List FnMachInst → Bool
  | _, [], [] => true
  | off, bs, mi :: miRest =>
      match mi.reloc with
      | .adrpAdd _ _ _ _ | .gotPair _ _ _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: bsRest =>
              checkFnMachInstWords2 relocs off
                (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7) mi &&
              checkFnMachBytes relocs (off + 8) bsRest miRest
          | _ => false
      | .stackProbeLoop _ _ _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 ::
            b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: bsRest =>
              checkFnMachInstWords4 relocs off
                (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7)
                (word32Of4Bytes b8 b9 b10 b11) (word32Of4Bytes b12 b13 b14 b15) mi &&
              checkFnMachBytes relocs (off + 16) bsRest miRest
          | _ => false
      | _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: bsRest =>
              checkFnMachInstWord relocs off (word32Of4Bytes b0 b1 b2 b3) mi &&
              checkFnMachBytes relocs (off + 4) bsRest miRest
          | _ => false
  | _, _, _ => false

/-! ## 2b. Linear `O(N + |relocs|)` Sorted Relocation Cursor -/

/-- Auxiliary strict-monotonicity check: every entry in `rs` has offset strictly greater than
    the preceding entry, starting above `prev`. -/
@[expose] def relocsStrictlySortedAux (prev : Nat) : List RelocSite → Bool
  | [] => true
  | r :: rest => decide (prev < r.offset) && relocsStrictlySortedAux r.offset rest

/-- Check in a single `O(|rs|)` pass that relocation offsets in `rs` are strictly increasing. -/
@[expose] def relocsStrictlySorted : List RelocSite → Bool
  | [] => true
  | r :: rest => relocsStrictlySortedAux r.offset rest

/-- Drop all leading relocation entries with `r.offset < off`. -/
@[expose] def advanceRelocs (off : Nat) : List RelocSite → List RelocSite
  | [] => []
  | r :: rest => if r.offset < off then advanceRelocs off rest else r :: rest

/-- Advance `rs` to `off` and inspect whether a relocation sits at `off`.
    Returns `(some r, rest)` when `r.offset == off`, or `(none, rs')` where `rs'` starts at the
    first relocation with offset `> off`. -/
@[expose] def peekRelocAt (off : Nat) (rs : List RelocSite) : Option RelocSite × List RelocSite :=
  match advanceRelocs off rs with
  | [] => (none, [])
  | r :: rest =>
      if r.offset == off then (some r, rest)
      else (none, r :: rest)

/-- Cursor invariant: `cur` is strictly sorted and agrees with `orig` on all `relocSiteAt`
    queries at offsets `≥ bound`. -/
def RelocCursorInv (orig cur : List RelocSite) (bound : Nat) : Prop :=
  relocsStrictlySorted cur = true ∧
  ∀ q, bound ≤ q → relocSiteAt cur q = relocSiteAt orig q

theorem relocsStrictlySortedAux_spec :
    ∀ {prev : Nat} {rs : List RelocSite},
      relocsStrictlySortedAux prev rs = true →
      relocsStrictlySorted rs = true ∧ ∀ r ∈ rs, prev < r.offset
  | _, [], _ => ⟨rfl, fun _ h => nomatch h⟩
  | prev, r :: rest, h => by
      simp only [relocsStrictlySortedAux, Bool.and_eq_true, decide_eq_true_eq] at h
      obtain ⟨hlt, hrest⟩ := h
      have ⟨_, hall⟩ := relocsStrictlySortedAux_spec hrest
      refine ⟨hrest, fun r' hr' => ?_⟩
      cases hr' with
      | head => exact hlt
      | tail _ hmem => exact Nat.lt_trans hlt (hall r' hmem)

theorem relocsStrictlySorted_tail {r : RelocSite} {rest : List RelocSite}
    (h : relocsStrictlySorted (r :: rest) = true) :
    relocsStrictlySorted rest = true ∧ ∀ r' ∈ rest, r.offset < r'.offset :=
  relocsStrictlySortedAux_spec h

theorem relocSiteAt_eq_none_of_all_gt {rs : List RelocSite} {q : Nat}
    (hgt : ∀ r ∈ rs, q < r.offset) :
    relocSiteAt rs q = none := by
  induction rs with
  | nil => rfl
  | cons r rest ih =>
      have hlt : q < r.offset := hgt r (List.mem_cons_self ..)
      have hne : (r.offset == q) = false := beq_false_of_ne (Nat.ne_of_gt hlt)
      simp only [relocSiteAt, List.find?_cons, hne]
      exact ih (fun r' hr' => hgt r' (List.mem_cons_of_mem r hr'))

theorem relocsStrictlySorted_advanceRelocs (off : Nat) :
    ∀ {rs : List RelocSite},
      relocsStrictlySorted rs = true →
      relocsStrictlySorted (advanceRelocs off rs) = true
  | [], _ => rfl
  | r :: rest, h => by
      unfold advanceRelocs
      split
      · exact relocsStrictlySorted_advanceRelocs off (relocsStrictlySorted_tail h).1
      · exact h

theorem relocSiteAt_advanceRelocs (off q : Nat) (hq : off ≤ q) :
    ∀ (rs : List RelocSite),
      relocSiteAt (advanceRelocs off rs) q = relocSiteAt rs q
  | [] => rfl
  | r :: rest => by
      unfold advanceRelocs
      split
      · rename_i hlt
        have hne : (r.offset == q) = false := beq_false_of_ne (Nat.ne_of_lt (Nat.lt_of_lt_of_le hlt hq))
        rw [relocSiteAt_advanceRelocs off q hq rest]
        simp only [relocSiteAt, List.find?_cons, hne]
      · rfl

theorem advanceRelocs_head_ge (off : Nat) :
    ∀ {rs : List RelocSite} {r : RelocSite} {rest : List RelocSite},
      advanceRelocs off rs = r :: rest → off ≤ r.offset
  | [], _, _, h => by simp [advanceRelocs] at h
  | r0 :: rest0, r, rest, h => by
      unfold advanceRelocs at h
      split at h
      · exact advanceRelocs_head_ge off h
      · rename_i hge
        cases h
        exact Nat.le_of_not_lt hge

theorem RelocCursorInv.of_sorted {rs : List RelocSite}
    (h : relocsStrictlySorted rs = true) :
    RelocCursorInv rs rs 0 :=
  ⟨h, fun _ _ => rfl⟩

theorem RelocCursorInv.mono {orig cur : List RelocSite} {b1 b2 : Nat}
    (hinv : RelocCursorInv orig cur b1) (hle : b1 ≤ b2) :
    RelocCursorInv orig cur b2 :=
  ⟨hinv.1, fun q hq => hinv.2 q (Nat.le_trans hle hq)⟩

theorem RelocCursorInv.advance {orig cur : List RelocSite} {bound off : Nat}
    (hinv : RelocCursorInv orig cur bound) (hoff : bound ≤ off) :
    RelocCursorInv orig (advanceRelocs off cur) off :=
  ⟨relocsStrictlySorted_advanceRelocs off hinv.1, fun q hq => by
    rw [relocSiteAt_advanceRelocs off q hq cur]
    exact hinv.2 q (Nat.le_trans hoff hq)⟩

theorem advanceRelocs_cases_relocSiteAt {orig rs : List RelocSite} {bound off : Nat}
    (hinv : RelocCursorInv orig rs bound) (hoff : bound ≤ off) :
    match advanceRelocs off rs with
    | [] => relocSiteAt orig off = none
    | r :: rest =>
        if r.offset == off then
          relocSiteAt orig off = some r ∧ RelocCursorInv orig rest (off + 1)
        else
          relocSiteAt orig off = none := by
  have hadv := hinv.advance hoff
  cases h : advanceRelocs off rs with
  | nil =>
      have hq := hadv.2 off (Nat.le_refl _)
      rw [h] at hq
      exact hq.symm
  | cons r rest =>
      have hq := hadv.2 off (Nat.le_refl _)
      rw [h] at hq
      have hge : off ≤ r.offset := advanceRelocs_head_ge off h
      have hsorted : relocsStrictlySorted (r :: rest) = true := by rw [← h]; exact hadv.1
      by_cases heq : (r.offset == off) = true
      · simp only [heq, ↓reduceIte]
        have hfind : relocSiteAt (r :: rest) off = some r := by
          simp only [relocSiteAt, List.find?_cons, heq]
        have hr_off : r.offset = off := beq_iff_eq.mp heq
        refine ⟨by rw [← hq, hfind], ?_, ?_⟩
        · exact (relocsStrictlySorted_tail hsorted).1
        · intro q hq'
          have hne : (r.offset == q) = false := beq_false_of_ne (by omega)
          have hq_orig := hadv.2 q (by omega)
          rw [h] at hq_orig
          simp only [relocSiteAt, List.find?_cons, hne] at hq_orig
          exact hq_orig
      · have hfalse : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
        simp only [hfalse, Bool.false_eq_true, ↓reduceIte]
        have hne : r.offset ≠ off := fun h' => heq (beq_iff_eq.mpr h')
        have hlt : off < r.offset := Nat.lt_of_le_of_ne hge hne.symm
        have hall : ∀ r' ∈ r :: rest, off < r'.offset := by
          intro r' hr'
          cases hr' with
          | head => exact hlt
          | tail _ hmem => exact Nat.lt_trans hlt ((relocsStrictlySorted_tail hsorted).2 r' hmem)
        have hnone : relocSiteAt (r :: rest) off = none := relocSiteAt_eq_none_of_all_gt hall
        rw [← hq, hnone]

/-- Exact equivalence: on a strictly sorted cursor satisfying `RelocCursorInv orig rs bound`,
    `(peekRelocAt off rs).1` equals `relocSiteAt orig off` for every `off ≥ bound`. -/
theorem peekRelocAt_fst_eq {orig rs : List RelocSite} {bound off : Nat}
    (hinv : RelocCursorInv orig rs bound) (hoff : bound ≤ off) :
    (peekRelocAt off rs).1 = relocSiteAt orig off := by
  have hcase := advanceRelocs_cases_relocSiteAt hinv hoff
  unfold peekRelocAt
  cases h : advanceRelocs off rs with
  | nil => simp only [h] at hcase; exact hcase.symm
  | cons r rest =>
      simp only [h] at hcase
      by_cases heq : (r.offset == off) = true
      · simp only [heq, ↓reduceIte] at hcase ⊢
        exact hcase.1.symm
      · have hfalse : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
        simp only [hfalse, Bool.false_eq_true, ↓reduceIte] at hcase ⊢
        exact hcase.symm

/-- Advancing via `peekRelocAt off rs` preserves `RelocCursorInv` at `off + 1`. -/
theorem peekRelocAt_snd_inv {orig rs : List RelocSite} {bound off : Nat}
    (hinv : RelocCursorInv orig rs bound) (hoff : bound ≤ off) :
    RelocCursorInv orig (peekRelocAt off rs).2 (off + 1) := by
  have hcase := advanceRelocs_cases_relocSiteAt hinv hoff
  have hadv := hinv.advance hoff
  unfold peekRelocAt
  cases h : advanceRelocs off rs with
  | nil =>
      rw [h] at hadv
      exact hadv.mono (Nat.le_succ off)
  | cons r rest =>
      simp only [h] at hcase
      by_cases heq : (r.offset == off) = true
      · simp only [heq, ↓reduceIte] at hcase ⊢
        exact hcase.2
      · have hfalse : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
        simp only [hfalse, Bool.false_eq_true, ↓reduceIte]
        rw [h] at hadv
        exact hadv.mono (Nat.le_succ off)

/-- Direct sorted-list equivalence between `(peekRelocAt off rs).1` and `relocSiteAt rs off`. -/
theorem peekRelocAt_eq_relocSiteAt {rs : List RelocSite} {off : Nat}
    (hsorted : relocsStrictlySorted rs = true) :
    (peekRelocAt off rs).1 = relocSiteAt rs off :=
  peekRelocAt_fst_eq (RelocCursorInv.of_sorted hsorted) (Nat.zero_le off)

/-- Helper for `.adrpAdd` relaxation check given pre-fetched relocation sites `(r1?, r2?)`. -/
@[expose] def relaxableAdrpAddFromSites (r1? r2? : Option RelocSite) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  match r1? with
  | none => none
  | some r1 =>
    if r1.kind != .adrpHi21 then none
    else
      match r2? with
      | none => none
      | some r2 =>
        let rd := w0 &&& 0x1f#32
        if r2.kind == .addLo12 &&
           r1.target == r2.target &&
           r1.addend == r2.addend &&
           isAdrpWord w0 &&
           isAdrpWord (0x90000000#32 ||| rd) &&
           isAddImm64Word w1 &&
           rd == (w1 &&& 0x1f#32) &&
           rd == ((w1 >>> 5) &&& 0x1f#32) &&
           rd != 0x1f#32 then
          some (rd, r1)
        else
          none

/-- Helper for `notRelaxableAdrpAt` given pre-fetched relocation site `r2?` at `off + 4`. -/
@[expose] def notRelaxableAdrpFromNext (r2? : Option RelocSite) (r : RelocSite) : Bool :=
  match r2? with
  | some r2 => !(r2.kind == .addLo12 && r2.target == r.target && r2.addend == r.addend)
  | none => true

/-- Helper for `notRelaxableAddLo12At` given pre-fetched relocation site `r1?` at `off - 4`. -/
@[expose] def notRelaxableAddLo12FromPrev (off : Nat) (r1? : Option RelocSite) (r : RelocSite) : Bool :=
  if decide (off < 4) then true
  else
    match r1? with
    | some r1 => !(r1.kind == .adrpHi21 && r1.target == r.target && r1.addend == r.addend)
    | none => true

/-- Helper for `.gotPair` relaxation check given pre-fetched relocation sites `(r1?, r2?)`. -/
@[expose] def relaxableGotPairFromSites (r1? r2? : Option RelocSite) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  match r1? with
  | none => none
  | some r1 =>
    if r1.kind != .adrGotPage || r1.addend != 0 then none
    else
      match r2? with
      | none => none
      | some r2 =>
        let rd := w0 &&& 0x1f#32
        if r2.kind == .ld64GotLo12Nc &&
           r1.target == r2.target &&
           r2.addend == 0 &&
           isAdrpWord w0 &&
           Arm64.Obj.isLdr64UnsignedWord w1 &&
           rd == (w1 &&& 0x1f#32) &&
           rd == ((w1 >>> 5) &&& 0x1f#32) &&
           rd != 0x1f#32 then
          some (rd, r1)
        else
          none

/-- Helper for `notRelaxableAdrGotAt` given pre-fetched relocation site `r2?` at `off + 4`. -/
@[expose] def notRelaxableAdrGotFromNext (r2? : Option RelocSite) (r : RelocSite) : Bool :=
  if r.addend != 0 then true
  else
    match r2? with
    | some r2 => !(r2.kind == .ld64GotLo12Nc && r2.target == r.target && r2.addend == 0)
    | none => true

/-- Helper for `notRelaxableGotLdrAt` given pre-fetched relocation site `r1?` at `off - 4`. -/
@[expose] def notRelaxableGotLdrFromPrev (off : Nat) (r1? : Option RelocSite) (r : RelocSite) : Bool :=
  if r.addend != 0 || decide (off < 4) then true
  else
    match r1? with
    | some r1 => !(r1.kind == .adrGotPage && r1.target == r.target && r1.addend == 0)
    | none => true

/-- Check one 4-byte `FnMachInst` against its pre-fetched 32-bit word `w` at byte offset `off`
    using a sorted relocation cursor `rs` positioned at `≤ off - 4`.
    Pattern-matches `advanceRelocs` directly so kernel reduction never nests cursor thunks. -/
@[expose] def checkFnMachInstWordCursor (rs : List RelocSite) (off : Nat) (w : BitVec 32)
    (mi : FnMachInst) : Bool × List RelocSite :=
  if !(decide (off % 4 = 0)) then (false, rs)
  else
    match mi.reloc with
    | .none =>
        match advanceRelocs off rs with
        | [] => (Arm64.decode w == some mi.inst, [])
        | r :: rest =>
            if r.offset == off then (false, r :: rest)
            else (Arm64.decode w == some mi.inst, r :: rest)
    | .call26 _ target argCount retCount _ addend | .call26Sret _ target argCount retCount _ addend =>
        match advanceRelocs off rs with
        | [] => (false, [])
        | r :: rest =>
            if r.offset == off then
              ((r.kind == .call26) &&
               (r.addend == addend) &&
               validCallAddend target addend &&
               (r.target == target) &&
               ((w &&& 0xfc000000#32) == 0x94000000#32) &&
               decide (argCount ≤ 8) &&
               decide (retCount ≤ 2), r :: rest)
            else (false, r :: rest)
    | .jump26 _ target argCount addend | .jump26Sret _ target argCount addend =>
        match advanceRelocs off rs with
        | [] => (false, [])
        | r :: rest =>
            if r.offset == off then
              ((r.kind == .jump26) &&
               (r.addend == addend) &&
               validCallAddend target addend &&
               (r.target == target) &&
               ((w &&& 0xfc000000#32) == 0x14000000#32) &&
               decide (argCount ≤ 8), r :: rest)
            else (false, r :: rest)
    | .adrpAdd _ _ _ _ | .gotPair _ _ _ | .stackProbeLoop _ _ _ => (false, rs)
    | .adrpPage _ target addend rd =>
        match advanceRelocs off rs with
        | [] => (false, [])
        | r :: rest =>
            if r.offset == off then
              ((r.kind == .adrpHi21) &&
               (r.target == target) &&
               (r.addend == addend) &&
               notRelaxableAdrpFromNext (peekRelocAt (off + 4) rest).1 r &&
               ((w &&& 0x9f000000#32) == 0x90000000#32) &&
               (Reg.fromZRBits (w.extractLsb' 0 5) == rd) &&
               (rd != .xzr) &&
               (w.extractLsb' 0 5 != 31#5), r :: rest)
            else (false, r :: rest)
    | .addLo12 _ target addend rd rn =>
        match (if decide (off < 4) then (none, rs) else peekRelocAt (off - 4) rs) with
        | (rPrev?, rs1) =>
            match advanceRelocs off rs1 with
            | [] => (false, [])
            | r :: rest =>
                if r.offset == off then
                  ((r.kind == .addLo12) &&
                   (r.target == target) &&
                   (r.addend == addend) &&
                   notRelaxableAddLo12FromPrev off rPrev? r &&
                   ((w &&& 0xffc00000#32) == 0x91000000#32) &&
                   (Reg.fromSPBits (w.extractLsb' 0 5) == rd) &&
                   (Reg.fromSPBits (w.extractLsb' 5 5) == rn) &&
                   (rd != .sp) &&
                   (rn != .sp), r :: rest)
                else (false, r :: rest)
    | .adrGotPage _ target rd =>
        match advanceRelocs off rs with
        | [] => (false, [])
        | r :: rest =>
            if r.offset == off then
              ((r.kind == .adrGotPage) &&
               (r.target == target) &&
               (r.addend == 0) &&
               notRelaxableAdrGotFromNext (peekRelocAt (off + 4) rest).1 r &&
               ((w &&& 0x9f000000#32) == 0x90000000#32) &&
               (Reg.fromZRBits (w.extractLsb' 0 5) == rd) &&
               (rd != .xzr) &&
               (w.extractLsb' 0 5 != 31#5), r :: rest)
            else (false, r :: rest)
    | .ld64GotLo12 _ target rt rn =>
        match (if decide (off < 4) then (none, rs) else peekRelocAt (off - 4) rs) with
        | (rPrev?, rs1) =>
            match advanceRelocs off rs1 with
            | [] => (false, [])
            | r :: rest =>
                if r.offset == off then
                  ((r.kind == .ld64GotLo12Nc) &&
                   (r.target == target) &&
                   (r.addend == 0) &&
                   notRelaxableGotLdrFromPrev off rPrev? r &&
                   ((w &&& 0xffc00000#32) == 0xf9400000#32) &&
                   (Reg.fromZRBits (w.extractLsb' 0 5) == rt) &&
                   (Reg.fromSPBits (w.extractLsb' 5 5) == rn) &&
                   (rt != .xzr) &&
                   (rn != .sp) &&
                   (w.extractLsb' 0 5 != 31#5) &&
                   (w.extractLsb' 5 5 != 31#5), r :: rest)
                else (false, r :: rest)
    | .ldstLo12 _ target addend kind =>
        match advanceRelocs off rs with
        | [] => (false, [])
        | r :: rest =>
            if r.offset == off then
              match isLdstLo12Kind kind, Carbon.lo12RelocScale? kind with
              | true, some scale =>
                  ((r.kind == kind) &&
                   (r.target == target) &&
                   (r.addend == addend) &&
                   (Arm64.decode w == some mi.inst) &&
                   (Carbon.decodeLo12MemWord? scale w 0#64 == some mi.inst), r :: rest)
              | _, _ => (false, r :: rest)
            else (false, r :: rest)
    | .blr argCount retCount _ =>
        match advanceRelocs off rs with
        | [] =>
            ((Arm64.decode w == some mi.inst) &&
             decide (argCount ≤ 8) &&
             decide (retCount ≤ 2), [])
        | r :: rest =>
            if r.offset == off then (false, r :: rest)
            else
              ((Arm64.decode w == some mi.inst) &&
               decide (argCount ≤ 8) &&
               decide (retCount ≤ 2), r :: rest)
    | .tailBr argCount =>
        match advanceRelocs off rs with
        | [] =>
            ((Arm64.decode w == some mi.inst) &&
             decide (argCount ≤ 8), [])
        | r :: rest =>
            if r.offset == off then (false, r :: rest)
            else
              ((Arm64.decode w == some mi.inst) &&
               decide (argCount ≤ 8), r :: rest)
    | .adrAnchor anchorOff =>
        let ok :=
          (Arm64.decode w == some mi.inst) &&
          match mi.inst with
          | .adr false rd imm =>
              (BitVec.ofNat 64 off + imm == BitVec.ofNat 64 anchorOff) &&
              (rd != .sp) &&
              (rd != .xzr)
          | _ => false
        match advanceRelocs off rs with
        | [] => (ok, [])
        | r :: rest =>
            if r.offset == off then (false, r :: rest)
            else (ok, r :: rest)
    | .jumpTable cases =>
        let ok :=
          (Arm64.decode w == some mi.inst) &&
          (match mi.inst with
           | .br rn => (rn != .sp) && (rn != .xzr)
           | _ => false) &&
          !cases.isEmpty
        match advanceRelocs off rs with
        | [] => (ok, [])
        | r :: rest =>
            if r.offset == off then (false, r :: rest)
            else (ok, r :: rest)
    | .selfCall _ argCount retCount _ _ =>
        let ok :=
          (Arm64.decode w == some mi.inst) &&
          decide (argCount ≤ 8) &&
          decide (retCount ≤ 2) &&
          match mi.inst with
          | .bl imm => BitVec.ofNat 64 off + imm == 0#64
          | _ => false
        match advanceRelocs off rs with
        | [] => (ok, [])
        | r :: rest =>
            if r.offset == off then (false, r :: rest)
            else (ok, r :: rest)
    | .selfTailCall _ argCount _ =>
        let ok :=
          (Arm64.decode w == some mi.inst) &&
          decide (argCount ≤ 8) &&
          match mi.inst with
          | .b imm => BitVec.ofNat 64 off + imm == 0#64
          | _ => false
        match advanceRelocs off rs with
        | [] => (ok, [])
        | r :: rest =>
            if r.offset == off then (false, r :: rest)
            else (ok, r :: rest)

/-- Check one 8-byte `.adrpAdd` `FnMachInst` against `(w0, w1)` at `off` using a sorted
    relocation cursor `rs` positioned at `≤ off - 4`.
    Returns `(ok, rsAt4)` where `rsAt4` is advanced to `off + 4` (ready for `off + 8`). -/
@[expose] def checkFnMachInstWords2Cursor (rs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32)
    (mi : FnMachInst) : Bool × List RelocSite :=
  if !(decide (off % 4 = 0)) then (false, rs)
  else
    match mi.reloc with
    | .adrpAdd _ target addend rd =>
        match peekRelocAt off rs with
        | (r1?, rs1) =>
            match advanceRelocs (off + 4) rs1 with
            | [] => (false, [])
            | r2 :: rest2 =>
                let r2? := if r2.offset == off + 4 then some r2 else none
                let ok :=
                  match relaxableAdrpAddFromSites r1? r2? w0 w1 with
                  | some (rdBits, r) =>
                      (Reg.fromZRBits (rdBits.setWidth 5) == rd) &&
                      (r.target == target) &&
                      (r.addend == addend)
                  | none => false
                (ok, r2 :: rest2)
    | .gotPair _ target rd =>
        match peekRelocAt off rs with
        | (r1?, rs1) =>
            match advanceRelocs (off + 4) rs1 with
            | [] => (false, [])
            | r2 :: rest2 =>
                let r2? := if r2.offset == off + 4 then some r2 else none
                let ok :=
                  match relaxableGotPairFromSites r1? r2? w0 w1 with
                  | some (rdBits, r) =>
                      (Reg.fromZRBits (rdBits.setWidth 5) == rd) &&
                      (r.target == target) &&
                      (rd != .xzr)
                  | none => false
                (ok, r2 :: rest2)
    | _ => (false, rs)

/-- Check one 16-byte `.stackProbeLoop` `FnMachInst` against `(w0, w1, w2, w3)` at `off` using a
    sorted relocation cursor `rs` positioned at `≤ off - 4`.
    Returns `(ok, rsAt12)` where `rsAt12` is advanced to `off + 12` (ready for `off + 16`). -/
@[expose] def checkFnMachInstWords4Cursor (rs : List RelocSite) (off : Nat)
    (w0 w1 w2 w3 : BitVec 32) (mi : FnMachInst) : Bool × List RelocSite :=
  if !(decide (off % 4 = 0)) then (false, rs)
  else
    match mi.reloc with
    | .stackProbeLoop limReg stepPages strBeforeCmp =>
        let (r0?, rs0) := peekRelocAt off rs
        let (r1?, rs1) := peekRelocAt (off + 4) rs0
        let (r2?, rs2) := peekRelocAt (off + 8) rs1
        match advanceRelocs (off + 12) rs2 with
        | [] =>
            let ok := r0?.isNone && r1?.isNone && r2?.isNone &&
              checkStackProbeWords limReg stepPages strBeforeCmp w0 w1 w2 w3
            (ok, [])
        | r3 :: rest3 =>
            let r3None := !(r3.offset == off + 12)
            let ok := r0?.isNone && r1?.isNone && r2?.isNone && r3None &&
              checkStackProbeWords limReg stepPages strBeforeCmp w0 w1 w2 w3
            (ok, r3 :: rest3)
    | _ => (false, rs)

/-- Linear `O(|insts| + |rs|)` single-pass checker of a byte slice against `FnMachInst`s,
    threading a sorted relocation cursor `rs` positioned at `≤ off - 4`. -/
@[expose] def checkFnMachBytesCursor :
    List RelocSite → Nat → List (BitVec 8) → List FnMachInst → Bool
  | _, _, [], [] => true
  | rs, off, bs, mi :: miRest =>
      match mi.reloc with
      | .adrpAdd _ _ _ _ | .gotPair _ _ _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: bsRest =>
              match checkFnMachInstWords2Cursor rs off
                (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7) mi with
              | (true, rsNext) => checkFnMachBytesCursor rsNext (off + 8) bsRest miRest
              | (false, _) => false
          | _ => false
      | .stackProbeLoop _ _ _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 ::
            b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: bsRest =>
              match checkFnMachInstWords4Cursor rs off
                (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7)
                (word32Of4Bytes b8 b9 b10 b11) (word32Of4Bytes b12 b13 b14 b15) mi with
              | (true, rsNext) => checkFnMachBytesCursor rsNext (off + 16) bsRest miRest
              | (false, _) => false
          | _ => false
      | _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: bsRest =>
              match checkFnMachInstWordCursor rs off (word32Of4Bytes b0 b1 b2 b3) mi with
              | (true, rsNext) => checkFnMachBytesCursor rsNext (off + 4) bsRest miRest
              | (false, _) => false
          | _ => false
  | _, _, _, _ => false

theorem checkFnMachInstWordCursor_eq {orig rs : List RelocSite} {off : Nat} {w : BitVec 32}
    {mi : FnMachInst} (hinv : RelocCursorInv orig rs (off - 4)) :
    (checkFnMachInstWordCursor rs off w mi).1 = checkFnMachInstWord orig off w mi := by
  unfold checkFnMachInstWordCursor checkFnMachInstWord
  by_cases hmod : decide (off % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | adrpAdd _ _ _ _ | gotPair _ _ _ | stackProbeLoop _ _ _ => rfl
    | none =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | call26 _ target argCount retCount _ addend | call26Sret _ target argCount retCount _ addend =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | jump26 _ target argCount addend | jump26Sret _ target argCount addend =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | adrpPage _ target addend rd =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢
              have hnext : (peekRelocAt (off + 4) rest).1 = relocSiteAt orig (off + 4) :=
                peekRelocAt_fst_eq hcase.2 (by omega)
              simp only [hcase.1, hnext]
              rfl
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | addLo12 _ target addend rd rn =>
        by_cases hlt : decide (off < 4) = true
        · simp only [hlt, ↓reduceIte]
          have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
          cases h : advanceRelocs off rs with
          | nil => simp only [h] at hcase; simp [hcase]
          | cons r rest =>
              simp only [h] at hcase
              by_cases heq : (r.offset == off) = true
              · simp only [heq, ↓reduceIte] at hcase ⊢
                simp only [hcase.1, notRelaxableAddLo12FromPrev, notRelaxableAddLo12At, hlt, ↓reduceIte]
              · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
        · have hltf : decide (off < 4) = false := Bool.eq_false_iff.mpr hlt
          have hge4 : 4 ≤ off := by
            have : ¬ (off < 4) := by simpa [decide_eq_false_iff_not] using hltf
            omega
          simp only [hltf, Bool.false_eq_true, ↓reduceIte]
          have hprev : (peekRelocAt (off - 4) rs).1 = relocSiteAt orig (off - 4) :=
            peekRelocAt_fst_eq hinv (Nat.le_refl _)
          have hinv1 : RelocCursorInv orig (peekRelocAt (off - 4) rs).2 (off - 4 + 1) :=
            peekRelocAt_snd_inv hinv (Nat.le_refl _)
          have hcase := advanceRelocs_cases_relocSiteAt hinv1 (by omega : off - 4 + 1 ≤ off)
          cases h : advanceRelocs off (peekRelocAt (off - 4) rs).2 with
          | nil => simp only [h] at hcase; simp [hcase]
          | cons r rest =>
              simp only [h] at hcase
              by_cases heq : (r.offset == off) = true
              · simp only [heq, ↓reduceIte] at hcase ⊢
                simp only [hcase.1, notRelaxableAddLo12FromPrev, notRelaxableAddLo12At,
                  hltf, Bool.false_eq_true, ↓reduceIte, hprev]
                rfl
              · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | adrGotPage _ target rd =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢
              have hnext : (peekRelocAt (off + 4) rest).1 = relocSiteAt orig (off + 4) :=
                peekRelocAt_fst_eq hcase.2 (by omega)
              simp only [hcase.1, hnext]
              rfl
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | ld64GotLo12 _ target rt rn =>
        by_cases hlt : decide (off < 4) = true
        · simp only [hlt, ↓reduceIte]
          have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
          cases h : advanceRelocs off rs with
          | nil => simp only [h] at hcase; simp [hcase]
          | cons r rest =>
              simp only [h] at hcase
              by_cases heq : (r.offset == off) = true
              · simp only [heq, ↓reduceIte] at hcase ⊢
                simp only [hcase.1, notRelaxableGotLdrFromPrev, notRelaxableGotLdrAt, hlt, Bool.or_true, ↓reduceIte]
              · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
        · have hltf : decide (off < 4) = false := Bool.eq_false_iff.mpr hlt
          have hge4 : 4 ≤ off := by
            have : ¬ (off < 4) := by simpa [decide_eq_false_iff_not] using hltf
            omega
          simp only [hltf, Bool.false_eq_true, ↓reduceIte]
          have hprev : (peekRelocAt (off - 4) rs).1 = relocSiteAt orig (off - 4) :=
            peekRelocAt_fst_eq hinv (Nat.le_refl _)
          have hinv1 : RelocCursorInv orig (peekRelocAt (off - 4) rs).2 (off - 4 + 1) :=
            peekRelocAt_snd_inv hinv (Nat.le_refl _)
          have hcase := advanceRelocs_cases_relocSiteAt hinv1 (by omega : off - 4 + 1 ≤ off)
          cases h : advanceRelocs off (peekRelocAt (off - 4) rs).2 with
          | nil => simp only [h] at hcase; simp [hcase]
          | cons r rest =>
              simp only [h] at hcase
              by_cases heq : (r.offset == off) = true
              · simp only [heq, ↓reduceIte] at hcase ⊢
                simp only [hcase.1, notRelaxableGotLdrFromPrev, notRelaxableGotLdrAt,
                  hltf, Bool.or_false, hprev]
                rfl
              · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | ldstLo12 _ target addend kind =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil =>
            simp only [h] at hcase
            cases isLdstLo12Kind kind <;> cases Carbon.lo12RelocScale? kind <;> simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢
              cases isLdstLo12Kind kind <;> cases Carbon.lo12RelocScale? kind <;> simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢
              cases isLdstLo12Kind kind <;> cases Carbon.lo12RelocScale? kind <;> simp [hcase]
    | blr argCount retCount _ =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | tailBr argCount =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | adrAnchor anchorOff =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | jumpTable cases =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | selfCall _ argCount retCount _ _ =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
    | selfTailCall _ argCount _ =>
        have hcase := advanceRelocs_cases_relocSiteAt hinv (Nat.sub_le off 4)
        cases h : advanceRelocs off rs with
        | nil => simp only [h] at hcase; simp [hcase]
        | cons r rest =>
            simp only [h] at hcase
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte] at hcase ⊢; simp [hcase.1]
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase ⊢; simp [hcase]
  · have hf : decide (off % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf]

theorem checkFnMachInstWordCursor_snd_inv {orig rs : List RelocSite} {off : Nat} {w : BitVec 32}
    {mi : FnMachInst} (hinv : RelocCursorInv orig rs (off - 4))
    (hok : (checkFnMachInstWordCursor rs off w mi).1 = true) :
    RelocCursorInv orig (checkFnMachInstWordCursor rs off w mi).2 off := by
  unfold checkFnMachInstWordCursor at hok ⊢
  by_cases hmod : decide (off % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hok ⊢
    have hadv := hinv.advance (Nat.sub_le off 4)
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | adrpAdd _ _ _ _ | gotPair _ _ _ | stackProbeLoop _ _ _ => simp at hok
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
    | adrpPage _ _ _ _ | adrGotPage _ _ _ | blr _ _ _ | tailBr _
    | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ =>
        cases h : advanceRelocs off rs with
        | nil => rw [h] at hadv; exact hadv
        | cons r rest =>
            rw [h] at hadv
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte]; exact hadv
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte]; exact hadv
    | ldstLo12 _ _ _ kind =>
        cases h : advanceRelocs off rs with
        | nil => rw [h] at hadv; exact hadv
        | cons r rest =>
            rw [h] at hadv
            by_cases heq : (r.offset == off) = true
            · simp only [heq, ↓reduceIte]
              cases isLdstLo12Kind kind <;> cases Carbon.lo12RelocScale? kind <;> exact hadv
            · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
              simp only [hf, Bool.false_eq_true, ↓reduceIte]; exact hadv
    | addLo12 _ _ _ _ _ | ld64GotLo12 _ _ _ _ =>
        by_cases hlt : decide (off < 4) = true
        · simp only [hlt, ↓reduceIte]
          cases h : advanceRelocs off rs with
          | nil => rw [h] at hadv; exact hadv
          | cons r rest =>
              rw [h] at hadv
              by_cases heq : (r.offset == off) = true
              · simp only [heq, ↓reduceIte]; exact hadv
              · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte]; exact hadv
        · have hltf : decide (off < 4) = false := Bool.eq_false_iff.mpr hlt
          have hge4 : 4 ≤ off := by
            have : ¬ (off < 4) := by simpa [decide_eq_false_iff_not] using hltf
            omega
          simp only [hltf, Bool.false_eq_true, ↓reduceIte]
          have hinv1 := peekRelocAt_snd_inv hinv (Nat.le_refl _)
          have hadv1 := hinv1.advance (by omega : off - 4 + 1 ≤ off)
          cases h : advanceRelocs off (peekRelocAt (off - 4) rs).2 with
          | nil => rw [h] at hadv1; exact hadv1
          | cons r rest =>
              rw [h] at hadv1
              by_cases heq : (r.offset == off) = true
              · simp only [heq, ↓reduceIte]; exact hadv1
              · have hf : (r.offset == off) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte]; exact hadv1
  · have hf : decide (off % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf] at hok

theorem checkFnMachInstWords2Cursor_eq {orig rs : List RelocSite} {off : Nat} {w0 w1 : BitVec 32}
    {mi : FnMachInst} (hinv : RelocCursorInv orig rs (off - 4)) :
    (checkFnMachInstWords2Cursor rs off w0 w1 mi).1 = checkFnMachInstWords2 orig off w0 w1 mi := by
  unfold checkFnMachInstWords2Cursor checkFnMachInstWords2
  by_cases hmod : decide (off % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
    | adrpPage _ _ _ _ | addLo12 _ _ _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
    | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ | stackProbeLoop _ _ _ => rfl
    | adrpAdd _ target addend rd =>
        have hr1 : (peekRelocAt off rs).1 = relocSiteAt orig off :=
          peekRelocAt_fst_eq hinv (Nat.sub_le off 4)
        have hinv1 : RelocCursorInv orig (peekRelocAt off rs).2 (off + 1) :=
          peekRelocAt_snd_inv hinv (Nat.sub_le off 4)
        have hcase2 := advanceRelocs_cases_relocSiteAt hinv1 (by omega : off + 1 ≤ off + 4)
        cases h2 : advanceRelocs (off + 4) (peekRelocAt off rs).2 with
        | nil =>
            simp only [h2] at hcase2
            have hrelax : relaxableAdrpAddWords orig off w0 w1 = none := by
              unfold relaxableAdrpAddWords
              cases relocSiteAt orig off with
              | none => rfl
              | some r1 => by_cases hk : (r1.kind != .adrpHi21) = true <;> simp [hk, hcase2]
            simp [hrelax]
        | cons r2 rest2 =>
            simp only [h2] at hcase2
            have hr2 : (if r2.offset == off + 4 then some r2 else none) = relocSiteAt orig (off + 4) := by
              by_cases heq : (r2.offset == off + 4) = true
              · simp only [heq, ↓reduceIte] at hcase2 ⊢; exact hcase2.1.symm
              · have hf : (r2.offset == off + 4) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase2 ⊢; exact hcase2.symm
            dsimp only
            rw [hr1, hr2]
            rfl
    | gotPair _ target rd =>
        have hr1 : (peekRelocAt off rs).1 = relocSiteAt orig off :=
          peekRelocAt_fst_eq hinv (Nat.sub_le off 4)
        have hinv1 : RelocCursorInv orig (peekRelocAt off rs).2 (off + 1) :=
          peekRelocAt_snd_inv hinv (Nat.sub_le off 4)
        have hcase2 := advanceRelocs_cases_relocSiteAt hinv1 (by omega : off + 1 ≤ off + 4)
        cases h2 : advanceRelocs (off + 4) (peekRelocAt off rs).2 with
        | nil =>
            simp only [h2] at hcase2
            have hrelax : relaxableGotPairWords orig off w0 w1 = none := by
              unfold relaxableGotPairWords
              cases relocSiteAt orig off with
              | none => rfl
              | some r1 => by_cases hk : (r1.kind != .adrGotPage || r1.addend != 0) = true <;> simp [hk, hcase2]
            simp [hrelax]
        | cons r2 rest2 =>
            simp only [h2] at hcase2
            have hr2 : (if r2.offset == off + 4 then some r2 else none) = relocSiteAt orig (off + 4) := by
              by_cases heq : (r2.offset == off + 4) = true
              · simp only [heq, ↓reduceIte] at hcase2 ⊢; exact hcase2.1.symm
              · have hf : (r2.offset == off + 4) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase2 ⊢; exact hcase2.symm
            dsimp only
            rw [hr1, hr2]
            rfl
  · have hf : decide (off % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf]

theorem checkFnMachInstWords2Cursor_snd_inv {orig rs : List RelocSite} {off : Nat} {w0 w1 : BitVec 32}
    {mi : FnMachInst} (hinv : RelocCursorInv orig rs (off - 4))
    (hok : (checkFnMachInstWords2Cursor rs off w0 w1 mi).1 = true) :
    RelocCursorInv orig (checkFnMachInstWords2Cursor rs off w0 w1 mi).2 (off + 4) := by
  unfold checkFnMachInstWords2Cursor at hok ⊢
  by_cases hmod : decide (off % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hok ⊢
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
    | adrpPage _ _ _ _ | addLo12 _ _ _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
    | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ | stackProbeLoop _ _ _ => simp at hok
    | adrpAdd _ target addend rd | gotPair _ target rd =>
        have hinv1 := peekRelocAt_snd_inv hinv (Nat.sub_le off 4)
        have hadv2 := hinv1.advance (by omega : off + 1 ≤ off + 4)
        cases h2 : advanceRelocs (off + 4) (peekRelocAt off rs).2 with
        | nil => rw [h2] at hadv2; exact hadv2
        | cons r2 rest2 => rw [h2] at hadv2; exact hadv2
  · have hf : decide (off % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf] at hok

theorem checkFnMachInstWords4Cursor_eq {orig rs : List RelocSite} {off : Nat}
    {w0 w1 w2 w3 : BitVec 32} {mi : FnMachInst} (hinv : RelocCursorInv orig rs (off - 4)) :
    (checkFnMachInstWords4Cursor rs off w0 w1 w2 w3 mi).1 =
      checkFnMachInstWords4 orig off w0 w1 w2 w3 mi := by
  unfold checkFnMachInstWords4Cursor checkFnMachInstWords4
  by_cases hmod : decide (off % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
    | adrpAdd _ _ _ _ | adrpPage _ _ _ _ | addLo12 _ _ _ _ _
    | gotPair _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
    | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ => rfl
    | stackProbeLoop limReg stepPages strBeforeCmp =>
        have hr0 : (peekRelocAt off rs).1 = relocSiteAt orig off :=
          peekRelocAt_fst_eq hinv (Nat.sub_le off 4)
        have hinv0 : RelocCursorInv orig (peekRelocAt off rs).2 (off + 1) :=
          peekRelocAt_snd_inv hinv (Nat.sub_le off 4)
        have hr1 : (peekRelocAt (off + 4) (peekRelocAt off rs).2).1 = relocSiteAt orig (off + 4) :=
          peekRelocAt_fst_eq hinv0 (by omega)
        have hinv1 : RelocCursorInv orig (peekRelocAt (off + 4) (peekRelocAt off rs).2).2 (off + 5) :=
          peekRelocAt_snd_inv hinv0 (by omega)
        have hr2 : (peekRelocAt (off + 8) (peekRelocAt (off + 4) (peekRelocAt off rs).2).2).1 =
            relocSiteAt orig (off + 8) :=
          peekRelocAt_fst_eq hinv1 (by omega)
        have hinv2 : RelocCursorInv orig
            (peekRelocAt (off + 8) (peekRelocAt (off + 4) (peekRelocAt off rs).2).2).2 (off + 9) :=
          peekRelocAt_snd_inv hinv1 (by omega)
        have hcase3 := advanceRelocs_cases_relocSiteAt hinv2 (by omega : off + 9 ≤ off + 12)
        cases h3 : advanceRelocs (off + 12)
            (peekRelocAt (off + 8) (peekRelocAt (off + 4) (peekRelocAt off rs).2).2).2 with
        | nil =>
            simp only [h3] at hcase3
            dsimp only
            rw [hr0, hr1, hr2, hcase3]
            simp
        | cons r3 rest3 =>
            simp only [h3] at hcase3
            have hr3 : (!(r3.offset == off + 12)) = (relocSiteAt orig (off + 12)).isNone := by
              by_cases heq : (r3.offset == off + 12) = true
              · simp only [heq, ↓reduceIte] at hcase3 ⊢; simp [hcase3.1]
              · have hf : (r3.offset == off + 12) = false := Bool.eq_false_iff.mpr heq
                simp only [hf, Bool.false_eq_true, ↓reduceIte] at hcase3 ⊢; simp [hcase3]
            dsimp only
            rw [hr0, hr1, hr2, hr3]
  · have hf : decide (off % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf]

theorem checkFnMachInstWords4Cursor_snd_inv {orig rs : List RelocSite} {off : Nat}
    {w0 w1 w2 w3 : BitVec 32} {mi : FnMachInst} (hinv : RelocCursorInv orig rs (off - 4))
    (hok : (checkFnMachInstWords4Cursor rs off w0 w1 w2 w3 mi).1 = true) :
    RelocCursorInv orig (checkFnMachInstWords4Cursor rs off w0 w1 w2 w3 mi).2 (off + 12) := by
  unfold checkFnMachInstWords4Cursor at hok ⊢
  by_cases hmod : decide (off % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hok ⊢
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
    | adrpAdd _ _ _ _ | adrpPage _ _ _ _ | addLo12 _ _ _ _ _
    | gotPair _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
    | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ => simp at hok
    | stackProbeLoop limReg stepPages strBeforeCmp =>
        have hinv0 := peekRelocAt_snd_inv hinv (Nat.sub_le off 4)
        have hinv1 := peekRelocAt_snd_inv hinv0 (by omega : off + 1 ≤ off + 4)
        have hinv2 := peekRelocAt_snd_inv hinv1 (by omega : off + 5 ≤ off + 8)
        have hadv3 := hinv2.advance (by omega : off + 9 ≤ off + 12)
        cases h3 : advanceRelocs (off + 12)
            (peekRelocAt (off + 8) (peekRelocAt (off + 4) (peekRelocAt off rs).2).2).2 with
        | nil => rw [h3] at hadv3; exact hadv3
        | cons r3 rest3 => rw [h3] at hadv3; exact hadv3
  · have hf : decide (off % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf] at hok

theorem checkFnMachBytesCursor_eq (orig : List RelocSite) :
    ∀ (rs : List RelocSite) (off : Nat) (bs : List (BitVec 8)) (insts : List FnMachInst),
      RelocCursorInv orig rs (off - 4) →
      checkFnMachBytesCursor rs off bs insts = checkFnMachBytes orig off bs insts
  | _, _, [], [], _ => rfl
  | _, _, _ :: _, [], _ => rfl
  | rs, off, bs, mi :: miRest, hinv => by
      cases hrel : mi.reloc with
      | adrpAdd symId target addend rd | gotPair symId target rd =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: bsRest =>
              unfold checkFnMachBytesCursor checkFnMachBytes
              simp only [hrel]
              have heq := checkFnMachInstWords2Cursor_eq
                (w0 := word32Of4Bytes b0 b1 b2 b3) (w1 := word32Of4Bytes b4 b5 b6 b7)
                (mi := mi) hinv
              cases hres : checkFnMachInstWords2Cursor rs off
                (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7) mi with
              | mk ok rsNext =>
                  rw [hres] at heq
                  dsimp only at heq
                  cases ok with
                  | false => simp [← heq]
                  | true =>
                      simp only [← heq, Bool.true_and]
                      have hinvNext : RelocCursorInv orig rsNext (off + 4) := by
                        have h' := checkFnMachInstWords2Cursor_snd_inv hinv (by rw [hres])
                        simpa [hres] using h'
                      exact checkFnMachBytesCursor_eq orig rsNext (off + 8) bsRest miRest
                        (by simpa [show off + 8 - 4 = off + 4 by omega] using hinvNext)
          | [] | [_] | [_, _] | [_, _, _] | [_, _, _, _] | [_, _, _, _, _]
          | [_, _, _, _, _, _] | [_, _, _, _, _, _, _] =>
              unfold checkFnMachBytesCursor checkFnMachBytes; simp [hrel]
      | stackProbeLoop limReg stepPages strBeforeCmp =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 ::
            b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: bsRest =>
              unfold checkFnMachBytesCursor checkFnMachBytes
              simp only [hrel]
              have heq := checkFnMachInstWords4Cursor_eq
                (w0 := word32Of4Bytes b0 b1 b2 b3) (w1 := word32Of4Bytes b4 b5 b6 b7)
                (w2 := word32Of4Bytes b8 b9 b10 b11) (w3 := word32Of4Bytes b12 b13 b14 b15)
                (mi := mi) hinv
              cases hres : checkFnMachInstWords4Cursor rs off
                (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7)
                (word32Of4Bytes b8 b9 b10 b11) (word32Of4Bytes b12 b13 b14 b15) mi with
              | mk ok rsNext =>
                  rw [hres] at heq
                  dsimp only at heq
                  cases ok with
                  | false => simp [← heq]
                  | true =>
                      simp only [← heq, Bool.true_and]
                      have hinvNext : RelocCursorInv orig rsNext (off + 12) := by
                        have h' := checkFnMachInstWords4Cursor_snd_inv hinv (by rw [hres])
                        simpa [hres] using h'
                      exact checkFnMachBytesCursor_eq orig rsNext (off + 16) bsRest miRest
                        (by simpa [show off + 16 - 4 = off + 12 by omega] using hinvNext)
          | [] | [_] | [_, _] | [_, _, _] | [_, _, _, _] | [_, _, _, _, _]
          | [_, _, _, _, _, _] | [_, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _, _, _, _, _, _, _] =>
              unfold checkFnMachBytesCursor checkFnMachBytes; simp [hrel]
      | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
      | adrpPage _ _ _ _ | addLo12 _ _ _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
      | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: bsRest =>
              unfold checkFnMachBytesCursor checkFnMachBytes
              simp only [hrel]
              have heq := checkFnMachInstWordCursor_eq
                (w := word32Of4Bytes b0 b1 b2 b3) (mi := mi) hinv
              cases hres : checkFnMachInstWordCursor rs off
                (word32Of4Bytes b0 b1 b2 b3) mi with
              | mk ok rsNext =>
                  rw [hres] at heq
                  dsimp only at heq
                  cases ok with
                  | false => simp [← heq]
                  | true =>
                      simp only [← heq, Bool.true_and]
                      have hinvNext : RelocCursorInv orig rsNext off := by
                        have h' := checkFnMachInstWordCursor_snd_inv hinv (by rw [hres])
                        simpa [hres] using h'
                      exact checkFnMachBytesCursor_eq orig rsNext (off + 4) bsRest miRest
                        (by simpa [show off + 4 - 4 = off by omega] using hinvNext)
          | [] | [_] | [_, _] | [_, _, _] =>
              unfold checkFnMachBytesCursor checkFnMachBytes; simp [hrel]

/-- Check a single `FnMachBlock` against its exact byte slice `bs`.
    When `relocs` has strictly increasing `.offset`s, threads a linear `O(|b| + |relocs|)` cursor;
    otherwise falls back to `checkFnMachBytes` so soundness and completeness hold unconditionally. -/
@[expose] def checkFnMachBlockBytes (relocs : List RelocSite) (bs : List (BitVec 8))
    (b : FnMachBlock) : Bool :=
  if relocsStrictlySorted relocs then
    checkFnMachBytesCursor (advanceRelocs (b.startOff - 4) relocs)
      b.startOff bs (b.insts ++ b.term.toList)
  else
    checkFnMachBytes relocs b.startOff bs (b.insts ++ b.term.toList)

theorem checkFnMachBlockBytes_eq (relocs : List RelocSite) (bs : List (BitVec 8))
    (b : FnMachBlock) :
    checkFnMachBlockBytes relocs bs b =
      checkFnMachBytes relocs b.startOff bs (b.insts ++ b.term.toList) := by
  unfold checkFnMachBlockBytes
  split
  · rename_i hsorted
    exact checkFnMachBytesCursor_eq relocs (advanceRelocs (b.startOff - 4) relocs)
      b.startOff bs (b.insts ++ b.term.toList)
      ((RelocCursorInv.of_sorted hsorted).advance (Nat.zero_le _))
  · rfl

theorem checkFnMachInst_of_word {atom : CodeAtom} {pre post : List (BitVec 8)}
    {b0 b1 b2 b3 : BitVec 8} {mi : FnMachInst}
    (hbytes : atom.bytes = pre ++ b0 :: b1 :: b2 :: b3 :: post)
    (hchk : checkFnMachInstWord atom.relocs pre.length (word32Of4Bytes b0 b1 b2 b3) mi = true) :
    checkFnMachInst atom pre.length mi true = true := by
  have hlen : pre.length + 4 ≤ atom.bytes.length := by
    rw [hbytes]; simp only [List.length_append, List.length_cons]; omega
  have hw : word32OfBytesLE atom.bytes pre.length = word32Of4Bytes b0 b1 b2 b3 := by
    rw [hbytes]; exact word32OfBytesLE_append_cons4 pre b0 b1 b2 b3 post
  unfold checkFnMachInstWord at hchk
  by_cases hmod : decide (pre.length % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hchk
    have hbase : (decide (pre.length % 4 = 0) && decide (pre.length + mi.byteSize ≤ atom.bytes.length)) = true := by
      rcases mi with ⟨inst, rel⟩
      cases rel with
      | adrpAdd _ _ _ _ | gotPair _ _ _ | stackProbeLoop _ _ _ => simp at hchk
      | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
      | adrpPage _ _ _ _ | addLo12 _ _ _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
      | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ =>
        simp [FnMachInst.byteSize, hmod, hlen]
    unfold checkFnMachInst
    dsimp only
    rw [hbase]
    simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | adrpAdd _ _ _ _ | gotPair _ _ _ | stackProbeLoop _ _ _ => simp at hchk
    | none | blr _ _ _ | tailBr _ => simpa [hw] using hchk
    | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ => rw [hw]; exact hchk
    | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _ =>
      cases hr : relocSiteAt atom.relocs pre.length with
      | none => simp [hr] at hchk
      | some r =>
        simp only [hr, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk ⊢
        simpa [hw] using hchk
    | adrpPage _ _ _ _ | addLo12 _ _ _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _ =>
      cases hr : relocSiteAt atom.relocs pre.length with
      | none => simp [hr] at hchk
      | some r =>
        simpa [hr, hw] using hchk
    | ldstLo12 _ _ _ kind =>
      cases hk : isLdstLo12Kind kind with
      | false => simp [hk] at hchk
      | true =>
        cases hsc : Carbon.lo12RelocScale? kind with
        | none => simp [hk, hsc] at hchk
        | some scale =>
          cases hr : relocSiteAt atom.relocs pre.length with
          | none => simp [hk, hsc, hr] at hchk
          | some r =>
            simpa [hk, hsc, hr, hw] using hchk
  · have hf : decide (pre.length % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf] at hchk

theorem checkFnMachInst_of_words2 {atom : CodeAtom} {pre post : List (BitVec 8)}
    {b0 b1 b2 b3 b4 b5 b6 b7 : BitVec 8} {mi : FnMachInst}
    (hbytes : atom.bytes = pre ++ b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: post)
    (hchk : checkFnMachInstWords2 atom.relocs pre.length
      (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7) mi = true) :
    checkFnMachInst atom pre.length mi true = true := by
  have hlen : pre.length + 8 ≤ atom.bytes.length := by
    rw [hbytes]; simp only [List.length_append, List.length_cons]; omega
  have hw0 : word32OfBytesLE atom.bytes pre.length = word32Of4Bytes b0 b1 b2 b3 := by
    rw [hbytes]; exact word32OfBytesLE_append_cons4 pre b0 b1 b2 b3 (b4 :: b5 :: b6 :: b7 :: post)
  have hw1 : word32OfBytesLE atom.bytes (pre.length + 4) = word32Of4Bytes b4 b5 b6 b7 := by
    let pre' := pre ++ [b0, b1, b2, b3]
    have hlen' : pre'.length = pre.length + 4 := by simp [pre']
    have hbytes' : atom.bytes = pre' ++ b4 :: b5 :: b6 :: b7 :: post := by
      simpa [pre', List.append_assoc] using hbytes
    rw [← hlen', hbytes']
    exact word32OfBytesLE_append_cons4 pre' b4 b5 b6 b7 post
  have hadrp : relaxableAdrpAddAt atom pre.length =
      relaxableAdrpAddWords atom.relocs pre.length
        (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7) := by
    unfold relaxableAdrpAddAt relaxableAdrpAddWords
    rw [hw0, hw1]
  have hgot : relaxableGotPairAt atom pre.length =
      relaxableGotPairWords atom.relocs pre.length
        (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7) := by
    unfold relaxableGotPairAt relaxableGotPairWords
    rw [hw0, hw1]
  unfold checkFnMachInstWords2 at hchk
  by_cases hmod : decide (pre.length % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hchk
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
    | adrpPage _ _ _ _ | addLo12 _ _ _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
    | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ | stackProbeLoop _ _ _ => simp at hchk
    | adrpAdd symId target addend rd =>
      have hbase :
          (decide (pre.length % 4 = 0) &&
            decide (pre.length + FnMachInst.byteSize { inst := inst, reloc := .adrpAdd symId target addend rd } ≤ atom.bytes.length)) = true := by
        simp [FnMachInst.byteSize, hmod, hlen]
      unfold checkFnMachInst
      dsimp only
      rw [hbase]
      simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte, hadrp]
      exact hchk
    | gotPair symId target rd =>
      have hbase :
          (decide (pre.length % 4 = 0) &&
            decide (pre.length + FnMachInst.byteSize { inst := inst, reloc := .gotPair symId target rd } ≤ atom.bytes.length)) = true := by
        simp [FnMachInst.byteSize, hmod, hlen]
      unfold checkFnMachInst
      dsimp only
      rw [hbase]
      simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte, hgot]
      exact hchk
  · have hf : decide (pre.length % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf] at hchk

theorem checkFnMachInst_of_words4 {atom : CodeAtom} {pre post : List (BitVec 8)}
    {b0 b1 b2 b3 b4 b5 b6 b7 b8 b9 b10 b11 b12 b13 b14 b15 : BitVec 8} {mi : FnMachInst}
    (hbytes : atom.bytes =
      pre ++ b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 ::
      b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: post)
    (hchk : checkFnMachInstWords4 atom.relocs pre.length
      (word32Of4Bytes b0 b1 b2 b3) (word32Of4Bytes b4 b5 b6 b7)
      (word32Of4Bytes b8 b9 b10 b11) (word32Of4Bytes b12 b13 b14 b15) mi = true) :
    checkFnMachInst atom pre.length mi true = true := by
  have hlen : pre.length + 16 ≤ atom.bytes.length := by
    rw [hbytes]; simp only [List.length_append, List.length_cons]; omega
  have hw0 : word32OfBytesLE atom.bytes pre.length = word32Of4Bytes b0 b1 b2 b3 := by
    rw [hbytes]
    exact word32OfBytesLE_append_cons4 pre b0 b1 b2 b3
      (b4 :: b5 :: b6 :: b7 :: b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: post)
  have hw1 : word32OfBytesLE atom.bytes (pre.length + 4) = word32Of4Bytes b4 b5 b6 b7 := by
    let pre' := pre ++ [b0, b1, b2, b3]
    have hlen' : pre'.length = pre.length + 4 := by simp [pre']
    have hbytes' : atom.bytes =
        pre' ++ b4 :: b5 :: b6 :: b7 :: b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: post := by
      simpa [pre', List.append_assoc] using hbytes
    rw [← hlen', hbytes']
    exact word32OfBytesLE_append_cons4 pre' b4 b5 b6 b7
      (b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: post)
  have hw2 : word32OfBytesLE atom.bytes (pre.length + 8) = word32Of4Bytes b8 b9 b10 b11 := by
    let pre' := pre ++ [b0, b1, b2, b3, b4, b5, b6, b7]
    have hlen' : pre'.length = pre.length + 8 := by simp [pre']
    have hbytes' : atom.bytes =
        pre' ++ b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: post := by
      simpa [pre', List.append_assoc] using hbytes
    rw [← hlen', hbytes']
    exact word32OfBytesLE_append_cons4 pre' b8 b9 b10 b11 (b12 :: b13 :: b14 :: b15 :: post)
  have hw3 : word32OfBytesLE atom.bytes (pre.length + 12) = word32Of4Bytes b12 b13 b14 b15 := by
    let pre' := pre ++ [b0, b1, b2, b3, b4, b5, b6, b7, b8, b9, b10, b11]
    have hlen' : pre'.length = pre.length + 12 := by simp [pre']
    have hbytes' : atom.bytes = pre' ++ b12 :: b13 :: b14 :: b15 :: post := by
      simpa [pre', List.append_assoc] using hbytes
    rw [← hlen', hbytes']
    exact word32OfBytesLE_append_cons4 pre' b12 b13 b14 b15 post
  unfold checkFnMachInstWords4 at hchk
  by_cases hmod : decide (pre.length % 4 = 0) = true
  · simp only [hmod, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hchk
    rcases mi with ⟨inst, rel⟩
    cases rel with
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
    | adrpAdd _ _ _ _ | adrpPage _ _ _ _ | addLo12 _ _ _ _ _
    | gotPair _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
    | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ => simp at hchk
    | stackProbeLoop limReg stepPages strBeforeCmp =>
      have hbase :
          (decide (pre.length % 4 = 0) &&
            decide (pre.length + FnMachInst.byteSize
              { inst := inst, reloc := .stackProbeLoop limReg stepPages strBeforeCmp } ≤ atom.bytes.length)) = true := by
        simp [FnMachInst.byteSize, hmod, hlen]
      unfold checkFnMachInst
      dsimp only
      rw [hbase]
      simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte, hw0, hw1, hw2, hw3]
      exact hchk
  · have hf : decide (pre.length % 4 = 0) = false := Bool.eq_false_iff.mpr hmod
    simp [hf] at hchk

theorem checkFnMachInsts_append {atom : CodeAtom} {allowGot : Bool} :
    ∀ (off : Nat) (xs ys : List FnMachInst),
      checkFnMachInsts atom off (xs ++ ys) allowGot =
        (checkFnMachInsts atom off xs allowGot &&
         checkFnMachInsts atom (off + fnMachInstsByteLen xs) ys allowGot)
  | off, [], ys => by simp [checkFnMachInsts, fnMachInstsByteLen]
  | off, mi :: rest, ys => by
      simp only [List.cons_append, checkFnMachInsts, fnMachInstsByteLen, Bool.and_assoc]
      rw [checkFnMachInsts_append (off + mi.byteSize) rest ys]
      have hoff : off + mi.byteSize + fnMachInstsByteLen rest = off + (mi.byteSize + fnMachInstsByteLen rest) := by
        omega
      rw [hoff]

theorem checkFnMachBytes_sound {atom : CodeAtom} :
    ∀ (pre bs post : List (BitVec 8)) (insts : List FnMachInst),
      atom.bytes = pre ++ bs ++ post →
      checkFnMachBytes atom.relocs pre.length bs insts = true →
      checkFnMachInsts atom pre.length insts true = true
  | _, [], _, [], _, _ => rfl
  | _, _ :: _, _, [], _, hchk => by simp [checkFnMachBytes] at hchk
  | pre, bs, post, mi :: miRest, hbytes, hchk => by
      rcases mi with ⟨inst, rel⟩
      cases rel with
      | adrpAdd symId target addend rd | gotPair symId target rd =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: bsRest =>
              unfold checkFnMachBytes at hchk
              dsimp only at hchk
              have ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hchk
              unfold checkFnMachInsts
              refine Bool.and_eq_true _ _ |>.mpr ⟨?_, ?_⟩
              · exact checkFnMachInst_of_words2 (by simpa [List.append_assoc] using hbytes) h1
              · let pre' := pre ++ [b0, b1, b2, b3, b4, b5, b6, b7]
                have hlen' : pre'.length = pre.length + 8 := by simp [pre']
                have hbytes' : atom.bytes = pre' ++ bsRest ++ post := by
                  simpa [pre', List.append_assoc] using hbytes
                dsimp only [FnMachInst.byteSize]
                rw [← hlen']
                exact checkFnMachBytes_sound pre' bsRest post miRest hbytes' (by rwa [hlen'])
          | [] | [_] | [_, _] | [_, _, _] | [_, _, _, _] | [_, _, _, _, _]
          | [_, _, _, _, _, _] | [_, _, _, _, _, _, _] =>
              simp [checkFnMachBytes] at hchk
      | stackProbeLoop limReg stepPages strBeforeCmp =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 ::
            b8 :: b9 :: b10 :: b11 :: b12 :: b13 :: b14 :: b15 :: bsRest =>
              unfold checkFnMachBytes at hchk
              dsimp only at hchk
              have ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hchk
              unfold checkFnMachInsts
              refine Bool.and_eq_true _ _ |>.mpr ⟨?_, ?_⟩
              · exact checkFnMachInst_of_words4 (by simpa [List.append_assoc] using hbytes) h1
              · let pre' := pre ++ [b0, b1, b2, b3, b4, b5, b6, b7, b8, b9, b10, b11, b12, b13, b14, b15]
                have hlen' : pre'.length = pre.length + 16 := by simp [pre']
                have hbytes' : atom.bytes = pre' ++ bsRest ++ post := by
                  simpa [pre', List.append_assoc] using hbytes
                dsimp only [FnMachInst.byteSize]
                rw [← hlen']
                exact checkFnMachBytes_sound pre' bsRest post miRest hbytes' (by rwa [hlen'])
          | [] | [_] | [_, _] | [_, _, _] | [_, _, _, _] | [_, _, _, _, _]
          | [_, _, _, _, _, _] | [_, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _, _, _, _, _] | [_, _, _, _, _, _, _, _, _, _, _, _, _, _]
          | [_, _, _, _, _, _, _, _, _, _, _, _, _, _, _] =>
              simp [checkFnMachBytes] at hchk
      | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | jump26 _ _ _ _ | jump26Sret _ _ _ _
      | adrpPage _ _ _ _ | addLo12 _ _ _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
      | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | selfTailCall _ _ _ =>
          match bs with
          | b0 :: b1 :: b2 :: b3 :: bsRest =>
              unfold checkFnMachBytes at hchk
              dsimp only at hchk
              have ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hchk
              unfold checkFnMachInsts
              refine Bool.and_eq_true _ _ |>.mpr ⟨?_, ?_⟩
              · exact checkFnMachInst_of_word (by simpa [List.append_assoc] using hbytes) h1
              · let pre' := pre ++ [b0, b1, b2, b3]
                have hlen' : pre'.length = pre.length + 4 := by simp [pre']
                have hbytes' : atom.bytes = pre' ++ bsRest ++ post := by
                  simpa [pre', List.append_assoc] using hbytes
                dsimp only [FnMachInst.byteSize]
                rw [← hlen']
                exact checkFnMachBytes_sound pre' bsRest post miRest hbytes' (by rwa [hlen'])
          | [] | [_] | [_, _] | [_, _, _] =>
              simp [checkFnMachBytes] at hchk

theorem checkFnMachBlock_of_bytes {atom : CodeAtom} {pre bs post : List (BitVec 8)} {b : FnMachBlock}
    (hbytes : atom.bytes = pre ++ bs ++ post)
    (hoff : b.startOff = pre.length)
    (hchk : checkFnMachBlockBytes atom.relocs bs b = true) :
    checkFnMachBlock atom b true = true := by
  rw [checkFnMachBlockBytes_eq] at hchk
  rw [hoff] at hchk
  have hall := checkFnMachBytes_sound pre bs post (b.insts ++ b.term.toList) hbytes hchk
  rw [checkFnMachInsts_append] at hall
  have ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hall
  unfold checkFnMachBlock
  rw [hoff]
  refine Bool.and_eq_true _ _ |>.mpr ⟨h1, ?_⟩
  cases ht : b.term with
  | none => rfl
  | some t =>
      simp only [ht, Option.toList_some, checkFnMachInsts, Bool.and_true] at h2
      exact h2

theorem checkFnMachBlocks_of_gapped {atom : CodeAtom}
    (pre : List (BitVec 8))
    (chunks : List (List (BitVec 8) × List (BitVec 8)))
    (tail : List (BitVec 8)) (blocks : List FnMachBlock)
    (hbytes : atom.bytes = pre ++ (chunks.flatMap fun p => p.1 ++ p.2) ++ tail)
    (hoffs : chunksMatchStartOffs pre.length chunks blocks = true)
    (hfor : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks blocks) :
    checkFnMachBlocks atom blocks true = true := by
  induction hfor generalizing pre with
  | nil => rfl
  | @cons p b chs blks hblk hrest ih =>
      rcases p with ⟨gap, bs⟩
      unfold chunksMatchStartOffs at hoffs
      have ⟨hboff, hoffs'⟩ := Bool.and_eq_true _ _ |>.mp hoffs
      have hboff_eq : b.startOff = (pre ++ gap).length := by
        rw [List.length_append]; exact beq_iff_eq.mp hboff
      have hbytes1 : atom.bytes = (pre ++ gap) ++ bs ++ ((chs.flatMap fun p => p.1 ++ p.2) ++ tail) := by
        rw [List.flatMap_cons] at hbytes
        simp only [List.append_assoc] at hbytes ⊢
        exact hbytes
      have hb_ok := checkFnMachBlock_of_bytes hbytes1 hboff_eq hblk
      unfold checkFnMachBlocks
      refine Bool.and_eq_true _ _ |>.mpr ⟨hb_ok, ?_⟩
      let pre' := pre ++ gap ++ bs
      have hlen' : pre'.length = pre.length + gap.length + bs.length := by
        simp only [pre', List.length_append, Nat.add_assoc]
      have hbytes' : atom.bytes = pre' ++ (chs.flatMap fun p => p.1 ++ p.2) ++ tail := by
        rw [List.flatMap_cons] at hbytes
        simp only [pre', List.append_assoc] at hbytes ⊢
        exact hbytes
      exact ih pre' hbytes' (by rw [hlen']; exact hoffs')

/-! ## 3. Per-Block `liftFnBlockFast` & `List.Forall₂` Composer -/

/-- Find the `BlockId` in a compact `offs : List Nat` whose entry equals `targetOff`. -/
@[expose] def findBlockIdxByOffAux (targetOff : Nat) : Nat → List Nat → Option Nat
  | _, [] => none
  | idx, o :: rest => if o == targetOff then some idx else findBlockIdxByOffAux targetOff (idx + 1) rest

@[expose] def findBlockIdxByOff (offs : List Nat) (targetOff : Nat) : Option Nat :=
  findBlockIdxByOffAux targetOff 0 offs

theorem findBlockIdxByOffAux_map (targetOff : Nat) :
    ∀ (idx : Nat) (bs : List FnMachBlock),
      findBlockIdxByOffAux targetOff idx (bs.map (·.startOff)) = findFnBlockByOffAux targetOff idx bs
  | _, [] => rfl
  | idx, b :: rest => by
      simp only [List.map_cons, findBlockIdxByOffAux, findFnBlockByOffAux]
      split
      · rfl
      · exact findBlockIdxByOffAux_map targetOff (idx + 1) rest

theorem findBlockIdxByOff_map (m : FnMachCFG) (targetOff : Nat) :
    findBlockIdxByOff (m.blocks.map (·.startOff)) targetOff = m.findBlockByOff targetOff :=
  findBlockIdxByOffAux_map targetOff 0 m.blocks

@[expose] def resolveFnBranchTargetFast (offs : List Nat) (pcOff : Nat) (imm : BitVec 64) : Option Nat :=
  findBlockIdxByOff offs (BitVec.ofNat 64 pcOff + imm).toNat

/-- Lightweight terminator lifter taking only `offs : List Nat` instead of the full `FnMachCFG`. -/
@[expose] def liftFnTermFast (offs : List Nat) (hints : FnHints) (st : FnLiftState) (termOff : Nat)
    (term? : Option FnMachInst) (flavor : Carbon.AbiFlavor := .sysv) : Option (Term × FnLiftState) :=
  match term? with
  | none => do
      let tgt ← findBlockIdxByOff offs termOff
      let (args, st1) ← liftFnJumpArgs hints st tgt
      some (.jump tgt args, st1)
  | some mi =>
      match mi.reloc with
      | .none =>
          match mi.inst with
          | .ret (.gpr 30#5) => do
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              let (retIds, st1) ← liftFnReadRetRegs hints.layout st hints.retRegs
              some (.ret (retIds.map (toDeBruijn st1.nextId)), st1)
          | .b imm => do
              let tgt ← resolveFnBranchTargetFast offs termOff imm
              let (args, st1) ← liftFnJumpArgs hints st tgt
              some (.jump tgt args, st1)
          | .bCond cond imm => do
              let fId ← st.flags
              let tBid ← resolveFnBranchTargetFast offs termOff imm
              let fBid ← findBlockIdxByOff offs (termOff + 4)
              let (tArgs, st1) ← liftFnJumpArgs hints st tBid
              let (fArgs, st2) ← liftFnJumpArgs hints st1 fBid
              let shift := st2.nextId - st1.nextId
              let tArgsShifted := tArgs.map (fun d => d + shift)
              some (.condBr (.flags cond (toDeBruijn st2.nextId fId)) tBid tArgsShifted fBid fArgs, st2)
          | .cbz w isNonZero rt imm => do
              let (vId, st0) ← st.readRegW hints.layout w rt
              let tBid ← resolveFnBranchTargetFast offs termOff imm
              let fBid ← findBlockIdxByOff offs (termOff + 4)
              let (tArgs, st1) ← liftFnJumpArgs hints st0 tBid
              let (fArgs, st2) ← liftFnJumpArgs hints st1 fBid
              let shift := st2.nextId - st1.nextId
              let tArgsShifted := tArgs.map (fun d => d + shift)
              let c : Cond := match w, isNonZero with
                | .W64, false => .eqZero64 (toDeBruijn st2.nextId vId)
                | .W64, true  => .neZero64 (toDeBruijn st2.nextId vId)
                | .W32, false => .eqZero32 (toDeBruijn st2.nextId vId)
                | .W32, true  => .neZero32 (toDeBruijn st2.nextId vId)
              some (.condBr c tBid tArgsShifted fBid fArgs, st2)
          | .tbz _ isNonZero rt bit imm => do
              let (vId, st0) ← st.readReg64 hints.layout rt
              let tBid ← resolveFnBranchTargetFast offs termOff imm
              let fBid ← findBlockIdxByOff offs (termOff + 4)
              let (tArgs, st1) ← liftFnJumpArgs hints st0 tBid
              let (fArgs, st2) ← liftFnJumpArgs hints st1 fBid
              let shift := st2.nextId - st1.nextId
              let tArgsShifted := tArgs.map (fun d => d + shift)
              let c : Cond := match isNonZero with
                | false => .bitZero64 (toDeBruijn st2.nextId vId) bit
                | true  => .bitOne64 (toDeBruijn st2.nextId vId) bit
              some (.condBr c tBid tArgsShifted fBid fArgs, st2)
          | _ => none
      | .tailBr argCount =>
          match mi.inst with
          | .br rn => do
              if rn == .sp then none
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              let (targetId, st1) ← st.readReg64 hints.layout rn
              let (argIds, st2) ← liftCallArgsAux hints.layout 0 argCount st1
              let dbTarget := toDeBruijn st2.nextId targetId
              let dbArgs := argIds.map (toDeBruijn st2.nextId)
              some (.tailCallIndirect dbTarget dbArgs, st2)
          | _ => none
      | .jump26 symId _ argCount _ =>
          match mi.inst with
          | .b imm => do
              if imm != 0#64 then none
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st
              some (.tailCall symId (argIds.map (toDeBruijn st1.nextId)), st1)
          | _ => none
      | .jump26Sret symId _ argCount _ =>
          match mi.inst with
          | .b imm => do
              if imm != 0#64 then none
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              let (x8Id, st0) ← st.readReg64 hints.layout (.gpr 8#5)
              let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st0
              some (.tailCall symId ((x8Id :: argIds).map (toDeBruijn st1.nextId)), st1)
          | _ => none
      | .selfTailCall symId argCount isSret =>
          match mi.inst with
          | .b _ => do
              if st.spOff != 0 then none
              if !checkAllCalleeRestored st flavor then none
              if !decide (argCount ≤ 8) then none
              if !isStandardRetRegs hints.retRegs then none
              if isSret then
                let (x8Id, st0) ← st.readReg64 hints.layout (.gpr 8#5)
                let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st0
                some (.tailCall symId ((x8Id :: argIds).map (toDeBruijn st1.nextId)), st1)
              else
                let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st
                some (.tailCall symId (argIds.map (toDeBruijn st1.nextId)), st1)
          | _ => none
      | .call26 symId _ argCount retCount _ _ => do
          if st.spOff != -(Int.ofNat hints.layout.frameSize) then none
          if !decide (argCount ≤ 8) || !decide (retCount ≤ 2) then none
          let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st
          some (.callNoRet symId (argIds.map (toDeBruijn st1.nextId)), st1)
      | .call26Sret symId _ argCount retCount _ _ => do
          if st.spOff != -(Int.ofNat hints.layout.frameSize) then none
          if !decide (argCount ≤ 8) || !decide (retCount ≤ 2) then none
          let (x8Id, st0) ← st.readReg64 hints.layout (.gpr 8#5)
          let (argIds, st1) ← liftCallArgsAux hints.layout 0 argCount st0
          some (.callNoRet symId ((x8Id :: argIds).map (toDeBruijn st1.nextId)), st1)
      | .jumpTable cases =>
          match mi.inst with
          | .br rn => do
              if rn == .sp || rn == .xzr then none
              if cases.isEmpty then none
              match st.readGpr rn with
              | some (.codeTarget anchorOff offId shift) => do
                  let (rawArms, stEnd) ← liftFnSwitchArmsAux (findBlockIdxByOff offs) hints anchorOff shift st cases
                  let arms := shiftSwitchArms stEnd.nextId rawArms
                  some (.switch (toDeBruijn stEnd.nextId offId) arms, stEnd)
              | _ => none
          | _ => none
      | _ => none

/-- Check that a terminator's `.jump26` / `.jump26Sret` / `.selfTailCall` symbol signature matches the caller's `retCount`. -/
@[expose] def checkFnTermJump26Sig (symSigs : List (TargetRef × Nat × Nat)) (retCount : Nat)
    (term? : Option FnMachInst) : Bool :=
  match term? with
  | some { reloc := .jump26 symId target argCount addend, .. }
  | some { reloc := .jump26Sret symId target argCount addend, .. } =>
      symSigs[symId]? == some (effectiveCallTarget target addend, argCount, retCount)
  | some { reloc := .selfTailCall symId argCount _, .. } =>
      match symSigs[symId]? with
      | some (_, ac, rc) => (ac == argCount) && (rc == retCount)
      | none => false
  | _ => true

/-- Check all block terminators' `.jump26` symbol signatures match `retCount`. -/
@[expose] def checkFnBlocksJump26Sigs (symSigs : List (TargetRef × Nat × Nat)) (retCount : Nat) :
    List FnMachBlock → Bool
  | [] => true
  | b :: rest =>
      checkFnTermJump26Sig symSigs retCount b.term &&
      checkFnBlocksJump26Sigs symSigs retCount rest

/-- Lightweight single-block lifter taking `offs : List Nat` instead of the full `FnMachCFG`. -/
@[expose] def liftFnBlockFast (offs : List Nat) (hints : FnHints) (bid : Nat) (b : FnMachBlock)
    (flavor : Carbon.AbiFlavor := .sysv) :
    Option BasicBlock := do
  let bin ← hints.blockIns[bid]?
  let (st0, paramTys) ← initFnBlockState hints.layout bin
  if b.isUnreachable then
    some { params := paramTys, ops := [], term := .unreachable }
  else
    let st1 ← liftFnInsts hints.layout st0 b.insts flavor
    let termOff := b.startOff + fnMachInstsByteLen b.insts
    let (irTerm, st2) ← liftFnTermFast offs hints st1 termOff b.term flavor
    some { params := paramTys, ops := st2.revOps.reverse, term := irTerm }

theorem liftFnTermFast_eq (m : FnMachCFG) (hints : FnHints) (st : FnLiftState) (termOff : Nat)
    (term? : Option FnMachInst) (flavor : Carbon.AbiFlavor := .sysv)
    (hjump : checkFnTermJump26Sig m.symSigs hints.retRegs.length term? = true) :
    liftFnTermFast (m.blocks.map (·.startOff)) hints st termOff term? flavor =
      liftFnTerm m hints st termOff term? flavor := by
  have hfn : findBlockIdxByOff (m.blocks.map (·.startOff)) = m.findBlockByOff :=
    funext (findBlockIdxByOff_map m)
  unfold liftFnTermFast liftFnTerm resolveFnBranchTargetFast resolveFnBranchTarget
  rw [hfn]
  cases term? with
  | none => rfl
  | some mi =>
    rcases mi with ⟨inst, reloc⟩
    cases reloc with
    | jump26 symId target argCount addend | jump26Sret symId target argCount addend =>
      have hsig : (m.symSigs[symId]? != some (effectiveCallTarget target addend, argCount, hints.retRegs.length)) = false := by
        simp only [checkFnTermJump26Sig, beq_iff_eq] at hjump
        simp [hjump]
      cases inst <;> simp [hsig]
    | selfTailCall symId argCount isSret =>
      simp only [checkFnTermJump26Sig] at hjump
      cases hget : m.symSigs[symId]? with
      | none => simp [hget] at hjump
      | some s =>
        rcases s with ⟨t, ac, rc⟩
        simp only [hget, Bool.and_eq_true, beq_iff_eq] at hjump
        cases inst <;> simp [hget, hjump.1, hjump.2]
    | none | call26 _ _ _ _ _ _ | call26Sret _ _ _ _ _ _ | adrpAdd _ _ _ _ | adrpPage _ _ _ _ | addLo12 _ _ _ _ _
    | gotPair _ _ _ | adrGotPage _ _ _ | ld64GotLo12 _ _ _ _
    | ldstLo12 _ _ _ _ | blr _ _ _ | tailBr _ | adrAnchor _ | jumpTable _ | selfCall _ _ _ _ _ | stackProbeLoop _ _ _ => rfl

theorem liftFnBlockFast_eq (m : FnMachCFG) (hints : FnHints) (bid : Nat) (b : FnMachBlock)
    (flavor : Carbon.AbiFlavor := .sysv)
    (hjump : checkFnTermJump26Sig m.symSigs hints.retRegs.length b.term = true) :
    liftFnBlockFast (m.blocks.map (·.startOff)) hints bid b flavor =
      liftFnBlock m hints bid b flavor := by
  unfold liftFnBlockFast liftFnBlock
  cases b.isUnreachable with
  | true => rfl
  | false => simp only [Bool.false_eq_true, ↓reduceIte, liftFnTermFast_eq m hints _ _ b.term flavor hjump]

theorem liftFnBlocks_of_forall2 {m : FnMachCFG} {hints : FnHints} {offs : List Nat}
    {flavor : Carbon.AbiFlavor}
    (hoffs : offs = m.blocks.map (·.startOff)) :
    ∀ {idx : Nat} {bs : List FnMachBlock} {irs : List BasicBlock},
      checkFnBlocksJump26Sigs m.symSigs hints.retRegs.length bs = true →
      ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 flavor == some ir) = true)
        (bs.zipIdx idx) irs →
      liftFnBlocks m hints idx bs flavor = some irs
  | _, [], [], _, .nil => rfl
  | idx, b :: bs, ir :: irs, hjs, .cons h1 hrest => by
      simp only [checkFnBlocksJump26Sigs, Bool.and_eq_true] at hjs
      have h1' : liftFnBlock m hints idx b flavor = some ir := by
        rw [← liftFnBlockFast_eq m hints idx b flavor hjs.1, ← hoffs]
        exact beq_iff_eq.mp h1
      unfold liftFnBlocks
      rw [h1', liftFnBlocks_of_forall2 hoffs hjs.2 hrest]
      rfl

/-! ## 4. Master Per-Block Certificate Composer -/

/-- Cheap linear metadata check accompanying per-block `decide +kernel` certificates. -/
@[expose] def checkFnCertMeta (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat) : Bool :=
  decide (Nat.max atom.align 4 % 4 = 0) &&
  eqBytesGapped atom.bytes chunks tail &&
  chunksMatchStartOffs 0 chunks m.blocks &&
  checkFnMachBlocksSym m.symSigs m.blocks m.sretSyms (some atom.id) &&
  checkFnBlocksJump26Sigs m.symSigs hints.retRegs.length m.blocks &&
  hints.layout.checkValid &&
  (hints.blockIns.length == m.blocks.length) &&
  (offs == m.blocks.map (·.startOff)) &&
  (match hints.blockIns[m.entry]?, m.blocks[m.entry]? with
   | some entryBin, some entryMb =>
       (entryMb.startOff == m.entryOff) &&
       checkEntryBin entryBin &&
       (fn.name == "") &&
       (fn.entry == m.entry) &&
       (fn.params == entryBin.ssaLocs.map Prod.snd) &&
       (fn.retTys == hints.retRegs.map Prod.snd) &&
       (fn.allocas == hints.layout.allocaSizes)
   | _, _ => false)

/-- Assemble a full `checkFnDecompiledGotAt atom m hints fn flavor = true` certificate (allowing
    GOT-slot relocations and arbitrary `m.entryOff`) from:
    1. One linear `O(N)` metadata + byte-chunk equality check (`checkFnCertMeta`),
    2. Independent per-block `O(|b|)` machine-code certificates (`checkFnMachBlockBytes`), and
    3. Independent per-block `O(|b|)` lifting certificates (`liftFnBlockFast`). -/
theorem checkFnDecompiledGotAtFor_of_perBlock (flavor : Carbon.AbiFlavor)
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn}
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat)
    (hmeta : checkFnCertMeta atom m hints fn chunks tail offs = true)
    (hmach : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks m.blocks)
    (hlift : ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 flavor == some ir) = true)
      (m.blocks.zipIdx 0) fn.blocks) :
    checkFnDecompiledGotAt atom m hints fn flavor = true := by
  unfold checkFnCertMeta at hmeta
  simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hmeta
  obtain ⟨⟨⟨⟨⟨⟨⟨⟨halign, hbytes⟩, hoffs_chk⟩, hsym⟩, hjump26⟩, hlay⟩, hblen⟩, hoffs_eq⟩, hentry⟩ := hmeta
  cases hbin : hints.blockIns[m.entry]? with
  | none => simp [hbin] at hentry
  | some entryBin =>
      cases hmb : m.blocks[m.entry]? with
      | none => simp [hbin, hmb] at hentry
      | some entryMb =>
          simp only [hbin, hmb, Bool.and_eq_true, beq_iff_eq] at hentry
          obtain ⟨⟨⟨⟨⟨⟨hstart0, hchkEntry⟩, hname⟩, hent⟩, hparams⟩, hret⟩, halloc⟩ := hentry
          have hbytes_eq : atom.bytes = [] ++ (chunks.flatMap fun p => p.1 ++ p.2) ++ tail := by
            simpa using eqBytesGapped_eq hbytes
          have hblks_ok : checkFnMachBlocks atom m.blocks true = true :=
            checkFnMachBlocks_of_gapped [] chunks tail m.blocks hbytes_eq hoffs_chk hmach
          have hmach_ok : checkFnMachAtom atom m true = true := by
            unfold checkFnMachAtom
            simp [halign, hblks_ok, hsym]
          have hlift_blks : liftFnBlocks m hints 0 m.blocks flavor = some fn.blocks :=
            liftFnBlocks_of_forall2 hoffs_eq hjump26 hlift
          have hfn_eq : IRFn.mk "" m.entry (entryBin.ssaLocs.map Prod.snd)
              (hints.retRegs.map Prod.snd) hints.layout.allocaSizes fn.blocks = fn := by
            cases fn
            simp only [IRFn.mk.injEq] at *
            exact ⟨hname.symm, hent.symm, hparams.symm, hret.symm, halloc.symm, trivial⟩
          have hlift_ok : liftFnAt m hints flavor = some fn := by
            unfold liftFnAt
            simp [hlay, hblen, hbin, hmb, hstart0, hchkEntry, hlift_blks, hfn_eq]
          unfold checkFnDecompiledGotAt
          simp [hmach_ok, hlift_ok]

/-- Assemble a full `checkFnDecompiledAt atom m hints fn flavor = true` certificate (arbitrary
    `m.entryOff`, no GOT-slot relocations). -/
theorem checkFnDecompiledAtFor_of_perBlock (flavor : Carbon.AbiFlavor)
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn}
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat)
    (hmeta : checkFnCertMeta atom m hints fn chunks tail offs = true)
    (hmach : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks m.blocks)
    (hlift : ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 flavor == some ir) = true)
      (m.blocks.zipIdx 0) fn.blocks)
    (hnoGot : m.hasGotRelocs = false := by decide) :
    checkFnDecompiledAt atom m hints fn flavor = true := by
  have hgot := checkFnDecompiledGotAtFor_of_perBlock flavor chunks tail offs hmeta hmach hlift
  unfold checkFnDecompiledGotAt at hgot
  obtain ⟨hmachGot, hliftEq⟩ := Bool.and_eq_true _ _ |>.mp hgot
  unfold checkFnDecompiledAt
  exact Bool.and_eq_true _ _ |>.mpr ⟨checkFnMachAtom_of_got_noGot hmachGot hnoGot, hliftEq⟩

/-- Standard SysV wrapper for `checkFnDecompiledAtFor_of_perBlock` (arbitrary `m.entryOff`). -/
theorem checkFnDecompiledAt_of_perBlock {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn}
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat)
    (hmeta : checkFnCertMeta atom m hints fn chunks tail offs = true)
    (hmach : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks m.blocks)
    (hlift : ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 == some ir) = true)
      (m.blocks.zipIdx 0) fn.blocks)
    (hnoGot : m.hasGotRelocs = false := by decide) :
    checkFnDecompiledAt atom m hints fn = true :=
  checkFnDecompiledAtFor_of_perBlock .sysv chunks tail offs hmeta hmach hlift hnoGot

/-- Assemble a full `checkFnDecompiledGot atom m hints fn flavor = true` certificate (entry offset `0`,
    allowing GOT-slot relocations). -/
theorem checkFnDecompiledGotFor_of_perBlock (flavor : Carbon.AbiFlavor)
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn}
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat)
    (hmeta : checkFnCertMeta atom m hints fn chunks tail offs = true)
    (hmach : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks m.blocks)
    (hlift : ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 flavor == some ir) = true)
      (m.blocks.zipIdx 0) fn.blocks)
    (hentryOff : m.entryOff = 0 := by rfl) :
    checkFnDecompiledGot atom m hints fn flavor = true := by
  have hAt := checkFnDecompiledGotAtFor_of_perBlock flavor chunks tail offs hmeta hmach hlift
  unfold checkFnDecompiledGotAt at hAt
  obtain ⟨hmach, hliftEq⟩ := Bool.and_eq_true _ _ |>.mp hAt
  have hlift_eq : liftFn m hints flavor = liftFnAt m hints flavor := by
    simp only [liftFn, liftFnAt, hentryOff]
  unfold checkFnDecompiledGot
  rw [hlift_eq]
  simp [hmach, hliftEq]

/-- Standard SysV wrapper for `checkFnDecompiledGotFor_of_perBlock` returning
    `checkFnDecompiledGot atom m hints fn = true` directly without metavariable unification. -/
theorem checkFnDecompiledGot_of_perBlock {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn}
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat)
    (hmeta : checkFnCertMeta atom m hints fn chunks tail offs = true)
    (hmach : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks m.blocks)
    (hlift : ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 == some ir) = true)
      (m.blocks.zipIdx 0) fn.blocks)
    (hentryOff : m.entryOff = 0 := by rfl) :
    checkFnDecompiledGot atom m hints fn = true :=
  checkFnDecompiledGotFor_of_perBlock .sysv chunks tail offs hmeta hmach hlift hentryOff

/-- Assemble a full `checkFnDecompiled atom m hints fn flavor = true` certificate (entry offset `0`,
    no GOT-slot relocations). -/
theorem checkFnDecompiledFor_of_perBlock (flavor : Carbon.AbiFlavor)
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn}
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat)
    (hmeta : checkFnCertMeta atom m hints fn chunks tail offs = true)
    (hmach : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks m.blocks)
    (hlift : ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 flavor == some ir) = true)
      (m.blocks.zipIdx 0) fn.blocks)
    (hnoGot : m.hasGotRelocs = false := by decide)
    (hentryOff : m.entryOff = 0 := by rfl) :
    checkFnDecompiled atom m hints fn flavor = true := by
  have hAt := checkFnDecompiledAtFor_of_perBlock flavor chunks tail offs hmeta hmach hlift hnoGot
  unfold checkFnDecompiledAt at hAt
  obtain ⟨hmach, hliftEq⟩ := Bool.and_eq_true _ _ |>.mp hAt
  have hlift_eq : liftFn m hints flavor = liftFnAt m hints flavor := by
    simp only [liftFn, liftFnAt, hentryOff]
  unfold checkFnDecompiled
  rw [hlift_eq]
  simp [hmach, hliftEq]

/-- Standard SysV wrapper for `checkFnDecompiledFor_of_perBlock` returning
    `checkFnDecompiled atom m hints fn = true` directly without metavariable unification. -/
theorem checkFnDecompiled_of_perBlock {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn}
    (chunks : List (List (BitVec 8) × List (BitVec 8))) (tail : List (BitVec 8))
    (offs : List Nat)
    (hmeta : checkFnCertMeta atom m hints fn chunks tail offs = true)
    (hmach : ListForall2 (fun p b => checkFnMachBlockBytes atom.relocs p.2 b = true) chunks m.blocks)
    (hlift : ListForall2 (fun p ir => (liftFnBlockFast offs hints p.2 p.1 == some ir) = true)
      (m.blocks.zipIdx 0) fn.blocks)
    (hnoGot : m.hasGotRelocs = false := by decide)
    (hentryOff : m.entryOff = 0 := by rfl) :
    checkFnDecompiled atom m hints fn = true :=
  checkFnDecompiledFor_of_perBlock .sysv chunks tail offs hmeta hmach hlift hnoGot hentryOff

end VDec.Lift
