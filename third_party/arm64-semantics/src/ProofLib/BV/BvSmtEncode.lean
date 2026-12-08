/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.BvSmtLemmas
public meta import Lean
public meta import ProofLib.BV.BvSmtLemmas

/-!
# Proof-Carrying `QF_UFBVLIA` Encoder & JSON Certificate Parser (`ProofLib.BV.BvSmtEncode`)

- **Layer / Role**: Untrusted proof-automation frontend (`ProofLib:Proof`, zero TCB edits,
  strictly `[propext, Classical.choice, Quot.sound]`).
- **Purpose**:
  1. Parses the JSON `ProofCert` emitted by `tools/bv-smt --proof --proof-format json`.
  2. Encodes a Lean goal (hypotheses + negated target) into SMT-LIB2 while maintaining an exact
     proof-carrying correspondence between every Lean assertion and its canonical `bv-smt` term.
-/

set_option autoImplicit false

public meta section

namespace ProofLib.BV.BvSmt

open Lean Meta Elab Tactic

/-! ## 1. Proof Certificate Data Types (Mirroring `tools/bv-smt/src/proof.rs`) -/

inductive CertSort where
  | bool
  | int
  | bv (w : Nat)
  deriving BEq, Repr, Inhabited

structure CertLit where
  term : Nat
  pos : Bool
  deriving BEq, Hashable, Repr, Inhabited

def CertLit.invert (l : CertLit) : CertLit := { l with pos := !l.pos }

inductive CertTermKind where
  | boolConst (b : Bool)
  | intConst (n : Int)
  | bvConst (width : Nat) (val : Nat)
  | var (name : String) (sort : CertSort)
  | ufApp (name : String) (args : Array Nat) (sort : CertSort)
  | not (a : Nat)
  | and (xs : Array Nat)
  | or (xs : Array Nat)
  | implies (a b : Nat)
  | xor (a b : Nat)
  | eq (a b : Nat)
  | ite (cond thenBr elseBr : Nat)
  | intAdd (xs : Array Nat)
  | intSub (a b : Nat)
  | intNeg (a : Nat)
  | intMul (xs : Array Nat)
  | intDiv (a b : Nat)
  | intMod (a b : Nat)
  | intLt (a b : Nat)
  | intLe (a b : Nat)
  | bvAdd (a b : Nat)
  | bvSub (a b : Nat)
  | bvNeg (a : Nat)
  | bvMul (a b : Nat)
  | bvUDiv (a b : Nat)
  | bvURem (a b : Nat)
  | bvSDiv (a b : Nat)
  | bvSRem (a b : Nat)
  | bvSMod (a b : Nat)
  | bvAnd (a b : Nat)
  | bvOr (a b : Nat)
  | bvXor (a b : Nat)
  | bvNot (a : Nat)
  | bvShl (a b : Nat)
  | bvLShr (a b : Nat)
  | bvAShr (a b : Nat)
  | bvConcat (a b : Nat)
  | bvExtract (hi lo x : Nat)
  | bvZeroExt (k x : Nat)
  | bvSignExt (k x : Nat)
  | bvRotL (r x : Nat)
  | bvRotR (r x : Nat)
  | bvULt (a b : Nat)
  | bvULe (a b : Nat)
  | bvSLt (a b : Nat)
  | bvSLe (a b : Nat)
  | bv2Nat (a : Nat)
  | int2Bv (width x : Nat)
  deriving Repr, Inhabited

inductive CertEufStep where
  | refl (t : Nat)
  | assumedEq (lhs rhs : Nat)
  | symm (idx : Nat)
  | trans (i j : Nat)
  | cong (lhs rhs : Nat) (argSteps : Array Nat)
  deriving Repr, Inhabited

inductive CertRule where
  | assume (assertIdx : Nat)
  | rup (hints : Array Nat)
  | boolAxiom (kind : String) (idx? : Option Nat) (term : Nat)
  | eufConflict (steps : Array CertEufStep)
  | modLin (lhs rhs width : Nat)
  | bitwiseEq (lhs rhs width : Nat)
  | bitSlice (lhs rhs width : Nat)
  | knownBitsDisjoint (orTerm addTerm width : Nat) (alignHyps : Array (Nat × Nat × CertLit))
  | knownBitsLeaf (term width : Nat) (alignHyps : Array (Nat × Nat × CertLit))
  | bvRewrite (rule : String) (term : Nat)
  | liaFarkas (mults : Array Int)
  | intDivModEuclid (dividend : Nat) (divisor : Int)
  | intSplit (expr : Nat) (bound : Int)
  | intTrichotomy (lhs rhs : Nat)
  | bvBitblastLeaf
  deriving Repr, Inhabited

structure CertStep where
  id : Nat
  clause : Array CertLit
  rule : CertRule
  deriving Repr, Inhabited

structure ProofCert where
  terms : Array (Nat × CertSort × CertTermKind)
  asserts : Array Nat
  steps : Array CertStep
  deriving Repr, Inhabited

/-! ## 2. JSON Certificate Parser -/

private def parseIntStr (s : String) : Except String Int := do
  let s := s.trimAscii.toString
  if s.startsWith "-" then
    match (s.drop 1).toNat? with
    | some n => return -(Int.ofNat n)
    | none => throw s!"invalid negative Int: {s}"
  else
    match s.toNat? with
    | some n => return Int.ofNat n
    | none => throw s!"invalid Int: {s}"

private def parseNatStr (s : String) : Except String Nat := do
  match s.trimAscii.toString.toNat? with
  | some n => return n
  | none => throw s!"invalid Nat: {s}"

private def jNat (j : Json) : Except String Nat := j.getNat?

private def jStr (j : Json) : Except String String := j.getStr?

private def jArr (j : Json) : Except String (Array Json) := j.getArr?

private def jField (j : Json) (k : String) : Except String Json := j.getObjVal? k

private def parseSort (j : Json) : Except String CertSort := do
  match j with
  | .str "Bool" => return .bool
  | .str "Int" => return .int
  | .obj m =>
    if let some w := m.get? "Bv" then
      return .bv (← jNat w)
    throw s!"unknown sort object: {j}"
  | _ => throw s!"unknown sort: {j}"

private def parseLit (j : Json) : Except String CertLit := do
  return { term := ← jNat (← jField j "term"), pos := ← (← jField j "pos").getBool? }

private def parsePairNat (j : Json) : Except String (Nat × Nat) := do
  let a ← jArr j
  if a.size != 2 then throw s!"expected 2-element array: {j}"
  return (← jNat a[0]!, ← jNat a[1]!)

private def parseArrNat (j : Json) : Except String (Array Nat) := do
  (← jArr j).mapM jNat

private def parseTermKind (j : Json) : Except String CertTermKind := do
  let .obj m := j | throw s!"expected term kind object: {j}"
  let some (k, v) := m.toList.head? | throw s!"empty term kind object"
  match k with
  | "BoolConst" => return .boolConst (← v.getBool?)
  | "IntConst" => return .intConst (← parseIntStr (← jStr v))
  | "BvConst" =>
    return .bvConst (← jNat (← jField v "width")) (← parseNatStr (← jStr (← jField v "val")))
  | "Var" =>
    return .var (← jStr (← jField v "name")) (← parseSort (← jField v "sort"))
  | "UfApp" =>
    return .ufApp (← jStr (← jField v "name")) (← parseArrNat (← jField v "args"))
      (← parseSort (← jField v "sort"))
  | "Not" => return .not (← jNat v)
  | "And" => return .and (← parseArrNat v)
  | "Or" => return .or (← parseArrNat v)
  | "Implies" => let (a, b) ← parsePairNat v; return .implies a b
  | "Xor" => let (a, b) ← parsePairNat v; return .xor a b
  | "Eq" => let (a, b) ← parsePairNat v; return .eq a b
  | "Ite" =>
    return .ite (← jNat (← jField v "cond")) (← jNat (← jField v "then_br"))
      (← jNat (← jField v "else_br"))
  | "IntAdd" => return .intAdd (← parseArrNat v)
  | "IntSub" => let (a, b) ← parsePairNat v; return .intSub a b
  | "IntNeg" => return .intNeg (← jNat v)
  | "IntMul" => return .intMul (← parseArrNat v)
  | "IntDiv" => let (a, b) ← parsePairNat v; return .intDiv a b
  | "IntMod" => let (a, b) ← parsePairNat v; return .intMod a b
  | "IntLt" => let (a, b) ← parsePairNat v; return .intLt a b
  | "IntLe" => let (a, b) ← parsePairNat v; return .intLe a b
  | "BvAdd" => let (a, b) ← parsePairNat v; return .bvAdd a b
  | "BvSub" => let (a, b) ← parsePairNat v; return .bvSub a b
  | "BvNeg" => return .bvNeg (← jNat v)
  | "BvMul" => let (a, b) ← parsePairNat v; return .bvMul a b
  | "BvUDiv" => let (a, b) ← parsePairNat v; return .bvUDiv a b
  | "BvURem" => let (a, b) ← parsePairNat v; return .bvURem a b
  | "BvSDiv" => let (a, b) ← parsePairNat v; return .bvSDiv a b
  | "BvSRem" => let (a, b) ← parsePairNat v; return .bvSRem a b
  | "BvSMod" => let (a, b) ← parsePairNat v; return .bvSMod a b
  | "BvAnd" => let (a, b) ← parsePairNat v; return .bvAnd a b
  | "BvOr" => let (a, b) ← parsePairNat v; return .bvOr a b
  | "BvXor" => let (a, b) ← parsePairNat v; return .bvXor a b
  | "BvNot" => return .bvNot (← jNat v)
  | "BvShl" => let (a, b) ← parsePairNat v; return .bvShl a b
  | "BvLShr" => let (a, b) ← parsePairNat v; return .bvLShr a b
  | "BvAShr" => let (a, b) ← parsePairNat v; return .bvAShr a b
  | "BvConcat" => let (a, b) ← parsePairNat v; return .bvConcat a b
  | "BvExtract" =>
    return .bvExtract (← jNat (← jField v "hi")) (← jNat (← jField v "lo")) (← jNat (← jField v "x"))
  | "BvZeroExt" => return .bvZeroExt (← jNat (← jField v "k")) (← jNat (← jField v "x"))
  | "BvSignExt" => return .bvSignExt (← jNat (← jField v "k")) (← jNat (← jField v "x"))
  | "BvRotL" => return .bvRotL (← jNat (← jField v "r")) (← jNat (← jField v "x"))
  | "BvRotR" => return .bvRotR (← jNat (← jField v "r")) (← jNat (← jField v "x"))
  | "BvULt" => let (a, b) ← parsePairNat v; return .bvULt a b
  | "BvULe" => let (a, b) ← parsePairNat v; return .bvULe a b
  | "BvSLt" => let (a, b) ← parsePairNat v; return .bvSLt a b
  | "BvSLe" => let (a, b) ← parsePairNat v; return .bvSLe a b
  | "Bv2Nat" => return .bv2Nat (← jNat v)
  | "Int2Bv" => return .int2Bv (← jNat (← jField v "width")) (← jNat (← jField v "x"))
  | other => throw s!"unknown TermKind: {other}"

