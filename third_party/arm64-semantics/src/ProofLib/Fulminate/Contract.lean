/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import ProofLib.Fulminate.Sep

/-!
# Curried `Carbon.AbiSpec` Contract & `@[fulminate_loop]` Cutpoint Compiler (`ProofLib.Fulminate.Contract`)

- **Layer / Role**: Untrusted dynamic contract compiler (`ProofLib.Fulminate`, `0` TCB LOC).
- **Purpose**: Compiles curried `Carbon.AbiSpec` declarations directly into
  `fulminate_rt::SubroutineContract` harnesses and `UC_HOOK_MEM_WRITE` `stackNeed` guard builders,
  and lowers `@[fulminate_loop "sym" byteOff]` mid-function loop invariants into
  `fulminate_rt::CutpointAnchor` + checker functions (zero legacy `PlacedWitness` wrappers).
-/

public meta section

set_option autoImplicit false

namespace Carbon.Fulminate

open Lean Meta

/-! ## 1. `AbiSpec` Decomposition -/

/-- Decomposed fields of a `Carbon.AbiSpec` expression. -/
structure AbiSpecParts where
  stackNeed : Expr
  pre : Expr
  post : Expr
  deriving Inhabited

/-- Extract `(stackNeed, pre, post)` from an expression of type `Carbon.AbiSpec`, handling
    `AbiSpec.mk`, `AbiSpec.withPersCtx`, `AbiSpec.frame`, `AbiSpec.withOptVeneerCtx`, and 1-step
    unfolding of `AbiSpec`-returning wrappers. -/
