/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.StateSound
public import ProofLib.VDec.Lift.AbiBridge
public import ProofLib.VDec.Extract.Bridge
import ProofLib.Sep.Tactics

/-!
# `AbiSpec` & `AbiCallOk` Bridge for `VDec.Extract.State` (`VDec.Extract.StateBridge`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Defines `stateAbiSpec` (`retCount = 1`, `x0`) and `stateVoidAbiSpec` (`retCount = 0`,
  void) directly as `Carbon.AbiSpec`s and composes `evalStateFuel_sound` / `extractState_sound`
  with `VDec.Lift.liftFnAtom_abi_sound` to produce `Carbon.AbiCallOk` with zero manual IR proofs.
  Also provides context-aware consequence wrappers (`abiCallOk_of_state_spec_conseq_ctx`,
  `abiCallOk_of_stateVoid_spec_conseq_ctx`) so persistent `ctx` resources (e.g. `RODataAtomLoaded`)
  can populate `roOf` in one line.
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift

/-! ## State-Passing `AbiSpec` Definitions -/

/-- State-passing `AbiSpec` for a function reading `roOf rb`, updating `rwIn rb → rwOut rb`,
    and returning `retFn rb` in `x0`. -/
@[expose] def stateAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)
  post := fun rb rb' => ⌜rb'.x0 = retFn rb⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb)

/-- State-passing `AbiSpec` for a void (`retCount = 0`) function reading `roOf rb` and updating
    `rwIn rb → rwOut rb`. -/
@[expose] def stateVoidAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)
  post := fun rb _ => rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb)

/-- State-passing relational `AbiSpec` for a 2-register (`x0`, `x1`) function reading `roOf rb`,
    updating `rwIn rb → rwOut rb`, and establishing `retRel rb rb'.x0 rb'.x1`. -/
@[expose] def statePairRelAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (rwOut : MachineRegs → List RWRegion) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)
  post := fun rb rb' => ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb)

/-- State-passing relational post-state `AbiSpec` for a 1-register (`x0`) function reading
    `roOf rb` and updating `rwIn rb → rw'` where `(rb'.x0, rw')` satisfy `postRel rb rb'.x0 rw'`.
    Use when branch conditions are non-computable so the post-state `rw'` cannot be written as a
    single computable function of `rb`. -/
@[expose] def stateRelAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → BitVec 64 → List RWRegion → Prop) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)
  post := fun rb rb' =>
    ∃ₛ rw', ⌜postRel rb rb'.x0 rw'⌝ ∗ rwRegionsOwn rw' ∗ regionsOwn (roOf rb)

/-- State-passing relational post-state `AbiSpec` for a void (`retCount = 0`) function reading
    `roOf rb` and updating `rwIn rb → rw'` satisfying `postRel rb rw'`. -/
@[expose] def stateVoidRelAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → List RWRegion → Prop) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)
  post := fun rb _ =>
    ∃ₛ rw', ⌜postRel rb rw'⌝ ∗ rwRegionsOwn rw' ∗ regionsOwn (roOf rb)

/-- State-passing relational post-state `AbiSpec` for a 2-register (`x0`, `x1`) function reading
    `roOf rb` and updating `rwIn rb → rw'` where `(rb'.x0, rb'.x1, rw')` satisfy
    `postRel rb rb'.x0 rb'.x1 rw'`. Generalizes `statePairRelAbiSpec` to non-computable branch
    conditions where the output `RWRegion` list `rw'` depends on the branch taken. -/
@[expose] def statePairPostRelAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)
  post := fun rb rb' =>
    ∃ₛ rw', ⌜postRel rb rb'.x0 rb'.x1 rw'⌝ ∗ rwRegionsOwn rw' ∗ regionsOwn (roOf rb)

/-! ## Private Argument-Packing Helpers -/

private theorem packArgsAux_length' :
    ∀ {n i : Nat} {rb0 rb : MachineRegs} {args : List Val},
      packArgsAux rb0 i n args = some rb → args.length = n
  | 0, _, _, _, [], _ => rfl
  | 0, _, _, _, _ :: _, h => by simp [packArgsAux] at h
  | _ + 1, _, _, _, [], h => by simp [packArgsAux] at h
  | _ + 1, _, _, _, .i64 _ :: _, h => by
      simp only [packArgsAux] at h
      simp [packArgsAux_length' h]
  | _ + 1, _, _, _, .i32 _ :: _, h
  | _ + 1, _, _, _, .v128 _ :: _, h
  | _ + 1, _, _, _, .flags _ :: _, h => by simp [packArgsAux] at h

private theorem packArgsAux_nil_inv' {rb0 rb : MachineRegs} {i : Nat} {args : List Val}
    (h : packArgsAux rb0 i 0 args = some rb) : args = [] ∧ rb0 = rb := by
  cases args with
  | nil => simp [packArgsAux] at h; exact ⟨rfl, h⟩
  | cons _ _ => simp [packArgsAux] at h

private theorem packArgsAux_cons_inv' {rb0 rb : MachineRegs} {i n : Nat} {args : List Val}
    (h : packArgsAux rb0 i (n + 1) args = some rb) :
    ∃ (x : BitVec 64) (rest : List Val),
      args = .i64 x :: rest ∧
      packArgsAux (rb0.writeReg64 (.gpr (BitVec.ofNat 5 i)) x) (i + 1) n rest = some rb := by
  cases args with
  | nil => simp [packArgsAux] at h
  | cons v rest =>
      cases v with
      | i64 x => exact ⟨x, rest, rfl, h⟩
      | i32 _ | v128 _ | flags _ => simp [packArgsAux] at h

private theorem packArgsAux_readCallArgVals_init' {n : Nat} (hn : n ≤ 8)
    {rb0 rb : MachineRegs} {args : List Val}
    (hpack : packArgsAux rb0 0 n args = some rb) :
    args = readCallArgVals rb n ∧ rb.x8 = rb0.x8 := by
  rcases n with _ | _ | _ | _ | _ | _ | _ | _ | _ | n
  · rcases packArgsAux_nil_inv' hpack with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_nil_inv' h0 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv' h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_nil_inv' h1 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv' h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv' h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_nil_inv' h2 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv' h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv' h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv' h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_nil_inv' h3 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv' h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv' h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv' h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv' h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_nil_inv' h4 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv' h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv' h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv' h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv' h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_cons_inv' h4 with ⟨a5, _, rfl, h5⟩
    rcases packArgsAux_nil_inv' h5 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv' h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv' h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv' h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv' h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_cons_inv' h4 with ⟨a5, _, rfl, h5⟩
    rcases packArgsAux_cons_inv' h5 with ⟨a6, _, rfl, h6⟩
    rcases packArgsAux_nil_inv' h6 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · rcases packArgsAux_cons_inv' hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv' h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv' h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv' h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv' h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_cons_inv' h4 with ⟨a5, _, rfl, h5⟩
    rcases packArgsAux_cons_inv' h5 with ⟨a6, _, rfl, h6⟩
    rcases packArgsAux_cons_inv' h6 with ⟨a7, _, rfl, h7⟩
    rcases packArgsAux_nil_inv' h7 with ⟨rfl, rfl⟩; exact ⟨rfl, rfl⟩
  · omega

private theorem packArgsAux_readCallArgVals' {n : Nat} (hn : n ≤ 8)
    {args : List Val} {rb : MachineRegs}
    (hpack : packArgsAux {} 0 n args = some rb) :
    args = readCallArgVals rb n ∧ regsOfArgs args = rb := by
  have hlen : args.length = n := packArgsAux_length' hpack
  have hregs : regsOfArgs args = rb := by rw [regsOfArgs_eq_packArgsAux, hlen, hpack]; rfl
  exact ⟨(packArgsAux_readCallArgVals_init' hn hpack).1, hregs⟩

private theorem packArgsSret_readCallArgVals' {n : Nat} (hn : n ≤ 8)
    {args : List Val} {rb : MachineRegs}
    (hpack : packArgsSret n args = some rb) :
    args = readCallArgValsSret rb n ∧ regsOfArgsSret args = rb := by
  cases args with
  | nil => simp [packArgsSret] at hpack
  | cons v rest =>
    cases v with
    | i64 _ =>
      simp only [packArgsSret] at hpack
      have hlen : rest.length = n := packArgsAux_length' hpack
      rcases packArgsAux_readCallArgVals_init' hn hpack with ⟨hrest, hx8⟩
      exact ⟨by simp only [readCallArgValsSret, hx8, hrest], by rw [regsOfArgsSret_eq_packArgsAux, hlen, hpack]; rfl⟩
    | i32 _ | v128 _ | flags _ => simp [packArgsSret] at hpack

/-! ## `IRFnOk` & End-to-End `CodeAtom → AbiCallOk` Bridges -/

/-- Prove `IRFnOk` for any `argCount ≤ 8` state-passing function (`retCount = 1`) from `evalStateFuel`. -/
theorem irFnOk_of_evalStateFuel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb)) :
    IRFnOk fn callees
      (abiCallSpec argCount 1 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      have hev := heval rb hpre
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound hev
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ⌜retFn rb = retFn (regsOfArgs args)⌝ ∗
          rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left rfl Entails.rfl)

