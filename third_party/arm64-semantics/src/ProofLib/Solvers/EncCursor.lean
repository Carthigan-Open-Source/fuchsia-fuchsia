/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Solvers.EncCursorLemmas
public import ProofLib.Solvers.ListSlice
public meta import Lean
public meta import ProofLib.Solvers.EncCursorLemmas
public meta import ProofLib.Solvers.ListSlice

/-!
# Relational Encoder Combinator & Prefix-Cursor Solver (`ProofLib.Solvers.EncCursor`)

- **Layer / Role**: Untrusted pure codec & prefix-cursor solver (`ProofLib:Proof`, zero `Arm64.*`
  / `Iris` / Mathlib imports, zero extra axioms).
- **Purpose**: Exports `enc_cursor_norm`, `enc_cursor_solve`, and `cursor_solve` (each accepting an
  optional `[extra, ...]` unfold/lemma list) for:
  1. `Specs.Codec.Enc` combinator normalization, forward witness synthesis, and backward inversion
     (`pure`, `bind`, `seqRight`, `fail`, `emit`, `check`, `checkCanon`, `limit`, `pick`,
     `pickCanon`, `or`/`<|>`, `capture`, `ofFn`, `encodeBy`), plus any downstream relational
     encoder rules tagged `@[enc_cursor_simp]` or passed in `[extra, ...]`.
  2. Polymorphic prefix-cursor & wire-framing algebra: length-matched append cancellation
     (`w₁ ++ r₁ = w₂ ++ r₂`), `take`/`drop` prefix extraction over `w₁ ++ w₂ ++ rest`, and
     `Option`/`Except` cursor-monad bind inversion and telescoping.
-/

set_option autoImplicit false

public section

attribute [enc_cursor_simp]
  -- Convert `SeqRight` (`*>` / `;` in `do`-blocks) to `Bind.bind` so fused bind rules fire
  Carbon.Solvers.enc_seqRight_runs_iff
  -- Fused `Specs.Codec.Enc` bind rules (matched before low-priority generic `enc_bind_runs_iff`)
  Carbon.Solvers.enc_pure_bind_runs_iff
  Carbon.Solvers.enc_fail_bind_runs_iff
  Carbon.Solvers.enc_emit_bind_runs_iff
  Carbon.Solvers.enc_check_bind_runs_iff
  Carbon.Solvers.enc_checkCanon_bind_runs_iff
  Carbon.Solvers.enc_limit_bind_runs_iff
  Carbon.Solvers.enc_pick_bind_runs_iff
  Carbon.Solvers.enc_pickCanon_bind_runs_iff
  Carbon.Solvers.enc_capture_bind_runs_iff
  Carbon.Solvers.enc_bind_assoc_runs_iff
  Carbon.Solvers.enc_bind_pure_right_runs_iff
  -- Atomic `Specs.Codec.Enc` rules
  Carbon.Solvers.enc_pure_runs_iff
  Carbon.Solvers.enc_fail_runs_iff
  Carbon.Solvers.enc_emit_runs_iff
  Carbon.Solvers.enc_check_runs_iff
  Carbon.Solvers.enc_checkCanon_runs_iff
  Carbon.Solvers.enc_limit_runs_iff
  Carbon.Solvers.enc_pick_runs_iff
  Carbon.Solvers.enc_pickCanon_runs_iff
  Carbon.Solvers.enc_or_runs_iff
  Carbon.Solvers.enc_orElse_runs_iff
  Carbon.Solvers.enc_capture_runs_iff
  Carbon.Solvers.enc_ofFn_runs_iff
  Carbon.Solvers.enc_encodeBy_runs_iff
  -- Wire append & cursor-monad structural normalization
  List.append_assoc List.nil_append List.append_nil List.cons_append
  List.append_eq_nil_iff
  Carbon.Solvers.option_cursor_bind_some Carbon.Solvers.option_cursor_bind_none
  Carbon.Solvers.except_cursor_bind_ok Carbon.Solvers.except_cursor_bind_error
  Option.bind_some Option.bind_none
  Option.some.injEq Except.ok.injEq Prod.mk.injEq
  -- Logic & existential collapse
  and_true true_and false_and and_false or_false false_or
  imp_self true_imp_iff false_imp_iff
  Bool.true_eq_false Bool.false_eq_true
  exists_eq_left exists_eq_left' exists_eq_right exists_eq_right'
  eq_self

