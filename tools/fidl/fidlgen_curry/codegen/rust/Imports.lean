-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import tools.fidl.fidlgen_curry.codegen.rust.Ast

/-!
# Automatic Rust `use` Derivation (`Imports`)

Eliminates hand-maintained boolean import flag structs (`ClientUses`, `SplitUses`,
`AsyncEncUses`) by walking a `RustModule` AST, collecting every `autoImport = true`
external `RustPath`, and emitting a minimal, sorted, grouped, collision-free set of
`use` declarations.

Collision safety guarantees:
1. Items already brought into scope unaliased by `module.explicitUses` (e.g.
   `pub use vx_zx::Status;`) are reused directly -- never duplicated as private `use`.
2. External items whose leaf name collides with a locally-defined item or an
   explicit re-export/alias from a different module are NOT auto-imported (they stay
   fully qualified in `Print.lean`).
3. If two distinct modules both provide an auto-importable path with the same leaf
   name (e.g. `foo::Error` and `bar::Error`), neither is auto-imported -- both stay
   fully qualified.
-/

namespace FidlgenCurry.Codegen.Rust.Imports

open FidlgenCurry.Codegen.Rust

/-- Result of analyzing a `RustModule`'s external path references. -/
structure ImportPlan where
  /-- Grouped, lexicographically sorted auto-derived `use` declarations. -/
  uses : List RustUse
  /-- Exact `(modulePath, item)` pairs that are in scope unqualified
      (including both auto-derived imports and unaliased `explicitUses`). -/
  imported : List (List String × String)
  deriving BEq, Repr, Inhabited

namespace ImportPlan

/-- Whether `p` is in scope unqualified under `plan` (so `Print.lean` omits `p.modulePath`). -/
def isImported (plan : ImportPlan) (p : RustPath) : Bool :=
  p.autoImport && !p.modulePath.isEmpty &&
  plan.imported.any (fun entry => entry.1 == p.modulePath && entry.2 == p.item)

end ImportPlan

/-! ### Total Structural AST Path Collectors -/

/-- Core/alloc prelude and built-in primitive names that must never be shadowed by
    auto-derived `use` statements (even if referenced via an external path). -/
def rustPreludeNames : List String :=
  [ "Option", "Some", "None", "Result", "Ok", "Err",
    "Copy", "Clone", "Default", "Debug", "Eq", "PartialEq", "Ord", "PartialOrd",
    "Hash", "Send", "Sync", "Sized", "Unpin", "Drop",
    "Fn", "FnMut", "FnOnce", "From", "Into", "TryFrom", "TryInto", "AsRef", "AsMut",
    "Iterator", "IntoIterator", "Extend",
    "Vec", "Box", "String", "ToOwned", "ToString",
    "bool", "u8", "u16", "u32", "u64", "u128", "usize",
    "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64", "char", "str", "Self" ]

/-- Collect every `RustPath` appearing in the AST (both external auto-importable paths
    and plain/manual paths so collision detection sees every leaf name in scope). -/
private def addPath (p : RustPath) (acc : List RustPath) : List RustPath :=
  p :: acc

mutual

private def collectTy (t : RustTy) (acc : List RustPath) : List RustPath :=
  match t with
  | .unit | .never | .infer | .prim _ => acc
  | .path p args => collectGenericArgs args (addPath p acc)
  | .ref _ _ inner => collectTy inner acc
  | .ptr _ inner => collectTy inner acc
  | .slice elem => collectTy elem acc
  | .array elem _ => collectTy elem acc
  | .tuple elems => collectTys elems acc
  | .assoc base traitPath _ =>
    let acc := match traitPath with
      | some tp => addPath tp acc
      | none => acc
    collectTy base acc

private def collectTys : List RustTy → List RustPath → List RustPath
  | [], acc => acc
  | t :: ts, acc => collectTys ts (collectTy t acc)

private def collectGenericArg (arg : RustGenericArg) (acc : List RustPath) : List RustPath :=
  match arg with
  | .lifetime _ | .constExpr _ => acc
  | .ty t => collectTy t acc

