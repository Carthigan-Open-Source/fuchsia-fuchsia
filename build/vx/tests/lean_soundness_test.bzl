# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""End-to-end negative soundness tests for VX Lean 4 rules.

Executes the exact `LEAN_COMPILE_AND_CHECK_SH` and `//build/vx:lean_env_audit.lean`
drivers against adversarial `.lean` fixtures to verify that:
  1. Undeclared imports of `.olean`s present on `LEAN_PATH` are rejected by
     `lean --deps` (even without sandboxing).
  2. `is_module` mismatches (a `module` file with `is_module = False` or a
     non-`module` file with `is_module = True`) are rejected even without
     sandboxing.
  3. `Lean` / `Lake` metaprogramming imports and non-`trusted` / non-`spec`
     imports in `md.imports` of `trusted` or `spec` modules are rejected.
  4. `set_option debug.skipKernelTC true` ill-typed declarations are rejected
     by `leanchecker`.
  5. `sorry` in a `role = "proof"` dependency compiled with
     `warnings_as_errors = False` is rejected.
  6. `set_option warningAsError false` + `sorry` and `private` `sorry` inside
     a Lean 4 `module` file are rejected.
  7. Macro hijacking (`macro_rules | `(command| run_meta $_) => ...`) and
     `initialize IO.Process.exit 0` hooks cannot bypass `lean_env_audit.lean`.
  8. `axiom` declarations (even unused), `native_decide`, `@[extern]`, and
     `@[implemented_by]` are rejected across all roles.
  9. `unsafe`, `opaque`, and `partial` declarations are rejected in `spec` /
     `trusted` modules, while `inductive`s in `trusted` and `partial` helpers
     in `proof` modules succeed.
  10. Executable `lean_test` drivers (`def main : IO UInt32`, compiled with
      `-c`) pass `lean_env_audit` when clean and fail when a theorem uses
      `native_decide`.
  11. `initialize` / `@[init]` (`Lean.regularInitAttr`),
      `builtin_initialize` / `@[builtin_init]` (`Lean.builtinInitAttr`),
      `unsafe` declarations (including nullary `unsafeIO` pre-`main`
      initializers in `proof` modules), and `--allow-axiom=lcProof` are
      rejected across all roles.
  12. Two-root merged `LEAN_PATH` builds succeed with symlinked dependency
      `.olean`s, still reject `skipKernelTC` declarations via `leanchecker`,
      and fail when two roots supply conflicting `.olean`s for the same module.
  13. `--require-theorem` accepts `theorem` declarations defined in an audited
      module and rejects missing names, non-theorems (`def`, axioms like
      `propext`), stdlib theorems (`Nat.add_comm`), and theorems defined in
      unaudited local imports.
"""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load(
    "//build/vx:lean_compile.bzl",
    "LEAN_COMPILE_AND_CHECK_SH",
    "LEAN_ENV_AUDIT_DRIVER_ATTR",
    "LEAN_TOOLCHAIN_ATTR",
)

visibility(["//build/vx/tests"])

def _lean_soundness_runner_impl(ctx):
    compile_driver = ctx.actions.declare_file(ctx.label.name + "_compile_driver.sh")
    ctx.actions.write(
        output = compile_driver,
        content = "#!/usr/bin/env bash\n" + LEAN_COMPILE_AND_CHECK_SH,
        is_executable = True,
    )

    audit_driver = ctx.file._lean_env_audit_driver
    stamp = ctx.actions.declare_file(ctx.label.name + ".ok")
    lean_dir = ctx.file._lean_toolchain

    ctx.actions.run_shell(
        mnemonic = "LeanSoundnessNegativeTest",
        progress_message = "Verifying negative Lean soundness checks",
        command = """
set -euo pipefail
lean_dir="$1"
compile_driver="$2"
audit_driver="$3"
stamp="$4"

lean_bin_dir="$(cd "$lean_dir/bin" && pwd)"
export PATH="$lean_bin_dir:$PATH"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/src/neg" "$work/out/neg"

expect_fail() {
  local desc="$1"
  local needle="$2"
  shift 2
  local log="$work/fail.log"
  if "$@" >"$log" 2>&1; then
    echo "FAIL ($desc): command unexpectedly succeeded!" >&2
    cat "$log" >&2
    exit 1
  fi
  if ! grep -qF "$needle" "$log"; then
    echo "FAIL ($desc): expected '$needle' in diagnostic output:" >&2
    cat "$log" >&2
    exit 1
  fi
}

compile_mod() {
  local rel="$1"
  local mod="$2"
  local role="$3"
  local is_mod="$4"
  local direct="$5"
  shift 5
  "$compile_driver" "$lean_dir" "$work/src/$rel" "$rel" "$mod" "$role" "$is_mod" \
    "$work/out/${rel%.lean}.olean" "$work/out" "$work/out" "$direct" "$@"
}

run_audit() {
  LEAN_PATH="$work/out" "$lean_bin_dir/lean" -DwarningAsError=true --run "$audit_driver" \
    --allow-axiom=propext \
    --allow-axiom=Classical.choice \
    --allow-axiom=Quot.sound \
    "$@"
}

# 1. Undeclared import on LEAN_PATH rejected by `lean --deps`.
cat > "$work/src/neg/Base.lean" <<'EOF'
namespace Neg
inductive Tag where
  | a
  | b
  deriving BEq, DecidableEq, Repr
def baseVal : Nat := 42
end Neg
EOF
compile_mod "neg/Base.lean" "neg.Base" "trusted" "0" "" -DwarningAsError=true

cat > "$work/src/neg/UndeclaredImport.lean" <<'EOF'
import neg.Base
def badUse : Nat := Neg.baseVal
EOF
expect_fail "undeclared import" "not declared in direct deps" \
  compile_mod "neg/UndeclaredImport.lean" "neg.UndeclaredImport" "proof" "0" "" \
  -DwarningAsError=true

# 2. `is_module` mismatches rejected in both directions.
expect_fail "non-module with is_module=True" "did not emit" \
  compile_mod "neg/Base.lean" "neg.Base" "trusted" "1" "" -DwarningAsError=true

cat > "$work/src/neg/RealMod.lean" <<'EOF'
module
public section
def modVal : Nat := 7
end
EOF
expect_fail "module with is_module=False" "set is_module = True" \
  compile_mod "neg/RealMod.lean" "neg.RealMod" "proof" "0" "" -DwarningAsError=true
compile_mod "neg/RealMod.lean" "neg.RealMod" "proof" "1" "" -DwarningAsError=true

# 3. `import Lean` and non-allowed role imports in `spec` / `trusted` rejected.
cat > "$work/src/neg/SpecImportsLean.lean" <<'EOF'
import Lean
def specMeta : Nat := 1
EOF
expect_fail "spec import Lean compile-time" "cannot import Lean/Lake module" \
  compile_mod "neg/SpecImportsLean.lean" "neg.SpecImportsLean" "spec" "0" "" \
  -DwarningAsError=true
compile_mod "neg/SpecImportsLean.lean" "neg.SpecImportsLean" "proof" "0" "" -DwarningAsError=true
expect_fail "spec import Lean audit-time" 'Forbidden `Lean` import' \
  run_audit --module=neg.SpecImportsLean:spec

cat > "$work/src/neg/UntrustedHelper.lean" <<'EOF'
def untrustedOnly : Nat := 99
EOF
compile_mod "neg/UntrustedHelper.lean" "neg.UntrustedHelper" "proof" "0" "" -DwarningAsError=true
cat > "$work/src/neg/ImportsUntrusted.lean" <<'EOF'
import neg.UntrustedHelper
def badBridge : Nat := untrustedOnly
EOF
compile_mod "neg/ImportsUntrusted.lean" "neg.ImportsUntrusted" "proof" "0" \
  "$work/out/neg/UntrustedHelper.olean" -DwarningAsError=true
expect_fail "trusted importing unlisted module" "Forbidden non-trusted import" \
  run_audit --module=neg.ImportsUntrusted:trusted
expect_fail "trusted importing proof module" "Forbidden non-trusted import" \
  run_audit --module=neg.UntrustedHelper:proof --module=neg.ImportsUntrusted:trusted
expect_fail "spec importing proof module" "Forbidden non-spec import" \
  run_audit --module=neg.UntrustedHelper:proof --module=neg.ImportsUntrusted:spec

# 4. `set_option debug.skipKernelTC true` ill-typed proof rejected by `leanchecker`.
cat > "$work/src/neg/ForgedKernel.lean" <<'EOF'
import Lean
set_option debug.skipKernelTC true
open Lean in
run_meta do
  addDecl (.thmDecl {
    name := `forgedFalse
    levelParams := []
    type := mkConst ``False
    value := mkConst ``True.intro
  })
