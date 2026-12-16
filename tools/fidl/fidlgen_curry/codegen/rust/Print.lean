-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import tools.fidl.fidlgen_curry.codegen.doc.Doc
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports

/-!
# Idiomatic Rust Pretty-Printer (`Print`)

Renders `RustModule`, `RustItem`, `RustFn`, `RustTy`, `RustExpr`, `RustStmt`, and
`RustPat` through the Wadler-Lindig `Doc` engine (`Doc.render`), automatically
deriving grouped `use` imports via `Imports.deriveImportPlan` and shortening
imported `RustPath`s while keeping colliding/non-imported paths qualified.
-/

namespace FidlgenCurry.Codegen.Rust.Print

open FidlgenCurry.Codegen
open FidlgenCurry.Codegen.Doc
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Imports

/-! ### Lexical & Punctuation Helpers -/

private def hexByte2 (b : Nat) : String :=
  let digits := Nat.toDigits 16 b
  match digits with
  | [] => "00"
  | [c] => String.ofList ['0', c]
  | cs => String.ofList cs

private def rustEscapeStr (s : String) : String :=
  let escChar : Char → String
    | '\\' => "\\\\"
    | '"' => "\\\""
    | '\n' => "\\n"
    | '\r' => "\\r"
    | '\t' => "\\t"
    | c =>
      let n := c.toNat
      if n == 0 then "\\0"
      else if n < 0x20 then "\\x" ++ hexByte2 n
      else String.singleton c
  "\"" ++ String.join (s.toList.map escChar) ++ "\""

private def rustEscapeByteStr (s : String) : String :=
  let escByte (b : UInt8) : String :=
    let n := b.toNat
    if n == 0x5c then "\\\\"
    else if n == 0x22 then "\\\""
    else if n == 0x0a then "\\n"
    else if n == 0x0d then "\\r"
    else if n == 0x09 then "\\t"
    else if n == 0x00 then "\\0"
    else if n >= 0x20 && n <= 0x7e then String.singleton (Char.ofNat n)
    else "\\x" ++ hexByte2 n
  "b\"" ++ String.join (s.toUTF8.toList.map escByte) ++ "\""

private def hexString (n : Nat) : String :=
  "0x" ++ String.ofList (Nat.toDigits 16 n)

def docVis : RustVis → Doc
  | .priv => .empty
  | .pub => .text "pub "
  | .pubCrate => .text "pub(crate) "
  | .pubSuper => .text "pub(super) "

def docAttr (a : RustAttr) : Doc :=
  if a.inner then .text s!"#![{a.body}]" else .text s!"#[{a.body}]"

private def docPrefixHeaders (docLines : List String) (attrs : List RustAttr) : List Doc :=
  commentLines "///" docLines ++ attrs.map docAttr

private def attachHeaders (docLines : List String) (attrs : List RustAttr) (body : Doc) : Doc :=
  let hdrs := docPrefixHeaders docLines attrs
  if hdrs.isEmpty then body else vsep hdrs ++ .hardline ++ body

def docPath (plan : ImportPlan) (p : RustPath) : Doc :=
  let segs :=
    if p.modulePath.isEmpty || plan.isImported p then
      p.item :: p.tail
    else
      p.modulePath ++ [p.item] ++ p.tail
  .text (String.intercalate "::" segs)

def docLit : RustLit → Doc
  | .int n none => .text (toString n)
  | .int n (some suf) => .text (toString n ++ suf)
  | .hex n none => .text (hexString n)
  | .hex n (some suf) => .text (hexString n ++ suf)
  | .signedInt n none => .text (toString n)
  | .signedInt n (some suf) => .text (toString n ++ suf)
  | .bool true => .text "true"
  | .bool false => .text "false"
  | .str s => .text (rustEscapeStr s)
  | .byteStr s => .text (rustEscapeByteStr s)
  | .raw t => .text t

def docBinOp : RustBinOp → String
  | .add => "+" | .sub => "-" | .mul => "*" | .div => "/" | .rem => "%"
  | .bitAnd => "&" | .bitOr => "|" | .bitXor => "^" | .shl => "<<" | .shr => ">>"
  | .eq => "==" | .ne => "!=" | .lt => "<" | .le => "<=" | .gt => ">" | .ge => ">="
  | .and => "&&" | .or => "||"

