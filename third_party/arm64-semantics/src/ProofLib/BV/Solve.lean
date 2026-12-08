/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.BitExt
public import ProofLib.BV.KernelSat
public import ProofLib.BV.BvSmt
public meta import Lean
public meta import ProofLib.BV.BitExt
public meta import ProofLib.BV.KernelSat
public meta import ProofLib.BV.BvSmt

/-!
# Tiered Kernel `BitVec` Solver (`ProofLib.BV.Solve`)

- **Layer / Role**: Untrusted bitvector proof automation (`ProofLib:Proof`, zero extra axioms).
- **Purpose**: Exports `bv_norm`, `bv_arith`, `bv_solve_fast`, and the tiered kernel solver `bv_solve`:
  - **Tier 0**: closed ground (`rfl` / `decide +kernel`).
  - **Tier 1**: domain normalization (`bv_norm` with `@[bv_norm]` + concrete-mask simprocs).
  - **Tier 2**: width-independent bitwise extensionality (`bv_bits`).
  - **Tier 3**: modular arithmetic & E-graph (`grind` / `bv_omega`).
  - **Tier 4**: hybrid pipeline (`bv_norm` + `bv_disjoint_or` + `bv_arith` / `bv_normalize` / `grind` / `bv_bits`).
  - **Tier 5**: direct proof-term AIG + trimmed-LRAT kernel check (`bv_kernel`).
  - **Tier 6**: proof-producing custom `QF_UFBVLIA` solver + zero-TCB hybrid Lean importer
    (`bv_smt`, enabled by default; toggle with `proofLib.bv.useSmt`).
-/

set_option autoImplicit false

public meta section

namespace Carbon.BV

open Lean Meta Elab Tactic

/-- When `true`, `bv_solve` logs which tier closed the goal and its elapsed wall time. -/
register_option proofLib.bv.trace : Bool := {
  defValue := false
  descr := "Log which tier of `bv_solve` closed each goal and elapsed wall time in milliseconds."
}

/-- When `true`, `bv_solve` falls back to Tier 5 (`bv_kernel`, direct proof-term AIG + trimmed LRAT)
    if Tiers 0–4 do not close the goal. -/
register_option proofLib.bv.useKernelSat : Bool := {
  defValue := true
  descr := "Enable Tier 5 (`bv_kernel` direct proof-term AIG + trimmed LRAT) fallback in `bv_solve`."
}

/-- When `true`, `bv_solve` falls back to Tier 6 (`bv_smt`, custom proof-producing `QF_UFBVLIA`
    solver + zero-TCB Lean proof importer) if Tiers 0–5 do not close the goal. -/
register_option proofLib.bv.useSmt : Bool := {
  defValue := true
  descr := "Enable Tier 6 (`bv_smt` proof-producing BV+LIA+EUF SMT solver + zero-TCB Lean importer) fallback in `bv_solve`."
}

/-! ## 1. `bv_norm` Tactic -/

/-- Normalize `BitVec` width casts, AArch64 `AddWithCarry` flags, Hacker's Delight identities,
    widening multiplies, and concrete power-of-two masks across target and hypotheses. -/
