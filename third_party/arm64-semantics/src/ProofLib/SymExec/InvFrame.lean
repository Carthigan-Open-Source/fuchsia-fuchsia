/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.ABI
public import ProofLib.Sep.Tactics
public import ProofLib.SymExec.Stepper
public meta import Lean
public meta import ProofLib.Logic.ABI
public meta import ProofLib.Sep.Tactics
public meta import ProofLib.SymExec.Stepper

/-!
# Invariant Opening/Packing & Loop-Frame Tactics (`ProofLib.SymExec.InvFrame`)

- **Layer / Role**: Untrusted proof automation (`ProofLib:Proof`, zero `Iris` or `Model` imports).
- **Purpose**: Provides interactive separation-logic invariant and loop-framing tactics for
  `AbiCallOk`, `Reaches`, and `Entails` goals:
  1. `sym_open_inv`: Opens `AbiCallOk` (via `AbiCallOk.of_exact_stack` when applicable), selectively
     unfolds named invariant definitions ONLY in the spatial precondition (leaving the postcondition
     folded), hoists and introduces all `∃ₛ` binders with clean names, extracts all `⌜φ⌝` pure
     conjuncts into atomic local hypotheses, and right-associates the spatial precondition.
  2. `sym_pack_post`: Steps `RET` / closes `Reaches.ret` (when on a `Reaches` goal), selectively
     unfolds named (or existential-bearing) invariant definitions ONLY on the RHS postcondition,
     hoists `∃ₛ` binders out of separating conjunctions to instantiate `[w1, w2, ...]`, runs
     `sep_frame`, and splits/discharges pure side conditions leaving only non-trivial `Prop` goals.
  3. `sym_frame_keep`: Partitions the spatial precondition in `O(n log n)` (via reflected `sepBig`
     permutation, zero `ac_rfl`) into `ctx ∗ regsOwn rb ∗ active_1 ∗ ... ∗ active_k ∗ FrameRest`,
     optionally binding `let frameName : SepProp := FrameRest` as an opaque local definition.
  4. `sym_latch_regs` / `sym_generalize_regs`: Generalizes mutating loop-carried registers inside
     `regsOwn (MachineRegs.mk ...)` (either replacing listed registers `[x8, x9, ...]` with fresh
     variables or generalizing the entire bank to `rbLoop : MachineRegs` while keeping equality
     hypotheses `hsp`, `hx19`, ... for preserved registers), warning when an unspilled `x30`
     referenced in a `Reaches` postcondition is generalized away (`carbon.symexec.lintX30`).
  5. `sym_bupd`: Eliminates `|==> X` atoms in the spatial precondition (bare `sym_bupd`) or applies
     frame-preserving basic update lemmas `A ⊢ |==> B` (`sym_bupd h`, `sym_bupd [h1, h2, ...]`) on
     `Reaches`, `P ⊢ ExecAt`, and `P ⊢ |==> Q` goals, unpacking exposed `∃ₛ` / `⌜φ⌝` atoms with
     optional `as <rcasesPat>` / `as [...]` binder patterns.
-/

@[expose] public section

namespace Carbon

open Arm64 Arm64.Obj Arm64.Process

/-! ## 1. Kernel Congruence & Existential/Return Bridge Lemmas -/

