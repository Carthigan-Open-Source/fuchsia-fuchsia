/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import tools.fidl.fidlgen_curry.codegen.doc.Doc
import tools.fidl.fidlgen_curry.codegen.lean.Ast

/-!
# Lean 4 Pretty-Printer (`FidlgenCurry.Codegen.Lean.Print`)

Renders `LeanFile`, `LeanDecl`, `LeanBinder`, and `LeanTerm` through the
Wadler-Lindig `Doc` engine with idiomatic 2-space indentation, clean wrapping for
lists/arrays/records/binders, and single-line or multi-line tactic blocks.
-/

namespace FidlgenCurry.Codegen.Lean.Print

open FidlgenCurry.Codegen
open FidlgenCurry.Codegen.Doc
open FidlgenCurry.Codegen.Lean

private def hexString (n : Nat) : String :=
  "0x" ++ String.ofList (Nat.toDigits 16 n)

/-- Whether `t` can appear directly as a function-application argument without parentheses. -/
private def isAtomicTerm : LeanTerm → Bool
  | .ident _ | .nat _ | .hex _ | .bv _ _ | .bool _ | .str _ | .hole
  | .list _ | .array _ | .tuple _ | .structLit _ | .proj _ _ | .paren _ => true
  | _ => false

/-- Operator associativity for parenthesization of binary Lean operators. -/
inductive OpAssoc where
  | left
  | right
  | nonAssoc
  deriving BEq, DecidableEq, Repr

/-- Precedence and associativity metadata for an infix Lean operator. -/
structure OpSpec where
  prec : Nat
  assoc : OpAssoc
  deriving BEq, DecidableEq, Repr

/-- Default architecture-neutral operator table covering standard Lean 4 core operators.
    Callers emitting domain-specific notations can override or extend this table via `opTable`. -/
def defaultOpSpec (op : String) : OpSpec :=
  match op with
  | "↔" => { prec := 20, assoc := .nonAssoc }
  | "∨" => { prec := 30, assoc := .right }
  | "∧" => { prec := 35, assoc := .right }
  | "∗" => { prec := 40, assoc := .right }
  | "=" | "≠" | "==" | "!=" | "<" | "≤" | ">" | "≥" => { prec := 50, assoc := .nonAssoc }
  | "++" => { prec := 65, assoc := .left }
  | "+" | "-" => { prec := 65, assoc := .left }
  | "*" | "/" | "%" => { prec := 70, assoc := .left }
  | _ => { prec := 50, assoc := .nonAssoc }

/-- Escape embedded Lean block-comment close/open delimiters so arbitrary FIDL doc strings
    can never prematurely terminate or nest Lean block/doc comments. -/
private def sanitizeCommentLine (s : String) : String :=
  let s1 := String.intercalate "- /" (s.splitOn "-/")
  String.intercalate "/ -" (s1.splitOn "/-")

private def expandCommentLines (lines : List String) : List String :=
  (lines.flatMap (fun s => s.splitOn "\n")).map sanitizeCommentLine

/-- Format a Lean doc comment, splitting embedded newlines and escaping block-comment delimiters. -/
private def docDocComment (lines : List String) : Option Doc :=
  match expandCommentLines lines with
  | [] => none
  | [single] => some (.text s!"/-- {single} -/")
  | first :: rest =>
    let restDocs := rest.map (fun l => if l.isEmpty then .empty else .text ("    " ++ l))
    some (vsep ([.text ("/-- " ++ first)] ++ restDocs ++ [.text "    -/"]))

private def docAttrs (attrs : List String) : List Doc :=
  if attrs.isEmpty then []
  else [.text s!"@[{String.intercalate ", " attrs}]"]

private def attachLeanHeaders (docLines : List String) (attrs : List String) (body : Doc) : Doc :=
  let hdrs : List Doc :=
    (match docDocComment docLines with | some d => [d] | none => []) ++
    docAttrs attrs
  if hdrs.isEmpty then body else vsep hdrs ++ .hardline ++ body

private def wrapPrec (outer inner : Nat) (d : Doc) : Doc :=
  if inner < outer then parens d else d

/-! ### Terms & Binders -/

mutual

