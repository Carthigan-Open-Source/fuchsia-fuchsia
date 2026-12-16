/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicSound
public import ProofLib.VDec.Extract.StateBridge
import ProofLib.Sep.Tactics
public meta import Lean
public meta import ProofLib.Sep.Tactics
public meta import ProofLib.VDec.Extract.MonadicSound
public meta import ProofLib.VDec.Lift.AbiBridge

/-!
# `AbiSpec` & `AbiCallOk` Bridge for `VDec.Extract.Monadic` (`VDec.Extract.MonadicBridge`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Bridges `MProgOk` and `evalMProgPure` over `evalMonadicFuel` directly to
  `VDec.IR.IRFnOk` and `Carbon.AbiCallOk` via `VDec.Lift.liftFnAtom_abi_sound`.
  Supports arbitrary `argCount ≤ 8`, `retCount ≤ 2`, arbitrary escaped stack `fn.allocas`
  (automatically allocating `allocasToRWRegions` on entry and reclaiming them on exit),
  arbitrary callee environments (`CalleeEnv`), `x8`-`sret` indirect-result ABI conventions,
  and call-free escaped-`alloca` proofs with zero separation logic (`liftFnAtom_mprogPure_*`).
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift

/-- Resolve `xs[i]? = some ?entryBin` to `xs[i]? = some xs[i]!` using only a ground
    `xs[i]?.isSome = true` check (avoiding unsolved-metavariable failures with `by decide`). -/
theorem list_getElem?_eq_some_getElem! {α : Type} [Inhabited α]
    {xs : List α} {i : Nat}
    (h : xs[i]?.isSome = true) :
    xs[i]? = some xs[i]! := by
  cases hget : xs[i]? with
  | none => simp [hget] at h
  | some v => simp [getElem!_def, hget]

/-- Upper user-VA non-wraparound bounds guaranteed for every stack-allocated buffer `i` of `fn`,
    derived directly from `allocasUninit` via `ptsToUninit_va_bound`.
    Unlike `AllocaBaseOk` / `AllocaBaseBoundsOk`, this requires neither 8-byte alignment nor
    `allAllocasNonNull`, so it holds even for leaf functions with `maxCalleeStack = 0` and an
    escaped `alloca` at `sp + 0`. -/
@[expose] def AllocaBaseVaOk (allocas : List Nat) (allocaBase : AllocaId → BitVec 64) : Prop :=
  ∀ (i sz : Nat), allocas[i]? = some sz →
    (allocaBase i).toNat + sz ≤ USER_VA_LIMIT

theorem AllocaBaseBoundsOk.toVaOk {allocas : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseBoundsOk allocas ab) : AllocaBaseVaOk allocas ab :=
  fun i sz hi => (h i sz hi).2

theorem AllocaBaseOk.toVaOk {allocas : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseOk allocas ab) : AllocaBaseVaOk allocas ab :=
  fun i sz hi => (h i sz hi).2.2

