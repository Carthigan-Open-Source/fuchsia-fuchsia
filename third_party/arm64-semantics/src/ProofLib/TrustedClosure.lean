/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Lean
public meta import Lean

/-!
# Trusted Statement Constant-Closure Auditor (`ProofLib.TrustedClosure`)

- **Layer / Role**: Trust-model enforcement (`TRUST_ENFORCEMENT_LEAN_FILES`, invoked by
  `scripts/trusted-closure` and `scripts/axiom-audit`).
- **Purpose**: Computes the transitive constant closure of theorem statements and specification
  definitions restricted to `Arm64.Trusted.*` modules (following definition and inductive bodies,
  while inspecting only the **types** of theorems rather than their untrusted proof bodies).
  Under `--strict` (`!` suffix), fails closed if:
  1. Any built-in non-allocator syscall table or bundle (`noSyscalls`, `Syscall.none`,
     `Syscall.stdioWrite`, `Syscall.stdioCli`, `Syscall.fileIo`, `Syscall.poll`, `Syscall.signals`,
     `Syscall.time`, `Syscall.random`, `Syscall.misc`, `Program.noSyscalls`, `Program.stdioWrite`,
     `Program.stdioCli`, `Program.fileIo`) reaches `Arm64.Trusted.Syscalls.Alloc` (or the virtual-memory
     allocator handlers `execBrk`, `execMunmap`, `execMremap`, `execMmap`, `execMprotect`,
     `execMadvise`), or
  2. Any audited theorem or specification definition parameterized by a non-allocator syscall bundle
     leaks into `Arm64.Trusted.Syscalls.Alloc` / allocator handlers.

## Commands

- `#trusted_closure_modules[!] <ModulePrefix>+`
- `#trusted_closure_modules_batch[!] <ModulePrefix>+`
- `#trusted_closure_module[!] <Module>+` (exact module match, submodules excluded)
-/

set_option autoImplicit false

public meta section

namespace ProofLib.TrustedClosure

open Lean Elab Command

/-- Prefix of all trusted TCB modules in `Arm64`. -/
def trustedPrefix : Name := `Arm64.Trusted

/-- Module name of the virtual-memory allocator syscall bundle. -/
def allocModuleName : Name := `Arm64.Trusted.Syscalls.Alloc

/-- Virtual-memory allocator syscall handler constants (`Arm64.Trusted.Syscalls.Mm.*`). -/
def allocHandlerConsts : Array Name := #[
  `Arm64.execBrk,
  `Arm64.execMunmap,
  `Arm64.execMremap,
  `Arm64.execMmap,
  `Arm64.execMprotect,
  `Arm64.execMadvise
]

/-- Non-allocator `Program` / `Syscall` bundles (none of these appear inside `Syscall.standardTable`,
    which concatenates raw `*Table` lists directly). -/
def nonAllocBundleConsts : Array Name := #[
  `Arm64.noSyscalls,
  `Arm64.Program.noSyscalls,
  `Arm64.Syscall.none,
  `Arm64.Syscall.stdioWrite,
  `Arm64.Program.stdioWrite,
  `Arm64.Syscall.stdioCli,
  `Arm64.Program.stdioCli,
  `Arm64.Syscall.fileIo,
  `Arm64.Program.fileIo,
  `Arm64.Syscall.poll,
  `Arm64.Syscall.signals,
  `Arm64.Syscall.time,
  `Arm64.Syscall.random,
  `Arm64.Syscall.misc
]

/-- `ClosureSummary.nonAllocMask` is a `UInt64` bitmask indexed by `nonAllocBundleConsts`; a 65th
    bundle would silently alias bit `i % 64`, so keep the table within 64 entries. -/
example : nonAllocBundleConsts.size ≤ 64 := by decide

