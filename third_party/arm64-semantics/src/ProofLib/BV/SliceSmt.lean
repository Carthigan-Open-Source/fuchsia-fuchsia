/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Bytes
public import ProofLib.BV.BvSmt
public meta import Lean
meta import ProofLib.Pure.Bytes
meta import ProofLib.BV.BvSmt

/-!
# Proof-Producing Byte-Slice Theory Tactic (`ProofLib.BV.SliceSmt`)

- **Layer / Role**: Untrusted proof-automation tactic (`ProofLib:Proof`, zero TCB edits,
  zero `Lean.ofReduceBool`, strictly `[propext, Classical.choice, Quot.sound]`).
- **Purpose**: Encodes `List (BitVec 8)` equalities over `Carbon.Pure.readSlice`,
  `Carbon.Pure.writeSlice`, `++`, `List.take`, `List.drop`, `Arm64.leBytes*`,
  `Arm64.word*OfBytesLE`, `List.replicate _ 0#8`, and byte literals together with the local
  arithmetic/bitvector context into a JSON `SliceRequest`, invokes `bv-smt --solve-slice`,
  and replays the returned `SliceProof` tree 1-to-1 into a kernel-checked Lean proof term
  using `ProofLib.Pure.Bytes` lemmas, `omega`, and `bv_smt`.
-/

set_option autoImplicit false

public meta section

namespace ProofLib.BV.SliceSmt

open Lean Meta Elab Tactic

/-! ## 1. Options -/

register_option proofLib.slice.timeoutMs : Nat := {
  defValue := 2000
  descr := "Wall-clock timeout in milliseconds for `bv-smt --solve-slice`."
}

register_option proofLib.slice.trace : Bool := {
  defValue := false
  descr := "Log `slice_smt` JSON requests, returned proof trees, and replay diagnostics."
}

/-! ## 2. Slice AST & Proof Certificate Types (Mirroring `tools/bv-smt/src/slice.rs`) -/

private inductive SliceExpr where
  | var (id : Nat) (len : String)
  | readSlice (base : SliceExpr) (off len : String)
  | writeSlice (base : SliceExpr) (off : String) (patch : SliceExpr)
  | append (left right : SliceExpr)
  | take (base : SliceExpr) (n : String)
  | drop (base : SliceExpr) (n : String)
  | leBytes (width wordId : Nat) (wordSmt? : Option String)
  | wordOfBytes (width : Nat) (base : SliceExpr) (off : String)
  | repeatZero (len : String)
  | litBytes (bytes : Array UInt8)
  deriving Repr, Inhabited

private partial def SliceExpr.toJson : SliceExpr → Json
  | .var id len =>
    Json.mkObj [("op", Json.str "Var"), ("id", Json.num id), ("len", Json.str len)]
  | .readSlice base off len =>
    Json.mkObj [
      ("op", Json.str "ReadSlice"),
      ("base", base.toJson),
      ("off", Json.str off),
      ("len", Json.str len)
    ]
  | .writeSlice base off patch =>
    Json.mkObj [
      ("op", Json.str "WriteSlice"),
      ("base", base.toJson),
      ("off", Json.str off),
      ("patch", patch.toJson)
    ]
  | .append left right =>
    Json.mkObj [
      ("op", Json.str "Append"),
      ("left", left.toJson),
      ("right", right.toJson)
    ]
  | .take base n =>
    Json.mkObj [("op", Json.str "Take"), ("base", base.toJson), ("n", Json.str n)]
  | .drop base n =>
    Json.mkObj [("op", Json.str "Drop"), ("base", base.toJson), ("n", Json.str n)]
  | .leBytes width wordId wordSmt? =>
    let fields : List (String × Json) := [
      ("op", Json.str "LeBytes"),
      ("width", Json.num width),
      ("word_id", Json.num wordId)
    ]
    let fields := match wordSmt? with
      | some s => fields ++ [("word_smt", Json.str s)]
      | none => fields
    Json.mkObj fields
  | .wordOfBytes width base off =>
    Json.mkObj [
      ("op", Json.str "WordOfBytes"),
      ("width", Json.num width),
      ("base", base.toJson),
      ("off", Json.str off)
    ]
  | .repeatZero len =>
    Json.mkObj [("op", Json.str "RepeatZero"), ("len", Json.str len)]
  | .litBytes bytes =>
    Json.mkObj [
      ("op", Json.str "LitBytes"),
      ("bytes", Json.arr (bytes.map fun b => Json.num b.toNat))
    ]

private inductive SliceProof where
  | refl
  | trans (p1 p2 : SliceProof)
  | symm (p : SliceProof)
  | congRead (baseP : SliceProof)
  | congWrite (baseP patchP : SliceProof)
  | congAppend (leftP rightP : SliceProof)
  | takeToReadSlice
  | dropToReadSlice
  | dropTakeToReadSlice
  | readWriteSame
  | readWriteDisjoint
  | readWriteSub
  | readSplit (splitKSmt : String) (leftP rightP : SliceProof)
  | readRead
  | readAppendLeft
  | readAppendRight
  | readAppendSpan
  | readFull
  | readZero
  | writeWriteSame
  | writeWriteAdjacent
  | writeWriteComm
  | writeOfRead
  | leBytesWordOfBytes (width : Nat)
  | appendAssoc
  | appendNilLeft
  | appendNilRight
  | eqBv
  | eqBase
  deriving Repr, Inhabited

private inductive SliceResponse where
  | proved (proof : SliceProof)
  | unknown (reason : String)
  deriving Repr, Inhabited

private def jField (j : Json) (k : String) : Except String Json :=
  j.getObjVal? k

private partial def parseSliceProof (j : Json) : Except String SliceProof := do
  let rule ← (← jField j "rule").getStr?
  match rule with
  | "Refl" => return .refl
  | "Trans" =>
    return .trans (← parseSliceProof (← jField j "p1")) (← parseSliceProof (← jField j "p2"))
  | "Symm" =>
    return .symm (← parseSliceProof (← jField j "p"))
  | "CongRead" =>
    return .congRead (← parseSliceProof (← jField j "base_p"))
  | "CongWrite" =>
    return .congWrite
      (← parseSliceProof (← jField j "base_p"))
      (← parseSliceProof (← jField j "patch_p"))
  | "CongAppend" =>
    return .congAppend
      (← parseSliceProof (← jField j "left_p"))
      (← parseSliceProof (← jField j "right_p"))
  | "TakeToReadSlice" => return .takeToReadSlice
  | "DropToReadSlice" => return .dropToReadSlice
  | "DropTakeToReadSlice" => return .dropTakeToReadSlice
  | "ReadWriteSame" => return .readWriteSame
  | "ReadWriteDisjoint" => return .readWriteDisjoint
  | "ReadWriteSub" => return .readWriteSub
  | "ReadSplit" =>
    return .readSplit
      (← (← jField j "split_k_smt").getStr?)
      (← parseSliceProof (← jField j "left_p"))
      (← parseSliceProof (← jField j "right_p"))
  | "ReadRead" => return .readRead
  | "ReadAppendLeft" => return .readAppendLeft
  | "ReadAppendRight" => return .readAppendRight
  | "ReadAppendSpan" => return .readAppendSpan
  | "ReadFull" => return .readFull
  | "ReadZero" => return .readZero
  | "WriteWriteSame" => return .writeWriteSame
  | "WriteWriteAdjacent" => return .writeWriteAdjacent
  | "WriteWriteComm" => return .writeWriteComm
  | "WriteOfRead" => return .writeOfRead
  | "LeBytesWordOfBytes" =>
    return .leBytesWordOfBytes (← (← jField j "width").getNat?)
  | "AppendAssoc" => return .appendAssoc
  | "AppendNilLeft" => return .appendNilLeft
  | "AppendNilRight" => return .appendNilRight
  | "EqBv" => return .eqBv
  | "EqBase" => return .eqBase
  | other => throw s!"unknown SliceProof rule `{other}`"

private def parseSliceResponse (jsonStr : String) : Except String SliceResponse := do
  let j ← Json.parse jsonStr
  let status ← (← jField j "status").getStr?
  match status with
  | "proved" => return .proved (← parseSliceProof (← jField j "proof"))
  | "unknown" => return .unknown (← (← jField j "reason").getStr?)
  | other => throw s!"unknown SliceResponse status `{other}`"

/-! ## 3. `bv-smt --solve-slice` Process Runner -/

private def runSliceSmt (reqJson : String) (timeoutMs : Nat) : CoreM SliceResponse := do
  let bin ← ProofLib.BV.BvSmt.findBvSmt
  let child ← IO.Process.spawn {
    cmd := bin.toString
    args := #["--solve-slice", "--timeout-ms", toString timeoutMs]
    stdin := .piped
    stdout := .piped
    stderr := .piped
  }
  let child ← do
    let (stdin, child) ← child.takeStdin
    stdin.putStr reqJson
    stdin.flush
    pure child
  let stdout ← child.stdout.readToEnd
  let stderr ← child.stderr.readToEnd
  let exitCode ← child.wait
  if exitCode != 0 then
    throwError "slice_smt: solver exited with code {exitCode}: {stderr.trimAscii.toString}"
  match parseSliceResponse stdout.trimAscii.toString with
  | .ok resp => return resp
  | .error err => throwError "slice_smt: failed to parse solver response: {err}\nraw: {stdout}"

/-! ## 4. Expression Helpers & `QF_UFBVLIA` + Byte-Slice Encoder -/

private def bv8Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 8)

private def listBV8Ty : Expr := mkApp (mkConst ``List [0]) bv8Ty

private def mkNilBV8 : Expr := mkApp (mkConst ``List.nil [0]) bv8Ty

private def mkListLen (e : Expr) : Expr := mkApp2 (mkConst ``List.length [0]) bv8Ty e

private def mkReadSlice (bs off len : Expr) : Expr :=
  mkApp3 (mkConst ``Carbon.Pure.readSlice) bs off len

private def mkWriteSlice (bs off patch : Expr) : Expr :=
  mkApp3 (mkConst ``Carbon.Pure.writeSlice) bs off patch

private def mkTakeBV8 (n bs : Expr) : Expr :=
  mkApp3 (mkConst ``List.take [0]) bv8Ty n bs

private def mkDropBV8 (n bs : Expr) : Expr :=
  mkApp3 (mkConst ``List.drop [0]) bv8Ty n bs

private def mkAppendBV8 (a b : Expr) : MetaM Expr :=
  mkAppM ``HAppend.hAppend #[a, b]

private def mkNatAdd (a b : Expr) : MetaM Expr :=
  mkAppM ``HAdd.hAdd #[a, b]

private def mkNatSub (a b : Expr) : MetaM Expr :=
  mkAppM ``HSub.hSub #[a, b]

private def mkNatMul (a b : Expr) : MetaM Expr :=
  mkAppM ``HMul.hMul #[a, b]

private def mkNatDiv (a b : Expr) : MetaM Expr :=
  mkAppM ``HDiv.hDiv #[a, b]

private def mkNatMod (a b : Expr) : MetaM Expr :=
  mkAppM ``HMod.hMod #[a, b]

private def mkNatLe (a b : Expr) : MetaM Expr :=
  mkAppM ``LE.le #[a, b]

private def mkNatLt (a b : Expr) : MetaM Expr :=
  mkAppM ``LT.lt #[a, b]

/-- Fast definitional equality that avoids unfolding semireducible byte/slice definitions
    (such as `readSlice`, `writeSlice`, `leBytes128`, `word128OfBytesLE`). -/
private def isFastDefEq (a b : Expr) : MetaM Bool := do
  if a == b then
    return true
  withTransparency .reducible (isDefEq a b)

/-- Unfold metadata, metavariables, inline `let`, and local `let` FVars. -/
private partial def normHead (e : Expr) : MetaM Expr := do
  let e := (← instantiateMVars e).consumeMData
  if e.isLet then
    return ← normHead (e.letBody!.instantiate1 e.letValue!)
  if e.isFVar then
    if let some val := (← e.fvarId!.getDecl).value? then
      return ← normHead val
  return e

private def getNatVal? (e : Expr) : MetaM (Option Nat) := do
  let e ← normHead e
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

private def getUIntNatValue? (e : Expr) (uName : Name) (w : Nat) : MetaM (Option Nat) := do
  let e ← normHead e
  if e.isAppOfArity ``OfNat.ofNat 3 then
    if let some n ← getNatVal? (e.getArg! 1) then
      return some (n % (2 ^ w))
  let ofNatNm := uName ++ `ofNat
  let ofNatLTNm := uName ++ `ofNatLT
  let ofBvNm := uName ++ `ofBitVec
  let mkNm := uName ++ `mk
  if e.isAppOfArity ofNatNm 1 then
    if let some n ← getNatVal? (e.getArg! 0) then
      return some (n % (2 ^ w))
  if e.isAppOfArity ofNatLTNm 2 then
    if let some n ← getNatVal? (e.getArg! 0) then
      return some (n % (2 ^ w))
  if e.isAppOfArity ofBvNm 1 || e.isAppOfArity mkNm 1 then
    if let some ⟨_, bv⟩ ← getBitVecValue? (e.getArg! 0) then
      return some bv.toNat
  return none

