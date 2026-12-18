/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Standalone `Lean.Environment` soundness auditor executed via `lean --run`.

Imports only `Lean` at parse/elaboration time and loads audited `.olean`
modules at runtime as passive data (`importModules` with `importAll := true`
and `loadExts := false`), so syntax/macro extensions, `set_option` overrides,
and `initialize` hooks in audited modules cannot interfere with the audit.
-/
import Lean

open Lean

private structure AxiomAuditState where
  /-- Memoized exact transitive axiom sets (sorted) for completed SCCs. -/
  cache : NameMap (Array Name) := {}
  /-- Tarjan DFS discovery index for declarations currently on `stack`. -/
  index : NameMap Nat := {}
  /-- Tarjan low-link value for declarations currently on `stack`. -/
  lowlink : NameMap Nat := {}
  /-- Stack of active SCC candidates in discovery order. -/
  stack : Array Name := #[]
  nextIdx : Nat := 0

private abbrev AxiomAuditM := StateM AxiomAuditState

/-- Collect all axioms transitively reachable from `c` using Tarjan's SCC
    algorithm over `env.checked.get` without consulting `exportedAxiomsExt`
    (extensions are disabled via `loadExts := false`). Every declaration is
    visited at most once (`O(V + E)`), and mutually recursive declarations
    (such as inductives and constructors) all receive the exact union of
    axioms reachable from their SCC before being inserted into `cache`. -/