private def binOpPrec : RustBinOp → Nat
  | .or => 2
  | .and => 3
  | .eq | .ne | .lt | .le | .gt | .ge => 4
  | .bitOr => 5
  | .bitXor => 6
  | .bitAnd => 7
  | .shl | .shr => 8
  | .add | .sub => 9
  | .mul | .div | .rem => 10

private def binOpIsComparison : RustBinOp → Bool
  | .eq | .ne | .lt | .le | .gt | .ge => true
  | _ => false

def docUnOp : RustUnOp → Doc
  | .not => .text "!"
  | .neg => .text "-"
  | .deref => .text "*"
  | .ref => .text "&"
  | .refMut => .text "&mut "

def docAssignOp : RustAssignOp → String
  | .assign => "="
  | .addAssign => "+="
  | .subAssign => "-="
  | .bitOrAssign => "|="
  | .bitAndAssign => "&="

/-! ### Types & Generics -/

mutual

def docTy (plan : ImportPlan) (t : RustTy) : Doc :=
  match t with
  | .unit => .text "()"
  | .never => .text "!"
  | .infer => .text "_"
  | .prim name => .text name
  | .path p args =>
    if args.isEmpty then docPath plan p
    else docPath plan p ++ angles (sepBy (comma ++ space) (docGenericArgs plan args))
  | .ref lt mutable inner =>
    let ltDoc := match lt with
      | some l => .text s!"'{l} "
      | none => .empty
    let mutDoc := if mutable then .text "mut " else .empty
    .text "&" ++ ltDoc ++ mutDoc ++ docTy plan inner
  | .ptr mutable inner =>
    .text (if mutable then "*mut " else "*const ") ++ docTy plan inner
  | .slice elem => brackets (docTy plan elem)
  | .array elem len => brackets (docTy plan elem ++ .text "; " ++ .text len)
  | .tuple elems =>
    match docTys plan elems with
    | [] => .text "()"
    | [d] => parens (d ++ comma)
    | ds => parens (sepBy (comma ++ space) ds)
  | .assoc base traitPath name =>
    match traitPath with
    | none => docTy plan base ++ .text "::" ++ .text name
    | some tp =>
      angles (docTy plan base ++ .text " as " ++ docPath plan tp) ++ .text "::" ++ .text name

private def docTys (plan : ImportPlan) : List RustTy → List Doc
  | [] => []
  | t :: ts => docTy plan t :: docTys plan ts

private def docGenericArg (plan : ImportPlan) (a : RustGenericArg) : Doc :=
  match a with
  | .lifetime lt => .text s!"'{lt}"
  | .ty t => docTy plan t
  | .constExpr e => .text e

private def docGenericArgs (plan : ImportPlan) : List RustGenericArg → List Doc
  | [] => []
  | a :: as_ => docGenericArg plan a :: docGenericArgs plan as_

end

private def docTurbofish (plan : ImportPlan) (args : List RustGenericArg) : Doc :=
  if args.isEmpty then .empty
  else .text "::" ++ angles (sepBy (comma ++ space) (docGenericArgs plan args))

private def docTraitBound (plan : ImportPlan) (b : RustTraitBound) : Doc :=
  if b.args.isEmpty then docPath plan b.path
  else docPath plan b.path ++ angles (sepBy (comma ++ space) (docGenericArgs plan b.args))

private def docGenericParam (plan : ImportPlan) : RustGenericParam → Doc
  | .lifetime lt => .text s!"'{lt}"
  | .type name bounds =>
    if bounds.isEmpty then .text name
    else .text name ++ .text ": " ++ sepBy (.text " + ") (bounds.map (docTraitBound plan))
  | .constParam name ty => .text s!"const {name}: " ++ docTy plan ty

private def docGenerics (plan : ImportPlan) (gs : List RustGenericParam) : Doc :=
  if gs.isEmpty then .empty
  else angles (sepBy (comma ++ space) (gs.map (docGenericParam plan)))

private def docWhereClause (plan : ImportPlan) (ws : List RustWherePred) : Doc :=
  if ws.isEmpty then .empty
  else
    let preds := ws.map (fun w =>
      docTy plan w.ty ++ .text ": " ++ sepBy (.text " + ") (w.bounds.map (docTraitBound plan)) ++ comma)
    .hardline ++ .text "where" ++ .nest 4 (.hardline ++ vsep preds)

