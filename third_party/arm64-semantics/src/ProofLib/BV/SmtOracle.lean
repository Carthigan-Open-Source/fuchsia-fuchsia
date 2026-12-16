/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import Lean

/-!
# In-Lean Z3/SMT Oracle Tactics (`ProofLib.BV.SmtOracle`)

- **Layer / Role**: Development-only off-critical-path validation (`ProofLib:Meta`, zero TCB).
- **Purpose**: Translates Lean `BitVec`, `UInt*`, `Nat`, `Int`, `Bool`, `Prop`, and `PState`
  goals together with their relevant local context into SMT-LIB2, validates them with Z3, and
  reports concrete Lean-formatted counterexamples on `sat`.
- **Tactics**:
  - `bv_smt_check`: Validates the goal with Z3 without closing it (logs validity or throws a
    counterexample / diagnostic error).
  - `bv_oracle`: Runs the same Z3 check; on `unsat`, logs a machine-readable JSON marker
    containing the generalized standalone Lean statement and closes the goal with `sorryAx`
    so CI / `axiom-audit` / `comparator` gates always detect undischarged oracle calls.
-/

set_option autoImplicit false

public meta section

register_option carbon.bvOracle.timeout : Nat := {
  defValue := 5
  descr := "Per-query Z3 timeout in seconds for `bv_smt_check` and `bv_oracle`."
}

register_option carbon.bvOracle.z3Path : String := {
  defValue := ""
  descr := "Explicit path to the Z3 executable (auto-detects `$LEAN_BV_Z3`, `z3`, `~/.local/bin/z3` when empty)."
}

namespace Carbon.SmtOracle

open Lean Meta Elab Tactic

/-! ## Core Types & State -/

inductive SmtSort where
  | bv (w : Nat)
  | uint (w : Nat)
  | nat
  | int
  | bool
  | prop
  | pstate
  | prod (a b : SmtSort)
  deriving BEq, Inhabited, Repr

/-- Semantic value returned by the encoder. -/
inductive SmtVal where
  | scalar (term : String)
  | pstate (n z c v : String)
  | prod (fst snd : SmtVal)
  deriving Inhabited, Repr

def SmtVal.asScalar : SmtVal → String
  | .scalar s => s
  | _ => "false"

structure VarInfo where
  fvarId : FVarId
  leanName : Name
  smtName : String
  sort : SmtSort
  /-- If true, a `BitVec w` / `UInt w` variable is declared as `Int` in `[0, 2^w)` (Mode 1). -/
  asInt : Bool := false
  /-- If true, a `Nat` variable is declared as `(_ BitVec W)` (Mode 3). -/
  asBvWidth : Option Nat := none
  deriving Inhabited

inductive EncMode where
  /-- Exact algebraic `toNat` pushdown into pure `Int` / `Bool`. -/
  | pureInt
  /-- Direct `BV` + `Int` + `Bool` encoding with exact BV-side rewrites. -/
  | direct
  /-- Verified-bounded `Nat` → `(_ BitVec W)` pure `QF_BV` encoding. -/
  | boundedBv (w : Nat)
  deriving BEq, Inhabited

structure EncState where
  mode : EncMode
  /-- When `true` (Mode 3 Check 1), bypass BV-side `Nat` comparison shortcuts so every `Nat`
      subterm and literal is visited and recorded in `natBoundsTerms` / `pow2Exps`. -/
  collectingBounds : Bool := false
  decls : Array String := #[]
  asserts : Array String := #[]
  vars : Array VarInfo := #[]
  varMap : Std.HashMap FVarId VarInfo := {}
  /-- Local `let` bindings mapped directly to their SMT value. -/
  letMap : Std.HashMap FVarId SmtVal := {}
  /-- Bounded quantifier unrolling bindings (`Fin k`). -/
  finEnv : Std.HashMap FVarId Nat := {}
  /-- Bounded quantifier unrolling bindings (`Bool`). -/
  boolEnv : Std.HashMap FVarId Bool := {}
  /-- Uninterpreted constant cache keyed by Lean `Expr`. -/
  ufConstCache : Std.HashMap Expr String := {}
  /-- Uninterpreted function declarations keyed by `(headName, argSorts, retSort)`. -/
  ufFunCache : Std.HashMap String String := {}
  /-- Distinct abstracted subterm count. -/
  abstractedCount : Nat := 0
  /-- Fresh name counter. -/
  nextId : Nat := 0
  /-- Whether `pow2` helper is needed in `Int` mode. -/
  needPow2 : Bool := false
  /-- Recorded `Nat` subterms for Mode 3 Check 1 overflow verification. -/
  natBoundsTerms : Array String := #[]
  /-- Recorded `2^k` exponents for Mode 3 Check 1 overflow verification. -/
  pow2Exps : Array String := #[]

abbrev EncM := StateT EncState MetaM

/-! ## Numeric & Formatting Helpers -/

def pow2Nat (k : Nat) : Nat := 1 <<< k

def pow2Str (k : Nat) : String := toString (pow2Nat k)

def bvLit (v w : Nat) : String :=
  if w == 0 then "(_ bv0 1)"
  else s!"(_ bv{v % pow2Nat w} {w})"

def intLit (i : Int) : String :=
  if i ≥ 0 then toString i.toNat
  else s!"(- {i.natAbs})"

def natToHex (n : Nat) : String :=
  if n == 0 then "0"
  else
    let digits := "0123456789abcdef".toList.toArray
    let rec go (k : Nat) (acc : List Char) : List Char :=
      if h : k = 0 then acc
      else go (k / 16) (digits[k % 16]! :: acc)
    termination_by k
    decreasing_by exact Nat.div_lt_self (Nat.pos_of_ne_zero h) (by decide)
    String.ofList (go n [])

def hexDigitVal (c : Char) : Option Nat :=
  if '0' ≤ c && c ≤ '9' then some (c.toNat - '0'.toNat)
  else if 'a' ≤ c && c ≤ 'f' then some (c.toNat - 'a'.toNat + 10)
  else if 'A' ≤ c && c ≤ 'F' then some (c.toNat - 'A'.toNat + 10)
  else none

def parseHexNat? (s : String) : Option Nat :=
  s.toList.foldlM (fun acc c => do
    let d ← hexDigitVal c
    pure (acc * 16 + d)) 0

def parseBinNat? (s : String) : Option Nat :=
  s.toList.foldlM (fun acc c =>
    if c == '0' then some (acc * 2)
    else if c == '1' then some (acc * 2 + 1)
    else none) 0

def sanitizeSmtIdent (n : Name) (idx : Nat) : String :=
  let raw := n.toString
  let cleaned := String.ofList <| raw.toList.map fun c =>
    if c.isAlphanum || c == '_' then c else '_'
  let base := if cleaned.isEmpty || cleaned.front.isDigit then s!"v_{cleaned}" else cleaned
  s!"{base}_{idx}"

/-- Exact `log2` if `v = 2^k` (`v > 0`). -/
def exactLog2? (v : Nat) : Option Nat :=
  if v == 0 then none
  else if (v &&& (v - 1)) == 0 then some v.log2
  else none

/-- If `v = 2^k - 1` (`0 ≤ k ≤ w`), return `some k`. -/
def lowMaskBits? (v : Nat) : Option Nat :=
  if v == 0 then some 0
  else exactLog2? (v + 1)

/-- If `v = 2^w - 2^k` (`0 ≤ k ≤ w`), return `some k`. -/
def alignMaskBits? (w v : Nat) : Option Nat :=
  let full := pow2Nat w - 1
  if v > full then none
  else lowMaskBits? (full - v)

/-! ## Concrete Expression Evaluators & Type Classification -/

def baseConstName (n : Name) : Name :=
  (Lean.privateToUserName? n).getD n

def isPStateName (n : Name) : Bool :=
  let n := baseConstName n
  n == `Arm64.PState || n == `PState

def isCondCodeName (n : Name) : Bool :=
  let n := baseConstName n
  n == `Arm64.CondCode || n == `CondCode

partial def evalConcreteNat? (e : Expr) (finEnv : Std.HashMap FVarId Nat) : MetaM (Option Nat) := do
  let e := e.consumeMData
  match e with
  | .lit (.natVal n) => return some n
  | .const ``Nat.zero _ => return some 0
  | .fvar fid => return finEnv[fid]?
  | .proj n 0 s =>
    if n == ``Fin then evalConcreteNat? s finEnv
    else return none
  | .app .. =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match fn with
    | .const ``Nat.succ _ =>
      if args.size == 1 then
        return (· + 1) <$> (← evalConcreteNat? args[0]! finEnv)
      else return none
    | .const ``OfNat.ofNat _ =>
      if args.size ≥ 2 then evalConcreteNat? args[1]! finEnv
      else return none
    | .const ``Fin.val _ =>
      if args.size ≥ 2 then evalConcreteNat? args[1]! finEnv
      else return none
    | .const ``HAdd.hAdd _ | .const ``Add.add _ | .const ``Nat.add _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        return some (a + b)
      else return none
    | .const ``HSub.hSub _ | .const ``Sub.sub _ | .const ``Nat.sub _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        return some (a - b)
      else return none
    | .const ``HMul.hMul _ | .const ``Mul.mul _ | .const ``Nat.mul _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        return some (a * b)
      else return none
    | .const ``HDiv.hDiv _ | .const ``Div.div _ | .const ``Nat.div _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        return some (a / b)
      else return none
    | .const ``HMod.hMod _ | .const ``Mod.mod _ | .const ``Nat.mod _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        return some (a % b)
      else return none
    | .const ``HPow.hPow _ | .const ``Pow.pow _ | .const ``Nat.pow _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        if b ≤ 256 then return some (a ^ b) else return none
      else return none
    | .const ``Max.max _ | .const ``Nat.max _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        return some (max a b)
      else return none
    | .const ``Min.min _ | .const ``Nat.min _ =>
      if args.size ≥ 2 then
        let some a ← evalConcreteNat? args[args.size - 2]! finEnv | return none
        let some b ← evalConcreteNat? args[args.size - 1]! finEnv | return none
        return some (min a b)
      else return none
    | _ =>
      if !e.hasFVar then
        let e' ← whnf e
        if e' != e then evalConcreteNat? e' finEnv else return none
      else return none
  | _ =>
    if !e.hasFVar then
      let e' ← whnf e
      if e' != e then evalConcreteNat? e' finEnv else return none
    else return none

partial def evalConcreteInt? (e : Expr) (finEnv : Std.HashMap FVarId Nat) : MetaM (Option Int) := do
  let e := e.consumeMData
  let fn := e.getAppFn.consumeMData
  let args := e.getAppArgs
  match fn with
  | .const ``Int.ofNat _ =>
    if args.size == 1 then return Int.ofNat <$> (← evalConcreteNat? args[0]! finEnv)
    else return none
  | .const ``Int.negSucc _ =>
    if args.size == 1 then
      return (fun n => Int.negSucc n) <$> (← evalConcreteNat? args[0]! finEnv)
    else return none
  | .const ``OfNat.ofNat _ =>
    if args.size ≥ 2 then return Int.ofNat <$> (← evalConcreteNat? args[1]! finEnv)
    else return none
  | .const ``Neg.neg _ | .const ``Int.neg _ =>
    if args.size ≥ 1 then return (fun i => -i) <$> (← evalConcreteInt? args[args.size - 1]! finEnv)
    else return none
  | _ => return none