/-- Prove `IRFnOk` for any `argCount ≤ 8` void (`retCount = 0`) state-passing function from
    `evalStateFuel`. -/
theorem irFnOk_of_evalStateFuel_void {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([], rwOut rb)) :
    IRFnOk fn callees
      (abiCallSpec argCount 0 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateVoidAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      have hev := heval rb hpre
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound hev
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      sep_perm

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for state-passing (`retCount = 1`)
    functions via `evalStateFuel` (works for both DAGs and fuel-indexed loops). -/
theorem liftFnAtom_state_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retFn rwOut)
    argCount 1
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel harg hnoAllocas heval)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for void (`retCount = 0`) state-passing
    functions via `evalStateFuel` (works for both DAGs and fuel-indexed loops). -/
theorem liftFnAtom_state_void_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn rwOut)
    argCount 0
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_void harg hnoAllocas heval)

/-- Convenience wrapper for acyclic state-passing (`retCount = 1`) functions certified by
    `extractState`. -/
theorem liftFnAtom_extractState_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (readCallArgVals rb argCount) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_sound atom m hints fn argCount preP roOf rwIn retFn rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by
      have h := heval rb hpre
      unfold evalState at h
      rwa [hfn] at h)
    harg hnoA

/-- Convenience wrapper for acyclic void (`retCount = 0`) state-passing functions certified by
    `extractState`. -/
theorem liftFnAtom_extractState_void_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (readCallArgVals rb argCount) (rwIn rb) =
        some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_void_sound atom m hints fn argCount preP roOf rwIn rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by
      have h := heval rb hpre
      unfold evalState at h
      rwa [hfn] at h)
    harg hnoA

/-! ## Consequence & Context-Aware Consequence Transfer Lemmas -/

/-- Transfer a `stateAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence. -/
theorem abiCallOk_of_state_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb',
      ⌜rb'.x0 = retFn rb⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) :
    AbiCallOk onExit entry ctx target :=
  AbiCallOk.conseq hneed hpre hpost hok

/-- Transfer a `stateVoidAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence. -/
theorem abiCallOk_of_stateVoid_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb', rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) :
    AbiCallOk onExit entry ctx target :=
  AbiCallOk.conseq hneed hpre hpost hok

/-- Context-aware consequence transfer for `stateAbiSpec`: duplicates persistent `ctx` into the
    precondition so `RODataAtomLoaded` / `GotSlotFrozen` entries in `ctx` populate `roOf` directly. -/
theorem abiCallOk_of_state_spec_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb',
      ⌜rb'.x0 = retFn rb⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) :
    AbiCallOk onExit entry ctx target :=
  VDec.Lift.abiCallOk_conseq_ctx hneed hpre hpost hok

/-- Context-aware consequence transfer for `stateVoidAbiSpec`: duplicates persistent `ctx` into
    the precondition so `RODataAtomLoaded` / `GotSlotFrozen` entries in `ctx` populate `roOf`. -/
theorem abiCallOk_of_stateVoid_spec_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb', rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) :
    AbiCallOk onExit entry ctx target :=
  VDec.Lift.abiCallOk_conseq_ctx hneed hpre hpost hok

/-! ## Relational 2-Register (`x0`, `x1`) State-Passing Bridges & `bupd` Post-Consequence -/

/-- Prove `IRFnOk` for any `argCount ≤ 8` relational 2-register (`x0`, `x1`) state-passing function
    from `evalStateFuel`. -/
theorem irFnOk_of_evalStateFuel_pairRel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ r0 r1 : BitVec 64,
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rwOut rb) ∧
        retRel rb r0 r1) :
    IRFnOk fn callees
      (abiCallSpec argCount 2
        (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, statePairRelAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      rcases heval rb hpre with ⟨r0, r1, hev, hrel⟩
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound hev
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ⌜retRel (regsOfArgs args) r0 r1⌝ ∗
          rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left hrel Entails.rfl)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for relational 2-register (`x0`, `x1`)
    state-passing functions via `evalStateFuel`. -/
theorem liftFnAtom_state_pairRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (honly : OnlyArgsRets argCount 2
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ r0 r1 : BitVec 64,
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rwOut rb) ∧
        retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retRel rwOut)
    argCount 2
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_pairRel harg hnoAllocas heval)
    hret

/-- Convenience wrapper for acyclic relational 2-register (`x0`, `x1`) state-passing functions
    certified by `extractState`. -/
theorem liftFnAtom_extractState_pairRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRets argCount 2
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ r0 r1 : BitVec 64,
        evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rwOut rb) ∧
        retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut) := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_pairRel_sound atom m hints fn argCount preP roOf rwIn retRel rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by
      rcases heval rb hpre with ⟨r0, r1, h, hrel⟩
      unfold evalState at h
      rw [hfn] at h
      exact ⟨r0, r1, h, hrel⟩)
    harg hnoA hret

/-- Transfer a `statePairRelAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence. -/
theorem abiCallOk_of_statePairRel_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) :
    AbiCallOk onExit entry ctx target :=
  AbiCallOk.conseq hneed hpre hpost hok

/-- Context-aware consequence transfer for `statePairRelAbiSpec`. -/
theorem abiCallOk_of_statePairRel_spec_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) :
    AbiCallOk onExit entry ctx target :=
  VDec.Lift.abiCallOk_conseq_ctx hneed hpre hpost hok

/-- Transfer a `statePairRelAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence
    with a frame-preserving basic update (`|==>`) in the postcondition (e.g., disposing `ptsTo` to
    `ptsToUninit` on removal). -/
