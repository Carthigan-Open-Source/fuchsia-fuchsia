/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-!
# Structured Lean 4 AST (`FidlgenCurry.Codegen.Lean`)

Architecture-neutral Lean 4 syntax tree for emitting:
* Declarative `role = "spec"` contract modules (tactic-free).
* Coding-table definitions (`CodingTable` / `CodingBlob`) and `by decide` denotation theorems.
* Schema / decoder `inductive`, `structure`, and `def` modules.
* Proof theorems (`theorem ... := by ...`).
-/

namespace FidlgenCurry.Codegen.Lean

/-- Lean 4 reserved keywords and parser tokens requiring guillemet escaping (`«...»`). -/
def leanKeywords : List String :=
  [ "BitVec", "Bool", "Byte", "Detail", "Except", "List", "Nat", "Option", "Prop",
    "Sort", "Type", "Unit", "abbrev", "at", "attribute", "axiom", "begin",
    "builtin_initialize", "by", "calc", "catch", "class", "coinductive",
    "declare_syntax_cat", "decreasing_by", "def", "deriving", "do", "elab",
    "elab_rules", "else", "end", "example", "export", "extending", "extends",
    "false", "finally", "for", "from", "fun", "have", "hide", "hiding", "if",
    "import", "in", "include", "inductive", "infix", "infixl", "infixr",
    "initialize", "instance", "let", "let_fun", "let_rec", "local", "macro",
    "macro_rules", "match", "meta", "mk", "mut", "mutual", "namespace", "nofun",
    "nomatch", "noncomputable", "notation", "omit", "opaque", "open", "partial",
    "postfix", "prefix", "private", "protected", "protocols", "rec",
    "register_simp_attr", "renaming", "repeat", "return", "scoped", "section",
    "set_option", "show", "structure", "suffices", "syntax", "termination_by",
    "then", "theorem", "true", "try", "types", "unless", "unsafe", "universe",
    "universes", "variable", "variables", "where", "with" ]

/-- Sanitize an arbitrary name into a legal Lean 4 identifier component. -/
def sanitizeIdent (s : String) : String :=
  let cleaned := String.ofList (s.toList.map (fun c => if c.isAlphanum || c == '_' then c else '_'))
  let startsOk := match cleaned.toList.head? with
    | some c => c.isAlpha || c == '_'
    | none => false
  if cleaned.isEmpty || cleaned == "_" then "«_»"
  else if !startsOk || leanKeywords.contains cleaned then "«" ++ cleaned ++ "»"
  else cleaned

/-- Lean `import` statement. -/
structure LeanImport where
  moduleName : String
  deriving BEq, DecidableEq, Repr, Inhabited

/-- Binder bracket style. -/
inductive BinderKind where
  | explicit
  | implicit
  | strictImplicit
  | inst
  deriving BEq, DecidableEq, Repr, Inhabited

/-- Definition modifier kind. -/
inductive DefKind where
  | def_
  | abbrev_
  deriving BEq, DecidableEq, Repr, Inhabited

mutual

/-- Lean 4 term expression. -/
inductive LeanTerm where
  | ident (name : String)
  | nat (n : Nat)
  | hex (n : Nat)
  | bv (width : Nat) (val : Nat)
  | bool (b : Bool)
  | str (s : String)
  | hole
  | app (fn : LeanTerm) (args : List LeanTerm)
  | binOp (op : String) (lhs rhs : LeanTerm)
  | unOp (op : String) (arg : LeanTerm)
  | arrow (dom cod : LeanTerm)
  | forall_ (binders : List LeanBinder) (body : LeanTerm)
  | exists_ (binders : List LeanBinder) (body : LeanTerm)
  | fun_ (binders : List LeanBinder) (body : LeanTerm)
  | let_ (name : String) (ty : Option LeanTerm) (val body : LeanTerm)
  | if_ (cond thenBr elseBr : LeanTerm)
  | match_ (scrutinee : LeanTerm) (alts : List LeanMatchAlt)
  | list (elems : List LeanTerm)
  | array (elems : List LeanTerm)
  | tuple (elems : List LeanTerm)
  | structLit (fields : List (String × LeanTerm))
  | proj (base : LeanTerm) (field : String)
  | byTactic (lines : List String)
  | paren (inner : LeanTerm)
  | raw (text : String)
  deriving BEq, Repr

/-- Typed or untyped Lean binder `(x y : T)`, `{x : T}`, `⦃x : T⦄`, or `[Inst T]`. -/
inductive LeanBinder where
  | mk (names : List String) (ty : Option LeanTerm) (kind : BinderKind)
  deriving BEq, Repr

/-- Alternative branch `| pat => body` in a Lean `match` term. -/
inductive LeanMatchAlt where
  | mk (pat : String) (body : LeanTerm)
  deriving BEq, Repr

end

instance : Inhabited LeanTerm := ⟨.hole⟩

namespace LeanBinder

def explicit (name : String) (ty : LeanTerm) : LeanBinder :=
  .mk [name] (some ty) .explicit

def explicitMany (names : List String) (ty : LeanTerm) : LeanBinder :=
  .mk names (some ty) .explicit

def implicit (name : String) (ty : LeanTerm) : LeanBinder :=
  .mk [name] (some ty) .implicit

def implicitMany (names : List String) (ty : LeanTerm) : LeanBinder :=
  .mk names (some ty) .implicit

def untyped (name : String) : LeanBinder :=
  .mk [name] none .explicit

def inst (ty : LeanTerm) (name : Option String := none) : LeanBinder :=
  .mk (match name with | some n => [n] | none => []) (some ty) .inst

end LeanBinder

namespace LeanTerm

def prop : LeanTerm := .ident "Prop"
def type : LeanTerm := .ident "Type"