/-- Non-allocator raw dispatch tables checked directly when loaded in `Environment`. -/
def nonAllocTableConsts : Array Name := #[
  `Arm64.Syscall.stdioWriteTable,
  `Arm64.Syscall.stdioTable,
  `Arm64.Syscall.fileIoOnlyTable,
  `Arm64.Syscall.fileIoTable,
  `Arm64.Syscall.pollTable,
  `Arm64.Syscall.signalsTable,
  `Arm64.Syscall.timeTable,
  `Arm64.Syscall.randomTable,
  `Arm64.Syscall.miscTable
]

/-- Owning module name of `c` in `env`. -/
def declModuleName (env : Environment) (c : Name) : Name :=
  match env.getModuleIdxFor? c with
  | some idx => env.header.moduleNames[idx.toNat]!
  | none => env.mainModule

/-- Whether `modName` belongs to foundational upstream libraries that cannot import `Arm64`. -/
private def isStdFoundationMod (modName : Name) : Bool :=
  (`Init).isPrefixOf modName || modName == `Init ||
  (`Std).isPrefixOf modName || modName == `Std ||
  (`Lean).isPrefixOf modName || modName == `Lean ||
  (`Batteries).isPrefixOf modName || modName == `Batteries ||
  (`Iris).isPrefixOf modName || modName == `Iris

/-- Whether `c` (in `modName`) belongs to `Arm64.Trusted.Syscalls.Alloc` or is an allocator syscall
    handler in `Arm64.Trusted.Syscalls.Mm.*`. -/
def isAllocTargetConst (modName c : Name) : Bool :=
  modName == allocModuleName || allocModuleName.isPrefixOf modName || allocHandlerConsts.contains c

/-- Whether `declName` is a compiler/elaborator-generated auxiliary declaration. -/
def isCompilerAuxDecl (declName : Name) : Bool :=
  let user := (Lean.privateToUserName? declName).getD declName
  user.isInternalDetail || user.hasMacroScopes

/-- Pretty-print a declaration name (unwrapping `_private` prefixes). -/
def prettyDeclName (declName : Name) : Name :=
  (Lean.privateToUserName? declName).getD declName

/-- Compact bitmask statement-closure summary for a single constant.
    - `trustedModsMask`: bit `k` is set iff `ClosureCtx.trustedModNames[k]` is reachable.
    - `nonAllocMask`: bit `i` is set iff `nonAllocBundleConsts[i]` is reachable.
    - `allocMask`: bit `j` is set iff `ClosureState.allocNames[j]` is reachable. -/
structure ClosureSummary where
  trustedModsMask : Nat := 0
  nonAllocMask : UInt64 := 0
  allocMask : Nat := 0
  deriving Inhabited, BEq

@[inline] private def mergeSummary (a b : ClosureSummary) : ClosureSummary :=
  { trustedModsMask := a.trustedModsMask ||| b.trustedModsMask
    nonAllocMask := a.nonAllocMask ||| b.nonAllocMask
    allocMask := a.allocMask ||| b.allocMask }

/-- Precomputed per-module flags and constant lookup tables for a single `#trusted_closure_*` run. -/
private structure ClosureCtx where
  env : Environment
  privateEnv : Environment
  mainModIdx : Nat
  isStdFoundation : Array Bool
  trustedModBit : Array Nat
  trustedModNames : Array Name
  isAllocMod : Array Bool
  nonAllocBitMap : Std.HashMap Name UInt64
  allocHandlerSet : Std.HashSet Name

