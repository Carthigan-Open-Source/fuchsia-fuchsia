---
name: add-shutdown-reason
description: >
  Walks through adding or reviewing a new Fuchsia shutdown or reboot reason
  across FIDL, Cobalt, Feedback, shutdown-shim, Starnix bootreason, docs, and
  tests. Use when adding a new ShutdownReason or RebootReason value, or when
  reviewing CLs touching shutdown_reason.fidl, last_reboot_info.fidl, or
  Feedback reboot_log files. Do NOT use for general Forensics refactors or bug
  fixes that do not add a reason, for unrelated FIDL changes, or as a
  standalone review orchestrator (use /review instead).
---

# Add a shutdown reason

Adding a shutdown or reboot reason touches multiple repositories and semantic
contracts that the compiler cannot check. Follow this workflow when adding a new
`fuchsia.hardware.power.statecontrol/ShutdownReason` or
`fuchsia.feedback/RebootReason` value, or when reviewing a CL that adds one.

## Review scope and guardrails

- Stay silent (`not_applicable`) when a CL touches `shutdown_reason.fidl`,
  `last_reboot_info.fidl`, or `src/developer/forensics/feedback/reboot_log/`
  without adding a new shutdown or reboot reason.
- When a CL does add a new reason, inspect the full CL's companion files
  (including `.api` goldens, `sdk/history/NEXT/*.api_summary.json`,
  `docs/concepts/process/why_fuchsia_devices_reboot.md`, `reporter_unittest.cc`,
  `src/power/shutdown-shim/src/reboot_reasons.rs`,
  `src/starnix/lib/bootreason/src/lib.rs`, and
  `src/developer/forensics/utils/cobalt/metrics.h`), check whether the event
  code has already rolled into
  `third_party/cobalt_config/fuchsia/feedback/metrics.yaml`, and check the
  commit message footers (for `Depends-on:`) before flagging missing updates.
- Review only the newly added reason and changed lines. Do not flag pre-existing
  legacy quirks outside the diff.

## Upfront decisions

Decide these before writing code. The compiler accepts any valid enum or string
return value, even when the semantics are wrong.

### FIDL enum pairing and API level

- Choose which FIDL enums to extend. Most graceful shutdown reasons add values
  to both `fuchsia.hardware.power.statecontrol/ShutdownReason`
  (`sdk/fidl/fuchsia.hardware.power.statecontrol/shutdown_reason.fidl`) and
  `fuchsia.feedback/RebootReason`
  (`sdk/fidl/fuchsia.feedback/last_reboot_info.fidl`). A new `ShutdownReason`
  may intentionally map to an existing `RebootReason`, such as `OUT_OF_MEMORY`
  mapping to `SYSTEM_OUT_OF_MEMORY`. An ungraceful reboot reason only adds
  `RebootReason`.
- Choose `@available(added=HEAD)` vs. `@available(added=NEXT)`. Use
  `@available(added=HEAD)` by default for in-tree callers or unstabilized
  reasons. Use `@available(added=NEXT)` only when the value is ready to freeze
  into the next numbered API level for out-of-tree SDK clients.
- Assign one greater than the highest ordinal across the entire enum. Both enums
  are grouped by category rather than sorted by ordinal, and deleted ordinals
  may no longer appear in the file. Never fill gaps or reuse removed ordinals
  such as `NETSTACK_MIGRATION`.

### Feedback semantics

Decide each behavior in
`src/developer/forensics/feedback/reboot_log/final_shutdown_info.cc`:

- `IsCrash()`: return `true` for abnormal or failure shutdowns that should file
  a crash report after reboot. Return `false` for normal or expected shutdowns
  such as `kUserRequest`, `kDeveloperRequest`, `kSystemUpdate`, or
  `kBatteryDrained`.
- `OptionallyGraceful()`: captures *how* the shutdown ran. Return `true` for any
  userspace-initiated orderly shutdown (`GracefulShutdownReason`), even when
  triggered by an error such as `kHighTemperature`, `kCriticalComponentFailure`,
  or `kSuspensionFailure`. Return `false` for ungraceful kernel or hardware
  reboots such as `kKernelPanic`, `kBrownout`, or `kOom`.
- `OptionallyPlanned()`: a strict subset of graceful shutdowns capturing
  *whether the system scheduled it*. Return `true` only for system-scheduled
  transitions such as `kSystemUpdate`. Return `false` for all error-driven
  shutdowns and all unscheduled user, developer, battery, or factory-reset
  shutdowns.
- `ToCrashProgramName()`: required when `IsCrash()` is `true`. Match the owning
  bucket: `"system"` for Fuchsia platform or userspace failures, `"android"` for
  Android or Starnix failures, `"device"` for hardware, power, or spontaneous
  failures, and `"kernel"` for kernel panics. When `IsCrash()` is `false`, this
  switch must hit `FX_LOGS(FATAL)`.
