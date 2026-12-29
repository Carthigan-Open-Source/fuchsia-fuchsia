# Playbook: Case 2 Dual-Build (bazel2gn)

Use when the package retains `BUILD.gn`.
- **Sentinel & `fx bazel2gn`**: `BUILD.bazel` is the source of truth for all `bazel2gn`-convertible
  targets (libraries, binaries, drivers, DML, bind bytecode, devicetree, FIDL, structured configs,
  `fx_component`, `fx_component_manifest`, `fx_compiled_manifest`, `driver_component`, `ffx_plugin`,
  and tests). Delete their manual definitions above
  `## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##` in `BUILD.gn`, never hand-edit below the
  sentinel, and run `fx bazel2gn -d <dir>` after every `BUILD.bazel` edit.
- **GN-only attributes**: Preserve `exclude_toolchain_tags`, `concurrent_jobs`, toolchain-qualified
  `assert_no_deps`/`deps`, `rustenv`/`inputs`, and `configs -=` below the sentinel via dedicated
  attributes/tags or `# @bazel2gn:raw_attribute:` / `raw_overwrite` / `value_overwrite` annotations
  (see `prompts/coder.md`).
- **Packages & components**: Migrate non-test `fuchsia_package` / `fuchsia_package_with_single_component`
  targets to `fx_package` / `fx_component` / `fx_component_manifest` / `fx_packaged_binary` in
  `BUILD.bazel` and delete them from `BUILD.gn` (unless the coder prompt's assembly/size-creep
  fallback keeps `fuchsia_package` above the sentinel). Standalone `fx_component` and `fx_component_manifest`
  targets with GN consumers sync below the sentinel via `bazel2gn`. Replacing a GN package (also
  with a `bazel_fuchsia_package` bridge or by unrolling a package `template()`) is a package
  cutover: follow **Package cutover (two phases)** in `prompts/coder.md`, stopping after phase 1.
- **Dual-build tests & `# @bazel2gn:skip` rules**: Define tests in `BUILD.bazel` without
  `# @bazel2gn:skip` so `bazel2gn` generates the GN copies (`<package_name>-gn`) below the sentinel.
  Never add `# @bazel2gn:skip` to a test rule or attribute unless one of the 5 unified test skip
  conditions in `prompts/coder.md` holds (Condition 5 `# Needs reviewer attention (bazel2gn skip):`
  may be proposed directly for Gerrit review with `Skipped-Dual-Tests: //<dir>:<target>` and a
  numeric `Bug: <id>` footer for human `Test-Drop-Verified +1` sign-off, including when dual-running
  device test copies triggers `testsharder` `duplicatedShardNames` under `use_test_pilot`).
- **Wiring tests**: Keep Bazel test targets private and don't add a package `test_suite()`. An area
  GN `bazel_test_suite()` pattern (`"//<area>/..."`) with default `test_kinds` (`["bootfs", "device",
  "host"]`) usually already covers non-E2E tests in `<dir>`. E2E tests (`"fuchsia:e2e"`, such as
  `python_mobly_test` and `emulator_go_test`) are skipped by default `test_kinds`, so wire them into
  a `bazel_test_suite()` with `test_kinds = [ "e2e" ]` where the GN E2E tests live (never add E2E
  tests to a parent suite's `exclude_tests`). If an area suite of the matching kind exists but its
  patterns don't cover `<dir>`, add a `"//<dir>/..."` pattern or the test label to its `tests`. If
  no area suite exists or you can't tell which area owns the tests, don't create one: report it in
  `CoderReport.disputed_findings` and `summary`. Never declare a per-package
  `bazel_test_suite("bazel_tests")` in `BUILD.gn`. Add matched Bazel tests that shouldn't run yet
  (for example, twins that only GN should run for now) to the selecting suite's `exclude_tests`. List
  generated GN test copies in `group("tests")` above the sentinel (host copies as
  `:<name>($host_toolchain)`).
- **Starnix unit tests** (`test_type = "starnix"` or `.cml` including `starnix/unit_test.shard.cml`):
  Migrate to `fx_packaged_binary` + `fx_component_manifest` (`component_name` = old GN package name)
  + `fx_test_component(test_type = "starnix", deps = [...])` + `fx_package` + `fx_test` (adding
  `"//src/starnix/kernel/vdso"` to `fx_test_component(deps)` only when the test binary transitively
  links `//src/starnix/kernel/core`). In `BUILD.gn`, `group("tests")` gets `deps = [ ":<pkg>-package" ]`.
  The area `bazel_test_suite()`'s `tests` pattern picks up the `fx_test`; if it can't run under
  ASan, add it to that area suite's `exclude_tests` inside `if (is_asan) { ... }`.