private theorem fn_allocas_pos_of_checkFnDecompiled
    {atom : CodeAtom} {m : FnMachCFG} {hints : FnHints} {fn : IRFn} {entryBin : FnBlockInHint}
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin) :
    ∀ (i sz : Nat), fn.allocas[i]? = some sz → 0 < sz := by
  unfold checkFnDecompiled at hdec
  have hlift : liftFn m hints = some fn := beq_iff_eq.mp (Bool.and_eq_true _ _ |>.mp hdec).2
  unfold liftFn at hlift
  by_cases hvalid : hints.layout.checkValid = true
  · simp only [hvalid, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
    by_cases hlen : (hints.blockIns.length != m.blocks.length) = true
    · simp [hlen] at hlift
    · simp only [Bool.eq_false_iff.mpr hlen, Bool.false_eq_true, ↓reduceIte, hentryBin, bind, Option.bind] at hlift
      cases h2 : m.blocks[m.entry]? with
      | none => simp [h2] at hlift
      | some entryMb =>
        simp only [h2] at hlift
        by_cases hOff0 : (entryMb.startOff != 0) = true
        · simp [hOff0] at hlift
        · simp only [Bool.eq_false_iff.mpr hOff0, Bool.false_eq_true, ↓reduceIte] at hlift
          by_cases hEchk : checkEntryBin entryBin = true
          · simp only [hEchk, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hlift
            cases h3 : liftFnBlocks m hints 0 m.blocks with
            | none => simp [h3] at hlift
            | some _ =>
              simp only [h3, Option.some.injEq] at hlift
              subst hlift
              exact fun i sz hi => frameLayout_alloca_pos hvalid hi
          · simp [Bool.eq_false_iff.mpr hEchk] at hlift
  · simp [Bool.eq_false_iff.mpr hvalid] at hlift

/-! ## Private Argument-Packing Helpers -/

private theorem packArgsAux_nil_inv {rb0 rb : MachineRegs} {i : Nat} {args : List Val}
    (h : packArgsAux rb0 i 0 args = some rb) : args = [] ∧ rb0 = rb := by
  cases args with
  | nil => simp only [packArgsAux, Option.some.injEq] at h; exact ⟨rfl, h⟩
  | cons _ _ => simp [packArgsAux] at h

private theorem packArgsAux_cons_inv {rb0 rb : MachineRegs} {i n : Nat} {args : List Val}
    (h : packArgsAux rb0 i (n + 1) args = some rb) :
    ∃ (x : BitVec 64) (rest : List Val),
      args = .i64 x :: rest ∧
      packArgsAux (rb0.writeReg64 (.gpr (BitVec.ofNat 5 i)) x) (i + 1) n rest = some rb := by
  cases args with
  | nil => simp [packArgsAux] at h
  | cons hd rest =>
      cases hd with
      | i64 x => exact ⟨x, rest, rfl, h⟩
      | i32 _ | v128 _ | flags _ => simp [packArgsAux] at h

private theorem packArgsAux_readCallArgVals_init {n : Nat} (hn : n ≤ 8)
    {rb0 rb : MachineRegs} {args : List Val}
    (hpack : packArgsAux rb0 0 n args = some rb) :
    args = readCallArgVals rb n ∧ rb.x8 = rb0.x8 := by
  match n with
  | 0 =>
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv hpack
      exact ⟨rfl, rfl⟩
  | 1 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h1
      exact ⟨rfl, rfl⟩
  | 2 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨_, _, rfl, h2⟩ := packArgsAux_cons_inv h1
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h2
      exact ⟨rfl, rfl⟩
  | 3 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨_, _, rfl, h2⟩ := packArgsAux_cons_inv h1
      obtain ⟨_, _, rfl, h3⟩ := packArgsAux_cons_inv h2
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h3
      exact ⟨rfl, rfl⟩
  | 4 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨_, _, rfl, h2⟩ := packArgsAux_cons_inv h1
      obtain ⟨_, _, rfl, h3⟩ := packArgsAux_cons_inv h2
      obtain ⟨_, _, rfl, h4⟩ := packArgsAux_cons_inv h3
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h4
      exact ⟨rfl, rfl⟩
  | 5 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨_, _, rfl, h2⟩ := packArgsAux_cons_inv h1
      obtain ⟨_, _, rfl, h3⟩ := packArgsAux_cons_inv h2
      obtain ⟨_, _, rfl, h4⟩ := packArgsAux_cons_inv h3
      obtain ⟨_, _, rfl, h5⟩ := packArgsAux_cons_inv h4
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h5
      exact ⟨rfl, rfl⟩
  | 6 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨_, _, rfl, h2⟩ := packArgsAux_cons_inv h1
      obtain ⟨_, _, rfl, h3⟩ := packArgsAux_cons_inv h2
      obtain ⟨_, _, rfl, h4⟩ := packArgsAux_cons_inv h3
      obtain ⟨_, _, rfl, h5⟩ := packArgsAux_cons_inv h4
      obtain ⟨_, _, rfl, h6⟩ := packArgsAux_cons_inv h5
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h6
      exact ⟨rfl, rfl⟩
  | 7 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨_, _, rfl, h2⟩ := packArgsAux_cons_inv h1
      obtain ⟨_, _, rfl, h3⟩ := packArgsAux_cons_inv h2
      obtain ⟨_, _, rfl, h4⟩ := packArgsAux_cons_inv h3
      obtain ⟨_, _, rfl, h5⟩ := packArgsAux_cons_inv h4
      obtain ⟨_, _, rfl, h6⟩ := packArgsAux_cons_inv h5
      obtain ⟨_, _, rfl, h7⟩ := packArgsAux_cons_inv h6
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h7
      exact ⟨rfl, rfl⟩
  | 8 =>
      obtain ⟨_, _, rfl, h1⟩ := packArgsAux_cons_inv hpack
      obtain ⟨_, _, rfl, h2⟩ := packArgsAux_cons_inv h1
      obtain ⟨_, _, rfl, h3⟩ := packArgsAux_cons_inv h2
      obtain ⟨_, _, rfl, h4⟩ := packArgsAux_cons_inv h3
      obtain ⟨_, _, rfl, h5⟩ := packArgsAux_cons_inv h4
      obtain ⟨_, _, rfl, h6⟩ := packArgsAux_cons_inv h5
      obtain ⟨_, _, rfl, h7⟩ := packArgsAux_cons_inv h6
      obtain ⟨_, _, rfl, h8⟩ := packArgsAux_cons_inv h7
      obtain ⟨rfl, rfl⟩ := packArgsAux_nil_inv h8
      exact ⟨rfl, rfl⟩
  | _ + 9 => omega

private theorem packArgsAux_readCallArgVals_len {n : Nat} (hn : n ≤ 8)
    {args : List Val} {rb : MachineRegs}
    (hpack : packArgsAux {} 0 n args = some rb) :
    args = readCallArgVals rb n ∧ regsOfArgs args = rb := by
  have ⟨hargs, _⟩ := packArgsAux_readCallArgVals_init hn hpack
  have hlen : args.length = n := by rw [hargs]; simp [readCallArgVals]
  refine ⟨hargs, ?_⟩
  rw [regsOfArgs_eq_packArgsAux, hlen, hpack]; rfl

private theorem packArgsSret_readCallArgVals_len {n : Nat} (hn : n ≤ 8)
    {args : List Val} {rb : MachineRegs}
    (hpack : packArgsSret n args = some rb) :
    args = readCallArgValsSret rb n ∧ regsOfArgsSret args = rb := by
  match args with
  | .i64 sret :: rest =>
      simp only [packArgsSret] at hpack
      have ⟨hrest, hx8⟩ := packArgsAux_readCallArgVals_init hn hpack
      have hlen : rest.length = n := by rw [hrest]; simp [readCallArgVals]
      refine ⟨?_, ?_⟩
      · simp [readCallArgValsSret, hrest, hx8]
      · rw [regsOfArgsSret_eq_packArgsAux, hlen, hpack]; rfl
  | [] | .i32 _ :: _ | .v128 _ :: _ | .flags _ :: _ =>
      simp [packArgsSret] at hpack

/-! ## General Effect-Polymorphic Monadic `IRFnOk` & `AbiCallOk` Bridges -/

/-- Prove `IRFnOk` for any `argCount ≤ 8` function with arbitrary escaped `fn.allocas` and
    arbitrary `callees : CalleeEnv` from `MProgOk` on `evalMonadicFuel`.
    Automatically prepends `allocasToRWRegions ab fn.allocas 0` to `rwIn rb` on entry and wires
    `allocaTailPost` / `allocaTailReclaim` for tail calls with non-empty `fn.allocas`. -/
theorem irFnOk_of_evalMonadicFuel {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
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
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOk fn callees (abiCallSpec argCount retCount abiSpec) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsAux_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail (hmprog rb ab)
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Indirect-result (`x8` `sret`) variant of `irFnOk_of_evalMonadicFuel`. -/
theorem irFnOk_of_evalMonadicFuel_sret {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOk fn callees (abiCallSpecSret argCount retCount abiSpec) := by
  intro ab args
  simp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsSret_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail (hmprog rb ab)
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Prove `IRFnOkAlloca` for any `argCount ≤ 8` function from `MProgOk` on `evalMonadicFuel`,
    automatically supplying both `AllocaBaseOk fn.allocas ab` (8-byte alignment, non-null, and
    no-wrap guarantees) and `CallerRWDisjointAlloca (rwIn rb) fn.allocas ab` (spatial disjointness
    of caller RW regions from stack allocas). -/
theorem irFnOkAlloca_of_evalMonadicFuel {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOkAlloca fn callees (abiCallSpec argCount retCount abiSpec) := by
  intro ab args hab
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsAux_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail
        (MProgOk.extract_caller_rw_disjoint_append (fun hdisj => hmprog rb ab hab hdisj))
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Alignment-agnostic variant of `irFnOkAlloca_of_evalMonadicFuel` (supplies `AllocaBaseBoundsOk`). -/
theorem irFnOkAllocaBounds_of_evalMonadicFuel {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOkAllocaBounds fn callees (abiCallSpec argCount retCount abiSpec) := by
  intro ab args hab
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsAux_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail
        (MProgOk.extract_caller_rw_disjoint_append (fun hdisj => hmprog rb ab hab hdisj))
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Alignment-agnostic indirect-result (`x8` `sret`) variant of `irFnOkAllocaBounds_of_evalMonadicFuel`. -/
theorem irFnOkAllocaBounds_of_evalMonadicFuel_sret {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOkAllocaBounds fn callees (abiCallSpecSret argCount retCount abiSpec) := by
  intro ab args hab
  simp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsSret_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail
        (MProgOk.extract_caller_rw_disjoint_append (fun hdisj => hmprog rb ab hab hdisj))
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Indirect-result (`x8` `sret`) variant of `irFnOkAlloca_of_evalMonadicFuel`. -/
theorem irFnOkAlloca_of_evalMonadicFuel_sret {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOkAlloca fn callees (abiCallSpecSret argCount retCount abiSpec) := by
  intro ab args hab
  simp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsSret_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail
        (MProgOk.extract_caller_rw_disjoint_append (fun hdisj => hmprog rb ab hab hdisj))
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for general monadic `LowIR` functions
    (supports arbitrary escaped `fn.allocas`, direct/indirect calls, tail calls, and loops). -/
theorem liftFnAtom_monadic_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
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
  liftFnAtom_abi_sound atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- Tail-call-aware variant of `liftFnAtom_monadic_sound`: accepts `CalleeAbiEnvTail` so `.jump26`
    tail callees only need `callee.stackNeed ≤ hints.layout.frameSize + hints.layout.maxCalleeStack`. -/
theorem liftFnAtom_monadic_sound_tail
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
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
  liftFnAtom_abi_sound_tail atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- Context-aware variant of `liftFnAtom_monadic_sound`: duplicates persistent `ctx` into `hpre`
    so `RODataAtomLoaded` / `GotSlotFrozen` entries in `ctx` can populate `roOf` without manually
    applying a consequence wrapper. -/
theorem liftFnAtom_monadic_sound_ctx
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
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
    (liftFnAtom_monadic_sound atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- Stack-alloca-invariant variant of `liftFnAtom_monadic_sound`: supplies `AllocaBaseOk fn.allocas ab`
    and `CallerRWDisjointAlloca (rwIn rb) fn.allocas ab` directly to `hmprog`. -/
theorem liftFnAtom_monadic_sound_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_alloca atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAlloca_of_evalMonadicFuel harg hpre hmprog) hret halign hnonnull hcallAddr

/-- Alignment-agnostic stack-alloca variant of `liftFnAtom_monadic_sound`: supplies
    `AllocaBaseBoundsOk fn.allocas ab` and `CallerRWDisjointAlloca (rwIn rb) fn.allocas ab`
    without requiring `hints.layout.allAllocasAligned8 = true`. -/
theorem liftFnAtom_monadic_sound_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_alloca_bounds atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBounds_of_evalMonadicFuel harg hpre hmprog) hret hnonnull hcallAddr

/-- Context-aware stack-alloca-invariant variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_ctx_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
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
    (liftFnAtom_monadic_sound_alloca atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret halign hnonnull hcallAddr)

/-- `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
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
  liftFnAtom_abi_sound_withMaxCalleeStack atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- Tail-call-aware `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound`:
    non-tail `.call26` callees require `stackNeed ≤ mcs`, while `.jump26` tail callees
    require `stackNeed ≤ hints.layout.frameSize + mcs`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_tail
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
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
  liftFnAtom_abi_sound_withMaxCalleeStack_tail atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel harg hpre hmprog) hret hcallAddr

/-- Context-aware `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_ctx
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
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
    (liftFnAtom_monadic_sound_withMaxCalleeStack atom m hints fn callees spec' argCount retCount mcs
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- Stack-alloca-invariant `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_withMaxCalleeStack_alloca atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAlloca_of_evalMonadicFuel harg hpre hmprog) hret halign hnonnull hcallAddr

/-- Alignment-agnostic `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound_alloca_bounds`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_withMaxCalleeStack_alloca_bounds atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBounds_of_evalMonadicFuel harg hpre hmprog) hret hnonnull hcallAddr

/-- Context-aware stack-alloca-invariant `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_ctx_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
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
    (liftFnAtom_monadic_sound_withMaxCalleeStack_alloca atom m hints fn callees spec' argCount retCount mcs
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret halign hnonnull hcallAddr)

/-! ### Materialized-Alloca & VA-Bound Monadic Bridges -/

/-- Prove `IRFnOkAlloca` for any `argCount ≤ 8` function from `MProgOk` on `evalMonadicFuel`
    with all escaped `fn.allocas` already materialized at entry into concrete
    `RWRegion.init (ab i) bs_i` buffers (`AllocasBytesMatch fn.allocas bss`), automatically
    providing `AllocaBaseOk fn.allocas ab` and `CallerRWDisjointAlloca (rwIn rb) fn.allocas ab`.
    Finish `.ret` via `MProgOk.ret_reclaim` / `mprog_ret_alloca` to forget materialized buffers
    back to `allocasUninit` via `ptsTo_uninit_of_full` + `bupd`. -/
theorem irFnOkAlloca_of_evalMonadicFuel_materialized {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOkAlloca fn callees (abiCallSpec argCount retCount abiSpec) := by
  intro ab args hab
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsAux_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> ((rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb) ∗
              allocasUninit ab fn.allocas 0) :=
        Entails.trans (sepConj_mono_left (allocasUninit ab fn.allocas 0) (hpre rb))
          (bupd_frame_r _ _)
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_alloca_materialized_tail
        (fun bss hbss hdisj => hmprog rb ab bss hab hbss hdisj)
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Materialized-alloca variant of `liftFnAtom_monadic_sound_alloca`: at entry, every escaped
    stack alloca is already materialized as `RWRegion.init (ab i) bs_i` with
    `AllocasBytesMatch fn.allocas bss` and `CallerRWDisjointAlloca (rwIn rb) fn.allocas ab`. -/
theorem liftFnAtom_monadic_sound_alloca_materialized
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_alloca atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAlloca_of_evalMonadicFuel_materialized harg hpre hmprog) hret halign hnonnull hcallAddr

/-- Context-aware materialized-alloca variant of `liftFnAtom_monadic_sound_ctx_alloca`: duplicates
    persistent `ctx` into `hpre` and materializes all escaped `fn.allocas` at entry. -/
theorem liftFnAtom_monadic_sound_ctx_alloca_materialized
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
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
    (liftFnAtom_monadic_sound_alloca_materialized atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret halign hnonnull hcallAddr)

/-- `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound_alloca_materialized`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_materialized
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_withMaxCalleeStack_alloca atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAlloca_of_evalMonadicFuel_materialized harg hpre hmprog) hret halign hnonnull hcallAddr

/-- Context-aware `maxCalleeStack`-overriding materialized-alloca variant of
    `liftFnAtom_monadic_sound_ctx_alloca_materialized`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_ctx_alloca_materialized
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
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
    (liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_materialized atom m hints fn callees spec' argCount retCount mcs
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret halign hnonnull hcallAddr)

/-- Prove `IRFnOk` for any `argCount ≤ 8` function from `MProgOk` on `evalMonadicFuel`,
    deriving `AllocaBaseVaOk fn.allocas ab` directly from `allocasUninit` via
    `allocasUninit_va_bounds_all` (no `allAllocasNonNull` or `allAllocasAligned8` required —
    works even for leaf functions with `maxCalleeStack = 0` and an alloca at `sp + 0`). -/
theorem irFnOk_of_evalMonadicFuel_alloca_va {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (hpos : ∀ (i sz : Nat), fn.allocas[i]? = some sz → 0 < sz)
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseVaOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOk fn callees (abiCallSpec argCount retCount abiSpec) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsAux_readCallArgVals_len harg hpack
      subst hargs
      have hvaEnt : abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
          ⌜AllocaBaseVaOk fn.allocas ab⌝ :=
        Entails.trans (sepConj_elim_right (abiSpec.pre rb) _)
          (allocasUninit_va_bounds_all hpos)
      refine .assert_pure hvaEnt fun hva => ?_
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail
        (MProgOk.extract_caller_rw_disjoint_append (fun hdisj => hmprog rb ab hva hdisj))
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Materialized-alloca counterpart of `irFnOk_of_evalMonadicFuel_alloca_va`: supplies
    `AllocaBaseVaOk fn.allocas ab`, `AllocasBytesMatch fn.allocas bss`, and
    `CallerRWDisjointAlloca (rwIn rb) fn.allocas ab` without `allAllocasNonNull`. -/
theorem irFnOk_of_evalMonadicFuel_alloca_va_materialized {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (hpos : ∀ (i sz : Nat), fn.allocas[i]? = some sz → 0 < sz)
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseVaOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOk fn callees (abiCallSpec argCount retCount abiSpec) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsAux_readCallArgVals_len harg hpack
      subst hargs
      have hvaEnt : abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
          ⌜AllocaBaseVaOk fn.allocas ab⌝ :=
        Entails.trans (sepConj_elim_right (abiSpec.pre rb) _)
          (allocasUninit_va_bounds_all hpos)
      refine .assert_pure hvaEnt fun hva => ?_
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> ((rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb) ∗
              allocasUninit ab fn.allocas 0) :=
        Entails.trans (sepConj_mono_left (allocasUninit ab fn.allocas 0) (hpre rb))
          (bupd_frame_r _ _)
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_alloca_materialized_tail
        (fun bss hbss hdisj => hmprog rb ab bss hva hbss hdisj)
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Leaf-friendly VA-bound stack-alloca variant of `liftFnAtom_monadic_sound`: derives
    `AllocaBaseVaOk fn.allocas ab` directly from `allocasUninit` (via `ptsToUninit_va_bound`)
    with ZERO `allAllocasNonNull` or `allAllocasAligned8` obligations, so it works even for
    leaf functions with `maxCalleeStack = 0` and an escaped `alloca` at `sp + 0`. -/
theorem liftFnAtom_monadic_sound_alloca_va
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseVaOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
  liftFnAtom_abi_sound atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel_alloca_va
      (fn_allocas_pos_of_checkFnDecompiled hdec hentryBin) harg hpre hmprog)
    hret hcallAddr

/-- Context-aware leaf-friendly VA-bound stack-alloca variant of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_sound_ctx_alloca_va
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseVaOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (liftFnAtom_monadic_sound_alloca_va atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound_alloca_va` (no `hnonnull`
    required even when `mcs = 0`). -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_va
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseVaOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
  liftFnAtom_abi_sound_withMaxCalleeStack atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel_alloca_va
      (fn_allocas_pos_of_checkFnDecompiled hdec hentryBin) harg hpre hmprog)
    hret hcallAddr

/-- Context-aware `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sound_alloca_va`. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_ctx_alloca_va
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseVaOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_va atom m hints fn callees spec' argCount retCount mcs
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- Materialized-alloca VA-bound variant of `liftFnAtom_monadic_sound_alloca_va` (no `hnonnull`
    or `halign` required). -/
theorem liftFnAtom_monadic_sound_alloca_va_materialized
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseVaOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel_alloca_va_materialized
      (fn_allocas_pos_of_checkFnDecompiled hdec hentryBin) harg hpre hmprog)
    hret hcallAddr

/-- Context-aware materialized-alloca VA-bound variant of `liftFnAtom_monadic_sound_alloca_va`. -/
theorem liftFnAtom_monadic_sound_ctx_alloca_va_materialized
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64)
      (bss : List (List (BitVec 8))),
      AllocaBaseVaOk fn.allocas ab →
      AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasInitToRWRegions ab bss 0 ++ rwIn rb)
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
    (liftFnAtom_monadic_sound_alloca_va_materialized atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for `x8`-`sret` monadic `LowIR` functions. -/
theorem liftFnAtom_monadic_sret_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel_sret harg hpre hmprog) hret hcallAddr

/-- Context-aware variant of `liftFnAtom_monadic_sret_sound`. -/
theorem liftFnAtom_monadic_sret_sound_ctx
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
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
  have honly' : OnlyArgsRetsSret argCount retCount spec' :=
    { pre_eq := fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb)
      post_eq := honly.post_eq }
  exact VDec.Lift.abiCallOk_conseq_ctx (spec := spec') (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_monadic_sret_sound atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- Stack-alloca-invariant variant of `liftFnAtom_monadic_sret_sound`: supplies
    `AllocaBaseOk fn.allocas ab` and `CallerRWDisjointAlloca (rwIn rb) fn.allocas ab` to `hmprog`. -/
theorem liftFnAtom_monadic_sret_sound_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound_alloca atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAlloca_of_evalMonadicFuel_sret harg hpre hmprog) hret halign hnonnull hcallAddr

/-- Alignment-agnostic indirect-result (`x8` `sret`) variant of `liftFnAtom_monadic_sound_alloca_bounds`. -/
theorem liftFnAtom_monadic_sret_sound_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound_alloca_bounds atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBounds_of_evalMonadicFuel_sret harg hpre hmprog) hret hnonnull hcallAddr

/-- Context-aware stack-alloca-invariant variant of `liftFnAtom_monadic_sret_sound`. -/
theorem liftFnAtom_monadic_sret_sound_ctx_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  let spec' : AbiSpec := {
    stackNeed := abiSpec.stackNeed
    pre := fun rb => ctx ∗ abiSpec.pre rb
    post := abiSpec.post
  }
  have honly' : OnlyArgsRetsSret argCount retCount spec' :=
    { pre_eq := fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb)
      post_eq := honly.post_eq }
  exact VDec.Lift.abiCallOk_conseq_ctx (spec := spec') (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_monadic_sret_sound_alloca atom m hints fn callees spec' argCount retCount
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret halign hnonnull hcallAddr)

/-- Convenience specialization of `liftFnAtom_monadic_sret_sound` for void (`retCount = 0`)
    `x8`-`sret` functions. -/
theorem liftFnAtom_monadic_sret_void_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 0 := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount 0 abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) 0))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) 0 rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_monadic_sret_sound atom m hints fn callees abiSpec argCount 0
    roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly
    hcallees hpre hmprog harg (by decide) hcallAddr

/-- `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sret_sound`. -/
theorem liftFnAtom_monadic_sret_sound_withMaxCalleeStack
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound_withMaxCalleeStack atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOk_of_evalMonadicFuel_sret harg hpre hmprog) hret hcallAddr

/-- Context-aware `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sret_sound`. -/
theorem liftFnAtom_monadic_sret_sound_withMaxCalleeStack_ctx
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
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
  have honly' : OnlyArgsRetsSret argCount retCount spec' :=
    { pre_eq := fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb)
      post_eq := honly.post_eq }
  exact VDec.Lift.abiCallOk_conseq_ctx (spec := spec') (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_monadic_sret_sound_withMaxCalleeStack atom m hints fn callees spec' argCount retCount mcs
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret hcallAddr)

/-- Stack-alloca-invariant `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sret_sound`. -/
theorem liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAlloca_of_evalMonadicFuel_sret harg hpre hmprog) hret halign hnonnull hcallAddr

/-- Alignment-agnostic `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sret_sound_alloca_bounds`. -/
theorem liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca_bounds atom m hints fn callees abiSpec argCount retCount mcs
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBounds_of_evalMonadicFuel_sret harg hpre hmprog) hret hnonnull hcallAddr

/-- Context-aware stack-alloca-invariant `maxCalleeStack`-overriding variant of `liftFnAtom_monadic_sret_sound`. -/
theorem liftFnAtom_monadic_sret_sound_withMaxCalleeStack_ctx_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      ctx ∗ abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  let spec' : AbiSpec := {
    stackNeed := abiSpec.stackNeed
    pre := fun rb => ctx ∗ abiSpec.pre rb
    post := abiSpec.post
  }
  have honly' : OnlyArgsRetsSret argCount retCount spec' :=
    { pre_eq := fun rb => congrArg (ctx ∗ ·) (honly.pre_eq rb)
      post_eq := honly.post_eq }
  exact VDec.Lift.abiCallOk_conseq_ctx (spec := spec') (Nat.le_refl _) (fun _ => Entails.rfl) (fun _ _ => Entails.rfl)
    (liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca atom m hints fn callees spec' argCount retCount mcs
      roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly'
      hcallees hpre hmprog harg hret halign hnonnull hcallAddr)

/-- Convenience specialization of `liftFnAtom_monadic_sret_sound_withMaxCalleeStack` for void
    (`retCount = 0`) `x8`-`sret` functions. -/
theorem liftFnAtom_monadic_sret_void_sound_withMaxCalleeStack
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 0 := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount 0 abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) 0))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) 0 rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_monadic_sret_sound_withMaxCalleeStack atom m hints fn callees abiSpec argCount 0 mcs
    roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly
    hcallees hpre hmprog harg (by decide) hcallAddr

/-- Void (`retCount = 0`) stack-alloca-invariant `maxCalleeStack`-overriding variant of
    `liftFnAtom_monadic_sret_sound`. -/
theorem liftFnAtom_monadic_sret_void_sound_withMaxCalleeStack_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount : Nat) {entryBin : FnBlockInHint} (mcs : Nat)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 0 := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount 0 abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) 0))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) 0 rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true :=
      by first
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
        | exact VDec.Lift.FrameLayout.allAllocasNonNull_withMaxCalleeStack_of_le _ (by decide) (by omega)
        | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca atom m hints fn callees abiSpec argCount 0 mcs
    roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly
    hcallees hpre hmprog harg (by decide) halign hnonnull hcallAddr

/-! ## Call-Free Escaped-`alloca` Bridges via `evalMProgPure` (Zero Separation Logic) -/

/-- Prove `IRFnOk` for any call-free `argCount ≤ 8` function (`retCount = 1`, `stateAbiSpec`)
    with arbitrary escaped stack `fn.allocas` using `evalMProgPure` (zero separation logic). -/
theorem irFnOk_of_evalMProgPure {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 (retFn rb)], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb) :
    IRFnOk fn callees
      (abiCallSpec argCount 1 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, hregs⟩ := packArgsAux_readCallArgVals_len harg hpack
      simp only [stateAbiSpec]
      rw [sepConj_assoc]
      refine .pure_left fun hpreP => ?_
      obtain ⟨rwAllOut, hev, hdrop⟩ := heval rb ab hpreP
      have hmatch : AllocaRegionsMatch ab fn.allocas rwAllOut :=
        AllocaRegionsMatch_evalMProgPure
          (AllocaRegionsMatch_allocasToRWRegions ab fn.allocas (rwIn rb)) hev
      have hEntry :
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
            rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ emp := by
        rw [rwRegionsOwn_append]
        exact Entails.trans
          (sepConj_mono Entails.rfl (allocasUninit_to_rwRegionsOwn ab fn.allocas 0))
          (by sep_perm)
      refine .conseq hEntry ?_
      rw [hargs]
      refine evalMonadicFuel_sound_tail
        (MProgOk.of_evalMProgPure (tailPost := fun _ => ⌜False⌝) hev ?_)
        (fun _ _ => bupd_intro _) (fun _ => pure_elim False.elim)
      have hrec := AllocaRegionsMatch_reclaim hmatch
      rw [hdrop] at hrec
      have hpost :
          rwRegionsOwn rwAllOut ∗ regionsOwn (roOf rb) ∗ emp ⊢
            |==> (abiCallPost (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)
              (readCallArgVals rb argCount) 1 [.i64 (retFn rb)] ∗
              allocasUninit ab fn.allocas 0) := by
        have h1 :
            rwRegionsOwn rwAllOut ∗ regionsOwn (roOf rb) ∗ emp ⊢
              |==> (allocasUninit ab fn.allocas 0 ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb)) :=
          Entails.trans (sepConj_mono_left (regionsOwn (roOf rb) ∗ emp) hrec)
            (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
        refine Entails.trans h1 (bupd_mono ?_)
        simp only [abiCallPost, stateAbiSpec, ← hargs, hregs]
        have hpure : rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢
            ⌜True⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) :=
          Entails.trans (sepPure_frame_intro trivial Entails.rfl) (by sep_perm)
        exact Entails.trans (by sep_perm)
          (sepConj_mono_left (allocasUninit ab fn.allocas 0) hpure)
      exact hpost

/-- Prove `IRFnOk` for any call-free void (`retCount = 0`, `stateVoidAbiSpec`) function with
    arbitrary escaped stack `fn.allocas` using `evalMProgPure` (zero separation logic). -/
theorem irFnOk_of_evalMProgPure_void {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb) :
    IRFnOk fn callees
      (abiCallSpec argCount 0 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, hregs⟩ := packArgsAux_readCallArgVals_len harg hpack
      simp only [stateVoidAbiSpec]
      rw [sepConj_assoc]
      refine .pure_left fun hpreP => ?_
      obtain ⟨rwAllOut, hev, hdrop⟩ := heval rb ab hpreP
      have hmatch : AllocaRegionsMatch ab fn.allocas rwAllOut :=
        AllocaRegionsMatch_evalMProgPure
          (AllocaRegionsMatch_allocasToRWRegions ab fn.allocas (rwIn rb)) hev
      have hEntry :
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
            rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ emp := by
        rw [rwRegionsOwn_append]
        exact Entails.trans
          (sepConj_mono Entails.rfl (allocasUninit_to_rwRegionsOwn ab fn.allocas 0))
          (by sep_perm)
      refine .conseq hEntry ?_
      rw [hargs]
      refine evalMonadicFuel_sound_tail
        (MProgOk.of_evalMProgPure (tailPost := fun _ => ⌜False⌝) hev ?_)
        (fun _ _ => bupd_intro _) (fun _ => pure_elim False.elim)
      have hrec := AllocaRegionsMatch_reclaim hmatch
      rw [hdrop] at hrec
      have h1 :
          rwRegionsOwn rwAllOut ∗ regionsOwn (roOf rb) ∗ emp ⊢
            |==> (allocasUninit ab fn.allocas 0 ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb)) :=
        Entails.trans (sepConj_mono_left (regionsOwn (roOf rb) ∗ emp) hrec)
          (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine Entails.trans h1 (bupd_mono ?_)
      simp only [abiCallPost, ← hargs, hregs]
      sep_perm

/-- Prove `IRFnOk` for any call-free relational 2-register (`x0`, `x1`, `statePairRelAbiSpec`)
    function with arbitrary escaped stack `fn.allocas` using `evalMProgPure`. -/
theorem irFnOk_of_evalMProgPure_pairRel {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retRel : MachineRegs → BitVec 64 → BitVec 64 → Prop}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ (r0 r1 : BitVec 64) (rwAllOut : List RWRegion),
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 r0, .i64 r1], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb ∧
        retRel rb r0 r1) :
    IRFnOk fn callees
      (abiCallSpec argCount 2
        (statePairRelAbiSpec stackNeed preP roOf rwIn retRel rwOut)) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, hregs⟩ := packArgsAux_readCallArgVals_len harg hpack
      simp only [statePairRelAbiSpec]
      rw [sepConj_assoc]
      refine .pure_left fun hpreP => ?_
      obtain ⟨r0, r1, rwAllOut, hev, hdrop, hrel⟩ := heval rb ab hpreP
      have hmatch : AllocaRegionsMatch ab fn.allocas rwAllOut :=
        AllocaRegionsMatch_evalMProgPure
          (AllocaRegionsMatch_allocasToRWRegions ab fn.allocas (rwIn rb)) hev
      have hEntry :
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
            rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ emp := by
        rw [rwRegionsOwn_append]
        exact Entails.trans
          (sepConj_mono Entails.rfl (allocasUninit_to_rwRegionsOwn ab fn.allocas 0))
          (by sep_perm)
      refine .conseq hEntry ?_
      rw [hargs]
      refine evalMonadicFuel_sound_tail
        (MProgOk.of_evalMProgPure (tailPost := fun _ => ⌜False⌝) hev ?_)
        (fun _ _ => bupd_intro _) (fun _ => pure_elim False.elim)
      have hrec := AllocaRegionsMatch_reclaim hmatch
      rw [hdrop] at hrec
      have h1 :
          rwRegionsOwn rwAllOut ∗ regionsOwn (roOf rb) ∗ emp ⊢
            |==> (allocasUninit ab fn.allocas 0 ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb)) :=
        Entails.trans (sepConj_mono_left (regionsOwn (roOf rb) ∗ emp) hrec)
          (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine Entails.trans h1 (bupd_mono ?_)
      simp only [abiCallPost, ← hargs, hregs]
      have hpure : rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) ⊢
          ⌜retRel rb r0 r1⌝ ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb) :=
        Entails.trans (sepPure_frame_intro hrel Entails.rfl) (by sep_perm)
      exact Entails.trans (by sep_perm)
        (sepConj_mono_left (allocasUninit ab fn.allocas 0) hpure)

/-- Prove `IRFnOk` for any call-free `x8`-`sret` void (`retCount = 0`, `stateVoidAbiSpec`)
    function with arbitrary escaped stack `fn.allocas` using `evalMProgPure`. -/
theorem irFnOk_of_evalMProgPure_sret_void {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
            (readCallArgValsSret rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb) :
    IRFnOk fn callees
      (abiCallSpecSret argCount 0 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) := by
  intro ab args
  simp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, hregs⟩ := packArgsSret_readCallArgVals_len harg hpack
      simp only [stateVoidAbiSpec]
      rw [sepConj_assoc]
      refine .pure_left fun hpreP => ?_
      obtain ⟨rwAllOut, hev, hdrop⟩ := heval rb ab hpreP
      have hmatch : AllocaRegionsMatch ab fn.allocas rwAllOut :=
        AllocaRegionsMatch_evalMProgPure
          (AllocaRegionsMatch_allocasToRWRegions ab fn.allocas (rwIn rb)) hev
      have hEntry :
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
            rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ emp := by
        rw [rwRegionsOwn_append]
        exact Entails.trans
          (sepConj_mono Entails.rfl (allocasUninit_to_rwRegionsOwn ab fn.allocas 0))
          (by sep_perm)
      refine .conseq hEntry ?_
      rw [hargs]
      refine evalMonadicFuel_sound_tail
        (MProgOk.of_evalMProgPure (tailPost := fun _ => ⌜False⌝) hev ?_)
        (fun _ _ => bupd_intro _) (fun _ => pure_elim False.elim)
      have hrec := AllocaRegionsMatch_reclaim hmatch
      rw [hdrop] at hrec
      have h1 :
          rwRegionsOwn rwAllOut ∗ regionsOwn (roOf rb) ∗ emp ⊢
            |==> (allocasUninit ab fn.allocas 0 ∗ rwRegionsOwn (rwOut rb) ∗ regionsOwn (roOf rb)) :=
        Entails.trans (sepConj_mono_left (regionsOwn (roOf rb) ∗ emp) hrec)
          (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine Entails.trans h1 (bupd_mono ?_)
      simp only [abiCallPostSret, ← hargs, hregs]
      sep_perm

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for call-free (`retCount = 1`)
    functions with arbitrary escaped stack `fn.allocas` via `evalMProgPure`. -/
theorem liftFnAtom_mprogPure_sound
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
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 1 := by first | rfl | decide)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 (retFn rb)], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retFn rwOut)
    argCount 1 hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty (irFnOk_of_evalMProgPure harg heval) (by decide)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for call-free void (`retCount = 0`)
    functions with arbitrary escaped stack `fn.allocas` via `evalMProgPure`. -/
theorem liftFnAtom_mprogPure_void_sound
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
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 0 := by first | rfl | decide)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn rwOut)
    argCount 0 hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty (irFnOk_of_evalMProgPure_void harg heval) (by decide)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for call-free relational 2-register
    (`x0`, `x1`) functions with arbitrary escaped stack `fn.allocas` via `evalMProgPure`. -/
theorem liftFnAtom_mprogPure_pairRel_sound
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
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 2 := by first | rfl | decide)
    (honly : OnlyArgsRets argCount 2
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut))
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ (r0 r1 : BitVec 64) (rwAllOut : List RWRegion),
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 r0, .i64 r1], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb ∧
        retRel rb r0 r1)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retRel rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (statePairRelAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retRel rwOut)
    argCount 2 hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty (irFnOk_of_evalMProgPure_pairRel harg heval) (by decide)

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` soundness for call-free `x8`-`sret` void
    (`retCount = 0`) functions with arbitrary escaped stack `fn.allocas` via `evalMProgPure`. -/
theorem liftFnAtom_mprogPure_sret_void_sound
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
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 0 := by first | rfl | decide)
    (honly : OnlyArgsRetsSret argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
            (readCallArgValsSret rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) :=
  liftFnAtom_abi_sret_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn rwOut)
    argCount 0 hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty (irFnOk_of_evalMProgPure_sret_void harg heval) (by decide)

private theorem irReaches_tail_eq {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {post : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp}
    {t1 t2 : List Val → SepProp} (h : t1 = t2)
    (hr : IRReaches fn callees ab post bid args P t1) :
    IRReaches fn callees ab post bid args P t2 :=
  h ▸ hr

/-- Disjointness- and VA-bound-aware `IRFnOk` bridge for call-free (`retCount = 1`, `stateAbiSpec`)
    functions via `evalMProgPure_sound_disjoint`: automatically extracts `AllocaBaseVaOk`,
    `RWRegionsDisjoint`, `RWRODisjoint`, `CallerRWDisjointAlloca`, and `CallerRODisjointAlloca`
    with zero `allAllocasNonNull` requirement. -/
theorem irFnOk_of_evalMProgPure_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (hpos : ∀ (i sz : Nat), fn.allocas[i]? = some sz → 0 < sz)
    (harg : argCount ≤ 8 := by decide)
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      preP rb →
      AllocaBaseVaOk fn.allocas ab →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem (roOf rb)) fn.allocas ab →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 (retFn rb)], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb) :
    IRFnOk fn callees
      (abiCallSpec argCount 1 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, hregs⟩ := packArgsAux_readCallArgVals_len harg hpack
      simp only [stateAbiSpec]
      rw [sepConj_assoc]
      refine .pure_left fun hpreP => ?_
      have hvaEnt : (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
          ⌜AllocaBaseVaOk fn.allocas ab⌝ :=
        Entails.trans (sepConj_elim_right _ _) (allocasUninit_va_bounds_all hpos)
      refine .assert_pure hvaEnt fun hva => ?_
      have hShape :
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
            (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp) ∗ allocasUninit ab fn.allocas 0 := by
        sep_perm
      refine .conseq hShape ?_
      rw [hargs]
      refine irReaches_tail_eq (by cases fn.allocas <;> rfl)
        (evalMProgPure_sound_disjoint
          (retVals := [.i64 (retFn rb)]) (rwOut := rwOut rb) (P := emp)
          (fun hdRW hdRO hcw hco => heval rb ab hpreP hva hdRW hdRO hcw hco) ?_)
      refine Entails.trans ?_ (bupd_intro _)
      simp only [abiCallPost, ← hargs, hregs]
      exact pure_sepConj_intro_left trivial (by sep_perm)

/-- Disjointness- and VA-bound-aware `IRFnOk` bridge for call-free void (`retCount = 0`,
    `stateVoidAbiSpec`) functions via `evalMProgPure_sound_disjoint`. -/
theorem irFnOk_of_evalMProgPure_void_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (hpos : ∀ (i sz : Nat), fn.allocas[i]? = some sz → 0 < sz)
    (harg : argCount ≤ 8 := by decide)
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      preP rb →
      AllocaBaseVaOk fn.allocas ab →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem (roOf rb)) fn.allocas ab →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb) :
    IRFnOk fn callees
      (abiCallSpec argCount 0 (stateVoidAbiSpec stackNeed preP roOf rwIn rwOut)) := by
  intro ab args
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, hregs⟩ := packArgsAux_readCallArgVals_len harg hpack
      simp only [stateVoidAbiSpec]
      rw [sepConj_assoc]
      refine .pure_left fun hpreP => ?_
      have hvaEnt : (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
          ⌜AllocaBaseVaOk fn.allocas ab⌝ :=
        Entails.trans (sepConj_elim_right _ _) (allocasUninit_va_bounds_all hpos)
      refine .assert_pure hvaEnt fun hva => ?_
      have hShape :
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
            (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp) ∗ allocasUninit ab fn.allocas 0 := by
        sep_perm
      refine .conseq hShape ?_
      rw [hargs]
      refine irReaches_tail_eq (by cases fn.allocas <;> rfl)
        (evalMProgPure_sound_disjoint
          (retVals := []) (rwOut := rwOut rb) (P := emp)
          (fun hdRW hdRO hcw hco => heval rb ab hpreP hva hdRW hdRO hcw hco) ?_)
      refine Entails.trans ?_ (bupd_intro _)
      simp only [abiCallPost, ← hargs, hregs]
      sep_perm

/-- `AllocaBaseBoundsOk` (non-null + VA-bound) disjointness-aware `IRFnOkAllocaBounds` bridge
    for call-free (`retCount = 1`, `stateAbiSpec`) functions via `evalMProgPure_sound_disjoint`. -/
theorem irFnOkAllocaBounds_of_evalMProgPure_disjoint {fn : IRFn} {callees : CalleeEnv}
    {argCount stackNeed : Nat}
    {preP : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {retFn : MachineRegs → BitVec 64}
    {rwOut : MachineRegs → List RWRegion}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      preP rb →
      AllocaBaseBoundsOk fn.allocas ab →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem (roOf rb)) fn.allocas ab →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 (retFn rb)], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb) :
    IRFnOkAllocaBounds fn callees
      (abiCallSpec argCount 1 (stateAbiSpec stackNeed preP roOf rwIn retFn rwOut)) := by
  intro ab args hab
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, hregs⟩ := packArgsAux_readCallArgVals_len harg hpack
      simp only [stateAbiSpec]
      rw [sepConj_assoc]
      refine .pure_left fun hpreP => ?_
      have hShape :
          (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb)) ∗ allocasUninit ab fn.allocas 0 ⊢
            (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ emp) ∗ allocasUninit ab fn.allocas 0 := by
        sep_perm
      refine .conseq hShape ?_
      rw [hargs]
      refine irReaches_tail_eq (by cases fn.allocas <;> rfl)
        (evalMProgPure_sound_disjoint
          (retVals := [.i64 (retFn rb)]) (rwOut := rwOut rb) (P := emp)
          (fun hdRW hdRO hcw hco => heval rb ab hpreP hab hdRW hdRO hcw hco) ?_)
      refine Entails.trans ?_ (bupd_intro _)
      simp only [abiCallPost, ← hargs, hregs]
      exact pure_sepConj_intro_left trivial (by sep_perm)

/-- End-to-end disjointness- and VA-bound-aware `CodeAtom` → `Carbon.AbiCallOk` soundness for
    call-free (`retCount = 1`) functions with arbitrary escaped stack `fn.allocas` via
    `evalMProgPure_sound_disjoint`. Requires NO `allAllocasNonNull` — works even for leaf
    functions with `maxCalleeStack = 0` and an escaped `alloca` at `sp + 0`. -/
theorem liftFnAtom_mprogPure_sound_disjoint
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
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 1 := by first | rfl | decide)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      preP rb →
      AllocaBaseVaOk fn.allocas ab →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem (roOf rb)) fn.allocas ab →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 (retFn rb)], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retFn rwOut)
    argCount 1 hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalMProgPure_disjoint
      (fn_allocas_pos_of_checkFnDecompiled hdec hentryBin) harg heval)
    (by decide)