private def tryUnwrapDite (e : Expr) : Option (Expr × Expr × Expr) :=
  if e.isAppOfArity ``dite 5 then
    let c := e.getArg! 1
    match e.getArg! 3, e.getArg! 4 with
    | .lam _ _ tb _, .lam _ _ fb _ =>
      if !tb.hasLooseBVars && !fb.hasLooseBVars then some (c, tb, fb) else none
    | _, _ => none
  else none

private def matchAppend? (e : Expr) : MetaM (Option (Expr × Expr)) := do
  let e ← normHead e
  if e.isAppOfArity ``HAppend.hAppend 6 then
    return some (e.getArg! 4, e.getArg! 5)
  if e.isAppOfArity ``List.append 3 then
    return some (e.getArg! 1, e.getArg! 2)
  return none

private def isNilExpr (e : Expr) : MetaM Bool := do
  let e ← normHead e
  return e.isAppOfArity ``List.nil 1

private partial def matchLitBytes? (e : Expr) : MetaM (Option (Array UInt8)) := do
  let e ← normHead e
  if e.isAppOfArity ``List.nil 1 then
    return some #[]
  if e.isAppOfArity ``List.cons 3 then
    let hd ← normHead (e.getArg! 1)
    let some ⟨8, bv⟩ ← getBitVecValue? hd | return none
    let some tl ← matchLitBytes? (e.getArg! 2) | return none
    return some (#[UInt8.ofNat bv.toNat] ++ tl)
  return none

private def matchRepeatZero? (e : Expr) : MetaM (Option Expr) := do
  let e ← normHead e
  if e.isAppOfArity ``List.replicate 3 then
    let v ← normHead (e.getArg! 2)
    if let some ⟨8, bv⟩ ← getBitVecValue? v then
      if bv.toNat == 0 then
        return some (e.getArg! 1)
  return none

private def matchWordOfBytes? (e : Expr) : MetaM (Option (Nat × Expr × Expr)) := do
  let e ← normHead e
  let check (leNm wordNm : Name) (w : Nat) : MetaM (Option (Nat × Expr × Expr)) := do
    if e.isAppOfArity leNm 1 then
      let arg ← normHead (e.getArg! 0)
      if arg.isAppOfArity wordNm 2 then
        return some (w, arg.getArg! 0, arg.getArg! 1)
    return none
  if let some r ← check ``Arm64.leBytes16 ``Arm64.word16OfBytesLE 16 then return some r
  if let some r ← check ``Arm64.leBytes32 ``Arm64.word32OfBytesLE 32 then return some r
  if let some r ← check ``Arm64.leBytes64 ``Arm64.word64OfBytesLE 64 then return some r
  if let some r ← check ``Arm64.leBytes128 ``Arm64.word128OfBytesLE 128 then return some r
  return none

private def matchLeBytes? (e : Expr) : MetaM (Option (Nat × Expr)) := do
  let e ← normHead e
  if e.isAppOfArity ``Arm64.leBytes16 1 then return some (16, e.getArg! 0)
  if e.isAppOfArity ``Arm64.leBytes32 1 then return some (32, e.getArg! 0)
  if e.isAppOfArity ``Arm64.leBytes64 1 then return some (64, e.getArg! 0)
  if e.isAppOfArity ``Arm64.leBytes128 1 then return some (128, e.getArg! 0)
  return none

private def intLitToSmt (n : Int) : String :=
  if n < 0 then s!"(- {n.natAbs})" else s!"{n}"

private def bvLitToSmt (w n : Nat) : String :=
  s!"(_ bv{n % (2 ^ w)} {w})"

private structure SliceEncState where
  decls : Array String := #[]
  asserts : Array String := #[]
  nextVarId : Nat := 0
  exprToSmtVar : Std.HashMap Expr String := {}
  boolRefCount : Std.HashMap String Nat := {}
  listEqBoolVars : Std.HashSet String := {}
  varToNatExpr : Std.HashMap String Expr := {}
  varToIntExpr : Std.HashMap String Expr := {}
  varToBvExpr : Std.HashMap String (Nat × Expr) := {}
  smtToNatExpr : Std.HashMap String Expr := {}
  smtToBvExpr : Std.HashMap String (Nat × Expr) := {}
  -- Slice variable & word tables.
  nextSliceVarId : Nat := 0
  sliceExprToId : Std.HashMap Expr Nat := {}
  nextWordId : Nat := 0
  wordExprToId : Std.HashMap Expr Nat := {}

private abbrev SliceEncM := StateRefT SliceEncState MetaM

private def recordNatMapping (s : String) (e : Expr) : SliceEncM String := do
  modify fun st =>
    if st.smtToNatExpr.contains s then st
    else { st with smtToNatExpr := st.smtToNatExpr.insert s e }
  return s

private def recordBvMapping (s : String) (w : Nat) (e : Expr) : SliceEncM String := do
  modify fun st =>
    if st.smtToBvExpr.contains s then st
    else { st with smtToBvExpr := st.smtToBvExpr.insert s (w, e) }
  return s

private def freshNatVar (e : Expr) : SliceEncM String := do
  let st ← get
  if let some nm := st.exprToSmtVar.get? e then
    return nm
  let idx := st.nextVarId
  let nm := s!"v_{idx}"
  modify fun s => {
    s with
    nextVarId := idx + 1
    decls := s.decls.push s!"(declare-const {nm} Int)"
    asserts := s.asserts.push s!"(<= 0 {nm})"
    exprToSmtVar := s.exprToSmtVar.insert e nm
    varToNatExpr := s.varToNatExpr.insert nm e
    smtToNatExpr := s.smtToNatExpr.insert nm e
  }
  return nm

private def freshIntVar (e : Expr) : SliceEncM String := do
  let st ← get
  if let some nm := st.exprToSmtVar.get? e then
    return nm
  let idx := st.nextVarId
  let nm := s!"v_{idx}"
  modify fun s => {
    s with
    nextVarId := idx + 1
    decls := s.decls.push s!"(declare-const {nm} Int)"
    exprToSmtVar := s.exprToSmtVar.insert e nm
    varToIntExpr := s.varToIntExpr.insert nm e
  }
  return nm

private def freshBvVar (e : Expr) (w : Nat) : SliceEncM String := do
  let st ← get
  if let some nm := st.exprToSmtVar.get? e then
    return nm
  let idx := st.nextVarId
  let nm := s!"v_{idx}"
  modify fun s => {
    s with
    nextVarId := idx + 1
    decls := s.decls.push s!"(declare-const {nm} (_ BitVec {w}))"
    exprToSmtVar := s.exprToSmtVar.insert e nm
    varToBvExpr := s.varToBvExpr.insert nm (w, e)
    smtToBvExpr := s.smtToBvExpr.insert nm (w, e)
  }
  return nm

private def freshBoolVar (e : Expr) : SliceEncM String := do
  let key := e.cleanupAnnotations
  let st ← get
  if let some nm := st.exprToSmtVar.get? key then
    modify fun s => {
      s with
      boolRefCount := s.boolRefCount.insert nm (s.boolRefCount.getD nm 0 + 1)
    }
    return nm
  let idx := st.nextVarId
  let nm := s!"b_{idx}"
  modify fun s => {
    s with
    nextVarId := idx + 1
    decls := s.decls.push s!"(declare-const {nm} Bool)"
    exprToSmtVar := s.exprToSmtVar.insert key nm
    boolRefCount := s.boolRefCount.insert nm 1
  }
  return nm

private def internSliceVar (e : Expr) : SliceEncM Nat := do
  let st ← get
  if let some id := st.sliceExprToId.get? e then
    return id
  let id := st.nextSliceVarId
  modify fun s => {
    s with
    nextSliceVarId := id + 1
    sliceExprToId := s.sliceExprToId.insert e id
  }
  return id

private def internWordId (e : Expr) : SliceEncM Nat := do
  let st ← get
  if let some id := st.wordExprToId.get? e then
    return id
  let id := st.nextWordId
  modify fun s => {
    s with
    nextWordId := id + 1
    wordExprToId := s.wordExprToId.insert e id
  }
  return id

mutual

/-- Encode the length `xs.length` of a list expression `xs` structurally as an SMT `Int`. -/
private partial def encodeListLen (xs : Expr) : SliceEncM String := do
  let xs ← normHead xs
  let lenExpr := mkListLen xs
  if xs.isAppOfArity ``List.nil 1 then
    return ← recordNatMapping "0" lenExpr
  if xs.isAppOfArity ``List.cons 3 then
    if let some bs ← matchLitBytes? xs then
      return ← recordNatMapping s!"{bs.size}" lenExpr
    let tl ← encodeListLen (xs.getArg! 2)
    return ← recordNatMapping s!"(+ 1 {tl})" lenExpr
  if let some (a, b) ← matchAppend? xs then
    let la ← encodeListLen a
    let lb ← encodeListLen b
    return ← recordNatMapping s!"(+ {la} {lb})" lenExpr
  if xs.isAppOfArity ``List.replicate 3 then
    let n ← encodeNatAsInt (xs.getArg! 1)
    return ← recordNatMapping n lenExpr
  if xs.isAppOfArity ``Arm64.leBytes16 1 then return ← recordNatMapping "2" lenExpr
  if xs.isAppOfArity ``Arm64.leBytes32 1 then return ← recordNatMapping "4" lenExpr
  if xs.isAppOfArity ``Arm64.leBytes64 1 then return ← recordNatMapping "8" lenExpr
  if xs.isAppOfArity ``Arm64.leBytes128 1 then return ← recordNatMapping "16" lenExpr
  if xs.isAppOfArity ``Arm64.Obj.bytesOfWordLE 1 then return ← recordNatMapping "4" lenExpr
  if xs.isAppOfArity ``Arm64.Obj.bytesLE 2 then
    let n ← encodeNatAsInt (xs.getArg! 0)
    return ← recordNatMapping n lenExpr
  if xs.isAppOfArity ``Carbon.Pure.readSlice 3 then
    let bl ← encodeListLen (xs.getArg! 0)
    let off ← encodeNatAsInt (xs.getArg! 1)
    let len ← encodeNatAsInt (xs.getArg! 2)
    let s := s!"(ite (<= (+ {off} {len}) {bl}) {len} (ite (<= {off} {bl}) (- {bl} {off}) 0))"
    return ← recordNatMapping s lenExpr
  if xs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
    let bl ← encodeListLen (xs.getArg! 0)
    let off ← encodeNatAsInt (xs.getArg! 1)
    let pl ← encodeListLen (xs.getArg! 2)
    let s := s!"(+ (ite (<= {off} {bl}) {off} {bl}) (+ {pl} (ite (<= (+ {off} {pl}) {bl}) (- {bl} (+ {off} {pl})) 0)))"
    return ← recordNatMapping s lenExpr
  if xs.isAppOfArity ``List.take 3 then
    let n ← encodeNatAsInt (xs.getArg! 1)
    let bl ← encodeListLen (xs.getArg! 2)
    return ← recordNatMapping s!"(ite (<= {n} {bl}) {n} {bl})" lenExpr
  if xs.isAppOfArity ``List.drop 3 then
    let n ← encodeNatAsInt (xs.getArg! 1)
    let bl ← encodeListLen (xs.getArg! 2)
    return ← recordNatMapping s!"(ite (<= {n} {bl}) (- {bl} {n}) 0)" lenExpr
  -- Atomic list variable: encode `xs.length` as a shared non-negative Int variable.
  freshNatVar lenExpr

private partial def encodeNatAsInt (e : Expr) : SliceEncM String := do
  let e ← normHead e
  if let some n ← getNatValue? e then
    return ← recordNatMapping s!"{n}" e
  if e.isAppOfArity ``List.length 2 then
    let ty ← whnf (e.getArg! 0)
    if ← isDefEq ty bv8Ty then
      return ← encodeListLen (e.getArg! 1)
    let xs ← normHead (e.getArg! 1)
    let normE := mkApp2 e.getAppFn (e.getArg! 0) xs
    return ← freshNatVar normE
  if e.isAppOfArity ``BitVec.toNat 2 then
    if let some w ← getNatVal? (e.getArg! 0) then
      if w > 0 then
        let sx ← encodeBv (e.getArg! 1) w
        return ← recordNatMapping s!"(bv2nat {sx})" e
  if e.isAppOfArity ``UInt8.toNat 1 then
    return ← recordNatMapping s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt8 8})" e
  if e.isAppOfArity ``UInt16.toNat 1 then
    return ← recordNatMapping s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt16 16})" e
  if e.isAppOfArity ``UInt32.toNat 1 then
    return ← recordNatMapping s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt32 32})" e
  if e.isAppOfArity ``UInt64.toNat 1 then
    return ← recordNatMapping s!"(bv2nat {← encodeUIntAsBv (e.getArg! 0) ``UInt64 64})" e
  if e.isAppOfArity ``Nat.succ 1 then
    return ← recordNatMapping s!"(+ {← encodeNatAsInt (e.getArg! 0)} 1)" e
  if e.isAppOfArity ``HAdd.hAdd 6 then
    return ← recordNatMapping s!"(+ {← encodeNatAsInt (e.getArg! 4)} {← encodeNatAsInt (e.getArg! 5)})" e
  if e.isAppOfArity ``Nat.add 2 then
    return ← recordNatMapping s!"(+ {← encodeNatAsInt (e.getArg! 0)} {← encodeNatAsInt (e.getArg! 1)})" e
  if e.isAppOfArity ``HMul.hMul 6 then
    return ← recordNatMapping s!"(* {← encodeNatAsInt (e.getArg! 4)} {← encodeNatAsInt (e.getArg! 5)})" e
  if e.isAppOfArity ``Nat.mul 2 then
    return ← recordNatMapping s!"(* {← encodeNatAsInt (e.getArg! 0)} {← encodeNatAsInt (e.getArg! 1)})" e
  if e.isAppOfArity ``HDiv.hDiv 6 then
    return ← recordNatMapping s!"(div {← encodeNatAsInt (e.getArg! 4)} {← encodeNatAsInt (e.getArg! 5)})" e
  if e.isAppOfArity ``Nat.div 2 then
    return ← recordNatMapping s!"(div {← encodeNatAsInt (e.getArg! 0)} {← encodeNatAsInt (e.getArg! 1)})" e
  if e.isAppOfArity ``HMod.hMod 6 then
    return ← recordNatMapping s!"(mod {← encodeNatAsInt (e.getArg! 4)} {← encodeNatAsInt (e.getArg! 5)})" e
  if e.isAppOfArity ``Nat.mod 2 then
    return ← recordNatMapping s!"(mod {← encodeNatAsInt (e.getArg! 0)} {← encodeNatAsInt (e.getArg! 1)})" e
  if e.isAppOfArity ``HSub.hSub 6 then
    let sa ← encodeNatAsInt (e.getArg! 4)
    let sb ← encodeNatAsInt (e.getArg! 5)
    return ← recordNatMapping s!"(ite (<= {sb} {sa}) (- {sa} {sb}) 0)" e
  if e.isAppOfArity ``Nat.sub 2 then
    let sa ← encodeNatAsInt (e.getArg! 0)
    let sb ← encodeNatAsInt (e.getArg! 1)
    return ← recordNatMapping s!"(ite (<= {sb} {sa}) (- {sa} {sb}) 0)" e
  if e.isAppOfArity ``HPow.hPow 6 then
    if let (some b, some k) := (← getNatVal? (e.getArg! 4), ← getNatVal? (e.getArg! 5)) then
      if k ≤ 256 then
        return ← recordNatMapping s!"{b ^ k}" e
  if e.isAppOfArity ``Max.max 4 then
    let sa ← encodeNatAsInt (e.getArg! 2)
    let sb ← encodeNatAsInt (e.getArg! 3)
    return ← recordNatMapping s!"(ite (<= {sa} {sb}) {sb} {sa})" e
  if e.isAppOfArity ``Min.min 4 then
    let sa ← encodeNatAsInt (e.getArg! 2)
    let sb ← encodeNatAsInt (e.getArg! 3)
    return ← recordNatMapping s!"(ite (<= {sa} {sb}) {sa} {sb})" e
  if e.isAppOfArity ``Int.toNat 1 then
    let sa ← encodeInt (e.getArg! 0)
    return ← recordNatMapping s!"(ite (<= 0 {sa}) {sa} 0)" e
  if e.isAppOfArity ``Int.natAbs 1 then
    let sa ← encodeInt (e.getArg! 0)
    return ← recordNatMapping s!"(ite (<= 0 {sa}) {sa} (- {sa}))" e
  if e.isAppOfArity ``Bool.toNat 1 then
    let b ← normHead (e.getArg! 0)
    if b.isConstOf ``Bool.true then return ← recordNatMapping "1" e
    if b.isConstOf ``Bool.false then return ← recordNatMapping "0" e
    return ← recordNatMapping s!"(ite {← encodeBool b} 1 0)" e
  if e.isAppOfArity ``ite 5 then
    return ← recordNatMapping
      s!"(ite {← encodeProp (e.getArg! 1)} {← encodeNatAsInt (e.getArg! 3)} {← encodeNatAsInt (e.getArg! 4)})" e
  if e.isAppOfArity ``cond 4 then
    return ← recordNatMapping
      s!"(ite {← encodeBool (e.getArg! 1)} {← encodeNatAsInt (e.getArg! 2)} {← encodeNatAsInt (e.getArg! 3)})" e
  if let some (c, tb, fb) := tryUnwrapDite e then
    return ← recordNatMapping
      s!"(ite {← encodeProp c} {← encodeNatAsInt tb} {← encodeNatAsInt fb})" e
  freshNatVar e

