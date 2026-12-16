/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import ProofLib.Fulminate.IR

/-!
# Clean-Slate Pure Expression, ADT, & Clause Compiler (`ProofLib.Fulminate.Pure`)

- **Layer / Role**: Untrusted dynamic invariant compiler (`ProofLib.Fulminate`, `0` TCB LOC).
- **Purpose**: Lowers pure Lean definitions (`Proofs/Pure/` functions, ADTs, bitvector/integer/list
  expressions, and `Prop`-valued invariants) into deterministic Rust targeting `fulminate_rt::ops`
  and `fulminate_rt::ClauseSink`:
  - Total `Nat` / `BitVec` arithmetic (`saturating_sub`, `ops::nat_div`, `ops::bv_shl_*`, etc.).
  - `MachineRegs` / `PState` / `LinkPlacement` projections (`pl.atomAddr` → `pl.sym("...")?`).
  - Named clause splitting for `∧`-conjunctions and `structure : Prop` invariants.
  - Linear slack folding (`∃ extra : Nat, lhs + extra ≤ max` → `lhs <= max`).
-/

public meta section

set_option autoImplicit false

namespace Carbon.Fulminate

open Lean Meta

/-! ## 1. `LinkPlacement` & `MachineRegs` Helpers -/

/-- Resolve the ELF symbol name for a `CodeAtom` or `ObjDataAtom` expression (`atom.id` or `atom`).
    Reads `debugName` from the atom definition when available, otherwise strips any trailing `Atom`
    suffix from the declaration's short name. -/
partial def resolveAtomSymbol (e : Expr) : MetaM (Option String) := do
  -- Strip `.id` projection (`CodeAtom.id` / `ObjDataAtom.id` / `Expr.proj _ 0`).
  let inner :=
    match e with
    | .proj _ 0 base => base
    | _ =>
      match e.getAppFn, e.getAppArgs with
      | .const `Carbon.ObjLink.CodeAtom.id _, #[base] => base
      | .const `Carbon.ObjLink.ObjDataAtom.id _, #[base] => base
      | _, _ => e
  -- Check if `inner` reduces to `AtomId.mk unit idx` or a `CodeAtom` / `ObjDataAtom` const.
  if let .const cName _ := inner.getAppFn then
    let env ← getEnv
    if let some (.defnInfo dval) := env.find? cName then
      -- Inspect `debugName` field (field index 1 of `CodeAtom` / `ObjDataAtom`).
      let body := dval.value
      match body.getAppFn, body.getAppArgs with
      | .const `Carbon.ObjLink.CodeAtom.mk _, args =>
        if h : 1 < args.size then
          if let some s ← evalStringConst? args[1] then
            if !s.isEmpty then return some s
      | .const `Carbon.ObjLink.ObjDataAtom.mk _, args =>
        if h : 1 < args.size then
          if let some s ← evalStringConst? args[1] then
            if !s.isEmpty then return some s
      | _, _ => pure ()
    -- Fallback: strip trailing `Atom` from short declaration name.
    let short := cName.getString!
    let stripped :=
      if short.endsWith "Atom" && short.length > 4 then
        (short.dropEnd 4).toString
      else
        short
    if !stripped.isEmpty then
      return some stripped
  -- Try evaluating `AtomId.unit` directly if `e` is `AtomId.mk unit idx`.
  let ew ← whnf e
  match ew.getAppFn, ew.getAppArgs with
  | .const `Carbon.ObjLink.AtomId.mk _, #[unitExpr, _] =>
    if let some u ← evalStringConst? unitExpr then
      if !u.isEmpty then return some u
  | _, _ => pure ()
  return none

/-- Map a `Carbon.MachineRegs` field name (`x0`..`x30`, `sp`, `pstate`, `fpsr`, `simd`) to its
    `fulminate_rt::GuestState` Rust expression. -/
def lowerMachineRegsField (rbRust : String) (field : String) : Option String :=
  if field == "sp" then some s!"{rbRust}.sp"
  else if field == "pstate" then some s!"{rbRust}.pstate"
  else if field == "fpsr" then some s!"{rbRust}.fpsr"
  else if field == "simd" then some s!"{rbRust}.vregs"
  else if field.startsWith "x" then
    let numStr := (field.drop 1).toString
    match numStr.toNat? with
    | some idx => if idx < 31 then some s!"{rbRust}.reg64({idx})" else none
    | none => none
  else
    none

/-- Return the bit width of a `BitVec w` Lean type, if it is one. -/
def bitVecWidth? (ty : Expr) : MetaM (Option Nat) := do
  let ty ← whnf ty
  match ty.getAppFn, ty.getAppArgs with
  | .const ``BitVec _, #[wExpr] => evalNatConst? wExpr
  | _, _ => return none

/-- Map a bit width to the `fulminate_rt::ops` suffix (`8`, `16`, `32`, `64`, `128`). -/
def bvOpSuffix (w : Nat) : String :=
  if w <= 8 then "8"
  else if w <= 16 then "16"
  else if w <= 32 then "32"
  else if w <= 64 then "64"
  else "128"

/-- Map a bit width to its Rust unsigned integer type. -/
def bvRustTyName (w : Nat) : String := s!"u{bvOpSuffix w}"

/-- Look up the Rust variable name for an `FVarId`, registering a sanitized name if missing. -/
def getVarRustName (fvarId : FVarId) : CompileM String := do
  if let some n := (← get).varNames.get? fvarId then
    return n
  let ldecl ← fvarId.getDecl
  let n := safeRustIdent ldecl.userName.getString!
  modify fun st => { st with varNames := st.varNames.insert fvarId n }
  return n

/-- Register a local `FVarId` with its Rust name and `RustTy`. -/
def bindLocalVar (fvarId : FVarId) (rustName : String) (rty : RustTy) : CompileM Unit :=
  modify fun st => {
    st with
    varNames := st.varNames.insert fvarId rustName
    varTypes := st.varTypes.insert fvarId rty
  }

/-! ## 2. Linear Slack Bound Folding (`∃ extra : Nat, lhs + extra ≤ max` → `lhs <= max`) -/

/-- Strip any additive occurrence of free variable `slackVar` from `e`, returning
    `(strippedExpr, foundSlack)`. -/
partial def stripAdditiveFVar (slackVar : FVarId) (e : Expr) : Option Expr :=
  if e.isFVar && e.fvarId! == slackVar then
    some (mkNatLit 0)
  else
    match e.getAppFn, e.getAppArgs with
    | .const ``HAdd.hAdd _, #[_, _, _, _, a, b] =>
      if b.isFVar && b.fvarId! == slackVar then some a
      else if a.isFVar && a.fvarId! == slackVar then some b
      else
        match stripAdditiveFVar slackVar a with
        | some a' =>
          let args := e.getAppArgs.set! 4 a'
          some (mkAppN e.getAppFn args)
        | none =>
          match stripAdditiveFVar slackVar b with
          | some b' =>
            let args := e.getAppArgs.set! 5 b'
            some (mkAppN e.getAppFn args)
          | none => none
    | .const ``Nat.add _, #[a, b] =>
      if b.isFVar && b.fvarId! == slackVar then some a
      else if a.isFVar && a.fvarId! == slackVar then some b
      else
        match stripAdditiveFVar slackVar a with
        | some a' => some (mkApp2 e.getAppFn a' b)
        | none =>
          match stripAdditiveFVar slackVar b with
          | some b' => some (mkApp2 e.getAppFn a b')
          | none => none
    | _, _ => none

/-- Try folding `slackVars` (existentially quantified `Nat` slack variables) out of a `≤`
    inequality `lhs ≤ rhs` whenever every `v ∈ slackVars` appears only additively in `lhs` and not
    at all in `rhs`. Returns the folded `lhs' ≤ rhs` expression if any slack variable was removed. -/
