---
name: lacewing-e2e-guidelines
description: >
  Guides and reviews Fuchsia end-to-end Python tests written with the Lacewing
  framework for test structure, base-class conventions, lifecycle hooks, and
  Lacewing best practices. Use when authoring or code-reviewing Lacewing E2E
  test suites under tests/end_to_end/, functional_tests/, or WLAN E2E tests.
  Do NOT use for Honeydew framework library internals (use lacewing-framework-
  guidelines), as a standalone review orchestrator (use /review instead), or
  for general Python style rules.
---

# Lacewing end-to-end test guidelines

Apply these rules when authoring or reviewing Lacewing host-driven end-to-end
(E2E) tests under `src/tests/end_to_end/`, `src/testing/end_to_end/`
(`functional_tests/` and `examples/`), `src/connectivity/wlan/tests/`, and their
`vendor/google` counterparts. Defer general Python style, typing, and mocking
checks to the global Python best-practices skill.

## Scope and guardrails

- **Suggestions only:** Report every finding from this skill as a non-blocking
  `suggestion`. Report nothing when no guideline in this skill applies.
- **Changed code only:** Review only test classes, base classes, and lifecycle
  methods added or modified by the CL. Do not ask to refactor untouched or
  pre-existing class hierarchies or lifecycle overrides unless the CL introduces
  a new subclass, adds another inheritance layer, or modifies that lifecycle
  method.

## Base class inheritance hierarchy

- **Inherit from the Lacewing framework base:** Lacewing E2E tests should
  inherit from `FuchsiaBaseTest` (`fuchsia_base_test.FuchsiaBaseTest`) rather
  than directly from `mobly.base_test.BaseTestClass` or
  `fuchsia_async_extension.AsyncBaseTestClass`.
- **Framework base equivalents:** `TestCaseRevive`
  (`test_case_revive.TestCaseRevive`) and `FuchsiaTestCases`
  (`fuchsia_base_test.FuchsiaTestCases`) count as part of the framework base at
  the same level as `FuchsiaBaseTest`. Suggest using `FuchsiaBaseTest` instead
  of `TestCaseRevive` when a test does not actually need revive or pre/post
  device-operation execution.
- **Prefer direct inheritance:** Before introducing a custom intermediate base
  class, check whether the test can inherit directly from `FuchsiaBaseTest` (or
  `TestCaseRevive` / `FuchsiaTestCases`).
- **At most one intermediate base class:** When shared domain setup genuinely
  warrants an intermediate base class (such as `FuchsiaWlanBaseTest` inheriting
  from `FuchsiaBaseTest`), treat **one** custom layer on top of the framework
  base (`MyTest -> DomainBaseTest -> FuchsiaBaseTest`) as the maximum. Suggest
  avoiding **two or more** custom intermediate layers on top of the framework
  base (`MyTest -> SubBaseTest -> DomainBaseTest -> FuchsiaBaseTest`), because
  deep inheritance hierarchies make setup, teardown, and debugging hard for
  humans to follow; suggest flattening the hierarchy or using composition
  helpers instead.

## Lifecycle hooks (setup, teardown, and callbacks)

These rules apply to Mobly lifecycle methods overridden in E2E test classes
(such as subclasses of `FuchsiaBaseTest`, `TestCaseRevive`, or a domain base
class) as well as in intermediate domain base classes. They also apply to
`FuchsiaTestCases` subclasses, which only define and invoke `setup_test` and
`teardown_test` (not `setup_class`, `teardown_class`, `pre_run`, or `on_*`):

- **Call `super()` first in `setup_class` and `setup_test`:** Always call the
  matching `await super().setup_class()` or `await super().setup_test()` as the
  first step before subclass setup logic so parent state (such as `self.dut`,
  `self.test_case_path`, and `@requires(...)`) is initialized first. Prefer
  initializing class-level default attributes in `__init__` rather than before
  `await super().setup_class()`. If non-trivial work must run before `super()`
  or `super()` must be skipped entirely, add a clear comment explaining why.
- **Call `super()` last in `teardown_test` and `teardown_class` (inside
  `finally:`):** Always call the matching `await super().teardown_test()` or
  `await super().teardown_class()` as the last step so subclass resources are
  cleaned up before parent health checks, snapshots/bugreports, requirement
  release, and auxiliary-device power recovery. Whenever subclass teardown runs
  before `super()`, wrap it in `try ... finally:` so a subclass cleanup failure
  never skips parent teardown:

  ```python
  async def teardown_test(self) -> None:
      try:
          await self._cleanup_test_state()
      finally:
          await super().teardown_test()
  ```

  If `super()` must be called earlier (for example, post-processing or masking
  artifacts produced by `super().teardown_class()`) or skipped entirely, add a
  clear comment explaining why.