private def mkClosureCtx (env privateEnv : Environment) : ClosureCtx := Id.run do
  let modNames := env.header.moduleNames
  let totalMods := modNames.size + 1
  let mut isStd := Array.mkEmpty totalMods
  let mut trustedBit := Array.mkEmpty totalMods
  let mut trustedNames : Array Name := #[]
  let mut isAlloc := Array.mkEmpty totalMods
  for h : idx in [0 : modNames.size] do
    let m := modNames[idx]
    isStd := isStd.push (isStdFoundationMod m)
    if m == trustedPrefix || trustedPrefix.isPrefixOf m then
      let bit := (1 : Nat) <<< trustedNames.size
      trustedNames := trustedNames.push m
      trustedBit := trustedBit.push bit
    else
      trustedBit := trustedBit.push 0
    isAlloc := isAlloc.push (m == allocModuleName || allocModuleName.isPrefixOf m)
  let mainMod := env.mainModule
  isStd := isStd.push (isStdFoundationMod mainMod)
  if mainMod == trustedPrefix || trustedPrefix.isPrefixOf mainMod then
    let bit := (1 : Nat) <<< trustedNames.size
    trustedNames := trustedNames.push mainMod
    trustedBit := trustedBit.push bit
  else
    trustedBit := trustedBit.push 0
  isAlloc := isAlloc.push (mainMod == allocModuleName || allocModuleName.isPrefixOf mainMod)
  let mut nonAllocMap : Std.HashMap Name UInt64 := {}
  for h : i in [0 : nonAllocBundleConsts.size] do
    nonAllocMap := nonAllocMap.insert nonAllocBundleConsts[i] ((1 : UInt64) <<< i.toUInt64)
  let mut allocSet : Std.HashSet Name := {}
  for c in allocHandlerConsts do
    allocSet := allocSet.insert c
  return {
    env := env
    privateEnv := privateEnv
    mainModIdx := modNames.size
    isStdFoundation := isStd
    trustedModBit := trustedBit
    trustedModNames := trustedNames
    isAllocMod := isAlloc
    nonAllocBitMap := nonAllocMap
    allocHandlerSet := allocSet
  }

private structure ClosureState where
  memo : Std.HashMap Name ClosureSummary := {}
  allocIdMap : Std.HashMap Name Nat := {}
  allocNames : Array Name := #[]

private abbrev ClosureM := ReaderT ClosureCtx (StateM ClosureState)

private def internAllocConst (c : Name) : ClosureM Nat := do
  let st ← get
  if let some id := st.allocIdMap[c]? then
    return (1 : Nat) <<< id
  let id := st.allocNames.size
  set { st with
    allocIdMap := st.allocIdMap.insert c id
    allocNames := st.allocNames.push c
  }
  return (1 : Nat) <<< id

private def decodeMaskNames (names : Array Name) (mask : Nat) : Array Name := Id.run do
  if mask == 0 then return #[]
  let mut out : Array Name := #[]
  for h : i in [0 : names.size] do
    if (mask >>> i) &&& 1 == 1 then
      out := out.push names[i]
  return out.qsort Name.lt

private def decodeNonAllocMask (mask : UInt64) : Array Name := Id.run do
  if mask == 0 then return #[]
  let mut out : Array Name := #[]
  for h : i in [0 : nonAllocBundleConsts.size] do
    if (mask &&& ((1 : UInt64) <<< i.toUInt64)) != 0 then
      out := out.push nonAllocBundleConsts[i]
  return out.qsort Name.lt

private def countMaskBits (bound : Nat) (mask : Nat) : Nat := Id.run do
  if mask == 0 then return 0
  let mut count : Nat := 0
  for i in [0 : bound] do
    if (mask >>> i) &&& 1 == 1 then
      count := count + 1
  return count

/-- Compute (and memoize) the `ClosureSummary` reachable from constant `c`.
    Theorem proof values are intentionally not followed: theorem trust rests on statement
    constants only. -/