/-- Rewrite the spatial precondition `P` of a `Reaches` goal along `heq : P = P'`. -/
theorem invFrame_reaches_eq_pre {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P P' : SepProp} {post : BitVec 64 → SepProp}
    (heq : P = P') (h : Reaches onExit pc P' post) :
    Reaches onExit pc P post :=
  heq ▸ h

/-- Rewrite the postcondition `post` of a `Reaches` goal along `heq : post = post'`. -/
theorem invFrame_reaches_eq_post {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : SepProp} {post post' : BitVec 64 → SepProp}
    (heq : post = post') (h : Reaches onExit pc P post') :
    Reaches onExit pc P post :=
  heq ▸ h

/-- Simultaneously rewrite `P` and `post` of a `Reaches` goal along propositional equalities. -/
theorem invFrame_reaches_eq_pre_post {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P P' : SepProp} {post post' : BitVec 64 → SepProp}
    (hP : P = P') (hpost : post = post') (h : Reaches onExit pc P' post') :
    Reaches onExit pc P post :=
  hP ▸ hpost ▸ h

/-- Rewrite the LHS of an entailment `P ⊢ Q` along `heq : P = P'`. -/
theorem invFrame_entails_lhs_eq {P P' Q : SepProp}
    (heq : P = P') (h : P' ⊢ Q) :
    P ⊢ Q :=
  heq ▸ h

/-- Rewrite the RHS of an entailment `P ⊢ Q` along `heq : Q = Q'`. -/
theorem invFrame_entails_rhs_eq {P Q Q' : SepProp}
    (heq : Q = Q') (h : P ⊢ Q') :
    P ⊢ Q :=
  heq ▸ h

/-- Rewrite the inner RHS of a basic-update entailment `P ⊢ |==> Q` along `heq : Q = Q'`. -/
theorem invFrame_entails_bupd_rhs_eq {P Q Q' : SepProp}
    (heq : Q = Q') (h : P ⊢ |==> Q') :
    P ⊢ |==> Q :=
  heq ▸ h

/-- Instantiate a top-level existential `∃ₛ x, Φ x` under `|==>` on the RHS of an entailment. -/
theorem invFrame_entails_bupd_exists_intro.{u} {α : Sort u} {P : SepProp}
    (Φ : α → SepProp) (w : α) (h : P ⊢ |==> Φ w) :
    P ⊢ |==> (∃ₛ x, Φ x) :=
  Entails.trans h (bupd_mono (sepExists_intro Φ w))

/-- Instantiate a top-level existential `∃ₛ x, Φ x` on the RHS of a plain entailment. -/
theorem invFrame_entails_plain_exists_intro.{u} {α : Sort u} {P : SepProp}
    (Φ : α → SepProp) (w : α) (h : P ⊢ Φ w) :
    P ⊢ (∃ₛ x, Φ x) :=
  Entails.trans h (sepExists_intro Φ w)

/-- Close a single-PC exit `Reaches` goal `fun pc' => ⌜pc' = targetPc⌝ ∗ Q` at `pc = targetPc`
    by establishing `P ⊢ |==> Q`. -/
theorem invFrame_reaches_ret_at {onExit : ProcessOutcome → Prop} {pc targetPc : BitVec 64}
    {P Q : SepProp} (hpc : pc = targetPc) (h : P ⊢ |==> Q) :
    Reaches onExit pc P (fun pc' => ⌜pc' = targetPc⌝ ∗ Q) :=
  Reaches.bupd_post (Reaches.mono_pre
    (Entails.trans h (bupd_mono (pure_sepConj_intro_left hpc Entails.rfl)))
    (Reaches.refl_post onExit pc (fun pc' => |==> (⌜pc' = targetPc⌝ ∗ Q))))

/-- Close a `Reaches onExit pc P post` goal immediately at the current `pc` via `P ⊢ |==> post pc`. -/
theorem invFrame_reaches_post_here {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : SepProp} {post : BitVec 64 → SepProp} (h : P ⊢ |==> post pc) :
    Reaches onExit pc P post :=
  Reaches.bupd_post (Reaches.mono_pre h (Reaches.refl_post onExit pc (fun pc' => |==> post pc')))

/-- Eliminate a basic update modality `|==> P` on the left of a separating conjunction in a
    `LHS ⊢ |==> Q` entailment. -/
theorem invFrame_entails_bupd_elim_pre {P R Q : SepProp}
    (h : (P ∗ R) ⊢ |==> Q) :
    ((|==> P) ∗ R) ⊢ |==> Q :=
  Entails.trans (bupd_frame_r P R) (bupd_bind h)

/-- Apply a frame-preserving basic update `hupd : A ⊢ |==> B` to a left-pulled sub-assertion `A`
    (`hpull : P ⊢ A ∗ Pre`) in a `P ⊢ |==> Q` goal, continuing from `B ∗ Pre`. -/
theorem invFrame_entails_bupd_in_pre_left {P Pre A B Q : SepProp}
    (hpull : P ⊢ A ∗ Pre) (hupd : A ⊢ |==> B) (hcont : (B ∗ Pre) ⊢ |==> Q) :
    P ⊢ |==> Q :=
  Entails.trans hpull
    (Entails.trans (sepConj_mono_left Pre hupd)
      (Entails.trans (bupd_frame_r B Pre) (bupd_bind hcont)))

/-- Eliminate a nested `|==> A` inside the left payload `(A ∗ B)` while preserving the `(payload ∗ Frame)`
    boundary on a `Reaches` goal. -/
theorem invFrame_reaches_bupd_in_left {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {A B Frame : SepProp} {post : BitVec 64 → SepProp}
    (h : Reaches onExit pc ((A ∗ B) ∗ Frame) post) :
    Reaches onExit pc (((|==> A) ∗ B) ∗ Frame) post := by
  rw [sepConj_assoc]
  exact Reaches.bupd_elim_pre (by rwa [← sepConj_assoc])

/-- Eliminate a nested `|==> A` inside the left payload `(A ∗ B)` while preserving the `(payload ∗ Frame)`
    boundary on an `ExecAt` goal. -/
theorem invFrame_execAt_bupd_in_left {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {A B Frame : SepProp}
    (h : ((A ∗ B) ∗ Frame) ⊢ ExecAt onExit pc) :
    (((|==> A) ∗ B) ∗ Frame) ⊢ ExecAt onExit pc := by
  rw [sepConj_assoc]
  exact ExecAt.bupd_elim_pre (by rwa [← sepConj_assoc])

/-- Eliminate a nested `|==> A` inside the left payload `(A ∗ B)` while preserving the `(payload ∗ Frame)`
    boundary on a `LHS ⊢ |==> Q` goal. -/
theorem invFrame_entails_bupd_in_left {A B Frame Q : SepProp}
    (h : ((A ∗ B) ∗ Frame) ⊢ |==> Q) :
    (((|==> A) ∗ B) ∗ Frame) ⊢ |==> Q := by
  rw [sepConj_assoc]
  exact invFrame_entails_bupd_elim_pre (by rwa [← sepConj_assoc])

end Carbon

end

/-! ## 2. `MetaM` Engines & Interactive Tactic Elaborators -/

@[expose] public meta section

register_option carbon.symexec.lintX30 : Bool := {
  defValue := true
  descr := "Warn in `sym_generalize_regs` / `sym_latch_regs` when `x30` is generalized away while still referenced in the `Reaches` postcondition and not spilled in `pre`."
}

namespace Carbon

open Lean Meta Elab Tactic
open Arm64 Arm64.Obj Arm64.Process

namespace InvFrameImpl

/-! ### 2.1 Shared Expression Inspection, Existential Hoisting, & Selective Unfolding -/

/-- Expand a single local `let`-bound free variable `fid := val` everywhere inside `e`
    (judgmentally equal by `Eq.refl`). -/
partial def expandSingleLetFVar (e : Expr) (fid : FVarId) (val : Expr) : Expr × Bool :=
  if !e.hasFVar then
    (e, false)
  else
    match e with
    | .fvar id =>
      if id == fid then (val, true) else (e, false)
    | .app f a =>
      let (f', bf) := expandSingleLetFVar f fid val
      let (a', ba) := expandSingleLetFVar a fid val
      if bf || ba then (mkApp f' a', true) else (e, false)
    | .lam nm ty body bi =>
      let (ty', bt) := expandSingleLetFVar ty fid val
      let (body', bb) := expandSingleLetFVar body fid val
      if bt || bb then (.lam nm ty' body' bi, true) else (e, false)
    | .forallE nm ty body bi =>
      let (ty', bt) := expandSingleLetFVar ty fid val
      let (body', bb) := expandSingleLetFVar body fid val
      if bt || bb then (.forallE nm ty' body' bi, true) else (e, false)
    | .letE nm ty v body nonDep =>
      let (ty', bt) := expandSingleLetFVar ty fid val
      let (v', bv) := expandSingleLetFVar v fid val
      let (body', bb) := expandSingleLetFVar body fid val
      if bt || bv || bb then (.letE nm ty' v' body' nonDep, true) else (e, false)
    | .mdata md b =>
      let (b', bb) := expandSingleLetFVar b fid val
      if bb then (.mdata md b', true) else (e, false)
    | .proj tn idx s =>
      let (s', bs) := expandSingleLetFVar s fid val
      if bs then (.proj tn idx s', true) else (e, false)
    | _ => (e, false)

/-- Resolve user-supplied invariant identifiers to either local `let`-bound `FVarId`s or global
    declaration `Name`s. -/
def resolveInvTargets (ids : Array Ident) : MetaM (Array (FVarId × Expr) × Array Name) := do
  let lctx ← getLCtx
  let mut letTargets : Array (FVarId × Expr) := #[]
  let mut constTargets : Array Name := #[]
  for id in ids do
    if let some decl := lctx.findFromUserName? id.getId then
      if let some val := decl.value? then
        letTargets := letTargets.push (decl.fvarId, val)
      else
        throwErrorAt id "sym_open_inv / sym_pack_post: local variable `{id.getId}` is not a `let` definition"
    else
      let nm ← realizeGlobalConstNoOverloadWithInfo id
      constTargets := constTargets.push nm
  return (letTargets, constTargets)

/-- Unfold ONLY the specified local `let` bindings and global definitions inside `sepExpr : SepProp`,
    returning `(sepExpr', some hEq)` when changed (or `(sepExpr, none)` when unchanged). -/
def unfoldSelectedInSep (sepExpr : Expr) (letTargets : Array (FVarId × Expr))
    (constTargets : Array Name) : MetaM (Expr × Option Expr) := do
  let mut cur := sepExpr
  let mut hAcc? : Option Expr := none
  let mut didLet := false
  for (fid, val) in letTargets do
    let (next, changed) := expandSingleLetFVar cur fid val
    if changed then
      cur := next
      didLet := true
  if didLet then
    let eqTy ← mkEq sepExpr cur
    let prf ← mkExpectedTypeHint
      (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) cur) eqTy
    hAcc? := some prf
  -- Unfold global constants iteratively (supporting `[OuterInv, InnerInv]` chains)
  for _ in [0 : 3] do
    let mut passChanged := false
    for nm in constTargets do
      if (cur.find? fun sub => sub.isConstOf nm).isSome then
        let saved ← saveState
        let unf? ← try
            let res ← Lean.Meta.unfold cur nm
            Pure.pure (some res)
          catch _ =>
            restoreState saved
            Pure.pure none
        if let some res := unf? then
          if res.expr != cur then
            let hStep ← res.getProof
            hAcc? ← match hAcc? with
              | none => Pure.pure (some hStep)
              | some hPrev => some <$> mkEqTrans hPrev hStep
            cur := res.expr
            passChanged := true
    if !passChanged then
      break
  -- Clean any exposed `MachineRegs` constructor projections (`Eq.refl`)
  if hAcc?.isSome then
    let (curClean, hProj?) ← SymExecImpl.reduceCtorRegProjsWithProof cur
    if let some hProj := hProj? then
      hAcc? ← match hAcc? with
        | none => Pure.pure (some hProj)
        | some hPrev => some <$> mkEqTrans hPrev hProj
      cur := curClean
  return (cur, hAcc?)

/-- Rewrite the spatial precondition `P` of a `Reaches` or `Entails` goal along `hEq : P = P'`. -/
def rewriteGoalPreEq (mvarId : MVarId) (newP hEq : Expr) : MetaM MVarId :=
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    if goalTy.isAppOfArity ``Reaches 4 then
      let onExit := goalTy.getArg! 0
      let pc := goalTy.getArg! 1
      let oldP := goalTy.getArg! 2
      let post := goalTy.getArg! 3
      let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit pc newP post)
      let hCast ← mkExpectedTypeHint hEq (← mkEq oldP newP)
      mvarId.assign (mkApp7 (mkConst ``invFrame_reaches_eq_pre)
        onExit pc oldP newP post hCast mNext)
      return mNext.mvarId!
    else if goalTy.isAppOfArity ``Entails 2 then
      let oldP := goalTy.getArg! 0
      let Q := goalTy.getArg! 1
      let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) newP Q)
      let hCast ← mkExpectedTypeHint hEq (← mkEq oldP newP)
      mvarId.assign (mkApp5 (mkConst ``invFrame_entails_lhs_eq) oldP newP Q hCast mNext)
      return mNext.mvarId!
    else
      throwError "internal error: expected `Reaches` or `Entails` goal, got `{goalTy}`"

/-- Rewrite the RHS (either `|==> innerRhs` when `isBupd = true` or plain `innerRhs`) of an
    `Entails` goal along `hEq : oldRhs = newRhs`. -/
def rewriteEntailsRhsEq (mvarId : MVarId) (isBupd : Bool) (newRhs hEq : Expr) : MetaM MVarId :=
  mvarId.withContext do
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Entails 2 do
      throwError "internal error: expected `Entails` goal, got `{goalTy}`"
    let P := goalTy.getArg! 0
    let fullRhs := (goalTy.getArg! 1).cleanupAnnotations
    if isBupd then
      let oldRhs := fullRhs.getArg! 0
      let mNext ← mkFreshExprSyntheticOpaqueMVar
        (mkApp2 (mkConst ``Entails) P (mkApp (mkConst ``bupd) newRhs))
      let hCast ← mkExpectedTypeHint hEq (← mkEq oldRhs newRhs)
      mvarId.assign (mkApp5 (mkConst ``invFrame_entails_bupd_rhs_eq)
        P oldRhs newRhs hCast mNext)
      return mNext.mvarId!
    else
      let oldRhs := fullRhs
      let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) P newRhs)
      let hCast ← mkExpectedTypeHint hEq (← mkEq oldRhs newRhs)
      mvarId.assign (mkApp5 (mkConst ``invFrame_entails_rhs_eq)
        P oldRhs newRhs hCast mNext)
      return mNext.mvarId!

/-- Hoist the leftmost `∃ₛ x, Φ x` out of arbitrary `sepConj` (and `let`) nesting inside `e`,
    preserving the original binder name on the hoisted `sepExists` lambda and returning
    `some (sepExists dom fn', hEq : e = sepExists dom fn')`. Never unfolds sealed `SepProp` atoms. -/
partial def hoistSepExistsInExpr? (e : Expr) : MetaM (Option (Expr × Expr)) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if c.isAppOfArity ``Carbon.sepExists 2 then
    let hRefl := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) e
    return some (c, hRefl)
  if let .letE _ _ val body _ := c then
    let inst := body.instantiate1 val
    if let some (exInst, hInst) ← hoistSepExistsInExpr? inst then
      let hCast ← mkExpectedTypeHint hInst (← mkEq e exInst)
      return some (exInst, hCast)
    return none
  if c.isAppOfArity ``Carbon.sepConj 2 then
    let l := c.getArg! 0
    let r := c.getArg! 1
    if let some (exL, hL) ← hoistSepExistsInExpr? l then
      let dom := exL.getArg! 0
      let fn := exL.getArg! 1
      let uLvl ← getLevel dom
      let ctxLam := Expr.lam `_x dom (mkApp2 (mkConst ``sepConj) (.bvar 0) r) .default
      let _ := ctxLam
      let congFn := Expr.lam `_s (mkConst ``SepProp) (mkApp2 (mkConst ``sepConj) (.bvar 0) r) .default
      let hCong ← mkCongrArg congFn hL
      let hLift := mkApp3 (mkConst ``sepExists_sepConj_left [uLvl]) dom fn r
      let fnClean := match fn.cleanupAnnotations with
        | .lam nm bTy body bi =>
          Expr.lam nm bTy (mkApp2 (mkConst ``sepConj) body r) bi
        | _ =>
          Expr.lam `x dom (mkApp2 (mkConst ``sepConj) (mkApp fn (.bvar 0)) r) .default
      let exOut := mkApp2 (mkConst ``sepExists [uLvl]) dom fnClean
      let hJoined ← mkEqTrans hCong hLift
      let hCast ← mkExpectedTypeHint hJoined (← mkEq e exOut)
      return some (exOut, hCast)
    if let some (exR, hR) ← hoistSepExistsInExpr? r then
      let dom := exR.getArg! 0
      let fn := exR.getArg! 1
      let uLvl ← getLevel dom
      let congFn := Expr.lam `_s (mkConst ``SepProp) (mkApp2 (mkConst ``sepConj) l (.bvar 0)) .default
      let hCong ← mkCongrArg congFn hR
      let hLift := mkApp3 (mkConst ``sepExists_sepConj_right [uLvl]) dom l fn
      let fnClean := match fn.cleanupAnnotations with
        | .lam nm bTy body bi =>
          Expr.lam nm bTy (mkApp2 (mkConst ``sepConj) l body) bi
        | _ =>
          Expr.lam `x dom (mkApp2 (mkConst ``sepConj) l (mkApp fn (.bvar 0))) .default
      let exOut := mkApp2 (mkConst ``sepExists [uLvl]) dom fnClean
      let hJoined ← mkEqTrans hCong hLift
      let hCast ← mkExpectedTypeHint hJoined (← mkEq e exOut)
      return some (exOut, hCast)
  return none

/-- Sanitize a binder name by stripping macro scopes and falling back to `fallback` when anonymous. -/
def cleanBinderBaseName (nm : Name) (fallback : Name) : Name :=
  let erased := nm.eraseMacroScopes
  if erased.isAnonymous || erased == `_ then fallback else erased

/-- Obtain an unused user-facing binder name in the current `LocalContext`. -/
def freshUserName (base : Name) : MetaM Name := do
  return (← getLCtx).getUnusedName base

/-- Run `act` with `maxRecDepth` raised to at least `65536`. -/
def withInvFrameRecDepth {m : Type → Type} [MonadWithOptions m] {α : Type} (act : m α) : m α :=
  withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) act

/-! ### 2.2 `sym_open_inv` Core Engine -/

/-- If `mvarId` is an `AbiCallOk onExit entry ctx spec` goal, apply `AbiCallOk.of_exact_stack`,
    introduce `rb0` and `hsp`, and simplify ONLY `AbiSpec` projections/combinators via
    `buildAbiSpecSimpCtx` (leaving user `SepProp` invariants folded in both `pre` and `post`). -/
def openAbiCallOkIfNeeded (mvarId : MVarId) : MetaM MVarId :=
  mvarId.withContext do
    let rawTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    let goalTy ← if rawTy.isAppOfArity ``AbiCallOk 5 then
        Pure.pure rawTy
      else
        let w ← withReducible (whnf rawTy)
        Pure.pure (if w.cleanupAnnotations.isAppOfArity ``AbiCallOk 5 then w.cleanupAnnotations else rawTy)
    unless goalTy.isAppOfArity ``AbiCallOk 5 do
      return mvarId
    let onExit := goalTy.getArg! 0
    let entry := goalTy.getArg! 1
    let ctx := goalTy.getArg! 2
    let spec := goalTy.getArg! 3
    let flavor := goalTy.getArg! 4

    let info ← getConstInfo ``AbiCallOk.of_exact_stack
    let us ← mkFreshLevelMVarsFor info
    let c := mkConst ``AbiCallOk.of_exact_stack us
    let (xs, _, concl) ← forallMetaTelescope (info.instantiateTypeLevelParams us)
    xs[0]!.mvarId!.assign onExit
    xs[1]!.mvarId!.assign entry
    xs[2]!.mvarId!.assign ctx
    xs[3]!.mvarId!.assign spec
    xs[4]!.mvarId!.assign flavor
    unless (← isDefEq concl rawTy) do
      throwError "sym_open_inv: failed to apply `AbiCallOk.of_exact_stack` to `{rawTy}`"
    let exactGoal := xs[5]!.mvarId!
    exactGoal.setKind .syntheticOpaque
    mvarId.assign (← instantiateMVars (mkAppN c xs))

    let rbName ← exactGoal.withContext <| freshUserName `rb0
    let (_, g1) ← exactGoal.intro rbName
    let hspName ← g1.withContext <| freshUserName `hsp
    let (_, g2) ← g1.intro hspName

    g2.withContext do
      let g2Ty := (← instantiateMVars (← g2.getType)).cleanupAnnotations
      unless g2Ty.isAppOfArity ``Reaches 4 do
        return g2
      let P0 := g2Ty.getArg! 2
      let post0 := g2Ty.getArg! 3
      let (specForCtx, P0Let, post0Let) ← do
        if spec.isFVar then
          if let some letVal ← spec.fvarId!.getValue? then
            let (pL, _) := expandSingleLetFVar P0 spec.fvarId! letVal
            let (qL, _) := expandSingleLetFVar post0 spec.fvarId! letVal
            Pure.pure (letVal, pL, qL)
          else
            Pure.pure (spec, P0, post0)
        else
          Pure.pure (spec, P0, post0)
      let sCtx ← SymExecImpl.buildAbiSpecSimpCtx specForCtx
      let (P1, hP1Raw) ← SymExecImpl.simpAbiSpecExpr P0Let sCtx
      let (post1, hPost1Raw) ← SymExecImpl.simpAbiSpecExpr post0Let sCtx
      if P1 == P0 && post1 == post0 then
        return g2
      let hP1 ← mkExpectedTypeHint hP1Raw (← mkEq P0 P1)
      let hPost1 ← mkExpectedTypeHint hPost1Raw (← mkEq post0 post1)
      let mClean ← mkFreshExprSyntheticOpaqueMVar (mkApp4 (mkConst ``Reaches) onExit entry P1 post1)
      g2.assign (mkAppN (mkConst ``invFrame_reaches_eq_pre_post)
        #[onExit, entry, P0, P1, post0, post1, hP1, hPost1, mClean])
      return mClean.mvarId!

/-- Collect atomic `Prop` leaves of a nested `And` tree `(prf : ty)` in left-to-right order. -/
partial def collectAndPropLeaves (prf ty : Expr) (acc : Array (Expr × Expr) := #[]) :
    MetaM (Array (Expr × Expr)) := do
  let tyC := (← instantiateMVars ty).cleanupAnnotations
  if tyC.isAppOfArity ``And 2 then
    let a := tyC.getArg! 0
    let b := tyC.getArg! 1
    let acc ← collectAndPropLeaves (mkApp3 (mkConst ``And.left) a b prf) a acc
    collectAndPropLeaves (mkApp3 (mkConst ``And.right) a b prf) b acc
  else
    return acc.push (tyC, prf)

/-- Replace an introduced `fvarId : φ` with atomic `∧`-split hypotheses named from `userNames`
    (starting at `qIdx`) or fresh `hinv` names. -/
def splitIntroducedPureHyp (mvarId : MVarId) (fvarId : FVarId)
    (userNames : Array Name) (qIdx : Nat) : MetaM (MVarId × Nat) :=
  mvarId.withContext do
    let hypTy ← fvarId.getType
    let leaves ← collectAndPropLeaves (mkFVar fvarId) hypTy
    if leaves.size == 1 then
      let (leafTy, _) := leaves[0]!
      if leafTy.isConstOf ``True && qIdx >= userNames.size then
        let g' ← try mvarId.clear fvarId catch _ => Pure.pure mvarId
        return (g', qIdx)
      -- Already introduced with the desired name!
      let nextIdx := if qIdx < userNames.size then qIdx + 1 else qIdx
      return (mvarId, nextIdx)
    let mut curGoal := mvarId
    let mut curIdx := qIdx
    for (leafTy, leafPrf) in leaves do
      if leafTy.isConstOf ``True && curIdx >= userNames.size then
        Pure.pure ()
      else
        let hName ← curGoal.withContext do
          if curIdx < userNames.size && !userNames[curIdx]!.isAnonymous && userNames[curIdx]! != `_ then
            Pure.pure userNames[curIdx]!
          else if curIdx < userNames.size then
            freshUserName `_hinv
          else
            freshUserName `hinv
        if curIdx < userNames.size then
          curIdx := curIdx + 1
        let gAssert ← curGoal.assert hName leafTy leafPrf
        let (_, gIntro) ← gAssert.intro1P
        curGoal := gIntro
    curGoal ← try curGoal.clear fvarId catch _ => Pure.pure curGoal
    return (curGoal, curIdx)

/-- Core implementation of `sym_open_inv`:
    1. Opens `AbiCallOk` via `AbiCallOk.of_exact_stack` if applicable.
    2. Selectively unfolds `invIds` ONLY in the spatial precondition `P`.
    3. Hoists and eliminates every `∃ₛ` binder in `P` (using `binderIds` or clean binder names).
    4. Extracts every `⌜φ⌝` pure atom in `P` and splits `∧` conjuncts into atomic local hypotheses.
    5. Right-associates `P` cleanly. -/
def symOpenInvCore (mvarId0 : MVarId) (invIds : Array Ident) (binderIds : Array Ident) :
    MetaM MVarId :=
  SymExecImpl.withStepperRecDepth do
  let userNames := binderIds.map (·.getId)
  let mut curGoal ← openAbiCallOkIfNeeded mvarId0
  let mut qIdx : Nat := 0

  -- Check goal is `Reaches` or `Entails`
  curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    unless gTy.isAppOfArity ``Reaches 4 || gTy.isAppOfArity ``Entails 2 do
      throwError "sym_open_inv: expected `AbiCallOk`, `Reaches`, or `Entails` goal, got:\n  {gTy}"

  -- Unfold requested invariants in precondition ONLY
  if !invIds.isEmpty then
    curGoal ← curGoal.withContext do
      let (letTargets, constTargets) ← resolveInvTargets invIds
      let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      let P := if gTy.isAppOfArity ``Reaches 4 then gTy.getArg! 2 else gTy.getArg! 0
      let (newP, hEq?) ← unfoldSelectedInSep P letTargets constTargets
      match hEq? with
      | some hEq => rewriteGoalPreEq curGoal newP hEq
      | none => Pure.pure curGoal

  -- Repeatedly hoist and eliminate all `∃ₛ` binders in `P`
  let mut exFuel : Nat := 128
  while exFuel > 0 do
    exFuel := exFuel - 1
    let step? ← curGoal.withContext do
      let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      let isReaches := gTy.isAppOfArity ``Reaches 4
      let P := if isReaches then gTy.getArg! 2 else gTy.getArg! 0
      let some (exExpr, hHoist) ← hoistSepExistsInExpr? P
        | return none
      let dom := exExpr.getArg! 0
      let fn := exExpr.getArg! 1
      let uLvl ← getLevel dom
      let rawBinderNm := match fn.cleanupAnnotations with
        | .lam nm _ _ _ => nm
        | _ => `x
      let gHoisted ← if P == exExpr then
          Pure.pure curGoal
        else
          rewriteGoalPreEq curGoal exExpr hHoist
      gHoisted.withContext do
        let introNm ←
          if qIdx < userNames.size && !userNames[qIdx]!.isAnonymous && userNames[qIdx]! != `_ then
            Pure.pure userNames[qIdx]!
          else
            freshUserName (cleanBinderBaseName rawBinderNm `x)
        let nextQIdx := if qIdx < userNames.size then qIdx + 1 else qIdx
        let ghTy := (← instantiateMVars (← gHoisted.getType)).cleanupAnnotations
        if isReaches then
          let onExit := ghTy.getArg! 0
          let pc := ghTy.getArg! 1
          let post := ghTy.getArg! 3
          let bodyLam := Expr.lam introNm dom ((mkApp fn (.bvar 0)).headBeta) .default
          let forallTy := Expr.forallE introNm dom
            (mkApp4 (mkConst ``Reaches) onExit pc ((mkApp fn (.bvar 0)).headBeta) post) .default
          let _ := bodyLam
          let mForall ← mkFreshExprSyntheticOpaqueMVar forallTy
          gHoisted.assign (mkApp6 (mkConst ``Reaches.exists_left [uLvl])
            dom onExit pc fn post mForall)
          let (_, gAfterIntro) ← mForall.mvarId!.intro1P
          return some (gAfterIntro, nextQIdx)
        else
          let Q := ghTy.getArg! 1
          let forallTy := Expr.forallE introNm dom
            (mkApp2 (mkConst ``Entails) ((mkApp fn (.bvar 0)).headBeta) Q) .default
          let mForall ← mkFreshExprSyntheticOpaqueMVar forallTy
          gHoisted.assign (mkApp4 (mkConst ``sepExists_elim [uLvl])
            dom fn Q mForall)
          let (_, gAfterIntro) ← mForall.mvarId!.intro1P
          return some (gAfterIntro, nextQIdx)
    match step? with
    | some (gNext, nextQ) =>
      curGoal := gNext
      qIdx := nextQ
    | none =>
      break

  -- Repeatedly extract all `⌜φ⌝` pure atoms in `P` and split `∧` conjuncts
  let mut pureFuel : Nat := 128
  while pureFuel > 0 do
    pureFuel := pureFuel - 1
    let step? ← curGoal.withContext do
      let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      let isReaches := gTy.isAppOfArity ``Reaches 4
      let P := if isReaches then gTy.getArg! 2 else gTy.getArg! 0
      let flat ← flattenSepConj P
      let mut foundIdx? : Option (Nat × Expr × Expr) := none
      for i in [0 : flat.atoms.size] do
        let a := flat.atoms[i]!
        let ac := a.cleanupAnnotations
        if ac.isAppOfArity ``Carbon.pure 1 || ac.isAppOfArity ``pure 1 then
          foundIdx? := some (i, a, ac.getArg! 0)
          break
      let some (pIdx, pureAtom, phiExpr) := foundIdx?
        | return none
      let mut remAtoms : Array Expr := Array.mkEmpty (flat.atoms.size - 1)
      for i in [0 : flat.atoms.size] do
        if i != pIdx then
          remAtoms := remAtoms.push flat.atoms[i]!
      let (restExpr, _) := unflattenSepBig remAtoms
      let targetP := mkApp2 (mkConst ``sepConj) pureAtom restExpr
      let hPerm ← do
        if remAtoms.isEmpty && P == pureAtom then
          mkEqSymm (mkApp (mkConst ``sepConj_emp) pureAtom)
        else
          let some prf ← SepTacImpl.proveSepPermEq P targetP
            | throwError "sym_open_inv: internal pure-atom permutation failed on `{P}`"
          Pure.pure prf
      let gPulled ← if P == targetP then
          Pure.pure curGoal
        else
          rewriteGoalPreEq curGoal targetP hPerm
      gPulled.withContext do
        -- Pick initial binder name (used directly when `phiExpr` is atomic; `_hinv_tmp` when splitting `∧`)
        let initHypNm ← if phiExpr.cleanupAnnotations.isAppOfArity ``And 2 then
            freshUserName `_hinv_tmp
          else if qIdx < userNames.size && !userNames[qIdx]!.isAnonymous && userNames[qIdx]! != `_ then
            Pure.pure userNames[qIdx]!
          else if qIdx < userNames.size then
            freshUserName `_hinv
          else
            freshUserName `hinv
        let gpTy := (← instantiateMVars (← gPulled.getType)).cleanupAnnotations
        if isReaches then
          let onExit := gpTy.getArg! 0
          let pc := gpTy.getArg! 1
          let post := gpTy.getArg! 3
          let impTy := Expr.forallE initHypNm phiExpr
            (mkApp4 (mkConst ``Reaches) onExit pc restExpr post) .default
          let mImp ← mkFreshExprSyntheticOpaqueMVar impTy
          gPulled.assign (mkApp6 (mkConst ``Reaches.pure_left)
            onExit pc phiExpr restExpr post mImp)
          let (fid, gIntro) ← mImp.mvarId!.intro1P
          let (gSplit, nextQ) ← splitIntroducedPureHyp gIntro fid userNames qIdx
          return some (gSplit, nextQ)
        else
          let Q := gpTy.getArg! 1
          let impTy := Expr.forallE initHypNm phiExpr
            (mkApp2 (mkConst ``Entails) restExpr Q) .default
          let mImp ← mkFreshExprSyntheticOpaqueMVar impTy
          gPulled.assign (mkApp4 (mkConst ``pure_sepConj_elim_left)
            phiExpr restExpr Q mImp)
          let (fid, gIntro) ← mImp.mvarId!.intro1P
          let (gSplit, nextQ) ← splitIntroducedPureHyp gIntro fid userNames qIdx
          return some (gSplit, nextQ)
    match step? with
    | some (gNext, nextQ) =>
      curGoal := gNext
      qIdx := nextQ
    | none =>
      break

  -- Right-associate the spatial precondition `P` cleanly
  curGoal ← curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    let P := if gTy.isAppOfArity ``Reaches 4 then gTy.getArg! 2 else gTy.getArg! 0
    let flat ← flattenSepConj P
    let (canonP, _) := unflattenSepBig flat.atoms
    if canonP == P then
      return curGoal
    if let some hEq ← SepTacImpl.proveSepPermEq P canonP then
      return (← rewriteGoalPreEq curGoal canonP hEq)
    return curGoal

  return curGoal

/-! ### 2.3 `sym_pack_post` Core Engine -/

/-- Step `RET` if `curGoal` is a `Reaches` goal currently positioned at an `Instr.ret` instruction
    inside `CodeAtomLoaded`. -/
def stepRetInstrIfAtRet (curGoal : MVarId) : MetaM MVarId :=
  curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    if gTy.isAppOfArity ``Reaches 4 then
      let pc0 := gTy.getArg! 1
      let P0 := gTy.getArg! 2
      if let some (plE, atomIdE, curOff, _) ← SymExecImpl.parseAtomPc? pc0 then
        let flat0 ← flattenSepConj P0
        let resolved? ← try
            some <$> SymExecImpl.resolveCodeAtomAndCtx flat0.atoms plE atomIdE none
          catch _ =>
            Pure.pure none
        if let some (atomE, _, _, _, _) := resolved? then
          let w0 := mkApp2 (mkConst ``Arm64.word32OfBytesLE)
            (mkApp (mkConst ``ObjLink.CodeAtom.bytes) atomE) (mkNatLit curOff)
          let wDecode ← match (← SymExecImpl.evalClosedBitVecNat? 32 w0) with
            | some wBv => Pure.pure (mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit wBv.toNat))
            | none => Pure.pure w0
          let decW ← whnf (mkApp (mkConst ``Arm64.decode) wDecode)
          if decW.isAppOfArity ``Option.some 2 &&
             (decW.getArg! 1).cleanupAnnotations.isAppOfArity ``Arm64.Instr.ret 1 then
            return (← SymExecImpl.symStepCore curGoal)
    return curGoal

/-- Transition a `Reaches` goal at function/block exit into an `Entails P (|==> innerRhs)` goal:
    - `AbiCallOk` return shape (`CalleeSavedPreserved`): steps `RET` if needed, applies `Reaches.ret`,
      proves `CalleeSavedPreserved`, and simplifies `AbiSpec` projections via `simpAbiSpecExpr`.
    - Single-exit-PC shape (`fun pc' => ⌜pc' = targetPc⌝ ∗ Q`): steps `RET` if needed, proves
      `pc = targetPc`, and applies `invFrame_reaches_ret_at`.
    - General `post`: steps `RET` if needed and applies `invFrame_reaches_post_here`. -/
def transitionReachesToPostEntails (mvarId0 : MVarId) : MetaM MVarId := do
  let mut curGoal ← SymExecImpl.normGoalRegsInPlace mvarId0 (etaBareFVar := false)
  curGoal ← stepRetInstrIfAtRet curGoal
  curGoal.withContext do
    let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    unless goalTy.isAppOfArity ``Reaches 4 do
      return curGoal
    let onExit := goalTy.getArg! 0
    let pc := goalTy.getArg! 1
    let P := goalTy.getArg! 2
    let post := goalTy.getArg! 3

    -- Case 1: `AbiCallOk` return shape with `CalleeSavedPreserved[For ...]`
    if SymExecImpl.isAbiReturnPost post then
      let flat ← flattenSepConj P
      let (_, rbExpr) ← SymExecImpl.findRegsOwnInAtoms flat.atoms #[]
      let postLam ← withReducible (whnf post)
      let .lam _ _ postBody _ := postLam
        | throwError "sym_pack_post: expected postcondition lambda `fun pc' => ...`, got `{post}`"
      let some (flavorExpr, rb0Expr) := SymExecImpl.extractCalleeSavedTarget? postBody
        | throwError "sym_pack_post: expected `CalleeSavedPreserved[For ...]` in `{post}`"
      let retInfo ← getConstInfo ``Reaches.retFor
      let retUs ← mkFreshLevelMVarsFor retInfo
      let retConst := mkConst ``Reaches.retFor retUs
      let (rxs, _, rConcl) ← forallMetaTelescope (retInfo.instantiateTypeLevelParams retUs)
      rxs[0]!.mvarId!.assign onExit
      rxs[1]!.mvarId!.assign pc
      rxs[3]!.mvarId!.assign flavorExpr
      rxs[4]!.mvarId!.assign rb0Expr
      rxs[5]!.mvarId!.assign rbExpr
      rxs[6]!.mvarId!.assign P
      unless (← isDefEq rConcl goalTy) do
        throwError "sym_pack_post: goal does not match `Reaches.ret` shape:\n  {goalTy}"
      let hpcProp ← instantiateMVars (← rxs[8]!.mvarId!.getType)
      let hpcPrf ← SymExecImpl.closeStepSideProp `hpc hpcProp
      rxs[8]!.mvarId!.assign hpcPrf
      let hcsPrf ← SymExecImpl.proveCalleeSavedPreservedFor flavorExpr rb0Expr rbExpr
      rxs[9]!.mvarId!.assign hcsPrf
      let frameGoal := rxs[10]!.mvarId!
      frameGoal.setKind .syntheticOpaque
      curGoal.assign (← instantiateMVars (mkAppN retConst rxs))
      return (← frameGoal.withContext do
        let fgTy := (← instantiateMVars (← frameGoal.getType)).cleanupAnnotations
        let innerRhs := (fgTy.getArg! 1).cleanupAnnotations.getArg! 0
        let sCtx ← SymExecImpl.buildAbiSpecSimpCtx innerRhs
        let (rhsClean, hRhsEq) ← SymExecImpl.simpAbiSpecExpr innerRhs sCtx
        if rhsClean != innerRhs then
          rewriteEntailsRhsEq frameGoal true rhsClean hRhsEq
        else
          Pure.pure frameGoal)

    -- Case 2: Single-PC postcondition `fun pc' => ⌜pc' = targetPc⌝ ∗ Q` (where `Q` does not depend on `pc'`)
    let postLam ← withReducible (whnf post)
    if let .lam _ _ postBody _ := postLam then
      let pb := postBody.cleanupAnnotations
      if pb.isAppOfArity ``Carbon.sepConj 2 then
        let headAtom := (pb.getArg! 0).cleanupAnnotations
        let restQ := pb.getArg! 1
        if (headAtom.isAppOfArity ``Carbon.pure 1 || headAtom.isAppOfArity ``pure 1) &&
           !restQ.hasLooseBVars then
          let eqCand := (headAtom.getArg! 0).cleanupAnnotations
          if eqCand.isAppOfArity ``Eq 3 && eqCand.getArg! 1 == .bvar 0 &&
             !(eqCand.getArg! 2).hasLooseBVars then
            let targetPc := eqCand.getArg! 2
            let hpcProp ← mkEq pc targetPc
            let hpcPrf ← SymExecImpl.closeStepSideProp `hpc hpcProp
            let mEnt ← mkFreshExprSyntheticOpaqueMVar
              (mkApp2 (mkConst ``Entails) P (mkApp (mkConst ``bupd) restQ))
            curGoal.assign (mkAppN (mkConst ``invFrame_reaches_ret_at)
              #[onExit, pc, targetPc, P, restQ, hpcPrf, mEnt])
            return mEnt.mvarId!

    -- Case 3: General postcondition `post pc`
    let postAtPc := (mkApp post pc).headBeta
    let mEnt ← mkFreshExprSyntheticOpaqueMVar
      (mkApp2 (mkConst ``Entails) P (mkApp (mkConst ``bupd) postAtPc))
    curGoal.assign (mkApp5 (mkConst ``invFrame_reaches_post_here) onExit pc P post mEnt)
    return mEnt.mvarId!

/-- Auto-detect and unfold a single user `SepProp` invariant definition on `rhs` when witnesses
    remain to be supplied and no `∃ₛ` is yet exposed on `rhs`. Prefers atoms not syntactically
    present in `lhsAtoms` so framed auxiliary invariants stay untouched. -/
def tryAutoUnfoldExistentialAtomOnRhs? (lhsAtoms : Array Expr) (rhs : Expr) :
    MetaM (Option (Expr × Expr)) := do
  let flatR ← flattenSepConj rhs
  -- Pass 0: prefer atoms not present verbatim on LHS; Pass 1: any atom
  for pass in [0 : 2] do
    for a in flatR.atoms do
      let inLhs := lhsAtoms.any (fun la => la.cleanupAnnotations == a.cleanupAnnotations)
      if (pass == 0 && !inLhs) || (pass == 1 && inLhs) then
        if SepTacImpl.atomFamily? a == none then
          let ac := a.cleanupAnnotations
          if ac.isFVar then
            if let some letVal ← ac.fvarId!.getValue? then
              if (letVal.find? fun sub => sub.isConstOf ``Carbon.sepExists).isSome then
                let (nextRhs, changed) := expandSingleLetFVar rhs ac.fvarId! letVal
                if changed then
                  let hEq ← mkExpectedTypeHint
                    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) nextRhs)
                    (← mkEq rhs nextRhs)
                  return some (nextRhs, hEq)
          else if let some headNm := ac.getAppFn.constName? then
            if headNm != ``Carbon.emp && headNm != ``Carbon.pure &&
               headNm != ``Carbon.sepConj && headNm != ``Carbon.sepImp &&
               headNm != ``Carbon.sepForall && headNm != ``Carbon.pers &&
               headNm != ``Carbon.bupd then
              let saved ← saveState
              let unf? ← try
                  let res ← Lean.Meta.unfold a headNm
                  Pure.pure (some res.expr)
                catch _ =>
                  restoreState saved
                  Pure.pure none
              if let some aUnf := unf? then
                if (aUnf.find? fun sub => sub.isConstOf ``Carbon.sepExists).isSome then
                  let resFull ← Lean.Meta.unfold rhs headNm
                  let hEq ← resFull.getProof
                  return some (resFull.expr, hEq)
  return none

/-- Recursively split `⊢ A ∧ B` pure subgoals via `And.intro` and try discharging atomic leaves
    via `Eq.refl`, closed `decide`, local `assumption`, or `SepTacImpl.tryCloseSideObligation`. -/
partial def splitAndTryClosePureGoal (g : MVarId) : MetaM (List MVarId) := do
  if ← g.isAssigned then
    return []
  g.withContext do
    let ty := (← instantiateMVars (← g.getType)).cleanupAnnotations
    -- Never split `SepProp` entailment goals here
    if ty.isAppOfArity ``Entails 2 || ty.isAppOfArity ``Reaches 4 then
      return [g]
    if ty.isConstOf ``True then
      g.assign (mkConst ``True.intro)
      return []
    if ty.isAppOfArity ``And 2 then
      let a := ty.getArg! 0
      let b := ty.getArg! 1
      let mA ← mkFreshExprSyntheticOpaqueMVar a
      let mB ← mkFreshExprSyntheticOpaqueMVar b
      g.assign (mkApp4 (mkConst ``And.intro) a b mA mB)
      let gsA ← splitAndTryClosePureGoal mA.mvarId!
      let gsB ← splitAndTryClosePureGoal mB.mvarId!
      return gsA ++ gsB
    if !ty.hasExprMVar then
      if (← SepTacImpl.tryClosePureBasic g) then
        return []
    else
      -- Try `Eq.refl` / `assumption` with mvar unification for witness holes
      if ty.isAppOfArity ``Eq 3 then
        let saved ← saveState
        if ← isDefEq (ty.getArg! 1) (ty.getArg! 2) then
          let eqTy := ty.getArg! 0
          let u ← getLevel eqTy
          let prf := mkApp2 (mkConst ``Eq.refl [u]) eqTy (ty.getArg! 1)
          if ← isTypeCorrect prf then
            g.assign prf
            return []
        restoreState saved
      let lctx ← getLCtx
      for decl in lctx do
        if !decl.isImplementationDetail then
          let saved ← saveState
          if ← isDefEq decl.type ty then
            g.assign (mkFVar decl.fvarId)
            return []
          restoreState saved
    -- Try closed `decide`
    if !ty.hasFVar && !ty.hasMVar then
      let saved ← saveState
      let closed? ← try
          let prf ← mkDecideProof ty
          Pure.pure (some prf)
        catch _ =>
          restoreState saved
          Pure.pure none
      if let some prf := closed? then
        g.assign prf
        return []
    -- Try `SymExecImpl.proveNatSideProp?` (`simp` + `omega`)
    if let some prf ← SymExecImpl.proveNatSideProp? ty then
      g.assign prf
      return []
    return [g]

/-- Core implementation of `sym_pack_post`:
    1. Transitions `Reaches` exit goals to `Entails P (|==> innerRhs)` (or accepts `Entails` directly).
    2. Selectively unfolds `invIds` ONLY on `innerRhs`.
    3. Hoists `∃ₛ` binders out of `sepConj` on `innerRhs` and instantiates `[w1, w2, ...]`.
    4. Runs `sepFrameCore` and splits/discharges pure obligations into minimal `Prop` goals. -/
def symPackPostCore (mvarId0 : MVarId) (invIds : Array Ident) (witnessStxs : Array Term) :
    TacticM (List MVarId) :=
  withInvFrameRecDepth do
  let mut curGoal := mvarId0
  let initTy ← curGoal.withContext do
    Pure.pure (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
  if initTy.isAppOfArity ``Reaches 4 then
    curGoal ← transitionReachesToPostEntails curGoal

  -- Inspect `Entails P (|==> innerRhs)` or `Entails P innerRhs`
  let isBupd ← curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    unless gTy.isAppOfArity ``Entails 2 do
      throwError "sym_pack_post: expected `Reaches` or `Entails` goal, got:\n  {gTy}"
    Pure.pure ((gTy.getArg! 1).cleanupAnnotations.isAppOfArity ``Carbon.bupd 1)

  -- Unfold requested invariants on RHS ONLY
  if !invIds.isEmpty then
    curGoal ← curGoal.withContext do
      let (letTargets, constTargets) ← resolveInvTargets invIds
      let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      let fullRhs := (gTy.getArg! 1).cleanupAnnotations
      let innerRhs := if isBupd then fullRhs.getArg! 0 else fullRhs
      let (newRhs, hEq?) ← unfoldSelectedInSep innerRhs letTargets constTargets
      match hEq? with
      | some hEq => rewriteEntailsRhsEq curGoal isBupd newRhs hEq
      | none => Pure.pure curGoal

  -- Supply existential witnesses `[w1, w2, ...]` in order on RHS
  let mut witnessHoles : Array MVarId := #[]
  for wStx in witnessStxs do
    let (gNext, newHoles) ← curGoal.withContext do
      let mut gWork := curGoal
      let readLhsRhs : MVarId → MetaM (Expr × Expr) := fun g => g.withContext do
        let gTy := (← instantiateMVars (← g.getType)).cleanupAnnotations
        let P := gTy.getArg! 0
        let fullR := (gTy.getArg! 1).cleanupAnnotations
        let innerR := if isBupd then fullR.getArg! 0 else fullR
        return (P, innerR)
      let (P0, rhs0) ← readLhsRhs gWork
      let mut hoisted? ← hoistSepExistsInExpr? rhs0
      if hoisted?.isNone then
        let flatL ← flattenSepConj P0
        if let some (rhsUnf, hUnf) ← tryAutoUnfoldExistentialAtomOnRhs? flatL.atoms rhs0 then
          gWork ← rewriteEntailsRhsEq gWork isBupd rhsUnf hUnf
          let (_, rhs1) ← readLhsRhs gWork
          hoisted? ← hoistSepExistsInExpr? rhs1
      let some (exExpr, hHoist) := hoisted?
        | let (_, curR) ← readLhsRhs gWork
          throwErrorAt wStx "sym_pack_post: no existential `∃ₛ` binder left in postcondition RHS for witness `{wStx}`:\n  RHS: {curR}"
      let (_, rhsCur) ← readLhsRhs gWork
      if rhsCur != exExpr then
        gWork ← rewriteEntailsRhsEq gWork isBupd exExpr hHoist
      setGoals [gWork]
      gWork.withContext do
        let (P, _) ← readLhsRhs gWork
        let dom := exExpr.getArg! 0
        let fn := exExpr.getArg! 1
        let uLvl ← getLevel dom
        let (wExpr, wHoles) ← elabTermWithHoles wStx (some dom) `sym_pack_post
          (allowNaturalHoles := true)
        let instBody0 := (mkApp fn wExpr).headBeta
        if isBupd then
          let mSub ← mkFreshExprSyntheticOpaqueMVar
            (mkApp2 (mkConst ``Entails) P (mkApp (mkConst ``bupd) instBody0))
          gWork.assign (mkApp5 (mkConst ``invFrame_entails_bupd_exists_intro [uLvl])
            dom P fn wExpr mSub)
          let (instClean, hClean?) ← SymExecImpl.reduceCtorRegProjsWithProof instBody0
          let gOut ← match hClean? with
            | some hClean => rewriteEntailsRhsEq mSub.mvarId! true instClean hClean
            | none => Pure.pure mSub.mvarId!
          return (gOut, List.toArray wHoles)
        else
          let mSub ← mkFreshExprSyntheticOpaqueMVar
            (mkApp2 (mkConst ``Entails) P instBody0)
          gWork.assign (mkApp5 (mkConst ``invFrame_entails_plain_exists_intro [uLvl])
            dom P fn wExpr mSub)
          let (instClean, hClean?) ← SymExecImpl.reduceCtorRegProjsWithProof instBody0
          let gOut ← match hClean? with
            | some hClean => rewriteEntailsRhsEq mSub.mvarId! false instClean hClean
            | none => Pure.pure mSub.mvarId!
          return (gOut, List.toArray wHoles)
    curGoal := gNext
    witnessHoles := witnessHoles ++ newHoles

  -- Run `sep_frame` to cancel spatial resources and split pure `⌜...⌝` atoms
  let frameSubgoals ← sepFrameCore curGoal
  let mut openGoals : List MVarId := []
  for sg in frameSubgoals do
    let rem ← splitAndTryClosePureGoal sg
    openGoals := openGoals ++ rem
  for h in witnessHoles do
    if !(← h.isAssigned) && !openGoals.contains h then
      let rem ← splitAndTryClosePureGoal h
      openGoals := openGoals ++ rem
  return openGoals

/-! ### 2.4 `sym_frame_keep` Spatial Partitioning & Opaque `let`-Frame Binding -/

/-- Compiled selector pattern for `sym_frame_keep [...]`. -/
inductive FrameKeepPattern where
  | fvar (fid : FVarId)
  | constHead (nm : Name)
  | subexpr (pat : Expr)
  deriving Inhabited

/-- Elaborate user-supplied `sym_frame_keep` pattern terms into `FrameKeepPattern`s. -/
def compileFrameKeepPatterns (stxs : Array Term) : TacticM (Array FrameKeepPattern) := do
  let lctx ← getLCtx
  let mut out : Array FrameKeepPattern := Array.mkEmpty stxs.size
  for t in stxs do
    if let `($id:ident) := t then
      if let some decl := lctx.findFromUserName? id.getId then
        out := out.push (.fvar decl.fvarId)
      else
        let saved ← saveState
        let cNm? ← try
            some <$> realizeGlobalConstNoOverloadWithInfo id
          catch _ =>
            restoreState saved
            Pure.pure none
        if let some cNm := cNm? then
          out := out.push (.constHead cNm)
        else
          let (patE, _) ← elabTermWithHoles t none `sym_frame_keep (allowNaturalHoles := true)
          out := out.push (.subexpr patE)
    else
      let (patE, _) ← elabTermWithHoles t none `sym_frame_keep (allowNaturalHoles := true)
      out := out.push (.subexpr patE)
  return out

/-- Test whether any subterm of `atom` matches `pat` (without retaining metavariable assignments). -/
partial def exprHasSubtermMatching (atom pat : Expr) : MetaM Bool := do
  let ac := atom.cleanupAnnotations
  let pc := pat.cleanupAnnotations
  if !pc.hasMVar then
    if (ac.find? fun sub => sub.cleanupAnnotations == pc).isSome then
      return true
  let saved ← saveState
  let okHere ← SepTacImpl.matchSubexprControlled pc ac
  restoreState saved
  if okHere then
    return true
  match ac with
  | .app f a =>
    if ← exprHasSubtermMatching f pc then return true
    exprHasSubtermMatching a pc
  | _ => return false

/-- Check whether spatial atom `atom` matches at least one `FrameKeepPattern`. -/
def atomMatchesAnyKeepPattern (atom : Expr) (pats : Array FrameKeepPattern) : MetaM Bool := do
  for p in pats do
    match p with
    | .fvar fid =>
      if (atom.find? fun sub => sub.isFVar && sub.fvarId! == fid).isSome then
        return true
    | .constHead nm =>
      if (atom.find? fun sub => sub.isConstOf nm).isSome then
        return true
    | .subexpr pat =>
      if ← exprHasSubtermMatching atom pat then
        return true
  return false

/-- Core implementation of `sym_frame_keep`:
    Partitions `P`'s spatial atoms into `persAtoms ++ regsAtoms ++ activeAtoms` and `framedAtoms`
    in `O(n log n)` via `SepTacImpl.proveSepPermEntails` (never `ac_rfl`), optionally binding
    `let frameName : SepProp := FrameRest` as an opaque local definition. -/
def symFrameKeepCore (mvarId : MVarId) (patStxs : Array Term) (frameId? : Option Ident) :
    TacticM MVarId :=
  withInvFrameRecDepth do
  mvarId.withContext do
    let pats ← compileFrameKeepPatterns patStxs
    let goalTy := (← instantiateMVars (← mvarId.getType)).cleanupAnnotations
    let isReaches := goalTy.isAppOfArity ``Reaches 4
    let isEntails := goalTy.isAppOfArity ``Entails 2
    unless isReaches || isEntails do
      throwError "sym_frame_keep: expected `Reaches` or `Entails` goal, got:\n  {goalTy}"
    let P := if isReaches then goalTy.getArg! 2 else goalTy.getArg! 0
    let flat ← flattenSepConj P

    let mut persAtoms : Array Expr := #[]
    let mut regsAtoms : Array Expr := #[]
    let mut activeAtoms : Array Expr := #[]
    let mut framedAtoms : Array Expr := #[]

    for a in flat.atoms do
      let ac := a.cleanupAnnotations
      if ac.isAppOfArity ``regsOwn 1 then
        regsAtoms := regsAtoms.push a
      else if (← SymExecImpl.synthSepPersistent? a).isSome &&
              !(ac.isAppOfArity ``Carbon.pure 1 || ac.isAppOfArity ``pure 1) then
        persAtoms := persAtoms.push a
      else if ← atomMatchesAnyKeepPattern a pats then
        activeAtoms := activeAtoms.push a
      else
        framedAtoms := framedAtoms.push a

    let keptPrefix := persAtoms ++ regsAtoms ++ activeAtoms

    match frameId? with
    | none =>
      let allOrdered := keptPrefix ++ framedAtoms
      let (targetPre, _) := unflattenSepBig allOrdered
      if targetPre == P then
        return mvarId
      let some hEnt ← SepTacImpl.proveSepPermEntails P targetPre
        | throwError "sym_frame_keep: spatial permutation failed:\n  from: {P}\n  to:   {targetPre}"
      if isReaches then
        let onExit := goalTy.getArg! 0
        let pc := goalTy.getArg! 1
        let post := goalTy.getArg! 3
        let mNext ← mkFreshExprSyntheticOpaqueMVar
          (mkApp4 (mkConst ``Reaches) onExit pc targetPre post)
        mvarId.assign (mkApp7 (mkConst ``Reaches.mono_pre)
          onExit pc P targetPre post hEnt mNext)
        return mNext.mvarId!
      else
        let Q := goalTy.getArg! 1
        let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) targetPre Q)
        mvarId.assign (mkApp5 (mkConst ``Entails.trans) P targetPre Q hEnt mNext)
        return mNext.mvarId!

    | some frameIdent =>
      let (frameVal, _) := unflattenSepBig framedAtoms
      let gDef ← mvarId.define frameIdent.getId (mkConst ``SepProp) frameVal
      let (frameFVarId, gIntro) ← gDef.intro1P
      gIntro.withContext do
        let giTy := (← instantiateMVars (← gIntro.getType)).cleanupAnnotations
        let Pcur := if isReaches then giTy.getArg! 2 else giTy.getArg! 0
        let frameFVar := mkFVar frameFVarId
        let (letTargetPre, hEnt) ← do
          if framedAtoms.isEmpty && !keptPrefix.isEmpty then
            let (rawActive, _) := unflattenSepBig keptPrefix
            let some hAct ← SepTacImpl.proveSepPermEntails Pcur rawActive
              | throwError "sym_frame_keep: spatial permutation failed on `{Pcur}`"
            let rawWithEmp := mkApp2 (mkConst ``sepConj) rawActive (mkConst ``Carbon.emp)
            let letPre := mkApp2 (mkConst ``sepConj) rawActive frameFVar
            let hAddEmp := mkApp3 (mkConst ``Entails.of_eq) rawActive rawWithEmp
              (← mkEqSymm (mkApp (mkConst ``sepConj_emp) rawActive))
            let hCombined := mkApp5 (mkConst ``Entails.trans) Pcur rawActive rawWithEmp hAct hAddEmp
            let hCast ← mkExpectedTypeHint hCombined (mkApp2 (mkConst ``Entails) Pcur letPre)
            Pure.pure (letPre, hCast)
          else
            let (rawTargetPre, _) := unflattenSepBig (keptPrefix ++ framedAtoms)
            let (letPre, _) := unflattenSepBig (keptPrefix.push frameFVar)
            let some hRaw ← SepTacImpl.proveSepPermEntails Pcur rawTargetPre
              | throwError "sym_frame_keep: spatial permutation failed:\n  from: {Pcur}\n  to:   {rawTargetPre}"
            let hCast ← mkExpectedTypeHint hRaw (mkApp2 (mkConst ``Entails) Pcur letPre)
            Pure.pure (letPre, hCast)
        if isReaches then
          let onExit := giTy.getArg! 0
          let pc := giTy.getArg! 1
          let post := giTy.getArg! 3
          let mNext ← mkFreshExprSyntheticOpaqueMVar
            (mkApp4 (mkConst ``Reaches) onExit pc letTargetPre post)
          gIntro.assign (mkApp7 (mkConst ``Reaches.mono_pre)
            onExit pc Pcur letTargetPre post hEnt mNext)
          return mNext.mvarId!
        else
          let Q := giTy.getArg! 1
          let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) letTargetPre Q)
          gIntro.assign (mkApp5 (mkConst ``Entails.trans) Pcur letTargetPre Q hEnt mNext)
          return mNext.mvarId!

/-! ### 2.5 Loop-Latch Register Generalization (`sym_latch_regs` & `sym_generalize_regs`) -/

/-- Parsed architectural register slot inside `MachineRegs` (`isSimd = false` for `f34[0..33]`,
    `isSimd = true` for `sv32[0..31]`). -/
structure ArchRegSlot where
  isSimd : Bool
  idx : Nat
  canonName : Name
  slotType : Expr
  deriving Inhabited

/-- Parse an architectural register identifier (`x0..x30`, `fp`, `lr`, `sp`, `pstate`/`nzcv`,
    `fpsr`, `v0..v31`, `q0..q31`) into an `ArchRegSlot`. -/
def parseArchRegSlot (id : Ident) : MetaM ArchRegSlot := do
  let s := id.getId.toString
  if s == "sp" then
    return { isSimd := false, idx := 31, canonName := `sp, slotType := SymExecImpl.bv64Type }
  if s == "fp" then
    return { isSimd := false, idx := 29, canonName := `x29, slotType := SymExecImpl.bv64Type }
  if s == "lr" then
    return { isSimd := false, idx := 30, canonName := `x30, slotType := SymExecImpl.bv64Type }
  if s == "pstate" || s == "nzcv" then
    return { isSimd := false, idx := 32, canonName := `pstate, slotType := SymExecImpl.pstateType }
  if s == "fpsr" then
    return { isSimd := false, idx := 33, canonName := `fpsr, slotType := SymExecImpl.bv32Type }
  if s.startsWith "x" then
    if let some n := (s.drop 1).toNat? then
      if n ≤ 30 then
        return {
          isSimd := false
          idx := n
          canonName := Name.mkSimple s!"x{n}"
          slotType := SymExecImpl.bv64Type
        }
  if s.startsWith "v" || s.startsWith "q" then
    if let some n := (s.drop 1).toNat? then
      if n ≤ 31 then
        return {
          isSimd := true
          idx := n
          canonName := Name.mkSimple s!"v{n}"
          slotType := SymExecImpl.bv128Type
        }
  throwErrorAt id "unknown register `{s}`: expected `x0`..`x30`, `sp`, `pstate`, `fpsr`, `v0`..`v31`, or `q0`..`q31`"

/-- Replace the first `regsOwn oldRb` occurrence along the `sepConj` spine of `e` with `regsOwn newRb`,
    returning `some (eReplaced, oldRb)` without touching any expression outside `regsOwn`. -/
partial def replaceFirstRegsOwnInSep? (e newRb : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``regsOwn 1 then
    some (mkApp (mkConst ``regsOwn) newRb, c.getArg! 0)
  else if c.isAppOfArity ``Carbon.sepConj 2 then
    let l := c.getArg! 0
    let r := c.getArg! 1
    match replaceFirstRegsOwnInSep? l newRb with
    | some (l', oldRb) => some (mkApp2 (mkConst ``sepConj) l' r, oldRb)
    | none =>
      match replaceFirstRegsOwnInSep? r newRb with
      | some (r', oldRb) => some (mkApp2 (mkConst ``sepConj) l r', oldRb)
      | none => none
  else
    none

/-- Congruence helper rewriting the first `regsOwn` along the `sepConj` spine using `hRegsEq`. -/
partial def mkRegsSpineEq (cur rbNorm hRegsEq : Expr) : MetaM Expr := do
  let cc := cur.cleanupAnnotations
  if cc.isAppOfArity ``regsOwn 1 then
    return hRegsEq
  if cc.isAppOfArity ``Carbon.sepConj 2 then
    let l := cc.getArg! 0
    let r := cc.getArg! 1
    if (replaceFirstRegsOwnInSep? l rbNorm).isSome then
      let hL ← mkRegsSpineEq l rbNorm hRegsEq
      let fn := Expr.lam `_s (mkConst ``SepProp) (mkApp2 (mkConst ``sepConj) (.bvar 0) r) .default
      return (← mkCongrArg fn hL)
    else
      let hR ← mkRegsSpineEq r rbNorm hRegsEq
      let fn := Expr.lam `_s (mkConst ``SepProp) (mkApp2 (mkConst ``sepConj) l (.bvar 0)) .default
      return (← mkCongrArg fn hR)
  return mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) cur

/-- Ensure `regsOwn rb` in the spatial precondition of a `Reaches` or `Entails` goal is normalized
    in-place to a flat `MachineRegs.mk f34 (SimdRegs.mk sv32)` constructor term. -/
def ensureFlatRegsOwnInGoal (mvarId0 : MVarId) : MetaM MVarId := do
  let g0 ← SymExecImpl.normGoalRegsInPlace mvarId0 (etaBareFVar := true)
  g0.withContext do
    let gTy := (← instantiateMVars (← g0.getType)).cleanupAnnotations
    if gTy.isAppOfArity ``Entails 2 then
      let P := gTy.getArg! 0
      if let some (_, oldRb) := replaceFirstRegsOwnInSep? P P then
        let oc := oldRb.cleanupAnnotations
        if !(oc.isAppOfArity ``MachineRegs.mk 35 &&
             (oc.getArg! 34).cleanupAnnotations.isAppOfArity ``SimdRegs.mk 32) then
          let (rbNorm, hRbEq) ← SymExecImpl.normMachineRegsCore oldRb
          let (newP, _) := (replaceFirstRegsOwnInSep? P rbNorm).getD (P, oldRb)
          let hRegsEq ← mkCongrArg (mkConst ``regsOwn) hRbEq
          let hPEq ← mkRegsSpineEq P rbNorm hRegsEq
          return (← rewriteGoalPreEq g0 newP hPEq)
    return g0

/-- If `e` is `MachineRegs.x30 rb` (or its kernel projection `.proj ``MachineRegs 30 rb`),
    return `some rb`. -/
def extractX30Root? (e : Expr) : Option Expr :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``MachineRegs.x30 1 then
    some (c.getArg! 0).cleanupAnnotations
  else match c with
    | .proj ``MachineRegs 30 base => some base.cleanupAnnotations
    | _ => none

/-- True when `e` is syntactically `oldX30` (accounting for both `MachineRegs.x30 rb` and
    kernel `.proj ``MachineRegs 30 rb` representations). -/
def isSameX30Expr (e oldX30 : Expr) (rbRoot? : Option Expr) : Bool :=
  let ec := e.cleanupAnnotations
  if ec == oldX30 then
    true
  else
    match rbRoot?, extractX30Root? ec with
    | some r1, some r2 => r1 == r2
    | _, _ => false

/-- True when `e` is a `MachineRegs` projection OTHER than `x30` applied directly to `rbRoot`
    (such as `rb0.sp`, `rb0.x0`, `rb0.simd`), which cannot carry `rb0.x30`. -/
def isNonX30MachineRegsProj (e rbRoot : Expr) : Bool :=
  let ec := e.cleanupAnnotations
  match ec with
  | .proj ``MachineRegs idx base =>
    idx != 30 && base.cleanupAnnotations == rbRoot
  | .app fn arg =>
    if arg.cleanupAnnotations == rbRoot then
      match fn.cleanupAnnotations with
      | .const nm _ =>
        nm != ``MachineRegs.x30 &&
          (nm == ``MachineRegs.simd || SymExecImpl.machineRegsProjNames.contains nm)
      | _ => false
    else
      false
  | _ => false

/-- Check whether `oldX30` appears anywhere inside `root` (following local `let`-bound `fvar`s). -/
def exprContainsX30 (root oldX30 : Expr) (rbRoot? : Option Expr) : MetaM Bool := do
  let visited ← IO.mkRef (#[] : Array FVarId)
  let rec go : Nat → Expr → MetaM Bool
    | 0, _ => return false
    | fuel + 1, e => do
      let ec := e.cleanupAnnotations
      if isSameX30Expr ec oldX30 rbRoot? then
        return true
      match ec with
      | .fvar fid =>
        let vis ← visited.get
        if vis.contains fid then return false
        if let some val ← fid.getValue? then
          visited.set (vis.push fid)
          go fuel val
        else
          return false
      | .app f a =>
        if ← go fuel f then return true
        go fuel a
      | .lam _ ty body _ | .forallE _ ty body _ =>
        if ← go fuel ty then return true
        go fuel body
      | .letE _ ty val body _ =>
        if ← go fuel ty then return true
        if ← go fuel val then return true
        go fuel body
      | .proj _ _ base => go fuel base
      | .mdata _ inner => go fuel inner
      | _ => return false
  go 256 root

/-- Check whether `root` mentions `oldX30` directly, or passes `rbRoot` / `oldRb` whole into a
    predicate (ignoring non-`x30` `MachineRegs` projections such as `rb0.sp` or `rb0.x0`, and
    following local `let` bindings such as framed `SepProp` definitions from `sym_frame_keep`). -/
def exprMentionsX30OrWholeRb (root oldX30 : Expr) (rbRoot? : Option Expr) (oldRb : Expr) :
    MetaM Bool := do
  let oldRbC := oldRb.cleanupAnnotations
  let visited ← IO.mkRef (#[] : Array FVarId)
  let rec go : Nat → Expr → MetaM Bool
    | 0, _ => return false
    | fuel + 1, e => do
      let ec := e.cleanupAnnotations
      if isSameX30Expr ec oldX30 rbRoot? then
        return true
      if let some rbRoot := rbRoot? then
        if isNonX30MachineRegsProj ec rbRoot then
          return false
        if ec == rbRoot then
          return true
      if ec == oldRbC then
        return true
      match ec with
      | .fvar fid =>
        let vis ← visited.get
        if vis.contains fid then return false
        if let some val ← fid.getValue? then
          visited.set (vis.push fid)
          go fuel val
        else
          return false
      | .app f a =>
        if ← go fuel f then return true
        go fuel a
      | .lam _ ty body _ | .forallE _ ty body _ =>
        if ← go fuel ty then return true
        go fuel body
      | .letE _ ty val body _ =>
        if ← go fuel ty then return true
        if ← go fuel val then return true
        go fuel body
      | .proj _ _ base => go fuel base
      | .mdata _ inner => go fuel inner
      | _ => return false
  go 256 root

/-- Helper walking a `sepConj` spine of `P`, skipping the first `regsOwn` atom. -/
partial def preOutsideRegsOwnMentionsX30Aux (e oldX30 : Expr) (rbRoot? : Option Expr)
    (oldRb : Expr) (skippedRegs : IO.Ref Bool) : MetaM Bool := do
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``Carbon.sepConj 2 then
    if ← preOutsideRegsOwnMentionsX30Aux (c.getArg! 0) oldX30 rbRoot? oldRb skippedRegs then
      return true
    preOutsideRegsOwnMentionsX30Aux (c.getArg! 1) oldX30 rbRoot? oldRb skippedRegs
  else if c.isAppOfArity ``regsOwn 1 && !(← skippedRegs.get) then
    skippedRegs.set true
    return false
  else
    exprMentionsX30OrWholeRb e oldX30 rbRoot? oldRb

/-- Check whether any spatial atom of `P` outside the first `regsOwn` atom mentions `oldX30`
    (e.g., spilled to stack or inside a framed `let`) or passes `rbRoot`/`oldRb` whole. -/
def preOutsideRegsOwnMentionsX30 (P oldX30 : Expr) (rbRoot? : Option Expr) (oldRb : Expr) :
    MetaM Bool := do
  let skippedRegs ← IO.mkRef false
  preOutsideRegsOwnMentionsX30Aux P oldX30 rbRoot? oldRb skippedRegs

/-- Determine whether dropping/generalizing `x30` (`oldX30`) warrants a lint warning:
    enabled via `carbon.symexec.lintX30`, `oldX30` is referenced in `post`, and `oldX30` (nor whole
    `rb0`/`oldRb`) does not appear anywhere in `P` outside the `regsOwn` atom. -/
def shouldWarnDroppedX30 (P post oldRb oldX30 : Expr) : MetaM Bool := do
  unless (← getOptions).getBool `carbon.symexec.lintX30 true do
    return false
  let oldX30C := oldX30.cleanupAnnotations
  let rbRoot? := extractX30Root? oldX30C
  let postRef ← exprContainsX30 post oldX30C rbRoot?
  if !postRef then
    return false
  let spilled ← preOutsideRegsOwnMentionsX30 P oldX30C rbRoot? oldRb
  return !spilled

/-- Core implementation of `sym_latch_regs [r1, r2, ...] (as [v1, v2, ...])?`:
    Replaces ONLY the specified register fields inside `regsOwn (MachineRegs.mk ...)` with fresh
    universally quantified variables `v_1, ..., v_k` (leaving identical values in other registers
    and in spatial heap assertions untouched). -/
def symLatchRegsCore (mvarId0 : MVarId) (regIds : Array Ident) (varIds? : Option (Array Ident)) :
    MetaM MVarId :=
  SymExecImpl.withStepperRecDepth do
  if regIds.isEmpty then
    throwError "sym_latch_regs: expected at least one register in `[...]`"
  if let some vids := varIds? then
    if vids.size != regIds.size then
      throwError "sym_latch_regs: expected {regIds.size} binder names in `as [...]`, got {vids.size}"

  let g ← ensureFlatRegsOwnInGoal mvarId0
  g.withContext do
    let slots ← regIds.mapM parseArchRegSlot
    -- Reject duplicate slots
    for i in [0 : slots.size] do
      for j in [i + 1 : slots.size] do
        if slots[i]!.isSimd == slots[j]!.isSimd && slots[i]!.idx == slots[j]!.idx then
          throwErrorAt regIds[j]! "sym_latch_regs: duplicate register `{regIds[j]!.getId}`"

    let goalTy := (← instantiateMVars (← g.getType)).cleanupAnnotations
    let isReaches := goalTy.isAppOfArity ``Reaches 4
    let isEntails := goalTy.isAppOfArity ``Entails 2
    unless isReaches || isEntails do
      throwError "sym_latch_regs: expected `Reaches` or `Entails` goal, got:\n  {goalTy}"
    let P := if isReaches then goalTy.getArg! 2 else goalTy.getArg! 0
    let some (_, oldRb) := replaceFirstRegsOwnInSep? P P
      | throwError "sym_latch_regs: no `regsOwn <rb>` found in spatial precondition"
    let (f34, sv32) := SymExecImpl.extractMachineRegsFields oldRb

    if isReaches then
      for k in [0 : slots.size] do
        let sl := slots[k]!
        if !sl.isSimd && sl.idx == 30 then
          let oldX30 := f34[30]!
          if ← shouldWarnDroppedX30 P (goalTy.getArg! 3) oldRb oldX30 then
            Lean.logWarningAt regIds[k]!
              m!"sym_latch_regs: generalizing `x30` ({oldX30}) which is referenced in the `Reaches` postcondition and not spilled in `pre`; omit `x30` from `[...]` or spill it first (silence with `set_option carbon.symexec.lintX30 false`)."

    let mut origVals : Array Expr := Array.mkEmpty slots.size
    let mut introNames : Array Name := Array.mkEmpty slots.size
    let mut declSpecs : Array (Name × (Array Expr → MetaM Expr)) := Array.mkEmpty slots.size
    for k in [0 : slots.size] do
      let sl := slots[k]!
      let origVal := if sl.isSimd then sv32[sl.idx]! else f34[sl.idx]!
      origVals := origVals.push origVal
      let nm ← match varIds? with
        | some vids =>
          let raw := vids[k]!.getId
          if raw.isAnonymous || raw == `_ then
            freshUserName (Name.mkSimple s!"_v_{sl.canonName}")
          else
            Pure.pure raw
        | none => freshUserName (Name.mkSimple s!"v_{sl.canonName}")
      introNames := introNames.push nm
      let ty := sl.slotType
      declSpecs := declSpecs.push (nm, fun _ => Pure.pure ty)

    let genGoalTy ← withLocalDeclsD declSpecs fun xs => do
      let mut f34Pat := f34
      let mut sv32Pat := sv32
      for k in [0 : slots.size] do
        let sl := slots[k]!
        if sl.isSimd then
          sv32Pat := sv32Pat.set! sl.idx xs[k]!
        else
          f34Pat := f34Pat.set! sl.idx xs[k]!
      let rbPat := SymExecImpl.mkMachineRegsMk f34Pat (SymExecImpl.mkSimdRegsMk sv32Pat)
      let (PPat, _) := (replaceFirstRegsOwnInSep? P rbPat).getD (P, oldRb)
      let bodyTy := if isReaches then
        mkApp4 (mkConst ``Reaches) (goalTy.getArg! 0) (goalTy.getArg! 1) PPat (goalTy.getArg! 3)
      else
        mkApp2 (mkConst ``Entails) PPat (goalTy.getArg! 1)
      mkForallFVars xs bodyTy

    let mGen ← mkFreshExprSyntheticOpaqueMVar genGoalTy
    g.assign (mkAppN mGen origVals)
    let mut cur := mGen.mvarId!
    for nm in introNames do
      let (_, next) ← cur.intro nm
      cur := next
    return cur

/-- Core implementation of `sym_generalize_regs rbName keeping [r1, ...] (as [h1, ...])?`:
    Generalizes `regsOwn (MachineRegs.mk ...)` to a fresh `(rbName : MachineRegs)` together with
    equality hypotheses `rbName.ri = <val_i>` for each kept register in `[r1, ...]`. -/
def symGeneralizeRegsCore (mvarId0 : MVarId) (rbIdent : Ident) (keepIds : Array Ident)
    (hypIds? : Option (Array Ident)) : MetaM MVarId :=
  SymExecImpl.withStepperRecDepth do
  if let some hids := hypIds? then
    if hids.size != keepIds.size then
      throwError "sym_generalize_regs: expected {keepIds.size} hypothesis names in `as [...]`, got {hids.size}"

  let g ← ensureFlatRegsOwnInGoal mvarId0
  g.withContext do
    let slots ← keepIds.mapM parseArchRegSlot
    for i in [0 : slots.size] do
      for j in [i + 1 : slots.size] do
        if slots[i]!.isSimd == slots[j]!.isSimd && slots[i]!.idx == slots[j]!.idx then
          throwErrorAt keepIds[j]! "sym_generalize_regs: duplicate register `{keepIds[j]!.getId}`"

    let goalTy := (← instantiateMVars (← g.getType)).cleanupAnnotations
    let isReaches := goalTy.isAppOfArity ``Reaches 4
    let isEntails := goalTy.isAppOfArity ``Entails 2
    unless isReaches || isEntails do
      throwError "sym_generalize_regs: expected `Reaches` or `Entails` goal, got:\n  {goalTy}"
    let P := if isReaches then goalTy.getArg! 2 else goalTy.getArg! 0
    let some (_, oldRb) := replaceFirstRegsOwnInSep? P P
      | throwError "sym_generalize_regs: no `regsOwn <rb>` found in spatial precondition"
    let (f34, sv32) := SymExecImpl.extractMachineRegsFields oldRb
    let canonOldRb := SymExecImpl.mkMachineRegsMk f34 (SymExecImpl.mkSimdRegsMk sv32)

    if isReaches && !(slots.any fun sl => !sl.isSimd && sl.idx == 30) then
      let oldX30 := f34[30]!
      if ← shouldWarnDroppedX30 P (goalTy.getArg! 3) oldRb oldX30 then
        Lean.logWarningAt rbIdent
          m!"sym_generalize_regs: dropping `x30` ({oldX30}) which is referenced in the `Reaches` postcondition and not spilled in `pre`; include `x30` in `keeping [...]` or carry `AbiLoopPreserved` (silence with `set_option carbon.symexec.lintX30 false`)."

    let mut keptVals : Array Expr := Array.mkEmpty slots.size
    let mut reflPrfs : Array Expr := Array.mkEmpty slots.size
    let mut hypNames : Array Name := Array.mkEmpty slots.size
    for k in [0 : slots.size] do
      let sl := slots[k]!
      let val := if sl.isSimd then sv32[sl.idx]! else f34[sl.idx]!
      keptVals := keptVals.push val
      reflPrfs := reflPrfs.push (mkApp2 (mkConst ``Eq.refl [Level.one]) sl.slotType val)
      let hNm ← match hypIds? with
        | some hids =>
          let raw := hids[k]!.getId
          if raw.isAnonymous || raw == `_ then
            freshUserName (Name.mkSimple s!"_h{sl.canonName}")
          else
            Pure.pure raw
        | none => freshUserName (Name.mkSimple s!"h{sl.canonName}")
      hypNames := hypNames.push hNm

    let mkProjOn (sl : ArchRegSlot) (rbExpr : Expr) : Expr :=
      if sl.isSimd then
        mkApp (mkConst SymExecImpl.simdRegsProjNames[sl.idx]!)
          (mkApp (mkConst ``MachineRegs.simd) rbExpr)
      else
        mkApp (mkConst SymExecImpl.machineRegsProjNames[sl.idx]!) rbExpr

    let genGoalTy ← withLocalDeclD rbIdent.getId (mkConst ``MachineRegs) fun rbVar => do
      let (PRb, _) := (replaceFirstRegsOwnInSep? P rbVar).getD (P, oldRb)
      let mut accTy := if isReaches then
        mkApp4 (mkConst ``Reaches) (goalTy.getArg! 0) (goalTy.getArg! 1) PRb (goalTy.getArg! 3)
      else
        mkApp2 (mkConst ``Entails) PRb (goalTy.getArg! 1)
      let mut k := slots.size
      while k > 0 do
        k := k - 1
        let sl := slots[k]!
        let eqProp := mkApp3 (mkConst ``Eq [Level.one]) sl.slotType (mkProjOn sl rbVar) keptVals[k]!
        accTy := Expr.forallE hypNames[k]! eqProp accTy .default
      mkForallFVars #[rbVar] accTy

    let mGen ← mkFreshExprSyntheticOpaqueMVar genGoalTy
    g.assign (mkAppN mGen (#[canonOldRb] ++ reflPrfs))
    let (_, gAfterRb) ← mGen.mvarId!.intro rbIdent.getId
    let mut cur := gAfterRb
    for hNm in hypNames do
      let (_, next) ← cur.intro hNm
      cur := next
    return cur

/-- Core implementation of `sym_bind_regs (rbIdent)?`:
    Normalizes `regsOwn rbExpr` in-place to a flat `MachineRegs.mk` term `canonRb`, introduces a
    local `let rbName : MachineRegs := canonRb` binding, and replaces `regsOwn canonRb` with
    `regsOwn rbName` in `O(1)` via `replaceTargetDefEq` so `sep_frame` / `sep_perm` / `sep_cancel`
    see a 2-node atom while subsequent `sym_step` / `sym_block` unfold `rbName` transparently. -/
def symBindRegsCore (mvarId0 : MVarId) (rbIdent? : Option Ident) : MetaM MVarId :=
  SymExecImpl.withStepperRecDepth do
  let g ← ensureFlatRegsOwnInGoal mvarId0
  g.withContext do
    let goalTy := (← instantiateMVars (← g.getType)).cleanupAnnotations
    let isReaches := goalTy.isAppOfArity ``Reaches 4
    let isEntails := goalTy.isAppOfArity ``Entails 2
    unless isReaches || isEntails do
      throwError "sym_bind_regs: expected `Reaches` or `Entails` goal, got:\n  {goalTy}"
    let P := if isReaches then goalTy.getArg! 2 else goalTy.getArg! 0
    let some (_, oldRb) := replaceFirstRegsOwnInSep? P P
      | throwError "sym_bind_regs: no `regsOwn <rb>` found in spatial precondition"
    let rbName ← match rbIdent? with
      | some id => Pure.pure id.getId
      | none => freshUserName `rb
    let gDef ← g.define rbName (mkConst ``MachineRegs) oldRb
    let (rbFVarId, gIntro) ← gDef.intro1P
    gIntro.withContext do
      let giTy := (← instantiateMVars (← gIntro.getType)).cleanupAnnotations
      let Pcur := if isReaches then giTy.getArg! 2 else giTy.getArg! 0
      let (Pnew, _) := (replaceFirstRegsOwnInSep? Pcur (mkFVar rbFVarId)).getD (Pcur, oldRb)
      let newGoalTy := if isReaches then
        mkApp4 (mkConst ``Reaches) (giTy.getArg! 0) (giTy.getArg! 1) Pnew (giTy.getArg! 3)
      else
        mkApp2 (mkConst ``Entails) Pnew (giTy.getArg! 1)
      gIntro.replaceTargetDefEq newGoalTy

/-! ### 2.5b Basic Update Elimination & Framing (`sym_bupd`) -/

/-- Supported goal shapes for `sym_bupd`: `Reaches`, `P ⊢ ExecAt`, or `P ⊢ |==> Q`. -/
inductive BupdGoalKind where
  | reaches (onExit pc pre post : Expr)
  | execAt (onExit pc pre : Expr)
  | entailsBupd (pre rhs : Expr)

/-- Extract the spatial precondition `pre` from a classified `BupdGoalKind`. -/
def BupdGoalKind.pre : BupdGoalKind → Expr
  | .reaches _ _ pre _ => pre
  | .execAt _ _ pre => pre
  | .entailsBupd pre _ => pre

/-- Classify `goalTy` as `Reaches`, `P ⊢ ExecAt`, or `P ⊢ |==> Q` (unfolding reducible wrappers
    such as `ReachesAt` if needed). -/
def classifyBupdGoal? (goalTy : Expr) : MetaM (Option BupdGoalKind) := do
  let g0 := (← instantiateMVars goalTy).cleanupAnnotations
  let matchDirect (g : Expr) : MetaM (Option BupdGoalKind) := do
    if g.isAppOfArity ``Reaches 4 then
      return some (.reaches (g.getArg! 0) (g.getArg! 1) (g.getArg! 2) (g.getArg! 3))
    if g.isAppOfArity ``Entails 2 then
      let pre := g.getArg! 0
      let rhs0 := (g.getArg! 1).cleanupAnnotations
      if rhs0.isAppOfArity ``ExecAt 2 then
        return some (.execAt (rhs0.getArg! 0) (rhs0.getArg! 1) pre)
      if rhs0.isAppOfArity ``Carbon.bupd 1 then
        return some (.entailsBupd pre (rhs0.getArg! 0))
      let rhsW := (← withReducible (whnf rhs0)).cleanupAnnotations
      if rhsW.isAppOfArity ``ExecAt 2 then
        return some (.execAt (rhsW.getArg! 0) (rhsW.getArg! 1) pre)
      if rhsW.isAppOfArity ``Carbon.bupd 1 then
        return some (.entailsBupd pre (rhsW.getArg! 0))
    return none
  if let some k ← matchDirect g0 then
    return some k
  let gW := (← withReducible (whnf g0)).cleanupAnnotations
  matchDirect gW

/-- Build the updated goal type with precondition `newPre` for a given `BupdGoalKind`. -/
def BupdGoalKind.mkGoalType (kind : BupdGoalKind) (newPre : Expr) : Expr :=
  match kind with
  | .reaches onExit pc _ post => mkApp4 (mkConst ``Reaches) onExit pc newPre post
  | .execAt onExit pc _ => mkApp2 (mkConst ``Entails) newPre (mkApp2 (mkConst ``ExecAt) onExit pc)
  | .entailsBupd _ rhs => mkApp2 (mkConst ``Entails) newPre (mkApp (mkConst ``Carbon.bupd) rhs)

/-- Eliminate `|==> innerX` (either standalone or on the left of `(|==> innerX) ∗ restExpr`) on
    `curGoal` matching `kind`. -/
def applyBupdElimOnGoal (curGoal : MVarId) (kind : BupdGoalKind) (innerX : Expr)
    (restExpr? : Option Expr) : MetaM MVarId :=
  curGoal.withContext do
    match restExpr? with
    | none =>
      let mNext ← mkFreshExprSyntheticOpaqueMVar (kind.mkGoalType innerX)
      match kind with
      | .reaches onExit pc _ post =>
        curGoal.assign (mkApp5 (mkConst ``Reaches.bupd_elim) onExit pc innerX post mNext)
      | .execAt onExit pc _ =>
        curGoal.assign (mkApp4 (mkConst ``ExecAt.bupd_elim) onExit pc innerX mNext)
      | .entailsBupd _ rhs =>
        curGoal.assign (mkApp3 (mkConst ``bupd_bind) innerX rhs mNext)
      return mNext.mvarId!
    | some restExpr =>
      let newPre := mkApp2 (mkConst ``sepConj) innerX restExpr
      let mNext ← mkFreshExprSyntheticOpaqueMVar (kind.mkGoalType newPre)
      match kind with
      | .reaches onExit pc _ post =>
        curGoal.assign (mkApp6 (mkConst ``Reaches.bupd_elim_pre) onExit pc innerX restExpr post mNext)
      | .execAt onExit pc _ =>
        curGoal.assign (mkApp5 (mkConst ``ExecAt.bupd_elim_pre) onExit pc innerX restExpr mNext)
      | .entailsBupd _ rhs =>
        curGoal.assign (mkApp4 (mkConst ``invFrame_entails_bupd_elim_pre) innerX restExpr rhs mNext)
      return mNext.mvarId!

/-- Eliminate `|==> innerA` inside the left payload `((|==> innerA) ∗ remB) ∗ frame` while
    preserving the `(payload ∗ frame)` boundary. -/
def applyBupdInLeftOnGoal (curGoal : MVarId) (kind : BupdGoalKind)
    (innerA remB frame : Expr) : MetaM MVarId :=
  curGoal.withContext do
    let newPre := mkApp2 (mkConst ``sepConj) (mkApp2 (mkConst ``sepConj) innerA remB) frame
    let mNext ← mkFreshExprSyntheticOpaqueMVar (kind.mkGoalType newPre)
    match kind with
    | .reaches onExit pc _ post =>
      curGoal.assign (mkAppN (mkConst ``invFrame_reaches_bupd_in_left)
        #[onExit, pc, innerA, remB, frame, post, mNext])
    | .execAt onExit pc _ =>
      curGoal.assign (mkAppN (mkConst ``invFrame_execAt_bupd_in_left)
        #[onExit, pc, innerA, remB, frame, mNext])
    | .entailsBupd _ rhs =>
      curGoal.assign (mkApp5 (mkConst ``invFrame_entails_bupd_in_left)
        innerA remB frame rhs mNext)
    return mNext.mvarId!

/-- Apply `hupd : aInst ⊢ |==> bInst` via `hpull : preI ⊢ aInst ∗ preFrame`, continuing on
    `bInst ∗ preFrame`. -/
def applyBupdInPreLeftOnGoal (curGoal : MVarId) (kind : BupdGoalKind)
    (preI preFrame aInst bInst hpull hupd : Expr) : MetaM MVarId :=
  curGoal.withContext do
    let newPre := mkApp2 (mkConst ``sepConj) bInst preFrame
    let mCont ← mkFreshExprSyntheticOpaqueMVar (kind.mkGoalType newPre)
    match kind with
    | .reaches onExit pc _ post =>
      curGoal.assign (mkAppN (mkConst ``Reaches.bupd_in_pre_left)
        #[onExit, pc, preI, preFrame, aInst, bInst, post, hpull, hupd, mCont])
    | .execAt onExit pc _ =>
      curGoal.assign (mkAppN (mkConst ``ExecAt.bupd_in_pre_left)
        #[onExit, pc, preI, preFrame, aInst, bInst, hpull, hupd, mCont])
    | .entailsBupd _ rhs =>
      curGoal.assign (mkAppN (mkConst ``invFrame_entails_bupd_in_pre_left)
        #[preI, preFrame, aInst, bInst, rhs, hpull, hupd, mCont])
    return mCont.mvarId!

/-- Record of an unpacked `∃ₛ` binder or `⌜φ⌝` pure hypothesis introduced by `sym_bupd`. -/
structure UnpackedBupdItem where
  /-- Current local-context user name of the introduced hypothesis/variable. -/
  userName : Name
  /-- Clean fallback base name (used when no explicit `as` pattern covers this item). -/
  cleanBase : Name
  /-- `true` for a `⌜φ⌝` pure fact, `false` for an `∃ₛ` binder. -/
  isPure : Bool
  deriving Inhabited

/-- Unpack exposed `∃ₛ` binders, nested `|==>` modalities, and `⌜φ⌝` pure facts ONLY from the
    newly introduced payload `X` (where the precondition is `X ∗ Frame` if `hasFrame`, or `X`
    otherwise), then right-associate the precondition cleanly.
    - When `useTempNames = false`, introduces clean user-facing names and `∧`-splits `⌜φ⌝` facts.
    - When `useTempNames = true`, introduces collision-free temporary names so a caller-supplied
      `as <rcasesPat>` / `as [...]` pattern can rename or destructure them cleanly. -/
def unpackBupdPayload (mvarId0 : MVarId) (hasFrame0 : Bool) (useTempNames : Bool) :
    MetaM (MVarId × Array UnpackedBupdItem) := do
  let mut curGoal := mvarId0
  let mut hasFrame := hasFrame0
  let mut items : Array UnpackedBupdItem := #[]
  let mut fuel : Nat := 128

  while fuel > 0 do
    fuel := fuel - 1
    let step? ← curGoal.withContext do
      let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      let some kind ← classifyBupdGoal? gTy
        | return none
      let isReaches := match kind with | .reaches .. => true | _ => false
      let P := kind.pre.cleanupAnnotations
      let (X, frame?) :=
        if hasFrame && P.isAppOfArity ``Carbon.sepConj 2 then
          (P.getArg! 0, some (P.getArg! 1))
        else
          (P, none)

      -- Step A: Hoist and eliminate `∃ₛ` inside `X` only
      if let some (exExpr, hHoistX) ← hoistSepExistsInExpr? X then
        let dom := exExpr.getArg! 0
        let fn := exExpr.getArg! 1
        let uLvl ← getLevel dom
        let rawBinderNm := match fn.cleanupAnnotations with
          | .lam nm _ _ _ => nm
          | _ => `x
        let cleanBase := cleanBinderBaseName rawBinderNm `x
        let (exFull, hFullEq) ← match frame? with
          | none => Pure.pure (exExpr, hHoistX)
          | some frame =>
            let hLift := mkApp3 (mkConst ``sepExists_sepConj_left [uLvl]) dom fn frame
            let fnWithFrame := match fn.cleanupAnnotations with
              | .lam nm bTy body bi =>
                Expr.lam nm bTy (mkApp2 (mkConst ``sepConj) body frame) bi
              | _ =>
                Expr.lam cleanBase dom (mkApp2 (mkConst ``sepConj) (mkApp fn (.bvar 0)) frame) .default
            let exOut := mkApp2 (mkConst ``sepExists [uLvl]) dom fnWithFrame
            let hJoined ←
              if X == exExpr then
                Pure.pure hLift
              else
                let congFn := Expr.lam `_s (mkConst ``SepProp)
                  (mkApp2 (mkConst ``sepConj) (.bvar 0) frame) .default
                let hCong ← mkCongrArg congFn hHoistX
                mkEqTrans hCong hLift
            let hCast ← mkExpectedTypeHint hJoined (← mkEq P exOut)
            Pure.pure (exOut, hCast)
        let gHoisted ← if P == exFull then Pure.pure curGoal else rewriteGoalPreEq curGoal exFull hFullEq
        return ← gHoisted.withContext do
          let introNm ← freshUserName (if useTempNames then `__sym_bupd_tmp else cleanBase)
          let fnFull := exFull.getArg! 1
          let ghTy := (← instantiateMVars (← gHoisted.getType)).cleanupAnnotations
          if isReaches then
            let onExit := ghTy.getArg! 0
            let pc := ghTy.getArg! 1
            let post := ghTy.getArg! 3
            let forallTy := Expr.forallE introNm dom
              (mkApp4 (mkConst ``Reaches) onExit pc ((mkApp fnFull (.bvar 0)).headBeta) post) .default
            let mForall ← mkFreshExprSyntheticOpaqueMVar forallTy
            gHoisted.assign (mkApp6 (mkConst ``Reaches.exists_left [uLvl])
              dom onExit pc fnFull post mForall)
            let (_, gAfterIntro) ← mForall.mvarId!.intro1P
            return some (gAfterIntro, frame?.isSome, some { userName := introNm, cleanBase, isPure := false })
          else
            let Q := ghTy.getArg! 1
            let forallTy := Expr.forallE introNm dom
              (mkApp2 (mkConst ``Entails) ((mkApp fnFull (.bvar 0)).headBeta) Q) .default
            let mForall ← mkFreshExprSyntheticOpaqueMVar forallTy
            gHoisted.assign (mkApp4 (mkConst ``sepExists_elim [uLvl])
              dom fnFull Q mForall)
            let (_, gAfterIntro) ← mForall.mvarId!.intro1P
            return some (gAfterIntro, frame?.isSome, some { userName := introNm, cleanBase, isPure := false })

      -- Step B: Eliminate any nested `|==> _` atom inside `X`
      let flatX ← flattenSepConj X
      let mut bupdIdx? : Option (Nat × Expr × Expr) := none
      for i in [0 : flatX.atoms.size] do
        let a := flatX.atoms[i]!
        let ac := a.cleanupAnnotations
        if ac.isAppOfArity ``Carbon.bupd 1 then
          bupdIdx? := some (i, a, ac.getArg! 0)
          break
      if let some (bIdx, bAtom, innerA) := bupdIdx? then
        let mut remXAtoms : Array Expr := Array.mkEmpty (flatX.atoms.size - 1)
        for i in [0 : flatX.atoms.size] do
          if i != bIdx then
            remXAtoms := remXAtoms.push flatX.atoms[i]!
        if remXAtoms.isEmpty then
          let gPulled ←
            if X == bAtom then
              Pure.pure curGoal
            else
              let some hXEq ← SepTacImpl.proveSepPermEq X bAtom
                | throwError "sym_bupd: internal nested `|==>` permutation failed on `{X}`"
              match frame? with
              | none => rewriteGoalPreEq curGoal bAtom hXEq
              | some frame =>
                let congFn := Expr.lam `_s (mkConst ``SepProp)
                  (mkApp2 (mkConst ``sepConj) (.bvar 0) frame) .default
                let hPEq ← mkCongrArg congFn hXEq
                rewriteGoalPreEq curGoal (mkApp2 (mkConst ``sepConj) bAtom frame) hPEq
          let gNext ← gPulled.withContext do
            let some k2 ← classifyBupdGoal? (← gPulled.getType)
              | throwError "sym_bupd: internal goal classification lost"
            applyBupdElimOnGoal gPulled k2 innerA frame?
          return some (gNext, frame?.isSome, none)
        else
          let (remXExpr, _) := unflattenSepBig remXAtoms
          let targetX := mkApp2 (mkConst ``sepConj) bAtom remXExpr
          let gPulled ←
            if X == targetX then
              Pure.pure curGoal
            else
              let some hXEq ← SepTacImpl.proveSepPermEq X targetX
                | throwError "sym_bupd: internal nested `|==>` permutation failed on `{X}`"
              match frame? with
              | none => rewriteGoalPreEq curGoal targetX hXEq
              | some frame =>
                let congFn := Expr.lam `_s (mkConst ``SepProp)
                  (mkApp2 (mkConst ``sepConj) (.bvar 0) frame) .default
                let hPEq ← mkCongrArg congFn hXEq
                rewriteGoalPreEq curGoal (mkApp2 (mkConst ``sepConj) targetX frame) hPEq
          let gNext ← gPulled.withContext do
            let some k2 ← classifyBupdGoal? (← gPulled.getType)
              | throwError "sym_bupd: internal goal classification lost"
            match frame? with
            | none => applyBupdElimOnGoal gPulled k2 innerA (some remXExpr)
            | some frame => applyBupdInLeftOnGoal gPulled k2 innerA remXExpr frame
          return some (gNext, frame?.isSome, none)

      -- Step C: Extract any `⌜φ⌝` pure atom inside `X`
      let mut pureIdx? : Option (Nat × Expr × Expr) := none
      for i in [0 : flatX.atoms.size] do
        let a := flatX.atoms[i]!
        let ac := a.cleanupAnnotations
        if ac.isAppOfArity ``Carbon.pure 1 || ac.isAppOfArity ``pure 1 then
          pureIdx? := some (i, a, ac.getArg! 0)
          break
      let some (pIdx, pureAtom, phiExpr) := pureIdx?
        | return none
      let mut remXAtoms : Array Expr := Array.mkEmpty (flatX.atoms.size - 1)
      for i in [0 : flatX.atoms.size] do
        if i != pIdx then
          remXAtoms := remXAtoms.push flatX.atoms[i]!
      let isTruePhi := phiExpr.cleanupAnnotations.isConstOf ``True
      let (targetPre, restAfterPure, nextHasFrame, hPullPre) ←
        if remXAtoms.isEmpty then
          match frame? with
          | none =>
            let tgt := mkApp2 (mkConst ``sepConj) pureAtom (mkConst ``emp)
            let hEq ←
              if X == pureAtom then
                mkEqSymm (mkApp (mkConst ``sepConj_emp) pureAtom)
              else
                let some prf ← SepTacImpl.proveSepPermEq X tgt
                  | throwError "sym_bupd: internal pure-atom permutation failed on `{X}`"
                Pure.pure prf
            Pure.pure (tgt, mkConst ``emp, false, hEq)
          | some frame =>
            let tgt := mkApp2 (mkConst ``sepConj) pureAtom frame
            let hEq ←
              if X == pureAtom then
                Pure.pure (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) P)
              else
                let some hXEq ← SepTacImpl.proveSepPermEq X pureAtom
                  | throwError "sym_bupd: internal pure-atom permutation failed on `{X}`"
                let congFn := Expr.lam `_s (mkConst ``SepProp)
                  (mkApp2 (mkConst ``sepConj) (.bvar 0) frame) .default
                mkCongrArg congFn hXEq
            Pure.pure (tgt, frame, false, hEq)
        else
          let (remXExpr, _) := unflattenSepBig remXAtoms
          let targetX := mkApp2 (mkConst ``sepConj) pureAtom remXExpr
          let hXEq ←
            if X == targetX then
              Pure.pure (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) X)
            else
              let some prf ← SepTacImpl.proveSepPermEq X targetX
                | throwError "sym_bupd: internal pure-atom permutation failed on `{X}`"
              Pure.pure prf
          match frame? with
          | none =>
            Pure.pure (targetX, remXExpr, false, hXEq)
          | some frame =>
            let rest := mkApp2 (mkConst ``sepConj) remXExpr frame
            let tgt := mkApp2 (mkConst ``sepConj) pureAtom rest
            let hAssoc := mkApp3 (mkConst ``sepConj_assoc) pureAtom remXExpr frame
            let hEq ←
              if X == targetX then
                Pure.pure hAssoc
              else
                let congFn := Expr.lam `_s (mkConst ``SepProp)
                  (mkApp2 (mkConst ``sepConj) (.bvar 0) frame) .default
                let hCong ← mkCongrArg congFn hXEq
                mkEqTrans hCong hAssoc
            Pure.pure (tgt, rest, true, hEq)
      let gPulled ←
        if P == targetPre then Pure.pure curGoal else rewriteGoalPreEq curGoal targetPre hPullPre
      return ← gPulled.withContext do
        let gpTy := (← instantiateMVars (← gPulled.getType)).cleanupAnnotations
        if isTruePhi then
          if isReaches then
            let onExit := gpTy.getArg! 0
            let pc := gpTy.getArg! 1
            let post := gpTy.getArg! 3
            let mNext ← mkFreshExprSyntheticOpaqueMVar
              (mkApp4 (mkConst ``Reaches) onExit pc restAfterPure post)
            let lamPrf := Expr.lam `_ phiExpr mNext .default
            gPulled.assign (mkApp6 (mkConst ``Reaches.pure_left)
              onExit pc phiExpr restAfterPure post lamPrf)
            return some (mNext.mvarId!, nextHasFrame, none)
          else
            let Q := gpTy.getArg! 1
            let mNext ← mkFreshExprSyntheticOpaqueMVar (mkApp2 (mkConst ``Entails) restAfterPure Q)
            let lamPrf := Expr.lam `_ phiExpr mNext .default
            gPulled.assign (mkApp4 (mkConst ``pure_sepConj_elim_left)
              phiExpr restAfterPure Q lamPrf)
            return some (mNext.mvarId!, nextHasFrame, none)
        else
          let initHypNm ←
            if useTempNames then
              freshUserName `__sym_bupd_tmp
            else if phiExpr.cleanupAnnotations.isAppOfArity ``And 2 then
              freshUserName `_hbupd_tmp
            else
              freshUserName `hbupd
          if isReaches then
            let onExit := gpTy.getArg! 0
            let pc := gpTy.getArg! 1
            let post := gpTy.getArg! 3
            let impTy := Expr.forallE initHypNm phiExpr
              (mkApp4 (mkConst ``Reaches) onExit pc restAfterPure post) .default
            let mImp ← mkFreshExprSyntheticOpaqueMVar impTy
            gPulled.assign (mkApp6 (mkConst ``Reaches.pure_left)
              onExit pc phiExpr restAfterPure post mImp)
            let (fid, gIntro) ← mImp.mvarId!.intro1P
            if useTempNames then
              return some (gIntro, nextHasFrame, some { userName := initHypNm, cleanBase := `hbupd, isPure := true })
            else
              let (gSplit, _) ← splitIntroducedPureHyp gIntro fid #[] 0
              return some (gSplit, nextHasFrame, none)
          else
            let Q := gpTy.getArg! 1
            let impTy := Expr.forallE initHypNm phiExpr
              (mkApp2 (mkConst ``Entails) restAfterPure Q) .default
            let mImp ← mkFreshExprSyntheticOpaqueMVar impTy
            gPulled.assign (mkApp4 (mkConst ``pure_sepConj_elim_left)
              phiExpr restAfterPure Q mImp)
            let (fid, gIntro) ← mImp.mvarId!.intro1P
            if useTempNames then
              return some (gIntro, nextHasFrame, some { userName := initHypNm, cleanBase := `hbupd, isPure := true })
            else
              let (gSplit, _) ← splitIntroducedPureHyp gIntro fid #[] 0
              return some (gSplit, nextHasFrame, none)

    match step? with
    | some (gNext, nextHasFrame, item?) =>
      curGoal := gNext
      hasFrame := nextHasFrame
      if let some it := item? then
        items := items.push it
      if !nextHasFrame && !hasFrame0 then
        -- Still keep going if `!hasFrame0` (we might have more atoms inside `X`)
        Pure.pure ()
      else if hasFrame0 && !nextHasFrame then
        -- Payload `X` became empty, leaving only `Frame` — stop so we never touch `Frame`!
        break
    | none =>
      break

  -- Right-associate the spatial precondition cleanly (and drop any leftover `emp` unit)
  curGoal ← curGoal.withContext do
    let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    let some kind ← classifyBupdGoal? gTy
      | return curGoal
    let P := kind.pre
    let flat ← flattenSepConj P
    let (canonP, _) := unflattenSepBig flat.atoms
    if canonP == P then
      return curGoal
    if let some hEq ← SepTacImpl.proveSepPermEq P canonP then
      return (← rewriteGoalPreEq curGoal canonP hEq)
    return curGoal

  return (curGoal, items)

/-- Core implementation of bare `sym_bupd`: scans top-level `∗`-atoms of the precondition in a
    `Reaches`, `P ⊢ ExecAt`, or `P ⊢ |==> Q` goal, eliminates ALL `|==> X` atoms, and unpacks
    exposed `∃ₛ` / `⌜φ⌝` atoms from each eliminated `X`. -/
def symBupdBareCore (mvarId0 : MVarId) (useTempNames : Bool) :
    MetaM (MVarId × Array UnpackedBupdItem) :=
  withInvFrameRecDepth do
  let mut curGoal := mvarId0
  let mut allItems : Array UnpackedBupdItem := #[]
  let mut eliminated : Nat := 0
  let mut fuel : Nat := 128

  while fuel > 0 do
    fuel := fuel - 1
    let step? ← curGoal.withContext do
      let gTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      let some kind ← classifyBupdGoal? gTy
        | throwError "sym_bupd: expected `Reaches`, `P ⊢ ExecAt ...`, or `P ⊢ |==> Q` goal, got:\n  {gTy}"
      let P := kind.pre
      let flat ← flattenSepConj P
      let mut found? : Option (Nat × Expr × Expr) := none
      for i in [0 : flat.atoms.size] do
        let a := flat.atoms[i]!
        let ac := a.cleanupAnnotations
        if ac.isAppOfArity ``Carbon.bupd 1 then
          found? := some (i, a, ac.getArg! 0)
          break
      let some (bIdx, bAtom, innerX) := found?
        | return none
      let mut remAtoms : Array Expr := Array.mkEmpty (flat.atoms.size - 1)
      for i in [0 : flat.atoms.size] do
        if i != bIdx then
          remAtoms := remAtoms.push flat.atoms[i]!
      if remAtoms.isEmpty then
        let gPulled ←
          if P == bAtom then
            Pure.pure curGoal
          else
            let some hPerm ← SepTacImpl.proveSepPermEq P bAtom
              | throwError "sym_bupd: internal `|==>` permutation failed on `{P}`"
            rewriteGoalPreEq curGoal bAtom hPerm
        let gElim ← gPulled.withContext do
          let some k2 ← classifyBupdGoal? (← gPulled.getType)
            | throwError "sym_bupd: internal goal classification lost"
          applyBupdElimOnGoal gPulled k2 innerX none
        let (gUnpacked, newItems) ← unpackBupdPayload gElim (hasFrame0 := false) useTempNames
        return some (gUnpacked, newItems)
      else
        let (restExpr, _) := unflattenSepBig remAtoms
        let targetP := mkApp2 (mkConst ``sepConj) bAtom restExpr
        let gPulled ←
          if P == targetP then
            Pure.pure curGoal
          else
            let some hPerm ← SepTacImpl.proveSepPermEq P targetP
              | throwError "sym_bupd: internal `|==>` permutation failed on `{P}`"
            rewriteGoalPreEq curGoal targetP hPerm
        let gElim ← gPulled.withContext do
          let some k2 ← classifyBupdGoal? (← gPulled.getType)
            | throwError "sym_bupd: internal goal classification lost"
          applyBupdElimOnGoal gPulled k2 innerX (some restExpr)
        let (gUnpacked, newItems) ← unpackBupdPayload gElim (hasFrame0 := true) useTempNames
        return some (gUnpacked, newItems)

    match step? with
    | some (gNext, newItems) =>
      curGoal := gNext
      eliminated := eliminated + 1
      allItems := allItems ++ newItems
    | none =>
      break

  if eliminated == 0 then
    throwError "sym_bupd: no `|==> _` atom found in precondition; pass an update lemma via `sym_bupd h`"
  return (curGoal, allItems)

/-- Core implementation of `sym_bupd <lemma>`: applies a frame-preserving basic update lemma
    `∀ xs, A ⊢ |==> B` against the spatial precondition of a `Reaches`, `P ⊢ ExecAt`, or
    `P ⊢ |==> Q` goal, using `pullAtomsToFront` (fast path) with fallback to `sep_frame`
    (`SepTacImpl.sepCancelOrFrameCore`) for sub-slice carving and pure-on-`A` obligations,
    then unpacks exposed `∃ₛ` / `⌜φ⌝` atoms from `B`. -/
def symBupdLemmaCore (mvarId0 : MVarId) (prf : Expr) (useTempNames : Bool) :
    MetaM (MVarId × List MVarId × Array UnpackedBupdItem) :=
  withInvFrameRecDepth do
  mvarId0.withContext do
    let gTy := (← instantiateMVars (← mvarId0.getType)).cleanupAnnotations
    let some kind ← classifyBupdGoal? gTy
      | throwError "sym_bupd: expected `Reaches`, `P ⊢ ExecAt ...`, or `P ⊢ |==> Q` goal, got:\n  {gTy}"
    let prfType ← inferType prf
    let (xs, bis, conclRaw) ← forallMetaTelescopeReducing prfType
    let appliedPrf := mkAppN prf xs
    let concl0 := (← instantiateMVars conclRaw).cleanupAnnotations
    let concl ←
      if concl0.isAppOfArity ``Entails 2 then Pure.pure concl0
      else Pure.pure (← withReducible (whnf concl0)).cleanupAnnotations
    unless concl.isAppOfArity ``Entails 2 do
      throwError "sym_bupd: expected update lemma concluding `A ⊢ |==> B`, got:\n  {concl}"
    let aPat := concl.getArg! 0
    let rhs0 := (concl.getArg! 1).cleanupAnnotations
    let rhsC ←
      if rhs0.isAppOfArity ``Carbon.bupd 1 then Pure.pure rhs0
      else Pure.pure (← withReducible (whnf rhs0)).cleanupAnnotations
    unless rhsC.isAppOfArity ``Carbon.bupd 1 do
      throwError "sym_bupd: expected update lemma concluding `A ⊢ |==> B`, got:\n  {concl}"
    let bPat := rhsC.getArg! 0

    let pre := kind.pre
    -- Match `pre ⊢ aPat ∗ preFrame`: fast path via `pullAtomsToFront`, fallback via `sepCancelOrFrameCore`
    let saved ← saveState
    let fastRes? : Option (Expr × Expr × Array MVarId) ←
      try
        let pull ← pullAtomsToFront pre aPat true
        let preI ← instantiateMVars pre
        let aInst ← instantiateMVars aPat
        let frameI ← instantiateMVars pull.frameExpr
        let eqPrfI ← instantiateMVars pull.eqProof
        let hpull := mkApp3 (mkConst ``Entails.of_eq)
          preI (mkApp2 (mkConst ``sepConj) aInst frameI) eqPrfI
        Pure.pure (some (frameI, hpull, #[]))
      catch _ =>
        restoreState saved
        Pure.pure none

    let (preFrame0, hpull0, frameSideGoals) ← match fastRes? with
      | some res => Pure.pure res
      | none =>
        let preMVar ← mkFreshExprMVar (some (mkConst ``SepProp))
        let pullTy := mkApp2 (mkConst ``Entails) pre (mkApp2 (mkConst ``sepConj) aPat preMVar)
        let mPull ← mkFreshExprSyntheticOpaqueMVar pullTy
        let remGoals ← SepTacImpl.sepCancelOrFrameCore mPull.mvarId! true
        let mut pureSides : Array MVarId := #[]
        let mut frameGoal? : Option MVarId := none
        for rg in remGoals do
          let rgTy ← rg.withContext do instantiateMVars (← rg.getType)
          let rgC := rgTy.cleanupAnnotations
          if rgC.isAppOfArity ``Entails 2 then
            if (rgC.getArg! 1).cleanupAnnotations == preMVar then
              if frameGoal?.isSome then
                throwError "sym_bupd: internal multiple frame residuals while matching `{aPat}`"
              frameGoal? := some rg
            else
              throwError "sym_bupd: could not match update precondition\n  {← instantiateMVars aPat}\nin spatial context\n  {pre}\nresidual obligation:\n  {rgTy}"
          else if ← rg.withContext do isProp rgTy then
            pureSides := pureSides.push rg
          else
            throwError "sym_bupd: could not match update precondition\n  {← instantiateMVars aPat}\nin spatial context\n  {pre}\nresidual obligation:\n  {rgTy}"
        if let some fg := frameGoal? then
          fg.withContext do
            let fgTy := (← instantiateMVars (← fg.getType)).cleanupAnnotations
            let lhsRem := fgTy.getArg! 0
            unless ← isDefEq preMVar lhsRem do
              throwError "sym_bupd: failed to bind frame `{lhsRem}` while matching `{aPat}`"
            fg.assign (mkApp (mkConst ``Entails.rfl) lhsRem)
        else if !(← preMVar.mvarId!.isAssigned) then
          throwError "sym_bupd: could not match update precondition\n  {← instantiateMVars aPat}\nin spatial context\n  {pre}"
        let frameI ← instantiateMVars preMVar
        let hpullI ← instantiateMVars mPull
        Pure.pure (frameI, hpullI, pureSides)

    -- Resolve remaining metavariables from the update lemma's binders
    let mut sideGoals : Array MVarId := frameSideGoals
    for idx in [0 : xs.size] do
      let xMVar := xs[idx]!.mvarId!
      if !(← xMVar.isAssigned) then
        let bi := bis[idx]!
        let xTy ← instantiateMVars (← xMVar.getType)
        if bi.isInstImplicit then
          if let some inst ← synthInstance? xTy then
            xMVar.assign inst
          else
            throwError "sym_bupd: failed to synthesize typeclass instance:\n  {xTy}"
        else if (← isProp xTy) then
          if let some sg ← SepTacImpl.tryCloseSideObligation xMVar then
            sideGoals := sideGoals.push sg
        else
          throwError "sym_bupd: could not infer parameter of type:\n  {xTy}"

    let preI ← instantiateMVars pre
    let preFrame ← instantiateMVars preFrame0
    let aInst ← instantiateMVars aPat
    let bInst ← instantiateMVars bPat
    let hpull ← instantiateMVars hpull0
    let hupd ← instantiateMVars appliedPrf

    let mCont ← applyBupdInPreLeftOnGoal mvarId0 kind preI preFrame aInst bInst hpull hupd
    let (gUnpacked, items) ← unpackBupdPayload mCont (hasFrame0 := true) useTempNames
    return (gUnpacked, sideGoals.toList, items)

/-- Syntactic shape of a top-level `rcasesPatLo` element for clean variable renaming vs `rcases`. -/
inductive SimpleBupdPat where
  | ident (id : Ident)
  | wildcard
  | clear
  | tuple (elems : Array (TSyntax ``Lean.Parser.Tactic.rcasesPatLo))
  | complex
  deriving Inhabited

/-- Classify a `Lean.Parser.Tactic.rcasesPatLo` syntactically (unwrapping trivial 1-alt wrappers
    and outer parentheses). -/
partial def classifyBupdRcasesPat (pat : TSyntax ``Lean.Parser.Tactic.rcasesPatLo) :
    SimpleBupdPat :=
  match pat with
  | `(Lean.Parser.Tactic.rcasesPatLo| $med:rcasesPatMed) =>
    match med with
    | `(Lean.Parser.Tactic.rcasesPatMed| $ps:rcasesPat|*) =>
      let elems := ps.getElems
      if elems.size != 1 then
        .complex
      else
        match elems[0]! with
        | `(rcasesPat| $id:ident) =>
          if id.getId == `rfl then .complex else .ident id
        | `(rcasesPat| _) => .wildcard
        | `(rcasesPat| -) => .clear
        | `(rcasesPat| ⟨$[$ts],*⟩) => .tuple ts
        | `(rcasesPat| ($inner:rcasesPatLo)) => classifyBupdRcasesPat inner
        | _ => .complex
    | _ => .complex
  | _ => .complex

/-- Split all `isPure` items in `items` across their `And` conjuncts into fresh temp hypotheses
    on `g0`, returning the updated goal and expanded `UnpackedBupdItem` array. -/
def expandPureAndBupdItems (g0 : MVarId) (items : Array UnpackedBupdItem) :
    MetaM (MVarId × Array UnpackedBupdItem) := do
  let mut curGoal := g0
  let mut out : Array UnpackedBupdItem := #[]
  for it in items do
    if !it.isPure then
      out := out.push it
    else
      let (gNext, extra) ← curGoal.withContext do
        let some decl := (← getLCtx).findFromUserName? it.userName
          | return (curGoal, #[it])
        let leaves ← collectAndPropLeaves (mkFVar decl.fvarId) decl.type
        if leaves.size ≤ 1 then
          return (curGoal, #[it])
        let mut g := curGoal
        let mut subItems : Array UnpackedBupdItem := #[]
        for (leafTy, leafPrf) in leaves do
          let tmpNm ← g.withContext do freshUserName `__sym_bupd_tmp
          let gAssert ← g.assert tmpNm leafTy leafPrf
          let (_, gIntro) ← gAssert.intro1P
          g := gIntro
          subItems := subItems.push { userName := tmpNm, cleanBase := it.cleanBase, isPure := true }
        g ← try g.clear decl.fvarId catch _ => Pure.pure g
        return (g, subItems)
      curGoal := gNext
      out := out ++ extra
  return (curGoal, out)

/-- Count how many items `expandPureAndBupdItems` would produce on `g0` without modifying `g0`. -/
def countExpandedPureAndItems (g0 : MVarId) (items : Array UnpackedBupdItem) : MetaM Nat :=
  g0.withContext do
    let mut total : Nat := 0
    for it in items do
      if !it.isPure then
        total := total + 1
      else
        match (← getLCtx).findFromUserName? it.userName with
        | none => total := total + 1
        | some decl =>
          let leaves ← collectAndPropLeaves (mkFVar decl.fvarId) decl.type
          total := total + Nat.max 1 leaves.size
    return total

/-- Apply an optional `as [b1, b2, ...]` (bracket) or `as <rcasesPat>` binder pattern to the
    unpacked `UnpackedBupdItem`s on `mainGoal`, returning the resulting main goal list. -/
def applySymBupdBinders (mainGoal : MVarId) (items0 : Array UnpackedBupdItem)
    (bracketIds? : Option (Array Ident))
    (rcasesPat? : Option (TSyntax ``Lean.Parser.Tactic.rcasesPatLo)) :
    TacticM (List MVarId) := do
  -- Bracket syntax `as [x, hx, _]` (matches `sym_open_inv` flat `∧`-split semantics)
  if let some ids := bracketIds? then
    if items0.isEmpty && !ids.isEmpty then
      throwError "sym_bupd: `as [...]` binder list given, but update produced no `∃ₛ` binders or `⌜φ⌝` facts"
    let (gExp, items) ← expandPureAndBupdItems mainGoal items0
    let mut curGoal := gExp
    for k in [0 : items.size] do
      let it := items[k]!
      curGoal ← curGoal.withContext do
        let some decl := (← getLCtx).findFromUserName? it.userName
          | return curGoal
        let targetNm ←
          if k < ids.size then
            let raw := ids[k]!.getId
            if raw.isAnonymous || raw == `_ then
              freshUserName (Name.mkSimple s!"_{it.cleanBase}")
            else
              Pure.pure raw
          else
            freshUserName it.cleanBase
        let gRenamed ← curGoal.rename decl.fvarId targetNm
        if k < ids.size && !ids[k]!.getId.isAnonymous && ids[k]!.getId != `_ then
          gRenamed.withContext do
            Term.addLocalVarInfo ids[k]! (mkFVar decl.fvarId)
        return gRenamed
    return [curGoal]

  -- `rcasesPatLo` syntax `as <pat>`
  let some pat := rcasesPat?
    | return [mainGoal]

  let topClass := classifyBupdRcasesPat pat
  if items0.isEmpty then
    match topClass with
    | .tuple elems =>
      if elems.isEmpty then
        return [mainGoal]
      else
        throwErrorAt pat "sym_bupd: `as` pattern given, but update produced no `∃ₛ` binders or `⌜φ⌝` facts"
    | _ =>
      throwErrorAt pat "sym_bupd: `as` pattern given, but update produced no `∃ₛ` binders or `⌜φ⌝` facts"

  -- Decide whether to pre-split non-last `And` pure hypotheses for flat tuple patterns `⟨x, h1, h2, h3⟩`
  let (gStart, items) ← match topClass with
    | .tuple elems =>
      if items0.size > 1 && elems.size > items0.size then
        let hasNonLastAnd ← mainGoal.withContext do
          let mut found := false
          for k in [0 : items0.size - 1] do
            let it := items0[k]!
            if it.isPure then
              if let some decl := (← getLCtx).findFromUserName? it.userName then
                if decl.type.cleanupAnnotations.isAppOfArity ``And 2 then
                  found := true
                  break
          return found
        if hasNonLastAnd then
          let splitCnt ← countExpandedPureAndItems mainGoal items0
          if splitCnt == elems.size then
            expandPureAndBupdItems mainGoal items0
          else
            Pure.pure (mainGoal, items0)
        else
          Pure.pure (mainGoal, items0)
      else
        Pure.pure (mainGoal, items0)
    | _ => Pure.pure (mainGoal, items0)

  -- Build per-item pattern assignment `Array (Option (TSyntax ``rcasesPatLo))`
  let patAssign : Array (Option (TSyntax ``Lean.Parser.Tactic.rcasesPatLo)) ←
    if items.size == 1 then
      match topClass with
      | .tuple elems =>
        if elems.size == 1 then
          Pure.pure #[some elems[0]!]
        else
          Pure.pure #[some pat]
      | _ => Pure.pure #[some pat]
    else
      match topClass with
      | .tuple elems =>
        let mut arr : Array (Option (TSyntax ``Lean.Parser.Tactic.rcasesPatLo)) := #[]
        for k in [0 : items.size] do
          if k + 1 < items.size then
            arr := arr.push (if k < elems.size then some elems[k]! else none)
          else
            if elems.size > items.size then
              let tail := elems.extract k elems.size
              let tailPat : TSyntax ``Lean.Parser.Tactic.rcasesPatLo ←
                `(Lean.Parser.Tactic.rcasesPatLo| ⟨$[$tail],*⟩)
              arr := arr.push (some tailPat)
            else if k < elems.size then
              arr := arr.push (some elems[k]!)
            else
              arr := arr.push none
        Pure.pure arr
      | _ =>
        let mut arr : Array (Option (TSyntax ``Lean.Parser.Tactic.rcasesPatLo)) := #[some pat]
        for _ in [1 : items.size] do
          arr := arr.push none
        Pure.pure arr

  -- Apply each item's pattern (or clean auto-naming) across all active goals
  let mut activeGoals : List MVarId := [gStart]
  for k in [0 : items.size] do
    let it := items[k]!
    let p? := patAssign[k]!
    let mut nextGoals : Array MVarId := #[]
    for g in activeGoals do
      let decl? ← g.withContext do Pure.pure ((← getLCtx).findFromUserName? it.userName)
      let some decl := decl?
        | nextGoals := nextGoals.push g
          continue
      match p? with
      | none =>
        let gClean ← g.withContext do
          if it.isPure then
            let initNm ←
              if decl.type.cleanupAnnotations.isAppOfArity ``And 2 then
                freshUserName `_hbupd_tmp
              else
                freshUserName it.cleanBase
            let gRen ← g.rename decl.fvarId initNm
            let (gSplit, _) ← splitIntroducedPureHyp gRen decl.fvarId #[] 0
            return gSplit
          else
            let nm ← freshUserName it.cleanBase
            g.rename decl.fvarId nm
        nextGoals := nextGoals.push gClean
      | some pStx =>
        match classifyBupdRcasesPat pStx with
        | .ident id =>
          let gRen ← g.withContext do
            let gR ← g.rename decl.fvarId id.getId
            gR.withContext do
              Term.addLocalVarInfo id (mkFVar decl.fvarId)
            return gR
          nextGoals := nextGoals.push gRen
        | .wildcard =>
          let gRen ← g.withContext do
            let nm ← freshUserName (Name.mkSimple s!"_{it.cleanBase}")
            g.rename decl.fvarId nm
          nextGoals := nextGoals.push gRen
        | .clear =>
          let gClr ← g.tryClear decl.fvarId
          nextGoals := nextGoals.push gClr
        | .tuple _ | .complex =>
          let savedGoals ← getGoals
          setGoals [g]
          let tgtId := mkIdentFrom pStx it.userName
          evalTactic (← `(tactic| rcases $tgtId:ident with $pStx:rcasesPatLo))
          let produced ← getGoals
          setGoals savedGoals
          for pg in produced do
            nextGoals := nextGoals.push pg
    activeGoals := nextGoals.toList

  return activeGoals

end InvFrameImpl

/-! ### 2.6 Interactive Tactic Syntax & Elaborators -/

/-- Invariant name(s) for `sym_open_inv` / `sym_pack_post`: a single `InvName` or `[Inv1, Inv2, ...]`. -/
declare_syntax_cat invOpenTarget
syntax ident : invOpenTarget
syntax "[" ident,* "]" : invOpenTarget

/-- Binder item (`ident` or `_` wildcard) for `sym_open_inv`, `sym_latch_regs`, and `sym_generalize_regs`. -/
declare_syntax_cat invBinderItem
syntax ident : invBinderItem
syntax "_" : invBinderItem

/-- Explicit binder-name list `as ⟨x1, x2, ...⟩` or `as [x1, x2, ...]` for `sym_open_inv`
    (supporting `_` wildcards via `invBinderItem`). -/
declare_syntax_cat invOpenBinders
syntax " as " "⟨" invBinderItem,* "⟩" : invOpenBinders
syntax " as " "[" invBinderItem,* "]" : invOpenBinders

/-- Witness term list `[w1, w2, ...]` for `sym_pack_post`. -/
syntax symPackWitnesses := "[" term,* "]"

/-- Convert an `invBinderItem` (`ident` or `_`) into an `Ident` (`_` becomes `` `_ ``). -/
def invBinderItemToIdent (b : TSyntax `invBinderItem) : Ident :=
  match b with
  | `(invBinderItem| $id:ident) => id
  | _ => mkIdentFrom b `_

/-- Extract `Array Ident` from an optional `invOpenTarget` syntax node. -/
def parseInvOpenTargetIds (stx? : Option (TSyntax `invOpenTarget)) : Elab.Tactic.TacticM (Array Ident) := do
  match stx? with
  | none => return #[]
  | some tgt =>
    match tgt with
    | `(invOpenTarget| $id:ident) => return #[id]
    | `(invOpenTarget| [ $[$ids:ident],* ]) => return ids
    | _ => throwUnsupportedSyntax

/-- Extract `Array Ident` from an optional `invOpenBinders` syntax node. -/
def parseInvOpenBinderIds (stx? : Option (TSyntax `invOpenBinders)) : Elab.Tactic.TacticM (Array Ident) := do
  match stx? with
  | none => return #[]
  | some b =>
    match b with
    | `(invOpenBinders| as ⟨ $[$bs:invBinderItem],* ⟩) => return bs.map invBinderItemToIdent
    | `(invOpenBinders| as [ $[$bs:invBinderItem],* ]) => return bs.map invBinderItemToIdent
    | _ => throwUnsupportedSyntax

/-- Extract `Array Term` from an optional `symPackWitnesses` syntax node. -/
def parseSymPackWitnessTerms (stx? : Option (TSyntax ``symPackWitnesses)) : Elab.Tactic.TacticM (Array Term) := do
  match stx? with
  | none => return #[]
  | some w =>
    match w with
    | `(symPackWitnesses| [ $[$ts:term],* ]) => return ts
    | _ => throwUnsupportedSyntax

/-- Open separation-logic invariants in the precondition (leaving the postcondition folded!):
    - On `AbiCallOk`: first reduces via `AbiCallOk.of_exact_stack` and simplifies `AbiSpec` projections.
    - Selectively unfolds `InvName` or `[Inv1, Inv2]` ONLY in the precondition `P`.
    - Hoists and introduces all `∃ₛ` binders (using `as ⟨...⟩` or binder names from the invariant).
    - Extracts all `⌜φ⌝` pure atoms and splits `∧` into clean atomic hypotheses. -/
syntax (name := symOpenInvTac)
  "sym_open_inv" (ppSpace colGt invOpenTarget)? (invOpenBinders)? : tactic

@[tactic symOpenInvTac]
def evalSymOpenInv : Tactic := fun stx => withRef stx <| withMainContext do
  let (tgt?, bind?) ← match stx with
    | `(tactic| sym_open_inv $[$tgt:invOpenTarget]? $[$b:invOpenBinders]?) => Pure.pure (tgt, b)
    | _ => throwUnsupportedSyntax
  let invIds ← parseInvOpenTargetIds tgt?
  let binderIds ← parseInvOpenBinderIds bind?
  let g ← getMainGoal
  let g' ← InvFrameImpl.symOpenInvCore g invIds binderIds
  replaceMainGoal [g']

/-- `sym_pack_post` steps `RET` (if at `RET`), transitions `Reaches` to spatial postcondition
    entailment, instantiates `∃ₛ` binders, cancels spatial atoms via `sep_frame`, and splits pure
    `⌜ψ⌝` obligations:
    - `sym_pack_post`
    - `sym_pack_post [w1, w2, ...]`
    - `sym_pack_post InvName [w1, w2, ...]`
    - `sym_pack_post unfold [Inv1, Inv2] [w1, w2, ...]`

    **Pitfall (`post` transparency):** `sym_pack_post` inspects the outer `post` lambda via
    `withReducible whnf`. If `post` or an invariant predicate is a `semireducible` `def` (or an
    unexposed cross-module `AbiSpec`), mark `AbiSpec` `def`s `@[expose]` / helper `post` `def`s
    `@[reducible]`, or pass `sym_pack_post unfold [myPost, InvName] [w1, ...]`. -/
syntax (name := symPackPostTac) "sym_pack_post" : tactic

/-- `sym_pack_post [w1, ...]` packs the postcondition at exit and supplies existential witnesses
    `[w1, ...]` (mark custom `post` `def`s `@[expose]` / `@[reducible]` or use `unfold [...]`). -/
syntax (name := symPackPostWitTac)
  "sym_pack_post" ppSpace colGt symPackWitnesses : tactic

/-- `sym_pack_post <Inv> [[w1, ...]]` unfolds `<Inv>` in the RHS postcondition, instantiates `∃ₛ`
    witnesses `[w1, ...]`, and frames spatial resources via `sep_frame`. -/
syntax (name := symPackPostInvTac)
  "sym_pack_post" ppSpace colGt ident (ppSpace colGt symPackWitnesses)? : tactic

/-- `sym_pack_post unfold [<Inv1>, ...] [[w1, ...]]` unfolds multiple definitions `<Inv1>, ...` in
    the RHS postcondition (including `semireducible` `post` or invariant defs), instantiates `∃ₛ`
    witnesses `[w1, ...]`, and frames spatial resources via `sep_frame`. -/
syntax (name := symPackPostUnfoldTac)
  "sym_pack_post" " unfold " invOpenTarget (ppSpace colGt symPackWitnesses)? : tactic

@[tactic symPackPostTac]
def evalSymPackPost : Tactic := fun stx => withRef stx <| withMainContext do
  let g ← getMainGoal
  let gs ← InvFrameImpl.symPackPostCore g #[] #[]
  replaceMainGoal gs

@[tactic symPackPostWitTac]
def evalSymPackPostWit : Tactic := fun stx => withRef stx <| withMainContext do
  let ws ← match stx with
    | `(tactic| sym_pack_post $w:symPackWitnesses) => parseSymPackWitnessTerms (some w)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let gs ← InvFrameImpl.symPackPostCore g #[] ws
  replaceMainGoal gs

@[tactic symPackPostInvTac]
def evalSymPackPostInv : Tactic := fun stx => withRef stx <| withMainContext do
  let (id, ws) ← match stx with
    | `(tactic| sym_pack_post $id:ident $[$w:symPackWitnesses]?) =>
      Pure.pure (id, ← parseSymPackWitnessTerms w)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let gs ← InvFrameImpl.symPackPostCore g #[id] ws
  replaceMainGoal gs

@[tactic symPackPostUnfoldTac]
def evalSymPackPostUnfold : Tactic := fun stx => withRef stx <| withMainContext do
  let (invIds, ws) ← match stx with
    | `(tactic| sym_pack_post unfold $tgt:invOpenTarget $[$w:symPackWitnesses]?) =>
      Pure.pure (← parseInvOpenTargetIds (some tgt), ← parseSymPackWitnessTerms w)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let gs ← InvFrameImpl.symPackPostCore g invIds ws
  replaceMainGoal gs

/-- Partition spatial precondition conjuncts into `ctx ∗ regsOwn rb ∗ active_1 ∗ ... ∗ active_k ∗ FrameRest`
    (matching `[pat1, ...]` in `O(n log n)` via `SepTacImpl.proveSepPermEntails`), optionally binding
    `let frameName : SepProp := FrameRest` via `as frameName`. -/
syntax (name := symFrameKeepTac)
  "sym_frame_keep" (ppSpace colGt "[" term,* "]")? (" as " ident)? : tactic

@[tactic symFrameKeepTac]
def evalSymFrameKeep : Tactic := fun stx => withRef stx <| withMainContext do
  let (pats, frameId?) ← match stx with
    | `(tactic| sym_frame_keep [ $[$ts:term],* ] as $fid:ident) => Pure.pure (ts, some fid)
    | `(tactic| sym_frame_keep [ $[$ts:term],* ]) => Pure.pure (ts, none)
    | `(tactic| sym_frame_keep as $fid:ident) => Pure.pure (#[], some fid)
    | `(tactic| sym_frame_keep) => Pure.pure (#[], none)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← InvFrameImpl.symFrameKeepCore g pats frameId?
  replaceMainGoal [g']

/-- Generalize ONLY the listed mutating loop-carried register slots `[x8, x9, ...]` inside
    `regsOwn (MachineRegs.mk ...)` to fresh variables (with optional names `as [v8, _, ...]`). -/
syntax (name := symLatchRegsTac)
  "sym_latch_regs" ppSpace colGt "[" ident,* "]"
    (" as " "[" invBinderItem,* "]")? : tactic

@[tactic symLatchRegsTac]
def evalSymLatchRegs : Tactic := fun stx => withRef stx <| withMainContext do
  let (regs, vars?) ← match stx with
    | `(tactic| sym_latch_regs [ $[$rs:ident],* ] as [ $[$vs:invBinderItem],* ]) =>
      Pure.pure (rs, some (vs.map invBinderItemToIdent))
    | `(tactic| sym_latch_regs [ $[$rs:ident],* ]) =>
      Pure.pure (rs, none)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← InvFrameImpl.symLatchRegsCore g regs vars?
  replaceMainGoal [g']

/-- Generalize `regsOwn (MachineRegs.mk ...)` at a loop header to a fresh `(rbName : MachineRegs)`
    while introducing equality hypotheses (`hsp`, `hx19`, ...) ONLY for `keeping [sp, x19, ...]`. -/
syntax (name := symGeneralizeRegsTac)
  "sym_generalize_regs" ppSpace colGt ident " keeping " "[" ident,* "]"
    (" as " "[" invBinderItem,* "]")? : tactic

@[tactic symGeneralizeRegsTac]
def evalSymGeneralizeRegs : Tactic := fun stx => withRef stx <| withMainContext do
  let (rbId, keepIds, hypIds?) ← match stx with
    | `(tactic| sym_generalize_regs $rb:ident keeping [ $[$ks:ident],* ] as [ $[$hs:invBinderItem],* ]) =>
      Pure.pure (rb, ks, some (hs.map invBinderItemToIdent))
    | `(tactic| sym_generalize_regs $rb:ident keeping [ $[$ks:ident],* ]) =>
      Pure.pure (rb, ks, none)
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← InvFrameImpl.symGeneralizeRegsCore g rbId keepIds hypIds?
  replaceMainGoal [g']

/-- Normalize `regsOwn rbExpr` into a flat `MachineRegs.mk` term, bind it as a local
    `let rbName : MachineRegs := ...` declaration (defaulting to a fresh `rb`), and replace
    `regsOwn` in the precondition with `regsOwn rbName` in `O(1)`. -/
syntax (name := symBindRegsTac)
  "sym_bind_regs" (ppSpace colGt ident)? : tactic

@[tactic symBindRegsTac]
def evalSymBindRegs : Tactic := fun stx => withRef stx <| withMainContext do
  let rbId? ← match stx with
    | `(tactic| sym_bind_regs $rb:ident) => Pure.pure (some rb)
    | `(tactic| sym_bind_regs) => Pure.pure none
    | _ => throwUnsupportedSyntax
  let g ← getMainGoal
  let g' ← InvFrameImpl.symBindRegsCore g rbId?
  replaceMainGoal [g']

/-- Binder pattern `as <rcasesPat>` or `as [x1, x2, ...]` for `sym_bupd`. -/
declare_syntax_cat symBupdBinders
syntax " as " "[" invBinderItem,* "]" : symBupdBinders
syntax " as " Lean.Parser.Tactic.rcasesPatLo : symBupdBinders

/-- Extract either a bracket binder list (`as [x, ...]`) or an `rcasesPatLo` (`as ⟨x, rfl, ...⟩`)
    from an optional `symBupdBinders` syntax node. -/
def parseSymBupdBinders (stx? : Option (TSyntax `symBupdBinders)) :
    Elab.Tactic.TacticM (Option (Array Ident) × Option (TSyntax ``Lean.Parser.Tactic.rcasesPatLo)) := do
  match stx? with
  | none => return (none, none)
  | some b =>
    match b with
    | `(symBupdBinders| as [ $[$bs:invBinderItem],* ]) =>
      return (some (bs.map invBinderItemToIdent), none)
    | `(symBupdBinders| as $pat:rcasesPatLo) =>
      return (none, some pat)
    | _ => throwUnsupportedSyntax

/-- Eliminate all top-level `|==> X` basic-update atoms in the spatial precondition of a `Reaches`,
    `P ⊢ ExecAt`, or `P ⊢ |==> Q` goal, unpacking any exposed `∃ₛ` / `⌜φ⌝` atoms (with optional
    `as <rcasesPat>` or `as [...]` binder naming). -/
syntax (name := symBupdBareTac)
  "sym_bupd" (symBupdBinders)? : tactic

/-- Apply a frame-preserving basic update lemma `h : ∀ ..., A ⊢ |==> B` (or a sequential list
    `[h1, h2, ...]`) against the spatial precondition of a `Reaches`, `P ⊢ ExecAt`, or
    `P ⊢ |==> Q` goal, unpacking exposed `∃ₛ` / `⌜φ⌝` atoms (with optional `as <rcasesPat>` or
    `as [...]` binder naming) and leaving unresolved pure side obligations as subgoals. -/
syntax (name := symBupdTermTac)
  "sym_bupd" ppSpace colGt term (symBupdBinders)? : tactic

@[tactic symBupdBareTac]
def evalSymBupdBare : Tactic := fun stx => withRef stx <| withMainContext do
  let bind? ← match stx with
    | `(tactic| sym_bupd $[$b:symBupdBinders]?) => Pure.pure b
    | _ => throwUnsupportedSyntax
  let (bracketIds?, rcasesPat?) ← parseSymBupdBinders bind?
  let useTemp := bracketIds?.isSome || rcasesPat?.isSome
  let g ← getMainGoal
  let (gNext, items) ← InvFrameImpl.symBupdBareCore g useTemp
  let finalGoals ← InvFrameImpl.applySymBupdBinders gNext items bracketIds? rcasesPat?
  replaceMainGoal finalGoals

@[tactic symBupdTermTac]
def evalSymBupdTerm : Tactic := fun stx => withRef stx <| withMainContext do
  let (termStx, bind?) ← match stx with
    | `(tactic| sym_bupd $t:term $[$b:symBupdBinders]?) => Pure.pure (t, b)
    | _ => throwUnsupportedSyntax
  let (bracketIds?, rcasesPat?) ← parseSymBupdBinders bind?
  let useTemp := bracketIds?.isSome || rcasesPat?.isSome
  let runOne (curGoal : MVarId) (tStx : Term) :
      TacticM (MVarId × Array MVarId × Array InvFrameImpl.UnpackedBupdItem) := do
    setGoals [curGoal]
    let (prf, holes) ← withMainContext do
      elabTermWithHoles tStx none `sym_bupd (allowNaturalHoles := true)
    -- Allow `_` holes in `tStx` to unify against the spatial precondition during matching.
    for h in holes do
      if !(← h.isAssigned) then
        h.setKind .natural
    let (gNext, sideNext, items) ← InvFrameImpl.symBupdLemmaCore curGoal prf useTemp
    let mut allSides : Array MVarId := sideNext.toArray
    for h in holes do
      if !(← h.isAssigned) then
        let hTy ← h.withContext do instantiateMVars (← h.getType)
        if ← h.withContext do isProp hTy then
          h.setKind .syntheticOpaque
          if let some sg ← SepTacImpl.tryCloseSideObligation h then
            allSides := allSides.push sg
        else
          throwErrorAt tStx "sym_bupd: could not infer hole of type:\n  {hTy}"
    return (gNext, allSides, items)

  let origGoals ← getGoals
  let tailGoals := origGoals.tailD []
  let mut curGoal ← getMainGoal
  let mut allSides : Array MVarId := #[]
  let mut allItems : Array InvFrameImpl.UnpackedBupdItem := #[]

  match termStx with
  | `([ $[$ts:term],* ]) =>
    if ts.isEmpty then
      throwErrorAt termStx "sym_bupd: expected at least one update lemma in `[...]`"
    for t in ts do
      let (gNext, sides, items) ← runOne curGoal t
      curGoal := gNext
      allSides := allSides ++ sides
      allItems := allItems ++ items
  | _ =>
    let (gNext, sides, items) ← runOne curGoal termStx
    curGoal := gNext
    allSides := allSides ++ sides
    allItems := allItems ++ items

  setGoals (curGoal :: tailGoals)
  let mainGoals ← InvFrameImpl.applySymBupdBinders curGoal allItems bracketIds? rcasesPat?
  setGoals (mainGoals ++ allSides.toList ++ tailGoals)

end Carbon

end

/-! ## 3. Self-Contained End-to-End Smoke Tests (`private section`) -/

section InvFrameSmokeTests

namespace Carbon.InvFrameSmoke

open Arm64 Arm64.Obj Arm64.Process ObjLink

private def wordsToBytes (ws : List (BitVec 32)) : List (BitVec 8) :=
  ws.flatMap Arm64.leBytes32

/-- Opaque (non-`@[expose]`) multi-binder existential + pure-fact invariant for testing selective
    precondition opening (`sym_open_inv`) and postcondition packing (`sym_pack_post`). -/
private def WidgetTableInv (hdrPtr : BitVec 64) (logicalLen : Nat) : SepProp :=
  ∃ₛ (ctrlPtr : BitVec 64) (cap : Nat) (elemWord : BitVec 64),
    ⌜0 < cap ∧ logicalLen ≤ cap ∧ cap ≤ 1024⌝ ∗
    ptsToU64 hdrPtr .full ctrlPtr ∗
    ptsToU64 (hdrPtr + 8#64) .full (BitVec.ofNat 64 cap) ∗
    ptsToU64 ctrlPtr .full elemWord

/-- Second opaque invariant to verify `sym_pack_post` leaves framed invariants untouched. -/
private def AuxSlotInv (slotPtr : BitVec 64) : SepProp :=
  ∃ₛ (tag : BitVec 64), ⌜tag ≠ 0#64⌝ ∗ ptsToU64 slotPtr .full tag

/-! ### Smoke Test 1: `sym_open_inv` Leaves Postcondition Folded + `sym_pack_post` Leaves Only Non-Trivial Pure Subgoal -/

private theorem test_open_and_pack_entails_residual_prop
    (hdrPtr auxPtr : BitVec 64) (n : Nat)
    (h_custom : ∀ cap : Nat, n ≤ cap → cap ≤ 1024 → n * 2 ≤ 2048) :
    (AuxSlotInv auxPtr ∗ WidgetTableInv hdrPtr n) ⊢
      |==> (WidgetTableInv hdrPtr n ∗ AuxSlotInv auxPtr ∗ ⌜n * 2 ≤ 2048⌝) := by
  sym_open_inv WidgetTableInv as ⟨ctrlPtr, cap, elemWord, hpos, hle, hmax⟩
  -- Confirm `WidgetTableInv` and `AuxSlotInv` on RHS remained folded and `AuxSlotInv` on LHS stayed intact!
  -- Now pack `WidgetTableInv` with `[ctrlPtr, cap, elemWord]`; `AuxSlotInv` cancels verbatim!
  -- Wait: `omega` closes `n * 2 ≤ 2048` automatically from `hle` and `hmax`; let's also test a custom
  -- uninterpreted predicate `P_extra : Nat → Prop` below to verify residual `Prop` goal output!
  let _ := h_custom cap hle hmax
  sym_pack_post WidgetTableInv [ctrlPtr, cap, elemWord]

private theorem test_open_auto_names_and_residual_opaque_prop
    (P_extra : Nat → Prop) (hdrPtr : BitVec 64) (n : Nat)
    (hextra : ∀ cap : Nat, 0 < cap → n ≤ cap → P_extra n) :
    WidgetTableInv hdrPtr n ⊢ (WidgetTableInv hdrPtr n ∗ ⌜P_extra n⌝) := by
  -- Automatic binder names `ctrlPtr`, `cap`, `elemWord` derived directly from `WidgetTableInv`!
  sym_open_inv WidgetTableInv
  -- Also test witness-only `sym_pack_post [...]` auto-unfolding `WidgetTableInv` on RHS!
  sym_pack_post [ctrlPtr, cap, elemWord]
  -- Exactly ONE clean `Prop` goal `P_extra n` remains!
  exact hextra cap hinv hinv_1

private theorem test_open_multi_and_pack_unfold_multi
    (hdrPtr auxPtr : BitVec 64) (n : Nat) :
    (WidgetTableInv hdrPtr n ∗ AuxSlotInv auxPtr) ⊢
      |==> (AuxSlotInv auxPtr ∗ WidgetTableInv hdrPtr n) := by
  sym_open_inv [WidgetTableInv, AuxSlotInv]
  sym_pack_post unfold [AuxSlotInv, WidgetTableInv] [tag, ctrlPtr, cap, elemWord]

/-! ### Smoke Test 2: End-to-End `AbiCallOk` with `sym_open_inv` + `sym_steps` + `sym_pack_post` -/

private def widgetPeekAtomId : AtomId := { unit := "inv_frame_smoke.o", idx := 1 }

private def widgetPeekAtom : CodeAtom :=
  { id := widgetPeekAtomId
    align := 4
    bytes := wordsToBytes [
      0xf9400008#32, -- 0x00: ldr x8, [x0]
      0xf9400100#32, -- 0x04: ldr x0, [x8]
      0xd65f03c0#32  -- 0x08: ret
    ] }

private def widgetPeekSpec (n : Nat) : AbiSpec where
  stackNeed := 16
  pre := fun rb => WidgetTableInv rb.x0 n
  post := fun rb _ => WidgetTableInv rb.x0 n ∗ ⌜n ≤ 1024⌝

private theorem test_abi_call_ok_open_steps_pack
    (onExit : ProcessOutcome → Prop) (pl : LinkPlacement) (n : Nat) :
    AbiCallOk onExit (pl.atomAddr widgetPeekAtom.id)
      (CodeAtomLoaded widgetPeekAtom pl)
      (widgetPeekSpec n) := by
  sym_open_inv WidgetTableInv as ⟨ctrlPtr, cap, elemWord, hpos, hle, hmax⟩
  sym_steps
  sym_pack_post WidgetTableInv [ctrlPtr, cap, elemWord]

/-! ### Smoke Test 3: `sym_frame_keep [...] as savedFrame` Spatial Partitioning & Opaque `let` Frame -/

private theorem test_sym_frame_keep_as
    (onExit : ProcessOutcome → Prop) (pl : LinkPlacement) (rb0 : MachineRegs)
    (slotA slotB slotC : BitVec 64) (vA vB vC : BitVec 64) :
    Reaches onExit (pl.atomAddr widgetPeekAtom.id)
      (ptsToU64 slotB .full vB ∗
        regsOwn rb0 ∗
        ptsToU64 slotA .full vA ∗
        CodeAtomLoaded widgetPeekAtom pl ∗
        ptsToU64 slotC .full vC)
      (fun pc' => ⌜pc' = pl.atomAddr widgetPeekAtom.id⌝ ∗
        ptsToU64 slotA .full vA ∗ ptsToU64 slotB .full vB ∗ ptsToU64 slotC .full vC) := by
  sym_frame_keep [slotA] as savedFrame
  -- Verify `savedFrame` is a local `let` binding in context and `sym_pack_post` closes at `pc`!
  dsimp only [savedFrame]
  sym_pack_post

/-! ### Smoke Test 4: `sym_latch_regs` Surgical Loop-Carried Register Generalization -/

private theorem test_sym_latch_regs_surgical
    (onExit : ProcessOutcome → Prop) (pc slot : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ (idx acc : BitVec 64),
      Reaches onExit pc
        (regsOwn { rb0 with x8 := idx, x9 := acc } ∗ ptsToU64 slot .full rb0.x8)
        (fun _ => emp)) :
    Reaches onExit pc
      (regsOwn rb0 ∗ ptsToU64 slot .full rb0.x8)
      (fun _ => emp) := by
  -- Generalize `x8` and `x9` inside `regsOwn` WITHOUT clobbering `ptsToU64 slot .full rb0.x8`!
  sym_latch_regs [x8, x9] as [idx, acc]
  exact hloop idx acc

/-! ### Smoke Test 5: `sym_generalize_regs rbLoop keeping [...]` Bank Generalization -/

private theorem test_sym_generalize_regs_keeping
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ rbLoop : MachineRegs,
      rbLoop.sp = rb0.sp - 16#64 →
      rbLoop.x19 = rb0.x19 →
      Reaches onExit pc (regsOwn rbLoop ∗ StackBelow rbLoop.sp 16) (fun _ => emp)) :
    Reaches onExit pc
      (regsOwn { rb0 with sp := rb0.sp - 16#64, x8 := 99#64 } ∗
        StackBelow (rb0.sp - 16#64) 16)
      (fun _ => emp) := by
  sym_generalize_regs rbLoop keeping [sp, x19] as [hsp, hx19]
  rw [← hsp]
  exact hloop rbLoop hsp hx19

/-! ### Smoke Test 6: `sym_bupd` (Bare Elimination, Single/List Lemma Application, `rcasesPat`, & Carving) -/

private theorem test_sym_bupd_bare_reaches_multi_and_unpack
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64)
    (A R : SepProp) (oldP : Prop)
    (B : BitVec 64 → SepProp)
    (hcont : ∀ x : BitVec 64, x ≠ 0#64 → x < 10#64 →
      Reaches onExit pc (B x ∗ A ∗ R ∗ ⌜oldP⌝) (fun _ => emp)) :
    Reaches onExit pc
      ((|==> A) ∗ R ∗ ⌜oldP⌝ ∗
        (|==> (∃ₛ x : BitVec 64, ⌜x ≠ 0#64 ∧ x < 10#64⌝ ∗ B x)))
      (fun _ => emp) := by
  sym_bupd as ⟨x, hne, hlt⟩
  exact Reaches.mono_pre (by sep_perm) (hcont x hne hlt)

private theorem test_sym_bupd_bare_execAt_and_entails
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (A R : SepProp)
    (hexec : (A ∗ R) ⊢ ExecAt onExit pc) :
    ((|==> A) ∗ R) ⊢ ExecAt onExit pc := by
  sym_bupd
  exact hexec

private theorem test_sym_bupd_bare_entails_bupd
    (A B R : SepProp) :
    ((|==> A) ∗ R ∗ (|==> (|==> B))) ⊢ |==> (B ∗ A ∗ R) := by
  sym_bupd
  sep_frame

/-- error: sym_bupd: no `|==> _` atom found in precondition; pass an update lemma via `sym_bupd h` -/
#guard_msgs (substring := true) in
private example (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (A : SepProp) :
    Reaches onExit pc A (fun _ => emp) := by
  sym_bupd

private theorem test_sym_bupd_lemma_reaches_persist_uninit_and_list
    (onExit : ProcessOutcome → Prop) (pc a b : BitVec 64)
    (bs1 bs2 : List (BitVec 8)) (R : SepProp)
    (hcont : Reaches onExit pc
      (ptsTo a .discarded bs1 ∗ ptsToUninit b bs2.length ∗ R) (fun _ => emp)) :
    Reaches onExit pc
      (ptsTo a .full bs1 ∗ R ∗ ptsTo b .full bs2) (fun _ => emp) := by
  sym_bupd [ptsTo_persist a .full bs1, ptsTo_uninit_of_full b bs2]
  exact Reaches.mono_pre (by sep_perm) hcont

private theorem test_sym_bupd_lemma_inferred_args_execAt
    (onExit : ProcessOutcome → Prop) (pc a : BitVec 64) (bs : List (BitVec 8)) (R : SepProp)
    (hcont : (ptsToUninit a bs.length ∗ R) ⊢ ExecAt onExit pc) :
    (R ∗ ptsTo a .full bs) ⊢ ExecAt onExit pc := by
  sym_bupd ptsTo_uninit_of_full
  exact hcont

private theorem test_sym_bupd_ghost_alloc_and_rcases_rfl
    (onExit : ProcessOutcome → Prop) (pc a : BitVec 64) (R : SepProp)
    (P_side : BitVec 64 → Prop)
    (hupd : ∀ p : BitVec 64, p ≠ 0#64 → P_side p →
      ptsToU64 p .full 0#64 ⊢ |==> (∃ₛ y : BitVec 64, ⌜y = p ∧ y ≠ 0#64⌝ ∗ ptsToU64 y .full 1#64))
    (ha : a ≠ 0#64) (hside : ∀ x, x ≠ 0#64 → P_side x)
    (hcont : ∀ (γ1 γ2 : GName),
      Reaches onExit pc
        (ghostExclNat γ1 10 ∗ ghostExclNat γ2 2 ∗ ptsToU64 a .full 1#64 ∗ R)
        (fun _ => emp)) :
    Reaches onExit pc (ptsToU64 a .full 0#64 ∗ R) (fun _ => emp) := by
  sym_bupd [ghostExclNat_alloc 1, ghostExclNat_alloc 2] as ⟨γ1, γ2⟩
  sym_bupd (ghostExclNat_update γ1 _ 10)
  sym_bupd hupd as ⟨y, rfl, _hy⟩
  · exact Reaches.mono_pre (by sep_perm) (hcont γ1 γ2)
  · exact hside a ha

/-- error: sym_bupd: could not match update precondition -/
#guard_msgs (substring := true) in
private example (onExit : ProcessOutcome → Prop) (pc a : BitVec 64) (R : SepProp)
    (hupd : ptsToU64 a .full 0#64 ⊢ |==> ptsToU64 a .full 1#64) :
    Reaches onExit pc R (fun _ => emp) := by
  sym_bupd hupd

/-- error: sym_bupd: expected `Reaches`, `P ⊢ ExecAt ...`, or `P ⊢ |==> Q` goal -/
#guard_msgs (substring := true) in
private example (A B : SepProp) : (|==> A) ⊢ B := by
  sym_bupd

private theorem test_sym_bupd_carving_fallback
    (base : BitVec 64) (bs : List (BitVec 8)) (R : SepProp) (hlen : 16 ≤ bs.length) :
    (ptsTo base .full bs ∗ R) ⊢
      |==> (ptsToUninit (base + 8#64) (bs.drop 8).length ∗ ptsTo base .full (bs.take 8) ∗ R) := by
  sym_bupd (ptsTo_uninit_of_full (base + 8#64) (bs.drop 8))
  sep_frame

private theorem test_sym_bupd_bracket_binders
    (a : BitVec 64) (R : SepProp)
    (hupd : ptsToU64 a .full 0#64 ⊢ |==>
      (∃ₛ v : BitVec 64, ⌜v ≠ 0#64 ∧ v < 8#64⌝ ∗ ptsToU64 a .full v)) :
    (ptsToU64 a .full 0#64 ∗ R) ⊢ |==> (∃ₛ v : BitVec 64, ⌜v < 8#64⌝ ∗ ptsToU64 a .full v ∗ R) := by
  sym_bupd hupd as [v, _hne, hlt]
  refine Entails.trans ?_ (bupd_mono (sepExists_intro _ v))
  sep_frame

/-! ### Smoke Test 7: `carbon.symexec.lintX30` Warning & Zero False-Positive Checks -/

private def OpaqueSavedRb (_rb : MachineRegs) : SepProp := emp

set_option warningAsError false in
/--
warning: sym_generalize_regs: dropping `x30` (rb0.x30) which is referenced in the `Reaches` postcondition and not spilled in `pre`; include `x30` in `keeping [...]` or carry `AbiLoopPreserved` (silence with `set_option carbon.symexec.lintX30 false`).
-/
#guard_msgs in
private theorem test_lint_x30_generalize_warns
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ rbLoop : MachineRegs, rbLoop.sp = rb0.sp →
      Reaches onExit pc (regsOwn rbLoop ∗ StackBelow rb0.sp 16) (fun pc' => ⌜pc' = rb0.x30⌝)) :
    Reaches onExit pc (regsOwn rb0 ∗ StackBelow rb0.sp 16) (fun pc' => ⌜pc' = rb0.x30⌝) := by
  sym_generalize_regs rbLoop keeping [sp] as [hsp]
  exact hloop rbLoop hsp

set_option warningAsError false in
/--
warning: sym_latch_regs: generalizing `x30` (rb0.x30) which is referenced in the `Reaches` postcondition and not spilled in `pre`; omit `x30` from `[...]` or spill it first (silence with `set_option carbon.symexec.lintX30 false`).
-/
#guard_msgs in
private theorem test_lint_x30_latch_warns
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ (v8 v30 : BitVec 64),
      Reaches onExit pc (regsOwn { rb0 with x8 := v8, x30 := v30 } ∗ StackBelow rb0.sp 16)
        (fun pc' => ⌜pc' = rb0.x30⌝)) :
    Reaches onExit pc (regsOwn rb0 ∗ StackBelow rb0.sp 16) (fun pc' => ⌜pc' = rb0.x30⌝) := by
  sym_latch_regs [x8, x30] as [v8, v30]
  exact hloop v8 v30

-- False-positive check 1: `x30` kept in `keeping [...]` -> zero warning
private theorem test_lint_x30_no_warn_when_kept
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ rbLoop : MachineRegs, rbLoop.sp = rb0.sp → rbLoop.x30 = rb0.x30 →
      Reaches onExit pc (regsOwn rbLoop) (fun pc' => ⌜pc' = rb0.x30⌝)) :
    Reaches onExit pc (regsOwn rb0) (fun pc' => ⌜pc' = rb0.x30⌝) := by
  sym_generalize_regs rbLoop keeping [sp, x30] as [hsp, hx30]
  exact hloop rbLoop hsp hx30

-- False-positive check 2: `rb0.x30` spilled to stack -> zero warning
private theorem test_lint_x30_no_warn_when_spilled
    (onExit : ProcessOutcome → Prop) (pc slot : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ rbLoop : MachineRegs, rbLoop.sp = rb0.sp →
      Reaches onExit pc (regsOwn rbLoop ∗ ptsToU64 slot .full rb0.x30) (fun pc' => ⌜pc' = rb0.x30⌝)) :
    Reaches onExit pc (regsOwn rb0 ∗ ptsToU64 slot .full rb0.x30) (fun pc' => ⌜pc' = rb0.x30⌝) := by
  sym_generalize_regs rbLoop keeping [sp] as [hsp]
  exact hloop rbLoop hsp

-- False-positive check 3: `rb0.x30` hidden inside an opaque `let` frame (`sym_frame_keep ... as`) -> zero warning
private theorem test_lint_x30_no_warn_when_spilled_in_let_frame
    (onExit : ProcessOutcome → Prop) (pc slotA slotB : BitVec 64) (vA : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ (saved : SepProp) (rbLoop : MachineRegs), rbLoop.sp = rb0.sp →
      Reaches onExit pc (regsOwn rbLoop ∗ ptsToU64 slotA .full vA ∗ saved) (fun pc' => ⌜pc' = rb0.x30⌝)) :
    Reaches onExit pc
      (regsOwn rb0 ∗ ptsToU64 slotA .full vA ∗ ptsToU64 slotB .full rb0.x30)
      (fun pc' => ⌜pc' = rb0.x30⌝) := by
  sym_frame_keep [slotA] as saved
  sym_generalize_regs rbLoop keeping [sp] as [hsp]
  exact hloop saved rbLoop hsp

-- False-positive check 4: `post` mentions unrelated `rbOther.x30` -> zero warning
private theorem test_lint_x30_no_warn_unrelated_rb_in_post
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (rb0 rbOther : MachineRegs)
    (hloop : ∀ rbLoop : MachineRegs, rbLoop.sp = rb0.sp →
      Reaches onExit pc (regsOwn rbLoop) (fun pc' => ⌜pc' = rbOther.x30⌝)) :
    Reaches onExit pc (regsOwn rb0) (fun pc' => ⌜pc' = rbOther.x30⌝) := by
  sym_generalize_regs rbLoop keeping [sp] as [hsp]
  exact hloop rbLoop hsp

-- False-positive check 5: `rb0` passed whole into opaque user predicate in `pre` -> zero warning
private theorem test_lint_x30_no_warn_whole_rb_in_pre_pred
    (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (rb0 : MachineRegs)
    (hloop : ∀ rbLoop : MachineRegs, rbLoop.sp = rb0.sp →
      Reaches onExit pc (regsOwn rbLoop ∗ OpaqueSavedRb rb0) (fun pc' => ⌜pc' = rb0.x30⌝)) :
    Reaches onExit pc (regsOwn rb0 ∗ OpaqueSavedRb rb0) (fun pc' => ⌜pc' = rb0.x30⌝) := by
  sym_generalize_regs rbLoop keeping [sp] as [hsp]
  exact hloop rbLoop hsp

end Carbon.InvFrameSmoke

end InvFrameSmokeTests