- **Call `super()` in `on_fail`, `on_pass`, `on_skip`, and `pre_run`:** Whenever
  a subclass overrides any of these hooks, always call the matching `await
  super().<hook>(...)` unless omitted intentionally with a clear comment
  explaining why. Unlike `setup_*` and `teardown_*`, ordering is flexible and
  depends on the hook (for example, generating tests before or after
  `TestCaseRevive.pre_run()`, or masking artifacts after
  `super().on_fail(record)`). For `on_fail`, wrap any fallible subclass
  diagnostics that run before `await super().on_fail(record)` in `try ...
  finally:` so parent failure handling (`_any_test_failed`, snapshots, and
  `FatalDeviceError` aborting) still runs.
- **Call the exact matching parent hook:** Ensure every override delegates to
  the same lifecycle method on `super()` (for example, `teardown_test` calls
  `await super().teardown_test()`, not `await super().teardown_class()`).

## Infra staging and promotion

- **Choose target product-bundle builds intentionally:** Every Honeydew
  functional test and Lacewing E2E test should run in infra on the appropriate
  `<PRODUCT>.<BOARD>` builds (for example, `minimal`, `core`, or `workbench` on
  `iris`, emulator, `vim3`, or `nelson`).
  - **Transports:** Run transport functional tests on every product-bundle build
    where Lacewing E2E tests execute and that transport is supported (for
    example, `adb` is not supported on `minimal.iris` and runs only on builds
    with Android/Starnix support), because broken transports break all Lacewing
    tests on those builds.
  - **Affordances and feature tests:** Run on the product-bundle build(s) where
    the feature is supported (for example, the `system_power_state_controller`
    affordance may apply only to `workbench.iris` and not `minimal.iris`), and
    across multiple boards only when underlying behavior differs by board or
    multi-board verification adds value.
  - **Missing buildbot directory:** If `bundles/buildbot/<PRODUCT>/<BOARD>/` (or
    `vendor/google/bundles/buildbot/<PRODUCT>/<BOARD>/`) does not yet exist for
    the desired build, work with the Lacewing team to create it and wire it into
    the builder config.
- **Stage new tests in FYI before promoting to CQ or CI:** When a CL adds a new
  `python_mobly_test` target without wiring it into a staging/FYI group, suggest
  adding it in a follow-up CL to a non-blocking staging group -- either directly
  in `vendor/google/bundles/buildbot/<PRODUCT>/<BOARD>/BUILD.gn` (`staging`),
  `src/tests/end_to_end/BUILD.gn` or `src/testing/end_to_end/BUILD.gn`
  (`*_unstable_tests`, aggregated by `*_staging_tests`), or
  `bundles/buildbot/<PRODUCT>/<BOARD>/BUILD.gn`, or via a team-owned staging
  group referenced by buildbot bundles (such as WLAN's `tests_for_fyi*` in
  `test_lists.gni`). Never land a new test directly in `stable` or
  `stable_postsubmit_only`; once the test owner verifies stability in infra,
  promote it in a later CL from `staging` to `stable` (blocking CQ) or
  `stable_postsubmit_only` (CI).
- **Reuse one functional test script across implementations:** For a
  multi-implementation Honeydew affordance, transport, or auxiliary device,
  avoid duplicating `test_<name>.py` per implementation. Share one
  `test_<name>.py` across separate `python_mobly_test` targets in
  `functional_tests/BUILD.gn` that select each implementation via
  `honeydew_config` (see `hello_fuchsia/tests/functional_tests/BUILD.gn`), and
  stage every infra-supported target in infra.

## Do not flag

- Tests inheriting directly from `FuchsiaBaseTest`, `TestCaseRevive` (when
  revive functionality is actually used), or `FuchsiaTestCases` (for modular
  test cases shared across suites).
- A single justified domain base class directly on top of the framework base
  (for example, `MyWlanTest -> FuchsiaWlanBaseTest -> FuchsiaBaseTest`).
- Pre-existing multi-layer hierarchies when the CL only adds or modifies test
  methods inside an existing class without introducing a new base class layer.
- Trivial local default-attribute initialization (for teardown safety if
  `super()` fails) or fail-fast `user_params` validation before `await
  super().setup_class()` or `await super().setup_test()` (use `self.user_params`
  on `FuchsiaBaseTest` / `TestCaseRevive` subclasses; on `FuchsiaTestCases`
  subclasses, use `self.test.user_params` or validate after `await
  super().setup_test()`, since `self.user_params` is populated in
  `FuchsiaTestCases.setup_test()`).
- Lifecycle overrides that intentionally skip `super()` or deviate from
  first/last ordering with an explicit comment or docstring explaining why.
- Untouched pre-existing lifecycle overrides in files modified only in unrelated
  test methods.
- Edits to an already-existing `python_mobly_test` target (such as updating test
  logic, `timeout_secs`, or `libraries`) where no new test target is added.
- New test targets already wired into a team-owned staging/FYI group (such as
  `tests_for_fyi*` in `test_lists.gni`).
- Host unit tests (`unittest.TestCase`) or non-test helper modules under test
  directories.
