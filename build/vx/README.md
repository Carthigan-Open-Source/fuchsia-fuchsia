# Verified Component Build

This directory contains Bazel build definitions for the VX runtime and its
Lean 4 verification rules. See [//sdk/vx/README.md](../../sdk/vx/README.md) for
system context.

## Lean 4 Trust Roles and Build-Time Verification

`lean_library`, `lean_binary`, `lean_test`, `lean_proof_test`, and
`lean_axiom_test` enforce a 4-tier dependency lattice:

```text
  trusted  <--  spec  <--  proof  <--  test
```

Arrows point from dependency to dependent (`trusted` may only depend on
`trusted`; `spec` on `trusted` and `spec`; `proof` on `trusted`, `spec`, and
`proof`; `test` on all four).

### Directory Role Conventions

A target's role is inferred from its Bazel package path (and validated against
any explicit `role` attribute):

* `trusted`: packages under `//sdk/vx/tcb/` without a `specs/`, `proofs/`, or
  `tests/` path segment, plus explicit `role = "trusted"` targets on
  allowlisted Linux-free architectural source prefixes in
  `//third_party/arm64-semantics` (`src/Arm64/Trusted/{ISA,Pure}*` and
  `src/Specs/Dsl/{SepLogic,Core}.lean`). This source-prefix allowlist in
  `//build/vx:lean_roles.bzl` (paired with `lean --deps` strict direct imports)
  is the primary guarantee keeping non-allowlisted vendored modules out of the
  TCB; targets in `//third_party/arm64-semantics` default to `proof` when
  `role` is omitted so `ProofLib` targets cannot become trusted implicitly.
* `spec`: packages containing a `specs/` path segment under `//sdk/`, `//src/`,
  or `//examples/` (plus `//build/vx/tests/` rule fixtures).
* `proof`: packages containing a `proofs/` path segment, or packages outside
  `//sdk/vx/tcb/` with no role segment.
* `test`: packages containing a `tests/` path segment (including
  `//sdk/vx/tcb/**/tests`).

Nested role segments (such as `specs/proofs` or `proofs/tests`) are rejected
outside `//build/vx/tests/` fixtures.

### Lean 4 `module` and Vendored Package Support (`is_module` and `strip_import_prefix`)

`lean_library` supports the following attributes for Lean 4 `module`
compilation and vendored packages under `//third_party/`:

* `is_module` (default `True`): Declares and propagates the additional artifacts
  emitted by Lean 4 `module` files (`.olean.server`, `.olean.private`, `.ir`,
  and `.ir.sig`). Set `is_module = False` for legacy non-`module` files.
  Compilation verifies that `.olean.private` is emitted if and only if
  `is_module = True`, catching mismatches even under `--spawn_strategy=local`.
* `strip_import_prefix`: Strips a normalized package-relative prefix (such as
  `"src"`) when computing the Lean module root. Restricted to `//third_party/`
  packages and blocked from producing module roots that could shadow Lean's
  standard library (`Init`, `Std`, `Lean`, `Lake`) or first-party repository
  roots (`sdk`, `src`, `examples`, `tools`, `build`, `third_party`).

### Soundness Enforcement (No Regex Source Scanning)

Rather than scanning `.lean` text with regular expressions, the rules enforce
soundness directly through Lean's parser, kernel replay tool, and compiled
`.olean` `Environment`:

1. **Strict direct imports (`lean --deps`):** Every `lean_library`,
   `lean_binary`, `lean_test`, and `lean_proof_test` checks `lean --deps`
   against its direct `deps` `.olean`s so undeclared `.olean`s on `LEAN_PATH`
   cannot be imported (even under `--spawn_strategy=local`). `trusted` and
   `spec` targets are also blocked from importing `Lean` or `Lake`
   metaprogramming/build modules.
2. **Independent kernel replay (`leanchecker`) and single-pass C emission:**
   Every compiled `.olean` is replayed through `leanchecker`, catching any
   declaration that bypassed kernel checking during elaboration (for example via
   `set_option debug.skipKernelTC true`). `lean_library` emits its `.c` file in
   that same single `lean` invocation (exposed via `OutputGroupInfo.c_src`), and
   `lean_binary` compiles `.c` to `.o` via `leanc` on demand through an aspect so
   libraries never elaborate twice and pure proof libraries not linked into a
   binary skip C compilation.