private def parseEufStep (j : Json) : Except String CertEufStep := do
  let .obj m := j | throw s!"expected EufStep object: {j}"
  let some (k, v) := m.toList.head? | throw s!"empty EufStep object"
  match k with
  | "Refl" => return .refl (← jNat v)
  | "AssumedEq" => return .assumedEq (← jNat (← jField v "lhs")) (← jNat (← jField v "rhs"))
  | "Symm" => return .symm (← jNat v)
  | "Trans" => let (i, j) ← parsePairNat v; return .trans i j
  | "Cong" =>
    return .cong (← jNat (← jField v "lhs")) (← jNat (← jField v "rhs"))
      (← parseArrNat (← jField v "arg_steps"))
  | other => throw s!"unknown EufStep: {other}"

private def parseAlignHyp (j : Json) : Except String (Nat × Nat × CertLit) := do
  let a ← jArr j
  if a.size != 3 then throw s!"expected 3-element align_hyp: {j}"
  return (← jNat a[0]!, ← jNat a[1]!, ← parseLit a[2]!)

private def parseRule (j : Json) : Except String CertRule := do
  match j with
  | .str "BvBitblastLeaf" => return .bvBitblastLeaf
  | .obj m =>
    let some (k, v) := m.toList.head? | throw s!"empty rule object"
    match k with
    | "Assume" => return .assume (← jNat (← jField v "assert_idx"))
    | "Rup" => return .rup (← parseArrNat (← jField v "hints"))
    | "BoolAxiom" =>
      let term ← jNat (← jField v "term")
      let kj ← jField v "kind"
      match kj with
      | .str s => return .boolAxiom s none term
      | .obj km =>
        let some (kk, kv) := km.toList.head? | throw s!"empty BoolAxiom kind"
        return .boolAxiom kk (some (← jNat (← jField kv "idx"))) term
      | _ => throw s!"invalid BoolAxiom kind: {kj}"
    | "EufConflict" =>
      let steps ← (← jArr (← jField v "steps")).mapM parseEufStep
      return .eufConflict steps
    | "ModLin" =>
      return .modLin (← jNat (← jField v "lhs")) (← jNat (← jField v "rhs"))
        (← jNat (← jField v "width"))
    | "BitwiseEq" =>
      return .bitwiseEq (← jNat (← jField v "lhs")) (← jNat (← jField v "rhs"))
        (← jNat (← jField v "width"))
    | "BitSlice" =>
      return .bitSlice (← jNat (← jField v "lhs")) (← jNat (← jField v "rhs"))
        (← jNat (← jField v "width"))
    | "KnownBitsDisjoint" =>
      let hyps ← (← jArr (← jField v "align_hyps")).mapM parseAlignHyp
      return .knownBitsDisjoint (← jNat (← jField v "or_term"))
        (← jNat (← jField v "add_term")) (← jNat (← jField v "width")) hyps
    | "KnownBitsLeaf" =>
      let hyps ← (← jArr (← jField v "align_hyps")).mapM parseAlignHyp
      return .knownBitsLeaf (← jNat (← jField v "term")) (← jNat (← jField v "width")) hyps
    | "BvRewrite" =>
      return .bvRewrite (← jStr (← jField v "rule")) (← jNat (← jField v "term"))
    | "LiaFarkas" =>
      let mults ← (← jArr (← jField v "mults")).mapM (fun x => do parseIntStr (← jStr x))
      return .liaFarkas mults
    | "IntDivModEuclid" =>
      return .intDivModEuclid (← jNat (← jField v "dividend"))
        (← parseIntStr (← jStr (← jField v "divisor")))
    | "IntSplit" =>
      return .intSplit (← jNat (← jField v "expr")) (← parseIntStr (← jStr (← jField v "bound")))
    | "IntTrichotomy" =>
      return .intTrichotomy (← jNat (← jField v "lhs")) (← jNat (← jField v "rhs"))
    | other => throw s!"unknown ProofRule: {other}"
  | _ => throw s!"invalid ProofRule json: {j}"

/-- Parse a JSON certificate emitted by `bv-smt --proof --proof-format json`. -/
def parseProofCert (jsonStr : String) : Except String ProofCert := do
  let j ← Json.parse jsonStr
  let termsJson ← jArr (← jField j "terms")
  let terms ← termsJson.mapM fun tj => do
    let a ← jArr tj
    if a.size != 3 then throw s!"expected 3-tuple term entry: {tj}"
    return (← jNat a[0]!, ← parseSort a[1]!, ← parseTermKind a[2]!)
  let asserts ← parseArrNat (← jField j "asserts")
  let stepsJson ← jArr (← jField j "steps")
  let steps ← stepsJson.mapM fun sj => do
    return {
      id := ← jNat (← jField sj "id")
      clause := ← (← jArr (← jField sj "clause")).mapM parseLit
      rule := ← parseRule (← jField sj "rule")
    }
  return { terms, asserts, steps }

/-! ## 3. Proof-Carrying Lean -> SMT-LIB2 Encoder -/

structure EncodedGoal where
  script : String
  varExprs : Std.HashMap String (Expr × CertSort)
  ufExprs : Std.HashMap String Expr
  /-- For each SMT assertion index `i`, `(leanProp, proof : leanProp)` in the `False` goal context. -/
  asserts : Array (Expr × Expr)
  /-- True if encoding abstracted any unsupported term/operation into an opaque fresh variable or
      uninterpreted constant, so a solver `sat` model may be spurious. -/
  hasAbstractedTerms : Bool := false

private structure EncState where
  decls : Array String := #[]
  assertStrs : Array String := #[]
  assertProofs : Array (Expr × Expr) := #[]
  varExprs : Std.HashMap String (Expr × CertSort) := {}
  exprToVar : Std.HashMap Expr String := {}
  ufExprs : Std.HashMap String Expr := {}
  fnToUf : Std.HashMap Expr (String × Array CertSort × CertSort) := {}
  nextId : Nat := 0
  hasAbstractedTerms : Bool := false

private abbrev EncM := StateRefT EncState MetaM

private def sortToSmt : CertSort → String
  | .bool => "Bool"
  | .int => "Int"
  | .bv w => s!"(_ BitVec {w})"

private def intLitToSmt (n : Int) : String :=
  if n < 0 then s!"(- {n.natAbs})" else s!"{n}"

private def bvLitToSmt (w n : Nat) : String :=
  s!"(_ bv{n % (2 ^ w)} {w})"

private def mkIntLitExpr (n : Int) : Expr :=
  if n ≥ 0 then
    mkApp (mkConst ``Int.ofNat) (mkNatLit n.toNat)
  else
    mkApp (mkConst ``Int.negSucc) (mkNatLit (n.natAbs - 1))

private def mkBvLitExpr (w n : Nat) : Expr :=
  mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit w) (mkNatLit (n % (2 ^ w)))

private def getNatVal? (e : Expr) : MetaM (Option Nat) := do
  if let some n ← getNatValue? e then
    return some n
  getNatValue? (← whnf e)

private def getBitVecWidth? (ty : Expr) : MetaM (Option Nat) := do
  let ty ← whnf ty
  if ty.isAppOfArity ``BitVec 1 then
    return ← getNatVal? (ty.getArg! 0)
  return none