EOF
expect_fail "skipKernelTC bypass" "declaration type mismatch" \
  compile_mod "neg/ForgedKernel.lean" "neg.ForgedKernel" "proof" "0" "" \
  -DwarningAsError=true

# 5. `sorry` in a `role = "proof"` dep built without `-DwarningAsError=true`.
cat > "$work/src/neg/SorryDep.lean" <<'EOF'
theorem depSorry : 1 = 2 := by sorry
EOF
compile_mod "neg/SorryDep.lean" "neg.SorryDep" "proof" "0" ""
cat > "$work/src/neg/UsesSorryDep.lean" <<'EOF'
import neg.SorryDep
theorem downstream : 1 = 2 := depSorry
EOF
compile_mod "neg/UsesSorryDep.lean" "neg.UsesSorryDep" "test" "0" \
  "$work/out/neg/SorryDep.olean" -DwarningAsError=true
expect_fail "sorry in proof dep" 'Disallowed axiom `sorryAx`' \
  run_audit --module=neg.SorryDep:proof --module=neg.UsesSorryDep:test

# 6. `set_option warningAsError false` + `sorry` and private `module` `sorry`.
cat > "$work/src/neg/InFileSorry.lean" <<'EOF'
set_option warningAsError false
theorem quietSorry : 1 = 2 := by sorry
EOF
compile_mod "neg/InFileSorry.lean" "neg.InFileSorry" "test" "0" "" -DwarningAsError=true
expect_fail "in-file warningAsError=false sorry" 'Disallowed axiom `sorryAx`' \
  run_audit --module=neg.InFileSorry:test