def foldSlackInLe? (slackVars : Array FVarId) (e : Expr) : Option Expr :=
  match e.getAppFn, e.getAppArgs with
  | .const ``LE.le _, #[ty, inst, lhs, rhs] => Id.run do
    let mut curLhs := lhs
    let mut changed := false
    for sv in slackVars do
      if rhs.containsFVar sv then
        return none
      if let some stripped := stripAdditiveFVar sv curLhs then
        if !stripped.containsFVar sv then
          curLhs := stripped
          changed := true
    if changed then
      some (mkApp4 e.getAppFn ty inst curLhs rhs)
    else
      none
  | .const ``Nat.le _, #[lhs, rhs] => Id.run do
    let mut curLhs := lhs
    let mut changed := false
    for sv in slackVars do
      if rhs.containsFVar sv then
        return none
      if let some stripped := stripAdditiveFVar sv curLhs then
        if !stripped.containsFVar sv then
          curLhs := stripped
          changed := true
    if changed then
      some (mkApp2 e.getAppFn curLhs rhs)
    else
      none
  | _, _ => none

/-! ## 3. Pure Expression Lowering -/

/-- Helper: clone non-Copy Rust expression when passed by value. -/
def maybeClone (exprStr : String) (ty : RustTy) : String :=
  if ty.isCopy then exprStr else s!"({exprStr}).clone()"

mutual

/-- Lower a pure Lean expression (value or `Prop`) into a Rust expression string.
    `symTabMode` controls whether `pl.atomAddr`/`pl.symAddr` yields `Result` (`?`) or `.unwrap()`. -/
