-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-!
# Structured Rust AST (`FidlgenCurry.Codegen.Rust`)

Architecture-neutral, strongly typed Rust AST covering all constructs emitted by
`fidlgen_curry`:
* Module attributes (`#![no_std]`, `#![allow(...)]`) and doc comments (`//!`, `///`).
* Import-aware `RustPath`s enabling automatic `use` derivation in `Imports.lean`.
* Structs (unit, tuple, named), enums (with discriminants, tuple/struct variants),
  `const`, `static` (including `CODING_TABLE`), `type` aliases, `pub use`, `mod`,
  and inherent / trait `impl` blocks.
* Functions (`const`, `unsafe`, `extern "C"`, generics, lifetimes, `where` clauses,
  `self` receivers) with rich statements, expressions, and match patterns.
-/

namespace FidlgenCurry.Codegen.Rust

/-- Rust item visibility. -/
inductive RustVis where
  | priv
  | pub
  | pubCrate
  | pubSuper
  deriving BEq, DecidableEq, Repr, Inhabited

/-- Structured Rust path supporting automatic `use` derivation.
    * `modulePath`: external module prefix (e.g. `["vx_fidl", "endpoints"]`), empty for local items.
    * `item`: the imported item name (e.g. `"Status"`, `"ProtocolMarker"`, `"write_header"`).
    * `tail`: optional associated-item / variant segments (e.g. `["OK"]` for `Status::OK`).
    * `autoImport`: if `true` and `modulePath` is non-empty, `Imports.lean` hoists
      `(modulePath, item)` into a top-level `use` statement and `Print.lean` renders
      `item(::tail)*` unqualified (unless shadowed or colliding). -/
structure RustPath where
  modulePath : List String := []
  item : String
  tail : List String := []
  autoImport : Bool := true
  deriving BEq, DecidableEq, Repr, Inhabited

namespace RustPath

/-- Local unqualified item path (never generates a `use`). -/
def plain (item : String) : RustPath :=
  { modulePath := [], item := item, tail := [], autoImport := false }

/-- Local item with associated/variant tail segments (e.g. `EchoRequest::EchoString`). -/
def plainAssoc (item : String) (tail : List String) : RustPath :=
  { modulePath := [], item := item, tail := tail, autoImport := false }

/-- External item eligible for automatic `use` hoisting (e.g. `vx_zx::Status`). -/
def ext (modulePath : List String) (item : String) : RustPath :=
  { modulePath := modulePath, item := item, tail := [], autoImport := true }

/-- External item with associated/variant tail segments (e.g. `vx_zx::Status::OK`
    hoists `use vx_zx::Status;` and prints `Status::OK`). -/
def extAssoc (modulePath : List String) (item : String) (tail : List String) : RustPath :=
  { modulePath := modulePath, item := item, tail := tail, autoImport := true }

/-- External item that is always printed fully qualified (never hoisted to `use`,
    e.g. `core::slice::from_raw_parts`). -/
def qual (modulePath : List String) (item : String) (tail : List String := []) : RustPath :=
  { modulePath := modulePath, item := item, tail := tail, autoImport := false }

/-- Full segment list `modulePath ++ [item] ++ tail`. -/
def allSegments (p : RustPath) : List String :=
  p.modulePath ++ [p.item] ++ p.tail

end RustPath

/-- Rust outer (`#[...]`) or inner (`#![...]`) attribute. -/
structure RustAttr where
  inner : Bool := false
  body : String
  deriving BEq, DecidableEq, Repr, Inhabited

namespace RustAttr

def outer (body : String) : RustAttr := { inner := false, body := body }
def innerAttr (body : String) : RustAttr := { inner := true, body := body }

def noStd : RustAttr := innerAttr "no_std"
def allowInner (lints : List String) : RustAttr :=
  innerAttr s!"allow({String.intercalate ", " lints})"
def allow (lints : List String) : RustAttr :=
  outer s!"allow({String.intercalate ", " lints})"
