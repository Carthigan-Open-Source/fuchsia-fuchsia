---
name: usb-review-test-evidence
description: >
  Reviews commit messages on USB, USB-VSOCK, FFX-over-USB, and ADB changelists
  for evidence of on-device or remote end-to-end test verification. Use when
  reviewing committed CLs touching production USB, USB-VSOCK, or ADB code or
  E2E tests across fuchsia.git and vendor/google. Do NOT use as a standalone
  review orchestrator (use /review instead), for uncommitted git or
  undescribed jj working copies, or for pure docs, OWNERS, or unit-test-only
  changes.
---

# USB and ADB commit message test-evidence review

Read the full commit message alongside that commit's full `--stat` and diff (in
a multi-commit range, evaluate each commit individually against its own diff).
Skip this check and report nothing when there is no commit message (uncommitted
`git` working-copy edits or an undescribed `jj` working copy). Attach findings
to `/COMMIT_MSG` when supported; otherwise report a general change-level
finding.

Not all USB, USB-VSOCK, and ADB end-to-end suites, hardware builders, or
sanitizer configurations run in default CQ. Use the canonical path-to-test
matrices in
[usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md)
and
[adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md)
to determine which suites apply to the commit's changed files.

## Skip out-of-scope commits

Skip this check and report nothing if every modified file in the commit is
documentation (`*.md`), comment-only edits in source files, metadata (`OWNERS`,
`METADATA.textproto`, `TESTING.json5`), build-file-only cleanup with no runtime
change, formatting, or unit tests only: outside E2E and hardware-test
directories (`src/tests/end_to_end/`, `**/functional_tests/`, `**/tests/e2e/`,
and `src/devices/usb/tests/`), unit-test, fixture, and bind-test files matching
`test.*`, `test-*.*`, `*-test.*`, `*_test.*`, `*-unittest.*`, `*_unittest.*`,
`*-tests.*`, `*_tests.*`, `*-test-fixture.*`, `*-test-harness.*`,
`*-test-helper.*`, `fake-device.*`, `meta/tests.json`, `meta/test_bind.json`,
`**/unit_tests/*`, `src/tests.rs`, `src/tests/*`, or driver/library `tests/` and
`testing/` helpers; plus `python_host_test` unit tests matching
`src/tests/end_to_end/usb/lib/*_test.py`,
`src/tests/end_to_end/usb/lib/testusb/*_test.py`, or
`src/tests/end_to_end/usb/lib/zero_function/*_test.py` (do **not** skip shared
E2E fixtures such as
`src/tests/end_to_end/usb/lib/usb_lib/usb_power_hub_base_test.py`).

## Check commit message test evidence

Look in the commit message for evidence covering **all applicable suites**
(including any cross-domain overlap below), via at least one of:

