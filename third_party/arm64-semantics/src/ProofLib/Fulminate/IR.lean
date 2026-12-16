/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import Lean

/-!
# Fulminate Clean-Slate IR, Attributes, Type Lowering, & Rust Emitter (`ProofLib.Fulminate.IR`)

- **Layer / Role**: Untrusted dynamic invariant & contract compiler (`ProofLib.Fulminate`, `0` TCB
  LOC, zero `Iris` imports).
- **Purpose**: Provides:
  1. Persistent attributes `@[fulminate_extern "rust_fn"]`, `@[fulminate_loop "sym" byteOff]`, and
     `@[fulminate_ignore]`.
  2. Typed Rust IR (`RustTy`, `RustExpr`, `RustStmt`, `RustFn`, `RustStruct`, `RustEnum`,
     `RustModule`) targeting `fulminate_rt`.
  3. Clean-slate Lean-to-Rust type lowering (`Nat`/`Int`/`BitVec`/`List`/`Option`/`MachineRegs`/
     `LinkPlacement` → `&ElfSymTab`, plus `Dfrac`/`Qp`/`GName` erasure and automatic ADT
     collection).
  4. Deterministic Rust source rendering (`RustModule.render`).
-/

public meta section

set_option autoImplicit false

namespace Carbon.Fulminate

open Lean Meta

/-! ## 1. Attributes (`@[fulminate_extern]`, `@[fulminate_loop]`, `@[fulminate_ignore]`) -/

/-- Entry mapping a Lean declaration to an external hand-written Rust function name. -/
structure ExternEntry where
  declName : Name
  rustName : String
  deriving Inhabited, Repr, BEq

/-- Entry registering a mid-function loop invariant at `(symbol, byteOff)`. -/
structure LoopEntry where
  declName : Name
  symbol : String
  byteOff : Nat
  deriving Inhabited, Repr, BEq

abbrev ExternMap := Std.HashMap Name String
abbrev LoopMap := Std.HashMap Name LoopEntry
abbrev IgnoreSet := Std.HashSet Name

initialize fulminateExternExt : SimplePersistentEnvExtension ExternEntry ExternMap ←
  registerSimplePersistentEnvExtension {
    addImportedFn := fun arrs =>
      arrs.foldl (fun acc arr => arr.foldl (fun m e => m.insert e.declName e.rustName) acc) {}
    addEntryFn := fun m e => m.insert e.declName e.rustName
  }

initialize fulminateLoopExt : SimplePersistentEnvExtension LoopEntry LoopMap ←
  registerSimplePersistentEnvExtension {
    addImportedFn := fun arrs =>
      arrs.foldl (fun acc arr => arr.foldl (fun m e => m.insert e.declName e) acc) {}
    addEntryFn := fun m e => m.insert e.declName e
  }

initialize fulminateIgnoreExt : SimplePersistentEnvExtension Name IgnoreSet ←
  registerSimplePersistentEnvExtension {
    addImportedFn := fun arrs =>
      arrs.foldl (fun acc arr => arr.foldl (fun s n => s.insert n) acc) {}
    addEntryFn := fun s n => s.insert n
  }

/-- Look up `@[fulminate_extern]` override name for `declName`. -/
def lookupFulminateExtern (env : Environment) (declName : Name) : Option String :=
  (fulminateExternExt.getState env).get? declName

/-- Look up `@[fulminate_loop]` metadata for `declName`. -/
def lookupFulminateLoop (env : Environment) (declName : Name) : Option LoopEntry :=
  (fulminateLoopExt.getState env).get? declName

/-- Return `true` if `declName` is marked `@[fulminate_ignore]`. -/
def isFulminateIgnored (env : Environment) (declName : Name) : Bool :=
  (fulminateIgnoreExt.getState env).contains declName

syntax (name := fulminateExternAttr) "fulminate_extern" (str)? : attr
syntax (name := fulminateLoopAttr) "fulminate_loop" str num : attr
syntax (name := fulminateIgnoreAttr) "fulminate_ignore" : attr