def derive (traits : List String) : RustAttr :=
  outer s!"derive({String.intercalate ", " traits})"
def repr (reprs : List String) : RustAttr :=
  outer s!"repr({String.intercalate ", " reprs})"
def inlineAlways : RustAttr := outer "inline(always)"
def inlineNever : RustAttr := outer "inline(never)"
def curryVerified : RustAttr := outer "curry::verified"
def curryVerifiedC : RustAttr := outer "curry::verified(c)"
def curryOpaque : RustAttr := outer "curry::opaque"
def curryStable : RustAttr := outer "curry::stable"
def owned : RustAttr := outer "owned"
def unsafeNoMangle : RustAttr := outer "unsafe(no_mangle)"
def mustUse : RustAttr := outer "must_use"

end RustAttr

/-! ### Types & Generic Arguments -/

mutual

/-- Generic argument inside `<...>`. -/
inductive RustGenericArg where
  | lifetime (name : String)
  | ty (t : RustTy)
  | constExpr (expr : String)
  deriving BEq, Repr

/-- Rust type expression. -/
inductive RustTy where
  | unit
  | never
  | infer
  | prim (name : String)
  | path (p : RustPath) (args : List RustGenericArg)
  | ref (lt : Option String) (mutable : Bool) (inner : RustTy)
  | ptr (mutable : Bool) (inner : RustTy)
  | slice (elem : RustTy)
  | array (elem : RustTy) (len : String)
  | tuple (elems : List RustTy)
  | assoc (base : RustTy) (traitPath : Option RustPath) (name : String)
  deriving BEq, Repr

end

instance : Inhabited RustTy := ⟨.unit⟩
instance : Inhabited RustGenericArg := ⟨.ty .unit⟩

namespace RustTy

def bool : RustTy := .prim "bool"
def u8 : RustTy := .prim "u8"
def u16 : RustTy := .prim "u16"
def u32 : RustTy := .prim "u32"
def u64 : RustTy := .prim "u64"
def i8 : RustTy := .prim "i8"
def i16 : RustTy := .prim "i16"
def i32 : RustTy := .prim "i32"
def i64 : RustTy := .prim "i64"
def f32 : RustTy := .prim "f32"
def f64 : RustTy := .prim "f64"
def usize : RustTy := .prim "usize"
def isize : RustTy := .prim "isize"
def str : RustTy := .prim "str"
def selfTy : RustTy := .path (RustPath.plain "Self") []

def named (p : RustPath) (args : List RustGenericArg := []) : RustTy :=
  .path p args

def byteSlice (lt : Option String := none) (mutable : Bool := false) : RustTy :=
  .ref lt mutable (.slice u8)

def strRef (lt : Option String := none) : RustTy :=
  .ref lt false str

def option (t : RustTy) : RustTy :=
  .path (RustPath.plain "Option") [.ty t]

def result (ok err : RustTy) : RustTy :=
  .path (RustPath.plain "Result") [.ty ok, .ty err]

end RustTy

/-! ### Literals, Operators, Patterns, Expressions & Statements -/

/-- Rust literal values. -/
inductive RustLit where
  | int (n : Nat) (suffix : Option String := none)
  | hex (n : Nat) (suffix : Option String := none)
  | signedInt (n : Int) (suffix : Option String := none)
  | bool (b : Bool)
  | str (s : String)
  | byteStr (s : String)
  | raw (text : String)
  deriving BEq, Repr, Inhabited

/-- Rust binary operators. -/
inductive RustBinOp where
  | add | sub | mul | div | rem
  | bitAnd | bitOr | bitXor | shl | shr
  | eq | ne | lt | le | gt | ge
  | and | or
  deriving BEq, DecidableEq, Repr

/-- Rust unary operators. -/
inductive RustUnOp where
  | not | neg | deref | ref | refMut
  deriving BEq, DecidableEq, Repr

