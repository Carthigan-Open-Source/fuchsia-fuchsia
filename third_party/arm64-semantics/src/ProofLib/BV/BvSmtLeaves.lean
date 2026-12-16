/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.BvSmtEncode
public meta import Lean
public meta import ProofLib.BV.BvSmtEncode
public meta import ProofLib.BV.KernelSat

/-!
# Theory Leaf & Term Reconstruction for `bv_smt` (`ProofLib.BV.BvSmtLeaves`)

- **Layer / Role**: Untrusted proof-certificate leaf reconstructor (`ProofLib:Proof`, zero TCB
  edits, strictly `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`).
- **Purpose**:
  1. Reconstructs the `bv-smt` `TermDb` DAG into Lean `Expr`s in a single `O(|terms|)` pass.
  2. Reconstructs all theory leaf rules (`EufConflict`, `ModLin`, `BitwiseEq`, `BitSlice`,
     `KnownBitsDisjoint`, `KnownBitsLeaf`, `LiaFarkas`, `IntDivModEuclid`, `IntSplit`,
     `IntTrichotomy`, `BvRewrite`, `BvBitblastLeaf`) into direct kernel-checked proof terms.
-/

set_option autoImplicit false

public meta section

namespace ProofLib.BV.BvSmt

open Lean Meta Elab Tactic
open ProofLib.BV.CertCheck
open ProofLib.BV.BitSliceCert
open ProofLib.BV.BvSmtLemmas

/-! ## 1. Term Reconstruction & CPS Clause Types -/

structure TermTable where
  exprs : Array Expr
  sorts : Array CertSort
  kinds : Array CertTermKind

def mkIntLit (n : Int) : Expr :=
  if n ≥ 0 then
    mkApp (mkConst ``Int.ofNat) (mkNatLit n.toNat)
  else
    mkApp (mkConst ``Int.negSucc) (mkNatLit (n.natAbs - 1))

def mkBvLit (w n : Nat) : Expr :=
  mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit w) (mkNatLit (n % (2 ^ w)))

def mkPosExpr (p : Pos) : Expr :=
  match p with
  | .one => mkConst ``Pos.one
  | .b0 q => mkApp (mkConst ``Pos.b0) (mkPosExpr q)
  | .b1 q => mkApp (mkConst ``Pos.b1) (mkPosExpr q)

def mkFalseExpr : Expr := mkConst ``False

/-- CPS positive proposition of literal `L`: `P` if `L.pos`, `P → False` if `!L.pos`. -/
def litPosProp (tt : TermTable) (l : CertLit) : Expr :=
  let p := tt.exprs[l.term]!
  if l.pos then p else mkForall `_ .default p mkFalseExpr

/-- CPS negated proposition of literal `L`: `P → False` if `L.pos`, `P` if `!L.pos`. -/
def litNegProp (tt : TermTable) (l : CertLit) : Expr :=
  let p := tt.exprs[l.term]!
  if l.pos then mkForall `_ .default p mkFalseExpr else p

/-- CPS refutation type for clause `[L_0, ..., L_{k-1}]`:
    `negProp(L_0) → ... → negProp(L_{k-1}) → False`. -/
def clauseType (tt : TermTable) (cl : Array CertLit) : Expr :=
  cl.foldr (fun l acc => mkForall `_ .default (litNegProp tt l) acc) mkFalseExpr

/-- Build `fun (h_0 : negProp(L_0)) ... (h_{k-1} : negProp(L_{k-1})) => body` where `body`
    is constructed with the introduced `FVarId`s in context. -/
def withClauseLam (tt : TermTable) (cl : Array CertLit)
    (k : Array Expr → MetaM Expr) : MetaM Expr := do
  let rec go (i : Nat) (acc : Array Expr) : MetaM Expr := do
    if h : i < cl.size then
      let dom := litNegProp tt cl[i]
      withLocalDeclD ((`_h).appendIndexAfter i) dom fun fvar => do
        let body ← go (i + 1) (acc.push fvar)
        mkLambdaFVars #[fvar] body
    else
      k acc
  go 0 #[]

/-- Construct a `Prop` `if c then t else e` using `Classical.propDecidable`. -/
private def mkPropIte (ty c t e : Expr) : MetaM Expr := do
  let dec := mkApp (mkConst ``Classical.propDecidable) c
  let u ← getLevel ty
  return mkApp5 (mkConst ``ite [u]) ty c dec t e