/-- Convert a CamelCase or dotted Lean identifier into a safe Rust `snake_case` identifier. -/
def toSnakeCase (raw : String) : String := Id.run do
  let mut out := ""
  let chars := raw.toList
  let mut prevLowerOrDigit := false
  for c in chars do
    if c == '.' || c == '\'' || c == '-' || c == ' ' then
      if !out.isEmpty && !out.endsWith "_" then
        out := out.push '_'
      prevLowerOrDigit := false
    else if c.isUpper then
      if prevLowerOrDigit && !out.isEmpty && !out.endsWith "_" then
        out := out.push '_'
      out := out.push c.toLower
      prevLowerOrDigit := false
    else if c.isAlphanum || c == '_' then
      out := out.push c
      prevLowerOrDigit := c.isLower || c.isDigit
    else
      if !out.isEmpty && !out.endsWith "_" then
        out := out.push '_'
      prevLowerOrDigit := false
  let cleaned := if out.isEmpty then "anon" else out
  let cleaned := if cleaned.front.isDigit then s!"v_{cleaned}" else cleaned
  cleaned

private def rustKeywords : Array String := #[
  "as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else", "enum",
  "extern", "false", "final", "fn", "for", "if", "impl", "in", "let", "loop", "macro", "match",
  "mod", "move", "mut", "override", "priv", "pub", "ref", "return", "self", "Self", "static",
  "struct", "super", "trait", "true", "try", "type", "typeof", "unsafe", "unsized", "use",
  "virtual", "where", "while", "yield"
]

/-- Escape a Rust identifier if it collides with a reserved keyword. -/
def safeRustIdent (s : String) : String :=
  let base := toSnakeCase s
  if rustKeywords.contains base then s!"{base}_" else base

/-- Convert a Lean declaration name into a CamelCase Rust type name. -/
def toRustTypeName (n : Name) : String := Id.run do
  let raw := n.getString!
  let mut out := ""
  let mut capNext := true
  for c in raw.toList do
    if c == '_' || c == '.' || c == '\'' || c == '-' then
      capNext := true
    else if c.isAlphanum then
      out := out.push (if capNext then c.toUpper else c)
      capNext := false
  if out.isEmpty then "AnonType" else out

/-- Convert a Lean declaration name into a snake_case suffix using its last component. -/
def declShortSnake (n : Name) : String :=
  safeRustIdent n.getString!

/-- Escape a string for a Rust double-quoted string literal. -/
def escapeRustStr (s : String) : String := Id.run do
  let mut out := ""
  for c in s.toList do
    match c with
    | '\\' => out := out ++ "\\\\"
    | '"'  => out := out ++ "\\\""
    | '\n' => out := out ++ "\\n"
    | '\r' => out := out ++ "\\r"
    | '\t' => out := out ++ "\\t"
    | _    => out := out.push c
  out

initialize registerBuiltinAttribute {
  name := `fulminateExternAttr
  descr := "Register an external hand-written Rust function for Fulminate compilation"
  add := fun decl stx _kind => do
    let rustName :=
      match stx with
      | `(attr| fulminate_extern $s:str) => s.getString
      | _ => s!"extern_{declShortSnake decl}"
    modifyEnv fun env => fulminateExternExt.addEntry env { declName := decl, rustName }
}

initialize registerBuiltinAttribute {
  name := `fulminateLoopAttr
  descr := "Register a mid-function loop invariant at `(symbol, byteOff)` for Fulminate cutpoints"
  add := fun decl stx _kind => do
    match stx with
    | `(attr| fulminate_loop $sym:str $off:num) =>
      modifyEnv fun env =>
        fulminateLoopExt.addEntry env {
          declName := decl
          symbol := sym.getString
          byteOff := off.getNat
        }
    | _ => throwError "expected `@[fulminate_loop \"symbol\" byteOff]`"
}