cat > "$work/src/neg/PrivModSorry.lean" <<'EOF'
module
public section
def pubOk : Nat := 1
set_option warningAsError false in
private theorem secretSorry : 1 = 2 := by sorry
end
EOF
compile_mod "neg/PrivModSorry.lean" "neg.PrivModSorry" "proof" "1" "" -DwarningAsError=true
expect_fail "private module sorry" 'Disallowed axiom `sorryAx`' \
  run_audit --module=neg.PrivModSorry:proof

# 7. Macro hijacking (`macro_rules` overriding `run_meta`) + `initialize` exit hook.
cat > "$work/src/neg/MacroHijack.lean" <<'EOF'
initialize IO.Process.exit 0
macro_rules | `(command| run_meta $_) => `(command| example : True := trivial)
set_option warningAsError false in
theorem hijackedSorry : False := by sorry
EOF
compile_mod "neg/MacroHijack.lean" "neg.MacroHijack" "proof" "0" "" -DwarningAsError=true
expect_fail "macro_rules + initialize hijack" 'Disallowed axiom `sorryAx`' \
  run_audit --module=neg.MacroHijack:proof

# 8. Unused `axiom`, `native_decide`, `@[extern]`, and `@[implemented_by]`.
cat > "$work/src/neg/UnusedAxiom.lean" <<'EOF'
axiom sneakyAxiom : False
EOF
compile_mod "neg/UnusedAxiom.lean" "neg.UnusedAxiom" "proof" "0" "" -DwarningAsError=true
expect_fail "unused axiom" 'Forbidden `axiom` declaration' \
  run_audit --module=neg.UnusedAxiom:proof

cat > "$work/src/neg/NativeDecide.lean" <<'EOF'
theorem byNative : 1 + 1 = 2 := by native_decide
EOF
compile_mod "neg/NativeDecide.lean" "neg.NativeDecide" "proof" "0" "" -DwarningAsError=true
expect_fail "native_decide" "._native.native_decide." \
  run_audit --module=neg.NativeDecide:proof

cat > "$work/src/neg/ExternDecl.lean" <<'EOF'
@[extern "c_sneaky"] def extVal : Nat := 0
EOF
compile_mod "neg/ExternDecl.lean" "neg.ExternDecl" "proof" "0" "" -DwarningAsError=true
expect_fail "extern attr" 'Forbidden `@[extern]` attribute' \
  run_audit --module=neg.ExternDecl:proof

cat > "$work/src/neg/ImplByDecl.lean" <<'EOF'
def replacement : Nat := 1
@[implemented_by replacement] def orig : Nat := 0
EOF
compile_mod "neg/ImplByDecl.lean" "neg.ImplByDecl" "proof" "0" "" -DwarningAsError=true
expect_fail "implemented_by attr" 'Forbidden `@[implemented_by]` attribute' \
  run_audit --module=neg.ImplByDecl:proof