theorem abiCallOk_of_statePairRel_spec_conseq_bupd
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢
        |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) :
    AbiCallOk onExit entry ctx target :=
  VDec.Lift.abiCallOk_conseq_bupd hneed hpre hpost hok

/-- Context-aware `bupd` consequence transfer for `statePairRelAbiSpec`: duplicates persistent `ctx`
    into the precondition and allows a frame-preserving basic update (`|==>`) in the postcondition. -/
theorem abiCallOk_of_statePairRel_spec_conseq_bupd_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢
        |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) :
    AbiCallOk onExit entry ctx target :=
  VDec.Lift.abiCallOk_conseq_bupd_ctx hneed hpre hpost hok

/-! ## Indirect Result (`x8` `sret`) Void State-Passing Bridges -/

/-- Prove `IRFnOk` for any `argCount ≤ 8` `x8`-`sret` void (`retCount = 0`) state-passing function
    from `evalStateFuel`. -/
theorem irFnOk_of_evalStateFuel_sret_void {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop} {roOf : MachineRegs → List SepRegion}
    {rwIn rwOut : MachineRegs → List RWRegion} {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide) (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgValsSret rb argCount) (rwIn rb) = some ([], rwOut rb)) :
    IRFnOk fn callees
      (abiCallSpecSret argCount 0 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateVoidAbiSpec]
      rcases packArgsSret_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      have hev := heval rb hpre
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound hev
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        rwRegionsOwn (rwOut (regsOfArgsSret args)) ∗ regionsOwn (roOf (regsOfArgsSret args))
      rw [hregs]
      sep_perm

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for `x8`-`sret` void (`retCount = 0`)
    state-passing functions via `evalStateFuel`. -/
theorem liftFnAtom_state_sret_void_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop) (roOf : MachineRegs → List SepRegion)
    (rwIn rwOut : MachineRegs → List RWRegion) (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgValsSret rb argCount) (rwIn rb) = some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide) (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut) :=
  liftFnAtom_abi_sret_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut)
    argCount 0 hctx hdec hall64 hentryBin hlocs hrets rfl honly calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_sret_void harg hnoAllocas heval)

/-- Convenience wrapper for acyclic `x8`-`sret` void (`retCount = 0`) state-passing functions
    certified by `extractState`. -/
theorem liftFnAtom_extractState_sret_void_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop) (roOf : MachineRegs → List SepRegion)
    (rwIn rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs 0)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (readCallArgValsSret rb argCount) (rwIn rb) = some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut) := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_sret_void_sound atom m hints fn argCount preP roOf rwIn rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by have h := heval rb hpre; unfold evalState at h; rwa [hfn] at h)
    harg hnoA

/-! ## Disjointness & RO-Read / VA-Bound Precondition & Soundness Combinators -/

/-- Extract `RWRegionsDisjoint rw` and `RWRODisjoint rw (sepRegionsToMem ro)` directly from
    `⌜P⌝ ∗ rwRegionsOwn rw ∗ regionsOwn ro` while preserving all ownership. -/
theorem statePre_with_disjoint (P : Prop) (rw : List RWRegion) (ro : List SepRegion) :
    (⌜P⌝ ∗ rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜P ∧ RWRegionsDisjoint rw ∧ RWRODisjoint rw (sepRegionsToMem ro)⌝ ∗
        rwRegionsOwn rw ∗ regionsOwn ro := by
  refine pure_sepConj_elim_left fun hP => ?_
  refine Entails.trans (rwRegionsOwn_regionsOwn_extract_disjoint rw ro) ?_
  refine pure_sepConj_elim_left fun ⟨hdRW, hdRO⟩ => ?_
  exact pure_sepConj_intro_left ⟨hP, hdRW, hdRO⟩ Entails.rfl

/-- Extract `RWRegionsDisjoint`, `RWRODisjoint`, canonical `USER_VA_LIMIT` bounds for both the
    head RO buffer and every RW region, and the head-RO `readStateMem` read equation directly
    from `⌜P⌝ ∗ rwRegionsOwn rw ∗ regionsOwn ((roBase, roDq, roBs) :: roRest)` while preserving
    all ownership. -/
theorem statePre_with_ro_disjoint (P : Prop) (rw : List RWRegion)
    (roBase : BitVec 64) (roDq : Dfrac) (roBs : List (BitVec 8)) (roRest : List SepRegion) :
    (⌜P⌝ ∗ rwRegionsOwn rw ∗ regionsOwn ((roBase, roDq, roBs) :: roRest)) ⊢
      ⌜P ∧
        RWRegionsDisjoint rw ∧
        RWRODisjoint rw ((roBase, roBs) :: sepRegionsToMem roRest) ∧
        (0 < roBs.length → roBase.toNat + roBs.length ≤ USER_VA_LIMIT) ∧
        (∀ r ∈ rw, 0 < r.2.length → r.1.toNat + r.2.length ≤ USER_VA_LIMIT) ∧
        (∀ (addr : BitVec 64) (w : MemWidth),
          (addr - roBase).toNat + w.bytes ≤ roBs.length →
          readStateMem ((roBase, roBs) :: sepRegionsToMem roRest) rw addr w =
            some (Carbon.Pure.readSlice roBs (addr - roBase).toNat w.bytes))⌝ ∗
        rwRegionsOwn rw ∗ regionsOwn ((roBase, roDq, roBs) :: roRest) := by
  refine Entails.trans (statePre_with_disjoint P rw ((roBase, roDq, roBs) :: roRest)) ?_
  refine pure_sepConj_elim_left fun ⟨hP, hdRW, hdRO⟩ => ?_
  refine pure_sepConj_intro_left ?_ Entails.rfl
  refine ⟨hP, hdRW, hdRO, ?_, ?_, ?_⟩
  · intro hpos
    exact hdRO.ro_va_bound (List.Mem.head _) hpos
  · intro r hr hpos
    exact hdRW.va_bound hr hpos
  · intro addr w hbnd
    exact readStateMem_ro_of_rwRODisjoint hdRO hbnd

/-- Discharge `RWRegionsDisjoint` and `RWRODisjoint` preconditions from a `stateAbiSpec`
    judgment automatically using spatial separation `∗`. -/
theorem stateSpec_with_disjoint
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry ctx
      (stateAbiSpec stackNeed
        (fun rb => preP rb ∧ RWRegionsDisjoint (rwIn rb) ∧
          RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)))
        roOf rwIn retFn rwOut) flavor) :
    AbiCallOk onExit entry ctx (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut) flavor :=
  AbiCallOk.conseq
    (spec := stateAbiSpec stackNeed
      (fun rb => preP rb ∧ RWRegionsDisjoint (rwIn rb) ∧
        RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)))
      roOf rwIn retFn rwOut)
    (Nat.le_refl _)
    (fun rb => statePre_with_disjoint (preP rb) (rwIn rb) (roOf rb))
    (fun _ _ => Entails.rfl)
    hok

/-- Discharge `RWRegionsDisjoint` and `RWRODisjoint` preconditions from a `stateVoidAbiSpec`
    judgment automatically using spatial separation `∗`. -/
