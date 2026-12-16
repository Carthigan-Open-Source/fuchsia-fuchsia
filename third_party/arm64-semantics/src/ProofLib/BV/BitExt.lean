/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.Norm
public meta import Lean
public meta import ProofLib.BV.Norm

/-!
# Width-Independent Bitwise Extensionality & Disjoint-OR Rewriting (`ProofLib.BV.BitExt`)

- **Layer / Role**: Untrusted bitvector proof automation (`ProofLib:Proof`, zero extra axioms).
- **Purpose**:
  - Registers the core `ProofLib.BV.Norm` lemmas and concrete-mask simprocs into `@[bv_norm]`.
  - Provides `bv_bits`: width-independent bitwise extensionality via `BitVec.eq_of_getLsbD_eq`,
    concrete-mask `getLsbD` simprocs, single-bit tests, and small-width finite `decide +kernel`.
  - Provides `bv_disjoint_or`: detects `a ||| b` subterms whose operands are provably bit-disjoint
    (`a &&& b = 0#w` via shift bounds, power-of-two alignment, or bitwise extensionality) and
    rewrites `a ||| b` to `a + b`.
-/

set_option autoImplicit false

public section

namespace Carbon.BV

/-! ## 1. Register `ProofLib.BV.Norm` Core Lemmas & Simprocs into `@[bv_norm]` -/

attribute [bv_norm]
  bv_zeroExtend_eq_setWidth
  bv_truncate_eq_setWidth
  bv_setWidth_setWidth_of_le
  bv_setWidth_eq
  bv_toNat_setWidth_of_le
  bv_setWidth_ofNat_of_le
  bv_setWidth_and
  bv_setWidth_or
  bv_setWidth_xor
  bv_toInt_signExtend_of_le
  addWithCarry_signExtend_not_msb
  addWithCarry_signExtend_not_msb_comm
  addWithCarry_setWidth_not_msb
  addWithCarry_setWidth_not_msb_comm
  addWithCarry_zeroExtend_not_msb
  xor_add_and_shl
  and_add_or
  or_add_and
  and_not_mask_add_and_mask
  and_mask_add_and_not_mask
  toNat_mul_setWidth_of_le
  toNat_umulh_of_le
  Carbon.AddWithCarry_add_fst
  Carbon.AddWithCarry_sub_fst
  Carbon.AddWithCarry64_add_fst
  Carbon.AddWithCarry32_add_fst
  Carbon.AddWithCarry64_sub_fst
  Carbon.AddWithCarry32_sub_fst
  Carbon.adcVal_false
  Carbon.adcVal_true
  Carbon.sbcVal_true
  Carbon.sbcVal_false
  Carbon.conditionHolds_AL
  Carbon.conditionHolds_NV
  Carbon.Pure.pageOf_add_lo12Of
  Carbon.Pure.lo12Of_add_pageOf
  Carbon.Pure.lo12Of_pageOf
  Carbon.Pure.pageOf_lo12Of
  Carbon.Pure.pageOf_idem
  Carbon.Pure.lo12Of_idem
  Carbon.Pure.zeroExtend64_and_0xfff32_setWidth32

attribute [bv_norm]
  bvMaskToNatSimproc
  bvComplementAddSimproc
  bvSingleBitBneSimproc
  bvSingleBitBeqSimproc
  bvToNatLitSimproc
  bvAddWithCarryMsbSimproc
  bvUmulhToNatSimproc

/-! ## 2. Width-Parametric `getLsbD` Concrete-Mask & Finite-Domain Lemmas -/

theorem forall_bitVec_iff_fin {w : Nat} (P : BitVec w → Prop) :
    (∀ x : BitVec w, P x) ↔ ∀ n : Fin (2 ^ w), P (BitVec.ofFin n) :=
  ⟨fun h n => h (BitVec.ofFin n), fun h x => h x.toFin⟩

theorem getLsbD_two_pow_sub_one {w k i : Nat} (hk : k ≤ w) :
    (BitVec.ofNat w (2 ^ k - 1)).getLsbD i = decide (i < k) := by
  rw [BitVec.getLsbD_ofNat, Nat.testBit_two_pow_sub_one]
  by_cases hi : i < k
  · have hiw : i < w := Nat.lt_of_lt_of_le hi hk
    simp [hi, hiw]
  · simp [hi]

