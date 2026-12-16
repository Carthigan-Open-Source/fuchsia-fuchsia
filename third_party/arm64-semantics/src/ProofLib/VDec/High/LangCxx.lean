/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicBridge
public import ProofLib.VDec.High.LangRust
import ProofLib.Sep.Tactics

/-!
# C++ Language Kit over `ProofLib.VDec.{Extract,High}` (`VDec.High.LangCxx`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Compositional combinators for LLVM `libc++` and Itanium C++ ABI patterns lifted by
  `arm64-decompile`:
  1. **`CxxVtable` & `CxxMethodSlot`**:
     - Connects vtable slot indices/offsets directly to `MProg.callIndirect` (`blr`) and
       `MProg.tailCallIndirect` (`br`) `CalleeAddrOk` obligations via `MProgOk.vcall_slot0` and
       `MProgOk.vtail_slot`, plus `liftFnAtom_monadic_addr1_sound_withMaxCalleeStack` for 1-arg
       functions terminating via virtual tail-calls.
  2. **`LibcxxStringObj` (`std::__1::basic_string<char>` ABI v1 `24B` Tagged-Union `StructCodec`)**:
     - Models the bit-0 SSO (`short`, `len ≤ 22`, inline NUL-terminated buffer) vs. Long (`long`,
       `{cap | 1, size, dataPtr}`) tagged union with verified `decode_encode` round-trip
       (`libcxxStringCodec`), branchless size-read collapse (`decodeSize_eq`), and head-region
       field read/write helpers.
  3. **`LibcxxVectorHeader` & `LibcxxByteVector`**:
     - Verified `24B` 3-pointer `(begin, end, cap)` `StructCodec` (`libcxxVectorHeaderCodec`),
       logical byte-vector view bridging initialized `elems` to `RustSlice` and trailing
       uninitialized `spareCap` to a single `RWRegion`, and head-region word read/write helpers.
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Extract

/-! ## 1. `CxxVtable` & `CxxMethodSlot` (Itanium ABI Virtual Dispatch) -/

/-- A virtual method slot (`byteOff = slotIdx * 8`) in an Itanium C++ ABI vtable. -/
structure CxxMethodSlot where
  slotIdx : Nat
  mangledName : String := ""
  deriving DecidableEq, Repr, Inhabited

@[expose] def CxxMethodSlot.byteOff (s : CxxMethodSlot) : Nat :=
  s.slotIdx * 8

/-- Standard LLVM `libc++` `std::__1::__shared_weak_count` vtable slot for `__on_zero_shared`. -/
@[expose] def slotOnZeroShared : CxxMethodSlot :=
  { slotIdx := 2, mangledName := "_ZNSt3__114__shared_count16__on_zero_sharedEv" }

/-- Standard LLVM `libc++` `std::__1::__shared_weak_count` vtable slot for
    `__on_zero_shared_weak`. -/
@[expose] def slotOnZeroSharedWeak : CxxMethodSlot :=
  { slotIdx := 4, mangledName := "_ZNSt3__119__shared_weak_count21__on_zero_shared_weakEv" }

/-- A read-only Itanium C++ vtable at `base` holding function-pointer `slots`. -/
structure CxxVtable where
  base : BitVec 64
  slots : List (BitVec 64)
  deriving DecidableEq, Repr, Inhabited

@[expose] def CxxVtable.bytes (vt : CxxVtable) : List (BitVec 8) :=
  vt.slots.flatMap Arm64.leBytes64

@[expose] def CxxVtable.toReadRegion (vt : CxxVtable) : ReadRegion :=
  (vt.base, vt.bytes)

@[expose] def CxxVtable.toSepRegion (vt : CxxVtable) (dq : Dfrac) : SepRegion :=
  (vt.base, dq, vt.bytes)

private theorem flatMap_leBytes64_length (xs : List (BitVec 64)) :
    (xs.flatMap Arm64.leBytes64).length = xs.length * 8 := by
  induction xs with
  | nil => rfl
  | cons x rest ih =>
    simp [List.flatMap_cons, Carbon.Pure.leBytes64_length, ih, Nat.succ_mul]
    omega