/-- Void (`retCount = 0`) counterpart of `liftFnAtom_mprogPure_sound_disjoint` (zero `hnonnull`). -/
theorem liftFnAtom_mprogPure_void_sound_disjoint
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
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 0 := by first | rfl | decide)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      preP rb →
      AllocaBaseVaOk fn.allocas ab →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem (roOf rb)) fn.allocas ab →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) :=
  liftFnAtom_abi_sound atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn rwOut)
    argCount 0 hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty
    (irFnOk_of_evalMProgPure_void_disjoint
      (fn_allocas_pos_of_checkFnDecompiled hdec hentryBin) harg heval)
    (by decide)

/-- `AllocaBaseBoundsOk` (non-null + VA-bound) variant of `liftFnAtom_mprogPure_sound_disjoint`
    for functions whose layout satisfies `allAllocasNonNull = true`. -/
theorem liftFnAtom_mprogPure_sound_disjoint_bounds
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
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs 1 := by first | rfl | decide)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (heval : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      preP rb →
      AllocaBaseBoundsOk fn.allocas ab →
      RWRegionsDisjoint (rwIn rb) →
      RWRODisjoint (rwIn rb) (sepRegionsToMem (roOf rb)) →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem (roOf rb)) fn.allocas ab →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem (roOf rb))
          (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
            (readCallArgVals rb argCount))
          (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) =
          some ([.i64 (retFn rb)], rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut rb)
    (harg : argCount ≤ 8 := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) :=
  liftFnAtom_abi_sound_alloca_bounds atom m hints fn (calleeEnvEmpty pl m.symSigs)
    (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
      preP roOf rwIn retFn rwOut)
    argCount 1 hctx hdec hall64 hentryBin hlocs hrets rfl honly
    calleeAbiEnv_empty (irFnOkAllocaBounds_of_evalMProgPure_disjoint harg heval)
    (by decide) hnonnull

/-! ## Full AAPCS64 7- & 8-Argument (`x0..x7`) Helpers -/

export VDec.Lift (regsOfArgs_7 regsOfArgs_8 abiCallPre_7 abiCallPre_8 irFnOk_abi7 irFnOk_abi8)

/-- 7-argument (`x0..x6`) specialization of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_abi7
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs 7 := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets 7 retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb 7) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb 7))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb 7) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_monadic_sound atom m hints fn callees abiSpec 7 retCount
    roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly
    hcallees hpre hmprog (by decide) hret hcallAddr

/-- 8-argument (`x0..x7`) specialization of `liftFnAtom_monadic_sound`. -/
theorem liftFnAtom_monadic_abi8
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs 8 := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets 8 retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb 8) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb 8))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb 8) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_monadic_sound atom m hints fn callees abiSpec 8 retCount
    roOf rwIn frameIn fuelOf hctx hdec hall64 hentryBin hlocs hrets hstack honly
    hcallees hpre hmprog (by decide) hret hcallAddr

/-! ## `mprog_call` Tactic (Automatic `MProgOk` Direct & Tail Call Stepping) -/

/-- Tail-call step helper for `rw = []`, `ro = []`, `tailReclaim = none` (used by `mprog_call`). -/
theorem mprog_tailCall_frame {callees : CalleeEnv}
    {tailPost : List Val → SepProp}
    {α : Type} {sym : SymId} {args : List Val}
    {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hret : ∀ rv : List Val, spec.post args rv ∗ R ⊢ tailPost rv) :
    MProgOk callees [] tailPost (.tailCall sym args) [] P Q none := by
  refine MProgOk.tailCall hcall ?_ (fun rv => Entails.trans (hret rv) (bupd_intro _))
  simp only [rwRegionsOwn, regionsOwn, emp_sepConj, tailPreWith]
  exact hpre

/-- Tail-call step helper for `rw = []`, `ro = []`, `tailReclaim = none` with reduced postcondition
    (used by `mprog_call`). -/
theorem mprog_tailCall_frame_post {callees : CalleeEnv}
    {tailPost : List Val → SepProp}
    {α : Type} {sym : SymId} {args : List Val}
    {P R : SepProp} {postP : List Val → SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpostEq : ∀ rv : List Val, spec.post args rv = postP rv)
    (hret : ∀ rv : List Val, postP rv ∗ R ⊢ tailPost rv) :
    MProgOk callees [] tailPost (.tailCall sym args) [] P Q none := by
  refine MProgOk.tailCall hcall ?_ (fun rv => by rw [hpostEq rv]; exact Entails.trans (hret rv) (bupd_intro _))
  simp only [rwRegionsOwn, regionsOwn, emp_sepConj, tailPreWith]
  exact hpre

/-- Tail-call step helper for arbitrary `rw`/`ro` and `tailReclaim = none` with reduced
    postcondition: frames `P` against `spec.pre args` and forwards `rwRegionsOwn rw ∗ regionsOwn ro`
    into the tail frame (used by `mprog_call`). -/
theorem mprog_tailCall_ro_rw_frame_post {callees : CalleeEnv}
    {ro : List SepRegion}
    {tailPost : List Val → SepProp}
    {α : Type} {sym : SymId} {args : List Val}
    {rw : List RWRegion} {P R : SepProp} {postP : List Val → SepProp}
    {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpostEq : ∀ rv : List Val, spec.post args rv = postP rv)
    (hret : ∀ rv : List Val, postP rv ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢ tailPost rv) :
    MProgOk callees ro tailPost (.tailCall sym args) rw P Q none := by
  refine MProgOk.tailCall (R := rwRegionsOwn rw ∗ regionsOwn ro ∗ R) hcall ?_
    (fun rv => by rw [hpostEq rv]; exact Entails.trans (hret rv) (bupd_intro _))
  refine Entails.trans (sepConj_mono_right (rwRegionsOwn rw) (sepConj_mono_right (regionsOwn ro) hpre)) ?_
  refine Entails.trans (sepConj_mono_right (rwRegionsOwn rw) (bupd_frame_l _ _)) ?_
  refine Entails.trans (bupd_frame_l _ _) ?_
  refine bupd_mono ?_
  simp only [tailPreWith]
  sep_perm

/-- Rewrite helper for `mprog_call` pre-framing (`pre1 = pre2`). -/
theorem mprog_bupd_pre_rw {P pre1 pre2 R : SepProp}
    (hEq : pre1 = pre2) (h : P ⊢ |==> (pre2 ∗ R)) :
    P ⊢ |==> (pre1 ∗ R) :=
  hEq ▸ h

namespace CallMeta

open Lean Meta Elab Tactic

private meta def sepPropTy : Expr := mkConst ``Carbon.SepProp
private meta def bv64Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 64)
private meta def valTy : Expr := mkConst ``VDec.IR.Val

private meta def mkSepConj (a b : Expr) : Expr :=
  mkApp2 (mkConst ``Carbon.sepConj) a b

private meta def getNatLit? (e : Expr) : Option Nat :=
  let e := e.cleanupAnnotations
  if let some n := e.rawNatLit? then some n
  else if e.isAppOfArity ``OfNat.ofNat 3 then (e.getArg! 1).rawNatLit?
  else none

private meta partial def listLen? (e : Expr) : Option Nat :=
  let e := e.cleanupAnnotations
  if e.isAppOfArity ``List.nil 1 then some 0
  else if e.isAppOfArity ``List.cons 3 then
    (listLen? (e.getArg! 2)).map (· + 1)
  else none

private meta def isEmptyList (e : Expr) : Bool :=
  (e.cleanupAnnotations).isAppOfArity ``List.nil 1

private meta def isOptionNone (e : Expr) : Bool :=
  (e.cleanupAnnotations).isAppOfArity ``Option.none 1

private meta structure MProgOkParts where
  callees : Expr
  ro : Expr
  tailPost : Expr
  α : Expr
  p : Expr
  rw : Expr
  P : Expr
  Q : Expr
  tailReclaim : Expr

private meta def parseMProgOk? (target : Expr) : Option MProgOkParts :=
  if target.isAppOfArity ``VDec.Extract.MProgOk 9 then
    let a := target.getAppArgs
    some ⟨a[0]!, a[1]!, a[2]!, a[3]!, a[4]!, a[5]!, a[6]!, a[7]!, a[8]!⟩
  else if target.isAppOfArity ``VDec.Extract.MProgOkCore 9 then
    let a := target.getAppArgs
    some ⟨a[0]!, a[1]!, a[2]!, a[4]!, a[5]!, a[6]!, a[7]!, a[8]!, a[3]!⟩
  else none

/-- Normalize the head of an `MProgOk` program to expose `.call` or `.tailCall` without
    zeta-expanding surrounding `let` bindings. -/