private partial def collectAxiomsRec (env : Environment) (c : Name) :
    AxiomAuditM NameSet := do
  let st ← get
  if let some axs := st.cache.find? c then
    return axs.foldl (init := {}) (·.insert ·)
  let idx := st.nextIdx
  set { st with
    nextIdx := idx + 1
    index := st.index.insert c idx
    lowlink := st.lowlink.insert c idx
    stack := st.stack.push c
  }
  let mut axs : NameSet := {}
  let visitName (dep : Name) (acc : NameSet) : AxiomAuditM NameSet := do
    let s ← get
    if let some cached := s.cache.find? dep then
      return cached.foldl (init := acc) (·.insert ·)
    if let some depIdx := s.index.find? dep then
      let curLow := (s.lowlink.find? c).getD idx
      if depIdx < curLow then
        modify fun s => { s with lowlink := s.lowlink.insert c depIdx }
      return acc
    let depAxs ← collectAxiomsRec env dep
    let s' ← get
    -- If `dep` closed its own SCC it was already evicted from `lowlink` and
    -- cannot reach any ancestor of `c`, so defaulting to `idx` leaves `curLow` intact.
    let depLow := (s'.lowlink.find? dep).getD idx
    let curLow := (s'.lowlink.find? c).getD idx
    if depLow < curLow then
      modify fun s => { s with lowlink := s.lowlink.insert c depLow }
    return depAxs.foldl (init := acc) (·.insert ·)
  let visitExpr (e : Expr) (acc : NameSet) : AxiomAuditM NameSet := do
    let mut a := acc
    for dep in e.getUsedConstants do
      a ← visitName dep a
    return a
  match env.checked.get.find? c with
  | some (.axiomInfo v) =>
      axs ← visitExpr v.type (axs.insert c)
  | some (.defnInfo v) =>
      axs ← visitExpr v.type axs
      axs ← visitExpr v.value axs
  | some (.thmInfo v) =>
      axs ← visitExpr v.type axs
      axs ← visitExpr v.value axs
  | some (.opaqueInfo v) =>
      axs ← visitExpr v.type axs
      axs ← visitExpr v.value axs
  | some (.ctorInfo v) =>
      axs ← visitExpr v.type axs
  | some (.recInfo v) =>
      axs ← visitExpr v.type axs
  | some (.inductInfo v) =>
      axs ← visitExpr v.type axs
      for ctor in v.ctors do
        axs ← visitName ctor axs
  | some (.quotInfo _) | none => pure ()
  let sDone ← get
  let low := (sDone.lowlink.find? c).getD idx
  if low == idx then
    let res := axs.toArray.qsort Name.lt
    let mut stack := sDone.stack
    let mut cache := sDone.cache
    let mut index := sDone.index
    let mut lowlink := sDone.lowlink
    let mut done := false
    while !done do
      match stack.back? with
      | none => done := true
      | some w =>
        stack := stack.pop
        cache := cache.insert w res
        index := index.erase w
        lowlink := lowlink.erase w
        if w == c then
          done := true
    set { sDone with stack, cache, index, lowlink }
  return axs

private def collectAxiomsMemo (env : Environment) (decl : Name) : AxiomAuditM (Array Name) := do
  if let some cached := (← get).cache.find? decl then
    return cached
  let _ ← collectAxiomsRec env decl
  return ((← get).cache.find? decl).getD #[]

private def isPropInductiveType : Expr → Bool
  | .forallE _ _ body _ => isPropInductiveType body
  | .sort u => u.isZero
  | _ => false

private def peelLambdas : Nat → Expr → Option Expr
  | 0, e => some e
  | n + 1, .lam _ _ body _ => peelLambdas n body
  | _, _ => none

private def expectedIndApp (ind : Name) (lparams : List Name) (arity : Nat) : Expr :=
  let base := Expr.const ind (lparams.map Level.param)
  (List.range arity).foldl (fun acc i => .app acc (.bvar (arity - i))) base

private def isCompilerCtorIdxBody (env : Environment) (indVal : InductiveVal) (value : Expr) : Bool :=
  let arity := indVal.numParams + indVal.numIndices
  match peelLambdas (arity + 1) value with
  | none => false
  | some body =>
    let expectedFn :=
      Expr.const (mkCasesOnName indVal.name)
        (Level.succ Level.zero :: indVal.levelParams.map Level.param)
    let args := body.getAppArgs
    let expectedArgCount := indVal.numParams + 1 + indVal.numIndices + 1 + indVal.ctors.length
    if body.getAppFn != expectedFn || args.size != expectedArgCount then
      false
    else
      let paramsOk :=
        (List.range indVal.numParams).all fun j =>
          args[j]! == .bvar (arity - j)
      let motiveOk :=
        match peelLambdas (indVal.numIndices + 1) args[indVal.numParams]! with
        | some (.const `Nat []) => true
        | _ => false
      let indicesOk :=
        (List.range indVal.numIndices).all fun k =>
          args[indVal.numParams + 1 + k]! == .bvar (indVal.numIndices - k)
      let majorOk :=
        args[arity + 1]! == .bvar 0
      let minorsOk :=
        (List.range indVal.ctors.length).all fun c =>
          match env.find? indVal.ctors[c]! with
          | some (.ctorInfo ctorVal) =>
            match peelLambdas ctorVal.numFields args[arity + 2 + c]! with
            | some (.lit (.natVal n)) => n == c
            | _ => false
          | _ => false
      paramsOk && motiveOk && indicesOk && majorOk && minorsOk

private def peelForallToLocalCtx :
    Nat → Expr → Nat → LocalContext → Array Expr → Option (LocalContext × Array Expr × Expr)
  | 0, retTy, _, lctx, fvars => some (lctx, fvars, retTy.instantiateRev fvars)
  | n + 1, .forallE binderName d b bi, idx, lctx, fvars =>
    let fid : FVarId := { name := .num `_audit_fv idx }
    let dInst := d.instantiateRev fvars
    let lctx' := lctx.mkLocalDecl fid binderName dInst bi
    peelForallToLocalCtx n b (idx + 1) lctx' (fvars.push (.fvar fid))
  | _, _, _, _, _ => none

/-- Verify via the Lean kernel (`Kernel.isDefEq`) that `ctorIdxName` reduces to
    literal `c` on every constructor `indVal.ctors[c]` for arbitrary parameter
    and field values. Closes forged `T.casesOn` definitions (e.g. an inductive
    added via `addDecl` paired with a hand-written swapped `T.casesOn`). -/
private def ctorIdxMatchesKernelTags (env : Environment) (indVal : InductiveVal)
    (ctorIdxName : Name) : Bool :=
  let lvls := indVal.levelParams.map Level.param
  (List.range indVal.ctors.length).all fun c =>
    match env.find? indVal.ctors[c]! with
    | some (.ctorInfo ctorVal) =>
      match peelForallToLocalCtx (indVal.numParams + ctorVal.numFields) ctorVal.type 0 {} #[] with
      | none => false
      | some (lctx, fvars, retTy) =>
        let retArgs := retTy.getAppArgs
        if retTy.getAppFn != .const indVal.name lvls ||
            retArgs.size != indVal.numParams + indVal.numIndices then
          false
        else
          let ctorApp := mkAppN (.const ctorVal.name lvls) fvars
          let lhs := mkAppN (.const ctorIdxName lvls) (retArgs.push ctorApp)
          let rhs := Expr.lit (.natVal c)
          match Kernel.isDefEq env lctx lhs rhs with
          | .ok true => true
          | _ => false
    | _ => false

private def isCompilerCtorIdxPair (env : Environment) (modIdx : Nat) (ind : Name) : Bool :=
  match env.getModuleIdxFor? ind, env.find? ind with
  | some indModIdx, some (.inductInfo indVal) =>
    if indModIdx != modIdx || indVal.isUnsafe || indVal.ctors.length ≤ 1 ||
        isPropInductiveType indVal.type then
      false
    else
      let ctorIdxName := .str ind "ctorIdx"
      let implName := .str ctorIdxName "_impl"
      match env.getModuleIdxFor? ctorIdxName, env.getModuleIdxFor? implName,
          env.find? ctorIdxName, env.find? implName with
      | some ctorModIdx, some implModIdx, some (.defnInfo ctorDef), some (.defnInfo implDef) =>
        let arity := indVal.numParams + indVal.numIndices
        let implBodyMatches :=
          match peelLambdas (arity + 1) implDef.value with
          | some (.app (.app (.const `getObjTagNat [_]) targetTy) (.bvar 0)) =>
            targetTy == expectedIndApp ind indVal.levelParams arity
          | _ => false
        ctorModIdx == modIdx &&
        implModIdx == modIdx &&
        ctorDef.safety != .unsafe &&
        ctorDef.levelParams == indVal.levelParams &&
        Compiler.getImplementedBy? env ctorIdxName == some implName &&
        implDef.levelParams == ctorDef.levelParams &&
        implDef.type == ctorDef.type &&
        isCompilerCtorIdxBody env indVal ctorDef.value &&
        ctorIdxMatchesKernelTags env indVal ctorIdxName &&
        implBodyMatches
      | _, _, _, _ => false
  | _, _ => false

private def isCompilerCtorIdx (env : Environment) (modIdx : Nat) (d : Name) : Bool :=
  match d with
  | .str ind "ctorIdx" => isCompilerCtorIdxPair env modIdx ind
  | _ => false

private def isCompilerCtorIdxImpl (env : Environment) (modIdx : Nat) (d : Name) : Bool :=
  match d with
  | .str (.str ind "ctorIdx") "_impl" => isCompilerCtorIdxPair env modIdx ind
  | _ => false

private def hasInitExtension (md : ModuleData) (extName : Name) : Bool :=
  md.entries.any (fun (n, _) => n == extName)

def main (args : List String) : IO Unit := do
  initSearchPath (← findSysroot)
  let mut allowedAxioms : Array Name := #[]
  let mut auditedModules : Array (Name × String) := #[]
  let mut requiredTheorems : Array Name := #[]
  for arg in args do
    if let some ax := arg.dropPrefix? "--allow-axiom=" then
      let axName := ax.toString.toName
      if axName == `sorryAx || axName == `lcProof then
        throw (IO.userError s!"`{axName}` can never be added to `allowed_axioms`")
      allowedAxioms := allowedAxioms.push axName
    else if let some entry := arg.dropPrefix? "--module=" then
      match entry.toString.splitOn ":" with
      | [modStr, role] => auditedModules := auditedModules.push (modStr.toName, role)
      | _ => throw (IO.userError s!"invalid --module entry: {entry}")
    else if let some thm := arg.dropPrefix? "--require-theorem=" then
      requiredTheorems := requiredTheorems.push thm.toString.toName
    else
      throw (IO.userError s!"unrecognized argument: {arg}")
  if auditedModules.isEmpty then
    throw (IO.userError "no --module arguments supplied")

  let roleOf? (m : Name) : Option String :=
    (auditedModules.find? (·.1 == m)).map (·.2)

  let imports : Array Import := auditedModules.map fun (m, _) =>
    { module := m, importAll := true }
  let env ← importModules imports {} (loadExts := false)
  let privateEnv := env.setExporting false
  let mut axState : AxiomAuditState := {}

  for (modName, role) in auditedModules do
    let some modIdx := env.header.moduleNames.idxOf? modName
      | throw (IO.userError s!"Audited module `{modName}` is missing from Lean environment")
    let md := env.header.moduleData[modIdx]!
    let strictRole := role == "trusted" || role == "spec"
    if strictRole then
      for imp in md.imports do
        let root := imp.module.getRoot
        if root == `Lean || root == `Lake then
          throw (IO.userError s!"Forbidden `{root}` import `{imp.module}` in `{modName}` (role = {role})")
        if root != `Init && root != `Std then
          let allowedImport :=
            match role, roleOf? imp.module with
            | "trusted", some "trusted" => true
            | "spec", some "trusted" | "spec", some "spec" => true
            | _, _ => false
          if !allowedImport then
            throw (IO.userError s!"Forbidden non-{role} import `{imp.module}` in `{modName}` (role = {role})")
    for ci in md.constants do
      let decl := ci.name
      if ci matches .axiomInfo _ then
        throw (IO.userError s!"Forbidden `axiom` declaration `{decl}` in `{modName}` (role = {role})")
      if isExtern env decl then
        throw (IO.userError s!"Forbidden `@[extern]` attribute on `{decl}` in `{modName}` (role = {role})")
      if !isCompilerCtorIdx env modIdx decl then
        if (Compiler.getImplementedBy? env decl).isSome then
          throw (IO.userError s!"Forbidden `@[implemented_by]` attribute on `{decl}` in `{modName}` (role = {role})")
      if !isCompilerCtorIdxImpl env modIdx decl then
        if ci.isUnsafe then
          throw (IO.userError s!"Forbidden `unsafe` declaration `{decl}` in `{modName}` (role = {role})")
      if strictRole then
        if ci matches .opaqueInfo _ then
          throw (IO.userError s!"Forbidden `opaque` or `partial` declaration `{decl}` in `{modName}` (role = {role})")
      let (axioms, nextAxState) := (collectAxiomsMemo privateEnv decl).run axState
      axState := nextAxState
      for ax in axioms do
        if !allowedAxioms.contains ax then
          throw (IO.userError s!"Disallowed axiom `{ax}` used by `{decl}` in `{modName}` (role = {role})")
    if hasInitExtension md `Lean.regularInitAttr then
      throw (IO.userError s!"Forbidden `initialize` / `@[init]` hook (`Lean.regularInitAttr`) in `{modName}` (role = {role})")
    if hasInitExtension md `Lean.builtinInitAttr then
      throw (IO.userError s!"Forbidden `builtin_initialize` / `@[builtin_init]` hook (`Lean.builtinInitAttr`) in `{modName}` (role = {role})")

  let auditedModuleSet : Std.HashSet Name :=
    auditedModules.foldl (fun acc (m, _) => acc.insert m) {}
  for thm in requiredTheorems do
    match env.find? thm with
    | none =>
      throw (IO.userError s!"Required theorem `{thm}` is missing from Lean environment")
    | some (.thmInfo _) =>
      match env.getModuleIdxFor? thm with
      | some modIdx =>
        let defMod := env.header.moduleNames[modIdx]!
        if !auditedModuleSet.contains defMod then
          throw (IO.userError s!"Required theorem `{thm}` is defined in unaudited module `{defMod}`")
      | none =>
        throw (IO.userError s!"Required theorem `{thm}` is not defined in an audited module")
    | some _ =>
      throw (IO.userError s!"Required theorem `{thm}` is not a `theorem` declaration")