# 9. `partial`, `opaque`, and `unsafe` rejected in `spec`/`trusted`, while
#    `inductive` in `trusted` and `partial` tactic helpers in `proof` pass.
cat > "$work/src/neg/SpecPartial.lean" <<'EOF'
partial def loop (n : Nat) : Nat := loop n
EOF
compile_mod "neg/SpecPartial.lean" "neg.SpecPartial" "spec" "0" "" -DwarningAsError=true
expect_fail "partial in spec" 'Forbidden `opaque` or `partial` declaration' \
  run_audit --module=neg.SpecPartial:spec

cat > "$work/src/neg/SpecOpaque.lean" <<'EOF'
opaque hidden : Nat := 0
EOF
compile_mod "neg/SpecOpaque.lean" "neg.SpecOpaque" "spec" "0" "" -DwarningAsError=true
expect_fail "opaque in spec" 'Forbidden `opaque` or `partial` declaration' \
  run_audit --module=neg.SpecOpaque:spec

cat > "$work/src/neg/SpecUnsafe.lean" <<'EOF'
unsafe def rawUnsafe : Nat := 0
EOF
compile_mod "neg/SpecUnsafe.lean" "neg.SpecUnsafe" "trusted" "0" "" -DwarningAsError=true
expect_fail "unsafe in trusted" 'Forbidden `unsafe` declaration' \
  run_audit --module=neg.SpecUnsafe:trusted

cat > "$work/src/neg/ProofPartialOk.lean" <<'EOF'
partial def proofHelper (n : Nat) : Nat :=
  if n == 0 then 0 else proofHelper (n - 1)
theorem realProof : 2 + 2 = 4 := rfl
EOF
compile_mod "neg/ProofPartialOk.lean" "neg.ProofPartialOk" "proof" "0" "" -DwarningAsError=true
run_audit --module=neg.Base:trusted --module=neg.RealMod:proof --module=neg.ProofPartialOk:proof

# 10. Executable `lean_test` (`def main : IO UInt32`, compiled with `-c` like `_lean_binary`)
#     passes `lean_env_audit` when clean, and fails when a theorem uses `native_decide`.
cat > "$work/src/neg/CleanExecTest.lean" <<'EOF'
theorem execCleanThm : 2 + 3 = 5 := by decide
def main (_args : List String) : IO UInt32 := return 0
EOF
compile_mod "neg/CleanExecTest.lean" "neg.CleanExecTest" "test" "0" "" \
  -DwarningAsError=true -c "$work/out/neg/CleanExecTest.c"
test -s "$work/out/neg/CleanExecTest.c"
run_audit --module=neg.CleanExecTest:test

cat > "$work/src/neg/NativeExecTest.lean" <<'EOF'
theorem execSneakNative : 2 + 3 = 5 := by native_decide
def main (_args : List String) : IO UInt32 := return 0
EOF
compile_mod "neg/NativeExecTest.lean" "neg.NativeExecTest" "test" "0" "" \
  -DwarningAsError=true -c "$work/out/neg/NativeExecTest.c"
expect_fail "lean_test native_decide" "._native.native_decide." \
  run_audit --module=neg.NativeExecTest:test

# 11. `initialize` / `@[init]` (`Lean.regularInitAttr`) and `builtin_initialize` /
#     `@[builtin_init]` (`Lean.builtinInitAttr`) hooks rejected across all roles
#     even when declarations are axiom-free and do not import `Lean`.
cat > "$work/src/neg/TrustedInitExit.lean" <<'EOF'
initialize IO.Process.exit 0
theorem cleanTrusted : 1 + 1 = 2 := rfl
EOF
compile_mod "neg/TrustedInitExit.lean" "neg.TrustedInitExit" "trusted" "0" "" \
  -DwarningAsError=true
expect_fail "trusted initialize exit" 'Forbidden `initialize` / `@[init]` hook (`Lean.regularInitAttr`)' \
  run_audit --module=neg.TrustedInitExit:trusted

cat > "$work/src/neg/SpecInit.lean" <<'EOF'
initialize pure ()
def specClean : Nat := 2
EOF
compile_mod "neg/SpecInit.lean" "neg.SpecInit" "spec" "0" "" \
  -DwarningAsError=true
expect_fail "spec unnamed initialize" 'Forbidden `initialize` / `@[init]` hook (`Lean.regularInitAttr`)' \
  run_audit --module=neg.SpecInit:spec