/-- Rust assignment operators. -/
inductive RustAssignOp where
  | assign | addAssign | subAssign | bitOrAssign | bitAndAssign
  deriving BEq, DecidableEq, Repr

/-- Rust pattern (used in `let`, `match`, `if let`, `for`). -/
inductive RustPat where
  | wild
  | ident (name : String) (mutable : Bool := false)
  | lit (l : RustLit)
  | path (p : RustPath)
  | tupleStruct (p : RustPath) (fields : List RustPat)
  | structPat (p : RustPath) (fields : List (String × Option RustPat)) (hasRest : Bool := false)
  | tuple (elems : List RustPat)
  | or (pats : List RustPat)
  deriving BEq, Repr, Inhabited

mutual

/-- Rust expression. -/
inductive RustExpr where
  | lit (l : RustLit)
  | var (name : String)
  | path (p : RustPath) (turbofish : List RustGenericArg)
  | call (callee : RustExpr) (args : List RustExpr)
  | methodCall (recv : RustExpr) (method : String)
      (turbofish : List RustGenericArg) (args : List RustExpr)
  | field (base : RustExpr) (name : String)
  | index (base : RustExpr) (idx : RustExpr)
  | range (lo : Option RustExpr) (hi : Option RustExpr) (inclusive : Bool)
  | unary (op : RustUnOp) (e : RustExpr)
  | binary (op : RustBinOp) (lhs rhs : RustExpr)
  | cast (e : RustExpr) (ty : RustTy)
  | try_ (e : RustExpr)
  | tuple (elems : List RustExpr)
  | array (elems : List RustExpr)
  | arrayRepeat (val : RustExpr) (len : RustExpr)
  | structLit (p : RustPath) (fields : List (String × Option RustExpr))
      (rest : Option RustExpr)
  | block (b : RustBlock)
  | unsafeBlock (b : RustBlock)
  | constBlock (b : RustBlock)
  | if_ (cond : RustExpr) (thenBr : RustBlock) (elseBr : Option RustExpr)
  | ifLet (pat : RustPat) (scrutinee : RustExpr) (thenBr : RustBlock)
      (elseBr : Option RustExpr)
  | match_ (scrutinee : RustExpr) (arms : List RustMatchArm)
  | return_ (val : Option RustExpr)
  | macroCall (p : RustPath) (args : List RustExpr)
  deriving BEq, Repr

/-- Arm of a Rust `match` expression. -/
inductive RustMatchArm where
  | mk (pat : RustPat) (guard : Option RustExpr) (body : RustExpr)
  deriving BEq, Repr

/-- Statement inside a `RustBlock`. -/
inductive RustStmt where
  | let_ (pat : RustPat) (ty : Option RustTy) (init : RustExpr)
  | assign (op : RustAssignOp) (lhs rhs : RustExpr)
  | expr (e : RustExpr) (semi : Bool)
  | while_ (cond : RustExpr) (body : RustBlock)
  | for_ (pat : RustPat) (iter : RustExpr) (body : RustBlock)
  | comment (text : String)
  deriving BEq, Repr

/-- Brace-delimited block `{ stmts... tail? }`. -/
inductive RustBlock where
  | mk (stmts : List RustStmt) (tail : Option RustExpr)
  deriving BEq, Repr

end

instance : Inhabited RustExpr := ⟨.tuple []⟩
instance : Inhabited RustBlock := ⟨.mk [] none⟩

namespace RustExpr

def pathOf (p : RustPath) (turbofish : List RustGenericArg := []) : RustExpr :=
  .path p turbofish

def method (recv : RustExpr) (name : String) (args : List RustExpr := [])
    (turbofish : List RustGenericArg := []) : RustExpr :=
  .methodCall recv name turbofish args

def ok (e : RustExpr) : RustExpr :=
  .call (.path (RustPath.plain "Ok") []) [e]

