/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Object.Reloc

/-!
# Fine-Grained Object-Atom IR & Computable ELF64 Slice Checkers (`ProofLib.Object.Types`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib.Object`, computable definitions).
- **Purpose & Key Exports**: Collision-free section atom and symbol-export IR (`AtomId`,
  `TargetRef`, `RelocSite`, `CodeAtom`, `DataKind`, `ObjDataAtom`, `ExportDef`, `ObjUnit`),
  binary placement witness (`LinkPlacement`), and fast kernel-reducible (`by decide`) ELF64
  `PT_LOAD` slice, relocation/relaxation, veneer, `.bss`, and interval-disjointness checkers
  (`phdrMapsFileSlice`, `codeAtomRealizesSlice`, `dataAtomRealizesSlice`,
  `checkPhdrSliceCodeAtom`, `checkPhdrSliceRODataAtom`, `checkPhdrBssDataAtom`,
  `veneerRealizesSlice`, `rangesDisjointIn`).
-/

@[expose] public section

namespace Carbon.ObjLink

/-! ## Core Object-Atom IR Types -/

/-- Collision-free section atom identifier `(unit, idx)`. -/
structure AtomId where
  unit : String
  idx : Nat
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Relocation target: either a direct section-atom offset or a named symbol reference. -/
inductive TargetRef where
  | atom (id : AtomId) (secOff : Nat)
  | sym (name : String) (weak : Bool)
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Single ELF64 `Rela` relocation site inside a code or data atom. -/
structure RelocSite where
  offset : Nat
  kind : Arm64.Obj.RelocKind
  target : TargetRef
  addend : Int := 0
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Executable section atom (`.text.*`). -/
structure CodeAtom where
  id : AtomId
  debugName : String := ""
  align : Nat := 4
  bytes : List (BitVec 8)
  relocs : List RelocSite := []
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Non-executable allocatable section classification. -/
inductive DataKind where
  | rodata
  | dataRelRo
  | writableData
  | bss
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Whether `DataKind` denotes a logically read-only section after static relocation. -/
def DataKind.isReadOnly : DataKind → Bool
  | .rodata | .dataRelRo => true
  | _ => false

/-- Non-executable allocatable section atom (`.rodata.*`, `.data.rel.ro.*`, `.data.*`, `.bss.*`). -/
structure ObjDataAtom where
  id : AtomId
  debugName : String := ""
  kind : DataKind
  align : Nat := 1
  size : Nat
  bytes : List (BitVec 8) := []
  relocs : List RelocSite := []
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Exported global or weak symbol binding into an atom. -/
structure ExportDef where
  name : String
  atom : AtomId
  offset : Nat := 0
  weak : Bool := false
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Bundle of extracted code atoms, data atoms, and symbol exports for a compilation unit or archive. -/
structure ObjUnit where
  name : String
  code : List CodeAtom := []
  data : List ObjDataAtom := []
  exports : List ExportDef := []
  deriving DecidableEq, Repr, Inhabited, BEq, ReflBEq, LawfulBEq

/-- Look up a `CodeAtom` in `u` by `AtomId`. -/
def ObjUnit.findCode? (u : ObjUnit) (id : AtomId) : Option CodeAtom :=
  u.code.find? (fun c => c.id == id)

/-- Look up an `ObjDataAtom` in `u` by `AtomId`. -/
def ObjUnit.findData? (u : ObjUnit) (id : AtomId) : Option ObjDataAtom :=
  u.data.find? (fun d => d.id == id)

/-- Look up the first strong (`!weak`) export in `u` matching `name`. -/
def ObjUnit.findStrongExport? (u : ObjUnit) (name : String) : Option ExportDef :=
  u.exports.find? (fun e => !e.weak && e.name == name)

/-- Rewrite a non-weak symbol reference matching a strong export in `u` directly to `.atom`. -/
def ObjUnit.bindTarget (u : ObjUnit) (t : TargetRef) : TargetRef :=
  match t with
  | .sym name false =>
    match u.findStrongExport? name with
    | some exp => .atom exp.atom exp.offset
    | none => t
  | _ => t

/-- Rewrite all strong intra-unit symbol references in `c` to direct `.atom` targets. -/
def ObjUnit.bindCodeAtom (u : ObjUnit) (c : CodeAtom) : CodeAtom :=
  { c with relocs := c.relocs.map (fun r => { r with target := u.bindTarget r.target }) }

/-- Rewrite all strong intra-unit symbol references in `d` to direct `.atom` targets. -/
def ObjUnit.bindDataAtom (u : ObjUnit) (d : ObjDataAtom) : ObjDataAtom :=
  { d with relocs := d.relocs.map (fun r => { r with target := u.bindTarget r.target }) }

/-- Rewrite all strong intra-unit symbol references across `u.code` and `u.data`. -/
def ObjUnit.bindStrongExports (u : ObjUnit) : ObjUnit :=
  { u with
    code := u.code.map u.bindCodeAtom
    data := u.data.map u.bindDataAtom }

/-- Transitive atom reachability step from a worklist of `AtomId`s. -/
def ObjUnit.coneLoop (u : ObjUnit) : Nat → List AtomId → List AtomId → List AtomId
  | 0, _, visited => visited
  | _ + 1, [], visited => visited
  | fuel + 1, cur :: work, visited =>
    let relocs :=
      match u.findCode? cur with
      | some c => c.relocs
      | none =>
        match u.findData? cur with
        | some d => d.relocs
        | none => []
    let (work', visited') := relocs.foldl
      (fun (wk, vis) r =>
        match r.target with
        | .atom id _ =>
          if vis.contains id then (wk, vis) else (id :: wk, id :: vis)
        | .sym name _ =>
          u.exports.foldl
            (fun (wk2, vis2) e =>
              if e.name == name && !vis2.contains e.atom then
                (e.atom :: wk2, e.atom :: vis2)
              else
                (wk2, vis2))
            (wk, vis))
      (work, visited)
    u.coneLoop fuel work' visited'

/-- Compute the transitive reachable atom cone of `u` starting from `rootExports`. -/
def ObjUnit.cone (u : ObjUnit) (rootExports : List String) : ObjUnit :=
  let (initWork, initVisited) := u.exports.foldl
    (fun (wk, vis) e =>
      if rootExports.contains e.name && !vis.contains e.atom then
        (e.atom :: wk, e.atom :: vis)
      else
        (wk, vis))
    ([], [])
  let totalAtoms := u.code.length + u.data.length + u.exports.length + 1
  let visited := u.coneLoop totalAtoms initWork initVisited
  { name := u.name
    code := u.code.filter (fun c => visited.contains c.id)
    data := u.data.filter (fun d => visited.contains d.id)
    exports := u.exports.filter (fun e => visited.contains e.atom && rootExports.contains e.name) }

/-! ## Binary Placement Witness (`LinkPlacement`) -/

/-- Concrete virtual-address, GOT, undefined-weak, and veneer placement witness for a linked ELF64 image. -/
structure LinkPlacement where
  atomAddr : AtomId → BitVec 64 := fun _ => 0#64
  symAddr : String → BitVec 64 := fun _ => 0#64
  undefWeak : String → Bool := fun _ => false
  gotSlot : TargetRef → BitVec 64 := fun _ => 0#64
  veneerAt : AtomId → Nat → Option (BitVec 64) := fun _ _ => none
  deriving Inhabited