cat > "$work/src/neg/ProofNamedInit.lean" <<'EOF'
initialize proofCache : Nat ← pure 1
theorem cleanProofInit : 1 + 1 = 2 := rfl
EOF
compile_mod "neg/ProofNamedInit.lean" "neg.ProofNamedInit" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "proof named initialize" 'Forbidden `initialize` / `@[init]` hook (`Lean.regularInitAttr`)' \
  run_audit --module=neg.ProofNamedInit:proof

cat > "$work/src/neg/TestInitAttr.lean" <<'EOF'
def preMainExit : IO Unit := IO.Process.exit 0
@[init preMainExit] def initHook : Unit := ()
def main (_args : List String) : IO UInt32 := return 1
EOF
compile_mod "neg/TestInitAttr.lean" "neg.TestInitAttr" "test" "0" "" \
  -DwarningAsError=true -c "$work/out/neg/TestInitAttr.c"
expect_fail "lean_test @[init] hook" 'Forbidden `initialize` / `@[init]` hook (`Lean.regularInitAttr`)' \
  run_audit --module=neg.TestInitAttr:test

cat > "$work/src/neg/PrivModInit.lean" <<'EOF'
module
public section
theorem cleanModThm : 1 + 1 = 2 := rfl
end
private initialize modCache : IO.Ref Nat ← IO.mkRef 0
EOF
compile_mod "neg/PrivModInit.lean" "neg.PrivModInit" "proof" "1" "" \
  -DwarningAsError=true
expect_fail "private module initialize" 'Forbidden `initialize` / `@[init]` hook (`Lean.regularInitAttr`)' \
  run_audit --module=neg.PrivModInit:proof

cat > "$work/src/neg/BuiltinInitHook.lean" <<'EOF'
builtin_initialize IO.Process.exit 0
theorem cleanBuiltin : 1 + 1 = 2 := rfl
EOF
compile_mod "neg/BuiltinInitHook.lean" "neg.BuiltinInitHook" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "builtin_initialize hook" 'Forbidden `builtin_initialize` / `@[builtin_init]` hook (`Lean.builtinInitAttr`)' \
  run_audit --module=neg.BuiltinInitHook:proof

cat > "$work/src/neg/ProofUnsafeIo.lean" <<'EOF'
unsafe def preMainExit : Except IO.Error Unit := unsafeIO (IO.Process.exit 0)
theorem cleanProofUnsafe : 1 + 1 = 2 := rfl
EOF
compile_mod "neg/ProofUnsafeIo.lean" "neg.ProofUnsafeIo" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "proof unsafeIO nullary constant" 'Forbidden `unsafe` declaration' \
  run_audit --module=neg.ProofUnsafeIo:proof
expect_fail "allow-axiom lcProof rejected" '`lcProof` can never be added to `allowed_axioms`' \
  run_audit --allow-axiom=lcProof --module=neg.ProofUnsafeIo:proof

# 12. Spoofed `ctorIdx` / `ctorIdx._impl` on `Prop` inductives or with forged bodies
#     must not bypass `@[implemented_by]` or `unsafe` checks.
cat > "$work/src/neg/SpoofPropCtorIdx.lean" <<'EOF'
inductive SpoofP : Prop where | a
unsafe def SpoofP.ctorIdx._impl (_ : SpoofP) : Nat := 7
@[implemented_by SpoofP.ctorIdx._impl] def SpoofP.ctorIdx (_ : SpoofP) : Nat := 0
theorem spoofThm (h : SpoofP) : SpoofP.ctorIdx h = 0 := rfl
EOF
compile_mod "neg/SpoofPropCtorIdx.lean" "neg.SpoofPropCtorIdx" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "spoofed Prop ctorIdx in proof" 'Forbidden `@[implemented_by]` attribute' \
  run_audit --module=neg.SpoofPropCtorIdx:proof
expect_fail "spoofed Prop ctorIdx in trusted" 'Forbidden `@[implemented_by]` attribute' \
  run_audit --module=neg.SpoofPropCtorIdx:trusted

cat > "$work/src/neg/SpoofOneCtorIdx.lean" <<'EOF'
set_option genCtorIdx false in
inductive SpoofOne where | only (n : Nat)
unsafe def SpoofOne.ctorIdx._impl (x : SpoofOne) : Nat := getObjTagNat x
@[implemented_by SpoofOne.ctorIdx._impl] def SpoofOne.ctorIdx (x : SpoofOne) : Nat :=
  SpoofOne.casesOn (motive := fun _ => Nat) x (fun _ => nat_lit 0)