private def getUIntInfo? (ty : Expr) : MetaM (Option (Name × Nat)) := do
  let ty ← whnf ty
  if ty.isConstOf ``UInt8 then return some (``UInt8, 8)
  if ty.isConstOf ``UInt16 then return some (``UInt16, 16)
  if ty.isConstOf ``UInt32 then return some (``UInt32, 32)
  if ty.isConstOf ``UInt64 then return some (``UInt64, 64)
  return none

private def mkUIntToBitVec (uName : Name) (e : Expr) : Expr :=
  match uName with
  | ``UInt8 => mkApp (mkConst ``UInt8.toBitVec) e
  | ``UInt16 => mkApp (mkConst ``UInt16.toBitVec) e
  | ``UInt32 => mkApp (mkConst ``UInt32.toBitVec) e
  | _ => mkApp (mkConst ``UInt64.toBitVec) e

private def mkUIntOfBitVec (uName : Name) (e : Expr) : Expr :=
  match uName with
  | ``UInt8 => mkApp (mkConst ``UInt8.ofBitVec) e
  | ``UInt16 => mkApp (mkConst ``UInt16.ofBitVec) e
  | ``UInt32 => mkApp (mkConst ``UInt32.ofBitVec) e
  | _ => mkApp (mkConst ``UInt64.ofBitVec) e

private def getUIntNatValue? (e : Expr) (uName : Name) (w : Nat) : MetaM (Option Nat) := do
  let e ← instantiateMVars e
  if e.isAppOfArity ``OfNat.ofNat 3 then
    if let some n ← getNatVal? (e.getArg! 1) then
      return some (n % (2 ^ w))
  let ofNatNm := uName ++ `ofNat
  let ofNatLTNm := uName ++ `ofNatLT
  let ofNatClampNm := uName ++ `ofNatClamp
  let ofNatTruncNm := uName ++ `ofNatTruncate
  let ofBvNm := uName ++ `ofBitVec
  let mkNm := uName ++ `mk
  if e.isAppOfArity ofNatNm 1 then
    if let some n ← getNatVal? (e.getArg! 0) then
      return some (n % (2 ^ w))
  if e.isAppOfArity ofNatLTNm 2 then
    if let some n ← getNatVal? (e.getArg! 0) then
      return some (n % (2 ^ w))
  if e.isAppOfArity ofNatClampNm 1 || e.isAppOfArity ofNatTruncNm 1 then
    if let some n ← getNatVal? (e.getArg! 0) then
      return some (min n (2 ^ w - 1))
  if e.isAppOfArity ofBvNm 1 || e.isAppOfArity mkNm 1 then
    if let some ⟨_, bv⟩ ← getBitVecValue? (e.getArg! 0) then
      return some bv.toNat
  return none

private def tryUnwrapDite (e : Expr) : Option (Expr × Expr × Expr) :=
  if e.isAppOfArity ``dite 5 then
    let c := e.getArg! 1
    match e.getArg! 3, e.getArg! 4 with
    | .lam _ _ tb _, .lam _ _ fb _ =>
      if !tb.hasLooseBVars && !fb.hasLooseBVars then
        some (c, tb, fb)
      else none
    | _, _ => none
  else none

private def getCertSort? (ty : Expr) : MetaM (Option CertSort) := do
  let ty ← whnf ty
  if ty.isProp then return some .bool
  if ty.isConstOf ``Bool then return some .bool
  if ty.isConstOf ``Int then return some .int
  if ty.isConstOf ``Nat then return some .int
  if let some w ← getBitVecWidth? ty then
    if w > 0 then return some (.bv w)
  if let some (_, w) ← getUIntInfo? ty then
    return some (.bv w)
  return none

private def freshVar (e : Expr) (sort : CertSort) (extraNonneg? : Option Expr := none)
    (lossy : Bool := false) : EncM String := do
  if lossy then
    modify fun s => { s with hasAbstractedTerms := true }
  let st ← get
  if let some name := st.exprToVar.get? e then
    return name
  let idx := st.nextId
  let name := s!"v_{idx}"
  modify fun s => {
    s with
    nextId := idx + 1
    decls := s.decls.push s!"(declare-const {name} {sortToSmt sort})"
    varExprs := s.varExprs.insert name (e, sort)
    exprToVar := s.exprToVar.insert e name
  }
  if let some hnn := extraNonneg? then
    let prop ← mkAppM ``LE.le #[mkIntLitExpr 0, e]
    modify fun s => {
      s with
      assertStrs := s.assertStrs.push s!"(<= 0 {name})"
      assertProofs := s.assertProofs.push (prop, hnn)
    }
  return name

private inductive UfValKind where
  | int
  | nat
  | bv (w : Nat)
  | uint (uName : Name) (w : Nat)
  | bool
  | prop
  deriving BEq, Inhabited

private def UfValKind.toCertSort : UfValKind → CertSort
  | .int | .nat => .int
  | .bv w | .uint _ w => .bv w
  | .bool | .prop => .bool

private def UfValKind.smtLeanType : UfValKind → Expr
  | .int | .nat => mkConst ``Int
  | .bv w | .uint _ w => mkApp (mkConst ``BitVec) (mkNatLit w)
  | .bool | .prop => mkSort Level.zero

private def UfValKind.isDirect : UfValKind → Bool
  | .int | .bv _ | .prop => true
  | _ => false

private def classifyUfType? (ty : Expr) : MetaM (Option UfValKind) := do
  let ty ← whnf ty
  if ty.isProp then return some .prop
  if ty.isConstOf ``Bool then return some .bool
  if ty.isConstOf ``Int then return some .int
  if ty.isConstOf ``Nat then return some .nat
  if let some w ← getBitVecWidth? ty then
    if w > 0 then return some (.bv w)
  if let some (uName, w) ← getUIntInfo? ty then
    return some (.uint uName w)
  return none

private def isExcludedUfHead (nm : Name) : Bool :=
  nm == ``Eq || nm == ``Ne || nm == ``Not || nm == ``And || nm == ``Or || nm == ``Iff ||
  nm == ``Exists || nm == ``LE.le || nm == ``LT.lt || nm == ``GE.ge || nm == ``GT.gt ||
  nm == ``ite || nm == ``dite || nm == ``cond || nm == ``BEq.beq || nm == ``bne ||
  nm == ``decide || nm == ``OfNat.ofNat || nm == ``Nat.cast || nm == ``NatCast.natCast ||
  nm == ``Int.ofNat || nm == ``BitVec.ofNat || nm == ``BitVec.ofNatLT || nm == ``BitVec.ofInt ||
  nm == ``BitVec.cast || nm == ``UInt8.ofNat || nm == ``UInt16.ofNat || nm == ``UInt32.ofNat ||
  nm == ``UInt64.ofNat || nm == ``UInt8.ofBitVec || nm == ``UInt16.ofBitVec ||
  nm == ``UInt32.ofBitVec || nm == ``UInt64.ofBitVec

private def registerUf (fn : Expr) (argSorts : Array CertSort) (retSort : CertSort) :
    EncM String := do
  let st ← get
  if let some (name, _, _) := st.fnToUf.get? fn then
    return name
  let idx := st.nextId
  let name := s!"uf_{idx}"
  let argStr := " ".intercalate (argSorts.toList.map sortToSmt)
  modify fun s => {
    s with
    nextId := idx + 1
    decls := s.decls.push s!"(declare-fun {name} ({argStr}) {sortToSmt retSort})"
    ufExprs := s.ufExprs.insert name fn
    fnToUf := s.fnToUf.insert fn (name, argSorts, retSort)
  }
  return name

/-- Unfold local `let` FVar bindings and inline `let` expressions (defeq in context). -/
private partial def unfoldLetFVar (e : Expr) : MetaM Expr := do
  let e ← instantiateMVars e
  if e.isLet then
    return ← unfoldLetFVar (e.letBody!.instantiate1 e.letValue!)
  if e.isFVar then
    if let some val := (← e.fvarId!.getDecl).value? then
      return ← unfoldLetFVar val
  return e

mutual

