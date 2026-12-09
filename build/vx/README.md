# Verified Component Build

This directory contains Bazel build definitions for the VX runtime and its
Lean 4 verification rules. See [//sdk/vx/README.md](../../sdk/vx/README.md) for
system context.

## Lean 4 Trust Roles and Build-Time Verification

`lean_library` and `lean_proof_test` enforce a 4-tier dependency lattice:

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
  `tests/` path segment.
* `spec`: packages containing a `specs/` path segment under `//sdk/`, `//src/`,
  or `//examples/` (plus `//build/vx/tests/` rule fixtures).
* `proof`: packages containing a `proofs/` path segment, or packages outside
  `//sdk/vx/tcb/` with no role segment.
* `test`: packages containing a `tests/` path segment (including
  `//sdk/vx/tcb/**/tests`).

Nested role segments (such as `specs/proofs` or `proofs/tests`) are rejected
outside `//build/vx/tests/` fixtures.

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
   * `trusted` and `spec` modules additionally reject `Lean`/`Lake` imports and
     `unsafe`, `opaque`, and `partial` declarations.