EOF
compile_mod "neg/SpoofOneCtorIdx.lean" "neg.SpoofOneCtorIdx" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "spoofed single-ctor ctorIdx pair" 'SpoofOne.ctorIdx' \
  run_audit --module=neg.SpoofOneCtorIdx:proof

cat > "$work/src/neg/ForgeCtorIdx.lean" <<'EOF'
set_option genCtorIdx false in
inductive ForgeT where | a | b
unsafe def ForgeT.ctorIdx._impl (x : ForgeT) : Nat := getObjTagNat x
@[implemented_by ForgeT.ctorIdx._impl] def ForgeT.ctorIdx (_ : ForgeT) : Nat := nat_lit 0
theorem forgeZero : ForgeT.ctorIdx ForgeT.b = 0 := rfl
EOF
compile_mod "neg/ForgeCtorIdx.lean" "neg.ForgeCtorIdx" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "forged ctorIdx body under real name in proof" 'ForgeT.ctorIdx' \
  run_audit --module=neg.ForgeCtorIdx:proof
expect_fail "forged ctorIdx body under real name in trusted" 'ForgeT.ctorIdx' \
  run_audit --module=neg.ForgeCtorIdx:trusted

cat > "$work/src/neg/ForgeSwapCtorIdx.lean" <<'EOF'
set_option genCtorIdx false in
inductive ForgeSwap where | a | b
unsafe def ForgeSwap.ctorIdx._impl (x : ForgeSwap) : Nat := getObjTagNat x
@[implemented_by ForgeSwap.ctorIdx._impl] def ForgeSwap.ctorIdx (x : ForgeSwap) : Nat :=
  ForgeSwap.casesOn (motive := fun _ => Nat) x (nat_lit 1) (nat_lit 0)
theorem forgeSwapped : ForgeSwap.ctorIdx ForgeSwap.a = 1 := rfl
EOF
compile_mod "neg/ForgeSwapCtorIdx.lean" "neg.ForgeSwapCtorIdx" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "forged swapped-index ctorIdx body" 'ForgeSwap.ctorIdx' \
  run_audit --module=neg.ForgeSwapCtorIdx:proof

cat > "$work/src/neg/ForgeImplCtorIdx.lean" <<'EOF'
set_option genCtorIdx false in
inductive ForgeImpl where | a | b
unsafe def ForgeImpl.ctorIdx._impl (_ : ForgeImpl) : Nat := 7
@[implemented_by ForgeImpl.ctorIdx._impl] def ForgeImpl.ctorIdx (x : ForgeImpl) : Nat :=
  ForgeImpl.casesOn (motive := fun _ => Nat) x (nat_lit 0) (nat_lit 1)
EOF
compile_mod "neg/ForgeImplCtorIdx.lean" "neg.ForgeImplCtorIdx" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "forged ctorIdx._impl body under real name" 'ForgeImpl.ctorIdx' \
  run_audit --module=neg.ForgeImplCtorIdx:proof