/-! ### Patterns -/

mutual

def docPat (plan : ImportPlan) (pat : RustPat) : Doc :=
  match pat with
  | .wild => .text "_"
  | .ident name mutable =>
    if mutable then .text ("mut " ++ name) else .text name
  | .lit l => docLit l
  | .path p => docPath plan p
  | .tupleStruct p fs =>
    docPath plan p ++ parens (sepBy (comma ++ space) (docPats plan fs))
  | .structPat p fs hasRest =>
    let rendered := docPatFields plan fs ++ (if hasRest then [.text ".."] else [])
    if rendered.isEmpty then docPath plan p ++ .text " {}"
    else docPath plan p ++ .text " { " ++ sepBy (comma ++ space) rendered ++ .text " }"
  | .tuple ps =>
    match docPats plan ps with
    | [] => .text "()"
    | [d] => parens (d ++ comma)
    | ds => parens (sepBy (comma ++ space) ds)
  | .or ps =>
    sepBy (.text " | ") (docPats plan ps)

private def docPats (plan : ImportPlan) : List RustPat → List Doc
  | [] => []
  | x :: xs => docPat plan x :: docPats plan xs

private def docPatFields (plan : ImportPlan) : List (String × Option RustPat) → List Doc
  | [] => []
  | (k, none) :: xs => .text k :: docPatFields plan xs
  | (k, some v) :: xs => (.text (k ++ ": ") ++ docPat plan v) :: docPatFields plan xs

end

/-! ### Expressions, Statements & Blocks -/

private def wrapPrec (outer inner : Nat) (d : Doc) : Doc :=
  if inner < outer then parens d else d

private def isBlockLikeExpr : RustExpr → Bool
  | .block _ | .unsafeBlock _ | .constBlock _ | .if_ _ _ _ | .ifLet _ _ _ _ | .match_ _ _ => true
  | _ => false

private def isElseChainExpr : RustExpr → Bool
  | .if_ _ _ _ | .ifLet _ _ _ _ | .block _ => true
  | _ => false

/-- Whether `e` ends syntactically with an `as Type` cast (which must be parenthesized
    before `<`, `<=`, or `<<` so `rustc` does not parse `<` as generic arguments). -/
private def endsWithCast : RustExpr → Bool
  | .cast _ _ => true
  | .unary _ inner => endsWithCast inner
  | .binary _ _ rhs => endsWithCast rhs
  | _ => false

/-- Whether `e` contains an unenclosed struct literal at top level (which Rust forbids
    directly in `if` / `if let` / `match` / `while` / `for` head expressions without parens). -/
private def hasHeadStructLit : RustExpr → Bool
  | .structLit _ _ _ => true
  | .unary _ inner => hasHeadStructLit inner
  | .binary _ l r => hasHeadStructLit l || hasHeadStructLit r
  | .cast inner _ => hasHeadStructLit inner
  | .try_ inner => hasHeadStructLit inner
  | .field base _ => hasHeadStructLit base
  | .index base _ => hasHeadStructLit base
  | .call callee _ => hasHeadStructLit callee
  | .methodCall recv _ _ _ => hasHeadStructLit recv
  | .range lo hi _ =>
    (match lo with | some x => hasHeadStructLit x | none => false) ||
    (match hi with | some x => hasHeadStructLit x | none => false)
  | _ => false

mutual