private meta partial def normalizeToCallHead : TacticM Unit := do
  let g ← getMainGoal
  let target ← g.withContext do instantiateMVars (← g.getType)
  let some (fn, args, pIdx) := VDec.Extract.Meta.getMProgOkProg? target | return
  let p := args[pIdx]!
  if let Expr.letE n ty val body _ := p then
    let g' ← g.withContext do VDec.Extract.Meta.hoistMProgLet g fn args pIdx n ty val body
    replaceMainGoal [g']
    normalizeToCallHead
    return
  match p.getAppFn.constName? with
  | some ``Bind.bind =>
      evalTactic (← `(tactic| rw [MProg.bind_eq]))
      normalizeToCallHead
  | some ``SeqRight.seqRight =>
      evalTactic (← `(tactic| rw [MProg.seqRight_eq]))
      normalizeToCallHead
  | some ``VDec.Extract.MProg.doCall =>
      evalTactic (← `(tactic| rw [MProg.doCall]))
      normalizeToCallHead
  | some ``VDec.Extract.MProg.bind =>
      let bArgs := p.getAppArgs
      if bArgs.size ≥ 4 then
        let p1 := bArgs[2]!
        let cont := bArgs[3]!
        if let Expr.letE n ty val body _ := p1 then
          let newBind := mkAppN p.getAppFn (bArgs.set! 2 body |>.set! 3 (cont.liftLooseBVars 0 1))
          let g' ← g.withContext do VDec.Extract.Meta.hoistMProgLet g fn args pIdx n ty val newBind
          replaceMainGoal [g']
          normalizeToCallHead
          return
        match p1.getAppFn.constName? with
        | some ``Bind.bind =>
            evalTactic (← `(tactic| (rw [MProg.bind_eq]; rw [MProg.bind_assoc])))
            normalizeToCallHead
        | some ``SeqRight.seqRight =>
            evalTactic (← `(tactic| (rw [MProg.seqRight_eq]; rw [MProg.bind_assoc])))
            normalizeToCallHead
        | some ``VDec.Extract.MProg.bind =>
            evalTactic (← `(tactic| rw [MProg.bind_assoc]))
            normalizeToCallHead
        | some ``VDec.Extract.MProg.doCall =>
            evalTactic (← `(tactic| rw [MProg.doCall_bind]))
            normalizeToCallHead
        | some ``VDec.Extract.MProg.call =>
            evalTactic (← `(tactic| rw [MProg.call_bind]))
            normalizeToCallHead
        | some ``VDec.Extract.MProg.tailCall =>
            evalTactic (← `(tactic| rw [MProg.tailCall_bind]))
            normalizeToCallHead
        | _ => return
  | _ => return

/-- Build a focused `Simp.Context` for reducing `abiCallSpec*` / `abiCallPre*` / `abiCallPost*` /
    `regsOfArgs*` and (optionally) one exposed `AbiSpec` definition head. -/
private meta def mkAbiSimpCtx (extraUnfold? : Option Name := none) : MetaM Simp.Context := do
  let mut thms : SimpTheorems := {}
  let env ← getEnv
  for decl in #[``VDec.IR.IRCallSpec.pre, ``VDec.IR.IRCallSpec.post,
      ``VDec.Lift.abiCallSpec, ``VDec.Lift.abiCallSpecSret,
      ``VDec.Lift.abiCallSpecAddr, ``VDec.Lift.abiCallSpecLocs,
      ``VDec.IR.envGet, ``VDec.IR.envGetList] do
    thms ← thms.addDeclToUnfold decl
  if let some c := extraUnfold? then
    if let some (.defnInfo _) := env.find? c then
      thms ← thms.addDeclToUnfold c
  for lem in #[
      ``VDec.Lift.abiCallPre_0, ``VDec.Lift.abiCallPre_1, ``VDec.Lift.abiCallPre_2,
      ``VDec.Lift.abiCallPre_3, ``VDec.Lift.abiCallPre_4, ``VDec.Lift.abiCallPre_5,
      ``VDec.Lift.abiCallPre_6, ``VDec.Lift.abiCallPre_7, ``VDec.Lift.abiCallPre_8,
      ``VDec.Lift.abiCallPreSret_0, ``VDec.Lift.abiCallPreSret_1, ``VDec.Lift.abiCallPreSret_2,
      ``VDec.Lift.abiCallPreSret_3, ``VDec.Lift.abiCallPreSret_4, ``VDec.Lift.abiCallPreSret_5,
      ``VDec.Lift.abiCallPreSret_6, ``VDec.Lift.abiCallPreSret_7, ``VDec.Lift.abiCallPreSret_8,
      ``VDec.Lift.abiCallPost_0, ``VDec.Lift.abiCallPost_1, ``VDec.Lift.abiCallPost_2,
      ``VDec.Lift.abiCallPostSret_0, ``VDec.Lift.abiCallPostSret_1, ``VDec.Lift.abiCallPostSret_2,
      ``VDec.Lift.abiCallPostLocs_0, ``VDec.Lift.abiCallPostLocs_1, ``VDec.Lift.abiCallPostLocs_2,
      ``VDec.Lift.abiCallPostAddr_0_0, ``VDec.Lift.abiCallPostAddr_0_1, ``VDec.Lift.abiCallPostAddr_0_2,
      ``VDec.Lift.abiCallPostAddr_1_0, ``VDec.Lift.abiCallPostAddr_1_1, ``VDec.Lift.abiCallPostAddr_1_2,
      ``VDec.Lift.abiCallPostAddr_2_0, ``VDec.Lift.abiCallPostAddr_2_1, ``VDec.Lift.abiCallPostAddr_2_2,
      ``VDec.Lift.abiCallPostAddr_3_0, ``VDec.Lift.abiCallPostAddr_3_1, ``VDec.Lift.abiCallPostAddr_3_2,
      ``VDec.Lift.abiCallPostAddr_4_0, ``VDec.Lift.abiCallPostAddr_4_1, ``VDec.Lift.abiCallPostAddr_4_2,
      ``VDec.Lift.abiCallPostAddr_5_0, ``VDec.Lift.abiCallPostAddr_5_1, ``VDec.Lift.abiCallPostAddr_5_2,
      ``VDec.Lift.abiCallPostAddr_6_0, ``VDec.Lift.abiCallPostAddr_6_1, ``VDec.Lift.abiCallPostAddr_6_2,
      ``VDec.Lift.abiCallPostAddr_7_0, ``VDec.Lift.abiCallPostAddr_7_1, ``VDec.Lift.abiCallPostAddr_7_2,
      ``VDec.Lift.abiCallPostAddr_8_0, ``VDec.Lift.abiCallPostAddr_8_1, ``VDec.Lift.abiCallPostAddr_8_2,
      ``VDec.Lift.regsOfArgs_0, ``VDec.Lift.regsOfArgs_1, ``VDec.Lift.regsOfArgs_2,
      ``VDec.Lift.regsOfArgs_3, ``VDec.Lift.regsOfArgs_4, ``VDec.Lift.regsOfArgs_5,
      ``VDec.Lift.regsOfArgs_6, ``VDec.Lift.regsOfArgs_7, ``VDec.Lift.regsOfArgs_8,
      ``VDec.Lift.regsOfArgsSret_0, ``VDec.Lift.regsOfArgsSret_1, ``VDec.Lift.regsOfArgsSret_2,
      ``VDec.Lift.regsOfArgsSret_3, ``VDec.Lift.regsOfArgsSret_4, ``VDec.Lift.regsOfArgsSret_5,
      ``VDec.Lift.regsOfArgsSret_6, ``VDec.Lift.regsOfArgsSret_7, ``VDec.Lift.regsOfArgsSret_8] do
    thms ← thms.addConst lem
  let cfg : Simp.Config := {
    dsimp := true, beta := true, iota := true, proj := true,
    zeta := false, zetaDelta := false, decide := false
  }
  Simp.mkContext cfg (simpTheorems := #[thms]) (congrTheorems := ← getSimpCongrTheorems)

/-- Extract the head constant name of the underlying `AbiSpec` inside `abiCallSpec*`. -/
private meta def abiSpecHeadConst? (spec : Expr) : Option Name :=
  let s := spec.cleanupAnnotations
  let abiE? :=
    if s.isAppOfArity ``VDec.Lift.abiCallSpec 3 then some (s.getArg! 2)
    else if s.isAppOfArity ``VDec.Lift.abiCallSpecSret 3 then some (s.getArg! 2)
    else if s.isAppOfArity ``VDec.Lift.abiCallSpecAddr 3 then some (s.getArg! 2)
    else if s.isAppOfArity ``VDec.Lift.abiCallSpecLocs 3 then some (s.getArg! 2)
    else none
  match abiE? with
  | some abiE =>
      match abiE.cleanupAnnotations.getAppFn.constName? with
      | some c => if c == ``Carbon.AbiSpec.mk then none else some c
      | none => none
  | none => none

private meta def reduceAbiExpr (e : Expr) (extraUnfold? : Option Name := none) :
    MetaM (Expr × Expr) := do
  let ctx ← mkAbiSimpCtx extraUnfold?
  let (res, _) ← Meta.simp e ctx #[]
  let eqPrf := res.proof?.getD (← mkEqRefl res.expr)
  return (res.expr, eqPrf)

private meta partial def collectSepAtoms (e : Expr) (acc : Array Expr := #[]) : Array Expr :=
  let e := e.cleanupAnnotations
  if e.isAppOfArity ``Carbon.sepConj 2 then
    let acc := collectSepAtoms (e.getArg! 0) acc
    collectSepAtoms (e.getArg! 1) acc
  else if e.isConstOf ``Carbon.emp then
    acc
  else
    acc.push e

private meta def foldSepAtoms (atoms : Array Expr) : Expr :=
  if atoms.isEmpty then mkConst ``Carbon.emp
  else
    let rec go : Nat → Expr → Expr
      | 0, acc => acc
      | k + 1, acc => go k (mkSepConj atoms[k]! acc)
    go (atoms.size - 1) atoms[atoms.size - 1]!

/-- Try to discharge a `Prop` subgoal using cheap local/decidable tactics. -/
private meta def tryClosePropGoal (g : MVarId) : TacticM Bool := do
  let saved ← Tactic.saveState
  try
    let savedGoals ← getGoals
    setGoals [g]
    evalTactic (← `(tactic| first | assumption | rfl | decide | omega))
    let rem ← getGoals
    setGoals savedGoals
    if rem.isEmpty then return true
    saved.restore
    return false
  catch _ =>
    saved.restore
    return false

private meta partial def decomposeHasCall (g : MVarId) (eqs : Array MVarId) (others : Array MVarId) :
    MetaM (Array MVarId × Array MVarId) := do
  let ty ← instantiateMVars (← g.getType)
  if ty.isAppOfArity ``Exists 2 then
    let gs ← g.apply (mkConst ``Exists.intro [← mkFreshLevelMVar])
    let mut body? : Option MVarId := none
    for sub in gs do
      if ← isProp (← sub.getType) then
        body? := some sub
    match body? with
    | some bg => decomposeHasCall bg eqs others
    | none => return (eqs, others.push g)
  else if ty.isAppOfArity ``And 2 then
    let gs ← g.apply (mkConst ``And.intro)
    let mut eqAcc := eqs
    let mut othAcc := others
    for sub in gs do
      let (e', o') ← decomposeHasCall sub eqAcc othAcc
      eqAcc := e'; othAcc := o'
    return (eqAcc, othAcc)
  else if ty.isAppOfArity ``Eq 3 then
    return (eqs.push g, others)
  else
    return (eqs, others.push g)

/-- Try to prove `callees.hasCall sym spec` from the local context or by unfolding `callees` /
    `calleeEnvOfList` / `calleePredAt` and closing `∃ ..., spec = ...`. Returns `(prf, sideGoals)`. -/
private meta def tryProveHasCall (callees sym spec : Expr) :
    TacticM (Option (Expr × List MVarId)) := do
  let hasCallTy := mkApp3 (mkConst ``VDec.IR.CalleeEnv.hasCall) callees sym spec
  -- 1. Check local context first.
  let lctx ← getLCtx
  for decl in lctx do
    if decl.isImplementationDetail then continue
    if ← isDefEq decl.type hasCallTy then
      return some (decl.toExpr, [])
  -- 2. Unfold `callees` / `calleeEnvOfList` / `calleePredAt` and solve `∃ / ∧ / Eq`.
  let saved ← Tactic.saveState
  try
    let mvar ← mkFreshExprSyntheticOpaqueMVar hasCallTy
    let mut thms : SimpTheorems := {}
    let env ← getEnv
    for decl in #[``VDec.IR.CalleeEnv.hasCall, ``VDec.Lift.calleeEnvOfList,
        ``VDec.Lift.calleeEnvOfListWithAddr, ``VDec.Lift.calleePredAt] do
      thms ← thms.addDeclToUnfold decl
    if let some c := callees.cleanupAnnotations.getAppFn.constName? then
      if c != ``VDec.IR.CalleeEnv.mk then
        if let some (.defnInfo _) := env.find? c then
          thms ← thms.addDeclToUnfold c
    let cfg : Simp.Config := {
      dsimp := true, beta := true, iota := true, proj := true,
      zeta := false, zetaDelta := false, decide := false
    }
    let simpCtx ← Simp.mkContext cfg (simpTheorems := #[thms]) (congrTheorems := ← getSimpCongrTheorems)
    let (res, _) ← Meta.simp hasCallTy simpCtx #[]
    let redTy := res.expr
    let redMVar ← mkFreshExprSyntheticOpaqueMVar redTy
    let (eqGoals, otherGoals) ← decomposeHasCall redMVar.mvarId! #[] #[]
    -- Solve `Eq` goals first so existential witnesses unify before checking side conditions.
    for eg in eqGoals do
      let egTy ← instantiateMVars (← eg.getType)
      if egTy.isAppOfArity ``Eq 3 then
        let lhs := egTy.getArg! 1
        let rhs := egTy.getArg! 2
        if ← isDefEq lhs rhs then
          eg.assign (← mkEqRefl lhs)
        else
          saved.restore
          return none
      else
        saved.restore
        return none
    let mut remOthers : List MVarId := []
    for og in otherGoals do
      if !(← tryClosePropGoal og) then
        remOthers := remOthers ++ [og]
    let redPrf ← instantiateMVars redMVar
    let fullPrf := match res.proof? with
      | some hEq => mkApp4 (mkConst ``Eq.mpr [Level.zero]) hasCallTy redTy hEq redPrf
      | none => redPrf
    mvar.mvarId!.assign fullPrf
    let finalPrf ← instantiateMVars mvar
    return some (finalPrf, remOthers)
  catch _ =>
    saved.restore
    return none

/-- Resolve `(spec, hcall, extraGoals)` from an optional user argument (`IRCallSpec`, `AbiSpec`,
    or `callees.hasCall sym spec`), or auto-discover from local context / `callees`. -/
private meta def resolveSpecAndHasCall (callees sym args : Expr) (rc? : Option Nat)
    (specArg? : Option (TSyntax `term)) : TacticM (Expr × Expr × List MVarId) := do
  match specArg? with
  | none =>
      -- 1. Look for a local `h : callees.hasCall sym ?spec`.
      let lctx ← getLCtx
      for decl in lctx do
        if decl.isImplementationDetail then continue
        let ty := decl.type.cleanupAnnotations
        if ty.isAppOfArity ``VDec.IR.CalleeEnv.hasCall 3 then
          if (← isDefEq (ty.getArg! 0) callees) && (← isDefEq (ty.getArg! 1) sym) then
            return (← instantiateMVars (ty.getArg! 2), decl.toExpr, [])
      -- 2. Try inferring `spec` directly from `callees.hasCall sym ?spec` (e.g. `fun s => s = ...`).
      let specMVar ← mkFreshExprMVar (some (mkConst ``VDec.IR.IRCallSpec))
      if let some (hcall, side) ← tryProveHasCall callees sym specMVar then
        let specVal ← instantiateMVars specMVar
        if !(← hasAssignableMVar specVal) then
          return (specVal, hcall, side)
      throwError "mprog_call: could not auto-infer callee spec for symbol {sym}; pass `mprog_call <spec>` or `mprog_call <hcall>`"
  | some stx =>
      let (e, holes) ← elabTermWithHoles stx none `mprog_call (allowNaturalHoles := true)
      let eTy ← instantiateMVars (← inferType e)
      -- Case 1: explicit `hcall : callees.hasCall sym spec`.
      if eTy.cleanupAnnotations.isAppOfArity ``VDec.IR.CalleeEnv.hasCall 3 then
        let specMVar ← mkFreshExprMVar (some (mkConst ``VDec.IR.IRCallSpec))
        let wantTy := mkApp3 (mkConst ``VDec.IR.CalleeEnv.hasCall) callees sym specMVar
        if ← isDefEq eTy wantTy then
          return (← instantiateMVars specMVar, e, holes)
        throwError "mprog_call: proof `{stx}` has type `{eTy}`, expected `{wantTy}`"
      -- Case 2: explicit `IRCallSpec`.
      if ← isDefEq eTy (mkConst ``VDec.IR.IRCallSpec) then
        if let some (hcall, side) ← tryProveHasCall callees sym e then
          return (e, hcall, holes ++ side)
        let hcallMVar ← mkFreshExprSyntheticOpaqueMVar
          (mkApp3 (mkConst ``VDec.IR.CalleeEnv.hasCall) callees sym e)
        return (e, hcallMVar, holes ++ [hcallMVar.mvarId!])
      -- Case 3: explicit `Carbon.AbiSpec` — auto-wrap with `abiCallSpec` / `abiCallSpecSret` / `abiCallSpecAddr`.
      if ← isDefEq eTy (mkConst ``Carbon.AbiSpec) then
        let some nArgs := listLen? args
          | throwError "mprog_call: cannot infer argument count from symbolic args `{args}`; pass an explicit `IRCallSpec`"
        let rcs : List Nat := match rc? with | some rc => [rc] | none => [0, 1, 2]
        let mut cands : Array Expr := #[]
        for rc in rcs do
          cands := cands.push (mkApp3 (mkConst ``VDec.Lift.abiCallSpec) (mkNatLit nArgs) (mkNatLit rc) e)
          if nArgs ≥ 1 then
            cands := cands.push (mkApp3 (mkConst ``VDec.Lift.abiCallSpecSret) (mkNatLit (nArgs - 1)) (mkNatLit rc) e)
          cands := cands.push (mkApp3 (mkConst ``VDec.Lift.abiCallSpecAddr) (mkNatLit nArgs) (mkNatLit rc) e)
        let mut best? : Option (Expr × Expr × List MVarId) := none
        for cand in cands do
          if let some (hcall, side) ← tryProveHasCall callees sym cand then
            if side.isEmpty then
              return (cand, hcall, holes)
            if best?.isNone then
              best? := some (cand, hcall, holes ++ side)
        if let some res := best? then
          return res
        let fallback := cands[0]!
        let hcallMVar ← mkFreshExprSyntheticOpaqueMVar
          (mkApp3 (mkConst ``VDec.IR.CalleeEnv.hasCall) callees sym fallback)
        return (fallback, hcallMVar, holes ++ [hcallMVar.mvarId!])
      throwError "mprog_call: argument `{stx}` has type `{eTy}`; expected `IRCallSpec`, `AbiSpec`, or `CalleeEnv.hasCall`"

/-- Build `h : spatial ∗ R ⊢ target ∗ R` when `target` is a permutation of `⌜φ₁⌝ ∗ ... ∗ spatial`,
    returning `(h, remainingPureGoals)`. -/
private meta def buildPureAugmentedPreEnt (spatial target : Expr) (pures : Array Expr) :
    TacticM (Expr × List MVarId) := do
  -- Prove `spatial ⊢ target` by introducing pure facts and closing via `sep_perm`.
  let entTy := mkApp2 (mkConst ``Carbon.Entails) spatial target
  let mvar ← mkFreshExprSyntheticOpaqueMVar entTy
  let mut curGoal := mvar.mvarId!
  let mut sideGoals : List MVarId := []
  -- Construct `⌜φ₁⌝ ∗ ... ∗ ⌜φₘ⌝ ∗ spatial` and prove `spatial ⊢ that` via `sepPure_intro`,
  -- then permute `that = target` via `sep_perm`.
  let mut aug := spatial
  let mut prf : Expr := mkApp (mkConst ``Carbon.Entails.refl) spatial
  for p in pures.reverse do
    let phi := p.getArg! 0
    let hPhiMVar ← mkFreshExprSyntheticOpaqueMVar phi
    if !(← tryClosePropGoal hPhiMVar.mvarId!) then
      sideGoals := hPhiMVar.mvarId! :: sideGoals
    let hPhi ← instantiateMVars hPhiMVar
    -- `pure_sepConj_intro_left : φ → (P ⊢ Q) → (P ⊢ ⌜φ⌝ ∗ Q)`
    prf := mkApp5 (mkConst ``Carbon.pure_sepConj_intro_left) phi spatial aug hPhi prf
    aug := mkSepConj p aug
  let permTy ← mkEq aug target
  let permMVar ← mkFreshExprSyntheticOpaqueMVar permTy
  let savedGoals ← getGoals
  setGoals [permMVar.mvarId!]
  evalTactic (← `(tactic| sep_perm))
  let rem ← getGoals
  setGoals savedGoals
  if !rem.isEmpty then
    throwError "mprog_call: internal permutation mismatch between `{aug}` and `{target}`"
  let hPerm ← instantiateMVars permMVar
  let fullPrf := mkApp5 (mkConst ``Carbon.Entails.trans) spatial aug target prf
    (mkApp3 (mkConst ``Carbon.Entails.of_eq) aug target hPerm)
  curGoal.assign fullPrf
  return (← instantiateMVars mvar, sideGoals)

/-- Auto-frame `P` against `rawPre` (`spec.pre args`), returning `(R, hpre : P ⊢ |==> (rawPre ∗ R), sideGoals)`. -/
private meta def framePreGoal (P rawPre : Expr) (abiSpecHead? : Option Name) :
    TacticM (Expr × Expr × List MVarId) := do
  let (pre1, hEq1) ← reduceAbiExpr rawPre none
  let (pre2, hEq12) ← match abiSpecHead? with
    | some c => reduceAbiExpr pre1 (some c)
    | none => pure (pre1, ← mkEqRefl pre1)
  let hEq2 := mkApp6 (mkConst ``Eq.trans [Level.one]) sepPropTy rawPre pre1 pre2 hEq1 hEq12
  let wrapBupd (targetPre hTargetEq R : Expr) (hEnt : Expr) : MetaM Expr := do
    -- `hEnt : P ⊢ targetPre ∗ R`, `hTargetEq : rawPre = targetPre`
    let rhsTarget := mkSepConj targetPre R
    let hBupdTarget := mkApp5 (mkConst ``Carbon.Entails.trans) P rhsTarget
      (mkApp (mkConst ``Carbon.bupd) rhsTarget) hEnt (mkApp (mkConst ``Carbon.bupd_intro) rhsTarget)
    return mkApp6 (mkConst ``VDec.Extract.mprog_bupd_pre_rw) P rawPre targetPre R hTargetEq hBupdTarget
  let tryTarget (targetPre hTargetEq : Expr) : TacticM (Option (Expr × Expr × List MVarId)) := do
    let targetClean := targetPre.cleanupAnnotations
    -- 1. Empty precondition (`emp`): keep `R = P`.
    if targetClean.isConstOf ``Carbon.emp then
      let empEq := mkApp (mkConst ``Carbon.emp_sepConj) P
      let hEnt := mkApp3 (mkConst ``Carbon.Entails.of_eq) P (mkSepConj targetClean P)
        (mkApp4 (mkConst ``Eq.symm [Level.one]) sepPropTy (mkSepConj targetClean P) P empEq)
      let hpre ← wrapBupd targetClean hTargetEq P hEnt
      return some (P, hpre, [])
    -- 2. Local hypothesis `h : P ⊢ targetPre` or `h : P ⊢ |==> targetPre` (with `R = emp`).
    let empC := mkConst ``Carbon.emp
    let lctx ← getLCtx
    for decl in lctx do
      if decl.isImplementationDetail then continue
      if ← isDefEq decl.type (mkApp2 (mkConst ``Carbon.Entails) P targetPre) then
        let sepEmpEq := mkApp (mkConst ``Carbon.sepConj_emp) targetPre
        let hToEmp := mkApp3 (mkConst ``Carbon.Entails.of_eq) targetPre (mkSepConj targetPre empC)
          (mkApp4 (mkConst ``Eq.symm [Level.one]) sepPropTy (mkSepConj targetPre empC) targetPre sepEmpEq)
        let hEnt := mkApp5 (mkConst ``Carbon.Entails.trans) P targetPre (mkSepConj targetPre empC)
          decl.toExpr hToEmp
        let hpre ← wrapBupd targetPre hTargetEq empC hEnt
        return some (empC, hpre, [])
      if ← isDefEq decl.type (mkApp2 (mkConst ``Carbon.Entails) P (mkApp (mkConst ``Carbon.bupd) targetPre)) then
        let sepEmpEq := mkApp (mkConst ``Carbon.sepConj_emp) targetPre
        let hToEmp := mkApp3 (mkConst ``Carbon.Entails.of_eq) targetPre (mkSepConj targetPre empC)
          (mkApp4 (mkConst ``Eq.symm [Level.one]) sepPropTy (mkSepConj targetPre empC) targetPre sepEmpEq)
        let hBupdEmp := mkApp5 (mkConst ``Carbon.Entails.trans) P
          (mkApp (mkConst ``Carbon.bupd) targetPre)
          (mkApp (mkConst ``Carbon.bupd) (mkSepConj targetPre empC))
          decl.toExpr (mkApp3 (mkConst ``Carbon.bupd_mono) targetPre (mkSepConj targetPre empC) hToEmp)
        let hpre := mkApp6 (mkConst ``VDec.Extract.mprog_bupd_pre_rw)
          P rawPre targetPre empC hTargetEq hBupdEmp
        return some (empC, hpre, [])
    -- 3. Direct spatial framing via `Carbon.pullAtomsToFront`.
    try
      let pullRes ← Carbon.pullAtomsToFront P targetPre (dupPersistent := true)
      let R := pullRes.frameExpr
      let hEnt := mkApp3 (mkConst ``Carbon.Entails.of_eq) P (mkSepConj targetPre R) pullRes.eqProof
      let hpre ← wrapBupd targetPre hTargetEq R hEnt
      return some (R, hpre, [])
    catch _ => pure ()
    -- 4. Pure-conjunct split: pull spatial atoms from `P`, prove pure side-conditions.
    let atoms := collectSepAtoms targetPre
    let mut pures : Array Expr := #[]
    let mut spatials : Array Expr := #[]
    for a in atoms do
      if a.cleanupAnnotations.isAppOfArity ``Carbon.pure 1 then
        pures := pures.push a.cleanupAnnotations
      else
        spatials := spatials.push a
    if pures.size > 0 then
      let spatialPre := foldSepAtoms spatials
      try
        let (R, hPull) ←
          if spatials.isEmpty then
            let empEq := mkApp (mkConst ``Carbon.emp_sepConj) P
            pure (P, mkApp3 (mkConst ``Carbon.Entails.of_eq) P (mkSepConj empC P)
              (mkApp4 (mkConst ``Eq.symm [Level.one]) sepPropTy (mkSepConj empC P) P empEq))
          else
            let pullRes ← Carbon.pullAtomsToFront P spatialPre (dupPersistent := true)
            pure (pullRes.frameExpr,
              mkApp3 (mkConst ``Carbon.Entails.of_eq) P (mkSepConj spatialPre pullRes.frameExpr) pullRes.eqProof)
        let (hAug, sideGoals) ← buildPureAugmentedPreEnt spatialPre targetPre pures
        let hMono := mkApp4 (mkConst ``Carbon.sepConj_mono_left) spatialPre targetPre R hAug
        let hEnt := mkApp5 (mkConst ``Carbon.Entails.trans) P (mkSepConj spatialPre R)
          (mkSepConj targetPre R) hPull hMono
        let hpre ← wrapBupd targetPre hTargetEq R hEnt
        return some (R, hpre, sideGoals)
      catch _ => pure ()
    return none
  if let some res ← tryTarget pre1 hEq1 then
    return res
  if abiSpecHead?.isSome then
    if let some res ← tryTarget pre2 hEq2 then
      return res
  let exposeHint ← match abiSpecHead? with
    | some c =>
        match (← getEnv).find? c with
        | some (.defnInfo _) => pure m!""
        | _ => pure m!"\n  (hint: `{c}` has no exported body in this `module`; mark `def {c}` with `@[expose]` so `mprog_call` can unfold `.pre`/`.post`)"
    | none => pure m!""
  throwError "mprog_call: could not frame callee precondition\n  {pre2}\nout of residual frame\n  {P}{exposeHint}"

/-- Core implementation of `mprog_call`. -/
meta def mprogCallCore (specArg? : Option (TSyntax `term))
    (retNames : Array (TSyntax `ident)) : TacticM Unit := do
  normalizeToCallHead
  let g ← getMainGoal
  g.withContext do
  let target ← instantiateMVars (← g.getType)
  let some parts := parseMProgOk? target
    | throwError "mprog_call: expected an `MProgOk` goal, got:\n  {target}"
  let p := parts.p.cleanupAnnotations
  -- Branch A: direct call `MProg.call sym args rc k`.
  if p.isAppOfArity ``VDec.Extract.MProg.call 5 then
    let sym := p.getArg! 1
    let args := p.getArg! 2
    let rcExpr := p.getArg! 3
    let k := p.getArg! 4
    let some rc := getNatLit? rcExpr
      | throwError "mprog_call: non-literal return count `{rcExpr}`"
    if rc > 2 then
      throwError "mprog_call: unsupported return count `{rc}` (expected 0, 1, or 2)"
    if retNames.size > rc then
      throwError "mprog_call: too many `with` return binders ({retNames.size}) for call with return count {rc}"
    let (spec, hcall, callSideGoals) ← resolveSpecAndHasCall parts.callees sym args (some rc) specArg?
    let abiHead? := abiSpecHeadConst? spec
    let rawPre := mkApp2 (mkConst ``VDec.IR.IRCallSpec.pre) spec args
    let (R, hpre, preSideGoals) ← framePreGoal parts.P rawPre abiHead?
    let rIsEmp := R.cleanupAnnotations.isConstOf ``Carbon.emp
    match rc with
    | 0 =>
        let nilVal := mkApp (mkConst ``List.nil [Level.zero]) valTy
        let rawPost := mkApp3 (mkConst ``VDec.IR.IRCallSpec.post) spec args nilVal
        let (postP, hpostEq) ← reduceAbiExpr rawPost abiHead?
        let nextP := if rIsEmp then postP else mkSepConj postP R
        let nextProg := Expr.beta k #[nilVal]
        let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
          #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
            parts.rw, nextP, parts.Q, parts.tailReclaim]
        let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
        let prf :=
          if rIsEmp then
            mkAppN (mkConst ``VDec.Extract.mprog_call0_step_emp)
              #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                sym, args, k, parts.rw, parts.P, postP, parts.Q, spec,
                hcall, hpre, hpostEq, nextMVar]
          else
            mkAppN (mkConst ``VDec.Extract.mprog_call0_step)
              #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                sym, args, k, parts.rw, parts.P, R, postP, parts.Q, spec,
                hcall, hpre, hpostEq, nextMVar]
        g.assign prf
        replaceMainGoal (callSideGoals ++ preSideGoals ++ [nextMVar.mvarId!])
    | 1 =>
        let (postLam, hpostEqLam) ← withLocalDeclD `r0 bv64Ty fun r0 => do
          let rv := mkApp3 (mkConst ``List.cons [Level.zero]) valTy
            (mkApp (mkConst ``VDec.IR.Val.i64) r0)
            (mkApp (mkConst ``List.nil [Level.zero]) valTy)
          let rawPost := mkApp3 (mkConst ``VDec.IR.IRCallSpec.post) spec args rv
          let (postBody, hpostBodyEq) ← reduceAbiExpr rawPost abiHead?
          return (← mkLambdaFVars #[r0] postBody, ← mkLambdaFVars #[r0] hpostBodyEq)
        let nextTy ← withLocalDeclD `r0 bv64Ty fun r0 => do
          let rv := mkApp3 (mkConst ``List.cons [Level.zero]) valTy
            (mkApp (mkConst ``VDec.IR.Val.i64) r0)
            (mkApp (mkConst ``List.nil [Level.zero]) valTy)
          let postAt := Expr.beta postLam #[r0]
          let nextP := if rIsEmp then postAt else mkSepConj postAt R
          let nextProg := Expr.beta k #[rv]
          let body := mkAppN (mkConst ``VDec.Extract.MProgOk)
            #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
              parts.rw, nextP, parts.Q, parts.tailReclaim]
          mkForallFVars #[r0] body
        let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
        let prf :=
          if rIsEmp then
            mkAppN (mkConst ``VDec.Extract.mprog_call1_step_emp)
              #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                sym, args, k, parts.rw, parts.P, postLam, parts.Q, spec,
                hcall, hpre, hpostEqLam, nextMVar]
          else
            mkAppN (mkConst ``VDec.Extract.mprog_call1_step)
              #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                sym, args, k, parts.rw, parts.P, R, postLam, parts.Q, spec,
                hcall, hpre, hpostEqLam, nextMVar]
        g.assign prf
        let mut nextGoal := nextMVar.mvarId!
        if h0 : 0 < retNames.size then
          let (_, g') ← nextGoal.intro retNames[0].getId
          nextGoal := g'
        replaceMainGoal (callSideGoals ++ preSideGoals ++ [nextGoal])
    | 2 =>
        let (postLam, hpostEqLam) ← withLocalDeclD `r0 bv64Ty fun r0 =>
          withLocalDeclD `r1 bv64Ty fun r1 => do
          let rv := mkApp3 (mkConst ``List.cons [Level.zero]) valTy
            (mkApp (mkConst ``VDec.IR.Val.i64) r0)
            (mkApp3 (mkConst ``List.cons [Level.zero]) valTy
              (mkApp (mkConst ``VDec.IR.Val.i64) r1)
              (mkApp (mkConst ``List.nil [Level.zero]) valTy))
          let rawPost := mkApp3 (mkConst ``VDec.IR.IRCallSpec.post) spec args rv
          let (postBody, hpostBodyEq) ← reduceAbiExpr rawPost abiHead?
          return (← mkLambdaFVars #[r0, r1] postBody, ← mkLambdaFVars #[r0, r1] hpostBodyEq)
        let nextTy ← withLocalDeclD `r0 bv64Ty fun r0 =>
          withLocalDeclD `r1 bv64Ty fun r1 => do
          let rv := mkApp3 (mkConst ``List.cons [Level.zero]) valTy
            (mkApp (mkConst ``VDec.IR.Val.i64) r0)
            (mkApp3 (mkConst ``List.cons [Level.zero]) valTy
              (mkApp (mkConst ``VDec.IR.Val.i64) r1)
              (mkApp (mkConst ``List.nil [Level.zero]) valTy))
          let postAt := Expr.beta postLam #[r0, r1]
          let nextP := if rIsEmp then postAt else mkSepConj postAt R
          let nextProg := Expr.beta k #[rv]
          let body := mkAppN (mkConst ``VDec.Extract.MProgOk)
            #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
              parts.rw, nextP, parts.Q, parts.tailReclaim]
          mkForallFVars #[r0, r1] body
        let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
        let prf :=
          if rIsEmp then
            mkAppN (mkConst ``VDec.Extract.mprog_call2_step_emp)
              #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                sym, args, k, parts.rw, parts.P, postLam, parts.Q, spec,
                hcall, hpre, hpostEqLam, nextMVar]
          else
            mkAppN (mkConst ``VDec.Extract.mprog_call2_step)
              #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                sym, args, k, parts.rw, parts.P, R, postLam, parts.Q, spec,
                hcall, hpre, hpostEqLam, nextMVar]
        g.assign prf
        let mut nextGoal := nextMVar.mvarId!
        if h0 : 0 < retNames.size then
          let (_, g') ← nextGoal.intro retNames[0].getId
          nextGoal := g'
        if h1 : 1 < retNames.size then
          let (_, g') ← nextGoal.intro retNames[1].getId
          nextGoal := g'
        replaceMainGoal (callSideGoals ++ preSideGoals ++ [nextGoal])
    | _ => unreachable!
    return
  -- Branch B: direct tail call `MProg.tailCall sym args`.
  if p.isAppOfArity ``VDec.Extract.MProg.tailCall 3 then
    if !retNames.isEmpty then
      throwError "mprog_call: tail calls do not return to a continuation and cannot take `with` return binders"
    if !isOptionNone parts.tailReclaim then
      throwError "mprog_call: tail call with non-empty `tailReclaim` (`{parts.tailReclaim}`) requires explicit stack-alloca reclamation; use `MProgOk.tailCall_reclaim` or `MProgOk.tailCall`"
    let sym := p.getArg! 1
    let args := p.getArg! 2
    let (spec, hcall, callSideGoals) ← resolveSpecAndHasCall parts.callees sym args none specArg?
    let abiHead? := abiSpecHeadConst? spec
    let rawPre := mkApp2 (mkConst ``VDec.IR.IRCallSpec.pre) spec args
    let (R, hpre, preSideGoals) ← framePreGoal parts.P rawPre abiHead?
    let listValTy := mkApp (mkConst ``List [Level.zero]) valTy
    let (postLam, hpostEqLam) ← withLocalDeclD `rv listValTy fun rv => do
      let rawPost := mkApp3 (mkConst ``VDec.IR.IRCallSpec.post) spec args rv
      let (postBody, hpostBodyEq) ← reduceAbiExpr rawPost none
      return (← mkLambdaFVars #[rv] postBody, ← mkLambdaFVars #[rv] hpostBodyEq)
    let emptyRwRo := isEmptyList parts.rw && isEmptyList parts.ro
    let frameExpr :=
      if emptyRwRo then R
      else mkSepConj (mkApp (mkConst ``VDec.Extract.rwRegionsOwn) parts.rw)
        (mkSepConj (mkApp (mkConst ``VDec.Extract.regionsOwn) parts.ro) R)
    let hretTy ← withLocalDeclD `rv listValTy fun rv => do
      let postAt := Expr.beta postLam #[rv]
      let ent := mkApp2 (mkConst ``Carbon.Entails) (mkSepConj postAt frameExpr) (Expr.beta parts.tailPost #[rv])
      mkForallFVars #[rv] ent
    let hretMVar ← mkFreshExprSyntheticOpaqueMVar hretTy
    let prf :=
      if emptyRwRo then
        mkAppN (mkConst ``VDec.Extract.mprog_tailCall_frame_post)
          #[parts.callees, parts.tailPost, parts.α, sym, args, parts.P, R, postLam, parts.Q, spec,
            hcall, hpre, hpostEqLam, hretMVar]
      else
        mkAppN (mkConst ``VDec.Extract.mprog_tailCall_ro_rw_frame_post)
          #[parts.callees, parts.ro, parts.tailPost, parts.α, sym, args, parts.rw, parts.P, R,
            postLam, parts.Q, spec, hcall, hpre, hpostEqLam, hretMVar]
    g.assign prf
    -- Try auto-closing `hret` when `postP rv ∗ frameExpr` already matches `tailPost rv` up to `sep_perm`.
    let mut tailGoals : List MVarId := [hretMVar.mvarId!]
    let saved ← Tactic.saveState
    let savedGoals ← getGoals
    try
      setGoals [hretMVar.mvarId!]
      evalTactic (← `(tactic| (intro rv; (try simp only [VDec.Extract.rwRegionsOwn, VDec.Extract.regionsOwn, Carbon.emp_sepConj, Carbon.sepConj_emp]); (try ir_abi_simp); first | exact Carbon.Entails.rfl | sep_perm)))
      let rem ← getGoals
      setGoals savedGoals
      if rem.isEmpty then
        tailGoals := []
      else
        saved.restore
    catch _ =>
      saved.restore
    replaceMainGoal (callSideGoals ++ preSideGoals ++ tailGoals)
    return
  throwError "mprog_call: expected `MProg.call`, `MProg.doCall`, or `MProg.tailCall` at head of `MProgOk`, got:\n  {p}"

end CallMeta

/-- Step an `MProgOk` goal whose head is `MProg.doCall`, `MProg.call`, or `MProg.tailCall`:
    - Normalizes leading `let`s, `do`/`>>=`/`*>`, and `MProg.doCall_bind` without zeta-expanding.
    - Resolves `callees.hasCall sym spec` automatically from local hypotheses or `calleeEnvOfList`
      (accepting an `IRCallSpec`, a bare `AbiSpec`, a `hasCall` proof, or no argument).
    - Reduces `abiCallPre_*` / `abiCallPreSret_*` and auto-frames the pre-state `P` via
      `Carbon.pullAtomsToFront` (handling `emp`, pure conjuncts, and persistent atoms).
    - Reduces `abiCallPost*` / `abiCallPostSret*` (including void `0, []`), discharges `bupd_intro`,
      and hands the user the clean continuation goal `MProgOk ... (k rv) Q` (with optional
      `with r0 [r1]` return-value binders for 1- and 2-return calls). -/
syntax (name := mprogCallTac) "mprog_call" (ppSpace colGt term)? (" with" (ppSpace colGt ident)+)? : tactic

elab_rules : tactic
  | `(tactic| mprog_call) => VDec.Extract.CallMeta.mprogCallCore none #[]
  | `(tactic| mprog_call with $rs:ident*) => VDec.Extract.CallMeta.mprogCallCore none rs
  | `(tactic| mprog_call $spec:term) => VDec.Extract.CallMeta.mprogCallCore (some spec) #[]
  | `(tactic| mprog_call $spec:term with $rs:ident*) => VDec.Extract.CallMeta.mprogCallCore (some spec) rs

/-! ## Typed Load/Store Stepping Lemmas & Auto-Focusing `mprog_load` / `mprog_store` Tactics -/

/-- Step a 1-byte (`B8`) load directly from a transient `ptsToU8 addr .full v` cell in `P`. -/
theorem mprog_load_u8 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 8}
    (hpre : P ⊢ ptsToU8 addr .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k [v]) rw (ptsToU8 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .B8 k) rw P Q tailReclaim :=
  mprog_load_ptsTo (bs := [v]) rfl (by simpa [ptsToU8] using hpre) (by simpa [ptsToU8] using hk)

/-- Step a 4-byte (`W32`) load directly from a transient `ptsToU32 addr .full v` cell in `P`. -/
theorem mprog_load_u32 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 32}
    (hpre : P ⊢ ptsToU32 addr .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes32 v)) rw (ptsToU32 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .W32 k) rw P Q tailReclaim :=
  mprog_load_ptsTo (bs := Arm64.leBytes32 v) (by simp [Arm64.leBytes32])
    (by simpa [ptsToU32] using hpre) (by simpa [ptsToU32] using hk)

/-- Step a 16-byte (`readMem16`) load directly from a transient `ptsToU128 addr .full v` cell in `P`. -/
theorem mprog_load16_u128 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 128}
    (hpre : P ⊢ ptsToU128 addr .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes128 v)) rw (ptsToU128 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim :=
  mprog_load16_ptsTo (bs := Arm64.leBytes128 v) (by simp [Arm64.leBytes128])
    (by simpa [ptsToU128] using hpre) (by simpa [ptsToU128] using hk)

/-- Step a 1-byte store directly into an initialized transient `ptsToU8 addr .full oldV` cell. -/
theorem mprog_store_u8 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 8} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 8}
    (hpre : P ⊢ ptsToU8 addr .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU8 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr [v] k) rw P Q tailReclaim :=
  mprog_store_ptsTo (oldBs := [oldV]) rfl
    (by simpa [ptsToU8] using hpre) (by simpa [ptsToU8] using hk)