private def collectGenericArgs : List RustGenericArg → List RustPath → List RustPath
  | [], acc => acc
  | a :: as_, acc => collectGenericArgs as_ (collectGenericArg a acc)

end

mutual

private def collectPat (pat : RustPat) (acc : List RustPath) : List RustPath :=
  match pat with
  | .wild | .ident _ _ | .lit _ => acc
  | .path p => addPath p acc
  | .tupleStruct p fs => collectPats fs (addPath p acc)
  | .structPat p fs _ => collectPatFields fs (addPath p acc)
  | .tuple ps | .or ps => collectPats ps acc

private def collectPats : List RustPat → List RustPath → List RustPath
  | [], acc => acc
  | x :: xs, acc => collectPats xs (collectPat x acc)

private def collectPatFields : List (String × Option RustPat) → List RustPath → List RustPath
  | [], acc => acc
  | (_, some x) :: xs, acc => collectPatFields xs (collectPat x acc)
  | (_, none) :: xs, acc => collectPatFields xs acc

end

mutual

private def collectExpr (e : RustExpr) (acc : List RustPath) : List RustPath :=
  match e with
  | .lit _ | .var _ => acc
  | .path p tf => collectGenericArgs tf (addPath p acc)
  | .call callee args => collectExprs args (collectExpr callee acc)
  | .methodCall recv _ tf args =>
    collectExprs args (collectGenericArgs tf (collectExpr recv acc))
  | .field base _ => collectExpr base acc
  | .index base idx => collectExpr idx (collectExpr base acc)
  | .range lo hi _ =>
    let acc := match lo with | some x => collectExpr x acc | none => acc
    match hi with | some x => collectExpr x acc | none => acc
  | .unary _ inner => collectExpr inner acc
  | .binary _ l r => collectExpr r (collectExpr l acc)
  | .cast inner ty => collectTy ty (collectExpr inner acc)
  | .try_ inner => collectExpr inner acc
  | .tuple es | .array es => collectExprs es acc
  | .arrayRepeat val len => collectExpr len (collectExpr val acc)
  | .structLit p fs rest =>
    let acc := addPath p acc
    let acc := collectFieldInits fs acc
    match rest with | some r => collectExpr r acc | none => acc
  | .block b | .unsafeBlock b | .constBlock b => collectBlock b acc
  | .if_ cond t eOpt =>
    let acc := collectBlock t (collectExpr cond acc)
    match eOpt with | some el => collectExpr el acc | none => acc
  | .ifLet pat scr t eOpt =>
    let acc := collectBlock t (collectExpr scr (collectPat pat acc))
    match eOpt with | some el => collectExpr el acc | none => acc
  | .match_ scr arms => collectMatchArms arms (collectExpr scr acc)
  | .return_ val => match val with | some v => collectExpr v acc | none => acc
  | .macroCall p args => collectExprs args (addPath p acc)

private def collectExprs : List RustExpr → List RustPath → List RustPath
  | [], acc => acc
  | e :: es, acc => collectExprs es (collectExpr e acc)

private def collectFieldInits : List (String × Option RustExpr) → List RustPath → List RustPath
  | [], acc => acc
  | (_, some e) :: fs, acc => collectFieldInits fs (collectExpr e acc)
  | (_, none) :: fs, acc => collectFieldInits fs acc

private def collectMatchArms : List RustMatchArm → List RustPath → List RustPath
  | [], acc => acc
  | .mk pat guard body :: rest, acc =>
    let acc := collectPat pat acc
    let acc := match guard with | some g => collectExpr g acc | none => acc
    collectMatchArms rest (collectExpr body acc)

private def collectStmt (st : RustStmt) (acc : List RustPath) : List RustPath :=
  match st with
  | .let_ pat tyOpt init =>
    let acc := collectPat pat acc
    let acc := match tyOpt with | some ty => collectTy ty acc | none => acc
    collectExpr init acc
  | .assign _ lhs rhs => collectExpr rhs (collectExpr lhs acc)
  | .expr e _ => collectExpr e acc
  | .while_ cond body => collectBlock body (collectExpr cond acc)
  | .for_ pat iter body => collectBlock body (collectExpr iter (collectPat pat acc))
  | .comment _ => acc

