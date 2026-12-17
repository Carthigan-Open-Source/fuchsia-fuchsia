---
name: starnix-syscall-testing
description: >
  Authoring, auditing, and running Starnix Linux syscall and compatibility
  tests across host Linux baselines and Fuchsia GCE targets. Use when writing
  or reviewing syscall tests, updating Starnix expectation files, or verifying
  compatibility test parity changes in //src/starnix. Don't use for non-
  Starnix Fuchsia subsystems, FIDL integration tests, or standalone kernel
  unit tests that do not exercise Linux UAPI syscalls.
---

# Starnix Syscall & Compatibility Test Parity

Follow these practices when authoring, modifying, reviewing, or running Starnix
Linux compatibility tests (`//src/starnix/tests/syscalls/cpp`,
`//src/starnix/tests/syscalls/rust`, `//src/starnix/tests/gvisor`,
`//src/starnix/tests/kselftest`, and `//src/starnix/tests/ltp`). Pair this skill
with `.agents/skills/starnix-guidelines/SKILL.md`.

## 1. 64-Bit ABI & Expectations Discipline

- **64-bit Starnix only**: Target 64-bit Linux ABI (`x86_64`, `aarch64`,
  `riscv64`) using `uapi::*` layouts. Do not add obsolete 32-bit compatibility
  test wiring.
- **Update expectations first**: Before running `fx test` on a newly fixed
  kselftest, LTP, gVisor, or syscall test case, remove it from `expect_failure`
  or `skip` in the corresponding expectations `.json5` file. Otherwise
  `expectation_comparer` inverts a passing run into a failure.
- **Minimize `test_helper::IsStarnix()`**: Write assertions that execute
  identically on both host Linux and Starnix. Prefer explicit capability or
  kernel-feature probes (`SKIP_UNLESS_PRIVILEGED(...)`, `HasCapability(...)`,
  `HasSysAdmin()`) over platform branching.

## 2. Errno Precedence & Capability Coverage

- **Errno precedence**: Test exact Linux error ordering when multiple error
  conditions hold simultaneously:
  - Obtain a guaranteed nonexistent PID by reading `/proc/sys/kernel/pid_max`
    and passing a value above it (rather than hardcoding an arbitrary PID) to
    verify `ESRCH`.
  - Fork an unprivileged child via `test_helper::ForkHelper` that drops
    capabilities or UIDs to verify `EPERM` / `EACCES` precedence.
- **Both-sides capability checks**: Every capability-gated syscall or
  `/proc/sys/` knob must verify BOTH:
  - Authorized execution succeeds (gated with `SKIP_UNLESS_PRIVILEGED(...)` so
    unprivileged host runs skip cleanly while privileged environments fail
    loudly), AND
  - Unprivileged execution fails with the exact Linux errno (`EPERM` or
    `EACCES`) without mutating kernel state.

## 3. Priority Waiters, Futexes & Concurrency Tests

- **Priority-waiter coverage**: When testing priority-ordered wakeup (such as PI
  futexes, message queues, or scheduler wakeups), spawn **both** a baseline
  waiter and a higher-priority waiter so wakeup ordering is actually proved
  rather than passing vacuously with one waiter.
- **Futex owner masking & cycles**:
  - Always mask futex words with `FUTEX_TID_MASK` when checking the owner TID;
    never compare raw futex words directly because `FUTEX_WAITERS` and
    `FUTEX_OWNER_DIED` bits may be set concurrently.
  - Cover wait-chain deadlock detection (`EDEADLK`) when touching priority-
    inheritance futex paths.
- **Synchronized signal interruption**: Never rely on a single-shot fixed
  `sleep(...)` followed by one `pthread_kill(...)` to interrupt a blocking
  syscall. Synchronize readiness (via pipe, `eventfd`, or atomic flag) and send
  `pthread_kill(...)` in a bounded retry loop until the target thread reports
  `EINTR` or completion.

## 4. RAII Cleanup, Public State Machines & Safe Subprocesses

- **Use `test_helper.h` RAII guards**: Manage every test resource through RAII
  wrappers in `src/starnix/tests/syscalls/cpp/test_helper.h` (`ScopedTempFD`,
  `ScopedTempDir`, `ScopedSysctl`, `ScopedSigAction`, `ScopedSocketPair`,
  `SignalMaskHelper`, and `ForkHelper` with `KillChildrenOnDestroy()` when
  needed) so early assertion failures never leak global state across tests.
- **Drive public Linux state machines**: Exercise kernel behavior through real
  Linux syscalls, `/proc`, and `/sys` interfaces rather than probing internal
  implementation side effects.
- **Match comments to assertions**: Give every multi-part `TEST`, `TEST_F`, or
  `TEST_P` a concise header comment stating the Linux invariant under test, and
  keep every sub-case comment strictly consistent with its assertion.
- **Ephemeral TUN interfaces**: Allocate ephemeral TUN/TAP interfaces using
  isolated network namespaces or unique generated names and close the control FD
  via RAII (`fbl::unique_fd`) so repeated or parallel runs never collide.
- **Safe `/proc/self/exe` re-execution**: Every `exec*("/proc/self/exe", ...)`
  call MUST pass `--gtest_filter=<ExactChildTest>` to prevent recursive test
  re-execution and immediately call `_exit(127)` if `exec*` returns.

## 5. Dual Execution: Host Linux Baseline & Fuchsia GCE Target

Verify syscall and compatibility test parity changes in **both** environments
before uploading:

1.  **Host Linux baseline**: Run the matching host test to verify assertions
    against a real Linux kernel:

    ```bash
    fx test --host starnix_<suite>_host
    ```

    If a suite in `src/starnix/tests/syscalls/cpp/BUILD.gn` is listed in
    `syscall_tests_migrated_to_machina`, pass
    `--args='starnix_force_build_host_tests=true'` when configuring if you need
    to execute its host baseline directly in `fuchsia-devbox`.

2.  **Modified Starnix on Fuchsia GCE target**: Run the Starnix test package
    against the DevBox's pre-configured GCE target (`~/.fxtestrc`):

    ```bash
    fx test starnix_syscalls_cpp_tests --test-filter='*<TargetSuite>*'
    ```

    Never use local QEMU emulators; rely on the pre-configured GCE target.
    Record exact commands, target names, and pass counts in the Work Item
    `handoff` note.