/-- Chain right-associative arrows `a → b → ... → ret`. -/
def arrows (args : List LeanTerm) (ret : LeanTerm) : LeanTerm :=
  args.foldr LeanTerm.arrow ret

/-- Conjunction of a non-empty list of propositions (defaults to `True` on `[]`). -/
def andAll : List LeanTerm → LeanTerm
  | [] => .ident "True"
  | [p] => p
  | p :: ps => .binOp "∧" p (andAll ps)

/-- Separating conjunction (`∗`) chain (defaults to `emp` on `[]`). -/
def sepAll (empIdent : String := "emp") : List LeanTerm → LeanTerm
  | [] => .ident empIdent
  | [p] => p
  | p :: ps => .binOp "∗" p (sepAll empIdent ps)

def eq (lhs rhs : LeanTerm) : LeanTerm := .binOp "=" lhs rhs

def byDecide : LeanTerm := .byTactic ["decide"]

end LeanTerm

/-- Field of a Lean `structure` declaration. -/
structure LeanStructField where
  doc : List String := []
  name : String
  ty : LeanTerm
  defaultVal : Option LeanTerm := none
  deriving BEq, Repr

/-- Constructor of a Lean `inductive` declaration. -/
structure LeanIndCtor where
  doc : List String := []
  name : String
  binders : List LeanBinder := []
  retTy : Option LeanTerm := none
  deriving BEq, Repr

/-- Top-level or namespace-scoped Lean 4 declaration. -/
inductive LeanDecl where
  | sectionDoc (heading : String)
  | open_ (namespaces : List String) (only : List String)
  | setOption (name : String) (val : String)
  | def_ (doc : List String) (attrs : List String) (isPrivate : Bool) (kind : DefKind)
      (name : String) (binders : List LeanBinder) (ty : Option LeanTerm) (body : LeanTerm)
  | theorem_ (doc : List String) (attrs : List String) (isPrivate : Bool)
      (name : String) (binders : List LeanBinder) (ty : LeanTerm) (proof : LeanTerm)
  | structure_ (doc : List String) (attrs : List String) (name : String)
      (binders : List LeanBinder) (ty : Option LeanTerm)
      (fields : List LeanStructField) (deriving_ : List String)
  | inductive_ (doc : List String) (attrs : List String) (name : String)
      (binders : List LeanBinder) (ty : Option LeanTerm)
      (ctors : List LeanIndCtor) (deriving_ : List String)
  | namespace_ (name : String) (decls : List LeanDecl)
  deriving BEq, Repr

namespace LeanDecl

def mkOpen (namespaces : List String) (only : List String := []) : LeanDecl :=
  .open_ namespaces only

def mkOpenScoped (namespaces : List String) : LeanDecl :=
  .open_ ("scoped" :: namespaces) []

def mkDef (name : String) (body : LeanTerm)
    (doc : List String := []) (attrs : List String := []) (isPrivate : Bool := false)
    (kind : DefKind := .def_) (binders : List LeanBinder := [])
    (ty : Option LeanTerm := none) : LeanDecl :=
  .def_ doc attrs isPrivate kind name binders ty body

def mkTheorem (name : String) (ty proof : LeanTerm)
    (doc : List String := []) (attrs : List String := []) (isPrivate : Bool := false)
    (binders : List LeanBinder := []) : LeanDecl :=
  .theorem_ doc attrs isPrivate name binders ty proof

def mkStructure (name : String) (fields : List LeanStructField)
    (doc : List String := []) (attrs : List String := [])
    (binders : List LeanBinder := []) (ty : Option LeanTerm := none)
    (deriving_ : List String := []) : LeanDecl :=
  .structure_ doc attrs name binders ty fields deriving_

def mkInductive (name : String) (ctors : List LeanIndCtor)
    (doc : List String := []) (attrs : List String := [])
    (binders : List LeanBinder := []) (ty : Option LeanTerm := none)
    (deriving_ : List String := []) : LeanDecl :=
  .inductive_ doc attrs name binders ty ctors deriving_

end LeanDecl

/-- Complete Lean 4 source file. -/
structure LeanFile where
  headerComment : List String := []
  imports : List LeanImport := []
  namespaceName : Option String := none
  decls : List LeanDecl := []
  deriving BEq, Repr, Inhabited

/-- Collect fully-qualified public declaration names from `decls` under namespace prefix `pfx`. -/
def collectLeanDeclSymbols (pfx : String) : List LeanDecl → List String
  | [] => []
  | d :: ds =>
    let qual (n : String) := if pfx.isEmpty then n else s!"{pfx}.{n}"
    let cur := match d with
      | .def_ _ _ isPriv _ name _ _ _ => if isPriv then [] else [qual name]
      | .theorem_ _ _ isPriv name _ _ _ => if isPriv then [] else [qual name]
      | .structure_ _ _ name _ _ _ _ => [qual name]
      | .inductive_ _ _ name _ _ _ _ => [qual name]
      | .namespace_ name inner => collectLeanDeclSymbols (qual name) inner
      | .sectionDoc _ | .open_ .. | .setOption .. => []
    cur ++ collectLeanDeclSymbols pfx ds

/-- Collect all fully-qualified public declaration names exported by a `LeanFile`. -/
def LeanFile.exportedSymbols (file : LeanFile) : List String :=
  collectLeanDeclSymbols (file.namespaceName.getD "") file.decls

theorem sanitizeIdent_keyword_def : sanitizeIdent "def" = "«def»" := by decide
theorem sanitizeIdent_empty : sanitizeIdent "" = "«_»" := by decide
theorem sanitizeIdent_underscore : sanitizeIdent "_" = "«_»" := by decide

end FidlgenCurry.Codegen.Lean