/-- Encode a Lean `Nat` expression `e` as an SMT `Int` term representing `Int.ofNat e`. -/
private partial def encodeNatAsInt (e : Expr) : EncM String := do
  let e ← unfoldLetFVar e
  if let some n ← getNatValue? e then
    return s!"{n}"
  -- `BitVec.toNat x`
  if e.isAppOfArity ``BitVec.toNat 2 then
    if let some w ← getNatVal? (e.getArg! 0) then
      if w > 0 then
        let sx ← encodeBv (e.getArg! 1) w
        return s!"(bv2nat {sx})"
  -- `UInt{8,16,32,64}.toNat x`
  if e.isAppOfArity ``UInt8.toNat 1 then
    return s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt8 8})"
  if e.isAppOfArity ``UInt16.toNat 1 then
    return s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt16 16})"
  if e.isAppOfArity ``UInt32.toNat 1 then
    return s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt32 32})"
  if e.isAppOfArity ``UInt64.toNat 1 then
    return s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt64 64})"
  -- `Nat.succ a`
  if e.isAppOfArity ``Nat.succ 1 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    return s!"(+ {sa} 1)"
  -- `Nat.add` / `HAdd.hAdd`
  if e.isAppOfArity ``HAdd.hAdd 6 then
    let sa ← encodeNatAsInt (e.getArg! 4)
    let sb ← encodeNatAsInt (e.getArg! 5)
    return s!"(+ {sa} {sb})"
  if e.isAppOfArity ``Nat.add 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return s!"(+ {sa} {sb})"
  -- `Nat.mul` / `HMul.hMul`
  if e.isAppOfArity ``HMul.hMul 6 then
    let sa ← encodeNatAsInt (e.getArg! 4)
    let sb ← encodeNatAsInt (e.getArg! 5)
    return s!"(* {sa} {sb})"
  if e.isAppOfArity ``Nat.mul 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return s!"(* {sa} {sb})"
  -- `Nat.div` / `HDiv.hDiv`
  if e.isAppOfArity ``HDiv.hDiv 6 then
    let sa ← encodeNatAsInt (e.getArg! 4)
    let sb ← encodeNatAsInt (e.getArg! 5)
    return s!"(div {sa} {sb})"
  if e.isAppOfArity ``Nat.div 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return s!"(div {sa} {sb})"
  -- `Nat.mod` / `HMod.hMod`
  if e.isAppOfArity ``HMod.hMod 6 then
    let sa ← encodeNatAsInt (e.getArg! 4)
    let sb ← encodeNatAsInt (e.getArg! 5)
    return s!"(mod {sa} {sb})"
  if e.isAppOfArity ``Nat.mod 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return s!"(mod {sa} {sb})"
  -- `Nat.sub` / `HSub.hSub` -> `ite (b <= a) (- a b) 0`
  if e.isAppOfArity ``HSub.hSub 6 then
    let sa ← encodeNatAsInt (e.getArg! 4)
    let sb ← encodeNatAsInt (e.getArg! 5)
    return s!"(ite (<= {sb} {sa}) (- {sa} {sb}) 0)"
  if e.isAppOfArity ``Nat.sub 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return s!"(ite (<= {sb} {sa}) (- {sa} {sb}) 0)"
  -- `HPow.hPow b k` for constant `b, k`
  if e.isAppOfArity ``HPow.hPow 6 then
    if let (some b, some k) := (← getNatVal? (e.getArg! 4), ← getNatVal? (e.getArg! 5)) then
      if k ≤ 256 then
        return s!"{b ^ k}"
  -- `Max.max` / `Nat.max`
  if e.isAppOfArity ``Max.max 4 then
    let sa ← encodeNatAsInt (e.getArg! 2)
    let sb ← encodeNatAsInt (e.getArg! 3)
    return s!"(ite (<= {sa} {sb}) {sb} {sa})"
  if e.isAppOfArity ``Nat.max 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return s!"(ite (<= {sa} {sb}) {sb} {sa})"
  -- `Min.min` / `Nat.min`
  if e.isAppOfArity ``Min.min 4 then
    let sa ← encodeNatAsInt (e.getArg! 2)
    let sb ← encodeNatAsInt (e.getArg! 3)
    return s!"(ite (<= {sa} {sb}) {sa} {sb})"
  if e.isAppOfArity ``Nat.min 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return s!"(ite (<= {sa} {sb}) {sa} {sb})"
  -- `Int.natAbs a` -> `ite (0 <= a) a (- a)`
  if e.isAppOfArity ``Int.natAbs 1 then
    let sa ← encodeInt (e.getArg! 0)
    return s!"(ite (<= 0 {sa}) {sa} (- {sa}))"
  -- `Int.toNat a` -> `ite (0 <= a) a 0`
  if e.isAppOfArity ``Int.toNat 1 then
    let sa ← encodeInt (e.getArg! 0)
    return s!"(ite (<= 0 {sa}) {sa} 0)"
  -- `Bool.toNat b` -> `ite b 1 0`
  if e.isAppOfArity ``Bool.toNat 1 then
    let b ← unfoldLetFVar (e.getArg! 0)
    if b.isConstOf ``Bool.true then return "1"
    if b.isConstOf ``Bool.false then return "0"
    let sb ← encodeBool b
    return s!"(ite {sb} 1 0)"
  -- `ite` / `cond` / non-dependent `dite`
  if e.isAppOfArity ``ite 5 then
    let sc ← encodeProp (e.getArg! 1)
    let st ← encodeNatAsInt (e.getArg! 3)
    let sf ← encodeNatAsInt (e.getArg! 4)
    return s!"(ite {sc} {st} {sf})"
  if e.isAppOfArity ``cond 4 then
    let sc ← encodeBool (e.getArg! 1)
    let st ← encodeNatAsInt (e.getArg! 2)
    let sf ← encodeNatAsInt (e.getArg! 3)
    return s!"(ite {sc} {st} {sf})"
  if let some (c, tb, fb) := tryUnwrapDite e then
    let sc ← encodeProp c
    let st ← encodeNatAsInt tb
    let sf ← encodeNatAsInt fb
    return s!"(ite {sc} {st} {sf})"
  -- Collection lengths (`List.length`, `Array.size`, `ByteArray.size`): non-lossy non-negative Int atoms
  if e.isAppOfArity ``List.length 2 then
    let xs ← unfoldLetFVar (e.getArg! 1)
    let normE := mkApp2 e.getAppFn (e.getArg! 0) xs
    let lifted := mkApp (mkConst ``Int.ofNat) normE
    let hnn := mkApp (mkConst ``Int.natCast_nonneg) normE
    return ← freshVar lifted .int (some hnn) (lossy := false)
  if e.isAppOfArity ``Array.size 2 then
    let a ← unfoldLetFVar (e.getArg! 1)
    let normE := mkApp2 e.getAppFn (e.getArg! 0) a
    let lifted := mkApp (mkConst ``Int.ofNat) normE
    let hnn := mkApp (mkConst ``Int.natCast_nonneg) normE
    return ← freshVar lifted .int (some hnn) (lossy := false)
  if e.isAppOfArity ``ByteArray.size 1 then
    let b ← unfoldLetFVar (e.getArg! 0)
    let normE := mkApp e.getAppFn b
    let lifted := mkApp (mkConst ``Int.ofNat) normE
    let hnn := mkApp (mkConst ``Int.natCast_nonneg) normE
    return ← freshVar lifted .int (some hnn) (lossy := false)
  -- `Fin.val f` (application or projection): non-lossy non-negative Int atom with `(< v enc(n))`
  let finInfo? : Option (Expr × Expr) ← do
    if e.isAppOfArity ``Fin.val 2 then
      let f ← unfoldLetFVar (e.getArg! 1)
      pure (some (e.getArg! 0, f))
    else if let .proj ``Fin 0 f := e then
      let f ← unfoldLetFVar f
      let fTy ← whnf (← inferType f)
      if fTy.isAppOfArity ``Fin 1 then
        pure (some (fTy.getArg! 0, f))
      else
        pure none
    else
      pure none
  if let some (nExpr, f) := finInfo? then
    let valExpr := mkApp2 (mkConst ``Fin.val) nExpr f
    let lifted := mkApp (mkConst ``Int.ofNat) valExpr
    let alreadyInterned := (← get).exprToVar.contains lifted
    let hnn := mkApp (mkConst ``Int.natCast_nonneg) valExpr
    let name ← freshVar lifted .int (some hnn) (lossy := false)
    if !alreadyInterned then
      let sn ← encodeNatAsInt nExpr
      let ltProp ← mkAppM ``LT.lt #[lifted, mkApp (mkConst ``Int.ofNat) nExpr]
      let hlt := mkApp2 (mkConst ``ProofLib.BV.BvSmtLemmas.fin_val_lt_int) nExpr f
      modify fun s => {
        s with
        assertStrs := s.assertStrs.push s!"(< {name} {sn})"
        assertProofs := s.assertProofs.push (ltProp, hlt)
      }
    return name
  if let some s ← tryEncodeUfApp e .int then
    return s
  -- Fallback: abstract `Int.ofNat e` as a non-negative Int variable!
  let lifted := mkApp (mkConst ``Int.ofNat) e
  let hnn := mkApp (mkConst ``Int.natCast_nonneg) e
  freshVar lifted .int (some hnn) (lossy := !e.isFVar)