private partial def encodeInt (e : Expr) : SliceEncM String := do
  let e ← normHead e
  if let some n ← getIntValue? e then
    return intLitToSmt n
  if e.isAppOfArity ``Int.ofNat 1 then return ← encodeNatAsInt (e.getArg! 0)
  if e.isAppOfArity ``Nat.cast 3 then return ← encodeNatAsInt (e.getArg! 2)
  if e.isAppOfArity ``NatCast.natCast 3 then return ← encodeNatAsInt (e.getArg! 2)
  if e.isAppOfArity ``HAdd.hAdd 6 then
    return s!"(+ {← encodeInt (e.getArg! 4)} {← encodeInt (e.getArg! 5)})"
  if e.isAppOfArity ``Int.add 2 then
    return s!"(+ {← encodeInt (e.getArg! 0)} {← encodeInt (e.getArg! 1)})"
  if e.isAppOfArity ``HSub.hSub 6 then
    return s!"(- {← encodeInt (e.getArg! 4)} {← encodeInt (e.getArg! 5)})"
  if e.isAppOfArity ``Int.sub 2 then
    return s!"(- {← encodeInt (e.getArg! 0)} {← encodeInt (e.getArg! 1)})"
  if e.isAppOfArity ``Neg.neg 3 then
    return s!"(- {← encodeInt (e.getArg! 2)})"
  if e.isAppOfArity ``Int.neg 1 then
    return s!"(- {← encodeInt (e.getArg! 0)})"
  if e.isAppOfArity ``HMul.hMul 6 then
    return s!"(* {← encodeInt (e.getArg! 4)} {← encodeInt (e.getArg! 5)})"
  if e.isAppOfArity ``Int.mul 2 then
    return s!"(* {← encodeInt (e.getArg! 0)} {← encodeInt (e.getArg! 1)})"
  if e.isAppOfArity ``Int.ediv 2 then
    return s!"(div {← encodeInt (e.getArg! 0)} {← encodeInt (e.getArg! 1)})"
  if e.isAppOfArity ``Int.emod 2 then
    return s!"(mod {← encodeInt (e.getArg! 0)} {← encodeInt (e.getArg! 1)})"
  if e.isAppOfArity ``HDiv.hDiv 6 then
    return s!"(div {← encodeInt (e.getArg! 4)} {← encodeInt (e.getArg! 5)})"
  if e.isAppOfArity ``HMod.hMod 6 then
    return s!"(mod {← encodeInt (e.getArg! 4)} {← encodeInt (e.getArg! 5)})"
  if e.isAppOfArity ``ite 5 then
    return s!"(ite {← encodeProp (e.getArg! 1)} {← encodeInt (e.getArg! 3)} {← encodeInt (e.getArg! 4)})"
  freshIntVar e

private partial def encodeUIntAsBv (e : Expr) (uName : Name) (w : Nat) : SliceEncM String := do
  let e ← normHead e
  if let some n ← getUIntNatValue? e uName w then
    return bvLitToSmt w n
  let ofNatNm := uName ++ `ofNat
  let ofNatLTNm := uName ++ `ofNatLT
  let ofBvNm := uName ++ `ofBitVec
  let mkNm := uName ++ `mk
  if e.isAppOfArity ofNatNm 1 then
    return s!"((_ int2bv {w}) {← encodeNatAsInt (e.getArg! 0)})"
  if e.isAppOfArity ofNatLTNm 2 then
    return s!"((_ int2bv {w}) {← encodeNatAsInt (e.getArg! 0)})"
  if e.isAppOfArity ofBvNm 1 || e.isAppOfArity mkNm 1 then
    return ← encodeBv (e.getArg! 0) w
  if e.isAppOfArity ``HAdd.hAdd 6 then
    return s!"(bvadd {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity ``HSub.hSub 6 then
    return s!"(bvsub {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity ``HMul.hMul 6 then
    return s!"(bvmul {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity ``HAnd.hAnd 6 then
    return s!"(bvand {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity ``HOr.hOr 6 then
    return s!"(bvor {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  if e.isAppOfArity ``HXor.hXor 6 then
    return s!"(bvxor {← encodeUIntAsBv (e.getArg! 4) uName w} {← encodeUIntAsBv (e.getArg! 5) uName w})"
  let toBvFn := match uName with
    | ``UInt8 => mkConst ``UInt8.toBitVec
    | ``UInt16 => mkConst ``UInt16.toBitVec
    | ``UInt32 => mkConst ``UInt32.toBitVec
    | _ => mkConst ``UInt64.toBitVec
  freshBvVar (mkApp toBvFn e) w

private partial def encodeBvShiftRhs? (rhs : Expr) (w : Nat) : SliceEncM (Option String) := do
  let rhs ← normHead rhs
  if let some k ← getNatVal? rhs then
    return some (bvLitToSmt w (min k w))
  if let some ⟨_, bv⟩ ← getBitVecValue? rhs then
    return some (bvLitToSmt w (min bv.toNat w))
  if rhs.isAppOfArity ``BitVec.toNat 2 then
    if let some rw ← getNatVal? (rhs.getArg! 0) then
      if rw == w then
        return some (← encodeBv (rhs.getArg! 1) w)
      else if rw > 0 && rw < w then
        return some s!"((_ zero_extend {w - rw}) {← encodeBv (rhs.getArg! 1) rw})"
  if let some rw ← getBitVecWidth? (← inferType rhs) then
    if rw == w then
      return some (← encodeBv rhs w)
    else if rw > 0 && rw < w then
      return some s!"((_ zero_extend {w - rw}) {← encodeBv rhs rw})"
  return none