def docExpr (plan : ImportPlan) (prec : Nat) (e : RustExpr) : Doc :=
  match e with
  | .lit (.signedInt val suf) =>
    let d := docLit (.signedInt val suf)
    if val < 0 then wrapPrec prec 12 d else d
  | .lit l => docLit l
  | .var name => .text name
  | .path p tf => docPath plan p ++ docTurbofish plan tf
  | .call callee args =>
    wrapPrec prec 13 (docExpr plan 13 callee ++ encloseSep lparen rparen (docExprs plan args))
  | .methodCall recv method tf args =>
    wrapPrec prec 13 (
      docExpr plan 13 recv ++ .text ("." ++ method) ++ docTurbofish plan tf ++
      encloseSep lparen rparen (docExprs plan args))
  | .field base name =>
    wrapPrec prec 13 (docExpr plan 13 base ++ .text ("." ++ name))
  | .index base idx =>
    wrapPrec prec 13 (docExpr plan 13 base ++ brackets (docExpr plan 0 idx))
  | .range lo hi inclusive =>
    let loDoc := match lo with | some x => docExpr plan 2 x | none => .empty
    let hiDoc := match hi with | some x => docExpr plan 2 x | none => .empty
    let dots := .text (if inclusive then "..=" else "..")
    wrapPrec prec 1 (loDoc ++ dots ++ hiDoc)
  | .unary op inner =>
    wrapPrec prec 12 (docUnOp op ++ docExpr plan 12 inner)
  | .binary op lhs rhs =>
    let p := binOpPrec op
    let lp := if binOpIsComparison op then p + 1 else p
    let rp := p + 1
    let needsCastParens :=
      (op == .lt || op == .le || op == .shl) && endsWithCast lhs
    let lhsDoc :=
      if needsCastParens then parens (docExpr plan 0 lhs)
      else docExpr plan lp lhs
    wrapPrec prec p (
      .group (lhsDoc ++ .text (" " ++ docBinOp op) ++
        .nest 4 (.line ++ docExpr plan rp rhs)))
  | .cast inner ty =>
    wrapPrec prec 11 (docExpr plan 11 inner ++ .text " as " ++ docTy plan ty)
  | .try_ inner =>
    wrapPrec prec 13 (docExpr plan 13 inner ++ .text "?")
  | .tuple elems =>
    match docExprs plan elems with
    | [] => .text "()"
    | [d] => parens (d ++ comma)
    | ds => encloseSep lparen rparen ds
  | .array elems =>
    encloseSep lbracket rbracket (docExprs plan elems)
  | .arrayRepeat val len =>
    brackets (docExpr plan 0 val ++ .text "; " ++ docExpr plan 0 len)
  | .structLit p fs rest =>
    let fieldDocs := docFieldInits plan fs ++
      match rest with | some r => [.text ".." ++ docExpr plan 0 r] | none => []
    if fieldDocs.isEmpty then docPath plan p ++ .text " {}"
    else
      docPath plan p ++ space ++
      .group (lbrace ++ .nest 4 (.line ++ sepBy (comma ++ .line) fieldDocs ++ trailingComma) ++
        .line ++ rbrace)
  | .block b => docBlock plan b
  | .unsafeBlock b => .text "unsafe " ++ docBlock plan b
  | .constBlock (.mk [] (some t)) =>
    .group (.text "const " ++ lbrace ++
      .nest 4 (.line ++ docExpr plan 0 t) ++ .line ++ rbrace)
  | .constBlock b => .text "const " ++ docBlock plan b
  | .if_ cond thenBr elseBr =>
    let condDoc :=
      if hasHeadStructLit cond then parens (docExpr plan 0 cond) else docExpr plan 0 cond
    let base := .text "if " ++ condDoc ++ space ++ docBlock plan thenBr
    match elseBr with
    | none => base
    | some el =>
      if isElseChainExpr el then base ++ .text " else " ++ docExpr plan 0 el
      else base ++ .text " else " ++ braceBlock [docExpr plan 0 el]
  | .ifLet pat scr thenBr elseBr =>
    let scrDoc :=
      if hasHeadStructLit scr then parens (docExpr plan 0 scr) else docExpr plan 0 scr
    let base := .text "if let " ++ docPat plan pat ++ .text " = " ++ scrDoc ++
      space ++ docBlock plan thenBr
    match elseBr with
    | none => base
    | some el =>
      if isElseChainExpr el then base ++ .text " else " ++ docExpr plan 0 el
      else base ++ .text " else " ++ braceBlock [docExpr plan 0 el]
  | .match_ scr arms =>
    let scrDoc :=
      if hasHeadStructLit scr then parens (docExpr plan 0 scr) else docExpr plan 0 scr
    .text "match " ++ scrDoc ++ space ++ braceBlock (docMatchArms plan arms)
  | .return_ val =>
    match val with
    | none => .text "return"
    | some v => wrapPrec prec 0 (.text "return " ++ docExpr plan 0 v)
  | .macroCall p args =>
    docPath plan p ++ .text "!" ++ encloseSep lparen rparen (docExprs plan args)

