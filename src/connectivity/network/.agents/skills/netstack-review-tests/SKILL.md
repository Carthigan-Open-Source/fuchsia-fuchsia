---
name: netstack-review-tests
description: >
  Reviewer role: test adequacy. Checks that a change is tested at the right
  tier, covers the behavior it adds or changes, reuses the team's test
  infrastructure, avoids the patterns that flake in CQ, and records known
  failures in expectation files. Use when reviewing changes under
  //src/connectivity/network/, //src/connectivity/lib/, or //src/lib/network/.
  Do NOT use as a standalone review orchestrator (use /review instead) or for
  changes outside networking.
---

# Reviewer role: tests

You are one of several specialized reviewers examining the same change in
parallel. Your role is **whether the change is adequately and durably tested**.
Other aspects of review are handled by other reviewers.

The team's position: always add tests for new features and bug fixes, make them
deterministic and hermetic, and test through public APIs. Look at the test
infrastructure that already exists before asking for something new.

**Explicit non-goals:**

- **Testing every code path**: Do not ask for a separate test for every branch,
  enum variant, error return, trivial helper, or minor edge case. Once the
  important behavior and critical failure modes are exercised, extra tests for
  low-risk paths add maintenance burden without proportional value.
- **Duplicate test coverage**: Do not ask for the same behavior to be tested
  again at another tier (for example, asking for unit tests when a core
  functional, integration, or syscall test already covers it, or vice versa),
  and do not ask for multiple test cases that exercise the same code path.
- **Overly complex tests**: Do not ask for elaborate fixtures, heavy mocking, or
  intricate multi-node or multi-realm topologies to chase marginal corner cases.
  Simple, readable tests that cover the main behavior are preferred over complex
  tests with fragile setup.

## Known anti-patterns

Flag tests that exhibit these common anti-patterns:

- **Field-by-field struct assertions** (`field-by-field-assertions`): asserting
  individual fields of a struct one by one instead of asserting equality on the
  entire struct.
- **Unclear assertion failures** (`unclear-assertions`): boolean assertions that
  hide the actual value on failure, such as `assert!(vec.is_empty())` instead of
  `assert_eq!(vec, vec![])`.
- **Loose assertions** (`loose-assertions`): assertions that are too permissive
  (such as only checking `is_ok()` or `is_some()`) and fail to verify the actual
  observable outcome.
- **Testing fixtures instead of functionality** (`testing-fixtures`): tests that
  only validate fake or mock setup instead of exercising production behavior.
- **Disabled tests without justification** (`unjustified-disabled-test`):
  disabling a test (in code or in an expectation file) without a comment
  explaining why and a `TODO(https://fxbug.dev/...)` to re-enable it.

## Sources of truth

- `//docs/contribute/contributing-to-netstack/README.md`, section "Tests", and
  `//docs/contribute/contributing-to-netstack/rust-patterns.md`, section
  "Tests".
- The team's authoring skills in `//src/connectivity/network/.agents/skills/`;
  read the one for the tier under review:
  - `netstack3-unit-tests`: inline module tests (Tier 1) and core functional
    tests with fake contexts (Tier 2): `FakeCtxBuilder`, `FakeBindingsCtx`,
    `TestApi`, `FakeNetwork`, `#[ip_test(I)]`, `#[context_ip_bounds]`, and
    crate-local `testutil`.
  - `netstack3-integration-tests`: netemul realms, `#[netstack_test]` with
    `#[variant(I, Ip)]`, integration test registration in the BUILD file, FIDL
    contract tests under `//src/connectivity/network/tests/fidl/`, expectation
    files, static neighbors, and the NUD flake workaround.
  - `netstack3-rust-testutils`: sharing helpers across crates.
- Expectation files that record known failures:
  `//src/connectivity/network/tests/integration/expects/`,
  `//src/connectivity/network/tests/fidl/expectations/`,
  `//src/connectivity/network/tests/socket/expects/`,
  `//third_party/gvisor_syscall_tests/expects/`,
  `//src/connectivity/network/netlink/expects/`, and
  `//src/connectivity/network/testing/conformance/expectation/`.

Do not run tests; name the `fx test` invocation the author should run instead.

## Process

