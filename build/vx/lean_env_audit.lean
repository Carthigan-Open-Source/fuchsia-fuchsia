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

private def runCollectAxioms (env : Environment) (decl : Name) : IO (Array Name) := do
  let ctx : Core.Context := { fileName := "<lean_env_audit>", fileMap := default }
  let st : Core.State := { env := env }
  let (axs, _) ← Core.CoreM.toIO (collectAxioms decl) ctx st
  return axs

private def isCompilerCtorIdx (env : Environment) (d : Name) : Bool :=
  match d with
  | .str ind "ctorIdx" =>
    (env.find? ind matches some (.inductInfo _)) &&
    Compiler.getImplementedBy? env d == some (.str d "_impl")
  | .str (.str ind "ctorIdx") "_impl" =>
    (env.find? ind matches some (.inductInfo _)) &&
    Compiler.getImplementedBy? env (.str ind "ctorIdx") == some d
  | _ => false

def main (args : List String) : IO Unit := do
  initSearchPath (← findSysroot)
  let mut allowedAxioms : Array Name := #[]
  let mut auditedModules : Array (Name × String) := #[]
  for arg in args do
    if let some ax := arg.dropPrefix? "--allow-axiom=" then
      let axName := ax.toString.toName
      if axName == `sorryAx then
        throw (IO.userError "`sorryAx` can never be added to `allowed_axioms`")
      allowedAxioms := allowedAxioms.push axName
    else if let some entry := arg.dropPrefix? "--module=" then
      match entry.toString.splitOn ":" with
      | [modStr, role] => auditedModules := auditedModules.push (modStr.toName, role)
      | _ => throw (IO.userError s!"invalid --module entry: {entry}")
    else
      throw (IO.userError s!"unrecognized argument: {arg}")
  if auditedModules.isEmpty then
    throw (IO.userError "no --module arguments supplied")

  let roleOf? (m : Name) : Option String :=
    (auditedModules.find? (·.1 == m)).map (·.2)

  let imports : Array Import := auditedModules.map fun (m, _) =>
    { module := m, importAll := true }
  let env ← importModules imports {} (loadExts := false)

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
      if !isCompilerCtorIdx env decl then
        if (Compiler.getImplementedBy? env decl).isSome then
          throw (IO.userError s!"Forbidden `@[implemented_by]` attribute on `{decl}` in `{modName}` (role = {role})")
        if strictRole then
          if ci.isUnsafe then
            throw (IO.userError s!"Forbidden `unsafe` declaration `{decl}` in `{modName}` (role = {role})")
          if ci matches .opaqueInfo _ then
            throw (IO.userError s!"Forbidden `opaque` or `partial` declaration `{decl}` in `{modName}` (role = {role})")
      let axioms ← runCollectAxioms env decl
      for ax in axioms do
        if !allowedAxioms.contains ax then
          throw (IO.userError s!"Disallowed axiom `{ax}` used by `{decl}` in `{modName}` (role = {role})")
