/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.SymExec.Stepper
public import ProofLib.VDec.IR.Syntax

/-!
# Machine CFG with Relocations, ADRP+ADD Pairs, & Fallthrough Blocks (`VDec.Lift.FnCFG`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**:
  - Extends `MachCFG` to full AAPCS64 functions with relocated direct calls (`.call26`),
    relocated tail calls (`.jump26`), relaxable 2-word `ADRP+ADD` symbol-address pairs (`.adrpAdd`),
    and fallthrough basic blocks (`term : Option FnMachInst`).
  - Provides a fast, purely structural, `decide +kernel`-friendly checker `checkFnMachAtom`
    certifying every instruction and relocation site against a `Carbon.ObjLink.CodeAtom`.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Carbon Carbon.ObjLink VDec.IR

/-- Expected relocation at a machine instruction site inside a `CodeAtom`. -/
inductive RelocExpect where
  | none
  | call26 (symId : SymId) (target : TargetRef) (argCount : Nat) (retCount : Nat) (preserveDMask : BitVec 8 := 0#8) (addend : Int := 0)
  | call26Sret (symId : SymId) (target : TargetRef) (argCount : Nat) (retCount : Nat) (preserveDMask : BitVec 8 := 0#8) (addend : Int := 0)
  | jump26 (symId : SymId) (target : TargetRef) (argCount : Nat) (addend : Int := 0)
  | jump26Sret (symId : SymId) (target : TargetRef) (argCount : Nat) (addend : Int := 0)
  | adrpAdd (symId : SymId) (target : TargetRef) (addend : Int) (rd : Reg)
  | adrpPage (symId : SymId) (target : TargetRef) (addend : Int) (rd : Reg)
  | addLo12 (symId : SymId) (target : TargetRef) (addend : Int) (rd : Reg) (rn : Reg)
  | gotPair (symId : SymId) (target : TargetRef) (rd : Reg)
  | adrGotPage (symId : SymId) (target : TargetRef) (rd : Reg)
  | ld64GotLo12 (symId : SymId) (target : TargetRef) (rt : Reg) (rn : Reg)
  | ldstLo12 (symId : SymId) (target : TargetRef) (addend : Int) (kind : Arm64.Obj.RelocKind)
  | blr (argCount : Nat) (retCount : Nat) (preserveDMask : BitVec 8 := 0#8)
  | tailBr (argCount : Nat)
  | adrAnchor (anchorOff : Nat)
  | jumpTable (cases : List (BitVec 64 × Nat))
  | selfCall (symId : SymId) (argCount : Nat) (retCount : Nat) (isSret : Bool := false) (preserveDMask : BitVec 8 := 0#8)
  | selfTailCall (symId : SymId) (argCount : Nat) (isSret : Bool := false)
  | stackProbeLoop (limReg : BitVec 5) (stepPages : BitVec 12) (strBeforeCmp : Bool := false)
  deriving Repr

/-- Single decoded machine instruction (or multi-word compound sequence) with its expected relocation. -/
structure FnMachInst where
  inst : Instr
  reloc : RelocExpect := .none
  deriving Repr

/-- Encoded byte length of a single `FnMachInst` (`8` for `.adrpAdd` / `.gotPair`, `16` for `.stackProbeLoop`, `4` otherwise). -/
@[expose] def FnMachInst.byteSize (mi : FnMachInst) : Nat :=
  match mi.reloc with
  | .adrpAdd _ _ _ _ => 8
  | .gotPair _ _ _ => 8
  | .stackProbeLoop _ _ _ => 16
  | _ => 4

/-- Total encoded byte length of a straight-line list of `FnMachInst`s. -/
@[expose] def fnMachInstsByteLen : List FnMachInst → Nat
  | [] => 0
  | mi :: rest => mi.byteSize + fnMachInstsByteLen rest

/-- Function-level machine basic block at byte offset `startOff`: straight-line `insts`
    followed by an optional control-flow terminator (`none` = fallthrough to `startOff + fnMachInstsByteLen insts`).
    When `isUnreachable := true`, the block represents a cold unreachable block whose body bytes are
    skipped via `eqBytesGapped` and lifted directly to `Term.unreachable`. -/
structure FnMachBlock where
  startOff : Nat
  insts : List FnMachInst
  term : Option FnMachInst := none
  isUnreachable : Bool := false
  deriving Repr

/-- Decoded machine-level CFG for a full function `CodeAtom` (with frame, calls, and fallthroughs). -/
structure FnMachCFG where
  entry : Nat := 0
  symSigs : List (TargetRef × Nat × Nat) := []
  blocks : List FnMachBlock
  sretSyms : List SymId := []
  entryOff : Nat := 0
  deriving Repr

@[expose] section
deriving instance DecidableEq for RelocExpect, FnMachInst, FnMachBlock, FnMachCFG
end

/-- Whether `k` is a supported scalar GPR or SIMD scaled `:lo12:` load/store relocation kind. -/
@[expose] def isLdstLo12Kind (k : Arm64.Obj.RelocKind) : Bool :=
  k == .ldst128Lo12 || k == .ldst64Lo12 || k == .ldst32Lo12 || k == .ldst16Lo12 || k == .ldst8Lo12

/-- Check from `relocs` alone that an `.adrpHi21` site `r` at `off` is not the first word of a
    relaxable `ADRP+ADD` pair. -/
@[expose] def notRelaxableAdrpAt (relocs : List RelocSite) (off : Nat) (r : RelocSite) : Bool :=
  match relocSiteAt relocs (off + 4) with
  | some r2 => !(r2.kind == .addLo12 && r2.target == r.target && r2.addend == r.addend)
  | none => true

/-- Check from `relocs` alone that an `.addLo12` site `r` at `off` is not the second word of a
    relaxable `ADRP+ADD` pair. -/
@[expose] def notRelaxableAddLo12At (relocs : List RelocSite) (off : Nat) (r : RelocSite) : Bool :=
  if decide (off < 4) then true
  else
    match relocSiteAt relocs (off - 4) with
    | some r1 => !(r1.kind == .adrpHi21 && r1.target == r.target && r1.addend == r.addend)
    | none => true

/-- Check from `relocs` alone that an `.adrGotPage` site `r` at `off` is not the first word of a
    relaxable `ADRP :got:` + `LDR :got_lo12:` pair. -/
@[expose] def notRelaxableAdrGotAt (relocs : List RelocSite) (off : Nat) (r : RelocSite) : Bool :=
  if r.addend != 0 then true
  else
    match relocSiteAt relocs (off + 4) with
    | some r2 => !(r2.kind == .ld64GotLo12Nc && r2.target == r.target && r2.addend == 0)
    | none => true

/-- Check from `relocs` alone that a `.ld64GotLo12Nc` site `r` at `off` is not the second word of
    a relaxable `ADRP :got:` + `LDR :got_lo12:` pair. -/
@[expose] def notRelaxableGotLdrAt (relocs : List RelocSite) (off : Nat) (r : RelocSite) : Bool :=
  if r.addend != 0 || decide (off < 4) then true
  else
    match relocSiteAt relocs (off - 4) with
    | some r1 => !(r1.kind == .adrGotPage && r1.target == r.target && r1.addend == 0)
    | none => true

/-- Fold a non-negative `.call26`/`.jump26` relocation addend into `.atom id (secOff + addend)`
    so `symSigs` distinguishes alternate-entry targets inside a merged multi-entry section atom. -/
@[expose] def effectiveCallTarget (target : TargetRef) (addend : Int) : TargetRef :=
  match target with
  | .atom id secOff =>
      if 0 ≤ addend then .atom id (secOff + addend.toNat) else target
  | .sym name weak => .sym name weak

/-- Predicate certifying that `(target, addend)` is a supported `.call26`/`.jump26` addend
    (non-negative for `.atom` targets, `0` for `.sym` targets). -/
@[expose] def validCallAddend (target : TargetRef) (addend : Int) : Bool :=
  match target with
  | .atom _ _ => decide (0 ≤ addend)
  | .sym _ _ => addend == 0

theorem resolveTarget_eq_targetBase_effectiveCallTarget (pl : LinkPlacement)
    {target : TargetRef} {addend : Int}
    (hv : validCallAddend target addend = true) :
    pl.resolveTarget target addend = pl.targetBase (effectiveCallTarget target addend) := by
  cases target with
  | sym name weak =>
    have h0 : addend = 0 := by simpa [validCallAddend] using hv
    subst h0
    simp [LinkPlacement.resolveTarget, LinkPlacement.targetBase, effectiveCallTarget]
  | atom id secOff =>
    have hnn : 0 ≤ addend := by simpa [validCallAddend] using hv
    have hcast : (addend.toNat : Int) = addend := Int.toNat_of_nonneg hnn
    simp only [LinkPlacement.resolveTarget, LinkPlacement.targetBase, effectiveCallTarget, hnn, ↓reduceIte]
    rw [BitVec.add_assoc]
    congr 1
    rw [← hcast, BitVec.ofInt_natCast, Int.toNat_natCast, BitVec.ofNat_add]

/-- Check that a single `FnMachInst`'s relocation symbol ID agrees with `symSigs` and `sretSyms`. -/
@[expose] def checkFnMachInstSym (symSigs : List (TargetRef × Nat × Nat)) (mi : FnMachInst)
    (sretSyms : List SymId := []) (selfAtomId? : Option AtomId := none) : Bool :=
  match mi.reloc with
  | .none => true
  | .call26 symId target argCount retCount _ addend =>
      !sretSyms.contains symId &&
      symSigs[symId]? == some (effectiveCallTarget target addend, argCount, retCount)
  | .call26Sret symId target argCount retCount _ addend =>
      sretSyms.contains symId &&
      symSigs[symId]? == some (effectiveCallTarget target addend, argCount, retCount)
  | .jump26 symId target argCount addend =>
      !sretSyms.contains symId &&
      match symSigs[symId]? with
      | some (t, a, r) => (t == effectiveCallTarget target addend) && (a == argCount) && decide (r ≤ 2)
      | none => false
  | .jump26Sret symId target argCount addend =>
      sretSyms.contains symId &&
      match symSigs[symId]? with
      | some (t, a, r) => (t == effectiveCallTarget target addend) && (a == argCount) && decide (r ≤ 2)
      | none => false
  | .adrpAdd symId target _ _ =>
      symSigs[symId]? == some (target, 0, 0)
  | .adrpPage symId target _ _ =>
      symSigs[symId]? == some (target, 0, 0)
  | .addLo12 symId target _ _ _ =>
      symSigs[symId]? == some (target, 0, 0)
  | .gotPair symId target _
  | .adrGotPage symId target _
  | .ld64GotLo12 symId target _ _ =>
      match symSigs[symId]? with
      | some (t, _, _) => t == target
      | none => false
  | .ldstLo12 symId target _ _ =>
      symSigs[symId]? == some (target, 0, 0)
  | .blr _ _ _ => true
  | .tailBr _ => true
  | .adrAnchor _ => true
  | .jumpTable _ => true
  | .selfCall symId argCount retCount isSret _ =>
      (sretSyms.contains symId == isSret) &&
      match selfAtomId? with
      | some atomId => symSigs[symId]? == some (.atom atomId 0, argCount, retCount)
      | none => false
  | .selfTailCall symId argCount isSret =>
      (sretSyms.contains symId == isSret) &&
      match selfAtomId? with
      | some atomId =>
          match symSigs[symId]? with
          | some (t, a, r) => (t == .atom atomId 0) && (a == argCount) && decide (r ≤ 2)
          | none => false
      | none => false
  | .stackProbeLoop _ _ _ => true

@[expose] def checkFnMachInstsSym (symSigs : List (TargetRef × Nat × Nat))
    (insts : List FnMachInst) (sretSyms : List SymId := [])
    (selfAtomId? : Option AtomId := none) : Bool :=
  match insts with
  | [] => true
  | mi :: rest =>
      checkFnMachInstSym symSigs mi sretSyms selfAtomId? &&
      checkFnMachInstsSym symSigs rest sretSyms selfAtomId?

@[expose] def checkFnMachBlocksSym (symSigs : List (TargetRef × Nat × Nat))
    (blocks : List FnMachBlock) (sretSyms : List SymId := [])
    (selfAtomId? : Option AtomId := none) : Bool :=
  match blocks with
  | [] => true
  | b :: rest =>
      checkFnMachInstsSym symSigs b.insts sretSyms selfAtomId? &&
      (match b.term with | none => true | some t => checkFnMachInstSym symSigs t sretSyms selfAtomId?) &&
      checkFnMachBlocksSym symSigs rest sretSyms selfAtomId?

/-- Check the 4 decoded instruction words of an inline stack-probe loop:
    `sub sp, sp, #stepPages, lsl #12; cmp sp, x_lim; str xzr, [sp]; b.ne #-12`
    (or with `str` and `cmp` swapped when `strBeforeCmp = true`). -/
@[expose] def checkStackProbeWords (limReg : BitVec 5) (stepPages : BitVec 12) (strBeforeCmp : Bool)
    (w0 w1 w2 w3 : BitVec 32) : Bool :=
  let iSub : Instr := .addSubImm .W64 .SUB .sp .sp stepPages true
  let iCmp : Instr := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0
  let iStr : Instr := .str .X64 .xzr (.Offset .sp 0#64)
  let iBne : Instr := .bCond .NE (-12#64)
  decide (limReg.toNat < 31) &&
  decide (0 < stepPages.toNat) &&
  (Arm64.decode w0 == some iSub) &&
  (if strBeforeCmp then
     (Arm64.decode w1 == some iStr) && (Arm64.decode w2 == some iCmp)
   else
     (Arm64.decode w1 == some iCmp) && (Arm64.decode w2 == some iStr)) &&
  (Arm64.decode w3 == some iBne)

/-- Check a single `FnMachInst` against `atom` at byte offset `off`.
    GOT-slot relocations (`.gotPair`, `.adrGotPage`, `.ld64GotLo12`) are accepted only when
    `allowGot = true`. -/
@[expose] def checkFnMachInst (atom : CodeAtom) (off : Nat) (mi : FnMachInst)
    (allowGot : Bool := false) : Bool :=
  let baseOk := decide (off % 4 = 0) && decide (off + mi.byteSize ≤ atom.bytes.length)
  if !baseOk then false
  else
    match mi.reloc with
    | .none =>
        (relocSiteAt atom.relocs off).isNone &&
        (Arm64.decode (word32OfBytesLE atom.bytes off) == some mi.inst)
    | .call26 _ target argCount retCount _ addend | .call26Sret _ target argCount retCount _ addend =>
        match relocSiteAt atom.relocs off with
        | some r =>
            (r.kind == .call26) &&
            (r.addend == addend) &&
            validCallAddend target addend &&
            (r.target == target) &&
            ((word32OfBytesLE atom.bytes off &&& 0xfc000000#32) == 0x94000000#32) &&
            decide (argCount ≤ 8) &&
            decide (retCount ≤ 2)
        | none => false
    | .jump26 _ target argCount addend | .jump26Sret _ target argCount addend =>
        match relocSiteAt atom.relocs off with
        | some r =>
            (r.kind == .jump26) &&
            (r.addend == addend) &&
            validCallAddend target addend &&
            (r.target == target) &&
            ((word32OfBytesLE atom.bytes off &&& 0xfc000000#32) == 0x14000000#32) &&
            decide (argCount ≤ 8)
        | none => false
    | .adrpAdd _ target addend rd =>
        match relaxableAdrpAddAt atom off with
        | some (rdBits, r) =>
            (Reg.fromZRBits (rdBits.setWidth 5) == rd) &&
            (r.target == target) &&
            (r.addend == addend)
        | none => false
    | .adrpPage _ target addend rd =>
        match relocSiteAt atom.relocs off with
        | some r =>
            let w := word32OfBytesLE atom.bytes off
            (r.kind == .adrpHi21) &&
            (r.target == target) &&
            (r.addend == addend) &&
            notRelaxableAdrpAt atom.relocs off r &&
            ((w &&& 0x9f000000#32) == 0x90000000#32) &&
            (Reg.fromZRBits (w.extractLsb' 0 5) == rd) &&
            (rd != .xzr) &&
            (w.extractLsb' 0 5 != 31#5)
        | none => false
    | .addLo12 _ target addend rd rn =>
        match relocSiteAt atom.relocs off with
        | some r =>
            let w := word32OfBytesLE atom.bytes off
            (r.kind == .addLo12) &&
            (r.target == target) &&
            (r.addend == addend) &&
            notRelaxableAddLo12At atom.relocs off r &&
            ((w &&& 0xffc00000#32) == 0x91000000#32) &&
            (Reg.fromSPBits (w.extractLsb' 0 5) == rd) &&
            (Reg.fromSPBits (w.extractLsb' 5 5) == rn) &&
            (rd != .sp) &&
            (rn != .sp)
        | none => false
    | .gotPair _ target rd =>
        if !allowGot then false
        else
          match relaxableGotPairAt atom off with
          | some (rdBits, r) =>
              (Reg.fromZRBits (rdBits.setWidth 5) == rd) &&
              (r.target == target) &&
              (rd != .xzr)
          | none => false
    | .adrGotPage _ target rd =>
        if !allowGot then false
        else
          match relocSiteAt atom.relocs off with
          | some r =>
              let w := word32OfBytesLE atom.bytes off
              (r.kind == .adrGotPage) &&
              (r.target == target) &&
              (r.addend == 0) &&
              notRelaxableAdrGotAt atom.relocs off r &&
              ((w &&& 0x9f000000#32) == 0x90000000#32) &&
              (Reg.fromZRBits (w.extractLsb' 0 5) == rd) &&
              (rd != .xzr) &&
              (w.extractLsb' 0 5 != 31#5)
          | none => false
    | .ld64GotLo12 _ target rt rn =>
        if !allowGot then false
        else
          match relocSiteAt atom.relocs off with
          | some r =>
              let w := word32OfBytesLE atom.bytes off
              (r.kind == .ld64GotLo12Nc) &&
              (r.target == target) &&
              (r.addend == 0) &&
              notRelaxableGotLdrAt atom.relocs off r &&
              ((w &&& 0xffc00000#32) == 0xf9400000#32) &&
              (Reg.fromZRBits (w.extractLsb' 0 5) == rt) &&
              (Reg.fromSPBits (w.extractLsb' 5 5) == rn) &&
              (rt != .xzr) &&
              (rn != .sp) &&
              (w.extractLsb' 0 5 != 31#5) &&
              (w.extractLsb' 5 5 != 31#5)
          | none => false
    | .ldstLo12 _ target addend kind =>
        match isLdstLo12Kind kind, Carbon.lo12RelocScale? kind, relocSiteAt atom.relocs off with
        | true, some scale, some r =>
            let w := word32OfBytesLE atom.bytes off
            (r.kind == kind) &&
            (r.target == target) &&
            (r.addend == addend) &&
            (Arm64.decode w == some mi.inst) &&
            (Carbon.decodeLo12MemWord? scale w 0#64 == some mi.inst)
        | _, _, _ => false
    | .blr argCount retCount _ =>
        (relocSiteAt atom.relocs off).isNone &&
        (Arm64.decode (word32OfBytesLE atom.bytes off) == some mi.inst) &&
        decide (argCount ≤ 8) &&
        decide (retCount ≤ 2)
    | .tailBr argCount =>
        (relocSiteAt atom.relocs off).isNone &&
        (Arm64.decode (word32OfBytesLE atom.bytes off) == some mi.inst) &&
        decide (argCount ≤ 8)
    | .adrAnchor anchorOff =>
        (relocSiteAt atom.relocs off).isNone &&
        (Arm64.decode (word32OfBytesLE atom.bytes off) == some mi.inst) &&
        match mi.inst with
        | .adr false rd imm =>
            (BitVec.ofNat 64 off + imm == BitVec.ofNat 64 anchorOff) &&
            (rd != .sp) &&
            (rd != .xzr)
        | _ => false
    | .jumpTable cases =>
        (relocSiteAt atom.relocs off).isNone &&
        (Arm64.decode (word32OfBytesLE atom.bytes off) == some mi.inst) &&
        (match mi.inst with
         | .br rn => (rn != .sp) && (rn != .xzr)
         | _ => false) &&
        !cases.isEmpty
    | .selfCall _ argCount retCount _ _ =>
        (relocSiteAt atom.relocs off).isNone &&
        (Arm64.decode (word32OfBytesLE atom.bytes off) == some mi.inst) &&
        decide (argCount ≤ 8) &&
        decide (retCount ≤ 2) &&
        match mi.inst with
        | .bl imm => BitVec.ofNat 64 off + imm == 0#64
        | _ => false
    | .selfTailCall _ argCount _ =>
        (relocSiteAt atom.relocs off).isNone &&
        (Arm64.decode (word32OfBytesLE atom.bytes off) == some mi.inst) &&
        decide (argCount ≤ 8) &&
        match mi.inst with
        | .b imm => BitVec.ofNat 64 off + imm == 0#64
        | _ => false
    | .stackProbeLoop limReg stepPages strBeforeCmp =>
        (relocSiteAt atom.relocs off).isNone &&
        (relocSiteAt atom.relocs (off + 4)).isNone &&
        (relocSiteAt atom.relocs (off + 8)).isNone &&
        (relocSiteAt atom.relocs (off + 12)).isNone &&
        checkStackProbeWords limReg stepPages strBeforeCmp
          (word32OfBytesLE atom.bytes off)
          (word32OfBytesLE atom.bytes (off + 4))
          (word32OfBytesLE atom.bytes (off + 8))
          (word32OfBytesLE atom.bytes (off + 12))

/-- Check a straight-line list of `FnMachInst`s starting at byte offset `off`. -/
@[expose] def checkFnMachInsts (atom : CodeAtom) (off : Nat) (insts : List FnMachInst)
    (allowGot : Bool := false) : Bool :=
  match insts with
  | [] => true
  | mi :: rest => checkFnMachInst atom off mi allowGot && checkFnMachInsts atom (off + mi.byteSize) rest allowGot

/-- Check a single `FnMachBlock` against `atom`. -/
@[expose] def checkFnMachBlock (atom : CodeAtom) (b : FnMachBlock) (allowGot : Bool := false) : Bool :=
  checkFnMachInsts atom b.startOff b.insts allowGot &&
  match b.term with
  | none => true
  | some t => checkFnMachInst atom (b.startOff + fnMachInstsByteLen b.insts) t allowGot

/-- Check all blocks of `m : FnMachCFG` against `atom`. -/
@[expose] def checkFnMachBlocks (atom : CodeAtom) (bs : List FnMachBlock)
    (allowGot : Bool := false) : Bool :=
  match bs with
  | [] => true
  | b :: rest => checkFnMachBlock atom b allowGot && checkFnMachBlocks atom rest allowGot

/-- Complete Layer-1b checker for full functions (`decide +kernel`-fast). -/
@[expose] def checkFnMachAtom (atom : CodeAtom) (m : FnMachCFG) (allowGot : Bool := false) : Bool :=
  decide (Nat.max atom.align 4 % 4 = 0) &&
  checkFnMachBlocks atom m.blocks allowGot &&
  checkFnMachBlocksSym m.symSigs m.blocks m.sretSyms (some atom.id)

/-- Find the `BlockId` in `blocks` whose `startOff` equals `targetOff`. -/
@[expose] def findFnBlockByOffAux (targetOff : Nat) : Nat → List FnMachBlock → Option Nat
  | _, [] => none
  | idx, b :: rest =>
      if b.startOff == targetOff then some idx else findFnBlockByOffAux targetOff (idx + 1) rest

/-- Find the `BlockId` in `m` whose `startOff` equals `targetOff`. -/
@[expose] def FnMachCFG.findBlockByOff (m : FnMachCFG) (targetOff : Nat) : Option Nat :=
  findFnBlockByOffAux targetOff 0 m.blocks

/-- Resolve a PC-relative branch target `(pcOff + imm).toNat` to a `BlockId` in `m`. -/
@[expose] def resolveFnBranchTarget (m : FnMachCFG) (pcOff : Nat) (imm : BitVec 64) : Option Nat :=
  m.findBlockByOff (BitVec.ofNat 64 pcOff + imm).toNat

/-- Extract the GOT target referenced by a GOT-slot relocation, if any. -/
@[expose] def RelocExpect.gotTarget? : RelocExpect → Option TargetRef
  | .gotPair _ target _ => some target
  | .adrGotPage _ target _ => some target
  | .ld64GotLo12 _ target _ _ => some target
  | _ => Option.none

/-- List of GOT targets referenced by straight-line instructions in `insts`. -/
@[expose] def fnMachInstsGotTargets : List FnMachInst → List TargetRef
  | [] => []
  | mi :: rest =>
      match mi.reloc.gotTarget? with
      | some t => t :: fnMachInstsGotTargets rest
      | none => fnMachInstsGotTargets rest

/-- List of GOT targets referenced by a `FnMachBlock` (straight-line instructions and terminator). -/
@[expose] def FnMachBlock.gotTargets (b : FnMachBlock) : List TargetRef :=
  fnMachInstsGotTargets b.insts ++
    match b.term with
    | some mi => mi.reloc.gotTarget?.toList
    | none => []

/-- List of GOT targets referenced across all blocks of a `FnMachCFG`. -/
@[expose] def FnMachCFG.gotTargets (m : FnMachCFG) : List TargetRef :=
  m.blocks.flatMap FnMachBlock.gotTargets

/-- Whether `m` contains any GOT-slot relocation (`.gotPair`, `.adrGotPage`, `.ld64GotLo12`). -/
@[expose] def FnMachCFG.hasGotRelocs (m : FnMachCFG) : Bool :=
  !m.gotTargets.isEmpty

/-! ## Soundness Extraction Lemmas -/

private theorem reg_beq_eq {a b : Reg} (h : (a == b) = true) : a = b := by
  cases a with
  | sp => cases b with | sp => rfl | xzr | gpr _ => cases h
  | xzr => cases b with | xzr => rfl | sp | gpr _ => cases h
  | gpr x => cases b with | sp | xzr => cases h | gpr y => exact congrArg Reg.gpr (beq_iff_eq.mp h)

private theorem of_not_decide_false {p : Prop} [Decidable p] (h : ¬decide p = false) : p := by
  cases hd : decide p with
  | false => exact absurd hd h
  | true => exact of_decide_eq_true hd

theorem checkFnMachInst_none_spec {atom : CodeAtom} {off : Nat} {inst : Instr} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .none } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    simp only [Bool.and_eq_true, Option.isNone_iff_eq_none, beq_iff_eq] at h
    exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, h.1, h.2⟩

theorem checkFnMachInst_call26_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {argCount retCount : Nat} {preserveDMask : BitVec 8}
    {addend : Int} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .call26 symId target argCount retCount preserveDMask addend } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    argCount ≤ 8 ∧
    retCount ≤ 2 ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .call26 ∧
      r.addend = addend ∧
      validCallAddend target addend = true ∧
      r.target = target ∧
      (word32OfBytesLE atom.bytes off &&& 0xfc000000#32) = 0x94000000#32 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hr : relocSiteAt atom.relocs off with
    | none => simp [hr] at h
    | some r =>
      simp only [hr, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, h.1.2, h.2, r, rfl,
        h.1.1.1.1.1.1, h.1.1.1.1.1.2, h.1.1.1.1.2, h.1.1.1.2, h.1.1.2⟩

theorem checkFnMachInst_call26Sret_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {argCount retCount : Nat} {preserveDMask : BitVec 8}
    {addend : Int} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .call26Sret symId target argCount retCount preserveDMask addend } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    argCount ≤ 8 ∧
    retCount ≤ 2 ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .call26 ∧
      r.addend = addend ∧
      validCallAddend target addend = true ∧
      r.target = target ∧
      (word32OfBytesLE atom.bytes off &&& 0xfc000000#32) = 0x94000000#32 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hr : relocSiteAt atom.relocs off with
    | none => simp [hr] at h
    | some r =>
      simp only [hr, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, h.1.2, h.2, r, rfl,
        h.1.1.1.1.1.1, h.1.1.1.1.1.2, h.1.1.1.1.2, h.1.1.1.2, h.1.1.2⟩

theorem checkFnMachInst_jump26_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {argCount : Nat} {addend : Int} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .jump26 symId target argCount addend } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    argCount ≤ 8 ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .jump26 ∧
      r.addend = addend ∧
      validCallAddend target addend = true ∧
      r.target = target ∧
      (word32OfBytesLE atom.bytes off &&& 0xfc000000#32) = 0x14000000#32 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hr : relocSiteAt atom.relocs off with
    | none => simp [hr] at h
    | some r =>
      simp only [hr, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, h.2, r, rfl,
        h.1.1.1.1.1, h.1.1.1.1.2, h.1.1.1.2, h.1.1.2, h.1.2⟩

theorem checkFnMachInst_jump26Sret_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {argCount : Nat} {addend : Int} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .jump26Sret symId target argCount addend } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    argCount ≤ 8 ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .jump26 ∧
      r.addend = addend ∧
      validCallAddend target addend = true ∧
      r.target = target ∧
      (word32OfBytesLE atom.bytes off &&& 0xfc000000#32) = 0x14000000#32 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hr : relocSiteAt atom.relocs off with
    | none => simp [hr] at h
    | some r =>
      simp only [hr, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, h.2, r, rfl,
        h.1.1.1.1.1, h.1.1.1.1.2, h.1.1.1.2, h.1.1.2, h.1.2⟩

theorem checkFnMachInst_adrpAdd_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {addend : Int} {rd : Reg} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .adrpAdd symId target addend rd } allowGot = true) :
    off % 4 = 0 ∧
    off + 8 ≤ atom.bytes.length ∧
    ∃ (rdBits : BitVec 32) (r : RelocSite),
      relaxableAdrpAddAt atom off = some (rdBits, r) ∧
      Reg.fromZRBits (rdBits.setWidth 5) = rd ∧
      r.target = target ∧
      r.addend = addend := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hr : relaxableAdrpAddAt atom off with
    | none => simp [hr] at h
    | some p =>
      rcases p with ⟨rdBits, r⟩
      simp only [hr, Bool.and_eq_true, beq_iff_eq] at h
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, rdBits, r, rfl,
        reg_beq_eq h.1.1, h.1.2, h.2⟩

theorem checkFnMachInst_stackProbeLoop_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {limReg : BitVec 5} {stepPages : BitVec 12} {strBeforeCmp : Bool} {allowGot : Bool}
    (h : checkFnMachInst atom off
      { inst := inst, reloc := .stackProbeLoop limReg stepPages strBeforeCmp } allowGot = true) :
    off % 4 = 0 ∧
    off + 16 ≤ atom.bytes.length ∧
    limReg.toNat < 31 ∧
    0 < stepPages.toNat ∧
    checkFnMachInst atom off
      { inst := .addSubImm .W64 .SUB .sp .sp stepPages true, reloc := .none } = true ∧
    (if strBeforeCmp then
       checkFnMachInst atom (off + 4) { inst := .str .X64 .xzr (.Offset .sp 0#64), reloc := .none } = true ∧
       checkFnMachInst atom (off + 8) { inst := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0, reloc := .none } = true
     else
       checkFnMachInst atom (off + 4) { inst := .addSubExt .W64 .SUBS .xzr .sp (.gpr limReg) .UXTX 0, reloc := .none } = true ∧
       checkFnMachInst atom (off + 8) { inst := .str .X64 .xzr (.Offset .sp 0#64), reloc := .none } = true) ∧
    checkFnMachInst atom (off + 12) { inst := .bCond .NE (-12#64), reloc := .none } = true := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    have hmod : off % 4 = 0 := of_not_decide_false hnb.1
    have hlen : off + 16 ≤ atom.bytes.length := of_not_decide_false hnb.2
    simp only [checkStackProbeWords, Bool.and_eq_true, decide_eq_true_eq] at h
    rcases h with ⟨⟨⟨⟨hr0, hr1⟩, hr2⟩, hr3⟩, ⟨⟨⟨⟨hlim, hstep⟩, hw0⟩, hw12⟩, hw3⟩⟩
    have mkChk : ∀ (k : Nat) (ins : Instr), k ≤ 12 → k % 4 = 0 →
        (relocSiteAt atom.relocs (off + k)).isNone = true →
        (Arm64.decode (word32OfBytesLE atom.bytes (off + k)) == some ins) = true →
        checkFnMachInst atom (off + k) { inst := ins, reloc := .none } = true := by
      intro k ins hk hkm hr hw
      unfold checkFnMachInst
      have h1 : (off + k) % 4 = 0 := by omega
      have h2 : off + k + FnMachInst.byteSize { inst := ins, reloc := .none } ≤ atom.bytes.length := by
        dsimp [FnMachInst.byteSize]; omega
      simp [h1, h2, hr, hw]
    refine ⟨hmod, hlen, hlim, hstep, ?_, ?_, ?_⟩
    · simpa using mkChk 0 _ (by omega) (by omega) (by simpa using hr0) (by simpa using hw0)
    · cases strBeforeCmp with
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true] at hw12 ⊢
        exact ⟨mkChk 4 _ (by omega) (by omega) hr1 hw12.1,
               mkChk 8 _ (by omega) (by omega) hr2 hw12.2⟩
      | true =>
        simp only [↓reduceIte, Bool.and_eq_true] at hw12 ⊢
        exact ⟨mkChk 4 _ (by omega) (by omega) hr1 hw12.1,
               mkChk 8 _ (by omega) (by omega) hr2 hw12.2⟩
    · exact mkChk 12 _ (by omega) (by omega) hr3 hw3

theorem isStandaloneRelocOffset_of_notRelaxableAdrpAt {atom : CodeAtom} {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrpHi21)
    (hnot : notRelaxableAdrpAt atom.relocs off r = true) :
    isStandaloneRelocOffset atom off = true := by
  unfold isStandaloneRelocOffset
  simp only [Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true',
    decide_eq_false_iff_not, Option.isNone_iff_eq_none]
  refine ⟨⟨⟨?_, ?_⟩, ?_⟩, ?_⟩
  · cases hp : relaxableAdrpAddAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableAdrpAddAt_some hp with ⟨hr1, _, r2, hr2, hk2, htgt, hadd⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      unfold notRelaxableAdrpAt at hnot
      rw [hr2] at hnot
      simp [hk2, htgt, hadd] at hnot
  · cases hp : relaxableGotPairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableGotPairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · cases hp : relaxableTlsIePairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableTlsIePairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · by_cases h4 : 4 ≤ off
    · refine Or.inr ⟨⟨?_, ?_⟩, ?_⟩
      · cases hp : relaxableAdrpAddAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableAdrpAddAt_some hp with ⟨_, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
      · cases hp : relaxableGotPairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableGotPairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
      · cases hp : relaxableTlsIePairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableTlsIePairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
    · exact Or.inl h4

theorem isStandaloneRelocOffset_of_notRelaxableAddLo12At {atom : CodeAtom} {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .addLo12)
    (hnot : notRelaxableAddLo12At atom.relocs off r = true) :
    isStandaloneRelocOffset atom off = true := by
  unfold isStandaloneRelocOffset
  simp only [Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true',
    decide_eq_false_iff_not, Option.isNone_iff_eq_none]
  refine ⟨⟨⟨?_, ?_⟩, ?_⟩, ?_⟩
  · cases hp : relaxableAdrpAddAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableAdrpAddAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · cases hp : relaxableGotPairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableGotPairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · cases hp : relaxableTlsIePairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableTlsIePairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · by_cases h4 : 4 ≤ off
    · refine Or.inr ⟨⟨?_, ?_⟩, ?_⟩
      · cases hp : relaxableAdrpAddAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableAdrpAddAt_some hp with ⟨hr1, hk1, r2, hr2, _, htgt, hadd⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          unfold notRelaxableAddLo12At at hnot
          have hlt4 : ¬(off < 4) := by omega
          simp only [decide_eq_false hlt4, Bool.false_eq_true, ↓reduceIte, hr1] at hnot
          simp [hk1, htgt, hadd] at hnot
      · cases hp : relaxableGotPairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableGotPairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
      · cases hp : relaxableTlsIePairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableTlsIePairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
    · exact Or.inl h4

theorem isStandaloneRelocOffset_of_isLdstLo12Kind {atom : CodeAtom} {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : isLdstLo12Kind r.kind = true) :
    isStandaloneRelocOffset atom off = true := by
  refine isStandaloneRelocOffset_of_kind hrel ?_ ?_ ?_ ?_ ?_ ?_ <;>
    (intro hc; rw [hc] at hkind; cases hkind)

theorem checkFnMachInst_adrpPage_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {addend : Int} {rd : Reg} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .adrpPage symId target addend rd } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .adrpHi21 ∧
      r.target = target ∧
      r.addend = addend ∧
      isStandaloneRelocOffset atom off = true ∧
      (word32OfBytesLE atom.bytes off &&& 0x9f000000#32) = 0x90000000#32 ∧
      Reg.fromZRBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5) = rd ∧
      rd ≠ .xzr := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hr : relocSiteAt atom.relocs off with
    | none => simp [hr] at h
    | some r =>
      simp only [hr, Bool.and_eq_true, beq_iff_eq] at h
      obtain ⟨⟨⟨⟨⟨⟨⟨hk, htgt⟩, hadd⟩, hnot⟩, hw⟩, hrd⟩, hne_xzr⟩, _⟩ := h
      have hne_xzr' : rd ≠ .xzr := by
        intro heq; subst heq; cases hne_xzr
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, r, rfl, hk, htgt, hadd,
        isStandaloneRelocOffset_of_notRelaxableAdrpAt hr hk hnot, hw, reg_beq_eq hrd, hne_xzr'⟩

theorem checkFnMachInst_addLo12_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {addend : Int} {rd rn : Reg} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .addLo12 symId target addend rd rn } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .addLo12 ∧
      r.target = target ∧
      r.addend = addend ∧
      isStandaloneRelocOffset atom off = true ∧
      (word32OfBytesLE atom.bytes off &&& 0xffc00000#32) = 0x91000000#32 ∧
      Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5) = rd ∧
      Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 5 5) = rn ∧
      rd ≠ .sp ∧ rn ≠ .sp := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hr : relocSiteAt atom.relocs off with
    | none => simp [hr] at h
    | some r =>
      simp only [hr, Bool.and_eq_true, beq_iff_eq] at h
      obtain ⟨⟨⟨⟨⟨⟨⟨⟨hk, htgt⟩, hadd⟩, hnot⟩, hw⟩, hrd⟩, hrn⟩, hrd_sp⟩, hrn_sp⟩ := h
      have hrd_ne : rd ≠ .sp := by intro heq; subst heq; cases hrd_sp
      have hrn_ne : rn ≠ .sp := by intro heq; subst heq; cases hrn_sp
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, r, rfl, hk, htgt, hadd,
        isStandaloneRelocOffset_of_notRelaxableAddLo12At hr hk hnot, hw,
        reg_beq_eq hrd, reg_beq_eq hrn, hrd_ne, hrn_ne⟩

theorem checkFnMachInst_gotPair_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {rd : Reg} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .gotPair symId target rd } allowGot = true) :
    off % 4 = 0 ∧
    off + 8 ≤ atom.bytes.length ∧
    ∃ (rdBits : BitVec 32) (r : RelocSite),
      relaxableGotPairAt atom off = some (rdBits, r) ∧
      Reg.fromZRBits (rdBits.setWidth 5) = rd ∧
      r.target = target ∧
      rd ≠ .xzr := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases allowGot with
    | false => simp at h
    | true =>
      simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
      cases hr : relaxableGotPairAt atom off with
      | none => simp [hr] at h
      | some p =>
        rcases p with ⟨rdBits, r⟩
        simp only [hr, Bool.and_eq_true, beq_iff_eq] at h
        have hrd_ne : rd ≠ .xzr := by intro heq; subst heq; cases h.2
        exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, rdBits, r, rfl,
          reg_beq_eq h.1.1, h.1.2, hrd_ne⟩

theorem isStandaloneRelocOffset_of_notRelaxableAdrGotAt {atom : CodeAtom} {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrGotPage)
    (hnot : notRelaxableAdrGotAt atom.relocs off r = true) :
    isStandaloneRelocOffset atom off = true := by
  unfold isStandaloneRelocOffset
  simp only [Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true',
    decide_eq_false_iff_not, Option.isNone_iff_eq_none]
  refine ⟨⟨⟨?_, ?_⟩, ?_⟩, ?_⟩
  · cases hp : relaxableAdrpAddAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableAdrpAddAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · cases hp : relaxableGotPairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableGotPairAt_some hp with ⟨hr1, _, hadd1, r2, hr2, hk2, htgt, hadd2⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      unfold notRelaxableAdrGotAt at hnot
      simp only [hadd1, bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hr2] at hnot
      simp [hk2, htgt, hadd2] at hnot
  · cases hp : relaxableTlsIePairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableTlsIePairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · by_cases h4 : 4 ≤ off
    · refine Or.inr ⟨⟨?_, ?_⟩, ?_⟩
      · cases hp : relaxableAdrpAddAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableAdrpAddAt_some hp with ⟨_, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
      · cases hp : relaxableGotPairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableGotPairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
      · cases hp : relaxableTlsIePairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableTlsIePairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
    · exact Or.inl h4

theorem isStandaloneRelocOffset_of_notRelaxableGotLdrAt {atom : CodeAtom} {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .ld64GotLo12Nc)
    (hnot : notRelaxableGotLdrAt atom.relocs off r = true) :
    isStandaloneRelocOffset atom off = true := by
  unfold isStandaloneRelocOffset
  simp only [Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true',
    decide_eq_false_iff_not, Option.isNone_iff_eq_none]
  refine ⟨⟨⟨?_, ?_⟩, ?_⟩, ?_⟩
  · cases hp : relaxableAdrpAddAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableAdrpAddAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · cases hp : relaxableGotPairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableGotPairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · cases hp : relaxableTlsIePairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableTlsIePairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      rw [hkind] at hk1; cases hk1
  · by_cases h4 : 4 ≤ off
    · refine Or.inr ⟨⟨?_, ?_⟩, ?_⟩
      · cases hp : relaxableAdrpAddAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableAdrpAddAt_some hp with ⟨_, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
      · cases hp : relaxableGotPairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableGotPairAt_some hp with ⟨hr1, hk1, hadd1, r2, hr2, _, htgt, hadd2⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          unfold notRelaxableGotLdrAt at hnot
          have hlt4 : ¬(off < 4) := by omega
          simp only [hadd2, bne_self_eq_false, decide_eq_false hlt4, Bool.or_self,
            Bool.false_eq_true, ↓reduceIte, hr1] at hnot
          simp [hk1, htgt, hadd1] at hnot
      · cases hp : relaxableTlsIePairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableTlsIePairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          rw [hkind] at hk2; cases hk2
    · exact Or.inl h4

theorem checkFnMachInst_adrGotPage_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {rd : Reg} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .adrGotPage symId target rd } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .adrGotPage ∧
      r.target = target ∧
      r.addend = 0 ∧
      isStandaloneRelocOffset atom off = true ∧
      (word32OfBytesLE atom.bytes off &&& 0x9f000000#32) = 0x90000000#32 ∧
      Reg.fromZRBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5) = rd ∧
      rd ≠ .xzr := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases allowGot with
    | false => simp at h
    | true =>
      simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
      cases hr : relocSiteAt atom.relocs off with
      | none => simp [hr] at h
      | some r =>
        simp only [hr, Bool.and_eq_true, beq_iff_eq] at h
        obtain ⟨⟨⟨⟨⟨⟨⟨hk, htgt⟩, hadd⟩, hnot⟩, hw⟩, hrd⟩, hne_xzr⟩, _⟩ := h
        have hne_xzr' : rd ≠ .xzr := by
          intro heq; subst heq; cases hne_xzr
        exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, r, rfl, hk, htgt, hadd,
          isStandaloneRelocOffset_of_notRelaxableAdrGotAt hr hk hnot, hw, reg_beq_eq hrd, hne_xzr'⟩

theorem checkFnMachInst_ld64GotLo12_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {rt rn : Reg} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .ld64GotLo12 symId target rt rn } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    ∃ r : RelocSite,
      relocSiteAt atom.relocs off = some r ∧
      r.kind = .ld64GotLo12Nc ∧
      r.target = target ∧
      r.addend = 0 ∧
      isStandaloneRelocOffset atom off = true ∧
      (word32OfBytesLE atom.bytes off &&& 0xffc00000#32) = 0xf9400000#32 ∧
      Reg.fromZRBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5) = rt ∧
      Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 5 5) = rn ∧
      rt ≠ .xzr ∧ rn ≠ .sp := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases allowGot with
    | false => simp at h
    | true =>
      simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
      cases hr : relocSiteAt atom.relocs off with
      | none => simp [hr] at h
      | some r =>
        simp only [hr, Bool.and_eq_true, beq_iff_eq] at h
        obtain ⟨⟨⟨⟨⟨⟨⟨⟨⟨⟨hk, htgt⟩, hadd⟩, hnot⟩, hw⟩, hrt⟩, hrn⟩, hrt_xzr⟩, hrn_sp⟩, _⟩, _⟩ := h
        have hrt_ne : rt ≠ .xzr := by intro heq; subst heq; cases hrt_xzr
        have hrn_ne : rn ≠ .sp := by intro heq; subst heq; cases hrn_sp
        exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, r, rfl, hk, htgt, hadd,
          isStandaloneRelocOffset_of_notRelaxableGotLdrAt hr hk hnot, hw,
          reg_beq_eq hrt, reg_beq_eq hrn, hrt_ne, hrn_ne⟩

theorem checkFnMachInst_ldstLo12_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {target : TargetRef} {addend : Int} {kind : Arm64.Obj.RelocKind} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .ldstLo12 symId target addend kind } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    isLdstLo12Kind kind = true ∧
    ∃ (scale : Nat) (r : RelocSite),
      Carbon.lo12RelocScale? kind = some scale ∧
      relocSiteAt atom.relocs off = some r ∧
      r.kind = kind ∧
      r.target = target ∧
      r.addend = addend ∧
      isStandaloneRelocOffset atom off = true ∧
      Arm64.decode (word32OfBytesLE atom.bytes off) = some inst ∧
      Carbon.decodeLo12MemWord? scale (word32OfBytesLE atom.bytes off) 0#64 = some inst := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    cases hk : isLdstLo12Kind kind with
    | false => simp [hk] at h
    | true =>
      cases hsc : Carbon.lo12RelocScale? kind with
      | none => simp [hk, hsc] at h
      | some scale =>
        cases hr : relocSiteAt atom.relocs off with
        | none => simp [hk, hsc, hr] at h
        | some r =>
          simp only [hk, hsc, hr, Bool.and_eq_true, beq_iff_eq] at h
          obtain ⟨⟨⟨⟨hrk, htgt⟩, hadd⟩, hdec⟩, hlo12⟩ := h
          exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, rfl, scale, r, rfl, rfl,
            hrk, htgt, hadd, isStandaloneRelocOffset_of_isLdstLo12Kind hr (by rw [hrk]; exact hk),
            hdec, hlo12⟩

theorem checkFnMachInst_blr_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {argCount retCount : Nat} {preserveDMask : BitVec 8} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .blr argCount retCount preserveDMask } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst ∧
    argCount ≤ 8 ∧
    retCount ≤ 2 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    simp only [Bool.and_eq_true, Option.isNone_iff_eq_none, beq_iff_eq, decide_eq_true_eq] at h
    exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, h.1.1.1, h.1.1.2, h.1.2, h.2⟩

theorem checkFnMachInst_tailBr_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {argCount : Nat} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .tailBr argCount } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst ∧
    argCount ≤ 8 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    simp only [Bool.and_eq_true, Option.isNone_iff_eq_none, beq_iff_eq, decide_eq_true_eq] at h
    exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, h.1.1, h.1.2, h.2⟩

theorem checkFnMachInst_adrAnchor_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {anchorOff : Nat} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .adrAnchor anchorOff } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst ∧
    ∃ rd imm,
      inst = .adr false rd imm ∧
      BitVec.ofNat 64 off + imm = BitVec.ofNat 64 anchorOff ∧
      rd ≠ .sp ∧ rd ≠ .xzr := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    simp only [Bool.and_eq_true, Option.isNone_iff_eq_none, beq_iff_eq] at h
    obtain ⟨⟨hnone, hdec⟩, hinst⟩ := h
    cases inst with
    | adr page rd imm =>
      cases page with
      | true => simp at hinst
      | false =>
        simp only [Bool.and_eq_true, beq_iff_eq] at hinst
        have hne_sp : rd ≠ .sp := by intro hc; subst hc; cases hinst.1.2
        have hne_xzr : rd ≠ .xzr := by intro hc; subst hc; cases hinst.2
        exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, hnone, hdec,
          rd, imm, rfl, hinst.1.1, hne_sp, hne_xzr⟩
    | _ => simp at hinst

theorem checkFnMachInst_jumpTable_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {cases : List (BitVec 64 × Nat)} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .jumpTable cases } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst ∧
    (∃ rn, inst = .br rn ∧ rn ≠ .sp ∧ rn ≠ .xzr) ∧
    cases ≠ [] := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    simp only [Bool.and_eq_true, Option.isNone_iff_eq_none, beq_iff_eq, Bool.not_eq_true'] at h
    obtain ⟨⟨⟨hnone, hdec⟩, hinst⟩, hne⟩ := h
    have hcases_ne : cases ≠ [] := by intro hc; subst hc; simp at hne
    cases inst with
    | br rn =>
      simp only [Bool.and_eq_true] at hinst
      have hne_sp : rn ≠ .sp := by intro hc; subst hc; cases hinst.1
      have hne_xzr : rn ≠ .xzr := by intro hc; subst hc; cases hinst.2
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, hnone, hdec,
        ⟨rn, rfl, hne_sp, hne_xzr⟩, hcases_ne⟩
    | _ => simp at hinst

theorem checkFnMachInst_selfCall_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {argCount retCount : Nat} {isSret : Bool} {preserveDMask : BitVec 8}
    {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .selfCall symId argCount retCount isSret preserveDMask } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst ∧
    argCount ≤ 8 ∧
    retCount ≤ 2 ∧
    ∃ imm, inst = .bl imm ∧ BitVec.ofNat 64 off + imm = 0#64 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    simp only [Bool.and_eq_true, Option.isNone_iff_eq_none, beq_iff_eq, decide_eq_true_eq] at h
    obtain ⟨⟨⟨⟨hnone, hdec⟩, harg⟩, hret⟩, hinst⟩ := h
    cases inst with
    | bl imm =>
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, hnone, hdec, harg, hret,
        imm, rfl, beq_iff_eq.mp hinst⟩
    | _ => simp at hinst

theorem checkFnMachInst_selfTailCall_spec {atom : CodeAtom} {off : Nat} {inst : Instr}
    {symId : SymId} {argCount : Nat} {isSret : Bool} {allowGot : Bool}
    (h : checkFnMachInst atom off { inst := inst, reloc := .selfTailCall symId argCount isSret } allowGot = true) :
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    relocSiteAt atom.relocs off = none ∧
    Arm64.decode (word32OfBytesLE atom.bytes off) = some inst ∧
    argCount ≤ 8 ∧
    ∃ imm, inst = .b imm ∧ BitVec.ofNat 64 off + imm = 0#64 := by
  simp only [checkFnMachInst, FnMachInst.byteSize] at h
  split at h
  · cases h
  · rename_i hnb
    simp only [Bool.not_eq_true', Bool.and_eq_false_iff, not_or] at hnb
    simp only [Bool.and_eq_true, Option.isNone_iff_eq_none, beq_iff_eq, decide_eq_true_eq] at h
    obtain ⟨⟨⟨hnone, hdec⟩, harg⟩, hinst⟩ := h
    cases inst with
    | b imm =>
      exact ⟨of_not_decide_false hnb.1, of_not_decide_false hnb.2, hnone, hdec, harg,
        imm, rfl, beq_iff_eq.mp hinst⟩
    | _ => simp at hinst

theorem checkFnMachBlocks_getElem? {atom : CodeAtom} {allowGot : Bool} :
    ∀ {bs : List FnMachBlock} {bid : Nat} {b : FnMachBlock},
      checkFnMachBlocks atom bs allowGot = true →
      bs[bid]? = some b →
      checkFnMachBlock atom b allowGot = true
  | [], _, _, _, hget => by simp at hget
  | b0 :: rest, 0, b, hchk, hget => by
      simp only [List.getElem?_cons_zero, Option.some.injEq] at hget
      subst hget
      unfold checkFnMachBlocks at hchk
      exact (Bool.and_eq_true _ _ |>.mp hchk).1
  | _ :: rest, bid + 1, b, hchk, hget => by
      unfold checkFnMachBlocks at hchk
      exact checkFnMachBlocks_getElem? (Bool.and_eq_true _ _ |>.mp hchk).2 hget

theorem checkFnMachBlocksSym_getElem? {symSigs : List (TargetRef × Nat × Nat)}
    {sretSyms : List SymId} {selfAtomId? : Option AtomId} :
    ∀ {bs : List FnMachBlock} {bid : Nat} {b : FnMachBlock},
      checkFnMachBlocksSym symSigs bs sretSyms selfAtomId? = true →
      bs[bid]? = some b →
      checkFnMachInstsSym symSigs b.insts sretSyms selfAtomId? = true ∧
      (match b.term with | none => true | some t => checkFnMachInstSym symSigs t sretSyms selfAtomId?) = true
  | [], _, _, _, hget => by simp at hget
  | b0 :: rest, 0, b, hchk, hget => by
      simp only [List.getElem?_cons_zero, Option.some.injEq] at hget
      subst hget
      unfold checkFnMachBlocksSym at hchk
      simp only [Bool.and_eq_true] at hchk
      exact ⟨hchk.1.1, hchk.1.2⟩
  | _ :: rest, bid + 1, b, hchk, hget => by
      unfold checkFnMachBlocksSym at hchk
      simp only [Bool.and_eq_true] at hchk
      exact checkFnMachBlocksSym_getElem? hchk.2 hget

theorem checkFnMachAtom_block {atom : CodeAtom} {m : FnMachCFG} {bid : Nat} {b : FnMachBlock}
    {allowGot : Bool}
    (h : checkFnMachAtom atom m allowGot = true) (hb : m.blocks[bid]? = some b) :
    Nat.max atom.align 4 % 4 = 0 ∧
    checkFnMachBlock atom b allowGot = true ∧
    checkFnMachInstsSym m.symSigs b.insts m.sretSyms (some atom.id) = true := by
  unfold checkFnMachAtom at h
  simp only [Bool.and_eq_true, decide_eq_true_eq] at h
  exact ⟨h.1.1, checkFnMachBlocks_getElem? h.1.2 hb, (checkFnMachBlocksSym_getElem? h.2 hb).1⟩

theorem checkFnMachAtom_block_term_sym {atom : CodeAtom} {m : FnMachCFG} {bid : Nat} {b : FnMachBlock}
    {allowGot : Bool}
    (h : checkFnMachAtom atom m allowGot = true) (hb : m.blocks[bid]? = some b) :
    (match b.term with | none => true | some t => checkFnMachInstSym m.symSigs t m.sretSyms (some atom.id)) = true := by
  unfold checkFnMachAtom at h
  simp only [Bool.and_eq_true, decide_eq_true_eq] at h
  exact (checkFnMachBlocksSym_getElem? h.2 hb).2

theorem checkFnMachInst_noGot {atom : CodeAtom} {off : Nat} {mi : FnMachInst}
    (h : checkFnMachInst atom off mi false = true) :
    ∀ t, mi.reloc.gotTarget? = some t → False := by
  intro t ht
  rcases mi with ⟨inst, rel⟩
  cases rel <;> simp [RelocExpect.gotTarget?] at ht
  all_goals
    simp [checkFnMachInst] at h

theorem checkFnMachInst_mono_got {atom : CodeAtom} {off : Nat} {mi : FnMachInst}
    (h : checkFnMachInst atom off mi false = true) :
    checkFnMachInst atom off mi true = true := by
  rcases mi with ⟨inst, rel⟩
  cases rel <;> simp only [checkFnMachInst] at h ⊢
  all_goals first | exact h | (split at h <;> simp at h)

theorem checkFnMachInst_of_got_noGot {atom : CodeAtom} {off : Nat} {mi : FnMachInst}
    (h : checkFnMachInst atom off mi true = true)
    (hno : mi.reloc.gotTarget? = none) :
    checkFnMachInst atom off mi false = true := by
  rcases mi with ⟨inst, rel⟩
  cases rel <;> simp [RelocExpect.gotTarget?] at hno
  all_goals exact h

theorem checkFnMachInsts_noGot {atom : CodeAtom} :
    ∀ {off : Nat} {insts : List FnMachInst},
      checkFnMachInsts atom off insts false = true →
      ∀ mi ∈ insts, ∀ t, mi.reloc.gotTarget? = some t → False
  | _, [], _, _, hmem, _, _ => by cases hmem
  | off, mi0 :: rest, hchk, mi, hmem, t, ht => by
      unfold checkFnMachInsts at hchk
      obtain ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hchk
      cases List.mem_cons.mp hmem with
      | inl heq => subst heq; exact checkFnMachInst_noGot h1 t ht
      | inr htail => exact checkFnMachInsts_noGot h2 mi htail t ht

private theorem fnMachInstsGotTargets_eq_nil_of_check {atom : CodeAtom} :
    ∀ {off : Nat} {insts : List FnMachInst},
      checkFnMachInsts atom off insts false = true →
      fnMachInstsGotTargets insts = []
  | _, [], _ => rfl
  | off, mi :: rest, hchk => by
      unfold checkFnMachInsts at hchk
      obtain ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hchk
      unfold fnMachInstsGotTargets
      cases hgt : mi.reloc.gotTarget? with
      | none => exact fnMachInstsGotTargets_eq_nil_of_check h2
      | some t => exact False.elim (checkFnMachInst_noGot h1 t hgt)

private theorem checkFnMachInsts_mono_got {atom : CodeAtom} :
    ∀ {off : Nat} {insts : List FnMachInst},
      checkFnMachInsts atom off insts false = true →
      checkFnMachInsts atom off insts true = true
  | _, [], _ => rfl
  | off, mi :: rest, hchk => by
      unfold checkFnMachInsts at hchk ⊢
      obtain ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hchk
      exact Bool.and_eq_true _ _ |>.mpr ⟨checkFnMachInst_mono_got h1, checkFnMachInsts_mono_got h2⟩

private theorem checkFnMachInsts_of_got_noGot {atom : CodeAtom} :
    ∀ {off : Nat} {insts : List FnMachInst},
      checkFnMachInsts atom off insts true = true →
      fnMachInstsGotTargets insts = [] →
      checkFnMachInsts atom off insts false = true
  | _, [], _, _ => rfl
  | off, mi :: rest, hchk, hnil => by
      unfold checkFnMachInsts at hchk ⊢
      obtain ⟨h1, h2⟩ := Bool.and_eq_true _ _ |>.mp hchk
      unfold fnMachInstsGotTargets at hnil
      cases hgt : mi.reloc.gotTarget? with
      | some t => rw [hgt] at hnil; cases hnil
      | none =>
        rw [hgt] at hnil
        exact Bool.and_eq_true _ _ |>.mpr
          ⟨checkFnMachInst_of_got_noGot h1 hgt, checkFnMachInsts_of_got_noGot h2 hnil⟩

private theorem checkFnMachBlocks_mono_got {atom : CodeAtom} :
    ∀ {bs : List FnMachBlock},
      checkFnMachBlocks atom bs false = true →
      checkFnMachBlocks atom bs true = true
  | [], _ => rfl
  | b :: rest, hchk => by
      unfold checkFnMachBlocks at hchk ⊢
      obtain ⟨hb, hr⟩ := Bool.and_eq_true _ _ |>.mp hchk
      unfold checkFnMachBlock at hb ⊢
      obtain ⟨hi, ht⟩ := Bool.and_eq_true _ _ |>.mp hb
      refine Bool.and_eq_true _ _ |>.mpr ⟨Bool.and_eq_true _ _ |>.mpr ⟨checkFnMachInsts_mono_got hi, ?_⟩,
        checkFnMachBlocks_mono_got hr⟩
      cases hterm : b.term with
      | none => rfl
      | some t => rw [hterm] at ht; exact checkFnMachInst_mono_got ht

private theorem gotTargets_eq_nil_of_checkBlocks {atom : CodeAtom} :
    ∀ {bs : List FnMachBlock},
      checkFnMachBlocks atom bs false = true →
      bs.flatMap FnMachBlock.gotTargets = []
  | [], _ => rfl
  | b :: rest, hchk => by
      unfold checkFnMachBlocks at hchk
      obtain ⟨hb, hr⟩ := Bool.and_eq_true _ _ |>.mp hchk
      unfold checkFnMachBlock at hb
      obtain ⟨hi, ht⟩ := Bool.and_eq_true _ _ |>.mp hb
      have hbi : fnMachInstsGotTargets b.insts = [] := fnMachInstsGotTargets_eq_nil_of_check hi
      have hbt : (match b.term with | some mi => mi.reloc.gotTarget?.toList | none => []) = [] := by
        cases hterm : b.term with
        | none => rfl
        | some mi =>
          rw [hterm] at ht
          cases hgt : mi.reloc.gotTarget? with
          | none => simp [hgt]
          | some t => exact False.elim (checkFnMachInst_noGot ht t hgt)
      simp [List.flatMap_cons, FnMachBlock.gotTargets, hbi, hbt, gotTargets_eq_nil_of_checkBlocks hr]

private theorem checkFnMachBlocks_of_got_noGot {atom : CodeAtom} :
    ∀ {bs : List FnMachBlock},
      checkFnMachBlocks atom bs true = true →
      bs.flatMap FnMachBlock.gotTargets = [] →
      checkFnMachBlocks atom bs false = true
  | [], _, _ => rfl
  | b :: rest, hchk, hnil => by
      unfold checkFnMachBlocks at hchk ⊢
      obtain ⟨hb, hr⟩ := Bool.and_eq_true _ _ |>.mp hchk
      simp only [List.flatMap_cons, List.append_eq_nil_iff, FnMachBlock.gotTargets] at hnil
      rcases hnil with ⟨⟨hbi, hbt⟩, hrest⟩
      unfold checkFnMachBlock at hb ⊢
      obtain ⟨hi, ht⟩ := Bool.and_eq_true _ _ |>.mp hb
      refine Bool.and_eq_true _ _ |>.mpr
        ⟨Bool.and_eq_true _ _ |>.mpr ⟨checkFnMachInsts_of_got_noGot hi hbi, ?_⟩,
         checkFnMachBlocks_of_got_noGot hr hrest⟩
      cases hterm : b.term with
      | none => rfl
      | some mi =>
        rw [hterm] at ht hbt
        dsimp only at ht hbt ⊢
        cases hgt : mi.reloc.gotTarget? with
        | none => exact checkFnMachInst_of_got_noGot ht hgt
        | some t => simp [hgt] at hbt

theorem checkFnMachAtom_mono_got {atom : CodeAtom} {m : FnMachCFG}
    (h : checkFnMachAtom atom m false = true) :
    checkFnMachAtom atom m true = true := by
  unfold checkFnMachAtom at h ⊢
  simp only [Bool.and_eq_true] at h ⊢
  exact ⟨⟨h.1.1, checkFnMachBlocks_mono_got h.1.2⟩, h.2⟩

theorem checkFnMachAtom_noGot {atom : CodeAtom} {m : FnMachCFG}
    (h : checkFnMachAtom atom m false = true) :
    m.hasGotRelocs = false := by
  unfold checkFnMachAtom at h
  simp only [Bool.and_eq_true] at h
  unfold FnMachCFG.hasGotRelocs FnMachCFG.gotTargets
  rw [gotTargets_eq_nil_of_checkBlocks h.1.2]
  rfl

theorem checkFnMachAtom_of_got_noGot {atom : CodeAtom} {m : FnMachCFG}
    (h : checkFnMachAtom atom m true = true)
    (hno : m.hasGotRelocs = false) :
    checkFnMachAtom atom m false = true := by
  unfold FnMachCFG.hasGotRelocs FnMachCFG.gotTargets at hno
  have hnil : m.blocks.flatMap FnMachBlock.gotTargets = [] := by
    cases hgt : m.blocks.flatMap FnMachBlock.gotTargets with
    | nil => rfl
    | cons _ _ => rw [hgt] at hno; cases hno
  unfold checkFnMachAtom at h ⊢
  simp only [Bool.and_eq_true] at h ⊢
  exact ⟨⟨h.1.1, checkFnMachBlocks_of_got_noGot h.1.2 hnil⟩, h.2⟩

theorem findFnBlockByOffAux_spec (targetOff : Nat) :
    ∀ (idx : Nat) (bs : List FnMachBlock) (res : Nat),
      findFnBlockByOffAux targetOff idx bs = some res →
      idx ≤ res ∧ ∃ b, bs[res - idx]? = some b ∧ b.startOff = targetOff := by
  intro idx bs
  induction bs generalizing idx with
  | nil => intro res h; simp [findFnBlockByOffAux] at h
  | cons b rest ih =>
    intro res h
    unfold findFnBlockByOffAux at h
    by_cases heq : (b.startOff == targetOff) = true
    · simp only [heq, ↓reduceIte, Option.some.injEq] at h
      subst h
      exact ⟨Nat.le_refl _, b, by simp, beq_iff_eq.mp heq⟩
    · have hf : (b.startOff == targetOff) = false := Bool.eq_false_iff.mpr heq
      simp only [hf, Bool.false_eq_true, ↓reduceIte] at h
      obtain ⟨hle, b', hb', hoff⟩ := ih (idx + 1) res h
      refine ⟨by omega, b', ?_, hoff⟩
      have hsub : res - idx = (res - (idx + 1)) + 1 := by omega
      rw [hsub]; exact hb'

theorem FnMachCFG.findBlockByOff_spec {m : FnMachCFG} {targetOff res : Nat}
    (h : m.findBlockByOff targetOff = some res) :
    ∃ b, m.blocks[res]? = some b ∧ b.startOff = targetOff := by
  obtain ⟨_, b, hb, hoff⟩ := findFnBlockByOffAux_spec targetOff 0 m.blocks res h
  simpa using ⟨b, hb, hoff⟩

end VDec.Lift