/-- Base virtual address of `t` under `pl` (prior to adding the relocation's signed `addend`). -/
def LinkPlacement.targetBase (pl : LinkPlacement) : TargetRef → BitVec 64
  | .atom id secOff => pl.atomAddr id + BitVec.ofNat 64 secOff
  | .sym name _ => pl.symAddr name

/-- Resolved 64-bit target virtual address `S + A` (wrapping modulo `2^64`). -/
def LinkPlacement.resolveTarget (pl : LinkPlacement) (t : TargetRef) (addend : Int) : BitVec 64 :=
  pl.targetBase t + BitVec.ofInt 64 addend

/-- Whether `t` is a weak symbol reference left undefined (`0`) in the final link. -/
def LinkPlacement.isUndefWeakTarget (pl : LinkPlacement) : TargetRef → Bool
  | .sym name true => pl.undefWeak name
  | _ => false

/-! ### Placement Rebinding & Dead-Symbol Masking Helpers -/

/-- Rebind `canonId`'s atom address and veneer table to `callerId` while preserving all
    symbol addresses, undefined-weak flags, and GOT slots. -/
def rebindPlSym (pl : LinkPlacement) (callerId canonId : AtomId) : LinkPlacement where
  atomAddr id := if id == canonId then pl.atomAddr callerId else pl.atomAddr id
  symAddr := pl.symAddr
  undefWeak := pl.undefWeak
  gotSlot := pl.gotSlot
  veneerAt id off := if id == canonId then pl.veneerAt callerId off else pl.veneerAt id off

@[simp] theorem rebindPlSym_atomAddr_self (pl : LinkPlacement) (callerId canonId : AtomId) :
    (rebindPlSym pl callerId canonId).atomAddr canonId = pl.atomAddr callerId := by
  simp [rebindPlSym]

@[simp] theorem rebindPlSym_atomAddr_ne (pl : LinkPlacement) (callerId canonId id : AtomId)
    (h : id ≠ canonId) :
    (rebindPlSym pl callerId canonId).atomAddr id = pl.atomAddr id := by
  simp [rebindPlSym, h]

@[simp] theorem rebindPlSym_symAddr (pl : LinkPlacement) (callerId canonId : AtomId)
    (s : String) :
    (rebindPlSym pl callerId canonId).symAddr s = pl.symAddr s := rfl

@[simp] theorem rebindPlSym_undefWeak (pl : LinkPlacement) (callerId canonId : AtomId)
    (s : String) :
    (rebindPlSym pl callerId canonId).undefWeak s = pl.undefWeak s := rfl

@[simp] theorem rebindPlSym_gotSlot (pl : LinkPlacement) (callerId canonId : AtomId)
    (t : TargetRef) :
    (rebindPlSym pl callerId canonId).gotSlot t = pl.gotSlot t := rfl

@[simp] theorem rebindPlSym_veneerAt_self (pl : LinkPlacement) (callerId canonId : AtomId)
    (off : Nat) :
    (rebindPlSym pl callerId canonId).veneerAt canonId off = pl.veneerAt callerId off := by
  simp [rebindPlSym]

@[simp] theorem rebindPlSym_veneerAt_ne (pl : LinkPlacement) (callerId canonId id : AtomId)
    (off : Nat) (h : id ≠ canonId) :
    (rebindPlSym pl callerId canonId).veneerAt id off = pl.veneerAt id off := by
  simp [rebindPlSym, h]

@[simp] theorem rebindPlSym_targetBase_sym (pl : LinkPlacement) (callerId canonId : AtomId)
    (name : String) (weak : Bool) :
    (rebindPlSym pl callerId canonId).targetBase (.sym name weak) =
      pl.targetBase (.sym name weak) := rfl

@[simp] theorem rebindPlSym_resolveTarget_sym (pl : LinkPlacement) (callerId canonId : AtomId)
    (name : String) (weak : Bool) (addend : Int) :
    (rebindPlSym pl callerId canonId).resolveTarget (.sym name weak) addend =
      pl.resolveTarget (.sym name weak) addend := rfl

@[simp] theorem rebindPlSym_isUndefWeakTarget (pl : LinkPlacement) (callerId canonId : AtomId)
    (t : TargetRef) :
    (rebindPlSym pl callerId canonId).isUndefWeakTarget t = pl.isUndefWeakTarget t := by
  cases t with
  | atom _ _ => rfl
  | sym _ w => cases w <;> rfl

/-- Rebind `canonCallerId ↦ callerId` and `canonCalleeId ↦ calleeId` for `atomAddr` (with
    `canonCallerId` taking precedence if equal) and `canonCallerId ↦ callerId` for `veneerAt`,
    preserving `symAddr`, `undefWeak`, and `gotSlot`. -/
def rebindPlAtom1 (pl : LinkPlacement) (callerId canonCallerId calleeId canonCalleeId : AtomId) :
    LinkPlacement where
  atomAddr id :=
    if id == canonCallerId then pl.atomAddr callerId
    else if id == canonCalleeId then pl.atomAddr calleeId
    else pl.atomAddr id
  symAddr := pl.symAddr
  undefWeak := pl.undefWeak
  gotSlot := pl.gotSlot
  veneerAt id off :=
    if id == canonCallerId then pl.veneerAt callerId off else pl.veneerAt id off

@[simp] theorem rebindPlAtom1_atomAddr_caller (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId : AtomId) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).atomAddr canonCallerId =
      pl.atomAddr callerId := by
  simp [rebindPlAtom1]

@[simp] theorem rebindPlAtom1_atomAddr_callee (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId : AtomId)
    (h : canonCalleeId ≠ canonCallerId) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).atomAddr canonCalleeId =
      pl.atomAddr calleeId := by
  simp [rebindPlAtom1, h]

@[simp] theorem rebindPlAtom1_atomAddr_ne (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId id : AtomId)
    (h1 : id ≠ canonCallerId) (h2 : id ≠ canonCalleeId) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).atomAddr id =
      pl.atomAddr id := by
  simp [rebindPlAtom1, h1, h2]

@[simp] theorem rebindPlAtom1_symAddr (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId : AtomId) (s : String) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).symAddr s =
      pl.symAddr s := rfl

@[simp] theorem rebindPlAtom1_undefWeak (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId : AtomId) (s : String) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).undefWeak s =
      pl.undefWeak s := rfl

@[simp] theorem rebindPlAtom1_gotSlot (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId : AtomId) (t : TargetRef) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).gotSlot t =
      pl.gotSlot t := rfl

@[simp] theorem rebindPlAtom1_veneerAt_caller (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId : AtomId) (off : Nat) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).veneerAt canonCallerId off =
      pl.veneerAt callerId off := by
  simp [rebindPlAtom1]

@[simp] theorem rebindPlAtom1_veneerAt_ne (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId id : AtomId) (off : Nat)
    (h : id ≠ canonCallerId) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).veneerAt id off =
      pl.veneerAt id off := by
  simp [rebindPlAtom1, h]

@[simp] theorem rebindPlAtom1_isUndefWeakTarget (pl : LinkPlacement)
    (callerId canonCallerId calleeId canonCalleeId : AtomId) (t : TargetRef) :
    (rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId).isUndefWeakTarget t =
      pl.isUndefWeakTarget t := by
  cases t with
  | atom _ _ => rfl
  | sym _ w => cases w <;> rfl

/-- Mask every symbol name in `dead` to `0#64` in `pl.symAddr`, preserving all other
    placement fields (`atomAddr`, `undefWeak`, `gotSlot`, `veneerAt`). -/
def maskDeadSyms (pl : LinkPlacement) (dead : List String) : LinkPlacement where
  atomAddr := pl.atomAddr
  symAddr s := if dead.contains s then 0#64 else pl.symAddr s
  undefWeak := pl.undefWeak
  gotSlot := pl.gotSlot
  veneerAt := pl.veneerAt

/-- Whether `t` does not reference any symbol name in `dead`. -/
def noDeadSymTarget (dead : List String) (t : TargetRef) : Bool :=
  TargetRef.casesOn t (fun _ _ => true) (fun s _ => !dead.contains s)

/-- Whether no relocation in `rs` targets any symbol name in `dead`. -/
def noDeadSymRelocs (dead : List String) (rs : List RelocSite) : Bool :=
  rs.all (fun r => noDeadSymTarget dead r.target)

/-- Whether every relocation in `rels` targets a named symbol (`.sym _ _`). -/
def allSymCallRelocs (rels : List RelocSite) : Bool :=
  rels.all (fun r => TargetRef.casesOn r.target (fun _ _ => false) (fun _ _ => true))

