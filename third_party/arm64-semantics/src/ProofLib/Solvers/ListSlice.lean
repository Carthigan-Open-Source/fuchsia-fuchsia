/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Solvers.ListSliceLemmas
public meta import Lean
public meta import ProofLib.Solvers.ListSliceLemmas

/-!
# Deterministic Piece-Table / Segment-Interval List & Slice Solver (`ProofLib.Solvers.ListSlice`)

- **Layer / Role**: Untrusted pure list/slice solver (`ProofLib:Proof`, zero extra axioms).
- **Purpose**: Exports `list_solve` and `list_norm`, a deterministic piece-table normalizer and
  decision procedure for polymorphic `List α` expressions built from `[]`, `::`, `++`, `take`,
  `drop`, `extract`, `set`, `replicate`, `map`, `length`, `getElem` (`[i]`), `getElem?` (`[i]?`),
  `getD`, byte-buffer `readSlice`/`writeSlice`, and little-endian `leBytes*`↔`word*OfBytesLE`
  roundtrips.

  Every list expression is normalized into a coalesced flat sequence of typed segments
  (`sliceSeg base lo len` or `List.replicate len val`) with kernel-checked equality proofs; linear
  `Nat` index/offset/length side conditions are discharged deterministically via `omega`.
-/

set_option autoImplicit false

public section

attribute [list_solve_len]
  List.length_append List.length_cons List.length_nil
  List.length_take List.length_drop List.length_set
  List.length_map List.length_replicate List.length_reverse
  List.length_range List.length_ofFn
  Carbon.Solvers.len_extract_eq
  Carbon.Solvers.sliceSeg_length
  Carbon.Solvers.readSlice_length_uncond
  Carbon.Solvers.writeSlice_length_uncond
  Carbon.Pure.leBytes16_length Carbon.Pure.leBytes32_length
  Carbon.Pure.leBytes64_length Carbon.Pure.leBytes128_length
  Carbon.Pure.bytesLE_length Carbon.Pure.bytesOfWordLE_length
  Carbon.Pure.mapPrefix_length

attribute [list_solve_elem]
  Carbon.Pure.readSlice Carbon.Pure.writeSlice Carbon.Solvers.sliceSeg
  List.extract_eq_take_drop
  List.getElem_cons List.getElem_append List.getElem_take List.getElem_drop
  List.getElem_set List.getElem_replicate List.getElem_map
  List.getElem?_cons List.getElem?_append List.getElem?_take List.getElem?_drop
  List.getElem?_set List.getElem?_replicate List.getElem?_map
  List.getD_eq_getElem?_getD

end

public meta section

namespace Carbon.Solvers

open Lean Meta Elab Tactic Term

/-- When `true`, `list_solve` logs which phase closed the goal and diagnostic segment forms. -/
register_option proofLib.listSolve.trace : Bool := {
  defValue := false
  descr := "Log diagnostic traces for `list_solve`."
}

private def traceLog (msg : String) : TermElabM Unit := do
  if proofLib.listSolve.trace.get (← getOptions) then
    logInfo m!"[list_solve] {msg}"

private def exprHasConst (e : Expr) (p : Name → Bool) : Bool :=
  (e.find? fun sub =>
    match sub with
    | .const n _ => p n
    | _ => false).isSome

/-- Build `fun x : ty => body x` cleanly via `withLocalDeclD` + `mkLambdaFVars`. -/
private def mkUnaryLambda (name : Name) (ty : Expr) (body : Expr → MetaM Expr) : MetaM Expr :=
  withLocalDeclD name ty fun x => do
    mkLambdaFVars #[x] (← body x)

/-! ## 1. Fast Length-Aware Arithmetic Discharge (`tryProveNatProp`) -/

/-- Try to prove a `Nat` equality/inequality `prop` using fast syntactic/ground checks first,
    then direct `omega`, then length-normalized `omega` over fresh copies of `.length` Prop hyps. -/