/-- Step a 1-byte store directly into an uninitialized transient `ptsToUninit addr 1` cell. -/
theorem mprog_store_u8_uninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 8} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ptsToUninit addr 1 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU8 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr [v] k) rw P Q tailReclaim :=
  mprog_store_ptsToUninit (n := 1) rfl hpre (by simpa [ptsToU8] using hk)

/-- Step a 2-byte store directly into an initialized transient `ptsToU16 addr .full oldV` cell. -/
theorem mprog_store_u16 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 16} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 16}
    (hpre : P ⊢ ptsToU16 addr .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU16 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes16 v) k) rw P Q tailReclaim :=
  mprog_store_ptsTo (oldBs := Arm64.leBytes16 oldV) (by simp [Arm64.leBytes16])
    (by simpa [ptsToU16] using hpre) (by simpa [ptsToU16] using hk)

/-- Step a 2-byte store directly into an uninitialized transient `ptsToUninit addr 2` cell. -/
theorem mprog_store_u16_uninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 16} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ptsToUninit addr 2 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU16 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes16 v) k) rw P Q tailReclaim :=
  mprog_store_ptsToUninit (n := 2) (by simp [Arm64.leBytes16]) hpre
    (by simpa [ptsToU16] using hk)

/-- Step a 4-byte store directly into an initialized transient `ptsToU32 addr .full oldV` cell. -/
theorem mprog_store_u32 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 32} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 32}
    (hpre : P ⊢ ptsToU32 addr .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU32 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes32 v) k) rw P Q tailReclaim :=
  mprog_store_ptsTo (oldBs := Arm64.leBytes32 oldV) (by simp [Arm64.leBytes32])
    (by simpa [ptsToU32] using hpre) (by simpa [ptsToU32] using hk)

/-- Step a 4-byte store directly into an uninitialized transient `ptsToUninit addr 4` cell. -/
theorem mprog_store_u32_uninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 32} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ptsToUninit addr 4 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU32 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes32 v) k) rw P Q tailReclaim :=
  mprog_store_ptsToUninit (n := 4) (by simp [Arm64.leBytes32]) hpre
    (by simpa [ptsToU32] using hk)

/-- Step a 16-byte store directly into an initialized transient `ptsToU128 addr .full oldV` cell. -/
theorem mprog_store_u128 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 128} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 128}
    (hpre : P ⊢ ptsToU128 addr .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU128 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes128 v) k) rw P Q tailReclaim :=
  mprog_store_ptsTo (oldBs := Arm64.leBytes128 oldV) (by simp [Arm64.leBytes128])
    (by simpa [ptsToU128] using hpre) (by simpa [ptsToU128] using hk)

/-- Step a 16-byte store directly into an uninitialized transient `ptsToUninit addr 16` cell. -/
theorem mprog_store_u128_uninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 128} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ptsToUninit addr 16 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU128 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes128 v) k) rw P Q tailReclaim :=
  mprog_store_ptsToUninit (n := 16) (by simp [Arm64.leBytes128]) hpre
    (by simpa [ptsToU128] using hk)

/-- Step a 16-byte (`storePair64`) store directly into two adjacent uninitialized
    `ptsToUninit addr 8 ∗ ptsToUninit (addr + 8#64) 8` cells in `P`. -/