attribute [enc_cursor_simp low]
  Carbon.Solvers.enc_bind_runs_iff

end

public meta section

namespace Carbon.Solvers

open Lean Meta Elab Tactic Term

/-- Collect all subexpressions matching `pred` (without loose bvars). -/
private def collectCursorSubExprs (e : Expr) (pred : Expr → Bool) : Array Expr :=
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

/-- Try to prove a `Nat` equality `prop` (e.g., `w₁.length = w₂.length`) using `list_solve_len`
    and `omega` inside the current local context. -/
private def tryProveLenEq (prop : Expr) : TermElabM (Option Expr) := do
  if let some (_, a, b) := prop.eq? then
    if a == b then return some (← mkEqRefl a)
  let mvar ← mkFreshExprSyntheticOpaqueMVar prop
  let ok ← try
    let gs ← Tactic.run mvar.mvarId! do
      evalTactic (← `(tactic| try simp only [list_solve_len] at *))
      if !(← getGoals).isEmpty then
        evalTactic (← `(tactic| first | rfl | assumption | omega))
    pure gs.isEmpty
  catch _ =>
    pure false
  if ok then
    return some (← instantiateMVars mvar)
  return none

/-- Run `simp only [enc_cursor_simp, extra...]` at `*` without failing. -/
private def runEncSimp (extra : Array (TSyntax `Lean.Parser.Tactic.simpLemma)) : TacticM Unit := do
  if (← getGoals).isEmpty then return
  if extra.isEmpty then
    evalTactic (← `(tactic| try simp only [enc_cursor_simp] at *))
  else
    evalTactic (← `(tactic| try simp only [enc_cursor_simp, $extra,*] at *))

/-- Run `simp_all only [enc_cursor_simp, extra...]` without failing. -/
private def runEncSimpAll (extra : Array (TSyntax `Lean.Parser.Tactic.simpLemma)) : TacticM Unit := do
  if (← getGoals).isEmpty then return
  if extra.isEmpty then
    evalTactic (← `(tactic| try simp_all only [enc_cursor_simp]))
  else
    evalTactic (← `(tactic| try simp_all only [enc_cursor_simp, $extra,*]))

/-- Syntactic match for `HAppend.hAppend xs ys` (arity 6) or `List.append xs ys` (arity 3),
    recognizing both `List α` and reducible aliases like `Specs.Codec.Bytes`. -/
private def matchListAppendPure? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HAppend.hAppend 6 then
    let args := e.getAppArgs
    if args[0]!.isAppOfArity ``List 1 || args[0]!.isConstOf ``Specs.Codec.Bytes then
      some (args[4]!, args[5]!)
    else none
  else if e.isAppOfArity ``List.append 3 then
    let args := e.getAppArgs
    some (args[1]!, args[2]!)
  else none

/-- `MetaM` match for `HAppend.hAppend xs ys` / `List.append xs ys` (unfolds reducible `List` aliases). -/
private def matchListAppend? (e : Expr) : MetaM (Option (Expr × Expr)) := do
  if let some p := matchListAppendPure? e then
    return some p
  if e.isAppOfArity ``HAppend.hAppend 6 then
    let args := e.getAppArgs
    if (← whnfR args[0]!).isAppOfArity ``List 1 then
      return some (args[4]!, args[5]!)
  return none

