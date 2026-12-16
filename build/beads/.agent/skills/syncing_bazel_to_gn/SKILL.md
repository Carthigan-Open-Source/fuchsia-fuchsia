---
name: syncing-bazel-to-gn
description: Syncing Bazel targets to GN with bazel2gn
---

# Syncing Bazel Targets to GN

This process is necessary if you've migrated a target that is still referenced
by other GN targets, so you can't delete the migrated GN target immediately.

Common use cases include migrating a **library** target that is still referenced
by other binary or test targets in GN.

**NOTE:** Host tool targets are binary targets, not library targets. It is very
rare that you need to automatically sync host tool targets to GN with
`bazel2gn`.

## Steps

Use [`bazel2gn`](../../../../tools/bazel2gn/README.md) to automatically sync the
Bazel targets to GN:

1.  **Sync targets:**

    Run the following command to sync targets defined in
    `path/to/dir/BUILD.bazel` to `path/to/dir/BUILD.gn`:

    ```bash
    fx bazel2gn -d path/to/dir
    ```

2.  **Clean up GN:**

    Remove the old GN targets that `bazel2gn` now generates below `## BAZEL2GN
    SENTINEL` from above the sentinel in `path/to/dir/BUILD.gn`. While a library
    still has users in both build systems, its tests must run in both build
    systems (see [Testing libraries in both build
    systems](../../../../../docs/development/build/bazel_concepts/tests.md#tests-in-both-build-systems)):
    do not add `# @bazel2gn:skip` to individual test targets or test attributes
    (`with_unit_tests`, `with_host_unit_tests`, `test_deps`) unless one of the
    opt-out cases in that doc applies (the target under test in `BUILD.bazel` is
    itself skipped, `bazel2gn` cannot translate that specific rule/attribute, or
    a code owner opted the test out with a comment), keep the generated GN test
    copies wired into `group("tests")`. The Bazel copies need no extra wiring
    when an area `bazel_test_suite()` pattern (such as `"//path/to/..."`)
    already covers the directory; don't add a per-package
    `bazel_test_suite("bazel_tests")` in `BUILD.gn` or a package `test_suite()`.

3.  **Verify Sync and Lint:**

    Confirm your target sync and static lints pass by running:

    ```bash
    fx bazel2gn
    fx host-tool shac check --only verify_bazel2gn
    fx lint
    ```

    `fx bazel2gn` with no `-d` flags re-syncs every directory whose `BUILD.gn`
    contains the BAZEL2GN SENTINEL and should produce no diff; the
    `verify_bazel2gn` shac check verifies the same without modifying files. `fx
    lint` runs the remaining shac checks across all modified files (including
    `BUILD.bazel` and any manual pre-sentinel edits in `BUILD.gn`).

4.  **Run Tests (Including Downstream Host Tests):**

    Syncing and static checks (`fx bazel2gn`, `shac`, `fx build`, or mypy
    checkers) do not verify runtime packaging, import paths, or linking
    behavior.

    - If the migrated package defines local host tests, run them (run local
      device tests only if a target or emulator is already active).
    - If the migrated library package defines **no local host tests**, identify
      downstream consumers (following Step 2 of
      [`determining-bazel-visibility`](../determining_bazel_visibility/SKILL.md#step-2-discover-reverse-dependencies-dependers))
      and execute **at least one downstream host consumer test** in each build
      system that has one. Prefer a single narrow `<host_test>` target over a
      broad `:tests` umbrella group:

      ```bash
      # GN consumer host test (exercises the bazel2gn-generated GN copy).
      # Check --dry first; run `fx add-host-test` if the dry run fails
      # ("No tests found" when not in `tests.json`) or omits the GN entry
      # (e.g., host_x64/<host_test> rather than only a Bazel target in
      # dual-build packages):
      fx test --host --dry //path/to/consumer:<host_test>
      # Only if the dry run failed or selected no GN host entry:
      # fx add-host-test //path/to/consumer:<host_test>
      fx test --host //path/to/consumer:<host_test>

      # Bazel consumer host test (always pass --config=host):
      fx bazel test --config=host //path/to/consumer:<host_test>
      ```

      If only Bazel consumer host tests exist (`fx bazel test --config=host`),
      Ninja does not build the `bazel2gn`-synced `BUILD.gn` copy; pair it with a
      scoped GN `fx build` (e.g., `fx build //path/to/dir:target` or a GN
      consumer; pass `--host` for host-only GN targets).

    - Scope test execution to host tests. If a target-only library (for example,
      a Fuchsia-only driver or VFS library) has no downstream host consumer
      tests, fall back to building the migrated Bazel target (`fx build
      --fuchsia_platform @//path/to/dir:target`), its GN consumers (`fx build
      //path/to/consumer:target`), and any local device test targets (`fx build
      --fuchsia_platform @//path/to/dir:<test>` and any synced GN test copy). Do
      not run a new cold `fx set` (such as `minimal.x64`) or start a
      device/emulator build solely to run device tests for a `BUILD`-only
      migration.

## Shared Lists

If several targets share a list of deps or sources through a top-level variable,
annotate the variable with `# @bazel2gn:transformer=deps` or `#
@bazel2gn:transformer=file_paths`. Without it, `bazel2gn` copies the list
verbatim and skips the label and path rewrites it applies to target attributes.
Add the annotation even if the list doesn't need rewriting today, so a later dep
that does need it is still translated. See `@bazel2gn:transformer` in the
[`bazel2gn` README](../../../../tools/bazel2gn/README.md).

## Third-Party Dependency Translation

`bazel2gn` automatically translates Bazel external repository targets (such as
`@com_google_googletest//:gtest`, `@re2//:re2`, `@boringssl//:crypto`) to their
equivalent GN labels according to
[`//build/tools/bazel2gn/third_party_target_map.json`](../../../../tools/bazel2gn/third_party_target_map.json).

If an external repository dependency (starting with `@`) is not in this mapping,
`bazel2gn` will print a warning to `stderr` and append an inline `#
BAZEL2GN_WARNING: Unknown Bazel repository name` comment to the generated GN
line.

## C++ Header Dependencies (`deps`, `implementation_deps`) and `check_includes_strict`

- `deps` in Bazel C++ library rules maps to `public_deps` in GN, and
  `implementation_deps` maps to `deps`.
- Under GN's `check_includes_strict = true`, `public_deps` does not allow
  downstream GN consumers to `#include` transitive headers without declaring a
  direct dependency on the target providing the header.
- If unmigrated GN consumers fail `check_includes_strict` because they rely on
  headers re-exported through a library's `public_deps`, add (with a `TODO`)
  until those GN consumers are fixed or migrated:

  ```python
  # @bazel2gn:raw_attribute:check_includes_strict = false
  ```
