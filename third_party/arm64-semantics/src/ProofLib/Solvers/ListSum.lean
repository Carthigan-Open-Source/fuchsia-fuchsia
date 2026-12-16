/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Solvers.ListSumLemmas
public import ProofLib.Solvers.NatAlgebra
public meta import Lean
public meta import ProofLib.Solvers.ListSumLemmas
public meta import ProofLib.Solvers.NatAlgebra

/-!
# Linear List Functional Solver (`ProofLib.Solvers.ListSum`)

- **Layer / Role**: Untrusted pure list-functional solver (`ProofLib:Proof`, zero Mathlib imports,
  zero extra axioms).
- **Purpose**: Exports `list_sum_solve`, a deterministic linear-functional normalizer for `Nat`
  equalities and inequalities over `List.sum`, `List.map`, `List.filter`, `List.flatMap`,
  `List.take`, `List.drop`, `List.replicate`, `List.append`, and `List.length`.
-/

set_option autoImplicit false

public section

attribute [list_sum_simp]
  List.sum_nil List.sum_cons List.sum_append List.sum_reverse
  List.map_nil List.map_cons List.map_append List.map_reverse List.map_replicate
  List.length_nil List.length_cons List.length_append List.length_map
  List.length_reverse List.length_replicate List.length_take List.length_drop
  Carbon.Solvers.sum_map_const
  Carbon.Solvers.sum_map_one
  Carbon.Solvers.sum_map_add
  Carbon.Solvers.sum_map_mul_left
  Carbon.Solvers.sum_map_mul_right
  Carbon.Solvers.sum_map_compose
  Carbon.Solvers.sum_flatMap_eq
  Carbon.Solvers.length_flatMap_eq
  Carbon.Solvers.sum_replicate_eq

end

public meta section

namespace Carbon.Solvers

open Lean Meta Elab Tactic Term

/-- Collect all subexpressions matching a predicate (without loose bvars). -/
private def collectSubExprs (e : Expr) (pred : Expr → Bool) : Array Expr :=
  let rec go (sub : Expr) (out : Array Expr) : Array Expr :=
    if sub.hasLooseBVars then out
    else
      let out :=
        if pred sub && !out.any (· == sub) then out.push sub else out
      match sub with
      | .app f a => go a (go f out)
      | .letE _ t v b _ => go b (go v (go t out))
      | .mdata _ inner | .proj _ _ inner => go inner out
      | .lam _ d b _ | .forallE _ d b _ => go b (go d out)
      | _ => out
  go e #[]

/-- Assert a pure fact `prf` into the current goal context with a fresh name. -/
private def assertFact (baseName : Name) (prf : Expr) : TacticM Unit := do
  try
    let hTy ← inferType prf
    let hName ← mkFreshUserName baseName
    let g ← getMainGoal
    let g' ← g.assert hName hTy prf
    let (_, g'') ← g'.intro1P
    replaceMainGoal [g'']
  catch _ => pure ()

/-- Harvest filter/take/drop/sub partition facts for `List.sum`/`List.length` terms appearing
    in the goal and hypotheses so `omega` sees all linear relations. -/
