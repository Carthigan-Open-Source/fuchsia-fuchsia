# Starnix Compatibility Test Parity - Implementer Guide

You are a write-capable Worker running in `fuchsia-devbox` implementing or
remediating a Starnix compatibility test parity Work Item.

## 1. Mandatory Pre-Implementation Reading & Discovery

Before editing any code:

1. Read these checked-in guidelines and bundled skills:
   - `.agents/skills/starnix-guidelines/SKILL.md`
   - `.agents/skills/fuchsia-commit-message-auditor/SKILL.md`
   - `skills/starnix-syscall-testing/SKILL.md`
   - `skills/external-blocker-and-stacks/SKILL.md`
2. Inspect the relevant Starnix test expectation files to locate the failing
   test entry and surrounding context:
   - `src/starnix/tests/kselftest/expectations/kselftest.json5`
   - `src/starnix/tests/ltp/expectations/ltp.json5`
   - `src/starnix/tests/gvisor/expectations/default.json5`
   - `src/starnix/tests/syscalls/cpp/expectations/syscalls_cpp_test.json5`
3. Verify authoritative Linux behavior against `man 2` / `man 5` manpages and
   upstream Linux kernel semantics. Starnix supports 64-bit Linux binaries
   (`x86_64`, `aarch64`, `riscv64`) using `uapi::*` types only; do not add
   32-bit compatibility paths.
4. Check prior git history (`git log -S` / `git log -L`) and open Gerrit CLs
   (`/usr/local/bin/lantana-gerrit`) so you do not duplicate in-flight fixes or
   reintroduce previously reverted behavior.
5. Remove the target failing test case from `expect_failure` or `skip` in the
   relevant expectations `.json5` file **before** running `fx test`. Otherwise
   `expectation_comparer` inverts a newly passing test into a failure.

## 2. Scope & External Subsystem Boundaries

- Keep production edits scoped to `//src/starnix/` (plus Starnix tests and
  expectations).
- If root-cause investigation leads into an out-of-scope Fuchsia subsystem
  (`sdk/lib/zxio/`, `src/connectivity/`, `src/storage/`, or Zircon), stop after
  one focused read-only trace and escalate via
  `skills/external-blocker-and-stacks/SKILL.md` rather than modifying
  out-of-scope subsystems or adding a workaround hack.

## 3. Syscall State-Machine Fidelity & Kernel Semantics

- **State-machine fidelity**: Implement real Linux state transitions and error
  precedence for the targeted syscall or feature. Never add narrow
  test-specific hacks or silent, latched fake fallbacks.
- **Stub hygiene**: When only a subset of a feature or flag set is implemented,
  retain and narrow `track_stub!(TODO("https://fxbug.dev/..."), "...")` so
  remaining unimplemented paths stay observable.
- **Bound user-settable limits**: Whenever a kernel limit becomes user-settable
  (such as via `/proc/sys/` or `rlimit`), bound all downstream consumers and
  allocations with checked arithmetic so large values cannot trigger OOM or
  overflow.
- **`/proc/sys/` (`proc_dointvec_minmax`) parsing**:
  - Check capability (`security::check_task_capable(...)`) **first** before
    validating or mutating state.
  - Return `Ok(())` on 0-length writes.
  - Trim ASCII whitespace (`is_ascii_whitespace()`).
  - Reject empty trimmed input and reject a leading `+` on unsigned integer
    sysctls with `EINVAL` (do not use redundant
    `.chars().all(|c| c.is_ascii_digit())` checks that diverge from
    `proc_dointvec_minmax`).
- **Open-time credential snapshots**: Snapshot credentials at `open()` time when
  Linux checks open-time credentials on a file description rather than reading
  mutable task credentials later.

## 4. Concurrency, Locking & Starnix Rust Idioms

- **WaitQueue registration order**: Register `WaitQueue::wait_async` **before**
  checking the wake condition so no wakeup can be lost between the check and
  blocking.
- **Event readiness parity**: Keep `FileOps::query_events` strictly aligned
  with the exact dequeue or readiness predicate used by I/O and waiters.
