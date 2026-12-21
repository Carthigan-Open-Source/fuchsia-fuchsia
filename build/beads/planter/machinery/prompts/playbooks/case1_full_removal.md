# Playbook: Case 1 Full BUILD.gn Removal

Use when nothing GN-only has to stay in the package (e.g. a pure `fuchsia_package` /
`fuchsia_package_with_single_component` directory with no GN callers).
- Convert every GN target to its Bazel equivalent (`fx_package`, `fx_component`,
  `fx_component_manifest`, `fx_packaged_binary`, `resource`, or library/binary rules; set
  `package_repository_name = "fuchsia.com"` on any `fx_package` in `//bundles/assembly`
  `cache_packages`/`flexible_packages`/`on_demand_packages`/`drivers`) and delete
  `BUILD.gn` (`git rm <dir>/BUILD.gn`).
- With no GN copy left to avoid colliding with, name `fx_package`/`fx_unittest_package` targets
  after the package and omit `package_name` (it defaults to `name`).
- Tests never force Case 2: every test (C++ or Rust, device or host) migrates to Bazel per "Tests"
  in the coder prompt, using `fx_unittest_package` / `fx_unittest_component` (for unit tests without
  custom manifests) or explicit `meta/<component>.cml` and `fx_test`. Keep test targets private and
  don't add a package `test_suite()`. An area GN `bazel_test_suite()` usually already covers non-E2E
  tests in `<dir>` through a recursive pattern (`"//<area>/..."`) and default `test_kinds`
  (`["bootfs", "device", "host"]`), so no wiring is needed. E2E tests (`"fuchsia:e2e"`, such as
  `python_mobly_test` and `emulator_go_test`) are skipped by default `test_kinds`, so wire them into
  a `bazel_test_suite()` with `test_kinds = [ "e2e" ]` where the GN E2E tests live (no `exclude_tests`
  entry is needed in the parent area suite). If an area suite of the matching kind exists but its
  patterns don't cover `<dir>`, add a `"//<dir>/..."` pattern or the test label to its `tests`. Then
  delete `BUILD.gn` (`git rm <dir>/BUILD.gn`), unless external/vendor GN callers (e.g.
  `product_bundle_test_group`) still reference `//<dir>:<test>` directly (in that case, keep a
  forwarding `bazel_test_suite("<test>") { tests = [ "//<dir>:<test>" ] }` in `BUILD.gn`, adding
  `test_kinds = [ "e2e" ]` for E2E tests). Never keep a per-package `BUILD.gn` solely for
  `bazel_test_suite` and `group("tests")` otherwise. If no area suite exists or you can't tell
  which area owns the tests, don't create one: report it in `CoderReport.disputed_findings` and
  `summary` for the reviewer (suggesting asking a member of //build/bazel/BAZEL_OWNERS if they do
  not know).
- For assembly packages bridged via `//bundles/assembly/bazel_inputs/<dir>`, switch
  `//bundles/assembly/BUILD.bazel` to `//<dir>:<pkg>`, remove the entry from
  `//bundles/assembly/bazel_inputs/BUILD.gn`, and delete
  `//bundles/assembly/bazel_inputs/<dir>/BUILD.*`.
- Cutting an assembly package over is a two-phase cutover: follow "Package cutover (two phases)"
  in the coder prompt (stop after phase 1 with `cutover_phase: "parallel"`, then report one
  `cutover_dispositions` entry per `cutover_diff_*` finding: `fixed`, `expected` or
  `unexplained`). The uploader approves those findings one by one in the cutover review, which is
  separate from the acknowledgment of disputes; the reviewer sees them as inline comments on the
  `BUILD.bazel` targets.