def docTerm (opTable : String → OpSpec) (prec : Nat) (t : LeanTerm) : Doc :=
  match t with
  | .ident name => .text name
  | .nat n => .text (toString n)
  | .hex n => .text (hexString n)
  | .bv w v => .text s!"{hexString v}#{w}"
  | .bool true => .text "true"
  | .bool false => .text "false"
  | .str s => .text s.quote
  | .hole => .text "_"
  | .app fn args =>
    let fnDoc := docTerm opTable 90 fn
    let argDocs := docAppArgs opTable args
    if argDocs.isEmpty then fnDoc
    else
      wrapPrec prec 90 (
        .group (fnDoc ++ .nest 2 (.line ++ sepBy .line argDocs)))
  | .binOp op lhs rhs =>
    let spec := opTable op
    let p := spec.prec
    let (lPrec, rPrec) :=
      match spec.assoc with
      | .left => (p, p + 1)
      | .right => (p + 1, p)
      | .nonAssoc => (p + 1, p + 1)
    wrapPrec prec p (
      .group (docTerm opTable lPrec lhs ++ .text (" " ++ op) ++
        .nest 2 (.line ++ docTerm opTable rPrec rhs)))
  | .unOp op arg =>
    let argDoc :=
      if isAtomicTerm arg then docTerm opTable 100 arg else parens (docTerm opTable 0 arg)
    wrapPrec prec 85 (.text op ++ argDoc)
  | .arrow dom cod =>
    wrapPrec prec 25 (
      .group (docTerm opTable 26 dom ++ .text " →" ++ .nest 2 (.line ++ docTerm opTable 25 cod)))
  | .forall_ binders body =>
    let bDoc := sepBy .line (docBinders opTable binders)
    wrapPrec prec 10 (
      .group (.text "∀ " ++ bDoc ++ .text "," ++ .nest 2 (.line ++ docTerm opTable 0 body)))
  | .exists_ binders body =>
    let bDoc := sepBy .line (docBinders opTable binders)
    wrapPrec prec 10 (
      .group (.text "∃ " ++ bDoc ++ .text "," ++ .nest 2 (.line ++ docTerm opTable 0 body)))
  | .fun_ binders body =>
    let bDoc := sepBy space (docBinders opTable binders)
    wrapPrec prec 10 (
      .group (.text "fun " ++ bDoc ++ .text " =>" ++ .nest 2 (.line ++ docTerm opTable 0 body)))
  | .let_ name tyOpt val body =>
    let tyDoc := match tyOpt with
      | none => .empty
      | some ty => .text " : " ++ docTerm opTable 0 ty
    wrapPrec prec 5 (
      .text ("let " ++ name) ++ tyDoc ++ .text " := " ++ docTerm opTable 0 val ++ .hardline ++
      docTerm opTable 0 body)
  | .if_ cond thenBr elseBr =>
    wrapPrec prec 10 (
      .group (
        .text "if " ++ docTerm opTable 0 cond ++ .text " then" ++
        .nest 2 (.line ++ docTerm opTable 0 thenBr) ++ .line ++
        .text "else" ++ .nest 2 (.line ++ docTerm opTable 0 elseBr)))
  | .match_ scr alts =>
    wrapPrec prec 5 (
      .text "match " ++ docTerm opTable 0 scr ++ .text " with" ++
      .hardline ++ vsep (docMatchAlts opTable alts))
  | .list elems =>
    encloseSep lbracket rbracket (docTerms opTable elems) 2 false
  | .array elems =>
    encloseSep (.text "#[") rbracket (docTerms opTable elems) 2 false
  | .tuple elems =>
    match docTerms opTable elems with
    | [] => .text "()"
    | [d] => parens d
    | ds => encloseSep lparen rparen ds 2 false
  | .structLit fields =>
    let fDocs := docStructFieldVals opTable fields
    if fDocs.isEmpty then .text "{}"
    else
      .group (
        lbrace ++ .nest 2 (.line ++ sepBy (comma ++ .line) fDocs) ++ .line ++ rbrace)
  | .proj base field =>
    let baseDoc :=
      if isAtomicTerm base then docTerm opTable 100 base else parens (docTerm opTable 0 base)
    baseDoc ++ .text ("." ++ field)
  | .byTactic lines =>
    match lines with
    | [] => .text "by exact trivial"
    | [single] => .text ("by " ++ single)
    | many => .text "by" ++ .nest 2 (.hardline ++ vsep (many.map Doc.text))
  | .paren inner => parens (docTerm opTable 0 inner)
  | .raw txt => .text txt