- `Multiply:` footers (see [Commit message
  options](/docs/development/source_code/commit_message_options.md#multiply))
  using unambiguous `tests.json` test names (qualifying Honeydew E2E selectors
  such as `functional_tests/usb_test.sh` or `functional_tests/adb_test.sh` so
  unanchored regex matching does not match host unit tests):
  - For unit and `usb-virtual-bus` suites that run on default CQ (or on builders
    listed in `Cq-Include-Trybots:`), `Multiply:` footers satisfy the
    requirement to record those automated test runs in place of a `Test:`
    footer; do not require an additional `Test:` line duplicating tests already
    listed under `Multiply:`.
  - For E2E suites (because not all USB/ADB E2E suites run on default CQ,
    `Multiply:` silently ignores tests absent from running builders per
    [validation](/docs/development/testing/testing_for_flakiness_in_cq.md#validation),
    and this check only inspects the commit message and diff), require
    `Cq-Include-Trybots:` or a LUCI Buildbucket URL on `Test:` alongside any E2E
    `Multiply:` selector; reviewers with Gerrit access should also confirm
    Gerrit's `"A builder created multiplier shards"` comment.
  - For on-device or hardware tryjob runs (including hardware tryjobs triggered
    via `Cq-Include-Trybots:` with or without `Multiply:`), still require a
    `Test:` note for details `Multiply:` cannot carry: device syslog/serial
    `WARN`/`ERROR` baseline comparisons and, on ADB bulk TX/RX paths,
    before/after `--adb -p` throughput measurements.
- A `Test:` line showing on-device or remote E2E verification
  (`run_all_usb_tests_at_desk.sh` with or without `--test-remote`, `fx
  test-remote`, `fx test --e2e`, or named USB/ADB/FFX-over-USB E2E tests),
  ideally with a LUCI build URL. For on-device runs, remote E2E runs, and
  tryjobs, expect authors to compare device syslog/serial logs against baseline
  for any changes in `WARN`/`ERROR` behavior (increased frequency, shifted
  signatures or severity, noisy retry bursts, or dropped fault logs that should
  still be visible), not only pass/fail or newly introduced log lines.
- For host-mode-only changes, `Multiply:` footers or `Test:` evidence matching
  the host-mode requirements in
  [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md#verify-host-mode-changes).
- A brief, concrete explanation of why on-device E2E testing is not needed, or
  an explicit deferral to a linked follow-up CL (or tracking `Bug:`).

In addition, for high-risk core controller, bus, or lifecycle refactors that
affect sanitizer or hardware builders outside default CQ, check for
`Cq-Include-Trybots:` (see [Commit message
options](/docs/development/source_code/commit_message_options.md#cq-include-trybots)),
tryjob LUCI URLs recorded under `Test:`, a concrete explanation of why hardware
tryjob verification is unnecessary, or an explicit deferral to a linked
follow-up CL (or tracking `Bug:`).

Check cross-domain and throughput requirements against the canonical
path-to-test matrices:

- Verify every changed path (including shared peripheral paths,
  `usb-adb-function`, USB-VSOCK / FFX-over-USB, and vendor drivers) covers all
  required suites and fallbacks listed in
  [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md#pick-tests-by-changed-path)
  and
  [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md#pick-tests-by-changed-path).
- For changes on ADB bulk TX or RX paths (`adb`, `usb-adb-function`, or
  FunctionFS), check `Test:` for the before/after `--adb -p` throughput
  comparison required by
  [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md#record-verification-evidence).

## Severity calibration and reporting

- **Missing or incomplete test evidence (`suggestion`, category `tests`):** Emit
  at most one concise finding on `/COMMIT_MSG` when test evidence is absent or
  omits a required cross-domain suite or throughput comparison (such as ADB
  without USB on `usb-adb-function`, USB without ADB on shared peripheral
  drivers, missing USB + FFX/VSOCK coverage, or unmeasured bulk ADB TX/RX
  changes). Ask the author to run the applicable verification from
  [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md#run-tests-on-infra-or-at-desk)
  ([host-mode
  verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md#verify-host-mode-changes)
  for host-only changes) and
  [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md#run-tests-on-infra-or-at-desk),
  and record the result on `Test:` or via `Multiply:` footers where applicable
  (or note why on-device testing is unnecessary).
- **Contradicted test claims (`blocking`, category `tests`):** Escalate to
  `blocking` only if the commit message makes a materially false or contradicted
  claim about tests or claims "no behavior change" on a functional diff.

## Do not flag

- Code quality, locking, DMA, or style issues (leave those to `usb-guidelines`
  and `adb-guidelines`).
- Pure documentation, comment-only edits, `OWNERS`, formatting, mechanical build
  migrations, or unit-test-only CLs.
- Missing `Test:` footers when `Multiply:` footers already cover the applicable
  unit or `usb-virtual-bus` tests running on default CQ or on builders listed in
  `Cq-Include-Trybots:` (provided any required on-device or hardware tryjob
  verification that was skipped is concretely explained as unnecessary or
  deferred to a linked follow-up CL or tracking `Bug:`, and no `--adb -p`
  throughput comparison, hardware syslog/serial baseline comparison, or **Choose
  Tryjobs** LUCI URL is still required on `Test:`).
- Speculative claims that tests would fail; only ask for missing verification
  evidence.

## Further reading

- [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md)
- [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md)
- [usb-guidelines](/src/devices/usb/.agents/skills/usb-guidelines/SKILL.md)
- [adb-guidelines](/src/developer/adb/.agents/skills/adb-guidelines/SKILL.md)
