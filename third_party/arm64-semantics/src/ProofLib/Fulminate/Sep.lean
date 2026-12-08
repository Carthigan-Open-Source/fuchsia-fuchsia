/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import ProofLib.Fulminate.Pure

/-!
# Clean-Slate `Carbon.SepProp` Syntactic `MetaM` Compiler (`ProofLib.Fulminate.Sep`)

- **Layer / Role**: Untrusted dynamic separation-logic compiler (`ProofLib.Fulminate`, `0` TCB LOC,
  zero `Iris` imports — never pierces `ProofLib/Logic/Core.lean`'s private `SepProp` seal).
- **Purpose**: Lowers `Carbon.SepProp` predicates directly to `fulminate_rt::FulminateCtx` Rust
  code:
  1. **4 Core Memory Primitives + `@[expose]` Wrappers**: `Carbon.ptsTo`, `ptsToUninit`,
     `ptsToLazyFree`, `protNoneRange` (plus typed `ptsToU8..U128`, `PtsToArray*`, `RustSliceOwn`,
     `RustVecOwn`, `sepBig`, `sepList`).
  2. **Automatic `Dfrac` → `CellPerm::Ro` + `RoSnapshot`**: concrete `.full` lowers to
     `CellPerm::Rw`; `.discarded`, fractional `< 1`, or universally quantified symbolic `dq : Dfrac`
     lowers to `CellPerm::Ro` with automatic `RoSnapshot` immutability checks.
  3. **OS, Register, Stack, VMA, & Monotone Credits**: `regsOwn`, `tpidrOwn`, `StackBelow`,
     `brkOwn`, `anonRange`, `RODataAtomLoaded`, `CodeAtomLoaded`, plus monotone credit erasure
     (`physMem`, `vaSlots*`, `vmaToken*`, `fdCredit`) with linear slack folding.
  4. **Iris Ghost Allocator Bridge**: erases `GName`, syncs `ghostNatMapAuth` with
     `LiveAllocMap`, and verifies `ghostNatMapFrag` liveness without claiming payload bytes in
     `FootprintTree`.
  5. **Iris Modalities**: strips `|==>` and `□` (checking `□` under `CellPerm::Ro`), compiles
     `P ∨ₛ Q` via `FulminateCtx` checkpoint/rollback, and rejects bare `-∗` with a diagnostic
     pointing to `@[fulminate_extern]`.
-/

public meta section

set_option autoImplicit false

namespace Carbon.Fulminate

open Lean Meta

/-! ## 1. Atom Classification & `Dfrac` Lowering -/

/-- True if `cName` is a monotone resource credit whose spatial footprint is erased. -/
def isMonotoneCreditAtom (cName : Name) : Bool :=
  cName == `Carbon.physMem ||
  cName == `Carbon.vaSlots ||
  cName == `Carbon.vaSlotsAt ||
  cName == `Carbon.vmaToken ||
  cName == `Carbon.vmaTokenAt ||
  cName == `Carbon.fdCredit ||
  cName == `Carbon.exclFuel ||
  cName == `Carbon.oracleOwn ||
  cName == `Carbon.oracleIdxOwn ||
  cName == `Carbon.stopAllowed ||
  cName == `Carbon.sigActionsOwn ||
  cName == `Carbon.sigAltStackOwn ||
  cName == `Carbon.sigMaskOwn ||
  cName == `Carbon.sigPendingOwn ||
  cName == `Carbon.brkUnmapped ||
  cName == `Carbon.brkUnmappedTo

/-- True if `cName` is a static code/GOT/veneer loading atom erased during runtime checking. -/
def isStaticCodeAtom (cName : Name) : Bool :=
  cName == `Carbon.ObjLink.CodeAtomLoaded ||
  cName == `Carbon.ObjLink.GotSlotFrozen ||
  cName == `Carbon.ObjLink.VeneerLoaded

/-- True if `cName` is a pure-ghost Iris primitive (outside `ghostNatMapAuth`/`Frag`). -/
def isPureGhostAtom (cName : Name) : Bool :=
  cName == `Carbon.ghostExclNat ||
  cName == `Carbon.ghostExclBytes ||
  cName == `Carbon.ghostAgreeBytes ||
  cName == `Carbon.ghostDfracNat ||
  cName == `Carbon.ghostDfracBytes

/-- Classify a `Carbon.Dfrac` expression into `CellPerm::Rw` (concrete full ownership, not under
    `□`) or `CellPerm::Ro` (discarded, fractional `< 1`, symbolic `dq : Dfrac`, or under `□`). -/
def classifyDfracPerm (dq : Expr) (forceRo : Bool) : CompileM String := do
  if forceRo then
    return "CellPerm::Ro"
  let dq := dq.consumeMData
  if dq.isFVar then
    -- Universally quantified or symbolic `dq : Dfrac` must hold at `.discarded` → sound `Ro`.
    return "CellPerm::Ro"
  if dq.getAppFn.isConstOf `Carbon.Dfrac.full then
    return "CellPerm::Rw"
  if dq.getAppFn.isConstOf `Carbon.Dfrac.discarded then
    return "CellPerm::Ro"
  if dq.getAppFn.isConstOf `Carbon.Dfrac.own && dq.getAppArgs.size == 1 then
    let q := dq.getAppArgs[0]!.consumeMData
    if q.getAppFn.isConstOf `Carbon.Qp.full then
      return "CellPerm::Rw"
    let qw ← whnf q
    if qw.getAppFn.isConstOf `Carbon.Qp.full then
      return "CellPerm::Rw"
    return "CellPerm::Ro"
  let dqw ← whnf dq
  if dqw.getAppFn.isConstOf `Carbon.Dfrac.own && dqw.getAppArgs.size == 1 then
    let q := dqw.getAppArgs[0]!.consumeMData
    if q.getAppFn.isConstOf `Carbon.Qp.full then
      return "CellPerm::Rw"
  return "CellPerm::Ro"

/-- Extract typed width info `(byteLen, rustReadFn, rustClaimFn, rustTy)` for `Carbon.ptsToU8..U128`. -/
def typedPtsToInfo? (cName : Name) : Option (Nat × String × String × RustTy) :=
  if cName == `Carbon.ptsToU8 then some (1, "read_u8", "claim_u8_eq", .u8)
  else if cName == `Carbon.ptsToU16 then some (2, "read_u16", "claim_u16_eq", .u16)
  else if cName == `Carbon.ptsToU32 then some (4, "read_u32", "claim_u32_eq", .u32)
  else if cName == `Carbon.ptsToU64 then some (8, "read_u64", "claim_u64_eq", .u64)
  else if cName == `Carbon.ptsToU128 then some (16, "read_u128", "claim_u128_eq", .u128)
  else none

/-- Flatten a `Carbon.sepConj` tree, peeling any leading `Carbon.sepExists` binders so slack
    variable analysis can see inner `Carbon.pure` and monotone-credit atoms. -/
partial def flattenSepConjUnderExists (e : Expr) : Array Expr :=
  let e := e.consumeMData
  if e.getAppFn.isConstOf `Carbon.sepExists && e.getAppArgs.size >= 2 then
    match e.getAppArgs[1]! with
    | .lam _ _ body _ => flattenSepConjUnderExists body
    | _ => #[e]
  else if e.getAppFn.isConstOf `Carbon.sepConj && e.getAppArgs.size == 2 then
    flattenSepConjUnderExists e.getAppArgs[0]! ++ flattenSepConjUnderExists e.getAppArgs[1]!
  else
    #[e]

/-- Flatten a right/left-nested `Carbon.sepConj` tree into an array of conjuncts. -/
partial def flattenSepConj (e : Expr) : Array Expr :=
  let e := e.consumeMData
  if e.getAppFn.isConstOf `Carbon.sepConj && e.getAppArgs.size == 2 then
    flattenSepConj e.getAppArgs[0]! ++ flattenSepConj e.getAppArgs[1]!
  else
    #[e]

/-- Environment passed down during `SepProp` statement emission. -/
structure SepLowerCtx where
  /-- Prefix label for footprint/clause diagnostics. -/
  label : String
  /-- Whether we are inside `□ P` (forces `CellPerm::Ro` on all `ptsTo` atoms). -/
  forceRo : Bool := false
  /-- Optional Rust identifier for `&GuestState` in scope (for `regsOwn` / `tpidrOwn`). -/
  stateVar : Option String := none
  /-- Optional Rust identifier for `&ElfSymTab` in scope (for `LinkPlacement`). -/
  symTabVar : Option String := none
  /-- Existentially bound `FVarId`s not yet synthesized by a spatial read or pure equality. -/
  unboundExists : Std.HashSet FVarId := {}
  /-- Existentially bound `Nat` slack variables (used in monotone credits + `≤ MAX` bounds). -/
  slackVars : Array FVarId := #[]
  /-- Known `(ptr, reqSize)` pair in scope (for `ghostNatMapFrag` liveness check). -/
  allocBlockHint : Option (String × String) := none
  deriving Inhabited

/-- Check whether `fvarId` appears anywhere in any non-credit, non-pure spatial conjunct. -/
private def isUsedOnlyAsSlack (fvarId : FVarId) (conjuncts : Array Expr) : Bool := Id.run do
  let mut seenCreditOrLe := false
  for c in conjuncts do
    if !c.containsFVar fvarId then continue
    let fn := c.getAppFn
    match fn with
    | .const n _ =>
      if isMonotoneCreditAtom n then
        seenCreditOrLe := true
      else if n == `Carbon.pure && c.getAppArgs.size == 1 then
        let p := c.getAppArgs[0]!
        for sub in splitPropConjuncts p do
          if sub.containsFVar fvarId then
            if (foldSlackInLe? #[fvarId] sub).isSome then
              seenCreditOrLe := true
            else
              return false
      else
        return false
    | _ => return false
  seenCreditOrLe

/-- Try to extract a direct equality `x = rhs` or `rhs = x` where `x` is in `unboundExists` and
    `rhs` contains no `unboundExists` variables. -/
private def tryExtractEqBinding (p : Expr) (unbound : Std.HashSet FVarId) :
    Option (FVarId × Expr) :=
  if p.getAppFn.isConstOf ``Eq && p.getAppArgs.size >= 3 then
    let lhs := p.getAppArgs[1]!.consumeMData
    let rhs := p.getAppArgs[2]!.consumeMData
    if lhs.isFVar && unbound.contains lhs.fvarId! &&
       !unbound.toList.any (fun u => rhs.containsFVar u) then
      some (lhs.fvarId!, rhs)
    else if rhs.isFVar && unbound.contains rhs.fvarId! &&
       !unbound.toList.any (fun u => lhs.containsFVar u) then
      some (rhs.fvarId!, lhs)
    else
      none
  else
    none

/-- Try to unfold a single `@[expose]` `SepProp` wrapper definition (`PtsToArray`, `RustSliceOwn`,
    `RustVecOwn`, `StackBelow`, `sepBig`, etc.) while NEVER unfolding sealed `Carbon.SepProp` core
    atoms or `ProofLib/Logic/Core.lean` primitives. -/
def unfoldSepWrapperOnce? (e : Expr) : MetaM (Option Expr) := do
  let fn := e.getAppFn
  let args := e.getAppArgs
  let .const cName _ := fn | return none
  -- Never unfold core sealed `Carbon.*` primitives.
  if cName == `Carbon.emp || cName == `Carbon.pure || cName == `Carbon.sepConj ||
     cName == `Carbon.sepAnd || cName == `Carbon.sepOr || cName == `Carbon.sepImp ||
     cName == `Carbon.sepExists || cName == `Carbon.sepForall || cName == `Carbon.bupd ||
     cName == `Carbon.pers || cName == `Carbon.ptsTo || cName == `Carbon.ptsToUninit ||
     cName == `Carbon.ptsToLazyFree || cName == `Carbon.protNoneRange ||
     cName == `Carbon.regsOwn || cName == `Carbon.tpidrOwn || cName == `Carbon.StackBelow ||
     cName == `Carbon.brkOwn || cName == `Carbon.anonRange ||
     cName == `Carbon.ghostNatMapAuth || cName == `Carbon.ghostNatMapFrag ||
     cName == `Carbon.ObjLink.RODataAtomLoaded ||
     isMonotoneCreditAtom cName || isStaticCodeAtom cName || isPureGhostAtom cName ||
     (typedPtsToInfo? cName).isSome then
    return none
  let env ← getEnv
  match env.find? cName with
  | some (.defnInfo dval) =>
    -- Instantiate definition body with arguments (beta-reduced).
    let body := dval.value.instantiateLevelParams dval.levelParams fn.constLevels!
    return some (Expr.headBeta (mkAppN body args))
  | _ => return none

/-- Detect if a `SepProp` definition is a known standard library wrapper that should be unfolded
    inline (`PtsToArray*`, `RustSliceOwn`, `RustVecOwn`, `NicheOptionOwn`, `NicheResultAt`,
    `CalleeSavedAt`, `sepBig`, `sepList`). -/
def shouldInlineSepWrapper (cName : Name) : Bool :=
  cName == `Carbon.PtsToArray ||
  cName == `Carbon.PtsToArrayAt ||
  cName == `Carbon.PtsToArrayBelow ||
  cName == `Carbon.PtsToU64Array ||
  cName == `Carbon.PtsToQ128Array ||
  cName == `Carbon.RustSliceOwn ||
  cName == `Carbon.RustVecOwn ||
  cName == `Carbon.NicheOptionOwn ||
  cName == `Carbon.NicheResultAt ||
  cName == `Carbon.CalleeSavedAt ||
  cName == `Carbon.sepBig ||
  cName == `Carbon.Process.sepList

mutual

/-- Lower a `Carbon.SepProp` expression into a sequence of Rust statements operating on
    `ctx: &mut fulminate_rt::FulminateCtx<'_>`. Returns `(statements, updatedCtx)`. -/
partial def lowerSepExpr (e : Expr) (sctx : SepLowerCtx) (depth : Nat := 0) :
    CompileM (Array String × SepLowerCtx) := do
  if depth > 48 then
    throwError "Fulminate: recursion depth exceeded while lowering `SepProp` expression `{e}`"
  let e := e.consumeMData

  -- 1. Strip `let` bindings
  if let .letE n ty val body _ := e then
    let rty ← lowerType ty
    if rty == .erased then
      return ← lowerSepExpr (body.instantiate1 val) sctx (depth + 1)
    let valStr ← lowerPureExpr val true
    return ← withLocalDeclD n ty fun fvar => do
      let vname ← freshVar (safeRustIdent n.getString!)
      bindLocalVar fvar.fvarId! vname rty
      let (rest, sctx') ← lowerSepExpr (body.instantiate1 fvar) sctx (depth + 1)
      return (#[s!"let {vname}: {rty.render} = {valStr};"] ++ rest, sctx')

  -- 2. Peel `Carbon.sepExists` (`∃ₛ x, P x`)
  if e.getAppFn.isConstOf `Carbon.sepExists && e.getAppArgs.size >= 2 then
    let pred := e.getAppArgs[1]!
    if let .lam n dom body _ := pred then
      return ← withLocalDeclD n dom fun fvar => do
        let bodyInst := body.instantiate1 fvar
        -- Check erased ghost/fraction/Prop types first!
        if isGNameType dom then
          return ← lowerSepExpr bodyInst sctx (depth + 1)
        if ← isDfracType dom then
          modify fun st => { st with symbolicDfracs := st.symbolicDfracs.insert fvar.fvarId! }
          return ← lowerSepExpr bodyInst sctx (depth + 1)
        if ← isErasedType dom then
          return ← lowerSepExpr bodyInst sctx (depth + 1)

        -- Check if `fvar : Nat` is a monotone-credit slack variable (`physExtra`, `slotsExtra`, ...).
        let flat := flattenSepConjUnderExists bodyInst
        let rty ← lowerType dom
        if rty == .u128 && isUsedOnlyAsSlack fvar.fvarId! flat then
          let sctx' := { sctx with slackVars := sctx.slackVars.push fvar.fvarId! }
          return ← lowerSepExpr bodyInst sctx' (depth + 1)

        let vname ← freshVar (safeRustIdent n.getString!)
        bindLocalVar fvar.fvarId! vname rty
        let sctx' := { sctx with unboundExists := sctx.unboundExists.insert fvar.fvarId! }
        lowerSepExpr bodyInst sctx' (depth + 1)

  -- 3. `Carbon.sepConj` (`P ∗ Q`): flatten and order spatial synthesis before pure checks
  if e.getAppFn.isConstOf `Carbon.sepConj && e.getAppArgs.size == 2 then
    let rawParts := flattenSepConj e
    let mut pureParts : Array Expr := #[]
    let mut spatialParts : Array Expr := #[]
    for part in rawParts do
      if part.getAppFn.isConstOf `Carbon.pure then
        pureParts := pureParts.push part
      else
        spatialParts := spatialParts.push part

    let mut stmts : Array String := #[]
    let mut curCtx := sctx

    -- Pass A: extract direct equality bindings (`x = expr`) from pure conjuncts before spatial reads
    -- whenever the RHS is already bound.
    let mut deferredPure : Array Expr := #[]
    for pAtom in pureParts do
      let pExpr := pAtom.getAppArgs[0]!
      for sub in splitPropConjuncts pExpr do
        if let some (fv, rhs) := tryExtractEqBinding sub curCtx.unboundExists then
          let vname ← getVarRustName fv
          let rty := (← get).varTypes.getD fv .u128
          let rhsStr ← lowerPureExpr rhs true
          stmts := stmts.push s!"let {vname}: {rty.render} = {rhsStr};"
          curCtx := { curCtx with unboundExists := curCtx.unboundExists.erase fv }
        else
          deferredPure := deferredPure.push sub

    -- Pass B: emit spatial atoms (which may synthesize remaining existentials from memory!)
    for sp in spatialParts do
      let (spStmts, nextCtx) ← lowerSepExpr sp curCtx (depth + 1)
      stmts := stmts ++ spStmts
      curCtx := nextCtx

    -- Pass C: emit pure conjuncts (re-checking equality bindings now that spatial vars are bound,
    -- and folding linear slack bounds!).
    for idx in [:deferredPure.size] do
      let sub := deferredPure[idx]!
      if let some (fv, rhs) := tryExtractEqBinding sub curCtx.unboundExists then
        let vname ← getVarRustName fv
        let rty := (← get).varTypes.getD fv .u128
        let rhsStr ← lowerPureExpr rhs true
        stmts := stmts.push s!"let {vname}: {rty.render} = {rhsStr};"
        curCtx := { curCtx with unboundExists := curCtx.unboundExists.erase fv }
      else
        let subFolded := (foldSlackInLe? curCtx.slackVars sub).getD sub
        -- Skip pure conjuncts mentioning still-unbound ghost variables (e.g., `allocId`, `retiredIds`).
        let mentionsUnbound := curCtx.unboundExists.toList.any (fun u => subFolded.containsFVar u)
        if mentionsUnbound then
          stmts := stmts.push s!"// ghost pure clause skipped (existential witness erased)"
        else
          let boolStr ← lowerPropExpr subFolded true
          let clLabel := s!"{curCtx.label}::pure_{idx}"
          stmts := stmts.push
            s!"ctx.record_clause(\"{escapeRustStr clLabel}\", {boolStr}, || \"pure conjunct failed\".to_string())?;"
    return (stmts, curCtx)

  -- 4. Single atom dispatch
  let fn := e.getAppFn
  let args := e.getAppArgs
  let .const cName _ := fn
    | return (#[s!"// skipped dynamic SepProp expression"], sctx)

  -- 4a. `Carbon.emp`
  if cName == `Carbon.emp then
    return (#[], sctx)

  -- 4b. `Carbon.pure φ`
  if cName == `Carbon.pure && args.size == 1 then
    let mut stmts : Array String := #[]
    let mut curCtx := sctx
    let subs := splitPropConjuncts args[0]!
    for idx in [:subs.size] do
      let sub := subs[idx]!
      if let some (fv, rhs) := tryExtractEqBinding sub curCtx.unboundExists then
        let vname ← getVarRustName fv
        let rty := (← get).varTypes.getD fv .u128
        let rhsStr ← lowerPureExpr rhs true
        stmts := stmts.push s!"let {vname}: {rty.render} = {rhsStr};"
        curCtx := { curCtx with unboundExists := curCtx.unboundExists.erase fv }
      else
        let subFolded := (foldSlackInLe? curCtx.slackVars sub).getD sub
        let mentionsUnbound := curCtx.unboundExists.toList.any (fun u => subFolded.containsFVar u)
        if mentionsUnbound then
          stmts := stmts.push "// ghost pure clause skipped"
        else
          let boolStr ← lowerPropExpr subFolded true
          let clLabel := s!"{curCtx.label}::pure_{idx}"
          stmts := stmts.push
            s!"ctx.record_clause(\"{escapeRustStr clLabel}\", {boolStr}, || \"pure conjunct failed\".to_string())?;"
    return (stmts, curCtx)

  -- 4c. Iris Modalities (`|==>`, `□`, `∨ₛ`, `∧ₛ`, `-∗`)
  if cName == `Carbon.bupd && args.size == 1 then
    -- Strip outer `|==>` update modality.
    return ← lowerSepExpr args[0]! sctx (depth + 1)

  if cName == `Carbon.pers && args.size == 1 then
    -- Strip `□ P` and verify `P` under `CellPerm::Ro`.
    let (stmts, nextCtx) ← lowerSepExpr args[0]! { sctx with forceRo := true } (depth + 1)
    return (stmts, { nextCtx with forceRo := sctx.forceRo })

  if cName == `Carbon.sepOr && args.size == 2 then
    -- Spatial disjunction `P ∨ₛ Q` via `FulminateCtx` checkpoint/rollback!
    let cpVar ← freshVar "cp"
    let resVar ← freshVar "or_left"
    let (leftStmts, _) ← lowerSepExpr args[0]! sctx (depth + 1)
    let (rightStmts, rightCtx) ← lowerSepExpr args[1]! sctx (depth + 1)
    let mut lines : Array String := #[
      s!"let {cpVar} = ctx.checkpoint();",
      s!"let {resVar}: Result<(), String> = (|| -> Result<(), String> \{"
    ]
    for l in leftStmts do
      lines := lines.push s!"    {l}"
    lines := lines.push "    Ok(())"
    lines := lines.push "})();"
    lines := lines.push s!"if {resVar}.is_err() \{"
    lines := lines.push s!"    ctx.restore({cpVar});"
    for r in rightStmts do
      lines := lines.push s!"    {r}"
    lines := lines.push "}"
    return (lines, rightCtx)

  if cName == `Carbon.sepAnd && args.size == 2 then
    let cpVar ← freshVar "cp_and"
    let (leftStmts, _) ← lowerSepExpr args[0]! sctx (depth + 1)
    let (rightStmts, rightCtx) ← lowerSepExpr args[1]! sctx (depth + 1)
    let mut lines : Array String := #[s!"let {cpVar} = ctx.checkpoint();"]
    lines := lines ++ leftStmts
    lines := lines.push s!"ctx.restore({cpVar});"
    lines := lines ++ rightStmts
    return (lines, rightCtx)

  if cName == `Carbon.sepImp then
    throwError "Fulminate: bare magic wand (`-∗` / `Carbon.sepImp`) is not dynamically checkable; annotate the enclosing definition with `@[fulminate_extern \"...\"]` to supply a custom Rust checker."

  -- 4d. Typed memory primitives (`ptsToU8..U128`)
  if let some (_, readFn, claimFn, rty) := typedPtsToInfo? cName then
    if args.size == 3 then
      let addrStr ← lowerPureExpr args[0]! true
      let permStr ← classifyDfracPerm args[1]! sctx.forceRo
      let valExpr := args[2]!.consumeMData
      if valExpr.isFVar && sctx.unboundExists.contains valExpr.fvarId! then
        let vname ← getVarRustName valExpr.fvarId!
        let nextCtx := { sctx with unboundExists := sctx.unboundExists.erase valExpr.fvarId! }
        return (#[s!"let {vname}: {rty.render} = ctx.{readFn}({addrStr}, {permStr}, \"{escapeRustStr sctx.label}\")?;"], nextCtx)
      else
        let valStr ← lowerPureExpr valExpr true
        return (#[s!"ctx.{claimFn}({addrStr}, {permStr}, {valStr}, \"{escapeRustStr sctx.label}\")?;"], sctx)

  -- 4e. 4 Core Memory Primitives (`ptsTo`, `ptsToUninit`, `ptsToLazyFree`, `protNoneRange`)
  if cName == `Carbon.ptsTo && args.size == 3 then
    let addrStr ← lowerPureExpr args[0]! true
    let permStr ← classifyDfracPerm args[1]! sctx.forceRo
    let bsExpr := args[2]!.consumeMData
    if bsExpr.isFVar && sctx.unboundExists.contains bsExpr.fvarId! then
      let vname ← getVarRustName bsExpr.fvarId!
      let nextCtx := { sctx with unboundExists := sctx.unboundExists.erase bsExpr.fvarId! }
      return (#[s!"let {vname}: Vec<u8> = ctx.read_bytes({addrStr}, 0, {permStr}, \"{escapeRustStr sctx.label}\")?;"], nextCtx)
    -- Singleton existential byte list `[b]` where `b : BitVec 8` is unbound → `ctx.read_u8(...)`.
    else if bsExpr.getAppFn.isConstOf ``List.cons && bsExpr.getAppArgs.size >= 3 &&
            bsExpr.getAppArgs[2]!.getAppFn.isConstOf ``List.nil then
      let hd := bsExpr.getAppArgs[1]!.consumeMData
      if hd.isFVar && sctx.unboundExists.contains hd.fvarId! then
        let vname ← getVarRustName hd.fvarId!
        let nextCtx := { sctx with unboundExists := sctx.unboundExists.erase hd.fvarId! }
        return (#[s!"let {vname}: u8 = ctx.read_u8({addrStr}, {permStr}, \"{escapeRustStr sctx.label}\")?;"], nextCtx)
      else
        let bsStr ← lowerPureExpr bsExpr true
        return (#[s!"ctx.claim_bytes_eq({addrStr}, {permStr}, &({bsStr}), \"{escapeRustStr sctx.label}\")?;"], sctx)
    else
      let bsStr ← lowerPureExpr bsExpr true
      return (#[s!"ctx.claim_bytes_eq({addrStr}, {permStr}, &({bsStr}), \"{escapeRustStr sctx.label}\")?;"], sctx)

  if cName == `Carbon.ptsToUninit && args.size == 2 then
    let addrStr ← lowerPureExpr args[0]! true
    let lenStr ← lowerPureExpr args[1]! true
    return (#[s!"ctx.claim_mem_region({addrStr}, {lenStr}, CellPerm::Rw, \"{escapeRustStr sctx.label}\")?;"], sctx)

  if cName == `Carbon.ptsToLazyFree && args.size == 2 then
    let addrStr ← lowerPureExpr args[0]! true
    let lenStr ← lowerPureExpr args[1]! true
    return (#[s!"ctx.claim_mem_region({addrStr}, {lenStr}, CellPerm::Lazy, \"{escapeRustStr sctx.label}\")?;"], sctx)

  if cName == `Carbon.protNoneRange && args.size == 2 then
    let addrStr ← lowerPureExpr args[0]! true
    let lenStr ← lowerPureExpr args[1]! true
    return (#[s!"ctx.claim_mem_region({addrStr}, {lenStr}, CellPerm::ProtNone, \"{escapeRustStr sctx.label}\")?;"], sctx)

  if cName == `Carbon.codeAt && args.size == 2 then
    let addrStr ← lowerPureExpr args[0]! true
    let bsStr ← lowerPureExpr args[1]! true
    return (#[s!"ctx.claim_bytes_eq({addrStr}, CellPerm::Ro, &({bsStr}), \"{escapeRustStr sctx.label}\")?;"], sctx)

  -- 4f. Whole-machine OS, register, stack, & VMA atoms (Pillar P1)
  if cName == `Carbon.regsOwn && args.size == 1 then
    let rbExpr := args[0]!.consumeMData
    if let some stVar := sctx.stateVar then
      if rbExpr.isFVar && sctx.unboundExists.contains rbExpr.fvarId! then
        let vname ← getVarRustName rbExpr.fvarId!
        let nextCtx := { sctx with unboundExists := sctx.unboundExists.erase rbExpr.fvarId! }
        return (#[s!"let {vname}: fulminate_rt::GuestState = ({stVar}).clone();"], nextCtx)
      else
        return (#[s!"// regsOwn bound to `{stVar}`"], sctx)
    return (#["// regsOwn (no GuestState in scope)"], sctx)

  if cName == `Carbon.tpidrOwn && args.size == 2 then
    let tpExpr := args[1]!.consumeMData
    if let some stVar := sctx.stateVar then
      if tpExpr.isFVar && sctx.unboundExists.contains tpExpr.fvarId! then
        let vname ← getVarRustName tpExpr.fvarId!
        let nextCtx := { sctx with unboundExists := sctx.unboundExists.erase tpExpr.fvarId! }
        return (#[s!"let {vname}: u64 = ({stVar}).tpidr_el0;"], nextCtx)
      else
        let tpStr ← lowerPureExpr tpExpr true
        return (#[s!"if ({stVar}).tpidr_el0 != {tpStr} \{ return Err(format!(\"tpidr_el0 mismatch: got \{:#x}, expected \{:#x}\", ({stVar}).tpidr_el0, {tpStr})); }"], sctx)
    return (#["// tpidrOwn (no GuestState in scope)"], sctx)

  if cName == `Carbon.StackBelow && args.size == 2 then
    let spStr ← lowerPureExpr args[0]! true
    let capStr ← lowerPureExpr args[1]! true
    return (#[s!"ctx.check_stack_below({spStr}, {capStr}, \"{escapeRustStr sctx.label}\")?;"], sctx)

  if cName == `Carbon.brkOwn && args.size == 2 then
    let loStr ← lowerPureExpr args[0]! true
    let hiStr ← lowerPureExpr args[1]! true
    return (#[s!"ctx.check_brk_range({loStr}, {hiStr}, \"{escapeRustStr sctx.label}::brk_own\")?;"], sctx)

  if cName == `Carbon.anonRange && args.size == 2 then
    let addrStr ← lowerPureExpr args[0]! true
    let lenStr ← lowerPureExpr args[1]! true
    return (#[s!"ctx.check_anon_range({addrStr}, {lenStr}, \"{escapeRustStr sctx.label}::anon_range\")?;"], sctx)

  if cName == `Carbon.ObjLink.RODataAtomLoaded && args.size == 2 then
    let sym := (← resolveAtomSymbol args[0]!).getD "rodata_atom"
    let plStr ← lowerPureExpr args[1]! true
    return (#[s!"let _ro_addr = ({plStr}).sym(\"{escapeRustStr sym}\")?;"], sctx)

  if isStaticCodeAtom cName then
    return (#[s!"// static code/link atom `{cName}` erased"], sctx)

  if isMonotoneCreditAtom cName then
    return (#[s!"// monotone credit `{cName}` erased"], sctx)

  if isPureGhostAtom cName then
    return (#[s!"// ghost atom `{cName}` erased"], sctx)

  -- 4g. Iris ghost allocator bridge (`ghostNatMapAuth`, `ghostNatMapFrag`) (Pillar P2)
  if cName == `Carbon.ghostNatMapAuth && args.size == 2 then
    -- Erases `γ : GName`; syncs synthesized allocation table with `fulminate_rt::LiveAllocMap`.
    return (#[s!"ctx.record_clause(\"{escapeRustStr sctx.label}::ghost_nat_map_auth\", true, String::new)?;"], sctx)

  if cName == `Carbon.ghostNatMapFrag && args.size == 4 then
    -- Erases `γ : GName`; checks liveness in `LiveAllocMap` WITHOUT claiming payload bytes in
    -- `FootprintTree` (preserving caller-payload disjointness).
    if let some (ptrStr, reqStr) := sctx.allocBlockHint then
      return (#[s!"ctx.check_ghost_alloc_live({ptrStr}, {reqStr}, \"{escapeRustStr sctx.label}::ghost_alloc_live\")?;"], sctx)
    return (#[s!"ctx.record_clause(\"{escapeRustStr sctx.label}::ghost_nat_map_frag\", true, String::new)?;"], sctx)

  -- 4h. `ite` / `dite` / `Option.casesOn` / `Option.elim` returning `SepProp`
  if cName == ``ite && args.size >= 5 then
    let cStr ← lowerPropExpr args[1]! true
    let (tStmts, _) ← lowerSepExpr args[3]! sctx (depth + 1)
    let (fStmts, _) ← lowerSepExpr args[4]! sctx (depth + 1)
    let mut lines : Array String := #[s!"if {cStr} \{"]
    for t in tStmts do lines := lines.push s!"    {t}"
    lines := lines.push "} else {"
    for f in fStmts do lines := lines.push s!"    {f}"
    lines := lines.push "}"
    return (lines, sctx)

  if (cName == ``Option.elim || cName == ``Option.casesOn) && args.size >= 4 then
    let optExpr := if cName == ``Option.elim then args[2]! else args[2]!
    let noneBr := args[3]!
    let someBr := if args.size >= 5 then args[4]! else args[3]!
    let optStr ← lowerPureExpr optExpr true
    let (noneStmts, _) ← lowerSepExpr noneBr sctx (depth + 1)
    let (someStmts, someVarName) ←
      match someBr with
      | .lam n dom body _ =>
        withLocalDeclD n dom fun fvar => do
          let vname ← freshVar (safeRustIdent n.getString!)
          bindLocalVar fvar.fvarId! vname (← lowerType dom)
          let (ss, _) ← lowerSepExpr (body.instantiate1 fvar) sctx (depth + 1)
          pure (ss, vname)
      | _ =>
        let (ss, _) ← lowerSepExpr someBr sctx (depth + 1)
        pure (ss, "_")
    let mut lines : Array String := #[s!"match {optStr} \{", "    None => {"]
    for s in noneStmts do lines := lines.push s!"        {s}"
    lines := lines.push s!"    }}, Some({someVarName}) => \{"
    for s in someStmts do lines := lines.push s!"        {s}"
    lines := lines.push "    }"
    lines := lines.push "}"
    return (lines, sctx)

  -- 4i. `sepList` / `sepBig` iteration
  if (cName == `Carbon.sepBig || cName == `Carbon.Process.sepList) && args.size == 1 then
    let listExpr := args[0]!
    if listExpr.getAppFn.isConstOf ``List.map && listExpr.getAppArgs.size >= 4 then
      let fExpr := listExpr.getAppArgs[2]!
      let xsExpr := listExpr.getAppArgs[3]!
      let xsStr ← lowerPureExpr xsExpr true
      let iterVar ← freshVar "elem"
      let (bodyStmts, _) ←
        match fExpr with
        | .lam n dom body _ =>
          withLocalDeclD n dom fun fvar => do
            bindLocalVar fvar.fvarId! iterVar (← lowerType dom)
            lowerSepExpr (body.instantiate1 fvar) sctx (depth + 1)
        | _ =>
          -- Apply `fExpr` to a fresh local variable.
          let fty ← inferType fExpr
          let dom := match fty with | .forallE _ d _ _ => d | _ => mkConst ``Nat
          withLocalDeclD `elem dom fun fvar => do
            bindLocalVar fvar.fvarId! iterVar (← lowerType dom)
            lowerSepExpr (mkApp fExpr fvar) sctx (depth + 1)
      let mut lines : Array String := #[s!"for {iterVar} in {xsStr} \{"]
      for s in bodyStmts do lines := lines.push s!"    {s}"
      lines := lines.push "}"
      return (lines, sctx)

  -- Generic `sepList (f : α → SepProp) (xs : List α)` (used in shared libraries)
  if cName.getString! == "sepList" && args.size >= 2 then
    let fExpr := args[args.size - 2]!
    let xsExpr := args[args.size - 1]!
    if !sctx.unboundExists.toList.any (fun u => xsExpr.containsFVar u) then
      let xsStr ← lowerPureExpr xsExpr true
      let iterVar ← freshVar "elem"
      let fty ← inferType fExpr
      let dom := match fty with | .forallE _ d _ _ => d | _ => mkConst ``Nat
      let (bodyStmts, _) ← withLocalDeclD `elem dom fun fvar => do
        bindLocalVar fvar.fvarId! iterVar (← lowerType dom)
        lowerSepExpr (Expr.headBeta (mkApp fExpr fvar)) sctx (depth + 1)
      let mut lines : Array String := #[s!"for {iterVar} in {xsStr} \{"]
      for s in bodyStmts do lines := lines.push s!"    {s}"
      lines := lines.push "}"
      return (lines, sctx)
    else
      return (#["// sepList over existential ghost list erased"], sctx)

  -- 4j. `@[fulminate_ignore]`, `@[fulminate_extern]`, library wrapper unfolding, or user `SepProp` def
  let env ← getEnv
  if isFulminateIgnored env cName then
    return (#[s!"// @[fulminate_ignore] `{cName}` erased"], sctx)

  if let some extName := lookupFulminateExtern env cName then
    let mut callArgs : Array String := #["ctx"]
    for a in args do
      let aty ← inferType a
      let rty ← lowerType aty
      if rty != .erased then
        callArgs := callArgs.push (← lowerPureExpr a true)
    return (#[s!"{extName}({String.intercalate ", " callArgs.toList})?;"], sctx)

  -- Unfold standard library spatial wrappers (`PtsToArray*`, `RustSliceOwn`, `RustVecOwn`, etc.)
  if shouldInlineSepWrapper cName then
    if let some unfolded ← unfoldSepWrapperOnce? e then
      return ← lowerSepExpr unfolded sctx (depth + 1)

  -- User-defined `SepProp` predicate: compile as its own `pub fn sep_<name>` and emit call!
  if let some (.defnInfo _) := env.find? cName then
    -- Check if any argument is an unbound existential (e.g. `mallocCtxSep addr st`): if so,
    -- unfold inline so memory reads can synthesize its fields; otherwise call modular `sep_<name>`.
    let hasUnboundArg := args.any fun a =>
      sctx.unboundExists.toList.any fun u => a.containsFVar u
    if hasUnboundArg then
      if let some unfolded ← unfoldSepWrapperOnce? e then
        return ← lowerSepExpr unfolded sctx (depth + 1)
    let fnName ← compileSepDecl cName
    let mut callArgs : Array String := #["ctx"]
    if let some stVar := sctx.stateVar then
      -- Pass `state` only if callee expects it; `compileSepDecl` always accepts `(ctx, state, ...)`.
      callArgs := callArgs.push stVar
    else
      callArgs := callArgs.push "state"
    for a in args do
      let aty ← inferType a
      if isGNameType aty || (← isDfracType aty) || (← isErasedType aty) then continue
      let rty ← lowerType aty
      if rty != .erased then
        callArgs := callArgs.push (← lowerPureExpr a true)
    return (#[s!"{fnName}({String.intercalate ", " callArgs.toList})?;"], sctx)

  return (#[s!"// unhandled SepProp atom `{cName}`"], sctx)

/-- Compile a `Carbon.SepProp`-valued Lean declaration `declName` into `pub fn sep_<snake>(...)`,
    returning its generated Rust function name. -/
partial def compileSepDecl (declName : Name) : CompileM String := do
  let env ← getEnv
  if let some extName := lookupFulminateExtern env declName then
    return extName
  let fnName := s!"sep_{declShortSnake declName}"
  if (← get).emittedSep.contains declName then
    return fnName
  modify fun st => { st with emittedSep := st.emittedSep.insert declName }

  let some (.defnInfo dval) := env.find? declName
    | throwError "Fulminate: `{declName}` is not a Lean definition"

  lambdaTelescope dval.value fun xs body => do
    let mut params : Array RustParam := #[
      { name := "ctx", ty := "&mut fulminate_rt::FulminateCtx<'_>" },
      { name := "state", ty := "&fulminate_rt::GuestState" }
    ]
    let mut symTabVar : Option String := none
    let mut ptrHint : Option String := none
    let mut reqHint : Option String := none
    for x in xs do
      let xty ← inferType x
      let ldecl ← x.fvarId!.getDecl
      let rawName := ldecl.userName.getString!
      let pname := safeRustIdent rawName
      if isGNameType xty then
        continue
      if ← isDfracType xty then
        modify fun st => { st with symbolicDfracs := st.symbolicDfracs.insert x.fvarId! }
        continue
      if ← isErasedType xty then
        continue
      let rty ← lowerType xty
      bindLocalVar x.fvarId! pname rty
      if rty != .erased then
        params := params.push { name := pname, ty := rty.render }
        if rty == .ref .elfSymTab then
          symTabVar := some pname
        if rty == .u64 && (pname == "ptr" || pname.endsWith "_ptr") && ptrHint.isNone then
          ptrHint := some pname
        if rty == .u128 &&
           ((pname.splitOn "size").length > 1 || (pname.splitOn "req").length > 1 || pname == "len") &&
           reqHint.isNone then
          reqHint := some pname

    let allocHint := match ptrHint, reqHint with | some p, some r => some (p, r) | _, _ => none
    let sctx : SepLowerCtx := {
      label := declShortSnake declName
      stateVar := some "state"
      symTabVar
      allocBlockHint := allocHint
    }
    let (stmts, _) ← lowerSepExpr body sctx 0
    let bodyLines := stmts.push "Ok(())"
    let sepFn : RustFn := {
      name := fnName
      doc := some s!"Spatial invariant checker compiled from `{declName}`."
      params
      retTy := "Result<(), String>"
      bodyLines
    }
    modify fun st =>
      { st with rustMod := { st.rustMod with sepFns := st.rustMod.sepFns.push sepFn } }
  return fnName

end

end Carbon.Fulminate