private theorem readSlice_flatMap_leBytes64 :
    ∀ (xs : List (BitVec 64)) (k : Nat) (hk : k < xs.length),
      Carbon.Pure.readSlice (xs.flatMap Arm64.leBytes64) (k * 8) 8 = Arm64.leBytes64 (xs[k]'hk)
  | [], _, hk => absurd hk (Nat.not_lt_zero _)
  | x :: rest, 0, _ => by
    unfold Carbon.Pure.readSlice
    simp only [Nat.zero_mul, List.drop_zero, List.flatMap_cons, List.getElem_cons_zero]
    rw [List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]
  | x :: rest, k + 1, hk => by
    unfold Carbon.Pure.readSlice
    simp only [List.flatMap_cons, List.getElem_cons_succ]
    have hmul : (k + 1) * 8 = 8 + k * 8 := by omega
    have hdrop8 : (Arm64.leBytes64 x ++ rest.flatMap Arm64.leBytes64).drop 8 =
        rest.flatMap Arm64.leBytes64 := by
      rw [List.drop_append]
      simp [Carbon.Pure.leBytes64_length]
    rw [hmul, ← List.drop_drop, hdrop8]
    exact readSlice_flatMap_leBytes64 rest k (Nat.lt_of_succ_lt_succ hk)

/-- Reading virtual slot `slot` from a head `CxxVtable` read-only region recovers
    `some (Arm64.leBytes64 (vt.slots[slot.slotIdx]))`. -/
theorem CxxVtable.readSlot_ro (vt : CxxVtable) (roRest : List ReadRegion)
    (slot : CxxMethodSlot) (hslot : slot.slotIdx < vt.slots.length)
    (hlen64 : vt.slots.length * 8 < 2 ^ 64) :
    readMemRegions (vt.toReadRegion :: roRest) (vt.base + BitVec.ofNat 64 slot.byteOff) .X64 =
      some (Arm64.leBytes64 (vt.slots[slot.slotIdx]'hslot)) := by
  unfold readMemRegions CxxVtable.toReadRegion CxxVtable.bytes CxxMethodSlot.byteOff
  have hoff64 : slot.slotIdx * 8 < 2 ^ 64 := by
    have : slot.slotIdx * 8 ≤ vt.slots.length * 8 := Nat.mul_le_mul_right 8 (Nat.le_of_lt hslot)
    omega
  have hsub : vt.base + BitVec.ofNat 64 (slot.slotIdx * 8) - vt.base =
      BitVec.ofNat 64 (slot.slotIdx * 8) := by bv_omega
  simp only [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff64, Arm64.MemWidth.bytes,
    flatMap_leBytes64_length]
  have hle : slot.slotIdx * 8 + 8 ≤ vt.slots.length * 8 := by
    have h1 : slot.slotIdx + 1 ≤ vt.slots.length := hslot
    have h2 := Nat.mul_le_mul_right 8 h1
    omega
  simp only [decide_eq_true hle, ↓reduceIte, readSlice_flatMap_leBytes64 vt.slots slot.slotIdx hslot]

/-- State-memory vtable slot read when `rw` misses the vtable slot address. -/
theorem CxxVtable.readSlot_state_miss (vt : CxxVtable) (dq : Dfrac) (roRest : List SepRegion)
    (rw : List RWRegion) (slot : CxxMethodSlot)
    (hslot : slot.slotIdx < vt.slots.length) (hlen64 : vt.slots.length * 8 < 2 ^ 64)
    (hmiss : readRWRegions rw (vt.base + BitVec.ofNat 64 slot.byteOff) .X64 = .miss) :
    readStateMem (sepRegionsToMem (vt.toSepRegion dq :: roRest)) rw
      (vt.base + BitVec.ofNat 64 slot.byteOff) .X64 =
      some (Arm64.leBytes64 (vt.slots[slot.slotIdx]'hslot)) := by
  unfold readStateMem
  rw [hmiss]
  exact vt.readSlot_ro (sepRegionsToMem roRest) slot hslot hlen64

/-- One-line `MProgOk` rule for a void C++ virtual method call through `obj`'s vptr at `slot`:
    loads `vptr` from `[obj + 0]`, loads `fnPtr` from `[vptr + slot.byteOff]`, invokes
    `doCallIndirect fnPtr args 0`, and continues along the `[]` match arm (discharging the
    impossible non-empty `rv` fallback automatically via `rv.length = 0`). -/
theorem MProgOk.vcall_slot0
    {callees : CalleeEnv} {vt : CxxVtable} {dq : Dfrac} {roRest : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {obj : BitVec 64} {slot : CxxMethodSlot}
    {args : List Val} {kNil : MProg α}
    {kOther : List (BitVec 8) → List (BitVec 8) → List Val → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    {rwOut : List RWRegion} {POut : SepProp}
    (hslot : slot.slotIdx < vt.slots.length)
    (hlen64 : vt.slots.length * 8 < 2 ^ 64)
    (hvptr : readStateMem (sepRegionsToMem (vt.toSepRegion dq :: roRest)) rw obj .X64 =
      some (Arm64.leBytes64 vt.base))
    (hmiss : readRWRegions rw (vt.base + BitVec.ofNat 64 slot.byteOff) .X64 = .miss)
    (haddr : callees.hasCallAddr (vt.slots[slot.slotIdx]'hslot) spec)
    (hpre : rwRegionsOwn rw ∗ regionsOwn (vt.toSepRegion dq :: roRest) ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hpost : spec.post args [] ∗ R ⊢ |==>
      (rwRegionsOwn rwOut ∗ regionsOwn (vt.toSepRegion dq :: roRest) ∗ POut))
    (hk : MProgOk callees (vt.toSepRegion dq :: roRest) tailPost kNil rwOut POut Q) :
    MProgOk callees (vt.toSepRegion dq :: roRest) tailPost
      (do
        let bs1 ← MProg.load obj .X64
        let bs2 ← MProg.load (Arm64.word64OfBytesLE bs1 0 + BitVec.ofNat 64 slot.byteOff) .X64
        let rv ← MProg.doCallIndirect (Arm64.word64OfBytesLE bs2 0) args 0
        match rv with
        | [] => kNil
        | _ => kOther bs1 bs2 rv) rw P Q := by
  simp only [MProg.load, MProg.doCallIndirect, Bind.bind, MProg.readMem_bind, MProg.ret_bind,
    MProg.callIndirect_bind]
  refine MProgOk.readMem hvptr ?_
  rw [Carbon.Pure.word64OfBytesLE_leBytes64]
  refine MProgOk.readMem (vt.readSlot_state_miss dq roRest rw slot hslot hlen64 hmiss) ?_
  rw [Carbon.Pure.word64OfBytesLE_leBytes64]
  refine MProgOk.callIndirect haddr hpre (rwOf := fun _ => rwOut) (pOf := fun _ => POut)
    (fun rv hlen _ => by cases rv with | nil => exact hpost | cons _ _ => simp at hlen)
    (fun rv hlen _ => by cases rv with | nil => exact hk | cons _ _ => simp at hlen)

/-- One-line `MProgOk` rule for a C++ virtual tail-call (`br xN`) through `obj`'s vptr at `slot`:
    loads `vptr` from `[obj + 0]`, loads `fnPtr` from `[vptr + slot.byteOff]`, and discharges
    `MProg.tailCallIndirect fnPtr args`. -/
theorem MProgOk.vtail_slot
    {callees : CalleeEnv} {vt : CxxVtable} {dq : Dfrac} {roRest : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {obj : BitVec 64} {slot : CxxMethodSlot}
    {args : List Val}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    (hslot : slot.slotIdx < vt.slots.length)
    (hlen64 : vt.slots.length * 8 < 2 ^ 64)
    (hvptr : readStateMem (sepRegionsToMem (vt.toSepRegion dq :: roRest)) rw obj .X64 =
      some (Arm64.leBytes64 vt.base))
    (hmiss : readRWRegions rw (vt.base + BitVec.ofNat 64 slot.byteOff) .X64 = .miss)
    (haddr : callees.hasCallAddr (vt.slots[slot.slotIdx]'hslot) spec)
    (hpre : rwRegionsOwn rw ∗ regionsOwn (vt.toSepRegion dq :: roRest) ∗ P ⊢ |==> (spec.pre args ∗ R))
    (htail : ∀ rv : List Val, spec.post args rv ∗ R ⊢ tailPost rv) :
    MProgOk callees (vt.toSepRegion dq :: roRest) tailPost
      (do
        let bs1 ← MProg.load obj .X64
        let bs2 ← MProg.load (Arm64.word64OfBytesLE bs1 0 + BitVec.ofNat 64 slot.byteOff) .X64
        MProg.tailCallIndirect (Arm64.word64OfBytesLE bs2 0) args) rw P Q := by
  simp only [MProg.load, Bind.bind, MProg.readMem_bind, MProg.ret_bind]
  refine MProgOk.readMem hvptr ?_
  rw [Carbon.Pure.word64OfBytesLE_leBytes64]
  refine MProgOk.readMem (vt.readSlot_state_miss dq roRest rw slot hslot hlen64 hmiss) ?_
  rw [Carbon.Pure.word64OfBytesLE_leBytes64]
  exact MProgOk.tailCallIndirect haddr hpre (fun rv => Entails.trans (htail rv) (bupd_intro _))

/-- `IRFnOk` monadic bridge specialized to `abiCallSpecAddr` for 1-arg functions terminating via
    an indirect virtual tail-call (`Term.tailCallIndirect`), where `abiCallPostAddr` is
    return-arity polymorphic. -/
theorem irFnOk_of_evalMonadicFuel_addr1 {fn : IRFn} {callees : CalleeEnv}
    {retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (VDec.Lift.abiCallPostAddr abiSpec 1 retCount [.i64 rb.x0]))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry [.i64 rb.x0])
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => VDec.Lift.abiCallPostAddr abiSpec 1 retCount [.i64 rb.x0] rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOk fn callees (VDec.Lift.abiCallSpecAddr 1 retCount abiSpec) := by
  intro ab args
  cases args with
  | nil =>
    dsimp only [VDec.Lift.abiCallSpecAddr, VDec.Lift.abiCallPre, VDec.Lift.packArgsAux, Option.elim]
    exact IRReaches.conseq (by sep_perm) (IRReaches.pure_left fun h => False.elim h)
  | cons v rest =>
    cases v with
    | i64 a0 =>
      cases rest with
      | nil =>
        let rb : MachineRegs := { x0 := a0 }
        have hrb : rb.x0 = a0 := rfl
        dsimp only [VDec.Lift.abiCallSpecAddr]
        have h1 : VDec.Lift.abiCallPre abiSpec 1 [.i64 a0] = abiSpec.pre rb := rfl
        rw [h1]
        refine IRReaches.bupd
          (P' := rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
            regionsOwn (roOf rb) ∗ frameIn rb)
          (Entails.trans (sepConj_mono_left _ (hpre rb))
            (Entails.trans (bupd_frame_r _ _) (bupd_mono (by
              have ha := allocasUninit_to_rwRegionsOwn ab fn.allocas 0
              rw [rwRegionsOwn_append]
              exact Entails.trans (sepConj_mono_right _ ha) (by sep_perm))))) ?_
        exact evalMonadicFuel_sound_tail
          (post := fun rv => VDec.Lift.abiCallPostAddr abiSpec 1 retCount [.i64 a0] rv ∗
            allocasUninit ab fn.allocas 0)
          (irTailPost := match fn.allocas with
            | [] => fun rv => VDec.Lift.abiCallPostAddr abiSpec 1 retCount [.i64 a0] rv ∗
                allocasUninit ab [] 0
            | _ => fun rv => VDec.Lift.abiCallPostAddr abiSpec 1 retCount [.i64 a0] rv)
          (by simpa only [hrb] using hmprog rb ab)
          (fun _ _ => bupd_intro _)
          (fun _ => by cases fn.allocas <;> exact Entails.refl _)
      | cons _ _ =>
        dsimp only [VDec.Lift.abiCallSpecAddr, VDec.Lift.abiCallPre, VDec.Lift.packArgsAux, Option.elim]
        exact IRReaches.conseq (by sep_perm) (IRReaches.pure_left fun h => False.elim h)
    | _ =>
      dsimp only [VDec.Lift.abiCallSpecAddr, VDec.Lift.abiCallPre, VDec.Lift.packArgsAux, Option.elim]
      exact IRReaches.conseq (by sep_perm) (IRReaches.pure_left fun h => False.elim h)

/-- End-to-end `liftFnAtom_sound` for 1-arg monadic functions with virtual tail-calls
    (`Term.tailCallIndirect`) and symbolic `maxCalleeStack`. -/
theorem liftFnAtom_monadic_addr1_sound_withMaxCalleeStack
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : VDec.Lift.FnMachCFG) (hints : VDec.Lift.FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec) (retCount mcs : Nat)
    {entryBin : VDec.Lift.FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : VDec.Lift.checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = VDec.Lift.abiEntryLocs 1)
    (hrets : hints.retRegs = VDec.Lift.abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : VDec.Lift.OnlyArgsRets 1 retCount abiSpec)
    (hcallees : VDec.Lift.CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (VDec.Lift.abiCallPostAddr abiSpec 1 retCount [.i64 rb.x0]))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry [.i64 rb.x0])
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => VDec.Lift.abiCallPostAddr abiSpec 1 retCount [.i64 rb.x0] rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : VDec.Lift.CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  VDec.Lift.liftFnAtom_sound atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees (VDec.Lift.abiCallSpecAddr 1 retCount abiSpec) abiSpec entryBin
    hctx (VDec.Lift.checkFnDecompiled_withMaxCalleeStack mcs hdec)
    (VDec.Lift.allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hcallees
    (VDec.Lift.fnAbiBridge_of_only_addr hlocs hrets hstack honly hret)
    (irFnOk_of_evalMonadicFuel_addr1 hpre hmprog) hcallAddr

/-! ## 2. `LibcxxStringObj` (SSO vs. Long `24B` Tagged-Union `StructCodec`) -/

/-- Exact 24-byte LLVM `libc++` ABI v1 `std::__1::basic_string<char>` object representation:
    - `.short bs hlen`: bit 0 of byte 0 is `0`; byte 0 = `(bs.length * 2)#8`; bytes `1..len` hold
      `bs`; byte `1 + len` is NUL (`0#8`); remaining `22 - len` bytes are zero-padded.
    - `.long cap size dataPtr ...`: bit 0 of byte 0 is `1`; word 0 = `(cap + 1)#64` (even `cap ≥ 24`);
      word 1 (`+8`) = `size#64`; word 2 (`+16`) = `dataPtr`. -/
inductive LibcxxStringObj where
  | short (bs : List (BitVec 8)) (hlen : bs.length ≤ 22)
  | long (cap : Nat) (hcapEven : cap % 2 = 0) (hcapGe : 24 ≤ cap) (hcap64 : cap < 2 ^ 64)
      (size : Nat) (hsize : size < cap) (dataPtr : BitVec 64)
  deriving DecidableEq

@[expose] def LibcxxStringObj.size : LibcxxStringObj → Nat
  | .short bs _ => bs.length
  | .long _ _ _ _ sz _ _ => sz

@[expose] def LibcxxStringObj.isLong : LibcxxStringObj → Bool
  | .short _ _ => false
  | .long _ _ _ _ _ _ _ => true

/-- Exact 24-byte image of a `LibcxxStringObj` (all 24 bytes initialized). -/
@[expose] def LibcxxStringObj.encodeBytes : LibcxxStringObj → List (BitVec 8)
  | .short bs _ =>
      BitVec.ofNat 8 (bs.length * 2) :: bs ++ [0#8] ++ List.replicate (22 - bs.length) 0#8
  | .long cap _ _ _ sz _ dataPtr =>
      Arm64.leBytes64 (BitVec.ofNat 64 (cap + 1)) ++
        Arm64.leBytes64 (BitVec.ofNat 64 sz) ++
        Arm64.leBytes64 dataPtr

theorem LibcxxStringObj.encodeBytes_length (s : LibcxxStringObj) :
    s.encodeBytes.length = 24 := by
  cases s with
  | short bs hlen =>
    simp [LibcxxStringObj.encodeBytes]; omega
  | long cap _ _ _ sz _ dataPtr =>
    simp [LibcxxStringObj.encodeBytes, Carbon.Pure.leBytes64_length]

/-- Decode a 24-byte buffer into `LibcxxStringObj` by inspecting `byte0 &&& 1#8`. -/
@[expose] def LibcxxStringObj.decodeBytes (bs : List (BitVec 8)) : Option LibcxxStringObj :=
  if h24 : bs.length = 24 then
    let b0 := bs[0]'(by omega)
    if (b0 &&& 1#8) == 0#8 then
      let len := (b0 >>> 1).toNat
      if hlen : len ≤ 22 then
        some (.short ((bs.drop 1).take len) (by simp [h24]; omega))
      else none
    else
      let w0 := Arm64.word64OfBytesLE bs 0
      let cap := w0.toNat - 1
      let sz := (Arm64.word64OfBytesLE bs 8).toNat
      let ptr := Arm64.word64OfBytesLE bs 16
      if h : cap % 2 = 0 ∧ 24 ≤ cap ∧ cap < 2 ^ 64 ∧ sz < cap then
        some (.long cap h.1 h.2.1 h.2.2.1 sz h.2.2.2 ptr)
      else none
  else none

private theorem word64_concat3_0 (a b c : BitVec 64) :
    Arm64.word64OfBytesLE (Arm64.leBytes64 a ++ Arm64.leBytes64 b ++ Arm64.leBytes64 c) 0 = a := by
  have h := Carbon.Pure.word64OfBytesLE_leBytes64 a
  unfold Arm64.word64OfBytesLE Arm64.word32OfBytesLE Arm64.leBytes64 at h ⊢
  simpa using h

private theorem word64_concat3_8 (a b c : BitVec 64) :
    Arm64.word64OfBytesLE (Arm64.leBytes64 a ++ Arm64.leBytes64 b ++ Arm64.leBytes64 c) 8 = b := by
  have h := Carbon.Pure.word64OfBytesLE_leBytes64 b
  unfold Arm64.word64OfBytesLE Arm64.word32OfBytesLE Arm64.leBytes64 at h ⊢
  simpa using h

private theorem word64_concat3_16 (a b c : BitVec 64) :
    Arm64.word64OfBytesLE (Arm64.leBytes64 a ++ Arm64.leBytes64 b ++ Arm64.leBytes64 c) 16 = c := by
  have h := Carbon.Pure.word64OfBytesLE_leBytes64 c
  unfold Arm64.word64OfBytesLE Arm64.word32OfBytesLE Arm64.leBytes64 at h ⊢
  simpa using h

private theorem leBytes64_concat3_get0 (a b c : BitVec 64) :
    (Arm64.leBytes64 a ++ Arm64.leBytes64 b ++ Arm64.leBytes64 c)[0]'(by
      simp [Carbon.Pure.leBytes64_length]) = a.extractLsb' 0 8 := by
  unfold Arm64.leBytes64; rfl

/-- Verified `24B` tagged-union `StructCodec` for LLVM `libc++` `std::basic_string<char>`. -/
@[expose] def libcxxStringCodec : StructCodec LibcxxStringObj :=
  StructCodec.ofBytes 24
    LibcxxStringObj.decodeBytes
    LibcxxStringObj.encodeBytes
    LibcxxStringObj.encodeBytes_length
    (fun s => by
      cases s with
      | short bs hlen =>
        unfold LibcxxStringObj.decodeBytes LibcxxStringObj.encodeBytes
        have h24 : (BitVec.ofNat 8 (bs.length * 2) :: bs ++ [0#8] ++
            List.replicate (22 - bs.length) 0#8).length = 24 := by simp; omega
        have htag : (BitVec.ofNat 8 (bs.length * 2) &&& 1#8) = 0#8 := by
          apply BitVec.eq_of_toNat_eq
          simp only [BitVec.toNat_and, BitVec.toNat_ofNat,
            Nat.mod_eq_of_lt (show bs.length * 2 < 256 by omega),
            show 1 % 2 ^ 8 = 1 from rfl, Nat.and_one_is_mod]
          omega
        have hshr : (BitVec.ofNat 8 (bs.length * 2) >>> 1).toNat = bs.length := by
          simp only [BitVec.toNat_ushiftRight, BitVec.toNat_ofNat,
            Nat.mod_eq_of_lt (show bs.length * 2 < 256 by omega)]
          omega
        rw [dite_eq_left_of_eq_true (eq_true h24)]
        simp only [List.cons_append, List.getElem_cons_zero, htag,
          beq_self_eq_true, ↓reduceIte, hshr, hlen, ↓reduceDIte, List.drop_succ_cons, List.drop_zero,
          List.append_assoc, List.take_append_of_le_length (Nat.le_refl bs.length),
          List.take_of_length_le (Nat.le_refl bs.length)]
      | long cap hcapEven hcapGe hcap64 sz hsize dataPtr =>
        unfold LibcxxStringObj.decodeBytes LibcxxStringObj.encodeBytes
        have h24 : (Arm64.leBytes64 (BitVec.ofNat 64 (cap + 1)) ++
            Arm64.leBytes64 (BitVec.ofNat 64 sz) ++ Arm64.leBytes64 dataPtr).length = 24 := by
          simp [Carbon.Pure.leBytes64_length]
        simp only [h24, ↓reduceDIte]
        have hcap1 : cap + 1 < 2 ^ 64 := by omega
        have hsz64 : sz < 2 ^ 64 := by omega
        have htag : ((BitVec.ofNat 64 (cap + 1)).extractLsb' 0 8 &&& 1#8 == 0#8) = false := by
          rw [beq_eq_false_iff_ne]
          intro heq
          have hn := congrArg (fun x => x.getLsbD 0) heq
          simp only [BitVec.getLsbD_and, BitVec.getLsbD_extractLsb',
            show (0 : Nat) < 8 from by decide, decide_true, Bool.true_and, Nat.zero_add,
            BitVec.getLsbD_ofNat] at hn
          have hodd : (cap + 1) % 2 = 1 := by omega
          simp [Nat.testBit_zero, hodd] at hn
        simp only [leBytes64_concat3_get0, htag, Bool.false_eq_true, ↓reduceIte,
          word64_concat3_0, word64_concat3_8, word64_concat3_16,
          BitVec.toNat_ofNat, Nat.mod_eq_of_lt hcap1, Nat.mod_eq_of_lt hsz64,
          Nat.add_sub_cancel, hcapEven, hcapGe, hcap64, hsize, and_self, ↓reduceDIte])

/-- Byte 0 of a `LibcxxStringObj`'s encoded 24-byte object. -/
@[expose] def LibcxxStringObj.tagByte (s : LibcxxStringObj) : BitVec 8 :=
  s.encodeBytes[0]'(by rw [s.encodeBytes_length]; omega)

theorem LibcxxStringObj.tagByte_getLsbD0 (s : LibcxxStringObj) :
    (s.tagByte.zeroExtend 64).getLsbD 0 = s.isLong := by
  cases s with
  | short bs _ =>
    simp only [LibcxxStringObj.tagByte, LibcxxStringObj.encodeBytes, LibcxxStringObj.isLong,
      List.cons_append, List.getElem_cons_zero]
    rw [BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_setWidth]
    simp only [show (0 : Nat) < 64 from by decide, decide_true, Bool.true_and, BitVec.getLsbD_ofNat]
    simp [Nat.testBit_zero]
  | long cap hcapEven _ _ _ _ _ =>
    simp only [LibcxxStringObj.tagByte, LibcxxStringObj.encodeBytes, LibcxxStringObj.isLong,
      leBytes64_concat3_get0]
    rw [BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_setWidth]
    simp only [show (0 : Nat) < 64 from by decide, decide_true, Bool.true_and,
      BitVec.getLsbD_extractLsb', show (0 : Nat) < 8 from by decide, Nat.zero_add,
      BitVec.getLsbD_ofNat]
    have hodd : (cap + 1) % 2 = 1 := by omega
    simp [Nat.testBit_zero, hodd]

/-- Branchless `libc++` size-decoding collapse: collapses
    `if (tagByte.zeroExtend 32 &&& 1#32) == 0#32 then tagByte.zeroExtend 64 >>> 1 else word1`
    directly to `BitVec.ofNat 64 s.size` for both SSO and Long modes. -/
theorem LibcxxStringObj.decodeSize_eq (s : LibcxxStringObj) :
    (if ((s.tagByte.zeroExtend 32 &&& 1#32) == 0#32) then
      s.tagByte.zeroExtend 64 >>> 1
    else
      Arm64.word64OfBytesLE (Carbon.Pure.readSlice s.encodeBytes 8 8) 0) =
    BitVec.ofNat 64 s.size := by
  cases s with
  | short bs hlen =>
    simp only [LibcxxStringObj.tagByte, LibcxxStringObj.encodeBytes, LibcxxStringObj.size,
      List.cons_append, List.getElem_cons_zero]
    have htag : ((BitVec.ofNat 8 (bs.length * 2)).zeroExtend 32 &&& 1#32) = 0#32 := by
      apply BitVec.eq_of_toNat_eq
      rw [BitVec.toNat_and, BitVec.zeroExtend_eq_setWidth, BitVec.toNat_setWidth,
        BitVec.toNat_ofNat, BitVec.toNat_ofNat, BitVec.toNat_zero]
      have h1 : bs.length * 2 < 256 := by omega
      have h2 : bs.length * 2 < 2 ^ 32 := by omega
      rw [Nat.mod_eq_of_lt h1, Nat.mod_eq_of_lt h2, show 1 % 2 ^ 32 = 1 from rfl,
        Nat.and_one_is_mod]
      omega
    simp only [htag, beq_self_eq_true, ↓reduceIte]
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_ushiftRight, BitVec.zeroExtend_eq_setWidth, BitVec.toNat_setWidth,
      BitVec.toNat_ofNat, BitVec.toNat_ofNat]
    have h1 : bs.length * 2 < 256 := by omega
    have h2 : bs.length * 2 < 2 ^ 64 := by omega
    have h3 : bs.length < 2 ^ 64 := by omega
    rw [Nat.mod_eq_of_lt h1, Nat.mod_eq_of_lt h2, Nat.mod_eq_of_lt h3]
    omega
  | long cap hcapEven _ _ sz _ _ =>
    simp only [LibcxxStringObj.tagByte, LibcxxStringObj.encodeBytes, LibcxxStringObj.size,
      leBytes64_concat3_get0]
    have htag :
        (((BitVec.ofNat 64 (cap + 1)).extractLsb' 0 8).zeroExtend 32 &&& 1#32 == 0#32) = false := by
      rw [beq_eq_false_iff_ne]
      intro heq
      have hn := congrArg (fun x => x.getLsbD 0) heq
      rw [BitVec.getLsbD_and, BitVec.zeroExtend_eq_setWidth, BitVec.getLsbD_setWidth] at hn
      simp only [show (0 : Nat) < 32 from by decide, decide_true, Bool.true_and,
        BitVec.getLsbD_extractLsb', show (0 : Nat) < 8 from by decide, Nat.zero_add,
        BitVec.getLsbD_ofNat] at hn
      have hodd : (cap + 1) % 2 = 1 := by omega
      simp [Nat.testBit_zero, hodd] at hn
    simp only [htag, Bool.false_eq_true, ↓reduceIte]
    unfold Carbon.Pure.readSlice
    rw [List.append_assoc, List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length]), List.nil_append,
      List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length]),
      Carbon.Pure.word64OfBytesLE_leBytes64]

/-- Read byte 0 (`tagByte`) from a head `libcxxStringCodec` RW region. -/
theorem LibcxxStringObj.readTag_head (ro : List ReadRegion) (base : BitVec 64)
    (s : LibcxxStringObj) (rest : List RWRegion) :
    readStateMem ro ((base, libcxxStringCodec.encode s) :: rest) base .B8 = some [s.tagByte] := by
  unfold readStateMem readRWRegions libcxxStringCodec StructCodec.ofBytes
  have h0 : (base - base).toNat = 0 := by bv_omega
  simp only [h0, Arm64.MemWidth.bytes, List.length_map, s.encodeBytes_length,
    show decide (0 + 1 ≤ 24) = true from rfl, ↓reduceIte]
  unfold readOptSlice
  rw [List.drop_zero, ← List.map_take]
  have htake : s.encodeBytes.take 1 = [s.tagByte] := by
    have hlt : 0 < s.encodeBytes.length := by rw [s.encodeBytes_length]; omega
    cases h : s.encodeBytes with
    | nil => simp [h] at hlt
    | cons b bs' =>
      simp only [LibcxxStringObj.tagByte, h, List.getElem_cons_zero, List.take_succ_cons,
        List.take_zero]
  rw [htake]; rfl

/-- Read word 1 (`+8`: long `__size_` or inline SSO bytes 7..14) from a head `libcxxStringCodec`
    RW region. -/
theorem LibcxxStringObj.readWord1_head (ro : List ReadRegion) (base : BitVec 64)
    (s : LibcxxStringObj) (rest : List RWRegion) :
    readStateMem ro ((base, libcxxStringCodec.encode s) :: rest) (base + 0x8#64) .X64 =
      some (Carbon.Pure.readSlice s.encodeBytes 8 8) := by
  unfold readStateMem readRWRegions libcxxStringCodec StructCodec.ofBytes
  have h8 : (base + 0x8#64 - base).toNat = 8 := by bv_omega
  simp only [h8, Arm64.MemWidth.bytes, List.length_map, s.encodeBytes_length,
    show decide (8 + 8 ≤ 24) = true from rfl, ↓reduceIte]
  unfold readOptSlice Carbon.Pure.readSlice
  rw [← List.map_drop, ← List.map_take, readOptBytes_map_some]

/-- Read word 2 (`+16`: long `__data_` pointer) from a head Long `libcxxStringCodec` RW region. -/
theorem LibcxxStringObj.readLongDataPtr_head (ro : List ReadRegion) (base : BitVec 64)
    (cap : Nat) (hcapEven : cap % 2 = 0) (hcapGe : 24 ≤ cap) (hcap64 : cap < 2 ^ 64)
    (sz : Nat) (hsize : sz < cap) (dataPtr : BitVec 64) (rest : List RWRegion) :
    readStateMem ro
      ((base, libcxxStringCodec.encode (.long cap hcapEven hcapGe hcap64 sz hsize dataPtr)) :: rest)
      (base + 0x10#64) .X64 = some (Arm64.leBytes64 dataPtr) := by
  unfold readStateMem readRWRegions libcxxStringCodec StructCodec.ofBytes
  have h16 : (base + 0x10#64 - base).toNat = 16 := by bv_omega
  simp only [h16, Arm64.MemWidth.bytes, List.length_map, LibcxxStringObj.encodeBytes_length,
    show decide (16 + 8 ≤ 24) = true from rfl, ↓reduceIte]
  unfold readOptSlice LibcxxStringObj.encodeBytes
  rw [← List.map_drop, ← List.map_take, readOptBytes_map_some]
  have hd : (Arm64.leBytes64 (BitVec.ofNat 64 (cap + 1)) ++
      Arm64.leBytes64 (BitVec.ofNat 64 sz) ++ Arm64.leBytes64 dataPtr).drop 16 =
      Arm64.leBytes64 dataPtr := by
    rw [List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length]), List.nil_append]
  rw [hd, List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]

/-- Writing a new `size` to `[this + 8]` on a Long `LibcxxStringObj` updates only the `size` field. -/
theorem LibcxxStringObj.writeLongSize_head (base : BitVec 64)
    (cap : Nat) (hcapEven : cap % 2 = 0) (hcapGe : 24 ≤ cap) (hcap64 : cap < 2 ^ 64)
    (sz newSz : Nat) (hsize : sz < cap) (hnew : newSz < cap) (dataPtr : BitVec 64)
    (rest : List RWRegion) :
    writeRWRegions
      ((base, libcxxStringCodec.encode (.long cap hcapEven hcapGe hcap64 sz hsize dataPtr)) :: rest)
      (base + 0x8#64) (Arm64.leBytes64 (BitVec.ofNat 64 newSz)) =
    some
      ((base, libcxxStringCodec.encode (.long cap hcapEven hcapGe hcap64 newSz hnew dataPtr)) ::
        rest) := by
  unfold writeRWRegions libcxxStringCodec StructCodec.ofBytes writeOptSlice
    LibcxxStringObj.encodeBytes
  have h8 : (base + 0x8#64 - base).toNat = 8 := by bv_omega
  simp only [h8, Carbon.Pure.leBytes64_length, List.length_map, List.length_append,
    show decide (8 + 8 ≤ 8 + 8 + 8) = true from rfl, ↓reduceIte]
  rw [← List.map_take, ← List.map_drop, ← List.map_append, ← List.map_append]
  have ht : (Arm64.leBytes64 (BitVec.ofNat 64 (cap + 1)) ++
      Arm64.leBytes64 (BitVec.ofNat 64 sz) ++ Arm64.leBytes64 dataPtr).take 8 =
      Arm64.leBytes64 (BitVec.ofNat 64 (cap + 1)) := by
    rw [List.append_assoc, List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]
  have hd : (Arm64.leBytes64 (BitVec.ofNat 64 (cap + 1)) ++
      Arm64.leBytes64 (BitVec.ofNat 64 sz) ++ Arm64.leBytes64 dataPtr).drop (8 + 8) =
      Arm64.leBytes64 dataPtr := by
    rw [List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length]), List.nil_append]
  rw [ht, hd]

/-! ## 3. `LibcxxVectorHeader` & `LibcxxByteVector` (`24B` 3-Pointer Header + `RustSlice` Bridge) -/

/-- Standard LLVM `libc++` 24-byte `std::vector<T>` 3-pointer header `{ __begin_, __end_, __cap_ }`. -/
structure LibcxxVectorHeader where
  beginPtr : BitVec 64
  endPtr : BitVec 64
  capPtr : BitVec 64
  deriving DecidableEq, Repr, Inhabited

/-- Verified 24-byte `StructCodec` for `LibcxxVectorHeader`. -/
@[expose] def libcxxVectorHeaderCodec : StructCodec LibcxxVectorHeader :=
  StructCodec.ofBytes 24
    (fun bs =>
      if bs.length = 24 then
        some ⟨Arm64.word64OfBytesLE bs 0, Arm64.word64OfBytesLE bs 8, Arm64.word64OfBytesLE bs 16⟩
      else none)
    (fun h => Arm64.leBytes64 h.beginPtr ++ Arm64.leBytes64 h.endPtr ++ Arm64.leBytes64 h.capPtr)
    (fun _ => by simp [Carbon.Pure.leBytes64_length])
    (fun h => by
      simp only [List.length_append, Carbon.Pure.leBytes64_length, ↓reduceIte,
        word64_concat3_0, word64_concat3_8, word64_concat3_16])

/-- Logical `std::vector<uint8_t>` view bridging initialized prefix `elems` to `RustSlice` and
    trailing `spareCap` uninitialized capacity into a single `RWRegion`. -/
structure LibcxxByteVector where
  beginPtr : BitVec 64
  elems : List (BitVec 8)
  spareCap : Nat
  deriving DecidableEq, Repr, Inhabited

@[expose] def LibcxxByteVector.header (v : LibcxxByteVector) : LibcxxVectorHeader where
  beginPtr := v.beginPtr
  endPtr := v.beginPtr + BitVec.ofNat 64 v.elems.length
  capPtr := v.beginPtr + BitVec.ofNat 64 (v.elems.length + v.spareCap)

@[expose] def LibcxxByteVector.toRustSlice (v : LibcxxByteVector) : RustSlice :=
  ⟨v.beginPtr, v.elems⟩

@[expose] def LibcxxByteVector.toBufRWRegion (v : LibcxxByteVector) : RWRegion :=
  (v.beginPtr, v.elems.map some ++ List.replicate v.spareCap none)

theorem LibcxxByteVector.size_eq (v : LibcxxByteVector)
    (h64 : v.elems.length < 2 ^ 64) :
    (v.header.endPtr - v.header.beginPtr).toNat = v.elems.length := by
  unfold LibcxxByteVector.header
  have hsub : v.beginPtr + BitVec.ofNat 64 v.elems.length - v.beginPtr =
      BitVec.ofNat 64 v.elems.length := by bv_omega
  rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt h64]

theorem LibcxxByteVector.cap_eq (v : LibcxxByteVector)
    (h64 : v.elems.length + v.spareCap < 2 ^ 64) :
    (v.header.capPtr - v.header.beginPtr).toNat = v.elems.length + v.spareCap := by
  unfold LibcxxByteVector.header
  have hsub : v.beginPtr + BitVec.ofNat 64 (v.elems.length + v.spareCap) - v.beginPtr =
      BitVec.ofNat 64 (v.elems.length + v.spareCap) := by bv_omega
  rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt h64]

/-! ### 24-Byte 3-Word (`LibcxxVectorHeader`) Head-Region Read/Write Helpers -/

theorem LibcxxVectorHeader.readWord0_head (ro : List ReadRegion) (base : BitVec 64)
    (h : LibcxxVectorHeader) (rest : List RWRegion) :
    readStateMem ro ((base, libcxxVectorHeaderCodec.encode h) :: rest) base .X64 =
      some (Arm64.leBytes64 h.beginPtr) := by
  unfold readStateMem readRWRegions libcxxVectorHeaderCodec StructCodec.ofBytes readOptSlice
  simp only [BitVec.sub_self, BitVec.toNat_ofNat, Nat.zero_mod, Arm64.MemWidth.bytes,
    List.length_map, List.length_append, Carbon.Pure.leBytes64_length,
    show decide (0 + 8 ≤ 8 + 8 + 8) = true from rfl, ↓reduceIte, List.drop_zero, ← List.map_take,
    readOptBytes_map_some]
  rw [List.append_assoc, List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
    List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]

theorem LibcxxVectorHeader.readWord1_head (ro : List ReadRegion) (base : BitVec 64)
    (h : LibcxxVectorHeader) (rest : List RWRegion) :
    readStateMem ro ((base, libcxxVectorHeaderCodec.encode h) :: rest) (base + 0x8#64) .X64 =
      some (Arm64.leBytes64 h.endPtr) := by
  unfold readStateMem readRWRegions libcxxVectorHeaderCodec StructCodec.ofBytes readOptSlice
  have h8 : (base + 0x8#64 - base).toNat = 8 := by bv_omega
  simp only [h8, Arm64.MemWidth.bytes, List.length_map, List.length_append,
    Carbon.Pure.leBytes64_length, show decide (8 + 8 ≤ 8 + 8 + 8) = true from rfl, ↓reduceIte,
    ← List.map_drop, ← List.map_take, readOptBytes_map_some]
  rw [List.append_assoc, List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
    List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length]), List.nil_append,
    List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
    List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]

theorem LibcxxVectorHeader.readWord2_head (ro : List ReadRegion) (base : BitVec 64)
    (h : LibcxxVectorHeader) (rest : List RWRegion) :
    readStateMem ro ((base, libcxxVectorHeaderCodec.encode h) :: rest) (base + 0x10#64) .X64 =
      some (Arm64.leBytes64 h.capPtr) := by
  unfold readStateMem readRWRegions libcxxVectorHeaderCodec StructCodec.ofBytes readOptSlice
  have h16 : (base + 0x10#64 - base).toNat = 16 := by bv_omega
  simp only [h16, Arm64.MemWidth.bytes, List.length_map, List.length_append,
    Carbon.Pure.leBytes64_length, show decide (16 + 8 ≤ 8 + 8 + 8) = true from rfl, ↓reduceIte,
    ← List.map_drop, ← List.map_take, readOptBytes_map_some]
  rw [List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
    List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length]), List.nil_append,
    List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]

theorem LibcxxVectorHeader.writeWord1_head (base : BitVec 64) (h : LibcxxVectorHeader)
    (newW1 : BitVec 64) (rest : List RWRegion) :
    writeRWRegions ((base, libcxxVectorHeaderCodec.encode h) :: rest) (base + 0x8#64)
      (Arm64.leBytes64 newW1) =
    some ((base, libcxxVectorHeaderCodec.encode { h with endPtr := newW1 }) :: rest) := by
  unfold writeRWRegions libcxxVectorHeaderCodec StructCodec.ofBytes writeOptSlice
  have h8 : (base + 0x8#64 - base).toNat = 8 := by bv_omega
  simp only [h8, Carbon.Pure.leBytes64_length, List.length_map, List.length_append,
    show decide (8 + 8 ≤ 8 + 8 + 8) = true from rfl, ↓reduceIte]
  rw [← List.map_take, ← List.map_drop, ← List.map_append, ← List.map_append]
  have ht : (Arm64.leBytes64 h.beginPtr ++ Arm64.leBytes64 h.endPtr ++ Arm64.leBytes64 h.capPtr).take
      8 = Arm64.leBytes64 h.beginPtr := by
    rw [List.append_assoc, List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]
  have hd : (Arm64.leBytes64 h.beginPtr ++ Arm64.leBytes64 h.endPtr ++ Arm64.leBytes64 h.capPtr).drop
      (8 + 8) = Arm64.leBytes64 h.capPtr := by
    rw [List.drop_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length]), List.nil_append]
  rw [ht, hd]

theorem LibcxxVectorHeader.writeWord2_head (base : BitVec 64) (h : LibcxxVectorHeader)
    (newW2 : BitVec 64) (rest : List RWRegion) :
    writeRWRegions ((base, libcxxVectorHeaderCodec.encode h) :: rest) (base + 0x10#64)
      (Arm64.leBytes64 newW2) =
    some ((base, libcxxVectorHeaderCodec.encode { h with capPtr := newW2 }) :: rest) := by
  unfold writeRWRegions libcxxVectorHeaderCodec StructCodec.ofBytes writeOptSlice
  have h16 : (base + 0x10#64 - base).toNat = 16 := by bv_omega
  simp only [h16, Carbon.Pure.leBytes64_length, List.length_map, List.length_append,
    show decide (16 + 8 ≤ 8 + 8 + 8) = true from rfl, ↓reduceIte]
  rw [← List.map_take, ← List.map_drop, ← List.map_append, ← List.map_append]
  have ht : (Arm64.leBytes64 h.beginPtr ++ Arm64.leBytes64 h.endPtr ++ Arm64.leBytes64 h.capPtr).take
      16 = Arm64.leBytes64 h.beginPtr ++ Arm64.leBytes64 h.endPtr := by
    rw [List.take_append_of_le_length (by simp [Carbon.Pure.leBytes64_length]),
      List.take_of_length_le (by simp [Carbon.Pure.leBytes64_length])]
  have hd : (Arm64.leBytes64 h.beginPtr ++ Arm64.leBytes64 h.endPtr ++ Arm64.leBytes64 h.capPtr).drop
      (16 + 8) = [] := List.drop_eq_nil_of_le (by simp [Carbon.Pure.leBytes64_length])
  rw [ht, hd, List.append_nil]

theorem LibcxxVectorHeader.miss_head (base addr : BitVec 64) (h : LibcxxVectorHeader)
    (w : Arm64.MemWidth) (hdisj : 24 ≤ (addr - base).toNat) :
    readRWRegions [(base, libcxxVectorHeaderCodec.encode h)] addr w = .miss := by
  unfold readRWRegions libcxxVectorHeaderCodec StructCodec.ofBytes
  have hgt : ¬ ((addr - base).toNat + w.bytes ≤
      ((Arm64.leBytes64 h.beginPtr ++ Arm64.leBytes64 h.endPtr ++ Arm64.leBytes64 h.capPtr).map
        some).length) := by
    have hw : 1 ≤ w.bytes := by cases w <;> decide
    simp only [List.length_map, List.length_append, Carbon.Pure.leBytes64_length]
    omega
  simp only [decide_eq_false hgt]; rfl

end VDec.High