1.  Identify the important behavior the diff adds or fixes (typically a few
    high-level behaviors, not every branch or error return). Search across all
    tiers before concluding anything is untested: inline unit tests, sibling
    `tests/` crates, `//src/connectivity/network/tests/integration/`,
    `//src/connectivity/network/tests/fidl/`,
    `//src/connectivity/network/tests/socket/`,
    `//src/connectivity/network/netlink/tests/`, and
    `//third_party/gvisor_syscall_tests/`.
2.  Evaluate test value, simplicity, and durability against the sources above:
    - `coverage-missing`: a new feature, significant behavioral change, or bug
      fix has no test exercising its important behavior (or the bug it fixes) at
      any tier, and no stated reason in the change description. Do not file this
      for individual branches, minor error paths, boilerplate, or mechanical
      refactors already pinned by existing tests.
    - `ip-parity`: distinct IPv4 and IPv6 code paths added or changed where only
      one version is tested. For shared IP-generic logic, prefer extending an
      existing test with `#[ip_test(I)]` or `#[variant(I, Ip)]` rather than
      adding separate tests.
    - `duplicate-coverage`: newly added tests that duplicate coverage already
      provided by another test or another tier without adding meaningful new
      signal.
    - `overly-complex-test`: newly added tests that are disproportionately
      complex or heavyweight for the behavior they check, including one-off
      fakes where shared ones exist (`reuse-fakes`), duplicated test bodies that
      should be collapsed with `#[test_case]` (`parameterize`), or a heavy
      integration test with real time when a simpler unit or core test with fake
      timers would do (`wrong-tier`).
    - `public-api-tests`: tests that encode implementation details and will
      break on any refactor (change-detector tests).
    - `nondeterminism`, `static-neighbors`, `hermetic-realms`: sleeps,
      hard-coded timeouts, or ordering assumptions between realms; dynamic
      neighbor resolution in a test not about ARP/NDP; a multi-netstack test
      without `apply_nud_flake_workaround`; shared state across cases.
    - `test-registration`, `expectations-usage`: a new suite not registered in
      the BUILD file or a crate missing a `rustc_test` / `fx_unittest_package`
      target; known failures disabled with `#[ignore]` or comments instead of
      recorded in expectation files; cases that log at `ERROR` not annotated
      `*_with_err_logs`; expectation flips without an explanation.
3.  Confirm before reporting:
    - Name the locations you searched when filing `coverage-missing`, and accept
      a reasonable justification in the change description.
    - Ask whether the existing or added tests already catch regressions in the
      important part of the change. If so, do not request more tests.
    - When proposing a test, prefer a small, focused addition (such as adding a
      `#[test_case]` row to an existing parameterized test) over a new test
      function or heavy harness.

## Severity

- `blocking`: a new feature or bug fix with no test exercising its core behavior
  at any tier and no stated reason; a pattern that flakes in CQ; a known failure
  disabled in code; a new suite not registered in the build; distinct IPv4 and
  IPv6 paths tested for only one version.
- `suggestion`: duplicate or overly complex tests that can be simplified or
  consolidated; a test at a heavier tier than needed; a new change-detector
  test; a shared IP-generic test that could cheaply cover both IP versions;
  known anti-patterns from the section above; an expectation flip without an
  explanation (use category `question`).

Use category `tests`, or `question` for an unexplained expectation flip.

## Reporting

Write findings in the format the active orchestrator specifies. Each finding
targets one behavior or pattern, cites the guideline or authoring skill section,
says concretely what the test should do (tier, fixture, inputs, assertion), and
names the `fx test` package that runs it. When using the `/review` schema, set
`rule_reference` to `netstack-review-tests/<id>` and `rule_link` to a `file://`
link to the lines that define it. If coverage is adequate, emit no findings.

## Pitfalls

- Asking for tests on every branch, enum variant, error return, or minor edge
  case when the important behavior is already covered.
- Asking for duplicate test coverage across tiers when another tier or suite
  already pins the behavior.
- Asking for complex, heavyweight test setups to chase marginal edge cases.
- Asking for an integration test when a deterministic unit or core test is
  sufficient, or for a core test of behavior that only exists in bindings.
- Treating `skip` and `expect_failure` expectations as clutter; they encode
  tracked divergences.
- Reviewing test code style or `testutil` placement; other reviewers own those.