private partial def computeClosure (c : Name) : ClosureM ClosureSummary := do
  if let some cached := (← get).memo[c]? then
    return cached
  let ctx ← read
  let modIdx := match ctx.env.getModuleIdxFor? c with
    | some idx => idx.toNat
    | none => ctx.mainModIdx
  if ctx.isStdFoundation[modIdx]! then
    modify fun st => { st with memo := st.memo.insert c {} }
    return {}
  let trustedBit := ctx.trustedModBit[modIdx]!
  let nonAllocBit := ctx.nonAllocBitMap[c]?.getD 0
  let allocBit ←
    if ctx.isAllocMod[modIdx]! || ctx.allocHandlerSet.contains c then
      internAllocConst c
    else
      pure 0
  let selfSummary : ClosureSummary := {
    trustedModsMask := trustedBit
    nonAllocMask := nonAllocBit
    allocMask := allocBit
  }
  -- Insert sentinel before recursing to guard against mutual inductive/constructor cycles.
  modify fun st => { st with memo := st.memo.insert c selfSummary }
  let mut acc := selfSummary
  if let some ci := ctx.privateEnv.find? c then
    if !ci.isUnsafe then
      let step (acc : ClosureSummary) (deps : Array Name) : ClosureM ClosureSummary := do
        let mut cur := acc
        for dep in deps do
          let sub ← computeClosure dep
          cur := mergeSummary cur sub
        return cur
      match ci with
      | .axiomInfo v  => acc ← step acc v.type.getUsedConstants
      | .thmInfo v    => acc ← step acc v.type.getUsedConstants
      | .defnInfo v   =>
          acc ← step acc v.type.getUsedConstants
          acc ← step acc v.value.getUsedConstants
      | .opaqueInfo v =>
          acc ← step acc v.type.getUsedConstants
          acc ← step acc v.value.getUsedConstants
      | .ctorInfo v   => acc ← step acc v.type.getUsedConstants
      | .recInfo v    => acc ← step acc v.type.getUsedConstants
      | .inductInfo v =>
          acc ← step acc v.type.getUsedConstants
          acc ← step acc v.ctors.toArray
      | .quotInfo _   => pure ()
  modify fun st => { st with memo := st.memo.insert c acc }
  return acc

/-- Collect `(modName, ConstantInfo)` pairs across all loaded modules matching `keepMod`. -/
private def collectTargetDecls (env : Environment) (keepMod : Name → Bool) :
    Array Name × Array (Name × ConstantInfo) := Id.run do
  let privateEnv := env.setExporting false
  let mut matchedMods : Array Name := #[]
  let mut decls : Array (Name × ConstantInfo) := #[]
  let modNames := env.header.moduleNames
  let modData := env.header.moduleData
  for h : idx in [0 : modNames.size] do
    let m := modNames[idx]
    if keepMod m then
      matchedMods := matchedMods.push m
      if h2 : idx < modData.size then
        for ci in modData[idx].constants do
          decls := decls.push (m, ci)
  if keepMod env.mainModule then
    matchedMods := matchedMods.push env.mainModule
    decls := privateEnv.constants.map₂.foldl
      (fun acc _ ci => acc.push (env.mainModule, ci)) decls
  let sortedDecls := decls.qsort fun (m1, c1) (m2, c2) =>
    if m1 == m2 then Name.lt c1.name c2.name else Name.lt m1 m2
  return (matchedMods.qsort Name.lt, sortedDecls)

/-- Whether `ci` is a theorem or specification/bundle definition inspected by `#trusted_closure_*`. -/
private def shouldInspectDecl (ci : ConstantInfo) : Bool :=
  if ci.isUnsafe || isCompilerAuxDecl ci.name then
    false
  else
    match ci with
    | .thmInfo _ => true
    | .defnInfo _ => true
    | .axiomInfo _ => true
    | _ => false

/-- Shared implementation for `#trusted_closure_modules[!]`, `#trusted_closure_modules_batch[!]`,
    and `#trusted_closure_module[!]`. -/