initialize registerBuiltinAttribute {
  name := `fulminateIgnoreAttr
  descr := "Erase a SepProp helper (such as a static code-loading bundle) during Fulminate compilation"
  add := fun decl _stx _kind => do
    modifyEnv fun env => fulminateIgnoreExt.addEntry env decl
}

/-! ## 2. Clean-Slate Rust IR -/

/-- Rust types emitted by the clean-slate `AtomSep` Fulminate compiler. -/
inductive RustTy where
  | unit
  | bool
  | u8 | u16 | u32 | u64 | u128
  | i128
  | string
  | vec (elem : RustTy)
  | option (elem : RustTy)
  | tuple (elems : List RustTy)
  | result (ok : RustTy) (err : RustTy)
  | ref (inner : RustTy)
  | mutRef (inner : RustTy)
  | named (name : String)
  | guestState
  | pstate
  | simdRegs
  | elfSymTab
  | erased
  deriving Inhabited, BEq, Repr

/-- Render a `RustTy` into valid Rust type syntax. -/
partial def RustTy.render : RustTy → String
  | .unit => "()"
  | .bool => "bool"
  | .u8 => "u8"
  | .u16 => "u16"
  | .u32 => "u32"
  | .u64 => "u64"
  | .u128 => "u128"
  | .i128 => "i128"
  | .string => "String"
  | .vec e => s!"Vec<{e.render}>"
  | .option e => s!"Option<{e.render}>"
  | .tuple es =>
    match es with
    | [] => "()"
    | [x] => s!"({x.render},)"
    | _ => s!"({String.intercalate ", " (es.map RustTy.render)})"
  | .result ok err => s!"Result<{ok.render}, {err.render}>"
  | .ref inner => s!"&{inner.render}"
  | .mutRef inner => s!"&mut {inner.render}"
  | .named n => n
  | .guestState => "fulminate_rt::GuestState"
  | .pstate => "fulminate_rt::PState"
  | .simdRegs => "[u128; 32]"
  | .elfSymTab => "fulminate_rt::ElfSymTab"
  | .erased => "()"

/-- True when a Rust type is cheap `Copy` (no `.clone()` needed on reuse). -/
def RustTy.isCopy : RustTy → Bool
  | .unit | .bool | .u8 | .u16 | .u32 | .u64 | .u128 | .i128
  | .pstate | .simdRegs | .ref _ | .erased => true
  | _ => false

/-- Rust struct field declaration. -/
structure RustField where
  name : String
  ty : RustTy
  deriving Inhabited, Repr

/-- Rust `struct` definition. -/
structure RustStruct where
  name : String
  doc : Option String := none
  fields : Array RustField
  deriving Inhabited, Repr

/-- Rust `enum` variant declaration. -/
structure RustVariant where
  name : String
  fields : Array RustField
  deriving Inhabited, Repr

/-- Rust `enum` definition. -/
structure RustEnum where
  name : String
  doc : Option String := none
  variants : Array RustVariant
  deriving Inhabited, Repr

/-- Rust function parameter. -/
structure RustParam where
  name : String
  ty : String
  deriving Inhabited, Repr

/-- Rust function definition. -/
structure RustFn where
  name : String
  doc : Option String := none
  generics : Option String := none
  params : Array RustParam
  retTy : String
  bodyLines : Array String
  deriving Inhabited, Repr

/-- Complete Rust module emitted by `#fulminate_check` / `#fulminate_compile`. -/
structure RustModule where
  structs : Array RustStruct := #[]
  enums : Array RustEnum := #[]
  pureFns : Array RustFn := #[]
  sepFns : Array RustFn := #[]
  contracts : Array RustFn := #[]
  cutpoints : Array RustFn := #[]
  deriving Inhabited, Repr

private def renderFn (f : RustFn) : String := Id.run do
  let mut lines : Array String := #[]
  if let some d := f.doc then
    lines := lines.push s!"/// {d}"
  let gen := match f.generics with | some g => s!"<{g}>" | none => ""
  let params := String.intercalate ", " (f.params.toList.map fun p => s!"{p.name}: {p.ty}")
  lines := lines.push s!"pub fn {f.name}{gen}({params}) -> {f.retTy} \{"
  for l in f.bodyLines do
    lines := lines.push s!"    {l}"
  lines := lines.push "}"
  String.intercalate "\n" lines.toList

private def renderStruct (s : RustStruct) : String := Id.run do
  let mut lines : Array String := #[]
  if let some d := s.doc then
    lines := lines.push s!"/// {d}"
  lines := lines.push "#[derive(Debug, Clone, PartialEq, Eq)]"
  lines := lines.push s!"pub struct {s.name} \{"
  for f in s.fields do
    lines := lines.push s!"    pub {f.name}: {f.ty.render},"
  lines := lines.push "}"
  String.intercalate "\n" lines.toList

private def renderEnum (e : RustEnum) : String := Id.run do
  let mut lines : Array String := #[]
  if let some d := e.doc then
    lines := lines.push s!"/// {d}"
  lines := lines.push "#[derive(Debug, Clone, PartialEq, Eq)]"
  lines := lines.push s!"pub enum {e.name} \{"
  for v in e.variants do
    if v.fields.isEmpty then
      lines := lines.push s!"    {v.name},"
    else
      let fs := String.intercalate ", " (v.fields.toList.map fun f => s!"{f.name}: {f.ty.render}")
      lines := lines.push s!"    {v.name} \{ {fs} },"
  lines := lines.push "}"
  String.intercalate "\n" lines.toList

/-- Render a complete `RustModule` into formatted Rust source. -/
def RustModule.render (m : RustModule) (withLicense : Bool := false) : String := Id.run do
  let mut parts : Array String := #[]
  if withLicense then
    parts := parts.push (
      "// Copyright 2026 Google LLC\n" ++
      "//\n" ++
      "// All code is licensed under the Apache License, Version 2.0 (the \"Apache 2.0\"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0\n" ++
      "//\n" ++
      "// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an \"AS IS\" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and\n" ++
      "// limitations under the License.\n" ++
      "\n" ++
      "// Auto-generated by `ProofLib.Fulminate` (`0` TCB LOC). Do not hand-edit."
    )
  parts := parts.push "#![allow(dead_code, unused_variables, unused_mut, clippy::all)]\nuse fulminate_rt::*;"
  for s in m.structs do
    parts := parts.push (renderStruct s)
  for e in m.enums do
    parts := parts.push (renderEnum e)
  for f in m.pureFns do
    parts := parts.push (renderFn f)
  for f in m.sepFns do
    parts := parts.push (renderFn f)
  for f in m.contracts do
    parts := parts.push (renderFn f)
  for f in m.cutpoints do
    parts := parts.push (renderFn f)
  String.intercalate "\n\n" parts.toList ++ "\n"

/-! ## 3. Compilation State & Type Lowering -/

/-- Mutable compilation state shared across Pure, Sep, and Contract passes. -/
structure CompileState where
  rustMod : RustModule := {}
  emittedTypes : Std.HashSet Name := {}
  emittedPure : Std.HashSet Name := {}
  emittedSep : Std.HashSet Name := {}
  emittedContracts : Std.HashSet Name := {}
  emittedCutpoints : Std.HashSet Name := {}
  /-- Track local variable Rust types for clean rendering / cloning. -/
  varTypes : Std.HashMap FVarId RustTy := {}
  /-- Track local variable Rust names. -/
  varNames : Std.HashMap FVarId String := {}
  /-- Free variables representing symbolic `Dfrac` arguments (auto-lowered to `CellPerm::Ro`). -/
  symbolicDfracs : Std.HashSet FVarId := {}
  /-- Fresh temporary counter. -/
  freshIdx : Nat := 0
  deriving Inhabited

abbrev CompileM := StateRefT CompileState MetaM

/-- Generate a fresh temporary Rust identifier with prefix `pfx`. -/
def freshVar (pfx : String := "t") : CompileM String := do
  let idx := (← get).freshIdx
  modify fun st => { st with freshIdx := idx + 1 }
  return s!"__{pfx}_{idx}"

/-- Check if a Lean type expression is erased in Rust (`Dfrac`, `Qp`, `GName`, `VaGranularity`,
    `Prop`, `Sort`, `Type`, `ProcessOutcome → Prop`). -/
def isErasedType (ty : Expr) : MetaM Bool := do
  let ty ← whnf ty
  if ty.isSort then return true
  if ← isProp ty then return true
  let fn := ty.getAppFn
  match fn with
  | .const c _ =>
    if c == ``Nat then return false
    if c == `Carbon.Dfrac || c == `Carbon.Qp || c == `Carbon.GName ||
       c == `Carbon.VaGranularity || c == `Arm64.Process.ProcessOutcome then
      return true
    if ty.isForall then
      let bodyTy := ty.bindingBody!
      if bodyTy.isSort then return true
    return false
  | .forallE _ _ body _ =>
    -- Functions returning `Prop` (like `onExit : ProcessOutcome → Prop`) are erased.
    if body.isSort && body.sortLevel! == Level.zero then return true
    return false
  | _ => return false

/-- Check if a Lean type is `Carbon.Dfrac`. -/
def isDfracType (ty : Expr) : MetaM Bool := do
  let ty ← whnf ty
  return ty.getAppFn.isConstOf `Carbon.Dfrac

/-- Check if a Lean type is `Carbon.GName` (checking before `whnf` unfolds `abbrev GName := Nat`). -/
def isGNameType (ty : Expr) : Bool :=
  ty.getAppFn.isConstOf `Carbon.GName

/-- Check if a Lean type is `Carbon.ObjLink.LinkPlacement`. -/
def isLinkPlacementType (ty : Expr) : MetaM Bool := do
  if ty.getAppFn.isConstOf `Carbon.ObjLink.LinkPlacement then return true
  let ty ← whnf ty
  return ty.getAppFn.isConstOf `Carbon.ObjLink.LinkPlacement

/-- Check if a Lean type is `Carbon.MachineRegs`. -/
def isMachineRegsType (ty : Expr) : MetaM Bool := do
  if ty.getAppFn.isConstOf `Carbon.MachineRegs then return true
  let ty ← whnf ty
  return ty.getAppFn.isConstOf `Carbon.MachineRegs

/-- Evaluate a closed `Nat` expression to a concrete `Nat` when possible. -/
partial def evalNatConst? (e : Expr) : MetaM (Option Nat) := do
  let e ← whnf e
  if let some n := e.rawNatLit? then
    return some n
  match e.getAppFn, e.getAppArgs with
  | .const ``Nat.zero _, _ => return some 0
  | .const ``Nat.succ _, #[a] => return (← evalNatConst? a).map (· + 1)
  | .const ``OfNat.ofNat _, #[_, n, _] => evalNatConst? n
  | .const ``HAdd.hAdd _, #[_, _, _, _, a, b] =>
    match (← evalNatConst? a), (← evalNatConst? b) with
    | some x, some y => return some (x + y)
    | _, _ => return none
  | .const ``HMul.hMul _, #[_, _, _, _, a, b] =>
    match (← evalNatConst? a), (← evalNatConst? b) with
    | some x, some y => return some (x * y)
    | _, _ => return none
  | .const ``HPow.hPow _, #[_, _, _, _, a, b] =>
    match (← evalNatConst? a), (← evalNatConst? b) with
    | some x, some y => return some (x ^ y)
    | _, _ => return none
  | _, _ => return none

/-- Evaluate a closed `String` expression to a concrete `String` when possible. -/
def evalStringConst? (e : Expr) : MetaM (Option String) := do
  let e ← whnf e
  match e with
  | .lit (.strVal s) => return some s
  | _ => return none

mutual

/-- Lower a Lean type expression to `RustTy`, registering any referenced user `structure`/`inductive`
    types into `CompileState.rustMod`. -/
partial def lowerType (ty : Expr) : CompileM RustTy := do
  if isGNameType ty then return .erased
  if ty.getAppFn.isConstOf `Carbon.Dfrac then return .erased
  if ty.getAppFn.isConstOf `Carbon.Qp then return .erased
  if ty.getAppFn.isConstOf `Carbon.VaGranularity then return .erased
  if ty.getAppFn.isConstOf `Carbon.ObjLink.LinkPlacement then return .ref .elfSymTab
  if ty.getAppFn.isConstOf `Carbon.MachineRegs then return .guestState
  if ty.getAppFn.isConstOf `Carbon.SimdRegs then return .simdRegs
  if ty.getAppFn.isConstOf `Arm64.PState then return .pstate
  if ty.getAppFn.isConstOf `Carbon.SepProp then return .result .unit .string

  let ty ← whnf ty
  if ty.isSort then return .erased
  if ← isProp ty then return .bool

  match ty.getAppFn, ty.getAppArgs with
  | .const ``Nat _, _ => return .u128
  | .const ``Int _, _ => return .i128
  | .const ``Bool _, _ => return .bool
  | .const ``String _, _ => return .string
  | .const ``Unit _, _ | .const ``PUnit _, _ => return .unit
  | .const ``UInt8 _, _ => return .u8
  | .const ``UInt16 _, _ => return .u16
  | .const ``UInt32 _, _ => return .u32
  | .const ``UInt64 _, _ | .const ``USize _, _ => return .u64
  | .const ``BitVec _, #[wExpr] =>
    match ← evalNatConst? wExpr with
    | some 8 => return .u8
    | some 16 => return .u16
    | some 32 => return .u32
    | some 64 => return .u64
    | _ => return .u128
  | .const ``Fin _, _ => return .u128
  | .const ``List _, #[elemTy] | .const ``Array _, #[elemTy] =>
    return .vec (← lowerType elemTy)
  | .const ``Option _, #[elemTy] =>
    return .option (← lowerType elemTy)
  | .const ``Prod _, #[aTy, bTy] =>
    return .tuple [← lowerType aTy, ← lowerType bTy]
  | .const `Carbon.MachineRegs _, _ => return .guestState
  | .const `Carbon.SimdRegs _, _ => return .simdRegs
  | .const `Arm64.PState _, _ => return .pstate
  | .const `Carbon.ObjLink.LinkPlacement _, _ => return .ref .elfSymTab
  | .const `Carbon.SepProp _, _ => return .result .unit .string
  | .const `Carbon.Dfrac _, _ | .const `Carbon.Qp _, _ | .const `Carbon.VaGranularity _, _ =>
    return .erased
  | .const indName _, _ =>
    let env ← getEnv
    match env.find? indName with
    | some (.inductInfo indVal) =>
      ensureInductiveEmitted indName indVal
      return .named (toRustTypeName indName)
    | _ =>
      return .erased
  | .forallE _ _ body _, _ =>
    if body.isSort && body.sortLevel! == Level.zero then
      return .erased
    else
      -- Function-typed fields (e.g., `Nat → Option (List (BitVec 8))`) lower to `Vec<(u128, ...)>` or erased.
      return .erased
  | _, _ => return .erased

/-- Ensure a Lean `structure` or `inductive` type has a matching Rust `struct`/`enum` in `rustMod`. -/
partial def ensureInductiveEmitted (indName : Name) (indVal : InductiveVal) : CompileM Unit := do
  if (← get).emittedTypes.contains indName then return
  modify fun st => { st with emittedTypes := st.emittedTypes.insert indName }
  let env ← getEnv
  let rustName := toRustTypeName indName
  if isStructure env indName then
    let fieldNames := getStructureFields env indName
    let ctorName := indVal.ctors.head!
    let some (.ctorInfo ctorVal) := env.find? ctorName | return
    let fields ← forallTelescopeReducing ctorVal.type fun xs _ => do
      let fieldVars := xs[ctorVal.numParams:]
      let mut out : Array RustField := #[]
      for i in [:fieldVars.size] do
        let fvar := fieldVars[i]!
        let fty ← inferType fvar
        if ← isProp fty then continue
        let fname :=
          if h : i < fieldNames.size then safeRustIdent fieldNames[i].getString!
          else s!"f{i}"
        let rty ← lowerType fty
        if rty != .erased then
          out := out.push { name := fname, ty := rty }
      return out
    modify fun st =>
      { st with
        rustMod := { st.rustMod with
          structs := st.rustMod.structs.push {
            name := rustName
            doc := some s!"Lowered from Lean structure `{indName}`."
            fields
          } } }
  else
    let mut variants : Array RustVariant := #[]
    for ctorName in indVal.ctors do
      let some (.ctorInfo ctorVal) := env.find? ctorName | continue
      let vName := toRustTypeName ctorName
      let vFields ← forallTelescopeReducing ctorVal.type fun xs _ => do
        let fieldVars := xs[ctorVal.numParams:]
        let mut out : Array RustField := #[]
        for i in [:fieldVars.size] do
          let fvar := fieldVars[i]!
          let fty ← inferType fvar
          if ← isProp fty then continue
          let ldecl ← fvar.fvarId!.getDecl
          let fname := safeRustIdent ldecl.userName.getString!
          let fname := if fname.isEmpty || fname == "anon" then s!"f{i}" else fname
          let rty ← lowerType fty
          if rty != .erased then
            out := out.push { name := fname, ty := rty }
        return out
      variants := variants.push { name := vName, fields := vFields }
    modify fun st =>
      { st with
        rustMod := { st.rustMod with
          enums := st.rustMod.enums.push {
            name := rustName
            doc := some s!"Lowered from Lean inductive `{indName}`."
            variants
          } } }

end

end Carbon.Fulminate