private def collectStmts : List RustStmt → List RustPath → List RustPath
  | [], acc => acc
  | s :: ss, acc => collectStmts ss (collectStmt s acc)

private def collectBlock (b : RustBlock) (acc : List RustPath) : List RustPath :=
  match b with
  | .mk stmts tail =>
    let acc := collectStmts stmts acc
    match tail with | some t => collectExpr t acc | none => acc

end

private def collectTraitBounds (bs : List RustTraitBound) (acc : List RustPath) : List RustPath :=
  bs.foldl (fun a b => collectGenericArgs b.args (addPath b.path a)) acc

private def collectGenericParams (gs : List RustGenericParam) (acc : List RustPath) : List RustPath :=
  gs.foldl (fun a g =>
    match g with
    | .lifetime _ => a
    | .type _ bounds => collectTraitBounds bounds a
    | .constParam _ ty => collectTy ty a) acc

private def collectWhereClause (ws : List RustWherePred) (acc : List RustPath) : List RustPath :=
  ws.foldl (fun a w =>
    let a := collectTy w.ty a
    collectTraitBounds w.bounds a) acc

private def collectFields (fs : List RustField) (acc : List RustPath) : List RustPath :=
  fs.foldl (fun a f => collectTy f.ty a) acc

private def collectFn (f : RustFn) (acc : List RustPath) : List RustPath :=
  let acc := collectGenericParams f.generics acc
  let acc := f.params.foldl (fun a p => collectTy p.ty a) acc
  let acc := match f.retTy with | some ty => collectTy ty acc | none => acc
  let acc := collectWhereClause f.whereClause acc
  collectBlock f.body acc

private def collectStruct (s : RustStruct) (acc : List RustPath) : List RustPath :=
  let acc := collectGenericParams s.generics acc
  let acc := collectWhereClause s.whereClause acc
  match s.kind with
  | .unit => acc
  | .tuple fs => fs.foldl (fun a (_, ty) => collectTy ty a) acc
  | .named fs => collectFields fs acc

private def collectEnum (e : RustEnum) (acc : List RustPath) : List RustPath :=
  let acc := collectGenericParams e.generics acc
  let acc := collectWhereClause e.whereClause acc
  e.variants.foldl (fun a v =>
    match v.kind with
    | .unit (some disc) => collectExpr disc a
    | .unit none => a
    | .tuple tys => collectTys tys a
    | .named fs => collectFields fs a) acc

private def collectConst (c : RustConst) (acc : List RustPath) : List RustPath :=
  collectExpr c.value (collectTy c.ty acc)

private def collectStatic (s : RustStatic) (acc : List RustPath) : List RustPath :=
  collectExpr s.value (collectTy s.ty acc)

private def collectTypeAlias (t : RustTypeAlias) (acc : List RustPath) : List RustPath :=
  collectTy t.ty (collectGenericParams t.generics acc)

private def collectImpl (im : RustImpl) (acc : List RustPath) : List RustPath :=
  let acc := collectGenericParams im.generics acc
  let acc := match im.traitPath with
    | some (tp, args) => collectGenericArgs args (addPath tp acc)
    | none => acc
  let acc := collectTy im.selfTy acc
  let acc := collectWhereClause im.whereClause acc
  im.items.foldl (fun a it =>
    match it with
    | .fn_ f => collectFn f a
    | .const_ c => collectConst c a
    | .type_ t => collectTypeAlias t a) acc

/-- Collect external auto-importable paths referenced in the direct lexical scope
    of `items` (stopping at nested `mod_` boundaries, which have their own scope). -/
private def collectItems (items : List RustItem) (acc : List RustPath) : List RustPath :=
  items.foldl (fun a it =>
    match it with
    | .struct_ s => collectStruct s a
    | .enum_ e => collectEnum e a
    | .const_ c => collectConst c a
    | .static_ s => collectStatic s a
    | .typeAlias t => collectTypeAlias t a
    | .fn_ f => collectFn f a
    | .impl_ im => collectImpl im a
    | .use_ _ => a
    | .mod_ _ _ _ _ _ => a) acc