private partial def encodeBv (e : Expr) (w : Nat) : SliceEncM String := do
  let e ← normHead e
  if e.isAppOfArity ``UInt8.toBitVec 1 && w == 8 then
    return ← recordBvMapping (← encodeUIntAsBv (e.getArg! 0) ``UInt8 8) w e
  if e.isAppOfArity ``UInt16.toBitVec 1 && w == 16 then
    return ← recordBvMapping (← encodeUIntAsBv (e.getArg! 0) ``UInt16 16) w e
  if e.isAppOfArity ``UInt32.toBitVec 1 && w == 32 then
    return ← recordBvMapping (← encodeUIntAsBv (e.getArg! 0) ``UInt32 32) w e
  if e.isAppOfArity ``UInt64.toBitVec 1 && w == 64 then
    return ← recordBvMapping (← encodeUIntAsBv (e.getArg! 0) ``UInt64 64) w e
  if let some ⟨_, bv⟩ ← getBitVecValue? e then
    return ← recordBvMapping (bvLitToSmt w bv.toNat) w e
  if e.isAppOfArity ``BitVec.allOnes 1 then
    return ← recordBvMapping (bvLitToSmt w (2 ^ w - 1)) w e
  if e.isAppOfArity ``BitVec.ofNat 2 then
    if let some n ← getNatVal? (e.getArg! 1) then
      return ← recordBvMapping (bvLitToSmt w n) w e
    return ← recordBvMapping s!"((_ int2bv {w}) {← encodeNatAsInt (e.getArg! 1)})" w e
  if e.isAppOfArity ``BitVec.ofNatLT 3 then
    if let some n ← getNatVal? (e.getArg! 1) then
      return ← recordBvMapping (bvLitToSmt w n) w e
    return ← recordBvMapping s!"((_ int2bv {w}) {← encodeNatAsInt (e.getArg! 1)})" w e
  if e.isAppOfArity ``BitVec.ofInt 2 then
    return ← recordBvMapping s!"((_ int2bv {w}) {← encodeInt (e.getArg! 1)})" w e
  if e.isAppOfArity ``BitVec.cast 4 then
    if let (some wn, some wm) := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if wn == w && wm == w then
        return ← encodeBv (e.getArg! 3) w
  if e.isAppOfArity ``HAdd.hAdd 6 then
    return ← recordBvMapping s!"(bvadd {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})" w e
  if e.isAppOfArity ``BitVec.add 3 then
    return ← recordBvMapping s!"(bvadd {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``HSub.hSub 6 then
    return ← recordBvMapping s!"(bvsub {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})" w e
  if e.isAppOfArity ``BitVec.sub 3 then
    return ← recordBvMapping s!"(bvsub {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``Neg.neg 3 then
    return ← recordBvMapping s!"(bvneg {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``BitVec.neg 2 then
    return ← recordBvMapping s!"(bvneg {← encodeBv (e.getArg! 1) w})" w e
  if e.isAppOfArity ``HMul.hMul 6 then
    return ← recordBvMapping s!"(bvmul {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})" w e
  if e.isAppOfArity ``BitVec.mul 3 then
    return ← recordBvMapping s!"(bvmul {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``HAnd.hAnd 6 then
    return ← recordBvMapping s!"(bvand {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})" w e
  if e.isAppOfArity ``BitVec.and 3 then
    return ← recordBvMapping s!"(bvand {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``HOr.hOr 6 then
    return ← recordBvMapping s!"(bvor {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})" w e
  if e.isAppOfArity ``BitVec.or 3 then
    return ← recordBvMapping s!"(bvor {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``HXor.hXor 6 then
    return ← recordBvMapping s!"(bvxor {← encodeBv (e.getArg! 4) w} {← encodeBv (e.getArg! 5) w})" w e
  if e.isAppOfArity ``BitVec.xor 3 then
    return ← recordBvMapping s!"(bvxor {← encodeBv (e.getArg! 1) w} {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``Complement.complement 3 then
    return ← recordBvMapping s!"(bvnot {← encodeBv (e.getArg! 2) w})" w e
  if e.isAppOfArity ``BitVec.not 2 then
    return ← recordBvMapping s!"(bvnot {← encodeBv (e.getArg! 1) w})" w e
  if e.isAppOfArity ``HShiftLeft.hShiftLeft 6 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 5) w then
      return ← recordBvMapping s!"(bvshl {← encodeBv (e.getArg! 4) w} {sb})" w e
  if e.isAppOfArity ``ShiftLeft.shiftLeft 4 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 3) w then
      return ← recordBvMapping s!"(bvshl {← encodeBv (e.getArg! 2) w} {sb})" w e
  if e.isAppOfArity ``BitVec.shiftLeft 3 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 2) w then
      return ← recordBvMapping s!"(bvshl {← encodeBv (e.getArg! 1) w} {sb})" w e
  if e.isAppOfArity ``HShiftRight.hShiftRight 6 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 5) w then
      return ← recordBvMapping s!"(bvlshr {← encodeBv (e.getArg! 4) w} {sb})" w e
  if e.isAppOfArity ``ShiftRight.shiftRight 4 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 3) w then
      return ← recordBvMapping s!"(bvlshr {← encodeBv (e.getArg! 2) w} {sb})" w e
  if e.isAppOfArity ``BitVec.ushiftRight 3 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 2) w then
      return ← recordBvMapping s!"(bvlshr {← encodeBv (e.getArg! 1) w} {sb})" w e
  if e.isAppOfArity ``BitVec.sshiftRight 3 then
    if let some sb ← encodeBvShiftRhs? (e.getArg! 2) w then
      return ← recordBvMapping s!"(bvashr {← encodeBv (e.getArg! 1) w} {sb})" w e
  if e.isAppOfArity ``BitVec.extractLsb' 4 then
    if let (some wx, some lo, some len) :=
        (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1), ← getNatVal? (e.getArg! 2)) then
      if wx > 0 && len > 0 && lo + len ≤ wx then
        return ← recordBvMapping s!"((_ extract {lo + len - 1} {lo}) {← encodeBv (e.getArg! 3) wx})" w e
  if e.isAppOfArity ``BitVec.setWidth 3 || e.isAppOfArity ``BitVec.zeroExtend 3 ||
      e.isAppOfArity ``BitVec.truncate 3 then
    if let (some wx, some w') := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if wx > 0 && w' > 0 then
        let sx ← encodeBv (e.getArg! 2) wx
        if w' == wx then return ← recordBvMapping sx w e
        else if w' > wx then return ← recordBvMapping s!"((_ zero_extend {w' - wx}) {sx})" w e
        else return ← recordBvMapping s!"((_ extract {w' - 1} 0) {sx})" w e
  if e.isAppOfArity ``BitVec.signExtend 3 then
    if let (some wx, some w') := (← getNatVal? (e.getArg! 0), ← getNatVal? (e.getArg! 1)) then
      if wx > 0 && w' > 0 then
        let sx ← encodeBv (e.getArg! 2) wx
        if w' == wx then return ← recordBvMapping sx w e
        else if w' > wx then return ← recordBvMapping s!"((_ sign_extend {w' - wx}) {sx})" w e
        else return ← recordBvMapping s!"((_ extract {w' - 1} 0) {sx})" w e
  if e.isAppOfArity ``ite 5 then
    return ← recordBvMapping
      s!"(ite {← encodeProp (e.getArg! 1)} {← encodeBv (e.getArg! 3) w} {← encodeBv (e.getArg! 4) w})" w e
  freshBvVar e w

private partial def encodeBool (e : Expr) : SliceEncM String := do
  let e ← normHead e
  if e.isConstOf ``Bool.true then return "true"
  if e.isConstOf ``Bool.false then return "false"
  if e.isAppOfArity ``Bool.not 1 then return s!"(not {← encodeBool (e.getArg! 0)})"
  if e.isAppOfArity ``Bool.and 2 then
    return s!"(and {← encodeBool (e.getArg! 0)} {← encodeBool (e.getArg! 1)})"
  if e.isAppOfArity ``Bool.or 2 then
    return s!"(or {← encodeBool (e.getArg! 0)} {← encodeBool (e.getArg! 1)})"
  if e.isAppOfArity ``decide 2 then return ← encodeProp (e.getArg! 0)
  if e.isAppOfArity ``BEq.beq 4 then
    return ← encodeEq (e.getArg! 0) (e.getArg! 2) (e.getArg! 3)
  if e.isAppOfArity ``bne 4 then
    return s!"(not {← encodeEq (e.getArg! 0) (e.getArg! 2) (e.getArg! 3)})"
  freshBoolVar e

private partial def encodeEq (ty a b : Expr) : SliceEncM String := do
  let ty ← whnf ty
  if ty.isConstOf ``Int then return s!"(= {← encodeInt a} {← encodeInt b})"
  if ty.isConstOf ``Nat then return s!"(= {← encodeNatAsInt a} {← encodeNatAsInt b})"
  if let some w ← getBitVecWidth? ty then
    if w > 0 then return s!"(= {← encodeBv a w} {← encodeBv b w})"
  if let some (uName, w) ← getUIntInfo? ty then
    return s!"(= {← encodeUIntAsBv a uName w} {← encodeUIntAsBv b uName w})"
  if ty.isConstOf ``Bool then
    let a ← normHead a
    let b ← normHead b
    if b.isConstOf ``Bool.true then return ← encodeBool a
    if b.isConstOf ``Bool.false then return s!"(not {← encodeBool a})"
    if a.isConstOf ``Bool.true then return ← encodeBool b
    if a.isConstOf ``Bool.false then return s!"(not {← encodeBool b})"
    return s!"(= {← encodeBool a} {← encodeBool b})"
  if ty.isProp then return s!"(= {← encodeProp a} {← encodeProp b})"
  if ← isDefEq ty listBV8Ty then
    -- Polarity-sound encoding: abstract `a = b` as a fresh Bool var `eq_ab` with
    -- one-way top-level implication `eq_ab => len(a) = len(b)`, so negations
    -- (`a ≠ b` / `¬(a = b)`) never assert `len(a) ≠ len(b)`.
    let a' ← normHead a
    let b' ← normHead b
    let eqExpr := mkApp3 (mkConst ``Eq [Level.one]) listBV8Ty a' b'
    let eqVar ← freshBoolVar eqExpr
    if !(← get).listEqBoolVars.contains eqVar then
      let lenA ← encodeListLen a'
      let lenB ← encodeListLen b'
      modify fun s => {
        s with
        listEqBoolVars := s.listEqBoolVars.insert eqVar
        boolRefCount := s.boolRefCount.insert eqVar (s.boolRefCount.getD eqVar 0 + 1)
        asserts := s.asserts.push s!"(=> {eqVar} (= {lenA} {lenB}))"
      }
    return eqVar
  freshBoolVar (← mkEq a b)

private partial def encodeProp (e : Expr) : SliceEncM String := do
  let e ← normHead e
  if e.isConstOf ``True then return "true"
  if e.isConstOf ``False then return "false"
  if e.isAppOfArity ``Not 1 then return s!"(not {← encodeProp (e.getArg! 0)})"
  if e.isAppOfArity ``And 2 then
    return s!"(and {← encodeProp (e.getArg! 0)} {← encodeProp (e.getArg! 1)})"
  if e.isAppOfArity ``Or 2 then
    return s!"(or {← encodeProp (e.getArg! 0)} {← encodeProp (e.getArg! 1)})"
  if e.isAppOfArity ``Iff 2 then
    return s!"(= {← encodeProp (e.getArg! 0)} {← encodeProp (e.getArg! 1)})"
  if let .forallE _ d body _ := e then
    if !body.hasLooseBVars && (← isProp d) then
      return s!"(=> {← encodeProp d} {← encodeProp body})"
    return ← freshBoolVar e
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
  -- Polarity-sound fallback: abstract unsupported propositions as fresh Bool constants.
  freshBoolVar e

/-- Encode a Lean `List (BitVec 8)` expression into a `SliceExpr`. -/
private partial def encodeSliceExpr (e : Expr) : SliceEncM SliceExpr := do
  let e ← normHead e
  if e.isAppOfArity ``Carbon.Pure.readSlice 3 then
    let base ← encodeSliceExpr (e.getArg! 0)
    let off ← encodeNatAsInt (e.getArg! 1)
    let len ← encodeNatAsInt (e.getArg! 2)
    return .readSlice base off len
  if e.isAppOfArity ``Carbon.Pure.writeSlice 3 then
    let base ← encodeSliceExpr (e.getArg! 0)
    let off ← encodeNatAsInt (e.getArg! 1)
    let patch ← encodeSliceExpr (e.getArg! 2)
    return .writeSlice base off patch
  if let some (a, b) ← matchAppend? e then
    return .append (← encodeSliceExpr a) (← encodeSliceExpr b)
  if e.isAppOfArity ``List.take 3 then
    let n ← encodeNatAsInt (e.getArg! 1)
    let base ← encodeSliceExpr (e.getArg! 2)
    return .take base n
  if e.isAppOfArity ``List.drop 3 then
    let n ← encodeNatAsInt (e.getArg! 1)
    let base ← encodeSliceExpr (e.getArg! 2)
    return .drop base n
  if let some (w, baseE, offE) ← matchWordOfBytes? e then
    let base ← encodeSliceExpr baseE
    let off ← encodeNatAsInt offE
    return .wordOfBytes w base off
  if let some (w, wordE) ← matchLeBytes? e then
    let wordE ← normHead wordE
    let wid ← internWordId wordE
    let wSmt ← encodeBv wordE w
    return .leBytes w wid (some wSmt)
  if let some nE ← matchRepeatZero? e then
    let len ← encodeNatAsInt nE
    return .repeatZero len
  if let some bytes ← matchLitBytes? e then
    return .litBytes bytes
  let id ← internSliceVar e
  let len ← encodeListLen e
  return .var id len

end

private structure EncodedSliceProblem where
  requestJson : String
  smtContext : String
  varToNatExpr : Std.HashMap String Expr
  varToIntExpr : Std.HashMap String Expr
  varToBvExpr : Std.HashMap String (Nat × Expr)
  smtToNatExpr : Std.HashMap String Expr
  smtToBvExpr : Std.HashMap String (Nat × Expr)

private partial def flattenTopAnd (e : Expr) : MetaM (Array Expr) := do
  let e ← normHead e
  if e.isAppOfArity ``And 2 then
    let a ← flattenTopAnd (e.getArg! 0)
    let b ← flattenTopAnd (e.getArg! 1)
    return a ++ b
  return #[e]

private def encodeSliceProblem (lhs rhs : Expr) (timeoutMs : Nat) : MetaM EncodedSliceProblem := do
  let runEnc : SliceEncM (SliceExpr × SliceExpr × Array String) := do
    -- Encode `lhs` and `rhs` first so all relevant length & offset variables are interned.
    let lhsS ← encodeSliceExpr lhs
    let rhsS ← encodeSliceExpr rhs
    -- Encode local arithmetic/BV hypotheses from the current context, flattening
    -- top-level conjunctions so supported conjuncts are preserved even when paired
    -- with unrelated opaque propositions.
    let mut topAsserts : Array String := #[]
    let lctx ← getLCtx
    for ldecl in lctx do
      if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
      let ty ← instantiateMVars ldecl.type
      if !(← isProp ty) then continue
      for conj in (← flattenTopAnd ty) do
        let smt ← encodeProp conj
        if smt == "true" then continue
        topAsserts := topAsserts.push smt
    return (lhsS, rhsS, topAsserts)
  let ((lhsS, rhsS, topAsserts), st) ← runEnc.run {}
  let mut skippedDecls : Std.HashSet String := {}
  let mut finalAsserts : Array String := st.asserts
  for a in topAsserts do
    -- Skip unconstrained top-level bare Bool vars (referenced nowhere else and
    -- carrying no attached implications) so unrelated hypotheses stay out of `smt_context`.
    if st.boolRefCount.getD a 0 == 1 then
      skippedDecls := skippedDecls.insert s!"(declare-const {a} Bool)"
    else
      finalAsserts := finalAsserts.push a
  let mut lines : Array String := #["(set-logic ALL)"]
  for d in st.decls do
    if !skippedDecls.contains d then
      lines := lines.push d
  for a in finalAsserts do
    lines := lines.push s!"(assert {a})"
  let smtContext := "\n".intercalate lines.toList
  let reqJson := (Json.mkObj [
    ("smt_context", Json.str smtContext),
    ("lhs", lhsS.toJson),
    ("rhs", rhsS.toJson),
    ("timeout_ms", Json.num timeoutMs)
  ]).compress
  return {
    requestJson := reqJson
    smtContext
    varToNatExpr := st.varToNatExpr
    varToIntExpr := st.varToIntExpr
    varToBvExpr := st.varToBvExpr
    smtToNatExpr := st.smtToNatExpr
    smtToBvExpr := st.smtToBvExpr
  }