/-- Encode a Lean `Int` expression `e` as an SMT `Int` term. -/
private partial def encodeInt (e : Expr) : EncM String := do
  let e ← unfoldLetFVar e
  if let some n ← getIntValue? e then
    return intLitToSmt n
  if e.isAppOfArity ``Int.ofNat 1 then
    return ← encodeNatAsInt (e.getArg! 0)
  if e.isAppOfArity ``Nat.cast 3 then
    return ← encodeNatAsInt (e.getArg! 2)
  if e.isAppOfArity ``NatCast.natCast 3 then
    return ← encodeNatAsInt (e.getArg! 2)
  if e.isAppOfArity ``HAdd.hAdd 6 then
    let sa ← encodeInt (e.getArg! 4)
    let sb ← encodeInt (e.getArg! 5)
    return s!"(+ {sa} {sb})"
  if e.isAppOfArity ``Int.add 2 then
    let sa ← encodeInt (e.getArg! 0)
    let sb ← encodeInt (e.getArg! 1)
    return s!"(+ {sa} {sb})"
  if e.isAppOfArity ``HSub.hSub 6 then
    let sa ← encodeInt (e.getArg! 4)
    let sb ← encodeInt (e.getArg! 5)
    return s!"(- {sa} {sb})"
  if e.isAppOfArity ``Int.sub 2 then
    let sa ← encodeInt (e.getArg! 0)
    let sb ← encodeInt (e.getArg! 1)
    return s!"(- {sa} {sb})"
  if e.isAppOfArity ``Neg.neg 3 then
    let sa ← encodeInt (e.getArg! 2)
    return s!"(- {sa})"
  if e.isAppOfArity ``Int.neg 1 then
    let sa ← encodeInt (e.getArg! 0)
    return s!"(- {sa})"
  if e.isAppOfArity ``HMul.hMul 6 then
    let sa ← encodeInt (e.getArg! 4)
    let sb ← encodeInt (e.getArg! 5)
    return s!"(* {sa} {sb})"
  if e.isAppOfArity ``Int.mul 2 then
    let sa ← encodeInt (e.getArg! 0)
    let sb ← encodeInt (e.getArg! 1)
    return s!"(* {sa} {sb})"
  if e.isAppOfArity ``Int.ediv 2 then
    let sa ← encodeInt (e.getArg! 0)
    let sb ← encodeInt (e.getArg! 1)
    return s!"(div {sa} {sb})"
  if e.isAppOfArity ``Int.emod 2 then
    let sa ← encodeInt (e.getArg! 0)
    let sb ← encodeInt (e.getArg! 1)
    return s!"(mod {sa} {sb})"
  if e.isAppOfArity ``HDiv.hDiv 6 then
    let sa ← encodeInt (e.getArg! 4)
    let sb ← encodeInt (e.getArg! 5)
    return s!"(div {sa} {sb})"
  if e.isAppOfArity ``HMod.hMod 6 then
    let sa ← encodeInt (e.getArg! 4)
    let sb ← encodeInt (e.getArg! 5)
    return s!"(mod {sa} {sb})"
  if e.isAppOfArity ``HPow.hPow 6 then
    if let (some b, some k) := (← getIntValue? (e.getArg! 4), ← getNatVal? (e.getArg! 5)) then
      if k ≤ 256 then
        return intLitToSmt (b ^ k)
  if e.isAppOfArity ``Int.pow 2 then
    if let (some b, some k) := (← getIntValue? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if k ≤ 256 then
        return intLitToSmt (b ^ k)
  if e.isAppOfArity ``BitVec.toInt 2 then
    if let some w ← getNatVal? (e.getArg! 0) then
      if w > 0 then
        let sx ← encodeBv (e.getArg! 1) w
        return s!"(ite (< (bv2nat {sx}) {2 ^ (w - 1)}) (bv2nat {sx}) (- (bv2nat {sx}) {2 ^ w}))"
  if e.isAppOfArity ``Max.max 4 then
    let sa ← encodeInt (e.getArg! 2)
    let sb ← encodeInt (e.getArg! 3)
    return s!"(ite (<= {sa} {sb}) {sb} {sa})"
  if e.isAppOfArity ``Min.min 4 then
    let sa ← encodeInt (e.getArg! 2)
    let sb ← encodeInt (e.getArg! 3)
    return s!"(ite (<= {sa} {sb}) {sa} {sb})"
  if e.isAppOfArity ``ite 5 then
    let sc ← encodeProp (e.getArg! 1)
    let st ← encodeInt (e.getArg! 3)
    let sf ← encodeInt (e.getArg! 4)
    return s!"(ite {sc} {st} {sf})"
  if e.isAppOfArity ``cond 4 then
    let sc ← encodeBool (e.getArg! 1)
    let st ← encodeInt (e.getArg! 2)
    let sf ← encodeInt (e.getArg! 3)
    return s!"(ite {sc} {st} {sf})"
  if let some (c, tb, fb) := tryUnwrapDite e then
    let sc ← encodeProp c
    let st ← encodeInt tb
    let sf ← encodeInt fb
    return s!"(ite {sc} {st} {sf})"
  -- Uninterpreted function application `f a_1 ... a_k` where `f` is an fvar or non-primitive const
  if let some s ← tryEncodeUfApp e .int then
    return s
  freshVar e .int none (lossy := !e.isFVar)

/-- Encode a Lean `UInt{8,16,32,64}` expression `e` as an SMT `(_ BitVec w)` representing `e.toBitVec`. -/
private partial def encodeUIntAsBv (e : Expr) (uName : Name) (w : Nat) : EncM String := do
  let e ← unfoldLetFVar e
  if let some n ← getUIntNatValue? e uName w then
    return bvLitToSmt w n
  let ofNatNm := uName ++ `ofNat
  let ofNatLTNm := uName ++ `ofNatLT
  let ofNatClampNm := uName ++ `ofNatClamp
  let ofNatTruncNm := uName ++ `ofNatTruncate
  let ofBvNm := uName ++ `ofBitVec
  let mkNm := uName ++ `mk
  if e.isAppOfArity ofNatNm 1 then
    let sn ← encodeNatAsInt (e.getArg! 0)
    return s!"((_ int2bv {w}) {sn})"
  if e.isAppOfArity ofNatLTNm 2 then
    let sn ← encodeNatAsInt (e.getArg! 0)
    return s!"((_ int2bv {w}) {sn})"
  if e.isAppOfArity ofBvNm 1 || e.isAppOfArity mkNm 1 then
    return ← encodeBv (e.getArg! 0) w
  if e.isAppOfArity ofNatClampNm 1 || e.isAppOfArity ofNatTruncNm 1 then
    let sn ← encodeNatAsInt (e.getArg! 0)
    return s!"(ite (< {sn} {2 ^ w}) ((_ int2bv {w}) {sn}) {bvLitToSmt w (2 ^ w - 1)})"
  -- Cross-width `UInt*` conversions (`toUInt{8,16,32,64}`)
  let uintConvs : Array (Name × Name × Nat) := #[
    (``UInt8.toUInt16, ``UInt8, 8), (``UInt8.toUInt32, ``UInt8, 8), (``UInt8.toUInt64, ``UInt8, 8),
    (``UInt16.toUInt8, ``UInt16, 16), (``UInt16.toUInt32, ``UInt16, 16), (``UInt16.toUInt64, ``UInt16, 16),
    (``UInt32.toUInt8, ``UInt32, 32), (``UInt32.toUInt16, ``UInt32, 32), (``UInt32.toUInt64, ``UInt32, 32),
    (``UInt64.toUInt8, ``UInt64, 64), (``UInt64.toUInt16, ``UInt64, 64), (``UInt64.toUInt32, ``UInt64, 64)
  ]
  for (convNm, srcU, srcW) in uintConvs do
    if e.isAppOfArity convNm 1 then
      let sx ← encodeUIntAsBv (e.getArg! 0) srcU srcW
      if w == srcW then return sx
      else if w > srcW then return s!"((_ zero_extend {w - srcW}) {sx})"
      else return s!"((_ extract {w - 1} 0) {sx})"
  -- Arithmetic & bitwise operators
  if e.isAppOfArity ``HAdd.hAdd 6 then
    return s!"(bvadd {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity (uName ++ `add) 2 then
    return s!"(bvadd {← encodeUIntAsBv (e.getArg! 0) uName w} {← encodeUIntAsBv (e.getArg! 1) uName w})"
  if e.isAppOfArity ``HSub.hSub 6 then
    return s!"(bvsub {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity (uName ++ `sub) 2 then
    return s!"(bvsub {← encodeUIntAsBv (e.getArg! 0) uName w} {← encodeUIntAsBv (e.getArg! 1) uName w})"
  if e.isAppOfArity ``Neg.neg 3 then
    return s!"(bvneg {← encodeUIntAsBv (e.getArg! 2) uName w})"
  if e.isAppOfArity (uName ++ `neg) 1 then
    return s!"(bvneg {← encodeUIntAsBv (e.getArg! 0) uName w})"
  if e.isAppOfArity ``HMul.hMul 6 then
    return s!"(bvmul {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity (uName ++ `mul) 2 then
    return s!"(bvmul {← encodeUIntAsBv (e.getArg! 0) uName w} {← encodeUIntAsBv (e.getArg! 1) uName w})"
  if e.isAppOfArity ``HAnd.hAnd 6 then
    return s!"(bvand {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity (uName ++ `land) 2 then
    return s!"(bvand {← encodeUIntAsBv (e.getArg! 0) uName w} {← encodeUIntAsBv (e.getArg! 1) uName w})"
  if e.isAppOfArity ``HOr.hOr 6 then
    return s!"(bvor {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity (uName ++ `lor) 2 then
    return s!"(bvor {← encodeUIntAsBv (e.getArg! 0) uName w} {← encodeUIntAsBv (e.getArg! 1) uName w})"
  if e.isAppOfArity ``HXor.hXor 6 then
    return s!"(bvxor {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity (uName ++ `xor) 2 then
    return s!"(bvxor {← encodeUIntAsBv (e.getArg! 0) uName w} {← encodeUIntAsBv (e.getArg! 1) uName w})"
  if e.isAppOfArity ``Complement.complement 3 then
    return s!"(bvnot {← encodeUIntAsBv (e.getArg! 2) uName w})"
  if e.isAppOfArity (uName ++ `complement) 1 then
    return s!"(bvnot {← encodeUIntAsBv (e.getArg! 0) uName w})"
  -- Shifts on `UIntW` mask the shift amount modulo `w` (`b.toBitVec &&& (w - 1)#w`).
  let encodeUIntShift (op : String) (lhs rhs : Expr) : EncM String := do
    let sa ← encodeUIntAsBv lhs uName w
    let rhs ← unfoldLetFVar rhs
    if let some k ← getUIntNatValue? rhs uName w then
      return s!"({op} {sa} {bvLitToSmt w (k % w)})"
    let sb ← encodeUIntAsBv rhs uName w
    return s!"({op} {sa} (bvand {sb} {bvLitToSmt w (w - 1)}))"
  if e.isAppOfArity ``HShiftLeft.hShiftLeft 6 then
    return ← encodeUIntShift "bvshl" (e.getArg! 4) (e.getArg! 5)
  if e.isAppOfArity ``ShiftLeft.shiftLeft 4 then
    return ← encodeUIntShift "bvshl" (e.getArg! 2) (e.getArg! 3)
  if e.isAppOfArity (uName ++ `shiftLeft) 2 then
    return ← encodeUIntShift "bvshl" (e.getArg! 0) (e.getArg! 1)
  if e.isAppOfArity ``HShiftRight.hShiftRight 6 then
    return ← encodeUIntShift "bvlshr" (e.getArg! 4) (e.getArg! 5)
  if e.isAppOfArity ``ShiftRight.shiftRight 4 then
    return ← encodeUIntShift "bvlshr" (e.getArg! 2) (e.getArg! 3)
  if e.isAppOfArity (uName ++ `shiftRight) 2 then
    return ← encodeUIntShift "bvlshr" (e.getArg! 0) (e.getArg! 1)
  -- Conditionals
  if e.isAppOfArity ``ite 5 then
    let sc ← encodeProp (e.getArg! 1)
    let st ← encodeUIntAsBv (e.getArg! 3) uName w
    let sf ← encodeUIntAsBv (e.getArg! 4) uName w
    return s!"(ite {sc} {st} {sf})"
  if e.isAppOfArity ``cond 4 then
    let sc ← encodeBool (e.getArg! 1)
    let st ← encodeUIntAsBv (e.getArg! 2) uName w
    let sf ← encodeUIntAsBv (e.getArg! 3) uName w
    return s!"(ite {sc} {st} {sf})"
  if let some (c, tb, fb) := tryUnwrapDite e then
    let sc ← encodeProp c
    let st ← encodeUIntAsBv tb uName w
    let sf ← encodeUIntAsBv fb uName w
    return s!"(ite {sc} {st} {sf})"
  if let some s ← tryEncodeUfApp e (.bv w) then
    return s
  freshVar (mkUIntToBitVec uName e) (.bv w) none (lossy := !e.isFVar)

/-- Encode a `BitVec` shift-amount operand (`Nat` constant or `BitVec` of width `≤ w`). -/
private partial def encodeBvShiftRhs? (rhs : Expr) (w : Nat) : EncM (Option String) := do
  let rhs ← unfoldLetFVar rhs
  if let some k ← getNatVal? rhs then
    return some (bvLitToSmt w (min k w))
  if let some ⟨_, bv⟩ ← getBitVecValue? rhs then
    return some (bvLitToSmt w (min bv.toNat w))
  if rhs.isAppOfArity ``BitVec.toNat 2 then
    if let some rw ← getNatVal? (rhs.getArg! 0) then
      if rw == w then
        return some (← encodeBv (rhs.getArg! 1) w)
      else if rw > 0 && rw < w then
        let sr ← encodeBv (rhs.getArg! 1) rw
        return some s!"((_ zero_extend {w - rw}) {sr})"
  if let some rw ← getBitVecWidth? (← inferType rhs) then
    if rw == w then
      return some (← encodeBv rhs w)
    else if rw > 0 && rw < w then
      let sr ← encodeBv rhs rw
      return some s!"((_ zero_extend {w - rw}) {sr})"
  return none

/-- Encode a Lean `BitVec w` expression `e` as an SMT `(_ BitVec w)` term. -/
private partial def encodeBv (e : Expr) (w : Nat) : EncM String := do
  let e ← unfoldLetFVar e
  -- `UInt{8,16,32,64}.toBitVec x` (application or projection)
  if e.isAppOfArity ``UInt8.toBitVec 1 && w == 8 then
    return ← encodeUIntAsBv (e.getArg! 0) ``UInt8 8
  if e.isAppOfArity ``UInt16.toBitVec 1 && w == 16 then
    return ← encodeUIntAsBv (e.getArg! 0) ``UInt16 16
  if e.isAppOfArity ``UInt32.toBitVec 1 && w == 32 then
    return ← encodeUIntAsBv (e.getArg! 0) ``UInt32 32
  if e.isAppOfArity ``UInt64.toBitVec 1 && w == 64 then
    return ← encodeUIntAsBv (e.getArg! 0) ``UInt64 64
  if let .proj ``UInt8 0 x := e then
    if w == 8 then return ← encodeUIntAsBv x ``UInt8 8
  if let .proj ``UInt16 0 x := e then
    if w == 16 then return ← encodeUIntAsBv x ``UInt16 16
  if let .proj ``UInt32 0 x := e then
    if w == 32 then return ← encodeUIntAsBv x ``UInt32 32
  if let .proj ``UInt64 0 x := e then
    if w == 64 then return ← encodeUIntAsBv x ``UInt64 64
  -- BitVec literal `BitVec.ofNat w k` or `OfNat.ofNat (BitVec w) k _`
  if let some ⟨_, bv⟩ ← getBitVecValue? e then
    return bvLitToSmt w bv.toNat
  if e.isAppOfArity ``BitVec.allOnes 1 then
    return bvLitToSmt w (2 ^ w - 1)
  if e.isAppOfArity ``BitVec.ofNat 2 then
    if let some n ← getNatVal? (e.getArg! 1) then
      return bvLitToSmt w n
    let sn ← encodeNatAsInt (e.getArg! 1)
    return s!"((_ int2bv {w}) {sn})"
  if e.isAppOfArity ``BitVec.ofNatLT 3 then
    if let some n ← getNatVal? (e.getArg! 1) then
      return bvLitToSmt w n
    let sn ← encodeNatAsInt (e.getArg! 1)
    return s!"((_ int2bv {w}) {sn})"
  if e.isAppOfArity ``BitVec.ofInt 2 then
    let sn ← encodeInt (e.getArg! 1)
    return s!"((_ int2bv {w}) {sn})"
  if e.isAppOfArity ``BitVec.cast 4 then
    if let (some wn, some wm) := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if wn == w && wm == w then
        return ← encodeBv (e.getArg! 3) w
  if e.isAppOfArity ``HAdd.hAdd 6 then
    return s!"(bvadd {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})"
  if e.isAppOfArity ``BitVec.add 3 then
    return s!"(bvadd {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``HSub.hSub 6 then
    return s!"(bvsub {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})"
  if e.isAppOfArity ``BitVec.sub 3 then
    return s!"(bvsub {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``Neg.neg 3 then
    return s!"(bvneg {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``BitVec.neg 2 then
    return s!"(bvneg {← encodeBv (e.getArg! 1) w})"
  if e.isAppOfArity ``HMul.hMul 6 then
    return s!"(bvmul {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})"
  if e.isAppOfArity ``BitVec.mul 3 then
    return s!"(bvmul {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``HAnd.hAnd 6 then
    return s!"(bvand {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})"
  if e.isAppOfArity ``BitVec.and 3 then
    return s!"(bvand {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``HOr.hOr 6 then
    return s!"(bvor {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})"
  if e.isAppOfArity ``BitVec.or 3 then
    return s!"(bvor {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``HXor.hXor 6 then
    return s!"(bvxor {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})"
  if e.isAppOfArity ``BitVec.xor 3 then
    return s!"(bvxor {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``Complement.complement 3 then
    return s!"(bvnot {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``BitVec.not 2 then
    return s!"(bvnot {← encodeBv (e.getArg! 1) w})"
  if e.isAppOfArity ``HShiftLeft.hShiftLeft 6 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 5) w then
      return s!"(bvshl {← encodeBv (e.getArg! 4) w} {sb})"
  if e.isAppOfArity ``ShiftLeft.shiftLeft 4 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 3) w then
      return s!"(bvshl {← encodeBv (e.getArg! 2) w} {sb})"
  if e.isAppOfArity ``BitVec.shiftLeft 3 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 2) w then
      return s!"(bvshl {← encodeBv (e.getArg! 1) w} {sb})"
  if e.isAppOfArity ``HShiftRight.hShiftRight 6 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 5) w then
      return s!"(bvlshr {← encodeBv (e.getArg! 4) w} {sb})"
  if e.isAppOfArity ``ShiftRight.shiftRight 4 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 3) w then
      return s!"(bvlshr {← encodeBv (e.getArg! 2) w} {sb})"
  if e.isAppOfArity ``BitVec.ushiftRight 3 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 2) w then
      return s!"(bvlshr {← encodeBv (e.getArg! 1) w} {sb})"
  if e.isAppOfArity ``BitVec.sshiftRight 3 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 2) w then
      return s!"(bvashr {← encodeBv (e.getArg! 1) w} {sb})"
  if e.isAppOfArity ``BitVec.sshiftRight' 4 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 3) w then
      return s!"(bvashr {← encodeBv (e.getArg! 2) w} {sb})"
  if e.isAppOfArity ``HAppend.hAppend 6 then
    let a := e.getArg! 4
    let b := e.getArg! 5
    if let (some wa, some wb) := (← getBitVecWidth? (← inferType a), ← getBitVecWidth? (← inferType b)) then
      if wa > 0 && wb > 0 then
        return s!"(concat {← encodeBv a wa} {← encodeBv b wb})"
  if e.isAppOfArity ``BitVec.append 4 then
    let a := e.getArg! 2
    let b := e.getArg! 3
    if let (some wa, some wb) := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if wa > 0 && wb > 0 then
        return s!"(concat {← encodeBv a wa} {← encodeBv b wb})"
  if e.isAppOfArity ``BitVec.extractLsb' 4 then
    if let (some wx, some lo, some len) :=
        (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1), ← getNatVal? (e.getArg! 2)) then
      if wx > 0 && len > 0 && lo + len ≤ wx then
        let sx ← encodeBv (e.getArg! 3) wx
        return s!"((_ extract {lo + len - 1} {lo}) {sx})"
  if e.isAppOfArity ``BitVec.extractLsb 4 then
    if let (some wx, some hi, some lo) :=
        (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1), ← getNatVal? (e.getArg! 2)) then
      if wx > 0 && lo ≤ hi && hi < wx && hi - lo + 1 == w then
        let sx ← encodeBv (e.getArg! 3) wx
        return s!"((_ extract {hi} {lo}) {sx})"
  if e.isAppOfArity ``BitVec.setWidth 3 || e.isAppOfArity ``BitVec.zeroExtend 3 ||
      e.isAppOfArity ``BitVec.truncate 3 then
    if let (some wx, some w') := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if wx > 0 && w' > 0 then
        let sx ← encodeBv (e.getArg! 2) wx
        if w' == wx then return sx
        else if w' > wx then return s!"((_ zero_extend {w' - wx}) {sx})"
        else return s!"((_ extract {w' - 1} 0) {sx})"
  if e.isAppOfArity ``BitVec.signExtend 3 then
    if let (some wx, some w') := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if wx > 0 && w' > 0 then
        let sx ← encodeBv (e.getArg! 2) wx
        if w' == wx then return sx
        else if w' > wx then return s!"((_ sign_extend {w' - wx}) {sx})"
        else return s!"((_ extract {w' - 1} 0) {sx})"
  if e.isAppOfArity ``BitVec.rotateLeft 3 then
    if let some r ← getNatVal? (e.getArg! 2) then
      return s!"((_ rotate_left {r}) {← encodeBv (e.getArg! 1) w})"
  if e.isAppOfArity ``BitVec.rotateRight 3 then
    if let some r ← getNatVal? (e.getArg! 2) then
      return s!"((_ rotate_right {r}) {← encodeBv (e.getArg! 1) w})"
  if e.isAppOfArity ``ite 5 then
    let sc ← encodeProp (e.getArg! 1)
    let st ← encodeBv (e.getArg! 3) w
    let sf ← encodeBv (e.getArg! 4) w
    return s!"(ite {sc} {st} {sf})"
  if e.isAppOfArity ``cond 4 then
    let sc ← encodeBool (e.getArg! 1)
    let st ← encodeBv (e.getArg! 2) w
    let sf ← encodeBv (e.getArg! 3) w
    return s!"(ite {sc} {st} {sf})"
  if let some (c, tb, fb) := tryUnwrapDite e then
    let sc ← encodeProp c
    let st ← encodeBv tb w
    let sf ← encodeBv fb w
    return s!"(ite {sc} {st} {sf})"
  if let some s ← tryEncodeUfApp e (.bv w) then
    return s
  freshVar e (.bv w) none (lossy := !e.isFVar)

