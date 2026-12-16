/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Solvers.CondNormLemmas
public meta import Lean
public meta import ProofLib.Solvers.CondNormLemmas

/-!
# Hypothesis-Aware Conditional, `Bool`↔`Prop`, & Monadic Path Solver (`ProofLib.Solvers.CondNorm`)

- **Layer / Role**: Untrusted pure logic & monadic automation (`ProofLib:Proof`, zero extra
  axioms, zero ISA/SepProp imports).
- **Purpose**: Exports `cond_norm` and `cond_solve`:
  - Non-unfolding `Bool`↔`Prop` reflection (`decide_eq_true_eq`, `decide_eq_false_iff_not`,
    `beq_iff_eq`, `bne_iff_ne`, `Bool.and_eq_true`, `Bool.or_eq_true`, `Bool.not_eq_true'`, etc.)
  - Deterministic `Option.bind` / `Except.bind` / `Option.map` / `Prod.mk` / `some` / `Except.ok`
    hypothesis inversion (unpacks `do`-block chains without manual `cases` boilerplate)
  - Hypothesis-aware `ite` / `dite` / `cond` pruning using `assumption` / `omega` / `decide`
    (with `BitVec.isLt` upper-bound harvesting) — never splits exponentially unless `cond_solve!`
    is explicitly invoked.
-/

set_option autoImplicit false

public section

attribute [cond_norm_simp]
  Bool.true_and Bool.and_true Bool.false_and Bool.and_false
  Bool.true_or Bool.or_true Bool.false_or Bool.or_false
  Bool.not_true Bool.not_false Bool.not_not
  Bool.and_eq_true Bool.or_eq_true Bool.not_eq_true'
  Bool.and_eq_false_iff Bool.or_eq_false_iff Bool.not_eq_false'
  Bool.not_eq_true
  Carbon.Solvers.bool_true_eq_false_eq Carbon.Solvers.bool_false_eq_true_eq
  decide_eq_true_eq decide_eq_false_iff_not decide_true decide_false
  beq_iff_eq beq_eq_false_iff_ne beq_self_eq_true
  bne_iff_ne bne_eq_false_iff_eq
  Bool.cond_true Bool.cond_false ite_true ite_false dite_true dite_false
  Option.some.injEq
  Carbon.Solvers.option_bind_some_eq Carbon.Solvers.option_bind_none_eq
  Carbon.Solvers.option_some_ne_none_eq Carbon.Solvers.option_none_ne_some_eq
  Carbon.Solvers.ite_some_none_eq_some_iff Carbon.Solvers.ite_none_some_eq_some_iff
  Carbon.Solvers.ite_ok_error_eq_ok_iff Carbon.Solvers.ite_error_ok_eq_ok_iff
  Option.map_some Option.map_none Option.getD_some Option.getD_none
  Option.isSome_some Option.isSome_none Option.isNone_some Option.isNone_none
  Carbon.Solvers.except_bind_ok_eq Carbon.Solvers.except_bind_error_eq
  Carbon.Solvers.except_ok_inj_eq Carbon.Solvers.except_error_inj_eq
  Carbon.Solvers.except_ok_ne_error_eq Carbon.Solvers.except_error_ne_ok_eq
  Carbon.Solvers.except_map_ok_eq Carbon.Solvers.except_map_error_eq
  Prod.mk.injEq
  and_true true_and or_false false_or
  not_true_eq_false not_false_eq_true eq_self

end

public meta section

namespace Carbon.Solvers

open Lean Meta Elab Tactic Term

/-- Collect `BitVec.toNat x` subterms across an `Expr`. -/
private def collectBvToNatsCond (e : Expr) (acc : Array Expr) : Array Expr :=
  let rec go (sub : Expr) (out : Array Expr) : Array Expr :=
    if sub.hasLooseBVars then out
    else
      let out :=
        if sub.isAppOfArity ``BitVec.toNat 2 then
          if out.any (· == sub) then out else out.push sub
        else out
      match sub with
      | .app f a => go a (go f out)
      | .letE _ t v b _ => go b (go v (go t out))
      | .mdata _ inner | .proj _ _ inner => go inner out
      | .lam _ d b _ | .forallE _ d b _ => go b (go d out)
      | _ => out
  go e acc