theorem mprog_store16_u64_pair_uninit_pair {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v1 v2 : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ptsToUninit addr 8 ∗ ptsToUninit (addr + 8#64) 8 ∗ R)
    (hk : MProgOk callees ro tailPost k rw
      (ptsToU64 addr .full v1 ∗ ptsToU64 (addr + 8#64) .full v2 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost
      (.writeMem addr (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) k) rw P Q tailReclaim := by
  have hjoin : ptsToUninit addr 16 = ptsToUninit addr 8 ∗ ptsToUninit (addr + 8#64) 8 :=
    ptsToUninit_add (addr := addr) (m := 8) (n := 8) (by omega)
  refine mprog_store16_u64_pair_uninit (R := R) ?_ hk
  rw [hjoin]
  exact Entails.trans hpre (by sep_perm)

/-! ### Auto-Focus Support Lemmas (Preserve Residual Frame Order & Address Expressions) -/

theorem mprog_conseq_pre_strip_emp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (h : MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw (P ∗ emp) Q tailReclaim :=
  MProgOk.conseq_pre (Entails.of_eq (sepConj_emp P)) h

theorem mprog_load_u8_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 8}
    (haddr : a = addr) (heq : P = ptsToU8 a .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k [v]) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .B8 k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_load_u8 (Entails.of_eq heq) (MProgOk.conseq_pre (Entails.of_eq heq.symm) hk)

theorem mprog_load_u16_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 16}
    (haddr : a = addr) (heq : P = ptsToU16 a .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes16 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .H16 k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_load_u16 (Entails.of_eq heq) (MProgOk.conseq_pre (Entails.of_eq heq.symm) hk)

theorem mprog_load_u32_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 32}
    (haddr : a = addr) (heq : P = ptsToU32 a .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes32 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .W32 k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_load_u32 (Entails.of_eq heq) (MProgOk.conseq_pre (Entails.of_eq heq.symm) hk)

theorem mprog_load_u64_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 64}
    (haddr : a = addr) (heq : P = ptsToU64 a .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes64 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .X64 k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_load_u64 (Entails.of_eq heq) (MProgOk.conseq_pre (Entails.of_eq heq.symm) hk)

theorem mprog_load_ptsTo_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (haddr : a = addr) (hlen : bs.length = w.bytes) (heq : P = ptsTo a .full bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_load_ptsTo hlen (Entails.of_eq heq) (MProgOk.conseq_pre (Entails.of_eq heq.symm) hk)

theorem mprog_load16_u128_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 128}
    (haddr : a = addr) (heq : P = ptsToU128 a .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes128 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_load16_u128 (Entails.of_eq heq) (MProgOk.conseq_pre (Entails.of_eq heq.symm) hk)

theorem mprog_load16_ptsTo_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (haddr : a = addr) (hlen : bs.length = 16) (heq : P = ptsTo a .full bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_load16_ptsTo hlen (Entails.of_eq heq) (MProgOk.conseq_pre (Entails.of_eq heq.symm) hk)

theorem mprog_load16_u64_pair_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a1 a2 : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v1 v2 : BitVec 64}
    (haddr1 : a1 = addr) (haddr2 : a2 = addr + 8#64)
    (heq : P = (ptsToU64 a1 .full v1 ∗ ptsToU64 a2 .full v2) ∗ R)
    (hk : MProgOk callees ro tailPost
      (k (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  subst haddr1; subst haddr2
  refine mprog_load16_u64_pair (v1 := v1) (v2 := v2) (R := R)
    (Entails.trans (Entails.of_eq heq) (by sep_perm)) ?_
  exact MProgOk.conseq_pre (Entails.trans (by sep_perm) (Entails.of_eq heq.symm)) hk

theorem mprog_load_ptsTo_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {dq : Dfrac} {w : MemWidth}
    {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (haddr : a = addr) (hlen : bs.length = w.bytes)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + w.bytes ≤ s.2.2.length)
    (heq : P = ptsTo a dq bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim := by
  subst haddr
  have hslice : Carbon.Pure.readSlice bs (a - a).toNat w.bytes = bs := by
    simp only [BitVec.sub_self, BitVec.toNat_zero, Carbon.Pure.readSlice, List.drop_zero]
    exact List.take_of_length_le (by omega)
  refine mprog_load_ro_agree hcov (Entails.of_eq heq) (by simp [BitVec.sub_self, hlen]) ?_
  rwa [hslice]

theorem mprog_load_u8_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 8}
    (haddr : a = addr)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 1 ≤ s.2.2.length)
    (heq : P = ptsToU8 a dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k [v]) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .B8 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_ro_eq (bs := [v]) haddr rfl hcov (by simpa [ptsToU8] using heq) hk

theorem mprog_load_u16_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 16}
    (haddr : a = addr)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 2 ≤ s.2.2.length)
    (heq : P = ptsToU16 a dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes16 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .H16 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_ro_eq (bs := Arm64.leBytes16 v) haddr (by simp [Arm64.leBytes16])
    hcov (by simpa [ptsToU16] using heq) hk

theorem mprog_load_u32_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 32}
    (haddr : a = addr)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 4 ≤ s.2.2.length)
    (heq : P = ptsToU32 a dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes32 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .W32 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_ro_eq (bs := Arm64.leBytes32 v) haddr (by simp [Arm64.leBytes32])
    hcov (by simpa [ptsToU32] using heq) hk

theorem mprog_load_u64_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 64}
    (haddr : a = addr)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 8 ≤ s.2.2.length)
    (heq : P = ptsToU64 a dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes64 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .X64 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_ro_eq (bs := Arm64.leBytes64 v) haddr (by simp [Arm64.leBytes64])
    hcov (by simpa [ptsToU64] using heq) hk

theorem mprog_load16_ptsTo_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (haddr : a = addr) (hlen : bs.length = 16)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 16 ≤ s.2.2.length)
    (heq : P = ptsTo a dq bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  subst haddr
  have hslice : Carbon.Pure.readSlice bs (a - a).toNat 16 = bs := by
    simp only [BitVec.sub_self, BitVec.toNat_zero, Carbon.Pure.readSlice, List.drop_zero]
    exact List.take_of_length_le (by omega)
  refine mprog_load16_ro_agree hcov (Entails.of_eq heq) (by simp [BitVec.sub_self, hlen]) ?_
  rwa [hslice]

theorem mprog_load16_u128_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 128}
    (haddr : a = addr)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 16 ≤ s.2.2.length)
    (heq : P = ptsToU128 a dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes128 v)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim :=
  mprog_load16_ptsTo_ro_eq (bs := Arm64.leBytes128 v) haddr (by simp [Arm64.leBytes128])
    hcov (by simpa [ptsToU128] using heq) hk

theorem mprog_load16_u64_pair_ro_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a1 a2 : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v1 v2 : BitVec 64}
    (haddr1 : a1 = addr) (haddr2 : a2 = addr + 8#64)
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 16 ≤ s.2.2.length)
    (heq : P = (ptsToU64 a1 dq v1 ∗ ptsToU64 a2 dq v2) ∗ R)
    (hk : MProgOk callees ro tailPost
      (k (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  subst haddr1; subst haddr2
  exact mprog_load16_u64_pair_ro (dq := dq) (R := R) hcov
    (Entails.trans (Entails.of_eq heq) (by sep_perm)) hk

theorem mprog_store_u8_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 8} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 8}
    (haddr : a = addr) (heq : P = ptsToU8 a .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU8 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr [v] k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u8 (Entails.of_eq heq) hk

theorem mprog_store_u16_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 16} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 16}
    (haddr : a = addr) (heq : P = ptsToU16 a .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU16 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes16 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u16 (Entails.of_eq heq) hk

theorem mprog_store_u32_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 32} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 32}
    (haddr : a = addr) (heq : P = ptsToU32 a .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU32 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes32 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u32 (Entails.of_eq heq) hk

theorem mprog_store_u64_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 64}
    (haddr : a = addr) (heq : P = ptsToU64 a .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU64 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes64 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u64 (Entails.of_eq heq) hk

theorem mprog_store_u128_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 128} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 128}
    (haddr : a = addr) (heq : P = ptsToU128 a .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU128 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes128 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u128 (Entails.of_eq heq) hk

theorem mprog_store_ptsTo_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {patch : List (BitVec 8)} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldBs : List (BitVec 8)}
    (haddr : a = addr) (hlen : patch.length = oldBs.length)
    (heq : P = ptsTo a .full oldBs ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsTo a .full patch ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr patch k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_ptsTo hlen (Entails.of_eq heq) hk

theorem mprog_store_u8_uninit_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 8} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (haddr : a = addr) (heq : P = ptsToUninit a 1 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU8 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr [v] k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u8_uninit (Entails.of_eq heq) hk

theorem mprog_store_u16_uninit_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 16} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (haddr : a = addr) (heq : P = ptsToUninit a 2 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU16 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes16 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u16_uninit (Entails.of_eq heq) hk

theorem mprog_store_u32_uninit_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 32} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (haddr : a = addr) (heq : P = ptsToUninit a 4 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU32 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes32 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u32_uninit (Entails.of_eq heq) hk

theorem mprog_store_u64_uninit_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (haddr : a = addr) (heq : P = ptsToUninit a 8 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU64 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes64 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u64_uninit (Entails.of_eq heq) hk

theorem mprog_store_u128_uninit_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v : BitVec 128} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (haddr : a = addr) (heq : P = ptsToUninit a 16 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU128 a .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes128 v) k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_u128_uninit (Entails.of_eq heq) hk

theorem mprog_store_ptsToUninit_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {patch : List (BitVec 8)} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {n : Nat}
    (haddr : a = addr) (hlen : patch.length = n)
    (heq : P = ptsToUninit a n ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsTo a .full patch ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr patch k) rw P Q tailReclaim := by
  subst haddr; exact mprog_store_ptsToUninit hlen (Entails.of_eq heq) hk

theorem mprog_store16_u64_pair_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a1 a2 : BitVec 64} {v1 v2 : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {old1 old2 : BitVec 64}
    (haddr1 : a1 = addr) (haddr2 : a2 = addr + 8#64)
    (heq : P = (ptsToU64 a1 .full old1 ∗ ptsToU64 a2 .full old2) ∗ R)
    (hk : MProgOk callees ro tailPost k rw
      ((ptsToU64 a1 .full v1 ∗ ptsToU64 a2 .full v2) ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost
      (.writeMem addr (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) k) rw P Q tailReclaim := by
  subst haddr1; subst haddr2
  exact mprog_store16_u64_pair (old1 := old1) (old2 := old2) (R := R)
    (Entails.trans (Entails.of_eq heq) (by sep_perm))
    (MProgOk.conseq_pre (by sep_perm) hk)

theorem mprog_store16_u64_pair_uninit_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a : BitVec 64} {v1 v2 : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (haddr : a = addr) (heq : P = ptsToUninit a 16 ∗ R)
    (hk : MProgOk callees ro tailPost k rw
      ((ptsToU64 a .full v1 ∗ ptsToU64 (a + 8#64) .full v2) ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost
      (.writeMem addr (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) k) rw P Q tailReclaim := by
  subst haddr
  exact mprog_store16_u64_pair_uninit (R := R) (Entails.of_eq heq)
    (MProgOk.conseq_pre (by sep_perm) hk)

theorem mprog_store16_u64_pair_uninit_pair_eq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr a1 a2 : BitVec 64} {v1 v2 : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (haddr1 : a1 = addr) (haddr2 : a2 = addr + 8#64)
    (heq : P = (ptsToUninit a1 8 ∗ ptsToUninit a2 8) ∗ R)
    (hk : MProgOk callees ro tailPost k rw
      ((ptsToU64 a1 .full v1 ∗ ptsToU64 a2 .full v2) ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost
      (.writeMem addr (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) k) rw P Q tailReclaim := by
  subst haddr1; subst haddr2
  exact mprog_store16_u64_pair_uninit_pair (R := R)
    (Entails.trans (Entails.of_eq heq) (by sep_perm))
    (MProgOk.conseq_pre (by sep_perm) hk)

namespace LoadStoreMeta

open Lean Meta Elab Tactic CallMeta

private meta def isFullDfrac (e : Expr) : MetaM Bool :=
  isDefEq e.cleanupAnnotations (mkConst ``Carbon.Dfrac.full)

private meta def mkBv64Add8 (addr : Expr) : Expr :=
  let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
  let eight := mkApp3 (mkConst ``OfNat.ofNat [Level.zero]) bv64 (mkNatLit 8)
    (mkApp2 (mkConst ``BitVec.instOfNat) (mkNatLit 64) (mkNatLit 8))
  mkApp6 (mkConst ``HAdd.hAdd [Level.zero, Level.zero, Level.zero])
    bv64 bv64 bv64 (mkApp (mkConst ``instHAdd [Level.zero]) bv64 |>.app (mkApp (mkConst ``BitVec.instAdd) (mkNatLit 64)))
    addr eight

/-- Try to prove `a = b` for `BitVec 64` expressions: fast `isDefEq` first, then lightweight
    associativity/zero-identity normalization. -/
private meta def tryProveBv64Eq? (a b : Expr) : TacticM (Option Expr) := do
  if ← isDefEq a b then
    return some (← mkEqRefl a)
  let saved ← Tactic.saveState
  try
    let eqTy ← mkEq a b
    let mvar ← mkFreshExprSyntheticOpaqueMVar eqTy
    let savedGoals ← getGoals
    setGoals [mvar.mvarId!]
    evalTactic (← `(tactic| first
      | rfl
      | assumption
      | (simp only [BitVec.add_zero, BitVec.zero_add, BitVec.add_assoc]; first | rfl | ac_rfl)))
    let rem ← getGoals
    setGoals savedGoals
    if rem.isEmpty then
      return some (← instantiateMVars mvar)
    saved.restore
    return none
  catch _ =>
    saved.restore
    return none

/-- Try to discharge a length or bounds `Prop` subgoal via cheap structural/arithmetic tactics. -/
private meta def tryCloseLenOrBoundGoal (g : MVarId) : TacticM Bool := do
  let saved ← Tactic.saveState
  try
    let savedGoals ← getGoals
    setGoals [g]
    evalTactic (← `(tactic| first
      | assumption
      | rfl
      | decide
      | omega
      | (simp only [Arm64.leBytes16, Arm64.leBytes32, Arm64.leBytes64, Arm64.leBytes128,
            Arm64.MemWidth.bytes, BitVec.sub_self, BitVec.toNat_zero, Nat.zero_add,
            List.length_cons, List.length_nil, List.length_append,
            List.length_replicate, List.length_map, List.length_take, List.length_drop];
         first | rfl | decide | omega)))
    let rem ← getGoals
    setGoals savedGoals
    if rem.isEmpty then return true
    saved.restore
    return false
  catch _ =>
    saved.restore
    return false

private meta def parseMemWidthBytes? (w : Expr) : Option Nat :=
  let w := w.cleanupAnnotations
  if w.isConstOf ``Arm64.MemWidth.B8 || w.isConstOf ``Arm64.MemWidth.W8 then some 1
  else if w.isConstOf ``Arm64.MemWidth.H16 || w.isConstOf ``Arm64.MemWidth.W16 then some 2
  else if w.isConstOf ``Arm64.MemWidth.W32 then some 4
  else if w.isConstOf ``Arm64.MemWidth.X64 || w.isConstOf ``Arm64.MemWidth.W64 then some 8
  else none

private meta partial def normalizeToMemHead (isLoad : Bool) : TacticM Unit := do
  let g ← getMainGoal
  let target ← g.withContext do instantiateMVars (← g.getType)
  let some (fn, args, pIdx) := VDec.Extract.Meta.getMProgOkProg? target | return
  let p := args[pIdx]!
  if let Expr.letE n ty val body _ := p then
    let g' ← g.withContext do VDec.Extract.Meta.hoistMProgLet g fn args pIdx n ty val body
    replaceMainGoal [g']
    normalizeToMemHead isLoad
    return
  match p.getAppFn.constName? with
  | some ``Bind.bind =>
      evalTactic (← `(tactic| rw [MProg.bind_eq]))
      normalizeToMemHead isLoad
  | some ``SeqRight.seqRight =>
      evalTactic (← `(tactic| rw [MProg.seqRight_eq]))
      normalizeToMemHead isLoad
  | some ``VDec.Extract.MProg.load =>
      if isLoad then
        evalTactic (← `(tactic| rw [MProg.load]))
        normalizeToMemHead isLoad
  | some ``VDec.Extract.MProg.load16 =>
      if isLoad then
        evalTactic (← `(tactic| rw [MProg.load16]))
        normalizeToMemHead isLoad
  | some ``VDec.Extract.MProg.store =>
      if !isLoad then
        evalTactic (← `(tactic| rw [MProg.store]))
        normalizeToMemHead isLoad
  | some ``VDec.Extract.MProg.bind =>
      let bArgs := p.getAppArgs
      if bArgs.size ≥ 4 then
        let p1 := bArgs[2]!
        let cont := bArgs[3]!
        if let Expr.letE n ty val body _ := p1 then
          let newBind := mkAppN p.getAppFn (bArgs.set! 2 body |>.set! 3 (cont.liftLooseBVars 0 1))
          let g' ← g.withContext do VDec.Extract.Meta.hoistMProgLet g fn args pIdx n ty val newBind
          replaceMainGoal [g']
          normalizeToMemHead isLoad
          return
        match p1.getAppFn.constName? with
        | some ``Bind.bind =>
            evalTactic (← `(tactic| (rw [MProg.bind_eq]; rw [MProg.bind_assoc])))
            normalizeToMemHead isLoad
        | some ``SeqRight.seqRight =>
            evalTactic (← `(tactic| (rw [MProg.seqRight_eq]; rw [MProg.bind_assoc])))
            normalizeToMemHead isLoad
        | some ``VDec.Extract.MProg.bind =>
            evalTactic (← `(tactic| rw [MProg.bind_assoc]))
            normalizeToMemHead isLoad
        | some ``VDec.Extract.MProg.load =>
            if isLoad then
              evalTactic (← `(tactic| rw [MProg.load_bind]))
              normalizeToMemHead isLoad
        | some ``VDec.Extract.MProg.load16 =>
            if isLoad then
              evalTactic (← `(tactic| rw [MProg.load16_bind]))
              normalizeToMemHead isLoad
        | some ``VDec.Extract.MProg.readMem =>
            if isLoad then
              evalTactic (← `(tactic| rw [MProg.readMem_bind]))
              normalizeToMemHead isLoad
        | some ``VDec.Extract.MProg.readMem16 =>
            if isLoad then
              evalTactic (← `(tactic| rw [MProg.readMem16_bind]))
              normalizeToMemHead isLoad
        | some ``VDec.Extract.MProg.store =>
            if !isLoad then
              evalTactic (← `(tactic| rw [MProg.store_bind]))
              normalizeToMemHead isLoad
        | some ``VDec.Extract.MProg.writeMem =>
            if !isLoad then
              evalTactic (← `(tactic| rw [MProg.writeMem_bind]))
              normalizeToMemHead isLoad
        | _ => return
  | _ => return

/-- Collect literal `(base, dq, bs, elemExpr, index)` entries from a concrete `ro : List SepRegion`. -/
private meta partial def collectRoEntries (ro : Expr) (idx : Nat := 0)
    (acc : Array (Expr × Expr × Expr × Expr × Nat) := #[]) :
    Array (Expr × Expr × Expr × Expr × Nat) :=
  let e := ro.cleanupAnnotations
  if e.isAppOfArity ``List.cons 3 then
    let hd := (e.getArg! 1).cleanupAnnotations
    let tl := e.getArg! 2
    let acc :=
      if hd.isAppOfArity ``Prod.mk 4 then
        let base := hd.getArg! 2
        let snd := (hd.getArg! 3).cleanupAnnotations
        if snd.isAppOfArity ``Prod.mk 4 then
          acc.push (base, snd.getArg! 2, snd.getArg! 3, hd, idx)
        else acc
      else acc
    collectRoEntries tl (idx + 1) acc
  else acc

/-- Build a proof of `elem ∈ ro` for the `idx`-th element of a concrete `List.cons` chain. -/
private meta def mkRoMemProof (ro elem : Expr) (idx : Nat) : TacticM Expr := do
  let sepRegTy := mkConst ``VDec.Extract.SepRegion
  let listSepRegTy := mkApp (mkConst ``List [Level.zero]) sepRegTy
  let goalTy := mkApp5 (mkConst ``Membership.mem [Level.zero, Level.zero])
    sepRegTy listSepRegTy (mkApp (mkConst ``List.instMembership [Level.zero]) sepRegTy)
    ro elem
  let mvar ← mkFreshExprSyntheticOpaqueMVar goalTy
  let savedGoals ← getGoals
  setGoals [mvar.mvarId!]
  for _ in [0 : idx] do
    evalTactic (← `(tactic| apply List.mem_cons_of_mem))
  evalTactic (← `(tactic| exact List.mem_cons_self))
  setGoals savedGoals
  instantiateMVars mvar

/-- Try to build `hcov : ∃ s ∈ ro, (addr - s.1).toNat + width ≤ s.2.2.length` when a region in
    `ro` covers `[addr, addr + width)`, otherwise return an open synthetic mvar. -/
private meta def proveOrDeferRoCov (ro addr : Expr) (widthNat : Nat) :
    TacticM (Expr × List MVarId) := do
  let sepRegTy := mkConst ``VDec.Extract.SepRegion
  let listSepRegTy := mkApp (mkConst ``List [Level.zero]) sepRegTy
  let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
  let hcovTy ← withLocalDeclD `s sepRegTy fun s => do
    let memInst := mkApp (mkConst ``List.instMembership [Level.zero]) sepRegTy
    let sMem := mkApp5 (mkConst ``Membership.mem [Level.zero, Level.zero])
      sepRegTy listSepRegTy memInst ro s
    let s1 := Expr.proj ``Prod 0 s
    let s2 := Expr.proj ``Prod 1 s
    let s22 := Expr.proj ``Prod 1 s2
    let diff := mkApp6 (mkConst ``HSub.hSub [Level.zero, Level.zero, Level.zero])
      bv64 bv64 bv64
      (mkApp2 (mkConst ``instHSub [Level.zero]) bv64 (mkApp (mkConst ``BitVec.instSub) (mkNatLit 64)))
      addr s1
    let lhs := mkApp6 (mkConst ``HAdd.hAdd [Level.zero, Level.zero, Level.zero])
      (mkConst ``Nat) (mkConst ``Nat) (mkConst ``Nat)
      (mkApp2 (mkConst ``instHAdd [Level.zero]) (mkConst ``Nat) (mkConst ``instAddNat))
      (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) diff) (mkNatLit widthNat)
    let rhs := mkApp2 (mkConst ``List.length [Level.zero])
      (mkApp (mkConst ``BitVec) (mkNatLit 8)) s22
    let bnd := mkApp4 (mkConst ``LE.le [Level.zero]) (mkConst ``Nat) (mkConst ``instLENat) lhs rhs
    let body := mkApp2 (mkConst ``And) sMem bnd
    let lam ← mkLambdaFVars #[s] body
    return mkApp2 (mkConst ``Exists [Level.one]) sepRegTy lam
  let mvar ← mkFreshExprSyntheticOpaqueMVar hcovTy
  let entries := collectRoEntries ro
  for (base, _dq, _bs, elem, idx) in entries do
    let saved ← Tactic.saveState
    try
      let hmem ← mkRoMemProof ro elem idx
      let savedGoals ← getGoals
      setGoals [mvar.mvarId!]
      let bndTy :=
        let s1 := Expr.proj ``Prod 0 elem
        let s2 := Expr.proj ``Prod 1 elem
        let s22 := Expr.proj ``Prod 1 s2
        let diff := mkApp6 (mkConst ``HSub.hSub [Level.zero, Level.zero, Level.zero])
          bv64 bv64 bv64
          (mkApp2 (mkConst ``instHSub [Level.zero]) bv64 (mkApp (mkConst ``BitVec.instSub) (mkNatLit 64)))
          addr s1
        let lhs := mkApp6 (mkConst ``HAdd.hAdd [Level.zero, Level.zero, Level.zero])
          (mkConst ``Nat) (mkConst ``Nat) (mkConst ``Nat)
          (mkApp2 (mkConst ``instHAdd [Level.zero]) (mkConst ``Nat) (mkConst ``instAddNat))
          (mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) diff) (mkNatLit widthNat)
        let rhs := mkApp2 (mkConst ``List.length [Level.zero])
          (mkApp (mkConst ``BitVec) (mkNatLit 8)) s22
        mkApp4 (mkConst ``LE.le [Level.zero]) (mkConst ``Nat) (mkConst ``instLENat) lhs rhs
      let bndMVar ← mkFreshExprSyntheticOpaqueMVar bndTy
      let ok ← tryCloseLenOrBoundGoal bndMVar.mvarId!
      if ok then
        let _ := base
        let prf := mkApp4 (mkConst ``Exists.intro [Level.one]) sepRegTy
          (hcovTy.getArg! 1) elem (mkApp4 (mkConst ``And.intro) (← inferType hmem) (← inferType bndMVar) hmem (← instantiateMVars bndMVar))
        mvar.mvarId!.assign prf
        setGoals savedGoals
        return (← instantiateMVars mvar, [])
      setGoals savedGoals
      saved.restore
    catch _ =>
      saved.restore
  return (mvar, [mvar.mvarId!])

/-- Parsed spatial cell from `P` that can satisfy a load or store. -/
private meta inductive CellMatch where
  | u8 (atom addr dq v : Expr)
  | u16 (atom addr dq v : Expr)
  | u32 (atom addr dq v : Expr)
  | u64 (atom addr dq v : Expr)
  | u128 (atom addr dq v : Expr)
  | ptsTo (atom addr dq bs : Expr)
  | uninit (atom addr len : Expr)

private meta def parseCellAtom? (atom : Expr) : Option CellMatch :=
  let a := atom.cleanupAnnotations
  if a.isAppOfArity ``Carbon.ptsToU8 3 then
    some (.u8 atom (a.getArg! 0) (a.getArg! 1) (a.getArg! 2))
  else if a.isAppOfArity ``Carbon.ptsToU16 3 then
    some (.u16 atom (a.getArg! 0) (a.getArg! 1) (a.getArg! 2))
  else if a.isAppOfArity ``Carbon.ptsToU32 3 then
    some (.u32 atom (a.getArg! 0) (a.getArg! 1) (a.getArg! 2))
  else if a.isAppOfArity ``Carbon.ptsToU64 3 then
    some (.u64 atom (a.getArg! 0) (a.getArg! 1) (a.getArg! 2))
  else if a.isAppOfArity ``Carbon.ptsToU128 3 then
    some (.u128 atom (a.getArg! 0) (a.getArg! 1) (a.getArg! 2))
  else if a.isAppOfArity ``Carbon.ptsTo 3 then
    some (.ptsTo atom (a.getArg! 0) (a.getArg! 1) (a.getArg! 2))
  else if a.isAppOfArity ``Carbon.ptsToUninit 2 then
    some (.uninit atom (a.getArg! 0) (a.getArg! 1))
  else none

private meta def mkLoadBytesExpr (kind : Name) (v : Expr) : Expr :=
  let bv8 := mkApp (mkConst ``BitVec) (mkNatLit 8)
  if kind == ``Carbon.ptsToU8 then
    mkApp3 (mkConst ``List.cons [Level.zero]) bv8 v (mkApp (mkConst ``List.nil [Level.zero]) bv8)
  else if kind == ``Carbon.ptsToU16 then
    mkApp (mkConst ``Arm64.leBytes16) v
  else if kind == ``Carbon.ptsToU32 then
    mkApp (mkConst ``Arm64.leBytes32) v
  else if kind == ``Carbon.ptsToU64 then
    mkApp (mkConst ``Arm64.leBytes64) v
  else if kind == ``Carbon.ptsToU128 then
    mkApp (mkConst ``Arm64.leBytes128) v
  else v

private meta def mkU64PairBytesExpr (v1 v2 : Expr) : Expr :=
  let bv8 := mkApp (mkConst ``BitVec) (mkNatLit 8)
  let listBv8 := mkApp (mkConst ``List [Level.zero]) bv8
  mkApp6 (mkConst ``HAppend.hAppend [Level.zero, Level.zero, Level.zero])
    listBv8 listBv8 listBv8
    (mkApp (mkConst ``instHAppendOfAppend [Level.zero]) listBv8 |>.app (mkApp (mkConst ``List.instAppend [Level.zero]) bv8))
    (mkApp (mkConst ``Arm64.leBytes64) v1) (mkApp (mkConst ``Arm64.leBytes64) v2)

/-- Step a load from an RO region entry `(base, dq, bs, elem, idx) ∈ ro`. -/
private meta def stepRoMemLoad (g : MVarId) (parts : MProgOkParts)
    (addr : Expr) (w? : Option Expr) (k : Expr)
    (base dq bs elem : Expr) (idx : Nat) : TacticM Unit := do
  let hmem ← mkRoMemProof parts.ro elem idx
  let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
  let diff := mkApp6 (mkConst ``HSub.hSub [Level.zero, Level.zero, Level.zero])
    bv64 bv64 bv64
    (mkApp2 (mkConst ``instHSub [Level.zero]) bv64 (mkApp (mkConst ``BitVec.instSub) (mkNatLit 64)))
    addr base
  let offNat := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) diff
  let widthExpr := match w? with
    | some w => mkApp (mkConst ``Arm64.MemWidth.bytes) w
    | none => mkNatLit 16
  let lhs := mkApp6 (mkConst ``HAdd.hAdd [Level.zero, Level.zero, Level.zero])
    (mkConst ``Nat) (mkConst ``Nat) (mkConst ``Nat)
    (mkApp2 (mkConst ``instHAdd [Level.zero]) (mkConst ``Nat) (mkConst ``instAddNat))
    offNat widthExpr
  let rhs := mkApp2 (mkConst ``List.length [Level.zero])
    (mkApp (mkConst ``BitVec) (mkNatLit 8)) bs
  let bndTy := mkApp4 (mkConst ``LE.le [Level.zero]) (mkConst ``Nat) (mkConst ``instLENat) lhs rhs
  let bndMVar ← mkFreshExprSyntheticOpaqueMVar bndTy
  let mut sideGoals : List MVarId := []
  if !(← tryCloseLenOrBoundGoal bndMVar.mvarId!) then
    sideGoals := [bndMVar.mvarId!]
  let sliceExpr := mkApp3 (mkConst ``Carbon.Pure.readSlice) bs offNat widthExpr
  let nextProg := Expr.beta k #[sliceExpr]
  let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
    #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
      parts.rw, parts.P, parts.Q, parts.tailReclaim]
  let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
  let prf := match w? with
    | some w =>
        mkAppN (mkConst ``VDec.Extract.mprog_load_ro_mem)
          #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
            addr, base, dq, bs, w, k, parts.rw, parts.P, parts.Q,
            hmem, bndMVar, nextMVar]
    | none =>
        mkAppN (mkConst ``VDec.Extract.mprog_load16_ro_mem)
          #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
            addr, base, dq, bs, k, parts.rw, parts.P, parts.Q,
            hmem, bndMVar, nextMVar]
  g.assign prf
  replaceMainGoal (sideGoals ++ [nextMVar.mvarId!])

/-- Core implementation of `mprog_load` / `mprog_load_focus`. -/
meta def mprogLoadCore (atArg? : Option (TSyntax `term)) : TacticM Unit := do
  normalizeToMemHead true
  let g ← getMainGoal
  g.withContext do
  let target ← instantiateMVars (← g.getType)
  let some parts := parseMProgOk? target
    | throwError "mprog_load: expected an `MProgOk` goal, got:\n  {target}"
  let atExpr? ← match atArg? with
    | some stx => some <$> elabTerm stx none
    | none => pure none
  let p := parts.p.cleanupAnnotations
  let atoms := collectSepAtoms parts.P
  -- Branch A: `MProg.readMem addr w k`.
  if p.isAppOfArity ``VDec.Extract.MProg.readMem 4 then
    let addr := p.getArg! 1
    let w := p.getArg! 2
    let k := p.getArg! 3
    let wBytes? := parseMemWidthBytes? w
    let mut matched : Bool := false
    -- If `at <base>` targets an RO region directly (and does not equal `addr`), try `ro` first.
    if let some atE := atExpr? then
      for (base, dq, bs, elem, idx) in collectRoEntries parts.ro do
        if (← tryProveBv64Eq? base atE).isSome then
          stepRoMemLoad g parts addr (some w) k base dq bs elem idx
          return
    -- Scan spatial cells in `P` (exact `isDefEq` pass first, then arithmetic-offset pass).
    for exactOnly in #[true, false] do
      if matched then break
      for atom in atoms do
        if matched then break
        let some cell := parseCellAtom? atom | continue
        let checkAddr (a : Expr) : TacticM (Option Expr) := do
          if let some atE := atExpr? then
            if (← tryProveBv64Eq? a atE).isNone then return none
          if exactOnly then
            if ← isDefEq a addr then return some (← mkEqRefl a) else return none
          else
            tryProveBv64Eq? a addr
        match cell with
        | .u8 _ a dq v =>
            if wBytes? == some 1 then
              if let some haddr ← checkAddr a then
                let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
                let R := pullRes.frameExpr
                let bsExpr := mkLoadBytesExpr ``Carbon.ptsToU8 v
                let nextProg := Expr.beta k #[bsExpr]
                let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
                  #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
                    parts.rw, parts.P, parts.Q, parts.tailReclaim]
                let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
                if ← isFullDfrac dq then
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u8_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal [nextMVar.mvarId!]
                else
                  let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr 1
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u8_ro_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, dq, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, hcov, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal (covGoals ++ [nextMVar.mvarId!])
                matched := true
        | .u16 _ a dq v =>
            if wBytes? == some 2 then
              if let some haddr ← checkAddr a then
                let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
                let R := pullRes.frameExpr
                let bsExpr := mkLoadBytesExpr ``Carbon.ptsToU16 v
                let nextProg := Expr.beta k #[bsExpr]
                let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
                  #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
                    parts.rw, parts.P, parts.Q, parts.tailReclaim]
                let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
                if ← isFullDfrac dq then
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u16_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal [nextMVar.mvarId!]
                else
                  let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr 2
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u16_ro_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, dq, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, hcov, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal (covGoals ++ [nextMVar.mvarId!])
                matched := true
        | .u32 _ a dq v =>
            if wBytes? == some 4 then
              if let some haddr ← checkAddr a then
                let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
                let R := pullRes.frameExpr
                let bsExpr := mkLoadBytesExpr ``Carbon.ptsToU32 v
                let nextProg := Expr.beta k #[bsExpr]
                let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
                  #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
                    parts.rw, parts.P, parts.Q, parts.tailReclaim]
                let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
                if ← isFullDfrac dq then
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u32_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal [nextMVar.mvarId!]
                else
                  let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr 4
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u32_ro_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, dq, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, hcov, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal (covGoals ++ [nextMVar.mvarId!])
                matched := true
        | .u64 _ a dq v =>
            if wBytes? == some 8 then
              if let some haddr ← checkAddr a then
                let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
                let R := pullRes.frameExpr
                let bsExpr := mkLoadBytesExpr ``Carbon.ptsToU64 v
                let nextProg := Expr.beta k #[bsExpr]
                let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
                  #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
                    parts.rw, parts.P, parts.Q, parts.tailReclaim]
                let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
                if ← isFullDfrac dq then
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u64_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal [nextMVar.mvarId!]
                else
                  let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr 8
                  let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_u64_ro_eq)
                    #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                      addr, a, dq, k, parts.rw, parts.P, R, parts.Q, v,
                      haddr, hcov, pullRes.eqProof, nextMVar]
                  g.assign prf
                  replaceMainGoal (covGoals ++ [nextMVar.mvarId!])
                matched := true
        | .ptsTo _ a dq bs =>
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let lenTy ← mkEq
                (mkApp2 (mkConst ``List.length [Level.zero]) (mkApp (mkConst ``BitVec) (mkNatLit 8)) bs)
                (mkApp (mkConst ``Arm64.MemWidth.bytes) w)
              let lenMVar ← mkFreshExprSyntheticOpaqueMVar lenTy
              let mut sideGoals : List MVarId := []
              if !(← tryCloseLenOrBoundGoal lenMVar.mvarId!) then
                sideGoals := [lenMVar.mvarId!]
              let nextProg := Expr.beta k #[bs]
              let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
                #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
                  parts.rw, parts.P, parts.Q, parts.tailReclaim]
              let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
              if ← isFullDfrac dq then
                let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_ptsTo_eq)
                  #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                    addr, a, w, k, parts.rw, parts.P, R, parts.Q, bs,
                    haddr, lenMVar, pullRes.eqProof, nextMVar]
                g.assign prf
                replaceMainGoal (sideGoals ++ [nextMVar.mvarId!])
              else
                let wNat := wBytes?.getD 0
                let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr wNat
                let prf := mkAppN (mkConst ``VDec.Extract.mprog_load_ptsTo_ro_eq)
                  #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                    addr, a, dq, w, k, parts.rw, parts.P, R, parts.Q, bs,
                    haddr, lenMVar, hcov, pullRes.eqProof, nextMVar]
                g.assign prf
                replaceMainGoal (sideGoals ++ covGoals ++ [nextMVar.mvarId!])
              matched := true
        | _ => pure ()
    if matched then return
    -- Fallback: try `mprog_load_ro_mem` on `parts.ro`.
    let roEntries := collectRoEntries parts.ro
    for (base, dq, bs, elem, idx) in roEntries do
      if (← tryProveBv64Eq? base addr).isSome then
        stepRoMemLoad g parts addr (some w) k base dq bs elem idx
        return
    if roEntries.size == 1 then
      let (base, dq, bs, elem, idx) := roEntries[0]!
      stepRoMemLoad g parts addr (some w) k base dq bs elem idx
      return
    throwError "mprog_load: could not find a matching cell at `{addr}` (width `{w}`) in residual frame:\n  {parts.P}"
  -- Branch B: `MProg.readMem16 addr k`.
  if p.isAppOfArity ``VDec.Extract.MProg.readMem16 3 then
    let addr := p.getArg! 1
    let k := p.getArg! 2
    if let some atE := atExpr? then
      for (base, dq, bs, elem, idx) in collectRoEntries parts.ro do
        if (← tryProveBv64Eq? base atE).isSome then
          stepRoMemLoad g parts addr none k base dq bs elem idx
          return
    let mut matched : Bool := false
    -- Pass 1: single 16-byte cell (`ptsToU128` or `ptsTo`).
    for exactOnly in #[true, false] do
      if matched then break
      for atom in atoms do
        if matched then break
        let some cell := parseCellAtom? atom | continue
        let checkAddr (a : Expr) : TacticM (Option Expr) := do
          if let some atE := atExpr? then
            if (← tryProveBv64Eq? a atE).isNone then return none
          if exactOnly then
            if ← isDefEq a addr then return some (← mkEqRefl a) else return none
          else
            tryProveBv64Eq? a addr
        match cell with
        | .u128 _ a dq v =>
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let bsExpr := mkLoadBytesExpr ``Carbon.ptsToU128 v
              let nextProg := Expr.beta k #[bsExpr]
              let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
                #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
                  parts.rw, parts.P, parts.Q, parts.tailReclaim]
              let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
              if ← isFullDfrac dq then
                let prf := mkAppN (mkConst ``VDec.Extract.mprog_load16_u128_eq)
                  #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                    addr, a, k, parts.rw, parts.P, R, parts.Q, v,
                    haddr, pullRes.eqProof, nextMVar]
                g.assign prf
                replaceMainGoal [nextMVar.mvarId!]
              else
                let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr 16
                let prf := mkAppN (mkConst ``VDec.Extract.mprog_load16_u128_ro_eq)
                  #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                    addr, a, dq, k, parts.rw, parts.P, R, parts.Q, v,
                    haddr, hcov, pullRes.eqProof, nextMVar]
                g.assign prf
                replaceMainGoal (covGoals ++ [nextMVar.mvarId!])
              matched := true
        | .ptsTo _ a dq bs =>
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let lenTy ← mkEq
                (mkApp2 (mkConst ``List.length [Level.zero]) (mkApp (mkConst ``BitVec) (mkNatLit 8)) bs)
                (mkNatLit 16)
              let lenMVar ← mkFreshExprSyntheticOpaqueMVar lenTy
              let mut sideGoals : List MVarId := []
              if !(← tryCloseLenOrBoundGoal lenMVar.mvarId!) then
                sideGoals := [lenMVar.mvarId!]
              let nextProg := Expr.beta k #[bs]
              let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
                #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
                  parts.rw, parts.P, parts.Q, parts.tailReclaim]
              let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
              if ← isFullDfrac dq then
                let prf := mkAppN (mkConst ``VDec.Extract.mprog_load16_ptsTo_eq)
                  #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                    addr, a, k, parts.rw, parts.P, R, parts.Q, bs,
                    haddr, lenMVar, pullRes.eqProof, nextMVar]
                g.assign prf
                replaceMainGoal (sideGoals ++ [nextMVar.mvarId!])
              else
                let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr 16
                let prf := mkAppN (mkConst ``VDec.Extract.mprog_load16_ptsTo_ro_eq)
                  #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                    addr, a, dq, k, parts.rw, parts.P, R, parts.Q, bs,
                    haddr, lenMVar, hcov, pullRes.eqProof, nextMVar]
                g.assign prf
                replaceMainGoal (sideGoals ++ covGoals ++ [nextMVar.mvarId!])
              matched := true
        | _ => pure ()
    if matched then return
    -- Pass 2: adjacent `ptsToU64 a1 dq v1 ∗ ptsToU64 a2 dq v2` pair (`a1 = addr`, `a2 = addr + 8#64`).
    let addr8 := mkBv64Add8 addr
    let mut firstU64? : Option (Expr × Expr × Expr × Expr × Expr) := none
    let mut secondU64? : Option (Expr × Expr × Expr × Expr × Expr) := none
    for atom in atoms do
      if let some (.u64 _ a dq v) := parseCellAtom? atom then
        if firstU64?.isNone then
          if let some h1 ← tryProveBv64Eq? a addr then
            firstU64? := some (atom, a, dq, v, h1)
        if secondU64?.isNone then
          if let some h2 ← tryProveBv64Eq? a addr8 then
            secondU64? := some (atom, a, dq, v, h2)
    if let (some (atom1, a1, dq1, v1, h1), some (atom2, a2, dq2, v2, h2)) := (firstU64?, secondU64?) then
      if ← isDefEq dq1 dq2 then
        let pairExpr := mkSepConj atom1 atom2
        let pullRes ← Carbon.pullAtomsToFront parts.P pairExpr (dupPersistent := false)
        let R := pullRes.frameExpr
        let bsExpr := mkU64PairBytesExpr v1 v2
        let nextProg := Expr.beta k #[bsExpr]
        let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
          #[parts.callees, parts.ro, parts.tailPost, parts.α, nextProg,
            parts.rw, parts.P, parts.Q, parts.tailReclaim]
        let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
        if ← isFullDfrac dq1 then
          let prf := mkAppN (mkConst ``VDec.Extract.mprog_load16_u64_pair_eq)
            #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
              addr, a1, a2, k, parts.rw, parts.P, R, parts.Q, v1, v2,
              h1, h2, pullRes.eqProof, nextMVar]
          g.assign prf
          replaceMainGoal [nextMVar.mvarId!]
          return
        else
          let (hcov, covGoals) ← proveOrDeferRoCov parts.ro addr 16
          let prf := mkAppN (mkConst ``VDec.Extract.mprog_load16_u64_pair_ro_eq)
            #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
              addr, a1, a2, dq1, k, parts.rw, parts.P, R, parts.Q, v1, v2,
              h1, h2, hcov, pullRes.eqProof, nextMVar]
          g.assign prf
          replaceMainGoal (covGoals ++ [nextMVar.mvarId!])
          return
    -- Fallback: try `mprog_load16_ro_mem` on `parts.ro`.
    let roEntries := collectRoEntries parts.ro
    for (base, dq, bs, elem, idx) in roEntries do
      if (← tryProveBv64Eq? base addr).isSome then
        stepRoMemLoad g parts addr none k base dq bs elem idx
        return
    if roEntries.size == 1 then
      let (base, dq, bs, elem, idx) := roEntries[0]!
      stepRoMemLoad g parts addr none k base dq bs elem idx
      return
    throwError "mprog_load: could not find a matching 16-byte cell or adjacent `ptsToU64` pair at `{addr}` in residual frame:\n  {parts.P}"
  throwError "mprog_load: expected `MProg.load`, `MProg.load16`, `MProg.readMem`, or `MProg.readMem16` at head of `MProgOk`, got:\n  {p}"