private def docAppArgs (opTable : String → OpSpec) : List LeanTerm → List Doc
  | [] => []
  | a :: as_ =>
    let d := if isAtomicTerm a then docTerm opTable 100 a else parens (docTerm opTable 0 a)
    d :: docAppArgs opTable as_

private def docTerms (opTable : String → OpSpec) : List LeanTerm → List Doc
  | [] => []
  | t :: ts => docTerm opTable 0 t :: docTerms opTable ts

private def docStructFieldVals (opTable : String → OpSpec) : List (String × LeanTerm) → List Doc
  | [] => []
  | (k, v) :: rest =>
    (.group (.text (k ++ " :=") ++ .nest 2 (.line ++ docTerm opTable 0 v))) ::
      docStructFieldVals opTable rest

private def docMatchAlts (opTable : String → OpSpec) : List LeanMatchAlt → List Doc
  | [] => []
  | .mk pat body :: rest =>
    let altDoc := .group (.text ("| " ++ pat ++ " =>") ++ .nest 2 (.line ++ docTerm opTable 0 body))
    altDoc :: docMatchAlts opTable rest

def docBinder (opTable : String → OpSpec) (b : LeanBinder) : Doc :=
  match b with
  | .mk names tyOpt kind =>
    let namesDoc := .text (String.intercalate " " names)
    let inner := match tyOpt with
      | none => namesDoc
      | some ty =>
        if names.isEmpty then docTerm opTable 0 ty
        else namesDoc ++ .text " : " ++ docTerm opTable 0 ty
    match kind with
    | .explicit =>
      match tyOpt with
      | none => namesDoc
      | some _ => parens inner
    | .implicit => braces inner
    | .strictImplicit => enclose (.text "⦃") (.text "⦄") inner
    | .inst => brackets inner

private def docBinders (opTable : String → OpSpec) : List LeanBinder → List Doc
  | [] => []
  | b :: bs => docBinder opTable b :: docBinders opTable bs

end

/-! ### Declarations & Files -/

private def docBinderList (opTable : String → OpSpec) (bs : List LeanBinder) : Doc :=
  if bs.isEmpty then .empty
  else space ++ .group (sepBy .line (docBinders opTable bs))

private def docStructField (opTable : String → OpSpec) (f : LeanStructField) : Doc :=
  let defDoc := match f.defaultVal with
    | none => .empty
    | some v => .text " := " ++ docTerm opTable 0 v
  let body := .text (f.name ++ " : ") ++ docTerm opTable 0 f.ty ++ defDoc
  attachLeanHeaders f.doc [] body

private def docIndCtor (opTable : String → OpSpec) (c : LeanIndCtor) : Doc :=
  let tyDoc := match c.retTy with
    | none => .empty
    | some t => .text " : " ++ docTerm opTable 0 t
  let body := .text ("| " ++ c.name) ++ docBinderList opTable c.binders ++ tyDoc
  attachLeanHeaders c.doc [] body

private def docDeriving (ds : List String) : Doc :=
  if ds.isEmpty then .empty
  else .nest 2 (.hardline ++ .text ("deriving " ++ String.intercalate ", " ds))

mutual