private def docExprs (plan : ImportPlan) : List RustExpr → List Doc
  | [] => []
  | e :: es => docExpr plan 0 e :: docExprs plan es

private def docFieldInits (plan : ImportPlan) : List (String × Option RustExpr) → List Doc
  | [] => []
  | (k, none) :: fs => .text k :: docFieldInits plan fs
  | (k, some e) :: fs => (.text (k ++ ": ") ++ docExpr plan 0 e) :: docFieldInits plan fs

private def docMatchArms (plan : ImportPlan) : List RustMatchArm → List Doc
  | [] => []
  | .mk pat guard body :: rest =>
    let gDoc := match guard with
      | none => .empty
      | some g => .text " if " ++ docExpr plan 0 g
    let armDoc :=
      if isBlockLikeExpr body then
        docPat plan pat ++ gDoc ++ .text " => " ++ docExpr plan 0 body
      else
        .group (docPat plan pat ++ gDoc ++ .text " =>" ++
          .nest 4 (.line ++ docExpr plan 0 body ++ comma))
    armDoc :: docMatchArms plan rest

def docStmt (plan : ImportPlan) (st : RustStmt) : Doc :=
  match st with
  | .let_ pat tyOpt init =>
    let tyDoc := match tyOpt with
      | none => .empty
      | some ty => .text ": " ++ docTy plan ty
    if isBlockLikeExpr init then
      .text "let " ++ docPat plan pat ++ tyDoc ++ .text " = " ++ docExpr plan 0 init ++ semi
    else
      .group (.text "let " ++ docPat plan pat ++ tyDoc ++ .text " =" ++
        .nest 4 (.line ++ docExpr plan 0 init ++ semi))
  | .assign op lhs rhs =>
    if isBlockLikeExpr rhs then
      docExpr plan 0 lhs ++ .text (" " ++ docAssignOp op ++ " ") ++ docExpr plan 0 rhs ++ semi
    else
      .group (docExpr plan 0 lhs ++ .text (" " ++ docAssignOp op) ++
        .nest 4 (.line ++ docExpr plan 0 rhs ++ semi))
  | .expr e withSemi =>
    let needSemi := withSemi && !isBlockLikeExpr e
    docExpr plan 0 e ++ (if needSemi then semi else .empty)
  | .while_ cond body =>
    let condDoc :=
      if hasHeadStructLit cond then parens (docExpr plan 0 cond) else docExpr plan 0 cond
    .text "while " ++ condDoc ++ space ++ docBlock plan body
  | .for_ pat iter body =>
    let iterDoc :=
      if hasHeadStructLit iter then parens (docExpr plan 0 iter) else docExpr plan 0 iter
    .text "for " ++ docPat plan pat ++ .text " in " ++ iterDoc ++
      space ++ docBlock plan body
  | .comment msg =>
    if msg.isEmpty then .text "//" else .text ("// " ++ msg)

private def docStmts (plan : ImportPlan) : List RustStmt → List Doc
  | [] => []
  | s :: ss => docStmt plan s :: docStmts plan ss

def docBlock (plan : ImportPlan) (b : RustBlock) : Doc :=
  match b with
  | .mk stmts tail =>
    let bodyDocs := docStmts plan stmts ++
      match tail with | some t => [docExpr plan 0 t] | none => []
    braceBlock bodyDocs

end

/-! ### Items & Modules -/

def docUse (u : RustUse) : Doc :=
  if u.items.isEmpty then .empty
  else
    let prefix_ :=
      if u.modulePath.isEmpty then .empty
      else .text (String.intercalate "::" u.modulePath ++ "::")
    let renderItem (it : RustUseItem) : Doc :=
      match it.alias with
      | none => .text it.name
      | some a => .text s!"{it.name} as {a}"
    let tree :=
      match u.items with
      | [single] => renderItem single
      | many => encloseSep lbrace rbrace (many.map renderItem) 4 false
    let body := docVis u.vis ++ .text "use " ++ prefix_ ++ tree ++ semi
    attachHeaders u.doc [] body