/-- Reconstruct all terms in `cert.terms` in ascending `id` order. -/
def reconstructTerms (cert : ProofCert) (enc : EncodedGoal) : MetaM TermTable := do
  let mut maxId : Nat := 0
  for (id, _, _) in cert.terms do
    if id > maxId then maxId := id
  let n := maxId + 1
  let mut exprs : Array Expr := Array.replicate n (mkConst ``True)
  let mut sorts : Array CertSort := Array.replicate n .bool
  let mut kinds : Array CertTermKind := Array.replicate n (.boolConst true)
  let sorted := cert.terms.qsort (fun a b => a.1 < b.1)
  for (id, sort, kind) in sorted do
    sorts := sorts.set! id sort
    kinds := kinds.set! id kind
    let e ← match kind with
      | .boolConst true => pure (mkConst ``True)
      | .boolConst false => pure (mkConst ``False)
      | .intConst v => pure (mkIntLit v)
      | .bvConst w v => pure (mkBvLit w v)
      | .var name _ =>
        match enc.varExprs.get? name with
        | some (ve, _) => pure ve
        | none => throwError "bv_smt: unknown certificate variable `{name}`"
      | .ufApp name args _ =>
        match enc.ufExprs.get? name with
        | some fn =>
          let argExprs := args.map fun a => exprs[a]!
          pure (mkAppN fn argExprs)
        | none => throwError "bv_smt: unknown certificate UF `{name}`"
      | .not a => pure (mkApp (mkConst ``Not) exprs[a]!)
      | .and xs =>
        if xs.isEmpty then pure (mkConst ``True)
        else
          let mut acc := exprs[xs.back!]!
          for i in [0 : xs.size - 1] do
            let idx := xs.size - 2 - i
            acc := mkApp2 (mkConst ``And) exprs[xs[idx]!]! acc
          pure acc
      | .or xs =>
        if xs.isEmpty then pure (mkConst ``False)
        else
          let mut acc := exprs[xs.back!]!
          for i in [0 : xs.size - 1] do
            let idx := xs.size - 2 - i
            acc := mkApp2 (mkConst ``Or) exprs[xs[idx]!]! acc
          pure acc
      | .implies a b => pure (mkForall `_ .default exprs[a]! exprs[b]!)
      | .xor a b =>
        let ea := exprs[a]!
        let eb := exprs[b]!
        pure (mkApp2 (mkConst ``Or)
          (mkApp2 (mkConst ``And) ea (mkApp (mkConst ``Not) eb))
          (mkApp2 (mkConst ``And) eb (mkApp (mkConst ``Not) ea)))
      | .eq a b => mkEq exprs[a]! exprs[b]!
      | .ite c t f =>
        let ty ← inferType exprs[t]!
        mkPropIte ty exprs[c]! exprs[t]! exprs[f]!
      | .intAdd xs =>
        if xs.isEmpty then pure (mkIntLit 0)
        else
          let mut acc := exprs[xs[0]!]!
          for i in [1 : xs.size] do
            acc ← mkAppM ``HAdd.hAdd #[acc, exprs[xs[i]!]!]
          pure acc
      | .intSub a b => mkAppM ``HSub.hSub #[exprs[a]!, exprs[b]!]
      | .intNeg a => mkAppM ``Neg.neg #[exprs[a]!]
      | .intMul xs =>
        if xs.isEmpty then pure (mkIntLit 1)
        else
          let mut acc := exprs[xs[0]!]!
          for i in [1 : xs.size] do
            acc ← mkAppM ``HMul.hMul #[acc, exprs[xs[i]!]!]
          pure acc
      | .intDiv a b => pure (mkApp2 (mkConst ``Int.ediv) exprs[a]! exprs[b]!)
      | .intMod a b => pure (mkApp2 (mkConst ``Int.emod) exprs[a]! exprs[b]!)
      | .intLt a b => mkAppM ``LT.lt #[exprs[a]!, exprs[b]!]
      | .intLe a b => mkAppM ``LE.le #[exprs[a]!, exprs[b]!]
      | .bvAdd a b => mkAppM ``HAdd.hAdd #[exprs[a]!, exprs[b]!]
      | .bvSub a b => mkAppM ``HSub.hSub #[exprs[a]!, exprs[b]!]
      | .bvNeg a => mkAppM ``Neg.neg #[exprs[a]!]
      | .bvMul a b => mkAppM ``HMul.hMul #[exprs[a]!, exprs[b]!]
      | .bvUDiv a b => mkAppM ``HDiv.hDiv #[exprs[a]!, exprs[b]!]
      | .bvURem a b => mkAppM ``HMod.hMod #[exprs[a]!, exprs[b]!]
      | .bvSDiv a b => mkAppM ``BitVec.sdiv #[exprs[a]!, exprs[b]!]
      | .bvSRem a b => mkAppM ``BitVec.srem #[exprs[a]!, exprs[b]!]
      | .bvSMod a b => mkAppM ``BitVec.smod #[exprs[a]!, exprs[b]!]
      | .bvAnd a b => mkAppM ``HAnd.hAnd #[exprs[a]!, exprs[b]!]
      | .bvOr a b => mkAppM ``HOr.hOr #[exprs[a]!, exprs[b]!]
      | .bvXor a b => mkAppM ``HXor.hXor #[exprs[a]!, exprs[b]!]
      | .bvNot a => mkAppM ``Complement.complement #[exprs[a]!]
      | .bvShl a b =>
        match kinds[b]! with
        | .bvConst _ k => mkAppM ``HShiftLeft.hShiftLeft #[exprs[a]!, mkNatLit k]
        | _ => mkAppM ``HShiftLeft.hShiftLeft #[exprs[a]!, exprs[b]!]
      | .bvLShr a b =>
        match kinds[b]! with
        | .bvConst _ k => mkAppM ``HShiftRight.hShiftRight #[exprs[a]!, mkNatLit k]
        | _ => mkAppM ``HShiftRight.hShiftRight #[exprs[a]!, exprs[b]!]
      | .bvAShr a b =>
        match kinds[b]! with
        | .bvConst _ k => mkAppM ``BitVec.sshiftRight #[exprs[a]!, mkNatLit k]
        | _ => mkAppM ``BitVec.sshiftRight' #[exprs[a]!, exprs[b]!]
      | .bvConcat a b => mkAppM ``HAppend.hAppend #[exprs[a]!, exprs[b]!]
      | .bvExtract hi lo x =>
        let len := hi - lo + 1
        mkAppM ``BitVec.extractLsb' #[mkNatLit lo, mkNatLit len, exprs[x]!]
      | .bvZeroExt k x =>
        let .bv wx := sorts[x]! | throwError "bv_smt: BvZeroExt on non-BV"
        mkAppM ``BitVec.setWidth #[mkNatLit (wx + k), exprs[x]!]
      | .bvSignExt k x =>
        let .bv wx := sorts[x]! | throwError "bv_smt: BvSignExt on non-BV"
        mkAppM ``BitVec.signExtend #[mkNatLit (wx + k), exprs[x]!]
      | .bvRotL r x => mkAppM ``BitVec.rotateLeft #[exprs[x]!, mkNatLit r]
      | .bvRotR r x => mkAppM ``BitVec.rotateRight #[exprs[x]!, mkNatLit r]
      | .bvULt a b => mkAppM ``LT.lt #[exprs[a]!, exprs[b]!]
      | .bvULe a b => mkAppM ``LE.le #[exprs[a]!, exprs[b]!]
      | .bvSLt a b =>
        let slt ← mkAppM ``BitVec.slt #[exprs[a]!, exprs[b]!]
        mkEq slt (mkConst ``Bool.true)
      | .bvSLe a b =>
        let sle ← mkAppM ``BitVec.sle #[exprs[a]!, exprs[b]!]
        mkEq sle (mkConst ``Bool.true)
      | .bv2Nat a =>
        let toNat ← mkAppM ``BitVec.toNat #[exprs[a]!]
        pure (mkApp (mkConst ``Int.ofNat) toNat)
      | .int2Bv w x => pure (mkApp2 (mkConst ``BitVec.ofInt) (mkNatLit w) exprs[x]!)
    exprs := exprs.set! id e
  return { exprs, sorts, kinds }

/-! ## 2. Ground Equality / Decision Helper (Strictly Kernel-Checked) -/

/-- Prove a closed ground `Prop` via `rfl` or `decide +kernel` (zero `ofReduceBool`). -/
def proveGroundProp (prop : Expr) : MetaM Expr := do
  -- Fast path: `a = b` by `rfl`.
  match_expr prop with
  | Eq ty a b =>
    if ← isDefEq a b then
      return ← mkEqRefl a
    let _ := ty
  | _ => pure ()
  let decInst ← synthInstance (mkApp (mkConst ``Decidable) prop)
  let eqTrue ← mkEqRefl (mkConst ``Bool.true)
  let decideExpr := mkApp2 (mkConst ``decide) prop decInst
  if ← isDefEq decideExpr (mkConst ``Bool.true) then
    return mkApp3 (mkConst ``of_decide_eq_true) prop decInst eqTrue
  throwError "bv_smt: ground Prop did not reduce to true: {prop}"

/-- Build a `PosMap α` expression from `(Pos × Expr)` bindings. -/
private def insertPosMapExpr (ty dflt : Expr) (p : Pos) (val mapExpr : Expr) : Expr :=
  match p with
  | .one =>
    match_expr mapExpr with
    | PosMap.empty _ =>
      mkApp4 (mkConst ``PosMap.node) ty val (mkApp (mkConst ``PosMap.empty) ty)
        (mkApp (mkConst ``PosMap.empty) ty)
    | PosMap.node _ _ l r => mkApp4 (mkConst ``PosMap.node) ty val l r
    | _ =>
      mkApp4 (mkConst ``PosMap.node) ty val (mkApp (mkConst ``PosMap.empty) ty)
        (mkApp (mkConst ``PosMap.empty) ty)
  | .b0 q =>
    match_expr mapExpr with
    | PosMap.empty _ =>
      let l := insertPosMapExpr ty dflt q val (mkApp (mkConst ``PosMap.empty) ty)
      mkApp4 (mkConst ``PosMap.node) ty dflt l (mkApp (mkConst ``PosMap.empty) ty)
    | PosMap.node _ v l r =>
      mkApp4 (mkConst ``PosMap.node) ty v (insertPosMapExpr ty dflt q val l) r
    | _ =>
      let l := insertPosMapExpr ty dflt q val (mkApp (mkConst ``PosMap.empty) ty)
      mkApp4 (mkConst ``PosMap.node) ty dflt l (mkApp (mkConst ``PosMap.empty) ty)
  | .b1 q =>
    match_expr mapExpr with
    | PosMap.empty _ =>
      let r := insertPosMapExpr ty dflt q val (mkApp (mkConst ``PosMap.empty) ty)
      mkApp4 (mkConst ``PosMap.node) ty dflt (mkApp (mkConst ``PosMap.empty) ty) r
    | PosMap.node _ v l r =>
      mkApp4 (mkConst ``PosMap.node) ty v l (insertPosMapExpr ty dflt q val r)
    | _ =>
      let r := insertPosMapExpr ty dflt q val (mkApp (mkConst ``PosMap.empty) ty)
      mkApp4 (mkConst ``PosMap.node) ty dflt (mkApp (mkConst ``PosMap.empty) ty) r

/-- Build `fun (p : Pos) => posLookup dflt p mapExpr` of type `Pos → ty`. -/
private def mkPosEnvFn (ty dflt : Expr) (entries : Array (Pos × Expr)) : Expr :=
  let emptyMap := mkApp (mkConst ``PosMap.empty) ty
  let mapExpr := entries.foldl (fun acc (p, v) => insertPosMapExpr ty dflt p v acc) emptyMap
  mkLambda `p .default (mkConst ``Pos)
    (mkApp4 (mkConst ``posLookup) ty dflt (mkBVar 0) mapExpr)

/-- Build a balanced `BTree α` expression from an array of leaf expressions. -/
private partial def mkBalancedBTree (ty : Expr) (items : Array Expr) (lo hi : Nat) : Expr :=
  if lo ≥ hi then
    mkApp (mkConst ``BTree.empty) ty
  else if lo + 1 == hi then
    mkApp2 (mkConst ``BTree.leaf) ty items[lo]!
  else
    let mid := lo + (hi - lo) / 2
    let l := mkBalancedBTree ty items lo mid
    let r := mkBalancedBTree ty items mid hi
    mkApp3 (mkConst ``BTree.node) ty l r

/-! ## 3. `EufConflict` Reconstructor -/

/-- Fallback congruence solver for dependent applications (e.g. differing `Decidable` / proof args)
    using `argEqs` as targeted rewrites. -/
private def mkCongFallback (lhs rhs : Expr) (argEqs : Array Expr) : MetaM (Option Expr) := do
  try
    let eqTy ← mkEq lhs rhs
    let mvar ← mkFreshExprMVar eqTy
    let mut g := mvar.mvarId!
    let mut eqFVars : Array FVarId := #[]
    for i in [0 : argEqs.size] do
      let (fv, g') ← g.note ((`_heq).appendIndexAfter i) argEqs[i]!
      eqFVars := eqFVars.push fv
      g := g'
    let gs ← Term.TermElabM.run' (Tactic.run g (do
      let mut s : SimpTheorems := {}
      for fv in eqFVars do
        -- Never add reflexive `a = a` hypotheses to `SimpTheorems` (would loop infinitely).
        let ty ← fv.getType
        let isRefl ← match_expr ty with
          | Eq _ a b => pure (a == b)
          | _ => pure false
        if !isRefl then
          s ← s.add (.fvar fv) #[] (Expr.fvar fv)
      let ctx ← Simp.mkContext (config := { maxSteps := 500 })
        (simpTheorems := #[s]) (congrTheorems := ← getSimpCongrTheorems)
      let (g?, _) ← simpTarget (← getMainGoal) ctx
      match g? with
      | none => setGoals []
      | some g' =>
        setGoals [g']
        evalTactic (← `(tactic| first | rfl | (congr; all_goals first | rfl | apply Subsingleton.elim)))))
    if gs.isEmpty then
      let pf ← instantiateMVars mvar
      if !pf.hasExprMVar then
        return some pf
  catch _ =>
    pure ()
  return none

/-- Fast structural/reducible equality check for EUF congruence (never unfolds `BitVec.signExtend`
    or other semireducible arithmetic definitions during structural alignment). -/
private def isCongSame (a b : Expr) : MetaM Bool := do
  if a == b then return true
  withTransparency .reducible (isDefEq a b)

/-- Build a congruence proof `lhs = rhs` given `argEqs` proving each child pair equal. -/
private partial def mkCongProof (lhs rhs : Expr) (argEqs : Array Expr) : MetaM Expr := do
  if ← isCongSame lhs rhs then
    return ← mkEqRefl lhs
  -- Check if any `argEq` directly proves `lhs = rhs`.
  for h in argEqs do
    let ty ← inferType h
    match_expr ty with
    | Eq _ a b =>
      if (← isCongSame a lhs) && (← isCongSame b rhs) then return h
      if (← isCongSame b lhs) && (← isCongSame a rhs) then return ← mkEqSymm h
    | _ => pure ()
  -- Handle `Prop` / `Decidable` / any `Subsingleton` argument pair with matching types.
  let tyL ← inferType lhs
  let tyR ← inferType rhs
  if ← isCongSame tyL tyR then
    if let some inst ← synthInstance? (← mkAppM ``Subsingleton #[tyL]) then
      return ← mkAppOptM ``Subsingleton.elim #[some tyL, some inst, some lhs, some rhs]
  -- Special-case `ite` with possibly differing condition & `Decidable` instances.
  if lhs.isAppOfArity ``ite 5 && rhs.isAppOfArity ``ite 5 then
    let ty := lhs.getArg! 0
    if ← isCongSame ty (rhs.getArg! 0) then
      let c1 := lhs.getArg! 1; let d1 := lhs.getArg! 2; let t1 := lhs.getArg! 3; let e1 := lhs.getArg! 4
      let c2 := rhs.getArg! 1; let d2 := rhs.getArg! 2; let t2 := rhs.getArg! 3; let e2 := rhs.getArg! 4
      let hc ← mkCongProof c1 c2 argEqs
      let ht ← mkCongProof t1 t2 argEqs
      let he ← mkCongProof e1 e2 argEqs
      let u ← getLevel ty
      return mkAppN (mkConst ``ite_congr_smt [u]) #[ty, c1, c2, d1, d2, t1, t2, e1, e2, hc, ht, he]
  -- Handle non-dependent implication `a1 → b1 = a2 → b2`.
  match lhs, rhs with
  | .forallE _ d1 b1 _, .forallE _ d2 b2 _ =>
    if !b1.hasLooseBVars && !b2.hasLooseBVars && (← isProp d1) && (← isProp d2) then
      let hd ← mkCongProof d1 d2 argEqs
      let hb ← mkCongProof b1 b2 argEqs
      return mkApp6 (mkConst ``imp_congr_smt) d1 d2 b1 b2 hd hb
  | _, _ => pure ()
  -- Recurse structurally on `Expr.app`.
  match lhs, rhs with
  | .app f1 a1, .app f2 a2 =>
    try
      let fSame ← isCongSame f1 f2
      let aSame ← isCongSame a1 a2
      if fSame && aSame then
        return ← mkEqRefl lhs
      else if fSame then
        let ha ← mkCongProof a1 a2 argEqs
        return ← mkCongrArg f1 ha
      else if aSame then
        let hf ← mkCongProof f1 f2 argEqs
        return ← mkCongrFun hf a1
      else
        let hf ← mkCongProof f1 f2 argEqs
        let ha ← mkCongProof a1 a2 argEqs
        return ← mkCongr hf ha
    catch _ =>
      if let some pf ← mkCongFallback lhs rhs argEqs then
        return pf
      throwError "bv_smt: EufConflict Cong could not align `{lhs}` and `{rhs}`"
  | _, _ =>
    if let some pf ← mkCongFallback lhs rhs argEqs then
      return pf
    throwError "bv_smt: EufConflict Cong could not align `{lhs}` and `{rhs}`"

def reconstructEufConflict (tt : TermTable) (cl : Array CertLit)
    (steps : Array CertEufStep) : MetaM Expr := do
  withClauseLam tt cl fun hyps => do
    -- Index negated equality hypotheses `(a, b) ↦ proof : a = b`.
    let findAssumedEq (lhs rhs : Nat) : MetaM Expr := do
      for i in [0 : cl.size] do
        let l := cl[i]!
        if !l.pos then
          if let .eq a b := tt.kinds[l.term]! then
            if a == lhs && b == rhs then return hyps[i]!
            if a == rhs && b == lhs then return ← mkEqSymm hyps[i]!
      throwError "bv_smt: EufConflict missing AssumedEq ({lhs}, {rhs})"
    let mut derived : Array (Nat × Nat × Expr) := Array.mkEmpty steps.size
    for s in steps do
      let entry ← match s with
        | .refl t => pure (t, t, ← mkEqRefl tt.exprs[t]!)
        | .assumedEq lhs rhs => pure (lhs, rhs, ← findAssumedEq lhs rhs)
        | .symm i =>
          let (a, b, h) := derived[i]!
          pure (b, a, ← mkEqSymm h)
        | .trans i j =>
          let (a, _, h1) := derived[i]!
          let (_, c, h2) := derived[j]!
          pure (a, c, ← mkEqTrans h1 h2)
        | .cong lhs rhs argSteps =>
          let argEqs := argSteps.map fun si => derived[si]!.2.2
          let h ← mkCongProof tt.exprs[lhs]! tt.exprs[rhs]! argEqs
          pure (lhs, rhs, h)
      derived := derived.push entry
    let (fl, fr, fproof) := derived.back!
    for i in [0 : cl.size] do
      let l := cl[i]!
      if l.pos then
        if let .eq a b := tt.kinds[l.term]! then
          if a == fl && b == fr then
            return mkApp hyps[i]! fproof
          if a == fr && b == fl then
            return mkApp hyps[i]! (← mkEqSymm fproof)
    throwError "bv_smt: EufConflict conclusion not found in clause"

/-! ## 4. `LiaFarkas` Reconstructor (`CertCheck.checkFarkas_sound`) -/

private structure LinBuildState where
  termToPos : Std.HashMap Nat Pos := {}
  entries : Array (Pos × Expr) := #[]

private abbrev LinM := StateRefT LinBuildState MetaM

private def internLinVar (tt : TermTable) (tid : Nat) : LinM Pos := do
  let st ← get
  if let some p := st.termToPos.get? tid then
    return p
  let p := Pos.ofNat st.entries.size
  modify fun s => {
    termToPos := s.termToPos.insert tid p
    entries := s.entries.push (p, tt.exprs[tid]!)
  }
  return p

/-- Evaluate a constant linear integer term in `tt` (matching `lia.rs` `linearize_int_memo`). -/
private partial def evalConstIntLin? (tt : TermTable) (tid : Nat) : Option Int :=
  match tt.kinds[tid]! with
  | .intConst n => some n
  | .intNeg a => do return -(← evalConstIntLin? tt a)
  | .intSub a b => do return (← evalConstIntLin? tt a) - (← evalConstIntLin? tt b)
  | .intAdd xs => do
    let mut acc : Int := 0
    for x in xs do
      acc := acc + (← evalConstIntLin? tt x)
    return acc
  | .intMul xs => do
    let mut prod : Int := 1
    for x in xs do
      prod := prod * (← evalConstIntLin? tt x)
    return prod
  | _ => none

/-- Classify an n-ary `.intMul xs` into:
    - `.inl constProd` (0 non-constant factors, or product with a constant `0`),
    - `.inr (some (ncIdx, constProd))` (exactly 1 non-constant factor at `ncIdx`),
    - `.inr none` (nonlinear: ≥ 2 non-constant factors). -/
private def classifyIntMul (tt : TermTable) (xs : Array Nat) :
    Sum Int (Option (Nat × Int)) := Id.run do
  let mut constProd : Int := 1
  let mut ncIdx? : Option Nat := none
  let mut nonlinear := false
  for i in [0 : xs.size] do
    match evalConstIntLin? tt xs[i]! with
    | some c => constProd := constProd * c
    | none =>
      if ncIdx?.isNone then
        ncIdx? := some i
      else
        nonlinear := true
        break
  if nonlinear then
    return .inr none
  match ncIdx? with
  | none => return .inl constProd
  | some idx =>
    if constProd == 0 then
      return .inr (some (idx, 0))
    else
      return .inr (some (idx, constProd))

/-- Build a `LinExpr` AST (as a Lean `Expr`) AND a proof `ast.eval env = tt.exprs[tid]` (or `none`
    if definitionally equal). Returning `(astExpr, eqProof? : Option Expr)`. -/
private partial def buildIntLinAst (tt : TermTable) (envFn : Expr) (tid : Nat) :
    LinM (Expr × Option Expr) := do
  let mkEval (ast : Expr) : Expr := mkApp2 (mkConst ``LinExpr.eval) envFn ast
  let combineBin (opConst : Name) (linCtor : Name) (a b : Nat) : LinM (Expr × Option Expr) := do
    let (astA, eqA?) ← buildIntLinAst tt envFn a
    let (astB, eqB?) ← buildIntLinAst tt envFn b
    let ast := mkApp2 (mkConst linCtor) astA astB
    if eqA?.isNone && eqB?.isNone then
      return (ast, none)
    let pA ← match eqA? with | some h => pure h | none => mkEqRefl tt.exprs[a]!
    let pB ← match eqB? with | some h => pure h | none => mkEqRefl tt.exprs[b]!
    let appExpr ← mkAppM opConst #[mkEval astA, mkEval astB]
    let opHead := appExpr.appFn!.appFn!
    let pf ← mkCongr (← mkCongrArg opHead pA) pB
    return (ast, some pf)
  match tt.kinds[tid]! with
  | .intConst n =>
    return (mkApp (mkConst ``LinExpr.const) (mkIntLit n), none)
  | .intNeg a =>
    let (astA, eqA?) ← buildIntLinAst tt envFn a
    let ast := mkApp (mkConst ``LinExpr.neg) astA
    match eqA? with
    | none => return (ast, none)
    | some pA =>
      let negApp ← mkAppM ``Neg.neg #[mkEval astA]
      let pf ← mkCongrArg negApp.appFn! pA
      return (ast, some pf)
  | .intSub a b => combineBin ``HSub.hSub ``LinExpr.sub a b
  | .intAdd xs =>
    if xs.isEmpty then
      return (mkConst ``LinExpr.zero, none)
    let (ast0, eq0?) ← buildIntLinAst tt envFn xs[0]!
    let mut ast := ast0
    let mut eq? := eq0?
    let mut curExpr := tt.exprs[xs[0]!]!
    for i in [1 : xs.size] do
      let (astI, eqI?) ← buildIntLinAst tt envFn xs[i]!
      let nextAst := mkApp2 (mkConst ``LinExpr.add) ast astI
      let nextExpr ← mkAppM ``HAdd.hAdd #[curExpr, tt.exprs[xs[i]!]!]
      if eq?.isSome || eqI?.isSome then
        let pL ← match eq? with | some h => pure h | none => mkEqRefl curExpr
        let pR ← match eqI? with | some h => pure h | none => mkEqRefl tt.exprs[xs[i]!]!
        let addApp ← mkAppM ``HAdd.hAdd #[mkEval ast, mkEval astI]
        let pf ← mkCongr (← mkCongrArg addApp.appFn!.appFn! pL) pR
        eq? := some pf
      ast := nextAst
      curExpr := nextExpr
    return (ast, eq?)
  | .intMul xs =>
    if xs.isEmpty then
      return (mkApp (mkConst ``LinExpr.const) (mkIntLit 1), none)
    if xs.size == 1 then
      return ← buildIntLinAst tt envFn xs[0]!
    -- Fast path for 2-factor `const * x`.
    if xs.size == 2 then
      match tt.kinds[xs[0]!]!, tt.kinds[xs[1]!]! with
      | .intConst c, _ =>
        let (astB, eqB?) ← buildIntLinAst tt envFn xs[1]!
        let ast := mkApp2 (mkConst ``LinExpr.smul) (mkIntLit c) astB
        match eqB? with
        | none => return (ast, none)
        | some pB =>
          let mulApp ← mkAppM ``HMul.hMul #[mkIntLit c, mkEval astB]
          let pf ← mkCongrArg mulApp.appFn! pB
          return (ast, some pf)
      | _, _ => pure ()
    -- General n-ary linear product (`≤ 1` non-constant factor, matching `lia.rs`).
    match classifyIntMul tt xs with
    | .inl constProd =>
      let ast := mkApp (mkConst ``LinExpr.const) (mkIntLit constProd)
      let pf ← proveGroundProp (← mkEq (mkIntLit constProd) tt.exprs[tid]!)
      return (ast, some pf)
    | .inr none =>
      let p ← internLinVar tt tid
      return (mkApp (mkConst ``LinExpr.var) (mkPosExpr p), none)
    | .inr (some (ncIdx, constProd)) =>
      let (astNc, eqNc?) ← buildIntLinAst tt envFn xs[ncIdx]!
      let ast := mkApp2 (mkConst ``LinExpr.smul) (mkIntLit constProd) astNc
      let evalNc := mkEval astNc
      let pNc ← match eqNc? with
        | some h => pure h
        | none => mkEqRefl tt.exprs[xs[ncIdx]!]!
      -- Build `curC * evalNc = curExpr` across `j = 0 .. xs.size - 1` matching left-associated `reconstructTerms`.
      let mut curC : Int := 1
      let mut curExpr : Expr := tt.exprs[xs[0]!]!
      let mut hCur : Expr := mkConst ``True.intro
      if ncIdx == 0 then
        -- `1 * evalNc = evalNc = x_0`
        let hOne := mkApp (mkConst ``Int.one_mul) evalNc
        hCur ← mkEqTrans hOne pNc
      else
        let mut prefProd : Int := (evalConstIntLin? tt xs[0]!).get!
        for j in [1 : ncIdx] do
          prefProd := prefProd * (evalConstIntLin? tt xs[j]!).get!
          curExpr ← mkAppM ``HMul.hMul #[curExpr, tt.exprs[xs[j]!]!]
        let hPref ← proveGroundProp (← mkEq (mkIntLit prefProd) curExpr)
        let mulApp ← mkAppM ``HMul.hMul #[mkIntLit prefProd, evalNc]
        hCur ← mkCongr (← mkCongrArg mulApp.appFn!.appFn! hPref) pNc
        curC := prefProd
        curExpr ← mkAppM ``HMul.hMul #[curExpr, tt.exprs[xs[ncIdx]!]!]
      for j in [ncIdx + 1 : xs.size] do
        let cj := (evalConstIntLin? tt xs[j]!).get!
        let nextC := curC * cj
        let cjLit := mkIntLit cj
        let nextLit := mkIntLit nextC
        let hMulC ← proveGroundProp (← mkEq (← mkAppM ``HMul.hMul #[mkIntLit curC, cjLit]) nextLit)
        let hEj ← proveGroundProp (← mkEq cjLit tt.exprs[xs[j]!]!)
        hCur := mkApp9 (mkConst ``farkas_mul_step_right)
          (mkIntLit curC) cjLit nextLit curExpr evalNc tt.exprs[xs[j]!]! hMulC hCur hEj
        curC := nextC
        curExpr ← mkAppM ``HMul.hMul #[curExpr, tt.exprs[xs[j]!]!]
      return (ast, some hCur)
  | _ =>
    let p ← internLinVar tt tid
    return (mkApp (mkConst ``LinExpr.var) (mkPosExpr p), none)

/-- First pass: collect all linear leaf variables for a list of terms so `envFn` is known
    before building equality proofs (eliminates 2-pass headaches cleanly!). -/
private partial def collectIntLinVars (tt : TermTable) (tid : Nat) : LinM Unit := do
  match tt.kinds[tid]! with
  | .intConst _ => pure ()
  | .intNeg a => collectIntLinVars tt a
  | .intSub a b => collectIntLinVars tt a; collectIntLinVars tt b
  | .intAdd xs => for x in xs do collectIntLinVars tt x
  | .intMul xs =>
    if xs.isEmpty then pure ()
    else if xs.size == 1 then collectIntLinVars tt xs[0]!
    else
      match classifyIntMul tt xs with
      | .inl _ => pure ()
      | .inr none => discard <| internLinVar tt tid
      | .inr (some (ncIdx, _)) => collectIntLinVars tt xs[ncIdx]!
  | _ => discard <| internLinVar tt tid

private partial def mkFarkasHoldsTree (envFn : Expr) (entryExprs holdProofs : Array Expr)
    (lo hi : Nat) : Expr :=
  if lo ≥ hi then mkConst ``True.intro
  else if lo + 1 == hi then holdProofs[lo]!
  else
    let mid := lo + (hi - lo) / 2
    mkApp4 (mkConst ``And.intro)
      (mkApp2 (mkConst ``FarkasHolds) envFn (mkBalancedBTree (mkConst ``FarkasEntry) entryExprs lo mid))
      (mkApp2 (mkConst ``FarkasHolds) envFn (mkBalancedBTree (mkConst ``FarkasEntry) entryExprs mid hi))
      (mkFarkasHoldsTree envFn entryExprs holdProofs lo mid)
      (mkFarkasHoldsTree envFn entryExprs holdProofs mid hi)

def reconstructLiaFarkas (tt : TermTable) (cl : Array CertLit) (mults : Array Int) : MetaM Expr := do
  withClauseLam tt cl fun hyps => do
    -- Pass 1: collect all variables across active inequalities.
    let pass1 : LinM Unit := do
      for i in [0 : cl.size] do
        let m := mults[i]!
        if m == 0 then continue
        let hyp := (cl[i]!).invert
        match tt.kinds[hyp.term]! with
        | .intLe a b | .intLt a b | .eq a b =>
          collectIntLinVars tt a
          collectIntLinVars tt b
        | _ => pure ()
    let (_, st) ← pass1.run {}
    let envFn := mkPosEnvFn (mkConst ``Int) (mkIntLit 0) st.entries
    -- Pass 2: build `FarkasEntry` leaves and `FarkasHolds` proofs.
    let pass2 : LinM (Array Expr × Array Expr) := do
      let mut entryExprs : Array Expr := #[]
      let mut holdProofs : Array Expr := #[]
      for i in [0 : cl.size] do
        let m := mults[i]!
        if m == 0 then continue
        let hyp := (cl[i]!).invert
        let h := hyps[i]!
        let (lhsId, rhsId, rhsConst, usedMult, baseLeProof) ←
          match hyp.pos, tt.kinds[hyp.term]! with
          | true, .intLe a b =>
            pure (a, b, (0 : Int), m.toNat,
              mkApp3 (mkConst ``farkas_of_le) tt.exprs[a]! tt.exprs[b]! h)
          | false, .intLe a b =>
            pure (b, a, (-1 : Int), m.toNat,
              mkApp3 (mkConst ``farkas_of_not_le) tt.exprs[a]! tt.exprs[b]! h)
          | true, .intLt a b =>
            pure (a, b, (-1 : Int), m.toNat,
              mkApp3 (mkConst ``farkas_of_lt) tt.exprs[a]! tt.exprs[b]! h)
          | false, .intLt a b =>
            pure (b, a, (0 : Int), m.toNat,
              mkApp3 (mkConst ``farkas_of_not_lt) tt.exprs[a]! tt.exprs[b]! h)
          | true, .eq a b =>
            if m > 0 then
              pure (a, b, (0 : Int), m.toNat,
                mkApp3 (mkConst ``farkas_of_eq_le) tt.exprs[a]! tt.exprs[b]! h)
            else
              pure (b, a, (0 : Int), (-m).toNat,
                mkApp3 (mkConst ``farkas_of_eq_ge) tt.exprs[a]! tt.exprs[b]! h)
          | _, _ => throwError "bv_smt: LiaFarkas unsupported literal at index {i}"
        let (astL, eqL?) ← buildIntLinAst tt envFn lhsId
        let (astR, eqR?) ← buildIntLinAst tt envFn rhsId
        let astSub := mkApp2 (mkConst ``LinExpr.sub) astL astR
        let entryExpr := mkApp3 (mkConst ``FarkasEntry.mk) astSub (mkIntLit rhsConst) (mkNatLit usedMult)
        let leafHold ←
          if eqL?.isNone && eqR?.isNone then
            pure baseLeProof
          else
            let evalL := mkApp2 (mkConst ``LinExpr.eval) envFn astL
            let evalR := mkApp2 (mkConst ``LinExpr.eval) envFn astR
            let pL ← match eqL? with | some p => pure p | none => mkEqRefl tt.exprs[lhsId]!
            let pR ← match eqR? with | some p => pure p | none => mkEqRefl tt.exprs[rhsId]!
            let subApp ← mkAppM ``HSub.hSub #[evalL, evalR]
            let eqEval ← mkCongr (← mkCongrArg subApp.appFn!.appFn! pL) pR
            let eqSym ← mkEqSymm eqEval
            let origDiff ← mkAppM ``HSub.hSub #[tt.exprs[lhsId]!, tt.exprs[rhsId]!]
            let newDiff := mkApp2 (mkConst ``LinExpr.eval) envFn astSub
            pure (mkApp5 (mkConst ``farkas_cast_le) origDiff newDiff (mkIntLit rhsConst) eqSym baseLeProof)
        entryExprs := entryExprs.push entryExpr
        holdProofs := holdProofs.push leafHold
      return (entryExprs, holdProofs)
    let ((entryExprs, holdProofs), _) ← pass2.run st
    let treeExpr := mkBalancedBTree (mkConst ``FarkasEntry) entryExprs 0 entryExprs.size
    let holdsProof := mkFarkasHoldsTree envFn entryExprs holdProofs 0 holdProofs.size
    let hcheck ← mkEqRefl (mkConst ``Bool.true)
    return mkApp4 (mkConst ``checkFarkas_sound) envFn treeExpr hcheck holdsProof

/-! ## 5. `ModLin`, `BitwiseEq`, `BitSlice`, `KnownBitsDisjoint`, `KnownBitsLeaf` -/

private partial def collectBvLinVars (tt : TermTable) (tid : Nat) : LinM Unit := do
  match tt.kinds[tid]! with
  | .bvConst _ _ => pure ()
  | .bvAdd a b | .bvSub a b => collectBvLinVars tt a; collectBvLinVars tt b
  | .bvNeg a => collectBvLinVars tt a
  | .bvMul a b =>
    match tt.kinds[a]!, tt.kinds[b]! with
    | .bvConst _ _, _ => collectBvLinVars tt b
    | _, .bvConst _ _ => collectBvLinVars tt a
    | _, _ => discard <| internLinVar tt tid
  | _ => discard <| internLinVar tt tid

private partial def buildBvLinAst (tt : TermTable) (w : Nat) (envFn : Expr) (tid : Nat) :
    LinM (Expr × Expr) := do
  let wExpr := mkNatLit w
  let mkEval (ast : Expr) : Expr := mkApp3 (mkConst ``LinExpr.evalBv) wExpr envFn ast
  match tt.kinds[tid]! with
  | .bvConst _ v =>
    let ast := mkApp (mkConst ``LinExpr.const) (mkIntLit (Int.ofNat (v % (2 ^ w))))
    -- `BitVec.ofInt w (Int.ofNat v) = BitVec.ofNat w v`
    let pf := mkApp2 (mkConst ``BitVec.ofInt_natCast) wExpr (mkNatLit (v % (2 ^ w)))
    return (ast, pf)
  | .bvAdd a b =>
    let (astA, pA) ← buildBvLinAst tt w envFn a
    let (astB, pB) ← buildBvLinAst tt w envFn b
    let ast := mkApp2 (mkConst ``LinExpr.add) astA astB
    let addApp ← mkAppM ``HAdd.hAdd #[mkEval astA, mkEval astB]
    let pf ← mkCongr (← mkCongrArg addApp.appFn!.appFn! pA) pB
    return (ast, pf)
  | .bvSub a b =>
    let (astA, pA) ← buildBvLinAst tt w envFn a
    let (astB, pB) ← buildBvLinAst tt w envFn b
    let ast := mkApp2 (mkConst ``LinExpr.sub) astA astB
    let subApp ← mkAppM ``HSub.hSub #[mkEval astA, mkEval astB]
    let pf ← mkCongr (← mkCongrArg subApp.appFn!.appFn! pA) pB
    return (ast, pf)
  | .bvNeg a =>
    let (astA, pA) ← buildBvLinAst tt w envFn a
    let ast := mkApp (mkConst ``LinExpr.neg) astA
    let negApp ← mkAppM ``Neg.neg #[mkEval astA]
    let pf ← mkCongrArg negApp.appFn! pA
    return (ast, pf)
  | .bvMul a b =>
    match tt.kinds[a]!, tt.kinds[b]! with
    | .bvConst _ v, _ =>
      let vn := v % (2 ^ w)
      let (astB, pB) ← buildBvLinAst tt w envFn b
      let ast := mkApp2 (mkConst ``LinExpr.smul) (mkIntLit (Int.ofNat vn)) astB
      let pC := mkApp2 (mkConst ``BitVec.ofInt_natCast) wExpr (mkNatLit vn)
      let mulApp ← mkAppM ``HMul.hMul #[mkApp2 (mkConst ``BitVec.ofInt) wExpr (mkIntLit (Int.ofNat vn)), mkEval astB]
      let pf ← mkCongr (← mkCongrArg mulApp.appFn!.appFn! pC) pB
      return (ast, pf)
    | _, .bvConst _ v =>
      let vn := v % (2 ^ w)
      let (astA, pA) ← buildBvLinAst tt w envFn a
      let ast := mkApp2 (mkConst ``LinExpr.smul) (mkIntLit (Int.ofNat vn)) astA
      let pC := mkApp2 (mkConst ``BitVec.ofInt_natCast) wExpr (mkNatLit vn)
      let mulApp ← mkAppM ``HMul.hMul #[mkApp2 (mkConst ``BitVec.ofInt) wExpr (mkIntLit (Int.ofNat vn)), mkEval astA]
      let p1 ← mkCongr (← mkCongrArg mulApp.appFn!.appFn! pC) pA
      let pComm ← mkAppM ``BitVec.mul_comm #[tt.exprs[b]!, tt.exprs[a]!]
      return (ast, ← mkEqTrans p1 pComm)
    | _, _ =>
      let p ← internLinVar tt tid
      return (mkApp (mkConst ``LinExpr.var) (mkPosExpr p), ← mkEqRefl tt.exprs[tid]!)
  | _ =>
    let p ← internLinVar tt tid
    return (mkApp (mkConst ``LinExpr.var) (mkPosExpr p), ← mkEqRefl tt.exprs[tid]!)

def reconstructModLin (tt : TermTable) (cl : Array CertLit) (lhs rhs w : Nat) : MetaM Expr := do
  let (_, st) ← (do collectBvLinVars tt lhs; collectBvLinVars tt rhs).run {}
  let bvTy := mkApp (mkConst ``BitVec) (mkNatLit w)
  let envFn := mkPosEnvFn bvTy (mkBvLit w 0) st.entries
  let ((astL, pL), st) ← (buildBvLinAst tt w envFn lhs).run st
  let ((astR, pR), _) ← (buildBvLinAst tt w envFn rhs).run st
  let hcheck ← mkEqRefl (mkConst ``Bool.true)
  let coreEq := mkApp5 (mkConst ``checkModLin_sound) (mkNatLit w) envFn astL astR hcheck
  let finalEq ← mkAppM ``modlin_rewritten #[pL, pR, coreEq]
  withClauseLam tt cl fun hyps => do
    for i in [0 : cl.size] do
      let l := cl[i]!
      if l.pos then
        if let .eq a b := tt.kinds[l.term]! then
          if a == lhs && b == rhs then return mkApp hyps[i]! finalEq
          if a == rhs && b == lhs then return mkApp hyps[i]! (← mkEqSymm finalEq)
    throwError "bv_smt: ModLin conclusion not in clause"

private partial def collectBitwiseVars (tt : TermTable) (w : Nat) (tid : Nat) : LinM Unit := do
  match tt.kinds[tid]! with
  | .bvConst _ v =>
    let vm := v % (2 ^ w)
    if vm == 0 || vm == 2 ^ w - 1 then pure ()
    else discard <| internLinVar tt tid
  | .bvAnd a b | .bvOr a b | .bvXor a b =>
    collectBitwiseVars tt w a; collectBitwiseVars tt w b
  | .bvNot a => collectBitwiseVars tt w a
  | _ => discard <| internLinVar tt tid

private partial def buildBitwiseAst (tt : TermTable) (w : Nat) (envFn : Expr) (tid : Nat) :
    LinM (Expr × Expr) := do
  let wExpr := mkNatLit w
  let mkEval (ast : Expr) : Expr := mkApp3 (mkConst ``BitwiseExpr.eval) wExpr envFn ast
  match tt.kinds[tid]! with
  | .bvConst _ v =>
    let vm := v % (2 ^ w)
    if vm == 0 then
      return (mkConst ``BitwiseExpr.zero, ← mkEqRefl tt.exprs[tid]!)
    else if vm == 2 ^ w - 1 then
      let pf ← mkEqSymm (mkApp (mkConst ``bv_ofNat_allOnes) wExpr)
      return (mkConst ``BitwiseExpr.allOnes, pf)
    else
      let p ← internLinVar tt tid
      return (mkApp (mkConst ``BitwiseExpr.var) (mkPosExpr p), ← mkEqRefl tt.exprs[tid]!)
  | .bvAnd a b =>
    let (astA, pA) ← buildBitwiseAst tt w envFn a
    let (astB, pB) ← buildBitwiseAst tt w envFn b
    let app ← mkAppM ``HAnd.hAnd #[mkEval astA, mkEval astB]
    return (mkApp2 (mkConst ``BitwiseExpr.band) astA astB, ← mkCongr (← mkCongrArg app.appFn!.appFn! pA) pB)
  | .bvOr a b =>
    let (astA, pA) ← buildBitwiseAst tt w envFn a
    let (astB, pB) ← buildBitwiseAst tt w envFn b
    let app ← mkAppM ``HOr.hOr #[mkEval astA, mkEval astB]
    return (mkApp2 (mkConst ``BitwiseExpr.bor) astA astB, ← mkCongr (← mkCongrArg app.appFn!.appFn! pA) pB)
  | .bvXor a b =>
    let (astA, pA) ← buildBitwiseAst tt w envFn a
    let (astB, pB) ← buildBitwiseAst tt w envFn b
    let app ← mkAppM ``HXor.hXor #[mkEval astA, mkEval astB]
    return (mkApp2 (mkConst ``BitwiseExpr.bxor) astA astB, ← mkCongr (← mkCongrArg app.appFn!.appFn! pA) pB)
  | .bvNot a =>
    let (astA, pA) ← buildBitwiseAst tt w envFn a
    let app ← mkAppM ``Complement.complement #[mkEval astA]
    return (mkApp (mkConst ``BitwiseExpr.bnot) astA, ← mkCongrArg app.appFn! pA)
  | _ =>
    let p ← internLinVar tt tid
    return (mkApp (mkConst ``BitwiseExpr.var) (mkPosExpr p), ← mkEqRefl tt.exprs[tid]!)

def reconstructBitwiseEq (tt : TermTable) (cl : Array CertLit) (lhs rhs w : Nat) : MetaM Expr := do
  let (_, st) ← (do collectBitwiseVars tt w lhs; collectBitwiseVars tt w rhs).run {}
  let bvTy := mkApp (mkConst ``BitVec) (mkNatLit w)
  let envFn := mkPosEnvFn bvTy (mkBvLit w 0) st.entries
  let ((astL, pL), st) ← (buildBitwiseAst tt w envFn lhs).run st
  let ((astR, pR), _) ← (buildBitwiseAst tt w envFn rhs).run st
  let hcheck ← mkEqRefl (mkConst ``Bool.true)
  let coreEq := mkApp5 (mkConst ``checkBitwiseEq_sound) (mkNatLit w) envFn astL astR hcheck
  let finalEq ← mkAppM ``modlin_rewritten #[pL, pR, coreEq]
  withClauseLam tt cl fun hyps => do
    for i in [0 : cl.size] do
      let l := cl[i]!
      if l.pos then
        if let .eq a b := tt.kinds[l.term]! then
          if a == lhs && b == rhs then return mkApp hyps[i]! finalEq
          if a == rhs && b == lhs then return mkApp hyps[i]! (← mkEqSymm finalEq)
    throwError "bv_smt: BitwiseEq conclusion not in clause"

private structure SliceBuildState where
  termToVar : Std.HashMap Nat (Nat × Pos) := {}
  entries : Array (Nat × Pos × Expr) := #[]

private abbrev SliceM := StateRefT SliceBuildState MetaM

private def internSliceVar (tt : TermTable) (w tid : Nat) : SliceM Pos := do
  let st ← get
  if let some (_, p) := st.termToVar.get? tid then
    return p
  let p := Pos.ofNat st.entries.size
  modify fun s => {
    termToVar := s.termToVar.insert tid (w, p)
    entries := s.entries.push (w, p, tt.exprs[tid]!)
  }
  return p

private partial def buildSliceAst (tt : TermTable) (tid : Nat) : SliceM (Nat × Expr) := do
  let .bv w := tt.sorts[tid]! | throwError "bv_smt: BitSlice on non-BV term"
  let wE := mkNatLit w
  match tt.kinds[tid]! with
  | .bvConst _ v =>
    return (w, mkApp2 (mkConst ``SliceExpr.const) wE (mkNatLit (v % (2 ^ w))))
  | .bvAnd a b =>
    let (_, ea) ← buildSliceAst tt a
    let (_, eb) ← buildSliceAst tt b
    return (w, mkApp3 (mkConst ``SliceExpr.band) wE ea eb)
  | .bvOr a b =>
    let (_, ea) ← buildSliceAst tt a
    let (_, eb) ← buildSliceAst tt b
    return (w, mkApp3 (mkConst ``SliceExpr.bor) wE ea eb)
  | .bvXor a b =>
    let (_, ea) ← buildSliceAst tt a
    let (_, eb) ← buildSliceAst tt b
    return (w, mkApp3 (mkConst ``SliceExpr.bxor) wE ea eb)
  | .bvNot a =>
    let (_, ea) ← buildSliceAst tt a
    return (w, mkApp2 (mkConst ``SliceExpr.bnot) wE ea)
  | .bvShl a b =>
    match tt.kinds[b]! with
    | .bvConst _ k =>
      let (_, ea) ← buildSliceAst tt a
      return (w, mkApp3 (mkConst ``SliceExpr.shl) wE ea (mkNatLit k))
    | _ =>
      let p ← internSliceVar tt w tid
      return (w, mkApp2 (mkConst ``SliceExpr.var) wE (mkPosExpr p))
  | .bvLShr a b =>
    match tt.kinds[b]! with
    | .bvConst _ k =>
      let (_, ea) ← buildSliceAst tt a
      return (w, mkApp3 (mkConst ``SliceExpr.lshr) wE ea (mkNatLit k))
    | _ =>
      let p ← internSliceVar tt w tid
      return (w, mkApp2 (mkConst ``SliceExpr.var) wE (mkPosExpr p))
  | .bvAShr a b =>
    match tt.kinds[b]! with
    | .bvConst _ k =>
      let (_, ea) ← buildSliceAst tt a
      return (w, mkApp3 (mkConst ``SliceExpr.ashr) wE ea (mkNatLit k))
    | _ =>
      let p ← internSliceVar tt w tid
      return (w, mkApp2 (mkConst ``SliceExpr.var) wE (mkPosExpr p))
  | .bvZeroExt k x =>
    let (wx, ex) ← buildSliceAst tt x
    return (w, mkApp3 (mkConst ``SliceExpr.setWidth) (mkNatLit wx) (mkNatLit (wx + k)) ex)
  | .bvSignExt k x =>
    let (wx, ex) ← buildSliceAst tt x
    return (w, mkApp3 (mkConst ``SliceExpr.signExtend) (mkNatLit wx) (mkNatLit (wx + k)) ex)
  | .bvExtract hi lo x =>
    let (wx, ex) ← buildSliceAst tt x
    return (w, mkApp4 (mkConst ``SliceExpr.extract) (mkNatLit wx) (mkNatLit lo) (mkNatLit (hi - lo + 1)) ex)
  | .bvConcat a b =>
    let (wa, ea) ← buildSliceAst tt a
    let (wb, eb) ← buildSliceAst tt b
    return (w, mkApp4 (mkConst ``SliceExpr.append) (mkNatLit wa) (mkNatLit wb) ea eb)
  | .bvRotR r x =>
    let (_, ex) ← buildSliceAst tt x
    return (w, mkApp3 (mkConst ``SliceExpr.rotR) wE ex (mkNatLit r))
  | .bvRotL r x =>
    let (_, ex) ← buildSliceAst tt x
    return (w, mkApp3 (mkConst ``SliceExpr.rotL) wE ex (mkNatLit r))
  | _ =>
    let p ← internSliceVar tt w tid
    return (w, mkApp2 (mkConst ``SliceExpr.var) wE (mkPosExpr p))

def reconstructBitSlice (tt : TermTable) (cl : Array CertLit) (lhs rhs w : Nat) : MetaM Expr := do
  let ((_, astL), st) ← (buildSliceAst tt lhs).run {}
  let ((_, astR), st) ← (buildSliceAst tt rhs).run st
  -- Build `entries : List ((w : Nat) × Pos × BitVec w)`
  let motive := mkLambda `w .default (mkConst ``Nat)
    (mkApp2 (mkConst ``Prod [0, 0]) (mkConst ``Pos) (mkApp (mkConst ``BitVec) (mkBVar 0)))
  let elemTy := mkApp2 (mkConst ``Sigma [0, 0]) (mkConst ``Nat) motive
  let mut listExpr := mkApp (mkConst ``List.nil [0]) elemTy
  for i in [0 : st.entries.size] do
    let idx := st.entries.size - 1 - i
    let (wi, pi, vi) := st.entries[idx]!
    let pair := mkApp4 (mkConst ``Prod.mk [0, 0]) (mkConst ``Pos)
      (mkApp (mkConst ``BitVec) (mkNatLit wi)) (mkPosExpr pi) vi
    let sig := mkApp4 (mkConst ``Sigma.mk [0, 0]) (mkConst ``Nat) motive (mkNatLit wi) pair
    listExpr := mkApp3 (mkConst ``List.cons [0]) elemTy sig listExpr
  let envFn := mkApp (mkConst ``sliceEnvLookup) listExpr
  let hcheck ← mkEqRefl (mkConst ``Bool.true)
  let coreEq := mkApp5 (mkConst ``checkSliceEq_sound) envFn (mkNatLit w) astL astR hcheck
  withClauseLam tt cl fun hyps => do
    for i in [0 : cl.size] do
      let l := cl[i]!
      if l.pos then
        if let .eq a b := tt.kinds[l.term]! then
          if a == lhs && b == rhs then return mkApp hyps[i]! coreEq
          if a == rhs && b == lhs then return mkApp hyps[i]! (← mkEqSymm coreEq)
    throwError "bv_smt: BitSlice conclusion not in clause"

private partial def buildKbAst (tt : TermTable) (w : Nat) (tid : Nat) : LinM Expr := do
  match tt.kinds[tid]! with
  | .bvConst _ v => return mkApp (mkConst ``KbExpr.const) (mkNatLit (v % (2 ^ w)))
  | .bvAnd a b => return mkApp2 (mkConst ``KbExpr.and) (← buildKbAst tt w a) (← buildKbAst tt w b)
  | .bvOr a b => return mkApp2 (mkConst ``KbExpr.or) (← buildKbAst tt w a) (← buildKbAst tt w b)
  | .bvXor a b => return mkApp2 (mkConst ``KbExpr.xor) (← buildKbAst tt w a) (← buildKbAst tt w b)
  | .bvNot a => return mkApp (mkConst ``KbExpr.not) (← buildKbAst tt w a)
  | .bvAdd a b => return mkApp2 (mkConst ``KbExpr.add) (← buildKbAst tt w a) (← buildKbAst tt w b)
  | .bvShl a b =>
    match tt.kinds[b]! with
    | .bvConst _ k => return mkApp2 (mkConst ``KbExpr.shl) (← buildKbAst tt w a) (mkNatLit k)
    | _ => return mkApp (mkConst ``KbExpr.var) (mkPosExpr (← internLinVar tt tid))
  | .bvLShr a b =>
    match tt.kinds[b]! with
    | .bvConst _ k => return mkApp2 (mkConst ``KbExpr.lshr) (← buildKbAst tt w a) (mkNatLit k)
    | _ => return mkApp (mkConst ``KbExpr.var) (mkPosExpr (← internLinVar tt tid))
  | _ => return mkApp (mkConst ``KbExpr.var) (mkPosExpr (← internLinVar tt tid))

private partial def mkKbHolds (wE : Expr) (kbByPos : Array (Pos × Expr × Expr))
    (curEnv curCtx : Expr) (pathFn : Pos → Pos) : Expr :=
  match_expr curCtx with
  | PosMap.empty _ => mkConst ``True.intro
  | PosMap.node _ kb l r =>
    let pHere := pathFn .one
    let hHere := match kbByPos.find? (fun e => e.1 == pHere) with
      | some (_, _, mp) => mp
      | none => mkApp2 (mkConst ``kb_matches_unknown) wE (mkApp curEnv (mkConst ``Pos.one))
    let envL := mkLambda `p .default (mkConst ``Pos)
      (mkApp curEnv (mkApp (mkConst ``Pos.b0) (mkBVar 0)))
    let envR := mkLambda `p .default (mkConst ``Pos)
      (mkApp curEnv (mkApp (mkConst ``Pos.b1) (mkBVar 0)))
    let hL := mkKbHolds wE kbByPos envL l (fun q => pathFn (.b0 q))
    let hR := mkKbHolds wE kbByPos envR r (fun q => pathFn (.b1 q))
    let p1 := mkApp3 (mkConst ``KnownBits.Matches) wE kb (mkApp curEnv (mkConst ``Pos.one))
    let p2 := mkApp3 (mkConst ``KbEnvHolds) wE envL l
    let p3 := mkApp3 (mkConst ``KbEnvHolds) wE envR r
    mkApp4 (mkConst ``And.intro) p1 (mkApp2 (mkConst ``And) p2 p3) hHere
      (mkApp4 (mkConst ``And.intro) p2 p3 hL hR)
  | _ => mkConst ``True.intro

/-- Build `(ctx : PosMap KnownBits, hctx : KbEnvHolds w envFn ctx)` from `alignHyps`. -/
private def buildKbCtxAndProof (tt : TermTable) (w : Nat) (cl : Array CertLit) (hyps : Array Expr)
    (st : LinBuildState) (envFn : Expr) (alignHyps : Array (Nat × Nat × CertLit)) :
    MetaM (Expr × Expr) := do
  let wE := mkNatLit w
  let kbTy := mkConst ``KnownBits
  let unkKb := mkApp2 (mkConst ``KnownBits.mk) (mkNatLit 0) (mkNatLit 0)
  -- Map each `Pos` to `(kbExpr, matchesProof : kb.Matches w (env p))`.
  let mut kbByPos : Array (Pos × Expr × Expr) := #[]
  for (varId, k, hypLit) in alignHyps do
    let some p := st.termToPos.get? varId | continue
    -- Find `hypLit.invert` in `cl` so `hyps[j]` proves `hypLit` (the alignment equality).
    let mut found? : Option Expr := none
    for j in [0 : cl.size] do
      if cl[j]! == hypLit.invert then
        found? := some hyps[j]!
        break
    let some hAlign := found? | throwError "bv_smt: KnownBits missing align hyp in clause"
    let kbExpr := mkApp2 (mkConst ``KnownBits.mk) (mkApp (mkConst ``widthMask) (mkNatLit k)) (mkNatLit 0)
    -- Check orientation of `hypLit.term` (`mod = 0` vs `0 = mod`).
    let mProof ← match tt.kinds[hypLit.term]! with
      | .eq lhs rhs =>
        match tt.kinds[lhs]!, tt.kinds[rhs]! with
        | .intMod _ _, .intConst 0 =>
          pure (mkApp4 (mkConst ``knownBits_of_int_emod_zero) wE (mkNatLit k) tt.exprs[varId]! hAlign)
        | .intConst 0, .intMod _ _ =>
          pure (mkApp4 (mkConst ``knownBits_of_int_emod_zero_symm) wE (mkNatLit k) tt.exprs[varId]! hAlign)
        | _, _ => throwError "bv_smt: KnownBits unexpected align equality"
      | _ => throwError "bv_smt: KnownBits align hyp not Eq"
    kbByPos := kbByPos.push (p, kbExpr, mProof)
  -- Build the `PosMap KnownBits` tree.
  let mut ctxExpr := mkApp (mkConst ``PosMap.empty) kbTy
  for (p, kbExpr, _) in kbByPos do
    ctxExpr := insertPosMapExpr kbTy unkKb p kbExpr ctxExpr
  return (ctxExpr, mkKbHolds wE kbByPos envFn ctxExpr id)

def reconstructKnownBitsDisjoint (tt : TermTable) (cl : Array CertLit)
    (orTerm addTerm w : Nat) (alignHyps : Array (Nat × Nat × CertLit)) : MetaM Expr := do
  let .bvOr a b := tt.kinds[orTerm]! | throwError "bv_smt: KnownBitsDisjoint not BvOr"
  let (astA, st) ← (buildKbAst tt w a).run {}
  let (astB, st) ← (buildKbAst tt w b).run st
  let bvTy := mkApp (mkConst ``BitVec) (mkNatLit w)
  let envFn := mkPosEnvFn bvTy (mkBvLit w 0) st.entries
  withClauseLam tt cl fun hyps => do
    let (ctxExpr, hctx) ← buildKbCtxAndProof tt w cl hyps st envFn alignHyps
    let hcheck ← mkEqRefl (mkConst ``Bool.true)
    let eqProof := mkApp7 (mkConst ``checkKbDisjoint_or_eq_add) (mkNatLit w) envFn ctxExpr
      astA astB hcheck hctx
    for i in [0 : cl.size] do
      let l := cl[i]!
      if l.pos then
        if let .eq x y := tt.kinds[l.term]! then
          if x == orTerm && y == addTerm then return mkApp hyps[i]! eqProof
          if x == addTerm && y == orTerm then return mkApp hyps[i]! (← mkEqSymm eqProof)
    throwError "bv_smt: KnownBitsDisjoint conclusion not in clause"

def reconstructKnownBitsLeaf (tt : TermTable) (cl : Array CertLit)
    (term w : Nat) (alignHyps : Array (Nat × Nat × CertLit)) : MetaM Expr := do
  let (ast, st) ← (buildKbAst tt w term).run {}
  let bvTy := mkApp (mkConst ``BitVec) (mkNatLit w)
  let envFn := mkPosEnvFn bvTy (mkBvLit w 0) st.entries
  withClauseLam tt cl fun hyps => do
    let (ctxExpr, hctx) ← buildKbCtxAndProof tt w cl hyps st envFn alignHyps
    let hcheck ← mkEqRefl (mkConst ``Bool.true)
    -- Either constant determination `[..., +(= term c)]` or contradiction.
    for i in [0 : cl.size] do
      let l := cl[i]!
      if l.pos then
        if let .eq x y := tt.kinds[l.term]! then
          if x == term then
            if let .bvConst _ v := tt.kinds[y]! then
              let eqProof := mkApp7 (mkConst ``checkKbConst_sound) (mkNatLit w) envFn ctxExpr
                ast (mkNatLit (v % (2 ^ w))) hcheck hctx
              return mkApp hyps[i]! eqProof
          if y == term then
            if let .bvConst _ v := tt.kinds[x]! then
              let eqProof := mkApp7 (mkConst ``checkKbConst_sound) (mkNatLit w) envFn ctxExpr
                ast (mkNatLit (v % (2 ^ w))) hcheck hctx
              return mkApp hyps[i]! (← mkEqSymm eqProof)
    -- Contradiction case:
    return mkApp6 (mkConst ``checkKbContra_sound) (mkNatLit w) envFn ctxExpr ast hcheck hctx

/-! ## 6. `IntDivModEuclid`, `IntSplit`, `IntTrichotomy`, `BvRewrite`, `BvBitblastLeaf` -/

def reconstructIntDivModEuclid (tt : TermTable) (cl : Array CertLit)
    (dividend : Nat) (divisor : Int) : MetaM Expr := do
  let aE := tt.exprs[dividend]!
  let kE := mkIntLit divisor
  withClauseLam tt cl fun hyps => do
    let l := cl[0]!
    if !l.pos then throwError "bv_smt: IntDivModEuclid negative literal"
    match tt.kinds[l.term]! with
    | .eq _ _ =>
      return mkApp hyps[0]! (mkApp2 (mkConst ``int_ediv_emod_eq) aE kE)
    | .intLe lhs _ =>
      match tt.kinds[lhs]! with
      | .intConst 0 =>
        let hne ← proveGroundProp (← mkAppM ``Ne #[kE, mkIntLit 0])
        return mkApp hyps[0]! (mkApp3 (mkConst ``int_emod_nonneg) aE kE hne)
      | _ =>
        let hpos ← proveGroundProp (← mkAppM ``LT.lt #[mkIntLit 0, kE])
        return mkApp hyps[0]! (mkApp3 (mkConst ``int_emod_le_pred) aE kE hpos)
    | _ => throwError "bv_smt: unexpected IntDivModEuclid clause"

def reconstructIntSplit (tt : TermTable) (cl : Array CertLit) (expr : Nat) (bound : Int) : MetaM Expr := do
  -- Clause is `[+(x ≤ b), +(b + 1 ≤ x)]`. Note `b + 1` in `bv-smt` is folded as `IntConst (bound + 1)`!
  withClauseLam tt cl fun hyps => do
    let xE := tt.exprs[expr]!
    let bE := mkIntLit bound
    let h1 := hyps[0]!
    -- `hyps[1]! : (bound + 1) ≤ x → False`; `cl_int_split` expects `b + 1 ≤ x → False`.
    -- `Int.ofNat`/`Int.negSucc` addition on constants is defeq (`isDefEq`) to `IntConst (bound + 1)`!
    let h2 := hyps[1]!
    return mkApp4 (mkConst ``cl_int_split) xE bE h1 h2

def reconstructIntTrichotomy (tt : TermTable) (_cl : Array CertLit) (lhs rhs : Nat) : MetaM Expr := do
  -- Clause is `[+(= lhs rhs), +(< lhs rhs), +(< rhs lhs)]`.
  return mkApp2 (mkConst ``cl_int_trichotomy) tt.exprs[lhs]! tt.exprs[rhs]!

/-- Evaluate a constant BV term in `tt` to its `(width, natVal)` if ground. -/
private partial def evalConstBvTerm? (tt : TermTable) (tid : Nat) : Option (Nat × Nat) :=
  match tt.sorts[tid]! with
  | .bv w =>
    let mask := 2 ^ w - 1
    match tt.kinds[tid]! with
    | .bvConst _ v => some (w, v % (2 ^ w))
    | .bvNot a => do let (_, va) ← evalConstBvTerm? tt a; return (w, mask - va)
    | .bvNeg a => do let (_, va) ← evalConstBvTerm? tt a; return (w, (2 ^ w - va) % (2 ^ w))
    | .bvAdd a b => do let (_, va) ← evalConstBvTerm? tt a; let (_, vb) ← evalConstBvTerm? tt b; return (w, (va + vb) % (2 ^ w))
    | .bvSub a b => do let (_, va) ← evalConstBvTerm? tt a; let (_, vb) ← evalConstBvTerm? tt b; return (w, (va + 2 ^ w - vb) % (2 ^ w))
    | .bvMul a b => do let (_, va) ← evalConstBvTerm? tt a; let (_, vb) ← evalConstBvTerm? tt b; return (w, (va * vb) % (2 ^ w))
    | .bvAnd a b => do let (_, va) ← evalConstBvTerm? tt a; let (_, vb) ← evalConstBvTerm? tt b; return (w, va &&& vb)
    | .bvOr a b => do let (_, va) ← evalConstBvTerm? tt a; let (_, vb) ← evalConstBvTerm? tt b; return (w, va ||| vb)
    | .bvXor a b => do let (_, va) ← evalConstBvTerm? tt a; let (_, vb) ← evalConstBvTerm? tt b; return (w, va ^^^ vb)
    | .bvZeroExt _ x => do let (_, vx) ← evalConstBvTerm? tt x; return (w, vx % (2 ^ w))
    | .bvExtract hi lo x => do let (_, vx) ← evalConstBvTerm? tt x; return (w, (vx >>> lo) % (2 ^ (hi - lo + 1)))
    | .bvConcat a b => do
      let (_, va) ← evalConstBvTerm? tt a
      let (wb, vb) ← evalConstBvTerm? tt b
      return (w, (va <<< wb) ||| vb)
    | _ => none
  | _ => none

/-- Compute `k` if `n = 2 ^ k`, else `none`. -/
private def log2Exact? (n : Nat) : Option Nat :=
  if n == 0 then none
  else
    let k := Nat.log2 n
    if 2 ^ k == n then some k else none

/-- Prove `((lhsExpr).toNat : Int) = rhsExpr` when a BV op has a compound constant or swapped args. -/
private def rewriteBvOpWithConst (op : Name) (comm : Name) (w : Nat) (xExpr cExpr : Expr)
    (swapped : Bool) (cVal : Nat) (baseProof : Expr) : MetaM Expr := do
  -- `baseProof : ((op x (BitVec.ofNat w cVal)).toNat : Int) = rhs`
  let canonC := mkBvLit w cVal
  let hc : Expr ← proveGroundProp (← mkEq cExpr canonC)
  let opCanon ← mkAppM op #[xExpr, canonC]
  let opGiven ← mkAppM op #[xExpr, cExpr]
  let hOp ← if ← isDefEq cExpr canonC then mkEqRefl opGiven
    else mkCongrArg opCanon.appFn! hc
  let hFull ← if swapped then
      let hComm ← mkAppM comm #[cExpr, xExpr]
      mkEqTrans hComm hOp
    else pure hOp
  let hToNat ← mkCongrArg (mkApp (mkConst ``BitVec.toNat) (mkNatLit w)) hFull
  let hInt ← mkCongrArg (mkConst ``Int.ofNat) hToNat
  mkEqTrans hInt baseProof

def reconstructBvRewrite (tt : TermTable) (cl : Array CertLit) (rule : String) (term : Nat) :
    MetaM Expr := do
  withClauseLam tt cl fun hyps => do
    match rule with
    | "EvalConst" =>
      let l := cl[0]!
      let prop := if l.pos then tt.exprs[l.term]! else mkApp (mkConst ``Not) tt.exprs[l.term]!
      let pf ← proveGroundProp prop
      return mkApp hyps[0]! pf
    | "AndAddOr" =>
      let .bvAdd l0 r0 := tt.kinds[term]! | throwError "bv_smt: AndAddOr expected BvAdd"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: AndAddOr non-BV"
      let pf ← match tt.kinds[l0]!, tt.kinds[r0]! with
        | .bvAnd a b, .bvOr _ _ =>
          pure (mkApp3 (mkConst ``bv_and_add_or) (mkNatLit w) tt.exprs[a]! tt.exprs[b]!)
        | .bvOr a b, .bvAnd _ _ =>
          pure (mkApp3 (mkConst ``bv_or_add_and) (mkNatLit w) tt.exprs[a]! tt.exprs[b]!)
        | _, _ => throwError "bv_smt: AndAddOr unexpected operands"
      return mkApp hyps[0]! pf
    | "Bv2NatRange" =>
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatRange non-BV"
      let .intLe lhs _ := tt.kinds[cl[0]!.term]! | throwError "bv_smt: Bv2NatRange not IntLe"
      let pf := match tt.kinds[lhs]! with
        | .intConst 0 => mkApp2 (mkConst ``bv2nat_nonneg) (mkNatLit w) tt.exprs[term]!
        | _ => mkApp2 (mkConst ``bv2nat_le_max) (mkNatLit w) tt.exprs[term]!
      return mkApp hyps[0]! pf
    | "Bv2NatConst" =>
      let .bvConst w c := tt.kinds[term]! | throwError "bv_smt: Bv2NatConst non-const"
      return mkApp hyps[0]! (mkApp2 (mkConst ``bv2nat_const) (mkNatLit w) (mkNatLit (c % (2 ^ w))))
    | "Bv2NatAddSplit" =>
      let .bvAdd a b := tt.kinds[term]! | throwError "bv_smt: Bv2NatAddSplit non-add"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatAddSplit non-BV"
      if !cl[0]!.pos then
        return mkApp hyps[1]! (mkApp4 (mkConst ``bv2nat_add_nowrap) (mkNatLit w) tt.exprs[a]! tt.exprs[b]! hyps[0]!)
      else
        return mkApp hyps[1]! (mkApp4 (mkConst ``bv2nat_add_wrap) (mkNatLit w) tt.exprs[a]! tt.exprs[b]! hyps[0]!)
    | "Bv2NatSubSplit" =>
      let .bvSub a b := tt.kinds[term]! | throwError "bv_smt: Bv2NatSubSplit non-sub"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatSubSplit non-BV"
      if !cl[0]!.pos then
        return mkApp hyps[1]! (mkApp4 (mkConst ``bv2nat_sub_noborrow) (mkNatLit w) tt.exprs[a]! tt.exprs[b]! hyps[0]!)
      else
        return mkApp hyps[1]! (mkApp4 (mkConst ``bv2nat_sub_borrow) (mkNatLit w) tt.exprs[a]! tt.exprs[b]! hyps[0]!)
    | "Bv2NatNegSplit" =>
      let .bvNeg a := tt.kinds[term]! | throwError "bv_smt: Bv2NatNegSplit non-neg"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatNegSplit non-BV"
      if !cl[0]!.pos then
        return mkApp hyps[1]! (mkApp3 (mkConst ``bv2nat_neg_zero) (mkNatLit w) tt.exprs[a]! hyps[0]!)
      else
        return mkApp hyps[1]! (mkApp3 (mkConst ``bv2nat_neg_nonzero) (mkNatLit w) tt.exprs[a]! hyps[0]!)
    | "Bv2NatZeroExt" =>
      let .bvZeroExt k x := tt.kinds[term]! | throwError "bv_smt: Bv2NatZeroExt"
      let .bv wx := tt.sorts[x]! | throwError "bv_smt: Bv2NatZeroExt non-BV"
      let hle ← proveGroundProp (← mkAppM ``LE.le #[mkNatLit wx, mkNatLit (wx + k)])
      return mkApp hyps[0]! (mkApp4 (mkConst ``bv2nat_setWidth_ge) (mkNatLit wx) (mkNatLit (wx + k)) tt.exprs[x]! hle)
    | "Bv2NatSignExtSplit" =>
      let .bvSignExt k x := tt.kinds[term]! | throwError "bv_smt: Bv2NatSignExtSplit"
      let .bv wx := tt.sorts[x]! | throwError "bv_smt: Bv2NatSignExtSplit non-BV"
      let hw ← proveGroundProp (← mkAppM ``LT.lt #[mkNatLit 0, mkNatLit wx])
      if !cl[0]!.pos then
        return mkApp hyps[1]! (mkApp5 (mkConst ``bv2nat_signExtend_nonneg) (mkNatLit wx) (mkNatLit k) tt.exprs[x]! hw hyps[0]!)
      else
        return mkApp hyps[1]! (mkApp5 (mkConst ``bv2nat_signExtend_neg) (mkNatLit wx) (mkNatLit k) tt.exprs[x]! hw hyps[0]!)
    | "Bv2NatExtractLo" =>
      let .bvExtract hi _lo x := tt.kinds[term]! | throwError "bv_smt: Bv2NatExtractLo"
      let .bv wx := tt.sorts[x]! | throwError "bv_smt: Bv2NatExtractLo non-BV"
      return mkApp hyps[0]! (mkApp3 (mkConst ``bv2nat_extract_lo) (mkNatLit wx) (mkNatLit (hi + 1)) tt.exprs[x]!)
    | "Bv2NatExtract" =>
      let .bvExtract hi lo x := tt.kinds[term]! | throwError "bv_smt: Bv2NatExtract"
      let .bv wx := tt.sorts[x]! | throwError "bv_smt: Bv2NatExtract non-BV"
      return mkApp hyps[0]! (mkApp4 (mkConst ``bv2nat_extract) (mkNatLit wx) (mkNatLit lo) (mkNatLit (hi - lo + 1)) tt.exprs[x]!)
    | "Bv2NatConcat" =>
      let .bvConcat a b := tt.kinds[term]! | throwError "bv_smt: Bv2NatConcat"
      let .bv wa := tt.sorts[a]! | throwError "bv_smt: Bv2NatConcat non-BV"
      let .bv wb := tt.sorts[b]! | throwError "bv_smt: Bv2NatConcat non-BV"
      return mkApp hyps[0]! (mkApp4 (mkConst ``bv2nat_concat) (mkNatLit wa) (mkNatLit wb) tt.exprs[a]! tt.exprs[b]!)
    | "Bv2NatLShrConst" =>
      let .bvLShr x b := tt.kinds[term]! | throwError "bv_smt: Bv2NatLShrConst"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatLShrConst non-BV"
      let some (_, k) := evalConstBvTerm? tt b | throwError "bv_smt: Bv2NatLShrConst non-const shift"
      let base ←
        if k < w then
          pure (mkApp3 (mkConst ``bv2nat_lshr_const) (mkNatLit w) (mkNatLit k) tt.exprs[x]!)
        else
          let hge ← proveGroundProp (← mkAppM ``LE.le #[mkNatLit w, mkNatLit k])
          pure (mkApp4 (mkConst ``bv2nat_lshr_ge) (mkNatLit w) (mkNatLit k) tt.exprs[x]! hge)
      -- If `b` was not a direct `.bvConst`, `reconstructTerms` emitted `x >>> b` instead of `x >>> k`.
      let pf ← match tt.kinds[b]! with
        | .bvConst _ _ => pure base
        | _ =>
          let hbk ← proveGroundProp (← mkEq (← mkAppM ``BitVec.toNat #[tt.exprs[b]!]) (mkNatLit k))
          let shApp ← mkAppM ``HShiftRight.hShiftRight #[tt.exprs[x]!, mkNatLit k]
          let hEqBv ← mkCongrArg shApp.appFn! hbk
          let hToNat ← mkCongrArg (mkApp (mkConst ``BitVec.toNat) (mkNatLit w)) hEqBv
          let hInt ← mkCongrArg (mkConst ``Int.ofNat) hToNat
          mkEqTrans hInt base
      return mkApp hyps[0]! pf
    | "Bv2NatShlConst" =>
      let .bvShl x b := tt.kinds[term]! | throwError "bv_smt: Bv2NatShlConst"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatShlConst non-BV"
      let some (_, k) := evalConstBvTerm? tt b | throwError "bv_smt: Bv2NatShlConst non-const shift"
      let base ←
        if k < w then
          pure (mkApp3 (mkConst ``bv2nat_shl_const) (mkNatLit w) (mkNatLit k) tt.exprs[x]!)
        else
          let hge ← proveGroundProp (← mkAppM ``LE.le #[mkNatLit w, mkNatLit k])
          pure (mkApp4 (mkConst ``bv2nat_shl_ge) (mkNatLit w) (mkNatLit k) tt.exprs[x]! hge)
      let pf ← match tt.kinds[b]! with
        | .bvConst _ _ => pure base
        | _ =>
          let hbk ← proveGroundProp (← mkEq (← mkAppM ``BitVec.toNat #[tt.exprs[b]!]) (mkNatLit k))
          let shApp ← mkAppM ``HShiftLeft.hShiftLeft #[tt.exprs[x]!, mkNatLit k]
          let hEqBv ← mkCongrArg shApp.appFn! hbk
          let hToNat ← mkCongrArg (mkApp (mkConst ``BitVec.toNat) (mkNatLit w)) hEqBv
          let hInt ← mkCongrArg (mkConst ``Int.ofNat) hToNat
          mkEqTrans hInt base
      return mkApp hyps[0]! pf
    | "Bv2NatMaskPow2" =>
      let .bvAnd a b := tt.kinds[term]! | throwError "bv_smt: Bv2NatMaskPow2"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatMaskPow2 non-BV"
      let (xId, cId, mVal, swapped) ←
        if let some (_, v) := evalConstBvTerm? tt b then pure (a, b, v, false)
        else if let some (_, v) := evalConstBvTerm? tt a then pure (b, a, v, true)
        else throwError "bv_smt: Bv2NatMaskPow2 no const operand"
      let some k := log2Exact? (mVal + 1) | throwError "bv_smt: Bv2NatMaskPow2 not 2^k - 1"
      let hk ← proveGroundProp (← mkAppM ``LE.le #[mkNatLit k, mkNatLit w])
      let base := mkApp4 (mkConst ``bv2nat_mask_pow2) (mkNatLit w) (mkNatLit k) tt.exprs[xId]! hk
      let pf ← rewriteBvOpWithConst ``HAnd.hAnd ``BitVec.and_comm w tt.exprs[xId]! tt.exprs[cId]! swapped mVal base
      return mkApp hyps[0]! pf
    | "Bv2NatAlignPow2" =>
      let .bvAnd a b := tt.kinds[term]! | throwError "bv_smt: Bv2NatAlignPow2"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatAlignPow2 non-BV"
      let (xId, cId, mVal, swapped) ←
        if let some (_, v) := evalConstBvTerm? tt b then pure (a, b, v, false)
        else if let some (_, v) := evalConstBvTerm? tt a then pure (b, a, v, true)
        else throwError "bv_smt: Bv2NatAlignPow2 no const operand"
      let comp := (2 ^ w - 1) - mVal
      let some k := log2Exact? (comp + 1) | throwError "bv_smt: Bv2NatAlignPow2 not ~(2^k - 1)"
      let hk ← proveGroundProp (← mkAppM ``LE.le #[mkNatLit k, mkNatLit w])
      let base := mkApp4 (mkConst ``bv2nat_align_pow2) (mkNatLit w) (mkNatLit k) tt.exprs[xId]! hk
      -- Note `base` has `x &&& ~~~(BitVec.ofNat w (2^k - 1))`; bridge `cExpr` to `~~~(BitVec.ofNat w (2^k - 1))`!
      let canonNotMask ← mkAppM ``Complement.complement #[mkBvLit w (2 ^ k - 1)]
      let hc ← proveGroundProp (← mkEq tt.exprs[cId]! canonNotMask)
      let opCanon ← mkAppM ``HAnd.hAnd #[tt.exprs[xId]!, canonNotMask]
      let hOp ← mkCongrArg opCanon.appFn! hc
      let hFull ← if swapped then
          mkEqTrans (← mkAppM ``BitVec.and_comm #[tt.exprs[cId]!, tt.exprs[xId]!]) hOp
        else pure hOp
      let hToNat ← mkCongrArg (mkApp (mkConst ``BitVec.toNat) (mkNatLit w)) hFull
      let hInt ← mkCongrArg (mkConst ``Int.ofNat) hToNat
      let pf ← mkEqTrans hInt base
      return mkApp hyps[0]! pf
    | "Bv2NatNot" =>
      let .bvNot x := tt.kinds[term]! | throwError "bv_smt: Bv2NatNot"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatNot non-BV"
      return mkApp hyps[0]! (mkApp2 (mkConst ``bv2nat_not) (mkNatLit w) tt.exprs[x]!)
    | "Bv2NatMulConst" =>
      let .bvMul a b := tt.kinds[term]! | throwError "bv_smt: Bv2NatMulConst"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: Bv2NatMulConst non-BV"
      let (xId, cId, cVal, swapped) ←
        if let some (_, v) := evalConstBvTerm? tt b then pure (a, b, v, false)
        else if let some (_, v) := evalConstBvTerm? tt a then pure (b, a, v, true)
        else throwError "bv_smt: Bv2NatMulConst no const operand"
      let base := mkApp3 (mkConst ``bv2nat_mul_const) (mkNatLit w) tt.exprs[xId]! (mkNatLit cVal)
      let pf ← rewriteBvOpWithConst ``HMul.hMul ``BitVec.mul_comm w tt.exprs[xId]! tt.exprs[cId]! swapped cVal base
      return mkApp hyps[0]! pf
    | "Int2BvMod" =>
      let .int2Bv w x := tt.kinds[term]! | throwError "bv_smt: Int2BvMod"
      return mkApp hyps[0]! (mkApp2 (mkConst ``bv2nat_int2bv) (mkNatLit w) tt.exprs[x]!)
    | "BvEqBridge" =>
      let .eq a b := tt.kinds[term]! | throwError "bv_smt: BvEqBridge"
      let .bv w := tt.sorts[a]! | throwError "bv_smt: BvEqBridge non-BV"
      let hiff := mkApp3 (mkConst ``bv_eq_iff_toNat_int) (mkNatLit w) tt.exprs[a]! tt.exprs[b]!
      if !cl[0]!.pos then
        return mkApp hyps[1]! (← mkAppM ``Iff.mp #[hiff, hyps[0]!])
      else
        return mkApp hyps[0]! (← mkAppM ``Iff.mpr #[hiff, hyps[1]!])
    | "BvCmpBridge" =>
      match tt.kinds[term]! with
      | .bvULt a b =>
        let .bv w := tt.sorts[a]! | throwError "bv_smt: BvCmpBridge non-BV"
        let hiff := mkApp3 (mkConst ``bv_ult_iff_int) (mkNatLit w) tt.exprs[a]! tt.exprs[b]!
        if !cl[0]!.pos then
          return mkApp hyps[1]! (← mkAppM ``Iff.mp #[hiff, hyps[0]!])
        else
          return mkApp hyps[0]! (← mkAppM ``Iff.mpr #[hiff, hyps[1]!])
      | .bvULe a b =>
        let .bv w := tt.sorts[a]! | throwError "bv_smt: BvCmpBridge non-BV"
        let hiff := mkApp3 (mkConst ``bv_ule_iff_int) (mkNatLit w) tt.exprs[a]! tt.exprs[b]!
        if !cl[0]!.pos then
          return mkApp hyps[1]! (← mkAppM ``Iff.mp #[hiff, hyps[0]!])
        else
          return mkApp hyps[0]! (← mkAppM ``Iff.mpr #[hiff, hyps[1]!])
      | .bvSLt a b | .bvSLe a b =>
        let isLt := match tt.kinds[term]! with | .bvSLt _ _ => true | _ => false
        let .bv w := tt.sorts[a]! | throwError "bv_smt: BvCmpBridge non-BV"
        let wE := mkNatLit w
        let aE := tt.exprs[a]!
        let bE := tt.exprs[b]!
        let hw ← proveGroundProp (← mkAppM ``LT.lt #[mkNatLit 0, wE])
        if cl.size == 3 then
          if !cl[0]!.pos then
            -- `[-a_neg, +b_neg, +cmp]` -> `hyps[0] : half ≤ a`, `hyps[1] : ¬(half ≤ b)`, `hyps[2] : cmp → False`
            let lem := if isLt then ``bv_slt_neg_nonneg else ``bv_sle_neg_nonneg
            return mkApp hyps[2]! (mkApp6 (mkConst lem) wE aE bE hw hyps[0]! hyps[1]!)
          else
            -- `[+a_neg, -b_neg, -cmp]` -> `hyps[0] : ¬(half ≤ a)`, `hyps[1] : half ≤ b`, `hyps[2] : cmp = true`
            let lem := if isLt then ``bv_slt_nonneg_neg else ``bv_sle_nonneg_neg
            let hFalse := mkApp6 (mkConst lem) wE aE bE hw hyps[0]! hyps[1]!
            let hEq ← mkEqTrans (← mkEqSymm hyps[2]!) hFalse
            return mkApp4 (mkConst ``Bool.noConfusion [0]) mkFalseExpr
              (mkConst ``Bool.true) (mkConst ``Bool.false) hEq
        else
          -- 4-literal same-sign clauses:
          let lem := match isLt, !cl[0]!.pos with
            | true, true => ``bv_slt_same_sign_neg
            | true, false => ``bv_slt_same_sign_nonneg
            | false, true => ``bv_sle_same_sign_neg
            | false, false => ``bv_sle_same_sign_nonneg
          let hiff := mkApp6 (mkConst lem) wE aE bE hw hyps[0]! hyps[1]!
          if !cl[2]!.pos then
            return mkApp hyps[3]! (← mkAppM ``Iff.mp #[hiff, hyps[2]!])
          else
            return mkApp hyps[2]! (← mkAppM ``Iff.mpr #[hiff, hyps[3]!])
      | _ => throwError "bv_smt: BvCmpBridge unexpected term"
    | "BvOrPow2Split" =>
      let .bvOr a b := tt.kinds[term]! | throwError "bv_smt: BvOrPow2Split"
      let .bv w := tt.sorts[term]! | throwError "bv_smt: BvOrPow2Split non-BV"
      let (xId, cId, cVal, swapped) ←
        if let some (_, v) := evalConstBvTerm? tt b then pure (a, b, v, false)
        else if let some (_, v) := evalConstBvTerm? tt a then pure (b, a, v, true)
        else throwError "bv_smt: BvOrPow2Split no const"
      let some k := log2Exact? cVal | throwError "bv_smt: BvOrPow2Split not pow2"
      let wE := mkNatLit w
      let xE := tt.exprs[xId]!
      let base ←
        if k == w - 1 then
          let hw ← proveGroundProp (← mkAppM ``LT.lt #[mkNatLit 0, wE])
          if !cl[0]!.pos then
            pure (mkApp4 (mkConst ``bv_or_msb_lt) wE xE hw hyps[0]!)
          else
            pure (mkApp4 (mkConst ``bv_or_msb_ge) wE xE hw hyps[0]!)
        else if k == 0 then
          let hw ← proveGroundProp (← mkAppM ``LT.lt #[mkNatLit 0, wE])
          if !cl[0]!.pos then
            pure (mkApp4 (mkConst ``bv_or_pow2_bit0_zero) wE xE hw hyps[0]!)
          else
            pure (mkApp4 (mkConst ``bv_or_pow2_bit0_one) wE xE hw hyps[0]!)
        else
          let hk ← proveGroundProp (← mkAppM ``LT.lt #[mkNatLit k, wE])
          if !cl[0]!.pos then
            pure (mkApp5 (mkConst ``bv_or_pow2_zero) wE (mkNatLit k) xE hk hyps[0]!)
          else
            pure (mkApp5 (mkConst ``bv_or_pow2_one) wE (mkNatLit k) xE hk hyps[0]!)
      let pf ← rewriteBvOpWithConst ``HOr.hOr ``BitVec.or_comm w xE tt.exprs[cId]! swapped cVal base
      return mkApp hyps[1]! pf
    | other => throwError "bv_smt: unsupported BvRewrite rule `{other}`"

def reconstructBvBitblastLeaf (tt : TermTable) (cl : Array CertLit) : MetaM Expr := do
  let ty := clauseType tt cl
  let mvar ← mkFreshExprMVar ty
  try
    ProofLib.BV.KernelSat.Meta.bvKernelGoal mvar.mvarId! (useNormalize := true)
  catch e =>
    throwError "bv_smt: BvBitblastLeaf reconstruction failed on clause ({cl.size} lits) `{ty}`:\n{e.toMessageData}"
  let pf ← instantiateMVars mvar
  if pf.hasExprMVar then
    throwError "bv_smt: BvBitblastLeaf left unresolved metavariables in clause `{ty}`"
  return pf

end ProofLib.BV.BvSmt
