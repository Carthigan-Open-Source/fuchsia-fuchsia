/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Solvers.NatAlgebraLemmas
public meta import Lean
public meta import ProofLib.Solvers.NatAlgebraLemmas

/-!
# Mathlib-Free Reflective Semiring/Ring/Mod & Radix-2^k Euclidean Solver (`ProofLib.Solvers.NatAlgebra`)

- **Layer / Role**: Untrusted pure arithmetic automation (`ProofLib:Proof`, zero Mathlib imports,
  zero extra axioms).
- **Purpose**: Exports two complementary deterministic tactics:
  - `nat_ring`: Zero-axiom reflective commutative semiring/ring normalizer for exact `Nat` and `Int`
    polynomial equalities (including symbolic exponent splitting `2 ^ (s + 7) = 128 * 2 ^ s`) and
    symbolic/concrete modular polynomial congruences (`lhs % m = rhs % m`).
  - `nat_divmod`: Deterministic radix-`2^k` Euclidean `div`/`mod`/shift/mask/alignment solver that
    lowers `<<<`/`>>>`/`&&& (2^k - 1)`, simplifies nested `div`/`mod`/Horner quotients, harvests
    `BitVec.isLt` / `Nat.mod_lt` upper bounds to eliminate `e % d` (`Nat.mod_eq_of_lt`) and
    `e / d` (`Nat.div_eq_of_lt`) automatically, discharges `e % d = 0` divisibility/alignment
    obligations, and closes residuals via `omega` or `nat_ring`.
-/

set_option autoImplicit false

public section

attribute [nat_divmod_norm]
  Nat.shiftLeft_eq
  Nat.shiftRight_eq_div_pow
  Carbon.Solvers.nat_and_mask_eq_mod
  Carbon.Solvers.nat_and_1 Carbon.Solvers.nat_and_3 Carbon.Solvers.nat_and_7
  Carbon.Solvers.nat_and_15 Carbon.Solvers.nat_and_31 Carbon.Solvers.nat_and_63
  Carbon.Solvers.nat_and_127 Carbon.Solvers.nat_and_255
  Carbon.Solvers.nat_and_65535 Carbon.Solvers.nat_and_u32
  Nat.div_div_eq_div_mul
  Nat.mod_mod
  Nat.mod_mul_right_mod
  Nat.mod_mul_right_div_self
  Nat.mul_add_mod
  Carbon.Solvers.nat_mul_add_mod_right
  Carbon.Solvers.nat_add_mul_mod_left
  Carbon.Solvers.nat_add_mul_mod_right
  Nat.mul_mod_right
  Nat.mul_mod_left
  Nat.mod_self
  Nat.zero_mod
  Nat.zero_div
  Nat.div_one
  Nat.mod_one

end

public meta section

namespace Carbon.Solvers

open Lean Meta Elab Tactic Term

/-! ## 1. Expression Reification Helpers (`Nat`, `Nat mod m`, `Int`) -/

private structure VarTable where
  vars : Array Expr := #[]

private def VarTable.intern (st : IO.Ref VarTable) (e : Expr) : MetaM Nat := do
  let tbl ← st.get
  for i in [:tbl.vars.size] do
    if tbl.vars[i]! == e then
      return i
    if ← withTransparency .reducible (isDefEq tbl.vars[i]! e) then
      return i
  let idx := tbl.vars.size
  st.set { vars := tbl.vars.push e }
  return idx