/-- Encode a Lean `Bool` expression `b` as an SMT `Bool` formula representing `b = true`. -/
private partial def encodeBool (e : Expr) : EncM String := do
  let e ← unfoldLetFVar e
  if e.isConstOf ``Bool.true then return "true"
  if e.isConstOf ``Bool.false then return "false"
  if e.isAppOfArity ``Bool.not 1 then
    return s!"(not {← encodeBool (e.getArg! 0)})"
  if e.isAppOfArity ``Bool.and 2 then
    return s!"(and {← encodeBool (e.getArg! 0)} {← encodeBool (e.getArg! 1)})"
  if e.isAppOfArity ``Bool.or 2 then
    return s!"(or {← encodeBool (e.getArg! 0)} {← encodeBool (e.getArg! 1)})"
  if e.isAppOfArity ``Bool.xor 2 then
    return s!"(xor {← encodeBool (e.getArg! 0)} {← encodeBool (e.getArg! 1)})"
  if e.isAppOfArity ``decide 2 then
    return ← encodeProp (e.getArg! 0)
  if e.isAppOfArity ``BEq.beq 4 then
    let ty := e.getArg! 0
    return ← encodeEq ty (e.getArg! 2) (e.getArg! 3)
  if e.isAppOfArity ``bne 4 then
    let ty := e.getArg! 0
    return s!"(not {← encodeEq ty (e.getArg! 2) (e.getArg! 3)})"
  if e.isAppOfArity ``BitVec.slt 3 then
    if let some w ← getNatVal? (e.getArg! 0) then
      if w > 0 then
        return s!"(bvslt {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``BitVec.sle 3 then
    if let some w ← getNatVal? (e.getArg! 0) then
      if w > 0 then
        return s!"(bvsle {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})"
  if e.isAppOfArity ``BitVec.msb 2 then
    if let some w ← getNatVal? (e.getArg! 0) then
      if w > 0 then
        let sx ← encodeBv (e.getArg! 1) w
        return s!"(= ((_ extract {w - 1} {w - 1}) {sx}) (_ bv1 1))"
  if e.isAppOfArity ``BitVec.getLsbD 3 then
    if let (some w, some i) := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 2)) then
      if w > 0 then
        if i < w then
          let sx ← encodeBv (e.getArg! 1) w
          return s!"(= ((_ extract {i} {i}) {sx}) (_ bv1 1))"
        else
          return "false"
  if e.isAppOfArity ``BitVec.getMsbD 3 then
    if let (some w, some i) := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 2)) then
      if w > 0 then
        if i < w then
          let bitIdx := w - 1 - i
          let sx ← encodeBv (e.getArg! 1) w
          return s!"(= ((_ extract {bitIdx} {bitIdx}) {sx}) (_ bv1 1))"
        else
          return "false"
  if e.isAppOfArity ``ite 5 then
    return s!"(ite {← encodeProp (e.getArg! 1)} {← encodeBool (e.getArg! 3)} {← encodeBool (e.getArg! 4)})"
  if e.isAppOfArity ``cond 4 then
    return s!"(ite {← encodeBool (e.getArg! 1)} {← encodeBool (e.getArg! 2)} {← encodeBool (e.getArg! 3)})"
  if let some (c, tb, fb) := tryUnwrapDite e then
    return s!"(ite {← encodeProp c} {← encodeBool tb} {← encodeBool fb})"
  if let some s ← tryEncodeUfApp e .bool then
    return s
  -- Abstract `e = true : Prop` as a Boolean variable!
  let eqTrue := mkApp3 (mkConst ``Eq [1]) (mkConst ``Bool) e (mkConst ``Bool.true)
  freshVar eqTrue .bool none (lossy := !e.isFVar)