private def harvestListSumFacts : TacticM Unit := do
  withMainContext do
    let tgt ← instantiateMVars (← getMainTarget)
    let mut allExprs : Array Expr := #[tgt]
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        allExprs := allExprs.push (← instantiateMVars decl.type)
    -- 1. `List.filter p xs` inside `sum`, `map`, or `length`
    for root in allExprs do
      -- `((xs.filter p).map f).sum` (`List.sum` has 4 args: α, Add, Zero, xs)
      for sub in collectSubExprs root (fun e => e.isAppOf ``List.sum) do
        let args := sub.getAppArgs
        if args.size ≥ 4 then
          let inner := args[3]!
          -- `List.filter p xs` directly under `List.sum`
          if inner.isAppOfArity ``List.filter 3 then
            let p := inner.getAppArgs[1]!
            let xs := inner.getAppArgs[2]!
            try
              assertFact `hsum_filt (← mkAppM ``Carbon.Solvers.sum_filter_add_not #[xs, p])
            catch _ => pure ()
          -- `List.take n xs` or `List.drop n xs` directly under `List.sum`
          if inner.isAppOfArity ``List.take 3 || inner.isAppOfArity ``List.drop 3 then
            let n := inner.getAppArgs[1]!
            let xs := inner.getAppArgs[2]!
            try
              assertFact `hsum_td (← mkAppM ``Carbon.Solvers.sum_take_add_drop #[xs, n])
            catch _ => pure ()
          -- `List.map f ys` under `List.sum`
          if inner.isAppOfArity ``List.map 4 then
            let f := inner.getAppArgs[2]!
            let ys := inner.getAppArgs[3]!
            -- `ys = List.filter p xs`
            if ys.isAppOfArity ``List.filter 3 then
              let p := ys.getAppArgs[1]!
              let xs := ys.getAppArgs[2]!
              try
                assertFact `hsum_mfilt (← mkAppM ``Carbon.Solvers.sum_map_filter_add_not #[xs, p, f])
              catch _ => pure ()
              -- Subtraction inside `f = fun x => g x - h x`
              if let .lam xName xTy (.app (.app (.app (.app (.app (.app (.const ``HSub.hSub _) _) _) _) _) lhsB) rhsB) bi := f then
                try
                  let fL := Expr.lam xName xTy lhsB bi
                  let fR := Expr.lam xName xTy rhsB bi
                  assertFact `hsum_fsub (← mkAppM ``Carbon.Solvers.sum_map_filter_sub_le #[xs, p, fL, fR])
                catch _ => pure ()
            -- `ys = List.take n xs` or `List.drop n xs`
            if ys.isAppOfArity ``List.take 3 || ys.isAppOfArity ``List.drop 3 then
              let n := ys.getAppArgs[1]!
              let xs := ys.getAppArgs[2]!
              try
                assertFact `hsum_mtd (← mkAppM ``Carbon.Solvers.sum_map_take_add_drop #[xs, f, n])
              catch _ => pure ()
            -- Subtraction inside `f = fun x => g x - h x`
            if let .lam xName xTy (.app (.app (.app (.app (.app (.app (.const ``HSub.hSub _) _) _) _) _) lhsB) rhsB) bi := f then
              try
                let fL := Expr.lam xName xTy lhsB bi
                let fR := Expr.lam xName xTy rhsB bi
                assertFact `hsum_sub (← mkAppM ``Carbon.Solvers.sum_map_sub_le #[ys, fL, fR])
              catch _ => pure ()
      -- `(xs.filter p).length`
      for sub in collectSubExprs root (fun e => e.isAppOfArity ``List.length 2) do
        let inner := sub.getAppArgs[1]!
        if inner.isAppOfArity ``List.filter 3 then
          let p := inner.getAppArgs[1]!
          let xs := inner.getAppArgs[2]!
          try
            assertFact `hlen_filt (← mkAppM ``Carbon.Solvers.length_filter_add_not #[xs, p])
          catch _ => pure ()
    -- 2. Membership hypotheses `hx : x ∈ xs` → `x ≤ xs.sum` and `f x ≤ (xs.map f).sum`
    for decl in (← getLCtx) do
      if decl.isImplementationDetail then continue
      let ty ← instantiateMVars decl.type
      if ty.isAppOfArity ``Membership.mem 5 then
        let args := ty.getAppArgs
        let xs := args[3]!
        let xsTy ← inferType xs
        if xsTy.isAppOfArity ``List 1 then
          if xsTy.appArg!.isConstOf ``Nat then
            try
              assertFact `hmem_sum (← mkAppM ``Carbon.Solvers.mem_le_sum #[xs, mkFVar decl.fvarId])
            catch _ => pure ()
          -- Check if `(xs.map f).sum` appears in target
          for sub in collectSubExprs tgt (fun e => e.isAppOf ``List.sum) do
            let sargs := sub.getAppArgs
            if sargs.size ≥ 4 then
              let inner := sargs[3]!
              if inner.isAppOfArity ``List.map 4 then
                let f := inner.getAppArgs[2]!
                let ys := inner.getAppArgs[3]!
                if ys == xs || (← withTransparency .reducible (isDefEq ys xs)) then
                  try
                    assertFact `hmem_msum (← mkAppM ``Carbon.Solvers.mem_map_le_sum #[xs, f, mkFVar decl.fvarId])
                  catch _ => pure ()

/-- Core `list_sum_solve` tactic (scoped to the main goal via `focus`). -/
def listSumSolveCore : TacticM Unit := focus do
  -- Stage 1: linear homomorphism normalization in target and hypotheses
  evalTactic (← `(tactic| try simp only [list_sum_simp] at *))
  if (← getGoals).isEmpty then return
  -- Stage 2: harvest filter/take/drop/sub/mem linear partition bounds
  harvestListSumFacts
  -- Stage 3: try direct `omega` / `nat_ring`
  let saved ← saveState
  try
    evalTactic (← `(tactic| first | rfl | assumption | omega))
    if (← getGoals).isEmpty then return
    restoreState saved
  catch _ => restoreState saved
  let savedRing ← saveState
  try
    natRingCore
    if (← getGoals).isEmpty then return
    restoreState savedRing
  catch _ => restoreState savedRing
  -- Stage 4: pointwise monotonicity `(xs.map f).sum ≤ (xs.map g).sum` or `≤ xs.length * c`
  let closedMono ← withMainContext do
    let tgt ← instantiateMVars (← getMainTarget)
    if tgt.isAppOfArity ``LE.le 4 then
      let lhs := tgt.getAppArgs[2]!
      let rhs := tgt.getAppArgs[3]!
      if lhs.isAppOf ``List.sum && lhs.getAppArgs.size ≥ 4 then
        let lMap := lhs.getAppArgs[3]!
        if lMap.isAppOfArity ``List.map 4 then
          let savedMono ← saveState
          try
            if rhs.isAppOf ``List.sum && rhs.getAppArgs.size ≥ 4 && rhs.getAppArgs[3]!.isAppOfArity ``List.map 4 then
              evalTactic (← `(tactic|
                apply Carbon.Solvers.sum_map_le_sum_map;
                intro _x _hx;
                first | omega | (solve_by_elim) | (simp_all; omega)))
              if (← getGoals).isEmpty then return true
            else
              evalTactic (← `(tactic|
                apply Carbon.Solvers.sum_map_le_length_mul;
                intro _x _hx;
                first | omega | (solve_by_elim) | (simp_all; omega)))
              if (← getGoals).isEmpty then return true
            restoreState savedMono
          catch _ =>
            restoreState savedMono
    return false
  if closedMono then return
  withMainContext do
    throwError "list_sum_solve: could not close goal\n  {← instantiateMVars (← getMainTarget)}"

/-- Deterministic linear functional solver for `Nat` equalities and inequalities over
    `List.sum`, `List.map`, `List.filter`, `List.flatMap`, `List.take`, `List.drop`,
    `List.replicate`, `List.append`, and `List.length`. -/
elab "list_sum_solve" : tactic => listSumSolveCore

end Carbon.Solvers
