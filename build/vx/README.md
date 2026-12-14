# Verified Component Build

This directory contains Bazel build definitions for the VX runtime and its
Lean 4 verification rules. See [//sdk/vx/README.md](../../sdk/vx/README.md) for
system context.

## Lean 4 Trust Roles and Build-Time Verification

`lean_library`, `lean_binary`, `lean_test`, and `lean_proof_test` enforce a
4-tier dependency lattice:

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

### Vendored `module` Support (`is_module` and `strip_import_prefix`)

`lean_library` supports two attributes for vendored Lean 4 packages under
`//third_party/`:

* `is_module = True`: Declares and propagates the additional artifacts emitted
  by Lean 4 `module` files (`.olean.server`, `.olean.private`, `.ir`, and
  `.ir.sig`). Compilation verifies that `.olean.private` is emitted if and only
  if `is_module = True`, catching mismatches even under `--spawn_strategy=local`.
* `strip_import_prefix`: Strips a normalized package-relative prefix (such as
  `"src"`) when computing the Lean module root. Restricted to `//third_party/`
  packages and blocked from producing module roots that could shadow Lean's
  standard library (`Init`, `Std`, `Lean`, `Lake`) or first-party repository
  roots (`sdk`, `src`, `examples`, `tools`, `build`, `third_party`).

### Soundness Enforcement (No Regex Source Scanning)

Rather than scanning `.lean` text with regular expressions, the rules enforce
soundness directly through Lean's parser, kernel replay tool, and compiled
`.olean` `Environment`:

1. **Strict direct imports (`lean --deps`):** Every `lean_library` and
   `lean_proof_test` checks `lean --deps` against its direct `deps` `.olean`s
   so undeclared `.olean`s on `LEAN_PATH` cannot be imported (even under
   `--spawn_strategy=local`). `trusted` and `spec` targets are also blocked
   from importing `Lean` or `Lake` metaprogramming/build modules.
2. **Independent kernel replay (`leanchecker`):** Every compiled `.olean` is
   replayed through `leanchecker`, catching any declaration that bypassed
   kernel checking during elaboration (for example via
   `set_option debug.skipKernelTC true`).
3. **Runtime `Lean.Environment` audit (`lean --run lean_env_audit.lean`):**
   Each `lean_proof_test` runs `//build/vx:lean_env_audit.lean`, which imports
   only `Lean` at parse time and loads the test and transitive repository
   `.olean`s at runtime via `Lean.importModules (importAll := true, loadExts := false)`
   (so macros, `set_option`, and `initialize` hooks in audited modules cannot
   interfere with the audit):
   * All roles reject `axiom` declarations, `@[extern]`, `@[implemented_by]`,
     and any transitive axiom outside `allowed_axioms` (default
     `propext`, `Classical.choice`, `Quot.sound` -- rejecting `sorryAx` and
     `native_decide` even if a dependency set `warnings_as_errors = False` or
     `set_option warningAsError false`).
   * `trusted` and `spec` modules additionally reject `Lean`/`Lake` imports,
     any non-stdlib (`Init`/`Std`) import in `md.imports` whose audited role is
     not `trusted` (for `trusted`) or `trusted`/`spec` (for `spec`, acting as an
     `.olean`-level backstop behind `lean_roles.bzl` and `lean --deps`), and
     `unsafe`, `opaque`, and `partial` declarations.