- `ToCrashSignature()`: required when `IsCrash()` is `true`. Use the
  `fuchsia-shutdown-<kebab-case-reason>` pattern for new graceful shutdown crash
  reasons, such as `fuchsia-shutdown-suspension-failure`. Match an existing
  family prefix when appropriate, such as `fuchsia-critical-driver-failure`
  alongside `fuchsia-critical-component-failure`. When `IsCrash()` is `false`,
  this switch must hit `FX_LOGS(FATAL)`.
- `ToSnapshotAnnotationReason()`: use a short lowercase phrase, such as `"power
  level transition stuck"` or `"fatal critical driver failure"`.

### Downstream mappings

- Deprecated `fuchsia.hardware.power.statecontrol/RebootReason2`
  (`src/power/shutdown-shim/src/reboot_reasons.rs`): never add new members to
  `RebootReason2`. In the `RebootReason2` conversion, map the new
  `ShutdownReason` to `RebootReason2::unknown()` unless a clear legacy
  equivalent exists, such as `BatteryDrained` mapping to
  `RebootReason2::UserRequest`.
- Android bootreason (`src/starnix/lib/bootreason/src/lib.rs`): map the new
  `RebootReason` to a valid Android bootreason string per the [Android boot
  reason specification][android-boot-reason]. Note that `"kernel_panic"`,
  `"watchdog"`, and `"watchdog,sw"` also cause `console-ramoops` to be populated
  with the last reboot reason.

[android-boot-reason]: https://source.android.com/docs/core/architecture/bootloader/boot-reason

## Step-by-step workflow

1.  **Land the Cobalt registry CL first (when adding a new `FinalShutdownReason`
    / `RebootReason`):**
    - Add a new event code to `last_reboot_uptime_migrated` (metric ID 108,
      `reason` dimension) in
      `third_party/cobalt_config/fuchsia/feedback/metrics.yaml`.
    - This file lives in the separate `cobalt-registry` repository and requires
      `Privacy-Approval+1` alongside Feedback review.
    - Because `src/developer/forensics/utils/cobalt/metrics.h` depends on the
      generated Cobalt header, either land the `cobalt-registry` CL and wait for
      it to roll into `fuchsia.git`, or add a `Depends-on: <cobalt-registry
      Change-Id>` footer to the `fuchsia.git` commit message.
    - Skip this step if a new `ShutdownReason` intentionally maps to an existing
      `RebootReason` and Cobalt event code.

2.  **Update FIDL definitions and API goldens:**
    - Add the new enum value to
      `sdk/fidl/fuchsia.hardware.power.statecontrol/shutdown_reason.fidl` and/or
      `sdk/fidl/fuchsia.feedback/last_reboot_info.fidl` with the chosen
      `@available` annotation.
    - Update the `.api` golden files under
      `sdk/fidl/fuchsia.hardware.power.statecontrol/` and
      `sdk/fidl/fuchsia.feedback/`.
    - When using `@available(added=NEXT)`, also update the matching
      `.api_summary.json` files under `sdk/history/NEXT/`. Running `fx build`
      prints the exact commands to refresh out-of-date goldens.
    - Both libraries are partner SDK APIs and require `API-Review+1` from an API
      Council member plus review from `//src/developer/forensics/OWNERS`.

3.  **Update Feedback, shutdown-shim, and Starnix:**
    - `src/developer/forensics/utils/cobalt/metrics.h` (when adding a Cobalt
      event code): add the new enumerator to `cobalt::LastRebootReason`.
    - `src/developer/forensics/feedback/reboot_log/graceful_shutdown_info.h` and
      `.cc` (when adding a `ShutdownReason`): add the `GracefulShutdownReason`
      enumerator and string constant, then update the compiler-enforced switches
      and the two places the compiler does not enforce. The FIDL
      `ShutdownReason` conversion switch has a `default:` branch returning
      `kNotSupported` for flexible enums, and the persisted-string parser is an
      `if / else if` chain, so omissions in either place compile silently.
    - `src/developer/forensics/feedback/reboot_log/final_shutdown_info.h` and
      `.cc`: for a new `FinalShutdownReason`, add the enumerator, update the
      compiler-enforced switches using the upfront semantic decisions above, and
      update the reboot-reason string parser, which is an `if` chain not
      enforced by the compiler. For ungraceful reasons, also wire the new reason
      into `FinalShutdownInfo` construction and any hardware or reboot log
      parsing.
    - `src/power/shutdown-shim/src/reboot_reasons.rs` (when adding a
      `ShutdownReason`): add the deprecated `RebootReason2` mapping
      (compiler-enforced).
    - `src/starnix/lib/bootreason/src/lib.rs` (when adding a `RebootReason`):
      add the Android bootreason mapping (compiler-enforced). This change
      requires review from `//src/starnix/OWNERS`.