/-! ### Scope & Collision Resolution -/

/-- Lexicographic order on module path segment lists. -/
private def modPathLt : List String → List String → Bool
  | [], [] => false
  | [], _ :: _ => true
  | _ :: _, [] => false
  | a :: as_, b :: bs => if a == b then modPathLt as_ bs else a < b

/-- Names bound in the current module scope by top-level item declarations. -/
private def localDefinedNames (items : List RustItem) : List String :=
  items.filterMap (fun it =>
    match it with
    | .struct_ s => some s.name
    | .enum_ e => some e.name
    | .const_ c => some c.name
    | .static_ s => some s.name
    | .typeAlias t => some t.name
    | .fn_ f => some f.name
    | .mod_ _ _ _ name _ => some name
    | .impl_ _ | .use_ _ => none)

/-- Generic type/const parameter names declared on items in the current module scope. -/
private def genericParamNames (gs : List RustGenericParam) : List String :=
  gs.filterMap (fun g =>
    match g with
    | .lifetime _ => none
    | .type name _ => some name
    | .constParam name _ => some name)

private def collectScopeGenericParamNames (items : List RustItem) : List String :=
  items.flatMap (fun it =>
    match it with
    | .struct_ s => genericParamNames s.generics
    | .enum_ e => genericParamNames e.generics
    | .typeAlias t => genericParamNames t.generics
    | .fn_ f => genericParamNames f.generics
    | .impl_ im =>
      genericParamNames im.generics ++
      im.items.flatMap (fun ii =>
        match ii with
        | .fn_ f => genericParamNames f.generics
        | .type_ t => genericParamNames t.generics
        | .const_ _ => [])
    | .const_ _ | .static_ _ | .use_ _ | .mod_ _ _ _ _ _ => [])

/-- All explicit `use` declarations present in the module scope (both header
    `explicitUses` and inline `RustItem.use_` items). -/
private def collectExplicitUses (explicitUses : List RustUse) (items : List RustItem) :
    List RustUse :=
  explicitUses ++ items.filterMap (fun it =>
    match it with
    | .use_ u => some u
    | _ => none)

/-- Deduplicate `(modulePath, item)` pairs preserving first occurrence. -/
private def dedupPairs (ps : List (List String × String)) : List (List String × String) :=
  let rec go : List (List String × String) → List (List String × String) → List (List String × String)
    | [], acc => acc.reverse
    | p :: rest, acc =>
      if acc.any (fun q => q.1 == p.1 && q.2 == p.2) then go rest acc
      else go rest (p :: acc)
  go ps []

/-- Visibility for auto-derived imports from `(mp, item)`.
    Public wire-view types in `vx_fidl_codec::vec_views` (`BoolVec`, `ScalarVec`,
    `StringVec`, `OptStringVec`) and `vx_fidl_codec::view::EncodedView` appear
    directly in generated public signatures, so re-exporting them as `pub use` lets
    downstream crates name `<fidl_crate>::BoolVec`, `<fidl_crate>::OptStringVec`, and
    `<fidl_crate>::EncodedView` without a direct `vx_fidl_codec` dependency. -/
private def autoUseVis (mp : List String) (item : String) : RustVis :=
  if mp == ["vx_fidl_codec", "vec_views"] ||
     (mp == ["vx_fidl_codec", "view"] && item == "EncodedView") then
    .pub
  else
    .priv

/-- Group sorted `(modulePath, item)` pairs into canonical `RustUse` declarations,
    keeping `pub use` re-exports separate from private `use` imports on the same module path. -/
private def groupUses (pairs : List (List String × String)) : List RustUse :=
  let sorted := pairs.mergeSort (fun a b =>
    if a.1 == b.1 then
      let va := autoUseVis a.1 a.2 == .pub
      let vb := autoUseVis b.1 b.2 == .pub
      if va == vb then a.2 ≤ b.2 else va
    else modPathLt a.1 b.1)
  let rec go : List (List String × String) → List RustUse → List RustUse
    | [], acc => acc.reverse
    | (mp, item) :: rest, acc =>
      let vis := autoUseVis mp item
      match acc with
      | u :: us =>
        if u.modulePath == mp && u.vis == vis then
          go rest ({ u with items := u.items ++ [{ name := item }] } :: us)
        else
          go rest ({ vis := vis, modulePath := mp, items := [{ name := item }] } :: acc)
      | [] =>
        go rest [{ vis := vis, modulePath := mp, items := [{ name := item }] }]
  go sorted []