/-- Try to prove a condition `prop` via `rfl | assumption | omega | decide` (with `BitVec.isLt`). -/
private def tryProveCond (prop : Expr) (bvToNats : Array Expr) : TermElabM (Option Expr) := do
  if let some (_, a, b) := prop.eq? then
    if a == b then return some (← mkEqRefl a)
  let mvar ← mkFreshExprSyntheticOpaqueMVar prop
  let ok ← try
    let gs ← Tactic.run mvar.mvarId! do
      for bvExpr in bvToNats do
        try
          let bvVal := bvExpr.getAppArgs[1]!
          let hLt ← mkAppM ``BitVec.isLt #[bvVal]
          let hTy ← inferType hLt
          let hName ← mkFreshUserName `hbv_lt
          let g ← getMainGoal
          let g' ← g.assert hName hTy hLt
          let (_, g'') ← g'.intro1P
          replaceMainGoal [g'']
        catch _ => pure ()
      evalTactic (← `(tactic| first | rfl | assumption | omega | decide))
    pure gs.isEmpty
  catch _ =>
    pure false
  if ok then
    return some (← instantiateMVars mvar)
  return none

/-- Unpack one monadic/conjunctive/existential local hypothesis if present; returns `true` on progress. -/
private def invertOneHyp : TacticM Bool := do
  if (← getGoals).isEmpty then return false
  withMainContext do
    let lctx ← getLCtx
    for decl in lctx do
      if decl.isImplementationDetail || decl.isLet then continue
      let ty ← instantiateMVars decl.type
      if !(← isProp ty) then continue
      let idStx := mkIdent decl.userName
      -- 1. `∃ a, P a` → `rcases h with ⟨a, h⟩`
      if ty.isAppOfArity ``Exists 2 then
        let saved ← saveState
        try
          evalTactic (← `(tactic| rcases $idStx:ident with ⟨_, _⟩))
          return true
        catch _ => restoreState saved
      -- 2. `P ∧ Q` → `rcases h with ⟨h1, h2⟩`
      if ty.isAppOfArity ``And 2 then
        let saved ← saveState
        try
          evalTactic (← `(tactic| rcases $idStx:ident with ⟨_, _⟩))
          return true
        catch _ => restoreState saved
      -- 3. `(m >>= f) = some r` or `Option.bind m f = some r` or `Option.map f m = some r`
      --    or `(m >>= f) = Except.ok r` or `Except.bind m f = Except.ok r`
      if let some (_, lhs, rhs) := ty.eq? then
        let isSomeRhs := rhs.isAppOfArity ``Option.some 2
        let isOkRhs := rhs.isAppOfArity ``Except.ok 3
        if isSomeRhs && (lhs.isAppOf ``Bind.bind || lhs.isAppOf ``Option.bind || lhs.isAppOf ``Option.map) then
          let saved ← saveState
          try
            evalTactic (← `(tactic|
              first
              | rw [Carbon.Solvers.option_bind_eq_some_iff] at $idStx:ident
              | rw [Carbon.Solvers.option_bind_direct_eq_some_iff] at $idStx:ident
              | rw [Carbon.Solvers.option_map_eq_some_iff] at $idStx:ident))
            return true
          catch _ => restoreState saved
        if isOkRhs && (lhs.isAppOf ``Bind.bind || lhs.isAppOf ``Except.bind) then
          let saved ← saveState
          try
            evalTactic (← `(tactic|
              first
              | rw [Carbon.Solvers.except_bind_eq_ok_iff] at $idStx:ident
              | rw [Carbon.Solvers.except_bind_direct_eq_ok_iff] at $idStx:ident))
            return true
          catch _ => restoreState saved
    return false

/-- Find all `ite`, `dite`, and `cond` subterms (without loose bvars) in an `Expr`. -/
private def collectCondApps (e : Expr) : Array Expr :=
  let rec go (sub : Expr) (out : Array Expr) : Array Expr :=
    if sub.hasLooseBVars then out
    else
      let out :=
        if sub.isAppOfArity ``ite 5 || sub.isAppOfArity ``dite 5 || sub.isAppOfArity ``cond 4 then
          if out.any (· == sub) then out else out.push sub
        else out
      match sub with
      | .app f a => go a (go f out)
      | .letE _ t v b _ => go b (go v (go t out))
      | .mdata _ inner | .proj _ _ inner => go inner out
      | .lam _ d b _ | .forallE _ d b _ => go b (go d out)
      | _ => out
  go e #[]

/-- Check whether pruning `app` either closed the goal, changed the target, or eliminated `app`
    from both the target and every hypothesis (excluding the temporary `skipFVar`). -/