private def tryProveNatProp (prop : Expr) : TermElabM (Option Expr) := do
  if let some (_, lhs, rhs) := prop.eq? then
    if lhs == rhs then
      return some (← mkEqRefl lhs)
    if ← withTransparency .reducible (isDefEq lhs rhs) then
      return some (← mkExpectedTypeHint (← mkEqRefl lhs) prop)
  -- Fast path: direct `rfl` / `assumption` / `omega` in the active `TermElabM` context
  let mvar ← mkFreshExprSyntheticOpaqueMVar prop
  let okFast ← try
    let gs ← Tactic.run mvar.mvarId! do
      evalTactic (← `(tactic| first | rfl | assumption | omega))
    pure gs.isEmpty
  catch _ =>
    pure false
  if okFast then
    return some (← instantiateMVars mvar)
  -- Stage 2: normalize `List.length` in target and in fresh copies of `.length`-mentioning Prop hyps
  let mvar2 ← mkFreshExprSyntheticOpaqueMVar prop
  let okLen ← try
    let gs ← Tactic.run mvar2.mvarId! do
      let lctx ← getLCtx
      let mut lenHyps : Array FVarId := #[]
      for decl in lctx do
        if !decl.isImplementationDetail then
          let ty ← instantiateMVars decl.type
          if (← isProp ty) && exprHasConst ty (· == ``List.length) then
            lenHyps := lenHyps.push decl.fvarId
      for fvarId in lenHyps do
        try
          let g ← getMainGoal
          let decl := (← g.getDecl).lctx.get! fvarId
          let hCopyName ← mkFreshUserName `hlen_copy
          let g' ← g.assert hCopyName decl.type (mkFVar fvarId)
          let (newFVar, g'') ← g'.intro1P
          replaceMainGoal [g'']
          let idStx := mkIdent ((← g''.getDecl).lctx.get! newFVar).userName
          evalTactic (← `(tactic| try simp only [list_solve_len] at $idStx:ident))
        catch _ => pure ()
      evalTactic (← `(tactic| try simp only [list_solve_len]))
      if !(← getGoals).isEmpty then
        evalTactic (← `(tactic| first | rfl | omega))
    pure gs.isEmpty
  catch _ =>
    pure false
  if okLen then
    return some (← instantiateMVars mvar2)
  return none

private def mkNatAdd (a b : Expr) : MetaM Expr := mkAppM ``HAdd.hAdd #[a, b]
private def mkNatSub (a b : Expr) : MetaM Expr := mkAppM ``HSub.hSub #[a, b]
private def mkNatMin (a b : Expr) : MetaM Expr := mkAppM ``Min.min #[a, b]
private def mkNatLe (a b : Expr) : MetaM Expr := mkAppM ``LE.le #[a, b]
private def mkNatLt (a b : Expr) : MetaM Expr := mkAppM ``LT.lt #[a, b]
private def mkListLen (xs : Expr) : MetaM Expr := mkAppM ``List.length #[xs]
private def mkListAppend (a b : Expr) : MetaM Expr := mkAppM ``HAppend.hAppend #[a, b]
private def mkListNil (elemTy : Expr) (u : Level) : Expr := mkApp (mkConst ``List.nil [u]) elemTy

private def tryProveNatEq (a b : Expr) : TermElabM (Option Expr) := do
  tryProveNatProp (← mkEq a b)

private def tryProveNatLe (a b : Expr) : TermElabM (Option Expr) := do
  tryProveNatProp (← mkNatLe a b)

private def tryProveNatLt (a b : Expr) : TermElabM (Option Expr) := do
  tryProveNatProp (← mkNatLt a b)

/-- Smart `Eq.trans` that drops `Eq.refl` steps. -/
private def mkEqTransOpt (p1 p2 : Expr) : MetaM Expr := do
  if p1.isAppOf ``Eq.refl then return p2
  if p2.isAppOf ``Eq.refl then return p1
  mkEqTrans p1 p2

/-! ## 2. Canonical Segment Representation (`Seg`) -/

private inductive SegKind where
  | slice (base lo len : Expr)   -- `sliceSeg base lo len`
  | rep (len val : Expr)         -- `List.replicate len val`
  deriving Inhabited

private structure Seg where
  kind : SegKind
  expr : Expr      -- `sliceSeg base lo len` or `List.replicate len val`
  lenExpr : Expr   -- simplified `Nat` expression for `expr.length`
  lenEq : Expr     -- proof of `expr.length = lenExpr`
  deriving Inhabited

/-- Construct a `Seg.slice base lo len` with simplified `lenExpr`. -/
private def mkSliceSeg (base lo len : Expr) : TermElabM Seg := do
  let expr ← mkAppM ``Carbon.Solvers.sliceSeg #[base, lo, len]
  let baseLen ← mkListLen base
  let loPlusLen ← mkNatAdd lo len
  if let some hBound ← tryProveNatLe loPlusLen baseLen then
    let lenEq ← mkAppM ``Carbon.Solvers.sliceSeg_length_of_le #[base, lo, len, hBound]
    return { kind := .slice base lo len, expr, lenExpr := len, lenEq }
  else
    let rem ← mkNatSub baseLen lo
    let lenExpr ← mkNatMin len rem
    let lenEq ← mkAppM ``Carbon.Solvers.sliceSeg_length #[base, lo, len]
    return { kind := .slice base lo len, expr, lenExpr, lenEq }

/-- Construct a `Seg.rep len val`. -/
private def mkRepSeg (len val : Expr) : MetaM Seg := do
  let expr ← mkAppM ``List.replicate #[len, val]
  let lenEq ← mkAppM ``Carbon.Solvers.len_replicate_eq #[len, val]
  return { kind := .rep len val, expr, lenExpr := len, lenEq }

/-- Right-associated concatenation `s₀ ++ (s₁ ++ ...)` for an array of segments. -/
private def evalSegs (elemTy : Expr) (u : Level) (segs : Array Seg) : MetaM Expr := do
  if segs.isEmpty then
    return mkListNil elemTy u
  let mut acc := segs.back!.expr
  for i in [1:segs.size] do
    let s := segs[segs.size - 1 - i]!
    acc ← mkListAppend s.expr acc
  return acc

/-- Helper: prove `a₁ + b₁ = a₂ + b₂` from `ha : a₁ = a₂` and `hb : b₁ = b₂`. -/
private def mkAddCongr (ha hb : Expr) : MetaM Expr := do
  let addFn ← mkUnaryLambda `x (mkConst ``Nat) fun x =>
    mkUnaryLambda `y (mkConst ``Nat) fun y => mkNatAdd x y
  let h1 ← mkCongrArg addFn ha
  mkCongr h1 hb

/-- Sum of `s.lenExpr` and proof `(evalSegs segs).length = sumLen`. -/
private def computeSegsTotalLen (elemTy : Expr) (u : Level) (segs : Array Seg) :
    MetaM (Expr × Expr) := do
  if segs.isEmpty then
    let nilLen ← mkListLen (mkListNil elemTy u)
    return (mkNatLit 0, ← mkExpectedTypeHint (← mkEqRefl (mkNatLit 0)) (← mkEq nilLen (mkNatLit 0)))
  let mut lenAcc := segs.back!.lenExpr
  let mut exprAcc := segs.back!.expr
  let mut prfAcc := segs.back!.lenEq
  for i in [1:segs.size] do
    let s := segs[segs.size - 1 - i]!
    let lenApp ← mkAppM ``Carbon.Solvers.len_append_eq #[s.expr, exprAcc]
    let pStep ← mkAddCongr s.lenEq prfAcc
    prfAcc ← mkEqTransOpt lenApp pStep
    lenAcc ← mkNatAdd s.lenExpr lenAcc
    exprAcc ← mkListAppend s.expr exprAcc
  return (lenAcc, prfAcc)

/-- Build proof `evalSegs s1 ++ evalSegs s2 = evalSegs (s1 ++ s2)`. -/
private partial def proveAppendSegs (elemTy : Expr) (u : Level)
    (s1 s2 : Array Seg) : MetaM (Array Seg × Expr) := do
  if s1.isEmpty then
    let e2 ← evalSegs elemTy u s2
    let p ← mkAppM ``Carbon.Solvers.nil_append_eq #[e2]
    return (s2, p)
  if s2.isEmpty then
    let e1 ← evalSegs elemTy u s1
    let p ← mkAppM ``Carbon.Solvers.append_nil_eq #[e1]
    return (s1, p)
  if s1.size == 1 then
    let e ← evalSegs elemTy u (s1 ++ s2)
    return (s1 ++ s2, ← mkEqRefl e)
  let hd := s1[0]!
  let tl := s1.extract 1 s1.size
  let eTl ← evalSegs elemTy u tl
  let e2 ← evalSegs elemTy u s2
  let pAssoc ← mkAppM ``Carbon.Solvers.append_assoc_eq #[hd.expr, eTl, e2]
  let (tl2, pRec) ← proveAppendSegs elemTy u tl s2
  let pCongr ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqRefl hd.expr, pRec]
  return (#[hd] ++ tl2, ← mkEqTransOpt pAssoc pCongr)

/-! ## 3. Segment Coalescing -/

/-- Try to merge two adjacent segments `s1` and `s2` into one segment `sMerged` with proof
    `s1.expr ++ s2.expr = sMerged.expr`. -/
private def tryMergeAdjacent (s1 s2 : Seg) : TermElabM (Option (Seg × Expr)) := do
  match s1.kind, s2.kind with
  | .slice b1 lo1 n1, .slice b2 lo2 n2 =>
    let sameBase ←
      if b1 == b2 then pure true
      else withTransparency .reducible (isDefEq b1 b2)
    if !sameBase then return none
    let lo1PlusN1 ← mkNatAdd lo1 n1
    if let some hAdj ← tryProveNatEq lo1PlusN1 lo2 then
      let newLen ← mkNatAdd n1 n2
      let merged ← mkSliceSeg b1 lo1 newLen
      let prf ← mkAppM ``Carbon.Solvers.sliceSeg_append_adjacent_eq #[b1, lo1, n1, lo2, n2, hAdj]
      return some (merged, prf)
    return none
  | .rep n1 v1, .rep n2 v2 =>
    let sameVal ←
      if v1 == v2 then pure true
      else withTransparency .reducible (isDefEq v1 v2)
    if !sameVal then return none
    let newLen ← mkNatAdd n1 n2
    let merged ← mkRepSeg newLen v1
    let prf ← mkAppM ``Carbon.Solvers.replicate_append_replicate #[n1, n2, v1]
    return some (merged, prf)
  | _, _ => return none

/-- Prove `s.expr = []` if `s.lenExpr = 0` is provable by `omega`. -/
private def tryProveSegEmpty (s : Seg) : TermElabM (Option Expr) := do
  if let some hZero ← tryProveNatEq s.lenExpr (mkNatLit 0) then
    let hLenZero ← mkEqTransOpt s.lenEq hZero
    let p ← mkAppM ``Carbon.Solvers.sliceSeg_eq_nil_of_len_zero #[hLenZero]
    return some p
  return none

/-- Drop zero-length segments from `segs`. -/
private partial def dropEmptySegs (elemTy : Expr) (u : Level) (segs : Array Seg) :
    TermElabM (Array Seg × Expr) := do
  if segs.isEmpty then
    return (#[], ← mkEqRefl (mkListNil elemTy u))
  if segs.size == 1 then
    let s := segs[0]!
    if let some hEmpty ← tryProveSegEmpty s then
      return (#[], hEmpty)
    return (segs, ← mkEqRefl s.expr)
  let hd := segs[0]!
  let tl := segs.extract 1 segs.size
  let (tl', pTl) ← dropEmptySegs elemTy u tl
  if let some hHdEmpty ← tryProveSegEmpty hd then
    let eTl' ← evalSegs elemTy u tl'
    let p1 ← mkAppM ``Carbon.Solvers.append_congr #[hHdEmpty, pTl]
    let p2 ← mkAppM ``Carbon.Solvers.nil_append_eq #[eTl']
    return (tl', ← mkEqTransOpt p1 p2)
  else if tl'.isEmpty then
    let p1 ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqRefl hd.expr, pTl]
    let p2 ← mkAppM ``Carbon.Solvers.append_nil_eq #[hd.expr]
    return (#[hd], ← mkEqTransOpt p1 p2)
  else
    let p1 ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqRefl hd.expr, pTl]
    return (#[hd] ++ tl', p1)

/-- Coalesce adjacent compatible segments right-to-left. -/
private partial def coalesceAdjacent (elemTy : Expr) (u : Level) (segs : Array Seg) :
    TermElabM (Array Seg × Expr) := do
  if segs.size ≤ 1 then
    return (segs, ← mkEqRefl (← evalSegs elemTy u segs))
  let hd := segs[0]!
  let tl := segs.extract 1 segs.size
  let (tl', pTl) ← coalesceAdjacent elemTy u tl
  if tl'.isEmpty then
    let p1 ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqRefl hd.expr, pTl]
    let p2 ← mkAppM ``Carbon.Solvers.append_nil_eq #[hd.expr]
    return (#[hd], ← mkEqTransOpt p1 p2)
  let next := tl'[0]!
  let rest := tl'.extract 1 tl'.size
  if let some (merged, pMerge) ← tryMergeAdjacent hd next then
    let p1 ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqRefl hd.expr, pTl]
    if rest.isEmpty then
      return (#[merged], ← mkEqTransOpt p1 pMerge)
    else
      let eRest ← evalSegs elemTy u rest
      let pAssoc ← mkAppM ``Carbon.Solvers.append_assoc_symm #[hd.expr, next.expr, eRest]
      let p2 ← mkAppM ``Carbon.Solvers.append_congr #[pMerge, ← mkEqRefl eRest]
      let pCombined ← mkEqTransOpt (← mkEqTransOpt p1 pAssoc) p2
      let (finalSegs, pMore) ← coalesceAdjacent elemTy u (#[merged] ++ rest)
      return (finalSegs, ← mkEqTransOpt pCombined pMore)
  else
    let p1 ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqRefl hd.expr, pTl]
    return (#[hd] ++ tl', p1)

/-- Full coalescing: drop zero-length segments, then merge adjacent compatible segments. -/
private def coalesceSegs (elemTy : Expr) (u : Level) (segs : Array Seg) :
    TermElabM (Array Seg × Expr) := do
  let (s1, p1) ← dropEmptySegs elemTy u segs
  let (s2, p2) ← coalesceAdjacent elemTy u s1
  return (s2, ← mkEqTransOpt p1 p2)

/-! ## 4. `take`, `drop`, and `map` on Segment Arrays -/

/-- Compute `(evalSegs segs).take k = evalSegs segs'`. -/
private partial def takeSegs (elemTy : Expr) (u : Level) (segs : Array Seg) (k : Expr) :
    TermElabM (Array Seg × Expr) := do
  let eSegs ← evalSegs elemTy u segs
  if segs.isEmpty then
    let p ← mkAppOptM ``Carbon.Solvers.take_nil_eq #[some elemTy, some k]
    return (#[], p)
  if let some hk0 ← tryProveNatEq k (mkNatLit 0) then
    let fn ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkAppM ``List.take #[n, eSegs]
    let p1 ← mkCongrArg fn hk0
    let p2 ← mkAppM ``Carbon.Solvers.take_zero_eq #[eSegs]
    return (#[], ← mkEqTransOpt p1 p2)
  let (totLen, pTotLen) ← computeSegsTotalLen elemTy u segs
  if let some hLe ← tryProveNatLe totLen k then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe n k
    let hLe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm pTotLen)) hLe
    let p ← mkAppM ``List.take_of_length_le #[hLe']
    return (segs, p)
  if segs.size == 1 then
    let s := segs[0]!
    match s.kind with
    | .slice b lo n =>
      let bLen ← mkListLen b
      -- Avoid introducing `min b.length k` when taking from full `sliceSeg b 0 b.length`
      if (lo == mkNatLit 0) && (n == bLen) then
        let s' ← mkSliceSeg b (mkNatLit 0) k
        let p ← mkAppM ``Carbon.Solvers.sliceSeg_take_full #[b, k]
        let (fs, pf) ← coalesceSegs elemTy u #[s']
        return (fs, ← mkEqTransOpt p pf)
      -- Avoid introducing `min (b.length - lo) k` when taking from tail `sliceSeg b lo (b.length - lo)`
      let tailLen ← mkNatSub bLen lo
      if n == tailLen then
        let s' ← mkSliceSeg b lo k
        let p ← mkAppM ``Carbon.Solvers.sliceSeg_take_tail #[b, lo, k]
        let (fs, pf) ← coalesceSegs elemTy u #[s']
        return (fs, ← mkEqTransOpt p pf)
      -- Simplify `min n k` to `k` if `k ≤ n`
      let pTake ← mkAppM ``Carbon.Solvers.sliceSeg_take #[b, lo, n, k]
      let minNK ← mkNatMin n k
      if let some hkn ← tryProveNatLe k n then
        let _ := hkn
        let eff1 ← mkNatMin minNK (← mkNatSub bLen lo)
        let eff2 ← mkNatMin k (← mkNatSub bLen lo)
        if let some hEff ← tryProveNatEq eff1 eff2 then
          let pSimp ← mkAppM ``Carbon.Solvers.sliceSeg_congr #[b, lo, minNK, lo, k, ← mkEqRefl lo, hEff]
          let s' ← mkSliceSeg b lo k
          let (fs, pf) ← coalesceSegs elemTy u #[s']
          return (fs, ← mkEqTransOpt (← mkEqTransOpt pTake pSimp) pf)
      let s' ← mkSliceSeg b lo minNK
      let (fs, pf) ← coalesceSegs elemTy u #[s']
      return (fs, ← mkEqTransOpt pTake pf)
    | .rep n v =>
      let newLen ← mkNatMin k n
      let s' ← mkRepSeg newLen v
      let p ← mkAppM ``Carbon.Solvers.replicate_take #[n, k, v]
      let (fs, pf) ← coalesceSegs elemTy u #[s']
      return (fs, ← mkEqTransOpt p pf)
  let hd := segs[0]!
  let tl := segs.extract 1 segs.size
  let eTl ← evalSegs elemTy u tl
  if let some hLe ← tryProveNatLe k hd.lenExpr then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe k n
    let hLe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hLe
    let p1 ← mkAppM ``Carbon.Solvers.take_append_of_le #[hd.expr, eTl, hLe']
    let (res, p2) ← takeSegs elemTy u #[hd] k
    return (res, ← mkEqTransOpt p1 p2)
  if let some hGe ← tryProveNatLe hd.lenExpr k then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe n k
    let hGe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hGe
    let p1 ← mkAppM ``Carbon.Solvers.take_append_of_ge #[hd.expr, eTl, hGe']
    let kRem ← mkNatSub k hd.lenExpr
    let fn ← mkUnaryLambda `n (mkConst ``Nat) fun n => do
      mkAppM ``List.take #[← mkNatSub k n, eTl]
    let pSub ← mkCongrArg fn hd.lenEq
    let (resTl, pTl) ← takeSegs elemTy u tl kRem
    let pTlFull ← mkEqTransOpt pSub pTl
    let pCongr ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqRefl hd.expr, pTlFull]
    let (appSegs, pApp) ← proveAppendSegs elemTy u #[hd] resTl
    let (coalSegs, pCoal) ← coalesceSegs elemTy u appSegs
    return (coalSegs, ← mkEqTransOpt (← mkEqTransOpt (← mkEqTransOpt p1 pCongr) pApp) pCoal)
  -- Undecidable symbolic split: keep as atomic `sliceSeg eSegs 0 k`
  let s ← mkSliceSeg eSegs (mkNatLit 0) k
  let p ← mkAppM ``Carbon.Solvers.take_eq_sliceSeg #[eSegs, k]
  return (#[s], p)

/-- Compute `(evalSegs segs).drop k = evalSegs segs'`. -/
private partial def dropSegs (elemTy : Expr) (u : Level) (segs : Array Seg) (k : Expr) :
    TermElabM (Array Seg × Expr) := do
  let eSegs ← evalSegs elemTy u segs
  if segs.isEmpty then
    let p ← mkAppOptM ``Carbon.Solvers.drop_nil_eq #[some elemTy, some k]
    return (#[], p)
  if let some hk0 ← tryProveNatEq k (mkNatLit 0) then
    let fn ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkAppM ``List.drop #[n, eSegs]
    let p1 ← mkCongrArg fn hk0
    let p2 ← mkAppM ``Carbon.Solvers.drop_zero_eq #[eSegs]
    return (segs, ← mkEqTransOpt p1 p2)
  let (totLen, pTotLen) ← computeSegsTotalLen elemTy u segs
  if let some hLe ← tryProveNatLe totLen k then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe n k
    let hLe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm pTotLen)) hLe
    let p ← mkAppM ``List.drop_eq_nil_of_le #[hLe']
    return (#[], p)
  if segs.size == 1 then
    let s := segs[0]!
    match s.kind with
    | .slice b lo n =>
      let newLo ← mkNatAdd lo k
      let newLen ← mkNatSub n k
      let pDrop ← mkAppM ``Carbon.Solvers.sliceSeg_drop #[b, lo, n, k]
      -- Simplify `0 + k` to `k` for cleaner offsets
      if lo == mkNatLit 0 then
        let bLen ← mkListLen b
        let hLo0 ← tryProveNatEq newLo k
        if let some hLo := hLo0 then
          let eff1 ← mkNatMin newLen (← mkNatSub bLen newLo)
          let eff2 ← mkNatMin newLen (← mkNatSub bLen k)
          if let some hEff ← tryProveNatEq eff1 eff2 then
            let pSimp ← mkAppM ``Carbon.Solvers.sliceSeg_congr #[b, newLo, newLen, k, newLen, hLo, hEff]
            let s' ← mkSliceSeg b k newLen
            let (fs, pf) ← coalesceSegs elemTy u #[s']
            return (fs, ← mkEqTransOpt (← mkEqTransOpt pDrop pSimp) pf)
      let s' ← mkSliceSeg b newLo newLen
      let (fs, pf) ← coalesceSegs elemTy u #[s']
      return (fs, ← mkEqTransOpt pDrop pf)
    | .rep n v =>
      let newLen ← mkNatSub n k
      let s' ← mkRepSeg newLen v
      let p ← mkAppM ``Carbon.Solvers.replicate_drop #[n, k, v]
      let (fs, pf) ← coalesceSegs elemTy u #[s']
      return (fs, ← mkEqTransOpt p pf)
  let hd := segs[0]!
  let tl := segs.extract 1 segs.size
  let eTl ← evalSegs elemTy u tl
  if let some hLe ← tryProveNatLe k hd.lenExpr then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe k n
    let hLe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hLe
    let p1 ← mkAppM ``Carbon.Solvers.drop_append_of_le #[hd.expr, eTl, hLe']
    let (resHd, pHd) ← dropSegs elemTy u #[hd] k
    let pCongr ← mkAppM ``Carbon.Solvers.append_congr #[pHd, ← mkEqRefl eTl]
    let (appSegs, pApp) ← proveAppendSegs elemTy u resHd tl
    let (coalSegs, pCoal) ← coalesceSegs elemTy u appSegs
    return (coalSegs, ← mkEqTransOpt (← mkEqTransOpt (← mkEqTransOpt p1 pCongr) pApp) pCoal)
  if let some hGe ← tryProveNatLe hd.lenExpr k then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe n k
    let hGe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hGe
    let p1 ← mkAppM ``Carbon.Solvers.drop_append_of_ge #[hd.expr, eTl, hGe']
    let kRem ← mkNatSub k hd.lenExpr
    let fn ← mkUnaryLambda `n (mkConst ``Nat) fun n => do
      mkAppM ``List.drop #[← mkNatSub k n, eTl]
    let pSub ← mkCongrArg fn hd.lenEq
    let (resTl, pTl) ← dropSegs elemTy u tl kRem
    return (resTl, ← mkEqTransOpt (← mkEqTransOpt p1 pSub) pTl)
  -- Undecidable symbolic split: keep as atomic `sliceSeg eSegs k (eSegs.length - k)`
  let rem ← mkNatSub (← mkListLen eSegs) k
  let s ← mkSliceSeg eSegs k rem
  let p ← mkAppM ``Carbon.Solvers.drop_eq_sliceSeg #[eSegs, k]
  return (#[s], p)

/-- Push `List.map f` inward through every segment. -/
private partial def mapSegs (f : Expr) (dstElemTy : Expr) (dstU : Level)
    (segs : Array Seg) : TermElabM (Array Seg × Expr) := do
  if segs.isEmpty then
    let p ← mkAppM ``Carbon.Solvers.map_nil_eq #[f]
    return (#[], p)
  if segs.size == 1 then
    let s := segs[0]!
    match s.kind with
    | .slice b lo n =>
      let bMap ← mkAppM ``List.map #[f, b]
      let s' ← mkSliceSeg bMap lo n
      let p ← mkAppM ``Carbon.Solvers.map_sliceSeg #[f, b, lo, n]
      return (#[s'], p)
    | .rep n v =>
      let fv := mkApp f v
      let s' ← mkRepSeg n fv
      let p ← mkAppM ``Carbon.Solvers.map_replicate #[f, n, v]
      return (#[s'], p)
  let hd := segs[0]!
  let tl := segs.extract 1 segs.size
  let srcElemTy := (← inferType hd.expr).appArg!
  let srcU ← getLevel srcElemTy
  let eTl ← evalSegs srcElemTy srcU tl
  let pApp ← mkAppM ``Carbon.Solvers.map_append_eq #[f, hd.expr, eTl]
  let (hd', pHd) ← mapSegs f dstElemTy dstU #[hd]
  let (tl', pTl) ← mapSegs f dstElemTy dstU tl
  let pCongr ← mkAppM ``Carbon.Solvers.append_congr #[pHd, pTl]
  let (joined, pJoin) ← proveAppendSegs dstElemTy dstU hd' tl'
  let (coal, pCoal) ← coalesceSegs dstElemTy dstU joined
  return (coal, ← mkEqTransOpt (← mkEqTransOpt (← mkEqTransOpt pApp pCongr) pJoin) pCoal)

/-! ## 5. Main Expression Normalizer (`normalizeList`) -/

/-- Check if `x` is a `base[idx]'h` expression (`GetElem.getElem` on `List`). -/
private def matchListGetElem? (x : Expr) : Option (Expr × Expr × Expr) :=
  if x.isAppOfArity ``GetElem.getElem 8 then
    let args := x.getAppArgs
    if args[0]!.isAppOf ``List then
      some (args[5]!, args[6]!, args[7]!)
    else none
  else none

/-- Check if `x` is `List.getD xs idx d`. -/
private def matchListGetD? (x : Expr) : Option (Expr × Expr × Expr) :=
  if x.isAppOfArity ``List.getD 4 then
    let args := x.getAppArgs
    some (args[1]!, args[2]!, args[3]!)
  else none

/-- Normalize a singleton `[x]` into either `sliceSeg base idx 1`, `sliceSeg (base.map f) idx 1`,
    or `List.replicate 1 x`. -/
private def normalizeSingleton (x : Expr) : TermElabM (Array Seg × Expr) := do
  if let some (base, idx, h) := matchListGetElem? x then
    let s ← mkSliceSeg base idx (mkNatLit 1)
    let p ← mkAppM ``Carbon.Solvers.getElem_eq_sliceSeg_one #[base, h]
    return (#[s], p)
  if let some (base, idx, d) := matchListGetD? x then
    if let some h ← tryProveNatLt idx (← mkListLen base) then
      let s ← mkSliceSeg base idx (mkNatLit 1)
      let p ← mkAppM ``Carbon.Solvers.getD_eq_sliceSeg_one #[base, idx, d, h]
      return (#[s], p)
  if let .app f arg := x then
    if !(f.hasLooseBVars) then
      if let some (base, idx, h) := matchListGetElem? arg then
        try
          let fTy ← inferType f
          if fTy.isArrow then
            let baseMap ← mkAppM ``List.map #[f, base]
            let s ← mkSliceSeg baseMap idx (mkNatLit 1)
            let p ← mkAppM ``Carbon.Solvers.map_getElem_eq_sliceSeg_one #[f, base, h]
            return (#[s], p)
        catch _ => pure ()
      if let some (base, idx, d) := matchListGetD? arg then
        try
          let fTy ← inferType f
          if fTy.isArrow then
            if let some h ← tryProveNatLt idx (← mkListLen base) then
              let baseMap ← mkAppM ``List.map #[f, base]
              let s ← mkSliceSeg baseMap idx (mkNatLit 1)
              let p ← mkAppM ``Carbon.Solvers.map_getD_eq_sliceSeg_one #[f, base, idx, d, h]
              return (#[s], p)
        catch _ => pure ()
  let s ← mkRepSeg (mkNatLit 1) x
  let p ← mkAppM ``Carbon.Solvers.singleton_eq_replicate #[x]
  return (#[s], p)

/-- Normalize any `List α` expression `e` into a coalesced `Array Seg` with proof `e = evalSegs segs`. -/
private partial def normalizeList (e : Expr) (elemTy : Expr) (u : Level)
    (expandLeBytes128 : Bool := false) : TermElabM (Array Seg × Expr) := do
  let e ← instantiateMVars e
  if e.isAppOf ``List.nil then
    return (#[], ← mkEqRefl e)
  if e.isAppOfArity ``List.cons 3 then
    let x := e.getAppArgs[1]!
    let xs := e.getAppArgs[2]!
    let pCons ← mkAppM ``Carbon.Solvers.cons_eq_singleton_append #[x, xs]
    let (sX, pX) ← normalizeSingleton x
    let (sXs, pXs) ← normalizeList xs elemTy u expandLeBytes128
    let pCongr ← mkAppM ``Carbon.Solvers.append_congr #[pX, pXs]
    let (joined, pJoin) ← proveAppendSegs elemTy u sX sXs
    let (coal, pCoal) ← coalesceSegs elemTy u joined
    return (coal, ← mkEqTransOpt (← mkEqTransOpt (← mkEqTransOpt pCons pCongr) pJoin) pCoal)
  if e.isAppOfArity ``HAppend.hAppend 6 || e.isAppOfArity ``List.append 3 then
    let args := e.getAppArgs
    let (a, b) := if e.isAppOf ``HAppend.hAppend then (args[4]!, args[5]!) else (args[1]!, args[2]!)
    let (sA, pA) ← normalizeList a elemTy u expandLeBytes128
    let (sB, pB) ← normalizeList b elemTy u expandLeBytes128
    let pCongr ← mkAppM ``Carbon.Solvers.append_congr #[pA, pB]
    let (joined, pJoin) ← proveAppendSegs elemTy u sA sB
    let (coal, pCoal) ← coalesceSegs elemTy u joined
    return (coal, ← mkEqTransOpt (← mkEqTransOpt pCongr pJoin) pCoal)
  if e.isAppOfArity ``List.take 3 then
    let n := e.getAppArgs[1]!
    let xs := e.getAppArgs[2]!
    let (sXs, pXs) ← normalizeList xs elemTy u expandLeBytes128
    let fn ← mkUnaryLambda `l (← inferType xs) fun l => mkAppM ``List.take #[n, l]
    let pCongr ← mkCongrArg fn pXs
    let (res, pTake) ← takeSegs elemTy u sXs n
    return (res, ← mkEqTransOpt pCongr pTake)
  if e.isAppOfArity ``List.drop 3 then
    let n := e.getAppArgs[1]!
    let xs := e.getAppArgs[2]!
    let (sXs, pXs) ← normalizeList xs elemTy u expandLeBytes128
    let fn ← mkUnaryLambda `l (← inferType xs) fun l => mkAppM ``List.drop #[n, l]
    let pCongr ← mkCongrArg fn pXs
    let (res, pDrop) ← dropSegs elemTy u sXs n
    return (res, ← mkEqTransOpt pCongr pDrop)
  if e.isAppOfArity ``List.extract 4 then
    let xs := e.getAppArgs[1]!
    let s := e.getAppArgs[2]!
    let stop := e.getAppArgs[3]!
    let pExt ← mkAppM ``Carbon.Solvers.extract_eq_sliceSeg #[xs, s, stop]
    let len ← mkNatSub stop s
    let (sXs, pXs) ← normalizeList xs elemTy u expandLeBytes128
    let fn ← mkUnaryLambda `l (← inferType xs) fun l => mkAppM ``Carbon.Solvers.sliceSeg #[l, s, len]
    let pCongr ← mkCongrArg fn pXs
    let (dropped, pDrop) ← dropSegs elemTy u sXs s
    let fnTake ← mkUnaryLambda `l (← inferType xs) fun l => mkAppM ``List.take #[len, l]
    let pCongrTake ← mkCongrArg fnTake pDrop
    let (taken, pTake) ← takeSegs elemTy u dropped len
    return (taken, ← mkEqTransOpt (← mkEqTransOpt (← mkEqTransOpt pExt pCongr) pCongrTake) pTake)
  if e.isAppOfArity ``Carbon.Solvers.sliceSeg 4 || e.isAppOfArity ``Carbon.Pure.readSlice 3 then
    let args := e.getAppArgs
    let (xs, lo, len) :=
      if e.isAppOf ``Carbon.Solvers.sliceSeg then (args[1]!, args[2]!, args[3]!)
      else (args[0]!, args[1]!, args[2]!)
    let (sXs, pXs) ← normalizeList xs elemTy u expandLeBytes128
    let fn ← mkUnaryLambda `l (← inferType xs) fun l => mkAppM ``Carbon.Solvers.sliceSeg #[l, lo, len]
    let pCongr ← mkCongrArg fn pXs
    let (dropped, pDrop) ← dropSegs elemTy u sXs lo
    let fnTake ← mkUnaryLambda `l (← inferType xs) fun l => mkAppM ``List.take #[len, l]
    let pCongrTake ← mkCongrArg fnTake pDrop
    let (taken, pTake) ← takeSegs elemTy u dropped len
    return (taken, ← mkEqTransOpt (← mkEqTransOpt pCongr pCongrTake) pTake)
  if e.isAppOfArity ``Carbon.Pure.writeSlice 3 then
    let bs := e.getAppArgs[0]!
    let off := e.getAppArgs[1]!
    let patch := e.getAppArgs[2]!
    let pWs ← mkAppM ``Carbon.Solvers.writeSlice_eq_append #[bs, off, patch]
    let rhs := (← inferType pWs).appArg!
    let (res, pNorm) ← normalizeList rhs elemTy u expandLeBytes128
    return (res, ← mkEqTransOpt pWs pNorm)
  if e.isAppOfArity ``List.set 4 then
    let xs := e.getAppArgs[1]!
    let idx := e.getAppArgs[2]!
    let val := e.getAppArgs[3]!
    let xsLen ← mkListLen xs
    if let some hLt ← tryProveNatLt idx xsLen then
      let pSet ← mkAppM ``Carbon.Solvers.set_eq_slices_of_lt #[xs, val, hLt]
      let rhs := (← inferType pSet).appArg!
      let (res, pNorm) ← normalizeList rhs elemTy u expandLeBytes128
      return (res, ← mkEqTransOpt pSet pNorm)
    if let some hGe ← tryProveNatLe xsLen idx then
      let pSet ← mkAppM ``Carbon.Solvers.set_eq_self_of_ge #[xs, val, hGe]
      let (res, pNorm) ← normalizeList xs elemTy u expandLeBytes128
      return (res, ← mkEqTransOpt pSet pNorm)
  if e.isAppOfArity ``List.replicate 3 then
    let n := e.getAppArgs[1]!
    let v := e.getAppArgs[2]!
    let s ← mkRepSeg n v
    return ← coalesceSegs elemTy u #[s]
  if e.isAppOfArity ``List.map 4 then
    let f := e.getAppArgs[2]!
    let xs := e.getAppArgs[3]!
    let srcElemTy := e.getAppArgs[0]!
    let srcU ← getLevel srcElemTy
    let (sXs, pXs) ← normalizeList xs srcElemTy srcU expandLeBytes128
    let fn ← mkUnaryLambda `l (← inferType xs) fun l => mkAppM ``List.map #[f, l]
    let pCongr ← mkCongrArg fn pXs
    let (res, pMap) ← mapSegs f elemTy u sXs
    return (res, ← mkEqTransOpt pCongr pMap)
  -- Little-endian `leBytes{16,32,64,128} (word*OfBytesLE xs off)` roundtrip elimination
  if e.isAppOfArity ``Arm64.leBytes16 1 then
    let w := e.getAppArgs[0]!
    if w.isAppOfArity ``Arm64.word16OfBytesLE 2 then
      let xs := w.getAppArgs[0]!; let off := w.getAppArgs[1]!
      if let some h ← tryProveNatLe (← mkNatAdd off (mkNatLit 2)) (← mkListLen xs) then
        let p ← mkAppM ``Carbon.Solvers.leBytes16_word16OfBytesLE_seg #[h]
        let (res, pNorm) ← normalizeList (← inferType p).appArg! elemTy u expandLeBytes128
        return (res, ← mkEqTransOpt p pNorm)
  if e.isAppOfArity ``Arm64.leBytes32 1 then
    let w := e.getAppArgs[0]!
    if w.isAppOfArity ``Arm64.word32OfBytesLE 2 then
      let xs := w.getAppArgs[0]!; let off := w.getAppArgs[1]!
      if let some h ← tryProveNatLe (← mkNatAdd off (mkNatLit 4)) (← mkListLen xs) then
        let p ← mkAppM ``Carbon.Solvers.leBytes32_word32OfBytesLE_seg #[h]
        let (res, pNorm) ← normalizeList (← inferType p).appArg! elemTy u expandLeBytes128
        return (res, ← mkEqTransOpt p pNorm)
  if e.isAppOfArity ``Arm64.Obj.bytesOfWordLE 1 then
    let w := e.getAppArgs[0]!
    if w.isAppOfArity ``Arm64.Obj.wordOfBytesLE 2 then
      let xs := w.getAppArgs[0]!; let off := w.getAppArgs[1]!
      if let some h ← tryProveNatLe (← mkNatAdd off (mkNatLit 4)) (← mkListLen xs) then
        let p ← mkAppM ``Carbon.Solvers.bytesOfWordLE_wordOfBytesLE_seg #[h]
        let (res, pNorm) ← normalizeList (← inferType p).appArg! elemTy u expandLeBytes128
        return (res, ← mkEqTransOpt p pNorm)
  if e.isAppOfArity ``Arm64.leBytes64 1 then
    let w := e.getAppArgs[0]!
    if w.isAppOfArity ``Arm64.word64OfBytesLE 2 then
      let xs := w.getAppArgs[0]!; let off := w.getAppArgs[1]!
      if let some h ← tryProveNatLe (← mkNatAdd off (mkNatLit 8)) (← mkListLen xs) then
        let p ← mkAppM ``Carbon.Solvers.leBytes64_word64OfBytesLE_seg #[h]
        let (res, pNorm) ← normalizeList (← inferType p).appArg! elemTy u expandLeBytes128
        return (res, ← mkEqTransOpt p pNorm)
  if e.isAppOfArity ``Arm64.leBytes128 1 then
    let w := e.getAppArgs[0]!
    if w.isAppOfArity ``Arm64.word128OfBytesLE 2 then
      let xs := w.getAppArgs[0]!; let off := w.getAppArgs[1]!
      if let some h ← tryProveNatLe (← mkNatAdd off (mkNatLit 16)) (← mkListLen xs) then
        let p ← mkAppM ``Carbon.Solvers.leBytes128_word128OfBytesLE_seg #[h]
        let (res, pNorm) ← normalizeList (← inferType p).appArg! elemTy u expandLeBytes128
        return (res, ← mkEqTransOpt p pNorm)
    if w.isAppOfArity ``HAppend.hAppend 6 then
      let hi := w.getAppArgs[4]!; let lo := w.getAppArgs[5]!
      try
        let p ← mkAppM ``Carbon.Pure.leBytes128_append #[hi, lo]
        let (res, pNorm) ← normalizeList (← inferType p).appArg! elemTy u expandLeBytes128
        return (res, ← mkEqTransOpt p pNorm)
      catch _ => pure ()
    if expandLeBytes128 then
      let p ← mkAppM ``Carbon.Pure.leBytes128_eq_append_leBytes64 #[w]
      let (res, pNorm) ← normalizeList (← inferType p).appArg! elemTy u false
      return (res, ← mkEqTransOpt p pNorm)
  -- Default: atomic base list `e = sliceSeg e 0 e.length`
  let s ← mkSliceSeg e (mkNatLit 0) (← mkListLen e)
  let pSelf ← mkAppM ``Carbon.Solvers.sliceSeg_self #[e]
  let (coal, pCoal) ← coalesceSegs elemTy u #[s]
  return (coal, ← mkEqTransOpt pSelf pCoal)

/-! ## 6. Segment Matching with Common-Partition Refinement (`matchSegs`) -/

/-- Match two individual segments `sL` and `sR`, returning proof `sL.expr = sR.expr`. -/
private partial def matchSingleSeg (sL sR : Seg) : TermElabM (Option Expr) := do
  if sL.expr == sR.expr then
    return some (← mkEqRefl sL.expr)
  match sL.kind, sR.kind with
  | .slice b1 lo1 n1, .slice b2 lo2 n2 =>
    let sameBase ←
      if b1 == b2 then pure true
      else withTransparency .reducible (isDefEq b1 b2)
    if !sameBase then return none
    let some hLo ← tryProveNatEq lo1 lo2 | return none
    let bLen ← mkListLen b1
    let eff1 ← mkNatMin n1 (← mkNatSub bLen lo1)
    let eff2 ← mkNatMin n2 (← mkNatSub bLen lo2)
    let some hN ← tryProveNatEq eff1 eff2 | return none
    let p ← mkAppM ``Carbon.Solvers.sliceSeg_congr #[b1, lo1, n1, lo2, n2, hLo, hN]
    return some p
  | .rep n1 v1, .rep n2 v2 =>
    let some hN ← tryProveNatEq n1 n2 | return none
    let hV? : Option Expr ←
      if v1 == v2 then pure (some (← mkEqRefl v1))
      else if ← withTransparency .reducible (isDefEq v1 v2) then
        pure (some (← mkExpectedTypeHint (← mkEqRefl v1) (← mkEq v1 v2)))
      else tryProveNatProp (← mkEq v1 v2)
    let some hV := hV? | return none
    let p ← mkAppM ``Carbon.Solvers.replicate_congr #[hN, hV]
    return some p
  | .slice b lo n, .rep m v =>
    if let some hm1 ← tryProveNatEq m (mkNatLit 1) then
      if let some hLt ← tryProveNatLt lo (← mkListLen b) then
        let bLen ← mkListLen b
        let eff ← mkNatMin n (← mkNatSub bLen lo)
        let effOne ← mkNatMin (mkNatLit 1) (← mkNatSub bLen lo)
        if let some hn1 ← tryProveNatEq eff effOne then
          let pS1 ← mkAppM ``Carbon.Solvers.sliceSeg_congr #[b, lo, n, lo, mkNatLit 1, ← mkEqRefl lo, hn1]
          let pElem ← mkAppM ``Carbon.Solvers.sliceSeg_one_eq_getElem #[b, hLt]
          let bElem ← mkAppM ``GetElem.getElem #[b, lo, hLt]
          if let some hV ← tryProveNatProp (← mkEq bElem v) then
            let pSing ← mkAppM ``Carbon.Solvers.singleton_eq_replicate #[bElem]
            let pRep ← mkAppM ``Carbon.Solvers.replicate_congr #[← mkEqSymm hm1, hV]
            return some (← mkEqTransOpt (← mkEqTransOpt (← mkEqTransOpt pS1 pElem) pSing) pRep)
    return none
  | .rep _ _, .slice _ _ _ =>
    if let some p ← matchSingleSeg sR sL then
      return some (← mkEqSymm p)
    return none

/-- Split a segment `s` at prefix length `k`, returning `(s1, s2, prf)`. -/
private def splitSegAt (s : Seg) (k : Expr) : TermElabM (Option (Seg × Seg × Expr)) := do
  match s.kind with
  | .slice b lo n =>
    if let some hk ← tryProveNatLe k n then
      let s1 ← mkSliceSeg b lo k
      let s2 ← mkSliceSeg b (← mkNatAdd lo k) (← mkNatSub n k)
      let p ← mkAppM ``Carbon.Solvers.sliceSeg_split #[b, lo, n, k, hk]
      return some (s1, s2, p)
    return none
  | .rep n v =>
    if let some hk ← tryProveNatLe k n then
      let s1 ← mkRepSeg k v
      let s2 ← mkRepSeg (← mkNatSub n k) v
      let p ← mkAppM ``Carbon.Solvers.replicate_split #[n, k, v, hk]
      return some (s1, s2, p)
    return none

/-- Match two coalesced segment arrays `segsL` and `segsR` with common-partition refinement. -/
private partial def matchSegs (elemTy : Expr) (u : Level)
    (segsL segsR : Array Seg) (fuel : Nat := 32) : TermElabM (Option Expr) := do
  if fuel == 0 then return none
  if segsL.isEmpty && segsR.isEmpty then
    return some (← mkEqRefl (mkListNil elemTy u))
  if segsL.isEmpty || segsR.isEmpty then
    return none
  if segsL.size == 1 && segsR.size == 1 then
    return ← matchSingleSeg segsL[0]! segsR[0]!
  let hdL := segsL[0]!; let tlL := segsL.extract 1 segsL.size
  let hdR := segsR[0]!; let tlR := segsR.extract 1 segsR.size
  if let some pHd ← matchSingleSeg hdL hdR then
    if let some pTl ← matchSegs elemTy u tlL tlR (fuel - 1) then
      if tlL.isEmpty && tlR.isEmpty then
        return some pHd
      else if !tlL.isEmpty && !tlR.isEmpty then
        return some (← mkAppM ``Carbon.Solvers.append_congr #[pHd, pTl])
  if let some _ ← tryProveNatLe hdL.lenExpr hdR.lenExpr then
    if !tlL.isEmpty then
      if let some (r1, r2, pSplit) ← splitSegAt hdR hdL.lenExpr then
        if let some pHd ← matchSingleSeg hdL r1 then
          let newR := #[r2] ++ tlR
          if let some pTail ← matchSegs elemTy u tlL newR (fuel - 1) then
            let p1 ← mkAppM ``Carbon.Solvers.append_congr #[pHd, pTail]
            if tlR.isEmpty then
              return some (← mkEqTransOpt p1 (← mkEqSymm pSplit))
            else
              let eTlR ← evalSegs elemTy u tlR
              let pAssoc ← mkAppM ``Carbon.Solvers.append_assoc_symm #[r1.expr, r2.expr, eTlR]
              let pBack ← mkAppM ``Carbon.Solvers.append_congr #[← mkEqSymm pSplit, ← mkEqRefl eTlR]
              return some (← mkEqTransOpt (← mkEqTransOpt p1 pAssoc) pBack)
  if let some _ ← tryProveNatLe hdR.lenExpr hdL.lenExpr then
    if !tlR.isEmpty then
      if let some (l1, l2, pSplit) ← splitSegAt hdL hdR.lenExpr then
        if let some pHd ← matchSingleSeg l1 hdR then
          let newL := #[l2] ++ tlL
          if let some pTail ← matchSegs elemTy u newL tlR (fuel - 1) then
            if tlL.isEmpty then
              let p1 ← mkAppM ``Carbon.Solvers.append_congr #[pHd, pTail]
              return some (← mkEqTransOpt pSplit p1)
            else
              let eTlL ← evalSegs elemTy u tlL
              let pFwd ← mkAppM ``Carbon.Solvers.append_congr #[pSplit, ← mkEqRefl eTlL]
              let pAssoc ← mkAppM ``Carbon.Solvers.append_assoc_eq #[l1.expr, l2.expr, eTlL]
              let pMatch ← mkAppM ``Carbon.Solvers.append_congr #[pHd, pTail]
              return some (← mkEqTransOpt (← mkEqTransOpt pFwd pAssoc) pMatch)
  return none

/-! ## 7. Goal Dispatchers: Length, List Equality, Element Indexing, Extensional Fallback -/

/-- Attempt to prove `lhs = rhs : List α` via piece-table normalization + segment matching. -/
private def solveListEqBySegments (lhs rhs elemTy : Expr) (u : Level) : TermElabM (Option Expr) := do
  let (segsL, pL) ← normalizeList lhs elemTy u false
  let (segsR, pR) ← normalizeList rhs elemTy u false
  traceLog s!"Pass 1: |L|={segsL.size}, |R|={segsR.size}"
  if let some pMid ← matchSegs elemTy u segsL segsR then
    return some (← mkEqTransOpt (← mkEqTransOpt pL pMid) (← mkEqSymm pR))
  if exprHasConst lhs (· == ``Arm64.leBytes128) || exprHasConst rhs (· == ``Arm64.leBytes128) then
    let (segsL2, pL2) ← normalizeList lhs elemTy u true
    let (segsR2, pR2) ← normalizeList rhs elemTy u true
    traceLog s!"Pass 2 (leBytes128 split): |L|={segsL2.size}, |R|={segsR2.size}"
    if let some pMid2 ← matchSegs elemTy u segsL2 segsR2 then
      return some (← mkEqTransOpt (← mkEqTransOpt pL2 pMid2) (← mkEqSymm pR2))
  return none

/-- Reduce a `List.getElem?` expression `xs[i]?` using segment normalization. -/
private partial def reduceGetElem?OnSegs (segs : Array Seg) (idx : Expr) (elemTy : Expr) (u : Level) :
    TermElabM (Option (Expr × Expr)) := do
  if segs.isEmpty then
    let noneE := mkApp (mkConst ``Option.none [u]) elemTy
    let p ← mkAppOptM ``Carbon.Solvers.getElem?_nil_eq #[some elemTy, some idx]
    return some (noneE, p)
  if segs.size == 1 then
    let s := segs[0]!
    match s.kind with
    | .slice b lo n =>
      if let some hLt ← tryProveNatLt idx n then
        let p ← mkAppM ``Carbon.Solvers.sliceSeg_getElem?_of_lt #[b, lo, n, idx, hLt]
        return some ((← inferType p).appArg!, p)
      if let some hGe ← tryProveNatLe n idx then
        let p ← mkAppM ``Carbon.Solvers.sliceSeg_getElem?_of_ge #[b, lo, n, idx, hGe]
        return some ((← inferType p).appArg!, p)
      return none
    | .rep n v =>
      if let some hLt ← tryProveNatLt idx n then
        let rhs ← mkAppM ``Option.some #[v]
        let p ← mkAppM ``Carbon.Solvers.getElem?_replicate_of_lt #[n, v, idx, hLt]
        return some (rhs, p)
      if let some hGe ← tryProveNatLe n idx then
        let noneE := mkApp (mkConst ``Option.none [u]) elemTy
        let p ← mkAppM ``Carbon.Solvers.getElem?_replicate_of_ge #[n, v, idx, hGe]
        return some (noneE, p)
      return none
  let hd := segs[0]!
  let tl := segs.extract 1 segs.size
  let eTl ← evalSegs elemTy u tl
  if let some hLt ← tryProveNatLt idx hd.lenExpr then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLt idx n
    let hLt' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hLt
    let p1 ← mkAppM ``Carbon.Solvers.getElem?_append_left_eq #[hd.expr, eTl, idx, hLt']
    if let some (res, p2) ← reduceGetElem?OnSegs #[hd] idx elemTy u then
      return some (res, ← mkEqTransOpt p1 p2)
    return some ((← inferType p1).appArg!, p1)
  if let some hGe ← tryProveNatLe hd.lenExpr idx then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe n idx
    let hGe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hGe
    let p1 ← mkAppM ``Carbon.Solvers.getElem?_append_right_eq #[hd.expr, eTl, idx, hGe']
    let idx' ← mkNatSub idx hd.lenExpr
    let fn ← mkUnaryLambda `n (mkConst ``Nat) fun n => do
      mkAppM ``GetElem?.getElem? #[eTl, ← mkNatSub idx n]
    let pSub ← mkCongrArg fn hd.lenEq
    let p12 ← mkEqTransOpt p1 pSub
    if let some (res, p2) ← reduceGetElem?OnSegs tl idx' elemTy u then
      return some (res, ← mkEqTransOpt p12 p2)
    return some ((← inferType p12).appArg!, p12)
  return none

/-- Reduce a `List.getD` expression `xs.getD i d` using segment normalization. -/
private partial def reduceGetDOnSegs (segs : Array Seg) (idx d : Expr) (elemTy : Expr) (u : Level) :
    TermElabM (Option (Expr × Expr)) := do
  if segs.isEmpty then
    let p ← mkAppM ``Carbon.Solvers.getD_nil_eq #[idx, d]
    return some (d, p)
  if segs.size == 1 then
    let s := segs[0]!
    match s.kind with
    | .slice b lo n =>
      if let some hLt ← tryProveNatLt idx n then
        let p ← mkAppM ``Carbon.Solvers.sliceSeg_getD_of_lt #[b, lo, n, idx, d, hLt]
        return some ((← inferType p).appArg!, p)
      if let some hGe ← tryProveNatLe n idx then
        let p ← mkAppM ``Carbon.Solvers.sliceSeg_getD_of_ge #[b, lo, n, idx, d, hGe]
        return some ((← inferType p).appArg!, p)
      return none
    | .rep n v =>
      if let some hLt ← tryProveNatLt idx n then
        let p ← mkAppM ``Carbon.Solvers.getD_replicate_of_lt #[n, v, d, idx, hLt]
        return some (v, p)
      if let some hGe ← tryProveNatLe n idx then
        let p ← mkAppM ``Carbon.Solvers.getD_replicate_of_ge #[n, v, d, idx, hGe]
        return some (d, p)
      return none
  let hd := segs[0]!
  let tl := segs.extract 1 segs.size
  let eTl ← evalSegs elemTy u tl
  if let some hLt ← tryProveNatLt idx hd.lenExpr then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLt idx n
    let hLt' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hLt
    let p1 ← mkAppM ``Carbon.Solvers.getD_append_left_eq #[hd.expr, eTl, idx, d, hLt']
    if let some (res, p2) ← reduceGetDOnSegs #[hd] idx d elemTy u then
      return some (res, ← mkEqTransOpt p1 p2)
    return some ((← inferType p1).appArg!, p1)
  if let some hGe ← tryProveNatLe hd.lenExpr idx then
    let pred ← mkUnaryLambda `n (mkConst ``Nat) fun n => mkNatLe n idx
    let hGe' ← mkEqMP (← mkCongrArg pred (← mkEqSymm hd.lenEq)) hGe
    let p1 ← mkAppM ``Carbon.Solvers.getD_append_right_eq #[hd.expr, eTl, idx, d, hGe']
    let idx' ← mkNatSub idx hd.lenExpr
    let fn ← mkUnaryLambda `n (mkConst ``Nat) fun n => do
      mkAppM ``List.getD #[eTl, ← mkNatSub idx n, d]
    let pSub ← mkCongrArg fn hd.lenEq
    let p12 ← mkEqTransOpt p1 pSub
    if let some (res, p2) ← reduceGetDOnSegs tl idx' d elemTy u then
      return some (res, ← mkEqTransOpt p12 p2)
    return some ((← inferType p12).appArg!, p12)
  return none

/-- Try to normalize an indexing expression (`xs.getD i d` or `xs[i]?`) to its atomic target. -/
private def reduceIndexExpr? (e : Expr) : TermElabM (Option (Expr × Expr)) := do
  if let some (xs, idx, d) := matchListGetD? e then
    let xsTy ← inferType xs
    if xsTy.isAppOf ``List then
      let elemTy := xsTy.appArg!
      let u ← getLevel elemTy
      let (segs, pXs) ← normalizeList xs elemTy u
      let fn ← mkUnaryLambda `l xsTy fun l => mkAppM ``List.getD #[l, idx, d]
      let pCongr ← mkCongrArg fn pXs
      if let some (res, pRed) ← reduceGetDOnSegs segs idx d elemTy u then
        return some (res, ← mkEqTransOpt pCongr pRed)
  if e.isAppOfArity ``GetElem?.getElem? 7 then
    let args := e.getAppArgs
    if args[0]!.isAppOf ``List then
      let xs := args[5]!; let idx := args[6]!
      let xsTy ← inferType xs
      let elemTy := xsTy.appArg!
      let u ← getLevel elemTy
      let (segs, pXs) ← normalizeList xs elemTy u
      let fn ← mkUnaryLambda `l xsTy fun l => mkAppM ``GetElem?.getElem? #[l, idx]
      let pCongr ← mkCongrArg fn pXs
      if let some (res, pRed) ← reduceGetElem?OnSegs segs idx elemTy u then
        return some (res, ← mkEqTransOpt pCongr pRed)
  return none

/-- Bounded element-equality solver used for `getElem` goals and `List.ext_getElem` fallback. -/
private partial def solveElemGoal (depth : Nat) : TacticM Unit := do
  if (← getGoals).isEmpty then return
  evalTactic (← `(tactic| try simp only [list_solve_elem, list_solve_len]))
  if (← getGoals).isEmpty then return
  try
    evalTactic (← `(tactic| first | rfl | assumption | omega | (congr 1; omega)))
    return
  catch _ => pure ()
  withMainContext do
    let tgt ← instantiateMVars (← getMainTarget)
    let condOpt := tgt.find? fun sub =>
      sub.isAppOfArity ``ite 5 || sub.isAppOfArity ``dite 5
    if let some condApp := condOpt then
      let c := condApp.getAppArgs[1]!
      if !c.hasLooseBVars then
        if let some hPos ← tryProveNatProp c then
          let hName ← mkFreshUserName `hcond
          let g ← getMainGoal
          let g' ← g.assert hName c hPos
          let (fvar, g'') ← g'.intro1P
          replaceMainGoal [g'']
          let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
          evalTactic (← `(tactic| try simp only [eq_true $idStx:ident, ↓reduceIte, ↓reduceDIte]))
          solveElemGoal depth
          return
        let notC ← mkAppM ``Not #[c]
        if let some hNeg ← tryProveNatProp notC then
          let hName ← mkFreshUserName `hcond
          let g ← getMainGoal
          let g' ← g.assert hName notC hNeg
          let (fvar, g'') ← g'.intro1P
          replaceMainGoal [g'']
          let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
          evalTactic (← `(tactic| try simp only [eq_false $idStx:ident, ↓reduceIte, ↓reduceDIte]))
          solveElemGoal depth
          return
        if depth > 0 then
          let hName ← mkFreshUserName `hsplit
          let g ← getMainGoal
          let decInst ← synthInstance (← mkAppM ``Decidable #[c])
          let splitPrf ← mkAppOptM ``Carbon.Solvers.split_decidable #[some c, some tgt, some decInst]
          let [gPos, gNeg] ← g.apply splitPrf | throwError "list_solve: unexpected split"
          let (fPos, gPos') ← gPos.intro hName
          let (fNeg, gNeg') ← gNeg.intro hName
          replaceMainGoal [gPos', gNeg']
          let idPos := mkIdent ((← gPos'.getDecl).lctx.get! fPos).userName
          let idNeg := mkIdent ((← gNeg'.getDecl).lctx.get! fNeg).userName
          focus do
            evalTactic (← `(tactic| try simp only [eq_true $idPos:ident, ↓reduceIte, ↓reduceDIte]))
            solveElemGoal (depth - 1)
          focus do
            evalTactic (← `(tactic| try simp only [eq_false $idNeg:ident, ↓reduceIte, ↓reduceDIte]))
            solveElemGoal (depth - 1)
          return
    evalTactic (← `(tactic|
      first
      | rfl
      | assumption
      | omega
      | (apply Carbon.Solvers.getElem_idx_congr; omega)
      | (congr 1; first | rfl | omega | (apply Carbon.Solvers.getElem_idx_congr; omega))))

/-- Core `list_solve` tactic (scoped to the main goal via `focus`). -/
def listSolveCore : TacticM Unit := focus do
  let g ← getMainGoal
  g.withContext do
    let tgt ← instantiateMVars (← g.getType)
    -- 1. List equality `lhs = rhs : List α`
    if let some (ty, lhs, rhs) := tgt.eq? then
      let ty ← whnfR ty
      if ty.isAppOf ``List then
        let elemTy := ty.appArg!
        let u ← getLevel elemTy
        if rhs.isAppOf ``List.nil then
          if let some hZero ← tryProveNatEq (← mkListLen lhs) (mkNatLit 0) then
            g.assign (← mkAppM ``Carbon.Solvers.sliceSeg_eq_nil_of_len_zero #[hZero])
            return
        if lhs.isAppOf ``List.nil then
          if let some hZero ← tryProveNatEq (← mkListLen rhs) (mkNatLit 0) then
            g.assign (← mkEqSymm (← mkAppM ``Carbon.Solvers.sliceSeg_eq_nil_of_len_zero #[hZero]))
            return
        if let some prf ← solveListEqBySegments lhs rhs elemTy u then
          g.assign prf
          return
        traceLog "Segment match did not close goal; trying List.ext_getElem fallback"
        if let some hLen ← tryProveNatEq (← mkListLen lhs) (← mkListLen rhs) then
          let saved ← saveState
          try
            let extPrf ← mkAppOptM ``List.ext_getElem #[some elemTy, some lhs, some rhs, some hLen]
            let [gElem] ← g.apply extPrf | throwError "list_solve: unexpected List.ext_getElem subgoals"
            let (_, gElem') ← gElem.introN 3 [`_idx, `_hi1, `_hi2]
            replaceMainGoal [gElem']
            solveElemGoal 4
            if (← getGoals).isEmpty then
              return
            let nGoals := (← getGoals).length
            restoreState saved
            traceLog s!"ext fallback left {nGoals} goals"
          catch e =>
            let msg ← e.toMessageData.toString
            restoreState saved
            traceLog s!"ext fallback exception: {msg}"
        throwError "list_solve: could not prove list equality\n  LHS: {lhs}\n  RHS: {rhs}"
      -- 2. Element indexing equality (`getD`, `getElem?`, `getElem`)
      let lhsRed ← reduceIndexExpr? lhs
      let rhsRed ← reduceIndexExpr? rhs
      if lhsRed.isSome || rhsRed.isSome then
        let (lhs', pL) := lhsRed.getD (lhs, ← mkEqRefl lhs)
        let (rhs', pR) := rhsRed.getD (rhs, ← mkEqRefl rhs)
        let newEq ← mkEq lhs' rhs'
        if lhs' == rhs' then
          g.assign (← mkEqTransOpt pL (← mkEqSymm pR))
          return
        if let some pMid ← tryProveNatProp newEq then
          g.assign (← mkEqTransOpt (← mkEqTransOpt pL pMid) (← mkEqSymm pR))
          return
        if let some (b1, i1, d1) := matchListGetD? lhs' then
          if let some (b2, i2, d2) := matchListGetD? rhs' then
            if (← isDefEq b1 b2) && (← isDefEq d1 d2) then
              if let some hIdx ← tryProveNatEq i1 i2 then
                let fn ← mkUnaryLambda `k (mkConst ``Nat) fun k => mkAppM ``List.getD #[b1, k, d1]
                let pMid ← mkCongrArg fn hIdx
                g.assign (← mkEqTransOpt (← mkEqTransOpt pL pMid) (← mkEqSymm pR))
                return
        if lhs'.isAppOfArity ``GetElem?.getElem? 7 && rhs'.isAppOfArity ``GetElem?.getElem? 7 then
          let a1 := lhs'.getAppArgs; let a2 := rhs'.getAppArgs
          if (← isDefEq a1[5]! a2[5]!) then
            if let some hIdx ← tryProveNatEq a1[6]! a2[6]! then
              let fn ← mkUnaryLambda `k (mkConst ``Nat) fun k => mkAppM ``GetElem?.getElem? #[a1[5]!, k]
              let pMid ← mkCongrArg fn hIdx
              g.assign (← mkEqTransOpt (← mkEqTransOpt pL pMid) (← mkEqSymm pR))
              return
      if exprHasConst lhs (fun c => c == ``GetElem.getElem || c == ``GetElem?.getElem? || c == ``List.getD) ||
         exprHasConst rhs (fun c => c == ``GetElem.getElem || c == ``GetElem?.getElem? || c == ``List.getD) then
        let saved ← saveState
        try
          solveElemGoal 4
          if (← getGoals).isEmpty then
            return
          restoreState saved
        catch _ =>
          restoreState saved
    -- 3. `xs ≠ []` / `¬ (xs = [])` via `0 < xs.length`
    let neSides? : Option (Expr × Expr × Expr) :=
      if let some (ty, lhs, rhs) := tgt.ne? then
        some (ty, lhs, rhs)
      else if let some inner := tgt.not? then
        inner.eq?
      else none
    if let some (ty, lhs, rhs) := neSides? then
      let ty ← whnfR ty
      if ty.isAppOf ``List then
        if rhs.isAppOf ``List.nil then
          if let some hPos ← tryProveNatLt (mkNatLit 0) (← mkListLen lhs) then
            g.assign (← mkAppM ``Carbon.Solvers.list_ne_nil_of_len_pos #[hPos])
            return
        if lhs.isAppOf ``List.nil then
          if let some hPos ← tryProveNatLt (mkNatLit 0) (← mkListLen rhs) then
            let hNe ← mkAppM ``Carbon.Solvers.list_ne_nil_of_len_pos #[hPos]
            g.assign (← mkAppM ``Ne.symm #[hNe])
            return
    -- 4. Length / `Nat` arithmetic goals involving `List.length`
    if let some prf ← tryProveNatProp tgt then
      g.assign prf
      return
    throwError "list_solve: could not close goal\n  {tgt}"

/-- Normalize `List` expressions and lengths in the current goal without failing if unclosed. -/
def listNormCore : TacticM Unit := do
  let g ← getMainGoal
  g.withContext do
    let tgt ← instantiateMVars (← g.getType)
    if let some (ty, lhs, rhs) := tgt.eq? then
      let ty ← whnfR ty
      if ty.isAppOf ``List then
        let elemTy := ty.appArg!
        let u ← getLevel elemTy
        let (segsL, pL) ← normalizeList lhs elemTy u
        let (segsR, pR) ← normalizeList rhs elemTy u
        let lhs' ← evalSegs elemTy u segsL
        let rhs' ← evalSegs elemTy u segsR
        let newTarget ← mkEq lhs' rhs'
        let newGoal ← mkFreshExprSyntheticOpaqueMVar newTarget
        let prf ← mkEqTransOpt (← mkEqTransOpt pL newGoal) (← mkEqSymm pR)
        g.assign prf
        replaceMainGoal [newGoal.mvarId!]
        return
    evalTactic (← `(tactic| try simp only [list_solve_len]))

/-- Deterministic piece-table solver for `List` / byte-slice equality, length, `readSlice`/`writeSlice`,
    `set`, `replicate`, `map`, indexing (`[i]`/`[i]?`/`getD`), and `leBytes*`↔`word*OfBytesLE`.
    Optionally accepts `[def1, def2, ...]` to `dsimp only` before solving. -/
syntax (name := listSolveTac) "list_solve" (" [" ident,* "]")? : tactic

elab_rules : tactic
  | `(tactic| list_solve) => listSolveCore
  | `(tactic| list_solve [$ids,*]) => do
    for id in ids.getElems do
      evalTactic (← `(tactic| try dsimp only [$id:ident]))
    listSolveCore

/-- Normalize `List` expressions to coalesced `sliceSeg`/`replicate` form or simplify `List.length`. -/
elab "list_norm" : tactic => listNormCore

end Carbon.Solvers
