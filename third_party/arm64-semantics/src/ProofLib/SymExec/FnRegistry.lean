/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Object.Types
public meta import Lean
public meta import ProofLib.Object.Types

/-!
# Callee Contract Registry `@[fn_spec]` and Completeness Lint (`ProofLib.SymExec.FnRegistry`)

Registers verified per-function contract theorems by their ELF/C symbol name (`@[fn_spec "sym"]`)
so symbolic call tactics (`sym_call`) can look up callee specifications across module boundaries,
and provides `#fn_specs` inspection plus `#check_fn_specs` completeness checking over `CodeAtom`
`.call26` / `.jump26` relocations.
-/

@[expose] public section

namespace Carbon

/-- Extract all external symbol names referenced by `.call26` or `.jump26` relocations in `atom`
    (`TargetRef.sym name _`). Intra-atom or section-local `TargetRef.atom` branches are excluded. -/
def externalCallSymbolsOfAtom (atom : ObjLink.CodeAtom) : List String :=
  atom.relocs.filterMap fun r =>
    match r.kind, r.target with
    | .call26, .sym sym _ => some sym
    | .jump26, .sym sym _ => some sym
    | _, _ => none

/-- Deduplicated external `.call26` / `.jump26` symbol names across `atoms`. -/
def externalCallSymbolsOfAtoms (atoms : List ObjLink.CodeAtom) : List String :=
  (atoms.flatMap externalCallSymbolsOfAtom).eraseDups

end Carbon

end

@[expose] public meta section

namespace Carbon

open Lean Elab Command Term Meta

/-- Persistent entry mapping an ELF/C symbol name `sym` to a verified `@[fn_spec]` theorem. -/
structure FnSpecEntry where
  /-- External ELF/C symbol name (e.g. `"upper_buf"`, `"read"`, `"__errno_location"`). -/
  sym : String
  /-- Fully qualified Lean declaration name of the contract theorem. -/
  declName : Name
  deriving Inhabited, Repr, BEq

/-- Persistent environment state indexing `@[fn_spec]` entries by symbol name. -/
abbrev FnSpecMap := Std.HashMap String (Array Name)

/-- Insert an `FnSpecEntry` into a `FnSpecMap`, preserving registration order without duplicates. -/
def FnSpecMap.insertEntry (m : FnSpecMap) (e : FnSpecEntry) : FnSpecMap :=
  let cur := m.getD e.sym #[]
  if cur.contains e.declName then m else m.insert e.sym (cur.push e.declName)

/-- Persistent environment extension storing all `@[fn_spec]` registrations across modules. -/
initialize fnSpecExt : SimplePersistentEnvExtension FnSpecEntry FnSpecMap ←
  registerSimplePersistentEnvExtension {
    addImportedFn := fun importedArrays =>
      importedArrays.foldl (fun acc arr => arr.foldl FnSpecMap.insertEntry acc) {}
    addEntryFn := FnSpecMap.insertEntry
  }

/-- Look up all `@[fn_spec]` theorem names registered for `sym` in `env`. -/
def lookupFnSpecs (env : Environment) (sym : String) : Array Name :=
  (fnSpecExt.getState env).getD sym #[]

/-- Return all `(sym, declNames)` bindings currently registered in `env`, sorted by `sym`. -/
def allFnSpecsSorted (env : Environment) : Array (String × Array Name) :=
  let pairs := (fnSpecExt.getState env).toArray
  pairs.qsort (fun a b => a.1 < b.1)

/-- `@[fn_spec "sym"]` (or `@[fn_spec]`, defaulting to the last component of the declaration name)
    registers a global `AbiCallOk` symbol contract theorem (`pl.symAddr "sym"`) for automatic
    callee resolution in `sym_call` (both direct `.call26`/`.jump26` calls and `.rodata` `.abs64`
    vtable `BLR`/`BR` dispatches) and completeness auditing in `#check_fn_specs`.

    - Must have global visibility (never `local` or `scoped`); typically emitted automatically from
      `<fn>_atom_ok` via `#derive_fn_specs sym "sym" from <fn>_atom_ok`.
    - Ensure the referenced `def mySpec : AbiSpec` carries `@[expose]` under `public section` so
      downstream `sym_call` callers can reduce `.pre`, `.post`, and `.stackNeed`. -/
syntax (name := fnSpecAttr) "fn_spec" (ppSpace str)? : attr