private def appWasEliminated (app tgtBefore : Expr) (skipFVar : FVarId) : TacticM Bool := do
  if (← getGoals).isEmpty then return true
  withMainContext do
    let tgtAfter ← instantiateMVars (← getMainTarget)
    if tgtAfter != tgtBefore then return true
    if (collectCondApps tgtAfter).any (· == app) then return false
    for d in (← getLCtx) do
      if d.fvarId != skipFVar && !d.isImplementationDetail && !d.isLet then
        let t' ← instantiateMVars d.type
        if (collectCondApps t').any (· == app) then
          return false
    return true

/-- Try to prune one `ite`/`dite`/`cond` branch in the goal target (or non-dependent Prop hyps). -/
private def pruneOneBranch (bvToNats : Array Expr) : TacticM Bool := do
  if (← getGoals).isEmpty then return false
  withMainContext do
    let tgt ← instantiateMVars (← getMainTarget)
    let mut candidates := collectCondApps tgt
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail && !decl.isLet then
        let ty ← instantiateMVars decl.type
        if ← isProp ty then
          for c in collectCondApps ty do
            if !candidates.any (· == c) then
              candidates := candidates.push c
    for app in candidates do
      if app.isAppOfArity ``ite 5 || app.isAppOfArity ``dite 5 then
        let c := app.getAppArgs[1]!
        if c.hasLooseBVars then continue
        if let some hPos ← tryProveCond c bvToNats then
          let saved ← saveState
          let hName ← mkFreshUserName `hcond
          let g ← getMainGoal
          let g' ← g.assert hName c hPos
          let (fvar, g'') ← g'.intro1P
          replaceMainGoal [g'']
          let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
          evalTactic (← `(tactic| try simp only [Carbon.Solvers.ite_of_pos $idStx:ident, Carbon.Solvers.dite_of_pos $idStx:ident, cond_norm_simp] at *))
          if ← appWasEliminated app tgt fvar then return true
          restoreState saved
        let notC ← mkAppM ``Not #[c]
        if let some hNeg ← tryProveCond notC bvToNats then
          let saved ← saveState
          let hName ← mkFreshUserName `hcond
          let g ← getMainGoal
          let g' ← g.assert hName notC hNeg
          let (fvar, g'') ← g'.intro1P
          replaceMainGoal [g'']
          let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
          evalTactic (← `(tactic| try simp only [Carbon.Solvers.ite_of_neg $idStx:ident, Carbon.Solvers.dite_of_neg $idStx:ident, cond_norm_simp] at *))
          if ← appWasEliminated app tgt fvar then return true
          restoreState saved
      else if app.isAppOfArity ``cond 4 then
        let b := app.getAppArgs[1]!
        if b.hasLooseBVars then continue
        let eqTrue ← mkEq b (mkConst ``Bool.true)
        if let some hT ← tryProveCond eqTrue bvToNats then
          let saved ← saveState
          let hName ← mkFreshUserName `hcond
          let g ← getMainGoal
          let g' ← g.assert hName eqTrue hT
          let (fvar, g'') ← g'.intro1P
          replaceMainGoal [g'']
          let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
          evalTactic (← `(tactic| try simp only [Carbon.Solvers.cond_eq_left_of_true $idStx:ident, cond_norm_simp] at *))
          if ← appWasEliminated app tgt fvar then return true
          restoreState saved
        let eqFalse ← mkEq b (mkConst ``Bool.false)
        if let some hF ← tryProveCond eqFalse bvToNats then
          let saved ← saveState
          let hName ← mkFreshUserName `hcond
          let g ← getMainGoal
          let g' ← g.assert hName eqFalse hF
          let (fvar, g'') ← g'.intro1P
          replaceMainGoal [g'']
          let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
          evalTactic (← `(tactic| try simp only [Carbon.Solvers.cond_eq_right_of_false $idStx:ident, cond_norm_simp] at *))
          if ← appWasEliminated app tgt fvar then return true
          restoreState saved
    return false

/-- Non-failing normalizer: reflects `Bool`↔`Prop`, inverts `Option`/`Except`/`Prod`/`∧`/`∃`
    hypotheses, and prunes hypothesis-decidable `ite`/`dite`/`cond` branches (scoped via `focus`). -/