def err (e : RustExpr) : RustExpr :=
  .call (.path (RustPath.plain "Err") []) [e]

def some_ (e : RustExpr) : RustExpr :=
  .call (.path (RustPath.plain "Some") []) [e]

def none_ : RustExpr :=
  .path (RustPath.plain "None") []

def unit : RustExpr := .tuple []

/-- Inline single-expression `const { e }` block. -/
def constExpr (e : RustExpr) : RustExpr :=
  .constBlock (.mk [] (some e))

end RustExpr

/-! ### Generics, Functions, Types, Impls & Modules -/

/-- Trait bound on a generic parameter or `where` predicate (e.g. `From<u32>` or `Copy`). -/
structure RustTraitBound where
  path : RustPath
  args : List RustGenericArg := []
  deriving BEq, Repr

namespace RustTraitBound

def ofPath (p : RustPath) (args : List RustGenericArg := []) : RustTraitBound :=
  { path := p, args := args }

end RustTraitBound

/-- Generic parameter declaration on a struct, enum, fn, type alias, or impl. -/
inductive RustGenericParam where
  | lifetime (name : String)
  | type (name : String) (bounds : List RustTraitBound := [])
  | constParam (name : String) (ty : RustTy)
  deriving BEq, Repr

/-- Predicate in a `where` clause (e.g. `T: Copy + From<u32>`). -/
structure RustWherePred where
  ty : RustTy
  bounds : List RustTraitBound
  deriving BEq, Repr

/-- Receiver parameter on an `impl` method. -/
inductive RustSelfParam where
  | none
  | value (mutable : Bool := false)
  | ref (lt : Option String := none)
  | refMut (lt : Option String := none)
  deriving BEq, Repr, Inhabited

/-- Function / method parameter. -/
structure RustParam where
  name : String
  mutable : Bool := false
  ty : RustTy
  deriving BEq, Repr

/-- Rust function or method item. -/
structure RustFn where
  doc : List String := []
  attrs : List RustAttr := []
  vis : RustVis := .priv
  isConst : Bool := false
  isUnsafe : Bool := false
  abi : Option String := none
  name : String
  generics : List RustGenericParam := []
  selfParam : RustSelfParam := .none
  params : List RustParam := []
  retTy : Option RustTy := none
  whereClause : List RustWherePred := []
  body : RustBlock
  deriving BEq, Repr

/-- Named field of a struct or enum struct-variant. -/
structure RustField where
  doc : List String := []
  attrs : List RustAttr := []
  vis : RustVis := .priv
  name : String
  ty : RustTy
  deriving BEq, Repr

/-- Body kind of a Rust `struct`. -/
inductive RustStructKind where
  | unit
  | tuple (fields : List (RustVis × RustTy))
  | named (fields : List RustField)
  deriving BEq, Repr

/-- Rust `struct` declaration. -/
structure RustStruct where
  doc : List String := []
  attrs : List RustAttr := []
  vis : RustVis := .pub
  name : String
  generics : List RustGenericParam := []
  whereClause : List RustWherePred := []
  kind : RustStructKind
  deriving BEq, Repr

/-- Payload kind of an `enum` variant. -/
inductive RustVariantKind where
  | unit (discriminant : Option RustExpr := none)
  | tuple (tys : List RustTy)
  | named (fields : List RustField)
  deriving BEq, Repr

/-- Single variant of a Rust `enum`. -/
structure RustVariant where
  doc : List String := []
  attrs : List RustAttr := []
  name : String
  kind : RustVariantKind
  deriving BEq, Repr

/-- Rust `enum` declaration. -/
structure RustEnum where
  doc : List String := []
  attrs : List RustAttr := []
  vis : RustVis := .pub
  name : String
  generics : List RustGenericParam := []
  whereClause : List RustWherePred := []
  variants : List RustVariant
  deriving BEq, Repr