theorem stateVoidSpec_with_disjoint
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed
        (fun rb => preP rb ∧ RWRegionsDisjoint (rwIn rb) ∧
          RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)))
        roOf rwIn rwOut) flavor) :
    AbiCallOk onExit entry ctx (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut) flavor :=
  AbiCallOk.conseq
    (spec := stateVoidAbiSpec stackNeed
      (fun rb => preP rb ∧ RWRegionsDisjoint (rwIn rb) ∧
        RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)))
      roOf rwIn rwOut)
    (Nat.le_refl _)
    (fun rb => statePre_with_disjoint (preP rb) (rwIn rb) (roOf rb))
    (fun _ _ => Entails.rfl)
    hok

/-- Discharge `RWRegionsDisjoint` and `RWRODisjoint` preconditions from a `statePairRelAbiSpec`
    judgment automatically using spatial separation `∗`. -/
theorem statePairRelSpec_with_disjoint
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed
        (fun rb => preP rb ∧ RWRegionsDisjoint (rwIn rb) ∧
          RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)))
        roOf rwIn retRel rwOut) flavor) :
    AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut) flavor :=
  AbiCallOk.conseq
    (spec := statePairRelAbiSpec stackNeed
      (fun rb => preP rb ∧ RWRegionsDisjoint (rwIn rb) ∧
        RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)))
      roOf rwIn retRel rwOut)
    (Nat.le_refl _)
    (fun rb => statePre_with_disjoint (preP rb) (rwIn rb) (roOf rb))
    (fun _ _ => Entails.rfl)
    hok

/-- Prove `IRFnOk` for any `argCount ≤ 8` state-passing function (`retCount = 1`) from
    `evalStateFuel`, automatically extracting `RWRegionsDisjoint (rwIn rb)` and
    `RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb))` (including canonical VA bounds) from
    `rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)`. -/
theorem irFnOk_of_evalStateFuel_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb)) :
    IRFnOk fn callees
      (abiCallSpec argCount 1 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound_disjoint (fun hdRW hdRO => by
        rw [hargs]
        exact heval rb hpre hdRW hdRO)
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ⌜retFn rb = retFn (regsOfArgs args)⌝ ∗
          rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left rfl Entails.rfl)

/-- Prove `IRFnOk` for any `argCount ≤ 8` void (`retCount = 0`) state-passing function from
    `evalStateFuel`, automatically extracting `RWRegionsDisjoint` and `RWRODisjoint`. -/
theorem irFnOk_of_evalStateFuel_void_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([], rwOut rb)) :
    IRFnOk fn callees
      (abiCallSpec argCount 0 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateVoidAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound_disjoint (fun hdRW hdRO => by
        rw [hargs]
        exact heval rb hpre hdRW hdRO)
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      sep_perm

/-- Prove `IRFnOk` for any `argCount ≤ 8` relational 2-register (`x0`, `x1`) state-passing
    function from `evalStateFuel`, automatically extracting `RWRegionsDisjoint` and
    `RWRODisjoint` before invoking `heval`. -/
theorem irFnOk_of_evalStateFuel_pairRel_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ r0 r1 : BitVec 64,
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rwOut rb) ∧
        retRel rb r0 r1) :
    IRFnOk fn callees
      (abiCallSpec argCount 2
        (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, statePairRelAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq
        (P' := ⌜RWRegionsDisjoint (rwIn rb) ∧
            RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb))⌝ ∗
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp))
        (Entails.trans (rwRegionsOwn_regionsOwn_extract_disjoint (rwIn rb) (roOf rb))
          (by sep_perm)) ?_
      refine IRReaches.pure_left fun ⟨hdRW, hdRO⟩ => ?_
      rcases heval rb hpre hdRW hdRO with ⟨r0, r1, hev, hrel⟩
      rw [← hargs] at hev
      apply evalStateFuel_sound hev
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ⌜retRel (regsOfArgs args) r0 r1⌝ ∗
          rwRegionsOwn (rwOut (regsOfArgs args)) ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left hrel Entails.rfl)

/-- Prove `IRFnOk` for any `argCount ≤ 8` `x8`-`sret` void (`retCount = 0`) state-passing
    function from `evalStateFuel`, automatically extracting `RWRegionsDisjoint` and
    `RWRODisjoint`. -/
theorem irFnOk_of_evalStateFuel_sret_void_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop} {roOf : MachineRegs → List SepRegion}
    {rwIn rwOut : MachineRegs → List RWRegion} {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide) (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgValsSret rb argCount) (rwIn rb) = some ([], rwOut rb)) :
    IRFnOk fn callees
      (abiCallSpecSret argCount 0 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateVoidAbiSpec]
      rcases packArgsSret_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound_disjoint (fun hdRW hdRO => by
        rw [hargs]
        exact heval rb hpre hdRW hdRO)
      change rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ emp ⊢
        rwRegionsOwn (rwOut (regsOfArgsSret args)) ∗ regionsOwn (roOf (regsOfArgsSret args))
      rw [hregs]
      sep_perm

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for state-passing (`retCount = 1`)
    functions via `evalStateFuel_sound_disjoint`, automatically handing `RWRegionsDisjoint`
    and `RWRODisjoint` (with canonical VA bounds) directly into `heval`. -/
theorem liftFnAtom_state_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retFn rwOut)
    argCount 1
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_disjoint harg hnoAllocas heval)

/-- Acyclic `extractState` counterpart of `liftFnAtom_state_sound_disjoint`. -/
theorem liftFnAtom_extractState_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (readCallArgVals rb argCount) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) flavor := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_sound_disjoint atom m hints fn argCount preP roOf rwIn retFn rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre hdRW hdRO => by
      have h := heval rb hpre hdRW hdRO
      unfold evalState at h
      rwa [hfn] at h)
    harg hnoA

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for void (`retCount = 0`) state-passing
    functions via `evalStateFuel_sound_disjoint`. -/
theorem liftFnAtom_state_void_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn rwOut)
    argCount 0
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_void_disjoint harg hnoAllocas heval)

/-- Acyclic `extractState` counterpart of `liftFnAtom_state_void_sound_disjoint`. -/
theorem liftFnAtom_extractState_void_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (readCallArgVals rb argCount) (rwIn rb) =
        some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) flavor := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_void_sound_disjoint atom m hints fn argCount preP roOf rwIn rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre hdRW hdRO => by
      have h := heval rb hpre hdRW hdRO
      unfold evalState at h
      rwa [hfn] at h)
    harg hnoA

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for relational 2-register (`x0`, `x1`)
    state-passing functions with automatic disjointness extraction. -/
theorem liftFnAtom_state_pairRel_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (honly : OnlyArgsRets argCount 2
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ r0 r1 : BitVec 64,
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rwOut rb) ∧
        retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut) flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retRel rwOut)
    argCount 2
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_pairRel_disjoint harg hnoAllocas heval)
    hret

/-- Acyclic `extractState` counterpart of `liftFnAtom_state_pairRel_sound_disjoint`. -/
theorem liftFnAtom_extractState_pairRel_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRets argCount 2
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ r0 r1 : BitVec 64,
        evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rwOut rb) ∧
        retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut) flavor := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_pairRel_sound_disjoint atom m hints fn argCount preP roOf rwIn retRel rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre hdRW hdRO => by
      rcases heval rb hpre hdRW hdRO with ⟨r0, r1, h, hrel⟩
      unfold evalState at h
      rw [hfn] at h
      exact ⟨r0, r1, h, hrel⟩)
    harg hnoA hret

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for `x8`-`sret` void (`retCount = 0`)
    state-passing functions via `evalStateFuel_sound_disjoint`. -/