def condNormCore : TacticM Unit := focus do
  let bvToNats : Array Expr ← withMainContext do
    let tgt ← instantiateMVars (← getMainTarget)
    let mut acc := collectBvToNatsCond tgt #[]
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        acc := collectBvToNatsCond (← instantiateMVars decl.type) acc
    pure acc
  for _ in [:16] do
    if (← getGoals).isEmpty then return
    evalTactic (← `(tactic| try simp only [cond_norm_simp] at *))
    if (← getGoals).isEmpty then return
    let invProgress ← invertOneHyp
    if invProgress then continue
    let pruneProgress ← pruneOneBranch bvToNats
    if !pruneProgress then break

/-- Closing solver: runs `cond_norm` and closes via `rfl | assumption | contradiction | omega | decide`
    (splitting conjunctions / bi-implications cleanly). Optionally splits undecided `ite`/`dite`
    branches up to `splitDepth`. -/
private partial def condSolveClose (splitDepth : Nat) : TacticM Unit := do
  condNormCore
  if (← getGoals).isEmpty then return
  -- Try direct closers
  let saved ← saveState
  try
    evalTactic (← `(tactic| first | rfl | assumption | contradiction | omega | decide | (constructor <;> first | rfl | assumption | contradiction | omega | decide)))
    if (← getGoals).isEmpty then return
    restoreState saved
  catch _ =>
    restoreState saved
  -- Split top-level `∧` or `↔` and recurse
  let tgt ← withMainContext do instantiateMVars (← getMainTarget)
  if tgt.isAppOfArity ``And 2 || tgt.isAppOfArity ``Iff 2 then
    evalTactic (← `(tactic| constructor))
    let gs ← getGoals
    for _ in [:gs.length] do
      focus (condSolveClose splitDepth)
    return
  -- Optional bounded `by_cases` splitting (only for `cond_solve!`)
  if splitDepth > 0 then
    let apps := collectCondApps tgt
    for app in apps do
      if app.isAppOfArity ``ite 5 || app.isAppOfArity ``dite 5 then
        let c := app.getAppArgs[1]!
        if c.hasLooseBVars then continue
        let saved2 ← saveState
        try
          let (gPos', gNeg', idPos, idNeg) ← withMainContext do
            let g ← getMainGoal
            let decInst ← synthInstance (← mkAppM ``Decidable #[c])
            let hName ← mkFreshUserName `hsplit
            let splitPrf ← mkAppOptM ``Carbon.Solvers.cond_split_decidable #[some c, some tgt, some decInst]
            let [gPos, gNeg] ← g.apply splitPrf | throwError "unexpected split"
            let (fPos, gPos') ← gPos.intro hName
            let (fNeg, gNeg') ← gNeg.intro hName
            let idPos := mkIdent ((← gPos'.getDecl).lctx.get! fPos).userName
            let idNeg := mkIdent ((← gNeg'.getDecl).lctx.get! fNeg).userName
            pure (gPos', gNeg', idPos, idNeg)
          replaceMainGoal [gPos', gNeg']
          focus do
            evalTactic (← `(tactic| try simp only [Carbon.Solvers.ite_of_pos $idPos:ident, Carbon.Solvers.dite_of_pos $idPos:ident, cond_norm_simp] at *))
            if !(← getGoals).isEmpty then
              condSolveClose (splitDepth - 1)
          focus do
            evalTactic (← `(tactic| try simp only [Carbon.Solvers.ite_of_neg $idNeg:ident, Carbon.Solvers.dite_of_neg $idNeg:ident, cond_norm_simp] at *))
            if !(← getGoals).isEmpty then
              condSolveClose (splitDepth - 1)
          if (← getGoals).isEmpty then return
          restoreState saved2
        catch _ =>
          restoreState saved2
  withMainContext do
    throwError "cond_solve: could not close goal\n  {← instantiateMVars (← getMainTarget)}"

/-- Normalize `Bool`↔`Prop`, invert `Option`/`Except`/`Prod`/`∧`/`∃` hypotheses, and prune
    hypothesis-decidable `ite`/`dite`/`cond` branches without failing if the goal remains open. -/
elab "cond_norm" : tactic => condNormCore

/-- Deterministic solver for `ite`/`dite`/`cond` pruning, `Bool`↔`Prop` reflection, and
    `Option`/`Except`/`Prod` monadic path inversion (no speculative case splitting). -/
elab "cond_solve" : tactic => focus (condSolveClose 0)

/-- Like `cond_solve`, plus bounded `by_cases` splitting (depth ≤ 3) on undecided `ite`/`dite`
    conditions. -/
elab "cond_solve!" : tactic => focus (condSolveClose 3)

end Carbon.Solvers