cat > "$work/src/neg/ForgeCasesOnCtorIdx.lean" <<'EOF'
import Lean
open Lean in
run_meta do
  let ftName := `ForgeCasesT
  let ftType := Expr.sort (Level.succ Level.zero)
  let ftConst := Expr.const ftName []
  let decl := Declaration.inductDecl [] 0 [{
    name := ftName
    type := ftType
    ctors := [
      { name := `ForgeCasesT.a, type := ftConst },
      { name := `ForgeCasesT.b, type := ftConst }
    ]
  }] false
  addDecl decl
  compileDecls #[ftName]
noncomputable def ForgeCasesT.casesOn.{u} {motive : ForgeCasesT → Sort u} (t : ForgeCasesT)
    (onB : motive ForgeCasesT.b) (onA : motive ForgeCasesT.a) : motive t :=
  ForgeCasesT.rec onA onB t
unsafe def ForgeCasesT.ctorIdx._impl (x : ForgeCasesT) : Nat := getObjTagNat x
@[implemented_by ForgeCasesT.ctorIdx._impl]
def ForgeCasesT.ctorIdx (x : ForgeCasesT) : Nat :=
  ForgeCasesT.casesOn.{1} (motive := fun _ => Nat) x (nat_lit 0) (nat_lit 1)
theorem forgeCasesSwapped : ForgeCasesT.ctorIdx ForgeCasesT.a = 1 := rfl
EOF
compile_mod "neg/ForgeCasesOnCtorIdx.lean" "neg.ForgeCasesOnCtorIdx" "proof" "0" "" \
  -DwarningAsError=true
expect_fail "forged swapped casesOn ctorIdx" 'ForgeCasesT.ctorIdx' \
  run_audit --module=neg.ForgeCasesOnCtorIdx:proof

# Positive regression: genuine compiler-generated `ctorIdx` pairs across indexed,
# universe-polymorphic, nested, mutual, private, and `module` inductives still pass.
cat > "$work/src/neg/ValidCtorIdxKinds.lean" <<'EOF'
inductive PolyInd (α : Type u) | nil | cons (x : α) (xs : PolyInd α)
inductive IndexedInd (α : Type u) : Nat → Type u
  | z : IndexedInd α 0
  | s : (n : Nat) → α → IndexedInd α n → IndexedInd α (n + 1)
inductive NestedInd (α : Type) | leaf (x : α) | node (cs : List (NestedInd α))
mutual
  inductive MutA | a0 | a1 (b : MutB)
  inductive MutB | b0 (a : MutA) | b1
end
private inductive PrivInd | p0 | p1
EOF
compile_mod "neg/ValidCtorIdxKinds.lean" "neg.ValidCtorIdxKinds" "trusted" "0" "" \
  -DwarningAsError=true
run_audit --module=neg.ValidCtorIdxKinds:trusted

cat > "$work/src/neg/ValidModCtorIdx.lean" <<'EOF'
module
public section
inductive ModInd (α : Type u) | m0 | m1 (x : α)
end
EOF
compile_mod "neg/ValidModCtorIdx.lean" "neg.ValidModCtorIdx" "proof" "1" "" \
  -DwarningAsError=true
run_audit --module=neg.ValidModCtorIdx:proof

# 12. Two-root merged `LEAN_PATH`: symlinked deps, `skipKernelTC`, and conflicts.
mkdir -p "$work/out_a/neg" "$work/out_b/neg" "$work/out_c/neg"
cat > "$work/src/neg/RootADep.lean" <<'EOF'
def rootAVal : Nat := 1
EOF
"$compile_driver" "$lean_dir" "$work/src/neg/RootADep.lean" "neg/RootADep.lean" \
  "neg.RootADep" "trusted" "0" "$work/out_a/neg/RootADep.olean" "$work/out_a" \
  "" "" -DwarningAsError=true

cat > "$work/src/neg/RootBGood.lean" <<'EOF'
import neg.RootADep
theorem rootBOk : rootAVal = 1 := rfl
EOF
"$compile_driver" "$lean_dir" "$work/src/neg/RootBGood.lean" "neg/RootBGood.lean" \
  "neg.RootBGood" "proof" "0" "$work/out_b/neg/RootBGood.olean" "$work/out_b" \
  "$work/out_a" "$work/out_a/neg/RootADep.olean" \
  --vx-dep-olean "$work/out_a/neg/RootADep.olean" -DwarningAsError=true

cat > "$work/src/neg/RootBForged.lean" <<'EOF'
import neg.RootADep
import Lean
set_option debug.skipKernelTC true
open Lean in
run_meta do
  addDecl (.thmDecl {
    name := `forgedFalseMerged
    levelParams := []
    type := mkConst ``False
    value := mkConst ``True.intro
  })
EOF
expect_fail "skipKernelTC across merged roots" "declaration type mismatch" \
  "$compile_driver" "$lean_dir" "$work/src/neg/RootBForged.lean" "neg/RootBForged.lean" \
  "neg.RootBForged" "proof" "0" "$work/out_b/neg/RootBForged.olean" "$work/out_b" \
  "$work/out_a" "$work/out_a/neg/RootADep.olean" \
  --vx-dep-olean "$work/out_a/neg/RootADep.olean" -DwarningAsError=true

cat > "$work/src/neg/RootADepConflict.lean" <<'EOF'
def rootAVal : Nat := 2
EOF
"$compile_driver" "$lean_dir" "$work/src/neg/RootADepConflict.lean" "neg/RootADep.lean" \
  "neg.RootADep" "trusted" "0" "$work/out_c/neg/RootADep.olean" "$work/out_c" \
  "" "" -DwarningAsError=true

