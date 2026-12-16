/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Lean
public import Specs.Dsl.Abi

/-!
# Ownership-Typed C and Rust Specification Surface (`Specs.Dsl.CType`)

- **Role:** Opt-in library specification macro surface (`Lib::Specs`, `Role::Spec`, in
  `LIBRARY_SPEC_MODULES` and `SPEC_MACRO_SYNTAX_ALLOWLIST`, `0` `ProofLib` / `Iris` imports,
  `0` theorems).
- **Purpose:** Defines `SemType` and the `c_type_spec` / `rust_type_spec` surface commands for
  ownership-typed C and Rust FFI function contracts (`Own`, `ShrRef`, `MutRef`, `UninitSlot`,
  `OutPtr`, `Val`) with tagged caveats (`API_RESTRICTION`, `CALLER_TYPESTATE`, `C_ARITH_BOUND`,
  `PARTIAL_SPEC`) and structured metadata (`<name>.cTypeInfo`).
-/

set_option autoImplicit false

public section

namespace Specs.Dsl.CType

@[expose] section

open Arm64 Specs.Dsl
open scoped Specs.Dsl

/-! ## Semantic Types and Caveat Metadata -/

/-- A semantic C/Rust FFI type: representation predicate `interp v m` paired with a pure
    well-formedness invariant `pureWf`. -/
structure SemType (M : Type) where
  tyName : String
  interp : BitVec 64 → M → SepProp
  pureWf : BitVec 64 → M → Prop := fun _ _ => True

/-- Well-formedness of a scalar register value of a value type (`Val T`). -/
@[reducible] def SemType.valWf {M : Type} (T : SemType M) (x : M) : Prop :=
  T.pureWf 0#64 x

/-- The four caveat categories of a `c_type_spec` / `rust_type_spec`. -/
inductive CaveatKind where
  | apiRestriction
  | callerTypestate
  | cArithBound
  | partialSpec
  deriving Repr, Inhabited, BEq

/-- Surface tag of a caveat kind (`API_RESTRICTION`, ...). -/
def CaveatKind.tag : CaveatKind → String
  | .apiRestriction => "API_RESTRICTION"
  | .callerTypestate => "CALLER_TYPESTATE"
  | .cArithBound => "C_ARITH_BOUND"
  | .partialSpec => "PARTIAL_SPEC"

/-- One tagged caveat: category, human explanation, and source text of the proposition. -/
structure CaveatClause where
  kind : CaveatKind
  desc : String
  prop : String
  deriving Repr, Inhabited

/-- Metadata of one typed parameter or return value. -/
structure CParamInfo where
  name : String
  mode : String
  ty : String
  deriving Repr, Inhabited

/-- Structured metadata emitted by `c_type_spec f` / `rust_type_spec f` as `f.cTypeInfo`. -/
structure CTypeSpecInfo where
  spec : String
  params : List CParamInfo
  ret : Option CParamInfo
  caveats : List CaveatClause
  env : List String
  untypedRequires : List String
  deriving Repr, Inhabited

/-! ## Value Types and Spatial Scalar Cells -/

/-- Unconstrained register scalar of type `name` (empty spatial footprint; valid only with `Val`). -/
def scalarTy (w : Nat) (name : String) : SemType (BitVec w) :=
  { tyName := name, interp := fun _ _ => emp, pureWf := fun _ _ => True }

/-- Unconstrained boolean value type (valid only with `Val`). -/
def BoolVal : SemType Bool :=
  { tyName := "bool", interp := fun _ _ => emp, pureWf := fun _ _ => True }

abbrev U8 : SemType (BitVec 8) := scalarTy 8 "uint8_t"
abbrev I8 : SemType (BitVec 8) := scalarTy 8 "int8_t"
abbrev U16 : SemType (BitVec 16) := scalarTy 16 "uint16_t"
abbrev I16 : SemType (BitVec 16) := scalarTy 16 "int16_t"
abbrev U32 : SemType (BitVec 32) := scalarTy 32 "uint32_t"
abbrev U64 : SemType (BitVec 64) := scalarTy 64 "uint64_t"
abbrev I32 : SemType (BitVec 32) := scalarTy 32 "int"
abbrev I64 : SemType (BitVec 64) := scalarTy 64 "int64_t"
abbrev SizeT : SemType (BitVec 64) := scalarTy 64 "size_t"
abbrev SSizeT : SemType (BitVec 64) := scalarTy 64 "ssize_t"
abbrev PtrdiffT : SemType (BitVec 64) := scalarTy 64 "ptrdiff_t"