theorem liftFnAtom_state_sret_void_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop) (roOf : MachineRegs → List SepRegion)
    (rwIn rwOut : MachineRegs → List RWRegion) (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (fuelOf rb) fn.entry (readCallArgValsSret rb argCount) (rwIn rb) = some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide) (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut)
      flavor :=
  liftFnAtom_abi_sret_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut)
    argCount 0 hctx hdec hall64 hentryBin hlocs hrets rfl honly calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_sret_void_disjoint harg hnoAllocas heval)

/-- Acyclic `extractState` counterpart of `liftFnAtom_state_sret_void_sound_disjoint`. -/
theorem liftFnAtom_extractState_sret_void_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop) (roOf : MachineRegs → List SepRegion)
    (rwIn rwOut : MachineRegs → List RWRegion)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl) (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true) (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount) (hrets : hints.retRegs = abiRetRegs 0)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
        (readCallArgValsSret rb argCount) (rwIn rb) = some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP roOf rwIn rwOut)
      flavor := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_sret_void_sound_disjoint atom m hints fn argCount preP roOf rwIn rwOut
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre hdRW hdRO => by
      have h := heval rb hpre hdRW hdRO
      unfold evalState at h
      rwa [hfn] at h)
    harg hnoA

/-- One-stop soundness wrapper for state-passing (`retCount = 1`) functions with a head RO buffer
    `(roBase rb, roDq rb, roBs rb) :: roRest rb`: automatically threads `RWRegionsDisjoint`,
    `RWRODisjoint`, canonical `USER_VA_LIMIT` bounds for both the head RO buffer and every RW
    region, and the head-RO `readStateMem` read equation directly into `heval`. -/
theorem liftFnAtom_state_sound_ro_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roBase : MachineRegs → BitVec 64)
    (roDq : MachineRegs → Dfrac)
    (roBs : MachineRegs → List (BitVec 8))
    (roRest : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP (fun rb => (roBase rb, roDq rb, roBs rb) :: roRest rb) rwIn retFn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) ((roBase rb, roBs rb) :: sepRegionsToMem (roRest rb)) →
      (0 < (roBs rb).length → (roBase rb).toNat + (roBs rb).length ≤ USER_VA_LIMIT) →
      (∀ r ∈ rwIn rb, 0 < r.2.length → r.1.toNat + r.2.length ≤ USER_VA_LIMIT) →
      (∀ (addr : BitVec 64) (w : MemWidth),
        (addr - roBase rb).toNat + w.bytes ≤ (roBs rb).length →
        readStateMem ((roBase rb, roBs rb) :: sepRegionsToMem (roRest rb)) (rwIn rb) addr w =
          some (Carbon.Pure.readSlice (roBs rb) (addr - roBase rb).toNat w.bytes)) →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs)
        ((roBase rb, roBs rb) :: sepRegionsToMem (roRest rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP (fun rb => (roBase rb, roDq rb, roBs rb) :: roRest rb) rwIn retFn rwOut) flavor :=
  liftFnAtom_state_sound_disjoint atom m hints fn argCount preP
    (fun rb => (roBase rb, roDq rb, roBs rb) :: roRest rb) rwIn retFn rwOut fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre hdRW hdRO =>
      heval rb hpre hdRW hdRO
        (fun hpos => hdRO.ro_va_bound (List.Mem.head _) hpos)
        (fun _ hr hpos => hdRW.va_bound hr hpos)
        (fun _ _ hbnd => readStateMem_ro_of_rwRODisjoint hdRO hbnd))
    harg hnoAllocas

/-- One-stop soundness wrapper for void (`retCount = 0`) state-passing functions with a head RO
    buffer `(roBase rb, roDq rb, roBs rb) :: roRest rb`: automatically threads `RWRegionsDisjoint`,
    `RWRODisjoint`, canonical VA bounds, and the head-RO `readStateMem` read equation into `heval`. -/
theorem liftFnAtom_state_void_sound_ro_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roBase : MachineRegs → BitVec 64)
    (roDq : MachineRegs → Dfrac)
    (roBs : MachineRegs → List (BitVec 8))
    (roRest : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP (fun rb => (roBase rb, roDq rb, roBs rb) :: roRest rb) rwIn rwOut))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) ((roBase rb, roBs rb) :: sepRegionsToMem (roRest rb)) →
      (0 < (roBs rb).length → (roBase rb).toNat + (roBs rb).length ≤ USER_VA_LIMIT) →
      (∀ r ∈ rwIn rb, 0 < r.2.length → r.1.toNat + r.2.length ≤ USER_VA_LIMIT) →
      (∀ (addr : BitVec 64) (w : MemWidth),
        (addr - roBase rb).toNat + w.bytes ≤ (roBs rb).length →
        readStateMem ((roBase rb, roBs rb) :: sepRegionsToMem (roRest rb)) (rwIn rb) addr w =
          some (Carbon.Pure.readSlice (roBs rb) (addr - roBase rb).toNat w.bytes)) →
      evalStateFuel fn (symAddrOfSigs pl m.symSigs)
        ((roBase rb, roBs rb) :: sepRegionsToMem (roRest rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
        some ([], rwOut rb))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP (fun rb => (roBase rb, roDq rb, roBs rb) :: roRest rb) rwIn rwOut) flavor :=
  liftFnAtom_state_void_sound_disjoint atom m hints fn argCount preP
    (fun rb => (roBase rb, roDq rb, roBs rb) :: roRest rb) rwIn rwOut fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre hdRW hdRO =>
      heval rb hpre hdRW hdRO
        (fun hpos => hdRO.ro_va_bound (List.Mem.head _) hpos)
        (fun _ hr hpos => hdRW.va_bound hr hpos)
        (fun _ _ hbnd => readStateMem_ro_of_rwRODisjoint hdRO hbnd))
    harg hnoAllocas

/-! ## Register-Dependent Frame Consequence Wrappers -/

