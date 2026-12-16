/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicBridge

/-!
# GOT-Slot Relocation ABI & Monadic Soundness Bridges (`VDec.Extract.GotBridge`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**:
  - Discharges `GotSlotsOk m pl ctx` for functions referencing GOT-addressed globals or weak
    external symbols (`.gotPair`, `.adrGotPage`, `.ld64GotLo12`).
  - Provides additive `AbiCallOk` wrappers mirroring `VDec.Lift.AbiBridge` and
    `VDec.Extract.MonadicBridge` for `checkFnDecompiledGot` certificates.
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. `GotSlotsOk` Builders -/

/-- Discharge `GotSlotsOk` when `m.gotTargets = []`. -/
theorem gotSlotsOk_nil {m : FnMachCFG} {pl : LinkPlacement} {ctx : SepProp}
    (hempty : m.gotTargets = [] := by decide) :
    GotSlotsOk m pl ctx := by
  intro t ht
  rw [hempty] at ht
  cases ht

/-- Discharge `GotSlotsOk` from a head `GotSlotFrozen` proof and a tail proof on the remaining targets. -/
theorem gotSlotsOk_cons {m : FnMachCFG} {pl : LinkPlacement} {ctx : SepProp}
    {t0 : TargetRef} {ts : List TargetRef}
    (heq : m.gotTargets = t0 :: ts := by decide)
    (h0 : ctx ⊢ GotSlotFrozen pl t0)
    (hrest : ∀ t ∈ ts, ctx ⊢ GotSlotFrozen pl t) :
    GotSlotsOk m pl ctx := by
  intro t ht
  rw [heq] at ht
  rcases List.mem_cons.mp ht with rfl | hmem
  · exact h0
  · exact hrest t hmem

/-- Discharge `GotSlotsOk` by providing a deduplicated target list `ts` covering `m.gotTargets`
    together with a `ctx ⊢ GotSlotFrozen pl t` proof for each `t ∈ ts`. -/
theorem gotSlotsOk_of_all {m : FnMachCFG} {pl : LinkPlacement} {ctx : SepProp}
    (ts : List TargetRef)
    (hcov : m.gotTargets.all (fun t => ts.contains t) = true := by decide)
    (hall : ∀ t ∈ ts, ctx ⊢ GotSlotFrozen pl t) :
    GotSlotsOk m pl ctx := by
  intro t ht
  have hmem : ts.contains t = true := List.all_eq_true.mp hcov t ht
  exact hall t (List.contains_iff_mem.mp hmem)

/-! ## 2. GOT-Aware `AbiBridge` Wrappers -/

section GotAbiWrappers

variable {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
  (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (callees : CalleeEnv) (abiSpec : AbiSpec)
  (argCount retCount : Nat) {entryBin : FnBlockInHint} {flavor : AbiFlavor}

/-- GOT-aware variant of `liftFnAtom_abi_sound`. -/
theorem liftFnAtom_abi_sound_got
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_got atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hgot hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hcallAddr

/-- Tail-call-aware GOT variant of `liftFnAtom_abi_sound`. -/
theorem liftFnAtom_abi_sound_tail_got
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_sound_tail_got atom m hints fn callees (abiCallSpec argCount retCount abiSpec) abiSpec entryBin
    hctx hgot hdec hall64 hentryBin hcallees (fnAbiBridge_of_only hlocs hrets hstack honly hret) hok hcallAddr

/-- `maxCalleeStack`-overriding GOT variant of `liftFnAtom_abi_sound`. -/
theorem liftFnAtom_abi_sound_withMaxCalleeStack_got (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_got atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx hgot (checkFnDecompiledGot_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret hcallAddr

/-- Tail-call-aware `maxCalleeStack`-overriding GOT variant of `liftFnAtom_abi_sound`. -/
theorem liftFnAtom_abi_sound_tail_withMaxCalleeStack_got (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx mcs (hints.layout.frameSize + mcs) m.symSigs callees m.sretSyms flavor)
    (hok : IRFnOk fn callees (abiCallSpec argCount retCount abiSpec))
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr flavor :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor :=
  liftFnAtom_abi_sound_tail_got atom m { hints with layout := { hints.layout with maxCalleeStack := mcs } }
    fn callees abiSpec argCount retCount hctx hgot (checkFnDecompiledGot_withMaxCalleeStack mcs hdec)
    (allBlockIn64_withMaxCalleeStack mcs hall64) hentryBin hlocs hrets hstack honly hcallees hok hret hcallAddr

end GotAbiWrappers

end VDec.Lift

namespace VDec.Extract

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift

/-! ## 3. GOT-Aware `MonadicBridge` Wrappers -/

/-- GOT-aware variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_got
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_got atom m hints fn callees abiSpec argCount retCount
    hctx hgot hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- Tail-call-aware GOT variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_tail_got
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx hints.layout.maxCalleeStack
      (hints.layout.frameSize + hints.layout.maxCalleeStack) m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_tail_got atom m hints fn callees abiSpec argCount retCount
    hctx hgot hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- `maxCalleeStack`-overriding GOT variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_got
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_withMaxCalleeStack_got atom m hints fn callees abiSpec argCount retCount mcs
    hctx hgot hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- Tail-call-aware `maxCalleeStack`-overriding GOT variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_tail_withMaxCalleeStack_got
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx mcs (hints.layout.frameSize + mcs)
      m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_tail_withMaxCalleeStack_got atom m hints fn callees abiSpec argCount retCount mcs
    hctx hgot hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- Context-aware GOT variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_ctx_got
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  let spec' : AbiSpec := {
    stackNeed := abiSpec.stackNeed
    pre := fun rb => ctx ∗ abiSpec.pre rb
    post := abiSpec.post
  }
  have honly' : OnlyArgsRets argCount retCount spec' :=
    { pre_eq := fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb)
      post_eq := honly.post_eq }
  exact VDec.Lift.abiCallOk_conseq_ctx (spec := spec') (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_monadic_sound_got atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hgot hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- Context-aware tail-call-aware `maxCalleeStack`-overriding GOT variant of
    `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_ctx_tail_withMaxCalleeStack_got
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : GotSlotsOk m pl ctx)
    (hdec : checkFnDecompiledGot atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnvTail onExit atom pl ctx mcs (hints.layout.frameSize + mcs)
      m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  let spec' : AbiSpec := {
    stackNeed := abiSpec.stackNeed
    pre := fun rb => ctx ∗ abiSpec.pre rb
    post := abiSpec.post
  }
  have honly' : OnlyArgsRets argCount retCount spec' :=
    { pre_eq := fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb)
      post_eq := honly.post_eq }
  exact VDec.Lift.abiCallOk_conseq_ctx (spec := spec') (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_monadic_sound_tail_withMaxCalleeStack_got atom m hints fn callees spec' argCount retCount mcs
      roOf rwIn frameIn fuelOf hctx hgot hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

end VDec.Extract