private meta inductive PatchShape where
  | u8 (v : Expr)
  | u16 (v : Expr)
  | u32 (v : Expr)
  | u64 (v : Expr)
  | u128 (v : Expr)
  | u64Pair (v1 v2 : Expr)
  | bytes (patch : Expr)

private meta def classifyPatch (patch : Expr) : PatchShape :=
  let e := patch.cleanupAnnotations
  if e.isAppOfArity ``Arm64.leBytes16 1 then .u16 (e.getArg! 0)
  else if e.isAppOfArity ``Arm64.leBytes32 1 then .u32 (e.getArg! 0)
  else if e.isAppOfArity ``Arm64.leBytes64 1 then .u64 (e.getArg! 0)
  else if e.isAppOfArity ``Arm64.leBytes128 1 then .u128 (e.getArg! 0)
  else if e.isAppOfArity ``List.cons 3 && (e.getArg! 2).cleanupAnnotations.isAppOfArity ``List.nil 1 then
    .u8 (e.getArg! 1)
  else if e.isAppOfArity ``HAppend.hAppend 6 then
    let lhs := (e.getArg! 4).cleanupAnnotations
    let rhs := (e.getArg! 5).cleanupAnnotations
    if lhs.isAppOfArity ``Arm64.leBytes64 1 && rhs.isAppOfArity ``Arm64.leBytes64 1 then
      .u64Pair (lhs.getArg! 0) (rhs.getArg! 0)
    else .bytes patch
  else if e.isAppOfArity ``List.append 3 then
    let lhs := (e.getArg! 1).cleanupAnnotations
    let rhs := (e.getArg! 2).cleanupAnnotations
    if lhs.isAppOfArity ``Arm64.leBytes64 1 && rhs.isAppOfArity ``Arm64.leBytes64 1 then
      .u64Pair (lhs.getArg! 0) (rhs.getArg! 0)
    else .bytes patch
  else .bytes patch