/-- Rust `const` item. -/
structure RustConst where
  doc : List String := []
  attrs : List RustAttr := []
  vis : RustVis := .pub
  name : String
  ty : RustTy
  value : RustExpr
  deriving BEq, Repr

/-- Rust `static` item (e.g. `static CODING_TABLE: [u32; N] = [...]`). -/
structure RustStatic where
  doc : List String := []
  attrs : List RustAttr := []
  vis : RustVis := .pub
  isMut : Bool := false
  name : String
  ty : RustTy
  value : RustExpr
  deriving BEq, Repr

/-- Rust `type` alias item. -/
structure RustTypeAlias where
  doc : List String := []
  attrs : List RustAttr := []
  vis : RustVis := .pub
  name : String
  generics : List RustGenericParam := []
  ty : RustTy
  deriving BEq, Repr

/-- Single imported name inside a `use` tree (`item` or `item as alias`). -/
structure RustUseItem where
  name : String
  alias : Option String := none
  deriving BEq, DecidableEq, Repr

/-- Grouped `use` or `pub use` declaration (`use mod::path::{A, B};` or `pub use crate as wire;`). -/
structure RustUse where
  doc : List String := []
  vis : RustVis := .priv
  modulePath : List String := []
  items : List RustUseItem
  deriving BEq, DecidableEq, Repr

/-- Associated item inside an `impl` block. -/
inductive RustImplItem where
  | fn_ (f : RustFn)
  | const_ (c : RustConst)
  | type_ (t : RustTypeAlias)
  deriving BEq, Repr

/-- Inherent or trait `impl` block. -/
structure RustImpl where
  doc : List String := []
  attrs : List RustAttr := []
  generics : List RustGenericParam := []
  traitPath : Option (RustPath × List RustGenericArg) := none
  selfTy : RustTy
  whereClause : List RustWherePred := []
  items : List RustImplItem
  deriving BEq, Repr

/-- Top-level or nested module item. -/
inductive RustItem where
  | struct_ (s : RustStruct)
  | enum_ (e : RustEnum)
  | const_ (c : RustConst)
  | static_ (s : RustStatic)
  | typeAlias (t : RustTypeAlias)
  | fn_ (f : RustFn)
  | impl_ (i : RustImpl)
  | use_ (u : RustUse)
  | mod_ (doc : List String) (attrs : List RustAttr) (vis : RustVis)
      (name : String) (items : List RustItem)
  deriving BEq, Repr

/-- Complete Rust crate root or module file. -/
structure RustModule where
  doc : List String := []
  innerAttrs : List RustAttr := []
  /-- Explicit `pub use` / re-export declarations emitted ahead of auto-derived `use` lines. -/
  explicitUses : List RustUse := []
  items : List RustItem := []
  deriving BEq, Repr

private def dedupStrings : List String → List String → List String
  | _, [] => []
  | seen, x :: xs =>
    if seen.contains x then dedupStrings seen xs
    else x :: dedupStrings (x :: seen) xs

/-- Extract the exported `pub` item name from a top-level `RustItem`, if any. -/
def RustItem.exportedName? : RustItem → Option String
  | .struct_ s => if s.vis == .pub then some s.name else none
  | .enum_ e => if e.vis == .pub then some e.name else none
  | .const_ c => if c.vis == .pub then some c.name else none
  | .static_ s => if s.vis == .pub then some s.name else none
  | .typeAlias t => if t.vis == .pub then some t.name else none
  | .fn_ f => if f.vis == .pub then some f.name else none
  | .mod_ _ _ vis name _ => if vis == .pub then some name else none
  | .impl_ _ => none
  | .use_ _ => none

/-- Collect deduplicated top-level `pub` Rust item names declared by a `RustModule`
    (preserving first-occurrence order; mirrors `LeanFile.exportedSymbols`). -/
def RustModule.exportedSymbols (m : RustModule) : List String :=
  dedupStrings [] (m.items.filterMap RustItem.exportedName?)

end FidlgenCurry.Codegen.Rust