@[simp] theorem maskDeadSyms_atomAddr (pl : LinkPlacement) (dead : List String) (id : AtomId) :
    (maskDeadSyms pl dead).atomAddr id = pl.atomAddr id := rfl

@[simp] theorem maskDeadSyms_undefWeak (pl : LinkPlacement) (dead : List String) (s : String) :
    (maskDeadSyms pl dead).undefWeak s = pl.undefWeak s := rfl

@[simp] theorem maskDeadSyms_gotSlot (pl : LinkPlacement) (dead : List String) (t : TargetRef) :
    (maskDeadSyms pl dead).gotSlot t = pl.gotSlot t := rfl

@[simp] theorem maskDeadSyms_veneerAt (pl : LinkPlacement) (dead : List String)
    (id : AtomId) (off : Nat) :
    (maskDeadSyms pl dead).veneerAt id off = pl.veneerAt id off := rfl

@[simp] theorem maskDeadSyms_symAddr_of_mem (pl : LinkPlacement) (dead : List String)
    (s : String) (h : dead.contains s = true) :
    (maskDeadSyms pl dead).symAddr s = 0#64 := by
  unfold maskDeadSyms; dsimp only; rw [h]; rfl

@[simp] theorem maskDeadSyms_symAddr_of_not_mem (pl : LinkPlacement) (dead : List String)
    (s : String) (h : dead.contains s = false) :
    (maskDeadSyms pl dead).symAddr s = pl.symAddr s := by
  unfold maskDeadSyms; dsimp only; rw [h]; rfl