/-! ## 5. SMT-LIB2 S-Expression Parser Back to Lean `Nat` / `Prop` `Expr` -/

private inductive SExpr where
  | atom (s : String)
  | list (xs : Array SExpr)
  deriving BEq, Repr, Inhabited

private partial def SExpr.toSmtString : SExpr → String
  | .atom s => s
  | .list xs => "(" ++ " ".intercalate (xs.toList.map SExpr.toSmtString) ++ ")"

private def tokenizeSmt (s : String) : Array String := Id.run do
  let mut toks : Array String := #[]
  let mut cur : String := ""
  for c in s.toList do
    if c == '(' || c == ')' then
      if !cur.isEmpty then
        toks := toks.push cur
        cur := ""
      toks := toks.push (String.singleton c)
    else if c.isWhitespace then
      if !cur.isEmpty then
        toks := toks.push cur
        cur := ""
    else
      cur := cur.push c
  if !cur.isEmpty then
    toks := toks.push cur
  return toks

private partial def parseSExprAux (toks : Array String) (pos : Nat) :
    Except String (SExpr × Nat) := do
  if h : pos < toks.size then
    let tok := toks[pos]
    if tok == "(" then
      let mut items : Array SExpr := #[]
      let mut i := pos + 1
      while i < toks.size && toks[i]! != ")" do
        let (item, nextI) ← parseSExprAux toks i
        items := items.push item
        i := nextI
      if i >= toks.size || toks[i]! != ")" then
        throw "unterminated `(` in SMT-LIB2 expression"
      return (.list items, i + 1)
    else if tok == ")" then
      throw "unexpected `)` in SMT-LIB2 expression"
    else
      return (.atom tok, pos + 1)
  else
    throw "unexpected end of SMT-LIB2 expression"

private def parseSExpr (s : String) : Except String SExpr := do
  let toks := tokenizeSmt s
  if toks.isEmpty then
    throw "empty SMT-LIB2 expression"
  let (e, nextPos) ← parseSExprAux toks 0
  if nextPos != toks.size then
    throw s!"trailing tokens in SMT-LIB2 expression: {s}"
  return e

mutual

private partial def sexprToProp (prob : EncodedSliceProblem) (se : SExpr) : MetaM Expr := do
  match se with
  | .atom "true" => return mkConst ``True
  | .atom "false" => return mkConst ``False
  | .list #[.atom "not", a] =>
    return mkApp (mkConst ``Not) (← sexprToProp prob a)
  | .list xs =>
    if xs.size ≥ 2 then
      match xs[0]! with
      | .atom "<=" =>
        if xs.size == 3 then
          return ← mkNatLe (← sexprToNat prob xs[1]!) (← sexprToNat prob xs[2]!)
      | .atom "<" =>
        if xs.size == 3 then
          return ← mkNatLt (← sexprToNat prob xs[1]!) (← sexprToNat prob xs[2]!)
      | .atom "=" =>
        if xs.size == 3 then
          return ← mkEq (← sexprToNat prob xs[1]!) (← sexprToNat prob xs[2]!)
      | .atom "and" =>
        let mut acc ← sexprToProp prob xs[1]!
        for i in [2 : xs.size] do
          acc := mkApp2 (mkConst ``And) acc (← sexprToProp prob xs[i]!)
        return acc
      | .atom "or" =>
        let mut acc ← sexprToProp prob xs[1]!
        for i in [2 : xs.size] do
          acc := mkApp2 (mkConst ``Or) acc (← sexprToProp prob xs[i]!)
        return acc
      | _ => pure ()
    throwError "slice_smt: unsupported SMT Prop expression `{se.toSmtString}`"
  | _ => throwError "slice_smt: unsupported SMT Prop atom `{se.toSmtString}`"

private partial def sexprToBv (prob : EncodedSliceProblem) (se : SExpr) : MetaM (Nat × Expr) := do
  let key := se.toSmtString
  if let some r := prob.smtToBvExpr.get? key then
    return r
  match se with
  | .atom nm =>
    if let some r := prob.varToBvExpr.get? nm then
      return r
    throwError "slice_smt: unknown BV atom `{nm}` in `split_k_smt`"
  | .list #[.atom "_", .atom bvTok, .atom wTok] =>
    if bvTok.startsWith "bv" then
      if let (some n, some w) := ((bvTok.drop 2).toNat?, wTok.toNat?) then
        return (w, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit w) (mkNatLit n))
    throwError "slice_smt: invalid BV literal `{key}`"
  | .list #[.atom "bvadd", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HAdd.hAdd #[ea, eb])
  | .list #[.atom "bvsub", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HSub.hSub #[ea, eb])
  | .list #[.atom "bvmul", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HMul.hMul #[ea, eb])
  | .list #[.atom "bvshl", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HShiftLeft.hShiftLeft #[ea, eb])
  | .list #[.atom "bvlshr", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HShiftRight.hShiftRight #[ea, eb])
  | .list #[.atom "bvand", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HAnd.hAnd #[ea, eb])
  | .list #[.atom "bvor", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HOr.hOr #[ea, eb])
  | .list #[.atom "bvxor", a, b] =>
    let (w, ea) ← sexprToBv prob a
    let (_, eb) ← sexprToBv prob b
    return (w, ← mkAppM ``HXor.hXor #[ea, eb])
  | .list #[.atom "bvnot", a] =>
    let (w, ea) ← sexprToBv prob a
    return (w, ← mkAppM ``Complement.complement #[ea])
  | _ => throwError "slice_smt: unsupported BV S-expression `{key}`"

private partial def sexprToNat (prob : EncodedSliceProblem) (se : SExpr) : MetaM Expr := do
  let key := se.toSmtString
  if let some e := prob.smtToNatExpr.get? key then
    return e
  match se with
  | .atom tok =>
    if let some n := tok.toNat? then
      return mkNatLit n
    if let some e := prob.varToNatExpr.get? tok then
      return e
    if let some e := prob.varToIntExpr.get? tok then
      return mkApp (mkConst ``Int.toNat) e
    throwError "slice_smt: unknown SMT atom `{tok}` in `split_k_smt`"
  | .list #[.atom "bv2nat", x] =>
    let (w, ex) ← sexprToBv prob x
    return mkApp2 (mkConst ``BitVec.toNat) (mkNatLit w) ex
  | .list #[.atom "ite", .list #[.atom "<=", b, a], .list #[.atom "-", a', b'], .atom "0"] =>
    if a == a' && b == b' then
      return ← mkNatSub (← sexprToNat prob a) (← sexprToNat prob b)
    let c ← sexprToProp prob (.list #[.atom "<=", b, a])
    let t ← sexprToNat prob (.list #[.atom "-", a', b'])
    let dec := mkApp (mkConst ``Classical.propDecidable) c
    return mkApp5 (mkConst ``ite [1]) (mkConst ``Nat) c dec t (mkNatLit 0)
  | .list #[.atom "ite", cond, t, f] =>
    let c ← sexprToProp prob cond
    let et ← sexprToNat prob t
    let ef ← sexprToNat prob f
    let dec := mkApp (mkConst ``Classical.propDecidable) c
    return mkApp5 (mkConst ``ite [1]) (mkConst ``Nat) c dec et ef
  | .list xs =>
    if xs.size ≥ 2 then
      match xs[0]! with
      | .atom "+" =>
        let mut acc ← sexprToNat prob xs[1]!
        for i in [2 : xs.size] do
          acc ← mkNatAdd acc (← sexprToNat prob xs[i]!)
        return acc
      | .atom "-" =>
        if xs.size == 3 then
          return ← mkNatSub (← sexprToNat prob xs[1]!) (← sexprToNat prob xs[2]!)
      | .atom "*" =>
        let mut acc ← sexprToNat prob xs[1]!
        for i in [2 : xs.size] do
          acc ← mkNatMul acc (← sexprToNat prob xs[i]!)
        return acc
      | .atom "div" =>
        if xs.size == 3 then
          return ← mkNatDiv (← sexprToNat prob xs[1]!) (← sexprToNat prob xs[2]!)
      | .atom "mod" =>
        if xs.size == 3 then
          return ← mkNatMod (← sexprToNat prob xs[1]!) (← sexprToNat prob xs[2]!)
      | _ => pure ()
    throwError "slice_smt: unsupported SMT Nat expression `{key}`"

end

private def smtStrToNatExpr (prob : EncodedSliceProblem) (s : String) : MetaM Expr := do
  let s := s.trimAscii.toString
  if let some e := prob.smtToNatExpr.get? s then
    return e
  match parseSExpr s with
  | .ok se => sexprToNat prob se
  | .error err => throwError "slice_smt: failed to parse `split_k_smt` `{s}`: {err}"

/-! ## 6. Cached Linear-Time Length Reduction & Fast Side-Condition Prover -/

private structure ReplayState where
  /-- Cache mapping `e : List (BitVec 8)` to `(simpleLen : Expr, pf : e.length = simpleLen)`. -/
  lenCache : Std.HashMap Expr (Option (Expr × Expr)) := {}

private abbrev ReplayM := ReaderT EncodedSliceProblem (StateRefT ReplayState MetaM)

private def lengthSimpLemmas : Array Name := #[
  ``List.length_append,
  ``List.length_cons,
  ``List.length_nil,
  ``List.length_replicate,
  ``List.length_drop,
  ``List.length_take,
  ``Carbon.Pure.leBytes16_length,
  ``Carbon.Pure.leBytes32_length,
  ``Carbon.Pure.leBytes64_length,
  ``Carbon.Pure.leBytes128_length,
  ``Carbon.Pure.bytesLE_length,
  ``Carbon.Pure.bytesOfWordLE_length
]

private def mkLenSimpContext (unfoldSlice : Bool := false) : MetaM Simp.Context := do
  let env ← getEnv
  let mut s : SimpTheorems := {}
  for nm in lengthSimpLemmas do
    if env.contains nm then
      s ← s.addConst nm
  if unfoldSlice then
    if env.contains ``Carbon.Pure.readSlice then
      s ← s.addDeclToUnfold ``Carbon.Pure.readSlice
    if env.contains ``Carbon.Pure.writeSlice then
      s ← s.addDeclToUnfold ``Carbon.Pure.writeSlice
  Simp.mkContext (config := { failIfUnchanged := false, maxSteps := 10000 })
    (simpTheorems := #[s]) (congrTheorems := ← getSimpCongrTheorems)

/-- Collect all `List.length xs` arguments where `xs` is a `readSlice` or `writeSlice`. -/
private def collectSliceLenTargets (e : Expr) (acc : Array Expr) : Array Expr := Id.run do
  let mut res := acc
  let mut work : Array Expr := #[e]
  let mut visited : Std.HashSet Expr := {}
  while !work.isEmpty do
    let cur := work.back!
    work := work.pop
    if visited.contains cur then continue
    visited := visited.insert cur
    if cur.isAppOfArity ``List.length 2 then
      res := res.push (cur.getArg! 1)
    match cur with
    | .app f a =>
      work := work.push f
      work := work.push a
    | .lam _ d b _ =>
      work := work.push d
      work := work.push b
    | .forallE _ d b _ =>
      work := work.push d
      work := work.push b
    | .letE _ t v b _ =>
      work := work.push t
      work := work.push v
      work := work.push b
    | .mdata _ b =>
      work := work.push b
    | .proj _ _ b =>
      work := work.push b
    | _ => pure ()
  return res

/-- Try closing a side-condition goal `g` using bounded length simp, `omega`, and `bv_smt`. -/
private def closeArithGoal (g : MVarId) (allowUnfoldFallback : Bool := true) : MetaM Bool := do
  -- Stage 1: simplify target + length-bearing local hypotheses, then try `omega`.
  let ctx ← mkLenSimpContext (unfoldSlice := false)
  let propFVars ← g.withContext do
    let mut fvs : Array FVarId := #[]
    for ldecl in ← getLCtx do
      if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
      if (← isProp ldecl.type) &&
         (ldecl.type.find? (fun sub => sub.isConstOf ``List.length)).isSome then
        fvs := fvs.push ldecl.fvarId
    pure fvs
  let (res?, _) ← simpGoal g ctx (fvarIdsToSimp := propFVars) (simplifyTarget := true)
  let some (_, g) := res? | return true
  -- Try `rfl` / `assumption` / `omega` (restoring state on failure since `omega` mutates `g`).
  let s1 ← saveState
  try
    let gs ← Term.TermElabM.run' (Tactic.run g (do
      evalTactic (← `(tactic| first | rfl | assumption | omega))))
    if gs.isEmpty then
      return true
    restoreState s1
  catch _ =>
    restoreState s1
  -- Stage 2: `bvSmtGoal` (handles mixed `BitVec 64` pointer/offset arithmetic and BV word equalities).
  let s2 ← saveState
  try
    ProofLib.BV.BvSmt.bvSmtGoal g (timeoutMsOverride? := some 1500)
    return true
  catch _ =>
    restoreState s2
  -- Stage 3: bounded fallback unfolding `readSlice`/`writeSlice` inside `List.length` (e.g. OOB slices).
  if allowUnfoldFallback then
    let ctxU ← mkLenSimpContext (unfoldSlice := true)
    let propFVarsU ← g.withContext do
      let mut fvs : Array FVarId := #[]
      for ldecl in ← getLCtx do
        if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
        if (← isProp ldecl.type) &&
           (ldecl.type.find? (fun sub => sub.isConstOf ``List.length)).isSome then
          fvs := fvs.push ldecl.fvarId
      pure fvs
    let (resU?, _) ← simpGoal g ctxU (fvarIdsToSimp := propFVarsU) (simplifyTarget := true)
    let some (_, gU) := resU? | return true
    let s3 ← saveState
    try
      let gs ← Term.TermElabM.run' (Tactic.run gU (do
        evalTactic (← `(tactic| first | rfl | assumption | omega))))
      if gs.isEmpty then
        return true
      restoreState s3
    catch _ =>
      restoreState s3
    let sU ← saveState
    try
      ProofLib.BV.BvSmt.bvSmtGoal gU (timeoutMsOverride? := some 1500)
      return true
    catch _ =>
      restoreState sU
  return false

mutual

/-- Compute and cache a linear-time proof of `e.length = simpleLen` for nested
    `writeSlice` / `readSlice` expressions so `omega` / `bv_smt` never see exponential
    unfoldings of `writeSlice`. -/
private partial def proveLenEq? (e : Expr) : ReplayM (Option (Expr × Expr)) := do
  let e ← normHead e
  if let some cached := (← get).lenCache.get? e then
    return cached
  let res : Option (Expr × Expr) ← do
    if e.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      let base := e.getArg! 0
      let off := e.getArg! 1
      let patch := e.getArg! 2
      let baseLen? ← proveLenEq? base
      let _ ← proveLenEq? patch
      let fitProp ← mkNatLe (← mkNatAdd off (mkListLen patch)) (mkListLen base)
      if let some hFit ← tryProveSideProp fitProp (allowUnfoldFallback := false) then
        let hWr := mkApp4 (mkConst ``Carbon.Pure.writeSlice_length) base off patch hFit
        match baseLen? with
        | some (bl, hBase) =>
          let hTrans := mkApp6 (mkConst ``Eq.trans [1]) (mkConst ``Nat)
            (mkListLen e) (mkListLen base) bl hWr hBase
          pure (some (bl, hTrans))
        | none =>
          pure (some (mkListLen base, hWr))
      else
        pure none
    else if e.isAppOfArity ``Carbon.Pure.readSlice 3 then
      let base := e.getArg! 0
      let off := e.getArg! 1
      let len := e.getArg! 2
      let _ ← proveLenEq? base
      let fitProp ← mkNatLe (← mkNatAdd off len) (mkListLen base)
      if let some hFit ← tryProveSideProp fitProp (allowUnfoldFallback := false) then
        let hRd := mkApp4 (mkConst ``Carbon.Pure.readSlice_length) base off len hFit
        pure (some (len, hRd))
      else
        pure none
    else
      pure none
  modify fun st => { st with lenCache := st.lenCache.insert e res }
  return res

private partial def tryProveSideProp (prop : Expr) (allowUnfoldFallback : Bool := true) :
    ReplayM (Option Expr) := do
  let prop ← instantiateMVars prop
  -- Fast path: definitional equality.
  if prop.isAppOfArity ``Eq 3 then
    if ← isFastDefEq (prop.getArg! 1) (prop.getArg! 2) then
      return some (← mkEqRefl (prop.getArg! 1))
  -- Pre-prove cached length equalities and rewrite `xs.length` → `bl` directly inside `prop`
  -- before invoking `omega` / `bv_smt`, so `omega` never calls `whnf` on `List.length (writeSlice ...)`.
  let mut curProp := prop
  let mut rewrites : Array (Expr × Expr × Expr) := #[]
  let mut propTargets : Array Expr := collectSliceLenTargets prop #[]
  let mut seenProp : Std.HashSet Expr := {}
  for xs in propTargets do
    if seenProp.contains xs then continue
    seenProp := seenProp.insert xs
    if let some (bl, pf) ← proveLenEq? xs then
      let pat := mkListLen xs
      let abs ← withTransparency .reducible (kabstract curProp pat)
      if abs.hasLooseBVars then
        let motive := mkLambda `_len .default (mkConst ``Nat) abs
        let nextProp := abs.instantiate1 bl
        let eqPf := mkApp6 (mkConst ``congrArg [1, 1])
          (mkConst ``Nat) (mkSort Level.zero) pat bl motive pf
        rewrites := rewrites.push (curProp, nextProp, eqPf)
        curProp := nextProp
  -- Also attach cached length equalities for any `readSlice`/`writeSlice` lengths in `lctx` hypotheses.
  let mut lctxTargets : Array Expr := #[]
  for ldecl in ← getLCtx do
    if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
    if ← isProp ldecl.type then
      lctxTargets := collectSliceLenTargets (← instantiateMVars ldecl.type) lctxTargets
  let mut lctxFacts : Array (Expr × Expr) := #[]
  let mut seenLctx : Std.HashSet Expr := {}
  for xs in lctxTargets do
    if seenLctx.contains xs then continue
    seenLctx := seenLctx.insert xs
    if let some (bl, pf) ← proveLenEq? xs then
      let eqTy ← mkEq (mkListLen xs) bl
      lctxFacts := lctxFacts.push (eqTy, pf)
  let mvar ← mkFreshExprMVar curProp
  let mut g := mvar.mvarId!
  let mut idx := 0
  for (eqTy, pf) in lctxFacts do
    let g' ← g.assert ((`_hlen).appendIndexAfter idx) eqTy pf
    let (_, g'') ← g'.intro1P
    g := g''
    idx := idx + 1
  if ← closeArithGoal g allowUnfoldFallback then
    let mut res ← instantiateMVars mvar
    for (oldProp, newProp, eqPf) in rewrites.reverse do
      res := mkApp4 (mkConst ``Eq.mpr [0]) oldProp newProp eqPf res
    return some res
  return none