def bvNormCore : TacticM Unit := do
  evalTactic (← `(tactic| try simp only [bv_norm] at *))

elab "bv_norm" : tactic => bvNormCore

/-! ## 2. Power-of-Two & Product Bound Saturation for `bv_arith` -/

/-- Collect non-literal exponent expressions `e` appearing in `2 ^ e` inside `expr`. -/
private partial def collectPow2Exps (expr : Expr) : MetaM (Array Expr) := do
  let rec visit (cur : Expr) (acc : Array Expr) : MetaM (Array Expr) := do
    let mut out := acc
    if !cur.hasLooseBVars then
      if cur.isAppOfArity ``HPow.hPow 6 then
        let base := cur.getArg! 4
        let exp := cur.getArg! 5
        if (← getNatValue? base) == some 2 then
          if (← getNatValue? exp).isNone then
            if !out.any (· == exp) then
              out := out.push exp
    match cur with
    | .app f x =>
      out ← visit f out
      visit x out
    | .lam _ d b _ =>
      out ← visit d out
      visit b out
    | .forallE _ d b _ =>
      out ← visit d out
      visit b out
    | .letE _ t v b _ =>
      out ← visit t out
      out ← visit v out
      visit b out
    | .mdata _ inner => visit inner out
    | .proj _ _ inner => visit inner out
    | _ => return out
  visit expr #[]

/-- Collect non-literal product pairs `(a, b)` appearing in `a * b : Nat` inside `expr`. -/
private partial def collectNatMuls (expr : Expr) : MetaM (Array (Expr × Expr)) := do
  let rec visit (cur : Expr) (acc : Array (Expr × Expr)) : MetaM (Array (Expr × Expr)) := do
    let mut out := acc
    if !cur.hasLooseBVars then
      if cur.isAppOfArity ``HMul.hMul 6 then
        let a := cur.getArg! 4
        let b := cur.getArg! 5
        let ty ← whnf (← inferType cur)
        if ty.isConstOf ``Nat then
          if (← getNatValue? a).isNone && (← getNatValue? b).isNone then
            if !out.any (fun (a', b') => a == a' && b == b') then
              out := out.push (a, b)
    match cur with
    | .app f x =>
      out ← visit f out
      visit x out
    | .lam _ d b _ =>
      out ← visit d out
      visit b out
    | .forallE _ d b _ =>
      out ← visit d out
      visit b out
    | .letE _ t v b _ =>
      out ← visit t out
      out ← visit v out
      visit b out
    | .mdata _ inner => visit inner out
    | .proj _ _ inner => visit inner out
    | _ => return out
  visit expr #[]

/-- Scan local hypotheses for simple concrete `Nat` upper bounds `e ≤ c` or `e < c` (returning `c` or `c - 1`). -/
private def findConcreteUpperBound (lctx : LocalContext) (e : Expr) : MetaM (Option Nat) := do
  let mut best : Option Nat := none
  for ldecl in lctx do
    if ldecl.isImplementationDetail then continue
    let ty ← instantiateMVars ldecl.type
    if ty.isAppOfArity ``LT.lt 4 then
      let lhs := ty.getArg! 2
      let rhs := ty.getArg! 3
      if lhs == e then
        if let some c ← getNatValue? rhs then
          if c > 0 then
            let ub := c - 1
            best := some (match best with | some b => min b ub | none => ub)
    else if ty.isAppOfArity ``LE.le 4 then
      let lhs := ty.getArg! 2
      let rhs := ty.getArg! 3
      if lhs == e then
        if let some c ← getNatValue? rhs then
          best := some (match best with | some b => min b c | none => c)
  return best

/-- If `e` is `2 ^ exp` (for non-literal `exp : Nat`), return `some exp`. -/
private def matchPow2? (e : Expr) : MetaM (Option Expr) := do
  if e.isAppOfArity ``HPow.hPow 6 then
    let base := e.getArg! 4
    let exp := e.getArg! 5
    if (← getNatValue? base) == some 2 then
      if (← getNatValue? exp).isNone then
        return some exp
  return none

/-- Scan local hypotheses for symbolic upper bounds `x < 2 ^ e` or `x ≤ 2 ^ e` where exponent `e`
    has a known concrete `2 ^ e ≤ ub` entry in `powBounds`. -/
private def findDerivedUpperBound (lctx : LocalContext) (x : Expr)
    (powBounds : Array (Expr × Nat)) : MetaM (Option Nat) := do
  if let some c ← findConcreteUpperBound lctx x then
    return some c
  -- Direct check if `x` itself is `2 ^ exp` with `exp` in `powBounds` (e.g. `2 ^ bitsIn`).
  if let some exp ← matchPow2? x then
    for (pe, pub) in powBounds do
      if pe == exp then
        return some pub
  let mut best : Option Nat := none
  for ldecl in lctx do
    if ldecl.isImplementationDetail then continue
    let ty ← instantiateMVars ldecl.type
    if ty.isAppOfArity ``LT.lt 4 then
      let lhs := ty.getArg! 2
      let rhs := ty.getArg! 3
      if lhs == x then
        if let some exp ← matchPow2? rhs then
          for (pe, pub) in powBounds do
            if exp == pe && pub > 0 then
              let ub := pub - 1
              best := some (match best with | some b => min b ub | none => ub)
    else if ty.isAppOfArity ``LE.le 4 then
      let lhs := ty.getArg! 2
      let rhs := ty.getArg! 3
      if lhs == x then
        if let some exp ← matchPow2? rhs then
          for (pe, pub) in powBounds do
            if exp == pe then
              best := some (match best with | some b => min b pub | none => pub)
  return best

/-- Assert concrete `2 ^ e ≤ 2 ^ C` and `a * b ≤ A * B` bounds into the local context so
    linear solvers (`omega`) can discharge no-overflow `% 2^w` side conditions on symbolic shifts. -/
private def saturatePowAndMulBounds : TacticM Unit := do
  let mut mvar ← getMainGoal
  let mut powBounds : Array (Expr × Nat) := #[]
  -- Collect exponents across target and hypotheses.
  let exps ← mvar.withContext do
    let mut acc ← collectPow2Exps (← instantiateMVars (← mvar.getType))
    for ldecl in ← getLCtx do
      if ldecl.isImplementationDetail then continue
      for e in ← collectPow2Exps (← instantiateMVars ldecl.type) do
        if !acc.any (· == e) then acc := acc.push e
    return acc
  -- For each exponent `e` with a concrete upper bound `c ≤ 64`, assert `2 ^ e ≤ 2 ^ c`.
  for e in exps do
    let ub? ← mvar.withContext do findConcreteUpperBound (← getLCtx) e
    let some c := ub? | continue
    if c > 64 then continue
    let s ← saveState
    try
      let prf ← mvar.withContext do
        let twoExpr ← mkNumeral (mkConst ``Nat) 2
        let powE ← mkAppM ``HPow.hPow #[twoExpr, e]
        let valC := 1 <<< c
        let boundC ← mkNumeral (mkConst ``Nat) valC
        let leTy ← mkAppM ``LE.le #[powE, boundC]
        let cExpr ← mkNumeral (mkConst ``Nat) c
        let hLe ← mkFreshExprSyntheticOpaqueMVar (← mkAppM ``LE.le #[e, cExpr])
        let gs ← Tactic.run hLe.mvarId! (evalTactic (← `(tactic| omega)))
        unless gs.isEmpty do throwError "failed"
        let hLePrf ← instantiateMVars hLe
        let hPos ← mkKernelDecideProof (← mkAppM ``LT.lt #[mkNatLit 0, mkNatLit 2])
        let hPow := mkAppN (mkConst ``Nat.pow_le_pow_right) #[mkNatLit 2, hPos, e, cExpr, hLePrf]
        mkExpectedTypeHint hPow leTy
      let (_, mvar') ← (← mvar.assert (← mkFreshBinderNameForTactic `hpow) (← mvar.withContext (inferType prf)) prf).intro1P
      mvar := mvar'
      powBounds := powBounds.push (e, 1 <<< c)
    catch _ =>
      restoreState s
  -- Collect symbolic `Nat` multiplications and derive `a * b ≤ A * B` when both factors are bounded.
  let muls ← mvar.withContext do
    let mut acc ← collectNatMuls (← instantiateMVars (← mvar.getType))
    for ldecl in ← getLCtx do
      if ldecl.isImplementationDetail then continue
      for p in ← collectNatMuls (← instantiateMVars ldecl.type) do
        if !acc.any (fun (a', b') => p.1 == a' && p.2 == b') then acc := acc.push p
    return acc
  for (a, b) in muls do
    let bounds? ← mvar.withContext do
      let lctx ← getLCtx
      let some ubA ← findDerivedUpperBound lctx a powBounds | return none
      let some ubB ← findDerivedUpperBound lctx b powBounds | return none
      return some (ubA, ubB)
    let some (ubA, ubB) := bounds? | continue
    let s ← saveState
    try
      let prf ← mvar.withContext do
        let ubAExpr ← mkNumeral (mkConst ``Nat) ubA
        let ubBExpr ← mkNumeral (mkConst ``Nat) ubB
        let leA ← mkFreshExprSyntheticOpaqueMVar (← mkAppM ``LE.le #[a, ubAExpr])
        let gsA ← Tactic.run leA.mvarId! (evalTactic (← `(tactic| omega)))
        unless gsA.isEmpty do throwError "failed"
        let leB ← mkFreshExprSyntheticOpaqueMVar (← mkAppM ``LE.le #[b, ubBExpr])
        let gsB ← Tactic.run leB.mvarId! (evalTactic (← `(tactic| omega)))
        unless gsB.isEmpty do throwError "failed"
        let prfA ← instantiateMVars leA
        let prfB ← instantiateMVars leB
        let prod ← mkAppM ``HMul.hMul #[a, b]
        let leTy ← mkAppM ``LE.le #[prod, ← mkNumeral (mkConst ``Nat) (ubA * ubB)]
        let hMul ← mkAppM ``Nat.mul_le_mul #[prfA, prfB]
        mkExpectedTypeHint hMul leTy
      let (_, mvar') ← (← mvar.assert (← mkFreshBinderNameForTactic `hmul) (← mvar.withContext (inferType prf)) prf).intro1P
      mvar := mvar'
    catch _ =>
      restoreState s
  replaceMainGoal [mvar]

/-! ## 3. `bv_arith` Tactic -/

/-- Lower `BitVec` equalities, signed/unsigned comparisons, shifts, and concrete masks to
    `Nat`/`Int` linear arithmetic and close via `omega` / `grind`. -/
def bvArithCore : TacticM Unit := do
  evalTactic (← `(tactic| intros))
  evalTactic (← `(tactic| try simp only [bv_norm] at *))
  if (← getGoals).isEmpty then return
  let _ ← bvDisjointOrCore
  evalTactic (← `(tactic| try simp only [bv_norm] at *))
  if (← getGoals).isEmpty then return
  saturatePowAndMulBounds
  -- Lower signed/unsigned comparisons across target and hypotheses.
  evalTactic (← `(tactic|
    try simp only [
      BitVec.slt_eq_decide, BitVec.sle_eq_decide, BitVec.le_def, BitVec.lt_def,
      decide_eq_true_iff, decide_eq_false_iff_not,
      bv_norm] at *))
  if (← getGoals).isEmpty then return
  -- Helper: finish after lowering `.toNat` / `.toInt`.
  let finishArith : TacticM Unit := do
    evalTactic (← `(tactic|
      try simp only [
        bv_norm,
        BitVec.toNat_add, BitVec.toNat_sub, BitVec.toNat_mul, BitVec.toNat_ofNat,
        BitVec.toNat_setWidth, BitVec.toNat_ushiftRight, BitVec.toNat_shiftLeft,
        BitVec.toNat_not, BitVec.toInt_ofNat, BitVec.toInt_eq_toNat_cond,
        Nat.shiftRight_eq_div_pow, Nat.shiftLeft_eq,
        Carbon.BV.nat_div_mod_eq_mod_div] at *))
    if (← getGoals).isEmpty then return
    evalTactic (← `(tactic|
      first
      | omega
      | grind
      | ((repeat (first | split at * | split)); all_goals (first | omega | grind))))
  -- If goal is `a = b` on `BitVec w`, try `BitVec.eq_of_toNat_eq` first, then `BitVec.eq_of_toInt_eq`.
  let mvar ← getMainGoal
  let target ← mvar.withContext do whnf (← mvar.getType)
  if let some (ty, _, _) := target.eq? then
    let tyW ← mvar.withContext (whnf ty)
    if tyW.isAppOfArity ``BitVec 1 then
      let s ← saveState
      try
        evalTactic (← `(tactic| apply BitVec.eq_of_toNat_eq))
        finishArith
        if (← getGoals).isEmpty then return
        restoreState s
      catch _ =>
        restoreState s
      let s2 ← saveState
      try
        evalTactic (← `(tactic| apply BitVec.eq_of_toInt_eq))
        finishArith
        if (← getGoals).isEmpty then return
        restoreState s2
      catch _ =>
        restoreState s2
  finishArith

elab "bv_arith" : tactic => bvArithCore

/-! ## 4. Tiered Kernel Solver (`bv_solve`) -/

/-- Return `true` if `e` contains non-linear bitwise operations (`&&&`, `|||`, `^^^`,
    `extractLsb'`, `sshiftRight`, `rotateLeft`, `rotateRight`) where `bv_omega` is unproductive. -/
private partial def hasNonLinearBitwiseOp (e : Expr) : Bool :=
  let rec go (cur : Expr) : Bool :=
    if cur.isAppOf ``HAnd.hAnd || cur.isAppOf ``BitVec.and ||
       cur.isAppOf ``HOr.hOr || cur.isAppOf ``BitVec.or ||
       cur.isAppOf ``HXor.hXor || cur.isAppOf ``BitVec.xor ||
       cur.isAppOf ``BitVec.extractLsb' || cur.isAppOf ``BitVec.sshiftRight ||
       cur.isAppOf ``BitVec.rotateLeft || cur.isAppOf ``BitVec.rotateRight then
      true
    else
      match cur with
      | .app f x => go f || go x
      | .lam _ d b _ => go d || go b
      | .forallE _ d b _ => go d || go b
      | .letE _ t v b _ => go t || go v || go b
      | .mdata _ inner => go inner
      | .proj _ _ inner => go inner
      | _ => false
  go e

/-- Run `tac` with a dedicated heartbeat cap (in Lean `maxHeartbeats` units).
    Catches both ordinary tactic errors and local `maxHeartbeat` runtime exceptions,
    restores tactic state and message log, and returns `false` if `tac` fails or leaves open goals. -/
private def tryTier (tierName : String) (maxHB : Nat) (tac : TacticM Unit) : TacticM Bool := do
  let s ← saveState
  let msgs ← Core.getMessageLog
  let prevErrCount : Nat := msgs.toList.foldl (fun acc m => if m.severity == .error then acc + 1 else acc) 0
  let curr ← IO.getNumHeartbeats
  let ctx0 ← readThe Core.Context
  let outerMax := ctx0.toCold.maxHeartbeats
  let outerInit := ctx0.toCold.initHeartbeats
  if outerMax > 0 && curr - outerInit ≥ outerMax then
    return false
  let localLim := maxHB * 1000
  let rem := if outerMax == 0 then localLim else outerMax - (curr - outerInit)
  let cappedLocally := outerMax == 0 || localLim < rem
  let cap := Nat.min rem localLim
  if cap == 0 then
    return false
  let startNs ← IO.monoNanosNow
  let ok ←
    MonadRuntimeException.tryCatchRuntimeEx
      (do
        withOptions (fun opts => maxHeartbeats.set opts (cap / 1000)) do
          withTheReader Core.Context
            (fun ctx => { ctx with toCold := { ctx.toCold with initHeartbeats := curr, maxHeartbeats := cap } }) do
            try
              withoutRecover tac
              let curMsgs ← Core.getMessageLog
              let curErrCount : Nat := curMsgs.toList.foldl (fun acc m => if m.severity == .error then acc + 1 else acc) 0
              if curErrCount > prevErrCount then
                return false
              return (← getGoals).isEmpty
            catch _ =>
              return false)
      (fun ex => do
        restoreState s
        Core.setMessageLog msgs
        if ex.isInterrupt then
          throw ex
        if ex.isMaxHeartbeat && !cappedLocally then
          throw ex
        return false)
  if ok then
    if proofLib.bv.trace.get (← getOptions) then
      let elapsedMs := (← IO.monoNanosNow) - startNs
      let ms := elapsedMs / 1000000
      let tenths := (elapsedMs % 1000000) / 100000
      logInfo m!"[bv_solve] closed by {tierName} in {ms}.{tenths} ms"
    return true
  else
    restoreState s
    Core.setMessageLog msgs
    return false

/-- Tiered purely-kernel `BitVec` solver (`[propext, Classical.choice, Quot.sound]` only):
    - **Tier 0** (10k hb): closed ground (`rfl` / `decide +kernel`).
    - **Tier 1** (30k hb): domain normalizer (`bv_norm`).
    - **Tier 2** (80k hb): width-independent bitwise extensionality (`bv_bits`, skips arithmetic).
    - **Tier 3** (60k hb): `grind` / `bv_omega` (skipping `bv_omega` on raw bitwise goals).
    - **Tier 4** (80k hb): hybrid `bv_norm` + `bv_disjoint_or` + `bv_arith` / `bv_normalize` / `grind`.
    - **Tier 5** (250k hb, when `useSat := true` and `proofLib.bv.useKernelSat := true`):
      direct proof-term AIG + trimmed-LRAT kernel reconstructor (`bv_kernel`). -/
def bvSolveCore (useSat : Bool := true) : TacticM Unit := do
  -- Tier 0: truly closed ground (`rfl`, or `decide +kernel` only when no quantifiers/fvars)
  if ← tryTier "Tier 0 (ground)" 10000 (do
      let mvar ← getMainGoal
      let tgt ← mvar.withContext do instantiateMVars (← mvar.getType)
      if !tgt.isForall && !tgt.hasFVar then
        evalTactic (← `(tactic| first | rfl | decide +kernel))
      else
        evalTactic (← `(tactic| rfl))) then
    return
  -- Tier 1: curated domain normalization
  if ← tryTier "Tier 1 (bv_norm)" 30000 (do
      evalTactic (← `(tactic| intros))
      evalTactic (← `(tactic| simp only [bv_norm] at *))
      if (← getGoals).isEmpty then return
      evalTactic (← `(tactic| first | rfl | trivial | assumption))) then
    return
  -- Tier 2: width-independent bitwise extensionality & small-width kernel decide
  if ← tryTier "Tier 2 (bv_bits)" 80000 bvBitsCore then
    return
  -- Tier 3: Lean 4.35 grind / bv_omega
  if ← tryTier "Tier 3 (grind/bv_omega)" 60000 (do
      evalTactic (← `(tactic| intros))
      let tgt ← (← getMainGoal).withContext do instantiateMVars (← (← getMainGoal).getType)
      if hasNonLinearBitwiseOp tgt then
        evalTactic (← `(tactic| grind))
      else
        evalTactic (← `(tactic| first | grind | bv_omega))) then
    return
  -- Tier 4a: hybrid normalization + disjoint-OR + bv_arith / grind / bv_bits
  if ← tryTier "Tier 4 (hybrid)" 80000 (do
      evalTactic (← `(tactic| intros))
      evalTactic (← `(tactic| try simp only [bv_norm] at *))
      if (← getGoals).isEmpty then return
      let disjChanged ← bvDisjointOrCore
      evalTactic (← `(tactic| try simp only [bv_norm] at *))
      if (← getGoals).isEmpty then return
      if disjChanged then
        evalTactic (← `(tactic| first | rfl | (with_reducible bv_omega) | bv_arith | grind | bv_bits))
      else
        evalTactic (← `(tactic| first | rfl | bv_arith | grind | bv_bits))) then
    return
  -- Tier 4b: fallback with built-in `bv_normalize` pre-pass (purely kernel, zero `ofReduceBool`)
  if ← tryTier "Tier 4b (bv_normalize+hybrid)" 40000 (do
      evalTactic (← `(tactic| intros))
      evalTactic (← `(tactic| try bv_normalize))
      if (← getGoals).isEmpty then return
      evalTactic (← `(tactic| first | rfl | bv_arith | grind | bv_bits))) then
    return
  -- Tier 5: direct proof-term AIG + trimmed-LRAT kernel reconstructor (`bv_kernel`)
  if useSat && proofLib.bv.useKernelSat.get (← getOptions) then
    if ← tryTier "Tier 5 (bv_kernel)" 250000 (do
        let g ← getMainGoal
        ProofLib.BV.KernelSat.Meta.bvKernelGoal g (useNormalize := true)
        setGoals []) then
      return
  -- Tier 6: proof-producing custom BV+LIA+EUF SMT solver + zero-TCB importer (`bv_smt`)
  if useSat && proofLib.bv.useSmt.get (← getOptions) then
    if ← tryTier "Tier 6 (bv_smt)" 250000 (do
        let g ← getMainGoal
        ProofLib.BV.BvSmt.bvSmtGoal g (timeoutMsOverride? := some 2000)
        setGoals []) then
      return
    throwError "bv_solve: all kernel tiers (0–6) failed to close the goal"
  throwError "bv_solve: all kernel tiers (0–5) failed to close the goal"

/-- Tiered purely-kernel `BitVec` solver (`[propext, Classical.choice, Quot.sound]` only). -/
elab "bv_solve" : tactic => bvSolveCore (useSat := true)

/-- Fast purely-in-Lean variant of `bv_solve` (Tiers 0–4 only, never invokes `bv_kernel`). -/
elab "bv_solve_fast" : tactic => bvSolveCore (useSat := false)

end Carbon.BV

end
