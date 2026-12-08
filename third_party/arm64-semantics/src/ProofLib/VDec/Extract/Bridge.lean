/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.Sound
public import ProofLib.VDec.Lift.AbiBridge
import ProofLib.Sep.Tactics

/-!
# `AbiSpec` & `AbiCallOk` Bridge for `VDec.Extract` (`VDec.Extract.Bridge`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Defines `pureAbiSpec` and `pureRegAbiSpec` directly as `Carbon.AbiSpec`s and
  composes `evalPureFuel_sound` / `extractPure_sound` with `VDec.Lift.liftFnAtom_abi_sound` to
  produce `Carbon.AbiCallOk` with zero manual IR proofs.
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift

/-- Read-only `AbiSpec` for a pure function reading `regsOf rb` and returning `retFn rb` in `x0`. -/
@[expose] def pureAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retFn : MachineRegs → BitVec 64) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ regionsOwn (regsOf rb)
  post := fun rb rb' => ⌜rb'.x0 = retFn rb⌝ ∗ regionsOwn (regsOf rb)

/-- Register-only `AbiSpec` (zero memory regions, avoiding `∗ emp` noise). -/
@[expose] def pureRegAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (retFn : MachineRegs → BitVec 64) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝
  post := fun rb rb' => ⌜rb'.x0 = retFn rb⌝

/-- Read-only relational `AbiSpec` for a 2-register (`x0`, `x1`) pure function reading
    `regsOf rb` and establishing `retRel rb rb'.x0 rb'.x1`. -/
@[expose] def purePairRelAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ regionsOwn (regsOf rb)
  post := fun rb rb' => ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ regionsOwn (regsOf rb)

private theorem packArgsAux_length :
    ∀ {n i : Nat} {rb0 rb : MachineRegs} {args : List Val},
      packArgsAux rb0 i n args = some rb → args.length = n
  | 0, _, _, _, [], _ => rfl
  | 0, _, _, _, _ :: _, h => by simp [packArgsAux] at h
  | _ + 1, _, _, _, [], h => by simp [packArgsAux] at h
  | _ + 1, _, _, _, .i64 _ :: _, h => by
      simp only [packArgsAux] at h
      simp [packArgsAux_length h]
  | _ + 1, _, _, _, .i32 _ :: _, h
  | _ + 1, _, _, _, .v128 _ :: _, h
  | _ + 1, _, _, _, .flags _ :: _, h => by simp [packArgsAux] at h

private theorem packArgsAux_nil_inv {rb0 rb : MachineRegs} {i : Nat} {args : List Val}
    (h : packArgsAux rb0 i 0 args = some rb) : args = [] ∧ rb0 = rb := by
  cases args with
  | nil => simp [packArgsAux] at h; exact ⟨rfl, h⟩
  | cons _ _ => simp [packArgsAux] at h

private theorem packArgsAux_cons_inv {rb0 rb : MachineRegs} {i n : Nat} {args : List Val}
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

private theorem packArgsAux_readCallArgVals {n : Nat} (hn : n ≤ 8)
    {args : List Val} {rb : MachineRegs}
    (hpack : packArgsAux {} 0 n args = some rb) :
    args = readCallArgVals rb n ∧ regsOfArgs args = rb := by
  have hlen : args.length = n := packArgsAux_length hpack
  have hregs : regsOfArgs args = rb := by
    rw [regsOfArgs_eq_packArgsAux, hlen, hpack]
    rfl
  refine ⟨?_, hregs⟩
  rcases n with _ | _ | _ | _ | _ | _ | _ | _ | _ | n
  · rcases packArgsAux_nil_inv hpack with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_nil_inv h0 with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_nil_inv h1 with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_nil_inv h2 with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_nil_inv h3 with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_nil_inv h4 with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_cons_inv h4 with ⟨a5, _, rfl, h5⟩
    rcases packArgsAux_nil_inv h5 with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_cons_inv h4 with ⟨a5, _, rfl, h5⟩
    rcases packArgsAux_cons_inv h5 with ⟨a6, _, rfl, h6⟩
    rcases packArgsAux_nil_inv h6 with ⟨rfl, rfl⟩; rfl
  · rcases packArgsAux_cons_inv hpack with ⟨a0, _, rfl, h0⟩
    rcases packArgsAux_cons_inv h0 with ⟨a1, _, rfl, h1⟩
    rcases packArgsAux_cons_inv h1 with ⟨a2, _, rfl, h2⟩
    rcases packArgsAux_cons_inv h2 with ⟨a3, _, rfl, h3⟩
    rcases packArgsAux_cons_inv h3 with ⟨a4, _, rfl, h4⟩
    rcases packArgsAux_cons_inv h4 with ⟨a5, _, rfl, h5⟩
    rcases packArgsAux_cons_inv h5 with ⟨a6, _, rfl, h6⟩
    rcases packArgsAux_cons_inv h6 with ⟨a7, _, rfl, h7⟩
    rcases packArgsAux_nil_inv h7 with ⟨rfl, rfl⟩; rfl
  · omega