theorem getLsbD_two_pow_sub_one_eq {w k i : Nat} (m : BitVec w) (hk : k ≤ w)
    (hm : m = BitVec.ofNat w (2 ^ k - 1)) :
    m.getLsbD i = decide (i < k) := by
  rw [hm, getLsbD_two_pow_sub_one hk]

theorem getLsbD_not_two_pow_sub_one {w k i : Nat} (hk : k ≤ w) :
    (~~~(BitVec.ofNat w (2 ^ k - 1))).getLsbD i = (decide (k ≤ i) && decide (i < w)) := by
  rw [BitVec.getLsbD_not, getLsbD_two_pow_sub_one hk]
  by_cases hiw : i < w <;> by_cases hik : i < k <;> simp [hiw, hik] <;> omega

theorem getLsbD_not_two_pow_sub_one_eq {w k i : Nat} (m : BitVec w) (hk : k ≤ w)
    (hm : m = ~~~(BitVec.ofNat w (2 ^ k - 1))) :
    m.getLsbD i = (decide (k ≤ i) && decide (i < w)) := by
  rw [hm, getLsbD_not_two_pow_sub_one hk]

theorem getLsbD_single_bit_eq {w k i : Nat} (m : BitVec w) (hk : k < w)
    (hm : m = BitVec.ofNat w (2 ^ k)) :
    m.getLsbD i = decide (k = i) := by
  rw [hm, BitVec.getLsbD_ofNat, Nat.testBit_two_pow]
  by_cases hki : k = i
  · subst hki; simp [hk]
  · simp [hki]

theorem getLsbD_not_single_bit_eq {w k i : Nat} (m : BitVec w) (hk : k < w)
    (hm : m = ~~~(BitVec.ofNat w (2 ^ k))) :
    m.getLsbD i = (decide (i < w) && !decide (k = i)) := by
  rw [hm, BitVec.getLsbD_not, getLsbD_single_bit_eq (BitVec.ofNat w (2 ^ k)) hk rfl]