partial def extractAbiSpecParts (e : Expr) (depth : Nat := 0) : MetaM AbiSpecParts := do
  if depth > 16 then
    throwError "Fulminate: recursion limit while decomposing `Carbon.AbiSpec` expression `{e}`"
  let e := e.consumeMData
  let fn := e.getAppFn
  let args := e.getAppArgs
  match fn with
  | .const `Carbon.AbiSpec.mk _ =>
    if args.size == 3 then
      return { stackNeed := args[0]!, pre := args[1]!, post := args[2]! }
  | .const `Carbon.AbiSpec.withPersCtx _ =>
    if args.size == 2 then
      let calleeCtx := args[0]!
      let inner ← extractAbiSpecParts args[1]! (depth + 1)
      let pre' := mkLambda `rb .default (mkConst `Carbon.MachineRegs)
        (mkApp2 (mkConst `Carbon.sepConj) calleeCtx (Expr.headBeta (mkApp inner.pre (.bvar 0))))
      return { inner with pre := pre' }
  | .const `Carbon.AbiSpec.frame _ =>
    if args.size == 2 then
      let frameP := args[0]!
      let inner ← extractAbiSpecParts args[1]! (depth + 1)
      let pre' := mkLambda `rb .default (mkConst `Carbon.MachineRegs)
        (mkApp2 (mkConst `Carbon.sepConj) (Expr.headBeta (mkApp inner.pre (.bvar 0))) frameP)
      let post' := mkLambda `rb .default (mkConst `Carbon.MachineRegs)
        (mkLambda `rb' .default (mkConst `Carbon.MachineRegs)
          (mkApp2 (mkConst `Carbon.sepConj)
            (Expr.headBeta (mkApp2 inner.post (.bvar 1) (.bvar 0))) frameP))
      return { inner with pre := pre', post := post' }
  | .const cName _ =>
    let env ← getEnv
    if let some (.defnInfo dval) := env.find? cName then
      let body := dval.value.instantiateLevelParams dval.levelParams fn.constLevels!
      return ← extractAbiSpecParts (Expr.headBeta (mkAppN body args)) (depth + 1)
  | _ => pure ()
  -- Fallback: apply projections `AbiSpec.stackNeed`, `AbiSpec.pre`, `AbiSpec.post` via `whnf`.
  let ew ← whnf e
  if ew.getAppFn.isConstOf `Carbon.AbiSpec.mk && ew.getAppArgs.size == 3 then
    return {
      stackNeed := ew.getAppArgs[0]!
      pre := ew.getAppArgs[1]!
      post := ew.getAppArgs[2]!
    }
  throwError "Fulminate: expected `Carbon.AbiSpec.mk` (or `AbiSpec` wrapper), got `{e}`"

/-- Check whether a Lean declaration's final codomain (after peeling all `∀` binders) is
    `Carbon.AbiSpec`. -/
def isAbiSpecDecl (declName : Name) : MetaM Bool := do
  let env ← getEnv
  let some (.defnInfo dval) := env.find? declName | return false
  forallTelescopeReducing dval.type fun _ retTy => do
    if retTy.getAppFn.isConstOf `Carbon.AbiSpec then return true
    let rw ← whnf retTy
    return rw.getAppFn.isConstOf `Carbon.AbiSpec

/-- Check whether a Lean declaration's final codomain is `Carbon.SepProp`. -/
def isSepPropDecl (declName : Name) : MetaM Bool := do
  let env ← getEnv
  let some (.defnInfo dval) := env.find? declName | return false
  forallTelescopeReducing dval.type fun _ retTy => do
    if retTy.getAppFn.isConstOf `Carbon.SepProp then return true
    let rw ← whnf retTy
    return rw.getAppFn.isConstOf `Carbon.SepProp

/-! ## 2. Curried `AbiSpec` Contract Compiler -/

/-- Compile a curried `Carbon.AbiSpec` declaration into:
    - `<Name>Args` struct (carrying non-erased ghost/input parameters),
    - `stack_need_<name>(&<Name>Args) -> u64`,
    - `check_pre_<name>(ctx, s0, pl, args) -> Result<(), String>`,
    - `check_post_<name>(ctx, s0, s1, pl, args) -> Result<(), String>`,
    - `contract_<name>(pl, args) -> fulminate_rt::SubroutineContract<()>`,
    - `arm_stack_guard_<name>(uc, entry_sp, guard_window)` (`UC_HOOK_MEM_WRITE` guard below
      `entry_sp - stack_need`). -/
def compileAbiSpecDecl (declName : Name) : CompileM String := do
  let base := declShortSnake declName
  let contractFnName := s!"contract_{base}"
  if (← get).emittedContracts.contains declName then
    return contractFnName
  modify fun st => { st with emittedContracts := st.emittedContracts.insert declName }

  let env ← getEnv
  let some (.defnInfo dval) := env.find? declName
    | throwError "Fulminate: `{declName}` is not a Lean definition"

  lambdaTelescope dval.value fun xs body => do
    let argsStructName := s!"{toRustTypeName declName}Args"
    let mut argFields : Array RustField := #[]
    let mut symTabVar : Option String := none
    let mut hasDfracParam := false

    for x in xs do
      let xty ← inferType x
      let ldecl ← x.fvarId!.getDecl
      let pname := safeRustIdent ldecl.userName.getString!
      if isGNameType xty then
        continue
      if ← isDfracType xty then
        hasDfracParam := true
        modify fun st => { st with symbolicDfracs := st.symbolicDfracs.insert x.fvarId! }
        continue
      if ← isErasedType xty then
        continue
      if ← isLinkPlacementType xty then
        bindLocalVar x.fvarId! "pl" (.ref .elfSymTab)
        symTabVar := some "pl"
        continue
      let rty ← lowerType xty
      if rty != .erased then
        argFields := argFields.push { name := pname, ty := rty }
        bindLocalVar x.fvarId! s!"args.{pname}" rty

    -- Emit `<Name>Args` struct.
    modify fun st =>
      { st with
        rustMod := { st.rustMod with
          structs := st.rustMod.structs.push {
            name := argsStructName
            doc := some s!"Curried contract arguments lowered from `{declName}`."
            fields := argFields
          } } }

    let parts ← extractAbiSpecParts body

    -- Compile `stackNeed : Nat` → `u64`.
    let stackNeedExprStr ←
      match ← evalNatConst? parts.stackNeed with
      | some n => pure s!"{n}u64"
      | none =>
        let s ← lowerPureExpr parts.stackNeed false
        pure s!"({s}) as u64"
    let stackNeedFnName := s!"stack_need_{base}"
    let stackNeedFn : RustFn := {
      name := stackNeedFnName
      doc := some s!"Stack frame watermark (`AbiSpec.stackNeed`) for `{declName}`."
      params := #[{ name := "args", ty := s!"&{argsStructName}" }]
      retTy := "u64"
      bodyLines := #[stackNeedExprStr]
    }

    -- Compile `pre : MachineRegs → SepProp` with `s0: &GuestState`.
    let preStmts ← withLocalDeclD `rb (mkConst `Carbon.MachineRegs) fun rbFVar => do
      bindLocalVar rbFVar.fvarId! "s0" (.ref .guestState)
      let preBody := Expr.headBeta (mkApp parts.pre rbFVar)
      let sctx : SepLowerCtx := {
        label := s!"{base}::pre"
        stateVar := some "s0"
        symTabVar := symTabVar.orElse (fun _ => some "pl")
      }
      let (ss, _) ← lowerSepExpr preBody sctx 0
      return ss

    let checkPreFnName := s!"check_pre_{base}"
    let mut preLines : Array String := #[]
    if hasDfracParam then
      preLines := preLines.push "// Symbolic Dfrac parameter(s): RO spans capture RoSnapshot automatically."
    preLines := preLines ++ preStmts
    preLines := preLines.push "Ok(())"
    let checkPreFn : RustFn := {
      name := checkPreFnName
      doc := some s!"Precondition checker compiled from `{declName}`."
      params := #[
        { name := "ctx", ty := "&mut fulminate_rt::FulminateCtx<'_>" },
        { name := "s0", ty := "&fulminate_rt::GuestState" },
        { name := "pl", ty := "&fulminate_rt::ElfSymTab" },
        { name := "args", ty := s!"&{argsStructName}" }
      ]
      retTy := "Result<(), String>"
      bodyLines := preLines
    }

    -- Compile `post : MachineRegs → MachineRegs → SepProp` with `s0`, `s1: &GuestState`.
    let postStmts ←
      withLocalDeclD `rb (mkConst `Carbon.MachineRegs) fun rb0FVar =>
      withLocalDeclD `rb' (mkConst `Carbon.MachineRegs) fun rb1FVar => do
        bindLocalVar rb0FVar.fvarId! "s0" (.ref .guestState)
        bindLocalVar rb1FVar.fvarId! "s1" (.ref .guestState)
        let postBody := Expr.headBeta (mkApp2 parts.post rb0FVar rb1FVar)
        let sctx : SepLowerCtx := {
          label := s!"{base}::post"
          stateVar := some "s1"
          symTabVar := symTabVar.orElse (fun _ => some "pl")
        }
        let (ss, _) ← lowerSepExpr postBody sctx 0
        return ss

    let checkPostFnName := s!"check_post_{base}"
    let checkPostFn : RustFn := {
      name := checkPostFnName
      doc := some s!"Postcondition checker compiled from `{declName}`."
      params := #[
        { name := "ctx", ty := "&mut fulminate_rt::FulminateCtx<'_>" },
        { name := "s0", ty := "&fulminate_rt::GuestState" },
        { name := "s1", ty := "&fulminate_rt::GuestState" },
        { name := "pl", ty := "&fulminate_rt::ElfSymTab" },
        { name := "args", ty := s!"&{argsStructName}" }
      ]
      retTy := "Result<(), String>"
      bodyLines := postStmts.push "Ok(())"
    }

    -- Emit `SubroutineContract<()>` constructor wired with `.with_stack_need(...)`.
    let baseEsc := escapeRustStr base
    let contractFn : RustFn := {
      name := contractFnName
      doc := some s!"Build a `fulminate_rt::SubroutineContract` harness for `{declName}`."
      params := #[
        { name := "pl", ty := "fulminate_rt::ElfSymTab" },
        { name := "args", ty := argsStructName }
      ]
      retTy := "fulminate_rt::SubroutineContract<()>"
      bodyLines := #[
        s!"let stack_need = {stackNeedFnName}(&args);",
        "let pl_pre = pl.clone();",
        "let args_pre = args.clone();",
        "let pl_post = pl;",
        "let args_post = args;",
        "fulminate_rt::SubroutineContract::new(",
        s!"    \"{baseEsc}\",",
        "    fulminate_rt::ContractClauses {",
        s!"        aapcs_entry: \"{baseEsc}::aapcs_entry\",",
        s!"        pre_ok: \"{baseEsc}::pre_ok\",",
        s!"        abi_preserved: \"{baseEsc}::abi_preserved\",",
        s!"        stack_budget: \"{baseEsc}::stack_budget\",",
        s!"        ro_frame: \"{baseEsc}::ro_frame\",",
        s!"        write_frame: \"{baseEsc}::write_frame\",",
        s!"        post_ok: \"{baseEsc}::post_ok\",",
        "    },",
        "    move |ctx, s0| {",
        s!"        {checkPreFnName}(ctx, s0, &pl_pre, &args_pre)?;",
        "        Ok(())",
        "    },",
        "    move |ctx, _ghost, s0, s1| {",
        s!"        {checkPostFnName}(ctx, s0, s1, &pl_post, &args_post)",
        "    },",
        ").with_stack_need(stack_need)"
      ]
    }

    -- Emit `UC_HOOK_MEM_WRITE` `stackNeed` guard helper.
    let guardFnName := s!"arm_stack_guard_{base}"
    let guardFn : RustFn := {
      name := guardFnName
      doc := some s!"Arm a `UC_HOOK_MEM_WRITE` guard below `entry_sp - stackNeed` for `{declName}`."
      generics := some "D: 'static"
      params := #[
        { name := "uc", ty := "&mut unicorn_engine::Unicorn<'_, D>" },
        { name := "entry_sp", ty := "u64" },
        { name := "args", ty := s!"&{argsStructName}" },
        { name := "guard_window", ty := "u64" },
        { name := "stop_on_violation", ty := "bool" }
      ]
      retTy := "Result<(Option<unicorn_engine::UcHookId>, std::rc::Rc<std::cell::RefCell<fulminate_rt::StackGuardState>>), String>"
      bodyLines := #[
        s!"let stack_need = {stackNeedFnName}(args);",
        "fulminate_rt::arm_stack_guard_hook(uc, entry_sp, stack_need, guard_window, stop_on_violation)"
      ]
    }

    modify fun st =>
      { st with
        rustMod := { st.rustMod with
          contracts := st.rustMod.contracts
            |>.push stackNeedFn
            |>.push checkPreFn
            |>.push checkPostFn
            |>.push contractFn
            |>.push guardFn } }
  return contractFnName