partial def lowerPureExpr (e : Expr) (allowTry : Bool := false) : CompileM String := do
  let e := e.consumeMData
  match e with
  | .fvar fvarId =>
    let name ← getVarRustName fvarId
    let ty := (← get).varTypes.getD fvarId .u128
    return maybeClone name ty
  | .lit (.natVal n) => return s!"{n}u128"
  | .lit (.strVal s) => return s!"\"{escapeRustStr s}\".to_string()"
  | .letE n ty val body _ =>
    let rty ← lowerType ty
    if rty == .erased then
      let body' := body.instantiate1 val
      lowerPureExpr body' allowTry
    else
      let valStr ← lowerPureExpr val allowTry
      withLocalDeclD n ty fun fvar => do
        let vname ← freshVar (safeRustIdent n.getString!)
        bindLocalVar fvar.fvarId! vname rty
        let bodyStr ← lowerPureExpr (body.instantiate1 fvar) allowTry
        return s!"\{ let {vname}: {rty.render} = {valStr}; {bodyStr} }"
  | .proj structName idx base =>
    let baseStr ← lowerPureExpr base allowTry
    let env ← getEnv
    if structName == `Carbon.MachineRegs then
      let fields := getStructureFields env structName
      if h : idx < fields.size then
        if let some rs := lowerMachineRegsField baseStr fields[idx].getString! then
          return rs
    if structName == ``Prod then
      return s!"({baseStr}).{idx}"
    if isStructure env structName then
      let fields := getStructureFields env structName
      if h : idx < fields.size then
        let fname := safeRustIdent fields[idx].getString!
        let fty ← inferType e
        let rty ← lowerType fty
        return maybeClone s!"({baseStr}).{fname}" rty
    return s!"({baseStr}).f{idx}"
  | .lam _ _ _ _ =>
    -- Lambdas appear as higher-order arguments to `List.map`/`filter`/`all`/`any`/`foldl` and are
    -- lowered directly by those combinators; a standalone lambda lowers via `TotalFn`.
    lambdaTelescope e fun xs body => do
      let mut paramStrs : Array String := #[]
      for x in xs do
        let xty ← inferType x
        let rty ← lowerType xty
        let vname ← freshVar (safeRustIdent (← x.fvarId!.getDecl).userName.getString!)
        bindLocalVar x.fvarId! vname rty
        if rty != .erased then
          paramStrs := paramStrs.push s!"{vname}: {rty.render}"
      let bodyStr ← lowerPureExpr body allowTry
      return s!"|{String.intercalate ", " paramStrs.toList}| {bodyStr}"
  | .forallE n dom body _ =>
    if ← isProp e then
      lowerPropExpr e allowTry
    else
      return "()"
  | _ =>
    if ← isProp e then
      lowerPropExpr e allowTry
    else
      lowerPureApp e allowTry

/-- Lower an application (or constant) pure Lean expression to Rust. -/
partial def lowerPureApp (e : Expr) (allowTry : Bool) : CompileM String := do
  let fn := e.getAppFn
  let args := e.getAppArgs
  let .const cName _ := fn
    | return "() /* unsupported dynamic call */"

  -- 1. Constants & literals
  if cName == ``Bool.true then return "true"
  if cName == ``Bool.false then return "false"
  if cName == ``Unit.unit || cName == ``PUnit.unit then return "()"
  if cName == ``Nat.zero then return "0u128"
  if cName == ``Nat.succ && args.size == 1 then
    let a ← lowerPureExpr args[0]! allowTry
    return s!"({a} + 1u128)"
  if cName == ``OfNat.ofNat && args.size >= 2 then
    let ty := args[0]!
    let nExpr := args[1]!
    if let some n ← evalNatConst? nExpr then
      if let some w ← bitVecWidth? ty then
        let mask := if w >= 128 then n else n % (1 <<< w)
        return s!"{mask}{bvRustTyName w}"
      let rty ← lowerType ty
      match rty with
      | .u8 => return s!"{n % 256}u8"
      | .u16 => return s!"{n % 65536}u16"
      | .u32 => return s!"{n % 4294967296}u32"
      | .u64 => return s!"{n}u64"
      | .i128 => return s!"{n}i128"
      | _ => return s!"{n}u128"
    let inner ← lowerPureExpr nExpr allowTry
    let rty ← lowerType ty
    return s!"({inner} as {rty.render})"

  -- 2. Symbolic `LinkPlacement` resolution (`pl.atomAddr`, `pl.symAddr`)
  if cName == `Carbon.ObjLink.LinkPlacement.atomAddr && args.size >= 2 then
    let plStr ← lowerPureExpr args[0]! allowTry
    let atomIdExpr := args[1]!
    let sym := (← resolveAtomSymbol atomIdExpr).getD "unknown_atom"
    let suffix := if allowTry then "?" else ".expect(\"missing ELF symbol\")"
    return s!"({plStr}).sym(\"{escapeRustStr sym}\"){suffix}"
  if cName == `Carbon.ObjLink.LinkPlacement.symAddr && args.size >= 2 then
    let plStr ← lowerPureExpr args[0]! allowTry
    let symExpr := args[1]!
    let suffix := if allowTry then "?" else ".expect(\"missing ELF symbol\")"
    if let some sym ← evalStringConst? symExpr then
      return s!"({plStr}).sym(\"{escapeRustStr sym}\"){suffix}"
    let symStr ← lowerPureExpr symExpr allowTry
    return s!"({plStr}).sym(&{symStr}){suffix}"

  -- 3. `Carbon.MachineRegs` field accessors (`MachineRegs.x0 rb`, `MachineRegs.sp rb`, ...)
  if cName.getPrefix == `Carbon.MachineRegs && args.size == 1 then
    if let some rs := lowerMachineRegsField (← lowerPureExpr args[0]! allowTry) cName.getString! then
      return rs

  -- 4. Conditionals (`ite`, `dite`, `cond`)
  if cName == ``ite && args.size >= 5 then
    let c ← lowerPropExpr args[1]! allowTry
    let t ← lowerPureExpr args[3]! allowTry
    let f ← lowerPureExpr args[4]! allowTry
    return s!"(if {c} \{ {t} } else \{ {f} })"
  if cName == ``dite && args.size >= 5 then
    let c ← lowerPropExpr args[1]! allowTry
    let tBody := match args[3]! with | .lam _ _ b _ => b.instantiate1 (mkConst ``True.intro) | x => x
    let fBody := match args[4]! with | .lam _ _ b _ => b.instantiate1 (mkConst ``True.intro) | x => x
    let t ← lowerPureExpr tBody allowTry
    let f ← lowerPureExpr fBody allowTry
    return s!"(if {c} \{ {t} } else \{ {f} })"
  if cName == ``cond && args.size >= 4 then
    let c ← lowerPureExpr args[1]! allowTry
    let t ← lowerPureExpr args[2]! allowTry
    let f ← lowerPureExpr args[3]! allowTry
    return s!"(if {c} \{ {t} } else \{ {f} })"
  if cName == ``decide && args.size >= 1 then
    return ← lowerPropExpr args[0]! allowTry

  -- 5. Boolean operators
  if cName == ``and && args.size == 2 then
    return s!"({← lowerPureExpr args[0]! allowTry} && {← lowerPureExpr args[1]! allowTry})"
  if cName == ``or && args.size == 2 then
    return s!"({← lowerPureExpr args[0]! allowTry} || {← lowerPureExpr args[1]! allowTry})"
  if cName == ``not && args.size == 1 then
    return s!"(!{← lowerPureExpr args[0]! allowTry})"
  if cName == ``BEq.beq && args.size >= 4 then
    return s!"({← lowerPureExpr args[2]! allowTry} == {← lowerPureExpr args[3]! allowTry})"
  if cName == ``bne && args.size >= 4 then
    return s!"({← lowerPureExpr args[2]! allowTry} != {← lowerPureExpr args[3]! allowTry})"

  -- 6. BitVec conversions & operations
  if cName == ``BitVec.ofNat && args.size == 2 then
    let w := (← evalNatConst? args[0]!).getD 64
    let v ← lowerPureExpr args[1]! allowTry
    return s!"(({v}) as {bvRustTyName w})"
  if cName == ``BitVec.toNat && args.size == 2 then
    let v ← lowerPureExpr args[1]! allowTry
    return s!"(({v}) as u128)"
  if (cName == ``BitVec.zeroExtend || cName == ``BitVec.setWidth || cName == ``BitVec.truncate) &&
      args.size >= 3 then
    let wDst := (← evalNatConst? args[1]!).getD 64
    let v ← lowerPureExpr args[2]! allowTry
    return s!"(({v}) as {bvRustTyName wDst})"
  if cName == ``BitVec.extractLsb' && args.size >= 4 then
    let start ← lowerPureExpr args[1]! allowTry
    let len ← lowerPureExpr args[2]! allowTry
    let v ← lowerPureExpr args[3]! allowTry
    let wOut := (← evalNatConst? args[2]!).getD 64
    return s!"(fulminate_rt::ops::bv_extract_lsb(({v}) as u128, ({start}) as u32, ({len}) as u32) as {bvRustTyName wOut})"
  if cName == ``BitVec.getLsbD && args.size >= 3 then
    let v ← lowerPureExpr args[1]! allowTry
    let idx ← lowerPureExpr args[2]! allowTry
    return s!"fulminate_rt::ops::bv_get_lsb(({v}) as u128, ({idx}) as u128)"
  if cName == ``Nat.log2 && args.size == 1 then
    return s!"fulminate_rt::ops::nat_log2({← lowerPureExpr args[0]! allowTry})"

  -- 7. Arithmetic & bitwise operators (`HAdd`, `HSub`, `HMul`, `HDiv`, `HMod`, `HPow`, shifts, masks)
  if (cName == ``HAdd.hAdd || cName == ``Nat.add) then
    let (a, b, ty) ←
      if cName == ``HAdd.hAdd && args.size >= 6 then pure (args[4]!, args[5]!, args[0]!)
      else if args.size == 2 then pure (args[0]!, args[1]!, mkConst ``Nat)
      else return "0u128"
    let sa ← lowerPureExpr a allowTry
    let sb ← lowerPureExpr b allowTry
    if (← bitVecWidth? ty).isSome then
      return s!"({sa}).wrapping_add({sb})"
    else
      return s!"({sa} + {sb})"
  if (cName == ``HSub.hSub || cName == ``Nat.sub) then
    let (a, b, ty) ←
      if cName == ``HSub.hSub && args.size >= 6 then pure (args[4]!, args[5]!, args[0]!)
      else if args.size == 2 then pure (args[0]!, args[1]!, mkConst ``Nat)
      else return "0u128"
    let sa ← lowerPureExpr a allowTry
    let sb ← lowerPureExpr b allowTry
    if (← bitVecWidth? ty).isSome then
      return s!"({sa}).wrapping_sub({sb})"
    else if (← lowerType ty) == .u128 then
      return s!"({sa}).saturating_sub({sb})"
    else
      return s!"({sa} - {sb})"
  if (cName == ``HMul.hMul || cName == ``Nat.mul) then
    let (a, b, ty) ←
      if cName == ``HMul.hMul && args.size >= 6 then pure (args[4]!, args[5]!, args[0]!)
      else if args.size == 2 then pure (args[0]!, args[1]!, mkConst ``Nat)
      else return "0u128"
    let sa ← lowerPureExpr a allowTry
    let sb ← lowerPureExpr b allowTry
    if (← bitVecWidth? ty).isSome then
      return s!"({sa}).wrapping_mul({sb})"
    else
      return s!"({sa} * {sb})"
  if (cName == ``HDiv.hDiv || cName == ``Nat.div) then
    let (a, b, ty) ←
      if cName == ``HDiv.hDiv && args.size >= 6 then pure (args[4]!, args[5]!, args[0]!)
      else if args.size == 2 then pure (args[0]!, args[1]!, mkConst ``Nat)
      else return "0u128"
    let sa ← lowerPureExpr a allowTry
    let sb ← lowerPureExpr b allowTry
    if let some w ← bitVecWidth? ty then
      return s!"fulminate_rt::ops::bv_udiv_{bvOpSuffix w}({sa}, {sb})"
    else
      return s!"fulminate_rt::ops::nat_div({sa}, {sb})"
  if (cName == ``HMod.hMod || cName == ``Nat.mod) then
    let (a, b, ty) ←
      if cName == ``HMod.hMod && args.size >= 6 then pure (args[4]!, args[5]!, args[0]!)
      else if args.size == 2 then pure (args[0]!, args[1]!, mkConst ``Nat)
      else return "0u128"
    let sa ← lowerPureExpr a allowTry
    let sb ← lowerPureExpr b allowTry
    if let some w ← bitVecWidth? ty then
      return s!"fulminate_rt::ops::bv_umod_{bvOpSuffix w}({sa}, {sb})"
    else
      return s!"fulminate_rt::ops::nat_mod({sa}, {sb})"
  if cName == ``HPow.hPow && args.size >= 6 then
    let sa ← lowerPureExpr args[4]! allowTry
    let sb ← lowerPureExpr args[5]! allowTry
    return s!"fulminate_rt::ops::nat_pow({sa}, {sb})"
  if cName == ``HShiftLeft.hShiftLeft && args.size >= 6 then
    let sa ← lowerPureExpr args[4]! allowTry
    let sb ← lowerPureExpr args[5]! allowTry
    if let some w ← bitVecWidth? args[0]! then
      return s!"fulminate_rt::ops::bv_shl_{bvOpSuffix w}({sa}, ({sb}) as u128)"
    else
      return s!"fulminate_rt::ops::nat_shl({sa}, ({sb}) as u128)"
  if cName == ``HShiftRight.hShiftRight && args.size >= 6 then
    let sa ← lowerPureExpr args[4]! allowTry
    let sb ← lowerPureExpr args[5]! allowTry
    if let some w ← bitVecWidth? args[0]! then
      return s!"fulminate_rt::ops::bv_shr_{bvOpSuffix w}({sa}, ({sb}) as u128)"
    else
      return s!"fulminate_rt::ops::nat_shr({sa}, ({sb}) as u128)"
  if cName == ``HAnd.hAnd && args.size >= 6 then
    return s!"({← lowerPureExpr args[4]! allowTry} & {← lowerPureExpr args[5]! allowTry})"
  if cName == ``HOr.hOr && args.size >= 6 then
    return s!"({← lowerPureExpr args[4]! allowTry} | {← lowerPureExpr args[5]! allowTry})"
  if cName == ``HXor.hXor && args.size >= 6 then
    return s!"({← lowerPureExpr args[4]! allowTry} ^ {← lowerPureExpr args[5]! allowTry})"
  if cName == ``Complement.complement && args.size >= 3 then
    return s!"(!({← lowerPureExpr args[2]! allowTry}))"
  if cName == ``Min.min && args.size >= 4 then
    return s!"std::cmp::min({← lowerPureExpr args[2]! allowTry}, {← lowerPureExpr args[3]! allowTry})"
  if cName == ``Max.max && args.size >= 4 then
    return s!"std::cmp::max({← lowerPureExpr args[2]! allowTry}, {← lowerPureExpr args[3]! allowTry})"

  -- 8. `Option`, `Prod`, `List`
  if cName == ``Option.none then return "None"
  if cName == ``Option.some && args.size >= 2 then
    return s!"Some({← lowerPureExpr args[1]! allowTry})"
  if cName == ``Option.isSome && args.size >= 2 then
    return s!"({← lowerPureExpr args[1]! allowTry}).is_some()"
  if cName == ``Option.isNone && args.size >= 2 then
    return s!"({← lowerPureExpr args[1]! allowTry}).is_none()"
  if cName == ``Option.getD && args.size >= 3 then
    return s!"({← lowerPureExpr args[1]! allowTry}).unwrap_or({← lowerPureExpr args[2]! allowTry})"
  if cName == ``Prod.mk && args.size >= 4 then
    return s!"({← lowerPureExpr args[2]! allowTry}, {← lowerPureExpr args[3]! allowTry})"
  if cName == ``Prod.fst && args.size >= 3 then
    return s!"({← lowerPureExpr args[2]! allowTry}).0"
  if cName == ``Prod.snd && args.size >= 3 then
    return s!"({← lowerPureExpr args[2]! allowTry}).1"
  if cName == ``List.nil then return "Vec::new()"
  if cName == ``List.cons && args.size >= 3 then
    -- Collect literal list `[a, b, ...]` when possible.
    let mut elems : Array Expr := #[]
    let mut cur := e
    while cur.getAppFn.isConstOf ``List.cons && cur.getAppArgs.size >= 3 do
      elems := elems.push cur.getAppArgs[1]!
      cur := cur.getAppArgs[2]!
    if cur.getAppFn.isConstOf ``List.nil then
      let rendered ← elems.mapM (lowerPureExpr · allowTry)
      return s!"vec![{String.intercalate ", " rendered.toList}]"
    let hd ← lowerPureExpr args[1]! allowTry
    let tl ← lowerPureExpr args[2]! allowTry
    return s!"\{ let mut __v = vec![{hd}]; __v.extend({tl}); __v }"
  if cName == ``List.length && args.size >= 2 then
    return s!"(({← lowerPureExpr args[1]! allowTry}).len() as u128)"
  if cName == ``List.isEmpty && args.size >= 2 then
    return s!"({← lowerPureExpr args[1]! allowTry}).is_empty()"
  if cName == ``List.sum && args.size >= 4 then
    let xs ← lowerPureExpr args[3]! allowTry
    return s!"({xs}).iter().copied().sum::<u128>()"
  if cName == ``List.map && args.size >= 4 then
    let f ← lowerPureExpr args[2]! allowTry
    let xs ← lowerPureExpr args[3]! allowTry
    return s!"({xs}).into_iter().map({f}).collect::<Vec<_>>()"
  if cName == ``List.filter && args.size >= 3 then
    let p ← lowerPureExpr args[1]! allowTry
    let xs ← lowerPureExpr args[2]! allowTry
    return s!"({xs}).into_iter().filter(|__x| ({p})(__x.clone())).collect::<Vec<_>>()"
  if cName == ``List.all && args.size >= 3 then
    let xs ← lowerPureExpr args[1]! allowTry
    let p ← lowerPureExpr args[2]! allowTry
    return s!"({xs}).into_iter().all({p})"
  if cName == ``List.any && args.size >= 3 then
    let xs ← lowerPureExpr args[1]! allowTry
    let p ← lowerPureExpr args[2]! allowTry
    return s!"({xs}).into_iter().any({p})"
  if cName == ``List.take && args.size >= 3 then
    let n ← lowerPureExpr args[1]! allowTry
    let xs ← lowerPureExpr args[2]! allowTry
    return s!"({xs}).into_iter().take(({n}) as usize).collect::<Vec<_>>()"
  if cName == ``List.drop && args.size >= 3 then
    let n ← lowerPureExpr args[1]! allowTry
    let xs ← lowerPureExpr args[2]! allowTry
    return s!"({xs}).into_iter().skip(({n}) as usize).collect::<Vec<_>>()"
  if (cName == ``List.append || cName == ``HAppend.hAppend) && args.size >= 2 then
    let aIdx := if cName == ``HAppend.hAppend then 4 else 1
    let bIdx := if cName == ``HAppend.hAppend then 5 else 2
    if bIdx < args.size then
      let sa ← lowerPureExpr args[aIdx]! allowTry
      let sb ← lowerPureExpr args[bIdx]! allowTry
      return s!"\{ let mut __v = {sa}; __v.extend({sb}); __v }"
  if cName == ``List.range && args.size == 1 then
    let n ← lowerPureExpr args[0]! allowTry
    return s!"(0u128..({n})).collect::<Vec<u128>>()"
  if cName == ``List.replicate && args.size >= 3 then
    let n ← lowerPureExpr args[1]! allowTry
    let v ← lowerPureExpr args[2]! allowTry
    return s!"vec![{v}; ({n}) as usize]"
  if cName == ``List.zipIdx && args.size >= 2 then
    let xs ← lowerPureExpr args[1]! allowTry
    return s!"({xs}).into_iter().enumerate().map(|(__i, __x)| (__x, __i as u128)).collect::<Vec<_>>()"

  -- 9. Structure constructors, inductive constructors, and projection functions
  let env ← getEnv
  if let some (.ctorInfo ctorVal) := env.find? cName then
    let indName := ctorVal.induct
    if let some (.inductInfo indVal) := env.find? indName then
      ensureInductiveEmitted indName indVal
      let fieldArgs := args[ctorVal.numParams:]
      if isStructure env indName then
        let fieldNames := getStructureFields env indName
        let mut pairs : Array String := #[]
        for i in [:fieldArgs.size] do
          let arg := fieldArgs[i]!
          let argTy ← inferType arg
          if ← isProp argTy then continue
          let rty ← lowerType argTy
          if rty == .erased then continue
          let fname := if h : i < fieldNames.size then safeRustIdent fieldNames[i].getString! else s!"f{i}"
          pairs := pairs.push s!"{fname}: {← lowerPureExpr arg allowTry}"
        return s!"{toRustTypeName indName} \{ {String.intercalate ", " pairs.toList} }"
      else
        let vName := toRustTypeName cName
        let mut pairs : Array String := #[]
        for i in [:fieldArgs.size] do
          let arg := fieldArgs[i]!
          let argTy ← inferType arg
          if ← isProp argTy then continue
          let rty ← lowerType argTy
          if rty == .erased then continue
          pairs := pairs.push s!"f{i}: {← lowerPureExpr arg allowTry}"
        if pairs.isEmpty then
          return s!"{toRustTypeName indName}::{vName}"
        else
          return s!"{toRustTypeName indName}::{vName} \{ {String.intercalate ", " pairs.toList} }"

  -- Named structure projection function (`StructName.fieldName x`)
  if let some projInfo := env.getProjectionFnInfo? cName then
    if projInfo.numParams < args.size then
      let base := args[projInfo.numParams]!
      let baseStr ← lowerPureExpr base allowTry
      let structName := cName.getPrefix
      if structName == `Carbon.MachineRegs then
        if let some rs := lowerMachineRegsField baseStr cName.getString! then
          return rs
      let fname := safeRustIdent cName.getString!
      let fty ← inferType e
      let rty ← lowerType fty
      return maybeClone s!"({baseStr}).{fname}" rty

  -- 10. `@[fulminate_extern]` override or user pure `def` call
  if let some extName := lookupFulminateExtern env cName then
    let mut argStrs : Array String := #[]
    for a in args do
      let aty ← inferType a
      let rty ← lowerType aty
      if rty != .erased then
        argStrs := argStrs.push (← lowerPureExpr a allowTry)
    return s!"{extName}({String.intercalate ", " argStrs.toList})"

  if let some (.defnInfo _) := env.find? cName then
    let rustFnName ← compilePureDecl cName
    let mut argStrs : Array String := #[]
    for a in args do
      let aty ← inferType a
      let rty ← lowerType aty
      if rty != .erased then
        argStrs := argStrs.push (← lowerPureExpr a allowTry)
    return s!"{rustFnName}({String.intercalate ", " argStrs.toList})"

  return s!"/* unhandled pure const `{cName}` */ Default::default()"

/-- Lower a `Prop` expression into a Rust `bool` expression. -/
partial def lowerPropExpr (e : Expr) (allowTry : Bool := false) : CompileM String := do
  let e := e.consumeMData
  match e with
  | .forallE n dom body _ =>
    -- Implication `P → Q` when `body` does not depend on `n` and `dom : Prop`.
    if (← isProp dom) && !body.hasLooseBVars then
      let p ← lowerPropExpr dom allowTry
      let q ← lowerPropExpr body allowTry
      return s!"(!({p}) || ({q}))"
    -- Bounded universal `∀ x, x ∈ xs → P x` or `∀ i, i < n → P i`.
    withLocalDeclD n dom fun fvar => do
      let bodyInst := body.instantiate1 fvar
      if let .forallE _ cond rest _ := bodyInst then
        if !rest.hasLooseBVars then
          -- `x ∈ xs → P x`
          match cond.getAppFn, cond.getAppArgs with
          | .const ``Membership.mem _, #[_, _, _, xs, x] =>
            if x == fvar then
              let xsStr ← lowerPureExpr xs allowTry
              let vname ← freshVar (safeRustIdent n.getString!)
              bindLocalVar fvar.fvarId! vname (← lowerType dom)
              let pStr ← lowerPropExpr rest allowTry
              return s!"({xsStr}).iter().cloned().all(|{vname}| {pStr})"
          | .const ``LT.lt _, #[_, _, x, hi] | .const ``Nat.lt _, #[x, hi] =>
            if x == fvar && !hi.containsFVar fvar.fvarId! then
              let hiStr ← lowerPureExpr hi allowTry
              let vname ← freshVar (safeRustIdent n.getString!)
              bindLocalVar fvar.fvarId! vname .u128
              let pStr ← lowerPropExpr rest allowTry
              return s!"(0u128..({hiStr})).all(|{vname}| {pStr})"
          | _, _ => pure ()
      return "true /* unbounded forall erased */"
  | _ =>
    let fn := e.getAppFn
    let args := e.getAppArgs
    match fn with
    | .const ``True _ => return "true"
    | .const ``False _ => return "false"
    | .const ``Not _ =>
      if args.size == 1 then return s!"(!({← lowerPropExpr args[0]! allowTry}))"
      return "false"
    | .const ``And _ =>
      if args.size == 2 then
        return s!"(({← lowerPropExpr args[0]! allowTry}) && ({← lowerPropExpr args[1]! allowTry}))"
      return "true"
    | .const ``Or _ =>
      if args.size == 2 then
        return s!"(({← lowerPropExpr args[0]! allowTry}) || ({← lowerPropExpr args[1]! allowTry}))"
      return "false"
    | .const ``Iff _ =>
      if args.size == 2 then
        return s!"(({← lowerPropExpr args[0]! allowTry}) == ({← lowerPropExpr args[1]! allowTry}))"
      return "true"
    | .const ``Eq _ =>
      if args.size >= 3 then
        let lhs ← lowerPureExpr args[1]! allowTry
        let rhs ← lowerPureExpr args[2]! allowTry
        return s!"({lhs} == {rhs})"
      return "true"
    | .const ``Ne _ =>
      if args.size >= 3 then
        let lhs ← lowerPureExpr args[1]! allowTry
        let rhs ← lowerPureExpr args[2]! allowTry
        return s!"({lhs} != {rhs})"
      return "true"
    | .const ``LE.le _ =>
      if args.size >= 4 then
        return s!"({← lowerPureExpr args[2]! allowTry} <= {← lowerPureExpr args[3]! allowTry})"
      return "true"
    | .const ``Nat.le _ =>
      if args.size == 2 then
        return s!"({← lowerPureExpr args[0]! allowTry} <= {← lowerPureExpr args[1]! allowTry})"
      return "true"
    | .const ``LT.lt _ =>
      if args.size >= 4 then
        return s!"({← lowerPureExpr args[2]! allowTry} < {← lowerPureExpr args[3]! allowTry})"
      return "true"
    | .const ``Nat.lt _ =>
      if args.size == 2 then
        return s!"({← lowerPureExpr args[0]! allowTry} < {← lowerPureExpr args[1]! allowTry})"
      return "true"
    | .const ``GE.ge _ =>
      if args.size >= 4 then
        return s!"({← lowerPureExpr args[2]! allowTry} >= {← lowerPureExpr args[3]! allowTry})"
      return "true"
    | .const ``GT.gt _ =>
      if args.size >= 4 then
        return s!"({← lowerPureExpr args[2]! allowTry} > {← lowerPureExpr args[3]! allowTry})"
      return "true"
    | .const ``Membership.mem _ =>
      if args.size >= 5 then
        let xs ← lowerPureExpr args[3]! allowTry
        let x ← lowerPureExpr args[4]! allowTry
        return s!"({xs}).contains(&{x})"
      return "true"
    | .const ``List.Nodup _ =>
      if args.size >= 2 then
        return s!"fulminate_rt::ops::list_nodup(&({← lowerPureExpr args[1]! allowTry}))"
      return "true"
    | .const ``Exists _ =>
      if args.size >= 2 then
        if let .lam n dom body _ := args[1]! then
          return ← withLocalDeclD n dom fun fvar => do
            let bodyInst := body.instantiate1 fvar
            -- Linear slack folding: `∃ extra : Nat, ... + extra ≤ MAX` → `... ≤ MAX`.
            if let some folded := foldSlackInLe? #[fvar.fvarId!] bodyInst then
              return ← lowerPropExpr folded allowTry
            -- Bounded existential `∃ x, x ∈ xs ∧ P x` or `∃ i, i < n ∧ P i`.
            if bodyInst.getAppFn.isConstOf ``And && bodyInst.getAppArgs.size == 2 then
              let c0 := bodyInst.getAppArgs[0]!
              let c1 := bodyInst.getAppArgs[1]!
              match c0.getAppFn, c0.getAppArgs with
              | .const ``Membership.mem _, #[_, _, _, xs, x] =>
                if x == fvar then
                  let xsStr ← lowerPureExpr xs allowTry
                  let vname ← freshVar (safeRustIdent n.getString!)
                  bindLocalVar fvar.fvarId! vname (← lowerType dom)
                  return s!"({xsStr}).iter().cloned().any(|{vname}| {← lowerPropExpr c1 allowTry})"
              | .const ``LT.lt _, #[_, _, x, hi] | .const ``Nat.lt _, #[x, hi] =>
                if x == fvar && !hi.containsFVar fvar.fvarId! then
                  let hiStr ← lowerPureExpr hi allowTry
                  let vname ← freshVar (safeRustIdent n.getString!)
                  bindLocalVar fvar.fvarId! vname .u128
                  return s!"(0u128..({hiStr})).any(|{vname}| {← lowerPropExpr c1 allowTry})"
              | _, _ => pure ()
            return "true /* unbounded exists erased */"
      return "true /* unbounded exists erased */"
    | .const cName _ =>
      let env ← getEnv
      if let some extName := lookupFulminateExtern env cName then
        let mut argStrs : Array String := #[]
        for a in args do
          let aty ← inferType a
          let rty ← lowerType aty
          if rty != .erased then
            argStrs := argStrs.push (← lowerPureExpr a allowTry)
        return s!"{extName}({String.intercalate ", " argStrs.toList})"
      if let some (.defnInfo _) := env.find? cName then
        let rustFnName ← compilePureDecl cName
        let mut argStrs : Array String := #[]
        for a in args do
          let aty ← inferType a
          let rty ← lowerType aty
          if rty != .erased then
            argStrs := argStrs.push (← lowerPureExpr a allowTry)
        return s!"{rustFnName}({String.intercalate ", " argStrs.toList})"
      return "true"
    | _ => return "true"

/-- Flatten top-level `And` (`∧`) conjuncts into named `(clauseName, expr)` pairs. -/
partial def splitPropConjuncts (e : Expr) : Array Expr :=
  let e := e.consumeMData
  if e.getAppFn.isConstOf ``And && e.getAppArgs.size == 2 then
    splitPropConjuncts e.getAppArgs[0]! ++ splitPropConjuncts e.getAppArgs[1]!
  else
    #[e]

/-- Compile a pure Lean `def` (either data-valued or `Prop`-valued invariant) into `CompileState`,
    returning its generated Rust function name (`pure_<snake>`). For `Prop`-valued definitions,
    also emits `check_clauses_<snake>(..., sink: &mut dyn fulminate_rt::ClauseSink) -> bool` with
    individual named clauses for every top-level conjunct. -/
partial def compilePureDecl (declName : Name) : CompileM String := do
  let env ← getEnv
  if let some extName := lookupFulminateExtern env declName then
    return extName
  let fnName := s!"pure_{declShortSnake declName}"
  if (← get).emittedPure.contains declName then
    return fnName
  modify fun st => { st with emittedPure := st.emittedPure.insert declName }

  let some (.defnInfo dval) := env.find? declName
    | throwError "Fulminate: `{declName}` is not a Lean definition"

  let (params, retTy, isPropRet, bodyVal) ← lambdaTelescope dval.value fun xs body => do
    let mut rParams : Array RustParam := #[]
    let mut argNames : Array String := #[]
    for x in xs do
      let xty ← inferType x
      let rty ← lowerType xty
      let ldecl ← x.fvarId!.getDecl
      let pname := safeRustIdent ldecl.userName.getString!
      bindLocalVar x.fvarId! pname rty
      if rty != .erased then
        rParams := rParams.push { name := pname, ty := rty.render }
        argNames := argNames.push pname
    let propRet ← isProp body
    let bty ← inferType body
    let retRustTy ← if propRet then pure .bool else lowerType bty
    if propRet then
      let clauses := splitPropConjuncts body
      let clauseFnName := s!"check_clauses_{declShortSnake declName}"
      let mut bodyLines : Array String := #["let mut __all_ok = true;"]
      let baseName := declShortSnake declName
      for i in [:clauses.size] do
        let cExpr := clauses[i]!
        let cBool ← lowerPropExpr cExpr false
        let cLabel := s!"{baseName}::clause_{i}"
        bodyLines := bodyLines.push s!"let __c_{i} = {cBool};"
        bodyLines := bodyLines.push
          s!"sink.record(\"{cLabel}\", __c_{i}, &|| format!(\"clause {cLabel} failed\"));"
        bodyLines := bodyLines.push s!"__all_ok &= __c_{i};"
      bodyLines := bodyLines.push "__all_ok"
      let clauseParams := rParams.push { name := "sink", ty := "&mut dyn fulminate_rt::ClauseSink" }
      let clauseFn : RustFn := {
        name := clauseFnName
        doc := some s!"Clause-splitting invariant checker compiled from `{declName}`."
        params := clauseParams
        retTy := "bool"
        bodyLines
      }
      let callArgs := String.intercalate ", " (argNames.toList ++ ["&mut __ledger"])
      let wrapperFn : RustFn := {
        name := fnName
        doc := some s!"Boolean invariant wrapper compiled from `{declName}`."
        params := rParams
        retTy := "bool"
        bodyLines := #[
          "let mut __ledger = fulminate_rt::ClauseLedger::new();",
          s!"{clauseFnName}({callArgs})"
        ]
      }
      modify fun st =>
        { st with
          rustMod := { st.rustMod with
            pureFns := st.rustMod.pureFns.push clauseFn |>.push wrapperFn } }
      return (rParams, retRustTy, true, "")
    else
      let bStr ← lowerPureExpr body false
      let pureFn : RustFn := {
        name := fnName
        doc := some s!"Pure helper compiled from `{declName}`."
        params := rParams
        retTy := retRustTy.render
        bodyLines := #[bStr]
      }
      modify fun st =>
        { st with
          rustMod := { st.rustMod with pureFns := st.rustMod.pureFns.push pureFn } }
      return (rParams, retRustTy, false, bStr)
  let _ := (params, retTy, isPropRet, bodyVal)
  return fnName

end

end Carbon.Fulminate