partial def evalConcreteBv? (e : Expr) (finEnv : Std.HashMap FVarId Nat) : MetaM (Option (Nat × Nat)) := do
  let e := e.consumeMData
  let fn := e.getAppFn.consumeMData
  let args := e.getAppArgs
  match fn with
  | .const ``OfNat.ofNat _ =>
    if args.size ≥ 2 then
      let ty := args[0]!.consumeMData
      if ty.getAppFn.isConstOf ``BitVec && ty.getAppNumArgs == 1 then
        let some w ← evalConcreteNat? ty.getAppArgs[0]! finEnv | return none
        let some v ← evalConcreteNat? args[1]! finEnv | return none
        return some (w, if w == 0 then 0 else v % pow2Nat w)
      else if ty.isConstOf ``UInt8 then
        let some v ← evalConcreteNat? args[1]! finEnv | return none
        return some (8, v % pow2Nat 8)
      else if ty.isConstOf ``UInt16 then
        let some v ← evalConcreteNat? args[1]! finEnv | return none
        return some (16, v % pow2Nat 16)
      else if ty.isConstOf ``UInt32 then
        let some v ← evalConcreteNat? args[1]! finEnv | return none
        return some (32, v % pow2Nat 32)
      else if ty.isConstOf ``UInt64 then
        let some v ← evalConcreteNat? args[1]! finEnv | return none
        return some (64, v % pow2Nat 64)
      else return none
    else return none
  | .const ``UInt8.ofNat _ =>
    if args.size == 1 then return (fun v => (8, v % pow2Nat 8)) <$> (← evalConcreteNat? args[0]! finEnv)
    else return none
  | .const ``UInt16.ofNat _ =>
    if args.size == 1 then return (fun v => (16, v % pow2Nat 16)) <$> (← evalConcreteNat? args[0]! finEnv)
    else return none
  | .const ``UInt32.ofNat _ =>
    if args.size == 1 then return (fun v => (32, v % pow2Nat 32)) <$> (← evalConcreteNat? args[0]! finEnv)
    else return none
  | .const ``UInt64.ofNat _ =>
    if args.size == 1 then return (fun v => (64, v % pow2Nat 64)) <$> (← evalConcreteNat? args[0]! finEnv)
    else return none
  | .const ``BitVec.ofNat _ =>
    if args.size == 2 then
      let some w ← evalConcreteNat? args[0]! finEnv | return none
      let some v ← evalConcreteNat? args[1]! finEnv | return none
      return some (w, if w == 0 then 0 else v % pow2Nat w)
    else return none
  | .const ``BitVec.allOnes _ =>
    if args.size == 1 then
      let some w ← evalConcreteNat? args[0]! finEnv | return none
      return some (w, if w == 0 then 0 else pow2Nat w - 1)
    else return none
  | .const ``Complement.complement _ | .const ``BitVec.not _ =>
    if args.size ≥ 1 then
      let some (w, v) ← evalConcreteBv? args[args.size - 1]! finEnv | return none
      return some (w, if w == 0 then 0 else (pow2Nat w - 1) - v)
    else return none
  | .const ``Neg.neg _ | .const ``BitVec.neg _ =>
    if args.size ≥ 1 then
      let some (w, v) ← evalConcreteBv? args[args.size - 1]! finEnv | return none
      return some (w, if w == 0 then 0 else (pow2Nat w - v) % pow2Nat w)
    else return none
  | .const ``BitVec.setWidth _ | .const ``BitVec.zeroExtend _ | .const ``BitVec.truncate _ =>
    if args.size == 3 then
      let some w' ← evalConcreteNat? args[1]! finEnv | return none
      let some (_, v) ← evalConcreteBv? args[2]! finEnv | return none
      return some (w', if w' == 0 then 0 else v % pow2Nat w')
    else return none
  | .const ``BitVec.signExtend _ =>
    if args.size == 3 then
      let some w' ← evalConcreteNat? args[1]! finEnv | return none
      let some (w, v) ← evalConcreteBv? args[2]! finEnv | return none
      if w' == 0 then return some (0, 0)
      else if w' ≤ w then return some (w', v % pow2Nat w')
      else if w == 0 then return some (w', 0)
      else
        let signBit := pow2Nat (w - 1)
        let ext := if v < signBit then v else v + (pow2Nat w' - pow2Nat w)
        return some (w', ext)
    else return none
  | _ => return none

/-- Classify a Lean type into an `SmtSort` if supported. -/
partial def classifyType (ty : Expr) (finEnv : Std.HashMap FVarId Nat := {}) : MetaM (Option SmtSort) := do
  let ty := ty.consumeMData
  if ty.isProp then return some .prop
  let fn := ty.getAppFn.consumeMData
  let args := ty.getAppArgs
  match fn with
  | .const ``BitVec _ =>
    if args.size == 1 then
      let some w ← evalConcreteNat? args[0]! finEnv | return none
      return some (.bv w)
    else return none
  | .const ``UInt8 _ => return some (.uint 8)
  | .const ``UInt16 _ => return some (.uint 16)
  | .const ``UInt32 _ => return some (.uint 32)
  | .const ``UInt64 _ => return some (.uint 64)
  | .const ``Nat _ => return some .nat
  | .const ``Int _ => return some .int
  | .const ``Bool _ => return some .bool
  | .const ``Fin _ =>
    if args.size == 1 then
      if (← evalConcreteNat? args[0]! finEnv).isSome then return some .nat
      else return none
    else return none
  | .const ``Prod _ =>
    if args.size == 2 then
      let some sa ← classifyType args[0]! finEnv | return none
      let some sb ← classifyType args[1]! finEnv | return none
      return some (.prod sa sb)
    else return none
  | .const n _ =>
    if isPStateName n then return some .pstate
    -- Avoid unfolding opaque/spatial types; only whnf lightweight aliases
    if n == ``Eq || n == ``Ne || n == ``And || n == ``Or || n == ``Not || n == ``Iff ||
       n == ``Exists || n == ``True || n == ``False then
      return none
    let ty' ← whnfR ty
    if ty' != ty then classifyType ty' finEnv
    else return none
  | _ =>
    if (← isProp ty) then return none
    let ty' ← whnfR ty
    if ty' != ty then classifyType ty' finEnv
    else return none

def classifyExprType (e : Expr) (finEnv : Std.HashMap FVarId Nat := {}) : MetaM (Option SmtSort) := do
  let ty ← inferType e
  if ← isProp ty then return some .prop
  classifyType ty finEnv

/-! ## SMT-LIB2 Sort & Helper Emission -/

def smtSortStr (mode : EncMode) : SmtSort → String
  | .bv w =>
    match mode with
    | .pureInt => "Int"
    | _ => if w == 0 then "(_ BitVec 1)" else s!"(_ BitVec {w})"
  | .uint w =>
    match mode with
    | .pureInt => "Int"
    | _ => s!"(_ BitVec {w})"
  | .nat =>
    match mode with
    | .boundedBv w => s!"(_ BitVec {w})"
    | _ => "Int"
  | .int => "Int"
  | .bool => "Bool"
  | .prop => "Bool"
  | .pstate => "Bool"
  | .prod _ _ => "Bool"

def freshId : EncM Nat := do
  let s ← get
  set { s with nextId := s.nextId + 1 }
  return s.nextId

def addDecl (d : String) : EncM Unit :=
  modify fun s => { s with decls := s.decls.push d }

def addAssert (a : String) : EncM Unit :=
  modify fun s => { s with asserts := s.asserts.push a }

def emitPow2Def (maxK : Nat := 64) : String :=
  let rec go (k : Nat) : String :=
    if k ≥ maxK then "(carbon_pow2_hi k)"
    else s!"(ite (= k {k}) {pow2Str k} {go (k + 1)})"
  termination_by maxK - k
  s!"(declare-fun carbon_pow2_hi (Int) Int)\n(define-fun carbon_pow2 ((k Int)) Int {go 0})"

def ensureVar (fvarId : FVarId) (leanName : Name) (sort : SmtSort) (finBound? : Option Nat := none) : EncM VarInfo := do
  let s ← get
  if let some info := s.varMap[fvarId]? then
    return info
  let idx ← freshId
  let smtName := sanitizeSmtIdent leanName idx
  let info : VarInfo :=
    match sort, s.mode with
    | .bv w, .pureInt => { fvarId, leanName, smtName, sort := .bv w, asInt := true }
    | .uint w, .pureInt => { fvarId, leanName, smtName, sort := .uint w, asInt := true }
    | .nat, .boundedBv wb => { fvarId, leanName, smtName, sort := .nat, asBvWidth := some wb }
    | _, _ => { fvarId, leanName, smtName, sort }
  match sort, s.mode with
  | .pstate, _ =>
    addDecl s!"(declare-const {smtName}_n Bool)"
    addDecl s!"(declare-const {smtName}_z Bool)"
    addDecl s!"(declare-const {smtName}_c Bool)"
    addDecl s!"(declare-const {smtName}_v Bool)"
  | .bv w, .pureInt =>
    addDecl s!"(declare-const {smtName} Int)"
    addAssert s!"(<= 0 {smtName})"
    if w > 0 then addAssert s!"(< {smtName} {pow2Str w})"
    else addAssert s!"(= {smtName} 0)"
  | .uint w, .pureInt =>
    addDecl s!"(declare-const {smtName} Int)"
    addAssert s!"(<= 0 {smtName})"
    addAssert s!"(< {smtName} {pow2Str w})"
  | .nat, .boundedBv wb =>
    addDecl s!"(declare-const {smtName} (_ BitVec {wb}))"
    if let some b := finBound? then
      if b < pow2Nat wb then
        addAssert s!"(bvult {smtName} {bvLit b wb})"
  | .nat, _ =>
    addDecl s!"(declare-const {smtName} Int)"
    addAssert s!"(<= 0 {smtName})"
    if let some b := finBound? then
      addAssert s!"(< {smtName} {b})"
    modify fun st => { st with natBoundsTerms := st.natBoundsTerms.push smtName }
  | .bv w, _ =>
    addDecl s!"(declare-const {smtName} {smtSortStr s.mode (.bv w)})"
    if w == 0 then addAssert s!"(= {smtName} (_ bv0 1))"
  | _, _ =>
    addDecl s!"(declare-const {smtName} {smtSortStr s.mode sort})"
  modify fun st => { st with vars := st.vars.push info, varMap := st.varMap.insert fvarId info }
  return info

def varSmtVal (info : VarInfo) : SmtVal :=
  match info.sort with
  | .pstate => .pstate s!"{info.smtName}_n" s!"{info.smtName}_z" s!"{info.smtName}_c" s!"{info.smtName}_v"
  | _ => .scalar info.smtName

/-- Abstract an unrecognized expression into a fresh SMT constant (cached by `Expr`). -/
def abstractExpr (e : Expr) (sort : SmtSort) : EncM SmtVal := do
  let s ← get
  if let some name := s.ufConstCache[e]? then
    match sort with
    | .pstate => return .pstate s!"{name}_n" s!"{name}_z" s!"{name}_c" s!"{name}_v"
    | _ => return .scalar name
  let idx ← freshId
  let name := s!"uf_{idx}"
  match sort with
  | .pstate =>
    addDecl s!"(declare-const {name}_n Bool)"
    addDecl s!"(declare-const {name}_z Bool)"
    addDecl s!"(declare-const {name}_c Bool)"
    addDecl s!"(declare-const {name}_v Bool)"
  | .bv w =>
    match s.mode with
    | .pureInt =>
      addDecl s!"(declare-const {name} Int)"
      addAssert s!"(<= 0 {name})"
      if w > 0 then addAssert s!"(< {name} {pow2Str w})"
      else addAssert s!"(= {name} 0)"
    | _ =>
      addDecl s!"(declare-const {name} {smtSortStr s.mode (.bv w)})"
  | .uint w =>
    match s.mode with
    | .pureInt =>
      addDecl s!"(declare-const {name} Int)"
      addAssert s!"(<= 0 {name})"
      addAssert s!"(< {name} {pow2Str w})"
    | _ =>
      addDecl s!"(declare-const {name} (_ BitVec {w}))"
  | .nat =>
    match s.mode with
    | .boundedBv wb =>
      addDecl s!"(declare-const {name} (_ BitVec {wb}))"
    | _ =>
      addDecl s!"(declare-const {name} Int)"
      addAssert s!"(<= 0 {name})"
      modify fun st => { st with natBoundsTerms := st.natBoundsTerms.push name }
  | .prod a b =>
    let va ← abstractExpr (mkApp (.const `_uf_fst []) e) a
    let vb ← abstractExpr (mkApp (.const `_uf_snd []) e) b
    return .prod va vb
  | _ =>
    addDecl s!"(declare-const {name} {smtSortStr s.mode sort})"
  modify fun st =>
    { st with
      ufConstCache := st.ufConstCache.insert e name
      abstractedCount := st.abstractedCount + 1 }
  match sort with
  | .pstate => return .pstate s!"{name}_n" s!"{name}_z" s!"{name}_c" s!"{name}_v"
  | _ => return .scalar name

/-! ## BV Width & Cast Helpers -/

def bvSetWidthSmt (fromW toW : Nat) (x : String) : String :=
  if toW == 0 then "(_ bv0 1)"
  else if fromW == 0 then bvLit 0 toW
  else if toW == fromW then x
  else if toW > fromW then s!"((_ zero_extend {toW - fromW}) {x})"
  else s!"((_ extract {toW - 1} 0) {x})"

def bvSignExtendSmt (fromW toW : Nat) (x : String) : String :=
  if toW == 0 then "(_ bv0 1)"
  else if fromW == 0 then bvLit 0 toW
  else if toW == fromW then x
  else if toW > fromW then s!"((_ sign_extend {toW - fromW}) {x})"
  else s!"((_ extract {toW - 1} 0) {x})"

def bvMsbSmt (w : Nat) (x : String) : String :=
  if w == 0 then "false"
  else s!"(= ((_ extract {w - 1} {w - 1}) {x}) #b1)"

def bvExtractLsbConstSmt (fromW start len : Nat) (x : String) : String :=
  if len == 0 then "(_ bv0 1)"
  else if fromW == 0 || start ≥ fromW then bvLit 0 len
  else
    let avail := fromW - start
    if avail ≥ len then
      s!"((_ extract {start + len - 1} {start}) {x})"
    else
      s!"((_ zero_extend {len - avail}) ((_ extract {fromW - 1} {start}) {x}))"

def addWithCarryBvSmt (w : Nat) (x y cinBool : String) : SmtVal :=
  if w == 0 then
    .prod (.scalar "(_ bv0 1)") (.pstate "false" "true" cinBool "false")
  else
    let w1 := w + 1
    let cin := s!"(ite {cinBool} (_ bv1 {w1}) (_ bv0 {w1}))"
    let usum := s!"(bvadd {cin} (bvadd ((_ zero_extend 1) {y}) ((_ zero_extend 1) {x})))"
    let ssum := s!"(bvadd {cin} (bvadd ((_ sign_extend 1) {y}) ((_ sign_extend 1) {x})))"
    let res := s!"((_ extract {w - 1} 0) {usum})"
    let n := bvMsbSmt w res
    let z := s!"(= {res} {bvLit 0 w})"
    let c := bvMsbSmt w1 usum
    let v := s!"(not (= {bvMsbSmt w1 ssum} {n}))"
    .prod (.scalar res) (.pstate n z c v)

def condHoldsSmt (condName : Name) (n z c v : String) : Option String :=
  let short := match condName with
    | .str _ s => s
    | _ => condName.toString
  match short with
  | "EQ" => some z
  | "NE" => some s!"(not {z})"
  | "CS" | "HS" => some c
  | "CC" | "LO" => some s!"(not {c})"
  | "MI" => some n
  | "PL" => some s!"(not {n})"
  | "VS" => some v
  | "VC" => some s!"(not {v})"
  | "HI" => some s!"(and {c} (not {z}))"
  | "LS" => some s!"(not (and {c} (not {z})))"
  | "GE" => some s!"(= {n} {v})"
  | "LT" => some s!"(not (= {n} {v}))"
  | "GT" => some s!"(and (not {z}) (= {n} {v}))"
  | "LE" => some s!"(not (and (not {z}) (= {n} {v})))"
  | "AL" | "NV" => some "true"
  | _ => none

/-! ## Formula Analysis (Choosing Exact Mode 1 / Mode 2 / Mode 3) -/

structure FormulaProfile where
  hasNatOrInt : Bool := false
  hasSignedInt : Bool := false
  hasBitwiseOp : Bool := false
  hasNatBvBridge : Bool := false
  allArithReducible : Bool := true
  maxBvWidth : Nat := 64
  deriving Inhabited

/-- Inspect expressions to determine whether Mode 1 (`pureInt`) or Mode 3 (`boundedBv`) applies. -/
partial def analyzeExpr (e : Expr) (finEnv : Std.HashMap FVarId Nat) (prof : FormulaProfile) : MetaM FormulaProfile := do
  let e := e.consumeMData
  let mut p := prof
  match e with
  | .fvar fid =>
    if finEnv.contains fid then return p
    let some sort ← classifyExprType e finEnv | return p
    match sort with
    | .nat => return { p with hasNatOrInt := true }
    | .int => return { p with hasNatOrInt := true, hasSignedInt := true }
    | .bv w | .uint w => return { p with maxBvWidth := max p.maxBvWidth w }
    | .pstate => return { p with hasBitwiseOp := true, allArithReducible := false }
    | _ => return p
  | .lit (.natVal _) => return p
  | .forallE _ d b _ =>
    if ← isProp d then
      p ← analyzeExpr d finEnv p
      if !b.hasLooseBVars then
        p ← analyzeExpr b finEnv p
      else
        p ← withLocalDeclD `_h d fun fv => analyzeExpr (b.instantiate1 fv) finEnv p
      return p
    else
      let d' := d.consumeMData
      if d'.getAppFn.isConstOf ``Fin && d'.getAppNumArgs == 1 then
        if let some k ← evalConcreteNat? d'.getAppArgs[0]! finEnv then
          if k ≤ 64 then
            for i in [:k] do
              p ← withLocalDeclD `_i d fun fv =>
                analyzeExpr (b.instantiate1 fv) (finEnv.insert fv.fvarId! i) p
            return p
      return { p with allArithReducible := false }
  | .letE n ty val body _ =>
    p ← analyzeExpr val finEnv p
    withLocalDeclD n ty fun fv => analyzeExpr (body.instantiate1 fv) finEnv p
  | .app .. =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    -- Check if concrete BitVec literal first
    if (← evalConcreteBv? e finEnv).isSome then
      if let some (w, _) ← evalConcreteBv? e finEnv then
        return { p with maxBvWidth := max p.maxBvWidth w }
    match fn with
    | .const ``BitVec.toNat _ =>
      p := { p with hasNatOrInt := true, hasNatBvBridge := true }
      if args.size == 2 then p ← analyzeExpr args[1]! finEnv p
      return p
    | .const ``BitVec.toInt _ =>
      p := { p with hasNatOrInt := true, hasSignedInt := true, hasNatBvBridge := true }
      if args.size == 2 then p ← analyzeExpr args[1]! finEnv p
      return p
    | .const ``BitVec.ofNat _ =>
      p := { p with hasNatOrInt := true, hasNatBvBridge := true }
      if args.size == 2 then
        if let some w ← evalConcreteNat? args[0]! finEnv then
          p := { p with maxBvWidth := max p.maxBvWidth w }
        p ← analyzeExpr args[1]! finEnv p
      return p
    | .const ``BitVec.ofInt _ =>
      p := { p with hasNatOrInt := true, hasSignedInt := true, hasNatBvBridge := true }
      if args.size == 2 then
        if let some w ← evalConcreteNat? args[0]! finEnv then
          p := { p with maxBvWidth := max p.maxBvWidth w }
        p ← analyzeExpr args[1]! finEnv p
      return p
    | .const ``Int.ofNat _ | .const ``Int.negSucc _ | .const ``Int.natAbs _ | .const ``Int.toNat _ =>
      p := { p with hasNatOrInt := true, hasSignedInt := true }
      for a in args do p ← analyzeExpr a finEnv p
      return p
    | .const ``HAnd.hAnd _ | .const ``AndOp.and _ | .const ``BitVec.and _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let some sort ← classifyExprType e finEnv | return { p with allArithReducible := false }
        match sort with
        | .bv w | .uint w =>
          p := { p with maxBvWidth := max p.maxBvWidth w }
          let mut reducibleMask := false
          if let some (mw, mv) ← evalConcreteBv? rhs finEnv then
            if (lowMaskBits? mv).isSome || (alignMaskBits? mw mv).isSome then
              reducibleMask := true
          else if let some (mw, mv) ← evalConcreteBv? lhs finEnv then
            if (lowMaskBits? mv).isSome || (alignMaskBits? mw mv).isSome then
              reducibleMask := true
          if !reducibleMask then
            p := { p with hasBitwiseOp := true, allArithReducible := false }
          p ← analyzeExpr lhs finEnv p
          p ← analyzeExpr rhs finEnv p
          return p
        | _ =>
          p := { p with hasBitwiseOp := true, allArithReducible := false }
          p ← analyzeExpr lhs finEnv p
          p ← analyzeExpr rhs finEnv p
          return p
      return p
    | .const ``HOr.hOr _ | .const ``OrOp.or _ | .const ``BitVec.or _
    | .const ``HXor.hXor _ | .const ``XorOp.xor _ | .const ``BitVec.xor _
    | .const ``Complement.complement _ | .const ``BitVec.not _
    | .const ``BitVec.sshiftRight _ | .const ``BitVec.sshiftRight' _
    | .const ``BitVec.rotateLeft _ | .const ``BitVec.rotateRight _
    | .const ``BitVec.sdiv _ | .const ``BitVec.srem _ | .const ``BitVec.smod _
    | .const ``BitVec.getLsbD _ | .const ``BitVec.getMsbD _
    | .const ``BitVec.replicate _ =>
      p := { p with hasBitwiseOp := true, allArithReducible := false }
      for a in args do
        if !(← isType a) && !(← isProof a) then
          p ← analyzeExpr a finEnv p
      return p
    | .const ``HShiftLeft.hShiftLeft _ | .const ``ShiftLeft.shiftLeft _ | .const ``BitVec.shiftLeft _
    | .const ``HShiftRight.hShiftRight _ | .const ``ShiftRight.shiftRight _ | .const ``BitVec.ushiftRight _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        if (← evalConcreteNat? rhs finEnv).isNone then
          p := { p with hasBitwiseOp := true, allArithReducible := false }
        p ← analyzeExpr lhs finEnv p
        p ← analyzeExpr rhs finEnv p
      return p
    | .const ``BitVec.extractLsb' _ =>
      if args.size == 4 then
        if (← evalConcreteNat? args[1]! finEnv).isNone || (← evalConcreteNat? args[2]! finEnv).isNone then
          p := { p with hasBitwiseOp := true, allArithReducible := false }
        p ← analyzeExpr args[3]! finEnv p
      return p
    | .const ``BitVec.extractLsb _ =>
      if args.size == 4 then
        if (← evalConcreteNat? args[1]! finEnv).isNone || (← evalConcreteNat? args[2]! finEnv).isNone then
          p := { p with hasBitwiseOp := true, allArithReducible := false }
        p ← analyzeExpr args[3]! finEnv p
      return p
    | .const ``Exists _ =>
      if args.size == 2 then
        let α := args[0]!.consumeMData
        if α.getAppFn.isConstOf ``Fin && α.getAppNumArgs == 1 then
          if let some k ← evalConcreteNat? α.getAppArgs[0]! finEnv then
            if k ≤ 64 then
              match args[1]!.consumeMData with
              | .lam _ d b _ =>
                for i in [:k] do
                  p ← withLocalDeclD `_i d fun fv =>
                    analyzeExpr (b.instantiate1 fv) (finEnv.insert fv.fvarId! i) p
                return p
              | _ => return { p with allArithReducible := false }
      return { p with allArithReducible := false }
    | .const n _ =>
      let n := baseConstName n
      if n == `Carbon.AddWithCarry || n == `Arm64.AddWithCarry32 || n == `Arm64.AddWithCarry64 ||
         n == `Carbon.subPState || n == `Carbon.addPState || n == `Carbon.logicalPState ||
         n == `Carbon.adcPState || n == `Carbon.sbcPState || n == `Arm64.ConditionHolds then
        p := { p with hasBitwiseOp := true, allArithReducible := false }
      for a in args do
        if !(← isType a) && !(← isProof a) then
          p ← analyzeExpr a finEnv p
      return p
    | _ =>
      for a in args do
        if !(← isType a) && !(← isProof a) then
          p ← analyzeExpr a finEnv p
      return p
  | _ => return p

/-! ## Main Lean Expr → SMT-LIB2 Encoder -/

mutual

/-- Encode a `BitVec w` / `UInt w` expression as an exact `Int` in `[0, 2^w)` (used in Mode 1). -/
partial def encodeBvAsInt (e : Expr) (w : Nat) : EncM String := do
  let e := e.consumeMData
  let s ← get
  if w == 0 then return "0"
  if let some (_, v) ← evalConcreteBv? e s.finEnv then
    return toString (v % pow2Nat w)
  match e with
  | .fvar fid =>
    if let some val := s.letMap[fid]? then
      return val.asScalar
    let decl ← fid.getDecl
    let info ← ensureVar fid decl.userName (.bv w)
    return info.smtName
  | .letE n ty val body _ =>
    let some sort ← classifyType ty s.finEnv | return (← abstractExpr e (.bv w)).asScalar
    let v ← encodeExpr val sort
    withLocalDeclD n ty fun fv => do
      modify fun st => { st with letMap := st.letMap.insert fv.fvarId! v }
      encodeBvAsInt (body.instantiate1 fv) w
  | _ =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    let mStr := pow2Str w
    match fn with
    | .const ``BitVec.ofNat _ =>
      if args.size == 2 then
        let nSmt ← encodeIntOrNat args[1]! false
        return s!"(mod {nSmt} {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.ofNatLT _ =>
      if args.size ≥ 2 then
        encodeIntOrNat args[1]! false
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.ofInt _ =>
      if args.size == 2 then
        let iSmt ← encodeIntOrNat args[1]! true
        return s!"(mod {iSmt} {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HAdd.hAdd _ | .const ``Add.add _ | .const ``BitVec.add _ =>
      if args.size ≥ 2 then
        let a ← encodeBvAsInt args[args.size - 2]! w
        let b ← encodeBvAsInt args[args.size - 1]! w
        return s!"(mod (+ {a} {b}) {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HSub.hSub _ | .const ``Sub.sub _ | .const ``BitVec.sub _ =>
      if args.size ≥ 2 then
        let a ← encodeBvAsInt args[args.size - 2]! w
        let b ← encodeBvAsInt args[args.size - 1]! w
        return s!"(mod (- {a} {b}) {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HMul.hMul _ | .const ``Mul.mul _ | .const ``BitVec.mul _ =>
      if args.size ≥ 2 then
        let a ← encodeBvAsInt args[args.size - 2]! w
        let b ← encodeBvAsInt args[args.size - 1]! w
        return s!"(mod (* {a} {b}) {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HDiv.hDiv _ | .const ``Div.div _ | .const ``BitVec.udiv _ =>
      if args.size ≥ 2 then
        let a ← encodeBvAsInt args[args.size - 2]! w
        let b ← encodeBvAsInt args[args.size - 1]! w
        return s!"(ite (= {b} 0) 0 (div {a} {b}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HMod.hMod _ | .const ``Mod.mod _ | .const ``BitVec.umod _ =>
      if args.size ≥ 2 then
        let a ← encodeBvAsInt args[args.size - 2]! w
        let b ← encodeBvAsInt args[args.size - 1]! w
        return s!"(ite (= {b} 0) {a} (mod {a} {b}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``Neg.neg _ | .const ``BitVec.neg _ =>
      if args.size ≥ 1 then
        let a ← encodeBvAsInt args[args.size - 1]! w
        return s!"(mod (- {a}) {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.setWidth _ | .const ``BitVec.zeroExtend _ | .const ``BitVec.truncate _ =>
      if args.size == 3 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let x ← encodeBvAsInt args[2]! srcW
        if srcW ≤ w then return x
        else return s!"(mod {x} {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.signExtend _ =>
      if args.size == 3 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let x ← encodeBvAsInt args[2]! srcW
        if w ≤ srcW then return s!"(mod {x} {mStr})"
        else if srcW == 0 then return "0"
        else
          let half := pow2Str (srcW - 1)
          let diff := toString (pow2Nat w - pow2Nat srcW)
          return s!"(ite (< {x} {half}) {x} (+ {x} {diff}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HShiftRight.hShiftRight _ | .const ``ShiftRight.shiftRight _ | .const ``BitVec.ushiftRight _ =>
      if args.size ≥ 2 then
        let some k ← evalConcreteNat? args[args.size - 1]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        if k ≥ w then return "0"
        let a ← encodeBvAsInt args[args.size - 2]! w
        if k == 0 then return a
        else return s!"(div {a} {pow2Str k})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HShiftLeft.hShiftLeft _ | .const ``ShiftLeft.shiftLeft _ | .const ``BitVec.shiftLeft _ =>
      if args.size ≥ 2 then
        let some k ← evalConcreteNat? args[args.size - 1]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        if k ≥ w then return "0"
        let a ← encodeBvAsInt args[args.size - 2]! w
        if k == 0 then return a
        else return s!"(mod (* {a} {pow2Str k}) {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HAnd.hAnd _ | .const ``AndOp.and _ | .const ``BitVec.and _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        if let some (mw, mv) ← evalConcreteBv? rhs s.finEnv then
          let a ← encodeBvAsInt lhs w
          if let some k := lowMaskBits? mv then
            return if k ≥ w then a else s!"(mod {a} {pow2Str k})"
          else if let some k := alignMaskBits? mw mv then
            return if k == 0 then a else if k ≥ w then "0" else s!"(* (div {a} {pow2Str k}) {pow2Str k})"
        else if let some (mw, mv) ← evalConcreteBv? lhs s.finEnv then
          let a ← encodeBvAsInt rhs w
          if let some k := lowMaskBits? mv then
            return if k ≥ w then a else s!"(mod {a} {pow2Str k})"
          else if let some k := alignMaskBits? mw mv then
            return if k == 0 then a else if k ≥ w then "0" else s!"(* (div {a} {pow2Str k}) {pow2Str k})"
        return (← abstractExpr e (.bv w)).asScalar
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.extractLsb' _ =>
      if args.size == 4 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let some start ← evalConcreteNat? args[1]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        if start ≥ srcW then return "0"
        let a ← encodeBvAsInt args[3]! srcW
        let shifted := if start == 0 then a else s!"(div {a} {pow2Str start})"
        return s!"(mod {shifted} {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.extractLsb _ =>
      if args.size == 4 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let some lo ← evalConcreteNat? args[2]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        if lo ≥ srcW then return "0"
        let a ← encodeBvAsInt args[3]! srcW
        let shifted := if lo == 0 then a else s!"(div {a} {pow2Str lo})"
        return s!"(mod {shifted} {mStr})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HAppend.hAppend _ | .const ``Append.append _ | .const ``BitVec.append _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let some (.bv wa) ← classifyExprType lhs s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let some (.bv wb) ← classifyExprType rhs s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let a ← encodeBvAsInt lhs wa
        let b ← encodeBvAsInt rhs wb
        return s!"(+ (* {a} {pow2Str wb}) {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``ite _ =>
      if args.size == 5 then
        let c ← encodeProp args[1]!
        let t ← encodeBvAsInt args[3]! w
        let el ← encodeBvAsInt args[4]! w
        return s!"(ite {c} {t} {el})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``dite _ =>
      if args.size == 5 then
        let c ← encodeProp args[1]!
        let t ← match args[3]!.consumeMData with
          | .lam _ dt bt _ => withLocalDeclD `_ht dt fun fv => encodeBvAsInt (bt.instantiate1 fv) w
          | _ => return (← abstractExpr e (.bv w)).asScalar
        let el ← match args[4]!.consumeMData with
          | .lam _ de be _ => withLocalDeclD `_he de fun fv => encodeBvAsInt (be.instantiate1 fv) w
          | _ => return (← abstractExpr e (.bv w)).asScalar
        return s!"(ite {c} {t} {el})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``cond _ =>
      if args.size == 4 then
        let c ← encodeBool args[1]!
        let t ← encodeBvAsInt args[2]! w
        let el ← encodeBvAsInt args[3]! w
        return s!"(ite {c} {t} {el})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``UInt8.toBitVec _ | .const ``UInt16.toBitVec _
    | .const ``UInt32.toBitVec _ | .const ``UInt64.toBitVec _
    | .const ``UInt8.ofBitVec _ | .const ``UInt16.ofBitVec _
    | .const ``UInt32.ofBitVec _ | .const ``UInt64.ofBitVec _ =>
      if args.size == 1 then encodeBvAsInt args[0]! w
      else return (← abstractExpr e (.bv w)).asScalar
    | _ => return (← abstractExpr e (.bv w)).asScalar

/-- Encode a `BitVec w` / `UInt w` expression in BV modes (`direct` or `boundedBv`). -/
partial def encodeBv (e : Expr) (w : Nat) : EncM String := do
  let s ← get
  if s.mode == .pureInt then
    return ← encodeBvAsInt e w
  let e := e.consumeMData
  if w == 0 then return "(_ bv0 1)"
  if let some (_, v) ← evalConcreteBv? e s.finEnv then
    return bvLit v w
  match e with
  | .fvar fid =>
    if let some val := s.letMap[fid]? then
      return val.asScalar
    let decl ← fid.getDecl
    let info ← ensureVar fid decl.userName (.bv w)
    return info.smtName
  | .letE n ty val body _ =>
    let some sort ← classifyType ty s.finEnv | return (← abstractExpr e (.bv w)).asScalar
    let v ← encodeExpr val sort
    withLocalDeclD n ty fun fv => do
      modify fun st => { st with letMap := st.letMap.insert fv.fvarId! v }
      encodeBv (body.instantiate1 fv) w
  | _ =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match fn with
    | .const ``BitVec.ofNat _ =>
      if args.size == 2 then
        if let some n ← evalConcreteNat? args[1]! s.finEnv then
          return bvLit n w
        match s.mode with
        | .boundedBv wb =>
          let nBv ← encodeIntOrNat args[1]! false
          return bvSetWidthSmt wb w nBv
        | _ =>
          let nInt ← encodeIntOrNat args[1]! false
          return s!"((_ int2bv {w}) {nInt})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.ofNatLT _ =>
      if args.size ≥ 2 then
        match s.mode with
        | .boundedBv wb =>
          let nBv ← encodeIntOrNat args[1]! false
          return bvSetWidthSmt wb w nBv
        | _ =>
          let nInt ← encodeIntOrNat args[1]! false
          return s!"((_ int2bv {w}) {nInt})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.ofInt _ =>
      if args.size == 2 then
        let iInt ← encodeIntOrNat args[1]! true
        return s!"((_ int2bv {w}) {iInt})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.allOnes _ =>
      return bvLit (pow2Nat w - 1) w
    | .const ``HAdd.hAdd _ | .const ``Add.add _ | .const ``BitVec.add _
    | .const ``UInt8.add _ | .const ``UInt16.add _ | .const ``UInt32.add _ | .const ``UInt64.add _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        return s!"(bvadd {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HSub.hSub _ | .const ``Sub.sub _ | .const ``BitVec.sub _
    | .const ``UInt8.sub _ | .const ``UInt16.sub _ | .const ``UInt32.sub _ | .const ``UInt64.sub _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        return s!"(bvsub {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HMul.hMul _ | .const ``Mul.mul _ | .const ``BitVec.mul _
    | .const ``UInt8.mul _ | .const ``UInt16.mul _ | .const ``UInt32.mul _ | .const ``UInt64.mul _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        return s!"(bvmul {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HDiv.hDiv _ | .const ``Div.div _ | .const ``BitVec.udiv _
    | .const ``UInt8.div _ | .const ``UInt16.div _ | .const ``UInt32.div _ | .const ``UInt64.div _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        let zero := bvLit 0 w
        return s!"(ite (= {b} {zero}) {zero} (bvudiv {a} {b}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HMod.hMod _ | .const ``Mod.mod _ | .const ``BitVec.umod _
    | .const ``UInt8.mod _ | .const ``UInt16.mod _ | .const ``UInt32.mod _ | .const ``UInt64.mod _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        let zero := bvLit 0 w
        return s!"(ite (= {b} {zero}) {a} (bvurem {a} {b}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.sdiv _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        let zero := bvLit 0 w
        return s!"(ite (= {b} {zero}) {zero} (bvsdiv {a} {b}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.smtSDiv _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        return s!"(bvsdiv {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.srem _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        let zero := bvLit 0 w
        return s!"(ite (= {b} {zero}) {a} (bvsrem {a} {b}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.smod _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        let zero := bvLit 0 w
        return s!"(ite (= {b} {zero}) {a} (bvsmod {a} {b}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``Neg.neg _ | .const ``BitVec.neg _ =>
      if args.size ≥ 1 then
        let a ← encodeBv args[args.size - 1]! w
        return s!"(bvneg {a})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HAnd.hAnd _ | .const ``AndOp.and _ | .const ``BitVec.and _
    | .const ``UInt8.land _ | .const ``UInt16.land _ | .const ``UInt32.land _ | .const ``UInt64.land _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        return s!"(bvand {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HOr.hOr _ | .const ``OrOp.or _ | .const ``BitVec.or _
    | .const ``UInt8.lor _ | .const ``UInt16.lor _ | .const ``UInt32.lor _ | .const ``UInt64.lor _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        return s!"(bvor {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HXor.hXor _ | .const ``XorOp.xor _ | .const ``BitVec.xor _
    | .const ``UInt8.xor _ | .const ``UInt16.xor _ | .const ``UInt32.xor _ | .const ``UInt64.xor _ =>
      if args.size ≥ 2 then
        let a ← encodeBv args[args.size - 2]! w
        let b ← encodeBv args[args.size - 1]! w
        return s!"(bvxor {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``Complement.complement _ | .const ``BitVec.not _
    | .const ``UInt8.complement _ | .const ``UInt16.complement _
    | .const ``UInt32.complement _ | .const ``UInt64.complement _ =>
      if args.size ≥ 1 then
        let a ← encodeBv args[args.size - 1]! w
        return s!"(bvnot {a})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HShiftLeft.hShiftLeft _ | .const ``ShiftLeft.shiftLeft _ | .const ``BitVec.shiftLeft _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let a ← encodeBv lhs w
        if let some k ← evalConcreteNat? rhs s.finEnv then
          return if k ≥ w then bvLit 0 w else s!"(bvshl {a} {bvLit k w})"
        let some rSort ← classifyExprType rhs s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        match rSort with
        | .nat =>
          match s.mode with
          | .boundedBv wb =>
            let sh ← encodeIntOrNat rhs false
            if wb > w then
              return s!"(ite (bvuge {sh} {bvLit w wb}) {bvLit 0 w} (bvshl {a} {bvSetWidthSmt wb w sh}))"
            else
              return s!"(bvshl {a} {bvSetWidthSmt wb w sh})"
          | _ =>
            let sh ← encodeIntOrNat rhs false
            return s!"(ite (>= {sh} {w}) {bvLit 0 w} (bvshl {a} ((_ int2bv {w}) {sh})))"
        | .bv vw =>
          let sh ← encodeBv rhs vw
          if vw > w then
            return s!"(ite (bvuge {sh} {bvLit w vw}) {bvLit 0 w} (bvshl {a} {bvSetWidthSmt vw w sh}))"
          else
            return s!"(bvshl {a} {bvSetWidthSmt vw w sh})"
        | .uint vw =>
          -- UInt shiftLeft masks shift amount modulo w
          let sh ← encodeBv rhs vw
          let shMod := s!"(bvurem {bvSetWidthSmt vw w sh} {bvLit w w})"
          return s!"(bvshl {a} {shMod})"
        | _ => return (← abstractExpr e (.bv w)).asScalar
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HShiftRight.hShiftRight _ | .const ``ShiftRight.shiftRight _ | .const ``BitVec.ushiftRight _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let a ← encodeBv lhs w
        if let some k ← evalConcreteNat? rhs s.finEnv then
          return if k ≥ w then bvLit 0 w else s!"(bvlshr {a} {bvLit k w})"
        let some rSort ← classifyExprType rhs s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        match rSort with
        | .nat =>
          match s.mode with
          | .boundedBv wb =>
            let sh ← encodeIntOrNat rhs false
            if wb > w then
              return s!"(ite (bvuge {sh} {bvLit w wb}) {bvLit 0 w} (bvlshr {a} {bvSetWidthSmt wb w sh}))"
            else
              return s!"(bvlshr {a} {bvSetWidthSmt wb w sh})"
          | _ =>
            let sh ← encodeIntOrNat rhs false
            return s!"(ite (>= {sh} {w}) {bvLit 0 w} (bvlshr {a} ((_ int2bv {w}) {sh})))"
        | .bv vw =>
          let sh ← encodeBv rhs vw
          if vw > w then
            return s!"(ite (bvuge {sh} {bvLit w vw}) {bvLit 0 w} (bvlshr {a} {bvSetWidthSmt vw w sh}))"
          else
            return s!"(bvlshr {a} {bvSetWidthSmt vw w sh})"
        | .uint vw =>
          let sh ← encodeBv rhs vw
          let shMod := s!"(bvurem {bvSetWidthSmt vw w sh} {bvLit w w})"
          return s!"(bvlshr {a} {shMod})"
        | _ => return (← abstractExpr e (.bv w)).asScalar
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.sshiftRight _ | .const ``BitVec.sshiftRight' _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let a ← encodeBv lhs w
        let signFill := s!"(ite {bvMsbSmt w a} {bvLit (pow2Nat w - 1) w} {bvLit 0 w})"
        if let some k ← evalConcreteNat? rhs s.finEnv then
          return if k ≥ w then signFill else s!"(bvashr {a} {bvLit k w})"
        let some rSort ← classifyExprType rhs s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        match rSort with
        | .nat =>
          match s.mode with
          | .boundedBv wb =>
            let sh ← encodeIntOrNat rhs false
            if wb > w then
              return s!"(ite (bvuge {sh} {bvLit w wb}) {signFill} (bvashr {a} {bvSetWidthSmt wb w sh}))"
            else
              return s!"(bvashr {a} {bvSetWidthSmt wb w sh})"
          | _ =>
            let sh ← encodeIntOrNat rhs false
            return s!"(ite (>= {sh} {w}) {signFill} (bvashr {a} ((_ int2bv {w}) {sh})))"
        | .bv vw =>
          let sh ← encodeBv rhs vw
          if vw > w then
            return s!"(ite (bvuge {sh} {bvLit w vw}) {signFill} (bvashr {a} {bvSetWidthSmt vw w sh}))"
          else
            return s!"(bvashr {a} {bvSetWidthSmt vw w sh})"
        | _ => return (← abstractExpr e (.bv w)).asScalar
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.rotateLeft _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let a ← encodeBv lhs w
        if let some k ← evalConcreteNat? rhs s.finEnv then
          let r := k % w
          return if r == 0 then a else s!"((_ rotate_left {r}) {a})"
        match s.mode with
        | .boundedBv wb =>
          let sh ← encodeIntOrNat rhs false
          let r := bvSetWidthSmt wb w s!"(bvurem {sh} {bvLit w wb})"
          return s!"(ite (= {r} {bvLit 0 w}) {a} (bvor (bvshl {a} {r}) (bvlshr {a} (bvsub {bvLit w w} {r}))))"
        | _ =>
          let sh ← encodeIntOrNat rhs false
          let r := s!"(mod {sh} {w})"
          return s!"(ite (= {r} 0) {a} (bvor (bvshl {a} ((_ int2bv {w}) {r})) (bvlshr {a} ((_ int2bv {w}) (- {w} {r})))))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.rotateRight _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let a ← encodeBv lhs w
        if let some k ← evalConcreteNat? rhs s.finEnv then
          let r := k % w
          return if r == 0 then a else s!"((_ rotate_right {r}) {a})"
        match s.mode with
        | .boundedBv wb =>
          let sh ← encodeIntOrNat rhs false
          let r := bvSetWidthSmt wb w s!"(bvurem {sh} {bvLit w wb})"
          return s!"(ite (= {r} {bvLit 0 w}) {a} (bvor (bvlshr {a} {r}) (bvshl {a} (bvsub {bvLit w w} {r}))))"
        | _ =>
          let sh ← encodeIntOrNat rhs false
          let r := s!"(mod {sh} {w})"
          return s!"(ite (= {r} 0) {a} (bvor (bvlshr {a} ((_ int2bv {w}) {r})) (bvshl {a} ((_ int2bv {w}) (- {w} {r})))))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.setWidth _ | .const ``BitVec.zeroExtend _ | .const ``BitVec.truncate _ =>
      if args.size == 3 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let x ← encodeBv args[2]! srcW
        return bvSetWidthSmt srcW w x
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.setWidth' _ =>
      if args.size == 4 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let x ← encodeBv args[3]! srcW
        return bvSetWidthSmt srcW w x
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.signExtend _ =>
      if args.size == 3 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let x ← encodeBv args[2]! srcW
        return bvSignExtendSmt srcW w x
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.extractLsb' _ =>
      if args.size == 4 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        if srcW == 0 then return bvLit 0 w
        let x ← encodeBv args[3]! srcW
        if let some start ← evalConcreteNat? args[1]! s.finEnv then
          return bvExtractLsbConstSmt srcW start w x
        else
          -- Symbolic start: logical right shift then setWidth
          match s.mode with
          | .boundedBv wb =>
            let st ← encodeIntOrNat args[1]! false
            let shifted :=
              if wb > srcW then s!"(ite (bvuge {st} {bvLit srcW wb}) {bvLit 0 srcW} (bvlshr {x} {bvSetWidthSmt wb srcW st}))"
              else s!"(bvlshr {x} {bvSetWidthSmt wb srcW st})"
            return bvSetWidthSmt srcW w shifted
          | _ =>
            let st ← encodeIntOrNat args[1]! false
            let shifted := s!"(ite (>= {st} {srcW}) {bvLit 0 srcW} (bvlshr {x} ((_ int2bv {srcW}) {st})))"
            return bvSetWidthSmt srcW w shifted
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.extractLsb _ =>
      if args.size == 4 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let x ← encodeBv args[3]! srcW
        if let some lo ← evalConcreteNat? args[2]! s.finEnv then
          return bvExtractLsbConstSmt srcW lo w x
        else
          return (← abstractExpr e (.bv w)).asScalar
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``HAppend.hAppend _ | .const ``Append.append _ | .const ``BitVec.append _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let some (.bv wa) ← classifyExprType lhs s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let some (.bv wb) ← classifyExprType rhs s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        if wa == 0 then encodeBv rhs wb
        else if wb == 0 then encodeBv lhs wa
        else
          let a ← encodeBv lhs wa
          let b ← encodeBv rhs wb
          return s!"(concat {a} {b})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.replicate _ =>
      if args.size == 3 then
        let some srcW ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        let some n ← evalConcreteNat? args[1]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        if n == 0 || srcW == 0 then return bvLit 0 w
        let x ← encodeBv args[2]! srcW
        return if n == 1 then x else s!"((_ repeat {n}) {x})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``ite _ =>
      if args.size == 5 then
        let c ← encodeProp args[1]!
        let t ← encodeBv args[3]! w
        let el ← encodeBv args[4]! w
        return s!"(ite {c} {t} {el})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``dite _ =>
      if args.size == 5 then
        let c ← encodeProp args[1]!
        let t ← match args[3]!.consumeMData with
          | .lam _ dt bt _ => withLocalDeclD `_ht dt fun fv => encodeBv (bt.instantiate1 fv) w
          | _ => return (← abstractExpr e (.bv w)).asScalar
        let el ← match args[4]!.consumeMData with
          | .lam _ de be _ => withLocalDeclD `_he de fun fv => encodeBv (be.instantiate1 fv) w
          | _ => return (← abstractExpr e (.bv w)).asScalar
        return s!"(ite {c} {t} {el})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``cond _ =>
      if args.size == 4 then
        let c ← encodeBool args[1]!
        let t ← encodeBv args[2]! w
        let el ← encodeBv args[3]! w
        return s!"(ite {c} {t} {el})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``Prod.fst _ =>
      if args.size == 3 then
        let p ← encodeExpr args[2]! (.prod (.bv w) .pstate)
        match p with
        | .prod a _ => return a.asScalar
        | _ => return (← abstractExpr e (.bv w)).asScalar
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``UInt8.toBitVec _ | .const ``UInt16.toBitVec _
    | .const ``UInt32.toBitVec _ | .const ``UInt64.toBitVec _
    | .const ``UInt8.ofBitVec _ | .const ``UInt16.ofBitVec _
    | .const ``UInt32.ofBitVec _ | .const ``UInt64.ofBitVec _ =>
      if args.size == 1 then encodeBv args[0]! w
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``UInt8.ofNat _ | .const ``UInt16.ofNat _
    | .const ``UInt32.ofNat _ | .const ``UInt64.ofNat _ =>
      if args.size == 1 then
        if let some n ← evalConcreteNat? args[0]! s.finEnv then
          return bvLit n w
        match s.mode with
        | .boundedBv wb => return bvSetWidthSmt wb w (← encodeIntOrNat args[0]! false)
        | _ => return s!"((_ int2bv {w}) {← encodeIntOrNat args[0]! false})"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``UInt8.shiftLeft _ | .const ``UInt16.shiftLeft _
    | .const ``UInt32.shiftLeft _ | .const ``UInt64.shiftLeft _ =>
      if args.size == 2 then
        let a ← encodeBv args[0]! w
        let b ← encodeBv args[1]! w
        return s!"(bvshl {a} (bvurem {b} {bvLit w w}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``UInt8.shiftRight _ | .const ``UInt16.shiftRight _
    | .const ``UInt32.shiftRight _ | .const ``UInt64.shiftRight _ =>
      if args.size == 2 then
        let a ← encodeBv args[0]! w
        let b ← encodeBv args[1]! w
        return s!"(bvlshr {a} (bvurem {b} {bvLit w w}))"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``BitVec.ofBool _ =>
      if args.size == 1 then
        let b ← encodeBool args[0]!
        return s!"(ite {b} #b1 #b0)"
      else return (← abstractExpr e (.bv w)).asScalar
    | .const ``UInt8.toUInt16 _ | .const ``UInt8.toUInt32 _ | .const ``UInt8.toUInt64 _
    | .const ``UInt16.toUInt8 _ | .const ``UInt16.toUInt32 _ | .const ``UInt16.toUInt64 _
    | .const ``UInt32.toUInt8 _ | .const ``UInt32.toUInt16 _ | .const ``UInt32.toUInt64 _
    | .const ``UInt64.toUInt8 _ | .const ``UInt64.toUInt16 _ | .const ``UInt64.toUInt32 _ =>
      if args.size == 1 then
        let some srcSort ← classifyExprType args[0]! s.finEnv | return (← abstractExpr e (.bv w)).asScalar
        match srcSort with
        | .uint sw | .bv sw =>
          let x ← encodeBv args[0]! sw
          return bvSetWidthSmt sw w x
        | _ => return (← abstractExpr e (.bv w)).asScalar
      else return (← abstractExpr e (.bv w)).asScalar
    | .const n _ =>
      let n := baseConstName n
      if n == `Carbon.adcVal && args.size == 4 then
        let x ← encodeBv args[1]! w
        let y ← encodeBv args[2]! w
        let c ← encodeBool args[3]!
        match addWithCarryBvSmt w x y c with
        | .prod r _ => return r.asScalar
        | _ => return (← abstractExpr e (.bv w)).asScalar
      else if n == `Carbon.sbcVal && args.size == 4 then
        let x ← encodeBv args[1]! w
        let y ← encodeBv args[2]! w
        let c ← encodeBool args[3]!
        match addWithCarryBvSmt w x s!"(bvnot {y})" c with
        | .prod r _ => return r.asScalar
        | _ => return (← abstractExpr e (.bv w)).asScalar
      else
        return (← abstractExpr e (.bv w)).asScalar
    | _ => return (← abstractExpr e (.bv w)).asScalar

/-- Encode a `Nat` (`isInt = false`) or `Int` (`isInt = true`) expression. -/
partial def encodeIntOrNat (e : Expr) (isInt : Bool) : EncM String := do
  let e := e.consumeMData
  let s ← get
  let recordNat (term : String) : EncM String := do
    if !isInt && s.mode != .boundedBv 0 then
      match s.mode with
      | .boundedBv _ => pure ()
      | _ => modify fun st => { st with natBoundsTerms := st.natBoundsTerms.push term }
    return term
  -- Concrete literals first
  if !isInt then
    if let some n ← evalConcreteNat? e s.finEnv then
      match s.mode with
      | .boundedBv wb => return bvLit n wb
      | _ => return ← recordNat (toString n)
  else
    if let some i ← evalConcreteInt? e s.finEnv then
      return intLit i
  match e with
  | .fvar fid =>
    if !isInt then
      if let some k := s.finEnv[fid]? then
        match s.mode with
        | .boundedBv wb => return bvLit k wb
        | _ => return ← recordNat (toString k)
    if let some val := s.letMap[fid]? then
      return val.asScalar
    let decl ← fid.getDecl
    let mut finBound? : Option Nat := none
    let dTy := decl.type.consumeMData
    if dTy.getAppFn.isConstOf ``Fin && dTy.getAppNumArgs == 1 then
      finBound? ← evalConcreteNat? dTy.getAppArgs[0]! s.finEnv
    let info ← ensureVar fid decl.userName (if isInt then .int else .nat) finBound?
    return info.smtName
  | .proj n 0 inner =>
    if n == ``Fin && !isInt then
      encodeIntOrNat inner false
    else
      return (← abstractExpr e (if isInt then .int else .nat)).asScalar
  | .letE n ty val body _ =>
    let some sort ← classifyType ty s.finEnv | return (← abstractExpr e (if isInt then .int else .nat)).asScalar
    let v ← encodeExpr val sort
    withLocalDeclD n ty fun fv => do
      modify fun st => { st with letMap := st.letMap.insert fv.fvarId! v }
      encodeIntOrNat (body.instantiate1 fv) isInt
  | _ =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match s.mode with
    | .boundedBv wb =>
      -- Pure QF_BV encoding for Nat (only reached after Check 1 proved < 2^wb)
      match fn with
      | .const ``Fin.val _ =>
        if args.size ≥ 2 then encodeIntOrNat args[1]! false
        else return (← abstractExpr e .nat).asScalar
      | .const ``Nat.succ _ =>
        if args.size == 1 then
          let a ← encodeIntOrNat args[0]! false
          return s!"(bvadd {a} {bvLit 1 wb})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``HAdd.hAdd _ | .const ``Add.add _ | .const ``Nat.add _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! false
          let b ← encodeIntOrNat args[args.size - 1]! false
          return s!"(bvadd {a} {b})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``HSub.hSub _ | .const ``Sub.sub _ | .const ``Nat.sub _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! false
          let b ← encodeIntOrNat args[args.size - 1]! false
          return s!"(ite (bvuge {a} {b}) (bvsub {a} {b}) {bvLit 0 wb})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``HMul.hMul _ | .const ``Mul.mul _ | .const ``Nat.mul _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! false
          let b ← encodeIntOrNat args[args.size - 1]! false
          return s!"(bvmul {a} {b})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``HDiv.hDiv _ | .const ``Div.div _ | .const ``Nat.div _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! false
          let b ← encodeIntOrNat args[args.size - 1]! false
          return s!"(ite (= {b} {bvLit 0 wb}) {bvLit 0 wb} (bvudiv {a} {b}))"
        else return (← abstractExpr e .nat).asScalar
      | .const ``HMod.hMod _ | .const ``Mod.mod _ | .const ``Nat.mod _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! false
          let b ← encodeIntOrNat args[args.size - 1]! false
          return s!"(ite (= {b} {bvLit 0 wb}) {a} (bvurem {a} {b}))"
        else return (← abstractExpr e .nat).asScalar
      | .const ``HPow.hPow _ | .const ``Pow.pow _ | .const ``Nat.pow _ =>
        if args.size ≥ 2 then
          if let some 2 ← evalConcreteNat? args[args.size - 2]! s.finEnv then
            let exp ← encodeIntOrNat args[args.size - 1]! false
            return s!"(bvshl {bvLit 1 wb} {exp})"
        return (← abstractExpr e .nat).asScalar
      | .const ``Max.max _ | .const ``Nat.max _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! false
          let b ← encodeIntOrNat args[args.size - 1]! false
          return s!"(ite (bvule {a} {b}) {b} {a})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``Min.min _ | .const ``Nat.min _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! false
          let b ← encodeIntOrNat args[args.size - 1]! false
          return s!"(ite (bvule {a} {b}) {a} {b})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``BitVec.toNat _ =>
        if args.size == 2 then
          let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .nat).asScalar
          let x ← encodeBv args[1]! w
          return bvSetWidthSmt w wb x
        else return (← abstractExpr e .nat).asScalar
      | .const ``UInt8.toNat _ =>
        if args.size == 1 then return bvSetWidthSmt 8 wb (← encodeBv args[0]! 8)
        else return (← abstractExpr e .nat).asScalar
      | .const ``UInt16.toNat _ =>
        if args.size == 1 then return bvSetWidthSmt 16 wb (← encodeBv args[0]! 16)
        else return (← abstractExpr e .nat).asScalar
      | .const ``UInt32.toNat _ =>
        if args.size == 1 then return bvSetWidthSmt 32 wb (← encodeBv args[0]! 32)
        else return (← abstractExpr e .nat).asScalar
      | .const ``UInt64.toNat _ =>
        if args.size == 1 then return bvSetWidthSmt 64 wb (← encodeBv args[0]! 64)
        else return (← abstractExpr e .nat).asScalar
      | .const ``ite _ =>
        if args.size == 5 then
          let c ← encodeProp args[1]!
          let t ← encodeIntOrNat args[3]! false
          let el ← encodeIntOrNat args[4]! false
          return s!"(ite {c} {t} {el})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``cond _ =>
        if args.size == 4 then
          let c ← encodeBool args[1]!
          let t ← encodeIntOrNat args[2]! false
          let el ← encodeIntOrNat args[3]! false
          return s!"(ite {c} {t} {el})"
        else return (← abstractExpr e .nat).asScalar
      | _ => return (← abstractExpr e .nat).asScalar
    | _ =>
      -- Standard Int encoding (`pureInt` or `direct`)
      match fn with
      | .const ``Fin.val _ =>
        if args.size ≥ 2 then encodeIntOrNat args[1]! false
        else return (← abstractExpr e .nat).asScalar
      | .const ``Int.ofNat _ =>
        if args.size == 1 then encodeIntOrNat args[0]! false
        else return (← abstractExpr e .int).asScalar
      | .const ``Int.negSucc _ =>
        if args.size == 1 then
          let a ← encodeIntOrNat args[0]! false
          return s!"(- (+ {a} 1))"
        else return (← abstractExpr e .int).asScalar
      | .const ``Int.natAbs _ =>
        if args.size == 1 then
          let a ← encodeIntOrNat args[0]! true
          recordNat s!"(ite (< {a} 0) (- {a}) {a})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``Int.toNat _ =>
        if args.size == 1 then
          let a ← encodeIntOrNat args[0]! true
          recordNat s!"(ite (< {a} 0) 0 {a})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``Nat.succ _ =>
        if args.size == 1 then
          let a ← encodeIntOrNat args[0]! false
          recordNat s!"(+ {a} 1)"
        else return (← abstractExpr e .nat).asScalar
      | .const ``HAdd.hAdd _ | .const ``Add.add _ | .const ``Nat.add _ | .const ``Int.add _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! isInt
          let b ← encodeIntOrNat args[args.size - 1]! isInt
          recordNat s!"(+ {a} {b})"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``HSub.hSub _ | .const ``Sub.sub _ | .const ``Nat.sub _ | .const ``Int.sub _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! isInt
          let b ← encodeIntOrNat args[args.size - 1]! isInt
          if isInt then return s!"(- {a} {b})"
          else recordNat s!"(ite (>= {a} {b}) (- {a} {b}) 0)"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``HMul.hMul _ | .const ``Mul.mul _ | .const ``Nat.mul _ | .const ``Int.mul _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! isInt
          let b ← encodeIntOrNat args[args.size - 1]! isInt
          recordNat s!"(* {a} {b})"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``HDiv.hDiv _ | .const ``Div.div _ | .const ``Nat.div _ | .const ``Int.ediv _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! isInt
          let bExpr := args[args.size - 1]!
          if let some bv ← evalConcreteNat? bExpr s.finEnv then
            if bv == 0 then return "0"
            else recordNat s!"(div {a} {bv})"
          else
            let b ← encodeIntOrNat bExpr isInt
            recordNat s!"(ite (= {b} 0) 0 (div {a} {b}))"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``HMod.hMod _ | .const ``Mod.mod _ | .const ``Nat.mod _ | .const ``Int.emod _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! isInt
          let bExpr := args[args.size - 1]!
          if let some bv ← evalConcreteNat? bExpr s.finEnv then
            if bv == 0 then return a
            else recordNat s!"(mod {a} {bv})"
          else
            let b ← encodeIntOrNat bExpr isInt
            recordNat s!"(ite (= {b} 0) {a} (mod {a} {b}))"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``Neg.neg _ | .const ``Int.neg _ =>
        if args.size ≥ 1 then
          let a ← encodeIntOrNat args[args.size - 1]! true
          return s!"(- {a})"
        else return (← abstractExpr e .int).asScalar
      | .const ``HPow.hPow _ | .const ``Pow.pow _ | .const ``Nat.pow _ =>
        if args.size ≥ 2 then
          if let some 2 ← evalConcreteNat? args[args.size - 2]! s.finEnv then
            let exp ← encodeIntOrNat args[args.size - 1]! false
            modify fun st => { st with needPow2 := true, pow2Exps := st.pow2Exps.push exp }
            recordNat s!"(carbon_pow2 {exp})"
          else
            return (← abstractExpr e (if isInt then .int else .nat)).asScalar
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``Max.max _ | .const ``Nat.max _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! isInt
          let b ← encodeIntOrNat args[args.size - 1]! isInt
          recordNat s!"(ite (<= {a} {b}) {b} {a})"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``Min.min _ | .const ``Nat.min _ =>
        if args.size ≥ 2 then
          let a ← encodeIntOrNat args[args.size - 2]! isInt
          let b ← encodeIntOrNat args[args.size - 1]! isInt
          recordNat s!"(ite (<= {a} {b}) {a} {b})"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``BitVec.toNat _ =>
        if args.size == 2 then
          let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .nat).asScalar
          if s.mode == .pureInt then
            encodeBvAsInt args[1]! w
          else
            let x ← encodeBv args[1]! w
            recordNat s!"(bv2nat {x})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``BitVec.toInt _ =>
        if args.size == 2 then
          let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .int).asScalar
          if w == 0 then return "0"
          if s.mode == .pureInt then
            let x ← encodeBvAsInt args[1]! w
            return s!"(ite (< {x} {pow2Str (w - 1)}) {x} (- {x} {pow2Str w}))"
          else
            let x ← encodeBv args[1]! w
            return s!"(ite {bvMsbSmt w x} (- (bv2nat {x}) {pow2Str w}) (bv2nat {x}))"
        else return (← abstractExpr e .int).asScalar
      | .const ``UInt8.toNat _ =>
        if args.size == 1 then
          if s.mode == .pureInt then encodeBvAsInt args[0]! 8
          else recordNat s!"(bv2nat {← encodeBv args[0]! 8})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``UInt16.toNat _ =>
        if args.size == 1 then
          if s.mode == .pureInt then encodeBvAsInt args[0]! 16
          else recordNat s!"(bv2nat {← encodeBv args[0]! 16})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``UInt32.toNat _ =>
        if args.size == 1 then
          if s.mode == .pureInt then encodeBvAsInt args[0]! 32
          else recordNat s!"(bv2nat {← encodeBv args[0]! 32})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``UInt64.toNat _ =>
        if args.size == 1 then
          if s.mode == .pureInt then encodeBvAsInt args[0]! 64
          else recordNat s!"(bv2nat {← encodeBv args[0]! 64})"
        else return (← abstractExpr e .nat).asScalar
      | .const ``ite _ =>
        if args.size == 5 then
          let c ← encodeProp args[1]!
          let t ← encodeIntOrNat args[3]! isInt
          let el ← encodeIntOrNat args[4]! isInt
          recordNat s!"(ite {c} {t} {el})"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``dite _ =>
        if args.size == 5 then
          let c ← encodeProp args[1]!
          let t ← match args[3]!.consumeMData with
            | .lam _ dt bt _ => withLocalDeclD `_ht dt fun fv => encodeIntOrNat (bt.instantiate1 fv) isInt
            | _ => return (← abstractExpr e (if isInt then .int else .nat)).asScalar
          let el ← match args[4]!.consumeMData with
            | .lam _ de be _ => withLocalDeclD `_he de fun fv => encodeIntOrNat (be.instantiate1 fv) isInt
            | _ => return (← abstractExpr e (if isInt then .int else .nat)).asScalar
          recordNat s!"(ite {c} {t} {el})"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | .const ``cond _ =>
        if args.size == 4 then
          let c ← encodeBool args[1]!
          let t ← encodeIntOrNat args[2]! isInt
          let el ← encodeIntOrNat args[3]! isInt
          recordNat s!"(ite {c} {t} {el})"
        else return (← abstractExpr e (if isInt then .int else .nat)).asScalar
      | _ => return (← abstractExpr e (if isInt then .int else .nat)).asScalar

/-- Encode a `PState` expression into 4 SMT `Bool` terms `(n, z, c, v)`. -/
partial def encodePState (e : Expr) : EncM (String × String × String × String) := do
  let e := e.consumeMData
  let s ← get
  match e with
  | .fvar fid =>
    if let some (.pstate n z c v) := s.letMap[fid]? then
      return (n, z, c, v)
    let decl ← fid.getDecl
    let info ← ensureVar fid decl.userName .pstate
    return (s!"{info.smtName}_n", s!"{info.smtName}_z", s!"{info.smtName}_c", s!"{info.smtName}_v")
  | _ =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match fn with
    | .const n _ =>
      let n := baseConstName n
      let short := match n with | .str _ st => st | _ => ""
      if short == "zero" && args.isEmpty then
        return ("false", "false", "false", "false")
      else if short == "mk" && args.size == 4 then
        return (← encodeBool args[0]!, ← encodeBool args[1]!, ← encodeBool args[2]!, ← encodeBool args[3]!)
      else if short == "ofBits4" && args.size == 1 then
        let b ← encodeBv args[0]! 4
        return (s!"(= ((_ extract 3 3) {b}) #b1)",
                s!"(= ((_ extract 2 2) {b}) #b1)",
                s!"(= ((_ extract 1 1) {b}) #b1)",
                s!"(= ((_ extract 0 0) {b}) #b1)")
      else if n == `Carbon.subPState && args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return ("false", "false", "false", "false")
        let x ← encodeBv args[1]! w
        let y ← encodeBv args[2]! w
        match addWithCarryBvSmt w x s!"(bvnot {y})" "true" with
        | .prod _ (.pstate fn' fz fc fv) => return (fn', fz, fc, fv)
        | _ => return ("false", "false", "false", "false")
      else if n == `Carbon.addPState && args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return ("false", "false", "false", "false")
        let x ← encodeBv args[1]! w
        let y ← encodeBv args[2]! w
        match addWithCarryBvSmt w x y "false" with
        | .prod _ (.pstate fn' fz fc fv) => return (fn', fz, fc, fv)
        | _ => return ("false", "false", "false", "false")
      else if n == `Carbon.adcPState && args.size == 4 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return ("false", "false", "false", "false")
        let x ← encodeBv args[1]! w
        let y ← encodeBv args[2]! w
        let c ← encodeBool args[3]!
        match addWithCarryBvSmt w x y c with
        | .prod _ (.pstate fn' fz fc fv) => return (fn', fz, fc, fv)
        | _ => return ("false", "false", "false", "false")
      else if n == `Carbon.sbcPState && args.size == 4 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return ("false", "false", "false", "false")
        let x ← encodeBv args[1]! w
        let y ← encodeBv args[2]! w
        let c ← encodeBool args[3]!
        match addWithCarryBvSmt w x s!"(bvnot {y})" c with
        | .prod _ (.pstate fn' fz fc fv) => return (fn', fz, fc, fv)
        | _ => return ("false", "false", "false", "false")
      else if n == `Carbon.logicalPState && args.size == 2 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return ("false", "false", "false", "false")
        let r ← encodeBv args[1]! w
        return (bvMsbSmt w r, s!"(= {r} {bvLit 0 w})", "false", "false")
      else if n == ``Prod.snd && args.size == 3 then
        let inner := args[2]!.consumeMData
        let ifn := inner.getAppFn.consumeMData
        let iargs := inner.getAppArgs
        match ifn with
        | .const iname _ =>
          if iname == `Carbon.AddWithCarry && iargs.size == 4 then
            let some w ← evalConcreteNat? iargs[0]! s.finEnv | return ("false", "false", "false", "false")
            let x ← encodeBv iargs[1]! w
            let y ← encodeBv iargs[2]! w
            let c ← encodeBool iargs[3]!
            match addWithCarryBvSmt w x y c with
            | .prod _ (.pstate fn' fz fc fv) => return (fn', fz, fc, fv)
            | _ => return ("false", "false", "false", "false")
          else if (iname == `Arm64.AddWithCarry32 || iname == `Arm64.AddWithCarry64) && iargs.size == 3 then
            let w := if iname == `Arm64.AddWithCarry32 then 32 else 64
            let x ← encodeBv iargs[0]! w
            let y ← encodeBv iargs[1]! w
            let c ← encodeBool iargs[2]!
            match addWithCarryBvSmt w x y c with
            | .prod _ (.pstate fn' fz fc fv) => return (fn', fz, fc, fv)
            | _ => return ("false", "false", "false", "false")
          else
            match ← abstractExpr e .pstate with
            | .pstate fn' fz fc fv => return (fn', fz, fc, fv)
            | _ => return ("false", "false", "false", "false")
        | _ =>
          match ← abstractExpr e .pstate with
          | .pstate fn' fz fc fv => return (fn', fz, fc, fv)
          | _ => return ("false", "false", "false", "false")
      else if n == ``ite && args.size == 5 then
        let cond ← encodeProp args[1]!
        let (tn, tz, tc, tv) ← encodePState args[3]!
        let (en, ez, ec, ev) ← encodePState args[4]!
        return (s!"(ite {cond} {tn} {en})", s!"(ite {cond} {tz} {ez})",
                s!"(ite {cond} {tc} {ec})", s!"(ite {cond} {tv} {ev})")
      else if n == ``cond && args.size == 4 then
        let cond ← encodeBool args[1]!
        let (tn, tz, tc, tv) ← encodePState args[2]!
        let (en, ez, ec, ev) ← encodePState args[3]!
        return (s!"(ite {cond} {tn} {en})", s!"(ite {cond} {tz} {ez})",
                s!"(ite {cond} {tc} {ec})", s!"(ite {cond} {tv} {ev})")
      else
        match ← abstractExpr e .pstate with
        | .pstate fn' fz fc fv => return (fn', fz, fc, fv)
        | _ => return ("false", "false", "false", "false")
    | _ =>
      match ← abstractExpr e .pstate with
      | .pstate fn' fz fc fv => return (fn', fz, fc, fv)
      | _ => return ("false", "false", "false", "false")

/-- Encode a `Bool` expression. -/
partial def encodeBool (e : Expr) : EncM String := do
  let e := e.consumeMData
  let s ← get
  match e with
  | .const ``Bool.true _ => return "true"
  | .const ``Bool.false _ => return "false"
  | .fvar fid =>
    if let some b := s.boolEnv[fid]? then
      return if b then "true" else "false"
    if let some val := s.letMap[fid]? then
      return val.asScalar
    let decl ← fid.getDecl
    let info ← ensureVar fid decl.userName .bool
    return info.smtName
  | .proj n idx inner =>
    if isPStateName n then
      let (pn, pz, pc, pv) ← encodePState inner
      return match idx with | 0 => pn | 1 => pz | 2 => pc | _ => pv
    else return (← abstractExpr e .bool).asScalar
  | .letE n ty val body _ =>
    let some sort ← classifyType ty s.finEnv | return (← abstractExpr e .bool).asScalar
    let v ← encodeExpr val sort
    withLocalDeclD n ty fun fv => do
      modify fun st => { st with letMap := st.letMap.insert fv.fvarId! v }
      encodeBool (body.instantiate1 fv)
  | _ =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match fn with
    | .const ``Bool.and _ =>
      if args.size == 2 then return s!"(and {← encodeBool args[0]!} {← encodeBool args[1]!})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``Bool.or _ =>
      if args.size == 2 then return s!"(or {← encodeBool args[0]!} {← encodeBool args[1]!})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``Bool.xor _ =>
      if args.size == 2 then return s!"(xor {← encodeBool args[0]!} {← encodeBool args[1]!})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``Bool.not _ =>
      if args.size == 1 then return s!"(not {← encodeBool args[0]!})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``decide _ =>
      if args.size ≥ 1 then encodeProp args[0]!
      else return (← abstractExpr e .bool).asScalar
    | .const ``BEq.beq _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        encodeEq lhs rhs
      else return (← abstractExpr e .bool).asScalar
    | .const ``bne _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        return s!"(not {← encodeEq lhs rhs})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``BitVec.ult _ =>
      if args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .bool).asScalar
        if s.mode == .pureInt then
          return s!"(< {← encodeBvAsInt args[1]! w} {← encodeBvAsInt args[2]! w})"
        else
          return s!"(bvult {← encodeBv args[1]! w} {← encodeBv args[2]! w})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``BitVec.ule _ =>
      if args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .bool).asScalar
        if s.mode == .pureInt then
          return s!"(<= {← encodeBvAsInt args[1]! w} {← encodeBvAsInt args[2]! w})"
        else
          return s!"(bvule {← encodeBv args[1]! w} {← encodeBv args[2]! w})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``BitVec.slt _ =>
      if args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .bool).asScalar
        if w == 0 then return "false"
        if s.mode == .pureInt then
          let a ← encodeBvAsInt args[1]! w
          let b ← encodeBvAsInt args[2]! w
          let half := pow2Str (w - 1)
          let full := pow2Str w
          let sa := s!"(ite (< {a} {half}) {a} (- {a} {full}))"
          let sb := s!"(ite (< {b} {half}) {b} (- {b} {full}))"
          return s!"(< {sa} {sb})"
        else
          return s!"(bvslt {← encodeBv args[1]! w} {← encodeBv args[2]! w})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``BitVec.sle _ =>
      if args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .bool).asScalar
        if w == 0 then return "true"
        if s.mode == .pureInt then
          let a ← encodeBvAsInt args[1]! w
          let b ← encodeBvAsInt args[2]! w
          let half := pow2Str (w - 1)
          let full := pow2Str w
          let sa := s!"(ite (< {a} {half}) {a} (- {a} {full}))"
          let sb := s!"(ite (< {b} {half}) {b} (- {b} {full}))"
          return s!"(<= {sa} {sb})"
        else
          return s!"(bvsle {← encodeBv args[1]! w} {← encodeBv args[2]! w})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``BitVec.msb _ =>
      if args.size == 2 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .bool).asScalar
        if w == 0 then return "false"
        if s.mode == .pureInt then
          return s!"(>= {← encodeBvAsInt args[1]! w} {pow2Str (w - 1)})"
        else
          return bvMsbSmt w (← encodeBv args[1]! w)
      else return (← abstractExpr e .bool).asScalar
    | .const ``BitVec.getLsbD _ =>
      if args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .bool).asScalar
        if w == 0 then return "false"
        if let some idx ← evalConcreteNat? args[2]! s.finEnv then
          if idx ≥ w then return "false"
          if s.mode == .pureInt then
            let x ← encodeBvAsInt args[1]! w
            return s!"(= (mod (div {x} {pow2Str idx}) 2) 1)"
          else
            let x ← encodeBv args[1]! w
            return s!"(= ((_ extract {idx} {idx}) {x}) #b1)"
        else
          let x ← encodeBv args[1]! w
          match s.mode with
          | .boundedBv wb =>
            let idx ← encodeIntOrNat args[2]! false
            return s!"(and (bvult {idx} {bvLit w wb}) (= ((_ extract 0 0) (bvlshr {x} {bvSetWidthSmt wb w idx})) #b1))"
          | _ =>
            let idx ← encodeIntOrNat args[2]! false
            return s!"(and (< {idx} {w}) (= ((_ extract 0 0) (bvlshr {x} ((_ int2bv {w}) {idx}))) #b1))"
      else return (← abstractExpr e .bool).asScalar
    | .const ``BitVec.getMsbD _ =>
      if args.size == 3 then
        let some w ← evalConcreteNat? args[0]! s.finEnv | return (← abstractExpr e .bool).asScalar
        if w == 0 then return "false"
        if let some idx ← evalConcreteNat? args[2]! s.finEnv then
          if idx ≥ w then return "false"
          let bit := w - 1 - idx
          let x ← encodeBv args[1]! w
          return s!"(= ((_ extract {bit} {bit}) {x}) #b1)"
        else return (← abstractExpr e .bool).asScalar
      else return (← abstractExpr e .bool).asScalar
    | .const ``ite _ =>
      if args.size == 5 then
        return s!"(ite {← encodeProp args[1]!} {← encodeBool args[3]!} {← encodeBool args[4]!})"
      else return (← abstractExpr e .bool).asScalar
    | .const ``cond _ =>
      if args.size == 4 then
        return s!"(ite {← encodeBool args[1]!} {← encodeBool args[2]!} {← encodeBool args[3]!})"
      else return (← abstractExpr e .bool).asScalar
    | .const n _ =>
      let n := baseConstName n
      if n == `Arm64.ConditionHolds && args.size == 2 then
        let cExpr ← whnf args[0]!
        let (pn, pz, pc, pv) ← encodePState args[1]!
        match cExpr.getAppFn.consumeMData with
        | .const cn _ =>
          if let some res := condHoldsSmt cn pn pz pc pv then return res
          else return (← abstractExpr e .bool).asScalar
        | _ => return (← abstractExpr e .bool).asScalar
      else if (n == `Arm64.PState.n || n == `Arm64.PState.z || n == `Arm64.PState.c || n == `Arm64.PState.v) && args.size == 1 then
        let (pn, pz, pc, pv) ← encodePState args[0]!
        return match n with
          | `Arm64.PState.n => pn | `Arm64.PState.z => pz
          | `Arm64.PState.c => pc | _ => pv
      else return (← abstractExpr e .bool).asScalar
    | _ => return (← abstractExpr e .bool).asScalar

/-- Exact BV-side recognition for `x.toNat % 2^k = c`, `x.toNat < c`, `x.toNat < y.toNat`, etc. in Mode 2. -/
partial def tryEncodeNatCmpAsBv? (op : String) (lhs rhs : Expr) : EncM (Option String) := do
  let s ← get
  if s.mode != .direct || s.collectingBounds then return none
  -- Pattern 1: `(x.toNat % 2^k) op c` (e.g. `sp.toNat % 16 = 0`)
  let matchModPow2? (e : Expr) : MetaM (Option (Nat × Nat × Expr)) := do
    let e := e.consumeMData
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    if (fn.isConstOf ``HMod.hMod || fn.isConstOf ``Mod.mod || fn.isConstOf ``Nat.mod) && args.size ≥ 2 then
      let a := args[args.size - 2]!.consumeMData
      let b := args[args.size - 1]!.consumeMData
      if let some bv ← evalConcreteNat? b s.finEnv then
        if let some k := exactLog2? bv then
          if a.getAppFn.isConstOf ``BitVec.toNat && a.getAppNumArgs == 2 then
            if let some w ← evalConcreteNat? a.getAppArgs[0]! s.finEnv then
              if 0 < k && k ≤ w then
                return some (w, k, a.getAppArgs[1]!)
    return none
  if let some (w, k, xExpr) ← matchModPow2? lhs then
    if let some c ← evalConcreteNat? rhs s.finEnv then
      let x ← encodeBv xExpr w
      let lo := bvExtractLsbConstSmt w 0 k x
      let lim := pow2Nat k
      return match op with
      | "=" => some (if c ≥ lim then "false" else s!"(= {lo} {bvLit c k})")
      | "<" => some (if c == 0 then "false" else if c ≥ lim then "true" else s!"(bvult {lo} {bvLit c k})")
      | "<=" => some (if c ≥ lim - 1 then "true" else s!"(bvule {lo} {bvLit c k})")
      | _ => none
  -- Pattern 2: `x.toNat op y.toNat` (same width)
  let matchToNat? (e : Expr) : MetaM (Option (Nat × Expr)) := do
    let e := e.consumeMData
    if e.getAppFn.isConstOf ``BitVec.toNat && e.getAppNumArgs == 2 then
      if let some w ← evalConcreteNat? e.getAppArgs[0]! s.finEnv then
        return some (w, e.getAppArgs[1]!)
    return none
  if let some (wx, xExpr) ← matchToNat? lhs then
    if let some (wy, yExpr) ← matchToNat? rhs then
      if wx == wy && wx > 0 then
        let x ← encodeBv xExpr wx
        let y ← encodeBv yExpr wy
        return match op with
        | "=" => some s!"(= {x} {y})"
        | "<" => some s!"(bvult {x} {y})"
        | "<=" => some s!"(bvule {x} {y})"
        | _ => none
    if let some c ← evalConcreteNat? rhs s.finEnv then
      if wx > 0 then
        let x ← encodeBv xExpr wx
        let lim := pow2Nat wx
        return match op with
        | "=" => some (if c ≥ lim then "false" else s!"(= {x} {bvLit c wx})")
        | "<" => some (if c == 0 then "false" else if c ≥ lim then "true" else s!"(bvult {x} {bvLit c wx})")
        | "<=" => some (if c ≥ lim - 1 then "true" else s!"(bvule {x} {bvLit c wx})")
        | _ => none
  if let some (wy, yExpr) ← matchToNat? rhs then
    if let some c ← evalConcreteNat? lhs s.finEnv then
      if wy > 0 then
        let y ← encodeBv yExpr wy
        let lim := pow2Nat wy
        return match op with
        | "=" => some (if c ≥ lim then "false" else s!"(= {bvLit c wy} {y})")
        | "<" => some (if c ≥ lim - 1 then "false" else s!"(bvult {bvLit c wy} {y})")
        | "<=" => some (if c == 0 then "true" else if c ≥ lim then "false" else s!"(bvule {bvLit c wy} {y})")
        | _ => none
  return none

/-- Encode an equality `lhs = rhs` across any supported `SmtSort`. -/
partial def encodeEq (lhs rhs : Expr) : EncM String := do
  let s ← get
  let some sort ← classifyExprType lhs s.finEnv | return (← abstractExpr (← mkEq lhs rhs) .prop).asScalar
  match sort with
  | .bv w | .uint w =>
    let a ← encodeBv lhs w
    let b ← encodeBv rhs w
    return s!"(= {a} {b})"
  | .nat =>
    if let some bvCmp ← tryEncodeNatCmpAsBv? "=" lhs rhs then
      return bvCmp
    let a ← encodeIntOrNat lhs false
    let b ← encodeIntOrNat rhs false
    return s!"(= {a} {b})"
  | .int =>
    let a ← encodeIntOrNat lhs true
    let b ← encodeIntOrNat rhs true
    return s!"(= {a} {b})"
  | .bool =>
    let a ← encodeBool lhs
    let b ← encodeBool rhs
    return s!"(= {a} {b})"
  | .prop =>
    let a ← encodeProp lhs
    let b ← encodeProp rhs
    return s!"(= {a} {b})"
  | .pstate =>
    let (an, az, ac, av) ← encodePState lhs
    let (bn, bz, bc, bv) ← encodePState rhs
    return s!"(and (= {an} {bn}) (= {az} {bz}) (= {ac} {bc}) (= {av} {bv}))"
  | .prod _ _ =>
    return (← abstractExpr (← mkEq lhs rhs) .prop).asScalar

/-- Encode a `Prop` expression as an SMT `Bool`. -/
partial def encodeProp (e : Expr) : EncM String := do
  let e := e.consumeMData
  let s ← get
  match e with
  | .const ``True _ => return "true"
  | .const ``False _ => return "false"
  | .forallE n d b _ =>
    if ← isProp d then
      let lhs ← encodeProp d
      let rhs ←
        if !b.hasLooseBVars then encodeProp b
        else withLocalDeclD n d fun fv => encodeProp (b.instantiate1 fv)
      return s!"(=> {lhs} {rhs})"
    else
      -- Bounded Fin k or Bool quantifier unrolling
      let d' := d.consumeMData
      if d'.getAppFn.isConstOf ``Fin && d'.getAppNumArgs == 1 then
        if let some k ← evalConcreteNat? d'.getAppArgs[0]! s.finEnv then
          if k == 0 then return "true"
          if k ≤ 64 then
            let mut parts : Array String := #[]
            for i in [:k] do
              let pi ← withLocalDeclD n d fun fv => do
                let prev := (← get).finEnv
                modify fun st => { st with finEnv := st.finEnv.insert fv.fvarId! i }
                let res ← encodeProp (b.instantiate1 fv)
                modify fun st => { st with finEnv := prev }
                return res
              parts := parts.push pi
            return if parts.size == 1 then parts[0]! else "(and " ++ " ".intercalate parts.toList ++ ")"
      if d'.isConstOf ``Bool then
        let mut parts : Array String := #[]
        for bv in #[false, true] do
          let pb ← withLocalDeclD n d fun fv => do
            let prev := (← get).boolEnv
            modify fun st => { st with boolEnv := st.boolEnv.insert fv.fvarId! bv }
            let res ← encodeProp (b.instantiate1 fv)
            modify fun st => { st with boolEnv := prev }
            return res
          parts := parts.push pb
        return s!"(and {parts[0]!} {parts[1]!})"
      return (← abstractExpr e .prop).asScalar
  | .letE n ty val body _ =>
    let some sort ← classifyType ty s.finEnv | return (← abstractExpr e .prop).asScalar
    let v ← encodeExpr val sort
    withLocalDeclD n ty fun fv => do
      modify fun st => { st with letMap := st.letMap.insert fv.fvarId! v }
      encodeProp (body.instantiate1 fv)
  | _ =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match fn with
    | .const ``And _ =>
      if args.size == 2 then return s!"(and {← encodeProp args[0]!} {← encodeProp args[1]!})"
      else return (← abstractExpr e .prop).asScalar
    | .const ``Or _ =>
      if args.size == 2 then return s!"(or {← encodeProp args[0]!} {← encodeProp args[1]!})"
      else return (← abstractExpr e .prop).asScalar
    | .const ``Not _ =>
      if args.size == 1 then return s!"(not {← encodeProp args[0]!})"
      else return (← abstractExpr e .prop).asScalar
    | .const ``Iff _ =>
      if args.size == 2 then return s!"(= {← encodeProp args[0]!} {← encodeProp args[1]!})"
      else return (← abstractExpr e .prop).asScalar
    | .const ``Eq _ =>
      if args.size == 3 then encodeEq args[1]! args[2]!
      else return (← abstractExpr e .prop).asScalar
    | .const ``Ne _ =>
      if args.size == 3 then return s!"(not {← encodeEq args[1]! args[2]!})"
      else return (← abstractExpr e .prop).asScalar
    | .const ``LT.lt _ | .const ``Nat.lt _ | .const ``Int.lt _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let some sort ← classifyExprType lhs s.finEnv | return (← abstractExpr e .prop).asScalar
        match sort with
        | .bv w | .uint w =>
          if s.mode == .pureInt then return s!"(< {← encodeBvAsInt lhs w} {← encodeBvAsInt rhs w})"
          else return s!"(bvult {← encodeBv lhs w} {← encodeBv rhs w})"
        | .nat =>
          if let some bvCmp ← tryEncodeNatCmpAsBv? "<" lhs rhs then return bvCmp
          let a ← encodeIntOrNat lhs false
          let b ← encodeIntOrNat rhs false
          match s.mode with
          | .boundedBv _ => return s!"(bvult {a} {b})"
          | _ => return s!"(< {a} {b})"
        | .int =>
          return s!"(< {← encodeIntOrNat lhs true} {← encodeIntOrNat rhs true})"
        | _ => return (← abstractExpr e .prop).asScalar
      else return (← abstractExpr e .prop).asScalar
    | .const ``LE.le _ | .const ``Nat.le _ | .const ``Int.le _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        let some sort ← classifyExprType lhs s.finEnv | return (← abstractExpr e .prop).asScalar
        match sort with
        | .bv w | .uint w =>
          if s.mode == .pureInt then return s!"(<= {← encodeBvAsInt lhs w} {← encodeBvAsInt rhs w})"
          else return s!"(bvule {← encodeBv lhs w} {← encodeBv rhs w})"
        | .nat =>
          if let some bvCmp ← tryEncodeNatCmpAsBv? "<=" lhs rhs then return bvCmp
          let a ← encodeIntOrNat lhs false
          let b ← encodeIntOrNat rhs false
          match s.mode with
          | .boundedBv _ => return s!"(bvule {a} {b})"
          | _ => return s!"(<= {a} {b})"
        | .int =>
          return s!"(<= {← encodeIntOrNat lhs true} {← encodeIntOrNat rhs true})"
        | _ => return (← abstractExpr e .prop).asScalar
      else return (← abstractExpr e .prop).asScalar
    | .const ``GT.gt _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        encodeProp (← mkAppM ``LT.lt #[rhs, lhs])
      else return (← abstractExpr e .prop).asScalar
    | .const ``GE.ge _ =>
      if args.size ≥ 2 then
        let lhs := args[args.size - 2]!
        let rhs := args[args.size - 1]!
        encodeProp (← mkAppM ``LE.le #[rhs, lhs])
      else return (← abstractExpr e .prop).asScalar
    | .const ``Exists _ =>
      if args.size == 2 then
        let α := args[0]!.consumeMData
        match args[1]!.consumeMData with
        | .lam n d b _ =>
          if α.getAppFn.isConstOf ``Fin && α.getAppNumArgs == 1 then
            if let some k ← evalConcreteNat? α.getAppArgs[0]! s.finEnv then
              if k == 0 then return "false"
              if k ≤ 64 then
                let mut parts : Array String := #[]
                for i in [:k] do
                  let pi ← withLocalDeclD n d fun fv => do
                    let prev := (← get).finEnv
                    modify fun st => { st with finEnv := st.finEnv.insert fv.fvarId! i }
                    let res ← encodeProp (b.instantiate1 fv)
                    modify fun st => { st with finEnv := prev }
                    return res
                  parts := parts.push pi
                return if parts.size == 1 then parts[0]! else "(or " ++ " ".intercalate parts.toList ++ ")"
          if α.isConstOf ``Bool then
            let mut parts : Array String := #[]
            for bv in #[false, true] do
              let pb ← withLocalDeclD n d fun fv => do
                let prev := (← get).boolEnv
                modify fun st => { st with boolEnv := st.boolEnv.insert fv.fvarId! bv }
                let res ← encodeProp (b.instantiate1 fv)
                modify fun st => { st with boolEnv := prev }
                return res
              parts := parts.push pb
            return s!"(or {parts[0]!} {parts[1]!})"
          return (← abstractExpr e .prop).asScalar
        | _ => return (← abstractExpr e .prop).asScalar
      else return (← abstractExpr e .prop).asScalar
    | .const ``ite _ =>
      if args.size == 5 then
        return s!"(ite {← encodeProp args[1]!} {← encodeProp args[3]!} {← encodeProp args[4]!})"
      else return (← abstractExpr e .prop).asScalar
    | .const ``dite _ =>
      if args.size == 5 then
        let c ← encodeProp args[1]!
        let t ← match args[3]!.consumeMData with
          | .lam _ dt bt _ => withLocalDeclD `_ht dt fun fv => encodeProp (bt.instantiate1 fv)
          | _ => return (← abstractExpr e .prop).asScalar
        let el ← match args[4]!.consumeMData with
          | .lam _ de be _ => withLocalDeclD `_he de fun fv => encodeProp (be.instantiate1 fv)
          | _ => return (← abstractExpr e .prop).asScalar
        return s!"(ite {c} {t} {el})"
      else return (← abstractExpr e .prop).asScalar
    | .const ``cond _ =>
      if args.size == 4 then
        return s!"(ite {← encodeBool args[1]!} {← encodeProp args[2]!} {← encodeProp args[3]!})"
      else return (← abstractExpr e .prop).asScalar
    | _ =>
      -- Try one delta/whnf step for user-defined Prop abbreviations
      let e' ← whnf e
      if e' != e then encodeProp e'
      else return (← abstractExpr e .prop).asScalar

partial def encodeExpr (e : Expr) (sort : SmtSort) : EncM SmtVal := do
  match sort with
  | .bv w | .uint w => return .scalar (← encodeBv e w)
  | .nat => return .scalar (← encodeIntOrNat e false)
  | .int => return .scalar (← encodeIntOrNat e true)
  | .bool => return .scalar (← encodeBool e)
  | .prop => return .scalar (← encodeProp e)
  | .pstate =>
    let (n, z, c, v) ← encodePState e
    return .pstate n z c v
  | .prod a b =>
    let e := e.consumeMData
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match fn with
    | .const ``Prod.mk _ =>
      if args.size == 4 then
        return .prod (← encodeExpr args[2]! a) (← encodeExpr args[3]! b)
      else abstractExpr e (.prod a b)
    | .const n _ =>
      if n == `Carbon.AddWithCarry && args.size == 4 then
        if let .bv w := a then
          let x ← encodeBv args[1]! w
          let y ← encodeBv args[2]! w
          let c ← encodeBool args[3]!
          return addWithCarryBvSmt w x y c
      else if (n == `Arm64.AddWithCarry32 || n == `Arm64.AddWithCarry64) && args.size == 3 then
        let w := if n == `Arm64.AddWithCarry32 then 32 else 64
        let x ← encodeBv args[0]! w
        let y ← encodeBv args[1]! w
        let c ← encodeBool args[2]!
        return addWithCarryBvSmt w x y c
      abstractExpr e (.prod a b)
    | _ => abstractExpr e (.prod a b)

end

/-! ## Relevant Local Context Slicing & Outer `∀` Peeling -/

def isIgnoredHead (n : Name) : Bool :=
  let s := n.toString
  s.endsWith "Reaches" || s.endsWith "SepProp" || s.endsWith "AbiCallOk" ||
  s.endsWith "ElfRunsTo" || s.endsWith "CodeAtomLoaded" || s.endsWith "RODataAtomLoaded" ||
  s.endsWith "GotSlotFrozen" || s.endsWith "VeneerLoaded" || s.endsWith "LinkPlacement" ||
  s.endsWith "World" || s.endsWith "State" || s.endsWith "PtsTo" ||
  s.endsWith "AllocIface" || s.endsWith "CalleeSavedPreserved"

/-- Quick syntactic check that a `Prop` has at least one translatable relational/logical head. -/
partial def isTranslatableProp (e : Expr) : MetaM Bool := do
  let e := e.consumeMData
  match e with
  | .const ``True _ | .const ``False _ => return true
  | .forallE _ d b _ =>
    if ← isProp d then
      return (← isTranslatableProp d) || (← isTranslatableProp b)
    else
      let d' := d.consumeMData
      return (d'.getAppFn.isConstOf ``Fin) || d'.isConstOf ``Bool
  | _ =>
    let fn := e.getAppFn.consumeMData
    let args := e.getAppArgs
    match fn with
    | .const ``And _ | .const ``Or _ | .const ``Iff _ =>
      if args.size == 2 then return (← isTranslatableProp args[0]!) || (← isTranslatableProp args[1]!)
      else return false
    | .const ``Not _ =>
      if args.size == 1 then isTranslatableProp args[0]! else return false
    | .const ``Eq _ | .const ``Ne _ =>
      if args.size == 3 then return (← classifyType args[0]!).isSome
      else return false
    | .const ``LT.lt _ | .const ``LE.le _ | .const ``GT.gt _ | .const ``GE.ge _
    | .const ``Nat.lt _ | .const ``Nat.le _ | .const ``Int.lt _ | .const ``Int.le _ =>
      if args.size ≥ 2 then
        return (← classifyExprType args[args.size - 2]!).isSome
      else return false
    | .const ``Exists _ => return true
    | .const n _ =>
      if isIgnoredHead n then return false
      return false
    | _ => return false

/-- Collect all `FVarId`s transitively needed from the current `LCtx` for `target`. -/
def collectRelevantFVars (target : Expr) : MetaM (Array FVarId) := do
  let lctx ← getLCtx
  let initSet := Lean.collectFVars {} target
  let mut rel : Std.HashSet FVarId := {}
  for fv in initSet.fvarIds do
    rel := rel.insert fv
  let mut changed := true
  while changed do
    changed := false
    for decl in lctx do
      if decl.isAuxDecl || decl.isImplementationDetail then
        continue
      let fid := decl.fvarId
      if rel.contains fid then
        -- Pull in FVars from its type and let-value
        let tSet := Lean.collectFVars {} (← instantiateMVars decl.type)
        for f in tSet.fvarIds do
          if !rel.contains f then
            rel := rel.insert f
            changed := true
        if let some val := decl.value? then
          let vSet := Lean.collectFVars {} (← instantiateMVars val)
          for f in vSet.fvarIds do
            if !rel.contains f then
              rel := rel.insert f
              changed := true
      else if ← isProp decl.type then
        let ty ← instantiateMVars decl.type
        let hSet := Lean.collectFVars {} ty
        let touchesRel := hSet.fvarIds.any (fun f => rel.contains f)
        if touchesRel then
          if ← isTranslatableProp ty then
            rel := rel.insert fid
            changed := true
            for f in hSet.fvarIds do
              if !rel.contains f then
                rel := rel.insert f
  -- Order by LCtx declaration index
  let mut ordered : Array (Nat × FVarId) := #[]
  for fid in rel do
    if let some decl := lctx.find? fid then
      if !decl.isAuxDecl && !decl.isImplementationDetail then
        ordered := ordered.push (decl.index, fid)
  let sorted := ordered.qsort (fun a b => a.1 < b.1)
  return sorted.map (·.2)

/-- Peel leading `∀` / `→` binders from `target` (unfolding top-level `Prop` aliases as needed). -/
partial def withPeeledGoal {α : Type} (target : Expr)
    (k : Array FVarId → Array Expr → Expr → MetaM α) : MetaM α := do
  let rec go (e : Expr) (vars : Array FVarId) (hyps : Array Expr) : MetaM α := do
    let e := e.consumeMData
    match e with
    | .forallE n d b bi =>
      if ← isProp d then
        if !b.hasLooseBVars then
          go b vars (hyps.push d)
        else
          withLocalDecl n bi d fun fv =>
            go (b.instantiate1 fv) vars (hyps.push d)
      else
        withLocalDecl n bi d fun fv =>
          go (b.instantiate1 fv) (vars.push fv.fvarId!) hyps
    | _ =>
      let fn := e.getAppFn.consumeMData
      let isKnownHead := match fn with
        | .const n _ =>
          n == ``Eq || n == ``Ne || n == ``And || n == ``Or || n == ``Not || n == ``Iff ||
          n == ``Exists || n == ``True || n == ``False ||
          n == ``LT.lt || n == ``LE.le || n == ``GT.gt || n == ``GE.ge ||
          n == ``Nat.lt || n == ``Nat.le || n == ``Int.lt || n == ``Int.le ||
          n == ``ite || n == ``dite || n == ``cond
        | _ => true
      if !isKnownHead then
        let e' ← whnf e
        if e' != e then return ← go e' vars hyps
      k vars hyps e
  go target #[] #[]

/-! ## S-Expression Parser & Z3 Model Decoder -/

inductive SExp where
  | atom (s : String)
  | list (xs : Array SExp)
  deriving Inhabited, Repr

partial def parseSExps (input : String) : Array SExp :=
  let chars := input.toList.toArray
  let len := chars.size
  let rec skipWs (i : Nat) : Nat :=
    if h : i < len then
      let c := chars[i]
      if c.isWhitespace then skipWs (i + 1)
      else if c == ';' then
        -- skip line comment
        let rec skipLine (j : Nat) : Nat :=
          if hj : j < len then
            if chars[j] == '\n' then skipWs (j + 1)
            else skipLine (j + 1)
          else j
        skipLine (i + 1)
      else i
    else i
  let rec parseOne (i : Nat) : Option (SExp × Nat) :=
    let i := skipWs i
    if h : i < len then
      let c := chars[i]
      if c == '(' then
        let rec parseList (j : Nat) (acc : Array SExp) : Option (SExp × Nat) :=
          let j := skipWs j
          if hj : j < len then
            if chars[j] == ')' then some (.list acc, j + 1)
            else
              match parseOne j with
              | some (elem, j') =>
                if j' > j then parseList j' (acc.push elem)
                else none
              | none => none
          else none
        parseList (i + 1) #[]
      else if c == ')' then
        none
      else if c == '"' then
        let rec parseStr (j : Nat) (acc : List Char) : Option (SExp × Nat) :=
          if hj : j < len then
            let cj := chars[j]
            if cj == '"' then some (.atom (String.ofList acc.reverse), j + 1)
            else parseStr (j + 1) (cj :: acc)
          else none
        parseStr (i + 1) []
      else if c == '|' then
        let rec parsePipe (j : Nat) (acc : List Char) : Option (SExp × Nat) :=
          if hj : j < len then
            let cj := chars[j]
            if cj == '|' then some (.atom (String.ofList acc.reverse), j + 1)
            else parsePipe (j + 1) (cj :: acc)
          else none
        parsePipe (i + 1) []
      else
        let rec parseAtom (j : Nat) (acc : List Char) : SExp × Nat :=
          if hj : j < len then
            let cj := chars[j]
            if cj.isWhitespace || cj == '(' || cj == ')' then
              (.atom (String.ofList acc.reverse), j)
            else parseAtom (j + 1) (cj :: acc)
          else (.atom (String.ofList acc.reverse), j)
        some (parseAtom i [])
    else none
  let rec parseAll (i : Nat) (acc : Array SExp) : Array SExp :=
    let i := skipWs i
    if i ≥ len then acc
    else
      match parseOne i with
      | some (e, i') =>
        if i' > i then parseAll i' (acc.push e) else acc
      | none => acc
  parseAll 0 #[]

def sexpToInt? : SExp → Option Int
  | .atom s =>
    if s.startsWith "#x" then
      (Int.ofNat ·) <$> parseHexNat? (s.drop 2).toString
    else if s.startsWith "#b" then
      (Int.ofNat ·) <$> parseBinNat? (s.drop 2).toString
    else if let some n := s.toNat? then
      some (Int.ofNat n)
    else none
  | .list #[.atom "-", inner] =>
    (fun i => -i) <$> sexpToInt? inner
  | .list #[.atom "_", .atom bvStr, _] =>
    if bvStr.startsWith "bv" then
      (Int.ofNat ·) <$> (bvStr.drop 2).toString.toNat?
    else none
  | _ => none

def sexpToBool? : SExp → Option Bool
  | .atom "true" => some true
  | .atom "false" => some false
  | _ => none

partial def extractModelMap (sexps : Array SExp) : Std.HashMap String SExp :=
  let rec visit (e : SExp) (acc : Std.HashMap String SExp) : Std.HashMap String SExp :=
    match e with
    | .list #[.atom "define-fun", .atom name, .list #[], _sort, val] =>
      acc.insert name val
    | .list xs =>
      xs.foldl (fun m sub => visit sub m) acc
    | _ => acc
  sexps.foldl (fun m e => visit e m) {}

def formatCounterexample (vars : Array VarInfo) (model : Std.HashMap String SExp) : String :=
  let lines := vars.map fun v =>
    match v.sort with
    | .bv w =>
      let u := match model[v.smtName]? >>= sexpToInt? with
        | some i => if w == 0 then 0 else i.toNat % pow2Nat w
        | none => 0
      let hex := natToHex u
      let signed : Int :=
        if w == 0 then 0
        else if u ≥ pow2Nat (w - 1) then Int.ofNat u - Int.ofNat (pow2Nat w)
        else Int.ofNat u
      s!"  {v.leanName} : BitVec {w} = 0x{hex}#{w} (unsigned: {u}, signed: {signed})"
    | .uint w =>
      let u := match model[v.smtName]? >>= sexpToInt? with
        | some i => i.toNat % pow2Nat w
        | none => 0
      s!"  {v.leanName} : UInt{w} = 0x{natToHex u} ({u})"
    | .nat =>
      let u := match model[v.smtName]? >>= sexpToInt? with
        | some i => i.toNat
        | none => 0
      s!"  {v.leanName} : Nat = {u}"
    | .int =>
      let i := (model[v.smtName]? >>= sexpToInt?).getD 0
      s!"  {v.leanName} : Int = {i}"
    | .bool =>
      let b := (model[v.smtName]? >>= sexpToBool?).getD false
      s!"  {v.leanName} : Bool = {b}"
    | .pstate =>
      let bn := (model[s!"{v.smtName}_n"]? >>= sexpToBool?).getD false
      let bz := (model[s!"{v.smtName}_z"]? >>= sexpToBool?).getD false
      let bc := (model[s!"{v.smtName}_c"]? >>= sexpToBool?).getD false
      let bv := (model[s!"{v.smtName}_v"]? >>= sexpToBool?).getD false
      s!"  {v.leanName} : PState = \{ n := {bn}, z := {bz}, c := {bc}, v := {bv} }"
    | _ => s!"  {v.leanName} = <opaque>"
  "\n".intercalate lines.toList

/-! ## Z3 Process Runner -/

inductive Z3Status where
  | unsat
  | sat (modelText : String)
  | unknown (reason : String)
  | error (msg : String)
  deriving Inhabited

def resolveZ3Path (opts : Options) : IO String := do
  let optPath := carbon.bvOracle.z3Path.get opts
  if !optPath.isEmpty then return optPath
  if let some envPath ← IO.getEnv "LEAN_BV_Z3" then
    if !envPath.isEmpty then return envPath
  -- Check PATH via `z3 --version`, falling back to `~/.local/bin/z3`
  let tryBin (p : String) : IO Bool := do
    try
      let out ← IO.Process.output { cmd := p, args := #["--version"] }
      return out.exitCode == 0
    catch _ =>
      return false
  if ← tryBin "z3" then return "z3"
  if let some home ← IO.getEnv "HOME" then
    let localZ3 := s!"{home}/.local/bin/z3"
    if ← tryBin localZ3 then return localZ3
  throw <| IO.userError
    "Z3 executable not found. Install `z3` on PATH or `~/.local/bin/z3`, or set `LEAN_BV_Z3` / `set_option carbon.bvOracle.z3Path \"...\"`."

def runZ3 (z3Path : String) (timeoutSec : Nat) (script : String) : IO (Z3Status × Nat) := do
  let t0 ← IO.monoMsNow
  let child ←
    try
      IO.Process.spawn {
        cmd := z3Path
        args := #[s!"-T:{max 1 timeoutSec}", "-in"]
        stdin := .piped
        stdout := .piped
        stderr := .piped
      }
    catch e =>
      return (.error s!"failed to launch Z3 at '{z3Path}': {e}", 0)
  let (stdin, child) ← child.takeStdin
  stdin.putStr script
  stdin.flush
  drop stdin
  let stdout ← child.stdout.readToEnd
  let stderr ← child.stderr.readToEnd
  let _ ← child.wait
  let t1 ← IO.monoMsNow
  let elapsed := t1 - t0
  let lines := stdout.splitOn "\n" |>.map (·.trimAscii.toString) |>.filter (!·.isEmpty)
  match lines with
  | [] =>
    let msg := if stderr.trimAscii.toString.isEmpty then "Z3 produced empty output" else stderr.trimAscii.toString
    return (.error msg, elapsed)
  | first :: rest =>
    if first == "unsat" then
      return (.unsat, elapsed)
    else if first == "sat" then
      return (.sat ("\n".intercalate rest), elapsed)
    else if first == "unknown" || first == "timeout" then
      return (.unknown first, elapsed)
    else if first.startsWith "(error" then
      return (.error (first ++ if stderr.isEmpty then "" else "\n" ++ stderr), elapsed)
    else
      return (.unknown s!"unexpected Z3 output: {first}", elapsed)
where
  drop {α : Type} (_ : α) : IO Unit := pure ()

/-! ## Script Assembly & 3-Tier Exact Solver Driver -/

def buildSmtScript (logic : String) (st : EncState) (needModel : Bool) : String := Id.run do
  let mut lines : Array String := #[s!"(set-logic {logic})"]
  if st.needPow2 then
    lines := lines.push (emitPow2Def 64)
  for d in st.decls do
    lines := lines.push d
  for a in st.asserts do
    lines := lines.push s!"(assert {a})"
  lines := lines.push "(check-sat)"
  if needModel then
    lines := lines.push "(get-model)"
  "\n".intercalate lines.toList ++ "\n"

def encodeProblem (mode : EncMode) (relFVars : Array FVarId) (peeledVars : Array FVarId)
    (peeledHyps : Array Expr) (concl : Expr) : MetaM EncState := do
  let initSt : EncState := { mode }
  let ((), st) ← (show EncM Unit from do
    -- Register relevant local variables, lets, and hypotheses
    for fid in relFVars do
      let decl ← fid.getDecl
      if ← isProp decl.type then
        let hSmt ← encodeProp (← instantiateMVars decl.type)
        addAssert hSmt
      else if let some val := decl.value? then
        if let some sort ← classifyType (← instantiateMVars decl.type) then
          let v ← encodeExpr (← instantiateMVars val) sort
          modify fun st => { st with letMap := st.letMap.insert fid v }
      else
        if let some sort ← classifyType (← instantiateMVars decl.type) then
          let mut finBound? : Option Nat := none
          let dTy := (← instantiateMVars decl.type).consumeMData
          if dTy.getAppFn.isConstOf ``Fin && dTy.getAppNumArgs == 1 then
            finBound? ← evalConcreteNat? dTy.getAppArgs[0]! {}
          let _ ← ensureVar fid decl.userName sort finBound?
    -- Register peeled goal variables
    for fid in peeledVars do
      let decl ← fid.getDecl
      if let some sort ← classifyType (← instantiateMVars decl.type) then
        let mut finBound? : Option Nat := none
        let dTy := (← instantiateMVars decl.type).consumeMData
        if dTy.getAppFn.isConstOf ``Fin && dTy.getAppNumArgs == 1 then
          finBound? ← evalConcreteNat? dTy.getAppArgs[0]! {}
        let _ ← ensureVar fid decl.userName sort finBound?
    -- Assert peeled hypotheses
    for h in peeledHyps do
      let hSmt ← encodeProp (← instantiateMVars h)
      addAssert hSmt
    -- Assert negated conclusion
    let cSmt ← encodeProp (← instantiateMVars concl)
    addAssert s!"(not {cSmt})"
  ).run initSt
  return st

/-- Sound Check 1 for Mode 3: prove under pure-Int hypotheses that every `Nat` subterm `< 2^wb`
    and every `2^k` exponent `< wb`. -/
def verifyNatBoundsForBv (wb : Nat) (relFVars : Array FVarId) (peeledVars : Array FVarId)
    (peeledHyps : Array Expr) (concl : Expr) (z3Path : String) : MetaM (Bool × Nat) := do
  let initSt : EncState := { mode := .direct, collectingBounds := true }
  let ((), st) ← (show EncM Unit from do
    let mut pureHyps : Array Expr := #[]
    let mut nonPureHyps : Array Expr := #[]
    let mut nonPureLets : Array (Expr × SmtSort) := #[]
    for fid in relFVars do
      let decl ← fid.getDecl
      if ← isProp decl.type then
        let ty ← instantiateMVars decl.type
        let prof ← analyzeExpr ty {} {}
        if !prof.hasBitwiseOp then
          pureHyps := pureHyps.push ty
        else
          nonPureHyps := nonPureHyps.push ty
      else if let some val := decl.value? then
        if let some sort ← classifyType (← instantiateMVars decl.type) then
          let val ← instantiateMVars val
          let prof ← analyzeExpr val {} {}
          if !prof.hasBitwiseOp then
            let v ← encodeExpr val sort
            modify fun st => { st with letMap := st.letMap.insert fid v }
          else
            nonPureLets := nonPureLets.push (val, sort)
      else
        if let some sort ← classifyType (← instantiateMVars decl.type) then
          let _ ← ensureVar fid decl.userName sort
    for fid in peeledVars do
      let decl ← fid.getDecl
      if let some sort ← classifyType (← instantiateMVars decl.type) then
        let _ ← ensureVar fid decl.userName sort
    for h in peeledHyps do
      let h ← instantiateMVars h
      let prof ← analyzeExpr h {} {}
      if !prof.hasBitwiseOp then
        pureHyps := pureHyps.push h
      else
        nonPureHyps := nonPureHyps.push h
    -- Assert only pure-Int hypotheses (sound weakening!)
    for h in pureHyps do
      let hSmt ← encodeProp h
      addAssert hSmt
    -- Visit non-pure hypotheses/lets and conclusion purely to collect all `natBoundsTerms` &
    -- `pow2Exps` (without asserting them) so no `Nat` literal/subterm >= 2^wb can slip past Check 1.
    let savedAsserts := (← get).asserts
    for (val, sort) in nonPureLets do
      let _ ← encodeExpr val sort
    for h in nonPureHyps do
      let _ ← encodeProp h
    let _ ← encodeProp (← instantiateMVars concl)
    modify fun s => { s with asserts := savedAsserts }
    -- Check if ANY Nat term can reach >= 2^wb or any pow2 exp can reach >= wb
    let stNow ← get
    let mut bad : Array String := #[]
    let lim := pow2Str wb
    for t in stNow.natBoundsTerms do
      bad := bad.push s!"(>= {t} {lim})"
    for e in stNow.pow2Exps do
      bad := bad.push s!"(>= {e} {wb})"
    if bad.isEmpty then
      addAssert "false"
    else
      addAssert ("(or " ++ " ".intercalate bad.toList ++ ")")
  ).run initSt
  let script := buildSmtScript "ALL" st false
  let (status, ms) ← runZ3 z3Path 2 script
  match status with
  | .unsat => return (true, ms)
  | _ => return (false, ms)

structure OracleResult where
  elapsedMs : Nat
  abstractedCount : Nat
  vars : Array VarInfo
  status : Z3Status

def solveGoalWithZ3 (relFVars : Array FVarId) (target : Expr) : MetaM OracleResult := do
  let opts ← getOptions
  let timeoutSec := carbon.bvOracle.timeout.get opts
  let z3Path ← resolveZ3Path opts
  withPeeledGoal target fun peeledVars peeledHyps concl => do
    -- Profile formula across all hypotheses + conclusion
    let mut prof : FormulaProfile := {}
    for fid in relFVars do
      let decl ← fid.getDecl
      if ← isProp decl.type then
        prof ← analyzeExpr (← instantiateMVars decl.type) {} prof
      else
        if let some sort ← classifyType (← instantiateMVars decl.type) then
          match sort with
          | .nat => prof := { prof with hasNatOrInt := true }
          | .int => prof := { prof with hasNatOrInt := true, hasSignedInt := true }
          | .bv w | .uint w => prof := { prof with maxBvWidth := max prof.maxBvWidth w }
          | .pstate => prof := { prof with hasBitwiseOp := true, allArithReducible := false }
          | _ => pure ()
    for fid in peeledVars do
      let decl ← fid.getDecl
      if let some sort ← classifyType (← instantiateMVars decl.type) then
        match sort with
        | .nat => prof := { prof with hasNatOrInt := true }
        | .int => prof := { prof with hasNatOrInt := true, hasSignedInt := true }
        | .bv w | .uint w => prof := { prof with maxBvWidth := max prof.maxBvWidth w }
        | .pstate => prof := { prof with hasBitwiseOp := true, allArithReducible := false }
        | _ => pure ()
    for h in peeledHyps do
      prof ← analyzeExpr (← instantiateMVars h) {} prof
    prof ← analyzeExpr (← instantiateMVars concl) {} prof

    let mut totalMs : Nat := 0

    -- Tier 1: Pure-Int algebraic pushdown when arithmetic-reducible and involves Nat/Int
    if prof.hasNatOrInt && prof.allArithReducible then
      let st ← encodeProblem .pureInt relFVars peeledVars peeledHyps concl
      let script := buildSmtScript "ALL" st true
      let (status, ms) ← runZ3 z3Path timeoutSec script
      totalMs := totalMs + ms
      match status with
      | .unsat | .sat _ =>
        return { elapsedMs := totalMs, abstractedCount := st.abstractedCount, vars := st.vars, status }
      | _ => pure ()

    -- Tier 3 (fast pre-check): When bitwise ops + Nat↔BV bridge coexist without Int,
    -- check if all Nat subterms are provably < 2^W (takes ~20-60ms) → pure QF_BV!
    if prof.hasBitwiseOp && prof.hasNatBvBridge && !prof.hasSignedInt then
      let wb := max 64 prof.maxBvWidth
      let (bounded, ms1) ← verifyNatBoundsForBv wb relFVars peeledVars peeledHyps concl z3Path
      totalMs := totalMs + ms1
      if bounded then
        let st ← encodeProblem (.boundedBv wb) relFVars peeledVars peeledHyps concl
        let script := buildSmtScript "QF_BV" st true
        let (status, ms2) ← runZ3 z3Path timeoutSec script
        totalMs := totalMs + ms2
        match status with
        | .unsat | .sat _ =>
          return { elapsedMs := totalMs, abstractedCount := st.abstractedCount, vars := st.vars, status }
        | _ => pure ()

    -- Tier 2: Direct BV + Int encoding (pure QF_BV when no Nat/Int, ALL otherwise)
    let st ← encodeProblem .direct relFVars peeledVars peeledHyps concl
    let logic := if prof.hasNatOrInt || st.needPow2 then "ALL" else "QF_BV"
    let script := buildSmtScript logic st true
    let (status, ms) ← runZ3 z3Path timeoutSec script
    totalMs := totalMs + ms
    return { elapsedMs := totalMs, abstractedCount := st.abstractedCount, vars := st.vars, status }

/-! ## Standalone Statement & JSON Formatting (`bv_oracle`) -/

def buildStandaloneInfo (relFVars : Array FVarId) (target : Expr) : TacticM (String × String × Array String) := do
  let fvarExprs := relFVars.map Expr.fvar
  let stmtExpr ← mkForallFVars fvarExprs target (usedOnly := false) (usedLetOnly := false)
  let stmtFmt ← withOptions (fun o => o.setBool `pp.all false) <| PrettyPrinter.ppExpr stmtExpr
  let stmtStr := stmtFmt.pretty 100
  let mut hypStrs : Array String := #[]
  for fid in relFVars do
    let decl ← fid.getDecl
    if ← isProp decl.type then
      let hFmt ← withOptions (fun o => o.setBool `pp.all false) <| PrettyPrinter.ppExpr (← instantiateMVars decl.type)
      hypStrs := hypStrs.push s!"{decl.userName} : {hFmt.pretty 100}"
  let declName? ← Term.getDeclName?
  let idStr := match declName? with
    | some n => ((Lean.privateToUserName? n).getD n).toString
    | none => s!"goal_{stmtStr.hash}"
  return (idStr, stmtStr, hypStrs)

/-! ## Tactics: `bv_smt_check` and `bv_oracle` -/

def runOracleCore (tacticName : String) (closeGoal : Bool) : TacticM Unit := do
  let goal ← getMainGoal
  goal.withContext do
    let target ← instantiateMVars (← goal.getType)
    let relFVars ← collectRelevantFVars target
    let res ← solveGoalWithZ3 relFVars target
    match res.status with
    | .unsat =>
      if closeGoal then
        let (idStr, stmtStr, hypStrs) ← buildStandaloneInfo relFVars target
        let jsonObj := Json.mkObj [
          ("id", Json.str idStr),
          ("ms", Json.num res.elapsedMs),
          ("abstracted", Json.num res.abstractedCount),
          ("stmt", Json.str stmtStr),
          ("hyps", Json.arr (hypStrs.map Json.str))
        ]
        logInfo m!"[bv_oracle] VALIDATED ({res.elapsedMs}ms) JSON:{jsonObj.compress}"
        let sorryProof ← mkSorry target (synthetic := false)
        goal.assign sorryProof
      else
        logInfo m!"[bv_smt_check] Z3: VALID ({res.elapsedMs}ms)"
    | .sat modelText =>
      let sexps := parseSExps modelText
      let model := extractModelMap sexps
      let ce := formatCounterexample res.vars model
      let note :=
        if res.abstractedCount > 0 then
          s!"\n(note: {res.abstractedCount} subterms were abstracted as uninterpreted functions; counterexample may be spurious)"
        else ""
      throwError "[{tacticName}] Z3 found a counterexample ({res.elapsedMs}ms):\n{ce}{note}"
    | .unknown reason =>
      throwError "[{tacticName}] Z3 returned {reason} ({res.elapsedMs}ms); goal was NOT validated."
    | .error msg =>
      throwError "[{tacticName}] Z3 error ({res.elapsedMs}ms): {msg}"

/-- Validate the current `BitVec` / arithmetic goal with Z3 without closing it. -/
syntax (name := bvSmtCheckTac) "bv_smt_check" : tactic

@[tactic bvSmtCheckTac]
def evalBvSmtCheck : Tactic := fun _ =>
  runOracleCore "bv_smt_check" false

/-- Validate the current `BitVec` / arithmetic goal with Z3, log a JSON extraction marker,
    and close the goal with `sorryAx` (development-only, zero TCB). -/
syntax (name := bvOracleTac) "bv_oracle" : tactic

@[tactic bvOracleTac]
def evalBvOracle : Tactic := fun _ =>
  runOracleCore "bv_oracle" true

end Carbon.SmtOracle

end
