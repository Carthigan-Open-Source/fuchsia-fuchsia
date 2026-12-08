/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.Regs
public import ProofLib.VDec.Lift.FnCFG
public import ProofLib.VDec.Lift.LeafLift

/-!
# Function Lifter Frame Layout, Symbolic Values, & Abstract State (`VDec.Lift.FnLiftState`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Contents**:
  - Total stack frame partition (`FrameLayout`) splitting `[entrySp - frameSize, entrySp)` into
    disjoint `alloca` (IR-visible), `slot` (private 4/8/16B save/spill), and `pad` intervals.
  - Abstract-location domain `Loc` (`gpr`, `vreg`, `slot`) and symbolic value domain `SymVal`
    (`.ssa`, `.entrySp`, `.savedCallee`).
  - Per-block entry certificates (`FnBlockInHint`, `FnHints`) and lifter state (`FnLiftState`)
    with register/slot manipulation, `.entrySp` materialization, call clobbering, and strict
    frame-pointer-relative private slot resolution.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Total Stack Frame Partition (`FrameLayout`) -/

/-- A contiguous region inside `[entrySp - frameSize, entrySp)`, addressed by offset `off`
    from the bottom of the frame (`entrySp - frameSize`). -/
inductive FrameRegion where
  | alloca (id : Nat) (off : Nat) (sz : Nat)
  | slot (id : Nat) (off : Nat) (width : Nat)
  | pad (off : Nat) (sz : Nat)
  deriving Repr

/-- Complete static stack-frame partition for a function. -/
structure FrameLayout where
  frameSize : Nat
  maxCalleeStack : Nat
  regions : List FrameRegion
  deriving Repr

/-- Check that `regions` form an exact contiguous partition of `[curOff, frameSize)` with
    sequential alloca/slot IDs and aligned 4/8/16-byte private slots. -/
@[expose] def checkFramePartitionAux (frameSize : Nat) :
    Nat → Nat → Nat → List FrameRegion → Bool
  | curOff, _, _, [] => curOff == frameSize
  | curOff, nextAlloca, nextSlot, .alloca id off sz :: rest =>
      (id == nextAlloca) && (off == curOff) && decide (0 < sz) &&
      checkFramePartitionAux frameSize (curOff + sz) (nextAlloca + 1) nextSlot rest
  | curOff, nextAlloca, nextSlot, .slot id off w :: rest =>
      (id == nextSlot) && (off == curOff) &&
      (w == 4 || w == 8 || w == 16) && (off % w == 0) &&
      checkFramePartitionAux frameSize (curOff + w) nextAlloca (nextSlot + 1) rest
  | curOff, nextAlloca, nextSlot, .pad off sz :: rest =>
      (off == curOff) && decide (0 < sz) &&
      checkFramePartitionAux frameSize (curOff + sz) nextAlloca nextSlot rest

/-- Validate frame alignment, size cap (`≤ 1048576`), callee stack alignment, and total partition. -/
@[expose] def FrameLayout.checkValid (lay : FrameLayout) : Bool :=
  (lay.frameSize % 16 == 0) &&
  decide (lay.frameSize ≤ 1048576) &&
  checkFramePartitionAux lay.frameSize 0 0 0 lay.regions

/-- Check that every escaped `alloca` starts at an 8-byte aligned offset from frame bottom. -/
@[expose] def FrameLayout.allAllocasAligned8 (lay : FrameLayout) : Bool :=
  lay.regions.all fun
    | .alloca _ off _ => off % 8 == 0
    | _ => true

/-- Check that every escaped `alloca` is guaranteed non-null (either `0 < maxCalleeStack`
    or every alloca sits at a strictly positive offset from frame bottom). -/
@[expose] def FrameLayout.allAllocasNonNull (lay : FrameLayout) : Bool :=
  decide (0 < lay.maxCalleeStack) ||
  lay.regions.all fun
    | .alloca _ off _ => decide (0 < off)
    | _ => true

/-- Overriding `maxCalleeStack` to any strictly positive `mcs` guarantees `allAllocasNonNull = true`
    even when `mcs` is symbolic (so callers do not depend on `by decide`). -/