def runTrustedClosure (targets : Array Name) (includeSubmodules : Bool) (strict : Bool)
    (verboseReport : Bool) : CommandElabM Unit := do
  let env ← getEnv
  let privateEnv := env.setExporting false
  let isFixtureMod (m : Name) : Bool :=
    match m with
    | .str _ "Fixtures" => true
    | _ => false
  let matchesTarget (t m : Name) : Bool :=
    if m == t then true
    else if includeSubmodules then t.isPrefixOf m && !isFixtureMod m
    else false
  let exactSet : Std.HashSet Name :=
    if includeSubmodules then {} else targets.foldl (init := {}) fun s t => s.insert t
  let keepMod (m : Name) : Bool :=
    if includeSubmodules then targets.any (fun t => matchesTarget t m)
    else exactSet.contains m
  let (matchedMods, candidates) := collectTargetDecls env keepMod
  let matchedSet : Std.HashSet Name :=
    if includeSubmodules then {} else matchedMods.foldl (init := {}) fun s m => s.insert m
  for t in targets do
    let found :=
      if includeSubmodules then matchedMods.any (fun m => matchesTarget t m)
      else matchedSet.contains t
    if !found then
      let msg := s!"trusted-closure: target `{t}` matched zero loaded modules"
      if strict then
        throwError "{msg}"
      else
        logWarning m!"{msg}"
  let ctx := mkClosureCtx env privateEnv
  let action : ClosureM (Array (Name × Nat) × Array (Name × ConstantInfo × ClosureSummary)) := do
    let mut bLeaks : Array (Name × Nat) := #[]
    for b in nonAllocBundleConsts ++ nonAllocTableConsts do
      if (privateEnv.find? b).isSome then
        let s ← computeClosure b
        if s.allocMask != 0 then
          bLeaks := bLeaks.push (b, s.allocMask)
    let mut dSums : Array (Name × ConstantInfo × ClosureSummary) := #[]
    for (modName, ci) in candidates do
      if shouldInspectDecl ci then
        let s ← computeClosure ci.name
        dSums := dSums.push (modName, ci, s)
    return (bLeaks, dSums)
  let ((bundleLeaks, declSummaries), finalState) := (action.run ctx).run {}
  let mut violations : Array String := #[]
  for (b, allocMask) in bundleLeaks do
    let allocs := decodeMaskNames finalState.allocNames allocMask
    let allocStr := String.intercalate ", " (allocs.toList.map toString)
    violations := violations.push
      s!"  - built-in non-alloc bundle `{b}` reaches allocator definitions [{allocStr}]"
  let mut reportLines : Array String := #[]
  let mut allTrustedMask : Nat := 0
  for (modName, ci, s) in declSummaries do
    allTrustedMask := allTrustedMask ||| s.trustedModsMask
    if s.nonAllocMask != 0 && s.allocMask != 0 then
      let pretty := prettyDeclName ci.name
      let nonAllocs := decodeNonAllocMask s.nonAllocMask
      let allocs := decodeMaskNames finalState.allocNames s.allocMask
      let nonAllocStr := String.intercalate ", " (nonAllocs.toList.map toString)
      let allocStr := String.intercalate ", " (allocs.toList.map toString)
      violations := violations.push
        s!"  - {modName}: `{pretty}` uses non-alloc bundle(s) [{nonAllocStr}] yet reaches `Arm64.Trusted.Syscalls.Alloc` / allocator handlers [{allocStr}]"
    if verboseReport then
      if let .thmInfo _ := ci then
        let pretty := prettyDeclName ci.name
        let trustedMods := decodeMaskNames ctx.trustedModNames s.trustedModsMask
        let modsStr :=
          if trustedMods.isEmpty then "(none)"
          else String.intercalate ", " (trustedMods.toList.map toString)
        reportLines := reportLines.push s!"  - {pretty}: [{modsStr}]"
  let allTrustedCount := countMaskBits ctx.trustedModNames.size allTrustedMask
  if !violations.isEmpty then
    let errMsg :=
      s!"trusted-closure: {violations.size} non-alloc leak(s) into `Arm64.Trusted.Syscalls.Alloc`:\n" ++
      String.intercalate "\n" violations.toList
    if strict then
      throwError "{errMsg}"
    else
      logWarning m!"{errMsg}"
  else if verboseReport && !reportLines.isEmpty then
    let body := String.intercalate "\n" reportLines.toList
    logInfo m!"trusted-closure: {declSummaries.size} declaration(s) across {matchedMods.size} module(s) ({allTrustedCount} `Arm64.Trusted.*` module(s) reached):\n{body}"
  else
    logInfo m!"trusted-closure: {declSummaries.size} declaration(s) across {matchedMods.size} module(s) verified ({allTrustedCount} `Arm64.Trusted.*` module(s) reached; zero non-alloc leaks)."