/-- Drop `allocasUninit ab fn.allocas 0` from an `IRFnOk` goal (including its `tailPost` match)
    when `fn.allocas = []`. -/
theorem irReaches_of_noAllocas {fn : IRFn} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {post : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P : SepProp}
    (hno : fn.allocas = [])
    (h : IRReaches fn callees ab post bid args P) :
    IRReaches fn callees ab (fun rv => post rv ∗ allocasUninit ab fn.allocas 0) bid args
      (P ∗ allocasUninit ab fn.allocas 0)
      (tailPost := match fn.allocas with
        | [] => fun rv => post rv ∗ allocasUninit ab [] 0
        | _ => post) := by
  have h1 := irReaches_noAllocas hno h
  cases hno' : fn.allocas with
  | nil =>
      rw [hno'] at h1
      exact h1
  | cons _ _ =>
      rw [hno] at hno'
      cases hno'

/-- Prove `IRFnOk` for any `argCount ≤ 8` read-only function from `evalPureFuel`. -/
theorem irFnOk_of_evalPureFuel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retFn : MachineRegs → BitVec 64}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      evalPureFuel fn callees.symAddr (sepRegionsToMem (regsOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 (retFn rb)]) :
    IRFnOk fn callees (abiCallSpec argCount 1 (pureAbiSpec stackNeed preP regsOf retFn)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, pureAbiSpec]
      rcases packArgsAux_readCallArgVals harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      have hev := heval rb hpre
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := regionsOwn (regsOf rb) ∗ emp) (by sep_perm) ?_
      apply evalPureFuel_sound hev
      change regionsOwn (regsOf rb) ∗ emp ⊢
        ⌜retFn rb = retFn (regsOfArgs args)⌝ ∗ regionsOwn (regsOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (by
        rw [← sepConj_pure_swap]
        exact pure_sepConj_intro_right rfl Entails.rfl)

/-- Prove `IRFnOk` for any `argCount ≤ 8` register-only function from `evalPureFuel`. -/
theorem irFnOk_of_evalPureFuel_reg {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {retFn : MachineRegs → BitVec 64}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      evalPureFuel fn callees.symAddr []
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 (retFn rb)]) :
    IRFnOk fn callees (abiCallSpec argCount 1 (pureRegAbiSpec stackNeed preP retFn)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, pureRegAbiSpec]
      rcases packArgsAux_readCallArgVals harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.conseq (P' := ⌜preP rb⌝ ∗ emp) (by sep_perm) ?_
      refine IRReaches.pure_left fun hpre => ?_
      have hev := heval rb hpre
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := regionsOwn [] ∗ emp) (by dsimp only [regionsOwn]; sep_perm) ?_
      apply evalPureFuel_sound (regs := []) hev
      change emp ∗ emp ⊢ ⌜retFn rb = retFn (regsOfArgs args)⌝
      rw [hregs]
      exact Entails.trans (by sep_perm) (by
        have h : emp ⊢ emp ∗ ⌜retFn rb = retFn rb⌝ :=
          pure_sepConj_intro_right rfl Entails.rfl
        exact Entails.trans h (by sep_perm))

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for read-only functions via `evalPureFuel`
    (works for both acyclic DAGs and fuel-indexed loops). -/