/-- Derive the minimal, grouped, collision-free `ImportPlan` for a lexical module scope. -/
def deriveImportPlanForScope (explicitUses : List RustUse) (items : List RustItem) : ImportPlan :=
  let locals := localDefinedNames items
  let allExplicit := collectExplicitUses explicitUses items
  -- Unaliased explicit `use mp::name;` entries already bring `(mp, name)` into scope.
  let explicitUnaliased : List (List String × String) :=
    allExplicit.flatMap (fun u =>
      if u.modulePath.isEmpty then []
      else u.items.filterMap (fun it =>
        match it.alias with
        | none => some (u.modulePath, it.name)
        | some _ => none))
  -- All local identifier names claimed by explicit uses (either `alias` or `name`).
  let explicitBoundNames : List (String × Option (List String × String)) :=
    allExplicit.flatMap (fun u =>
      u.items.map (fun it =>
        match it.alias with
        | some a => (a, none)
        | none => (it.name, if u.modulePath.isEmpty then none else some (u.modulePath, it.name))))
  -- Collect every path referenced in this scope, separating auto-importable external
  -- candidates from plain/manual-path leaves that must never be shadowed.
  let allRefs := collectItems items []
  let plainOrManualLeaves : List String :=
    (allRefs.filter (fun p => p.modulePath.isEmpty || !p.autoImport)).map (·.item)
  let reservedNames : List String :=
    locals ++ collectScopeGenericParamNames items ++ plainOrManualLeaves ++ rustPreludeNames
  let autoRefs := allRefs.filter (fun p => p.autoImport && !p.modulePath.isEmpty)
  let candidates := dedupPairs (autoRefs.map (fun p => (p.modulePath, p.item)))
  -- Count how many distinct modules request each leaf name.
  let distinctModulesFor (leaf : String) : List (List String) :=
    (candidates.filter (fun p => p.2 == leaf)).map (·.1)
  -- Filter to safe auto-imports:
  --  1. not shadowed by a local item, generic parameter, plain/manual path leaf, or prelude name,
  --  2. not colliding with another module's candidate for the same leaf name,
  --  3. not shadowed by an explicit use binding the same leaf name to a different target,
  --  4. not already satisfied by an unaliased explicit use (those stay in `imported`
  --     without generating a duplicate `use` line).
  let isAlreadyExplicit (mp : List String) (leaf : String) : Bool :=
    explicitUnaliased.any (fun e => e.1 == mp && e.2 == leaf)
  let isShadowedByExplicit (mp : List String) (leaf : String) : Bool :=
    explicitBoundNames.any (fun (boundName, origin) =>
      boundName == leaf && origin != some (mp, leaf))
  let autoPairs := candidates.filter (fun (mp, leaf) =>
    !reservedNames.contains leaf &&
    (distinctModulesFor leaf).length == 1 &&
    !isShadowedByExplicit mp leaf &&
    !isAlreadyExplicit mp leaf)
  let uses := groupUses autoPairs
  let imported := dedupPairs (explicitUnaliased ++ autoPairs)
  { uses := uses, imported := imported }

/-- Derive the complete `ImportPlan` for a `RustModule`. -/
def deriveImportPlan (m : RustModule) : ImportPlan :=
  deriveImportPlanForScope m.explicitUses m.items

theorem deriveImportPlan_empty :
    (deriveImportPlan {}).uses = [] := by
  simp [deriveImportPlan, deriveImportPlanForScope, localDefinedNames,
    collectScopeGenericParamNames, collectExplicitUses, collectItems,
    dedupPairs, dedupPairs.go, groupUses, groupUses.go]

end FidlgenCurry.Codegen.Rust.Imports