end

private def proveSideProp (prop : Expr) : ReplayM Expr := do
  if let some pf ← tryProveSideProp prop then
    return pf
  throwError "slice_smt: failed to discharge side condition:\n  {prop}"

private def proveSideEq (a b : Expr) : ReplayM Expr := do
  if ← isFastDefEq a b then
    return ← mkEqRefl a
  proveSideProp (← mkEq a b)

/-! ## 7. Zero-TCB Kernel Proof Reconstruction (`replaySliceProof`) -/

private def mkAppendCongr (pa pb : Expr) : MetaM Expr := do
  let appFn ← mkAppOptM ``HAppend.hAppend
    #[some listBV8Ty, some listBV8Ty, some listBV8Ty, none]
  mkCongr (← mkCongrArg appFn pa) pb

private def mkReadSliceCongr (pb po pl : Expr) : MetaM Expr :=
  mkAppM ``Carbon.Pure.readSlice_congr #[pb, po, pl]

private def mkWriteSliceCongr (pb po pp : Expr) : MetaM Expr :=
  mkAppM ``Carbon.Pure.writeSlice_congr #[pb, po, pp]

/-- Prove structural equality between two `List (BitVec 8)` expressions whose slice shapes
    already match (used when `Refl` or `EqBv` bridges syntactically different but equal
    offsets, lengths, or words). -/
private partial def proveStructEq (lhs rhs : Expr) : ReplayM Expr := do
  let lhs ← normHead lhs
  let rhs ← normHead rhs
  if ← isFastDefEq lhs rhs then
    return ← mkEqRefl lhs
  if lhs.isAppOfArity ``Carbon.Pure.readSlice 3 && rhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
    let pb ← proveStructEq (lhs.getArg! 0) (rhs.getArg! 0)
    let po ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
    let pl ← proveSideEq (lhs.getArg! 2) (rhs.getArg! 2)
    return ← mkReadSliceCongr pb po pl
  if lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 && rhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
    let pb ← proveStructEq (lhs.getArg! 0) (rhs.getArg! 0)
    let po ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
    let pp ← proveStructEq (lhs.getArg! 2) (rhs.getArg! 2)
    return ← mkWriteSliceCongr pb po pp
  if let (some (a1, b1), some (a2, b2)) := (← matchAppend? lhs, ← matchAppend? rhs) then
    return ← mkAppendCongr (← proveStructEq a1 a2) (← proveStructEq b1 b2)
  if lhs.isAppOfArity ``List.take 3 && rhs.isAppOfArity ``List.take 3 then
    let pn ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
    let pb ← proveStructEq (lhs.getArg! 2) (rhs.getArg! 2)
    return ← mkCongr (← mkCongrArg (mkApp (mkConst ``List.take [0]) bv8Ty) pn) pb
  if lhs.isAppOfArity ``List.drop 3 && rhs.isAppOfArity ``List.drop 3 then
    let pn ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
    let pb ← proveStructEq (lhs.getArg! 2) (rhs.getArg! 2)
    return ← mkCongr (← mkCongrArg (mkApp (mkConst ``List.drop [0]) bv8Ty) pn) pb
  if lhs.isAppOfArity ``List.replicate 3 && rhs.isAppOfArity ``List.replicate 3 then
    let pn ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
    let pv ← proveSideEq (lhs.getArg! 2) (rhs.getArg! 2)
    return ← mkCongr (← mkCongrArg (mkApp (mkConst ``List.replicate [0]) bv8Ty) pn) pv
  if let (some (w1, e1), some (w2, e2)) := (← matchLeBytes? lhs, ← matchLeBytes? rhs) then
    if w1 == w2 then
      let fn := match w1 with
        | 16 => mkConst ``Arm64.leBytes16
        | 32 => mkConst ``Arm64.leBytes32
        | 64 => mkConst ``Arm64.leBytes64
        | _ => mkConst ``Arm64.leBytes128
      return ← mkCongrArg fn (← proveSideEq e1 e2)
  proveSideProp (← mkEq lhs rhs)

mutual