/-- Build `fun i : Nat => List.getD [v0, v1, ...] i defaultVal` so `env k` reduces to `vk` by `rfl`. -/
private def mkEnvLambda (ty : Expr) (vars : Array Expr) (defaultVal : Expr) : MetaM Expr := do
  let listExpr ← mkListLit ty vars.toList
  withLocalDeclD `i (mkConst ``Nat) fun i => do
    let body ← mkAppM ``List.getD #[listExpr, i, defaultVal]
    mkLambdaFVars #[i] body

/-- Extract a small concrete `Nat` literal from a `Nat`-typed `Expr`. -/
private def getNatLit? (e : Expr) : Option Nat :=
  if let .lit (.natVal n) := e then some n
  else if e.isAppOfArity ``OfNat.ofNat 3 then
    if e.getAppArgs[0]!.isConstOf ``Nat then
      match e.getAppArgs[1]! with
      | .lit (.natVal n) => some n
      | _ => none
    else none
  else if e.isConstOf ``Nat.zero then some 0
  else none

/-- Extract a concrete `Int` literal from an `Expr` (supports `OfNat.ofNat`, `Int.ofNat`, `Neg.neg`). -/
private partial def getIntLit? (e : Expr) : Option Int :=
  if e.isAppOfArity ``OfNat.ofNat 3 then
    match e.getAppArgs[1]! with
    | .lit (.natVal n) => some (Int.ofNat n)
    | _ => none
  else if e.isAppOfArity ``Int.ofNat 1 then
    (getNatLit? e.getAppArgs[0]!).map Int.ofNat
  else if e.isAppOfArity ``Neg.neg 3 then
    (getIntLit? e.getAppArgs[2]!).map (- ·)
  else if e.isAppOfArity ``Int.negOfNat 1 then
    (getNatLit? e.getAppArgs[0]!).map fun n => - (Int.ofNat n)
  else none

/-- Match binary `HAdd`/`Nat.add`/`Int.add`. -/
private def matchAdd? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HAdd.hAdd 6 then some (e.getAppArgs[4]!, e.getAppArgs[5]!)
  else if e.isAppOfArity ``Nat.add 2 || e.isAppOfArity ``Int.add 2 then
    some (e.getAppArgs[0]!, e.getAppArgs[1]!)
  else none

/-- Match binary `HSub`/`Int.sub`. -/
private def matchSub? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HSub.hSub 6 then some (e.getAppArgs[4]!, e.getAppArgs[5]!)
  else if e.isAppOfArity ``Int.sub 2 then some (e.getAppArgs[0]!, e.getAppArgs[1]!)
  else none

/-- Match binary `HMul`/`Nat.mul`/`Int.mul`. -/
private def matchMul? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HMul.hMul 6 then some (e.getAppArgs[4]!, e.getAppArgs[5]!)
  else if e.isAppOfArity ``Nat.mul 2 || e.isAppOfArity ``Int.mul 2 then
    some (e.getAppArgs[0]!, e.getAppArgs[1]!)
  else none

/-- Match binary `HPow`/`Nat.pow`/`Int.pow`. -/
private def matchPow? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HPow.hPow 6 then some (e.getAppArgs[4]!, e.getAppArgs[5]!)
  else if e.isAppOfArity ``Nat.pow 2 || e.isAppOfArity ``Int.pow 2 then
    some (e.getAppArgs[0]!, e.getAppArgs[1]!)
  else none

/-- Match binary `Nat` modulo (`HMod.hMod` over `Nat` or `Nat.mod`). -/
private def matchMod? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HMod.hMod 6 then
    let args := e.getAppArgs
    if args[0]!.isConstOf ``Nat && args[1]!.isConstOf ``Nat && args[2]!.isConstOf ``Nat then
      some (args[4]!, args[5]!)
    else none
  else if e.isAppOfArity ``Nat.mod 2 then some (e.getAppArgs[0]!, e.getAppArgs[1]!)
  else none

/-- Match binary `Nat` division (`HDiv.hDiv` over `Nat` or `Nat.div`). -/
private def matchDiv? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HDiv.hDiv 6 then
    let args := e.getAppArgs
    if args[0]!.isConstOf ``Nat && args[1]!.isConstOf ``Nat && args[2]!.isConstOf ``Nat then
      some (args[4]!, args[5]!)
    else none
  else if e.isAppOfArity ``Nat.div 2 then some (e.getAppArgs[0]!, e.getAppArgs[1]!)
  else none

/-- Reify a `Nat` expression into a reflected `Carbon.Solvers.NExpr`. -/
private partial def reifyNExpr (tbl : IO.Ref VarTable) (e : Expr) : MetaM Expr := do
  let e ← instantiateMVars e
  if let some n := getNatLit? e then
    return mkApp (mkConst ``Carbon.Solvers.NExpr.const) (mkNatLit n)
  if let some (a, b) := matchAdd? e then
    let ea ← reifyNExpr tbl a
    let eb ← reifyNExpr tbl b
    return mkApp2 (mkConst ``Carbon.Solvers.NExpr.add) ea eb
  if e.isAppOfArity ``Nat.succ 1 then
    let ea ← reifyNExpr tbl e.getAppArgs[0]!
    let one := mkApp (mkConst ``Carbon.Solvers.NExpr.const) (mkNatLit 1)
    return mkApp2 (mkConst ``Carbon.Solvers.NExpr.add) ea one
  if let some (a, b) := matchMul? e then
    let ea ← reifyNExpr tbl a
    let eb ← reifyNExpr tbl b
    return mkApp2 (mkConst ``Carbon.Solvers.NExpr.mul) ea eb
  if let some (a, kExpr) := matchPow? e then
    if let some k := getNatLit? kExpr then
      if k ≤ 16 then
        let ea ← reifyNExpr tbl a
        return mkApp2 (mkConst ``Carbon.Solvers.NExpr.pow) ea (mkNatLit k)
  let idx ← VarTable.intern tbl e
  return mkApp (mkConst ``Carbon.Solvers.NExpr.var) (mkNatLit idx)

/-- Reify a `Nat` expression modulo `modExpr` into `Carbon.Solvers.NModExpr`. -/
private partial def reifyNModExpr (tbl : IO.Ref VarTable) (modExpr : Expr) (e : Expr) :
    MetaM Expr := do
  let e ← instantiateMVars e
  if e == modExpr || (← withTransparency .reducible (isDefEq e modExpr)) then
    return mkConst ``Carbon.Solvers.NModExpr.modZero
  if let some (a, m2) := matchMod? e then
    if m2 == modExpr || (← withTransparency .reducible (isDefEq m2 modExpr)) then
      let ea ← reifyNModExpr tbl modExpr a
      return mkApp (mkConst ``Carbon.Solvers.NModExpr.innerMod) ea
  if let some n := getNatLit? e then
    return mkApp (mkConst ``Carbon.Solvers.NModExpr.const) (mkNatLit n)
  if let some (a, b) := matchAdd? e then
    let ea ← reifyNModExpr tbl modExpr a
    let eb ← reifyNModExpr tbl modExpr b
    return mkApp2 (mkConst ``Carbon.Solvers.NModExpr.add) ea eb
  if e.isAppOfArity ``Nat.succ 1 then
    let ea ← reifyNModExpr tbl modExpr e.getAppArgs[0]!
    let one := mkApp (mkConst ``Carbon.Solvers.NModExpr.const) (mkNatLit 1)
    return mkApp2 (mkConst ``Carbon.Solvers.NModExpr.add) ea one
  if let some (a, b) := matchMul? e then
    let ea ← reifyNModExpr tbl modExpr a
    let eb ← reifyNModExpr tbl modExpr b
    return mkApp2 (mkConst ``Carbon.Solvers.NModExpr.mul) ea eb
  if let some (a, kExpr) := matchPow? e then
    if let some k := getNatLit? kExpr then
      if k ≤ 16 then
        let ea ← reifyNModExpr tbl modExpr a
        return mkApp2 (mkConst ``Carbon.Solvers.NModExpr.pow) ea (mkNatLit k)
  let idx ← VarTable.intern tbl e
  return mkApp (mkConst ``Carbon.Solvers.NModExpr.var) (mkNatLit idx)

/-- Convert a Lean `Int` value to an `Expr` of type `Int`. -/
private def mkIntLitExpr (z : Int) : Expr :=
  if z ≥ 0 then
    mkApp (mkConst ``Int.ofNat) (mkNatLit z.toNat)
  else
    mkApp (mkConst ``Int.negSucc) (mkNatLit ((-z).toNat - 1))

/-- Reify an `Int` expression into a reflected `Carbon.Solvers.IExpr`. -/
private partial def reifyIExpr (tbl : IO.Ref VarTable) (e : Expr) : MetaM Expr := do
  let e ← instantiateMVars e
  if let some z := getIntLit? e then
    return mkApp (mkConst ``Carbon.Solvers.IExpr.const) (mkIntLitExpr z)
  if e.isAppOfArity ``Neg.neg 3 || e.isAppOfArity ``Int.neg 1 then
    let a := if e.isAppOf ``Neg.neg then e.getAppArgs[2]! else e.getAppArgs[0]!
    let ea ← reifyIExpr tbl a
    return mkApp (mkConst ``Carbon.Solvers.IExpr.neg) ea
  if let some (a, b) := matchAdd? e then
    let ea ← reifyIExpr tbl a
    let eb ← reifyIExpr tbl b
    return mkApp2 (mkConst ``Carbon.Solvers.IExpr.add) ea eb
  if let some (a, b) := matchSub? e then
    let ea ← reifyIExpr tbl a
    let eb ← reifyIExpr tbl b
    return mkApp2 (mkConst ``Carbon.Solvers.IExpr.sub) ea eb
  if let some (a, b) := matchMul? e then
    let ea ← reifyIExpr tbl a
    let eb ← reifyIExpr tbl b
    return mkApp2 (mkConst ``Carbon.Solvers.IExpr.mul) ea eb
  if let some (a, kExpr) := matchPow? e then
    if let some k := getNatLit? kExpr then
      if k ≤ 16 then
        let ea ← reifyIExpr tbl a
        return mkApp2 (mkConst ``Carbon.Solvers.IExpr.pow) ea (mkNatLit k)
  let idx ← VarTable.intern tbl e
  return mkApp (mkConst ``Carbon.Solvers.IExpr.var) (mkNatLit idx)

/-! ## 2. `nat_ring` Tactic Core -/

/-- Prove `Nat`/`Int` commutative semiring/ring or modular polynomial equality via zero-axiom
    reflection (scoped to the main goal via `focus`). -/
def natRingCore : TacticM Unit := focus do
  -- Pre-expand symbolic exponent sums `a ^ (b + c) = a ^ b * a ^ c` cleanly
  evalTactic (← `(tactic| try simp only [Nat.pow_add, Int.pow_add]))
  if (← getGoals).isEmpty then return
  withMainContext do
    let g ← getMainGoal
    let tgt ← instantiateMVars (← g.getType)
    let some (ty, lhs, rhs) := tgt.eq?
      | throwError "nat_ring: goal must be an equality `lhs = rhs` over `Nat` or `Int`\n  {tgt}"
    let ty ← whnfR ty
    -- Case 1: `Nat` exact or modular polynomial equality
    if ty.isConstOf ``Nat then
      -- 1a. Modular equality `lhs' % m = rhs' % m` (symbolic or concrete `m`)
      if let (some (a, m1), some (b, m2)) := (matchMod? lhs, matchMod? rhs) then
        if m1 == m2 || (← withTransparency .reducible (isDefEq m1 m2)) then
          let tbl ← IO.mkRef ({} : VarTable)
          let ea ← reifyNModExpr tbl m1 a
          let eb ← reifyNModExpr tbl m1 b
          let vars := (← tbl.get).vars
          let env ← mkEnvLambda (mkConst ``Nat) vars (mkNatLit 0)
          -- If modulus is concrete > 0, use coefficient-reducing `nat_mod_ring_reflect_const`
          if let some mc := getNatLit? m1 then
            if mc > 0 then
              let normA := mkApp2 (mkConst ``Carbon.Solvers.nPolyMod) m1
                (mkApp (mkConst ``Carbon.Solvers.normNModExpr) ea)
              let normB := mkApp2 (mkConst ``Carbon.Solvers.nPolyMod) m1
                (mkApp (mkConst ``Carbon.Solvers.normNModExpr) eb)
              if ← isDefEq normA normB then
                let prf := mkApp4 (mkConst ``Carbon.Solvers.nat_mod_ring_reflect_const)
                  m1 env ea eb
                let prf := mkApp prf (← mkEqRefl normA)
                g.assign prf
                return
          -- Symbolic modulus (or concrete fallback): `nat_mod_ring_reflect_sym`
          let normA := mkApp (mkConst ``Carbon.Solvers.normNModExpr) ea
          let normB := mkApp (mkConst ``Carbon.Solvers.normNModExpr) eb
          if ← isDefEq normA normB then
            let prf := mkApp4 (mkConst ``Carbon.Solvers.nat_mod_ring_reflect_sym)
              m1 env ea eb
            let prf := mkApp prf (← mkEqRefl normA)
            g.assign prf
            return
          throwError "nat_ring: normalized modular polynomials do not match\n  LHS: {lhs}\n  RHS: {rhs}"
      -- 1b. Exact `Nat` polynomial equality `lhs = rhs`
      let tbl ← IO.mkRef ({} : VarTable)
      let e1 ← reifyNExpr tbl lhs
      let e2 ← reifyNExpr tbl rhs
      let vars := (← tbl.get).vars
      let env ← mkEnvLambda (mkConst ``Nat) vars (mkNatLit 0)
      let norm1 := mkApp (mkConst ``Carbon.Solvers.normNExpr) e1
      let norm2 := mkApp (mkConst ``Carbon.Solvers.normNExpr) e2
      if ← isDefEq norm1 norm2 then
        let prf := mkApp4 (mkConst ``Carbon.Solvers.nat_ring_reflect)
          env e1 e2 (← mkEqRefl norm1)
        g.assign prf
        return
      throwError "nat_ring: normalized `Nat` polynomials do not match\n  LHS: {lhs}\n  RHS: {rhs}"
    -- Case 2: `Int` commutative ring equality
    if ty.isConstOf ``Int then
      let tbl ← IO.mkRef ({} : VarTable)
      let e1 ← reifyIExpr tbl lhs
      let e2 ← reifyIExpr tbl rhs
      let vars := (← tbl.get).vars
      let env ← mkEnvLambda (mkConst ``Int) vars (mkIntLitExpr 0)
      let norm1 := mkApp (mkConst ``Carbon.Solvers.normIExpr) e1
      let norm2 := mkApp (mkConst ``Carbon.Solvers.normIExpr) e2
      if ← isDefEq norm1 norm2 then
        let prf := mkApp4 (mkConst ``Carbon.Solvers.int_ring_reflect)
          env e1 e2 (← mkEqRefl norm1)
        g.assign prf
        return
      throwError "nat_ring: normalized `Int` polynomials do not match\n  LHS: {lhs}\n  RHS: {rhs}"
    throwError "nat_ring: unsupported equality type `{ty}` (expected `Nat` or `Int`)"