/-- Spatial 1-byte scalar cell `p ↦₈ v`. -/
def U8Cell : SemType (BitVec 8) :=
  { tyName := "uint8_t", interp := fun p v => p ↦₈ v, pureWf := fun _ _ => True }
def I8Cell : SemType (BitVec 8) :=
  { tyName := "int8_t", interp := fun p v => p ↦₈ v, pureWf := fun _ _ => True }

/-- Spatial 2-byte scalar cell `p ↦₁₆ v`. -/
def U16Cell : SemType (BitVec 16) :=
  { tyName := "uint16_t", interp := fun p v => p ↦₁₆ v, pureWf := fun _ _ => True }
def I16Cell : SemType (BitVec 16) :=
  { tyName := "int16_t", interp := fun p v => p ↦₁₆ v, pureWf := fun _ _ => True }

/-- Spatial 4-byte scalar cell `p ↦₃₂ v`. -/
def U32Cell : SemType (BitVec 32) :=
  { tyName := "uint32_t", interp := fun p v => p ↦₃₂ v, pureWf := fun _ _ => True }
def I32Cell : SemType (BitVec 32) :=
  { tyName := "int", interp := fun p v => p ↦₃₂ v, pureWf := fun _ _ => True }

/-- Spatial 8-byte scalar cell `p ↦₆₄ v`. -/
def U64Cell : SemType (BitVec 64) :=
  { tyName := "uint64_t", interp := fun p v => p ↦₆₄ v, pureWf := fun _ _ => True }
def I64Cell : SemType (BitVec 64) :=
  { tyName := "int64_t", interp := fun p v => p ↦₆₄ v, pureWf := fun _ _ => True }
def SizeTCell : SemType (BitVec 64) :=
  { tyName := "size_t", interp := fun p v => p ↦₆₄ v, pureWf := fun _ _ => True }
def SSizeTCell : SemType (BitVec 64) :=
  { tyName := "ssize_t", interp := fun p v => p ↦₆₄ v, pureWf := fun _ _ => True }
def PtrdiffTCell : SemType (BitVec 64) :=
  { tyName := "ptrdiff_t", interp := fun p v => p ↦₆₄ v, pureWf := fun _ _ => True }

/-- Status/return code drawn from the listed values. -/
def StatusCode {w : Nat} (codes : List (BitVec w)) : SemType (BitVec w) :=
  { tyName := "status code", interp := fun _ _ => emp, pureWf := fun _ r => r ∈ codes }

/-- Length register coupled to a byte-slice model `bs`: `n.toNat = bs.length`. -/
def SliceLen {w : Nat} (bs : List (BitVec 8)) : SemType (BitVec w) :=
  { tyName := "size_t (slice length)", interp := fun _ _ => emp,
    pureWf := fun _ n => n.toNat = bs.length }

/-! ## Pointer, Buffer, and String Types -/