4.  **Update documentation and exhaustive test suites:**
    - `docs/concepts/process/why_fuchsia_devices_reboot.md` (when adding a
      `RebootReason`): add a description and a matching row in the summary
      table. Verify that the FIDL name, Cobalt event name, and crash signature
      (or `N/A*`) match the implementation.
    - Update the unit test suites under
      `src/developer/forensics/feedback/reboot_log/tests/`
      (`graceful_shutdown_info_unittest.cc` for a new `ShutdownReason`,
      `final_shutdown_info_unittest.cc` for all new reasons, and
      `reboot_log_unittest.cc` for ungraceful reasons) and
      `src/developer/forensics/last_reboot/tests/reporter_unittest.cc`.
      Exhaustive switch and ordinal-loop tests catch most omissions when
      building or running tests, but also check any non-exhaustive parameterized
      test tables in `graceful_shutdown_info_unittest.cc`.

## Verification and upload

Run the build, formatter, linter, and test suites before committing:

```posix-terminal
fx build
fx format-code
fx lint
fx test //src/developer/forensics
fx test //src/power/shutdown-shim/...
fx test starnix_bootreason_integration_test
```

If `starnix_bootreason_integration_test` is not in the current build graph, add
it first with `fx add-test
//src/starnix/lib/bootreason:starnix_bootreason_integration_test`.

If the CL also wires up a triggerable shutdown path, verify it end-to-end on a
target or emulator. Trigger the shutdown and confirm the reported reboot reason
via a relevant E2E test, `ffx target show`, `ffx log dump`, or the
[verify-snapshot](../verify_snapshot/SKILL.md) skill. Note that
`//src/tests/end_to_end/reboot_reason` only exercises `DEVELOPER_REQUEST`, so it
does not cover new reasons on its own.

Before committing or uploading:

- Run a `deep` self-review with the [review](/.agents/skills/review/SKILL.md)
  skill.
- Format commit messages with `fuchsia-commit-message-auditor`.
- Ask for explicit user confirmation before running `git push` or `jiri upload`.
- Verify reviewer coverage: `cobalt-registry` needs `Privacy-Approval+1` and
  Feedback `OWNERS`; `fuchsia.git` needs `API-Review+1`,
  `//src/developer/forensics/OWNERS`, `//src/power/OWNERS` (when touching
  `shutdown-shim`), and `//src/starnix/OWNERS` (when touching
  `src/starnix/lib/bootreason`).

## Code review severity calibration

When reviewing a CL that adds a new shutdown or reboot reason:

- **Flag as `blocking` (`changes_requested`):**
  - When adding a new `FinalShutdownReason` / `RebootReason`: the
    `last_reboot_uptime_migrated` event code has not yet rolled into
    `third_party/cobalt_config/fuchsia/feedback/metrics.yaml` and the commit
    message omits a `Depends-on:` footer for the `cobalt-registry` CL.
  - Missing `.api` golden updates, `@available(added=NEXT)` without matching
    `sdk/history/NEXT/*.api_summary.json` updates, new members added to
    deprecated `RebootReason2`, or ordinal reuse instead of max ordinal plus
    one.
  - Missing case in the flexible-enum `default:` conversion switch or
    persisted-string parser in `graceful_shutdown_info.cc` (for a new
    `ShutdownReason`), or in the reboot-reason string parser in
    `final_shutdown_info.cc` (for a new `FinalShutdownReason`).
  - Mismatch between `IsCrash()` and `ToCrashProgramName()` or
    `ToCrashSignature()`, `OptionallyGraceful()` misclassifying graceful vs.
    ungraceful, or `OptionallyPlanned()` returning `true` for an unplanned
    failure or user-initiated shutdown.
  - When adding a `RebootReason`: missing or inaccurate update to
    `docs/concepts/process/why_fuchsia_devices_reboot.md`, or an invalid or
    contradictory Android bootreason mapping in
    `src/starnix/lib/bootreason/src/lib.rs`.
  - Missing test cases in the applicable suites
    (`graceful_shutdown_info_unittest.cc` for a new `ShutdownReason`,
    `final_shutdown_info_unittest.cc` and `reporter_unittest.cc` for all new
    reasons, plus `reboot_log_unittest.cc` for ungraceful reasons).
- **Flag as `suggestion`:**
  - Crash signature or snapshot annotation phrasing that diverges from local
    conventions.
  - Clarifying whether `@available(added=HEAD)` vs. `@available(added=NEXT)`
    matches the intended caller stability.

## Do not flag

- CLs touching `shutdown_reason.fidl`, `last_reboot_info.fidl`, or
  `src/developer/forensics/feedback/reboot_log/` that do not add a new shutdown
  or reboot reason.
- Pre-existing legacy values or signatures outside the newly added reason.
- Ungraceful reboot reasons that intentionally add only
  `fuchsia.feedback/RebootReason` without adding
  `fuchsia.hardware.power.statecontrol/ShutdownReason` or
  `GracefulShutdownReason`.
- New `ShutdownReason` values that intentionally map to an existing
  `RebootReason`.