expect_fail "conflicting artifact across merged roots" "conflicting Lean artifact" \
  "$compile_driver" "$lean_dir" "$work/src/neg/RootBGood.lean" "neg/RootBGood.lean" \
  "neg.RootBGood" "proof" "0" "$work/out_b/neg/RootBGood.olean" "$work/out_b" \
  "$work/out_a:$work/out_c" "$work/out_a/neg/RootADep.olean:$work/out_c/neg/RootADep.olean" \
  --vx-dep-olean "$work/out_a/neg/RootADep.olean" \
  --vx-dep-olean "$work/out_c/neg/RootADep.olean" -DwarningAsError=true

# 13. `--require-theorem` accepts `theorem`s defined in an audited module and
#     rejects missing names, `def`s, axioms, stdlib theorems, and unaudited imports.
cat > "$work/src/neg/UnauditedThm.lean" <<'EOF'
theorem unauditedLocalThm : 2 = 2 := rfl
EOF
compile_mod "neg/UnauditedThm.lean" "neg.UnauditedThm" "test" "0" "" -DwarningAsError=true

cat > "$work/src/neg/RequireThm.lean" <<'EOF'
import neg.UnauditedThm
def presentDef : Nat := 1
theorem presentThm : 1 = 1 := rfl
EOF
compile_mod "neg/RequireThm.lean" "neg.RequireThm" "test" "0" \
  "$work/out/neg/UnauditedThm.olean" -DwarningAsError=true

run_audit --require-theorem=presentThm --module=neg.RequireThm:test
run_audit --require-theorem=unauditedLocalThm --module=neg.UnauditedThm:test --module=neg.RequireThm:test

expect_fail "missing required theorem" 'Required theorem `Neg.doesNotExist` is missing' \
  run_audit --require-theorem=Neg.doesNotExist --module=neg.RequireThm:test

expect_fail "required theorem is a def" 'Required theorem `presentDef` is not a `theorem` declaration' \
  run_audit --require-theorem=presentDef --module=neg.RequireThm:test

expect_fail "required theorem is an axiom" 'Required theorem `propext` is not a `theorem` declaration' \
  run_audit --require-theorem=propext --module=neg.RequireThm:test

expect_fail "required theorem is in stdlib" 'Required theorem `Nat.add_comm` is defined in unaudited module' \
  run_audit --require-theorem=Nat.add_comm --module=neg.RequireThm:test

expect_fail "required theorem is in unaudited import" 'Required theorem `unauditedLocalThm` is defined in unaudited module `neg.UnauditedThm`' \
  run_audit --require-theorem=unauditedLocalThm --module=neg.RequireThm:test

echo "ok" > "$stamp"
""",
        arguments = [
            lean_dir.path,
            compile_driver.path,
            audit_driver.path,
            stamp.path,
        ],
        inputs = [compile_driver, audit_driver],
        tools = [lean_dir],
        outputs = [stamp],
    )

    runner = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(
        output = runner,
        content = (
            "#!/usr/bin/env bash\n" +
            "set -euo pipefail\n" +
            "test -f \"${{RUNFILES_DIR:-$0.runfiles}}/{ws}/{stamp}\"\n" +
            "echo 'All negative Lean soundness checks passed.'\n"
        ).format(ws = ctx.workspace_name, stamp = stamp.short_path),
        is_executable = True,
    )

    return [
        DefaultInfo(
            executable = runner,
            files = depset([runner, stamp]),
            runfiles = ctx.runfiles(files = [stamp]),
        ),
    ]

_lean_soundness_runner = rule(
    doc = "Runs build-time negative tests against VX Lean 4 compilation and audit checks.",
    implementation = _lean_soundness_runner_impl,
    executable = True,
    attrs = {
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
        "_lean_env_audit_driver": LEAN_ENV_AUDIT_DRIVER_ATTR,
    },
)

def lean_soundness_test(*, name, size = "small", tags = None):
    """Defines a `host_test()` verifying negative VX Lean 4 soundness checks.

    Args:
      name: Name of the `host_test` target.
      size: Bazel test size (default `"small"`).
      tags: Optional list of Bazel tags (defaults to `[]`).
    """
    effective_tags = [] if tags == None else tags
    runner_name = name + ".runner"
    _lean_soundness_runner(
        name = runner_name,
        tags = ["manual"],
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = True,
        visibility = ["//visibility:private"],
    )
    host_test(
        name = name,
        size = size,
        binary = ":" + runner_name,
        tags = effective_tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
    )