theorem FrameLayout.allAllocasNonNull_withMaxCalleeStack (lay : FrameLayout) {mcs : Nat}
    (hpos : 0 < mcs) :
    ({ lay with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true := by
  simp [FrameLayout.allAllocasNonNull, hpos]

/-- Alias for `FrameLayout.allAllocasNonNull_withMaxCalleeStack` highlighting the `0 < mcs` guard. -/
theorem FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_pos (lay : FrameLayout) {mcs : Nat}
    (hpos : 0 < mcs) :
    ({ lay with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
  FrameLayout.allAllocasNonNull_withMaxCalleeStack lay hpos

/-- Monotonicity of `FrameLayout.allAllocasNonNull` when increasing `maxCalleeStack`. -/
theorem FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le (lay : FrameLayout) {mcs : Nat}
    (h : lay.allAllocasNonNull = true) (hle : lay.maxCalleeStack ≤ mcs) :
    ({ lay with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true := by
  simp only [FrameLayout.allAllocasNonNull, Bool.or_eq_true, decide_eq_true_eq] at h ⊢
  rcases h with hpos | hall
  · left; omega
  · right; exact hall

/-- Byte sizes of all escaped `alloca` regions in order `0 .. n-1`. -/
@[expose] def FrameLayout.allocaSizesAux : List FrameRegion → List Nat
  | [] => []
  | .alloca _ _ sz :: rest => sz :: allocaSizesAux rest
  | _ :: rest => allocaSizesAux rest

@[expose] def FrameLayout.allocaSizes (lay : FrameLayout) : List Nat :=
  FrameLayout.allocaSizesAux lay.regions

/-- Offset (from frame bottom `entrySp - frameSize`) of alloca `id`. -/
@[expose] def FrameLayout.allocaOffAux (target : Nat) : List FrameRegion → Option Nat
  | [] => none
  | .alloca id off _ :: rest => if id == target then some off else allocaOffAux target rest
  | _ :: rest => allocaOffAux target rest

/-- Slot metadata `(off, width)` for all private slots in order `0 .. m-1`. -/
@[expose] def FrameLayout.slotMetaAux : List FrameRegion → List (Nat × Nat)
  | [] => []
  | .slot _ off w :: rest => (off, w) :: slotMetaAux rest
  | _ :: rest => slotMetaAux rest

@[expose] def FrameLayout.slotMeta (lay : FrameLayout) : List (Nat × Nat) :=
  FrameLayout.slotMetaAux lay.regions

@[expose] def FrameLayout.numSlots (lay : FrameLayout) : Nat :=
  lay.slotMeta.length

/-- Look up a private slot matching exact `(off, width)` (offset from frame bottom). -/
@[expose] def FrameLayout.findSlotExactAux (off width : Nat) : List FrameRegion → Option Nat
  | [] => none
  | .slot id sOff sW :: rest =>
      if sOff == off && sW == width then some id else findSlotExactAux off width rest
  | _ :: rest => findSlotExactAux off width rest

@[expose] def FrameLayout.findSlotExact (lay : FrameLayout) (off width : Nat) : Option Nat :=
  FrameLayout.findSlotExactAux off width lay.regions

/-- Check whether `[off, off + width)` lies completely inside some private `.pad` region. -/
@[expose] def FrameLayout.isInPadAux (off width : Nat) : List FrameRegion → Bool
  | [] => false
  | .pad pOff pSz :: rest =>
      (decide (pOff ≤ off) && decide (off + width ≤ pOff + pSz)) || isInPadAux off width rest
  | _ :: rest => isInPadAux off width rest

@[expose] def FrameLayout.isInPad (lay : FrameLayout) (off width : Nat) : Bool :=
  FrameLayout.isInPadAux off width lay.regions

/-- Look up an escaped `alloca` whose `[aOff, aOff + sz)` contains `[off, off + width)`. -/
@[expose] def FrameLayout.findAllocaMemAux (off width : Nat) : List FrameRegion → Option (Nat × Int)
  | [] => none
  | .alloca id aOff sz :: rest =>
      if decide (aOff ≤ off) && decide (off + width ≤ aOff + sz) then
        some (id, Int.ofNat (off - aOff))
      else findAllocaMemAux off width rest
  | _ :: rest => findAllocaMemAux off width rest

@[expose] def FrameLayout.findAllocaMem (lay : FrameLayout) (off width : Nat) : Option (Nat × Int) :=
  FrameLayout.findAllocaMemAux off width lay.regions

/-- First pass for `findAllocaPtr`: prefer a strictly interior alloca (`aOff ≤ off < aOff + sz`)
    so adjacent allocas `[0, 16)` and `[16, 32)` resolve `off = 16` to `(1, 0)`. -/
@[expose] def FrameLayout.findAllocaPtrStrictAux (off : Nat) : List FrameRegion → Option (Nat × Int)
  | [] => none
  | .alloca id aOff sz :: rest =>
      if decide (aOff ≤ off) && decide (off < aOff + sz) then
        some (id, Int.ofNat (off - aOff))
      else findAllocaPtrStrictAux off rest
  | _ :: rest => findAllocaPtrStrictAux off rest

/-- Fallback pass for `findAllocaPtr`: allow one-past-end pointers (`aOff ≤ off ≤ aOff + sz`)
    for loop bounds when no strictly interior alloca contains `off`. -/
@[expose] def FrameLayout.findAllocaPtrAux (off : Nat) : List FrameRegion → Option (Nat × Int)
  | [] => none
  | .alloca id aOff sz :: rest =>
      if decide (aOff ≤ off) && decide (off ≤ aOff + sz) then
        some (id, Int.ofNat (off - aOff))
      else findAllocaPtrAux off rest
  | _ :: rest => findAllocaPtrAux off rest

/-- Look up an escaped `alloca` for materializing an escaped pointer, preferring strictly interior
    allocas (`aOff ≤ off < aOff + sz`) before falling back to one-past-end (`aOff ≤ off ≤ aOff + sz`). -/
@[expose] def FrameLayout.findAllocaPtr (lay : FrameLayout) (off : Nat) : Option (Nat × Int) :=
  match FrameLayout.findAllocaPtrStrictAux off lay.regions with
  | some res => some res
  | none => FrameLayout.findAllocaPtrAux off lay.regions

/-! ## 2. Abstract Locations, Symbolic Values, & Per-Block Certificates -/

/-- AAPCS64 callee-saved GPRs (`x19`–`x29`), link register `x30`, plus platform register `x18`
    (tracked under `AbiFlavor.fixedX18`). -/
inductive CalleeReg where
  | x18 | x19 | x20 | x21 | x22 | x23 | x24 | x25 | x26 | x27 | x28 | x29 | x30
  deriving Repr

@[expose] def CalleeReg.toIdx : CalleeReg → BitVec 5
  | .x18 => 18#5
  | .x19 => 19#5 | .x20 => 20#5 | .x21 => 21#5 | .x22 => 22#5
  | .x23 => 23#5 | .x24 => 24#5 | .x25 => 25#5 | .x26 => 26#5
  | .x27 => 27#5 | .x28 => 28#5 | .x29 => 29#5 | .x30 => 30#5

/-- Core Linux/SysV callee-saved GPRs (`x19`–`x29`) plus link register `x30`. -/
@[expose] def CalleeReg.all : List CalleeReg :=
  [.x19, .x20, .x21, .x22, .x23, .x24, .x25, .x26, .x27, .x28, .x29, .x30]

/-- Callee-saved GPRs plus `x30` required to be restored under `flavor`. -/
@[expose] def CalleeReg.allFor : Carbon.AbiFlavor → List CalleeReg
  | .sysv => CalleeReg.all
  | .fixedX18 => .x18 :: CalleeReg.all

/-- AAPCS64 callee-saved SIMD registers (`d8`–`d15`, low 64 bits). -/
inductive SimdCalleeReg where
  | d8 | d9 | d10 | d11 | d12 | d13 | d14 | d15
  deriving Repr

@[expose] def SimdCalleeReg.toIdx : SimdCalleeReg → BitVec 5
  | .d8  => 8#5  | .d9  => 9#5  | .d10 => 10#5 | .d11 => 11#5
  | .d12 => 12#5 | .d13 => 13#5 | .d14 => 14#5 | .d15 => 15#5

@[expose] def SimdCalleeReg.bitIdx : SimdCalleeReg → Nat
  | .d8  => 0 | .d9  => 1 | .d10 => 2 | .d11 => 3
  | .d12 => 4 | .d13 => 5 | .d14 => 6 | .d15 => 7

@[expose] def SimdCalleeReg.ofVReg? : VReg → Option SimdCalleeReg
  | 8#5  => some .d8  | 9#5  => some .d9  | 10#5 => some .d10 | 11#5 => some .d11
  | 12#5 => some .d12 | 13#5 => some .d13 | 14#5 => some .d14 | 15#5 => some .d15
  | _ => none

@[expose] def SimdCalleeReg.all : List SimdCalleeReg :=
  [.d8, .d9, .d10, .d11, .d12, .d13, .d14, .d15]

/-- Symbolic value carried in an abstract location (GPR or private stack slot). -/
inductive SymVal where
  | ssa (id : Nat) (ty : Ty)
  | entrySp (off : Int)
  | savedCallee (r : CalleeReg)
  | savedD (r : SimdCalleeReg)
  | symPage (symId : SymId) (target : TargetRef) (addend : Int)
  | gotPage (symId : SymId) (target : TargetRef)
  | codeAnchor (anchorOff : Nat)
  | codeTarget (anchorOff : Nat) (offId : Nat) (shift : Nat)
  deriving Repr

/-- Whether `sv` is a pure symbolic (non-SSA) value allowed in `FnBlockInHint.symLocs`. -/
@[expose] def SymVal.isSymbolic : SymVal → Bool
  | .entrySp _ => true
  | .savedCallee _ => true
  | .savedD _ => true
  | .symPage _ _ _ => true
  | .gotPage _ _ => true
  | .codeAnchor _ => true
  | .codeTarget _ _ _ => false
  | .ssa _ _ => false

/-- Unified abstract location (register, private stack slot, or SIMD vector register). -/
inductive Loc where
  | gpr (idx : BitVec 5)
  | slot (id : Nat)
  | vreg (idx : BitVec 5)
  deriving Repr

/-- Per-block entry certificate emitted by `arm64-decompile` and checked at every edge. -/
structure FnBlockInHint where
  spOff : Int
  symLocs : List (Loc × SymVal) := []
  ssaLocs : List (Loc × Ty) := []
  hasFlags : Bool := false
  dSaved : BitVec 8 := 0xff#8
  deriving Repr, Inhabited

/-- Complete function-level decompilation hints. -/
structure FnHints where
  layout : FrameLayout
  blockIns : List FnBlockInHint
  retRegs : List (Reg × Ty) := []
  deriving Repr

/-! ## 3. Function Lifter State (`FnLiftState`) & Helpers -/

structure FnLiftState where
  spOff : Int
  gpr : RegTree (Option SymVal)
  vreg : RegTree (Option Nat)
  slots : List (Option SymVal)
  flags : Option Nat
  nextId : Nat
  revOps : List Op
  dSaved : BitVec 8 := 0xff#8
  deriving Repr

@[expose] section
deriving instance DecidableEq for FrameRegion, FrameLayout, CalleeReg, SimdCalleeReg, SymVal, Loc,
  FnBlockInHint, FnHints, FnLiftState
end

@[expose] def FnLiftState.pushOp (st : FnLiftState) (op : Op) : Nat × FnLiftState :=
  (st.nextId, { st with nextId := st.nextId + 1, revOps := op :: st.revOps })

@[expose] def FnLiftState.pushPairOp (st : FnLiftState) (op : Op) : Nat × FnLiftState :=
  (st.nextId, { st with nextId := st.nextId + 2, revOps := op :: st.revOps })

@[expose] def FnLiftState.pushEffect (st : FnLiftState) (op : Op) : FnLiftState :=
  { st with revOps := op :: st.revOps }

@[expose] def FnLiftState.pushCallOp (st : FnLiftState) (op : Op) (retCount : Nat) :
    Nat × FnLiftState :=
  (st.nextId, { st with
    nextId := st.nextId + retCount
    revOps := op :: st.revOps })

@[expose] def FnLiftState.pushCall (st : FnLiftState) (sym : SymId) (argDbs : List Nat) (retCount : Nat) :
    Nat × FnLiftState :=
  (st.nextId, { st with
    nextId := st.nextId + retCount
    revOps := .call sym argDbs retCount :: st.revOps })

/-- Predicate selecting AAPCS64 callee-saved SIMD registers (`d8..d15`). -/
@[expose] def isCalleeSavedVregIdx (idx : Nat) : Bool :=
  decide (8 ≤ idx) && decide (idx ≤ 15)

@[expose] def FnLiftState.getLoc (st : FnLiftState) : Loc → Option SymVal
  | .gpr idx => if decide (idx.toNat < 31) then st.gpr.get idx.toNat else none
  | .slot id => (st.slots[id]?).join
  | .vreg idx => (st.vreg.get idx.toNat).map (fun id => .ssa id .v128)

@[expose] def FnLiftState.setLoc (st : FnLiftState) : Loc → Option SymVal → Option FnLiftState
  | .gpr idx, v =>
      if decide (idx.toNat < 31) then some { st with gpr := st.gpr.set v idx.toNat } else none
  | .slot id, v =>
      if decide (id < st.slots.length) then some { st with slots := st.slots.set id v } else none
  | .vreg idx, none =>
      some { st with vreg := st.vreg.set none idx.toNat }
  | .vreg idx, some (.ssa id .v128) =>
      some { st with vreg := st.vreg.set (some id) idx.toNat }
  | .vreg _, some _ => none

@[expose] def FnLiftState.writeGpr (st : FnLiftState) (rd : Reg) (v : SymVal) : Option FnLiftState :=
  match rd with
  | .xzr => some st
  | .sp => none
  | .gpr idx =>
      if decide (idx.toNat < 31) then some { st with gpr := st.gpr.set (some v) idx.toNat } else none

/-- Read the tracked symbolic value of a general-purpose register (`x0..x30`; `sp`/`xzr` return `none`). -/
@[expose] def FnLiftState.readGpr (st : FnLiftState) (r : Reg) : Option SymVal :=
  match r with
  | .gpr idx => if decide (idx.toNat < 31) then st.gpr.get idx.toNat else none
  | .sp | .xzr => none

/-- Clear the `dSaved` preservation bit for `vd` if `vd` is one of `v8..v15`. -/
@[expose] def clearDSaved (mask : BitVec 8) (vd : VReg) : BitVec 8 :=
  match SimdCalleeReg.ofVReg? vd with
  | some c => mask &&& ~~~(1#8 <<< c.bitIdx)
  | none => mask

/-- Set the `dSaved` preservation bit for callee-saved SIMD register `c`. -/
@[expose] def setDSaved (mask : BitVec 8) (c : SimdCalleeReg) : BitVec 8 :=
  mask ||| (1#8 <<< c.bitIdx)

/-- Write a `.v128` SSA value to a SIMD register (clearing its `dSaved` bit if `v8..v15`). -/
@[expose] def FnLiftState.writeVreg (st : FnLiftState) (vd : VReg) (id : Nat) : Option FnLiftState :=
  some { st with
    vreg := st.vreg.set (some id) vd.toNat
    dSaved := clearDSaved st.dSaved vd }

/-- Mark callee-saved SIMD register `c` (`d8..d15`) restored from a private stack slot,
    setting its `dSaved` bit and clearing any stale `.v128` SSA binding at `c`. -/
@[expose] def FnLiftState.restoreDSaved (st : FnLiftState) (c : SimdCalleeReg) : FnLiftState :=
  { st with
    vreg := st.vreg.set none c.toIdx.toNat
    dSaved := setDSaved st.dSaved c }

/-- Read a live `.v128` SSA ID from a SIMD vector register. -/
@[expose] def FnLiftState.readVreg (st : FnLiftState) (vn : VReg) : Option Nat :=
  st.vreg.get vn.toNat

@[expose] def FnLiftState.emit0 (st : FnLiftState) (op : PureOp) : Nat × FnLiftState :=
  st.pushOp (.pure op [])

@[expose] def FnLiftState.emit1 (st : FnLiftState) (op : PureOp) (a : Nat) : Nat × FnLiftState :=
  st.pushOp (.pure op [toDeBruijn st.nextId a])

@[expose] def FnLiftState.emit2 (st : FnLiftState) (op : PureOp) (a b : Nat) : Nat × FnLiftState :=
  st.pushOp (.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b])

@[expose] def FnLiftState.emit3 (st : FnLiftState) (op : PureOp) (a b c : Nat) : Nat × FnLiftState :=
  st.pushOp (.pure op [toDeBruijn st.nextId a, toDeBruijn st.nextId b, toDeBruijn st.nextId c])

/-- Materialize an `.entrySp off` symbolic pointer as a `PureOp.allocaAddr` SSA value using `lay`. -/
@[expose] def materializeEntrySp (lay : FrameLayout) (st : FnLiftState) (off : Int) :
    Option (Nat × FnLiftState) :=
  let relInt : Int := Int.ofNat lay.frameSize + off
  if decide (0 ≤ relInt) then
    match lay.findAllocaPtr relInt.toNat with
    | some (aId, delta) => some (st.emit0 (.allocaAddr aId delta))
    | none => none
  else none

/-- Extract the target `AllocaId` emitted by `materializeEntrySp` (if it succeeded). -/
@[expose] def entrySpAllocaId? (mat : Option (Nat × FnLiftState)) : Option Nat :=
  match mat with
  | some (_, st1) =>
      match st1.revOps with
      | .pure (.allocaAddr aId _) [] :: _ => some aId
      | _ => none
  | none => none

/-- Return `true` iff two `materializeEntrySp` results resolve to the same escaped alloca ID. -/
@[expose] def isSameEntrySpAlloca (matBase matTarget : Option (Nat × FnLiftState)) : Bool :=
  match entrySpAllocaId? matBase, entrySpAllocaId? matTarget with
  | some idBase, some idTarget => idBase == idTarget
  | _, _ => false

/-- Materialize a `SymVal` into a 64-bit SSA value (emitting `.undef64` for non-SSA symbolic tokens
    such as untouched callee-saved registers, symbol pages, code anchors, and code targets). -/
@[expose] def materialize64 (lay : FrameLayout) (st : FnLiftState) : SymVal → Option (Nat × FnLiftState)
  | .ssa id .i64 => some (id, st)
  | .ssa id .i32 => some (st.emit1 .zext32to64 id)
  | .ssa _ _ => none
  | .entrySp off => materializeEntrySp lay st off
  | .savedCallee _ | .savedD _ | .symPage _ _ _ | .gotPage _ _ | .codeAnchor _ | .codeTarget _ _ _ =>
      some (st.pushOp .undef64)

/-- Materialize a `SymVal` into a 32-bit SSA value (emitting `.undef64` + `.trunc64to32` for
    non-SSA symbolic tokens such as untouched callee-saved registers and code targets). -/
@[expose] def materialize32 (st : FnLiftState) : SymVal → Option (Nat × FnLiftState)
  | .ssa id .i32 => some (id, st)
  | .ssa id .i64 => some (st.emit1 .trunc64to32 id)
  | .savedCallee _ | .savedD _ | .symPage _ _ _ | .gotPage _ _ | .codeAnchor _ | .codeTarget _ _ _ =>
      let (id64, st1) := st.pushOp .undef64
      some (st1.emit1 .trunc64to32 id64)
  | _ => none

/-- Read register `r` (including `xzr` and `sp`!) as a 64-bit SSA value. -/
@[expose] def FnLiftState.readReg64 (lay : FrameLayout) (st : FnLiftState) (r : Reg) :
    Option (Nat × FnLiftState) :=
  match r with
  | .xzr => some (st.emit0 (.const64 0#64))
  | .sp => materializeEntrySp lay st st.spOff
  | .gpr idx =>
      if decide (idx.toNat < 31) then
        match st.gpr.get idx.toNat with
        | some sv => materialize64 lay st sv
        | none => none
      else none

/-- Read register `r` as a 64-bit SSA value, materializing an undefined GPR (`none`) via `.undef64`.
    Used for sparse call-argument holes and uninitialized store-value padding without masking
    undefined registers in general ALU or address computations. -/
@[expose] def FnLiftState.readReg64OrUndef (lay : FrameLayout) (st : FnLiftState) (r : Reg) :
    Option (Nat × FnLiftState) :=
  match r with
  | .xzr => some (st.emit0 (.const64 0#64))
  | .sp => materializeEntrySp lay st st.spOff
  | .gpr idx =>
      if decide (idx.toNat < 31) then
        match st.gpr.get idx.toNat with
        | some sv => materialize64 lay st sv
        | none => some (st.pushOp .undef64)
      else none

/-- Read register `r` as a 32-bit SSA value. -/
@[expose] def FnLiftState.readReg32 (st : FnLiftState) (r : Reg) : Option (Nat × FnLiftState) :=
  match r with
  | .xzr => some (st.emit0 (.const32 0#32))
  | .sp => none
  | .gpr idx =>
      if decide (idx.toNat < 31) then
        match st.gpr.get idx.toNat with
        | some sv => materialize32 st sv
        | none => none
      else none

/-- Read register `r` as a 32-bit SSA value, materializing an undefined GPR (`none`) via
    `.undef64` + `.trunc64to32`. Used for uninitialized store-value padding. -/
@[expose] def FnLiftState.readReg32OrUndef (st : FnLiftState) (r : Reg) :
    Option (Nat × FnLiftState) :=
  match r with
  | .xzr => some (st.emit0 (.const32 0#32))
  | .sp => none
  | .gpr idx =>
      if decide (idx.toNat < 31) then
        match st.gpr.get idx.toNat with
        | some sv => materialize32 st sv
        | none =>
            let (id64, st1) := st.pushOp .undef64
            some (st1.emit1 .trunc64to32 id64)
      else none

@[expose] def FnLiftState.readRegW (lay : FrameLayout) (st : FnLiftState) (w : RegWidth) (r : Reg) :
    Option (Nat × FnLiftState) :=
  match w with
  | .W64 => st.readReg64 lay r
  | .W32 => st.readReg32 r

/-- Read symbolic value of register `r` (preserving `.entrySp` and `.savedCallee`!). -/
@[expose] def FnLiftState.readRegSym (st : FnLiftState) (r : Reg) : Option SymVal :=
  match r with
  | .sp => some (.entrySp st.spOff)
  | .xzr => none
  | .gpr idx => if decide (idx.toNat < 31) then st.gpr.get idx.toNat else none

/-- Single-pass structural mask over a `RegTree (Option α)` keeping only leaf indices where
    `keep idx = true`. Avoids 20-deep nested `RegTree.set` chains in kernel `whnf` and `decide`. -/
@[expose] def maskRegTreeAux {α : Type} (keep : Nat → Bool) (base step : Nat) :
    RegTree (Option α) → RegTree (Option α)
  | .leaf v => .leaf (if keep base then v else none)
  | .node l r =>
      .node (maskRegTreeAux keep base (step * 2) l)
            (maskRegTreeAux keep (base + step) (step * 2) r)

/-- Predicate selecting AAPCS64 callee-saved GPRs (`x19..x29`). -/
@[expose] def isCalleeSavedGprIdx (idx : Nat) : Bool :=
  decide (19 ≤ idx) && decide (idx ≤ 29)

/-- Predicate selecting callee-saved GPRs preserved across calls under `flavor`
    (`x19..x29` under `.sysv`; `x18..x29` under `.fixedX18`). -/
@[expose] def isCalleeSavedGprIdxFor (flavor : Carbon.AbiFlavor) (idx : Nat) : Bool :=
  match flavor with
  | .sysv => isCalleeSavedGprIdx idx
  | .fixedX18 => decide (idx = 18) || isCalleeSavedGprIdx idx

/-- Reconstruct preserved low 64-bit callee-saved SIMD registers (`d8..d15`) selected by `mask`
    after a call: for each selected `c` that was tracked in `vregPre`, extract its preserved low
    64 bits via `.fmov64FromD`, pair with an unconstrained `.undef64` upper half via
    `.fmovDFrom64` + `.fmovHiDFrom64`, and record the resulting 128-bit SSA ID in `vreg`. -/
@[expose] def preserveCalleeSavedDAux (vregPre : RegTree (Option Nat)) (mask : BitVec 8) :
    List SimdCalleeReg → FnLiftState → FnLiftState
  | [], st => st
  | c :: rest, st =>
      let st1 :=
        if mask.getLsbD c.bitIdx then
          match vregPre.get c.toIdx.toNat with
          | some oldId =>
              let (loId, stA) := st.emit1 .fmov64FromD oldId
              let (hiId, stB) := stA.pushOp .undef64
              let (v0Id, stC) := stB.emit1 .fmovDFrom64 loId
              let (vNewId, stD) := stC.emit2 .fmovHiDFrom64 v0Id hiId
              { stD with vreg := stD.vreg.set (some vNewId) c.toIdx.toNat }
          | none => st
        else st
      preserveCalleeSavedDAux vregPre mask rest st1

/-- Clobber all caller-saved GPRs (`x0..x18`, `x30` under `.sysv`; `x0..x17`, `x30` under
    `.fixedX18`), `flags`, and SIMD registers (preserving low 64 bits of `d8..d15` selected by
    `preserveDMask` with an `.undef64` upper half). -/
@[expose] def FnLiftState.clobberForCall (st : FnLiftState)
    (flavor : Carbon.AbiFlavor := .sysv) (preserveDMask : BitVec 8 := 0#8) : FnLiftState :=
  let st0 : FnLiftState := { st with
    gpr := maskRegTreeAux (isCalleeSavedGprIdxFor flavor) 0 1 st.gpr
    vreg := RegTree.mk32 none
    flags := none }
  if preserveDMask == 0#8 then st0
  else preserveCalleeSavedDAux st.vreg preserveDMask SimdCalleeReg.all st0

/-- Resolve a direct frame-pointer-relative address `(baseOff + imm)` to an exact private slot ID.
    Enforces strict stack-slot provenance: only direct `[sp|x29, #imm]` accesses
    may touch private slots! -/
@[expose] def resolveDirectPrivateSlot (lay : FrameLayout) (rn : Reg) (st : FnLiftState)
    (imm : BitVec 64) (width : Nat) : Option Nat :=
  let isFrameBase : Bool :=
    match rn with
    | .sp => true
    | .gpr idx => idx == 29#5
    | .xzr => false
  if !isFrameBase then none
  else
    match st.readRegSym rn with
    | some (.entrySp baseOff) =>
        let effOff : Int := baseOff + imm.toInt
        let relInt : Int := Int.ofNat lay.frameSize + effOff
        if decide (st.spOff ≤ effOff) && decide (0 ≤ relInt) then
          lay.findSlotExact relInt.toNat width
        else none
    | _ => none

/-- Resolve a direct frame-pointer-relative 16-byte pair address `(baseOff + imm)` to two
    adjacent 8-byte private slot IDs `(s1, s2)` at `slotOff` and `slotOff + 8`. -/
@[expose] def resolveDirectPrivateSlotPair (lay : FrameLayout) (rn : Reg) (st : FnLiftState)
    (imm : BitVec 64) : Option (Nat × Nat) :=
  let isFrameBase : Bool :=
    match rn with
    | .sp => true
    | .gpr idx => idx == 29#5
    | .xzr => false
  if !isFrameBase then none
  else
    match st.readRegSym rn with
    | some (.entrySp baseOff) =>
        let effOff : Int := baseOff + imm.toInt
        let relInt : Int := Int.ofNat lay.frameSize + effOff
        if decide (st.spOff ≤ effOff) && decide (0 ≤ relInt) then
          match lay.findSlotExact relInt.toNat 8, lay.findSlotExact (relInt.toNat + 8) 8 with
          | some s1, some s2 => some (s1, s2)
          | _, _ => none
        else none
    | _ => none

end VDec.Lift