theorem liftFnAtom_pure_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retFn : MachineRegs → BitVec 64)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalPureFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 (retFn rb)])
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn)
      flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn)
    argCount 1
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalPureFuel harg hnoAllocas heval)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for register-only functions via `evalPureFuel`. -/
theorem liftFnAtom_pure_reg_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (retFn : MachineRegs → BitVec 64)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (pureRegAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP retFn))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalPureFuel fn (symAddrOfSigs pl m.symSigs) []
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 (retFn rb)])
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureRegAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP retFn)
      flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (pureRegAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP retFn)
    argCount 1
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalPureFuel_reg harg hnoAllocas heval)

/-- Convenience wrapper for acyclic read-only functions certified by `extractPure`. -/
theorem liftFnAtom_extractPure_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : PureProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retFn : MachineRegs → BitVec 64)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (hextract : extractPure fn = some p)
    (honly : OnlyArgsRets argCount 1
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalPure p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb))
        (readCallArgVals rb argCount) = some [.i64 (retFn rb)])
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retFn)
      flavor := by
  have hfn := extractPure_fn hextract
  have hnoA := extractPure_allocas hextract
  exact liftFnAtom_pure_sound atom m hints fn argCount preP regsOf retFn (fun _ => p.maxFuel)
    hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by
      have h := heval rb hpre
      unfold evalPure at h
      rwa [hfn] at h)
    harg hnoA

/-- Convenience wrapper for acyclic register-only functions certified by `extractPure`. -/
theorem liftFnAtom_extractPure_reg_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : PureProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (retFn : MachineRegs → BitVec 64)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (hextract : extractPure fn = some p)
    (honly : OnlyArgsRets argCount 1
      (pureRegAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP retFn))
    (heval : ∀ rb : MachineRegs, preP rb →
      evalPure p (symAddrOfSigs pl m.symSigs) []
        (readCallArgVals rb argCount) = some [.i64 (retFn rb)])
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureRegAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP retFn)
      flavor := by
  have hfn := extractPure_fn hextract
  have hnoA := extractPure_allocas hextract
  exact liftFnAtom_pure_reg_sound atom m hints fn argCount preP retFn (fun _ => p.maxFuel)
    hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by
      have h := heval rb hpre
      unfold evalPure at h
      rwa [hfn] at h)
    harg hnoA

/-- Register-dependent frame rule for `AbiCallOk`: carries a caller-supplied frame `F rb`
    (which may depend on entry registers such as `rb.x0`) unchanged across the call. -/
theorem abiCallOk_frame_dep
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

/-- Register-dependent frame + consequence transfer for `AbiCallOk`. -/
theorem abiCallOk_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {spec target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ spec.pre rb ∗ F rb)
    (hpost : ∀ rb rb', spec.post rb rb' ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq
    (spec := { stackNeed := spec.stackNeed
               pre := fun rb => spec.pre rb ∗ F rb
               post := fun rb rb' => spec.post rb rb' ∗ F rb })
    hneed hpre hpost (abiCallOk_frame_dep F hok)

/-- Context-aware register-dependent frame + consequence transfer for `AbiCallOk`. -/
theorem abiCallOk_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ spec.pre rb ∗ F rb)
    (hpost : ∀ rb rb', spec.post rb rb' ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx
    (spec := { stackNeed := spec.stackNeed
               pre := fun rb => spec.pre rb ∗ F rb
               post := fun rb rb' => spec.post rb rb' ∗ F rb })
    hneed hpre hpost (abiCallOk_frame_dep F hok)

/-- Register-dependent frame + `bupd` consequence transfer for `AbiCallOk`. -/
theorem abiCallOk_conseq_frame_bupd
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {spec target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ spec.pre rb ∗ F rb)
    (hpost : ∀ rb rb', spec.post rb rb' ∗ F rb ⊢ |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_bupd
    (spec := { stackNeed := spec.stackNeed
               pre := fun rb => spec.pre rb ∗ F rb
               post := fun rb rb' => spec.post rb rb' ∗ F rb })
    hneed hpre hpost (abiCallOk_frame_dep F hok)

/-- Context-aware register-dependent frame + `bupd` consequence transfer for `AbiCallOk`. -/
theorem abiCallOk_conseq_frame_bupd_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ spec.pre rb ∗ F rb)
    (hpost : ∀ rb rb', spec.post rb rb' ∗ F rb ⊢ |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_bupd_ctx
    (spec := { stackNeed := spec.stackNeed
               pre := fun rb => spec.pre rb ∗ F rb
               post := fun rb rb' => spec.post rb rb' ∗ F rb })
    hneed hpre hpost (abiCallOk_frame_dep F hok)

/-- Transfer a `pureAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence. -/
theorem abiCallOk_of_pure_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion} {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb))
    (hpost : ∀ rb rb', ⌜rb'.x0 = retFn rb⌝ ∗ regionsOwn (regsOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (pureAbiSpec stackNeed preP regsOf retFn) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq hneed hpre hpost hok

/-- Context-aware consequence transfer for `pureAbiSpec`: duplicates persistent `ctx` into the
    precondition so `RODataAtomLoaded` / `GotSlotFrozen` entries in `ctx` populate `regsOf`. -/
theorem abiCallOk_of_pure_spec_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion} {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb))
    (hpost : ∀ rb rb', ⌜rb'.x0 = retFn rb⌝ ∗ regionsOwn (regsOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (pureAbiSpec stackNeed preP regsOf retFn) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx hneed hpre hpost hok

/-- Transfer a `pureAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence while
    carrying a register-dependent frame `F rb` (such as untouched struct fields at `rb.x0`)
    unchanged across the call. -/
theorem abiCallOk_of_pure_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion} {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜rb'.x0 = retFn rb⌝ ∗ regionsOwn (regsOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (pureAbiSpec stackNeed preP regsOf retFn) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  abiCallOk_conseq_frame F hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [pureAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [pureAbiSpec]; sep_perm) (hpost rb rb'))
    hok