/-- Wrap continuation `MProgOk ... k rw (newCell ∗ R) Q tailReclaim`, stripping trailing `∗ emp`
    when `R` is `Carbon.emp`. -/
private meta def mkStoreNextGoal (parts : MProgOkParts) (k newCell R : Expr) :
    MetaM (Expr × MVarId) := do
  if R.cleanupAnnotations.isConstOf ``Carbon.emp then
    let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
      #[parts.callees, parts.ro, parts.tailPost, parts.α, k,
        parts.rw, newCell, parts.Q, parts.tailReclaim]
    let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
    let wrapped := mkAppN (mkConst ``VDec.Extract.mprog_conseq_pre_strip_emp)
      #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
        k, parts.rw, newCell, parts.Q, nextMVar]
    return (wrapped, nextMVar.mvarId!)
  else
    let nextTy := mkAppN (mkConst ``VDec.Extract.MProgOk)
      #[parts.callees, parts.ro, parts.tailPost, parts.α, k,
        parts.rw, mkSepConj newCell R, parts.Q, parts.tailReclaim]
    let nextMVar ← mkFreshExprSyntheticOpaqueMVar nextTy
    return (nextMVar, nextMVar.mvarId!)

/-- Core implementation of `mprog_store` / `mprog_store_focus`. -/
meta def mprogStoreCore : TacticM Unit := do
  normalizeToMemHead false
  let g ← getMainGoal
  g.withContext do
  let target ← instantiateMVars (← g.getType)
  let some parts := parseMProgOk? target
    | throwError "mprog_store: expected an `MProgOk` goal, got:\n  {target}"
  let p := parts.p.cleanupAnnotations
  if !p.isAppOfArity ``VDec.Extract.MProg.writeMem 4 then
    throwError "mprog_store: expected `MProg.store` or `MProg.writeMem` at head of `MProgOk`, got:\n  {p}"
  let addr := p.getArg! 1
  let patch := p.getArg! 2
  let k := p.getArg! 3
  let shape := classifyPatch patch
  let atoms := collectSepAtoms parts.P
  let fullDq := mkConst ``Carbon.Dfrac.full
  -- Pass 1: single-cell matches (`ptsToU*`, `ptsTo`, `ptsToUninit`).
  for exactOnly in #[true, false] do
    for atom in atoms do
      let some cell := parseCellAtom? atom | continue
      let checkAddr (a : Expr) : TacticM (Option Expr) := do
        if exactOnly then
          if ← isDefEq a addr then return some (← mkEqRefl a) else return none
        else
          tryProveBv64Eq? a addr
      match cell, shape with
      | .u8 _ a dq oldV, .u8 v =>
          if ← isFullDfrac dq then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU8) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u8_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q, oldV,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .u16 _ a dq oldV, .u16 v =>
          if ← isFullDfrac dq then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU16) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u16_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q, oldV,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .u32 _ a dq oldV, .u32 v =>
          if ← isFullDfrac dq then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU32) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u32_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q, oldV,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .u64 _ a dq oldV, .u64 v =>
          if ← isFullDfrac dq then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU64) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u64_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q, oldV,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .u128 _ a dq oldV, .u128 v =>
          if ← isFullDfrac dq then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU128) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u128_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q, oldV,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .ptsTo _ a dq oldBs, _ =>
          if ← isFullDfrac dq then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let bv8 := mkApp (mkConst ``BitVec) (mkNatLit 8)
              let lenTy ← mkEq
                (mkApp2 (mkConst ``List.length [Level.zero]) bv8 patch)
                (mkApp2 (mkConst ``List.length [Level.zero]) bv8 oldBs)
              let lenMVar ← mkFreshExprSyntheticOpaqueMVar lenTy
              let mut sideGoals : List MVarId := []
              if !(← tryCloseLenOrBoundGoal lenMVar.mvarId!) then
                sideGoals := [lenMVar.mvarId!]
              let newCell := mkApp3 (mkConst ``Carbon.ptsTo) a fullDq patch
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_ptsTo_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, patch, k, parts.rw, parts.P, R, parts.Q, oldBs,
                  haddr, lenMVar, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal (sideGoals ++ [nextG])
              return
      | .uninit _ a nExpr, .u8 v =>
          if getNatLit? nExpr == some 1 then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU8) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u8_uninit_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .uninit _ a nExpr, .u16 v =>
          if getNatLit? nExpr == some 2 then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU16) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u16_uninit_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .uninit _ a nExpr, .u32 v =>
          if getNatLit? nExpr == some 4 then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU32) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u32_uninit_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .uninit _ a nExpr, .u64 v =>
          if getNatLit? nExpr == some 8 then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU64) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u64_uninit_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .uninit _ a nExpr, .u128 v =>
          if getNatLit? nExpr == some 16 then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkApp3 (mkConst ``Carbon.ptsToU128) a fullDq v
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_u128_uninit_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v, k, parts.rw, parts.P, R, parts.Q,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | .uninit _ a nExpr, .u64Pair v1 v2 =>
          if getNatLit? nExpr == some 16 then
            if let some haddr ← checkAddr a then
              let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
              let R := pullRes.frameExpr
              let newCell := mkSepConj
                (mkApp3 (mkConst ``Carbon.ptsToU64) a fullDq v1)
                (mkApp3 (mkConst ``Carbon.ptsToU64) (mkBv64Add8 a) fullDq v2)
              let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
              let prf := mkAppN (mkConst ``VDec.Extract.mprog_store16_u64_pair_uninit_eq)
                #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
                  addr, a, v1, v2, k, parts.rw, parts.P, R, parts.Q,
                  haddr, pullRes.eqProof, hkExpr]
              g.assign prf
              replaceMainGoal [nextG]
              return
      | _, _ => pure ()
  -- Pass 2: 16-byte pair store (`Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2`) into adjacent
  -- `ptsToU64` pair or adjacent `ptsToUninit _ 8` pair.
  if let .u64Pair v1 v2 := shape then
    let addr8 := mkBv64Add8 addr
    let mut u64First? : Option (Expr × Expr × Expr × Expr) := none
    let mut u64Second? : Option (Expr × Expr × Expr × Expr) := none
    let mut uninitFirst? : Option (Expr × Expr × Expr) := none
    let mut uninitSecond? : Option (Expr × Expr × Expr) := none
    for atom in atoms do
      match parseCellAtom? atom with
      | some (.u64 _ a dq oldV) =>
          if ← isFullDfrac dq then
            if u64First?.isNone then
              if let some h1 ← tryProveBv64Eq? a addr then
                u64First? := some (atom, a, oldV, h1)
            if u64Second?.isNone then
              if let some h2 ← tryProveBv64Eq? a addr8 then
                u64Second? := some (atom, a, oldV, h2)
      | some (.uninit _ a nExpr) =>
          if getNatLit? nExpr == some 8 then
            if uninitFirst?.isNone then
              if let some h1 ← tryProveBv64Eq? a addr then
                uninitFirst? := some (atom, a, h1)
            if uninitSecond?.isNone then
              if let some h2 ← tryProveBv64Eq? a addr8 then
                uninitSecond? := some (atom, a, h2)
      | _ => pure ()
    if let (some (atom1, a1, old1, h1), some (atom2, a2, old2, h2)) := (u64First?, u64Second?) then
      let pairExpr := mkSepConj atom1 atom2
      let pullRes ← Carbon.pullAtomsToFront parts.P pairExpr (dupPersistent := false)
      let R := pullRes.frameExpr
      let newCell := mkSepConj
        (mkApp3 (mkConst ``Carbon.ptsToU64) a1 fullDq v1)
        (mkApp3 (mkConst ``Carbon.ptsToU64) a2 fullDq v2)
      let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
      let prf := mkAppN (mkConst ``VDec.Extract.mprog_store16_u64_pair_eq)
        #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
          addr, a1, a2, v1, v2, k, parts.rw, parts.P, R, parts.Q, old1, old2,
          h1, h2, pullRes.eqProof, hkExpr]
      g.assign prf
      replaceMainGoal [nextG]
      return
    if let (some (atom1, a1, h1), some (atom2, a2, h2)) := (uninitFirst?, uninitSecond?) then
      let pairExpr := mkSepConj atom1 atom2
      let pullRes ← Carbon.pullAtomsToFront parts.P pairExpr (dupPersistent := false)
      let R := pullRes.frameExpr
      let newCell := mkSepConj
        (mkApp3 (mkConst ``Carbon.ptsToU64) a1 fullDq v1)
        (mkApp3 (mkConst ``Carbon.ptsToU64) a2 fullDq v2)
      let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
      let prf := mkAppN (mkConst ``VDec.Extract.mprog_store16_u64_pair_uninit_pair_eq)
        #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
          addr, a1, a2, v1, v2, k, parts.rw, parts.P, R, parts.Q,
          h1, h2, pullRes.eqProof, hkExpr]
      g.assign prf
      replaceMainGoal [nextG]
      return
  -- Pass 3: general `ptsToUninit a n` fallback for arbitrary `patch` (or non-literal `n`).
  for exactOnly in #[true, false] do
    for atom in atoms do
      if let some (.uninit _ a nExpr) := parseCellAtom? atom then
        let haddr? ←
          if exactOnly then
            if ← isDefEq a addr then pure (some (← mkEqRefl a)) else pure none
          else
            tryProveBv64Eq? a addr
        if let some haddr := haddr? then
          let pullRes ← Carbon.pullAtomsToFront parts.P atom (dupPersistent := false)
          let R := pullRes.frameExpr
          let bv8 := mkApp (mkConst ``BitVec) (mkNatLit 8)
          let lenTy ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8 patch) nExpr
          let lenMVar ← mkFreshExprSyntheticOpaqueMVar lenTy
          let mut sideGoals : List MVarId := []
          if !(← tryCloseLenOrBoundGoal lenMVar.mvarId!) then
            sideGoals := [lenMVar.mvarId!]
          let newCell := mkApp3 (mkConst ``Carbon.ptsTo) a fullDq patch
          let (hkExpr, nextG) ← mkStoreNextGoal parts k newCell R
          let prf := mkAppN (mkConst ``VDec.Extract.mprog_store_ptsToUninit_eq)
            #[parts.callees, parts.ro, parts.tailPost, parts.tailReclaim, parts.α,
              addr, a, patch, k, parts.rw, parts.P, R, parts.Q, nExpr,
              haddr, lenMVar, pullRes.eqProof, hkExpr]
          g.assign prf
          replaceMainGoal (sideGoals ++ [nextG])
          return
  throwError "mprog_store: could not find a matching exclusive cell (`ptsToU*`, `ptsTo`, `ptsToUninit`, or adjacent `ptsToU64` pair) at `{addr}` in residual frame:\n  {parts.P}"

end LoadStoreMeta

/-- Auto-focusing load tactic for `MProgOk`: normalizes leading `let`s, `do`/`>>=`/`*>`, and
    `MProg.load`/`MProg.load16`, locates the matching cell (`ptsToU8`/`U16`/`U32`/`U64`/`U128`,
    `ptsTo`, or adjacent `ptsToU64` pair) anywhere in `P` (or falls back to `ro` via
    `mprog_load_ro_mem`/`mprog_load16_ro_mem`), and steps the load while keeping `P` unchanged. -/
syntax (name := mprogLoadTac) "mprog_load" (" at " colGt term)? : tactic

/-- Alias for `mprog_load`. -/
syntax (name := mprogLoadFocusTac) "mprog_load_focus" (" at " colGt term)? : tactic

/-- Auto-focusing store tactic for `MProgOk`: normalizes leading `let`s, `do`/`>>=`/`*>`, and
    `MProg.store`, locates the matching exclusive cell (`ptsToU8`/`U16`/`U32`/`U64`/`U128`,
    `ptsTo`, `ptsToUninit`, or adjacent `ptsToU64`/`ptsToUninit` pair) anywhere in `P`, and steps
    the store automatically without manual `MProgOk.conseq_pre (by sep_perm)`. -/
syntax (name := mprogStoreTac) "mprog_store" : tactic

/-- Alias for `mprog_store`. -/
syntax (name := mprogStoreFocusTac) "mprog_store_focus" : tactic

elab_rules : tactic
  | `(tactic| mprog_load) => VDec.Extract.LoadStoreMeta.mprogLoadCore none
  | `(tactic| mprog_load at $base:term) => VDec.Extract.LoadStoreMeta.mprogLoadCore (some base)
  | `(tactic| mprog_load_focus) => VDec.Extract.LoadStoreMeta.mprogLoadCore none
  | `(tactic| mprog_load_focus at $base:term) => VDec.Extract.LoadStoreMeta.mprogLoadCore (some base)
  | `(tactic| mprog_store) => VDec.Extract.LoadStoreMeta.mprogStoreCore
  | `(tactic| mprog_store_focus) => VDec.Extract.LoadStoreMeta.mprogStoreCore

/-! ## Exact Mod-16 Per-Alloca Monadic Soundness Bridges (`AllocaBaseBoundsMod16Ok`) -/

/-- Exact mod-16 per-alloca variant of `irFnOkAllocaBounds_of_evalMonadicFuel`. -/
theorem irFnOkAllocaBoundsMod16_of_evalMonadicFuel {allocaOffs : List Nat}
    {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsMod16Ok fn.allocas allocaOffs ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOkAllocaBoundsMod16 allocaOffs fn callees (abiCallSpec argCount retCount abiSpec) := by
  intro ab args hab
  simp only [abiCallSpec, abiCallPre]
  cases hpack : packArgsAux {} 0 argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsAux_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail
        (MProgOk.extract_caller_rw_disjoint_append (fun hdisj => hmprog rb ab hab hdisj))
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Exact mod-16 per-alloca `x8`-`sret` variant of `irFnOkAllocaBoundsMod16_of_evalMonadicFuel`. -/
theorem irFnOkAllocaBoundsMod16_of_evalMonadicFuel_sret {allocaOffs : List Nat}
    {fn : IRFn} {callees : CalleeEnv}
    {argCount retCount : Nat} {abiSpec : AbiSpec}
    {roOf : MachineRegs → List SepRegion}
    {rwIn : MachineRegs → List RWRegion}
    {frameIn : MachineRegs → SepProp}
    {fuelOf : MachineRegs → Nat}
    (harg : argCount ≤ 8 := by decide)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsMod16Ok fn.allocas allocaOffs ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRFnOkAllocaBoundsMod16 allocaOffs fn callees (abiCallSpecSret argCount retCount abiSpec) := by
  intro ab args hab
  simp only [abiCallSpecSret, abiCallPreSret]
  cases hpack : packArgsSret argCount args with
  | none =>
      simp only [Option.elim]
      exact .pure_left fun h => False.elim h
  | some rb =>
      simp only [Option.elim]
      obtain ⟨hargs, _⟩ := packArgsSret_readCallArgVals_len harg hpack
      subst hargs
      have hEntry :
          abiSpec.pre rb ∗ allocasUninit ab fn.allocas 0 ⊢
            |==> (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∗
              regionsOwn (roOf rb) ∗ frameIn rb) := by
        rw [rwRegionsOwn_append]
        have h1 := sepConj_mono (hpre rb) (allocasUninit_to_rwRegionsOwn ab fn.allocas 0)
        exact Entails.trans h1 (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      refine .bupd hEntry ?_
      exact evalMonadicFuel_sound_tail
        (MProgOk.extract_caller_rw_disjoint_append (fun hdisj => hmprog rb ab hab hdisj))
        (fun rv _ => bupd_intro _)
        (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- End-to-end exact mod-16 per-alloca monadic soundness (`AllocaBaseBoundsMod16Ok`). -/
theorem liftFnAtom_monadic_sound_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsMod16Ok fn.allocas hints.layout.allocaOffs ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_alloca_bounds_mod16 atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBoundsMod16_of_evalMonadicFuel harg hpre hmprog) hret hnonnull hcallAddr

/-- Symbolic `maxCalleeStack`-overriding exact mod-16 per-alloca monadic soundness. -/
theorem liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount mcs : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsMod16Ok fn.allocas hints.layout.allocaOffs ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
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
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true := by
      first
      | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
      | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sound_withMaxCalleeStack_alloca_bounds_mod16 atom m hints fn callees abiSpec
    argCount retCount mcs hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBoundsMod16_of_evalMonadicFuel harg hpre hmprog) hret hnonnull hcallAddr

/-- End-to-end exact mod-16 per-alloca `x8`-`sret` monadic soundness. -/
theorem liftFnAtom_monadic_sret_sound_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsMod16Ok fn.allocas hints.layout.allocaOffs ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound_alloca_bounds_mod16 atom m hints fn callees abiSpec argCount retCount
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBoundsMod16_of_evalMonadicFuel_sret harg hpre hmprog) hret hnonnull hcallAddr

/-- Symbolic `maxCalleeStack`-overriding exact mod-16 per-alloca `x8`-`sret` monadic soundness. -/
theorem liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca_bounds_mod16
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount mcs : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin := by
      first
        | rfl
        | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide)
        | decide)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount := by first | rfl | decide)
    (hrets : hints.retRegs = abiRetRegs retCount := by first | rfl | decide)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + mcs := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx mcs m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hmprog : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsMod16Ok fn.allocas hints.layout.allocaOffs ab →
      CallerRWDisjointAlloca (rwIn rb) fn.allocas ab →
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgValsSret rb argCount))
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : ({ hints.layout with maxCalleeStack := mcs } : FrameLayout).allAllocasNonNull = true := by
      first
      | exact FrameLayout.allAllocasNonNull_withMaxCalleeStack _ (by omega)
      | decide)
    (hcallAddr : CalleeAddrOk onExit ctx mcs callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca_bounds_mod16 atom m hints fn callees abiSpec
    argCount retCount mcs hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees
    (irFnOkAllocaBoundsMod16_of_evalMonadicFuel_sret harg hpre hmprog) hret hnonnull hcallAddr

end VDec.Extract