/-- Unpack one `∃`, `∧`, cursor-monad bind hypothesis, or safe variable equality `x = e`. -/
private def unpackOneCursorHyp : TacticM Bool := do
  if (← getGoals).isEmpty then return false
  withMainContext do
    let lctx ← getLCtx
    for decl in lctx do
      if decl.isImplementationDetail || decl.isLet then continue
      let ty ← instantiateMVars decl.type
      if !(← isProp ty) then continue
      let idStx := mkIdent decl.userName
      -- 1. `∃ x, P x`
      if ty.isAppOfArity ``Exists 2 then
        let saved ← saveState
        try
          evalTactic (← `(tactic| rcases $idStx:ident with ⟨_, _⟩))
          return true
        catch _ => restoreState saved
      -- 2. `P ∧ Q`
      if ty.isAppOfArity ``And 2 then
        let saved ← saveState
        try
          evalTactic (← `(tactic| rcases $idStx:ident with ⟨_, _⟩))
          return true
        catch _ => restoreState saved
      -- 3. `(m >>= f) = some (b, rest)` or `(m >>= f) = Except.ok (b, rest)`
      if let some (_, lhs, rhs) := ty.eq? then
        if lhs.isAppOf ``Bind.bind && rhs.isAppOfArity ``Option.some 2 &&
            rhs.getAppArgs[1]!.isAppOfArity ``Prod.mk 4 then
          let saved ← saveState
          try
            evalTactic (← `(tactic| rw [Carbon.Solvers.option_cursor_bind_eq_some_iff] at $idStx:ident))
            return true
          catch _ => restoreState saved
        if lhs.isAppOf ``Bind.bind && rhs.isAppOfArity ``Except.ok 3 &&
            rhs.getAppArgs[2]!.isAppOfArity ``Prod.mk 4 then
          let saved ← saveState
          try
            evalTactic (← `(tactic| rw [Carbon.Solvers.except_cursor_bind_eq_ok_iff] at $idStx:ident))
            return true
          catch _ => restoreState saved
      -- 4. Safe `subst` on `x = e` or `e = x` when `x` is a free data variable not in `e`
      if let some (_, lhs, rhs) := ty.eq? then
        if lhs.isFVar && !rhs.containsFVar lhs.fvarId! then
          let saved ← saveState
          try
            evalTactic (← `(tactic| subst $idStx:ident))
            return true
          catch _ => restoreState saved
        if rhs.isFVar && !lhs.containsFVar rhs.fvarId! then
          let saved ← saveState
          try
            evalTactic (← `(tactic| subst $idStx:ident))
            return true
          catch _ => restoreState saved
    return false