/-- Nullable pointer: `none` corresponds to `NULL`, `some m` to a `T` at a non-null address. -/
def OptOwn {M : Type} (T : SemType M) : SemType (Option M) :=
  { tyName := T.tyName ++ " (nullable)",
    interp := fun p om => match om with
      | none => ⌜p = 0#64⌝
      | some m => T.interp p m,
    pureWf := fun p om => match om with
      | none => True
      | some m => p ≠ 0#64 ∧ T.pureWf p m }

/-- Byte buffer `p ↦ₛ bs` (read-write points-to; pair with `SliceLen bs` for the length). -/
def Bytes : SemType (List (BitVec 8)) :=
  { tyName := "uint8_t[]", interp := fun p bs => p ↦ₛ bs, pureWf := fun _ _ => True }

/-- Shared byte slice (`const uint8_t *p`). -/
abbrev ShrSlice8 : SemType (List (BitVec 8)) := Bytes
/-- Mutable byte slice (`uint8_t *p`). -/
abbrev MutSlice8 : SemType (List (BitVec 8)) := Bytes

/-- NUL-terminated C string: `p ↦ₛ (bs ++ [0])` with no interior NUL. -/
def CStr : SemType (List (BitVec 8)) :=
  { tyName := "char * (NUL-terminated)", interp := fun p bs => p ↦ₛ (bs ++ [0#8]),
    pureWf := fun _ bs => 0#8 ∉ bs }

/-- Nullable C string. -/
abbrev OptCStr : SemType (Option (List (BitVec 8))) := OptOwn CStr

/-- Postcondition of an output pointer `T **out`: the slot now holds some `v` representing `m`. -/
def outPtrPost {M : Type} (T : SemType M) (p : BitVec 64) (m : M) : SepProp :=
  ∃∗ v : BitVec 64, ⌜T.pureWf v m⌝ ∗ (p ↦₆₄ v) ∗ T.interp v m

/-- Fallible output-pointer payload `OutPtrOnOk T ok`. -/
def OutPtrOnOk {M : Type} (T : SemType M) (ok : Prop) [Decidable ok] : SemType M :=
  { tyName := T.tyName ++ " (on ok)",
    interp := fun v m => if ok then T.interp v m else emp,
    pureWf := fun v m => if ok then T.pureWf v m else True }

/-- Optional 8-byte output-pointer slot `OptOutPtr T`. -/
def OptOutPtr {M : Type} (T : SemType M) : SemType (Option M) :=
  { tyName := T.tyName ++ " * (out-slot)",
    interp := fun p om => match om with
      | none => memRegion p 8
      | some m => outPtrPost T p m,
    pureWf := fun _ _ => True }

/-- Conditionally-owned pointer `CondOwn T`. -/
def CondOwn {M : Type} (T : SemType M) : SemType (Option M) :=
  { tyName := T.tyName ++ " (cond-own)",
    interp := fun p om => match om with
      | none => emp
      | some m => T.interp p m,
    pureWf := fun p om => match om with
      | none => True
      | some m => T.pureWf p m }

/-- Borrowed interior pointer `InteriorPtr tyName` whose spatial footprint stays in a parent. -/
def InteriorPtr (tyName : String) : SemType (BitVec 64) :=
  { tyName := tyName, interp := fun _ _ => emp, pureWf := fun p target => p = target }

end

/-! ## The `c_type_spec` and `rust_type_spec` Commands -/

meta section Macro

open Lean

/-- Clauses of a `c_type_spec` or `rust_type_spec` declaration. -/
declare_syntax_cat ctyClause
syntax "c_arg " ident " : " ident (term:max)* : ctyClause
syntax "c_arg " ident " : " ident (term:max)* " ⇝ " (term:max)+ : ctyClause
syntax "c_arg " ident " : " ident (term:max)* " ~> " (term:max)+ : ctyClause
syntax "rust_arg " ident " : " ident (term:max)* : ctyClause
syntax "rust_arg " ident " : " ident (term:max)* " ⇝ " (term:max)+ : ctyClause
syntax "rust_arg " ident " : " ident (term:max)* " ~> " (term:max)+ : ctyClause
syntax "c_ret" " : " ident (term:max)* : ctyClause
syntax "rust_ret" " : " ident (term:max)* : ctyClause
syntax "caveat " "[" ident "] " str " : " term : ctyClause
syntax "c_env " term " ⇝ " term : ctyClause
syntax "c_env " term " ~> " term : ctyClause
syntax "c_env " term : ctyClause
syntax "rust_env " term " ⇝ " term : ctyClause
syntax "rust_env " term " ~> " term : ctyClause
syntax "rust_env " term : ctyClause
syntax "c_exists " "(" ident+ " : " term ")" : ctyClause
syntax "rust_exists " "(" ident+ " : " term ")" : ctyClause
syntax "c_stack " term:max : ctyClause
syntax "rust_stack " term:max : ctyClause
syntax specClause : ctyClause

private def stxText (s : Syntax) : String :=
  let raw := (s.reprint.getD (toString s)).toList
  let step := fun (acc : List Char × Bool) (c : Char) =>
    if c.isWhitespace then (acc.1, true)
    else if acc.2 && !acc.1.isEmpty then (c :: ' ' :: acc.1, false) else (c :: acc.1, false)
  String.ofList (raw.foldl step ([], false)).1.reverse

private def strLit (s : String) : Term := Syntax.mkStrLit s

private structure Lowered where
  preWf : Array Term := #[]
  pre : Array Term := #[]
  postWf : Array Term := #[]
  post : Array Term := #[]
  mode : String
  ty : String

private def checkNotValueOnlyScalarAux (mode : Ident) (T : Term) : Nat → MacroM Unit
  | 0 => pure ()
  | fuel + 1 => do
    let checkIdent (id : Ident) : MacroM Unit := do
      let base := id.getId.eraseMacroScopes.getString!
      match base with
      | "U8" | "I8" | "U16" | "I16" | "U32" | "I32" | "U64" | "I64"
      | "SizeT" | "SSizeT" | "PtrdiffT" | "BoolVal" =>
        Macro.throwErrorAt T
          s!"c_type_spec: value-only scalar type '{stxText T}' has an empty spatial footprint (`emp`) \
            and cannot be used with pointer mode '{mode.getId}'; use '{base}Cell' \
            (e.g. `U32Cell`, `U64Cell`, `SizeTCell`) for memory cells or `Val {stxText T}` for register values"
      | "scalarTy" | "StatusCode" | "SliceLen" =>
        Macro.throwErrorAt T
          s!"c_type_spec: value-only scalar type '{stxText T}' has an empty spatial footprint (`emp`) \
            and cannot be used with pointer mode '{mode.getId}'; use `Val {stxText T}` or a spatial `SemType`"
      | _ => pure ()
    match T with
    | `($id:ident) => checkIdent id
    | `(($inner:term)) => checkNotValueOnlyScalarAux mode inner fuel
    | `($fn:ident $args*) =>
      checkIdent fn
      let fnBase := fn.getId.eraseMacroScopes.getString!
      if fnBase ∈ ["OptOwn", "CondOwn", "OutPtrOnOk", "OptOutPtr"] && !args.isEmpty then
        let arg0 : Term := ⟨args[0]!.raw⟩
        checkNotValueOnlyScalarAux mode arg0 fuel
    | _ => pure ()

private def checkNotValueOnlyScalar (mode : Ident) (T : Term) : MacroM Unit :=
  checkNotValueOnlyScalarAux mode T 16

private def lowerParam (x : Term) (mode : Ident) (args posts : Array Term) (isRet : Bool) :
    MacroM Lowered := do
  let m := mode.getId.toString
  let bad {α} : MacroM α := Macro.throwErrorAt mode
    s!"unsupported c_type_spec mode '{m}' with {args.size} argument(s) and {posts.size} post \
      argument(s); expected `Own T m`, `ShrRef T m`, `MutRef T m ⇝ m'`, \
      `UninitSlot n ⇝ T m'`, `OutPtr T m`, or `Val T`"
  if isRet then
    match m, args, posts with
    | "Own", #[T, mv], #[] =>
      checkNotValueOnlyScalar mode T
      return { postWf := #[← `(Specs.Dsl.CType.SemType.pureWf $T $x $mv)],
               post := #[← `(Specs.Dsl.CType.SemType.interp $T $x $mv)],
               mode := m, ty := stxText T }
    | "ShrRef", #[T, mv], #[]
    | "MutRef", #[T, mv], #[] =>
      checkNotValueOnlyScalar mode T
      return { postWf := #[← `(Specs.Dsl.CType.SemType.pureWf $T $x $mv)], mode := m, ty := stxText T }
    | "Val", #[T], #[] =>
      return { postWf := #[← `(Specs.Dsl.CType.SemType.valWf $T $x)], mode := m, ty := stxText T }
    | "Val", #[T, expected], #[] =>
      return { postWf := #[← `(Specs.Dsl.CType.SemType.valWf $T $x), ← `($x = $expected)],
               mode := m, ty := stxText T }
    | _, _, _ =>
      Macro.throwErrorAt mode
        s!"c_ret/rust_ret supports only `Own T m`, `ShrRef T m`, `MutRef T m`, `Val T`, and `Val T expected` (got '{m}')"
  match m, args, posts with
  | "Own", #[T, mv], #[] =>
    checkNotValueOnlyScalar mode T
    return { preWf := #[← `(Specs.Dsl.CType.SemType.pureWf $T $x $mv)],
             pre := #[← `(Specs.Dsl.CType.SemType.interp $T $x $mv)],
             mode := m, ty := stxText T }
  | "ShrRef", #[T, mv], #[] =>
    checkNotValueOnlyScalar mode T
    let sp ← `(Specs.Dsl.CType.SemType.interp $T $x $mv)
    return { preWf := #[← `(Specs.Dsl.CType.SemType.pureWf $T $x $mv)], pre := #[sp], post := #[sp],
             mode := m, ty := stxText T }
  | "MutRef", #[T, mv], #[mv'] =>
    checkNotValueOnlyScalar mode T
    return { preWf := #[← `(Specs.Dsl.CType.SemType.pureWf $T $x $mv)],
             pre := #[← `(Specs.Dsl.CType.SemType.interp $T $x $mv)],
             postWf := #[← `(Specs.Dsl.CType.SemType.pureWf $T $x $mv')],
             post := #[← `(Specs.Dsl.CType.SemType.interp $T $x $mv')],
             mode := m, ty := stxText T }
  | "UninitSlot", #[n], #[T, mv'] =>
    checkNotValueOnlyScalar mode T
    return { pre := #[← `(Specs.Dsl.memRegion $x $n)],
             postWf := #[← `(Specs.Dsl.CType.SemType.pureWf $T $x $mv')],
             post := #[← `(Specs.Dsl.CType.SemType.interp $T $x $mv')], mode := m,
             ty := s!"{stxText n} bytes ⇝ {stxText T}" }
  | "OutPtr", #[T, mv], #[] =>
    checkNotValueOnlyScalar mode T
    return { pre := #[← `(Specs.Dsl.memRegion $x 8)],
             post := #[← `(Specs.Dsl.CType.outPtrPost $T $x $mv)],
             mode := m, ty := stxText T }
  | "Val", #[T], #[] =>
    return { preWf := #[← `(Specs.Dsl.CType.SemType.valWf $T $x)], mode := m, ty := stxText T }
  | _, _, _ => bad

private def caveatKindOf (tag : Ident) : MacroM (Term × String) := do
  match tag.getId.toString with
  | "API_RESTRICTION" => return (← `(Specs.Dsl.CType.CaveatKind.apiRestriction), "API_RESTRICTION")
  | "CALLER_TYPESTATE" => return (← `(Specs.Dsl.CType.CaveatKind.callerTypestate), "CALLER_TYPESTATE")
  | "C_ARITH_BOUND" => return (← `(Specs.Dsl.CType.CaveatKind.cArithBound), "C_ARITH_BOUND")
  | "PARTIAL_SPEC" => return (← `(Specs.Dsl.CType.CaveatKind.partialSpec), "PARTIAL_SPEC")
  | t =>
    Macro.throwErrorAt tag s!"unknown caveat tag '{t}'; expected API_RESTRICTION, CALLER_TYPESTATE, C_ARITH_BOUND, or PARTIAL_SPEC"

private def registerParamNames (bs : Array (TSyntax `abiParamBinder)) : Array Name := Id.run do
  let mut out := #[]
  for b in bs do
    match b with
    | `(abiParamBinder| ($tag:ident $[$xs:ident]* : $ty:term)) =>
      if !((tag.getId == `ctx || tag.getId == `context) && !xs.isEmpty) then
        let isBase := match ty with
          | `($t:ident) => t.getId == `base
          | _ => false
        if !isBase then
          for x in #[tag] ++ xs do out := out.push x.getId
    | `(abiParamBinder| ($x:ident : $_ty:term @ $_r:term)) => out := out.push x.getId
    | `(abiParamBinder| ($x:ident : $ty:term)) =>
      let skip := match ty with
        | `($t:ident) => t.getId == `base || t.getId == `sp
        | _ => false
      if !skip then out := out.push x.getId
    | _ => pure ()
  return out

private def mkSepConj (ps : Array Term) (sps : Array Term) : MacroM Term := do
  let mut atoms := sps
  if !ps.isEmpty then
    let mut p := ps.back!
    for q in (ps.pop).reverse do p ← `($q ∧ $p)
    atoms := #[← `(Specs.Dsl.SepProp.pure $p)] ++ atoms
  if atoms.isEmpty then return ← `(Specs.Dsl.SepProp.emp)
  let mut acc := atoms.back!
  for a in (atoms.pop).reverse do acc ← `(Specs.Dsl.SepProp.sepConj $a $acc)
  return acc

/-- Expand a `c_type_spec` or `rust_type_spec` into a `Specs.Dsl.Spec` plus `<name>.cTypeInfo`. -/
def expandCTypeSpec (isAbbrev : Bool) (doc? : Option (TSyntax `Lean.Parser.Command.docComment))
    (name : Ident) (bs : Array (TSyntax `abiParamBinder)) (ret? : Option (TSyntax `abiRetSpec))
    (cs : Array (TSyntax `ctyClause)) : MacroM Syntax := do
  let retId? : Option Ident ← match ret? with
    | some r => match r with
      | `(abiRetSpec| : ($rid:ident : $_t:term @ $_r:term)) => pure (some rid)
      | `(abiRetSpec| : ($rid:ident : $_t:term)) => pure (some rid)
      | _ => pure none
    | none => pure none
  let regNames := registerParamNames bs
  let mut typed : Array Name := #[]
  let mut lowered : Array Lowered := #[]
  let mut paramInfos : Array Term := #[]
  let mut retLowered? : Option Lowered := none
  let mut retInfo? : Option Term := none
  let mut caveatConds : Array Term := #[]
  let mut caveatInfos : Array Term := #[]
  let mut envInfos : Array Term := #[]
  let mut untypedInfos : Array Term := #[]
  let mut exists_ : Array (Ident × Term) := #[]
  let mut userEnsures : Array Term := #[]
  let mut userEnsuresPure : Array Term := #[]
  let mut passthrough : Array (TSyntax `specClause) := #[]
  let mut stackPre : Array Term := #[]
  let mut stackPost : Array Term := #[]
  let hasExists := cs.any fun c => match c with
    | `(ctyClause| c_exists ($_xs:ident* : $_ty:term)) => true
    | `(ctyClause| rust_exists ($_xs:ident* : $_ty:term)) => true
    | _ => false
  for c in cs do
    match c with
    | `(ctyClause| c_arg $x:ident : $mode:ident $args:term* ⇝ $posts:term*)
    | `(ctyClause| c_arg $x:ident : $mode:ident $args:term* ~> $posts:term*)
    | `(ctyClause| rust_arg $x:ident : $mode:ident $args:term* ⇝ $posts:term*)
    | `(ctyClause| rust_arg $x:ident : $mode:ident $args:term* ~> $posts:term*) =>
      if typed.contains x.getId then Macro.throwErrorAt x s!"duplicate arg clause for '{x.getId}'"
      typed := typed.push x.getId
      let l ← lowerParam x mode args posts false
      lowered := lowered.push l
      paramInfos := paramInfos.push
        (← `(Specs.Dsl.CType.CParamInfo.mk $(strLit x.getId.toString) $(strLit l.mode) $(strLit l.ty)))
    | `(ctyClause| c_arg $x:ident : $mode:ident $args:term*)
    | `(ctyClause| rust_arg $x:ident : $mode:ident $args:term*) =>
      if typed.contains x.getId then Macro.throwErrorAt x s!"duplicate arg clause for '{x.getId}'"
      typed := typed.push x.getId
      let l ← lowerParam x mode args #[] false
      lowered := lowered.push l
      paramInfos := paramInfos.push
        (← `(Specs.Dsl.CType.CParamInfo.mk $(strLit x.getId.toString) $(strLit l.mode) $(strLit l.ty)))
    | `(ctyClause| c_ret : $mode:ident $args:term*)
    | `(ctyClause| rust_ret : $mode:ident $args:term*) =>
      let some rid := retId?
        | Macro.throwErrorAt c "c_ret/rust_ret requires a named return in the header, e.g. `: (ret : u64)`"
      if retLowered?.isSome then Macro.throwErrorAt c "duplicate ret clause"
      let l ← lowerParam rid mode args #[] true
      retLowered? := some l
      retInfo? := some
        (← `(Specs.Dsl.CType.CParamInfo.mk $(strLit rid.getId.toString) $(strLit l.mode) $(strLit l.ty)))
    | `(ctyClause| caveat [$tag:ident] $desc:str : $p:term) =>
      let (kindTerm, _) ← caveatKindOf tag
      caveatConds := caveatConds.push p
      caveatInfos := caveatInfos.push
        (← `(Specs.Dsl.CType.CaveatClause.mk $kindTerm $desc $(strLit (stxText p))))
    | `(ctyClause| c_env $r:term ⇝ $r':term)
    | `(ctyClause| c_env $r:term ~> $r':term)
    | `(ctyClause| rust_env $r:term ⇝ $r':term)
    | `(ctyClause| rust_env $r:term ~> $r':term) =>
      passthrough := passthrough.push (← `(specClause| requires $r))
      if !hasExists then passthrough := passthrough.push (← `(specClause| ensures $r'))
      else userEnsures := userEnsures.push r'
      envInfos := envInfos.push (strLit s!"{stxText r} ⇝ {stxText r'}")
    | `(ctyClause| c_env $r:term)
    | `(ctyClause| rust_env $r:term) =>
      passthrough := passthrough.push (← `(specClause| preserves $r))
      envInfos := envInfos.push (strLit (stxText r))
    | `(ctyClause| c_exists ($xs:ident* : $ty:term))
    | `(ctyClause| rust_exists ($xs:ident* : $ty:term)) =>
      for x in xs do exists_ := exists_.push (x, ty)
    | `(ctyClause| c_stack $n:term)
    | `(ctyClause| rust_stack $n:term) =>
      let s0sp := mkIdent `s0.sp
      let sfsp := mkIdent `sf.sp
      stackPre := stackPre.push (← `(Specs.Dsl.stackFrameAt $s0sp $n))
      stackPost := stackPost.push (← `(Specs.Dsl.stackFrameAt $sfsp $n))
      envInfos := envInfos.push (strLit s!"stack frame: {stxText n} bytes below sp")
    | `(ctyClause| $sc:specClause) =>
      match sc with
      | `(specClause| requires_cond $_) | `(specClause| requires_pure $_)
      | `(specClause| guard $_) =>
        Macro.throwErrorAt sc "c_type_spec: extra pure preconditions must be tagged \
          `caveat [API_RESTRICTION|CALLER_TYPESTATE|C_ARITH_BOUND|PARTIAL_SPEC] \"why\" : P`"
      | `(specClause| preserves $_) =>
        Macro.throwErrorAt sc "c_type_spec: use `c_arg`/`rust_arg x : ShrRef T m` for typed arguments or \
          `c_env`/`rust_env R` for environment resources instead of `preserves`"
      | `(specClause| panics_when $_) | `(specClause| on_exit $_)
      | `(specClause| on_exit $_ => $_) =>
        Macro.throwErrorAt sc "c_type_spec: panics_when/on_exit clauses are not supported"
      | `(specClause| on_panic $r) =>
        caveatInfos := caveatInfos.push
          (← `(Specs.Dsl.CType.CaveatClause.mk Specs.Dsl.CType.CaveatKind.apiRestriction
            "non-local exit / panic path (on_panic)" $(strLit (stxText r))))
        passthrough := passthrough.push sc
      | `(specClause| requires $r) =>
        untypedInfos := untypedInfos.push (strLit (stxText r))
        passthrough := passthrough.push sc
      | `(specClause| ensures $r) =>
        if !hasExists then passthrough := passthrough.push sc
        else userEnsures := userEnsures.push r
      | `(specClause| ensures_pure $p) =>
        if !hasExists then passthrough := passthrough.push sc
        else userEnsuresPure := userEnsuresPure.push p
      | _ => passthrough := passthrough.push sc
    | _ => Macro.throwUnsupported
  for n in regNames do
    if !typed.contains n then
      Macro.throwErrorAt name s!"c_type_spec: register parameter '{n}' has no `c_arg`/`rust_arg {n} : <Mode> <Type> ...` clause"
  for n in typed do
    if !regNames.contains n then
      Macro.throwErrorAt name s!"c_type_spec: arg '{n}' does not name a register parameter of the header"
  let all := lowered ++ (retLowered?.map (#[·])).getD #[]
  let mut clauses : Array (TSyntax `specClause) := #[]
  for w in (lowered.flatMap (·.preWf)) ++ caveatConds do
    clauses := clauses.push (← `(specClause| requires_cond $w))
  for r in lowered.flatMap (·.pre) ++ stackPre do
    clauses := clauses.push (← `(specClause| requires $r))
  let postWf := all.flatMap (·.postWf)
  let postSp := all.flatMap (·.post)
  if !hasExists then
    for w in postWf do clauses := clauses.push (← `(specClause| ensures_pure $w))
    for r in postSp ++ stackPost do clauses := clauses.push (← `(specClause| ensures $r))
  else
    let mut body ← mkSepConj (postWf ++ userEnsuresPure) (postSp ++ userEnsures ++ stackPost)
    for (x, ty) in exists_.reverse do body ← `(Specs.Dsl.SepProp.sepExists (fun ($x:ident : $ty) => $body))
    clauses := clauses.push (← `(specClause| ensures $body))
  clauses := clauses ++ passthrough
  let specCmd ← expandSpecDecl isAbbrev doc? name bs ret? clauses
  let infoName := mkIdent (name.getId ++ `cTypeInfo)
  let retTerm ← match retInfo? with
    | some r => `(some $r)
    | none => `(none)
  let infoCmd ← `(command|
    /-- `c_type_spec` / `rust_type_spec` metadata (typed parameters and tagged caveats). -/
    def $infoName : Specs.Dsl.CType.CTypeSpecInfo :=
      Specs.Dsl.CType.CTypeSpecInfo.mk $(strLit name.getId.toString) [$paramInfos,*] $retTerm
        [$caveatInfos,*] [$envInfos,*] [$untypedInfos,*])
  return mkNullNode #[specCmd, infoCmd]

/-- Semantic C type judgement that lowers to `c_spec` and `<name>.cTypeInfo`. -/
syntax (docComment)? ("abbrev ")? "c_type_spec " ident
    (abiParamBinder)* (abiRetSpec)? ("where")? (ctyClause)* : command

/-- Semantic Rust FFI type judgement that lowers to `rust_spec` and `<name>.cTypeInfo`. -/
syntax (docComment)? ("abbrev ")? "rust_type_spec " ident
    (abiParamBinder)* (abiRetSpec)? ("where")? (ctyClause)* : command

macro_rules
  | `($[$doc?:docComment]? c_type_spec $name:ident $[$bs:abiParamBinder]* $[$ret?:abiRetSpec]? $[where]? $[$cs:ctyClause]*) =>
    expandCTypeSpec false doc? name bs ret? cs
  | `($[$doc?:docComment]? abbrev c_type_spec $name:ident $[$bs:abiParamBinder]* $[$ret?:abiRetSpec]? $[where]? $[$cs:ctyClause]*) =>
    expandCTypeSpec true doc? name bs ret? cs
  | `($[$doc?:docComment]? rust_type_spec $name:ident $[$bs:abiParamBinder]* $[$ret?:abiRetSpec]? $[where]? $[$cs:ctyClause]*) =>
    expandCTypeSpec false doc? name bs ret? cs
  | `($[$doc?:docComment]? abbrev rust_type_spec $name:ident $[$bs:abiParamBinder]* $[$ret?:abiRetSpec]? $[where]? $[$cs:ctyClause]*) =>
    expandCTypeSpec true doc? name bs ret? cs

end Macro

end Specs.Dsl.CType