private def docSelfParam : RustSelfParam → Option Doc
  | .none => none
  | .value false => some (.text "self")
  | .value true => some (.text "mut self")
  | .ref none => some (.text "&self")
  | .ref (some lt) => some (.text s!"&'{lt} self")
  | .refMut none => some (.text "&mut self")
  | .refMut (some lt) => some (.text s!"&'{lt} mut self")

private def docParam (plan : ImportPlan) (p : RustParam) : Doc :=
  let mutDoc := if p.mutable then .text "mut " else .empty
  mutDoc ++ .text (p.name ++ ": ") ++ docTy plan p.ty

def docFn (plan : ImportPlan) (f : RustFn) : Doc :=
  let quals :=
    (if f.isConst then .text "const " else .empty) ++
    (if f.isUnsafe then .text "unsafe " else .empty) ++
    (match f.abi with | some a => .text s!"extern \"{a}\" " | none => .empty)
  let allParams : List Doc :=
    (match docSelfParam f.selfParam with | some s => [s] | none => []) ++
    f.params.map (docParam plan)
  let retDoc := match f.retTy with
    | none | some .unit => .empty
    | some ty => .text " -> " ++ docTy plan ty
  let sig :=
    docVis f.vis ++ quals ++ .text ("fn " ++ f.name) ++
    docGenerics plan f.generics ++
    encloseSep lparen rparen allParams ++
    retDoc ++
    docWhereClause plan f.whereClause
  let bodySep := if f.whereClause.isEmpty then space else .hardline
  let body := sig ++ bodySep ++ docBlock plan f.body
  attachHeaders f.doc f.attrs body

private def docField (plan : ImportPlan) (f : RustField) : Doc :=
  let body := docVis f.vis ++ .text (f.name ++ ": ") ++ docTy plan f.ty ++ comma
  attachHeaders f.doc f.attrs body

def docStruct (plan : ImportPlan) (s : RustStruct) : Doc :=
  let hdr := docVis s.vis ++ .text ("struct " ++ s.name) ++ docGenerics plan s.generics
  let bodySep := if s.whereClause.isEmpty then space else .hardline
  let body :=
    match s.kind with
    | .unit => hdr ++ docWhereClause plan s.whereClause ++ semi
    | .tuple fs =>
      let fDocs := fs.map (fun (v, ty) => docVis v ++ docTy plan ty)
      hdr ++ encloseSep lparen rparen fDocs ++ docWhereClause plan s.whereClause ++ semi
    | .named fs =>
      hdr ++ docWhereClause plan s.whereClause ++ bodySep ++ braceBlock (fs.map (docField plan))
  attachHeaders s.doc s.attrs body

private def docVariant (plan : ImportPlan) (v : RustVariant) : Doc :=
  let body :=
    match v.kind with
    | .unit none => .text v.name ++ comma
    | .unit (some disc) => .text (v.name ++ " = ") ++ docExpr plan 0 disc ++ comma
    | .tuple tys =>
      .text v.name ++ encloseSep lparen rparen (docTys plan tys) ++ comma
    | .named fs =>
      .text v.name ++ space ++ braceBlock (fs.map (docField plan)) ++ comma
  attachHeaders v.doc v.attrs body

def docEnum (plan : ImportPlan) (e : RustEnum) : Doc :=
  let hdr := docVis e.vis ++ .text ("enum " ++ e.name) ++ docGenerics plan e.generics ++
    docWhereClause plan e.whereClause
  let bodySep := if e.whereClause.isEmpty then space else .hardline
  let body := hdr ++ bodySep ++ braceBlock (e.variants.map (docVariant plan))
  attachHeaders e.doc e.attrs body

def docConst (plan : ImportPlan) (c : RustConst) : Doc :=
  let body :=
    .group (docVis c.vis ++ .text ("const " ++ c.name ++ ": ") ++ docTy plan c.ty ++
      .text " =" ++ .nest 4 (.line ++ docExpr plan 0 c.value ++ semi))
  attachHeaders c.doc c.attrs body

def docStatic (plan : ImportPlan) (s : RustStatic) : Doc :=
  let mutDoc := if s.isMut then .text "mut " else .empty
  let body :=
    .group (docVis s.vis ++ .text "static " ++ mutDoc ++ .text (s.name ++ ": ") ++
      docTy plan s.ty ++ .text " =" ++ .nest 4 (.line ++ docExpr plan 0 s.value ++ semi))
  attachHeaders s.doc s.attrs body