/-- Apply a deterministic forward `SliceProof` step to `lhs`, returning `(rhs, pf : lhs = rhs)`. -/
private partial def applyForward (lhs : Expr) (proof : SliceProof) : ReplayM (Expr × Expr) := do
  let lhs ← normHead lhs
  match proof with
  | .refl =>
    return (lhs, ← mkEqRefl lhs)

  | .trans p1 p2 =>
    let (mid, pf1) ← applyForward lhs p1
    let (rhs, pf2) ← applyForward mid p2
    return (rhs, ← mkEqTrans pf1 pf2)

  | .symm .readFull =>
    let rhs := mkReadSlice lhs (mkNatLit 0) (mkListLen lhs)
    let pf ← mkEqSymm (mkApp (mkConst ``Carbon.Pure.readSlice_full) lhs)
    return (rhs, pf)

  | .congRead baseP =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: CongRead expects `readSlice`, got {lhs}"
    let b1 := lhs.getArg! 0
    let o := lhs.getArg! 1
    let l := lhs.getArg! 2
    let (b2, pb) ← applyForward b1 baseP
    let rhs := mkReadSlice b2 o l
    let pf ← mkReadSliceCongr pb (← mkEqRefl o) (← mkEqRefl l)
    return (rhs, pf)

  | .congWrite baseP patchP =>
    if !lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: CongWrite expects `writeSlice`, got {lhs}"
    let b1 := lhs.getArg! 0
    let o := lhs.getArg! 1
    let p1 := lhs.getArg! 2
    let (b2, pb) ← applyForward b1 baseP
    let (p2, pp) ← applyForward p1 patchP
    let rhs := mkWriteSlice b2 o p2
    let pf ← mkWriteSliceCongr pb (← mkEqRefl o) pp
    return (rhs, pf)

  | .congAppend leftP rightP =>
    let some (a1, b1) ← matchAppend? lhs
      | throwError "slice_smt: CongAppend expects `++`, got {lhs}"
    let (a2, pa) ← applyForward a1 leftP
    let (b2, pb) ← applyForward b1 rightP
    let rhs ← mkAppendBV8 a2 b2
    let pf ← mkAppendCongr pa pb
    return (rhs, pf)

  | .takeToReadSlice =>
    if !lhs.isAppOfArity ``List.take 3 then
      throwError "slice_smt: TakeToReadSlice expects `List.take`, got {lhs}"
    let n := lhs.getArg! 1
    let bs := lhs.getArg! 2
    let rhs := mkReadSlice bs (mkNatLit 0) n
    let pf := mkApp2 (mkConst ``Carbon.Pure.take_eq_readSlice) bs n
    return (rhs, pf)

  | .dropToReadSlice =>
    if !lhs.isAppOfArity ``List.drop 3 then
      throwError "slice_smt: DropToReadSlice expects `List.drop`, got {lhs}"
    let n := lhs.getArg! 1
    let bs := lhs.getArg! 2
    let len ← mkNatSub (mkListLen bs) n
    let rhs := mkReadSlice bs n len
    let pf := mkApp2 (mkConst ``Carbon.Pure.drop_eq_readSlice) bs n
    return (rhs, pf)

  | .dropTakeToReadSlice =>
    if !lhs.isAppOfArity ``List.take 3 then
      throwError "slice_smt: DropTakeToReadSlice expects `List.take`, got {lhs}"
    let len := lhs.getArg! 1
    let inner ← normHead (lhs.getArg! 2)
    if !inner.isAppOfArity ``List.drop 3 then
      throwError "slice_smt: DropTakeToReadSlice expects `(bs.drop off).take len`, got {lhs}"
    let off := inner.getArg! 1
    let bs := inner.getArg! 2
    let rhs := mkReadSlice bs off len
    let pf := mkApp3 (mkConst ``Carbon.Pure.drop_take_eq_readSlice) bs off len
    return (rhs, pf)

  | .readWriteSame =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadWriteSame expects `readSlice`, got {lhs}"
    let wr ← normHead (lhs.getArg! 0)
    let rOff := lhs.getArg! 1
    let rLen := lhs.getArg! 2
    if !wr.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: ReadWriteSame expects `readSlice (writeSlice ...)`, got {lhs}"
    let base := wr.getArg! 0
    let wOff := wr.getArg! 1
    let patch := wr.getArg! 2
    let ho ← proveSideEq rOff wOff
    let hl ← proveSideEq rLen (mkListLen patch)
    let hfit ← proveSideProp (← mkNatLe (← mkNatAdd wOff (mkListLen patch)) (mkListLen base))
    let pfMain := mkApp4 (mkConst ``Carbon.Pure.readSlice_writeSlice_same) base wOff patch hfit
    if (← isFastDefEq rOff wOff) && (← isFastDefEq rLen (mkListLen patch)) then
      return (patch, pfMain)
    let pfPre ← mkReadSliceCongr (← mkEqRefl wr) ho hl
    return (patch, ← mkEqTrans pfPre pfMain)

  | .readWriteDisjoint =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadWriteDisjoint expects `readSlice`, got {lhs}"
    let wr ← normHead (lhs.getArg! 0)
    let rOff := lhs.getArg! 1
    let rLen := lhs.getArg! 2
    if !wr.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: ReadWriteDisjoint expects `readSlice (writeSlice ...)`, got {lhs}"
    let base := wr.getArg! 0
    let wOff := wr.getArg! 1
    let patch := wr.getArg! 2
    let hw ← proveSideProp (← mkNatLe (← mkNatAdd wOff (mkListLen patch)) (mkListLen base))
    let disjProp := mkApp2 (mkConst ``Or)
      (← mkNatLe (← mkNatAdd rOff rLen) wOff)
      (← mkNatLe (← mkNatAdd wOff (mkListLen patch)) rOff)
    let hdisj ← proveSideProp disjProp
    let rhs := mkReadSlice base rOff rLen
    let pf := mkAppN (mkConst ``Carbon.Pure.readSlice_writeSlice_disjoint)
      #[base, wOff, patch, rOff, rLen, hw, hdisj]
    return (rhs, pf)

  | .readWriteSub =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadWriteSub expects `readSlice`, got {lhs}"
    let wr ← normHead (lhs.getArg! 0)
    let rOff := lhs.getArg! 1
    let rLen := lhs.getArg! 2
    if !wr.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: ReadWriteSub expects `readSlice (writeSlice ...)`, got {lhs}"
    let base := wr.getArg! 0
    let wOff := wr.getArg! 1
    let patch := wr.getArg! 2
    let hlo ← proveSideProp (← mkNatLe wOff rOff)
    let hhi ← proveSideProp (← mkNatLe (← mkNatAdd rOff rLen) (← mkNatAdd wOff (mkListLen patch)))
    let hfit ← proveSideProp (← mkNatLe (← mkNatAdd wOff (mkListLen patch)) (mkListLen base))
    let subOff ← mkNatSub rOff wOff
    let rhs := mkReadSlice patch subOff rLen
    let pf := mkAppN (mkConst ``Carbon.Pure.readSlice_writeSlice_sub)
      #[base, patch, wOff, rOff, rLen, hlo, hhi, hfit]
    return (rhs, pf)

  | .readSplit splitKSmt leftP rightP =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadSplit expects `readSlice`, got {lhs}"
    let base := lhs.getArg! 0
    let off := lhs.getArg! 1
    let len := lhs.getArg! 2
    let prob ← read
    let kE ← smtStrToNatExpr prob splitKSmt
    let hk ← proveSideProp (← mkNatLe kE len)
    let pfSplit := mkAppN (mkConst ``Carbon.Pure.readSlice_split) #[base, off, len, kE, hk]
    let leftIn := mkReadSlice base off kE
    let rightIn := mkReadSlice base (← mkNatAdd off kE) (← mkNatSub len kE)
    let (lOut, pfL) ← applyForward leftIn leftP
    let (rOut, pfR) ← applyForward rightIn rightP
    let rhs ← mkAppendBV8 lOut rOut
    let pfCong ← mkAppendCongr pfL pfR
    return (rhs, ← mkEqTrans pfSplit pfCong)

  | .readRead =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadRead expects `readSlice`, got {lhs}"
    let inner ← normHead (lhs.getArg! 0)
    let o2 := lhs.getArg! 1
    let l2 := lhs.getArg! 2
    if !inner.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadRead expects `readSlice (readSlice ...)`, got {lhs}"
    let bs := inner.getArg! 0
    let o1 := inner.getArg! 1
    let l1 := inner.getArg! 2
    let h ← proveSideProp (← mkNatLe (← mkNatAdd o2 l2) l1)
    let rhs := mkReadSlice bs (← mkNatAdd o1 o2) l2
    let pf := mkAppN (mkConst ``Carbon.Pure.readSlice_readSlice) #[bs, o1, l1, o2, l2, h]
    return (rhs, pf)

  | .readAppendLeft =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadAppendLeft expects `readSlice`, got {lhs}"
    let some (a, b) ← matchAppend? (lhs.getArg! 0)
      | throwError "slice_smt: ReadAppendLeft expects `readSlice (a ++ b)`, got {lhs}"
    let off := lhs.getArg! 1
    let len := lhs.getArg! 2
    let h ← proveSideProp (← mkNatLe (← mkNatAdd off len) (mkListLen a))
    let rhs := mkReadSlice a off len
    let pf := mkAppN (mkConst ``Carbon.Pure.readSlice_append_left) #[a, b, off, len, h]
    return (rhs, pf)

  | .readAppendRight =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadAppendRight expects `readSlice`, got {lhs}"
    let some (a, b) ← matchAppend? (lhs.getArg! 0)
      | throwError "slice_smt: ReadAppendRight expects `readSlice (a ++ b)`, got {lhs}"
    let off := lhs.getArg! 1
    let len := lhs.getArg! 2
    let h ← proveSideProp (← mkNatLe (mkListLen a) off)
    let rhs := mkReadSlice b (← mkNatSub off (mkListLen a)) len
    let pf := mkAppN (mkConst ``Carbon.Pure.readSlice_append_right) #[a, b, off, len, h]
    return (rhs, pf)

  | .readAppendSpan =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadAppendSpan expects `readSlice`, got {lhs}"
    let some (a, b) ← matchAppend? (lhs.getArg! 0)
      | throwError "slice_smt: ReadAppendSpan expects `readSlice (a ++ b)`, got {lhs}"
    let off := lhs.getArg! 1
    let len := lhs.getArg! 2
    let h1 ← proveSideProp (← mkNatLe off (mkListLen a))
    let h2 ← proveSideProp (← mkNatLe (mkListLen a) (← mkNatAdd off len))
    let rhs ← mkAppendBV8 (mkDropBV8 off a) (mkTakeBV8 (← mkNatSub (← mkNatAdd off len) (mkListLen a)) b)
    let pf := mkAppN (mkConst ``Carbon.Pure.readSlice_append_span) #[a, b, off, len, h1, h2]
    return (rhs, pf)

  | .readFull =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadFull expects `readSlice`, got {lhs}"
    let bs := lhs.getArg! 0
    let off := lhs.getArg! 1
    let len := lhs.getArg! 2
    let ho ← proveSideEq off (mkNatLit 0)
    let hl ← proveSideEq len (mkListLen bs)
    let pfMain := mkApp (mkConst ``Carbon.Pure.readSlice_full) bs
    if (← isFastDefEq off (mkNatLit 0)) && (← isFastDefEq len (mkListLen bs)) then
      return (bs, pfMain)
    let pfPre ← mkReadSliceCongr (← mkEqRefl bs) ho hl
    return (bs, ← mkEqTrans pfPre pfMain)

  | .readZero =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadZero expects `readSlice`, got {lhs}"
    let bs := lhs.getArg! 0
    let off := lhs.getArg! 1
    let len := lhs.getArg! 2
    let hl ← proveSideEq len (mkNatLit 0)
    let pfMain := mkApp2 (mkConst ``Carbon.Pure.readSlice_zero_len) bs off
    if ← isFastDefEq len (mkNatLit 0) then
      return (mkNilBV8, pfMain)
    let pfPre ← mkReadSliceCongr (← mkEqRefl bs) (← mkEqRefl off) hl
    return (mkNilBV8, ← mkEqTrans pfPre pfMain)

  | .writeWriteSame =>
    if !lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: WriteWriteSame expects `writeSlice`, got {lhs}"
    let innerWr ← normHead (lhs.getArg! 0)
    let o2 := lhs.getArg! 1
    let p2 := lhs.getArg! 2
    if !innerWr.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: WriteWriteSame expects `writeSlice (writeSlice ...)`, got {lhs}"
    let inner := innerWr.getArg! 0
    let o1 := innerWr.getArg! 1
    let p1 := innerWr.getArg! 2
    let ho ← proveSideEq o1 o2
    let hw ← proveSideProp (← mkNatLe (← mkNatAdd o2 (mkListLen p1)) (mkListLen inner))
    let hlen ← proveSideEq (mkListLen p1) (mkListLen p2)
    let pfMain := mkAppN (mkConst ``Carbon.Pure.writeSlice_writeSlice_same)
      #[inner, o2, p1, p2, hw, hlen]
    let rhs := mkWriteSlice inner o2 p2
    if ← isFastDefEq o1 o2 then
      return (rhs, pfMain)
    let pfInner ← mkWriteSliceCongr (← mkEqRefl inner) ho (← mkEqRefl p1)
    let pfPre ← mkWriteSliceCongr pfInner (← mkEqRefl o2) (← mkEqRefl p2)
    return (rhs, ← mkEqTrans pfPre pfMain)

  | .writeWriteAdjacent =>
    if !lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: WriteWriteAdjacent expects `writeSlice`, got {lhs}"
    let innerWr ← normHead (lhs.getArg! 0)
    let o2 := lhs.getArg! 1
    let p2 := lhs.getArg! 2
    if !innerWr.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: WriteWriteAdjacent expects `writeSlice (writeSlice ...)`, got {lhs}"
    let inner := innerWr.getArg! 0
    let o1 := innerWr.getArg! 1
    let p1 := innerWr.getArg! 2
    let o1End ← mkNatAdd o1 (mkListLen p1)
    let ho ← proveSideEq o2 o1End
    let hfit ← proveSideProp (← mkNatLe (← mkNatAdd o1End (mkListLen p2)) (mkListLen inner))
    let pfMain := mkAppN (mkConst ``Carbon.Pure.writeSlice_writeSlice_adjacent)
      #[inner, p1, p2, o1, hfit]
    let rhs := mkWriteSlice inner o1 (← mkAppendBV8 p1 p2)
    if ← isFastDefEq o2 o1End then
      return (rhs, pfMain)
    let pfPre ← mkWriteSliceCongr (← mkEqRefl innerWr) ho (← mkEqRefl p2)
    return (rhs, ← mkEqTrans pfPre pfMain)

  | .writeWriteComm =>
    if !lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: WriteWriteComm expects `writeSlice`, got {lhs}"
    let innerWr ← normHead (lhs.getArg! 0)
    let o2 := lhs.getArg! 1
    let p2 := lhs.getArg! 2
    if !innerWr.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: WriteWriteComm expects `writeSlice (writeSlice ...)`, got {lhs}"
    let inner := innerWr.getArg! 0
    let o1 := innerWr.getArg! 1
    let p1 := innerWr.getArg! 2
    let h1 ← proveSideProp (← mkNatLe (← mkNatAdd o1 (mkListLen p1)) (mkListLen inner))
    let h2 ← proveSideProp (← mkNatLe (← mkNatAdd o2 (mkListLen p2)) (mkListLen inner))
    let disjProp := mkApp2 (mkConst ``Or)
      (← mkNatLe (← mkNatAdd o1 (mkListLen p1)) o2)
      (← mkNatLe (← mkNatAdd o2 (mkListLen p2)) o1)
    let hdisj ← proveSideProp disjProp
    let rhs := mkWriteSlice (mkWriteSlice inner o2 p2) o1 p1
    let pf := mkAppN (mkConst ``Carbon.Pure.writeSlice_writeSlice_comm)
      #[inner, p1, p2, o1, o2, h1, h2, hdisj]
    return (rhs, pf)

  | .writeOfRead =>
    if !lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: WriteOfRead expects `writeSlice`, got {lhs}"
    let bs := lhs.getArg! 0
    let off := lhs.getArg! 1
    let patch ← normHead (lhs.getArg! 2)
    if !patch.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: WriteOfRead expects `writeSlice _ _ (readSlice ...)`, got {lhs}"
    let rb := patch.getArg! 0
    let ro := patch.getArg! 1
    let rl := patch.getArg! 2
    let hb ← proveStructEq rb bs
    let ho ← proveSideEq ro off
    let hfit ← proveSideProp (← mkNatLe (← mkNatAdd off rl) (mkListLen bs))
    let pfMain := mkAppN (mkConst ``Carbon.Pure.writeSlice_of_readSlice) #[bs, off, rl, hfit]
    if (← isFastDefEq rb bs) && (← isFastDefEq ro off) then
      return (bs, pfMain)
    let pfPatch ← mkReadSliceCongr hb ho (← mkEqRefl rl)
    let pfPre ← mkWriteSliceCongr (← mkEqRefl bs) (← mkEqRefl off) pfPatch
    return (bs, ← mkEqTrans pfPre pfMain)

  | .leBytesWordOfBytes width =>
    let some (w, bs, off) ← matchWordOfBytes? lhs
      | throwError "slice_smt: LeBytesWordOfBytes expects `leBytesW (wordWOfBytesLE ...)`, got {lhs}"
    if w != width then
      throwError "slice_smt: LeBytesWordOfBytes width mismatch ({w} vs {width})"
    let nBytes := width / 8
    let thmName := match width with
      | 16 => ``Carbon.Pure.leBytes16_word16OfBytesLE_eq_readSlice
      | 32 => ``Carbon.Pure.leBytes32_word32OfBytesLE_eq_readSlice
      | 64 => ``Carbon.Pure.leBytes64_word64OfBytesLE_eq_readSlice
      | 128 => ``Carbon.Pure.leBytes128_word128OfBytesLE_eq_readSlice
      | _ => ``Carbon.Pure.leBytes64_word64OfBytesLE_eq_readSlice
    let h ← proveSideProp (← mkNatLe (← mkNatAdd off (mkNatLit nBytes)) (mkListLen bs))
    let rhs := mkReadSlice bs off (mkNatLit nBytes)
    let pf := mkApp3 (mkConst thmName) bs off h
    return (rhs, pf)

  | .appendAssoc =>
    let some (ab, c) ← matchAppend? lhs
      | throwError "slice_smt: AppendAssoc expects `(a ++ b) ++ c`, got {lhs}"
    let some (a, b) ← matchAppend? ab
      | throwError "slice_smt: AppendAssoc expects `(a ++ b) ++ c`, got {lhs}"
    let rhs ← mkAppendBV8 a (← mkAppendBV8 b c)
    let pf ← mkAppM ``List.append_assoc #[a, b, c]
    return (rhs, pf)

  | .appendNilLeft =>
    let some (nilE, a) ← matchAppend? lhs
      | throwError "slice_smt: AppendNilLeft expects `[] ++ a`, got {lhs}"
    if !(← isNilExpr nilE) then
      throwError "slice_smt: AppendNilLeft expects `[]` on left, got {nilE}"
    let pf ← mkAppM ``List.nil_append #[a]
    return (a, pf)

  | .appendNilRight =>
    let some (a, nilE) ← matchAppend? lhs
      | throwError "slice_smt: AppendNilRight expects `a ++ []`, got {lhs}"
    if !(← isNilExpr nilE) then
      throwError "slice_smt: AppendNilRight expects `[]` on right, got {nilE}"
    let pf ← mkAppM ``List.append_nil #[a]
    return (a, pf)

  | .symm _ | .eqBv | .eqBase =>
    throwError "slice_smt: non-forward proof rule cannot derive target expression"