/-! ## 3. `nat_divmod` Tactic Core -/

/-- Collect `BitVec.toNat x` expressions across an `Expr` to harvest `BitVec.isLt x : x.toNat < 2 ^ w`. -/
private def collectBitVecToNats (e : Expr) (acc : Array Expr) : Array Expr :=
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

/-- Try to prove a `Nat` side condition using `omega` with harvested `BitVec.isLt` bounds. -/
private def tryProveBound (prop : Expr) (bvToNats : Array Expr) : TermElabM (Option Expr) := do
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
      evalTactic (← `(tactic| first | rfl | assumption | omega))
    pure gs.isEmpty
  catch _ =>
    pure false
  if ok then
    return some (← instantiateMVars mvar)
  return none

/-- Prove `lhs % d = 0` structurally for powers of two, sums, differences, and products. -/
private partial def tryProveModZero (lhs d : Expr) (bvToNats : Array Expr) (depth : Nat := 12) :
    TermElabM (Option Expr) := do
  if depth == 0 then return none
  -- Direct `0 % d = 0` or `d % d = 0` or `omega`
  if let some 0 := getNatLit? lhs then
    return some (← mkAppM ``Nat.zero_mod #[d])
  if lhs == d || (← withTransparency .reducible (isDefEq lhs d)) then
    return some (← mkAppM ``Nat.mod_self #[d])
  -- Power divisibility: `b ^ k % b ^ j = 0` when `j ≤ k` (or concrete `2^j` literal like `8`, `16`, ...)
  if let some (b1, k) := matchPow? lhs then
    if let some (b2, j) := matchPow? d then
      if b1 == b2 || (← withTransparency .reducible (isDefEq b1 b2)) then
        if let some hLe ← tryProveBound (← mkAppM ``LE.le #[j, k]) bvToNats then
          return some (← mkAppM ``Carbon.Solvers.pow_mod_pow_eq_zero #[b1, k, j, hLe])
    -- Concrete power-of-two divisor `d = 2^j` (e.g. `2, 4, 8, 16, 32, 64, 128, 256, 4096`)
    if let some 2 := getNatLit? b1 then
      if let some dc := getNatLit? d then
        if dc > 0 && (dc &&& (dc - 1)) == 0 then
          let j := Nat.log2 dc
          if 2 ^ j == dc then
            if let some hLe ← tryProveBound (← mkAppM ``LE.le #[mkNatLit j, k]) bvToNats then
              let pPow ← mkAppM ``Carbon.Solvers.pow_mod_pow_eq_zero #[b1, k, mkNatLit j, hLe]
              let expected ← mkEq (← mkAppM ``HMod.hMod #[lhs, d]) (mkNatLit 0)
              return some (← mkExpectedTypeHint pPow expected)
  -- Sum: `(a + b) % d = 0`
  if let some (a, b) := matchAdd? lhs then
    if let some ha ← tryProveModZero a d bvToNats (depth - 1) then
      if let some hb ← tryProveModZero b d bvToNats (depth - 1) then
        return some (← mkAppM ``Carbon.Solvers.add_mod_eq_zero #[a, b, d, ha, hb])
  -- Difference: `(a - b) % d = 0`
  if let some (a, b) := matchSub? lhs then
    if let some ha ← tryProveModZero a d bvToNats (depth - 1) then
      if let some hb ← tryProveModZero b d bvToNats (depth - 1) then
        return some (← mkAppM ``Carbon.Solvers.sub_mod_eq_zero #[a, b, d, ha, hb])
  -- Product: `(a * b) % d = 0`
  if let some (a, b) := matchMul? lhs then
    if a == d || (← withTransparency .reducible (isDefEq a d)) then
      return some (← mkAppM ``Carbon.Solvers.mul_self_mod_eq_zero_left #[d, b])
    if b == d || (← withTransparency .reducible (isDefEq b d)) then
      return some (← mkAppM ``Carbon.Solvers.mul_self_mod_eq_zero_right #[a, d])
    if let some ha ← tryProveModZero a d bvToNats (depth - 1) then
      return some (← mkAppM ``Carbon.Solvers.mul_mod_eq_zero_left #[a, b, d, ha])
    if let some hb ← tryProveModZero b d bvToNats (depth - 1) then
      return some (← mkAppM ``Carbon.Solvers.mul_mod_eq_zero_right #[a, b, d, hb])
  -- Fallback: direct `omega` / `assumption`
  tryProveBound (← mkEq (← mkAppM ``HMod.hMod #[lhs, d]) (mkNatLit 0)) bvToNats

/-- Bottom-up single-pass rewrite of `e % d → e` (when `e < d`), `e / d → 0` (when `e < d`),
    and `(a * q + r) / a → q + r / a` (when `0 < a`). -/
private partial def rewriteEuclideanPass (e : Expr) (bvToNats : Array Expr) :
    TermElabM (Option (Expr × Expr)) := do
  if e.hasLooseBVars then return none
  -- 1. `a % d` with `a < d` → `a`
  if let some (a, d) := matchMod? e then
    if let some hLt ← tryProveBound (← mkAppM ``LT.lt #[a, d]) bvToNats then
      let prf ← mkAppM ``Carbon.Solvers.nat_mod_eq_of_lt_explicit #[a, d, hLt]
      return some (a, prf)
  -- 2. `a / d` with `a < d` → `0`, or `(d * q + r) / d` → `q + r / d`, or `(d * q) / d` → `q`
  if let some (num, d) := matchDiv? e then
    if let some hLt ← tryProveBound (← mkAppM ``LT.lt #[num, d]) bvToNats then
      let prf ← mkAppM ``Carbon.Solvers.nat_div_eq_zero_of_lt_explicit #[num, d, hLt]
      return some (mkNatLit 0, prf)
    if let some (x, y) := matchAdd? num then
      if let some (u, v) := matchMul? x then
        if u == d || (← withTransparency .reducible (isDefEq u d)) then
          if let some hPos ← tryProveBound (← mkAppM ``LT.lt #[mkNatLit 0, d]) bvToNats then
            let prf ← mkAppM ``Nat.mul_add_div #[hPos, v, y]
            return some ((← inferType prf).appArg!, prf)
        if v == d || (← withTransparency .reducible (isDefEq v d)) then
          if let some hPos ← tryProveBound (← mkAppM ``LT.lt #[mkNatLit 0, d]) bvToNats then
            let prf ← mkAppM ``Carbon.Solvers.nat_mul_add_div_right #[d, u, y, hPos]
            return some ((← inferType prf).appArg!, prf)
      if let some (u, v) := matchMul? y then
        if u == d || (← withTransparency .reducible (isDefEq u d)) then
          if let some hPos ← tryProveBound (← mkAppM ``LT.lt #[mkNatLit 0, d]) bvToNats then
            let prf ← mkAppM ``Carbon.Solvers.nat_add_mul_div_left #[d, v, x, hPos]
            return some ((← inferType prf).appArg!, prf)
        if v == d || (← withTransparency .reducible (isDefEq v d)) then
          if let some hPos ← tryProveBound (← mkAppM ``LT.lt #[mkNatLit 0, d]) bvToNats then
            let prf ← mkAppM ``Carbon.Solvers.nat_add_mul_div_right #[d, u, x, hPos]
            return some ((← inferType prf).appArg!, prf)
    if let some (u, v) := matchMul? num then
      if u == d || (← withTransparency .reducible (isDefEq u d)) then
        if let some hPos ← tryProveBound (← mkAppM ``LT.lt #[mkNatLit 0, d]) bvToNats then
          let prf ← mkAppM ``Nat.mul_div_right #[v, hPos]
          return some (v, prf)
      if v == d || (← withTransparency .reducible (isDefEq v d)) then
        if let some hPos ← tryProveBound (← mkAppM ``LT.lt #[mkNatLit 0, d]) bvToNats then
          let prf ← mkAppM ``Nat.mul_div_left #[u, hPos]
          return some (u, prf)
  -- Recurse on children (find first rewritable subterm)
  match e with
  | .app f a =>
    if let some res ← rewriteEuclideanPass a bvToNats then return some res
    rewriteEuclideanPass f bvToNats
  | _ => return none

/-- Deterministic radix-`2^k` Euclidean `div`/`mod`/shift/mask/alignment solver (scoped via `focus`). -/
def natDivModCore : TacticM Unit := focus do
  -- Stage 1: normalize shifts, power-of-2 masks, and nested `div`/`mod`
  evalTactic (← `(tactic| try simp only [nat_divmod_norm]))
  if (← getGoals).isEmpty then return
  -- Stage 2: collect `BitVec.toNat` terms across goal and hypotheses
  let bvToNats : Array Expr ← withMainContext do
    let tgt ← instantiateMVars (← getMainTarget)
    let mut acc := collectBitVecToNats tgt #[]
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        acc := collectBitVecToNats (← instantiateMVars decl.type) acc
    pure acc
  -- Stage 3: bottom-up Euclidean cancellation (`e % d → e`, `e / d → 0`, `(a*q + r) / a → q + r/a`)
  for _ in [:8] do
    if (← getGoals).isEmpty then return
    let changed ← withMainContext do
      let tgt ← instantiateMVars (← getMainTarget)
      if let some (_, prf) ← rewriteEuclideanPass tgt bvToNats then
        let saved ← saveState
        let hName ← mkFreshUserName `hdivmod
        let g ← getMainGoal
        let hTy ← inferType prf
        let g' ← g.assert hName hTy prf
        let (fvar, g'') ← g'.intro1P
        replaceMainGoal [g'']
        let idStx := mkIdent ((← g''.getDecl).lctx.get! fvar).userName
        evalTactic (← `(tactic| try simp only [$idStx:ident, nat_divmod_norm, Nat.add_zero, Nat.zero_add]))
        if (← getGoals).isEmpty then
          pure true
        else
          let tgtAfter ← instantiateMVars (← getMainTarget)
          if tgtAfter == tgt then
            -- Rewrite made no syntactic progress (e.g., raw `Nat.mod`/`Nat.div` head); roll back and stop.
            restoreState saved
            pure false
          else
            pure true
      else
        pure false
    if !changed then break
  if (← getGoals).isEmpty then return
  -- Stage 4: power-of-2 / alignment divisibility `lhs % d = 0` over `Nat`
  let closedModZero ← withMainContext do
    let g ← getMainGoal
    let tgt ← instantiateMVars (← g.getType)
    if let some (ty, lhs, rhs) := tgt.eq? then
      if (← whnfR ty).isConstOf ``Nat then
        if let some 0 := getNatLit? rhs then
          if let some (a, d) := matchMod? lhs then
            if let some prf ← tryProveModZero a d bvToNats then
              g.assign prf
              return true
    return false
  if closedModZero then return
  -- Stage 5: close via `rfl` / `omega` (with `BitVec.isLt`) / `nat_ring`
  let closedFinal ← withMainContext do
    let g ← getMainGoal
    let tgt ← instantiateMVars (← g.getType)
    if let some prf ← tryProveBound tgt bvToNats then
      g.assign prf
      return true
    return false
  if closedFinal then return
  try
    natRingCore
    return
  catch _ => pure ()
  try
    evalTactic (← `(tactic| first | rfl | assumption | omega | decide))
  catch _ =>
    withMainContext do
      throwError "nat_divmod: could not close goal\n  {← instantiateMVars (← getMainTarget)}"

/-- Mathlib-free zero-axiom reflective commutative semiring/ring/modular polynomial solver
    for `Nat` (`lhs = rhs`, `lhs % m = rhs % m`) and `Int` (`lhs = rhs`). -/
elab "nat_ring" : tactic => natRingCore

/-- Deterministic radix-`2^k` Euclidean `div`/`mod`/shift/mask/alignment solver. -/
elab "nat_divmod" : tactic => natDivModCore

end Carbon.Solvers