initialize registerBuiltinAttribute {
  name := `fnSpecAttr
  descr := "Register a per-function contract theorem for an ELF/C symbol (`@[fn_spec \"sym\"]`)"
  applicationTime := .afterTypeChecking
  add := fun declName stx attrKind => do
    unless attrKind == .global do
      throwError "@[fn_spec] must have global visibility so cross-module callers see the contract"
    let sym ← match stx with
      | `(attr| fn_spec $s:str) => pure s.getString
      | `(attr| fn_spec) =>
        match declName with
        | .str _ last => pure last
        | _ => throwError "@[fn_spec] requires an explicit symbol string on non-string declaration names"
      | _ => throwError "invalid @[fn_spec] syntax; expected `@[fn_spec \"sym\"]` or `@[fn_spec]`"
    if sym.isEmpty then
      throwError "@[fn_spec] symbol name must be non-empty"
    let env ← getEnv
    let some info := env.find? declName
      | throwError "unknown declaration `{declName}`"
    match info with
    | .thmInfo _ => pure ()
    | _ =>
      let (isPropTy, _, _) ← MetaM.toIO
        (isProp info.type)
        { fileName := "<fn_spec>", fileMap := default }
        { env }
      unless isPropTy do
        throwError "@[fn_spec] may only be applied to theorems/propositions, got `{declName}`"
    modifyEnv fun env => fnSpecExt.addEntry env { sym, declName }
}

/-- `#fn_specs` (or `#fn_specs "sym"`) prints all `@[fn_spec]` callee contracts currently
    registered in the Lean environment (sorted by symbol name, or filtered to `"sym"`). -/
syntax (name := fnSpecsCmd) "#fn_specs" (ppSpace str)? : command

/-- Command elaborator for `#fn_specs`. -/
@[command_elab fnSpecsCmd]
def elabFnSpecsCmd : CommandElab := fun stx => do
  let filter? : Option String ← match stx with
    | `(command| #fn_specs $s:str) => pure (some s.getString)
    | `(command| #fn_specs) => pure none
    | _ => throwUnsupportedSyntax
  let env ← getEnv
  match filter? with
  | some sym =>
    let decls := lookupFnSpecs env sym
    if decls.isEmpty then
      logInfo m!"@[fn_spec] `{sym}`: (none registered)"
    else
      let lines := decls.toList.map (fun d => m!"  - {MessageData.ofConstName d}")
      logInfo m!"@[fn_spec] `{sym}` ({decls.size}):\n{MessageData.joinSep lines "\n"}"
  | none =>
    let all := allFnSpecsSorted env
    if all.isEmpty then
      logInfo m!"@[fn_spec]: no contracts registered in current environment"
    else
      let lines := all.toList.map fun (sym, decls) =>
        let names := MessageData.joinSep (decls.toList.map MessageData.ofConstName) ", "
        m!"  `{sym}` → [{names}]"
      logInfo m!"Registered @[fn_spec] contracts ({all.size} symbols):\n{MessageData.joinSep lines "\n"}"

/-- Evaluate a closed `Expr` of type `List String` via safe `Meta.whnf` reduction. -/
partial def reduceStringList (e : Expr) : MetaM (Array String) := do
  let mut cur := e
  let mut acc : Array String := #[]
  let mut fuel := 4096
  while fuel > 0 do
    fuel := fuel - 1
    let w ← withTransparency .all (whnf cur)
    if w.isAppOfArity ``List.nil 1 then
      return acc
    else if w.isAppOfArity ``List.cons 3 then
      let head ← withTransparency .all (whnf (w.getArg! 1))
      let some s ← reduceStringExpr? head
        | throwError "#check_fn_specs: could not reduce symbol string `{head}` to a literal"
      acc := acc.push s
      cur := w.getArg! 2
    else
      throwError "#check_fn_specs: could not reduce list `{w}` to `List.nil` / `List.cons`"
  throwError "#check_fn_specs: exceeded reduction fuel while extracting symbol list"
where
  /-- Reduce a closed `String` expression to a concrete `String` literal. -/
  reduceStringExpr? (sExpr : Expr) : MetaM (Option String) := do
    if let .lit (.strVal s) := sExpr then
      return some s
    -- Also handle `String.ofList [Char.ofNat ...]` if produced by whnf
    if sExpr.isAppOfArity ``String.ofList 1 then
      let mut csExpr := sExpr.getArg! 0
      let mut chars : List Char := []
      let mut cfuel := 1024
      while cfuel > 0 do
        cfuel := cfuel - 1
        let cw ← withTransparency .all (whnf csExpr)
        if cw.isAppOfArity ``List.nil 1 then
          return some (String.ofList chars.reverse)
        else if cw.isAppOfArity ``List.cons 3 then
          let ch ← withTransparency .all (whnf (cw.getArg! 1))
          let some n ← reduceNatLit? ch
            | return none
          chars := Char.ofNat n :: chars
          csExpr := cw.getArg! 2
        else
          return none
    return none
  reduceNatLit? (cExpr : Expr) : MetaM (Option Nat) := do
    if cExpr.isAppOfArity ``Char.ofNat 1 then
      let nw ← withTransparency .all (whnf (cExpr.getArg! 0))
      if let .lit (.natVal n) := nw then return some n else return none
    if cExpr.isAppOfArity ``Char.mk 2 then
      let uw ← withTransparency .all (whnf (cExpr.getArg! 0))
      if uw.isAppOfArity ``UInt32.ofBitVec 1 then
        let bw ← withTransparency .all (whnf (uw.getArg! 0))
        if bw.isAppOfArity ``BitVec.ofFin 2 then
          let fw ← withTransparency .all (whnf (bw.getArg! 1))
          if fw.isAppOfArity ``Fin.mk 3 then
            let vw ← withTransparency .all (whnf (fw.getArg! 1))
            if let .lit (.natVal n) := vw then return some n else return none
    return none

/-- `#check_fn_specs <atoms> [ignoring [<str>, ...]]` checks at elaboration time that every
    external `.call26` / `.jump26` symbol target in `<atoms> : List Carbon.ObjLink.CodeAtom` has at
    least one registered `@[fn_spec]` theorem in scope (excluding symbols in `ignoring [...]`).
    Use in `Link.lean` before whole-binary linking to catch missing `@[fn_spec]` / `#derive_fn_specs`
    registrations early. -/
syntax (name := checkFnSpecsCmd)
  "#check_fn_specs " term (" ignoring " term)? : command

/-- Command elaborator for `#check_fn_specs`. -/
@[command_elab checkFnSpecsCmd]
def elabCheckFnSpecsCmd : CommandElab := fun stx => do
  let (atomsStx, ignoreStx?) ← match stx with
    | `(command| #check_fn_specs $atomsTerm ignoring $ignTerm) => pure (atomsTerm, some ignTerm)
    | `(command| #check_fn_specs $atomsTerm) => pure (atomsTerm, none)
    | _ => throwUnsupportedSyntax
  let (syms, ignored) ← liftTermElabM do
    let listCodeAtomTy := mkApp (mkConst ``List [Level.zero]) (mkConst ``ObjLink.CodeAtom)
    let atomsExpr ← elabTermEnsuringType atomsStx listCodeAtomTy
    synthesizeSyntheticMVarsNoPostponing
    let atomsExpr ← instantiateMVars atomsExpr
    let callSymsExpr := mkApp (mkConst ``externalCallSymbolsOfAtoms) atomsExpr
    let syms ← reduceStringList callSymsExpr
    let ignored ← match ignoreStx? with
      | none => pure #[]
      | some ignTerm =>
        let listStrTy := mkApp (mkConst ``List [Level.zero]) (mkConst ``String)
        let ignExpr ← elabTermEnsuringType ignTerm listStrTy
        synthesizeSyntheticMVarsNoPostponing
        let ignExpr ← instantiateMVars ignExpr
        reduceStringList ignExpr
    pure (syms, ignored)
  let env ← getEnv
  let mut missing : Array String := #[]
  for sym in syms do
    unless ignored.contains sym do
      if (lookupFnSpecs env sym).isEmpty then
        missing := missing.push sym
  if !missing.isEmpty then
    let missingFmt := String.intercalate ", " (missing.toList.map fun s => s!"`{s}`")
    throwError "#check_fn_specs failed: missing @[fn_spec] contract(s) for external call target(s): {missingFmt}"

/-- Per-process `MetaM` cache of precomputed `CodeWordTree` word arrays, tree expressions, and word
    counts keyed by `CodeAtom` declaration name. -/
initialize atomWordTreeDataCache :
    IO.Ref (Std.HashMap Name (Option (Array (Option (BitVec 32)) × Expr × Nat))) ← IO.mkRef {}

/-- Per-process `MetaM` cache of synthesized private `(wtreeDef, wtreeOkThm)` auxiliary declaration
    pairs keyed by `CodeAtom` declaration name. -/
initialize atomWordTreeDeclCache :
    IO.Ref (Std.HashMap Name (Array (Name × Name))) ← IO.mkRef {}

end Carbon

end