/-- Reduce one `List.take n (w ++ r)` or `List.drop n (w ++ r)` term when `w.length = n`. -/
private def reduceOneTakeDropAppend : TacticM Bool := do
  if (← getGoals).isEmpty then return false
  withMainContext do
    let tgt ← instantiateMVars (← getMainTarget)
    let mut roots : Array Expr := #[tgt]
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail && !decl.isLet then
        let ty ← instantiateMVars decl.type
        if ← isProp ty then
          roots := roots.push ty
    for root in roots do
      for sub in collectCursorSubExprs root (fun e => e.isAppOfArity ``List.take 3 || e.isAppOfArity ``List.drop 3) do
        let args := sub.getAppArgs
        let n := args[1]!
        let xs := args[2]!
        if let some (w, r) ← matchListAppend? xs then
          let wLen ← mkAppM ``List.length #[w]
          let eqProp ← mkEq wLen n
          if let some hLen ← tryProveLenEq eqProp then
            let saved ← saveState
            try
              let lem ←
                if sub.isAppOfArity ``List.take 3 then
                  mkAppOptM ``Carbon.Solvers.take_append_of_length_eq #[none, none, none, some r, some hLen]
                else
                  mkAppOptM ``Carbon.Solvers.drop_append_of_length_eq #[none, none, none, some r, some hLen]
              let lemTy ← inferType lem
              let hName ← mkFreshUserName `htd
              let g ← getMainGoal
              let g' ← g.assert hName lemTy lem
              let (fvar, g'') ← g'.intro1P
              replaceMainGoal [g'']
              let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
              evalTactic (← `(tactic| try simp only [$idStx:ident] at *))
              if (← getGoals).isEmpty then return true
              evalTactic (← `(tactic| try clear $idStx:ident))
              let tgtAfter ← instantiateMVars (← getMainTarget)
              let mut stillPresent : Bool := decide ((collectCursorSubExprs tgtAfter (· == sub)).size > 0)
              if !stillPresent then
                for d in (← getLCtx) do
                  if d.fvarId != fvar && !d.isImplementationDetail && !d.isLet then
                    let dt ← instantiateMVars d.type
                    if (collectCursorSubExprs dt (· == sub)).size > 0 then
                      stillPresent := true
              if !stillPresent || tgtAfter != tgt then
                return true
              restoreState saved
            catch _ => restoreState saved
    return false

/-- Check whether `prop` is already present in the current local context. -/
private def hasHypType (prop : Expr) : MetaM Bool := do
  for d in (← getLCtx) do
    if !d.isImplementationDetail then
      if (← instantiateMVars d.type) == prop then
        return true
  return false

/-- Cancel one `w₁ ++ r₁ = w₂ ++ r₂` hypothesis when `w₁.length = w₂.length` or
    `r₁.length = r₂.length` is provable. -/
private def cancelOneAppendHyp : TacticM Bool := do
  if (← getGoals).isEmpty then return false
  withMainContext do
    for decl in (← getLCtx) do
      if decl.isImplementationDetail || decl.isLet then continue
      let ty ← instantiateMVars decl.type
      if let some (_, lhs, rhs) := ty.eq? then
        if let (some (w₁, r₁), some (w₂, r₂)) := (← matchListAppend? lhs, ← matchListAppend? rhs) then
          if w₁ == w₂ && r₁ == r₂ then continue
          let eqW ← mkEq w₁ w₂
          let eqR ← mkEq r₁ r₂
          if (w₁ == w₂ || (← hasHypType eqW)) && (r₁ == r₂ || (← hasHypType eqR)) then continue
          -- Left length match: `w₁.length = w₂.length`
          let lenW₁ ← mkAppM ``List.length #[w₁]
          let lenW₂ ← mkAppM ``List.length #[w₂]
          if let some hLen ← tryProveLenEq (← mkEq lenW₁ lenW₂) then
            let saved ← saveState
            try
              let prf ← mkAppM ``Carbon.Solvers.append_inj_of_length_eq_left #[mkFVar decl.fvarId, hLen]
              let prfTy ← inferType prf
              let hName ← mkFreshUserName `hsplit
              let g ← getMainGoal
              let g' ← g.assert hName prfTy prf
              let (fvar, g'') ← g'.intro1P
              replaceMainGoal [g'']
              let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
              evalTactic (← `(tactic| rcases $idStx:ident with ⟨_, _⟩))
              return true
            catch _ => restoreState saved
          -- Right length match: `r₁.length = r₂.length`
          let lenR₁ ← mkAppM ``List.length #[r₁]
          let lenR₂ ← mkAppM ``List.length #[r₂]
          if let some hLen ← tryProveLenEq (← mkEq lenR₁ lenR₂) then
            let saved ← saveState
            try
              let prf ← mkAppM ``Carbon.Solvers.append_inj_of_length_eq_right #[mkFVar decl.fvarId, hLen]
              let prfTy ← inferType prf
              let hName ← mkFreshUserName `hsplit
              let g ← getMainGoal
              let g' ← g.assert hName prfTy prf
              let (fvar, g'') ← g'.intro1P
              replaceMainGoal [g'']
              let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
              evalTactic (← `(tactic| rcases $idStx:ident with ⟨_, _⟩))
              return true
            catch _ => restoreState saved
    return false

/-- Non-failing normalizer for `Specs.Codec.Enc` combinators and prefix-cursor framing goals. -/
def encCursorNormCore (extra : Array (TSyntax `Lean.Parser.Tactic.simpLemma)) : TacticM Unit := focus do
  for _ in [:16] do
    if (← getGoals).isEmpty then return
    runEncSimp extra
    if (← getGoals).isEmpty then return
    if ← unpackOneCursorHyp then continue
    if ← reduceOneTakeDropAppend then continue
    if ← cancelOneAppendHyp then continue
    break

/-- Search a conjunction tree for an equality pinning bound variable `.bvar idx` to a closed term. -/
private partial def findBVarPin (idx : Nat) (e : Expr) : Option Expr :=
  if let some (_, lhs, rhs) := e.eq? then
    if lhs == Expr.bvar idx && !rhs.hasLooseBVars then some rhs
    else if rhs == Expr.bvar idx && !lhs.hasLooseBVars then some lhs
    else none
  else if e.isAppOfArity ``And 2 then
    findBVarPin idx e.getAppArgs[0]! <|> findBVarPin idx e.getAppArgs[1]!
  else none

/-- Search a conjunction tree for an append equation `buf = bvar i ++ bvar j` where `buf` is
    syntactically `e₁ ++ e₂` (returns `(e₁, e₂)`). -/
private partial def findAppendSplitPin (i j : Nat) (e : Expr) : Option (Expr × Expr) :=
  if let some (_, lhs, rhs) := e.eq? then
    let check (side other : Expr) : Option (Expr × Expr) :=
      match matchListAppendPure? side with
      | some (a, b) =>
        if a == Expr.bvar i && b == Expr.bvar j && !other.hasLooseBVars then
          matchListAppendPure? other
        else none
      | none => none
    check rhs lhs <|> check lhs rhs
  else if e.isAppOfArity ``And 2 then
    findAppendSplitPin i j e.getAppArgs[0]! <|> findAppendSplitPin i j e.getAppArgs[1]!
  else none

/-- Closing solver for `Specs.Codec.Enc` combinators and prefix-cursor framing obligations. -/
private partial def encCursorSolveClose
    (extra : Array (TSyntax `Lean.Parser.Tactic.simpLemma)) (depth : Nat) : TacticM Unit := do
  encCursorNormCore extra
  if (← getGoals).isEmpty then return
  -- 1. Direct cheap closers
  let savedDirect ← saveState
  try
    evalTactic (← `(tactic| first | rfl | assumption | contradiction | omega | decide))
    if (← getGoals).isEmpty then return
    restoreState savedDirect
  catch _ => restoreState savedDirect
  -- 2. Split top-level `∧` or `↔`
  let tgt ← withMainContext do pure (← instantiateMVars (← getMainTarget)).headBeta
  if tgt.isAppOfArity ``And 2 || tgt.isAppOfArity ``Iff 2 then
    let savedSplit ← saveState
    try
      evalTactic (← `(tactic| constructor))
      let gs ← getGoals
      for _ in [:gs.length] do
        focus (encCursorSolveClose extra depth)
      if (← getGoals).isEmpty then return
      restoreState savedSplit
    catch _ => restoreState savedSplit
  -- 3. Goal-directed existential witness synthesis (bounded by `depth`)
  if depth > 0 && tgt.isAppOfArity ``Exists 2 then
    let lam := tgt.getAppArgs[1]!
    if let .lam _ dom body _ := lam then
      -- 3a. `∃ _ : Unit, P`
      if dom.isConstOf ``Unit then
        let savedU ← saveState
        try
          evalTactic (← `(tactic| refine ⟨(), ?_⟩))
          encCursorSolveClose extra (depth - 1)
          if (← getGoals).isEmpty then return
          restoreState savedU
        catch _ => restoreState savedU
      -- 3b. `∃ x, ... ∧ x = e ∧ ...`
      if let some witness := findBVarPin 0 body then
        let savedPin ← saveState
        try
          let gs ← withMainContext do
            let g ← getMainGoal
            let exPrf ← mkAppOptM ``Exists.intro #[some dom, some lam, some witness]
            g.apply exPrf
          replaceMainGoal gs
          encCursorSolveClose extra (depth - 1)
          if (← getGoals).isEmpty then return
          restoreState savedPin
        catch _ => restoreState savedPin
      -- 3c. `∃ w₁ w₂, ... ∧ (e₁ ++ e₂) = w₁ ++ w₂`
      if body.isAppOfArity ``Exists 2 then
        if let .lam _ dom₂ body₂ _ := body.getAppArgs[1]! then
          if let some (e₁, e₂) := findAppendSplitPin 1 0 body₂ then
            let savedApp ← saveState
            try
              let gs ← withMainContext do
                let g ← getMainGoal
                let ex1 ← mkAppOptM ``Exists.intro #[some dom, some lam, some e₁]
                let [g1] ← g.apply ex1 | throwError "unexpected ex1"
                let tgt1 ← g1.withContext do pure (← instantiateMVars (← g1.getType)).headBeta
                let lam2 := tgt1.getAppArgs[1]!
                let ex2 ← g1.withContext do mkAppOptM ``Exists.intro #[some dom₂, some lam2, some e₂]
                g1.apply ex2
              replaceMainGoal gs
              encCursorSolveClose extra (depth - 1)
              if (← getGoals).isEmpty then return
              restoreState savedApp
            catch _ => restoreState savedApp
      -- 3d. Match against existing local variables of the exact witness type (e.g., `pick` / `capture`)
      let candidates : Array FVarId ← withMainContext do
        let mut cs : Array FVarId := #[]
        for decl in (← getLCtx) do
          if !decl.isImplementationDetail then
            let dTy ← instantiateMVars decl.type
            if dTy == dom || (← withTransparency .reducible (isDefEq dTy dom)) then
              cs := cs.push decl.fvarId
        pure cs
      for fv in candidates do
        let savedCand ← saveState
        try
          let gs ← withMainContext do
            let g ← getMainGoal
            let exPrf ← mkAppOptM ``Exists.intro #[some dom, some lam, some (mkFVar fv)]
            g.apply exPrf
          replaceMainGoal gs
          encCursorSolveClose extra (depth - 1)
          if (← getGoals).isEmpty then return
          restoreState savedCand
        catch _ => restoreState savedCand
  -- 4. `simp_all` with `enc_cursor_simp` + local hypotheses (handles prefix telescoping!)
  let savedSimpAll ← saveState
  try
    runEncSimpAll extra
    if (← getGoals).isEmpty then return
    evalTactic (← `(tactic| first | rfl | assumption | contradiction | omega | decide))
    if (← getGoals).isEmpty then return
    restoreState savedSimpAll
  catch _ => restoreState savedSimpAll
  -- 5. Fallback to `list_solve` for residual slice/append/getElem wire equalities
  let savedList ← saveState
  try
    listSolveCore
    if (← getGoals).isEmpty then return
    restoreState savedList
  catch _ => restoreState savedList
  withMainContext do
    throwError "enc_cursor_solve: could not close goal\n  {← instantiateMVars (← getMainTarget)}"

/-- Normalize `Specs.Codec.Enc` combinators and prefix-cursor hypotheses without failing. -/
syntax "enc_cursor_norm" (" [" Lean.Parser.Tactic.simpLemma,* "]")? : tactic

elab_rules : tactic
  | `(tactic| enc_cursor_norm) => encCursorNormCore #[]
  | `(tactic| enc_cursor_norm [ $xs,* ]) => encCursorNormCore xs.getElems

/-- Deterministic solver for `Specs.Codec.Enc` combinators (introduction, inversion, uniqueness)
    and prefix-cursor wire-framing goals. Accepts optional `[def1, lem2, ...]` unfold/simp lemmas. -/
syntax "enc_cursor_solve" (" [" Lean.Parser.Tactic.simpLemma,* "]")? : tactic

elab_rules : tactic
  | `(tactic| enc_cursor_solve) => focus (encCursorSolveClose #[] 6)
  | `(tactic| enc_cursor_solve [ $xs,* ]) => focus (encCursorSolveClose xs.getElems 6)

/-- Alias for `enc_cursor_solve` for pure prefix-cursor framing and wire-splitting goals. -/
syntax "cursor_solve" (" [" Lean.Parser.Tactic.simpLemma,* "]")? : tactic

elab_rules : tactic
  | `(tactic| cursor_solve) => focus (encCursorSolveClose #[] 6)
  | `(tactic| cursor_solve [ $xs,* ]) => focus (encCursorSolveClose xs.getElems 6)

end Carbon.Solvers