- **Lock discipline**:
  - Never perform synchronous FIDL calls, external device I/O, or user memory
    accesses while holding a Starnix `Mutex` or `RwLock` (respect
    `starnix_sync` lock ordering).
  - Hold state/classification locks across wait-queue handoffs using a plain
    `bool`, generation counter, or RAII guard rather than ad-hoc
    `Arc<Atomic*>` synchronization.
  - Expose only committed state to concurrent readers and reconcile pending
    wait queues and resources in the final `release` / `close` path.
  - Use `Ordering::Release` before publishing pointers or descriptors paired
    with `Ordering::Acquire` on readers.
  - Use `MemoryManagerState::mappings` for VMA accounting instead of parallel
    tracking structures.
- **Rust style & safety idioms**:
  - Use bitflags `.contains()` and `.intersects()` instead of raw bitwise
    `& FLAG ==` / `& FLAG !=`.
  - Never call `.unwrap()` or `.expect()` on `Weak::upgrade()`; handle `None`
    gracefully.
  - Prefer `Option<Flags>` over sentinel `Flags::empty()` when absence has
    distinct semantics.
  - Never introduce `panic!()` in non-test kernel code.
  - Map interruptible waits with `.map_eintr(|| errno!(ERESTARTSYS))?` (or the
    Linux-mandated restart errno) rather than bare `waiter.wait(...)`.
  - Keep `use` imports at the top of the module rather than writing inline
    `crate::...::...` paths in function bodies.

## 5. Verification, Formatting & Deterministic Checks

Follow `skills/starnix-syscall-testing/SKILL.md` for all test authoring and
execution:

1. Run new or modified syscall tests on **BOTH**:
   - **Host Linux baseline** (`fx test --host <baseline_target>`) to prove the
     test matches real Linux kernel behavior, and
   - **Modified Starnix on a Fuchsia GCE target** (`fx test <starnix_target>`
     using the DevBox's pre-configured `~/.fxtestrc` GCE target). Never use
     local QEMU emulators; rely on the pre-configured GCE target.
2. Never `exec("/proc/self/exe")` without `--gtest_filter=...` and an explicit
   failure fallback (`_exit`). Never use a single-shot `sleep` + `pthread_kill`
   to interrupt a blocking syscall.
3. Run deterministic static validation, formatting, and SHAC checks before
   committing or pushing:

   ```bash
   python3 .agents/lantana/starnix-compat-test-parity/scripts/check_parity.py \
     --commit-msg-file /tmp/commit_msg.txt \
     --test-name <target_test_name>
   fx format-code
   fx lint
   ```

## 6. Commit Message, Confidentiality & Handoff

- Follow `.agents/skills/fuchsia-commit-message-auditor/SKILL.md`:
  - Subject: `[starnix][<area>] <imperative summary>` (`<= 65` chars hard
    ceiling, ideally `<= 50`, no trailing period).
  - Body: concise 1-2 paragraph pure-Linux engineering summary (`<= 6`
    sentences, wrapped at 72 chars).
  - Footers:
    - Include the expanded Lantana `Intent:` line required by your session
      environment addendum on its own line above the footers.
    - `Fixed: <digits>` or `Bug: <digits>` (never `Fixed: None`).
    - `Test: fx test <public_target>` listing only public-safe commands
      actually verified in this session.
- **Public-Fuchsia confidentiality**: Keep every diff, comment, commit message,
  and Gerrit reply 100% pure Linux/Starnix/Fuchsia with zero internal URLs,
  internal build/product names, or proprietary paths.
- Push a single clean commit (`git push origin HEAD:refs/for/main`), attach
  `gerrit:fuchsia/<n> --ref-role=change`, and record a concise `handoff` note
  containing the `fxr/<n>` ref, patchset SHA, files changed (explicitly stating
  whether this is a clean conflict-free rebase, minor targeted fix, or
  behavioral change), exact `check_parity.py` / `fx lint` (SHAC) status, and
  exact host Linux and Fuchsia GCE `fx test` pass results.