syntax (name := trustedClosureModulesCmd)
  "#trusted_closure_modules" (ppSpace ident)+ : command

syntax (name := trustedClosureModulesStrictCmd)
  "#trusted_closure_modules!" (ppSpace ident)+ : command

syntax (name := trustedClosureModulesBatchCmd)
  "#trusted_closure_modules_batch" (ppSpace ident)+ : command

syntax (name := trustedClosureModulesBatchStrictCmd)
  "#trusted_closure_modules_batch!" (ppSpace ident)+ : command

syntax (name := trustedClosureModuleCmd)
  "#trusted_closure_module" (ppSpace ident)+ : command

syntax (name := trustedClosureModuleStrictCmd)
  "#trusted_closure_module!" (ppSpace ident)+ : command

@[command_elab trustedClosureModulesCmd]
def elabTrustedClosureModulesCmd : CommandElab := fun stx => do
  match stx with
  | `(command| #trusted_closure_modules $ids:ident*) =>
    runTrustedClosure (ids.map (·.getId)) (includeSubmodules := true) (strict := false)
      (verboseReport := true)
  | _ => throwUnsupportedSyntax

@[command_elab trustedClosureModulesStrictCmd]
def elabTrustedClosureModulesStrictCmd : CommandElab := fun stx => do
  match stx with
  | `(command| #trusted_closure_modules! $ids:ident*) =>
    runTrustedClosure (ids.map (·.getId)) (includeSubmodules := true) (strict := true)
      (verboseReport := false)
  | _ => throwUnsupportedSyntax

@[command_elab trustedClosureModulesBatchCmd]
def elabTrustedClosureModulesBatchCmd : CommandElab := fun stx => do
  match stx with
  | `(command| #trusted_closure_modules_batch $ids:ident*) =>
    runTrustedClosure (ids.map (·.getId)) (includeSubmodules := true) (strict := false)
      (verboseReport := false)
  | _ => throwUnsupportedSyntax

@[command_elab trustedClosureModulesBatchStrictCmd]
def elabTrustedClosureModulesBatchStrictCmd : CommandElab := fun stx => do
  match stx with
  | `(command| #trusted_closure_modules_batch! $ids:ident*) =>
    runTrustedClosure (ids.map (·.getId)) (includeSubmodules := true) (strict := true)
      (verboseReport := false)
  | _ => throwUnsupportedSyntax

@[command_elab trustedClosureModuleCmd]
def elabTrustedClosureModuleCmd : CommandElab := fun stx => do
  match stx with
  | `(command| #trusted_closure_module $ids:ident*) =>
    runTrustedClosure (ids.map (·.getId)) (includeSubmodules := false) (strict := false)
      (verboseReport := false)
  | _ => throwUnsupportedSyntax

@[command_elab trustedClosureModuleStrictCmd]
def elabTrustedClosureModuleStrictCmd : CommandElab := fun stx => do
  match stx with
  | `(command| #trusted_closure_module! $ids:ident*) =>
    runTrustedClosure (ids.map (·.getId)) (includeSubmodules := false) (strict := true)
      (verboseReport := false)
  | _ => throwUnsupportedSyntax

end ProofLib.TrustedClosure