/-- Encode equality `a = b` at type `ty`. -/
private partial def encodeEq (ty a b : Expr) : EncM String := do
  let ty ← whnf ty
  if ty.isConstOf ``Int then
    return s!"(= {← encodeInt a} {← encodeInt b})"
  if ty.isConstOf ``Nat then
    return s!"(= {← encodeNatAsInt a} {← encodeNatAsInt b})"
  if let some w ← getBitVecWidth? ty then
    if w > 0 then
      return s!"(= {← encodeBv a w} {← encodeBv b w})"
  if let some (uName, w) ← getUIntInfo? ty then
    return s!"(= {← encodeUIntAsBv a uName w} {← encodeUIntAsBv b uName w})"
  if ty.isConstOf ``Bool then
    let a ← unfoldLetFVar a
    let b ← unfoldLetFVar b
    if b.isConstOf ``Bool.true then
      return ← encodeBool a
    if b.isConstOf ``Bool.false then
      return s!"(not {← encodeBool a})"
    if a.isConstOf ``Bool.true then
      return ← encodeBool b
    if a.isConstOf ``Bool.false then
      return s!"(not {← encodeBool b})"
    return s!"(= {← encodeBool a} {← encodeBool b})"
  if ty.isProp then
    return s!"(= {← encodeProp a} {← encodeProp b})"
  freshVar (← mkEq a b) .bool none (lossy := true)