/-- Replay a `SliceProof` witnessing `lhs = rhs` into a kernel-checked Lean proof `Expr`. -/
private partial def replayEq (lhs rhs : Expr) (proof : SliceProof) : ReplayM Expr := do
  let lhs ← normHead lhs
  let rhs ← normHead rhs
  match proof with
  | .refl =>
    proveStructEq lhs rhs

  | .symm p =>
    mkEqSymm (← replayEq rhs lhs p)

  | .trans p1 p2 =>
    -- Case 1: `p1` is a pure forward derivation `lhs = mid`, followed by `replayEq mid rhs p2`.
    let forwardRes? : Option (Expr × Expr) ← do
      let s ← (saveState : MetaM Meta.SavedState)
      try
        let res ← applyForward lhs p1
        pure (some res)
      catch _ =>
        (restoreState s : MetaM Unit)
        pure none
    if let some (mid, pf1) := forwardRes? then
      let s ← (saveState : MetaM Meta.SavedState)
      try
        let pf2 ← replayEq mid rhs p2
        return ← mkEqTrans pf1 pf2
      catch _ =>
        (restoreState s : MetaM Unit)
    -- Case 2: `p2 = Symm q` where `q` is a pure forward derivation `rhs = mid`.
    if let .symm q := p2 then
      let (mid, pf2Rev) ← applyForward rhs q
      let pf1 ← replayEq lhs mid p1
      return ← mkEqTrans pf1 (← mkEqSymm pf2Rev)
    -- Case 3: `p2 = EqBv` after `CongRead` / `CongWrite` with non-forward inner proof.
    if let .eqBv := p2 then
      match p1 with
      | .congRead baseP =>
        if lhs.isAppOfArity ``Carbon.Pure.readSlice 3 && rhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
          let pb ← replayEq (lhs.getArg! 0) (rhs.getArg! 0) baseP
          let po ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
          let pl ← proveSideEq (lhs.getArg! 2) (rhs.getArg! 2)
          return ← mkReadSliceCongr pb po pl
      | .congWrite baseP patchP =>
        if lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 && rhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
          let pb ← replayEq (lhs.getArg! 0) (rhs.getArg! 0) baseP
          let po ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
          let pp ← replayEq (lhs.getArg! 2) (rhs.getArg! 2) patchP
          return ← mkWriteSliceCongr pb po pp
      | _ => pure ()
    throwError "slice_smt: Trans replay failed for\n  lhs: {lhs}\n  rhs: {rhs}"

  | .congRead baseP =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 || !rhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: CongRead expects `readSlice` on both sides"
    let pb ← replayEq (lhs.getArg! 0) (rhs.getArg! 0) baseP
    let po ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
    let pl ← proveSideEq (lhs.getArg! 2) (rhs.getArg! 2)
    mkReadSliceCongr pb po pl

  | .congWrite baseP patchP =>
    if !lhs.isAppOfArity ``Carbon.Pure.writeSlice 3 || !rhs.isAppOfArity ``Carbon.Pure.writeSlice 3 then
      throwError "slice_smt: CongWrite expects `writeSlice` on both sides"
    let pb ← replayEq (lhs.getArg! 0) (rhs.getArg! 0) baseP
    let po ← proveSideEq (lhs.getArg! 1) (rhs.getArg! 1)
    let pp ← replayEq (lhs.getArg! 2) (rhs.getArg! 2) patchP
    mkWriteSliceCongr pb po pp

  | .congAppend leftP rightP =>
    let some (a1, b1) ← matchAppend? lhs
      | throwError "slice_smt: CongAppend expects `++` on lhs"
    let some (a2, b2) ← matchAppend? rhs
      | throwError "slice_smt: CongAppend expects `++` on rhs"
    let pa ← replayEq a1 a2 leftP
    let pb ← replayEq b1 b2 rightP
    mkAppendCongr pa pb

  | .readSplit splitKSmt leftP rightP =>
    if !lhs.isAppOfArity ``Carbon.Pure.readSlice 3 then
      throwError "slice_smt: ReadSplit expects `readSlice` on lhs, got {lhs}"
    let some (rl, rr) ← matchAppend? rhs
      | throwError "slice_smt: ReadSplit expects `++` on rhs, got {rhs}"
    let base := lhs.getArg! 0
    let off := lhs.getArg! 1
    let len := lhs.getArg! 2
    let prob ← read
    let kE ← smtStrToNatExpr prob splitKSmt
    let hk ← proveSideProp (← mkNatLe kE len)
    let pfSplit := mkAppN (mkConst ``Carbon.Pure.readSlice_split) #[base, off, len, kE, hk]
    let leftIn := mkReadSlice base off kE
    let rightIn := mkReadSlice base (← mkNatAdd off kE) (← mkNatSub len kE)
    let pfL ← replayEq leftIn rl leftP
    let pfR ← replayEq rightIn rr rightP
    let pfCong ← mkAppendCongr pfL pfR
    mkEqTrans pfSplit pfCong

  | .eqBv =>
    proveStructEq lhs rhs

  | .eqBase =>
    if ← isFastDefEq lhs rhs then
      return ← mkEqRefl lhs
    -- Handle `List.replicate len 0#8 = [0#8, ..., 0#8]` and its symmetric form.
    if let (some lenE, some bs) := (← matchRepeatZero? lhs, ← matchLitBytes? rhs) then
      if bs.all (· == 0) then
        let kLit := mkNatLit bs.size
        let hLen ← proveSideEq lenE kLit
        let repFn := mkLambda `n .default (mkConst ``Nat)
          (mkApp3 (mkConst ``List.replicate [0]) bv8Ty (mkBVar 0) (lhs.getArg! 2))
        let pf1 ← mkCongrArg repFn hLen
        let repK := mkApp3 (mkConst ``List.replicate [0]) bv8Ty kLit (lhs.getArg! 2)
        if ← isDefEq repK rhs then
          return pf1
        let pf2 ← proveSideProp (← mkEq repK rhs)
        return ← mkEqTrans pf1 pf2
    if let (some bs, some lenE) := (← matchLitBytes? lhs, ← matchRepeatZero? rhs) then
      if bs.all (· == 0) then
        let kLit := mkNatLit bs.size
        let hLen ← proveSideEq lenE kLit
        let repFn := mkLambda `n .default (mkConst ``Nat)
          (mkApp3 (mkConst ``List.replicate [0]) bv8Ty (mkBVar 0) (rhs.getArg! 2))
        let pf1 ← mkCongrArg repFn hLen
        let repK := mkApp3 (mkConst ``List.replicate [0]) bv8Ty kLit (rhs.getArg! 2)
        if ← isDefEq repK lhs then
          return ← mkEqSymm pf1
        let pf2 ← proveSideProp (← mkEq repK lhs)
        return ← mkEqSymm (← mkEqTrans pf1 pf2)
    proveStructEq lhs rhs

  | other =>
    let (out, pf1) ← applyForward lhs other
    if ← isFastDefEq out rhs then
      return pf1
    let pf2 ← proveStructEq out rhs
    mkEqTrans pf1 pf2

end

/-! ## 8. Top-Level `sliceSmtGoal` & `slice_smt` Tactic -/

/-- Close a `List (BitVec 8)` equality goal `g` using `bv-smt --solve-slice` and zero-TCB
    kernel proof reconstruction against `ProofLib.Pure.Bytes`. -/
def sliceSmtGoal (g : MVarId) (timeoutMsOverride? : Option Nat := none) : MetaM Unit := do
  let (_, g) ← g.intros
  g.withContext do
    let tgt ← instantiateMVars (← g.getType)
    let some (eqTy, lhs, rhs) := tgt.eq?
      | throwError "slice_smt: expected an equality goal, got:\n  {tgt}"
    if !(← isDefEq eqTy listBV8Ty) then
      throwError "slice_smt: expected a `List (BitVec 8)` equality, got type:\n  {eqTy}"
    if ← isFastDefEq lhs rhs then
      g.assign (← mkEqRefl lhs)
      return
    let opts ← getOptions
    let optTimeout := proofLib.slice.timeoutMs.get opts
    let timeoutMs :=
      if opts.contains proofLib.slice.timeoutMs.name then optTimeout
      else timeoutMsOverride?.getD optTimeout
    let trace := proofLib.slice.trace.get opts
    let prob ← encodeSliceProblem lhs rhs timeoutMs
    if trace then
      logInfo m!"slice_smt request:\n{prob.requestJson}"
    let resp ← runSliceSmt prob.requestJson timeoutMs
    match resp with
    | .unknown reason =>
      throwError "slice_smt: {reason}"
    | .proved proof =>
      if trace then
        logInfo m!"slice_smt proof:\n{repr proof}"
      let (pf, _) ← (replayEq lhs rhs proof).run prob |>.run {}
      g.assign pf

/-- Kernel-checked proof-producing byte-slice / read-over-write SMT tactic
    (zero `Lean.ofReduceBool`, strictly `[propext, Classical.choice, Quot.sound]`). -/
syntax (name := sliceSmtTac) "slice_smt" : tactic

@[tactic sliceSmtTac]
def evalSliceSmt : Tactic := fun _ => do
  let g ← getMainGoal
  sliceSmtGoal g
  replaceMainGoal []

end ProofLib.BV.SliceSmt