def docDecl (opTable : String → OpSpec) (d : LeanDecl) : Doc :=
  match d with
  | .sectionDoc heading => .text s!"/-! {sanitizeCommentLine heading} -/"
  | .open_ nss only =>
    let nsDoc := .text (String.intercalate " " nss)
    let onlyDoc :=
      if only.isEmpty then .empty
      else space ++ parens (.text (String.intercalate " " only))
    .text "open " ++ nsDoc ++ onlyDoc
  | .setOption optName optVal =>
    .text s!"set_option {optName} {optVal}"
  | .def_ doc attrs isPriv kind name binders tyOpt body =>
    let kw := (if isPriv then "private " else "") ++
      match kind with | .def_ => "def " | .abbrev_ => "abbrev "
    let tyDoc := match tyOpt with
      | none => .empty
      | some ty => .text " : " ++ docTerm opTable 0 ty
    let sig := .group (.text (kw ++ name) ++
      .nest 4 (docBinderList opTable binders ++ tyDoc ++ .text " :="))
    let full :=
      match body with
      | .byTactic (_ :: _ :: _) => sig ++ space ++ docTerm opTable 0 body
      | _ => .group (sig ++ .nest 2 (.line ++ docTerm opTable 0 body))
    attachLeanHeaders doc attrs full
  | .theorem_ doc attrs isPriv name binders ty proof =>
    let kw := if isPriv then "private theorem " else "theorem "
    let sig := .group (.text (kw ++ name) ++ .nest 4 (docBinderList opTable binders ++ .text " :"))
    let full :=
      match proof with
      | .byTactic (_ :: _ :: _) =>
        .group (sig ++ .nest 4 (.line ++ docTerm opTable 0 ty ++ .text " :=")) ++
        space ++ docTerm opTable 0 proof
      | _ =>
        .group (sig ++ .nest 4 (.line ++ docTerm opTable 0 ty ++ .text " :=") ++
          .nest 2 (.line ++ docTerm opTable 0 proof))
    attachLeanHeaders doc attrs full
  | .structure_ doc attrs name binders tyOpt fields deriv =>
    let tyDoc := match tyOpt with
      | none => .empty
      | some ty => .text " : " ++ docTerm opTable 0 ty
    let hdr := .text ("structure " ++ name) ++ docBinderList opTable binders ++ tyDoc ++ .text " where"
    let fieldsDoc :=
      if fields.isEmpty then .empty
      else .nest 2 (.hardline ++ vsep (fields.map (docStructField opTable)))
    attachLeanHeaders doc attrs (hdr ++ fieldsDoc ++ docDeriving deriv)
  | .inductive_ doc attrs name binders tyOpt ctors deriv =>
    let tyDoc := match tyOpt with
      | none => .empty
      | some ty => .text " : " ++ docTerm opTable 0 ty
    let hdr := .text ("inductive " ++ name) ++ docBinderList opTable binders ++ tyDoc ++ .text " where"
    let ctorsDoc :=
      if ctors.isEmpty then .empty
      else .nest 2 (.hardline ++ vsep (ctors.map (docIndCtor opTable)))
    attachLeanHeaders doc attrs (hdr ++ ctorsDoc ++ docDeriving deriv)
  | .namespace_ name innerDecls =>
    let body := blankSep (docDecls opTable innerDecls)
    if innerDecls.isEmpty then
      .text s!"namespace {name}" ++ .hardline ++ .text s!"end {name}"
    else
      .text s!"namespace {name}" ++ .hardline ++ .hardline ++
      body ++ .hardline ++ .hardline ++
      .text s!"end {name}"

private def docDecls (opTable : String → OpSpec) : List LeanDecl → List Doc
  | [] => []
  | d :: ds => docDecl opTable d :: docDecls opTable ds

end

/-- Build a pretty-printable `Doc` for a complete `LeanFile`. -/
def docFile (f : LeanFile) (opTable : String → OpSpec := defaultOpSpec) : Doc :=
  let headerLines := expandCommentLines f.headerComment
  let headerBlock : Doc :=
    if headerLines.isEmpty then .empty
    else
      vsep ([.text "/-"] ++ headerLines.map Doc.text ++ [.text "-/"])
  let importsBlock : Doc :=
    if f.imports.isEmpty then .empty
    else vsep (f.imports.map (fun imp => .text s!"import {imp.moduleName}"))
  let preamble : Doc :=
    match headerBlock, importsBlock with
    | .empty, .empty => .empty
    | h, .empty => h
    | .empty, i => i
    | h, i => h ++ .hardline ++ i
  let bodySections : List Doc :=
    match f.namespaceName with
    | none => docDecls opTable f.decls
    | some ns =>
      [.text s!"namespace {ns}"] ++ docDecls opTable f.decls ++ [.text s!"end {ns}"]
  blankSep ([preamble] ++ bodySections)

/-- Render a `LeanFile` to clean Lean 4 source (with trailing newline). -/
def renderFile (f : LeanFile) (width : Nat := 100)
    (opTable : String → OpSpec := defaultOpSpec) : String :=
  let s := Doc.render (docFile f opTable) width
  if s.isEmpty then "" else s ++ "\n"

/-- Render a standalone `LeanDecl` for diagnostics and tests. -/
def renderDecl (d : LeanDecl) (width : Nat := 100)
    (opTable : String → OpSpec := defaultOpSpec) : String :=
  Doc.render (docDecl opTable d) width

end FidlgenCurry.Codegen.Lean.Print