/-- Encode a Lean `Prop` expression `e` as an SMT `Bool` formula. -/
private partial def encodeProp (e : Expr) : EncM String := do
  let e ← unfoldLetFVar e
  if e.isConstOf ``True then return "true"
  if e.isConstOf ``False then return "false"
  if e.isAppOfArity ``Not 1 then
    return s!"(not {← encodeProp (e.getArg! 0)})"
  if e.isAppOfArity ``And 2 then
    return s!"(and {← encodeProp (e.getArg! 0)} {← encodeProp (e.getArg! 1)})"
  if e.isAppOfArity ``Or 2 then
    return s!"(or {← encodeProp (e.getArg! 0)} {← encodeProp (e.getArg! 1)})"
  if e.isAppOfArity ``Iff 2 then
    return s!"(= {← encodeProp (e.getArg! 0)} {← encodeProp (e.getArg! 1)})"
  if let .forallE _ d body _ := e then
    if !body.hasLooseBVars && (← isProp d) then
      return s!"(=> {← encodeProp d} {← encodeProp body})"
  if e.isAppOfArity ``Eq 3 then
    return ← encodeEq (e.getArg! 0) (e.getArg! 1) (e.getArg! 2)
  if e.isAppOfArity ``Ne 3 then
    return s!"(not {← encodeEq (e.getArg! 0) (e.getArg! 1) (e.getArg! 2)})"
  if e.isAppOfArity ``LE.le 4 then
    let ty ← whnf (e.getArg! 0)
    let a := e.getArg! 2
    let b := e.getArg! 3
    if ty.isConstOf ``Int then return s!"(<= {← encodeInt a} {← encodeInt b})"
    if ty.isConstOf ``Nat then return s!"(<= {← encodeNatAsInt a} {← encodeNatAsInt b})"
    if let some w ← getBitVecWidth? ty then
      if w > 0 then return s!"(bvule {← encodeBv a w} {← encodeBv b w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return s!"(bvule {← encodeUIntAsBv a uName w} {← encodeUIntAsBv b uName w})"
  if e.isAppOfArity ``LT.lt 4 then
    let ty ← whnf (e.getArg! 0)
    let a := e.getArg! 2
    let b := e.getArg! 3
    if ty.isConstOf ``Int then return s!"(< {← encodeInt a} {← encodeInt b})"
    if ty.isConstOf ``Nat then return s!"(< {← encodeNatAsInt a} {← encodeNatAsInt b})"
    if let some w ← getBitVecWidth? ty then
      if w > 0 then return s!"(bvult {← encodeBv a w} {← encodeBv b w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return s!"(bvult {← encodeUIntAsBv a uName w} {← encodeUIntAsBv b uName w})"
  if e.isAppOfArity ``GE.ge 4 then
    let ty ← whnf (e.getArg! 0)
    let a := e.getArg! 2
    let b := e.getArg! 3
    if ty.isConstOf ``Int then return s!"(<= {← encodeInt b} {← encodeInt a})"
    if ty.isConstOf ``Nat then return s!"(<= {← encodeNatAsInt b} {← encodeNatAsInt a})"
    if let some w ← getBitVecWidth? ty then
      if w > 0 then return s!"(bvule {← encodeBv b w} {← encodeBv a w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return s!"(bvule {← encodeUIntAsBv b uName w} {← encodeUIntAsBv a uName w})"
  if e.isAppOfArity ``GT.gt 4 then
    let ty ← whnf (e.getArg! 0)
    let a := e.getArg! 2
    let b := e.getArg! 3
    if ty.isConstOf ``Int then return s!"(< {← encodeInt b} {← encodeInt a})"
    if ty.isConstOf ``Nat then return s!"(< {← encodeNatAsInt b} {← encodeNatAsInt a})"
    if let some w ← getBitVecWidth? ty then
      if w > 0 then return s!"(bvult {← encodeBv b w} {← encodeBv a w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return s!"(bvult {← encodeUIntAsBv b uName w} {← encodeUIntAsBv a uName w})"
  if e.isAppOfArity ``ite 5 then
    return s!"(ite {← encodeProp (e.getArg! 1)} {← encodeProp (e.getArg! 3)} {← encodeProp (e.getArg! 4)})"
  if let some (c, tb, fb) := tryUnwrapDite e then
    return s!"(ite {← encodeProp c} {← encodeProp tb} {← encodeProp fb})"
  if let some s ← tryEncodeUfApp e .bool then
    return s
  freshVar e .bool none (lossy := !e.isFVar)

/-- Try encoding an uninterpreted function application `f a_1 ... a_k` where `f` is a local `FVar`
    or non-primitive constant applied to non-dependent `Int`/`Nat`/`BitVec`/`UInt*`/`Bool`/`Prop`
    arguments. Constant heads mark `hasAbstractedTerms := true` so solver `sat` results are never
    misreported as counterexamples. -/
private partial def tryEncodeUfApp (e : Expr) (retSort : CertSort) : EncM (Option String) := do
  let fn := e.getAppFn
  let args := e.getAppArgs
  if args.isEmpty then
    return none
  if !fn.isFVar && !fn.isConst then
    return none
  if let .const nm _ := fn then
    if isExcludedUfHead nm then
      return none
  let some retKind ← classifyUfType? (← inferType e) | return none
  if retKind.toCertSort != retSort then
    return none
  -- Find the maximal trailing suffix of encodable arguments.
  let mut argStart := args.size
  let mut revKinds : Array UfValKind := #[]
  while argStart > 0 do
    let idx := argStart - 1
    let a := args[idx]!
    let aTy ← inferType a
    if let some k ← classifyUfType? aTy then
      revKinds := revKinds.push k
      argStart := idx
    else
      break
  if revKinds.isEmpty then
    return none
  let argKinds := revKinds.reverse
  let fnPrefix := mkAppN fn (args.extract 0 argStart)
  -- Verify `fnPrefix` has a non-dependent arrow type across the trailing `argKinds.size` args.
  let mut curTy ← whnf (← inferType fnPrefix)
  for _ in [0 : argKinds.size] do
    match curTy with
    | .forallE _ _ body _ =>
      if body.hasLooseBVars then
        return none
      curTy ← whnf body
    | _ => return none
  -- Build a type-exact wrapper lambda whose domain/codomain match `reconstructTerms` Lean types.
  let allDirect := retKind.isDirect && argKinds.all (·.isDirect)
  let wrapperFn : Expr :=
    if allDirect then
      fnPrefix
    else
      let k := argKinds.size
      let adaptedArgs : Array Expr := (Array.range k).map fun i =>
        let bv := mkBVar (k - 1 - i)
        match argKinds[i]! with
        | .int | .bv _ | .prop => bv
        | .nat => mkApp (mkConst ``Int.toNat) bv
        | .uint uName _ => mkUIntOfBitVec uName bv
        | .bool => mkApp2 (mkConst ``decide) bv (mkApp (mkConst ``Classical.propDecidable) bv)
      let rawApp := mkAppN fnPrefix adaptedArgs
      let body := match retKind with
        | .int | .bv _ | .prop => rawApp
        | .nat => mkApp (mkConst ``Int.ofNat) rawApp
        | .uint uName _ => mkUIntToBitVec uName rawApp
        | .bool => mkApp3 (mkConst ``Eq [1]) (mkConst ``Bool) rawApp (mkConst ``Bool.true)
      (Array.range k).foldr (fun i acc =>
        mkLambda ((`_x).appendIndexAfter i) .default argKinds[i]!.smtLeanType acc) body
  -- Encode trailing argument expressions.
  let mut argSorts : Array CertSort := #[]
  let mut argStrs : Array String := #[]
  for i in [0 : argKinds.size] do
    let a := args[argStart + i]!
    let k := argKinds[i]!
    argSorts := argSorts.push k.toCertSort
    let s ← match k with
      | .int => encodeInt a
      | .nat => encodeNatAsInt a
      | .bv w => encodeBv a w
      | .uint uName w => encodeUIntAsBv a uName w
      | .bool => encodeBool a
      | .prop => encodeProp a
    argStrs := argStrs.push s
  if !fn.isFVar || argStart > 0 then
    modify fun s => { s with hasAbstractedTerms := true }
  let ufName ← registerUf wrapperFn argSorts retSort
  return some s!"({ufName} {" ".intercalate argStrs.toList})"

end

/-- Encode all hypotheses in the current `False` goal `g` into an `EncodedGoal`. -/
def encodeFalseGoal (g : MVarId) : MetaM EncodedGoal := g.withContext do
  let runEnc : EncM Unit := do
    let lctx ← getLCtx
    for ldecl in lctx do
      if ldecl.isAuxDecl then continue
      let ty ← instantiateMVars ldecl.type
      if !(← isProp ty) then continue
      let smt ← encodeProp ty
      if smt == "true" then continue
      modify fun s => {
        s with
        assertStrs := s.assertStrs.push smt
        assertProofs := s.assertProofs.push (ty, ldecl.toExpr)
      }
  let (_, st) ← runEnc.run {}
  let mut lines : Array String := #["(set-logic ALL)"]
  for d in st.decls do
    lines := lines.push d
  for a in st.assertStrs do
    lines := lines.push s!"(assert {a})"
  lines := lines.push "(check-sat)"
  return {
    script := "\n".intercalate lines.toList ++ "\n"
    varExprs := st.varExprs
    ufExprs := st.ufExprs
    asserts := st.assertProofs
    hasAbstractedTerms := st.hasAbstractedTerms
  }

end ProofLib.BV.BvSmt
