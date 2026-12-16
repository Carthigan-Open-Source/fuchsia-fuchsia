/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicBridge
public import ProofLib.VDec.IR.Tactics
public meta import Lean
public meta import ProofLib.VDec.Extract.MonadicBridge

/-!
# Declarative `vdec_lift` Helper Tactic (`VDec.Extract.LiftMacro`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Packages the repetitive `CalleeAbiEnv` + `liftFnAtom_*` + `IR.entry` +
  `readCallArgVals` boilerplate for both `LowIR` (`IRFnOk*`) and `Monadic` (`MProgOk`) lifts into
  a single declarative tactic (`vdec_lift ir ...` / `vdec_lift monadic ...`).
- **Parser hygiene**: Uses non-reserved keywords (`&"ir"`, `&"monadic"`) and parenthesized
  `ident` / `ident := term` options so zero extra global parser keywords are registered.
-/

public meta section

namespace VDec.Extract.LiftMacro

open Lean Meta Elab Tactic

/-- Optional configuration clauses inside `vdec_lift ... (...)`:
    flags (`sret`, `alloca`, `alloca_bounds`, `alloca_mod16`),
    key-value options (`mcs`, `callees`, `hcallees`, `decompiled`, `all64`, `hctx`,
    `ro`, `rw`, `frame`, `fuel`, `eq`), and `callee_entries := [...]`. -/
declare_syntax_cat vdecLiftOpt
syntax ident " := " "[" term,* "]" : vdecLiftOpt
syntax ident " := " term : vdecLiftOpt
syntax ident : vdecLiftOpt

private inductive AllocaMode where
  | none
  | aligned8
  | bounds
  | mod16
  deriving BEq

private structure LiftOpts where
  isSret : Bool := false
  allocaMode : AllocaMode := .none
  mcs? : Option (TSyntax `term) := none
  callees? : Option (TSyntax `term) := none
  hcallees? : Option (TSyntax `term) := none
  calleeEntries? : Option (Array (TSyntax `term)) := none
  decompiled? : Option (TSyntax `term) := none
  all64? : Option (TSyntax `term) := none
  hctx? : Option (TSyntax `term) := none
  ro? : Option (TSyntax `term) := none
  rw? : Option (TSyntax `term) := none
  frame? : Option (TSyntax `term) := none
  fuel? : Option (TSyntax `term) := none
  eq? : Option (TSyntax `term) := none