/-- Context-aware register-dependent frame + consequence transfer for `pureAbiSpec`. -/
theorem abiCallOk_of_pure_spec_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion} {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜rb'.x0 = retFn rb⌝ ∗ regionsOwn (regsOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (pureAbiSpec stackNeed preP regsOf retFn) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  abiCallOk_conseq_frame_ctx F hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [pureAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [pureAbiSpec]; sep_perm) (hpost rb rb'))
    hok

/-- Transfer a `pureRegAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence. -/
theorem abiCallOk_of_pureReg_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝)
    (hpost : ∀ rb rb', ⌜rb'.x0 = retFn rb⌝ ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (pureRegAbiSpec stackNeed preP retFn) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq hneed hpre hpost hok

/-- Transfer a `pureRegAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence
    while carrying a register-dependent frame `F rb` unchanged across the call. -/
theorem abiCallOk_of_pureReg_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {retFn : MachineRegs → BitVec 64}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ F rb)
    (hpost : ∀ rb rb', ⌜rb'.x0 = retFn rb⌝ ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (pureRegAbiSpec stackNeed preP retFn) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  abiCallOk_conseq_frame F hneed hpre hpost hok

/-! ## Relational 2-Register (`x0`, `x1`) Pure / Read-Only Bridges -/

/-- Prove `IRFnOk` for any `argCount ≤ 8` relational 2-register (`x0`, `x1`) read-only function
    from `evalPureFuel`. -/
theorem irFnOk_of_evalPureFuel_pairRel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ r0 r1 : BitVec 64,
        evalPureFuel fn callees.symAddr (sepRegionsToMem (regsOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 r0, .i64 r1] ∧
        retRel rb r0 r1) :
    IRFnOk fn callees
      (abiCallSpec argCount 2 (purePairRelAbiSpec stackNeed preP regsOf retRel)) := by
  intro ab args
  apply irReaches_of_noAllocas hnoAllocas
  dsimp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      dsimp only [Option.elim]
      refine IRReaches.conseq (by sep_perm) (IRReaches.pure_left (fun h => False.elim h))
  | some rb =>
      dsimp only [Option.elim, purePairRelAbiSpec]
      rcases packArgsAux_readCallArgVals harg hpack with ⟨hargs, hregs⟩
      refine IRReaches.pure_left fun hpre => ?_
      rcases heval rb hpre with ⟨r0, r1, hev, hrel⟩
      rw [← hargs] at hev
      refine IRReaches.conseq (P' := regionsOwn (regsOf rb) ∗ emp) (by sep_perm) ?_
      apply evalPureFuel_sound hev
      change regionsOwn (regsOf rb) ∗ emp ⊢
        ⌜retRel (regsOfArgs args) r0 r1⌝ ∗ regionsOwn (regsOf (regsOfArgs args))
      rw [hregs]
      exact Entails.trans (by sep_perm) (pure_sepConj_intro_left hrel Entails.rfl)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for relational 2-register (`x0`, `x1`)
    read-only functions via `evalPureFuel`. -/
theorem liftFnAtom_pure_pairRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (honly : OnlyArgsRets argCount 2
      (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ r0 r1 : BitVec 64,
        evalPureFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb))
          (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 r0, .i64 r1] ∧
        retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel)
      flavor :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel)
    argCount 2
    hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalPureFuel_pairRel harg hnoAllocas heval)
    hret