def docTypeAlias (plan : ImportPlan) (t : RustTypeAlias) : Doc :=
  let body :=
    docVis t.vis ++ .text ("type " ++ t.name) ++ docGenerics plan t.generics ++
    .text " = " ++ docTy plan t.ty ++ semi
  attachHeaders t.doc t.attrs body

private def docImplItem (plan : ImportPlan) : RustImplItem → Doc
  | .fn_ f => docFn plan f
  | .const_ c => docConst plan c
  | .type_ t => docTypeAlias plan t

def docImpl (plan : ImportPlan) (im : RustImpl) : Doc :=
  let traitDoc := match im.traitPath with
    | none => .empty
    | some (tp, args) =>
      let argsDoc :=
        if args.isEmpty then .empty
        else angles (sepBy (comma ++ space) (docGenericArgs plan args))
      docPath plan tp ++ argsDoc ++ .text " for "
  let hdr := .text "impl" ++ docGenerics plan im.generics ++ space ++
    traitDoc ++ docTy plan im.selfTy ++ docWhereClause plan im.whereClause
  let bodySep := if im.whereClause.isEmpty then space else .hardline
  let body :=
    if im.items.isEmpty then hdr ++ bodySep ++ .text "{}"
    else
      hdr ++ bodySep ++ lbrace ++
      .nest 4 (.hardline ++ blankSep (im.items.map (docImplItem plan))) ++
      .hardline ++ rbrace
  attachHeaders im.doc im.attrs body

mutual

def docItem (plan : ImportPlan) (it : RustItem) : Doc :=
  match it with
  | .struct_ s => docStruct plan s
  | .enum_ e => docEnum plan e
  | .const_ c => docConst plan c
  | .static_ s => docStatic plan s
  | .typeAlias t => docTypeAlias plan t
  | .fn_ f => docFn plan f
  | .impl_ im => docImpl plan im
  | .use_ u => docUse u
  | .mod_ doc attrs vis name innerItems =>
    let innerPlan := deriveImportPlanForScope [] innerItems
    let useBlock := if innerPlan.uses.isEmpty then [] else [vsep (innerPlan.uses.map docUse)]
    let itemDocs := useBlock ++ docItems innerPlan innerItems
    let hdr := docVis vis ++ .text ("mod " ++ name)
    let body :=
      if itemDocs.isEmpty then hdr ++ .text " {}"
      else
        hdr ++ space ++ lbrace ++
        .nest 4 (.hardline ++ blankSep itemDocs) ++
        .hardline ++ rbrace
    attachHeaders doc attrs body

private def docItems (plan : ImportPlan) : List RustItem → List Doc
  | [] => []
  | it :: rest => docItem plan it :: docItems plan rest

end

/-- Build a pretty-printable `Doc` for a complete `RustModule`, automatically
    deriving grouped `use` statements via `Imports.deriveImportPlan`. -/
def docModule (m : RustModule) : Doc :=
  let plan := deriveImportPlan m
  let headerLines : List Doc :=
    commentLines "//!" m.doc ++ m.innerAttrs.map docAttr
  let headerSection : Doc :=
    if headerLines.isEmpty then .empty else vsep headerLines
  let explicitUseDocs := (m.explicitUses.map docUse).filter (fun d => d != .empty)
  let derivedUseDocs := (plan.uses.map docUse).filter (fun d => d != .empty)
  let allUses := explicitUseDocs ++ derivedUseDocs
  let usesSection : Doc :=
    if allUses.isEmpty then .empty else vsep allUses
  let itemSections : List Doc := docItems plan m.items
  blankSep ([headerSection, usesSection] ++ itemSections)

/-- Render a `RustModule` to idiomatic `rustfmt`-style Rust source (with trailing newline). -/
def renderModule (m : RustModule) (width : Nat := 100) : String :=
  let s := Doc.render (docModule m) width
  if s.isEmpty then "" else s ++ "\n"

/-- Render a standalone `RustItem` (using an empty `ImportPlan`) for diagnostics and tests. -/
def renderItem (it : RustItem) (width : Nat := 100) : String :=
  Doc.render (docItem { uses := [], imported := [] } it) width

end FidlgenCurry.Codegen.Rust.Print