private theorem abiCallOk_frame_dep'
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {spec : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx
      { stackNeed := spec.stackNeed
        pre := fun rb => spec.pre rb ∗ F rb
        post := fun rb rb' => spec.post rb rb' ∗ F rb }
      flavor := by
  rw [AbiCallOk.def_iff]
  intro rb cap hsp hcap
  exact (AbiCallOk.def_iff.mp (AbiCallOk.frame (F rb) hok)) rb cap hsp hcap

/-- Transfer a `stateAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence
    while carrying a register-dependent frame `F rb` (such as untouched struct fields at
    `rb.x0`) unchanged across the call. -/
theorem abiCallOk_of_state_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜rb'.x0 = retFn rb⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢
        target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq
    (spec := { stackNeed := stackNeed
               pre := fun rb => (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [stateAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [stateAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-- Context-aware register-dependent frame + consequence transfer for `stateAbiSpec`. -/
theorem abiCallOk_of_state_spec_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb,
      ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜rb'.x0 = retFn rb⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢
        target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx
    (spec := { stackNeed := stackNeed
               pre := fun rb => (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [stateAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [stateAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-- Register-dependent frame + consequence transfer for `stateVoidAbiSpec`. -/
theorem abiCallOk_of_stateVoid_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq
    (spec := { stackNeed := stackNeed
               pre := fun rb => (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [stateVoidAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [stateVoidAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-- Context-aware register-dependent frame + consequence transfer for `stateVoidAbiSpec`. -/
theorem abiCallOk_of_stateVoid_spec_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb,
      ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx
    (spec := { stackNeed := stackNeed
               pre := fun rb => (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [stateVoidAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [stateVoidAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-- Register-dependent frame + consequence transfer for `statePairRelAbiSpec`. -/
theorem abiCallOk_of_statePairRel_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢
        target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [statePairRelAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [statePairRelAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-- Context-aware register-dependent frame + consequence transfer for `statePairRelAbiSpec`. -/
theorem abiCallOk_of_statePairRel_spec_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb,
      ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢
        target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [statePairRelAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [statePairRelAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-- Register-dependent frame + `bupd` consequence transfer for `statePairRelAbiSpec`. -/
theorem abiCallOk_of_statePairRel_spec_conseq_frame_bupd
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢
        |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_bupd
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [statePairRelAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [statePairRelAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-- Context-aware register-dependent frame + `bupd` consequence transfer for `statePairRelAbiSpec`. -/
theorem abiCallOk_of_statePairRel_spec_conseq_frame_bupd_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb,
      ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ∗ F rb ⊢
        |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_bupd_ctx
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).pre rb ∗ F rb
               post := fun rb rb' =>
                 (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [statePairRelAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [statePairRelAbiSpec]; sep_perm) (hpost rb rb'))
    (abiCallOk_frame_dep' F hok)

/-! ## Relational Post-State (`rw'`) Bridges (`stateRelAbiSpec`, `stateVoidRelAbiSpec`, `statePairPostRelAbiSpec`) -/

/-- Prove `IRFnOk` for any `argCount ≤ 8` 1-register (`x0`) relational post-state function from
    `evalStateFuel`, automatically extracting `RWRegionsDisjoint` and `RWRODisjoint`. -/
theorem irFnOk_of_evalStateFuel_rel_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → List RWRegion → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ (r0 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0], rw') ∧
        postRel rb r0 rw') :
    IRFnOk fn callees
      (abiCallSpec argCount 1 (stateRelAbiSpec stackNeed preP roOf rwIn postRel)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateRelAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq
        (P' := ⌜RWRegionsDisjoint (rwIn rb) ∧
            RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb))⌝ ∗
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp))
        (Entails.trans (rwRegionsOwn_regionsOwn_extract_disjoint (rwIn rb) (roOf rb))
          (by sep_perm)) ?_
      refine IRReaches.pure_left fun ⟨hdRW, hdRO⟩ => ?_
      rcases heval rb hpre hdRW hdRO with ⟨r0, rw', hev, hrel⟩
      rw [← hargs] at hev
      apply evalStateFuel_sound hev
      change rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ∃ₛ rw'', ⌜postRel (regsOfArgs args) r0 rw''⌝ ∗
          rwRegionsOwn rw'' ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm)
        (Entails.trans (pure_sepConj_intro_left hrel Entails.rfl)
          (sepExists_intro (fun rw'' => ⌜postRel rb r0 rw''⌝ ∗
            rwRegionsOwn rw'' ∗ regionsOwn (roOf rb)) rw'))

/-- Prove `IRFnOk` for any `argCount ≤ 8` 1-register (`x0`) relational post-state function from
    `evalStateFuel`. -/
theorem irFnOk_of_evalStateFuel_rel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → List RWRegion → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ (r0 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0], rw') ∧
        postRel rb r0 rw') :
    IRFnOk fn callees
      (abiCallSpec argCount 1 (stateRelAbiSpec stackNeed preP roOf rwIn postRel)) :=
  irFnOk_of_evalStateFuel_rel_disjoint harg hnoAllocas (fun rb hpre _ _ => heval rb hpre)

/-- Prove `IRFnOk` for any `argCount ≤ 8` void (`retCount = 0`) relational post-state function
    from `evalStateFuel`, automatically extracting `RWRegionsDisjoint` and `RWRODisjoint`. -/
theorem irFnOk_of_evalStateFuel_voidRel_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → List RWRegion → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ rw' : List RWRegion,
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([], rw') ∧
        postRel rb rw') :
    IRFnOk fn callees
      (abiCallSpec argCount 0 (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateVoidRelAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq
        (P' := ⌜RWRegionsDisjoint (rwIn rb) ∧
            RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb))⌝ ∗
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp))
        (Entails.trans (rwRegionsOwn_regionsOwn_extract_disjoint (rwIn rb) (roOf rb))
          (by sep_perm)) ?_
      refine IRReaches.pure_left fun ⟨hdRW, hdRO⟩ => ?_
      rcases heval rb hpre hdRW hdRO with ⟨rw', hev, hrel⟩
      rw [← hargs] at hev
      apply evalStateFuel_sound hev
      change rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ∃ₛ rw'', ⌜postRel (regsOfArgs args) rw''⌝ ∗
          rwRegionsOwn rw'' ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm)
        (Entails.trans (pure_sepConj_intro_left hrel Entails.rfl)
          (sepExists_intro (fun rw'' => ⌜postRel rb rw''⌝ ∗
            rwRegionsOwn rw'' ∗ regionsOwn (roOf rb)) rw'))

/-- Prove `IRFnOk` for any `argCount ≤ 8` void (`retCount = 0`) relational post-state function
    from `evalStateFuel`. -/
theorem irFnOk_of_evalStateFuel_voidRel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → List RWRegion → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ rw' : List RWRegion,
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([], rw') ∧
        postRel rb rw') :
    IRFnOk fn callees
      (abiCallSpec argCount 0 (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel)) :=
  irFnOk_of_evalStateFuel_voidRel_disjoint harg hnoAllocas (fun rb hpre _ _ => heval rb hpre)

/-- Prove `IRFnOk` for any `argCount ≤ 8` 2-register (`x0`, `x1`) relational post-state function
    from `evalStateFuel`, automatically extracting `RWRegionsDisjoint` and `RWRODisjoint`. -/
theorem irFnOk_of_evalStateFuel_pairPostRel_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ (r0 r1 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rw') ∧
        postRel rb r0 r1 rw') :
    IRFnOk fn callees
      (abiCallSpec argCount 2
        (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, statePairPostRelAbiSpec]
      rcases packArgsAux_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      refine IRReaches.conseq
        (P' := ⌜RWRegionsDisjoint (rwIn rb) ∧
            RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb))⌝ ∗
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp))
        (Entails.trans (rwRegionsOwn_regionsOwn_extract_disjoint (rwIn rb) (roOf rb))
          (by sep_perm)) ?_
      refine IRReaches.pure_left fun ⟨hdRW, hdRO⟩ => ?_
      rcases heval rb hpre hdRW hdRO with ⟨r0, r1, rw', hev, hrel⟩
      rw [← hargs] at hev
      apply evalStateFuel_sound hev
      change rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ emp ⊢
        ∃ₛ rw'', ⌜postRel (regsOfArgs args) r0 r1 rw''⌝ ∗
          rwRegionsOwn rw'' ∗ regionsOwn (roOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm)
        (Entails.trans (pure_sepConj_intro_left hrel Entails.rfl)
          (sepExists_intro (fun rw'' => ⌜postRel rb r0 r1 rw''⌝ ∗
            rwRegionsOwn rw'' ∗ regionsOwn (roOf rb)) rw'))

/-- Prove `IRFnOk` for any `argCount ≤ 8` 2-register (`x0`, `x1`) relational post-state function
    from `evalStateFuel`. -/
theorem irFnOk_of_evalStateFuel_pairPostRel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ (r0 r1 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rw') ∧
        postRel rb r0 r1 rw') :
    IRFnOk fn callees
      (abiCallSpec argCount 2
        (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel)) :=
  irFnOk_of_evalStateFuel_pairPostRel_disjoint harg hnoAllocas (fun rb hpre _ _ => heval rb hpre)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for 1-register (`x0`) relational
    post-state functions (`stateRelAbiSpec`) with automatic disjointness extraction. -/
theorem liftFnAtom_state_rel_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → BitVec 64 → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ (r0 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0], rw') ∧
        postRel rb r0 rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn postRel)
    argCount 1
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_rel_disjoint harg hnoAllocas heval)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for 1-register (`x0`) relational
    post-state functions (`stateRelAbiSpec`). -/
theorem liftFnAtom_state_rel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → BitVec 64 → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ (r0 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0], rw') ∧
        postRel rb r0 rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_state_rel_sound_disjoint atom m hints fn argCount preP roOf rwIn postRel fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly (fun rb hpre _ _ => heval rb hpre) harg hnoAllocas

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for void (`retCount = 0`) relational
    post-state functions (`stateVoidRelAbiSpec`) with automatic disjointness extraction. -/
theorem liftFnAtom_state_voidRel_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRets argCount 0
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ rw' : List RWRegion,
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([], rw') ∧
        postRel rb rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn postRel)
    argCount 0
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_voidRel_disjoint harg hnoAllocas heval)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for void (`retCount = 0`) relational
    post-state functions (`stateVoidRelAbiSpec`). -/
theorem liftFnAtom_state_voidRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRets argCount 0
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ rw' : List RWRegion,
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([], rw') ∧
        postRel rb rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_state_voidRel_sound_disjoint atom m hints fn argCount preP roOf rwIn postRel fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly (fun rb hpre _ _ => heval rb hpre) harg hnoAllocas

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for 2-register (`x0`, `x1`) relational
    post-state functions (`statePairPostRelAbiSpec`) with automatic disjointness extraction. -/
theorem liftFnAtom_state_pairPostRel_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (honly : OnlyArgsRets argCount 2
      (statePairPostRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ (r0 r1 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rw') ∧
        postRel rb r0 r1 rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairPostRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (statePairPostRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn postRel)
    argCount 2
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_pairPostRel_disjoint harg hnoAllocas heval)
    hret

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for 2-register (`x0`, `x1`) relational
    post-state functions (`statePairPostRelAbiSpec`). -/
theorem liftFnAtom_state_pairPostRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (honly : OnlyArgsRets argCount 2
      (statePairPostRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ (r0 r1 : BitVec 64) (rw' : List RWRegion),
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rw') ∧
        postRel rb r0 r1 rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairPostRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_state_pairPostRel_sound_disjoint atom m hints fn argCount preP roOf rwIn postRel
    fuelOf hctx hdec hall64 hentryBin hlocs hrets honly (fun rb hpre _ _ => heval rb hpre)
    harg hnoAllocas hret

/-- Acyclic `extractState` counterpart of `liftFnAtom_state_pairPostRel_sound_disjoint`. -/
theorem liftFnAtom_extractState_pairPostRel_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRets argCount 2
      (statePairPostRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ (r0 r1 : BitVec 64) (rw' : List RWRegion),
        evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (readCallArgVals rb argCount) (rwIn rb) =
          some ([.i64 r0, .i64 r1], rw') ∧
        postRel rb r0 r1 rw')
    (harg : argCount ≤ 8 := by decide)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairPostRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_pairPostRel_sound_disjoint atom m hints fn argCount preP roOf rwIn postRel
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre hdRW hdRO => by
      rcases heval rb hpre hdRW hdRO with ⟨r0, r1, rw', h, hrel⟩
      unfold evalState at h
      rw [hfn] at h
      exact ⟨r0, r1, rw', h, hrel⟩)
    harg hnoA hret

/-- Consequence transfer for `stateRelAbiSpec`, eliminating `∃ₛ rw'` and `⌜postRel rb rb'.x0 rw'⌝`
    before handing `rw'` to the caller's postcondition proof. -/
theorem abiCallOk_of_stateRel_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq hneed hpre
    (fun rb rb' => by
      dsimp only [stateRelAbiSpec]
      exact sepExists_elim fun rw' => pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    hok

/-- Context-aware consequence transfer for `stateRelAbiSpec`. -/
theorem abiCallOk_of_stateRel_spec_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx hneed hpre
    (fun rb rb' => by
      dsimp only [stateRelAbiSpec]
      exact sepExists_elim fun rw' => pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    hok

/-- Register-dependent frame + consequence transfer for `stateRelAbiSpec`. -/
theorem abiCallOk_of_stateRel_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq
    (spec := { stackNeed := stackNeed
               pre := fun rb => (stateRelAbiSpec stackNeed preP roOf rwIn postRel).pre rb ∗ F rb
               post := fun rb rb' =>
                 (stateRelAbiSpec stackNeed preP roOf rwIn postRel).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [stateRelAbiSpec]; sep_perm))
    (fun rb rb' => by
      dsimp only [stateRelAbiSpec]
      rw [sepExists_sepConj_left]
      refine sepExists_elim fun rw' => ?_
      refine Entails.trans (by sep_perm) ?_
      exact pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    (abiCallOk_frame_dep' F hok)

/-- Context-aware register-dependent frame + consequence transfer for `stateRelAbiSpec`. -/
theorem abiCallOk_of_stateRel_spec_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb,
      ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx
    (spec := { stackNeed := stackNeed
               pre := fun rb => (stateRelAbiSpec stackNeed preP roOf rwIn postRel).pre rb ∗ F rb
               post := fun rb rb' =>
                 (stateRelAbiSpec stackNeed preP roOf rwIn postRel).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [stateRelAbiSpec]; sep_perm))
    (fun rb rb' => by
      dsimp only [stateRelAbiSpec]
      rw [sepExists_sepConj_left]
      refine sepExists_elim fun rw' => ?_
      refine Entails.trans (by sep_perm) ?_
      exact pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    (abiCallOk_frame_dep' F hok)

/-- Consequence transfer for `stateVoidRelAbiSpec`. -/
theorem abiCallOk_of_stateVoidRel_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb' rw', postRel rb rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq hneed hpre
    (fun rb rb' => by
      dsimp only [stateVoidRelAbiSpec]
      exact sepExists_elim fun rw' => pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    hok

/-- Register-dependent frame + consequence transfer for `stateVoidRelAbiSpec`. -/
theorem abiCallOk_of_stateVoidRel_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb' rw', postRel rb rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel).pre rb ∗ F rb
               post := fun rb rb' =>
                 (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [stateVoidRelAbiSpec]; sep_perm))
    (fun rb rb' => by
      dsimp only [stateVoidRelAbiSpec]
      rw [sepExists_sepConj_left]
      refine sepExists_elim fun rw' => ?_
      refine Entails.trans (by sep_perm) ?_
      exact pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    (abiCallOk_frame_dep' F hok)

/-- Consequence transfer for `statePairPostRelAbiSpec`, eliminating `∃ₛ rw'` and
    `⌜postRel rb rb'.x0 rb'.x1 rw'⌝` before handing `rw'` to the caller's postcondition proof. -/
theorem abiCallOk_of_statePairPostRel_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rb'.x1 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq hneed hpre
    (fun rb rb' => by
      dsimp only [statePairPostRelAbiSpec]
      exact sepExists_elim fun rw' => pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    hok

/-- Context-aware consequence transfer for `statePairPostRelAbiSpec`. -/
theorem abiCallOk_of_statePairPostRel_spec_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rb'.x1 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx hneed hpre
    (fun rb rb' => by
      dsimp only [statePairPostRelAbiSpec]
      exact sepExists_elim fun rw' => pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    hok

/-- Register-dependent frame + consequence transfer for `statePairPostRelAbiSpec`. -/
theorem abiCallOk_of_statePairPostRel_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rb'.x1 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel).pre rb ∗ F rb
               post := fun rb rb' =>
                 (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [statePairPostRelAbiSpec]; sep_perm))
    (fun rb rb' => by
      dsimp only [statePairPostRelAbiSpec]
      rw [sepExists_sepConj_left]
      refine sepExists_elim fun rw' => ?_
      refine Entails.trans (by sep_perm) ?_
      exact pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    (abiCallOk_frame_dep' F hok)

/-- Context-aware register-dependent frame + consequence transfer for `statePairPostRelAbiSpec`. -/
theorem abiCallOk_of_statePairPostRel_spec_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb,
      ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rb'.x1 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel).pre rb ∗ F rb
               post := fun rb rb' =>
                 (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [statePairPostRelAbiSpec]; sep_perm))
    (fun rb rb' => by
      dsimp only [statePairPostRelAbiSpec]
      rw [sepExists_sepConj_left]
      refine sepExists_elim fun rw' => ?_
      refine Entails.trans (by sep_perm) ?_
      exact pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    (abiCallOk_frame_dep' F hok)

/-- `bupd` consequence transfer for `statePairPostRelAbiSpec`. -/
theorem abiCallOk_of_statePairPostRel_spec_conseq_bupd
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb))
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rb'.x1 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ⊢ |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_bupd hneed hpre
    (fun rb rb' => by
      dsimp only [statePairPostRelAbiSpec]
      exact sepExists_elim fun rw' => pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    hok

/-- Register-dependent frame + `bupd` consequence transfer for `statePairPostRelAbiSpec`. -/
theorem abiCallOk_of_statePairPostRel_spec_conseq_frame_bupd
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → BitVec 64 → BitVec 64 → List RWRegion → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ F rb)
    (hpost : ∀ rb rb' rw', postRel rb rb'.x0 rb'.x1 rw' →
      rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ F rb ⊢ |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx
      (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_bupd
    (spec := { stackNeed := stackNeed
               pre := fun rb =>
                 (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel).pre rb ∗ F rb
               post := fun rb rb' =>
                 (statePairPostRelAbiSpec stackNeed preP roOf rwIn postRel).post rb rb' ∗ F rb })
    hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [statePairPostRelAbiSpec]; sep_perm))
    (fun rb rb' => by
      dsimp only [statePairPostRelAbiSpec]
      rw [sepExists_sepConj_left]
      refine sepExists_elim fun rw' => ?_
      refine Entails.trans (by sep_perm) ?_
      exact pure_sepConj_elim_left fun hrel => hpost rb rb' rw' hrel)
    (abiCallOk_frame_dep' F hok)

/-! ## Relational `x8`-`sret` Void Soundness (`liftFnAtom_state_sret_void_rel_sound`) -/

/-- `IRFnOk` soundness for `x8`-`sret` void (`retCount = 0`) relational post-state functions
    (`stateVoidRelAbiSpec`), automatically extracting `RWRegionsDisjoint` and `RWRODisjoint`. -/
theorem irFnOk_of_evalStateFuel_sret_voidRel_disjoint
    {fn : IRFn} {callees : CalleeEnv} {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {postRel : MachineRegs → List RWRegion → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8)
    (hnoAllocas : fn.allocas = [])
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ rw' : List RWRegion,
        evalStateFuel fn callees.symAddr (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgValsSret rb argCount) (rwIn rb) =
          some ([], rw') ∧
        postRel rb rw') :
    IRFnOk fn callees
      (abiCallSpecSret argCount 0 (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      dsimp only [Option.elim]
      exact IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, stateVoidRelAbiSpec]
      rcases packArgsSret_readCallArgVals' harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.conseq (statePre_with_disjoint (preP rb) (rwIn rb) (roOf rb)) ?_
      refine IRReaches.pure_left fun ⟨hpre, hdRW, hdRO⟩ => ?_
      obtain ⟨rw', hev, hrel⟩ := heval rb hpre hdRW hdRO
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp)
        (by sep_perm) ?_
      apply evalStateFuel_sound hev
      change rwRegionsOwn rw' ∗ regionsOwn (roOf rb) ∗ emp ⊢
        (stateVoidRelAbiSpec stackNeed preP roOf rwIn postRel).post (regsOfArgsSret args) {}
      rw [hregs]
      dsimp only [stateVoidRelAbiSpec]
      refine Entails.trans ?_ (sepExists_intro _ rw')
      exact pure_sepConj_intro_left hrel (by sep_perm)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for `x8`-`sret` void (`retCount = 0`)
    relational post-state functions (`stateVoidRelAbiSpec`) with automatic disjointness extraction. -/
theorem liftFnAtom_state_sret_void_rel_sound_disjoint
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      ∃ rw' : List RWRegion,
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgValsSret rb argCount) (rwIn rb) =
          some ([], rw') ∧
        postRel rb rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_abi_sret_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn postRel)
    argCount 0
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalStateFuel_sret_voidRel_disjoint harg hnoAllocas heval)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for `x8`-`sret` void (`retCount = 0`)
    relational post-state functions (`stateVoidRelAbiSpec`) — useful when error branches write
    different bytes weakened to `ptsToUninit` via `abiCallOk_of_stateVoidRel_spec_conseq_bupd`. -/
theorem liftFnAtom_state_sret_void_rel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → List RWRegion → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ rw' : List RWRegion,
        evalStateFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (fuelOf rb) fn.entry (readCallArgValsSret rb argCount) (rwIn rb) =
          some ([], rw') ∧
        postRel rb rw')
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor :=
  liftFnAtom_state_sret_void_rel_sound_disjoint atom m hints fn argCount preP roOf rwIn postRel
    fuelOf hctx hdec hall64 hentryBin hlocs hrets honly (fun rb hpre _ _ => heval rb hpre)
    harg hnoAllocas

/-- Acyclic `extractState` counterpart of `liftFnAtom_state_sret_void_rel_sound`. -/
theorem liftFnAtom_extractState_sret_void_rel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : StateProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (postRel : MachineRegs → List RWRegion → Prop)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (hextract : extractState fn = some p)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ rw' : List RWRegion,
        evalState p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (roOf rb))
          (readCallArgValsSret rb argCount) (rwIn rb) = some ([], rw') ∧
        postRel rb rw')
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn postRel) flavor := by
  have hfn := extractState_fn hextract
  have hnoA := extractState_noAllocas hextract
  exact liftFnAtom_state_sret_void_rel_sound atom m hints fn argCount preP roOf rwIn postRel
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by
      obtain ⟨rw', hev, hrel⟩ := heval rb hpre
      unfold evalState at hev
      rw [hfn] at hev
      exact ⟨rw', hev, hrel⟩)
    harg hnoA

end VDec.Extract