private def parseLiftOpts (stxs : Array (TSyntax `vdecLiftOpt)) : TacticM LiftOpts := do
  let mut opts : LiftOpts := {}
  for s in stxs do
    match s with
    | `(vdecLiftOpt| $k:ident := [ $ts:term,* ]) =>
        match k.getId.toString with
        | "callee_entries" => opts := { opts with calleeEntries? := some ts.getElems }
        | name => throwErrorAt k "vdec_lift: unknown list option `{name}` (expected `callee_entries`)"
    | `(vdecLiftOpt| $k:ident := $t:term) =>
        match k.getId.toString with
        | "mcs" => opts := { opts with mcs? := some t }
        | "callees" => opts := { opts with callees? := some t }
        | "hcallees" => opts := { opts with hcallees? := some t }
        | "decompiled" => opts := { opts with decompiled? := some t }
        | "all64" => opts := { opts with all64? := some t }
        | "hctx" => opts := { opts with hctx? := some t }
        | "ro" => opts := { opts with ro? := some t }
        | "rw" => opts := { opts with rw? := some t }
        | "frame" => opts := { opts with frame? := some t }
        | "fuel" => opts := { opts with fuel? := some t }
        | "eq" => opts := { opts with eq? := some t }
        | name => throwErrorAt k "vdec_lift: unknown option `{name}`"
    | `(vdecLiftOpt| $k:ident) =>
        match k.getId.toString with
        | "sret" => opts := { opts with isSret := true }
        | "alloca" => opts := { opts with allocaMode := .aligned8 }
        | "alloca_bounds" => opts := { opts with allocaMode := .bounds }
        | "alloca_mod16" => opts := { opts with allocaMode := .mod16 }
        | name => throwErrorAt k "vdec_lift: unknown flag `{name}` (expected `sret`, `alloca`, `alloca_bounds`, or `alloca_mod16`)"
    | _ => throwErrorAt s "vdec_lift: unrecognized option `{s}`"
  return opts

private def mkHctxTerm (opts : LiftOpts) : TacticM (TSyntax `term) :=
  match opts.hctx? with
  | some t => pure t
  | none => `(term| by assumption)

private def mkDecompiledTerm (opts : LiftOpts) : TacticM (TSyntax `term) :=
  match opts.decompiled? with
  | some t => pure t
  | none => `(term| by first | assumption | decide +kernel)

private def mkAll64Term (opts : LiftOpts) : TacticM (TSyntax `term) :=
  match opts.all64? with
  | some t => pure t
  | none => `(term| by first | assumption | decide)

private def mkCalleesTerms (mStx : TSyntax `term) (opts : LiftOpts) :
    TacticM (TSyntax `term × TSyntax `term) := do
  match opts.callees?, opts.hcallees?, opts.calleeEntries? with
  | none, none, none =>
      let c ← `(term| VDec.Lift.calleeEnvEmpty _ ($mStx).symSigs)
      let hc ← `(term| VDec.Lift.calleeAbiEnv_empty)
      return (c, hc)
  | some c, some hc, _ => return (c, hc)
  | some c, none, some entries =>
      let hc ← `(term| callee_abi_env [ $entries:term,* ])
      return (c, hc)
  | some c, none, none =>
      let hc ← `(term| by assumption)
      return (c, hc)
  | none, some hc, _ =>
      let c ← `(term| _)
      return (c, hc)
  | none, none, some entries =>
      let c ← `(term| _)
      let hc ← `(term| callee_abi_env [ $entries:term,* ])
      return (c, hc)

private def irLiftThmIdent (opts : LiftOpts) : Ident :=
  let nm : Name := match opts.isSret, opts.mcs?.isSome, opts.allocaMode with
    | false, false, .none => ``VDec.Lift.liftFnAtom_abi_sound
    | false, false, .aligned8 => ``VDec.Lift.liftFnAtom_abi_sound_alloca
    | false, false, .bounds => ``VDec.Lift.liftFnAtom_abi_sound_alloca_bounds
    | false, false, .mod16 => ``VDec.Lift.liftFnAtom_abi_sound_alloca_bounds_mod16
    | false, true,  .none => ``VDec.Lift.liftFnAtom_abi_sound_withMaxCalleeStack
    | false, true,  .aligned8 => ``VDec.Lift.liftFnAtom_abi_sound_withMaxCalleeStack_alloca
    | false, true,  .bounds => ``VDec.Lift.liftFnAtom_abi_sound_withMaxCalleeStack_alloca_bounds
    | false, true,  .mod16 => ``VDec.Lift.liftFnAtom_abi_sound_withMaxCalleeStack_alloca_bounds_mod16
    | true,  false, .none => ``VDec.Lift.liftFnAtom_abi_sret_sound
    | true,  false, .aligned8 => ``VDec.Lift.liftFnAtom_abi_sret_sound_alloca
    | true,  false, .bounds => ``VDec.Lift.liftFnAtom_abi_sret_sound_alloca_bounds
    | true,  false, .mod16 => ``VDec.Lift.liftFnAtom_abi_sret_sound_alloca_bounds_mod16
    | true,  true,  .none => ``VDec.Lift.liftFnAtom_abi_sret_sound_withMaxCalleeStack
    | true,  true,  .aligned8 => ``VDec.Lift.liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca
    | true,  true,  .bounds => ``VDec.Lift.liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca_bounds
    | true,  true,  .mod16 => ``VDec.Lift.liftFnAtom_abi_sret_sound_withMaxCalleeStack_alloca_bounds_mod16
  mkIdent nm

private def monadicLiftThmIdent (opts : LiftOpts) : Ident :=
  let nm : Name := match opts.isSret, opts.mcs?.isSome, opts.allocaMode with
    | false, false, .none => ``VDec.Extract.liftFnAtom_monadic_sound
    | false, false, .aligned8 => ``VDec.Extract.liftFnAtom_monadic_sound_alloca
    | false, false, .bounds => ``VDec.Extract.liftFnAtom_monadic_sound_alloca_bounds
    | false, false, .mod16 => ``VDec.Extract.liftFnAtom_monadic_sound_alloca_bounds_mod16
    | false, true,  .none => ``VDec.Extract.liftFnAtom_monadic_sound_withMaxCalleeStack
    | false, true,  .aligned8 => ``VDec.Extract.liftFnAtom_monadic_sound_withMaxCalleeStack_alloca
    | false, true,  .bounds => ``VDec.Extract.liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_bounds
    | false, true,  .mod16 => ``VDec.Extract.liftFnAtom_monadic_sound_withMaxCalleeStack_alloca_bounds_mod16
    | true,  false, .none => ``VDec.Extract.liftFnAtom_monadic_sret_sound
    | true,  false, .aligned8 => ``VDec.Extract.liftFnAtom_monadic_sret_sound_alloca
    | true,  false, .bounds => ``VDec.Extract.liftFnAtom_monadic_sret_sound_alloca_bounds
    | true,  false, .mod16 => ``VDec.Extract.liftFnAtom_monadic_sret_sound_alloca_bounds_mod16
    | true,  true,  .none => ``VDec.Extract.liftFnAtom_monadic_sret_sound_withMaxCalleeStack
    | true,  true,  .aligned8 => ``VDec.Extract.liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca
    | true,  true,  .bounds => ``VDec.Extract.liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca_bounds
    | true,  true,  .mod16 => ``VDec.Extract.liftFnAtom_monadic_sret_sound_withMaxCalleeStack_alloca_bounds_mod16
  mkIdent nm

private def irFnIntroIdent? (isSret : Bool) (hasAlloca : Bool) (argCount : Nat) : Option Ident :=
  if argCount > 8 then none
  else
    let base : String :=
      if hasAlloca then
        if isSret then "irFnOkWith_abiSret" else "irFnOkWith_abi"
      else
        if isSret then "irFnOk_abiSret" else "irFnOk_abi"
    some (mkIdent (Name.mkStr3 "VDec" "Lift" (base ++ toString argCount)))

/-- Declarative `LowIR` (`IRFnOk*`) lifting tactic: packages `liftFnAtom_abi*_sound*`,
    `CalleeAbiEnv`, `OnlyArgsRets*`, and `irFnOk*_abi*` into one concise call.

    Example:
    ```lean
    vdec_lift ir myAtom myCFG myHints myIR (2, 1)
      (alloca_mod16, mcs := mcs, callees := myCallees pl mcs,
       callee_entries := [h0], decompiled := my_decompiled)
    ``` -/
syntax (name := vdecLiftIrTac)
  "vdec_lift" ppSpace &"ir" ppSpace term:max ppSpace term:max ppSpace term:max ppSpace term:max
  ppSpace "(" num "," num ")" (" (" vdecLiftOpt,* ")")? : tactic

/-- Declarative `Monadic` (`MProgOk`) lifting tactic: packages `liftFnAtom_monadic*_sound*`,
    `CalleeAbiEnv`, `OnlyArgsRets*`, `hpre` auto-framing, `readCallArgVals*` simplification,
    and optional `eq := myMonadic_eq` rewriting into one concise call.

    Example:
    ```lean
    vdec_lift monadic myAtom myCFG myHints myIR (2, 1)
      (mcs := mcs, callees := myCallees pl mcs, hcallees := hcallees,
       fuel := fun _ => 8, decompiled := my_decompiled, eq := myMonadic_eq)
    ``` -/
syntax (name := vdecLiftMonadicTac)
  "vdec_lift" ppSpace &"monadic" ppSpace term:max ppSpace term:max ppSpace term:max ppSpace term:max
  ppSpace "(" num "," num ")" (" (" vdecLiftOpt,* ")")? : tactic

private def inferGoalAbiSpecStx : TacticM (TSyntax `term) := do
  let goalTy := (← getMainTarget).cleanupAnnotations
  if goalTy.isAppOfArity ``Carbon.AbiCallOk 5 then
    try
      return ← Lean.PrettyPrinter.delab (goalTy.getArg! 3)
    catch _ =>
      return ← `(term| _)
  return ← `(term| _)

@[tactic vdecLiftIrTac]
def evalVdecLiftIr : Tactic := fun stx => withRef stx do
  let (atomStx, mStx, hintsStx, fnStx, argNum, retNum, optStxs) ← match stx with
    | `(tactic| vdec_lift ir $a $m $h $f ($ac, $rc) ($[$os:vdecLiftOpt],*)) =>
        pure (a, m, h, f, ac, rc, os)
    | `(tactic| vdec_lift ir $a $m $h $f ($ac, $rc)) =>
        pure (a, m, h, f, ac, rc, #[])
    | _ => throwUnsupportedSyntax
  let opts ← parseLiftOpts optStxs
  if let some t := opts.ro? then
    throwErrorAt t "vdec_lift ir: option `ro` is only supported by `vdec_lift monadic`"
  if let some t := opts.rw? then
    throwErrorAt t "vdec_lift ir: option `rw` is only supported by `vdec_lift monadic`"
  if let some t := opts.frame? then
    throwErrorAt t "vdec_lift ir: option `frame` is only supported by `vdec_lift monadic`"
  if let some t := opts.fuel? then
    throwErrorAt t "vdec_lift ir: option `fuel` is only supported by `vdec_lift monadic`"
  if let some t := opts.eq? then
    throwErrorAt t "vdec_lift ir: option `eq` is only supported by `vdec_lift monadic`"
  let specStx ← inferGoalAbiSpecStx
  let hctxStx ← mkHctxTerm opts
  let hdecStx ← mkDecompiledTerm opts
  let hall64Stx ← mkAll64Term opts
  let (calleesStx, hcalleesStx) ← mkCalleesTerms mStx opts
  let thmId := irLiftThmIdent opts
  let argCount := argNum.getNat
  match opts.mcs? with
  | none =>
      evalTactic (← `(tactic|
        refine $thmId:ident $atomStx $mStx $hintsStx $fnStx $calleesStx $specStx $argNum $retNum
          $hctxStx $hdecStx $hall64Stx
          (by first | rfl | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide) | decide)
          (by first | rfl | decide) (by first | rfl | decide)
          (by first | (dsimp only; omega) | decide | rfl)
          {} $hcalleesStx ?_))
  | some mcsStx =>
      evalTactic (← `(tactic|
        refine $thmId:ident $atomStx $mStx $hintsStx $fnStx $calleesStx $specStx
          $argNum $retNum $mcsStx
          $hctxStx $hdecStx $hall64Stx
          (by first | rfl | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide) | decide)
          (by first | rfl | decide) (by first | rfl | decide)
          (by first | (dsimp only; omega) | decide | rfl)
          {} $hcalleesStx ?_))
  -- Apply the matching `irFnOk*_abi*` intro lemma to land directly on `IRReaches`.
  if let some introId := irFnIntroIdent? opts.isSret (opts.allocaMode != .none) argCount then
    evalTactic (← `(tactic| apply $introId:ident))

@[tactic vdecLiftMonadicTac]
def evalVdecLiftMonadic : Tactic := fun stx => withRef stx do
  let (atomStx, mStx, hintsStx, fnStx, argNum, retNum, optStxs) ← match stx with
    | `(tactic| vdec_lift monadic $a $m $h $f ($ac, $rc) ($[$os:vdecLiftOpt],*)) =>
        pure (a, m, h, f, ac, rc, os)
    | `(tactic| vdec_lift monadic $a $m $h $f ($ac, $rc)) =>
        pure (a, m, h, f, ac, rc, #[])
    | _ => throwUnsupportedSyntax
  let opts ← parseLiftOpts optStxs
  let specStx ← inferGoalAbiSpecStx
  let hctxStx ← mkHctxTerm opts
  let hdecStx ← mkDecompiledTerm opts
  let hall64Stx ← mkAll64Term opts
  let (calleesStx, hcalleesStx) ← mkCalleesTerms mStx opts
  let thmId := monadicLiftThmIdent opts
  let roStx : TSyntax `term ← match opts.ro? with
    | some t => pure t
    | none => `(term| fun _ => [])
  let rwStx : TSyntax `term ← match opts.rw? with
    | some t => pure t
    | none => `(term| fun _ => [])
  let frameStx : TSyntax `term ← match opts.frame? with
    | some t => pure t
    | none => `(term| fun rb => Carbon.AbiSpec.pre ($specStx) rb)
  let fuelStx : TSyntax `term ← match opts.fuel? with
    | some t => pure t
    | none => `(term| fun _ => 64)
  match opts.mcs? with
  | none =>
      evalTactic (← `(tactic|
        refine $thmId:ident $atomStx $mStx $hintsStx $fnStx $calleesStx $specStx $argNum $retNum
          $roStx $rwStx $frameStx $fuelStx
          $hctxStx $hdecStx $hall64Stx
          (by first | rfl | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide) | decide)
          (by first | rfl | decide) (by first | rfl | decide)
          (by first | (dsimp only; omega) | decide | rfl)
          {} $hcalleesStx ?_ ?_))
  | some mcsStx =>
      evalTactic (← `(tactic|
        refine $thmId:ident $atomStx $mStx $hintsStx $fnStx $calleesStx $specStx
          $argNum $retNum $mcsStx
          $roStx $rwStx $frameStx $fuelStx
          $hctxStx $hdecStx $hall64Stx
          (by first | rfl | exact VDec.Extract.list_getElem?_eq_some_getElem! (by decide) | decide)
          (by first | rfl | decide) (by first | rfl | decide)
          (by first | (dsimp only; omega) | decide | rfl)
          {} $hcalleesStx ?_ ?_))
  -- Auto-discharge `hpre` when trivial (e.g. default `ro = []`, `rw = []`, `frame = abiSpec.pre`).
  let gs ← getGoals
  match gs with
  | hpreG :: mainG :: rest =>
      let saved ← Tactic.saveState
      let savedMsgs ← Core.getMessageLog
      let closed ← try
        setGoals [hpreG]
        evalTactic (← `(tactic| (
          intro rb
          dsimp only [VDec.Extract.rwRegionsOwn, VDec.Extract.regionsOwn]
          try simp only [Carbon.emp_sepConj, Carbon.sepConj_emp]
          first
          | exact Carbon.bupd_intro _
          | exact Carbon.Entails.trans (by sep_perm) (Carbon.bupd_intro _))))
        let rem ← getGoals
        let msgsNow ← Core.getMessageLog
        pure (rem.isEmpty && !msgsNow.hasErrors)
      catch _ =>
        pure false
      if !closed then
        saved.restore
        Core.setMessageLog savedMsgs
      -- Always normalize `readCallArgVals*` (and reduce `fn.entry` to its concrete block literal)
      -- plus apply explicit `eq := ...` on `mainG`, even when `hpreG` remains open for the caller.
      setGoals [mainG]
      let entryLit? : Option (TSyntax `num) ← mainG.withContext do
        try
          let fnExpr ← elabTerm fnStx (some (mkConst ``VDec.IR.IRFn))
          let entryExpr ← whnf (mkApp (mkConst ``VDec.IR.IRFn.entry) fnExpr)
          match entryExpr.rawNatLit? with
          | some n => pure (some (Syntax.mkNumLit (toString n)))
          | none => pure none
        catch _ =>
          pure none
      if let some entryNum := entryLit? then
        evalTactic (← `(tactic| try simp only [show ($fnStx).entry = $entryNum from rfl]))
      evalTactic (← `(tactic|
        try simp only [VDec.Lift.readCallArgVals_0, VDec.Lift.readCallArgVals_1,
          VDec.Lift.readCallArgVals_2, VDec.Lift.readCallArgVals_3,
          VDec.Lift.readCallArgVals_4, VDec.Lift.readCallArgVals_5,
          VDec.Lift.readCallArgVals_6, VDec.Lift.readCallArgVals_7,
          VDec.Lift.readCallArgVals_8,
          VDec.Lift.readCallArgValsSret_0, VDec.Lift.readCallArgValsSret_1,
          VDec.Lift.readCallArgValsSret_2, VDec.Lift.readCallArgValsSret_3,
          VDec.Lift.readCallArgValsSret_4, VDec.Lift.readCallArgValsSret_5,
          VDec.Lift.readCallArgValsSret_6, VDec.Lift.readCallArgValsSret_7,
          VDec.Lift.readCallArgValsSret_8]))
      if let some eqStx := opts.eq? then
        evalTactic (← `(tactic| first | rw [$eqStx:term] | simp only [$eqStx:term]))
      let mainGoals ← getGoals
      if closed then
        setGoals (mainGoals ++ rest)
      else
        setGoals (hpreG :: mainGoals ++ rest)
  | _ => pure ()

end VDec.Extract.LiftMacro