/-! ## 3. `@[fulminate_loop "sym" byteOff]` Cutpoint Compiler -/

/-- Compile a mid-function loop invariant annotated with `@[fulminate_loop "sym" byteOff]` into a
    `CutpointAnchor` factory (`cutpoint_<name>`) and loop-invariant checker (`check_loop_<name>`). -/
def compileLoopCutpointDecl (declName : Name) (entry : LoopEntry) : CompileM String := do
  let base := declShortSnake declName
  let cutpointFnName := s!"cutpoint_{base}"
  if (← get).emittedCutpoints.contains declName then
    return cutpointFnName
  modify fun st => { st with emittedCutpoints := st.emittedCutpoints.insert declName }

  let env ← getEnv
  let some (.defnInfo dval) := env.find? declName
    | throwError "Fulminate: `@[fulminate_loop]` target `{declName}` is not a Lean definition"

  let hexOff := String.ofList (Nat.toDigits 16 entry.byteOff)
  let anchorFn : RustFn := {
    name := cutpointFnName
    doc := some s!"Cutpoint anchor (`{entry.symbol} + 0x{hexOff}`) for loop invariant `{declName}`."
    params := #[]
    retTy := "fulminate_rt::CutpointAnchor"
    bodyLines := #[
      "fulminate_rt::CutpointAnchor {",
      s!"    label: \"{escapeRustStr base}\",",
      s!"    symbol: \"{escapeRustStr entry.symbol}\",",
      s!"    offset: {entry.byteOff}u64,",
      "    expected_insn: None,",
      "}"
    ]
  }

  let sepBody ← isSepPropDecl declName
  let checkFn ← lambdaTelescope dval.value fun xs body => do
    let mut params : Array RustParam := #[
      { name := "ctx", ty := "&mut fulminate_rt::FulminateCtx<'_>" },
      { name := "state", ty := "&fulminate_rt::GuestState" }
    ]
    let mut symTabVar : Option String := none
    for x in xs do
      let xty ← inferType x
      let ldecl ← x.fvarId!.getDecl
      let pname := safeRustIdent ldecl.userName.getString!
      if isGNameType xty || (← isErasedType xty) then continue
      if ← isDfracType xty then
        modify fun st => { st with symbolicDfracs := st.symbolicDfracs.insert x.fvarId! }
        continue
      if ← isMachineRegsType xty then
        bindLocalVar x.fvarId! "state" (.ref .guestState)
        continue
      let rty ← lowerType xty
      bindLocalVar x.fvarId! pname rty
      if rty != .erased then
        params := params.push { name := pname, ty := rty.render }
        if rty == .ref .elfSymTab then
          symTabVar := some pname

    let bodyLines ←
      if sepBody then
        let sctx : SepLowerCtx := {
          label := s!"loop::{base}"
          stateVar := some "state"
          symTabVar
        }
        let (ss, _) ← lowerSepExpr body sctx 0
        pure (ss.push "Ok(())")
      else
        let condStr ← lowerPropExpr body true
        pure #[
          s!"ctx.record_clause(\"loop::{escapeRustStr base}\", {condStr}, || \"loop invariant failed\".to_string())?;",
          "Ok(())"
        ]
    return ({
      name := s!"check_loop_{base}"
      doc := some s!"Loop invariant checker at `{entry.symbol} + 0x{hexOff}` compiled from `{declName}`."
      params
      retTy := "Result<(), String>"
      bodyLines
    } : RustFn)

  modify fun st =>
    { st with
      rustMod := { st.rustMod with
        cutpoints := st.rustMod.cutpoints.push anchorFn |>.push checkFn } }
  return cutpointFnName

/-! ## 4. Unified Declaration Dispatcher -/

/-- Compile any supported Lean declaration (`AbiSpec`, `@[fulminate_loop]`, `Carbon.SepProp`,
    `Prop` invariant, or pure helper) into the active `CompileState`. -/
def compileDecl (declName : Name) : CompileM Unit := do
  let env ← getEnv
  if let some loopEntry := lookupFulminateLoop env declName then
    let _ ← compileLoopCutpointDecl declName loopEntry
    return
  if ← isAbiSpecDecl declName then
    let _ ← compileAbiSpecDecl declName
    return
  if ← isSepPropDecl declName then
    let _ ← compileSepDecl declName
    return
  let _ ← compilePureDecl declName

/-- Compile an array of Lean declarations into a rendered Rust source module.
    Runs under `withoutExporting` so private and non-`@[expose]` definitions in the current
    `module` remain visible to the syntactic `MetaM` compiler. -/
def compileDeclsToRust (declNames : Array Name) (withLicense : Bool := false) : MetaM String :=
  withoutExporting do
    let (_, st) ← (do
      for d in declNames do
        compileDecl d).run {}
    return st.rustMod.render withLicense

end Carbon.Fulminate