/-- Convenience wrapper for acyclic relational 2-register (`x0`, `x1`) read-only functions
    certified by `extractPure`. -/
theorem liftFnAtom_extractPure_pairRel_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    {flavor : AbiFlavor}
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn) (p : PureProg)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn flavor = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 2)
    (hextract : extractPure fn = some p)
    (honly : OnlyArgsRets argCount 2
      (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel))
    (heval : ∀ rb : MachineRegs, preP rb →
      ∃ r0 r1 : BitVec 64,
        evalPure p (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb))
          (readCallArgVals rb argCount) = some [.i64 r0, .i64 r1] ∧
        retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide)
    (hret : 2 ≤ 2 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (purePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf retRel)
      flavor := by
  have hfn := extractPure_fn hextract
  have hnoA := extractPure_allocas hextract
  exact liftFnAtom_pure_pairRel_sound atom m hints fn argCount preP regsOf retRel
    (fun _ => p.maxFuel) hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by
      rcases heval rb hpre with ⟨r0, r1, h, hrel⟩
      unfold evalPure at h
      rw [hfn] at h
      exact ⟨r0, r1, h, hrel⟩)
    harg hnoA hret

/-- Transfer a `purePairRelAbiSpec` `AbiCallOk` judgment to any campaign `AbiSpec` via consequence. -/
theorem abiCallOk_of_purePairRel_spec_conseq
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb))
    (hpost : ∀ rb rb', ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ regionsOwn (regsOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (purePairRelAbiSpec stackNeed preP regsOf retRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  AbiCallOk.conseq hneed hpre hpost hok

/-- Context-aware consequence transfer for `purePairRelAbiSpec`: duplicates persistent `ctx` into
    the precondition so `RODataAtomLoaded` / `GotSlotFrozen` entries in `ctx` populate `regsOf`. -/
theorem abiCallOk_of_purePairRel_spec_conseq_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb))
    (hpost : ∀ rb rb', ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ regionsOwn (regsOf rb) ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (purePairRelAbiSpec stackNeed preP regsOf retRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  VDec.Lift.abiCallOk_conseq_ctx hneed hpre hpost hok

/-- Register-dependent frame + consequence transfer for `purePairRelAbiSpec`. -/
theorem abiCallOk_of_purePairRel_spec_conseq_frame
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp}
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ regionsOwn (regsOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (purePairRelAbiSpec stackNeed preP regsOf retRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  abiCallOk_conseq_frame F hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [purePairRelAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [purePairRelAbiSpec]; sep_perm) (hpost rb rb'))
    hok

/-- Context-aware register-dependent frame + consequence transfer for `purePairRelAbiSpec`. -/
theorem abiCallOk_of_purePairRel_spec_conseq_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed : Nat} {preP : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {target : AbiSpec} {flavor : AbiFlavor}
    (F : MachineRegs → SepProp)
    (hneed : stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ ⌜preP rb⌝ ∗ regionsOwn (regsOf rb) ∗ F rb)
    (hpost : ∀ rb rb',
      ⌜retRel rb rb'.x0 rb'.x1⌝ ∗ regionsOwn (regsOf rb) ∗ F rb ⊢ target.post rb rb')
    (hok : AbiCallOk onExit entry ctx (purePairRelAbiSpec stackNeed preP regsOf retRel) flavor) :
    AbiCallOk onExit entry ctx target flavor :=
  abiCallOk_conseq_frame_ctx F hneed
    (fun rb => Entails.trans (hpre rb) (by dsimp only [purePairRelAbiSpec]; sep_perm))
    (fun rb rb' => Entails.trans (by dsimp only [purePairRelAbiSpec]; sep_perm) (hpost rb rb'))
    hok

end VDec.Extract