3. **Runtime `Lean.Environment` audit (`lean --run lean_env_audit.lean`):**
   `lean_axiom_test`, `lean_proof_test`, `lean_test`, and `lean_binary`
   (enabled by default and mandatory for `role = "test"`) run
   `//build/vx:lean_env_audit.lean`, which
   imports only `Lean` at parse time and loads the target and transitive
   repository `.olean`s at runtime via
   `Lean.importModules (importAll := true, loadExts := false)`
   (so macros, `set_option`, and `initialize` hooks in audited modules cannot
   interfere with the audit; note that Lean still executes an imported module's
   `initialize` hook inside downstream importers' compile actions, so the
   post-compile audit fails the build afterwards rather than preventing
   execution during importer compilation):
   * All roles reject `axiom` declarations, `@[extern]`, `@[implemented_by]`,
     `unsafe` declarations (outside compiler-generated `ctorIdx._impl`),
     `initialize` / `@[init]` (`Lean.regularInitAttr`),
     `builtin_initialize` / `@[builtin_init]` (`Lean.builtinInitAttr`), and any
     transitive axiom outside `allowed_axioms` (default `propext`,
     `Classical.choice`, `Quot.sound` -- unconditionally refusing `sorryAx` and
     `lcProof`, and rejecting `native_decide` even if a dependency set
     `warnings_as_errors = False` or `set_option warningAsError false`).
     Rejecting `unsafe` across all roles closes the nullary-constant module-init
     route (e.g. `unsafe def ... := unsafeIO (IO.Process.exit 0)` running before
     `main`), while unconditionally refusing `lcProof` in `allowed_axioms` adds
     belt-and-braces defense (on Lean 4.37 the kernel already refuses `lcProof`
     in safe declarations). The `ctorIdx` / `ctorIdx._impl` exemption only
     accepts compiler-generated pairs for multi-constructor non-`Prop`
     inductives in the same module whose `ctorIdx` body is the exact generated
     `casesOn` mapping each constructor `c` to `c` (and verified via
     `Kernel.isDefEq` to reduce to literal `c` on every kernel constructor `c`,
     blocking hand-written `casesOn` swaps), and whose `_impl` body is literally
     `getObjTagNat`.
   * `trusted` and `spec` modules additionally reject `Lean`/`Lake` imports,
     any non-stdlib (`Init`/`Std`) import in `md.imports` whose audited role is
     not `trusted` (for `trusted`) or `trusted`/`spec` (for `spec`, acting as an
     `.olean`-level backstop behind `lean_roles.bzl` and `lean --deps`), and
     `opaque` and `partial` declarations.

### Choosing Between `lean_axiom_test`, `lean_proof_test`, and `lean_test`

These test macros enforce `role = "test"`, `leanchecker` replay (for compiled
sources), and the full `lean_env_audit` check over all transitive `lean_library`
dependencies:

* **`lean_axiom_test` (`//build/vx:lean_axiom_test.bzl`):** Audits the
  transitive `.olean` closure of existing `lean_library` `deps` without adding
  a test `.lean` source file. Accepts `theorems` (also supported on `lean_test`
  and `lean_binary`) to assert each named `theorem` or `lemma` is defined in one
  of the audited modules.
* **`lean_proof_test`:** Preferred for pure kernel-checked theorem and
  specification tests with no `def main` entry point, runtime `IO`, or `data`
  runfiles. Avoids `leanc` C compilation and native linking.
* **`lean_test`:** Compiles and links an executable Lean 4 test binary (`def
  main`) and runs it under `host_test()` with `test_args`, `data`, and `env`
  support, while still auditing any theorems in the test source or transitive
  dependencies.

## VX Rust Build Macros

* **`vx_rust_library` (`//build/vx:vx_rust_library.bzl`):** Wraps Fuchsia's
  `rustc_library` with Rust 2024 edition defaults for `#![no_std]` VX SDK and
  runtime crates.
* **`vx_rust_binary` (`//build/vx:vx_rust_binary.bzl`):** Defines a VX
  `#![no_std]` Rust binary. When `component_entry = True`, compiles `srcs` as a
  library crate (allowing
  crate-level `#![forbid(unsafe_code)]`), transitions the binary and its
  transitive dependencies out of instrumented toolchain variants (since
  `-nostdlib` binaries link without sanitizer/coverage runtimes), and links a
  `PT_INTERP`-free static-PIE Fuchsia AArch64 executable (`-z stack-size=65536`,
  `-z relro`, `-z now`) whose naked `_start` applies `DT_RELR`/`DT_REL`/`DT_RELA`
  self-relocations (failing closed on `DT_JMPREL`/`DT_PLTRELSZ` and
  non-`R_AARCH64_RELATIVE` entries), initializes `vx_vdso_trampolines`, seeds the runtime hash
  seed from `zx_cprng_draw`, re-protects `PT_GNU_RELRO` read-only, maps a
  guarded 16 KiB ShadowCallStack, and bootstraps
  `//src/vx/visor/standalone:StandaloneRuntime` before entering
  `<crate>::__vx_component_main()`.