@[simp] theorem maskDeadSyms_targetBase_of_noDead (pl : LinkPlacement) (dead : List String)
    (t : TargetRef) (h : noDeadSymTarget dead t = true) :
    (maskDeadSyms pl dead).targetBase t = pl.targetBase t := by
  cases t with
  | atom _ _ => rfl
  | sym s _ =>
    simp only [noDeadSymTarget, Bool.not_eq_true'] at h
    unfold LinkPlacement.targetBase maskDeadSyms; dsimp only; rw [h]; rfl

@[simp] theorem maskDeadSyms_resolveTarget_of_noDead (pl : LinkPlacement) (dead : List String)
    (t : TargetRef) (addend : Int) (h : noDeadSymTarget dead t = true) :
    (maskDeadSyms pl dead).resolveTarget t addend = pl.resolveTarget t addend := by
  simp [LinkPlacement.resolveTarget, maskDeadSyms_targetBase_of_noDead pl dead t h]

@[simp] theorem maskDeadSyms_isUndefWeakTarget (pl : LinkPlacement) (dead : List String)
    (t : TargetRef) :
    (maskDeadSyms pl dead).isUndefWeakTarget t = pl.isUndefWeakTarget t := by
  cases t with
  | atom _ _ => rfl
  | sym _ w => cases w <;> rfl

/-! ## AArch64 Instruction Templates, Range Predicates, and Relocation Patchers -/

/-- AArch64 `NOP` encoding (`0xd503201f`). -/
def nopWord : BitVec 32 := 0xd503201f#32

/-- First instruction of an `ld.lld` `__AArch64AbsLongThunk_<sym>` veneer: `ldr x16, #8`. -/
def absLongThunkLdrX16 : BitVec 32 := 0x58000050#32

/-- Second instruction of an `ld.lld` `__AArch64AbsLongThunk_<sym>` veneer: `br x16`. -/
def absLongThunkBrX16 : BitVec 32 := 0xd61f0200#32

/-- 16-byte `ld.lld` `__AArch64AbsLongThunk` byte sequence targeting `targetAddr`. -/
def absLongThunkBytes (targetAddr : BitVec 64) : List (BitVec 8) :=
  Arm64.leBytes32 absLongThunkLdrX16 ++
  Arm64.leBytes32 absLongThunkBrX16 ++
  Arm64.leBytes64 targetAddr

/-- Whether `w` has the AArch64 `ADRP` opcode mask. -/
def isAdrpWord (w : BitVec 32) : Bool :=
  (w &&& 0x9f000000#32) == 0x90000000#32

/-- Whether `w` has the AArch64 `ADR` opcode mask. -/
def isAdrWord (w : BitVec 32) : Bool :=
  (w &&& 0x9f000000#32) == 0x10000000#32

/-- Whether `w` is an unshifted 64-bit `ADD Xd, Xn, #imm12` (`sh = 0`). -/
def isAddImm64Word (w : BitVec 32) : Bool :=
  (w &&& 0xffc00000#32) == 0x91000000#32

/-- `ADR Xd, #0` instruction template for destination register `rd`. -/
def adrTemplate (rd : BitVec 32) : BitVec 32 :=
  0x10000000#32 ||| (rd &&& 0x1f#32)

/-- Signed 64-bit two's-complement range check `lo ≤ d.toInt < hi`. -/
def inSigned (d : BitVec 64) (lo hi : Int) : Bool :=
  decide (lo ≤ d.toInt) && decide (d.toInt < hi)

/-- Computable 26-bit branch range check matching `Arm64.Obj.BranchInRange`. -/
def branchInRangeBV (place target : BitVec 64) : Bool :=
  let d := target - place
  d.toNat % 4 == 0 && inSigned d (-(2 ^ 27 : Int)) (2 ^ 27 : Int)

/-- Computable `ADRP` page-offset range check (`±4 GiB`) matching `Arm64.Obj.AdrpInRange`. -/
def adrpInRangeBV (place target : BitVec 64) : Bool :=
  inSigned (Arm64.Obj.pageOf target - Arm64.Obj.pageOf place) (-(2 ^ 32 : Int)) (2 ^ 32 : Int)

/-- Computable `ADR` byte-offset range check (`±1 MiB`) matching `Arm64.Obj.AdrInRange`. -/
def adrInRangeBV (place target : BitVec 64) : Bool :=
  inSigned (target - place) (-(2 ^ 20 : Int)) (2 ^ 20 : Int)

/-- Computable 19-bit PC-relative range check (`±1 MiB`, 4-byte aligned) matching `Arm64.Obj.Imm19InRange`. -/
def imm19InRangeBV (place target : BitVec 64) : Bool :=
  let d := target - place
  d.toNat % 4 == 0 && inSigned d (-(2 ^ 20 : Int)) (2 ^ 20 : Int)

/-- Computable 14-bit test-and-branch range check (`±32 KiB`, 4-byte aligned) matching `Arm64.Obj.TstBr14InRange`. -/
def tstbr14InRangeBV (place target : BitVec 64) : Bool :=
  let d := target - place
  d.toNat % 4 == 0 && inSigned d (-(2 ^ 15 : Int)) (2 ^ 15 : Int)

/-- Computable 32-bit PC-relative range check (`±2 GiB`) matching `Arm64.Obj.Prel32InRange`. -/
def prel32InRangeBV (place target : BitVec 64) : Bool :=
  inSigned (target - place) (-(2 ^ 31 : Int)) (2 ^ 31 : Int)

/-- Computable `:lo12:` alignment check matching `Arm64.Obj.Lo12Aligned`. -/
def lo12AlignedBV (scale : Nat) (target : BitVec 64) : Bool :=
  (target &&& Arm64.Obj.lo12AlignMask scale) == 0#64

/-- Computable 32-bit unsigned TP-offset range check (`[0, 2^32)`) matching `Arm64.Obj.TlsIeInRange`. -/
def tlsIeInRangeBV (target : BitVec 64) : Bool :=
  Arm64.Obj.tlsIeInRange target.toNat

/-- TLSDESC -> LE `MOVZ X0, #:tprel_g1:target, LSL #16` relaxation word. -/
def tlsdescAdrPage21Word (target : BitVec 64) : BitVec 32 :=
  0xd2a00000#32 ||| (((target >>> 16).setWidth 32 &&& 0xffff#32) <<< 5)

/-- TLSDESC -> LE `MOVK X0, #:tprel_g0_nc:target` relaxation word. -/
def tlsdescLd64Lo12Word (target : BitVec 64) : BitVec 32 :=
  0xf2800000#32 ||| ((target.setWidth 32 &&& 0xffff#32) <<< 5)

/-- Local-exec `ADD` `:tprel_hi12:` word patcher. -/
def tprelHi12Word (w : BitVec 32) (target : BitVec 64) : BitVec 32 :=
  (w &&& 0xffc003ff#32) ||| (((target >>> 12).setWidth 32 &&& 0xfff#32) <<< 10)

/-- Signed `MOVZ`/`MOVN` `:tprel_g1:` / `:tprel_g0:` word patcher. -/
def movwSignedWord (shift : Nat) (w : BitVec 32) (target : BitVec 64) : BitVec 32 :=
  if decide (0 ≤ target.toInt) then
    let imm16 := ((target >>> shift).setWidth 32) &&& 0xffff#32
    (w &&& 0x7fe0001f#32) ||| 0xd2800000#32 ||| (imm16 <<< 5)
  else
    let inv := ~~~target
    let imm16 := ((inv >>> shift).setWidth 32) &&& 0xffff#32
    (w &&& 0x3fe0001f#32) ||| 0x92800000#32 ||| (imm16 <<< 5)

/-- Unsigned/non-checking `MOVK` `:tprel_g1_nc:` / `:tprel_g0_nc:` word patcher. -/
def movwNcWord (shift : Nat) (w : BitVec 32) (target : BitVec 64) : BitVec 32 :=
  (w &&& 0xffe0001f#32) ||| ((((target >>> shift).setWidth 32) &&& 0xffff#32) <<< 5)

/-- Patch 32-bit instruction template `w` at `place` for relocation `kind` targeting `target`. -/
def patchRelocWord (kind : Arm64.Obj.RelocKind) (w : BitVec 32) (place target : BitVec 64) :
    BitVec 32 :=
  match kind with
  | .call26 | .jump26 => Arm64.Obj.branchWord w place target
  | .adrpHi21 | .adrpHi21Nc | .adrGotPage | .tlsieAdrGottprelPage21 =>
    Arm64.Obj.adrpWord w place target
  | .addLo12 | .ldst8Lo12
  | .tlsleAddTprelLo12 | .tlsleAddTprelLo12Nc | .tlsleLdst8TprelLo12Nc =>
    Arm64.Obj.lo12Word 0 w target
  | .ldst16Lo12 | .tlsleLdst16TprelLo12Nc => Arm64.Obj.lo12Word 1 w target
  | .ldst32Lo12 | .tlsleLdst32TprelLo12Nc => Arm64.Obj.lo12Word 2 w target
  | .ldst64Lo12 | .ld64GotLo12Nc
  | .tlsieLd64GottprelLo12Nc | .tlsleLdst64TprelLo12Nc =>
    Arm64.Obj.lo12Word 3 w target
  | .ldst128Lo12 | .tlsleLdst128TprelLo12Nc => Arm64.Obj.lo12Word 4 w target
  | .condbr19 | .ldPrelLo19 => Arm64.Obj.imm19Word w place target
  | .tstbr14 => Arm64.Obj.tstbr14Word w place target
  | .adrPrelLo21 => Arm64.Obj.adrWord w place target
  | .prel32 => (target - place).setWidth 32
  | .tlsdescAdrPage21 => tlsdescAdrPage21Word target
  | .tlsdescLd64Lo12 => tlsdescLd64Lo12Word target
  | .tlsdescAddLo12 | .tlsdescCall => nopWord
  | .tlsleAddTprelHi12 => tprelHi12Word w target
  | .tlsleMovwTprelG1 => movwSignedWord 16 w target
  | .tlsleMovwTprelG1Nc => movwNcWord 16 w target
  | .tlsleMovwTprelG0 => movwSignedWord 0 w target
  | .tlsleMovwTprelG0Nc => movwNcWord 0 w target
  | .abs64 | .abs32 => w

/-! ## ELF64 `PT_LOAD` Header & Slice Realization Checkers -/

/-- Validate the 64-byte static AArch64 ELF64 `ET_EXEC` header and program-header table length. -/
def elf64HeaderOk (hdrBytes : List (BitVec 8)) (ePhnum : Nat) : Bool :=
  decide (hdrBytes.length ≥ 64 + 56 * ePhnum) &&
  decide (ePhnum > 0) &&
  Arm64.Process.listGetByte hdrBytes 0 == 0x7f &&
  Arm64.Process.listGetByte hdrBytes 1 == 0x45 &&
  Arm64.Process.listGetByte hdrBytes 2 == 0x4c &&
  Arm64.Process.listGetByte hdrBytes 3 == 0x46 &&
  Arm64.Process.listGetByte hdrBytes 4 == 2 &&
  Arm64.Process.listGetByte hdrBytes 5 == 1 &&
  Arm64.Process.listReadU16LE hdrBytes 16 == 2 &&
  Arm64.Process.listReadU16LE hdrBytes 18 == 183 &&
  Arm64.Process.listReadU64LE hdrBytes 32 == 64 &&
  Arm64.Process.listReadU16LE hdrBytes 54 == 56 &&
  Arm64.Process.listReadU16LE hdrBytes 56 == ePhnum

/-- Check whether `n` consecutive 56-byte program-header entries in `phTable` contain a match for `p`. -/
def anyProgramHeader (p : List (BitVec 8) → Bool) : Nat → List (BitVec 8) → Bool
  | 0, _ => false
  | n + 1, phTable => p phTable || anyProgramHeader p n (phTable.drop 56)

/-- Whether a single 56-byte program header `ph` is a `PT_LOAD` segment mapping `[fileOff, fileOff + len)`
    to `[vaddr, vaddr + len)` with `(p_flags & wantFlags) == wantFlags` and `(p_flags & forbidFlags) == 0`. -/
def phdrEntryMapsFileSlice (fileOff : Nat) (vaddr : BitVec 64) (len wantFlags forbidFlags : Nat)
    (ph : List (BitVec 8)) : Bool :=
  let pType := Arm64.Process.listReadU32LE ph 0
  let pFlags := Arm64.Process.listReadU32LE ph 4
  let pOffset := Arm64.Process.listReadU64LE ph 8
  let pVaddr := Arm64.Process.listReadU64LE ph 16
  let pFilesz := Arm64.Process.listReadU64LE ph 32
  let pMemsz := Arm64.Process.listReadU64LE ph 40
  pType == 1 &&
  (pFlags &&& wantFlags) == wantFlags &&
  (pFlags &&& forbidFlags) == 0 &&
  decide (pMemsz > 0) &&
  decide (pVaddr ≤ vaddr.toNat) &&
  decide ((vaddr.toNat - pVaddr) + len ≤ pFilesz) &&
  decide (pFilesz ≤ pMemsz) &&
  fileOff == pOffset + (vaddr.toNat - pVaddr)

/-- Computable ELF64 `PT_LOAD` file-slice mapping check (`O(ePhnum)`). -/
def phdrMapsFileSlice (hdrBytes : List (BitVec 8)) (ePhnum fileOff : Nat) (vaddr : BitVec 64)
    (len wantFlags forbidFlags : Nat) : Bool :=
  elf64HeaderOk hdrBytes ePhnum &&
  anyProgramHeader (phdrEntryMapsFileSlice fileOff vaddr len wantFlags forbidFlags)
    ePhnum (hdrBytes.drop 64)

/-- Look up the first relocation in `relocs` at byte offset `off`. -/
def relocSiteAt (relocs : List RelocSite) (off : Nat) : Option RelocSite :=
  relocs.find? (fun r => r.offset == off)

/-- Detect an adjacent `(ADRP Xd, sym+A; ADD Xd, Xd, :lo12:(sym+A))` pair at `off` eligible for
    `ld.lld` relaxation to `(NOP; ADR Xd, sym+A)`. -/
def relaxableAdrpAddAt (atom : CodeAtom) (off : Nat) : Option (BitVec 32 × RelocSite) :=
  match relocSiteAt atom.relocs off with
  | none => none
  | some r1 =>
    if r1.kind != .adrpHi21 then none
    else
      match relocSiteAt atom.relocs (off + 4) with
      | none => none
      | some r2 =>
        let w0 := Arm64.word32OfBytesLE atom.bytes off
        let w1 := Arm64.word32OfBytesLE atom.bytes (off + 4)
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

/-- Detect an adjacent `(ADRP Xd, :got:sym; LDR Xd, [Xd, :got_lo12:sym])` pair at `off` eligible
    for `ld.lld` GOT relaxation to `(ADRP Xd, sym; ADD Xd, Xd, :lo12:sym)` or `(NOP; ADR Xd, sym)`. -/
def relaxableGotPairAt (atom : CodeAtom) (off : Nat) : Option (BitVec 32 × RelocSite) :=
  match relocSiteAt atom.relocs off with
  | none => none
  | some r1 =>
    if r1.kind != .adrGotPage || r1.addend != 0 then none
    else
      match relocSiteAt atom.relocs (off + 4) with
      | none => none
      | some r2 =>
        let w0 := Arm64.word32OfBytesLE atom.bytes off
        let w1 := Arm64.word32OfBytesLE atom.bytes (off + 4)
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

/-- Detect an adjacent `(ADRP Xd, :gottprel:sym; LDR Xd, [Xd, :gottprel_lo12:sym])` pair at `off`
    eligible for `ld.lld` Initial-Exec -> Local-Exec TLS relaxation to
    `(MOVZ Xd, #:tprel_g1:sym, LSL #16; MOVK Xd, #:tprel_g0_nc:sym)`. -/
def relaxableTlsIePairAt (atom : CodeAtom) (off : Nat) : Option (BitVec 32 × RelocSite) :=
  match relocSiteAt atom.relocs off with
  | none => none
  | some r1 =>
    if r1.kind != .tlsieAdrGottprelPage21 || r1.addend != 0 then none
    else
      match relocSiteAt atom.relocs (off + 4) with
      | none => none
      | some r2 =>
        let w0 := Arm64.word32OfBytesLE atom.bytes off
        let w1 := Arm64.word32OfBytesLE atom.bytes (off + 4)
        let rd := w0 &&& 0x1f#32
        if r2.kind == .tlsieLd64GottprelLo12Nc &&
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

/-- Check whether `wElf` realizes single-instruction relocation `r` on template word `w0` at `(pc, off)`. -/
def singleRelocRealizesWord (atomId : AtomId) (pl : LinkPlacement) (pc : BitVec 64) (off : Nat)
    (w0 wElf : BitVec 32) (r : RelocSite) : Bool :=
  let t := pl.resolveTarget r.target r.addend
  match r.kind with
  | .call26 | .jump26 =>
    if pl.isUndefWeakTarget r.target then
      wElf == Arm64.Obj.branchWord w0 pc (pc + 4#64) || wElf == nopWord
    else
      let dest := (pl.veneerAt atomId off).getD t
      branchInRangeBV pc dest && wElf == Arm64.Obj.branchWord w0 pc dest
  | .adrpHi21 =>
    adrpInRangeBV pc t && wElf == Arm64.Obj.adrpWord w0 pc t
  | .adrpHi21Nc =>
    wElf == Arm64.Obj.adrpWord w0 pc t
  | .addLo12 | .ldst8Lo12 =>
    wElf == Arm64.Obj.lo12Word 0 w0 t
  | .ldst16Lo12 =>
    lo12AlignedBV 1 t && wElf == Arm64.Obj.lo12Word 1 w0 t
  | .ldst32Lo12 =>
    lo12AlignedBV 2 t && wElf == Arm64.Obj.lo12Word 2 w0 t
  | .ldst64Lo12 =>
    lo12AlignedBV 3 t && wElf == Arm64.Obj.lo12Word 3 w0 t
  | .ldst128Lo12 =>
    lo12AlignedBV 4 t && wElf == Arm64.Obj.lo12Word 4 w0 t
  | .condbr19 | .ldPrelLo19 =>
    imm19InRangeBV pc t && wElf == Arm64.Obj.imm19Word w0 pc t
  | .tstbr14 =>
    tstbr14InRangeBV pc t && wElf == Arm64.Obj.tstbr14Word w0 pc t
  | .adrPrelLo21 =>
    adrInRangeBV pc t && wElf == Arm64.Obj.adrWord w0 pc t
  | .prel32 =>
    prel32InRangeBV pc t && wElf == (t - pc).setWidth 32
  | .adrGotPage =>
    let g := pl.gotSlot r.target
    adrpInRangeBV pc g && wElf == Arm64.Obj.adrpWord w0 pc g
  | .ld64GotLo12Nc =>
    let g := pl.gotSlot r.target
    lo12AlignedBV 3 g && wElf == Arm64.Obj.lo12Word 3 w0 g
  | .tlsieAdrGottprelPage21 =>
    let g := pl.gotSlot r.target
    (g != 0#64 && adrpInRangeBV pc g && wElf == Arm64.Obj.adrpWord w0 pc g) ||
      (tlsIeInRangeBV t && wElf == Arm64.Obj.tlsieMovzWord w0 t)
  | .tlsieLd64GottprelLo12Nc =>
    let g := pl.gotSlot r.target
    (g != 0#64 && lo12AlignedBV 3 g && wElf == Arm64.Obj.lo12Word 3 w0 g) ||
      (tlsIeInRangeBV t && wElf == Arm64.Obj.tlsieMovkWord w0 t)
  | .abs64 | .abs32 =>
    false
  | other =>
    wElf == patchRelocWord other w0 pc t

/-- Structural instruction-word realization loop stepping by `8` bytes on relaxable two-instruction
    pairs and by `4` bytes otherwise, reading cursor tails `atomRest` and `sliceRest` in `O(1)`. -/
def codeAtomRealizesWords (atom : CodeAtom) (pl : LinkPlacement) (base : BitVec 64) :
    Nat → Nat → List (BitVec 8) → List (BitVec 8) → Bool
  | 0, _, _, _ => true
  | 1, off, atomRest, sliceRest =>
    let pc := base + BitVec.ofNat 64 off
    let w0 := Arm64.word32OfBytesLE atomRest 0
    let wElf0 := Arm64.word32OfBytesLE sliceRest 0
    match relocSiteAt atom.relocs off with
    | none => wElf0 == w0
    | some r => singleRelocRealizesWord atom.id pl pc off w0 wElf0 r
  | k' + 2, off, atomRest, sliceRest =>
    let pc := base + BitVec.ofNat 64 off
    let w0 := Arm64.word32OfBytesLE atomRest 0
    let wElf0 := Arm64.word32OfBytesLE sliceRest 0
    match relaxableAdrpAddAt atom off with
    | some (rd, r1) =>
      let w1 := Arm64.word32OfBytesLE atomRest 4
      let wElf1 := Arm64.word32OfBytesLE sliceRest 4
      let t := pl.resolveTarget r1.target r1.addend
      let unrelaxed :=
        adrpInRangeBV pc t &&
        wElf0 == Arm64.Obj.adrpWord w0 pc t &&
        wElf1 == Arm64.Obj.lo12Word 0 w1 t
      let relaxed :=
        adrInRangeBV (pc + 4#64) t &&
        wElf0 == nopWord &&
        wElf1 == Arm64.Obj.adrWord (adrTemplate rd) (pc + 4#64) t
      (unrelaxed || relaxed) &&
        codeAtomRealizesWords atom pl base k' (off + 8) (atomRest.drop 8) (sliceRest.drop 8)
    | none =>
      match relaxableGotPairAt atom off with
      | some (rd, r1) =>
        let w1 := Arm64.word32OfBytesLE atomRest 4
        let wElf1 := Arm64.word32OfBytesLE sliceRest 4
        let s := pl.targetBase r1.target
        let g := pl.gotSlot r1.target
        let unrelaxedGot :=
          adrpInRangeBV pc g &&
          lo12AlignedBV 3 g &&
          wElf0 == Arm64.Obj.adrpWord w0 pc g &&
          wElf1 == Arm64.Obj.lo12Word 3 w1 g
        let gotToAdrpAdd :=
          adrpInRangeBV pc s &&
          wElf0 == Arm64.Obj.adrpWord w0 pc s &&
          wElf1 == Arm64.Obj.lo12Word 0 (Arm64.Obj.ldrToAddWord w1) s
        let gotToNopAdr :=
          adrInRangeBV (pc + 4#64) s &&
          wElf0 == nopWord &&
          wElf1 == Arm64.Obj.adrWord (adrTemplate rd) (pc + 4#64) s
        (unrelaxedGot || gotToAdrpAdd || gotToNopAdr) &&
          codeAtomRealizesWords atom pl base k' (off + 8) (atomRest.drop 8) (sliceRest.drop 8)
      | none =>
        match relaxableTlsIePairAt atom off with
        | some (_rd, r1) =>
          let w1 := Arm64.word32OfBytesLE atomRest 4
          let wElf1 := Arm64.word32OfBytesLE sliceRest 4
          let s := pl.targetBase r1.target
          let g := pl.gotSlot r1.target
          let unrelaxedTlsIe :=
            g != 0#64 &&
            adrpInRangeBV pc g &&
            lo12AlignedBV 3 g &&
            wElf0 == Arm64.Obj.adrpWord w0 pc g &&
            wElf1 == Arm64.Obj.lo12Word 3 w1 g
          let relaxedTlsIe :=
            tlsIeInRangeBV s &&
            wElf0 == Arm64.Obj.tlsieMovzWord w0 s &&
            wElf1 == Arm64.Obj.tlsieMovkWord w1 s
          (unrelaxedTlsIe || relaxedTlsIe) &&
            codeAtomRealizesWords atom pl base k' (off + 8) (atomRest.drop 8) (sliceRest.drop 8)
        | none =>
          let wordOk :=
            match relocSiteAt atom.relocs off with
            | none => wElf0 == w0
            | some r => singleRelocRealizesWord atom.id pl pc off w0 wElf0 r
          wordOk &&
            codeAtomRealizesWords atom pl base (k' + 1) (off + 4) (atomRest.drop 4) (sliceRest.drop 4)
termination_by structural n => n

/-- Computable check that `slice` realizes `atom` at `pl.atomAddr atom.id` under `pl`. -/
def codeAtomRealizesSlice (atom : CodeAtom) (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  let base := pl.atomAddr atom.id
  let align := Nat.max atom.align 4
  atom.bytes.length % 4 == 0 &&
  slice.length == atom.bytes.length &&
  base.toNat % align == 0 &&
  decide (base.toNat + atom.bytes.length ≤ 2 ^ 48) &&
  atom.relocs.all (fun r => r.offset % 4 == 0 && decide (r.offset + 4 ≤ atom.bytes.length)) &&
  codeAtomRealizesWords atom pl base (atom.bytes.length / 4) 0 atom.bytes slice

/-- Extract the `(endOff - startOff)`-byte template payload of `atom` for `[startOff, endOff)`:
    supports both full parent atoms (`endOff ≤ atom.bytes.length`, slicing at `startOff`) and
    pre-sliced range atoms (`atom.bytes.length = endOff - startOff` with `0 < startOff`, as
    constructed via `slice_atom_bytes%`). -/
def CodeAtom.rangeBytes (atom : CodeAtom) (startOff endOff : Nat) : List (BitVec 8) :=
  if decide (0 < startOff) && atom.bytes.length == endOff - startOff then
    atom.bytes
  else
    (atom.bytes.drop startOff).take (endOff - startOff)

/-- Fetch the 32-bit template word at parent byte offset `off ∈ [startOff, endOff)` from `atom`. -/
def CodeAtom.wordAtRange (atom : CodeAtom) (startOff endOff off : Nat) : BitVec 32 :=
  Arm64.word32OfBytesLE (atom.rangeBytes startOff endOff) (off - startOff)

/-- Detect an adjacent `(ADRP Xd, sym+A; ADD Xd, Xd, :lo12:(sym+A))` pair at `off` from its
    relocations and 32-bit template words `(w0, w1)`. -/
def relaxableAdrpAddWords (relocs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  match relocSiteAt relocs off with
  | none => none
  | some r1 =>
    if r1.kind != .adrpHi21 then none
    else
      match relocSiteAt relocs (off + 4) with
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

/-- Detect an adjacent `(ADRP Xd, :got:sym; LDR Xd, [Xd, :got_lo12:sym])` pair at `off` from its
    relocations and 32-bit template words `(w0, w1)`. -/
def relaxableGotPairWords (relocs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  match relocSiteAt relocs off with
  | none => none
  | some r1 =>
    if r1.kind != .adrGotPage || r1.addend != 0 then none
    else
      match relocSiteAt relocs (off + 4) with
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

/-- Detect an adjacent `(ADRP Xd, :gottprel:sym; LDR Xd, [Xd, :gottprel_lo12:sym])` pair at `off`
    from its relocations and 32-bit template words `(w0, w1)`. -/
def relaxableTlsIePairWords (relocs : List RelocSite) (off : Nat) (w0 w1 : BitVec 32) :
    Option (BitVec 32 × RelocSite) :=
  match relocSiteAt relocs off with
  | none => none
  | some r1 =>
    if r1.kind != .tlsieAdrGottprelPage21 || r1.addend != 0 then none
    else
      match relocSiteAt relocs (off + 4) with
      | none => none
      | some r2 =>
        let rd := w0 &&& 0x1f#32
        if r2.kind == .tlsieLd64GottprelLo12Nc &&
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

/-- Range-local `ADRP + ADD` pair detector at `off` within `[startOff, endOff)` (`off + 8 ≤ endOff`). -/
def relaxableAdrpAddAtRange (atom : CodeAtom) (startOff endOff off : Nat) :
    Option (BitVec 32 × RelocSite) :=
  if decide (startOff ≤ off ∧ off + 8 ≤ endOff) then
    relaxableAdrpAddWords atom.relocs off
      (atom.wordAtRange startOff endOff off)
      (atom.wordAtRange startOff endOff (off + 4))
  else
    none

/-- Range-local `ADRP :got: + LDR :got_lo12:` pair detector at `off` within `[startOff, endOff)`. -/
def relaxableGotPairAtRange (atom : CodeAtom) (startOff endOff off : Nat) :
    Option (BitVec 32 × RelocSite) :=
  if decide (startOff ≤ off ∧ off + 8 ≤ endOff) then
    relaxableGotPairWords atom.relocs off
      (atom.wordAtRange startOff endOff off)
      (atom.wordAtRange startOff endOff (off + 4))
  else
    none

/-- Range-local `ADRP :gottprel: + LDR :gottprel_lo12:` pair detector at `off` within `[startOff, endOff)`. -/
def relaxableTlsIePairAtRange (atom : CodeAtom) (startOff endOff off : Nat) :
    Option (BitVec 32 × RelocSite) :=
  if decide (startOff ≤ off ∧ off + 8 ≤ endOff) then
    relaxableTlsIePairWords atom.relocs off
      (atom.wordAtRange startOff endOff off)
      (atom.wordAtRange startOff endOff (off + 4))
  else
    none

/-- True when `off` (`startOff + 4 ≤ off`) is the second word of a relaxable pair inside `[startOff, endOff)`. -/
def isRelaxableSecondWordRange (atom : CodeAtom) (startOff endOff off : Nat) : Bool :=
  decide (startOff + 4 ≤ off) &&
    ((relaxableAdrpAddAtRange atom startOff endOff (off - 4)).isSome ||
      (relaxableGotPairAtRange atom startOff endOff (off - 4)).isSome ||
      (relaxableTlsIePairAtRange atom startOff endOff (off - 4)).isSome)

/-- True when `off` inside `[startOff, endOff)` is neither the first nor the second word of a
    relaxable 2-word pair inside `[startOff, endOff)`. -/
def isStandaloneRelocOffsetRange (atom : CodeAtom) (startOff endOff off : Nat) : Bool :=
  (relaxableAdrpAddAtRange atom startOff endOff off).isNone &&
  (relaxableGotPairAtRange atom startOff endOff off).isNone &&
  (relaxableTlsIePairAtRange atom startOff endOff off).isNone &&
  !isRelaxableSecondWordRange atom startOff endOff off

/-- Structural instruction-word realization loop over `n` remaining 32-bit words starting at
    parent byte offset `off` with remaining template bytes `atomRest` and ELF bytes `sliceRest`. -/
def codeRangeRealizesWords (atomId : AtomId) (relocs : List RelocSite) (pl : LinkPlacement)
    (base : BitVec 64) : Nat → Nat → List (BitVec 8) → List (BitVec 8) → Bool
  | 0, _, _, _ => true
  | 1, off, atomRest, sliceRest =>
    let pc := base + BitVec.ofNat 64 off
    let w0 := Arm64.word32OfBytesLE atomRest 0
    let wElf0 := Arm64.word32OfBytesLE sliceRest 0
    match relocSiteAt relocs off with
    | none => wElf0 == w0
    | some r => singleRelocRealizesWord atomId pl pc off w0 wElf0 r
  | k' + 2, off, atomRest, sliceRest =>
    let pc := base + BitVec.ofNat 64 off
    let w0 := Arm64.word32OfBytesLE atomRest 0
    let w1 := Arm64.word32OfBytesLE atomRest 4
    let wElf0 := Arm64.word32OfBytesLE sliceRest 0
    let wElf1 := Arm64.word32OfBytesLE sliceRest 4
    match relaxableAdrpAddWords relocs off w0 w1 with
    | some (rd, r1) =>
      let t := pl.resolveTarget r1.target r1.addend
      let unrelaxed :=
        adrpInRangeBV pc t &&
        wElf0 == Arm64.Obj.adrpWord w0 pc t &&
        wElf1 == Arm64.Obj.lo12Word 0 w1 t
      let relaxed :=
        adrInRangeBV (pc + 4#64) t &&
        wElf0 == nopWord &&
        wElf1 == Arm64.Obj.adrWord (adrTemplate rd) (pc + 4#64) t
      (unrelaxed || relaxed) &&
        codeRangeRealizesWords atomId relocs pl base k' (off + 8)
          (atomRest.drop 8) (sliceRest.drop 8)
    | none =>
      match relaxableGotPairWords relocs off w0 w1 with
      | some (rd, r1) =>
        let s := pl.targetBase r1.target
        let g := pl.gotSlot r1.target
        let unrelaxedGot :=
          adrpInRangeBV pc g &&
          lo12AlignedBV 3 g &&
          wElf0 == Arm64.Obj.adrpWord w0 pc g &&
          wElf1 == Arm64.Obj.lo12Word 3 w1 g
        let gotToAdrpAdd :=
          adrpInRangeBV pc s &&
          wElf0 == Arm64.Obj.adrpWord w0 pc s &&
          wElf1 == Arm64.Obj.lo12Word 0 (Arm64.Obj.ldrToAddWord w1) s
        let gotToNopAdr :=
          adrInRangeBV (pc + 4#64) s &&
          wElf0 == nopWord &&
          wElf1 == Arm64.Obj.adrWord (adrTemplate rd) (pc + 4#64) s
        (unrelaxedGot || gotToAdrpAdd || gotToNopAdr) &&
          codeRangeRealizesWords atomId relocs pl base k' (off + 8)
            (atomRest.drop 8) (sliceRest.drop 8)
      | none =>
        match relaxableTlsIePairWords relocs off w0 w1 with
        | some (_rd, r1) =>
          let s := pl.targetBase r1.target
          let g := pl.gotSlot r1.target
          let unrelaxedTlsIe :=
            g != 0#64 &&
            adrpInRangeBV pc g &&
            lo12AlignedBV 3 g &&
            wElf0 == Arm64.Obj.adrpWord w0 pc g &&
            wElf1 == Arm64.Obj.lo12Word 3 w1 g
          let relaxedTlsIe :=
            tlsIeInRangeBV s &&
            wElf0 == Arm64.Obj.tlsieMovzWord w0 s &&
            wElf1 == Arm64.Obj.tlsieMovkWord w1 s
          (unrelaxedTlsIe || relaxedTlsIe) &&
            codeRangeRealizesWords atomId relocs pl base k' (off + 8)
              (atomRest.drop 8) (sliceRest.drop 8)
        | none =>
          let wordOk :=
            match relocSiteAt relocs off with
            | none => wElf0 == w0
            | some r => singleRelocRealizesWord atomId pl pc off w0 wElf0 r
          wordOk &&
            codeRangeRealizesWords atomId relocs pl base (k' + 1) (off + 4)
              (atomRest.drop 4) (sliceRest.drop 4)
termination_by structural n => n

/-- Computable check that `subSlice` (of length `endOff - startOff`) realizes the subrange
    `[startOff, endOff)` of `atom` at `pl.atomAddr atom.id + startOff` under `pl`. -/
def codeAtomRangeRealizesSlice (atom : CodeAtom) (pl : LinkPlacement)
    (startOff endOff : Nat) (subSlice : List (BitVec 8)) : Bool :=
  let base := pl.atomAddr atom.id
  let align := Nat.max atom.align 4
  let rbytes := atom.rangeBytes startOff endOff
  startOff % 4 == 0 &&
  endOff % 4 == 0 &&
  decide (startOff ≤ endOff) &&
  rbytes.length == endOff - startOff &&
  subSlice.length == endOff - startOff &&
  base.toNat % align == 0 &&
  decide (base.toNat + endOff ≤ 2 ^ 48) &&
  atom.relocs.all (fun r =>
    decide (r.offset < startOff ∨ endOff ≤ r.offset ∨
      (r.offset % 4 == 0 ∧ r.offset + 4 ≤ endOff))) &&
  codeRangeRealizesWords atom.id atom.relocs pl base
    ((endOff - startOff) / 4) startOff rbytes subSlice

/-- Structural byte/relocation realization loop for `ObjDataAtom`. -/
def dataAtomRealizesBytes (atom : ObjDataAtom) (pl : LinkPlacement) (base : BitVec 64) :
    Nat → Nat → List (BitVec 8) → List (BitVec 8) → Bool
  | 0, off, _, _ => decide (off ≥ atom.size)
  | fuel + 1, off, atomRest, sliceRest =>
    if off ≥ atom.size then
      true
    else
      match relocSiteAt atom.relocs off with
      | some r =>
        let t := pl.resolveTarget r.target r.addend
        let pc := base + BitVec.ofNat 64 off
        match r.kind with
        | .abs64 =>
          decide (off + 8 ≤ atom.size) &&
          sliceRest.take 8 == Arm64.leBytes64 t &&
          dataAtomRealizesBytes atom pl base fuel (off + 8) (atomRest.drop 8) (sliceRest.drop 8)
        | .abs32 =>
          decide (off + 4 ≤ atom.size) &&
          sliceRest.take 4 == Arm64.leBytes32 (t.setWidth 32) &&
          dataAtomRealizesBytes atom pl base fuel (off + 4) (atomRest.drop 4) (sliceRest.drop 4)
        | .prel32 =>
          decide (off + 4 ≤ atom.size) &&
          prel32InRangeBV pc t &&
          sliceRest.take 4 == Arm64.leBytes32 ((t - pc).setWidth 32) &&
          dataAtomRealizesBytes atom pl base fuel (off + 4) (atomRest.drop 4) (sliceRest.drop 4)
        | _ => false
      | none =>
        sliceRest.headD 0#8 == atomRest.headD 0#8 &&
        dataAtomRealizesBytes atom pl base fuel (off + 1) atomRest.tail sliceRest.tail

/-- Computable check that `slice` realizes `atom` at `pl.atomAddr atom.id` under `pl`. -/
def dataAtomRealizesSlice (atom : ObjDataAtom) (pl : LinkPlacement)
    (slice : List (BitVec 8)) : Bool :=
  let base := pl.atomAddr atom.id
  let align := Nat.max atom.align 1
  slice.length == atom.size &&
  base.toNat % align == 0 &&
  decide (base.toNat + atom.size ≤ 2 ^ 48) &&
  dataAtomRealizesBytes atom pl base atom.size 0 atom.bytes slice

/-- Combined `PT_LOAD` RX slice + veneer-free `codeAtomRealizesSlice` witness checker. -/
def checkPhdrSliceCodeAtom (hdrBytes : List (BitVec 8)) (fileOff : Nat) (atom : CodeAtom)
    (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  let ePhnum := Arm64.Process.listReadU16LE hdrBytes 56
  let noVeneers := !atom.relocs.any (fun r =>
    (r.kind == .call26 || r.kind == .jump26) &&
    !pl.isUndefWeakTarget r.target &&
    (pl.veneerAt atom.id r.offset).isSome)
  noVeneers &&
  phdrMapsFileSlice hdrBytes ePhnum fileOff (pl.atomAddr atom.id) atom.bytes.length 5 2 &&
  codeAtomRealizesSlice atom pl slice

/-- Combined `PT_LOAD` read-only (`PF_R`, non-`PF_W`) slice + `dataAtomRealizesSlice` witness checker. -/
def checkPhdrSliceRODataAtom (hdrBytes : List (BitVec 8)) (fileOff : Nat) (atom : ObjDataAtom)
    (pl : LinkPlacement) (slice : List (BitVec 8)) : Bool :=
  let ePhnum := Arm64.Process.listReadU16LE hdrBytes 56
  atom.kind.isReadOnly &&
  phdrMapsFileSlice hdrBytes ePhnum fileOff (pl.atomAddr atom.id) atom.size 4 2 &&
  dataAtomRealizesSlice atom pl slice

/-- Whether a single 56-byte program header `ph` is a `PF_R | PF_W` (non-`PF_X`) `PT_LOAD` segment
    whose zero-filled `[p_vaddr + p_filesz, p_vaddr + p_memsz)` tail covers `[vaddr, vaddr + len)`. -/
def phdrEntryMapsBssRange (vaddr : BitVec 64) (len : Nat) (ph : List (BitVec 8)) : Bool :=
  let pType := Arm64.Process.listReadU32LE ph 0
  let pFlags := Arm64.Process.listReadU32LE ph 4
  let pVaddr := Arm64.Process.listReadU64LE ph 16
  let pFilesz := Arm64.Process.listReadU64LE ph 32
  let pMemsz := Arm64.Process.listReadU64LE ph 40
  pType == 1 &&
  (pFlags &&& 6) == 6 &&
  (pFlags &&& 1) == 0 &&
  decide (pMemsz > 0) &&
  decide (pFilesz ≤ pMemsz) &&
  decide (pVaddr + pFilesz ≤ vaddr.toNat) &&
  decide ((vaddr.toNat - pVaddr) + len ≤ pMemsz)

/-- `O(ePhnum)` `.bss` zero-tail `PT_LOAD` witness checker (requires no byte slice). -/
def checkPhdrBssDataAtom (hdrBytes : List (BitVec 8)) (atom : ObjDataAtom)
    (pl : LinkPlacement) : Bool :=
  let ePhnum := Arm64.Process.listReadU16LE hdrBytes 56
  let base := pl.atomAddr atom.id
  let align := Nat.max atom.align 1
  atom.kind == .bss &&
  base.toNat % align == 0 &&
  decide (base.toNat + atom.size ≤ 2 ^ 48) &&
  elf64HeaderOk hdrBytes ePhnum &&
  anyProgramHeader (phdrEntryMapsBssRange base atom.size) ePhnum (hdrBytes.drop 64)

/-- Computable veneer realization checker for either a 16-byte `__AArch64AbsLongThunk`
    (`ldr x16, #8; br x16; .quad targetAddr`) or a 4-byte `B targetAddr` trampoline. -/
def veneerRealizesSlice (veneerAddr targetAddr : BitVec 64) (slice : List (BitVec 8)) : Bool :=
  (veneerAddr.toNat % 8 == 0 && slice == absLongThunkBytes targetAddr) ||
  (branchInRangeBV veneerAddr targetAddr &&
    slice == Arm64.leBytes32 (Arm64.Obj.branchWord 0x14000000#32 veneerAddr targetAddr))

/-! ## Fast `O(n log n)` Interval-List Disjointness & Bounds Checker -/

/-- Lexicographic order on `(base.toNat, len)` so zero-length intervals precede positive-length
    intervals at the same start address. -/
def intervalLe (x y : BitVec 64 × Nat) : Bool :=
  if x.1.toNat == y.1.toNat then decide (x.2 ≤ y.2)
  else decide (x.1.toNat ≤ y.1.toNat)

/-- Inner structural right-scan helper for `mergeIntervals` (top-level so it inherits `@[expose]`). -/
def mergeIntervalsRight (x : BitVec 64 × Nat) (xs : List (BitVec 64 × Nat))
    (mergeXs : List (BitVec 64 × Nat) → List (BitVec 64 × Nat)) :
    List (BitVec 64 × Nat) → List (BitVec 64 × Nat)
  | [] => x :: xs
  | y :: ys' =>
    if intervalLe x y then x :: mergeXs (y :: ys')
    else y :: mergeIntervalsRight x xs mergeXs ys'

/-- Structural merge of two sorted interval lists. -/
def mergeIntervals : List (BitVec 64 × Nat) → List (BitVec 64 × Nat) → List (BitVec 64 × Nat)
  | [], ys => ys
  | x :: xs, ys => mergeIntervalsRight x xs (mergeIntervals xs) ys

/-- Merge adjacent sorted runs in a single bottom-up pass. -/
def mergeAdjacentPairs : List (List (BitVec 64 × Nat)) → List (List (BitVec 64 × Nat))
  | [] => []
  | [r] => [r]
  | r1 :: r2 :: rest => mergeIntervals r1 r2 :: mergeAdjacentPairs rest

/-- Repeatedly merge adjacent runs until at most one sorted list remains. -/
def mergeAllRuns : Nat → List (List (BitVec 64 × Nat)) → List (BitVec 64 × Nat)
  | _, [] => []
  | _, [r] => r
  | 0, runs => runs.flatten
  | fuel + 1, runs => mergeAllRuns fuel (mergeAdjacentPairs runs)

/-- Purely structural `O(n log n)` merge sort on `(base, len)` intervals. -/
def sortIntervals (ivs : List (BitVec 64 × Nat)) : List (BitVec 64 × Nat) :=
  mergeAllRuns ivs.length (ivs.map (fun x => [x]))

/-- Linear scan checking non-overlap (`a.toNat + len₁ ≤ b.toNat`) and upper bound `≤ bound`. -/
def sortedIntervalsOk (bound : Nat) : List (BitVec 64 × Nat) → Bool
  | [] => true
  | [(a, len)] => decide (a.toNat + len ≤ bound)
  | (a, len₁) :: (b, len₂) :: rest =>
    decide (a.toNat + len₁ ≤ b.toNat) && sortedIntervalsOk bound ((b, len₂) :: rest)

/-- Fast `O(n log n)` check that every `(a, len) ∈ ivs` satisfies `a.toNat + len ≤ bound` and
    distinct intervals in `ivs` are pairwise non-overlapping. -/
def rangesDisjointIn (ivs : List (BitVec 64 × Nat)) (bound : Nat := 2 ^ 48) : Bool :=
  sortedIntervalsOk bound (sortIntervals ivs)

end Carbon.ObjLink
end