theorem getLsbD_zero_eq {w i : Nat} (m : BitVec w) (hm : m = 0#w) :
    m.getLsbD i = false := by
  rw [hm, BitVec.getLsbD_zero]

end Carbon.BV

end

/-! ## 3. `bvMaskGetLsbDSimproc`, `bv_bits`, and `bv_disjoint_or` -/

public meta section

namespace Carbon.BV

open Lean Meta Elab Tactic Simp

/-- Simproc: rewrite `m.getLsbD i` for concrete bitmasks (`0`, `2^k - 1`, `~~~(2^k - 1)`,
    `2^k`, `~~~(2^k)`) into symbolic index comparisons on `i`. -/
simproc_decl bvMaskGetLsbDSimproc (BitVec.getLsbD _ _) := fun e => do
  unless e.isAppOfArity ``BitVec.getLsbD 3 do return .continue
  let m := e.getArg! 1
  let iExpr := e.getArg! 2
  -- If `i` is a concrete Nat literal, let default reduction evaluate directly.
  if (← getNatValue? iExpr).isSome then
    return .continue
  let some ⟨w, bv⟩ ← evalConcreteBV? m | return .continue
  let wExpr := mkNatLit w
  let v := bv.toNat
  if v == 0 then
    let zeroM := mkApp2 (mkConst ``BitVec.ofNat) wExpr (mkNatLit 0)
    let hm ← mkKernelDecideProof (← mkEq m zeroM)
    let prf := mkAppN (mkConst ``getLsbD_zero_eq) #[wExpr, iExpr, m, hm]
    return .done { expr := mkConst ``Bool.false, proof? := some prf }
  if let some k := isPow2SubOne? w v then
    let kExpr := mkNatLit k
    let hk ← mkKernelDecideProof (← mkAppM ``LE.le #[kExpr, wExpr])
    let twoPowSubOne ← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr], mkNatLit 1]
    let targetMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr twoPowSubOne
    let hm ← mkKernelDecideProof (← mkEq m targetMask)
    let prf := mkAppN (mkConst ``getLsbD_two_pow_sub_one_eq) #[wExpr, kExpr, iExpr, m, hk, hm]
    let ltProp ← mkAppM ``LT.lt #[iExpr, kExpr]
    let resExpr ← mkDecideExpr ltProp
    return .done { expr := resExpr, proof? := some prf }
  if let some k := isNotPow2SubOne? w v then
    let kExpr := mkNatLit k
    let hk ← mkKernelDecideProof (← mkAppM ``LE.le #[kExpr, wExpr])
    let twoPowSubOne ← mkAppM ``HSub.hSub #[← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr], mkNatLit 1]
    let innerMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr twoPowSubOne
    let targetMask ← mkAppM ``Complement.complement #[innerMask]
    let hm ← mkKernelDecideProof (← mkEq m targetMask)
    let prf := mkAppN (mkConst ``getLsbD_not_two_pow_sub_one_eq) #[wExpr, kExpr, iExpr, m, hk, hm]
    let d1 ← mkDecideExpr (← mkAppM ``LE.le #[kExpr, iExpr])
    let d2 ← mkDecideExpr (← mkAppM ``LT.lt #[iExpr, wExpr])
    let resExpr := mkApp2 (mkConst ``and) d1 d2
    return .done { expr := resExpr, proof? := some prf }
  if let some k := isSingleBit? w v then
    let kExpr := mkNatLit k
    let hk ← mkKernelDecideProof (← mkAppM ``LT.lt #[kExpr, wExpr])
    let powExpr ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
    let targetMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr powExpr
    let hm ← mkKernelDecideProof (← mkEq m targetMask)
    let prf := mkAppN (mkConst ``getLsbD_single_bit_eq) #[wExpr, kExpr, iExpr, m, hk, hm]
    let resExpr ← mkDecideExpr (← mkEq kExpr iExpr)
    return .done { expr := resExpr, proof? := some prf }
  let full := (1 <<< w) - 1
  if v ≤ full then
    if let some k := isSingleBit? w (full - v) then
      let kExpr := mkNatLit k
      let hk ← mkKernelDecideProof (← mkAppM ``LT.lt #[kExpr, wExpr])
      let powExpr ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
      let innerMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr powExpr
      let targetMask ← mkAppM ``Complement.complement #[innerMask]
      let hm ← mkKernelDecideProof (← mkEq m targetMask)
      let prf := mkAppN (mkConst ``getLsbD_not_single_bit_eq) #[wExpr, kExpr, iExpr, m, hk, hm]
      let d1 ← mkDecideExpr (← mkAppM ``LT.lt #[iExpr, wExpr])
      let d2 := mkApp (mkConst ``not) (← mkDecideExpr (← mkEq kExpr iExpr))
      let resExpr := mkApp2 (mkConst ``and) d1 d2
      return .done { expr := resExpr, proof? := some prf }
  return .continue

/-- Return `some w` if `ty` is `BitVec w` for a concrete width `w`. -/
def isConcreteBitVecType? (ty : Expr) : MetaM (Option Nat) := do
  let ty ← whnf ty
  if ty.isAppOfArity ``BitVec 1 then
    getNatValue? ty.appArg!
  else
    return none

/-- Attempt to close a small-width finite `BitVec` goal (total search space `≤ 256` states)
    using `forall_bitVec_iff_fin` and kernel-checked `decide +kernel`. -/
def trySmallWidthDecide : TacticM Bool := do
  let s ← saveState
  try
    let mvar ← getMainGoal
    let target ← mvar.getType
    -- Collect leading universal BitVec quantifiers or small BitVec fvars used in target.
    let fvars ← mvar.withContext do
      let lctx ← getLCtx
      let mut smalls : Array FVarId := #[]
      let mut totalBits : Nat := 0
      for ldecl in lctx do
        if ldecl.isImplementationDetail then continue
        if target.containsFVar ldecl.fvarId then
          if let some w ← isConcreteBitVecType? ldecl.type then
            if w ≤ 8 && totalBits + w ≤ 8 then
              smalls := smalls.push ldecl.fvarId
              totalBits := totalBits + w
            else
              return none
          else
            -- Non-BitVec free variable referenced in target: not a closed finite BV goal.
            return none
      return some (smalls, totalBits)
    let some (smalls, usedBits) := fvars | do
      restoreState s
      return false
    -- Also inspect leading `∀ x : BitVec w` binders in target to ensure totalBits ≤ 8.
    let mut t := target
    let mut binderBits := usedBits
    let mut hasAnyBv := !smalls.isEmpty
    while t.isForall do
      if t.isArrow then
        t := t.bindingBody!
      else
        let dom := t.bindingDomain!
        if let some w ← mvar.withContext (isConcreteBitVecType? dom) then
          if w ≤ 8 && binderBits + w ≤ 8 then
            binderBits := binderBits + w
            hasAnyBv := true
            t := t.bindingBody!
          else
            restoreState s; return false
        else
          restoreState s; return false
    unless hasAnyBv do
      restoreState s; return false
    -- Revert small BitVec fvars so all small BitVecs are universally quantified.
    let mvar ←
      if smalls.isEmpty then pure mvar
      else pure (← mvar.revert smalls).2
    replaceMainGoal [mvar]
    evalTactic (← `(tactic| simp only [Carbon.BV.forall_bitVec_iff_fin]))
    evalTactic (← `(tactic| decide +kernel))
    if (← getGoals).isEmpty then
      return true
    restoreState s
    return false
  catch _ =>
    restoreState s
    return false

/-- Return `true` if `e` contains arithmetic (`+`, `-`, `*`, `/`, `%`, `BitVec.add`, `BitVec.sub`,
    `BitVec.mul`) on `BitVec` operands (ignoring `Nat` arithmetic inside `BitVec` width indices),
    so `bv_bits` can quickly bail on arithmetic goals. -/
private partial def hasBvArithOp (e : Expr) : Bool :=
  let rec go (cur : Expr) : Bool :=
    if cur.isAppOf ``BitVec.add || cur.isAppOf ``BitVec.sub ||
       cur.isAppOf ``BitVec.mul || cur.isAppOf ``BitVec.udiv ||
       cur.isAppOf ``BitVec.umod then
      true
    else if (cur.isAppOfArity ``HAdd.hAdd 6 || cur.isAppOfArity ``HSub.hSub 6 ||
             cur.isAppOfArity ``HMul.hMul 6) && (cur.getArg! 2).isAppOf ``BitVec then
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

/-- Core implementation of `bv_bits`: width-independent bitwise extensionality. -/
def bvBitsCore : TacticM Unit := do
  -- 1. Try small-width finite kernel decide first (handles `BitVec 8` iff/disjunctions in <5ms).
  if ← trySmallWidthDecide then
    return
  evalTactic (← `(tactic| intros))
  let mvar ← getMainGoal
  let target ← mvar.withContext do whnf (← mvar.getType)
  -- 2. BitVec equality `a = b`: reduce via `BitVec.eq_of_getLsbD_eq`.
  if let some (ty, lhs, rhs) := target.eq? then
    let tyW ← mvar.withContext (whnf ty)
    if tyW.isAppOfArity ``BitVec 1 then
      if hasBvArithOp lhs || hasBvArithOp rhs then
        throwError "bv_bits: target contains BitVec arithmetic; skipping bitwise extensionality"
      evalTactic (← `(tactic| apply BitVec.eq_of_getLsbD_eq))
      evalTactic (← `(tactic| intro _bv_i _bv_hi))
      evalTactic (← `(tactic|
        try simp only [
          BitVec.zeroExtend_eq_setWidth, BitVec.truncate_eq_setWidth,
          BitVec.getLsbD_and, BitVec.getLsbD_or, BitVec.getLsbD_xor, BitVec.getLsbD_not,
          BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_sshiftRight,
          BitVec.getLsbD_setWidth, BitVec.getLsbD_signExtend, BitVec.getLsbD_extractLsb',
          BitVec.getLsbD_append, BitVec.getLsbD_rotateLeft, BitVec.getLsbD_rotateRight,
          BitVec.getLsbD_replicate, BitVec.getLsbD_allOnes, BitVec.getLsbD_zero,
          BitVec.getLsbD_twoPow, BitVec.getLsbD_ofBool,
          Carbon.BV.bvMaskGetLsbDSimproc]))
      if (← getGoals).isEmpty then return
      evalTactic (← `(tactic| first | rfl | grind | (simp_all; omega)))
      return
    -- 3. Bool equality (e.g. single-bit test `(x &&& 2#64 != 0#64) = ...`):
    if tyW.isConstOf ``Bool then
      evalTactic (← `(tactic|
        try simp only [
          BitVec.zeroExtend_eq_setWidth, BitVec.truncate_eq_setWidth,
          Carbon.BV.bvSingleBitBneSimproc, Carbon.BV.bvSingleBitBeqSimproc,
          BitVec.getLsbD_and, BitVec.getLsbD_or, BitVec.getLsbD_xor, BitVec.getLsbD_not,
          BitVec.getLsbD_shiftLeft, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_sshiftRight,
          BitVec.getLsbD_setWidth, BitVec.getLsbD_signExtend, BitVec.getLsbD_extractLsb',
          BitVec.getLsbD_append, BitVec.getLsbD_rotateLeft, BitVec.getLsbD_rotateRight,
          BitVec.getLsbD_replicate, BitVec.getLsbD_allOnes, BitVec.getLsbD_zero,
          BitVec.getLsbD_twoPow, BitVec.getLsbD_ofBool,
          Carbon.BV.bvMaskGetLsbDSimproc]))
      if (← getGoals).isEmpty then return
      evalTactic (← `(tactic| first | rfl | grind))
      return
  throwError "bv_bits: unsupported goal shape (expected BitVec equality, Bool bit-test equality, or small-width decidable BitVec goal)"

/-- Width-independent bitwise extensionality tactic (`BitVec` equality, single-bit `Bool` tests,
    and small-width finite `decide +kernel`). -/
elab "bv_bits" : tactic => bvBitsCore

/-! ## 4. Disjoint-Bits `|||` → `+` Rewriting (`bv_disjoint_or`) -/

/-- Match `a ||| b` (`HOr.hOr` or `BitVec.or`). -/
def matchBvOr? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HOr.hOr 6 then
    some (e.getArg! 4, e.getArg! 5)
  else if e.isAppOfArity ``BitVec.or 3 then
    some (e.getArg! 1, e.getArg! 2)
  else none

/-- Match `a <<< k` (`HShiftLeft.hShiftLeft` or `BitVec.shiftLeft`). -/
def matchBvShiftLeft? (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``HShiftLeft.hShiftLeft 6 then
    some (e.getArg! 4, e.getArg! 5)
  else if e.isAppOfArity ``BitVec.shiftLeft 3 then
    some (e.getArg! 1, e.getArg! 2)
  else none

/-- Collect all `(a, b)` pairs appearing in `BitVec` bitwise-OR subterms `a ||| b` of `e`. -/
private partial def collectBvOrPairs (e : Expr) : MetaM (Array (Expr × Expr)) := do
  let rec visit (cur : Expr) (acc : Array (Expr × Expr)) : MetaM (Array (Expr × Expr)) := do
    let mut out := acc
    if !cur.hasLooseBVars then
      if let some (a, b) := matchBvOr? cur then
        let ty ← whnf (← inferType cur)
        if ty.isAppOfArity ``BitVec 1 then
          if !out.any (fun (a', b') => a == a' && b == b') then
            out := out.push (a, b)
    match cur with
    | .app f x =>
      out ← visit f out
      visit x out
    | .lam _ d body _ =>
      out ← visit d out
      visit body out
    | .forallE _ d body _ =>
      out ← visit d out
      visit body out
    | .letE _ t v body _ =>
      out ← visit t out
      out ← visit v out
      visit body out
    | .mdata _ inner => visit inner out
    | .proj _ _ inner => visit inner out
    | _ => return out
  visit e #[]

/-- Try to synthesize a proof of `a &&& b = 0#w` in the current goal's local context. -/
private def tryProveAndZero (g : MVarId) (wExpr a b : Expr) : TermElabM (Option Expr) := do
  g.withContext do
    let zeroExpr := mkApp2 (mkConst ``BitVec.ofNat) wExpr (mkNatLit 0)
    let andExpr ← mkAppM ``HAnd.hAnd #[a, b]
    let eqTy ← mkEq andExpr zeroExpr
    let tryClose (tac : TacticM Unit) : TermElabM (Option Expr) := do
      let s ← saveState
      try
        let mvar ← mkFreshExprSyntheticOpaqueMVar eqTy
        let goals ← Tactic.run mvar.mvarId! tac
        if goals.isEmpty then
          return some (← instantiateMVars mvar)
        restoreState s
        return none
      catch _ =>
        restoreState s
        return none
    -- Strategy 1: Shift-left disjointness (`a &&& (y <<< k) = 0` or `(x <<< k) &&& b = 0`).
    if let some (y, k) := matchBvShiftLeft? b then
      -- 1a. `BitVec.ofNat w aNat &&& (y <<< k) = 0` when `aNat < 2 ^ k`.
      if a.isAppOfArity ``BitVec.ofNat 2 then
        let aNat := a.appArg!
        let ltProp ← mkAppM ``LT.lt #[aNat, ← mkAppM ``HPow.hPow #[mkNatLit 2, k]]
        let s ← saveState
        try
          let hltM ← mkFreshExprSyntheticOpaqueMVar ltProp
          let gs ← Tactic.run hltM.mvarId! (evalTactic (← `(tactic| first | assumption | omega | grind)))
          if gs.isEmpty then
            let hlt ← instantiateMVars hltM
            return some (mkAppN (mkConst ``ofNat_and_shiftLeft_eq_zero) #[wExpr, aNat, k, y, hlt])
          restoreState s
        catch _ => restoreState s
      -- 1b. General `a.toNat < 2 ^ k`.
      let aToNat := mkApp2 (mkConst ``BitVec.toNat) wExpr a
      let ltProp ← mkAppM ``LT.lt #[aToNat, ← mkAppM ``HPow.hPow #[mkNatLit 2, k]]
      let s ← saveState
      try
        let hltM ← mkFreshExprSyntheticOpaqueMVar ltProp
        let gs ← Tactic.run hltM.mvarId! (evalTactic (← `(tactic| first | assumption | (simp only [BitVec.toNat_ofNat, BitVec.toNat_setWidth]; omega) | grind)))
        if gs.isEmpty then
          let hlt ← instantiateMVars hltM
          return some (mkAppN (mkConst ``and_shiftLeft_eq_zero_of_lt) #[wExpr, k, a, y, hlt])
        restoreState s
      catch _ => restoreState s
    if let some (x, k) := matchBvShiftLeft? a then
      let bToNat := mkApp2 (mkConst ``BitVec.toNat) wExpr b
      let ltProp ← mkAppM ``LT.lt #[bToNat, ← mkAppM ``HPow.hPow #[mkNatLit 2, k]]
      let s ← saveState
      try
        let hltM ← mkFreshExprSyntheticOpaqueMVar ltProp
        let gs ← Tactic.run hltM.mvarId! (evalTactic (← `(tactic| first | assumption | (simp only [BitVec.toNat_ofNat, BitVec.toNat_setWidth]; omega) | grind)))
        if gs.isEmpty then
          let hlt ← instantiateMVars hltM
          return some (mkAppN (mkConst ``shiftLeft_and_eq_zero_of_lt) #[wExpr, k, x, b, hlt])
        restoreState s
      catch _ => restoreState s
    -- Strategy 2: Concrete mask on RHS (single-bit or low-bit mask with alignment in context).
    if let some ⟨w, bv⟩ ← evalConcreteBV? b then
      if let some k := isSingleBit? w bv.toNat then
        let kExpr := mkNatLit k
        let s ← saveState
        try
          let hk ← mkKernelDecideProof (← mkAppM ``LT.lt #[kExpr, wExpr])
          let powExpr ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
          let targetMask := mkApp2 (mkConst ``BitVec.ofNat) wExpr powExpr
          let hm ← mkKernelDecideProof (← mkEq b targetMask)
          let aToNat := mkApp2 (mkConst ``BitVec.toNat) wExpr a
          let divExpr ← mkAppM ``HDiv.hDiv #[aToNat, powExpr]
          let modExpr ← mkAppM ``HMod.hMod #[divExpr, mkNatLit 2]
          let eq0 ← mkEq modExpr (mkNatLit 0)
          let hM ← mkFreshExprSyntheticOpaqueMVar eq0
          let gs ← Tactic.run hM.mvarId! (evalTactic (← `(tactic| first | omega | (simp only [BitVec.toNat_add, BitVec.toNat_sub, BitVec.toNat_ofNat, BitVec.toNat_setWidth]; omega) | grind)))
          if gs.isEmpty then
            let hPrf ← instantiateMVars hM
            return some (mkAppN (mkConst ``and_two_pow_eq_zero_of_div_mod)
              #[wExpr, kExpr, a, b, hk, hm, hPrf])
          restoreState s
        catch _ => restoreState s
      if bv.toNat > 0 then
        let k := bv.toNat.log2 + 1
        let kExpr := mkNatLit k
        let s ← saveState
        try
          let powExpr ← mkAppM ``HPow.hPow #[mkNatLit 2, kExpr]
          let aToNat := mkApp2 (mkConst ``BitVec.toNat) wExpr a
          let modExpr ← mkAppM ``HMod.hMod #[aToNat, powExpr]
          let eq0 ← mkEq modExpr (mkNatLit 0)
          let hDivM ← mkFreshExprSyntheticOpaqueMVar eq0
          let gs ← Tactic.run hDivM.mvarId! (evalTactic (← `(tactic| first | omega | (simp only [BitVec.toNat_add, BitVec.toNat_sub, BitVec.toNat_ofNat, BitVec.toNat_setWidth]; omega) | grind)))
          if gs.isEmpty then
            let hDiv ← instantiateMVars hDivM
            let bToNat := mkApp2 (mkConst ``BitVec.toNat) wExpr b
            let hm ← mkKernelDecideProof (← mkAppM ``LT.lt #[bToNat, powExpr])
            return some (mkAppN (mkConst ``and_eq_zero_of_mod_two_pow)
              #[wExpr, kExpr, a, b, hDiv, hm])
          restoreState s
        catch _ => restoreState s
    -- Strategy 3: Pure bitwise disjointness via `bv_bits`.
    if let some prf ← tryClose bvBitsCore then
      return some prf
    return none

/-- Rewrite provably bit-disjoint `a ||| b` subterms in the main goal to `a + b`.
    Returns `true` if at least one rewrite was performed. -/
def bvDisjointOrCore : TacticM Bool := do
  let mut changed := false
  for _ in [0:8] do
    let mvar ← getMainGoal
    let target ← mvar.withContext do instantiateMVars (← mvar.getType)
    let pairs ← mvar.withContext (collectBvOrPairs target)
    let mut stepChanged := false
    for (a, b) in pairs do
      let wExpr? ← mvar.withContext do
        let ty ← whnf (← inferType a)
        if ty.isAppOfArity ``BitVec 1 then return some ty.appArg!
        else return none
      let some wExpr := wExpr? | continue
      if let some hDisj ← tryProveAndZero mvar wExpr a b then
        let eqPrf := mkAppN (mkConst ``or_eq_add_of_and_eq_zero) #[wExpr, a, b, hDisj]
        let (mvar', rwRes) ← mvar.withContext do
          let res ← mvar.rewrite target eqPrf
          let mvar' ← mvar.replaceTargetEq res.eNew res.eqProof
          return (mvar', res)
        let _ := rwRes
        replaceMainGoal [mvar']
        changed := true
        stepChanged := true
        break
    unless stepChanged do
      break
  return changed

/-- Rewrite provably bit-disjoint `a ||| b` subterms in the goal target to `a + b`. -/
elab "bv_disjoint_or" : tactic => do
  let _ ← bvDisjointOrCore

end Carbon.BV

end
